//! Handshakes for testing the startup, nudge and halt paths.

#[cfg(any(feature = "test-cpu-start", feature = "test-cpu-start-late"))]
use core::sync::atomic::{AtomicBool, AtomicU8, Ordering};
#[cfg(feature = "test-cpu-start")]
use core::sync::atomic::{AtomicU32, AtomicU64};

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
#[cfg(feature = "test-cpu-start")]
static STOP_STEP: AtomicU8 = AtomicU8::new(0);
#[cfg(feature = "test-cpu-start")]
static STOP_NMI_WAITING: AtomicBool = AtomicBool::new(false);
#[cfg(feature = "test-cpu-start")]
static STOP_NMI_CONTINUE: AtomicBool = AtomicBool::new(false);
#[cfg(feature = "test-cpu-start")]
static STOP_SEND_FAILED: AtomicBool = AtomicBool::new(false);
#[cfg(feature = "test-cpu-start")]
static STOP_SEND_ATTEMPTS: AtomicU32 = AtomicU32::new(0);
#[cfg(feature = "test-cpu-start")]
static PROBE_ACTIVE: AtomicBool = AtomicBool::new(false);
#[cfg(feature = "test-cpu-start")]
static PROBE_PASSED: AtomicBool = AtomicBool::new(false);
#[cfg(feature = "test-cpu-start")]
static PROBE_EXPECTED_TOP: AtomicU64 = AtomicU64::new(0);
#[cfg(feature = "test-cpu-start")]
static PROBE_SAVED_RSP: AtomicU64 = AtomicU64::new(0);
#[cfg(feature = "test-cpu-start")]
static PROBE_BOOT_SNAPSHOT: [AtomicU64; 2] = [AtomicU64::new(0), AtomicU64::new(0)];
#[cfg(feature = "test-cpu-start")]
#[repr(align(16))]
struct ProbeStack(core::cell::UnsafeCell<[u8; 4096]>);
#[cfg(feature = "test-cpu-start")]
// SAFETY: accessed only by secondary CPU 1 during its single boot-time probe
// with interrupts disabled, before CPU 1 reports `UP`.
unsafe impl Sync for ProbeStack {}
#[cfg(feature = "test-cpu-start")]
static PROBE_STACK: ProbeStack = ProbeStack(core::cell::UnsafeCell::new([0; 4096]));
/// Unmapped sentinel loaded into `rsp` before CPU 1 executes `syscall`. Any
/// push before the stub switches to `PROBE_STACK` faults immediately.
#[cfg(feature = "test-cpu-start")]
const PROBE_UNMAPPED_RSP: u64 = 0x0000_dead_beef_b000;
#[cfg(feature = "test-cpu-start")]
const PROBE_RAX: u64 = 0x1111_2222_3333_4444;
#[cfg(feature = "test-cpu-start")]
const PROBE_RBX: u64 = 0x2222_3333_4444_5555;
#[cfg(feature = "test-cpu-start")]
const PROBE_RDX: u64 = 0x3333_4444_5555_6666;
#[cfg(feature = "test-cpu-start")]
const PROBE_RSI: u64 = 0x4444_5555_6666_7777;
#[cfg(feature = "test-cpu-start")]
const PROBE_RDI: u64 = 0x5555_6666_7777_8888;
#[cfg(feature = "test-cpu-start")]
const PROBE_R8: u64 = 0x6666_7777_8888_9999;
#[cfg(feature = "test-cpu-start")]
const PROBE_R15: u64 = 0x7777_8888_9999_aaaa;
#[cfg(feature = "test-cpu-start")]
const PROBE_FLAGS: u64 = (1 << 18) | (1 << 14) | (1 << 10);
#[cfg(feature = "test-cpu-start")]
const REBOOT_WITH_PCI: u8 = b'7';
#[cfg(feature = "test-cpu-start")]
const SLOW_STOP: u8 = b'9';
#[cfg(feature = "test-cpu-start")]
const NO_ACK: u8 = b'a';
#[cfg(feature = "test-cpu-start")]
const REBOOT_PANIC: u8 = b'b';
#[cfg(feature = "test-cpu-start")]
const NO_SEND: u8 = b'c';
#[cfg(feature = "test-cpu-start")]
const PANIC_FINAL_LOOK: u8 = b'd';

#[cfg(feature = "test-cpu-start")]
pub(in crate::arch::x86_64) fn seed_controls() {
    use x86_64::registers::control::{Cr0, Cr0Flags, Cr4, Cr4Flags};

    // SAFETY: no user code runs here. AM also needs RFLAGS.AC and CPL3 to
    // affect memory accesses. The remaining bits either restrict user code
    // or permit features the kernel will turn off before using its pages.
    unsafe { Cr0::update(|flags| flags.insert(Cr0Flags::ALIGNMENT_MASK)) };
    // SAFETY: none of these bits changes the active paging mode or any mapping.
    unsafe {
        Cr4::update(|flags| {
            flags.insert(
                Cr4Flags::PAGE_GLOBAL
                    | Cr4Flags::DEBUGGING_EXTENSIONS
                    | Cr4Flags::TIMESTAMP_DISABLE,
            )
        });
    }
}

#[cfg(feature = "test-cpu-start")]
pub(super) fn check_entry() {
    use x86_64::registers::control::{Cr0, Cr0Flags};

    assert!(
        Cr0::read().contains(Cr0Flags::WRITE_PROTECT),
        "write protection at AP entry"
    );
    assert!(
        crate::scheduler::is_secondary_idle(),
        "initial secondary scheduler slot"
    );
}

#[cfg(feature = "test-cpu-start")]
pub(super) fn before_stop_nmi() {
    match STOP_STEP.load(Ordering::Acquire) {
        REBOOT_WITH_PCI | SLOW_STOP | NO_ACK | NO_SEND | PANIC_FINAL_LOOK => {
            STOP_NMI_WAITING.store(true, Ordering::Release);
            while !STOP_NMI_CONTINUE.load(Ordering::Acquire) {
                core::hint::spin_loop();
            }
        }
        _ => {}
    }
}

#[cfg(feature = "test-cpu-start")]
pub(super) fn fail_stop_send() -> bool {
    match STOP_STEP.load(Ordering::Acquire) {
        SLOW_STOP => !STOP_SEND_FAILED.swap(true, Ordering::Relaxed),
        // Only the last permitted attempt reaches the ICR in these cases.
        NO_ACK | NO_SEND => {
            STOP_SEND_ATTEMPTS.fetch_add(1, Ordering::Relaxed) + 1 < super::REBOOT_SHOTS
        }
        _ => false,
    }
}

#[cfg(feature = "test-cpu-start")]
pub(in crate::arch::x86_64) fn stop_delivery_pending() -> bool {
    let pending = STOP_STEP.load(Ordering::Relaxed) == NO_SEND
        && STOP_SEND_ATTEMPTS.load(Ordering::Relaxed) == super::REBOOT_SHOTS;
    if pending {
        console::force_write_fmt(format_args!(
            "cpu-start: holding the final ICR write pending\n"
        ));
    }
    pending
}

#[cfg(feature = "test-cpu-start")]
pub(super) fn after_stop_shot(shot: u32, waiting: u64) {
    let step = STOP_STEP.load(Ordering::Acquire);
    match (step, shot) {
        (REBOOT_WITH_PCI, 2) => {
            console::force_write_fmt(format_args!(
                "cpu-start: releasing the PCI holder after two stop shots\n"
            ));
            STOP_NMI_CONTINUE.store(true, Ordering::Release);
        }
        (SLOW_STOP, 2) | (PANIC_FINAL_LOOK, 1) => {
            console::force_write_fmt(format_args!(
                "cpu-start: waiting for the stop NMI handler\n"
            ));
            while !STOP_NMI_WAITING.load(Ordering::Acquire) {
                core::hint::spin_loop();
            }
            console::force_write_fmt(format_args!(
                "cpu-start: waiting for the stop acknowledgment\n"
            ));
            STOP_NMI_CONTINUE.store(true, Ordering::Release);
            let peer = CpuIndex::all().nth(1).unwrap_or(CpuIndex::BOOT);
            while !row(peer).halted.load(Ordering::Acquire) {
                core::hint::spin_loop();
            }
        }
        (b'5' | b'6' | b'8', 1) if waiting != 0 => {
            // These cases check NMI delivery, even if QEMU has not scheduled
            // its receiver within the first shot. The harness bounds this wait.
            console::force_write_fmt(format_args!("cpu-start: waiting for the peers to halt\n"));
            while super::unacknowledged(waiting) != 0 {
                core::hint::spin_loop();
            }
        }
        (REBOOT_PANIC, 1) => {
            STOP_STEP.store(0, Ordering::Relaxed);
            panic!("cpu-start: panic on the reboot owner");
        }
        (NO_ACK | NO_SEND, super::REBOOT_SHOTS) => {
            assert_eq!(
                STOP_SEND_ATTEMPTS.load(Ordering::Relaxed),
                super::REBOOT_SHOTS
            );
            if step == NO_ACK {
                console::force_write_fmt(format_args!(
                    "cpu-start: waiting for the final stop NMI handler\n"
                ));
                while !STOP_NMI_WAITING.load(Ordering::Acquire) {
                    core::hint::spin_loop();
                }
            }
            console::force_write_fmt(format_args!("cpu-start: all 100 reboot shots elapsed\n"));
        }
        _ => {}
    }
}

#[cfg(feature = "test-cpu-start")]
pub(super) fn before_unsent_halt() {
    if STOP_STEP.load(Ordering::Acquire) == NO_SEND {
        crate::process::stack_room::finish_direct();
        super::super::testing::exit(super::super::testing::ExitCode::Success);
    }
}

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
    if super::entry::has_syscall() {
        use x86_64::registers::control::{Efer, EferFlags};
        use x86_64::registers::model_specific::Msr;

        assert!(Efer::read().contains(EferFlags::SYSTEM_CALL_EXTENSIONS));
        // SAFETY: CPUID confirmed SYSCALL support; reading these MSRs has no side effect.
        let star = unsafe { Msr::new(super::entry::IA32_STAR).read() };
        // SAFETY: as above.
        let fmask = unsafe { Msr::new(super::entry::IA32_FMASK).read() };
        // SAFETY: as above.
        let lstar = unsafe { Msr::new(super::entry::IA32_LSTAR).read() };
        assert_eq!(star, super::entry::expected_star());
        assert_eq!(fmask, super::entry::SYSCALL_MASK);
        assert_eq!(lstar, super::entry::syscall_stub_address(cpu));
        assert_ne!(lstar, super::entry::syscall_stub_address(CpuIndex::BOOT));

        if cpu.get() == 1 {
            probe_secondary_syscall(cpu);
        }
    }
    local.mask_timer();
    ENTERED.fetch_or(1 << cpu.get(), Ordering::Release);
}

#[cfg(feature = "test-cpu-start")]
pub(in crate::arch::x86_64) fn secondary_syscall_stack_top() -> Option<u64> {
    if PROBE_ACTIVE.load(Ordering::Acquire) && super::gdt::cpu_index().get() == 1 {
        Some(PROBE_EXPECTED_TOP.load(Ordering::Acquire))
    } else {
        None
    }
}

#[cfg(feature = "test-cpu-start")]
fn probe_secondary_syscall(cpu: CpuIndex) {
    let probe_top = PROBE_STACK.0.get() as u64 + 4096;
    let (boot_k, boot_u) = super::entry::syscall_stack_snapshot(CpuIndex::BOOT);
    PROBE_BOOT_SNAPSHOT[0].store(boot_k, Ordering::Relaxed);
    PROBE_BOOT_SNAPSHOT[1].store(boot_u, Ordering::Relaxed);
    PROBE_EXPECTED_TOP.store(probe_top, Ordering::Release);
    PROBE_ACTIVE.store(true, Ordering::Release);
    // SAFETY: `cpu` is CPU 1 with interrupts disabled and no user code running;
    // `probe_top` is the 16-byte-aligned top of `PROBE_STACK`.
    unsafe { super::entry::set_syscall_stack(cpu, probe_top) };

    // SAFETY: runs on CPU 1 with interrupts masked; `handle_secondary_syscall`
    // verifies the built frame on `PROBE_STACK` and restores CPU 1's idle stack.
    unsafe { invoke_secondary_syscall() };

    PROBE_ACTIVE.store(false, Ordering::Release);
    PROBE_EXPECTED_TOP.store(0, Ordering::Release);
    assert!(
        PROBE_PASSED.load(Ordering::Acquire),
        "secondary CPU syscall probe did not run"
    );
}

#[cfg(feature = "test-cpu-start")]
pub(in crate::arch::x86_64) fn handle_secondary_syscall(frame: &super::entry::Frame) -> bool {
    if !PROBE_ACTIVE.load(Ordering::Acquire) || super::gdt::cpu_index().get() != 1 {
        return false;
    }

    assert_eq!(
        x86_64::registers::rflags::read_raw() & super::entry::SYSCALL_MASK,
        0,
        "secondary CPU syscall mask left forbidden flags"
    );
    let end = (&raw const *frame).wrapping_add(1) as u64;
    assert_eq!(end, PROBE_EXPECTED_TOP.load(Ordering::Acquire));

    let regs = frame.registers((0, 0));
    unsafe extern "C" {
        static axiom_secondary_syscall_after: u8;
    }
    let expected_rip = (&raw const axiom_secondary_syscall_after) as u64;
    assert_eq!(regs.rip, expected_rip);
    assert_eq!(regs.rcx, expected_rip);
    assert_eq!(regs.rsp, PROBE_UNMAPPED_RSP);
    assert_eq!(regs.r11 & PROBE_FLAGS, PROBE_FLAGS);
    assert_eq!(regs.rax, PROBE_RAX);
    assert_eq!(regs.rbx, PROBE_RBX);
    assert_eq!(regs.rdx, PROBE_RDX);
    assert_eq!(regs.rsi, PROBE_RSI);
    assert_eq!(regs.rdi, PROBE_RDI);
    assert_eq!(regs.r8, PROBE_R8);
    assert_eq!(regs.r15, PROBE_R15);
    assert_eq!(
        super::entry::syscall_stack_snapshot(CpuIndex::BOOT),
        (
            PROBE_BOOT_SNAPSHOT[0].load(Ordering::Relaxed),
            PROBE_BOOT_SNAPSHOT[1].load(Ordering::Relaxed),
        ),
        "secondary CPU syscall stub touched boot CPU stack block"
    );

    PROBE_PASSED.store(true, Ordering::Release);
    // SAFETY: `PROBE_SAVED_RSP` holds the saved idle-stack frame created by
    // `invoke_secondary_syscall` on CPU 1 with interrupts disabled.
    unsafe { restore_secondary_syscall_probe(PROBE_SAVED_RSP.load(Ordering::Acquire)) }
}

#[cfg(feature = "test-cpu-start")]
#[unsafe(naked)]
unsafe extern "sysv64" fn invoke_secondary_syscall() {
    core::arch::naked_asm!(
        "push rbp",
        "push rbx",
        "push r12",
        "push r13",
        "push r14",
        "push r15",
        "pushfq",
        "mov [rip + {saved_rsp}], rsp",
        "pushfq",
        "or qword ptr [rsp], {probe_flags}",
        "popfq",
        "movabs rax, {rax}",
        "movabs rbx, {rbx}",
        "movabs rdx, {rdx}",
        "movabs rsi, {rsi}",
        "movabs rdi, {rdi}",
        "movabs r8, {r8}",
        "movabs r15, {r15}",
        "movabs rsp, {unmapped_rsp}",
        "syscall",
        ".global axiom_secondary_syscall_after",
        "axiom_secondary_syscall_after:",
        "ud2",
        saved_rsp = sym PROBE_SAVED_RSP,
        probe_flags = const PROBE_FLAGS,
        rax = const PROBE_RAX,
        rbx = const PROBE_RBX,
        rdx = const PROBE_RDX,
        rsi = const PROBE_RSI,
        rdi = const PROBE_RDI,
        r8 = const PROBE_R8,
        r15 = const PROBE_R15,
        unmapped_rsp = const PROBE_UNMAPPED_RSP,
    )
}

#[cfg(feature = "test-cpu-start")]
#[unsafe(naked)]
unsafe extern "sysv64" fn restore_secondary_syscall_probe(saved_rsp: u64) -> ! {
    core::arch::naked_asm!(
        "mov rsp, rdi",
        "popfq",
        "pop r15",
        "pop r14",
        "pop r13",
        "pop r12",
        "pop rbx",
        "pop rbp",
        "ret",
    )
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
        b'2' | b'5' | b'7' | b'8' | SLOW_STOP | NO_ACK | REBOOT_PANIC | NO_SEND
        | PANIC_FINAL_LOOK => 2,
        b'6' => 3,
        b'3' | b'4' => 8,
        _ => panic!("cpu-start: unknown test step {step}"),
    };
    check_rows(expected);
    use x86_64::registers::control::{Cr0, Cr0Flags, Cr4, Cr4Flags};
    assert!(!Cr0::read().contains(Cr0Flags::ALIGNMENT_MASK));
    assert!(!Cr4::read().intersects(
        Cr4Flags::PAGE_GLOBAL | Cr4Flags::DEBUGGING_EXTENSIONS | Cr4Flags::TIMESTAMP_DISABLE,
    ));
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
    if expected >= 2 && super::entry::has_syscall() {
        assert!(
            PROBE_PASSED.load(Ordering::Acquire),
            "secondary CPU syscall probe must pass"
        );
    }
    let mut stubs = [0_u64; cpu_state::MAX_CPUS];
    for (cpu, slot) in CpuIndex::all().zip(&mut stubs) {
        *slot = super::entry::syscall_stub_address(cpu);
    }
    for (index, &address) in stubs.iter().enumerate() {
        for &other in stubs.iter().skip(index + 1) {
            assert_ne!(address, other, "every CPU has its own syscall stub");
        }
    }
    console::println!("cpu-start: waiting for the startup nudges");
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
                console::println!("cpu-start: waiting for the secondary timer");
                while !TIMER_OBSERVED.load(Ordering::Acquire) {
                    core::hint::spin_loop();
                }
                assert!(row(other).ticks.load(Ordering::Relaxed) > 0);
                assert_eq!(crate::scheduler::clock::ticks(), now);
            });
            console::println!("cpu-start: the secondary timer did not advance the system clock");
        }
        b'5' => {
            STOP_STEP.store(step, Ordering::Release);
            panic!("cpu-start: panic on the boot CPU");
        }
        b'6' => console::hold_for_test(|| {
            let Some(writer) = CpuIndex::new(2) else {
                panic!("cpu-start: no slot for the waiting writer");
            };
            COMMAND.store(PRINT, Ordering::Release);
            super::nudge(writer);
            console::force_write_fmt(format_args!(
                "cpu-start: waiting for the console contender\n"
            ));
            while !CONSOLE_WAITER.load(Ordering::Acquire) {
                core::hint::spin_loop();
            }
            console::log(format_args!("cpu-start: queued before panic one\n"));
            console::log(format_args!("cpu-start: queued before panic two\n"));
            for number in 0..16 {
                console::log(format_args!("cpu-start: pending record {number}\n"));
            }
            STOP_STEP.store(step, Ordering::Release);
            COMMAND.store(PANIC, Ordering::Release);
            console::force_write_fmt(format_args!("cpu-start: waiting for the secondary panic\n"));
            super::nudge(other);
            loop {
                core::hint::spin_loop();
            }
        }),
        REBOOT_WITH_PCI => crate::tests::prepare_reboot_under_pci_lock(|| {
            STOP_STEP.store(step, Ordering::Release);
            use crate::devices::registry;
            use object_arena::ObjectId;

            let Some(function) = registry::functions().next() else {
                panic!("cpu-start: no PCI function for the reboot check");
            };
            COMMAND.store(HOLD_PCI, Ordering::Release);
            super::nudge(other);
            console::println!("cpu-start: waiting for the PCI holder");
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
        }),
        b'8' => {
            STOP_STEP.store(step, Ordering::Release);
            COMMAND.store(PANIC_BOTH, Ordering::Release);
            super::nudge(other);
            console::println!("cpu-start: waiting for the peer at simultaneous panic");
            while !PANIC_READY.load(Ordering::Acquire) {
                core::hint::spin_loop();
            }
            PANIC_GO.store(true, Ordering::Release);
            panic!("cpu-start: simultaneous panic");
        }
        SLOW_STOP | NO_ACK | REBOOT_PANIC | NO_SEND => {
            STOP_STEP.store(step, Ordering::Release);
            super::super::reboot();
        }
        PANIC_FINAL_LOOK => {
            STOP_STEP.store(step, Ordering::Release);
            panic!("cpu-start: panic at the last halt check");
        }
        _ => {}
    }
}

#[cfg(feature = "test-cpu-start-late")]
pub(crate) fn run_late() {
    check_settings();
    if LATE_CPU.load(Ordering::Relaxed) == 0 {
        assert_eq!(super::row_for_test(1).state(), super::DIFFERS);
        assert_eq!(super::row_for_test(2).state(), super::DIFFERS);
        assert_eq!(super::row_for_test(3).state(), super::DIFFERS);
        check_rows(3);
        assert_eq!(memory::cpu_start_reserved(), 0);
        console::println!("cpu-start: only differences, startup frames returned");
        return;
    }
    console::println!("cpu-start: waiting for the late CPU to refuse its stack");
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

#[cfg(feature = "test-cpu-start-late")]
fn check_settings() {
    let Some(&boot) = super::BOOT_SETTINGS.get() else {
        panic!("cpu-start: no reference settings");
    };
    assert_eq!(boot.difference(&boot), 0);
    for (settings, expected) in [
        (
            super::Settings {
                cr0: boot.cr0 ^ 1,
                ..boot
            },
            2,
        ),
        (
            super::Settings {
                cr4: boot.cr4 ^ 1,
                ..boot
            },
            2,
        ),
        (
            super::Settings {
                efer: boot.efer ^ 1,
                ..boot
            },
            2,
        ),
        (
            super::Settings {
                pat: boot.pat ^ 1,
                ..boot
            },
            3,
        ),
        (
            super::Settings {
                sysenter_cs: Some(u64::MAX),
                ..boot
            },
            4,
        ),
        (
            super::Settings {
                mxcsr_mask: boot.mxcsr_mask ^ 1,
                ..boot
            },
            5,
        ),
        (super::Settings { apic: None, ..boot }, 6),
    ] {
        assert_eq!(settings.difference(&boot), expected);
    }

    assert_eq!(boot.star.is_some(), super::entry::has_syscall());
    assert_eq!(boot.fmask.is_some(), super::entry::has_syscall());
    let with_syscall = super::Settings {
        star: Some(super::entry::expected_star()),
        fmask: Some(super::entry::SYSCALL_MASK),
        ..boot
    };
    let no_syscall = super::Settings {
        star: None,
        fmask: None,
        ..boot
    };
    for (candidate, baseline, expected) in [
        (
            super::Settings {
                star: Some(super::entry::expected_star() ^ 1),
                ..with_syscall
            },
            &with_syscall,
            8,
        ),
        (
            super::Settings {
                fmask: Some(super::entry::SYSCALL_MASK ^ 1),
                ..with_syscall
            },
            &with_syscall,
            8,
        ),
        (no_syscall, &with_syscall, 8),
        (with_syscall, &no_syscall, 8),
        (no_syscall, &no_syscall, 0),
        (with_syscall, &with_syscall, 0),
    ] {
        assert_eq!(candidate.difference(baseline), expected);
    }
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
