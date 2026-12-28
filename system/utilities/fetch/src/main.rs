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
//!   synced. A failure before the rename removes `file.part` and leaves
//!   `file` as it was. If the sync fails, `fetch` reports it, but `file`
//!   may already hold the new body.
//! - **Limits:** the URL, the head, and the body are bounded (16 MiB);
//!   redirects are reported, not followed.
//! - **Time:** if nothing arrives for [`IDLE`] ticks, it gives up and
//!   closes the connection (which aborts it).
//! - **Exit status:** 0 for a complete 2xx response, 1 for any failure, 2
//!   for usage.

#![no_std]
#![no_main]

use http_client::{Error, Event, Head, Parser, Scheme, Url, UrlError};
use net_protocol::{
    MAX_MESSAGE, OpenReply, Outcome, Reply, ReplyError, Request, ResolveReply, Status, VERSION,
    stream,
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
use user_runtime::{Out, ServiceConnectError, ServiceRequestError, Start, Static, print, println};

user_runtime::main!(run);

/// Ticks to wait for the connection (and a lookup).
const TIMEOUT: u16 = 500;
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

/// What a URL that cannot be fetched is called.
const INVALID_URL: &str = "not a valid URL";

/// Where the trust anchors are, beneath the base directory.
const ANCHORS_PATH: &str = "disk/etc/anchors";

/// What to fetch, and with what.
struct Job<'a> {
    url: &'a str,
    /// The file to save the body to; the console if there is none.
    file: Option<&'a str>,
    console: Handle,
    directory: Handle,
    /// The network service, if the program was granted it.
    network: Option<Handle>,
}

/// Where the body goes.
enum Sink {
    Console(Out),
    File {
        /// The temporary file.
        handle: Handle,
        written: u64,
    },
}

/// Where a saved body lands: `file`, once complete, renamed from
/// `temporary`, both beneath `directory`.
#[derive(Clone, Copy)]
struct Saving<'a> {
    directory: Handle,
    file: &'a str,
    temporary: &'a str,
}

/// At most `N` bytes of text, cut to fit.
struct Cut<const N: usize> {
    bytes: [u8; N],
    length: usize,
}

impl<const N: usize> Cut<N> {
    const fn new() -> Self {
        Self {
            bytes: [0; N],
            length: 0,
        }
    }

    /// Keeps the first `N` bytes of `text`.
    fn set(&mut self, text: &str) {
        let source = text.as_bytes();
        let length = source.len().min(N);
        if let (Some(copy), Some(kept)) = (self.bytes.get_mut(..length), source.get(..length)) {
            copy.copy_from_slice(kept);
        }

        self.length = length;
    }

    /// The text kept; empty if the cut fell inside a character.
    fn as_str(&self) -> &str {
        let bytes = self.bytes.get(..self.length).unwrap_or(&[]);

        core::str::from_utf8(bytes).unwrap_or("")
    }
}

/// What the response said, kept for the report.
struct Response {
    status: u16,
    reason: Cut<64>,
    location: Cut<200>,
}

impl Response {
    const fn new() -> Self {
        Self {
            status: 0,
            reason: Cut::new(),
            location: Cut::new(),
        }
    }

    /// Keeps the status line and `Location` of `head`, cut to fit.
    fn record(&mut self, head: &Head) {
        self.status = head.status;
        self.reason.set(head.reason());

        if let Some(location) = head.location() {
            self.location.set(location);
        }
    }

    /// The `Location`, if there was one.
    fn location(&self) -> Option<&str> {
        let location = self.location.as_str();

        (!location.is_empty()).then_some(location)
    }
}

/// Why the fetch failed.
enum Failure {
    /// The URL or arguments.
    Usage(&'static str),
    Network(Status),
    Service(AxiomError),
    Request(ServiceRequestError),
    ControlOutcome(Outcome),
    HelloRefused(u8),
    ServiceMessage(&'static str),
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
        println!(out, "usage: fetch <url> [file]");
        return 2;
    };
    let (Some(parser), Some(directory)) = (PARSER.take(), start.directory()) else {
        return 2;
    };

    let job = Job {
        url,
        file,
        console,
        directory,
        network: start.handle(process::NETWORK_SLOT),
    };
    let mut response = Response::new();
    let result = fetch(&job, parser, &mut response);

    report(&job, result, &response)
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
fn report(job: &Job<'_>, result: Result<Option<u64>, Failure>, response: &Response) -> u64 {
    let mut out = Out(job.console);

    match result {
        Ok(saved) => {
            if let (Some(file), Some(bytes)) = (job.file, saved) {
                println!(out, "fetch: saved {} bytes to {}", bytes, file);
            }
            0
        }
        Err(failure) => {
            print!(out, "fetch: {}: ", job.url);
            report_failure(&mut out, failure, response);
            1
        }
    }
}

fn report_failure(out: &mut Out, failure: Failure, response: &Response) {
    match failure {
        Failure::Usage(why) => println!(out, "{}", why),
        Failure::Network(status) => println!(out, "{}", network_why(status)),
        Failure::Request(error) => println!(out, "the network service: {}", error),
        Failure::ServiceMessage(message) => println!(out, "the network service: {}", message),
        Failure::HelloRefused(code) => {
            println!(
                out,
                "the network service: connection refused (outcome {})",
                u16::from(code)
            );
        }
        Failure::ControlOutcome(outcome) => {
            let why = if outcome.may_have_changed() {
                "request outcome unknown"
            } else {
                "request refused"
            };
            println!(
                out,
                "the network service: {} (outcome {})",
                why,
                u16::from(outcome.0)
            );
        }
        Failure::Service(error) => println!(out, "the network service: {:?}", error),
        Failure::Http(error) => println!(out, "{}", error),
        Failure::Write(error) => println!(out, "writing the file: {:?}", error),
        Failure::TimedOut => println!(out, "timed out"),
        Failure::Tls(why) => println!(out, "{}", why),
        Failure::Refused(refusal) => println!(out, "{}", refusal),
        Failure::Handshake(error) => println!(out, "the TLS handshake failed ({:?})", error),
        Failure::Status => {
            print!(out, "{} {}", response.status, response.reason.as_str());
            match response.location() {
                Some(location) => println!(out, "; redirect to {} not followed", location),
                None => println!(out),
            }
        }
    }
}

fn network_why(status: Status) -> &'static str {
    match status {
        Status::Refused => "connection refused",
        Status::OutcomeUnknown => "request outcome unknown",
        Status::Unsupported => "not supported by the service",
        Status::Reset => "connection reset",
        Status::TimedOut => "timed out",
        Status::Unreachable => "unreachable",
        Status::NoRoute => "no route",
        Status::Busy => "too many connections",
        Status::NotFound => "host not found",
        Status::NoAddress => "the host has no IPv4 address",
        Status::NotConfigured => "no address yet (DHCP)",
        Status::DeviceFailed => "the network device has failed",
        Status::Ok | Status::BadRequest | Status::ServerFailure | Status::BadResponse => {
            "the network service failed"
        }
    }
}

/// Fetches the job's URL; returns the bytes saved, if saving to a file.
fn fetch(
    job: &Job<'_>,
    parser: &mut Parser,
    response: &mut Response,
) -> Result<Option<u64>, Failure> {
    let parsed = parse_target(job.url)?;
    let mut request_buffer = [0u8; 512];
    let request = encode_request(&parsed, &mut request_buffer)?;
    let network = job.network.ok_or(Failure::Usage("no network service"))?;

    // HTTPS starts only with a clock, random bytes, and anchors.
    let tls = match parsed.scheme {
        Scheme::Https => Some(prepare_tls(job, parsed.host)?),
        Scheme::Http => None,
    };
    let connection = connect_to(network, parsed.host, parsed.port)?;

    // The body goes to `file.part` until it is complete.
    let mut name_buffer = [0u8; 256];
    let saving = match job.file {
        Some(file) => Some(saving_for(file, job.directory, &mut name_buffer)?),
        None => None,
    };
    let sink = open_sink(job.console, saving).map_err(|error| {
        user_runtime::close_quietly(connection);
        Failure::Write(error)
    })?;

    parser.reset(MAX_BODY);
    let transport = match tls {
        None => Ok(Transport::Plain(connection)),
        Some(tls) => handshake(tls, connection, parsed.host),
    };
    let mut receiver = Receiver {
        parser,
        sink,
        response,
    };
    let result = transport.and_then(|mut transport| {
        transport.send(request)?;
        exchange(&mut transport, &mut receiver)
    });

    // Closing the connection aborts it if it is still open.
    user_runtime::close_quietly(connection);

    finish(receiver.sink, saving, result)
}

fn parse_target(url: &str) -> Result<Url<'_>, Failure> {
    http_client::parse_url(url).map_err(|error| {
        Failure::Usage(match error {
            UrlError::UnsupportedScheme => "only http:// and https:// URLs are supported",
            UrlError::Malformed | UrlError::TooLong => INVALID_URL,
        })
    })
}

fn encode_request<'b>(url: &Url<'_>, buffer: &'b mut [u8; 512]) -> Result<&'b [u8], Failure> {
    let length = http_client::write_request(buffer, url).ok_or(Failure::Usage(INVALID_URL))?;

    buffer.get(..length).ok_or(Failure::Usage(INVALID_URL))
}

/// Opens a connection to `host` through the network service.
fn connect_to(network: Handle, host: &str, port: u16) -> Result<Handle, Failure> {
    let control =
        user_runtime::connect_service(network, VERSION, SLACK).map_err(|error| match error {
            ServiceConnectError::Channel(AxiomError::PeerClosed) => {
                Failure::ServiceMessage("the service is gone")
            }
            ServiceConnectError::Channel(error) => Failure::Service(error),
            ServiceConnectError::Refused(outcome) => {
                match net_protocol::HelloStatus::from_code(outcome.0) {
                    Some(net_protocol::HelloStatus::Busy) => {
                        Failure::ServiceMessage("the service is busy")
                    }
                    Some(net_protocol::HelloStatus::Unsupported) => {
                        Failure::ServiceMessage("unsupported protocol version")
                    }
                    Some(net_protocol::HelloStatus::Accepted) | None => {
                        Failure::HelloRefused(outcome.0)
                    }
                }
            }
            ServiceConnectError::Malformed(_) => {
                Failure::ServiceMessage("invalid connection reply")
            }
        })?;
    let connection = address_of(control, host).and_then(|address| open(control, address, port));
    user_runtime::close_quietly(control);

    connection
}

/// `host` as an address: itself if it is one, else resolved by the service.
fn address_of(control: Handle, host: &str) -> Result<[u8; 4], Failure> {
    if let Some(address) = net_protocol::parse_ipv4(host) {
        return Ok(address);
    }

    let reply = resolve(control, host)?;
    if reply.status != Status::Ok {
        return Err(Failure::Network(reply.status));
    }

    Ok(reply.address)
}

fn saving_for<'a>(
    file: &'a str,
    directory: Handle,
    buffer: &'a mut [u8; 256],
) -> Result<Saving<'a>, Failure> {
    let temporary = temporary_name(file, buffer).ok_or(Failure::Usage("file name too long"))?;

    Ok(Saving {
        directory,
        file,
        temporary,
    })
}

/// `file` with `.part` appended.
fn temporary_name<'a>(file: &str, out: &'a mut [u8; 256]) -> Option<&'a str> {
    const SUFFIX: &[u8] = b".part";

    let length = file.len() + SUFFIX.len();
    let slot = out.get_mut(..length)?;
    let (name, suffix) = slot.split_at_mut_checked(file.len())?;
    name.copy_from_slice(file.as_bytes());
    suffix.copy_from_slice(SUFFIX);

    core::str::from_utf8(slot).ok()
}

/// The console, or a new temporary file (never an existing one).
fn open_sink(console: Handle, saving: Option<Saving<'_>>) -> Result<Sink, AxiomError> {
    let Some(saving) = saving else {
        return Ok(Sink::Console(Out(console)));
    };

    let flags = u64::from(Rights::WRITE.bits()) | CREATE | EXCLUSIVE;
    let handle = user_runtime::open(saving.directory, saving.temporary, flags)?;

    Ok(Sink::File { handle, written: 0 })
}

/// A saved body is renamed over the file and synced only if the exchange
/// succeeded; any failure removes the temporary file.
fn finish(
    sink: Sink,
    saving: Option<Saving<'_>>,
    result: Result<(), Failure>,
) -> Result<Option<u64>, Failure> {
    let (Sink::File { handle, written }, Some(saving)) = (sink, saving) else {
        return result.map(|()| None);
    };
    user_runtime::close_quietly(handle);

    let saved = result.and_then(|()| {
        user_runtime::rename(saving.directory, saving.temporary, saving.file)
            .map_err(Failure::Write)?;
        user_runtime::sync(saving.directory).map_err(Failure::Write)?;
        Ok(Some(written))
    });
    if saved.is_err() {
        ignore_failure(user_runtime::unlink(saving.directory, saving.temporary));
    }

    saved
}

/// Drops a result whose failure nothing can act on: removing the temporary
/// file of a fetch that already failed.
#[expect(
    clippy::let_underscore_must_use,
    reason = "the single, deliberate discard of a failure no caller can act on"
)]
fn ignore_failure<T, E>(result: Result<T, E>) {
    let _ = result;
}

/// Where a response goes as it arrives: parsed, recorded, and stored.
struct Receiver<'a> {
    parser: &'a mut Parser,
    sink: Sink,
    response: &'a mut Response,
}

/// Takes the response until the connection ends.
fn exchange(transport: &mut Transport<'_>, receiver: &mut Receiver<'_>) -> Result<(), Failure> {
    let Receiver {
        parser,
        sink,
        response,
    } = receiver;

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
            Event::Data(data) => store(sink, data),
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
                let data = piece.get(..length).unwrap_or(&[]);
                if let Err(error) = parser.feed(data, &mut deliver) {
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
fn store(sink: &mut Sink, data: &[u8]) -> Result<(), Failure> {
    match sink {
        Sink::Console(out) => {
            out.put(data);
            Ok(())
        }
        Sink::File { handle, written } => {
            write_all(*handle, data).map_err(Failure::Write)?;
            let length = u64::try_from(data.len()).unwrap_or(u64::MAX);
            *written = written.saturating_add(length);
            Ok(())
        }
    }
}

/// How the response arrives: connection messages, or TLS records on them.
#[expect(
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
                let mut buffer = [0u8; MAX_MESSAGE];

                for chunk in request.chunks(stream::MAX_DATA) {
                    let message = data_message(chunk, &mut buffer)
                        .ok_or(Failure::Service(AxiomError::InvalidArgument))?;
                    send_patiently(*connection, message).map_err(Failure::Service)?;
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
                        let copy = buffer
                            .get_mut(..data.len())
                            .ok_or(Failure::Service(AxiomError::InvalidArgument))?;
                        copy.copy_from_slice(data);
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

/// A `DATA` message carrying `chunk` (at most [`stream::MAX_DATA`] bytes),
/// built in `buffer`.
fn data_message<'b>(chunk: &[u8], buffer: &'b mut [u8; MAX_MESSAGE]) -> Option<&'b [u8]> {
    let length = (stream::Message::Data { bytes: chunk })
        .encode(buffer)
        .ok()?;
    buffer.get(..length)
}

/// One message on a connection's channel.
enum Message<'b> {
    Data(&'b [u8]),
    Close(Status),
}

/// Waits (at most [`IDLE`] ticks) for the next message.
fn receive(connection: Handle, received: &mut [u8; MAX_MESSAGE]) -> Result<Message<'_>, Failure> {
    if let Err(error) = user_runtime::wait_any(&[connection], IDLE) {
        if error == AxiomError::TimedOut {
            return Err(Failure::TimedOut);
        }

        return Err(Failure::Service(error));
    }

    let (length, count) = user_runtime::receive_service(connection, received).map_err(|error| {
        if error == AxiomError::PeerClosed {
            Failure::Network(Status::OutcomeUnknown)
        } else {
            Failure::Service(error)
        }
    })?;
    let bytes = received.get(..length).unwrap_or(&[]);
    match stream::Message::from_service(bytes, count, stream::InputState::Open) {
        Ok(stream::Message::Data { bytes }) => Ok(Message::Data(bytes)),
        Ok(stream::Message::Close { status }) => Ok(Message::Close(status)),
        Ok(stream::Message::Shutdown) | Err(_) => {
            Err(Failure::Service(AxiomError::InvalidArgument))
        }
    }
}

/// A TLS error, as a failure: the stream's own errors keep their meaning.
/// The verifier records a reason for every certificate it refuses, so a
/// certificate error without one is `embedded-tls` failing to parse the
/// message (it cannot take one split across records).
fn tls_failure(error: TlsError) -> Failure {
    if matches!(
        error,
        TlsError::InvalidCertificate | TlsError::InvalidCertificateEntry
    ) {
        return Failure::Tls("the server's certificate message could not be parsed");
    }
    let TlsError::Io(kind) = error else {
        return Failure::Handshake(error);
    };

    if kind == ErrorKind::TimedOut {
        Failure::TimedOut
    } else if kind == ErrorKind::ConnectionReset {
        Failure::Network(Status::Reset)
    } else if kind == ErrorKind::ConnectionAborted {
        Failure::Network(Status::TimedOut)
    } else if kind == ErrorKind::BrokenPipe {
        Failure::Service(AxiomError::PeerClosed)
    } else {
        Failure::Handshake(error)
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
                    let copy = self
                        .buffer
                        .get_mut(..data.len())
                        .ok_or(ErrorKind::InvalidData)?;
                    copy.copy_from_slice(data);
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

        let pending = self.buffer.get(self.start..self.end).unwrap_or(&[]);
        let n = out.len().min(pending.len());
        let (Some(copy), Some(taken)) = (out.get_mut(..n), pending.get(..n)) else {
            return Err(ErrorKind::InvalidData);
        };
        copy.copy_from_slice(taken);
        self.start += n;

        Ok(n)
    }
}

impl embedded_io::Write for Stream {
    fn write(&mut self, bytes: &[u8]) -> Result<usize, ErrorKind> {
        let n = bytes.len().min(stream::MAX_DATA);
        let (chunk, _) = bytes.split_at_checked(n).ok_or(ErrorKind::InvalidData)?;
        let mut buffer = [0u8; MAX_MESSAGE];
        let message = data_message(chunk, &mut buffer).ok_or(ErrorKind::InvalidData)?;

        send_patiently(self.connection, message).map_err(|_| ErrorKind::BrokenPipe)?;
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
            Out(self.console).put(b"fetch: random bytes failed during the handshake\n");
            user_runtime::exit(1);
        }
        self.used = 0;
    }

    /// The next byte of the pool, refilling it when it runs out.
    fn next_byte(&mut self) -> u8 {
        loop {
            if let Some(&byte) = self.pool.get(self.used) {
                self.used += 1;
                return byte;
            }

            self.refill();
        }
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
            *byte = self.next_byte();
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
fn prepare_tls(job: &Job<'_>, host: &str) -> Result<TlsStart, Failure> {
    let now = user_runtime::time().map_err(|_| Failure::Tls("no valid clock, so no HTTPS"))?;
    let entropy = Entropy::new(job.console).map_err(|error| {
        if error == AxiomError::Unavailable {
            Failure::Tls("no entropy source, so no HTTPS")
        } else {
            Failure::Tls("the entropy source failed, so no HTTPS")
        }
    })?;
    let anchors = read_anchors(job.directory)?;
    let (Some(buffers), Some(verifier)) = (TLS_BUFFERS.take(), VERIFIER.take()) else {
        return Err(Failure::Tls("HTTPS was already used"));
    };

    verifier.reset(anchors, now);
    if !verifier.expect_name(host) {
        return Err(Failure::Usage(INVALID_URL));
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
    user_runtime::close_quietly(handle);
    let length = length.ok_or(INVALID)?;

    let file: &'static [u8; MAX_ANCHORS_FILE] = file;
    let text = file.get(..length).ok_or(INVALID)?;
    let count = tls_client::parse_anchors(text, anchors).map_err(|_| INVALID)?;
    let anchors: &'static [TrustAnchor<'static>; MAX_ANCHORS] = anchors;

    anchors.get(..count).ok_or(INVALID)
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

/// Sends one control request and takes its correlated reply.
fn ask<T: Reply>(control: Handle, request: Request<'_>, grants: &[Grant]) -> Result<T, Failure> {
    let mut message = [0; MAX_MESSAGE];
    let length = request
        .encode(&mut message)
        .map_err(|_| Failure::Service(AxiomError::InvalidArgument))?;
    let mut reply = [0; MAX_MESSAGE];
    let (length, count) = user_runtime::request_service(
        control,
        user_runtime::ServiceCall {
            request: message.get(..length).unwrap_or(&[]),
            grants,
            timeout: u64::from(TIMEOUT) + SLACK,
        },
        &mut reply,
    )
    .map_err(Failure::Request)?;

    T::decode(reply.get(..length).unwrap_or(&[]), count).map_err(|error| match error {
        ReplyError::Refused(outcome) => {
            Status::from_code(outcome.0).map_or(Failure::ControlOutcome(outcome), Failure::Network)
        }
        ReplyError::Malformed(_) => Failure::Network(Status::OutcomeUnknown),
    })
}

fn resolve(control: Handle, name: &str) -> Result<ResolveReply, Failure> {
    let request = Request::Resolve {
        timeout: TIMEOUT,
        name: name.as_bytes(),
    };
    ask(control, request, &[])
}

/// Opens a connection and owns its handle until the service accepts it.
fn open(control: Handle, to: [u8; 4], port: u16) -> Result<Handle, Failure> {
    let (mine, theirs) = user_runtime::channel().map_err(Failure::Service)?;
    let request = Request::Open {
        to,
        port,
        timeout: TIMEOUT,
    };
    let asked: Result<OpenReply, Failure> = ask(control, request, &[grant(theirs)]);
    user_runtime::close_quietly(theirs);

    let failure = match asked {
        Ok(reply) if reply.status == Status::Ok => return Ok(mine),
        Ok(reply) => Failure::Network(reply.status),
        Err(failure) => failure,
    };
    user_runtime::close_quietly(mine);

    Err(failure)
}
