//! File and disk handovers with one CPU. Hooks choose which call can go on at
//! each boundary. The final check runs the shell's real reboot command.

#![expect(clippy::expect_used, reason = "a QEMU test case fails by panicking")]

use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use abi::fs::{APPEND, CREATE, DIRECTORY, EXCLUSIVE, SEEK_CURRENT, SEEK_SET, TRUNCATE};
use abi::{AxiomError, Handle, ObjectKind, Rights, syscall, user};
use alloc::boxed::Box;
use handle_table::Access;
use object_arena::ObjectId;

use super::checks::Checks;
use super::hooks::{Fillers, has_stopped, is_waiting, resources, settles, warm_up};
use super::proxy::{DATA, PATH_A, PATH_B, Proxy, raw};
use super::smp_fixture::{Placement, cpu, spin_until};
use crate::arch::paging::PageChange;
use crate::arch::testing::{apic_id, with_timer_stopped};
use crate::console::{self, shell::ShellTask};
use crate::filesystem;
use crate::filesystem::turn::{Target, Turn, owns_disk, reaper_granted};
use crate::objects::{self, with_objects};
use crate::process;
use crate::scheduler::task::Executor;
use crate::scheduler::{self, Block, ThreadEnd, ThreadPlace, ThreadState};
use crate::synchronization::{Lock, LockName};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Point {
    DiskAcquired,
    DiskQueued,
    DiskReleased,
    ReadData,
    WriteData,
    OpenReserved,
    OpenPinned,
    Changed,
    GrowTurn,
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
    if parallel() {
        spin_until(ready);
        return;
    }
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
    if parallel() {
        parallel_fifo(&mut checks);
        for index in 1..=3 {
            super::smp_fixture::mask_timer(cpu(index));
        }
        nested_file_waits_for_disk(&mut checks);
        checks
            .check("the writers return their file and process resources")
            .equals(resources(), before);
        reboot_with_writes(checks);
    }
    waiting_read(&mut checks);
    append_and_seek(&mut checks);
    marked_write(&mut checks);
    closed_base(&mut checks);
    fifo(&mut checks);
    marked_waiter_skipped(&mut checks);
    marked_closers(&mut checks);
    open_slots(&mut checks);
    marked_changes(&mut checks);
    staged_growth(&mut checks);
    restarted_growth(&mut checks);
    nested_file_waits_for_disk(&mut checks);
    checks
        .check("all file and process resources return")
        .equals(resources(), before);
    assert!(ACTIONS.lock().iter().all(Option::is_none), "all hooks ran");

    reboot_with_writes(checks);
}

fn parallel() -> bool {
    apic_id(cpu(3)).is_some()
}

fn writers(proxy: &mut Proxy) -> [(super::proxy::Sibling, Option<Placement>); 2] {
    if parallel() {
        return [cpu(2), cpu(3)].map(|target| {
            let (sibling, placement) = proxy.sibling_on_cpu(target);
            spin_until(|| scheduler::claimed_on(sibling.slot) == Some(target));
            (sibling, Some(placement))
        });
    }
    [(); 2].map(|()| (proxy.sibling(), None))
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
    let [(mut first, _first_place), (mut second, _second_place)] = writers(&mut p);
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

    for start in (1..1_000u32).step_by(64) {
        let end = (start + 64).min(1_000);
        let even: alloc::vec::Vec<_> = (start..end).flat_map(|number| line(number * 2)).collect();
        let odd: alloc::vec::Vec<_> = (start..end)
            .flat_map(|number| line(number * 2 + 1))
            .collect();
        let written = u64::from(end - start) * 8;
        p.write(DATA, &even);
        p.write(other, &odd);
        first.post(syscall::WRITE, [raw(file), DATA, written, 0, 0]);
        second.post(syscall::WRITE, [raw(file), other, written, 0, 0]);
        turns(|| first.is_done() && second.is_done());
        assert_eq!(
            (first.finish(), second.finish()),
            (Ok(written), Ok(written))
        );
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

    on(Point::ReadData, first.slot, move || {
        space.change(missing, PageChange::Leave);
    });
    first.post(syscall::READ, [raw(file), missing, 1, 0, 0]);
    turns(|| is_waiting(first.slot));
    p.close(file).expect("close the waiting reader's handle");
    space.change(missing, PageChange::Arrive);
    turns(|| first.is_done());
    c.check("the resumed read rechecks a closed handle")
        .equals(first.finish(), Err(AxiomError::InvalidHandle));
}

fn append_and_seek(c: &mut Checks) {
    let (mut p, root) = proxy();
    let a = p
        .open(root, "append", CREATE | APPEND | RW)
        .expect("create append file");
    let b = p
        .open(root, "append", APPEND | RW)
        .expect("another description");
    let mut second = p.sibling();
    let disk = Turn::take(Target::Disk).expect("disk turn");
    second.post(syscall::SEEK, [raw(b), 7, SEEK_SET, 0, 0]);
    turns(|| second.is_done());
    let set = second.finish();
    second.post(syscall::SEEK, [raw(b), 2, SEEK_CURRENT, 0, 0]);
    turns(|| second.is_done());
    c.check("set and current seeks finish with the disk turn held")
        .equals((set, second.finish()), (Ok(7), Ok(9)));

    p.write(DATA, b"ab");
    let other = DATA + user::PAGE_SIZE;
    p.write(other, b"cd");
    p.post(syscall::WRITE, [raw(a), DATA, 2, 0, 0]);
    blocked(p.slot(), Block::Turn);
    second.post(syscall::WRITE, [raw(b), other, 2, 0, 0]);
    blocked(second.slot, Block::Turn);
    drop(disk);

    turns(|| p.is_done() && second.is_done());
    assert_eq!((p.finish(), second.finish()), (Ok(2), Ok(2)));
    p.seek(a, 0, SEEK_SET).expect("rewind");
    c.check("separate append descriptions use the end in disk turn order")
        .equals(p.read_file(a, DATA, 4), Ok(b"abcd".to_vec()));
    p.close(b).expect("close");
    p.close(a).expect("close");
    p.unlink(root, "append").expect("remove file");
}

fn marked_write(c: &mut Checks) {
    let (mut p, root) = proxy();
    let file = p.open(root, "disk/wrote.txt", CREATE | RW).expect("create");
    p.close(file).expect("sync the create");
    let file = p
        .open(root, "disk/wrote.txt", RW)
        .expect("open unwritten description");

    let mut writer = p.sibling();
    let slot = writer.slot;
    on(Point::WriteData, slot, move || mark(slot));
    p.write(DATA, b"w");
    writer.post(syscall::WRITE, [raw(file), DATA, 1, 0, 0]);
    turns(|| has_stopped(slot));
    let position = p.seek(file, 0, SEEK_CURRENT);
    p.close(file).expect("close the marked writer's file");
    c.check("a marked writer stores its position and the last close syncs")
        .equals((position, clean()), (Ok(1), true));
    p.unlink(root, "disk/wrote.txt").expect("remove file");
}

fn closed_base(c: &mut Checks) {
    let (mut p, root) = proxy();
    p.mkdir(root, "open-base").expect("create directory");
    let base = p.open(root, "open-base", DIRECTORY | RW).expect("base");
    let mut opener = p.sibling();
    let request = args(&mut p, base, ("child", CREATE | RW));
    hold_at(Point::OpenPinned, opener.slot);
    opener.post(syscall::OPEN, request);
    turns(|| HELD.load(Ordering::Relaxed));
    p.close(base).expect("close the base handle");
    let_go();

    turns(|| opener.is_done());
    let handle = opener.finish().expect("open from the retained base");
    let handle = Handle::from_raw(u32::try_from(handle).expect("valid handle"));
    p.close(handle).expect("close the child");
    c.check("open releases its retained base after the disk turn")
        .equals(p.unlink(root, "open-base/child"), Ok(()));
    p.rmdir(root, "open-base").expect("remove directory");
}

static HELD: AtomicBool = AtomicBool::new(false);

fn hold_at(point: Point, slot: usize) {
    HELD.store(false, Ordering::Relaxed);
    on(point, slot, || {
        HELD.store(true, Ordering::Relaxed);
        turns(|| !HELD.load(Ordering::Relaxed));
    });
}

fn let_go() {
    assert!(HELD.swap(false, Ordering::Relaxed), "the owner had a turn");
}

static ORDER: AtomicUsize = AtomicUsize::new(0);
static DISK_WAKE_FROM: AtomicUsize = AtomicUsize::new(usize::MAX);
static DISK_WAKES: AtomicUsize = AtomicUsize::new(0);

/// Counts only the notification from the selected disk owner to the kernel thread.
pub(crate) fn has_kernel_work() {
    if scheduler::current_slot() == DISK_WAKE_FROM.load(Ordering::Relaxed)
        && (owns_disk(ThreadPlace::KERNEL) || reaper_granted())
    {
        DISK_WAKES.fetch_add(1, Ordering::Relaxed);
    }
}

fn order(n: usize) {
    assert_eq!(ORDER.fetch_add(1, Ordering::Relaxed), n, "disk turn order");
}

fn parallel_fifo(c: &mut Checks) {
    let (mut p, root) = proxy();
    let targets = [cpu(1), cpu(2), cpu(3), cpu(1)];
    let mut waiters: alloc::vec::Vec<_> = targets
        .into_iter()
        .map(|target| {
            let (sibling, placement) = p.sibling_on_cpu(target);
            spin_until(|| scheduler::claimed_on(sibling.slot) == Some(target));
            (sibling, placement)
        })
        .collect();
    ORDER.store(0, Ordering::Relaxed);
    let disk = Turn::take(Target::Disk).expect("kernel disk turn");
    for (n, (waiter, _)) in waiters.iter_mut().enumerate() {
        on(Point::DiskAcquired, waiter.slot, move || order(n));
        waiter.post(syscall::SYNC, sync_args(root));
        blocked(waiter.slot, Block::Turn);
    }
    drop(disk);
    turns(|| waiters.iter().all(|(waiter, _)| waiter.is_done()));
    let results: alloc::vec::Vec<_> = waiters.iter_mut().map(|(w, _)| w.finish()).collect();
    c.check("four waiters across three CPUs take the disk turn in FIFO order")
        .equals(
            (ORDER.load(Ordering::Relaxed), results),
            (4, alloc::vec![Ok(0); 4]),
        );

    // A waiter on another CPU marked while queued stops without losing or duplicating the turn.
    ORDER.store(0, Ordering::Relaxed);
    let disk = Turn::take(Target::Disk).expect("kernel disk turn");
    let Some((victim, _)) = waiters.get(1) else {
        panic!("second waiter");
    };
    let victim_slot = victim.slot;
    let mut seq = 0usize;
    for (idx, (waiter, _)) in waiters.iter_mut().enumerate() {
        if idx != 1 {
            let expected = seq;
            seq += 1;
            on(Point::DiskAcquired, waiter.slot, move || order(expected));
        }
        waiter.post(syscall::SYNC, sync_args(root));
        blocked(waiter.slot, Block::Turn);
    }
    mark(victim_slot);
    drop(disk);
    turns(|| {
        has_stopped(victim_slot)
            && waiters
                .iter()
                .enumerate()
                .all(|(idx, (w, _))| idx == 1 || w.is_done())
    });
    let live_results: alloc::vec::Vec<_> = waiters
        .iter_mut()
        .enumerate()
        .filter_map(|(idx, (w, _))| (idx != 1).then(|| w.finish()))
        .collect();
    c.check("a waiter marked on another CPU leaves the rest in FIFO order")
        .equals(
            (ORDER.load(Ordering::Relaxed), live_results),
            (3, alloc::vec![Ok(0); 3]),
        );
}

fn marked_waiter_skipped(c: &mut Checks) {
    let (mut p, root) = proxy();
    let mut queued = [p.sibling(), p.sibling(), p.sibling()];
    let slots = queued.each_ref().map(|waiter| waiter.slot);
    let [first_slot, second_slot, third_slot] = slots;
    let first_place = scheduler::place_of(first_slot).expect("first place");
    let second_place = scheduler::place_of(second_slot).expect("second place");
    ORDER.store(0, Ordering::Relaxed);
    on(Point::DiskAcquired, second_slot, || order(0));
    on(Point::DiskAcquired, third_slot, || order(1));

    let handed_to = with_timer_stopped(|| {
        let disk = Turn::take(Target::Disk).expect("kernel disk turn");
        for waiter in &mut queued {
            waiter.post(syscall::SYNC, sync_args(root));
            blocked(waiter.slot, Block::Turn);
        }
        mark(first_slot);
        drop(disk);
        (owns_disk(first_place), owns_disk(second_place))
    });
    let [first, second, third] = &mut queued;
    c.check("handover skips a waiter already marked to stop")
        .equals(handed_to, (false, true));
    turns(|| has_stopped(first.slot) && second.is_done() && third.is_done());
    c.check("waiters behind a skipped waiter keep FIFO order")
        .equals(
            (
                ORDER.load(Ordering::Relaxed),
                second.finish(),
                third.finish(),
            ),
            (2, Ok(0), Ok(0)),
        );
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
    let first_place = scheduler::place_of(first).expect("first waiter place");
    ORDER.store(0, Ordering::Relaxed);
    hold_at(Point::DiskAcquired, owner.slot);
    on(Point::DiskReleased, owner.slot, move || {
        assert!(
            owns_disk(first_place),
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

    let last_user = queued.last().expect("last user waiter").slot;
    DISK_WAKES.store(0, Ordering::Relaxed);
    DISK_WAKE_FROM.store(last_user, Ordering::Relaxed);
    with_timer_stopped(|| {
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
    DISK_WAKE_FROM.store(usize::MAX, Ordering::Relaxed);
    c.check("handover tells the kernel thread it has work")
        .equals(DISK_WAKES.load(Ordering::Relaxed), 1);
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

    hold_at(Point::DiskAcquired, owner.slot);
    owner.post(syscall::SYNC, sync_args(root));
    turns(|| HELD.load(Ordering::Relaxed));
    front.post(syscall::SYNC, sync_args(root));
    blocked(front.slot, Block::Turn);
    for (index, (closer, file)) in closers.iter_mut().zip(files).enumerate() {
        let slot = closer.slot;
        if index == 0 {
            on(Point::DiskQueued, slot, move || mark(slot));
        }
        let place = scheduler::place_of(slot).expect("closer place");
        closer.post(syscall::CLOSE, [raw(file.expect("a handle")), 0, 0, 0, 0]);
        blocked(slot, Block::CleanupTurn { place });
        if index != 0 {
            mark(slot);
        }
    }

    let switches = |closer: &super::proxy::Sibling| scheduler::switch_ins(closer.slot);
    let before = closers.each_ref().map(switches);
    for _ in 0..3 {
        scheduler::yield_now();
    }
    c.check("marked closers stay parked until the disk is handed over")
        .equals(closers.each_ref().map(switches), before);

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
        process::with_handles::<_, AxiomError>(arena, id, |arena, handles| {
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
        (
            arena.has_free_slot(),
            process.lock_handles().handles.free_slots(),
        )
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
    process::refuse_handle_growth(full.process(), true);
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

fn staged_growth(c: &mut Checks) {
    let (mut grower, root) = proxy();
    let name = "disk/growing.bin";
    let file = grower.open(root, name, CREATE | RW).expect("growth file");
    grower.write_file(file, DATA, b"old").expect("old bytes");
    grower.close(file).expect("start from a clean file");
    let file = grower.open(root, name, RW).expect("growth file");
    let (mut reader, reader_root) = proxy();
    let observing = reader
        .open(reader_root, name, READ)
        .expect("other description");

    let slot = grower.slot();
    on(Point::GrowTurn, slot, move || {
        hold_at(Point::GrowTurn, slot)
    });
    grower.post(syscall::TRUNCATE, [raw(file), 4096, 0, 0, 0]);
    turns(|| HELD.load(Ordering::Relaxed));
    let initial = reader.stat(observing).expect("the old size during growth");
    reader
        .sync(reader_root)
        .expect("sync an independent directory");
    let report = filesystem::disk_check()
        .expect("mounted")
        .expect("a checked chain");
    c.check("another file call sees the old size and sync leaves the staged chain unclean")
        .equals(
            (initial.size, report.clean, report.lost_clusters),
            (3, false, 1),
        );
    let_go();

    turns(|| grower.is_done());
    assert_eq!(grower.finish(), Ok(0));
    let after = reader.stat(observing).expect("the final size");
    assert_eq!(reader.read_file(observing, DATA, 3), Ok(b"old".to_vec()));
    c.check("the last growth turn publishes the new size and zeros it")
        .equals(
            (after.size, reader.read_file(observing, DATA, 1024), clean()),
            (4096, Ok(alloc::vec![0; 1024]), true),
        );

    let free = filesystem::disk_free()
        .expect("disk mounted")
        .expect("free clusters");
    on(Point::GrowTurn, slot, move || {
        hold_at(Point::GrowTurn, slot)
    });
    grower.post(syscall::TRUNCATE, [raw(file), 8192, 0, 0, 0]);
    turns(|| HELD.load(Ordering::Relaxed));
    mark(slot);
    let_go();
    turns(|| has_stopped(slot));
    drop(grower);
    let report = filesystem::disk_check()
        .expect("mounted")
        .expect("cancelled growth");
    let size = reader
        .stat(observing)
        .expect("the size after the mark")
        .size;
    c.check("a mark between growth turns gives back every staged cluster")
        .equals(
            (
                size,
                report.free_clusters,
                report.lost_clusters,
                report.clean,
            ),
            (4096, free, 0, true),
        );
    reader.close(observing).expect("close the observed file");
    reader
        .unlink(reader_root, name)
        .expect("remove growth fixture");
}

fn restarted_growth(c: &mut Checks) {
    let (mut grower, root) = proxy();
    let name = "disk/restarted.bin";
    let file = grower.open(root, name, CREATE | RW).expect("growth file");
    grower
        .write_file(file, DATA, b"old")
        .expect("initial bytes");
    grower.close(file).expect("close the written description");
    let file = grower.open(root, name, RW).expect("fresh description");
    grower.truncate(file, 3).expect("same size");
    assert_eq!(grower.truncate(file, u64::MAX), Err(AxiomError::NoSpace));
    let id = process_id(&grower);
    with_objects(|arena, _| {
        process::with_handles::<_, AxiomError>(arena, id, |arena, handles| {
            let object = handles.get(file, Access::new(ObjectKind::File, Rights::WRITE))?;
            assert!(!arena.get(object).expect("file object").as_file()?.written());
            Ok(())
        })
        .expect("unwritten description after refusal");
    });
    let (mut other, other_root) = proxy();
    let other_file = other
        .open(other_root, name, RW)
        .expect("second description");

    let slot = grower.slot();
    on(Point::GrowTurn, slot, move || {
        hold_at(Point::GrowTurn, slot)
    });
    grower.post(syscall::TRUNCATE, [raw(file), 1024, 0, 0, 0]);
    turns(|| HELD.load(Ordering::Relaxed));
    other
        .truncate(other_file, 0)
        .expect("replace the old chain");
    other
        .write_file(other_file, DATA, b"new")
        .expect("new data");
    let_go();

    turns(|| grower.is_done());
    other
        .seek(other_file, 0, SEEK_SET)
        .expect("read from start");
    let mut expected = alloc::vec![0; 1024];
    expected
        .get_mut(..3)
        .expect("a prefix")
        .copy_from_slice(b"new");
    let report = filesystem::disk_check().expect("mounted").expect("check");
    c.check("a truncate syscall restarts from a competing size change")
        .equals(
            (
                grower.finish(),
                other.read_file(other_file, DATA, 1024),
                report.lost_clusters,
            ),
            (Ok(0), Ok(expected), 0),
        );
    grower.close(file).expect("close grower");
    other.close(other_file).expect("close second description");
    other.unlink(other_root, name).expect("remove fixture");
}

static SHELL_WAIT: AtomicBool = AtomicBool::new(false);

pub(crate) fn before_halt() {
    if scheduler::is_kernel_thread() && SHELL_WAIT.swap(false, Ordering::Relaxed) {
        let_go();
    }
}

static WATCH_DISK_RELEASE: AtomicBool = AtomicBool::new(false);
static DEFERRED_DISK_RELEASE: AtomicBool = AtomicBool::new(false);

/// Records that the reaper joined the FIFO for a disk-dependent step.
pub(crate) fn deferred_disk_release() {
    if WATCH_DISK_RELEASE.load(Ordering::Relaxed) {
        DEFERRED_DISK_RELEASE.store(true, Ordering::Relaxed);
    }
}

fn nested_file_waits_for_disk(c: &mut Checks) {
    use super::msg::{COPY, moving, pair, send};

    let boot = objects::boot_handles().expect("boot handles");
    let (mut ending, grants) = super::msg::current(&[(boot.root, Rights::READ | COPY)]);
    let root = *grants.first().expect("a transferable base");
    let file = ending
        .open(
            root,
            "disk/hello.txt",
            u64::from((Rights::READ | COPY).bits()),
        )
        .expect("queued disk file");
    let (outer_tx, _) = pair(&mut ending, 16, 1);
    let (inner_tx, inner_rx) = pair(&mut ending, 16, 1);
    send(&mut ending, inner_tx, b"f", &[moving(file, Rights::READ)]).expect("queue the file");
    send(
        &mut ending,
        outer_tx,
        b"q",
        &[moving(inner_rx, Rights::READ)],
    )
    .expect("queue the reader");

    let (mut owner, owner_root) = proxy();
    let _placed = parallel().then(|| {
        [
            Placement::new(owner.slot(), cpu(1)),
            Placement::new(ending.slot(), cpu(2)),
        ]
    });
    DEFERRED_DISK_RELEASE.store(false, Ordering::Relaxed);
    WATCH_DISK_RELEASE.store(true, Ordering::Relaxed);
    hold_at(Point::DiskAcquired, owner.slot());
    owner.post(syscall::SYNC, sync_args(owner_root));
    turns(|| HELD.load(Ordering::Relaxed));
    ending.post(syscall::EXIT, [0; 5]);
    assert!(settles(|| DEFERRED_DISK_RELEASE.load(Ordering::Relaxed)));
    WATCH_DISK_RELEASE.store(false, Ordering::Relaxed);
    if parallel() {
        on(Point::DiskQueued, scheduler::current_slot(), || {
            SHELL_WAIT.store(true, Ordering::Relaxed)
        });
        with_timer_stopped(|| {
            drop(Turn::take(Target::Disk).expect("shell turn behind the reaper"))
        });
        assert!(!SHELL_WAIT.load(Ordering::Relaxed));
        assert_eq!(owner.finish(), Ok(0));
        c.pass("the halted shell runs the granted reaper close before taking its turn");
        return;
    }

    let (mut fast, _) = super::msg::current(&[]);
    let fast_id = process_id(&fast);
    fast.post(syscall::EXIT, [0; 5]);
    assert_eq!(fast.end(), process::UserReturn::Exited(0));
    drop(fast);
    assert!(!process::is_live(fast_id));
    assert_eq!(process::try_wait(ending.process()), Ok(None));
    let_go();
    assert_eq!(owner.finish(), Ok(0));
    assert!(settles(
        || process::try_wait(ending.process()).is_ok_and(|state| state.is_some())
    ));
    c.pass("an empty process is gone while a nested queue waits for the disk");
}

fn reboot_with_writes(mut c: Checks) -> ! {
    let (mut p, root) = proxy();
    let file = p
        .open(root, "disk/reboot.txt", CREATE | TRUNCATE | RW)
        .expect("open for reboot");
    let late_file = p
        .open(root, "disk/hello.txt", RW)
        .expect("open another file");
    let [(mut first, _first_place), (mut late, _late_place)] = writers(&mut p);
    let kernel = scheduler::current_slot();
    let late_slot = late.slot;
    p.write(DATA, b"before");
    p.write(PATH_B, b"after");
    hold_at(Point::DiskAcquired, first.slot);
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
                (owns_disk(ThreadPlace::KERNEL), scheduler::state(late_slot)),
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
