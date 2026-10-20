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

use net_protocol::stream;

use super::*;

/// First port of the range local ports are drawn from.
const EPHEMERAL_BASE: u16 = 49152;
/// Ports in that range.
const EPHEMERAL_PORTS: u16 = 16384;
/// Random ports tried before an open gives up as `Busy`.
const PORT_ATTEMPTS: usize = 8;

// A free connection slot must imply a free stack port, so that only a
// collision with a port in use can make a draw fail.
const _: () = assert!(MAX_CONNECTIONS <= net_stack::TCP_PORTS);

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Phase {
    /// Waiting for ARP before the SYN.
    Resolving,
    /// SYN sent; the client's `OPEN` is not answered yet.
    Connecting,
    /// Data flows.
    Open,
    /// The channel is closed; TCP finishes on its own.
    Ending,
}

pub(crate) struct Slot {
    pub(crate) active: bool,
    pub(crate) tcp: tcp::Connection,
    pub(crate) channel: Handle,
    pub(crate) owner: usize,
    pub(crate) phase: Phase,
    pub(crate) deadline: u64,
    pub(crate) remote: [u8; 4],
    pub(crate) port: u16,
    pub(crate) local_port: u16,
    /// The client sent `SHUTDOWN`.
    pub(crate) shut: bool,
    /// Data waits for room in the client's queue.
    pub(crate) blocked: bool,
}

impl Slot {
    pub(crate) const EMPTY: Self = Self {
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

    /// Whether the service waits for the client's data on the channel.
    pub(crate) fn readable(&self) -> bool {
        self.active
            && self.phase == Phase::Open
            && !self.shut
            && self.tcp.send_space() >= stream::MAX_DATA
    }

    pub(crate) fn next_deadline(&self) -> Option<u64> {
        if !self.active {
            return None;
        }

        let phase = match self.phase {
            Phase::Resolving | Phase::Connecting => Some(self.deadline),
            _ => None,
        };
        // A blocked delivery is retried each tick.
        let blocked = self.blocked.then(|| user_runtime::ticks() + 1);

        [phase, blocked, self.tcp.next_deadline()]
            .into_iter()
            .flatten()
            .min()
    }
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

impl Service {
    fn random(&mut self) -> u64 {
        self.rng ^= self.rng << 13;
        self.rng ^= self.rng >> 7;
        self.rng ^= self.rng << 17;
        self.rng
    }

    /// Binds a random local port in the ephemeral range; `None` when
    /// [`PORT_ATTEMPTS`] draws all collide with ports in use.
    fn bind_local_port(&mut self) -> Option<u16> {
        for _ in 0..PORT_ATTEMPTS {
            let draw = self.random() % u64::from(EPHEMERAL_PORTS);
            let port = EPHEMERAL_BASE + u16::try_from(draw).ok()?;
            if self.stack.bind_tcp(port) {
                return Some(port);
            }
        }

        None
    }

    /// Starts an `OPEN` for client `index`, with `channel` as the
    /// connection's channel; the reply now if it fails at once.
    pub(crate) fn start_open(
        &mut self,
        index: usize,
        channel: Handle,
        to: [u8; 4],
        port: u16,
        timeout: u32,
        now: u64,
    ) -> Option<OpenReply> {
        let refuse = |status| {
            let _ = user_runtime::close(channel);
            Some(OpenReply::failed(status))
        };

        if self.device.failed {
            return refuse(Status::DeviceFailed);
        }
        if !self.stack.is_configured() {
            return refuse(Status::NotConfigured);
        }
        if self.stack.next_hop(to).is_none() {
            return refuse(Status::NoRoute);
        }

        let Some(slot) = self.connections.iter().position(|slot| !slot.active) else {
            return refuse(Status::Busy);
        };

        let Some(local_port) = self.bind_local_port() else {
            return refuse(Status::Busy);
        };

        let connection = &mut self.connections[slot];
        connection.active = true;
        connection.channel = channel;
        connection.owner = index;
        connection.phase = Phase::Resolving;
        connection.deadline = now + u64::from(timeout);
        connection.remote = to;
        connection.port = port;
        connection.local_port = local_port;
        connection.shut = false;
        connection.blocked = false;

        self.tcp_totals.opened += 1;
        if let Some(Some(client)) = self.clients.get_mut(index) {
            client.opening = true;
        }
        self.step_connection(slot, now);

        None
    }

    /// Moves every connection on.
    pub(crate) fn run_connections(&mut self, now: u64) {
        for slot in 0..MAX_CONNECTIONS {
            self.step_connection(slot, now);
        }
    }

    /// Sends what TCP has to send.
    fn pump(&mut self, slot: usize, now: u64) {
        for _ in 0..8 {
            let connection = &mut self.connections[slot];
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
                self.connections[slot].tcp.not_sent();
                return;
            }
        }
    }

    /// Sends the SYN once the remote's address is resolved. Returns whether
    /// the connection can go on now: false while ARP is pending, and after
    /// the open failed.
    fn connect_when_resolved(&mut self, slot: usize, now: u64) -> bool {
        let remote = self.connections[slot].remote;

        match self.stack.session(now, &mut self.device).resolve(remote) {
            Ok(Some(_)) => {}
            Ok(None) if now >= self.connections[slot].deadline => {
                self.fail_open(slot, Status::TimedOut);
                return false;
            }
            Ok(None) => return false,
            Err(SendError::Unreachable) => {
                self.fail_open(slot, Status::Unreachable);
                return false;
            }
            Err(SendError::Busy) => {
                self.fail_open(slot, Status::Busy);
                return false;
            }
            Err(_) => {
                self.fail_open(slot, Status::NoRoute);
                return false;
            }
        }

        let iss = self.random() as u32;
        let local = self.stack.config().address;
        let connection = &mut self.connections[slot];
        let endpoints = tcp::Endpoints {
            local: (local, connection.local_port),
            remote: (remote, connection.port),
        };
        connection.tcp.open(endpoints, iss);
        connection.phase = Phase::Connecting;

        true
    }

    pub(crate) fn step_connection(&mut self, slot: usize, now: u64) {
        if !self.connections[slot].active || self.device.failed {
            return;
        }

        if self.connections[slot].phase == Phase::Resolving
            && !self.connect_when_resolved(slot, now)
        {
            return;
        }

        self.pump(slot, now);
        let connection = &self.connections[slot];
        let error = connection.tcp.error();
        match connection.phase {
            Phase::Connecting => {
                if connection.tcp.state() != tcp::State::SynSent
                    && connection.tcp.state() != tcp::State::Closed
                {
                    let reply = OpenReply {
                        status: Status::Ok,
                        local_port: connection.local_port,
                        mss: connection.tcp.mss(),
                    };
                    let owner = connection.owner;
                    self.connections[slot].phase = Phase::Open;
                    self.tcp_totals.established += 1;
                    self.finish_open(owner, &reply);
                } else if let Some(error) = error {
                    return self.fail_open(slot, tcp_status(error));
                } else if now >= connection.deadline {
                    let _ = self.connections[slot].tcp.abort(&mut self.segment);
                    return self.fail_open(slot, Status::TimedOut);
                } else {
                    return;
                }
            }
            Phase::Ending => {
                if connection.tcp.state() == tcp::State::Closed {
                    self.free(slot);
                }
                return;
            }
            Phase::Open | Phase::Resolving => {}
        }

        self.deliver(slot);
        self.pump(slot, now);

        let connection = &self.connections[slot];
        if !connection.active || connection.phase != Phase::Open {
            return;
        }
        if let Some(error) = connection.tcp.error() {
            self.end(slot, tcp_status(error), false);
        } else if connection.tcp.at_end() {
            // Everything delivered and the peer closed: close our side too.
            self.connections[slot].tcp.shutdown();
            self.end(slot, Status::Ok, false);
            self.pump(slot, now);
        } else if connection.tcp.state() == tcp::State::Closed {
            self.end(slot, Status::Ok, false);
        }
    }

    /// Delivers received data while the client's queue has room.
    fn deliver(&mut self, slot: usize) {
        let mut message = [0u8; MAX_MESSAGE];
        message[0] = stream::DATA;

        loop {
            let connection = &mut self.connections[slot];
            connection.blocked = false;

            let n = connection.tcp.peek(message.split_at_mut(1).1);
            if n == 0 {
                return;
            }
            match user_runtime::send(connection.channel, message.get(..1 + n).unwrap_or(&[]), &[]) {
                Ok(()) => connection.tcp.consume(n),
                Err(AxiomError::Busy) => {
                    connection.blocked = true;
                    return;
                }
                // The client is gone: cancel.
                Err(_) => {
                    self.abort(slot);
                    return;
                }
            }
        }
    }

    /// Reads one message the client sent on the connection's channel.
    pub(crate) fn read_connection(&mut self, slot: usize, now: u64) {
        let mut message = [0u8; MAX_MESSAGE];
        let mut handles = [Handle::from_raw(0); MAX_HANDLES];
        let channel = self.connections[slot].channel;
        let (length, count) = match user_runtime::receive(channel, &mut message, &mut handles) {
            Ok(received) => received,
            // The client closed its end: cancel.
            Err(_) => return self.abort(slot),
        };
        close_all(handles.get(..count).unwrap_or(&[]));

        let connection = &mut self.connections[slot];
        match (message.get(..length), count) {
            (Some([stream::DATA, data @ ..]), 0) if !data.is_empty() => {
                connection.tcp.send(data);
            }
            (Some([stream::SHUTDOWN]), 0) => {
                connection.tcp.shutdown();
                connection.shut = true;
            }
            _ => {
                let _ = user_runtime::send(channel, &stream::close(Status::BadRequest), &[]);
                return self.abort(slot);
            }
        }

        self.step_connection(slot, now);
    }

    /// Ends every connection (a failed device, a lost address).
    pub(crate) fn end_connections(&mut self, status: Status) {
        for slot in 0..MAX_CONNECTIONS {
            let connection = &mut self.connections[slot];
            if !connection.active {
                continue;
            }
            // No RST: nothing can be sent.
            let _ = connection.tcp.abort(&mut self.segment);
            let phase = connection.phase;

            match phase {
                Phase::Resolving | Phase::Connecting => self.fail_open(slot, status),
                Phase::Open => {
                    self.end(slot, status, true);
                    self.free(slot);
                }
                Phase::Ending => self.free(slot),
            }
        }
    }

    /// Cancels the open in progress for client `index` (it disconnected).
    pub(crate) fn cancel_opens(&mut self, index: usize) {
        for slot in 0..MAX_CONNECTIONS {
            let connection = &mut self.connections[slot];
            if connection.active
                && connection.owner == index
                && matches!(connection.phase, Phase::Resolving | Phase::Connecting)
            {
                let _ = connection.tcp.abort(&mut self.segment);
                let _ = user_runtime::close(connection.channel);
                self.tcp_totals.aborted += 1;
                self.free(slot);
            }
        }
    }

    /// The client cancelled: a RST, and the slot freed.
    fn abort(&mut self, slot: usize) {
        let connection = &mut self.connections[slot];
        if let Some(length) = connection.tcp.abort(&mut self.segment) {
            let remote = connection.remote;
            let segment = self.segment.get(..length).unwrap_or(&[]);
            let now = user_runtime::ticks();
            let _ = self
                .stack
                .session(now, &mut self.device)
                .send_tcp(remote, segment);
        }

        if self.connections[slot].phase != Phase::Ending {
            let _ = user_runtime::close(self.connections[slot].channel);
        }
        self.tcp_totals.aborted += 1;
        self.free(slot);
    }

    /// Sends `CLOSE status` and closes the channel; TCP finishes alone.
    /// Unless `force`, it waits (retrying every tick) until the client's
    /// queue has room for the `CLOSE`, so the client always gets it.
    fn end(&mut self, slot: usize, status: Status, force: bool) {
        let connection = &mut self.connections[slot];
        if connection.phase == Phase::Ending {
            return;
        }

        let sent = user_runtime::send(connection.channel, &stream::close(status), &[]);
        if sent == Err(AxiomError::Busy) && !force {
            connection.blocked = true;
            return;
        }

        let _ = user_runtime::close(connection.channel);
        connection.phase = Phase::Ending;
        connection.blocked = false;
        match status {
            Status::Reset => self.tcp_totals.reset += 1,
            Status::TimedOut => self.tcp_totals.timed_out += 1,
            _ => {}
        }

        if self.connections[slot].tcp.state() == tcp::State::Closed {
            self.free(slot);
        }
    }

    /// Answers the client's `OPEN` with a failure and drops the slot.
    fn fail_open(&mut self, slot: usize, status: Status) {
        let connection = &self.connections[slot];
        let owner = connection.owner;
        let _ = user_runtime::close(connection.channel);

        match status {
            Status::Refused => self.tcp_totals.refused += 1,
            Status::TimedOut => self.tcp_totals.timed_out += 1,
            Status::Reset => self.tcp_totals.reset += 1,
            _ => {}
        }

        self.free(slot);
        self.finish_open(owner, &OpenReply::failed(status));
    }

    fn finish_open(&mut self, owner: usize, reply: &OpenReply) {
        if let Some(Some(client)) = self.clients.get_mut(owner)
            && client.opening
        {
            client.opening = false;
            self.reply(owner, &reply.encode());
        }
    }

    /// Frees a slot: its port, and its counters into the totals.
    fn free(&mut self, slot: usize) {
        let connection = &mut self.connections[slot];
        if !connection.active {
            return;
        }

        connection.active = false;
        self.stack.unbind_tcp(connection.local_port);

        let counters = connection.tcp.counters();
        self.tcp_retired.retransmissions += counters.retransmissions;
        self.tcp_retired.segments_in += counters.segments_in;
        self.tcp_retired.segments_out += counters.segments_out;
        self.tcp_retired.invalid += counters.invalid;
    }

    pub(crate) fn connections_reply(&self) -> ConnectionsReply {
        let mut counters = self.tcp_totals;
        counters.retransmissions = self.tcp_retired.retransmissions;
        counters.segments_in = self.tcp_retired.segments_in;
        counters.segments_out = self.tcp_retired.segments_out;
        counters.invalid = self.tcp_retired.invalid;

        let mut connections = [None; MAX_CONNECTIONS];
        for (entry, slot) in connections.iter_mut().zip(&self.connections) {
            if !slot.active {
                continue;
            }

            let live = slot.tcp.counters();
            counters.retransmissions += live.retransmissions;
            counters.segments_in += live.segments_in;
            counters.segments_out += live.segments_out;
            counters.invalid += live.invalid;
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

/// Gives a segment to its connection; returns which, to move it on.
pub(crate) fn segment_arrives(
    connections: &mut [Slot; MAX_CONNECTIONS],
    from: [u8; 4],
    segment: &tcp::Segment<'_>,
    now: u64,
) -> Option<usize> {
    let slot = connections
        .iter()
        .position(|slot| slot.active && slot.tcp.matches(from, segment))?;
    connections.get_mut(slot)?.tcp.receive(segment, now);

    Some(slot)
}

fn tcp_status(error: tcp::Error) -> Status {
    match error {
        tcp::Error::Refused => Status::Refused,
        tcp::Error::Reset => Status::Reset,
        tcp::Error::TimedOut => Status::TimedOut,
    }
}
