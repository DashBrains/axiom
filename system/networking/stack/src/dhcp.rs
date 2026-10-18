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

const FIXED: usize = 236;
const MAGIC: [u8; 4] = [99, 130, 83, 99];
const OPTIONS: usize = FIXED + MAGIC.len();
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

/// Parses a server's reply to transaction `xid` from the client at `mac`.
pub fn parse_reply(bytes: &[u8], xid: u32, mac: Mac) -> Result<Reply, Ignored> {
    let fixed: &[u8; OPTIONS] = bytes.first_chunk().ok_or(Ignored::Malformed)?;
    if fixed[0] != 2 {
        return Err(Ignored::NotReply);
    }
    if fixed[1] != 1 || fixed[2] != 6 || fixed[FIXED..OPTIONS] != MAGIC {
        return Err(Ignored::Malformed);
    }
    if u32::from_be_bytes([fixed[4], fixed[5], fixed[6], fixed[7]]) != xid || fixed[28..34] != mac {
        return Err(Ignored::OtherTransaction);
    }
    let options = Options::parse(bytes.get(OPTIONS..).unwrap_or(&[]))?;
    match options.kind {
        Some(NAK) => Ok(Reply::Nak),
        Some(kind @ (OFFER | ACK)) => {
            let address = [fixed[16], fixed[17], fixed[18], fixed[19]];
            let lease = options.lease(address)?;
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
        let (mut t1, mut t2) = (seconds / 2, (u64::from(seconds) * 7 / 8) as u32);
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
    (mask.checked_shl(prefix).unwrap_or(0) == 0 && (8..=30).contains(&prefix))
        .then_some(prefix as u8)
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
    pub length: usize,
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

pub struct Client {
    mac: Mac,
    state: DhcpState,
    xid: u32,
    rng: u64,
    attempts: u32,
    wait: Ticks,
    retry_at: Ticks,
    offer: Option<Lease>,
    lease: Option<Lease>,
    bound_at: Ticks,
    counters: DhcpCounters,
}

impl Client {
    /// A client that starts at once; `seed` varies its transaction IDs.
    pub const fn new(mac: Mac, seed: u64) -> Self {
        Self {
            mac,
            state: DhcpState::Init,
            xid: 0,
            rng: seed | 1,
            attempts: 0,
            wait: FIRST_RETRY,
            retry_at: 0,
            offer: None,
            lease: None,
            bound_at: 0,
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
        self.state
    }

    /// The lease in force (bound, renewing, or rebinding).
    pub fn lease(&self) -> Option<Lease> {
        self.lease.filter(|_| self.state.configured())
    }

    pub fn counters(&self) -> DhcpCounters {
        self.counters
    }

    /// Seconds left on the lease in force.
    pub fn remaining(&self, now: Ticks) -> u32 {
        let Some(lease) = self.lease() else {
            return 0;
        };

        let end = self.at(lease.seconds);
        (end.saturating_sub(now) / TICKS_PER_SECOND) as u32
    }

    /// The tick `seconds` after the lease was granted.
    fn at(&self, seconds: u32) -> Ticks {
        self.bound_at + Ticks::from(seconds) * TICKS_PER_SECOND
    }

    /// When [`Client::poll`] next has work.
    pub fn next_deadline(&self) -> Ticks {
        match (self.state, self.lease) {
            (DhcpState::Bound, Some(lease)) => self.at(lease.t1),
            (DhcpState::Renewing, Some(lease)) => self.retry_at.min(self.at(lease.t2)),
            (DhcpState::Rebinding, Some(lease)) => self.retry_at.min(self.at(lease.seconds)),
            _ => self.retry_at,
        }
    }

    /// Moves on with time: starts, retransmits, renews, rebinds, or lets
    /// the lease go. Writes any message into `out`.
    pub fn poll(&mut self, now: Ticks, out: &mut [u8; MAX_MESSAGE]) -> Step {
        let lease = self.lease;
        match (self.state, lease) {
            (DhcpState::Init, _) if now >= self.retry_at => {
                self.begin(DhcpState::Selecting, now);
                self.send_discover(out)
            }
            (DhcpState::Selecting | DhcpState::Requesting, _) if now >= self.retry_at => {
                if self.attempts >= ATTEMPTS {
                    self.state = DhcpState::Init;
                    self.offer = None;
                    self.retry_at = now + RESTART;
                    return Step::default();
                }
                self.attempts += 1;
                self.wait = (self.wait * 2).min(MAX_RETRY);
                self.retry_at = now + self.wait;
                match self.state {
                    DhcpState::Selecting => self.send_discover(out),
                    _ => self.send_selecting_request(out),
                }
            }
            (DhcpState::Bound, Some(lease)) if now >= self.at(lease.t1) => {
                self.begin(DhcpState::Renewing, now);
                self.renew_retry(now, self.at(lease.t2));
                self.send_extend(out, Destination::Server(lease.server), lease.address)
            }
            (DhcpState::Renewing, Some(lease)) if now >= self.at(lease.t2) => {
                self.begin(DhcpState::Rebinding, now);
                self.renew_retry(now, self.at(lease.seconds));
                self.send_extend(out, Destination::Broadcast, lease.address)
            }
            (DhcpState::Rebinding, Some(lease)) if now >= self.at(lease.seconds) => {
                self.lose_lease(now)
            }
            (DhcpState::Renewing, Some(lease)) if now >= self.retry_at => {
                self.renew_retry(now, self.at(lease.t2));
                self.send_extend(out, Destination::Server(lease.server), lease.address)
            }
            (DhcpState::Rebinding, Some(lease)) if now >= self.retry_at => {
                self.renew_retry(now, self.at(lease.seconds));
                self.send_extend(out, Destination::Broadcast, lease.address)
            }
            _ => Step::default(),
        }
    }

    /// Handles a datagram from a server's port.
    pub fn receive(&mut self, bytes: &[u8], now: Ticks, out: &mut [u8; MAX_MESSAGE]) -> Step {
        let reply = match self.state {
            DhcpState::Init | DhcpState::Bound => Err(Ignored::OtherTransaction),
            _ => parse_reply(bytes, self.xid, self.mac),
        };
        match (self.state, reply) {
            (DhcpState::Selecting, Ok(Reply::Offer(offer))) => {
                self.counters.offers += 1;
                self.offer = Some(offer);
                self.state = DhcpState::Requesting;
                self.attempts = 1;
                self.wait = FIRST_RETRY;
                self.retry_at = now + self.wait;
                self.send_selecting_request(out)
            }
            (DhcpState::Requesting, Ok(Reply::Ack(lease)))
                if self.offer.map(|offer| offer.address) == Some(lease.address) =>
            {
                self.counters.acks += 1;
                self.bind(lease, now)
            }
            (DhcpState::Renewing | DhcpState::Rebinding, Ok(Reply::Ack(lease)))
                if self.lease.map(|held| held.address) == Some(lease.address) =>
            {
                self.counters.acks += 1;
                self.counters.renewals += 1;
                self.bind(lease, now)
            }
            (DhcpState::Requesting, Ok(Reply::Nak)) => {
                self.counters.naks += 1;
                // Start over at once.
                self.state = DhcpState::Init;
                self.offer = None;
                self.retry_at = now;
                Step::default()
            }
            (DhcpState::Renewing | DhcpState::Rebinding, Ok(Reply::Nak)) => {
                self.counters.naks += 1;
                self.lose_lease(now)
            }
            _ => {
                self.counters.ignored += 1;
                Step::default()
            }
        }
    }

    fn bind(&mut self, lease: Lease, now: Ticks) -> Step {
        self.state = DhcpState::Bound;
        self.lease = Some(lease);
        self.offer = None;
        self.bound_at = now;
        Step {
            send: None,
            change: Some(Change::Configured(lease)),
        }
    }

    /// Takes the address away and starts over at once.
    fn lose_lease(&mut self, now: Ticks) -> Step {
        self.state = DhcpState::Init;
        self.lease = None;
        self.offer = None;
        self.retry_at = now;

        Step {
            send: None,
            change: Some(Change::Deconfigured),
        }
    }

    /// A new exchange: a new transaction ID, first attempt.
    fn begin(&mut self, state: DhcpState, now: Ticks) {
        self.state = state;
        self.rng ^= self.rng << 13;
        self.rng ^= self.rng >> 7;
        self.rng ^= self.rng << 17;
        self.xid = self.rng as u32;
        self.attempts = 1;
        self.wait = FIRST_RETRY;
        self.retry_at = now + self.wait;
    }

    /// Renewing and rebinding resend after half the time left before
    /// `until`, and at least [`MIN_RENEW_RETRY`] apart.
    fn renew_retry(&mut self, now: Ticks, until: Ticks) {
        self.retry_at = now + (until.saturating_sub(now) / 2).max(MIN_RENEW_RETRY);
    }

    fn send_discover(&mut self, out: &mut [u8; MAX_MESSAGE]) -> Step {
        self.counters.discovers += 1;
        let length = self.write(out, DISCOVER, [0; 4], None);
        Step {
            send: Some(Outgoing {
                to: Destination::Broadcast,
                length,
            }),
            change: None,
        }
    }

    fn send_selecting_request(&mut self, out: &mut [u8; MAX_MESSAGE]) -> Step {
        let Some(offer) = self.offer else {
            return Step::default();
        };
        self.counters.requests += 1;
        let length = self.write(out, REQUEST, [0; 4], Some(offer));
        Step {
            send: Some(Outgoing {
                to: Destination::Broadcast,
                length,
            }),
            change: None,
        }
    }

    /// A REQUEST to extend the lease on `address` (renewing or rebinding).
    fn send_extend(
        &mut self,
        out: &mut [u8; MAX_MESSAGE],
        to: Destination,
        address: Ipv4Address,
    ) -> Step {
        self.counters.requests += 1;
        let length = self.write(out, REQUEST, address, None);
        Step {
            send: Some(Outgoing { to, length }),
            change: None,
        }
    }

    /// Writes a message: `client` is the address already held (`ciaddr`);
    /// `selected` names the offer being requested.
    fn write(
        &self,
        out: &mut [u8; MAX_MESSAGE],
        kind: u8,
        client: Ipv4Address,
        selected: Option<Lease>,
    ) -> usize {
        out.fill(0);
        out[0] = 1;
        out[1] = 1;
        out[2] = 6;
        out[4..8].copy_from_slice(&self.xid.to_be_bytes());
        // Without an address, ask for broadcast replies.
        if client == [0; 4] {
            out[10..12].copy_from_slice(&BROADCAST_FLAG.to_be_bytes());
        }
        out[12..16].copy_from_slice(&client);
        out[28..34].copy_from_slice(&self.mac);
        out[FIXED..OPTIONS].copy_from_slice(&MAGIC);
        let mut at = OPTIONS;
        let mut option = |code: u8, value: &[u8]| {
            out[at] = code;
            out[at + 1] = value.len() as u8;
            out[at + 2..at + 2 + value.len()].copy_from_slice(value);
            at += 2 + value.len();
        };
        option(OPTION_TYPE, &[kind]);
        if let Some(offer) = selected {
            option(OPTION_REQUESTED, &offer.address);
            option(OPTION_SERVER, &offer.server);
        }
        option(
            OPTION_PARAMETERS,
            &[
                OPTION_MASK,
                OPTION_ROUTER,
                OPTION_DNS,
                OPTION_LEASE,
                OPTION_T1,
                OPTION_T2,
            ],
        );
        out[at] = OPTION_END;
        at + 1
    }
}

#[cfg(test)]
mod tests;
