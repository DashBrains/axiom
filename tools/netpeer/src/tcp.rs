//! The peer's TCP endpoint: `10.0.2.2` accepts connections from the guest
//! on scripted ports, and so does the far host behind its router
//! ([`crate::ip::FAR_IP`]), whose log lines name it (`tcp syn to
//! 192.0.2.80:80 …`, `http GET /p to 192.0.2.80 -> …`). It never
//! retransmits (the guest drops nothing it should take: the peer respects
//! its window), and it checks every guest segment (checksum, flags,
//! sequence numbers). A closed guest window that data waits on is probed
//! every [`PERSIST_MS`] ([`Endpoint::persist`]), since the guest's update
//! may be lost.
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
use std::fmt;

use crate::http::{self, Served};
use crate::ip::{
    Addresses, GUEST_IP, Ipv4, PEER_IP, PROTOCOL_TCP, Response, TYPE_IPV4, bad_line, ethernet,
    ip_text, ipv4, serves, to,
};
use crate::tls;
use crate::wire::{Reader, wire_u32};

const ECHO: u16 = 7;
const BULK: u16 = 19;
const LOSSY: u16 = 2000;
const RESET: u16 = 2001;
const SILENT: u16 = 2002;
const INVALID: u16 = 2003;
const ZERO_WINDOW: u16 = 2004;
const HTTP: u16 = 80;
/// Bytes the bulk port sends.
const BULK_BYTES: usize = 10_000;
const FIN: u8 = 0x01;
const SYN: u8 = 0x02;
const RST: u8 = 0x04;
const PSH: u8 = 0x08;
const ACK: u8 = 0x10;
const OUR_WINDOW: u16 = 8192;
/// Milliseconds between probes of a closed guest window.
const PERSIST_MS: u64 = 1000;
const OUR_MSS: u16 = 1460;
/// The guest's MSS when its SYN carries no option (RFC 9293 3.7.1).
const DEFAULT_MSS: u16 = 536;
const HEADER_LEN: usize = 20;
/// The data offset byte of a header without options, and with the MSS.
const OFFSET_PLAIN: u8 = 0x50;
const OFFSET_WITH_MSS: u8 = 0x60;
const MSS_OPTION: [u8; 2] = [2, 4];

/// A port as log lines show it: alone for the peer, with the far host's
/// address for it.
fn at(host: [u8; 4], port: u16) -> String {
    match host == PEER_IP {
        true => port.to_string(),
        false => format!("{}:{port}", ip_text(host)),
    }
}

/// Whether the endpoint accepts connections on `port`.
fn is_served(port: u16) -> bool {
    let scripted = matches!(
        port,
        ECHO | BULK | LOSSY | RESET | INVALID | ZERO_WINDOW | HTTP
    );

    scripted || tls::PORTS.contains(&port)
}

/// Why a guest's segment failed a check.
enum SegmentError {
    Short,
    DataOffset,
    Checksum,
    Flags(u8),
    Options,
    Addresses,
}

impl fmt::Display for SegmentError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Short => f.write_str("short"),
            Self::DataOffset => f.write_str("data offset"),
            Self::Checksum => f.write_str("checksum"),
            Self::Flags(flags) => write!(f, "flags {flags:#x}"),
            Self::Options => f.write_str("options"),
            Self::Addresses => f.write_str("addresses"),
        }
    }
}

/// The fixed fields of a TCP header.
struct Header {
    source_port: u16,
    port: u16,
    seq: u32,
    ack: u32,
    offset: u8,
    flags: u8,
    window: u16,
}

impl Header {
    fn read(reader: &mut Reader<'_>) -> Option<Self> {
        let header = Self {
            source_port: reader.u16()?,
            port: reader.u16()?,
            seq: reader.u32()?,
            ack: reader.u32()?,
            offset: reader.u8()?,
            flags: reader.u8()?,
            window: reader.u16()?,
        };
        // The checksum and the urgent pointer.
        reader.take(4)?;

        Some(header)
    }
}

/// A guest segment, parsed and checked, with where it came from and went.
struct Segment<'a> {
    guest_mac: [u8; 6],
    /// The address the guest connected to: the peer or the far host.
    host: [u8; 4],
    source_port: u16,
    port: u16,
    seq: u32,
    ack: u32,
    flags: u8,
    window: u16,
    mss: Option<u16>,
    payload: &'a [u8],
}

impl<'a> Segment<'a> {
    fn parse(guest_mac: [u8; 6], packet: &Ipv4<'a>) -> Result<Self, SegmentError> {
        let mut reader = Reader::new(packet.payload);
        let header = Header::read(&mut reader).ok_or(SegmentError::Short)?;

        let header_len = usize::from(header.offset >> 4) * 4;
        let option_len = header_len
            .checked_sub(HEADER_LEN)
            .ok_or(SegmentError::DataOffset)?;
        let options = reader.take(option_len).ok_or(SegmentError::DataOffset)?;

        let checksum = packet
            .addresses
            .transport_checksum(PROTOCOL_TCP, packet.payload);
        if checksum != 0 {
            return Err(SegmentError::Checksum);
        }

        let flags = header.flags;
        if flags & (SYN | FIN) == SYN | FIN || flags & !(FIN | SYN | RST | PSH | ACK) != 0 {
            return Err(SegmentError::Flags(flags));
        }

        let mss = match *options {
            [] => None,
            [2, 4, high, low, ..] => Some(u16::from_be_bytes([high, low])),
            _ => return Err(SegmentError::Options),
        };

        let host = packet.addresses.destination;
        if packet.addresses.source != GUEST_IP || !serves(host) {
            return Err(SegmentError::Addresses);
        }

        Ok(Self {
            guest_mac,
            host,
            source_port: header.source_port,
            port: header.port,
            seq: header.seq,
            ack: header.ack,
            flags,
            window: header.window,
            mss,
            payload: reader.rest(),
        })
    }
}

/// A segment from `host` (the peer or the far host) to the guest.
struct Outgoing<'a> {
    guest_mac: [u8; 6],
    host: [u8; 4],
    /// The host's port, then the guest's.
    ports: (u16, u16),
    seq: u32,
    ack: u32,
    flags: u8,
    window: u16,
    mss: Option<u16>,
    payload: &'a [u8],
}

impl Outgoing<'_> {
    /// The segment as a frame, with its checksums.
    fn to_frame(&self) -> Vec<u8> {
        let offset = match self.mss {
            Some(_) => OFFSET_WITH_MSS,
            None => OFFSET_PLAIN,
        };

        let mut segment = self.ports.0.to_be_bytes().to_vec();
        segment.extend_from_slice(&self.ports.1.to_be_bytes());
        segment.extend_from_slice(&self.seq.to_be_bytes());
        segment.extend_from_slice(&self.ack.to_be_bytes());
        segment.extend_from_slice(&[offset, self.flags]);
        segment.extend_from_slice(&self.window.to_be_bytes());
        segment.extend_from_slice(&[0, 0, 0, 0]);
        if let Some(mss) = self.mss {
            segment.extend_from_slice(&MSS_OPTION);
            segment.extend_from_slice(&mss.to_be_bytes());
        }
        segment.extend_from_slice(self.payload);

        let addresses = Addresses::to_guest(self.host);
        let sum = addresses.transport_checksum(PROTOCOL_TCP, &segment);
        segment[16..18].copy_from_slice(&sum.to_be_bytes());

        let packet = ipv4(addresses, PROTOCOL_TCP, &segment);

        ethernet(self.guest_mac, TYPE_IPV4, &packet)
    }
}

/// The first sequence number the peer uses on `port`.
fn initial_sequence(port: u16) -> u32 {
    0x1000_0000u32.wrapping_add(u32::from(port) << 16)
}

/// What a segment did to its connection.
#[derive(PartialEq, Eq)]
enum Outcome {
    Open,
    Closed,
}

/// What became of a segment's data.
enum Delivery {
    /// Taken, or already had: acknowledge what we have.
    Acknowledge,
    /// Dropped without an acknowledgement.
    Dropped,
    /// Answered with a reset: the connection is gone.
    Reset,
}

/// One connection, keyed by the guest's port.
struct Connection {
    port: u16,
    guest_port: u16,
    guest_mac: [u8; 6],
    /// The address the guest connected to: the peer or the far host.
    host: [u8; 4],
    /// The next byte expected from the guest.
    guest_next: u32,
    our_next: u32,
    our_una: u32,
    guest_window: usize,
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
    tls: Option<tls::Server>,
    bytes_in: usize,
    bytes_out: usize,
    /// When to probe the guest's closed window next ([`Endpoint::persist`]).
    probe_at: Option<u64>,
}

impl Connection {
    fn new(syn: &Segment<'_>) -> Self {
        let port = syn.port;
        let iss = initial_sequence(port);
        let outbox = match port {
            BULK => http::pattern(BULK_BYTES),
            _ => vec![],
        };

        Self {
            port,
            guest_port: syn.source_port,
            guest_mac: syn.guest_mac,
            host: syn.host,
            guest_next: syn.seq.wrapping_add(1),
            our_next: iss.wrapping_add(1),
            our_una: iss,
            guest_window: usize::from(syn.window),
            guest_mss: usize::from(syn.mss.unwrap_or(DEFAULT_MSS)),
            outbox,
            fin_queued: port == BULK,
            fin_sent: false,
            guest_fin: false,
            dropped: None,
            watching: false,
            request: vec![],
            answered: false,
            tls: tls::PORTS.contains(&port).then(|| tls::Server::new(port)),
            bytes_in: 0,
            bytes_out: 0,
            probe_at: None,
        }
    }

    /// A bare ACK of what the guest sent; callers change what differs.
    fn outgoing<'a>(&self) -> Outgoing<'a> {
        Outgoing {
            guest_mac: self.guest_mac,
            host: self.host,
            ports: (self.port, self.guest_port),
            seq: self.our_next,
            ack: self.guest_next,
            flags: ACK,
            window: OUR_WINDOW,
            mss: None,
            payload: &[],
        }
    }

    /// Handles a segment for this connection that is not a SYN.
    fn receive(&mut self, segment: &Segment<'_>, response: &mut Response) -> Outcome {
        if segment.flags & RST != 0 {
            response
                .lines
                .push(format!("tcp rst from guest (port {})", self.port));

            return Outcome::Closed;
        }
        if self.watching {
            response.lines.push(format!(
                "tcp ack from guest (port {}) seq {} ack {} flags {:#x}",
                self.port,
                segment.seq.wrapping_sub(self.guest_next),
                segment.ack.wrapping_sub(self.our_una),
                segment.flags
            ));
        }
        if segment.flags & ACK == 0 {
            response.lines.push(bad_line("tcp", "no ACK"));

            return Outcome::Open;
        }

        self.take_ack_and_window(segment, response);

        let mut acknowledge = false;
        if !segment.payload.is_empty() {
            if self.port == ZERO_WINDOW {
                self.refuse_probe(segment, response);

                return Outcome::Open;
            }
            match self.take_payload(segment, response) {
                Delivery::Acknowledge => acknowledge = true,
                Delivery::Dropped => return Outcome::Open,
                Delivery::Reset => return Outcome::Closed,
            }
        }
        acknowledge |= self.take_fin(segment, response);

        let sent = self.flush(response);
        if acknowledge && !sent {
            response.replies.push(self.outgoing().to_frame());
        }

        // Both FINs sent and ours acknowledged: done.
        if self.guest_fin && self.fin_sent && self.our_una == self.our_next {
            response.lines.push(format!(
                "tcp closed (port {}, {} bytes in, {} out)",
                self.port, self.bytes_in, self.bytes_out
            ));

            return Outcome::Closed;
        }

        Outcome::Open
    }

    /// The guest's acknowledgement and window.
    fn take_ack_and_window(&mut self, segment: &Segment<'_>, response: &mut Response) {
        let acknowledged = segment.ack.wrapping_sub(self.our_una);
        if acknowledged <= self.our_next.wrapping_sub(self.our_una) {
            self.our_una = segment.ack;
        } else {
            response
                .lines
                .push(bad_line("tcp", "acknowledges unsent data"));
        }

        let window = usize::from(segment.window);
        if window == 0 && self.guest_window != 0 {
            response.lines.push("tcp window 0 from guest".to_string());
        } else if window != 0 && self.guest_window == 0 && self.bytes_out > 0 {
            response
                .lines
                .push("tcp window open from guest".to_string());
        }
        self.guest_window = window;
    }

    /// A probe of the zero-window port's closed window: refused, the window
    /// still 0.
    fn refuse_probe(&self, segment: &Segment<'_>, response: &mut Response) {
        response.lines.push(format!(
            "tcp zero-window: probe of {} refused",
            segment.payload.len()
        ));
        response.replies.push(
            Outgoing {
                window: 0,
                ..self.outgoing()
            }
            .to_frame(),
        );
    }

    fn take_payload(&mut self, segment: &Segment<'_>, response: &mut Response) -> Delivery {
        // Already had it (or a gap): acknowledge what we have.
        if segment.seq != self.guest_next {
            return Delivery::Acknowledge;
        }

        let payload = segment.payload;
        if self.port == LOSSY && self.dropped.is_none() {
            self.dropped = Some(segment.seq);
            response
                .lines
                .push(format!("tcp lossy: dropped seq 0 len {}", payload.len()));

            return Delivery::Dropped;
        }
        if self.dropped == Some(segment.seq) {
            response.lines.push(format!(
                "tcp lossy: retransmission seq 0 len {}",
                payload.len()
            ));
        }
        self.guest_next = self.guest_next.wrapping_add(wire_u32(payload.len()));
        self.bytes_in += payload.len();

        match self.port {
            ECHO | LOSSY => self.outbox.extend_from_slice(payload),
            HTTP if !self.answered => self.take_http(payload, response),
            port if tls::PORTS.contains(&port) => self.take_tls(payload, response),
            RESET => {
                response.replies.push(
                    Outgoing {
                        ack: 0,
                        flags: RST,
                        window: 0,
                        ..self.outgoing()
                    }
                    .to_frame(),
                );
                response.lines.push("tcp reset: sent rst".to_string());

                return Delivery::Reset;
            }
            INVALID if !self.watching => self.send_invalid(response),
            _ => {}
        }

        Delivery::Acknowledge
    }

    fn take_http(&mut self, payload: &[u8], response: &mut Response) {
        self.request.extend_from_slice(payload);
        let Some(head) = http::request_head(&self.request) else {
            return;
        };
        self.answered = true;

        match http::serve(head) {
            Served::Answered(answer) => {
                response.lines.push(format!(
                    "http GET {}{} -> {} ({} bytes)",
                    answer.path,
                    to(self.host),
                    answer.status(),
                    answer.bytes.len()
                ));
                self.outbox.extend_from_slice(&answer.bytes);
                self.fin_queued = true;
            }
            Served::Silent { path } => response.lines.push(format!("http GET {path} -> no answer")),
            Served::Refused(error) => response
                .lines
                .push(format!("bad http from the guest: {error}")),
        }
    }

    fn take_tls(&mut self, payload: &[u8], response: &mut Response) {
        let Some(server) = self.tls.as_mut() else {
            return;
        };
        let output = server.receive(payload);
        response.lines.extend(output.lines);
        self.outbox.extend_from_slice(&output.bytes);
        self.fin_queued |= output.close;
    }

    /// The invalid port's four segments the guest must drop: data far
    /// outside its window, a RST outside it, an ACK of data never sent, and
    /// a RST in the window but not at its edge. Then a valid `ok` and FIN.
    fn send_invalid(&mut self, response: &mut Response) {
        let our_next = self.our_next;
        response.replies.extend(
            [
                Outgoing {
                    seq: our_next.wrapping_add(100_000),
                    payload: b"bogus",
                    ..self.outgoing()
                },
                Outgoing {
                    seq: our_next.wrapping_add(50_000),
                    ack: 0,
                    flags: RST,
                    window: 0,
                    ..self.outgoing()
                },
                Outgoing {
                    ack: self.guest_next.wrapping_add(1),
                    ..self.outgoing()
                },
                Outgoing {
                    seq: our_next.wrapping_add(10),
                    ack: 0,
                    flags: RST,
                    window: 0,
                    ..self.outgoing()
                },
            ]
            .map(|segment| segment.to_frame()),
        );
        response
            .lines
            .push("tcp invalid: sent 4 invalid segments".to_string());
        self.watching = true;
        self.outbox.extend_from_slice(b"ok\n");
        self.fin_queued = true;
    }

    /// Takes the guest's FIN if it follows its data; true if it did, and
    /// so needs an acknowledgement.
    fn take_fin(&mut self, segment: &Segment<'_>, response: &mut Response) -> bool {
        let fin_seq = segment.seq.wrapping_add(wire_u32(segment.payload.len()));
        if segment.flags & FIN == 0 || fin_seq != self.guest_next || self.guest_fin {
            return false;
        }

        self.guest_next = self.guest_next.wrapping_add(1);
        self.guest_fin = true;
        response
            .lines
            .push(format!("tcp fin from guest (port {})", self.port));
        if matches!(self.port, ECHO | LOSSY) {
            self.fin_queued = true;
        }
        // A guest that refuses a certificate just closes.
        if let Some(line) = self.tls.as_ref().and_then(tls::Server::closed) {
            response.lines.push(line);
            self.fin_queued = true;
        }

        true
    }

    /// Probes the guest's closed window if data has waited on it for
    /// [`PERSIST_MS`].
    fn probe(&mut self, now: u64, response: &mut Response) {
        let waiting =
            self.guest_window == 0 && !self.outbox.is_empty() && self.our_next == self.our_una;

        match self.probe_at {
            _ if !waiting => self.probe_at = None,
            None => self.probe_at = Some(now + PERSIST_MS),
            Some(at) if now >= at => {
                response.replies.push(
                    Outgoing {
                        seq: self.our_next.wrapping_sub(1),
                        ..self.outgoing()
                    }
                    .to_frame(),
                );
                response.lines.push(format!(
                    "tcp zero-window: probed the guest (port {})",
                    self.port
                ));
                self.probe_at = Some(now + PERSIST_MS);
            }
            Some(_) => {}
        }
    }

    /// Sends what the guest's window allows; true if it sent anything.
    fn flush(&mut self, response: &mut Response) -> bool {
        let mut sent = false;

        loop {
            let in_flight =
                usize::try_from(self.our_next.wrapping_sub(self.our_una)).unwrap_or(usize::MAX);
            let room = self.guest_window.saturating_sub(in_flight);
            let length = self.outbox.len().min(room).min(self.guest_mss);
            if length == 0 {
                break;
            }

            let data: Vec<u8> = self.outbox.drain(..length).collect();
            response.replies.push(
                Outgoing {
                    flags: ACK | PSH,
                    payload: &data,
                    ..self.outgoing()
                }
                .to_frame(),
            );
            self.our_next = self.our_next.wrapping_add(wire_u32(length));
            self.bytes_out += length;
            sent = true;
        }

        let drained = self.outbox.is_empty() && self.fin_queued && !self.fin_sent;
        if self.port == BULK && drained {
            response
                .lines
                .push(format!("tcp bulk: {} bytes sent", self.bytes_out));
        }
        if drained {
            response.replies.push(
                Outgoing {
                    flags: FIN | ACK,
                    ..self.outgoing()
                }
                .to_frame(),
            );
            self.our_next = self.our_next.wrapping_add(1);
            self.fin_sent = true;
            sent = true;
        }

        sent
    }
}

#[derive(Default)]
pub(crate) struct Endpoint {
    connections: HashMap<u16, Connection>,
}

impl Endpoint {
    /// Handles a TCP packet from the guest (its IPv4 header checked).
    pub(crate) fn respond(&mut self, guest_mac: [u8; 6], packet: &Ipv4<'_>) -> Response {
        let segment = match Segment::parse(guest_mac, packet) {
            Ok(segment) => segment,
            Err(error) => return Response::bad("tcp", error),
        };
        if segment.flags & SYN != 0 {
            return self.syn(&segment);
        }

        let guest_port = segment.source_port;
        let mut response = Response::default();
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

        if connection.receive(&segment, &mut response) == Outcome::Closed {
            self.connections.remove(&guest_port);
        }

        response
    }

    fn syn(&mut self, segment: &Segment<'_>) -> Response {
        let port = segment.port;
        let guest_port = segment.source_port;
        let host = segment.host;
        if segment.flags & ACK != 0 {
            return Response::bad("tcp", "SYN with ACK");
        }
        if port == SILENT {
            return Response::line(format!("tcp syn to {port}: ignored"));
        }
        if !is_served(port) {
            return Self::refuse(segment);
        }

        let retransmitted = self.connections.contains_key(&guest_port);
        let connection = self
            .connections
            .entry(guest_port)
            .or_insert_with(|| Connection::new(segment));
        let window = match port {
            ZERO_WINDOW => 0,
            _ => OUR_WINDOW,
        };
        let syn_ack = Outgoing {
            guest_mac: segment.guest_mac,
            host,
            ports: (port, guest_port),
            seq: initial_sequence(port),
            ack: connection.guest_next,
            flags: SYN | ACK,
            window,
            mss: Some(OUR_MSS),
            payload: &[],
        };
        let again = if retransmitted { ", again" } else { "" };
        let guest_mss = segment.mss.unwrap_or(DEFAULT_MSS);

        Response {
            replies: vec![syn_ack.to_frame()],
            lines: vec![format!(
                "tcp syn to {} from {guest_port} -> syn-ack (guest mss {guest_mss}){again}",
                at(host, port)
            )],
            ..Response::default()
        }
    }

    /// The reset for a SYN to a port nothing listens on.
    fn refuse(syn: &Segment<'_>) -> Response {
        let refusal = Outgoing {
            guest_mac: syn.guest_mac,
            host: syn.host,
            ports: (syn.port, syn.source_port),
            seq: 0,
            ack: syn.seq.wrapping_add(1),
            flags: RST | ACK,
            window: 0,
            mss: None,
            payload: &[],
        };

        Response {
            replies: vec![refusal.to_frame()],
            lines: vec![format!("tcp syn to {}: refused", at(syn.host, syn.port))],
            ..Response::default()
        }
    }

    /// Probes every closed guest window that data waits on, each
    /// [`PERSIST_MS`] (RFC 9293 3.8.6.1): the guest's window update may
    /// have been lost. The probe is empty and one below the window, so the
    /// guest drops it and answers with an ACK carrying its window. `now`
    /// is in milliseconds.
    pub(crate) fn persist(&mut self, now: u64) -> Response {
        let mut response = Response::default();
        for connection in self.connections.values_mut() {
            connection.probe(now, &mut response);
        }

        response
    }
}

#[cfg(test)]
mod tests {
    use net_stack::tcp::{self, Connection as Guest, State};

    use super::*;
    use crate::ip::{FAR_IP, guest_ipv4};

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
                    let addresses = Addresses {
                        source: GUEST_IP,
                        destination: self.host,
                    };
                    let packet = guest_ipv4(addresses, PROTOCOL_TCP, &out[..length]);
                    let packet = Ipv4::from_guest(&packet).unwrap();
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
        let data: Vec<u8> = (0..7).cycle().take(3000).collect();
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
        let expected = http::pattern(BULK_BYTES);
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
        let expected = http::pattern(BULK_BYTES);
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
        assert_eq!(probes, 1 + usize::try_from(tcp::MAX_RETRIES).unwrap());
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
        assert_eq!(body, http::big());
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
        let addresses = Addresses {
            source: GUEST_IP,
            destination: PEER_IP,
        };
        let packet = guest_ipv4(addresses, PROTOCOL_TCP, &segment);
        let response = endpoint.respond(GUEST_MAC, &Ipv4::from_guest(&packet).unwrap());
        assert_eq!(response.lines, ["bad tcp from the guest: checksum"]);
    }
}
