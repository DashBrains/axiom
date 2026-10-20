//! IPv4 headers: strict parsing, checksums, and serialization.
//!
//! Parsing checks, in order: room for a header (`Truncated`), version 4
//! and a header length of at least 20 (`Malformed`), room for the whole
//! header (`Truncated`), the header checksum (`Checksum`), a total length
//! covering the header (`Malformed`) and within the frame (`Length`), and
//! the reserved flag (`Malformed`). Bytes after the total length are link
//! padding and are ignored. Options are allowed and skipped.

use net_protocol::DropReason;

use crate::Ipv4Address;

pub const HEADER: usize = 20;
pub const PROTOCOL_ICMP: u8 = 1;
pub const PROTOCOL_TCP: u8 = 6;
pub const PROTOCOL_UDP: u8 = 17;
/// The limited broadcast address (RFC 919).
pub const BROADCAST: Ipv4Address = [255; 4];
/// "Don't fragment": set on everything the stack sends.
const DONT_FRAGMENT: u16 = 0x4000;
const RESERVED: u16 = 0x8000;
const MORE_FRAGMENTS: u16 = 0x2000;
const OFFSET: u16 = 0x1fff;

/// The two addresses of a packet.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Addresses {
    pub source: Ipv4Address,
    pub destination: Ipv4Address,
}

/// A parsed packet, borrowing its payload.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Packet<'a> {
    pub source: Ipv4Address,
    pub destination: Ipv4Address,
    pub protocol: u8,
    pub ttl: u8,
    /// A fragment: more fragments follow, or this one is not the first.
    pub fragment: bool,
    pub payload: &'a [u8],
}

/// Parses a packet, checking in the order the module documents.
///
/// # Errors
///
/// The [`DropReason`] of the first check that fails.
pub fn parse(bytes: &[u8]) -> Result<Packet<'_>, DropReason> {
    let fixed: &[u8; HEADER] = bytes.first_chunk().ok_or(DropReason::Truncated)?;
    let [
        version_and_length,
        _,
        total0,
        total1,
        _,
        _,
        flags0,
        flags1,
        ttl,
        protocol,
        _,
        _,
        source0,
        source1,
        source2,
        source3,
        destination0,
        destination1,
        destination2,
        destination3,
    ] = *fixed;

    let version = version_and_length >> 4;
    let header = usize::from(version_and_length & 0x0f) * 4;
    if version != 4 || header < HEADER {
        return Err(DropReason::Malformed);
    }
    let whole = bytes.get(..header).ok_or(DropReason::Truncated)?;
    if checksum(whole) != 0 {
        return Err(DropReason::Checksum);
    }
    let total = usize::from(u16::from_be_bytes([total0, total1]));
    if total < header {
        return Err(DropReason::Malformed);
    }
    let payload = bytes.get(header..total).ok_or(DropReason::Length)?;
    let flags = u16::from_be_bytes([flags0, flags1]);
    if flags & RESERVED != 0 {
        return Err(DropReason::Malformed);
    }

    Ok(Packet {
        source: [source0, source1, source2, source3],
        destination: [destination0, destination1, destination2, destination3],
        protocol,
        ttl,
        fragment: flags & (MORE_FRAGMENTS | OFFSET) != 0,
        payload,
    })
}

/// The Internet checksum (RFC 1071) of `bytes`. A header holding its own
/// correct checksum sums to 0.
pub fn checksum(bytes: &[u8]) -> u16 {
    checksum_of(&[bytes])
}

/// The Internet checksum of `parts` taken as one sequence. Every part but
/// the last must have an even length (UDP's pseudo-header is 12 bytes).
pub fn checksum_of(parts: &[&[u8]]) -> u16 {
    let mut sum = 0u32;
    for part in parts {
        let (words, rest) = part.as_chunks::<2>();
        sum += words
            .iter()
            .map(|word| u32::from(u16::from_be_bytes(*word)))
            .sum::<u32>();
        if let [last] = rest {
            sum += u32::from(*last) << 8;
        }
        while sum > 0xffff {
            sum = (sum & 0xffff) + (sum >> 16);
        }
    }
    // Folded to 16 bits above: the low two bytes are all of it.
    let [_, _, high, low] = sum.to_be_bytes();
    !u16::from_be_bytes([high, low])
}

/// The pseudo-header that UDP and TCP checksums cover (RFC 768), for a
/// payload of `length` bytes.
pub fn pseudo_header(addresses: Addresses, protocol: u8, length: u16) -> [u8; 12] {
    let [source0, source1, source2, source3] = addresses.source;
    let [destination0, destination1, destination2, destination3] = addresses.destination;
    let [length0, length1] = length.to_be_bytes();

    [
        source0,
        source1,
        source2,
        source3,
        destination0,
        destination1,
        destination2,
        destination3,
        0,
        protocol,
        length0,
        length1,
    ]
}

/// What [`write_header`] writes.
#[derive(Clone, Copy, Debug)]
pub struct Header {
    pub source: Ipv4Address,
    pub destination: Ipv4Address,
    pub protocol: u8,
    pub ttl: u8,
    pub ident: u16,
    pub payload: usize,
}

/// Writes a 20-byte header (no options, "don't fragment") with its
/// checksum. `None`, writing nothing, if the packet would be longer than
/// 65535 bytes.
pub fn write_header(out: &mut [u8; HEADER], header: &Header) -> Option<()> {
    let total = u16::try_from(HEADER + header.payload).ok()?;
    let [total0, total1] = total.to_be_bytes();
    let [ident0, ident1] = header.ident.to_be_bytes();
    let [flags0, flags1] = DONT_FRAGMENT.to_be_bytes();
    let [source0, source1, source2, source3] = header.source;
    let [destination0, destination1, destination2, destination3] = header.destination;

    *out = [
        0x45,
        0,
        total0,
        total1,
        ident0,
        ident1,
        flags0,
        flags1,
        header.ttl,
        header.protocol,
        0,
        0,
        source0,
        source1,
        source2,
        source3,
        destination0,
        destination1,
        destination2,
        destination3,
    ];

    let [sum0, sum1] = checksum(out).to_be_bytes();
    out[10] = sum0;
    out[11] = sum1;
    Some(())
}

/// Whether `address` may be a packet's source: not 0.0.0.0, not a
/// broadcast, multicast, or reserved (240/4) address.
pub const fn valid_source(address: Ipv4Address) -> bool {
    !matches!(address, [0, 0, 0, 0]) && address[0] < 224
}
