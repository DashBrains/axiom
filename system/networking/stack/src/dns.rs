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

use crate::wire::Writer;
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
        let end = self.len + dot + label.len();
        // Fails when the name would pass `MAX_NAME` bytes.
        let added = self
            .bytes
            .get_mut(self.len..end)
            .filter(|_| valid)
            .ok_or(Failure::Malformed)?;

        // `dot` is at most the length of `added`.
        let (separator, text) = added.split_at_mut(dot);
        separator.fill(b'.');
        for (slot, byte) in text.iter_mut().zip(label) {
            *slot = byte.to_ascii_lowercase();
        }
        self.len = end;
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

/// Writes a query for `name`'s A record into `out`; returns its length, or
/// `None` if `out` is too small.
pub fn write_query(out: &mut [u8], id: u16, name: &Name) -> Option<usize> {
    let mut writer = Writer::new(out);
    writer.put_u16(id)?;
    // Recursion desired, one question, and no other records.
    writer.put(&[0x01, 0, 0, 1, 0, 0, 0, 0, 0, 0])?;
    for label in name.labels() {
        writer.put(&[u8::try_from(label.len()).ok()?])?;
        writer.put(label)?;
    }
    writer.put(&[0])?;
    writer.put_u16(TYPE_A)?;
    writer.put_u16(CLASS_IN)?;
    Some(writer.position())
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
///
/// # Errors
///
/// The [`Failure`] the module documents for the first check that fails.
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
                let ttl = match i32::try_from(ttl) {
                    Ok(_) => ttl.min(MAX_TTL),
                    Err(_) => 0,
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

/// A name and what it resolved to, for the cache.
#[derive(Clone, Copy, Debug)]
pub struct Record {
    pub name: Name,
    pub answer: Answer,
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
            ttl: u32::try_from((entry.expires - now) / TICKS_PER_SECOND).unwrap_or(u32::MAX),
        })
    }

    pub fn insert(&mut self, record: &Record, now: Ticks) {
        let name = &record.name;
        let answer = record.answer;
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
    message: [u8; MAX_MESSAGE],
    length: usize,
}

impl Outgoing {
    /// The query to send over UDP.
    pub fn bytes(&self) -> &[u8] {
        self.message.get(..self.length).unwrap_or(&[])
    }
}

/// A lookup to start in `slot`.
#[derive(Clone, Copy, Debug)]
pub struct Request {
    pub slot: usize,
    pub name: Name,
    /// Ticks until the lookup gives up.
    pub timeout: Ticks,
}

/// A datagram to one of the queries' ports.
#[derive(Clone, Copy, Debug)]
pub struct Received<'a> {
    pub from: Ipv4Address,
    pub source_port: u16,
    /// The local port it came to.
    pub port: u16,
    pub data: &'a [u8],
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

    fn random_u16(&mut self) -> u16 {
        let [low, high, ..] = self.random().to_le_bytes();
        u16::from_le_bytes([low, high])
    }

    /// A source port in 49152–65535 that no query uses.
    fn free_port(&mut self) -> u16 {
        loop {
            let offset = self.random() % u64::from(u16::MAX - FIRST_PORT + 1);
            let port = FIRST_PORT + u16::try_from(offset).unwrap_or_default();
            if !self.queries.iter().flatten().any(|q| q.port == port) {
                return port;
            }
        }
    }

    /// Starts looking up `request.name` for `request.slot`: answered from
    /// the cache at once, or a query that [`Resolver::due`] will write.
    ///
    /// # Errors
    ///
    /// `ServerFailure` without a server, or for a slot beyond [`QUERIES`].
    pub fn start(&mut self, request: &Request, now: Ticks) -> Result<Option<Outcome>, Failure> {
        if let Some(answer) = self.cache.lookup(&request.name, now) {
            self.counters.cache_hits = self.counters.cache_hits.wrapping_add(1);
            return Ok(Some(Outcome::Answered {
                answer,
                cached: true,
            }));
        }
        if self.server.is_none() {
            return Err(Failure::ServerFailure);
        }

        let port = self.free_port();
        let id = self.random_u16();
        let query = self
            .queries
            .get_mut(request.slot)
            .ok_or(Failure::ServerFailure)?;
        *query = Some(Query {
            name: request.name,
            id,
            port,
            deadline: now + request.timeout,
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
    pub fn due(&self, slot: usize, now: Ticks) -> Option<Outgoing> {
        let server = self.server?;
        let query = self.queries.get(slot).copied().flatten()?;
        // Nothing is sent at or past the deadline: it is about to expire.
        if query.sends >= SENDS || now < query.retry_at || now >= query.deadline {
            return None;
        }

        let mut message = [0u8; MAX_MESSAGE];
        let length = write_query(&mut message, query.id, &query.name)?;
        Some(Outgoing {
            server,
            port: query.port,
            message,
            length,
        })
    }

    pub fn sent(&mut self, slot: usize, now: Ticks) {
        if let Some(Some(query)) = self.queries.get_mut(slot) {
            query.sends += 1;
            query.retry_at = now + RETRY;
            self.counters.queries = self.counters.queries.wrapping_add(1);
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
    pub fn receive(&mut self, datagram: &Received<'_>, now: Ticks) -> Option<(usize, Outcome)> {
        let slot = self
            .queries
            .iter()
            .position(|query| query.is_some_and(|q| q.port == datagram.port))?;
        let query = self.queries.get(slot).copied().flatten()?;
        if Some(datagram.from) != self.server || datagram.source_port != PORT {
            self.count_mismatched();
            return None;
        }

        let outcome = match parse_response(datagram.data, query.id, &query.name) {
            Err(Failure::Mismatched) => {
                self.count_mismatched();
                return None;
            }
            Ok(answer) => {
                self.counters.answers = self.counters.answers.wrapping_add(1);
                self.cache.insert(
                    &Record {
                        name: query.name,
                        answer,
                    },
                    now,
                );
                Outcome::Answered {
                    answer,
                    cached: false,
                }
            }
            Err(failure) => {
                self.count_failure(failure);
                Outcome::Failed(failure)
            }
        };
        if let Some(slot_query) = self.queries.get_mut(slot) {
            *slot_query = None;
        }
        Some((slot, outcome))
    }

    fn count_mismatched(&mut self) {
        self.counters.mismatched = self.counters.mismatched.wrapping_add(1);
    }

    fn count_failure(&mut self, failure: Failure) {
        let counter = match failure {
            Failure::Truncated => &mut self.counters.truncated,
            Failure::Oversized => &mut self.counters.oversized,
            Failure::NotFound => &mut self.counters.not_found,
            Failure::ServerFailure => &mut self.counters.server_failure,
            Failure::NoAddress => &mut self.counters.no_address,
            Failure::Malformed | Failure::Mismatched => &mut self.counters.malformed,
        };
        *counter = counter.wrapping_add(1);
    }

    /// When [`Resolver::due`] or [`Resolver::expired`] next has work.
    pub fn next_deadline(&self) -> Option<Ticks> {
        self.queries
            .iter()
            .flatten()
            .map(|q| {
                if q.sends < SENDS {
                    q.deadline.min(q.retry_at)
                } else {
                    q.deadline
                }
            })
            .min()
    }
}

#[cfg(test)]
mod tests;
