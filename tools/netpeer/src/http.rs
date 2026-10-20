//! The peer's HTTP server, on TCP port 80 of `10.0.2.2`. It takes one
//! request per connection, checks it is exactly what `fetch` sends (a GET,
//! HTTP/1.1, a `Host` of the peer, `Connection: close`), answers by path,
//! and closes.
//!
//! | path | response |
//! |---|---|
//! | `/small.txt` | 200, 19 bytes (`hello from netpeer\n`) |
//! | `/big.bin` | 200, 20,000 bytes (`i % 251`): many segments |
//! | `/chunked.txt` | 200, chunked (an extension, a trailer) |
//! | `/close.txt` | 200, no length: the body ends when the connection closes |
//! | `/redirect` | 301 to `/small.txt` |
//! | `/missing` and anything else | 404 |
//! | `/huge-header` | a header line over 4 KiB |
//! | `/many-headers` | 40 header lines |
//! | `/bad-chunk` | a chunk size that is not hex |
//! | `/conflict` | two different `Content-Length`s |
//! | `/te-and-length` | `Content-Length` with `Transfer-Encoding: chunked` |
//! | `/short` | `Content-Length: 1000`, then 10 bytes and the close |
//! | `/silent` | nothing (the client times out) |
//!
//! Log: `http GET PATH -> STATUS (N bytes)`, `http GET /silent -> no
//! answer`, or `bad http from the guest: …`.

use std::fmt;

/// `length` bytes counting 0 to 250, over and over.
pub(crate) fn pattern(length: usize) -> Vec<u8> {
    (0..=250).cycle().take(length).collect()
}

/// The bytes the peer sends for `/big.bin`.
pub(crate) fn big() -> Vec<u8> {
    pattern(20_000)
}

const SMALL: &[u8] = b"hello from netpeer\n";
const CHUNKED_BODY: &[u8] = b"chunked body, in pieces\n";
const CLOSE_BODY: &[u8] = b"no length: until the close\n";
const END_OF_HEAD: &[u8] = b"\r\n\r\n";

fn response(status: &str, headers: &[String], body: &[u8]) -> Vec<u8> {
    let mut out = format!("HTTP/1.1 {status}\r\n").into_bytes();
    for header in headers {
        out.extend_from_slice(header.as_bytes());
        out.extend_from_slice(b"\r\n");
    }
    out.extend_from_slice(b"\r\n");
    out.extend_from_slice(body);

    out
}

fn with_length(status: &str, body: &[u8]) -> Vec<u8> {
    response(
        status,
        &[
            format!("Content-Length: {}", body.len()),
            "Connection: close".into(),
        ],
        body,
    )
}

fn chunked_response(body: Vec<u8>) -> Vec<u8> {
    response("200 OK", &["Transfer-Encoding: chunked".into()], &body)
}

/// `CHUNKED_BODY` in four chunks, one with an extension, and a trailer.
fn chunked_body() -> Vec<u8> {
    let (a, rest) = CHUNKED_BODY.split_at(7);
    let (b, rest) = rest.split_at(1);
    let (c, d) = rest.split_at(5);

    let mut body = Vec::new();
    for (index, part) in [a, b, c, d].iter().enumerate() {
        let extension = if index == 2 { ";name=value" } else { "" };
        body.extend_from_slice(format!("{:x}{extension}\r\n", part.len()).as_bytes());
        body.extend_from_slice(part);
        body.extend_from_slice(b"\r\n");
    }
    body.extend_from_slice(b"0\r\nX-Trailer: yes\r\n\r\n");

    body
}

/// The response to `path`, or `None` for silence.
pub(crate) fn answer(path: &str) -> Option<Vec<u8>> {
    let response = match path {
        "/small.txt" => with_length("200 OK", SMALL),
        "/big.bin" => with_length("200 OK", &big()),
        "/chunked.txt" => chunked_response(chunked_body()),
        "/close.txt" => response("200 OK", &["Connection: close".into()], CLOSE_BODY),
        "/redirect" => response(
            "301 Moved Permanently",
            &[
                "Location: http://peer.axiom.test/small.txt".into(),
                "Content-Length: 0".into(),
            ],
            b"",
        ),
        "/huge-header" => response("200 OK", &[format!("X-Big: {}", "a".repeat(5000))], b""),
        "/many-headers" => {
            let headers: Vec<String> = (0..40).map(|i| format!("X-Header-{i}: value")).collect();

            response("200 OK", &headers, b"")
        }
        "/bad-chunk" => chunked_response(b"zz\r\nnot hex\r\n0\r\n\r\n".to_vec()),
        "/conflict" => response(
            "200 OK",
            &["Content-Length: 5".into(), "Content-Length: 6".into()],
            b"hello!",
        ),
        "/te-and-length" => response(
            "200 OK",
            &[
                "Content-Length: 5".into(),
                "Transfer-Encoding: chunked".into(),
            ],
            b"5\r\nhello\r\n0\r\n\r\n",
        ),
        "/short" => response("200 OK", &["Content-Length: 1000".into()], b"only 10 b\n"),
        "/silent" => return None,
        _ => with_length("404 Not Found", b"not found\n"),
    };

    Some(response)
}

/// Why a request is not what `fetch` sends.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum CheckError {
    NotText,
    NoBlankLine,
    RequestLine(String),
    Path(String),
    Host,
    Connection,
}

impl fmt::Display for CheckError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotText => f.write_str("not text"),
            Self::NoBlankLine => f.write_str("no blank line"),
            Self::RequestLine(line) => write!(f, "request line {line:?}"),
            Self::Path(path) => write!(f, "path {path:?}"),
            Self::Host => f.write_str("Host"),
            Self::Connection => f.write_str("Connection"),
        }
    }
}

/// Whether `value` of a `Host` header names the peer or the far host, with
/// a port only if it is not the scheme's.
fn is_peer_host(value: &str) -> bool {
    let (host, port) = match value.split_once(':') {
        Some((host, port)) => (host, Some(port)),
        None => (value, None),
    };
    let port_ok = port.is_none_or(|port| port.parse::<u16>().is_ok_and(|p| p != 80 && p != 443));
    let named = ["peer.axiom.test", "far.axiom.test"]
        .iter()
        .any(|name| host.eq_ignore_ascii_case(name));

    (named || host == "10.0.2.2" || host == "192.0.2.80") && port_ok
}

/// Checks a complete request (up to its blank line); returns its path.
fn check(request: &[u8]) -> Result<String, CheckError> {
    let text = std::str::from_utf8(request).map_err(|_| CheckError::NotText)?;
    let head = text
        .strip_suffix("\r\n\r\n")
        .ok_or(CheckError::NoBlankLine)?;
    let (request_line, headers) = head.split_once("\r\n").unwrap_or((head, ""));

    let path = request_line
        .strip_prefix("GET ")
        .and_then(|rest| rest.strip_suffix(" HTTP/1.1"))
        .ok_or_else(|| CheckError::RequestLine(request_line.to_string()))?;
    if !path.starts_with('/') || path.contains(' ') {
        return Err(CheckError::Path(path.to_string()));
    }

    let has_host = headers
        .split("\r\n")
        .any(|line| line.strip_prefix("Host: ").is_some_and(is_peer_host));
    if !has_host {
        return Err(CheckError::Host);
    }
    let closes = headers
        .split("\r\n")
        .any(|line| line.eq_ignore_ascii_case("Connection: close"));
    if !closes {
        return Err(CheckError::Connection);
    }

    Ok(path.to_string())
}

/// The first complete request head in `received`, if all of it is there.
pub(crate) fn request_head(received: &[u8]) -> Option<&[u8]> {
    let end = received
        .windows(END_OF_HEAD.len())
        .position(|window| window == END_OF_HEAD)?;

    received.get(..end + END_OF_HEAD.len())
}

/// A response to a request.
pub(crate) struct Answer {
    pub(crate) path: String,
    pub(crate) bytes: Vec<u8>,
}

impl Answer {
    /// The status code, as the log shows it.
    pub(crate) fn status(&self) -> String {
        let code = self.bytes.get(9..12).unwrap_or_default();

        String::from_utf8_lossy(code).into_owned()
    }
}

/// What the server does with a request head.
pub(crate) enum Served {
    Answered(Answer),
    /// A valid request for `/silent`: no answer, the client times out.
    Silent {
        path: String,
    },
    Refused(CheckError),
}

/// Checks the request `head` and chooses the response.
pub(crate) fn serve(head: &[u8]) -> Served {
    let path = match check(head) {
        Ok(path) => path,
        Err(error) => return Served::Refused(error),
    };

    match answer(&path) {
        Some(bytes) => Served::Answered(Answer { path, bytes }),
        None => Served::Silent { path },
    }
}

#[cfg(test)]
mod tests {
    use http_client::{Error, Event, Parser};

    use super::*;

    /// The guest's own parser on a response: body and outcome.
    fn parse(response: &[u8]) -> (Vec<u8>, Result<(), Error>, u16) {
        let mut parser = Parser::new(1 << 20);
        let mut body = Vec::new();
        let mut status = 0;
        let mut sink = |event: Event<'_>| {
            match event {
                Event::Head(head) => status = head.status,
                Event::Data(data) => body.extend_from_slice(data),
                Event::End => {}
            }
            true
        };
        let mut result = parser.feed(response, &mut sink);
        if result.is_ok() {
            result = parser.finish(&mut sink);
        }
        (body, result, status)
    }

    #[test]
    fn every_path_gives_the_guest_its_expected_outcome() {
        let ok = |path: &str| parse(&answer(path).unwrap());
        assert_eq!(ok("/small.txt"), (SMALL.to_vec(), Ok(()), 200));
        assert_eq!(ok("/big.bin"), (big(), Ok(()), 200));
        assert_eq!(ok("/chunked.txt"), (CHUNKED_BODY.to_vec(), Ok(()), 200));
        assert_eq!(ok("/close.txt"), (CLOSE_BODY.to_vec(), Ok(()), 200));
        assert_eq!(ok("/redirect").2, 301);
        assert_eq!(ok("/missing").2, 404);
        assert_eq!(ok("/elsewhere").2, 404);
        assert_eq!(ok("/huge-header").1, Err(Error::HeadTooLarge));
        assert_eq!(ok("/many-headers").1, Err(Error::TooManyHeaders));
        assert_eq!(ok("/bad-chunk").1, Err(Error::BadChunk));
        assert_eq!(ok("/conflict").1, Err(Error::ConflictingLength));
        assert_eq!(ok("/te-and-length").1, Err(Error::ConflictingLength));
        assert_eq!(ok("/short").1, Err(Error::Truncated));
        assert_eq!(answer("/silent"), None);
    }

    #[test]
    fn the_guests_request_is_accepted_and_others_refused() {
        let mut out = [0u8; 512];
        let url = http_client::parse_url("http://peer.axiom.test/big.bin").unwrap();
        let n = http_client::write_request(&mut out, &url).unwrap();
        assert_eq!(check(&out[..n]), Ok("/big.bin".to_string()));
        for bad in [
            &b"POST / HTTP/1.1\r\nHost: peer.axiom.test\r\nConnection: close\r\n\r\n"[..],
            b"GET / HTTP/1.0\r\nHost: peer.axiom.test\r\nConnection: close\r\n\r\n",
            b"GET / HTTP/1.1\r\nHost: elsewhere\r\nConnection: close\r\n\r\n",
            b"GET / HTTP/1.1\r\nHost: peer.axiom.test:443\r\nConnection: close\r\n\r\n",
            b"GET / HTTP/1.1\r\nHost: peer.axiom.test:x\r\nConnection: close\r\n\r\n",
            b"GET / HTTP/1.1\r\nHost: peer.axiom.test\r\n\r\n",
            b"GET x HTTP/1.1\r\nHost: peer.axiom.test\r\nConnection: close\r\n\r\n",
        ] {
            assert!(check(bad).is_err(), "{:?}", std::str::from_utf8(bad));
        }
    }
}
