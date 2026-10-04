//! Ethernet II framing: destination, source, EtherType, payload (no FCS:
//! the device strips and adds it).

use crate::Mac;

pub const HEADER: usize = 14;
pub const TYPE_IPV4: u16 = 0x0800;
pub const TYPE_ARP: u16 = 0x0806;
pub const BROADCAST: Mac = [0xff; 6];

/// A parsed frame, borrowing its payload.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Frame<'a> {
    pub destination: Mac,
    pub source: Mac,
    pub ethertype: u16,
    pub payload: &'a [u8],
}

/// The frame's header and payload; `None` if it is shorter than a header.
pub fn parse(frame: &[u8]) -> Option<Frame<'_>> {
    let (header, payload) = frame.split_at_checked(HEADER)?;
    let (destination, rest) = header.split_first_chunk::<6>()?;
    let (source, ethertype) = rest.split_first_chunk::<6>()?;
    let ethertype: [u8; 2] = ethertype.try_into().ok()?;
    Some(Frame {
        destination: *destination,
        source: *source,
        ethertype: u16::from_be_bytes(ethertype),
        payload,
    })
}

/// Writes a header into the first [`HEADER`] bytes of `out`.
pub fn write_header(out: &mut [u8; HEADER], destination: Mac, source: Mac, ethertype: u16) {
    out[..6].copy_from_slice(&destination);
    out[6..12].copy_from_slice(&source);
    out[12..].copy_from_slice(&ethertype.to_be_bytes());
}

/// Whether `mac` is a group (multicast or broadcast) address.
pub const fn is_group(mac: Mac) -> bool {
    mac[0] & 1 != 0
}
