//! Devices: PCI discovery at boot, the block and network devices the kernel
//! drives, the wall clock, and the entropy source.
//!
//! The kernel-resident pieces are scaffolding until drivers can run as
//! services (ARCHITECTURE §11): the PCI logic lives in the host-tested
//! `pci` crate (`system/device-manager`) and the driver in `virtio-blk`
//! (`drivers/storage`); this module supplies configuration-space access,
//! MMIO and DMA memory, and a clock.

use spin::Mutex;

use crate::arch::PciConfig;
use crate::console::println;

pub(crate) mod block;
pub(crate) mod entropy;
pub(crate) mod net;
pub(crate) mod virtio;
pub(crate) mod wall_clock;

/// Most PCI functions recorded.
pub(crate) const MAX_FUNCTIONS: usize = 32;

struct Discovered {
    functions: [Option<pci::Function>; MAX_FUNCTIONS],
    count: usize,
}

/// Configuration space, and what the boot scan found. Holding the lock
/// serializes configuration-mechanism accesses (`PciConfig`).
static PCI: Mutex<Option<(PciConfig, Discovered)>> = Mutex::new(None);

/// Scans PCI and binds the block and network devices, if any, then reads
/// the wall clock and looks for the entropy source. Runs once, at boot,
/// after the timer starts (requests are polled against ticks, and the
/// clock counts from its reading's tick).
pub(crate) fn init() {
    scan_pci();
    bind_block();
    bind_net();
    read_wall_clock();
    find_entropy_source();
}

/// Enumerates the PCI functions and keeps them, with configuration-space
/// access, for the drivers.
fn scan_pci() {
    let mut config = PciConfig;
    let mut found = [pci::Function {
        address: pci::Address {
            bus: 0,
            device: 0,
            function: 0,
        },
        vendor_id: 0,
        device_id: 0,
        class: 0,
        subclass: 0,
        prog_if: 0,
        header_type: 0,
    }; MAX_FUNCTIONS];
    let count = pci::enumerate(&mut config, &mut found);

    let mut discovered = Discovered {
        functions: [None; MAX_FUNCTIONS],
        count,
    };
    for (slot, function) in discovered
        .functions
        .iter_mut()
        .zip(found.iter().take(count))
    {
        *slot = Some(*function);
    }

    println!("Axiom: PCI: {count} functions");
    *PCI.lock() = Some((config, discovered));
}

fn bind_block() {
    match block::probe() {
        Ok(info) => println!("Axiom: block: {info}"),
        Err(error) => println!("Axiom: block: none ({error:?})"),
    }
}

fn bind_net() {
    // Only images run with a network device mention one.
    match net::probe() {
        Ok(info) => println!("Axiom: net: {info}"),
        Err(net::NetError::NoDevice) => {}
        Err(error) => println!("Axiom: net: not bound ({error:?})"),
    }
}

fn read_wall_clock() {
    match wall_clock::init() {
        Ok(civil) => println!("Axiom: clock: {civil} UTC (CMOS)"),
        Err(error) => println!("Axiom: clock: unavailable ({error:?})"),
    }
}

fn find_entropy_source() {
    if entropy::init() {
        println!("Axiom: entropy: RDRAND");
    } else {
        println!("Axiom: entropy: none (no RDRAND)");
    }
}

/// Runs `f` with configuration space (under the `PCI` lock).
fn with_config<R>(f: impl FnOnce(&mut PciConfig) -> R) -> Option<R> {
    PCI.lock().as_mut().map(|(config, _)| f(config))
}

/// The functions found at boot.
pub(crate) fn functions() -> ([Option<pci::Function>; MAX_FUNCTIONS], usize) {
    PCI.lock()
        .as_ref()
        .map_or(([None; MAX_FUNCTIONS], 0), |(_, found)| {
            (found.functions, found.count)
        })
}
