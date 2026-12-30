//! The lock order (A6).

/// Every lock of the kernel.
#[derive(Clone, Copy, Debug)]
pub(crate) enum LockName {
    /// `process::services::RUNNING`
    Services,
    /// `objects::OBJECTS`, the kernel lock
    Objects,
    /// `devices::registry::PCI`
    Pci,
    /// `devices::net::NET`
    Net,
    /// `filesystem::FS`
    FileSystem,
    /// `devices::block::BLOCK`
    Block,
    /// `memory::MEMORY`
    Memory,
    /// `memory::heap::ALLOCATOR`
    Heap,
    /// `scheduler::SCHEDULER`
    Scheduler,
    /// `process::usermode::KERNEL_STACKS_USED`
    KernelStacks,
    /// `objects::reaper::WORK`
    Reaper,
    /// A lock that only test kernels have
    #[cfg(feature = "qemu-test")]
    Test,
    /// `console::CONSOLE`
    Console,
    /// The boot text of `console::framebuffer::DISPLAY`
    Screen,
}

/// The rank of each lock: ten times that of ADR 0062, where 41 and 42 are its
/// ranks 4a and 4b. A CPU takes a lock only if its rank is above those of all
/// locks that it holds, so it holds at most one of each rank.
#[cfg(debug_assertions)]
pub(super) const ORDER: &[(LockName, u8)] = &[
    (LockName::Services, 10),
    (LockName::Objects, 20),
    (LockName::Pci, 30),
    (LockName::Net, 40),
    (LockName::FileSystem, 41),
    (LockName::Block, 42),
    (LockName::Memory, 50),
    (LockName::Heap, 60),
    (LockName::Scheduler, 70),
    (LockName::KernelStacks, 70),
    (LockName::Reaper, 70),
    #[cfg(feature = "qemu-test")]
    (LockName::Test, 70),
    (LockName::Console, 80),
    (LockName::Screen, 80),
];
