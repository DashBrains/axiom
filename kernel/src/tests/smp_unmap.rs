//! `test-smp-unmap` (interactive): what another CPU could meet while page tables and
//! user memory change (ADR 0062). One CPU runs, and a hook does at a chosen point what
//! another one would do.
//!
//! The harness boots the image once for each step and sends its number. The first step
//! has all checks that end well:
//!
//! - **Faults:** a change comes between a fault and the first hold of its handler. The
//!   handler drops the old translation once and the program goes on, or the fault is
//!   real and ends the program alone.
//! - **Entries:** a bit that the page walker sets during a change stays.
//! - **Copies:** a program writes to the memory that the kernel copies. The copy has
//!   each word as it was at one moment and never looks at it again.
//! - **Roots:** between each two steps of a load of a root, both roots count as used.
//!
//! Each later step does something that cannot happen and has to be a panic that says so.

#![expect(clippy::expect_used, reason = "a QEMU test case fails by panicking")]

use core::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

use abi::memory::Permissions;
use abi::{AxiomError, syscall, user};
use alloc::boxed::Box;
use alloc::vec::Vec;
use mapping_table::{Mapping, Placement, Span};
use object_arena::ObjectId;

use crate::arch;
use crate::arch::paging::{
    self, PageChange, Reclaimed, UserMapping, UserPage, UserRange, UserSource,
};
use crate::arch::testing::programs::{self, Program};
use crate::memory::{self, Pages};
use crate::objects::address_space::{self, NewMapping, Target};
use crate::objects::{self, with_objects};
use crate::process::usermode::{CODE_BASE, UserContext};
use crate::process::{self, UserReturn};
use crate::synchronization::{Lock, LockName};
use crate::tests::checks::Checks;
use crate::tests::hooks::{Space, registrations, resources, warm_up};
use crate::tests::mem_client::{ANY, FREE, PAGE};
use crate::tests::proxy::{DATA, Proxy, raw};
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

/// The word that was copied last, and the one after whose copy the program writes, as
/// addresses in the physical alias.
static LAST_WORD: AtomicUsize = AtomicUsize::new(0);
static WRITE_AFTER: AtomicUsize = AtomicUsize::new(0);
/// What the kernel copies, and what the program writes meanwhile.
const OLD: u64 = 0x1111_2222_3333_4444;
const NEW: u64 = 0xaaaa_bbbb_cccc_dddd;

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

/// Called between the steps of a load of the root `to`, with interrupts off.
pub(crate) fn at_root(step: RootStep, from: u64, to: u64) {
    let (uses, old_counts) = match step {
        RootStep::Loading => (from, true),
        RootStep::Loaded => (to, true),
        RootStep::Published => (to, false),
    };
    let is_right = paging::active_root() == uses
        && paging::is_published(to)
        && paging::is_published(from) == old_counts;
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

/// Called after each copy of a whole word of user memory.
pub(crate) fn after_word(word: &AtomicU64) {
    let word = word.as_ptr();
    LAST_WORD.store(word.addr(), Ordering::Relaxed);
    if WRITE_AFTER.load(Ordering::Relaxed) != word.addr() {
        return;
    }

    WRITE_AFTER.store(0, Ordering::Relaxed);
    for word in [word, word.wrapping_add(1)] {
        // SAFETY: the check that chose the word copies the next one too, so both are in
        // the same page of a program, and every access to them is atomic.
        unsafe { AtomicU64::from_ptr(word) }.store(NEW, Ordering::Relaxed);
    }
}

/// Called by the handler of a page fault, with no lock held.
pub(crate) fn before_first_hold(_address: u64) {
    FAULTS.fetch_add(1, Ordering::Relaxed);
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
        ("nor do copies of memory that changes", changing_memory),
        ("nor do loads of roots", loads_of_roots),
        ("nor do large releases", full_space),
    ] {
        group(&mut c);
        c.check(name)
            .equals((resources(), registrations()), (baseline.clone(), 0));
    }
    c.finish();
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
        let object = with_objects(|arena, _| objects::insert_memory(arena, &mut Some(pages)))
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
            UserReturn::Exited(_) => {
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
    let new = NewMapping {
        target: Target::At(FREE, Placement::InFree),
        length: PAGE,
        mapping: Mapping {
            object,
            offset: 0,
            permissions,
            maximum: ANY,
        },
    };
    with_objects(|arena, _| address_space::begin_map(arena, space.id, new))
        .ok()
        .expect("a free page")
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

/// The bytes of `words`.
fn bytes_of(words: &[u64]) -> Vec<u8> {
    words.iter().flat_map(|word| word.to_ne_bytes()).collect()
}

/// Lets the program write to the fourth and the fifth word at `virt` directly after the
/// kernel has copied the fourth one.
fn write_after_fourth_word(space: Space, virt: u64) {
    memory::peek_user(space.address(virt), &mut [0; 8]).expect("the first word");
    let first = LAST_WORD.load(Ordering::Relaxed);
    WRITE_AFTER.store(first + 3 * size_of::<u64>(), Ordering::Relaxed);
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

    let is_exact = |(start, length): (usize, usize)| {
        let wanted: Vec<u8> = (1u8..).take(length).collect();
        let around = |fill: u8| {
            let mut page = [fill; 48];
            memory::write_user(at, &page).expect("write");
            let from = space.address(FREE + start as u64);
            memory::write_user(from, &wanted).expect("write");
            memory::read_user(at, &mut page).expect("read");
            let mut back = alloc::vec![0; length];
            memory::read_user(from, &mut back).expect("read");

            let outside = page
                .iter()
                .enumerate()
                .filter(|&(index, &byte)| (start..start + length).contains(&index) || byte == fill)
                .count();
            back == wanted && page.get(start..start + length) == Some(&wanted) && outside == 48
        };
        around(0) && around(0xff)
    };
    let ranges = (0..8).flat_map(|start| (0..=24).map(move |length| (start, length)));
    c.check("a copy has the bytes at each alignment and length, and no others")
        .equals(ranges.filter(|&range| !is_exact(range)).count(), 0);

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

/// An address space with every page table that it can have, and a large object. Both go
/// back in several holds of the memory lock.
fn full_space(c: &mut Checks) {
    let root = memory::create_address_space().expect("address space");
    let span = Span::new(user::WINDOW_START, user::WINDOW_END - user::WINDOW_START)
        .expect("the user window");
    memory::prepare_user_range(UserRange { root, span }).expect("page tables");
    c.check("every page table of an address space goes back")
        .equals(
            memory::destroy_address_space(root),
            Ok(Reclaimed {
                pages: 0,
                tables: 515,
                refused: 0,
            }),
        );

    // More than two holds give back.
    const FRAMES: u64 = 9000;
    let in_use = || memory::stats().expect("memory").frames_in_use;
    let before = in_use();
    let pages = Pages::new(FRAMES).expect("frames");
    let taken = in_use() - before;
    drop(pages);
    c.check("and so does every frame of a large object")
        .equals((taken, in_use()), (FRAMES, before));
}

/// The entry of a read-only page allows a store. A fault for something else finds it.
fn entry_with_more_access() {
    let victim = Victim::with_page(Program::Jump, R);
    victim.space.change(FREE, PageChange::Widen);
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
    memory::prepare_user_range(range).expect("page tables");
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
    let root = memory::create_address_space().expect("address space");
    // SAFETY: the address space is new and live, and has the kernel half. Kernel code
    // keeps its CPU, and no handler loads a root (S1).
    unsafe { arch::switch_address_space(arch::cpu_index(), root) };
    memory::destroy_address_space(root).expect("a panic");
}

/// The page tables go when a CPU has published that it loads them, and before it does.
fn destroy_space_that_is_loaded() {
    let root = memory::create_address_space().expect("address space");
    DESTROYED.store(root, Ordering::Relaxed);
    // SAFETY: as in `destroy_active_space`. The hook in the load is a panic.
    unsafe { arch::switch_address_space(arch::cpu_index(), root) };
}
