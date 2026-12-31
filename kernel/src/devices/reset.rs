//! The function-level reset of an assigned device, and the fence after it. The
//! steps of the reset are in `pci::Reset`. This module gives them the clock and
//! knows when the next one is due. The registry owns the reset and calls it
//! under its lock.

use pci::{Address, ConfigSpace, Progress, Reset, ResetError, Survey};

use crate::arch::{self, ConfigAccess};
use crate::scheduler::clock;

const _: () = assert!(
    arch::TICK_HZ == pci::TICKS_PER_SECOND,
    "the reset counts its times in ticks"
);

/// The resets of one device, one after another.
pub(super) struct DeviceReset {
    address: Address,
    steps: Reset,
    /// The tick count from which the next step makes sense.
    due: u64,
    phase: Phase,
}

#[derive(Clone, Copy)]
enum Phase {
    Reset,
    /// The reset is confirmed. Its own step, because everything that the device
    /// has written before is in memory only after it.
    Fence,
    Over(Result<(), ResetError>),
}

impl DeviceReset {
    /// `None` if the function has no reset that the kernel can confirm.
    pub(super) fn new(survey: &Survey) -> Option<Self> {
        Some(Self {
            address: survey.function.address,
            steps: Reset::new(survey)?,
            due: 0,
            phase: Phase::Reset,
        })
    }

    /// Lets another reset begin. The one before must be over, so that no two of
    /// them share the time in which the device is left alone.
    pub(super) fn restart(&mut self) {
        assert!(
            self.end().is_some(),
            "a reset starts inside another one (D10)"
        );
        self.steps.restart();
        self.due = 0;
        self.phase = Phase::Reset;
    }

    /// Whether nobody else may touch the device now. A device whose reset has not
    /// begun is not one of these.
    pub(super) const fn needs_silence(&self) -> bool {
        self.steps.needs_silence()
    }

    pub(super) const fn starts_reset(&self) -> bool {
        matches!(self.phase, Phase::Reset) && self.steps.starts_reset()
    }

    /// Whether a step has something to do now. If not, the CPU can sleep until
    /// the next tick.
    pub(super) fn is_due(&self) -> bool {
        #[cfg(feature = "device-hooks")]
        if hooks::HOLD.load(core::sync::atomic::Ordering::Relaxed) {
            return false;
        }

        self.end().is_none() && clock::ticks() >= self.due
    }

    /// The next tick that can advance this reset.
    pub(super) const fn due(&self) -> u64 {
        self.due
    }

    /// How the reset has ended, if it has.
    pub(super) const fn end(&self) -> Option<Result<(), ResetError>> {
        match self.phase {
            Phase::Reset | Phase::Fence => None,
            Phase::Over(result) => Some(result),
        }
    }

    /// Does one short step and never waits. Nothing changes after the end.
    pub(super) fn step(&mut self, config: &mut ConfigAccess) -> Progress {
        #[cfg(feature = "device-hooks")]
        let config = &mut hooks::Config::new(config);

        self.phase = match self.phase {
            Phase::Reset => match self.reset(config) {
                Progress::Confirmed => Phase::Fence,
                Progress::Failed(error) => Phase::Over(Err(error)),
                progress @ (Progress::Working | Progress::Waiting) => return progress,
            },
            Phase::Fence => {
                fence(config, self.address);
                Phase::Over(Ok(()))
            }
            Phase::Over(result) => Phase::Over(result),
        };

        match self.phase {
            Phase::Reset | Phase::Fence => Progress::Working,
            Phase::Over(Ok(())) => Progress::Confirmed,
            Phase::Over(Err(error)) => Progress::Failed(error),
        }
    }

    fn reset(&mut self, config: &mut impl ConfigSpace) -> Progress {
        #[cfg(feature = "device-hooks")]
        let progress = self.steps.step(config, hooks::clock);
        #[cfg(not(feature = "device-hooks"))]
        let progress = self.steps.step(config, clock::ticks);

        if progress == Progress::Waiting {
            self.due = clock::ticks() + 1;
        }
        progress
    }
}

/// Reads configuration space once more. When the answer arrives, every earlier
/// write of the device is in memory.
fn fence(config: &mut impl ConfigSpace, address: Address) {
    pci::command(config, address);
    #[cfg(feature = "device-hooks")]
    hooks::note(hooks::Event::Fenced);
}

/// What the tests let a device do wrong in its reset.
#[cfg(feature = "device-hooks")]
pub(crate) mod hooks {
    use core::ops::Range;
    use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

    use object_arena::ObjectId;
    use pci::{ConfigRead, ConfigSpace, MsixTable, Register};

    use crate::arch::paging::UserAddress;
    use crate::arch::{self, ConfigAccess, InterruptSource};
    use crate::memory;
    use crate::memory::frame::FRAME_SIZE;
    use crate::memory::mmio::MMIO_PAGES;
    use crate::objects::ObjectArena;
    use crate::process;
    use crate::scheduler::clock;

    const BAR0: u8 = 0x10;
    const CAP_EXPRESS: u8 = 0x10;
    const CAP_MSIX: u8 = 0x11;
    /// Bits of the registers that hold the MSI-X control word and the status
    /// word of the PCI Express capability.
    const MSIX_ENABLE: u32 = 1 << 31;
    const TRANSACTIONS_PENDING: u32 = 1 << 21;
    /// Bit of the control word of that capability that starts a reset.
    const START_RESET: u16 = 1 << 15;

    /// The kernel thread does no step, so a device stays where it is.
    pub(crate) static HOLD: AtomicBool = AtomicBool::new(false);
    /// Every device looks as if MSI-X stayed on through its reset. The device
    /// itself is reset and loses its BARs.
    pub(crate) static HIDE_CONFIRMATION: AtomicBool = AtomicBool::new(false);
    /// Every device looks as if its transactions never end, and the limit for
    /// that never comes. So a reset stays in this wait for as long as a test
    /// needs, and looks at the device again at each tick.
    pub(crate) static KEEP_PENDING: AtomicBool = AtomicBool::new(false);
    /// Every device looks as if it did not take one part of what `device_start` writes:
    /// the answers to its addresses, its messages, or bus mastering.
    pub(crate) static REFUSE_START: AtomicBool = AtomicBool::new(false);
    pub(crate) static REFUSE_MESSAGES: AtomicBool = AtomicBool::new(false);
    pub(crate) static REFUSE_BUS_MASTER: AtomicBool = AtomicBool::new(false);
    /// Every MSI-X table looks as if it did not keep the message that
    /// `interrupt_create` writes.
    pub(crate) static REFUSE_ENTRY: AtomicBool = AtomicBool::new(false);
    /// The next MSI-X tables that the kernel maps look as if they lay in RAM, or as if they
    /// did not fit its window for device memory.
    pub(crate) static TABLE_IN_RAM: AtomicBool = AtomicBool::new(false);
    pub(crate) static TABLE_TOO_LONG: AtomicBool = AtomicBool::new(false);
    /// Two messages come in the middle of the next unmask of a source.
    pub(crate) static INTO_UNMASK: AtomicBool = AtomicBool::new(false);
    /// A message of the next vector that comes back is still pending then.
    pub(crate) static BEFORE_RELEASE: AtomicBool = AtomicBool::new(false);
    /// The CPU looks as if it had no physical address at all, for `device_memory`.
    pub(crate) static NO_ADDRESSES: AtomicBool = AtomicBool::new(false);
    /// Counts looks at published device states.
    pub(crate) static LOOKS: AtomicU64 = AtomicU64::new(0);
    /// Each group of a change to an address space is one page, and each turn of the kernel
    /// thread releases one pin.
    pub(crate) static SMALL_GROUPS: AtomicBool = AtomicBool::new(false);
    /// Counts the steps of all resets.
    pub(crate) static STEPS: AtomicU64 = AtomicU64::new(0);
    /// Counts the writes that start a reset.
    pub(crate) static STARTS: AtomicU64 = AtomicU64::new(0);

    /// A system call stays between its entry and the hold that starts a device,
    /// so that a test can end the process in between.
    pub(crate) static HOLD_START: AtomicBool = AtomicBool::new(false);
    /// Counts the calls that stay there.
    pub(crate) static HELD_STARTS: AtomicU64 = AtomicU64::new(0);

    /// Called by `device_start` before its hold, with no lock held.
    pub(crate) fn before_start() {
        if !HOLD_START.load(Ordering::Relaxed) {
            return;
        }

        HELD_STARTS.fetch_add(1, Ordering::Relaxed);
        while HOLD_START.load(Ordering::Relaxed) {
            crate::scheduler::yield_now();
        }
    }

    /// What the kernel has done to a device, in the order of its end.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    #[repr(u8)]
    pub(crate) enum Event {
        /// Bus mastering and messages are off, and nobody can use the device.
        Closed = 1,
        /// No page of the driver shows its registers.
        Withdrawn,
        /// The reset has begun.
        Started,
        /// Its BARs are written for the first time after the start.
        Restored,
        Fenced,
        /// The device has left the assignment.
        Released,
        /// All its vectors are free. A device that had none does not get here.
        Returned,
        /// A message of one of its vectors is still to be taken, so it keeps them for now.
        Kept,
        /// The last of its pins leaves the device. One that had none does not get here.
        Unpinned,
    }

    /// The last 16 events of all devices, 4 bits each and the newest one lowest.
    static EVENTS: AtomicU64 = AtomicU64::new(0);

    /// The page-table root and the address of the range that a case watches, and the
    /// process that has it.
    static WATCHED: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];
    /// How many of its pages a live thread could reach before the last step of a reset.
    static REACHABLE: AtomicU64 = AtomicU64::new(0);
    /// The same, when the last reset began.
    static LEFT: AtomicU64 = AtomicU64::new(NOT_STARTED);
    const NOT_STARTED: u64 = u64::MAX;
    /// Pages of the range.
    pub(crate) const WATCHED_PAGES: u64 = 4;

    /// Looks at the pages from `start` of `process` when the next reset begins.
    pub(crate) fn watch(process: ObjectId, start: UserAddress) {
        let process = u64::from(process.to_raw());
        for (word, value) in WATCHED.iter().zip([start.root, start.virt, process]) {
            word.store(value, Ordering::Relaxed);
        }
        LEFT.store(NOT_STARTED, Ordering::Relaxed);
    }

    /// How many of the watched pages a live thread could reach when a reset began.
    /// `None` if none has begun.
    pub(crate) fn left_at_start() -> Option<u64> {
        let left = LEFT.load(Ordering::Relaxed);
        (left != NOT_STARTED).then_some(left)
    }

    /// How many of the watched pages are mapped, as the page tables say.
    pub(crate) fn watched_entries() -> u64 {
        let [root, start, _] = WATCHED.each_ref().map(|word| word.load(Ordering::Relaxed));
        let mut entries = 0;
        for page in 0..WATCHED_PAGES {
            let virt = start + page * abi::user::PAGE_SIZE;
            let entry = memory::user_entry_bits(UserAddress { root, virt });
            entries += u64::from(entry.is_some());
        }
        entries
    }

    /// Called before each step of a reset, by the kernel thread, which does not give
    /// up the CPU in between. The page tables of a process without a live thread say
    /// nothing. They can be there still, or be gone.
    pub(crate) fn look(arena: &ObjectArena) {
        let [.., process] = &WATCHED;
        let process = u32::try_from(process.load(Ordering::Relaxed)).unwrap_or(u32::MAX);
        let is_live = !process::live_threads(arena, ObjectId::from_raw(process)).is_empty();
        let entries = if is_live { watched_entries() } else { 0 };
        REACHABLE.store(entries, Ordering::Relaxed);
    }

    pub(crate) fn note(event: Event) {
        if event == Event::Started {
            LEFT.store(REACHABLE.load(Ordering::Relaxed), Ordering::Relaxed);
        }
        let events = EVENTS.load(Ordering::Relaxed);
        EVENTS.store(events << 4 | event as u64, Ordering::Relaxed);
    }

    /// Takes the events since the last call.
    pub(crate) fn take_events() -> u64 {
        EVENTS.swap(0, Ordering::Relaxed)
    }

    /// The clock of the resets.
    pub(super) fn clock() -> u64 {
        if KEEP_PENDING.load(Ordering::Relaxed) {
            0
        } else {
            clock::ticks()
        }
    }

    /// Configuration space for `device_start`.
    pub(in crate::devices) struct Answers<'a>(pub(in crate::devices) &'a mut ConfigAccess);

    impl ConfigRead for Answers<'_> {
        fn read32(&mut self, register: Register) -> u32 {
            const COMMAND: u8 = 0x04;
            let mut value = self.0.read32(register);
            if register.offset == COMMAND && REFUSE_START.load(Ordering::Relaxed) {
                value &= !u32::from(pci::COMMAND_MEMORY);
            }
            if register.offset == COMMAND && REFUSE_BUS_MASTER.load(Ordering::Relaxed) {
                value &= !u32::from(pci::COMMAND_BUS_MASTER);
            }
            if REFUSE_MESSAGES.load(Ordering::Relaxed)
                && is_in_capability(self.0, register, (CAP_MSIX, 0))
            {
                value &= !MSIX_ENABLE;
            }
            value
        }
    }

    impl ConfigSpace for Answers<'_> {
        fn write32(&mut self, register: Register, value: u32) {
            self.0.write32(register, value);
        }

        fn write16(&mut self, register: Register, value: u16) {
            self.0.write16(register, value);
        }
    }

    /// The MSI-X table for `interrupt_create`.
    pub(in crate::devices) struct Entries<'a, T>(pub(in crate::devices) &'a mut T);

    impl<T: MsixTable> MsixTable for Entries<'_, T> {
        fn read32(&mut self, offset: usize) -> u32 {
            const DATA: usize = 8;
            let value = self.0.read32(offset);
            if offset % 16 == DATA && REFUSE_ENTRY.load(Ordering::Relaxed) {
                return !value;
            }
            value
        }

        fn write32(&mut self, offset: usize, value: u32) {
            self.0.write32(offset, value);
        }
    }

    /// Where the pages of a table are, for the first mapping of them.
    pub(in crate::devices) fn table_pages(pages: Range<u64>) -> Range<u64> {
        const RAM: u64 = 0x10_0000;
        const FAR_ABOVE_RAM: u64 = 1 << 40;
        if TABLE_IN_RAM.load(Ordering::Relaxed) {
            return RAM..RAM + FRAME_SIZE;
        }
        if TABLE_TOO_LONG.load(Ordering::Relaxed) {
            return FAR_ABOVE_RAM..FAR_ABOVE_RAM + MMIO_PAGES * FRAME_SIZE;
        }
        pages
    }

    /// Called between the flag and the mask word of an unmask.
    pub(crate) fn in_unmask(source: InterruptSource) {
        if INTO_UNMASK.swap(false, Ordering::Relaxed) {
            arch::testing::send_message(source);
            arch::testing::send_message(source);
        }
    }

    /// Keeps interrupts off while a vector is about to come back with a message pending.
    pub(in crate::devices) struct LateMessage(());

    impl LateMessage {
        pub(in crate::devices) fn before_release(source: InterruptSource) -> Option<Self> {
            BEFORE_RELEASE.swap(false, Ordering::Relaxed).then(|| {
                arch::disable_interrupts();
                arch::testing::send_message(source);
                Self(())
            })
        }
    }

    impl Drop for LateMessage {
        fn drop(&mut self) {
            arch::enable_interrupts();
        }
    }

    fn is_in_capability(
        config: &mut ConfigAccess,
        register: Register,
        (id, offset): (u8, u8),
    ) -> bool {
        let mut list = [pci::Capability { id: 0, offset: 0 }; pci::MAX_CAPABILITIES];
        let count = pci::capabilities(config, register.address, &mut list);
        list.iter()
            .take(count)
            .any(|found| found.id == id && found.offset + offset == register.offset)
    }

    /// Configuration space for one step.
    pub(super) struct Config<'a>(&'a mut ConfigAccess);

    impl<'a> Config<'a> {
        pub(super) fn new(config: &'a mut ConfigAccess) -> Self {
            #[cfg(debug_assertions)]
            assert!(
                !crate::objects::is_held_here(),
                "a step of a reset under OBJECTS (D10)"
            );
            STEPS.fetch_add(1, Ordering::Relaxed);
            Self(config)
        }
    }

    impl ConfigRead for Config<'_> {
        fn read32(&mut self, register: Register) -> u32 {
            let mut value = self.0.read32(register);
            if HIDE_CONFIRMATION.load(Ordering::Relaxed)
                && is_in_capability(self.0, register, (CAP_MSIX, 0))
            {
                value |= MSIX_ENABLE;
            }
            if KEEP_PENDING.load(Ordering::Relaxed)
                && is_in_capability(self.0, register, (CAP_EXPRESS, 8))
            {
                value |= TRANSACTIONS_PENDING;
            }
            value
        }
    }

    impl ConfigSpace for Config<'_> {
        fn write32(&mut self, register: Register, value: u32) {
            let was_started = EVENTS.load(Ordering::Relaxed) & 0xf == Event::Started as u64;
            if was_started && register.offset == BAR0 {
                note(Event::Restored);
            }
            self.0.write32(register, value);
        }

        fn write16(&mut self, register: Register, value: u16) {
            if value & START_RESET != 0 && is_in_capability(self.0, register, (CAP_EXPRESS, 8)) {
                assert!(
                    !super::super::registry::will_quiet_on_reboot(register.address),
                    "the reboot policy must leave the device alone before FLR"
                );
                STARTS.fetch_add(1, Ordering::Relaxed);
                note(Event::Started);
            }
            self.0.write16(register, value);
        }
    }
}
