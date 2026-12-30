//! Permanent ownership and lock-free delivery counts for message vectors.

use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use super::interrupts::{COM1_VECTOR, TIMER_VECTOR, interrupt_destination};

const FIRST: u8 = COM1_VECTOR + 1;
const LAST: u8 = TIMER_VECTOR - 1;
const SLOTS: usize = 256;

struct Slot {
    bound: AtomicBool,
    deliveries: AtomicU64,
}

impl Slot {
    const fn new() -> Self {
        Self {
            bound: AtomicBool::new(false),
            deliveries: AtomicU64::new(0),
        }
    }

    fn bind(&'static self, vector: u8, cpu: u8) -> Result<MessageInterrupt, MessageInterruptError> {
        self.bound
            .compare_exchange(false, true, Ordering::Release, Ordering::Relaxed)
            .map_err(|_| MessageInterruptError::AlreadyBound)?;

        Ok(MessageInterrupt {
            message: InterruptMessage {
                address: 0xfee0_0000 | (u64::from(cpu) << 12),
                data: u32::from(vector),
            },
            slot: self,
        })
    }
}

static VECTORS: [Slot; SLOTS] = [const { Slot::new() }; SLOTS];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MessageInterruptError {
    NotStarted,
    NoFreeVector,
    AlreadyBound,
}

#[derive(Clone, Copy)]
pub(crate) struct InterruptMessage {
    pub(crate) address: u64,
    pub(crate) data: u32,
}

/// A source keeps this vector until reboot, even after the binding is dropped.
pub(crate) struct MessageInterrupt {
    message: InterruptMessage,
    slot: &'static Slot,
}

impl MessageInterrupt {
    pub(crate) fn message(&self) -> InterruptMessage {
        self.message
    }

    pub(crate) fn deliveries(&self) -> u64 {
        self.slot.deliveries.load(Ordering::Relaxed)
    }
}

/// Binds a free device vector after interrupt takeover has finished.
pub(crate) fn message_interrupt() -> Result<MessageInterrupt, MessageInterruptError> {
    let cpu = interrupt_destination().ok_or(MessageInterruptError::NotStarted)?;

    for vector in FIRST..=LAST {
        if vector == abi::syscall::VECTOR {
            continue;
        }
        if let Some(slot) = VECTORS.get(usize::from(vector))
            && !slot.bound.load(Ordering::Relaxed)
        {
            return slot.bind(vector, cpu);
        }
    }
    Err(MessageInterruptError::NoFreeVector)
}

/// Runs in the final interrupt gate. Claims only a bound device vector.
pub(super) fn count_delivery(vector: u8) -> bool {
    let Some(slot) = VECTORS.get(usize::from(vector)) else {
        return false;
    };
    if !slot.bound.load(Ordering::Acquire) {
        return false;
    }

    slot.deliveries.fetch_add(1, Ordering::Relaxed);
    true
}

#[cfg(feature = "test-apic")]
pub(super) fn verify_before_start() {
    assert!(matches!(
        message_interrupt(),
        Err(MessageInterruptError::NotStarted)
    ));

    static SLOT: Slot = Slot::new();
    assert!(SLOT.bind(FIRST, 0x42).is_ok_and(|binding| {
        binding.message().address == 0xfee4_2000 && binding.message().data == u32::from(FIRST)
    }));
    assert!(matches!(
        SLOT.bind(FIRST, 0x42),
        Err(MessageInterruptError::AlreadyBound)
    ));
}

#[cfg(feature = "test-apic")]
pub(crate) fn verify_remaining_vectors() {
    // The two real devices have already claimed the first two vectors.
    let mut remaining = ((FIRST + 2)..=LAST).filter(|&vector| vector != abi::syscall::VECTOR);
    for expected in &mut remaining {
        assert!(message_interrupt().is_ok_and(|binding| {
            binding.message().data == u32::from(expected) && binding.deliveries() == 0
        }));
    }
    assert!(matches!(
        message_interrupt(),
        Err(MessageInterruptError::NoFreeVector)
    ));
}
