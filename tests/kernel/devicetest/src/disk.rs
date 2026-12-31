//! A driver for reads of one VirtIO disk, which sleeps until the disk interrupts it.

use core::ptr;
use core::time::Duration;

use user_runtime::abi::device::{PIN_DEVICE_READS, PIN_DEVICE_WRITES};
use user_runtime::abi::memory::{MapRequest, Permissions};
use user_runtime::abi::{AxiomError, user};
use user_runtime::memory::AddressSpace;
use user_runtime::{
    Deadline, OwnedHandle, device_assign, device_info, device_pin, device_start, device_stop,
    device_wait, interrupt_create, interrupt_wait,
};
use virtio_core::{
    Buffer, DmaPage, MAX_QUEUE, QueueSetup, Registers as _, SplitQueue, Transport, common, dma,
};

use super::{Failure, PAGE, Registers, check, step};

/// The entry of the MSI-X table that the queue uses.
pub(super) const ENTRY: u16 = 1;
/// Where the common registers have the entry of the chosen queue.
const QUEUE_ENTRY: usize = 26;
/// The sector that the test has written, and its size.
pub(super) const SECTOR: u64 = 5;
pub(super) const SECTOR_SIZE: u32 = 512;
/// The parts of the page behind the queue: the request, its status, and a sector.
const HEADER: usize = 3072;
const STATUS: usize = HEADER + 16;
pub(super) const DATA: usize = 3584;
/// Buffers of a request beside its header and its status.
const MAX_DATA: usize = MAX_QUEUE as usize - 2;
/// A status that no disk writes.
const NO_STATUS: u8 = 0xff;
/// Far more than a read takes on any host.
pub(super) const PATIENCE: Duration = Duration::from_secs(20);
/// What the disk does with the memory.
const BOTH_WAYS: u32 = PIN_DEVICE_READS | PIN_DEVICE_WRITES;
/// The words of a report before its last one, which says that the others are there.
const REPORTED: usize = 2;

/// Reads the sector in two uses of the disk with this number. The first one is stopped,
/// and the program ends in the second one. `memory` is one page.
pub(super) fn drive(root: &OwnedHandle, number: u64, memory: OwnedHandle) -> Result<(), Failure> {
    let virt = map(&memory, 1)?;
    let (device, interrupt, seen) = read(root, number, (&memory, virt))?;
    step("device_stop", device_stop(&device))?;
    let after = interrupt_wait(&interrupt, seen, Deadline::NEVER);
    check("a wait after the stop", after, Err(AxiomError::NotFound))?;
    let ended = device_wait(&device, Deadline::NEVER);
    check("the teardown", ended.is_ok(), true)?;
    check("the memory after the teardown", pinned(&device)?, 0)?;

    let (device, interrupt, _) = read(root, number, (&memory, virt))?;
    core::mem::forget((device, interrupt));
    Ok(())
}

/// Takes the disk with this number and waits in a read that it does not finish. The disk
/// makes up for a long read with a delay of all that come after it (`tools/test-serial.sh`).
/// So the first read is a long one. `memory` is two pages, and `report` one, which gets the
/// two addresses that `device_pin` has returned, and then a 1.
pub(super) fn wait_in_read(
    root: &OwnedHandle,
    number: u64,
    (memory, report): (OwnedHandle, OwnedHandle),
) -> Result<(), Failure> {
    let virt = map(&memory, 2)?;
    let report = DmaPage {
        virt: map(&report, 1)?,
        phys: 0,
    };
    let (device, interrupt) = take(root, number)?;
    let mut addresses = [0; REPORTED];
    pin(&device, &memory, &mut addresses)?;
    drop(memory);
    let [rings, data] = addresses;
    let registers = Registers::map(&device)?;
    let page = DmaPage { virt, phys: rings };
    let mut disk = Disk::set_up(&registers, page)?;

    // Each buffer is the same page, because the content does not matter.
    let data = Buffer {
        addr: data,
        len: SECTOR_SIZE * 8,
        device_writes: true,
    };
    disk.begin_read(0, &[data; MAX_DATA])?;
    let late = Deadline::after(PATIENCE);
    let seen = step("interrupt_wait", interrupt_wait(&interrupt, 0, late))?;
    disk.end_read()?;

    disk.begin_read(0, &[data])?;
    for (word, address) in addresses.into_iter().chain([1]).enumerate() {
        // SAFETY: the page is mapped for good, and the test only reads it.
        unsafe { dma::write64(report, word * size_of::<u64>(), address) };
    }
    let end = interrupt_wait(&interrupt, seen, Deadline::NEVER);
    check("a read that never ends", end, Err(AxiomError::NotFound))
}

pub(super) fn map(memory: &OwnedHandle, pages: u64) -> Result<*mut u8, Failure> {
    let object = step("the handle", memory.as_handle())?;
    let request = MapRequest {
        object: object.to_raw().into(),
        length: pages * user::PAGE_SIZE,
        permissions: Permissions::READ_WRITE.bits(),
        maximum: Permissions::READ_WRITE.bits(),
        ..MapRequest::default()
    };
    let space = step("address_space_self", AddressSpace::own())?;
    let address = step("address_space_map", space.map(&request))?;
    Ok(ptr::with_exposed_provenance_mut(
        usize::try_from(address).unwrap_or(0),
    ))
}

/// Pins the first pages of `memory`, one for each address.
pub(super) fn pin(
    device: &OwnedHandle,
    memory: &OwnedHandle,
    addresses: &mut [u64],
) -> Result<(), Failure> {
    let result = device_pin(device, (memory, 0, BOTH_WAYS), addresses);
    step("device_pin", result)?;
    let bytes = addresses.len() * PAGE;
    check("the memory of the disk", pinned(device)?, bytes as u64)
}

/// Bytes that the disk can use, as the kernel says.
fn pinned(device: &OwnedHandle) -> Result<u64, Failure> {
    step("device_info", device_info(device, 0)).map(|info| info.pinned)
}

/// Takes the disk and makes its interrupt.
fn take(root: &OwnedHandle, number: u64) -> Result<(OwnedHandle, OwnedHandle), Failure> {
    let device = step("device_assign", device_assign(root, number))?;
    step("device_wait", device_wait(&device, Deadline::NEVER))?;
    step("device_start", device_start(&device))?;
    let interrupt = step("interrupt_create", interrupt_create(&device, ENTRY.into()))?;
    Ok((device, interrupt))
}

/// Takes the disk and reads the sector three times into the page `memory`, which is mapped
/// at `virt`. Returns the device, its interrupt, and how many deliveries there were.
fn read(
    root: &OwnedHandle,
    number: u64,
    (memory, virt): (&OwnedHandle, *mut u8),
) -> Result<(OwnedHandle, OwnedHandle, u64), Failure> {
    let (device, interrupt) = take(root, number)?;
    let second = interrupt_create(&device, ENTRY.into()).map(|_| ());
    check("a second one", second, Err(AxiomError::AlreadyExists))?;

    let mut address = [0];
    pin(&device, memory, &mut address)?;
    let [phys] = address;
    let registers = Registers::map(&device)?;
    let mut disk = Disk::set_up(&registers, DmaPage { virt, phys })?;
    let sector = Buffer {
        addr: phys + DATA as u64,
        len: SECTOR_SIZE,
        device_writes: true,
    };
    let mut seen = 0;
    for _ in 0..3 {
        // SAFETY: the page is this program's, and the disk has no request.
        unsafe { dma::write64(disk.page, DATA, 0) };
        disk.begin_read(SECTOR, &[sector])?;
        seen = step(
            "interrupt_wait",
            interrupt_wait(&interrupt, seen, Deadline::after(PATIENCE)),
        )?;
        disk.end_read()?;
        disk.check_sector()?;
    }
    check("the deliveries", seen, 3)?;
    Ok((device, interrupt, seen))
}

pub(super) struct Disk {
    transport: Transport<super::Part>,
    queue: SplitQueue,
    notify: usize,
    page: DmaPage,
}

impl Disk {
    pub(super) fn set_up(registers: &Registers, page: DmaPage) -> Result<Self, Failure> {
        let different = |_| Failure::Different("the setup of the disk");
        let transport = Transport::new(registers.regions(), 8).map_err(different)?;
        transport.reset().map_err(different)?;
        transport.negotiate(0).map_err(different)?;
        let setup = QueueSetup {
            index: 0,
            limit: MAX_QUEUE,
            minimum: MAX_QUEUE,
            page,
        };
        let (size, notify) = transport.setup_queue(&setup).map_err(different)?;
        // SAFETY: the page is mapped for good, only this program uses it, and `device_pin`
        // has said where it is for the disk, which looks at it from `ready` on.
        let queue = unsafe { SplitQueue::new(page, size) };

        let common = &transport.regions().common;
        common.write16(common::QUEUE_SELECT, 0);
        common.write16(QUEUE_ENTRY, ENTRY);
        check("the entry of the queue", common.read16(QUEUE_ENTRY), ENTRY)?;
        transport.ready().map_err(different)?;
        Ok(Self {
            transport,
            queue,
            notify,
            page,
        })
    }

    /// Starts a read of the disk from `sector` on into `data`, [`MAX_DATA`] buffers at most.
    pub(super) fn begin_read(&mut self, sector: u64, data: &[Buffer]) -> Result<(), Failure> {
        const TYPE_READ: u64 = 0;
        // SAFETY: the page is this program's, and the disk has no request.
        unsafe { dma::write64(self.page, HEADER, TYPE_READ) };
        // SAFETY: as above.
        unsafe { dma::write64(self.page, HEADER + 8, sector) };
        // SAFETY: as above.
        unsafe { dma::write8(self.page, STATUS, NO_STATUS) };

        let part = |offset: usize, len, device_writes| Buffer {
            addr: self.page.phys + offset as u64,
            len,
            device_writes,
        };
        let status = part(STATUS, 1, true);
        let mut request = [status; MAX_DATA + 2];
        let parts = [part(HEADER, 16, false)]
            .into_iter()
            .chain(data.iter().copied());
        for (place, part) in request.iter_mut().zip(parts) {
            *place = part;
        }
        // The status is behind the data.
        let (request, _) = request.split_at(data.len() + 2);
        self.queue
            .add(request)
            .map_err(|_| Failure::Different("the free queue"))?;
        self.transport.notify(self.notify, 0);
        Ok(())
    }

    /// Looks at the queue once, because the interrupt says that the disk is done.
    pub(super) fn end_read(&mut self) -> Result<(), Failure> {
        let used = self.queue.used();
        let is_done = used.is_ok_and(|used| used.is_some());
        check("the queue after the interrupt", is_done, true)?;
        // SAFETY: the page is this program's, and the disk is done with it.
        let status = unsafe { dma::read8(self.page, STATUS) };
        check("the status of the read", status, 0)
    }

    /// Compares what the disk has written to the page. It has no request.
    pub(super) fn check_sector(&self) -> Result<(), Failure> {
        for (offset, wanted) in (DATA..DATA + SECTOR_SIZE as usize).zip(pattern()) {
            // SAFETY: the page is this program's, and the disk is done with it.
            let found = unsafe { dma::read8(self.page, offset) };
            check("the content of the sector", found, wanted)?;
        }
        Ok(())
    }
}

/// What the test has written to the sector.
fn pattern() -> impl Iterator<Item = u8> {
    (0..=u8::MAX)
        .cycle()
        .map(|index| index.wrapping_mul(7) ^ 0x5a)
}
