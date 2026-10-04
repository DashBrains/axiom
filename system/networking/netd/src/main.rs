//! `netd`: the network service (M20, ADR 0024). It holds the kernel's
//! frame handle and runs the protocol layers in user space (`net-stack`:
//! Ethernet, ARP, IPv4, ICMP), serving clients over channels
//! (`net-protocol`, version 1).
//!
//! - **Grants:** slot 0 is its end of the connect channel (`READ` and
//!   `WRITE`), slot 1 the `NetDevice` handle (`READ` and `WRITE`, no
//!   `DUPLICATE`: it cannot pass the device on). It has no console and no
//!   directory.
//! - **Address:** static, [`ADDRESS`]/[`PREFIX`] (the test network of ADR
//!   0023); the MAC is the device's.
//! - **Waiting:** one `wait_any` over the device, the connect endpoint, and
//!   every client without a request in progress, with a timeout at the
//!   next deadline (an ARP retry, a ping's timeout, or a probe of a failed
//!   device). Up to [`MAX_CLIENTS`] clients are served at once.
//! - **Requests:** one at a time per client. A ping waiting for ARP or for
//!   its reply takes the client out of the wait set until it is answered,
//!   so its further requests wait in its channel.
//! - **The device:** a `Busy` send is retried a few times, a tick apart,
//!   then counted as failed. A device failure (`Io`) answers every ping in
//!   progress with `DeviceFailed`; the device then leaves the wait set
//!   (where it would always be ready) and is probed every [`PROBE_TICKS`],
//!   so a failed device costs no busy loop. Nothing here resets it.
//! - **End:** once the connect endpoint's peer is gone and no client is
//!   connected, it exits with status 0. Started at boot, the kernel keeps
//!   that peer, so it runs until it is stopped.

#![no_std]
#![no_main]

use net_protocol::{
    ArpEntry, CONNECT, MAX_ARP, MAX_MESSAGE, MAX_PING_DATA, PingReply, Request, Status,
    StatusReply, VERSION,
};
use net_stack::{Config, Event, Link, MAX_FRAME, PingError, Sent, Stack};
use user_runtime::Start;
use user_runtime::abi::channel::{FOREVER, MAX_HANDLES, MAX_WAIT};
use user_runtime::abi::{AxiomError, Handle};

user_runtime::main!(run);

/// The interface's address on the test network (ADR 0023).
pub const ADDRESS: [u8; 4] = [10, 0, 2, 15];
pub const PREFIX: u8 = 24;
/// Clients served at once: the wait set also holds the device and the
/// connect endpoint.
pub const MAX_CLIENTS: usize = MAX_WAIT - 2;
/// Ticks between probes of a failed device.
pub const PROBE_TICKS: u64 = 100;
/// Tries for a send the device refuses as `Busy`, a tick apart.
const SEND_ATTEMPTS: u32 = 4;
/// Frames read per wake, at most: the device's receive buffers.
const RECEIVE_BURST: usize = 16;
/// Echo identifiers: this base plus the client's slot.
const IDENT_BASE: u16 = 0x4e00;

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
}

#[derive(Clone, Copy)]
enum Owner {
    Device,
    Entry,
    Client(usize),
}

struct Service {
    stack: Stack,
    device: Device,
    clients: [Option<Client>; MAX_CLIENTS],
}

fn run(start: &Start) -> u64 {
    let (Some(entry), Some(handle)) = (start.handle(0), start.handle(1)) else {
        return 2;
    };
    let Ok(info) = user_runtime::net_info(handle) else {
        return 3;
    };
    let mut service = Service {
        stack: Stack::new(Config {
            mac: info.mac,
            address: ADDRESS,
            prefix: PREFIX,
        }),
        device: Device {
            handle,
            failed: false,
            probe_at: 0,
        },
        clients: [None; MAX_CLIENTS],
    };
    let mut entry_open = true;
    let mut frame = [0u8; MAX_FRAME];
    loop {
        let now = user_runtime::ticks();
        if service.device.failed && now >= service.device.probe_at {
            service.probe(&mut frame);
        }
        if !service.device.failed {
            service.stack.poll(now, &mut service.device);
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
                && client.ping.is_none()
            {
                add(client.endpoint, Owner::Client(index));
            }
        }
        let timeout = match service.next_deadline() {
            Some(deadline) => deadline.saturating_sub(user_runtime::ticks()),
            None => FOREVER,
        };
        if size == 0 {
            // Only deadlines are left (every client waits on a ping, and
            // the device failed): sleep until the next.
            user_runtime::sleep(timeout.min(PROBE_TICKS));
            continue;
        }
        let ready = match user_runtime::wait_any(&set[..size], timeout) {
            Ok(ready) => ready,
            Err(AxiomError::TimedOut) => continue,
            Err(_) => return 1,
        };
        match owners[ready] {
            Owner::Device => service.receive_frames(&mut frame),
            Owner::Entry => {
                if !service.accept(entry) {
                    entry_open = false;
                }
            }
            Owner::Client(index) => service.serve(index),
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
        let device = match self.device.failed {
            true => Some(self.device.probe_at),
            false => self.stack.next_deadline(),
        };
        pings.chain(device).min()
    }

    /// Reads waiting frames into the stack, and answers pings whose replies
    /// arrived.
    fn receive_frames(&mut self, frame: &mut [u8; MAX_FRAME]) {
        for _ in 0..RECEIVE_BURST {
            match user_runtime::net_receive(self.device.handle, frame) {
                Ok(Some(length)) => self.handle_frame(frame.get(..length).unwrap_or(&[])),
                Ok(None) => return,
                Err(_) => {
                    self.device.fail();
                    return;
                }
            }
        }
    }

    fn handle_frame(&mut self, frame: &[u8]) {
        let now = user_runtime::ticks();
        let Event::EchoReply {
            from,
            ident,
            seq,
            ttl,
            data,
        } = self.stack.receive(frame, now, &mut self.device)
        else {
            return;
        };
        let Some(index) = ident.checked_sub(IDENT_BASE).map(usize::from) else {
            return;
        };
        let Some(Some(client)) = self.clients.get_mut(index) else {
            return;
        };
        let Some(ping) = client.ping else {
            return;
        };
        let Some(sent_at) = ping.sent_at else {
            return;
        };
        if ping.to != from || ping.seq != seq {
            return;
        }
        client.ping = None;
        let reply = PingReply {
            status: Status::Ok,
            seq,
            ttl,
            rtt: u32::try_from(now.saturating_sub(sent_at)).unwrap_or(u32::MAX),
            length: u16::try_from(data.len()).unwrap_or(u16::MAX),
            matched: ping.data.get(..ping.length) == Some(data),
        };
        self.reply(index, &reply.encode());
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
                });
            }
            // Closing it is the refusal: the client sees PeerClosed.
            _ => close_all(received),
        }
        true
    }

    /// Reads and answers one request from a client.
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
        // Requests carry no handles.
        close_all(handles.get(..count).unwrap_or(&[]));
        let bytes = message.get(..length).unwrap_or(&[]);
        let request = match Request::decode(bytes) {
            Ok(request) if count == 0 => request,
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
            Request::Ping {
                to,
                seq,
                timeout,
                data,
            } => {
                let now = user_runtime::ticks();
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
            match self
                .stack
                .ping(ping.to, ident, ping.seq, data, now, &mut self.device)
            {
                Ok(Sent::Now) => {
                    ping.sent_at = Some(now);
                    None
                }
                Ok(Sent::AwaitingArp) => None,
                Err(PingError::NoRoute) => Some(Status::NoRoute),
                Err(PingError::Unreachable) => Some(Status::Unreachable),
                Err(PingError::Busy) => Some(Status::Busy),
                Err(PingError::SendFailed) if self.device.failed => Some(Status::DeviceFailed),
                Err(PingError::SendFailed) => Some(Status::Busy),
            }
        };
        if let Some(status) = failure {
            let seq = ping.seq;
            client.ping = None;
            self.reply(index, &PingReply::failed(status, seq).encode());
        }
    }

    /// Time and device state move every ping on: timeouts, a failed
    /// device, addresses resolved or failed.
    fn advance(&mut self, now: u64) {
        for index in 0..MAX_CLIENTS {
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
    fn probe(&mut self, frame: &mut [u8; MAX_FRAME]) {
        match user_runtime::net_receive(self.device.handle, frame) {
            Ok(received) => {
                self.device.failed = false;
                if let Some(length) = received {
                    self.handle_frame(frame.get(..length).unwrap_or(&[]));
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

    fn disconnect(&mut self, index: usize) {
        if let Some(slot) = self.clients.get_mut(index)
            && let Some(client) = slot.take()
        {
            let _ = user_runtime::close(client.endpoint);
        }
    }
}

fn close_all(handles: &[Handle]) {
    for &handle in handles {
        let _ = user_runtime::close(handle);
    }
}
