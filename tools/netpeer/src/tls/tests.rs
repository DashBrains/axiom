//! The guest's own TLS client (`tls-client`: `embedded-tls` and the
//! `rustls-webpki` verifier) against this server, port by port, in memory.

use std::collections::VecDeque;

use rand_core::OsRng;
use tls_client::embedded_io::{ErrorKind, ErrorType, Write as _};
use tls_client::{
    Provider, READ_BUFFER, Refusal, TlsConfig, TlsConnection, TlsContext, TlsError, Verifier,
    WRITE_BUFFER, parse_anchors,
};

use super::*;

/// The tests' pinned clock (ADR 0028).
const PINNED: u64 = 1_709_208_005;

/// The guest's side of a TCP connection to `server`: writes are handed to
/// it on flush, and its answers wait to be read; once it closes, reads end.
struct Link {
    server: Server,
    outgoing: Vec<u8>,
    incoming: VecDeque<u8>,
    closed: bool,
    lines: Vec<String>,
}

type LinkError = ErrorKind;
impl ErrorType for Link {
    type Error = LinkError;
}
impl tls_client::embedded_io::Read for Link {
    fn read(&mut self, buf: &mut [u8]) -> Result<usize, LinkError> {
        if self.incoming.is_empty() {
            return if self.closed {
                Ok(0)
            } else {
                Err(ErrorKind::Other)
            };
        }
        let n = buf.len().min(self.incoming.len());
        for (slot, byte) in buf.iter_mut().zip(self.incoming.drain(..n)) {
            *slot = byte;
        }
        Ok(n)
    }
}
impl tls_client::embedded_io::Write for Link {
    fn write(&mut self, buf: &[u8]) -> Result<usize, LinkError> {
        self.outgoing.extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> Result<(), LinkError> {
        let output = self.server.receive(&std::mem::take(&mut self.outgoing));
        self.incoming.extend(output.bytes);
        self.lines.extend(output.lines);
        self.closed |= output.close;
        Ok(())
    }
}

/// What a fetch over TLS on `port` for `name` saw.
#[derive(Debug, PartialEq)]
enum Outcome {
    /// The handshake failed: the verifier's refusal, if it refused.
    Refused(Option<Refusal>),
    /// The body read, and how the stream ended.
    Read(Vec<u8>, End),
}

#[derive(Debug, PartialEq)]
enum End {
    /// `close_notify`.
    Closed,
    /// The transport ended without it.
    Cut,
}

fn fetch(port: u16, name: &str, path: &str) -> (Outcome, Vec<String>) {
    let mut anchors = [tls_client::NO_ANCHOR; tls_client::MAX_ANCHORS];
    let count = parse_anchors(certs::ANCHORS, &mut anchors).unwrap();
    let mut verifier = Verifier::new(&anchors[..count], PINNED);
    assert!(verifier.expect_name(name));
    let mut provider = Provider {
        verifier: &mut verifier,
        rng: OsRng,
    };
    let link = Link {
        server: Server::new(port),
        outgoing: vec![],
        incoming: VecDeque::new(),
        closed: false,
        lines: vec![],
    };
    let mut read_buffer = vec![0u8; READ_BUFFER];
    let mut write_buffer = vec![0u8; WRITE_BUFFER];
    let mut tls: TlsConnection<'_, Link, tls_client::Suite> =
        TlsConnection::new(link, &mut read_buffer, &mut write_buffer);
    let config = TlsConfig::new().with_server_name(name);
    if tls.open(TlsContext::new(&config, &mut provider)).is_err() {
        let lines = tls_lines(tls);
        return (Outcome::Refused(provider.verifier.refusal()), lines);
    }
    let text = format!("https://{name}:{port}{path}");
    let url = http_client::parse_url(&text).unwrap();
    let mut request = [0u8; 512];
    let n = http_client::write_request(&mut request, &url).unwrap();
    tls.write_all(&request[..n]).unwrap();
    tls.flush().unwrap();
    let mut body = vec![];
    let mut buf = [0u8; 1024];
    let end = loop {
        match tls.read(&mut buf) {
            Ok(n) => body.extend_from_slice(&buf[..n]),
            Err(TlsError::ConnectionClosed) => break End::Closed,
            Err(TlsError::IoError) => break End::Cut,
            Err(error) => panic!("read: {error:?}"),
        }
    };
    let lines = tls_lines(tls);
    (Outcome::Read(body, end), lines)
}

fn tls_lines(tls: TlsConnection<'_, Link, tls_client::Suite>) -> Vec<String> {
    match tls.close() {
        Ok(link) | Err((link, _)) => link.lines,
    }
}

fn response(path: &str) -> Vec<u8> {
    crate::http::answer(path).unwrap()
}

#[test]
fn the_committed_anchors_are_made_from_the_ca() {
    assert_eq!(anchors_file().unwrap(), certs::ANCHORS);
}

#[test]
fn valid_servers_serve_https() {
    let (outcome, lines) = fetch(HTTPS, "peer.axiom.test", "/small.txt");
    assert_eq!(outcome, Outcome::Read(response("/small.txt"), End::Closed));
    assert!(
        lines.contains(
            &"tls on 443: handshake done (TLSv1_3, TLS13_AES_128_GCM_SHA256)".to_string()
        ),
        "{lines:?}"
    );
    assert!(
        lines.contains(&"https GET /small.txt on 443 -> 200 (77 bytes)".to_string()),
        "{lines:?}"
    );
    // More than a record, by address, and through an intermediate.
    let (outcome, _) = fetch(HTTPS, "peer.axiom.test", "/big.bin");
    assert_eq!(outcome, Outcome::Read(response("/big.bin"), End::Closed));
    let (outcome, _) = fetch(HTTPS, "10.0.2.2", "/small.txt");
    assert_eq!(outcome, Outcome::Read(response("/small.txt"), End::Closed));
    let (outcome, _) = fetch(VIA_INTERMEDIATE, "peer.axiom.test", "/small.txt");
    assert_eq!(outcome, Outcome::Read(response("/small.txt"), End::Closed));
}

#[test]
fn every_bad_server_is_refused_by_reason() {
    let refused = |port, name| fetch(port, name, "/small.txt").0;
    assert_eq!(
        refused(HTTPS, "other.axiom.test"),
        Outcome::Refused(Some(Refusal::WrongName))
    );
    assert_eq!(
        refused(WRONG_NAME, "peer.axiom.test"),
        Outcome::Refused(Some(Refusal::WrongName))
    );
    assert_eq!(
        refused(EXPIRED, "peer.axiom.test"),
        Outcome::Refused(Some(Refusal::Expired))
    );
    assert_eq!(
        refused(NOT_YET_VALID, "peer.axiom.test"),
        Outcome::Refused(Some(Refusal::NotYetValid))
    );
    assert_eq!(
        refused(UNKNOWN_ISSUER, "peer.axiom.test"),
        Outcome::Refused(Some(Refusal::UnknownIssuer))
    );
    assert_eq!(
        refused(BAD_SIGNATURE, "peer.axiom.test"),
        Outcome::Refused(Some(Refusal::CertificateSignature))
    );
    assert_eq!(
        refused(NOT_A_CA, "peer.axiom.test"),
        Outcome::Refused(Some(Refusal::IssuerNotCa))
    );
    // The downgrade fails in the handshake, before any certificate.
    let (outcome, lines) = fetch(DOWNGRADE, "peer.axiom.test", "/small.txt");
    assert_eq!(outcome, Outcome::Refused(None));
    assert_eq!(lines, ["tls downgrade: sent a TLS 1.2 ServerHello"]);
}

#[test]
fn a_stream_cut_without_close_notify_is_seen_as_cut() {
    let (outcome, _) = fetch(NO_CLOSE_NOTIFY, "peer.axiom.test", "/close.txt");
    assert_eq!(outcome, Outcome::Read(response("/close.txt"), End::Cut));
}

#[test]
fn the_downgrade_is_a_well_formed_tls_1_2_server_hello() {
    let hello = downgrade_server_hello();
    assert_eq!(&hello[..3], &[0x16, 0x03, 0x03]);
    assert_eq!(usize::from(hello[4]), hello.len() - 5);
    assert_eq!(hello[5], 0x02);
    assert_eq!(usize::from(hello[8]), hello.len() - 9);
}
