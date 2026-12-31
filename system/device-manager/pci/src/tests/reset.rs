//! The reset against a made-up device, with a clock that the test moves.

use std::cell::Cell;
use std::rc::Rc;

use super::*;

const ADDRESS: Address = Address {
    bus: 1,
    device: 0,
    function: 0,
};
const ID: u32 = 0x1042_1af4;
const EXPRESS: u8 = 0x40;
const ADVANCED: u8 = 0x70;
const MSI: u8 = 0x80;
const MSIX: u8 = 0xa0;
const BARS: [u32; 6] = [0x6001, 0x8000_0000, 0, 0, 0xc, 0xc0];
const CONTROL: u16 = 0x2810;
/// Device Control after a reset, before the kernel puts it back.
const CONTROL_AFTER_RESET: u16 = 0x0810;

/// The clock runs 1% fast, so one of its ticks is shorter than 10 ms.
const TICK: u64 = 9_900;
const MILLISECOND: u64 = 1_000;
const QUIET_TIME: u64 = 100 * MILLISECOND;

/// The time in microseconds, shared with the device.
#[derive(Clone, Default)]
struct Time(Rc<Cell<u64>>);

impl Time {
    fn now(&self) -> u64 {
        self.0.get()
    }

    fn ticks(&self) -> u64 {
        self.now() / TICK
    }

    fn advance_to_tick(&self) {
        self.0.set((self.ticks() + 1) * TICK);
    }
}

/// What the device does wrong, or late.
#[derive(Clone, Copy, Default)]
struct Faults {
    /// No fault: the MSI-X table lies in BAR 4, whose address is above 4 GiB
    /// and has only zeros in its lower half.
    has_high_table: bool,
    ignores_reset: bool,
    ignores_command: bool,
    /// It drops writes to its BARs, always or after its reset.
    drops_bars: bool,
    drops_bars_after_reset: bool,
    drops_msix: bool,
    keeps_msix: bool,
    keeps_bars: bool,
    keeps_command: bool,
    /// How long it needs after its reset, in microseconds.
    silence: u64,
    /// When its transactions end.
    pending_until: u64,
    /// How long the write that starts the reset is on its way.
    start_delay: u64,
}

struct Device {
    time: Time,
    regs: [u32; 64],
    faults: Faults,
    reset_at: Option<u64>,
    accesses: usize,
    was_disturbed: bool,
    was_pending: bool,
}

impl Device {
    /// The device as the firmware left it, with one of the two resets.
    fn new(time: &Time, method: u8, faults: Faults) -> Self {
        let mut regs = [0; 64];
        regs[0] = ID;
        regs[1] = STATUS_CAPABILITIES | 0x0147;
        regs[2] = 0x01_00_00 << 8;
        regs[3] = 0x4010;
        regs[4..10].copy_from_slice(&BARS);
        regs[0x34 / 4] = u32::from(method);
        if method == EXPRESS {
            regs[0x40 / 4] = 0x80_10;
            regs[0x44 / 4] = 1 << 28;
            regs[0x48 / 4] = u32::from(CONTROL);
        } else {
            regs[0x70 / 4] = 0x03_06_80_13;
        }
        regs[0x80 / 4] = 0x0001_a005; // MSI, on
        regs[0xa0 / 4] = 0x0001_0011;
        let table_bar = if faults.has_high_table { 4 } else { 1 };
        regs[0xa4 / 4] = table_bar;
        regs[0xa8 / 4] = 0x800 | table_bar;
        Self {
            time: time.clone(),
            regs,
            faults,
            reset_at: None,
            accesses: 0,
            was_disturbed: false,
            was_pending: false,
        }
    }

    fn survey(&mut self) -> Survey {
        let function = probe(self, ADDRESS).unwrap();
        Survey::take(self, function)
    }

    /// Loses its state, as the hardware does, except for the faults.
    fn reset(&mut self) {
        assert!(
            low_word(self.regs[1]) & (COMMAND_BUS_MASTER | COMMAND_MEMORY | COMMAND_IO) == 0
                || self.faults.ignores_command,
            "reset with decoding or bus mastering on"
        );
        assert_eq!(
            self.bits(MSI) & 1 << 16,
            0,
            "reset with plain messages on, which are no part of the witness"
        );
        self.was_pending = self.is_pending();
        if self.faults.ignores_reset {
            return;
        }

        self.reset_at = Some(self.time.now());
        if !self.faults.keeps_command {
            self.regs[1] &= 0xffff_0000;
        } else {
            self.regs[1] |= u32::from(COMMAND_BUS_MASTER);
        }
        self.regs[3] = 0;
        if !self.faults.keeps_bars {
            self.regs[4..10].copy_from_slice(&[1, 0, 0, 0, 0xc, 0]);
        }
        if !self.faults.keeps_msix {
            self.regs[0xa0 / 4] &= 0x3fff_ffff;
        }
        self.regs[0x80 / 4] &= !(1 << 16);
        self.regs[0x48 / 4] = u32::from(CONTROL_AFTER_RESET);
    }

    fn is_pending(&self) -> bool {
        self.time.now() < self.faults.pending_until
    }

    /// Whether the device answers. An access in the first 100 ms after the
    /// start of the reset is an error of the kernel.
    fn answers(&mut self) -> bool {
        self.accesses += 1;
        let Some(start) = self.reset_at else {
            return true;
        };
        let elapsed = self.time.now() - start;
        self.was_disturbed |= elapsed < QUIET_TIME;
        elapsed >= self.faults.silence
    }

    fn bits(&self, offset: u8) -> u32 {
        self.regs[usize::from(offset / 4)]
    }
}

impl ConfigRead for Device {
    fn read32(&mut self, register: Register) -> u32 {
        assert_eq!(register.address, ADDRESS);
        if !self.answers() {
            return u32::MAX;
        }
        let value = self.bits(register.offset);
        let pending = u32::from(self.is_pending());
        match register.offset {
            0x48 => value | pending << 21,
            0x74 => value | pending << 8,
            _ => value,
        }
    }
}

impl ConfigSpace for Device {
    fn write32(&mut self, register: Register, value: u32) {
        if !self.answers() {
            return;
        }
        let index = usize::from(register.offset / 4);
        match register.offset {
            COMMAND if self.faults.ignores_command => {}
            COMMAND => self.regs[1] = self.regs[1] & 0xffff_0000 | value & 0xffff,
            0x10..0x28 => {
                let is_lost = self.faults.drops_bars
                    || self.faults.drops_bars_after_reset && self.reset_at.is_some();
                if !is_lost {
                    let sizes: [u32; 6] = [0xffff_ff81, 0xffff_f000, 0, 0, 0xffff_c00c, !0];
                    self.regs[index] = value & sizes[index - 4] | self.regs[index] & 0xf;
                }
            }
            _ => self.regs[index] = value,
        }
    }

    fn write16(&mut self, register: Register, value: u16) {
        if !self.answers() {
            return;
        }
        let is_msix_control = register.offset == MSIX + 2;
        if is_msix_control && self.faults.drops_msix {
            return;
        }
        let starts = register.offset == EXPRESS + 8 && value & 0x8000 != 0
            || register.offset == ADVANCED + 4 && value & 1 != 0;
        if starts {
            self.time.0.set(self.time.now() + self.faults.start_delay);
            self.reset();
            return;
        }
        let shift = (register.offset & 2) * 8;
        let dword = &mut self.regs[usize::from(register.offset / 4)];
        *dword = *dword & !(0xffff << shift) | u32::from(value) << shift;
    }
}

struct Outcome {
    device: Device,
    result: Progress,
    /// When it ended, in microseconds after the start.
    elapsed: u64,
}

/// Runs a reset to its end. The clock moves only when the machine waits.
fn run(device: Device, survey: &Survey) -> Outcome {
    run_with(device, survey, Time::advance_to_tick)
}

fn run_with(mut device: Device, survey: &Survey, wait: impl Fn(&Time)) -> Outcome {
    let time = device.time.clone();
    let start = time.now();
    let mut reset = Reset::new(survey).unwrap();
    for _ in 0..1_000 {
        device.accesses = 0;
        let result = reset.step(&mut device, || time.ticks());
        assert!(
            device.accesses <= 32,
            "one step made {} accesses",
            device.accesses
        );
        match result {
            Progress::Working => {}
            Progress::Waiting => wait(&time),
            Progress::Confirmed | Progress::Failed(_) => {
                device.accesses = 0;
                assert_eq!(reset.step(&mut device, || time.ticks()), result);
                assert_eq!(device.accesses, 0, "a finished reset touches the device");
                assert!(!device.was_disturbed, "the device was not left alone");
                return Outcome {
                    elapsed: time.now() - start,
                    device,
                    result,
                };
            }
        }
    }
    panic!("the reset does not end");
}

/// The last moment of a tick.
const START: u64 = 5 * TICK - 1;

/// A run that starts at [`START`].
fn outcome(method: u8, faults: Faults) -> Outcome {
    let time = Time::default();
    time.0.set(START);
    let mut device = Device::new(&time, method, faults);
    let healthy = Faults {
        has_high_table: faults.has_high_table,
        ..Faults::default()
    };
    let mut healthy = Device::new(&time, method, healthy);
    device.time = time;
    let survey = healthy.survey();
    run(device, &survey)
}

#[test]
fn both_methods_reset_and_give_the_settings_back() {
    for method in [EXPRESS, ADVANCED] {
        let Outcome {
            device,
            result,
            elapsed,
        } = outcome(method, Faults::default());

        assert_eq!(result, Progress::Confirmed);
        assert!(device.reset_at.is_some());
        assert_eq!(device.regs[4..10], BARS);
        assert_eq!(device.regs[3], 0x4010);
        // The parity and error bits are back. Decoding and mastering are off.
        assert_eq!(low_word(device.regs[1]), 0x0140 | COMMAND_INTX_DISABLE);
        assert_eq!(device.bits(MSIX) >> 30, 0, "MSI-X stays off");
        assert_eq!(device.bits(MSI) >> 16 & 1, 0, "MSI is off");
        if method == EXPRESS {
            // Without No Snoop and Relaxed Ordering.
            assert_eq!(device.bits(EXPRESS + 8), 0x2000);
        }
        assert!((QUIET_TIME..QUIET_TIME + 3 * TICK).contains(&elapsed));
    }
}

#[test]
fn a_device_that_ignores_the_reset_is_not_confirmed() {
    let faults = Faults {
        ignores_reset: true,
        ..Faults::default()
    };
    for method in [EXPRESS, ADVANCED] {
        let Outcome { device, result, .. } = outcome(method, faults);
        // The command register looks as after a reset, because the kernel
        // cleared it.
        assert_eq!(
            low_word(device.regs[1]) & (COMMAND_MEMORY | COMMAND_BUS_MASTER),
            0
        );
        assert_eq!(result, Progress::Failed(ResetError::NotCleared));
    }
}

#[test]
fn each_sign_of_the_old_state_counts() {
    for has_high_table in [false, true] {
        let device = Faults {
            has_high_table,
            ..Faults::default()
        };
        assert_eq!(outcome(EXPRESS, device).result, Progress::Confirmed);

        for faults in [
            Faults {
                keeps_bars: true,
                ..device
            },
            Faults {
                keeps_msix: true,
                ..device
            },
            Faults {
                keeps_command: true,
                ..device
            },
        ] {
            assert_eq!(
                outcome(EXPRESS, faults).result,
                Progress::Failed(ResetError::NotCleared),
                "table above 4 GiB: {has_high_table}"
            );
        }
    }
}

#[test]
fn a_reset_without_a_witness_is_not_confirmed() {
    for faults in [
        Faults {
            drops_msix: true,
            ..Faults::default()
        },
        Faults {
            ignores_command: true,
            ..Faults::default()
        },
    ] {
        let Outcome { device, result, .. } = outcome(EXPRESS, faults);
        assert_eq!(result, Progress::Failed(ResetError::NoWitness));
        assert!(device.reset_at.is_some(), "it is reset all the same");
    }
}

/// An earlier try cleared the BARs and MSI-X and was not confirmed. The state
/// after the reset then looks right before it began.
#[test]
fn a_second_try_brings_its_own_witness() {
    for (ignores_reset, expected) in [
        (false, Progress::Confirmed),
        (true, Progress::Failed(ResetError::NotCleared)),
    ] {
        let time = Time::default();
        let survey = Device::new(&time, EXPRESS, Faults::default()).survey();
        let mut device = Device::new(
            &time,
            EXPRESS,
            Faults {
                ignores_reset,
                ..Faults::default()
            },
        );
        device.regs[4..10].copy_from_slice(&[1, 0, 0, 0, 0xc, 0]);
        device.regs[1] &= 0xffff_0000;

        let Outcome { device, result, .. } = run(device, &survey);
        assert_eq!(result, expected);
        assert_eq!(device.regs[4..10], BARS);
    }

    // The same device, but it does not take its BARs any more.
    let time = Time::default();
    let survey = Device::new(&time, EXPRESS, Faults::default()).survey();
    let faults = Faults {
        drops_bars: true,
        ignores_reset: true,
        ..Faults::default()
    };
    let mut device = Device::new(&time, EXPRESS, faults);
    device.regs[4..10].copy_from_slice(&[1, 0, 0, 0, 0xc, 0]);
    assert_eq!(
        run(device, &survey).result,
        Progress::Failed(ResetError::NoWitness)
    );
}

/// The reset at the end of a use has every step of the first one, with a witness
/// and limits of its own.
#[test]
fn a_reset_starts_over_after_its_end() {
    let time = Time::default();
    let survey = Device::new(&time, EXPRESS, Faults::default()).survey();
    let mut device = Device::new(&time, EXPRESS, Faults::default());
    let mut reset = Reset::new(&survey).unwrap();
    let mut finish = |device: &mut Device| loop {
        match reset.step(device, || time.ticks()) {
            Progress::Working => {}
            Progress::Waiting => time.advance_to_tick(),
            result @ (Progress::Confirmed | Progress::Failed(_)) => {
                reset.restart();
                return result;
            }
        }
    };

    assert_eq!(finish(&mut device), Progress::Confirmed);
    let first = device.reset_at.unwrap();

    // The device works for its driver, and has transactions under way.
    device.regs[1] |= u32::from(COMMAND_MEMORY | COMMAND_BUS_MASTER);
    device.faults.pending_until = time.now() + 50 * MILLISECOND;
    assert_eq!(finish(&mut device), Progress::Confirmed);
    assert!(device.reset_at.unwrap() >= first + QUIET_TIME);
    assert!(!device.was_pending && !device.was_disturbed);

    device.faults.drops_msix = true;
    assert_eq!(
        finish(&mut device),
        Progress::Failed(ResetError::NoWitness),
        "the witness of the reset before does not count"
    );
}

/// Runs a reset and compares each step with what the device has seen: it is in its
/// silence from the start of its reset to the first look that it answers.
fn run_and_watch_the_silence(reset: &mut Reset, device: &mut Device) -> Progress {
    let time = device.time.clone();
    let mut has_answered = false;
    assert!(!reset.needs_silence(), "no step has run");
    device.reset_at = None;

    loop {
        device.accesses = 0;
        let result = reset.step(device, || time.ticks());
        has_answered |= device.accesses > 0
            && device
                .reset_at
                .is_some_and(|start| time.now() - start >= device.faults.silence);
        assert_eq!(
            reset.needs_silence(),
            device.reset_at.is_some() && !has_answered,
            "after {reset:?}"
        );
        match result {
            Progress::Working => {}
            Progress::Waiting => time.advance_to_tick(),
            Progress::Confirmed | Progress::Failed(_) => return result,
        }
    }
}

/// The device ends its transactions late, and answers later than it has to.
#[test]
fn a_device_needs_silence_from_the_start_of_its_reset_to_its_answer() {
    for method in [EXPRESS, ADVANCED] {
        let time = Time::default();
        let survey = Device::new(&time, method, Faults::default()).survey();
        let faults = Faults {
            silence: 2 * QUIET_TIME,
            pending_until: 50 * MILLISECOND,
            ..Faults::default()
        };
        let mut device = Device::new(&time, method, faults);
        let mut reset = Reset::new(&survey).unwrap();
        for _ in 0..2 {
            let result = run_and_watch_the_silence(&mut reset, &mut device);
            assert_eq!(result, Progress::Confirmed);
            reset.restart();
        }

        device.faults.silence = u64::MAX;
        let result = run_and_watch_the_silence(&mut reset, &mut device);
        assert_eq!(result, Progress::Failed(ResetError::NoAnswer));
        assert!(reset.needs_silence(), "it has never answered");
    }
}

#[test]
fn a_device_may_come_back_late_but_not_too_late() {
    let silence = |milliseconds: u64| Faults {
        silence: milliseconds * MILLISECOND,
        ..Faults::default()
    };
    assert_eq!(outcome(EXPRESS, silence(1_000)).result, Progress::Confirmed);

    let Outcome {
        result, elapsed, ..
    } = outcome(EXPRESS, silence(60_000));
    assert_eq!(result, Progress::Failed(ResetError::NoAnswer));
    // 100 ms of silence, and then one second.
    assert!((1_100 * MILLISECOND..1_150 * MILLISECOND).contains(&elapsed));
}

/// Every wait lasts 5 seconds, longer than each limit.
#[test]
fn a_caller_that_comes_late_still_looks_once_more() {
    let time = Time::default();
    let survey = Device::new(&time, EXPRESS, Faults::default()).survey();
    let faults = Faults {
        silence: 6_000 * MILLISECOND,
        pending_until: 4_000 * MILLISECOND,
        ..Faults::default()
    };
    let device = Device::new(&time, EXPRESS, faults);
    let Outcome { device, result, .. } = run_with(device, &survey, |time| {
        time.0.set(time.now() + 5_000 * MILLISECOND);
    });
    assert_eq!(result, Progress::Confirmed);
    assert!(!device.was_pending);
}

#[test]
fn the_reset_waits_for_transactions_but_not_forever() {
    for method in [EXPRESS, ADVANCED] {
        let pending = |milliseconds: u64| Faults {
            pending_until: milliseconds * MILLISECOND,
            ..Faults::default()
        };

        let late = outcome(method, pending(700));
        assert_eq!(late.result, Progress::Confirmed);
        assert!(!late.device.was_pending, "the reset began too early");

        let never = outcome(method, pending(60_000));
        assert_eq!(never.result, Progress::Confirmed);
        assert!(never.device.was_pending);
        let waited = never.device.reset_at.unwrap() - START;
        assert!((1_000 * MILLISECOND..1_030 * MILLISECOND).contains(&waited));
    }
}

#[test]
fn a_device_that_does_not_take_its_settings_back_is_not_ready() {
    let faults = Faults {
        drops_bars_after_reset: true,
        ..Faults::default()
    };
    assert_eq!(
        outcome(EXPRESS, faults).result,
        Progress::Failed(ResetError::NotRestored)
    );
}

#[test]
fn a_function_without_a_reset_or_a_table_has_no_state_machine() {
    let time = Time::default();
    let mut without_reset = Device::new(&time, EXPRESS, Faults::default());
    without_reset.regs[0x44 / 4] = 0;
    assert!(Reset::new(&without_reset.survey()).is_none());

    let mut without_table = Device::new(&time, EXPRESS, Faults::default());
    without_table.regs[5] = 0;
    assert!(Reset::new(&without_table.survey()).is_none());
}

#[test]
fn the_silence_starts_after_the_write_that_starts_the_reset() {
    let faults = Faults {
        start_delay: 3 * TICK,
        ..Faults::default()
    };
    for method in [EXPRESS, ADVANCED] {
        assert_eq!(outcome(method, faults).result, Progress::Confirmed);
    }
}
