//! `test-futex`: threads that wait for a word in memory (ADR 0061, W1).
//!
//! The kernel test looks at the state of a thread before it goes on. Where the
//! order of two events counts, it acts itself, as another thread would
//! ([`wake_as`], the hooks), because no program runs between two of its steps. It
//! moves the clock by hand, so a thread whose wake is lost gets `TimedOut` instead
//! of the result that the check wants.
//!
//! - **No lost wake:** a store and a wake before the first round, and between the
//!   check and the park.
//! - **Who meets:** two programs with one object, words beside each other, and the
//!   two forms of a key.
//! - **How many:** chosen threads are counted once, and the longest wait is first.
//! - **Stops:** a thread that has to stop takes no wake from others.
//! - **Mappings, absent pages, and other waits:** see [`mappings`].
//! - **Refusals:** see [`refusals`].
//! - **A program:** `tests/kernel/threadtest` uses the calls of the runtime.

#![expect(clippy::expect_used, reason = "a QEMU test case fails by panicking")]
#![expect(
    clippy::indexing_slicing,
    reason = "a QEMU test case fails by panicking"
)]

mod mappings;
mod refusals;
mod runtime;

use abi::atomic::{ALL as EVERYONE, PRIVATE as PRIVATE_FLAG};
use abi::channel::FOREVER;
use abi::memory::{MapRequest, Permissions};
use abi::{AxiomError, Handle, ObjectKind, Rights, syscall};
use alloc::string::String;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use handle_table::Access;
use object_arena::ObjectId;

use crate::memory::Pages;
use crate::objects::jobs::{PrivateBacking, assert_recount};
use crate::objects::wait::CallError;
use crate::objects::{self, insert_memory, with_objects};
use crate::process::{self, UserReturn};
use crate::scheduler::{self, Block, ThreadEnd, ThreadState, clock};
use crate::syscall::wake_as;
use crate::tests::checks::Checks;
use crate::tests::deadlines::{FAR, TimedCall, deadline_in};
use crate::tests::hooks::{
    arm, exit_beside, registrations, resources, turn, turns_until, waits_in, warm_up,
};
use crate::tests::job_program::JobProgram;
use crate::tests::mem_client::{ALL, Client, FREE, PAGE, raw};
use crate::tests::proxy::Sibling;

static ATOMIC_CALLS: AtomicUsize = AtomicUsize::new(0);
static PART_PAUSES: AtomicUsize = AtomicUsize::new(0);
static PART_HOLD: AtomicBool = AtomicBool::new(false);
static PART_RESUME: AtomicBool = AtomicBool::new(false);

pub(crate) fn record_atomic_call() {
    // Counts calls only. Test ordering comes from the job channel.
    ATOMIC_CALLS.fetch_add(1, Ordering::Relaxed);
}

pub(crate) fn between_word_wake_parts() {
    if PART_PAUSES.load(Ordering::Relaxed) != 0 {
        assert!(
            PART_PAUSES.fetch_add(1, Ordering::Relaxed) < 32,
            "word wake paused too many times"
        );
    }
    if PART_HOLD.swap(false, Ordering::AcqRel) {
        while !PART_RESUME.load(Ordering::Acquire) {
            scheduler::yield_now();
        }
    }
}

const WAIT: u64 = syscall::ATOMIC_WAIT;
const WAKE: u64 = syscall::ATOMIC_WAKE;
const PRIVATE: u64 = PRIVATE_FLAG as u64;
const SHARED: u64 = 0;
/// The value of a word before a test changes it, and after that.
const OLD: u32 = 0x0102_0304;
const NEW: u32 = OLD + 1;
const WOKEN: Result<u64, AxiomError> = Ok(1);
const CHANGED: Result<u64, AxiomError> = Ok(0);
const INVALID: Result<u64, AxiomError> = Err(AxiomError::InvalidArgument);

/// The object that two programs share, and the page of it with the words.
const OBJECT_PAGES: u64 = 3;
const WORDS: u64 = PAGE;
/// Where the second program maps the object from [`WORDS`] on. The first one maps
/// all of it at [`FREE`].
const ELSEWHERE: u64 = FREE + 0x10_0000;
/// The place of the word in its page.
const PLACE: u64 = 64;
/// The word that both programs use, at the address of each.
const FIRST: u64 = FREE + WORDS + PLACE;
const SECOND: u64 = ELSEWHERE + PLACE;

pub(super) fn run() {
    let mut c = Checks::new("futex");
    warm_up();
    let baseline = resources();

    if super::four_cpu_wait_boot() {
        program(&mut c);
        runtime::locks(&mut c);
        c.check("the programs leave nothing")
            .equals((resources(), registrations()), (baseline, 0));
        c.finish();
        return;
    }

    for (name, group) in [
        (
            "wakes around a round leave nothing",
            around_a_round as fn(&mut Checks),
        ),
        ("nor do two programs", two_programs),
        ("nor do keys", keys),
        ("nor do counted wakes", counts),
        ("nor do all threads at once", all_threads),
        ("nor do wakes in parts", parts),
        ("nor do threads that stop", stops),
        ("nor do deadlines", deadlines),
        ("nor do mappings that end", mappings::ends),
        ("nor does a range in use again", mappings::reuse),
        ("nor do changes that a wait ignores", mappings::ignored),
        ("nor do ranges that change", mappings::changing),
        ("nor do absent pages", mappings::absent),
        (
            "nor does the last handle to an object",
            mappings::last_handle,
        ),
        ("nor do other waits beside them", mappings::beside),
        ("version 1.0 leaves nothing", refusals::versions),
        ("nor do refused waits", refusals::waits),
        ("nor do refused wakes", refusals::wakes),
        ("nor do pairs of failures", refusals::pairs),
        ("nor does a program with the runtime", program),
        ("runtime locks leave nothing", runtime::locks),
        (
            "detached threads leave nothing after exit",
            runtime::detached,
        ),
    ] {
        group(&mut c);
        c.check(name)
            .equals((resources(), registrations()), (baseline.clone(), 0));
    }
    c.finish();
}

/// The arguments of an `atomic_wait` for a word that holds [`OLD`]. Its deadline is
/// far away, and [`Waiter::result`] moves the clock past it.
fn wait_args(address: u64, flags: u64) -> [u64; 5] {
    [address, OLD.into(), flags, deadline_in(FAR), 0]
}

fn is_word(block: Block) -> bool {
    matches!(block, Block::Word { .. })
}

/// Wakes as another thread of `client` would, before any program runs.
fn wake_now(client: &Client, (address, count, flags): (u64, u32, u64)) -> Result<u64, CallError> {
    wake_as(process_of(client), [address, count.into(), flags])
}

fn process_of(client: &Client) -> ObjectId {
    process::object_id(client.proxy.process()).expect("the process")
}

/// The scope that the names of checks use.
fn scope(flags: u64) -> &'static str {
    if flags == PRIVATE {
        "private"
    } else {
        "shared"
    }
}

/// A program with a page for words, which all hold [`OLD`].
fn program_with_words() -> Client {
    let (mut client, _) = Client::new(&[]);
    client.map_new(FREE, PAGE).expect("map a page");
    fill(&mut client, FREE);
    client
}

/// Sets every word of the page at `page` to [`OLD`].
fn fill(client: &mut Client, page: u64) {
    let words: Vec<u8> = (0..PAGE / 4).flat_map(|_| OLD.to_le_bytes()).collect();
    client.proxy.write(page, &words);
}

fn set(client: &mut Client, address: u64, value: u32) {
    client.proxy.write(address, &value.to_le_bytes());
}

/// Two programs that have mapped one object, at different addresses and from
/// different offsets on. Each has a handle to it. The words hold [`OLD`].
struct Pair {
    first: Client,
    second: Client,
    handles: [Handle; 2],
}

impl Pair {
    fn new() -> Self {
        Self::with(Permissions::READ_WRITE)
    }

    /// The second program has only `permissions`.
    fn with(permissions: Permissions) -> Self {
        let mut pages = Some(Pages::new(OBJECT_PAGES).expect("pages"));
        let object = with_objects(|arena, kernel| {
            let id = insert_memory(arena, &mut pages).expect("an object");
            kernel
                .insert(Access::new(ObjectKind::MemoryRegion, ALL), id)
                .expect("a handle")
        });
        let (mut first, one) = Client::new(&[(object, ALL)]);
        let (mut second, two) = Client::new(&[(object, ALL)]);
        objects::close_kernel_handle(object).expect("close");

        let handles = [one[0], two[0]];
        let whole = map_request(handles[0], (FREE, 0, OBJECT_PAGES * PAGE));
        first.map(whole).expect("map all of it");
        for page in 0..OBJECT_PAGES {
            fill(&mut first, FREE + page * PAGE);
        }
        let part = map_request(handles[1], (ELSEWHERE, WORDS, PAGE));
        second
            .map(MapRequest {
                permissions: permissions.bits(),
                ..part
            })
            .expect("map one page");
        Self {
            first,
            second,
            handles,
        }
    }
}

/// A request for `length` bytes from `offset` on, readable and writable.
fn map_request(object: Handle, (address, offset, length): (u64, u64, u64)) -> MapRequest {
    MapRequest {
        object: raw(object),
        offset,
        length,
        address,
        permissions: Permissions::READ_WRITE.bits(),
        maximum: Permissions::READ_WRITE.bits(),
        ..MapRequest::default()
    }
}

/// Another thread of a program. A live thread needs no handle, and a program has
/// not enough places for one to each thread.
fn sibling(client: &mut Client) -> Sibling {
    let thread = client.proxy.sibling();
    client.proxy.close(thread.thread).expect("close");
    thread
}

/// A thread that makes an `atomic_wait`, beside the first one of its program.
struct Waiter {
    thread: Sibling,
}

impl Waiter {
    fn new(client: &mut Client) -> Self {
        Self {
            thread: sibling(client),
        }
    }

    /// A new thread that is parked at the word at `address`.
    fn parked(client: &mut Client, address: u64, flags: u64) -> Self {
        let mut waiter = Self::new(client);
        waiter.park(address, flags);
        waiter
    }

    fn park(&mut self, address: u64, flags: u64) {
        self.post(wait_args(address, flags));
        assert!(self.parks(), "the thread parks");
    }

    fn post(&mut self, args: [u64; 5]) {
        self.thread.post(WAIT, args);
    }

    /// Whether the thread gets to its park.
    fn parks(&self) -> bool {
        waits_in(self.thread.slot, is_word)
    }

    /// Whether the thread is parked, how often it has run, and nothing else.
    fn rest(&self) -> (bool, u64) {
        let slot = self.thread.slot;
        let is_parked =
            matches!(scheduler::state(slot), ThreadState::Blocked(block) if is_word(block));
        (is_parked, scheduler::switch_ins(slot))
    }

    /// The result of the call after its deadline. If nothing has ended the wait
    /// before, this is `TimedOut`. The clock moves on only when the call has begun.
    fn result(&mut self) -> Result<u64, AxiomError> {
        let slot = self.thread.slot;
        let has_begun = turns_until(|| {
            self.thread.is_done() || matches!(scheduler::state(slot), ThreadState::Blocked(_))
        });
        assert!(has_begun, "the call returns or parks");
        clock::advance_to(clock::ticks() + FAR);
        self.thread.finish()
    }

    /// The result of the call, which has ended without a move of the clock.
    fn finish(&mut self) -> Result<u64, AxiomError> {
        self.thread.finish()
    }
}

/// Lets every thread run that can, more than once.
fn some_turns() {
    for _ in 0..8 {
        turn();
    }
}

/// A store and a wake at each point around the check of a waiting thread.
fn around_a_round(c: &mut Checks) {
    for flags in [PRIVATE, SHARED] {
        let mut client = program_with_words();
        let id = process_of(&client);
        let space = client.hooks();
        let mut waiter = Waiter::new(&mut client);
        let scope = scope(flags);
        let store_and_wake = move |value: u32| {
            crate::memory::poke_user(space.address(FREE), &value.to_le_bytes())
                .expect("the page of the word");
            WOKEN_BY_HOOK.store(wake_as(id, [FREE, 1, flags]));
        };

        let one_byte_differs = [0, 8, 16, 24].map(|shift| {
            set(&mut client, FREE, OLD ^ (0x80 << shift));
            client.proxy.call(WAIT, [FREE, OLD.into(), flags, 0, 0])
        });
        c.check("a word that differs in any one byte is another value")
            .equals(one_byte_differs, [CHANGED; 4]);
        set(&mut client, FREE, OLD);

        // The thread has registered and has not parked.
        arm(1, move || store_and_wake(NEW));
        waiter.post(wait_args(FREE, flags));
        c.check(&alloc::format!(
            "a {scope} wake between the check and the park ends the wait"
        ))
        .equals((waiter.result(), WOKEN_BY_HOOK.take()), (WOKEN, Some(1)));

        store_and_wake(NEW);
        waiter.post(wait_args(FREE, flags));
        c.check("one before the call finds nobody, and the call finds the new word")
            .equals((waiter.finish(), WOKEN_BY_HOOK.take()), (CHANGED, Some(0)));

        // Without a new value, the early wake counts for nothing.
        store_and_wake(OLD);
        waiter.post(wait_args(FREE, flags));
        c.check("and nobody remembers it if the word is as it was")
            .equals((waiter.parks(), WOKEN_BY_HOOK.take()), (true, Some(0)));
        store_and_wake(NEW);
        c.check("until the next one")
            .equals((waiter.result(), WOKEN_BY_HOOK.take()), (WOKEN, Some(1)));
    }
}

/// What the wake of a hook has returned.
struct HookResult(core::sync::atomic::AtomicU64);

static WOKEN_BY_HOOK: HookResult = HookResult(core::sync::atomic::AtomicU64::new(u64::MAX));

impl HookResult {
    fn store(&self, woken: Result<u64, CallError>) {
        let woken = woken.expect("the wake is accepted");
        self.0.store(woken, Ordering::Relaxed);
    }

    fn take(&self) -> Option<u64> {
        let woken = self.0.swap(u64::MAX, Ordering::Relaxed);
        (woken != u64::MAX).then_some(woken)
    }
}

/// Two programs meet at one word of an object, whatever its addresses are.
fn two_programs(c: &mut Checks) {
    let mut pair = Pair::new();

    let mut waiter = Waiter::parked(&mut pair.second, SECOND, SHARED);
    let woken = pair.first.proxy.call(WAKE, [FIRST, 1, SHARED, 0, 0]);
    c.check("a program wakes one that has the object at another address")
        .equals((woken, waiter.result()), (WOKEN, WOKEN));

    let mut other = Waiter::parked(&mut pair.first, FIRST, SHARED);
    let woken = pair.second.proxy.call(WAKE, [SECOND, 1, SHARED, 0, 0]);
    c.check("and the reverse")
        .equals((woken, other.result()), (WOKEN, WOKEN));

    waiter.park(SECOND, SHARED);
    other.park(FIRST, SHARED);
    let woken = pair
        .first
        .proxy
        .call(WAKE, [FIRST, u64::from(EVERYONE), SHARED, 0, 0]);
    c.check("a wake for all reaches both programs").equals(
        (woken, waiter.result(), other.result()),
        (Ok(2), WOKEN, WOKEN),
    );

    set(&mut pair.first, FIRST, NEW);
    waiter.post(wait_args(SECOND, SHARED));
    c.check("a store of one program ends the wait of the other")
        .equals(waiter.finish(), CHANGED);
}

/// What does not meet: other words, other addresses, and the other form of a key.
fn keys(c: &mut Checks) {
    let mut pair = Pair::new();
    // The first program has the object a second time, so one word has two
    // addresses in it.
    let again = map_request(pair.handles[0], (ELSEWHERE, WORDS, PAGE));
    pair.first.map(again).expect("map it again");

    let mut shared = Waiter::parked(&mut pair.first, FIRST, SHARED);
    let before = shared.rest();
    let wakes = |client: &Client, wakes: &[(u64, u64)]| -> Vec<_> {
        wakes
            .iter()
            .map(|&(address, flags)| wake_now(client, (address, EVERYONE, flags)))
            .collect()
    };
    let others = [
        (FIRST + 4, SHARED),
        (FIRST - 4, SHARED),
        (FIRST + PAGE, SHARED),
        (FIRST - PAGE, SHARED),
        (FIRST, PRIVATE),
        (ELSEWHERE + PLACE, PRIVATE),
    ];
    c.check("no other word, no other page, and no private wake meets a shared wait")
        .equals(wakes(&pair.first, &others), alloc::vec![Ok(0); 6]);
    c.check("nor does a private one of another program at any address")
        .equals(
            wakes(&pair.second, &[(FIRST, PRIVATE), (SECOND, PRIVATE)]),
            alloc::vec![Ok(0); 2],
        );
    some_turns();
    c.check("so the thread has not run")
        .equals(shared.rest(), before);
    let ledger = assert_recount(PrivateBacking::default());
    c.check("the second address in the same program does")
        .equals(
            (
                wakes(&pair.first, &[(ELSEWHERE + PLACE, SHARED)]),
                shared.result(),
            ),
            (alloc::vec![Ok(1)], WOKEN),
        );
    assert_eq!(assert_recount(PrivateBacking::default()), ledger);

    // Both programs have the object at this address now.
    let mut private = Waiter::parked(&mut pair.first, ELSEWHERE + PLACE, PRIVATE);
    let before = private.rest();
    let others = [
        (ELSEWHERE + PLACE + 4, PRIVATE),
        (ELSEWHERE + PLACE - 4, PRIVATE),
        (FIRST, PRIVATE),
        (ELSEWHERE + PLACE, SHARED),
        (FIRST, SHARED),
    ];
    c.check("no other address and no shared wake meets a private wait")
        .equals(wakes(&pair.first, &others), alloc::vec![Ok(0); 5]);
    let same_address = [(SECOND, PRIVATE), (SECOND, SHARED)];
    c.check("nor does the same address in another program")
        .equals(wakes(&pair.second, &same_address), alloc::vec![Ok(0); 2]);
    some_turns();
    c.check("and this thread has not run either")
        .equals(private.rest(), before);
    c.check("a private wake at its address does").equals(
        (
            wakes(&pair.first, &[(ELSEWHERE + PLACE, PRIVATE)]),
            private.result(),
        ),
        (alloc::vec![Ok(1)], WOKEN),
    );
}

/// How many threads a wake chooses, and which.
fn counts(c: &mut Checks) {
    for flags in [PRIVATE, SHARED] {
        let scope = scope(flags);
        let mut client = program_with_words();
        let mut waiters: Vec<_> = (0..3).map(|_| Waiter::new(&mut client)).collect();
        // Not in the order of their slots.
        for index in [2, 0, 1] {
            waiters[index].park(FREE, flags);
        }

        let woken = wake_now(&client, (FREE, 2, flags));
        clock::advance_to(clock::ticks() + 1);
        let is_over = turns_until(|| {
            [0, 2]
                .iter()
                .all(|&at: &usize| waiters[at].thread.is_done())
        });
        let done = [0, 1, 2].map(|index: usize| waiters[index].thread.is_done());
        c.check(&alloc::format!(
            "a {scope} wake for two of three takes those that have waited longest"
        ))
        .equals((woken, is_over, done), (Ok(2), true, [true, false, true]));
        let results = [2, 0].map(|index: usize| waiters[index].result());
        c.check("and exactly these return 1")
            .equals((results, waiters[1].finish()), ([WOKEN; 2], TIMED_OUT));

        for index in [1, 2, 0] {
            waiters[index].park(FREE, flags);
        }
        let one_by_one = [(); 4].map(|()| wake_now(&client, (FREE, 1, flags)));
        c.check("a thread that was chosen and has not run is not chosen again")
            .equals(one_by_one, [Ok(1), Ok(1), Ok(1), Ok(0)]);
        c.check("and each of them returns 1, also after its deadline")
            .equals(
                [0, 1, 2].map(|index: usize| waiters[index].result()),
                [WOKEN; 3],
            );

        waiters[0].park(FREE, flags);
        waiters[1].park(FREE + 4, flags);
        waiters[2].park(FREE, flags);
        let woken = [u32::MAX - 1, EVERYONE].map(|count| wake_now(&client, (FREE, count, flags)));
        c.check("the largest counts take everyone at this word")
            .equals(woken, [Ok(2), Ok(0)]);
        let results = [0, 2].map(|index: usize| waiters[index].result());
        c.check("and nobody at the next one")
            .equals((results, waiters[1].finish()), ([WOKEN; 2], TIMED_OUT));
    }
}

const TIMED_OUT: Result<u64, AxiomError> = Err(AxiomError::TimedOut);

/// All the threads that the system can have wait for one word.
fn all_threads(c: &mut Checks) {
    let mut pair = Pair::new();
    let mut waiters = Vec::new();
    for _ in 1..16 {
        waiters.push(Waiter::parked(&mut pair.first, FIRST, SHARED));
        waiters.push(Waiter::parked(&mut pair.second, SECOND, SHARED));
    }

    let woken = [1, 7, EVERYONE].map(|count| wake_now(&pair.second, (SECOND, count, SHARED)));
    c.check("30 threads of two programs wait, and three wakes take them all")
        .equals(woken, [Ok(1), Ok(7), Ok(22)]);
    let is_woken = waiters.iter_mut().all(|waiter| waiter.result() == WOKEN);
    c.check("each one once").equals(is_woken, true);
    drop((waiters, pair));

    // Oldest-first across address spaces on a shared memory object.
    let mut pair = Pair::new();
    let mut s1 = Waiter::parked(&mut pair.second, SECOND, SHARED);
    let mut f1 = Waiter::parked(&mut pair.first, FIRST, SHARED);
    let mut s2 = Waiter::parked(&mut pair.second, SECOND, SHARED);
    let woken = wake_now(&pair.first, (FIRST, 2, SHARED));
    c.check("a shared wake across two spaces takes the oldest first")
        .equals(
            (woken, s1.result(), f1.result(), s2.finish()),
            (Ok(2), WOKEN, WOKEN, TIMED_OUT),
        );

    // Ending one process wakes its own word waiters only, leaving the peer's parked.
    let _own = Waiter::parked(&mut pair.first, FIRST, SHARED);
    let mut other = Waiter::parked(&mut pair.second, SECOND, SHARED);
    let before = other.rest();
    exit_beside(process_of(&pair.first), 5);
    let ended = pair.first.proxy.end();
    some_turns();
    let after_end = (ended, other.rest(), registrations());
    let peer_wake = (wake_now(&pair.second, (SECOND, 1, SHARED)), other.result());
    c.check("ending a process wakes its own word waiters only")
        .equals(
            (after_end, peer_wake),
            ((UserReturn::Exited(5), before, 2), (Ok(1), WOKEN)),
        );
}

fn pause_wake(waker: &mut Sibling, (addr, count, flags): (u64, u32, u64)) {
    PART_PAUSES.store(1, Ordering::Relaxed);
    PART_RESUME.store(false, Ordering::Release);
    PART_HOLD.store(true, Ordering::Release);
    waker.post(WAKE, [addr, count.into(), flags, 0, 0]);
    assert!(turns_until(|| !PART_HOLD.load(Ordering::Acquire)));
}

fn resume_wake(waker: &mut Sibling) -> Result<u64, AxiomError> {
    PART_RESUME.store(true, Ordering::Release);
    assert!(turns_until(|| waker.is_done()));
    PART_PAUSES.store(0, Ordering::Relaxed);
    waker.finish()
}

fn outcomes<const N: usize>(w: &mut [Waiter; N]) -> [Result<u64, AxiomError>; N] {
    w.each_mut().map(Waiter::result)
}

/// Bounded-part wakes and mapping ends with interleaving between two parts.
fn parts(c: &mut Checks) {
    let stop_slot = |slot| with_objects(|_, _| scheduler::mark(slot, ThreadEnd::WithProcess));
    let r3 = |w: &mut [Waiter; 4]| [w[0].result(), w[1].result(), w[3].result()];
    for flags in [PRIVATE, SHARED] {
        let scope = scope(flags);
        let mut client = program_with_words();
        let mut waker = sibling(&mut client);
        let per = if flags == PRIVATE { 1 } else { 2 };

        // 1. Other words in front + late registration between parts.
        let mut other = [(); 2].map(|()| Waiter::parked(&mut client, FREE + 4, flags));
        let mut w2 = [(); 2].map(|()| Waiter::parked(&mut client, FREE, flags));
        pause_wake(&mut waker, (FREE, EVERYONE, flags));
        let reg = registrations();
        let mut late = Waiter::parked(&mut client, FREE, flags);
        let woken = resume_wake(&mut waker);
        let parked = late.rest().0;
        assert_eq!(wake_now(&client, (FREE, 1, flags)), Ok(1));
        assert_eq!(wake_now(&client, (FREE + 4, EVERYONE, flags)), Ok(2));
        let got = (reg, woken, outcomes(&mut w2), parked, late.result());
        c.check(&alloc::format!("{scope} parts skip late"))
            .equals(got, (4 * per, Ok(2), [WOKEN; 2], true, WOKEN));
        assert_eq!(outcomes(&mut other), [WOKEN; 2]);

        // 2. Timeout right after the marker between parts.
        let mut w = [(); 4].map(|()| Waiter::new(&mut client));
        w[0].park(FREE, flags);
        w[1].park(FREE, flags);
        w[2].post([FREE, OLD.into(), flags, deadline_in(2), 0]);
        assert!(w[2].parks());
        w[3].park(FREE, flags);
        pause_wake(&mut waker, (FREE, 3, flags));
        clock::advance_to(clock::ticks() + 2);
        assert!(turns_until(|| w[2].thread.is_done()));
        let got = (resume_wake(&mut waker), w[2].finish(), r3(&mut w));
        c.check(&alloc::format!("{scope} parts pass timeout"))
            .equals(got, (Ok(3), TIMED_OUT, [WOKEN; 3]));

        // 3. Second wake on the same word skips foreign marker.
        w.iter_mut().for_each(|x| x.park(FREE, flags));
        pause_wake(&mut waker, (FREE, 4, flags));
        let second = wake_now(&client, (FREE, 1, flags));
        let got = (second, resume_wake(&mut waker), outcomes(&mut w));
        c.check(&alloc::format!("second {scope} wake skips foreign marker"))
            .equals(got, (Ok(1), Ok(3), [WOKEN; 4]));

        // 4. Waiter marked between parts, then waker marked between parts.
        w.iter_mut().for_each(|x| x.park(FREE, flags));
        pause_wake(&mut waker, (FREE, 3, flags));
        stop_slot(w[2].thread.slot);
        let woken = resume_wake(&mut waker);
        assert!(turns_until(|| super::hooks::has_stopped(w[2].thread.slot)));
        c.check(&alloc::format!("{scope} parts skip marked waiter"))
            .equals((woken, r3(&mut w)), (Ok(3), [WOKEN; 3]));

        [0, 1, 3].into_iter().for_each(|i| w[i].park(FREE, flags));
        pause_wake(&mut waker, (FREE, EVERYONE, flags));
        stop_slot(waker.slot);
        PART_RESUME.store(true, Ordering::Release);
        assert!(turns_until(|| super::hooks::has_stopped(waker.slot)));
        PART_PAUSES.store(0, Ordering::Relaxed);
        let rest = wake_now(&client, (FREE, EVERYONE, flags));
        c.check(&alloc::format!("{scope} marked waker removes marker"))
            .equals((rest, r3(&mut w)), (Ok(1), [WOKEN; 3]));
    }

    // 5a. Multi-part end_in skips foreign wake marker and keeps outside waiters.
    let (mut client, _) = Client::new(&[]);
    client.map_new(FREE, 2 * PAGE).expect("map two pages");
    fill(&mut client, FREE);
    fill(&mut client, FREE + PAGE);
    let mut waker = sibling(&mut client);
    let mut kept = [(); 2].map(|()| Waiter::parked(&mut client, FREE + PAGE, PRIVATE));
    let mut gone = [(); 3].map(|()| Waiter::parked(&mut client, FREE, PRIVATE));
    pause_wake(&mut waker, (FREE, EVERYONE, PRIVATE));
    client.hooks().unmap(FREE);
    let woken = resume_wake(&mut waker);
    let parked = (kept[0].rest().0, kept[1].rest().0);
    assert_eq!(wake_now(&client, (FREE + PAGE, EVERYONE, PRIVATE)), Ok(2));
    let got = (woken, outcomes(&mut gone), parked, outcomes(&mut kept));
    c.check("multi-part end_in skips marker and keeps outside waiters")
        .equals(got, (Ok(0), [INVALID; 3], (true, true), [WOKEN; 2]));
    drop((kept, gone, waker, client));

    // 5b. Shared object drained and freed between two parts of a shared wake.
    let mut pair = Pair::new();
    let mut waker = sibling(&mut pair.second);
    let mut w = [(); 4].map(|()| Waiter::parked(&mut pair.first, FIRST, SHARED));
    pause_wake(&mut waker, (SECOND, EVERYONE, SHARED));
    assert!(pair.first.proxy.close(pair.handles[0]).is_ok());
    assert!(pair.second.proxy.close(pair.handles[1]).is_ok());
    for addr in [FREE, FREE + WORDS, FREE + 2 * WORDS] {
        pair.first.hooks().unmap(addr);
    }
    pair.second.hooks().unmap(ELSEWHERE);
    let got = (resume_wake(&mut waker), outcomes(&mut w));
    c.check("shared wake ends when object drains between parts")
        .equals(got, (Ok(2), [WOKEN, WOKEN, INVALID, INVALID]));
    drop((waker, w, pair));

    let mut pair = Pair::new();
    let mut mixed = [PRIVATE, PRIVATE, SHARED, SHARED]
        .map(|flags| Waiter::parked(&mut pair.first, FIRST, flags));
    assert_eq!(registrations(), 6);
    let separate = core::cell::Cell::new(false);
    // The other mapping keeps the memory object's shared links alive.
    pair.first
        .hooks()
        .begin_unmap(FREE + WORDS, PAGE)
        .complete(|| {
            if registrations() == 4 {
                separate.set(true);
            }
        })
        .expect("unmap a word with both kinds of waiter");
    assert!(
        separate.get(),
        "private and shared drains must use separate holds"
    );
    assert_eq!(outcomes(&mut mixed), [INVALID; 4]);
    drop((mixed, pair));

    let mut client = program_with_words();
    let waiters = [(); 3].map(|()| Waiter::parked(&mut client, FREE, PRIVATE));
    let id = process_of(&client);
    let ended = core::cell::Cell::new(false);
    let result = client.hooks().begin_unmap(FREE, PAGE).complete(|| {
        if !ended.replace(true) {
            assert_eq!(registrations(), 1);
            exit_beside(id, 7);
        }
    });
    let end = client.proxy.end();
    c.check("private unmap cancels its cursor when the target ends between parts")
        .equals(
            (ended.get(), result, end, registrations()),
            (true, Err(AxiomError::NotFound), UserReturn::Exited(7), 0),
        );
    drop((waiters, client));
}

/// Two programs wait for one word. The one that has waited longer has to stop.
fn stops(c: &mut Checks) {
    let mut client = program_with_words();
    let chosen = Waiter::parked(&mut client, FREE, PRIVATE);
    let mut next = Waiter::parked(&mut client, FREE, PRIVATE);
    let mut last = Waiter::parked(&mut client, FREE, PRIVATE);
    let woken = wake_now(&client, (FREE, 1, PRIVATE));
    with_objects(|_, _| scheduler::mark(chosen.thread.slot, ThreadEnd::Exited(0)));
    assert!(turns_until(|| super::hooks::has_stopped(
        chosen.thread.slot
    )));
    c.check("a stopped private waiter passes its chosen wake to the next alone")
        .equals(
            (woken, next.result(), last.result()),
            (Ok(1), WOKEN, TIMED_OUT),
        );
    drop((chosen, next, last, client));

    let mut client = program_with_words();
    let chosen = Waiter::parked(&mut client, FREE, PRIVATE);
    let mut other = [(); 2].map(|()| Waiter::parked(&mut client, FREE + 4, PRIVATE));
    let mut next = Waiter::parked(&mut client, FREE, PRIVATE);
    let mut last = Waiter::parked(&mut client, FREE, PRIVATE);
    let woken = wake_now(&client, (FREE, 1, PRIVATE));
    PART_PAUSES.store(1, Ordering::Relaxed);
    with_objects(|_, _| scheduler::mark(chosen.thread.slot, ThreadEnd::Exited(0)));
    assert!(turns_until(|| super::hooks::has_stopped(
        chosen.thread.slot
    )));
    let pauses = PART_PAUSES.swap(0, Ordering::Relaxed) - 1;
    let others_parked = [other[0].rest().0, other[1].rest().0];
    c.check("a stopped private waiter passes its wake across parts to the next alone")
        .equals(
            (woken, pauses, others_parked, next.result(), last.result()),
            (Ok(1), 1, [true; 2], WOKEN, TIMED_OUT),
        );
    assert_eq!(outcomes(&mut other), [TIMED_OUT; 2]);
    drop((chosen, other, next, last, client));

    let waiting = || {
        let mut pair = Pair::new();
        let longer = Waiter::parked(&mut pair.first, FIRST, SHARED);
        let shorter = Waiter::parked(&mut pair.second, SECOND, SHARED);
        (pair, longer, shorter)
    };

    // The marked threads run only after the wake.
    let (pair, longer, mut shorter) = waiting();
    exit_beside(process_of(&pair.first), 9);
    let is_parked = longer.rest().0;
    let woken = [1, 1].map(|count| wake_now(&pair.second, (SECOND, count, SHARED)));
    c.check("a wake does not choose a thread that has to stop")
        .equals((is_parked, woken), (true, [Ok(1), Ok(0)]));
    c.check("the other one gets it")
        .equals(shorter.result(), WOKEN);
    c.check("and the program ends")
        .equals(pair.first.proxy.end(), UserReturn::Exited(9));

    let (mut pair, _longer, mut shorter) = waiting();
    let mut last = Waiter::parked(&mut pair.second, SECOND, SHARED);
    let woken = wake_now(&pair.second, (SECOND, 1, SHARED));
    let still_waits = registrations();
    exit_beside(process_of(&pair.first), 9);
    c.check("a wake chooses a thread that has to stop before it runs")
        .equals((woken, still_waits), (Ok(1), 4));
    c.check("the thread passes it on to the next one alone")
        .equals((shorter.result(), last.finish()), (WOKEN, TIMED_OUT));
    c.check("and the program ends too")
        .equals(pair.first.proxy.end(), UserReturn::Exited(9));

    // Nobody is left to take it.
    let (pair, _longer, mut shorter) = waiting();
    let woken = wake_now(&pair.second, (SECOND, EVERYONE, SHARED));
    exit_beside(process_of(&pair.first), 9);
    let result = shorter.result();
    c.check("a passed wake without another thread is over")
        .equals(
            (woken, result, pair.first.proxy.end()),
            (Ok(2), WOKEN, UserReturn::Exited(9)),
        );
    shorter.post(wait_args(SECOND, SHARED));
    c.check("and a later wait does not find it")
        .equals((shorter.parks(), registrations()), (true, 2));

    // The end of a mapping is nothing to pass on.
    let (pair, _longer, shorter) = waiting();
    let before = shorter.rest();
    pair.first.hooks().unmap(FREE + WORDS);
    exit_beside(process_of(&pair.first), 9);
    let end = pair.first.proxy.end();
    some_turns();
    c.check("a thread that stops after the end of its mapping wakes nobody")
        .equals((end, shorter.rest()), (UserReturn::Exited(9), before));
}

/// Every kind of deadline, as the other calls with one have them.
fn deadlines(c: &mut Checks) {
    for flags in [PRIVATE, SHARED] {
        let mut client = program_with_words();
        let id = process_of(&client);
        TimedCall {
            caller: &mut client.proxy,
            number: WAIT,
            args: [FREE, OLD.into(), flags, 0, 0],
            deadline: 3,
            late: AxiomError::TimedOut,
            undo: &mut || (),
        }
        .check(c);
        let woken = wake_as(id, [FREE, 1, flags]);
        c.check("a wait without a deadline ends with a wake")
            .equals((woken, client.proxy.finish()), (Ok(1), WOKEN));

        let long_ago = [FREE, NEW.into(), flags, 0, 0];
        c.check("another value is found also after the deadline")
            .equals(client.proxy.call(WAIT, long_ago), CHANGED);
        let never = [FREE, NEW.into(), flags, FOREVER, 0];
        c.check("and before it")
            .equals(client.proxy.call(WAIT, never), CHANGED);
    }
}

/// An ordinary program and the calls of the runtime.
fn program(c: &mut Checks) {
    let mut program = JobProgram::start("threadtest", b"");
    runtime::gated(
        c,
        &mut program,
        "turns",
        1,
        "the odd worker parks before the first turn",
        "two threads of a program take turns at a word",
    );
    for (name, job) in [
        ("a wake reaches all of them", "everyone"),
        ("a word at two addresses, and its deadline", "scopes"),
        ("the conditions of a channel", "conditions"),
    ] {
        c.check(name)
            .equals(program.ask(job), Ok(String::from("ok")));
    }
    c.check("the program ends well")
        .equals(program.end(), UserReturn::Exited(0));
}

/// A handle that can read and write, and be sent.
const RIGHTS: Rights = ALL;
