//! The root of the page tables on each CPU, and which CPUs can use one (P7, ADR 0062).
//!
//! A CPU publishes a root before and after it loads it. Before the tables of an address
//! space are freed, the kernel looks at what every CPU has published.

use cpu_state::{Confirmations, CpuIndex, RootOn};
use x86_64::PhysAddr;
use x86_64::registers::control::Cr3;
use x86_64::structures::paging::PhysFrame;

use super::super::gdt;
#[cfg(feature = "test-smp-unmap")]
use crate::tests::smp_unmap::RootStep;

/// The roots that every CPU has published.
static ROOTS: Confirmations = Confirmations::new();

/// The root that this CPU uses.
pub(crate) fn active() -> u64 {
    let (root, _) = Cr3::read();
    root.start_address().as_u64()
}

/// Publishes the root that `cpu`, the running one, already uses. For the start of a
/// CPU, before any address space exists.
pub(in crate::arch::x86_64) fn publish_active(cpu: CpuIndex) {
    ROOTS.load_root(
        RootOn {
            cpu,
            root: active(),
        },
        || (),
    );
}

/// Whether a CPU uses `root` or is about to.
pub(super) fn is_used(root: u64) -> bool {
    debug_assert!(
        ROOTS.can_use(RootOn {
            cpu: gdt::cpu_index(),
            root: active()
        }),
        "this CPU uses a root that it has not published (P7)"
    );
    ROOTS.is_used(root)
}

/// Loads `root` into CR3 without the page-table lock (used by the scheduler
/// on every switch), and publishes it.
///
/// # Safety
///
/// A frame-aligned `root` must be the kernel's own table or a live address
/// space whose kernel half matches the kernel's, so the running code,
/// stack, and data stay mapped across the switch. `cpu` must be the CPU that runs this,
/// and it must run nothing else that loads a root meanwhile.
///
/// # Panics
///
/// If `root` is not a frame-aligned physical address. Every root comes from
/// `create_address_space` or is the kernel's own (P7), so this means the
/// scheduler's state is corrupt; carrying on would validate user pointers
/// against an address space that is not the active one.
pub(crate) unsafe fn switch_root(cpu: CpuIndex, root: u64) {
    let frame = PhysAddr::try_new(root)
        .ok()
        .and_then(|phys| PhysFrame::from_start_address(phys).ok());
    let Some(frame) = frame else {
        panic!("switch_root: {root:#x} is not a page-table frame (P7)");
    };

    let (current, flags) = Cr3::read();
    if current == frame {
        // The CPU has published it already.
        return;
    }

    #[cfg(feature = "test-smp-unmap")]
    let at = |step| {
        crate::tests::smp_unmap::at_root(step, current.start_address().as_u64(), root);
    };
    ROOTS.load_root(RootOn { cpu, root }, || {
        #[cfg(feature = "test-smp-unmap")]
        at(RootStep::Loading);
        // SAFETY: forwarded from this function's contract; writing CR3
        // flushes every non-global TLB entry.
        unsafe { Cr3::write(frame, flags) };
        #[cfg(feature = "test-smp-unmap")]
        at(RootStep::Loaded);
    });
    #[cfg(feature = "test-smp-unmap")]
    at(RootStep::Published);
}

/// Whether a CPU uses `root` or is about to, for a test that stops a load of a root.
#[cfg(feature = "test-smp-unmap")]
pub(crate) fn is_published(root: u64) -> bool {
    ROOTS.is_used(root)
}

#[cfg(feature = "test-cpu-start")]
pub(in crate::arch::x86_64) fn can_use(cpu: CpuIndex, root: u64) -> bool {
    ROOTS.can_use(RootOn { cpu, root })
}
