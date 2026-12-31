//! The vectors of device messages: who has each one, how many messages came, and
//! the mask of a source that a program has to acknowledge (I3, I6, ADR 0060).
//!
//! - **Vectors:** a source has one from [`message_interrupt`] on. It keeps it until the
//!   next boot, or until [`MessageInterrupt::give_back`]. The vector that has been free
//!   longest goes first, so a message that comes far too late hits a new owner last.
//! - **Counts:** a message on a vector that was used once is counted, also if nobody has
//!   the vector now. One on any other vector stops the kernel.
//! - **Masks:** the handler masks a source at the second message that nobody has
//!   acknowledged. It reads nothing from the device. The number of the acknowledged
//!   messages, the flag, and the mask word change in one hold of the lock of the source.
//! - **Signals:** after the count the handler sets the bit of the source, for threads that
//!   wait for several sources at once ([`super::interrupt_signals`]). A new count clears it.
//! - **The lock of a source** is the only one that a handler takes, so everyone else
//!   takes it with interrupts off, and nothing is taken after it.

use core::sync::atomic::{AtomicU64, Ordering};

use super::interrupts::{COM1_VECTOR, TIMER_VECTOR, interrupt_destination, is_outstanding};
use super::{disable_interrupts, enable_interrupts, interrupt_signals, interrupts_enabled};
use crate::memory::mmio::MmioRegion;
use crate::synchronization::{Lock, LockName};

const FIRST: u8 = COM1_VECTOR + 1;
/// Devices get this vector last.
pub(super) const LAST: u8 = TIMER_VECTOR - 1;
const SLOTS: usize = 256;
/// Messages without an acknowledgment at which the handler masks a source.
const STORM: u64 = 2;

struct Slot {
    source: Lock<Source>,
    /// Messages since the vector was bound or its source opened. It changes only in a
    /// hold of `source`. The scheduler reads it without one.
    deliveries: AtomicU64,
}

/// What the handler and the calls share about one vector.
struct Source {
    owner: Owner,
    acknowledged: u64,
    is_masked: bool,
    /// Without one the handler only counts.
    mask: Option<EntryMask>,
}

#[derive(Clone, Copy)]
enum Owner {
    /// Free since this place in the order of the vectors that came back.
    Nobody {
        since: u64,
    },
    Device,
}

/// The place of a vector that nobody has had yet.
const NEVER_USED: u64 = 0;
/// The place of the next vector that comes back.
static NEXT_PLACE: AtomicU64 = AtomicU64::new(NEVER_USED + 1);

/// The register with the mask of one source. The device answers to it while the source
/// has this. Nobody else writes it.
pub(crate) struct EntryMask {
    pub(crate) register: MmioRegion,
    pub(crate) offset: usize,
    /// The whole values of the register in both states.
    pub(crate) masked: u32,
    pub(crate) unmasked: u32,
}

impl EntryMask {
    /// The write is not read back, so a few messages can still be on their way.
    fn mask(&self) {
        self.register.write32(self.offset, self.masked);
    }

    fn unmask(&self) {
        self.register.write32(self.offset, self.unmasked);
    }
}

impl Slot {
    const fn new() -> Self {
        Self {
            source: Lock::new(
                LockName::InterruptSource,
                Source {
                    owner: Owner::Nobody { since: NEVER_USED },
                    acknowledged: 0,
                    is_masked: false,
                    mask: None,
                },
            ),
            deliveries: AtomicU64::new(0),
        }
    }

    /// Runs `f` on the source with interrupts off, so no handler of this CPU comes in
    /// between.
    fn hold<R>(&self, f: impl FnOnce(&mut Source) -> R) -> R {
        let had_interrupts = interrupts_enabled();
        disable_interrupts();
        let result = f(&mut self.source.lock());
        if had_interrupts {
            enable_interrupts();
        }
        result
    }

    fn free_since(&self) -> Option<u64> {
        self.hold(|source| match source.owner {
            Owner::Nobody { since } => Some(since),
            Owner::Device => None,
        })
    }

    /// Takes the vector if it is still free since `place`.
    fn take(&self, place: u64) -> bool {
        self.hold(|source| {
            if !matches!(source.owner, Owner::Nobody { since } if since == place) {
                return false;
            }

            source.owner = Owner::Device;
            self.begin(source, None);
            true
        })
    }

    /// Starts counting at 0, for a source with the mask `mask`.
    fn begin(&self, source: &mut Source, mask: Option<EntryMask>) {
        source.acknowledged = 0;
        source.is_masked = false;
        source.mask = mask;
        self.deliveries.store(0, Ordering::Release);
    }
}

static VECTORS: [Slot; SLOTS] = [const { Slot::new() }; SLOTS];

fn slot(vector: u8) -> &'static Slot {
    let Some(slot) = VECTORS.get(usize::from(vector)) else {
        panic!("a vector has 8 bits");
    };
    slot
}

/// The vectors for devices.
fn usable() -> impl Iterator<Item = u8> {
    (FIRST..=LAST).filter(|&vector| vector != abi::syscall::VECTOR)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MessageInterruptError {
    NotStarted,
    NoFreeVector,
}

#[derive(Clone, Copy)]
pub(crate) struct InterruptMessage {
    pub(crate) address: u64,
    pub(crate) data: u32,
}

impl InterruptMessage {
    fn new(vector: u8, cpu: u8) -> Self {
        Self {
            address: 0xfee0_0000 | (u64::from(cpu) << 12),
            data: u32::from(vector),
        }
    }
}

/// A vector that belongs to a device. Dropping this leaves the vector reserved until
/// reboot, so a message that is on its way stays valid.
pub(crate) struct MessageInterrupt {
    message: InterruptMessage,
    source: InterruptSource,
    /// The place that the vector had when it was free.
    place: u64,
}

impl MessageInterrupt {
    pub(crate) fn message(&self) -> InterruptMessage {
        self.message
    }

    pub(crate) fn source(&self) -> InterruptSource {
        self.source
    }

    pub(crate) fn deliveries(&self) -> u64 {
        self.source.deliveries()
    }

    /// Makes the vector free for another device. The caller has stopped this one, and
    /// everything that it sent is in memory. The CPU that the messages name can still have
    /// one of them to take, so that CPU makes the call and looks.
    ///
    /// # Errors
    ///
    /// The vector, if a message of it is pending or in service. The caller tries again
    /// after that CPU had interrupts on.
    pub(crate) fn give_back(self) -> Result<(), Self> {
        if is_outstanding(self.source.0) {
            return Err(self);
        }

        let since = NEXT_PLACE.fetch_add(1, Ordering::Relaxed);
        self.free(since);
        Ok(())
    }

    /// Gives back a vector that no device could use, as if it had never been taken. Its
    /// message was in no entry, or in one that the device had masked before.
    pub(crate) fn undo(self) {
        let place = self.place;
        self.free(place);
    }

    fn free(self, since: u64) {
        slot(self.source.0).hold(|source| {
            source.owner = Owner::Nobody { since };
            source.mask = None;
        });
    }
}

/// Names the source behind a vector. It is no owner: only what the registry knows says
/// whether the vector is still that of the same device.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct InterruptSource(u8);

impl InterruptSource {
    /// How many sources there can be. [`Self::index`] is below this.
    pub(crate) const COUNT: usize = SLOTS;

    pub(crate) const SERIAL: Self = Self(COM1_VECTOR);

    /// Starts a new count for the serial receiver. Its handler cannot run
    /// meanwhile, and the source never has a mask word.
    pub(super) fn open_serial() {
        debug_assert!(!interrupts_enabled());
        let slot = slot(COM1_VECTOR);
        slot.hold(|source| {
            slot.begin(source, None);
            interrupt_signals::clear(Self::SERIAL);
        });
    }

    /// Counts a serial receive edge or bytes already waiting at the handoff.
    /// Only the boot CPU writes the count, with interrupts masked.
    pub(super) fn serial_delivery() {
        debug_assert!(!interrupts_enabled());
        let deliveries = &slot(COM1_VECTOR).deliveries;
        let count = deliveries.load(Ordering::Relaxed).saturating_add(1);
        deliveries.store(count, Ordering::Release);
        interrupt_signals::raise(Self::SERIAL);
    }

    pub(crate) fn index(self) -> usize {
        self.0.into()
    }

    pub(super) fn at(index: usize) -> Option<Self> {
        u8::try_from(index).ok().map(Self)
    }

    /// The number of messages, if it is above the last acknowledgment.
    pub(crate) fn unacknowledged(self) -> Option<u64> {
        let slot = slot(self.0);
        slot.hold(|source| {
            let deliveries = slot.deliveries.load(Ordering::Relaxed);
            (deliveries > source.acknowledged).then_some(deliveries)
        })
    }

    /// Messages since the source was opened. This takes no lock.
    pub(crate) fn deliveries(self) -> u64 {
        slot(self.0).deliveries.load(Ordering::Acquire)
    }

    /// Starts a new count at 0 for one user of the source, and lets it deliver.
    pub(crate) fn open(self, mask: EntryMask) {
        let slot = slot(self.0);
        slot.hold(|source| {
            // A message can come from here on. Its handler waits for this lock, so it counts
            // after the new start.
            mask.unmask();
            slot.begin(source, Some(mask));
            interrupt_signals::clear(self);
        });
    }

    /// Acknowledges the first `seen` messages. If these are all, a masked source delivers
    /// again. Returns the number of messages.
    pub(crate) fn acknowledge(self, seen: u64) -> u64 {
        let slot = slot(self.0);
        slot.hold(|source| {
            let deliveries = slot.deliveries.load(Ordering::Relaxed);
            source.acknowledged = source.acknowledged.max(seen);
            if source.is_masked
                && seen == deliveries
                && let Some(mask) = &source.mask
            {
                source.is_masked = false;
                #[cfg(feature = "device-hooks")]
                crate::devices::reset::hooks::in_unmask(self);
                mask.unmask();
            }
            deliveries
        })
    }

    /// Masks the source because its user has gone. It delivers again after [`Self::open`].
    pub(crate) fn close(self) {
        slot(self.0).hold(|source| {
            if let Some(mask) = &source.mask {
                mask.mask();
                source.is_masked = true;
            }
        });
    }

    /// Masks the source for the last time, because the device stops answering soon. From
    /// here on the handler only counts.
    pub(crate) fn silence(self) {
        slot(self.0).hold(|source| {
            if let Some(mask) = source.mask.take() {
                mask.mask();
            }
        });
    }

    /// Whether the handler takes the source for masked.
    #[cfg(any(
        feature = "test-udev-blk",
        feature = "test-udev-negative",
        feature = "test-udev-set"
    ))]
    pub(crate) fn is_masked(self) -> bool {
        slot(self.0).hold(|source| source.is_masked)
    }

    #[cfg(any(feature = "device-hooks", feature = "test-smp-ipc"))]
    pub(super) const fn vector(self) -> u8 {
        self.0
    }
}

/// Binds the device vector that has been free longest, after interrupt takeover has
/// finished.
pub(crate) fn message_interrupt() -> Result<MessageInterrupt, MessageInterruptError> {
    let cpu = interrupt_destination().ok_or(MessageInterruptError::NotStarted)?;

    loop {
        let (place, vector) = usable()
            .filter_map(|vector| Some((slot(vector).free_since()?, vector)))
            .min()
            .ok_or(MessageInterruptError::NoFreeVector)?;
        // Another CPU can have taken it meanwhile.
        if slot(vector).take(place) {
            return Ok(MessageInterrupt {
                message: InterruptMessage::new(vector, cpu),
                source: InterruptSource(vector),
                place,
            });
        }
    }
}

/// Counts one message, masks its source at the second one without an acknowledgment, and
/// then sets the bit of the source. Runs in the final interrupt gate. Returns whether a
/// device has ever had the vector.
pub(super) fn deliver(vector: u8) -> bool {
    let slot = slot(vector);
    let mut source = slot.source.lock();
    if matches!(source.owner, Owner::Nobody { since: NEVER_USED }) {
        return false;
    }

    let deliveries = slot.deliveries.load(Ordering::Relaxed) + 1;
    slot.deliveries.store(deliveries, Ordering::Release);
    if !source.is_masked
        && deliveries.saturating_sub(source.acknowledged) >= STORM
        && let Some(mask) = &source.mask
    {
        mask.mask();
        source.is_masked = true;
    }
    interrupt_signals::raise(InterruptSource(vector));
    true
}

/// How many vectors belong to a device (test kernels).
#[cfg(any(
    feature = "test-udev-blk",
    feature = "test-udev-driver",
    feature = "test-udev-negative",
    feature = "test-udev-set"
))]
pub(crate) fn bound_vectors() -> usize {
    usable()
        .filter(|&vector| slot(vector).free_since().is_none())
        .count()
}

#[cfg(feature = "test-apic")]
pub(super) fn verify_before_start() {
    assert!(matches!(
        message_interrupt(),
        Err(MessageInterruptError::NotStarted)
    ));

    let message = InterruptMessage::new(FIRST, 0x42);
    assert_eq!(
        (message.address, message.data),
        (0xfee4_2000, u32::from(FIRST))
    );
    static SLOT: Slot = Slot::new();
    assert!(SLOT.take(NEVER_USED));
    assert!(!SLOT.take(NEVER_USED), "a vector has two owners");
}

#[cfg(feature = "test-apic")]
pub(crate) fn verify_remaining_vectors() {
    // The two real devices have already claimed the first two vectors.
    let mut bindings = alloc::vec::Vec::new();
    for expected in usable().skip(2) {
        let Ok(binding) = message_interrupt() else {
            panic!("vector {expected} is not free");
        };
        assert_eq!(binding.message().data, u32::from(expected));
        assert_eq!(binding.deliveries(), 0);
        bindings.push(binding);
    }
    assert!(matches!(
        message_interrupt(),
        Err(MessageInterruptError::NoFreeVector)
    ));

    // Two come back, and are given out again in the same order.
    let mut returned = [0; 2];
    for (index, vector) in returned.iter_mut().enumerate() {
        let binding = bindings.swap_remove(5 - index);
        *vector = binding.message().data;
        assert!(binding.give_back().is_ok(), "no message is on its way");
    }
    let again = returned.map(|_| message_interrupt().map(|binding| binding.message().data));
    assert_eq!(again, returned.map(Ok));
}
