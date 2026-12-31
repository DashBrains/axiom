//! A driver for reads of one VirtIO disk, which sleeps until the disk interrupts it.

use core::ptr;
use core::time::Duration;

use user_runtime::abi::memory::{MapRequest, Permissions};
use user_runtime::abi::{AxiomError, Handle, user};
use user_runtime::memory::AddressSpace;
use user_runtime::{
    Deadline, OwnedHandle, close_quietly, device_assign, device_start, device_stop, device_wait,
    interrupt_create, interrupt_wait,
};
use virtio_core::{
    Buffer, DmaPage, QueueSetup, Registers as _, SplitQueue, Transport, common, dma,
};

use super::{Failure, Registers, check, step};

/// The entry of the MSI-X table that the queue uses.
pub(super) const ENTRY: u16 = 1;
/// Where the common registers have the entry of the chosen queue.
const QUEUE_ENTRY: usize = 26;
/// The sector that the test has written, and its size.
const SECTOR: u64 = 5;
const SECTOR_SIZE: u32 = 512;
/// The parts of the page behind the queue: the request, its status, and the data.
const HEADER: usize = 3072;
const STATUS: usize = HEADER + 16;
const DATA: usize = 3584;
/// A status that no disk writes.
const NO_STATUS: u8 = 0xff;
/// Far more than a read takes on any host.
pub(super) const PATIENCE: Duration = Duration::from_secs(20);

/// Reads the sector in two uses of the disk with this number. The first one is stopped,
/// and the program ends in the second one. `memory` is one page, at `frame` for the disk.
pub(super) fn drive(
    root: &OwnedHandle,
    number: u64,
    (memory, frame): (Handle, u64),
) -> Result<(), Failure> {
    let page = DmaPage {
        virt: map(memory)?,
        phys: frame,
    };

    let (device, interrupt, seen) = read(root, number, page)?;
    step("device_stop", device_stop(&device))?;
    let after = interrupt_wait(&interrupt, seen, Deadline::NEVER);
    check("a wait after the stop", after, Err(AxiomError::NotFound))?;
    let ended = device_wait(&device, Deadline::NEVER);
    check("the teardown", ended.is_ok(), true)?;

    let (device, interrupt, _) = read(root, number, page)?;
    core::mem::forget((device, interrupt));
    Ok(())
}

pub(super) fn map(memory: Handle) -> Result<*mut u8, Failure> {
    let request = MapRequest {
        object: memory.to_raw().into(),
        length: user::PAGE_SIZE,
        permissions: Permissions::READ_WRITE.bits(),
        maximum: Permissions::READ_WRITE.bits(),
        ..MapRequest::default()
    };
    let space = step("address_space_self", AddressSpace::own())?;
    let address = step("address_space_map", space.map(&request))?;
    // The mapping needs no handle.
    close_quietly(memory);
    Ok(ptr::with_exposed_provenance_mut(
        usize::try_from(address).unwrap_or(0),
    ))
}

/// Takes the disk and reads the sector three times. Returns the device, its interrupt, and
/// how many deliveries there were.
fn read(
    root: &OwnedHandle,
    number: u64,
    page: DmaPage,
) -> Result<(OwnedHandle, OwnedHandle, u64), Failure> {
    let device = step("device_assign", device_assign(root, number))?;
    step("device_wait", device_wait(&device, Deadline::NEVER))?;
    step("device_start", device_start(&device))?;
    let interrupt = step("interrupt_create", interrupt_create(&device, ENTRY.into()))?;
    let second = interrupt_create(&device, ENTRY.into()).map(|_| ());
    check("a second one", second, Err(AxiomError::AlreadyExists))?;

    let registers = Registers::map(&device)?;
    let mut disk = Disk::set_up(&registers, page)?;
    let mut seen = 0;
    for _ in 0..3 {
        disk.begin_read()?;
        seen = step(
            "interrupt_wait",
            interrupt_wait(&interrupt, seen, Deadline::after(PATIENCE)),
        )?;
        disk.end_read()?;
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
            limit: 8,
            minimum: 3,
            page,
        };
        let (size, notify) = transport.setup_queue(&setup).map_err(different)?;
        // SAFETY: the page is mapped for good, only this program uses it, and the test says
        // where it is for the disk, which looks at it from `ready` on.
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

    pub(super) fn begin_read(&mut self) -> Result<(), Failure> {
        const TYPE_READ: u64 = 0;
        // SAFETY: the page is this program's, and the disk has no request.
        unsafe { dma::write64(self.page, HEADER, TYPE_READ) };
        // SAFETY: as above.
        unsafe { dma::write64(self.page, HEADER + 8, SECTOR) };
        // SAFETY: as above.
        unsafe { dma::write8(self.page, STATUS, NO_STATUS) };
        // SAFETY: as above.
        unsafe { dma::write64(self.page, DATA, 0) };

        let part = |offset: usize, len, device_writes| Buffer {
            addr: self.page.phys + offset as u64,
            len,
            device_writes,
        };
        let request = [
            part(HEADER, 16, false),
            part(DATA, SECTOR_SIZE, true),
            part(STATUS, 1, true),
        ];
        self.queue
            .add(&request)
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
        check("the status of the read", status, 0)?;

        for (offset, wanted) in (DATA..DATA + SECTOR_SIZE as usize).zip(pattern()) {
            // SAFETY: as above.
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
