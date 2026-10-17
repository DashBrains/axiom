//! The peer's TLS server (M25, M27; ADR 0023, 0029, 0031): `rustls` (with `ring`)
//! over the TCP endpoint, one certificate behavior per port, serving the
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
//! | 4440 | `rsa-valid` (RSA 2,048, PKCS#1 v1.5 SHA-256), with `rsa-intermediate`; RSA-PSS in the handshake (M27) |
//! | 4441 | `rsa-valid` with its signature's last byte flipped, with `rsa-intermediate` |
//! | 4442 | `p384-valid` (P-384, SHA-384) |
//! | 4443 | `p384-valid` with its signature's last byte flipped |
//! | 4444 | `deep-valid` (P-256, SHA-384) under three intermediates (P-384, RSA 3,072, RSA 2,048), plus an unused `other-ca`: five certificates |
//! | 4445 | the same five, plus `ca`: six, over the guest's bound |
//!
//! The certificates and keys are committed (`certs/`, made by
//! `certs/make.sh`), so every run serves the same bytes. The guest's trust
//! anchors are [`anchors_file`]: the three roots `ca`, `rsa-ca`, and
//! `p384-ca`; with `public`, Mozilla's store (`webpki-roots`) before them
//! (ADR 0031).
//!
//! Log lines: `tls on P: handshake done (TLSv1_3, SUITE)`, `https GET PATH
//! on P -> STATUS (N bytes)`, `tls on P: the guest refused the
//! handshake (ALERT)`, `tls on P: the guest closed during the handshake`,
//! `tls downgrade: sent a TLS 1.2 ServerHello`, and `bad tls from the
//! guest on P: …` for anything else.

use std::io::{Read, Write};
use std::sync::{Arc, OnceLock};

use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use rustls::{ServerConfig, ServerConnection};

pub const HTTPS: u16 = 443;
pub const WRONG_NAME: u16 = 4431;
pub const EXPIRED: u16 = 4432;
pub const NOT_YET_VALID: u16 = 4433;
pub const UNKNOWN_ISSUER: u16 = 4434;
pub const BAD_SIGNATURE: u16 = 4435;
pub const NOT_A_CA: u16 = 4436;
pub const DOWNGRADE: u16 = 4437;
pub const VIA_INTERMEDIATE: u16 = 4438;
pub const NO_CLOSE_NOTIFY: u16 = 4439;
pub const RSA: u16 = 4440;
pub const RSA_BAD_SIGNATURE: u16 = 4441;
pub const P384: u16 = 4442;
pub const P384_BAD_SIGNATURE: u16 = 4443;
pub const DEEP: u16 = 4444;
pub const TOO_MANY: u16 = 4445;

pub const PORTS: [u16; 16] = [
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

pub mod certs {
    pub const CA: &[u8] = include_bytes!("../certs/ca.der");
    pub const INTERMEDIATE: &[u8] = include_bytes!("../certs/intermediate.der");
    pub const VALID: &[u8] = include_bytes!("../certs/valid.der");
    pub const VALID_KEY: &[u8] = include_bytes!("../certs/valid.key");
    pub const VIA_INTERMEDIATE: &[u8] = include_bytes!("../certs/via-intermediate.der");
    pub const VIA_INTERMEDIATE_KEY: &[u8] = include_bytes!("../certs/via-intermediate.key");
    pub const WRONG_NAME: &[u8] = include_bytes!("../certs/wrong-name.der");
    pub const WRONG_NAME_KEY: &[u8] = include_bytes!("../certs/wrong-name.key");
    pub const EXPIRED: &[u8] = include_bytes!("../certs/expired.der");
    pub const EXPIRED_KEY: &[u8] = include_bytes!("../certs/expired.key");
    pub const NOT_YET_VALID: &[u8] = include_bytes!("../certs/not-yet-valid.der");
    pub const NOT_YET_VALID_KEY: &[u8] = include_bytes!("../certs/not-yet-valid.key");
    pub const UNKNOWN_ISSUER: &[u8] = include_bytes!("../certs/unknown-issuer.der");
    pub const UNKNOWN_ISSUER_KEY: &[u8] = include_bytes!("../certs/unknown-issuer.key");
    pub const NOT_A_CA: &[u8] = include_bytes!("../certs/not-a-ca.der");
    pub const NOT_A_CA_KEY: &[u8] = include_bytes!("../certs/not-a-ca.key");
    pub const OTHER_CA: &[u8] = include_bytes!("../certs/other-ca.der");
    pub const RSA_CA: &[u8] = include_bytes!("../certs/rsa-ca.der");
    pub const RSA_INTERMEDIATE: &[u8] = include_bytes!("../certs/rsa-intermediate.der");
    pub const RSA_VALID: &[u8] = include_bytes!("../certs/rsa-valid.der");
    pub const RSA_VALID_KEY: &[u8] = include_bytes!("../certs/rsa-valid.key");
    pub const P384_CA: &[u8] = include_bytes!("../certs/p384-ca.der");
    pub const P384_VALID: &[u8] = include_bytes!("../certs/p384-valid.der");
    pub const P384_VALID_KEY: &[u8] = include_bytes!("../certs/p384-valid.key");
    pub const DEEP_RSA_1: &[u8] = include_bytes!("../certs/deep-rsa-1.der");
    pub const DEEP_RSA_2: &[u8] = include_bytes!("../certs/deep-rsa-2.der");
    pub const DEEP_P384: &[u8] = include_bytes!("../certs/deep-p384.der");
    pub const DEEP_VALID: &[u8] = include_bytes!("../certs/deep-valid.der");
    pub const DEEP_VALID_KEY: &[u8] = include_bytes!("../certs/deep-valid.key");
    /// The anchors file the guest reads from `/disk/etc/anchors` (the
    /// runners put it there; the tests check it is `anchors_file()`).
    #[cfg(test)]
    pub const ANCHORS: &[u8] = include_bytes!("../certs/anchors");
}

/// `der`, with the last byte of its signature flipped.
pub fn bad_signature(der: &[u8]) -> Vec<u8> {
    let mut der = der.to_vec();
    if let Some(last) = der.last_mut() {
        *last ^= 0x01;
    }
    der
}

/// The guest's anchors file: the test PKI's roots, made by
/// `rustls-webpki`; with `public`, Mozilla's store first (`webpki-roots`,
/// ADR 0031).
pub fn anchors_file(public: bool) -> Result<Vec<u8>, String> {
    let roots = [certs::CA, certs::RSA_CA, certs::P384_CA].map(CertificateDer::from);
    let mut anchors = Vec::new();
    if public {
        anchors.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    }
    for root in &roots {
        let anchor = webpki::anchor_from_trusted_cert(root).map_err(|e| format!("{e:?}"))?;
        if anchor.name_constraints.is_some() {
            return Err("a test root has name constraints".into());
        }
        anchors.push(anchor);
    }
    let mut out = vec![0u8; tls_client::MAX_ANCHORS_FILE];
    let length = tls_client::encode_anchors(&anchors, &mut out).ok_or("the anchors do not fit")?;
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
fn config(port: u16) -> Result<Arc<ServerConfig>, String> {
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
        .find(|(p, _)| *p == port)
        .map(|(_, config)| config.clone())
        .ok_or_else(|| format!("no TLS configuration for port {port}"))
}

fn build_config(port: u16) -> Result<Arc<ServerConfig>, String> {
    let (chain, key) = identity(port);
    let chain = chain.into_iter().map(CertificateDer::from).collect();
    let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key.to_vec()));
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    ServerConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(|e| e.to_string())?
        .with_no_client_auth()
        .with_single_cert(chain, key)
        .map(Arc::new)
        .map_err(|e| e.to_string())
}

/// A TLS 1.2 ServerHello: version 1.2, a fixed random, no session ID,
/// `TLS_ECDHE_ECDSA_WITH_AES_128_GCM_SHA256`, no compression, and an
/// empty renegotiation_info extension. A TLS 1.3 client must refuse it.
pub fn downgrade_server_hello() -> Vec<u8> {
    let mut body = vec![0x03, 0x03];
    body.extend_from_slice(&[0x42; 32]);
    body.push(0);
    body.extend_from_slice(&[0xc0, 0x2b, 0x00]);
    body.extend_from_slice(&[0x00, 0x05, 0xff, 0x01, 0x00, 0x01, 0x00]);
    let mut handshake = vec![0x02, 0, 0, body.len() as u8];
    handshake.extend_from_slice(&body);
    let mut record = vec![0x16, 0x03, 0x03, 0, handshake.len() as u8];
    record.extend_from_slice(&handshake);
    record
}

/// What one burst of guest bytes produced.
#[derive(Default)]
pub struct Output {
    /// Bytes to send to the guest.
    pub bytes: Vec<u8>,
    pub lines: Vec<String>,
    /// Close (FIN) once the bytes are sent.
    pub close: bool,
}

/// One TLS connection.
pub struct Server {
    port: u16,
    connection: Option<ServerConnection>,
    request: Vec<u8>,
    done: bool,
    handshake_logged: bool,
}

impl Server {
    pub fn new(port: u16) -> Self {
        let connection = (port != DOWNGRADE)
            .then(|| {
                config(port)
                    .ok()
                    .and_then(|c| ServerConnection::new(c).ok())
            })
            .flatten();
        Self {
            port,
            connection,
            request: vec![],
            done: false,
            handshake_logged: false,
        }
    }

    /// Takes bytes the guest sent.
    pub fn receive(&mut self, mut data: &[u8]) -> Output {
        let mut output = Output::default();
        if self.done {
            return output;
        }
        let port = self.port;
        let Some(connection) = self.connection.as_mut() else {
            // The downgrade port: whatever the ClientHello, a TLS 1.2 answer.
            self.done = true;
            output.bytes = downgrade_server_hello();
            output.close = true;
            output
                .lines
                .push("tls downgrade: sent a TLS 1.2 ServerHello".to_string());
            return output;
        };
        while !data.is_empty() {
            if connection.read_tls(&mut data).is_err() {
                break;
            }
            if let Err(error) = connection.process_new_packets() {
                self.done = true;
                output.close = true;
                output.lines.push(match error {
                    rustls::Error::AlertReceived(alert) => {
                        format!("tls on {port}: the guest refused the handshake ({alert:?})")
                    }
                    error => format!("bad tls from the guest on {port}: {error}"),
                });
                let _ = connection.write_tls(&mut output.bytes);
                return output;
            }
        }
        if !connection.is_handshaking() && !self.handshake_logged {
            self.handshake_logged = true;
            let version = connection.protocol_version();
            let suite = connection.negotiated_cipher_suite().map(|s| s.suite());
            output.lines.push(format!(
                "tls on {port}: handshake done ({}, {})",
                version.map_or("?".to_string(), |v| format!("{v:?}")),
                suite.map_or("?".to_string(), |s| format!("{s:?}"))
            ));
        }
        let mut plain = [0u8; 4096];
        while let Ok(n) = connection.reader().read(&mut plain) {
            if n == 0 {
                break;
            }
            self.request.extend_from_slice(&plain[..n]);
        }
        if let Some(end) = self.request.windows(4).position(|w| w == b"\r\n\r\n") {
            self.done = true;
            let request = self.request[..end + 4].to_vec();
            match crate::http::check(&request) {
                Ok(path) => match crate::http::answer(&path) {
                    Some(answer) => {
                        let status = String::from_utf8_lossy(&answer[9..12]).to_string();
                        output.lines.push(format!(
                            "https GET {path} on {port} -> {status} ({} bytes)",
                            answer.len()
                        ));
                        let _ = connection.writer().write_all(&answer);
                        if port != NO_CLOSE_NOTIFY {
                            connection.send_close_notify();
                        }
                        output.close = true;
                    }
                    None => output
                        .lines
                        .push(format!("https GET {path} on {port} -> no answer")),
                },
                Err(why) => output
                    .lines
                    .push(format!("bad https from the guest: {why}")),
            }
        }
        while connection.wants_write() {
            if connection.write_tls(&mut output.bytes).is_err() {
                break;
            }
        }
        output
    }

    /// The guest closed its side.
    pub fn closed(&self) -> Option<String> {
        (!self.done && !self.handshake_logged).then(|| {
            format!(
                "tls on {}: the guest closed during the handshake",
                self.port
            )
        })
    }
}

#[cfg(test)]
mod rsa_tests;
#[cfg(test)]
mod tests;
