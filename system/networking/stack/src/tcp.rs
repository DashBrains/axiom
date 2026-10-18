//! A TCP client (RFC 9293), bounded: one [`Connection`] per active open,
//! with fixed send and receive buffers. Like DHCP and DNS, it sends
//! nothing itself: [`Connection::poll`] writes the next segment and the
//! caller sends it; [`Connection::receive`] takes a parsed segment.
//!
//! - **Segments** ([`parse`]): room for a header (`Truncated`), a data
//!   offset within the segment (`Malformed`, `Truncated`), the checksum
//!   over the IPv4 pseudo-header (`Checksum`), SYN and FIN not together,
//!   and well-formed options (`Malformed`). Only the MSS option is used.
//! - **Opening:** SYN with our MSS (1460); the peer's MSS (536 if absent)
//!   bounds every segment. No simultaneous open, no listening.
//! - **Validation** (RFC 9293 3.10.7): a segment outside the receive
//!   window, or acknowledging data never sent, is dropped and answered
//!   with an ACK; a RST counts only at exactly the next expected sequence
//!   number (any other in-window RST, or a SYN, gets a challenge ACK, RFC
//!   5961). Each such drop is counted `invalid`.
//! - **Receiving:** in order only. Data before `RCV.NXT` is trimmed, data
//!   after it is dropped (and acknowledged again), and data beyond the
//!   buffer's free space is cut; the window advertised is that free space.
//! - **Sending:** what the peer's window and MSS allow, from the send
//!   buffer; data stays there until acknowledged.
//! - **Retransmission:** one timer. When it fires, sending goes back to the
//!   oldest unacknowledged byte (SYN and FIN included); the timeout starts
//!   at [`FIRST_RTO`] and doubles to [`MAX_RTO`]; after [`MAX_RETRIES`]
//!   retransmissions in a row the connection is closed `TimedOut`. An
//!   acknowledgement is taken up to the highest sequence number ever sent,
//!   so data sent before that step back and acknowledged late counts.
//! - **Closing:** FIN after the queued data; `TIME-WAIT` lasts
//!   [`TIME_WAIT`]. A RST ends the connection (`Reset`), or `Refused` while
//!   opening; `abort` sends one.
//! - **A zero window:** while the peer's window is closed and data waits,
//!   a one-byte probe goes out on the retransmission timer, bounded the
//!   same way, so a window that never opens ends `TimedOut`.
//! - **A segment that never left** ([`Connection::not_sent`], say while ARP
//!   resolves): data and FIN come back on the retransmission timer; an ACK
//!   has no timer, so it is due again. Otherwise a lost window update
//!   would leave a peer that does not probe waiting on a closed window.
//! - **Not here:** congestion control beyond the retransmission backoff,
//!   selective acknowledgement, window scaling, timestamps, urgent data.

use core::ops::ControlFlow;

use net_protocol::DropReason;

use crate::ipv4::{PROTOCOL_TCP, checksum_of};
use crate::{Ipv4Address, Ticks};

pub const HEADER: usize = 20;
/// Our MSS: a full Ethernet frame's payload.
pub const MSS: u16 = 1460;
/// The MSS assumed when the peer gives none.
pub const DEFAULT_MSS: u16 = 536;
/// Each direction's buffer.
pub const BUFFER: usize = 4096;
/// The largest segment written: a header, the MSS option, and an MSS.
pub const MAX_SEGMENT: usize = HEADER + 4 + MSS as usize;
/// The first retransmission timeout, in ticks (1 s).
pub const FIRST_RTO: Ticks = 100;
/// The longest retransmission timeout (8 s).
pub const MAX_RTO: Ticks = 800;
/// Retransmissions in a row before giving up.
pub const MAX_RETRIES: u32 = 5;
/// How long `TIME-WAIT` lasts (2 s; there is no listener to protect).
pub const TIME_WAIT: Ticks = 200;

pub const FIN: u8 = 0x01;
pub const SYN: u8 = 0x02;
pub const RST: u8 = 0x04;
pub const PSH: u8 = 0x08;
pub const ACK: u8 = 0x10;

/// `a < b` in sequence space.
fn before(a: u32, b: u32) -> bool {
    (a.wrapping_sub(b) as i32) < 0
}

/// `a <= b < a + n` in sequence space.
fn within(a: u32, b: u32, n: u32) -> bool {
    b.wrapping_sub(a) < n
}

fn pseudo_header(source: Ipv4Address, destination: Ipv4Address, length: usize) -> [u8; 12] {
    let mut out = [0u8; 12];
    out[..4].copy_from_slice(&source);
    out[4..8].copy_from_slice(&destination);
    out[9] = PROTOCOL_TCP;
    out[10..12].copy_from_slice(&(length as u16).to_be_bytes());
    out
}

/// A parsed segment, borrowing its payload.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Segment<'a> {
    pub source_port: u16,
    pub destination_port: u16,
    pub seq: u32,
    pub ack: u32,
    pub flags: u8,
    pub window: u16,
    pub mss: Option<u16>,
    pub payload: &'a [u8],
}

impl Segment<'_> {
    /// Sequence space it occupies: data, and one each for SYN and FIN.
    pub fn length(&self) -> u32 {
        self.payload.len() as u32
            + u32::from(self.flags & SYN != 0)
            + u32::from(self.flags & FIN != 0)
    }
}

pub fn parse(
    source: Ipv4Address,
    destination: Ipv4Address,
    bytes: &[u8],
) -> Result<Segment<'_>, DropReason> {
    let fixed: &[u8; HEADER] = bytes.first_chunk().ok_or(DropReason::Truncated)?;
    let offset = usize::from(fixed[12] >> 4) * 4;
    if offset < HEADER {
        return Err(DropReason::Malformed);
    }
    let options = bytes.get(HEADER..offset).ok_or(DropReason::Truncated)?;
    if checksum_of(&[&pseudo_header(source, destination, bytes.len()), bytes]) != 0 {
        return Err(DropReason::Checksum);
    }
    let flags = fixed[13];
    if flags & (SYN | FIN) == SYN | FIN {
        return Err(DropReason::Malformed);
    }

    let word = |at: usize| u16::from_be_bytes([fixed[at], fixed[at + 1]]);
    let long =
        |at: usize| u32::from_be_bytes([fixed[at], fixed[at + 1], fixed[at + 2], fixed[at + 3]]);

    Ok(Segment {
        source_port: word(0),
        destination_port: word(2),
        seq: long(4),
        ack: long(8),
        flags,
        window: word(14),
        mss: parse_options(options)?,
        payload: bytes.get(offset..).unwrap_or(&[]),
    })
}

/// The MSS option, if any; every option's length is checked.
fn parse_options(mut options: &[u8]) -> Result<Option<u16>, DropReason> {
    let mut mss = None;
    while let Some((&kind, rest)) = options.split_first() {
        match kind {
            0 => break,
            1 => {
                options = rest;
                continue;
            }
            _ => {}
        }
        let (&length, _) = rest.split_first().ok_or(DropReason::Malformed)?;
        let length = usize::from(length);
        if length < 2 {
            return Err(DropReason::Malformed);
        }
        let option = options.get(..length).ok_or(DropReason::Malformed)?;
        match (kind, option) {
            (2, &[_, _, high, low]) => mss = Some(u16::from_be_bytes([high, low])),
            (2, _) => return Err(DropReason::Malformed),
            _ => {}
        }
        options = options.get(length..).unwrap_or(&[]);
    }
    Ok(mss)
}

/// What [`write`] writes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Header {
    pub source_port: u16,
    pub destination_port: u16,
    pub seq: u32,
    pub ack: u32,
    pub flags: u8,
    pub window: u16,
    pub mss: Option<u16>,
}

/// Writes a segment with its checksum; returns its length, or `None` if
/// `out` is too small.
pub fn write(
    out: &mut [u8],
    source: Ipv4Address,
    destination: Ipv4Address,
    header: &Header,
    payload: &[u8],
) -> Option<usize> {
    let options = if header.mss.is_some() { 4 } else { 0 };
    let length = HEADER + options + payload.len();
    let out = out.get_mut(..length)?;

    out[0..2].copy_from_slice(&header.source_port.to_be_bytes());
    out[2..4].copy_from_slice(&header.destination_port.to_be_bytes());
    out[4..8].copy_from_slice(&header.seq.to_be_bytes());
    out[8..12].copy_from_slice(&header.ack.to_be_bytes());
    out[12] = (((HEADER + options) / 4) as u8) << 4;
    out[13] = header.flags;
    out[14..16].copy_from_slice(&header.window.to_be_bytes());
    out[16..20].copy_from_slice(&[0, 0, 0, 0]);
    if let Some(mss) = header.mss {
        out[20..24].copy_from_slice(&[2, 4, (mss >> 8) as u8, mss as u8]);
    }
    out[HEADER + options..].copy_from_slice(payload);

    let sum = checksum_of(&[&pseudo_header(source, destination, length), out]);
    out[16..18].copy_from_slice(&sum.to_be_bytes());
    Some(length)
}

/// A byte ring of `BUFFER` bytes.
struct Ring {
    bytes: [u8; BUFFER],
    start: usize,
    len: usize,
}

impl Ring {
    const EMPTY: Self = Self {
        bytes: [0; BUFFER],
        start: 0,
        len: 0,
    };

    fn free(&self) -> usize {
        BUFFER - self.len
    }

    /// Appends what fits; returns how much did.
    fn push(&mut self, data: &[u8]) -> usize {
        let n = data.len().min(self.free());
        for (i, &byte) in data.iter().take(n).enumerate() {
            self.bytes[(self.start + self.len + i) % BUFFER] = byte;
        }
        self.len += n;
        n
    }

    /// Copies bytes from `offset` into `out`; returns how many.
    fn peek(&self, offset: usize, out: &mut [u8]) -> usize {
        let n = out.len().min(self.len.saturating_sub(offset));
        for (i, slot) in out.iter_mut().take(n).enumerate() {
            *slot = self.bytes[(self.start + offset + i) % BUFFER];
        }
        n
    }

    fn consume(&mut self, n: usize) {
        let n = n.min(self.len);
        self.start = (self.start + n) % BUFFER;
        self.len -= n;
    }
}

/// Where our FIN stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FinState {
    NotQueued,
    /// Requested; it follows the queued data.
    Queued,
    /// Sent at least once, as sequence number `seq`. A retransmission goes
    /// back before it without forgetting it, so an acknowledgement of a FIN
    /// sent before the step back is still recognized.
    Sent {
        seq: u32,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    Closed,
    SynSent,
    Established,
    FinWait1,
    FinWait2,
    Closing,
    TimeWait,
    CloseWait,
    LastAck,
}

/// Why a connection ended abnormally.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// A RST answered the SYN.
    Refused,
    Reset,
    /// Unacknowledged after every retransmission.
    TimedOut,
}

/// A connection's counters.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Counters {
    pub segments_in: u32,
    pub segments_out: u32,
    pub retransmissions: u32,
    /// Segments dropped by validation (window, ACK, RST, SYN, order).
    pub invalid: u32,
    pub bytes_sent: u32,
    pub bytes_received: u32,
}

pub struct Connection {
    state: State,
    local: Ipv4Address,
    local_port: u16,
    remote: Ipv4Address,
    remote_port: u16,
    iss: u32,
    snd_una: u32,
    snd_nxt: u32,
    snd_wnd: u32,
    snd_wl1: u32,
    snd_wl2: u32,
    /// The highest sequence number sent: data below it is a retransmission.
    snd_max: u32,
    mss: u16,
    rcv_nxt: u32,
    /// Bytes from `snd_una` on (after the SYN): unacknowledged, then unsent.
    tx: Ring,
    rx: Ring,
    fin: FinState,
    peer_fin: bool,
    ack_due: bool,
    /// The timer fired with the window closed: send a probe.
    probe_due: bool,
    rto: Ticks,
    retries: u32,
    /// The retransmission timer, or the end of `TIME-WAIT`.
    timer: Option<Ticks>,
    error: Option<Error>,
    counters: Counters,
}

impl Default for Connection {
    fn default() -> Self {
        Self::new()
    }
}

impl Connection {
    /// A closed connection (open it in place: it is large).
    pub const fn new() -> Self {
        Self {
            state: State::Closed,
            local: [0; 4],
            local_port: 0,
            remote: [0; 4],
            remote_port: 0,
            iss: 0,
            snd_una: 0,
            snd_nxt: 0,
            snd_wnd: 0,
            snd_wl1: 0,
            snd_wl2: 0,
            snd_max: 0,
            mss: DEFAULT_MSS,
            rcv_nxt: 0,
            tx: Ring::EMPTY,
            rx: Ring::EMPTY,
            fin: FinState::NotQueued,
            peer_fin: false,
            ack_due: false,
            probe_due: false,
            rto: FIRST_RTO,
            retries: 0,
            timer: None,
            error: None,
            counters: Counters {
                segments_in: 0,
                segments_out: 0,
                retransmissions: 0,
                invalid: 0,
                bytes_sent: 0,
                bytes_received: 0,
            },
        }
    }

    /// Starts an active open from `local:local_port` to `remote:remote_port`
    /// with initial sequence number `iss`. The SYN goes out at the next
    /// `poll`.
    pub fn open(&mut self, local: (Ipv4Address, u16), remote: (Ipv4Address, u16), iss: u32) {
        // Field by field: a fresh `Connection` would be a large temporary.
        self.state = State::SynSent;
        (self.local, self.local_port) = local;
        (self.remote, self.remote_port) = remote;
        self.iss = iss;
        self.snd_una = iss;
        self.snd_nxt = iss;
        self.snd_wnd = 0;
        self.snd_wl1 = 0;
        self.snd_wl2 = 0;
        self.snd_max = iss.wrapping_add(1);
        self.mss = DEFAULT_MSS;
        self.rcv_nxt = 0;
        (self.tx.start, self.tx.len) = (0, 0);
        (self.rx.start, self.rx.len) = (0, 0);
        self.fin = FinState::NotQueued;
        self.peer_fin = false;
        self.ack_due = false;
        self.probe_due = false;
        self.rto = FIRST_RTO;
        self.retries = 0;
        self.timer = None;
        self.error = None;
        self.counters = Counters::default();
    }

    pub fn state(&self) -> State {
        self.state
    }

    pub fn error(&self) -> Option<Error> {
        self.error
    }

    pub fn counters(&self) -> Counters {
        self.counters
    }

    pub fn local_port(&self) -> u16 {
        self.local_port
    }

    pub fn remote(&self) -> (Ipv4Address, u16) {
        (self.remote, self.remote_port)
    }

    /// The MSS segments are bounded by.
    pub fn mss(&self) -> u16 {
        self.mss
    }

    /// Whether `segment` (to `port`, from `from`) belongs here.
    pub fn matches(&self, from: Ipv4Address, segment: &Segment<'_>) -> bool {
        self.state != State::Closed
            && from == self.remote
            && segment.source_port == self.remote_port
            && segment.destination_port == self.local_port
    }

    /// When [`Connection::poll`] next has timed work.
    pub fn next_deadline(&self) -> Option<Ticks> {
        self.timer
    }

    /// Room in the send buffer.
    pub fn send_space(&self) -> usize {
        match self.state {
            State::Established | State::CloseWait if self.fin == FinState::NotQueued => {
                self.tx.free()
            }
            _ => 0,
        }
    }

    /// Queues data to send; returns how much fit.
    pub fn send(&mut self, data: &[u8]) -> usize {
        if self.send_space() == 0 {
            return 0;
        }
        self.tx.push(data)
    }

    /// Received bytes waiting to be read.
    pub fn readable(&self) -> usize {
        self.rx.len
    }

    /// Copies received bytes into `out` without taking them.
    pub fn peek(&self, out: &mut [u8]) -> usize {
        self.rx.peek(0, out)
    }

    /// Takes `n` received bytes; a window that opens from under an MSS to
    /// at least one is announced.
    pub fn consume(&mut self, n: usize) {
        let before = self.rx.free();
        self.rx.consume(n);
        if before < usize::from(self.mss) && self.rx.free() >= usize::from(self.mss) {
            self.ack_due = true;
        }
    }

    /// The segment `poll` last wrote did not reach the link: an ACK is due
    /// again (data and FIN are retransmitted on the timer).
    pub fn not_sent(&mut self) {
        if self.state != State::Closed {
            self.ack_due = true;
        }
    }

    /// The peer has closed and everything it sent has been read.
    pub fn at_end(&self) -> bool {
        self.peer_fin && self.rx.len == 0
    }

    /// Closes our side once queued data is sent.
    pub fn shutdown(&mut self) {
        let can_close = matches!(self.state, State::Established | State::CloseWait);
        if can_close && self.fin == FinState::NotQueued {
            self.fin = FinState::Queued;
        }
    }

    /// Ends the connection at once; writes a RST to send if it was
    /// synchronized.
    pub fn abort(&mut self, out: &mut [u8; MAX_SEGMENT]) -> Option<usize> {
        let synchronized = !matches!(self.state, State::Closed | State::SynSent | State::TimeWait);
        self.state = State::Closed;
        self.timer = None;
        if !synchronized {
            return None;
        }

        let header = self.header(self.snd_nxt, RST | ACK, None);
        self.emit(out, &header, 0, 0)
    }

    fn window(&self) -> u16 {
        self.rx.free().min(usize::from(u16::MAX)) as u16
    }

    fn header(&self, seq: u32, flags: u8, mss: Option<u16>) -> Header {
        Header {
            source_port: self.local_port,
            destination_port: self.remote_port,
            seq,
            ack: if flags & ACK != 0 { self.rcv_nxt } else { 0 },
            flags,
            window: self.window(),
            mss,
        }
    }

    /// Writes a segment carrying `length` bytes of the send buffer from
    /// `offset`.
    fn emit(
        &mut self,
        out: &mut [u8; MAX_SEGMENT],
        header: &Header,
        offset: usize,
        length: usize,
    ) -> Option<usize> {
        let mut payload = [0u8; MSS as usize];
        let n = self
            .tx
            .peek(offset, &mut payload[..length.min(MSS as usize)]);

        let written = write(out, self.local, self.remote, header, &payload[..n])?;

        self.counters.segments_out += 1;
        Some(written)
    }

    fn arm(&mut self, now: Ticks) {
        if self.timer.is_none() {
            self.timer = Some(now + self.rto);
        }
    }

    fn fail(&mut self, error: Error) {
        self.state = State::Closed;
        self.error = Some(error);
        self.timer = None;
    }

    /// Writes the next segment to send, if any: a retransmission, the SYN,
    /// data, a FIN, or an ACK. Call it until it returns `None`.
    pub fn poll(&mut self, now: Ticks, out: &mut [u8; MAX_SEGMENT]) -> Option<usize> {
        if self.timer.is_some_and(|at| now >= at) {
            self.fire_timer();
        }

        match self.state {
            State::Closed => None,
            State::TimeWait => self.poll_time_wait(out),
            State::SynSent => self.poll_syn(now, out),
            State::Established
            | State::FinWait1
            | State::FinWait2
            | State::Closing
            | State::CloseWait
            | State::LastAck => self.poll_synchronized(now, out),
        }
    }

    /// The retransmission timer, or `TIME-WAIT`, has run out.
    fn fire_timer(&mut self) {
        self.timer = None;

        if self.state == State::TimeWait {
            self.state = State::Closed;
            return;
        }
        if self.snd_una == self.snd_nxt {
            // The persist timer: the window is closed.
            self.probe_due = true;
            return;
        }

        self.retries += 1;
        if self.retries > MAX_RETRIES {
            self.fail(Error::TimedOut);
            return;
        }
        self.counters.retransmissions += 1;
        self.rto = (self.rto * 2).min(MAX_RTO);

        // Go back to the oldest unacknowledged byte (a probe, if the window
        // is still closed).
        self.snd_nxt = self.snd_una;
        self.probe_due = self.snd_wnd == 0;
    }

    /// Only the ACK of the peer's FIN (or of its retransmission).
    fn poll_time_wait(&mut self, out: &mut [u8; MAX_SEGMENT]) -> Option<usize> {
        if !self.ack_due {
            return None;
        }

        self.ack_due = false;
        let header = self.header(self.snd_nxt, ACK, None);
        self.emit(out, &header, 0, 0)
    }

    fn poll_syn(&mut self, now: Ticks, out: &mut [u8; MAX_SEGMENT]) -> Option<usize> {
        if self.snd_nxt != self.iss {
            return None;
        }

        let header = self.header(self.iss, SYN, Some(MSS));
        self.snd_nxt = self.iss.wrapping_add(1);
        self.arm(now);
        self.emit(out, &header, 0, 0)
    }

    fn poll_synchronized(&mut self, now: Ticks, out: &mut [u8; MAX_SEGMENT]) -> Option<usize> {
        let in_flight = self.data_in_flight();
        let unsent = self.tx.len.saturating_sub(in_flight);
        let length = self.sendable(unsent);

        if length > 0 {
            let flags = ACK | if length == unsent { PSH } else { 0 };
            let header = self.header(self.snd_nxt, flags, None);
            self.snd_nxt = self.snd_nxt.wrapping_add(length as u32);
            if before(self.snd_max, self.snd_nxt) {
                self.counters.bytes_sent += self.snd_nxt.wrapping_sub(self.snd_max);
                self.snd_max = self.snd_nxt;
            }
            self.probe_due = false;
            self.ack_due = false;
            self.arm(now);
            return self.emit(out, &header, in_flight, length);
        }

        // Data waits on a closed window with nothing in flight: the
        // persist timer.
        if unsent > 0 && self.snd_wnd == 0 && self.snd_una == self.snd_nxt {
            self.arm(now);
        }

        if self.fin_due(unsent) {
            return self.poll_fin(now, out);
        }

        if self.ack_due {
            self.ack_due = false;
            let header = self.header(self.snd_nxt, ACK, None);
            return self.emit(out, &header, 0, 0);
        }

        None
    }

    fn poll_fin(&mut self, now: Ticks, out: &mut [u8; MAX_SEGMENT]) -> Option<usize> {
        let seq = self.snd_nxt;
        let header = self.header(seq, FIN | ACK, None);
        self.snd_nxt = seq.wrapping_add(1);
        // The FIN is the last sequence number there is.
        self.snd_max = self.snd_nxt;
        self.fin = FinState::Sent { seq };
        self.state = match self.state {
            State::CloseWait | State::LastAck => State::LastAck,
            State::Closing => State::Closing,
            State::FinWait2 => State::FinWait2,
            _ => State::FinWait1,
        };
        self.ack_due = false;
        self.arm(now);
        self.emit(out, &header, 0, 0)
    }

    /// Whether the FIN goes out now: after all the queued data, or again
    /// once a retransmission has gone back over the data before it.
    fn fin_due(&self, unsent: usize) -> bool {
        match self.fin {
            FinState::NotQueued => false,
            FinState::Queued => unsent == 0,
            FinState::Sent { seq } => self.snd_nxt == seq,
        }
    }

    /// Whether our FIN is sent (since the last step back) and not yet
    /// acknowledged. It then occupies the last sequence number in flight.
    fn fin_outstanding(&self) -> bool {
        let FinState::Sent { seq } = self.fin else {
            return false;
        };

        within(self.snd_una, seq, self.snd_nxt.wrapping_sub(self.snd_una))
    }

    /// Whether an acknowledgement up to `ack` newly acknowledges our FIN.
    fn acknowledges_fin(&self, ack: u32) -> bool {
        let FinState::Sent { seq } = self.fin else {
            return false;
        };

        !before(seq, self.snd_una) && before(seq, ack)
    }

    /// Bytes of the send buffer sent and not yet acknowledged.
    fn data_in_flight(&self) -> usize {
        let sequence_space = self.snd_nxt.wrapping_sub(self.snd_una);
        let data = sequence_space - u32::from(self.fin_outstanding());
        usize::try_from(data).unwrap_or(usize::MAX)
    }

    /// How much of the `unsent` bytes the peer's window and the MSS allow
    /// now.
    fn sendable(&self, unsent: usize) -> usize {
        let window = (self.snd_una.wrapping_add(self.snd_wnd)).wrapping_sub(self.snd_nxt) as i32;
        let allowed = (window.max(0) as usize).min(usize::from(self.mss));
        let length = unsent.min(allowed);

        // A closed window: one byte, as a probe, when the timer said so.
        if length == 0 && unsent > 0 && self.snd_wnd == 0 && self.probe_due {
            return 1;
        }

        length
    }

    /// Whether the segment falls in the receive window (RFC 9293's four
    /// cases).
    fn acceptable(&self, segment: &Segment<'_>) -> bool {
        let window = self.rx.free() as u32;
        match (segment.length(), window) {
            (0, 0) => segment.seq == self.rcv_nxt,
            (0, _) => within(self.rcv_nxt, segment.seq, window),
            (_, 0) => false,
            (length, _) => {
                within(self.rcv_nxt, segment.seq, window)
                    || within(self.rcv_nxt, segment.seq.wrapping_add(length - 1), window)
            }
        }
    }

    fn invalid(&mut self, answer: bool) {
        self.counters.invalid += 1;
        if answer {
            self.ack_due = true;
        }
    }

    /// Takes a segment for this connection (see [`Connection::matches`]).
    pub fn receive(&mut self, segment: &Segment<'_>, now: Ticks) {
        self.counters.segments_in += 1;
        match self.state {
            State::Closed => self.invalid(false),
            State::SynSent => self.receive_syn_sent(segment),
            _ => self.receive_synchronized(segment, now),
        }
    }

    fn receive_syn_sent(&mut self, segment: &Segment<'_>) {
        let flags = segment.flags;
        let ack_ok = flags & ACK != 0
            && !before(segment.ack, self.iss.wrapping_add(1))
            && !before(self.snd_nxt, segment.ack);
        if flags & ACK != 0 && !ack_ok {
            return self.invalid(false);
        }
        if flags & RST != 0 {
            if ack_ok {
                self.fail(Error::Refused);
            } else {
                self.invalid(false);
            }
            return;
        }
        if flags & SYN == 0 || !ack_ok {
            // No simultaneous open.
            return self.invalid(false);
        }

        self.rcv_nxt = segment.seq.wrapping_add(1);
        self.snd_una = segment.ack;
        self.mss = segment.mss.unwrap_or(DEFAULT_MSS).clamp(64, MSS);
        self.snd_wnd = u32::from(segment.window);
        self.snd_wl1 = segment.seq;
        self.snd_wl2 = segment.ack;
        self.state = State::Established;
        self.timer = None;
        self.retries = 0;
        self.rto = FIRST_RTO;
        self.ack_due = true;
    }

    fn receive_synchronized(&mut self, segment: &Segment<'_>, now: Ticks) {
        let flags = segment.flags;
        if !self.acceptable(segment) {
            return self.invalid(flags & RST == 0);
        }
        if flags & RST != 0 {
            return self.receive_rst(segment);
        }
        if flags & SYN != 0 || flags & ACK == 0 {
            return self.invalid(flags & SYN != 0);
        }

        if self.receive_ack(segment, now).is_break() {
            return;
        }
        self.update_send_window(segment);
        if self.receive_payload(segment).is_break() {
            return;
        }
        self.receive_fin(segment, now);
    }

    fn receive_rst(&mut self, segment: &Segment<'_>) {
        if segment.seq != self.rcv_nxt {
            // RFC 5961: an in-window RST elsewhere gets a challenge ACK.
            return self.invalid(true);
        }

        match self.state {
            State::TimeWait | State::LastAck | State::Closing => {
                self.state = State::Closed;
                self.timer = None;
            }
            _ => self.fail(Error::Reset),
        }
    }

    /// Takes the acknowledgement; `Break` if nothing more of the segment is
    /// to be processed.
    fn receive_ack(&mut self, segment: &Segment<'_>, now: Ticks) -> ControlFlow<()> {
        if before(self.snd_max, segment.ack) {
            // Acknowledges what was never sent.
            self.invalid(true);
            return ControlFlow::Break(());
        }
        if !before(self.snd_una, segment.ack) {
            return ControlFlow::Continue(());
        }

        let acked = usize::try_from(segment.ack.wrapping_sub(self.snd_una)).unwrap_or(usize::MAX);
        let fin_acked = self.acknowledges_fin(segment.ack);
        self.tx.consume(acked - usize::from(fin_acked));
        self.snd_una = segment.ack;
        if before(self.snd_nxt, self.snd_una) {
            // Late: acknowledges what was sent before a retransmission went
            // back.
            self.snd_nxt = self.snd_una;
        }
        self.retries = 0;
        self.rto = FIRST_RTO;
        self.timer = (self.snd_una != self.snd_nxt).then_some(now + self.rto);
        if !fin_acked {
            return ControlFlow::Continue(());
        }

        match self.state {
            State::FinWait1 => self.state = State::FinWait2,
            State::Closing => self.enter_time_wait(now),
            State::LastAck => {
                self.state = State::Closed;
                self.timer = None;
                return ControlFlow::Break(());
            }
            _ => {}
        }
        ControlFlow::Continue(())
    }

    fn update_send_window(&mut self, segment: &Segment<'_>) {
        let newer = before(self.snd_wl1, segment.seq)
            || (self.snd_wl1 == segment.seq && !before(segment.ack, self.snd_wl2));
        if newer {
            self.snd_wnd = u32::from(segment.window);
            self.snd_wl1 = segment.seq;
            self.snd_wl2 = segment.ack;
        }
    }

    /// Takes the data, in order only; `Break` if a FIN in the segment cannot
    /// be taken yet (a gap, or the data was cut at the window).
    fn receive_payload(&mut self, segment: &Segment<'_>) -> ControlFlow<()> {
        let accepts_data = matches!(
            self.state,
            State::Established | State::FinWait1 | State::FinWait2
        );
        if segment.payload.is_empty() || !accepts_data {
            return ControlFlow::Continue(());
        }

        if before(self.rcv_nxt, segment.seq) {
            // A gap: dropped, and the expected byte asked for again.
            self.invalid(true);
            return ControlFlow::Break(());
        }

        let skip = self.rcv_nxt.wrapping_sub(segment.seq) as usize;
        let data = segment.payload.get(skip..).unwrap_or(&[]);
        let taken = self.rx.push(data);
        self.rcv_nxt = self.rcv_nxt.wrapping_add(taken as u32);
        self.counters.bytes_received += taken as u32;
        self.ack_due = true;

        if taken < data.len() {
            // Cut at the window: a FIN after it waits.
            return ControlFlow::Break(());
        }
        ControlFlow::Continue(())
    }

    fn receive_fin(&mut self, segment: &Segment<'_>, now: Ticks) {
        let end = segment.seq.wrapping_add(segment.payload.len() as u32);
        if segment.flags & FIN == 0 || end != self.rcv_nxt || self.peer_fin {
            return;
        }

        self.rcv_nxt = self.rcv_nxt.wrapping_add(1);
        self.peer_fin = true;
        self.ack_due = true;
        match self.state {
            State::Established => self.state = State::CloseWait,
            State::FinWait1 => self.state = State::Closing,
            State::FinWait2 => self.enter_time_wait(now),
            _ => {}
        }
    }

    fn enter_time_wait(&mut self, now: Ticks) {
        self.state = State::TimeWait;
        self.timer = Some(now + TIME_WAIT);
    }
}

#[cfg(test)]
mod tests;
