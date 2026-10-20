//! The peer's TCP endpoint (M22; ADR 0023, ADR 0026): `10.0.2.2` accepts
//! connections from the guest on scripted ports, and so does the far host
//! behind its router (M26, [`crate::ip::FAR_IP`]), whose log lines name
//! it (`tcp syn to 192.0.2.80:80 …`, `http GET /p to 192.0.2.80 -> …`). It never retransmits (the
//! guest drops nothing it should take: the peer respects its window), and
//! it checks every guest segment (checksum, flags, sequence numbers). A
//! closed guest window that data waits on is probed every [`PERSIST_MS`]
//! ([`Endpoint::persist`]), since the guest's update may be lost.
//!
//! | port | behavior |
//! |---|---|
//! | 7 | echo; closes after the guest does |
//! | 19 | sends 10,000 bytes (`i % 251`) within the guest's window, then closes |
//! | 2000 | echo, but drops the guest's first data segment once (no ACK): the guest must retransmit |
//! | 2001 | sends a RST when data arrives |
//! | 2002 | never answers a SYN |
//! | 2003 | on the first data, sends a segment far outside the guest's window, a RST outside it, an ACK of data never sent, and a RST in the window but not at its edge, then a valid `ok` and FIN |
//! | 2004 | accepts with a zero window and never opens it (probes are refused) |
//! | 80 | HTTP: one request, answered by path, then closes ([`crate::http`]) |
//! | 443, 4431–4445 | TLS 1.3, one certificate behavior per port, with port 80's paths inside ([`crate::tls`]) |
//! | any other | refuses (RST) |
//!
//! Log lines: `tcp syn to P from G -> syn-ack (guest mss M)`, `tcp syn to
//! P: refused`, `tcp syn to 2002: ignored`, `tcp lossy: dropped seq S len
//! L`, `tcp lossy: retransmission seq S len L`, `tcp reset: sent rst`,
//! `tcp invalid: sent 4 invalid segments`, `tcp bulk: N bytes sent`, `tcp
//! window 0 from guest`, `tcp window open from guest`, `tcp fin from guest
//! (port P)`, `tcp ack from guest (port P) …` (after the invalid
//! segments), `tcp rst from guest (port P)`, `tcp closed (port P, N bytes
//! in, M out)`, `tcp late data for a closed connection (port P)` (data the
//! guest sent before a RST reached it), `tcp zero-window: probed the guest
//! (port P)`. A segment that fails a check logs
//! `bad tcp …`.

use std::collections::HashMap;

use crate::ip::{GUEST_IP, Response, TYPE_IPV4, checksum, ethernet, ipv4, serves, to};

pub const ECHO: u16 = 7;
pub const BULK: u16 = 19;
pub const LOSSY: u16 = 2000;
pub const RESET: u16 = 2001;
pub const SILENT: u16 = 2002;
pub const INVALID: u16 = 2003;
pub const ZERO_WINDOW: u16 = 2004;
pub const HTTP: u16 = 80;
/// Bytes the bulk port sends.
pub const BULK_BYTES: usize = 10_000;
const FIN: u8 = 0x01;
const SYN: u8 = 0x02;
const RST: u8 = 0x04;
const PSH: u8 = 0x08;
const ACK: u8 = 0x10;
const OUR_WINDOW: u16 = 8192;
/// Milliseconds between probes of a closed guest window.
pub const PERSIST_MS: u64 = 1000;
const OUR_MSS: u16 = 1460;

/// A port as log lines show it: alone for the peer, with the far host's
/// address for it.
fn at(host: [u8; 4], port: u16) -> String {
    match host == crate::ip::PEER_IP {
        true => port.to_string(),
        false => format!("{}:{port}", crate::ip::ip(&host)),
    }
}

/// A guest segment, parsed and checked.
struct Segment<'a> {
    source_port: u16,
    port: u16,
    seq: u32,
    ack: u32,
    flags: u8,
    window: u16,
    mss: Option<u16>,
    payload: &'a [u8],
}

fn parse(packet: &[u8]) -> Result<Segment<'_>, String> {
    let segment = &packet[20..];
    if segment.len() < 20 {
        return Err("short".into());
    }
    let offset = usize::from(segment[12] >> 4) * 4;
    if offset < 20 || offset > segment.len() {
        return Err("data offset".into());
    }
    let mut pseudo = packet[12..20].to_vec();
    pseudo.extend_from_slice(&[0, 6]);
    pseudo.extend_from_slice(&(segment.len() as u16).to_be_bytes());
    pseudo.extend_from_slice(segment);
    if checksum(&pseudo) != 0 {
        return Err("checksum".into());
    }
    let flags = segment[13];
    if flags & (SYN | FIN) == SYN | FIN || flags & !(FIN | SYN | RST | PSH | ACK) != 0 {
        return Err(format!("flags {flags:#x}"));
    }
    let mss = match &segment[20..offset] {
        [] => None,
        [2, 4, high, low, ..] => Some(u16::from_be_bytes([*high, *low])),
        _ => return Err("options".into()),
    };
    let word = |at: usize| u16::from_be_bytes([segment[at], segment[at + 1]]);
    let long = |at: usize| u32::from_be_bytes(segment[at..at + 4].try_into().unwrap_or_default());
    Ok(Segment {
        source_port: word(0),
        port: word(2),
        seq: long(4),
        ack: long(8),
        flags,
        window: word(14),
        mss,
        payload: &segment[offset..],
    })
}

/// A segment from `host` (the peer or the far host) to the guest, as a
/// frame.
#[allow(clippy::too_many_arguments)]
fn frame(
    guest_mac: [u8; 6],
    host: [u8; 4],
    ports: (u16, u16),
    (seq, ack): (u32, u32),
    flags: u8,
    window: u16,
    mss: Option<u16>,
    payload: &[u8],
) -> Vec<u8> {
    let mut segment = ports.0.to_be_bytes().to_vec();
    segment.extend_from_slice(&ports.1.to_be_bytes());
    segment.extend_from_slice(&seq.to_be_bytes());
    segment.extend_from_slice(&ack.to_be_bytes());
    let header = if mss.is_some() { 24 } else { 20 };
    segment.push((header / 4) << 4);
    segment.push(flags);
    segment.extend_from_slice(&window.to_be_bytes());
    segment.extend_from_slice(&[0, 0, 0, 0]);
    if let Some(mss) = mss {
        segment.extend_from_slice(&[2, 4]);
        segment.extend_from_slice(&mss.to_be_bytes());
    }
    segment.extend_from_slice(payload);
    let mut pseudo = host.to_vec();
    pseudo.extend_from_slice(&GUEST_IP);
    pseudo.extend_from_slice(&[0, 6]);
    pseudo.extend_from_slice(&(segment.len() as u16).to_be_bytes());
    pseudo.extend_from_slice(&segment);
    let sum = checksum(&pseudo);
    segment[16..18].copy_from_slice(&sum.to_be_bytes());
    ethernet(guest_mac, TYPE_IPV4, &ipv4(host, GUEST_IP, 6, &segment))
}

/// One connection, keyed by the guest's port.
struct Connection {
    port: u16,
    guest_mac: [u8; 6],
    /// The address the guest connected to: the peer or the far host.
    host: [u8; 4],
    /// The next byte expected from the guest.
    guest_next: u32,
    our_next: u32,
    our_una: u32,
    guest_window: u32,
    guest_mss: usize,
    outbox: Vec<u8>,
    fin_queued: bool,
    fin_sent: bool,
    guest_fin: bool,
    /// The lossy port's dropped segment.
    dropped: Option<u32>,
    /// The invalid port has sent its segments: log the guest's answers.
    watching: bool,
    /// The HTTP request so far, and whether it was answered.
    request: Vec<u8>,
    answered: bool,
    /// The TLS ports' server.
    tls: Option<crate::tls::Server>,
    bytes_in: usize,
    bytes_out: usize,
    /// When to probe the guest's closed window next ([`Endpoint::persist`]).
    probe_at: Option<u64>,
}

impl Connection {
    fn ports(&self, guest_port: u16) -> (u16, u16) {
        (self.port, guest_port)
    }
}

#[derive(Default)]
pub struct Endpoint {
    connections: HashMap<u16, Connection>,
}

impl Endpoint {
    /// Handles a TCP packet from the guest (its IPv4 header checked).
    pub fn respond(&mut self, guest_mac: [u8; 6], packet: &[u8]) -> Response {
        let segment = match parse(packet) {
            Ok(segment) => segment,
            Err(what) => return Response::line(format!("bad tcp from the guest: {what}")),
        };
        let host: [u8; 4] = packet[16..20].try_into().unwrap_or_default();
        if packet[12..16] != GUEST_IP || !serves(&host) {
            return Response::line("bad tcp from the guest: addresses".to_string());
        }
        let mut response = Response::default();
        let guest_port = segment.source_port;
        if segment.flags & SYN != 0 {
            self.syn(guest_mac, host, &segment, &mut response);
            return response;
        }
        let Some(connection) = self.connections.get_mut(&guest_port) else {
            // A late segment for a closed connection: a final ACK, a RST,
            // or data the guest sent before the peer's RST reached it.
            // Normal TCP, so logged, not reported as bad.
            if segment.flags & RST == 0 && !segment.payload.is_empty() {
                response.lines.push(format!(
                    "tcp late data for a closed connection (port {guest_port})"
                ));
            }
            return response;
        };
        if segment.flags & RST != 0 {
            response
                .lines
                .push(format!("tcp rst from guest (port {})", connection.port));
            self.connections.remove(&guest_port);
            return response;
        }
        if connection.watching {
            response.lines.push(format!(
                "tcp ack from guest (port {}) seq {} ack {} flags {:#x}",
                connection.port,
                segment.seq.wrapping_sub(connection.guest_next),
                segment.ack.wrapping_sub(connection.our_una),
                segment.flags
            ));
        }
        if segment.flags & ACK == 0 {
            response
                .lines
                .push("bad tcp from the guest: no ACK".to_string());
            return response;
        }
        // The guest's acknowledgement and window.
        if segment.ack.wrapping_sub(connection.our_una)
            <= connection.our_next.wrapping_sub(connection.our_una)
        {
            connection.our_una = segment.ack;
        } else {
            response
                .lines
                .push("bad tcp from the guest: acknowledges unsent data".to_string());
        }
        let window = u32::from(segment.window);
        if window == 0 && connection.guest_window != 0 {
            response.lines.push("tcp window 0 from guest".to_string());
        } else if window != 0 && connection.guest_window == 0 && connection.bytes_out > 0 {
            response
                .lines
                .push("tcp window open from guest".to_string());
        }
        connection.guest_window = window;
        let mut acknowledge = false;
        if !segment.payload.is_empty() && connection.port == ZERO_WINDOW {
            // A probe of the closed window: refused, the window still 0.
            response.lines.push(format!(
                "tcp zero-window: probe of {} refused",
                segment.payload.len()
            ));
            response.replies.push(frame(
                connection.guest_mac,
                connection.host,
                connection.ports(guest_port),
                (connection.our_next, connection.guest_next),
                ACK,
                0,
                None,
                b"",
            ));
            return response;
        }
        if !segment.payload.is_empty() {
            if segment.seq == connection.guest_next {
                if connection.port == LOSSY && connection.dropped.is_none() {
                    connection.dropped = Some(segment.seq);
                    response.lines.push(format!(
                        "tcp lossy: dropped seq {} len {}",
                        segment.seq.wrapping_sub(connection.guest_next),
                        segment.payload.len()
                    ));
                    return response;
                }
                if connection.dropped == Some(segment.seq) {
                    response.lines.push(format!(
                        "tcp lossy: retransmission seq 0 len {}",
                        segment.payload.len()
                    ));
                }
                connection.guest_next = connection
                    .guest_next
                    .wrapping_add(segment.payload.len() as u32);
                connection.bytes_in += segment.payload.len();
                acknowledge = true;
                match connection.port {
                    ECHO | LOSSY => connection.outbox.extend_from_slice(segment.payload),
                    HTTP if !connection.answered => {
                        connection.request.extend_from_slice(segment.payload);
                        if let Some(end) =
                            connection.request.windows(4).position(|w| w == b"\r\n\r\n")
                        {
                            connection.answered = true;
                            let request = connection.request[..end + 4].to_vec();
                            match crate::http::check(&request) {
                                Ok(path) => match crate::http::answer(&path) {
                                    Some(answer) => {
                                        let status =
                                            String::from_utf8_lossy(&answer[9..12]).to_string();
                                        response.lines.push(format!(
                                            "http GET {path}{} -> {status} ({} bytes)",
                                            to(&connection.host),
                                            answer.len()
                                        ));
                                        connection.outbox.extend_from_slice(&answer);
                                        connection.fin_queued = true;
                                    }
                                    None => {
                                        response.lines.push(format!("http GET {path} -> no answer"))
                                    }
                                },
                                Err(why) => response
                                    .lines
                                    .push(format!("bad http from the guest: {why}")),
                            }
                        }
                    }
                    port if crate::tls::PORTS.contains(&port) => {
                        if let Some(server) = connection.tls.as_mut() {
                            let output = server.receive(segment.payload);
                            response.lines.extend(output.lines);
                            connection.outbox.extend_from_slice(&output.bytes);
                            connection.fin_queued |= output.close;
                        }
                    }
                    RESET => {
                        response.replies.push(frame(
                            connection.guest_mac,
                            connection.host,
                            connection.ports(guest_port),
                            (connection.our_next, 0),
                            RST,
                            0,
                            None,
                            b"",
                        ));
                        response.lines.push("tcp reset: sent rst".to_string());
                        self.connections.remove(&guest_port);
                        return response;
                    }
                    INVALID if !connection.watching => {
                        let c = &*connection;
                        let ports = c.ports(guest_port);
                        let mac = c.guest_mac;
                        let host = c.host;
                        response.replies.extend([
                            frame(
                                mac,
                                host,
                                ports,
                                (c.our_next.wrapping_add(100_000), c.guest_next),
                                ACK,
                                OUR_WINDOW,
                                None,
                                b"bogus",
                            ),
                            frame(
                                mac,
                                host,
                                ports,
                                (c.our_next.wrapping_add(50_000), 0),
                                RST,
                                0,
                                None,
                                b"",
                            ),
                            frame(
                                mac,
                                host,
                                ports,
                                (c.our_next, c.guest_next.wrapping_add(1)),
                                ACK,
                                OUR_WINDOW,
                                None,
                                b"",
                            ),
                            frame(
                                mac,
                                host,
                                ports,
                                (c.our_next.wrapping_add(10), 0),
                                RST,
                                0,
                                None,
                                b"",
                            ),
                        ]);
                        response
                            .lines
                            .push("tcp invalid: sent 4 invalid segments".to_string());
                        connection.watching = true;
                        connection.outbox.extend_from_slice(b"ok\n");
                        connection.fin_queued = true;
                    }
                    _ => {}
                }
            } else {
                // Already had it (or a gap): acknowledge what we have.
                acknowledge = true;
            }
        }
        if segment.flags & FIN != 0
            && segment.seq.wrapping_add(segment.payload.len() as u32) == connection.guest_next
            && !connection.guest_fin
        {
            connection.guest_next = connection.guest_next.wrapping_add(1);
            connection.guest_fin = true;
            acknowledge = true;
            response
                .lines
                .push(format!("tcp fin from guest (port {})", connection.port));
            if matches!(connection.port, ECHO | LOSSY) {
                connection.fin_queued = true;
            }
            // A guest that refuses a certificate just closes.
            if let Some(line) = connection.tls.as_ref().and_then(crate::tls::Server::closed) {
                response.lines.push(line);
                connection.fin_queued = true;
            }
        }
        let sent = Self::flush(connection, guest_port, &mut response);
        if acknowledge && !sent {
            response.replies.push(frame(
                connection.guest_mac,
                connection.host,
                connection.ports(guest_port),
                (connection.our_next, connection.guest_next),
                ACK,
                OUR_WINDOW,
                None,
                b"",
            ));
        }
        // Both FINs sent and ours acknowledged: done.
        if connection.guest_fin && connection.fin_sent && connection.our_una == connection.our_next
        {
            response.lines.push(format!(
                "tcp closed (port {}, {} bytes in, {} out)",
                connection.port, connection.bytes_in, connection.bytes_out
            ));
            self.connections.remove(&guest_port);
        }
        response
    }

    fn syn(
        &mut self,
        guest_mac: [u8; 6],
        host: [u8; 4],
        segment: &Segment<'_>,
        response: &mut Response,
    ) {
        let port = segment.port;
        let guest_port = segment.source_port;
        if segment.flags & ACK != 0 {
            response
                .lines
                .push("bad tcp from the guest: SYN with ACK".to_string());
            return;
        }
        match port {
            SILENT => {
                response.lines.push(format!("tcp syn to {port}: ignored"));
                return;
            }
            ECHO | BULK | LOSSY | RESET | INVALID | ZERO_WINDOW | HTTP => {}
            port if crate::tls::PORTS.contains(&port) => {}
            _ => {
                response.replies.push(frame(
                    guest_mac,
                    host,
                    (port, guest_port),
                    (0, segment.seq.wrapping_add(1)),
                    RST | ACK,
                    0,
                    None,
                    b"",
                ));
                response
                    .lines
                    .push(format!("tcp syn to {}: refused", at(host, port)));
                return;
            }
        }
        let iss = 0x1000_0000u32.wrapping_add(u32::from(port) << 16);
        let mss = segment.mss.unwrap_or(536);
        let window = if port == ZERO_WINDOW { 0 } else { OUR_WINDOW };
        let retransmitted = self.connections.contains_key(&guest_port);
        let connection = self.connections.entry(guest_port).or_insert(Connection {
            port,
            guest_mac,
            host,
            guest_next: segment.seq.wrapping_add(1),
            our_next: iss.wrapping_add(1),
            our_una: iss,
            guest_window: u32::from(segment.window),
            guest_mss: usize::from(mss),
            outbox: if port == BULK {
                (0..BULK_BYTES).map(|i| (i % 251) as u8).collect()
            } else {
                vec![]
            },
            fin_queued: port == BULK,
            fin_sent: false,
            guest_fin: false,
            dropped: None,
            watching: false,
            request: vec![],
            answered: false,
            tls: crate::tls::PORTS
                .contains(&port)
                .then(|| crate::tls::Server::new(port)),
            bytes_in: 0,
            bytes_out: 0,
            probe_at: None,
        });
        response.replies.push(frame(
            guest_mac,
            host,
            (port, guest_port),
            (iss, connection.guest_next),
            SYN | ACK,
            window,
            Some(OUR_MSS),
            b"",
        ));
        response.lines.push(format!(
            "tcp syn to {} from {guest_port} -> syn-ack (guest mss {mss}){}",
            at(host, port),
            if retransmitted { ", again" } else { "" }
        ));
    }

    /// Probes every closed guest window that data waits on, each
    /// [`PERSIST_MS`] (RFC 9293 3.8.6.1): the guest's window update may
    /// have been lost. The probe is empty and one below the window, so the
    /// guest drops it and answers with an ACK carrying its window. `now`
    /// is in milliseconds.
    pub fn persist(&mut self, now: u64) -> Response {
        let mut response = Response::default();
        for (&guest_port, connection) in &mut self.connections {
            let waiting = connection.guest_window == 0
                && !connection.outbox.is_empty()
                && connection.our_next == connection.our_una;
            match connection.probe_at {
                _ if !waiting => connection.probe_at = None,
                None => connection.probe_at = Some(now + PERSIST_MS),
                Some(at) if now >= at => {
                    response.replies.push(frame(
                        connection.guest_mac,
                        connection.host,
                        connection.ports(guest_port),
                        (connection.our_next.wrapping_sub(1), connection.guest_next),
                        ACK,
                        OUR_WINDOW,
                        None,
                        b"",
                    ));
                    response.lines.push(format!(
                        "tcp zero-window: probed the guest (port {})",
                        connection.port
                    ));
                    connection.probe_at = Some(now + PERSIST_MS);
                }
                Some(_) => {}
            }
        }
        response
    }

    /// Sends what the guest's window allows; true if it sent anything.
    fn flush(connection: &mut Connection, guest_port: u16, response: &mut Response) -> bool {
        let mut sent = false;
        // The handshake's ACK (our SYN acknowledged) starts nothing more.
        loop {
            let in_flight = connection.our_next.wrapping_sub(connection.our_una) as usize;
            let room = (connection.guest_window as usize).saturating_sub(in_flight);
            let n = connection.outbox.len().min(room).min(connection.guest_mss);
            if n == 0 {
                break;
            }
            let data: Vec<u8> = connection.outbox.drain(..n).collect();
            response.replies.push(frame(
                connection.guest_mac,
                connection.host,
                connection.ports(guest_port),
                (connection.our_next, connection.guest_next),
                ACK | PSH,
                OUR_WINDOW,
                None,
                &data,
            ));
            connection.our_next = connection.our_next.wrapping_add(n as u32);
            connection.bytes_out += n;
            sent = true;
        }
        if connection.port == BULK
            && connection.outbox.is_empty()
            && !connection.fin_sent
            && connection.fin_queued
        {
            response
                .lines
                .push(format!("tcp bulk: {} bytes sent", connection.bytes_out));
        }
        if connection.outbox.is_empty() && connection.fin_queued && !connection.fin_sent {
            response.replies.push(frame(
                connection.guest_mac,
                connection.host,
                connection.ports(guest_port),
                (connection.our_next, connection.guest_next),
                FIN | ACK,
                OUR_WINDOW,
                None,
                b"",
            ));
            connection.our_next = connection.our_next.wrapping_add(1);
            connection.fin_sent = true;
            sent = true;
        }
        sent
    }
}

#[cfg(test)]
mod tests {
    use net_stack::tcp::{self, Connection as Guest, State};

    use super::*;
    use crate::ip::{FAR_IP, PEER_IP};

    const GUEST_MAC: [u8; 6] = [0x52, 0x54, 0, 0x12, 0x34, 0x56];

    /// Runs the guest's own TCP against the endpoint: frames both ways
    /// until neither side has anything to send. Returns the peer's log.
    struct Link {
        endpoint: Endpoint,
        guest: Guest,
        log: Vec<String>,
        received: Vec<u8>,
        now: u64,
        read: bool,
        /// The address the guest connects to.
        host: [u8; 4],
    }

    impl Link {
        fn new(port: u16) -> Self {
            Self::to(PEER_IP, port)
        }

        fn to(host: [u8; 4], port: u16) -> Self {
            let mut guest = Guest::new();
            guest.open(
                tcp::Endpoints {
                    local: (GUEST_IP, 50000),
                    remote: (host, port),
                },
                1000,
            );
            Self {
                endpoint: Endpoint::default(),
                guest,
                log: vec![],
                received: vec![],
                now: 0,
                read: true,
                host,
            }
        }

        /// Exchanges segments until both sides are quiet.
        fn settle(&mut self) {
            for _ in 0..200 {
                let mut out = [0u8; tcp::MAX_SEGMENT];
                let mut quiet = true;
                while let Some(length) = self.guest.poll(self.now, &mut out) {
                    quiet = false;
                    let packet = ipv4(GUEST_IP, self.host, 6, &out[..length]);
                    let response = self.endpoint.respond(GUEST_MAC, &packet);
                    self.log.extend(response.lines);
                    for reply in response.replies {
                        let packet = &reply[14..];
                        assert_eq!(&packet[12..16], &self.host, "from the host connected to");
                        if let Ok(segment) = tcp::parse(self.host, GUEST_IP, &packet[20..]) {
                            self.guest.receive(&segment, self.now);
                        } else {
                            panic!("the peer sent a bad segment");
                        }
                    }
                }
                if self.read {
                    let mut buffer = [0u8; 4096];
                    let n = self.guest.peek(&mut buffer);
                    self.received.extend_from_slice(&buffer[..n]);
                    self.guest.consume(n);
                    if n > 0 {
                        quiet = false;
                    }
                }
                if quiet {
                    return;
                }
            }
        }

        /// Lets time pass to the guest's next timer.
        fn tick(&mut self) {
            if let Some(at) = self.guest.next_deadline() {
                self.now = at;
            }
            self.settle();
        }
    }

    #[test]
    fn echo_round_trips_and_closes() {
        let mut link = Link::new(ECHO);
        link.settle();
        assert_eq!(link.guest.state(), State::Established);
        let data: Vec<u8> = (0..3000).map(|i| (i % 7) as u8).collect();
        assert_eq!(link.guest.send(&data), 3000);
        link.guest.shutdown();
        link.settle();
        assert_eq!(link.received, data);
        assert!(link.guest.at_end());
        link.tick();
        assert_eq!(link.guest.state(), State::Closed);
        assert!(
            link.log
                .iter()
                .any(|line| line.starts_with("tcp closed (port 7, 3000 bytes in, 3000 out)")),
            "{:?}",
            link.log
        );
        assert!(
            !link.log.iter().any(|line| line.starts_with("bad")),
            "{:?}",
            link.log
        );
    }

    #[test]
    fn the_lossy_port_makes_the_guest_retransmit() {
        let mut link = Link::new(LOSSY);
        link.settle();
        link.guest.send(b"lost once");
        link.settle();
        assert!(link.received.is_empty());
        link.tick();
        assert_eq!(link.received, b"lost once");
        assert_eq!(link.guest.counters().retransmissions, 1);
        assert!(
            link.log
                .contains(&"tcp lossy: dropped seq 0 len 9".to_string())
        );
        assert!(
            link.log
                .contains(&"tcp lossy: retransmission seq 0 len 9".to_string())
        );
    }

    #[test]
    fn bulk_respects_the_guests_window() {
        let mut link = Link::new(BULK);
        link.read = false;
        link.settle();
        assert_eq!(link.guest.readable(), tcp::BUFFER);
        assert!(
            link.log.contains(&"tcp window 0 from guest".to_string()),
            "{:?}",
            link.log
        );
        link.read = true;
        for _ in 0..20 {
            link.settle();
            if link.guest.at_end() {
                break;
            }
        }
        let expected: Vec<u8> = (0..BULK_BYTES).map(|i| (i % 251) as u8).collect();
        assert_eq!(link.received, expected);
        assert!(link.log.contains(&"tcp window open from guest".to_string()));
        assert!(link.log.contains(&"tcp bulk: 10000 bytes sent".to_string()));
    }

    #[test]
    fn a_lost_window_update_is_recovered_by_a_probe() {
        let mut link = Link::new(BULK);
        link.read = false;
        link.settle();
        assert!(link.log.contains(&"tcp window 0 from guest".to_string()));
        // The guest reads everything, but its window update is lost.
        let mut buffer = [0u8; 8192];
        let n = link.guest.peek(&mut buffer);
        link.received.extend_from_slice(&buffer[..n]);
        link.guest.consume(n);
        let mut out = [0u8; tcp::MAX_SEGMENT];
        assert!(link.guest.poll(link.now, &mut out).is_some());
        assert!(link.guest.poll(link.now, &mut out).is_none());
        // The peer waits a full interval, then probes.
        assert!(link.endpoint.persist(0).replies.is_empty());
        assert!(link.endpoint.persist(PERSIST_MS - 1).replies.is_empty());
        let probe = link.endpoint.persist(PERSIST_MS);
        assert_eq!(probe.lines, ["tcp zero-window: probed the guest (port 19)"]);
        let invalid = link.guest.counters().invalid;
        for reply in probe.replies {
            let segment = tcp::parse(PEER_IP, GUEST_IP, &reply[34..]).expect("a valid probe");
            assert!(segment.payload.is_empty());
            link.guest.receive(&segment, link.now);
        }
        assert_eq!(link.guest.counters().invalid, invalid + 1);
        // The guest's answer reopens the window, and the transfer ends.
        link.read = true;
        link.settle();
        let expected: Vec<u8> = (0..BULK_BYTES).map(|i| (i % 251) as u8).collect();
        assert_eq!(link.received, expected);
        assert!(link.log.contains(&"tcp window open from guest".to_string()));
        assert!(link.endpoint.persist(10 * PERSIST_MS).replies.is_empty());
    }

    #[test]
    fn refusals_resets_silence_and_invalid_segments() {
        let mut refused = Link::new(9999);
        refused.settle();
        assert_eq!(refused.guest.error(), Some(tcp::Error::Refused));
        let mut reset = Link::new(RESET);
        reset.settle();
        reset.guest.send(b"x");
        reset.settle();
        assert_eq!(reset.guest.error(), Some(tcp::Error::Reset));
        let mut silent = Link::new(SILENT);
        silent.settle();
        assert_eq!(silent.guest.state(), State::SynSent);
        assert_eq!(silent.log, ["tcp syn to 2002: ignored"]);
        let mut invalid = Link::new(INVALID);
        invalid.settle();
        invalid.guest.send(b"go");
        invalid.settle();
        assert_eq!(invalid.received, b"ok\n");
        assert!(invalid.guest.at_end());
        // All four were dropped and counted; the guest answers with an ACK
        // (its acknowledgements of one burst coalesce).
        assert_eq!(invalid.guest.counters().invalid, 4);
        let acks = invalid
            .log
            .iter()
            .filter(|line| line.starts_with("tcp ack from guest"))
            .count();
        assert!(acks >= 1, "{:?}", invalid.log);
        let mut zero = Link::new(ZERO_WINDOW);
        zero.settle();
        zero.guest.send(b"stuck");
        zero.settle();
        assert_eq!(
            zero.guest.counters().bytes_sent,
            0,
            "nothing fits a zero window"
        );
        // Probes are refused until the guest gives up.
        while zero.guest.state() != State::Closed {
            zero.tick();
        }
        assert_eq!(zero.guest.error(), Some(tcp::Error::TimedOut));
        let probes = zero
            .log
            .iter()
            .filter(|line| line.starts_with("tcp zero-window: probe"))
            .count();
        assert_eq!(probes, 1 + tcp::MAX_RETRIES as usize);
    }

    #[test]
    fn http_over_the_guests_tcp() {
        http_from(PEER_IP, "http://peer.axiom.test/big.bin", "/big.bin");
    }

    #[test]
    fn the_far_host_serves_http_and_refuses_other_ports() {
        let log = http_from(
            FAR_IP,
            "http://far.axiom.test/big.bin",
            "/big.bin to 192.0.2.80",
        );
        assert!(
            log.iter()
                .any(|line| line.starts_with("tcp syn to 192.0.2.80:80 from 50000 -> syn-ack")),
            "{log:?}"
        );
        let mut refused = Link::to(FAR_IP, 9999);
        refused.settle();
        assert_eq!(refused.guest.error(), Some(tcp::Error::Refused));
        assert_eq!(refused.log, ["tcp syn to 192.0.2.80:9999: refused"]);
    }

    /// Fetches `url` from `host` with the guest's TCP and `http-client`;
    /// checks the body and the peer's line for `what`, and returns the log.
    fn http_from(host: [u8; 4], url: &str, what: &str) -> Vec<String> {
        let mut link = Link::to(host, HTTP);
        link.settle();
        let mut request = [0u8; 512];
        let url = http_client::parse_url(url).unwrap();
        let n = http_client::write_request(&mut request, &url).unwrap();
        link.guest.send(&request[..n]);
        for _ in 0..40 {
            link.settle();
            if link.guest.at_end() {
                break;
            }
        }
        let mut parser = http_client::Parser::new(1 << 20);
        let mut body = Vec::new();
        let mut sink = |event: http_client::Event<'_>| {
            if let http_client::Event::Data(data) = event {
                body.extend_from_slice(data);
            }
            true
        };
        parser.feed(&link.received, &mut sink).unwrap();
        parser.finish(&mut sink).unwrap();
        assert_eq!(body, crate::http::big());
        assert!(
            link.log
                .contains(&format!("http GET {what} -> 200 (20061 bytes)")),
            "{:?}",
            link.log
        );
        link.log
    }

    #[test]
    fn bad_guest_segments_are_reported() {
        let mut endpoint = Endpoint::default();
        let mut segment = vec![
            0xc3, 0x50, 0, 7, 0, 0, 0, 1, 0, 0, 0, 0, 0x50, SYN, 0x10, 0, 0, 0, 0, 0,
        ];
        segment[16] = 0x12;
        let response = endpoint.respond(GUEST_MAC, &ipv4(GUEST_IP, PEER_IP, 6, &segment));
        assert_eq!(response.lines, ["bad tcp from the guest: checksum"]);
    }
}
