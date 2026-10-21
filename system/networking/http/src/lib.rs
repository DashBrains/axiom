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
#![warn(clippy::indexing_slicing, clippy::string_slice)]

use core::fmt::{self, Write as _};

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

/// A URL's scheme.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scheme {
    Http,
    /// The caller runs TLS under the request.
    Https,
}

impl Scheme {
    /// The port used when the URL names none.
    pub const fn default_port(self) -> u16 {
        match self {
            Self::Http => 80,
            Self::Https => 443,
        }
    }
}

/// An `http://` or `https://` URL.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Url<'a> {
    pub scheme: Scheme,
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

impl fmt::Display for UrlError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::UnsupportedScheme => "only http:// and https:// URLs are supported",
            Self::Malformed | Self::TooLong => "not a valid URL",
        })
    }
}

impl core::error::Error for UrlError {}

/// Parses `http://host[:port][/path][?query][#fragment]`. The host is a
/// name or a dotted address (letters, digits, `.`, `-`); no user
/// information; the path is printable ASCII without spaces.
///
/// # Errors
///
/// [`UrlError`] says whether the scheme, the text, or the length is the
/// problem.
pub fn parse_url(text: &str) -> Result<Url<'_>, UrlError> {
    if text.len() > MAX_URL {
        return Err(UrlError::TooLong);
    }

    let (scheme, rest) = text.split_once("://").ok_or(UrlError::Malformed)?;
    let scheme = if scheme.eq_ignore_ascii_case("http") {
        Scheme::Http
    } else if scheme.eq_ignore_ascii_case("https") {
        Scheme::Https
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
        None => (authority, scheme.default_port()),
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
        scheme,
        host,
        port,
        path,
    })
}

/// A byte writer over a slice, for the request.
struct Writer<'a> {
    out: &'a mut [u8],
    len: usize,
}

impl fmt::Write for Writer<'_> {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        let bytes = text.as_bytes();
        let end = self.len.checked_add(bytes.len()).ok_or(fmt::Error)?;
        let slot = self.out.get_mut(self.len..end).ok_or(fmt::Error)?;

        slot.copy_from_slice(bytes);
        self.len = end;
        Ok(())
    }
}

/// Writes the GET request for `url` into `out`; returns its length, or
/// `None` if it does not fit.
pub fn write_request(out: &mut [u8], url: &Url<'_>) -> Option<usize> {
    let mut writer = Writer { out, len: 0 };
    write_request_to(&mut writer, url).ok()?;
    Some(writer.len)
}

fn write_request_to(writer: &mut Writer<'_>, url: &Url<'_>) -> fmt::Result {
    let slash = if url.path.starts_with('/') { "" } else { "/" };
    write!(
        writer,
        "GET {slash}{} HTTP/1.1\r\nHost: {}",
        url.path, url.host
    )?;

    // The default port of the scheme is left out.
    if url.port != url.scheme.default_port() {
        write!(writer, ":{}", url.port)?;
    }

    write!(
        writer,
        "\r\nUser-Agent: {USER_AGENT}\r\nAccept: */*\r\nConnection: close\r\n\r\n"
    )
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

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Malformed => "malformed response",
            Self::HeadTooLarge => "response header too large",
            Self::TooManyHeaders => "too many header lines",
            Self::ConflictingLength => "conflicting body lengths",
            Self::UnsupportedEncoding => "unsupported transfer coding",
            Self::BadChunk => "invalid chunked framing",
            Self::Truncated => "connection closed before the end of the body",
            Self::ExcessData => "data after the end of the body",
            Self::BodyTooLarge => "body too large",
            Self::Stopped => "stopped",
        })
    }
}

impl core::error::Error for Error {}

/// How the body is delimited.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Framing {
    /// Everything until the connection closes.
    UntilClose,
    /// A `Content-Length` body of this many bytes.
    Length(u64),
    /// `Transfer-Encoding: chunked`.
    Chunked,
}

/// At most `N` bytes of printable ASCII.
#[derive(Clone, Copy, Debug)]
struct Text<const N: usize> {
    bytes: [u8; N],
    len: usize,
}

impl<const N: usize> Text<N> {
    const EMPTY: Self = Self {
        bytes: [0; N],
        len: 0,
    };

    /// `None` if `value` is longer than `N`.
    fn new(value: &[u8]) -> Option<Self> {
        let mut text = Self::EMPTY;
        text.bytes.get_mut(..value.len())?.copy_from_slice(value);
        text.len = value.len();
        Some(text)
    }

    fn as_str(&self) -> &str {
        let bytes = self.bytes.get(..self.len).unwrap_or(&[]);
        core::str::from_utf8(bytes).unwrap_or("")
    }
}

/// The response's head.
#[derive(Clone, Copy, Debug)]
pub struct Head {
    pub status: u16,
    reason: Text<MAX_REASON>,
    pub framing: Framing,
    location: Option<Text<MAX_LOCATION>>,
}

impl Head {
    const EMPTY: Self = Self {
        status: 0,
        reason: Text::EMPTY,
        framing: Framing::UntilClose,
        location: None,
    };

    /// The reason phrase: printable ASCII and tabs.
    pub fn reason(&self) -> &str {
        self.reason.as_str()
    }

    /// The `Location` header, if any (and short enough to keep): printable
    /// ASCII.
    pub fn location(&self) -> Option<&str> {
        self.location.as_ref().map(Text::as_str)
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
    /// The CR after a chunk's data.
    ChunkCr,
    /// The LF after a chunk's data.
    ChunkLf,
    /// Trailer lines after the last chunk.
    Trailers,
    Done,
}

/// The next piece of a body of `left` bytes in `input`: the data, the
/// rest of the input, and what is left of the body.
fn split_body(input: &[u8], left: u64) -> (&[u8], &[u8], u64) {
    let available = u64::try_from(input.len()).unwrap_or(u64::MAX);
    let taken = left.min(available);
    let n = usize::try_from(taken).unwrap_or(input.len());
    let (data, rest) = input.split_at_checked(n).unwrap_or((input, &[]));

    (data, rest, left - taken)
}

/// A part of the response that is read up to a terminator, within a limit.
struct Section {
    terminator: &'static [u8],
    /// The most bytes the buffer holds while reading it.
    limit: usize,
    /// What a section over its limit is.
    too_long: Error,
}

const HEAD: Section = Section {
    terminator: b"\r\n\r\n",
    limit: MAX_HEAD,
    too_long: Error::HeadTooLarge,
};
const CHUNK_SIZE_LINE: Section = Section {
    terminator: b"\r\n",
    limit: MAX_CHUNK_LINE,
    too_long: Error::BadChunk,
};
/// Trailer lines add up in the buffer, within the size of a head.
const TRAILER_LINE: Section = Section {
    terminator: b"\r\n",
    limit: MAX_HEAD,
    too_long: Error::HeadTooLarge,
};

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
    ///
    /// # Errors
    ///
    /// [`Error`] for a response that breaks the module's rules, a body over
    /// the limit, or a sink that stopped.
    pub fn feed(
        &mut self,
        mut input: &[u8],
        sink: &mut impl FnMut(Event<'_>) -> bool,
    ) -> Result<(), Error> {
        while let Some((&first, after_first)) = input.split_first() {
            input = match self.state {
                State::Head => self.take_head(input, sink)?,
                State::Length(left) => {
                    let (data, rest, left) = split_body(input, left);
                    self.data(data, sink)?;

                    self.state = State::Length(left);
                    if left == 0 {
                        self.end(sink)?;
                    }
                    rest
                }
                State::UntilClose => {
                    self.data(input, sink)?;
                    &[]
                }
                State::ChunkSize => self.take_chunk_size(input)?,
                State::ChunkData(left) => {
                    let (data, rest, left) = split_body(input, left);
                    self.data(data, sink)?;

                    self.state = match left {
                        0 => State::ChunkCr,
                        left => State::ChunkData(left),
                    };
                    rest
                }
                State::ChunkCr => {
                    if first != b'\r' {
                        return Err(Error::BadChunk);
                    }
                    self.state = State::ChunkLf;
                    after_first
                }
                State::ChunkLf => {
                    if first != b'\n' {
                        return Err(Error::BadChunk);
                    }
                    self.state = State::ChunkSize;
                    after_first
                }
                State::Trailers => self.take_trailers(input, sink)?,
                State::Done => return Err(Error::ExcessData),
            };
        }
        Ok(())
    }

    /// The connection closed: the response must be complete (or end with
    /// the close).
    ///
    /// # Errors
    ///
    /// [`Error::Truncated`] if the body is not complete, or the sink's
    /// refusal of the end.
    pub fn finish(&mut self, sink: &mut impl FnMut(Event<'_>) -> bool) -> Result<(), Error> {
        match self.state {
            State::Done => Ok(()),
            State::UntilClose => self.end(sink),
            State::Head
            | State::Length(_)
            | State::ChunkSize
            | State::ChunkData(_)
            | State::ChunkCr
            | State::ChunkLf
            | State::Trailers => Err(Error::Truncated),
        }
    }

    fn data(&mut self, data: &[u8], sink: &mut impl FnMut(Event<'_>) -> bool) -> Result<(), Error> {
        if data.is_empty() {
            return Ok(());
        }

        let received = u64::try_from(data.len()).unwrap_or(u64::MAX);
        self.body = self.body.saturating_add(received);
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

    /// The bytes accumulated so far.
    fn buffered(&self) -> &[u8] {
        self.buffer.get(..self.len).unwrap_or(&[])
    }

    /// Accumulates `input` into the buffer up to and including the first
    /// `section.terminator` (searched from the start of the buffer).
    /// Returns the rest of the input once the terminator is found, or
    /// `None` with all of `input` taken.
    fn accumulate<'i>(
        &mut self,
        input: &'i [u8],
        section: &Section,
    ) -> Result<Option<&'i [u8]>, Error> {
        for (i, &byte) in input.iter().enumerate() {
            let slot = self
                .buffer
                .get_mut(self.len)
                .filter(|_| self.len < section.limit);
            let Some(slot) = slot else {
                return Err(section.too_long);
            };
            *slot = byte;
            self.len += 1;

            if self.buffered().ends_with(section.terminator) {
                return Ok(Some(input.get(i + 1..).unwrap_or(&[])));
            }
        }
        Ok(None)
    }

    fn take_head<'i>(
        &mut self,
        input: &'i [u8],
        sink: &mut impl FnMut(Event<'_>) -> bool,
    ) -> Result<&'i [u8], Error> {
        let accumulated = self.accumulate(input, &HEAD)?;
        let Some(rest) = accumulated else {
            return Ok(&[]);
        };

        self.head = parse_head(self.buffered())?;
        if let Framing::Length(length) = self.head.framing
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
        match (no_body, head.framing) {
            (true, _) | (false, Framing::Length(0)) => self.end(sink)?,
            (false, Framing::Chunked) => self.state = State::ChunkSize,
            (false, Framing::Length(length)) => self.state = State::Length(length),
            (false, Framing::UntilClose) => self.state = State::UntilClose,
        }
        Ok(rest)
    }

    fn take_chunk_size<'i>(&mut self, input: &'i [u8]) -> Result<&'i [u8], Error> {
        let accumulated = self.accumulate(input, &CHUNK_SIZE_LINE)?;
        let Some(rest) = accumulated else {
            return Ok(&[]);
        };

        let line = self
            .buffered()
            .strip_suffix(b"\r\n")
            .ok_or(Error::BadChunk)?;
        let digits = line.split(|&b| b == b';').next().unwrap_or(&[]);
        let valid =
            !digits.is_empty() && digits.len() <= 15 && digits.iter().all(u8::is_ascii_hexdigit);
        if !valid {
            return Err(Error::BadChunk);
        }

        let size = digits.iter().fold(0u64, |size, &b| {
            size * 16 + u64::from(char::from(b).to_digit(16).unwrap_or(0))
        });

        self.len = 0;
        self.state = match size {
            0 => State::Trailers,
            size => State::ChunkData(size),
        };
        Ok(rest)
    }

    fn take_trailers<'i>(
        &mut self,
        input: &'i [u8],
        sink: &mut impl FnMut(Event<'_>) -> bool,
    ) -> Result<&'i [u8], Error> {
        // One line at a time: an empty one ends the response.
        let accumulated = self.accumulate(input, &TRAILER_LINE)?;
        let Some(rest) = accumulated else {
            return Ok(&[]);
        };

        // The fields, not `buffered`: the line is used while counting.
        let filled = self.buffer.get(..self.len).unwrap_or(&[]);
        let lines = filled.strip_suffix(b"\r\n").ok_or(Error::Malformed)?;
        let line = match lines.windows(2).rposition(|pair| pair == b"\r\n") {
            Some(at) => lines.get(at + 2..).unwrap_or(&[]),
            None => lines,
        };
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

    let (name, colon_and_value) = line.split_at(colon);
    let value = colon_and_value.strip_prefix(b":").ok_or(Error::Malformed)?;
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
    let kept = reason.get(..MAX_REASON).unwrap_or(reason);
    head.reason = Text::new(kept).ok_or(Error::Malformed)?;

    Ok(())
}

/// Keeps a `Location` value that fits. `fetch` prints it, so a value that is
/// not printable ASCII refuses the response, even when it is too long to
/// keep.
fn read_location(value: &[u8], head: &mut Head) -> Result<(), Error> {
    if !value.iter().copied().all(is_printable_ascii) {
        return Err(Error::Malformed);
    }

    if let Some(text) = Text::new(value) {
        head.location = (!value.is_empty()).then_some(text);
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
    let mut length = None;
    let mut chunked = false;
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

            let this = value
                .iter()
                .fold(0u64, |n, &d| n * 10 + u64::from(d - b'0'));
            if length.is_some_and(|known| known != this) {
                return Err(Error::ConflictingLength);
            }
            length = Some(this);
        } else if name.eq_ignore_ascii_case(b"transfer-encoding") {
            if chunked || !value.eq_ignore_ascii_case(b"chunked") {
                return Err(Error::UnsupportedEncoding);
            }
            chunked = true;
        } else if name.eq_ignore_ascii_case(b"location") {
            read_location(value, &mut parsed)?;
        }
    }

    parsed.framing = match (length, chunked) {
        (Some(_), true) => return Err(Error::ConflictingLength),
        (Some(length), false) => Framing::Length(length),
        (None, true) => Framing::Chunked,
        (None, false) => Framing::UntilClose,
    };
    Ok(parsed)
}

#[cfg(test)]
mod tests;
