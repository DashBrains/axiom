//! I/O APIC register access and physical interrupt redirection.

use acpi_tables::{IoApic, IoApicRoute, Polarity, Trigger};

use super::interrupts::{COM1_VECTOR, InterruptError, map_controller};
use crate::memory::mmio::MmioRegion;

const SELECT: usize = 0;
const WINDOW: usize = 0x10;
const VERSION: u8 = 1;
const DELIVERY_PENDING: u32 = 1 << 12;
const MASKED: u32 = 1 << 16;
const MASKED_ENTRY: u32 = MASKED | 254;

#[derive(Clone, Copy)]
pub(super) struct Controller {
    registers: MmioRegion,
    pub(super) descriptor: IoApic,
    pub(super) last_pin: u8,
}

impl Controller {
    pub(super) fn map(descriptor: IoApic, local_address: u64) -> Result<Self, InterruptError> {
        let physical = u64::from(descriptor.address);
        if physical == local_address {
            return Err(InterruptError::BadControllerPage);
        }

        let registers = map_controller(physical)?;
        let mut controller = Self {
            registers,
            descriptor,
            last_pin: 0,
        };
        let version = controller.read(VERSION);
        if version == u32::MAX {
            return Err(InterruptError::BadIoApic);
        }
        let [_, _, last_pin, _] = version.to_le_bytes();
        controller.last_pin = last_pin;
        Ok(controller)
    }

    fn read(&self, register: u8) -> u32 {
        self.registers.write32(SELECT, u32::from(register));
        self.registers.read32(WINDOW)
    }

    fn write(&self, register: u8, value: u32) {
        self.registers.write32(SELECT, u32::from(register));
        self.registers.write32(WINDOW, value);
    }

    pub(super) fn mask_pins(&self) {
        for pin in 0..=self.last_pin {
            self.write(low_register(pin), MASKED_ENTRY);
        }
    }

    pub(super) fn wait_for_delivery_idle(&self) -> Result<(), InterruptError> {
        for pin in 0..=self.last_pin {
            let register = low_register(pin);
            if !(0..100_000).any(|_| self.read(register) & DELIVERY_PENDING == 0) {
                return Err(InterruptError::DeliveryPending);
            }
        }
        Ok(())
    }

    pub(super) fn route_serial(&self, route: IoApicRoute, destination: u8) {
        let pin = route.pin;
        let register = low_register(pin);
        let entry = Redirection::serial(destination, route.polarity, route.trigger);
        self.write(register + 1, entry.high);
        self.write(register, entry.low | MASKED);

        #[cfg(feature = "test-apic")]
        {
            assert!(self.pin_masked(pin));
            super::serial::testing::queue_loopback_byte(b'L');
        }

        self.write(register, entry.low);
        #[cfg(feature = "test-apic")]
        assert!(
            !self.pin_masked(pin),
            "serial pin must be unmasked before draining"
        );
        super::serial::receive_interrupt();

        #[cfg(feature = "test-apic")]
        assert_eq!(crate::console::try_read_byte(), Some(b'L'));
    }

    #[cfg(feature = "test-apic")]
    pub(super) fn seed_unused_pin(&self, serial_pin: Option<u8>) -> Option<u8> {
        const EXTINT: u32 = 7 << 8;
        let pin = (0..=self.last_pin)
            .rev()
            .find(|pin| Some(*pin) != serial_pin)?;
        let register = low_register(pin);
        self.write(register, EXTINT);
        assert_eq!(self.read(register) & (MASKED | (7 << 8)), EXTINT);
        Some(pin)
    }

    #[cfg(feature = "test-apic")]
    pub(super) fn check_takeover_pin(&self, pin: u8) {
        assert_eq!(self.read(low_register(pin)), MASKED_ENTRY);
    }

    #[cfg(feature = "test-apic")]
    pub(super) fn check_masks(&self, serial_pin: Option<u8>) {
        for pin in 0..=self.last_pin {
            assert_eq!(self.pin_masked(pin), Some(pin) != serial_pin);
        }
    }

    #[cfg(feature = "test-apic")]
    fn pin_masked(&self, pin: u8) -> bool {
        self.read(low_register(pin)) & MASKED != 0
    }
}

fn low_register(pin: u8) -> u8 {
    // The ACPI routing check bounds each controller to a last pin of 119.
    0x10 + 2 * pin
}

#[derive(Debug, PartialEq, Eq)]
struct Redirection {
    high: u32,
    low: u32,
}

impl Redirection {
    fn serial(destination: u8, polarity: Polarity, trigger: Trigger) -> Self {
        let polarity_bit = u32::from(polarity == Polarity::ActiveLow) << 13;
        let trigger_bit = u32::from(trigger == Trigger::Level) << 15;
        Self {
            high: u32::from(destination) << 24,
            low: u32::from(COM1_VECTOR) | polarity_bit | trigger_bit,
        }
    }
}

#[cfg(feature = "test-apic")]
pub(super) fn check_redirection_builder() {
    assert_eq!(
        Redirection::serial(0xa5, Polarity::ActiveLow, Trigger::Level),
        Redirection {
            high: 0xa500_0000,
            low: 0xa030
        }
    );
    assert_eq!(
        Redirection::serial(1, Polarity::ActiveHigh, Trigger::Edge),
        Redirection {
            high: 0x0100_0000,
            low: 0x30
        }
    );
}
