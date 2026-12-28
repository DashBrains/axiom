//! The network service's client protocol, version 1: the requests, their
//! replies, the statuses, and the [`stream`] messages of a connection.
//!
//! - **Reaching the service:** as with every boot service, a client sends
//!   `[VERSION, CONNECT]` with one end of a fresh channel (`READ` and
//!   `WRITE`) to the connect endpoint in `abi::process::NETWORK_SLOT`, and
//!   is then served on that channel. A refused connection is closed, which
//!   the client sees as `PeerClosed`.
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
//! Requests carry no handles, except `OPEN`, which carries exactly one:
//! the service's end of the connection's own channel. A handle that is not
//! a channel with `READ` is closed: `CONNECT` is refused by that close
//! (`PeerClosed`), and `OPEN` with `BadRequest`. Every number is
//! little-endian.

#![cfg_attr(not(test), no_std)]
#![warn(clippy::indexing_slicing, clippy::string_slice)]

mod wire;

use core::fmt;

use wire::Reader;

/// The protocol version every message starts with.
pub const VERSION: u8 = 1;
/// On the connect endpoint: one endpoint handle follows.
pub const CONNECT: u8 = 1;
/// The service's configuration, counters, and ARP cache.
pub const STATUS: u8 = 2;
/// One ICMP echo request, answered when the reply arrives or the request
/// fails.
pub const PING: u8 = 3;
/// The interface's DHCP state, lease, servers, and DHCP and DNS counters.
pub const CONFIG: u8 = 4;
/// The IPv4 address of a name (DNS A records, through a cache).
pub const RESOLVE: u8 = 5;
/// A TCP connection, carried on its own channel ([`stream`]).
pub const OPEN: u8 = 6;
/// The TCP counters and connections.
pub const CONNECTIONS: u8 = 7;
/// Where the service's identifiers come from ([`SeedReply`]).
pub const SEED: u8 = 8;
/// TCP connections at once.
pub const MAX_CONNECTIONS: usize = 2;

/// Every message fits one channel message.
pub const MAX_MESSAGE: usize = abi::channel::MAX_BYTES;
/// Bytes of echo data a ping may carry.
pub const MAX_PING_DATA: usize = 192;
/// Longest ping timeout, in ticks (10 s).
pub const MAX_PING_TIMEOUT: u32 = 1000;
/// ARP entries a status reply lists.
pub const MAX_ARP: usize = 8;
const PING_HEADER: usize = 12;
const RESOLVE_HEADER: usize = 6;
/// The longest name `RESOLVE` takes, in its dotted form: what fits one
/// message (DNS allows 253).
pub const MAX_NAME: usize = MAX_MESSAGE - RESOLVE_HEADER;

/// The outcome in every reply.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Status {
    Ok = 0,
    /// No echo reply before the request's timeout.
    TimedOut = 1,
    /// The address is on the local network, but no host answered ARP.
    Unreachable = 2,
    /// No host at the address can be reached: it is off the local network
    /// and there is no router, or it is an address packets never go to.
    NoRoute = 3,
    /// Every ARP entry is waiting for an answer; try again later.
    Busy = 4,
    /// The network device has failed; the service is waiting for it.
    DeviceFailed = 5,
    BadRequest = 6,
    /// Another protocol version.
    Unsupported = 7,
    /// The interface has no address yet (DHCP).
    NotConfigured = 8,
    /// The name does not exist (DNS `NXDOMAIN`).
    NotFound = 9,
    /// The DNS server reported a failure, or there is none.
    ServerFailure = 10,
    /// The DNS response was refused: see [`Problem`].
    BadResponse = 11,
    /// The name exists, but has no IPv4 address.
    NoAddress = 12,
    /// The peer refused the connection (a RST answered the SYN).
    Refused = 13,
    /// The peer reset the connection.
    Reset = 14,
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
            8 => Self::NotConfigured,
            9 => Self::NotFound,
            10 => Self::ServerFailure,
            11 => Self::BadResponse,
            12 => Self::NoAddress,
            13 => Self::Refused,
            14 => Self::Reset,
            _ => return None,
        })
    }
}

impl fmt::Display for Status {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let description = match self {
            Self::Ok => "ok",
            Self::TimedOut => "timed out",
            Self::Unreachable => "host unreachable",
            Self::NoRoute => "no route to host",
            Self::Busy => "busy",
            Self::DeviceFailed => "network device failed",
            Self::BadRequest => "bad request",
            Self::Unsupported => "unsupported protocol version",
            Self::NotConfigured => "interface not configured",
            Self::NotFound => "name not found",
            Self::ServerFailure => "dns server failure",
            Self::BadResponse => "bad dns response",
            Self::NoAddress => "name has no ipv4 address",
            Self::Refused => "connection refused",
            Self::Reset => "connection reset",
        };

        f.write_str(description)
    }
}

impl core::error::Error for Status {}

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
    Config,
    /// `[VERSION, OPEN, to (4), port (2), timeout (4)]`, with one handle:
    /// the service's end of a fresh channel (`READ` and `WRITE`) that will
    /// carry the connection.
    Open {
        to: [u8; 4],
        port: u16,
        /// Ticks to wait for the connection, 1 to [`MAX_PING_TIMEOUT`].
        timeout: u32,
    },
    Connections,
    /// `[VERSION, SEED]`.
    Seed,
    /// `[VERSION, RESOLVE, timeout (4), name...]`.
    Resolve {
        /// Ticks, 1 to [`MAX_PING_TIMEOUT`].
        timeout: u32,
        /// 1 to [`MAX_NAME`] bytes; its syntax is the service's to check.
        name: &'a [u8],
    },
}

impl<'a> Request<'a> {
    /// Encodes into `out`; returns the length. Data beyond
    /// [`MAX_PING_DATA`] and a name beyond [`MAX_NAME`] are cut off.
    pub fn encode(&self, out: &mut [u8; MAX_MESSAGE]) -> usize {
        const { assert!(PING_HEADER + MAX_PING_DATA <= MAX_MESSAGE) };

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

                let data = data.get(..MAX_PING_DATA).unwrap_or(data);
                let (_, body) = out.split_at_mut(PING_HEADER);
                copy_prefix(body, data);

                PING_HEADER + data.len()
            }
            Self::Config => {
                out[1] = CONFIG;
                2
            }
            Self::Open { to, port, timeout } => {
                out[1] = OPEN;
                out[2..6].copy_from_slice(&to);
                out[6..8].copy_from_slice(&port.to_le_bytes());
                out[8..12].copy_from_slice(&timeout.to_le_bytes());
                12
            }
            Self::Connections => {
                out[1] = CONNECTIONS;
                2
            }
            Self::Seed => {
                out[1] = SEED;
                2
            }
            Self::Resolve { timeout, name } => {
                out[1] = RESOLVE;
                out[2..6].copy_from_slice(&timeout.to_le_bytes());

                let name = name.get(..MAX_NAME).unwrap_or(name);
                let (_, body) = out.split_at_mut(RESOLVE_HEADER);
                copy_prefix(body, name);

                RESOLVE_HEADER + name.len()
            }
        }
    }

    /// Decodes a request.
    ///
    /// # Errors
    ///
    /// `Unsupported` if the message is of another protocol version;
    /// `BadRequest` if it is too short, names an unknown operation, or has
    /// a length or field the operation does not allow.
    pub fn decode(bytes: &'a [u8]) -> Result<Self, Status> {
        let mut reader = Reader::new(bytes);
        let [version, operation] = reader.take().ok_or(Status::BadRequest)?;
        if version != VERSION {
            return Err(Status::Unsupported);
        }

        Self::decode_operation(operation, reader).ok_or(Status::BadRequest)
    }

    fn decode_operation(operation: u8, mut reader: Reader<'a>) -> Option<Self> {
        match operation {
            STATUS => reader.finish().map(|()| Self::Status),
            CONFIG => reader.finish().map(|()| Self::Config),
            CONNECTIONS => reader.finish().map(|()| Self::Connections),
            SEED => reader.finish().map(|()| Self::Seed),
            PING => {
                let to = reader.take()?;
                let seq = reader.u16()?;
                let timeout = reader.u32()?;
                let data = reader.rest();
                if data.len() > MAX_PING_DATA || !is_valid_timeout(timeout) {
                    return None;
                }

                Some(Self::Ping {
                    to,
                    seq,
                    timeout,
                    data,
                })
            }
            OPEN => {
                let to = reader.take()?;
                let port = reader.u16()?;
                let timeout = reader.u32()?;
                reader.finish()?;
                if port == 0 || !is_valid_timeout(timeout) {
                    return None;
                }

                Some(Self::Open { to, port, timeout })
            }
            RESOLVE => {
                let timeout = reader.u32()?;
                let name = reader.rest();
                if name.is_empty() || name.len() > MAX_NAME || !is_valid_timeout(timeout) {
                    return None;
                }

                Some(Self::Resolve { timeout, name })
            }
            _ => None,
        }
    }
}

/// Whether `timeout` is within 1 to [`MAX_PING_TIMEOUT`] ticks.
const fn is_valid_timeout(timeout: u32) -> bool {
    timeout >= 1 && timeout <= MAX_PING_TIMEOUT
}

/// Copies as much of `source` as fits at the start of `destination`.
fn copy_prefix(destination: &mut [u8], source: &[u8]) {
    for (slot, byte) in destination.iter_mut().zip(source) {
        *slot = *byte;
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
        let mut reader = Reader::new(bytes);
        if reader.take()? != [VERSION, PING] {
            return None;
        }

        let reply = Self {
            status: Status::from_code(reader.u8()?)?,
            seq: reader.u16()?,
            ttl: reader.u8()?,
            rtt: reader.u32()?,
            length: reader.u16()?,
            matched: reader.flag()?,
        };
        reader.finish()?;

        Some(reply)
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

impl ArpState {
    const fn from_code(code: u8) -> Option<Self> {
        Some(match code {
            1 => Self::Reachable,
            2 => Self::Incomplete,
            3 => Self::Failed,
            _ => return None,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ArpEntry {
    pub address: [u8; 4],
    /// Zero unless reachable.
    pub mac: [u8; 6],
    pub state: ArpState,
}

impl ArpEntry {
    const SIZE: usize = 11;

    fn encode(&self) -> [u8; Self::SIZE] {
        let mut bytes = [0u8; Self::SIZE];
        bytes[..4].copy_from_slice(&self.address);
        bytes[4..10].copy_from_slice(&self.mac);
        bytes[10] = self.state as u8;

        bytes
    }

    fn decode(reader: &mut Reader<'_>) -> Option<Self> {
        Some(Self {
            address: reader.take()?,
            mac: reader.take()?,
            state: ArpState::from_code(reader.u8()?)?,
        })
    }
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

    /// Encodes into `out`; returns the length.
    pub fn encode(&self, out: &mut [u8; MAX_MESSAGE]) -> usize {
        const { assert!(Self::FIXED + MAX_ARP * ArpEntry::SIZE <= MAX_MESSAGE) };

        out[..3].copy_from_slice(&[VERSION, STATUS, Status::Ok as u8]);
        out[3..9].copy_from_slice(&self.mac);
        out[9..13].copy_from_slice(&self.address);
        out[13] = self.prefix;
        out[14] = u8::from(self.device_ok);

        let (words, _) = out[15..15 + Counters::WORDS * 4].as_chunks_mut::<4>();
        for (slot, word) in words.iter_mut().zip(self.counters.words()) {
            *slot = word.to_le_bytes();
        }

        let (_, entry_area) = out.split_at_mut(Self::FIXED);
        let (slots, _) = entry_area.as_chunks_mut::<{ ArpEntry::SIZE }>();
        let mut count = 0u8;
        for (slot, entry) in slots.iter_mut().zip(self.arp.iter().flatten()) {
            *slot = entry.encode();
            count += 1;
        }
        out[Self::FIXED - 1] = count;

        Self::FIXED + usize::from(count) * ArpEntry::SIZE
    }

    pub fn decode(bytes: &[u8]) -> Option<Self> {
        let mut reader = Reader::new(bytes);
        if reader.take()? != [VERSION, STATUS, Status::Ok as u8] {
            return None;
        }

        let mac = reader.take()?;
        let address = reader.take()?;
        let prefix = reader.u8()?;
        let device_ok = reader.flag()?;
        let counters = Counters::from_words(reader.words()?);

        let count = usize::from(reader.u8()?);
        if count > MAX_ARP {
            return None;
        }
        let mut arp = [None; MAX_ARP];
        for slot in arp.iter_mut().take(count) {
            *slot = Some(ArpEntry::decode(&mut reader)?);
        }
        reader.finish()?;

        Some(Self {
            mac,
            address,
            prefix,
            device_ok,
            counters,
            arp,
        })
    }
}

/// Why a DNS response was refused ([`Status::BadResponse`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Problem {
    None = 0,
    /// The server set the truncation flag (there is no TCP fallback).
    Truncated = 1,
    /// Longer than 512 bytes.
    Oversized = 2,
    /// Not a well-formed DNS message (including compression loops).
    Malformed = 3,
}

impl Problem {
    pub const fn from_code(code: u8) -> Option<Self> {
        Some(match code {
            0 => Self::None,
            1 => Self::Truncated,
            2 => Self::Oversized,
            3 => Self::Malformed,
            _ => return None,
        })
    }
}

/// The reply to [`Request::Resolve`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ResolveReply {
    pub status: Status,
    pub address: [u8; 4],
    /// Seconds the answer stays valid.
    pub ttl: u32,
    /// Answered from the service's cache.
    pub cached: bool,
    pub problem: Problem,
}

impl ResolveReply {
    pub const SIZE: usize = 13;

    pub const fn failed(status: Status, problem: Problem) -> Self {
        Self {
            status,
            address: [0; 4],
            ttl: 0,
            cached: false,
            problem,
        }
    }

    pub fn encode(&self) -> [u8; Self::SIZE] {
        let mut out = [0u8; Self::SIZE];
        out[..3].copy_from_slice(&[VERSION, RESOLVE, self.status as u8]);
        out[3..7].copy_from_slice(&self.address);
        out[7..11].copy_from_slice(&self.ttl.to_le_bytes());
        out[11] = u8::from(self.cached);
        out[12] = self.problem as u8;

        out
    }

    pub fn decode(bytes: &[u8]) -> Option<Self> {
        let mut reader = Reader::new(bytes);
        if reader.take()? != [VERSION, RESOLVE] {
            return None;
        }

        let reply = Self {
            status: Status::from_code(reader.u8()?)?,
            address: reader.take()?,
            ttl: reader.u32()?,
            cached: reader.flag()?,
            problem: Problem::from_code(reader.u8()?)?,
        };
        reader.finish()?;

        Some(reply)
    }
}

/// The reply to [`Request::Open`], once the connection is established or
/// has failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OpenReply {
    pub status: Status,
    /// Our port, and the MSS the peer allows.
    pub local_port: u16,
    pub mss: u16,
}

impl OpenReply {
    pub const SIZE: usize = 7;

    pub const fn failed(status: Status) -> Self {
        Self {
            status,
            local_port: 0,
            mss: 0,
        }
    }

    pub fn encode(&self) -> [u8; Self::SIZE] {
        let mut out = [0u8; Self::SIZE];
        out[..3].copy_from_slice(&[VERSION, OPEN, self.status as u8]);
        out[3..5].copy_from_slice(&self.local_port.to_le_bytes());
        out[5..7].copy_from_slice(&self.mss.to_le_bytes());

        out
    }

    pub fn decode(bytes: &[u8]) -> Option<Self> {
        let mut reader = Reader::new(bytes);
        if reader.take()? != [VERSION, OPEN] {
            return None;
        }

        let reply = Self {
            status: Status::from_code(reader.u8()?)?,
            local_port: reader.u16()?,
            mss: reader.u16()?,
        };
        reader.finish()?;

        Some(reply)
    }
}

/// Where the service's identifiers come from: DHCP transaction IDs, DNS
/// IDs and ports, and TCP initial sequence numbers and ports. They are
/// drawn from a generator seeded once, at start.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum SeedSource {
    /// The kernel's entropy source (`random`).
    Entropy = 1,
    /// None was available: the MAC address and the start tick, which an
    /// observer can predict.
    Predictable = 2,
}

/// The reply to [`Request::Seed`]: `[VERSION, SEED, Ok, source]`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SeedReply {
    pub source: SeedSource,
}

impl SeedReply {
    pub const SIZE: usize = 4;

    pub fn encode(&self) -> [u8; Self::SIZE] {
        [VERSION, SEED, Status::Ok as u8, self.source as u8]
    }

    pub fn decode(bytes: &[u8]) -> Option<Self> {
        let source = match bytes {
            [VERSION, SEED, status, 1] if *status == Status::Ok as u8 => SeedSource::Entropy,
            [VERSION, SEED, status, 2] if *status == Status::Ok as u8 => SeedSource::Predictable,
            _ => return None,
        };

        Some(Self { source })
    }
}

/// The messages on a connection's own channel. Each starts with its kind.
///
/// - **From the client:** `[DATA, bytes...]` (1 to [`stream::MAX_DATA`]
///   bytes to send); `[SHUTDOWN]` (no more to send: our FIN). Closing its
///   end aborts the connection (a RST).
/// - **From the service:** `[DATA, bytes...]` (received bytes, in order);
///   then exactly one `[CLOSE, status]`, after which the service closes
///   its end: `Ok` once the peer has closed and everything was delivered,
///   or why it ended (`Reset`, `TimedOut`, `DeviceFailed`, ...).
/// - **Backpressure:** each direction is the channel's queue (4
///   messages). The service reads a client's data only while the
///   connection's send buffer has room, so the client's `send` is `Busy`
///   when it gets ahead; and it delivers received data only while the
///   client's queue has room, so TCP's window closes when the client
///   does not read.
pub mod stream {
    use super::{MAX_MESSAGE, Status};

    pub const DATA: u8 = 1;
    pub const SHUTDOWN: u8 = 2;
    pub const CLOSE: u8 = 3;
    /// Data bytes in one message.
    pub const MAX_DATA: usize = MAX_MESSAGE - 1;

    pub fn close(status: Status) -> [u8; 2] {
        [CLOSE, status as u8]
    }
}

/// A TCP connection's state (RFC 9293), as `CONNECTIONS` reports it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum TcpState {
    Closed = 0,
    SynSent = 1,
    Established = 2,
    FinWait1 = 3,
    FinWait2 = 4,
    Closing = 5,
    TimeWait = 6,
    CloseWait = 7,
    LastAck = 8,
}

impl TcpState {
    pub const fn from_code(code: u8) -> Option<Self> {
        Some(match code {
            0 => Self::Closed,
            1 => Self::SynSent,
            2 => Self::Established,
            3 => Self::FinWait1,
            4 => Self::FinWait2,
            5 => Self::Closing,
            6 => Self::TimeWait,
            7 => Self::CloseWait,
            8 => Self::LastAck,
            _ => return None,
        })
    }
}

/// The TCP counters since the service started.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TcpCounters {
    pub opened: u32,
    pub established: u32,
    pub refused: u32,
    pub reset: u32,
    pub timed_out: u32,
    /// Ended by their client (a RST sent).
    pub aborted: u32,
    pub retransmissions: u32,
    pub segments_in: u32,
    pub segments_out: u32,
    /// Segments dropped by validation (window, ACK, RST, SYN, order).
    pub invalid: u32,
}

impl TcpCounters {
    const WORDS: usize = 10;

    fn words(&self) -> [u32; Self::WORDS] {
        [
            self.opened,
            self.established,
            self.refused,
            self.reset,
            self.timed_out,
            self.aborted,
            self.retransmissions,
            self.segments_in,
            self.segments_out,
            self.invalid,
        ]
    }

    fn from_words(words: [u32; Self::WORDS]) -> Self {
        Self {
            opened: words[0],
            established: words[1],
            refused: words[2],
            reset: words[3],
            timed_out: words[4],
            aborted: words[5],
            retransmissions: words[6],
            segments_in: words[7],
            segments_out: words[8],
            invalid: words[9],
        }
    }
}

/// One connection in a `CONNECTIONS` reply.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ConnectionEntry {
    pub state: TcpState,
    pub local_port: u16,
    pub remote: [u8; 4],
    pub remote_port: u16,
    /// Bytes sent (retransmissions not counted) and received.
    pub sent: u32,
    pub received: u32,
}

impl ConnectionEntry {
    const SIZE: usize = 17;

    fn encode(&self) -> [u8; Self::SIZE] {
        let mut bytes = [0u8; Self::SIZE];
        bytes[0] = self.state as u8;
        bytes[1..3].copy_from_slice(&self.local_port.to_le_bytes());
        bytes[3..7].copy_from_slice(&self.remote);
        bytes[7..9].copy_from_slice(&self.remote_port.to_le_bytes());
        bytes[9..13].copy_from_slice(&self.sent.to_le_bytes());
        bytes[13..17].copy_from_slice(&self.received.to_le_bytes());

        bytes
    }

    fn decode(reader: &mut Reader<'_>) -> Option<Self> {
        Some(Self {
            state: TcpState::from_code(reader.u8()?)?,
            local_port: reader.u16()?,
            remote: reader.take()?,
            remote_port: reader.u16()?,
            sent: reader.u32()?,
            received: reader.u32()?,
        })
    }
}

/// The reply to [`Request::Connections`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ConnectionsReply {
    pub counters: TcpCounters,
    pub connections: [Option<ConnectionEntry>; MAX_CONNECTIONS],
}

impl ConnectionsReply {
    const FIXED: usize = 3 + TcpCounters::WORDS * 4 + 1;

    pub fn encode(&self, out: &mut [u8; MAX_MESSAGE]) -> usize {
        const { assert!(Self::FIXED + MAX_CONNECTIONS * ConnectionEntry::SIZE <= MAX_MESSAGE) };

        out[..3].copy_from_slice(&[VERSION, CONNECTIONS, Status::Ok as u8]);

        let (words, _) = out[3..3 + TcpCounters::WORDS * 4].as_chunks_mut::<4>();
        for (slot, word) in words.iter_mut().zip(self.counters.words()) {
            *slot = word.to_le_bytes();
        }

        let (_, entry_area) = out.split_at_mut(Self::FIXED);
        let (slots, _) = entry_area.as_chunks_mut::<{ ConnectionEntry::SIZE }>();
        let mut count = 0u8;
        for (slot, entry) in slots.iter_mut().zip(self.connections.iter().flatten()) {
            *slot = entry.encode();
            count += 1;
        }
        out[Self::FIXED - 1] = count;

        Self::FIXED + usize::from(count) * ConnectionEntry::SIZE
    }

    pub fn decode(bytes: &[u8]) -> Option<Self> {
        let mut reader = Reader::new(bytes);
        if reader.take()? != [VERSION, CONNECTIONS, Status::Ok as u8] {
            return None;
        }

        let counters = TcpCounters::from_words(reader.words()?);

        let count = usize::from(reader.u8()?);
        if count > MAX_CONNECTIONS {
            return None;
        }
        let mut connections = [None; MAX_CONNECTIONS];
        for slot in connections.iter_mut().take(count) {
            *slot = Some(ConnectionEntry::decode(&mut reader)?);
        }
        reader.finish()?;

        Some(Self {
            counters,
            connections,
        })
    }
}

/// Where the DHCP client is (RFC 2131's states).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum DhcpState {
    /// No address, and no exchange in progress.
    Init = 0,
    /// Asked for offers.
    Selecting = 1,
    /// Asked for the offered address.
    Requesting = 2,
    Bound = 3,
    /// Asking the server for more time.
    Renewing = 4,
    /// Asking any server for more time.
    Rebinding = 5,
}

impl DhcpState {
    pub const fn from_code(code: u8) -> Option<Self> {
        Some(match code {
            0 => Self::Init,
            1 => Self::Selecting,
            2 => Self::Requesting,
            3 => Self::Bound,
            4 => Self::Renewing,
            5 => Self::Rebinding,
            _ => return None,
        })
    }

    /// Whether the interface has an address.
    pub const fn configured(self) -> bool {
        matches!(self, Self::Bound | Self::Renewing | Self::Rebinding)
    }
}

/// The DHCP client's counters.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DhcpCounters {
    pub discovers: u32,
    pub offers: u32,
    pub requests: u32,
    pub acks: u32,
    pub naks: u32,
    /// Replies refused: other transactions, malformed, or unexpected.
    pub ignored: u32,
    /// Leases extended by renewing or rebinding.
    pub renewals: u32,
}

impl DhcpCounters {
    const WORDS: usize = 7;

    fn words(&self) -> [u32; Self::WORDS] {
        [
            self.discovers,
            self.offers,
            self.requests,
            self.acks,
            self.naks,
            self.ignored,
            self.renewals,
        ]
    }

    fn from_words(words: [u32; Self::WORDS]) -> Self {
        Self {
            discovers: words[0],
            offers: words[1],
            requests: words[2],
            acks: words[3],
            naks: words[4],
            ignored: words[5],
            renewals: words[6],
        }
    }
}

/// The DNS client's counters.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DnsCounters {
    /// Queries sent, retransmissions included.
    pub queries: u32,
    pub answers: u32,
    pub cache_hits: u32,
    /// Responses for another query (ID, question, or sender), ignored.
    pub mismatched: u32,
    pub truncated: u32,
    pub oversized: u32,
    pub malformed: u32,
    pub not_found: u32,
    pub server_failure: u32,
    pub no_address: u32,
}

impl DnsCounters {
    const WORDS: usize = 10;

    fn words(&self) -> [u32; Self::WORDS] {
        [
            self.queries,
            self.answers,
            self.cache_hits,
            self.mismatched,
            self.truncated,
            self.oversized,
            self.malformed,
            self.not_found,
            self.server_failure,
            self.no_address,
        ]
    }

    fn from_words(words: [u32; Self::WORDS]) -> Self {
        Self {
            queries: words[0],
            answers: words[1],
            cache_hits: words[2],
            mismatched: words[3],
            truncated: words[4],
            oversized: words[5],
            malformed: words[6],
            not_found: words[7],
            server_failure: words[8],
            no_address: words[9],
        }
    }
}

/// The reply to [`Request::Config`]. Addresses are `0.0.0.0` when absent.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ConfigReply {
    pub state: DhcpState,
    pub address: [u8; 4],
    pub prefix: u8,
    pub router: [u8; 4],
    pub dns: [u8; 4],
    /// The DHCP server that granted the lease.
    pub server: [u8; 4],
    /// The lease's length, and what is left of it, in seconds.
    pub lease: u32,
    pub remaining: u32,
    pub dhcp: DhcpCounters,
    pub dns_counters: DnsCounters,
}

impl ConfigReply {
    const WORDS: usize = 2 + DhcpCounters::WORDS + DnsCounters::WORDS;
    pub const SIZE: usize = 4 + 4 + 1 + 12 + Self::WORDS * 4;

    pub fn encode(&self) -> [u8; Self::SIZE] {
        let mut out = [0u8; Self::SIZE];
        out[..4].copy_from_slice(&[VERSION, CONFIG, Status::Ok as u8, self.state as u8]);
        out[4..8].copy_from_slice(&self.address);
        out[8] = self.prefix;
        out[9..13].copy_from_slice(&self.router);
        out[13..17].copy_from_slice(&self.dns);
        out[17..21].copy_from_slice(&self.server);

        let mut words = [0u32; Self::WORDS];
        words[0] = self.lease;
        words[1] = self.remaining;
        words[2..2 + DhcpCounters::WORDS].copy_from_slice(&self.dhcp.words());
        words[2 + DhcpCounters::WORDS..].copy_from_slice(&self.dns_counters.words());

        let (slots, _) = out[21..].as_chunks_mut::<4>();
        for (slot, word) in slots.iter_mut().zip(words) {
            *slot = word.to_le_bytes();
        }

        out
    }

    pub fn decode(bytes: &[u8]) -> Option<Self> {
        let mut reader = Reader::new(bytes);
        if reader.take()? != [VERSION, CONFIG, Status::Ok as u8] {
            return None;
        }

        let reply = Self {
            state: DhcpState::from_code(reader.u8()?)?,
            address: reader.take()?,
            prefix: reader.u8()?,
            router: reader.take()?,
            dns: reader.take()?,
            server: reader.take()?,
            lease: reader.u32()?,
            remaining: reader.u32()?,
            dhcp: DhcpCounters::from_words(reader.words()?),
            dns_counters: DnsCounters::from_words(reader.words()?),
        };
        reader.finish()?;

        Some(reply)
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
