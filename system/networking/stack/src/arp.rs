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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Packet {
    pub operation: Operation,
    pub sender_mac: Mac,
    pub sender_ip: Ipv4Address,
    pub target_mac: Mac,
    pub target_ip: Ipv4Address,
}

pub fn parse(bytes: &[u8]) -> Result<Packet, DropReason> {
    let bytes: &[u8; PACKET] = bytes.first_chunk().ok_or(DropReason::Truncated)?;
    let word = |at: usize| u16::from_be_bytes([bytes[at], bytes[at + 1]]);
    if word(0) != HARDWARE_ETHERNET || word(2) != PROTOCOL_IPV4 || bytes[4] != 6 || bytes[5] != 4 {
        return Err(DropReason::Malformed);
    }
    let operation = match word(6) {
        1 => Operation::Request,
        2 => Operation::Reply,
        _ => return Err(DropReason::Malformed),
    };
    let mac = |at: usize| -> Mac {
        [
            bytes[at],
            bytes[at + 1],
            bytes[at + 2],
            bytes[at + 3],
            bytes[at + 4],
            bytes[at + 5],
        ]
    };
    let ip =
        |at: usize| -> Ipv4Address { [bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]] };
    Ok(Packet {
        operation,
        sender_mac: mac(8),
        sender_ip: ip(14),
        target_mac: mac(18),
        target_ip: ip(24),
    })
}

pub fn write(out: &mut [u8; PACKET], packet: &Packet) {
    out[0..2].copy_from_slice(&HARDWARE_ETHERNET.to_be_bytes());
    out[2..4].copy_from_slice(&PROTOCOL_IPV4.to_be_bytes());
    out[4] = 6;
    out[5] = 4;
    let operation: u16 = match packet.operation {
        Operation::Request => 1,
        Operation::Reply => 2,
    };
    out[6..8].copy_from_slice(&operation.to_be_bytes());
    out[8..14].copy_from_slice(&packet.sender_mac);
    out[14..18].copy_from_slice(&packet.sender_ip);
    out[18..24].copy_from_slice(&packet.target_mac);
    out[24..28].copy_from_slice(&packet.target_ip);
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
        if let Some(index) = self.find(address) {
            let entry = &mut self.entries[index];
            entry.used = now;
            return match entry.state {
                State::Reachable { mac, .. } => Lookup::Ready(mac),
                State::Incomplete { .. } => Lookup::Pending { request: false },
                State::Failed { .. } | State::Free => Lookup::Failed,
            };
        }
        let Some(index) = self.slot() else {
            return Lookup::Full;
        };
        self.entries[index] = Entry {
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

    /// Records that `address` is at `mac`: updates its entry, or creates
    /// one if `create` (a request for our address) and there is room.
    /// Returns whether an entry now holds it.
    pub fn learn(&mut self, address: Ipv4Address, mac: Mac, now: Ticks, create: bool) -> bool {
        self.expire(now);
        let index = match (self.find(address), create) {
            (Some(index), _) => index,
            (None, true) => match self.slot() {
                Some(index) => index,
                None => return false,
            },
            (None, false) => return false,
        };
        self.entries[index] = Entry {
            address,
            state: State::Reachable {
                mac,
                expires: now + REACHABLE_TICKS,
            },
            used: now,
        };
        true
    }

    /// The earliest time [`Cache::due`] has work.
    pub fn next_deadline(&self) -> Option<Ticks> {
        self.entries
            .iter()
            .filter_map(|entry| match entry.state {
                State::Incomplete { retry_at, .. } => Some(retry_at),
                _ => None,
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
