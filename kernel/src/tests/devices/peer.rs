//! Port and register withdrawal tests on a real secondary idle stack.

use core::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, AtomicUsize, Ordering};

use cpu_state::CpuIndex;
use mapping_table::Span;
use object_arena::ObjectId;

use crate::arch;
use crate::devices::reset::hooks::{left_at_start, watched_entries};
use crate::objects::{Object, with_objects};
use crate::scheduler;
use crate::tests::hooks::Space;

const LOAD: u8 = 1;
const PORTS: u8 = 2;
const RETURN: u8 = 3;

static COMMAND: AtomicU8 = AtomicU8::new(0);
static DONE: AtomicBool = AtomicBool::new(true);
static ROOT: AtomicU64 = AtomicU64::new(0);
static DRIVER: AtomicU32 = AtomicU32::new(0);
static SLOT: AtomicUsize = AtomicUsize::new(0);
static FORCE_RENEW: AtomicBool = AtomicBool::new(false);
static HINT: AtomicBool = AtomicBool::new(false);
static QUERIED_PORTS: AtomicU32 = AtomicU32::new(0);
static OPEN_PORTS: AtomicU8 = AtomicU8::new(0);
static BEFORE_RETURN: AtomicU8 = AtomicU8::new(0);

static PAUSE: AtomicBool = AtomicBool::new(false);
static LOADING: AtomicBool = AtomicBool::new(false);
static SCHEDULED: AtomicU8 = AtomicU8::new(0);
static TARGET: AtomicU64 = AtomicU64::new(0);
static REPLIES: AtomicU8 = AtomicU8::new(0);

static HOLD_SPACE: AtomicU32 = AtomicU32::new(0);
static HOLD_RANGE: AtomicU64 = AtomicU64::new(0);
static HOLD_LENGTH: AtomicU64 = AtomicU64::new(0);
static REMAINING: AtomicU64 = AtomicU64::new(0);
static ANSWER_HELD: AtomicBool = AtomicBool::new(false);
static PEER_WAITING: AtomicBool = AtomicBool::new(false);

fn peer() -> CpuIndex {
    CpuIndex::new(1).expect("one secondary CPU")
}

/// A test holds the address-space object until the secondary leaves its root.
pub(super) struct Peer {
    kernel: u64,
}

impl Peer {
    pub(super) fn new() -> Self {
        Self {
            kernel: crate::memory::kernel_root().expect("the kernel root"),
        }
    }

    pub(super) fn load(&self, space: Space) {
        load(space.root);
    }

    pub(super) fn load_paused(&self, space: Space) {
        load(self.kernel);
        ROOT.store(space.root, Ordering::Relaxed);
        LOADING.store(false, Ordering::Relaxed);
        PAUSE.store(true, Ordering::Relaxed);
        send(LOAD);
        wait_until(|| LOADING.load(Ordering::Acquire));
    }

    pub(super) fn finish_load(&self) -> u8 {
        PAUSE.store(false, Ordering::Release);
        arch::nudge(peer());
        join();
        BEFORE_RETURN.load(Ordering::Relaxed)
    }

    pub(super) fn watch(&self, space: Space) {
        REPLIES.store(0, Ordering::Relaxed);
        TARGET.store(space.root, Ordering::Release);
    }

    pub(super) fn expect_reply(&self) {
        assert_eq!(REPLIES.load(Ordering::Relaxed), 1, "the peer must confirm");
        TARGET.store(0, Ordering::Release);
    }

    pub(super) fn hold(&self, space: Space, (span, remaining): (Span, u64)) {
        self.watch(space);
        HOLD_RANGE.store(span.start(), Ordering::Relaxed);
        HOLD_LENGTH.store(span.length(), Ordering::Relaxed);
        REMAINING.store(remaining, Ordering::Relaxed);
        PEER_WAITING.store(false, Ordering::Relaxed);
        HOLD_SPACE.store(space.id.to_raw(), Ordering::Release);
        ANSWER_HELD.store(true, Ordering::Release);
    }

    pub(super) fn release_reply(&self) {
        assert_eq!(REPLIES.load(Ordering::Relaxed), 0);
        ANSWER_HELD.store(false, Ordering::Release);
        arch::nudge(peer());
        wait_until(|| REPLIES.load(Ordering::Acquire) != 0);
        self.expect_reply();
    }

    pub(super) fn query(&self, ports: [u16; 2], driver: Option<(usize, ObjectId)>) -> u8 {
        let [a, b] = ports;
        QUERIED_PORTS.store(u32::from(a) | (u32::from(b) << 16), Ordering::Relaxed);
        if let Some((slot, driver)) = driver {
            SLOT.store(slot, Ordering::Relaxed);
            DRIVER.store(driver.to_raw(), Ordering::Relaxed);
        }
        send(if driver.is_some() { RETURN } else { PORTS });
        join();
        OPEN_PORTS.load(Ordering::Relaxed)
    }
    pub(super) fn query_with_stale_hint(
        &self,
        ports: [u16; 2],
        (slot, driver, stale): (usize, ObjectId, ObjectId),
    ) -> (bool, u8) {
        let before = scheduler::replace_port_hint_for_test(slot, stale.to_raw());
        assert_eq!(before, 0, "the reused slot must start with a clear hint");
        FORCE_RENEW.store(true, Ordering::Relaxed);
        let open = self.query(ports, Some((slot, driver)));
        scheduler::replace_port_hint_for_test(slot, before);
        (HINT.load(Ordering::Relaxed), open)
    }
}

impl Drop for Peer {
    fn drop(&mut self) {
        load(self.kernel);
    }
}

fn load(root: u64) {
    ROOT.store(root, Ordering::Relaxed);
    send(LOAD);
    join();
}

fn send(command: u8) {
    assert!(DONE.swap(false, Ordering::AcqRel));
    COMMAND.store(command, Ordering::Release);
    arch::nudge(peer());
}

fn join() {
    wait_until(|| DONE.load(Ordering::Acquire));
}

fn wait_until(ready: impl Fn() -> bool) {
    arch::disable_interrupts();
    while !ready() {
        arch::enable_interrupts_and_wait();
        arch::disable_interrupts();
    }
    arch::enable_interrupts();
}

pub(crate) fn has_work(cpu: CpuIndex) -> bool {
    cpu == peer() && COMMAND.load(Ordering::Acquire) != 0
}

pub(crate) fn run_work(cpu: CpuIndex) {
    let command = COMMAND.swap(0, Ordering::AcqRel);
    match command {
        LOAD => {
            if arch::ports_enabled(cpu) {
                arch::without_interrupts(|| arch::invalidate_ports(cpu));
            }
            // SAFETY: the boot CPU keeps the root live until this worker leaves
            // it. Interrupts stay on for the paused load, and no handler switches.
            unsafe { arch::switch_address_space(cpu, ROOT.load(Ordering::Relaxed)) };
            BEFORE_RETURN.store(read_ports(), Ordering::Relaxed);
        }
        PORTS => OPEN_PORTS.store(read_ports(), Ordering::Relaxed),
        RETURN => {
            let driver = ObjectId::from_raw(DRIVER.load(Ordering::Relaxed));
            let slot = SLOT.load(Ordering::Relaxed);
            arch::without_interrupts(|| {
                HINT.store(scheduler::test_port_hint(slot, driver), Ordering::Relaxed);
                if FORCE_RENEW.swap(false, Ordering::Relaxed) {
                    arch::mark_ports_dirty(cpu);
                }
                scheduler::restore_ports(cpu, (slot, driver.to_raw()));
            });
            OPEN_PORTS.store(read_ports(), Ordering::Relaxed);
        }
        _ => panic!("unknown peer command"),
    }
    DONE.store(true, Ordering::Release);
    arch::nudge(CpuIndex::BOOT);
}

fn read_ports() -> u8 {
    let [a, b, c, d] = QUERIED_PORTS.load(Ordering::Relaxed).to_le_bytes();
    let first = arch::testing::test_port_open(u16::from_le_bytes([a, b]));
    let second = arch::testing::test_port_open(u16::from_le_bytes([c, d]));
    u8::from(first) | (u8::from(second) << 1)
}

pub(crate) fn loading(cpu: CpuIndex, root: u64) {
    if !PAUSE.load(Ordering::Acquire) || root != ROOT.load(Ordering::Relaxed) {
        return;
    }

    let scheduled = SCHEDULED.load(Ordering::Relaxed);
    if scheduled != 0 && usize::from(scheduled) == cpu.get() {
        assert!(!arch::interrupts_enabled());
        LOADING.store(true, Ordering::Release);
        while PAUSE.load(Ordering::Acquire) {
            arch::paging::answer_confirmation();
            core::hint::spin_loop();
        }
    } else if scheduled == 0 && cpu == peer() {
        LOADING.store(true, Ordering::Release);
        arch::nudge(CpuIndex::BOOT);
        wait_until(|| !PAUSE.load(Ordering::Acquire));
    }
}

pub(super) fn arm_scheduled_load(cpu: CpuIndex, space: Space) {
    SCHEDULED.store(
        u8::try_from(cpu.get()).expect("secondary CPU index"),
        Ordering::Relaxed,
    );
    ROOT.store(space.root, Ordering::Relaxed);
    TARGET.store(space.root, Ordering::Release);
    REPLIES.store(0, Ordering::Relaxed);
    LOADING.store(false, Ordering::Relaxed);
    PAUSE.store(true, Ordering::Release);
}

pub(super) fn is_loading() -> bool {
    LOADING.load(Ordering::Acquire)
}

pub(super) fn release_scheduled_load() {
    // The device worker can start its own request before the explicit stop
    // consumes the withdrawal. Either request must reach the loading CPU.
    crate::tests::smp_fixture::spin_until(|| REPLIES.load(Ordering::Acquire) != 0);
    TARGET.store(0, Ordering::Release);
    SCHEDULED.store(0, Ordering::Relaxed);
    PAUSE.store(false, Ordering::Release);
}

pub(crate) fn answer_held(cpu: CpuIndex) -> bool {
    let held = cpu == peer() && ANSWER_HELD.load(Ordering::Acquire);
    if held && !PEER_WAITING.swap(true, Ordering::AcqRel) {
        arch::nudge(CpuIndex::BOOT);
    }
    held
}

pub(crate) fn answered(cpu: CpuIndex) {
    if TARGET.load(Ordering::Acquire) != 0 {
        let scheduled = SCHEDULED.load(Ordering::Relaxed);
        if (scheduled == 0 && cpu == peer())
            || usize::from(scheduled) == cpu.get() && scheduled != 0
        {
            REPLIES.fetch_add(1, Ordering::Relaxed);
        }
    }
}

pub(crate) fn asked(root: u64) {
    if root != TARGET.load(Ordering::Acquire) {
        return;
    }
    let id = HOLD_SPACE.swap(0, Ordering::AcqRel);
    if id == 0 {
        return;
    }

    wait_until(|| PEER_WAITING.load(Ordering::Acquire));
    assert_eq!(REPLIES.load(Ordering::Relaxed), 0);
    assert_eq!(left_at_start(), None, "reset began before the peer replied");
    assert_eq!(watched_entries(), REMAINING.load(Ordering::Relaxed));
    let span = Span::new(
        HOLD_RANGE.load(Ordering::Relaxed),
        HOLD_LENGTH.load(Ordering::Relaxed),
    )
    .expect("register range");
    with_objects(|arena, _| {
        let Object::AddressSpace(space) = arena.get(ObjectId::from_raw(id)).expect("the driver")
        else {
            panic!("the driver lost its address space");
        };
        assert!(
            space.lock().mappings().is_changing(span),
            "the withdrawal stays marked"
        );
    });
}
