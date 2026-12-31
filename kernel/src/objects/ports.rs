//! The port ranges of a process. Only the boot CPU schedules threads, and only its
//! bitmap can be open. OBJECTS serializes changes and the switch's view of a range.

use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use abi::AxiomError;
use cpu_state::CpuIndex;
use object_arena::ObjectId;

use super::{OBJECT_CAPACITY, ObjectArena, arena_error, with_objects};
use crate::arch::{self, PortMap, PortRange};
use crate::scheduler;

pub(crate) type Ranges = [Option<Grant>; 8];
pub(crate) const EMPTY: Ranges = [None; 8];

#[derive(Clone, Copy)]
pub(crate) struct Grant {
    device: ObjectId,
    range: PortRange,
}

/// The switch needs no object hold while there are no direct grants in the system.
/// All writes are under OBJECTS on the sole CPU that runs programs.
static OPEN: AtomicUsize = AtomicUsize::new(0);
/// The scheduler can skip the object hold even while some other process has ports.
/// The owner updates the hint under OBJECTS before a switch can see the list.
static OWNERS: [AtomicBool; OBJECT_CAPACITY] = [const { AtomicBool::new(false) }; OBJECT_CAPACITY];

fn owner_slot(process: ObjectId) -> &'static AtomicBool {
    let Some(slot) = OWNERS.get(usize::from(process.index())) else {
        panic!("a driver has an object slot");
    };
    slot
}

fn has_ports(raw: u32) -> bool {
    raw != 0 && owner_slot(ObjectId::from_raw(raw)).load(Ordering::Relaxed)
}

#[inline]
pub(crate) fn any_open() -> bool {
    OPEN.load(Ordering::Relaxed) != 0
}

fn ports(ranges: &Ranges) -> impl Iterator<Item = PortRange> {
    ranges.iter().flatten().map(|grant| grant.range)
}

pub(super) fn open(
    arena: &mut ObjectArena,
    (driver, device): (ObjectId, ObjectId),
    range: PortRange,
) -> Result<(), AxiomError> {
    let process = arena
        .get_mut(driver)
        .map_err(arena_error)?
        .as_process_mut()?;
    let ranges = &mut process.ports;

    if ranges.iter().flatten().any(|grant| grant.range == range) {
        return Err(AxiomError::AlreadyExists);
    }
    let slot = ranges
        .iter_mut()
        .find(|slot| slot.is_none())
        .ok_or(AxiomError::OutOfMemory)?;

    // This syscall runs in the driver's process. Switches already brought this
    // CPU's bitmap up to date, so opening adds only the new range.
    *slot = Some(Grant { device, range });
    owner_slot(driver).store(true, Ordering::Relaxed);
    OPEN.fetch_add(1, Ordering::Relaxed);
    arch::without_interrupts(|| {
        // SAFETY: this is the running driver's CPU, with interrupts masked.
        // Adding to its current list closes nothing. The iterators do not yield.
        unsafe {
            arch::replace_ports(
                arch::cpu_index(),
                core::iter::empty(),
                core::iter::once(range),
            )
        };
    });

    Ok(())
}

/// Takes a device's ranges from its driver's process. If the CPU has them
/// loaded, close them before returning. Other ranges stay available.
pub(super) fn close(arena: &mut ObjectArena, (driver, device): (ObjectId, ObjectId)) {
    if !any_open() {
        return;
    }
    let Ok(process) = arena
        .get_mut(driver)
        .map_err(arena_error)
        .and_then(super::Object::as_process_mut)
    else {
        panic!("the driver of a running device must have a process");
    };

    let mut closed = 0;
    let mut removed = EMPTY;
    for (slot, removed) in process.ports.iter_mut().zip(&mut removed) {
        if slot.is_some_and(|grant| grant.device == device) {
            *removed = slot.take();
            closed += 1;
        }
    }
    if closed == 0 {
        return;
    }

    let has_ports = process.ports.iter().any(Option::is_some);
    if scheduler::running_process() == Some(driver) {
        let map = if has_ports {
            PortMap::KeepEnabled
        } else {
            PortMap::Disable
        };
        arch::without_interrupts(|| {
            // SAFETY: the running CPU holds the driver's grants and masks
            // interrupts. The iterator reads a fixed list. The PCI survey
            // refuses overlapping ports of different devices.
            unsafe { arch::revoke_ports(arch::cpu_index(), ports(&removed), map) };
        });
    }
    owner_slot(driver).store(has_ports, Ordering::Relaxed);
    OPEN.fetch_sub(closed, Ordering::Relaxed);
}

/// Replaces the ranges when the CPU switches between processes with interrupts
/// off. A switch within a process keeps its current ranges.
pub(crate) fn switch(cpu: CpuIndex, from: u32, to: u32) {
    if from == to || !(has_ports(from) || has_ports(to)) {
        return;
    }

    with_objects(|arena, _| {
        let ranges = |raw| {
            arena
                .get(ObjectId::from_raw(raw))
                .ok()
                .and_then(|object| object.as_process().ok())
                .map_or(&EMPTY, |process| &process.ports)
        };
        // SAFETY: the running CPU is switching with interrupts masked. The
        // object hold gives its complete old and new lists, without yielding.
        unsafe { arch::replace_ports(cpu, ports(ranges(from)), ports(ranges(to))) };
    });
}

#[cfg(feature = "test-udev-negative")]
pub(crate) fn grant_count() -> usize {
    OPEN.load(Ordering::Relaxed)
}

/// Fills the driver's list while the test kernel is running on the CPU.
/// Only the test proxy's next syscall uses this process before teardown.
#[cfg(feature = "test-udev-negative")]
#[expect(clippy::expect_used, reason = "a QEMU test case fails by panicking")]
pub(crate) fn fill_for_test(driver: ObjectId, device: ObjectId) {
    with_objects(|arena, _| {
        let process = arena
            .get_mut(driver)
            .expect("the driver")
            .as_process_mut()
            .expect("process");
        let mut added = 0;
        for (first, slot) in (0xe000..).zip(process.ports.iter_mut().filter(|slot| slot.is_none()))
        {
            let range = PortRange::new(first..first + 1).expect("a range for the fixture");
            *slot = Some(Grant { device, range });
            added += 1;
        }
        owner_slot(driver).store(true, Ordering::Relaxed);
        OPEN.fetch_add(added, Ordering::Relaxed);
    });
}
