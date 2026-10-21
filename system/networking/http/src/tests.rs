//! Host tests: URLs, the request, and responses fed in every split.

use super::*;

/// Whether the connection closes after the response.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Ending {
    Open,
    Closes,
}

/// What a run reported: the head's status, the body, whether it ended, and
/// the error, if any.
type Outcome = (u16, Vec<u8>, bool, Result<(), Error>);

/// Feeds `response` in pieces of `step` bytes.
fn run(response: &[u8], step: usize, ending: Ending) -> Outcome {
    let mut parser = Parser::new(1 << 20);
    let mut status = 0;
    let mut body = Vec::new();
    let mut ended = false;
    let mut sink = |event: Event<'_>| {
        match event {
            Event::Head(head) => status = head.status,
            Event::Data(data) => body.extend_from_slice(data),
            Event::End => ended = true,
        }
        true
    };
    let mut result = Ok(());
    for piece in response.chunks(step.max(1)) {
        result = parser.feed(piece, &mut sink);
        if result.is_err() {
            break;
        }
    }
    if result.is_ok() && ending == Ending::Closes {
        result = parser.finish(&mut sink);
    }
    (status, body, ended, result)
}

/// The same outcome for every way of cutting the response into pieces.
fn outcome(response: &[u8], ending: Ending) -> Outcome {
    let whole = run(response, response.len(), ending);
    for step in [1, 2, 3, 7, 64, 255] {
        assert_eq!(run(response, step, ending), whole, "step {step}");
    }
    whole
}

#[test]
fn urls_are_parsed_strictly() {
    assert_eq!(
        parse_url("http://peer.axiom.test/small.txt"),
        Ok(Url {
            scheme: Scheme::Http,
            host: "peer.axiom.test",
            port: 80,
            path: "/small.txt"
        })
    );
    assert_eq!(
        parse_url("HTTP://10.0.2.2:8080/a?b=c#frag"),
        Ok(Url {
            scheme: Scheme::Http,
            host: "10.0.2.2",
            port: 8080,
            path: "/a?b=c"
        })
    );
    assert_eq!(
        parse_url("http://host"),
        Ok(Url {
            scheme: Scheme::Http,
            host: "host",
            port: 80,
            path: "/"
        })
    );
    assert_eq!(
        parse_url("http://host?q"),
        Ok(Url {
            scheme: Scheme::Http,
            host: "host",
            port: 80,
            path: "?q"
        })
    );
    assert_eq!(
        parse_url("https://host/a"),
        Ok(Url {
            scheme: Scheme::Https,
            host: "host",
            port: 443,
            path: "/a"
        })
    );
    assert_eq!(
        parse_url("HTTPS://host:8443").map(|u| (u.scheme, u.port)),
        Ok((Scheme::Https, 8443))
    );
    assert_eq!(parse_url("ftp://host/"), Err(UrlError::UnsupportedScheme));
    assert_eq!(
        parse_url("httpss://host/"),
        Err(UrlError::UnsupportedScheme)
    );
    for bad in [
        "host/path",
        "http://",
        "http:///path",
        "http://user@host/",
        "http://host:/",
        "http://host:0/",
        "http://host:65536/",
        "http://host:8x/",
        "http://ho st/",
        "http://host/a b",
        "http://host/\u{7f}",
    ] {
        assert_eq!(parse_url(bad), Err(UrlError::Malformed), "{bad}");
    }

    let long = format!("http://host/{}", "a".repeat(MAX_URL));
    assert_eq!(parse_url(&long), Err(UrlError::TooLong));
}

#[test]
fn requests_are_exact() {
    let mut out = [0u8; 512];
    let url = parse_url("http://peer.axiom.test/small.txt").unwrap();
    let n = write_request(&mut out, &url).unwrap();
    assert_eq!(
        core::str::from_utf8(&out[..n]).unwrap(),
        "GET /small.txt HTTP/1.1\r\nHost: peer.axiom.test\r\nUser-Agent: axiom-fetch/0.1\r\nAccept: */*\r\nConnection: close\r\n\r\n"
    );

    let n = write_request(&mut out, &parse_url("http://h:8080?q").unwrap()).unwrap();
    assert!(
        core::str::from_utf8(&out[..n])
            .unwrap()
            .starts_with("GET /?q HTTP/1.1\r\nHost: h:8080\r\n")
    );
    assert_eq!(write_request(&mut out[..40], &url), None);

    // The scheme's own port is left out of Host; another is kept.
    let request = |url: &str| {
        let mut out = [0u8; 512];
        let n = write_request(&mut out, &parse_url(url).unwrap()).unwrap();
        String::from_utf8(out[..n].to_vec()).unwrap()
    };
    assert_eq!(request("https://h/"), request("http://h/"));

    let n = write_request(&mut out, &parse_url("https://h:4431/").unwrap()).unwrap();
    assert!(
        core::str::from_utf8(&out[..n])
            .unwrap()
            .contains("Host: h:4431\r\n")
    );

    let n = write_request(&mut out, &parse_url("https://h:80/").unwrap()).unwrap();
    assert!(
        core::str::from_utf8(&out[..n])
            .unwrap()
            .contains("Host: h:80\r\n")
    );

    let n = write_request(&mut out, &parse_url("http://h:443/").unwrap()).unwrap();
    assert!(
        core::str::from_utf8(&out[..n])
            .unwrap()
            .contains("Host: h:443\r\n")
    );
}

#[test]
fn bodies_are_framed_by_length_chunks_or_close() {
    let length = b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\nContent-Type: text/plain\r\n\r\nhello";
    assert_eq!(
        outcome(length, Ending::Open),
        (200, b"hello".to_vec(), true, Ok(()))
    );
    assert_eq!(
        outcome(length, Ending::Closes),
        (200, b"hello".to_vec(), true, Ok(()))
    );

    let chunked = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: Chunked\r\n\r\n4\r\nwiki\r\n5;ext=1\r\npedia\r\nE\r\n in\r\n\r\nchunks.\r\n0\r\nX-Trailer: yes\r\n\r\n";
    assert_eq!(
        outcome(chunked, Ending::Open),
        (200, b"wikipedia in\r\n\r\nchunks.".to_vec(), true, Ok(()))
    );

    let close = b"HTTP/1.0 200 OK\r\n\r\nuntil the end";
    assert_eq!(
        outcome(close, Ending::Open),
        (200, b"until the end".to_vec(), false, Ok(()))
    );
    assert_eq!(
        outcome(close, Ending::Closes),
        (200, b"until the end".to_vec(), true, Ok(()))
    );

    // No body for 204 and 304, or a zero length.
    for empty in [
        &b"HTTP/1.1 204 No Content\r\n\r\n"[..],
        b"HTTP/1.1 304 Not Modified\r\n\r\n",
        b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n",
    ] {
        let (_, body, ended, result) = outcome(empty, Ending::Open);
        assert_eq!((body.len(), ended, result), (0, true, Ok(())));
    }

    // Repeated identical lengths are fine; the reason may be empty.
    assert_eq!(
        outcome(
            b"HTTP/1.1 200 \r\nContent-Length: 1\r\ncontent-length: 1\r\n\r\nx",
            Ending::Open
        )
        .3,
        Ok(())
    );
    assert_eq!(
        outcome(b"HTTP/1.1 404\r\nContent-Length: 0\r\n\r\n", Ending::Open).0,
        404
    );
}

#[test]
fn the_head_reports_status_reason_and_location() {
    let mut parser = Parser::new(100);
    let mut seen = None;
    parser
        .feed(
            b"HTTP/1.1 301 Moved Permanently\r\nLocation: http://x/y\r\nContent-Length: 0\r\n\r\n",
            &mut |event| {
                if let Event::Head(head) = event {
                    seen = Some((
                        head.status,
                        head.reason().to_string(),
                        head.location().map(str::to_string),
                        head.success(),
                    ));
                }
                true
            },
        )
        .unwrap();
    assert_eq!(
        seen,
        Some((
            301,
            "Moved Permanently".to_string(),
            Some("http://x/y".to_string()),
            false
        ))
    );
}

#[test]
fn printable_reasons_and_locations_are_kept() {
    let mut parser = Parser::new(100);
    let mut seen = None;
    parser
        .feed(
            b"HTTP/1.1 302 Moved\tAway ~!\r\nLocation: /a b?c=~%1B\r\nContent-Length: 0\r\n\r\n",
            &mut |event| {
                if let Event::Head(head) = event {
                    seen = Some((
                        head.reason().to_string(),
                        head.location().map(str::to_string),
                    ));
                }
                true
            },
        )
        .unwrap();

    assert_eq!(
        seen,
        Some((
            "Moved\tAway ~!".to_string(),
            Some("/a b?c=~%1B".to_string())
        ))
    );
}

#[test]
fn bad_responses_are_refused_by_reason() {
    let big_header = format!("HTTP/1.1 200 OK\r\nX-Big: {}\r\n\r\n", "a".repeat(MAX_HEAD));
    let many: String = (0..=MAX_HEADERS).map(|i| format!("X-{i}: v\r\n")).collect();
    let many = format!("HTTP/1.1 200 OK\r\n{many}\r\n");
    let many_trailers: String = (0..=MAX_HEADERS).map(|i| format!("T-{i}: v\r\n")).collect();
    let many_trailers =
        format!("HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n0\r\n{many_trailers}\r\n");
    let cases: Vec<(&str, Vec<u8>, Ending, Error)> = vec![
        (
            "HTTP/2",
            b"HTTP/2 200 OK\r\n\r\n".to_vec(),
            Ending::Open,
            Error::Malformed,
        ),
        (
            "lowercase version",
            b"http/1.1 200 OK\r\n\r\n".to_vec(),
            Ending::Open,
            Error::Malformed,
        ),
        (
            "a 2-digit code",
            b"HTTP/1.1 20 OK\r\n\r\n".to_vec(),
            Ending::Open,
            Error::Malformed,
        ),
        (
            "a letter in the code",
            b"HTTP/1.1 2x0 OK\r\n\r\n".to_vec(),
            Ending::Open,
            Error::Malformed,
        ),
        (
            "a 1xx response",
            b"HTTP/1.1 100 Continue\r\n\r\n".to_vec(),
            Ending::Open,
            Error::Malformed,
        ),
        (
            "a bare LF",
            b"HTTP/1.1 200 OK\nA: b\r\n\r\n".to_vec(),
            Ending::Open,
            Error::Malformed,
        ),
        (
            "a DEL in the reason",
            b"HTTP/1.1 200 O\x7fK\r\n\r\n".to_vec(),
            Ending::Open,
            Error::Malformed,
        ),
        (
            "a C1 control (CSI) in the reason",
            "HTTP/1.1 200 O\u{9b}K\r\n\r\n".as_bytes().to_vec(),
            Ending::Open,
            Error::Malformed,
        ),
        (
            "an ESC in the reason",
            b"HTTP/1.1 200 O\x1b[2JK\r\n\r\n".to_vec(),
            Ending::Open,
            Error::Malformed,
        ),
        (
            "an escape sequence in Location",
            b"HTTP/1.1 302 Found\r\nLocation: /a\x1b[2Jb\r\n\r\n".to_vec(),
            Ending::Open,
            Error::Malformed,
        ),
        (
            "a DEL in Location",
            b"HTTP/1.1 302 Found\r\nLocation: /a\x7fb\r\n\r\n".to_vec(),
            Ending::Open,
            Error::Malformed,
        ),
        (
            "a C1 control (CSI) in Location",
            "HTTP/1.1 302 Found\r\nLocation: /a\u{9b}b\r\n\r\n"
                .as_bytes()
                .to_vec(),
            Ending::Open,
            Error::Malformed,
        ),
        (
            "a tab inside Location",
            b"HTTP/1.1 302 Found\r\nLocation: /a\tb\r\n\r\n".to_vec(),
            Ending::Open,
            Error::Malformed,
        ),
        (
            "a header without a colon",
            b"HTTP/1.1 200 OK\r\nNoColon\r\n\r\n".to_vec(),
            Ending::Open,
            Error::Malformed,
        ),
        (
            "a space in a name",
            b"HTTP/1.1 200 OK\r\nBad Name: x\r\n\r\n".to_vec(),
            Ending::Open,
            Error::Malformed,
        ),
        (
            "a folded line",
            b"HTTP/1.1 200 OK\r\nA: b\r\n c\r\n\r\n".to_vec(),
            Ending::Open,
            Error::Malformed,
        ),
        (
            "a length that is not digits",
            b"HTTP/1.1 200 OK\r\nContent-Length: 5x\r\n\r\n".to_vec(),
            Ending::Open,
            Error::Malformed,
        ),
        (
            "a length list",
            b"HTTP/1.1 200 OK\r\nContent-Length: 5, 5\r\n\r\n".to_vec(),
            Ending::Open,
            Error::Malformed,
        ),
        (
            "a head over 4 KiB",
            big_header.into_bytes(),
            Ending::Open,
            Error::HeadTooLarge,
        ),
        (
            "33 headers",
            many.into_bytes(),
            Ending::Open,
            Error::TooManyHeaders,
        ),
        (
            "two different lengths",
            b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\nContent-Length: 6\r\n\r\nhello".to_vec(),
            Ending::Open,
            Error::ConflictingLength,
        ),
        (
            "a length and chunks",
            b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\nTransfer-Encoding: chunked\r\n\r\n".to_vec(),
            Ending::Open,
            Error::ConflictingLength,
        ),
        (
            "gzip",
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: gzip, chunked\r\n\r\n".to_vec(),
            Ending::Open,
            Error::UnsupportedEncoding,
        ),
        (
            "chunked twice",
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nTransfer-Encoding: chunked\r\n\r\n"
                .to_vec(),
            Ending::Open,
            Error::UnsupportedEncoding,
        ),
        (
            "a chunk size that is not hex",
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\nzz\r\n".to_vec(),
            Ending::Open,
            Error::BadChunk,
        ),
        (
            "an empty chunk size",
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n\r\n".to_vec(),
            Ending::Open,
            Error::BadChunk,
        ),
        (
            "16 hex digits",
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n1000000000000000\r\n".to_vec(),
            Ending::Open,
            Error::BadChunk,
        ),
        (
            "a chunk-size line over 64 bytes",
            format!(
                "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n1;{}\r\n",
                "e".repeat(70)
            )
            .into_bytes(),
            Ending::Open,
            Error::BadChunk,
        ),
        (
            "chunk data without its CRLF",
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nabcX\r\n".to_vec(),
            Ending::Open,
            Error::BadChunk,
        ),
        (
            "33 trailers",
            many_trailers.into_bytes(),
            Ending::Open,
            Error::TooManyHeaders,
        ),
        (
            "a short body",
            b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\n\r\nshort".to_vec(),
            Ending::Closes,
            Error::Truncated,
        ),
        (
            "chunks cut off",
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nab".to_vec(),
            Ending::Closes,
            Error::Truncated,
        ),
        (
            "a head cut off",
            b"HTTP/1.1 200 OK\r\nContent-".to_vec(),
            Ending::Closes,
            Error::Truncated,
        ),
        (
            "bytes after the body",
            b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nokEXTRA".to_vec(),
            Ending::Open,
            Error::ExcessData,
        ),
        (
            "a length over the limit",
            b"HTTP/1.1 200 OK\r\nContent-Length: 2000000\r\n\r\n".to_vec(),
            Ending::Open,
            Error::BodyTooLarge,
        ),
    ];
    for (what, response, ending, error) in cases {
        for step in [1, 5, response.len()] {
            assert_eq!(
                run(&response, step, ending).3,
                Err(error),
                "{what}, step {step}"
            );
        }
    }

    // A body until close over the limit.
    let mut parser = Parser::new(4);
    assert_eq!(
        parser.feed(b"HTTP/1.1 200 OK\r\n\r\n12345", &mut |_| true),
        Err(Error::BodyTooLarge)
    );

    // A sink that stops.
    let mut parser = Parser::new(100);
    assert_eq!(
        parser.feed(
            b"HTTP/1.1 200 OK\r\nContent-Length: 1\r\n\r\nx",
            &mut |_| false
        ),
        Err(Error::Stopped)
    );
}

#[test]
fn reset_starts_over() {
    let mut parser = Parser::new(10);
    parser
        .feed(
            b"HTTP/1.1 200 OK\r\nContent-Length: 1\r\n\r\nx",
            &mut |_| true,
        )
        .unwrap();
    assert!(parser.done());

    parser.reset(10);
    assert!(!parser.done());

    parser
        .feed(
            b"HTTP/1.1 200 OK\r\nContent-Length: 1\r\n\r\ny",
            &mut |_| true,
        )
        .unwrap();
    assert!(parser.done());
}

/// A deterministic generator for damaging responses.
struct Xorshift(u64);

impl Xorshift {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    /// A number below `limit`.
    fn below(&mut self, limit: usize) -> usize {
        let limit = u64::try_from(limit).unwrap();
        usize::try_from(self.next() % limit).unwrap()
    }
}

#[test]
fn damaged_responses_never_panic() {
    let original = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nLocation: /x\r\n\r\n4\r\nwiki\r\n0\r\nT: v\r\n\r\n".to_vec();
    let mut random = Xorshift(0x51ed_270b_7f4a_7c15u64);
    for _ in 0..30_000 {
        let mut bytes = original.clone();
        for _ in 0..(random.next() % 4 + 1) {
            let at = random.below(bytes.len());
            bytes[at] = random.next().to_le_bytes()[0];
        }
        let step = random.below(16) + 1;
        let ending = if random.next().is_multiple_of(2) {
            Ending::Closes
        } else {
            Ending::Open
        };
        // Any outcome is fine; it must not panic.
        let outcome = run(&bytes, step, ending);
        std::hint::black_box(&outcome);
    }
}
