//! TCP connections: each one carried on its own channel
//! (`net_protocol::stream`), its TCP state machine in `net-stack`.
//!
//! - **Opening:** `OPEN` brings the service's end of the connection's
//!   channel. The service waits for ARP, then sends the SYN; the client's
//!   `OPEN` is answered once the connection is established, or fails
//!   (`Refused`, `TimedOut`, `Unreachable`, ...), by the request's
//!   deadline at the latest. A failed open closes the channel.
//! - **Data:** received bytes go to the channel while its queue has room;
//!   when it is full they stay in the receive buffer, so TCP's window
//!   closes, and delivery is retried every tick. The client's data is read
//!   only while the send buffer has room for a full message.
//! - **Ending:** once the peer has closed and everything was delivered, a
//!   `CLOSE Ok`, our FIN, and the channel closed. The `CLOSE` waits for
//!   room in the client's queue, so the client always gets it (except when
//!   the device fails or the address is lost). A reset, a timeout, a
//!   failed device, or a lost address sends `CLOSE` with why. A client
//!   that closes its end aborts the connection (a RST). The slot is freed
//!   when TCP reaches `CLOSED` (after `TIME-WAIT`).

use core::ops::{Index, IndexMut};

use net_protocol::{
    ConnectionEntry, ConnectionsReply, MAX_CONNECTIONS, MAX_MESSAGE, OpenReply, Status, TcpState,
    stream,
};
use net_stack::{SendError, Sent, Stack, tcp};
use user_runtime::abi::channel::MAX_HANDLES;
use user_runtime::abi::{AxiomError, Handle};

use super::{Activity, Service, close_all, ignore_failure};

/// First port of the range local ports are drawn from.
const EPHEMERAL_BASE: u16 = 49152;
/// Ports in that range.
const EPHEMERAL_PORTS: u16 = 16384;
/// Random ports tried before an open gives up as `Busy`.
const PORT_ATTEMPTS: usize = 8;
/// Segments sent for one connection per pass, at most.
const SEGMENTS_PER_PASS: usize = 8;

// A free connection slot must imply a free stack port, so that only a
// collision with a port in use can make a draw fail.
const _: () = assert!(MAX_CONNECTIONS <= net_stack::TCP_PORTS);

/// A xorshift64 generator for initial sequence numbers and local ports.
pub(super) struct Xorshift(u64);

impl Xorshift {
    /// A generator from `seed` (its low bit is forced on: zero is a fixed
    /// point).
    pub(super) const fn new(seed: u64) -> Self {
        Self(seed | 1)
    }

    fn draw(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;

        self.0
    }

    /// The low 32 bits of a draw.
    fn draw_u32(&mut self) -> u32 {
        let [a, b, c, d, ..] = self.draw().to_le_bytes();

        u32::from_le_bytes([a, b, c, d])
    }
}

/// The phase of a connection, from the open to the end.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    /// Waiting for ARP before the SYN.
    Resolving,
    /// SYN sent; the client's `OPEN` is not answered yet.
    Connecting,
    /// Data flows.
    Open,
    /// The channel is closed; TCP finishes on its own.
    Ending,
}

pub(super) struct Slot {
    active: bool,
    tcp: tcp::Connection,
    pub(super) channel: Handle,
    /// The client whose `OPEN` made the connection.
    owner: usize,
    phase: Phase,
    deadline: u64,
    remote: [u8; 4],
    port: u16,
    local_port: u16,
    /// The client sent `SHUTDOWN`.
    shut: bool,
    /// Data waits for room in the client's queue.
    blocked: bool,
}

impl Slot {
    const EMPTY: Self = Self {
        active: false,
        tcp: tcp::Connection::new(),
        channel: Handle::from_raw(0),
        owner: 0,
        phase: Phase::Ending,
        deadline: 0,
        remote: [0; 4],
        port: 0,
        local_port: 0,
        shut: false,
        blocked: false,
    };

    /// Takes the slot for the connection `open` asks for, on `local_port`.
    fn begin(&mut self, open: &OpenRequest, local_port: u16) {
        self.active = true;
        self.channel = open.channel;
        self.owner = open.client;
        self.phase = Phase::Resolving;
        self.deadline = open.now + u64::from(open.timeout);
        self.remote = open.to;
        self.port = open.port;
        self.local_port = local_port;
        self.shut = false;
        self.blocked = false;
    }

    /// Whether the service waits for the client's data on the channel.
    pub(super) fn readable(&self) -> bool {
        self.active
            && self.phase == Phase::Open
            && !self.shut
            && self.tcp.send_space() >= stream::MAX_DATA
    }

    pub(super) fn next_deadline(&self) -> Option<u64> {
        if !self.active {
            return None;
        }

        let phase = match self.phase {
            Phase::Resolving | Phase::Connecting => Some(self.deadline),
            Phase::Open | Phase::Ending => None,
        };
        // A blocked delivery is retried each tick.
        let blocked = self.blocked.then(|| user_runtime::ticks() + 1);

        [phase, blocked, self.tcp.next_deadline()]
            .into_iter()
            .flatten()
            .min()
    }
}

/// A connection slot that exists: its index is below [`MAX_CONNECTIONS`]
/// by construction, so [`Connections`] can be indexed with it.
#[derive(Clone, Copy)]
pub(super) struct SlotId(usize);

/// The connection slots.
pub(super) struct Connections([Slot; MAX_CONNECTIONS]);

impl Connections {
    #[expect(
        clippy::large_stack_arrays,
        reason = "a constant that initializes the service's static; it is never built on the stack"
    )]
    pub(super) const EMPTY: Self = Self([Slot::EMPTY; MAX_CONNECTIONS]);

    /// Every slot.
    pub(super) fn ids() -> impl Iterator<Item = SlotId> {
        (0..MAX_CONNECTIONS).map(SlotId)
    }

    pub(super) fn iter(&self) -> core::slice::Iter<'_, Slot> {
        self.0.iter()
    }

    /// A slot no connection uses.
    fn free_slot(&self) -> Option<SlotId> {
        self.0.iter().position(|slot| !slot.active).map(SlotId)
    }

    /// Gives a segment to its connection; returns which, to move it on.
    pub(super) fn segment_arrives(&mut self, arrival: &Arrival<'_>) -> Option<SlotId> {
        for (index, slot) in self.0.iter_mut().enumerate() {
            if slot.active && slot.tcp.matches(arrival.from, &arrival.segment) {
                slot.tcp.receive(&arrival.segment, arrival.now);

                return Some(SlotId(index));
            }
        }

        None
    }
}

impl Index<SlotId> for Connections {
    type Output = Slot;

    #[expect(
        clippy::indexing_slicing,
        reason = "a SlotId is below MAX_CONNECTIONS by construction"
    )]
    fn index(&self, id: SlotId) -> &Slot {
        &self.0[id.0]
    }
}

impl IndexMut<SlotId> for Connections {
    #[expect(
        clippy::indexing_slicing,
        reason = "a SlotId is below MAX_CONNECTIONS by construction"
    )]
    fn index_mut(&mut self, id: SlotId) -> &mut Slot {
        &mut self.0[id.0]
    }
}

/// A segment taken off the wire at tick `now`.
pub(super) struct Arrival<'a> {
    pub(super) from: [u8; 4],
    pub(super) segment: tcp::Segment<'a>,
    pub(super) now: u64,
}

/// An `OPEN` from client `client`, taken at tick `now`, with `channel` as
/// the connection's channel.
pub(super) struct OpenRequest {
    pub(super) client: usize,
    pub(super) channel: Handle,
    pub(super) to: [u8; 4],
    pub(super) port: u16,
    pub(super) timeout: u32,
    pub(super) now: u64,
}

fn state_code(state: tcp::State) -> TcpState {
    match state {
        tcp::State::Closed => TcpState::Closed,
        tcp::State::SynSent => TcpState::SynSent,
        tcp::State::Established => TcpState::Established,
        tcp::State::FinWait1 => TcpState::FinWait1,
        tcp::State::FinWait2 => TcpState::FinWait2,
        tcp::State::Closing => TcpState::Closing,
        tcp::State::TimeWait => TcpState::TimeWait,
        tcp::State::CloseWait => TcpState::CloseWait,
        tcp::State::LastAck => TcpState::LastAck,
    }
}

fn tcp_status(error: tcp::Error) -> Status {
    match error {
        tcp::Error::Refused => Status::Refused,
        tcp::Error::Reset => Status::Reset,
        tcp::Error::TimedOut => Status::TimedOut,
    }
}

/// Binds a random local port in the ephemeral range; `None` when
/// [`PORT_ATTEMPTS`] draws all collide with ports in use.
fn bind_local_port(rng: &mut Xorshift, stack: &mut Stack) -> Option<u16> {
    for _ in 0..PORT_ATTEMPTS {
        let draw = rng.draw() % u64::from(EPHEMERAL_PORTS);
        let port = EPHEMERAL_BASE + u16::try_from(draw).ok()?;
        if stack.bind_tcp(port) {
            return Some(port);
        }
    }

    None
}

impl Service {
    /// Starts an `OPEN`; the reply now if it fails at once.
    pub(super) fn start_open(&mut self, open: &OpenRequest) -> Option<OpenReply> {
        let refuse = |status| {
            user_runtime::close_quietly(open.channel);
            Some(OpenReply::failed(status))
        };

        if self.device.is_failed() {
            return refuse(Status::DeviceFailed);
        }
        if !self.stack.is_configured() {
            return refuse(Status::NotConfigured);
        }
        if self.stack.next_hop(open.to).is_none() {
            return refuse(Status::NoRoute);
        }

        let Some(id) = self.connections.free_slot() else {
            return refuse(Status::Busy);
        };
        let Some(local_port) = bind_local_port(&mut self.rng, &mut self.stack) else {
            return refuse(Status::Busy);
        };

        self.connections[id].begin(open, local_port);
        self.tcp_totals.opened = self.tcp_totals.opened.wrapping_add(1);
        if let Some(Some(client)) = self.clients.get_mut(open.client) {
            client.activity = Activity::Opening;
        }
        self.step_connection(id, open.now);

        None
    }

    /// Moves every connection on.
    pub(super) fn run_connections(&mut self, now: u64) {
        for id in Connections::ids() {
            self.step_connection(id, now);
        }
    }

    /// Sends what TCP has to send.
    fn pump(&mut self, id: SlotId, now: u64) {
        for _ in 0..SEGMENTS_PER_PASS {
            let connection = &mut self.connections[id];
            let Some(length) = connection.tcp.poll(now, &mut self.segment) else {
                return;
            };
            let remote = connection.remote;
            let segment = self.segment.get(..length).unwrap_or(&[]);

            // A segment that cannot go out (ARP still resolving) is lost:
            // TCP retransmits data, and owes an ACK again, sent on a later
            // pass (a lost window update would stall the peer).
            let sent = self
                .stack
                .session(now, &mut self.device)
                .send_tcp(remote, segment);
            if sent != Ok(Sent::Now) {
                connection.tcp.not_sent();
                return;
            }
        }
    }

    /// Sends the SYN once the remote's address is resolved. Returns whether
    /// the connection can go on now: false while ARP is pending, and after
    /// the open failed.
    fn connect_when_resolved(&mut self, id: SlotId, now: u64) -> bool {
        let connection = &self.connections[id];
        let remote = connection.remote;
        let deadline = connection.deadline;

        let resolved = self.stack.session(now, &mut self.device).resolve(remote);
        let failure = match resolved {
            Ok(Some(_)) => None,
            Ok(None) if now >= deadline => Some(Status::TimedOut),
            Ok(None) => return false,
            Err(SendError::Unreachable) => Some(Status::Unreachable),
            Err(SendError::Busy) => Some(Status::Busy),
            Err(SendError::NotConfigured | SendError::NoRoute | SendError::SendFailed) => {
                Some(Status::NoRoute)
            }
        };
        if let Some(status) = failure {
            self.fail_open(id, status);
            return false;
        }

        let iss = self.rng.draw_u32();
        let local = self.stack.config().address;
        let connection = &mut self.connections[id];
        let endpoints = tcp::Endpoints {
            local: (local, connection.local_port),
            remote: (remote, connection.port),
        };
        connection.tcp.open(endpoints, iss);
        connection.phase = Phase::Connecting;

        true
    }

    /// Moves a connection on: opens it, sends and delivers what is due, and
    /// ends it when TCP has.
    pub(super) fn step_connection(&mut self, id: SlotId, now: u64) {
        if !self.connections[id].active || self.device.is_failed() {
            return;
        }

        if self.connections[id].phase == Phase::Resolving && !self.connect_when_resolved(id, now) {
            return;
        }

        self.pump(id, now);
        match self.connections[id].phase {
            Phase::Connecting => {
                if !self.finish_connecting(id, now) {
                    return;
                }
            }
            Phase::Ending => {
                if self.connections[id].tcp.state() == tcp::State::Closed {
                    self.free(id);
                }
                return;
            }
            Phase::Open | Phase::Resolving => {}
        }

        self.deliver(id);
        self.pump(id, now);
        self.end_if_done(id, now);
    }

    /// Answers the client's `OPEN` once the handshake is done, or fails it.
    /// Returns whether the connection is open.
    fn finish_connecting(&mut self, id: SlotId, now: u64) -> bool {
        let connection = &self.connections[id];
        let state = connection.tcp.state();

        if state != tcp::State::SynSent && state != tcp::State::Closed {
            let reply = OpenReply {
                status: Status::Ok,
                local_port: connection.local_port,
                mss: connection.tcp.mss(),
            };
            let owner = connection.owner;

            self.connections[id].phase = Phase::Open;
            self.tcp_totals.established = self.tcp_totals.established.wrapping_add(1);
            self.finish_open(owner, &reply);
            return true;
        }

        if let Some(error) = connection.tcp.error() {
            self.fail_open(id, tcp_status(error));
        } else if now >= connection.deadline {
            self.connections[id].tcp.abort(&mut self.segment);
            self.fail_open(id, Status::TimedOut);
        }

        false
    }

    /// Ends an open connection that TCP has finished with.
    fn end_if_done(&mut self, id: SlotId, now: u64) {
        let connection = &self.connections[id];
        if !connection.active || connection.phase != Phase::Open {
            return;
        }

        if let Some(error) = connection.tcp.error() {
            self.end(id, tcp_status(error));
        } else if connection.tcp.at_end() {
            // Everything delivered and the peer closed: close our side too.
            self.connections[id].tcp.shutdown();
            self.end(id, Status::Ok);
            self.pump(id, now);
        } else if connection.tcp.state() == tcp::State::Closed {
            self.end(id, Status::Ok);
        }
    }

    /// Delivers received data while the client's queue has room.
    fn deliver(&mut self, id: SlotId) {
        let mut message = [0u8; MAX_MESSAGE];
        if let Some(kind) = message.first_mut() {
            *kind = stream::DATA;
        }

        loop {
            let connection = &mut self.connections[id];
            connection.blocked = false;

            let n = connection.tcp.peek(message.split_at_mut(1).1);
            if n == 0 {
                return;
            }

            let data = message.get(..1 + n).unwrap_or(&[]);
            match user_runtime::send(connection.channel, data, &[]) {
                Ok(()) => connection.tcp.consume(n),
                Err(AxiomError::Busy) => {
                    connection.blocked = true;
                    return;
                }
                // The client is gone: cancel.
                Err(_) => {
                    self.abort(id);
                    return;
                }
            }
        }
    }

    /// Reads one message the client sent on the connection's channel.
    pub(super) fn read_connection(&mut self, id: SlotId, now: u64) {
        let mut message = [0u8; MAX_MESSAGE];
        let mut handles = [Handle::from_raw(0); MAX_HANDLES];
        let channel = self.connections[id].channel;
        let Ok((length, count)) = user_runtime::receive(channel, &mut message, &mut handles) else {
            // The client closed its end: cancel.
            self.abort(id);
            return;
        };
        close_all(handles.get(..count).unwrap_or(&[]));

        let connection = &mut self.connections[id];
        match (message.get(..length), count) {
            (Some([stream::DATA, data @ ..]), 0) if !data.is_empty() => {
                connection.tcp.send(data);
            }
            (Some([stream::SHUTDOWN]), 0) => {
                connection.tcp.shutdown();
                connection.shut = true;
            }
            _ => {
                ignore_failure(user_runtime::send(
                    channel,
                    &stream::close(Status::BadRequest),
                    &[],
                ));
                self.abort(id);
                return;
            }
        }

        self.step_connection(id, now);
    }

    /// Ends every connection (a failed device, a lost address).
    pub(super) fn end_connections(&mut self, status: Status) {
        for id in Connections::ids() {
            let connection = &mut self.connections[id];
            if !connection.active {
                continue;
            }

            // No RST: nothing can be sent.
            connection.tcp.abort(&mut self.segment);

            match connection.phase {
                Phase::Resolving | Phase::Connecting => self.fail_open(id, status),
                Phase::Open => {
                    self.end_now(id, status);
                    self.free(id);
                }
                Phase::Ending => self.free(id),
            }
        }
    }

    /// Cancels the open in progress for client `client` (it disconnected).
    pub(super) fn cancel_opens(&mut self, client: usize) {
        for id in Connections::ids() {
            let connection = &mut self.connections[id];
            let opening = matches!(connection.phase, Phase::Resolving | Phase::Connecting);
            if !connection.active || connection.owner != client || !opening {
                continue;
            }

            connection.tcp.abort(&mut self.segment);
            user_runtime::close_quietly(connection.channel);
            self.tcp_totals.aborted = self.tcp_totals.aborted.wrapping_add(1);
            self.free(id);
        }
    }

    /// The client cancelled: a RST, and the slot freed.
    fn abort(&mut self, id: SlotId) {
        let connection = &mut self.connections[id];
        if let Some(length) = connection.tcp.abort(&mut self.segment) {
            let remote = connection.remote;
            let segment = self.segment.get(..length).unwrap_or(&[]);
            let now = user_runtime::ticks();
            ignore_failure(
                self.stack
                    .session(now, &mut self.device)
                    .send_tcp(remote, segment),
            );
        }

        let connection = &self.connections[id];
        if connection.phase != Phase::Ending {
            user_runtime::close_quietly(connection.channel);
        }
        self.tcp_totals.aborted = self.tcp_totals.aborted.wrapping_add(1);
        self.free(id);
    }

    /// Sends `CLOSE status` and closes the channel; TCP finishes alone. If
    /// the client's queue is full it waits (retrying every tick) for room
    /// for the `CLOSE`, so the client always gets it.
    fn end(&mut self, id: SlotId, status: Status) {
        let connection = &mut self.connections[id];
        if connection.phase == Phase::Ending {
            return;
        }

        let sent = user_runtime::send(connection.channel, &stream::close(status), &[]);
        if sent == Err(AxiomError::Busy) {
            connection.blocked = true;
            return;
        }

        self.close_channel(id, status);
    }

    /// Like [`Service::end`], but does not wait for room: the `CLOSE` is
    /// lost if the client's queue is full.
    fn end_now(&mut self, id: SlotId, status: Status) {
        let connection = &self.connections[id];
        if connection.phase == Phase::Ending {
            return;
        }

        ignore_failure(user_runtime::send(
            connection.channel,
            &stream::close(status),
            &[],
        ));
        self.close_channel(id, status);
    }

    /// Closes the channel after its `CLOSE`, and frees the slot if TCP is
    /// done.
    fn close_channel(&mut self, id: SlotId, status: Status) {
        let connection = &mut self.connections[id];
        user_runtime::close_quietly(connection.channel);
        connection.phase = Phase::Ending;
        connection.blocked = false;

        if status == Status::Reset {
            self.tcp_totals.reset = self.tcp_totals.reset.wrapping_add(1);
        } else if status == Status::TimedOut {
            self.tcp_totals.timed_out = self.tcp_totals.timed_out.wrapping_add(1);
        }

        if self.connections[id].tcp.state() == tcp::State::Closed {
            self.free(id);
        }
    }

    /// Answers the client's `OPEN` with a failure and drops the slot.
    fn fail_open(&mut self, id: SlotId, status: Status) {
        let connection = &self.connections[id];
        let owner = connection.owner;
        user_runtime::close_quietly(connection.channel);

        if status == Status::Refused {
            self.tcp_totals.refused = self.tcp_totals.refused.wrapping_add(1);
        } else if status == Status::TimedOut {
            self.tcp_totals.timed_out = self.tcp_totals.timed_out.wrapping_add(1);
        } else if status == Status::Reset {
            self.tcp_totals.reset = self.tcp_totals.reset.wrapping_add(1);
        }

        self.free(id);
        self.finish_open(owner, &OpenReply::failed(status));
    }

    /// Answers client `owner`'s `OPEN`, if it is still waiting.
    fn finish_open(&mut self, owner: usize, reply: &OpenReply) {
        let Some(Some(client)) = self.clients.get_mut(owner) else {
            return;
        };
        if !matches!(client.activity, Activity::Opening) {
            return;
        }

        client.activity = Activity::Idle;
        self.reply(owner, &reply.encode());
    }

    /// Frees a slot: its port, and its counters into the totals.
    fn free(&mut self, id: SlotId) {
        let connection = &mut self.connections[id];
        if !connection.active {
            return;
        }

        connection.active = false;
        self.stack.unbind_tcp(connection.local_port);

        let counters = connection.tcp.counters();
        self.tcp_retired.retransmissions = self
            .tcp_retired
            .retransmissions
            .wrapping_add(counters.retransmissions);
        self.tcp_retired.segments_in = self
            .tcp_retired
            .segments_in
            .wrapping_add(counters.segments_in);
        self.tcp_retired.segments_out = self
            .tcp_retired
            .segments_out
            .wrapping_add(counters.segments_out);
        self.tcp_retired.invalid = self.tcp_retired.invalid.wrapping_add(counters.invalid);
    }

    pub(super) fn connections_reply(&self) -> ConnectionsReply {
        let mut counters = self.tcp_totals;
        counters.retransmissions = self.tcp_retired.retransmissions;
        counters.segments_in = self.tcp_retired.segments_in;
        counters.segments_out = self.tcp_retired.segments_out;
        counters.invalid = self.tcp_retired.invalid;

        let mut connections = [None; MAX_CONNECTIONS];
        for (entry, slot) in connections.iter_mut().zip(self.connections.iter()) {
            if !slot.active {
                continue;
            }

            let live = slot.tcp.counters();
            counters.retransmissions = counters.retransmissions.wrapping_add(live.retransmissions);
            counters.segments_in = counters.segments_in.wrapping_add(live.segments_in);
            counters.segments_out = counters.segments_out.wrapping_add(live.segments_out);
            counters.invalid = counters.invalid.wrapping_add(live.invalid);
            *entry = Some(ConnectionEntry {
                state: state_code(slot.tcp.state()),
                local_port: slot.local_port,
                remote: slot.remote,
                remote_port: slot.port,
                sent: live.bytes_sent,
                received: live.bytes_received,
            });
        }

        ConnectionsReply {
            counters,
            connections,
        }
    }
}
