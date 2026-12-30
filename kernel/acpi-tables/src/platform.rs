use crate::table::{Error, SdtHeader, SdtLayout, field};

const MIN_FADT_BYTES: usize = 116;
const HARDWARE_REDUCED_ACPI: u32 = 1 << 20;
const MIN_MCFG_BYTES: usize = 44;
const MAX_MCFG_ALLOCATIONS: usize = 16;

#[derive(Debug, PartialEq, Eq)]
pub struct Fadt {
    /// The usable PM timer I/O port, if the table describes one.
    pub pm_timer_port: Option<u16>,
}

impl Fadt {
    pub const SIGNATURE: [u8; 4] = *b"FACP";

    /// Returns the timer port, preferring a usable extended address.
    /// A port outside the allowed range is unusable. An unusable extended
    /// port permits fallback to a usable legacy port. Hardware-reduced ACPI
    /// provides no timer.
    ///
    /// # Errors
    ///
    /// Rejects an invalid or truncated FADT.
    pub fn parse(header: &SdtHeader, bytes: &[u8]) -> Result<Self, Error> {
        header.validate(
            bytes,
            SdtLayout {
                signature: Self::SIGNATURE,
                minimum: MIN_FADT_BYTES,
            },
        )?;

        let flags = u32::from_le_bytes(field(bytes, 112)?);
        let pm_timer_port = if flags & HARDWARE_REDUCED_ACPI != 0 {
            None
        } else {
            extended_timer_port(bytes).or_else(|| legacy_timer_port(bytes))
        };

        Ok(Self { pm_timer_port })
    }
}

fn extended_timer_port(bytes: &[u8]) -> Option<u16> {
    let [1, 32, 0, 0 | 3, a0, a1, a2, a3, a4, a5, a6, a7] = field(bytes, 208).ok()? else {
        return None;
    };
    timer_port(u64::from_le_bytes([a0, a1, a2, a3, a4, a5, a6, a7]))
}

fn legacy_timer_port(bytes: &[u8]) -> Option<u16> {
    let [4] = field(bytes, 91).ok()? else {
        return None;
    };
    let address = u32::from_le_bytes(field(bytes, 76).ok()?);
    timer_port(u64::from(address))
}

fn timer_port(address: u64) -> Option<u16> {
    let port = u16::try_from(address).ok()?;
    let usable = (0x400..=0xfffc).contains(&port)
        && port.is_multiple_of(4)
        && !(0xcf8..=0xcff).contains(&port);
    usable.then_some(port)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct McfgAllocation {
    pub base: u64,
    pub segment: u16,
    pub first_bus: u8,
    pub last_bus: u8,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Mcfg {
    allocations: [Option<McfgAllocation>; MAX_MCFG_ALLOCATIONS],
}

impl Mcfg {
    pub const SIGNATURE: [u8; 4] = *b"MCFG";

    /// # Errors
    ///
    /// Rejects an invalid table, a partial record, too many allocations,
    /// reversed or overlapping bus ranges within a segment and address overflow.
    pub fn parse(header: &SdtHeader, bytes: &[u8]) -> Result<Self, Error> {
        header.validate(
            bytes,
            SdtLayout {
                signature: Self::SIGNATURE,
                minimum: MIN_MCFG_BYTES,
            },
        )?;

        let body = bytes.get(MIN_MCFG_BYTES..).ok_or(Error::Truncated)?;
        let (records, rest) = body.as_chunks::<16>();
        if !rest.is_empty() {
            return Err(Error::InvalidLength);
        }
        if records.len() > MAX_MCFG_ALLOCATIONS {
            return Err(Error::TooManyMcfgAllocations);
        }

        let mut mcfg = Self {
            allocations: [None; MAX_MCFG_ALLOCATIONS],
        };
        for (index, record) in records.iter().enumerate() {
            let allocation = McfgAllocation {
                base: u64::from_le_bytes(field(record, 0)?),
                segment: u16::from_le_bytes(field(record, 8)?),
                first_bus: u8::from_le_bytes(field(record, 10)?),
                last_bus: u8::from_le_bytes(field(record, 11)?),
            };
            if allocation.first_bus > allocation.last_bus {
                return Err(Error::McfgBusOrder);
            }
            let bytes_through_last_bus = (u64::from(allocation.last_bus) + 1) << 20;
            if allocation
                .base
                .checked_add(bytes_through_last_bus)
                .is_none()
            {
                return Err(Error::McfgAddressOverflow);
            }
            if mcfg.allocations().any(|other| {
                allocation.segment == other.segment
                    && allocation.first_bus <= other.last_bus
                    && other.first_bus <= allocation.last_bus
            }) {
                return Err(Error::McfgBusOverlap(allocation.segment));
            }

            let slot = mcfg
                .allocations
                .get_mut(index)
                .ok_or(Error::TooManyMcfgAllocations)?;
            *slot = Some(allocation);
        }

        Ok(mcfg)
    }

    pub fn allocations(&self) -> impl Iterator<Item = McfgAllocation> + '_ {
        self.allocations.iter().flatten().copied()
    }
}
