//! Workload inputs, sample recording and wire frames used by both guests.

#[path = "probe/clock.rs"]
mod clock;
pub(super) use clock::{Clock, Stamp, stamped};
#[path = "probe/fault.rs"]
pub(crate) mod fault;
#[path = "probe/memory.rs"]
pub(crate) mod memory;
#[path = "probe/mixed.rs"]
pub(crate) mod mixed;
#[path = "probe/words.rs"]
pub(crate) mod words;

use core::cell::UnsafeCell;
use core::fmt::{self, Write};
use core::hint::black_box;
use core::sync::atomic::{AtomicBool, Ordering};

pub(super) const WARM_UP: usize = 512;
pub(super) const SAMPLES: usize = 4096;
pub(super) const EXCHANGES: usize = WARM_UP + SAMPLES + 1;
pub(super) const MESSAGE_BYTES: u32 = 32;
pub(super) const BYTES: usize = MESSAGE_BYTES as usize;
pub(super) const EMPTY: &str = "empty-call";
pub(super) const MESSAGE: &str = "message-round-trip";
pub(super) const TAIL: &str = "untimed-exchanges";

pub(super) fn pair_cpu(cpus: u8) -> u32 {
    assert!(matches!(cpus, 1 | 4), "unsupported CPU topology: {cpus}");
    0
}

pub(super) fn payload(sequence: usize) -> [u8; BYTES] {
    let sequence = sequence as u64;
    let words = [
        sequence,
        !sequence,
        sequence.rotate_left(23),
        0x51a9_d47b_a503_2e68,
    ];
    core::array::from_fn(|index| words[index / 8].to_le_bytes()[index % 8])
}

pub(super) struct Samples<const N: usize> {
    taken: AtomicBool,
    ticks: UnsafeCell<[u64; N]>,
}

// SAFETY: only the first successful `take` borrows the static array.
unsafe impl<const N: usize> Sync for Samples<N> {}

impl<const N: usize> Samples<N> {
    pub(super) const fn new() -> Self {
        Self {
            taken: AtomicBool::new(false),
            ticks: UnsafeCell::new([0; N]),
        }
    }

    #[expect(
        clippy::mut_from_ref,
        reason = "the atomic flag grants only one static borrow"
    )]
    pub(super) fn take(&'static self) -> Option<&'static mut [u64; N]> {
        if self.taken.swap(true, Ordering::Relaxed) {
            return None;
        }
        // SAFETY: this is the only successful take of these ticks.
        Some(unsafe { &mut *self.ticks.get() })
    }
}

pub(super) fn record(warm_up: usize, samples: &mut [u64], mut operation: impl FnMut(usize) -> u64) {
    samples.fill(0);
    black_box(&mut *samples);
    for sequence in 0..warm_up {
        operation(sequence);
    }
    for (index, sample) in samples.iter_mut().enumerate() {
        *sample = operation(warm_up + index);
    }
}

#[derive(Clone, Copy)]
pub(super) struct Series<'a> {
    pub(super) name: Option<&'static str>,
    pub(super) cpu: u32,
    pub(super) ticks: &'a [u64],
    pub(super) waiter_ran: Option<&'a [bool]>,
}

impl<'a> Series<'a> {
    pub(super) const fn new(cpu: u32, ticks: &'a [u64]) -> Self {
        Self {
            name: None,
            cpu,
            ticks,
            waiter_ran: None,
        }
    }

    pub(super) const fn named(name: &'static str, ticks: &'a [u64]) -> Self {
        Self {
            name: Some(name),
            ..Self::new(0, ticks)
        }
    }
}

#[derive(Clone, Copy)]
pub(super) struct Counter<'a> {
    pub(super) name: &'a str,
    pub(super) cpu: u32,
    pub(super) value: u64,
}

pub(super) struct CaseResult<'a> {
    pub(super) name: &'a str,
    pub(super) series: &'a [Series<'a>],
    pub(super) counts: &'a [Counter<'a>],
}

/// Formats each serial frame into a single write, outside the timed intervals.
pub(super) struct Serial<'a, F>(pub(super) F, pub(super) &'a mut dyn FnMut() -> u8);

impl<F: FnMut(&[u8]) -> fmt::Result> Serial<'_, F> {
    pub(super) fn command(&mut self) -> (u8, u8) {
        ((self.1)(), (self.1)())
    }

    pub(super) fn calibrate(&mut self, phase: &str) -> fmt::Result {
        if phase == "before" {
            let (invariant, rdtscp, lfence, _) = Clock::features();
            writeln!(
                self,
                "AXIOM_PERF clock {} {} {}",
                u8::from(invariant),
                u8::from(rdtscp),
                u8::from(lfence)
            )?;
        } else {
            writeln!(self, "AXIOM_PERF ready after")?;
        }
        let clock = Clock::on_cpu(0);
        for index in 0..2 {
            assert_eq!(self.command(), (b'0' + index, b'\n'), "stamp command");
            let stamp = if clock.serializing_lfence {
                clock.stamp::<true>()
            } else {
                clock.stamp::<false>()
            };
            assert_eq!(stamp.aux, 0, "calibration CPU");
            writeln!(
                self,
                "AXIOM_PERF stamp {phase} {index} {} {}",
                stamp.ticks, stamp.aux
            )?;
        }
        Ok(())
    }

    pub(super) fn stamp_cost(&mut self, cpu: u32, samples: &mut [u64; SAMPLES]) -> fmt::Result {
        fn measure<const LFENCE: bool>(clock: &Clock, samples: &mut [u64; SAMPLES]) {
            record(32, samples, |_| {
                let first = clock.stamp::<LFENCE>();
                first.elapsed(clock.stamp::<LFENCE>(), clock.cpu)
            });
        }
        let clock = Clock::on_cpu(cpu);
        if clock.serializing_lfence {
            measure::<true>(&clock, samples);
        } else {
            measure::<false>(&clock, samples);
        }
        writeln!(self, "AXIOM_PERF series stamp-cost {cpu} {SAMPLES}")?;
        for (index, ticks) in samples.iter().enumerate() {
            writeln!(self, "AXIOM_PERF sample {index} {ticks}")?;
        }
        Ok(())
    }

    pub(super) fn case_start(&mut self, name: &str) -> fmt::Result {
        writeln!(self, "AXIOM_PERF case {name}")?;
        assert_eq!(self.command(), (b'g', b'\n'), "case start command");
        Ok(())
    }

    pub(super) fn case_end(&mut self, cpus: u32, result: CaseResult<'_>) -> fmt::Result {
        let CaseResult {
            name,
            series,
            counts,
        } = result;
        writeln!(self, "AXIOM_PERF case-end {name}")?;
        for Series {
            name: series_name,
            cpu,
            ticks,
            waiter_ran,
        } in series
        {
            let series_name = series_name.unwrap_or(name);
            writeln!(
                self,
                "AXIOM_PERF series {series_name}-{cpus} {cpu} {}",
                ticks.len()
            )?;
            if let Some(flags) = waiter_ran {
                assert_eq!(flags.len(), ticks.len(), "wake sample classifications");
                for (index, (ticks, ran)) in ticks.iter().zip(*flags).enumerate() {
                    writeln!(self, "AXIOM_PERF sample {index} {ticks} {}", u8::from(*ran))?;
                }
            } else {
                for (index, ticks) in ticks.iter().enumerate() {
                    writeln!(self, "AXIOM_PERF sample {index} {ticks}")?;
                }
            }
        }
        for Counter { name, cpu, value } in counts {
            writeln!(self, "AXIOM_PERF count {name} {cpu} {value}")?;
        }
        Ok(())
    }
}

impl<F: FnMut(&[u8]) -> fmt::Result> Write for Serial<'_, F> {
    fn write_str(&mut self, line: &str) -> fmt::Result {
        (self.0)(line.as_bytes())
    }

    fn write_fmt(&mut self, args: fmt::Arguments<'_>) -> fmt::Result {
        let mut frame = Frame {
            bytes: [0; 96],
            used: 0,
        };
        frame.write_fmt(args)?;
        (self.0)(frame.bytes.get(..frame.used).ok_or(fmt::Error)?)
    }
}

struct Frame {
    bytes: [u8; 96],
    used: usize,
}

impl Write for Frame {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        let end = self.used + text.len();
        self.bytes
            .get_mut(self.used..end)
            .ok_or(fmt::Error)?
            .copy_from_slice(text.as_bytes());
        self.used = end;
        Ok(())
    }
}
