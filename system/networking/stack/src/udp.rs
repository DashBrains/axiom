//! UDP (RFC 768) over IPv4: strict parsing and checksums.
//!
//! Parsing checks room for a header (`Truncated`), a length of at least the
//! header (`Malformed`) and within the packet (`Length`), and the checksum
//! over the IPv4 pseudo-header (`Checksum`), unless it is zero (none sent).
//! Every datagram the stack sends carries a checksum.

use net_protocol::DropReason;

use crate::Ipv4Address;
use crate::ipv4::{PROTOCOL_UDP, checksum_of};

pub const HEADER: usize = 8;

/// A parsed datagram, borrowing its data.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Datagram<'a> {
    pub source_port: u16,
    pub destination_port: u16,
    pub data: &'a [u8],
}

fn pseudo_header(source: Ipv4Address, destination: Ipv4Address, length: usize) -> [u8; 12] {
    let mut out = [0u8; 12];
    out[..4].copy_from_slice(&source);
    out[4..8].copy_from_slice(&destination);
    out[9] = PROTOCOL_UDP;
    out[10..12].copy_from_slice(&(length as u16).to_be_bytes());
    out
}

pub fn parse(
    source: Ipv4Address,
    destination: Ipv4Address,
    bytes: &[u8],
) -> Result<Datagram<'_>, DropReason> {
    let header: &[u8; HEADER] = bytes.first_chunk().ok_or(DropReason::Truncated)?;
    let length = usize::from(u16::from_be_bytes([header[4], header[5]]));
    if length < HEADER {
        return Err(DropReason::Malformed);
    }
    let datagram = bytes.get(..length).ok_or(DropReason::Length)?;
    let sent_sum = u16::from_be_bytes([header[6], header[7]]);
    if sent_sum != 0 && checksum_of(&[&pseudo_header(source, destination, length), datagram]) != 0 {
        return Err(DropReason::Checksum);
    }
    Ok(Datagram {
        source_port: u16::from_be_bytes([header[0], header[1]]),
        destination_port: u16::from_be_bytes([header[2], header[3]]),
        data: datagram.get(HEADER..).unwrap_or(&[]),
    })
}

/// Writes a datagram with its checksum into `out`; returns its length, or
/// `None` if `out` is too small.
pub fn write(
    out: &mut [u8],
    source: Ipv4Address,
    destination: Ipv4Address,
    datagram: &Datagram<'_>,
) -> Option<usize> {
    let length = HEADER + datagram.data.len();
    let out = out.get_mut(..length)?;
    out[0..2].copy_from_slice(&datagram.source_port.to_be_bytes());
    out[2..4].copy_from_slice(&datagram.destination_port.to_be_bytes());
    out[4..6].copy_from_slice(&(length as u16).to_be_bytes());
    out[6..8].copy_from_slice(&[0, 0]);
    out[HEADER..].copy_from_slice(datagram.data);
    let mut sum = checksum_of(&[&pseudo_header(source, destination, length), out]);
    // A computed zero is sent as all ones; zero means "no checksum".
    if sum == 0 {
        sum = 0xffff;
    }
    out[6..8].copy_from_slice(&sum.to_be_bytes());
    Some(length)
}
