//! Hardware counter access for local timer calibration.

mod measure;

use x86_64::instructions::port::Port;

pub(crate) use self::measure::TICK_HZ;
use self::measure::{Counters, Reference};
pub(super) use self::measure::{Failure, periodic_count};
use super::local_apic::LocalApic;

const PIT_COMMAND: u16 = 0x43;
const PIT_CHANNEL_2: u16 = 0x42;
const PIT_CONTROL: u16 = 0x61;
const PIT_GATE: u8 = 1;
const SPEAKER_ENABLE: u8 = 2;
const PIT_OUTPUT: u8 = 1 << 5;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Device {
    PowerManagement(u16),
    Pit,
}

impl Device {
    fn reference(self) -> Reference {
        match self {
            Self::PowerManagement(_) => Reference::PowerManagement,
            Self::Pit => Reference::Pit,
        }
    }

    pub(super) fn calibrate(self, local: &LocalApic) -> Result<u32, Failure> {
        let mut counters = HardwareCounters {
            device: self,
            local,
        };
        measure::calibrate_with_reason(&mut counters, self.reference())
    }
}

struct HardwareCounters<'a> {
    device: Device,
    local: &'a LocalApic,
}

impl Counters for HardwareCounters<'_> {
    fn start_window(&mut self) {
        if self.device == Device::Pit {
            let quiet = pit_read(PIT_CONTROL) & !(PIT_GATE | SPEAKER_ENABLE);
            pit_write(PIT_CONTROL, quiet);
            pit_write(PIT_COMMAND, 0xb0);
            pit_write(PIT_CHANNEL_2, 0xff);
            pit_write(PIT_CHANNEL_2, 0xff);
            pit_write(PIT_CONTROL, quiet | PIT_GATE);
        }
        self.local.start_window();
    }

    fn reference(&mut self) -> u32 {
        match self.device {
            Device::PowerManagement(port) => read_pm(port),
            Device::Pit => {
                pit_write(PIT_COMMAND, 0x80);
                let low = pit_read(PIT_CHANNEL_2);
                let high = pit_read(PIT_CHANNEL_2);
                u32::from(u16::from_le_bytes([low, high]))
            }
        }
    }

    fn local_timer(&mut self) -> u32 {
        self.local.current_count()
    }

    fn finish_window(&mut self) -> bool {
        if self.device != Device::Pit {
            return true;
        }

        let state = pit_read(PIT_CONTROL);
        pit_write(PIT_CONTROL, state & !(PIT_GATE | SPEAKER_ENABLE));
        state & PIT_OUTPUT == 0
    }
}

fn read_pm(port: u16) -> u32 {
    // SAFETY: the ACPI parser checked the timer's port range and access
    // width. The read takes one I/O operation and changes no memory.
    let count = unsafe { Port::<u32>::new(port).read() };
    count & Reference::PowerManagement.mask()
}

fn pit_read(port: u16) -> u8 {
    // SAFETY: callers use only the PIT's channel 2 and gate registers.
    // Calibration runs on the boot CPU with IRQs masked.
    unsafe { Port::<u8>::new(port).read() }
}

fn pit_write(port: u16, value: u8) {
    // SAFETY: callers use the PIT's gate, command and channel 2 registers.
    // Calibration is their sole owner and runs with IRQs masked.
    unsafe { Port::<u8>::new(port).write(value) };
}

#[cfg(any(feature = "test-apic", feature = "test-apic-pit"))]
pub(super) fn check_tick_rate(port: u16) {
    use crate::scheduler::clock;

    let reference = Reference::PowerManagement;
    let expected = reference.frequency();
    for _ in 0..3 {
        wait_for_tick(clock::ticks() + 1);
        let start_tick = clock::ticks();
        let start = read_pm(port);
        wait_for_tick(start_tick + u64::from(TICK_HZ));
        let actual = reference.elapsed(start, read_pm(port));
        if actual.abs_diff(expected) <= expected / 20 {
            return;
        }
    }
    panic!("100 local timer ticks did not agree with the firmware clock");
}

#[cfg(any(feature = "test-apic", feature = "test-apic-pit"))]
fn wait_for_tick(target: u64) {
    use crate::scheduler::clock;
    loop {
        super::disable_interrupts();
        if clock::ticks() >= target {
            super::enable_interrupts();
            return;
        }
        super::enable_interrupts_and_wait();
    }
}
