//! `fetch <url> [file]`: gets an `http://` or `https://` URL and writes the
//! body to the console, or to `file`. It is a client of the network service
//! (`netd`, slot 3): it resolves the host, opens a TCP connection (a channel
//! of its own), sends one GET, and parses the response as it arrives
//! (`http-client`), never holding the whole body.
//!
//! - **HTTPS:** TLS 1.3 (`tls-client`) over the same connection. Before it
//!   connects, it needs a valid clock (`time`), random bytes (`random`),
//!   and the trust anchors in `/disk/etc/anchors`; without any of them it
//!   refuses, and it never falls back to plain HTTP. The certificate must
//!   chain to an anchor and name the host. A body that ends with the
//!   connection must end with `close_notify`.
//!
//! - **Saving:** the body goes to `file.part`, created anew (never an
//!   existing file); only a complete response is renamed over `file` and
//!   synced. Any failure removes `file.part` and leaves `file` as it was.
//! - **Limits:** the URL, the head, and the body are bounded (16 MiB);
//!   redirects are reported, not followed.
//! - **Time:** if nothing arrives for [`IDLE`] ticks, it gives up and
//!   closes the connection (which aborts it).
//! - **Exit status:** 0 for a complete 2xx response, 1 for any failure, 2
//!   for usage.

#![no_std]
#![no_main]

use core::fmt::Write;

use http_client::{Error, Event, Head, Parser, Url, UrlError};
use net_protocol::{
    CONNECT, MAX_MESSAGE, OpenReply, Request, ResolveReply, Status, VERSION, stream,
};
use rand_core::{CryptoRng, RngCore};
use tls_client::embedded_io::{self, ErrorKind};
use tls_client::{
    HandshakeError, MAX_ANCHORS, MAX_ANCHORS_FILE, NO_ANCHOR, Provider, READ_BUFFER, Refusal,
    Suite, TlsConnection, TlsError, TrustAnchor, Verifier, WRITE_BUFFER,
};
use user_runtime::abi::fs::{CREATE, EXCLUSIVE};
use user_runtime::abi::process::{self, Grant};
use user_runtime::abi::{AxiomError, Handle, Rights};
use user_runtime::{Out, Start, Static};

user_runtime::main!(run);

/// Ticks to wait for the connection (and a lookup).
const TIMEOUT: u32 = 500;
/// Ticks without data before giving up.
const IDLE: u64 = 500;
/// How much longer than a timeout to wait for the service's answer.
const SLACK: u64 = 100;
/// The largest body taken.
const MAX_BODY: u64 = 16 << 20;

static PARSER: Static<Parser> = Static::new(Parser::new(MAX_BODY));

/// The TLS record buffers.
struct TlsBuffers {
    read: [u8; READ_BUFFER],
    write: [u8; WRITE_BUFFER],
}

// HTTPS state lives in statics (there is no heap): the record buffers, the
// anchors file and the anchors parsed from it, and the verifier with its
// copy of the server's certificate. Each can be taken once.
static TLS_BUFFERS: Static<TlsBuffers> = Static::new(TlsBuffers {
    read: [0; READ_BUFFER],
    write: [0; WRITE_BUFFER],
});
static ANCHORS_FILE: Static<[u8; MAX_ANCHORS_FILE]> = Static::new([0; MAX_ANCHORS_FILE]);
static ANCHORS: Static<[TrustAnchor<'static>; MAX_ANCHORS]> = Static::new([NO_ANCHOR; MAX_ANCHORS]);
static VERIFIER: Static<Verifier<'static>> = Static::new(Verifier::new(&[], 0));

/// Where the trust anchors are, beneath the base directory.
const ANCHORS_PATH: &str = "disk/etc/anchors";

/// Where the body goes.
enum Sink {
    Console,
    /// The temporary file, and the bytes written to it.
    File(Handle, u64),
}

/// Where a saved body lands: `file`, once complete, renamed from `temporary`.
#[derive(Clone, Copy)]
struct Saving<'a> {
    file: &'a str,
    temporary: &'a str,
}

/// What the response said, kept for the report.
struct Response {
    status: u16,
    reason: [u8; 64],
    reason_len: usize,
    location: [u8; 200],
    location_len: usize,
}

impl Response {
    const fn new() -> Self {
        Self {
            status: 0,
            reason: [0; 64],
            reason_len: 0,
            location: [0; 200],
            location_len: 0,
        }
    }

    /// Keeps the status line and `Location` of `head`, cut to fit.
    fn record(&mut self, head: &Head) {
        self.status = head.status;

        let reason = head.reason().as_bytes();
        let reason_len = reason.len().min(self.reason.len());
        self.reason[..reason_len].copy_from_slice(&reason[..reason_len]);
        self.reason_len = reason_len;

        let Some(location) = head.location() else {
            return;
        };
        let location_len = location.len().min(self.location.len());
        self.location[..location_len].copy_from_slice(&location.as_bytes()[..location_len]);
        self.location_len = location_len;
    }

    fn reason(&self) -> &str {
        core::str::from_utf8(&self.reason[..self.reason_len]).unwrap_or("")
    }

    /// The `Location`, if there was one.
    fn location(&self) -> Option<&str> {
        let location = core::str::from_utf8(&self.location[..self.location_len]).ok()?;

        (!location.is_empty()).then_some(location)
    }
}

/// Why the fetch failed.
enum Failure {
    /// The URL or arguments.
    Usage(&'static str),
    Network(Status),
    Service(AxiomError),
    Http(Error),
    /// A response that is not 2xx; see [`Response`].
    Status,
    Write(AxiomError),
    TimedOut,
    /// HTTPS could not start, or the stream ended badly.
    Tls(&'static str),
    /// The verifier refused the server.
    Refused(Refusal),
    /// The TLS handshake or a record failed otherwise.
    Handshake(TlsError),
}

fn run(start: &Start) -> u64 {
    let Some(console) = start.console() else {
        return 2;
    };
    let mut out = Out(console);

    let Some((url, file)) = parse_arguments(start.args()) else {
        let _ = writeln!(out, "usage: fetch <url> [file]");
        return 2;
    };
    let (Some(parser), Some(directory)) = (PARSER.take(), start.directory()) else {
        return 2;
    };

    let mut response = Response::new();
    let result = fetch(start, &mut out, parser, url, file, directory, &mut response);
    report(&mut out, url, file, result, &response)
}

/// The URL and the optional file, or `None` unless there are one or two words.
fn parse_arguments(args: Option<&str>) -> Option<(&str, Option<&str>)> {
    let mut words = args.unwrap_or("").split_whitespace();
    let (Some(url), file, None) = (words.next(), words.next(), words.next()) else {
        return None;
    };

    Some((url, file))
}

/// Prints the outcome and returns the exit status.
fn report(
    out: &mut Out,
    url: &str,
    file: Option<&str>,
    result: Result<Option<u64>, Failure>,
    response: &Response,
) -> u64 {
    match result {
        Ok(saved) => {
            if let (Some(file), Some(bytes)) = (file, saved) {
                let _ = writeln!(out, "fetch: saved {bytes} bytes to {file}");
            }
            0
        }
        Err(failure) => {
            let _ = write!(out, "fetch: {url}: ");
            let _ = write_failure(out, failure, response);
            1
        }
    }
}

fn write_failure(out: &mut Out, failure: Failure, response: &Response) -> core::fmt::Result {
    match failure {
        Failure::Usage(why) => writeln!(out, "{why}"),
        Failure::Network(status) => writeln!(out, "{}", network_why(status)),
        Failure::Service(error) => writeln!(out, "the network service: {error:?}"),
        Failure::Http(error) => writeln!(out, "{}", http_why(error)),
        Failure::Write(error) => writeln!(out, "writing the file: {error:?}"),
        Failure::TimedOut => writeln!(out, "timed out"),
        Failure::Tls(why) => writeln!(out, "{why}"),
        Failure::Refused(refusal) => writeln!(out, "{refusal}"),
        Failure::Handshake(error) => writeln!(out, "the TLS handshake failed ({error:?})"),
        Failure::Status => {
            write!(out, "{} {}", response.status, response.reason())?;
            match response.location() {
                Some(location) => writeln!(out, "; redirect to {location} not followed"),
                None => writeln!(out),
            }
        }
    }
}

fn network_why(status: Status) -> &'static str {
    match status {
        Status::Refused => "connection refused",
        Status::Reset => "connection reset",
        Status::TimedOut => "timed out",
        Status::Unreachable => "unreachable",
        Status::NoRoute => "no route",
        Status::Busy => "too many connections",
        Status::NotFound => "host not found",
        Status::NoAddress => "the host has no IPv4 address",
        Status::NotConfigured => "no address yet (DHCP)",
        Status::DeviceFailed => "the network device has failed",
        _ => "the network service failed",
    }
}

fn http_why(error: Error) -> &'static str {
    match error {
        Error::Malformed => "malformed response",
        Error::HeadTooLarge => "response header too large",
        Error::TooManyHeaders => "too many header lines",
        Error::ConflictingLength => "conflicting body lengths",
        Error::UnsupportedEncoding => "unsupported transfer coding",
        Error::BadChunk => "invalid chunked framing",
        Error::Truncated => "connection closed before the end of the body",
        Error::ExcessData => "data after the end of the body",
        Error::BodyTooLarge => "body too large",
        Error::Stopped => "stopped",
    }
}

/// Fetches `url`; returns the bytes saved, if saving to a file.
fn fetch(
    start: &Start,
    out: &mut Out,
    parser: &mut Parser,
    url: &str,
    file: Option<&str>,
    directory: Handle,
    response: &mut Response,
) -> Result<Option<u64>, Failure> {
    let parsed = parse_target(url)?;
    let mut request_buffer = [0u8; 512];
    let request = encode_request(&parsed, &mut request_buffer)?;
    let network = start
        .handle(process::NETWORK_SLOT)
        .ok_or(Failure::Usage("no network service"))?;

    // HTTPS starts only with a clock, random bytes, and anchors.
    let tls = if parsed.secure {
        Some(prepare_tls(out.0, directory, parsed.host)?)
    } else {
        None
    };
    let connection = connect_to(network, parsed.host, parsed.port)?;

    // The body goes to `file.part` until it is complete.
    let mut name_buffer = [0u8; 256];
    let saving = match file {
        Some(file) => Some(saving_for(file, &mut name_buffer)?),
        None => None,
    };
    let mut sink = open_sink(directory, saving).map_err(|error| {
        let _ = user_runtime::close(connection);
        Failure::Write(error)
    })?;

    parser.reset(MAX_BODY);
    let transport = match tls {
        None => Ok(Transport::Plain(connection)),
        Some(tls) => handshake(tls, connection, parsed.host),
    };
    let result = transport.and_then(|mut transport| {
        exchange(out, parser, &mut transport, request, &mut sink, response)
    });

    // Closing the connection aborts it if it is still open.
    let _ = user_runtime::close(connection);

    finish(directory, sink, saving, result)
}

fn parse_target(url: &str) -> Result<Url<'_>, Failure> {
    http_client::parse_url(url).map_err(|error| {
        Failure::Usage(match error {
            UrlError::UnsupportedScheme => "only http:// and https:// URLs are supported",
            UrlError::Malformed | UrlError::TooLong => "not a valid URL",
        })
    })
}

fn encode_request<'b>(url: &Url<'_>, buffer: &'b mut [u8; 512]) -> Result<&'b [u8], Failure> {
    let length =
        http_client::write_request(buffer, url).ok_or(Failure::Usage("not a valid URL"))?;

    Ok(&buffer[..length])
}

/// Opens a connection to `host` through the network service.
fn connect_to(network: Handle, host: &str, port: u16) -> Result<Handle, Failure> {
    let control = connect(network).map_err(Failure::Service)?;
    let connection = address_of(control, host).and_then(|address| open(control, address, port));
    let _ = user_runtime::close(control);

    connection
}

/// `host` as an address: itself if it is one, else resolved by the service.
fn address_of(control: Handle, host: &str) -> Result<[u8; 4], Failure> {
    if let Some(address) = net_protocol::parse_ipv4(host) {
        return Ok(address);
    }

    let reply = resolve(control, host).map_err(Failure::Service)?;
    if reply.status != Status::Ok {
        return Err(Failure::Network(reply.status));
    }

    Ok(reply.address)
}

fn saving_for<'a>(file: &'a str, buffer: &'a mut [u8; 256]) -> Result<Saving<'a>, Failure> {
    let temporary = temporary_name(file, buffer).ok_or(Failure::Usage("file name too long"))?;

    Ok(Saving { file, temporary })
}

/// `file` with `.part` appended.
fn temporary_name<'a>(file: &str, out: &'a mut [u8; 256]) -> Option<&'a str> {
    let length = file.len() + 5;
    let slot = out.get_mut(..length)?;
    slot[..file.len()].copy_from_slice(file.as_bytes());
    slot[file.len()..].copy_from_slice(b".part");

    core::str::from_utf8(slot).ok()
}

/// The console, or a new temporary file (never an existing one).
fn open_sink(directory: Handle, saving: Option<Saving<'_>>) -> Result<Sink, AxiomError> {
    let Some(saving) = saving else {
        return Ok(Sink::Console);
    };

    let flags = u64::from(Rights::WRITE.bits()) | CREATE | EXCLUSIVE;
    let handle = user_runtime::open(directory, saving.temporary, flags)?;

    Ok(Sink::File(handle, 0))
}

/// A saved body is renamed over the file and synced only if the exchange
/// succeeded; any failure removes the temporary file.
fn finish(
    directory: Handle,
    sink: Sink,
    saving: Option<Saving<'_>>,
    result: Result<(), Failure>,
) -> Result<Option<u64>, Failure> {
    let (Sink::File(handle, bytes), Some(saving)) = (sink, saving) else {
        return result.map(|()| None);
    };
    let _ = user_runtime::close(handle);

    let saved = result.and_then(|()| {
        user_runtime::rename(directory, saving.temporary, saving.file).map_err(Failure::Write)?;
        user_runtime::sync(directory).map_err(Failure::Write)?;
        Ok(Some(bytes))
    });
    if saved.is_err() {
        let _ = user_runtime::unlink(directory, saving.temporary);
    }

    saved
}

/// Sends the request and takes the response until the connection ends.
fn exchange(
    out: &mut Out,
    parser: &mut Parser,
    transport: &mut Transport<'_>,
    request: &[u8],
    sink: &mut Sink,
    response: &mut Response,
) -> Result<(), Failure> {
    transport.send(request)?;

    let mut failure: Option<Failure> = None;
    let mut deliver = |event: Event<'_>| -> bool {
        let outcome = match event {
            Event::Head(head) => {
                response.record(head);
                if head.success() {
                    Ok(())
                } else {
                    Err(Failure::Status)
                }
            }
            Event::Data(data) => store(out, sink, data),
            Event::End => Ok(()),
        };
        let Err(error) = outcome else {
            return true;
        };

        failure = Some(error);
        false
    };

    let mut piece = [0u8; MAX_MESSAGE];
    loop {
        match transport.next(&mut piece)? {
            Piece::Data(length) => {
                if let Err(error) = parser.feed(&piece[..length], &mut deliver) {
                    return Err(failure.take().unwrap_or(Failure::Http(error)));
                }
            }
            Piece::Closed(status) => {
                if status != Status::Ok && !parser.done() {
                    return Err(Failure::Network(status));
                }

                // The peer closed: the response must be complete.
                return parser
                    .finish(&mut deliver)
                    .map_err(|error| failure.take().unwrap_or(Failure::Http(error)));
            }
            // TLS without `close_notify`: only a body framed by its length
            // or chunks, and already complete, can be trusted.
            Piece::Cut if parser.done() => return Ok(()),
            Piece::Cut => return Err(Failure::Tls("the connection closed without close_notify")),
        }
    }
}

/// Writes a piece of the body to the sink.
fn store(out: &mut Out, sink: &mut Sink, data: &[u8]) -> Result<(), Failure> {
    match sink {
        Sink::Console => {
            let _ = user_runtime::write_all(out.0, data);
            Ok(())
        }
        Sink::File(handle, bytes) => {
            write_all(*handle, data).map_err(Failure::Write)?;
            *bytes += data.len() as u64;
            Ok(())
        }
    }
}

/// How the response arrives: connection messages, or TLS records on them.
#[allow(
    clippy::large_enum_variant,
    reason = "one value, on the stack for the whole exchange; there is no heap to box it in"
)]
enum Transport<'a> {
    Plain(Handle),
    Tls(TlsConnection<'a, Stream, Suite>),
}

/// What [`Transport::next`] got.
enum Piece {
    /// Bytes of the response, in the buffer.
    Data(usize),
    /// The connection ended, with this status; over TLS, after
    /// `close_notify` (always `Ok`).
    Closed(Status),
    /// TLS only: the connection ended without `close_notify`.
    Cut,
}

impl Transport<'_> {
    fn send(&mut self, request: &[u8]) -> Result<(), Failure> {
        match self {
            Self::Plain(connection) => {
                let mut message = [0u8; MAX_MESSAGE];
                message[0] = stream::DATA;

                for chunk in request.chunks(stream::MAX_DATA) {
                    message[1..1 + chunk.len()].copy_from_slice(chunk);
                    send_patiently(*connection, &message[..1 + chunk.len()])
                        .map_err(Failure::Service)?;
                }
                Ok(())
            }
            Self::Tls(tls) => {
                use embedded_io::Write as _;

                tls.write_all(request).map_err(tls_failure)?;
                tls.flush().map_err(tls_failure)
            }
        }
    }

    fn next(&mut self, buffer: &mut [u8; MAX_MESSAGE]) -> Result<Piece, Failure> {
        match self {
            Self::Plain(connection) => {
                let mut received = [0u8; MAX_MESSAGE];

                match receive(*connection, &mut received)? {
                    Message::Data(data) => {
                        buffer[..data.len()].copy_from_slice(data);
                        Ok(Piece::Data(data.len()))
                    }
                    Message::Close(status) => Ok(Piece::Closed(status)),
                }
            }
            Self::Tls(tls) => match tls.read(buffer) {
                Ok(length) => Ok(Piece::Data(length)),
                Err(TlsError::ConnectionClosed) => Ok(Piece::Closed(Status::Ok)),
                // The stream ended (a CLOSE `Ok` from the service) first.
                Err(TlsError::IoError) => Ok(Piece::Cut),
                Err(error) => Err(tls_failure(error)),
            },
        }
    }
}

/// One message on a connection's channel.
enum Message<'b> {
    Data(&'b [u8]),
    Close(Status),
}

/// Waits (at most [`IDLE`] ticks) for the next message.
fn receive(connection: Handle, received: &mut [u8; MAX_MESSAGE]) -> Result<Message<'_>, Failure> {
    if let Err(error) = user_runtime::wait_any(&[connection], IDLE) {
        return Err(match error {
            AxiomError::TimedOut => Failure::TimedOut,
            error => Failure::Service(error),
        });
    }

    // A channel that closed without a CLOSE message means the service ended.
    let (length, _) =
        user_runtime::receive(connection, received, &mut []).map_err(Failure::Service)?;

    match received.get(..length) {
        Some([stream::DATA, data @ ..]) => Ok(Message::Data(data)),
        Some(&[stream::CLOSE, code]) => Ok(Message::Close(
            Status::from_code(code).unwrap_or(Status::BadRequest),
        )),
        _ => Err(Failure::Service(AxiomError::InvalidArgument)),
    }
}

/// A TLS error, as a failure: the stream's own errors keep their meaning.
/// The verifier records a reason for every certificate it refuses, so a
/// certificate error without one is `embedded-tls` failing to parse the
/// message (it cannot take one split across records).
fn tls_failure(error: TlsError) -> Failure {
    match error {
        TlsError::InvalidCertificate | TlsError::InvalidCertificateEntry => {
            Failure::Tls("the server's certificate message could not be parsed")
        }
        TlsError::Io(ErrorKind::TimedOut) => Failure::TimedOut,
        TlsError::Io(ErrorKind::ConnectionReset) => Failure::Network(Status::Reset),
        TlsError::Io(ErrorKind::ConnectionAborted) => Failure::Network(Status::TimedOut),
        TlsError::Io(ErrorKind::BrokenPipe) => Failure::Service(AxiomError::PeerClosed),
        error => Failure::Handshake(error),
    }
}

/// The connection's channel as a byte stream, for TLS.
struct Stream {
    connection: Handle,
    buffer: [u8; MAX_MESSAGE],
    start: usize,
    end: usize,
    ended: bool,
}

impl embedded_io::ErrorType for Stream {
    type Error = ErrorKind;
}

impl embedded_io::Read for Stream {
    /// `Ok(0)` once the service closed the connection cleanly (`CLOSE`
    /// `Ok`); a reset or a timeout is an error.
    fn read(&mut self, out: &mut [u8]) -> Result<usize, ErrorKind> {
        while self.start == self.end {
            if self.ended {
                return Ok(0);
            }

            let mut received = [0u8; MAX_MESSAGE];
            match receive(self.connection, &mut received) {
                Ok(Message::Data(data)) => {
                    self.buffer[..data.len()].copy_from_slice(data);
                    self.start = 0;
                    self.end = data.len();
                }
                Ok(Message::Close(Status::Ok)) => self.ended = true,
                Ok(Message::Close(Status::Reset)) => return Err(ErrorKind::ConnectionReset),
                Ok(Message::Close(_)) => return Err(ErrorKind::ConnectionAborted),
                Err(Failure::TimedOut) => return Err(ErrorKind::TimedOut),
                Err(_) => return Err(ErrorKind::BrokenPipe),
            }
        }

        let n = out.len().min(self.end - self.start);
        out[..n].copy_from_slice(&self.buffer[self.start..self.start + n]);
        self.start += n;
        Ok(n)
    }
}

impl embedded_io::Write for Stream {
    fn write(&mut self, bytes: &[u8]) -> Result<usize, ErrorKind> {
        let n = bytes.len().min(stream::MAX_DATA);
        let mut message = [0u8; MAX_MESSAGE];
        message[0] = stream::DATA;
        message[1..1 + n].copy_from_slice(&bytes[..n]);

        send_patiently(self.connection, &message[..1 + n]).map_err(|_| ErrorKind::BrokenPipe)?;
        Ok(n)
    }

    fn flush(&mut self) -> Result<(), ErrorKind> {
        Ok(())
    }
}

/// Random bytes for the handshake, from `random`, drawn ahead in a pool.
/// The first draw happens before connecting, so a machine without a source
/// is refused cleanly; a later refill that fails ends the program.
struct Entropy {
    console: Handle,
    pool: [u8; 256],
    used: usize,
}

impl Entropy {
    fn new(console: Handle) -> Result<Self, AxiomError> {
        let mut entropy = Self {
            console,
            pool: [0; 256],
            used: 0,
        };
        user_runtime::random(&mut entropy.pool)?;

        Ok(entropy)
    }

    /// Draws a fresh pool; ends the program if the source has failed.
    fn refill(&mut self) {
        if user_runtime::random(&mut self.pool).is_err() {
            let _ = user_runtime::write_all(
                self.console,
                b"fetch: random bytes failed during the handshake\n",
            );
            user_runtime::exit(1);
        }
        self.used = 0;
    }
}

impl RngCore for Entropy {
    fn next_u32(&mut self) -> u32 {
        let mut bytes = [0u8; 4];
        self.fill_bytes(&mut bytes);
        u32::from_le_bytes(bytes)
    }

    fn next_u64(&mut self) -> u64 {
        let mut bytes = [0u8; 8];
        self.fill_bytes(&mut bytes);
        u64::from_le_bytes(bytes)
    }

    fn fill_bytes(&mut self, bytes: &mut [u8]) {
        for byte in bytes {
            if self.used == self.pool.len() {
                self.refill();
            }

            *byte = self.pool[self.used];
            self.used += 1;
        }
    }

    fn try_fill_bytes(&mut self, bytes: &mut [u8]) -> Result<(), rand_core::Error> {
        self.fill_bytes(bytes);
        Ok(())
    }
}

impl CryptoRng for Entropy {}

/// What HTTPS needs before connecting.
struct TlsStart {
    buffers: &'static mut TlsBuffers,
    verifier: &'static mut Verifier<'static>,
    entropy: Entropy,
}

/// Checks the clock, draws random bytes, and reads the trust anchors.
fn prepare_tls(console: Handle, directory: Handle, host: &str) -> Result<TlsStart, Failure> {
    let now = user_runtime::time().map_err(|_| Failure::Tls("no valid clock, so no HTTPS"))?;
    let entropy = Entropy::new(console).map_err(|error| {
        Failure::Tls(match error {
            AxiomError::Unavailable => "no entropy source, so no HTTPS",
            _ => "the entropy source failed, so no HTTPS",
        })
    })?;
    let anchors = read_anchors(directory)?;
    let (Some(buffers), Some(verifier)) = (TLS_BUFFERS.take(), VERIFIER.take()) else {
        return Err(Failure::Tls("HTTPS was already used"));
    };

    verifier.reset(anchors, now);
    if !verifier.expect_name(host) {
        return Err(Failure::Usage("not a valid URL"));
    }

    Ok(TlsStart {
        buffers,
        verifier,
        entropy,
    })
}

/// The trust anchors in [`ANCHORS_PATH`].
fn read_anchors(directory: Handle) -> Result<&'static [TrustAnchor<'static>], Failure> {
    const INVALID: Failure = Failure::Tls("the trust anchors are invalid");

    let (Some(file), Some(anchors)) = (ANCHORS_FILE.take(), ANCHORS.take()) else {
        return Err(Failure::Tls("HTTPS was already used"));
    };
    let flags = u64::from(Rights::READ.bits());
    let handle = user_runtime::open(directory, ANCHORS_PATH, flags)
        .map_err(|_| Failure::Tls("no trust anchors (/disk/etc/anchors)"))?;

    let length = read_whole(handle, file);
    let _ = user_runtime::close(handle);
    let length = length.ok_or(INVALID)?;

    let file: &'static [u8; MAX_ANCHORS_FILE] = file;
    let count = tls_client::parse_anchors(&file[..length], anchors).map_err(|_| INVALID)?;
    let anchors: &'static [TrustAnchor<'static>; MAX_ANCHORS] = anchors;

    Ok(&anchors[..count])
}

/// Reads `handle` to its end into `buffer`; the length, or `None` if a read
/// fails or the file does not fit.
fn read_whole(handle: Handle, buffer: &mut [u8]) -> Option<usize> {
    let mut length = 0;
    loop {
        let space = buffer.get_mut(length..)?;
        match user_runtime::read(handle, space) {
            Ok(0) => return Some(length),
            Ok(n) => length += n,
            Err(_) => return None,
        }

        if length == buffer.len() {
            // A full buffer fits only a file that ends exactly here.
            let mut extra = [0u8; 1];
            return matches!(user_runtime::read(handle, &mut extra), Ok(0)).then_some(length);
        }
    }
}

/// The TLS handshake over `connection`, for `host` (sent as SNI unless it
/// is an address).
fn handshake(tls: TlsStart, connection: Handle, host: &str) -> Result<Transport<'static>, Failure> {
    let TlsStart {
        buffers,
        verifier,
        entropy,
    } = tls;
    let stream = Stream {
        connection,
        buffer: [0; MAX_MESSAGE],
        start: 0,
        end: 0,
        ended: false,
    };
    let mut connection = TlsConnection::new(stream, &mut buffers.read, &mut buffers.write);
    let server_name = if net_protocol::parse_ipv4(host).is_some() {
        None
    } else {
        Some(host)
    };
    let config = tls_client::config(server_name);
    let mut provider = Provider {
        verifier,
        rng: entropy,
    };

    match tls_client::open(&mut connection, &config, &mut provider) {
        Ok(()) => Ok(Transport::Tls(connection)),
        Err(HandshakeError::Refused(refusal)) => Err(Failure::Refused(refusal)),
        Err(HandshakeError::Tls(error)) => Err(tls_failure(error)),
    }
}

/// Writes all of `data` to `file`; a write that takes nothing is out of space.
fn write_all(file: Handle, mut data: &[u8]) -> Result<(), AxiomError> {
    while !data.is_empty() {
        let n = user_runtime::write(file, data)?;
        if n == 0 {
            return Err(AxiomError::NoSpace);
        }
        data = data.get(n..).unwrap_or(&[]);
    }
    Ok(())
}

/// Sends a message, waiting while the service has no room for it.
fn send_patiently(connection: Handle, message: &[u8]) -> Result<(), AxiomError> {
    let deadline = user_runtime::ticks() + IDLE;
    loop {
        match user_runtime::send(connection, message, &[]) {
            Err(AxiomError::Busy) if user_runtime::ticks() < deadline => user_runtime::sleep(1),
            result => return result,
        }
    }
}

/// `handle` with the rights the service needs on a channel end.
fn grant(handle: Handle) -> Grant {
    Grant {
        handle,
        rights: Rights::READ | Rights::WRITE,
    }
}

/// A channel whose other end the network service now serves.
fn connect(network: Handle) -> Result<Handle, AxiomError> {
    let (client, service) = user_runtime::channel()?;
    let sent = user_runtime::send(network, &[VERSION, CONNECT], &[grant(service)]);
    let _ = user_runtime::close(service);

    if let Err(error) = sent {
        let _ = user_runtime::close(client);
        return Err(error);
    }

    Ok(client)
}

/// Asks the service and waits for its one reply. A request carrying an
/// endpoint is retried while `Busy`: right after the connect message, our
/// channel's other end may still be queued.
fn ask(
    control: Handle,
    request: &[u8],
    grants: &[Grant],
    reply: &mut [u8; MAX_MESSAGE],
) -> Result<usize, AxiomError> {
    let deadline = user_runtime::ticks() + SLACK;
    loop {
        match user_runtime::send(control, request, grants) {
            Err(AxiomError::Busy) if !grants.is_empty() && user_runtime::ticks() < deadline => {
                user_runtime::sleep(1)
            }
            result => break result?,
        }
    }

    user_runtime::wait_any(&[control], u64::from(TIMEOUT) + SLACK)?;
    let (length, _) = user_runtime::receive(control, reply, &mut [])?;
    Ok(length)
}

fn resolve(control: Handle, name: &str) -> Result<ResolveReply, AxiomError> {
    let mut message = [0u8; MAX_MESSAGE];
    let length = Request::Resolve {
        timeout: TIMEOUT,
        name: name.as_bytes(),
    }
    .encode(&mut message);

    let mut reply = [0u8; MAX_MESSAGE];
    let length = ask(control, &message[..length], &[], &mut reply)?;
    let bytes = &reply[..length];

    if let Some(resolved) = ResolveReply::decode(bytes) {
        return Ok(resolved);
    }

    let status = net_protocol::reply_status(bytes).ok_or(AxiomError::InvalidArgument)?;
    Ok(ResolveReply::failed(status, net_protocol::Problem::None))
}

/// The status in an `Open` reply, or in a bare status reply.
fn open_status(bytes: &[u8]) -> Option<Status> {
    if let Some(reply) = OpenReply::decode(bytes) {
        return Some(reply.status);
    }

    net_protocol::reply_status(bytes)
}

/// Opens a connection: its channel, or why there is none.
fn open(control: Handle, to: [u8; 4], port: u16) -> Result<Handle, Failure> {
    let (mine, theirs) = user_runtime::channel().map_err(Failure::Service)?;
    let mut message = [0u8; MAX_MESSAGE];
    let length = Request::Open {
        to,
        port,
        timeout: TIMEOUT,
    }
    .encode(&mut message);

    let mut reply = [0u8; MAX_MESSAGE];
    let asked = ask(control, &message[..length], &[grant(theirs)], &mut reply);
    let _ = user_runtime::close(theirs);

    let status = asked.map_err(Failure::Service).and_then(|length| {
        open_status(&reply[..length]).ok_or(Failure::Service(AxiomError::InvalidArgument))
    });
    let failure = match status {
        Ok(Status::Ok) => return Ok(mine),
        Ok(status) => Failure::Network(status),
        Err(failure) => failure,
    };
    let _ = user_runtime::close(mine);

    Err(failure)
}
