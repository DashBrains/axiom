//! File and disk handovers with one CPU. Hooks choose which call can go on at
//! each boundary. The final check runs the shell's real reboot command.

#![expect(clippy::expect_used, reason = "a QEMU test case fails by panicking")]

use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use abi::fs::{CREATE, DIRECTORY, EXCLUSIVE, SEEK_SET, TRUNCATE};
use abi::{AxiomError, Handle, Rights, syscall, user};
use alloc::boxed::Box;
use handle_table::Access;
use object_arena::ObjectId;

use super::checks::Checks;
use super::hooks::{Fillers, has_stopped, is_waiting, resources, settles, warm_up};
use super::proxy::{DATA, PATH_A, PATH_B, Proxy, raw};
use crate::arch::paging::PageChange;
use crate::console::{self, shell::ShellTask};
use crate::filesystem;
use crate::filesystem::turn::{Target, Turn, owns_disk};
use crate::objects::{self, with_objects};
use crate::process;
use crate::scheduler::task::Executor;
use crate::scheduler::{self, Block, ThreadEnd, ThreadState, clock};
use crate::synchronization::{Lock, LockName};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Point {
    DiskAcquired,
    DiskQueued,
    DiskReleased,
    ReadData,
    OpenReserved,
    OpenPinned,
    Changed,
    BeforeReset,
}

struct Action {
    point: Point,
    slot: usize,
    run: Box<dyn FnOnce() + Send>,
}

static ACTIONS: Lock<[Option<Action>; 8]> = Lock::new(LockName::Test, [const { None }; 8]);

pub(crate) fn at(point: Point) {
    let slot = scheduler::current_slot();
    let action = ACTIONS
        .lock()
        .iter_mut()
        .find_map(|entry| entry.take_if(|action| (action.point, action.slot) == (point, slot)));
    if let Some(action) = action {
        (action.run)();
    }
}

fn on(point: Point, slot: usize, run: impl FnOnce() + Send + 'static) {
    let action = Action {
        point,
        slot,
        run: Box::new(run),
    };
    let mut actions = ACTIONS.lock();
    let entry = actions
        .iter_mut()
        .find(|entry| entry.is_none())
        .expect("room for a hook");
    *entry = Some(action);
}

fn mark(slot: usize) {
    with_objects(|_, _| scheduler::mark(slot, ThreadEnd::WithProcess));
}

#[track_caller]
fn turns(mut ready: impl FnMut() -> bool) {
    for _ in 0..2_000 {
        if ready() {
            return;
        }
        scheduler::yield_now();
    }
    panic!("the file test did not reach its next condition");
}

#[track_caller]
fn blocked(slot: usize, reason: Block) {
    turns(|| scheduler::state(slot) == ThreadState::Blocked(reason));
}

fn proxy() -> (Proxy, Handle) {
    let root = objects::boot_handles().expect("boot handles").root;
    let (p, grants) = super::msg::current(&[(root, Rights::READ | Rights::WRITE)]);
    (p, *grants.first().expect("a directory"))
}

const READ: u64 = Rights::READ.bits() as u64;
const RW: u64 = READ | Rights::WRITE.bits() as u64;

fn args(p: &mut Proxy, root: Handle, (name, flags): (&str, u64)) -> [u64; 5] {
    let (pointer, length) = p.path(PATH_A, name.as_bytes());
    [raw(root), pointer, length, flags, 0]
}

fn sync_args(root: Handle) -> [u64; 5] {
    [raw(root), 0, 0, 0, 0]
}

fn clean() -> bool {
    filesystem::disk_check()
        .expect("disk mounted")
        .expect("disk checked")
        .clean
}

pub(super) fn run() {
    let mut checks = Checks::new("smp-files");
    warm_up();
    let before = resources();

    shared_writes(&mut checks);
    waiting_read(&mut checks);
    fifo(&mut checks);
    marked_closers(&mut checks);
    open_slots(&mut checks);
    marked_changes(&mut checks);
    checks
        .check("all file and process resources return")
        .equals(resources(), before);
    assert!(ACTIONS.lock().iter().all(Option::is_none), "all hooks ran");

    reboot_with_writes(checks);
}

fn line(mut number: u32) -> [u8; 8] {
    let mut line = *b"0000000\n";
    for digit in line.iter_mut().rev().skip(1) {
        *digit = b'0' + u8::try_from(number % 10).expect("one digit");
        number /= 10;
    }
    line
}

fn shared_writes(c: &mut Checks) {
    let (mut p, root) = proxy();
    let file = p.open(root, "numbered", CREATE | RW).expect("a RAM file");
    let mut first = p.sibling();
    let mut second = p.sibling();
    let disk = Turn::take(Target::Disk).expect("kernel disk turn");

    let other = DATA + user::PAGE_SIZE;
    p.write(DATA, &line(0));
    p.write(other, &line(1));
    first.post(syscall::WRITE, [raw(file), DATA, 8, 0, 0]);
    blocked(first.slot, Block::Turn);
    second.post(syscall::WRITE, [raw(file), other, 8, 0, 0]);
    blocked(second.slot, Block::Turn);
    // Both have passed the buffer checks. Only the first may have read
    // the open-file position.
    drop(disk);
    turns(|| first.is_done() && second.is_done());
    assert_eq!((first.finish(), second.finish()), (Ok(8), Ok(8)));

    for number in 1..1_000u32 {
        p.write(DATA, &line(number * 2));
        p.write(other, &line(number * 2 + 1));
        first.post(syscall::WRITE, [raw(file), DATA, 8, 0, 0]);
        second.post(syscall::WRITE, [raw(file), other, 8, 0, 0]);
        turns(|| first.is_done() && second.is_done());
        assert_eq!((first.finish(), second.finish()), (Ok(8), Ok(8)));
    }

    p.seek(file, 0, SEEK_SET).expect("rewind");
    let mut numbers = alloc::vec::Vec::new();
    loop {
        let bytes = p.read_file(file, DATA, 1024).expect("numbered records");
        if bytes.is_empty() {
            break;
        }
        let (records, rest) = bytes.as_chunks::<8>();
        assert!(rest.is_empty(), "whole lines");
        numbers.extend(records.iter().map(|record| {
            let text = core::str::from_utf8(record).expect("a numbered line");
            text.strip_suffix('\n')
                .expect("line feed")
                .parse::<u32>()
                .expect("a number")
        }));
    }
    numbers.sort_unstable();
    c.check("two writers preserve every shared position")
        .equals(numbers.into_iter().eq(0..2_000), true);
    p.close(file).expect("close RAM file");
    p.unlink(root, "numbered").expect("remove RAM file");
}

fn waiting_read(c: &mut Checks) {
    let (mut p, root) = proxy();
    let file = p.open(root, "disk/hello.txt", READ).expect("open fixture");
    let space = p.space();
    let missing = DATA + user::PAGE_SIZE;
    let mut first = p.sibling();
    let mut other = p.sibling();
    on(Point::ReadData, first.slot, move || {
        space.change(missing, PageChange::Leave)
    });

    first.post(syscall::READ, [raw(file), missing, 1, 0, 0]);
    turns(|| is_waiting(first.slot));
    other.post(syscall::READ, [raw(file), DATA, 1, 0, 0]);
    turns(|| other.is_done());
    let mut initial = [0];
    p.read(DATA, &mut initial);
    c.check("a read with a missing output page leaves the file position to another reader")
        .equals((other.finish(), initial), (Ok(1), *b"h"));

    space.change(missing, PageChange::Arrive);
    turns(|| first.is_done());
    p.read(missing, &mut initial);
    c.check("the resumed read starts at the new position")
        .equals((first.finish(), initial), (Ok(1), *b"e"));
}

static HELD: AtomicBool = AtomicBool::new(false);

fn hold_disk(slot: usize) {
    HELD.store(false, Ordering::Relaxed);
    on(Point::DiskAcquired, slot, || {
        HELD.store(true, Ordering::Relaxed);
        turns(|| !HELD.load(Ordering::Relaxed));
    });
}

fn let_go() {
    assert!(HELD.swap(false, Ordering::Relaxed), "the owner had a turn");
}

static ORDER: AtomicUsize = AtomicUsize::new(0);

fn order(n: usize) {
    assert_eq!(ORDER.fetch_add(1, Ordering::Relaxed), n, "disk turn order");
}

fn fifo(c: &mut Checks) {
    let (mut victim, victim_root) = proxy();
    let file = victim
        .open(victim_root, "disk/hello.txt", RW)
        .expect("open for reaper");
    victim
        .write_file(file, DATA, b"h")
        .expect("the last close will sync");

    let (mut p, root) = proxy();
    let mut owner = p.sibling();
    let mut queued = [p.sibling(), p.sibling(), p.sibling()];
    let kernel = scheduler::current_slot();
    let first = queued.first().expect("first waiter").slot;
    ORDER.store(0, Ordering::Relaxed);
    hold_disk(owner.slot);
    on(Point::DiskReleased, owner.slot, move || {
        assert!(
            owns_disk(first),
            "handover must already have installed the first waiter"
        );
        mark(first);
        let _new = Turn::take(Target::Disk).expect("old owner asks again");
        order(3);
    });
    for (n, waiter) in queued.iter().skip(1).enumerate() {
        on(Point::DiskAcquired, waiter.slot, move || order(n));
    }
    on(Point::DiskAcquired, kernel, || order(2));

    clock::with_ticks_paused(|| {
        owner.post(syscall::SYNC, sync_args(root));
        turns(|| HELD.load(Ordering::Relaxed));
        for waiter in &mut queued {
            waiter.post(syscall::SYNC, sync_args(root));
            blocked(waiter.slot, Block::Turn);
        }

        on(Point::DiskQueued, kernel, let_go);
        drop(victim);
        turns(|| {
            let ended = has_stopped(first) || scheduler::state(first) == ThreadState::Free;
            ended && owner.is_done()
        });
    });
    c.check("the marked first waiter passes the turn on, before the old owner can retake it")
        .equals(ORDER.load(Ordering::Relaxed), 4);
    let [_, second, third] = &mut queued;
    c.check("the remaining syncs returned").equals(
        [second.finish(), third.finish(), owner.finish()],
        [Ok(0); 3],
    );
}

fn marked_closers(c: &mut Checks) {
    let (mut p, root) = proxy();
    let mut owner = p.sibling();
    let mut front = p.sibling();
    let mut closers = [p.sibling(), p.sibling(), p.sibling()];
    let mut files = [None; 3];
    for file in &mut files {
        let handle = p
            .open(root, "disk/hello.txt", RW)
            .expect("a separate description");
        p.write_file(handle, DATA, b"h")
            .expect("a written description");
        *file = Some(handle);
    }
    let pins = filesystem::disk_usage().expect("mounted").pins;

    hold_disk(owner.slot);
    owner.post(syscall::SYNC, sync_args(root));
    turns(|| HELD.load(Ordering::Relaxed));
    front.post(syscall::SYNC, sync_args(root));
    blocked(front.slot, Block::Turn);
    for (index, (closer, file)) in closers.iter_mut().zip(files).enumerate() {
        let slot = closer.slot;
        if index == 0 {
            on(Point::DiskQueued, slot, move || mark(slot));
        }
        closer.post(syscall::CLOSE, [raw(file.expect("a handle")), 0, 0, 0, 0]);
        blocked(slot, Block::CleanupTurn { slot });
        if index != 0 {
            mark(slot);
        }
    }

    let_go();
    turns(|| {
        front.is_done() && owner.is_done() && closers.iter().all(|closer| has_stopped(closer.slot))
    });
    c.check("three marked closers park and finish behind a live waiter")
        .equals(
            (
                front.finish(),
                owner.finish(),
                filesystem::disk_usage().expect("mounted").pins,
            ),
            (Ok(0), Ok(0), pins - 3),
        );
}

fn process_id(p: &Proxy) -> ObjectId {
    process::object_id(p.process()).expect("proxy object")
}

fn fill_handles(id: ObjectId, leave: usize) {
    with_objects(|arena, _| {
        process::with_handles_taken::<_, AxiomError>(arena, id, |arena, handles| {
            let (_, access, object) = handles.next_from(0).expect("one root handle");
            for _ in leave..handles.free_slots() {
                arena.retain(object).expect("retain root");
                handles.insert(Access::new(access.kind, Rights::READ), object)?;
            }
            Ok(())
        })
        .expect("fill proxy handles");
    });
}

/// Looks for a free arena slot and counts free handle slots, which ordinary
/// resource counts cannot see while reservations are live.
fn vacant(p: &Proxy) -> (bool, usize) {
    let id = process_id(p);
    with_objects(|arena, _| {
        let process = arena
            .get(id)
            .expect("live proxy")
            .as_process()
            .expect("process");
        (arena.has_free_slot(), process.handles.free_slots())
    })
}

fn open_slots(c: &mut Checks) {
    let (mut p, root) = proxy();
    let fillers = Fillers::new();
    let before = resources();
    c.check("a full arena refuses to create without effects")
        .equals(
            (p.open(root, "disk/refused.txt", CREATE | RW), resources()),
            (Err(AxiomError::OutOfMemory), before),
        );
    drop(fillers);

    let (mut full, full_root) = proxy();
    fill_handles(process_id(&full), 0);
    let before = resources();
    c.check("a full handle table refuses to create without effects")
        .equals(
            (
                full.open(full_root, "disk/refused.txt", CREATE | RW),
                resources(),
            ),
            (Err(AxiomError::OutOfMemory), before),
        );
    drop(full);
    c.check("neither full table left a name").equals(
        p.open(root, "disk/refused.txt", READ),
        Err(AxiomError::NotFound),
    );

    let disk = Turn::take(Target::Disk).expect("hold disk before open");
    let request = args(&mut p, root, ("disk/reserved.txt", CREATE | RW));
    p.post(syscall::OPEN, request);
    blocked(p.slot(), Block::Turn);
    let fillers = Fillers::new();
    fill_handles(process_id(&p), 0);
    drop(disk);

    turns(|| p.is_done());
    let handle = p.finish().expect("the open used its reservations");
    let handle = Handle::from_raw(u32::try_from(handle).expect("valid handle"));
    drop(fillers);
    c.check("open fills both reservations with both tables otherwise full")
        .equals(p.close(handle), Ok(()));
    p.unlink(root, "disk/reserved.txt").expect("clean up");

    let (mut p, root) = proxy();
    let fillers = Fillers::leaving(1);
    fill_handles(process_id(&p), 1);
    let before = (resources(), vacant(&p));
    assert_eq!(before.1, (true, 1), "one place in each table");
    c.check("a refused disk operation returns both slots and its pin")
        .equals(
            (
                p.open(root, "disk/hello.txt", CREATE | EXCLUSIVE | RW),
                (resources(), vacant(&p)),
            ),
            (Err(AxiomError::AlreadyExists), before),
        );
    drop(fillers);
}

fn marked_changes(c: &mut Checks) {
    let (mut observer, root) = proxy();
    let baseline = filesystem::disk_usage().expect("mounted").pins;
    for (point, name) in [
        (Point::OpenReserved, "disk/before.txt"),
        (Point::OpenPinned, "disk/during.txt"),
    ] {
        let (mut p, dir) = proxy();
        let slot = p.slot();
        on(point, slot, move || mark(slot));
        let request = args(&mut p, dir, (name, CREATE | RW));
        p.post(syscall::OPEN, request);
        turns(|| has_stopped(slot));
        drop(p);
        assert!(settles(
            || filesystem::disk_usage().expect("mounted").pins == baseline
        ));
    }
    c.check("a mark before disk work creates nothing").equals(
        observer.open(root, "disk/before.txt", READ),
        Err(AxiomError::NotFound),
    );
    let (mut queued, dir) = proxy();
    let disk = Turn::take(Target::Disk).expect("a disk owner before the opener");
    let request = args(&mut queued, dir, ("disk/queued.txt", CREATE | RW));
    let slot = queued.slot();
    queued.post(syscall::OPEN, request);
    blocked(slot, Block::Turn);
    let fillers = Fillers::new();
    fill_handles(process_id(&queued), 0);
    assert_eq!(
        vacant(&queued),
        (false, 0),
        "the opener owns the last places"
    );
    mark(slot);
    turns(|| has_stopped(slot));
    assert_eq!(
        vacant(&queued),
        (true, 1),
        "the opener returned both places"
    );
    drop(disk);
    drop(fillers);
    drop(queued);
    c.check("a marked opener leaves the queue and returns its reservations")
        .equals(
            observer.open(root, "disk/queued.txt", READ),
            Err(AxiomError::NotFound),
        );

    let created = observer
        .open(root, "disk/during.txt", READ)
        .expect("the marked create left a file");
    c.check("an ended create closes its pin and leaves a clean volume")
        .equals(clean(), true);
    observer.close(created).expect("close file");

    let (mut p, dir) = proxy();
    let file = p
        .open(dir, "disk/during.txt", RW)
        .expect("open for truncate");
    p.write_file(file, DATA, b"longer").expect("write file");
    let slot = p.slot();
    on(Point::Changed, slot, move || mark(slot));
    p.post(syscall::TRUNCATE, [raw(file), 2, 0, 0, 0]);
    turns(|| has_stopped(slot));
    // The reaper has not had a turn and cannot be the source of the sync.
    c.check("the marked truncate syncs before its turn ends")
        .equals(clean(), true);
    drop(p);

    let (mut p, dir) = proxy();
    let slot = p.slot();
    on(Point::Changed, slot, move || mark(slot));
    let request = args(&mut p, dir, ("disk/marked", 0));
    p.post(syscall::MKDIR, request);
    turns(|| has_stopped(slot));
    c.check("a marked mkdir syncs its change without a second turn")
        .equals(clean(), true);
    drop(p);
    let created = observer
        .open(root, "disk/marked", READ | DIRECTORY)
        .expect("directory exists");
    observer.close(created).expect("close directory");
    observer
        .rmdir(root, "disk/marked")
        .expect("remove directory");
    observer
        .unlink(root, "disk/during.txt")
        .expect("remove file");
}

fn reboot_with_writes(mut c: Checks) -> ! {
    let (mut p, root) = proxy();
    let file = p
        .open(root, "disk/reboot.txt", CREATE | TRUNCATE | RW)
        .expect("open for reboot");
    let late_file = p
        .open(root, "disk/hello.txt", RW)
        .expect("open another file");
    let mut first = p.sibling();
    let mut late = p.sibling();
    let kernel = scheduler::current_slot();
    let late_slot = late.slot;
    p.write(DATA, b"before");
    p.write(PATH_B, b"after");
    hold_disk(first.slot);
    first.post(syscall::WRITE, [raw(file), DATA, 6, 0, 0]);
    turns(|| HELD.load(Ordering::Relaxed));

    on(Point::DiskQueued, kernel, move || {
        late.post(syscall::WRITE, [raw(late_file), PATH_B, 5, 0, 0]);
        blocked(late_slot, Block::Turn);
        let_go();
    });
    on(Point::BeforeReset, kernel, move || {
        c.check("reboot keeps the turn with a write still queued")
            .equals(
                (owns_disk(kernel), scheduler::state(late_slot)),
                (true, ThreadState::Blocked(Block::Turn)),
            );
        c.finish();
    });
    console::inject_input(b"reboot\r");
    // The proxies live until the reset, so their final closes cannot do the sync.
    let mut shell = ShellTask::new();
    let mut executor: Executor<'_, 1> = Executor::new();
    executor.spawn(&mut shell).expect("run the shell");
    executor.run();
}
