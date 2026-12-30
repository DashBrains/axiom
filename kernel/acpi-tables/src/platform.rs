use core::ops::Range;

use crate::table::{Error, SdtHeader, SdtLayout, field};

const MIN_FADT_BYTES: usize = 116;
const HARDWARE_REDUCED_ACPI: u32 = 1 << 20;
const MIN_MCFG_BYTES: usize = 44;
const MAX_MCFG_ALLOCATIONS: usize = 16;
const BUS_BYTES: u64 = 1 << 20;
const PORTS_END: u32 = 0x1_0000;

#[derive(Debug, PartialEq, Eq)]
pub struct Fadt {
    /// The usable PM timer I/O port, if the table describes one.
    pub pm_timer_port: Option<u16>,
    /// The I/O ports that the firmware keeps for itself. An odd block is an
    /// error here and leaves the timer alone.
    pub port_blocks: Result<PortBlocks, Error>,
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

        Ok(Self {
            pm_timer_port,
            port_blocks: PortBlocks::read(bytes),
        })
    }
}

/// The offsets of a register block in the FADT.
struct BlockFields {
    /// 32-bit port number.
    legacy: usize,
    /// 8-bit length in bytes.
    length: usize,
    /// Extended address of 12 bytes, which a short table does not have.
    extended: usize,
}

/// Power management event and control blocks, the timer, and the two blocks
/// for general events.
const BLOCKS: [BlockFields; 8] = [
    BlockFields::new(56, 88, 148),
    BlockFields::new(60, 88, 160),
    BlockFields::new(64, 89, 172),
    BlockFields::new(68, 89, 184),
    BlockFields::new(72, 90, 196),
    BlockFields::new(76, 91, 208),
    BlockFields::new(80, 92, 220),
    BlockFields::new(84, 93, 232),
];
const SYSTEM_COMMAND: usize = 48;
/// The reset register, and the control and status registers for sleep.
const SINGLE_REGISTERS: [usize; 3] = [116, 244, 256];
const MAX_PORT_BLOCKS: usize = 2 * BLOCKS.len() + SINGLE_REGISTERS.len() + 1;

impl BlockFields {
    const fn new(legacy: usize, length: usize, extended: usize) -> Self {
        Self {
            legacy,
            length,
            extended,
        }
    }
}

/// The I/O ports named by the FADT: power management, general events, the
/// system command, the reset, and sleep. Where a block has an old and an
/// extended address, both count.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PortBlocks {
    blocks: [Option<(u32, u32)>; MAX_PORT_BLOCKS],
}

impl PortBlocks {
    fn read(bytes: &[u8]) -> Result<Self, Error> {
        let mut found = Self {
            blocks: [None; MAX_PORT_BLOCKS],
        };
        let mut slots = found.blocks.iter_mut();
        let mut add = |block: Option<(u32, u32)>| {
            if let (Some(block), Some(slot)) = (block, slots.next()) {
                *slot = Some(block);
            }
        };

        let command = u32::from_le_bytes(field(bytes, SYSTEM_COMMAND)?);
        add(port_block(u64::from(command), 1)?);
        for block in &BLOCKS {
            let legacy = u32::from_le_bytes(field(bytes, block.legacy)?);
            let [length] = field(bytes, block.length)?;
            let extended = extended_block(bytes, block.extended, u32::from(length))?;
            // Without a length of its own, the old address has that of the
            // extended one.
            let length = match (length, extended) {
                (0, Some((start, end))) => end - start,
                _ => u32::from(length),
            };
            add(port_block(u64::from(legacy), length)?);
            add(extended);
        }
        for offset in SINGLE_REGISTERS {
            add(extended_block(bytes, offset, 1)?);
        }

        Ok(found)
    }

    pub fn iter(&self) -> impl Iterator<Item = Range<u32>> + '_ {
        self.blocks.iter().flatten().map(|&(start, end)| start..end)
    }
}

/// A generic address with at least `minimum` bytes, and with all that its
/// bits or one access touch. `None` if the table ends before it, if it is
/// empty, or if it is not in I/O space.
fn extended_block(bytes: &[u8], offset: usize, minimum: u32) -> Result<Option<(u32, u32)>, Error> {
    if bytes.len() <= offset {
        return Ok(None);
    }
    let [space, bits, first_bit, access_size, address @ ..] = field::<12>(bytes, offset)?;
    if space != 1 {
        return Ok(None);
    }
    let bytes_of_bits = (u32::from(first_bit) + u32::from(bits)).div_ceil(8);
    // From 1 for a byte to 4 for eight bytes. Higher values are reserved.
    let bytes_of_access = match access_size {
        0 => 0,
        1 => 1,
        2 => 2,
        3 => 4,
        4.. => 8,
    };
    port_block(
        u64::from_le_bytes(address),
        minimum.max(bytes_of_bits).max(bytes_of_access),
    )
}

/// Start and end of a block. Address 0 means that there is none.
fn port_block(address: u64, length: u32) -> Result<Option<(u32, u32)>, Error> {
    if address == 0 {
        return Ok(None);
    }
    let start = u32::try_from(address).map_err(|_| Error::FadtPortBlock(address))?;
    let end = start
        .checked_add(length)
        .filter(|&end| length != 0 && end <= PORTS_END)
        .ok_or(Error::FadtPortBlock(address))?;
    Ok(Some((start, end)))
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

impl McfgAllocation {
    /// The memory in which the registers of these buses appear.
    ///
    /// # Errors
    ///
    /// Rejects a base that is 0 or not aligned to the space of one bus, and an
    /// overflow. The real place is not known then.
    pub fn range(&self) -> Result<Range<u64>, Error> {
        if self.base == 0 || !self.base.is_multiple_of(BUS_BYTES) {
            return Err(Error::McfgBase(self.base));
        }
        let start = u64::from(self.first_bus) * BUS_BYTES;
        let end = (u64::from(self.last_bus) + 1) * BUS_BYTES;
        let address = |offset| {
            self.base
                .checked_add(offset)
                .ok_or(Error::McfgAddressOverflow)
        };
        Ok(address(start)?..address(end)?)
    }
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
            let bytes_through_last_bus = (u64::from(allocation.last_bus) + 1) * BUS_BYTES;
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
