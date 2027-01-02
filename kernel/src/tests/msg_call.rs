//! Call requests, replies and ownership through the ring-three proxy.

#![expect(clippy::expect_used, reason = "a QEMU test case fails by panicking")]
#![expect(
    clippy::indexing_slicing,
    reason = "fixed wire offsets in QEMU fixtures"
)]

use abi::channel::{CallRequest, FOREVER, MessageInfo, QUEUE_MESSAGES, ReceivedHandle};
use abi::process::{Name, ProcessCreated, ProcessRequest};
use abi::{AxiomError, Handle, syscall, user, version};
use alloc::vec::Vec;
use core::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use object_arena::{ArenaError, ObjectId};

use crate::arch::paging::PageChange;
use crate::ipc::{self, calls};
use crate::objects::jobs::{IpcPayer, PrivateBacking, assert_recount, ipc_usage};
use crate::objects::wait::CallError;
use crate::objects::{self, ObjectArena, address_space};
use crate::process;
use crate::scheduler::{self, Block, ThreadState, clock};

use super::checks::Checks;
use super::deadlines::{FAR, TimedCall, deadline_in};
use super::hooks::is_waiting;
use super::msg::{
    ALL, COPY, INFO, READ, WRITE, connect, copying, current, handle, moving, pair, query, receive,
    resources, send,
};
use super::proxy::{DATA, PATH_B, Proxy, Sibling, raw};

const RECORD: u64 = INFO + 128;
const TRANSFERS: u64 = INFO + 256;
const OUTPUT: u64 = DATA + 8192;
const UNKNOWN: AxiomError = AxiomError::OutcomeUnknown;
const INVALID: AxiomError = AxiomError::InvalidArgument;
const TIMED_OUT: AxiomError = AxiomError::TimedOut;
const BUSY: AxiomError = AxiomError::Busy;
const REPLY: u32 = 32;
/// Ticks until a check gives up.
const PATIENCE: u64 = 2_000;
static LOCAL_STARTS: AtomicUsize = AtomicUsize::new(0);

pub(crate) fn record_local_start() {
    LOCAL_STARTS.fetch_add(1, Relaxed);
}

pub(super) fn run() {
    let mut c = Checks::new("msg-call");
    let baseline = (resources(), ipc::payload_bytes());
    cache_bindings();
    prepared_references(&mut c);
    idle_reference_on_end(&mut c);
    warm_call_start(&mut c);
    quota_three_payer_call_atomic(&mut c);
    validations(&mut c);
    request_precedence(&mut c);
    late_request_page(&mut c);
    refused_body(&mut c);
    changing_output(&mut c);
    c.check("validation returns resources")
        .equals((resources(), ipc::payload_bytes()), baseline.clone());
    large_and_full(&mut c);
    ordinary_with_calls(&mut c);
    c.check("full queue round trip returns resources")
        .equals((resources(), ipc::payload_bytes()), baseline.clone());
    crossing(&mut c);
    copied_request_endpoint(&mut c);
    c.check("crossed calls return resources")
        .equals((resources(), ipc::payload_bytes()), baseline.clone());
    discard_replies(&mut c);
    c.check("discarded replies return resources")
        .equals((resources(), ipc::payload_bytes()), baseline.clone());
    fitting_reply_and_moved_service(&mut c);
    c.check("reply cycle tests return resources")
        .equals((resources(), ipc::payload_bytes()), baseline.clone());
    reservations(&mut c);
    c.check("reservation tests return resources")
        .equals((resources(), ipc::payload_bytes()), baseline.clone());
    late_does_not_complete_later_call(&mut c);
    wrapped_ids(&mut c);
    arrival_releases_entry(&mut c);
    c.check("ID reuse tests return resources")
        .equals((resources(), ipc::payload_bytes()), baseline.clone());
    reply_before_park(&mut c);
    park_preserves_page_wait(&mut c);
    passed_deadline(&mut c);
    every_deadline(&mut c);
    deadlines(&mut c);
    reply_crosses_deadline(&mut c);
    delivery_after_deadline(&mut c);
    c.check("deadline tests return resources")
        .equals((resources(), ipc::payload_bytes()), baseline.clone());
    lost_peer(&mut c);
    lost_caller_handle(&mut c);
    arrival_after_loss(&mut c);
    caller_still_reads(&mut c);
    c.check("loss tests return resources")
        .equals((resources(), ipc::payload_bytes()), baseline.clone());
    delivery(&mut c);
    reused_caller_place(&mut c);
    caller_end(&mut c);
    delivery_endpoint_counts(&mut c);
    process_and_space(&mut c);
    c.check("delivery and teardown tests return resources")
        .equals((resources(), ipc::payload_bytes()), baseline);
    c.finish();
}

fn fixture() -> (Proxy, Handle, Proxy, Handle) {
    let (mut a, _) = current(&[]);
    let (mut b, _) = current(&[]);
    let (left, right) = connect(&mut a, &mut b);
    (a, left, b, right)
}

fn endpoint_id(p: &Proxy, handle: Handle) -> ObjectId {
    let pid = process_id(p);
    objects::with_objects(|arena, _| {
        process::with_handles(arena, pid, |_, handles| handles.resolve(handle))
            .expect("live handle")
            .2
    })
}

fn references(end: ObjectId) -> Result<u32, ArenaError> {
    objects::with_objects(|arena, _| arena.references(end))
}

fn prepared_references(c: &mut Checks) {
    let (mut a, first, mut b, peer) = fixture();
    let end = endpoint_id(&a, first);
    let (other, other_peer) = (0..4)
        .map(|_| connect(&mut a, &mut b))
        .find(|(other, _)| other.index() % 4 == first.index() % 4)
        .expect("colliding prepared-reference slot");
    let other_end = endpoint_id(&a, other);
    let mut sibling = a.sibling();

    post(&mut a, first, FOREVER);
    park(&a, Block::Message { deadline: FOREVER });
    let old = request(&mut b, peer);
    let input = args(&mut a, other, (shape(), FOREVER));
    sibling.post(syscall::CHANNEL_CALL, input);
    until("the sibling's request is queued", || {
        matches!(
            scheduler::state(sibling.slot),
            ThreadState::Blocked(Block::Message { .. })
        )
    });
    c.check("eviction keeps a borrowed reference with its active call")
        .equals(references(end), Ok(2));
    let wire = request(&mut b, other_peer);
    send(&mut b, other_peer, &wire, &[]).expect("reply to the sibling");
    assert_eq!(sibling.finish(), Ok(0));
    c.check("a matched cleanup leaves one counted spare")
        .equals(references(other_end), Ok(2));

    let input = args(&mut a, first, (shape(), FOREVER));
    sibling.post(syscall::CHANNEL_CALL, input);
    until("the reinserted binding has an active call", || {
        matches!(
            scheduler::state(sibling.slot),
            ThreadState::Blocked(Block::Message { .. })
        )
    });
    let new = request(&mut b, peer);
    c.check("evicting an idle spare leaves the original handle reference")
        .equals(references(other_end), Ok(1));
    send(&mut b, peer, &old, &[]).expect("reply to the evicted borrower");
    assert_eq!(complete(&mut a), Ok(0));
    c.check("an evicted borrower gives back its own reference after reinsertion")
        .equals(references(end), Ok(2));
    send(&mut b, peer, &new, &[]).expect("reply to the new borrower");
    assert_eq!(sibling.finish(), Ok(0));
    c.check("the new borrower keeps a spare for the matching handle")
        .equals(references(end), Ok(2));

    assert_recount(PrivateBacking::default());
    let (transit, inbox) = pair(&mut a, 1, 1);
    send(&mut a, transit, b"", &[moving(first, ALL)]).expect("move a prepared endpoint");
    let (_, received, _) = receive(&mut a, inbox, 0, 1).expect("receive moved endpoint");
    let rebound = handle(received[0].handle);
    assert_eq!(first.index(), rebound.index());
    c.check("a move sends the table reference and drops the idle spare")
        .equals((endpoint_id(&a, rebound), references(end)), (end, Ok(1)));
    post(&mut a, rebound, FOREVER);
    park(&a, Block::Message { deadline: FOREVER });
    let wire = request(&mut b, peer);
    send(&mut b, peer, &wire, &[]).expect("reply to the new generation");
    assert_eq!(complete(&mut a), Ok(0));
    a.close(rebound).expect("close the prepared handle");
    c.check("close retires a prepared end before returning")
        .equals(
            (references(end), send(&mut b, peer, b"x", &[])),
            (Err(ArenaError::Stale), Err(AxiomError::PeerClosed)),
        );
}

fn idle_reference_on_end(c: &mut Checks) {
    let (mut a, left, mut b, right) = fixture();
    let end = endpoint_id(&a, left);
    post(&mut a, left, FOREVER);
    park(&a, Block::Message { deadline: FOREVER });
    let wire = request(&mut b, right);
    send(&mut b, right, &wire, &[]).expect("reply before process end");
    assert_eq!(complete(&mut a), Ok(0));
    assert_eq!(references(end), Ok(2));
    let peer = endpoint_id(&b, right);
    a.post(syscall::EXIT, [0; 5]);
    let latest = clock::ticks() + PATIENCE;
    while objects::with_objects(|arena, _| {
        ipc::peer_has_reader(arena, ipc::endpoint(arena, peer).expect("peer end"))
    }) {
        assert!(clock::ticks() < latest, "rights were not withdrawn");
        scheduler::yield_now();
        objects::reaper::run_one_step();
    }
    assert_eq!(
        references(end),
        Ok(1),
        "only the handle remains after rights withdrawal"
    );
    drop(a);
    c.check("process end drops the spare as it withdraws the handle's rights")
        .equals(
            (references(end), send(&mut b, right, b"x", &[])),
            (Err(ArenaError::Stale), Err(AxiomError::PeerClosed)),
        );
}

fn warm_call_start(c: &mut Checks) {
    let (mut a, left, mut b, right) = fixture();
    let end = endpoint_id(&a, left);
    post(&mut a, left, FOREVER);
    park(&a, Block::Message { deadline: FOREVER });
    let wire = request(&mut b, right);
    send(&mut b, right, &wire, &[]).expect("prime the prepared reference");
    assert_eq!(complete(&mut a), Ok(0));
    let before = (ipc_usage(), free_slots(&a), references(end));

    let malformed = CallRequest {
        flags: 1,
        ..shape()
    };
    let malformed = args(&mut a, left, (malformed, FOREVER));
    assert_eq!(a.call(syscall::CHANNEL_CALL, malformed), Err(INVALID));
    let expired = args(&mut a, left, (shape(), 0));
    c.check("a warmed refusal publishes nothing and returns every draft charge")
        .equals(
            (
                a.call(syscall::CHANNEL_CALL, expired),
                receive(&mut b, right, 32, 0).map(|_| ()),
                entry_count(&a, left),
                (ipc_usage(), free_slots(&a), references(end)),
            ),
            (Err(TIMED_OUT), Err(BUSY), 0, before),
        );
    assert_recount(PrivateBacking::default());

    let space = a.space();
    space.change(OUTPUT, PageChange::Leave);
    let starts = LOCAL_STARTS.load(Relaxed);
    let input = args(
        &mut a,
        left,
        (
            CallRequest {
                info: OUTPUT + 128,
                ..shape()
            },
            FOREVER,
        ),
    );
    a.post(syscall::CHANNEL_CALL, input);
    park(&a, Block::Message { deadline: FOREVER });
    assert_eq!(
        LOCAL_STARTS.load(Relaxed),
        starts + 1,
        "absent reply pages allow a local start"
    );
    let wire = request(&mut b, right);
    send(&mut b, right, &wire, &[]).expect("reply");
    park(&a, Block::Page);
    space.change(OUTPUT, PageChange::Arrive);
    assert_eq!(complete(&mut a), Ok(0));

    post(&mut a, left, FOREVER);
    park(&a, Block::Message { deadline: FOREVER });
    b.close(right)
        .expect("lose the peer in the first local park");
    c.check("peer loss wakes the caller linked by the warm commit")
        .equals(complete(&mut a), Err(UNKNOWN));
}

fn cache_bindings() {
    let (mut a, _) = current(&[]);
    let [first, peer] = pair_for_cache(&mut a);
    let [transit, inbox] = pair_for_cache(&mut a);
    assert_eq!(receive(&mut a, first, 0, 0), Err(BUSY));
    send(&mut a, transit, b"", &[moving(first, ALL)]).expect("move cached endpoint");
    let (_, received, _) = receive(&mut a, inbox, 0, 1).expect("receive moved endpoint");
    let rebound = handle(received[0].handle);
    assert_eq!(first.index(), rebound.index());
    assert_ne!(first, rebound);

    let (_, misses) = objects::cache_counts();
    assert_eq!(receive(&mut a, first, 0, 0), Err(AxiomError::InvalidHandle));
    assert_eq!(receive(&mut a, rebound, 0, 0), Err(BUSY));
    assert_eq!(
        objects::cache_counts().1 - misses,
        1,
        "new generation must miss"
    );

    a.close(rebound).expect("close cached endpoint");
    a.close(peer).expect("retire the pair");
    let [replacement, other] = pair_for_cache(&mut a);
    assert_eq!(replacement.index(), rebound.index());
    assert_eq!(send(&mut a, replacement, b"x", &[]), Ok(0));
    assert_eq!(receive(&mut a, other, 1, 0).expect("new pair").0, b"x");

    let mut one = a.sibling();
    let mut two = a.sibling();
    let before = objects::cache_counts();
    for _ in 0..4 {
        one.post(syscall::CHANNEL_SEND, [raw(replacement), 0, 0, 0, 0]);
        two.post(syscall::CHANNEL_SEND, [raw(replacement), 0, 0, 0, 0]);
        assert_eq!(send(&mut a, replacement, b"", &[]), Ok(0));
        assert_eq!(one.finish(), Ok(0));
        assert_eq!(two.finish(), Ok(0));
        for _ in 0..3 {
            receive(&mut a, other, 0, 0).expect("drain the workers' messages");
        }
    }
    print_cache_rate("three workers", before);

    let ends = [(); 5].map(|()| pair_for_cache(&mut a));
    let before = objects::cache_counts();
    for _ in 0..8 {
        for &end in ends.as_flattened() {
            assert_eq!(receive(&mut a, end, 0, 0), Err(BUSY));
        }
    }
    print_cache_rate("five pairs", before);

    let [attenuated, _] = pair_for_cache(&mut a);
    send(&mut a, transit, b"", &[moving(attenuated, READ)]).expect("move read-only endpoint");
    let (_, received, _) = receive(&mut a, inbox, 0, 1).expect("receive read-only endpoint");
    let read_only = handle(received[0].handle);
    assert_eq!(receive(&mut a, read_only, 0, 0), Err(BUSY));
    assert_eq!(
        send(&mut a, read_only, b"x", &[]),
        Err(AxiomError::AccessDenied)
    );
    let call_args = args(&mut a, read_only, (shape(), FOREVER));
    assert_eq!(
        a.call(syscall::CHANNEL_CALL, call_args),
        Err(AxiomError::AccessDenied)
    );

    let write_only = a
        .duplicate(replacement, WRITE)
        .expect("write-only duplicate");
    assert_eq!(send(&mut a, write_only, b"y", &[]), Ok(0));
    assert_eq!(
        receive(&mut a, write_only, 0, 0),
        Err(AxiomError::AccessDenied)
    );
    let call_args = args(&mut a, write_only, (shape(), FOREVER));
    assert_eq!(
        a.call(syscall::CHANNEL_CALL, call_args),
        Err(AxiomError::AccessDenied)
    );
    assert_eq!(receive(&mut a, other, 1, 0).expect("drain write").0, b"y");

    let slot = a.slot();
    drop(a);
    let (mut fresh, _) = current(&[]);
    assert_eq!(fresh.slot(), slot);
    let [new, _] = pair_for_cache(&mut fresh);
    assert_eq!(receive(&mut fresh, new, 0, 0), Err(BUSY));
}

fn pair_for_cache(proxy: &mut Proxy) -> [Handle; 2] {
    let (left, right) = pair(proxy, 32, 1);
    [left, right]
}

fn print_cache_rate(name: &str, (hits, misses): (usize, usize)) {
    let (now_hits, now_misses) = objects::cache_counts();
    crate::console::println!(
        "native binding cache {name} hits={} misses={}",
        now_hits - hits,
        now_misses - misses
    );
}

fn quota_three_payer_call_atomic(c: &mut Checks) {
    let (mut a, left, mut b, right) = fixture();
    let console = objects::boot_handles().expect("boot").console;
    let source = process::delegate_into(a.process(), console, READ | COPY).expect("grant console");
    // The reply needs a larger handle table, which a refused call must not leave behind.
    while free_slots(&a) != 0 {
        a.duplicate(source, READ).expect("fill the handle table");
    }
    let before = free_slots(&a);
    let request = CallRequest {
        request_count: 1,
        reply_count: 1,
        ..shape()
    };
    a.write(DATA, b"xy");
    a.write(TRANSFERS, &moving(source, READ).encode());

    let held = ipc::Payload::allocate(IpcPayer, ipc::PAYLOAD_LIMIT - 16)
        .expect("leave room for the request but not the reply");
    let private = || PrivateBacking {
        detached_payload: Some(&held),
        ..PrivateBacking::default()
    };
    let funded = assert_recount(private());
    let input = args(&mut a, left, (request, FOREVER));
    c.check("quota_three_payer_call_atomic").equals(
        (
            a.call(syscall::CHANNEL_CALL, input),
            assert_recount(private()),
            free_slots(&a),
            query(&mut a, source).is_ok(),
            receive(&mut b, right, 32, 0),
        ),
        (
            Err(AxiomError::OutOfMemory),
            funded,
            before,
            true,
            Err(BUSY),
        ),
    );
    drop(held);

    a.post(syscall::CHANNEL_CALL, input);
    park(&a, Block::Message { deadline: FOREVER });
    assert_recount(PrivateBacking::default());
    let (wire, _, _) = receive(&mut b, right, 32, 1).expect("request and moved handle");
    assert_eq!(&wire[..2], &calls::FIRST_ID.to_le_bytes());
    let waiting = ipc_usage();
    assert_eq!(waiting.payload, REPLY as usize);
    assert_recount(PrivateBacking::default());

    expire(&a);
    assert_eq!(complete(&mut a), Err(UNKNOWN));
    let abandoned = ipc_usage();
    assert_eq!(abandoned.payload, 0);
    assert!(abandoned.records < waiting.records);
    assert_eq!(entry_count(&a, left), 1);
    assert_recount(PrivateBacking::default());
    send(&mut b, right, &wire, &[]).expect("discard late reply");
    c.check("quota_late_reply_refunds").equals(
        (
            entry_count(&a, left),
            ipc_usage(),
            receive(&mut a, left, 32, 0),
        ),
        (0, abandoned, Err(BUSY)),
    );
    a.close(left).expect("return call table backing");
    assert_eq!(ipc_usage().records, 0);
    assert_recount(PrivateBacking::default());
}

fn process_and_space(c: &mut Checks) {
    use abi::{ObjectKind, Rights};
    use handle_table::Access;

    let (mut a, left, mut b, right) = fixture();
    let running = process::grant_in(
        a.process(),
        Access::new(ObjectKind::Process, READ | COPY),
        b.process(),
    )
    .expect("a transferable running process");
    let request = ProcessRequest {
        job: 0,
        fault_port: 0,
        version: version::CURRENT,
        flags: 0,
        name: Name::EMPTY,
    };
    a.write(RECORD, &request.encode());
    a.call(syscall::PROCESS_CREATE, [RECORD, PATH_B, 0, 0, 0])
        .expect("create an address space");
    let mut result = [0; ProcessCreated::SIZE];
    a.read(PATH_B, &mut result);
    let space = ProcessCreated::decode(&result)
        .expect("process handles")
        .address_space;

    let rights = READ | Rights::TRANSFER;
    for (index, source) in [running, space].into_iter().enumerate() {
        let record = copying(source, rights).encode();
        a.write(TRANSFERS + (index * record.len()) as u64, &record);
    }
    a.write(DATA, b"xy");
    let record = CallRequest {
        request_count: 2,
        reply_count: 2,
        ..shape()
    };
    let input = args(&mut a, left, (record, FOREVER));
    a.post(syscall::CHANNEL_CALL, input);
    park(&a, Block::Message { deadline: FOREVER });
    let (bytes, received, _) = receive(&mut b, right, 2, 2).expect("receive the request");
    let received: [ReceivedHandle; 2] = received.try_into().expect("two request handles");
    let kinds = [ObjectKind::Process, ObjectKind::AddressSpace];
    c.check("a call request carries a running process and an address space")
        .equals(
            received.map(|item| (item.kind, item.rights)),
            kinds.map(|kind| (kind as u32, u32::from(rights.bits()))),
        );

    let moved = received.map(|item| handle(item.handle));
    send(
        &mut b,
        right,
        &bytes,
        &moved.map(|source| moving(source, READ)),
    )
    .expect("reply with both");
    assert_eq!(complete(&mut a), Ok(0));
    let mut reply = [[0; ReceivedHandle::SIZE]; 2];
    a.read(PATH_B, reply.as_flattened_mut());
    let reply = reply.map(|bytes| ReceivedHandle {
        handle: u64::from_le_bytes(bytes[..8].try_into().expect("reply handle")),
        kind: u32::from_le_bytes(bytes[8..12].try_into().expect("reply kind")),
        rights: u32::from_le_bytes(bytes[12..].try_into().expect("reply rights")),
    });
    c.check("the reply preserves both kinds and the narrowed rights")
        .equals(
            reply.map(|item| (item.kind, item.rights)),
            kinds.map(|kind| (kind as u32, u32::from(READ.bits()))),
        );
    let caller = process_id(&a);
    let ids = objects::with_objects(|arena, _| {
        let table = &arena
            .get(caller)
            .expect("caller")
            .as_process()
            .expect("process")
            .lock_handles()
            .handles;
        let originals = [running, space].map(|source| table.resolve(source).expect("original").2);
        let delivered = reply.map(|item| table.resolve(handle(item.handle)).expect("reply").2);
        (originals, delivered)
    });
    c.check("reply moves preserve object identity and consume the server's handles")
        .equals(
            (ids.1, moved.map(|source| query(&mut b, source).err())),
            (ids.0, [Some(AxiomError::InvalidHandle); 2]),
        );
}

fn shape() -> CallRequest {
    CallRequest {
        request_bytes: DATA,
        request_handles: TRANSFERS,
        reply_bytes: OUTPUT,
        reply_handles: PATH_B,
        info: INFO,
        request_length: 2,
        reply_capacity: REPLY,
        ..CallRequest::default()
    }
}

fn args(p: &mut Proxy, end: Handle, (request, deadline): (CallRequest, u64)) -> [u64; 5] {
    p.write(RECORD, &request.encode());
    [raw(end), RECORD, deadline, 0, 0]
}

fn post(p: &mut Proxy, end: Handle, deadline: u64) {
    p.write(DATA, b"xy");
    let input = args(p, end, (shape(), deadline));
    p.post(syscall::CHANNEL_CALL, input);
}

fn park(p: &Proxy, blocked: Block) {
    let latest = clock::ticks() + PATIENCE;
    loop {
        let state = scheduler::state(p.slot());
        let wanted = match blocked {
            Block::Message { .. } => matches!(state, ThreadState::Blocked(Block::Message { .. })),
            Block::Page | Block::PageUntil(_) => is_waiting(p.slot()),
            Block::Input
            | Block::Until(_)
            | Block::Process { .. }
            | Block::Thread { .. }
            | Block::FaultPort { .. }
            | Block::Device { .. }
            | Block::Interrupt { .. }
            | Block::Set { .. }
            | Block::Turn
            | Block::CleanupTurn { .. }
            | Block::Word { .. } => state == ThreadState::Blocked(blocked),
        };
        if wanted {
            return;
        }
        assert!(!p.is_done(), "call returned before it parked");
        assert!(clock::ticks() < latest, "call did not park");
        scheduler::kernel_yield();
    }
}

fn until(what: &str, mut done: impl FnMut() -> bool) {
    let latest = clock::ticks() + PATIENCE;
    while !done() {
        assert!(clock::ticks() < latest, "{what}");
        scheduler::kernel_yield();
    }
}

fn complete(p: &mut Proxy) -> Result<u64, AxiomError> {
    until("the call wakes", || p.is_done());
    p.finish()
}

fn request(p: &mut Proxy, end: Handle) -> Vec<u8> {
    receive(p, end, 8192, 8)
        .expect("request reached the peer queue")
        .0
}

fn outcome(p: &mut Proxy, bytes: &mut [u8]) -> ([u8; 32], u64) {
    p.read(OUTPUT, bytes);
    let mut info = [0; MessageInfo::SIZE];
    p.read(INFO, &mut info);
    let label = u64::from_le_bytes(info[8..16].try_into().expect("label"));
    (info, label)
}

fn process_id(p: &Proxy) -> ObjectId {
    process::object_id(p.process()).expect("proxy process")
}

fn edit_call(p: &Proxy, edit: impl FnOnce(&mut calls::Call)) {
    let process = process_id(p);
    objects::with_objects(|arena, _| {
        let thread = only_thread(arena, process);
        let owner = process::process_ref(arena, process).expect("proxy");
        let state = owner.lock_handles();
        edit(&mut state.local.active_call(thread).expect("active call").lock());
    });
}

fn only_thread(arena: &ObjectArena, process: ObjectId) -> ObjectId {
    let process = arena.get(process).expect("process");
    let owner = process.as_process().expect("proxy").lock_handles();
    let mut threads = owner.local.threads.iter();
    threads.find_map(|&thread| thread).expect("a live thread")
}

/// Starts the next round of the wait of `p`.
fn wake(p: &Proxy) {
    scheduler::wake_slot(p.slot());
}

/// The result as a program would see it. No thread of the kernel is marked.
fn from_sibling(result: Result<u64, CallError>) -> Result<u64, AxiomError> {
    result.map_err(|error| match error {
        CallError::Failed(error) => error,
        CallError::Ended => panic!("the kernel thread is marked"),
    })
}

fn validations(c: &mut Checks) {
    let (mut legacy, _) = Proxy::new(&[]);
    let (old, _) = legacy.channel().expect("legacy pair");
    let input = args(&mut legacy, old, (shape(), FOREVER));
    c.check("ABI 1.0 cannot invoke channel_call")
        .equals(legacy.call(syscall::CHANNEL_CALL, input), Err(INVALID));
    drop(legacy);

    let (mut a, left, mut b, right) = fixture();
    a.write(DATA, b"xy");
    let (old, _) = a.channel().expect("old pair");
    let args = args(&mut a, old, (shape(), FOREVER));
    c.check("call on an old channel is unsupported").equals(
        a.call(syscall::CHANNEL_CALL, args),
        Err(AxiomError::Unsupported),
    );
    let writer = a.duplicate(left, WRITE).expect("writer only");
    c.check("source rights are checked before the request pointer")
        .equals(
            a.call(
                syscall::CHANNEL_CALL,
                [raw(writer), u64::MAX, FOREVER, 0, 0],
            ),
            Err(AxiomError::AccessDenied),
        );
    a.close(writer).expect("make the argument stale");
    let record_page = RECORD & !(user::PAGE_SIZE - 1);
    let space = a.space();
    space.change(record_page, PageChange::Leave);
    a.post(syscall::CHANNEL_CALL, [raw(writer), RECORD, FOREVER, 0, 0]);
    c.check("a stale endpoint takes precedence over an absent call record")
        .equals(complete(&mut a), Err(AxiomError::InvalidHandle));
    space.change(record_page, PageChange::Arrive);

    for (name, shape) in [
        (
            "rejects a request shorter than its ID",
            CallRequest {
                request_length: 1,
                ..shape()
            },
        ),
        (
            "refuses a nonzero call flag",
            CallRequest {
                flags: 1,
                ..shape()
            },
        ),
        (
            "refuses a nonzero reserved call field",
            CallRequest {
                reserved: 1,
                ..shape()
            },
        ),
        (
            "rejects a bad output page",
            CallRequest {
                reply_bytes: u64::MAX,
                ..shape()
            },
        ),
        (
            "rejects overlapping outputs",
            CallRequest {
                reply_bytes: INFO,
                ..shape()
            },
        ),
    ] {
        a.write(RECORD, &shape.encode());
        c.check(name).equals(
            a.call(syscall::CHANNEL_CALL, [raw(left), RECORD, FOREVER, 0, 0]),
            Err(INVALID),
        );
    }
    process::refuse_handle_growth(a.process(), true);
    let mut fillers = Vec::new();
    while let Ok(copy) = a.duplicate(left, WRITE) {
        fillers.push(copy);
    }
    a.close(fillers.pop().expect("a filler")).expect("close");
    a.write(
        RECORD,
        &CallRequest {
            reply_count: 2,
            ..shape()
        }
        .encode(),
    );
    let refused = a.call(syscall::CHANNEL_CALL, [raw(left), RECORD, FOREVER, 0, 0]);
    c.check("call refuses a two-slot reply and leaves one slot free")
        .equals((refused, free_slots(&a)), (Err(AxiomError::OutOfMemory), 1));
    for handle in fillers {
        a.close(handle).expect("restore slot");
    }
    c.check("refused calls leave the peer queue empty")
        .equals(receive(&mut b, right, 32, 0), Err(BUSY));

    for _ in 0..QUEUE_MESSAGES {
        send(&mut a, left, b"queued", &[]).expect("fill peer");
    }
    a.write(RECORD, &shape().encode());
    c.check("request observes ordinary queue backpressure")
        .equals(
            a.call(syscall::CHANNEL_CALL, [raw(left), RECORD, FOREVER, 0, 0]),
            Err(BUSY),
        );
    b.close(right).expect("lose peer");
    c.check("closed peer beats the full queue").equals(
        a.call(syscall::CHANNEL_CALL, [raw(left), RECORD, FOREVER, 0, 0]),
        Err(AxiomError::PeerClosed),
    );
}

fn request_precedence(c: &mut Checks) {
    let (mut a, left, mut b, right) = fixture();
    let (transit, _inbox) = pair(&mut b, 1, 1);
    for _ in 0..QUEUE_MESSAGES {
        send(&mut a, left, b"queued", &[]).expect("fill peer");
    }
    send(&mut b, transit, b"", &[moving(right, READ)]).expect("lose the last peer writer");
    post(&mut a, left, FOREVER);
    c.check("peer with no writer takes precedence over a full queue")
        .equals(complete(&mut a), Err(AxiomError::PeerClosed));
    drop((a, b));

    let (mut a, left, mut b, right) = fixture();
    let oldest = abandoned((&mut a, left), (&mut b, right));
    for _ in 1..16 {
        abandoned((&mut a, left), (&mut b, right));
    }
    let (_, source) = pair(&mut a, 1, 1);
    for _ in 0..QUEUE_MESSAGES {
        send(&mut a, left, b"queued", &[]).expect("fill peer");
    }
    let record = CallRequest {
        request_count: 1,
        reply_count: 1,
        ..shape()
    };
    a.write(DATA, b"xy");
    a.write(TRANSFERS, &moving(source, ALL).encode());
    let input = args(&mut a, left, (record, FOREVER));
    c.check("full queue takes precedence over a full call table")
        .equals(a.call(syscall::CHANNEL_CALL, input), Err(BUSY));
    for _ in 0..QUEUE_MESSAGES {
        request(&mut b, right);
    }

    let (transit, inbox) = pair(&mut b, 1, 1);
    send(&mut b, transit, b"", &[copying(right, WRITE)]).expect("queue the destination");
    c.check("request cycle refusal takes precedence over a full call table")
        .equals(
            a.call(syscall::CHANNEL_CALL, input),
            Err(AxiomError::TransferBlocked),
        );
    receive(&mut b, inbox, 0, 1).expect("take destination out of the queue");

    process::refuse_handle_growth(a.process(), true);
    while a.duplicate(left, WRITE).is_ok() {}
    let passed = args(&mut a, left, (record, 0));
    c.check("full call table takes precedence over no reply slots and a passed deadline")
        .equals(
            [input, passed].map(|input| a.call(syscall::CHANNEL_CALL, input)),
            [Err(AxiomError::TooManyCalls); 2],
        );
    send(&mut b, right, &oldest, &[]).expect("retire one abandoned ID");
    c.check("a moved source slot cannot be used for a reply, also after the deadline")
        .equals(
            [input, passed].map(|input| a.call(syscall::CHANNEL_CALL, input)),
            [Err(AxiomError::OutOfMemory); 2],
        );
    c.check("a refusal retains the moved source and queues no request")
        .equals(
            (query(&mut a, source).is_ok(), receive(&mut b, right, 32, 1)),
            (true, Err(BUSY)),
        );
}

/// The page of the request arrives, but only after the deadline.
fn late_request_page(c: &mut Checks) {
    let (mut a, left, mut b, right) = fixture();
    let space = a.space();
    let call = |a: &mut Proxy| {
        a.write(DATA, b"xy");
        space.change(DATA, PageChange::Leave);
        let input = args(a, left, (shape(), deadline_in(FAR)));
        a.post(syscall::CHANNEL_CALL, input);
        park(a, Block::Page);
        let ThreadState::Blocked(Block::PageUntil(deadline)) = scheduler::state(a.slot()) else {
            panic!("the wait for the request has a deadline");
        };
        space.arrive_at_deadline(DATA, deadline);
        complete(a)
    };

    c.check("a request page that arrives after the deadline does not save the call")
        .equals(
            (call(&mut a), receive(&mut b, right, 32, 0)),
            (Err(TIMED_OUT), Err(BUSY)),
        );
    let held = objects::with_objects(|_, _| {
        ipc::Payload::allocate(IpcPayer, ipc::PAYLOAD_LIMIT - 16).expect("fill shared allowance")
    });
    c.check("a failed allocation takes precedence over that deadline")
        .equals(call(&mut a), Err(AxiomError::OutOfMemory));
    drop(held);
}

/// The queue fills while a send waits for the end of its message. Its first two
/// bytes are there, so the round gets to the queue before the refused page.
fn refused_body(c: &mut Checks) {
    let (mut a, left, mut b, right) = fixture();
    abandoned((&mut a, left), (&mut b, right));
    let split = DATA + user::PAGE_SIZE - 2;
    b.write(split, b"normal");
    let mut sibling = b.sibling();
    let space = b.space();
    space.change(DATA + user::PAGE_SIZE, PageChange::Leave);
    b.post(syscall::CHANNEL_SEND, [raw(right), split, 6, 0, 0]);
    park(&b, Block::Page);
    for _ in 0..QUEUE_MESSAGES {
        let args = [raw(right), split, 2, 0, 0];
        sibling
            .call(syscall::CHANNEL_SEND, args)
            .expect("fill the queue");
    }
    space.refuse();
    c.check("a full queue takes precedence over a refused page behind the prefix")
        .equals(complete(&mut b), Err(BUSY));
    space.change(DATA + user::PAGE_SIZE, PageChange::Arrive);

    for _ in 0..QUEUE_MESSAGES {
        request(&mut a, left);
    }
    b.write(split, b"normal");
    let change = space.begin_protect(
        (DATA + user::PAGE_SIZE, user::PAGE_SIZE),
        abi::memory::Permissions::READ,
    );
    b.post(syscall::CHANNEL_SEND, [raw(right), split, 6, 0, 0]);
    park(&b, Block::Page);
    let early = receive(&mut a, left, 32, 0);
    change
        .complete(|| ())
        .expect("protect the end of the message");
    c.check("an unfinished change behind the prefix delays the message")
        .equals(
            (early, complete(&mut b), request(&mut a, left)),
            (Err(BUSY), Ok(0), b"normal".to_vec()),
        );
}

fn changing_output(c: &mut Checks) {
    let (mut a, left, mut b, right) = fixture();
    let change = a
        .space()
        .begin_protect((OUTPUT, user::PAGE_SIZE), abi::memory::Permissions::READ);
    post(&mut a, left, FOREVER);
    park(&a, Block::Page);
    c.check("an unfinished reply mapping change delays request commit")
        .equals(receive(&mut b, right, 32, 0), Err(BUSY));
    change.complete(|| ()).expect("protect reply output");
    c.check("request checks completed reply mapping permissions")
        .equals(complete(&mut a), Err(INVALID));
}

fn large_and_full(c: &mut Checks) {
    let (mut a, left, mut b, right) = fixture();
    let console = objects::boot_handles().expect("boot").console;
    let source = process::delegate_into(a.process(), console, READ | COPY).expect("grant console");
    let extra = process::delegate_into(b.process(), console, READ | COPY).expect("grant console");
    for _ in 0..QUEUE_MESSAGES {
        send(&mut b, right, b"ordinary", &[]).expect("full caller queue");
    }

    let record = CallRequest {
        request_length: 8192,
        request_count: 7,
        reply_bytes: DATA,
        reply_capacity: 8192,
        reply_count: 8,
        ..shape()
    };
    let mut input = alloc::vec![0x7b; 8192];
    input[..2].copy_from_slice(b"xy");
    a.write(DATA, &input);
    for offset in 0..7 {
        let copy = a.duplicate(source, READ | COPY).expect("copy console");
        a.write(
            TRANSFERS + offset * 16,
            &moving(copy, READ | abi::Rights::TRANSFER).encode(),
        );
    }
    // The caller has one endpoint and seven source handles when it
    // reserves the other eight slots.
    a.close(source).expect("free the eighth reply slot");
    let args = args(&mut a, left, (record, FOREVER));
    a.post(syscall::CHANNEL_CALL, args);
    park(&a, Block::Message { deadline: FOREVER });
    let (wire, grants, _) = receive(&mut b, right, 8192, 8).expect("large request");
    input[..2].copy_from_slice(&0x8000_u16.to_le_bytes());
    c.check("first request puts the first kernel ID in the queued copy")
        .equals(wire.as_slice(), input.as_slice());

    let mut reply = alloc::vec![0x5a; 8192];
    reply[..2].copy_from_slice(&wire[..2]);
    let moves: Vec<_> = grants
        .iter()
        .map(|grant| moving(handle(grant.handle), READ))
        .chain(core::iter::once(moving(extra, READ)))
        .collect();
    c.check("a fitting reply bypasses the full caller queue")
        .equals(send(&mut b, right, &reply, &moves), Ok(0));
    c.check("large reply delivers all eight reserved handles")
        .equals(complete(&mut a), Ok(0));
    let mut got = alloc::vec![0; 8192];
    a.read(DATA, &mut got);
    reply[..2].copy_from_slice(b"xy");
    c.check("reply restores the caller's first two bytes")
        .equals(got, reply);
    let mut info = [0; MessageInfo::SIZE];
    a.read(INFO, &mut info);
    c.check("reply records its full length, handle count and sender label")
        .equals(
            (&info[..8], info[8..16].iter().any(|&byte| byte != 0)),
            (&[0, 32, 0, 0, 8, 0, 0, 0][..], true),
        );
    for index in 0..8 {
        let mut entry = [0; 16];
        a.read(PATH_B + index * 16, &mut entry);
        let raw = u64::from_le_bytes(entry[..8].try_into().expect("received handle"));
        let rights = u32::from_le_bytes(entry[12..16].try_into().expect("received rights"));
        assert_eq!(rights, u32::from(READ.bits()), "wire reply rights");
        let info = query(&mut a, handle(raw)).expect("installed reserved handle");
        assert_eq!(info.rights, u32::from(READ.bits()));
        assert_eq!(info.kind, abi::ObjectKind::Console as u32);
    }
    c.pass("every reserved slot holds its granted rights");
    let split = DATA + user::PAGE_SIZE - 2;
    b.write(split, b"normal");
    let space = b.space();
    space.change(DATA + user::PAGE_SIZE, PageChange::Leave);
    b.post(syscall::CHANNEL_SEND, [raw(right), split, 6, 0, 0]);
    c.check("full queue rejects an ordinary message with an absent body")
        .equals(complete(&mut b), Err(BUSY));
    space.change(DATA + user::PAGE_SIZE, PageChange::Arrive);
    for _ in 0..QUEUE_MESSAGES {
        assert_eq!(
            receive(&mut a, left, 32, 0).expect("original queue").0,
            b"ordinary"
        );
    }
    c.pass("reply leaves the full ordinary queue unchanged");
}

fn ordinary_with_calls(c: &mut Checks) {
    let (mut a, left, mut b, right) = fixture();
    let space = b.space();
    for _ in 0..QUEUE_MESSAGES {
        send(&mut b, right, b"queued", &[]).expect("fill caller queue");
    }
    b.write(DATA, b"more");
    space.change(DATA, PageChange::Leave);
    b.post(syscall::CHANNEL_SEND, [raw(right), DATA, 4, 0, 0]);
    c.check("full queue without call history does not need the prefix")
        .equals(complete(&mut b), Err(BUSY));
    space.change(DATA, PageChange::Arrive);

    post(&mut a, left, FOREVER);
    park(&a, Block::Message { deadline: FOREVER });
    let wire = request(&mut b, right);
    b.write(DATA, &wire);
    space.change(DATA, PageChange::Leave);
    b.post(syscall::CHANNEL_SEND, [raw(right), DATA, 2, 0, 0]);
    park(&b, Block::Page);
    space.change(DATA, PageChange::Arrive);
    c.check("full queue with call history waits for a reply prefix")
        .equals((complete(&mut b), complete(&mut a)), (Ok(0), Ok(0)));
    for _ in 0..QUEUE_MESSAGES {
        request(&mut a, left);
    }

    for bytes in [&[][..], &[0xff][..], &[0xff, 0x7f, 0x42, 0x26][..]] {
        send(&mut b, right, bytes, &[]).expect("ordinary send after a call");
        c.check("ordinary bytes survive reply classification")
            .equals(request(&mut a, left).as_slice(), bytes);
    }
}

fn copied_request_endpoint(c: &mut Checks) {
    let (mut a, left, mut b, right) = fixture();
    let (source, reader) = pair(&mut a, 1, 0);
    let mut sibling = a.sibling();
    a.write(DATA, b"xy");
    a.write(TRANSFERS, &copying(source, WRITE).encode());
    let record = CallRequest {
        request_count: 1,
        ..shape()
    };
    let input = args(&mut a, left, (record, FOREVER));
    a.post(syscall::CHANNEL_CALL, input);
    park(&a, Block::Message { deadline: FOREVER });
    close_by(&mut sibling, source);
    let (wire, grants, _) = receive(&mut b, right, 32, 1).expect("request copied a writer");
    c.check("a copied request endpoint survives closing its source")
        .equals(send(&mut b, handle(grants[0].handle), b"x", &[]), Ok(0));
    send(&mut b, right, &wire, &[]).expect("reply");
    c.check("copied request writer still reaches its reader")
        .equals(
            (complete(&mut a), request(&mut a, reader)),
            (Ok(0), b"x".to_vec()),
        );
}

fn cross_writer(a: &mut Proxy, source: Handle, relay: &mut Proxy) -> Handle {
    let (transit, inbox) = connect(a, relay);
    send(a, transit, b"", &[copying(source, WRITE)]).expect("copy relay writer");
    let (_, grants, _) = receive(relay, inbox, 0, 1).expect("relay writer");
    a.close(transit).expect("close transit");
    relay.close(inbox).expect("close inbox");
    handle(grants[0].handle)
}

fn crossing(c: &mut Checks) {
    let (mut a, left, mut b, right) = fixture();
    let (mut relay, _) = current(&[]);
    let from_left = cross_writer(&mut a, left, &mut relay);
    let from_right = cross_writer(&mut b, right, &mut relay);
    post(&mut a, left, FOREVER);
    park(&a, Block::Message { deadline: FOREVER });
    post(&mut b, right, FOREVER);
    park(&b, Block::Message { deadline: FOREVER });
    c.check("crossed requests leave both calls waiting")
        .equals((a.is_done(), b.is_done()), (false, false));

    send(&mut relay, from_right, &[0, 128, 1], &[]).expect("answer first call");
    send(&mut relay, from_left, &[0, 128, 2], &[]).expect("answer second call");
    c.check("both callers get a reply")
        .equals((complete(&mut a), complete(&mut b)), (Ok(0), Ok(0)));
    let mut first = [0; 3];
    let mut second = [0; 3];
    outcome(&mut a, &mut first);
    outcome(&mut b, &mut second);
    c.check("same ID on opposite ends selects two different callers")
        .equals((first, second), (*b"xy\x01", *b"xy\x02"));
    c.check("both crossed requests remain in their peer queues")
        .equals(
            (request(&mut a, left), request(&mut b, right)),
            (alloc::vec![0, 128], alloc::vec![0, 128]),
        );
}

fn drop_reply(
    b: &mut Proxy,
    right: Handle,
    bytes: &[u8],
) -> (Result<u64, AxiomError>, bool, Result<u64, AxiomError>) {
    let (writer, reader) = pair(b, 1, 0);
    let sent = send(b, right, bytes, &[moving(reader, ALL)]);
    let moved = query(b, reader) == Err(AxiomError::InvalidHandle);
    let closed = send(b, writer, b"x", &[]);
    (sent, moved, closed)
}

fn expire(p: &Proxy) {
    edit_call(p, |call| call.deadline = clock::ticks());
    wake(p);
}

fn discard_replies(c: &mut Checks) {
    let (mut a, left, mut b, right) = fixture();
    let (transit, _inbox) = pair(&mut a, 1, 1);
    send(&mut a, transit, b"", &[copying(left, WRITE)])
        .expect("queue a writer of the caller endpoint");
    for _ in 0..QUEUE_MESSAGES {
        send(&mut b, right, b"ordinary", &[]).expect("full caller queue");
    }
    let discarded = (Ok(0), true, Err(AxiomError::PeerClosed));

    post(&mut a, left, FOREVER);
    park(&a, Block::Message { deadline: FOREVER });
    let wire = request(&mut b, right);
    c.check("oversized reply bypasses the full and queued destination")
        .equals(drop_reply(&mut b, right, &wire), discarded);
    c.check("oversized reply ends the call")
        .equals(complete(&mut a), Err(UNKNOWN));
    c.check("oversized reply removes its entry immediately")
        .equals(entry_count(&a, left), 0);
    c.check("second reply with a moved endpoint is discarded")
        .equals(drop_reply(&mut b, right, &wire), discarded);
    c.check("unknown reply with a moved endpoint is discarded")
        .equals(drop_reply(&mut b, right, &[0x7f, 0xff]), discarded);
    post(&mut a, left, FOREVER);
    park(&a, Block::Message { deadline: FOREVER });
    let wire = request(&mut b, right);
    expire(&a);
    c.check("an ended call reports an unknown outcome")
        .equals(complete(&mut a), Err(UNKNOWN));
    c.check("late reply with a moved endpoint is discarded")
        .equals(drop_reply(&mut b, right, &wire), discarded);
    for _ in 0..QUEUE_MESSAGES {
        assert_eq!(
            receive(&mut a, left, 32, 0).expect("queued bytes").0,
            b"ordinary"
        );
    }
    c.check("discarded replies never reach the ordinary queue")
        .equals(receive(&mut a, left, 32, 0), Err(BUSY));
}

fn abandoned((a, left): (&mut Proxy, Handle), (b, right): (&mut Proxy, Handle)) -> Vec<u8> {
    post(a, left, FOREVER);
    park(a, Block::Message { deadline: FOREVER });
    let wire = request(b, right);
    expire(a);
    assert_eq!(complete(a), Err(UNKNOWN));
    wire
}

fn entry_count(p: &Proxy, handle: Handle) -> usize {
    let process = process_id(p);
    objects::with_objects(|arena, _| {
        let process = arena
            .get(process)
            .expect("process")
            .as_process()
            .expect("proxy");
        let (_, _, end) = process
            .lock_handles()
            .handles
            .resolve(handle)
            .expect("channel");
        ipc::endpoint(arena, end)
            .expect("endpoint")
            .with_calls(|ids| ids.map_or(0, |ids| ids.count()))
    })
}

fn free_slots(p: &Proxy) -> usize {
    let id = process_id(p);
    objects::with_objects(|arena, _| {
        arena
            .get(id)
            .expect("process")
            .as_process()
            .expect("proxy")
            .lock_handles()
            .handles
            .free_slots()
    })
}

fn set_next(p: &Proxy, handle: Handle, next: u16) {
    let process = process_id(p);
    objects::with_objects(|arena, _| {
        let process = arena
            .get(process)
            .expect("process")
            .as_process()
            .expect("proxy");
        let (_, _, end) = process
            .lock_handles()
            .handles
            .resolve(handle)
            .expect("channel");
        ipc::endpoint_mut(arena, end)
            .expect("endpoint")
            .with_calls(|ids| ids.expect("call IDs").set_next(next));
    });
}

fn late_does_not_complete_later_call(c: &mut Checks) {
    let (mut a, left, mut b, right) = fixture();
    let old = abandoned((&mut a, left), (&mut b, right));
    post(&mut a, left, FOREVER);
    park(&a, Block::Message { deadline: FOREVER });
    let pending = request(&mut b, right);
    send(&mut b, right, &old, &[]).expect("late reply");
    c.check("a late reply leaves the newer call waiting")
        .equals((a.is_done(), entry_count(&a, left)), (false, 1));
    send(&mut b, right, &pending, &[]).expect("current reply");
    c.check("only the newer reply completes the newer call")
        .equals(complete(&mut a), Ok(0));
    c.check("a late reply with room in the queue leaves it empty")
        .equals(receive(&mut a, left, 32, 0), Err(BUSY));
}

fn wrapped_ids(c: &mut Checks) {
    let (mut a, left, mut b, right) = fixture();
    let first = abandoned((&mut a, left), (&mut b, right));
    set_next(&a, left, u16::MAX);
    let last = abandoned((&mut a, left), (&mut b, right));
    c.check("last ID before wrap is 0xffff")
        .equals(last, [0xff, 0xff].to_vec());
    let after = abandoned((&mut a, left), (&mut b, right));
    c.check("wrap skips an abandoned ID")
        .equals(after, [1, 128].to_vec());
    for _ in 3..16 {
        abandoned((&mut a, left), (&mut b, right));
    }
    post(&mut a, left, FOREVER);
    c.check("sixteen abandoned calls consume every entry")
        .equals(complete(&mut a), Err(AxiomError::TooManyCalls));
    c.check("the seventeenth call has not queued a request")
        .equals(receive(&mut b, right, 32, 0), Err(BUSY));
    send(&mut b, right, &first, &[]).expect("retire the abandoned ID");
    post(&mut a, left, FOREVER);
    park(&a, Block::Message { deadline: FOREVER });
    let wire = request(&mut b, right);
    send(&mut b, right, &wire, &[]).expect("reply");
    c.check("a late reply frees an entry for the next call")
        .equals(complete(&mut a), Ok(0));
}

fn arrival_releases_entry(c: &mut Checks) {
    let (mut a, left, mut b, right) = fixture();
    let (mut next, _) = current(&[]);
    let (transit, inbox) = connect(&mut a, &mut next);
    let mut sibling = a.sibling();
    for _ in 0..15 {
        abandoned((&mut a, left), (&mut b, right));
    }
    let space = a.space();
    space.change(OUTPUT, PageChange::Leave);
    post(&mut a, left, FOREVER);
    park(&a, Block::Message { deadline: FOREVER });
    let wire = request(&mut b, right);
    c.check("one waiting call and fifteen abandoned calls fill the table")
        .equals(entry_count(&a, left), 16);
    send(&mut b, right, &wire, &[]).expect("reply to first caller");
    park(&a, Block::Page);
    move_by(&mut sibling, &mut a, (left, transit));
    let (_, moved, _) = receive(&mut next, inbox, 0, 1).expect("move caller end");
    let left = handle(moved[0].handle);
    post(&mut next, left, FOREVER);
    park(&next, Block::Message { deadline: FOREVER });
    let wire = request(&mut b, right);
    send(&mut b, right, &wire, &[]).expect("reply to next caller");
    c.check("the next call reuses the entry during earlier delivery")
        .equals((complete(&mut next), a.is_done()), (Ok(0), false));
    space.change(OUTPUT, PageChange::Arrive);
    c.check("reusing an entry does not replace the earlier reply")
        .equals(complete(&mut a), Ok(0));
}

fn reply_before_park(c: &mut Checks) {
    // The request record and the commit use two hooks. The third one is between
    // the look for the reply and the park.
    for (round, name) in [
        (2, "a reply directly after the commit is kept"),
        (3, "reply wake between registration and park is kept"),
    ] {
        let (mut a, left, mut b, right) = fixture();
        b.write(DATA, &[0, 128]);
        let responder = process_id(&b);
        super::hooks::arm(round, move || {
            crate::syscall::send_as(responder, [raw(right), DATA, 2, 0, 0]).expect("early reply");
        });
        post(&mut a, left, FOREVER);
        c.check(name).equals(complete(&mut a), Ok(0));
        c.check("the early reply leaves the original request queued")
            .equals(request(&mut b, right), [0, 128].to_vec());
    }
}

fn park_preserves_page_wait(c: &mut Checks) {
    let (mut a, left, mut b, right) = fixture();
    let space = a.space().id;
    super::hooks::arm(2, move || {
        let place = scheduler::current_place();
        scheduler::expect_page(space, FOREVER);
        super::hooks::arm(1, move || {
            scheduler::refuse_page_places(space, &[place]);
            assert!(scheduler::is_page_refused(), "local park erased PageWait");
            scheduler::clear_wake();
        });
    });
    post(&mut a, left, FOREVER);
    park(&a, Block::Message { deadline: FOREVER });
    let wire = request(&mut b, right);
    assert_eq!(send(&mut b, right, &wire, &[]), Ok(0));
    c.check("a call's local wake clear preserves the page wait")
        .equals(complete(&mut a), Ok(0));
}

/// A deadline that has passed ends the call without an effect, and after every
/// other refusal.
fn passed_deadline(c: &mut Checks) {
    let (mut a, left, mut b, right) = fixture();
    let (moved, _peer) = pair(&mut a, 1, 0);
    a.write(DATA, b"xy");
    a.write(TRANSFERS, &moving(moved, ALL).encode());
    let record = CallRequest {
        request_count: 1,
        reply_count: 1,
        ..shape()
    };
    let before = (free_slots(&a), ipc::payload_bytes());
    let input = args(&mut a, left, (record, 0));
    c.check("a deadline of 0 ends a call that could be queued")
        .equals(a.call(syscall::CHANNEL_CALL, input), Err(TIMED_OUT));
    c.check("which queues nothing, moves nothing, and keeps no entry, slot, or charge")
        .equals(
            (
                receive(&mut b, right, 32, 1).map(|_| ()),
                query(&mut a, moved).is_ok(),
                entry_count(&a, left),
                (free_slots(&a), ipc::payload_bytes()),
            ),
            (Err(BUSY), true, 0, before),
        );

    let live = objects::stats().live_objects;
    let (copied, reader) = pair(&mut a, 1, 0);
    a.write(TRANSFERS, &copying(copied, WRITE).encode());
    let result = a.call(syscall::CHANNEL_CALL, input);
    for end in [copied, reader] {
        a.close(end).expect("close the pair");
    }
    c.check("nor does a handle to copy keep a reference")
        .equals(
            (result, objects::stats().live_objects),
            (Err(TIMED_OUT), live),
        );
    a.write(TRANSFERS, &moving(moved, ALL).encode());

    let flagged = CallRequest { flags: 1, ..record };
    let input = args(&mut a, left, (flagged, 0));
    let refused = a.call(syscall::CHANNEL_CALL, input);
    for _ in 0..QUEUE_MESSAGES {
        send(&mut a, left, b"x", &[]).expect("fill the queue");
    }
    let input = args(&mut a, left, (record, 0));
    let full = a.call(syscall::CHANNEL_CALL, input);
    b.close(right).expect("close the peer");
    let closed = a.call(syscall::CHANNEL_CALL, input);
    c.check("a bad request, a full queue, and a closed peer come before the deadline")
        .equals(
            [refused, full, closed],
            [Err(INVALID), Err(BUSY), Err(AxiomError::PeerClosed)],
        );
}

/// Every kind of deadline of a call that nobody answers.
fn every_deadline(c: &mut Checks) {
    let (mut a, left, mut b, right) = fixture();
    a.write(DATA, b"xy");
    let input = args(&mut a, left, (shape(), 0));

    TimedCall {
        caller: &mut a,
        number: syscall::CHANNEL_CALL,
        args: input,
        deadline: 2,
        late: UNKNOWN,
        undo: &mut || {
            request(&mut b, right);
        },
    }
    .check(c);
    let wire = request(&mut b, right);
    send(&mut b, right, &wire, &[]).expect("reply");
    c.check("a reply still ends the call")
        .equals(complete(&mut a), Ok(0));
}

fn deadlines(c: &mut Checks) {
    let (mut a, left, mut b, right) = fixture();
    let space = a.space();
    let page = (RECORD / user::PAGE_SIZE) * user::PAGE_SIZE;
    a.write(DATA, b"xy");
    let args = args(&mut a, left, (shape(), deadline_in(12)));
    space.change(page, PageChange::Leave);
    c.check("deadline can end a call before the request record arrives")
        .equals(a.call(syscall::CHANNEL_CALL, args), Err(TIMED_OUT));
    space.change(page, PageChange::Arrive);
    c.check("pre-request deadline leaves the peer queue empty")
        .equals(receive(&mut b, right, 32, 0), Err(BUSY));
    for (name, offset, expected) in [
        ("a reply just before its deadline wins", -1_i64, Ok(0)),
        ("a reply at its deadline is late", 0, Err(UNKNOWN)),
        ("a reply after its deadline is late", 1, Err(UNKNOWN)),
    ] {
        post(&mut a, left, deadline_in(FAR));
        park(&a, Block::Message { deadline: FOREVER });
        let wire = request(&mut b, right);
        edit_call(&a, |call| {
            calls::next_arrival_at(
                call.deadline
                    .checked_add_signed(offset)
                    .expect("fixture deadline"),
            );
        });
        if offset < 0 {
            let process = process_id(&a);
            super::hooks::arm(1, move || {
                objects::with_objects(|arena, _| {
                    let thread = only_thread(arena, process);
                    // The caller may have finished on another CPU.
                    let owner = process::process_ref(arena, process).expect("proxy");
                    let state = owner.lock_handles();
                    if let Some(call) = state.local.active_call(thread) {
                        call.lock().deadline = clock::ticks();
                    }
                });
            });
        }
        send(&mut b, right, &wire, &[]).expect("send at selected tick");
        c.check(name).equals(complete(&mut a), expected);
    }
    post(&mut a, left, FOREVER);
    park(&a, Block::Message { deadline: FOREVER });
    request(&mut b, right);
    edit_call(&a, |call| call.deadline = clock::ticks() + 20);
    // The waiter must re-register with the test's newly selected deadline.
    wake(&a);
    c.check("a real deadline wakes a call without a reply")
        .equals(complete(&mut a), Err(UNKNOWN));
}

fn reply_crosses_deadline(c: &mut Checks) {
    let (mut a, left, mut b, right) = fixture();
    post(&mut a, left, FOREVER);
    park(&a, Block::Message { deadline: FOREVER });
    let wire = request(&mut b, right);
    edit_call(&a, |call| {
        call.deadline = clock::ticks();
        calls::next_arrival_at(call.deadline - 1);
    });
    c.check("a reply that crosses its deadline during the copy fails")
        .equals(
            (send(&mut b, right, &wire, &[]), complete(&mut a)),
            (Ok(0), Err(UNKNOWN)),
        );
}

fn delivery_after_deadline(c: &mut Checks) {
    let (mut a, left, mut b, right) = fixture();
    let space = a.space();
    space.change(OUTPUT, PageChange::Leave);
    post(&mut a, left, deadline_in(FAR));
    park(&a, Block::Message { deadline: FOREVER });
    let wire = request(&mut b, right);
    send(&mut b, right, &wire, &[]).expect("reply before the deadline");
    park(&a, Block::Page);

    let mut deadline = 0;
    edit_call(&a, |call| deadline = call.deadline);
    objects::with_objects(|arena, _| {
        address_space::change_user_page(arena, (space.id, OUTPUT), PageChange::Arrive)
            .expect("the reply page arrives");
        assert!(
            clock::ticks() < deadline,
            "page must arrive before the deadline"
        );
        clock::advance_to(deadline);
    });
    space.wake();
    c.check("a supplied reply page wins when the caller runs after its deadline")
        .equals(complete(&mut a), Ok(0));
}

fn lost_peer(c: &mut Checks) {
    let (mut a, left, mut b, right) = fixture();
    let writer = b.duplicate(right, WRITE).expect("leave writer alive");
    post(&mut a, left, FOREVER);
    park(&a, Block::Message { deadline: FOREVER });
    b.close(right).expect("lose peer reader");
    c.check("losing the peer reader wakes the call")
        .equals(complete(&mut a), Err(UNKNOWN));
    b.close(writer).expect("close remaining writer");

    let (mut a, left, mut b, right) = fixture();
    let (mut relay, _) = current(&[]);
    let (transport, inbox) = connect(&mut b, &mut relay);
    send(&mut b, transport, b"", &[copying(right, WRITE)]).expect("queue a service writer");
    let (transit, _reader) = pair(&mut b, 1, 1);
    send(&mut b, transit, b"", &[moving(right, READ)]).expect("queue the service reader");
    post(&mut a, left, FOREVER);
    park(&a, Block::Message { deadline: FOREVER });
    c.check("a writer in a queue keeps a call waiting")
        .equals(a.is_done(), false);
    relay.close(inbox).expect("drop the last service writer");
    c.check("discarding the last queued service writer wakes the caller")
        .equals(complete(&mut a), Err(UNKNOWN));
    drop(b);

    let (mut a, left, b, _right) = fixture();
    post(&mut a, left, FOREVER);
    park(&a, Block::Message { deadline: FOREVER });
    drop(b);
    c.check("ending the service wakes a caller with no reply")
        .equals(complete(&mut a), Err(UNKNOWN));
    post(&mut a, left, FOREVER);
    c.check("a new call after the service ends detects peer closure")
        .equals(complete(&mut a), Err(AxiomError::PeerClosed));

    let (mut a, left, mut b, right) = fixture();
    let (transit, _inbox) = pair(&mut b, 1, 1);
    post(&mut a, left, FOREVER);
    park(&a, Block::Message { deadline: FOREVER });
    send(&mut b, transit, b"", &[moving(right, READ)]).expect("lose peer writer but keep reader");
    c.check("losing the peer's last writer wakes the call")
        .equals(complete(&mut a), Err(UNKNOWN));
    post(&mut a, left, FOREVER);
    c.check("a new call needs a peer writer even when its reader remains")
        .equals(complete(&mut a), Err(AxiomError::PeerClosed));
}

/// Another thread of the process moves `end` into `transit`.
fn move_by(sibling: &mut Sibling, a: &mut Proxy, (end, transit): (Handle, Handle)) {
    a.write(TRANSFERS, &moving(end, ALL).encode());
    let args = [raw(transit), DATA, 0, TRANSFERS, 1];
    sibling
        .call(syscall::CHANNEL_SEND, args)
        .expect("move by another thread");
}

/// Another thread of the process closes `handle`.
fn close_by(sibling: &mut Sibling, handle: Handle) {
    sibling
        .call(syscall::CLOSE, [raw(handle), 0, 0, 0, 0])
        .expect("close by another thread");
}

/// The same without a turn, so the waiting call has not run since.
fn move_from_waiter(a: &mut Proxy, (end, transit): (Handle, Handle)) {
    a.write(TRANSFERS, &moving(end, ALL).encode());
    crate::syscall::send_as(process_id(a), [raw(transit), DATA, 0, TRANSFERS, 1])
        .expect("move as a sibling");
}

fn lost_caller_handle(c: &mut Checks) {
    let (mut a, left, _b, _right) = fixture();
    let mut sibling = a.sibling();
    post(&mut a, left, FOREVER);
    park(&a, Block::Message { deadline: FOREVER });
    close_by(&mut sibling, left);
    c.check("closing the caller handle wakes the call")
        .equals(complete(&mut a), Err(UNKNOWN));

    let (mut a, left, mut b, right) = fixture();
    let (transit, inbox) = pair(&mut a, 1, 1);
    let mut sibling = a.sibling();
    post(&mut a, left, FOREVER);
    park(&a, Block::Message { deadline: FOREVER });
    let wire = request(&mut b, right);
    move_by(&mut sibling, &mut a, (left, transit));
    c.check("moving the caller handle wakes the call")
        .equals(complete(&mut a), Err(UNKNOWN));
    let (_, received, _) = receive(&mut a, inbox, 0, 1).expect("receive moved caller endpoint");
    send(&mut b, right, &wire, &[]).expect("late reply after endpoint moved");
    c.check("abandoned entries stay with the moved endpoint")
        .equals(
            receive(&mut a, handle(received[0].handle), 32, 0),
            Err(BUSY),
        );
}

fn send_reply_before_caller(b: &mut Proxy, right: Handle, wire: &[u8]) -> Result<u64, AxiomError> {
    b.write(DATA, wire);
    let args = [raw(right), DATA, wire.len() as u64, 0, 0];
    from_sibling(crate::syscall::send_as(process_id(b), args))
}

fn arrival_after_loss(c: &mut Checks) {
    let (mut a, left, mut b, right) = fixture();
    let duplicate = a
        .duplicate(left, WRITE)
        .expect("another handle to the caller end");
    post(&mut a, left, FOREVER);
    park(&a, Block::Message { deadline: FOREVER });
    let wire = request(&mut b, right);
    crate::syscall::close_handle(process_id(&a), raw(duplicate)).expect("close only the duplicate");
    let sent = send_reply_before_caller(&mut b, right, &wire);
    c.check("closing a duplicate leaves the call's reply right")
        .equals((sent, complete(&mut a)), (Ok(0), Ok(0)));
    drop((a, b));

    let (mut a, left, mut b, right) = fixture();
    let writer = b
        .duplicate(right, WRITE)
        .expect("leave service writer alive");
    post(&mut a, left, FOREVER);
    park(&a, Block::Message { deadline: FOREVER });
    let wire = request(&mut b, right);
    crate::syscall::close_handle(process_id(&b), raw(right)).expect("lose the peer reader");
    let sent = send_reply_before_caller(&mut b, writer, &wire);
    c.check("a reply after peer reader loss cannot arrive")
        .equals((sent, complete(&mut a)), (Ok(0), Err(UNKNOWN)));
    drop((a, b));

    let (mut a, left, mut b, right) = fixture();
    post(&mut a, left, FOREVER);
    park(&a, Block::Message { deadline: FOREVER });
    let wire = request(&mut b, right);
    crate::syscall::close_handle(process_id(&a), raw(left)).expect("close caller");
    let sent = send_reply_before_caller(&mut b, right, &wire);
    c.check("a reply after closing the caller handle sees no reader")
        .equals(
            (sent, complete(&mut a)),
            (Err(AxiomError::PeerClosed), Err(UNKNOWN)),
        );
    drop((a, b));

    let (mut a, left, mut b, right) = fixture();
    let (transit, _inbox) = pair(&mut a, 1, 1);
    post(&mut a, left, FOREVER);
    park(&a, Block::Message { deadline: FOREVER });
    let wire = request(&mut b, right);
    move_from_waiter(&mut a, (left, transit));
    let root = objects::boot_handles().expect("boot handles").root;
    let reused = (0..=left.index())
        .map(|_| process::delegate_into(a.process(), root, READ).expect("fill a free slot"))
        .find(|handle| handle.index() == left.index())
        .expect("reuse the moved reader's slot");
    c.check("the moved reader's slot now holds a new handle")
        .equals(reused == left, false);
    let sent = send_reply_before_caller(&mut b, right, &wire);
    c.check("keeping the reader in transit and reusing its old slot cannot admit a reply")
        .equals((sent, complete(&mut a)), (Ok(0), Err(UNKNOWN)));
    drop((a, b));

    let (mut a, left, mut b, right) = fixture();
    let (transit, _inbox) = pair(&mut a, 1, 1);
    let mut sibling = a.sibling();
    post(&mut a, left, FOREVER);
    park(&a, Block::Message { deadline: FOREVER });
    let input = args(&mut a, left, (shape(), FOREVER));
    sibling.post(syscall::CHANNEL_CALL, input);
    until("the sibling waits for its reply", || {
        matches!(
            scheduler::state(sibling.slot),
            ThreadState::Blocked(Block::Message { .. })
        )
    });
    let wires = [request(&mut b, right), request(&mut b, right)];
    move_from_waiter(&mut a, (left, transit));
    let sent = wires.map(|wire| send_reply_before_caller(&mut b, right, &wire));
    until("the move wakes both calls", || {
        a.is_done() && sibling.is_done()
    });
    c.check("moving the handle revokes the calls of both threads on it")
        .equals(
            (sent, a.finish(), sibling.finish()),
            ([Ok(0), Ok(0)], Err(UNKNOWN), Err(UNKNOWN)),
        );
}

fn caller_still_reads(c: &mut Checks) {
    let (mut a, left, mut b, right) = fixture();
    post(&mut a, left, FOREVER);
    park(&a, Block::Message { deadline: FOREVER });
    let wire = request(&mut b, right);
    let id = process_id(&a);
    objects::with_objects(|arena, _| {
        // Simulate the post-replacement state in one hold. There is no
        // public handle_replace yet. The table keeps the endpoint reference.
        let thread = only_thread(arena, id);
        process::with_handle_state(arena, id, |arena, state| {
            let (_, _, end) = state.handles.resolve(left)?;
            let endpoint = ipc::endpoint(arena, end).expect("caller endpoint");
            let peer = endpoint.peer();
            let owner = endpoint.pair_owner().expect("native end");
            let mut pair = owner.lock();
            state.handles.close(arena, left)?;
            let source = state.handles.insert(
                handle_table::Access::new(abi::ObjectKind::Channel, READ),
                end,
            )?;
            assert!(pair.lose_rights((end, peer), (WRITE, None)).is_none());
            calls::replace_test_handle(&mut state.local, (thread, source), &pair);
            drop(pair);
            ipc::tell_loss(arena, end, WRITE);
            Ok::<_, AxiomError>(())
        })
        .expect("keep the caller's reader");
    });
    wake(&a);
    scheduler::kernel_yield();
    c.check("a waiting call keeps its reply right when the caller keeps READ")
        .equals(a.is_done(), false);
    send(&mut b, right, &wire, &[]).expect("answer to the read-only caller");
    c.check("a caller with READ can still receive the reply")
        .equals(complete(&mut a), Ok(0));
}

fn delivery(c: &mut Checks) {
    let (mut a, left, mut b, right) = fixture();
    let space = a.space();
    let (transit, inbox) = pair(&mut a, 1, 1);
    let mut sibling = a.sibling();
    space.change(OUTPUT, PageChange::Leave);
    post(&mut a, left, FOREVER);
    park(&a, Block::Message { deadline: FOREVER });
    let wire = request(&mut b, right);
    send(&mut b, right, &wire, &[]).expect("reply");
    park(&a, Block::Page);
    move_by(&mut sibling, &mut a, (left, transit));
    let sender = process_id(&b);
    let label = objects::with_objects(|arena, _| {
        arena
            .get(sender)
            .expect("sender")
            .as_process()
            .expect("process")
            .label
    });
    drop(b);
    space.change(OUTPUT, PageChange::Arrive);
    c.check("arrived reply survives a moved caller endpoint and an ended sender")
        .equals(complete(&mut a), Ok(0));
    let mut data = [0; 2];
    let (_, sender_label) = outcome(&mut a, &mut data);
    c.check("delivery keeps the exited sender's label and original request ID")
        .equals((data, sender_label), (*b"xy", label));
    receive(&mut a, inbox, 0, 1).expect("receive moved reader");

    let (mut a, left, mut b, right) = fixture();
    let mut sibling = a.sibling();
    let space = a.space();
    space.change(OUTPUT, PageChange::Leave);
    post(&mut a, left, FOREVER);
    park(&a, Block::Message { deadline: FOREVER });
    let wire = request(&mut b, right);
    send(&mut b, right, &wire, &[]).expect("reply");
    park(&a, Block::Page);
    close_by(&mut sibling, left);
    space.change(OUTPUT, PageChange::Arrive);
    c.check("closing the caller's handle after arrival preserves the reply")
        .equals(complete(&mut a), Ok(0));

    for mode in [0, 1, 2, 3] {
        let (mut a, left, mut b, right) = fixture();
        let space = a.space();
        space.change(OUTPUT, PageChange::Leave);
        let deadline = if mode == 3 { deadline_in(FAR) } else { FOREVER };
        let slots = free_slots(&a);
        a.write(DATA, b"xy");
        let record = CallRequest {
            reply_count: 1,
            ..shape()
        };
        let input = args(&mut a, left, (record, deadline));
        a.post(syscall::CHANNEL_CALL, input);
        park(&a, Block::Message { deadline: FOREVER });
        let wire = request(&mut b, right);
        send(&mut b, right, &wire, &[]).expect("reply");
        park(&a, Block::Page);
        match mode {
            0 => space.refuse(),
            1 => space.unmap(OUTPUT),
            2 => {
                // The page comes too late for a wait that was refused.
                space.refuse();
                space.change(OUTPUT, PageChange::Arrive);
            }
            _ => edit_call(&a, |call| clock::advance_to(call.deadline)),
        }
        c.check("failed reply delivery reports only OutcomeUnknown")
            .equals(complete(&mut a), Err(UNKNOWN));
        c.check("failed delivery returns the reply's payload charge and slot")
            .equals((ipc::payload_bytes(), free_slots(&a)), (0, slots));
    }
}

fn reused_caller_place(c: &mut Checks) {
    let mut old: Option<scheduler::ThreadPlace> = None;
    let baseline = ipc::payload_bytes();
    for pass in 0..2 {
        let (mut a, left, mut b, right) = fixture();
        let id = process_id(&a);
        let place = objects::with_objects(|arena, _| {
            process::thread_ref(arena, only_thread(arena, id))
                .expect("caller")
                .place
        });
        post(&mut a, left, FOREVER);
        park(&a, Block::Message { deadline: FOREVER });
        let wire = request(&mut b, right);
        if let Some(old) = old {
            assert_eq!(place.index(), old.index(), "the caller slot is reused");
            assert_ne!(place.generation(), old.generation());
            scheduler::wake_place(old);
            assert!(
                !scheduler::is_woken(place),
                "a stale wake reached a reused caller"
            );
        }
        if pass == 0 {
            a.space().unmap(OUTPUT);
        }
        assert_eq!(send(&mut b, right, &wire, &[]), Ok(0));
        let expected = if pass == 0 { Err(UNKNOWN) } else { Ok(0) };
        c.check("reply to an unmapped output or a reused caller frees its charge")
            .equals(
                (complete(&mut a), ipc::payload_bytes()),
                (expected, baseline),
            );
        old = Some(place);
    }
}

/// In how many places the endpoint behind `handle` is queued, and how many
/// endpoints its own queue and reply hold.
fn graph(p: &Proxy, handle: Handle) -> (u32, u32) {
    let process = process_id(p);
    objects::with_objects(|arena, _| {
        let process = arena.get(process).expect("process");
        let handles = &process.as_process().expect("proxy").lock_handles().handles;
        let (_, _, end) = handles.resolve(handle).expect("channel");
        let end = ipc::endpoint(arena, end).expect("endpoint");
        (end.queued_in(), end.holds())
    })
}

fn delivery_endpoint_counts(c: &mut Checks) {
    let (mut a, left, mut b, right) = fixture();
    let (towards, carried) = pair(&mut b, 1, 1);
    let spare = b
        .duplicate(carried, WRITE | COPY)
        .expect("writer on the carried endpoint");
    let (_, nested) = pair(&mut b, 1, 1);
    let (transport, inbox) = connect(&mut a, &mut b);
    send(&mut a, transport, b"", &[copying(left, WRITE | COPY)]).expect("share caller writer");
    let (_, grants, _) = receive(&mut b, inbox, 0, 1).expect("get caller writer");
    let caller_writer = handle(grants[0].handle);
    let (stash, held) = pair(&mut b, 1, 1);
    let mut sibling = a.sibling();
    let record = CallRequest {
        reply_count: 1,
        ..shape()
    };
    a.write(DATA, b"xy");
    let input = args(&mut a, left, (record, FOREVER));
    let space = a.space();
    space.change(OUTPUT, PageChange::Leave);
    a.post(syscall::CHANNEL_CALL, input);
    park(&a, Block::Message { deadline: FOREVER });
    let wire = request(&mut b, right);
    send(&mut b, right, &wire, &[moving(spare, WRITE)]).expect("reply with endpoint");
    park(&a, Block::Page);
    // The queue goes with the reader. The reply that waits does not. The message
    // has an endpoint of its own, so each count has one source.
    let (plain, _) = pair(&mut b, 1, 0);
    send(&mut b, right, b"ordinary", &[copying(plain, WRITE)]).expect("queue a message");
    let counts = |b: &Proxy| {
        let [message, reply, caller] = [plain, carried, caller_writer].map(|end| graph(b, end));
        (message.0, reply.0, caller.1)
    };
    let before = counts(&b);
    close_by(&mut sibling, left);
    c.check("closing the caller reader drops the queued message and not the reply")
        .equals((before, counts(&b)), ((1, 1, 2), (0, 1, 1)));

    c.check("closing the caller reader preserves the arrived reply's held count")
        .equals(
            send(&mut b, stash, b"", &[copying(caller_writer, WRITE)]),
            Err(AxiomError::TransferBlocked),
        );
    c.check("a pending reply keeps the carried endpoint counted as queued")
        .equals(
            send(&mut b, towards, b"", &[moving(nested, ALL)]),
            Err(AxiomError::TransferBlocked),
        );
    space.refuse();
    c.check("discarding the reply removes both endpoint counts")
        .equals(
            (
                complete(&mut a),
                send(&mut b, stash, b"", &[copying(caller_writer, WRITE)]),
                send(&mut b, towards, b"", &[moving(nested, ALL)]),
            ),
            (Err(UNKNOWN), Ok(0), Ok(0)),
        );
    receive(&mut b, held, 0, 1).expect("caller endpoint was queued");
    receive(&mut b, carried, 0, 1).expect("nested endpoint was queued");

    // Arrival followed by a successful copy must clear the same graph counts.
    let (mut a, left, mut b, right) = fixture();
    let mut sibling = a.sibling();
    let (towards, carried) = pair(&mut b, 1, 1);
    let (_, nested) = pair(&mut b, 1, 1);
    a.write(DATA, b"xy");
    let input = args(&mut a, left, (record, FOREVER));
    let space = a.space();
    space.change(OUTPUT, PageChange::Leave);
    a.post(syscall::CHANNEL_CALL, input);
    park(&a, Block::Message { deadline: FOREVER });
    let wire = request(&mut b, right);
    send(&mut b, right, &wire, &[copying(carried, WRITE)]).expect("reply with endpoint");
    park(&a, Block::Page);
    close_by(&mut sibling, left);
    space.change(OUTPUT, PageChange::Arrive);
    c.check("after caller close, delivery releases the endpoint's queued count")
        .equals(
            (
                complete(&mut a),
                send(&mut b, towards, b"", &[moving(nested, ALL)]),
            ),
            (Ok(0), Ok(0)),
        );
}

fn caller_end(c: &mut Checks) {
    let (mut a, left, mut b, right) = fixture();
    post(&mut a, left, FOREVER);
    park(&a, Block::Message { deadline: FOREVER });
    let wire = request(&mut b, right);
    c.check("pending call charges its reply reservation")
        .equals(ipc::payload_bytes(), REPLY as usize);
    drop(a);
    c.check("ending a caller first frees its reservation and closes its reader")
        .equals(
            (ipc::payload_bytes(), send(&mut b, right, &wire, &[])),
            (0, Err(AxiomError::PeerClosed)),
        );

    let (mut a, left, mut b, right) = fixture();
    let space = a.space();
    space.change(OUTPUT, PageChange::Leave);
    let record = CallRequest {
        reply_count: 1,
        ..shape()
    };
    a.write(DATA, b"xy");
    let input = args(&mut a, left, (record, FOREVER));
    a.post(syscall::CHANNEL_CALL, input);
    park(&a, Block::Message { deadline: FOREVER });
    let wire = request(&mut b, right);
    let (writer, reader) = pair(&mut b, 1, 0);
    send(&mut b, right, &wire, &[moving(reader, ALL)]).expect("reply carrying reader");
    park(&a, Block::Page);
    drop(a);
    c.check("ending a caller after arrival closes the undelivered reader")
        .equals(send(&mut b, writer, b"x", &[]), Err(AxiomError::PeerClosed));
    c.check("ending a caller after arrival returns its reply charge")
        .equals(ipc::payload_bytes(), 0);
}

fn fitting_reply_and_moved_service(c: &mut Checks) {
    let (mut a, left, mut b, right) = fixture();
    let (mut service, _) = current(&[]);
    let (transit, inbox) = connect(&mut b, &mut service);
    let (carry, carried) = connect(&mut a, &mut service);
    send(&mut a, carry, b"", &[copying(left, WRITE)]).expect("caller endpoint is queued");
    let record = CallRequest {
        reply_count: 1,
        ..shape()
    };
    a.write(DATA, b"xy");
    a.space().change(OUTPUT, PageChange::Leave);
    let input = args(&mut a, left, (record, FOREVER));
    a.post(syscall::CHANNEL_CALL, input);
    park(&a, Block::Message { deadline: FOREVER });
    send(&mut b, transit, b"", &[moving(right, ALL)]).expect("move service end");
    let (_, taken, _) = receive(&mut service, inbox, 0, 1).expect("get service end");
    let right = handle(taken[0].handle);
    let wire = request(&mut service, right);
    c.check("call waits while its service end moves")
        .equals(a.is_done(), false);

    let (writer, reader) = pair(&mut service, 1, 1);
    c.check("fitting endpoint reply obeys the cycle rule")
        .equals(
            send(&mut service, right, &wire, &[moving(reader, ALL)]),
            Err(AxiomError::TransferBlocked),
        );
    c.check("cycle refusal keeps the source and call entry")
        .equals(
            (query(&mut service, reader).is_ok(), entry_count(&a, left)),
            (true, 1),
        );
    receive(&mut service, carried, 0, 1).expect("caller end leaves its queue");
    c.check("new holder can retry the original fitting reply")
        .equals(
            send(&mut service, right, &wire, &[moving(reader, ALL)]),
            Ok(0),
        );
    park(&a, Block::Page);
    c.check("reply arrival removes its entry before delivery")
        .equals(entry_count(&a, left), 0);
    assert_recount(PrivateBacking::default());

    let (_, nested) = pair(&mut service, 1, 1);
    c.check("a reply's endpoint counts as queued until delivery")
        .equals(
            send(&mut service, writer, b"", &[moving(nested, ALL)]),
            Err(AxiomError::TransferBlocked),
        );
    a.space().change(OUTPUT, PageChange::Arrive);
    c.check("fitting reply delivers after its page arrives")
        .equals(complete(&mut a), Ok(0));
    c.check("delivery clears the reply endpoint's incoming count")
        .equals(
            send(&mut service, writer, b"", &[moving(nested, ALL)]),
            Ok(0),
        );
}

fn reservations(c: &mut Checks) {
    let (mut a, left, mut b, right) = fixture();
    let console = objects::boot_handles().expect("boot").console;
    let source = process::delegate_into(a.process(), console, READ | COPY).expect("grant console");
    let before = free_slots(&a);
    let record = CallRequest {
        request_count: 1,
        reply_count: 8,
        ..shape()
    };
    a.write(DATA, b"xy");
    a.write(TRANSFERS, &moving(source, READ).encode());
    let input = args(&mut a, left, (record, FOREVER));
    a.post(syscall::CHANNEL_CALL, input);
    park(&a, Block::Message { deadline: FOREVER });
    c.check("a waiting call holds eight unavailable reply slots")
        .equals(free_slots(&a), before + 1 - 8);
    let (wire, grants, _) = receive(&mut b, right, 32, 1).expect("request with a moved grant");
    c.check("the queued request owns the moved handle")
        .equals(grants.len(), 1);
    expire(&a);
    c.check("a timed-out request reports OutcomeUnknown")
        .equals(complete(&mut a), Err(UNKNOWN));
    c.check("an unknown outcome does not restore moved handles")
        .equals(query(&mut a, source), Err(AxiomError::InvalidHandle));
    c.check("failure gives all reply slots and the unused payload charge back")
        .equals((free_slots(&a), ipc::payload_bytes()), (before + 1, 0));
    send(&mut b, right, &wire, &[]).expect("retire entry");

    let before = free_slots(&a);
    let record = CallRequest {
        reply_count: 8,
        ..shape()
    };
    let input = args(&mut a, left, (record, FOREVER));
    a.post(syscall::CHANNEL_CALL, input);
    park(&a, Block::Message { deadline: FOREVER });
    let wire = request(&mut b, right);
    send(&mut b, right, &wire, &[]).expect("reply with no handles");
    c.check("successful empty-handle reply releases every reserved slot")
        .equals((complete(&mut a), free_slots(&a)), (Ok(0), before));

    let input = args(&mut a, left, (record, FOREVER));
    a.post(syscall::CHANNEL_CALL, input);
    park(&a, Block::Message { deadline: FOREVER });
    let wire = request(&mut b, right);
    let mut oversized = [0; REPLY as usize + 1];
    oversized[..2].copy_from_slice(&wire);
    send(&mut b, right, &oversized, &[]).expect("discard oversized payload");
    c.check("oversized bytes release all reply slots and their charge")
        .equals(
            (complete(&mut a), free_slots(&a), ipc::payload_bytes()),
            (Err(UNKNOWN), before, 0),
        );

    let held = objects::with_objects(|_, _| {
        ipc::Payload::allocate(IpcPayer, ipc::PAYLOAD_LIMIT - 16).expect("fill shared allowance")
    });
    let input = args(&mut a, left, (shape(), FOREVER));
    c.check("a reply reservation is charged before committing its request")
        .equals(
            a.call(syscall::CHANNEL_CALL, input),
            Err(AxiomError::OutOfMemory),
        );
    c.check("refusing the reply charge rolls back the request allocation")
        .equals(
            (ipc::payload_bytes(), free_slots(&a)),
            (ipc::PAYLOAD_LIMIT - 16, before),
        );
    c.check("budget refusal queues nothing")
        .equals(receive(&mut b, right, 32, 0), Err(BUSY));
    a.write(DATA, b"xy");
    let input = args(&mut a, left, (shape(), deadline_in(20)));
    super::hooks::arm(1, || clock::advance_to(clock::ticks() + 20));
    c.check("allocation failure with present pages takes precedence over timeout")
        .equals(
            a.call(syscall::CHANNEL_CALL, input),
            Err(AxiomError::OutOfMemory),
        );
    drop(held);
}
