//! Processes on all four CPUs, a migrating thread, and a remote stop.

#![expect(clippy::expect_used, reason = "a QEMU test case fails by panicking")]

use core::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

use abi::version::{self, Version};
use abi::{AxiomError, syscall, user};
use cpu_state::CpuIndex;

use super::checks::Checks;
use super::hooks::{resources, turns_until, warm_up};
use super::proxy::Proxy;
use super::smp_fixture::{Placement, cpu, mask_timer, spin_until, wake_executor_from_peer};
use crate::arch::FaultClass;
use crate::arch::paging::UserAddress;
use crate::arch::testing::{
    self,
    programs::{self, Program},
};
use crate::arch::user::UserEntry;
use crate::memory::{self, Pages};
use crate::objects::{self, ProcessState};
use crate::process::usermode::{CODE_BASE, UserContext};
use crate::process::{self, UserReturn};
use crate::scheduler::task::{Executor, Task, TaskContext};
use crate::scheduler::{self, Block, ThreadEnd, ThreadState, clock};

const PAGE: u64 = user::WINDOW_START + 0x60_0000;
const END: u64 = 0;
const SELECTOR: u64 = 8;
const ROUNDS: u64 = 16;
const MXCSR: u64 = 24;
const FAR_SLEEP: u64 = 100_000;

struct Held {
    context: UserContext,
    root: u64,
    slot: usize,
    placement: Option<Placement>,
}

enum Run {
    Spin,
    Exit,
    Sleep,
}

impl Held {
    fn start(cpu: Option<CpuIndex>, cookie: u64, run: Run) -> Self {
        let mut context = UserContext::new().expect("a process");
        let slot = context.slot().expect("its thread slot");
        let root = context.root().expect("its root");
        let mut page = Pages::new(1).expect("a page");
        let (end, sleep) = match run {
            Run::Spin => (0_u64, 0),
            Run::Exit => (1, 0),
            Run::Sleep => (0, FAR_SLEEP),
        };
        page.write(END, &end.to_le_bytes()).expect("end");
        let mxcsr = 0x1f80_u32 | (1 + u32::try_from(cookie % 3).expect("rounding mode")) << 13;
        page.write(MXCSR, &mxcsr.to_le_bytes()).expect("MXCSR");
        context.map(PAGE, page).expect("map controls");
        let placement = cpu.map(|cpu| Placement::new(slot, cpu));
        context.set_version(version::CURRENT).expect("current ABI");
        context
            .start(Program::SmpHold, [PAGE, sleep, cookie, 0])
            .expect("start");
        Self {
            context,
            root,
            slot,
            placement,
        }
    }

    fn word(&self, offset: u64) -> u64 {
        let mut bytes = [0; 8];
        memory::read_user(
            UserAddress {
                root: self.root,
                virt: PAGE + offset,
            },
            &mut bytes,
        )
        .expect("read the live program's page");
        u64::from_le_bytes(bytes)
    }

    fn release(&self) {
        memory::write_user(
            UserAddress {
                root: self.root,
                virt: PAGE + END,
            },
            &1_u64.to_le_bytes(),
        )
        .expect("release the program");
    }

    fn finish(&self) {
        self.release();
        assert_eq!(self.context.wait(), Ok(UserReturn::Exited(0)));
    }

    fn start_sibling(&self, program: Program, args: [u64; 6]) -> Placement {
        let id = process::object_id(self.context.handle()).expect("process ID");
        let entry = UserEntry {
            instruction_pointer: CODE_BASE + programs::offset(program),
            stack_pointer: PAGE + user::PAGE_SIZE,
            args,
            thread_pointer: 0,
        };
        objects::with_objects(|arena, _| {
            let thread = process::create_thread((arena, None), (id, id), abi::process::Name::EMPTY)
                .expect("create sibling");
            let slot = process::thread_ref(arena, thread).expect("sibling").slot;
            let placement = Placement::new(slot, CpuIndex::BOOT);
            process::start_thread(arena, (id, thread), (Some(&entry), None))
                .expect("start sibling");
            placement
        })
    }
}

fn all_cpus(checks: &mut Checks) {
    let [one, two, three] =
        [1, 2, 3].map(|index| Held::start(Some(cpu(index)), index as u64, Run::Spin));
    let peers = [&one, &two, &three];
    assert!(turns_until(|| peers
        .iter()
        .all(|peer| peer.word(SELECTOR) != 0)));
    let boot = Held::start(Some(CpuIndex::BOOT), 4, Run::Exit);
    assert!(turns_until(|| matches!(
        scheduler::state(boot.slot),
        ThreadState::Stopped(_)
    )));
    let records = [&boot, &one, &two, &three].map(|program| program.word(SELECTOR));
    let base = *records.first().expect("boot selector");
    for (index, record) in records.into_iter().enumerate() {
        assert_eq!(record, base + 16 * index as u64);
        let id = testing::apic_id(cpu(index)).expect("active CPU");
        for other in 0..index {
            assert_ne!(Some(id), testing::apic_id(cpu(other)));
        }
    }
    assert_eq!(boot.context.wait(), Ok(UserReturn::Exited(0)));
    for (index, peer) in (1..).zip(peers) {
        assert_eq!(scheduler::claimed_on(peer.slot), Some(cpu(index)));
        peer.finish();
    }
    assert_eq!(memory::cpu_start_reserved(), 0);
    checks.pass("four CPUs run programs on their own task registers and return the startup frames");
}

fn lone_thread(checks: &mut Checks) {
    let program = Held::start(Some(cpu(1)), 5, Run::Spin);
    assert!(turns_until(|| program.word(ROUNDS) != 0));
    let (round, switches, tick) = (
        program.word(ROUNDS),
        scheduler::switch_ins(program.slot),
        scheduler::ticks_charged(program.slot),
    );
    while scheduler::ticks_charged(program.slot) < tick + 100 {
        scheduler::kernel_yield();
    }
    assert!(program.word(ROUNDS) > round);
    assert_eq!(scheduler::claimed_on(program.slot), Some(cpu(1)));
    assert_eq!(scheduler::switch_ins(program.slot), switches);
    program.finish();
    checks.pass("one running thread keeps its CPU and switch count through 100 local ticks");
}

fn parked(program: &Held, after: u64) -> u64 {
    let mut deadline = None;
    assert!(turns_until(|| {
        if let ThreadState::Blocked(Block::Until(tick)) = scheduler::state(program.slot)
            && tick > after
            && scheduler::claimed_on(program.slot).is_none()
        {
            deadline = Some(tick);
        }
        deadline.is_some()
    }));
    deadline.expect("sleep deadline")
}

fn migrate(checks: &mut Checks) {
    let program = Held::start(Some(cpu(1)), 6, Run::Sleep);
    let placement = program.placement.as_ref().expect("placed program");
    let mut deadline = parked(&program, 0);
    for round in 1..=32 {
        let next = if round % 2 == 1 { cpu(2) } else { cpu(1) };
        let before = program.word(SELECTOR);
        placement.set(next);
        if round == 32 {
            memory::write_user(
                UserAddress {
                    root: program.root,
                    virt: PAGE + END,
                },
                &1_u64.to_le_bytes(),
            )
            .expect("release");
        }
        clock::advance_to(deadline);
        scheduler::wake_slot(program.slot);
        crate::arch::nudge(next);
        if round < 32 {
            deadline = parked(&program, deadline);
            assert_ne!(program.word(SELECTOR), before);
            assert_eq!(program.word(ROUNDS), round + 1);
        }
    }
    assert_eq!(program.context.wait(), Ok(UserReturn::Exited(0)));
    assert_eq!(scheduler::switch_ins(program.slot), 33);
    checks.pass("32 migrations preserve XMM, x87, MXCSR, and the thread pointer");
}

fn remote_end(checks: &mut Checks) {
    let target = cpu(1);
    mask_timer(target);

    let running = || {
        let program = Held::start(Some(target), 7, Run::Spin);
        assert!(turns_until(|| program.word(ROUNDS) != 0));
        assert_eq!(scheduler::ticks_charged(program.slot), 0);
        program
    };
    {
        let program = running();
        let _sibling = program.start_sibling(Program::Probe, [syscall::EXIT, 42, 0, 0, 0, 0]);
        assert_eq!(program.context.wait(), Ok(UserReturn::Exited(42)));
        assert_eq!(scheduler::ticks_charged(program.slot), 0);
    }
    {
        let program = running();
        let _sibling = program.start_sibling(Program::InvalidInstruction, [0; 6]);
        let result = program.context.wait();
        let Ok(UserReturn::Fault(fault)) = result else {
            panic!("the sibling did not fault: {result:?}");
        };
        assert_eq!(fault.class, FaultClass::InvalidInstruction);
        assert_eq!(scheduler::ticks_charged(program.slot), 0);
    }
    {
        let program = running();
        let id = process::object_id(program.context.handle()).expect("process ID");
        objects::with_objects(|arena, _| process::end(arena, id, ProcessState::Killed));
        assert_eq!(program.context.wait(), Ok(UserReturn::Ended));
        assert_eq!(scheduler::ticks_charged(program.slot), 0);
    }
    checks.pass("a sibling exit, a fault and a kill each nudge a remote spinner off the CPU");
}

fn unplaced_deadlines(checks: &mut Checks) {
    clock::with_ticks_paused(|| {
        let programs = [8, 9, 10, 11, 12, 13].map(|cookie| Held::start(None, cookie, Run::Sleep));
        let mut latest = 0;
        for program in &programs {
            latest = latest.max(parked(program, 0));
            program.release();
        }

        spin_until(|| (1..=3).all(|index| scheduler::idle_mask().contains(cpu(index))));
        clock::advance_to(latest);
        // The boot CPU stays in the test. Only ticks on idle secondaries can
        // start the first waiter after the deadline.
        spin_until(|| {
            programs
                .iter()
                .all(|program| matches!(scheduler::state(program.slot), ThreadState::Stopped(_)))
        });
        for program in &programs {
            assert_eq!(program.context.wait(), Ok(UserReturn::Exited(0)));
        }
    });
    checks.pass("six unplaced threads finish when idle secondaries observe their deadlines");
}

fn executor_wakes(checks: &mut Checks) {
    struct WakeEveryRound;

    impl Task for WakeEveryRound {
        fn poll(&mut self, _: &mut TaskContext) -> bool {
            wake_executor_from_peer();
            false
        }
    }

    testing::with_timer_stopped(|| {
        let remote = Held::start(Some(cpu(2)), 14, Run::Exit);
        spin_until(scheduler::has_stopped_thread);
        let boot = Held::start(Some(CpuIndex::BOOT), 15, Run::Exit);
        assert_eq!(scheduler::switch_ins(boot.slot), 0);

        let mut task = WakeEveryRound;
        let mut executor = Executor::<1>::new();
        executor.spawn(&mut task).expect("spawn wake producer");
        let mut rounds = 0;
        executor.run_until(|| {
            rounds += 1;
            rounds == 3
        });
        assert_eq!(scheduler::state(remote.slot), ThreadState::Free);
        assert!(scheduler::switch_ins(boot.slot) > 0);
        assert_eq!(remote.context.wait(), Ok(UserReturn::Exited(0)));
        assert_eq!(boot.context.wait(), Ok(UserReturn::Exited(0)));
    });
    checks.pass("repeated executor wakes allow boot CPU user threads and reaping");
}

static CALLERS_HELD: AtomicBool = AtomicBool::new(false);
static CALLERS_ENTERED: AtomicUsize = AtomicUsize::new(0);

pub(crate) fn caller_entered() -> bool {
    if !CALLERS_HELD.load(Ordering::Acquire) {
        return false;
    }
    let cpu = crate::arch::cpu_index().get();
    CALLERS_ENTERED.fetch_or(1 << cpu, Ordering::Release);
    spin_until(|| !CALLERS_HELD.load(Ordering::Acquire));
    cpu == 3
}

fn identity_probe(version: Version, cpu: CpuIndex) -> (Placement, UserContext, usize) {
    let mut context = UserContext::new().expect("a caller");
    context.set_version(version).expect("caller ABI");
    let slot = context.slot().expect("caller slot");
    let placement = Placement::new(slot, cpu);
    context
        .start(Program::Probe, [syscall::ADDRESS_SPACE_SELF, 0, 0, 0])
        .expect("start caller");
    (placement, context, slot)
}

fn caller_identity(checks: &mut Checks) {
    CALLERS_HELD.store(true, Ordering::Release);
    let (old_cpu, old, old_slot) = identity_probe(version::LEGACY, cpu(1));
    let (_new_cpu, new, _) = identity_probe(version::CURRENT, cpu(2));
    let (_ending_cpu, ending, _) = identity_probe(version::CURRENT, cpu(3));
    spin_until(|| CALLERS_ENTERED.load(Ordering::Acquire) == 0b1110);

    let id = process::object_id(ending.handle()).expect("entering process ID");
    objects::with_objects(|arena, _| process::end(arena, id, ProcessState::Killed));
    CALLERS_HELD.store(false, Ordering::Release);
    assert_eq!(ending.wait(), Ok(UserReturn::Ended));
    checks.pass("an entering syscall observes the process end before taking effect");

    assert_eq!(
        old.wait(),
        Ok(UserReturn::Exited(u64::from(
            AxiomError::InvalidArgument.code()
        )))
    );
    assert_eq!(new.wait(), Ok(UserReturn::Exited(syscall::STATUS_OK)));
    checks.pass("concurrent old and current callers get their own ABI answers");

    drop(old_cpu);
    drop(old);
    let (reused_cpu, reused, slot) = identity_probe(version::CURRENT, cpu(1));
    assert_eq!(slot, old_slot, "the legacy caller's slot is reused");
    assert_eq!(reused.wait(), Ok(UserReturn::Exited(syscall::STATUS_OK)));
    drop(reused_cpu);
    drop(reused);
    let (_old_cpu, old, slot) = identity_probe(version::LEGACY, cpu(2));
    assert_eq!(slot, old_slot, "the current caller's slot is reused");
    assert_eq!(
        old.wait(),
        Ok(UserReturn::Exited(u64::from(
            AxiomError::InvalidArgument.code()
        )))
    );
    checks.pass("a reused slot publishes the next caller's ABI on either CPU");
}

fn claim_generation_survives_migration(checks: &mut Checks) {
    let first = Held::start(Some(cpu(1)), 16, Run::Sleep);
    let place1 = first.context.place().expect("first thread place");
    let placement = first.placement.as_ref().expect("placed first");
    let deadline = parked(&first, 0);

    // Migrate from CPU 1 to CPU 2 and confirm the same place generation stays claimed there.
    placement.set(cpu(2));
    clock::advance_to(deadline);
    scheduler::wake_place(place1);
    crate::arch::nudge(cpu(2));
    let next_deadline = parked(&first, deadline);
    assert_eq!(first.word(ROUNDS), 2);
    assert_eq!(first.context.place(), Ok(place1));

    // Release and finish so the slot is reaped and immediately reused.
    first.release();
    clock::advance_to(next_deadline);
    scheduler::wake_place(place1);
    crate::arch::nudge(cpu(2));
    assert_eq!(first.context.wait(), Ok(UserReturn::Exited(0)));
    drop(first);

    let (mut reused, _) = Proxy::new(&[]);
    let place2 = process::thread_place(reused.process()).expect("reused place");
    let slot2 = reused.slot();
    assert_eq!(place2.index(), place1.index(), "lowest free slot is reused");
    assert_eq!(
        place2.generation(),
        place1.generation() + 1,
        "reused slot advances its generation"
    );
    let (quiet, _peer) = reused.channel().expect("quiet channel");
    spin_until(|| scheduler::claimed_on_place(place2).is_some());
    assert_eq!(scheduler::claimed_on_place(place1), None);

    // Park the replacement thread in an endless wait, then pin it to CPU 2.
    reused.post(syscall::RECEIVE, Proxy::receive_args(quiet, 1, 0));
    spin_until(|| {
        matches!(
            scheduler::state(slot2),
            ThreadState::Blocked(Block::Message { deadline: u64::MAX })
        ) && scheduler::claimed_on_place(place2).is_none()
    });
    let reused_placement = Placement::new(slot2, cpu(2));
    let before = scheduler::switch_ins(slot2);

    // Stale generation actions must leave the replacement parked with its wake flag clear.
    scheduler::wake_place(place1);
    scheduler::mark_place(place1, ThreadEnd::WithProcess);
    crate::arch::nudge(cpu(2));
    for _ in 0..64 {
        core::hint::spin_loop();
    }
    assert!(!scheduler::is_woken(place2));
    assert!(!objects::with_objects(|_, _| scheduler::is_place_marked(
        place2
    )));
    assert!(matches!(
        scheduler::state(slot2),
        ThreadState::Blocked(Block::Message { deadline: u64::MAX })
    ));
    assert_eq!(scheduler::switch_ins(slot2), before);

    // Waking the current place resumes the replacement thread on CPU 2.
    scheduler::wake_place(place2);
    spin_until(|| scheduler::switch_ins(slot2) > before);
    drop(reused_placement);
    drop(reused);
    checks.pass("claim_generation_survives_migration");
}

static WATCH_STACK_CONFIRM: AtomicBool = AtomicBool::new(false);
static STACK_CONFIRMS: AtomicUsize = AtomicUsize::new(0);
static STACK_ASKED: AtomicU64 = AtomicU64::new(0);
static STACK_ANSWERED: AtomicU64 = AtomicU64::new(0);
static STACK_HOLD_REMAINING: AtomicUsize = AtomicUsize::new(0);

pub(crate) fn stack_confirm_requested(peer: CpuIndex) {
    if WATCH_STACK_CONFIRM.load(Ordering::Acquire) {
        STACK_ASKED.fetch_or(1_u64 << peer.get(), Ordering::AcqRel);
    }
}

pub(crate) fn stack_confirm_asked(_cpu: CpuIndex) {
    if WATCH_STACK_CONFIRM.load(Ordering::Acquire) {
        STACK_CONFIRMS.fetch_add(1, Ordering::AcqRel);
    }
}

pub(crate) fn stack_confirm_held(cpu: CpuIndex) -> bool {
    if WATCH_STACK_CONFIRM.load(Ordering::Acquire) && cpu.get() == 2 {
        return STACK_HOLD_REMAINING
            .try_update(Ordering::AcqRel, Ordering::Acquire, |left| {
                left.checked_sub(1)
            })
            .is_ok();
    }
    false
}

pub(crate) fn stack_confirm_answered(cpu: CpuIndex) {
    if WATCH_STACK_CONFIRM.load(Ordering::Acquire) {
        STACK_ANSWERED.fetch_or(1_u64 << cpu.get(), Ordering::AcqRel);
    }
}

pub(crate) fn before_stack_frames_freed() {
    if WATCH_STACK_CONFIRM.load(Ordering::Acquire) {
        const PEERS: u64 = 0b1110;
        assert_eq!(
            STACK_ASKED.swap(0, Ordering::AcqRel) & PEERS,
            PEERS,
            "every peer CPU must be asked before freeing stack frames"
        );
        assert_eq!(
            STACK_ANSWERED.swap(0, Ordering::AcqRel) & PEERS,
            PEERS,
            "every peer CPU must confirm before freeing stack frames"
        );
    }
}

fn thread_stack_reclaim_after_claim(checks: &mut Checks) {
    use crate::process::usermode;

    STACK_CONFIRMS.store(0, Ordering::Release);
    WATCH_STACK_CONFIRM.store(true, Ordering::Release);
    for _ in 0..16 {
        let mut ctx = UserContext::new().expect("cached process");
        ctx.start(Program::Spin, [1, 0, 0, 0]).expect("start");
        assert_eq!(ctx.wait(), Ok(UserReturn::Exited(0)));
    }
    assert_eq!(STACK_CONFIRMS.load(Ordering::Acquire), 0);

    let burst: alloc::vec::Vec<Held> = (0..20)
        .map(|i| Held::start((i < 3).then(|| cpu(1 + i)), i as u64, Run::Spin))
        .collect();
    for item in burst.iter().take(3) {
        let place = item.context.place().expect("live place");
        spin_until(|| scheduler::claimed_on_place(place).is_some() && item.word(ROUNDS) > 0);
    }
    STACK_ASKED.store(0, Ordering::Release);
    STACK_ANSWERED.store(0, Ordering::Release);
    STACK_HOLD_REMAINING.store(2, Ordering::Release);
    for item in &burst {
        item.release();
    }
    for item in &burst {
        assert_eq!(item.context.wait(), Ok(UserReturn::Exited(0)));
    }
    drop(burst);
    while usermode::reclaim_ready() {
        objects::reaper::run();
    }
    assert!(STACK_CONFIRMS.load(Ordering::Acquire) >= 1);
    assert_eq!(STACK_HOLD_REMAINING.load(Ordering::Acquire), 0);
    let spare = usermode::spare_stack_count();
    assert!(spare >= usermode::SPARE_STACKS);
    assert_eq!(usermode::drain_spare_stacks(), spare);
    assert_eq!(usermode::spare_stack_count(), 0);
    WATCH_STACK_CONFIRM.store(false, Ordering::Release);
    checks.pass("thread_stack_reclaim_after_claim");
}

pub(super) fn run() {
    warm_up();
    let baseline = resources();
    let mut checks = Checks::new("smp");
    all_cpus(&mut checks);
    lone_thread(&mut checks);
    unplaced_deadlines(&mut checks);
    executor_wakes(&mut checks);
    clock::with_ticks_paused(|| {
        migrate(&mut checks);
        claim_generation_survives_migration(&mut checks);
    });
    remote_end(&mut checks);
    caller_identity(&mut checks);
    thread_stack_reclaim_after_claim(&mut checks);
    checks
        .check("process resources return")
        .equals(resources(), baseline);
    checks.finish();
}
