use crate::table::{
    Error, SDT_HEADER_BYTES, SdtHeader, SdtLayout, bounded_length, checksum_valid, exact_length,
    field,
};

pub const RSDP_LEGACY_BYTES: usize = 20;
pub const RSDP_HEADER_BYTES: usize = 24;
const MIN_RSDP_BYTES: usize = 36;
const MAX_RSDP_BYTES: usize = 4096;
const MAX_XSDT_ENTRIES: usize = 128;

/// Verified signature, checksum and revision of the 20-byte RSDP prefix.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RsdpLegacy {
    bytes: [u8; RSDP_LEGACY_BYTES],
}

impl RsdpLegacy {
    /// Checks the first 20 bytes before the caller copies the extended length.
    ///
    /// # Errors
    ///
    /// Rejects a short prefix, a wrong signature or legacy checksum, a
    /// revision below 2.
    pub fn read(bytes: &[u8]) -> Result<Self, Error> {
        let legacy = field::<RSDP_LEGACY_BYTES>(bytes, 0)?;
        if field::<8>(&legacy, 0)? != *b"RSD PTR " {
            return Err(Error::Signature);
        }
        if !checksum_valid(&legacy) {
            return Err(Error::RsdpLegacyChecksum);
        }
        let [revision] = field(&legacy, 15)?;
        if revision < 2 {
            return Err(Error::UnsupportedRsdpRevision(revision));
        }

        Ok(Self { bytes: legacy })
    }

    /// Reads the extended length from a second copy of the first 24 bytes.
    ///
    /// # Errors
    ///
    /// Rejects a short copy, a changed legacy prefix or a length outside 36
    /// to 4,096 bytes.
    pub fn read_header(&self, bytes: &[u8]) -> Result<RsdpHeader, Error> {
        let prefix = field(bytes, 0)?;
        if field::<RSDP_LEGACY_BYTES>(&prefix, 0)? != self.bytes {
            return Err(Error::HeaderChanged);
        }
        let length = u32::from_le_bytes(field(&prefix, RSDP_LEGACY_BYTES)?);
        let length = bounded_length(length, MIN_RSDP_BYTES, MAX_RSDP_BYTES)?;

        Ok(RsdpHeader { prefix, length })
    }
}

/// Verified RSDP prefix through the declared length field.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RsdpHeader {
    prefix: [u8; RSDP_HEADER_BYTES],
    length: usize,
}

impl RsdpHeader {
    pub const fn table_length(&self) -> usize {
        self.length
    }

    /// Checks the complete RSDP copy and returns the XSDT address.
    ///
    /// # Errors
    ///
    /// Rejects a mismatched prefix, a length mismatch, an invalid extended
    /// checksum or a zero XSDT address.
    pub fn xsdt_address(&self, bytes: &[u8]) -> Result<u64, Error> {
        exact_length(bytes, self.length)?;
        if field::<RSDP_HEADER_BYTES>(bytes, 0)? != self.prefix {
            return Err(Error::HeaderChanged);
        }
        if !checksum_valid(bytes) {
            return Err(Error::RsdpExtendedChecksum);
        }

        let address = u64::from_le_bytes(field(bytes, 24)?);
        if address == 0 {
            return Err(Error::MissingXsdtAddress);
        }

        Ok(address)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TableLocation {
    pub address: u64,
    pub header: SdtHeader,
}

/// What all entries of the root table say about one signature.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TableSearch {
    /// The first table with the signature.
    pub first: Option<TableLocation>,
    /// Another table has the signature too.
    pub is_repeated: bool,
    /// The header of some entry cannot be read, so that table could have the
    /// signature as well.
    pub has_unreadable: bool,
}

/// Validated XSDT with byte-aligned little-endian entries.
#[derive(Debug, PartialEq, Eq)]
pub struct Xsdt<'a> {
    entries: &'a [[u8; 8]],
}

impl<'a> Xsdt<'a> {
    pub const SIGNATURE: [u8; 4] = *b"XSDT";

    /// # Errors
    ///
    /// Rejects an invalid XSDT, a partial entry or more than 128 entries.
    pub fn parse(header: &SdtHeader, bytes: &'a [u8]) -> Result<Self, Error> {
        header.validate(
            bytes,
            SdtLayout {
                signature: Self::SIGNATURE,
                minimum: SDT_HEADER_BYTES,
            },
        )?;

        let body = bytes.get(SDT_HEADER_BYTES..).ok_or(Error::Truncated)?;
        let (entries, rest) = body.as_chunks();
        if !rest.is_empty() {
            return Err(Error::InvalidLength);
        }
        if entries.len() > MAX_XSDT_ENTRIES {
            return Err(Error::TooManyXsdtEntries);
        }

        Ok(Self { entries })
    }

    pub(crate) fn addresses(&self) -> impl ExactSizeIterator<Item = u64> + '_ {
        self.entries.iter().copied().map(u64::from_le_bytes)
    }

    /// Selects the first readable header with the given signature.
    ///
    /// The callback returns `Ok(None)` for an unreadable header. A readable
    /// match wins even if its length or body later fails validation.
    ///
    /// # Errors
    ///
    /// Propagates a callback error that the caller cannot treat as unreadable.
    pub fn find<E>(
        &self,
        signature: [u8; 4],
        mut read_header: impl FnMut(u64) -> Result<Option<SdtHeader>, E>,
    ) -> Result<Option<TableLocation>, E> {
        for address in self.addresses().filter(|address| *address != 0) {
            if let Some(header) = read_header(address)?
                && header.signature() == signature
            {
                return Ok(Some(TableLocation { address, header }));
            }
        }

        Ok(None)
    }

    /// Looks at every entry, for a table that counts only if it is the only
    /// one. The callback is the one of [`Self::find`], and the first match is
    /// the same.
    ///
    /// # Errors
    ///
    /// Propagates a callback error that the caller cannot treat as unreadable.
    pub fn find_all<E>(
        &self,
        signature: [u8; 4],
        mut read_header: impl FnMut(u64) -> Result<Option<SdtHeader>, E>,
    ) -> Result<TableSearch, E> {
        let mut search = TableSearch {
            first: None,
            is_repeated: false,
            has_unreadable: false,
        };
        for address in self.addresses().filter(|address| *address != 0) {
            let Some(header) = read_header(address)? else {
                search.has_unreadable = true;
                continue;
            };
            if header.signature() != signature {
                continue;
            }
            if search.first.is_some() {
                search.is_repeated = true;
            } else {
                search.first = Some(TableLocation { address, header });
            }
        }

        Ok(search)
    }
}
