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
use core::sync::atomic::{AtomicBool, Ordering};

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
// it is loaded) and in `set_kernel_entry_stack` (that of the running CPU, in ring 0,
// before any user entry that uses it), and never creates a reference to a TSS or a
// stack.
unsafe impl<T> Sync for CpuOwned<T> {}

/// The emergency stacks. Only the CPU that has one writes to it.
static DOUBLE_FAULT_STACKS: PerCpu<CpuOwned<Stack>> =
    PerCpu::new([const { CpuOwned(UnsafeCell::new(Stack([0; EMERGENCY_STACK_SIZE]))) }; MAX_CPUS]);
static NMI_STACKS: PerCpu<CpuOwned<Stack>> =
    PerCpu::new([const { CpuOwned(UnsafeCell::new(Stack([0; EMERGENCY_STACK_SIZE]))) }; MAX_CPUS]);
/// For a debug trap and a machine check.
static DEBUG_STACKS: PerCpu<CpuOwned<Stack>> =
    PerCpu::new([const { CpuOwned(UnsafeCell::new(Stack([0; EMERGENCY_STACK_SIZE]))) }; MAX_CPUS]);

/// The TSS of each CPU, writable after it is loaded so that `RSP0` can be set once the
/// ring-0 entry stack is mapped.
static TSS: PerCpu<CpuOwned<TaskStateSegment>> =
    PerCpu::new([const { CpuOwned(UnsafeCell::new(TaskStateSegment::new())) }; MAX_CPUS]);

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
    unsafe { (*tss).interrupt_stack_table[0] = double_fault };
    // SAFETY: as above.
    unsafe { (*tss).interrupt_stack_table[1] = nmi };
    // SAFETY: as above.
    unsafe { (*tss).interrupt_stack_table[2] = debug };
}

fn build_gdt() -> (Gdt, Selectors) {
    let mut gdt = Gdt::empty();
    let kernel_code = gdt.append(Descriptor::kernel_code_segment());
    let kernel_data = gdt.append(Descriptor::kernel_data_segment());
    let user_data = gdt.append(Descriptor::user_data_segment());
    let user_code = gdt.append(Descriptor::user_code_segment());

    let mut tss = [SegmentSelector::NULL; MAX_CPUS];
    for (cpu, selector) in CpuIndex::all().zip(&mut tss) {
        // SAFETY: the TSS is a 'static that stays valid and in place for the kernel's
        // lifetime.
        let descriptor = unsafe { Descriptor::tss_segment_unchecked(TSS.get(cpu).0.get()) };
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
    unsafe { (*tss).privilege_stack_table[0] = VirtAddr::new(top) };
}

/// `RSP0` of the running CPU: the top of the kernel stack of its user thread.
pub(super) fn kernel_entry_stack() -> u64 {
    let tss = TSS.get(cpu_index()).0.get();
    // SAFETY: only this CPU writes the field, in `set_kernel_entry_stack`, and no Rust
    // reference to the TSS exists (see `CpuOwned`).
    let [top, ..] = unsafe { (*tss).privilege_stack_table };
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
        let table = unsafe { (*TSS.get(cpu).0.get()).interrupt_stack_table };
        let [double_fault, nmi, debug, ..] = table;
        *tops = [double_fault, nmi, debug].map(VirtAddr::as_u64);
    }
    (PerCpu::new(tops), EMERGENCY_STACK_SIZE)
}
