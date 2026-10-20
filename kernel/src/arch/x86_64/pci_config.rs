//! PCI configuration space through configuration mechanism #1: ports
//! `0xCF8` (address) and `0xCFC` (data). Reaches the first 256 bytes of
//! every function, which is all the PCI layer reads (ADR 0016).

use pci::{ConfigSpace, Register};

use super::port;

const ADDRESS_PORT: u16 = 0xcf8;
const DATA_PORT: u16 = 0xcfc;
const ENABLE: u32 = 1 << 31;

/// Configuration-space access. The address/data pair is not atomic, so
/// callers serialize it: only `devices` uses it, under its lock, and no
/// interrupt handler touches configuration space.
pub(crate) struct PciConfig;

fn select(register: Register) {
    let Register { address, offset } = register;
    let value = ENABLE
        | (u32::from(address.bus) << 16)
        | (u32::from(address.device & 0x1f) << 11)
        | (u32::from(address.function & 0x7) << 8)
        | u32::from(offset & 0xfc);
    // SAFETY: the kernel owns the configuration-mechanism ports; selecting
    // a register has no effect beyond the following data access.
    unsafe { port::outl(ADDRESS_PORT, value) };
}

impl ConfigSpace for PciConfig {
    fn read32(&mut self, register: Register) -> u32 {
        select(register);
        // SAFETY: as above; an absent function reads as all-ones.
        unsafe { port::inl(DATA_PORT) }
    }

    fn write32(&mut self, register: Register, value: u32) {
        select(register);
        // SAFETY: as above. Writes go only to registers the PCI layer
        // documents (command, BARs during sizing), which cannot reach
        // memory the kernel uses: bus mastering is enabled only for the
        // bound driver, whose DMA targets driver-owned pages.
        unsafe { port::outl(DATA_PORT, value) };
    }
}
