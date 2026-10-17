//! `fetch <url> [file]`: gets an `http://` or `https://` URL (M23, M25; ADR
//! 0027, ADR 0029) and writes the body to the console, or to `file`. It is
//! a client of the network service (`netd`, slot 3): it resolves the host,
//! opens a TCP connection (a channel of its own, ADR 0026), sends one GET,
//! and parses the response as it arrives (`http-client`), never holding
//! the whole body.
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

use http_client::{Error, Event, Parser, UrlError};
use net_protocol::{
    CONNECT, MAX_MESSAGE, OpenReply, Request, ResolveReply, Status, VERSION, stream,
};
use rand_core::{CryptoRng, RngCore};
use tls_client::embedded_io::{self, ErrorKind};
use tls_client::{
    MAX_ANCHORS, MAX_ANCHORS_FILE, NO_ANCHOR, Provider, READ_BUFFER, Refusal, Suite, TlsConnection,
    TlsContext, TlsError, TrustAnchor, Verifier, WRITE_BUFFER,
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

/// HTTPS: the record buffers, the anchors file and the anchors parsed from
/// it, and the verifier (with its copy of the server's certificate).
struct TlsBuffers {
    read: [u8; READ_BUFFER],
    write: [u8; WRITE_BUFFER],
}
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

/// Why the fetch failed.
enum Failure {
    /// The URL or arguments.
    Usage(&'static str),
    Network(Status),
    Service(AxiomError),
    Http(Error),
    /// A response that is not 2xx: its status.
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

/// What the response said, kept for the report.
struct Response {
    status: u16,
    reason: [u8; 64],
    reason_len: usize,
    location: [u8; 200],
    location_len: usize,
}

fn run(start: &Start) -> u64 {
    let Some(console) = start.console() else {
        return 2;
    };
    let mut out = Out(console);
    let mut words = start.args().unwrap_or("").split_whitespace();
    let (Some(url), file, None) = (words.next(), words.next(), words.next()) else {
        let _ = writeln!(out, "usage: fetch <url> [file]");
        return 2;
    };
    let (Some(parser), Some(directory)) = (PARSER.take(), start.directory()) else {
        return 2;
    };
    let mut response = Response {
        status: 0,
        reason: [0; 64],
        reason_len: 0,
        location: [0; 200],
        location_len: 0,
    };
    let result = fetch(start, &mut out, parser, url, file, directory, &mut response);
    match result {
        Ok(saved) => {
            if let (Some(file), Some(bytes)) = (file, saved) {
                let _ = writeln!(out, "fetch: saved {bytes} bytes to {file}");
            }
            0
        }
        Err(failure) => {
            let _ = write!(out, "fetch: {url}: ");
            let _ = match failure {
                Failure::Usage(why) => writeln!(out, "{why}"),
                Failure::Network(status) => writeln!(out, "{}", why(status)),
                Failure::Service(error) => writeln!(out, "the network service: {error:?}"),
                Failure::Http(error) => writeln!(out, "{}", http_why(error)),
                Failure::Write(error) => writeln!(out, "writing the file: {error:?}"),
                Failure::TimedOut => writeln!(out, "timed out"),
                Failure::Tls(why) => writeln!(out, "{why}"),
                Failure::Refused(refusal) => writeln!(out, "{refusal}"),
                Failure::Handshake(error) => writeln!(out, "the TLS handshake failed ({error:?})"),
                Failure::Status => {
                    let reason =
                        core::str::from_utf8(&response.reason[..response.reason_len]).unwrap_or("");
                    let _ = write!(out, "{} {reason}", response.status);
                    match core::str::from_utf8(&response.location[..response.location_len]) {
                        Ok(location) if !location.is_empty() => {
                            writeln!(out, "; redirect to {location} not followed")
                        }
                        _ => writeln!(out),
                    }
                }
            };
            1
        }
    }
}

fn why(status: Status) -> &'static str {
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
    let parsed = http_client::parse_url(url).map_err(|error| {
        Failure::Usage(match error {
            UrlError::UnsupportedScheme => "only http:// and https:// URLs are supported",
            UrlError::Malformed | UrlError::TooLong => "not a valid URL",
        })
    })?;
    let mut request = [0u8; 512];
    let length = http_client::write_request(&mut request, &parsed)
        .ok_or(Failure::Usage("not a valid URL"))?;
    let network = start
        .handle(process::NETWORK_SLOT)
        .ok_or(Failure::Usage("no network service"))?;
    // HTTPS starts only with a clock, random bytes, and anchors.
    let tls = match parsed.secure {
        true => Some(prepare_tls(out.0, directory, parsed.host)?),
        false => None,
    };
    let control = connect(network).map_err(Failure::Service)?;
    let connection = (|| {
        let address = match net_protocol::parse_ipv4(parsed.host) {
            Some(address) => address,
            None => {
                let reply = resolve(control, parsed.host).map_err(Failure::Service)?;
                if reply.status != Status::Ok {
                    return Err(Failure::Network(reply.status));
                }
                reply.address
            }
        };
        open(control, address, parsed.port)
    })();
    let _ = user_runtime::close(control);
    let connection = connection?;
    // The body goes to `file.part` until it is complete.
    let mut temporary = [0u8; 256];
    let temporary = match file {
        Some(file) => {
            let name =
                temporary_name(file, &mut temporary).ok_or(Failure::Usage("file name too long"))?;
            Some(name)
        }
        None => None,
    };
    let mut sink = match temporary {
        Some(name) => {
            let flags = u64::from(Rights::WRITE.bits()) | CREATE | EXCLUSIVE;
            match user_runtime::open(directory, name, flags) {
                Ok(handle) => Sink::File(handle, 0),
                Err(error) => {
                    let _ = user_runtime::close(connection);
                    return Err(Failure::Write(error));
                }
            }
        }
        None => Sink::Console,
    };
    parser.reset(MAX_BODY);
    let result = match tls {
        None => exchange(
            out,
            parser,
            &mut Transport::Plain(connection),
            &request[..length],
            &mut sink,
            response,
        ),
        Some(tls) => handshake(tls, connection, parsed.host).and_then(|mut transport| {
            exchange(
                out,
                parser,
                &mut transport,
                &request[..length],
                &mut sink,
                response,
            )
        }),
    };
    // Closing the connection aborts it if it is still open.
    let _ = user_runtime::close(connection);
    match (sink, file, temporary) {
        (Sink::File(handle, bytes), Some(file), Some(name)) => {
            let _ = user_runtime::close(handle);
            let saved = result.and_then(|()| {
                user_runtime::rename(directory, name, file).map_err(Failure::Write)?;
                user_runtime::sync(directory).map_err(Failure::Write)?;
                Ok(Some(bytes))
            });
            if saved.is_err() {
                let _ = user_runtime::unlink(directory, name);
            }
            saved
        }
        _ => result.map(|()| None),
    }
}

/// `file` with `.part` appended.
fn temporary_name<'a>(file: &str, out: &'a mut [u8; 256]) -> Option<&'a str> {
    let length = file.len() + 5;
    let slot = out.get_mut(..length)?;
    slot[..file.len()].copy_from_slice(file.as_bytes());
    slot[file.len()..].copy_from_slice(b".part");
    core::str::from_utf8(slot).ok()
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
        match event {
            Event::Head(head) => {
                response.status = head.status;
                let reason = head.reason().as_bytes();
                let n = reason.len().min(response.reason.len());
                response.reason[..n].copy_from_slice(&reason[..n]);
                response.reason_len = n;
                if let Some(location) = head.location() {
                    let n = location.len().min(response.location.len());
                    response.location[..n].copy_from_slice(&location.as_bytes()[..n]);
                    response.location_len = n;
                }
                if !head.success() {
                    failure = Some(Failure::Status);
                    return false;
                }
                true
            }
            Event::Data(data) => match sink {
                Sink::Console => {
                    let _ = user_runtime::write_all(out.0, data);
                    true
                }
                Sink::File(handle, bytes) => match write_all(*handle, data) {
                    Ok(()) => {
                        *bytes += data.len() as u64;
                        true
                    }
                    Err(error) => {
                        failure = Some(Failure::Write(error));
                        false
                    }
                },
            },
            Event::End => true,
        }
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
                let message = receive(*connection, &mut received)?;
                match message {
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

/// One message on a connection's channel (ADR 0026).
enum Message<'b> {
    Data(&'b [u8]),
    Close(Status),
}

/// Waits (at most [`IDLE`] ticks) for the next message.
fn receive(connection: Handle, received: &mut [u8; MAX_MESSAGE]) -> Result<Message<'_>, Failure> {
    match user_runtime::wait_any(&[connection], IDLE) {
        Ok(_) => {}
        Err(AxiomError::TimedOut) => return Err(Failure::TimedOut),
        Err(error) => return Err(Failure::Service(error)),
    }
    let (length, _) = match user_runtime::receive(connection, received, &mut []) {
        Ok(received) => received,
        // The channel closed without a CLOSE: the service ended.
        Err(error) => return Err(Failure::Service(error)),
    };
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
/// message (it cannot take one split across records; ADR 0031).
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
                if user_runtime::random(&mut self.pool).is_err() {
                    let _ = user_runtime::write_all(
                        self.console,
                        b"fetch: random bytes failed during the handshake\n",
                    );
                    user_runtime::exit(1);
                }
                self.used = 0;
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
    let (Some(file), Some(anchors)) = (ANCHORS_FILE.take(), ANCHORS.take()) else {
        return Err(Failure::Tls("HTTPS was already used"));
    };
    let flags = u64::from(Rights::READ.bits());
    let handle = user_runtime::open(directory, ANCHORS_PATH, flags)
        .map_err(|_| Failure::Tls("no trust anchors (/disk/etc/anchors)"))?;
    let mut length = 0;
    let read = loop {
        let Some(space) = file.get_mut(length..) else {
            break Err(());
        };
        match user_runtime::read(handle, space) {
            Ok(0) => break Ok(()),
            Ok(n) => length += n,
            Err(_) => break Err(()),
        }
        if length == MAX_ANCHORS_FILE {
            // One more byte would be too many.
            let mut extra = [0u8; 1];
            break match user_runtime::read(handle, &mut extra) {
                Ok(0) => Ok(()),
                _ => Err(()),
            };
        }
    };
    let _ = user_runtime::close(handle);
    read.map_err(|()| Failure::Tls("the trust anchors are invalid"))?;
    let file: &'static [u8; MAX_ANCHORS_FILE] = file;
    let count = tls_client::parse_anchors(&file[..length], anchors)
        .map_err(|_| Failure::Tls("the trust anchors are invalid"))?;
    let anchors: &'static [TrustAnchor<'static>; MAX_ANCHORS] = anchors;
    Ok(&anchors[..count])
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
    let config = match net_protocol::parse_ipv4(host) {
        Some(_) => tls_client::config(None),
        None => tls_client::config(Some(host)),
    };
    let mut provider = Provider {
        verifier,
        rng: entropy,
    };
    match connection.open(TlsContext::new(&config, &mut provider)) {
        Ok(()) => Ok(Transport::Tls(connection)),
        Err(error) => Err(match provider.verifier.refusal() {
            Some(refusal) => Failure::Refused(refusal),
            None => tls_failure(error),
        }),
    }
}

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
    match sent {
        Ok(()) => Ok(client),
        Err(error) => {
            let _ = user_runtime::close(client);
            Err(error)
        }
    }
}

/// Asks the service and waits for its one reply. A request carrying an
/// endpoint is retried while `Busy` (ADR 0026: right after the connect
/// message, our channel's other end may still be queued).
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
    ResolveReply::decode(bytes)
        .or_else(|| {
            net_protocol::reply_status(bytes)
                .map(|status| ResolveReply::failed(status, net_protocol::Problem::None))
        })
        .ok_or(AxiomError::InvalidArgument)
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
    let result = asked.map_err(Failure::Service).and_then(|length| {
        let bytes = &reply[..length];
        OpenReply::decode(bytes)
            .map(|reply| reply.status)
            .or_else(|| net_protocol::reply_status(bytes))
            .ok_or(Failure::Service(AxiomError::InvalidArgument))
    });
    match result {
        Ok(Status::Ok) => Ok(mine),
        Ok(status) => {
            let _ = user_runtime::close(mine);
            Err(Failure::Network(status))
        }
        Err(failure) => {
            let _ = user_runtime::close(mine);
            Err(failure)
        }
    }
}
