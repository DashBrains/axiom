//! What the kernel sets itself on each CPU instead of trusting the firmware and the
//! loader: write protection in ring 0, the memory types (ADR 0062), machine checks, and
//! through [`entry::set_registers`] which instructions can enter the kernel (ADR 0050).

use core::arch::asm;
use core::arch::x86_64::__cpuid;

use x86_64::registers::control::{Cr0, Cr0Flags, Cr3, Cr4, Cr4Flags};
use x86_64::registers::model_specific::Msr;

use super::entry;

/// Bits of `EDX` in `CPUID` leaf 1.
const HAS_MACHINE_CHECK: u32 = 1 << 7;
const HAS_PAT: u32 = 1 << 16;
pub(super) const IA32_PAT: u32 = 0x277;
/// The value after a reset. The page tables of the kernel use its types.
pub(super) const MEMORY_TYPES: u64 = 0x0007_0406_0007_0406;

/// Runs once on each CPU, with interrupts disabled. Stops the boot on a CPU without the
/// page attribute table.
pub(super) fn init() {
    let features = __cpuid(1).edx;
    if features & HAS_PAT == 0 {
        panic!("this CPU does not support PAT, which Axiom requires");
    }

    // SAFETY: from here on a write of the kernel to a page that is mapped read-only
    // faults. The kernel changes such a page only through another mapping.
    unsafe { Cr0::update(|flags| flags.insert(Cr0Flags::WRITE_PROTECT)) };
    // SAFETY: the kernel enables no I/O breakpoints. Set the same debug mode
    // on the boot CPU and on an AP that came out of INIT.
    unsafe { Cr4::update(|flags| flags.remove(Cr4Flags::DEBUGGING_EXTENSIONS)) };
    set_memory_types();
    if features & HAS_MACHINE_CHECK != 0 {
        // SAFETY: the CPU has the flag, and the IDT has the gate. Without the flag a machine
        // check would shut the CPU down without a report.
        unsafe { Cr4::update(|flags| flags.insert(Cr4Flags::MACHINE_CHECK_EXCEPTION)) };
    }
    entry::set_registers();
}

/// The register comes first, then the translations, and then the caches. In another order
/// an access through an old translation could fill a line with its old type after the
/// caches were emptied.
///
/// This is the short sequence that section 14.12.4 of Intel's manual (volume 3A) gives
/// for a change of the PAT. The long one of section 14.11.8 also turns the caches off
/// and keeps several CPUs together. The manual accepts either. Here one CPU runs, with
/// interrupts off, and each later CPU does this before it uses anything else.
fn set_memory_types() {
    if read_memory_types() == MEMORY_TYPES {
        return;
    }

    let mut register = Msr::new(IA32_PAT);
    // SAFETY: the CPU has the register, and every byte of the value is a valid type.
    unsafe { register.write(MEMORY_TYPES) };

    let control = Cr4::read();
    if control.contains(Cr4Flags::PAGE_GLOBAL) {
        // SAFETY: this drops every translation, also the global ones, which a load of the
        // root would keep. The kernel relies on none of them.
        unsafe { Cr4::write(control - Cr4Flags::PAGE_GLOBAL) };
    } else {
        let (root, flags) = Cr3::read();
        // SAFETY: this loads the root that is in use already, and so drops every
        // translation. There are no global ones, and nothing here turns PCIDs on.
        unsafe { Cr3::write(root, flags) };
    }

    // SAFETY: this writes the caches back and empties them, and changes no content of
    // memory. New lines get the new types, because no old translation is left.
    unsafe { asm!("wbinvd", options(nostack, preserves_flags)) };
    // SAFETY: this puts back the flag that was cleared above, if it was.
    unsafe { Cr4::write(control) };
}

pub(super) fn read_memory_types() -> u64 {
    // SAFETY: `init` has found the feature, and the read changes nothing.
    unsafe { Msr::new(IA32_PAT).read() }
}
