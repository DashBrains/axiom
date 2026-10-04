//! The network service's client protocol, version 1 (M20, ADR 0024).
//!
//! - **Reaching the service:** as with every boot service (ADR 0021), a
//!   client sends `[VERSION, CONNECT]` with one end of a fresh channel
//!   (`READ` and `WRITE`) to the connect endpoint in
//!   `abi::process::NETWORK_SLOT`, and is then served on that channel. A
//!   refused connection is closed, which the client sees as `PeerClosed`.
//! - **Requests:** one at a time per client. The service reads a client's
//!   next request only after answering the last, so a client that sends
//!   more waits in its channel's queue (4 messages), and then its `send`
//!   is `Busy`.
//! - **Replies:** every request gets exactly one, starting
//!   `[VERSION, op, status]`. A malformed request gets just those three
//!   bytes (`BadRequest`, or `Unsupported` for another version).
//! - **Failure semantics:**
//!   - a client that closes its channel cancels its request;
//!   - a client that does not read its replies (its queue full) is
//!     disconnected;
//!   - if the service ends, its channels close, and clients see
//!     `PeerClosed`;
//!   - a failed device is reported (`DeviceFailed`), never waited on.
//!
//! Requests carry no handles; every number is little-endian.

#![cfg_attr(not(test), no_std)]

use core::fmt;

/// The protocol version every message starts with.
pub const VERSION: u8 = 1;
/// On the connect endpoint: one endpoint handle follows.
pub const CONNECT: u8 = 1;
/// The service's configuration, counters, and ARP cache.
pub const STATUS: u8 = 2;
/// One ICMP echo request, answered when the reply arrives or the request
/// fails.
pub const PING: u8 = 3;

/// Every message fits one channel message.
pub const MAX_MESSAGE: usize = abi::channel::MAX_BYTES;
/// Bytes of echo data a ping may carry.
pub const MAX_PING_DATA: usize = 192;
/// Longest ping timeout, in ticks (10 s).
pub const MAX_PING_TIMEOUT: u32 = 1000;
/// ARP entries a status reply lists.
pub const MAX_ARP: usize = 8;
const PING_HEADER: usize = 12;

/// The outcome in every reply.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Status {
    Ok = 0,
    /// No echo reply before the request's timeout.
    TimedOut = 1,
    /// The address is on the local network, but no host answered ARP.
    Unreachable = 2,
    /// The address is not on the local network (there is no routing).
    NoRoute = 3,
    /// Every ARP entry is waiting for an answer; try again later.
    Busy = 4,
    /// The network device has failed; the service is waiting for it.
    DeviceFailed = 5,
    BadRequest = 6,
    /// Another protocol version.
    Unsupported = 7,
}

impl Status {
    pub const fn from_code(code: u8) -> Option<Self> {
        Some(match code {
            0 => Self::Ok,
            1 => Self::TimedOut,
            2 => Self::Unreachable,
            3 => Self::NoRoute,
            4 => Self::Busy,
            5 => Self::DeviceFailed,
            6 => Self::BadRequest,
            7 => Self::Unsupported,
            _ => return None,
        })
    }
}

/// A request on a client's channel.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Request<'a> {
    Status,
    /// `[VERSION, PING, to (4), seq (2), timeout (4), data...]`.
    Ping {
        to: [u8; 4],
        seq: u16,
        /// Ticks, 1 to [`MAX_PING_TIMEOUT`].
        timeout: u32,
        /// At most [`MAX_PING_DATA`] bytes.
        data: &'a [u8],
    },
}

impl<'a> Request<'a> {
    /// Encodes into `out`; returns the length. Data beyond
    /// [`MAX_PING_DATA`] is cut off.
    pub fn encode(&self, out: &mut [u8; MAX_MESSAGE]) -> usize {
        out[0] = VERSION;
        match *self {
            Self::Status => {
                out[1] = STATUS;
                2
            }
            Self::Ping {
                to,
                seq,
                timeout,
                data,
            } => {
                out[1] = PING;
                out[2..6].copy_from_slice(&to);
                out[6..8].copy_from_slice(&seq.to_le_bytes());
                out[8..12].copy_from_slice(&timeout.to_le_bytes());
                let data = &data[..data.len().min(MAX_PING_DATA)];
                out[PING_HEADER..PING_HEADER + data.len()].copy_from_slice(data);
                PING_HEADER + data.len()
            }
        }
    }

    /// Decodes a request, or the status to refuse it with.
    pub fn decode(bytes: &'a [u8]) -> Result<Self, Status> {
        match bytes {
            [] | [_] => Err(Status::BadRequest),
            [version, ..] if *version != VERSION => Err(Status::Unsupported),
            [_, STATUS] => Ok(Self::Status),
            [_, PING, ..] if bytes.len() >= PING_HEADER => {
                let to: [u8; 4] = [bytes[2], bytes[3], bytes[4], bytes[5]];
                let seq = u16::from_le_bytes([bytes[6], bytes[7]]);
                let timeout = u32::from_le_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]);
                let data = &bytes[PING_HEADER..];
                if data.len() > MAX_PING_DATA || !(1..=MAX_PING_TIMEOUT).contains(&timeout) {
                    return Err(Status::BadRequest);
                }
                Ok(Self::Ping {
                    to,
                    seq,
                    timeout,
                    data,
                })
            }
            _ => Err(Status::BadRequest),
        }
    }
}

/// The operation byte of a (possibly malformed) request, for its refusal.
pub fn op_of(bytes: &[u8]) -> u8 {
    bytes.get(1).copied().unwrap_or(0)
}

/// The reply to a request that is refused before it is served.
pub fn refusal(op: u8, status: Status) -> [u8; 3] {
    [VERSION, op, status as u8]
}

/// The status of any reply, if it is one of this version.
pub fn reply_status(bytes: &[u8]) -> Option<Status> {
    match bytes {
        [VERSION, _, status, ..] => Status::from_code(*status),
        _ => None,
    }
}

/// The reply to [`Request::Ping`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PingReply {
    pub status: Status,
    pub seq: u16,
    /// The echo reply's IPv4 time to live.
    pub ttl: u8,
    /// Ticks from sending the request to receiving the reply.
    pub rtt: u32,
    /// Echo data bytes in the reply.
    pub length: u16,
    /// Whether the reply's data was the request's.
    pub matched: bool,
}

impl PingReply {
    pub const SIZE: usize = 13;

    /// A reply with no echo: a failure.
    pub const fn failed(status: Status, seq: u16) -> Self {
        Self {
            status,
            seq,
            ttl: 0,
            rtt: 0,
            length: 0,
            matched: false,
        }
    }

    pub fn encode(&self) -> [u8; Self::SIZE] {
        let mut out = [0u8; Self::SIZE];
        out[..3].copy_from_slice(&[VERSION, PING, self.status as u8]);
        out[3..5].copy_from_slice(&self.seq.to_le_bytes());
        out[5] = self.ttl;
        out[6..10].copy_from_slice(&self.rtt.to_le_bytes());
        out[10..12].copy_from_slice(&self.length.to_le_bytes());
        out[12] = u8::from(self.matched);
        out
    }

    pub fn decode(bytes: &[u8]) -> Option<Self> {
        let bytes: &[u8; Self::SIZE] = bytes.try_into().ok()?;
        if bytes[..2] != [VERSION, PING] || bytes[12] > 1 {
            return None;
        }
        Some(Self {
            status: Status::from_code(bytes[2])?,
            seq: u16::from_le_bytes([bytes[3], bytes[4]]),
            ttl: bytes[5],
            rtt: u32::from_le_bytes([bytes[6], bytes[7], bytes[8], bytes[9]]),
            length: u16::from_le_bytes([bytes[10], bytes[11]]),
            matched: bytes[12] == 1,
        })
    }
}

/// Why the service dropped a received frame, in the order of
/// [`Counters::dropped`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DropReason {
    /// Another MAC or IPv4 destination, or an ARP message not for us.
    NotForUs,
    /// Another EtherType, IP protocol, or ICMP message.
    Unsupported,
    /// Shorter than its headers need.
    Truncated,
    /// A field with an invalid value.
    Malformed,
    /// A bad IPv4 header or ICMP checksum.
    Checksum,
    /// An IPv4 total length beyond the frame.
    Length,
    /// An IPv4 fragment (fragments are refused).
    Fragment,
}

impl DropReason {
    pub const ALL: [Self; 7] = [
        Self::NotForUs,
        Self::Unsupported,
        Self::Truncated,
        Self::Malformed,
        Self::Checksum,
        Self::Length,
        Self::Fragment,
    ];

    pub const fn index(self) -> usize {
        self as usize
    }

    pub const fn name(self) -> &'static str {
        match self {
            Self::NotForUs => "not-for-us",
            Self::Unsupported => "unsupported",
            Self::Truncated => "truncated",
            Self::Malformed => "malformed",
            Self::Checksum => "checksum",
            Self::Length => "length",
            Self::Fragment => "fragment",
        }
    }
}

/// The service's counters since it started.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Counters {
    pub received: u32,
    pub sent: u32,
    /// Frames the device refused or could not take.
    pub send_failed: u32,
    pub arp_requests: u32,
    /// ARP replies sent (to requests for our address).
    pub arp_replies: u32,
    /// Echo requests answered.
    pub echo_answered: u32,
    /// Echo replies received.
    pub echo_replies: u32,
    /// Dropped frames, by [`DropReason::index`].
    pub dropped: [u32; DropReason::ALL.len()],
}

impl Counters {
    const WORDS: usize = 7 + DropReason::ALL.len();

    fn words(&self) -> [u32; Self::WORDS] {
        let mut words = [0u32; Self::WORDS];
        words[..7].copy_from_slice(&[
            self.received,
            self.sent,
            self.send_failed,
            self.arp_requests,
            self.arp_replies,
            self.echo_answered,
            self.echo_replies,
        ]);
        words[7..].copy_from_slice(&self.dropped);
        words
    }

    fn from_words(words: [u32; Self::WORDS]) -> Self {
        let mut dropped = [0u32; DropReason::ALL.len()];
        dropped.copy_from_slice(&words[7..]);
        Self {
            received: words[0],
            sent: words[1],
            send_failed: words[2],
            arp_requests: words[3],
            arp_replies: words[4],
            echo_answered: words[5],
            echo_replies: words[6],
            dropped,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum ArpState {
    Reachable = 1,
    /// Requested, not yet answered.
    Incomplete = 2,
    /// Unanswered after every retry (kept briefly).
    Failed = 3,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ArpEntry {
    pub address: [u8; 4],
    /// Zero unless reachable.
    pub mac: [u8; 6],
    pub state: ArpState,
}

/// The reply to [`Request::Status`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StatusReply {
    pub mac: [u8; 6],
    pub address: [u8; 4],
    pub prefix: u8,
    pub device_ok: bool,
    pub counters: Counters,
    pub arp: [Option<ArpEntry>; MAX_ARP],
}

impl StatusReply {
    const FIXED: usize = 3 + 6 + 4 + 2 + Counters::WORDS * 4 + 1;
    const ENTRY: usize = 11;

    /// Encodes into `out`; returns the length.
    pub fn encode(&self, out: &mut [u8; MAX_MESSAGE]) -> usize {
        out[..3].copy_from_slice(&[VERSION, STATUS, Status::Ok as u8]);
        out[3..9].copy_from_slice(&self.mac);
        out[9..13].copy_from_slice(&self.address);
        out[13] = self.prefix;
        out[14] = u8::from(self.device_ok);
        let (words, _) = out[15..15 + Counters::WORDS * 4].as_chunks_mut::<4>();
        for (slot, word) in words.iter_mut().zip(self.counters.words()) {
            *slot = word.to_le_bytes();
        }
        let mut at = Self::FIXED;
        let mut count = 0u8;
        for entry in self.arp.iter().flatten() {
            out[at..at + 4].copy_from_slice(&entry.address);
            out[at + 4..at + 10].copy_from_slice(&entry.mac);
            out[at + 10] = entry.state as u8;
            at += Self::ENTRY;
            count += 1;
        }
        out[Self::FIXED - 1] = count;
        at
    }

    pub fn decode(bytes: &[u8]) -> Option<Self> {
        let fixed = bytes.get(..Self::FIXED)?;
        if fixed[..3] != [VERSION, STATUS, Status::Ok as u8] || fixed[14] > 1 {
            return None;
        }
        let count = usize::from(fixed[Self::FIXED - 1]);
        if count > MAX_ARP || bytes.len() != Self::FIXED + count * Self::ENTRY {
            return None;
        }
        let mut words = [0u32; Counters::WORDS];
        let (chunks, _) = fixed[15..15 + Counters::WORDS * 4].as_chunks::<4>();
        for (word, chunk) in words.iter_mut().zip(chunks) {
            *word = u32::from_le_bytes(*chunk);
        }
        let mut arp = [None; MAX_ARP];
        let (entries, _) = bytes[Self::FIXED..].as_chunks::<{ Self::ENTRY }>();
        for (slot, entry) in arp.iter_mut().zip(entries) {
            let state = match entry[10] {
                1 => ArpState::Reachable,
                2 => ArpState::Incomplete,
                3 => ArpState::Failed,
                _ => return None,
            };
            *slot = Some(ArpEntry {
                address: [entry[0], entry[1], entry[2], entry[3]],
                mac: [entry[4], entry[5], entry[6], entry[7], entry[8], entry[9]],
                state,
            });
        }
        Some(Self {
            mac: [fixed[3], fixed[4], fixed[5], fixed[6], fixed[7], fixed[8]],
            address: [fixed[9], fixed[10], fixed[11], fixed[12]],
            prefix: fixed[13],
            device_ok: fixed[14] == 1,
            counters: Counters::from_words(words),
            arp,
        })
    }
}

/// Parses dotted-quad text (`10.0.2.2`): four decimal numbers of at most
/// 255, without signs or leading zeros.
pub fn parse_ipv4(text: &str) -> Option<[u8; 4]> {
    let mut out = [0u8; 4];
    let mut parts = text.split('.');
    for slot in &mut out {
        let part = parts.next()?;
        let valid = !part.is_empty()
            && part.len() <= 3
            && part.bytes().all(|byte| byte.is_ascii_digit())
            && (part.len() == 1 || !part.starts_with('0'));
        if !valid {
            return None;
        }
        *slot = part.parse().ok()?;
    }
    parts.next().is_none().then_some(out)
}

/// An IPv4 address as dotted-quad text.
pub struct Ipv4(pub [u8; 4]);

impl fmt::Display for Ipv4 {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let [a, b, c, d] = self.0;
        write!(f, "{a}.{b}.{c}.{d}")
    }
}

/// A MAC address as colon-separated hex.
pub struct Mac(pub [u8; 6]);

impl fmt::Display for Mac {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let [a, b, c, d, e, g] = self.0;
        write!(f, "{a:02x}:{b:02x}:{c:02x}:{d:02x}:{e:02x}:{g:02x}")
    }
}

#[cfg(test)]
mod tests;
