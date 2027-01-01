//! One GDT for all CPUs, and a TSS for each of them.
//!
//! The TSS gives the handlers of a double fault and of an NMI their own stacks, so a
//! kernel stack overflow reports a double fault instead of triple-faulting, and an
//! NMI during a double fault leaves that report alone. A debug trap and a machine check
//! share a third one. The four can come while the stack pointer is not the kernel's. The
//! TSS also holds `RSP0`, the
//! stack the CPU switches to when ring-3 code enters the kernel. The GDT order is
//! kernel code, kernel data, user data, user code, then the TSS of each CPU, so the
//! task register also says which CPU runs ([`cpu_index`]).

use core::arch::asm;
use core::cell::UnsafeCell;
use core::mem::offset_of;
use core::ops::Range;
use core::sync::atomic::{AtomicBool, AtomicU8, Ordering};

use cpu_state::{CpuIndex, MAX_CPUS, PerCpu};
use spin::Once;
use x86_64::VirtAddr;
use x86_64::instructions::segmentation::{CS, DS, ES, SS, Segment};
use x86_64::instructions::tables::load_tss;
#[cfg(feature = "test-user-negative")]
use x86_64::structures::gdt::DescriptorFlags;
use x86_64::structures::gdt::{Descriptor, GlobalDescriptorTable, SegmentSelector};
use x86_64::structures::tss::TaskStateSegment;

use crate::memory::frame::FRAME_BYTES;
use crate::objects::ports;

/// IST slots of the handlers with stacks of their own. A debug trap from ring 3 leaves its
/// stack before its handler starts, and one from ring 0 and a machine check never return.
/// So these two need only one stack.
pub(super) const DOUBLE_FAULT_IST_INDEX: u16 = 0;
pub(super) const NMI_IST_INDEX: u16 = 1;
pub(super) const DEBUG_IST_INDEX: u16 = 2;
const _: () = assert!(
    DOUBLE_FAULT_IST_INDEX == 0 && NMI_IST_INDEX == 1 && DEBUG_IST_INDEX == 2,
    "`set_emergency_stacks` fills these slots"
);

const EMERGENCY_STACK_SIZE: usize = 5 * FRAME_BYTES;

/// Fixed segment selectors in the shared GDT. `syscall` relies on `KERNEL_DATA`
/// directly following `KERNEL_CODE` (E3), and the per-CPU stubs push the user
/// selectors as immediates.
pub(super) const KERNEL_CODE_SELECTOR: u16 = 0x08;
pub(super) const KERNEL_DATA_SELECTOR: u16 = 0x10;
pub(super) const USER_DATA_SELECTOR: u16 = 0x1b;
pub(super) const USER_CODE_SELECTOR: u16 = 0x23;

/// The null descriptor, four segments, two places for each TSS, and one more segment
/// in a test image.
const GDT_PLACES: usize = 5 + 2 * MAX_CPUS + 1;
/// The selector of the TSS of CPU 0. That of the next CPU is behind it.
const FIRST_TSS: usize = 5 * 8;
const TSS_DESCRIPTOR_BYTES: usize = 16;

type Gdt = GlobalDescriptorTable<GDT_PLACES>;

#[repr(align(16))]
#[expect(dead_code, reason = "only the CPU uses this memory, as a stack")]
struct Stack([u8; EMERGENCY_STACK_SIZE]);

/// Memory a CPU reads or writes on its own (privilege transitions and the delivery of an
/// exception with a stack of its own), which Rust code touches only where noted.
struct CpuOwned<T>(UnsafeCell<T>);

// SAFETY: each value belongs to one CPU. Rust code writes a TSS only in `init` (before
// it is loaded), and on the running CPU with interrupts masked, before any user
// entry that uses it. Rust code never creates a reference to a TSS or a stack.
unsafe impl<T> Sync for CpuOwned<T> {}

/// The emergency stacks. Only the CPU that has one writes to it.
static DOUBLE_FAULT_STACKS: PerCpu<CpuOwned<Stack>> =
    PerCpu::new([const { CpuOwned(UnsafeCell::new(Stack([0; EMERGENCY_STACK_SIZE]))) }; MAX_CPUS]);
static NMI_STACKS: PerCpu<CpuOwned<Stack>> =
    PerCpu::new([const { CpuOwned(UnsafeCell::new(Stack([0; EMERGENCY_STACK_SIZE]))) }; MAX_CPUS]);
/// For a debug trap and a machine check.
static DEBUG_STACKS: PerCpu<CpuOwned<Stack>> =
    PerCpu::new([const { CpuOwned(UnsafeCell::new(Stack([0; EMERGENCY_STACK_SIZE]))) }; MAX_CPUS]);

const BITMAP_BYTES: u16 = 8192;

#[repr(C)]
struct Tss {
    state: TaskStateSegment,
    bitmap: [u8; BITMAP_BYTES as usize],
    end: u8,
}

const _: () = assert!(
    offset_of!(Tss, bitmap) == Tss::BASE as usize && offset_of!(Tss, end) == Tss::LIMIT as usize
);

impl Tss {
    const BASE: u16 = 104;
    const LIMIT: u16 = Self::BASE + BITMAP_BYTES;
    const CLOSED: u16 = Self::LIMIT + 1;

    const fn new() -> Self {
        let mut state = TaskStateSegment::new();
        state.iomap_base = Self::CLOSED;
        Self {
            state,
            bitmap: [u8::MAX; BITMAP_BYTES as usize],
            end: u8::MAX,
        }
    }
}

/// Each CPU has its own TSS, initially denying all ring-3 port access.
static TSS: PerCpu<CpuOwned<Tss>> =
    PerCpu::new([const { CpuOwned(UnsafeCell::new(Tss::new())) }; MAX_CPUS]);

/// One checked range of I/O ports. The last port is in the range.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct PortRange {
    first: u16,
    last: u16,
}

impl PortRange {
    pub(crate) fn new(ports: Range<u32>) -> Option<Self> {
        let length = ports.end.checked_sub(ports.start)?;
        if ports.start < 0x1000 || !(1..=256).contains(&length) {
            return None;
        }

        Some(Self {
            first: u16::try_from(ports.start).ok()?,
            last: u16::try_from(ports.end - 1).ok()?,
        })
    }

    pub(crate) const fn first(self) -> u16 {
        self.first
    }
}

pub(crate) type PortRanges = [Option<PortRange>; 8];

static PORT_ENABLED: PerCpu<AtomicBool> = PerCpu::new([const { AtomicBool::new(false) }; MAX_CPUS]);
static PORT_RENEW: AtomicU8 = AtomicU8::new(0);
const _: () = assert!(MAX_CPUS <= u8::BITS as usize);
static PORT_BITMAPS: PerCpu<CpuOwned<PortRanges>> =
    PerCpu::new([const { CpuOwned(UnsafeCell::new([None; 8])) }; MAX_CPUS]);

/// Whether the running CPU has its bitmap enabled.
#[inline]
pub(crate) fn ports_enabled(cpu: CpuIndex) -> bool {
    PORT_ENABLED.get(cpu).load(Ordering::Relaxed)
}

/// Marks the bitmap for renewal on the next return to user mode.
pub(crate) fn mark_ports_dirty(cpu: CpuIndex) {
    if !ports_need_refresh(cpu) {
        PORT_RENEW.fetch_or(1 << cpu.get(), Ordering::Relaxed);
    }
}

/// Closes this CPU's port bitmap without taking a lock, including in an answer.
/// The cached list stays so a return can erase every bit it set.
pub(crate) fn invalidate_ports(cpu: CpuIndex) {
    debug_assert_eq!(cpu, cpu_index());
    debug_assert!(!super::interrupts_enabled());

    if ports_enabled(cpu) {
        set_map_base(TSS.get(cpu).0.get(), Tss::CLOSED);
        PORT_ENABLED.get(cpu).store(false, Ordering::Relaxed);
        ports::bitmap_closed();
        mark_ports_dirty(cpu);
    } else if ports::active() {
        mark_ports_dirty(cpu);
    }
}

/// A fast check for the common return path before it finds its CPU.
#[inline]
pub(crate) fn port_refresh_pending() -> bool {
    PORT_RENEW.load(Ordering::Relaxed) != 0
}

pub(crate) fn ports_need_refresh(cpu: CpuIndex) -> bool {
    PORT_RENEW.load(Ordering::Relaxed) & (1 << cpu.get()) != 0
}

/// Installs the current process's complete range snapshot on this CPU.
/// Interrupts are masked from the snapshot through this update.
pub(crate) fn restore_ports(cpu: CpuIndex, ranges: PortRanges) {
    debug_assert_eq!(cpu, cpu_index());
    debug_assert!(!super::interrupts_enabled());

    let tss = TSS.get(cpu).0.get();
    let bitmap = bitmap_address(tss);
    // SAFETY: only the running CPU reads or writes its cached list, with
    // interrupts masked. The hardware uses the separate TSS bitmap.
    let loaded = unsafe { &mut *PORT_BITMAPS.get(cpu).0.get() };
    for range in loaded.iter().flatten() {
        set_ports(bitmap, *range, u8::MAX);
    }
    for range in ranges.iter().flatten() {
        set_ports(bitmap, *range, 0);
    }
    *loaded = ranges;

    let enabled = loaded.iter().any(Option::is_some);
    let was_enabled = ports_enabled(cpu);
    if enabled && !was_enabled {
        ports::bitmap_opening();
    }
    set_map_base(tss, if enabled { Tss::BASE } else { Tss::CLOSED });
    if was_enabled && !enabled {
        ports::bitmap_closed();
    }
    PORT_ENABLED.get(cpu).store(enabled, Ordering::Relaxed);
    if ports_need_refresh(cpu) {
        PORT_RENEW.fetch_and(!(1 << cpu.get()), Ordering::Relaxed);
    }
}

fn bitmap_address(tss: *mut Tss) -> *mut u8 {
    // SAFETY: all callers supply the running CPU's TSS. Neither hardware nor
    // Rust keeps a reference to its bitmap.
    unsafe { (&raw mut (*tss).bitmap).cast::<u8>() }
}

/// Closes the running CPU's bitmap before resetting the machine.
pub(super) fn disable_port_bitmap() {
    invalidate_ports(cpu_index());
}

fn set_map_base(tss: *mut Tss, base: u16) {
    // SAFETY: only the CPU that owns the TSS writes this field. It is aligned
    // and the CPU is in ring 0 with no Rust reference to the TSS.
    let field = unsafe { &raw mut (*tss).state.iomap_base };
    // SAFETY: the aligned field belongs to the current CPU.
    unsafe { field.write_volatile(base) };
}

fn set_ports(bitmap: *mut u8, range: PortRange, value: u8) {
    let first = usize::from(range.first) / 8;
    let last = usize::from(range.last) / 8;

    for byte in first..=last {
        let mut mask = u8::MAX;
        if byte == first {
            mask <<= range.first % 8;
        }
        if byte == last {
            mask &= u8::MAX >> (7 - range.last % 8);
        }
        // SAFETY: the range is in the 16-bit port space, hence `byte` is inside
        // the bitmap. The closing byte is never touched.
        let cell = unsafe { bitmap.add(byte) };
        // SAFETY: the bitmap belongs only to the running CPU. It is initialized.
        let before = unsafe { cell.read_volatile() };
        // SAFETY: the CPU only consults these bytes when executing I/O in ring 3.
        unsafe { cell.write_volatile((before & !mask) | (value & mask)) };
    }
}

/// Whether the boot CPU has loaded its task register. The firmware can leave any
/// selector there. No other CPU runs kernel code before this is set.
static HAS_TASK_REGISTER: AtomicBool = AtomicBool::new(false);

struct Selectors {
    kernel_code: SegmentSelector,
    kernel_data: SegmentSelector,
    user_data: SegmentSelector,
    user_code: SegmentSelector,
    tss: PerCpu<SegmentSelector>,
    /// A ring-3 data segment marked not present, so that loading it into SS
    /// raises #SS. Only in the `test-user-negative` image: QEMU's TCG reports
    /// non-canonical stack accesses as #GP, so this is the way to reach the
    /// #SS vector from ring 3 there.
    #[cfg(feature = "test-user-negative")]
    not_present_user_data: SegmentSelector,
}

static GDT: Once<(Gdt, Selectors)> = Once::new();

/// Builds the GDT and every TSS, and loads both on the boot CPU. Call once, with
/// interrupts disabled.
pub(super) fn init() {
    for cpu in CpuIndex::all() {
        set_emergency_stacks(cpu);
    }
    GDT.call_once(build_gdt);
    load(CpuIndex::BOOT);
    HAS_TASK_REGISTER.store(true, Ordering::Release);
}

/// Installs the shared GDT and this CPU's previously unused TSS.
pub(super) fn load(cpu: CpuIndex) {
    let Some((gdt, selectors)) = GDT.get() else {
        super::halt_forever();
    };
    gdt.load();
    load_segments(selectors, cpu);
    #[cfg(feature = "test-performance")]
    super::testing::tag_performance_cpu(cpu);
}

/// The CPU that runs this code, from its task register. Before [`init`] that is the
/// boot CPU. The result is right until the thread gives up the CPU.
#[inline]
pub(crate) fn cpu_index() -> CpuIndex {
    if !HAS_TASK_REGISTER.load(Ordering::Acquire) {
        return CpuIndex::BOOT;
    }

    let selector: u32;
    // SAFETY: `str` only reads the task register, and needs no privilege here.
    unsafe {
        asm!("str {0:e}", out(reg) selector, options(nomem, nostack, preserves_flags));
    }
    // A division that puts the remainder into the highest bits, so that a selector which
    // does not begin a TSS is too large for an index.
    let index = (selector as usize)
        .wrapping_sub(FIRST_TSS)
        .rotate_right(TSS_DESCRIPTOR_BYTES.trailing_zeros());
    match CpuIndex::new(index) {
        Some(cpu) => cpu,
        None => bad_task_register(selector),
    }
}

/// Apart from [`cpu_index`], which is in many places, so that it stays short there.
#[cold]
fn bad_task_register(selector: u32) -> ! {
    panic!("task register {selector:#x} belongs to no CPU")
}

/// Points the IST slots in the TSS of `cpu` at the tops of its stacks.
fn set_emergency_stacks(cpu: CpuIndex) {
    // Stacks grow down, so a slot holds the end of the region.
    let [double_fault, nmi, debug] = [&DOUBLE_FAULT_STACKS, &NMI_STACKS, &DEBUG_STACKS]
        .map(|stacks| VirtAddr::from_ptr(stacks.get(cpu).0.get()) + EMERGENCY_STACK_SIZE as u64);

    let tss = TSS.get(cpu).0.get();
    // SAFETY: `init` runs once, before any TSS is loaded, so nothing reads this one
    // meanwhile.
    unsafe { (*tss).state.interrupt_stack_table[0] = double_fault };
    // SAFETY: as above.
    unsafe { (*tss).state.interrupt_stack_table[1] = nmi };
    // SAFETY: as above.
    unsafe { (*tss).state.interrupt_stack_table[2] = debug };
}

fn build_gdt() -> (Gdt, Selectors) {
    let mut gdt = Gdt::empty();
    let kernel_code = gdt.append(Descriptor::kernel_code_segment());
    let kernel_data = gdt.append(Descriptor::kernel_data_segment());
    let user_data = gdt.append(Descriptor::user_data_segment());
    let user_code = gdt.append(Descriptor::user_code_segment());
    assert_eq!(
        (kernel_code.0, kernel_data.0, user_data.0, user_code.0),
        (
            KERNEL_CODE_SELECTOR,
            KERNEL_DATA_SELECTOR,
            USER_DATA_SELECTOR,
            USER_CODE_SELECTOR
        ),
        "`syscall` setup and stubs rely on fixed segment selectors (E3)"
    );

    let mut tss = [SegmentSelector::NULL; MAX_CPUS];
    for (cpu, selector) in CpuIndex::all().zip(&mut tss) {
        // SAFETY: the TSS and its trailing bitmap stay in place for the kernel's
        // lifetime. The TSS is the first field of `Tss`.
        let descriptor = unsafe { Descriptor::tss_segment_unchecked(TSS.get(cpu).0.get().cast()) };
        let Descriptor::SystemSegment(low, high) = descriptor else {
            panic!("a TSS requires a system descriptor");
        };
        // The limit is inclusive and is cached by LTR. Keep it fixed and move
        // the map base past it whenever the CPU has no ports open.
        let descriptor = Descriptor::SystemSegment((low & !0xffff) | u64::from(Tss::LIMIT), high);
        *selector = gdt.append(descriptor);
        assert_eq!(
            usize::from(selector.0),
            FIRST_TSS + TSS_DESCRIPTOR_BYTES * cpu.get(),
            "`cpu_index` relies on the place of each TSS"
        );
    }

    #[cfg(feature = "test-user-negative")]
    let not_present_user_data = gdt.append(Descriptor::UserSegment(
        DescriptorFlags::USER_DATA.bits() & !DescriptorFlags::PRESENT.bits(),
    ));

    let selectors = Selectors {
        kernel_code,
        kernel_data,
        user_data,
        user_code,
        tss: PerCpu::new(tss),
        #[cfg(feature = "test-user-negative")]
        not_present_user_data,
    };

    (gdt, selectors)
}

/// Loads the kernel segment registers and the task register of `cpu`, the caller, from
/// the GDT that was just loaded.
fn load_segments(selectors: &Selectors, cpu: CpuIndex) {
    // SAFETY: the selector indexes the 64-bit kernel code segment of the
    // 'static GDT loaded just before.
    unsafe { CS::set_reg(selectors.kernel_code) };

    // SAFETY: the selector indexes the kernel data segment of the same GDT.
    unsafe { SS::set_reg(selectors.kernel_data) };

    // SAFETY: as for SS.
    unsafe { DS::set_reg(selectors.kernel_data) };

    // SAFETY: as for SS.
    unsafe { ES::set_reg(selectors.kernel_data) };

    // SAFETY: the selector indexes a valid, not-yet-loaded 'static TSS
    // descriptor of the same GDT.
    unsafe { load_tss(*selectors.tss.get(cpu)) };
}

/// Ring-0 code and data selectors (RPL 0), for configuring `IA32_STAR` (E3).
pub(super) fn kernel_selectors() -> Option<(u16, u16)> {
    let (_, selectors) = GDT.get()?;

    Some((selectors.kernel_code.0, selectors.kernel_data.0))
}

/// Ring-3 code and stack selectors (RPL 3), for building an `iretq` frame.
pub(super) fn user_selectors() -> Option<(u16, u16)> {
    let (_, selectors) = GDT.get()?;

    Some((selectors.user_code.0, selectors.user_data.0))
}

/// Selector (RPL 3) of the not-present ring-3 data segment.
#[cfg(feature = "test-user-negative")]
pub(super) fn not_present_user_data() -> Option<u16> {
    Some(GDT.get()?.1.not_present_user_data.0)
}

/// Sets `RSP0` of `cpu`, the running one: the stack it loads when ring-3 code enters the
/// kernel.
///
/// # Safety
///
/// `top` must be the 16-byte-aligned top of a mapped kernel stack that is
/// used for nothing else. `cpu` must be the CPU that runs this, and may not be running
/// ring-3 code. Interrupts must be masked.
pub(super) unsafe fn set_kernel_entry_stack(cpu: CpuIndex, top: u64) {
    let tss = TSS.get(cpu).0.get();
    // SAFETY: the caller guarantees that this CPU runs no user code, so it is not
    // reading `RSP0`; no Rust reference to the TSS exists (see `CpuOwned`).
    unsafe { (*tss).state.privilege_stack_table[0] = VirtAddr::new(top) };
}

/// `RSP0` of the running CPU: the top of the kernel stack of its user thread.
pub(super) fn kernel_entry_stack() -> u64 {
    let tss = TSS.get(cpu_index()).0.get();
    // SAFETY: only this CPU writes the field, in `set_kernel_entry_stack`, and no Rust
    // reference to the TSS exists (see `CpuOwned`).
    let [top, ..] = unsafe { (*tss).state.privilege_stack_table };
    top.as_u64()
}

/// Loads the task register with the place of CPU 1, as a loader could have left it.
#[cfg(feature = "test-cpu-data")]
pub(super) fn load_foreign_task_register() {
    static FOREIGN: Once<(Gdt, Selectors)> = Once::new();
    let (gdt, selectors) = FOREIGN.call_once(build_gdt);
    gdt.load();
    if let Some(cpu) = CpuIndex::new(1) {
        load_segments(selectors, cpu);
    }
}

/// The tops of the emergency stacks in the TSS of each CPU, and the size of each.
#[cfg(feature = "test-cpu-data")]
pub(super) fn emergency_stacks() -> (PerCpu<[u64; 3]>, usize) {
    let mut tops = [[0; 3]; MAX_CPUS];
    for (cpu, tops) in CpuIndex::all().zip(&mut tops) {
        // SAFETY: only `init` writes the table of these stacks, before any other use.
        let table = unsafe { (*TSS.get(cpu).0.get()).state.interrupt_stack_table };
        let [double_fault, nmi, debug, ..] = table;
        *tops = [double_fault, nmi, debug].map(VirtAddr::as_u64);
    }
    (PerCpu::new(tops), EMERGENCY_STACK_SIZE)
}

/// The TSS descriptor's inclusive limit, map base and terminating byte.
#[cfg(any(feature = "test-udev-negative", feature = "test-udev-restart"))]
pub(crate) fn bitmap_layout() -> (u64, u16, u8) {
    let cpu = cpu_index();
    let entry = GDT
        .get()
        .and_then(|(gdt, _)| gdt.entries().get(FIRST_TSS / 8 + 2 * cpu.get()));
    let limit = entry.map_or(0, |entry| entry.raw() & 0xffff);
    let tss = TSS.get(cpu).0.get();
    // SAFETY: only this CPU changes its TSS. Neither the map base nor the
    // terminator is changed by a handler.
    let base = unsafe { (*tss).state.iomap_base };
    // SAFETY: the terminator is initialized at boot and stays in the TSS.
    let terminator = unsafe { (*tss).end };
    (limit, base, terminator)
}

/// Reads the bit and the offset that ring 3 would use to access this port.
#[cfg(feature = "test-udev-negative")]
pub(crate) fn test_port_open(port: u16) -> bool {
    super::without_interrupts(|| {
        let tss = TSS.get(cpu_index()).0.get();
        // SAFETY: the boot CPU asks through the peer's own idle-stack
        // mailbox. Only this CPU touches its TSS with interrupts masked.
        let base = unsafe { (*tss).state.iomap_base };
        let bitmap = bitmap_address(tss);
        // SAFETY: every u16 port is within the bitmap.
        let cell = unsafe { bitmap.add(usize::from(port) / 8) };
        // SAFETY: the byte belongs to the current CPU and is initialized.
        let byte = unsafe { cell.read_volatile() };
        base == Tss::BASE && byte & (1 << (port % 8)) == 0
    })
}

/// Exercises two disjoint grants in one bitmap byte on the boot CPU.
#[cfg(feature = "test-udev-negative")]
#[expect(clippy::expect_used, reason = "a QEMU test case fails by panicking")]
pub(super) fn probe_shared_bitmap_byte() -> [u8; 2] {
    let first = PortRange::new(0xe000..0xe001).expect("first test port");
    let second = PortRange::new(0xe001..0xe002).expect("second test port");
    let cpu = cpu_index();
    let bitmap = bitmap_address(TSS.get(cpu).0.get());
    // SAFETY: the first test port is inside the bitmap.
    let byte = unsafe { bitmap.add(usize::from(first.first()) / 8) };

    super::without_interrupts(|| {
        let mut ranges = [None; 8];
        let mut slots = ranges.iter_mut();
        *slots.next().expect("first slot") = Some(first);
        *slots.next().expect("second slot") = Some(second);
        restore_ports(cpu, ranges);
        assert!(ports::active(), "an open bitmap keeps port work active");
        // SAFETY: the byte belongs to the current CPU and is initialized.
        let both = unsafe { byte.read_volatile() };

        invalidate_ports(cpu);
        *ranges.first_mut().expect("first slot") = None;
        restore_ports(cpu, ranges);
        // SAFETY: the bitmap is still owned by this CPU.
        let one = unsafe { byte.read_volatile() };
        restore_ports(cpu, [None; 8]);
        assert!(!ports::active(), "the last closed bitmap clears port work");
        [both, one]
    })
}
