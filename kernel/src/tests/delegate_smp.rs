//! `test-delegate-smp`: four-CPU delegated process teardown and remote
//! address-space confirmation (ADR 0063).
//!
//! - **Teardown across CPUs:** three ring-3 threads of a delegated child write
//!   a counter in shared memory on CPUs 1, 2, and 3 while a hook keeps one
//!   thread from stopping. Across `exit`, a fault, and `process_end`, the peer
//!   does not see `closed` while that thread still runs. After the hook lets
//!   go, the peer sees `closed` and clears the counter; it stays 0 through
//!   settlement.
//! - **Remote unmap and protect:** a ring-3 loader on CPU 2 unmaps and then
//!   protects pages of a child running on CPU 1 while a hook records each
//!   confirmation root and holds back CPU 1's answer. The root is that of the
//!   child, the call does not return and the unmapped frame is not freed
//!   before the answer, and when the child ends while the answer is held back
//!   the changer still waits for the answer and then returns `NotFound`.

#![expect(clippy::expect_used, reason = "a QEMU test case fails by panicking")]

use core::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, AtomicUsize, Ordering};

use abi::channel::FOREVER;
use abi::conditions::Conditions;
use abi::memory::{MapRequest, Permissions};
use abi::process::{ExitFault, ExitInfo, ProcessCreated};
use abi::{AxiomError, Handle, Rights, syscall, user};
use cpu_state::CpuIndex;
use object_arena::ObjectId;

use super::checks::Checks;
use super::delegated::{
    REQUEST, behind, create, end, exit_info, install_args, thread_create, thread_start,
};
use super::hooks::{registrations, resources, settles, turns_until, waits_in, warm_up};
use super::mem_client::ANY as RWX_PERMS;
use super::msg::{READ, WRITE, handle, holds, moving, pair, poll, wait_args};
use super::proxy::{Caller, MAILBOX, PATH_A, Proxy, raw, start_of};
use super::smp_fixture::{Placement, cpu, spin_until};
use crate::arch::paging::UserAddress;
use crate::arch::testing::programs::{self, Program};
use crate::arch::user::ThreadStart;
use crate::memory;
use crate::objects::{Object, reaper, with_objects};
use crate::process;
use crate::process::usermode::CODE_BASE;
use crate::scheduler::{self, Block, ThreadState};

const PAGE: u64 = user::PAGE_SIZE;
const SHARED: u64 = MAILBOX + 0x10_0000;
const SCRATCH: u64 = SHARED + PAGE;
const PAGE_A: u64 = SHARED + 2 * PAGE;
const PAGE_B: u64 = SHARED + 3 * PAGE;
const PAGE_C: u64 = SHARED + 4 * PAGE;
const STACK_BASE: u64 = SHARED + 0x10_0000;
const CHILD_START_RECORD: u64 = MAILBOX + 128;

const ENDED_CODE: u64 = 7;
const MEMORY_ACCESS_CLASS: u32 = 1;
const INVALID_INSTRUCTION_CLASS: u32 = 3;
const PROTECTION_CAUSE: u32 = 2;
const WRITE_ACCESS: u32 = Permissions::WRITE.bits();

const ACCESS_UNSET: u8 = 0;
const ACCESS_NONE: u8 = 1;
const ACCESS_R: u8 = 2;
const ACCESS_RW: u8 = 3;
const ACCESS_RX: u8 = 4;
const ACCESS_RWX: u8 = 5;

const OBJECT_RWX: Rights = Rights::READ
    .union(Rights::WRITE)
    .union(Rights::EXECUTE)
    .union(Rights::TRANSFER);
const OBJECT_RW: Rights = Rights::READ.union(Rights::WRITE).union(Rights::TRANSFER);

static EVENT_SEQ: AtomicU64 = AtomicU64::new(0);

static HOLD_STOP_SLOT: AtomicUsize = AtomicUsize::new(usize::MAX);
static STOP_HELD: AtomicBool = AtomicBool::new(false);
static WATCH_TEARDOWN: AtomicBool = AtomicBool::new(false);
static WATCHED_STOP_SLOT: AtomicUsize = AtomicUsize::new(usize::MAX);
static WATCHED_ENDPOINT: AtomicU64 = AtomicU64::new(0);
static CLAIM_RELEASED_SEQ: AtomicU64 = AtomicU64::new(0);
static RIGHTS_LOST_SEQ: AtomicU64 = AtomicU64::new(0);

static WATCH_CONFIRM: AtomicBool = AtomicBool::new(false);
static LOADER_SLOT: AtomicUsize = AtomicUsize::new(usize::MAX);
static HOLD_ANSWER_CPU: AtomicUsize = AtomicUsize::new(usize::MAX);
static WATCHED_ROOT: AtomicU64 = AtomicU64::new(0);
static WATCHED_PAGE: AtomicU64 = AtomicU64::new(0);
static REQUESTED_MASK: AtomicU64 = AtomicU64::new(0);
static ANSWERED_MASK: AtomicU64 = AtomicU64::new(0);
static REQUEST_COUNT: AtomicUsize = AtomicUsize::new(0);
static REQUESTER_POLLS: AtomicUsize = AtomicUsize::new(0);
static RECORDED_ROOT: AtomicU64 = AtomicU64::new(0);
static ACCESS_AT_ASK: AtomicU8 = AtomicU8::new(ACCESS_UNSET);
static HELD_COUNT: AtomicUsize = AtomicUsize::new(0);
static ANSWERED_SEQ: AtomicU64 = AtomicU64::new(0);
static FRAME_RELEASE_SEQ: AtomicU64 = AtomicU64::new(0);
static EXECUTE_GRANT_SEQ: AtomicU64 = AtomicU64::new(0);
static SYSCALL_RETURN_SEQ: AtomicU64 = AtomicU64::new(0);

const fn bit(cpu: CpuIndex) -> u64 {
    1 << cpu.get()
}

fn next_seq() -> u64 {
    EVENT_SEQ.fetch_add(1, Ordering::AcqRel) + 1
}

fn stamp_first(cell: &AtomicU64) {
    let seq = next_seq();
    match cell.compare_exchange(0, seq, Ordering::AcqRel, Ordering::Relaxed) {
        Ok(_) | Err(_) => {}
    }
}

fn encode_access(root: u64, page: u64) -> u8 {
    match memory::user_access(root, page) {
        None => ACCESS_NONE,
        Some(access) => match (access.writable, access.executable) {
            (false, false) => ACCESS_R,
            (true, false) => ACCESS_RW,
            (false, true) => ACCESS_RX,
            (true, true) => ACCESS_RWX,
        },
    }
}

pub(crate) fn hold_stop(slot: usize) -> bool {
    if HOLD_STOP_SLOT.load(Ordering::Acquire) == slot {
        STOP_HELD.store(true, Ordering::Release);
        return true;
    }
    false
}

pub(crate) fn claim_released(slot: usize) {
    if WATCH_TEARDOWN.load(Ordering::Acquire) && WATCHED_STOP_SLOT.load(Ordering::Acquire) == slot {
        stamp_first(&CLAIM_RELEASED_SEQ);
    }
}

pub(crate) fn endpoint_rights_lost(endpoint: ObjectId) {
    if WATCH_TEARDOWN.load(Ordering::Acquire)
        && WATCHED_ENDPOINT.load(Ordering::Acquire) == u64::from(endpoint.to_raw())
    {
        stamp_first(&RIGHTS_LOST_SEQ);
    }
}

pub(crate) fn requested(peer: CpuIndex) {
    if WATCH_CONFIRM.load(Ordering::Acquire) {
        REQUESTED_MASK.fetch_or(bit(peer), Ordering::Release);
    }
}

pub(crate) fn asked(_cpu: CpuIndex, root: u64) {
    if WATCH_CONFIRM.load(Ordering::Acquire) {
        let page = WATCHED_PAGE.load(Ordering::Acquire);
        if page != 0 {
            ACCESS_AT_ASK.store(encode_access(root, page), Ordering::Release);
        }
        RECORDED_ROOT.store(root, Ordering::Release);
        REQUEST_COUNT.fetch_add(1, Ordering::AcqRel);
    }
}

pub(crate) fn polled(requester: CpuIndex) {
    if WATCH_CONFIRM.load(Ordering::Acquire) && requester == cpu(2) {
        REQUESTER_POLLS.fetch_add(1, Ordering::AcqRel);
    }
}

pub(crate) fn answer_held(target: CpuIndex) -> bool {
    if HOLD_ANSWER_CPU.load(Ordering::Acquire) != target.get() {
        return false;
    }
    if REQUESTED_MASK.load(Ordering::Acquire) & bit(target) != 0 {
        HELD_COUNT.fetch_add(1, Ordering::Release);
    }
    true
}

pub(crate) fn answered(target: CpuIndex) {
    if WATCH_CONFIRM.load(Ordering::Acquire) {
        ANSWERED_MASK.fetch_or(bit(target), Ordering::Release);
        if target == cpu(1) {
            stamp_first(&ANSWERED_SEQ);
        }
    }
}

pub(crate) fn pages_dropped() {
    if WATCH_CONFIRM.load(Ordering::Acquire)
        && scheduler::current_slot() == LOADER_SLOT.load(Ordering::Acquire)
    {
        stamp_first(&FRAME_RELEASE_SEQ);
    }
}

pub(crate) fn execute_granted(root: u64, page: u64) {
    if WATCH_CONFIRM.load(Ordering::Acquire)
        && root == WATCHED_ROOT.load(Ordering::Acquire)
        && page == WATCHED_PAGE.load(Ordering::Acquire)
    {
        stamp_first(&EXECUTE_GRANT_SEQ);
    }
}

pub(crate) fn after_syscall(number: u64) {
    if WATCH_CONFIRM.load(Ordering::Acquire)
        && scheduler::current_slot() == LOADER_SLOT.load(Ordering::Acquire)
        && matches!(
            number,
            syscall::ADDRESS_SPACE_UNMAP | syscall::ADDRESS_SPACE_PROTECT
        )
    {
        stamp_first(&SYSCALL_RETURN_SEQ);
    }
}

struct StopHoldGuard;

impl StopHoldGuard {
    fn hold(slot: usize) -> Self {
        STOP_HELD.store(false, Ordering::Relaxed);
        HOLD_STOP_SLOT.store(slot, Ordering::Release);
        Self
    }

    fn release(self) {
        drop(self);
    }
}

impl Drop for StopHoldGuard {
    fn drop(&mut self) {
        HOLD_STOP_SLOT.store(usize::MAX, Ordering::Release);
    }
}

struct TeardownWatchGuard;

impl TeardownWatchGuard {
    fn watch(slot: usize, endpoint: ObjectId) -> Self {
        WATCH_TEARDOWN.store(false, Ordering::Release);
        CLAIM_RELEASED_SEQ.store(0, Ordering::Relaxed);
        RIGHTS_LOST_SEQ.store(0, Ordering::Relaxed);
        WATCHED_STOP_SLOT.store(slot, Ordering::Release);
        WATCHED_ENDPOINT.store(u64::from(endpoint.to_raw()), Ordering::Release);
        WATCH_TEARDOWN.store(true, Ordering::Release);
        Self
    }
}

impl Drop for TeardownWatchGuard {
    fn drop(&mut self) {
        WATCH_TEARDOWN.store(false, Ordering::Release);
        WATCHED_STOP_SLOT.store(usize::MAX, Ordering::Release);
        WATCHED_ENDPOINT.store(0, Ordering::Release);
    }
}

struct ConfirmGuard {
    held: Option<CpuIndex>,
}

impl ConfirmGuard {
    fn hold(loader_slot: usize, target: CpuIndex, (root, page): (u64, u64)) -> Self {
        WATCH_CONFIRM.store(false, Ordering::Release);
        LOADER_SLOT.store(loader_slot, Ordering::Release);
        WATCHED_ROOT.store(root, Ordering::Release);
        WATCHED_PAGE.store(page, Ordering::Release);
        REQUESTED_MASK.store(0, Ordering::Relaxed);
        ANSWERED_MASK.store(0, Ordering::Relaxed);
        REQUEST_COUNT.store(0, Ordering::Relaxed);
        REQUESTER_POLLS.store(0, Ordering::Relaxed);
        RECORDED_ROOT.store(0, Ordering::Relaxed);
        ACCESS_AT_ASK.store(ACCESS_UNSET, Ordering::Relaxed);
        HELD_COUNT.store(0, Ordering::Relaxed);
        ANSWERED_SEQ.store(0, Ordering::Relaxed);
        FRAME_RELEASE_SEQ.store(0, Ordering::Relaxed);
        EXECUTE_GRANT_SEQ.store(0, Ordering::Relaxed);
        SYSCALL_RETURN_SEQ.store(0, Ordering::Relaxed);
        HOLD_ANSWER_CPU.store(target.get(), Ordering::Release);
        WATCH_CONFIRM.store(true, Ordering::Release);
        Self { held: Some(target) }
    }

    fn release_answer(&mut self) {
        if let Some(target) = self.held.take() {
            HOLD_ANSWER_CPU.store(usize::MAX, Ordering::Release);
            crate::arch::nudge(target);
        }
    }
}

impl Drop for ConfirmGuard {
    fn drop(&mut self) {
        self.release_answer();
        WATCH_CONFIRM.store(false, Ordering::Release);
        LOADER_SLOT.store(usize::MAX, Ordering::Release);
        WATCHED_ROOT.store(0, Ordering::Release);
        WATCHED_PAGE.store(0, Ordering::Release);
    }
}

pub(super) fn run() {
    assert!(
        crate::arch::testing::cpu_is_up(cpu(3)),
        "delegate-smp requires four CPUs"
    );

    warm_up();
    let baseline = resources();
    let mut checks = Checks::new("delegate-smp");

    for (name, cause) in [
        (
            "three threads ending by exit keep channel open until stopped and leave counter 0",
            EndCause::Exit,
        ),
        (
            "three threads ending by fault keep channel open until stopped and leave counter 0",
            EndCause::Fault,
        ),
        (
            "three threads ending from outside keep channel open until stopped and leave counter 0",
            EndCause::Outside,
        ),
    ] {
        three_threads_end(cause);
        checks
            .check(name)
            .equals((resources(), registrations()), (baseline.clone(), 0));
    }

    remote_unmap_and_protect(&mut checks, &baseline);

    for (name, op) in [
        (
            "remote unmap waits for confirmation and returns NotFound when the child ends",
            RemoteOp::Unmap,
        ),
        (
            "remote protect waits for confirmation and returns NotFound when the child ends",
            RemoteOp::Protect,
        ),
    ] {
        child_ends_during_confirmation(op);
        checks
            .check(name)
            .equals((resources(), registrations()), (baseline.clone(), 0));
    }

    checks.finish();
}

#[derive(Clone, Copy)]
enum EndCause {
    Exit,
    Fault,
    Outside,
}

#[derive(Clone, Copy)]
enum RemoteOp {
    Unmap,
    Protect,
}

fn root_of(space: ObjectId) -> u64 {
    with_objects(|arena, _| {
        arena
            .get(space)
            .expect("live address space")
            .as_address_space()
            .expect("address space")
            .root()
    })
}

fn is_settled(id: ObjectId) -> bool {
    with_objects(|arena, _| process::is_settled(arena, id))
}

fn is_changing(space: ObjectId, address: u64) -> bool {
    with_objects(|arena, _| {
        let Ok(Object::AddressSpace(space)) = arena.get(space) else {
            panic!("missing address space");
        };
        space.lock().mappings().change_at(address).is_some()
    })
}

fn frames() -> (u64, u64) {
    let stats = memory::stats().expect("memory stats");
    (stats.frames_in_use, stats.object_frames)
}

fn read_u64(proxy: &Proxy, address: u64) -> u64 {
    let mut bytes = [0; 8];
    proxy.read(address, &mut bytes);
    u64::from_le_bytes(bytes)
}

fn write_u64(proxy: &mut Proxy, address: u64, value: u64) {
    proxy.write(address, &value.to_le_bytes());
}

struct PageMap {
    space: Handle,
    object: Handle,
    address: u64,
    permissions: Permissions,
    maximum: Permissions,
}

fn map_page(caller: &mut Proxy, map: PageMap) {
    let request = MapRequest {
        object: raw(map.object),
        offset: 0,
        length: PAGE,
        address: map.address,
        permissions: map.permissions.bits(),
        maximum: map.maximum.bits(),
        flags: 0,
        reserved: 0,
    };
    caller.write(PATH_A, &request.encode());
    assert_eq!(
        caller.call(
            syscall::ADDRESS_SPACE_MAP,
            [raw(map.space), PATH_A, 0, 0, 0]
        ),
        Ok(map.address)
    );
}

fn create_memory(caller: &mut Proxy, rights: Rights) -> Handle {
    handle(
        caller
            .call(
                syscall::MEMORY_CREATE,
                [PAGE, u64::from(rights.bits()), 0, 0, 0],
            )
            .expect("memory_create"),
    )
}

/// Creates a memory object initialized with `bytes` through a temporary
/// writable mapping in `caller` and returns the object handle.
fn create_filled_page(
    caller: &mut Proxy,
    (own_space, rights): (Handle, Rights),
    bytes: &[u8],
) -> Handle {
    let object = create_memory(caller, rights);
    let max = if rights.contains(Rights::EXECUTE) {
        RWX_PERMS
    } else {
        Permissions::READ_WRITE
    };
    map_page(
        caller,
        PageMap {
            space: own_space,
            object,
            address: SCRATCH,
            permissions: Permissions::READ_WRITE,
            maximum: max,
        },
    );
    caller.write(SCRATCH, bytes);
    assert_eq!(
        caller.call(
            syscall::ADDRESS_SPACE_UNMAP,
            [raw(own_space), SCRATCH, PAGE, 0, 0]
        ),
        Ok(0)
    );
    object
}

fn map_embedded_code(caller: &mut Proxy, own_space: Handle, child_space: Handle) {
    let code = create_filled_page(caller, (own_space, OBJECT_RWX), programs::image());
    map_page(
        caller,
        PageMap {
            space: child_space,
            object: code,
            address: CODE_BASE,
            permissions: Permissions::READ_EXECUTE,
            maximum: Permissions::READ_EXECUTE,
        },
    );
    caller.close(code).expect("close code object");
}

fn map_zero_page(caller: &mut Proxy, child_space: Handle, address: u64) {
    let page = create_memory(caller, OBJECT_RW);
    map_page(
        caller,
        PageMap {
            space: child_space,
            object: page,
            address,
            permissions: Permissions::READ_WRITE,
            maximum: Permissions::READ_WRITE,
        },
    );
    caller.close(page).expect("close page object");
}

fn child_thread_slot(child_id: ObjectId, thread: Handle) -> usize {
    with_objects(|arena, _| {
        let (_, _, object) =
            process::with_handles(arena, child_id, |_, handles| handles.resolve(thread))
                .expect("child thread handle");
        process::thread_ref(arena, object)
            .expect("thread object")
            .slot
    })
}

fn child_call(caller: &mut Caller, number: u64, args: [u64; 5]) -> Result<u64, AxiomError> {
    caller.post(number, args);
    assert!(turns_until(|| caller.is_done()), "child bootstrap call");
    caller.result()
}

/// Row 1: three ring-3 threads of a delegated child write a shared counter on
/// CPUs 1, 2, and 3 while one thread is kept from stopping.
fn three_threads_end(cause: EndCause) {
    let ((mut peer, _), _peer_place) = Proxy::on_cpu(CpuIndex::BOOT, &[]);
    let (mut waiter, _waiter_place) = peer.sibling_on_cpu(CpuIndex::BOOT);
    let own_space = handle(
        peer.call(syscall::ADDRESS_SPACE_SELF, [0; 5])
            .expect("own address space"),
    );

    let shared = create_memory(&mut peer, OBJECT_RW);
    map_page(
        &mut peer,
        PageMap {
            space: own_space,
            object: shared,
            address: SHARED,
            permissions: Permissions::READ_WRITE,
            maximum: Permissions::READ_WRITE,
        },
    );
    peer.write(SHARED, &[0u8; 48]);

    let (peer_end, child_end) = pair(&mut peer, 64, 0);
    let child_end_id = behind(&peer, child_end);
    let child = create(&mut peer, REQUEST).expect("create child");
    let child_id = behind(&peer, child.process);
    let child_root = root_of(behind(&peer, child.address_space));

    let install = install_args(&mut peer, child.process, &[moving(child_end, READ | WRITE)]);
    assert_eq!(peer.call(syscall::PROCESS_INSTALL, install), Ok(0));

    map_page(
        &mut peer,
        PageMap {
            space: child.address_space,
            object: shared,
            address: SHARED,
            permissions: Permissions::READ_WRITE,
            maximum: Permissions::READ_WRITE,
        },
    );
    peer.close(shared).expect("close shared object");
    map_embedded_code(&mut peer, own_space, child.address_space);
    map_zero_page(&mut peer, child.address_space, MAILBOX);
    for index in 0..4u64 {
        map_zero_page(
            &mut peer,
            child.address_space,
            STACK_BASE + index * 2 * PAGE,
        );
    }

    let bootstrap = thread_create(&mut peer, child.process, 0).expect("bootstrap thread");
    let bootstrap_object = behind(&peer, bootstrap);
    let bootstrap_slot = with_objects(|arena, _| {
        process::thread_ref(arena, bootstrap_object)
            .expect("bootstrap thread")
            .slot
    });
    let _bootstrap_place = Placement::new(bootstrap_slot, CpuIndex::BOOT);
    assert_eq!(
        thread_start(
            &mut peer,
            bootstrap,
            ThreadStart {
                stack: STACK_BASE + PAGE,
                ..start_of(Program::Proxy, [MAILBOX, 0])
            },
        ),
        Ok(0)
    );
    peer.close(child.address_space).expect("close child space");
    peer.close(bootstrap).expect("close bootstrap handle");

    // Let the child's bootstrap thread create and start three worker threads
    // placed on CPUs 1, 2, and 3, then leave so only those three remain live.
    let mut child_caller = Caller::in_space(child_root, MAILBOX);
    let mut worker_slots = [0usize; 3];
    let mut worker_places = [None, None, None];
    for index in 0..3usize {
        let worker = handle(
            child_call(&mut child_caller, syscall::THREAD_CREATE, [0; 5])
                .expect("child thread_create"),
        );
        let slot = child_thread_slot(child_id, worker);
        let target_cpu = cpu(index + 1);
        *worker_slots.get_mut(index).expect("slot") = slot;
        *worker_places.get_mut(index).expect("placement") = Some(Placement::new(slot, target_cpu));

        let start = ThreadStart {
            stack: STACK_BASE + (index as u64 + 1) * 2 * PAGE + PAGE,
            ..start_of(Program::DelegateCounter, [SHARED, index as u64])
        };
        memory::write_user(
            UserAddress {
                root: child_root,
                virt: CHILD_START_RECORD,
            },
            &start.encode(),
        )
        .expect("write start record");
        assert_eq!(
            child_call(
                &mut child_caller,
                syscall::THREAD_START,
                [raw(worker), CHILD_START_RECORD, 0, 0, 0],
            ),
            Ok(0)
        );
        crate::arch::nudge(target_cpu);
    }

    child_caller.post(syscall::THREAD_EXIT, [0; 5]);
    assert!(
        settles(|| scheduler::state(bootstrap_slot) == ThreadState::Free),
        "bootstrap thread reaped"
    );

    let [slot0, slot1, slot2] = worker_slots;
    spin_until(|| {
        read_u64(&peer, SHARED + 16) > 0
            && read_u64(&peer, SHARED + 24) > 0
            && read_u64(&peer, SHARED + 32) > 0
    });
    assert_eq!(scheduler::claimed_on(slot0), Some(cpu(1)));
    assert_eq!(scheduler::claimed_on(slot1), Some(cpu(2)));
    assert_eq!(scheduler::claimed_on(slot2), Some(cpu(3)));
    assert!(read_u64(&peer, SHARED) > 0);

    waiter.post(
        syscall::OBJECT_WAIT,
        wait_args(peer_end, Conditions::CLOSED, FOREVER),
    );
    assert!(
        waits_in(waiter.slot, |block| matches!(block, Block::Message { .. })),
        "peer waiter blocks on closed"
    );

    let _teardown_watch = TeardownWatchGuard::watch(slot2, child_end_id);
    let hold = StopHoldGuard::hold(slot2);
    match cause {
        EndCause::Exit => write_u64(&mut peer, SHARED + 8, 1),
        EndCause::Fault => write_u64(&mut peer, SHARED + 8, 2),
        EndCause::Outside => assert_eq!(end(&mut peer, child.process), Ok(0)),
    }

    assert!(
        settles(|| {
            scheduler::state(slot0) == ThreadState::Free
                && scheduler::state(slot1) == ThreadState::Free
                && STOP_HELD.load(Ordering::Acquire)
                && !reaper::has_work()
        }),
        "two threads stopped and the third was held from stopping"
    );

    // While the hook keeps the third thread running in ring 3, it continues
    // incrementing the shared counter and the peer must not observe closure.
    assert_eq!(scheduler::claimed_on(slot2), Some(cpu(3)));
    assert_eq!(CLAIM_RELEASED_SEQ.load(Ordering::Acquire), 0);
    assert_eq!(
        RIGHTS_LOST_SEQ.load(Ordering::Acquire),
        0,
        "channel rights were withdrawn before all threads stopped"
    );
    let count_while_held = read_u64(&peer, SHARED);
    let thread2_while_held = read_u64(&peer, SHARED + 32);
    spin_until(|| {
        read_u64(&peer, SHARED) > count_while_held
            && read_u64(&peer, SHARED + 32) > thread2_while_held
    });
    assert_eq!(
        poll(&mut peer, peer_end, Conditions::CLOSED),
        Err(AxiomError::TimedOut),
        "channel rights were withdrawn before all threads stopped"
    );
    assert!(
        !waiter.is_done(),
        "blocked peer saw closed while one thread was still running"
    );
    assert_eq!(exit_info(&mut peer, child.process), Err(AxiomError::Busy));

    hold.release();
    crate::arch::nudge(cpu(3));

    assert_eq!(waiter.finish(), holds(Conditions::CLOSED));
    write_u64(&mut peer, SHARED, 0);
    assert_eq!(read_u64(&peer, SHARED), 0);

    assert_eq!(
        peer.call(
            syscall::OBJECT_WAIT,
            wait_args(child.process, Conditions::SETTLED, FOREVER)
        ),
        holds(Conditions::SETTLED)
    );
    let claim_released = CLAIM_RELEASED_SEQ.load(Ordering::Acquire);
    let rights_lost = RIGHTS_LOST_SEQ.load(Ordering::Acquire);
    assert!(
        claim_released != 0 && rights_lost != 0 && claim_released < rights_lost,
        "channel rights were withdrawn before CPU 3 dropped its claim on the last thread \
         (claim_released={claim_released}, rights_lost={rights_lost})"
    );
    let info = exit_info(&mut peer, child.process).expect("settled exit info");
    match cause {
        EndCause::Exit => assert_eq!(info, ExitInfo::Exited(ENDED_CODE)),
        EndCause::Fault => assert!(
            matches!(
                info,
                ExitInfo::Faulted(ExitFault {
                    address: None,
                    class: INVALID_INSTRUCTION_CLASS,
                    ..
                })
            ),
            "unexpected fault exit info: {info:?}"
        ),
        EndCause::Outside => assert_eq!(info, ExitInfo::Ended),
    }
    assert_eq!(
        read_u64(&peer, SHARED),
        0,
        "child wrote to shared counter after peer saw closed"
    );

    drop(worker_places);
}

struct RemoteChild {
    loader: Proxy,
    _loader_place: Placement,
    child: ProcessCreated,
    child_id: ObjectId,
    child_space_id: ObjectId,
    child_root: u64,
    loader_root: u64,
    _child_place: Placement,
}

impl RemoteChild {
    fn start() -> Self {
        let ((mut loader, _), loader_place) = Proxy::on_cpu(cpu(2), &[]);
        let own_space = handle(
            loader
                .call(syscall::ADDRESS_SPACE_SELF, [0; 5])
                .expect("loader own space"),
        );
        let loader_root = loader.space().root;

        let child = create(&mut loader, REQUEST).expect("create child");
        let child_id = behind(&loader, child.process);
        let child_space_id = behind(&loader, child.address_space);
        let child_root = root_of(child_space_id);
        assert_ne!(child_root, loader_root);

        map_embedded_code(&mut loader, own_space, child.address_space);
        map_zero_page(&mut loader, child.address_space, STACK_BASE);

        let status = create_memory(&mut loader, OBJECT_RW);
        map_page(
            &mut loader,
            PageMap {
                space: own_space,
                object: status,
                address: SHARED,
                permissions: Permissions::READ_WRITE,
                maximum: Permissions::READ_WRITE,
            },
        );
        map_page(
            &mut loader,
            PageMap {
                space: child.address_space,
                object: status,
                address: SHARED,
                permissions: Permissions::READ_WRITE,
                maximum: Permissions::READ_WRITE,
            },
        );
        loader.close(status).expect("close status object");
        write_u64(&mut loader, SHARED, PAGE_A);
        write_u64(&mut loader, SHARED + 8, PAGE_B);
        write_u64(&mut loader, SHARED + 16, PAGE_C);
        write_u64(&mut loader, SHARED + 24, 0);
        write_u64(&mut loader, SHARED + 32, 0);
        write_u64(&mut loader, SHARED + 40, 0);

        for (address, value, rights, max) in [
            (PAGE_A, 11u64, OBJECT_RW, Permissions::READ_WRITE),
            (PAGE_B, 22u64, OBJECT_RWX, RWX_PERMS),
            (PAGE_C, 33u64, OBJECT_RWX, RWX_PERMS),
        ] {
            let page = create_filled_page(&mut loader, (own_space, rights), &value.to_le_bytes());
            map_page(
                &mut loader,
                PageMap {
                    space: child.address_space,
                    object: page,
                    address,
                    permissions: Permissions::READ_WRITE,
                    maximum: max,
                },
            );
            loader.close(page).expect("close target page handle");
        }

        let thread = thread_create(&mut loader, child.process, 0).expect("child thread");
        let thread_object = behind(&loader, thread);
        let child_slot = with_objects(|arena, _| {
            process::thread_ref(arena, thread_object)
                .expect("child thread")
                .slot
        });
        let child_place = Placement::new(child_slot, cpu(1));
        assert_eq!(
            thread_start(
                &mut loader,
                thread,
                ThreadStart {
                    stack: STACK_BASE + PAGE,
                    ..start_of(Program::DelegateTouch, [SHARED, 0])
                },
            ),
            Ok(0)
        );
        crate::arch::nudge(cpu(1));
        loader.close(thread).expect("close child thread handle");

        spin_until(|| read_u64(&loader, SHARED + 24) == 1);
        assert_eq!(read_u64(&loader, SHARED + 32), 88);
        assert_eq!(scheduler::claimed_on(child_slot), Some(cpu(1)));

        Self {
            loader,
            _loader_place: loader_place,
            child,
            child_id,
            child_space_id,
            child_root,
            loader_root,
            _child_place: child_place,
        }
    }
}

fn wait_for_held_request(loader: &Proxy) {
    spin_until(|| {
        (REQUEST_COUNT.load(Ordering::Acquire) > 0
            && REQUESTER_POLLS.load(Ordering::Acquire) > 0
            && HELD_COUNT.load(Ordering::Acquire) > 0)
            || SYSCALL_RETURN_SEQ.load(Ordering::Acquire) != 0
            || loader.is_done()
    });
}

/// Row 2, run 1: a loader on CPU 2 unmaps and then protects pages of a child
/// running on CPU 1 while CPU 1's confirmation answer is held back.
fn remote_unmap_and_protect(checks: &mut Checks, baseline: &(super::Counts, usize)) {
    {
        let mut fixture = RemoteChild::start();
        let (frames_before, objects_before) = frames();

        // Unmap PAGE_A: sole reference to its memory object, so the frame must
        // stay allocated until CPU 1 confirms the child's root.
        {
            let mut guard =
                ConfirmGuard::hold(fixture.loader.slot(), cpu(1), (fixture.child_root, PAGE_A));
            fixture.loader.post(
                syscall::ADDRESS_SPACE_UNMAP,
                [raw(fixture.child.address_space), PAGE_A, PAGE, 0, 0],
            );
            wait_for_held_request(&fixture.loader);

            assert_eq!(
                SYSCALL_RETURN_SEQ.load(Ordering::Acquire),
                0,
                "unmap syscall returned before CPU 1 confirmed"
            );
            assert!(
                !fixture.loader.is_done(),
                "unmap returned before CPU 1 confirmed"
            );
            assert_eq!(REQUEST_COUNT.load(Ordering::Acquire), 1);
            assert!(
                REQUESTER_POLLS.load(Ordering::Acquire) > 0,
                "loader did not poll its pending confirmation ticket"
            );
            assert_eq!(
                RECORDED_ROOT.load(Ordering::Acquire),
                fixture.child_root,
                "confirmation must name the child's root, not the loader's"
            );
            assert_ne!(RECORDED_ROOT.load(Ordering::Acquire), fixture.loader_root);
            assert_eq!(REQUESTED_MASK.load(Ordering::Acquire), bit(cpu(1)));
            assert_eq!(ANSWERED_MASK.load(Ordering::Acquire), 0);
            assert_eq!(ANSWERED_SEQ.load(Ordering::Acquire), 0);
            assert_eq!(
                FRAME_RELEASE_SEQ.load(Ordering::Acquire),
                0,
                "unmapped frame was released before confirmation"
            );
            assert_eq!(
                frames(),
                (frames_before, objects_before),
                "unmapped frame was freed before confirmation"
            );
            assert_eq!(ACCESS_AT_ASK.load(Ordering::Acquire), ACCESS_NONE);
            assert!(memory::user_access(fixture.child_root, PAGE_A).is_none());
            assert!(is_changing(fixture.child_space_id, PAGE_A));

            guard.release_answer();
            assert_eq!(fixture.loader.finish(), Ok(0));
            assert_eq!(ANSWERED_MASK.load(Ordering::Acquire), bit(cpu(1)));
            let answered = ANSWERED_SEQ.load(Ordering::Acquire);
            let freed = FRAME_RELEASE_SEQ.load(Ordering::Acquire);
            let returned = SYSCALL_RETURN_SEQ.load(Ordering::Acquire);
            assert!(
                answered != 0
                    && freed != 0
                    && returned != 0
                    && answered < freed
                    && freed < returned,
                "unmap order violated (answered={answered}, freed={freed}, returned={returned})"
            );
            assert_eq!(frames(), (frames_before - 1, objects_before - 1));
            assert!(!is_changing(fixture.child_space_id, PAGE_A));
        }

        // Cleanly exit the child so the first check confirms baseline resources.
        write_u64(&mut fixture.loader, SHARED + 40, 1);
        assert_eq!(
            fixture.loader.call(
                syscall::OBJECT_WAIT,
                wait_args(fixture.child.process, Conditions::SETTLED, FOREVER)
            ),
            holds(Conditions::SETTLED)
        );
        assert_eq!(
            exit_info(&mut fixture.loader, fixture.child.process),
            Ok(ExitInfo::Exited(0))
        );
    }
    checks
        .check("remote unmap confirms the child root and keeps the frame until answered")
        .equals((resources(), registrations()), (baseline.clone(), 0));

    {
        let mut fixture = RemoteChild::start();

        // Confirm PAGE_B is writable before protecting it to read-only, and
        // that the child's pre-protect ring-3 write landed in it.
        assert_eq!(encode_access(fixture.child_root, PAGE_B), ACCESS_RW);
        let mut word = [0u8; 8];
        memory::read_user(
            UserAddress {
                root: fixture.child_root,
                virt: PAGE_B,
            },
            &mut word,
        )
        .expect("read PAGE_B before protect");
        assert_eq!(u64::from_le_bytes(word), 44);

        // Protect PAGE_B from RW to R (restriction without a giving pass).
        {
            let mut guard =
                ConfirmGuard::hold(fixture.loader.slot(), cpu(1), (fixture.child_root, PAGE_B));
            fixture.loader.post(
                syscall::ADDRESS_SPACE_PROTECT,
                [
                    raw(fixture.child.address_space),
                    PAGE_B,
                    PAGE,
                    u64::from(Permissions::READ.bits()),
                    0,
                ],
            );
            wait_for_held_request(&fixture.loader);

            assert_eq!(
                SYSCALL_RETURN_SEQ.load(Ordering::Acquire),
                0,
                "protect (RW -> R) syscall returned before CPU 1 confirmed"
            );
            assert!(
                !fixture.loader.is_done(),
                "protect (RW -> R) returned before CPU 1 confirmed"
            );
            assert_eq!(REQUEST_COUNT.load(Ordering::Acquire), 1);
            assert!(REQUESTER_POLLS.load(Ordering::Acquire) > 0);
            assert_eq!(
                RECORDED_ROOT.load(Ordering::Acquire),
                fixture.child_root,
                "protect confirmation must name the child's root"
            );
            assert_ne!(RECORDED_ROOT.load(Ordering::Acquire), fixture.loader_root);
            assert_eq!(REQUESTED_MASK.load(Ordering::Acquire), bit(cpu(1)));
            assert_eq!(ANSWERED_MASK.load(Ordering::Acquire), 0);
            assert_eq!(
                ACCESS_AT_ASK.load(Ordering::Acquire),
                ACCESS_R,
                "write permission was not cleared before requesting confirmation (G4)"
            );
            assert_eq!(
                encode_access(fixture.child_root, PAGE_B),
                ACCESS_R,
                "write permission remained set while waiting for confirmation"
            );
            assert!(is_changing(fixture.child_space_id, PAGE_B));

            guard.release_answer();
            assert_eq!(fixture.loader.finish(), Ok(0));
            assert_eq!(ANSWERED_MASK.load(Ordering::Acquire), bit(cpu(1)));
            let answered = ANSWERED_SEQ.load(Ordering::Acquire);
            let returned = SYSCALL_RETURN_SEQ.load(Ordering::Acquire);
            assert!(
                answered != 0 && returned != 0 && answered < returned,
                "protect (RW -> R) returned before CPU 1 confirmed \
                 (answered={answered}, returned={returned})"
            );
            assert_eq!(encode_access(fixture.child_root, PAGE_B), ACCESS_R);
            assert!(!is_changing(fixture.child_space_id, PAGE_B));
        }

        // Protect PAGE_C from RW to RX (must confirm before giving execute).
        {
            let mut guard =
                ConfirmGuard::hold(fixture.loader.slot(), cpu(1), (fixture.child_root, PAGE_C));
            fixture.loader.post(
                syscall::ADDRESS_SPACE_PROTECT,
                [
                    raw(fixture.child.address_space),
                    PAGE_C,
                    PAGE,
                    u64::from(Permissions::READ_EXECUTE.bits()),
                    0,
                ],
            );
            wait_for_held_request(&fixture.loader);

            assert_eq!(
                SYSCALL_RETURN_SEQ.load(Ordering::Acquire),
                0,
                "protect (RW -> RX) syscall returned before CPU 1 confirmed"
            );
            assert!(
                !fixture.loader.is_done(),
                "protect (RW -> RX) returned before CPU 1 confirmed"
            );
            assert_eq!(REQUEST_COUNT.load(Ordering::Acquire), 1);
            assert!(REQUESTER_POLLS.load(Ordering::Acquire) > 0);
            assert_eq!(
                RECORDED_ROOT.load(Ordering::Acquire),
                fixture.child_root,
                "protect confirmation must name the child's root"
            );
            assert_eq!(REQUESTED_MASK.load(Ordering::Acquire), bit(cpu(1)));
            assert_eq!(ANSWERED_MASK.load(Ordering::Acquire), 0);
            assert_eq!(
                ACCESS_AT_ASK.load(Ordering::Acquire),
                ACCESS_R,
                "PAGE_C did not drop write without granting execute before confirmation"
            );
            assert_eq!(
                EXECUTE_GRANT_SEQ.load(Ordering::Acquire),
                0,
                "execute access was granted before confirmation"
            );
            assert_eq!(encode_access(fixture.child_root, PAGE_C), ACCESS_R);

            guard.release_answer();
            assert_eq!(fixture.loader.finish(), Ok(0));
            assert_eq!(ANSWERED_MASK.load(Ordering::Acquire), bit(cpu(1)));
            let answered = ANSWERED_SEQ.load(Ordering::Acquire);
            let granted = EXECUTE_GRANT_SEQ.load(Ordering::Acquire);
            let returned = SYSCALL_RETURN_SEQ.load(Ordering::Acquire);
            assert!(
                answered != 0
                    && granted != 0
                    && returned != 0
                    && answered < granted
                    && granted < returned,
                "protect (RW -> RX) order violated \
                 (answered={answered}, granted={granted}, returned={returned})"
            );
            assert_eq!(encode_access(fixture.child_root, PAGE_C), ACCESS_RX);
        }

        // Command the child on CPU 1 to attempt a ring-3 store to read-only
        // PAGE_B, proving its CPU dropped the writable translation.
        write_u64(&mut fixture.loader, SHARED + 40, 2);
        assert_eq!(
            fixture.loader.call(
                syscall::OBJECT_WAIT,
                wait_args(fixture.child.process, Conditions::SETTLED, FOREVER)
            ),
            holds(Conditions::SETTLED)
        );
        let info = exit_info(&mut fixture.loader, fixture.child.process).expect("fault exit info");
        assert!(
            matches!(
                info,
                ExitInfo::Faulted(ExitFault {
                    address: Some(PAGE_B),
                    class: MEMORY_ACCESS_CLASS,
                    cause: PROTECTION_CAUSE,
                    access: WRITE_ACCESS,
                    ..
                })
            ),
            "ring-3 write to read-only PAGE_B did not fault as expected: {info:?}"
        );
    }
    checks
        .check("remote protect confirms the child root before returning and before giving execute")
        .equals((resources(), registrations()), (baseline.clone(), 0));
}

/// Row 2, run 2: the child ends while CPU 1's confirmation answer is held back.
/// Teardown settles the child without waiting for the loader, while the loader
/// still waits for CPU 1's answer and then observes the ended shell (`NotFound`).
fn child_ends_during_confirmation(op: RemoteOp) {
    let mut fixture = RemoteChild::start();
    let (mut killer, _killer_place) = fixture.loader.sibling_on_cpu(cpu(3));
    let (frames_before, objects_before) = frames();
    let page = match op {
        RemoteOp::Unmap => PAGE_A,
        RemoteOp::Protect => PAGE_C,
    };

    let mut guard = ConfirmGuard::hold(fixture.loader.slot(), cpu(1), (fixture.child_root, page));
    match op {
        RemoteOp::Unmap => fixture.loader.post(
            syscall::ADDRESS_SPACE_UNMAP,
            [raw(fixture.child.address_space), PAGE_A, PAGE, 0, 0],
        ),
        RemoteOp::Protect => fixture.loader.post(
            syscall::ADDRESS_SPACE_PROTECT,
            [
                raw(fixture.child.address_space),
                PAGE_C,
                PAGE,
                u64::from(Permissions::READ_EXECUTE.bits()),
                0,
            ],
        ),
    }
    wait_for_held_request(&fixture.loader);

    assert_eq!(SYSCALL_RETURN_SEQ.load(Ordering::Acquire), 0);
    assert!(!fixture.loader.is_done());
    assert_eq!(REQUEST_COUNT.load(Ordering::Acquire), 1);
    assert!(REQUESTER_POLLS.load(Ordering::Acquire) > 0);
    assert_eq!(RECORDED_ROOT.load(Ordering::Acquire), fixture.child_root);
    assert_eq!(REQUESTED_MASK.load(Ordering::Acquire), bit(cpu(1)));
    assert_eq!(ANSWERED_MASK.load(Ordering::Acquire), 0);
    if matches!(op, RemoteOp::Unmap) {
        assert_eq!(FRAME_RELEASE_SEQ.load(Ordering::Acquire), 0);
        assert_eq!(frames(), (frames_before, objects_before));
    } else {
        assert_eq!(EXECUTE_GRANT_SEQ.load(Ordering::Acquire), 0);
    }

    // End the child from CPU 3 while CPU 1's answer is still held back.
    assert_eq!(
        killer.call(
            syscall::PROCESS_END,
            [raw(fixture.child.process), 0, 0, 0, 0]
        ),
        Ok(0)
    );
    assert!(
        settles(|| is_settled(fixture.child_id)),
        "child settles while the confirmation answer is held back"
    );

    // Confirm CPU 2 is still polling its pending confirmation ticket even after
    // the child has settled.
    let polls_after_settle = REQUESTER_POLLS.load(Ordering::Acquire);
    spin_until(|| {
        REQUESTER_POLLS.load(Ordering::Acquire) > polls_after_settle
            || SYSCALL_RETURN_SEQ.load(Ordering::Acquire) != 0
            || fixture.loader.is_done()
    });
    assert_eq!(
        SYSCALL_RETURN_SEQ.load(Ordering::Acquire),
        0,
        "loader syscall returned before CPU 1 confirmed after target settlement"
    );
    assert!(
        !fixture.loader.is_done(),
        "loader must still wait for its confirmation answer after target settlement"
    );
    assert_eq!(ANSWERED_MASK.load(Ordering::Acquire), 0);
    assert_eq!(ANSWERED_SEQ.load(Ordering::Acquire), 0);

    guard.release_answer();
    assert_eq!(
        fixture.loader.finish(),
        Err(AxiomError::NotFound),
        "changer must find the ended shell after confirmation"
    );
    assert_eq!(ANSWERED_MASK.load(Ordering::Acquire), bit(cpu(1)));
    let answered = ANSWERED_SEQ.load(Ordering::Acquire);
    let returned = SYSCALL_RETURN_SEQ.load(Ordering::Acquire);
    assert!(
        answered != 0 && returned != 0 && answered < returned,
        "loader returned before CPU 1 confirmed (answered={answered}, returned={returned})"
    );
    if matches!(op, RemoteOp::Protect) {
        assert_eq!(
            EXECUTE_GRANT_SEQ.load(Ordering::Acquire),
            0,
            "ended child must never receive execute access"
        );
    }
}
