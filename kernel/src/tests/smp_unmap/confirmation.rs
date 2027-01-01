//! Controlled confirmation on secondary idle stacks and during a migrating system call.

use core::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, AtomicUsize, Ordering};

use abi::{AxiomError, Rights, memory::Permissions, syscall};
use cpu_state::{CpuIndex, MAX_CPUS, PerCpu, RootOn};
use mapping_table::{Placement, Span};
use object_arena::ObjectId;
use shell_core::Console;

use super::{FREE, PAGE, RW, RX, RootStep, Space, Victim};
use crate::arch::{self, paging};
use crate::console::{self, shell::ShellTask};
use crate::memory::{self, Pages};
use crate::objects::{
    address_space::{self, Change, Target},
    with_objects,
};
use crate::synchronization::{Lock, LockName};
use crate::tests::proxy::{DATA, Proxy, raw};

const LOAD: u8 = 1;
const LOAD_PAUSED: u8 = 2;
const READ_ACROSS_UNMAP: u8 = 3;
const LOCK: u8 = 4;
const UNMAP: u8 = 5;
const MASK_TIMER: u8 = 6;
const UNMASK_TIMER: u8 = 7;
const CONFIRM: u8 = 8;
const HOLD_CONSOLE: u8 = 9;
const REMOVE_GROUP: u8 = 10;
const LONG_WRITE: u8 = 11;
const GROW_HEAP: u8 = 12;
static WRITE_MIDWAY: AtomicBool = AtomicBool::new(false);
static TEST_SETTLEMENT: AtomicBool = AtomicBool::new(false);
static SETTLED_DURING_WRITE: AtomicBool = AtomicBool::new(false);

/// Called by the reaper while the other CPU owns the console.
pub(crate) fn settled_process() {
    if TEST_SETTLEMENT.swap(false, Ordering::Relaxed) {
        console::log(format_args!(
            "smp-unmap: reaper finished beside the writer\n"
        ));
        SETTLED_DURING_WRITE.store(true, Ordering::Release);
    }
}

type GroupResult = Result<(u64, Option<RootOn>), AxiomError>;
static MOVE_GROUP: AtomicBool = AtomicBool::new(false);
static GROUP: Lock<Option<(Change, Span)>> = Lock::new(LockName::Test, None);
static GROUP_RESULT: Lock<Option<GroupResult>> = Lock::new(LockName::Test, None);

struct Work {
    command: AtomicU8,
    argument: AtomicU64,
    result: AtomicU64,
    done: AtomicBool,
}

static WORK: PerCpu<Work> = PerCpu::new(
    [const {
        Work {
            command: AtomicU8::new(0),
            argument: AtomicU64::new(0),
            result: AtomicU64::new(0),
            done: AtomicBool::new(true),
        }
    }; MAX_CPUS],
);

static ACTIVE: AtomicBool = AtomicBool::new(false);
static REQUESTED: AtomicU64 = AtomicU64::new(0);
static REQUESTS: AtomicU32 = AtomicU32::new(0);
static ANSWERED: AtomicU64 = AtomicU64::new(0);
static HOLD_ANSWERS: AtomicU64 = AtomicU64::new(0);
static SEEN_HELD: AtomicU64 = AtomicU64::new(0);
static LOSE_NUDGES: AtomicU64 = AtomicU64::new(0);
static READ_OLD: AtomicU64 = AtomicU64::new(0);
static READ_REPLACEMENT: AtomicBool = AtomicBool::new(false);
static CROSSING: AtomicU64 = AtomicU64::new(0);
static CROSSED: AtomicU64 = AtomicU64::new(0);
static READY_TO_LOCK: AtomicBool = AtomicBool::new(false);

static PAUSE_LOAD: AtomicU8 = AtomicU8::new(0);
static AT_LOAD: AtomicBool = AtomicBool::new(false);

static CHECK_SPACE: AtomicU32 = AtomicU32::new(0);
static FRAMES_BEFORE: AtomicU64 = AtomicU64::new(0);
static CHECK_PROTECT: AtomicBool = AtomicBool::new(false);
static DIAGNOSTIC_CPU: AtomicU64 = AtomicU64::new(0);
static EXPECT_REPORTS: AtomicU8 = AtomicU8::new(0);
const REAL_CLOCK: u64 = u64::MAX;
static CLOCK: AtomicU64 = AtomicU64::new(REAL_CLOCK);
static REPEAT_AT: AtomicU64 = AtomicU64::new(0);
static CONSOLE_HELD: AtomicBool = AtomicBool::new(false);
static GROW_WHILE_WAITING: AtomicBool = AtomicBool::new(false);

pub(super) fn active() -> bool {
    ACTIVE.load(Ordering::Relaxed)
}

pub(crate) fn requested(cpu: CpuIndex) {
    if active() {
        REQUESTED.fetch_or(bit(cpu), Ordering::Relaxed);
    }
}

pub(crate) fn answered(cpu: CpuIndex) {
    if active() {
        ANSWERED.fetch_or(bit(cpu), Ordering::Relaxed);
    }
}

pub(crate) fn answer_held(cpu: CpuIndex) -> bool {
    let held = HOLD_ANSWERS.load(Ordering::Acquire) & bit(cpu) != 0;
    if held {
        SEEN_HELD.fetch_or(bit(cpu), Ordering::Release);
    }
    held
}

pub(crate) fn nudge_lost(cpu: CpuIndex) -> bool {
    LOSE_NUDGES.load(Ordering::Relaxed) & bit(cpu) != 0
}

pub(crate) fn asked(cpu: CpuIndex, root: u64) {
    if !active() {
        return;
    }
    REQUESTS.fetch_add(1, Ordering::Relaxed);
    let crossing = CROSSING.load(Ordering::Acquire);
    if crossing & bit(cpu) != 0 {
        CROSSED.fetch_or(bit(cpu), Ordering::AcqRel);
        while CROSSED.load(Ordering::Acquire) != crossing {
            core::hint::spin_loop();
        }
    }

    let space = CHECK_SPACE.swap(0, Ordering::AcqRel);
    if space != 0 {
        let held = HOLD_ANSWERS.load(Ordering::Relaxed);
        while SEEN_HELD.load(Ordering::Acquire) & held != held {
            core::hint::spin_loop();
        }
        let span = Span::new(FREE, PAGE).expect("a page");
        with_objects(|arena, _| {
            let address_space = arena
                .get(ObjectId::from_raw(space))
                .expect("the target object")
                .as_address_space()
                .expect("a live address space");
            assert_eq!(address_space.root(), root);
            assert!(
                address_space.mappings().is_changing(span),
                "the range stays marked"
            );
        });
        assert_eq!(
            frames(),
            FRAMES_BEFORE.load(Ordering::Relaxed),
            "a frame was freed early"
        );
        if CHECK_PROTECT.load(Ordering::Relaxed) {
            let access = memory::user_access(root, FREE).expect("the read-only intermediate page");
            assert!(
                !access.writable && !access.executable,
                "new access before confirmation"
            );
        } else {
            assert!(memory::user_access(root, FREE).is_none());
        }
        if GROW_WHILE_WAITING.swap(false, Ordering::AcqRel) {
            work(cpu_index(3), GROW_HEAP, 0);
            assert_eq!(ANSWERED.load(Ordering::Acquire) & held, 0);
        }
        CLOCK.store(999, Ordering::Relaxed);
    }
}

pub(crate) fn ticks(cpu: CpuIndex, real: u64) -> u64 {
    let clock = CLOCK.load(Ordering::Relaxed);
    if cpu == CpuIndex::BOOT && clock != REAL_CLOCK {
        clock
    } else {
        real
    }
}

pub(crate) fn reported(cpu: CpuIndex) {
    if DIAGNOSTIC_CPU.load(Ordering::Relaxed) == bit(cpu) {
        EXPECT_REPORTS.fetch_add(1, Ordering::Relaxed);
    }
}

pub(crate) fn polled(cpu: CpuIndex, now: u64) {
    if cpu != CpuIndex::BOOT || DIAGNOSTIC_CPU.load(Ordering::Relaxed) == 0 {
        return;
    }

    let reports = EXPECT_REPORTS.load(Ordering::Relaxed);
    let next = match now {
        999 => {
            assert_eq!(reports, 0, "reported before 1,000 ticks");
            1_000
        }
        1_000 if CONSOLE_HELD.load(Ordering::Acquire) => {
            assert_eq!(reports, 0, "output bypassed the console lock");
            CONSOLE_HELD.store(false, Ordering::Release);
            arch::nudge(cpu_index(2));
            join(cpu_index(2));
            1_001
        }
        1_000 | 1_001 => {
            assert_eq!(reports, 1, "first available diagnostic tick");
            REPEAT_AT.store(now + 6_000, Ordering::Relaxed);
            now + 5_999
        }
        _ if now + 1 == REPEAT_AT.load(Ordering::Relaxed) => {
            assert_eq!(reports, 1, "diagnostic repeated before 6,000 ticks");
            now + 1
        }
        7_000 | 7_001 => {
            assert_eq!(reports, 2, "repeat diagnostic after 6,000 ticks");
            let peer = DIAGNOSTIC_CPU.swap(0, Ordering::Relaxed);
            HOLD_ANSWERS.fetch_and(!peer, Ordering::Release);
            now + 1
        }
        _ => panic!("diagnostic repeated before its interval"),
    };
    CLOCK.store(next, Ordering::Relaxed);
}

pub(super) fn at_root(step: RootStep) {
    let stage = match step {
        RootStep::Loading => 1,
        RootStep::Loaded => 2,
        RootStep::Published => return,
    };
    if PAUSE_LOAD.load(Ordering::Relaxed) == stage {
        AT_LOAD.store(true, Ordering::Release);
        arch::nudge(CpuIndex::BOOT);
        wait_until(|| PAUSE_LOAD.load(Ordering::Acquire) != stage);
    }
}

pub(crate) fn has_work(cpu: CpuIndex) -> bool {
    WORK.get(cpu).command.load(Ordering::Acquire) != 0
}

/// Runs on the named CPU's idle stack, with interrupts on. It never switches
/// threads. The boot CPU keeps the test spaces alive until their roots leave.
pub(crate) fn run_work(cpu: CpuIndex) {
    let work = WORK.get(cpu);
    let command = work.command.swap(0, Ordering::AcqRel);
    let argument = work.argument.load(Ordering::Relaxed);
    match command {
        LOAD | LOAD_PAUSED => {
            // SAFETY: the boot CPU supplies a live root and keeps it live
            // until the secondary has switched back to the kernel root.
            // Leave IRQs on so the paused load can answer nudges. No handler
            // switches roots on these idle stacks.
            unsafe { arch::switch_address_space(cpu, argument) };
        }
        READ_ACROSS_UNMAP => {
            let word = argument as *const u64;
            // SAFETY: the boot CPU keeps the first test page mapped until
            // every peer has read it.
            assert_eq!(unsafe { word.read_volatile() }, 17);
            READ_OLD.fetch_or(bit(cpu), Ordering::Release);
            arch::nudge(CpuIndex::BOOT);
            if cpu.get() == 1 {
                // Keep one active reader to check a cached translation even
                // on an emulator that drops the TLB when it halts.
                while !READ_REPLACEMENT.load(Ordering::Acquire) {
                    core::hint::spin_loop();
                }
            } else {
                wait_until(|| READ_REPLACEMENT.load(Ordering::Acquire));
            }

            // SAFETY: the boot CPU has installed the replacement page
            // and waits for this read before changing it again.
            let value = unsafe { word.read_volatile() };
            work.result.store(value, Ordering::Relaxed);
        }
        LOCK => {
            arch::disable_interrupts();
            READY_TO_LOCK.store(true, Ordering::Release);
            arch::nudge(CpuIndex::BOOT);
            with_objects(|_, _| ());
            arch::enable_interrupts();
        }
        UNMAP => {
            let id = ObjectId::from_raw(u32::try_from(argument).expect("object ID"));
            let span = Span::new(FREE, PAGE).expect("a page");
            let change = with_objects(|arena, _| {
                address_space::begin_unmap(arena, id, (span, mapping_table::Afterward::Free))
            });
            change
                .ok()
                .expect("an unmap")
                .complete(|| ())
                .expect("remove access");
        }
        REMOVE_GROUP => {
            let (change, part) = GROUP.lock().take().expect("one removal group");
            let result = change.change_entries(part);
            *GROUP_RESULT.lock() = Some(result);
        }
        MASK_TIMER => arch::testing::stop_test_timer(),
        UNMASK_TIMER => arch::testing::resume_test_timer(),
        CONFIRM => paging::confirm(argument),
        HOLD_CONSOLE => console::hold_for_test(|| {
            CONSOLE_HELD.store(true, Ordering::Release);
            arch::nudge(CpuIndex::BOOT);
            wait_until(|| !CONSOLE_HELD.load(Ordering::Acquire));
        }),
        LONG_WRITE => console::long_write_for_test(|| {
            WRITE_MIDWAY.store(true, Ordering::Release);
            arch::nudge(CpuIndex::BOOT);
            while !SETTLED_DURING_WRITE.load(Ordering::Acquire) {
                core::hint::spin_loop();
            }
        }),
        GROW_HEAP => memory::grow_heap().expect("growth before the unmap is confirmed"),
        _ => panic!("no confirmation test command {command}"),
    }
    work.done.store(true, Ordering::Release);
    arch::nudge(CpuIndex::BOOT);
}

fn cpu_index(index: usize) -> CpuIndex {
    CpuIndex::new(index).expect("a test CPU")
}

const fn bit(cpu: CpuIndex) -> u64 {
    1 << cpu.get()
}

fn post(cpu: CpuIndex, command: u8, argument: u64) {
    let work = WORK.get(cpu);
    assert!(work.done.swap(false, Ordering::AcqRel));
    work.argument.store(argument, Ordering::Relaxed);
    work.command.store(command, Ordering::Release);
    arch::nudge(cpu);
}

fn join(cpu: CpuIndex) -> u64 {
    let work = WORK.get(cpu);
    wait_until(|| work.done.load(Ordering::Acquire));
    work.result.load(Ordering::Relaxed)
}

fn wait_until(ready: impl Fn() -> bool) {
    arch::disable_interrupts();
    while !ready() {
        arch::enable_interrupts_and_wait();
        arch::disable_interrupts();
    }
    arch::enable_interrupts();
}

fn work(cpu: CpuIndex, command: u8, argument: u64) -> u64 {
    post(cpu, command, argument);
    join(cpu)
}

/// Runs the first group on an idle stack, as if the caller migrated to
/// the boot CPU before the second group.
pub(crate) fn remote_group(change: &Change, part: Span) -> Option<GroupResult> {
    if !MOVE_GROUP.swap(false, Ordering::Relaxed) {
        return None;
    }

    let peer = cpu_index(1);
    *GROUP.lock() = Some((change.clone(), part));
    post(peer, REMOVE_GROUP, 0);
    // Keep the boot CPU's cached translation while the other CPU removes it.
    while !WORK.get(peer).done.load(Ordering::Acquire) {
        core::hint::spin_loop();
    }
    Some(
        GROUP_RESULT
            .lock()
            .take()
            .expect("the peer ran the removal group"),
    )
}

static PARK_SLOT: AtomicUsize = AtomicUsize::new(usize::MAX);

pub(crate) fn park_between_groups() {
    use crate::scheduler::{self, Block};

    if PARK_SLOT
        .compare_exchange(
            scheduler::current_slot(),
            usize::MAX,
            Ordering::AcqRel,
            Ordering::Relaxed,
        )
        .is_ok()
    {
        assert_eq!(arch::cpu_index(), cpu_index(1));
        scheduler::park(Block::Until(u64::MAX));
        assert_eq!(arch::cpu_index(), cpu_index(2));
    }
}

pub(super) fn scheduled() {
    use crate::scheduler::{self, Block, ThreadSet, ThreadState};
    use crate::tests::hooks::{resources, warm_up};
    use crate::tests::mem_client::Client;
    use crate::tests::proxy::start_of;
    use crate::tests::smp_fixture::{Placement as CpuPlacement, cpu, spin_until};

    warm_up();
    let before = resources();
    arch::testing::enable_test_scheduling();
    let ((mut proxy, _), caller) = Proxy::on_cpu(cpu(1), &[]);
    let handle = proxy
        .call(syscall::ADDRESS_SPACE_SELF, [0; 5])
        .expect("address space");
    let space = abi::Handle::from_raw(u32::try_from(handle).expect("handle value"));
    let mut client = Client { proxy, space };
    let length = 1024 * PAGE;
    let last = FREE + length - PAGE;
    assert_eq!(client.map_new(FREE, length), Ok(FREE));
    client.proxy.write(last, &71_u64.to_le_bytes());

    let thread = client.proxy.create_thread().expect("reader");
    let reader_slot = client.proxy.slot_behind(thread);
    let reader = CpuPlacement::new(reader_slot, cpu_index(1));
    let start = start_of(arch::testing::programs::Program::LoadAndWait, [last, DATA]);
    let args = client.proxy.start_args(thread, &start);
    assert_eq!(client.proxy.call(syscall::THREAD_START, args), Ok(0));
    spin_until(|| {
        let mut value = [0; 8];
        client.proxy.read(DATA, &mut value);
        u64::from_le_bytes(value) == 71
    });

    let slot = client.proxy.slot();
    ACTIVE.store(true, Ordering::Release);
    clear_observations();
    PARK_SLOT.store(slot, Ordering::Release);
    let (number, args) = client.unmap_args(FREE, length);
    client.proxy.post(number, args);
    spin_until(|| {
        scheduler::state(slot) == ThreadState::Blocked(Block::Until(u64::MAX))
            && scheduler::claimed_on(slot).is_none()
            && scheduler::claimed_on(reader_slot) == Some(cpu_index(1))
    });
    caller.set(cpu_index(2));
    scheduler::wake(ThreadSet::only(slot));
    arch::nudge(cpu_index(2));
    assert_eq!(client.proxy.finish(), Ok(0));
    observed(bit(cpu_index(1)), 1);
    ACTIVE.store(false, Ordering::Release);
    assert!(memory::user_access(client.hooks().root, last).is_none());
    drop((client, reader, caller));
    assert_eq!(resources(), before);
    console::println!("smp-unmap: migrated syscall confirmed its old CPU");
}

fn frames() -> u64 {
    memory::stats().expect("memory counters").frames_in_use
}

fn map_value(space: Space, at: u64, value: u64) {
    address_space::map_new_object(space.id, at, RW, page_with(value)).expect("map a test page");
}

fn page_with(value: u64) -> Pages {
    let mut pages = Pages::new(1).expect("a frame");
    pages.write(0, &value.to_ne_bytes()).expect("a word");
    pages
}

fn reserve(space: Space, at: u64) {
    with_objects(|arena, _| {
        address_space::reserve(arena, space.id, (Target::At(at, Placement::InFree), PAGE))
            .ok()
            .expect("reserve the gap");
    });
}

fn clear_observations() {
    REQUESTED.store(0, Ordering::Relaxed);
    REQUESTS.store(0, Ordering::Relaxed);
    ANSWERED.store(0, Ordering::Relaxed);
}

fn observed(mask: u64, requests: u32) {
    assert_eq!(REQUESTS.load(Ordering::Relaxed), requests);
    assert_eq!(REQUESTED.load(Ordering::Relaxed), mask);
    assert_eq!(ANSWERED.load(Ordering::Relaxed), mask);
}

fn removes_on_two_cpus(space: Space, kernel: u64) {
    map_value(space, FREE, 17);
    reserve(space, FREE + PAGE);
    map_value(space, FREE + 2 * PAGE, 29);
    let replacement = page_with(41);
    let change = space.begin_unmap(FREE, 3 * PAGE);
    let word = arch::pointer_at::<u64>(FREE);

    // SAFETY: the test holds the root until it restores the kernel root.
    unsafe { arch::switch_address_space(CpuIndex::BOOT, space.root) };
    // SAFETY: the first test page is mapped in the active root.
    assert_eq!(unsafe { word.read_volatile() }, 17);

    MOVE_GROUP.store(true, Ordering::Relaxed);
    change
        .complete(|| assert!(!MOVE_GROUP.load(Ordering::Relaxed)))
        .expect("remove both groups");
    address_space::map_new_object(space.id, FREE, RW, replacement)
        .expect("map a different frame in the active root");
    // SAFETY: the replacement page is mapped in the active root.
    let value = unsafe { word.read_volatile() };
    assert_eq!(
        value, 41,
        "the asking CPU kept the page removed on another CPU"
    );

    // SAFETY: the kernel root outlives the fixture.
    unsafe { arch::switch_address_space(CpuIndex::BOOT, kernel) };
    space.unmap(FREE);
    console::println!("smp-unmap: local translation after migration passed");
}

pub(super) fn run() {
    let kernel = paging::active_root();
    let a = Victim::new(arch::testing::programs::Program::Load);
    let b = Victim::new(arch::testing::programs::Program::Load);
    let first = cpu_index(1);
    let second = cpu_index(2);

    ACTIVE.store(true, Ordering::Release);
    console::println!("smp-unmap: asking seven peers before reuse");
    map_value(a.space, FREE, 17);
    let replacement = page_with(29);
    for peer in CpuIndex::all().skip(1) {
        work(peer, LOAD, a.space.root);
        post(peer, READ_ACROSS_UNMAP, FREE);
    }
    wait_until(|| READ_OLD.load(Ordering::Acquire) == 0xfe);
    clear_observations();
    a.space.unmap(FREE);
    observed(0xfe, 1);
    address_space::map_new_object(a.space.id, FREE, RW, replacement)
        .expect("map a different frame");
    READ_REPLACEMENT.store(true, Ordering::Release);
    for peer in CpuIndex::all().skip(1) {
        arch::nudge(peer);
    }
    for peer in CpuIndex::all().skip(1) {
        assert_eq!(join(peer), 29);
        if peer != first {
            work(peer, LOAD, kernel);
        }
    }

    console::println!("smp-unmap: keeping a marked range until the reply");
    work(first, MASK_TIMER, 0);
    work(second, LOAD, b.space.root);
    clear_observations();
    let before = frames();
    let heap = memory::stats().expect("memory stats").heap_size;
    post(second, HOLD_CONSOLE, 0);
    wait_until(|| CONSOLE_HELD.load(Ordering::Acquire));
    arm_delay(a.space, first, Removal::Unmap);
    GROW_WHILE_WAITING.store(true, Ordering::Release);
    a.space.unmap(FREE);
    CLOCK.store(REAL_CLOCK, Ordering::Relaxed);
    observed(bit(first), 1);
    assert_eq!(EXPECT_REPORTS.load(Ordering::Relaxed), 2);
    console::println!("smp-unmap: diagnostic ticks and busy console passed");
    let added = memory::stats().expect("memory stats").heap_size - heap;
    assert_eq!(added, 256 * 1024);
    assert_eq!(frames() + 1, before + added as u64 / PAGE);
    console::println!("smp-unmap: heap grew while the revoked page awaited confirmation");
    work(first, UNMASK_TIMER, 0);

    console::println!("smp-unmap: confirming a sparse pass on a timer tick");
    map_value(b.space, FREE, 17);
    reserve(b.space, FREE + PAGE);
    map_value(b.space, FREE + 2 * PAGE, 29);
    clear_observations();
    LOSE_NUDGES.store(bit(second), Ordering::Release);
    b.space
        .begin_unmap(FREE, 3 * PAGE)
        .complete(|| ())
        .expect("sparse unmap");
    LOSE_NUDGES.store(0, Ordering::Release);
    observed(bit(second), 1);
    reserve(b.space, FREE);
    clear_observations();
    b.space.unmap(FREE);
    observed(0, 0);

    work(first, LOAD, kernel);
    work(second, LOAD, kernel);
    removes_on_two_cpus(b.space, kernel);
    work(first, LOAD, a.space.root);

    console::println!("smp-unmap: confirming both roots during a load");
    for (stage, (from, to)) in [(1, (a.space, b.space)), (2, (b.space, a.space))] {
        map_value(from, FREE, 17);
        map_value(to, FREE, 29);
        work(second, LOAD, kernel);
        AT_LOAD.store(false, Ordering::Relaxed);
        PAUSE_LOAD.store(stage, Ordering::Release);
        post(first, LOAD_PAUSED, to.root);
        wait_until(|| AT_LOAD.load(Ordering::Acquire));
        clear_observations();
        from.unmap(FREE);
        observed(bit(first), 1);
        clear_observations();
        to.unmap(FREE);
        observed(bit(first), 1);
        PAUSE_LOAD.store(0, Ordering::Release);
        arch::nudge(first);
        join(first);
        map_value(from, FREE, 17);
        clear_observations();
        from.unmap(FREE);
        observed(0, 1);
    }

    console::println!("smp-unmap: waiting for a CPU spinning with interrupts off");
    READY_TO_LOCK.store(false, Ordering::Relaxed);
    clear_observations();
    lock_wait(a.space.root, first, second);

    console::println!("smp-unmap: crossing two removal passes");
    map_value(a.space, FREE, 17);
    map_value(b.space, FREE, 29);
    work(first, LOAD, b.space.root);
    work(second, LOAD, a.space.root);
    clear_observations();
    let crossing = bit(first) | bit(second);
    HOLD_ANSWERS.store(crossing, Ordering::Release);
    CROSSING.store(crossing, Ordering::Release);
    post(first, UNMAP, u64::from(a.space.id.to_raw()));
    post(second, UNMAP, u64::from(b.space.id.to_raw()));
    join(first);
    join(second);
    observed(crossing, 2);
    CROSSING.store(0, Ordering::Release);
    HOLD_ANSWERS.store(0, Ordering::Release);

    console::println!("smp-unmap: confirming before giving executable access");
    super::map(a.space, a.object, RW);
    clear_observations();
    arm_delay(a.space, second, Removal::Protect);
    a.space
        .begin_protect((FREE, PAGE), RX)
        .complete(|| ())
        .expect("protect");
    CLOCK.store(REAL_CLOCK, Ordering::Relaxed);
    observed(bit(second), 1);
    assert_eq!(EXPECT_REPORTS.load(Ordering::Relaxed), 2);
    assert!(
        memory::user_access(a.space.root, FREE)
            .expect("code mapping")
            .executable
    );
    clear_observations();
    super::protect(a.space, RX);
    observed(0, 0);

    clear_observations();
    super::protect(a.space, Permissions::NONE);
    observed(bit(second), 1);
    assert!(memory::user_access(a.space.root, FREE).is_none());
    clear_observations();
    super::protect(a.space, RX);
    observed(0, 0);

    console::println!("smp-unmap: finishing a removal when its target ends");
    let farther = FREE + 2 * PAGE;
    reserve(a.space, FREE + PAGE);
    map_value(a.space, farther, 29);
    map_value(b.space, FREE, 17);
    clear_observations();
    let ended = a.space.begin_unmap(FREE, 3 * PAGE).complete(|| {
        with_objects(|arena, _| {
            arena
                .get_mut(a.space.id)
                .expect("target")
                .as_address_space_mut()
                .expect("a live address space")
                .end();
        });
    });
    assert_eq!(ended, Err(AxiomError::NotFound));
    observed(bit(second), 1);
    assert!(memory::user_access(a.space.root, farther).is_some());

    work(first, LOAD, kernel);
    work(second, LOAD, kernel);
    drop(a);
    drop(b);
    ACTIVE.store(false, Ordering::Release);
    console_and_shell(first);
    console::println!("test smp-unmap: confirmations passed");
}

struct ShellInput(core::slice::Iter<'static, u8>);

impl Console for ShellInput {
    fn write_str(&mut self, text: &str) {
        console::write_str(text);
    }

    fn try_read_byte(&mut self) -> Option<u8> {
        self.0.next().copied()
    }
}

fn console_and_shell(peer: CpuIndex) {
    let boot = crate::objects::boot_handles().expect("boot handles");
    let length = usize::try_from(syscall::MAX_WRITE_LEN).expect("the console limit");
    let mut bytes = alloc::vec![b'U'; length];
    *bytes.last_mut().expect("one record") = b'\n';
    let mut writers = [(); 3].map(|()| {
        let (mut writer, handles) = Proxy::new(&[(boot.console, Rights::WRITE)]);
        let handle = *handles.first().expect("console handle");
        writer.write(DATA, &bytes);
        (writer, handle)
    });
    let (mut user, _) = Proxy::new(&[]);
    let mut shell = ShellTask::new();
    shell.poll_on(&mut ShellInput(b"".iter()));
    console::write_str("\n");

    TEST_SETTLEMENT.store(true, Ordering::Relaxed);
    post(peer, LONG_WRITE, 0);
    wait_until(|| WRITE_MIDWAY.load(Ordering::Acquire));
    for (writer, handle) in &mut writers {
        writer.post(
            syscall::WRITE,
            [raw(*handle), DATA, syscall::MAX_WRITE_LEN, 0, 0],
        );
    }
    user.post(syscall::EXIT, [7, 0, 0, 0, 0]);
    shell.poll_on(&mut ShellInput(b"help reboot\r".iter()));
    join(peer);
    console::write_str("\n");
    assert_eq!(
        crate::process::try_wait(user.process()),
        Ok(Some(crate::process::UserReturn::Exited(7)))
    );
    console::write_str("\n");
    console::println!("smp-unmap: shell wrote after the process settled");

    let (writer, _) = writers.first().expect("one of the writers");
    full_ring(peer, writer.space().root);
    for (writer, _) in &mut writers {
        assert_eq!(writer.finish(), Ok(syscall::MAX_WRITE_LEN));
    }
}

fn full_ring(peer: CpuIndex, root: u64) {
    // Keep the receiver busy past the first reporting tick. Accounting for
    // a dropped device report must stop its attempts until the next interval.
    let kernel = paging::active_root();
    work(peer, LOAD, root);
    post(peer, HOLD_CONSOLE, 0);
    wait_until(|| CONSOLE_HELD.load(Ordering::Acquire));
    for number in 0..18 {
        console::log(format_args!("smp-unmap: ring entry {number}\n"));
    }
    HOLD_ANSWERS.store(bit(peer), Ordering::Release);
    CLOCK.store(0, Ordering::Relaxed);
    let mut pending = paging::Confirmation::start(root);
    for tick in [1_000, 1_001] {
        CLOCK.store(tick, Ordering::Relaxed);
        assert!(!pending.poll_device());
    }
    CLOCK.store(REAL_CLOCK, Ordering::Relaxed);
    HOLD_ANSWERS.store(0, Ordering::Release);
    CONSOLE_HELD.store(false, Ordering::Release);
    arch::nudge(peer);
    join(peer);
    work(peer, LOAD, kernel);
    console::flush_log();
    console::log(format_args!("smp-unmap: after the full ring\n"));
    console::flush_log();

    let mut long = "L".repeat(315);
    long.push_str("é still fits before the cut, then the rest is too long");
    console::log(format_args!("{long}"));
    console::flush_log();
}

enum Removal {
    Unmap,
    Protect,
}

fn arm_delay(space: Space, peer: CpuIndex, removal: Removal) {
    FRAMES_BEFORE.store(frames(), Ordering::Relaxed);
    CHECK_PROTECT.store(matches!(removal, Removal::Protect), Ordering::Relaxed);
    SEEN_HELD.store(0, Ordering::Relaxed);
    HOLD_ANSWERS.store(bit(peer), Ordering::Release);
    CHECK_SPACE.store(space.id.to_raw(), Ordering::Release);
    DIAGNOSTIC_CPU.store(bit(peer), Ordering::Relaxed);
    EXPECT_REPORTS.store(0, Ordering::Relaxed);
    CLOCK.store(0, Ordering::Relaxed);
}

fn lock_wait(root: u64, holder: CpuIndex, requester: CpuIndex) {
    assert_ne!(paging::active_root(), root);
    with_objects(|_, _| {
        post(holder, LOCK, 0);
        wait_until(|| READY_TO_LOCK.load(Ordering::Acquire));
        post(requester, CONFIRM, root);
        join(requester);
        assert!(!WORK.get(holder).done.load(Ordering::Acquire));
    });
    join(holder);
    observed(bit(holder), 1);
}
