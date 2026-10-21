//! GDT and TSS.
//!
//! The TSS gives the double-fault handler a known-good stack (IST 0), so a
//! kernel stack overflow reports a double fault instead of triple-faulting. It
//! also holds `RSP0`, the stack the CPU switches to when ring-3 code enters the
//! kernel. The GDT order is kernel code, kernel data, user data, user code,
//! then TSS.

use core::cell::UnsafeCell;

use spin::Once;
use x86_64::VirtAddr;
use x86_64::instructions::segmentation::{CS, DS, ES, SS, Segment};
use x86_64::instructions::tables::load_tss;
#[cfg(feature = "test-user-negative")]
use x86_64::structures::gdt::DescriptorFlags;
use x86_64::structures::gdt::{Descriptor, GlobalDescriptorTable, SegmentSelector};
use x86_64::structures::tss::TaskStateSegment;

use crate::memory::frame::FRAME_BYTES;

/// IST slot used by the double-fault handler.
pub(super) const DOUBLE_FAULT_IST_INDEX: u16 = 0;
const _: () = assert!(DOUBLE_FAULT_IST_INDEX == 0, "`init` fills TSS slot 0");

const DOUBLE_FAULT_STACK_SIZE: usize = 5 * FRAME_BYTES;

#[repr(align(16))]
#[expect(dead_code, reason = "only the CPU uses this memory, as a stack")]
struct Stack([u8; DOUBLE_FAULT_STACK_SIZE]);

/// Memory the CPU reads or writes on its own (privilege transitions and
/// double-fault delivery), which Rust code touches only where noted.
struct CpuOwned<T>(UnsafeCell<T>);

// SAFETY: there is one CPU. Rust code writes the TSS only in `init` (before
// it is loaded) and in `set_kernel_entry_stack` (in ring 0, before any user
// entry that uses it), and never creates a reference to the TSS or the stack.
unsafe impl<T> Sync for CpuOwned<T> {}

/// The double-fault handler's stack. Only the CPU writes to it, during
/// double-fault delivery.
static DOUBLE_FAULT_STACK: CpuOwned<Stack> =
    CpuOwned(UnsafeCell::new(Stack([0; DOUBLE_FAULT_STACK_SIZE])));

/// The TSS, writable after it is loaded so that `RSP0` can be set once the
/// ring-0 entry stack is mapped.
static TSS: CpuOwned<TaskStateSegment> = CpuOwned(UnsafeCell::new(TaskStateSegment::new()));

struct Selectors {
    kernel_code: SegmentSelector,
    kernel_data: SegmentSelector,
    user_data: SegmentSelector,
    user_code: SegmentSelector,
    tss: SegmentSelector,
    /// A ring-3 data segment marked not present, so that loading it into SS
    /// raises #SS. Only in the `test-user-negative` image: QEMU's TCG reports
    /// non-canonical stack accesses as #GP, so this is the way to reach the
    /// #SS vector from ring 3 there.
    #[cfg(feature = "test-user-negative")]
    not_present_user_data: SegmentSelector,
}

static GDT: Once<(GlobalDescriptorTable, Selectors)> = Once::new();

/// Builds and loads the GDT and the TSS, and reloads the kernel segments.
/// Call once, with interrupts disabled.
pub(super) fn init() {
    set_double_fault_stack();
    let (gdt, selectors) = GDT.call_once(build_gdt);

    gdt.load();
    load_segments(selectors);
}

/// Points the TSS's double-fault IST slot at the top of the dedicated stack.
fn set_double_fault_stack() {
    // Stacks grow down, so the slot holds the end of the region.
    let stack_start = VirtAddr::from_ptr(DOUBLE_FAULT_STACK.0.get());
    let stack_top = stack_start + DOUBLE_FAULT_STACK_SIZE as u64;

    // SAFETY: `init` runs once, before the TSS is loaded, so nothing reads
    // the TSS concurrently.
    unsafe { (*TSS.0.get()).interrupt_stack_table[0] = stack_top };
}

fn build_gdt() -> (GlobalDescriptorTable, Selectors) {
    let mut gdt = GlobalDescriptorTable::new();
    let kernel_code = gdt.append(Descriptor::kernel_code_segment());
    let kernel_data = gdt.append(Descriptor::kernel_data_segment());
    let user_data = gdt.append(Descriptor::user_data_segment());
    let user_code = gdt.append(Descriptor::user_code_segment());

    // SAFETY: the TSS is a 'static that stays valid and in place for the
    // kernel's lifetime.
    let tss_descriptor = unsafe { Descriptor::tss_segment_unchecked(TSS.0.get()) };
    let tss = gdt.append(tss_descriptor);

    #[cfg(feature = "test-user-negative")]
    let not_present_user_data = gdt.append(Descriptor::UserSegment(
        DescriptorFlags::USER_DATA.bits() & !DescriptorFlags::PRESENT.bits(),
    ));

    let selectors = Selectors {
        kernel_code,
        kernel_data,
        user_data,
        user_code,
        tss,
        #[cfg(feature = "test-user-negative")]
        not_present_user_data,
    };

    (gdt, selectors)
}

/// Loads the kernel segment registers and the task register from the GDT
/// that was just loaded.
fn load_segments(selectors: &Selectors) {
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
    unsafe { load_tss(selectors.tss) };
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

/// Sets `RSP0`, the stack the CPU loads when ring-3 code enters the kernel.
///
/// # Safety
///
/// `top` must be the 16-byte-aligned top of a mapped kernel stack that is
/// used for nothing else, and no ring-3 code may be running.
pub(super) unsafe fn set_kernel_entry_stack(top: u64) {
    // SAFETY: the caller guarantees no user code runs, so the CPU is not
    // reading `RSP0`; no Rust reference to the TSS exists (see `CpuOwned`).
    unsafe { (*TSS.0.get()).privilege_stack_table[0] = VirtAddr::new(top) };
}
