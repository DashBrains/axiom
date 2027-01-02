//! The root ledger accounts for live and reserved kernel storage.

#![expect(clippy::expect_used, reason = "a QEMU test case fails by panicking")]

use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};

use abi::channel::{MESSAGE_HANDLES, PEER_HAS_NO_READER, QUEUE_MESSAGES};
use abi::conditions::Conditions;
use abi::memory::Permissions;
use abi::{Handle, ObjectKind, Rights, user};
use handle_table::Access;
use mapping_table::{Afterward, Mapping, Placement, Span};
use object_arena::ObjectId;

use job_accounting::{JobStore, Request, Totals, Usage, reserve};

use super::checks::Checks;
use super::msg;
use crate::arch::testing::programs::Program;
use crate::ipc::{self, DetachedQueue, Limits, NativeMessage, Payload, Transfer};
use crate::memory;
use crate::objects::address_space::{self, NewMapping, Target, Unpublished};
use crate::objects::jobs::{
    Charged, IpcCharge, IpcPayer, IpcUsage, PrivateBacking, assert_recount,
};
use crate::objects::{Object, close_kernel_handle, drop_reference, with_objects};
use crate::process::{self, usermode::UserContext};

pub(crate) static LOCAL_CALL_STARTS: AtomicUsize = AtomicUsize::new(0);

static WATCH_SETTLEMENT: AtomicU32 = AtomicU32::new(0);
static SAW_PAYLOAD_STEP: AtomicBool = AtomicBool::new(false);
static SETTLED_MEMORY: AtomicU64 = AtomicU64::new(0);

pub(crate) fn reaper_payload_step(id: ObjectId, pending: Option<crate::objects::jobs::JobId>) {
    if WATCH_SETTLEMENT.load(Ordering::Relaxed) == id.to_raw() {
        assert!(
            pending.is_some(),
            "payload refund must keep the queue in the work item"
        );
        SAW_PAYLOAD_STEP.store(true, Ordering::Relaxed);
    }
}

pub(crate) fn reaper_settled(arena: &crate::objects::ObjectArena, id: ObjectId) {
    if WATCH_SETTLEMENT.load(Ordering::Relaxed) == id.to_raw() {
        let payer = arena.process_job(id).expect("settled process");
        let info = arena.job_info(payer).expect("settled process job");
        SETTLED_MEMORY.store(info.memory, Ordering::Relaxed);
    }
}

static WATCH_ROOT: AtomicU64 = AtomicU64::new(0);
static WATCH_QUEUES: AtomicBool = AtomicBool::new(false);
static MAX_QUEUE_BYTES: AtomicUsize = AtomicUsize::new(0);
static WATCH_NATIVE_CHAIN: AtomicUsize = AtomicUsize::new(0);
static OLDER_REFERENCE: AtomicU32 = AtomicU32::new(0);
static WATCH_WAIT_SET: AtomicBool = AtomicBool::new(false);
static DETACHED_WAIT_SET_BYTES: AtomicUsize = AtomicUsize::new(0);

/// Checks that a detached wait set stays charged until `set.free()` drops it.
pub(crate) fn before_wait_set_free(
    set: &crate::objects::jobs::Record<crate::objects::wait_set::WaitSet>,
) {
    if WATCH_WAIT_SET.load(Ordering::Relaxed) {
        let [record] = set.as_ref();
        let detached_wait_set_bytes = record.backing_bytes();
        assert_recount(PrivateBacking {
            detached_wait_set_bytes,
            ..PrivateBacking::default()
        });
        DETACHED_WAIT_SET_BYTES.store(detached_wait_set_bytes, Ordering::Relaxed);
    }
}

pub(crate) fn before_queue_release(queue: &DetachedQueue) {
    if WATCH_QUEUES.load(Ordering::Relaxed) {
        let detached_queue_bytes = queue.chain_backing_bytes();
        assert_recount(PrivateBacking::default());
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
    let heap = || {
        memory::stats().expect("memory stats").heap_used
            - with_objects(|arena, _| arena.queue_recount.registry_bytes())
    };
    let initial_heap = heap();
    let mut checks = Checks::new("jobs-root");

    detached_queues(&mut checks, baseline);
    charge_outlives_backing(&mut checks);
    process_control(&mut checks);
    space_control(&mut checks);
    detached_native_queues(&mut checks, baseline);
    pair_lifetime(&mut checks, baseline);
    pair_syscalls(&mut checks, baseline);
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
        crate::objects::PROCESS_BYTES + address_space::ROOT_BYTES + draft.handle_backing();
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
            (assert_recount(PrivateBacking::default()), heap()),
            (baseline, initial_heap),
        );
    let baseline = shared_pages(&mut checks, baseline);
    canceled_creation(&mut checks, baseline);
    quota_waitset_prepaid(&mut checks, baseline);
    failed_growth_leaves_nothing_behind(&mut checks, baseline);
    unmap_whole_at_quota(&mut checks, baseline);
    // Last, because growing registries keep their installed backing.
    let after_roots = root_and_range_cross_old_limit(&mut checks, baseline);
    let after_slabs = scheduler_slab_growth_and_refusal(&mut checks, after_roots);
    member_chunk_charges(&mut checks, after_slabs);
    job_tree(&mut checks, after_slabs);
    job_processes(&mut checks, after_slabs);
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

fn message(payload: Payload, transfer: Option<Transfer>) -> NativeMessage {
    let mut transfers = [Transfer::default(); MESSAGE_HANDLES];
    if let Some(transfer) = transfer {
        let [first, ..] = &mut transfers;
        *first = transfer;
    }
    NativeMessage {
        payload,
        transfers,
        count: usize::from(transfer.is_some()),
        sender_label: 0,
    }
}

/// The owner of a message buffer relies on this order.
fn charge_outlives_backing(checks: &mut Checks) {
    struct Backing<'a>(&'a AtomicUsize);

    impl Drop for Backing<'_> {
        fn drop(&mut self) {
            self.0.store(ipc::payload_bytes(), Ordering::Relaxed);
        }
    }

    let seen = AtomicUsize::new(0);
    let [charge] = IpcCharge::reserve([(IpcPayer::ROOT, IpcUsage::payload(64))]).expect("a charge");
    drop(Charged {
        value: Backing(&seen),
        charge,
    });
    checks
        .check("a message is charged until its memory is freed")
        .equals((seen.into_inner(), ipc::payload_bytes()), (64, 0));
}

fn detached_native_queues(checks: &mut Checks, baseline: Totals) {
    let ((reader, writer, peers), (parent, older, nested), (pair_bytes, queue_bytes)) =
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
            let payer = IpcPayer::of(arena, parent);
            let [payload, nested_payload] =
                [(); 2].map(|()| Payload::allocate(payer.clone(), 32).expect("message payload"));
            arena
                .retain(parent)
                .expect("a writer reference keeps the parent alive");
            ipc::add_copy(arena, (parent, Rights::WRITE), ipc::ReferencePlace::Table);
            let writer = handles
                .insert(Access::new(ObjectKind::Channel, Rights::WRITE), parent)
                .expect("a writer beside the reader");
            handles
                .close(arena, child)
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
                .with_queue_mut(|queue| {
                    queue.push_back(message(nested_payload, Some(marker(nested))));
                })
                .expect("child queue");
            let child_transfer = Transfer {
                id: child_id,
                kind: ObjectKind::Channel,
                rights,
            };
            let parent_end = ipc::endpoint_mut(arena, parent).expect("parent endpoint");
            parent_end.add_holds(1);
            let queue_bytes = parent_end
                .with_queue_mut(|queue| {
                    for _ in 1..QUEUE_MESSAGES {
                        queue.push_back(message(Payload::EMPTY, None));
                        assert!(queue.pop_front().is_some());
                    }
                    queue.push_back(message(Payload::EMPTY, Some(marker(older))));
                    queue.push_back(message(Payload::EMPTY, Some(child_transfer)));
                    queue.push_back(message(payload, None));
                    queue.backing_bytes()
                })
                .expect("parent queue");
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
                (bytes, queue_bytes),
            )
        });

    let installed = assert_recount(PrivateBacking::default());
    assert_eq!(
        installed.committed,
        baseline
            .committed
            .checked_add(Usage::memory(2 * pair_bytes + 2 * 32))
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
            .checked_add(Usage::memory(2 * pair_bytes))
            .expect("both pairs stay charged"),
    );
    with_objects(|arena, _| {
        let endpoint = ipc::endpoint(arena, parent).expect("the writer keeps the endpoint");
        assert_eq!(
            endpoint.backing_bytes(),
            pair_bytes,
            "draining returned the prepaid ring"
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

fn pair_lifetime(checks: &mut Checks, baseline: Totals) {
    for reverse in [false, true] {
        for leave_unread in [false, true] {
            let (dead, live, live_id, (dead_carried, live_carried), (pair_bytes, queue_bytes)) =
                with_objects(|arena, handles| {
                    let limits = Some(Limits {
                        bytes: 64,
                        handles: 1,
                    });
                    let (first, second) =
                        ipc::open_pair(arena, handles, limits).expect("native pair");
                    let (dead, live) = if reverse {
                        (second, first)
                    } else {
                        (first, second)
                    };
                    let (_, _, dead_id) = handles.resolve(dead).expect("the first end to retire");
                    let (_, _, live_id) = handles.resolve(live).expect("the surviving end");
                    let payer = IpcPayer::of(arena, dead_id);
                    let dead_carried =
                        leave_unread.then(|| arena.insert(Object::KernelTask).expect("dead carry"));
                    let live_carried =
                        leave_unread.then(|| arena.insert(Object::KernelTask).expect("live carry"));
                    let dead_payload = leave_unread.then(|| {
                        Payload::allocate(payer.clone(), 32).expect("dead unread payload")
                    });
                    let live_payloads = [(); QUEUE_MESSAGES]
                        .map(|()| Payload::allocate(payer.clone(), 32).expect("payload"));
                    let retired = ipc::endpoint(arena, dead_id).expect("owned endpoint");
                    let survivor = ipc::endpoint(arena, live_id).expect("owned peer");
                    let queue_bytes = retired
                        .with_queue_mut(|queue| {
                            if let (Some(id), Some(payload)) = (dead_carried, dead_payload) {
                                queue.push_back(message(
                                    payload,
                                    Some(Transfer {
                                        id,
                                        kind: ObjectKind::Task,
                                        rights: Rights::NONE,
                                    }),
                                ));
                            }
                            queue.backing_bytes()
                        })
                        .expect("native queue");
                    survivor
                        .with_queue_mut(|queue| {
                            for (index, payload) in live_payloads.into_iter().enumerate() {
                                let transfer =
                                    (index == 0).then_some(live_carried).flatten().map(|id| {
                                        Transfer {
                                            id,
                                            kind: ObjectKind::Task,
                                            rights: Rights::NONE,
                                        }
                                    });
                                queue.push_back(message(payload, transfer));
                            }
                        })
                        .expect("native queue");
                    (
                        dead,
                        live,
                        live_id,
                        (dead_carried, live_carried),
                        (
                            retired.backing_bytes() + survivor.backing_bytes(),
                            queue_bytes,
                        ),
                    )
                });
            let paid = assert_recount(PrivateBacking::default());
            let live_payload_bytes = QUEUE_MESSAGES * 32;
            let dead_payload_bytes = usize::from(leave_unread) * 32;
            assert_eq!(
                paid.committed,
                baseline
                    .committed
                    .checked_add(Usage::memory(
                        pair_bytes + live_payload_bytes + dead_payload_bytes
                    ))
                    .expect("pair and payload charges"),
            );

            MAX_QUEUE_BYTES.store(0, Ordering::Relaxed);
            WATCH_QUEUES.store(leave_unread, Ordering::Relaxed);
            close_kernel_handle(dead).expect("retire one end");
            WATCH_QUEUES.store(false, Ordering::Relaxed);
            assert!(dead_carried.is_none_or(|id| !process::is_live(id)));
            if leave_unread {
                assert_eq!(MAX_QUEUE_BYTES.load(Ordering::Relaxed), queue_bytes);
            }
            let after_first = assert_recount(PrivateBacking::default());
            assert_eq!(
                after_first.committed,
                baseline
                    .committed
                    .checked_add(Usage::memory(pair_bytes + live_payload_bytes))
                    .expect("survivor keeps pair and unread payloads charged"),
            );
            with_objects(|arena, _| {
                let end = ipc::endpoint(arena, live_id).expect("the other end survives");
                assert!(!ipc::peer_has_reader(arena, end) && !ipc::peer_has_writer(arena, end));
                assert_eq!(end.backing_bytes(), pair_bytes);
                if !leave_unread {
                    for _ in 0..QUEUE_MESSAGES {
                        assert!(end.pop_message().is_some());
                    }
                    assert!(end.pop_message().is_none());
                }
            });
            if !leave_unread {
                assert_eq!(ipc::payload_bytes(), 0);
                assert_eq!(
                    assert_recount(PrivateBacking::default()).committed,
                    baseline
                        .committed
                        .checked_add(Usage::memory(pair_bytes))
                        .expect("drained survivor keeps pair charged"),
                );
            }

            MAX_QUEUE_BYTES.store(0, Ordering::Relaxed);
            WATCH_QUEUES.store(leave_unread, Ordering::Relaxed);
            close_kernel_handle(live).expect("retire the survivor");
            WATCH_QUEUES.store(false, Ordering::Relaxed);
            assert!(live_carried.is_none_or(|id| !process::is_live(id)));
            if leave_unread {
                assert_eq!(MAX_QUEUE_BYTES.load(Ordering::Relaxed), queue_bytes);
            }
            assert_eq!(ipc::payload_bytes(), 0);
            assert_eq!(assert_recount(PrivateBacking::default()), baseline);
        }

        // Retiring an end by bare reference must still clear peer rights in mark_closed.
        let (dead_id, live, live_id, pair_bytes) = with_objects(|arena, handles| {
            let limits = Some(Limits {
                bytes: 64,
                handles: 1,
            });
            let (first, second) = ipc::open_pair(arena, handles, limits).expect("native pair");
            let (dead, live) = if reverse {
                (second, first)
            } else {
                (first, second)
            };
            let (_, _, dead_id) = handles.resolve(dead).expect("bare-retired end");
            let (_, _, live_id) = handles.resolve(live).expect("surviving end");
            let pair_bytes = ipc::endpoint(arena, dead_id)
                .expect("dead end")
                .backing_bytes()
                + ipc::endpoint(arena, live_id)
                    .expect("live end")
                    .backing_bytes();
            handles
                .close(arena, dead)
                .expect("drop table slot without withdrawing rights");
            (dead_id, live, live_id, pair_bytes)
        });
        let paid = assert_recount(PrivateBacking::default());
        crate::objects::release(&[dead_id]);
        assert_eq!(assert_recount(PrivateBacking::default()), paid);
        with_objects(|arena, _| {
            let survivor = ipc::endpoint(arena, live_id).expect("peer survives bare retirement");
            assert!(!ipc::peer_has_reader(arena, survivor));
            assert!(!ipc::peer_has_writer(arena, survivor));
            assert!(ipc::readable(arena, survivor));
            assert!(ipc::writable(arena, survivor));
            assert_eq!(survivor.backing_bytes(), pair_bytes);
        });
        close_kernel_handle(live).expect("retire surviving end");
        assert_eq!(assert_recount(PrivateBacking::default()), baseline);
    }
    checks
        .check("either surviving end keeps both rings charged")
        .equals(assert_recount(PrivateBacking::default()), baseline);
}

fn pair_syscalls(checks: &mut Checks, baseline: Totals) {
    use abi::AxiomError;

    let (mut proxy, _) = msg::current(&[]);
    let all = Conditions::READABLE | Conditions::WRITABLE | Conditions::CLOSED;

    for reverse in [false, true] {
        let before_pair = assert_recount(PrivateBacking::default());
        let (first, second) = msg::pair(&mut proxy, 64, 1);
        let pair_open = assert_recount(PrivateBacking::default());
        assert!(pair_open.committed.memory > before_pair.committed.memory);
        let (dead, live) = if reverse {
            (second, first)
        } else {
            (first, second)
        };

        assert_eq!(msg::receive(&mut proxy, live, 64, 1), Err(AxiomError::Busy));
        assert_eq!(
            msg::poll(&mut proxy, dead, Conditions::WRITABLE),
            msg::holds(Conditions::WRITABLE)
        );
        assert_eq!(msg::query(&mut proxy, live).expect("live info").flags, 0);
        assert_eq!(assert_recount(PrivateBacking::default()), pair_open);

        for index in 0..QUEUE_MESSAGES {
            let body = [u8::try_from(index + 1).expect("small index"); 32];
            assert_eq!(msg::send(&mut proxy, dead, &body, &[]), Ok(0));
            let expected = pair_open
                .committed
                .checked_add(Usage::memory((index + 1) * 32))
                .expect("payload charges");
            assert_eq!(
                assert_recount(PrivateBacking::default()).committed,
                expected
            );
            assert_eq!(ipc::payload_bytes(), (index + 1) * 32);
        }

        let extra = [0xAA; 32];
        assert_eq!(
            msg::send(&mut proxy, dead, &extra, &[]),
            Err(AxiomError::Busy)
        );
        assert_eq!(
            msg::poll(&mut proxy, dead, Conditions::WRITABLE),
            Err(AxiomError::TimedOut)
        );
        assert_eq!(
            msg::poll(&mut proxy, live, Conditions::READABLE),
            msg::holds(Conditions::READABLE)
        );
        let full = assert_recount(PrivateBacking::default());

        let (popped, handles, _) = msg::receive(&mut proxy, live, 64, 1).expect("pop one");
        assert_eq!(popped, [1u8; 32]);
        assert!(handles.is_empty());
        assert_eq!(
            msg::poll(&mut proxy, dead, Conditions::WRITABLE),
            msg::holds(Conditions::WRITABLE)
        );
        assert_eq!(
            assert_recount(PrivateBacking::default()).committed,
            pair_open
                .committed
                .checked_add(Usage::memory((QUEUE_MESSAGES - 1) * 32))
                .expect("remaining payloads"),
        );
        assert_eq!(msg::send(&mut proxy, dead, &extra, &[]), Ok(0));
        assert_eq!(
            msg::poll(&mut proxy, dead, Conditions::WRITABLE),
            Err(AxiomError::TimedOut)
        );
        assert_eq!(assert_recount(PrivateBacking::default()), full);

        let unread = [0x55; 32];
        assert_eq!(msg::send(&mut proxy, live, &unread, &[]), Ok(0));
        let both = assert_recount(PrivateBacking::default());
        assert_eq!(both.committed.memory - full.committed.memory, 32);

        proxy.close(dead).expect("close peer");
        assert_eq!(assert_recount(PrivateBacking::default()), full);
        assert_eq!(
            msg::query(&mut proxy, live).expect("survivor info").flags,
            PEER_HAS_NO_READER
        );
        assert_eq!(msg::poll(&mut proxy, live, all), msg::holds(all));
        assert_eq!(
            msg::send(&mut proxy, live, b"after", &[]),
            Err(AxiomError::PeerClosed)
        );
        assert_eq!(assert_recount(PrivateBacking::default()), full);

        let expected_bodies = [[2u8; 32], [3u8; 32], [4u8; 32], extra];
        for (step, expected_body) in expected_bodies.into_iter().enumerate() {
            let (body, handles, _) = msg::receive(&mut proxy, live, 64, 1).expect("drain survivor");
            assert_eq!(body, expected_body);
            assert!(handles.is_empty());
            let left = (QUEUE_MESSAGES - 1 - step) * 32;
            assert_eq!(ipc::payload_bytes(), left);
            assert_eq!(
                assert_recount(PrivateBacking::default()).committed,
                pair_open
                    .committed
                    .checked_add(Usage::memory(left))
                    .expect("remaining survivor payloads"),
            );
        }

        assert_eq!(assert_recount(PrivateBacking::default()), pair_open);
        assert_eq!(
            msg::receive(&mut proxy, live, 64, 1),
            Err(AxiomError::PeerClosed)
        );
        assert_eq!(
            msg::send(&mut proxy, live, b"after", &[]),
            Err(AxiomError::PeerClosed)
        );
        assert_eq!(msg::poll(&mut proxy, live, all), msg::holds(all));
        assert_eq!(
            msg::query(&mut proxy, live)
                .expect("drained survivor info")
                .flags,
            PEER_HAS_NO_READER
        );
        assert_eq!(assert_recount(PrivateBacking::default()), pair_open);

        proxy.close(live).expect("close survivor");
        assert_eq!(assert_recount(PrivateBacking::default()), before_pair);
    }

    drop(proxy);
    checks
        .check("native pair syscalls preserve full-queue, post-close behavior and charges")
        .equals(assert_recount(PrivateBacking::default()), baseline);
}

fn shared_pages(checks: &mut Checks, baseline: Totals) -> Totals {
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
        kernel
            .close(arena, handle)
            .expect("move the original handle");
        process::with_handles(arena, creator_id, |_, handles| {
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
    let expected = Totals {
        reserved: baseline.reserved,
        committed: baseline
            .committed
            .checked_add(Usage::memory(process::usermode::KERNEL_STACK_BYTES))
            .expect("second cached stack fits"),
    };
    let after = assert_recount(PrivateBacking::default());
    checks
        .check("one backing outlives its creator and inaccessible ranges need no tables")
        .equals(after, expected);
    after
}

/// A process pays for its control next to its record.
fn process_control(checks: &mut Checks) {
    use crate::objects::{HandleState, PROCESS_BYTES, Process};

    let heap = || memory::stats().expect("memory stats").heap_used;
    let before = heap();
    let control = HandleState::allocate((crate::objects::jobs::JobId::Root, IpcPayer::ROOT))
        .expect("a process control");
    let held = heap() - before;
    drop(control);
    checks
        .check("a process is charged what the heap gives its control")
        .equals(
            (size_of::<Process>() + held, heap()),
            (PROCESS_BYTES, before),
        );
}

/// An address space pays for its control next to its root frame.
fn space_control(checks: &mut Checks) {
    let heap = || memory::stats().expect("memory stats").heap_used;
    let before = heap();
    let draft = Unpublished::new().expect("an address-space control");
    let held = heap() - before;
    drop(draft);
    checks
        .check("an address space is charged what the heap gives its control")
        .equals(
            (held, heap()),
            (
                address_space::ROOT_BYTES - memory::frame::FRAME_BYTES,
                before,
            ),
        );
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

fn quota_waitset_prepaid(checks: &mut Checks, baseline: Totals) {
    use crate::objects::{close_process_handle, wait_set};
    use abi::conditions::Conditions;

    const CAPACITY: u16 = 132;
    let process = UserContext::new().expect("wait-set owner");
    let owner = process::object_id(process.handle()).expect("owner id");
    let (near, far) = with_objects(|arena, _| {
        process::with_handles(arena, owner, |arena, handles| {
            ipc::open_pair(arena, handles, None)
        })
    })
    .expect("watched channel pair");
    let watched_id = with_objects(|arena, _| {
        process::with_handles(arena, owner, |_, handles| {
            let (_, _, id) = handles.resolve(near)?;
            Ok::<_, abi::AxiomError>(id)
        })
    })
    .expect("channel object id");

    // The first set may grow the handle table. The second one allocates only itself.
    for is_measured in [false, true] {
        let usage = || {
            let heap = memory::stats().expect("memory stats").heap_used;
            let charged = assert_recount(PrivateBacking::default()).committed.memory;
            (heap, charged)
        };
        let (heap, charged) = usage();
        let set = with_objects(|arena, _| {
            process::with_handles(arena, owner, |arena, handles| {
                wait_set::create(arena, handles, (owner, 1))
            })
        })
        .expect("create a wait set with one entry");
        let (heap_now, charged_now) = usage();
        if is_measured {
            assert_eq!(
                charged_now - charged,
                heap_now - heap,
                "a wait set with one entry charges what the heap gives it"
            );
        }

        let released = with_objects(|arena, _| close_process_handle(arena, owner, set))
            .expect("close the small set");
        let Some(crate::objects::Ending::WaitSet(id)) = released.finish() else {
            panic!("the last handle of a wait set closes it");
        };
        wait_set::finish_closed(id).expect("finish closing the small set");
        if is_measured {
            assert_eq!(usage(), (heap, charged), "the small set returns its memory");
        }
    }

    let before = assert_recount(PrivateBacking::default());
    let heap_before = memory::stats().expect("memory stats").heap_used;
    let set_handle = with_objects(|arena, _| {
        process::with_handles(arena, owner, |arena, handles| {
            wait_set::create(arena, handles, (owner, CAPACITY))
        })
    })
    .expect("create wait set");
    let set_id = with_objects(|arena, _| {
        process::with_handles(arena, owner, |_, handles| {
            let (_, _, id) = handles.resolve(set_handle)?;
            Ok::<_, abi::AxiomError>(id)
        })
    })
    .expect("wait-set object id");

    let heap_created = memory::stats().expect("memory stats").heap_used;
    let expected_bytes = heap_created - heap_before;
    let created = assert_recount(PrivateBacking::default());
    assert_eq!(
        created.committed.memory - before.committed.memory,
        expected_bytes,
        "wait set charges its record and full prepaid entry and timer capacity"
    );
    assert_eq!(created.committed.pinned, before.committed.pinned);
    assert_eq!(created.reserved, before.reserved);

    // Fill all 132 slots (4 object watches + 128 timers) and edit one: zero extra charge.
    with_objects(|arena, _| {
        let watch = ::wait_set::Watch {
            handle: near,
            object: watched_id,
            key: 1,
            conditions: Some(Conditions::READABLE),
            is_once: false,
            is_polled: false,
        };
        for _ in 0..4 {
            wait_set::add(arena, set_id, (watch, false)).expect("add watch");
        }
        let mut last_timer = 0;
        for key in 0..128u64 {
            last_timer = ::wait_set::add_timer(
                &mut wait_set::Sets(arena),
                set_id,
                ::wait_set::Timer {
                    key,
                    due: u64::MAX,
                    period: 0,
                },
            )
            .expect("add timer");
        }
        assert!(wait_set::remove(arena, (set_id, last_timer)));
        ::wait_set::add_timer(
            &mut wait_set::Sets(arena),
            set_id,
            ::wait_set::Timer {
                key: 999,
                due: u64::MAX,
                period: 0,
            },
        )
        .expect("re-add timer");
    });
    assert_eq!(
        assert_recount(PrivateBacking::default()),
        created,
        "adding and removing wait-set entries adds no charge"
    );

    // Close the last handle: the set stays charged on CLOSED across all take-apart steps.
    let released = with_objects(|arena, _| close_process_handle(arena, owner, set_handle))
        .expect("close wait set");
    assert!(matches!(
        released.finish(),
        Some(crate::objects::Ending::WaitSet(id)) if id == set_id
    ));
    assert_eq!(
        assert_recount(PrivateBacking::default()),
        created,
        "closed wait set stays charged after its handle is gone"
    );

    for _ in 0..2 {
        let stepped = with_objects(|arena, _| wait_set::step(arena));
        assert!(
            matches!(stepped, Some(None)),
            "132 entries need three 64-entry steps"
        );
        assert_eq!(
            assert_recount(PrivateBacking::default()),
            created,
            "partially emptied closed set keeps its full charge"
        );
    }

    DETACHED_WAIT_SET_BYTES.store(0, Ordering::Relaxed);
    WATCH_WAIT_SET.store(true, Ordering::Relaxed);
    wait_set::finish_closed(set_id).expect("finish closing set");
    WATCH_WAIT_SET.store(false, Ordering::Relaxed);
    let after_free = assert_recount(PrivateBacking::default());
    let heap_after = memory::stats().expect("memory stats").heap_used;

    let close_pair = |handle| {
        with_objects(|arena, _| close_process_handle(arena, owner, handle))
            .expect("close channel end")
            .finish();
    };
    close_pair(near);
    close_pair(far);
    drop(process);

    checks
        .check("wait-set capacity is prepaid and refunded only after heap deallocation")
        .equals(
            (
                DETACHED_WAIT_SET_BYTES.load(Ordering::Relaxed),
                after_free,
                heap_after,
                assert_recount(PrivateBacking::default()),
            ),
            (expected_bytes, before, heap_before, baseline),
        );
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
        let state = arena
            .get(space)
            .expect("space")
            .as_address_space()
            .expect("as");
        (state.mappings().ranges(), state.mappings().backing_bytes())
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

    // Reserve one control-sized block before draining so the first call fails
    // on the control and the second reaches root-registry growth.
    let fixed = memory::FixedHeap::new();
    let mut control_room = alloc::vec::Vec::<u64>::new();
    control_room
        .try_reserve_exact(32)
        .expect("room for one space control");
    control_room.resize(32, 0);
    let pressure = drain_fixed_heap();
    let control_err = address_space::create();
    let control_capacity = memory::root_registry_capacity();
    let after_control_err = assert_recount(PrivateBacking::default());

    drop(control_room);
    let root_err = address_space::create();
    drop(pressure);
    drop(fixed);

    checks
        .check("a refused space control leaves no charge or table change behind")
        .equals(
            (control_err, control_capacity, after_control_err),
            (Err(abi::AxiomError::OutOfMemory), 32, before_root),
        );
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

fn root_and_range_cross_old_limit(checks: &mut Checks, baseline: Totals) -> Totals {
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
    let after = assert_recount(PrivateBacking::default());
    checks
        .check("roots and ranges cross their old limits with exact accounting")
        .equals(after, expected);
    after
}

fn scheduler_slab_growth_and_refusal(checks: &mut Checks, baseline: Totals) -> Totals {
    use crate::scheduler;

    let before_cached = process::usermode::spare_stack_count();
    assert_eq!(scheduler::installed_slabs(), 1);
    let holder = UserContext::new().expect("first process");
    let holder_id = process::object_id(holder.handle()).expect("process id");
    let mut created = alloc::vec::Vec::new();
    while scheduler::allocated_slots() < scheduler::SLAB_THREADS {
        let thread = with_objects(|arena, _| {
            process::create_thread(
                (arena, None),
                (holder_id, holder_id),
                abi::process::Name::EMPTY,
            )
        })
        .expect("fill first scheduler slab");
        created.push(thread);
    }
    let full_slab = assert_recount(PrivateBacking::default());

    let before_refusals = scheduler::slab_alloc_refusals();
    scheduler::refuse_slab_alloc(true);
    let refused = UserContext::new();
    scheduler::refuse_slab_alloc(false);
    assert!(refused.is_err());
    assert_eq!(
        scheduler::slab_alloc_refusals(),
        before_refusals + 1,
        "the refusal must reach stage_slab"
    );
    assert_eq!(scheduler::installed_slabs(), 1);
    let after_refusal = assert_recount(PrivateBacking::default());
    assert_eq!(after_refusal.reserved, full_slab.reserved);
    assert_eq!(
        after_refusal.committed.memory,
        full_slab.committed.memory + process::usermode::KERNEL_STACK_BYTES
    );

    // Crossing the 16-slot slab installs the second slab and accounts for every byte.
    let extra = UserContext::new().expect("second slab process");
    assert_eq!(scheduler::installed_slabs(), 2);
    assert_recount(PrivateBacking::default());

    drop(extra);
    with_objects(|arena, _| {
        for thread in created {
            process::stop_created(arena, holder_id, thread);
        }
    });
    drop(holder);

    let retained_delta = (process::usermode::spare_stack_count() - before_cached)
        * process::usermode::KERNEL_STACK_BYTES;
    let cached_expected = Totals {
        reserved: baseline.reserved,
        committed: baseline
            .committed
            .checked_add(Usage::memory(scheduler::Slab::BYTES + retained_delta))
            .expect("retained slab and stack cache fit"),
    };
    assert_eq!(assert_recount(PrivateBacking::default()), cached_expected);
    assert!(process::usermode::drain_spare_stacks() >= process::usermode::SPARE_STACKS);
    assert_eq!(process::usermode::spare_stack_count(), 0);
    let drained_expected = Totals {
        reserved: baseline.reserved,
        committed: Usage::memory(
            baseline.committed.memory + scheduler::Slab::BYTES
                - before_cached * process::usermode::KERNEL_STACK_BYTES,
        ),
    };
    let final_totals = assert_recount(PrivateBacking::default());
    checks
        .check("scheduler slab growth and failed-growth rollback keep exact charges")
        .equals(final_totals, drained_expected);
    final_totals
}

fn member_chunk_charges(checks: &mut Checks, baseline: Totals) {
    let holder = UserContext::new().expect("holder process");
    let pid = process::object_id(holder.handle()).expect("process id");
    let make = || {
        with_objects(|arena, _| {
            process::create_thread((arena, None), (pid, pid), abi::process::Name::EMPTY)
        })
    };
    let mut created: alloc::vec::Vec<_> = (0..15).map(|_| make().expect("chunk 0")).collect();
    let at_16 = assert_recount(PrivateBacking::default());
    created.push(make().expect("chunk 1"));
    let at_17 = assert_recount(PrivateBacking::default());
    assert!(
        at_17.committed.memory
            >= at_16.committed.memory + crate::objects::ProcessLocal::MEMBER_CHUNK_BYTES
    );

    with_objects(|arena, _| {
        created
            .into_iter()
            .for_each(|t| process::stop_created(arena, pid, t))
    });
    drop(holder);
    process::usermode::drain_spare_stacks();
    checks
        .check("member chunk charges grow at 17 threads and refund when the process is gone")
        .equals(assert_recount(PrivateBacking::default()), baseline);
}

fn job_tree(checks: &mut Checks, baseline: Totals) {
    use crate::objects::jobs::JobId;
    use abi::AxiomError;
    use abi::job::{JobLimits, POLICY_ALL, POLICY_EXECUTE};

    let mk = |p, l, pol| with_objects(|a, _| a.create_job(p, (l, pol)));
    let recount = |extra: &[_]| {
        assert_recount(PrivateBacking {
            extra_charges: extra,
            ..PrivateBacking::default()
        })
    };
    let live_jobs = || crate::objects::stats().live(ObjectKind::Job);
    let committed = |b| Totals {
        reserved: Usage::memory(0),
        committed: Usage::memory(b),
    };

    let mut chain = [ObjectId::from_raw(0); 7];
    let mut parent = JobId::Root;
    for slot in &mut chain {
        *slot = mk(parent, JobLimits::UNLIMITED, POLICY_ALL).expect("depth <= 8");
        parent = JobId::Child(*slot);
    }
    let ninth = mk(parent, JobLimits::UNLIMITED, POLICY_ALL);
    let tight = mk(
        JobId::Root,
        JobLimits {
            memory: 4096,
            ..JobLimits::UNLIMITED
        },
        POLICY_ALL,
    );
    let _ = recount(&[]);
    checks
        .check("job chain reaches depth 8 and refuses depth 9 and tight limits")
        .equals(
            (ninth, tight),
            (Err(AxiomError::Unsupported), Err(AxiomError::Unsupported)),
        );

    let [d2, d3, d4] = [chain[0], chain[1], chain[2]].map(JobId::Child);
    let sib_id = mk(d2, JobLimits::UNLIMITED, POLICY_EXECUTE).expect("sibling");
    let sib = JobId::Child(sib_id);
    assert_eq!(
        mk(sib, JobLimits::UNLIMITED, POLICY_ALL),
        Err(AxiomError::AccessDenied)
    );

    let targets = [JobId::Root, d2, d3, d4, sib];
    let mem = || with_objects(|a, _| targets.map(|j| a.job_info(j).expect("info").memory));
    let [b0, b1, b2, b3, b4] = mem();
    let (charge, ipc) = with_objects(|a, _| {
        let res = a.reserve_charge_in(d3, 512);
        let charge = a.commit_charge(res);
        let [ipc] = IpcCharge::reserve([(a.ipc_payer(d3), IpcUsage::payload(128))]).expect("ipc");
        (charge, ipc)
    });
    let _ = recount(&[(d3, committed(512), IpcUsage::payload(128))]);
    checks
        .check("a memory charge and IPC charge at depth 3 appear in every ancestor only")
        .equals(mem(), [b0 + 640, b1 + 640, b2 + 640, b3, b4]);
    drop(ipc);
    with_objects(|a, _| a.give_back(charge));

    let held = with_objects(|a, _| {
        let res = a.reserve_charge_in(sib, 256);
        a.commit_charge(res)
    });
    crate::objects::release(&[sib_id]);
    let _ = recount(&[(sib, committed(256), IpcUsage::default())]);
    let alive_held = live_jobs();
    with_objects(|a, _| a.give_back(held));
    checks
        .check("a job outlives its last handle while a charge lives and frees on refund")
        .equals((alive_held, live_jobs()), (8, 7));

    crate::objects::release(&chain[..6]);
    assert_eq!(live_jobs(), 7);
    let _ = recount(&[]);
    crate::objects::release(&[chain[6]]);
    checks
        .check("releasing depth 8 cascades across 7 empty ancestors back to baseline")
        .equals((live_jobs(), recount(&[])), (0, baseline));
}

fn job_processes(checks: &mut Checks, baseline: Totals) {
    use super::proxy::{DATA, PATH_A, Proxy, raw};
    use crate::objects::jobs::JobId;
    use crate::scheduler::{self, Block, ThreadState};
    use abi::channel::{CallRequest, FOREVER};
    use abi::job::{JobLimits, POLICY_ALL};
    use abi::process::{Name, ProcessCreated, ProcessRequest};
    use abi::{AxiomError, syscall, version, wait_set::SetEntry};

    let mk =
        |p| with_objects(|a, _| a.create_job(p, (JobLimits::UNLIMITED, POLICY_ALL))).expect("job");
    let info = |j| with_objects(|a, _| a.job_info(j).expect("info"));
    let live_jobs = || crate::objects::stats().live(ObjectKind::Job);
    let recount = || assert_recount(PrivateBacking::default());
    let d2_id = mk(JobId::Root);
    let (d3_id, sb_id) = (mk(JobId::Child(d2_id)), mk(JobId::Child(d2_id)));
    let [d2, d3, sb] = [d2_id, d3_id, sb_id].map(JobId::Child);
    let sb_base = info(sb).memory;

    let (mut p, _) = Proxy::in_job(d3, &[]);
    let rw = u64::from((Rights::READ | Rights::WRITE).bits());
    let before = [d3, d2, sb].map(|job| info(job).memory);
    let memory = p
        .call(syscall::MEMORY_CREATE, [user::PAGE_SIZE, rw, 0, 0, 0])
        .expect("mem");
    let bytes = user::PAGE_SIZE
        + (size_of::<memory::frame::Frame>() + crate::objects::ObjectArena::SLOT_BYTES) as u64;
    assert_eq!(
        [d3, d2, sb].map(|job| info(job).memory),
        [before[0] + bytes, before[1] + bytes, before[2]]
    );
    p.close(Handle::from_raw(
        u32::try_from(memory).expect("handle fits"),
    ))
    .expect("close memory");
    assert_eq!([d3, d2, sb].map(|job| info(job).memory), before);

    p.call(syscall::THREAD_CREATE, [0; 5]).expect("thread");
    let (c1, c2) = msg::pair(&mut p, 128, 1);
    msg::send(&mut p, c1, &[7u8; 64], &[]).expect("msg");
    let ws = p
        .call(syscall::WAIT_SET_CREATE, [4, 0, 0, 0, 0])
        .expect("ws");
    let w = SetEntry {
        handle: raw(c2),
        conditions: Conditions::READABLE.bits(),
        ..SetEntry::default()
    };
    p.write(PATH_A, &w.encode());
    p.call(syscall::WAIT_SET_ADD, [ws, PATH_A, 0, 0, 0])
        .expect("ws add");
    MAX_QUEUE_BYTES.store(0, Ordering::Relaxed);
    WATCH_QUEUES.store(true, Ordering::Relaxed);
    p.close(c2)
        .expect("detach child job queue with an unread payload");
    WATCH_QUEUES.store(false, Ordering::Relaxed);
    assert_ne!(MAX_QUEUE_BYTES.load(Ordering::Relaxed), 0);

    let before_child = info(d3).memory;
    let req = ProcessRequest {
        job: 0,
        fault_port: 0,
        version: version::CURRENT,
        flags: 0,
        name: Name::EMPTY,
    }
    .encode();
    let spawn_empty = |p: &mut Proxy| {
        p.write(PATH_A, &req);
        p.call(syscall::PROCESS_CREATE, [PATH_A, DATA, 0, 0, 0])
            .expect("child");
        let mut out = [0u8; ProcessCreated::SIZE];
        p.read(DATA, &mut out);
        ProcessCreated::decode(&out).expect("created")
    };
    let k1 = spawn_empty(&mut p);
    assert_eq!([d3, d2, sb].map(|j| info(j).processes), [2, 2, 0]);
    assert!(info(d3).memory > before_child);
    let _ = recount();
    let bad = [raw(k1.process), DATA, 0, PATH_A, 0];
    assert!(p.call(syscall::PROCESS_INSTALL, bad) == Err(AxiomError::InvalidArgument));
    assert_eq!(info(d3).processes, 2);
    p.close(k1.process).expect("close");
    p.close(k1.address_space).expect("close");
    assert_eq!([d3, d2].map(|j| info(j).processes), [1, 1]);
    let k2 = spawn_empty(&mut p);
    let end_args = [raw(k2.process), 0, 0, 0, 0];
    p.call(syscall::PROCESS_END, end_args).expect("end");
    p.call(syscall::PROCESS_END, end_args).expect("end");
    assert_eq!(info(d3).processes, 1);
    p.close(k2.process).expect("close");
    p.close(k2.address_space).expect("close");
    assert_eq!(info(sb).memory, sb_base);
    let _ = recount();

    let (sender, _) = msg::pair(&mut p, 128, 1);
    msg::send(&mut p, sender, &[1; 64], &[]).expect("unread payload for reaper");
    crate::objects::release(&[d3_id]);
    let pid = process::object_id(p.process()).expect("pid");
    WATCH_SETTLEMENT.store(pid.to_raw(), Ordering::Relaxed);
    with_objects(|a, _| process::end(a, pid, crate::objects::ProcessState::Killed));
    while !with_objects(|a, _| process::is_settled(a, pid)) {
        scheduler::kernel_wait(|| false);
    }
    WATCH_SETTLEMENT.store(0, Ordering::Relaxed);
    let settled = (
        info(d3).processes,
        SETTLED_MEMORY.load(Ordering::Relaxed),
        SAW_PAYLOAD_STEP.load(Ordering::Relaxed),
        live_jobs(),
    );
    let process_shell =
        (crate::objects::PROCESS_BYTES + crate::objects::ObjectArena::SLOT_BYTES) as u64;
    let _ = recount();
    drop(p);
    process::usermode::drain_spare_stacks();
    checks
        .check("depth-3 process charges all resources and children and keeps its job until reaped")
        .equals(
            (settled, live_jobs(), info(d2).processes),
            ((0, process_shell, true, 3), 2, 0),
        );

    let sa_id = mk(d2);
    let sa = JobId::Child(sa_id);
    let (mut a, _) = Proxy::in_job(sa, &[]);
    let (mut b, _) = Proxy::in_job(sb, &[]);
    let (a_end, b_end) = msg::connect(&mut a, &mut b);
    let base = [info(sa).memory, info(sb).memory];
    let check_msg = |tx: &mut Proxy, rx: &mut Proxy, (te, re): (Handle, Handle)| {
        msg::send(tx, te, &[1u8; 64], &[]).expect("send");
        assert_eq!([info(sa).memory, info(sb).memory], [base[0], base[1] + 64]);
        recount();
        assert_eq!(msg::receive(rx, re, 64, 0).expect("rx").0.len(), 64);
    };
    check_msg(&mut a, &mut b, (a_end, b_end));
    check_msg(&mut b, &mut a, (b_end, a_end));

    let call_req = CallRequest {
        request_bytes: DATA,
        request_length: 4,
        reply_bytes: DATA + 256,
        reply_capacity: 64,
        info: msg::INFO,
        ..CallRequest::default()
    }
    .encode();
    let do_call = |c: &mut Proxy, s: &mut Proxy, (ce, se): (Handle, Handle), mid: &dyn Fn()| {
        c.write(DATA, b"ping");
        c.write(PATH_A, &call_req);
        c.post(syscall::CHANNEL_CALL, [raw(ce), PATH_A, FOREVER, 0, 0]);
        let latest = scheduler::clock::ticks() + 2_000;
        while !matches!(
            scheduler::state(c.slot()),
            ThreadState::Blocked(Block::Message { .. })
        ) {
            assert!(!c.is_done(), "call returned before parking");
            assert!(scheduler::clock::ticks() < latest, "call did not park");
            scheduler::kernel_yield();
        }
        mid();
        let (req, _, _) = msg::receive(s, se, 64, 0).expect("srv rx");
        msg::send(s, se, &req, &[]).expect("srv reply");
        assert_eq!(c.finish(), Ok(0));
        let mut got = [0u8; 4];
        c.read(DATA + 256, &mut got);
        assert_eq!(&got, b"ping");
    };
    for warmed in [false, true] {
        let starts = LOCAL_CALL_STARTS.load(Ordering::Relaxed);
        do_call(&mut a, &mut b, (a_end, b_end), &|| {
            assert!(info(sa).memory > base[0] && info(sb).memory > base[1]);
            recount();
        });
        do_call(&mut b, &mut a, (b_end, a_end), &|| {
            assert!(info(sa).memory == base[0] && info(sb).memory > base[1]);
            recount();
        });
        if warmed {
            assert_eq!(LOCAL_CALL_STARTS.load(Ordering::Relaxed), starts + 2);
        }
    }
    drop((a, b));
    crate::objects::release(&[sa_id, sb_id, d2_id]);
    process::usermode::drain_spare_stacks();
    checks
        .check("sibling jobs attribute cross-job messages and calls and return to baseline")
        .equals((live_jobs(), recount()), (0, baseline));
}
