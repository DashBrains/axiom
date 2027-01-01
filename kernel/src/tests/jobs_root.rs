//! The root ledger accounts for live and reserved kernel storage.

#![expect(clippy::expect_used, reason = "a QEMU test case fails by panicking")]

use core::sync::atomic::{AtomicU64, Ordering};

use job_accounting::{JobStore, Request, Totals, Usage, reserve};

use super::checks::Checks;
use crate::arch::testing::programs::Program;
use crate::memory;
use crate::objects::address_space::Unpublished;
use crate::objects::jobs::{PrivateBacking, assert_recount};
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
        assert_recount(PrivateBacking {
            detached_roots: 1,
            ..PrivateBacking::default()
        });
        WATCH_ROOT.store(0, Ordering::Relaxed);
    }
}

pub(super) fn run() {
    let baseline = assert_recount(PrivateBacking::default());
    let heap = memory::stats().expect("memory stats").heap_used;
    let mut checks = Checks::new("jobs-root");

    let (left, right) = crate::ipc::kernel_pair().expect("channel pair");
    assert!(assert_recount(PrivateBacking::default()).committed.memory > baseline.committed.memory);
    close_kernel_handle(left).expect("close left end");
    close_kernel_handle(right).expect("close right end");
    let mut process = UserContext::new().expect("process with a thread");
    let thread = process::thread_handle(process.handle()).expect("thread handle");
    let created = assert_recount(PrivateBacking::default());
    process
        .start(Program::Spin, [u64::MAX, 0, 0, 0])
        .expect("start the thread");
    let live = assert_recount(PrivateBacking::default());
    assert_eq!(created, live, "starting uses the same prepaid state");
    drop(process);
    let stopped = assert_recount(PrivateBacking::default());
    assert!(baseline.committed.memory < stopped.committed.memory);
    assert!(stopped.committed.memory < live.committed.memory);
    close_kernel_handle(thread).expect("close stopped thread");
    checks
        .check("objects, process and live thread backing follow their owners")
        .equals(assert_recount(PrivateBacking::default()), baseline);

    shared_ancestor(&mut checks);
    let slot = with_objects(|arena, _| arena.reserve()).expect("object slot");
    let pending = assert_recount(PrivateBacking::default());
    assert!(pending.reserved.memory > 0);
    assert_eq!(pending.committed, baseline.committed);
    let object = with_objects(|arena, _| arena.fill_reserved(slot, Object::Heap));
    assert_eq!(
        assert_recount(PrivateBacking::default()).reserved,
        baseline.reserved
    );
    with_objects(|arena, _| drop_reference(arena, object));
    let canceled = with_objects(|arena, _| arena.reserve()).expect("slot to cancel");
    assert_eq!(assert_recount(PrivateBacking::default()), pending);
    with_objects(|arena, _| arena.cancel_reserved(canceled));
    assert_eq!(assert_recount(PrivateBacking::default()), baseline);

    let draft = process::EmptyProcess::new(abi::process::ProcessRequest {
        job: 0,
        fault_port: 0,
        version: abi::version::CURRENT,
        flags: 0,
        name: abi::process::Name::EMPTY,
    })
    .expect("unpublished process");
    let draft_bytes = size_of::<crate::objects::Process>() + memory::SPACE_RECORD_BYTES;
    let reserved = assert_recount(PrivateBacking {
        processes: 1,
        staged_roots: 1,
        ..PrivateBacking::default()
    });
    assert_eq!(reserved.reserved.memory, draft_bytes);
    assert_eq!(reserved.committed, baseline.committed);
    drop(draft);
    checks
        .check("unpublished slots and process backing are visible as reservations")
        .equals(assert_recount(PrivateBacking::default()), baseline);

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
        .equals(
            (
                assert_recount(PrivateBacking::default()),
                memory::stats().expect("memory stats").heap_used,
            ),
            (baseline, heap),
        );
    checks.finish();
}

fn shared_ancestor(checks: &mut Checks) {
    struct Tree([(Option<usize>, Totals); 3]);

    impl JobStore for Tree {
        type Id = usize;

        fn parent(&self, job: usize) -> Option<Option<usize>> {
            self.0.get(job).map(|(parent, _)| *parent)
        }

        fn totals(&mut self, job: usize) -> Option<&mut Totals> {
            self.0.get_mut(job).map(|(_, totals)| totals)
        }
    }

    let mut tree = Tree([
        (None, Totals::EMPTY),
        (Some(0), Totals::EMPTY),
        (Some(0), Totals::EMPTY),
    ]);
    let reservation = reserve(
        &mut tree,
        [
            Request::new(1, Usage::memory(304)),
            Request::new(2, Usage::memory(720)),
        ],
    )
    .expect("batch fits");
    let [left, right] = reservation.commit(&mut tree);
    let observed = tree.totals(0).expect("root").committed.memory;
    left.give_back(&mut tree);
    let remaining = tree.totals(0).expect("root").committed.memory;
    right.give_back(&mut tree);
    checks
        .check("both payers share one ancestor total and release separately")
        .equals(
            (observed, remaining, *tree.totals(0).expect("root")),
            (1024, 720, Totals::EMPTY),
        );
}
