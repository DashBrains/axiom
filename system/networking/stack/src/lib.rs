//! The network service's protocol layers (M20–M22, M26; ADR 0024, ADR
//! 0025, ADR 0026, ADR 0030): Ethernet II, ARP, IPv4, ICMP echo, UDP, and
//! TCP for one interface, with the DHCP and DNS clients the service runs over UDP
//! ([`dhcp`], [`dns`]) and the TCP client's connections ([`tcp`]).
//!
//! - **No allocation:** every table is a fixed array, and frames are built
//!   in one transmit buffer inside the [`Stack`].
//! - **Frames are untrusted:** every header is validated before use, and a
//!   frame that fails is dropped and counted by [`DropReason`], never
//!   partly acted on.
//! - **Time** is the caller's: every call that needs it takes `now` in
//!   ticks, and [`Stack::next_deadline`] says when to call
//!   [`Stack::poll`] next.
//! - **The interface** starts unconfigured (DHCP gives it an address) or
//!   configured; [`Stack::configure`] changes it, and forgets the ARP cache
//!   when the address changes. Unconfigured, it answers nothing and accepts
//!   only UDP broadcasts.
//! - **Routing** ([`Config::next_hop`]): a destination on the local network
//!   is sent to directly; any other unicast address goes to the router
//!   DHCP gave (one default route, no table), which must itself be on the
//!   local network. Without one, off-link destinations have no route.
//! - **Scope:** no fragments (they are dropped), no IPv6 or multicast. The only broadcast is the limited
//!   one (`255.255.255.255`), for UDP to a bound port. TCP segments reach
//!   only bound ports (no listener, and no RST for others).

#![cfg_attr(not(test), no_std)]

pub mod arp;
pub mod dhcp;
pub mod dns;
pub mod ethernet;
pub mod icmp;
pub mod ipv4;
pub mod tcp;
pub mod udp;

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
/// UDP data that fits one frame.
pub const MAX_UDP_DATA: usize = MAX_FRAME - ethernet::HEADER - ipv4::HEADER - udp::HEADER;
/// UDP ports bound at once.
pub const UDP_PORTS: usize = 8;
/// TCP ports bound at once (one per connection).
pub const TCP_PORTS: usize = 4;

/// Where frames go: the network device, or a test's capture.
pub trait Link {
    /// Hands one frame to the link; false if it could not take it.
    fn send(&mut self, frame: &[u8]) -> bool;
}

/// The interface's configuration. Unconfigured, the address is
/// `0.0.0.0`, the prefix 0, and there is no router.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Config {
    pub mac: Mac,
    pub address: Ipv4Address,
    /// Network prefix length, 8 to 30.
    pub prefix: u8,
    /// The default router: every destination off the local network goes
    /// to it.
    pub router: Option<Ipv4Address>,
}

/// What configures the interface (DHCP's lease).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Interface {
    pub address: Ipv4Address,
    pub prefix: u8,
    pub router: Option<Ipv4Address>,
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

    /// Where a packet to `to` goes first (RFC 1122 3.3.1): `to` itself if
    /// it is another host on the local network, otherwise the router, if
    /// there is one on the local network. `None` (no route) for our own
    /// address, the network's own and broadcast addresses, addresses
    /// never sent to (`0.0.0.0/8`, loopback, multicast, reserved), and
    /// any address off the local network without a router.
    pub fn next_hop(&self, to: Ipv4Address) -> Option<Ipv4Address> {
        if self.on_link(to) {
            return Some(to);
        }
        let mask = self.mask();
        let local = u32::from_be_bytes(to) & mask == u32::from_be_bytes(self.address) & mask;
        if local || matches!(to[0], 0 | 127 | 224..) {
            return None;
        }
        self.router.filter(|router| self.on_link(*router))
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
    /// A TCP segment for a bound port.
    Segment {
        from: Ipv4Address,
        segment: tcp::Segment<'a>,
    },
    /// A UDP datagram for a bound port.
    Datagram {
        from: Ipv4Address,
        source_port: u16,
        destination_port: u16,
        /// Sent to the limited broadcast address.
        broadcast: bool,
        data: &'a [u8],
    },
}

/// Why a packet could not be sent.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SendError {
    /// The interface has no address.
    NotConfigured,
    /// Not a host address, or off the local network without a router.
    NoRoute,
    /// No answer to ARP (from the host, or from the router).
    Unreachable,
    /// Every ARP entry is being resolved.
    Busy,
    /// The link refused the frame.
    SendFailed,
}

/// How a packet went out.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Sent {
    /// The echo request is on the link.
    Now,
    /// Waiting for ARP; ping again once it resolves (after `poll`).
    AwaitingArp,
}

pub struct Stack {
    config: Config,
    configured: bool,
    ports: [Option<u16>; UDP_PORTS],
    tcp_ports: [Option<u16>; TCP_PORTS],
    arp: arp::Cache,
    counters: Counters,
    ident: u16,
    tx: [u8; MAX_FRAME],
}

impl Stack {
    /// A stack whose interface is configured with `config`.
    pub const fn new(config: Config) -> Self {
        Self {
            config,
            configured: true,
            ports: [None; UDP_PORTS],
            tcp_ports: [None; TCP_PORTS],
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

    /// A stack whose interface has no address yet.
    pub const fn unconfigured(mac: Mac) -> Self {
        let mut stack = Self::new(Config {
            mac,
            address: [0; 4],
            prefix: 0,
            router: None,
        });
        stack.configured = false;
        stack
    }

    pub fn config(&self) -> Config {
        self.config
    }

    /// Sets the interface's MAC (a stack built before the device is known).
    pub fn set_mac(&mut self, mac: Mac) {
        self.config.mac = mac;
    }

    pub fn is_configured(&self) -> bool {
        self.configured
    }

    /// Gives the interface an address, prefix, and router, or takes them
    /// away. The ARP cache is forgotten when the address or prefix
    /// changes.
    pub fn configure(&mut self, interface: Option<Interface>) {
        let Interface {
            address,
            prefix,
            router,
        } = interface.unwrap_or(Interface {
            address: [0; 4],
            prefix: 0,
            router: None,
        });
        if interface.is_some() != self.configured
            || address != self.config.address
            || prefix != self.config.prefix
        {
            self.arp = arp::Cache::new();
        }
        self.configured = interface.is_some();
        self.config.address = address;
        self.config.prefix = prefix;
        self.config.router = router;
    }

    /// Where a packet to `to` goes first ([`Config::next_hop`]); `None`
    /// while unconfigured.
    pub fn next_hop(&self, to: Ipv4Address) -> Option<Ipv4Address> {
        self.configured.then(|| self.config.next_hop(to)).flatten()
    }

    /// Delivers datagrams for UDP `port`. False if it is 0, already bound,
    /// or every slot is taken.
    pub fn bind(&mut self, port: u16) -> bool {
        if port == 0 || self.ports.contains(&Some(port)) {
            return false;
        }
        match self.ports.iter_mut().find(|slot| slot.is_none()) {
            Some(slot) => {
                *slot = Some(port);
                true
            }
            None => false,
        }
    }

    pub fn unbind(&mut self, port: u16) {
        for slot in &mut self.ports {
            if *slot == Some(port) {
                *slot = None;
            }
        }
    }

    /// Delivers segments for TCP `port`, like [`Stack::bind`] for UDP.
    pub fn bind_tcp(&mut self, port: u16) -> bool {
        if port == 0 || self.tcp_ports.contains(&Some(port)) {
            return false;
        }
        match self.tcp_ports.iter_mut().find(|slot| slot.is_none()) {
            Some(slot) => {
                *slot = Some(port);
                true
            }
            None => false,
        }
    }

    pub fn unbind_tcp(&mut self, port: u16) {
        for slot in &mut self.tcp_ports {
            if *slot == Some(port) {
                *slot = None;
            }
        }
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
            // Without an address, ARP is never about us.
            ethernet::TYPE_ARP if !self.configured => Event::Dropped(DropReason::NotForUs),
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
        let to_us = self.configured && packet.destination == self.config.address;
        let broadcast = packet.destination == ipv4::BROADCAST;
        // The limited broadcast reaches only UDP (DHCP).
        if !to_us && !(broadcast && packet.protocol == ipv4::PROTOCOL_UDP) {
            return Event::Dropped(DropReason::NotForUs);
        }
        if packet.fragment {
            return Event::Dropped(DropReason::Fragment);
        }
        if !ipv4::valid_source(packet.source)
            || (self.configured && packet.source == self.config.address)
        {
            return Event::Dropped(DropReason::Malformed);
        }
        match packet.protocol {
            ipv4::PROTOCOL_ICMP => self.icmp_in(frame, &packet, link),
            ipv4::PROTOCOL_UDP => self.udp_in(&packet, broadcast),
            ipv4::PROTOCOL_TCP if to_us => self.tcp_in(&packet),
            _ => Event::Dropped(DropReason::Unsupported),
        }
    }

    fn tcp_in<'a>(&mut self, packet: &ipv4::Packet<'a>) -> Event<'a> {
        let segment = match tcp::parse(packet.source, packet.destination, packet.payload) {
            Ok(segment) => segment,
            Err(reason) => return Event::Dropped(reason),
        };
        // No listener: a segment for no connection is dropped (no RST).
        if !self.tcp_ports.contains(&Some(segment.destination_port)) {
            return Event::Dropped(DropReason::NotForUs);
        }
        Event::Segment {
            from: packet.source,
            segment,
        }
    }

    fn udp_in<'a>(&mut self, packet: &ipv4::Packet<'a>, broadcast: bool) -> Event<'a> {
        let datagram = match udp::parse(packet.source, packet.destination, packet.payload) {
            Ok(datagram) => datagram,
            Err(reason) => return Event::Dropped(reason),
        };
        if !self.ports.contains(&Some(datagram.destination_port)) {
            return Event::Dropped(DropReason::NotForUs);
        }
        Event::Datagram {
            from: packet.source,
            source_port: datagram.source_port,
            destination_port: datagram.destination_port,
            broadcast,
            data: datagram.data,
        }
    }

    fn icmp_in<'a>(
        &mut self,
        frame: &ethernet::Frame<'a>,
        packet: &ipv4::Packet<'a>,
        link: &mut impl Link,
    ) -> Event<'a> {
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
    ) -> Result<Sent, SendError> {
        let mac = match self.resolve(to, now, link)? {
            Some(mac) => mac,
            None => return Ok(Sent::AwaitingArp),
        };
        let echo = icmp::Echo {
            request: true,
            ident,
            seq,
            data: data.get(..MAX_ECHO_DATA).unwrap_or(data),
        };
        if self.send_echo(mac, to, &echo, link) {
            Ok(Sent::Now)
        } else {
            Err(SendError::SendFailed)
        }
    }

    /// Sends a UDP datagram to `to` (resolved like a ping), or to the
    /// limited broadcast address: then from `0.0.0.0` while the interface
    /// has no address.
    pub fn send_udp(
        &mut self,
        to: Ipv4Address,
        datagram: &udp::Datagram<'_>,
        now: Ticks,
        link: &mut impl Link,
    ) -> Result<Sent, SendError> {
        let mac = if to == ipv4::BROADCAST {
            ethernet::BROADCAST
        } else {
            match self.resolve(to, now, link)? {
                Some(mac) => mac,
                None => return Ok(Sent::AwaitingArp),
            }
        };
        let source = self.config.address;
        let Some((header, rest)) = self.tx.split_first_chunk_mut::<{ ethernet::HEADER }>() else {
            return Err(SendError::SendFailed);
        };
        ethernet::write_header(header, mac, self.config.mac, ethernet::TYPE_IPV4);
        let Some((ip, payload)) = rest.split_first_chunk_mut::<{ ipv4::HEADER }>() else {
            return Err(SendError::SendFailed);
        };
        let Some(length) = udp::write(payload, source, to, datagram) else {
            return Err(SendError::SendFailed);
        };
        self.ident = self.ident.wrapping_add(1);
        ipv4::write_header(
            ip,
            &ipv4::Header {
                source,
                destination: to,
                protocol: ipv4::PROTOCOL_UDP,
                ttl: TTL,
                ident: self.ident,
                payload: length,
            },
        );
        if self.transmit(ethernet::HEADER + ipv4::HEADER + length, link) {
            Ok(Sent::Now)
        } else {
            Err(SendError::SendFailed)
        }
    }

    /// Sends `payload` as an IPv4 packet of `protocol` to `to`, resolved
    /// like a ping (a TCP segment, already checksummed).
    pub fn send_ipv4(
        &mut self,
        to: Ipv4Address,
        protocol: u8,
        payload: &[u8],
        now: Ticks,
        link: &mut impl Link,
    ) -> Result<Sent, SendError> {
        let mac = match self.resolve(to, now, link)? {
            Some(mac) => mac,
            None => return Ok(Sent::AwaitingArp),
        };
        let source = self.config.address;
        let length = ethernet::HEADER + ipv4::HEADER + payload.len();
        let Some((header, rest)) = self.tx.split_first_chunk_mut::<{ ethernet::HEADER }>() else {
            return Err(SendError::SendFailed);
        };
        ethernet::write_header(header, mac, self.config.mac, ethernet::TYPE_IPV4);
        let Some((ip, body)) = rest.split_first_chunk_mut::<{ ipv4::HEADER }>() else {
            return Err(SendError::SendFailed);
        };
        let Some(body) = body.get_mut(..payload.len()) else {
            return Err(SendError::SendFailed);
        };
        body.copy_from_slice(payload);
        self.ident = self.ident.wrapping_add(1);
        ipv4::write_header(
            ip,
            &ipv4::Header {
                source,
                destination: to,
                protocol,
                ttl: TTL,
                ident: self.ident,
                payload: payload.len(),
            },
        );
        if self.transmit(length, link) {
            Ok(Sent::Now)
        } else {
            Err(SendError::SendFailed)
        }
    }

    /// The MAC that packets to `to` go to: its own on the local network,
    /// the router's otherwise ([`Config::next_hop`]). `Some` once
    /// resolved, `None` while ARP works on it (a request is sent when this
    /// starts it).
    pub fn resolve(
        &mut self,
        to: Ipv4Address,
        now: Ticks,
        link: &mut impl Link,
    ) -> Result<Option<Mac>, SendError> {
        if !self.configured {
            return Err(SendError::NotConfigured);
        }
        let hop = self.config.next_hop(to).ok_or(SendError::NoRoute)?;
        match self.arp.lookup(hop, now) {
            arp::Lookup::Ready(mac) => Ok(Some(mac)),
            arp::Lookup::Pending { request } => {
                if request {
                    self.send_arp_request(hop, link);
                }
                Ok(None)
            }
            arp::Lookup::Failed => Err(SendError::Unreachable),
            arp::Lookup::Full => Err(SendError::Busy),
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
