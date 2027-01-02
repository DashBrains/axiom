//! `threadtest`: an ordinary program that runs closures as threads. It has no
//! thread-local variables of its own. The other programs of this package have.
//!
//! The kernel test gives it the jobs one by one, see [`jobs`].

#![no_std]
#![no_main]
#![expect(
    unsafe_code,
    reason = "the jobs read thread pointers, start raw threads, unmap their ranges, and write to large frames"
)]

extern crate alloc;

mod delegated;
mod detached;
mod jobs;
mod locks;
mod words;

use alloc::boxed::Box;
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use core::arch::naked_asm;
use core::hint::black_box;
use core::mem::MaybeUninit;
use core::ptr;
use core::sync::atomic::{AtomicBool, AtomicPtr, AtomicU64, AtomicUsize, Ordering};

use user_runtime::abi::arch::x86_64::ThreadStart;
use user_runtime::abi::memory::{MapRequest, Permissions, STATE_MAPPED, STATE_RESERVED};
use user_runtime::abi::{AxiomError, Handle, Rights, user};
use user_runtime::memory::{self, AddressSpace, Afterward};
use user_runtime::thread::{self, JoinHandle, STACK_BYTES};
use user_runtime::{
    Start, Static, close_quietly, thread_create, thread_exit, thread_start, yield_now,
};

use jobs::{Outcome, check_pointer, expect, step, wait_until};

user_runtime::main!(run);

const PAGE: u64 = user::PAGE_SIZE;
/// More handles than a program can have.
const HANDLES: usize = 300;
/// More ranges than an address space can have.
const RANGES: usize = 1100;
/// Bytes that a thread of this program has mapped: its stack, and one page for
/// the 64 bytes at its thread pointer.
const THREAD_BYTES: u64 = STACK_BYTES + PAGE;
/// A closure that owns this much has a heap segment of its own.
const LARGE: usize = 1 << 20;

fn run(start: &Start) -> u64 {
    jobs::serve(start, |job, channel| match job {
        b"block" => block(),
        b"delegated child" => delegated::round_trip(),
        b"values" => values(),
        b"in turn" => in_turn(),
        b"beside" => beside(),
        b"stack" => stack(),
        b"handles" => handles(),
        b"addresses" => addresses(),
        b"ranges" => ranges(),
        b"threads" => threads(),
        b"dropped" => detached::dropped(),
        b"left" => left(),
        b"itself" => itself(),
        b"running" => running(),
        b"turns" => words::turns(channel),
        b"everyone" => words::everyone(),
        b"scopes" => words::scopes(),
        b"conditions" => words::conditions(),
        b"uncontended" => locks::uncontended(),
        b"mutex" => locks::mutex(channel),
        b"condition" => locks::condition(),
        b"condition deadline" => locks::condition_deadline(),
        b"notify all" => locks::notify_all(channel),
        b"once" => locks::once(channel),
        b"detached warm" => detached::in_batches(8),
        b"detached many" => detached::in_batches(200),
        b"detach itself" => detached::itself(),
        b"detach nested" => detached::nested(start.console()),
        b"detach destructor" => detached::destructor_lock(),
        b"detach destructor exit" => detached::destructor_exit(),
        b"detach mixed" => detached::mixed(),
        b"detach no heap" => detached::no_heap(),
        b"detach at limit" => detached::spawn_at_limit(),
        b"detach early" => detached::early(),
        _ => last_job(job, channel),
    })
}

/// Tells the kernel the workers are set up, and waits for its permission.
fn gate(channel: Handle) -> Outcome {
    step("ready", user_runtime::send(channel, b"ready", &[]))?;
    let mut command = [0];
    step(
        "permission",
        user_runtime::receive(channel, &mut command, &mut []),
    )?;
    expect("the command", command, *b"g")
}

/// Counts how often it is dropped, and owns heap memory.
struct Witness {
    drops: &'static AtomicU64,
    memory: Vec<u8>,
}

impl Witness {
    fn new(drops: &'static AtomicU64, bytes: usize) -> Self {
        drops.store(0, Ordering::SeqCst);
        Self {
            drops,
            memory: alloc::vec![1; bytes],
        }
    }

    /// Something that a closure can do to own this.
    fn size(&self) -> usize {
        self.memory.len()
    }
}

impl Drop for Witness {
    fn drop(&mut self) {
        self.drops.fetch_add(1, Ordering::SeqCst);
    }
}

fn own_space() -> Result<AddressSpace, String> {
    step("own address space", AddressSpace::own())
}

fn mapped_bytes() -> Result<u64, String> {
    step("info", own_space()?.info()).map(|info| info.mapped)
}

/// Takes every free handle slot.
fn fill_handles() -> Vec<Handle> {
    let mut held = Vec::with_capacity(HANDLES);
    while let Ok(handle) = memory::create(PAGE, Rights::READ) {
        held.push(handle);
    }
    held
}

fn free_slots() -> usize {
    let held = fill_handles();
    let count = held.len();
    held.into_iter().for_each(close_quietly);
    count
}

/// What a thread can take from its program: mapped bytes and handle slots. The
/// slots come first, because that needs the heap, which then has its first memory.
fn held() -> Result<(u64, usize), String> {
    let slots = free_slots();
    Ok((mapped_bytes()?, slots))
}

/// The first thread and a later one have what the ABI wants at the pointer, also
/// in a program without thread-local variables.
fn block() -> Outcome {
    check_pointer(16)?;
    let later = step("spawn", thread::spawn(|| check_pointer(16)))?;
    step("join", later.join())?
}

/// Closures take what they capture, and values come back.
fn values() -> Outcome {
    static DROPS: AtomicU64 = AtomicU64::new(0);

    let words = String::from("one two three");
    let split = move || -> Vec<String> { words.split(' ').map(String::from).collect() };
    let split = step("spawn", thread::spawn(split))?;
    let split = step("join", split.join())?;
    expect("words", split.concat().as_str(), "onetwothree")?;

    let nothing = step("spawn", thread::spawn(|| ()))?;
    step("join", nothing.join())?;

    let many = step("spawn", thread::spawn(|| [7u64; 1000]))?;
    let sum: u64 = step("join", many.join())?.iter().sum();
    expect("a large value", sum, 7000)?;

    // The thread drops what it captured, and not what it returns.
    let captured = Witness::new(&DROPS, 10);
    let count = step("spawn", thread::spawn(move || captured.size()))?;
    expect("a captured value", step("join", count.join())?, 10)?;
    expect("drops of it", DROPS.load(Ordering::SeqCst), 1)?;
    let returned = step("spawn", thread::spawn(|| Witness::new(&DROPS, 20)))?;
    let returned = step("join", returned.join())?;
    expect("drops of the value", DROPS.load(Ordering::SeqCst), 0)?;
    drop(returned);
    expect("and after it", DROPS.load(Ordering::SeqCst), 1)?;

    // Any thread can join.
    let inner = step("spawn", thread::spawn(|| 5))?;
    let outer = step("spawn", thread::spawn(move || inner.join()))?;
    expect("a joined join", step("join", outer.join())?, Ok(5))
}

/// Many threads one after another give everything back.
fn in_turn() -> Outcome {
    const THREADS: u64 = 200;

    let before = held()?;
    let mut sum = 0;
    for number in 0..THREADS {
        let thread = step("spawn", thread::spawn(move || number * 2))?;
        sum += step("join", thread.join())?;
    }
    expect("the sum", sum, THREADS * (THREADS - 1))?;
    expect("what is held", held()?, before)
}

/// Threads start and join threads at the same time.
fn beside() -> Outcome {
    const EACH: u64 = 20;

    let before = held()?;
    let mut parents = Vec::new();
    for _ in 0..3 {
        let parent = thread::spawn(|| -> Result<u64, AxiomError> {
            let mut sum = 0;
            for number in 0..EACH {
                let child = thread::spawn(move || {
                    yield_now();
                    number
                })?;
                sum += child.join()?;
            }
            Ok(sum)
        });
        parents.push(step("spawn", parent)?);
    }
    for parent in parents {
        let sum = step("join", parent.join())?;
        expect("a sum", sum, Ok(EACH * (EACH - 1) / 2))?;
    }
    expect("what is held", held()?, before)
}

/// Uses at least 1 KiB of the stack for each of `depth`, and returns their number.
#[inline(never)]
fn use_stack(depth: u64) -> u64 {
    let mut frame = [0u8; 1024];
    black_box(&mut frame);
    let deeper = depth.checked_sub(1).map_or(0, use_stack);
    black_box(&mut frame);
    deeper + 1
}

/// The first address of the calling thread's stack.
fn stack_start() -> Result<u64, String> {
    let local = 0u8;
    let address = black_box(ptr::from_ref(&local)).addr() as u64;
    let region = step("query", own_space()?.query(address))?;
    expect("the state of the stack", region.state, STATE_MAPPED)?;
    let used = region.start + region.length - address;
    expect("a page of stack is enough so far", used < 2 * PAGE, true)?;
    let room = region.length - used >= STACK_BYTES - PAGE;
    expect("the room below", room, true)?;
    Ok(region.start)
}

/// The size of the stack, and the page without memory below it.
fn stack() -> Outcome {
    let thread = step("spawn", thread::spawn(|| (use_stack(56), stack_start())))?;
    let (frames, start) = step("join", thread.join())?;
    expect("the frames", frames, 57)?;
    let gone = step("query", own_space()?.query(start?))?.state;
    expect("the stack is gone", gone == STATE_MAPPED, false)?;

    let guard = thread::spawn(|| -> Result<(u32, u64), String> {
        let below = stack_start()? - 1;
        let region = step("query", own_space()?.query(below))?;
        Ok((region.state, region.length))
    });
    let guard = step("join", step("spawn", guard)?.join())??;
    expect("the guard page", guard, (STATE_RESERVED, PAGE))
}

/// Starts a thread, which has to fail, and checks that nothing is left of it. The
/// closure owns heap memory, but too little for a new segment, because some callers
/// leave no room for one.
fn fails() -> Outcome {
    static DROPS: AtomicU64 = AtomicU64::new(0);

    let witness = Witness::new(&DROPS, 10);
    let before = mapped_bytes()?;
    let refused = thread::spawn(move || witness.size()).err();
    expect("a start", refused, Some(AxiomError::OutOfMemory))?;
    expect("drops of the closure", DROPS.load(Ordering::SeqCst), 1)?;
    expect("mapped bytes", mapped_bytes()?, before)
}

/// A start without a handle slot for the thread, and one without a slot for its
/// memory.
fn handles() -> Outcome {
    static DROPS: AtomicU64 = AtomicU64::new(0);

    let before = held()?;
    let space = own_space()?;
    let mapped = space.info().map(|info| info.mapped);
    let mut witnesses: Vec<Witness> = (0..2).map(|_| Witness::new(&DROPS, LARGE)).collect();
    let mut slots = fill_handles();
    expect("a slot for a full table", slots.is_empty(), false)?;

    let mut refusals = Vec::with_capacity(2);
    while let Some(witness) = witnesses.pop() {
        refusals.push(thread::spawn(move || witness.size()).err());
        // The second start finds one slot.
        slots.pop().into_iter().for_each(close_quietly);
    }
    // Two slots are enough.
    let joined = thread::spawn(|| 3).and_then(JoinHandle::join);
    let mapped_after = space.info().map(|info| info.mapped);
    slots.into_iter().for_each(close_quietly);
    drop(space);

    let refused = Some(AxiomError::OutOfMemory);
    expect("the refusals", refusals, alloc::vec![refused, refused])?;
    expect("a start with two slots", joined, Ok(3))?;
    expect("drops of the closures", DROPS.load(Ordering::SeqCst), 2)?;
    expect("mapped bytes in between", mapped_after, mapped)?;
    expect("what is held", held()?, before)
}

/// Reserves pieces of `length` bytes until the kernel refuses one.
fn reserve_all(space: &AddressSpace, length: u64, starts: &mut Vec<u64>) {
    while starts.len() < starts.capacity() {
        let Ok(start) = space.reserve(0, length) else {
            break;
        };
        starts.push(start);
    }
}

fn release(space: &AddressSpace, start: u64, length: u64) -> Outcome {
    // SAFETY: every caller reserved the range itself and used it for nothing.
    let unmapped = unsafe { space.unmap(start, length, Afterward::Free) };
    step("unmap", unmapped)
}

/// A start without a free range of addresses that is long enough.
fn addresses() -> Outcome {
    let before = held()?;
    let space = own_space()?;
    let mut reserved = Vec::new();
    let mut length = 1 << 30;
    while length > 8 * PAGE {
        length /= 2;
        let mut starts = Vec::with_capacity(64);
        reserve_all(&space, length, &mut starts);
        reserved.extend(starts.into_iter().map(|start| (start, length)));
    }

    let outcome = fails();
    for (start, length) in reserved {
        release(&space, start, length)?;
    }
    drop(space);
    outcome?;
    let again = thread::spawn(|| 4).and_then(JoinHandle::join);
    expect("a start with free addresses", again, Ok(4))?;
    expect("what is held", held()?, before)
}

/// A start whose mapping finds no room in the table of ranges, after the range
/// was reserved.
fn ranges() -> Outcome {
    let before = held()?;
    let space = own_space()?;
    let mut starts = Vec::with_capacity(RANGES);
    reserve_all(&space, PAGE, &mut starts);
    let is_full = starts.len() < starts.capacity();
    let last = starts.pop().ok_or("no range at all")?;
    release(&space, last, PAGE)?;

    let outcome = fails();
    let one_left = [space.reserve(last, PAGE), space.reserve(0, PAGE)];
    release(&space, last, PAGE)?;
    // The guard page and the memory above it take two.
    let second = starts.pop().ok_or("one range only")?;
    release(&space, second, PAGE)?;
    let again = thread::spawn(|| 5).and_then(JoinHandle::join);

    // One call for each run of neighbors: a call walks the whole table.
    for run in starts.chunk_by(|left, right| left + PAGE == *right) {
        let start = *run.first().ok_or("an empty run")?;
        release(&space, start, run.len() as u64 * PAGE)?;
    }
    drop(space);
    expect("a full table of ranges", is_full, true)?;
    outcome?;
    let wanted = [Ok(last), Err(AxiomError::OutOfMemory)];
    expect("the range is free again", one_left, wanted)?;
    expect("a start with two ranges", again, Ok(5))?;
    expect("what is held", held()?, before)
}

/// Threads that fit beside the job's first thread. The kernel test leaves only
/// as many kernel stacks.
const SIBLINGS: usize = 15;
/// Threads whose handles the job closes. The program also needs the console, its
/// job channel, and its address space, and two slots stay free. A start takes no
/// more than that, so only the thread limit can refuse the next one.
const RAW_THREADS: usize = 4;

static RAW_TURN: AtomicUsize = AtomicUsize::new(usize::MAX);

#[repr(align(16))]
struct RawStack([u8; 4096]);

fn raw_threads() -> Outcome {
    static STACKS: Static<[RawStack; RAW_THREADS]> =
        Static::new([const { RawStack([0; 4096]) }; RAW_THREADS]);

    let stacks = STACKS.take().ok_or("the raw stacks were already used")?;
    for (index, stack) in stacks.iter_mut().enumerate() {
        let handle = step("create raw worker", thread_create())?;
        let start = ThreadStart {
            entry: raw_entry as extern "C" fn() -> ! as usize as u64,
            stack: stack
                .0
                .as_mut_ptr()
                .wrapping_add(stack.0.len())
                .expose_provenance() as u64,
            args: [index as u64, 0],
            ..ThreadStart::default()
        };
        // SAFETY: the entry stub never returns and uses this aligned, unique,
        // permanently mapped stack. The worker and its calls use no TLS.
        step("start raw worker", unsafe { thread_start(&handle, &start) })?;
        drop(handle);
    }
    Ok(())
}

#[unsafe(naked)]
extern "C" fn raw_entry() -> ! {
    naked_asm!("call {}", "ud2", sym raw_worker)
}

extern "C" fn raw_worker(index: usize) -> ! {
    // Only the selected worker may publish an observation handle and exit.
    wait_until(|| RAW_TURN.load(Ordering::Relaxed) == index);
    detached::publish_observer();
    thread_exit(0)
}

/// The runtime refuses one more thread while raw and detached threads are live.
fn threads() -> Outcome {
    static IS_OPEN: AtomicBool = AtomicBool::new(false);
    static DETACHED_TURN: AtomicUsize = AtomicUsize::new(usize::MAX);
    const DETACH: usize = 5;

    let before = held()?;
    raw_threads()?;
    let most = free_slots().saturating_sub(2).min(SIBLINGS - RAW_THREADS);
    expect(
        "enough handle slots to reach the thread limit",
        most + RAW_THREADS,
        SIBLINGS,
    )?;
    let mut kept = Vec::new();
    for number in 0..most {
        let thread = step(
            "spawn",
            thread::spawn(move || {
                if number < DETACH {
                    // The job observes these stops one by one before its sweep.
                    wait_until(|| DETACHED_TURN.load(Ordering::Relaxed) == number);
                    detached::publish_observer();
                } else {
                    wait_until(|| IS_OPEN.load(Ordering::Relaxed));
                }
                number
            }),
        )?;
        if number >= DETACH {
            kept.push((thread, number));
        }
    }
    let outcome = fails();

    // Release the attached workers and their slots before taking observation
    // handles for the other workers.
    IS_OPEN.store(true, Ordering::Relaxed);
    for (thread, number) in kept {
        expect("a number", step("join", thread.join())?, number)?;
    }
    for index in 0..RAW_THREADS {
        RAW_TURN.store(index, Ordering::Relaxed);
        detached::stopped(detached::take_observer()?)?;
    }
    for index in 0..DETACH {
        DETACHED_TURN.store(index, Ordering::Relaxed);
        detached::stopped(detached::take_observer()?)?;
    }
    detached::reap()?;
    outcome?;
    expect("what is held after the workers stop", held()?, before)
}

/// A thread that leaves with `thread_exit` has no value, and its memory stays.
fn left() -> Outcome {
    let (mapped, slots) = held()?;
    let thread = thread::spawn(|| -> u64 { thread_exit(5) });
    let joined = step("spawn", thread)?.join();
    expect("a join", joined, Err(AxiomError::NotFound))?;
    expect("what is held", held()?, (mapped + THREAD_BYTES, slots))
}

/// A thread that joins itself is refused and goes on, detached.
fn itself() -> Outcome {
    type Own = JoinHandle<u64>;
    static OWN: AtomicPtr<Own> = AtomicPtr::new(ptr::null_mut());
    static RESULT: AtomicU64 = AtomicU64::new(0);

    let before = held()?;
    let (thread, observer) = detached::observed(|| {
        // Acquire sees the Box written by the publisher.
        wait_until(|| !OWN.load(Ordering::Acquire).is_null());
        // The only receiver takes the pointer after acquiring it.
        let own = OWN.swap(ptr::null_mut(), Ordering::Relaxed);
        // SAFETY: the pointer comes from `into_raw` below, and the swap takes it
        // out for good.
        let own = unsafe { Box::from_raw(own) };
        let result = own.join().err().map_or(1, |error| u64::from(error.code()));
        // Counts the result only. The test waits for the thread separately.
        RESULT.store(result + 1000, Ordering::Relaxed);
        0
    })?;
    let own = Box::into_raw(Box::new(thread));
    // Release publishes the initialized Box to the joining thread.
    OWN.store(own, Ordering::Release);
    detached::stopped(observer)?;
    step(
        "join a collector",
        step("spawn a collector", thread::spawn(|| ()))?.join(),
    )?;

    let refused = u64::from(AxiomError::InvalidArgument.code()) + 1000;
    // The observer has already waited for the thread to stop.
    expect("the join", RESULT.load(Ordering::Relaxed), refused)?;
    expect("what is held", held()?, before)
}

/// Leaves a thread that never ends.
fn running() -> Outcome {
    let thread = thread::spawn(|| -> u64 {
        loop {
            core::hint::spin_loop();
        }
    });
    step("spawn", thread).map(drop)
}

/// A frame that reaches from the start of a stack past the guard page.
const LEAP: usize = 0x1_3000;

/// Has a frame of [`LEAP`] bytes, and uses only its lowest one. Without an access
/// to every page on the way, this would write below the guard page.
#[inline(never)]
fn leap() {
    let mut frame = MaybeUninit::<[u8; LEAP]>::uninit();
    let lowest = black_box(&mut frame).as_mut_ptr().cast::<u8>();
    // SAFETY: the byte is the first one of `frame`.
    unsafe { lowest.write_volatile(1) };
    black_box(&mut frame);
}

/// Bytes below the guard page that [`leap`] could reach.
const BELOW: u64 = 4 * PAGE;

/// Maps [`BELOW`] bytes at the lowest free address. The memory of a thread that
/// starts next comes directly above.
fn map_below() -> Outcome {
    let memory = memory::create(BELOW, Rights::READ.union(Rights::WRITE));
    let request = MapRequest {
        object: u64::from(step("memory", memory)?.to_raw()),
        length: BELOW,
        permissions: Permissions::READ_WRITE.bits(),
        maximum: Permissions::READ_WRITE.bits(),
        ..MapRequest::default()
    };
    step("map", own_space()?.map(&request)).map(drop)
}

/// Whether a write anywhere below the guard page at `guard`, as far as [`leap`]
/// reaches, would succeed. Then only the guard page can stop it.
fn is_writable_below(guard: u64) -> bool {
    let region = own_space().and_then(|space| step("query", space.query(guard - 1)));
    region.is_ok_and(|region| {
        region.start == guard - BELOW
            && region.state == STATE_MAPPED
            && region.permissions == Permissions::READ_WRITE.bits()
    })
}

/// The jobs that end the program from a thread. The first thread waits in a join,
/// so the reply comes from the other one.
fn last_job(job: &[u8], channel: Handle) -> Outcome {
    let work: fn(Handle) = match job {
        b"overflow" => |channel| {
            let guard = stack_start().map_or(0, |start| start - PAGE);
            arm(channel, guard);
            black_box(use_stack(u64::MAX));
        },
        b"leap" => |channel| {
            let guard = stack_start().map_or(0, |start| start - PAGE);
            if !is_writable_below(guard) {
                user_runtime::exit(6);
            }
            arm(channel, guard);
            leap();
        },
        b"panic" => |channel| {
            arm(channel, 0);
            panic!("a thread panics");
        },
        b"exit" => |channel| {
            arm(channel, 0);
            user_runtime::exit(9);
        },
        _ => return Err(String::from("an unknown job")),
    };

    map_below()?;
    let thread = step("spawn", thread::spawn(move || work(channel)))?;
    step("join", thread.join())?;
    Err(String::from("the program goes on"))
}

/// Says that the program must end now, at `address` or above if by a fault.
fn arm(channel: Handle, address: u64) {
    if user_runtime::send(channel, format!("{address:#x}").as_bytes(), &[]).is_err() {
        user_runtime::exit(5);
    }
}
