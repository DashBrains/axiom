//! `test-stop`, part two: a process that ends in a `channel_call`, in each
//! phase of the call, and a call whose handle goes at its deadline.
//!
//! One process has both ends of the channel. A second thread ends it while the
//! first one waits, and sends the reply before. Where the first one must not run
//! in between, the kernel test does what the second one would. The reply after
//! the end must come from a different process that can still read its buffers.

#![expect(clippy::expect_used, reason = "a QEMU test case fails by panicking")]

use abi::channel::{
    CallRequest, FOREVER, HandleTransfer, MESSAGE_BYTES, MESSAGE_HANDLES, TransferOperation,
};
use abi::{AxiomError, Handle, Rights, syscall, user};
use alloc::format;
use object_arena::ObjectId;

use crate::arch::paging::PageChange;
use crate::ipc::{self, calls};
use crate::objects::{self, with_objects};
use crate::process;
use crate::scheduler::{self, Block, ThreadState, clock};
use crate::tests::checks::Checks;
use crate::tests::deadlines::{FAR, deadline_in};
use crate::tests::hooks::{exit_beside, has_stopped, is_waiting, registrations, turn, turns_until};
use crate::tests::processes::link;
use crate::tests::proxy::{DATA, PATH_A, PATH_B, Proxy, raw};
use crate::tests::stop::{channel, current};

/// The bytes of the request, alone on their page.
const REQUEST: u64 = DATA;
/// The record of the call, alone on its page.
const RECORD: u64 = DATA + user::PAGE_SIZE;
/// The bytes of the reply, alone on their page.
const OUTPUT: u64 = DATA + 2 * user::PAGE_SIZE;
/// The transfers of a request or of a reply that the kernel test sends.
const TRANSFERS: u64 = PATH_A;
const ANSWER: u64 = PATH_A + 1024;
const RECEIVED: u64 = PATH_B;
const INFO: u64 = PATH_B + 1024;
/// How much of the payload allowance the reply takes.
const CAPACITY: u32 = 4096;
const _: () = assert!(CAPACITY as usize <= MESSAGE_BYTES);

/// Where a process is in its call when it ends.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    /// It waits for the page of the request.
    Request,
    /// The request is queued, and it waits for the reply.
    Waiting,
    /// The reply has arrived, and the thread has not run since.
    Arrived,
    /// It waits for the page of the reply.
    Delivery,
    /// The reply arrives after the mark, before the thread runs.
    Marked,
}

pub(super) fn ends(c: &mut Checks) {
    for (name, phase) in [
        ("that waits for the page of its request", Phase::Request),
        ("that waits for the reply", Phase::Waiting),
        ("whose reply has arrived", Phase::Arrived),
        ("that waits for the page of the reply", Phase::Delivery),
        ("whose reply arrives after the mark", Phase::Marked),
    ] {
        ends_in(c, (name, phase));
    }
}

/// Leaves `p` in a call that has moved `transfer` with its request.
pub(super) fn wait_with(p: &mut Proxy, transfer: HandleTransfer) {
    let (near, _) = channel(p);
    write_record(p, &[transfer]);
    post_call(p, (near, FOREVER));
    let slot = p.slot();
    assert!(turns_until(|| waits_for_reply(slot)), "the call waits");
}

fn waits_for_reply(slot: usize) -> bool {
    let wait = Block::Message { deadline: FOREVER };
    scheduler::state(slot) == ThreadState::Blocked(wait)
}

fn ends_in(c: &mut Checks, (name, phase): (&str, Phase)) {
    let (mut p, _) = current(&[]);
    let mut responder = (phase == Phase::Marked).then(|| current(&[]).0);
    let (near, far, carried, carrier) = if let Some(responder) = &mut responder {
        let link = link(p.process(), responder.process());
        let (_, carried) = channel(responder);
        (link.near, link.far, carried, responder.process())
    } else {
        let (near, far) = channel(&mut p);
        let (_, carried) = channel(&mut p);
        (near, far, carried, p.process())
    };
    let mut sibling = match phase {
        Phase::Request | Phase::Waiting | Phase::Delivery => Some(p.sibling()),
        Phase::Arrived | Phase::Marked => None,
    };
    let id = process::object_id(p.process()).expect("proxy id");
    let carrier = process::object_id(carrier).expect("sender id");
    let slot = p.slot();
    // The test looks at both endpoints after the process is gone.
    let ends = [keep(id, near), keep(carrier, carried)];
    let slots = free_slots(id);
    let charged = ipc::payload_bytes();

    match phase {
        Phase::Request => p.space().change(REQUEST, PageChange::Leave),
        Phase::Delivery => p.space().change(OUTPUT, PageChange::Leave),
        Phase::Waiting | Phase::Arrived | Phase::Marked => {}
    }
    write_record(&mut p, &[]);
    post_call(&mut p, (near, FOREVER));
    let is_parked = turns_until(|| match phase {
        Phase::Request => is_waiting(slot),
        Phase::Waiting | Phase::Arrived | Phase::Delivery | Phase::Marked => waits_for_reply(slot),
    });
    if phase == Phase::Arrived {
        reply(&mut p, (id, far, carried));
    }
    if phase == Phase::Delivery {
        let args = reply_args(&mut p, (far, carried));
        let sibling = sibling.as_mut().expect("a second thread");
        sibling.call(syscall::CHANNEL_SEND, args).expect("reply");
        assert!(turns_until(|| is_waiting(slot)), "it waits for the page");
    }
    let holds_reply = ipc::payload_bytes() >= charged + CAPACITY as usize;
    c.check(&format!("a call {name} waits at one object"))
        .equals(
            (is_parked, registrations(), holds_reply),
            (true, 1, phase != Phase::Request),
        );

    // The thread unwinds, and the reaper has no turn.
    if let Some(sibling) = &mut sibling {
        sibling.post(syscall::EXIT, [0; 5]);
        assert!(turns_until(|| has_stopped(slot)), "the end marks both");
    } else {
        exit_beside(id, 0);
        if let Some(responder) = &mut responder {
            reply(responder, (carrier, far, carried));
        }
        turn();
    }
    // A queued request stays until the reaper closes the other end.
    let returned = ipc::payload_bytes() < charged + CAPACITY as usize;
    let moved_from_caller = matches!(phase, Phase::Arrived | Phase::Delivery);
    c.check("the thread gives back the slots and the memory for the reply")
        .equals(
            (has_stopped(slot), free_slots(id), returned),
            (true, slots + usize::from(moved_from_caller), true),
        );
    let abandoned = usize::from(phase == Phase::Waiting);
    c.check("and leaves no caller at its endpoint")
        .equals(entries(ends[0]), (abandoned, None));

    drop(p);
    drop(responder);
    c.check("the kernel has the last reference to each endpoint, and no count is left")
        .equals(ends.map(left_at), [(1, 0, 0, 0); 2]);
    c.check("every payload is free")
        .equals(ipc::payload_bytes(), charged);
    objects::release(&ends);
}

/// Takes a reference to the object behind a handle of the process `id`.
fn keep(id: ObjectId, handle: Handle) -> ObjectId {
    let object = resolve(id, handle).expect("a live handle");
    with_objects(|arena, _| arena.retain(object)).expect("another reference");
    object
}

/// The object behind a handle of the process `id`.
fn resolve(id: ObjectId, handle: Handle) -> Option<ObjectId> {
    with_objects(|arena, _| {
        let process = arena.get(id).expect("a live process");
        let handles = &process
            .as_process()
            .expect("a process")
            .lock_handles()
            .handles;
        let (_, _, object) = handles.resolve(handle).ok()?;
        Some(object)
    })
}

fn free_slots(id: ObjectId) -> usize {
    with_objects(|arena, _| {
        let process = arena.get(id).expect("a live process");
        process
            .as_process()
            .expect("a process")
            .lock_handles()
            .handles
            .free_slots()
    })
}

/// How many calls the endpoint knows, and the thread behind the first ID.
fn entries(end: ObjectId) -> (usize, Option<ObjectId>) {
    with_objects(|arena, _| {
        ipc::endpoint(arena, end)
            .expect("an endpoint")
            .with_calls(|calls| {
                calls.map_or((0, None), |calls| {
                    (calls.count(), calls.thread(calls::FIRST_ID))
                })
            })
    })
}

/// The references to an endpoint, the endpoints that it holds, the places it
/// is queued in, and the threads that are registered there.
fn left_at(end: ObjectId) -> (u32, u32, u32, u32) {
    with_objects(|arena, _| {
        let references = arena.references(end).expect("a live endpoint");
        let end = ipc::endpoint(arena, end).expect("an endpoint");
        (references, end.holds(), end.queued_in(), end.waiting())
    })
}

/// Writes the record of a call whose reply can have eight handles.
fn write_record(p: &mut Proxy, transfers: &[HandleTransfer]) {
    let handles = u32::try_from(MESSAGE_HANDLES).expect("small");
    let record = CallRequest {
        request_bytes: REQUEST,
        request_handles: TRANSFERS,
        reply_bytes: OUTPUT,
        reply_handles: RECEIVED,
        info: INFO,
        request_length: 2,
        request_count: u32::try_from(transfers.len()).expect("small"),
        reply_capacity: CAPACITY,
        reply_count: handles,
        ..CallRequest::default()
    };
    p.write(RECORD, &record.encode());
    for (at, transfer) in (0..).zip(transfers) {
        p.write(
            TRANSFERS + at * HandleTransfer::SIZE as u64,
            &transfer.encode(),
        );
    }
}

fn post_call(p: &mut Proxy, (end, deadline): (Handle, u64)) {
    p.post(syscall::CHANNEL_CALL, [raw(end), RECORD, deadline, 0, 0]);
}

/// Answers the first call as another thread would, without a turn.
fn reply(p: &mut Proxy, (id, far, carried): (ObjectId, Handle, Handle)) {
    let args = reply_args(p, (far, carried));
    crate::syscall::send_as(id, args).expect("reply");
}

/// The arguments of a `channel_send` that answers the first call and moves the
/// handle `carried`.
fn reply_args(p: &mut Proxy, (far, carried): (Handle, Handle)) -> [u64; 5] {
    let transfer = HandleTransfer::new(carried, TransferOperation::Move, Rights::READ);
    p.write(TRANSFERS, &transfer.encode());
    p.write(ANSWER, &calls::FIRST_ID.to_le_bytes());
    [raw(far), ANSWER, 2, TRANSFERS, 1]
}

/// Closes the handle of a timed call at its deadline, while the call waits for
/// one of the pages it reads. The call reports the handle, and queues nothing.
pub(super) fn closed_at_deadline(c: &mut Checks) {
    for (name, page) in [
        ("record", RECORD),
        ("transfers", TRANSFERS),
        ("request", REQUEST),
    ] {
        let (mut p, _) = current(&[]);
        let (near, _far) = channel(&mut p);
        let (_, carried) = channel(&mut p);
        let id = process::object_id(p.process()).expect("proxy id");
        let slot = p.slot();
        let charged = ipc::payload_bytes();
        let transfer = HandleTransfer::new(carried, TransferOperation::Move, Rights::READ);

        write_record(&mut p, &[transfer]);
        p.space().change(page, PageChange::Leave);
        post_call(&mut p, (near, deadline_in(FAR)));
        assert!(turns_until(|| is_waiting(slot)), "it waits for the page");
        let ThreadState::Blocked(Block::PageUntil(deadline)) = scheduler::state(slot) else {
            panic!("the wait for the {name} has a deadline");
        };
        clock::advance_to(deadline);
        crate::syscall::close_handle(id, raw(near)).expect("close");
        let done = turns_until(|| p.is_done());
        c.check(&format!(
            "a handle closed at the deadline ends the wait for the {name}"
        ))
        .equals(
            done.then(|| p.finish()),
            Some(Err(AxiomError::InvalidHandle)),
        );
        c.check("and the call has no effect").equals(
            (resolve(id, carried).is_some(), ipc::payload_bytes()),
            (true, charged),
        );
    }
}
