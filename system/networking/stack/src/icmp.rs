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

/// Parses an echo request or reply.
///
/// # Errors
///
/// `Truncated` for fewer bytes than a header, `Checksum` for a bad
/// checksum, `Unsupported` for any other message type, and `Malformed` for
/// a non-zero code.
pub fn parse(bytes: &[u8]) -> Result<Echo<'_>, DropReason> {
    let (header, data) = bytes
        .split_first_chunk::<HEADER>()
        .ok_or(DropReason::Truncated)?;
    if checksum(bytes) != 0 {
        return Err(DropReason::Checksum);
    }

    let [kind, code, _, _, ident0, ident1, seq0, seq1] = *header;
    let request = match kind {
        ECHO_REQUEST => true,
        ECHO_REPLY => false,
        _ => return Err(DropReason::Unsupported),
    };
    if code != 0 {
        return Err(DropReason::Malformed);
    }

    Ok(Echo {
        request,
        ident: u16::from_be_bytes([ident0, ident1]),
        seq: u16::from_be_bytes([seq0, seq1]),
        data,
    })
}

/// Writes an echo message with `data` into `out`; returns its length, or
/// `None` if `out` is too small.
pub fn write_echo(out: &mut [u8], echo: &Echo<'_>) -> Option<usize> {
    let length = HEADER + echo.data.len();
    let message = out.get_mut(..length)?;
    let (header, data) = message.split_first_chunk_mut::<HEADER>()?;

    let kind = if echo.request {
        ECHO_REQUEST
    } else {
        ECHO_REPLY
    };
    let [ident0, ident1] = echo.ident.to_be_bytes();
    let [seq0, seq1] = echo.seq.to_be_bytes();
    *header = [kind, 0, 0, 0, ident0, ident1, seq0, seq1];
    data.copy_from_slice(echo.data);

    let sum = checksum(message);
    message.get_mut(2..4)?.copy_from_slice(&sum.to_be_bytes());
    Some(length)
}
