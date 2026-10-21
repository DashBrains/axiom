//! Legacy 8259 PIC pair, remapped to vectors 32–47 with every line masked
//! except IRQ 0 (the PIT timer) and IRQ 4 (COM1 receive).
//!
//! This module owns the PIC ports (0x20/0x21, 0xA0/0xA1). `init` runs once
//! with interrupts disabled; afterwards only IRQ handlers touch the PICs
//! (to acknowledge their interrupt, and, for the spurious-prone IRQ 7 and
//! 15, to read the in-service register), and they cannot nest because
//! interrupt gates keep interrupts disabled.

use x86_64::instructions::port::Port;

const MASTER_COMMAND: u16 = 0x20;
const MASTER_DATA: u16 = 0x21;
const SLAVE_COMMAND: u16 = 0xA0;
const SLAVE_DATA: u16 = 0xA1;
/// Unused POST-code port; writes to it only add a short I/O delay.
const IO_WAIT_PORT: u16 = 0x80;

/// First vector of the master PIC (IRQ 0–7 → 32–39).
pub(super) const MASTER_OFFSET: u8 = 32;
/// First vector of the slave PIC (IRQ 8–15 → 40–47).
pub(super) const SLAVE_OFFSET: u8 = 40;

const ICW1_INIT_WITH_ICW4: u8 = 0x11;
const ICW4_8086_MODE: u8 = 0x01;
const CASCADE_IRQ: u8 = 2;
const OCW2_END_OF_INTERRUPT: u8 = 0x20;
const OCW3_READ_IN_SERVICE: u8 = 0x0B;
/// Only IRQ 0 (timer) and IRQ 4 (COM1 receive) are unmasked. The cascade line
/// (IRQ 2) and every slave line stay masked.
const MASTER_MASK: u8 = !((1 << 0) | (1 << 4));
const SLAVE_MASK: u8 = 0xFF;

/// Remaps both PICs and applies the masks.
///
/// # Safety
///
/// Interrupts must be disabled, and nothing else may program the PICs
/// concurrently.
pub(super) unsafe fn init() {
    let steps = [
        (MASTER_COMMAND, ICW1_INIT_WITH_ICW4),
        (SLAVE_COMMAND, ICW1_INIT_WITH_ICW4),
        (MASTER_DATA, MASTER_OFFSET),
        (SLAVE_DATA, SLAVE_OFFSET),
        (MASTER_DATA, 1 << CASCADE_IRQ),
        (SLAVE_DATA, CASCADE_IRQ),
        (MASTER_DATA, ICW4_8086_MODE),
        (SLAVE_DATA, ICW4_8086_MODE),
        (MASTER_DATA, MASTER_MASK),
        (SLAVE_DATA, SLAVE_MASK),
    ];

    for (port, value) in steps {
        write(port, value);
        write(IO_WAIT_PORT, 0);
    }
}

/// Acknowledges `irq` (0–15) so the PIC can deliver it again.
///
/// # Safety
///
/// Call only from an IRQ handler (interrupts disabled, so no other PIC access
/// interleaves), for an `irq` the PIC has in service. The handler of a
/// spurious IRQ 15 acknowledges only the cascade line (IRQ 2).
pub(super) unsafe fn end_of_interrupt(irq: u8) {
    if irq >= 8 {
        write(SLAVE_COMMAND, OCW2_END_OF_INTERRUPT);
    }
    write(MASTER_COMMAND, OCW2_END_OF_INTERRUPT);
}

/// Whether `irq` is really in service. For IRQ 7 and IRQ 15, `false` means
/// the interrupt was spurious.
///
/// # Safety
///
/// Call only from an IRQ handler (interrupts disabled).
pub(super) unsafe fn in_service(irq: u8) -> bool {
    let (command, bit) = if irq < 8 {
        (MASTER_COMMAND, irq)
    } else {
        (SLAVE_COMMAND, irq - 8)
    };

    write(command, OCW3_READ_IN_SERVICE);
    read(command) & (1 << bit) != 0
}

/// Writes one PIC register, or the delay port.
fn write(port: u16, value: u8) {
    // SAFETY: ports 0x20/0x21 and 0xA0/0xA1 are the master and slave 8259's
    // command and data registers, programmed only by this module, whose
    // callers are `init` and IRQ handlers with interrupts disabled; port
    // 0x80 is the unused POST-code port. The writes touch no memory.
    unsafe { Port::<u8>::new(port).write(value) };
}

/// Reads a PIC command register: the in-service register, once OCW3 has
/// selected it.
fn read(port: u16) -> u8 {
    // SAFETY: ports 0x20 and 0xA0 are the 8259's command registers, read
    // only from IRQ handlers with interrupts disabled; the read touches no
    // memory.
    unsafe { Port::<u8>::new(port).read() }
}
