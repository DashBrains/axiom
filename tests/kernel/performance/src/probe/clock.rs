//! x86-64 stamps for the two probes.

use core::arch::{asm, x86_64::__cpuid};

pub(crate) struct Stamp {
    ticks: u64,
    aux: u32,
}

impl Stamp {
    pub(crate) fn from_registers(low: u32, high: u32, aux: u32) -> Self {
        Self {
            ticks: (u64::from(high) << 32) | u64::from(low),
            aux,
        }
    }

    pub(crate) fn elapsed(self, end: Self, cpu: u32) -> u64 {
        assert_eq!(
            (self.aux, end.aux),
            (cpu, cpu),
            "sample moved off CPU {cpu}"
        );
        assert!(end.ticks >= self.ticks, "TSC went backwards");
        end.ticks - self.ticks
    }
}

pub(crate) struct Clock {
    pub(crate) serializing_lfence: bool,
    pub(crate) cpu: u32,
}

impl Clock {
    pub(crate) fn on_cpu(cpu: u32) -> Self {
        let extended = __cpuid(0x8000_0000).eax;
        assert!(extended >= 0x8000_0001);
        assert_ne!(__cpuid(0x8000_0001).edx & (1 << 27), 0, "RDTSCP required");
        // AMD advertises LFenceAlwaysSerializing in extended leaf 0x21.
        let vendor = __cpuid(0);
        let amd = (vendor.ebx, vendor.edx, vendor.ecx) == (0x6874_7541, 0x6974_6e65, 0x444d_4163);
        let serializing_lfence =
            !amd || (extended >= 0x8000_0021 && __cpuid(0x8000_0021).eax & (1 << 2) != 0);
        let clock = Self {
            serializing_lfence,
            cpu,
        };
        clock.check_cpu();
        clock
    }

    #[inline]
    pub(crate) fn stamp<const LFENCE: bool>(&self) -> Stamp {
        let (low, high, aux): (u32, u32, u32);
        if LFENCE {
            // SAFETY: construction checks RDTSCP support.
            unsafe {
                asm!("mfence", "rdtscp", "lfence", out("eax") low, out("edx") high, out("ecx") aux, options(nostack))
            };
        } else {
            // SAFETY: construction checks RDTSCP support.
            unsafe {
                asm!("mfence", "rdtscp", "mfence", out("eax") low, out("edx") high, out("ecx") aux, options(nostack))
            };
        }
        Stamp::from_registers(low, high, aux)
    }

    pub(crate) fn check_cpu(&self) {
        let aux: u32;
        // SAFETY: construction checks RDTSCP support. A full fence also
        // makes this suitable on CPUs without a serializing LFENCE.
        unsafe {
            asm!("mfence", "rdtscp", "mfence", out("eax") _, out("edx") _, out("ecx") aux, options(nostack));
        }
        assert_eq!(aux, self.cpu, "expected CPU {}", self.cpu);
    }
}

// The two stamps and the workload form one asm block, so the compiler cannot
// insert spills, flag operations or a fence-selection branch between them.
macro_rules! stamped {
    (@fence $fence:literal, [$($insn:literal),+ $(,)?], $($arg:tt)*) => {{
        let (first_low, first_high, first_aux, last_low, last_high, last_aux): (u32, u32, u32, u32, u32, u32);
        core::arch::asm!(
            "mfence", "rdtscp", $fence,
            "mov {first_low:e}, eax", "mov {first_high:e}, edx", "mov {first_aux:e}, ecx",
            $($insn,)+
            "mfence", "rdtscp", $fence,
            first_low = out(reg) first_low, first_high = out(reg) first_high, first_aux = out(reg) first_aux,
            $($arg)*
            out("eax") last_low, out("edx") last_high, out("ecx") last_aux,
            options(nostack),
        );
        (
            $crate::probe::Stamp::from_registers(first_low, first_high, first_aux),
            $crate::probe::Stamp::from_registers(last_low, last_high, last_aux),
        )
    }};
    ($clock:expr, [$($insn:literal),+ $(,)?], $($arg:tt)*) => {{
        if $clock.serializing_lfence {
            $crate::probe::stamped!(@fence "lfence", [$($insn),+], $($arg)*)
        } else {
            $crate::probe::stamped!(@fence "mfence", [$($insn),+], $($arg)*)
        }
    }};
}
pub(crate) use stamped;
