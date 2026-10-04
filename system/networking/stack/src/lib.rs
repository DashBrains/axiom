//! The network service's protocol layers (M20, ADR 0024): Ethernet II,
//! ARP, IPv4, and ICMP echo, for one interface with a static address.
//!
//! - **No allocation:** every table is a fixed array, and frames are built
//!   in one transmit buffer inside the [`Stack`].
//! - **Frames are untrusted:** every header is validated before use, and a
//!   frame that fails is dropped and counted by [`DropReason`], never
//!   partly acted on.
//! - **Time** is the caller's: every call that needs it takes `now` in
//!   ticks, and [`Stack::next_deadline`] says when to call
//!   [`Stack::poll`] next.
//! - **Scope:** on-link destinations only (no routing), no fragments (they
//!   are dropped), no IPv6, no broadcast or multicast IPv4.

#![cfg_attr(not(test), no_std)]

pub mod arp;
pub mod ethernet;
pub mod icmp;
pub mod ipv4;

pub use net_protocol::{Counters, DropReason};

pub type Mac = [u8; 6];
pub type Ipv4Address = [u8; 4];
pub type Ticks = u64;

/// The largest frame, without FCS.
pub const MAX_FRAME: usize = 1514;
/// The time to live of every packet sent.
pub const TTL: u8 = 64;
/// Echo data that fits one frame.
pub const MAX_ECHO_DATA: usize = MAX_FRAME - ethernet::HEADER - ipv4::HEADER - icmp::HEADER;

/// Where frames go: the network device, or a test's capture.
pub trait Link {
    /// Hands one frame to the link; false if it could not take it.
    fn send(&mut self, frame: &[u8]) -> bool;
}

/// The interface's static configuration.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Config {
    pub mac: Mac,
    pub address: Ipv4Address,
    /// Network prefix length, 8 to 30.
    pub prefix: u8,
}

impl Config {
    fn mask(&self) -> u32 {
        u32::MAX << (32 - u32::from(self.prefix.clamp(8, 30)))
    }

    /// Whether `address` is another host on the local network: same
    /// network, and neither our address nor the network's or broadcast
    /// address.
    pub fn on_link(&self, address: Ipv4Address) -> bool {
        let mask = self.mask();
        let ours = u32::from_be_bytes(self.address);
        let theirs = u32::from_be_bytes(address);
        theirs & mask == ours & mask
            && theirs != ours
            && theirs & !mask != 0
            && theirs & !mask != !mask
    }
}

/// What a received frame produced.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Event<'a> {
    /// Handled inside the stack (ARP, an echo request answered).
    Handled,
    Dropped(DropReason),
    /// An echo reply for some ping.
    EchoReply {
        from: Ipv4Address,
        ident: u16,
        seq: u16,
        ttl: u8,
        data: &'a [u8],
    },
}

/// Why a ping could not be sent.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PingError {
    /// Not another host on the local network.
    NoRoute,
    /// No answer to ARP.
    Unreachable,
    /// Every ARP entry is being resolved.
    Busy,
    /// The link refused the frame.
    SendFailed,
}

/// How a ping went out.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Sent {
    /// The echo request is on the link.
    Now,
    /// Waiting for ARP; ping again once it resolves (after `poll`).
    AwaitingArp,
}

pub struct Stack {
    config: Config,
    arp: arp::Cache,
    counters: Counters,
    ident: u16,
    tx: [u8; MAX_FRAME],
}

impl Stack {
    pub const fn new(config: Config) -> Self {
        Self {
            config,
            arp: arp::Cache::new(),
            counters: Counters {
                received: 0,
                sent: 0,
                send_failed: 0,
                arp_requests: 0,
                arp_replies: 0,
                echo_answered: 0,
                echo_replies: 0,
                dropped: [0; DropReason::ALL.len()],
            },
            ident: 0,
            tx: [0; MAX_FRAME],
        }
    }

    pub fn config(&self) -> Config {
        self.config
    }

    pub fn counters(&self) -> Counters {
        self.counters
    }

    pub fn arp(&self) -> &arp::Cache {
        &self.arp
    }

    /// When [`Stack::poll`] next has work (an ARP retry).
    pub fn next_deadline(&self) -> Option<Ticks> {
        self.arp.next_deadline()
    }

    /// Sends due ARP retries and fails addresses out of attempts.
    pub fn poll(&mut self, now: Ticks, link: &mut impl Link) {
        for address in self.arp.due(now).into_iter().flatten() {
            self.send_arp_request(address, link);
        }
    }

    /// Handles one received frame.
    pub fn receive<'a>(&mut self, frame: &'a [u8], now: Ticks, link: &mut impl Link) -> Event<'a> {
        self.counters.received = self.counters.received.wrapping_add(1);
        let event = self.dispatch(frame, now, link);
        if let Event::Dropped(reason) = event
            && let Some(count) = self.counters.dropped.get_mut(reason.index())
        {
            *count = count.wrapping_add(1);
        }
        event
    }

    fn dispatch<'a>(&mut self, frame: &'a [u8], now: Ticks, link: &mut impl Link) -> Event<'a> {
        let Some(frame) = ethernet::parse(frame) else {
            return Event::Dropped(DropReason::Truncated);
        };
        if frame.destination != self.config.mac && frame.destination != ethernet::BROADCAST {
            return Event::Dropped(DropReason::NotForUs);
        }
        match frame.ethertype {
            ethernet::TYPE_ARP => self.arp_in(&frame, now, link),
            ethernet::TYPE_IPV4 => self.ipv4_in(&frame, link),
            _ => Event::Dropped(DropReason::Unsupported),
        }
    }

    fn arp_in(
        &mut self,
        frame: &ethernet::Frame<'_>,
        now: Ticks,
        link: &mut impl Link,
    ) -> Event<'static> {
        let packet = match arp::parse(frame.payload) {
            Ok(packet) => packet,
            Err(reason) => return Event::Dropped(reason),
        };
        let sender_valid = !ethernet::is_group(packet.sender_mac)
            && packet.sender_mac != [0; 6]
            && self.config.on_link(packet.sender_ip);
        if !sender_valid {
            return Event::Dropped(DropReason::Malformed);
        }
        if packet.target_ip != self.config.address {
            // RFC 826: refresh what we know, but learn nothing new.
            self.arp
                .learn(packet.sender_ip, packet.sender_mac, now, false);
            return Event::Dropped(DropReason::NotForUs);
        }
        match packet.operation {
            arp::Operation::Request => {
                self.arp
                    .learn(packet.sender_ip, packet.sender_mac, now, true);
                let reply = arp::Packet {
                    operation: arp::Operation::Reply,
                    sender_mac: self.config.mac,
                    sender_ip: self.config.address,
                    target_mac: packet.sender_mac,
                    target_ip: packet.sender_ip,
                };
                if self.send_arp(packet.sender_mac, &reply, link) {
                    self.counters.arp_replies += 1;
                }
                Event::Handled
            }
            arp::Operation::Reply => {
                // Only an answer to a request of ours (or a refresh) counts.
                if packet.target_mac == self.config.mac
                    && self
                        .arp
                        .learn(packet.sender_ip, packet.sender_mac, now, false)
                {
                    Event::Handled
                } else {
                    Event::Dropped(DropReason::NotForUs)
                }
            }
        }
    }

    fn ipv4_in<'a>(&mut self, frame: &ethernet::Frame<'a>, link: &mut impl Link) -> Event<'a> {
        let packet = match ipv4::parse(frame.payload) {
            Ok(packet) => packet,
            Err(reason) => return Event::Dropped(reason),
        };
        if packet.destination != self.config.address {
            return Event::Dropped(DropReason::NotForUs);
        }
        if packet.fragment {
            return Event::Dropped(DropReason::Fragment);
        }
        if !ipv4::valid_source(packet.source) || packet.source == self.config.address {
            return Event::Dropped(DropReason::Malformed);
        }
        if packet.protocol != ipv4::PROTOCOL_ICMP {
            return Event::Dropped(DropReason::Unsupported);
        }
        let echo = match icmp::parse(packet.payload) {
            Ok(echo) => echo,
            Err(reason) => return Event::Dropped(reason),
        };
        if echo.request {
            // Answered on-link, to the frame's sender.
            let reply = icmp::Echo {
                request: false,
                ..echo
            };
            if self.send_echo(frame.source, packet.source, &reply, link) {
                self.counters.echo_answered += 1;
            }
            return Event::Handled;
        }
        self.counters.echo_replies += 1;
        Event::EchoReply {
            from: packet.source,
            ident: echo.ident,
            seq: echo.seq,
            ttl: packet.ttl,
            data: echo.data,
        }
    }

    /// Sends an echo request to `to` once its address is resolved.
    pub fn ping(
        &mut self,
        to: Ipv4Address,
        ident: u16,
        seq: u16,
        data: &[u8],
        now: Ticks,
        link: &mut impl Link,
    ) -> Result<Sent, PingError> {
        if !self.config.on_link(to) {
            return Err(PingError::NoRoute);
        }
        match self.arp.lookup(to, now) {
            arp::Lookup::Ready(mac) => {
                let echo = icmp::Echo {
                    request: true,
                    ident,
                    seq,
                    data: data.get(..MAX_ECHO_DATA).unwrap_or(data),
                };
                if self.send_echo(mac, to, &echo, link) {
                    Ok(Sent::Now)
                } else {
                    Err(PingError::SendFailed)
                }
            }
            arp::Lookup::Pending { request } => {
                if request {
                    self.send_arp_request(to, link);
                }
                Ok(Sent::AwaitingArp)
            }
            arp::Lookup::Failed => Err(PingError::Unreachable),
            arp::Lookup::Full => Err(PingError::Busy),
        }
    }

    fn send_arp_request(&mut self, address: Ipv4Address, link: &mut impl Link) {
        let request = arp::Packet {
            operation: arp::Operation::Request,
            sender_mac: self.config.mac,
            sender_ip: self.config.address,
            target_mac: [0; 6],
            target_ip: address,
        };
        if self.send_arp(ethernet::BROADCAST, &request, link) {
            self.counters.arp_requests += 1;
        }
    }

    fn send_arp(&mut self, destination: Mac, packet: &arp::Packet, link: &mut impl Link) -> bool {
        const LENGTH: usize = ethernet::HEADER + arp::PACKET;
        let Some((header, rest)) = self.tx.split_first_chunk_mut::<{ ethernet::HEADER }>() else {
            return false;
        };
        ethernet::write_header(header, destination, self.config.mac, ethernet::TYPE_ARP);
        let Some(body) = rest.first_chunk_mut::<{ arp::PACKET }>() else {
            return false;
        };
        arp::write(body, packet);
        self.transmit(LENGTH, link)
    }

    fn send_echo(
        &mut self,
        mac: Mac,
        to: Ipv4Address,
        echo: &icmp::Echo<'_>,
        link: &mut impl Link,
    ) -> bool {
        let Some((header, rest)) = self.tx.split_first_chunk_mut::<{ ethernet::HEADER }>() else {
            return false;
        };
        ethernet::write_header(header, mac, self.config.mac, ethernet::TYPE_IPV4);
        let Some((ip, payload)) = rest.split_first_chunk_mut::<{ ipv4::HEADER }>() else {
            return false;
        };
        let Some(length) = icmp::write_echo(payload, echo) else {
            return false;
        };
        self.ident = self.ident.wrapping_add(1);
        ipv4::write_header(
            ip,
            &ipv4::Header {
                source: self.config.address,
                destination: to,
                protocol: ipv4::PROTOCOL_ICMP,
                ttl: TTL,
                ident: self.ident,
                payload: length,
            },
        );
        self.transmit(ethernet::HEADER + ipv4::HEADER + length, link)
    }

    fn transmit(&mut self, length: usize, link: &mut impl Link) -> bool {
        let sent = self.tx.get(..length).is_some_and(|frame| link.send(frame));
        if sent {
            self.counters.sent = self.counters.sent.wrapping_add(1);
        } else {
            self.counters.send_failed = self.counters.send_failed.wrapping_add(1);
        }
        sent
    }
}

#[cfg(test)]
mod tests;
