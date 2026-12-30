//! Version 2.0 of the network service protocol. Clients negotiate with
//! [`Hello`] before sending a request. Each client has one outstanding
//! request. Replies arrive in request order. Closing the control channel
//! cancels work the service can still cancel, and aborts the streams that
//! the client opened. A client keeps the channel as long as its streams. A
//! lost reply leaves the result unknown. A full reply queue disconnects
//! that client, which ends its streams too.

#![cfg_attr(not(test), no_std)]
#![warn(clippy::indexing_slicing, clippy::string_slice)]

use core::{fmt, num::NonZeroU16};
use wire::{Field, Reader, Writer, codes, record, tagged};

pub use wire::{
    ClientRoom, Error, Hello, HelloReply, HelloStatus, Outcome, RequestHeader, Version,
};

pub mod stream;

pub const VERSION: Version = Version {
    protocol: wire::NETWORK,
    major: 2,
    minor: 0,
};
pub const MAX_MESSAGE: usize = abi::channel::MAX_BYTES;
const MAX_HANDLES: usize = abi::channel::MAX_HANDLES;
pub const MAX_CONNECTIONS: usize = 2;
pub const MAX_ARP: usize = 8;
pub const MAX_PING_DATA: usize = 192;
pub const MAX_PING_TIMEOUT: u16 = 1000;
pub const MAX_NAME: usize = 250;
#[cfg(test)]
const PING_HEADER: usize = wire::REQUEST_HEADER + 8;
const RESOLVE_HEADER: usize = wire::REQUEST_HEADER + 2;

/// The one outstanding request of a synchronous client, after HELLO.
const SERIAL_ID: NonZeroU16 = NonZeroU16::MIN.saturating_add(1);

/// Correlation header for synchronous clients. They may reuse id 2 after
/// they receive the matching reply. They close on failure to receive it.
///
/// # Errors
///
/// Returns a wire error if the operation is not a request operation.
pub const fn serial_header(operation: u8) -> Result<RequestHeader, Error> {
    RequestHeader::new(SERIAL_ID, operation)
}

tagged! {
    /// A control request. Operation 1, formerly CONNECT, is retired.
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub enum Request<'a>;
    envelope MAX_MESSAGE, header wire::REQUEST_HEADER, handles MAX_HANDLES;

    /// Snapshot of the device, counters and ARP entries. Repeatable and carries no handles.
    STATUS = 2, 0 => Status;
    /// Sends one echo with no handles. A repeat can send a second echo.
    /// The service forgets a failed ping and ignores a later echo.
    PING = 3, 0 => Ping {
        to: [u8; 4], seq: u16, timeout: u16 => valid_timeout;
        data: 0, MAX_PING_DATA
    };
    /// Snapshot of DHCP configuration and counters. Repeatable and carries no handles.
    CONFIG = 4, 0 => Config;
    /// Looks up an IPv4 address within the specified ticks. A repeat may
    /// query DNS again. It carries no handles. The service cancels a failed lookup.
    RESOLVE = 5, 0 => Resolve {
        timeout: u16 => valid_timeout;
        name: 1, MAX_NAME
    };
    /// Opens one TCP connection. Carries the service's end of a channel
    /// with READ and WRITE and room for [`MAX_MESSAGE`] bytes, whose other
    /// end has a reader and is not a control channel's. The connection ends
    /// with the control channel. A repeat can open a second connection.
    OPEN = 6, 1 => Open {
        to: [u8; 4], port: u16 => |port| port != 0, timeout: u16 => valid_timeout
    };
    /// Snapshot of TCP slots and counters. Repeatable and carries no handles.
    CONNECTIONS = 7, 0 => Connections;
    /// Source of the service's identifier seed. Repeatable and carries no handles.
    SEED = 8, 0 => Seed;
}

const fn valid_timeout(timeout: u16) -> bool {
    timeout >= 1 && timeout <= MAX_PING_TIMEOUT
}

const _: () = {
    assert!(RESOLVE_HEADER + MAX_NAME == 255);
    assert!(Hello::SIZE <= MAX_MESSAGE && HelloReply::SIZE <= MAX_MESSAGE);
    let mut tags = Request::TAGS;
    while let Some((&tag, rest)) = tags.split_first() {
        assert!(tag > 1 && tag < 128, "invalid or retired network operation");
        tags = rest;
    }
};

impl<'a> Request<'a> {
    /// # Errors
    ///
    /// Returns a wire error for an invalid id, field or output buffer.
    pub fn encode_for(self, id: NonZeroU16, out: &mut [u8]) -> Result<usize, Error> {
        let header = RequestHeader::new(id, self.tag())?;
        let mut writer = Writer::new(out);
        header.write(&mut writer)?;
        self.write_body(&mut writer)?;

        Ok(writer.written())
    }

    /// Encodes for a synchronous client using id 2.
    ///
    /// # Errors
    ///
    /// Returns a wire error for an invalid field or output buffer.
    pub fn encode(self, out: &mut [u8]) -> Result<usize, Error> {
        self.encode_for(SERIAL_ID, out)
    }

    /// Decodes the fields and handle count once the service has a usable header.
    ///
    /// # Errors
    ///
    /// Returns a wire error when the operation or its fields are invalid.
    pub fn decode_body(
        header: RequestHeader,
        body: &'a [u8],
        handles: usize,
    ) -> Result<Self, Error> {
        if header.operation() == wire::HELLO {
            return Err(Error::InvalidValue);
        }
        Self::read_body(header.operation(), body, handles)
    }
}

codes! {
    /// The outcome in every reply.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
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
        /// The service does not support the operation.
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
        /// The request may already have had an effect.
        OutcomeUnknown = 128,
    }
}

const _: () = {
    assert!(Status::Ok as u8 == wire::OK);
    assert!(Status::TimedOut as u8 == wire::TIMED_OUT);
    assert!(Status::Busy as u8 == wire::BUSY);
    assert!(Status::BadRequest as u8 == wire::BAD_REQUEST);
    assert!(Status::Unsupported as u8 == wire::UNSUPPORTED);
    assert!(Status::OutcomeUnknown as u8 == wire::OUTCOME_UNKNOWN);
};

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
            Self::Unsupported => "not supported by the service",
            Self::NotConfigured => "interface not configured",
            Self::NotFound => "name not found",
            Self::ServerFailure => "dns server failure",
            Self::BadResponse => "bad dns response",
            Self::NoAddress => "name has no ipv4 address",
            Self::Refused => "connection refused",
            Self::Reset => "connection reset",
            Self::OutcomeUnknown => "outcome unknown",
        };

        f.write_str(description)
    }
}

impl core::error::Error for Status {}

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

record! {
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
}

codes! {
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum ArpState {
        Reachable = 1,
        /// Requested, not yet answered.
        Incomplete = 2,
        /// Unanswered after every retry (kept briefly).
        Failed = 3,
    }
}

record! {
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct ArpEntry {
        pub address: [u8; 4],
        /// Zero unless reachable.
        pub mac: [u8; 6],
        pub state: ArpState,
    }
    validate valid_mac
}

impl ArpEntry {
    fn valid_mac(&self) -> bool {
        self.state == ArpState::Reachable || self.mac == [0; 6]
    }
}

record! {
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
}

codes! {
    /// Why a DNS response was refused ([`Status::BadResponse`]).
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum Problem {
        None = 0,
        /// The server set the truncation flag (there is no TCP fallback).
        Truncated = 1,
        /// Longer than 512 bytes.
        Oversized = 2,
        /// Not a well-formed DNS message (including compression loops).
        Malformed = 3,
    }
}

codes! {
    /// Where the service's identifiers come from: DHCP transaction IDs, DNS
    /// IDs and ports, and TCP initial sequence numbers and ports. They are
    /// drawn from a generator seeded once, at start.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum SeedSource {
        /// The kernel's entropy source (`random`).
        Entropy = 1,
        /// None was available: the MAC address and the start tick, which an
        /// observer can predict.
        Predictable = 2,
    }
}

record! {
    /// The identifier seed source returned by [`Request::Seed`].
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct SeedReply {
        pub source: SeedSource,
    }
}

codes! {
    /// A TCP connection's state (RFC 9293), as `CONNECTIONS` reports it.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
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
}

record! {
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
}

record! {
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
}

record! {
    /// The reply to [`Request::Connections`].
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct ConnectionsReply {
        pub counters: TcpCounters,
        pub connections: [Option<ConnectionEntry>; MAX_CONNECTIONS],
    }
}

codes! {
    /// Where the DHCP client is (RFC 2131's states).
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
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
}

impl DhcpState {
    /// Whether the interface has an address.
    pub const fn configured(self) -> bool {
        matches!(self, Self::Bound | Self::Renewing | Self::Rebinding)
    }
}

record! {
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
}

record! {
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
}

record! {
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
}

/// A well-formed failure preserves its code, even when this client does
/// not know the assignment. A malformed reply leaves the result unknown.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ReplyError {
    Refused(Outcome),
    Malformed(Error),
}

impl fmt::Display for ReplyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Refused(outcome) => {
                if let Some(status) = Status::from_code(outcome.0) {
                    write!(f, "{status}")
                } else {
                    write!(f, "{outcome}")
                }
            }
            Self::Malformed(error) => write!(f, "request outcome unknown ({error})"),
        }
    }
}

impl core::error::Error for ReplyError {}

impl From<Error> for ReplyError {
    fn from(error: Error) -> Self {
        Self::Malformed(error)
    }
}

/// A typed reply on the control channel. Replies carry no handles.
pub trait Reply: Sized {
    const OPERATION: u8;
    const MAX_SIZE: usize;

    #[doc(hidden)]
    fn outcome(&self) -> Status {
        Status::Ok
    }

    /// # Errors
    ///
    /// Returns a wire error if the output is too short.
    #[doc(hidden)]
    fn write_body(&self, writer: &mut Writer<'_>) -> Result<(), Error>;

    /// # Errors
    ///
    /// Returns a refusal or a wire error if the body cannot be decoded.
    #[doc(hidden)]
    fn read_body(outcome: Outcome, reader: &mut Reader<'_>) -> Result<Self, ReplyError>;

    /// # Errors
    ///
    /// Returns a wire error for an invalid reply or a short output buffer.
    fn encode_for(&self, header: RequestHeader, out: &mut [u8]) -> Result<usize, Error> {
        if header.operation() != Self::OPERATION {
            return Err(Error::WrongReply);
        }

        let mut writer = Writer::new(out);
        writer.bytes(&header.reply_bytes(self.outcome() as u8))?;
        self.write_body(&mut writer)?;

        Ok(writer.written())
    }

    /// # Errors
    ///
    /// Returns a refusal or an error for wrong correlation, wrong handle
    /// count, or a malformed body. The caller closes the channel on a
    /// malformed reply.
    fn decode_for(header: RequestHeader, bytes: &[u8], handles: usize) -> Result<Self, ReplyError> {
        if header.operation() != Self::OPERATION {
            return Err(Error::WrongReply.into());
        }
        wire::handles(handles, 0)?;
        let (outcome, body) = header.reply(bytes)?;
        let mut reader = Reader::new(body);
        let decoded = Self::read_body(outcome, &mut reader);
        if matches!(decoded, Err(ReplyError::Malformed(_))) {
            return decoded;
        }
        reader.finish()?;

        decoded
    }

    /// Decodes a reply for the synchronous client id.
    ///
    /// # Errors
    ///
    /// Returns a refusal or a wire error as in [`Reply::decode_for`].
    fn decode(bytes: &[u8], handles: usize) -> Result<Self, ReplyError> {
        Self::decode_for(serial_header(Self::OPERATION)?, bytes, handles)
    }
}

macro_rules! snapshot_reply {
    ($name:ident, $operation:ident) => {
        impl Reply for $name {
            const OPERATION: u8 = $operation;
            const MAX_SIZE: usize = wire::REPLY_HEADER + <Self as Field>::MAX;

            fn write_body(&self, writer: &mut Writer<'_>) -> Result<(), Error> {
                self.write(writer)
            }

            fn read_body(outcome: Outcome, reader: &mut Reader<'_>) -> Result<Self, ReplyError> {
                if outcome.0 != wire::OK {
                    return Err(ReplyError::Refused(outcome));
                }
                Ok(Self::read(reader)?)
            }
        }

        const _: () = assert!($name::MAX_SIZE <= MAX_MESSAGE);
    };
}

snapshot_reply!(StatusReply, STATUS);
snapshot_reply!(ConfigReply, CONFIG);
snapshot_reply!(ConnectionsReply, CONNECTIONS);
snapshot_reply!(SeedReply, SEED);

// Each field is defined once. A nonzero outcome carries no fields unless
// its definition supplies an explicit failure body.
macro_rules! operation_reply {
    (
        $(#[$attr:meta])* $name:ident, $operation:ident {
            $($(#[$field_attr:meta])* $field:ident: $ty:ty),+ $(,)?
        }
        $(failure_field { $(#[$extra_attr:meta])* $extra:ident: $extra_ty:ty = $on_success:expr })?
        failure $read_failure:ident, $write_failure:ident
    ) => {
        $(#[$attr])*
        #[derive(Clone, Copy, Debug, Eq, PartialEq)]
        pub struct $name {
            pub status: Status,
            $($(#[$field_attr])* pub $field: $ty,)+
            $($(#[$extra_attr])* pub $extra: $extra_ty,)?
        }

        impl Reply for $name {
            const OPERATION: u8 = $operation;
            const MAX_SIZE: usize = wire::REPLY_HEADER $(+ <$ty as Field>::MAX)+;

            fn outcome(&self) -> Status {
                self.status
            }

            fn write_body(&self, writer: &mut Writer<'_>) -> Result<(), Error> {
                if self.status != Status::Ok {
                    return self.$write_failure(writer);
                }
                $(if self.$extra != $on_success { return Err(Error::InvalidValue); })?
                $(self.$field.write(writer)?;)+
                Ok(())
            }

            fn read_body(outcome: Outcome, reader: &mut Reader<'_>) -> Result<Self, ReplyError> {
                let status = Status::from_code(outcome.0).ok_or(ReplyError::Refused(outcome))?;
                if status != Status::Ok {
                    return Self::$read_failure(status, reader);
                }
                Ok(Self {
                    status,
                    $($field: <$ty as Field>::read(reader)?,)+
                    $($extra: $on_success,)?
                })
            }
        }

        const _: () = assert!($name::MAX_SIZE <= MAX_MESSAGE);
    };
}

operation_reply! {
    /// Reply to PING. A failure carries no echo details or handles.
    PingReply, PING {
        seq: u16,
        /// IPv4 time to live from the echo.
        ttl: u8,
        /// Ticks between sending the echo and receiving it.
        rtt: u32,
        /// Bytes of echo data received.
        length: u16,
        /// Whether the received echo data matches what the client sent.
        matched: bool,
    }
    failure read_failure, write_failure
}

impl PingReply {
    /// An unsuccessful ping. The sequence is used by the server internally
    /// and remains zero when decoding a failure body.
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

    fn read_failure(status: Status, _: &mut Reader<'_>) -> Result<Self, ReplyError> {
        Ok(Self::failed(status, 0))
    }

    fn write_failure(&self, _: &mut Writer<'_>) -> Result<(), Error> {
        Ok(())
    }
}

operation_reply! {
    /// Reply to RESOLVE. BadResponse includes a single Problem byte.
    /// Other failures have an empty body. No outcome carries a handle.
    ResolveReply, RESOLVE {
        address: [u8; 4],
        /// Seconds the record stays valid.
        ttl: u32,
        /// Whether the reply came from the cache.
        cached: bool,
    }
    failure_field {
        /// Why the DNS response was invalid, only present for BadResponse.
        problem: Problem = Problem::None
    }
    failure read_failure, write_failure
}

impl ResolveReply {
    pub const fn failed(status: Status, problem: Problem) -> Self {
        Self {
            status,
            address: [0; 4],
            ttl: 0,
            cached: false,
            problem,
        }
    }

    fn read_failure(status: Status, reader: &mut Reader<'_>) -> Result<Self, ReplyError> {
        let problem = if status == Status::BadResponse {
            let reason = Problem::read(reader)?;
            if reason == Problem::None {
                return Err(Error::InvalidValue.into());
            }
            reason
        } else {
            Problem::None
        };
        Ok(Self::failed(status, problem))
    }

    fn write_failure(&self, writer: &mut Writer<'_>) -> Result<(), Error> {
        match (self.status == Status::BadResponse, self.problem) {
            (false, Problem::None) => Ok(()),
            (true, Problem::Truncated | Problem::Oversized | Problem::Malformed) => {
                self.problem.write(writer)
            }
            _ => Err(Error::InvalidValue),
        }
    }
}

operation_reply! {
    /// Reply to OPEN. Success gives the local port and negotiated MSS.
    /// Failures carry no fields. The stream travels through the handle
    /// attached to the request, so no reply carries a handle.
    OpenReply, OPEN {
        local_port: u16,
        mss: u16,
    }
    failure read_failure, write_failure
}

impl OpenReply {
    pub const fn failed(status: Status) -> Self {
        Self {
            status,
            local_port: 0,
            mss: 0,
        }
    }

    fn read_failure(status: Status, _: &mut Reader<'_>) -> Result<Self, ReplyError> {
        Ok(Self::failed(status))
    }

    fn write_failure(&self, _: &mut Writer<'_>) -> Result<(), Error> {
        Ok(())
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

#[cfg(test)]
mod vectors;
