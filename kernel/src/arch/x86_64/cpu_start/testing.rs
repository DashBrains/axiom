//! Handshakes for testing the startup, nudge and halt paths.

#[cfg(feature = "test-cpu-start")]
use core::sync::atomic::AtomicU64;
#[cfg(any(feature = "test-cpu-start", feature = "test-cpu-start-late"))]
use core::sync::atomic::{AtomicBool, AtomicU8, Ordering};

use cpu_state::CpuIndex;

use super::{UP, row};
use crate::{console, memory};

#[cfg(feature = "test-cpu-start-late")]
pub(super) static LATE_CPU: AtomicU8 = AtomicU8::new(0);
#[cfg(feature = "test-cpu-start-late")]
pub(super) static PANIC_DURING_START: AtomicBool = AtomicBool::new(false);
#[cfg(feature = "test-cpu-start-late")]
pub(super) static LATE_WAITING: AtomicBool = AtomicBool::new(false);
#[cfg(feature = "test-cpu-start-late")]
pub(super) static LATE_CONTINUE: AtomicBool = AtomicBool::new(false);
#[cfg(feature = "test-cpu-start-late")]
pub(super) static LATE_REJECTED: AtomicBool = AtomicBool::new(false);

#[cfg(feature = "test-cpu-start")]
pub(super) static BOOT_ROOT: AtomicU64 = AtomicU64::new(0);
#[cfg(feature = "test-cpu-start")]
static ENTERED: AtomicU8 = AtomicU8::new(0);
#[cfg(feature = "test-cpu-start")]
static NUDGED: AtomicU8 = AtomicU8::new(0);
#[cfg(feature = "test-cpu-start")]
static COMMAND: AtomicU8 = AtomicU8::new(0);
#[cfg(feature = "test-cpu-start")]
static PCI_HELD: AtomicBool = AtomicBool::new(false);
#[cfg(feature = "test-cpu-start")]
const PANIC: u8 = 1;
#[cfg(feature = "test-cpu-start")]
const HOLD_PCI: u8 = 2;
#[cfg(feature = "test-cpu-start")]
const PANIC_BOTH: u8 = 3;
#[cfg(feature = "test-cpu-start")]
const CHECK_TIMER: u8 = 4;
#[cfg(feature = "test-cpu-start")]
const PRINT: u8 = 5;
#[cfg(feature = "test-cpu-start")]
static CONSOLE_WAITER: AtomicBool = AtomicBool::new(false);
#[cfg(feature = "test-cpu-start")]
const STACK_BYTES: u64 = 16 * 1024;
#[cfg(feature = "test-cpu-start")]
static TIMER_OBSERVED: AtomicBool = AtomicBool::new(false);
#[cfg(feature = "test-cpu-start")]
static PANIC_READY: AtomicBool = AtomicBool::new(false);
#[cfg(feature = "test-cpu-start")]
static PANIC_GO: AtomicBool = AtomicBool::new(false);

#[cfg(any(feature = "test-cpu-start", feature = "test-cpu-start-late"))]
pub(in crate::arch) fn note_nudge() {
    #[cfg(feature = "test-cpu-start-late")]
    if PANIC_DURING_START.load(Ordering::Relaxed) {
        panic!("cpu-start: panic while a CPU is starting");
    }
    #[cfg(feature = "test-cpu-start")]
    {
        let cpu = super::gdt::cpu_index();
        NUDGED.fetch_or(1 << cpu.get(), Ordering::Release);
        match COMMAND.load(Ordering::Acquire) {
            PANIC => panic!("cpu-start: panic on a secondary CPU"),
            CHECK_TIMER => {
                if let Some(local) = super::super::interrupts::mapped_local() {
                    local.unmask_timer();
                }
            }
            PANIC_BOTH => {
                PANIC_READY.store(true, Ordering::Release);
                while !PANIC_GO.load(Ordering::Acquire) {
                    core::hint::spin_loop();
                }
                panic!("cpu-start: simultaneous panic");
            }
            _ => {}
        }
    }
}

#[cfg(feature = "test-cpu-start")]
pub(in crate::arch::x86_64) fn note_tick(cpu: CpuIndex, local: &super::LocalApic) {
    if cpu != CpuIndex::BOOT && COMMAND.load(Ordering::Acquire) == CHECK_TIMER {
        local.mask_timer();
        TIMER_OBSERVED.store(true, Ordering::Release);
    }
}

#[cfg(feature = "test-cpu-start")]
pub(super) fn after_idle() {
    match COMMAND.load(Ordering::Acquire) {
        HOLD_PCI => crate::devices::registry::hold_pci_for_cpu_start(|| {
            PCI_HELD.store(true, Ordering::Release);
            loop {
                core::hint::spin_loop();
            }
        }),
        PRINT if super::gdt::cpu_index().get() == 2 => {
            console::println!("cpu-start: waiting writer returned");
        }
        _ => {}
    }
}

#[cfg(feature = "test-cpu-start")]
pub(crate) fn note_lock_wait() {
    if COMMAND.load(Ordering::Relaxed) == PRINT && super::gdt::cpu_index().get() == 2 {
        CONSOLE_WAITER.store(true, Ordering::Release);
    }
}

#[cfg(feature = "test-cpu-start")]
pub(super) fn entered(local: &super::LocalApic, cpu: CpuIndex) {
    assert_eq!(super::gdt::cpu_index(), cpu);
    assert_eq!(local.id(), Ok(row(cpu).id.load(Ordering::Relaxed)));
    let sp: usize;
    // SAFETY: RSP is read without changing the stack or anything it points to.
    unsafe {
        core::arch::asm!("mov {sp}, rsp", sp = out(reg) sp, options(nomem, nostack, preserves_flags))
    };
    let top = crate::process::usermode::idle_stack_top(cpu);
    assert!((top - STACK_BYTES..top).contains(&(sp as u64)));
    let root = super::roots::active();
    assert_eq!(root, BOOT_ROOT.load(Ordering::Relaxed));
    assert!(super::roots::can_use(cpu, root));
    assert!(crate::scheduler::is_secondary_idle());
    local.mask_timer();
    ENTERED.fetch_or(1 << cpu.get(), Ordering::Release);
}

fn check_rows(expected_up: usize) {
    assert_eq!(
        CpuIndex::all()
            .filter(|&cpu| row(cpu).state() == UP)
            .count(),
        expected_up
    );
}

#[cfg(feature = "test-cpu-start")]
pub(crate) fn run(step: u8) {
    let expected = match step {
        b'1' => 1,
        b'2' | b'5' | b'7' | b'8' => 2,
        b'6' => 3,
        b'3' | b'4' => 8,
        _ => panic!("cpu-start: unknown test step {step}"),
    };
    check_rows(expected);
    assert_eq!(memory::cpu_start_reserved(), 0);

    let secondaries = CpuIndex::all().skip(1).take(expected - 1);
    let mut mask = 0;
    for cpu in secondaries {
        assert_eq!(row(cpu).state(), UP);
        let top = crate::process::usermode::idle_stack_top(cpu);
        assert!(memory::translate(top - STACK_BYTES).is_some());
        assert!(memory::translate(top - STACK_BYTES - super::super::paging::PAGE_SIZE).is_none());
        mask |= 1 << cpu.get();
        super::nudge(cpu);
    }
    assert_eq!(ENTERED.load(Ordering::Acquire), mask);
    while NUDGED.load(Ordering::Acquire) != mask {
        core::hint::spin_loop();
    }
    console::println!("cpu-start: {expected} CPUs, startup frames returned, nudges seen");

    let Some(other) = CpuIndex::new(1) else {
        panic!("cpu-start: no slot for a secondary CPU");
    };
    match step {
        b'2' => {
            // A tick on the secondary cannot advance the clock while the boot CPU is masked.
            x86_64::instructions::interrupts::without_interrupts(|| {
                let now = crate::scheduler::clock::ticks();
                COMMAND.store(CHECK_TIMER, Ordering::Release);
                super::nudge(other);
                while !TIMER_OBSERVED.load(Ordering::Acquire) {
                    core::hint::spin_loop();
                }
                assert!(row(other).ticks.load(Ordering::Relaxed) > 0);
                assert_eq!(crate::scheduler::clock::ticks(), now);
            });
            console::println!("cpu-start: the secondary timer did not advance the system clock");
        }
        b'5' => panic!("cpu-start: panic on the boot CPU"),
        b'6' => console::hold_for_cpu_start(|| {
            let Some(writer) = CpuIndex::new(2) else {
                panic!("cpu-start: no slot for the waiting writer");
            };
            COMMAND.store(PRINT, Ordering::Release);
            super::nudge(writer);
            while !CONSOLE_WAITER.load(Ordering::Acquire) {
                core::hint::spin_loop();
            }
            COMMAND.store(PANIC, Ordering::Release);
            super::nudge(other);
            loop {
                core::hint::spin_loop();
            }
        }),
        b'7' => {
            use crate::devices::registry;
            use object_arena::ObjectId;

            let Some(function) = registry::functions().next() else {
                panic!("cpu-start: no PCI function for the reboot check");
            };
            COMMAND.store(HOLD_PCI, Ordering::Release);
            super::nudge(other);
            while !PCI_HELD.load(Ordering::Acquire) {
                core::hint::spin_loop();
            }
            x86_64::instructions::interrupts::without_interrupts(|| {
                assert!(!registry::has_due_reset());
                let absent = ObjectId::new(0, 1);
                assert_eq!(
                    registry::state(function.address, absent),
                    abi::device::DeviceState::Ended
                );
            });
            console::println!(
                "cpu-start: idle and wait lookups completed while a secondary CPU held PCI"
            );
            console::inject_input(b"reboot\n");
            console::shell::run();
        }
        b'8' => {
            COMMAND.store(PANIC_BOTH, Ordering::Release);
            super::nudge(other);
            while !PANIC_READY.load(Ordering::Acquire) {
                core::hint::spin_loop();
            }
            PANIC_GO.store(true, Ordering::Release);
            panic!("cpu-start: simultaneous panic");
        }
        _ => {}
    }
}

#[cfg(feature = "test-cpu-start-late")]
pub(crate) fn run_late() {
    while !LATE_REJECTED.load(Ordering::Acquire) {
        core::hint::spin_loop();
    }
    assert_eq!(super::row_for_test(1).state(), super::GIVEN_UP);
    assert_eq!(super::row_for_test(2).state(), super::DIFFERS);
    assert_eq!(super::row_for_test(3).state(), UP);
    check_rows(2);
    assert_eq!(memory::cpu_start_reserved(), 5);
    console::println!("cpu-start: late CPU refused before its stack, startup frames retained");
}

#[cfg(feature = "test-cpu-start-no-frame")]
pub(crate) fn run_without_frame() {
    check_rows(1);
    assert!(
        CpuIndex::all()
            .skip(1)
            .all(|cpu| row(cpu).state() == super::ABSENT)
    );
    assert_eq!(memory::cpu_start_reserved(), 0);
    console::println!("cpu-start: no CPU started without a low frame");
}
