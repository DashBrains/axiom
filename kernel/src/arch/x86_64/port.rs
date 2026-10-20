//! Raw x86 I/O port access.

use core::arch::asm;

/// Writes a byte to an I/O port.
///
/// # Safety
///
/// The caller must own `port`, and writing `value` to it must not break
/// memory safety (for example, by starting DMA into memory in use).
pub(super) unsafe fn outb(port: u16, value: u8) {
    // SAFETY: the caller upholds the contract above; `out` touches no memory.
    unsafe {
        asm!("out dx, al", in("dx") port, in("al") value, options(nomem, nostack, preserves_flags));
    }
}

/// Writes a 32-bit value to an I/O port.
///
/// # Safety
///
/// Same contract as [`outb`].
pub(super) unsafe fn outl(port: u16, value: u32) {
    // SAFETY: the caller upholds the contract above; `out` touches no memory.
    unsafe {
        asm!("out dx, eax", in("dx") port, in("eax") value, options(nomem, nostack, preserves_flags));
    }
}

/// Reads a byte from an I/O port.
///
/// # Safety
///
/// The caller must own `port`, and reading it must have no side effect that
/// breaks another driver's assumptions.
pub(super) unsafe fn inb(port: u16) -> u8 {
    let value: u8;
    // SAFETY: the caller upholds the contract above; `in` touches no memory.
    unsafe {
        asm!("in al, dx", out("al") value, in("dx") port, options(nomem, nostack, preserves_flags));
    }
    value
}

/// Reads a 32-bit value from an I/O port.
///
/// # Safety
///
/// Same contract as [`inb`].
pub(super) unsafe fn inl(port: u16) -> u32 {
    let value: u32;
    // SAFETY: the caller upholds the contract above; `in` touches no memory.
    unsafe {
        asm!("in eax, dx", out("eax") value, in("dx") port, options(nomem, nostack, preserves_flags));
    }
    value
}
