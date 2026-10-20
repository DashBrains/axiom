//! The peer's TLS server: `rustls` (with `ring`) over the TCP endpoint, one certificate behavior per port, serving the
//! HTTP paths of port 80 inside TLS 1.3.
//!
//! | port | the server presents |
//! |---|---|
//! | 443 | `valid` (`peer.axiom.test`, `10.0.2.2`) |
//! | 4431 | `wrong-name` (`other.axiom.test`) |
//! | 4432 | `expired` (until 2024-02-28) |
//! | 4433 | `not-yet-valid` (from 2024-03-01) |
//! | 4434 | `unknown-issuer` (another CA) |
//! | 4435 | `valid` with its signature's last byte flipped |
//! | 4436 | `not-a-ca`, issued by `valid`'s key, with `valid` as its "CA" |
//! | 4437 | nothing: a scripted TLS 1.2 ServerHello (the downgrade) |
//! | 4438 | `via-intermediate`, with `intermediate` |
//! | 4439 | `valid`, but closes without `close_notify` |
//! | 4440 | `rsa-valid` (RSA 2,048, PKCS#1 v1.5 SHA-256), with `rsa-intermediate`; RSA-PSS in the handshake |
//! | 4441 | `rsa-valid` with its signature's last byte flipped, with `rsa-intermediate` |
//! | 4442 | `p384-valid` (P-384, SHA-384) |
//! | 4443 | `p384-valid` with its signature's last byte flipped |
//! | 4444 | `deep-valid` (P-256, SHA-384) under three intermediates (P-384, RSA 3,072, RSA 2,048), plus an unused `other-ca`: five certificates |
//! | 4445 | the same five, plus `ca`: six, over the guest's bound |
//!
//! The certificates and keys are committed (`certs/`, made by
//! `certs/make.sh`), so every run serves the same bytes. The guest's trust
//! anchors are [`anchors_file`]: the three roots `ca`, `rsa-ca`, and
//! `p384-ca`; with [`Anchors::WithPublicRoots`], Mozilla's store
//! (`webpki-roots`) before them.
//!
//! Log lines: `tls on P: handshake done (TLSv1_3, SUITE)`, `https GET PATH
//! on P -> STATUS (N bytes)`, `tls on P: the guest refused the
//! handshake (ALERT)`, `tls on P: the guest closed during the handshake`,
//! `tls downgrade: sent a TLS 1.2 ServerHello`, and `bad tls from the
//! guest on P: …` for anything else.

use std::fmt;
use std::io::{Read, Write};
use std::sync::{Arc, OnceLock};

use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use rustls::{ServerConfig, ServerConnection};

use crate::http::{self, Served};
use crate::wire::wire_u8;

const HTTPS: u16 = 443;
const WRONG_NAME: u16 = 4431;
const EXPIRED: u16 = 4432;
const NOT_YET_VALID: u16 = 4433;
const UNKNOWN_ISSUER: u16 = 4434;
const BAD_SIGNATURE: u16 = 4435;
const NOT_A_CA: u16 = 4436;
const DOWNGRADE: u16 = 4437;
const VIA_INTERMEDIATE: u16 = 4438;
const NO_CLOSE_NOTIFY: u16 = 4439;
const RSA: u16 = 4440;
const RSA_BAD_SIGNATURE: u16 = 4441;
const P384: u16 = 4442;
const P384_BAD_SIGNATURE: u16 = 4443;
const DEEP: u16 = 4444;
const TOO_MANY: u16 = 4445;

pub(crate) const PORTS: [u16; 16] = [
    HTTPS,
    WRONG_NAME,
    EXPIRED,
    NOT_YET_VALID,
    UNKNOWN_ISSUER,
    BAD_SIGNATURE,
    NOT_A_CA,
    DOWNGRADE,
    VIA_INTERMEDIATE,
    NO_CLOSE_NOTIFY,
    RSA,
    RSA_BAD_SIGNATURE,
    P384,
    P384_BAD_SIGNATURE,
    DEEP,
    TOO_MANY,
];

mod certs {
    pub(super) const CA: &[u8] = include_bytes!("../certs/ca.der");
    pub(super) const INTERMEDIATE: &[u8] = include_bytes!("../certs/intermediate.der");
    pub(super) const VALID: &[u8] = include_bytes!("../certs/valid.der");
    pub(super) const VALID_KEY: &[u8] = include_bytes!("../certs/valid.key");
    pub(super) const VIA_INTERMEDIATE: &[u8] = include_bytes!("../certs/via-intermediate.der");
    pub(super) const VIA_INTERMEDIATE_KEY: &[u8] = include_bytes!("../certs/via-intermediate.key");
    pub(super) const WRONG_NAME: &[u8] = include_bytes!("../certs/wrong-name.der");
    pub(super) const WRONG_NAME_KEY: &[u8] = include_bytes!("../certs/wrong-name.key");
    pub(super) const EXPIRED: &[u8] = include_bytes!("../certs/expired.der");
    pub(super) const EXPIRED_KEY: &[u8] = include_bytes!("../certs/expired.key");
    pub(super) const NOT_YET_VALID: &[u8] = include_bytes!("../certs/not-yet-valid.der");
    pub(super) const NOT_YET_VALID_KEY: &[u8] = include_bytes!("../certs/not-yet-valid.key");
    pub(super) const UNKNOWN_ISSUER: &[u8] = include_bytes!("../certs/unknown-issuer.der");
    pub(super) const UNKNOWN_ISSUER_KEY: &[u8] = include_bytes!("../certs/unknown-issuer.key");
    pub(super) const NOT_A_CA: &[u8] = include_bytes!("../certs/not-a-ca.der");
    pub(super) const NOT_A_CA_KEY: &[u8] = include_bytes!("../certs/not-a-ca.key");
    pub(super) const OTHER_CA: &[u8] = include_bytes!("../certs/other-ca.der");
    pub(super) const RSA_CA: &[u8] = include_bytes!("../certs/rsa-ca.der");
    pub(super) const RSA_INTERMEDIATE: &[u8] = include_bytes!("../certs/rsa-intermediate.der");
    pub(super) const RSA_VALID: &[u8] = include_bytes!("../certs/rsa-valid.der");
    pub(super) const RSA_VALID_KEY: &[u8] = include_bytes!("../certs/rsa-valid.key");
    pub(super) const P384_CA: &[u8] = include_bytes!("../certs/p384-ca.der");
    pub(super) const P384_VALID: &[u8] = include_bytes!("../certs/p384-valid.der");
    pub(super) const P384_VALID_KEY: &[u8] = include_bytes!("../certs/p384-valid.key");
    pub(super) const DEEP_RSA_1: &[u8] = include_bytes!("../certs/deep-rsa-1.der");
    pub(super) const DEEP_RSA_2: &[u8] = include_bytes!("../certs/deep-rsa-2.der");
    pub(super) const DEEP_P384: &[u8] = include_bytes!("../certs/deep-p384.der");
    pub(super) const DEEP_VALID: &[u8] = include_bytes!("../certs/deep-valid.der");
    pub(super) const DEEP_VALID_KEY: &[u8] = include_bytes!("../certs/deep-valid.key");
    /// The anchors file the guest reads from `/disk/etc/anchors` (the
    /// runners put it there; the tests check it is `anchors_file()`).
    #[cfg(test)]
    pub(super) const ANCHORS: &[u8] = include_bytes!("../certs/anchors");
}

/// `der`, with the last byte of its signature flipped.
fn bad_signature(der: &[u8]) -> Vec<u8> {
    let mut der = der.to_vec();
    if let Some(last) = der.last_mut() {
        *last ^= 0x01;
    }

    der
}

/// Which roots the guest's anchors file holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Anchors {
    /// The test PKI's three roots.
    TestRoots,
    /// Mozilla's store (`webpki-roots`) first, for the interactive
    /// sessions' volume.
    WithPublicRoots,
}

/// Why the anchors file could not be made.
#[derive(Debug)]
pub(crate) enum AnchorsError {
    Root(webpki::Error),
    NameConstraints,
    DoesNotFit,
}

impl fmt::Display for AnchorsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Root(error) => write!(f, "{error:?}"),
            Self::NameConstraints => f.write_str("a test root has name constraints"),
            Self::DoesNotFit => f.write_str("the anchors do not fit"),
        }
    }
}

/// The guest's anchors file, as `tls_client` encodes it.
///
/// # Errors
///
/// A test root that `rustls-webpki` rejects or that has name constraints,
/// or anchors that do not fit the file's bound.
pub(crate) fn anchors_file(anchors: Anchors) -> Result<Vec<u8>, AnchorsError> {
    let roots = [certs::CA, certs::RSA_CA, certs::P384_CA].map(CertificateDer::from);

    let mut trusted = Vec::new();
    if anchors == Anchors::WithPublicRoots {
        trusted.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    }
    for root in &roots {
        let anchor = webpki::anchor_from_trusted_cert(root).map_err(AnchorsError::Root)?;
        if anchor.name_constraints.is_some() {
            return Err(AnchorsError::NameConstraints);
        }
        trusted.push(anchor);
    }

    let mut out = vec![0u8; tls_client::MAX_ANCHORS_FILE];
    let length = tls_client::encode_anchors(&trusted, &mut out).ok_or(AnchorsError::DoesNotFit)?;
    out.truncate(length);

    Ok(out)
}

/// The chain and key served on `port`.
fn identity(port: u16) -> (Vec<Vec<u8>>, &'static [u8]) {
    match port {
        WRONG_NAME => (vec![certs::WRONG_NAME.to_vec()], certs::WRONG_NAME_KEY),
        EXPIRED => (vec![certs::EXPIRED.to_vec()], certs::EXPIRED_KEY),
        NOT_YET_VALID => (
            vec![certs::NOT_YET_VALID.to_vec()],
            certs::NOT_YET_VALID_KEY,
        ),
        UNKNOWN_ISSUER => (
            vec![certs::UNKNOWN_ISSUER.to_vec()],
            certs::UNKNOWN_ISSUER_KEY,
        ),
        BAD_SIGNATURE => (vec![bad_signature(certs::VALID)], certs::VALID_KEY),
        NOT_A_CA => (
            vec![certs::NOT_A_CA.to_vec(), certs::VALID.to_vec()],
            certs::NOT_A_CA_KEY,
        ),
        VIA_INTERMEDIATE => (
            vec![
                certs::VIA_INTERMEDIATE.to_vec(),
                certs::INTERMEDIATE.to_vec(),
            ],
            certs::VIA_INTERMEDIATE_KEY,
        ),
        RSA => (
            vec![certs::RSA_VALID.to_vec(), certs::RSA_INTERMEDIATE.to_vec()],
            certs::RSA_VALID_KEY,
        ),
        RSA_BAD_SIGNATURE => (
            vec![
                bad_signature(certs::RSA_VALID),
                certs::RSA_INTERMEDIATE.to_vec(),
            ],
            certs::RSA_VALID_KEY,
        ),
        P384 => (vec![certs::P384_VALID.to_vec()], certs::P384_VALID_KEY),
        P384_BAD_SIGNATURE => (
            vec![bad_signature(certs::P384_VALID)],
            certs::P384_VALID_KEY,
        ),
        DEEP | TOO_MANY => {
            let mut chain = vec![
                certs::DEEP_VALID.to_vec(),
                certs::DEEP_P384.to_vec(),
                certs::DEEP_RSA_2.to_vec(),
                certs::DEEP_RSA_1.to_vec(),
                certs::OTHER_CA.to_vec(),
            ];
            if port == TOO_MANY {
                chain.push(certs::CA.to_vec());
            }
            (chain, certs::DEEP_VALID_KEY)
        }
        _ => (vec![certs::VALID.to_vec()], certs::VALID_KEY),
    }
}

/// TLS 1.3 only, with the server's identity for `port`; built once per port.
fn config(port: u16) -> Option<Arc<ServerConfig>> {
    static CONFIGS: OnceLock<Vec<(u16, Arc<ServerConfig>)>> = OnceLock::new();
    let configs = CONFIGS.get_or_init(|| {
        PORTS
            .iter()
            .filter(|&&port| port != DOWNGRADE)
            .filter_map(|&port| build_config(port).ok().map(|config| (port, config)))
            .collect()
    });

    configs
        .iter()
        .find(|(configured, _)| *configured == port)
        .map(|(_, config)| config.clone())
}

fn build_config(port: u16) -> Result<Arc<ServerConfig>, rustls::Error> {
    let (chain, key) = identity(port);
    let chain = chain.into_iter().map(CertificateDer::from).collect();
    let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key.to_vec()));
    let provider = Arc::new(rustls::crypto::ring::default_provider());

    ServerConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .with_no_client_auth()
        .with_single_cert(chain, key)
        .map(Arc::new)
}

/// A TLS 1.2 ServerHello: version 1.2, a fixed random, no session ID,
/// `TLS_ECDHE_ECDSA_WITH_AES_128_GCM_SHA256`, no compression, and an
/// empty renegotiation_info extension. A TLS 1.3 client must refuse it.
fn downgrade_server_hello() -> Vec<u8> {
    let mut body = vec![0x03, 0x03];
    body.extend_from_slice(&[0x42; 32]);
    body.push(0);
    body.extend_from_slice(&[0xc0, 0x2b, 0x00]);
    body.extend_from_slice(&[0x00, 0x05, 0xff, 0x01, 0x00, 0x01, 0x00]);

    let mut handshake = vec![0x02, 0, 0, wire_u8(body.len())];
    handshake.extend_from_slice(&body);

    let mut record = vec![0x16, 0x03, 0x03, 0, wire_u8(handshake.len())];
    record.extend_from_slice(&handshake);

    record
}

/// What one burst of guest bytes produced.
#[derive(Default)]
pub(crate) struct Output {
    /// Bytes to send to the guest.
    pub(crate) bytes: Vec<u8>,
    pub(crate) lines: Vec<String>,
    /// Close (FIN) once the bytes are sent.
    pub(crate) close: bool,
}

/// One TLS connection.
pub(crate) struct Server {
    session: Session,
}

enum Session {
    /// The downgrade port, or a port without a configuration: whatever the
    /// ClientHello, a TLS 1.2 answer.
    Downgrade {
        port: u16,
        sent: bool,
    },
    Tls(Box<TlsSession>),
}

/// A `rustls` server connection and what the peer has read from it.
struct TlsSession {
    port: u16,
    connection: ServerConnection,
    request: Vec<u8>,
    done: bool,
    handshake_logged: bool,
}

impl Server {
    pub(crate) fn new(port: u16) -> Self {
        let connection = match port {
            DOWNGRADE => None,
            _ => config(port).and_then(|config| ServerConnection::new(config).ok()),
        };
        let session = match connection {
            Some(connection) => Session::Tls(Box::new(TlsSession {
                port,
                connection,
                request: vec![],
                done: false,
                handshake_logged: false,
            })),
            None => Session::Downgrade { port, sent: false },
        };

        Self { session }
    }

    /// Takes bytes the guest sent.
    pub(crate) fn receive(&mut self, data: &[u8]) -> Output {
        match &mut self.session {
            Session::Downgrade { sent, .. } => downgrade(sent),
            Session::Tls(session) => session.receive(data),
        }
    }

    /// The log line for a guest that closed its side before the handshake
    /// finished or any request was answered.
    pub(crate) fn closed(&self) -> Option<String> {
        let (port, finished) = match &self.session {
            Session::Downgrade { port, sent } => (*port, *sent),
            Session::Tls(session) => (session.port, session.done || session.handshake_logged),
        };

        (!finished).then(|| format!("tls on {port}: the guest closed during the handshake"))
    }
}

/// The downgrade port's answer, once.
fn downgrade(sent: &mut bool) -> Output {
    let mut output = Output::default();
    if *sent {
        return output;
    }

    *sent = true;
    output.bytes = downgrade_server_hello();
    output.close = true;
    output
        .lines
        .push("tls downgrade: sent a TLS 1.2 ServerHello".to_string());

    output
}

impl TlsSession {
    fn receive(&mut self, data: &[u8]) -> Output {
        let mut output = Output::default();
        if self.done {
            return output;
        }

        if let Err(error) = self.feed(data) {
            self.refuse(&error, &mut output);
            return output;
        }
        self.log_handshake(&mut output);
        self.read_request();
        self.answer_request(&mut output);
        self.drain(&mut output.bytes);

        output
    }

    /// Hands the guest's bytes to `rustls`.
    fn feed(&mut self, mut data: &[u8]) -> Result<(), rustls::Error> {
        while !data.is_empty() {
            if self.connection.read_tls(&mut data).is_err() {
                break;
            }
            self.connection.process_new_packets()?;
        }

        Ok(())
    }

    /// Ends the connection after `error`, sending the alert `rustls` has
    /// queued.
    fn refuse(&mut self, error: &rustls::Error, output: &mut Output) {
        let port = self.port;
        self.done = true;
        output.close = true;
        if let rustls::Error::AlertReceived(alert) = error {
            output.lines.push(format!(
                "tls on {port}: the guest refused the handshake ({alert:?})"
            ));
        } else {
            output
                .lines
                .push(format!("bad tls from the guest on {port}: {error}"));
        }
        self.drain(&mut output.bytes);
    }

    fn log_handshake(&mut self, output: &mut Output) {
        if self.connection.is_handshaking() || self.handshake_logged {
            return;
        }

        self.handshake_logged = true;
        let version = self.connection.protocol_version();
        let suite = self
            .connection
            .negotiated_cipher_suite()
            .map(|suite| suite.suite());
        output.lines.push(format!(
            "tls on {}: handshake done ({}, {})",
            self.port,
            version.map_or("?".to_string(), |v| format!("{v:?}")),
            suite.map_or("?".to_string(), |s| format!("{s:?}"))
        ));
    }

    /// Moves the decrypted bytes the guest sent into the request.
    fn read_request(&mut self) {
        let mut plain = [0u8; 4096];
        while let Ok(length) = self.connection.reader().read(&mut plain) {
            if length == 0 {
                break;
            }
            self.request.extend_from_slice(&plain[..length]);
        }
    }

    /// Answers the request once all of its head has arrived.
    fn answer_request(&mut self, output: &mut Output) {
        let Some(head) = http::request_head(&self.request) else {
            return;
        };
        self.done = true;
        let port = self.port;

        match http::serve(head) {
            Served::Answered(answer) => {
                output.lines.push(format!(
                    "https GET {} on {port} -> {} ({} bytes)",
                    answer.path,
                    answer.status(),
                    answer.bytes.len()
                ));
                if let Err(error) = self.connection.writer().write_all(&answer.bytes) {
                    output.lines.push(format!(
                        "tls on {port}: could not queue the answer: {error}"
                    ));
                }
                if port != NO_CLOSE_NOTIFY {
                    self.connection.send_close_notify();
                }
                output.close = true;
            }
            Served::Silent { path } => output
                .lines
                .push(format!("https GET {path} on {port} -> no answer")),
            Served::Refused(error) => output
                .lines
                .push(format!("bad https from the guest: {error}")),
        }
    }

    /// Appends what `rustls` has queued for the guest to `bytes`.
    fn drain(&mut self, bytes: &mut Vec<u8>) {
        while self.connection.wants_write() {
            if self.connection.write_tls(bytes).is_err() {
                break;
            }
        }
    }
}

#[cfg(test)]
mod rsa_tests;
#[cfg(test)]
mod tests;
