//! Machine operations for the selected kernel target. Common code owns
//! scheduling, memory policy, and ABI validation. See ADR 0047.
//!
//! A backend exports the items below. It also calls common code at these
//! points, and nowhere else decides what the kernel does next:
//!
//! | Call | Made by | State |
//! | --- | --- | --- |
//! | `boot::kernel_main` | Boot entry, once | Before the heap exists |
//! | `memory::copy_firmware`, `memory::mmio::map` | Interrupt setup | IRQs masked, heap ready |
//! | `scheduler::clock::tick`, then `scheduler::task::wake_here` | Timer IRQ of the boot CPU | IRQs masked |
//! | `scheduler::charge_tick`, then `scheduler::preempt` | Timer IRQ that interrupted user code | IRQs masked, IRQ acknowledged |
//! | Publish console input or count and signal the serial source | Boot drain, serial IRQ, or serial return | Receiver hold with IRQs masked |
//! | Wake the kernel thread and one idle CPU | Serial IRQ, or serial return that publishes input | After releasing the receiver |
//! | `scheduler::task::wake`, then `scheduler::wake_one_cpu` | Bound device message IRQ | IRQs masked |
//! | `syscall::handle` | Native system call from user mode, once its registers are saved | IRQs enabled, on the thread's kernel stack |
//! | `process::page_fault` | Page fault taken in user mode | IRQs enabled, on the thread's kernel stack |
//! | `objects::fault_port::report`, `report_syscall`, `report_start` | A user fault, a foreign system call, or a foreign thread's first turn | IRQs enabled, on the thread's kernel stack |
//! | `process::contain_fault` | A return to user mode that the CPU refuses | IRQs enabled, no lock held |
//! | `scheduler::begin_first_turn` | First code of a new thread, on its stack | IRQs masked, no lock held |
//! | `scheduler::stop_if_marked` | Every entry to user mode, also the first one, directly before it, and a refused one | IRQs masked, no lock held |
//! | `serial::write_breakpoint` | Returning x86-64 kernel breakpoint | Outside rank-9 source holds |
//! | `console::force_write_fmt`, or a panic | Other faults taken in the kernel | Any |
//!
//! The initial ARM64 kernel uses only emergency serial, exception and test
//! exit support. Its entry bypasses common boot until it can supply the memory
//! map and mappings required by ADR 0047.

#[cfg(target_arch = "x86_64")]
use alloc::vec::Vec;
#[cfg(target_arch = "x86_64")]
use core::ops::Range;

#[cfg(target_arch = "aarch64")]
mod aarch64;
#[cfg(target_arch = "aarch64")]
use self::aarch64 as machine;
#[cfg(target_arch = "aarch64")]
pub(crate) use self::machine::force_write_fmt;
pub(crate) use self::machine::stop_for_panic;
#[cfg(target_arch = "x86_64")]
pub(crate) use crate::console::force_write_fmt;

#[cfg(target_arch = "x86_64")]
mod x86_64;
#[cfg(target_arch = "x86_64")]
use self::x86_64 as machine;

#[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
compile_error!("the kernel has no architecture backend for this target");

/// The boot adapter supplies a read-only, kernel-lifetime region map.
/// Reading it needs no allocation or locks.
#[cfg(target_arch = "x86_64")]
pub(crate) use self::machine::boot::RegionMap;

/// Boot calls this once, before the heap. It masks IRQs, sets up privileged
/// execution, write protection and memory types, and leaves IRQs masked.
#[cfg(target_arch = "x86_64")]
pub(crate) use self::machine::init;

/// The index of the running CPU, which is right until the thread gives up the CPU. It
/// takes no lock and is right in every handler. Before `init` it is the boot CPU.
#[cfg(target_arch = "x86_64")]
pub(crate) use self::machine::cpu_index;
#[cfg(target_arch = "x86_64")]
pub(crate) use self::machine::cpu_start::nudge;
#[cfg(all(target_arch = "x86_64", feature = "test-cpu-start-late"))]
pub(crate) use self::machine::cpu_start::testing::run_late as test_cpu_start_late;
#[cfg(all(target_arch = "x86_64", feature = "test-cpu-start-no-frame"))]
pub(crate) use self::machine::cpu_start::testing::run_without_frame as test_cpu_start_no_frame;
#[cfg(all(target_arch = "x86_64", feature = "test-cpu-start"))]
pub(crate) use self::machine::cpu_start::testing::{
    note_lock_wait as test_cpu_start_lock_wait, run as test_cpu_start,
};
#[cfg(target_arch = "x86_64")]
pub(crate) use self::machine::{answer_kernel_entry, confirm_kernel_entry};

/// Set and read local IRQ state. The calls take no lock, allocate nothing, and
/// do not nest as a save-and-restore pair. A caller that restores the state
/// reads it first. The scheduler and the executor start
/// enable-and-wait with IRQs masked, their wake condition checked, and no
/// lock held. A wake that is already pending still ends the wait.
pub(crate) use self::machine::disable_interrupts;
#[cfg(target_arch = "x86_64")]
pub(crate) use self::machine::{enable_interrupts, enable_interrupts_and_wait, interrupts_enabled};

/// Boot takes over interrupt routing after `init` and scheduler setup.
/// The first success starts the logical tick and enables IRQs. Later
/// calls do nothing. IRQ acknowledgement precedes any preemption.
#[cfg(target_arch = "x86_64")]
pub(crate) use self::machine::{TICK_HZ, start_interrupts};

/// A device may bind a message vector after the final IDT is ready. It keeps the vector
/// until the next boot, or until it gives it back. The backend answers then whether the
/// CPU still has a message of it to take. An `InterruptSource` counts the messages of one
/// vector. The backend masks it through its `EntryMask` if nobody acknowledges them. Its
/// operations take the lock of the source, with IRQs off, and no other one. The count is
/// read without a lock. A `SourceSet` is for a wait that watches several sources. The
/// backend has a bit for each one, which the handler sets after the count.
#[cfg(target_arch = "x86_64")]
pub(crate) use self::machine::interrupt_signals::SourceSet;
#[cfg(target_arch = "x86_64")]
pub(crate) use self::machine::message_interrupts::{
    EntryMask, InterruptMessage, InterruptSource, MessageInterrupt, MessageInterruptError,
    message_interrupt,
};

#[cfg(all(
    target_arch = "x86_64",
    any(
        feature = "test-udev-blk",
        feature = "test-udev-driver",
        feature = "test-udev-negative",
        feature = "test-udev-set"
    )
))]
pub(crate) use self::machine::message_interrupts::bound_vectors;
#[cfg(all(target_arch = "x86_64", feature = "test-apic"))]
pub(crate) use self::machine::message_interrupts::verify_remaining_vectors;

#[cfg(target_arch = "x86_64")]
pub(crate) use self::machine::without_interrupts;
/// Entry and context switch use mapped per-thread stacks. The scheduler
/// selects the entry stack and a live address space with IRQs off and no
/// locks held. `user::UserEntry` decodes and checks the record of
/// `thread_start`, and `user::THREAD_SET_POINTER` is the number of the call
/// that sets the thread pointer. Both belong to the ABI of the architecture.
#[cfg(target_arch = "x86_64")]
pub(crate) use self::machine::{
    PortRange, PortRanges, invalidate_ports, mark_ports_dirty, port_refresh_pending, ports_enabled,
    ports_need_refresh, restore_ports, set_kernel_entry_stack, switch_address_space, user,
};

/// The registers of a user thread that the kernel itself does not use, and its
/// thread pointer. The scheduler has one area for each user thread and resets
/// it before the thread starts. `set_thread_pointer` checks a value and sets it
/// for the running thread, in its area and in the CPU, with IRQs off. In a
/// switch, with IRQs off and no locks held, it saves the state of the old
/// thread unless that has ended, and loads that of the new one. The kernel
/// thread has no such state. An area allocates nothing.
#[cfg(target_arch = "x86_64")]
pub(crate) use self::machine::SaveArea;

/// Memory serializes page-table updates and supplies owned frames. Only
/// task or boot code updates mappings. `paging` also copies between kernel
/// memory and present user pages, through its mapping of physical memory. The backend keeps 4 GiB from
/// `paging::KERNEL_MANAGED_START` free for the heap, kernel stacks, device
/// registers, and DMA memory. Pointer conversion needs a validated kernel
/// mapping before dereference.
#[cfg(target_arch = "x86_64")]
pub(crate) use self::machine::{paging, pointer_at};

/// The one place for the cache maintenance that code needs. Memory calls it
/// for the frames of every page that is about to become executable, once no
/// CPU can write them through the mapping that changes, and before the
/// page-table entries allow execution. Afterward each CPU that fetches
/// from the frames sees their present bytes. It takes no lock and does not
/// give up the CPU.
#[cfg(target_arch = "x86_64")]
pub(crate) use self::machine::paging::synchronize_code;

/// Boot initializes the serial port. The console serializes ordinary writes.
/// Receive holds the source lock with local IRQs masked. Panic output takes no lock.
#[cfg(target_arch = "x86_64")]
pub(crate) use self::machine::serial;

/// Validated loader mapping handed to the console at boot.
#[cfg(target_arch = "x86_64")]
pub(crate) use self::machine::framebuffer::Framebuffer;

/// Selects the console's lock-free panic display on targets which have one.
/// The panic handler calls it once with IRQs masked, after emergency serial.
#[cfg(target_arch = "x86_64")]
pub(crate) use crate::console::framebuffer::draw_panic;

/// ARM64 currently reports panics through its emergency UART.
#[cfg(target_arch = "aarch64")]
pub(crate) fn draw_panic(_info: &core::panic::PanicInfo<'_>) {}

/// Access to PCI configuration space, through `pci::ConfigSpace`. The device
/// registry serializes it. It allocates nothing and does not run in an IRQ.
#[cfg(target_arch = "x86_64")]
pub(crate) use self::machine::pci_config::PciConfig as ConfigAccess;

/// Whether the accesses of devices see the caches of the CPU. If not, a driver
/// has to maintain them for the memory that it shares with a device.
#[cfg(target_arch = "x86_64")]
pub(crate) use self::machine::HAS_COHERENT_DEVICES;

/// What the firmware tables keep from drivers. The backend reads the tables
/// once, in `start_interrupts`, and a table that it cannot use does not stop
/// the boot.
#[cfg(target_arch = "x86_64")]
pub(crate) use self::machine::firmware_ranges;

/// The ranges of [`firmware_ranges`]. `None` stands for a table that cannot
/// be used, and nothing that depends on it is allowed.
#[cfg(target_arch = "x86_64")]
#[derive(Debug)]
pub(crate) struct FirmwareRanges {
    /// Memory-mapped configuration space and the interrupt controllers. A
    /// machine without the table for the first is ordinary and has only the
    /// second.
    pub(crate) controllers: Option<Vec<Range<u64>>>,
    /// The I/O ports that the firmware uses itself. `None` also if there is no
    /// table that names them.
    pub(crate) ports: Option<Vec<Range<u32>>>,
}

/// Clock sampling runs on the boot or test thread. It allocates nothing and
/// does not run in an IRQ.
#[cfg(target_arch = "x86_64")]
pub(crate) use self::machine::cmos;

/// Boot probes the source. Later attempts are valid only if it is present.
/// Each attempt is bounded and uses no heap or locks.
#[cfg(target_arch = "x86_64")]
pub(crate) use self::machine::entropy;

/// The panic handler stops the CPU here, in any state. The call masks IRQs,
/// never returns, takes no lock, and allocates nothing.
#[cfg(not(feature = "qemu-test"))]
pub(crate) use self::machine::halt_forever;
/// The recovery shell resets the machine, after it has turned bus mastering
/// off in every assigned device. The call masks IRQs, never returns, takes no
/// lock, and allocates nothing.
#[cfg(target_arch = "x86_64")]
pub(crate) use self::machine::reboot;

/// Test images use these fixtures from task context. The panic handler also
/// calls `exit`, in any state, so it takes no lock and allocates nothing.
#[cfg(feature = "qemu-test")]
pub(crate) use self::machine::testing;

/// Common classes for faults taken during user execution.
#[cfg(target_arch = "x86_64")]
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
