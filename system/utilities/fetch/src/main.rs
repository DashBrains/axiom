//! `fetch <url> [file]`: gets an `http://` URL (M23, ADR 0027) and writes
//! the body to the console, or to `file`. It is a client of the network
//! service (`netd`, slot 3): it resolves the host, opens a TCP connection
//! (a channel of its own, ADR 0026), sends one GET, and parses the
//! response as it arrives (`http-client`), never holding the whole body.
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
        Status::NoRoute => "no route (not on the local network)",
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
            UrlError::NotHttp => "only http:// URLs are supported",
            UrlError::Malformed | UrlError::TooLong => "not a valid URL",
        })
    })?;
    let mut request = [0u8; 512];
    let length = http_client::write_request(&mut request, &parsed)
        .ok_or(Failure::Usage("not a valid URL"))?;
    let network = start
        .handle(process::NETWORK_SLOT)
        .ok_or(Failure::Usage("no network service"))?;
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
    let result = exchange(
        out,
        parser,
        connection,
        &request[..length],
        &mut sink,
        response,
    );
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
    connection: Handle,
    request: &[u8],
    sink: &mut Sink,
    response: &mut Response,
) -> Result<(), Failure> {
    let mut message = [0u8; MAX_MESSAGE];
    message[0] = stream::DATA;
    for chunk in request.chunks(stream::MAX_DATA) {
        message[1..1 + chunk.len()].copy_from_slice(chunk);
        send_patiently(connection, &message[..1 + chunk.len()]).map_err(Failure::Service)?;
    }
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
    let mut received = [0u8; MAX_MESSAGE];
    loop {
        match user_runtime::wait_any(&[connection], IDLE) {
            Ok(_) => {}
            Err(AxiomError::TimedOut) => return Err(Failure::TimedOut),
            Err(error) => return Err(Failure::Service(error)),
        }
        let (length, _) = match user_runtime::receive(connection, &mut received, &mut []) {
            Ok(received) => received,
            // The channel closed without a CLOSE: the service ended.
            Err(error) => return Err(Failure::Service(error)),
        };
        match received.get(..length) {
            Some([stream::DATA, data @ ..]) => {
                if let Err(error) = parser.feed(data, &mut deliver) {
                    return Err(failure.take().unwrap_or(Failure::Http(error)));
                }
            }
            Some(&[stream::CLOSE, code]) => {
                let status = Status::from_code(code).unwrap_or(Status::BadRequest);
                if status != Status::Ok && !parser.done() {
                    return Err(Failure::Network(status));
                }
                // The peer closed: the response must be complete.
                return parser
                    .finish(&mut deliver)
                    .map_err(|error| failure.take().unwrap_or(Failure::Http(error)));
            }
            _ => return Err(Failure::Service(AxiomError::InvalidArgument)),
        }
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
