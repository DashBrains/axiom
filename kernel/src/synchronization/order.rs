//! The lock order (A6).

/// Makes [`LockName`] with a rank for each name, so none can be without one.
macro_rules! lock_order {
    ($($(#[doc = $doc:literal])+ $(#[cfg($condition:meta)])? $name:ident: $rank:literal,)+) => {
        /// Every lock of the kernel.
        #[derive(Clone, Copy, Debug)]
        pub(crate) enum LockName {
            $($(#[doc = $doc])+ $(#[cfg($condition)])? $name,)+
        }

        #[cfg(debug_assertions)]
        impl LockName {
            pub(super) const ALL: &[Self] = &[$($(#[cfg($condition)])? Self::$name,)+];

            pub(super) const fn rank(self) -> u8 {
                match self {
                    $($(#[cfg($condition)])? Self::$name => $rank,)+
                }
            }
        }
    };
}

// The rank of each lock is ten times that of ADR 0062.
// A CPU takes locks by increasing rank. A6 allows another object
// owner of the same class while the CPU holds OBJECTS.
lock_order! {
    /// `process::services::RUNNING`
    Services: 10,
    /// `objects::OBJECTS`, the kernel lock
    Objects: 20,
    /// One process's local state.
    #[cfg(debug_assertions)]
    Process: 21,
    /// One address space's local state.
    #[cfg(debug_assertions)]
    Space: 22,
    /// Both ends of a native channel.
    #[cfg(debug_assertions)]
    Pair: 23,
    /// A wait set and its ready entries.
    #[cfg(debug_assertions)]
    Set: 24,
    /// `devices::registry::PCI`
    Pci: 30,
    /// `devices::net::NET`
    Net: 40,
    /// `memory::MEMORY`
    Memory: 50,
    /// `memory::heap::ALLOCATOR`
    Heap: 60,
    /// `scheduler::SCHEDULER`
    Scheduler: 70,
    /// `process::usermode::KERNEL_STACKS_USED`
    KernelStacks: 70,
    /// `objects::reaper::WORK`, `objects::wait_set::CLOSED`, and `objects::fault_port::WORK`
    Reaper: 70,
    /// A lock that only test kernels have
    #[cfg(feature = "qemu-test")]
    Test: 70,
    /// `console::input::CLAIMS`, whose holder is the consumer of the input
    Input: 80,
    /// `console::CONSOLE`
    Console: 80,
    /// The boot text of `console::framebuffer::DISPLAY`
    Screen: 80,
    /// The ring of kernel diagnostics
    ConsoleLog: 85,
    /// The source of one vector in the backend's `message_interrupts::VECTORS`. A
    /// handler can take it, and everyone else takes it with interrupts off.
    InterruptSource: 90,
    /// The COM1 receiver, including line-status reads during transmit polling.
    SerialReceiver: 90,
}

#[cfg(debug_assertions)]
impl LockName {
    pub(super) const fn is_object_owner(self) -> bool {
        matches!(self, Self::Process | Self::Space | Self::Pair | Self::Set)
    }
}
