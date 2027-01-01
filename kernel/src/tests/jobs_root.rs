//! The root ledger accounts for live and reserved kernel storage.

#![expect(clippy::expect_used, reason = "a QEMU test case fails by panicking")]

use core::sync::atomic::{AtomicU64, Ordering};

use abi::memory::Permissions;
use abi::{ObjectKind, Rights, user};
use handle_table::Access;
use mapping_table::{Afterward, Mapping, Placement, Span};

use job_accounting::{JobStore, Request, Totals, Usage, reserve};

use super::checks::Checks;
use crate::arch::testing::programs::Program;
use crate::memory;
use crate::objects::address_space::{self, NewMapping, Target, Unpublished};
use crate::objects::jobs::{PrivateBacking, assert_recount};
use crate::objects::{Object, close_kernel_handle, drop_reference, with_objects};
use crate::process::{self, usermode::UserContext};

static WATCH_ROOT: AtomicU64 = AtomicU64::new(0);

/// Observe the actual detached root in the interval before memory teardown.
pub(crate) fn before_root_free(
    root: u64,
    mappings: &mapping_table::MappingTable<object_arena::ObjectId>,
) {
    if WATCH_ROOT.load(Ordering::Relaxed) == root {
        assert_eq!(
            memory::user_table_count(root),
            Some(1),
            "root metadata is still in use"
        );
        assert_recount(PrivateBacking {
            detached_roots: 1,
            detached_ranges: mappings.backing_bytes(),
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
    assert_eq!(assert_recount(PrivateBacking::default()), baseline);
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
    assert_eq!(
        pending.committed.memory + pending.reserved.memory,
        baseline.committed.memory,
    );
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
    let draft_bytes =
        size_of::<crate::objects::Process>() + address_space::ROOT_BYTES + draft.handle_backing();
    let reserved = assert_recount(PrivateBacking {
        processes: 1,
        handle_backing: draft.handle_backing(),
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
        let slot = arena.reserve().expect("address-space slot");
        let mut space = space;
        space.publish(arena, slot)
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
    shared_pages(&mut checks, baseline);
    canceled_creation(&mut checks, baseline);
    checks.finish();
}

fn shared_pages(checks: &mut Checks, baseline: Totals) {
    const AT: u64 = user::WINDOW_START + 0x1000_0000;
    let span = Span::new(AT, user::PAGE_SIZE).expect("page span");
    let creator = UserContext::new().expect("creator");
    let mut peer = UserContext::new().expect("peer");
    let creator_id = process::object_id(creator.handle()).expect("creator id");
    let creator_space = process::address_space_object(creator.handle()).expect("creator's space");
    let peer_space = process::address_space_object(peer.handle()).expect("peer's space");
    let peer_root = peer.root().expect("peer's root");
    let mut pages = memory::Pages::new(1).expect("shared page");
    pages.write(0, b"share").expect("initialize page");
    let rights = Rights::READ | Rights::DUPLICATE;
    let mut pages = Some(pages);
    let (object, handle) = with_objects(|arena, handles| {
        let object = crate::objects::insert_memory(arena, &mut pages).expect("object");
        let handle = handles
            .insert(Access::new(ObjectKind::MemoryRegion, rights), object)
            .expect("initial handle");
        (object, handle)
    });
    let charged = assert_recount(PrivateBacking::default());
    peer.delegate(handle, Rights::READ)
        .expect("share the handle");
    assert_eq!(assert_recount(PrivateBacking::default()), charged);

    let map = |space, permissions| {
        let new = NewMapping {
            target: Target::At(AT, Placement::InFree),
            length: user::PAGE_SIZE,
            mapping: Mapping {
                object,
                offset: 0,
                permissions,
                maximum: Permissions::READ,
            },
        };
        with_objects(|arena, _| address_space::begin_map(arena, space, new))
            .ok()
            .expect("prepared map")
            .complete(|| ())
            .expect("map completed");
    };
    map(creator_space, Permissions::READ);
    let before_tables = memory::user_table_count(peer_root).expect("peer's tables");
    map(peer_space, Permissions::NONE);
    assert_eq!(memory::user_table_count(peer_root), Some(before_tables));
    let no_access = assert_recount(PrivateBacking::default());

    with_objects(|arena, _| {
        address_space::begin_protect(arena, peer_space, (span, Permissions::READ))
    })
    .ok()
    .expect("prepared protect")
    .complete(|| ())
    .expect("protect completed");
    let after_tables = memory::user_table_count(peer_root).expect("peer's tables");
    assert!(after_tables > before_tables);
    let protected = assert_recount(PrivateBacking::default());
    assert_eq!(
        protected.committed.memory - no_access.committed.memory,
        memory::to_usize(after_tables - before_tables) * memory::frame::FRAME_BYTES,
    );

    with_objects(|arena, kernel| {
        kernel.close(handle).expect("move the original handle");
        process::with_handles_taken(arena, creator_id, |_, handles| {
            handles.insert(Access::new(ObjectKind::MemoryRegion, rights), object)
        })
        .expect("install the original handle in the creator");
    });
    drop(creator);
    let mut content = [0; 5];
    memory::read_user(
        crate::arch::paging::UserAddress {
            root: peer_root,
            virt: AT,
        },
        &mut content,
    )
    .expect("peer still sees the page");
    assert_eq!(&content, b"share");
    let shared = assert_recount(PrivateBacking::default());
    with_objects(|arena, _| address_space::begin_unmap(arena, peer_space, (span, Afterward::Free)))
        .ok()
        .expect("prepared unmap")
        .complete(|| ())
        .expect("unmap completed");
    let unmapped = assert_recount(PrivateBacking::default());
    assert_eq!(
        shared, unmapped,
        "the peer handle and existing tables keep their charges"
    );
    drop(peer);
    checks
        .check("one backing outlives its creator and inaccessible ranges need no tables")
        .equals(assert_recount(PrivateBacking::default()), baseline);
}

fn canceled_creation(checks: &mut Checks, baseline: Totals) {
    let mut draft = memory::Pages::promise(65).expect("promise two clearing groups");
    assert!(!draft.supply().expect("first clearing group"));
    let partial = assert_recount(PrivateBacking {
        draft: Some(&draft),
        ..PrivateBacking::default()
    });
    assert_eq!(partial.committed, baseline.committed);
    assert!(partial.reserved.memory > 0);

    drop(draft);
    checks
        .check("canceling a partially supplied object returns its frames and reservation")
        .equals(assert_recount(PrivateBacking::default()), baseline);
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
