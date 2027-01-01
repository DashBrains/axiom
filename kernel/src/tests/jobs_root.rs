//! The root ledger accounts for live and reserved kernel storage.

#![expect(clippy::expect_used, reason = "a QEMU test case fails by panicking")]

use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};

use abi::channel::{MESSAGE_HANDLES, QUEUE_MESSAGES};
use abi::memory::Permissions;
use abi::{Handle, ObjectKind, Rights, user};
use handle_table::Access;
use mapping_table::{Afterward, Mapping, Placement, Span};
use object_arena::ObjectId;

use job_accounting::{JobStore, Request, Totals, Usage, reserve};

use super::checks::Checks;
use crate::arch::testing::programs::Program;
use crate::ipc::{self, DetachedQueue, Limits, NativeMessage, Payload, Transfer};
use crate::memory;
use crate::objects::address_space::{self, NewMapping, Target, Unpublished};
use crate::objects::jobs::{PrivateBacking, assert_recount};
use crate::objects::{Object, close_kernel_handle, drop_reference, with_objects};
use crate::process::{self, usermode::UserContext};

static WATCH_ROOT: AtomicU64 = AtomicU64::new(0);
static WATCH_QUEUES: AtomicBool = AtomicBool::new(false);
static MAX_QUEUE_BYTES: AtomicUsize = AtomicUsize::new(0);
static WATCH_NATIVE_CHAIN: AtomicUsize = AtomicUsize::new(0);
static OLDER_REFERENCE: AtomicU32 = AtomicU32::new(0);

/// Counts the actual queue allocations at the fixture's release checkpoints.
pub(crate) fn before_queue_release(queue: &DetachedQueue) {
    if WATCH_QUEUES.load(Ordering::Relaxed) {
        let detached_queue_bytes = queue.chain_backing_bytes();
        assert_recount(PrivateBacking {
            detached_queue_bytes,
            ..PrivateBacking::default()
        });
        MAX_QUEUE_BYTES.fetch_max(detached_queue_bytes, Ordering::Relaxed);
        if detached_queue_bytes == WATCH_NATIVE_CHAIN.load(Ordering::Relaxed) {
            let older = ObjectId::from_raw(OLDER_REFERENCE.load(Ordering::Relaxed));
            assert!(
                process::is_live(older),
                "the child queue drains before the older message"
            );
            assert_eq!(
                ipc::payload_bytes(),
                0,
                "payloads are freed before references"
            );
        }
    }
}

/// Observe the actual detached root in the interval before memory teardown.
pub(crate) fn before_root_free(root: u64, mappings: &mapping_table::MappingTable<ObjectId>) {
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

    detached_queues(&mut checks, baseline);
    detached_native_queues(&mut checks, baseline);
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
    failed_growth_leaves_nothing_behind(&mut checks, baseline);
    unmap_whole_at_quota(&mut checks, baseline);
    root_and_range_cross_old_limit(&mut checks, baseline);
    checks.finish();
}

fn detached_queues(checks: &mut Checks, baseline: Totals) {
    let (outer, outer_peer) = ipc::kernel_pair().expect("parent channel pair");
    let (inner, inner_peer) = ipc::kernel_pair().expect("child channel pair");
    let queue_bytes = with_objects(|arena, handles| {
        let relay = |handle| {
            let (_, _, id) = handles.resolve(handle).expect("channel handle");
            id
        };
        let child = relay(inner);
        arena.retain(child).expect("the message owns its endpoint");
        ipc::endpoint_mut(arena, child)
            .expect("child endpoint")
            .enter_queue();
        let parent = ipc::endpoint_mut(arena, relay(outer)).expect("parent endpoint");
        parent
            .queue_mut()
            .expect("legacy queue")
            .push(
                b"",
                &[Transfer {
                    id: child,
                    kind: ObjectKind::Channel,
                    rights: Rights::NONE,
                }],
            )
            .expect("a free message slot");
        parent.add_holds(1);

        [outer, outer_peer, inner, inner_peer].map(|handle: Handle| {
            ipc::endpoint(arena, relay(handle))
                .expect("channel endpoint")
                .backing_bytes()
        })
    });
    let installed = assert_recount(PrivateBacking::default());
    close_kernel_handle(inner).expect("only the queued reference to the child remains");
    WATCH_QUEUES.store(true, Ordering::Relaxed);
    close_kernel_handle(outer).expect("closing the parent releases both queues");
    WATCH_QUEUES.store(false, Ordering::Relaxed);
    close_kernel_handle(outer_peer).expect("close parent peer");
    close_kernel_handle(inner_peer).expect("close child peer");

    let [parent, _, child, _] = queue_bytes;
    let expected = (
        baseline
            .committed
            .checked_add(Usage::memory(queue_bytes.iter().sum()))
            .expect("four queue allocations fit"),
        parent + child,
        baseline,
    );
    checks
        .check("queue backing is charged once through each step of a detached chain")
        .equals(
            (
                installed.committed,
                MAX_QUEUE_BYTES.load(Ordering::Relaxed),
                assert_recount(PrivateBacking::default()),
            ),
            expected,
        );
}

fn message(payload: usize, transfer: Option<Transfer>) -> NativeMessage {
    let mut transfers = [Transfer::default(); MESSAGE_HANDLES];
    if let Some(transfer) = transfer {
        let [first, ..] = &mut transfers;
        *first = transfer;
    }
    NativeMessage {
        payload: Payload::allocate(payload).expect("message payload"),
        transfers,
        count: usize::from(transfer.is_some()),
        sender_label: 0,
    }
}

fn detached_native_queues(checks: &mut Checks, baseline: Totals) {
    let ((reader, writer, peers), (parent, older, nested), queue_bytes) =
        with_objects(|arena, handles| {
            let limits = Some(Limits {
                bytes: 64,
                handles: 1,
            });
            let (reader, parent_peer) =
                ipc::open_pair(arena, handles, limits).expect("parent channel");
            let (child, child_peer) =
                ipc::open_pair(arena, handles, limits).expect("child channel");
            let (_, _, parent) = handles.resolve(reader).expect("parent identity");
            let (_, rights, child_id) = handles.resolve(child).expect("child identity");
            arena
                .retain(parent)
                .expect("a writer reference keeps the parent alive");
            ipc::add_copy(arena, parent, Rights::WRITE);
            let writer = handles
                .insert(Access::new(ObjectKind::Channel, Rights::WRITE), parent)
                .expect("a writer beside the reader");
            handles
                .close(child)
                .expect("move the child reader into the message");

            let [older, nested] = [(); 2].map(|()| {
                arena
                    .insert(Object::KernelTask)
                    .expect("an owned test reference")
            });
            let marker = |id| Transfer {
                id,
                kind: ObjectKind::Task,
                rights: Rights::NONE,
            };
            let child = ipc::endpoint_mut(arena, child_id).expect("child endpoint");
            child.enter_queue();
            child
                .native_queue_mut()
                .expect("child queue")
                .push_back(message(0, Some(marker(nested))));
            let child_transfer = Transfer {
                id: child_id,
                kind: ObjectKind::Channel,
                rights,
            };
            let parent_end = ipc::endpoint_mut(arena, parent).expect("parent endpoint");
            parent_end.add_holds(1);
            let queue = parent_end.native_queue_mut().expect("parent queue");
            for _ in 1..QUEUE_MESSAGES {
                queue.push_back(message(0, None));
                assert!(queue.pop_front().is_some());
            }
            queue.push_back(message(0, Some(marker(older))));
            queue.push_back(message(0, Some(child_transfer)));
            queue.push_back(message(32, None));
            let bytes = parent_end.backing_bytes();
            assert_eq!(
                ipc::endpoint(arena, child_id)
                    .expect("child endpoint")
                    .backing_bytes(),
                bytes
            );
            (
                (reader, writer, [parent_peer, child_peer]),
                (parent, older, nested),
                bytes,
            )
        });

    let installed = assert_recount(PrivateBacking::default());
    assert_eq!(
        installed.committed,
        baseline
            .committed
            .checked_add(Usage::memory(4 * queue_bytes))
            .expect("queue charges"),
    );
    assert_ne!(
        ipc::payload_bytes(),
        0,
        "parent carries a zero-handle payload"
    );
    MAX_QUEUE_BYTES.store(0, Ordering::Relaxed);
    WATCH_NATIVE_CHAIN.store(2 * queue_bytes, Ordering::Relaxed);
    OLDER_REFERENCE.store(older.to_raw(), Ordering::Relaxed);
    WATCH_QUEUES.store(true, Ordering::Relaxed);
    close_kernel_handle(reader).expect("release the wrapped native queue");
    WATCH_QUEUES.store(false, Ordering::Relaxed);
    WATCH_NATIVE_CHAIN.store(0, Ordering::Relaxed);

    let detached = assert_recount(PrivateBacking::default());
    assert_eq!(
        detached.committed,
        baseline
            .committed
            .checked_add(Usage::memory(2 * queue_bytes))
            .expect("remaining peer queues"),
    );
    with_objects(|arena, _| {
        let endpoint = ipc::endpoint(arena, parent).expect("the writer keeps the endpoint");
        assert_eq!(
            endpoint.backing_bytes(),
            0,
            "reader loss detached the parent backing"
        );
    });
    assert!(!process::is_live(older) && !process::is_live(nested));
    for handle in [writer].into_iter().chain(peers) {
        close_kernel_handle(handle).expect("close the surviving writer or peer");
    }
    checks
        .check("a wrapped native chain releases newest first and refunds both queues")
        .equals(
            (
                MAX_QUEUE_BYTES.load(Ordering::Relaxed),
                ipc::payload_bytes(),
                assert_recount(PrivateBacking::default()),
            ),
            (2 * queue_bytes, 0, baseline),
        );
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

fn drain_fixed_heap() -> alloc::vec::Vec<alloc::vec::Vec<u8>> {
    let mut blocks = alloc::vec::Vec::new();
    for size in [65_536, 4_096, 512, 64] {
        loop {
            let mut block = alloc::vec::Vec::new();
            if block.try_reserve_exact(size).is_err() || blocks.try_reserve(1).is_err() {
                break;
            }
            block.resize(size, 0);
            blocks.push(block);
        }
    }
    blocks
}

fn reserve_page_at(space: ObjectId, addr: u64) -> Result<Span, address_space::Refused> {
    with_objects(|arena, _| {
        address_space::reserve(
            arena,
            space,
            (Target::At(addr, Placement::InFree), user::PAGE_SIZE),
        )
    })
}

fn map_object_at(
    (space, object): (ObjectId, ObjectId),
    (addr, length): (u64, u64),
    (placement, permissions): (Placement, Permissions),
) {
    with_objects(|arena, _| {
        address_space::begin_map(
            arena,
            space,
            NewMapping {
                target: Target::At(addr, placement),
                length,
                mapping: Mapping {
                    object,
                    offset: 0,
                    permissions,
                    maximum: permissions,
                },
            },
        )
    })
    .ok()
    .expect("begin map")
    .complete(|| ())
    .expect("complete map");
}

fn space_root(space: ObjectId) -> memory::RegisteredRoot {
    with_objects(|arena, _| {
        arena
            .get(space)
            .expect("space")
            .as_address_space()
            .expect("as")
            .registered_root()
    })
}

fn space_ranges(space: ObjectId) -> (usize, usize) {
    with_objects(|arena, _| {
        let mappings = arena
            .get(space)
            .expect("space")
            .as_address_space()
            .expect("as")
            .mappings();
        (mappings.ranges(), mappings.backing_bytes())
    })
}

fn failed_growth_leaves_nothing_behind(checks: &mut Checks, baseline: Totals) {
    const BASE: u64 = user::WINDOW_START + 0x1000_0000;
    const PAGE: u64 = user::PAGE_SIZE;

    let space = address_space::create().expect("range growth space");
    for index in 0..256_u64 {
        reserve_page_at(space, BASE + 2 * index * PAGE)
            .ok()
            .expect("fill 256 ranges");
    }
    let before_range = (
        assert_recount(PrivateBacking::default()),
        space_ranges(space),
    );
    let fixed = memory::FixedHeap::new();
    let pressure = drain_fixed_heap();
    let range_err = reserve_page_at(space, BASE + 512 * PAGE);
    drop(pressure);
    drop(fixed);
    assert!(matches!(
        range_err,
        Err(address_space::Refused::Failed(abi::AxiomError::OutOfMemory))
    ));
    assert_eq!(
        (
            assert_recount(PrivateBacking::default()),
            space_ranges(space)
        ),
        before_range
    );
    crate::objects::release(&[space]);
    assert_eq!(assert_recount(PrivateBacking::default()), baseline);

    assert_eq!(memory::root_registry_capacity(), 32);
    let mut spaces = alloc::vec::Vec::new();
    while memory::stats().expect("stats").address_spaces < 32 {
        spaces.push(address_space::create().expect("fill initial 32 roots"));
    }
    let before_root = assert_recount(PrivateBacking::default());
    memory::refuse_root_growth(true);
    assert_eq!(address_space::create(), Err(abi::AxiomError::OutOfMemory));
    memory::refuse_root_growth(false);
    let fixed = memory::FixedHeap::new();
    let pressure = drain_fixed_heap();
    let root_err = address_space::create();
    drop(pressure);
    drop(fixed);
    assert_eq!(root_err, Err(abi::AxiomError::OutOfMemory));
    assert_eq!(memory::root_registry_capacity(), 32);
    assert_eq!(assert_recount(PrivateBacking::default()), before_root);

    for id in spaces {
        crate::objects::release(&[id]);
    }
    checks
        .check("failed root and range growth leave no charge or table change behind")
        .equals(assert_recount(PrivateBacking::default()), baseline);
}

fn unmap_whole_at_quota(checks: &mut Checks, baseline: Totals) {
    const BASE: u64 = user::WINDOW_START + 0x1000_0000;
    const PAGE: u64 = user::PAGE_SIZE;

    let space = address_space::create().expect("full range space");
    let mut pages = Some(memory::Pages::new(3).expect("three pages"));
    let object =
        with_objects(|arena, _| crate::objects::insert_memory(arena, &mut pages)).expect("object");
    let window = Span::new(BASE, 3 * PAGE).expect("three-page window");

    map_object_at(
        (space, object),
        (BASE, 3 * PAGE),
        (Placement::InFree, Permissions::READ_WRITE),
    );
    with_objects(|arena, _| {
        address_space::begin_protect(
            arena,
            space,
            (
                Span::new(BASE + PAGE, PAGE).expect("middle"),
                Permissions::READ,
            ),
        )
    })
    .ok()
    .expect("split middle")
    .complete(|| ())
    .expect("complete split");

    let split_target = BASE + 4 * PAGE;
    map_object_at(
        (space, object),
        (split_target, 3 * PAGE),
        (Placement::InFree, Permissions::READ_WRITE),
    );
    for index in 4..mapping_table::MAX_RANGES as u64 {
        reserve_page_at(space, BASE + 2 * index * PAGE)
            .ok()
            .expect("fill to MAX_RANGES");
    }
    let full = assert_recount(PrivateBacking::default());
    assert_eq!(space_ranges(space).0, mapping_table::MAX_RANGES);

    let fixed = memory::FixedHeap::new();
    let pressure = drain_fixed_heap();
    let split_err = with_objects(|arena, _| {
        address_space::begin_unmap(
            arena,
            space,
            (
                Span::new(split_target + PAGE, PAGE).expect("middle split"),
                Afterward::Free,
            ),
        )
    });
    assert!(matches!(
        split_err,
        Err(address_space::Refused::Failed(abi::AxiomError::OutOfMemory))
    ));
    let unmap_whole = with_objects(|arena, _| {
        address_space::begin_unmap(arena, space, (window, Afterward::Free))
    })
    .ok()
    .expect("whole multi-range window unmap needs no heap")
    .complete(|| ());
    drop(pressure);
    drop(fixed);
    assert_eq!(unmap_whole, Ok(()));
    assert_eq!(assert_recount(PrivateBacking::default()), full);
    assert_eq!(space_ranges(space).0, mapping_table::MAX_RANGES - 3);

    crate::objects::release(&[object, space]);
    checks
        .check("unmapping a whole multi-range window at full table needs no memory")
        .equals(assert_recount(PrivateBacking::default()), baseline);
}

fn root_and_range_cross_old_limit(checks: &mut Checks, baseline: Totals) {
    const BASE: u64 = user::WINDOW_START + 0x1000_0000;
    const PAGE: u64 = user::PAGE_SIZE;

    let mut pages = Some(memory::Pages::new(1).expect("marker page"));
    pages
        .as_mut()
        .expect("pages")
        .write(0, b"root-0")
        .expect("write marker");
    let object =
        with_objects(|arena, _| crate::objects::insert_memory(arena, &mut pages)).expect("object");

    let mut spaces = alloc::vec::Vec::new();
    let mut first_root = None;
    let needed = memory::MAX_ADDRESS_SPACES - memory::stats().expect("stats").address_spaces;
    for index in 0..needed {
        let id = address_space::create().expect("create space up to MAX_ADDRESS_SPACES");
        if index == 0 {
            map_object_at(
                (id, object),
                (BASE, PAGE),
                (Placement::InFree, Permissions::READ),
            );
            first_root = Some(space_root(id));
        }
        spaces.push(id);
        let live = memory::stats().expect("stats").address_spaces;
        if matches!(live, 32 | 33 | 64 | 65 | 128) {
            assert_recount(PrivateBacking::default());
            let first = first_root.expect("first root");
            let current = space_root(*spaces.first().expect("first"));
            assert_eq!((current, current.place()), (first, first.place()));
            let mut buf = [0; 6];
            memory::read_user_in(
                memory::SpaceAddress {
                    root: first,
                    virt: BASE,
                },
                &mut buf,
            )
            .expect("first root stayed readable across growth");
            assert_eq!(&buf, b"root-0");
        }
    }

    assert_eq!(memory::root_registry_capacity(), memory::MAX_ADDRESS_SPACES);
    let at_cap = assert_recount(PrivateBacking::default());
    assert_eq!(address_space::create(), Err(abi::AxiomError::OutOfMemory));
    assert_eq!(assert_recount(PrivateBacking::default()), at_cap);

    let target = *spaces.last().expect("last space");
    for index in 0..mapping_table::MAX_RANGES as u64 {
        reserve_page_at(target, BASE + 2 * index * PAGE)
            .ok()
            .expect("reserve up to MAX_RANGES");
        if matches!(index + 1, 256 | 257 | 512 | 513 | 1024) {
            assert_recount(PrivateBacking::default());
        }
    }
    let at_max = assert_recount(PrivateBacking::default());
    let overflow = reserve_page_at(target, BASE + 2 * mapping_table::MAX_RANGES as u64 * PAGE);
    assert!(matches!(
        overflow,
        Err(address_space::Refused::Failed(abi::AxiomError::OutOfMemory))
    ));
    assert_eq!(assert_recount(PrivateBacking::default()), at_max);

    map_object_at(
        (target, object),
        (BASE, PAGE),
        (Placement::InReserved, Permissions::READ),
    );
    let mut buf = [0; 6];
    memory::read_user_in(
        memory::SpaceAddress {
            root: space_root(target),
            virt: BASE,
        },
        &mut buf,
    )
    .expect("last root is readable");
    assert_eq!(&buf, b"root-0");

    crate::objects::release(&[object]);
    for id in spaces {
        crate::objects::release(&[id]);
    }
    let retained = (memory::MAX_ADDRESS_SPACES - 32) * memory::SPACE_RECORD_BYTES;
    let expected = Totals {
        reserved: baseline.reserved,
        committed: baseline
            .committed
            .checked_add(Usage::memory(retained))
            .expect("retained registry backing fits"),
    };
    checks
        .check("roots and ranges cross their old limits with exact accounting")
        .equals(assert_recount(PrivateBacking::default()), expected);
}
