//! IPC between real CPUs while the boot clock and participating local timers are off.

#![expect(clippy::expect_used, reason = "a QEMU test case fails by panicking")]

use core::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

use abi::channel::{CallRequest, FOREVER};
use abi::conditions::Conditions;
use abi::{AxiomError, Handle, Rights, syscall};
use cpu_state::CpuIndex;

use super::{Point, is_parked};
use crate::arch::testing;
use crate::process::UserReturn;
use crate::scheduler::{self, ThreadState, clock};
use crate::tests::checks::Checks;
use crate::tests::hooks::{registrations, resources, warm_up};
use crate::tests::msg::{ALL, INFO, connect, moving, pair, wait_args};
use crate::tests::proxy::{DATA, PATH_A, PATH_B, Proxy, raw};
use crate::tests::smp_fixture::{Placement, cpu, mask_timer, spin_until};
use crate::{arch, console, ipc, objects, process};

const ARMED: usize = 1;
const SAVED: usize = 2;
const CONTINUE: usize = 3;

static SLOT: AtomicUsize = AtomicUsize::new(usize::MAX);
static GATE: AtomicUsize = AtomicUsize::new(0);
static PEER_SENT: AtomicBool = AtomicBool::new(false);
static PEER_WOKEN: AtomicBool = AtomicBool::new(false);
static PEER_HALTING: AtomicBool = AtomicBool::new(false);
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

pub(super) fn before_halt() {
    let index = arch::cpu_index();
    if index == CpuIndex::BOOT {
        if END_SLOT.load(Ordering::Acquire) != usize::MAX {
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

fn receive(proxy: &mut Proxy, end: Handle) {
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

fn send(proxy: &mut Proxy, end: Handle, message: &[u8]) -> Result<u64, AxiomError> {
    proxy.write(DATA, message);
    proxy.post(
        syscall::CHANNEL_SEND,
        [raw(end), DATA, message.len() as u64, 0, 0],
    );
    complete(proxy)
}

fn complete(proxy: &mut Proxy) -> Result<u64, AxiomError> {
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
    for sequence in 0..64_u64 {
        let message = (sequence << 16).to_le_bytes();
        caller.write(DATA, &message);
        caller.post(
            syscall::CHANNEL_CALL,
            [raw(caller_end), PATH_A, FOREVER, 0, 0],
        );
        park(caller, 1);
        receive(server, server_end);
        let mut wire = [0; 8];
        server.read(DATA, &mut wire);
        let [_, _, body @ ..] = wire;
        let [_, _, expected @ ..] = message;
        assert_eq!(body, expected);
        assert_eq!(send(server, server_end, &wire), Ok(0));
        assert_eq!(complete(caller), Ok(0));
        let mut reply = [0; 8];
        caller.read(RESPONSE, &mut reply);
        assert_eq!(reply, message);
    }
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

pub(super) fn run() {
    warm_up();
    let baseline = (resources(), registrations(), ipc::payload_bytes());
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
    wake_three(&mut checks);
    pass_on_one_wake(&mut checks);
    native_pair_races(&mut checks);
    checks
        .check("closing peers releases messages, registrations, and stacks")
        .equals(
            (resources(), registrations(), ipc::payload_bytes()),
            baseline,
        );
    checks.finish();
}
