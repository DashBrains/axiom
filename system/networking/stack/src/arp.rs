//! ARP for IPv4 over Ethernet (RFC 826): packets and a bounded cache.
//!
//! - **Packets:** hardware type 1, protocol 0x0800, lengths 6 and 4,
//!   operation 1 (request) or 2 (reply); anything else is `Malformed`.
//! - **The cache:** [`ENTRIES`] entries, each reachable (with an expiry),
//!   incomplete (requested; retried every [`RETRY_TICKS`], at most
//!   [`ATTEMPTS`] requests), or failed (unanswered, remembered for
//!   [`FAILED_TICKS`] so callers learn of it).
//! - **Coalescing:** a lookup of an address already being requested sends
//!   nothing more; one request series serves every waiter.
//! - **Eviction:** a new entry takes a free slot, or the least recently
//!   used reachable or failed one. Incomplete entries have waiters and are
//!   never evicted, so a cache full of them refuses new lookups (`Full`).
//! - **What is learned:** a request for our address creates or updates its
//!   sender's entry (RFC 826); any other ARP message only updates an entry
//!   that exists, so unsolicited replies cannot fill the cache.

use net_protocol::{ArpState, DropReason};

use crate::wire::{Reader, Writer};
use crate::{Ipv4Address, Mac, Ticks};

pub const PACKET: usize = 28;
pub const ENTRIES: usize = 8;
/// Ticks between requests for an unanswered address.
pub const RETRY_TICKS: Ticks = 50;
/// Requests sent for an address before it is unreachable.
pub const ATTEMPTS: u8 = 3;
/// How long an answer stays valid (60 s).
pub const REACHABLE_TICKS: Ticks = 6000;
/// How long a failed address is remembered (1 s).
pub const FAILED_TICKS: Ticks = 100;

const HARDWARE_ETHERNET: u16 = 1;
const PROTOCOL_IPV4: u16 = 0x0800;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Operation {
    Request,
    Reply,
}

/// A host on the link: where an IPv4 address is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Neighbor {
    pub address: Ipv4Address,
    pub mac: Mac,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Packet {
    pub operation: Operation,
    pub sender_mac: Mac,
    pub sender_ip: Ipv4Address,
    pub target_mac: Mac,
    pub target_ip: Ipv4Address,
}

/// A packet as it is on the wire, before it is checked.
struct Wire {
    hardware: u16,
    protocol: u16,
    lengths: [u8; 2],
    operation: u16,
    sender: Neighbor,
    target: Neighbor,
}

fn read(bytes: &[u8]) -> Option<Wire> {
    let mut reader = Reader::new(bytes);
    Some(Wire {
        hardware: reader.u16()?,
        protocol: reader.u16()?,
        lengths: reader.array()?,
        operation: reader.u16()?,
        sender: Neighbor {
            mac: reader.array()?,
            address: reader.array()?,
        },
        target: Neighbor {
            mac: reader.array()?,
            address: reader.array()?,
        },
    })
}

/// Parses a packet, ignoring any bytes after it (link padding).
///
/// # Errors
///
/// `Truncated` for fewer than [`PACKET`] bytes; `Malformed` for anything
/// but Ethernet and IPv4 addressing with a request or reply operation.
pub fn parse(bytes: &[u8]) -> Result<Packet, DropReason> {
    let wire = read(bytes).ok_or(DropReason::Truncated)?;
    if wire.hardware != HARDWARE_ETHERNET
        || wire.protocol != PROTOCOL_IPV4
        || wire.lengths != [6, 4]
    {
        return Err(DropReason::Malformed);
    }
    let operation = match wire.operation {
        1 => Operation::Request,
        2 => Operation::Reply,
        _ => return Err(DropReason::Malformed),
    };

    Ok(Packet {
        operation,
        sender_mac: wire.sender.mac,
        sender_ip: wire.sender.address,
        target_mac: wire.target.mac,
        target_ip: wire.target.address,
    })
}

/// Writes a packet into `out`; returns its length, or `None` if `out` is
/// too small.
pub fn write(out: &mut [u8], packet: &Packet) -> Option<usize> {
    let operation: u16 = match packet.operation {
        Operation::Request => 1,
        Operation::Reply => 2,
    };

    let mut writer = Writer::new(out);
    writer.put_u16(HARDWARE_ETHERNET)?;
    writer.put_u16(PROTOCOL_IPV4)?;
    writer.put(&[6, 4])?;
    writer.put_u16(operation)?;
    writer.put(&packet.sender_mac)?;
    writer.put(&packet.sender_ip)?;
    writer.put(&packet.target_mac)?;
    writer.put(&packet.target_ip)?;
    Some(writer.position())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State {
    Free,
    Incomplete { attempts: u8, retry_at: Ticks },
    Reachable { mac: Mac, expires: Ticks },
    Failed { expires: Ticks },
}

#[derive(Clone, Copy, Debug)]
struct Entry {
    address: Ipv4Address,
    state: State,
    used: Ticks,
}

impl Entry {
    fn reachable(neighbor: Neighbor, now: Ticks) -> Self {
        Self {
            address: neighbor.address,
            state: State::Reachable {
                mac: neighbor.mac,
                expires: now + REACHABLE_TICKS,
            },
            used: now,
        }
    }
}

const FREE: Entry = Entry {
    address: [0; 4],
    state: State::Free,
    used: 0,
};

/// What a lookup found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Lookup {
    Ready(Mac),
    /// Being resolved. `request` is true when this lookup started it, so
    /// the caller sends the first request.
    Pending {
        request: bool,
    },
    /// Unanswered after every retry.
    Failed,
    /// Every entry is being resolved.
    Full,
}

/// Addresses due for another request, from [`Cache::due`].
pub type Due = [Option<Ipv4Address>; ENTRIES];

pub struct Cache {
    entries: [Entry; ENTRIES],
}

impl Default for Cache {
    fn default() -> Self {
        Self::new()
    }
}

impl Cache {
    pub const fn new() -> Self {
        Self {
            entries: [FREE; ENTRIES],
        }
    }

    /// Frees reachable and failed entries whose time is up.
    fn expire(&mut self, now: Ticks) {
        for entry in &mut self.entries {
            if let State::Reachable { expires, .. } | State::Failed { expires } = entry.state
                && expires <= now
            {
                *entry = FREE;
            }
        }
    }

    fn find(&self, address: Ipv4Address) -> Option<usize> {
        self.entries
            .iter()
            .position(|entry| entry.state != State::Free && entry.address == address)
    }

    /// A slot for a new entry: free, or the least recently used entry
    /// without waiters.
    fn slot(&self) -> Option<usize> {
        if let Some(free) = self.entries.iter().position(|e| e.state == State::Free) {
            return Some(free);
        }
        self.entries
            .iter()
            .enumerate()
            .filter(|(_, entry)| !matches!(entry.state, State::Incomplete { .. }))
            .min_by_key(|(_, entry)| entry.used)
            .map(|(index, _)| index)
    }

    /// Looks `address` up, starting its resolution if it is unknown.
    pub fn lookup(&mut self, address: Ipv4Address, now: Ticks) -> Lookup {
        self.expire(now);
        let known = self
            .find(address)
            .and_then(|index| self.entries.get_mut(index));
        if let Some(entry) = known {
            entry.used = now;
            return match entry.state {
                State::Reachable { mac, .. } => Lookup::Ready(mac),
                State::Incomplete { .. } => Lookup::Pending { request: false },
                State::Failed { .. } | State::Free => Lookup::Failed,
            };
        }

        let Some(entry) = self.slot().and_then(|index| self.entries.get_mut(index)) else {
            return Lookup::Full;
        };
        *entry = Entry {
            address,
            state: State::Incomplete {
                attempts: 1,
                retry_at: now + RETRY_TICKS,
            },
            used: now,
        };
        Lookup::Pending { request: true }
    }

    /// Advances incomplete entries: returns the addresses to request again,
    /// and marks those out of attempts failed.
    pub fn due(&mut self, now: Ticks) -> Due {
        self.expire(now);
        let mut due = [None; ENTRIES];
        for (entry, slot) in self.entries.iter_mut().zip(due.iter_mut()) {
            if let State::Incomplete { attempts, retry_at } = entry.state
                && retry_at <= now
            {
                if attempts >= ATTEMPTS {
                    entry.state = State::Failed {
                        expires: now + FAILED_TICKS,
                    };
                } else {
                    entry.state = State::Incomplete {
                        attempts: attempts + 1,
                        retry_at: now + RETRY_TICKS,
                    };
                    *slot = Some(entry.address);
                }
            }
        }
        due
    }

    /// Records where `neighbor` is, if the cache already has an entry for
    /// it (a reply, or any message not meant for us). Returns whether an
    /// entry now holds it.
    pub fn refresh(&mut self, neighbor: Neighbor, now: Ticks) -> bool {
        self.expire(now);
        let known = self
            .find(neighbor.address)
            .and_then(|index| self.entries.get_mut(index));
        let Some(entry) = known else {
            return false;
        };

        *entry = Entry::reachable(neighbor, now);
        true
    }

    /// Records where `neighbor` is, creating its entry if there is room (a
    /// request for our address). Returns whether an entry now holds it.
    pub fn learn(&mut self, neighbor: Neighbor, now: Ticks) -> bool {
        self.expire(now);
        let index = self.find(neighbor.address).or_else(|| self.slot());
        let Some(entry) = index.and_then(|index| self.entries.get_mut(index)) else {
            return false;
        };

        *entry = Entry::reachable(neighbor, now);
        true
    }

    /// The earliest time [`Cache::due`] has work.
    pub fn next_deadline(&self) -> Option<Ticks> {
        self.entries
            .iter()
            .filter_map(|entry| match entry.state {
                State::Incomplete { retry_at, .. } => Some(retry_at),
                State::Free | State::Reachable { .. } | State::Failed { .. } => None,
            })
            .min()
    }

    /// The live entries, as the status reply lists them.
    pub fn entries(&self, now: Ticks) -> impl Iterator<Item = net_protocol::ArpEntry> + '_ {
        self.entries.iter().filter_map(move |entry| {
            let (state, mac) = match entry.state {
                State::Free => return None,
                State::Reachable { expires, .. } | State::Failed { expires } if expires <= now => {
                    return None;
                }
                State::Reachable { mac, .. } => (ArpState::Reachable, mac),
                State::Incomplete { .. } => (ArpState::Incomplete, [0; 6]),
                State::Failed { .. } => (ArpState::Failed, [0; 6]),
            };
            Some(net_protocol::ArpEntry {
                address: entry.address,
                mac,
                state,
            })
        })
    }
}
