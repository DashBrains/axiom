//! `test-exceptions` (interactive): the entries from ring 3 and the returns to it
//! (ADR 0050).
//!
//! The harness boots the image once for each step and sends its number. Before the kernel
//! sets up the CPU, a hook sets the registers that let programs enter the kernel. In this
//! image an NMI comes before the first instruction of every system call.
//!
//! - **Faults:** each kind of fault, with AC, NT, DF, and TF set by the program, has its class, address,
//!   vector, and error, and the `wait` of today shows the value it always had.
//! - **Registers:** a program finds its registers and flags unchanged after calls, ticks,
//!   and the interrupts of devices. Every handler starts without the program's flags.
//! - **Marks:** a mark that comes directly before the last look stops the thread at the
//!   return from each kind of entry, and before its first instruction.
//! - **Refused returns:** a frame that the CPU does not take ends only its process.
//! - **In the kernel:** the same is fatal, and so are a debug trap and a machine check,
//!   which report also without a stack.
//! - **On an emergency stack:** an NMI, a machine check, and a double fault that interrupt a
//!   program report by name too, and none of them can go back to it. A debug trap at the
//!   return to a program is as fatal as any other one in the kernel.

#![expect(clippy::expect_used, reason = "a QEMU test case fails by panicking")]

use abi::{Rights, syscall, user};
use alloc::format;
use core::sync::atomic::{AtomicBool, Ordering};

use crate::arch;
use crate::arch::paging::UserAddress;
use crate::arch::testing::exceptions::{self, ENDED, Emergency, Event, Gates, Record, Registers};
use crate::arch::testing::programs::{self, Program};
use crate::memory::{self, Pages};
use crate::process::usermode::{self, CODE_BASE, UserContext};
use crate::process::{self, ProgramImage, UserReturn, loader};
use crate::scheduler::{self, clock};
use crate::tests::checks::Checks;
use crate::tests::{counts, hooks, read_step};

/// The page that `steady` shares with the test, and its words.
const PAGE: u64 = user::WINDOW_START + 0x60_0000;
const END: u64 = PAGE;
const ROUNDS: u64 = PAGE + 8;
/// How often each kind of interrupt has to find a program.
const INTERRUPTS: u32 = 20;
/// How long a check waits for an interrupt or a turn.
const PATIENCE_TICKS: u64 = 2_000;

pub(super) fn run() {
    match read_step("exceptions") {
        b'1' => programs_and_entries(),
        b'2' => exceptions::damaged_return_to_kernel(),
        b'3' => exceptions::debug_without_stack(),
        b'4' => exceptions::machine_check_without_stack(),
        b'5' => stop_in_program(Emergency::Nmi),
        b'6' => stop_in_program(Emergency::MachineCheck),
        b'7' => stop_in_program(Emergency::DoubleFault),
        b'8' => stop_in_program(Emergency::ReturningNmi),
        b'9' => stop_in_program(Emergency::DebugAtReturn),
        b'a' => super::fault_negative::run(),
        other => panic!("no step {other}"),
    }
}

fn programs_and_entries() {
    let mut c = Checks::new("exceptions");
    assert_eq!(usermode::run_hello(), Ok(UserReturn::Exited(7)));
    exceptions::device_vectors();
    let baseline = counts();

    c.check("the kernel sets the registers for entries itself")
        .equals(exceptions::registers(), Registers::wanted());
    c.check("each gate turns interrupts off, two are for programs, four have a stack")
        .equals(exceptions::gates(), Gates::WANTED);
    faults(&mut c);
    c.check("an NMI before the syscall stub switches stacks sees masked flags")
        .equals(
            exceptions::syscall_early_nmis() >= 1,
            exceptions::has_syscall(),
        );
    steady_programs(&mut c);
    interrupted_call(&mut c);
    marks(&mut c);
    refused_returns(&mut c);
    let image = loader::boot_program("fault-stack").expect("fault stack program");
    let stack = process::spawn(ProgramImage::Elf(image), &[]).expect("load fault stack");
    process::start(stack).expect("start fault stack");
    c.check("a handler grows a stack and preserves all registers across stops")
        .equals(process::wait(stack), Ok(UserReturn::Exited(0)));
    crate::objects::close_kernel_handle(stack).expect("close fault stack");

    c.check("a program runs after all of them")
        .equals(usermode::run_hello(), Ok(UserReturn::Exited(7)));
    c.check("the registers for entries are as before")
        .equals(exceptions::registers(), Registers::wanted());
    c.check("counts at baseline").equals(counts(), baseline);
    c.finish();
}

fn start(program: Program, args: [u64; 4]) -> UserContext {
    let mut context = UserContext::new().expect("context");
    context.start(program, args).expect("start");
    context
}

/// The kernel must stop before the program ends.
fn stop_in_program(emergency: Emergency) -> ! {
    let (program, argument) = exceptions::emergency_program(emergency);
    let end = start(program, [argument, 0, 0, 0]).wait();
    unreachable!("the kernel goes on after {emergency:?}: {end:?}");
}

fn faults(c: &mut Checks) {
    for expected in &exceptions::faults() {
        let program = Program::Flagged(expected.program);
        let end = start(program, [expected.argument, 0, 0, 0]).wait();
        let Ok(UserReturn::Fault(fault)) = end else {
            panic!("{:?} does not fault: {end:?}", expected.program);
        };

        let name = format!("{:?} with foreign flags set is contained", expected.program);
        c.check(&name)
            .equals(Record::of(fault), expected.record(fault));
    }
}

/// A program that keeps its registers, and the page with its words.
struct Steady {
    context: UserContext,
    root: u64,
}

impl Steady {
    /// Calculates only.
    fn calculating() -> Self {
        Self::start(0)
    }

    /// Makes a call in each round.
    fn calling() -> Self {
        Self::start(1)
    }

    fn start(call: u64) -> Self {
        let mut context = UserContext::new().expect("context");
        context
            .map(PAGE, Pages::new(1).expect("a page"))
            .expect("map the page");
        context
            .start(Program::Steady, [PAGE, call, 0, 0])
            .expect("start");
        let root = context.root().expect("root");
        Self { context, root }
    }

    fn address(&self, virt: u64) -> UserAddress {
        UserAddress {
            root: self.root,
            virt,
        }
    }

    /// The page goes with the program, so one that has ended is a failure.
    fn rounds(&self) -> u64 {
        let end = self.context.try_wait().expect("try_wait");
        assert!(end.is_none(), "ended early: {end:?}");

        let mut word = [0; 8];
        memory::read_user(self.address(ROUNDS), &mut word).expect("the page is mapped");
        u64::from_le_bytes(word)
    }

    fn end(&self) -> UserReturn {
        memory::write_user(self.address(END), &1_u64.to_le_bytes()).expect("the page is mapped");
        self.context.wait().expect("wait")
    }
}

/// Lets the programs run until `done` holds.
fn run_until(what: &str, mut done: impl FnMut() -> bool) {
    let end = clock::ticks() + PATIENCE_TICKS;
    while !done() {
        assert!(clock::ticks() < end, "{what} takes too long");
        scheduler::kernel_yield();
    }
}

/// One program only calculates, and one makes a call in each round. Every kind of
/// interrupt comes while they run.
fn steady_programs(c: &mut Checks) {
    let programs = [Steady::calculating(), Steady::calling()];
    let [serial, error, message] = exceptions::device_vectors();
    let kinds = [exceptions::TIMER, serial, error, message, syscall::VECTOR];
    let before = kinds.map(|vector| exceptions::entries(vector)[1]);
    let nmis = exceptions::early_nmis();
    let rounds = programs.each_ref().map(Steady::rounds);

    let interrupts_have_come = || {
        let have_come = kinds
            .iter()
            .zip(before)
            .all(|(&vector, before)| exceptions::entries(vector)[1] >= before + INTERRUPTS);
        let have_run = programs
            .iter()
            .zip(rounds)
            .all(|(program, before)| program.rounds() > before);
        have_come && have_run
    };
    exceptions::with_device_interrupts(|| {
        run_until("an interrupt of each kind", interrupts_have_come);
    });

    let ends = programs.each_ref().map(Steady::end);
    c.check("registers and flags stay across calls and every kind of interrupt")
        .equals(ends, [UserReturn::Exited(0); 2]);
    c.check("an NMI before a system call has saved anything leaves it alone")
        .equals(exceptions::early_nmis() >= nmis + INTERRUPTS, true);
}

/// The timer interrupts a system call, which goes on.
fn interrupted_call(c: &mut Checks) {
    let mut context = UserContext::new().expect("context");
    let console = context.delegate_console(Rights::WRITE).expect("console");
    let [in_kernel, _] = exceptions::entries(exceptions::TIMER);
    static HAS_WAITED: AtomicBool = AtomicBool::new(false);
    hooks::arm(1, || {
        assert!(!scheduler::is_kernel_thread(), "a call of the program");
        assert!(
            arch::interrupts_enabled(),
            "a system call runs with interrupts off (E2)"
        );
        // The harness ends a boot in which no tick comes.
        let end = clock::ticks() + 2;
        while clock::ticks() < end {
            core::hint::spin_loop();
        }
        HAS_WAITED.store(true, Ordering::Relaxed);
    });

    let result = context.run(Program::Hello, [u64::from(console.to_raw()), 0, 0, 0]);
    let [now, _] = exceptions::entries(exceptions::TIMER);
    c.check("a system call goes on after the timer has interrupted it")
        .equals(
            (
                result,
                HAS_WAITED.load(Ordering::Relaxed),
                now >= in_kernel + 2,
            ),
            (Ok(UserReturn::Exited(7)), true, true),
        );
}

/// Starts a program with an event at its first return after `vector`, which is 0
/// for its first instruction, and returns how it ended, whether the event has happened,
/// and how often it was in ring 3 later.
fn run_with(vector: u8, event: Event) -> (UserReturn, bool, u32) {
    // A tick rarely finds a program that calls all the time.
    let program = if vector == exceptions::TIMER {
        Steady::calculating()
    } else {
        Steady::calling()
    };
    exceptions::arm(program.context.slot().expect("slot"), vector, event);
    let mut end = None;
    run_until("the end of a program", || {
        end = program.context.try_wait().expect("try_wait");
        end.is_some()
    });
    let (has_happened, returns) = exceptions::disarm();
    (end.expect("it has ended"), has_happened, returns)
}

fn marks(c: &mut Checks) {
    let [serial, error, message] = exceptions::device_vectors();
    for (name, vector) in [
        ("before its first instruction", 0),
        ("at the return from a system call", syscall::VECTOR),
        ("at the return from a tick", exceptions::TIMER),
        ("at the return from the serial interrupt", serial),
        ("at the return from an error of the APIC", error),
        ("at the return from an interrupt of a device", message),
    ] {
        let end = exceptions::with_device_interrupts(|| run_with(vector, Event::End));
        c.check(&format!("a mark stops a thread {name}"))
            .equals(end, (UserReturn::Exited(ENDED), true, 0));
    }
}

fn refused_returns(c: &mut Checks) {
    let start = CODE_BASE + programs::offset(Program::Steady);
    for (at, vector) in [("first", 0), ("return from a call", syscall::VECTOR)] {
        for (what, event) in [
            ("a selector that does not exist", Event::BadSelector),
            ("a segment that is not there", Event::NoSegment),
        ] {
            let (end, has_happened, returns) = run_with(vector, event);
            let UserReturn::Fault(fault) = end else {
                panic!("{what} does not fault: {end:?}");
            };
            let ip = fault.instruction_pointer;
            let is_at_program = (start..start + user::PAGE_SIZE).contains(&ip);
            let name = format!("{what} ends its process ({at})");
            c.check(&name).equals(
                (
                    Record::of(fault),
                    (is_at_program, vector != 0),
                    (has_happened, returns),
                ),
                (
                    exceptions::refusal(event, fault),
                    (true, ip != start),
                    (true, 0),
                ),
            );
        }

        // A CPU can also load the address and refuse it at the first instruction. A tick
        // before that is one more return, so their number says nothing here.
        let (end, has_happened, _) = run_with(vector, Event::BadAddress);
        let UserReturn::Fault(fault) = end else {
            panic!("a bad address does not fault: {end:?}");
        };
        let name = format!("an address that is not canonical does so too ({at})");
        c.check(&name).equals(
            (Record::of(fault), has_happened),
            (exceptions::refusal(Event::BadAddress, fault), true),
        );
    }
}
