//! `netd`: the network service (M20–M21; ADR 0024, ADR 0025). It holds the
//! kernel's frame handle and runs the protocol layers in user space
//! (`net-stack`: Ethernet, ARP, IPv4, ICMP, UDP, and the DHCP and DNS
//! clients), serving clients over channels (`net-protocol`, version 1).
//!
//! - **Grants:** slot 0 is its end of the connect channel (`READ` and
//!   `WRITE`), slot 1 the `NetDevice` handle (`READ` and `WRITE`, no
//!   `DUPLICATE`: it cannot pass the device on). It has no console and no
//!   directory.
//! - **Address:** from DHCP. The interface starts unconfigured and takes
//!   the lease's address, prefix, router, and DNS server; it loses them
//!   if the lease ends. Until then, pings and lookups are `NotConfigured`.
//!   Destinations off the local network go through the router (M26, ADR
//!   0030).
//! - **Waiting:** one `wait_any` over the device, the connect endpoint, and
//!   every client without a request in progress, with a timeout at the
//!   next deadline (DHCP, an ARP or DNS retry, a request's timeout, or a
//!   probe of a failed device). Up to [`MAX_CLIENTS`] clients are served at
//!   once.
//! - **Requests:** one at a time per client. A ping or a lookup in progress
//!   takes the client out of the wait set until it is answered, so its
//!   further requests wait in its channel. A lookup's query uses its own
//!   UDP port, bound while it is in progress.
//! - **The device:** a `Busy` send is retried a few times, a tick apart,
//!   then counted as failed. A device failure (`Io`) answers every request
//!   in progress with `DeviceFailed`; the device then leaves the wait set
//!   (where it would always be ready) and is probed every [`PROBE_TICKS`],
//!   so a failed device costs no busy loop. Nothing here resets it.
//! - **TCP** (M22, ADR 0026): up to [`MAX_CONNECTIONS`] connections, each
//!   on its own channel (see [`connections`]).
//! - **Memory:** the service's state is a [`Static`], built constant and
//!   filled in place: built by value it would take half the 64 KiB stack,
//!   twice over while copied (there is no heap).
//! - **End:** once the connect endpoint's peer is gone and no client is
//!   connected, it exits with status 0. Started at boot, the kernel keeps
//!   that peer, so it runs until it is stopped.

#![no_std]
#![no_main]

use net_protocol::{
    ArpEntry, CONNECT, ConfigReply, ConnectionEntry, ConnectionsReply, MAX_ARP, MAX_CONNECTIONS,
    MAX_MESSAGE, MAX_PING_DATA, OpenReply, PingReply, Problem, Request, ResolveReply, SeedReply,
    SeedSource, Status, StatusReply, TcpCounters, TcpState, VERSION,
};
use net_stack::dhcp::{self, Change, Destination};
use net_stack::dns::{self, Failure, Name, Outcome, Resolver};
use net_stack::{
    Event, Interface, Link, MAX_FRAME, PingRequest, SendError, Sent, Stack, ipv4, tcp, udp,
};
use user_runtime::abi::channel::{FOREVER, MAX_HANDLES, MAX_WAIT};
use user_runtime::abi::{AxiomError, Handle};
use user_runtime::{Start, Static};

mod connections;

user_runtime::main!(run);

/// Clients served at once: the wait set also holds the device, the
/// connect endpoint, and the connections' channels.
pub const MAX_CLIENTS: usize = MAX_WAIT - 2 - MAX_CONNECTIONS;
/// Ticks between probes of a failed device.
pub const PROBE_TICKS: u64 = 100;
/// Tries for a send the device refuses as `Busy`, a tick apart.
const SEND_ATTEMPTS: u32 = 4;
/// Frames read per wake, at most: the device's receive buffers.
const RECEIVE_BURST: usize = 16;
/// Echo identifiers: this base plus the client's slot.
const IDENT_BASE: u16 = 0x4e00;

// One query slot per client.
const _: () = assert!(dns::QUERIES >= MAX_CLIENTS);

struct Device {
    handle: Handle,
    failed: bool,
    probe_at: u64,
}

impl Device {
    fn fail(&mut self) {
        if !self.failed {
            self.failed = true;
            self.probe_at = user_runtime::ticks() + PROBE_TICKS;
        }
    }
}

impl Link for Device {
    fn send(&mut self, frame: &[u8]) -> bool {
        if self.failed {
            return false;
        }
        for _ in 0..SEND_ATTEMPTS {
            match user_runtime::net_send(self.handle, frame) {
                Ok(()) => return true,
                Err(AxiomError::Busy) => user_runtime::sleep(1),
                Err(_) => {
                    self.fail();
                    return false;
                }
            }
        }
        false
    }
}

/// A ping in progress.
#[derive(Clone, Copy)]
struct Ping {
    to: [u8; 4],
    seq: u16,
    deadline: u64,
    /// When the echo request went out; `None` while waiting for ARP.
    sent_at: Option<u64>,
    data: [u8; MAX_PING_DATA],
    length: usize,
}

#[derive(Clone, Copy)]
struct Client {
    endpoint: Handle,
    ping: Option<Ping>,
    /// A lookup in progress (its query is the resolver's, in this slot).
    resolving: bool,
    /// An `OPEN` waiting for its connection.
    opening: bool,
}

impl Client {
    fn busy(&self) -> bool {
        self.ping.is_some() || self.resolving || self.opening
    }
}

#[derive(Clone, Copy)]
enum Owner {
    Device,
    Entry,
    Client(usize),
    Connection(usize),
}

struct Service {
    stack: Stack,
    device: Device,
    dhcp: dhcp::Client,
    /// The DHCP message being sent, kept until it goes out (it may wait
    /// for ARP when renewing).
    dhcp_unsent: Option<dhcp::Outgoing>,
    resolver: Resolver,
    clients: [Option<Client>; MAX_CLIENTS],
    frame: [u8; MAX_FRAME],
    connections: [connections::Slot; MAX_CONNECTIONS],
    segment: [u8; tcp::MAX_SEGMENT],
    /// TCP counters kept by the service, and those of freed connections.
    tcp_totals: TcpCounters,
    tcp_retired: TcpCounters,
    /// For TCP's initial sequence numbers and ports.
    rng: u64,
    /// Where every generator's seed came from (`SEED`).
    seed_source: SeedSource,
}

const NO_COUNTS: TcpCounters = TcpCounters {
    opened: 0,
    established: 0,
    refused: 0,
    reset: 0,
    timed_out: 0,
    aborted: 0,
    retransmissions: 0,
    segments_in: 0,
    segments_out: 0,
    invalid: 0,
};

impl Service {
    /// Everything but what is known only at start (the device, the MAC,
    /// the seed), which `run` fills in place.
    const EMPTY: Self = Self {
        stack: Stack::unconfigured([0; 6]),
        device: Device {
            handle: Handle::from_raw(0),
            failed: false,
            probe_at: 0,
        },
        dhcp: dhcp::Client::new([0; 6], 1),
        dhcp_unsent: None,
        resolver: Resolver::new(1),
        clients: [None; MAX_CLIENTS],
        frame: [0; MAX_FRAME],
        connections: [connections::Slot::EMPTY, connections::Slot::EMPTY],
        segment: [0; tcp::MAX_SEGMENT],
        tcp_totals: NO_COUNTS,
        tcp_retired: NO_COUNTS,
        rng: 1,
        seed_source: SeedSource::Predictable,
    };
}

static SERVICE: Static<Service> = Static::new(Service::EMPTY);

/// The seed for transaction IDs, ports, and sequence numbers (M24, ADR
/// 0028): from the kernel's entropy source, or, without one, from the MAC
/// and the start time, which an observer can predict.
fn seed(mac: [u8; 6]) -> (u64, SeedSource) {
    let mut random = [0u8; 8];
    if user_runtime::random(&mut random).is_ok() {
        return (u64::from_le_bytes(random), SeedSource::Entropy);
    }
    let mut seed = [0u8; 8];
    seed[..6].copy_from_slice(&mac);
    let seed = u64::from_le_bytes(seed) ^ user_runtime::ticks().wrapping_mul(0x9e37_79b9_7f4a_7c15);
    (seed, SeedSource::Predictable)
}

fn run(start: &Start) -> u64 {
    let (Some(entry), Some(handle)) = (start.handle(0), start.handle(1)) else {
        return 2;
    };
    let Ok(info) = user_runtime::net_info(handle) else {
        return 3;
    };
    let Some(service) = SERVICE.take() else {
        return 4;
    };
    let (seed, source) = seed(info.mac);
    // Filled in place: a new `Service` would not fit on the stack.
    service.seed_source = source;
    service.device.handle = handle;
    service.stack.set_mac(info.mac);
    service.dhcp = dhcp::Client::new(info.mac, seed);
    service.resolver.reseed(seed.rotate_left(17));
    service.rng = seed.rotate_left(41) | 1;
    service.stack.bind(dhcp::CLIENT_PORT);
    let mut entry_open = true;
    loop {
        let now = user_runtime::ticks();
        if service.device.failed && now >= service.device.probe_at {
            service.probe();
        }
        if !service.device.failed {
            service.stack.session(now, &mut service.device).poll();
            let step = service.dhcp.poll(now);
            service.apply(step);
            service.flush_dhcp(now);
            service.send_queries(now);
            service.run_connections(now);
        }
        service.advance(now);
        if !entry_open && service.clients.iter().all(Option::is_none) {
            return 0;
        }
        // The wait set: the device (unless failed), the connect endpoint,
        // and every client without a request in progress.
        let mut set = [Handle::from_raw(0); MAX_WAIT];
        let mut owners = [Owner::Entry; MAX_WAIT];
        let mut size = 0;
        let mut add = |handle: Handle, owner: Owner| {
            set[size] = handle;
            owners[size] = owner;
            size += 1;
        };
        if !service.device.failed {
            add(service.device.handle, Owner::Device);
        }
        if entry_open {
            add(entry, Owner::Entry);
        }
        for (index, client) in service.clients.iter().enumerate() {
            if let Some(client) = client
                && !client.busy()
            {
                add(client.endpoint, Owner::Client(index));
            }
        }
        for (slot, connection) in service.connections.iter().enumerate() {
            if connection.readable() {
                add(connection.channel, Owner::Connection(slot));
            }
        }
        let timeout = match service.next_deadline() {
            Some(deadline) => deadline.saturating_sub(user_runtime::ticks()),
            None => FOREVER,
        };
        if size == 0 {
            // Only deadlines are left (every client waits, and the device
            // failed): sleep until the next.
            user_runtime::sleep(timeout.min(PROBE_TICKS));
            continue;
        }
        let ready = match user_runtime::wait_any(&set[..size], timeout) {
            Ok(ready) => ready,
            Err(AxiomError::TimedOut) => continue,
            Err(_) => return 1,
        };
        match owners[ready] {
            Owner::Device => service.receive_frames(),
            Owner::Entry => {
                if !service.accept(entry) {
                    entry_open = false;
                }
            }
            Owner::Client(index) => service.serve(index),
            Owner::Connection(slot) => service.read_connection(slot, user_runtime::ticks()),
        }
    }
}

impl Service {
    fn next_deadline(&self) -> Option<u64> {
        let pings = self
            .clients
            .iter()
            .flatten()
            .filter_map(|client| client.ping.map(|ping| ping.deadline));
        let others = match self.device.failed {
            true => [Some(self.device.probe_at), None, None],
            false => [
                self.stack.next_deadline(),
                Some(self.dhcp.next_deadline()),
                self.resolver.next_deadline(),
            ],
        };
        let connections = self
            .connections
            .iter()
            .filter_map(connections::Slot::next_deadline)
            .filter(|_| !self.device.failed);
        pings
            .chain(others.into_iter().flatten())
            .chain(connections)
            .min()
    }

    /// Reads waiting frames into the stack, and answers requests whose
    /// replies arrived.
    fn receive_frames(&mut self) {
        for _ in 0..RECEIVE_BURST {
            match user_runtime::net_receive(self.device.handle, &mut self.frame) {
                Ok(Some(length)) => self.handle_frame(length),
                Ok(None) => return,
                Err(_) => {
                    self.device.fail();
                    return;
                }
            }
        }
    }

    /// Handles the frame of `length` bytes in `self.frame`.
    fn handle_frame(&mut self, length: usize) {
        let now = user_runtime::ticks();
        let frame = self.frame.get(..length).unwrap_or(&[]);
        match self.stack.session(now, &mut self.device).receive(frame) {
            Event::EchoReply {
                from,
                ident,
                seq,
                ttl,
                data,
            } => {
                let answered = match_ping(&mut self.clients, from, ident, seq, ttl, data, now);
                if let Some((index, reply)) = answered {
                    self.reply(index, &reply.encode());
                }
            }
            Event::Datagram {
                from,
                source_port,
                destination_port,
                data,
                ..
            } => {
                if destination_port == dhcp::CLIENT_PORT && source_port == dhcp::SERVER_PORT {
                    let step = self.dhcp.receive(data, now);
                    self.apply(step);
                    self.flush_dhcp(now);
                } else if let Some((slot, outcome)) = self.resolver.receive(
                    &dns::Received {
                        from,
                        source_port,
                        port: destination_port,
                        data,
                    },
                    now,
                ) {
                    self.stack.unbind(destination_port);
                    self.finish_lookup(slot, resolve_reply(outcome));
                }
            }
            Event::Segment { from, segment } => {
                // The segment borrows the frame: hand it over here, and
                // move the connection on below.
                let slot = connections::segment_arrives(&mut self.connections, from, &segment, now);
                if let Some(slot) = slot {
                    self.step_connection(slot, now);
                }
            }
            Event::Handled | Event::Dropped(_) => {}
        }
    }

    /// Takes what the DHCP client decided: an address gained or lost, and
    /// a message to send.
    fn apply(&mut self, step: dhcp::Step) {
        match step.change {
            Some(Change::Configured(lease)) => {
                self.stack.configure(Some(Interface {
                    address: lease.address,
                    prefix: lease.prefix,
                    router: lease.router,
                }));
                self.resolver.set_server(lease.dns);
            }
            Some(Change::Deconfigured) => {
                self.stack.configure(None);
                self.resolver.set_server(None);
                for index in 0..MAX_CLIENTS {
                    self.fail_lookup(index, Status::NotConfigured);
                }
                self.end_connections(Status::NotConfigured);
            }
            None => {}
        }
        if let Some(send) = step.send {
            self.dhcp_unsent = Some(send);
        }
    }

    /// Sends the DHCP message waiting to go; it stays while ARP resolves
    /// the server. Any other failure drops it (the client retransmits).
    fn flush_dhcp(&mut self, now: u64) {
        let Some(send) = self.dhcp_unsent else {
            return;
        };
        let to = match send.to {
            Destination::Broadcast => ipv4::BROADCAST,
            Destination::Server(server) => server,
        };
        let datagram = udp::Datagram {
            source_port: dhcp::CLIENT_PORT,
            destination_port: dhcp::SERVER_PORT,
            data: send.bytes(),
        };
        match self
            .stack
            .session(now, &mut self.device)
            .send_udp(to, &datagram)
        {
            Ok(Sent::AwaitingArp) => {}
            _ => self.dhcp_unsent = None,
        }
    }

    /// Sends every DNS query that is due, and answers lookups past their
    /// deadline.
    fn send_queries(&mut self, now: u64) {
        for slot in 0..dns::QUERIES {
            let Some(query) = self.resolver.due(slot, now) else {
                continue;
            };
            let datagram = udp::Datagram {
                source_port: query.port,
                destination_port: dns::PORT,
                data: query.bytes(),
            };
            match self
                .stack
                .session(now, &mut self.device)
                .send_udp(query.server, &datagram)
            {
                Ok(Sent::Now) => self.resolver.sent(slot, now),
                Ok(Sent::AwaitingArp) => {}
                Err(SendError::NotConfigured) => self.fail_lookup(slot, Status::NotConfigured),
                // No route to the server, or no ARP answer for it.
                Err(SendError::NoRoute | SendError::Unreachable) => {
                    self.fail_lookup(slot, Status::ServerFailure)
                }
                // Busy or refused: counted as sent, and retried.
                Err(SendError::Busy | SendError::SendFailed) => self.resolver.sent(slot, now),
            }
        }
        while let Some((slot, port)) = self.resolver.expired(now) {
            self.stack.unbind(port);
            self.finish_lookup(slot, ResolveReply::failed(Status::TimedOut, Problem::None));
        }
    }

    /// Ends `slot`'s lookup, if any, with `status`.
    fn fail_lookup(&mut self, slot: usize, status: Status) {
        if let Some(port) = self.resolver.cancel(slot) {
            self.stack.unbind(port);
            self.finish_lookup(slot, ResolveReply::failed(status, Problem::None));
        }
    }

    fn finish_lookup(&mut self, slot: usize, reply: ResolveReply) {
        let Some(Some(client)) = self.clients.get_mut(slot) else {
            return;
        };
        if client.resolving {
            client.resolving = false;
            self.reply(slot, &reply.encode());
        }
    }

    /// Takes a connect request on the connect endpoint. False once its
    /// peer is gone.
    fn accept(&mut self, entry: Handle) -> bool {
        let mut message = [0u8; MAX_MESSAGE];
        let mut handles = [Handle::from_raw(0); MAX_HANDLES];
        let (length, count) = match user_runtime::receive(entry, &mut message, &mut handles) {
            Ok(received) => received,
            Err(_) => return false,
        };
        let received = handles.get(..count).unwrap_or(&[]);
        let free = self.clients.iter().position(Option::is_none);
        match (message.get(..length), received, free) {
            (Some([VERSION, CONNECT]), &[endpoint], Some(slot)) => {
                self.clients[slot] = Some(Client {
                    endpoint,
                    ping: None,
                    resolving: false,
                    opening: false,
                });
            }
            // Closing it is the refusal: the client sees PeerClosed.
            _ => close_all(received),
        }
        true
    }

    /// Reads and answers (or starts) one request from a client.
    fn serve(&mut self, index: usize) {
        let Some(Some(client)) = self.clients.get(index) else {
            return;
        };
        let mut message = [0u8; MAX_MESSAGE];
        let mut handles = [Handle::from_raw(0); MAX_HANDLES];
        let (length, count) =
            match user_runtime::receive(client.endpoint, &mut message, &mut handles) {
                Ok(received) => received,
                Err(_) => {
                    self.disconnect(index);
                    return;
                }
            };
        let bytes = message.get(..length).unwrap_or(&[]);
        let now = user_runtime::ticks();
        // `OPEN` carries exactly one handle: the connection's channel. No
        // other request carries any.
        if let (Ok(Request::Open { to, port, timeout }), 1) = (Request::decode(bytes), count) {
            if let Some(reply) = self.start_open(index, handles[0], to, port, timeout, now) {
                self.reply(index, &reply.encode());
            }
            return;
        }
        close_all(handles.get(..count).unwrap_or(&[]));
        let request = match Request::decode(bytes) {
            Ok(request) if count == 0 && !matches!(request, Request::Open { .. }) => request,
            decoded => {
                let status = decoded.err().unwrap_or(Status::BadRequest);
                self.reply(
                    index,
                    &net_protocol::refusal(net_protocol::op_of(bytes), status),
                );
                return;
            }
        };
        match request {
            Request::Status => {
                let mut out = [0u8; MAX_MESSAGE];
                let length = self.status().encode(&mut out);
                self.reply(index, out.get(..length).unwrap_or(&[]));
            }
            Request::Config => {
                let reply = self.config(now);
                self.reply(index, &reply.encode());
            }
            Request::Ping {
                to,
                seq,
                timeout,
                data,
            } => {
                let mut ping = Ping {
                    to,
                    seq,
                    deadline: now + u64::from(timeout),
                    sent_at: None,
                    data: [0; MAX_PING_DATA],
                    length: data.len().min(MAX_PING_DATA),
                };
                if let Some(slot) = ping.data.get_mut(..ping.length) {
                    slot.copy_from_slice(data.get(..ping.length).unwrap_or(&[]));
                }
                if let Some(Some(client)) = self.clients.get_mut(index) {
                    client.ping = Some(ping);
                }
                self.try_ping(index, now);
            }
            Request::Resolve { timeout, name } => {
                if let Some(reply) = self.start_lookup(index, name, timeout, now) {
                    self.reply(index, &reply.encode());
                }
            }
            Request::Connections => {
                let mut out = [0u8; MAX_MESSAGE];
                let length = self.connections_reply().encode(&mut out);
                self.reply(index, out.get(..length).unwrap_or(&[]));
            }
            Request::Seed => {
                let reply = SeedReply {
                    source: self.seed_source,
                };
                self.reply(index, &reply.encode());
            }
            // Started above, with its handle, or refused.
            Request::Open { .. } => {}
        }
    }

    /// Starts a lookup; the reply now if it is answered or refused at once.
    fn start_lookup(
        &mut self,
        index: usize,
        name: &[u8],
        timeout: u32,
        now: u64,
    ) -> Option<ResolveReply> {
        let failed = |status| Some(ResolveReply::failed(status, Problem::None));
        let Some(name) = Name::parse(name) else {
            return failed(Status::BadRequest);
        };
        if self.device.failed {
            return failed(Status::DeviceFailed);
        }
        if !self.stack.is_configured() {
            return failed(Status::NotConfigured);
        }
        let request = dns::Request {
            slot: index,
            name,
            timeout: u64::from(timeout),
        };
        match self.resolver.start(&request, now) {
            Ok(Some(outcome)) => Some(resolve_reply(outcome)),
            Ok(None) => {
                let bound = self
                    .resolver
                    .port(index)
                    .is_some_and(|port| self.stack.bind(port));
                if !bound {
                    let _ = self.resolver.cancel(index);
                    return failed(Status::Busy);
                }
                if let Some(Some(client)) = self.clients.get_mut(index) {
                    client.resolving = true;
                }
                // Sent on this pass if the server's address is known.
                self.send_queries(now);
                None
            }
            Err(failure) => Some(resolve_reply(Outcome::Failed(failure))),
        }
    }

    /// Moves a client's ping on: sends it once its address resolves, or
    /// answers it if it cannot be sent.
    fn try_ping(&mut self, index: usize, now: u64) {
        let Some(Some(client)) = self.clients.get_mut(index) else {
            return;
        };
        let Some(ping) = client.ping.as_mut() else {
            return;
        };
        if ping.sent_at.is_some() {
            return;
        }
        let failure = if self.device.failed {
            Some(Status::DeviceFailed)
        } else {
            let data = ping.data.get(..ping.length).unwrap_or(&[]);
            let ident = IDENT_BASE + index as u16;
            let echo = PingRequest {
                to: ping.to,
                ident,
                seq: ping.seq,
                data,
            };
            match self.stack.session(now, &mut self.device).ping(&echo) {
                Ok(Sent::Now) => {
                    ping.sent_at = Some(now);
                    None
                }
                Ok(Sent::AwaitingArp) => None,
                Err(SendError::NotConfigured) => Some(Status::NotConfigured),
                Err(SendError::NoRoute) => Some(Status::NoRoute),
                Err(SendError::Unreachable) => Some(Status::Unreachable),
                Err(SendError::Busy) => Some(Status::Busy),
                Err(SendError::SendFailed) if self.device.failed => Some(Status::DeviceFailed),
                Err(SendError::SendFailed) => Some(Status::Busy),
            }
        };
        if let Some(status) = failure {
            let seq = ping.seq;
            client.ping = None;
            self.reply(index, &PingReply::failed(status, seq).encode());
        }
    }

    /// Time and device state move every request on: timeouts, a failed
    /// device, addresses resolved or failed.
    fn advance(&mut self, now: u64) {
        if self.device.failed {
            self.end_connections(Status::DeviceFailed);
        }
        for index in 0..MAX_CLIENTS {
            if self.device.failed {
                self.fail_lookup(index, Status::DeviceFailed);
            }
            let Some(Some(client)) = self.clients.get_mut(index) else {
                continue;
            };
            let Some(ping) = client.ping else {
                continue;
            };
            let status = if self.device.failed {
                Some(Status::DeviceFailed)
            } else if now >= ping.deadline {
                Some(Status::TimedOut)
            } else {
                None
            };
            match status {
                Some(status) => {
                    client.ping = None;
                    self.reply(index, &PingReply::failed(status, ping.seq).encode());
                }
                None => self.try_ping(index, now),
            }
        }
    }

    /// Checks whether a failed device works again (after a reset by the
    /// kernel); a frame read meanwhile is handled.
    fn probe(&mut self) {
        match user_runtime::net_receive(self.device.handle, &mut self.frame) {
            Ok(received) => {
                self.device.failed = false;
                if let Some(length) = received {
                    self.handle_frame(length);
                }
            }
            Err(_) => self.device.probe_at = user_runtime::ticks() + PROBE_TICKS,
        }
    }

    fn status(&self) -> StatusReply {
        let config = self.stack.config();
        let mut arp: [Option<ArpEntry>; MAX_ARP] = [None; MAX_ARP];
        for (slot, entry) in arp
            .iter_mut()
            .zip(self.stack.arp().entries(user_runtime::ticks()))
        {
            *slot = Some(entry);
        }
        StatusReply {
            mac: config.mac,
            address: config.address,
            prefix: config.prefix,
            device_ok: !self.device.failed,
            counters: self.stack.counters(),
            arp,
        }
    }

    fn config(&self, now: u64) -> ConfigReply {
        let lease = self.dhcp.lease();
        let none = [0u8; 4];
        ConfigReply {
            state: self.dhcp.state(),
            address: self.stack.config().address,
            prefix: self.stack.config().prefix,
            router: lease.and_then(|lease| lease.router).unwrap_or(none),
            dns: self.resolver.server().unwrap_or(none),
            server: lease.map_or(none, |lease| lease.server),
            lease: lease.map_or(0, |lease| lease.seconds),
            remaining: self.dhcp.remaining(now),
            dhcp: self.dhcp.counters(),
            dns_counters: self.resolver.counters(),
        }
    }

    /// Sends a reply; a client that is gone or not reading is
    /// disconnected, so it stalls no one else.
    fn reply(&mut self, index: usize, bytes: &[u8]) {
        let Some(Some(client)) = self.clients.get(index) else {
            return;
        };
        if user_runtime::send(client.endpoint, bytes, &[]).is_err() {
            self.disconnect(index);
        }
    }

    /// Closes a client's channel and cancels its request.
    fn disconnect(&mut self, index: usize) {
        if let Some(slot) = self.clients.get_mut(index)
            && let Some(client) = slot.take()
        {
            let _ = user_runtime::close(client.endpoint);
            if let Some(port) = self.resolver.cancel(index) {
                self.stack.unbind(port);
            }
            self.cancel_opens(index);
        }
    }
}

/// The client whose ping an echo reply answers, and its reply.
fn match_ping(
    clients: &mut [Option<Client>; MAX_CLIENTS],
    from: [u8; 4],
    ident: u16,
    seq: u16,
    ttl: u8,
    data: &[u8],
    now: u64,
) -> Option<(usize, PingReply)> {
    let index = usize::from(ident.checked_sub(IDENT_BASE)?);
    let client = clients.get_mut(index)?.as_mut()?;
    let ping = client.ping?;
    let sent_at = ping.sent_at?;
    if ping.to != from || ping.seq != seq {
        return None;
    }
    client.ping = None;
    Some((
        index,
        PingReply {
            status: Status::Ok,
            seq,
            ttl,
            rtt: u32::try_from(now.saturating_sub(sent_at)).unwrap_or(u32::MAX),
            length: u16::try_from(data.len()).unwrap_or(u16::MAX),
            matched: ping.data.get(..ping.length) == Some(data),
        },
    ))
}

fn resolve_reply(outcome: Outcome) -> ResolveReply {
    match outcome {
        Outcome::Answered { answer, cached } => ResolveReply {
            status: Status::Ok,
            address: answer.address,
            ttl: answer.ttl,
            cached,
            problem: Problem::None,
        },
        Outcome::Failed(failure) => {
            let (status, problem) = match failure {
                Failure::NotFound => (Status::NotFound, Problem::None),
                Failure::ServerFailure => (Status::ServerFailure, Problem::None),
                Failure::NoAddress => (Status::NoAddress, Problem::None),
                Failure::Truncated => (Status::BadResponse, Problem::Truncated),
                Failure::Oversized => (Status::BadResponse, Problem::Oversized),
                Failure::Malformed | Failure::Mismatched => {
                    (Status::BadResponse, Problem::Malformed)
                }
            };
            ResolveReply::failed(status, problem)
        }
    }
}

fn close_all(handles: &[Handle]) {
    for &handle in handles {
        let _ = user_runtime::close(handle);
    }
}
