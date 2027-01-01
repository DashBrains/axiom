//! Local APIC register access in xAPIC mode. The registers of every CPU have the same
//! address, and each CPU reaches its own.

mod config;

use x86_64::registers::model_specific::Msr;

use super::interrupts::{
    ERROR_VECTOR, InterruptError, SPURIOUS_VECTOR, TIMER_VECTOR, map_controller,
};
use crate::memory::mmio::MmioRegion;

use self::config::BaseError;

const IA32_APIC_BASE: u32 = 0x1b;

const ID: usize = 0x020;
const VERSION: usize = 0x030;
const TASK_PRIORITY: usize = 0x080;
const EOI: usize = 0x0b0;
const SPURIOUS: usize = 0x0f0;
const ISR: usize = 0x100;
const IRR: usize = 0x200;
const ESR: usize = 0x280;
const CMCI: usize = 0x2f0;
const ICR: usize = 0x300;
const ICR_DESTINATION: usize = 0x310;
const DELIVERY_PENDING: u32 = 1 << 12;
const LVT_TIMER: usize = 0x320;
const LVT_THERMAL: usize = 0x330;
const LVT_PERF: usize = 0x340;
const LVT_LINT0: usize = 0x350;
const LVT_LINT1: usize = 0x360;
const LVT_ERROR: usize = 0x370;
const INITIAL_COUNT: usize = 0x380;
const CURRENT_COUNT: usize = 0x390;
const DIVIDE_CONFIG: usize = 0x3e0;

// Intel SDM Vol. 3A §13.6.1 and AMD APM Vol. 2 §16.5, table 16-4.
const ASSERT_LEVEL: u32 = 1 << 14;
const MASKED: u32 = 1 << 16;
const PERIODIC: u32 = 1 << 17;
const DIVIDE_BY_16: u32 = 0b0011;
const MASKED_ENTRY: u32 = MASKED | 254;
const LVT_REGISTERS: [usize; 7] = [
    LVT_TIMER,
    LVT_THERMAL,
    LVT_PERF,
    LVT_LINT0,
    LVT_LINT1,
    LVT_ERROR,
    CMCI,
];

pub(super) struct LocalApic {
    registers: MmioRegion,
    pub(super) physical: u64,
    version: u32,
    lvt_count: usize,
}

impl LocalApic {
    pub(super) fn map() -> Result<Self, InterruptError> {
        let features = core::arch::x86_64::__cpuid(1).edx;
        let physical = config::physical_base(features, || {
            // SAFETY: physical_base calls this only if CPUID reports an APIC.
            // Ring 0 may read that machine register without changing its mode.
            unsafe { Msr::new(IA32_APIC_BASE).read() }
        })
        .map_err(|error| match error {
            BaseError::NoLocalApic => InterruptError::NoLocalApic,
            BaseError::Disabled => InterruptError::LocalApicDisabled,
            BaseError::X2Apic => InterruptError::X2ApicMode,
            BaseError::ZeroAddress => InterruptError::BadControllerPage,
        })?;

        let registers = map_controller(physical)?;
        let version = registers.read32(VERSION);
        let lvt_count = config::lvt_count(version, LVT_REGISTERS.len())
            .ok_or(InterruptError::BadControllerPage)?;
        Ok(Self {
            registers,
            physical,
            version,
            lvt_count,
        })
    }

    /// The ID of the local APIC of the running CPU.
    pub(super) fn id(&self) -> Result<u8, InterruptError> {
        config::controller_id(self.registers.read32(ID)).ok_or(InterruptError::BadApicId)
    }

    pub(super) fn id_register(&self) -> u64 {
        self.registers.register32_address(ID)
    }

    pub(super) fn base_on_this_cpu() -> Option<u64> {
        config::physical_base(core::arch::x86_64::__cpuid(1).edx, || {
            // SAFETY: CPUID checked that the current CPU has an APIC.
            unsafe { Msr::new(IA32_APIC_BASE).read() }
        })
        .ok()
    }

    pub(super) fn version_on_this_cpu(&self) -> u32 {
        self.registers.read32(VERSION)
    }

    pub(super) fn compatible_version(&self, version: u32) -> bool {
        version == self.version
    }

    /// Sends one physical-destination command. Returns true when the local APIC
    /// completes delivery within the poll limit. The caller masks interrupts so
    /// the address and data writes cannot interleave with its own handlers.
    pub(super) fn send(&self, id: u8, command: u32) -> bool {
        if !self.wait_for_delivery(
            #[cfg(feature = "test-cpu-start")]
            0,
        ) {
            return false;
        }

        self.registers.write32(ICR_DESTINATION, u32::from(id) << 24);
        let command = command | ASSERT_LEVEL;
        #[cfg(feature = "test-cpu-start")]
        assert_ne!(command & (1 << 14), 0, "ICR level must be asserted");
        self.registers.write32(ICR, command);
        #[cfg(feature = "test-cpu-start")]
        let injected_status = if super::cpu_start::testing::stop_delivery_pending() {
            DELIVERY_PENDING
        } else {
            0
        };
        self.wait_for_delivery(
            #[cfg(feature = "test-cpu-start")]
            injected_status,
        )
    }

    fn wait_for_delivery(&self, #[cfg(feature = "test-cpu-start")] injected_status: u32) -> bool {
        (0..100_000).any(|_| {
            let status = self.registers.read32(ICR);
            #[cfg(feature = "test-cpu-start")]
            let status = status | injected_status;
            status & DELIVERY_PENDING == 0
        })
    }

    pub(super) fn start_oneshot(&self, count: u32) {
        self.registers
            .write32(LVT_TIMER, MASKED | u32::from(TIMER_VECTOR));
        self.registers.write32(DIVIDE_CONFIG, DIVIDE_BY_16);
        self.registers.write32(INITIAL_COUNT, count);
    }

    pub(super) fn prepare(&self) {
        for &register in LVT_REGISTERS.iter().take(self.lvt_count) {
            self.registers.write32(register, MASKED_ENTRY);
        }
        self.registers.write32(INITIAL_COUNT, 0);

        self.registers.write32(TASK_PRIORITY, 0);
        self.registers
            .write32(SPURIOUS, 0x100 | u32::from(SPURIOUS_VECTOR));
        self.registers.write32(ESR, 0);
        self.registers.write32(ESR, 0);
        self.registers.write32(LVT_ERROR, u32::from(ERROR_VECTOR));
    }

    pub(super) fn acknowledge(&self) {
        self.registers.write32(EOI, 0);
    }

    pub(super) fn collect_error(&self) -> u32 {
        self.registers.write32(ESR, 0);
        self.registers.read32(ESR)
    }

    pub(super) fn in_service(&self, vector: u8) -> bool {
        let bank = usize::from(vector / 32);
        self.registers.read32(ISR + 0x10 * bank) & (1 << (vector % 32)) != 0
    }

    pub(super) fn has_in_service(&self) -> bool {
        self.any_vector_set(ISR)
    }

    pub(super) fn has_pending(&self) -> bool {
        self.any_vector_set(IRR)
    }

    pub(super) fn exception_pending(&self) -> bool {
        config::exception_pending(self.registers.read32(IRR))
    }

    fn any_vector_set(&self, start: usize) -> bool {
        (0..8).any(|bank| self.registers.read32(start + 0x10 * bank) != 0)
    }

    pub(super) fn start_window(&self) {
        self.registers
            .write32(LVT_TIMER, MASKED | u32::from(TIMER_VECTOR));
        self.registers.write32(DIVIDE_CONFIG, DIVIDE_BY_16);
        self.registers.write32(INITIAL_COUNT, u32::MAX);
    }

    pub(super) fn current_count(&self) -> u32 {
        self.registers.read32(CURRENT_COUNT)
    }

    pub(super) fn start_periodic(&self, count: u32) {
        self.registers.write32(INITIAL_COUNT, 0);
        self.registers.write32(DIVIDE_CONFIG, DIVIDE_BY_16);
        self.registers
            .write32(LVT_TIMER, PERIODIC | u32::from(TIMER_VECTOR));
        self.registers.write32(INITIAL_COUNT, count);
    }

    #[cfg(any(
        feature = "test-smp-files",
        feature = "smp-user-hooks",
        feature = "test-smp-unmap",
        feature = "test-cpu-start",
        feature = "test-udev-negative",
        feature = "test-serial-input"
    ))]
    pub(super) fn mask_timer(&self) {
        self.registers
            .write32(LVT_TIMER, MASKED | PERIODIC | u32::from(TIMER_VECTOR));
    }

    #[cfg(any(
        feature = "test-smp",
        feature = "test-smp-files",
        feature = "test-smp-ipc",
        feature = "test-smp-unmap",
        feature = "test-cpu-start",
        feature = "test-udev-negative",
        feature = "test-serial-input"
    ))]
    pub(super) fn unmask_timer(&self) {
        self.registers
            .write32(LVT_TIMER, PERIODIC | u32::from(TIMER_VECTOR));
    }

    #[cfg(feature = "test-apic")]
    pub(super) fn seed_extint(&self) {
        self.registers.write32(LVT_LINT0, 7 << 8);
    }

    #[cfg(feature = "test-apic")]
    pub(super) fn check_lint0(&self) {
        assert_eq!(self.registers.read32(LVT_LINT0), MASKED_ENTRY);
    }

    #[cfg(any(
        feature = "device-hooks",
        feature = "test-apic",
        feature = "test-exceptions",
        feature = "test-smp-lock",
        feature = "test-smp-ipc",
        feature = "test-serial-input"
    ))]
    pub(super) fn send_to_self(&self, vector: u8) {
        self.registers
            .write32(ICR, (1 << 18) | u32::from(vector) | ASSERT_LEVEL);
        assert!((0..100_000).any(|_| self.registers.read32(ICR) & DELIVERY_PENDING == 0));
    }

    pub(super) fn pending(&self, vector: u8) -> bool {
        let bank = usize::from(vector / 32);
        self.registers.read32(IRR + 0x10 * bank) & (1 << (vector % 32)) != 0
    }

    #[cfg(any(feature = "test-apic", feature = "test-apic-pit"))]
    pub(super) fn check_timer(&self, count: u32) {
        assert_eq!(self.registers.read32(DIVIDE_CONFIG), DIVIDE_BY_16);
        assert_eq!(
            self.registers.read32(LVT_TIMER),
            PERIODIC | u32::from(TIMER_VECTOR)
        );
        assert_eq!(self.registers.read32(INITIAL_COUNT), count);
    }
}
