//! UDP (RFC 768) over IPv4: strict parsing and checksums.
//!
//! Parsing checks room for a header (`Truncated`), a length of at least the
//! header (`Malformed`) and within the packet (`Length`), and the checksum
//! over the IPv4 pseudo-header (`Checksum`), unless it is zero (none sent).
//! Every datagram the stack sends carries a checksum.

use net_protocol::DropReason;

use crate::Ipv4Address;
use crate::ipv4::{Addresses, PROTOCOL_UDP, checksum_of, pseudo_header};

pub const HEADER: usize = 8;

/// A parsed datagram, borrowing its data.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Datagram<'a> {
    pub source_port: u16,
    pub destination_port: u16,
    pub data: &'a [u8],
}

/// Parses a datagram carried from `source` to `destination`.
///
/// # Errors
///
/// `Truncated`, `Malformed`, `Length`, or `Checksum`, as the module
/// documents.
pub fn parse(
    source: Ipv4Address,
    destination: Ipv4Address,
    bytes: &[u8],
) -> Result<Datagram<'_>, DropReason> {
    let (header, _) = bytes
        .split_first_chunk::<HEADER>()
        .ok_or(DropReason::Truncated)?;
    let [
        source_port0,
        source_port1,
        destination_port0,
        destination_port1,
        length0,
        length1,
        sum0,
        sum1,
    ] = *header;

    let wire_length = u16::from_be_bytes([length0, length1]);
    let length = usize::from(wire_length);
    if length < HEADER {
        return Err(DropReason::Malformed);
    }
    let datagram = bytes.get(..length).ok_or(DropReason::Length)?;
    let sent_sum = u16::from_be_bytes([sum0, sum1]);
    let addresses = Addresses {
        source,
        destination,
    };
    let pseudo = pseudo_header(addresses, PROTOCOL_UDP, wire_length);
    if sent_sum != 0 && checksum_of(&[&pseudo, datagram]) != 0 {
        return Err(DropReason::Checksum);
    }

    Ok(Datagram {
        source_port: u16::from_be_bytes([source_port0, source_port1]),
        destination_port: u16::from_be_bytes([destination_port0, destination_port1]),
        data: datagram.get(HEADER..).unwrap_or(&[]),
    })
}

/// Writes a datagram with its checksum into `out`; returns its length, or
/// `None` if `out` is too small or the datagram too long for UDP.
pub fn write(out: &mut [u8], addresses: Addresses, datagram: &Datagram<'_>) -> Option<usize> {
    let length = HEADER + datagram.data.len();
    let wire_length = u16::try_from(length).ok()?;
    let message = out.get_mut(..length)?;
    let (header, data) = message.split_first_chunk_mut::<HEADER>()?;

    let [source_port0, source_port1] = datagram.source_port.to_be_bytes();
    let [destination_port0, destination_port1] = datagram.destination_port.to_be_bytes();
    let [length0, length1] = wire_length.to_be_bytes();
    *header = [
        source_port0,
        source_port1,
        destination_port0,
        destination_port1,
        length0,
        length1,
        0,
        0,
    ];
    data.copy_from_slice(datagram.data);

    let pseudo = pseudo_header(addresses, PROTOCOL_UDP, wire_length);
    let mut sum = checksum_of(&[&pseudo, message]);
    // A computed zero is sent as all ones; zero means "no checksum".
    if sum == 0 {
        sum = 0xffff;
    }
    message.get_mut(6..8)?.copy_from_slice(&sum.to_be_bytes());
    Some(length)
}
