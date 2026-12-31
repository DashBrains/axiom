//! The setup of the disk: what it says about itself, its registers, its memory, and its
//! interrupt.

use core::cell::Cell;
use core::time::Duration;

use disk_protocol::Exit;
use pci::{Address, ConfigRead, Register, VirtioStructure, VirtioStructures};
use user_runtime::abi::device::{
    BAR_MEMORY, DeviceInfo, DeviceState, PIN_DEVICE_READS, PIN_DEVICE_WRITES,
};
use user_runtime::abi::{AxiomError, Rights, user};
use user_runtime::{
    Deadline, OwnedHandle, device_config_read, device_info, device_memory, device_pin,
    device_start, device_wait, interrupt_create, memory,
};
use virtio_blk::{DATA_PAGES, DmaPage, Error, Pages, Regions, Registers, VirtioBlk, common};

use crate::interrupt::InterruptWait;
use crate::mapping::map;

const VIRTIO_VENDOR: u16 = 0x1af4;
/// A disk that only new drivers can use, and one that old ones can use too.
const DISKS: [u16; 2] = [0x1042, 0x1001];
/// The entry of the interrupt table that the queue uses. Every table has it.
const ENTRY: u16 = 0;
/// Bytes of the disk's own configuration that the driver needs, which is its capacity.
const DISK_CONFIG: usize = 8;
/// The most that is mapped of a structure. The disk can claim a whole BAR for it.
const MAX_REGION: usize = 64 * 1024;
/// Pages that the disk uses: the queue, the header of a request, and the data.
const PAGES: usize = 2 + DATA_PAGES;
/// How long the reset by the kernel can take. It is far longer than one does.
const RESET_LIMIT: Duration = Duration::from_secs(20);

/// Takes the disk into use. It can use memory from the start on, and only that which is
/// pinned here once.
pub(crate) fn set_up(
    device: &OwnedHandle,
    (limit, notifications): (Duration, Option<u16>),
) -> Result<VirtioBlk<Region, InterruptWait>, Exit> {
    let info = device_info(device, 0).map_err(|_| Exit::Refused)?;
    if info.vendor != VIRTIO_VENDOR || !DISKS.contains(&info.device) {
        return Err(Exit::NotADisk);
    }

    let ready = device_wait(device, Deadline::after(RESET_LIMIT)).map_err(|_| Exit::Refused)?;
    if ready != DeviceState::Ready {
        return Err(Exit::DeviceGone);
    }
    device_start(device).map_err(|_| Exit::Refused)?;

    let regions = regions(device, &info)?;
    regions.notify.notifications.set(notifications);
    let pages = pages(device).map_err(|_| Exit::Refused)?;
    let interrupt = interrupt_create(device, ENTRY.into()).map_err(|_| Exit::Refused)?;
    let wait = InterruptWait::new((interrupt, ENTRY), limit);
    // SAFETY: the pages are distinct, stay mapped until the program ends, and only this value
    // uses them. `device_pin` has said where each one is for the device.
    unsafe { VirtioBlk::new(regions, pages, wait) }.map_err(|error| {
        if error == Error::Gone {
            Exit::DeviceGone
        } else {
            Exit::Setup
        }
    })
}

/// Configuration space, as far as the driver of a device can read it.
struct Config<'a> {
    device: &'a OwnedHandle,
    /// A read was refused, so what came after it means nothing.
    has_failed: bool,
}

impl ConfigRead for Config<'_> {
    fn read32(&mut self, register: Register) -> u32 {
        let value = device_config_read(self.device, 0, register.offset.into(), 4);
        self.has_failed |= value.is_err();
        // A function that is gone answers like this.
        value.unwrap_or(u32::MAX)
    }
}

/// Maps the registers where the capabilities of the disk say that they are.
fn regions(device: &OwnedHandle, info: &DeviceInfo) -> Result<Regions<Region>, Exit> {
    let mut config = Config {
        device,
        has_failed: false,
    };
    // The kernel reads the function behind the handle, whatever address is asked for.
    let found = VirtioStructures::find(&mut config, Address::default());
    if config.has_failed {
        return Err(Exit::DeviceGone);
    }
    let found = found.ok_or(Exit::NotADisk)?;

    let region = |structure, layout| Region::map((device, info), structure, layout);
    // VIRTIO 1.3 §§4.1.4.3.1, 4.1.4.4.1 and 4.1.4.6.1. The driver uses 32-bit
    // common and device fields and 16-bit notifications without NOTIFICATION_DATA.
    Ok(Regions {
        common: region(found.common, (common::LENGTH, 4))?,
        notify: region(found.notify, (size_of::<u16>(), 2))?,
        notify_multiplier: found.notify_multiplier,
        device: region(found.device, (DISK_CONFIG, 4))?,
    })
}

/// The registers of one structure.
pub(crate) struct Region {
    start: *mut u8,
    length: usize,
    /// The test can let only the first requests notify the disk, then take over.
    notifications: Cell<Option<u16>>,
}

impl Region {
    /// Maps the pages of `structure`, which must have `minimum` bytes inside a memory BAR.
    /// The kernel refuses the pages of the interrupt table, and those of another device.
    fn map(
        (device, info): (&OwnedHandle, &DeviceInfo),
        structure: VirtioStructure,
        (minimum, alignment): (usize, u64),
    ) -> Result<Self, Exit> {
        const PAGE: u64 = user::PAGE_SIZE;
        const RW: Rights = Rights::READ.union(Rights::WRITE);
        let bar = info
            .bars
            .get(usize::from(structure.bar))
            .filter(|bar| bar.flags & BAR_MEMORY != 0)
            .ok_or(Exit::NotADisk)?;
        let (offset, length) = structure
            .region_in(bar.length, minimum)
            .filter(|(offset, _)| offset.is_multiple_of(alignment))
            .ok_or(Exit::NotADisk)?;

        let length = length.min(MAX_REGION);
        let within = offset % PAGE;
        let pages = (within + length as u64).next_multiple_of(PAGE);
        let start = device_memory(device, structure.bar.into(), offset - within, pages, RW)
            .and_then(|registers| map(&registers, pages))
            .map_err(|error| {
                if error == AxiomError::NotFound {
                    Exit::DeviceGone
                } else {
                    Exit::Refused
                }
            })?;

        // An offset within a page fits every integer.
        let within = usize::try_from(within).map_err(|_| Exit::NotADisk)?;
        Ok(Self {
            start: start.wrapping_add(within),
            length,
            notifications: Cell::new(None),
        })
    }

    fn at<T>(&self, offset: usize) -> *mut T {
        assert!(
            offset.is_multiple_of(size_of::<T>())
                && offset
                    .checked_add(size_of::<T>())
                    .is_some_and(|end| end <= self.length),
            "a register outside its structure"
        );
        self.start.wrapping_add(offset).cast()
    }

    fn read<T>(&self, offset: usize) -> T {
        let register: *mut T = self.at(offset);
        // SAFETY: `at` has checked the place, and the pages stay mapped while the device runs.
        // After its end the access is a page fault, which ends the program.
        unsafe { register.read_volatile() }
    }

    fn write<T>(&self, offset: usize, value: T) {
        let register: *mut T = self.at(offset);
        // SAFETY: as in `read`. The disk uses only the memory that `device_pin` has named,
        // because the driver code tells it no other address.
        unsafe { register.write_volatile(value) }
    }
}

impl Registers for Region {
    fn read8(&self, offset: usize) -> u8 {
        self.read(offset)
    }

    fn read16(&self, offset: usize) -> u16 {
        self.read(offset)
    }

    fn read32(&self, offset: usize) -> u32 {
        self.read(offset)
    }

    fn write8(&self, offset: usize, value: u8) {
        self.write(offset, value);
    }

    fn write16(&self, offset: usize, value: u16) {
        if let Some(remaining) = self.notifications.get() {
            let Some(next) = remaining.checked_sub(1) else {
                return;
            };
            self.notifications.set(Some(next));
        }

        self.write(offset, value);
    }

    fn write32(&self, offset: usize, value: u32) {
        self.write(offset, value);
    }

    fn size(&self) -> usize {
        self.length
    }
}

/// Makes the memory of the disk and pins it. The handles go again, and the pages stay until
/// the kernel has reset the disk.
fn pages(device: &OwnedHandle) -> Result<Pages, AxiomError> {
    const PAGE: usize = virtio_blk::PAGE_SIZE;
    const BYTES: u64 = (PAGES * PAGE) as u64;
    let object = memory::create(BYTES, Rights::READ | Rights::WRITE).map(OwnedHandle::adopt)?;
    let start = map(&object, BYTES)?;

    let mut addresses = [0; PAGES];
    let access = PIN_DEVICE_READS | PIN_DEVICE_WRITES;
    device_pin(device, (&object, 0, access), &mut addresses)?;

    let mut index = 0;
    let [queue, header, data @ ..] = addresses.map(|phys| {
        let virt = start.wrapping_add(index * PAGE);
        index += 1;
        DmaPage { virt, phys }
    });
    Ok(Pages {
        queue,
        header,
        data,
    })
}
