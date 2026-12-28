//! Machine operations for the selected kernel target. Common code owns
//! scheduling, memory policy, and ABI validation. See ADR 0047.

#[cfg(target_arch = "x86_64")]
mod x86_64;

/// The boot adapter supplies a read-only, kernel-lifetime region map.
/// Reading it needs no allocation or locks.
pub(crate) use self::x86_64::boot::RegionMap;

/// Initialize privileged execution once, before the heap and with IRQs off.
pub(crate) use self::x86_64::init;

/// Set local IRQ state. The executor's enable-and-wait starts with IRQs
/// masked and no locks held, and preserves a pending wake.
pub(crate) use self::x86_64::{disable_interrupts, enable_interrupts, enable_interrupts_and_wait};

/// Boot starts the logical tick after scheduler setup. The IRQ acknowledges
/// hardware before any preemption and allocates nothing.
pub(crate) use self::x86_64::{TICK_HZ, start_timer};

/// Entry and context switch use mapped per-thread stacks. The scheduler
/// selects the entry stack and a live address space with IRQs off and no
/// locks held. The syscall path can block only after releasing locks.
pub(crate) use self::x86_64::{set_kernel_entry_stack, switch_address_space, user};

/// Memory serializes page-table updates and supplies owned frames. Only
/// task or boot code updates mappings. Pointer conversion needs a validated
/// kernel mapping before dereference.
pub(crate) use self::x86_64::{paging, pointer_at};

/// Boot initializes the serial port. The console serializes ordinary writes.
/// Receive and emergency access use no heap or blocking lock.
pub(crate) use self::x86_64::serial;
/// The probe serializes PCI configuration access. Clock sampling runs on
/// the boot or test thread. Neither operation allocates or runs in an IRQ.
pub(crate) use self::x86_64::{cmos, pci_config::PciConfig};

/// Probe the source at boot. Each attempt is bounded and uses no heap or locks.
pub(crate) use self::x86_64::entropy;

#[cfg(not(feature = "qemu-test"))]
pub(crate) use self::x86_64::halt_forever;
/// A reboot or halt masks local IRQs and never returns. Neither takes locks
/// nor allocates.
pub(crate) use self::x86_64::reboot;

/// Test images use these fixtures from task context. Their exit path and
/// deliberate traps obey the same entry rules as normal images.
#[cfg(feature = "qemu-test")]
pub(crate) use self::x86_64::testing;

/// Common classes for faults taken during user execution.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FaultClass {
    MemoryAccess,
    Protection,
    InvalidInstruction,
    UnavailableExecutionState,
    Arithmetic,
    Debug,
    Alignment,
}
