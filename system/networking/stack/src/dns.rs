//! A DNS client (RFC 1034, RFC 1035) for IPv4 addresses: queries, strict
//! response parsing, a TTL cache, and a resolver that tracks one query per
//! client. It sends nothing itself: [`Resolver::due`] writes the next query
//! and the caller sends it over UDP to the server's port 53.
//!
//! - **Queries:** one question (type A, class IN), recursion desired, a
//!   random ID, and a random source port in 49152–65535.
//! - **Responses** are checked in order:
//!   - longer than 512 bytes: `Oversized`;
//!   - shorter than a header, not a response, or another opcode:
//!     `Malformed`;
//!   - another ID, or a question other than ours (type, class, name,
//!     compared without case): `Mismatched`, which the resolver ignores
//!     and keeps waiting;
//!   - the truncation flag: `Truncated` (there is no TCP fallback);
//!   - `NXDOMAIN`: `NotFound`; any other error code: `ServerFailure`.
//!
//!   Answers follow CNAME records from the question's name (at most 8)
//!   to the first A record for the final name; none is `NoAddress`.
//! - **Names in responses:** labels of letters, digits, `-`, and `_`; at
//!   most 253 bytes. A compression pointer must point before the start of
//!   the name (or label run) that holds it, so pointers only go backwards,
//!   and no chain of them can loop (a loop is `Malformed`). Every offset
//!   and length is checked against the message.
//! - **The cache:** [`CACHE_ENTRIES`] names, each kept for its TTL (at most
//!   a day; a TTL of 0 is not cached), the least recently used replaced.

use net_protocol::DnsCounters;

use crate::{Ipv4Address, Ticks};

pub const PORT: u16 = 53;
/// The largest response accepted (UDP without EDNS).
pub const MAX_MESSAGE: usize = 512;
pub const MAX_NAME: usize = 253;
pub const CACHE_ENTRIES: usize = 8;
/// Queries in progress at once (one per client of the service).
pub const QUERIES: usize = 6;
/// Ticks between sends of an unanswered query.
pub const RETRY: Ticks = 100;
/// Sends per query, at most.
pub const SENDS: u32 = 3;
/// TTLs longer than a day are taken as a day.
pub const MAX_TTL: u32 = 86_400;
const MAX_CNAMES: usize = 8;
const MAX_ANSWERS: u16 = 32;
const HEADER: usize = 12;
const TYPE_A: u16 = 1;
const TYPE_CNAME: u16 = 5;
const CLASS_IN: u16 = 1;
const FIRST_PORT: u16 = 49152;
const TICKS_PER_SECOND: Ticks = 100;

/// A domain name in its dotted, lowercase form.
#[derive(Clone, Copy)]
pub struct Name {
    bytes: [u8; MAX_NAME],
    len: usize,
}

impl PartialEq for Name {
    fn eq(&self, other: &Self) -> bool {
        self.as_bytes() == other.as_bytes()
    }
}

impl Eq for Name {}

impl core::fmt::Debug for Name {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match core::str::from_utf8(self.as_bytes()) {
            Ok(text) => write!(f, "{text:?}"),
            Err(_) => write!(f, "{:?}", self.as_bytes()),
        }
    }
}

impl Name {
    pub const EMPTY: Self = Self {
        bytes: [0; MAX_NAME],
        len: 0,
    };

    /// A name to look up: labels of 1 to 63 letters, digits, and `-` (not
    /// first or last), separated by dots, at most 253 bytes, no final dot.
    pub fn parse(text: &[u8]) -> Option<Self> {
        let mut name = Self::EMPTY;
        if text.is_empty() {
            return None;
        }
        for label in text.split(|&byte| byte == b'.') {
            let valid = label.first().is_some_and(u8::is_ascii_alphanumeric)
                && label.last().is_some_and(u8::is_ascii_alphanumeric)
                && label
                    .iter()
                    .all(|&byte| byte.is_ascii_alphanumeric() || byte == b'-');
            if !valid {
                return None;
            }
            name.push_label(label).ok()?;
        }
        Some(name)
    }

    pub fn as_bytes(&self) -> &[u8] {
        self.bytes.get(..self.len).unwrap_or(&[])
    }

    /// The labels, as they go on the wire.
    fn labels(&self) -> impl Iterator<Item = &[u8]> {
        self.as_bytes().split(|&byte| byte == b'.')
    }

    fn push_label(&mut self, label: &[u8]) -> Result<(), Failure> {
        let valid = (1..=63).contains(&label.len())
            && label
                .iter()
                .all(|&byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_');
        let dot = usize::from(self.len > 0);
        if !valid || self.len + dot + label.len() > MAX_NAME {
            return Err(Failure::Malformed);
        }
        if dot == 1 {
            self.bytes[self.len] = b'.';
        }
        for (slot, byte) in self.bytes[self.len + dot..].iter_mut().zip(label) {
            *slot = byte.to_ascii_lowercase();
        }
        self.len += dot + label.len();
        Ok(())
    }
}

/// Why a lookup failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Failure {
    /// A response to another query (ignored by the resolver).
    Mismatched,
    Truncated,
    Oversized,
    Malformed,
    NotFound,
    ServerFailure,
    NoAddress,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Answer {
    pub address: Ipv4Address,
    /// Seconds.
    pub ttl: u32,
}

/// Writes a query for `name`'s A record; returns its length.
pub fn write_query(out: &mut [u8; MAX_MESSAGE], id: u16, name: &Name) -> usize {
    out[..HEADER].fill(0);
    out[0..2].copy_from_slice(&id.to_be_bytes());
    // Recursion desired.
    out[2] = 0x01;
    out[5] = 1;
    let mut at = HEADER;
    for label in name.labels() {
        out[at] = label.len() as u8;
        out[at + 1..at + 1 + label.len()].copy_from_slice(label);
        at += 1 + label.len();
    }
    out[at] = 0;
    out[at + 1..at + 3].copy_from_slice(&TYPE_A.to_be_bytes());
    out[at + 3..at + 5].copy_from_slice(&CLASS_IN.to_be_bytes());
    at + 5
}

fn word(bytes: &[u8], at: usize) -> Result<u16, Failure> {
    match bytes.get(at..at + 2) {
        Some(&[high, low]) => Ok(u16::from_be_bytes([high, low])),
        _ => Err(Failure::Malformed),
    }
}

/// Reads the name at `at`; returns it and the offset after it (after the
/// first pointer, if it was compressed).
fn read_name(message: &[u8], at: usize) -> Result<(Name, usize), Failure> {
    let mut name = Name::EMPTY;
    let mut position = at;
    // Where the current run of labels began: a pointer must go before it.
    let mut run_start = at;
    let mut after = None;
    loop {
        let length = *message.get(position).ok_or(Failure::Malformed)?;
        match length & 0xc0 {
            0x00 if length == 0 => {
                return Ok((name, after.unwrap_or(position + 1)));
            }
            0x00 => {
                let label = message
                    .get(position + 1..position + 1 + usize::from(length))
                    .ok_or(Failure::Malformed)?;
                name.push_label(label)?;
                position += 1 + usize::from(length);
            }
            0xc0 => {
                let target = usize::from(word(message, position)? & 0x3fff);
                if target >= run_start {
                    return Err(Failure::Malformed);
                }
                after.get_or_insert(position + 2);
                run_start = target;
                position = target;
            }
            _ => return Err(Failure::Malformed),
        }
    }
}

/// Parses a response to query `id` for `name`.
pub fn parse_response(bytes: &[u8], id: u16, name: &Name) -> Result<Answer, Failure> {
    if bytes.len() > MAX_MESSAGE {
        return Err(Failure::Oversized);
    }
    if bytes.len() < HEADER {
        return Err(Failure::Malformed);
    }
    if word(bytes, 0)? != id {
        return Err(Failure::Mismatched);
    }
    let flags = word(bytes, 2)?;
    let (response, opcode) = (flags & 0x8000 != 0, (flags >> 11) & 0x0f);
    if !response || opcode != 0 || word(bytes, 4)? != 1 {
        return Err(Failure::Malformed);
    }
    let (question, at) = read_name(bytes, HEADER)?;
    if word(bytes, at)? != TYPE_A || word(bytes, at + 2)? != CLASS_IN || question != *name {
        return Err(Failure::Mismatched);
    }
    if flags & 0x0200 != 0 {
        return Err(Failure::Truncated);
    }
    match flags & 0x000f {
        0 => {}
        3 => return Err(Failure::NotFound),
        _ => return Err(Failure::ServerFailure),
    }
    let answers = word(bytes, 6)?;
    if answers > MAX_ANSWERS {
        return Err(Failure::Malformed);
    }
    let mut target = *name;
    let mut aliases = 0;
    let mut found = None;
    let mut at = at + 4;
    for _ in 0..answers {
        let (owner, next) = read_name(bytes, at)?;
        let kind = word(bytes, next)?;
        let class = word(bytes, next + 2)?;
        let ttl = u32::from(word(bytes, next + 4)?) << 16 | u32::from(word(bytes, next + 6)?);
        let length = usize::from(word(bytes, next + 8)?);
        let data_at = next + 10;
        let data = bytes
            .get(data_at..data_at + length)
            .ok_or(Failure::Malformed)?;
        at = data_at + length;
        if class != CLASS_IN || owner != target {
            continue;
        }
        match kind {
            TYPE_CNAME => {
                let (alias, end) = read_name(bytes, data_at)?;
                aliases += 1;
                if aliases > MAX_CNAMES || end != at {
                    return Err(Failure::Malformed);
                }
                target = alias;
            }
            TYPE_A => {
                let address: Ipv4Address = data.try_into().map_err(|_| Failure::Malformed)?;
                // RFC 2181: a TTL with the top bit set means 0.
                let ttl = if ttl > i32::MAX as u32 {
                    0
                } else {
                    ttl.min(MAX_TTL)
                };
                found.get_or_insert(Answer { address, ttl });
            }
            _ => {}
        }
    }
    found.ok_or(Failure::NoAddress)
}

#[derive(Clone, Copy)]
struct CacheEntry {
    name: Name,
    address: Ipv4Address,
    expires: Ticks,
    used: Ticks,
}

pub struct Cache {
    entries: [Option<CacheEntry>; CACHE_ENTRIES],
}

impl Default for Cache {
    fn default() -> Self {
        Self::new()
    }
}

impl Cache {
    pub const fn new() -> Self {
        Self {
            entries: [None; CACHE_ENTRIES],
        }
    }

    /// The cached answer, with the seconds it has left.
    pub fn lookup(&mut self, name: &Name, now: Ticks) -> Option<Answer> {
        for slot in &mut self.entries {
            if slot.is_some_and(|entry| entry.expires <= now) {
                *slot = None;
            }
        }
        let entry = self
            .entries
            .iter_mut()
            .flatten()
            .find(|entry| entry.name == *name)?;
        entry.used = now;
        Some(Answer {
            address: entry.address,
            ttl: ((entry.expires - now) / TICKS_PER_SECOND) as u32,
        })
    }

    pub fn insert(&mut self, name: &Name, answer: Answer, now: Ticks) {
        if answer.ttl == 0 {
            return;
        }
        let entry = CacheEntry {
            name: *name,
            address: answer.address,
            expires: now + Ticks::from(answer.ttl) * TICKS_PER_SECOND,
            used: now,
        };
        let index = self
            .entries
            .iter()
            .position(|slot| slot.is_some_and(|e| e.name == *name || e.expires <= now))
            .or_else(|| self.entries.iter().position(Option::is_none))
            .or_else(|| {
                self.entries
                    .iter()
                    .enumerate()
                    .min_by_key(|(_, slot)| slot.map_or(0, |e| e.used))
                    .map(|(index, _)| index)
            });
        if let Some(slot) = index.and_then(|index| self.entries.get_mut(index)) {
            *slot = Some(entry);
        }
    }
}

#[derive(Clone, Copy)]
struct Query {
    name: Name,
    id: u16,
    port: u16,
    deadline: Ticks,
    retry_at: Ticks,
    sends: u32,
}

/// How a lookup ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    Answered { answer: Answer, cached: bool },
    Failed(Failure),
}

/// A query [`Resolver::due`] wrote.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Outgoing {
    pub server: Ipv4Address,
    pub port: u16,
    pub length: usize,
}

pub struct Resolver {
    server: Option<Ipv4Address>,
    cache: Cache,
    queries: [Option<Query>; QUERIES],
    rng: u64,
    counters: DnsCounters,
}

impl Resolver {
    pub const fn new(seed: u64) -> Self {
        Self {
            server: None,
            cache: Cache::new(),
            queries: [None; QUERIES],
            rng: seed | 1,
            counters: DnsCounters {
                queries: 0,
                answers: 0,
                cache_hits: 0,
                mismatched: 0,
                truncated: 0,
                oversized: 0,
                malformed: 0,
                not_found: 0,
                server_failure: 0,
                no_address: 0,
            },
        }
    }

    pub fn server(&self) -> Option<Ipv4Address> {
        self.server
    }

    /// Changes the seed of IDs and ports (a resolver built before it was
    /// known).
    pub fn reseed(&mut self, seed: u64) {
        self.rng = seed | 1;
    }

    /// Sets the server (from DHCP). A different server empties the cache.
    pub fn set_server(&mut self, server: Option<Ipv4Address>) {
        if server != self.server {
            self.cache = Cache::new();
        }
        self.server = server;
    }

    pub fn counters(&self) -> DnsCounters {
        self.counters
    }

    fn random(&mut self) -> u64 {
        self.rng ^= self.rng << 13;
        self.rng ^= self.rng >> 7;
        self.rng ^= self.rng << 17;
        self.rng
    }

    /// Starts looking `name` up for `slot`: answered from the cache at
    /// once, or a query that [`Resolver::due`] will write. `ServerFailure`
    /// without a server.
    pub fn start(
        &mut self,
        slot: usize,
        name: &Name,
        timeout: Ticks,
        now: Ticks,
    ) -> Result<Option<Outcome>, Failure> {
        if let Some(answer) = self.cache.lookup(name, now) {
            self.counters.cache_hits += 1;
            return Ok(Some(Outcome::Answered {
                answer,
                cached: true,
            }));
        }
        if self.server.is_none() {
            return Err(Failure::ServerFailure);
        }
        let port = loop {
            let port = FIRST_PORT + (self.random() % u64::from(u16::MAX - FIRST_PORT + 1)) as u16;
            if !self.queries.iter().flatten().any(|q| q.port == port) {
                break port;
            }
        };
        let id = self.random() as u16;
        let query = self.queries.get_mut(slot).ok_or(Failure::ServerFailure)?;
        *query = Some(Query {
            name: *name,
            id,
            port,
            deadline: now + timeout,
            retry_at: now,
            sends: 0,
        });
        Ok(None)
    }

    /// The UDP port of `slot`'s query, to bind.
    pub fn port(&self, slot: usize) -> Option<u16> {
        self.queries.get(slot).copied().flatten().map(|q| q.port)
    }

    /// Writes `slot`'s query if it is due to be sent (again). After the
    /// caller sends it, it calls [`Resolver::sent`].
    pub fn due(
        &mut self,
        slot: usize,
        now: Ticks,
        out: &mut [u8; MAX_MESSAGE],
    ) -> Option<Outgoing> {
        let server = self.server?;
        let query = self.queries.get(slot).copied().flatten()?;
        // Nothing is sent at or past the deadline: it is about to expire.
        if query.sends >= SENDS || now < query.retry_at || now >= query.deadline {
            return None;
        }
        Some(Outgoing {
            server,
            port: query.port,
            length: write_query(out, query.id, &query.name),
        })
    }

    pub fn sent(&mut self, slot: usize, now: Ticks) {
        if let Some(Some(query)) = self.queries.get_mut(slot) {
            query.sends += 1;
            query.retry_at = now + RETRY;
            self.counters.queries += 1;
        }
    }

    /// A query past its deadline, which is dropped: the caller answers
    /// `TimedOut` and unbinds its port.
    pub fn expired(&mut self, now: Ticks) -> Option<(usize, u16)> {
        let slot = self
            .queries
            .iter()
            .position(|query| query.is_some_and(|q| q.deadline <= now))?;
        let query = self.queries.get_mut(slot)?.take()?;
        Some((slot, query.port))
    }

    /// Drops `slot`'s query; returns its port.
    pub fn cancel(&mut self, slot: usize) -> Option<u16> {
        self.queries.get_mut(slot)?.take().map(|q| q.port)
    }

    /// Handles a datagram to one of the queries' ports. A response that
    /// does not match (sender, ID, question) is counted and ignored.
    pub fn receive(
        &mut self,
        from: Ipv4Address,
        source_port: u16,
        port: u16,
        bytes: &[u8],
        now: Ticks,
    ) -> Option<(usize, Outcome)> {
        let slot = self
            .queries
            .iter()
            .position(|query| query.is_some_and(|q| q.port == port))?;
        let query = self.queries.get(slot).copied().flatten()?;
        if Some(from) != self.server || source_port != PORT {
            self.counters.mismatched += 1;
            return None;
        }
        let outcome = match parse_response(bytes, query.id, &query.name) {
            Err(Failure::Mismatched) => {
                self.counters.mismatched += 1;
                return None;
            }
            Ok(answer) => {
                self.counters.answers += 1;
                self.cache.insert(&query.name, answer, now);
                Outcome::Answered {
                    answer,
                    cached: false,
                }
            }
            Err(failure) => {
                let counter = match failure {
                    Failure::Truncated => &mut self.counters.truncated,
                    Failure::Oversized => &mut self.counters.oversized,
                    Failure::NotFound => &mut self.counters.not_found,
                    Failure::ServerFailure => &mut self.counters.server_failure,
                    Failure::NoAddress => &mut self.counters.no_address,
                    Failure::Malformed | Failure::Mismatched => &mut self.counters.malformed,
                };
                *counter += 1;
                Outcome::Failed(failure)
            }
        };
        if let Some(slot_query) = self.queries.get_mut(slot) {
            *slot_query = None;
        }
        Some((slot, outcome))
    }

    /// When [`Resolver::due`] or [`Resolver::expired`] next has work.
    pub fn next_deadline(&self) -> Option<Ticks> {
        self.queries
            .iter()
            .flatten()
            .map(|q| match q.sends < SENDS {
                true => q.deadline.min(q.retry_at),
                false => q.deadline,
            })
            .min()
    }
}

#[cfg(test)]
mod tests;
