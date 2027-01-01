//! Workload inputs, stamps and sample output shared by the two guests.

use core::arch::{asm, x86_64::__cpuid};
use core::fmt::{self, Write};
use core::hint::black_box;

const WARM_UP: usize = 512;
pub(super) const SAMPLES: usize = 4096;
pub(super) const EXCHANGES: usize = WARM_UP + SAMPLES;
pub(super) const MESSAGE_BYTES: u32 = 32;
pub(super) const BYTES: usize = MESSAGE_BYTES as usize;
pub(super) const EMPTY: &str = "empty-call";
pub(super) const MESSAGE: &str = "message-round-trip";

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

pub(super) struct Clock {
    serializing_lfence: bool,
}

pub(super) struct Stamp {
    ticks: u64,
    aux: u32,
}

impl Clock {
    pub(super) fn on_cpu_zero() -> Self {
        let extended = __cpuid(0x8000_0000).eax;
        assert!(extended >= 0x8000_0001);
        assert_ne!(__cpuid(0x8000_0001).edx & (1 << 27), 0, "RDTSCP required");
        // AMD advertises LFenceAlwaysSerializing in extended leaf 0x21.
        let vendor = __cpuid(0);
        let amd = (vendor.ebx, vendor.edx, vendor.ecx) == (0x6874_7541, 0x6974_6e65, 0x444d_4163);
        let serializing_lfence =
            !amd || (extended >= 0x8000_0021 && __cpuid(0x8000_0021).eax & (1 << 2) != 0);
        let clock = Self { serializing_lfence };
        assert_eq!(clock.stamp().aux, 0, "expected CPU 0");
        clock
    }

    #[inline]
    pub(super) fn stamp(&self) -> Stamp {
        let (low, high, aux): (u32, u32, u32);
        if self.serializing_lfence {
            // SAFETY: construction checks RDTSCP support. Omitting `nomem`
            // also makes this a compiler barrier for the syscall buffers.
            unsafe {
                asm!("mfence", "rdtscp", "lfence", out("eax") low, out("edx") high,
                    out("ecx") aux, options(nostack, preserves_flags));
            }
        } else {
            // SAFETY: the same RDTSCP check applies. MFENCE is the trailing
            // barrier on CPUs that do not advertise a serializing LFENCE.
            unsafe {
                asm!("mfence", "rdtscp", "mfence", out("eax") low, out("edx") high,
                    out("ecx") aux, options(nostack, preserves_flags));
            }
        }
        Stamp {
            ticks: (u64::from(high) << 32) | u64::from(low),
            aux,
        }
    }
}

impl Stamp {
    pub(super) fn elapsed(self, end: Self) -> u64 {
        assert_eq!((self.aux, end.aux), (0, 0), "sample moved off CPU 0");
        assert!(end.ticks >= self.ticks, "TSC went backwards");
        end.ticks - self.ticks
    }
}

pub(super) struct Probe<'a, W> {
    pub(super) output: &'a mut W,
    pub(super) samples: &'a mut [u64; SAMPLES],
    pub(super) drain: fn(),
}

impl<W: Write> Probe<'_, W> {
    pub(super) fn measure(
        &mut self,
        name: &str,
        mut operation: impl FnMut(usize) -> u64,
    ) -> fmt::Result {
        let Self {
            output,
            samples,
            drain,
        } = self;
        samples.fill(0);
        black_box(&mut **samples);
        writeln!(output, "AXIOM_PERF case {name}")?;
        drain();
        for sequence in 0..WARM_UP {
            operation(sequence);
        }
        for (index, sample) in samples.iter_mut().enumerate() {
            *sample = operation(WARM_UP + index);
        }
        writeln!(output, "AXIOM_PERF case-end {name}")?;
        writeln!(output, "AXIOM_PERF series {name} 0 {SAMPLES}")?;
        for (index, ticks) in samples.iter().enumerate() {
            writeln!(output, "AXIOM_PERF sample {index} {ticks}")?;
        }
        Ok(())
    }
}

/// Formats each serial frame into a single write, outside the timed intervals.
pub(super) struct Serial<F>(pub(super) F);

impl<F: FnMut(&[u8]) -> fmt::Result> Write for Serial<F> {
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
