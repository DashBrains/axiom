//! A bounded HTTP/1.1 client (RFC 9110, RFC 9112) for `fetch`: `http://` and
//! `https://` URLs, the request, and an incremental response parser.
//! It runs in the program, not in the network service: the service carries
//! bytes, and protocols above TCP live in user libraries.
//!
//! - **Incremental:** [`Parser::feed`] takes the response in pieces of any
//!   size (they arrive in at most 255 bytes) and reports the head, then
//!   the body's bytes as they come, and its end. Nothing but the head is
//!   ever held.
//! - **Bounded:** the head is at most [`MAX_HEAD`] bytes and
//!   [`MAX_HEADERS`] lines; a chunk-size line at most [`MAX_CHUNK_LINE`];
//!   trailers at most [`MAX_HEAD`]; the body at most the caller's limit.
//! - **Strict:**
//!   - the status line must be `HTTP/1.0` or `HTTP/1.1`, a 3-digit code
//!     from 200 to 599, and a reason;
//!   - the reason and the `Location` value, which the caller may print to
//!     a terminal, are printable ASCII (the reason may also hold tabs), so
//!     a server cannot smuggle escape sequences into the console;
//!   - lines end in CRLF, header names are tokens, and folded lines are
//!     refused;
//!   - `Content-Length` must be digits, and several different values are
//!     a conflict, as is `Content-Length` with `Transfer-Encoding` (a
//!     request-smuggling shape);
//!   - the only transfer coding is `chunked`, whose sizes are hex (no
//!     more than 15 digits) with extensions ignored, and whose data is
//!     followed by CRLF;
//!   - bytes after a complete body are refused, and a connection that
//!     closes before the end is `Truncated`.
//! - **Framing:** 204 and 304 have no body; otherwise `chunked`, a
//!   `Content-Length`, or everything until the connection closes.
//! - **Not here:** redirects (the head reports `Location`; following it is
//!   the caller's choice), 1xx responses, compression, cookies,
//!   authentication, keep-alive (every request says `Connection: close`).

#![cfg_attr(not(test), no_std)]

use core::fmt;

/// The longest URL taken.
pub const MAX_URL: usize = 250;
/// The longest response head (status line, headers, blank line).
pub const MAX_HEAD: usize = 4096;
/// Header lines in a head (or in the trailers).
pub const MAX_HEADERS: usize = 32;
/// The longest chunk-size line, extensions included.
pub const MAX_CHUNK_LINE: usize = 64;
/// The longest `Location` kept.
pub const MAX_LOCATION: usize = 200;
const MAX_REASON: usize = 64;
const USER_AGENT: &str = "axiom-fetch/0.1";

/// An `http://` or `https://` URL.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Url<'a> {
    /// `https://`: the caller runs TLS under the request.
    pub secure: bool,
    pub host: &'a str,
    /// 80 or 443 unless given.
    pub port: u16,
    /// The path and query, starting with `/` (the fragment removed).
    pub path: &'a str,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UrlError {
    /// Neither `http://` nor `https://`.
    UnsupportedScheme,
    Malformed,
    TooLong,
}

/// Parses `http://host[:port][/path][?query][#fragment]`. The host is a
/// name or a dotted address (letters, digits, `.`, `-`); no user
/// information; the path is printable ASCII without spaces.
pub fn parse_url(text: &str) -> Result<Url<'_>, UrlError> {
    if text.len() > MAX_URL {
        return Err(UrlError::TooLong);
    }

    let (scheme, rest) = text.split_once("://").ok_or(UrlError::Malformed)?;
    let secure = if scheme.eq_ignore_ascii_case("http") {
        false
    } else if scheme.eq_ignore_ascii_case("https") {
        true
    } else {
        return Err(UrlError::UnsupportedScheme);
    };

    let (authority, path) = match rest.find(['/', '?', '#']) {
        Some(at) => rest.split_at(at),
        None => (rest, "/"),
    };
    let (host, port) = match authority.split_once(':') {
        Some((host, port)) => {
            let valid =
                !port.is_empty() && port.len() <= 5 && port.bytes().all(|b| b.is_ascii_digit());
            let port: u16 = port
                .parse()
                .ok()
                .filter(|&port| valid && port != 0)
                .ok_or(UrlError::Malformed)?;
            (host, port)
        }
        None => (authority, if secure { 443 } else { 80 }),
    };

    let host_valid = !host.is_empty()
        && host
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-');
    if !host_valid {
        return Err(UrlError::Malformed);
    }

    // "http://host?q" has an empty path; the request adds the slash.
    let path = path.split('#').next().unwrap_or("/");
    if !path.bytes().all(|b| b.is_ascii_graphic()) {
        return Err(UrlError::Malformed);
    }

    Ok(Url {
        secure,
        host,
        port,
        path,
    })
}

/// A byte writer over a slice, for the request.
struct Writer<'a> {
    out: &'a mut [u8],
    len: usize,
    overflow: bool,
}

impl fmt::Write for Writer<'_> {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        let bytes = text.as_bytes();
        match self.out.get_mut(self.len..self.len + bytes.len()) {
            Some(slot) => {
                slot.copy_from_slice(bytes);
                self.len += bytes.len();
                Ok(())
            }
            None => {
                self.overflow = true;
                Err(fmt::Error)
            }
        }
    }
}

/// Writes the GET request for `url` into `out`; returns its length, or
/// `None` if it does not fit.
pub fn write_request(out: &mut [u8], url: &Url<'_>) -> Option<usize> {
    let mut writer = Writer {
        out,
        len: 0,
        overflow: false,
    };

    let slash = if url.path.starts_with('/') { "" } else { "/" };
    let port = match (url.secure, url.port) {
        (false, 80) | (true, 443) => None,
        (_, port) => Some(port),
    };
    let result = fmt::Write::write_fmt(
        &mut writer,
        format_args!("GET {slash}{} HTTP/1.1\r\nHost: {}", url.path, url.host),
    );
    let result = result.and_then(|()| match port {
        Some(port) => fmt::Write::write_fmt(&mut writer, format_args!(":{port}")),
        None => Ok(()),
    });
    let result = result.and_then(|()| {
        fmt::Write::write_fmt(
            &mut writer,
            format_args!(
                "\r\nUser-Agent: {USER_AGENT}\r\nAccept: */*\r\nConnection: close\r\n\r\n"
            ),
        )
    });

    (result.is_ok() && !writer.overflow).then_some(writer.len)
}

/// Why a response was refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// Not a valid status line or header, or a reason or `Location` that is
    /// not printable ASCII.
    Malformed,
    /// The head is over [`MAX_HEAD`] bytes.
    HeadTooLarge,
    /// Over [`MAX_HEADERS`] header lines.
    TooManyHeaders,
    /// Different `Content-Length`s, or a length with a transfer coding.
    ConflictingLength,
    /// A transfer coding other than `chunked`.
    UnsupportedEncoding,
    /// Chunked framing that is not valid.
    BadChunk,
    /// The connection closed before the end of the body.
    Truncated,
    /// Bytes after the end of the body.
    ExcessData,
    /// More than the caller's limit.
    BodyTooLarge,
    /// The caller's sink asked to stop.
    Stopped,
}

/// The response's head.
#[derive(Clone, Copy, Debug)]
pub struct Head {
    pub status: u16,
    reason: [u8; MAX_REASON],
    reason_len: usize,
    /// The body's length, when known in advance.
    pub length: Option<u64>,
    pub chunked: bool,
    location: [u8; MAX_LOCATION],
    location_len: usize,
}

impl Head {
    const EMPTY: Self = Self {
        status: 0,
        reason: [0; MAX_REASON],
        reason_len: 0,
        length: None,
        chunked: false,
        location: [0; MAX_LOCATION],
        location_len: 0,
    };

    /// The reason phrase: printable ASCII and tabs.
    pub fn reason(&self) -> &str {
        core::str::from_utf8(self.reason.get(..self.reason_len).unwrap_or(&[])).unwrap_or("")
    }

    /// The `Location` header, if any (and short enough to keep): printable
    /// ASCII.
    pub fn location(&self) -> Option<&str> {
        (self.location_len > 0)
            .then(|| core::str::from_utf8(self.location.get(..self.location_len)?).ok())
            .flatten()
    }

    /// Whether the status is 2xx.
    pub fn success(&self) -> bool {
        (200..300).contains(&self.status)
    }
}

/// What the parser reports, in order: the head, the body's bytes, the end.
#[derive(Debug)]
pub enum Event<'a> {
    Head(&'a Head),
    Data(&'a [u8]),
    End,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State {
    Head,
    /// Bytes left of a `Content-Length` body.
    Length(u64),
    /// Everything until the connection closes.
    UntilClose,
    /// A chunk-size line.
    ChunkSize,
    /// Bytes left of a chunk.
    ChunkData(u64),
    /// The CRLF after a chunk's data: how much of it has come.
    ChunkEnd(u8),
    /// Trailer lines after the last chunk.
    Trailers,
    Done,
}

pub struct Parser {
    state: State,
    /// The head, then trailer or chunk-size lines, as they accumulate.
    buffer: [u8; MAX_HEAD],
    len: usize,
    head: Head,
    trailer_lines: usize,
    body: u64,
    max_body: u64,
}

impl Parser {
    /// A parser that refuses bodies over `max_body` bytes.
    pub const fn new(max_body: u64) -> Self {
        Self {
            state: State::Head,
            buffer: [0; MAX_HEAD],
            len: 0,
            head: Head::EMPTY,
            trailer_lines: 0,
            body: 0,
            max_body,
        }
    }

    /// Starts over for a new response (in place: the parser is large).
    pub fn reset(&mut self, max_body: u64) {
        self.state = State::Head;
        self.len = 0;
        self.head = Head::EMPTY;
        self.trailer_lines = 0;
        self.body = 0;
        self.max_body = max_body;
    }

    /// Whether the response is complete.
    pub fn done(&self) -> bool {
        self.state == State::Done
    }

    /// Takes the next bytes of the response; `sink` gets each event and
    /// returns false to stop.
    pub fn feed(
        &mut self,
        mut input: &[u8],
        sink: &mut impl FnMut(Event<'_>) -> bool,
    ) -> Result<(), Error> {
        while !input.is_empty() {
            input = match self.state {
                State::Head => self.take_head(input, sink)?,
                State::Length(left) => {
                    let n = usize::try_from(left).unwrap_or(usize::MAX).min(input.len());
                    let (data, rest) = input.split_at(n);
                    self.data(data, sink)?;

                    self.state = State::Length(left - n as u64);
                    if left == n as u64 {
                        self.end(sink)?;
                    }
                    rest
                }
                State::UntilClose => {
                    self.data(input, sink)?;
                    &[]
                }
                State::ChunkSize => self.take_chunk_size(input, sink)?,
                State::ChunkData(left) => {
                    let n = usize::try_from(left).unwrap_or(usize::MAX).min(input.len());
                    let (data, rest) = input.split_at(n);
                    self.data(data, sink)?;

                    self.state = match left - n as u64 {
                        0 => State::ChunkEnd(0),
                        left => State::ChunkData(left),
                    };
                    rest
                }
                State::ChunkEnd(seen) => {
                    let expected = b"\r\n"[usize::from(seen)];
                    if input[0] != expected {
                        return Err(Error::BadChunk);
                    }

                    self.state = match seen {
                        0 => State::ChunkEnd(1),
                        _ => State::ChunkSize,
                    };
                    &input[1..]
                }
                State::Trailers => self.take_trailers(input, sink)?,
                State::Done => return Err(Error::ExcessData),
            };
        }
        Ok(())
    }

    /// The connection closed: the response must be complete (or end with
    /// the close).
    pub fn finish(&mut self, sink: &mut impl FnMut(Event<'_>) -> bool) -> Result<(), Error> {
        match self.state {
            State::Done => Ok(()),
            State::UntilClose => self.end(sink),
            _ => Err(Error::Truncated),
        }
    }

    fn data(&mut self, data: &[u8], sink: &mut impl FnMut(Event<'_>) -> bool) -> Result<(), Error> {
        if data.is_empty() {
            return Ok(());
        }

        self.body += data.len() as u64;
        if self.body > self.max_body {
            return Err(Error::BodyTooLarge);
        }

        if !sink(Event::Data(data)) {
            return Err(Error::Stopped);
        }
        Ok(())
    }

    fn end(&mut self, sink: &mut impl FnMut(Event<'_>) -> bool) -> Result<(), Error> {
        self.state = State::Done;
        if !sink(Event::End) {
            return Err(Error::Stopped);
        }
        Ok(())
    }

    /// Accumulates `input` into the buffer up to and including the first
    /// `terminator` (searched from the start of the buffer); returns the
    /// rest of the input, and whether the terminator was found.
    fn accumulate<'i>(
        &mut self,
        input: &'i [u8],
        terminator: &[u8],
        limit: usize,
        too_long: Error,
    ) -> Result<(&'i [u8], bool), Error> {
        for (i, &byte) in input.iter().enumerate() {
            let slot = self.buffer.get_mut(self.len).filter(|_| self.len < limit);
            let Some(slot) = slot else {
                return Err(too_long);
            };
            *slot = byte;
            self.len += 1;

            if self.buffer[..self.len].ends_with(terminator) {
                return Ok((&input[i + 1..], true));
            }
        }
        Ok((&[], false))
    }

    fn take_head<'i>(
        &mut self,
        input: &'i [u8],
        sink: &mut impl FnMut(Event<'_>) -> bool,
    ) -> Result<&'i [u8], Error> {
        let (rest, complete) =
            self.accumulate(input, b"\r\n\r\n", MAX_HEAD, Error::HeadTooLarge)?;
        if !complete {
            return Ok(rest);
        }

        self.head = parse_head(&self.buffer[..self.len])?;
        if let Some(length) = self.head.length
            && length > self.max_body
        {
            return Err(Error::BodyTooLarge);
        }

        self.len = 0;
        let head = self.head;
        if !sink(Event::Head(&head)) {
            return Err(Error::Stopped);
        }

        let no_body = matches!(head.status, 204 | 304);
        match (no_body, head.chunked, head.length) {
            (true, _, _) | (false, false, Some(0)) => self.end(sink)?,
            (false, true, _) => self.state = State::ChunkSize,
            (false, false, Some(length)) => self.state = State::Length(length),
            (false, false, None) => self.state = State::UntilClose,
        }
        Ok(rest)
    }

    fn take_chunk_size<'i>(
        &mut self,
        input: &'i [u8],
        sink: &mut impl FnMut(Event<'_>) -> bool,
    ) -> Result<&'i [u8], Error> {
        let (rest, complete) = self.accumulate(input, b"\r\n", MAX_CHUNK_LINE, Error::BadChunk)?;
        if !complete {
            return Ok(rest);
        }

        let line = &self.buffer[..self.len - 2];
        let digits = line.split(|&b| b == b';').next().unwrap_or(&[]);
        let valid =
            !digits.is_empty() && digits.len() <= 15 && digits.iter().all(u8::is_ascii_hexdigit);
        if !valid {
            return Err(Error::BadChunk);
        }

        let size = digits.iter().fold(0u64, |size, &b| {
            size * 16 + u64::from((b as char).to_digit(16).unwrap_or(0))
        });

        self.len = 0;
        self.state = match size {
            0 => State::Trailers,
            size => State::ChunkData(size),
        };
        let _ = sink;

        Ok(rest)
    }

    fn take_trailers<'i>(
        &mut self,
        input: &'i [u8],
        sink: &mut impl FnMut(Event<'_>) -> bool,
    ) -> Result<&'i [u8], Error> {
        // One line at a time: an empty one ends the response.
        let (rest, complete) = self.accumulate(input, b"\r\n", MAX_HEAD, Error::HeadTooLarge)?;
        if !complete {
            return Ok(rest);
        }

        let line_start = self.buffer[..self.len - 2]
            .windows(2)
            .rposition(|pair| pair == b"\r\n")
            .map_or(0, |at| at + 2);
        let line = &self.buffer[line_start..self.len - 2];
        if line.is_empty() {
            self.len = 0;
            return self.end(sink).map(|()| rest);
        }

        self.trailer_lines += 1;
        if self.trailer_lines > MAX_HEADERS {
            return Err(Error::TooManyHeaders);
        }

        parse_header(line)?;
        Ok(rest)
    }
}

/// A header line's name and value (OWS trimmed).
fn parse_header(line: &[u8]) -> Result<(&[u8], &[u8]), Error> {
    let colon = line
        .iter()
        .position(|&b| b == b':')
        .ok_or(Error::Malformed)?;

    let (name, value) = (&line[..colon], &line[colon + 1..]);
    let token = |b: u8| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b);
    if name.is_empty() || !name.iter().all(|&b| token(b)) {
        return Err(Error::Malformed);
    }
    if value.iter().any(|&b| b == b'\r' || b == b'\n' || b == 0) {
        return Err(Error::Malformed);
    }

    Ok((name, value.trim_ascii()))
}

/// The lines of a head, split at each CRLF.
struct CrlfLines<'a> {
    rest: Option<&'a [u8]>,
}

impl<'a> Iterator for CrlfLines<'a> {
    type Item = &'a [u8];

    fn next(&mut self) -> Option<&'a [u8]> {
        let rest = self.rest?;
        match rest.windows(2).position(|pair| pair == b"\r\n") {
            Some(at) => {
                self.rest = rest.get(at + 2..);
                rest.get(..at)
            }
            None => {
                self.rest = None;
                Some(rest)
            }
        }
    }
}

/// Whether `byte` is printable ASCII. The C0 controls (ESC), DEL, and every
/// byte above 0x7e (which includes the UTF-8 form of the C1 controls, such as
/// the CSI introducer U+009B) can start a terminal escape sequence.
fn is_printable_ascii(byte: u8) -> bool {
    matches!(byte, 0x20..=0x7e)
}

/// Reads `HTTP/1.x DDD reason` into `head`. The reason is limited to
/// printable ASCII and tabs (HTTP allows both) because `fetch` prints it;
/// obs-text, which HTTP also allows, is refused for the same reason.
fn parse_status_line(line: &[u8], head: &mut Head) -> Result<(), Error> {
    // Lines end in CRLF: a CR or LF left inside one is malformed.
    if line.iter().any(|&b| b == b'\r' || b == b'\n') {
        return Err(Error::Malformed);
    }

    let rest = line
        .strip_prefix(b"HTTP/1.1 ")
        .or_else(|| line.strip_prefix(b"HTTP/1.0 "))
        .ok_or(Error::Malformed)?;
    let (code, reason) = match rest {
        [a, b, c, b' ', reason @ ..] => ([*a, *b, *c], reason),
        [a, b, c] => ([*a, *b, *c], &[][..]),
        _ => return Err(Error::Malformed),
    };
    if !code.iter().all(u8::is_ascii_digit) {
        return Err(Error::Malformed);
    }

    head.status = code.iter().fold(0u16, |n, &d| n * 10 + u16::from(d - b'0'));
    if !(200..=599).contains(&head.status) {
        return Err(Error::Malformed);
    }

    if !reason.iter().all(|&b| b == b'\t' || is_printable_ascii(b)) {
        return Err(Error::Malformed);
    }
    let reason = &reason[..reason.len().min(MAX_REASON)];
    head.reason[..reason.len()].copy_from_slice(reason);
    head.reason_len = reason.len();

    Ok(())
}

/// Keeps a `Location` value that fits. `fetch` prints it, so a value that is
/// not printable ASCII refuses the response, even when it is too long to
/// keep.
fn read_location(value: &[u8], head: &mut Head) -> Result<(), Error> {
    if !value.iter().copied().all(is_printable_ascii) {
        return Err(Error::Malformed);
    }

    if value.len() <= MAX_LOCATION {
        head.location[..value.len()].copy_from_slice(value);
        head.location_len = value.len();
    }

    Ok(())
}

fn parse_head(head: &[u8]) -> Result<Head, Error> {
    let body = head.strip_suffix(b"\r\n\r\n").ok_or(Error::Malformed)?;
    let mut lines = CrlfLines { rest: Some(body) };
    let status_line = lines.next().ok_or(Error::Malformed)?;

    let mut parsed = Head::EMPTY;
    parse_status_line(status_line, &mut parsed)?;

    let mut count = 0;
    let mut transfer_encoding = false;
    for line in lines {
        if line.iter().any(|&b| b == b'\r' || b == b'\n') {
            return Err(Error::Malformed);
        }
        if line.first().is_some_and(|&b| b == b' ' || b == b'\t') {
            // Obsolete line folding.
            return Err(Error::Malformed);
        }

        count += 1;
        if count > MAX_HEADERS {
            return Err(Error::TooManyHeaders);
        }

        let (name, value) = parse_header(line)?;
        if name.eq_ignore_ascii_case(b"content-length") {
            let valid =
                !value.is_empty() && value.len() <= 18 && value.iter().all(u8::is_ascii_digit);
            if !valid {
                return Err(Error::Malformed);
            }

            let length = value
                .iter()
                .fold(0u64, |n, &d| n * 10 + u64::from(d - b'0'));
            if parsed.length.is_some_and(|known| known != length) {
                return Err(Error::ConflictingLength);
            }
            parsed.length = Some(length);
        } else if name.eq_ignore_ascii_case(b"transfer-encoding") {
            if transfer_encoding || !value.eq_ignore_ascii_case(b"chunked") {
                return Err(Error::UnsupportedEncoding);
            }
            transfer_encoding = true;
            parsed.chunked = true;
        } else if name.eq_ignore_ascii_case(b"location") {
            read_location(value, &mut parsed)?;
        }
    }

    if parsed.chunked && parsed.length.is_some() {
        return Err(Error::ConflictingLength);
    }

    Ok(parsed)
}

#[cfg(test)]
mod tests;
