//! A DHCP client (RFC 2131, options from RFC 2132) for one interface: the
//! messages, strict parsing of the server's replies, and the lease's state
//! machine. It sends nothing itself: [`Client::poll`] and
//! [`Client::receive`] write the next message, and the caller sends it over
//! UDP (port 68 to 67).
//!
//! - **States:** `Init` → `Selecting` (DISCOVER, broadcast) → `Requesting`
//!   (REQUEST for the first valid offer) → `Bound`. At T1 it renews with
//!   the server (unicast), at T2 it rebinds with any server (broadcast),
//!   and at the lease's end it gives the address up.
//! - **Retransmission:** in `Selecting` and `Requesting`, after
//!   [`FIRST_RETRY`] ticks, doubling up to [`MAX_RETRY`], at most
//!   [`ATTEMPTS`] times; then it waits [`RESTART`] ticks and starts again.
//!   Renewing and rebinding resend every half of the time left (at least
//!   [`MIN_RENEW_RETRY`]).
//! - **What is accepted:** only a reply (op 2) for the current transaction
//!   ID and our hardware address, with the magic cookie, well-formed
//!   options, and the message type the state expects. An offer or ACK
//!   needs a usable address, a contiguous mask of /8 to /30, a server
//!   identifier, and a lease time. The ACK of a request must be for the
//!   address offered (requesting) or held (renewing, rebinding). Everything
//!   else is counted `ignored`.
//! - **Broadcast replies:** requests made without an address set the
//!   broadcast flag, so the server's replies reach an interface that
//!   accepts only broadcasts.

use net_protocol::{DhcpCounters, DhcpState};

use crate::ipv4::valid_source;
use crate::wire::{Reader, Writer};
use crate::{Ipv4Address, Mac, Ticks};

pub const CLIENT_PORT: u16 = 68;
pub const SERVER_PORT: u16 = 67;
/// The largest message the client writes.
pub const MAX_MESSAGE: usize = 300;
/// Ticks before the first retransmission.
pub const FIRST_RETRY: Ticks = 100;
/// The longest wait between retransmissions.
pub const MAX_RETRY: Ticks = 800;
/// Messages sent per exchange before starting over.
pub const ATTEMPTS: u32 = 4;
/// Ticks to wait before starting over.
pub const RESTART: Ticks = 200;
/// The shortest wait between renewal (or rebinding) requests.
pub const MIN_RENEW_RETRY: Ticks = 200;
/// Leases longer than this (one day) are taken as this long.
pub const MAX_LEASE_SECONDS: u32 = 86_400;
const TICKS_PER_SECOND: Ticks = 100;

const MAGIC: [u8; 4] = [99, 130, 83, 99];
const BROADCAST_FLAG: u16 = 0x8000;

const DISCOVER: u8 = 1;
const OFFER: u8 = 2;
const REQUEST: u8 = 3;
const ACK: u8 = 5;
const NAK: u8 = 6;

const OPTION_PAD: u8 = 0;
const OPTION_MASK: u8 = 1;
const OPTION_ROUTER: u8 = 3;
const OPTION_DNS: u8 = 6;
const OPTION_REQUESTED: u8 = 50;
const OPTION_LEASE: u8 = 51;
const OPTION_TYPE: u8 = 53;
const OPTION_SERVER: u8 = 54;
const OPTION_PARAMETERS: u8 = 55;
const OPTION_T1: u8 = 58;
const OPTION_T2: u8 = 59;
const OPTION_END: u8 = 255;

/// What a server granted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Lease {
    pub address: Ipv4Address,
    pub prefix: u8,
    pub server: Ipv4Address,
    pub router: Option<Ipv4Address>,
    pub dns: Option<Ipv4Address>,
    /// Seconds: the lease, and when to renew (T1) and rebind (T2).
    pub seconds: u32,
    pub t1: u32,
    pub t2: u32,
}

/// A server's reply.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reply {
    Offer(Lease),
    Ack(Lease),
    Nak,
}

/// Why a message was not taken as a reply to us.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ignored {
    /// Not a server's reply.
    NotReply,
    /// Another transaction or another client.
    OtherTransaction,
    Malformed,
}

/// The fixed part of a message, as it is on the wire.
struct Fixed {
    op: u8,
    hardware_type: u8,
    hardware_length: u8,
    xid: u32,
    your_address: Ipv4Address,
    hardware_address: Mac,
    magic: [u8; 4],
}

/// Reads the fixed part and the magic cookie, leaving `reader` at the
/// options.
fn read_fixed(reader: &mut Reader<'_>) -> Option<Fixed> {
    let op = reader.u8()?;
    let hardware_type = reader.u8()?;
    let hardware_length = reader.u8()?;
    // Hops.
    reader.skip(1)?;
    let xid = reader.u32()?;
    // Seconds, flags, and the client's address.
    reader.skip(8)?;
    let your_address = reader.array()?;
    // The next server's and the relay's addresses.
    reader.skip(8)?;
    let hardware_address = reader.array()?;
    // The rest of the hardware address field, the server's name, and the
    // boot file.
    reader.skip(10 + 64 + 128)?;
    let magic = reader.array()?;
    Some(Fixed {
        op,
        hardware_type,
        hardware_length,
        xid,
        your_address,
        hardware_address,
        magic,
    })
}

/// Parses a server's reply to transaction `xid` from the client at `mac`.
///
/// # Errors
///
/// [`Ignored`] says why the message is not a usable reply to us.
pub fn parse_reply(bytes: &[u8], xid: u32, mac: Mac) -> Result<Reply, Ignored> {
    let mut reader = Reader::new(bytes);
    let fixed = read_fixed(&mut reader).ok_or(Ignored::Malformed)?;
    if fixed.op != 2 {
        return Err(Ignored::NotReply);
    }
    if fixed.hardware_type != 1 || fixed.hardware_length != 6 || fixed.magic != MAGIC {
        return Err(Ignored::Malformed);
    }
    if fixed.xid != xid || fixed.hardware_address != mac {
        return Err(Ignored::OtherTransaction);
    }

    let options = Options::parse(reader.rest())?;
    match options.kind {
        Some(NAK) => Ok(Reply::Nak),
        Some(kind @ (OFFER | ACK)) => {
            let lease = options.lease(fixed.your_address)?;
            Ok(if kind == OFFER {
                Reply::Offer(lease)
            } else {
                Reply::Ack(lease)
            })
        }
        _ => Err(Ignored::Malformed),
    }
}

/// The options a reply may carry, each at most once.
#[derive(Default)]
struct Options {
    kind: Option<u8>,
    mask: Option<Ipv4Address>,
    router: Option<Ipv4Address>,
    dns: Option<Ipv4Address>,
    server: Option<Ipv4Address>,
    lease: Option<u32>,
    t1: Option<u32>,
    t2: Option<u32>,
}

impl Options {
    /// Walks the options to the end option; every length is checked, and a
    /// repeated option is malformed.
    fn parse(mut bytes: &[u8]) -> Result<Self, Ignored> {
        let mut options = Self::default();

        loop {
            let (&code, rest) = bytes.split_first().ok_or(Ignored::Malformed)?;
            match code {
                OPTION_PAD => {
                    bytes = rest;
                    continue;
                }
                OPTION_END => return Ok(options),
                _ => {}
            }

            let (&length, rest) = rest.split_first().ok_or(Ignored::Malformed)?;
            let (value, rest) = rest
                .split_at_checked(usize::from(length))
                .ok_or(Ignored::Malformed)?;
            bytes = rest;

            if options.set(code, value)? {
                return Err(Ignored::Malformed);
            }
        }
    }

    /// Stores one option's value; returns whether the option was already
    /// set. Options the client does not use are skipped.
    fn set(&mut self, code: u8, value: &[u8]) -> Result<bool, Ignored> {
        let was_set = match code {
            OPTION_TYPE => match value {
                [kind] => self.kind.replace(*kind).is_some(),
                _ => return Err(Ignored::Malformed),
            },
            OPTION_MASK => self.mask.replace(single_address(value)?).is_some(),
            OPTION_ROUTER => self.router.replace(first_address(value)?).is_some(),
            OPTION_DNS => self.dns.replace(first_address(value)?).is_some(),
            OPTION_SERVER => self.server.replace(single_address(value)?).is_some(),
            OPTION_LEASE => self.lease.replace(word(value)?).is_some(),
            OPTION_T1 => self.t1.replace(word(value)?).is_some(),
            OPTION_T2 => self.t2.replace(word(value)?).is_some(),
            _ => false,
        };

        Ok(was_set)
    }

    /// The lease an offer or ACK grants for `address`.
    fn lease(&self, address: Ipv4Address) -> Result<Lease, Ignored> {
        let prefix = self.mask.and_then(prefix_of).ok_or(Ignored::Malformed)?;
        let server = self.server.ok_or(Ignored::Malformed)?;
        let seconds = self
            .lease
            .filter(|&seconds| seconds >= 1)
            .ok_or(Ignored::Malformed)?
            .min(MAX_LEASE_SECONDS);
        let optional_usable = |address: Option<Ipv4Address>| address.is_none_or(valid_source);
        let addresses_usable = valid_source(address)
            && valid_source(server)
            && optional_usable(self.router)
            && optional_usable(self.dns);
        if !addresses_usable {
            return Err(Ignored::Malformed);
        }

        // T1 and T2 default to half and seven eighths of the lease, and
        // must keep T1 < T2 < the lease.
        let seven_eighths = u64::from(seconds) * 7 / 8;
        let (mut t1, mut t2) = (seconds / 2, u32::try_from(seven_eighths).unwrap_or(seconds));
        if let (Some(a), Some(b)) = (self.t1, self.t2)
            && a < b
            && b < seconds
        {
            (t1, t2) = (a, b);
        }
        Ok(Lease {
            address,
            prefix,
            server,
            router: self.router,
            dns: self.dns,
            seconds,
            t1,
            t2,
        })
    }
}

/// The address in an option that holds exactly one.
fn single_address(value: &[u8]) -> Result<Ipv4Address, Ignored> {
    value.try_into().map_err(|_| Ignored::Malformed)
}

/// The first address of an option that holds a list (routers, DNS servers).
fn first_address(value: &[u8]) -> Result<Ipv4Address, Ignored> {
    match value {
        [a, b, c, d, rest @ ..] if rest.len() % 4 == 0 => Ok([*a, *b, *c, *d]),
        _ => Err(Ignored::Malformed),
    }
}

fn word(value: &[u8]) -> Result<u32, Ignored> {
    let value: [u8; 4] = value.try_into().map_err(|_| Ignored::Malformed)?;
    Ok(u32::from_be_bytes(value))
}

/// The prefix length of a contiguous mask of /8 to /30.
fn prefix_of(mask: Ipv4Address) -> Option<u8> {
    let mask = u32::from_be_bytes(mask);
    let prefix = mask.leading_ones();
    let contiguous = mask.checked_shl(prefix).unwrap_or(0) == 0;
    if !contiguous || !(8..=30).contains(&prefix) {
        return None;
    }
    u8::try_from(prefix).ok()
}

/// Where a message goes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Destination {
    /// `255.255.255.255`.
    Broadcast,
    /// The server, by unicast (renewing).
    Server(Ipv4Address),
}

/// A message [`Client::poll`] or [`Client::receive`] wrote.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Outgoing {
    pub to: Destination,
    message: [u8; MAX_MESSAGE],
    length: usize,
}

impl Outgoing {
    /// The message to send over UDP.
    pub fn bytes(&self) -> &[u8] {
        self.message.get(..self.length).unwrap_or(&[])
    }
}

/// What happened to the interface's address.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Change {
    /// Use this lease's address (new, or renewed).
    Configured(Lease),
    /// The address is gone (the lease ended, or a server refused it).
    Deconfigured,
}

/// What a call produced.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Step {
    pub send: Option<Outgoing>,
    pub change: Option<Change>,
}

/// A message the client writes.
#[derive(Clone, Copy)]
enum Message {
    Discover,
    /// A REQUEST for an offer.
    Select(Lease),
    /// A REQUEST to extend the lease on the address held.
    Extend(Ipv4Address),
}

/// A lease and when it was granted.
#[derive(Clone, Copy)]
struct Held {
    lease: Lease,
    granted_at: Ticks,
}

impl Held {
    /// The tick `seconds` after the lease was granted.
    fn at(&self, seconds: u32) -> Ticks {
        self.granted_at + Ticks::from(seconds) * TICKS_PER_SECOND
    }
}

/// Where the client is in the lease's life; the lease it holds or the
/// offer it is taking goes with the phase.
#[derive(Clone, Copy)]
enum Phase {
    Init,
    Selecting,
    Requesting { offer: Lease },
    Bound(Held),
    Renewing(Held),
    Rebinding(Held),
}

pub struct Client {
    mac: Mac,
    phase: Phase,
    xid: u32,
    rng: u64,
    attempts: u32,
    wait: Ticks,
    /// When to send again, or to start (`Init`).
    retry_at: Ticks,
    counters: DhcpCounters,
}

impl Client {
    /// A client that starts at once; `seed` varies its transaction IDs.
    pub const fn new(mac: Mac, seed: u64) -> Self {
        Self {
            mac,
            phase: Phase::Init,
            xid: 0,
            rng: seed | 1,
            attempts: 0,
            wait: FIRST_RETRY,
            retry_at: 0,
            counters: DhcpCounters {
                discovers: 0,
                offers: 0,
                requests: 0,
                acks: 0,
                naks: 0,
                ignored: 0,
                renewals: 0,
            },
        }
    }

    pub fn state(&self) -> DhcpState {
        match self.phase {
            Phase::Init => DhcpState::Init,
            Phase::Selecting => DhcpState::Selecting,
            Phase::Requesting { .. } => DhcpState::Requesting,
            Phase::Bound(_) => DhcpState::Bound,
            Phase::Renewing(_) => DhcpState::Renewing,
            Phase::Rebinding(_) => DhcpState::Rebinding,
        }
    }

    /// The lease in force (bound, renewing, or rebinding).
    pub fn lease(&self) -> Option<Lease> {
        self.held().map(|held| held.lease)
    }

    fn held(&self) -> Option<Held> {
        match self.phase {
            Phase::Bound(held) | Phase::Renewing(held) | Phase::Rebinding(held) => Some(held),
            Phase::Init | Phase::Selecting | Phase::Requesting { .. } => None,
        }
    }

    pub fn counters(&self) -> DhcpCounters {
        self.counters
    }

    /// Seconds left on the lease in force.
    pub fn remaining(&self, now: Ticks) -> u32 {
        let Some(held) = self.held() else {
            return 0;
        };

        let end = held.at(held.lease.seconds);
        u32::try_from(end.saturating_sub(now) / TICKS_PER_SECOND).unwrap_or(u32::MAX)
    }

    /// When [`Client::poll`] next has work.
    pub fn next_deadline(&self) -> Ticks {
        match self.phase {
            Phase::Bound(held) => held.at(held.lease.t1),
            Phase::Renewing(held) => self.retry_at.min(held.at(held.lease.t2)),
            Phase::Rebinding(held) => self.retry_at.min(held.at(held.lease.seconds)),
            Phase::Init | Phase::Selecting | Phase::Requesting { .. } => self.retry_at,
        }
    }

    /// Moves on with time: starts, retransmits, renews, rebinds, or lets
    /// the lease go.
    pub fn poll(&mut self, now: Ticks) -> Step {
        match self.phase {
            Phase::Init if now >= self.retry_at => {
                self.begin(Phase::Selecting, now);
                self.send_discover()
            }
            Phase::Selecting if now >= self.retry_at => {
                if !self.back_off(now) {
                    return Step::default();
                }
                self.send_discover()
            }
            Phase::Requesting { offer } if now >= self.retry_at => {
                if !self.back_off(now) {
                    return Step::default();
                }
                self.send_selecting_request(offer)
            }
            Phase::Bound(held) if now >= held.at(held.lease.t1) => {
                self.begin(Phase::Renewing(held), now);
                self.renew_retry(now, held.at(held.lease.t2));
                self.send_extend(Destination::Server(held.lease.server), held.lease.address)
            }
            Phase::Renewing(held) if now >= held.at(held.lease.t2) => {
                self.begin(Phase::Rebinding(held), now);
                self.renew_retry(now, held.at(held.lease.seconds));
                self.send_extend(Destination::Broadcast, held.lease.address)
            }
            Phase::Rebinding(held) if now >= held.at(held.lease.seconds) => self.lose_lease(now),
            Phase::Renewing(held) if now >= self.retry_at => {
                self.renew_retry(now, held.at(held.lease.t2));
                self.send_extend(Destination::Server(held.lease.server), held.lease.address)
            }
            Phase::Rebinding(held) if now >= self.retry_at => {
                self.renew_retry(now, held.at(held.lease.seconds));
                self.send_extend(Destination::Broadcast, held.lease.address)
            }
            Phase::Init
            | Phase::Selecting
            | Phase::Requesting { .. }
            | Phase::Bound(_)
            | Phase::Renewing(_)
            | Phase::Rebinding(_) => Step::default(),
        }
    }

    /// Handles a datagram from a server's port.
    pub fn receive(&mut self, bytes: &[u8], now: Ticks) -> Step {
        let reply = match self.phase {
            Phase::Init | Phase::Bound(_) => Err(Ignored::OtherTransaction),
            Phase::Selecting
            | Phase::Requesting { .. }
            | Phase::Renewing(_)
            | Phase::Rebinding(_) => parse_reply(bytes, self.xid, self.mac),
        };

        match (self.phase, reply) {
            (Phase::Selecting, Ok(Reply::Offer(offer))) => {
                self.counters.offers = self.counters.offers.wrapping_add(1);
                self.phase = Phase::Requesting { offer };
                self.attempts = 1;
                self.wait = FIRST_RETRY;
                self.retry_at = now + self.wait;
                self.send_selecting_request(offer)
            }
            (Phase::Requesting { offer }, Ok(Reply::Ack(lease)))
                if offer.address == lease.address =>
            {
                self.counters.acks = self.counters.acks.wrapping_add(1);
                self.bind(lease, now)
            }
            (Phase::Renewing(held) | Phase::Rebinding(held), Ok(Reply::Ack(lease)))
                if held.lease.address == lease.address =>
            {
                self.counters.acks = self.counters.acks.wrapping_add(1);
                self.counters.renewals = self.counters.renewals.wrapping_add(1);
                self.bind(lease, now)
            }
            (Phase::Requesting { .. }, Ok(Reply::Nak)) => {
                self.counters.naks = self.counters.naks.wrapping_add(1);
                // Start over at once.
                self.phase = Phase::Init;
                self.retry_at = now;
                Step::default()
            }
            (Phase::Renewing(_) | Phase::Rebinding(_), Ok(Reply::Nak)) => {
                self.counters.naks = self.counters.naks.wrapping_add(1);
                self.lose_lease(now)
            }
            _ => {
                self.counters.ignored = self.counters.ignored.wrapping_add(1);
                Step::default()
            }
        }
    }

    fn bind(&mut self, lease: Lease, now: Ticks) -> Step {
        self.phase = Phase::Bound(Held {
            lease,
            granted_at: now,
        });
        Step {
            send: None,
            change: Some(Change::Configured(lease)),
        }
    }

    /// Takes the address away and starts over at once.
    fn lose_lease(&mut self, now: Ticks) -> Step {
        self.phase = Phase::Init;
        self.retry_at = now;

        Step {
            send: None,
            change: Some(Change::Deconfigured),
        }
    }

    /// A new exchange in `phase`: a new transaction ID, first attempt.
    fn begin(&mut self, phase: Phase, now: Ticks) {
        self.phase = phase;
        self.rng ^= self.rng << 13;
        self.rng ^= self.rng >> 7;
        self.rng ^= self.rng << 17;
        let [byte0, byte1, byte2, byte3, ..] = self.rng.to_le_bytes();
        self.xid = u32::from_le_bytes([byte0, byte1, byte2, byte3]);
        self.attempts = 1;
        self.wait = FIRST_RETRY;
        self.retry_at = now + self.wait;
    }

    /// Prepares the next retransmission of a DISCOVER or selecting REQUEST,
    /// doubling the wait. After [`ATTEMPTS`] sends it gives up instead and
    /// starts over after [`RESTART`]; false then.
    fn back_off(&mut self, now: Ticks) -> bool {
        if self.attempts >= ATTEMPTS {
            self.phase = Phase::Init;
            self.retry_at = now + RESTART;
            return false;
        }

        self.attempts += 1;
        self.wait = (self.wait * 2).min(MAX_RETRY);
        self.retry_at = now + self.wait;
        true
    }

    /// Renewing and rebinding resend after half the time left before
    /// `until`, and at least [`MIN_RENEW_RETRY`] apart.
    fn renew_retry(&mut self, now: Ticks, until: Ticks) {
        self.retry_at = now + (until.saturating_sub(now) / 2).max(MIN_RENEW_RETRY);
    }

    fn send_discover(&mut self) -> Step {
        self.counters.discovers = self.counters.discovers.wrapping_add(1);
        self.send(Destination::Broadcast, Message::Discover)
    }

    fn send_selecting_request(&mut self, offer: Lease) -> Step {
        self.counters.requests = self.counters.requests.wrapping_add(1);
        self.send(Destination::Broadcast, Message::Select(offer))
    }

    /// A REQUEST to extend the lease on `address` (renewing or rebinding).
    fn send_extend(&mut self, to: Destination, address: Ipv4Address) -> Step {
        self.counters.requests = self.counters.requests.wrapping_add(1);
        self.send(to, Message::Extend(address))
    }

    fn send(&self, to: Destination, message: Message) -> Step {
        let mut bytes = [0u8; MAX_MESSAGE];
        let send = self.write(&mut bytes, message).map(|length| Outgoing {
            to,
            message: bytes,
            length,
        });

        Step { send, change: None }
    }

    /// Writes `message` into `out`; returns its length, or `None` if `out`
    /// is too small (it never is: [`MAX_MESSAGE`] holds every message).
    fn write(&self, out: &mut [u8], message: Message) -> Option<usize> {
        let (kind, client_address, selected) = match message {
            Message::Discover => (DISCOVER, [0; 4], None),
            Message::Select(offer) => (REQUEST, [0; 4], Some(offer)),
            Message::Extend(address) => (REQUEST, address, None),
        };

        let mut writer = Writer::new(out);
        // Op, hardware type and length, and no hops.
        writer.put(&[1, 1, 6, 0])?;
        writer.put(&self.xid.to_be_bytes())?;
        // No seconds elapsed. Without an address, ask for broadcast replies.
        writer.skip(2)?;
        if client_address == [0; 4] {
            writer.put_u16(BROADCAST_FLAG)?;
        } else {
            writer.skip(2)?;
        }
        writer.put(&client_address)?;
        // Your, the server's, and the relay's addresses.
        writer.skip(12)?;
        writer.put(&self.mac)?;
        // The rest of the hardware address field, the server's name, and the
        // boot file.
        writer.skip(10 + 64 + 128)?;
        writer.put(&MAGIC)?;

        write_option(&mut writer, OPTION_TYPE, &[kind])?;
        if let Some(offer) = selected {
            write_option(&mut writer, OPTION_REQUESTED, &offer.address)?;
            write_option(&mut writer, OPTION_SERVER, &offer.server)?;
        }
        let parameters = [
            OPTION_MASK,
            OPTION_ROUTER,
            OPTION_DNS,
            OPTION_LEASE,
            OPTION_T1,
            OPTION_T2,
        ];
        write_option(&mut writer, OPTION_PARAMETERS, &parameters)?;
        writer.put(&[OPTION_END])?;
        Some(writer.position())
    }
}

fn write_option(writer: &mut Writer<'_>, code: u8, value: &[u8]) -> Option<()> {
    writer.put(&[code, u8::try_from(value.len()).ok()?])?;
    writer.put(value)
}

#[cfg(test)]
mod tests;
