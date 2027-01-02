//! `test-smp-ipc`: a switch, a wake, and an idle CPU at each point where they can meet
//! (ADR 0062). One CPU runs.
//!
//! Hooks in the scheduler call [`at`] at these points. An action there does what
//! another CPU would do at that time. A nudge of this CPU is an interrupt of its own
//! APIC, whose handler wakes nobody. CPU 1 never runs. A check sets its bit in the idle
//! mask and then counts its nudges.
//!
//! Most checks stop the timer, so a lost wake hangs the case until the harness ends it.

#![expect(clippy::expect_used, reason = "a QEMU test case fails by panicking")]

use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use abi::{AxiomError, Handle, Rights, syscall, version};
use alloc::boxed::Box;
use alloc::vec::Vec;
use cpu_state::{CpuIndex, MAX_CPUS, PerCpu};

use crate::arch::testing::programs::Program;
use crate::arch::{self, testing};
use crate::process::usermode::UserContext;
use crate::scheduler::{self, Block, ThreadEnd, ThreadState, task};
use crate::synchronization::{Lock, LockName};
use crate::tests::checks::Checks;
use crate::tests::hooks::{registrations, resources, warm_up};
use crate::tests::proxy::{DATA, Proxy, Sibling, raw, start_of};
use crate::{console, objects, process};

mod local;
mod multi;

pub(crate) use local::{before_competing_lock, before_local_admission};
pub(crate) use multi::{
    after_queue_handoff, before_queue_handoff, pair_commit, peer_before_objects,
};

static MULTI: AtomicBool = AtomicBool::new(false);
static FORBID_LOCKS: AtomicBool = AtomicBool::new(false);
static INJECT_ON_POLLED_WALK: AtomicBool = AtomicBool::new(false);

/// Lock-free hook fired at the end of a `polled` walk, before `polled_seen_epoch`
/// is updated. Takes only rank-9 `Com1Receiver` inside `inject_input`.
pub(crate) fn on_polled_walk() {
    if INJECT_ON_POLLED_WALK.swap(false, Ordering::AcqRel) {
        console::inject_input(b"z");
    }
}

pub(crate) fn before_lock() {
    assert!(
        !FORBID_LOCKS.load(Ordering::Relaxed),
        "an idle reaper attempted to take a kernel lock"
    );
}

/// Where a hook is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Point {
    /// The running thread is about to park, before the hold that takes the last look.
    Park,
    /// The registers of the old thread are saved, and the CPU is on its stack.
    Saved,
    /// On the stack of the new thread, before the last step.
    LastStep,
    /// After this look of the kernel thread since [`reset`], which found nothing. The
    /// first one is before it sets its bit. After that come pairs, one look before the
    /// halt and one directly after it.
    Look(usize),
    /// After this halt, before the next look.
    Halt(usize),
}

/// What a check does at a point, once.
struct Plan {
    point: Point,
    is_due: Box<dyn Fn() -> bool + Send>,
    action: Box<dyn FnOnce() + Send>,
}

static PLANS: Lock<Vec<Plan>> = Lock::new(LockName::Test, Vec::new());

static PARKS: AtomicUsize = AtomicUsize::new(0);
static LOOKS: AtomicUsize = AtomicUsize::new(0);
static HALTS: AtomicUsize = AtomicUsize::new(0);
static NUDGES: PerCpu<AtomicUsize> = PerCpu::new([const { AtomicUsize::new(0) }; MAX_CPUS]);
/// How often somebody had work for the kernel thread.
static KERNEL_WORK: AtomicUsize = AtomicUsize::new(0);
/// These two are never reset.
static SWITCHES: AtomicUsize = AtomicUsize::new(0);
static LAST_STEPS: AtomicUsize = AtomicUsize::new(0);

/// Called by the scheduler, with interrupts off and no lock held.
pub(crate) fn at(point: Point) {
    if MULTI.load(Ordering::Acquire) {
        multi::at(point);
        return;
    }
    if arch::cpu_index() != CpuIndex::BOOT {
        return;
    }
    let counter = match point {
        Point::Park => Some(&PARKS),
        Point::Saved => Some(&SWITCHES),
        Point::LastStep => Some(&LAST_STEPS),
        Point::Look(_) | Point::Halt(_) => None,
    };
    if let Some(counter) = counter {
        counter.fetch_add(1, Ordering::Relaxed);
    }

    // The lock is released before anything looks at the scheduler.
    let plans = core::mem::take(&mut *PLANS.lock());
    let (due, others): (Vec<_>, Vec<_>) = plans
        .into_iter()
        .partition(|plan| plan.point == point && (plan.is_due)());
    let none = core::mem::replace(&mut *PLANS.lock(), others);
    assert!(none.is_empty(), "a hook inside a hook");
    for plan in due {
        (plan.action)();
    }
}

/// Called after each look of the idle steps.
pub(crate) fn after_look<W>(found: Option<&W>) {
    if MULTI.load(Ordering::Acquire) || arch::cpu_index() != CpuIndex::BOOT {
        return;
    }
    let look = LOOKS.fetch_add(1, Ordering::Relaxed) + 1;
    if found.is_none() {
        at(Point::Look(look));
    }
}

/// Called after each halt of the idle steps, with interrupts off again.
pub(crate) fn after_halt() {
    if MULTI.load(Ordering::Acquire) {
        multi::after_halt();
        return;
    }
    if arch::cpu_index() != CpuIndex::BOOT {
        return;
    }
    at(Point::Halt(HALTS.fetch_add(1, Ordering::Relaxed) + 1));
}

pub(crate) fn before_halt() {
    if MULTI.load(Ordering::Acquire) {
        multi::before_halt();
    }
}

/// Called for each nudge. Returns whether the CPU is one that only this case knows.
pub(crate) fn nudged(cpu: CpuIndex) -> bool {
    if MULTI.load(Ordering::Acquire) {
        multi::nudged(cpu);
        return false;
    }
    NUDGES.get(cpu).fetch_add(1, Ordering::Relaxed);
    if cpu == CpuIndex::BOOT {
        testing::interrupt_self();
    }
    cpu != CpuIndex::BOOT
}

/// Called for each work for the kernel thread, also on the boot CPU, which needs no nudge.
pub(crate) fn has_kernel_work() {
    KERNEL_WORK.fetch_add(1, Ordering::Relaxed);
}

/// Does `action` at the next `point` where `is_due` holds.
fn plan(
    point: Point,
    is_due: impl Fn() -> bool + Send + 'static,
    action: impl FnOnce() + Send + 'static,
) {
    let plan = Plan {
        point,
        is_due: Box::new(is_due),
        action: Box::new(action),
    };
    let mut plans = core::mem::take(&mut *PLANS.lock());
    plans.push(plan);
    *PLANS.lock() = plans;
}

fn count(counter: &AtomicUsize) -> usize {
    counter.load(Ordering::Relaxed)
}

fn other_cpu() -> CpuIndex {
    CpuIndex::new(1).expect("a second place")
}

/// How often CPU 1 was nudged since [`reset`].
fn nudges() -> usize {
    count(NUDGES.get(other_cpu()))
}

/// CPU 1 has no work and halts.
fn other_cpu_idles() {
    scheduler::idle_mask().set(other_cpu());
}

/// Starts the counts anew. No CPU is idle.
fn reset() {
    assert!(
        PLANS.lock().is_empty(),
        "an action of the last check is left"
    );
    scheduler::idle_mask().wake(MAX_CPUS, |_| ());
    for counter in [&PARKS, &LOOKS, &HALTS, &KERNEL_WORK] {
        counter.store(0, Ordering::Relaxed);
    }
    for cpu in CpuIndex::all() {
        NUDGES.get(cpu).store(0, Ordering::Relaxed);
    }
}

pub(super) fn run() {
    if testing::apic_id(other_cpu()).is_some() {
        MULTI.store(true, Ordering::Release);
        multi::run();
        return;
    }
    let mut c = Checks::new("smp-ipc");
    warm_up();
    let baseline = resources();

    idle_reaper(&mut c);
    closed_set_hint(&mut c);
    halts_beside_wakes(&mut c);
    for (name, group) in [
        ("the switches leave nothing", switches as fn(&mut Checks)),
        ("nor do the idle steps", idle_steps),
        ("nor do ends", ends),
    ] {
        group(&mut c);
        c.check(name)
            .equals((resources(), registrations()), (baseline.clone(), 0));
    }

    reset();
    let claims = scheduler::claimed_threads();
    c.check("each switch had its last step, and only the kernel thread is claimed")
        .equals((count(&SWITCHES), claims), (count(&LAST_STEPS), 1));
    c.finish();
}

fn idle_reaper(c: &mut Checks) {
    use objects::reaper;

    assert!(!reaper::has_work(), "the fixture needs empty reaper queues");
    let restore_interrupts = arch::interrupts_enabled();
    arch::disable_interrupts();
    FORBID_LOCKS.store(true, Ordering::Relaxed);
    reaper::run();
    reaper::run_while_waiting();
    FORBID_LOCKS.store(false, Ordering::Relaxed);
    if restore_interrupts {
        arch::enable_interrupts();
    }
    c.pass("an idle reaper attempts no kernel lock");
}

fn closed_set_hint(c: &mut Checks) {
    use objects::reaper;

    let (mut proxy, _) = Proxy::for_version(version::CURRENT, &[]);
    let process = proxy.process();
    let id = process::object_id(process).expect("process identity");
    let sets = [(); 2].map(|()| {
        let set = proxy
            .call(syscall::WAIT_SET_CREATE, [1, 0, 0, 0, 0])
            .expect("create wait set");
        Handle::from_raw(u32::try_from(set).expect("wait-set handle"))
    });
    let ids = objects::with_objects(|arena, _| {
        let process = process::process_ref(arena, id).expect("set owner");
        sets.map(|handle| {
            process
                .lock_handles()
                .handles
                .resolve(handle)
                .expect("set identity")
                .2
        })
    });

    assert!(!reaper::has_work(), "the fixture needs empty reaper queues");
    for handle in sets {
        process::close_in(process, handle).expect("queue the closed set");
    }

    reaper::run_one_step();
    assert_eq!(ids.map(process::is_live), [false, true]);
    assert!(reaper::has_work(), "the second set still needs work");
    reaper::run_one_step();
    c.check("one closed wait set keeps the hint set after the first is reaped")
        .equals(
            (ids.map(process::is_live), reaper::has_work()),
            ([false; 2], false),
        );
}

/// One program whose first thread waits for a message that never comes, so that nothing
/// is ready but what a check makes ready.
struct Bench {
    proxy: Proxy,
    console: Handle,
    /// An end at which nobody ever sends.
    quiet: Handle,
}

impl Bench {
    fn new() -> Self {
        let console = objects::boot_handles().expect("boot handles").console;
        let (mut proxy, handles) = Proxy::for_version(version::CURRENT, &[(console, Rights::READ)]);
        let (quiet, _) = proxy.channel().expect("a channel");
        Self {
            proxy,
            console: *handles.first().expect("one handle"),
            quiet,
        }
    }

    /// Lets the first thread wait. It makes no other call after that.
    fn silence(&mut self) {
        let args = self.forever();
        self.proxy.post(syscall::RECEIVE, args);
        until(|| is_parked(self.proxy.slot()));
    }

    /// The arguments of a `receive` that never returns.
    fn forever(&self) -> [u64; 5] {
        Proxy::receive_args(self.quiet, 1, 0)
    }

    /// Lets `thread` wait without end.
    fn park(&self, thread: &mut Sibling) {
        thread.post(syscall::RECEIVE, self.forever());
        until(|| is_parked(thread.slot));
    }

    fn park_in_read(&self, thread: &mut Sibling) {
        thread.post(syscall::READ, [raw(self.console), DATA, 1, 0, 0]);
        until(|| scheduler::state(thread.slot) == ThreadState::Blocked(Block::Input));
    }
}

fn is_parked(slot: usize) -> bool {
    matches!(
        scheduler::state(slot),
        ThreadState::Blocked(Block::Message { .. })
    )
}

/// Runs the threads until `done`, without a halt.
fn until(mut done: impl FnMut() -> bool) {
    for _ in 0..10_000 {
        if done() {
            return;
        }
        turn();
    }
    panic!("the threads run and get nowhere");
}

/// One turn of the threads that are ready, and of the reaper.
fn turn() {
    assert!(scheduler::run_ready(), "nothing is ready");
}

fn wake(slot: usize) {
    scheduler::wake_slot(slot);
}

/// A thread leaves the CPU while something happens to it.
fn switches(c: &mut Checks) {
    let mut bench = Bench::new();
    let [mut thread, mut marked, mut last, mut waiting] = [(); 4].map(|()| bench.proxy.sibling());
    marked_before_first_turn(c, &mut bench.proxy);
    bench.silence();
    bench.park(&mut last);
    let set = park_at_set(&mut waiting);

    testing::with_timer_stopped(|| {
        yielding_beside_polled_waiter(c, &bench, (&mut thread, &mut marked));
        polled_epoch_and_park_signal(c, &bench, &mut thread);
        consumed_polled_returns_with_deadline(c, &bench, (&mut thread, &mut marked));
        bench.park(&mut marked);
        byte_in_the_window(c, &bench, &mut thread);
        yields(c, thread.slot);
        woken_before_the_hold(c, &bench, &mut thread);
        three_threads_at_once(c, [thread.slot, marked.slot, last.slot]);
        kernel_thread_leaves(c, thread.slot);
        woken_in_the_window(c, thread.slot);
        message_in_the_window(c, &bench, (waiting.slot, set));
        marked_in_the_window(c, marked.slot);
        stops_in_the_window(c, last.slot);
    });
}

/// The thread that ran before a new one needs the last step of the switch, also if the
/// new one never enters its program.
fn marked_before_first_turn(c: &mut Checks, p: &mut Proxy) {
    let thread = p.create_thread().expect("thread_create");
    let slot = p.slot_behind(thread);
    let is_first =
        move || scheduler::state(slot) == ThreadState::Running && scheduler::switch_ins(slot) == 0;
    plan(Point::Saved, is_first, move || {
        scheduler::mark(slot, ThreadEnd::Exited(0));
    });

    // Its program would end the process with a fault.
    let args = p.start_args(thread, &start_of(Program::InvalidInstruction, [0; 2]));
    let started = p.call(syscall::THREAD_START, args);
    until(|| scheduler::state(slot) == ThreadState::Free);
    let next = p.call(syscall::YIELD, [0; 5]);
    c.check("a new thread that is marked before its first turn stops, and the last one goes on")
        .equals((started, next), (Ok(0), Ok(0)));
    p.close(thread).expect("close");
}

/// Nothing else is ready, so the thread goes on without a switch.
fn woken_before_the_hold(c: &mut Checks, bench: &Bench, thread: &mut Sibling) {
    let slot = thread.slot;
    let before = scheduler::switch_ins(slot);
    reset();
    plan(
        Point::Park,
        move || scheduler::current_slot() == slot,
        move || wake(slot),
    );
    thread.post(syscall::RECEIVE, bench.forever());
    turn();
    c.check("a wake directly before the hold: the thread goes on and is not switched")
        .equals(
            (
                scheduler::switch_ins(slot) - before,
                count(&PARKS),
                is_parked(slot),
            ),
            (1, 2, true),
        );
}

/// What CPU 1 could run in the window and after it, and its nudges by the last step.
type Window = (Option<usize>, Option<usize>, usize);

/// Lets the thread in `slot` have the turn in which it leaves the CPU in the state
/// `is_left`. `action` runs between the save of its registers and the last step.
fn in_window(
    slot: usize,
    is_left: fn(ThreadState) -> bool,
    action: impl FnOnce() + Send + 'static,
) -> Window {
    static SEEN: AtomicUsize = AtomicUsize::new(0);
    const NOTHING: usize = usize::MAX;

    reset();
    let is_due = move || scheduler::current_slot() == slot && is_left(scheduler::state(slot));
    plan(Point::Saved, is_due, move || {
        action();
        // CPU 1 looks now, finds the thread claimed, and goes idle again.
        let found = scheduler::next_on(other_cpu());
        SEEN.store(found.unwrap_or(NOTHING), Ordering::Relaxed);
        other_cpu_idles();
        NUDGES.get(other_cpu()).store(0, Ordering::Relaxed);
    });
    turn();

    let seen = count(&SEEN);
    let seen = (seen != NOTHING).then_some(seen);
    (seen, scheduler::next_on(other_cpu()), nudges())
}

fn blocks(state: ThreadState) -> bool {
    matches!(state, ThreadState::Blocked(_))
}

/// A byte sets no wake flag, so the last step has to look at the condition of the wait.
fn byte_in_the_window(c: &mut Checks, bench: &Bench, thread: &mut Sibling) {
    let slot = thread.slot;
    thread.post(syscall::READ, [raw(bench.console), DATA, 1, 0, 0]);
    let window = in_window(slot, blocks, || console::inject_input(b"a"));
    turn();
    c.check("a thread whose byte arrives before the last step stays claimed, and then runs")
        .equals((window, thread.finish()), ((None, Some(slot), 1), Ok(1)));
}

/// A thread yielding in user mode in a loop on the same CPU never starves a
/// polled waiter once its byte arrives, even with the timer stopped.
fn yielding_beside_polled_waiter(
    c: &mut Checks,
    bench: &Bench,
    (reader, yielder): (&mut Sibling, &mut Sibling),
) {
    // Complete a finite call so `yielder` is back in its user-mode yield loop.
    assert_eq!(yielder.call(syscall::YIELD, [0; 5]), Ok(0));
    reader.post(syscall::READ, [raw(bench.console), DATA, 1, 0, 0]);
    until(|| scheduler::state(reader.slot) == ThreadState::Blocked(Block::Input));

    let before_reader = scheduler::switch_ins(reader.slot);
    let before_yielder = scheduler::switch_ins(yielder.slot);
    reset();
    // Inject the byte once the kernel thread has handed off to `yielder`, so
    // only `yielder`'s own user-mode yield can promote `reader` before the
    // kernel thread takes another turn.
    plan(Point::Saved, scheduler::is_kernel_thread, || {
        console::inject_input(b"y");
    });
    turn();

    c.check("a yielding loop does not starve a polled waiter")
        .equals(
            (
                scheduler::switch_ins(yielder.slot) > before_yielder,
                scheduler::switch_ins(reader.slot) > before_reader,
                reader.is_done(),
                reader.is_done().then(|| reader.finish()),
            ),
            (true, true, true, Some(Ok(1))),
        );
}

/// Quiet switches skip `polled`, a signal during the walk is not lost, and a
/// signal arriving between the last look and parking ends the wait at once.
fn polled_epoch_and_park_signal(c: &mut Checks, bench: &Bench, reader: &mut Sibling) {
    reader.post(syscall::READ, [raw(bench.console), DATA, 1, 0, 0]);
    until(|| scheduler::state(reader.slot) == ThreadState::Blocked(Block::Input));
    turn();
    let walks = scheduler::polled_walks();
    for _ in 0..3 {
        turn();
    }
    let quiet_walks = scheduler::polled_walks() - walks;

    // Trigger a polled walk and inject a byte after scanning `polled` but before
    // `polled_seen_epoch` is stored. Reading the counter after the walk would lose it.
    INJECT_ON_POLLED_WALK.store(true, Ordering::Release);
    scheduler::signal_polled_source();
    turn();
    let during_walk = (reader.is_done(), reader.is_done().then(|| reader.finish()));
    c.check("quiet switches skip polled and a signal during the walk is not lost")
        .equals((quiet_walks, during_walk), (0, (true, Some(Ok(1)))));

    // Signal arriving right before `switch::choose` parks stops the park.
    static LEFT_BLOCKED: AtomicBool = AtomicBool::new(false);
    LEFT_BLOCKED.store(false, Ordering::Relaxed);
    let reader_slot = reader.slot;
    reset();
    plan(
        Point::Park,
        move || scheduler::current_slot() == reader_slot,
        move || {
            console::inject_input(b"p");
            plan(
                Point::Saved,
                move || scheduler::current_slot() == reader_slot,
                move || {
                    if scheduler::state(reader_slot) == ThreadState::Blocked(Block::Input) {
                        LEFT_BLOCKED.store(true, Ordering::Relaxed);
                    }
                },
            );
        },
    );
    reader.post(syscall::READ, [raw(bench.console), DATA, 1, 0, 0]);
    until(|| reader.is_done());
    reset();
    c.check("a signal between the last look and the park prevents parking")
        .equals(
            (LEFT_BLOCKED.load(Ordering::Relaxed), reader.finish()),
            (false, Ok(1)),
        );
}

/// A polled waiter whose signal another thread consumed returns to `polled`
/// with its deadline intact, leaves `runnable` empty, and wakes on time without
/// any new signal.
fn consumed_polled_returns_with_deadline(
    c: &mut Checks,
    bench: &Bench,
    (consumer, waiter): (&mut Sibling, &mut Sibling),
) {
    let vector = arch::message_interrupt().expect("a free vector");
    let source = vector.source();
    let set_raw = consumer
        .call(syscall::WAIT_SET_CREATE, [1, 0, 0, 0, 0])
        .expect("a wait set");
    let set = Handle::from_raw(u32::try_from(set_raw).expect("a handle"));
    let process = process::object_id(bench.proxy.process()).expect("its process");
    objects::with_objects(|arena, _| {
        let id = process::with_handles(arena, process, |_, handles| {
            handles.resolve(set).map(|(_, _, id)| id)
        })
        .expect("resolve set");
        let set_obj = arena
            .get_mut(id)
            .expect("set")
            .as_wait_set_mut()
            .expect("set");
        assert!(set_obj.sources.insert(source));
    });

    consumer.post(
        syscall::WAIT_SET_WAIT,
        [set_raw, DATA, 1, abi::channel::FOREVER, 0],
    );
    let deadline_ns = scheduler::clock::nanos().saturating_add(50_000_000);
    waiter.post(syscall::WAIT_SET_WAIT, [set_raw, DATA, 1, deadline_ns, 0]);
    until(|| {
        waits_on_set(scheduler::state(consumer.slot)) && waits_on_set(scheduler::state(waiter.slot))
    });
    let ThreadState::Blocked(Block::Set { deadline, .. }) = scheduler::state(waiter.slot) else {
        panic!("waiter must be blocked on set");
    };
    assert_ne!(deadline, u64::MAX);

    // One signal promotes both; `consumer` clears the bit and re-parks, so
    // `waiter` returns to `polled` with its deadline intact and `runnable` empty.
    testing::count_message(source);
    turn();
    let after_consume = (
        scheduler::runnable_empty(),
        scheduler::is_on_polled(waiter.slot),
        !waiter.is_done(),
    );

    // Advancing the clock to `deadline` wakes `waiter` on time without raising `POLLED_EPOCH`.
    let epoch = scheduler::polled_epoch();
    scheduler::clock::advance_to(deadline);
    turn();
    let timed_out = (
        scheduler::polled_epoch() == epoch,
        waiter.is_done(),
        waiter.is_done().then(|| waiter.finish()),
    );

    // An expired polled waiter whose CPU still holds its leaving claim causes no
    // walk on a second scheduling look at the same tick and epoch; `switch::finish`
    // promotes it once the claim drops.
    static FIRST_WALKS: AtomicUsize = AtomicUsize::new(0);
    static SECOND_WALKS: AtomicUsize = AtomicUsize::new(0);
    FIRST_WALKS.store(0, Ordering::Relaxed);
    SECOND_WALKS.store(0, Ordering::Relaxed);
    let waiter_slot = waiter.slot;
    let deadline_ns = scheduler::clock::nanos().saturating_add(500_000_000);
    reset();
    plan(
        Point::Saved,
        move || {
            scheduler::current_slot() == waiter_slot && waits_on_set(scheduler::state(waiter_slot))
        },
        move || {
            let ThreadState::Blocked(Block::Set { deadline, .. }) = scheduler::state(waiter_slot)
            else {
                panic!("waiter must leave blocked on set");
            };
            let w0 = scheduler::polled_walks();
            scheduler::clock::advance_to(deadline);
            scheduler::promote_for_test();
            let w1 = scheduler::polled_walks();
            scheduler::promote_for_test();
            let w2 = scheduler::polled_walks();
            FIRST_WALKS.store(w1 - w0, Ordering::Relaxed);
            SECOND_WALKS.store(w2 - w1, Ordering::Relaxed);
        },
    );
    waiter.post(syscall::WAIT_SET_WAIT, [set_raw, DATA, 1, deadline_ns, 0]);
    until(|| waiter.is_done());
    reset();
    let claimed_expired = (count(&FIRST_WALKS), count(&SECOND_WALKS), waiter.finish());

    assert_eq!(waiter.call(syscall::CLOSE, [set_raw, 0, 0, 0, 0]), Ok(0));
    until(|| consumer.is_done());
    assert!(consumer.finish().is_err());
    vector.undo();

    c.check("a consumed polled waiter returns to polled with its deadline intact")
        .equals(
            (after_consume, timed_out),
            (
                (true, true, true),
                (true, true, Some(Err(AxiomError::TimedOut))),
            ),
        );
    c.check("an expired claimed polled waiter causes no second walk at the same tick")
        .equals(claimed_expired, (1, 0, Err(AxiomError::TimedOut)));
}

/// The wake itself takes one CPU for each thread, and does not leave the rest to those
/// that it wakes.
fn three_threads_at_once(c: &mut Checks, slots: [usize; 3]) {
    until(|| slots.iter().all(|&slot| is_parked(slot)));
    reset();
    let others = || CpuIndex::all().skip(1);
    for cpu in others() {
        scheduler::idle_mask().set(cpu);
    }
    let places = slots.map(|slot| scheduler::place_of(slot).expect("a parked thread has a place"));
    scheduler::wake_places(&places);
    let nudged = others().filter(|&cpu| count(NUDGES.get(cpu)) == 1).count();
    // The last steps of the threads must find no idle CPU.
    reset();
    until(|| slots.iter().all(|&slot| is_parked(slot)));
    c.check("a wake of three threads takes three idle CPUs")
        .equals(nudged, 3);
}

/// It could run on another CPU at once.
fn yields(c: &mut Checks, slot: usize) {
    let window = in_window(slot, |state| state == ThreadState::Runnable, || ());
    c.check("a thread that yields wakes an idle CPU in the last step")
        .equals(window, (None, Some(slot), 1));
}

/// No other CPU can run the kernel thread.
fn kernel_thread_leaves(c: &mut Checks, slot: usize) {
    static SEEN: AtomicUsize = AtomicUsize::new(usize::MAX);
    reset();
    wake(slot);
    other_cpu_idles();
    plan(
        Point::Park,
        || true,
        || SEEN.store(nudges(), Ordering::Relaxed),
    );
    turn();
    c.check("the last step after the kernel thread wakes no CPU")
        .equals((count(&SEEN), is_parked(slot)), (0, true));
}

fn woken_in_the_window(c: &mut Checks, slot: usize) {
    // This wake gives it the turn in which it parks again.
    wake(slot);
    let before = scheduler::switch_ins(slot);
    let window = in_window(slot, blocks, move || wake(slot));
    turn();
    c.check("so does one that is woken then").equals(
        (window, scheduler::switch_ins(slot) - before),
        ((None, Some(slot), 1), 2),
    );
}

/// Lets `thread` wait without end on a set of its own, and returns the handle of the set.
fn park_at_set(thread: &mut Sibling) -> Handle {
    let set = thread.call(syscall::WAIT_SET_CREATE, [1, 0, 0, 0, 0]);
    let set = set.expect("a wait set");
    thread.post(
        syscall::WAIT_SET_WAIT,
        [set, DATA, 1, abi::channel::FOREVER, 0],
    );
    until(|| waits_on_set(scheduler::state(thread.slot)));
    Handle::from_raw(u32::try_from(set).expect("a handle"))
}

const fn waits_on_set(state: ThreadState) -> bool {
    matches!(state, ThreadState::Blocked(Block::Set { .. }))
}

/// A message of a device wakes no thread, so the last step has to look at the sources of
/// the set. This one has no entry for the source. So the round finds nothing, and the
/// thread waits again.
fn message_in_the_window(c: &mut Checks, bench: &Bench, (slot, set): (usize, Handle)) {
    let vector = arch::message_interrupt().expect("a free vector");
    let source = vector.source();
    let process = process::object_id(bench.proxy.process()).expect("its process");
    let watched = objects::with_objects(|arena, _| {
        let id = process::with_handles(arena, process, |_, handles| {
            handles.resolve(set).map(|(_, _, id)| id)
        })?;
        let set = arena.get_mut(id).expect("the set").as_wait_set_mut()?;
        Ok::<_, AxiomError>(set.sources.insert(source))
    });

    // This wake gives it the turn in which it parks with the new source.
    wake(slot);
    let before = scheduler::switch_ins(slot);
    let window = in_window(slot, waits_on_set, move || testing::count_message(source));
    turn();
    c.check("so does one that waits on a set with the source of a message")
        .equals(
            (
                watched,
                window,
                scheduler::switch_ins(slot) - before,
                waits_on_set(scheduler::state(slot)),
                scheduler::next_on(other_cpu()),
            ),
            (Ok(true), (None, Some(slot), 1), 2, true, None),
        );
    vector.undo();
}

fn marked_in_the_window(c: &mut Checks, slot: usize) {
    wake(slot);
    let window = in_window(slot, blocks, move || {
        scheduler::mark(slot, ThreadEnd::Exited(0));
    });
    let own = count(NUDGES.get(CpuIndex::BOOT));
    until(|| scheduler::state(slot) == ThreadState::Free);
    c.check("a thread that is marked before the last step runs once more, and stops")
        .equals(window, (None, Some(slot), 1));
    c.check("the mark nudges the CPU that claims the thread")
        .equals(own, 1);
}

/// Its stack is in use until the last step, so the reaper does not see it before.
fn stops_in_the_window(c: &mut Checks, slot: usize) {
    static SEEN: AtomicUsize = AtomicUsize::new(0);
    let look = move || {
        SEEN.fetch_add(
            1 + 10 * usize::from(scheduler::has_stopped_thread()),
            Ordering::Relaxed,
        );
        scheduler::mark(slot, ThreadEnd::Exited(1));
    };
    reset();
    scheduler::mark(slot, ThreadEnd::Exited(0));
    let is_stopped = move || matches!(scheduler::state(slot), ThreadState::Stopped(_));
    plan(Point::LastStep, is_stopped, look);
    plan(Point::Saved, is_stopped, look);
    turn();
    until(|| scheduler::state(slot) == ThreadState::Free);
    c.check("the reaper gets a stopped thread only after the last step")
        .equals(count(&SEEN), 2);
    c.check("a mark of a stopped thread interrupts no CPU")
        .equals(count(NUDGES.get(CpuIndex::BOOT)), 0);
}

/// What makes the kernel thread leave its idle steps.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Reason {
    /// Another CPU wakes a thread.
    Thread,
    /// The serial port has a byte for a thread that reads.
    Byte,
    /// Another CPU marks a thread.
    Mark,
    /// Another CPU wakes the kernel thread.
    Kernel,
    /// Another CPU ends a process, and no thread is ready.
    End,
}

impl Reason {
    /// Whether it makes a thread ready, which any CPU can run.
    fn is_thread(self) -> bool {
        matches!(self, Self::Thread | Self::Byte | Self::Mark)
    }
}

/// Every point between two looks, and the looks and halts until the reason is found.
const POINTS: [(Point, (usize, usize)); 5] = [
    (Point::Look(1), (2, 0)),
    (Point::Look(2), (3, 1)),
    (Point::Halt(1), (3, 1)),
    (Point::Look(3), (4, 1)),
    (Point::Look(4), (5, 2)),
];

fn idle_steps(c: &mut Checks) {
    let mut bench = Bench::new();
    let mut thread = bench.proxy.sibling();
    let mut reader = bench.proxy.sibling();
    let mut to_mark: Vec<_> = POINTS.iter().map(|_| bench.proxy.sibling()).collect();
    let mut to_end: Vec<_> = POINTS
        .iter()
        .map(|_| UserContext::new().expect("a process"))
        .collect();
    bench.silence();
    bench.park(&mut thread);
    for sibling in &mut to_mark {
        bench.park(sibling);
    }

    testing::with_timer_stopped(|| {
        bench.park_in_read(&mut reader);
        for (point, wanted) in POINTS {
            let marked = to_mark.pop().expect("one for each point");
            let ended = to_end.pop().expect("one for each point");
            let process = process::object_id(ended.handle()).expect("its object");
            for (reason, slot) in [
                (Reason::Thread, thread.slot),
                (Reason::Byte, reader.slot),
                (Reason::Mark, marked.slot),
                (Reason::Kernel, 0),
                (Reason::End, 0),
            ] {
                let before = scheduler::switch_ins(slot);
                wait_with(reason, point, move || match reason {
                    Reason::Thread => wake(slot),
                    Reason::Byte => {
                        console::inject_input(b"b");
                        testing::serial_interrupt();
                    }
                    Reason::Mark => scheduler::mark(slot, ThreadEnd::Exited(0)),
                    Reason::Kernel => {
                        task::wake();
                        scheduler::nudge_kernel_thread();
                    }
                    Reason::End => {
                        process::exit(process, 0);
                        scheduler::nudge_kernel_thread();
                    }
                });

                // CPU 1 gets one nudge if a thread is ready: from the wake, or from
                // this CPU when it leaves, and none for the kernel thread's work.
                let threads = usize::from(reason.is_thread());
                let steps = (count(&LOOKS), count(&HALTS));
                assert_eq!(
                    (steps, nudges(), is_run(slot, before)),
                    (wanted, threads, reason.is_thread()),
                    "{reason:?} at {point:?}"
                );
                if reason == Reason::Byte {
                    assert_eq!(reader.finish(), Ok(1));
                    bench.park_in_read(&mut reader);
                }
            }
            until_gone(marked.slot);
            let end = ended.try_wait().expect("its handle");
            assert!(end.is_some(), "the reaper is not done at {point:?}");
        }
    });
    c.pass("no wake is lost at any point between a look and a halt");

    testing::with_timer_stopped(|| {
        reset();
        other_cpu_idles();
        testing::serial_interrupt();
    });
    c.check("the handler of an input byte wakes one CPU")
        .equals(nudges(), 1);
}

fn is_run(slot: usize, before: u64) -> bool {
    scheduler::switch_ins(slot) != before
}

fn until_gone(slot: usize) {
    until(|| scheduler::state(slot) == ThreadState::Free);
}

/// Lets the kernel thread wait beside CPU 1, which is idle, and makes `reason` true at
/// `point` with `action`.
fn wait_with(reason: Reason, point: Point, action: impl FnOnce() + Send + 'static) {
    reset();
    task::take_wake();
    other_cpu_idles();
    if !matches!(point, Point::Look(1 | 2)) {
        // The first halt ends for nothing.
        plan(Point::Look(2), || true, testing::interrupt_self);
    }
    plan(point, || true, action);

    if reason == Reason::Kernel {
        task::idle();
    } else {
        assert!(!scheduler::kernel_wait(|| false));
    }
}

/// Each tick sets the wake flag of the idle step. Another wait does not look at it.
fn halts_beside_wakes(c: &mut Checks) {
    reset();
    task::wake();
    let is_over = scheduler::kernel_wait(|| count(&HALTS) == 3);
    c.check("a wait of the kernel thread halts after each look that finds nothing")
        .equals((is_over, count(&LOOKS), count(&HALTS)), (true, 7, 3));
}

/// The stop of one thread ends the wait of another one, through the reaper.
fn ends(c: &mut Checks) {
    let mut bench = Bench::new();
    let mut waiting = bench.proxy.sibling();
    let mut ending = bench.proxy.sibling();
    bench.silence();
    bench.park(&mut ending);

    closed_around_park(c, &bench, (&mut waiting, ending.thread));

    let ended = testing::with_timer_stopped(|| {
        let args = [raw(ending.thread), abi::channel::FOREVER, DATA, 0, 0];
        waiting.post(syscall::THREAD_WAIT, args);
        until(|| matches!(scheduler::state(waiting.slot), ThreadState::Blocked(_)));
        scheduler::mark(ending.slot, ThreadEnd::Exited(7));
        until(|| waiting.is_done());
        waiting.finish()
    });
    c.check("a thread that waits for the end of another one goes on without a tick")
        .equals(ended, Ok(0));
    testing::with_timer_stopped(|| tells_the_kernel_thread(c, waiting));
    drop(bench);
    starts(c);
}

fn closed_around_park(c: &mut Checks, bench: &Bench, (waiter, thread): (&mut Sibling, Handle)) {
    #[derive(PartialEq, Eq)]
    enum CloseAt {
        BeforeCheck,
        BeforePark,
        Parked,
    }

    let process = process::object_id(bench.proxy.process()).expect("the waiter owns a table");
    let slot = waiter.slot;
    for (at, name) in [
        (
            CloseAt::BeforeCheck,
            "a handle closed before the wait is refused",
        ),
        (
            CloseAt::BeforePark,
            "a handle closed between the check and park wakes the waiter",
        ),
        (
            CloseAt::Parked,
            "a handle closed after the park wakes the waiter",
        ),
    ] {
        let handle = waiter
            .call(
                syscall::DUPLICATE,
                [raw(thread), u64::from(Rights::READ.bits()), 0, 0, 0],
            )
            .expect("copy the wait handle");
        let close = move || crate::syscall::close_handle(process, handle).expect("close the copy");
        let outcome = testing::with_timer_stopped(|| {
            match at {
                CloseAt::BeforeCheck => close(),
                CloseAt::BeforePark => plan(
                    Point::Park,
                    move || scheduler::current_slot() == slot,
                    close,
                ),
                CloseAt::Parked => {}
            }
            waiter.post(
                syscall::THREAD_WAIT,
                [handle, abi::channel::FOREVER, DATA, 0, 0],
            );
            if at == CloseAt::Parked {
                until(|| {
                    matches!(
                        scheduler::state(slot),
                        ThreadState::Blocked(Block::Thread { .. })
                    )
                });
                close();
            }
            for _ in 0..8 {
                if waiter.is_done() || !scheduler::run_ready() {
                    break;
                }
            }
            waiter.is_done().then(|| waiter.finish())
        });
        c.check(name)
            .equals(outcome, Some(Err(AxiomError::InvalidHandle)));
    }
}

/// On another CPU each of these would nudge the boot CPU.
fn tells_the_kernel_thread(c: &mut Checks, mut thread: Sibling) {
    let set = thread
        .call(syscall::WAIT_SET_CREATE, [1, 0, 0, 0, 0])
        .expect("a wait set");
    reset();
    let closed = thread.call(syscall::CLOSE, [set, 0, 0, 0, 0]);
    let for_set = count(&KERNEL_WORK);

    reset();
    scheduler::mark(thread.slot, ThreadEnd::Exited(0));
    until_gone(thread.slot);
    let for_thread = count(&KERNEL_WORK);

    let context = UserContext::new().expect("a process");
    let process = process::object_id(context.handle()).expect("its object");
    reset();
    process::exit(process, 0);
    let for_process = count(&KERNEL_WORK);

    reset();
    task::wake();
    let for_wake = count(&KERNEL_WORK);
    c.check("a closed set, a stopped thread, an ended process, and a wake tell the kernel thread")
        .equals(
            (closed, [for_set, for_thread, for_process, for_wake]),
            (Ok(0), [1; 4]),
        );
}

fn starts(c: &mut Checks) {
    let mut context = UserContext::new().expect("a process");
    reset();
    other_cpu_idles();
    context.start(Program::Spin, [0; 4]).expect("start");
    c.check("the start of a thread wakes an idle CPU")
        .equals(nudges(), 1);
}
