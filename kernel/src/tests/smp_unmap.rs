//! `test-smp-unmap` (interactive): what another CPU could meet while page tables and
//! user memory change (ADR 0062). Hooks choose when another CPU's action takes effect.
//!
//! The harness boots the image once for each step and sends its number. The first step
//! has all checks that end well:
//!
//! - **Faults:** a change comes between a fault and the first hold of its handler. The
//!   handler drops the old translation once and the program goes on, or the fault is
//!   real and ends the program alone.
//! - **Entries:** a bit that the page walker sets during a change stays. The kernel
//!   follows no entry above a page that it did not write, and changes none.
//! - **Copies:** a program writes to the memory that the kernel copies. The copy has
//!   each word as it was at one moment and never looks at it again.
//! - **Large releases:** they take the expected number of holds, and between two of them
//!   nothing finds a page through tables that go, and no frame is free too early.
//! - **Roots:** between each two steps of a load of a root, both roots count as used.
//!
//! Each later step does something that cannot happen and has to be a panic that says so.

#![expect(clippy::expect_used, reason = "a QEMU test case fails by panicking")]

pub(crate) mod confirmation;

use core::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

use abi::memory::Permissions;
use abi::{AxiomError, ObjectKind, Rights, syscall, user};
use alloc::boxed::Box;
use alloc::vec::Vec;
use handle_table::Access;
use mapping_table::{Mapping, Placement, Span};
use object_arena::ObjectId;

use crate::arch;
use crate::arch::paging::{
    self, MapError, PageChange, Reclaimed, UpperEntry, UserAddress, UserMapping, UserPage,
    UserRange, UserSource, Words,
};
use crate::arch::testing::needed_access;
use crate::arch::testing::programs::{self, Program};
use crate::memory::{self, Pages};
use crate::objects::address_space::{self, NewMapping, Target};
use crate::objects::jobs::{PrivateBacking, assert_recount};
use crate::objects::{self, with_objects};
use crate::process::usermode::{CODE_BASE, UserContext};
use crate::process::{self, UserReturn};
use crate::scheduler::{self, Block, ThreadState};
use crate::synchronization::{Lock, LockName};
use crate::tests::checks::Checks;
use crate::tests::hooks::{Space, registrations, resources, turns_until, warm_up};
use crate::tests::mem_client::{ANY, FREE, PAGE};
use crate::tests::proxy::{DATA, PATH_B, Proxy, raw};
use crate::tests::read_step;

const R: Permissions = Permissions::READ;
const RW: Permissions = Permissions::READ_WRITE;
const RX: Permissions = Permissions::READ_EXECUTE;
/// The accessed and the dirty bit of an entry, as a page walker sets them.
const WALKER_BITS: u64 = 0b110_0000;
/// The load and the store program end with this code, and the jump reaches a
/// `write` with a handle that does not exist.
const PASSED: UserReturn = UserReturn::Exited(0xdead);
const JUMPED: UserReturn = UserReturn::Exited(100 + AxiomError::InvalidHandle.code() as u64);

/// What the next page fault does before the first hold of its handler.
static BEFORE_HOLD: Lock<Option<Box<dyn FnOnce() + Send>>> = Lock::new(LockName::Test, None);
static FAULTS: AtomicUsize = AtomicUsize::new(0);
/// Translations of the page at [`FREE`] that the handler has dropped.
static DROPS: AtomicUsize = AtomicUsize::new(0);

/// Whether the next change of an entry finds that a page walker was faster.
static WALKER_COMES: AtomicBool = AtomicBool::new(false);

/// Where the last copy of whole words began to read, and the word after whose copy the
/// program writes, as addresses in the physical alias.
static LAST_SOURCE: AtomicUsize = AtomicUsize::new(0);
static WRITE_AFTER: AtomicUsize = AtomicUsize::new(0);
/// What the kernel copies, and what the program writes meanwhile.
const OLD: u64 = 0x1111_2222_3333_4444;
const NEW: u64 = 0xaaaa_bbbb_cccc_dddd;

/// What the kernel looks like after each hold of a release but the last one.
static HOLDS: Lock<Holds> = Lock::new(
    LockName::Test,
    Holds {
        page: None,
        seen: [None; 24],
        count: 0,
    },
);

struct Holds {
    /// A page in the address space that goes, and nothing is noted without one.
    page: Option<UserAddress>,
    seen: [Option<AfterHold>; 24],
    count: usize,
}

#[derive(Clone, Copy)]
struct AfterHold {
    frames_in_use: u64,
    object_frames: u64,
    /// Whether the kernel still finds the page.
    is_mapped: bool,
}

static MAX_PARENT_SLOTS: AtomicUsize = AtomicUsize::new(0);
static WATCH_COPY_ROOT: AtomicU64 = AtomicU64::new(0);
static WATCH_COPY_CONTROL: Lock<Option<address_space::Control>> = Lock::new(LockName::Test, None);
static COPY_READS: AtomicUsize = AtomicUsize::new(0);
static UNLOCKED_COPIES: AtomicUsize = AtomicUsize::new(0);

pub(crate) fn record_parent_slots(visited: usize) {
    MAX_PARENT_SLOTS.fetch_max(visited, Ordering::Relaxed);
}

/// Checks that user-memory reads of the watched page hold its space lock.
pub(crate) fn observe_read_user_page(root: u64, virt: u64) {
    if WATCH_COPY_ROOT.load(Ordering::Acquire) != root || (virt & !(PAGE - 1)) != FREE {
        return;
    }
    let locked = WATCH_COPY_CONTROL.lock().as_ref().is_some_and(|control| {
        #[cfg(debug_assertions)]
        {
            control.is_held_here()
        }
        #[cfg(not(debug_assertions))]
        {
            control.try_lock().is_none()
        }
    });
    if !locked {
        UNLOCKED_COPIES.fetch_add(1, Ordering::Relaxed);
    }
    COPY_READS.fetch_add(1, Ordering::Release);
}

/// Loads of a root, and those of their steps at which something was wrong.
static ROOT_LOADS: AtomicUsize = AtomicUsize::new(0);
static WRONG_STEPS: AtomicUsize = AtomicUsize::new(0);
/// The address space that the kernel destroys while a CPU loads its root.
static DESTROYED: AtomicU64 = AtomicU64::new(0);

/// Where a CPU is in a load of a root.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RootStep {
    /// The new root is published as "loading".
    Loading,
    /// The CPU uses it.
    Loaded,
    /// It is published as "has", and "loading" is empty.
    Published,
}

/// Called between the steps of a root load, with interrupts off.
pub(crate) fn at_root(
    cpu_state::RootOn { cpu, root: to }: cpu_state::RootOn,
    step: RootStep,
    from: u64,
) {
    if confirmation::active() {
        confirmation::at_root(step);
        return;
    }
    let (uses, old_counts) = match step {
        RootStep::Loading => (from, true),
        RootStep::Loaded => (to, true),
        RootStep::Published => (to, false),
    };
    let is_right = paging::active_root() == uses
        && paging::is_published_on(cpu, to)
        && paging::is_published_on(cpu, from) == old_counts;
    if !is_right {
        WRONG_STEPS.fetch_add(1, Ordering::Relaxed);
    }

    if step == RootStep::Loading {
        ROOT_LOADS.fetch_add(1, Ordering::Relaxed);
        if DESTROYED.load(Ordering::Relaxed) == to {
            memory::destroy_address_space(to).expect("a panic");
        }
    }
}

/// Called with an entry that is loaded and not changed yet.
pub(crate) fn before_exchange(entry: &AtomicU64) {
    if WALKER_COMES.swap(false, Ordering::Relaxed) {
        entry.fetch_or(WALKER_BITS, Ordering::Relaxed);
    }
}

/// Called before each copy of whole words from or to a program. If the program writes
/// after one of them, `copy` copies up to there, and the program writes. Returns the words
/// that are left.
pub(crate) fn copy_in_two(words: Words, copy: impl FnOnce(Words)) -> Words {
    const WORD: usize = size_of::<u64>();

    LAST_SOURCE.store(words.from.addr(), Ordering::Relaxed);
    let write_after = WRITE_AFTER.load(Ordering::Relaxed);
    let Some((start, offset)) = [words.from.cast_mut(), words.to]
        .into_iter()
        .filter_map(|start| Some((start, write_after.checked_sub(start.addr())?)))
        .find(|&(_, offset)| offset < words.count * WORD)
    else {
        return words;
    };

    WRITE_AFTER.store(0, Ordering::Relaxed);
    let done = offset / WORD + 1;
    copy(Words {
        count: done,
        ..words
    });
    assert!(done < words.count, "the program writes behind the copy");
    for index in [done - 1, done] {
        #[expect(
            clippy::cast_ptr_alignment,
            reason = "the side of the program is aligned"
        )]
        let word = start.wrapping_add(index * WORD).cast::<u64>();
        // SAFETY: both words are part of the copy and in the page of a program, and every
        // access to them is atomic.
        unsafe { AtomicU64::from_ptr(word) }.store(NEW, Ordering::Relaxed);
    }
    Words {
        from: words.from.wrapping_add(done * WORD),
        to: words.to.wrapping_add(done * WORD),
        count: words.count - done,
    }
}

/// Called between two holds of the memory lock that release page tables or frames.
pub(crate) fn hold_is_over() {
    let Some(page) = HOLDS.lock().page else {
        return;
    };
    let stats = memory::stats().expect("memory");
    let after = AfterHold {
        frames_in_use: stats.frames_in_use,
        object_frames: stats.object_frames,
        is_mapped: memory::user_leaf(page).is_some(),
    };

    let mut holds = HOLDS.lock();
    let count = holds.count;
    if let Some(place) = holds.seen.get_mut(count) {
        *place = Some(after);
    }
    holds.count += 1;
}

/// Called by the handler of a page fault, with no lock held.
pub(crate) fn before_first_hold(_address: u64) {
    FAULTS.fetch_add(1, Ordering::Relaxed);
    before_containment();
}

/// Called with no lock held when a fault ends the program without a comparison.
pub(crate) fn before_containment() {
    let action = BEFORE_HOLD.lock().take();
    if let Some(action) = action {
        action();
    }
}

/// Called when the handler has dropped a translation.
pub(crate) fn translation_dropped(virt: u64) {
    if virt & !(PAGE - 1) == FREE {
        DROPS.fetch_add(1, Ordering::Relaxed);
    }
}

pub(super) fn run() {
    match read_step("smp-unmap") {
        b'1' => checks(),
        b'2' => entry_with_more_access(),
        b'3' => page_without_record(),
        b'4' => record_without_page(),
        b'5' => destroy_active_space(),
        b'6' => destroy_space_that_is_loaded(),
        b'7' => entry_that_is_executable(),
        b'8' => confirmation::run(),
        b'9' => confirmation::scheduled(),
        other => panic!("no step {other}"),
    }
}

fn checks() {
    let mut c = Checks::new("smp-unmap");
    warm_up();
    let baseline = resources();

    for (name, group) in [
        (
            "old translations leave nothing",
            old_translations as fn(&mut Checks),
        ),
        ("nor do entries that differ from the record", entries_differ),
        (
            "nor do entries that the kernel did not write",
            foreign_entries,
        ),
        ("nor do copies of memory that changes", changing_memory),
        ("nor do loads of roots", loads_of_roots),
        ("nor do large releases", large_releases),
    ] {
        group(&mut c);
        c.check(name)
            .equals((resources(), registrations()), (baseline.clone(), 0));
    }
    copy_during_range_changes(&mut c);
    root_growth_while_reading(&mut c);
    c.finish();
}

/// The owner copies on CPU 1 while a second process holds a handle to its
/// space and the boot CPU finishes changing that same range.
fn copy_during_range_changes(c: &mut Checks) {
    arch::testing::enable_test_scheduling();
    // Spare stacks count for the kernel and would differ with the threads before.
    process::usermode::drain_spare_stacks();
    let baseline = assert_recount(PrivateBacking::default());

    for (unmap, name) in [
        (false, "a remote copy rechecks after protection changes"),
        (true, "a remote copy rechecks after unmap"),
    ] {
        let ((mut sender, _), _placement) = Proxy::on_cpu(crate::tests::smp_fixture::cpu(1), &[]);
        let (mut observer, _) = Proxy::for_version(abi::version::CURRENT, &[]);
        let (send, _) = sender.channel().expect("a channel");
        let space = sender.space();
        space.map(FREE, b"data");
        let caller = process::object_id(observer.process()).expect("observer process");
        let view = with_objects(|arena, _| {
            process::with_handles(arena, caller, |arena, handles| {
                let access = Access::new(ObjectKind::AddressSpace, Rights::READ);
                objects::delegate_resolved(arena, (access, space.id), handles)
            })
        })
        .expect("the observer shares the owner's space handle");

        let change = if unmap {
            space.begin_unmap(FREE, PAGE)
        } else {
            space.begin_protect((FREE, PAGE), Permissions::NONE)
        };
        sender.post(syscall::SEND, [raw(send), FREE, 4, DATA, 0]);
        assert!(turns_until(
            || scheduler::state(sender.slot()) == ThreadState::Blocked(Block::Page)
        ));
        observer
            .call(syscall::ADDRESS_SPACE_INFO, [raw(view), DATA, 0, 0, 0])
            .expect("the other process can still query the shared space");
        assert_recount(PrivateBacking::default());

        change.complete(|| ()).expect("complete the change");
        assert!(turns_until(|| sender.is_done()));
        let result = sender.finish();
        assert_recount(PrivateBacking::default());
        drop(observer);
        drop(sender);
        process::usermode::drain_spare_stacks();
        assert_eq!(assert_recount(PrivateBacking::default()), baseline);
        c.check(name)
            .equals(result, Err(AxiomError::InvalidArgument));
    }

    concurrent_copy_and_change(c, baseline);
}

/// Copies on CPU 1 while another process protects or unmaps the same page
/// through a shared handle, without any mark set beforehand.
fn concurrent_copy_and_change(c: &mut Checks, baseline: job_accounting::Totals) {
    use abi::channel::{ChannelPair, MessageInfo, QUEUE_MESSAGES};

    const BEFORE: usize = 3;
    const AFTER: usize = 3;
    const MAX_SENDS: usize = 64;
    const INFO: u64 = PATH_B + 256;

    let drain_one = |proxy: &mut Proxy, recv: abi::Handle| {
        let rx = [raw(recv), DATA, 4, PATH_B, 0, INFO];
        proxy.call_six(syscall::CHANNEL_RECEIVE, rx).expect("recv");
        let (mut info, mut bytes) = ([0; MessageInfo::SIZE], [0; 4]);
        proxy.read(INFO, &mut info);
        proxy.read(DATA, &mut bytes);
        let len = u32::from_le_bytes(*info.first_chunk::<4>().expect("length"));
        assert_eq!((len, &bytes), (4, b"data"));
    };

    for (unmap, kind, name) in [
        (
            false,
            "protect",
            "copies on CPU 1 race with protect without a prior mark",
        ),
        (
            true,
            "unmap",
            "copies on CPU 1 race with unmap without a prior mark",
        ),
    ] {
        let ((mut sender, _), _placement) = Proxy::on_cpu(crate::tests::smp_fixture::cpu(1), &[]);
        let (mut observer, _) = Proxy::for_version(abi::version::CURRENT, &[]);
        sender
            .call(syscall::CHANNEL_CREATE, [64, 0, INFO, 0, 0])
            .expect("pair");
        let mut pair = [0; ChannelPair::SIZE];
        sender.read(INFO, &mut pair);
        let ([first, second], []) = pair.as_chunks::<8>() else {
            panic!("pair size");
        };
        let [send, recv] = [first, second]
            .map(|b| abi::Handle::from_raw(u32::try_from(u64::from_le_bytes(*b)).expect("handle")));
        let space = sender.space();
        space.map(FREE, b"data");
        let caller = process::object_id(observer.process()).expect("observer");
        let (view, control) = with_objects(|arena, _| {
            let view = process::with_handles(arena, caller, |arena, handles| {
                let access = Access::new(ObjectKind::AddressSpace, abi::memory::SPACE_RIGHTS);
                objects::delegate_resolved(arena, (access, space.id), handles)
            })
            .expect("shared handle");
            let objects::Object::AddressSpace(space) = arena.get(space.id).expect("space") else {
                panic!("sender space kind");
            };
            (view, space.control())
        });

        COPY_READS.store(0, Ordering::Relaxed);
        UNLOCKED_COPIES.store(0, Ordering::Relaxed);
        let old = WATCH_COPY_CONTROL.lock().replace(control);
        drop(old);
        WATCH_COPY_ROOT.store(space.root, Ordering::Release);

        let send_args = [raw(send), FREE, 4, PATH_B, 0];
        let (mut before_ok, mut after_err, mut queued) = (0_usize, 0_usize, 0_usize);
        for _ in 0..BEFORE {
            sender.call(syscall::CHANNEL_SEND, send_args).expect("copy");
            before_ok += 1;
            queued += 1;
            if queued >= QUEUE_MESSAGES - 1 {
                drain_one(&mut sender, recv);
                queued -= 1;
            }
        }
        let (change_no, change_args) = if unmap {
            (syscall::ADDRESS_SPACE_UNMAP, [raw(view), FREE, PAGE, 0, 0])
        } else {
            let none = u64::from(Permissions::NONE.bits());
            (
                syscall::ADDRESS_SPACE_PROTECT,
                [raw(view), FREE, PAGE, none, 0],
            )
        };
        let (mut sends, mut in_flight) = (before_ok, true);
        sender.post(syscall::CHANNEL_SEND, send_args);
        observer.post(change_no, change_args);
        loop {
            if in_flight && sender.is_done() {
                in_flight = false;
                match sender.finish() {
                    Ok(0) => {
                        assert_eq!(after_err, 0, "copy succeeded after refusal");
                        before_ok += 1;
                        queued += 1;
                        if queued >= QUEUE_MESSAGES - 1 {
                            drain_one(&mut sender, recv);
                            queued -= 1;
                        }
                    }
                    Err(AxiomError::InvalidArgument) => after_err += 1,
                    other => panic!("unexpected copy result: {other:?}"),
                }
            }
            if !in_flight && after_err < AFTER && (observer.is_done() || sends < MAX_SENDS) {
                sends += 1;
                sender.post(syscall::CHANNEL_SEND, send_args);
                in_flight = true;
            }
            if observer.is_done() && !in_flight && after_err >= AFTER {
                break;
            }
            scheduler::kernel_yield();
        }
        observer.finish().expect("concurrent change");
        let info_args = [raw(view), DATA, 0, 0, 0];
        observer
            .call(syscall::ADDRESS_SPACE_INFO, info_args)
            .expect("query");
        for _ in 0..queued {
            drain_one(&mut sender, recv);
        }
        let rx = [raw(recv), DATA, 4, PATH_B, 0, INFO];
        assert_eq!(
            sender.call_six(syscall::CHANNEL_RECEIVE, rx),
            Err(AxiomError::Busy)
        );

        WATCH_COPY_ROOT.store(0, Ordering::Release);
        let watched = WATCH_COPY_CONTROL.lock().take();
        drop(watched);
        let reads = COPY_READS.load(Ordering::Acquire);
        let unlocked = UNLOCKED_COPIES.load(Ordering::Relaxed);
        crate::console::log(format_args!(
            "smp-unmap: concurrent {kind} ran {before_ok} copies before and {after_err} refused after\n"
        ));

        assert_recount(PrivateBacking::default());
        drop(observer);
        drop(sender);
        process::usermode::drain_spare_stacks();
        assert_eq!(assert_recount(PrivateBacking::default()), baseline);
        let ok = (
            before_ok >= BEFORE,
            after_err == AFTER,
            reads == before_ok,
            unlocked,
        );
        c.check(name).equals(ok, (true, true, true, 0));
    }
}

/// Another CPU reads its own space through system calls while this CPU grows the
/// root registry across both growth steps (32 -> 64 -> 128).
fn root_growth_while_reading(c: &mut Checks) {
    arch::testing::enable_test_scheduling();
    let ((mut reader, _), _placement) = Proxy::on_cpu(crate::tests::smp_fixture::cpu(1), &[]);
    let space_handle = abi::Handle::from_raw(
        u32::try_from(
            reader
                .call(syscall::ADDRESS_SPACE_SELF, [0; 5])
                .expect("reader space"),
        )
        .expect("handle fits"),
    );
    let reader_space = process::address_space_object(reader.process()).expect("reader space id");
    let before = with_objects(|arena, _| {
        arena
            .get(reader_space)
            .expect("reader space")
            .as_address_space()
            .expect("address space")
            .registered_root()
    });
    assert_eq!(memory::root_registry_capacity(), 32);

    let mut spaces = Vec::new();
    let target = memory::MAX_ADDRESS_SPACES - memory::stats().expect("stats").address_spaces;
    let mut reads = 0_usize;
    for index in 0..target {
        let live = memory::stats().expect("stats").address_spaces;
        if live == 32 || live == 64 {
            reader.post(
                syscall::ADDRESS_SPACE_INFO,
                [raw(space_handle), DATA, 0, 0, 0],
            );
        }
        spaces.push(address_space::create().expect("grow root registry"));
        if live == 32 || live == 64 {
            reader.finish().expect("reader syscall during root growth");
            reads += 1;
        }
        if index % 16 == 0 {
            reader
                .call(
                    syscall::ADDRESS_SPACE_INFO,
                    [raw(space_handle), DATA, 0, 0, 0],
                )
                .expect("reader syscall after growth step");
            reads += 1;
        }
    }

    let after = with_objects(|arena, _| {
        arena
            .get(reader_space)
            .expect("reader space")
            .as_address_space()
            .expect("address space")
            .registered_root()
    });
    let capacity = memory::root_registry_capacity();
    for id in spaces {
        objects::release(&[id]);
    }
    reader
        .call(
            syscall::ADDRESS_SPACE_INFO,
            [raw(space_handle), DATA, 0, 0, 0],
        )
        .expect("reader syscall after cleanup");
    reader.close(space_handle).expect("close space handle");
    drop(reader);
    c.check("another CPU reads its space across root-registry growth")
        .equals(
            (after, capacity, reads >= 2),
            (before, memory::MAX_ADDRESS_SPACES, true),
        );
}

/// A program that has not started, and an object of one page that holds the test
/// programs. The program uses the page at [`FREE`].
struct Victim {
    context: UserContext,
    space: Space,
    program: Program,
    object: ObjectId,
}

impl Victim {
    fn new(program: Program) -> Self {
        let context = UserContext::new().expect("context");
        let space = Space {
            id: context.space().expect("address space"),
            root: context.root().expect("address space"),
        };
        let target = if program == Program::Jump {
            FREE + programs::offset(Program::Hello)
        } else {
            FREE
        };
        let entry = CODE_BASE + programs::offset(program);
        process::configure(context.handle(), entry, [target, 0, 0, 0]).expect("configure");

        let mut pages = Pages::new(1).expect("a page");
        pages.write(0, programs::image()).expect("one page");
        let mut pages = Some(pages);
        let object = with_objects(|arena, _| objects::insert_memory(arena, &mut pages))
            .expect("a memory object");
        Self {
            context,
            space,
            program,
            object,
        }
    }

    /// The page, mapped with `permissions`.
    fn with_page(program: Program, permissions: Permissions) -> Self {
        let victim = Self::new(program);
        map(victim.space, victim.object, permissions);
        victim
    }

    /// Runs the program and returns whether its access worked. A fault at another
    /// address, or any other end, fails the case.
    fn works(&self) -> bool {
        process::start(self.context.handle()).expect("start");
        let end = self.context.wait().expect("the program ends");
        let passed = if self.program == Program::Jump {
            JUMPED
        } else {
            PASSED
        };
        match end {
            UserReturn::Fault(fault) => {
                let page = fault.address.map(|address| address & !(PAGE - 1));
                assert_eq!(page, Some(FREE), "a fault elsewhere");
                false
            }
            UserReturn::Exited(_) | UserReturn::Ended | UserReturn::FaultPortClosed => {
                assert_eq!(end, passed, "another end");
                true
            }
        }
    }
}

impl Drop for Victim {
    fn drop(&mut self) {
        objects::release(&[self.object]);
    }
}

fn map(space: Space, object: ObjectId, permissions: Permissions) {
    map_pages(space, object, (PAGE, permissions));
}

/// Maps the first `length` bytes of `object` at [`FREE`].
fn map_pages(space: Space, object: ObjectId, (length, permissions): (u64, Permissions)) {
    let new = NewMapping {
        target: Target::At(FREE, Placement::InFree),
        length,
        mapping: Mapping {
            object,
            offset: 0,
            permissions,
            maximum: ANY,
        },
    };
    with_objects(|arena, _| address_space::begin_map(arena, space.id, new))
        .ok()
        .expect("free pages")
        .complete(|| ())
        .expect("map");
}

fn protect(space: Space, permissions: Permissions) {
    space
        .begin_protect((FREE, PAGE), permissions)
        .complete(|| ())
        .expect("protect");
}

/// Runs the program of `victim`. Does `change` between its first fault and the first
/// hold of the handler. Returns whether the access worked in the end, how many faults
/// there were, and how many translations the handler dropped.
fn change_in_fault(
    victim: &Victim,
    change: impl FnOnce() + Send + 'static,
) -> (bool, usize, usize) {
    // The heap comes before a test lock in the lock order (A6).
    let change: Box<dyn FnOnce() + Send> = Box::new(change);
    let old = BEFORE_HOLD.lock().replace(change);
    assert!(old.is_none(), "a hook that never ran");
    let counts = || [&FAULTS, &DROPS].map(|counter| counter.load(Ordering::Relaxed));

    let before = counts();
    let works = victim.works();
    let [faults, drops] = counts();
    let [faults_before, drops_before] = before;
    (works, faults - faults_before, drops - drops_before)
}

/// The change is over before the handler looks, so nothing shows that there was one.
fn old_translations(c: &mut Checks) {
    use Program::{Jump, Load, Store};

    /// One fault, one drop, and the access works.
    const GOES_ON: (bool, usize, usize) = (true, 1, 1);
    /// One fault that is real.
    const IS_REAL: (bool, usize, usize) = (false, 1, 0);

    let victim = Victim::with_page(Store, R);
    let space = victim.space;
    c.check("a store goes on if the page became writable meanwhile, with one drop")
        .equals(
            change_in_fault(&victim, move || protect(space, RW)),
            GOES_ON,
        );

    let victim = Victim::with_page(Jump, RW);
    let space = victim.space;
    c.check("a jump goes on if the page became executable meanwhile, with one drop")
        .equals(
            change_in_fault(&victim, move || protect(space, RX)),
            GOES_ON,
        );

    let victim = Victim::new(Load);
    let (space, object) = (victim.space, victim.object);
    c.check("a load goes on if the page was mapped meanwhile")
        .equals(
            change_in_fault(&victim, move || map(space, object, R)),
            GOES_ON,
        );

    let victim = Victim::with_page(Load, R);
    let space = victim.space;
    space.change(FREE, PageChange::Leave);
    c.check("a load goes on if the page got its memory meanwhile")
        .equals(
            change_in_fault(&victim, move || space.change(FREE, PageChange::Arrive)),
            GOES_ON,
        );

    let victim = Victim::with_page(Store, R);
    let space = victim.space;
    c.check("a store is a fault if two changes left the page as it was")
        .equals(
            change_in_fault(&victim, move || {
                protect(space, RW);
                protect(space, R);
            }),
            IS_REAL,
        );

    let victim = Victim::with_page(Store, R);
    let space = victim.space;
    c.check("so it is if the page was unmapped meanwhile")
        .equals(change_in_fault(&victim, move || space.unmap(FREE)), IS_REAL);
}

/// The page tables allow less than the record. No change is under way.
fn entries_differ(c: &mut Checks) {
    use Program::{Load, Store};

    let ends = |victim: &Victim| {
        let drops = DROPS.load(Ordering::Relaxed);
        let works = victim.works();
        (works, DROPS.load(Ordering::Relaxed) - drops)
    };

    let victim = Victim::with_page(Load, R);
    victim.space.change(FREE, PageChange::Leave);
    c.check("a page without memory ends the program and not the kernel")
        .equals(ends(&victim), (false, 0));

    let victim = Victim::with_page(Store, RW);
    victim.space.change(FREE, PageChange::Protect);
    c.check("so does an entry with less access than the record")
        .equals(ends(&victim), (false, 0));

    let victim = Victim::with_page(Load, Permissions::NONE);
    c.check("and a mapping without permissions, which has no entry")
        .equals(ends(&victim), (false, 0));

    let victim = Victim::with_page(Load, RW);
    let space = victim.space;
    space.change(FREE, PageChange::Clean);
    WALKER_COMES.store(true, Ordering::Relaxed);
    protect(space, R);
    let writable = memory::user_access(space.root, FREE).map(|access| access.writable);
    c.check("a bit that a page walker sets during a change stays")
        .equals(
            (
                WALKER_COMES.load(Ordering::Relaxed),
                writable,
                memory::user_page_modified(space.address(FREE)),
            ),
            (false, Some(false), Some(true)),
        );
}

/// Entries with bits that the kernel never writes.
fn foreign_entries(c: &mut Checks) {
    let victim = Victim::with_page(Program::Load, R);
    let address = victim.space.address(FREE);
    let entry = memory::with_page_tables(|tables, _| tables.reserve_bit(address))
        .flatten()
        .expect("a mapped page");
    // The page tables go back only through entries that the kernel knows.
    let restore = move || {
        memory::with_page_tables(|tables, _| tables.restore_level_2(address, entry))
            .flatten()
            .expect("the same entry");
    };
    c.check("a reserved bit ends the program, and nobody compares the fault")
        .equals(change_in_fault(&victim, restore), (false, 0, 0));

    /// Present, by a write, by the program, and by a fetch.
    const KNOWN: [u64; 4] = [1 << 0, 1 << 1, 1 << 2, 1 << 4];
    let [present, write, user, fetch] = KNOWN;
    let wanted = [
        (user, Some(R)),
        (user | write, Some(Permissions::WRITE)),
        (user | fetch, Some(Permissions::EXECUTE)),
        (0, None),
        (write, None),
        (fetch, None),
    ];
    let known = wanted
        .into_iter()
        .flat_map(|(error, access)| [(error, access), (error | present, access)]);
    let others = (0..u64::BITS)
        .map(|bit| 1 << bit)
        .filter(|bit| !KNOWN.contains(bit))
        .flat_map(|bit| [(user | bit, None), (user | present | bit, None)]);
    let wrong: Vec<u64> = known
        .chain(others)
        .filter(|&(error, access)| needed_access(error) != access)
        .map(|(error, _)| error)
        .collect();
    c.check("only the known bits of an error say what an access needed")
        .equals(wrong, Vec::new());

    let table = Pages::new(1).expect("a page");
    let table = table.frames(0, PAGE).expect("its frame");
    let phys = table.first().expect("one frame").start_address();
    let map_below = |kind: UpperEntry| {
        let page = memory::allocate_frame().expect("a frame");
        memory::with_page_tables(|tables, frames| tables.map_below((page, kind.at(phys)), frames))
            .expect("memory")
    };
    c.check("the kernel maps nothing below an entry that it does not know, and keeps the entry")
        .equals(
            [
                UpperEntry::ReadOnlyTable,
                UpperEntry::AbsentTable,
                UpperEntry::LargerPage,
            ]
            .map(map_below),
            [
                (Err(MapError::UnusableTable), true),
                (Err(MapError::UnusableTable), true),
                (Err(MapError::LargerMapping), true),
            ],
        );
    c.check("no huge page is found at the top level").equals(
        memory::with_page_tables(|tables, _| {
            tables.translate_below(UpperEntry::LargerPage.at(phys))
        }),
        Some(None),
    );
}

/// The bytes of `words`.
fn bytes_of(words: &[u64]) -> Vec<u8> {
    words.iter().flat_map(|word| word.to_ne_bytes()).collect()
}

/// Lets the program write to the fourth and the fifth word at `virt` directly after the
/// kernel has copied the fourth one.
fn write_after_fourth_word(space: Space, virt: u64) {
    memory::peek_user(space.address(virt), &mut [0; 8]).expect("the first word");
    let first = LAST_SOURCE.load(Ordering::Relaxed);
    WRITE_AFTER.store(first + 3 * size_of::<u64>(), Ordering::Relaxed);
}

/// Bytes around the copies of [`is_exact`].
const WINDOW: usize = 64;

/// Whether a copy to the bytes of `range` in the window at `window`, and one from them,
/// have all bytes of the range and leave the others as they are.
fn is_exact(space: Space, window: u64, (start, length): (usize, usize)) -> bool {
    let wanted: Vec<u8> = (1u8..).take(length).collect();
    let around = |fill: u8| {
        let mut bytes = [fill; WINDOW];
        let at = space.address(window);
        memory::write_user(at, &bytes).expect("write");
        let from = space.address(window + start as u64);
        memory::write_user(from, &wanted).expect("write");
        memory::read_user(at, &mut bytes).expect("read");
        let mut back = alloc::vec![0; length];
        memory::read_user(from, &mut back).expect("read");

        let mut expected = [fill; WINDOW];
        expected
            .get_mut(start..start + length)
            .expect("a range in the window")
            .copy_from_slice(&wanted);
        back == wanted && bytes == expected
    };
    around(0) && around(0xff)
}

fn changing_memory(c: &mut Checks) {
    /// The fifth word changes before the kernel gets there, and the fourth one after it.
    const COPY: [u64; 8] = [OLD, OLD, OLD, OLD, NEW, OLD, OLD, OLD];

    let victim = Victim::with_page(Program::Load, RW);
    let space = victim.space;
    let at = space.address(FREE);
    memory::write_user(at, &bytes_of(&[OLD; 8])).expect("write");
    write_after_fourth_word(space, FREE);
    let mut copy = [0; 64];
    memory::read_user(at, &mut copy).expect("read");
    c.check("a copy from a program has each word as it was when the kernel read it")
        .equals(copy.to_vec(), bytes_of(&COPY));

    write_after_fourth_word(space, FREE);
    memory::write_user(at, &bytes_of(&[OLD; 8])).expect("write");
    memory::read_user(at, &mut copy).expect("read");
    c.check("a copy to a program does not come back to a word")
        .equals(
            copy.to_vec(),
            bytes_of(&[OLD, OLD, OLD, NEW, OLD, OLD, OLD, OLD]),
        );

    let ranges = (0..8).flat_map(|start| (0..=24).map(move |length| (start, length)));
    c.check("a copy has the bytes at each alignment and length, and no others")
        .equals(
            ranges
                .filter(|&range| !is_exact(space, FREE, range))
                .count(),
            0,
        );

    let victim = Victim::new(Program::Load);
    let pages = Pages::new(2).expect("pages");
    let mut pages = Some(pages);
    let object = with_objects(|arena, _| objects::insert_memory(arena, &mut pages))
        .expect("a memory object");
    map_pages(victim.space, object, (2 * PAGE, RW));
    let end = WINDOW / 2;
    let ranges = (0..=24).flat_map(|length| (end - length..=end).map(move |start| (start, length)));
    let window = FREE + PAGE - end as u64;
    c.check("so has a copy that ends with its page, and one that goes on in the next one")
        .equals(
            ranges
                .filter(|&range| !is_exact(victim.space, window, range))
                .count(),
            0,
        );
    drop(victim);
    objects::release(&[object]);

    let (mut p, _) = Proxy::new(&[]);
    let (first, second) = p.channel().expect("a channel");
    p.write(DATA, &bytes_of(&[OLD; 8]));
    write_after_fourth_word(p.space(), DATA);
    let sent = p.call(syscall::SEND, [raw(first), DATA, 64, DATA, 0]);
    let received = p.receive(second, 64, 0).map(|(bytes, _)| bytes);
    c.check("a message that changes during the send arrives with what was read once")
        .equals((sent, received), (Ok(0), Ok(bytes_of(&COPY))));
}

fn loads_of_roots(c: &mut Checks) {
    let loads = ROOT_LOADS.load(Ordering::Relaxed);
    let (mut p, _) = Proxy::new(&[]);
    let root = p.space().root;
    for _ in 0..8 {
        p.call(syscall::TICKS, [0; 5]).expect("ticks");
    }
    let kernel = memory::kernel_root().expect("kernel root");
    c.check("the old and the new root count as used until the load of a root is over")
        .equals(
            (
                ROOT_LOADS.load(Ordering::Relaxed) - loads >= 16,
                WRONG_STEPS.load(Ordering::Relaxed),
            ),
            (true, 0),
        );
    c.check("a CPU that has left an address space does not count for it")
        .equals(
            (paging::is_published(root), paging::is_published(kernel)),
            (false, true),
        );
}

/// Page tables and frames that go back in several holds of the memory lock.
fn large_releases(c: &mut Checks) {
    /// Every table that an address space can have.
    const TABLES: u64 = 515;
    /// Level-1 tables, and what each one covers.
    const LAST_TABLES: u64 = 512;
    const COVERS: u64 = 512 * PAGE;

    let whole_window = |root| UserRange {
        root,
        span: Span::new(user::WINDOW_START, user::WINDOW_END - user::WINDOW_START)
            .expect("the user window"),
    };
    let root = memory::create_address_space(address_space::NATIVE_LIMITS).expect("address space");
    memory::prepare_user_range(whole_window(root), |_, _| Ok::<_, memory::MemoryError>(()))
        .expect("page tables");
    c.check("every page table of an address space goes back")
        .equals(
            memory::destroy_address_space(root),
            Ok(Reclaimed {
                pages: 0,
                tables: TABLES,
                refused: 0,
            }),
        );

    let pages = Pages::new(LAST_TABLES).expect("pages");
    let root = memory::create_address_space(address_space::NATIVE_LIMITS).expect("address space");
    memory::prepare_user_range(whole_window(root), |_, _| Ok::<_, memory::MemoryError>(()))
        .expect("page tables");
    let place = |table: u64| user::WINDOW_START + table * COVERS;
    for table in 0..LAST_TABLES {
        memory::map_user_range(UserMapping {
            range: UserRange {
                root,
                span: Span::new(place(table), PAGE).expect("one page"),
            },
            source: UserSource::Frames(pages.frames(table * PAGE, PAGE).expect("its frame")),
            kind: UserPage::Data,
        })
        .expect("a page");
    }
    let last_page = UserAddress {
        root,
        virt: place(LAST_TABLES - 1),
    };
    assert!(
        memory::user_leaf(last_page).is_some(),
        "no page to look for"
    );
    let before = memory::stats().expect("memory").frames_in_use;
    let (reclaimed, holds) = watch_holds(last_page, || memory::destroy_address_space(root));
    c.check("so do those with a page below each of them, and the pages are counted")
        .equals(
            reclaimed,
            Ok(Reclaimed {
                pages: LAST_TABLES,
                tables: TABLES,
                refused: 0,
            }),
        );
    c.check("no page is found through the root before the first table goes, and not later")
        .equals(
            (
                holds.first().map(|hold| hold.frames_in_use),
                holds.iter().filter(|hold| hold.is_mapped).count(),
            ),
            (Some(before), 0),
        );
    // The first hold frees none, and the last one is not in the list.
    let left: Vec<u64> = holds
        .iter()
        .map(|hold| before - hold.frames_in_use)
        .collect();
    c.check("one hold frees 32 page tables, and 17 of them free them all")
        .equals(left, (0..17).map(|hold| hold * 32).collect::<Vec<u64>>());
    drop(pages);

    sparse_release(c);

    const FRAMES: u64 = 9000;
    let stats = || memory::stats().expect("memory");
    let before = stats();
    let pages = Pages::new(FRAMES).expect("frames");
    let full = stats();
    let ((), holds) = watch_holds(last_page, || drop(pages));
    c.check("so does every frame of a large object").equals(
        (
            full.frames_in_use - before.frames_in_use,
            stats().frames_in_use,
        ),
        (FRAMES, before.frames_in_use),
    );
    let seen: Vec<(u64, u64)> = holds
        .iter()
        .map(|hold| (full.frames_in_use - hold.frames_in_use, hold.object_frames))
        .collect();
    c.check("in three holds, and the promise stays until the last one")
        .equals(
            seen,
            alloc::vec![(4096, full.object_frames), (8192, full.object_frames)],
        );
}

fn sparse_release(c: &mut Checks) {
    const TOP_COVERAGE: u64 = 1 << 39;
    let root = memory::create_address_space(paging::USER_LIMITS).expect("wide address space");
    for index in 1..=8 {
        let span = Span::new(index * TOP_COVERAGE, PAGE).expect("one page");
        memory::prepare_user_range(UserRange { root, span }, |_, _| {
            Ok::<_, memory::MemoryError>(())
        })
        .expect("sparse page tables");
    }

    let virt = 8 * TOP_COVERAGE;
    let page = UserAddress { root, virt };
    let pages = Pages::new(1).expect("one data page");
    memory::map_user_range(UserMapping {
        range: UserRange {
            root,
            span: Span::new(virt, PAGE).expect("one page"),
        },
        source: UserSource::Frames(pages.frames(0, PAGE).expect("frame")),
        kind: UserPage::Data,
    })
    .expect("map the page before teardown");

    let before = memory::stats().expect("memory").frames_in_use;
    MAX_PARENT_SLOTS.store(0, Ordering::Relaxed);
    let (reclaimed, holds) = watch_holds(page, || memory::destroy_address_space(root));
    let max = MAX_PARENT_SLOTS.load(Ordering::Relaxed);
    c.check("sparse teardown limits both parent slots and freed tables in every hold")
        .equals(
            (
                reclaimed,
                (2000..=2048).contains(&max),
                holds.len() > 1 && holds.iter().all(|hold| !hold.is_mapped),
                holds
                    .iter()
                    .map(|hold| hold.frames_in_use)
                    .chain(core::iter::once(
                        memory::stats().expect("memory").frames_in_use,
                    ))
                    .try_fold(before, |previous, current| {
                        (current <= previous && previous - current <= 32).then_some(current)
                    }),
            ),
            (
                Ok(Reclaimed {
                    pages: 1,
                    tables: 25,
                    refused: 0,
                }),
                true,
                true,
                Some(before - 25),
            ),
        );
}

/// Does `release` and returns what the kernel looked like after each hold but the last.
fn watch_holds<R>(page: UserAddress, release: impl FnOnce() -> R) -> (R, Vec<AfterHold>) {
    {
        let mut holds = HOLDS.lock();
        holds.page = Some(page);
        holds.count = 0;
    }
    let result = release();

    let (seen, count) = {
        let mut holds = HOLDS.lock();
        holds.page = None;
        (holds.seen, holds.count)
    };
    assert!(count <= seen.len(), "more holds than there is room for");
    (result, seen.into_iter().take(count).flatten().collect())
}

/// The entry of a read-only page allows a store. A fault for something else finds it.
fn entry_with_more_access() {
    let victim = Victim::with_page(Program::Jump, R);
    victim.space.change(FREE, PageChange::Widen);
    victim.works();
}

/// The entry of a read-only page allows a jump. A store that is a fault finds it.
fn entry_that_is_executable() {
    let victim = Victim::with_page(Program::Store, R);
    victim.space.change(FREE, PageChange::Execute);
    victim.works();
}

/// A page is mapped at an address that is free.
fn page_without_record() {
    let victim = Victim::new(Program::Jump);
    let range = UserRange {
        root: victim.space.root,
        span: Span::new(FREE, PAGE).expect("one page"),
    };
    let pages = Pages::new(1).expect("a page");
    memory::prepare_user_range(range, |_, _| Ok::<_, memory::MemoryError>(()))
        .expect("page tables");
    memory::map_user_range(UserMapping {
        range,
        source: UserSource::Frames(pages.frames(0, PAGE).expect("its frame")),
        kind: UserPage::Data,
    })
    .expect("a page");
    victim.works();
}

/// The entry of a mapped page is gone.
fn record_without_page() {
    let victim = Victim::with_page(Program::Load, R);
    memory::unmap_user_range(UserRange {
        root: victim.space.root,
        span: Span::new(FREE, PAGE).expect("one page"),
    })
    .expect("a mapped page");
    victim.works();
}

/// The CPU uses the page tables that go.
fn destroy_active_space() {
    let root = memory::create_address_space(address_space::NATIVE_LIMITS).expect("address space");
    // SAFETY: the address space is new and live, and has the kernel half. Kernel code
    // keeps its CPU, and no handler loads a root (S1).
    unsafe { arch::switch_address_space(arch::cpu_index(), root) };
    memory::destroy_address_space(root).expect("a panic");
}

/// The page tables go when a CPU has published that it loads them, and before it does.
fn destroy_space_that_is_loaded() {
    let root = memory::create_address_space(address_space::NATIVE_LIMITS).expect("address space");
    DESTROYED.store(root, Ordering::Relaxed);
    // SAFETY: as in `destroy_active_space`. The hook in the load is a panic.
    unsafe { arch::switch_address_space(arch::cpu_index(), root) };
}
