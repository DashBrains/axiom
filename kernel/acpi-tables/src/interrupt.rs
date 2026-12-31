use crate::table::{Error, SdtHeader, SdtLayout};

const MADT_FIXED_BYTES: usize = 44;
const MAX_IO_APICS: usize = 8;
const MAX_OVERRIDES: usize = 16;
const PAGE_BYTES: u32 = 4096;
const MAX_IO_APIC_LAST_PIN: u8 = 119;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IoApic {
    pub address: u32,
    pub gsi_base: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct InterruptOverride {
    pub(crate) source: u8,
    pub(crate) gsi: u32,
    pub(crate) flags: u16,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Polarity {
    ActiveHigh,
    ActiveLow,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Trigger {
    Edge,
    Level,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct IsaRoute {
    pub(crate) gsi: u32,
    pub(crate) polarity: Polarity,
    pub(crate) trigger: Trigger,
}

/// I/O APIC input and signal settings for an ISA interrupt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IoApicRoute {
    pub controller: IoApic,
    pub pin: u8,
    pub polarity: Polarity,
    pub trigger: Trigger,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Madt {
    io_apics: [Option<IoApic>; MAX_IO_APICS],
    overrides: [Option<InterruptOverride>; MAX_OVERRIDES],
    processor_ids: [u8; 255],
    processor_count: usize,
    processor_entries: usize,
}

impl Madt {
    pub const SIGNATURE: [u8; 4] = *b"APIC";

    /// Decodes the processors, I/O APICs and interrupt overrides.
    ///
    /// # Errors
    ///
    /// Rejects an invalid table, malformed entries, invalid I/O APIC
    /// addresses, duplicate addresses, bases or sources, non-ISA overrides
    /// and counts above the per-type limits.
    pub fn parse(header: &SdtHeader, bytes: &[u8]) -> Result<Self, Error> {
        header.validate(
            bytes,
            SdtLayout {
                signature: Self::SIGNATURE,
                minimum: MADT_FIXED_BYTES,
            },
        )?;

        let mut madt = Self {
            io_apics: [None; MAX_IO_APICS],
            overrides: [None; MAX_OVERRIDES],
            processor_ids: [0; 255],
            processor_count: 0,
            processor_entries: 0,
        };
        let mut rest = bytes.get(MADT_FIXED_BYTES..).ok_or(Error::Truncated)?;
        while !rest.is_empty() {
            let &[kind, length, ..] = rest else {
                return Err(Error::Truncated);
            };
            if length < 2 {
                return Err(Error::MadtEntryLength(kind));
            }

            let (entry, remaining) = rest
                .split_at_checked(usize::from(length))
                .ok_or(Error::MadtEntryLength(kind))?;
            match kind {
                0 | 9 => madt.add_processor(kind, entry)?,
                1 => madt.add_io_apic(entry)?,
                2 => madt.add_override(entry)?,
                _ => {}
            }
            rest = remaining;
        }

        Ok(madt)
    }

    /// Processor entries in the table, including disabled and repeated entries.
    pub const fn processor_entries(&self) -> usize {
        self.processor_entries
    }

    /// Enabled processors with an xAPIC destination, in table order, once per ID.
    pub fn processor_ids(&self) -> impl Iterator<Item = u8> + '_ {
        self.processor_ids
            .iter()
            .take(self.processor_count)
            .copied()
    }

    fn add_processor(&mut self, kind: u8, entry: &[u8]) -> Result<(), Error> {
        let (id, flags) = match entry {
            [0, _, _, id, a, b, c, d] => (u32::from(*id), [*a, *b, *c, *d]),
            [9, _, _, _, a, b, c, d, e, f, g, h, _, _, _, _] => {
                (u32::from_le_bytes([*a, *b, *c, *d]), [*e, *f, *g, *h])
            }
            _ => return Err(Error::MadtEntryLength(kind)),
        };
        self.processor_entries += 1;
        if u32::from_le_bytes(flags) & 1 == 0 {
            return Ok(());
        }
        let Ok(id) = u8::try_from(id) else {
            return Ok(());
        };
        if id != u8::MAX
            && !self.processor_ids().any(|seen| seen == id)
            && let Some(slot) = self.processor_ids.get_mut(self.processor_count)
        {
            *slot = id;
            self.processor_count += 1;
        }
        Ok(())
    }

    pub fn io_apics(&self) -> impl Iterator<Item = IoApic> + '_ {
        self.io_apics.iter().flatten().copied()
    }

    pub(crate) fn overrides(&self) -> impl Iterator<Item = InterruptOverride> + '_ {
        self.overrides.iter().flatten().copied()
    }

    /// Resolves an ISA source to an I/O APIC input. Supply one inclusive last
    /// pin per controller, in the order returned by [`Self::io_apics`].
    ///
    /// Sources without an override map one to one, active high and edge
    /// triggered. Bus-conforming flags use the same polarity and trigger.
    /// The result reports the trigger mode for the caller's route policy.
    ///
    /// # Errors
    ///
    /// Rejects a mismatched pin count, a last pin above 119, a range end
    /// above 32 bits, overlapping ranges, a reserved polarity or trigger
    /// for the requested source, or an interrupt outside all ranges.
    pub fn io_apic_route(&self, source: u8, last_pins: &[u8]) -> Result<IoApicRoute, Error> {
        let count = self.io_apics().count();
        if count != last_pins.len() {
            return Err(Error::IoApicPinCounts {
                expected: count,
                actual: last_pins.len(),
            });
        }

        let route = self.isa_route(source)?;
        let mut destination = None;
        let mut ranges = [None; MAX_IO_APICS];
        for (index, (controller, &last_pin)) in self.io_apics().zip(last_pins).enumerate() {
            let base = controller.gsi_base;
            if last_pin > MAX_IO_APIC_LAST_PIN {
                return Err(Error::IoApicLastPin {
                    gsi_base: base,
                    last_pin,
                });
            }
            let end = base
                .checked_add(u32::from(last_pin))
                .ok_or(Error::IoApicRangeOverflow(base))?;
            for &(other_base, other_end) in ranges.iter().flatten() {
                if base <= other_end && other_base <= end {
                    return Err(Error::IoApicRangeOverlap(other_base, base));
                }
            }
            let slot = ranges.get_mut(index).ok_or(Error::TooManyIoApics)?;
            *slot = Some((base, end));

            let pin = route
                .gsi
                .checked_sub(base)
                .and_then(|offset| u8::try_from(offset).ok());
            if let Some(pin) = pin.filter(|pin| *pin <= last_pin) {
                destination = Some(IoApicRoute {
                    controller,
                    pin,
                    polarity: route.polarity,
                    trigger: route.trigger,
                });
            }
        }

        destination.ok_or(Error::NoIoApicForGsi(route.gsi))
    }

    pub(crate) fn isa_route(&self, source: u8) -> Result<IsaRoute, Error> {
        let Some(entry) = self.overrides().find(|entry| entry.source == source) else {
            return Ok(IsaRoute {
                gsi: u32::from(source),
                polarity: Polarity::ActiveHigh,
                trigger: Trigger::Edge,
            });
        };

        let polarity = match entry.flags & 0b11 {
            0 | 1 => Polarity::ActiveHigh,
            3 => Polarity::ActiveLow,
            _ => return Err(Error::ReservedPolarity(source)),
        };
        let trigger = match (entry.flags >> 2) & 0b11 {
            0 | 1 => Trigger::Edge,
            3 => Trigger::Level,
            _ => return Err(Error::ReservedTrigger(source)),
        };

        Ok(IsaRoute {
            gsi: entry.gsi,
            polarity,
            trigger,
        })
    }

    fn add_io_apic(&mut self, bytes: &[u8]) -> Result<(), Error> {
        let &[1, 12, _, _, a0, a1, a2, a3, g0, g1, g2, g3] = bytes else {
            return Err(Error::MadtEntryLength(1));
        };
        let address = u32::from_le_bytes([a0, a1, a2, a3]);
        let gsi_base = u32::from_le_bytes([g0, g1, g2, g3]);

        if address == 0 || !address.is_multiple_of(PAGE_BYTES) {
            return Err(Error::IoApicAddress(address));
        }
        for io_apic in self.io_apics() {
            if io_apic.address == address {
                return Err(Error::DuplicateIoApicAddress(address));
            }
            if io_apic.gsi_base == gsi_base {
                return Err(Error::DuplicateIoApicBase(gsi_base));
            }
        }

        let slot = self
            .io_apics
            .iter_mut()
            .find(|slot| slot.is_none())
            .ok_or(Error::TooManyIoApics)?;
        *slot = Some(IoApic { address, gsi_base });
        Ok(())
    }

    fn add_override(&mut self, bytes: &[u8]) -> Result<(), Error> {
        let &[2, 10, bus, source, g0, g1, g2, g3, f0, f1] = bytes else {
            return Err(Error::MadtEntryLength(2));
        };
        if bus != 0 {
            return Err(Error::OverrideBus(bus));
        }
        if self.overrides().any(|entry| entry.source == source) {
            return Err(Error::DuplicateOverrideSource(source));
        }

        let gsi = u32::from_le_bytes([g0, g1, g2, g3]);
        let flags = u16::from_le_bytes([f0, f1]);
        let slot = self
            .overrides
            .iter_mut()
            .find(|slot| slot.is_none())
            .ok_or(Error::TooManyOverrides)?;
        *slot = Some(InterruptOverride { source, gsi, flags });
        Ok(())
    }
}
