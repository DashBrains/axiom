//! PCI configuration space through configuration mechanism #1: ports
//! `0xCF8` (address) and `0xCFC` (data). Reaches the first 256 bytes of
//! every function, which is all the PCI layer reads.

use pci::{ConfigRead, ConfigSpace, Register};
use x86_64::instructions::port::Port;

const ADDRESS_PORT: u16 = 0xcf8;
const DATA_PORT: u16 = 0xcfc;
const ENABLE: u32 = 1 << 31;

/// Configuration-space access. The address/data pair is not atomic, so
/// callers serialize it with the PCI lock. Terminal reboot accesses run after
/// the NMI stop protocol and read the command register back after a write.
/// Interrupt handlers never use these ports.
pub(crate) struct PciConfig;

/// Writes the CONFIG_ADDRESS register so the next data access reaches
/// `register`.
fn select(register: Register) {
    let Register { address, offset } = register;
    let value = ENABLE
        | (u32::from(address.bus) << 16)
        | (u32::from(address.device & 0x1f) << 11)
        | (u32::from(address.function & 0x7) << 8)
        | u32::from(offset & 0xfc);

    // SAFETY: port 0xCF8 is the PCI CONFIG_ADDRESS register, owned by this
    // module; selecting a register has no effect beyond the following data
    // access.
    unsafe { Port::<u32>::new(ADDRESS_PORT).write(value) };
}

impl ConfigRead for PciConfig {
    fn read32(&mut self, register: Register) -> u32 {
        select(register);

        // SAFETY: port 0xCFC is the PCI CONFIG_DATA register, owned by this
        // module; the register was selected just above, and an absent
        // function reads as all-ones.
        unsafe { Port::<u32>::new(DATA_PORT).read() }
    }
}

impl ConfigSpace for PciConfig {
    fn write32(&mut self, register: Register, value: u32) {
        select(register);

        // SAFETY: port 0xCFC is the PCI CONFIG_DATA register, written right
        // after selecting the register. BAR probes run
        // with decoding off and restore the BAR. Drivers keep DMA within
        // their own pages and quiesce DMA before enabling bus mastering
        // during message setup. The architecture binding supplies the
        // message address for the local interrupt controller.
        unsafe { Port::<u32>::new(DATA_PORT).write(value) };
    }

    fn write16(&mut self, register: Register, value: u16) {
        select(register);
        let port = DATA_PORT + u16::from(register.offset & 2);

        // SAFETY: the selected config dword belongs to this function and the
        // word port addresses only the requested half. The caller has exclusive access.
        unsafe { Port::<u16>::new(port).write(value) };
    }
}
