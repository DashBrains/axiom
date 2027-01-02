//! The root of the page tables on each CPU, and which CPUs can use one (P7, ADR 0062).
//!
//! A CPU publishes a root before and after it loads it. Before the tables of an address
//! space are freed, the kernel looks at what every CPU has published.

use core::fmt;
use cpu_state::{Confirmations, CpuIndex, Request, RootOn};
use x86_64::PhysAddr;
use x86_64::registers::control::Cr3;
use x86_64::structures::paging::PhysFrame;

use super::super::{TICK_HZ, cpu_start, gdt};
use crate::synchronization;
#[cfg(feature = "test-smp-unmap")]
use crate::tests::smp_unmap::RootStep;
use crate::{arch, console, scheduler};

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

/// Also drops translations on the asking CPU if another CPU removed entries.
/// A switch between siblings can leave the target root in CR3. Kernel code
/// cannot migrate between this reload and the request that excludes this CPU.
pub(crate) fn confirm_removal(root: u64, removed_on: u64) {
    let local = 1 << gdt::cpu_index().get();
    if removed_on & !local != 0 && active() == root {
        flush();
    }
    confirm(root);
}

/// Drops local translations and waits for every online peer CPU to confirm
/// after clearing kernel-half mappings. Holds no lock and requires interrupts on.
pub(crate) fn confirm_all() {
    flush();
    wait_confirmation(Confirmation::start_all());
}

/// Closes local ports and waits for peers that can use the changed root.
/// Callers have already made this CPU's translations safe. The wait holds
/// no lock and has interrupts on.
pub(crate) fn confirm(root: u64) {
    wait_confirmation(Confirmation::start(root));
}

fn wait_confirmation(mut pending: Confirmation) {
    while !pending.poll(console::try_write_fmt) {
        if scheduler::is_kernel_thread() {
            scheduler::work_while_waiting();
        } else {
            core::hint::spin_loop();
        }
    }
}

/// A confirmation that can be advanced between rounds of device work.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Confirmation {
    cpu: CpuIndex,
    root: u64,
    request: Request,
    retried: u64,
    last_report: u64,
    report_after: u64,
    reported: u64,
    attempted: Option<u64>,
}

impl Confirmation {
    pub(crate) fn start(root: u64) -> Self {
        synchronization::assert_no_lock("access confirmation");
        debug_assert!(
            arch::interrupts_enabled(),
            "access confirmation with interrupts off (S2)"
        );

        let cpu = gdt::cpu_index();
        super::super::without_interrupts(|| gdt::invalidate_ports(cpu));
        let started = ticks(cpu);
        let request = ROOTS.ask(RootOn { cpu, root }, |peer| {
            #[cfg(feature = "test-smp-unmap")]
            crate::tests::smp_unmap::confirmation::requested(peer);
            #[cfg(feature = "test-delegate-smp")]
            crate::tests::delegate_smp::requested(peer);
            nudge(peer);
        });
        #[cfg(feature = "test-smp-unmap")]
        crate::tests::smp_unmap::confirmation::asked(cpu, root);
        #[cfg(feature = "test-delegate-smp")]
        crate::tests::delegate_smp::asked(cpu, root);
        #[cfg(feature = "test-udev-negative")]
        crate::tests::devices::peer::asked(root);
        Self::new(RootOn { cpu, root }, request, started)
    }

    fn start_all() -> Self {
        synchronization::assert_no_lock("kernel access confirmation");
        debug_assert!(
            arch::interrupts_enabled(),
            "kernel access confirmation with interrupts off (S2)"
        );

        let cpu = gdt::cpu_index();
        let started = ticks(cpu);
        let request = ROOTS.ask_all(cpu, |peer| {
            #[cfg(feature = "test-smp")]
            crate::tests::smp::stack_confirm_requested(peer);
            nudge(peer);
        });
        #[cfg(feature = "test-smp")]
        crate::tests::smp::stack_confirm_asked(cpu);
        Self::new(RootOn { cpu, root: 0 }, request, started)
    }

    fn new(target: RootOn, request: Request, started: u64) -> Self {
        Self {
            cpu: target.cpu,
            root: target.root,
            request,
            retried: started,
            last_report: started,
            report_after: u64::from(10 * TICK_HZ),
            reported: 0,
            attempted: None,
        }
    }

    /// Polls a device's ticket. The ring accounts for a dropped report once.
    pub(crate) fn poll_device(&mut self) -> bool {
        self.poll(|args| {
            console::log(args);
            true
        })
    }

    /// Checks once, retrying nudges and diagnostics at their tick deadlines.
    pub(crate) fn poll(&mut self, report: impl FnMut(fmt::Arguments<'_>) -> bool) -> bool {
        debug_assert_eq!(
            self.cpu,
            gdt::cpu_index(),
            "confirmation moved to another CPU"
        );
        answer_on(self.cpu);
        if ROOTS.waited_for(self.request).next().is_none() {
            return true;
        }

        let now = ticks(self.cpu);
        if now != self.retried {
            for peer in ROOTS.waited_for(self.request) {
                nudge(peer);
            }
            self.retried = now;
        }
        if now.wrapping_sub(self.last_report) >= self.report_after && self.attempted != Some(now) {
            self.report(now, report);
        }
        #[cfg(feature = "test-smp-unmap")]
        crate::tests::smp_unmap::confirmation::polled(self.cpu, now);
        #[cfg(feature = "test-delegate-smp")]
        crate::tests::delegate_smp::polled(self.cpu);
        false
    }

    fn report(&mut self, now: u64, mut publish: impl FnMut(fmt::Arguments<'_>) -> bool) {
        self.attempted = Some(now);
        for peer in ROOTS.waited_for(self.request) {
            let bit = 1 << peer.get();
            if self.reported & bit != 0 {
                continue;
            }
            let root = self.root;
            if !publish(format_args!(
                "Axiom: CPU {} has not confirmed access to root {root:#x}\n",
                peer.get()
            )) {
                break;
            }
            self.reported |= bit;
            #[cfg(feature = "test-smp-unmap")]
            crate::tests::smp_unmap::confirmation::reported(peer);
        }
        if ROOTS
            .waited_for(self.request)
            .all(|peer| self.reported & (1 << peer.get()) != 0)
        {
            self.last_report = now;
            self.report_after = u64::from(60 * TICK_HZ);
            self.reported = 0;
        }
    }
}

fn ticks(cpu: CpuIndex) -> u64 {
    let now = cpu_start::ticks(cpu);
    #[cfg(feature = "test-smp-unmap")]
    let now = crate::tests::smp_unmap::confirmation::ticks(cpu, now);
    now
}

fn nudge(cpu: CpuIndex) {
    #[cfg(feature = "test-smp-unmap")]
    if crate::tests::smp_unmap::confirmation::nudge_lost(cpu) {
        return;
    }
    cpu_start::nudge(cpu);
}

/// Services a nudge, a tick, or a lock wait. It never locks and can be
/// interrupted by another answer on the same CPU.
pub(crate) fn answer() {
    let cpu = gdt::cpu_index();
    #[cfg(feature = "test-smp-unmap")]
    if crate::tests::smp_unmap::confirmation::answer_held(cpu) {
        return;
    }
    #[cfg(feature = "test-udev-negative")]
    if crate::tests::devices::peer::answer_held(cpu) {
        return;
    }
    #[cfg(feature = "test-delegate-smp")]
    if crate::tests::delegate_smp::answer_held(cpu) {
        return;
    }
    #[cfg(feature = "test-smp")]
    if crate::tests::smp::stack_confirm_held(cpu) {
        return;
    }
    answer_on(cpu);
}

fn answer_on(cpu: CpuIndex) {
    ROOTS.answer(cpu, || {
        flush();
        super::super::without_interrupts(|| gdt::invalidate_ports(cpu));
        #[cfg(feature = "test-smp-unmap")]
        crate::tests::smp_unmap::confirmation::answered(cpu);
        #[cfg(feature = "test-udev-negative")]
        crate::tests::devices::peer::answered(cpu);
        #[cfg(feature = "test-delegate-smp")]
        crate::tests::delegate_smp::answered(cpu);
        #[cfg(feature = "test-smp")]
        crate::tests::smp::stack_confirm_answered(cpu);
    });
}

fn flush() {
    let (current, flags) = Cr3::read();
    // SAFETY: reloading the active root retains every mapping. The kernel
    // disables PCIDs and global pages, so no translation survives the load.
    unsafe { Cr3::write(current, flags) };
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
    #[cfg(feature = "linux-cost-hooks")]
    crate::tests::linux_cost::root(root);

    let target = RootOn { cpu, root };
    #[cfg(feature = "test-smp-unmap")]
    let at = |step| {
        crate::tests::smp_unmap::at_root(target, step, current.start_address().as_u64());
    };
    ROOTS.load_root(target, || {
        #[cfg(feature = "test-smp-unmap")]
        at(RootStep::Loading);
        #[cfg(feature = "test-udev-negative")]
        crate::tests::devices::peer::loading(cpu, root);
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

#[cfg(any(feature = "test-cpu-start", feature = "test-smp-unmap"))]
pub(crate) fn can_use(cpu: CpuIndex, root: u64) -> bool {
    ROOTS.can_use(RootOn { cpu, root })
}
