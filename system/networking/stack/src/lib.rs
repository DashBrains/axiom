//! The network service's protocol layers: Ethernet II, ARP, IPv4, ICMP
//! echo, UDP, and TCP for one interface, with the DHCP and DNS clients the
//! service runs over UDP ([`dhcp`], [`dns`]) and the TCP client's
//! connections ([`tcp`]).
//!
//! - **No allocation:** every table is a fixed array, and frames are built
//!   in one transmit buffer inside the [`Stack`].
//! - **Frames are untrusted:** every header is validated before use, and a
//!   frame that fails is dropped and counted by [`DropReason`], never
//!   partly acted on.
//! - **Time** is the caller's: every call that needs it goes through a
//!   [`Session`], made with `now` in ticks, and [`Stack::next_deadline`]
//!   says when to call [`Session::poll`] next.
//! - **The interface** starts unconfigured (DHCP gives it an address) or
//!   configured; [`Stack::configure`] changes it, and forgets the ARP cache
//!   when the address changes. Unconfigured, it answers nothing and accepts
//!   only UDP broadcasts.
//! - **Routing** ([`Config::next_hop`]): a destination on the local network
//!   is sent to directly; any other unicast address goes to the router
//!   DHCP gave (one default route, no table), which must itself be on the
//!   local network. Without one, off-link destinations have no route.
//! - **Scope:** no fragments (they are dropped), no IPv6 or multicast. The
//!   only broadcast is the limited one (`255.255.255.255`), for UDP to a
//!   bound port. TCP segments reach only bound ports (no listener, and no
//!   RST for others).

#![cfg_attr(not(test), no_std)]
#![warn(clippy::indexing_slicing, clippy::string_slice)]

pub mod arp;
pub mod dhcp;
pub mod dns;
pub mod ethernet;
pub mod icmp;
pub mod ipv4;
pub mod tcp;
pub mod udp;
mod wire;

#[cfg(test)]
mod prng;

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
/// Random draws [`Stack::bind_ephemeral_tcp`] makes before it gives up.
pub const PORT_ATTEMPTS: usize = 8;
/// First of the dynamic ports (49152–65535) local ports are drawn from.
const EPHEMERAL_BASE: u16 = 49152;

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

impl core::fmt::Display for SendError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let message = match self {
            Self::NotConfigured => "the interface has no address",
            Self::NoRoute => "no route to the address",
            Self::Unreachable => "no answer to ARP",
            Self::Busy => "every ARP entry is being resolved",
            Self::SendFailed => "the link refused the frame",
        };

        f.write_str(message)
    }
}

impl core::error::Error for SendError {}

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

    /// Binds a TCP port in the dynamic range, drawn with `draw`; `None`
    /// when [`PORT_ATTEMPTS`] draws all collide with ports in use.
    pub fn bind_ephemeral_tcp(&mut self, mut draw: impl FnMut() -> u64) -> Option<u16> {
        for _ in 0..PORT_ATTEMPTS {
            let port = ephemeral_port(draw());
            if self.bind_tcp(port) {
                return Some(port);
            }
        }

        None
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

    /// When [`Session::poll`] next has work (an ARP retry).
    pub fn next_deadline(&self) -> Option<Ticks> {
        self.arp.next_deadline()
    }

    /// The stack working at `now` over `link`, for the calls that receive
    /// or send frames.
    pub fn session<'a, L: Link>(&'a mut self, now: Ticks, link: &'a mut L) -> Session<'a, L> {
        Session {
            stack: self,
            now,
            link,
        }
    }

    fn tcp_in<'a>(&self, packet: &ipv4::Packet<'a>) -> Event<'a> {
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

    fn udp_in<'a>(&self, packet: &ipv4::Packet<'a>) -> Event<'a> {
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
            broadcast: packet.destination == ipv4::BROADCAST,
            data: datagram.data,
        }
    }
}

/// What an IPv4 packet carries.
enum Payload<'a> {
    Udp(&'a udp::Datagram<'a>),
    Echo(&'a icmp::Echo<'a>),
    /// A TCP segment, already checksummed.
    Tcp(&'a [u8]),
}

/// A ping to send.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PingRequest<'a> {
    pub to: Ipv4Address,
    pub ident: u16,
    pub seq: u16,
    /// Cut to [`MAX_ECHO_DATA`].
    pub data: &'a [u8],
}

/// A [`Stack`] working at one moment over one link: what receives and
/// sends frames. Made by [`Stack::session`].
pub struct Session<'a, L: Link> {
    stack: &'a mut Stack,
    now: Ticks,
    link: &'a mut L,
}

impl<L: Link> Session<'_, L> {
    /// Sends due ARP retries and fails addresses out of attempts.
    pub fn poll(&mut self) {
        for address in self.stack.arp.due(self.now).into_iter().flatten() {
            self.send_arp_request(address);
        }
    }

    /// Handles one received frame.
    pub fn receive<'f>(&mut self, frame: &'f [u8]) -> Event<'f> {
        let counters = &mut self.stack.counters;
        counters.received = counters.received.wrapping_add(1);

        let event = self.dispatch(frame);
        if let Event::Dropped(reason) = event
            && let Some(count) = self.stack.counters.dropped.get_mut(reason.index())
        {
            *count = count.wrapping_add(1);
        }
        event
    }

    fn dispatch<'f>(&mut self, frame: &'f [u8]) -> Event<'f> {
        let Some(frame) = ethernet::parse(frame) else {
            return Event::Dropped(DropReason::Truncated);
        };
        let config = self.stack.config;
        if frame.destination != config.mac && frame.destination != ethernet::BROADCAST {
            return Event::Dropped(DropReason::NotForUs);
        }

        match frame.ethertype {
            // Without an address, ARP is never about us.
            ethernet::TYPE_ARP if !self.stack.configured => Event::Dropped(DropReason::NotForUs),
            ethernet::TYPE_ARP => self.arp_in(&frame),
            ethernet::TYPE_IPV4 => self.ipv4_in(&frame),
            _ => Event::Dropped(DropReason::Unsupported),
        }
    }

    fn arp_in(&mut self, frame: &ethernet::Frame<'_>) -> Event<'static> {
        let packet = match arp::parse(frame.payload) {
            Ok(packet) => packet,
            Err(reason) => return Event::Dropped(reason),
        };
        let config = self.stack.config;
        let sender = arp::Neighbor {
            address: packet.sender_ip,
            mac: packet.sender_mac,
        };
        let sender_valid = !ethernet::is_group(sender.mac)
            && sender.mac != [0; 6]
            && config.on_link(sender.address);
        if !sender_valid {
            return Event::Dropped(DropReason::Malformed);
        }
        if packet.target_ip != config.address {
            // RFC 826: refresh what we know, but learn nothing new.
            self.stack.arp.refresh(sender, self.now);
            return Event::Dropped(DropReason::NotForUs);
        }

        match packet.operation {
            arp::Operation::Request => {
                self.stack.arp.learn(sender, self.now);
                let reply = arp::Packet {
                    operation: arp::Operation::Reply,
                    sender_mac: config.mac,
                    sender_ip: config.address,
                    target_mac: sender.mac,
                    target_ip: sender.address,
                };
                if self.send_arp(sender.mac, &reply) {
                    let counters = &mut self.stack.counters;
                    counters.arp_replies = counters.arp_replies.wrapping_add(1);
                }
                Event::Handled
            }
            arp::Operation::Reply => {
                // Only an answer to a request of ours (or a refresh) counts.
                if packet.target_mac == config.mac && self.stack.arp.refresh(sender, self.now) {
                    Event::Handled
                } else {
                    Event::Dropped(DropReason::NotForUs)
                }
            }
        }
    }

    fn ipv4_in<'f>(&mut self, frame: &ethernet::Frame<'f>) -> Event<'f> {
        let packet = match ipv4::parse(frame.payload) {
            Ok(packet) => packet,
            Err(reason) => return Event::Dropped(reason),
        };
        let config = self.stack.config;
        let configured = self.stack.configured;
        let to_us = configured && packet.destination == config.address;
        let broadcast = packet.destination == ipv4::BROADCAST;
        // The limited broadcast reaches only UDP (DHCP).
        if !to_us && !(broadcast && packet.protocol == ipv4::PROTOCOL_UDP) {
            return Event::Dropped(DropReason::NotForUs);
        }
        if packet.fragment {
            return Event::Dropped(DropReason::Fragment);
        }
        if !ipv4::valid_source(packet.source) || (configured && packet.source == config.address) {
            return Event::Dropped(DropReason::Malformed);
        }

        match packet.protocol {
            ipv4::PROTOCOL_ICMP => self.icmp_in(frame, &packet),
            ipv4::PROTOCOL_UDP => self.stack.udp_in(&packet),
            ipv4::PROTOCOL_TCP if to_us => self.stack.tcp_in(&packet),
            _ => Event::Dropped(DropReason::Unsupported),
        }
    }

    fn icmp_in<'f>(&mut self, frame: &ethernet::Frame<'f>, packet: &ipv4::Packet<'f>) -> Event<'f> {
        let echo = match icmp::parse(packet.payload) {
            Ok(echo) => echo,
            Err(reason) => return Event::Dropped(reason),
        };
        let counters = &mut self.stack.counters;
        if !echo.request {
            counters.echo_replies = counters.echo_replies.wrapping_add(1);
            return Event::EchoReply {
                from: packet.source,
                ident: echo.ident,
                seq: echo.seq,
                ttl: packet.ttl,
                data: echo.data,
            };
        }

        // Answered on-link, to the frame's sender.
        let reply = icmp::Echo {
            request: false,
            ..echo
        };
        let to = arp::Neighbor {
            address: packet.source,
            mac: frame.source,
        };
        if self.send_ipv4(to, &Payload::Echo(&reply)).is_ok() {
            let counters = &mut self.stack.counters;
            counters.echo_answered = counters.echo_answered.wrapping_add(1);
        }
        Event::Handled
    }

    /// Sends an echo request to `ping.to` once its address is resolved.
    ///
    /// # Errors
    ///
    /// [`SendError`] when the address cannot be resolved or the frame not
    /// sent.
    pub fn ping(&mut self, ping: &PingRequest<'_>) -> Result<Sent, SendError> {
        let Some(mac) = self.resolve(ping.to)? else {
            return Ok(Sent::AwaitingArp);
        };
        let echo = icmp::Echo {
            request: true,
            ident: ping.ident,
            seq: ping.seq,
            data: ping.data.get(..MAX_ECHO_DATA).unwrap_or(ping.data),
        };
        let to = arp::Neighbor {
            address: ping.to,
            mac,
        };
        self.send_ipv4(to, &Payload::Echo(&echo))
    }

    /// Sends a UDP datagram to `to` (resolved like a ping), or to the
    /// limited broadcast address: then from `0.0.0.0` while the interface
    /// has no address.
    ///
    /// # Errors
    ///
    /// [`SendError`] when the address cannot be resolved or the frame not
    /// sent.
    pub fn send_udp(
        &mut self,
        to: Ipv4Address,
        datagram: &udp::Datagram<'_>,
    ) -> Result<Sent, SendError> {
        let mac = if to == ipv4::BROADCAST {
            ethernet::BROADCAST
        } else {
            let Some(mac) = self.resolve(to)? else {
                return Ok(Sent::AwaitingArp);
            };
            mac
        };
        let to = arp::Neighbor { address: to, mac };
        self.send_ipv4(to, &Payload::Udp(datagram))
    }

    /// Sends `segment`, a checksummed TCP segment, to `to` (resolved like a
    /// ping).
    ///
    /// # Errors
    ///
    /// [`SendError`] when the address cannot be resolved or the frame not
    /// sent.
    pub fn send_tcp(&mut self, to: Ipv4Address, segment: &[u8]) -> Result<Sent, SendError> {
        let Some(mac) = self.resolve(to)? else {
            return Ok(Sent::AwaitingArp);
        };
        let to = arp::Neighbor { address: to, mac };
        self.send_ipv4(to, &Payload::Tcp(segment))
    }

    /// The MAC that packets to `to` go to: its own on the local network,
    /// the router's otherwise ([`Config::next_hop`]). `Some` once
    /// resolved, `None` while ARP works on it (a request is sent when this
    /// starts it).
    ///
    /// # Errors
    ///
    /// [`SendError::NotConfigured`] without an address, `NoRoute` for an
    /// address with no next hop, `Unreachable` once ARP has failed for it,
    /// and `Busy` when every ARP entry is being resolved.
    pub fn resolve(&mut self, to: Ipv4Address) -> Result<Option<Mac>, SendError> {
        if !self.stack.configured {
            return Err(SendError::NotConfigured);
        }
        let hop = self.stack.config.next_hop(to).ok_or(SendError::NoRoute)?;

        match self.stack.arp.lookup(hop, self.now) {
            arp::Lookup::Ready(mac) => Ok(Some(mac)),
            arp::Lookup::Pending { request } => {
                if request {
                    self.send_arp_request(hop);
                }
                Ok(None)
            }
            arp::Lookup::Failed => Err(SendError::Unreachable),
            arp::Lookup::Full => Err(SendError::Busy),
        }
    }

    fn send_arp_request(&mut self, address: Ipv4Address) {
        let config = self.stack.config;
        let request = arp::Packet {
            operation: arp::Operation::Request,
            sender_mac: config.mac,
            sender_ip: config.address,
            target_mac: [0; 6],
            target_ip: address,
        };
        if self.send_arp(ethernet::BROADCAST, &request) {
            let counters = &mut self.stack.counters;
            counters.arp_requests = counters.arp_requests.wrapping_add(1);
        }
    }

    fn send_arp(&mut self, destination: Mac, packet: &arp::Packet) -> bool {
        let header = ethernet::Header {
            destination,
            source: self.stack.config.mac,
            ethertype: ethernet::TYPE_ARP,
        };
        let Some((frame_header, body)) = self
            .stack
            .tx
            .split_first_chunk_mut::<{ ethernet::HEADER }>()
        else {
            return false;
        };
        let Some(length) = arp::write(body, packet) else {
            return false;
        };
        ethernet::write_header(frame_header, &header);

        self.transmit(ethernet::HEADER + length)
    }

    /// Builds an IPv4 packet carrying `payload` in the transmit buffer and
    /// sends it to `to`.
    fn send_ipv4(&mut self, to: arp::Neighbor, payload: &Payload<'_>) -> Result<Sent, SendError> {
        let config = self.stack.config;
        let addresses = ipv4::Addresses {
            source: config.address,
            destination: to.address,
        };
        let Some((frame_header, rest)) = self
            .stack
            .tx
            .split_first_chunk_mut::<{ ethernet::HEADER }>()
        else {
            return Err(SendError::SendFailed);
        };
        let Some((ip_header, body)) = rest.split_first_chunk_mut::<{ ipv4::HEADER }>() else {
            return Err(SendError::SendFailed);
        };

        let (protocol, length) = match payload {
            Payload::Udp(datagram) => (ipv4::PROTOCOL_UDP, udp::write(body, addresses, datagram)),
            Payload::Echo(echo) => (ipv4::PROTOCOL_ICMP, icmp::write_echo(body, echo)),
            Payload::Tcp(segment) => (ipv4::PROTOCOL_TCP, copy_segment(body, segment)),
        };
        let Some(length) = length else {
            return Err(SendError::SendFailed);
        };

        self.stack.ident = self.stack.ident.wrapping_add(1);
        let header = ipv4::Header {
            source: addresses.source,
            destination: addresses.destination,
            protocol,
            ttl: TTL,
            ident: self.stack.ident,
            payload: length,
        };
        if ipv4::write_header(ip_header, &header).is_none() {
            return Err(SendError::SendFailed);
        }
        ethernet::write_header(
            frame_header,
            &ethernet::Header {
                destination: to.mac,
                source: config.mac,
                ethertype: ethernet::TYPE_IPV4,
            },
        );

        if self.transmit(ethernet::HEADER + ipv4::HEADER + length) {
            Ok(Sent::Now)
        } else {
            Err(SendError::SendFailed)
        }
    }

    fn transmit(&mut self, length: usize) -> bool {
        let stack = &mut *self.stack;
        let link = &mut *self.link;
        let sent = stack.tx.get(..length).is_some_and(|frame| link.send(frame));

        let counters = &mut stack.counters;
        if sent {
            counters.sent = counters.sent.wrapping_add(1);
        } else {
            counters.send_failed = counters.send_failed.wrapping_add(1);
        }
        sent
    }
}

/// Copies `segment` to the start of `out`; its length, or `None` if it
/// does not fit.
fn copy_segment(out: &mut [u8], segment: &[u8]) -> Option<usize> {
    out.get_mut(..segment.len())?.copy_from_slice(segment);
    Some(segment.len())
}

/// The dynamic port `draw` picks.
fn ephemeral_port(draw: u64) -> u16 {
    let [low, high, ..] = draw.to_le_bytes();
    let ports = u16::MAX - EPHEMERAL_BASE + 1;

    EPHEMERAL_BASE + u16::from_le_bytes([low, high]) % ports
}

#[cfg(test)]
mod tests;
