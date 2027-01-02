//! IPC between real CPUs while the boot clock and participating local timers are off.

#![expect(clippy::expect_used, reason = "a QEMU test case fails by panicking")]

use core::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

use abi::channel::{CallRequest, FOREVER};
use abi::conditions::Conditions;
use abi::fault::{END_THREAD, FaultAnswer, FaultReport};
use abi::memory::Permissions;
use abi::process::{Name, ProcessRequest};
use abi::user::PAGE_SIZE;
use abi::wait_set::SetEntry;
use abi::{AxiomError, Handle, ObjectKind, Rights, syscall, version};
use alloc::vec::Vec;
use cpu_state::CpuIndex;
use mapping_table::Span;

use super::{Point, is_parked};
use crate::arch::testing;
use crate::arch::user::Registers;
use crate::memory::Pages;
use crate::process::UserReturn;
use crate::scheduler::{self, Block, ThreadState, clock};
use crate::tests::checks::Checks;
use crate::tests::delegated::{behind, create, thread_create};
use crate::tests::hooks::{registrations, resources, warm_up};
use crate::tests::msg::{ALL, INFO, connect, moving, pair, wait_args};
use crate::tests::proxy::{DATA, PATH_A, PATH_B, Proxy, raw};
use crate::tests::smp_fixture::{Placement, cpu, mask_timer, spin_until};
use crate::{arch, console, ipc, objects, process};

const ARMED: usize = 1;
const SAVED: usize = 2;
const CONTINUE: usize = 3;
const BEFORE_PARK: usize = 4;
const IN_PARK: usize = 5;

static SLOT: AtomicUsize = AtomicUsize::new(usize::MAX);
static GATE: AtomicUsize = AtomicUsize::new(0);
static PEER_SENT: AtomicBool = AtomicBool::new(false);
static PEER_WOKEN: AtomicBool = AtomicBool::new(false);
static PEER_HALTING: AtomicBool = AtomicBool::new(false);
static HANDOFF_SLOT: AtomicUsize = AtomicUsize::new(usize::MAX);
static END_SLOT: AtomicUsize = AtomicUsize::new(usize::MAX);
static BOOT_HALTING: AtomicBool = AtomicBool::new(false);
static HOLD_IDLE: AtomicBool = AtomicBool::new(false);
static HALTING: AtomicU64 = AtomicU64::new(0);
static SENT: AtomicU64 = AtomicU64::new(0);
static RACING_SENDER: AtomicUsize = AtomicUsize::new(usize::MAX);
static RACING_PEER: AtomicUsize = AtomicUsize::new(usize::MAX);
static AT_COMMIT: AtomicBool = AtomicBool::new(false);

pub(crate) fn peer_before_objects() {
    let peer = RACING_PEER.load(Ordering::Acquire);
    if peer != usize::MAX && scheduler::current_slot() == peer {
        RACING_PEER.store(usize::MAX, Ordering::Release);
    }
}

pub(crate) fn pair_commit() {
    let sender = RACING_SENDER.load(Ordering::Acquire);
    if sender != usize::MAX && scheduler::current_slot() == sender {
        AT_COMMIT.store(true, Ordering::Release);
        spin_until(|| RACING_PEER.load(Ordering::Acquire) == usize::MAX);
        RACING_SENDER.store(usize::MAX, Ordering::Release);
    }
}

pub(crate) fn before_queue_handoff() {
    if HANDOFF_SLOT.load(Ordering::Acquire) == scheduler::current_slot() {
        spin_until(|| BOOT_HALTING.load(Ordering::Acquire));
        process::exit_thread(0);
    }
}

pub(crate) fn after_queue_handoff() {
    if HANDOFF_SLOT.load(Ordering::Acquire) == scheduler::current_slot() {
        // Only queue publication can wake the boot CPU before this thread stops.
        spin_until(|| HANDOFF_SLOT.load(Ordering::Acquire) == usize::MAX);
    }
}

fn release_wakes_reaper(checks: &mut Checks, driver: &mut Proxy) {
    let (outer, read) = pair(driver, 16, 1);
    let (_, carried) = pair(driver, 16, 0);
    let id = end_id(driver, carried);
    super::super::msg::send(driver, outer, b"", &[moving(carried, ALL)])
        .expect("carry an endpoint");

    testing::with_timer_stopped(|| {
        BOOT_HALTING.store(false, Ordering::Relaxed);
        HANDOFF_SLOT.store(driver.slot(), Ordering::Release);
        driver.post(syscall::CLOSE, [raw(read), 0, 0, 0, 0]);
        while process::is_live(id) {
            scheduler::kernel_wait(|| false);
        }
        HANDOFF_SLOT.store(usize::MAX, Ordering::Release);
        assert_eq!(driver.end(), UserReturn::Exited(0));
    });
    checks.pass("a remote queue handoff wakes the halted reaper before the driver stops");
}

pub(super) fn before_halt() {
    let index = arch::cpu_index();
    if index == CpuIndex::BOOT {
        if END_SLOT.load(Ordering::Acquire) != usize::MAX
            || HANDOFF_SLOT.load(Ordering::Acquire) != usize::MAX
        {
            BOOT_HALTING.store(true, Ordering::Release);
        }
    } else {
        if index.get() == 3
            && GATE.load(Ordering::Acquire) == SAVED
            && PEER_WOKEN.load(Ordering::Acquire)
        {
            PEER_HALTING.store(true, Ordering::Release);
        }
        if HOLD_IDLE.load(Ordering::Acquire) {
            HALTING.fetch_or(1 << index.get(), Ordering::Release);
        }
    }
}

pub(super) fn after_halt() {
    let index = arch::cpu_index();
    if index != CpuIndex::BOOT {
        if index.get() == 3
            && GATE.load(Ordering::Acquire) == SAVED
            && PEER_SENT.load(Ordering::Acquire)
        {
            PEER_WOKEN.store(true, Ordering::Release);
        }
        spin_until(|| !HOLD_IDLE.load(Ordering::Acquire));
    }
}

pub(super) fn nudged(cpu: CpuIndex) {
    if cpu.get() == 3 && GATE.load(Ordering::Acquire) == SAVED {
        PEER_SENT.store(true, Ordering::Release);
    }
    if HOLD_IDLE.load(Ordering::Acquire) {
        SENT.fetch_or(1 << cpu.get(), Ordering::Release);
    }
}

pub(super) fn at(point: Point) {
    if point == Point::Park
        && GATE.load(Ordering::Acquire) == BEFORE_PARK
        && SLOT.load(Ordering::Relaxed) == scheduler::current_slot()
    {
        GATE.store(IN_PARK, Ordering::Release);
        spin_until(|| GATE.load(Ordering::Acquire) == CONTINUE);
        GATE.store(0, Ordering::Release);
    }
    if point != Point::Saved {
        return;
    }
    let slot = scheduler::current_slot();
    if slot == END_SLOT.load(Ordering::Acquire)
        && matches!(scheduler::state(slot), ThreadState::Stopped(_))
    {
        spin_until(|| BOOT_HALTING.load(Ordering::Acquire));
        END_SLOT.store(usize::MAX, Ordering::Release);
    }
    if GATE.load(Ordering::Acquire) == ARMED
        && slot == SLOT.load(Ordering::Relaxed)
        && is_parked(slot)
    {
        GATE.store(SAVED, Ordering::Release);
        spin_until(|| GATE.load(Ordering::Acquire) == CONTINUE);
        GATE.store(0, Ordering::Release);
    }
}

pub(super) fn receive(proxy: &mut Proxy, end: Handle) {
    proxy.post_six(
        syscall::CHANNEL_RECEIVE,
        [raw(end), DATA, 32, PATH_B, 0, INFO],
    );
    assert_eq!(complete(proxy), Ok(0));
}

fn wait_readable(proxy: &mut Proxy, end: Handle) {
    proxy.post(
        syscall::OBJECT_WAIT,
        wait_args(end, Conditions::READABLE, FOREVER),
    );
}

pub(super) fn send(proxy: &mut Proxy, end: Handle, message: &[u8]) -> Result<u64, AxiomError> {
    proxy.write(DATA, message);
    proxy.post(
        syscall::CHANNEL_SEND,
        [raw(end), DATA, message.len() as u64, 0, 0],
    );
    complete(proxy)
}

pub(super) fn complete(proxy: &mut Proxy) -> Result<u64, AxiomError> {
    spin_until(|| proxy.is_done());
    proxy.finish()
}

fn park(proxy: &Proxy, index: usize) {
    spin_until(|| {
        is_parked(proxy.slot())
            && scheduler::claimed_on(proxy.slot()).is_none()
            && scheduler::idle_mask().contains(cpu(index))
    });
}

fn messages(left: (&mut Proxy, Handle), right: (&mut Proxy, Handle)) {
    let (sender, send_end) = left;
    let (receiver, receive_end) = right;
    for sequence in 0..64_u64 {
        let bytes = sequence.to_le_bytes();
        wait_readable(receiver, receive_end);
        park(receiver, 2);
        assert_eq!(scheduler::claimed_on(sender.slot()), Some(cpu(1)));
        assert_eq!(send(sender, send_end, &bytes), Ok(0));
        assert_eq!(complete(receiver), Ok(Conditions::READABLE.bits().into()));
        receive(receiver, receive_end);
        let mut got = [0; 8];
        receiver.read(DATA, &mut got);
        assert_eq!(got, bytes);
    }
}

fn calls(left: (&mut Proxy, Handle), right: (&mut Proxy, Handle)) {
    const RESPONSE: u64 = DATA + 256;
    let (caller, caller_end) = left;
    let (server, server_end) = right;
    let request = CallRequest {
        request_bytes: DATA,
        reply_bytes: RESPONSE,
        info: INFO,
        request_length: 8,
        reply_capacity: 8,
        ..CallRequest::default()
    };
    caller.write(PATH_A, &request.encode());
    let (replies, deliveries, parks) = crate::syscall::local_call_commits();
    for sequence in 0..64_u64 {
        let message = (sequence << 16).to_le_bytes();
        caller.write(DATA, &message);
        let starts = crate::syscall::local_call_starts();
        if sequence < 3 {
            SLOT.store(caller.slot(), Ordering::Relaxed);
            let gate = if sequence == 1 { ARMED } else { BEFORE_PARK };
            GATE.store(gate, Ordering::Release);
        }
        caller.post(
            syscall::CHANNEL_CALL,
            [raw(caller_end), PATH_A, FOREVER, 0, 0],
        );
        match sequence {
            0 | 2 => spin_until(|| GATE.load(Ordering::Acquire) == IN_PARK),
            1 => spin_until(|| GATE.load(Ordering::Acquire) == SAVED),
            _ => park(caller, 1),
        }
        receive(server, server_end);
        let mut wire = [0; 8];
        server.read(DATA, &mut wire);
        let [_, _, body @ ..] = wire;
        let [_, _, expected @ ..] = message;
        assert_eq!(body, expected);
        assert_eq!(send(server, server_end, &wire), Ok(0));
        if sequence < 3 {
            assert!(!caller.is_done());
            GATE.store(CONTINUE, Ordering::Release);
            spin_until(|| GATE.load(Ordering::Acquire) == 0);
        }
        if sequence == 2 {
            assert_eq!(crate::syscall::local_call_starts(), starts + 1);
            spin_until(|| caller.is_done() || is_parked(caller.slot()));
            assert!(
                caller.is_done(),
                "a warm reply before the park must be kept"
            );
        }
        assert_eq!(complete(caller), Ok(0));
        let mut reply = [0; 8];
        caller.read(RESPONSE, &mut reply);
        assert_eq!(reply, message);
    }
    let (sent, received, waited) = crate::syscall::local_call_commits();
    assert_eq!((sent - replies, received - deliveries), (64, 64));
    assert!(waited - parks >= 64);
}

fn saved_window(
    left: (&mut Proxy, Handle),
    right: (&mut Proxy, Handle, &Placement),
) -> (Proxy, Placement) {
    let (sender, send_end) = left;
    let (receiver, receive_end, placement) = right;
    let ((successor, _), successor_place) = Proxy::on_cpu(cpu(2), &[]);
    spin_until(|| scheduler::idle_mask().contains(cpu(3)));

    SLOT.store(receiver.slot(), Ordering::Relaxed);
    GATE.store(ARMED, Ordering::Release);
    wait_readable(receiver, receive_end);
    spin_until(|| GATE.load(Ordering::Acquire) == SAVED);
    assert_eq!(scheduler::claimed_on(receiver.slot()), Some(cpu(2)));
    assert_eq!(scheduler::claimed_on(successor.slot()), Some(cpu(2)));
    placement.set(cpu(3));
    assert_eq!(send(sender, send_end, b"saved"), Ok(0));
    assert_eq!(scheduler::claimed_on(receiver.slot()), Some(cpu(2)));
    assert!(!receiver.is_done());
    // CPU 3 looked at the first wake while CPU 2 still claimed the
    // receiver. The last step must tell CPU 3 to look again.
    spin_until(|| PEER_HALTING.load(Ordering::Acquire));
    GATE.store(CONTINUE, Ordering::Release);
    assert_eq!(complete(receiver), Ok(Conditions::READABLE.bits().into()));
    receive(receiver, receive_end);
    let mut bytes = [0; 5];
    receiver.read(DATA, &mut bytes);
    assert_eq!(&bytes, b"saved");
    assert_eq!(scheduler::claimed_on(receiver.slot()), Some(cpu(3)));
    (successor, successor_place)
}

fn wake_three(checks: &mut Checks) {
    let ((mut sender, _), place) = Proxy::on_cpu(CpuIndex::BOOT, &[]);
    let (out, input) = pair(&mut sender, 8, 0);
    let [(mut a, place_a), (mut b, place_b), (mut c, place_c)] =
        [cpu(1), cpu(2), cpu(3)].map(|index| sender.sibling_on_cpu(index));
    for (index, peer) in (1..).zip([&a, &b, &c]) {
        spin_until(|| scheduler::claimed_on(peer.slot) == Some(cpu(index)));
    }
    testing::with_timer_stopped(|| {
        let start = clock::ticks();
        HOLD_IDLE.store(true, Ordering::Release);
        for peer in [&mut a, &mut b, &mut c] {
            peer.post(
                syscall::OBJECT_WAIT,
                wait_args(input, Conditions::READABLE, FOREVER),
            );
        }
        let all = 0b1110;
        spin_until(|| HALTING.load(Ordering::Acquire) == all);
        sender.write(DATA, b"wake");
        assert_eq!(
            sender.call(syscall::CHANNEL_SEND, [raw(out), DATA, 4, 0, 0]),
            Ok(0)
        );
        assert_eq!(SENT.load(Ordering::Acquire), all);
        assert!((1..=3).all(|index| scheduler::idle_mask().contains(cpu(index))));
        HOLD_IDLE.store(false, Ordering::Release);
        for peer in [&mut a, &mut b, &mut c] {
            spin_until(|| peer.is_done());
            assert_eq!(peer.finish(), Ok(Conditions::READABLE.bits().into()));
        }
        assert_eq!(clock::ticks(), start);
    });
    drop((sender, place_a, place_b, place_c, place));
    checks.pass("one message nudges three idle CPUs before any leaves its idle steps");
}

fn pass_on_one_wake(checks: &mut Checks) {
    let console = objects::boot_handles().expect("boot handles").console;
    let ((mut reader, grants), place) = Proxy::on_cpu(CpuIndex::BOOT, &[(console, Rights::READ)]);
    let [input] = grants.as_slice() else {
        panic!("one console handle");
    };
    let [(mut first, first_place), (mut second, second_place)] =
        [cpu(1), cpu(2)].map(|cpu| reader.sibling_on_cpu(cpu));
    spin_until(|| {
        scheduler::claimed_on(first.slot) == Some(cpu(1))
            && scheduler::claimed_on(second.slot) == Some(cpu(2))
            && scheduler::idle_mask().contains(cpu(3))
    });

    testing::with_timer_stopped(|| {
        let start = clock::ticks();
        HALTING.store(0, Ordering::Relaxed);
        SENT.store(0, Ordering::Relaxed);
        HOLD_IDLE.store(true, Ordering::Release);
        first.post(syscall::READ, [raw(*input), DATA, 1, 0, 0]);
        second.post(syscall::READ, [raw(*input), DATA + 1, 1, 0, 0]);
        spin_until(|| {
            HALTING.load(Ordering::Acquire) & 0b110 == 0b110
                && (1..=3).all(|index| scheduler::idle_mask().contains(cpu(index)))
        });

        // Both readers are past their final look. Deliver one interrupt after
        // publishing both bytes, and keep the first CPU in its idle steps.
        console::inject_input(b"ab");
        testing::serial_interrupt();
        spin_until(|| SENT.load(Ordering::Acquire) != 0);
        assert_eq!(SENT.load(Ordering::Acquire), 1 << 1);
        HOLD_IDLE.store(false, Ordering::Release);

        spin_until(|| first.is_done() && second.is_done());
        assert_eq!(first.finish(), Ok(1));
        assert_eq!(second.finish(), Ok(1));
        let mut bytes = [0; 2];
        reader.read(DATA, &mut bytes);
        bytes.sort_unstable();
        assert_eq!(&bytes, b"ab");
        assert_eq!(clock::ticks(), start);
    });
    drop((reader, first_place, second_place, place));
    checks.pass("one interrupt wakes both idle secondary readers without a tick");
}

fn race_commit(actors: (&mut Proxy, &mut Proxy), send: [u64; 5], competing: (u64, [u64; 5])) {
    let (sender, peer) = actors;
    AT_COMMIT.store(false, Ordering::Release);
    RACING_PEER.store(peer.slot(), Ordering::Release);
    RACING_SENDER.store(sender.slot(), Ordering::Release);
    sender.post(syscall::CHANNEL_SEND, send);
    spin_until(|| AT_COMMIT.load(Ordering::Acquire));
    peer.post(competing.0, competing.1);
    assert_eq!(complete(sender), Ok(0));
}

fn native_pair_races(checks: &mut Checks) {
    let ((mut sender, _), sender_place) = Proxy::on_cpu(cpu(1), &[]);
    let ((mut peer, _), peer_place) = Proxy::on_cpu(cpu(2), &[]);
    let (out, input) = connect(&mut sender, &mut peer);
    sender.write(DATA, b"race");
    race_commit(
        (&mut sender, &mut peer),
        [raw(out), DATA, 4, 0, 0],
        (syscall::CLOSE, [raw(input), 0, 0, 0, 0]),
    );
    assert_eq!(complete(&mut peer), Ok(0));
    checks
        .check("the close racing a send drops its committed message")
        .equals(
            send(&mut sender, out, b"later"),
            Err(AxiomError::PeerClosed),
        );

    let (out, _) = connect(&mut sender, &mut peer);
    let (retained, moved) = pair(&mut sender, 8, 0);
    sender.write(PATH_A, &moving(moved, ALL).encode());
    race_commit(
        (&mut sender, &mut peer),
        [raw(out), DATA, 0, PATH_A, 1],
        (syscall::EXIT, [42, 0, 0, 0, 0]),
    );
    assert_eq!(peer.end(), UserReturn::Exited(42));
    checks
        .check("withdrawal drops a channel that a racing transfer queued")
        .equals(
            send(&mut sender, retained, b"later"),
            Err(AxiomError::PeerClosed),
        );
    drop((sender, peer, sender_place, peer_place));
}

fn hold_before_park(proxy: &mut Proxy, call: (u64, [u64; 5])) {
    SLOT.store(proxy.slot(), Ordering::Relaxed);
    GATE.store(BEFORE_PARK, Ordering::Release);
    proxy.post(call.0, call.1);
    spin_until(|| GATE.load(Ordering::Acquire) == IN_PARK);
}

fn end_id(proxy: &Proxy, handle: Handle) -> object_arena::ObjectId {
    let id = process::object_id(proxy.process()).expect("proxy id");
    objects::with_objects(|arena, _| {
        process::with_handles(arena, id, |_, handles| {
            handles.resolve(handle).map(|end| end.2)
        })
        .expect("live proxy endpoint")
    })
}

fn channel_wait_races(checks: &mut Checks) {
    let ((mut sender, _), sender_place) = Proxy::on_cpu(cpu(1), &[]);
    let ((mut peer, _), peer_place) = Proxy::on_cpu(cpu(2), &[]);
    let (_, first) = connect(&mut sender, &mut peer);
    let (out, later) = connect(&mut sender, &mut peer);
    let mut records = [0; 12];
    for (word, handle) in records
        .as_chunks_mut::<4>()
        .0
        .iter_mut()
        .zip([first, later, first])
    {
        *word = handle.to_raw().to_le_bytes();
    }
    peer.write(PATH_A, &records);
    let wait_any = [PATH_A, 3, FOREVER, 0, 0];
    let base = registrations();
    hold_before_park(&mut peer, (syscall::WAIT_ANY, wait_any));
    assert_eq!(registrations(), base + 2);
    assert_eq!(send(&mut sender, out, b"pending"), Ok(0));
    GATE.store(CONTINUE, Ordering::Release);
    assert_eq!(complete(&mut peer), Ok(1));
    assert_eq!(peer.call(syscall::WAIT_ANY, wait_any), Ok(1));
    checks
        .check("wait_any links each end once and unlinks before finishing")
        .equals(registrations(), base);
    receive(&mut peer, later);

    let (old, mate) = pair(&mut peer, 8, 0);
    let retired = end_id(&peer, old);
    let survivor = end_id(&peer, mate);
    hold_before_park(
        &mut peer,
        (
            syscall::OBJECT_WAIT,
            wait_args(old, Conditions::READABLE, FOREVER),
        ),
    );
    let process = process::object_id(peer.process()).expect("peer process");
    let released = objects::with_objects(|arena, _| {
        objects::close_process_handle(arena, process, old).expect("retire the waiting endpoint")
    });
    let (replacement, _) = pair(&mut sender, 8, 0);
    let reused = end_id(&sender, replacement);
    assert_eq!(retired.index(), reused.index());
    assert_ne!(retired, reused);
    released.finish();
    objects::with_objects(|arena, _| {
        let end = ipc::endpoint(arena, survivor).expect("surviving endpoint");
        let pair = end.lock_native().expect("native pair");
        assert_eq!(
            pair.peer().waiting(),
            0,
            "retired endpoint still has a waiter after slot reuse"
        );
    });
    GATE.store(CONTINUE, Ordering::Release);
    checks
        .check("close before park withdraws the old generation after slot reuse")
        .equals(complete(&mut peer), Err(AxiomError::InvalidHandle));

    let (mut stopper, stopper_place) = peer.sibling_on_cpu(cpu(3));
    peer.post(syscall::WAIT_ANY, wait_any);
    park(&peer, 2);
    assert_eq!(registrations(), base + 2);
    stopper.post(syscall::EXIT, [42, 0, 0, 0, 0]);
    assert_eq!(peer.end(), UserReturn::Exited(42));
    checks
        .check("a stopped waiter leaves both native pairs")
        .equals(registrations(), base);
    drop((
        stopper,
        peer,
        sender,
        stopper_place,
        sender_place,
        peer_place,
    ));
}

fn is_watched(proxy: &Proxy, handle: Handle) -> bool {
    let process = process::object_id(proxy.process()).expect("process id");
    objects::with_objects(|arena, _| {
        let (_, _, id) =
            process::with_handles(arena, process, |_, handles| handles.resolve(handle))
                .expect("a channel handle");
        let end = ipc::endpoint(arena, id).expect("a live endpoint");
        let pair = end.lock_native().expect("a native pair");
        pair.here().watched
    })
}

fn watcher_races(checks: &mut Checks) {
    let ((mut sender, _), sender_place) = Proxy::on_cpu(cpu(1), &[]);
    let ((mut peer, _), peer_place) = Proxy::on_cpu(cpu(2), &[]);
    let (out, input) = connect(&mut sender, &mut peer);
    let set = peer
        .call(syscall::WAIT_SET_CREATE, [1, 0, 0, 0, 0])
        .expect("create set");
    let watch = SetEntry {
        handle: raw(input),
        conditions: Conditions::READABLE.bits(),
        ..SetEntry::default()
    };
    peer.write(PATH_A, &watch.encode());
    race_commit(
        (&mut sender, &mut peer),
        [raw(out), DATA, 0, 0, 0],
        (syscall::WAIT_SET_ADD, [set, PATH_A, 0, 0, 0]),
    );
    complete(&mut peer).expect("add the competing entry");
    checks
        .check("a send before add is visible in the first snapshot")
        .equals(
            peer.call(syscall::WAIT_SET_WAIT, [set, PATH_B, 1, 0, 0]),
            Ok(1),
        );
    assert!(is_watched(&peer, input), "an entry without its flag");

    let (unwatched, _) = pair(&mut peer, 8, 0);
    peer.write(
        PATH_A,
        &SetEntry {
            handle: raw(unwatched),
            conditions: 0,
            ..watch
        }
        .encode(),
    );
    checks
        .check("a refused paused add leaves the source unwatched")
        .equals(
            peer.call(syscall::WAIT_SET_ADD, [set, PATH_A, 0, 0, 0]),
            Err(AxiomError::OutOfMemory),
        );
    assert!(
        !is_watched(&peer, unwatched),
        "a flag without an entry after a refused add"
    );

    race_commit(
        (&mut sender, &mut peer),
        [raw(out), DATA, 0, 0, 0],
        (syscall::CLOSE, [set, 0, 0, 0, 0]),
    );
    checks
        .check("closing the set removes its watcher while a send competes")
        .equals(complete(&mut peer), Ok(0));
    spin_until(|| !is_watched(&peer, input));
    drop((peer, sender, sender_place, peer_place));
}

fn grant_read(proxy: &Proxy, target_id: object_arena::ObjectId) -> Handle {
    let owner = process::object_id(proxy.process()).expect("waiter process id");
    objects::with_objects(|arena, _| {
        arena.retain(target_id).expect("retain target");
        process::with_handles(arena, owner, |arena, handles| {
            handles.ensure(arena, 1)?;
            handles.insert(
                handle_table::Access::new(ObjectKind::Process, Rights::READ),
                target_id,
            )
        })
        .expect("insert target handle")
    })
}

fn forty_waiters_on_four_cpus(checks: &mut Checks) {
    let ((mut target, _), target_place) = Proxy::on_cpu(cpu(1), &[]);
    let target_id = process::object_id(target.process()).expect("target id");
    let mut waiters: Vec<(Proxy, Vec<_>, [u64; 5])> = [13_usize, 13, 11]
        .into_iter()
        .map(|siblings| {
            let (mut proxy, _) = Proxy::for_version(version::CURRENT, &[]);
            let handle = grant_read(&proxy, target_id);
            let args = wait_args(handle, Conditions::SETTLED, FOREVER);
            let subs: Vec<_> = (0..siblings).map(|_| proxy.sibling()).collect();
            (proxy, subs, args)
        })
        .collect();
    let mut placements = Vec::with_capacity(40);
    let mut slot_index = 0_usize;
    for (proxy, subs, _) in &waiters {
        for slot in core::iter::once(proxy.slot()).chain(subs.iter().map(|s| s.slot)) {
            placements.push(Placement::new(slot, cpu(slot_index % 4)));
            slot_index += 1;
        }
    }
    for (proxy, subs, args) in &mut waiters {
        proxy.post(syscall::OBJECT_WAIT, *args);
        for sub in subs {
            sub.post(syscall::OBJECT_WAIT, *args);
        }
    }
    while registrations() < 40 {
        scheduler::run_ready();
    }
    target.post(syscall::EXIT, [0, 0, 0, 0, 0]);
    assert_eq!(target.end(), UserReturn::Exited(0));
    while !waiters
        .iter()
        .all(|(p, subs, _)| p.is_done() && subs.iter().all(|s| s.is_done()))
    {
        scheduler::run_ready();
    }
    let expected = Ok(Conditions::SETTLED.bits().into());
    for (proxy, subs, _) in &mut waiters {
        assert_eq!(proxy.finish(), expected);
        for sub in subs {
            assert_eq!(sub.finish(), expected);
        }
    }
    drop((waiters, target, placements, target_place));
    while scheduler::allocated_slots() != 0 || process::usermode::reclaim_ready() {
        scheduler::run_ready();
    }
    assert_eq!(registrations(), 0);
    checks.pass("40 waiters on one WaitList from four CPUs all wake cleanly");
}

fn two_hundred_seventy_threads(checks: &mut Checks) {
    let (mut target, _) = Proxy::for_version(version::CURRENT, &[]);
    let target_id = process::object_id(target.process()).expect("target id");
    // 17 processes x 16 threads = 272 threads across >= 18 slabs (> 16 slabs).
    let mut groups: Vec<(Proxy, Vec<_>, Handle)> = Vec::with_capacity(17);
    for _ in 0..17 {
        let (mut proxy, _) = Proxy::for_version(version::CURRENT, &[]);
        let handle = grant_read(&proxy, target_id);
        let args = wait_args(handle, Conditions::SETTLED, FOREVER);
        let mut subs = Vec::with_capacity(15);
        for _ in 0..15 {
            let mut sub = proxy.sibling();
            sub.post(syscall::OBJECT_WAIT, args);
            subs.push(sub);
        }
        proxy.post(syscall::OBJECT_WAIT, args);
        groups.push((proxy, subs, handle));
    }
    while registrations() < 272 {
        scheduler::run_ready();
    }
    assert!(scheduler::installed_slabs() > 16);
    assert!(scheduler::allocated_slots() >= 273);
    target.post(syscall::EXIT, [0, 0, 0, 0, 0]);
    assert_eq!(target.end(), UserReturn::Exited(0));
    while !groups
        .iter()
        .all(|(p, subs, _)| p.is_done() && subs.iter().all(|s| s.is_done()))
    {
        scheduler::run_ready();
    }
    let expected = Ok(Conditions::SETTLED.bits().into());
    for (proxy, subs, _) in &mut groups {
        assert_eq!(proxy.finish(), expected);
        for sub in subs {
            assert_eq!(sub.finish(), expected);
        }
    }
    checks.pass("272 real ring-3 threads span more than 16 slabs and wake cleanly");

    // 80 expired timed waiters (> PROMOTE_LIMIT = 64) all promote across switches.
    let (mut target2, _) = Proxy::for_version(version::CURRENT, &[]);
    let target2_id = process::object_id(target2.process()).expect("target2 id");
    let deadline = abi::clock::tick_start(clock::ticks().saturating_add(4));
    for (proxy, subs, _) in groups.iter_mut().take(5) {
        let handle = grant_read(proxy, target2_id);
        let args = wait_args(handle, Conditions::SETTLED, deadline);
        for sub in subs {
            sub.post(syscall::OBJECT_WAIT, args);
        }
        proxy.post(syscall::OBJECT_WAIT, args);
    }
    while !groups
        .iter()
        .take(5)
        .all(|(p, subs, _)| p.is_done() && subs.iter().all(|s| s.is_done()))
    {
        scheduler::run_ready();
    }
    for (proxy, subs, _) in groups.iter_mut().take(5) {
        assert_eq!(proxy.finish(), Err(AxiomError::TimedOut));
        for sub in subs {
            assert_eq!(sub.finish(), Err(AxiomError::TimedOut));
        }
    }
    checks.pass("80 expired timed waiters (> 64) all promote across switches");

    target2.post(syscall::EXIT, [0, 0, 0, 0, 0]);
    assert_eq!(target2.end(), UserReturn::Exited(0));
    drop((groups, target, target2));
    while scheduler::allocated_slots() != 0 || process::usermode::reclaim_ready() {
        scheduler::run_ready();
    }
    assert_eq!(registrations(), 0);
}

fn thousand_twenty_fifth_refused(checks: &mut Checks) {
    let mut held = Vec::with_capacity(scheduler::USER_THREADS);
    for _ in 0..scheduler::USER_THREADS {
        let reserved = objects::with_objects(|arena, _| arena.reserve_scheduler_slot())
            .expect("reserve within 1,024 slots");
        held.push(reserved);
    }
    assert_eq!(scheduler::installed_slabs(), 64);
    assert_eq!(scheduler::allocated_slots(), scheduler::USER_THREADS);
    assert_eq!(scheduler::vacant_slots(), 0);
    let refused = objects::with_objects(|arena, _| arena.reserve_scheduler_slot());
    assert!(matches!(refused, Err(AxiomError::OutOfMemory)));
    for (place, reserved) in held {
        objects::with_objects(|arena, _| arena.cancel_scheduler_slot(place, reserved));
    }
    assert_eq!(scheduler::allocated_slots(), 0);
    assert_eq!(scheduler::vacant_slots(), scheduler::USER_THREADS);
    checks.pass("the 1,025th thread slot is refused and all 1,024 return cleanly");
}

fn foreign_ticket(server: &mut Proxy, port: Handle, child: Handle) -> u64 {
    let thread = thread_create(server, child, 0).expect("foreign thread");
    assert_eq!(
        server.call(syscall::THREAD_START, [raw(thread), 0, 0, 0, 0]),
        Ok(0)
    );
    assert_eq!(
        server.call(
            syscall::OBJECT_WAIT,
            wait_args(port, Conditions::READABLE, FOREVER)
        ),
        Ok(Conditions::READABLE.bits().into())
    );
    let report_buf = PATH_B;
    let reg_buf = PATH_B + 256;
    assert_eq!(
        server.call(
            syscall::FAULT_RECEIVE,
            [raw(port), report_buf, reg_buf, Registers::SIZE as u64, 0]
        ),
        Ok(0)
    );
    let mut bytes = [0u8; FaultReport::SIZE];
    server.read(report_buf, &mut bytes);
    FaultReport::decode(&bytes).ticket
}

fn multi_object_wake_and_stop(checks: &mut Checks) {
    let mut server = Proxy::named_current(Name::new("foreign-service").expect("service name"));
    let server_place = Placement::new(server.slot(), CpuIndex::BOOT);
    let port = Handle::from_raw(
        u32::try_from(
            server
                .call(syscall::FAULT_PORT_CREATE, [0; 5])
                .expect("port"),
        )
        .expect("port handle"),
    );
    let child = create(
        &mut server,
        ProcessRequest {
            job: 0,
            fault_port: raw(port),
            version: version::Version::new(0, 0),
            flags: 0,
            name: Name::new("wait-child").expect("name"),
        },
    )
    .expect("foreign child");
    let remote = behind(&server, child.address_space);
    objects::address_space::map_new_object(
        remote,
        DATA,
        Permissions::READ_WRITE,
        Pages::new(2).expect("remote pages"),
    )
    .expect("map remote");
    let ticket1 = foreign_ticket(&mut server, port, child.process);
    let ticket2 = foreign_ticket(&mut server, port, child.process);
    let change = objects::with_objects(|arena, _| {
        objects::address_space::begin_protect(
            arena,
            remote,
            (Span::new(DATA, PAGE_SIZE).expect("span"), Permissions::READ),
        )
    })
    .ok()
    .expect("begin protect");

    // Two CPUs wake different lists of the same multi-object wait at once.
    let (mut waiter, place_w) = server.sibling_on_cpu(cpu(3));
    let (mut waker_a, place_a) = server.sibling_on_cpu(cpu(1));
    let (mut waker_b, place_b) = server.sibling_on_cpu(cpu(2));
    let answer = FaultAnswer {
        ticket: ticket1,
        action: END_THREAD,
        ..FaultAnswer::default()
    };
    server.write(PATH_A, &answer.encode());
    let base = registrations();
    waiter.post(
        syscall::FAULT_MEMORY_READ,
        [raw(port), ticket1, DATA, DATA, 8],
    );
    spin_until(|| {
        scheduler::state(waiter.slot) == ThreadState::Blocked(Block::Page)
            && registrations() == base + 3
    });
    waker_a.post(
        syscall::ADDRESS_SPACE_PROTECT,
        [
            raw(child.address_space),
            DATA + PAGE_SIZE,
            PAGE_SIZE,
            u64::from(Permissions::READ_WRITE.bits()),
            0,
        ],
    );
    waker_b.post(syscall::FAULT_ANSWER, [raw(port), PATH_A, 0, 0, 0]);
    spin_until(|| waker_a.is_done() && waker_b.is_done() && waiter.is_done());
    assert_eq!(waker_a.finish(), Ok(0));
    assert_eq!(waker_b.finish(), Ok(0));
    assert_eq!(waiter.finish(), Err(AxiomError::NotFound));
    while registrations() != base - 1 {
        scheduler::run_ready();
    }
    checks.pass("two CPUs waking different lists of a multi-object wait wake it cleanly");

    // A thread that stops while linked in three lists withdraws every link.
    let base2 = registrations();
    waiter.post(
        syscall::FAULT_MEMORY_READ,
        [raw(port), ticket2, DATA, DATA, 8],
    );
    spin_until(|| {
        scheduler::state(waiter.slot) == ThreadState::Blocked(Block::Page)
            && registrations() == base2 + 3
    });
    server.post(syscall::EXIT, [0, 0, 0, 0, 0]);
    while scheduler::state(waiter.slot) != ThreadState::Free {
        scheduler::run_ready();
    }
    assert!(matches!(
        change.complete(|| ()),
        Ok(()) | Err(AxiomError::NotFound)
    ));
    assert_eq!(server.end(), UserReturn::Exited(0));
    drop((
        waiter,
        waker_a,
        waker_b,
        server,
        place_w,
        place_a,
        place_b,
        server_place,
    ));
    while registrations() != 0 {
        scheduler::run_ready();
    }
    checks.pass("a thread that stops while linked in several lists withdraws every link");
}

pub(super) fn run() {
    warm_up();
    let baseline = (resources(), registrations(), ipc::payload_bytes());
    let base_heap_frames = crate::memory::stats().expect("stats").heap_size as u64 / PAGE_SIZE;
    for index in 1..=3 {
        mask_timer(cpu(index));
    }
    let ((mut sender, _), sender_place) = Proxy::on_cpu(cpu(1), &[]);
    let ((mut receiver, _), receiver_place) = Proxy::on_cpu(cpu(2), &[]);
    let (left, right) = connect(&mut sender, &mut receiver);
    let mut checks = Checks::new("smp-ipc");
    let successor = testing::with_timer_stopped(|| {
        let before = clock::ticks();
        messages((&mut sender, left), (&mut receiver, right));
        checks.pass("64 numbered messages wake a parked peer with the clock stopped");
        calls((&mut sender, left), (&mut receiver, right));
        checks.pass("64 calls return the numbered reply with the clock stopped");
        let successor = saved_window((&mut sender, left), (&mut receiver, right, &receiver_place));
        checks.pass("the last step wakes a peer whose message arrived while it was claimed");
        wait_readable(&mut receiver, right);
        park(&receiver, 3);
        process::close_in(receiver.process(), right).expect("close the waiting handle");
        assert_eq!(complete(&mut receiver), Err(AxiomError::InvalidHandle));
        assert_eq!(
            send(&mut sender, left, b"closed"),
            Err(AxiomError::PeerClosed)
        );
        BOOT_HALTING.store(false, Ordering::Relaxed);
        END_SLOT.store(receiver.slot(), Ordering::Release);
        receiver.post(syscall::EXIT, [42, 0, 0, 0, 0]);
        assert_eq!(receiver.end(), UserReturn::Exited(42));
        checks.pass("a remote exit wakes the halted kernel thread to reap it");
        let (mut next, place) = successor;
        let slots = [sender.slot(), next.slot()];
        sender.post(syscall::EXIT, [23, 0, 0, 0, 0]);
        next.post(syscall::EXIT, [24, 0, 0, 0, 0]);
        spin_until(|| slots.into_iter().all(scheduler::is_reapable));
        while slots.into_iter().all(scheduler::is_reapable) {
            objects::reaper::run_one_step();
        }
        assert_eq!(
            slots
                .into_iter()
                .filter(|slot| scheduler::is_reapable(*slot))
                .count(),
            1
        );
        assert!(objects::reaper::has_work());
        assert_eq!(sender.end(), UserReturn::Exited(23));
        assert_eq!(next.end(), UserReturn::Exited(24));
        checks.pass("reaping one remote thread preserves the other stopped thread's work");
        assert_eq!(clock::ticks(), before);
        (next, place)
    });
    drop((
        receiver,
        sender,
        successor.0,
        receiver_place,
        sender_place,
        successor.1,
    ));
    let ((mut driver, _), driver_place) = Proxy::on_cpu(cpu(2), &[]);
    release_wakes_reaper(&mut checks, &mut driver);
    drop((driver, driver_place));
    wake_three(&mut checks);
    pass_on_one_wake(&mut checks);
    native_pair_races(&mut checks);
    channel_wait_races(&mut checks);
    watcher_races(&mut checks);
    super::local::run(&mut checks);
    forty_waiters_on_four_cpus(&mut checks);
    multi_object_wake_and_stop(&mut checks);
    two_hundred_seventy_threads(&mut checks);
    thousand_twenty_fifth_refused(&mut checks);
    let (mut after_counts, after_heap) = resources();
    let heap_growth =
        crate::memory::stats().expect("stats").heap_size as u64 / PAGE_SIZE - base_heap_frames;
    after_counts.frames_in_use -= heap_growth;
    checks
        .check("closing peers releases messages, registrations, and stacks")
        .equals(
            (
                (after_counts, after_heap),
                registrations(),
                ipc::payload_bytes(),
            ),
            baseline,
        );
    checks.finish();
}
