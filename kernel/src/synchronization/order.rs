//! The lock order (A6).

/// Makes [`LockName`] with a rank for each name, so none can be without one.
macro_rules! lock_order {
    ($($(#[doc = $doc:literal])+ $(#[cfg($condition:meta)])? $name:ident: $rank:literal,)+) => {
        /// Every lock of the kernel.
        #[derive(Clone, Copy, Debug)]
        pub(crate) enum LockName {
            $($(#[doc = $doc])+ $(#[cfg($condition)])? $name,)+
        }

        impl LockName {
            #[cfg(any(debug_assertions, feature = "lock-study-counters"))]
            pub(super) const ALL: &[Self] = &[$($(#[cfg($condition)])? Self::$name,)+];

            #[cfg(feature = "lock-study-counters")]
            pub(crate) const COUNT: usize = Self::ALL.len();

            #[cfg(feature = "lock-study-counters")]
            pub(crate) const fn all() -> &'static [Self] {
                Self::ALL
            }

            #[cfg(debug_assertions)]
            pub(super) const fn rank(self) -> u8 {
                match self {
                    $($(#[cfg($condition)])? Self::$name => $rank,)+
                }
            }
        }
    };
}

// The rank of each lock is ten times that of ADR 0062.
// A CPU takes a lock only if its rank is above those of all
// locks that it holds, so it holds at most one of each rank.
lock_order! {
    /// `process::services::RUNNING`
    Services: 10,
    /// `objects::OBJECTS`, the kernel lock
    Objects: 20,
    /// Per-process lock in the performance prototype.
    #[cfg(feature = "test-performance")]
    PrototypeProcess: 21,
    /// Per-space lock in the performance prototype.
    #[cfg(feature = "test-performance")]
    PrototypeSpace: 22,
    /// Per-pair lock in the performance prototype.
    #[cfg(feature = "test-performance")]
    PrototypePair: 23,
    /// Per-set lock in the performance prototype.
    #[cfg(feature = "test-performance")]
    PrototypeSet: 24,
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
