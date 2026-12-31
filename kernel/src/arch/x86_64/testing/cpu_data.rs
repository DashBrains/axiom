//! Registers and exceptions for the `cpu-data` case.

use core::arch::asm;
use core::sync::atomic::{AtomicBool, Ordering};

use cpu_state::{CpuIndex, PerCpu};
use x86_64::registers::control::{Cr0, Cr0Flags, Cr4, Cr4Flags};
use x86_64::registers::model_specific::Msr;

use super::super::{gdt, protection};
use crate::console;

/// The memory types that a loader could leave: the same ones in the four entries that
/// the page tables use, and others in the rest.
const OTHER_TYPES: u64 = 0x0600_0600_0007_0406;

/// Called before the kernel sets up the CPU. It changes what the kernel must not take
/// over from the firmware and the loader.
pub(crate) fn before_init() {
    // SAFETY: this lets the kernel write more pages, and `init` takes it back.
    unsafe { Cr0::update(|flags| flags.remove(Cr0Flags::WRITE_PROTECT)) };
    // SAFETY: the kernel changes no translation while the flag is new, so none is kept too
    // long. `init` has to clear the flag for a moment and set it again.
    unsafe { Cr4::update(|flags| flags.insert(Cr4Flags::PAGE_GLOBAL)) };
    // SAFETY: a machine check would shut the CPU down until `init` sets the flag again.
    unsafe { Cr4::update(|flags| flags.remove(Cr4Flags::MACHINE_CHECK_EXCEPTION)) };
    // SAFETY: no page table entry selects one of the changed types, and every byte of
    // the value is a valid type.
    unsafe { Msr::new(protection::IA32_PAT).write(OTHER_TYPES) };
    gdt::load_foreign_task_register();
    assert_eq!(super::super::cpu_index(), CpuIndex::BOOT, "before `ltr`");
}

/// What [`before_init`] changed, as the kernel has set it: the index of this CPU,
/// whether ring 0 is kept from writing to read-only pages, whether the memory types
/// are those of a reset, whether machine checks are on, and whether global pages are on,
/// as they were before.
pub(crate) fn registers() -> (usize, bool, bool, bool, bool) {
    (
        super::super::cpu_index().get(),
        Cr0::read().contains(Cr0Flags::WRITE_PROTECT),
        protection::read_memory_types() == protection::MEMORY_TYPES,
        Cr4::read().contains(Cr4Flags::MACHINE_CHECK_EXCEPTION),
        Cr4::read().contains(Cr4Flags::PAGE_GLOBAL),
    )
}

/// The tops of the three emergency stacks of each CPU, and the size of each.
pub(crate) fn emergency_stacks() -> (PerCpu<[u64; 3]>, usize) {
    gdt::emergency_stacks()
}

/// Writes to a constant of the kernel, which is mapped read-only. Never returns.
pub(crate) fn write_to_constant() -> ! {
    static CONSTANT: u64 = 7;
    // SAFETY: the page is mapped read-only, so the write faults and changes nothing, and
    // the handler does not return.
    unsafe { asm!("mov qword ptr [{0}], 8", in(reg) &raw const CONSTANT, options(nostack)) };
    unreachable!("the kernel wrote to a constant");
}

/// An address where nothing is mapped.
const NOWHERE: u64 = 0x0dea_dbee_f000;

/// Takes an NMI while the stack pointer leads nowhere. Never returns.
pub(crate) fn nmi_without_stack() -> ! {
    // SAFETY: the code uses no stack after the change, and no handler returns to it.
    unsafe { asm!("mov rsp, {0}", "int 2", "ud2", in(reg) NOWHERE, options(noreturn)) };
}

/// Pushes without a stack, so that the CPU cannot enter the handler of the page fault.
/// Never returns.
pub(crate) fn double_fault() -> ! {
    EXPECTS_NMI.store(true, Ordering::Relaxed);
    // SAFETY: as in `nmi_without_stack`.
    unsafe { asm!("mov rsp, {0}", "push rax", "ud2", in(reg) NOWHERE, options(noreturn)) };
}

/// Set while an NMI belongs to the test.
static EXPECTS_NMI: AtomicBool = AtomicBool::new(false);
static HAS_TAKEN_NMI: AtomicBool = AtomicBool::new(false);

pub(crate) fn takes_nmi() -> bool {
    let is_expected = EXPECTS_NMI.swap(false, Ordering::Relaxed);
    HAS_TAKEN_NMI.store(is_expected, Ordering::Relaxed);
    is_expected
}

/// Words at the top of the stack: the frame of the fault, and what the handler saved.
const WORDS: usize = 16;

/// Called at the start of the handler of a double fault. If the case is about it, takes
/// an NMI there, and checks that the stack of the double fault is as before.
pub(crate) fn nmi_in_double_fault() {
    if !EXPECTS_NMI.load(Ordering::Relaxed) {
        return;
    }

    let [top, ..] = *gdt::emergency_stacks().0.get(CpuIndex::BOOT);
    let before = words_below(top);
    // SAFETY: the handler of the NMI only sets a flag and returns.
    unsafe { asm!("int 2") };
    let after = words_below(top);

    if HAS_TAKEN_NMI.load(Ordering::Relaxed) && before == after && before != [0; WORDS] {
        console::force_write_fmt(format_args!(
            "cpu-data: an NMI leaves the stack of a double fault alone ok\n"
        ));
    }
}

fn words_below(top: u64) -> [u64; WORDS] {
    let words = (top as *const u64).wrapping_sub(WORDS);
    core::array::from_fn(|index| {
        let word = words.wrapping_add(index);
        // SAFETY: the word is in the stack of the double fault, which is mapped memory.
        unsafe { word.read_volatile() }
    })
}
