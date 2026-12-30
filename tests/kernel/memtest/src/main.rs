//! `memtest`: an ordinary program that uses the memory calls and the heap of
//! the runtime. It also exercises the message wrappers in the `msg` image.
//!
//! Slot 0 is the console, and slot 1 one end of a channel. Each message names
//! a job, and the reply is `ok` or what went wrong. A job that ends the
//! program replies with the address that it is about to use wrongly. The
//! program exits with 0 when the other end is closed.

#![no_std]
#![no_main]
#![expect(
    unsafe_code,
    reason = "the jobs use memory by its address, run code they wrote, and fault on purpose"
)]

extern crate alloc;

use alloc::boxed::Box;
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use core::arch::{asm, naked_asm};
use core::fmt;
use core::hint::black_box;
use core::sync::atomic::{AtomicU64, Ordering};

use user_runtime::abi::arch::x86_64::ThreadStart;
use user_runtime::abi::channel::FOREVER;
use user_runtime::abi::memory::{
    MAP_IN_RESERVED, MapRequest, Permissions, RegionInfo, STATE_FREE, STATE_MAPPED, STATE_RESERVED,
};
use user_runtime::abi::thread::ThreadExit;
use user_runtime::abi::{AxiomError, Handle, Rights, user};
use user_runtime::memory::{self, AddressSpace, Afterward};
use user_runtime::{
    OwnedHandle, Start, close_quietly, thread_create, thread_exit, thread_self, thread_set_pointer,
    thread_start, thread_wait, yield_now,
};

user_runtime::main!(run);

const PAGE: u64 = user::PAGE_SIZE;
/// Bytes of a page, as a length.
const PAGE_BYTES: usize = 4096;
/// Every permission. Only a maximum can have them all.
const EVERYTHING: u32 = 7;
const ALL_RIGHTS: Rights = Rights::READ.union(Rights::WRITE).union(Rights::EXECUTE);
const RW: Permissions = Permissions::READ_WRITE;
/// More handles than a program can have.
const HANDLES: usize = 32;
/// More pages than a change makes the CPU forget one by one.
const LARGE: u64 = 100;

type Outcome = Result<(), String>;

/// Makes a failed call the reply, with the step it failed in.
fn step<T>(name: &str, result: Result<T, AxiomError>) -> Result<T, String> {
    result.map_err(|error| format!("{name}: {error:?}"))
}

fn expect<T: PartialEq + fmt::Debug>(name: &str, found: T, wanted: T) -> Outcome {
    if found == wanted {
        return Ok(());
    }
    Err(format!("{name}: {found:?} instead of {wanted:?}"))
}

/// Drives the new runtime entry points from an ordinary process.
fn message_wrappers() -> Result<(), AxiomError> {
    use user_runtime::abi::ObjectKind;
    use user_runtime::{MessageTransfer, channel_create, channel_receive, channel_send};

    let (send, receive) = channel_create(4, 1)?;
    let (mut moved, _peer) = channel_create(9, 0)?;
    let expected = moved.info()?;
    channel_send(
        &send,
        b"ping",
        &mut [MessageTransfer::Move(&mut moved, Rights::READ)],
    )?;
    if moved.info() != Err(AxiomError::InvalidHandle) {
        return Err(AxiomError::InvalidHandle);
    }
    moved.close()?;

    let mut bytes = [0; 4];
    let mut slots = [None];
    let message = channel_receive(&receive, &mut bytes, &mut slots)?;
    if bytes != *b"ping" || message.bytes != 4 || message.handles != 1 || message.sender_label == 0
    {
        return Err(AxiomError::InvalidArgument);
    }
    if channel_receive(&receive, &mut bytes, &mut slots) != Err(AxiomError::Busy) {
        return Err(AxiomError::InvalidArgument);
    }
    let [Some(received)] = slots else {
        return Err(AxiomError::InvalidHandle);
    };
    let info = received.handle.info()?;
    if received.kind() != Some(ObjectKind::Channel)
        || received.rights() != Some(Rights::READ)
        || info.kind() != received.kind()
        || info.rights() != received.rights()
        || info.max_bytes != expected.max_bytes
        || info.max_handles != expected.max_handles
    {
        return Err(AxiomError::InvalidArgument);
    }
    received.handle.close()
}

fn run(start: &Start) -> u64 {
    if start.arg_bytes() == b"messages" {
        return if message_wrappers().is_ok() { 0 } else { 4 };
    }

    let Some(channel) = start.handle(1) else {
        return 2;
    };

    let mut buffer = [0u8; 64];
    loop {
        let length = match user_runtime::receive(channel, &mut buffer, &mut []) {
            Ok((length, _)) => length,
            Err(AxiomError::PeerClosed) => return 0,
            Err(_) => return 3,
        };

        let job = buffer.get(..length).unwrap_or(&[]);
        let outcome = match job {
            b"map" => map(),
            b"protect" => protect(),
            b"code" => code(),
            b"heap" => heap(),
            b"cycles" => cycles(),
            b"exhaust" => exhaust(),
            b"objects" => objects(),
            b"slots" => slots(),
            b"threads" => threads(),
            _ => last_job(job, channel),
        };
        let reply = outcome.err().unwrap_or_else(|| String::from("ok"));
        if user_runtime::send(channel, reply.as_bytes(), &[]).is_err() {
            return 4;
        }
    }
}

/// A request for `length` bytes of `object`, with any permissions later.
fn request(object: Handle, length: u64, permissions: Permissions) -> MapRequest {
    MapRequest {
        object: u64::from(object.to_raw()),
        length,
        permissions: permissions.bits(),
        maximum: EVERYTHING,
        ..MapRequest::default()
    }
}

/// Maps a new object of `pages` pages, readable and writable, that can have
/// any permissions later.
fn map_new(space: &AddressSpace, pages: u64) -> Result<u64, String> {
    let object = step("create", memory::create(pages * PAGE, ALL_RIGHTS))?;
    let mapped = space.map(&request(object, pages * PAGE, RW));
    close_quietly(object);
    step("map", mapped)
}

fn pointer(address: u64) -> *mut u64 {
    core::ptr::with_exposed_provenance_mut(usize::try_from(address).unwrap_or(0))
}

/// Writes 8 bytes at `address`, which a job mapped for itself.
fn store(address: u64, value: u64) {
    // SAFETY: every caller names an aligned address in a range that its job
    // mapped and uses only through these functions. Where the range is not
    // writable, the access faults, and the job wants that.
    unsafe { pointer(address).write_volatile(value) };
}

/// Reads 8 bytes at `address`, which a job mapped for itself.
fn load(address: u64) -> u64 {
    // SAFETY: as in `store`.
    unsafe { pointer(address).read_volatile() }
}

fn set(space: &AddressSpace, (start, pages): (u64, u64), permissions: Permissions) -> Outcome {
    // SAFETY: each job uses its ranges only by address, and only runs code
    // that it wrote there.
    let changed = unsafe { space.protect(start, pages * PAGE, permissions) };
    step("protect", changed)
}

fn unmap(space: &AddressSpace, start: u64, pages: u64) -> Outcome {
    // SAFETY: as in `set`. The job does not use the range again.
    let unmapped = unsafe { space.unmap(start, pages * PAGE, Afterward::Free) };
    step("unmap", unmapped)
}

fn own_space() -> Result<AddressSpace, String> {
    step("own address space", AddressSpace::own())
}

fn mapped_bytes(space: &AddressSpace) -> Result<u64, String> {
    step("info", space.info()).map(|info| info.mapped)
}

/// `map` and `map_in_reserved`, as another part of a program would use them.
fn map() -> Outcome {
    let space = own_space()?;
    let before = mapped_bytes(&space)?;
    let object = step("create", memory::create(2 * PAGE, ALL_RIGHTS))?;
    let start = step("map", space.map(&request(object, 2 * PAGE, RW)))?;
    store(start + PAGE, 7);

    let reserved = step("reserve", space.reserve(0, 4 * PAGE))?;
    let inside = MapRequest {
        address: reserved + PAGE,
        ..request(object, 2 * PAGE, Permissions::READ)
    };
    expect(
        "map in a reservation",
        space.map(&inside),
        Err(AxiomError::AlreadyExists),
    )?;
    let with_flag = MapRequest {
        flags: MAP_IN_RESERVED,
        ..inside
    };
    expect(
        "map with the flag",
        space.map(&with_flag),
        Err(AxiomError::InvalidArgument),
    )?;
    // SAFETY: the reservation was just made here, and nothing relies on it.
    let mapped = unsafe { space.map_in_reserved(&inside) };
    expect("map_in_reserved", mapped, Ok(reserved + PAGE))?;
    expect("the shared page", load(reserved + 2 * PAGE), 7)?;

    let state = |at| step("query", space.query(at)).map(|region| region.state);
    expect("the page before", state(reserved)?, STATE_RESERVED)?;
    expect("the mapping", state(reserved + PAGE)?, STATE_MAPPED)?;
    expect(
        "the page after",
        state(reserved + 3 * PAGE)?,
        STATE_RESERVED,
    )?;

    let outside = MapRequest {
        address: reserved + 4 * PAGE,
        ..inside
    };
    // SAFETY: the kernel refuses the range, because it is not reserved.
    let refused = unsafe { space.map_in_reserved(&outside) };
    expect("outside", refused, Err(AxiomError::NotFound))?;

    unmap(&space, reserved, 4)?;
    unmap(&space, start, 2)?;
    close_quietly(object);
    expect("the last page", state(reserved)?, STATE_FREE)?;
    expect("mapped bytes", mapped_bytes(&space)?, before)
}

/// Permissions come and go, and the bytes stay.
fn protect() -> Outcome {
    let space = own_space()?;
    let start = map_new(&space, 3)?;
    for page in 0..3 {
        store(start + page * PAGE, page + 1);
    }

    let middle = start + PAGE;
    set(&space, (middle, 1), Permissions::READ)?;
    expect("a read-only page", load(middle), 2)?;
    store(start, 11);
    store(start + 2 * PAGE, 13);
    let region: RegionInfo = step("query", space.query(middle))?;
    expect(
        "the middle",
        (region.start, region.length, region.permissions),
        (middle, PAGE, Permissions::READ.bits()),
    )?;

    set(&space, (start, 3), Permissions::NONE)?;
    set(&space, (start, 3), RW)?;
    let values = [load(start), load(middle), load(start + 2 * PAGE)];
    expect("the bytes", values, [11, 2, 13])?;
    store(middle, 12);
    expect("a page that is writable again", load(middle), 12)?;

    // SAFETY: the kernel refuses the call.
    let refused = unsafe { space.protect(start, 4 * PAGE, Permissions::READ) };
    expect("a hole", refused, Err(AxiomError::NotFound))?;
    unmap(&space, start, 3)
}

/// Writes a function that returns `value`: `mov eax, value` and `ret`.
fn write_code(at: u64, value: u8) {
    store(
        at,
        u64::from_le_bytes([0xB8, value, 0, 0, 0, 0xC3, 0xCC, 0xCC]),
    );
}

/// Runs the function that [`write_code`] wrote at `address`.
fn call_code(address: u64) -> u32 {
    let start: *const () = pointer(address).cast_const().cast();
    // SAFETY: every caller wrote a whole function there, for this calling
    // convention. If the page is not executable, the job wants the fault.
    let function: extern "C" fn() -> u32 = unsafe { core::mem::transmute(start) };
    function()
}

/// Code that the program writes runs, changed code runs too, and so does code
/// in a new mapping.
fn code() -> Outcome {
    let space = own_space()?;
    let object = step("create", memory::create(PAGE, ALL_RIGHTS))?;
    let start = step("map", space.map(&request(object, PAGE, RW)))?;

    for value in [42, 43, 44] {
        write_code(start, value);
        set(&space, (start, 1), Permissions::READ_EXECUTE)?;
        expect("the code", call_code(start), u32::from(value))?;
        set(&space, (start, 1), RW)?;
    }

    write_code(start, 45);
    let runs = request(object, PAGE, Permissions::READ_EXECUTE);
    let second = step("an executable map", space.map(&runs))?;
    expect("the code of a new mapping", call_code(second), 45)?;

    unmap(&space, start, 1)?;
    unmap(&space, second, 1)?;
    close_quietly(object);
    Ok(())
}

/// A value whose address must be a multiple of `N`, through its type.
#[repr(align(64))]
struct Line([u8; 64]);
#[repr(align(8192))]
struct TwoPages([u8; 8192]);

/// `Box`, `Vec`, and `String` work, and their addresses fit their types.
fn heap() -> Outcome {
    let mut lines = Vec::new();
    for fill in 0..200u8 {
        lines.push(Box::new(Line([fill; 64])));
        // Something small in between, so that the next line is not at a
        // multiple of 64 by chance.
        lines.push(Box::new(Line([!fill; 64])));
        drop(black_box(Box::new(fill)));
        let small = black_box(format!("{fill}"));
        expect("a string", small.parse(), Ok(fill))?;
    }
    for (index, line) in lines.iter().enumerate() {
        let address = core::ptr::from_ref(&**line).addr();
        expect("a line's address", address % 64, 0)?;
        let [fill, ..] = (index / 2).to_le_bytes();
        let fill = if index % 2 == 0 { fill } else { !fill };
        expect("a line's bytes", line.0 == [fill; 64], true)?;
    }

    let pages: Vec<Box<TwoPages>> = (1..5u8)
        .map(|fill| Box::new(TwoPages([fill; 8192])))
        .collect();
    for pages in &pages {
        expect("two pages", core::ptr::from_ref(&**pages).addr() % 8192, 0)?;
        expect("their ends", pages.0.first(), pages.0.last())?;
    }

    let mut text = String::new();
    for word in 0..5000 {
        text += &format!("{word} ");
    }
    let sum: u32 = text.split_whitespace().flat_map(str::parse::<u32>).sum();
    expect("a long string", sum, 12_497_500)
}

/// More than 1,024 pages, taken and given back several times, in one piece
/// and in many.
fn cycles() -> Outcome {
    const PIECES: usize = 1500;
    // The one empty segment that the heap may keep.
    const SPARE: u64 = 64 * 1024;
    let space = own_space()?;
    let before = mapped_bytes(&space)?;

    let mut after_first = None;
    for round in 0..6u8 {
        let whole = black_box(alloc::vec![round; PIECES * PAGE_BYTES]);
        expect("the last byte", whole.last().copied(), Some(round))?;
        drop(whole);

        let mut pieces: Vec<Vec<u8>> = Vec::new();
        for piece in 0..PIECES {
            let [fill, ..] = piece.to_le_bytes();
            pieces.push(alloc::vec![fill; PAGE_BYTES - 100]);
        }
        let is_kept = pieces.iter().enumerate().all(|(piece, bytes)| {
            let [fill, ..] = piece.to_le_bytes();
            bytes.first() == Some(&fill) && bytes.last() == Some(&fill)
        });
        expect("every piece", is_kept, true)?;
        drop(pieces);

        let mapped = mapped_bytes(&space)?;
        expect("only a spare is left", mapped <= before + SPARE, true)?;
        let wanted = *after_first.get_or_insert(mapped);
        expect("mapped bytes after a round", mapped, wanted)?;
    }
    Ok(())
}

/// Takes all memory there is. The heap says no, and works again afterward.
fn exhaust() -> Outcome {
    let mut held: Vec<Vec<u8>> = Vec::with_capacity(64 * 1024);
    let mut size = 1 << 20;
    while size >= 256 {
        let mut piece = Vec::new();
        if held.len() == held.capacity() || piece.try_reserve_exact(size).is_err() {
            size /= 4;
            continue;
        }
        piece.resize(size, 1u8);
        held.push(piece);
    }
    let bytes: usize = held.iter().map(Vec::len).sum();
    expect("much memory", bytes > 32 << 20, true)?;

    let mut refused: Vec<u8> = Vec::new();
    expect("room", refused.try_reserve(1 << 20).is_err(), true)?;
    let impossible = refused.try_reserve(usize::MAX / 4).is_err();
    expect("room for more than there is", impossible, true)?;
    drop(held);

    let again = black_box(alloc::vec![5u8; 1 << 20]);
    expect("memory again", again.last().copied(), Some(5))
}

/// Other mappings hold every memory object of the kernel.
fn objects() -> Outcome {
    let space = own_space()?;
    let kept = Box::new(0x55u8);
    let mut starts = Vec::with_capacity(256);
    let refusal = loop {
        let object = match memory::create(PAGE, ALL_RIGHTS) {
            Ok(object) => object,
            Err(error) => break error,
        };
        let start = space.map(&request(object, PAGE, RW));
        close_quietly(object);
        starts.push(step("map", start)?);
    };
    expect("the last object", refusal, AxiomError::OutOfMemory)?;

    let mut large: Vec<u8> = Vec::new();
    expect("a new segment", large.try_reserve(1 << 20).is_err(), true)?;
    let small = Box::new(*kept);
    expect("room in the segment it has", *small, 0x55)?;

    for start in starts {
        unmap(&space, start, 1)?;
    }
    expect("a segment again", large.try_reserve(1 << 20).is_ok(), true)
}

/// The heap's first allocation finds one free handle slot, which is too few,
/// and leaves it free. The heap must not have been used before.
fn slots() -> Outcome {
    let mut held = [None; HANDLES];
    for slot in &mut held {
        *slot = memory::create(PAGE, ALL_RIGHTS).ok();
    }
    let is_full = held.last() == Some(&None);
    if let Some(handle) = held.first_mut().and_then(Option::take) {
        close_quietly(handle);
    }

    let mut bytes: Vec<u8> = Vec::new();
    let is_refused = bytes.try_reserve(1).is_err();
    let last = memory::create(PAGE, ALL_RIGHTS);
    let is_still_free = last.is_ok();

    // A message for a check needs the heap, and that needs the slots.
    for handle in held.into_iter().flatten().chain(last.ok()) {
        close_quietly(handle);
    }
    expect("a full handle table", is_full, true)?;
    expect("an allocation without a second slot", is_refused, true)?;
    expect("the slot after it", is_still_free, true)?;
    let has_room = bytes.try_reserve(1).is_ok();
    expect("an allocation with free slots", has_room, true)
}

/// Threads that use the heap beside the first one, and the bytes of the stack
/// of each.
const THREADS: u64 = 3;
const THREAD_STACK: usize = 64 * 1024;
/// More pages than `memory_create` clears without a pause.
const MANY_PAGES: usize = 1200;
/// The most pieces that the other threads can get during a growth, one each at
/// its start and at its end.
const MOST_TAKEN: u64 = 2 * THREADS;

/// Threads that take small pieces, what the first thread does beside them, and the
/// pieces that they got while it was growing the heap.
static READY: AtomicU64 = AtomicU64::new(0);
static GROWTH: AtomicU64 = AtomicU64::new(0);
static TAKEN: AtomicU64 = AtomicU64::new(0);
/// The values of `GROWTH` after 0.
const GROWING: u64 = 1;
const DONE: u64 = 2;

/// Where the threads of [`threads`] begin.
#[unsafe(naked)]
extern "C" fn thread_entry() -> ! {
    naked_asm!("and rsp, -16", "call {}", "ud2", sym use_heap)
}

/// A thread that expects its number as its thread pointer's word.
extern "C" fn use_heap(number: u64) -> ! {
    let is_good = fills_stay(number) && own_number() == number;
    take_beside();
    thread_exit(if is_good { number } else { u64::MAX })
}

/// Takes and gives back pieces of many sizes, and one that needs a new segment
/// each time. Whether every piece keeps its bytes.
fn fills_stay(number: u64) -> bool {
    let [fill, ..] = number.to_le_bytes();
    (0..4).all(|_| {
        let large = black_box(alloc::vec![fill; MANY_PAGES * PAGE_BYTES]);
        let pieces: Vec<Vec<u8>> = (1..200)
            .map(|piece| black_box(alloc::vec![fill; piece * 37]))
            .collect();
        let is_kept = |bytes: &Vec<u8>| bytes.iter().all(|&byte| byte == fill);
        is_kept(&large) && pieces.iter().all(is_kept)
    })
}

/// Takes small pieces until the first thread has done [`grow_beside`], and counts
/// those that it gets while that one grows the heap.
fn take_beside() {
    READY.fetch_add(1, Ordering::SeqCst);
    while GROWTH.load(Ordering::SeqCst) != DONE {
        let was_growing = GROWTH.load(Ordering::SeqCst) == GROWING;
        drop(black_box(Box::new(0u64)));
        if was_growing && GROWTH.load(Ordering::SeqCst) == GROWING {
            TAKEN.fetch_add(1, Ordering::SeqCst);
        }
        yield_now();
    }
}

/// Grows the heap by many pages, and returns how many pieces the other threads got
/// meanwhile. `memory_create` lets them run after each 64 pages, but this thread
/// has the lock of the heap. So they can only get one each if the timer stops
/// this thread just before it takes the lock, or just after it gives it back.
fn grow_beside() -> u64 {
    while READY.load(Ordering::SeqCst) != THREADS {
        yield_now();
    }

    GROWTH.store(GROWING, Ordering::SeqCst);
    let large: Vec<u8> = black_box(Vec::with_capacity(MANY_PAGES * PAGE_BYTES));
    GROWTH.store(DONE, Ordering::SeqCst);
    drop(large);
    TAKEN.load(Ordering::SeqCst)
}

/// The word that the thread pointer names. Before [`threads`] changes it, that is
/// the thread pointer itself.
fn own_number() -> u64 {
    let number;
    // SAFETY: every caller has a thread pointer that names a word of its
    // program.
    unsafe { asm!("mov {}, fs:[0]", out(reg) number, options(nostack, readonly, preserves_flags)) };
    number
}

/// Four threads use the heap at once, each with a thread pointer of its own.
fn threads() -> Outcome {
    let mut words = Vec::new();
    let mut siblings: Vec<(OwnedHandle, u64)> = Vec::new();
    for number in 0..=THREADS {
        words.push(&*Box::leak(Box::new(number)));
    }
    let pointer = |word: &u64| core::ptr::from_ref(word).expose_provenance() as u64;

    for (number, word) in (0..).zip(&words).skip(1) {
        // The program keeps stacks and words, so an error that ends this test
        // early takes nothing from a thread that runs.
        let stack = alloc::vec![0u8; THREAD_STACK].leak();
        let end = stack.as_mut_ptr_range().end.expose_provenance() as u64;
        let start = ThreadStart {
            entry: (thread_entry as extern "C" fn() -> !) as usize as u64,
            stack: end & !15,
            thread_pointer: pointer(word),
            args: [number, 0],
            ..ThreadStart::default()
        };
        let thread = step("thread_create", thread_create())?;
        // SAFETY: the entry never returns, and it uses the stack and the word
        // of the thread pointer. Both live as long as the program.
        step("thread_start", unsafe { thread_start(&thread, &start) })?;
        siblings.push((thread, number));
    }

    let Some(first) = words.first() else {
        return Err(String::from("no word"));
    };
    let before = own_number();
    // SAFETY: only `own_number` uses the thread pointer in this thread, until the
    // old one is back.
    let set = unsafe { thread_set_pointer(pointer(first)) };
    step("thread_set_pointer", set)?;
    let is_good = fills_stay(0xEE);
    let taken = grow_beside();
    let own = own_number();
    // SAFETY: this is the pointer of the runtime. Its first word is the pointer
    // itself.
    let reset = unsafe { thread_set_pointer(before) };

    for (thread, number) in &siblings {
        let end = step("thread_wait", thread_wait(thread, FOREVER))?;
        expect("the end of a thread", end, ThreadExit::Exited(*number))?;
    }
    step("thread_set_pointer", reset)?;
    expect("the bytes of the first thread", is_good, true)?;
    let is_alone = taken <= MOST_TAKEN;
    expect("a growth with the lock of the heap", is_alone, true)?;
    expect("its thread pointer", own, 0)?;
    let own = step("thread_self", thread_self())?;
    expect(
        "a wait for the thread itself",
        thread_wait(&own, 0),
        Err(AxiomError::InvalidArgument),
    )
}

/// A value whose text cannot be made.
struct Unprintable;

impl fmt::Display for Unprintable {
    fn fmt(&self, _: &mut fmt::Formatter<'_>) -> fmt::Result {
        panic!("{Unprintable}")
    }
}

/// The jobs that end the program. Each does something that must not work.
fn last_job(job: &[u8], channel: Handle) -> Outcome {
    if job == b"panic" {
        arm(channel, 0);
        let huge = black_box(alloc::vec![1u8; 1 << 40]);
        return expect("the allocation failed", huge.is_empty(), true);
    }

    if job == b"panic twice" {
        arm(channel, 0);
        panic!("{Unprintable}");
    }

    let space = own_space()?;
    let pages = if job == b"write large" { LARGE } else { 1 };
    let start = map_new(&space, pages)?;
    let last = start + (pages - 1) * PAGE;
    write_code(last, 1);
    match job {
        b"write" | b"write large" => {
            set(&space, (start, pages), Permissions::READ)?;
            arm(channel, last);
            store(last, 2);
        }
        b"write code" => {
            set(&space, (start, pages), Permissions::READ_EXECUTE)?;
            expect("the code", call_code(start), 1)?;
            arm(channel, last);
            store(last, 2);
        }
        b"read" => {
            set(&space, (start, pages), Permissions::NONE)?;
            arm(channel, last);
            black_box(load(last));
        }
        b"run" => {
            set(&space, (start, pages), Permissions::READ_EXECUTE)?;
            expect("the code", call_code(start), 1)?;
            set(&space, (start, pages), RW)?;
            arm(channel, start);
            black_box(call_code(start));
        }
        _ => return Err(String::from("an unknown job")),
    }

    Err(String::from("the access worked"))
}

/// Says that the program must end now, at `address` if by a fault.
fn arm(channel: Handle, address: u64) {
    if user_runtime::send(channel, format!("{address:#x}").as_bytes(), &[]).is_err() {
        user_runtime::exit(5);
    }
}
