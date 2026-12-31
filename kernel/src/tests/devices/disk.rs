//! What the cases with resets look at: the registers of a disk, whether it works,
//! and what is left when both disks are free.

use core::sync::atomic::Ordering;

use abi::ObjectKind;
use abi::device::DeviceState;

use super::{COMMAND, Disks, Hooked, Place};
use crate::devices::block::SpareDisk;
use crate::devices::registry;
use crate::devices::reset::hooks::{HOLD, STARTS};
use crate::objects;
use crate::scheduler::Block;
use crate::tests::checks::Checks;
use crate::tests::hooks::{registrations, resources, settles};
use crate::tests::low_byte;

pub(super) const SECTOR: u64 = 5;
/// The registers that a reset clears and the kernel puts back, from the first
/// BAR to the last one.
pub(super) const BARS: [u8; 6] = [0x10, 0x14, 0x18, 0x1c, 0x20, 0x24];

/// Binds the kernel's driver to a disk that nobody owns, writes a sector, and
/// gives the disk up again.
pub(super) fn spare_disk(place: Place) -> SpareDisk {
    let mut spare = SpareDisk::bind(place.address).expect("bind the disk");
    spare.write(SECTOR, &pattern()).expect("write a sector");
    registry::release(place.address).expect("release the disk");
    spare
}

/// Lets a reset run and holds it after the step that starts it, where the device
/// needs its silence. `starts` is the count from before. No other step comes
/// first, however slow the host is.
pub(super) fn hold_after_start(starts: u64) -> Hooked {
    let has_started = settles(|| {
        let has_started = STARTS.load(Ordering::Relaxed) > starts;
        HOLD.store(has_started, Ordering::Relaxed);
        has_started
    });
    assert!(has_started, "the reset starts");
    Hooked(&HOLD)
}

pub(super) fn is_device_wait(block: Block) -> bool {
    matches!(block, Block::Device { .. })
}

#[expect(
    clippy::too_many_arguments,
    reason = "the check, its name, and what it compares"
)]
pub(super) fn settled(
    c: &mut Checks,
    disks: Disks,
    baseline: &(crate::tests::Counts, usize),
    name: &str,
) {
    assert!(
        settles(|| disks.states() == [DeviceState::Free; 2]),
        "{name}: both disks end"
    );
    c.check(name)
        .equals((&resources(), registrations()), (baseline, 0));
}

fn pattern() -> [u8; virtio_blk::SECTOR_SIZE] {
    core::array::from_fn(|index| low_byte(index).wrapping_mul(7) ^ 0x5a)
}

fn contents(disk: &mut SpareDisk) -> Option<[u8; virtio_blk::SECTOR_SIZE]> {
    let mut buffer = [0; virtio_blk::SECTOR_SIZE];
    disk.read(SECTOR, &mut buffer).ok()?;
    Some(buffer)
}

pub(super) fn bars(place: Place) -> [u32; BARS.len()] {
    BARS.map(|offset| registry::read_config(place.address, offset).expect("a known function"))
}

/// The physical address of BAR 4, which has 64 bits.
#[cfg(any(
    feature = "test-udev-blk",
    feature = "test-udev-driver",
    feature = "test-udev-negative",
    feature = "test-udev-set"
))]
pub(super) fn physical(place: Place) -> u64 {
    let [.., low, high] = bars(place);
    u64::from(high) << 32 | u64::from(low & !0xf)
}

/// The command bits that let a device answer to addresses and use memory.
pub(super) fn activity(place: Place) -> u32 {
    let active = pci::COMMAND_IO | pci::COMMAND_MEMORY | pci::COMMAND_BUS_MASTER;
    registry::read_config(place.address, COMMAND).expect("a known function") & u32::from(active)
}

/// Whether the device sends messages, as the control word of its MSI-X capability says.
#[cfg(any(
    feature = "test-udev-blk",
    feature = "test-udev-negative",
    feature = "test-udev-set"
))]
pub(super) fn takes_messages(place: Place) -> bool {
    const CAPABILITIES: u8 = 0x34;
    const MSIX: u8 = 0x11;
    const ENABLE: u32 = 1 << 31;
    let read = |offset| registry::read_config(place.address, offset).expect("a known function");
    let [mut at, ..] = read(CAPABILITIES).to_le_bytes();
    loop {
        assert_ne!(at, 0, "the disk has MSI-X");
        let header = read(at);
        let [id, next, ..] = header.to_le_bytes();
        if id == MSIX {
            return header & ENABLE != 0;
        }
        at = next;
    }
}

/// Pages in the kernel's window for device memory.
#[cfg(any(
    feature = "test-udev-blk",
    feature = "test-udev-driver",
    feature = "test-udev-set"
))]
pub(super) fn mapped_pages() -> u64 {
    let stats = crate::memory::stats().expect("memory stats");
    stats.mmio_pages
}

/// How many device objects exist.
pub(super) fn device_objects() -> usize {
    objects::stats().live(ObjectKind::Device)
}

/// The disk is usable for a new owner, and does not work for the old one.
pub(super) fn works(c: &mut Checks, place: Place, spare: &mut SpareDisk) {
    registry::claim(place.address).expect("claim the disk");
    spare.enable().expect("turn decoding on");
    c.check("the disk has forgotten its queue")
        .equals(contents(spare), None);
    spare.reinitialize().expect("set the disk up again");
    c.check("it works again and has its content")
        .equals(contents(spare), Some(pattern()));
    registry::release(place.address).expect("release the disk");
}

/// Lets everything run until the disk is free. Whether it was never ready, and
/// stopping at the start.
pub(super) fn ends_unready(place: Place) -> bool {
    let mut was_ready = false;
    let is_stopping = place.state() == DeviceState::Stopping;
    let ends = settles(|| {
        let state = place.state();
        was_ready |= state == DeviceState::Ready;
        state == DeviceState::Free
    });
    is_stopping && ends && !was_ready
}
