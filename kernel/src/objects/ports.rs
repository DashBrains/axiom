//! Process port grants change under OBJECTS. The same hold publishes a copy to
//! each of the process's scheduler slots.

use core::sync::atomic::{AtomicUsize, Ordering};

use abi::AxiomError;
use object_arena::ObjectId;

#[cfg(feature = "test-udev-negative")]
use super::with_objects;
use super::{ObjectArena, arena_error};
use crate::arch::{PortRange, PortRanges};
use crate::devices::registry::MAX_FUNCTIONS;
use crate::scheduler;

pub(crate) type Ranges = [Option<Grant>; 8];
pub(crate) const EMPTY: Ranges = [None; 8];

#[derive(Clone, Copy)]
pub(crate) struct Grant {
    device: ObjectId,
    range: PortRange,
}

/// A single fast-path check covers grants and bitmaps that still have access
/// while a revoked grant waits for confirmation. OBJECTS serializes grant
/// changes. Each CPU counts its enabled bitmap until it closes the offset.
static ACTIVITY: AtomicUsize = AtomicUsize::new(0);
const BITMAP: usize = 1 << 16;
// Each PCI function has at most one running assignment. Its driver cannot
// hold more than one process's worth of ranges for that assignment.
const _: () = assert!(MAX_FUNCTIONS * EMPTY.len() < BITMAP);
const _: () = assert!(cpu_state::MAX_CPUS <= usize::MAX / BITMAP);

pub(crate) fn ranges(grants: Ranges) -> PortRanges {
    grants.map(|grant| grant.map(|grant| grant.range))
}

/// Copies the grants to the driver's live threads in batches. It takes the
/// driver's process lock, so no caller may hold one.
#[inline(never)]
fn publish(arena: &ObjectArena, driver: ObjectId, ranges: PortRanges) {
    crate::process::for_each_live_batch(arena, driver, |batch| {
        scheduler::set_ports(driver, batch, ranges);
    });
}

#[inline]
pub(crate) fn active() -> bool {
    ACTIVITY.load(Ordering::Acquire) != 0
}

pub(crate) fn bitmap_opening() {
    ACTIVITY.fetch_add(BITMAP, Ordering::Release);
}

pub(crate) fn bitmap_closed() {
    ACTIVITY.fetch_sub(BITMAP, Ordering::Release);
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

    *slot = Some(Grant { device, range });
    let published = self::ranges(process.ports);
    publish(arena, driver, published);
    ACTIVITY.fetch_add(1, Ordering::Release);

    Ok(())
}

/// Removes a device's grants and publishes the remaining ranges. Returns
/// whether the caller must confirm the change after releasing OBJECTS.
/// The reaper stops running devices before releasing the driver process.
pub(super) fn close(arena: &mut ObjectArena, (driver, device): (ObjectId, ObjectId)) -> bool {
    let Ok(process) = arena
        .get_mut(driver)
        .map_err(arena_error)
        .and_then(super::Object::as_process_mut)
    else {
        panic!("the driver of a running device must have a process");
    };

    let mut closed = 0;
    for slot in &mut process.ports {
        if slot.is_some_and(|grant| grant.device == device) {
            *slot = None;
            closed += 1;
        }
    }
    if closed == 0 {
        return false;
    }

    let published = ranges(process.ports);
    publish(arena, driver, published);
    ACTIVITY.fetch_sub(closed, Ordering::Release);
    true
}

#[cfg(feature = "test-udev-negative")]
pub(crate) fn grant_count() -> usize {
    ACTIVITY.load(Ordering::Acquire)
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
        let published = ranges(process.ports);
        publish(arena, driver, published);
        ACTIVITY.fetch_add(added, Ordering::Release);
    });
}
