//! Legacy 8259 PIC port access for the one-time interrupt takeover.

use x86_64::instructions::port::Port;

const MASTER_COMMAND: u16 = 0x20;
const MASTER_DATA: u16 = 0x21;
const SLAVE_COMMAND: u16 = 0xA0;
const SLAVE_DATA: u16 = 0xA1;
/// Unused POST-code port; writes to it only add a short I/O delay.
const IO_WAIT_PORT: u16 = 0x80;

/// First vector of the master PIC (IRQ 0–7 → 32–39).
const MASTER_OFFSET: u8 = 32;
/// First vector of the slave PIC (IRQ 8–15 → 40–47).
const SLAVE_OFFSET: u8 = 40;

const ICW1_INIT_WITH_ICW4: u8 = 0x11;
const ICW4_8086_MODE: u8 = 0x01;
const CASCADE_IRQ: u8 = 2;
const MASK_ALL: u8 = 0xff;

/// Remaps both PICs, masks every line, and reads both masks back.
///
/// # Safety
///
/// Interrupts must be disabled, and nothing else may program the PICs
/// concurrently.
pub(super) unsafe fn disable() -> bool {
    let steps = [
        (MASTER_COMMAND, ICW1_INIT_WITH_ICW4),
        (SLAVE_COMMAND, ICW1_INIT_WITH_ICW4),
        (MASTER_DATA, MASTER_OFFSET),
        (SLAVE_DATA, SLAVE_OFFSET),
        (MASTER_DATA, 1 << CASCADE_IRQ),
        (SLAVE_DATA, CASCADE_IRQ),
        (MASTER_DATA, ICW4_8086_MODE),
        (SLAVE_DATA, ICW4_8086_MODE),
        (MASTER_DATA, MASK_ALL),
        (SLAVE_DATA, MASK_ALL),
    ];

    for (port, value) in steps {
        write(port, value);
        write(IO_WAIT_PORT, 0);
    }

    masks() == (MASK_ALL, MASK_ALL)
}

pub(super) fn masks() -> (u8, u8) {
    (read(MASTER_DATA), read(SLAVE_DATA))
}

/// Writes one PIC register, or the delay port.
fn write(port: u16, value: u8) {
    // SAFETY: ports 0x20/0x21 and 0xA0/0xA1 are the master and slave 8259's
    // command and data registers, programmed only by this module, whose
    // caller keeps interrupts disabled; port
    // 0x80 is the unused POST-code port. The writes touch no memory.
    unsafe { Port::<u8>::new(port).write(value) };
}

/// Reads a PIC mask during takeover.
fn read(port: u16) -> u8 {
    // SAFETY: the port is a PIC mask, used only during interrupt takeover
    // after the PICs were programmed. The read touches no memory.
    unsafe { Port::<u8>::new(port).read() }
}
