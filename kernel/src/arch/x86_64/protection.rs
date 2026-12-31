//! What the kernel sets itself on each CPU instead of trusting the firmware and the
//! loader: write protection in ring 0, the memory types (ADR 0062), machine checks, and
//! through [`entry::set_registers`] which instructions can enter the kernel (ADR 0050).

use core::arch::asm;
use core::arch::x86_64::__cpuid;

use x86_64::registers::control::{Cr0, Cr0Flags, Cr3, Cr4, Cr4Flags};
use x86_64::registers::model_specific::Msr;

use super::{entry, vector};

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

    vector::require_features(features);

    let inherited = Cr4::read();
    assert!(
        !inherited.contains(Cr4Flags::L5_PAGING),
        "Axiom requires four-level paging at entry"
    );

    const CR0: Cr0Flags = Cr0Flags::PROTECTED_MODE_ENABLE
        .union(Cr0Flags::MONITOR_COPROCESSOR)
        .union(Cr0Flags::EXTENSION_TYPE)
        .union(Cr0Flags::NUMERIC_ERROR)
        .union(Cr0Flags::WRITE_PROTECT)
        .union(Cr0Flags::PAGING);
    let mut cr4 =
        Cr4Flags::PHYSICAL_ADDRESS_EXTENSION | Cr4Flags::OSFXSR | Cr4Flags::OSXMMEXCPT_ENABLE;
    if features & HAS_MACHINE_CHECK != 0 {
        cr4.insert(Cr4Flags::MACHINE_CHECK_EXCEPTION);
    }

    if inherited.contains(Cr4Flags::PCID) {
        let (root, _) = Cr3::read_raw();
        // SAFETY: this retains the active root while selecting PCID zero, so
        // its low bits can have their ordinary CR3 meaning after PCIDE is off.
        unsafe { Cr3::write_raw(root, 0) };
    }
    // SAFETY: paging stays active in four-level long mode. The IDT is installed
    // for machine checks and CPUID confirmed the vector features. Clearing PGE
    // also discards any global translations left by the loader.
    unsafe { Cr4::write_raw(cr4.bits()) };
    // SAFETY: the kernel uses write-back caching, enables x87 and never writes
    // through a read-only mapping. Paging and protected mode stay enabled.
    unsafe { Cr0::write_raw(CR0.bits()) };
    set_memory_types();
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

    let (root, flags) = Cr3::read();
    // SAFETY: this retains the active root and flushes its translations. The
    // kernel has already disabled global pages and PCIDs.
    unsafe { Cr3::write(root, flags) };

    // SAFETY: this writes the caches back and empties them, and changes no content of
    // memory. New lines get the new types, because no old translation is left.
    unsafe { asm!("wbinvd", options(nostack, preserves_flags)) };
}

pub(super) fn read_memory_types() -> u64 {
    // SAFETY: `init` has found the feature, and the read changes nothing.
    unsafe { Msr::new(IA32_PAT).read() }
}
