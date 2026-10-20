//! GDT and TSS.
//!
//! The TSS gives the double-fault handler a known-good stack (IST 0), so a
//! kernel stack overflow reports a double fault instead of triple-faulting. It
//! also holds `RSP0`, the stack the CPU switches to when ring-3 code enters the
//! kernel (ADR 0009). The GDT order is kernel code, kernel data, user data,
//! user code, then TSS.

use core::cell::UnsafeCell;

use spin::Once;
use x86_64::VirtAddr;
use x86_64::instructions::segmentation::{CS, DS, ES, SS, Segment};
use x86_64::instructions::tables::load_tss;
#[cfg(feature = "test-user-negative")]
use x86_64::structures::gdt::DescriptorFlags;
use x86_64::structures::gdt::{Descriptor, GlobalDescriptorTable, SegmentSelector};
use x86_64::structures::tss::TaskStateSegment;

/// IST slot used by the double-fault handler.
pub(super) const DOUBLE_FAULT_IST_INDEX: u16 = 0;

const DOUBLE_FAULT_STACK_SIZE: usize = 5 * 4096;

#[repr(align(16))]
#[expect(dead_code, reason = "only the CPU uses this memory, as a stack")]
struct Stack([u8; DOUBLE_FAULT_STACK_SIZE]);

/// Only the CPU writes to this stack, during double-fault delivery; Rust code
/// never creates a reference to it.
static mut DOUBLE_FAULT_STACK: Stack = Stack([0; DOUBLE_FAULT_STACK_SIZE]);

/// The TSS, writable after it is loaded so that `RSP0` can be set once the
/// ring-0 entry stack is mapped.
struct TssCell(UnsafeCell<TaskStateSegment>);

// SAFETY: there is one CPU. The TSS is written only by `init` (before it is
// loaded) and by `set_kernel_entry_stack` (in ring 0, before any user entry
// that uses it); the CPU reads it only during privilege transitions and
// double-fault delivery. Rust code never holds a reference to it.
unsafe impl Sync for TssCell {}

static TSS: TssCell = TssCell(UnsafeCell::new(TaskStateSegment::new()));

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

pub(super) fn init() {
    let tss = TSS.0.get();
    let stack_start = VirtAddr::from_ptr(&raw const DOUBLE_FAULT_STACK);
    // SAFETY: `init` runs once, before the TSS is loaded, so nothing reads it
    // concurrently; stacks grow down, so IST 0 is the end of the region.
    unsafe {
        (*tss).interrupt_stack_table[usize::from(DOUBLE_FAULT_IST_INDEX)] =
            stack_start + DOUBLE_FAULT_STACK_SIZE as u64;
    }
    let (gdt, selectors) = GDT.call_once(|| {
        let mut gdt = GlobalDescriptorTable::new();
        let kernel_code = gdt.append(Descriptor::kernel_code_segment());
        let kernel_data = gdt.append(Descriptor::kernel_data_segment());
        let user_data = gdt.append(Descriptor::user_data_segment());
        let user_code = gdt.append(Descriptor::user_code_segment());
        // SAFETY: the TSS is a 'static that stays valid and in place for the
        // kernel's lifetime.
        let tss = gdt.append(unsafe { Descriptor::tss_segment_unchecked(tss) });
        #[cfg(feature = "test-user-negative")]
        let not_present_user_data = gdt.append(Descriptor::UserSegment(
            DescriptorFlags::USER_DATA.bits() & !DescriptorFlags::PRESENT.bits(),
        ));
        (
            gdt,
            Selectors {
                kernel_code,
                kernel_data,
                user_data,
                user_code,
                tss,
                #[cfg(feature = "test-user-negative")]
                not_present_user_data,
            },
        )
    });

    gdt.load();
    // SAFETY: the selectors index descriptors in the GDT loaded just above,
    // which is 'static; the code selector is a 64-bit kernel code segment,
    // the data selector a kernel data segment, and the TSS selector a valid,
    // not-yet-loaded 'static TSS.
    unsafe {
        CS::set_reg(selectors.kernel_code);
        SS::set_reg(selectors.kernel_data);
        DS::set_reg(selectors.kernel_data);
        ES::set_reg(selectors.kernel_data);
        load_tss(selectors.tss);
    }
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
    // reading `RSP0`; no Rust reference to the TSS exists (see `TssCell`).
    unsafe { (*TSS.0.get()).privilege_stack_table[0] = VirtAddr::new(top) };
}
