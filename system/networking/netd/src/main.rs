//! `netd`: the user-space network service and its channel protocol peers.
//!
//! - **Grants:** slot 0 is its end of the connect channel (`READ` and
//!   `WRITE`), slot 1 the `NetDevice` handle (`READ` and `WRITE`, no
//!   `DUPLICATE`: it cannot pass the device on). It has no console and no
//!   directory.
//! - **Address:** from DHCP. The interface starts unconfigured and takes
//!   the lease's address, prefix, router, and DNS server; it loses them
//!   if the lease ends. Until then, pings and lookups are `NotConfigured`.
//!   Destinations off the local network go through the router.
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
//! - **TCP:** up to [`MAX_CONNECTIONS`] connections, each on its own
//!   channel (see [`connections`]).
//! - **Memory:** the service's state is a [`Static`], built constant and
//!   filled in place. Built by value, also for a `Box`, it would take half
//!   the 64 KiB stack, twice over while copied. The service never allocates,
//!   so it cannot run out of memory.
//! - **End:** once the connect endpoint's peer is gone and no client is
//!   connected, it exits with status 0. Started at boot, the kernel keeps
//!   that peer, so it runs until it is stopped.

#![no_std]
#![no_main]
#![warn(clippy::indexing_slicing, clippy::string_slice)]

use net_protocol::{
    ArpEntry, ClientRoom, ConfigReply, MAX_ARP, MAX_CONNECTIONS, MAX_MESSAGE, MAX_PING_DATA,
    OpenReply, PingReply, Problem, Reply, Request, RequestHeader, ResolveReply, SeedReply,
    SeedSource, Status, StatusReply, TcpCounters, VERSION,
};
use net_stack::dhcp::{self, Change, Destination};
use net_stack::dns::{self, Failure, Name, Outcome, Resolver};
use net_stack::{
    Event, Interface, Link, MAX_FRAME, PingRequest, SendError, Sent, Stack, ipv4, tcp, udp,
};
use user_runtime::abi::channel::{FOREVER, MAX_HANDLES, MAX_WAIT};
use user_runtime::abi::{AxiomError, Handle, ObjectKind, Rights};
use user_runtime::{
    MessageTransfer, OwnedHandle, Received, Start, Static, accept_service, channel_receive,
    channel_send,
};

use connections::{Connections, SlotId, Xorshift};

mod connections;

user_runtime::main!(run);

/// Clients served at once: the wait set also holds the device, the
/// connect endpoint, and the connections' channels.
const MAX_CLIENTS: usize = MAX_WAIT - 2 - MAX_CONNECTIONS;
/// Ticks between probes of a failed device.
const PROBE_TICKS: u64 = 100;
/// Tries for a send the device refuses as `Busy`, a tick apart.
const SEND_ATTEMPTS: u32 = 4;
/// Frames read per wake, at most: the device's receive buffers.
const RECEIVE_BURST: usize = 16;
/// Largest response to a control request on this protocol.
const MAX_REPLY: usize = {
    let mut sizes: &[usize] = &[
        PingReply::MAX_SIZE,
        ResolveReply::MAX_SIZE,
        OpenReply::MAX_SIZE,
        StatusReply::MAX_SIZE,
        ConfigReply::MAX_SIZE,
        net_protocol::ConnectionsReply::MAX_SIZE,
        SeedReply::MAX_SIZE,
    ];
    let mut maximum = 0;
    while let Some((&size, remaining)) = sizes.split_first() {
        if size > maximum {
            maximum = size;
        }
        sizes = remaining;
    }
    maximum
};
/// Echo identifiers: this base plus the client's slot.
const IDENT_BASE: u16 = 0x4e00;

// One query slot per client.
const _: () = assert!(dns::QUERIES >= MAX_CLIENTS);
// Every client's slot fits an echo identifier.
const _: () = assert!(MAX_CLIENTS < 0x100);
// The wait set has room for every source: the device, the connect endpoint,
// the clients, and the connections.
const _: () = assert!(2 + MAX_CLIENTS + MAX_CONNECTIONS <= MAX_WAIT);

/// Whether the device works; a failed one is probed from `probe_at` on.
#[derive(Clone, Copy)]
enum Health {
    Working,
    Failed { probe_at: u64 },
}

struct Device {
    handle: Handle,
    health: Health,
}

impl Device {
    fn is_failed(&self) -> bool {
        matches!(self.health, Health::Failed { .. })
    }

    fn fail(&mut self) {
        if !self.is_failed() {
            self.health = Health::Failed {
                probe_at: user_runtime::ticks() + PROBE_TICKS,
            };
        }
    }
}

impl Link for Device {
    fn send(&mut self, frame: &[u8]) -> bool {
        if self.is_failed() {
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

/// The request a client waits on; a client with one is not read again until
/// it is answered.
#[derive(Clone, Copy)]
#[expect(
    clippy::large_enum_variant,
    reason = "clients live in a fixed array in a static, and the service never allocates"
)]
enum Activity {
    Idle,
    Pinging(Ping),
    /// A lookup in progress (its query is the resolver's, in the client's
    /// slot).
    Resolving,
    /// An `OPEN` waiting for its connection.
    Opening,
}

struct Client {
    endpoint: OwnedHandle,
    header: Option<RequestHeader>,
    activity: Activity,
}

impl Client {
    fn is_busy(&self) -> bool {
        !matches!(self.activity, Activity::Idle)
    }
}

/// What a wait on the wait set can be ready for.
#[derive(Clone, Copy)]
enum Owner {
    Device,
    Entry,
    Client(usize),
    Connection(SlotId),
}

/// The handles one `wait_any` waits on, and what each is for.
struct WaitSet {
    handles: [Handle; MAX_WAIT],
    owners: [Owner; MAX_WAIT],
    length: usize,
}

impl WaitSet {
    fn new() -> Self {
        Self {
            handles: [Handle::from_raw(0); MAX_WAIT],
            owners: [Owner::Entry; MAX_WAIT],
            length: 0,
        }
    }

    /// Adds a source. The sources never exceed [`MAX_WAIT`] (asserted
    /// above), so none is dropped.
    fn push(&mut self, handle: Handle, owner: Owner) {
        let (Some(handle_slot), Some(owner_slot)) = (
            self.handles.get_mut(self.length),
            self.owners.get_mut(self.length),
        ) else {
            return;
        };

        *handle_slot = handle;
        *owner_slot = owner;
        self.length += 1;
    }

    fn is_empty(&self) -> bool {
        self.length == 0
    }

    fn handles(&self) -> &[Handle] {
        self.handles.get(..self.length).unwrap_or(&[])
    }

    /// What the source at `index` in [`WaitSet::handles`] is for.
    fn owner(&self, index: usize) -> Option<Owner> {
        if index >= self.length {
            return None;
        }

        self.owners.get(index).copied()
    }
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
    connections: Connections,
    segment: [u8; tcp::MAX_SEGMENT],
    /// TCP counters kept by the service, and those of freed connections.
    tcp_totals: TcpCounters,
    tcp_retired: TcpCounters,
    /// For TCP's initial sequence numbers and ports.
    rng: Xorshift,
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
            health: Health::Working,
        },
        dhcp: dhcp::Client::new([0; 6], 1),
        dhcp_unsent: None,
        resolver: Resolver::new(1),
        clients: [const { None }; MAX_CLIENTS],
        frame: [0; MAX_FRAME],
        connections: Connections::EMPTY,
        segment: [0; tcp::MAX_SEGMENT],
        tcp_totals: NO_COUNTS,
        tcp_retired: NO_COUNTS,
        rng: Xorshift::new(1),
        seed_source: SeedSource::Predictable,
    };
}

static SERVICE: Static<Service> = Static::new(Service::EMPTY);

/// A message from a client, taken at tick `now`: its bytes and the handles
/// it carried.
struct Message<'a> {
    bytes: &'a [u8],
    handles: &'a mut [Option<Received>],
    now: u64,
}

/// A `RESOLVE` from client `client`, taken at tick `now`.
struct LookupRequest<'a> {
    client: usize,
    name: &'a [u8],
    timeout: u16,
    now: u64,
}

/// An echo reply taken off the wire.
struct Echo<'a> {
    from: [u8; 4],
    ident: u16,
    seq: u16,
    ttl: u8,
    data: &'a [u8],
}

/// The seed for transaction IDs, ports, and sequence numbers: from the
/// kernel's entropy source, or, without one, from the MAC and the start
/// time, which an observer can predict.
fn seed(mac: [u8; 6]) -> (u64, SeedSource) {
    let mut random = [0u8; 8];
    if user_runtime::random(&mut random).is_ok() {
        return (u64::from_le_bytes(random), SeedSource::Entropy);
    }

    let [a, b, c, d, e, f] = mac;
    let from_mac = u64::from_le_bytes([a, b, c, d, e, f, 0, 0]);
    let seed = from_mac ^ user_runtime::ticks().wrapping_mul(0x9e37_79b9_7f4a_7c15);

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

    service.initialize(handle, info.mac);

    service.main_loop(OwnedHandle::adopt(entry))
}

impl Service {
    /// Fills the service in place: a new `Service` would not fit on the
    /// stack.
    fn initialize(&mut self, handle: Handle, mac: [u8; 6]) {
        let (seed, source) = seed(mac);

        self.seed_source = source;
        self.device.handle = handle;
        self.stack.set_mac(mac);
        self.dhcp = dhcp::Client::new(mac, seed);
        self.resolver.reseed(seed.rotate_left(17));
        self.rng = Xorshift::new(seed.rotate_left(41));
        self.stack.bind(dhcp::CLIENT_PORT);
    }

    /// Serves until the connect endpoint's peer is gone and no client is
    /// left; returns the exit status.
    fn main_loop(&mut self, entry: OwnedHandle) -> u64 {
        let mut entry = Some(entry);

        loop {
            self.work(user_runtime::ticks());
            if entry.is_none() && self.clients.iter().all(Option::is_none) {
                return 0;
            }

            let wait = self.wait_set(entry.as_ref());
            let timeout = match self.next_deadline() {
                Some(deadline) => deadline.saturating_sub(user_runtime::ticks()),
                None => FOREVER,
            };
            if wait.is_empty() {
                // Only deadlines are left (every client waits, and the
                // device failed): sleep until the next.
                user_runtime::sleep(timeout.min(PROBE_TICKS));
                continue;
            }

            let ready = match user_runtime::wait_any(wait.handles(), timeout) {
                Ok(ready) => ready,
                Err(AxiomError::TimedOut) => continue,
                Err(_) => return 1,
            };
            let Some(owner) = wait.owner(ready) else {
                return 1;
            };

            match owner {
                Owner::Device => self.receive_frames(),
                Owner::Entry => {
                    if let Some(handle) = entry.as_ref()
                        && !self.accept(handle)
                    {
                        entry = None;
                    }
                }
                Owner::Client(index) => self.serve(index),
                Owner::Connection(id) => self.read_connection(id, user_runtime::ticks()),
            }
        }
    }

    /// Moves everything that depends on time on: the device probe, ARP,
    /// DHCP, lookups, connections, and pings.
    fn work(&mut self, now: u64) {
        if let Health::Failed { probe_at } = self.device.health
            && now >= probe_at
        {
            self.probe();
        }

        if !self.device.is_failed() {
            self.stack.session(now, &mut self.device).poll();
            let step = self.dhcp.poll(now);
            self.apply(step);
            self.flush_dhcp(now);
            self.send_queries(now);
            self.run_connections(now);
        }

        self.advance(now);
    }

    /// The wait set: the device (unless failed), the connect endpoint (until
    /// its peer is gone), and every client without a request in progress.
    fn wait_set(&self, entry: Option<&OwnedHandle>) -> WaitSet {
        let mut wait = WaitSet::new();

        if !self.device.is_failed() {
            wait.push(self.device.handle, Owner::Device);
        }
        if let Some(handle) = entry.and_then(|endpoint| endpoint.as_handle().ok()) {
            wait.push(handle, Owner::Entry);
        }

        for (index, client) in self.clients.iter().enumerate() {
            if let Some(client) = client
                && !client.is_busy()
                && let Ok(handle) = client.endpoint.as_handle()
            {
                wait.push(handle, Owner::Client(index));
            }
        }

        for id in Connections::ids() {
            let connection = &self.connections[id];
            if connection.readable()
                && let Some(handle) = connection
                    .channel
                    .as_ref()
                    .and_then(|owner| owner.as_handle().ok())
            {
                wait.push(handle, Owner::Connection(id));
            }
        }

        wait
    }

    fn next_deadline(&self) -> Option<u64> {
        let pings = self.clients.iter().flatten().filter_map(|client| {
            let Activity::Pinging(ping) = client.activity else {
                return None;
            };

            Some(ping.deadline)
        });
        let others = match self.device.health {
            Health::Failed { probe_at } => [Some(probe_at), None, None],
            Health::Working => [
                self.stack.next_deadline(),
                Some(self.dhcp.next_deadline()),
                self.resolver.next_deadline(),
            ],
        };
        let connections = self
            .connections
            .iter()
            .filter_map(connections::Slot::next_deadline)
            .filter(|_| !self.device.is_failed());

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
                let echo = Echo {
                    from,
                    ident,
                    seq,
                    ttl,
                    data,
                };
                if let Some((index, reply)) = match_ping(&mut self.clients, &echo, now) {
                    self.reply(index, &reply);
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
                    return;
                }

                let received = dns::Received {
                    from,
                    source_port,
                    port: destination_port,
                    data,
                };
                if let Some((slot, outcome)) = self.resolver.receive(&received, now) {
                    self.stack.unbind(destination_port);
                    self.finish_lookup(slot, resolve_reply(outcome));
                }
            }
            Event::Segment { from, segment } => {
                // The segment borrows the frame: hand it over here, and
                // move the connection on below.
                let arrival = connections::Arrival { from, segment, now };
                if let Some(id) = self.connections.segment_arrives(&arrival) {
                    self.step_connection(id, now);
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
        let sent = self
            .stack
            .session(now, &mut self.device)
            .send_udp(to, &datagram);

        match sent {
            Ok(Sent::AwaitingArp) => {}
            Ok(Sent::Now) | Err(_) => self.dhcp_unsent = None,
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
            let sent = self
                .stack
                .session(now, &mut self.device)
                .send_udp(query.server, &datagram);

            match sent {
                Ok(Sent::Now) => self.resolver.sent(slot, now),
                Ok(Sent::AwaitingArp) => {}
                Err(SendError::NotConfigured) => self.fail_lookup(slot, Status::NotConfigured),
                // No route to the server, or no ARP answer for it.
                Err(SendError::NoRoute | SendError::Unreachable) => {
                    self.fail_lookup(slot, Status::ServerFailure);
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

    /// Answers the lookup of client `slot`, if it is still waiting.
    fn finish_lookup(&mut self, slot: usize, reply: ResolveReply) {
        let Some(Some(client)) = self.clients.get_mut(slot) else {
            return;
        };
        if !matches!(client.activity, Activity::Resolving) {
            return;
        }

        client.activity = Activity::Idle;
        self.reply(slot, &reply);
    }

    /// Takes a connect request on the connect endpoint. False once its
    /// peer is gone.
    fn accept(&mut self, entry: &OwnedHandle) -> bool {
        let slot = self.clients.iter_mut().find(|slot| slot.is_none());
        let room = if slot.is_some() {
            ClientRoom::Available
        } else {
            ClientRoom::Full
        };
        match accept_service(entry, VERSION, (MAX_REPLY, room)) {
            Ok(Some((endpoint, _))) => {
                if let Some(slot) = slot {
                    *slot = Some(Client {
                        endpoint,
                        header: None,
                        activity: Activity::Idle,
                    });
                }
                true
            }
            Ok(None) | Err(AxiomError::Busy) => true,
            Err(_) => false,
        }
    }

    /// Reads and answers (or starts) one request from a client.
    fn serve(&mut self, index: usize) {
        let Some(Some(client)) = self.clients.get(index) else {
            return;
        };

        let mut bytes = [0u8; MAX_MESSAGE];
        let mut handles = [const { None }; MAX_HANDLES];
        let received = match channel_receive(&client.endpoint, &mut bytes, &mut handles) {
            Ok(message) => message,
            Err(AxiomError::Busy) => return,
            Err(_) => {
                self.disconnect(index);
                return;
            }
        };

        let message = Message {
            bytes: bytes.get(..received.bytes).unwrap_or(&[]),
            handles: handles.get_mut(..received.handles).unwrap_or(&mut []),
            now: user_runtime::ticks(),
        };
        self.answer(index, message);
    }

    /// Answers a client's message, or starts its request.
    fn answer(&mut self, index: usize, message: Message<'_>) {
        let Ok((header, body)) = RequestHeader::read(message.bytes) else {
            self.disconnect(index);
            return;
        };

        let request = Request::decode_body(header, body, message.handles.len());
        let Some(Some(client)) = self.clients.get_mut(index) else {
            return;
        };
        let request = match request {
            Ok(request) => request,
            Err(error) => {
                let status = if error == net_protocol::Error::UnknownTag {
                    Status::Unsupported
                } else {
                    Status::BadRequest
                };
                if channel_send(&client.endpoint, &header.reply_bytes(status as u8), &mut [])
                    .is_err()
                {
                    self.disconnect(index);
                }
                return;
            }
        };
        client.header = Some(header);

        match request {
            Request::Status => self.reply(index, &self.status()),
            Request::Config => self.reply(index, &self.config(message.now)),
            Request::Ping {
                to,
                seq,
                timeout,
                data,
            } => {
                let length = data.len().min(MAX_PING_DATA);
                let mut ping = Ping {
                    to,
                    seq,
                    deadline: message.now + u64::from(timeout),
                    sent_at: None,
                    data: [0; MAX_PING_DATA],
                    length,
                };
                if let (Some(copy), Some(source)) =
                    (ping.data.get_mut(..length), data.get(..length))
                {
                    copy.copy_from_slice(source);
                }

                if let Some(Some(client)) = self.clients.get_mut(index) {
                    client.activity = Activity::Pinging(ping);
                }
                self.try_ping(index, message.now);
            }
            Request::Resolve { timeout, name } => {
                let lookup = LookupRequest {
                    client: index,
                    name,
                    timeout,
                    now: message.now,
                };
                if let Some(reply) = self.start_lookup(&lookup) {
                    self.reply(index, &reply);
                }
            }
            Request::Connections => self.reply(index, &self.connections_reply()),
            Request::Seed => self.reply(
                index,
                &SeedReply {
                    source: self.seed_source,
                },
            ),
            Request::Open { to, port, timeout } => {
                let [slot] = message.handles else {
                    return;
                };
                let Some(received) = slot.take().filter(|received| self.is_stream(received)) else {
                    self.reply(index, &OpenReply::failed(Status::BadRequest));
                    return;
                };
                let open = connections::OpenRequest {
                    client: index,
                    channel: received.handle,
                    to,
                    port,
                    timeout,
                    now: message.now,
                };
                if let Some(reply) = self.start_open(open) {
                    self.reply(index, &reply);
                }
            }
        }
    }

    /// Whether an `OPEN` can use `received` as its stream: a channel both
    /// sides can use, with room for every stream message, that is not the
    /// far end of a client's control channel.
    fn is_stream(&self, received: &Received) -> bool {
        let needed = Rights::READ | Rights::WRITE;
        if received.kind() != Some(ObjectKind::Channel)
            || !received
                .rights()
                .is_some_and(|rights| rights.contains(needed))
        {
            return false;
        }
        let Ok(info) = received.handle.info() else {
            return false;
        };
        if (info.max_bytes as usize) < MAX_MESSAGE || info.peer_has_no_reader {
            return false;
        }

        // An end that carries no handles cannot have sent an OPEN.
        info.max_handles == 0 || !self.is_control_end(&received.handle)
    }

    /// Whether `end` is the far end of a client's control channel. As a
    /// stream it would keep that client here, and two clients whose ends
    /// are each other's streams would never end.
    fn is_control_end(&self, end: &OwnedHandle) -> bool {
        self.clients.iter().flatten().any(|client| {
            // The kernel refuses a message that carries its own destination
            // before it looks at the rights. It always refuses the copy of
            // a reader, so this never sends anything.
            let probe = MessageTransfer::Copy(&client.endpoint, Rights::READ);
            channel_send(end, &[], &mut [probe]) == Err(AxiomError::InvalidArgument)
        })
    }

    /// Starts a lookup; the reply now if it is answered or refused at once.
    fn start_lookup(&mut self, lookup: &LookupRequest<'_>) -> Option<ResolveReply> {
        let failed = |status| Some(ResolveReply::failed(status, Problem::None));

        let Some(name) = Name::parse(lookup.name) else {
            return failed(Status::BadRequest);
        };
        if self.device.is_failed() {
            return failed(Status::DeviceFailed);
        }
        if !self.stack.is_configured() {
            return failed(Status::NotConfigured);
        }

        let request = dns::Request {
            slot: lookup.client,
            name,
            timeout: u64::from(lookup.timeout),
        };
        match self.resolver.start(&request, lookup.now) {
            Err(failure) => return Some(resolve_reply(Outcome::Failed(failure))),
            Ok(Some(outcome)) => return Some(resolve_reply(outcome)),
            Ok(None) => {}
        }

        let bound = self
            .resolver
            .port(lookup.client)
            .is_some_and(|port| self.stack.bind(port));
        if !bound {
            self.resolver.cancel(lookup.client);
            return failed(Status::Busy);
        }

        if let Some(Some(client)) = self.clients.get_mut(lookup.client) {
            client.activity = Activity::Resolving;
        }
        // Sent on this pass if the server's address is known.
        self.send_queries(lookup.now);

        None
    }

    /// Moves a client's ping on: sends it once its address resolves, or
    /// answers it if it cannot be sent.
    fn try_ping(&mut self, index: usize, now: u64) {
        let Some(Some(client)) = self.clients.get_mut(index) else {
            return;
        };
        let Activity::Pinging(ping) = &mut client.activity else {
            return;
        };
        if ping.sent_at.is_some() {
            return;
        }

        let failure = if self.device.is_failed() {
            Some(Status::DeviceFailed)
        } else {
            let echo = PingRequest {
                to: ping.to,
                ident: echo_ident(index),
                seq: ping.seq,
                data: ping.data.get(..ping.length).unwrap_or(&[]),
            };
            let sent = self.stack.session(now, &mut self.device).ping(&echo);

            match sent {
                Ok(Sent::Now) => {
                    ping.sent_at = Some(now);
                    None
                }
                Ok(Sent::AwaitingArp) => None,
                Err(error) => Some(ping_status(error, &self.device)),
            }
        };
        let Some(status) = failure else {
            return;
        };

        let seq = ping.seq;
        client.activity = Activity::Idle;
        self.reply(index, &PingReply::failed(status, seq));
    }

    /// Time and device state move every request on: timeouts, a failed
    /// device, addresses resolved or failed.
    fn advance(&mut self, now: u64) {
        if self.device.is_failed() {
            self.end_connections(Status::DeviceFailed);
        }

        for index in 0..MAX_CLIENTS {
            if self.device.is_failed() {
                self.fail_lookup(index, Status::DeviceFailed);
            }
            self.advance_ping(index, now);
        }
    }

    /// Answers client `index`'s ping if it timed out or the device failed;
    /// otherwise moves it on.
    fn advance_ping(&mut self, index: usize, now: u64) {
        let Some(Some(client)) = self.clients.get_mut(index) else {
            return;
        };
        let Activity::Pinging(ping) = client.activity else {
            return;
        };

        let failure = if self.device.is_failed() {
            Some(Status::DeviceFailed)
        } else if now >= ping.deadline {
            Some(Status::TimedOut)
        } else {
            None
        };
        let Some(status) = failure else {
            self.try_ping(index, now);
            return;
        };

        client.activity = Activity::Idle;
        self.reply(index, &PingReply::failed(status, ping.seq));
    }

    /// Checks whether a failed device works again (after a reset by the
    /// kernel); a frame read meanwhile is handled.
    fn probe(&mut self) {
        match user_runtime::net_receive(self.device.handle, &mut self.frame) {
            Ok(received) => {
                self.device.health = Health::Working;
                if let Some(length) = received {
                    self.handle_frame(length);
                }
            }
            Err(_) => {
                self.device.health = Health::Failed {
                    probe_at: user_runtime::ticks() + PROBE_TICKS,
                };
            }
        }
    }

    fn status(&self) -> StatusReply {
        let config = self.stack.config();
        let mut arp: [Option<ArpEntry>; MAX_ARP] = [None; MAX_ARP];
        let entries = self.stack.arp().entries(user_runtime::ticks());
        for (slot, entry) in arp.iter_mut().zip(entries) {
            *slot = Some(entry);
        }

        StatusReply {
            mac: config.mac,
            address: config.address,
            prefix: config.prefix,
            device_ok: !self.device.is_failed(),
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
    fn reply<R: Reply>(&mut self, index: usize, reply: &R) {
        let Some(Some(client)) = self.clients.get_mut(index) else {
            return;
        };
        let Some(header) = client.header.take() else {
            return;
        };
        let mut out = [0; MAX_MESSAGE];
        // An unencodable reply is a service bug. Close rather than send a partial reply.
        let bytes = reply
            .encode_for(header, &mut out)
            .ok()
            .and_then(|length| out.get(..length));
        let sent =
            bytes.is_some_and(|bytes| channel_send(&client.endpoint, bytes, &mut []).is_ok());
        if !sent {
            self.disconnect(index);
        }
    }

    /// Closes a client's channel, cancels its request, and aborts its
    /// connections. All of it is done before the slot can be given to
    /// another client.
    fn disconnect(&mut self, index: usize) {
        let Some(slot) = self.clients.get_mut(index) else {
            return;
        };
        if slot.take().is_none() {
            return;
        }
        if let Some(port) = self.resolver.cancel(index) {
            self.stack.unbind(port);
        }
        self.abort_owned(index);
    }
}

/// The echo identifier of client `index`'s pings.
fn echo_ident(index: usize) -> u16 {
    let offset = u16::try_from(index).unwrap_or(u16::MAX);

    IDENT_BASE.saturating_add(offset)
}

/// Why a ping could not be sent.
fn ping_status(error: SendError, device: &Device) -> Status {
    match error {
        SendError::NotConfigured => Status::NotConfigured,
        SendError::NoRoute => Status::NoRoute,
        SendError::Unreachable => Status::Unreachable,
        SendError::Busy => Status::Busy,
        SendError::SendFailed if device.is_failed() => Status::DeviceFailed,
        SendError::SendFailed => Status::Busy,
    }
}

/// The client whose ping an echo reply answers, and its reply.
fn match_ping(
    clients: &mut [Option<Client>; MAX_CLIENTS],
    echo: &Echo<'_>,
    now: u64,
) -> Option<(usize, PingReply)> {
    let index = usize::from(echo.ident.checked_sub(IDENT_BASE)?);
    let client = clients.get_mut(index)?.as_mut()?;
    let Activity::Pinging(ping) = client.activity else {
        return None;
    };
    let sent_at = ping.sent_at?;
    if ping.to != echo.from || ping.seq != echo.seq {
        return None;
    }

    client.activity = Activity::Idle;
    let reply = PingReply {
        status: Status::Ok,
        seq: echo.seq,
        ttl: echo.ttl,
        rtt: u32::try_from(now.saturating_sub(sent_at)).unwrap_or(u32::MAX),
        length: u16::try_from(echo.data.len()).unwrap_or(u16::MAX),
        matched: ping.data.get(..ping.length) == Some(echo.data),
    };

    Some((index, reply))
}

fn resolve_reply(outcome: Outcome) -> ResolveReply {
    let failure = match outcome {
        Outcome::Answered { answer, cached } => {
            return ResolveReply {
                status: Status::Ok,
                address: answer.address,
                ttl: answer.ttl,
                cached,
                problem: Problem::None,
            };
        }
        Outcome::Failed(failure) => failure,
    };

    let (status, problem) = match failure {
        Failure::NotFound => (Status::NotFound, Problem::None),
        Failure::ServerFailure => (Status::ServerFailure, Problem::None),
        Failure::NoAddress => (Status::NoAddress, Problem::None),
        Failure::Truncated => (Status::BadResponse, Problem::Truncated),
        Failure::Oversized => (Status::BadResponse, Problem::Oversized),
        Failure::Malformed | Failure::Mismatched => (Status::BadResponse, Problem::Malformed),
    };

    ResolveReply::failed(status, problem)
}

/// Drops a result whose failure nothing can act on: a send to a peer that
/// may be gone, a RST for a connection that is ending anyway.
#[expect(
    clippy::let_underscore_must_use,
    reason = "the single, deliberate discard of a failure no caller can act on"
)]
fn ignore_failure<T, E>(result: Result<T, E>) {
    let _ = result;
}
