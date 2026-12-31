//! What the kernel sets itself on each CPU instead of trusting the firmware and the
//! loader: write protection in ring 0 and the memory types (ADR 0062), and through
//! [`entry::set_registers`] which instructions can enter the kernel (ADR 0050).

use core::arch::asm;
use core::arch::x86_64::__cpuid;

use x86_64::registers::control::{Cr0, Cr0Flags, Cr3};
use x86_64::registers::model_specific::Msr;

use super::entry;

/// Bit of `EDX` in `CPUID` leaf 1.
const HAS_PAT: u32 = 1 << 16;
pub(super) const IA32_PAT: u32 = 0x277;
/// The value after a reset. The page tables of the kernel use its types.
pub(super) const MEMORY_TYPES: u64 = 0x0007_0406_0007_0406;

/// Runs once on each CPU, with interrupts disabled. Stops the boot on a CPU without the
/// page attribute table.
pub(super) fn init() {
    if __cpuid(1).edx & HAS_PAT == 0 {
        panic!("this CPU does not support PAT, which Axiom requires");
    }

    // SAFETY: from here on a write of the kernel to a page that is mapped read-only
    // faults. The kernel changes such a page only through another mapping.
    unsafe { Cr0::update(|flags| flags.insert(Cr0Flags::WRITE_PROTECT)) };
    set_memory_types();
    entry::set_registers();
}

fn set_memory_types() {
    if read_memory_types() == MEMORY_TYPES {
        return;
    }

    let mut register = Msr::new(IA32_PAT);
    // SAFETY: the CPU has the register, and every byte of the value is a valid type.
    unsafe { register.write(MEMORY_TYPES) };
    // SAFETY: this writes the caches back and empties them, so no line stays with an old
    // type. It changes no content of memory.
    unsafe { asm!("wbinvd", options(nostack, preserves_flags)) };
    let (root, flags) = Cr3::read();
    // SAFETY: this loads the root that is in use already, and so drops the translations
    // with the old types.
    unsafe { Cr3::write(root, flags) };
}

pub(super) fn read_memory_types() -> u64 {
    // SAFETY: `init` has found the feature, and the read changes nothing.
    unsafe { Msr::new(IA32_PAT).read() }
}
