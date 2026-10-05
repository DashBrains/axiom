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

pub fn parse(bytes: &[u8]) -> Result<Packet<'_>, DropReason> {
    let fixed: &[u8; HEADER] = bytes.first_chunk().ok_or(DropReason::Truncated)?;
    let version = fixed[0] >> 4;
    let header = usize::from(fixed[0] & 0x0f) * 4;
    if version != 4 || header < HEADER {
        return Err(DropReason::Malformed);
    }
    let whole = bytes.get(..header).ok_or(DropReason::Truncated)?;
    if checksum(whole) != 0 {
        return Err(DropReason::Checksum);
    }
    let total = usize::from(u16::from_be_bytes([fixed[2], fixed[3]]));
    if total < header {
        return Err(DropReason::Malformed);
    }
    let payload = bytes.get(header..total).ok_or(DropReason::Length)?;
    let flags = u16::from_be_bytes([fixed[6], fixed[7]]);
    if flags & RESERVED != 0 {
        return Err(DropReason::Malformed);
    }
    Ok(Packet {
        source: [fixed[12], fixed[13], fixed[14], fixed[15]],
        destination: [fixed[16], fixed[17], fixed[18], fixed[19]],
        protocol: fixed[9],
        ttl: fixed[8],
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
    !(sum as u16)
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
/// checksum.
pub fn write_header(out: &mut [u8; HEADER], header: &Header) {
    let total = (HEADER + header.payload) as u16;
    out[0] = 0x45;
    out[1] = 0;
    out[2..4].copy_from_slice(&total.to_be_bytes());
    out[4..6].copy_from_slice(&header.ident.to_be_bytes());
    out[6..8].copy_from_slice(&DONT_FRAGMENT.to_be_bytes());
    out[8] = header.ttl;
    out[9] = header.protocol;
    out[10..12].copy_from_slice(&[0, 0]);
    out[12..16].copy_from_slice(&header.source);
    out[16..20].copy_from_slice(&header.destination);
    let sum = checksum(out);
    out[10..12].copy_from_slice(&sum.to_be_bytes());
}

/// Whether `address` may be a packet's source: not 0.0.0.0, not a
/// broadcast, multicast, or reserved (240/4) address.
pub const fn valid_source(address: Ipv4Address) -> bool {
    !matches!(address, [0, 0, 0, 0]) && address[0] < 224
}
