use core::fmt;

pub const SDT_HEADER_BYTES: usize = 36;
const MAX_SDT_BYTES: usize = 64 * 1024;

pub(crate) struct SdtLayout {
    pub(crate) signature: [u8; 4],
    pub(crate) minimum: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    Truncated,
    Signature,
    InvalidLength,
    LengthLimit,
    TrailingBytes,
    HeaderChanged,
    Checksum,
    RsdpLegacyChecksum,
    RsdpExtendedChecksum,
    UnsupportedRsdpRevision(u8),
    MissingXsdtAddress,
    TooManyXsdtEntries,
    MadtEntryLength(u8),
    TooManyIoApics,
    IoApicAddress(u32),
    DuplicateIoApicAddress(u32),
    DuplicateIoApicBase(u32),
    IoApicPinCounts { expected: usize, actual: usize },
    IoApicLastPin { gsi_base: u32, last_pin: u8 },
    IoApicRangeOverflow(u32),
    IoApicRangeOverlap(u32, u32),
    NoIoApicForGsi(u32),
    TooManyOverrides,
    OverrideBus(u8),
    DuplicateOverrideSource(u8),
    ReservedPolarity(u8),
    ReservedTrigger(u8),
    TooManyMcfgAllocations,
    McfgBusOrder,
    McfgBusOverlap(u16),
    McfgAddressOverflow,
    McfgBase(u64),
    FadtPortBlock(u64),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Truncated => f.write_str("truncated ACPI data"),
            Self::Signature => f.write_str("unexpected ACPI signature"),
            Self::InvalidLength => f.write_str("invalid ACPI length"),
            Self::LengthLimit => f.write_str("ACPI length exceeds its limit"),
            Self::TrailingBytes => f.write_str("bytes follow the declared ACPI length"),
            Self::HeaderChanged => f.write_str("ACPI header changed between copies"),
            Self::Checksum => f.write_str("invalid ACPI table checksum"),
            Self::RsdpLegacyChecksum => f.write_str("invalid RSDP legacy checksum"),
            Self::RsdpExtendedChecksum => f.write_str("invalid RSDP extended checksum"),
            Self::UnsupportedRsdpRevision(revision) => {
                write!(f, "unsupported RSDP revision {revision}")
            }
            Self::MissingXsdtAddress => f.write_str("RSDP has no XSDT address"),
            Self::TooManyXsdtEntries => f.write_str("too many XSDT entries"),
            Self::MadtEntryLength(kind) => write!(f, "invalid MADT entry length for type {kind}"),
            Self::TooManyIoApics => f.write_str("too many I/O APICs"),
            Self::IoApicAddress(address) => write!(f, "invalid I/O APIC address {address:#x}"),
            Self::DuplicateIoApicAddress(address) => {
                write!(f, "duplicate I/O APIC address {address:#x}")
            }
            Self::DuplicateIoApicBase(base) => {
                write!(f, "duplicate I/O APIC interrupt base {base}")
            }
            Self::IoApicPinCounts { expected, actual } => {
                write!(f, "expected {expected} I/O APIC pin limits, got {actual}")
            }
            Self::IoApicLastPin { gsi_base, last_pin } => {
                write!(
                    f,
                    "invalid last pin {last_pin} for I/O APIC at interrupt base {gsi_base}"
                )
            }
            Self::IoApicRangeOverflow(base) => {
                write!(f, "I/O APIC interrupt range overflows at base {base}")
            }
            Self::IoApicRangeOverlap(first, second) => {
                write!(
                    f,
                    "overlapping I/O APIC interrupt ranges at bases {first} and {second}"
                )
            }
            Self::NoIoApicForGsi(gsi) => write!(f, "no I/O APIC covers interrupt {gsi}"),
            Self::TooManyOverrides => f.write_str("too many MADT interrupt overrides"),
            Self::OverrideBus(bus) => write!(f, "unsupported interrupt override bus {bus}"),
            Self::DuplicateOverrideSource(source) => {
                write!(f, "duplicate interrupt override for source {source}")
            }
            Self::ReservedPolarity(source) => {
                write!(f, "reserved interrupt polarity for source {source}")
            }
            Self::ReservedTrigger(source) => {
                write!(f, "reserved interrupt trigger for source {source}")
            }
            Self::TooManyMcfgAllocations => f.write_str("too many MCFG allocations"),
            Self::McfgBusOrder => f.write_str("MCFG first bus exceeds last bus"),
            Self::McfgBusOverlap(segment) => {
                write!(f, "overlapping MCFG bus ranges in segment {segment}")
            }
            Self::McfgAddressOverflow => f.write_str("MCFG address range overflows"),
            Self::McfgBase(base) => write!(f, "invalid MCFG base address {base:#x}"),
            Self::FadtPortBlock(address) => write!(f, "invalid FADT port block at {address:#x}"),
        }
    }
}

impl core::error::Error for Error {}

/// The first copy of a system description table header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SdtHeader {
    bytes: [u8; SDT_HEADER_BYTES],
    signature: [u8; 4],
    length: u32,
}

impl SdtHeader {
    /// Reads a header for table selection. The table parser validates its contents.
    ///
    /// # Errors
    ///
    /// Returns `Truncated` if fewer than 36 bytes are available.
    pub fn read(bytes: &[u8]) -> Result<Self, Error> {
        let bytes = field(bytes, 0)?;
        let signature = field(&bytes, 0)?;
        let length = u32::from_le_bytes(field(&bytes, 4)?);
        Ok(Self {
            bytes,
            signature,
            length,
        })
    }

    pub const fn signature(&self) -> [u8; 4] {
        self.signature
    }

    /// Returns the number of bytes to copy for the complete table.
    ///
    /// # Errors
    ///
    /// Rejects lengths below the header size or above 64 KiB.
    pub fn table_length(&self) -> Result<usize, Error> {
        bounded_length(self.length, SDT_HEADER_BYTES, MAX_SDT_BYTES)
    }

    pub(crate) fn validate(&self, bytes: &[u8], layout: SdtLayout) -> Result<(), Error> {
        if self.signature != layout.signature {
            return Err(Error::Signature);
        }

        let length = self.table_length()?;
        if length < layout.minimum {
            return Err(Error::InvalidLength);
        }

        exact_length(bytes, length)?;
        if field::<SDT_HEADER_BYTES>(bytes, 0)? != self.bytes {
            return Err(Error::HeaderChanged);
        }
        if !checksum_valid(bytes) {
            return Err(Error::Checksum);
        }

        Ok(())
    }
}

pub(crate) fn field<const N: usize>(bytes: &[u8], offset: usize) -> Result<[u8; N], Error> {
    bytes
        .get(offset..)
        .and_then(<[u8]>::first_chunk)
        .copied()
        .ok_or(Error::Truncated)
}

pub(crate) fn bounded_length(length: u32, minimum: usize, maximum: usize) -> Result<usize, Error> {
    let length = usize::try_from(length).map_err(|_| Error::LengthLimit)?;
    if length < minimum {
        return Err(Error::InvalidLength);
    }
    if length > maximum {
        return Err(Error::LengthLimit);
    }
    Ok(length)
}

pub(crate) fn exact_length(bytes: &[u8], length: usize) -> Result<(), Error> {
    match bytes.len().cmp(&length) {
        core::cmp::Ordering::Less => Err(Error::Truncated),
        core::cmp::Ordering::Equal => Ok(()),
        core::cmp::Ordering::Greater => Err(Error::TrailingBytes),
    }
}

pub(crate) fn checksum_valid(bytes: &[u8]) -> bool {
    bytes.iter().copied().fold(0_u8, u8::wrapping_add) == 0
}
