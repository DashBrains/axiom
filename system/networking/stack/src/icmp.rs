//! ICMP echo request and reply (RFC 792). Other ICMP messages are
//! `Unsupported`.

use net_protocol::DropReason;

use crate::ipv4::checksum;

pub const HEADER: usize = 8;
pub const ECHO_REPLY: u8 = 0;
pub const ECHO_REQUEST: u8 = 8;

/// A parsed echo message, borrowing its data.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Echo<'a> {
    pub request: bool,
    pub ident: u16,
    pub seq: u16,
    pub data: &'a [u8],
}

pub fn parse(bytes: &[u8]) -> Result<Echo<'_>, DropReason> {
    let (header, data) = bytes
        .split_first_chunk::<HEADER>()
        .ok_or(DropReason::Truncated)?;
    if checksum(bytes) != 0 {
        return Err(DropReason::Checksum);
    }
    let request = match header[0] {
        ECHO_REQUEST => true,
        ECHO_REPLY => false,
        _ => return Err(DropReason::Unsupported),
    };
    if header[1] != 0 {
        return Err(DropReason::Malformed);
    }
    Ok(Echo {
        request,
        ident: u16::from_be_bytes([header[4], header[5]]),
        seq: u16::from_be_bytes([header[6], header[7]]),
        data,
    })
}

/// Writes an echo message with `data` into `out`; returns its length, or
/// `None` if `out` is too small.
pub fn write_echo(out: &mut [u8], echo: &Echo<'_>) -> Option<usize> {
    let length = HEADER + echo.data.len();
    let out = out.get_mut(..length)?;
    out[0] = if echo.request {
        ECHO_REQUEST
    } else {
        ECHO_REPLY
    };
    out[1] = 0;
    out[2..4].copy_from_slice(&[0, 0]);
    out[4..6].copy_from_slice(&echo.ident.to_be_bytes());
    out[6..8].copy_from_slice(&echo.seq.to_be_bytes());
    out[HEADER..].copy_from_slice(echo.data);
    let sum = checksum(out);
    out[2..4].copy_from_slice(&sum.to_be_bytes());
    Some(length)
}
