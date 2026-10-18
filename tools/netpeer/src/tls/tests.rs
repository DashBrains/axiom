//! The guest's own TLS client (`tls-client`: `embedded-tls` and the
//! `rustls-webpki` verifier) against this server, port by port, in memory.

use std::collections::VecDeque;

use rand_core::OsRng;
use tls_client::embedded_io::{ErrorKind, ErrorType, Write as _};
use tls_client::sha2::{Digest, Sha256};
use tls_client::{
    CertificateEntryRef, CertificateRef, CertificateVerifyRef, HandshakeError, Provider,
    READ_BUFFER, Refusal, SignatureScheme, TlsConnection, TlsError, TlsVerifier as _, TrustAnchor,
    Verifier, WRITE_BUFFER, parse_anchors,
};

use super::*;

/// The tests' pinned clock: a few seconds after the guest's boot time, inside
/// every valid certificate's window.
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

/// Runs the guest's TLS client against `port` for `name`, requests `path`,
/// and returns what it saw with the server's log lines.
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
    let config = match name.parse::<std::net::Ipv4Addr>() {
        Ok(_) => tls_client::config(None),
        Err(_) => tls_client::config(Some(name)),
    };

    if let Err(error) = tls_client::open(&mut tls, &config, &mut provider) {
        let refusal = match error {
            HandshakeError::Refused(refusal) => Some(refusal),
            HandshakeError::Tls(_) => None,
        };
        return (Outcome::Refused(refusal), tls_lines(tls));
    }

    let text = format!("https://{name}:{port}{path}");
    let url = http_client::parse_url(&text).unwrap();
    let mut request = [0u8; 512];
    let n = http_client::write_request(&mut request, &url).unwrap();
    tls.write_all(&request[..n]).unwrap();
    tls.flush().unwrap();

    let (body, end) = read_to_end(&mut tls);
    (Outcome::Read(body, end), tls_lines(tls))
}

/// Reads until the stream ends, and how it ended.
fn read_to_end(tls: &mut TlsConnection<'_, Link, tls_client::Suite>) -> (Vec<u8>, End) {
    let mut body = vec![];
    let mut buf = [0u8; 1024];
    loop {
        match tls.read(&mut buf) {
            Ok(n) => body.extend_from_slice(&buf[..n]),
            Err(TlsError::ConnectionClosed) => return (body, End::Closed),
            Err(TlsError::IoError) => return (body, End::Cut),
            Err(error) => panic!("read: {error:?}"),
        }
    }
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
fn the_committed_anchors_are_made_from_the_roots() {
    assert_eq!(anchors_file(false).unwrap(), certs::ANCHORS);

    // The public file: Mozilla's store, then the same three roots.
    let public = anchors_file(true).unwrap();
    let mut anchors = [tls_client::NO_ANCHOR; tls_client::MAX_ANCHORS];
    let count = parse_anchors(&public, &mut anchors).unwrap();
    let store = webpki_roots::TLS_SERVER_ROOTS;
    assert_eq!(count, store.len() + 3);
    assert_eq!(&anchors[..store.len()], store);

    let mut test = [tls_client::NO_ANCHOR; tls_client::MAX_ANCHORS];
    let test_count = parse_anchors(certs::ANCHORS, &mut test).unwrap();
    assert_eq!(&anchors[store.len()..count], &test[..test_count]);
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

/// RSA (PSS in the handshake), P-384, and the deep chain.
#[test]
fn rsa_p384_and_deep_chains_serve_https() {
    for port in [RSA, P384, DEEP] {
        let (outcome, lines) = fetch(port, "peer.axiom.test", "/small.txt");
        assert_eq!(
            outcome,
            Outcome::Read(response("/small.txt"), End::Closed),
            "{port}: {lines:?}"
        );
        assert!(
            lines.contains(&format!(
                "tls on {port}: handshake done (TLSv1_3, TLS13_AES_128_GCM_SHA256)"
            )),
            "{lines:?}"
        );
    }

    let (outcome, _) = fetch(RSA, "10.0.2.2", "/big.bin");
    assert_eq!(outcome, Outcome::Read(response("/big.bin"), End::Closed));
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
    for port in [RSA_BAD_SIGNATURE, P384_BAD_SIGNATURE] {
        assert_eq!(
            refused(port, "peer.axiom.test"),
            Outcome::Refused(Some(Refusal::CertificateSignature)),
            "{port}"
        );
    }
    assert_eq!(
        refused(TOO_MANY, "peer.axiom.test"),
        Outcome::Refused(Some(Refusal::Chain))
    );
    assert_eq!(
        refused(RSA, "other.axiom.test"),
        Outcome::Refused(Some(Refusal::WrongName))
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

// The verifier driven directly, as `embedded-tls` drives it: real public
// chains and RSA-PSS handshake signatures. These need `webpki-roots` and the
// `rsa` crate, which `tls-client`'s own tests must not depend on (their
// features would reach `fetch`'s build).

/// The `Certificate` message for `chain`, as `embedded-tls` hands it over.
fn certificate_of<'a>(chain: &[&'a [u8]]) -> CertificateRef<'a> {
    let mut certificate = CertificateRef::with_context(&[]);
    for &der in chain {
        certificate
            .entries
            .push(CertificateEntryRef::X509(der))
            .unwrap();
    }

    certificate
}

/// The verifier's decision on `chain` for `name` at `now`, with `anchors`.
fn check_with(
    anchors: &[TrustAnchor<'_>],
    chain: &[&[u8]],
    name: &str,
    now: u64,
) -> Result<(), Option<Refusal>> {
    let mut verifier = Verifier::new(anchors, now);
    assert!(verifier.expect_name(name));

    verifier
        .verify_certificate(&Sha256::new(), certificate_of(chain))
        .map_err(|_| verifier.refusal())
}

fn test_anchors() -> Vec<TrustAnchor<'static>> {
    let mut anchors = [tls_client::NO_ANCHOR; tls_client::MAX_ANCHORS];
    let count = parse_anchors(certs::ANCHORS, &mut anchors).unwrap();

    anchors.into_iter().take(count).collect()
}

/// The verifier's decision on `chain` for `name` at `now`, with the test
/// roots.
fn check(chain: &[&[u8]], name: &str, now: u64) -> Result<(), Option<Refusal>> {
    check_with(&test_anchors(), chain, name, now)
}

/// Chains public sites sent on 2026-10-17, checked against Mozilla's
/// store (`webpki-roots`) at that moment: every algorithm and chain shape
/// the guest must accept.
#[test]
fn public_chains_verify_against_the_public_store() {
    const CAPTURED: u64 = 1_792_251_042;
    let sites: [(&str, &[u8]); 7] = [
        (
            "www.python.org",
            include_bytes!("../../../../system/networking/tls/testdata/www.python.org.der"),
        ),
        (
            "www.microsoft.com",
            include_bytes!("../../../../system/networking/tls/testdata/www.microsoft.com.der"),
        ),
        (
            "www.ebay.com",
            include_bytes!("../../../../system/networking/tls/testdata/www.ebay.com.der"),
        ),
        (
            "www.cnn.com",
            include_bytes!("../../../../system/networking/tls/testdata/www.cnn.com.der"),
        ),
        (
            "letsencrypt.org",
            include_bytes!("../../../../system/networking/tls/testdata/letsencrypt.org.der"),
        ),
        (
            "example.com",
            include_bytes!("../../../../system/networking/tls/testdata/example.com.der"),
        ),
        (
            "www.facebook.com",
            include_bytes!("../../../../system/networking/tls/testdata/www.facebook.com.der"),
        ),
    ];
    let public: Vec<TrustAnchor<'static>> = webpki_roots::TLS_SERVER_ROOTS.to_vec();

    for (name, bytes) in sites {
        let chain = split_der(bytes);

        assert_eq!(
            check_with(&public, &chain, name, CAPTURED),
            Ok(()),
            "{name}"
        );
        // Against the test roots alone, the issuer is unknown.
        assert_eq!(
            check(&chain, name, CAPTURED),
            Err(Some(Refusal::UnknownIssuer)),
            "{name}"
        );
    }
}

/// Concatenated DER certificates, split by their outer lengths.
fn split_der(mut bytes: &[u8]) -> Vec<&[u8]> {
    let mut out = Vec::new();
    while !bytes.is_empty() {
        let length = match bytes[1] {
            0x82 => 4 + (usize::from(bytes[2]) << 8 | usize::from(bytes[3])),
            0x81 => 3 + usize::from(bytes[2]),
            n => 2 + usize::from(n),
        };
        let (one, rest) = bytes.split_at(length);
        out.push(one);
        bytes = rest;
    }

    out
}

/// The verifier's answer to `signature` under `scheme`, after `chain`.
fn handshake(
    chain: &[&[u8]],
    scheme: SignatureScheme,
    signature: &[u8],
) -> Result<(), Option<Refusal>> {
    let anchors = test_anchors();
    let mut verifier = Verifier::new(&anchors, PINNED);
    assert!(verifier.expect_name("peer.axiom.test"));
    verifier
        .verify_certificate(&transcript(), certificate_of(chain))
        .unwrap();

    verifier
        .verify_signature(CertificateVerifyRef {
            signature_scheme: scheme,
            signature,
        })
        .map_err(|_| verifier.refusal())
}

fn transcript() -> Sha256 {
    let mut transcript = Sha256::new();
    transcript.update(b"the handshake so far");

    transcript
}

#[test]
fn rsa_pss_handshake_signatures_are_checked() {
    let mut message = vec![0x20u8; 64];
    message.extend_from_slice(b"TLS 1.3, server CertificateVerify\x00");
    message.extend_from_slice(&transcript().finalize());

    let damage = |signature: &[u8]| {
        let mut damaged = signature.to_vec();
        let middle = damaged.len() / 2;
        damaged[middle] ^= 1;
        damaged
    };
    const RSA_VALID_KEY: &[u8] = include_bytes!("../../certs/rsa-valid.key");
    const RSA_VALID: &[u8] = certs::RSA_VALID;
    const RSA_INTERMEDIATE: &[u8] = certs::RSA_INTERMEDIATE;
    let p384 = [certs::P384_VALID];

    // RSA-PSS (rsae) with each hash, signed by `ring`; never PKCS#1 v1.5.
    use ring::signature::{RSA_PKCS1_SHA256, RSA_PSS_SHA256, RSA_PSS_SHA384, RSA_PSS_SHA512};
    let pair = ring::signature::RsaKeyPair::from_pkcs8(RSA_VALID_KEY).unwrap();
    let sign = |padding: &'static dyn ring::signature::RsaEncoding| {
        let mut signature = vec![0; pair.public().modulus_len()];
        pair.sign(
            padding,
            &ring::rand::SystemRandom::new(),
            &message,
            &mut signature,
        )
        .unwrap();
        signature
    };
    let rsa_chain = [RSA_VALID, RSA_INTERMEDIATE];

    for (padding, scheme) in [
        (&RSA_PSS_SHA256, SignatureScheme::RsaPssRsaeSha256),
        (&RSA_PSS_SHA384, SignatureScheme::RsaPssRsaeSha384),
        (&RSA_PSS_SHA512, SignatureScheme::RsaPssRsaeSha512),
    ] {
        let signature = sign(padding);
        assert_eq!(
            handshake(&rsa_chain, scheme, &signature),
            Ok(()),
            "{scheme:?}"
        );
        assert_eq!(
            handshake(&rsa_chain, scheme, &damage(&signature)),
            Err(Some(Refusal::HandshakeSignature)),
            "{scheme:?}"
        );
    }

    let pkcs1 = sign(&RSA_PKCS1_SHA256);
    assert_eq!(
        handshake(&rsa_chain, SignatureScheme::RsaPkcs1Sha256, &pkcs1),
        Err(Some(Refusal::Scheme))
    );

    // An ECDSA scheme with an RSA key, and RSA-PSS with an ECDSA key.
    let pss = sign(&RSA_PSS_SHA256);
    assert_eq!(
        handshake(&rsa_chain, SignatureScheme::EcdsaSecp256r1Sha256, &pss),
        Err(Some(Refusal::Scheme))
    );
    assert_eq!(
        handshake(&p384, SignatureScheme::RsaPssRsaeSha256, &pss),
        Err(Some(Refusal::Scheme))
    );
}
