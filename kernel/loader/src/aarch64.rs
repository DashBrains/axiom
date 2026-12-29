//! Machine operations at the UEFI-to-kernel boundary on ARM64.

use boot_handoff::BootHandoff;
use core::arch::asm;
use core::ptr::NonNull;

pub(crate) fn is_el1() -> bool {
    let level: u64;
    // SAFETY: reading CurrentEL is valid for a privileged UEFI application.
    unsafe {
        asm!("mrs {level}, CurrentEL", level = out(reg) level, options(nomem, nostack, preserves_flags))
    };
    level == 4
}

/// Cleans data to the point of unification and invalidates instruction lines
/// for the loaded kernel bytes.
pub(crate) fn sync_caches(bytes: &[u8]) {
    if bytes.is_empty() {
        return;
    }

    let ctr: usize;
    // SAFETY: this EL1 loader can read the cache type register.
    unsafe {
        asm!("mrs {ctr}, ctr_el0", ctr = out(reg) ctr, options(nomem, nostack, preserves_flags))
    };
    let data_line = 4 << ((ctr >> 16) & 0xf);
    let instruction_line = 4 << (ctr & 0xf);
    let address = bytes.as_ptr().addr();
    let end = address + bytes.len();

    for line in ((address & !(data_line - 1))..end).step_by(data_line) {
        let in_line = line.max(address);
        // SAFETY: this address is within the borrowed, mapped kernel bytes.
        unsafe {
            asm!("dc cvau, {line}", line = in(reg) in_line, options(nostack, preserves_flags))
        };
    }
    // SAFETY: order data cache cleaning before instruction invalidation.
    unsafe { asm!("dsb ish", options(nostack, preserves_flags)) };
    for line in ((address & !(instruction_line - 1))..end).step_by(instruction_line) {
        let in_line = line.max(address);
        // SAFETY: this address is within the borrowed, mapped kernel bytes.
        unsafe {
            asm!("ic ivau, {line}", line = in(reg) in_line, options(nostack, preserves_flags))
        };
    }
    // SAFETY: complete invalidation before executing the loaded instructions.
    unsafe { asm!("dsb ish", "isb", options(nostack, preserves_flags)) };
}

/// # Safety
///
/// Boot services have ended at EL1. The entry points to loaded and synced
/// executable kernel code, and the record is mapped per the handoff contract.
pub(crate) unsafe fn enter_kernel(entry: usize, record: NonNull<BootHandoff>) -> ! {
    // SAFETY: the caller provides the entry and record required by ADR 0054.
    // The kernel sets up its own stack and vectors without returning here.
    unsafe {
        asm!(
            "msr daifset, #0xf",
            "br {entry}",
            entry = in(reg) entry,
            in("x0") record.as_ptr(),
            options(noreturn),
        )
    }
}

pub(crate) fn halt() -> ! {
    // SAFETY: this loader owns execution at a privileged exception level.
    unsafe {
        asm!(
            "msr daifset, #0xf",
            options(nomem, nostack, preserves_flags)
        )
    };
    loop {
        // SAFETY: only a wakeup returns, which repeats the masked wait.
        unsafe { asm!("wfi", options(nomem, nostack, preserves_flags)) };
    }
}
