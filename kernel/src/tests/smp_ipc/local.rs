//! Races with a native byte-only round stopped while it owns Pair.

use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use abi::channel::{CallRequest, FOREVER, QUEUE_MESSAGES};
use abi::conditions::Conditions;
use abi::memory::SPACE_RIGHTS;
use abi::user::PAGE_SIZE;
use abi::wait_set::SetEntry;
use abi::{AxiomError, Handle, ObjectKind, Rights, syscall};
use handle_table::Access;

use super::multi::{complete, receive, send};
use crate::scheduler::{self, ThreadEnd};
use crate::syscall::{
    LocalFallback, local_call_commits, local_call_starts, local_commits, local_fallbacks,
};
use crate::tests::checks::Checks;
use crate::tests::msg::{ALL, INFO, connect, moving, pair, wait_args};
use crate::tests::proxy::{DATA, PATH_A, PATH_B, Proxy, raw};
use crate::tests::smp_fixture::{cpu, spin_until};
use crate::{ipc, objects, process};

const NONE: usize = usize::MAX;
static STOP: AtomicUsize = AtomicUsize::new(NONE);
static STOPPED: AtomicBool = AtomicBool::new(false);
static COMPETE: AtomicUsize = AtomicUsize::new(NONE);

pub(crate) fn before_local_admission() {
    let stop = STOP.load(Ordering::Acquire);
    if stop != NONE && scheduler::current_slot() == stop {
        STOPPED.store(true, Ordering::Release);
        spin_until(|| STOP.load(Ordering::Acquire) == NONE);
        STOPPED.store(false, Ordering::Release);
    }
}

pub(crate) fn before_competing_lock() {
    let slot = COMPETE.load(Ordering::Acquire);
    if slot != NONE && scheduler::current_slot() == slot {
        COMPETE.store(NONE, Ordering::Release);
    }
}

fn tx(end: Handle) -> [u64; 5] {
    [raw(end), DATA, 1, 0, 0]
}

fn rx(end: Handle) -> [u64; 6] {
    [raw(end), DATA, 1, PATH_B, 0, INFO]
}

#[derive(Clone, Copy)]
enum Round {
    Send,
    Receive,
}

impl Round {
    fn post(self, proxy: &mut Proxy, end: Handle) {
        match self {
            Self::Send => proxy.post(syscall::CHANNEL_SEND, tx(end)),
            Self::Receive => proxy.post_six(syscall::CHANNEL_RECEIVE, rx(end)),
        }
    }

    fn hold(self, proxy: &mut Proxy, end: Handle) {
        STOP.store(proxy.slot(), Ordering::Release);
        self.post(proxy, end);
        spin_until(|| STOPPED.load(Ordering::Acquire));
    }
}

fn resume() {
    STOP.store(NONE, Ordering::Release);
    spin_until(|| !STOPPED.load(Ordering::Acquire));
}

fn compete(slot: usize, post: impl FnOnce()) {
    COMPETE.store(slot, Ordering::Release);
    post();
    spin_until(|| COMPETE.load(Ordering::Acquire) == NONE);
    resume();
}

fn warm(writer: (&mut Proxy, Handle), reader: (&mut Proxy, Handle)) {
    send(writer.0, writer.1, b"w").expect("warm sender");
    receive(reader.0, reader.1);
}

fn parallel_pairs(checks: &mut Checks) {
    let ((mut blocked, _), _first) = Proxy::on_cpu(cpu(1), &[]);
    let ((mut free, _), _second) = Proxy::on_cpu(cpu(2), &[]);
    let ends = pair(&mut blocked, 8, 0);
    let other = pair(&mut free, 8, 0);
    for (actor, (out, input)) in [(&mut blocked, ends), (&mut free, other)] {
        send(actor, out, b"x").expect("warm send");
        receive(actor, input);
    }
    for held in [Round::Send, Round::Receive] {
        let end = if matches!(held, Round::Send) {
            ends.0
        } else {
            send(&mut blocked, ends.0, b"x").expect("queue for held receiver");
            ends.1
        };
        held.hold(&mut blocked, end);
        let before = local_commits();
        for (round, end) in [(Round::Send, other.0), (Round::Receive, other.1)] {
            objects::with_objects(|_, _| {
                round.post(&mut free, end);
                spin_until(|| free.is_done());
            });
            assert_eq!(complete(&mut free), Ok(0));
        }
        assert_eq!(local_commits(), (before.0 + 1, before.1 + 1));
        resume();
        assert_eq!(complete(&mut blocked), Ok(0));
        if matches!(held, Round::Send) {
            receive(&mut blocked, ends.1);
        }
    }
    checks.pass("a disjoint pair sends and receives while another pair and OBJECTS are held");
}

fn native_waits(checks: &mut Checks) {
    let ((mut waiter, _), _waiter_cpu) = Proxy::on_cpu(cpu(1), &[]);
    let ((mut peer, _), _peer_cpu) = Proxy::on_cpu(cpu(2), &[]);
    let (here, there) = connect(&mut waiter, &mut peer);
    let _writer = duplicate_writer(&mut peer, there);
    warm((&mut peer, there), (&mut waiter, here));
    let slot = waiter.slot();
    let mask = Conditions::READABLE | Conditions::CLOSED;
    peer.write(DATA, b"w");
    for _ in 0..2 {
        objects::with_objects(|_, _| {
            waiter.post(syscall::OBJECT_WAIT, wait_args(here, mask, FOREVER));
            spin_until(|| super::is_parked(slot));
            peer.post(syscall::CHANNEL_SEND, tx(there));
            spin_until(|| waiter.is_done());
        });
        assert_eq!(
            complete(&mut waiter),
            Ok(Conditions::READABLE.bits().into())
        );
        assert_eq!(complete(&mut peer), Ok(0));
        receive(&mut waiter, here);
    }
    peer.close(there).expect("lose only the peer reader");
    objects::with_objects(|_, _| {
        waiter.post(syscall::OBJECT_WAIT, wait_args(here, mask, 0));
        spin_until(|| waiter.is_done());
    });
    checks
        .check("both links can be reused and a lost reader wins over the deadline")
        .equals(complete(&mut waiter), Ok(Conditions::CLOSED.bits().into()));

    let (here, there) = connect(&mut waiter, &mut peer);
    let (mut sibling, _sibling_cpu) = waiter.sibling_on_cpu(cpu(3));
    warm((&mut peer, there), (&mut waiter, here));
    waiter.post(syscall::OBJECT_WAIT, wait_args(here, mask, FOREVER));
    spin_until(|| super::is_parked(slot));
    assert_eq!(sibling.call(syscall::CLOSE, [raw(here), 0, 0, 0, 0]), Ok(0));
    checks
        .check("revocation withdraws the links of a local wait")
        .equals(complete(&mut waiter), Err(AxiomError::InvalidHandle));
    drop(waiter);
}

fn local_room_wake(checks: &mut Checks) {
    let ((mut reader, _), _reader_cpu) = Proxy::on_cpu(cpu(1), &[]);
    let ((mut writer, _), _writer_cpu) = Proxy::on_cpu(cpu(2), &[]);
    let (read, write) = connect(&mut reader, &mut writer);
    warm((&mut writer, write), (&mut reader, read));
    for _ in 0..QUEUE_MESSAGES {
        assert_eq!(send(&mut writer, write, b"r"), Ok(0));
    }
    writer.post(
        syscall::OBJECT_WAIT,
        wait_args(write, Conditions::WRITABLE, FOREVER),
    );
    spin_until(|| super::is_parked(writer.slot()));
    let (_, receives) = local_commits();
    receive(&mut reader, read);
    checks
        .check("a local receive wakes a writer waiting for room")
        .equals(
            (local_commits().1 - receives, complete(&mut writer)),
            (1, Ok(Conditions::WRITABLE.bits().into())),
        );
}

fn call_args(caller: &mut Proxy, end: Handle) -> [u64; 5] {
    caller.write(DATA, b"hi");
    caller.write(
        PATH_A,
        &CallRequest {
            request_bytes: DATA,
            request_length: 2,
            reply_bytes: DATA + 256,
            reply_capacity: 2,
            info: INFO,
            ..CallRequest::default()
        }
        .encode(),
    );
    [raw(end), PATH_A, FOREVER, 0, 0]
}

fn parallel_replies(checks: &mut Checks) {
    let ((mut held, _), _held_cpu) = Proxy::on_cpu(cpu(1), &[]);
    let ((mut server, _), _server_cpu) = Proxy::on_cpu(cpu(2), &[]);
    let ((mut caller, _), _caller_cpu) = Proxy::on_cpu(cpu(3), &[]);
    let (near, far) = pair(&mut held, 8, 0);
    let (left, right) = connect(&mut caller, &mut server);
    assert_eq!(send(&mut held, far, b"w"), Ok(0));
    receive(&mut held, near);
    warm((&mut server, right), (&mut caller, left));

    let mut sibling = held.sibling();
    let args = call_args(&mut held, near);
    sibling.post(syscall::CHANNEL_CALL, args);
    spin_until(|| super::is_parked(sibling.slot));
    receive(&mut held, far);
    let args = call_args(&mut caller, left);
    caller.post(syscall::CHANNEL_CALL, args);
    spin_until(|| super::is_parked(caller.slot()));
    receive(&mut server, right);
    assert_eq!(
        server.call(syscall::CHANNEL_SEND, [raw(right), DATA, 2, 0, 0]),
        Ok(0)
    );
    assert_eq!(complete(&mut caller), Ok(0));

    STOP.store(held.slot(), Ordering::Release);
    held.post(syscall::CHANNEL_SEND, [raw(far), DATA, 2, 0, 0]);
    spin_until(|| STOPPED.load(Ordering::Acquire));
    let before = local_call_commits();
    let starts = local_call_starts();
    let (_, receives) = local_commits();
    let server_slot = server.slot();
    objects::with_objects(|_, _| {
        server.post(
            syscall::OBJECT_WAIT,
            wait_args(right, Conditions::READABLE, FOREVER),
        );
        spin_until(|| super::is_parked(server_slot));
        caller.post(syscall::CHANNEL_CALL, args);
        spin_until(|| server.is_done() && local_call_starts() != starts);
        assert_eq!(local_call_starts(), starts + 1);
        server.post_six(
            syscall::CHANNEL_RECEIVE,
            [raw(right), DATA, 2, PATH_B, 0, INFO],
        );
        spin_until(|| server.is_done());
        assert_eq!(local_commits().1, receives + 1);
        server.post(syscall::CHANNEL_SEND, [raw(right), DATA, 2, 0, 0]);
        spin_until(|| local_call_commits().1 == before.1 + 1);
        assert_eq!(local_call_commits().0, before.0 + 1);
    });
    assert_eq!(complete(&mut server), Ok(0));
    assert_eq!(complete(&mut caller), Ok(0));
    let mut bytes = [0; 2];
    caller.read(DATA + 256, &mut bytes);
    assert_eq!(&bytes, b"hi");
    resume();
    assert_eq!(complete(&mut held), Ok(0));
    assert_eq!(sibling.finish(), Ok(0));

    let duplicates = local_fallbacks(LocalFallback::Reply);
    server.post(syscall::CHANNEL_SEND, [raw(right), DATA, 2, 0, 0]);
    assert_eq!(complete(&mut server), Ok(0));
    assert_eq!(local_fallbacks(LocalFallback::Reply), duplicates + 1);
    caller.read(DATA + 256, &mut bytes);
    assert_eq!(&bytes, b"hi");
    checks.pass("a disjoint call start wakes its server and delivers while another pair and OBJECTS are held");

    let slot = caller.slot();
    let paid = ipc::payload_bytes();
    let args = call_args(&mut caller, left);
    caller.post(syscall::CHANNEL_CALL, args);
    spin_until(|| super::is_parked(slot));
    receive(&mut server, right);
    STOP.store(slot, Ordering::Release);
    server.post(syscall::CHANNEL_SEND, [raw(right), DATA, 2, 0, 0]);
    spin_until(|| STOPPED.load(Ordering::Acquire));
    let delivered = local_call_commits().1;
    let marked = local_fallbacks(LocalFallback::Marked);
    scheduler::mark(slot, ThreadEnd::Exited(23));
    resume();
    spin_until(|| scheduler::is_reapable(slot));
    assert_eq!(complete(&mut server), Ok(0));
    assert_eq!(
        local_call_commits().1,
        delivered,
        "a marked caller must not copy the reply"
    );
    assert_eq!(local_fallbacks(LocalFallback::Marked), marked + 1);
    assert_eq!(
        ipc::payload_bytes(),
        paid,
        "the marked caller's reply backing is refunded"
    );
}

fn peer_changes(checks: &mut Checks) {
    let ((mut actor, _), _actor_cpu) = Proxy::on_cpu(cpu(1), &[]);
    let ((mut sink, _), _sink_cpu) = Proxy::on_cpu(cpu(3), &[]);
    for direction in [Round::Send, Round::Receive] {
        for action in [syscall::CLOSE, syscall::CHANNEL_SEND, syscall::EXIT] {
            let ((mut peer, _), _peer_cpu) = Proxy::on_cpu(cpu(2), &[]);
            let transit = (action == syscall::CHANNEL_SEND).then(|| connect(&mut peer, &mut sink));
            let (here, there) = connect(&mut actor, &mut peer);
            send(&mut actor, here, b"x").expect("warm local send");
            receive(&mut peer, there);
            warm((&mut peer, there), (&mut actor, here));
            if matches!(direction, Round::Receive) {
                send(&mut peer, there, b"r").expect("queue for local receive");
            }
            if action == syscall::CHANNEL_SEND {
                peer.write(PATH_A, &moving(there, ALL).encode());
            }
            let args = match action {
                syscall::CHANNEL_SEND => [raw(transit.expect("move route").0), 0, 0, PATH_A, 1],
                syscall::EXIT => [41, 0, 0, 0, 0],
                _ => [raw(there), 0, 0, 0, 0],
            };
            direction.hold(&mut actor, here);
            compete(peer.slot(), || peer.post(action, args));
            assert_eq!(complete(&mut actor), Ok(0));
            match action {
                syscall::CHANNEL_SEND => {
                    assert_eq!(complete(&mut peer), Ok(0));
                    let (_, input) = transit.expect("move route");
                    let (_, handles, _) = crate::tests::msg::receive(&mut sink, input, 0, 1)
                        .expect("receive the moved peer");
                    let [handle] = handles.as_slice() else {
                        panic!("one moved end")
                    };
                    sink.close(Handle::from_raw(
                        u32::try_from(handle.handle).expect("handle"),
                    ))
                    .expect("close the moved end");
                    sink.close(input).expect("close the move route");
                }
                syscall::EXIT => {
                    assert_eq!(peer.end(), process::UserReturn::Exited(41));
                }
                _ => assert_eq!(complete(&mut peer), Ok(0)),
            }
            assert_eq!(send(&mut actor, here, b"x"), Err(AxiomError::PeerClosed));
        }
    }
    checks.pass("local send and receive commit before peer close move and withdrawal");
}

fn same_process_races(checks: &mut Checks) {
    let ((mut actor, _), _actor_cpu) = Proxy::on_cpu(cpu(1), &[]);
    let (mut other, _other_cpu) = actor.sibling_on_cpu(cpu(2));
    let (out, input) = pair(&mut actor, 8, 0);
    send(&mut actor, out, b"x").expect("warm");
    receive(&mut actor, input);
    for _ in 1..QUEUE_MESSAGES {
        send(&mut actor, out, b"x").expect("fill to one free slot");
    }
    Round::Send.hold(&mut actor, out);
    compete(other.slot, || other.post(syscall::CHANNEL_SEND, tx(out)));
    assert_eq!(complete(&mut actor), Ok(0));
    assert_eq!(other.finish(), Err(AxiomError::Busy));
    for _ in 1..QUEUE_MESSAGES {
        receive(&mut actor, input);
    }
    Round::Receive.hold(&mut actor, input);
    compete(other.slot, || {
        other.post_six(syscall::CHANNEL_RECEIVE, rx(input))
    });
    assert_eq!(complete(&mut actor), Ok(0));
    assert_eq!(other.finish(), Err(AxiomError::Busy));
    checks.pass("one sender uses the last room and one receiver takes the last message");

    for (direction, end) in [(Round::Send, out), (Round::Receive, input)] {
        let end = if matches!(direction, Round::Send) {
            // Leave another writer for the later receive.
            duplicate_writer(&mut actor, end)
        } else {
            end
        };
        send(&mut actor, out, b"x").expect("queue");
        if matches!(direction, Round::Send) {
            send(&mut actor, end, b"x").expect("warm the exact handle");
        }
        direction.hold(&mut actor, end);
        compete(other.slot, || {
            other.post(syscall::CLOSE, [raw(end), 0, 0, 0, 0])
        });
        assert_eq!(complete(&mut actor), Ok(0));
        assert_eq!(other.finish(), Ok(0));
    }
    checks.pass("local send and receive commit before their handle closes");
}

fn duplicate_writer(actor: &mut Proxy, end: Handle) -> Handle {
    let rights = u64::from((Rights::WRITE | Rights::DUPLICATE).bits());
    let result = actor
        .call(syscall::DUPLICATE, [raw(end), rights, 0, 0, 0])
        .expect("duplicate");
    Handle::from_raw(u32::try_from(result).expect("handle"))
}

fn generation_and_mark(checks: &mut Checks) {
    let ((mut sender, _), _sender_cpu) = Proxy::on_cpu(cpu(1), &[]);
    let ((mut reader, _), _reader_cpu) = Proxy::on_cpu(cpu(2), &[]);
    let (original, input) = connect(&mut sender, &mut reader);
    let first = duplicate_writer(&mut sender, original);
    warm((&mut sender, first), (&mut reader, input));
    sender.close(first).expect("retire cached handle");
    let fresh = duplicate_writer(&mut sender, original);
    assert_eq!(first.index(), fresh.index());
    assert_ne!(first, fresh);
    let cold = local_fallbacks(LocalFallback::Binding);
    warm((&mut sender, fresh), (&mut reader, input));
    assert_eq!(
        local_fallbacks(LocalFallback::Binding),
        cold + 1,
        "new generation must miss"
    );
    send(&mut sender, fresh, b"!").expect("send once");
    receive(&mut reader, input);
    assert_eq!(
        reader.call_six(syscall::CHANNEL_RECEIVE, rx(input)),
        Err(AxiomError::Busy),
        "a committed send cannot also replay globally",
    );
    checks.pass("a reused handle slot with the same endpoint misses the old cache key");

    let (_live, _live_cpu) = sender.sibling_on_cpu(cpu(3));
    let marked = local_fallbacks(LocalFallback::Marked);
    let slot = sender.slot();
    Round::Send.hold(&mut sender, fresh);
    scheduler::mark(slot, ThreadEnd::Exited(23));
    resume();
    spin_until(|| scheduler::is_reapable(slot));
    assert_eq!(
        local_fallbacks(LocalFallback::Marked),
        marked + 1,
        "a marked sender committed",
    );
    assert_eq!(
        reader.call_six(syscall::CHANNEL_RECEIVE, rx(input)),
        Err(AxiomError::Busy)
    );
    checks.pass("a mark before final admission prevents queue publication");
}

fn unmap_and_watch(checks: &mut Checks) {
    for direction in [Round::Send, Round::Receive] {
        let ((mut actor, _), _actor_cpu) = Proxy::on_cpu(cpu(1), &[]);
        let ((mut peer, _), _peer_cpu) = Proxy::on_cpu(cpu(2), &[]);
        let (here, there) = connect(&mut actor, &mut peer);
        warm((&mut actor, here), (&mut peer, there));
        warm((&mut peer, there), (&mut actor, here));
        let set = peer
            .call(syscall::WAIT_SET_CREATE, [1, 0, 0, 0, 0])
            .expect("set");
        peer.write(
            PATH_A,
            &SetEntry {
                handle: raw(there),
                conditions: Conditions::READABLE.bits(),
                ..SetEntry::default()
            }
            .encode(),
        );
        if matches!(direction, Round::Receive) {
            send(&mut peer, there, b"x").expect("queue");
        }
        direction.hold(&mut actor, here);
        compete(peer.slot(), || {
            peer.post(syscall::WAIT_SET_ADD, [set, PATH_A, 0, 0, 0])
        });
        assert_eq!(complete(&mut actor), Ok(0));
        complete(&mut peer).expect("install watcher");
        if matches!(direction, Round::Send) {
            assert_eq!(
                peer.call(syscall::WAIT_SET_WAIT, [set, PATH_B, 1, 0, 0]),
                Ok(1),
                "the watcher snapshot must include the committed message",
            );
            receive(&mut peer, there);
        }
        let payload = ipc::payload_bytes();
        let watched = local_fallbacks(LocalFallback::Watched);
        warm((&mut actor, here), (&mut peer, there));
        assert_eq!(
            local_fallbacks(LocalFallback::Watched),
            watched + 2,
            "watcher gate did not refuse both rounds",
        );
        assert_eq!(
            ipc::payload_bytes(),
            payload,
            "fallback must refund the draft"
        );
        assert_eq!(
            peer.call_six(syscall::CHANNEL_RECEIVE, rx(there)),
            Err(AxiomError::Busy)
        );
        assert_eq!(peer.call(syscall::CLOSE, [set, 0, 0, 0, 0]), Ok(0));

        let owner = process::object_id(actor.process()).expect("actor");
        let observer = process::object_id(peer.process()).expect("peer");
        let view = objects::with_objects(|arena, _| {
            let space = process::address_space_id(arena, owner)?;
            process::with_handles(arena, observer, |arena, handles| {
                objects::delegate_resolved(
                    arena,
                    (Access::new(ObjectKind::AddressSpace, SPACE_RIGHTS), space),
                    handles,
                )
            })
        })
        .expect("share the space");
        if matches!(direction, Round::Receive) {
            send(&mut peer, there, b"x").expect("queue");
        }
        direction.hold(&mut actor, here);
        compete(peer.slot(), || {
            peer.post(
                syscall::ADDRESS_SPACE_UNMAP,
                [raw(view), DATA, PAGE_SIZE, 0, 0],
            )
        });
        assert_eq!(complete(&mut actor), Ok(0));
        assert_eq!(complete(&mut peer), Ok(0));
        direction.post(&mut actor, here);
        assert_eq!(complete(&mut actor), Err(AxiomError::InvalidArgument));
    }
    checks.pass("watcher insertion follows the local copy and blocks the next local round");
    checks.pass("unmap waits for local send and receive and excludes the next copy");
}

pub(super) fn run(checks: &mut Checks) {
    parallel_pairs(checks);
    native_waits(checks);
    local_room_wake(checks);
    parallel_replies(checks);
    same_process_races(checks);
    generation_and_mark(checks);
    unmap_and_watch(checks);
    peer_changes(checks);
}
