//! The root ledger accounts for live and reserved kernel storage.

#![expect(clippy::expect_used, reason = "a QEMU test case fails by panicking")]

use core::sync::atomic::{AtomicU64, Ordering};

use job_accounting::{Batch, JobId, Ledger, Usage};

use super::checks::Checks;
use crate::memory;
use crate::objects::address_space::Unpublished;
use crate::objects::jobs::assert_recount;
use crate::objects::{Object, close_kernel_handle, drop_reference, with_objects};
use crate::process::{self, usermode::UserContext};

static WATCH_ROOT: AtomicU64 = AtomicU64::new(0);

/// Observe the actual detached root in the interval before memory teardown.
pub(crate) fn before_root_free(root: u64) {
    if WATCH_ROOT.load(Ordering::Relaxed) == root {
        assert_eq!(
            memory::user_table_count(root),
            Some(1),
            "root metadata is still in use"
        );
        assert_recount((0, memory::SPACE_RECORD_BYTES));
        WATCH_ROOT.store(0, Ordering::Relaxed);
    }
}

pub(super) fn run() {
    let baseline = assert_recount((0, 0));
    let mut checks = Checks::new("jobs-root");

    let (left, right) = crate::ipc::kernel_pair().expect("channel pair");
    assert!(assert_recount((0, 0)).committed.memory > baseline.committed.memory);
    close_kernel_handle(left).expect("close left end");
    close_kernel_handle(right).expect("close right end");
    let process = UserContext::new().expect("process with a thread");
    let thread = process::thread_handle(process.handle()).expect("thread handle");
    let live = assert_recount((0, 0));
    drop(process);
    let stopped = assert_recount((0, 0));
    assert!(baseline.committed.memory < stopped.committed.memory);
    assert!(stopped.committed.memory < live.committed.memory);
    close_kernel_handle(thread).expect("close stopped thread");
    checks
        .check("objects, process and live thread backing follow their owners")
        .equals(assert_recount((0, 0)), baseline);

    shared_ancestor(&mut checks);
    let slot = with_objects(|arena, _| arena.reserve()).expect("object slot");
    let pending = assert_recount((0, 0));
    assert!(pending.reserved.memory > 0);
    assert_eq!(pending.committed, baseline.committed);
    let object = with_objects(|arena, _| arena.fill_reserved(slot, Object::Heap));
    assert_eq!(assert_recount((0, 0)).reserved, baseline.reserved);
    with_objects(|arena, _| drop_reference(arena, object));
    let draft = process::EmptyProcess::new(abi::process::ProcessRequest {
        job: 0,
        fault_port: 0,
        version: abi::version::CURRENT,
        flags: 0,
        name: abi::process::Name::EMPTY,
    })
    .expect("unpublished process");
    let draft_bytes = size_of::<crate::objects::Process>() + memory::SPACE_RECORD_BYTES;
    let reserved = assert_recount((draft_bytes, 0));
    assert_eq!(reserved.reserved.memory, draft_bytes);
    assert_eq!(reserved.committed, baseline.committed);
    drop(draft);
    checks
        .check("unpublished slots and process backing are visible as reservations")
        .equals(assert_recount((0, 0)), baseline);

    let space = Unpublished::new().expect("unpublished address space");
    let id = with_objects(|arena, _| {
        assert!(arena.has_free_slot());
        let mut space = space;
        space.publish(arena)
    });
    let root = with_objects(|arena, _| {
        arena
            .get(id)
            .expect("address space")
            .as_address_space()
            .expect("space")
            .root()
    });
    WATCH_ROOT.store(root, Ordering::Relaxed);
    crate::objects::release(&[id]);
    assert_eq!(
        WATCH_ROOT.load(Ordering::Relaxed),
        0,
        "teardown reached the checkpoint"
    );
    checks
        .check("detached address space counts until its record is reusable")
        .equals(assert_recount((0, 0)), baseline);
    checks.finish();
}

fn shared_ancestor(checks: &mut Checks) {
    let root = JobId::ROOT;
    let [left, right] = [JobId(1), JobId(2)];
    let mut batch = Batch::<3>::new();
    assert!(batch.add(&[root, left], Usage::memory(304)));
    assert!(batch.add(&[root, right], Usage::memory(720)));
    let mut ledger = Ledger::new();
    let reservation = ledger.reserve(batch).expect("batch fits");
    let charge = ledger.commit(reservation);
    let observed = ledger.totals(root).expect("root").committed.memory;
    ledger.give_back(charge);
    checks.check("both payers share one ancestor total").equals(
        (
            observed,
            ledger.totals(root).expect("root").committed.memory,
        ),
        (1024, 0),
    );
}
