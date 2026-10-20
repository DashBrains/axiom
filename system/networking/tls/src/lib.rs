//! TLS for user programs: `embedded-tls`'s TLS 1.3 client, with every
//! certificate decision made by `rustls-webpki`.
//!
//! - **What a connection is:** TLS 1.3 only, `TLS_AES_128_GCM_SHA256`, and
//!   `secp256r1` key exchange. No PSK, 0-RTT, or client certificates.
//! - **Signatures** ([`ALGORITHMS`]): ECDSA on P-256 and P-384 with SHA-256
//!   or SHA-384, and RSA (2,048 to 4,096 bits) with PKCS#1 v1.5 or PSS and
//!   SHA-256, SHA-384, or SHA-512 ([`rsa`]). In the handshake: ECDSA with
//!   the curve's own hash, and RSA-PSS only (RFC 8446 §4.4.3).
//! - **The verifier:**
//!   - builds a path from the server's certificate to a trust anchor
//!     (basicConstraints, key usage, server-auth EKU, validity at the
//!     given time);
//!   - checks the name (DNS or IP address);
//!   - checks `CertificateVerify` over the transcript;
//!   - remembers why it refused ([`Refusal`]).
//! - **Authentication fails closed** (invariant N7): `embedded-tls` accepts
//!   a server `Finished` even when no `Certificate` or `CertificateVerify`
//!   came before it, so a completed handshake proves nothing by itself.
//!   [`open`] succeeds only when the verifier also checked both, in order;
//!   every caller connects through it.
//! - **Trust anchors** are a versioned file ([`parse_anchors`]), read by
//!   the program and parsed without allocating: the public store and the
//!   test PKI's roots, or the test roots alone.
//! - **Memory:** nothing here allocates. The record buffers and the
//!   [`Provider`] (which holds a copy of the server's certificate) belong in
//!   the caller's statics.
//!
//! No `unsafe`.

#![cfg_attr(not(test), no_std)]
#![warn(clippy::indexing_slicing, clippy::string_slice)]

use core::fmt;

pub use embedded_io;
use embedded_tls::CryptoRngCore;
/// What the verifier takes, for tests that drive it as `embedded-tls` does
/// (`netpeer`'s, which may depend on crates this one must not).
pub use embedded_tls::SignatureScheme;
pub use embedded_tls::blocking::{
    Aes128GcmSha256, CertificateEntryRef, CertificateRef, CertificateVerifyRef, TlsConfig,
    TlsConnection, TlsContext, TlsError, TlsVerifier,
};
use embedded_tls::blocking::{CryptoProvider, TlsCipherSuite};
pub use pki_types::TrustAnchor;
use pki_types::{
    AlgorithmIdentifier, CertificateDer, Der, InvalidSignature, ServerName,
    SignatureVerificationAlgorithm, UnixTime, alg_id,
};
/// The transcript hash's crate, for the same tests.
pub use sha2;
use sha2::Digest;

pub mod rsa;

use rsa::Hash;

/// The one cipher suite.
pub type Suite = Aes128GcmSha256;
/// A full record (16 KiB of plaintext) and its overhead.
pub const READ_BUFFER: usize = 16_640;
/// Records we write: the ClientHello and requests.
pub const WRITE_BUFFER: usize = 4_096;
/// The largest server certificate kept for `CertificateVerify`.
pub const MAX_CERTIFICATE: usize = 4_096;
/// Certificates the server may send: its own and four more. Servers send
/// up to 4 (unused cross-signed roots among them); a path can use no more
/// than are sent, so this also bounds path building's recursion; the user
/// stack was measured at this depth.
pub const MAX_CHAIN: usize = 5;
/// The longest name checked against a certificate.
pub const MAX_NAME: usize = 253;

/// The curve of an ECDSA key.
#[derive(Clone, Copy, Debug)]
enum Curve {
    P256,
    P384,
}

/// ECDSA with one curve and one hash, as `rustls-webpki` asks for it: glue
/// over `p256`'s and `p384`'s verifiers, given the digest.
#[derive(Debug)]
pub struct Ecdsa {
    curve: Curve,
    hash: Hash,
}

impl SignatureVerificationAlgorithm for Ecdsa {
    fn verify_signature(
        &self,
        public_key: &[u8],
        message: &[u8],
        signature: &[u8],
    ) -> Result<(), InvalidSignature> {
        use p256::ecdsa::signature::hazmat::PrehashVerifier as _;

        let output = self.hash.digest(&[message]);
        let digest = output.as_slice();

        let verified = match self.curve {
            Curve::P256 => {
                let key = p256::ecdsa::VerifyingKey::from_sec1_bytes(public_key)
                    .map_err(|_| InvalidSignature)?;
                let signature =
                    p256::ecdsa::Signature::from_der(signature).map_err(|_| InvalidSignature)?;

                key.verify_prehash(digest, &signature)
            }
            Curve::P384 => {
                let key = p384::ecdsa::VerifyingKey::from_sec1_bytes(public_key)
                    .map_err(|_| InvalidSignature)?;
                let signature =
                    p384::ecdsa::Signature::from_der(signature).map_err(|_| InvalidSignature)?;

                key.verify_prehash(digest, &signature)
            }
        };

        verified.map_err(|_| InvalidSignature)
    }

    fn public_key_alg_id(&self) -> AlgorithmIdentifier {
        match self.curve {
            Curve::P256 => alg_id::ECDSA_P256,
            Curve::P384 => alg_id::ECDSA_P384,
        }
    }

    fn signature_alg_id(&self) -> AlgorithmIdentifier {
        match self.hash {
            Hash::Sha256 => alg_id::ECDSA_SHA256,
            Hash::Sha384 => alg_id::ECDSA_SHA384,
            Hash::Sha512 => alg_id::ECDSA_SHA512,
        }
    }
}

/// How an RSA signature encodes its digest.
#[derive(Clone, Copy, Debug)]
enum Padding {
    Pkcs1,
    Pss,
}

/// RSA with PKCS#1 v1.5 or PSS and one hash ([`rsa`]), for `rsaEncryption`
/// keys.
#[derive(Debug)]
pub struct Rsa {
    padding: Padding,
    hash: Hash,
}

impl SignatureVerificationAlgorithm for Rsa {
    fn verify_signature(
        &self,
        public_key: &[u8],
        message: &[u8],
        signature: &[u8],
    ) -> Result<(), InvalidSignature> {
        let key = rsa::parse_key(public_key).ok_or(InvalidSignature)?;

        let signed = rsa::Signed { message, signature };
        let verified = match self.padding {
            Padding::Pkcs1 => rsa::verify_pkcs1(&key, self.hash, &signed),
            Padding::Pss => rsa::verify_pss(&key, self.hash, &signed),
        };

        verified.then_some(()).ok_or(InvalidSignature)
    }

    fn public_key_alg_id(&self) -> AlgorithmIdentifier {
        alg_id::RSA_ENCRYPTION
    }

    fn signature_alg_id(&self) -> AlgorithmIdentifier {
        match (self.padding, self.hash) {
            (Padding::Pkcs1, Hash::Sha256) => alg_id::RSA_PKCS1_SHA256,
            (Padding::Pkcs1, Hash::Sha384) => alg_id::RSA_PKCS1_SHA384,
            (Padding::Pkcs1, Hash::Sha512) => alg_id::RSA_PKCS1_SHA512,
            (Padding::Pss, Hash::Sha256) => alg_id::RSA_PSS_SHA256,
            (Padding::Pss, Hash::Sha384) => alg_id::RSA_PSS_SHA384,
            (Padding::Pss, Hash::Sha512) => alg_id::RSA_PSS_SHA512,
        }
    }
}

static ECDSA_P256_SHA256: Ecdsa = Ecdsa {
    curve: Curve::P256,
    hash: Hash::Sha256,
};
static ECDSA_P256_SHA384: Ecdsa = Ecdsa {
    curve: Curve::P256,
    hash: Hash::Sha384,
};
static ECDSA_P384_SHA256: Ecdsa = Ecdsa {
    curve: Curve::P384,
    hash: Hash::Sha256,
};
static ECDSA_P384_SHA384: Ecdsa = Ecdsa {
    curve: Curve::P384,
    hash: Hash::Sha384,
};
static RSA_PKCS1_SHA256: Rsa = Rsa {
    padding: Padding::Pkcs1,
    hash: Hash::Sha256,
};
static RSA_PKCS1_SHA384: Rsa = Rsa {
    padding: Padding::Pkcs1,
    hash: Hash::Sha384,
};
static RSA_PKCS1_SHA512: Rsa = Rsa {
    padding: Padding::Pkcs1,
    hash: Hash::Sha512,
};
static RSA_PSS_SHA256: Rsa = Rsa {
    padding: Padding::Pss,
    hash: Hash::Sha256,
};
static RSA_PSS_SHA384: Rsa = Rsa {
    padding: Padding::Pss,
    hash: Hash::Sha384,
};
static RSA_PSS_SHA512: Rsa = Rsa {
    padding: Padding::Pss,
    hash: Hash::Sha512,
};

/// Every algorithm a certificate may be signed with.
pub static ALGORITHMS: &[&dyn SignatureVerificationAlgorithm] = &[
    &ECDSA_P256_SHA256,
    &ECDSA_P256_SHA384,
    &ECDSA_P384_SHA256,
    &ECDSA_P384_SHA384,
    &RSA_PKCS1_SHA256,
    &RSA_PKCS1_SHA384,
    &RSA_PKCS1_SHA512,
    &RSA_PSS_SHA256,
    &RSA_PSS_SHA384,
    &RSA_PSS_SHA512,
];

/// The `CertificateVerify` schemes taken, with their algorithms: ECDSA with
/// its curve's own hash, and RSA-PSS with `rsaEncryption` keys. PKCS#1 v1.5
/// is never taken there (RFC 8446 §4.4.3).
static HANDSHAKE_ALGORITHMS: [(SignatureScheme, &dyn SignatureVerificationAlgorithm); 5] = [
    (SignatureScheme::EcdsaSecp256r1Sha256, &ECDSA_P256_SHA256),
    (SignatureScheme::EcdsaSecp384r1Sha384, &ECDSA_P384_SHA384),
    (SignatureScheme::RsaPssRsaeSha256, &RSA_PSS_SHA256),
    (SignatureScheme::RsaPssRsaeSha384, &RSA_PSS_SHA384),
    (SignatureScheme::RsaPssRsaeSha512, &RSA_PSS_SHA512),
];

/// The algorithm a `CertificateVerify` scheme names, if it is one taken.
fn handshake_algorithm(
    scheme: SignatureScheme,
) -> Option<&'static dyn SignatureVerificationAlgorithm> {
    HANDSHAKE_ALGORITHMS
        .iter()
        .find(|(taken, _)| *taken == scheme)
        .map(|&(_, algorithm)| algorithm)
}

/// What the guest offers: `embedded-tls`'s signature schemes
/// (ECDSA P-256 and P-384, and Ed25519, which no public CA issues and the
/// verifier refuses) plus RSA (PKCS#1 v1.5 for certificates, PSS for the
/// handshake), and `server_name` as SNI when given (names, never
/// addresses). One suite and one group, `secp256r1` with its key share, so
/// no server can ask for a HelloRetryRequest.
pub fn config(server_name: Option<&str>) -> TlsConfig<'_> {
    let config = TlsConfig::new().enable_rsa_signatures();

    match server_name {
        Some(name) => config.with_server_name(name),
        None => config,
    }
}

/// The trust-anchor file, version 2: `AXTA`, the version, a 16-bit count
/// (1 to [`MAX_ANCHORS`]), then per anchor the subject, the
/// subjectPublicKeyInfo contents, and the name constraints (empty for
/// none): what [`TrustAnchor`] holds. Every length and count is 16-bit
/// little-endian. Version 1, without constraints, is refused.
pub const ANCHORS_MAGIC: &[u8; 4] = b"AXTA";
pub const ANCHORS_VERSION: u8 = 2;
/// Mozilla's store has 121 (`webpki-roots` 1.0.9), the test PKI 3.
pub const MAX_ANCHORS: usize = 160;
/// The largest anchors file (the public store and the test roots take
/// about 56 KB).
pub const MAX_ANCHORS_FILE: usize = 65_536;
/// Bytes before the first anchor.
const ANCHORS_HEADER: usize = 7;

/// Why an anchors file was refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AnchorsError {
    /// Not `AXTA`, or another version.
    NotAnchors,
    /// No anchors, or more than [`MAX_ANCHORS`] (or the space given).
    BadCount,
    /// A length runs past the end, or bytes follow the last anchor.
    Malformed,
    /// Over [`MAX_ANCHORS_FILE`].
    TooLarge,
}

impl fmt::Display for AnchorsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::NotAnchors => "not a version-2 anchors file",
            Self::BadCount => "no anchors, or too many",
            Self::Malformed => "a malformed anchor",
            Self::TooLarge => "the anchors file is too large",
        })
    }
}

impl core::error::Error for AnchorsError {}

/// A placeholder that fills an anchors array before parsing.
pub const NO_ANCHOR: TrustAnchor<'static> = TrustAnchor {
    subject: Der::from_slice(&[]),
    subject_public_key_info: Der::from_slice(&[]),
    name_constraints: None,
};

/// Parses an anchors file into `out`; returns how many (the first ones).
///
/// # Errors
///
/// Any [`AnchorsError`]: the file is too large, not a version-2 anchors
/// file, has a bad count for the format or for `out`, or is malformed.
pub fn parse_anchors<'a>(
    bytes: &'a [u8],
    out: &mut [TrustAnchor<'a>],
) -> Result<usize, AnchorsError> {
    if bytes.len() > MAX_ANCHORS_FILE {
        return Err(AnchorsError::TooLarge);
    }

    let (header, mut rest) = bytes
        .split_at_checked(ANCHORS_HEADER)
        .ok_or(AnchorsError::NotAnchors)?;
    let [m0, m1, m2, m3, version, count_low, count_high] = *header else {
        return Err(AnchorsError::NotAnchors);
    };
    if [m0, m1, m2, m3] != *ANCHORS_MAGIC || version != ANCHORS_VERSION {
        return Err(AnchorsError::NotAnchors);
    }

    let count = usize::from(u16::from_le_bytes([count_low, count_high]));
    if count == 0 || count > MAX_ANCHORS || count > out.len() {
        return Err(AnchorsError::BadCount);
    }

    for slot in out.iter_mut().take(count) {
        let subject = take_required_field(&mut rest)?;
        let spki = take_required_field(&mut rest)?;
        let constraints = take_field(&mut rest)?;
        *slot = TrustAnchor {
            subject: Der::from_slice(subject),
            subject_public_key_info: Der::from_slice(spki),
            name_constraints: (!constraints.is_empty()).then(|| Der::from_slice(constraints)),
        };
    }

    if !rest.is_empty() {
        return Err(AnchorsError::Malformed);
    }
    Ok(count)
}

/// Takes one length-prefixed field off the front of `rest`.
fn take_field<'a>(rest: &mut &'a [u8]) -> Result<&'a [u8], AnchorsError> {
    let (length, tail) = rest.split_at_checked(2).ok_or(AnchorsError::Malformed)?;
    let [low, high] = *length else {
        return Err(AnchorsError::Malformed);
    };

    let length = usize::from(u16::from_le_bytes([low, high]));
    let (value, tail) = tail
        .split_at_checked(length)
        .ok_or(AnchorsError::Malformed)?;
    *rest = tail;
    Ok(value)
}

/// As [`take_field`], for a field that may not be empty.
fn take_required_field<'a>(rest: &mut &'a [u8]) -> Result<&'a [u8], AnchorsError> {
    let value = take_field(rest)?;
    if value.is_empty() {
        return Err(AnchorsError::Malformed);
    }
    Ok(value)
}

/// Encodes anchors in the version-2 format; returns the length, or `None`
/// if they do not fit `out` or the format.
pub fn encode_anchors(anchors: &[TrustAnchor<'_>], out: &mut [u8]) -> Option<usize> {
    if anchors.is_empty() || anchors.len() > MAX_ANCHORS {
        return None;
    }
    let count = u16::try_from(anchors.len()).ok()?;

    let mut at: usize = 0;
    let mut put = |bytes: &[u8]| -> Option<()> {
        let end = at.checked_add(bytes.len())?;
        out.get_mut(at..end)?.copy_from_slice(bytes);
        at = end;
        Some(())
    };
    put(ANCHORS_MAGIC)?;
    put(&[ANCHORS_VERSION])?;
    put(&count.to_le_bytes())?;

    for anchor in anchors {
        let constraints = anchor
            .name_constraints
            .as_ref()
            .map_or(&[][..], |c| c.as_ref());
        let subject = anchor.subject.as_ref();
        let spki = anchor.subject_public_key_info.as_ref();
        if subject.is_empty() || spki.is_empty() {
            return None;
        }
        for value in [subject, spki, constraints] {
            let length = u16::try_from(value.len()).ok()?;
            put(&length.to_le_bytes())?;
            put(value)?;
        }
    }

    (at <= MAX_ANCHORS_FILE).then_some(at)
}

/// Why the verifier refused the server.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refusal {
    Expired,
    NotYetValid,
    /// The certificate is not for the name (or address) asked for.
    WrongName,
    /// No path to a trust anchor.
    UnknownIssuer,
    /// A certificate on the path is not a CA (basicConstraints).
    IssuerNotCa,
    /// A certificate's signature does not verify.
    CertificateSignature,
    /// A signature algorithm not in [`ALGORITHMS`] (or a key it cannot
    /// take, such as RSA over 4,096 bits).
    UnsupportedAlgorithm,
    /// Anything else `rustls-webpki` refuses (malformed, wrong usage, ...).
    InvalidCertificate,
    /// `CertificateVerify` does not verify with the certificate's key.
    HandshakeSignature,
    /// A handshake signature scheme not taken, or one that does not match
    /// the certificate's key.
    Scheme,
    /// No certificate, or more than [`MAX_CHAIN`].
    Chain,
    /// The server's certificate is over [`MAX_CERTIFICATE`] bytes.
    TooLarge,
    /// A raw public key instead of a certificate.
    RawPublicKey,
    /// The name to check is not a DNS name or an IP address.
    BadName,
    /// A certificate or signature came out of order, or twice.
    OutOfOrder,
    /// The handshake completed without the server proving its identity.
    Unauthenticated,
}

impl Refusal {
    #[expect(
        clippy::wildcard_enum_match_arm,
        reason = "webpki::Error is non_exhaustive: every other error is an invalid certificate"
    )]
    fn of(error: &webpki::Error) -> Self {
        use webpki::Error as E;
        match error {
            E::CertExpired { .. } => Self::Expired,
            E::CertNotValidYet { .. } => Self::NotYetValid,
            E::CertNotValidForName(_) => Self::WrongName,
            E::UnknownIssuer => Self::UnknownIssuer,
            E::EndEntityUsedAsCa => Self::IssuerNotCa,
            E::InvalidSignatureForPublicKey => Self::CertificateSignature,
            E::UnsupportedSignatureAlgorithmContext(_)
            | E::UnsupportedSignatureAlgorithmForPublicKeyContext(_) => Self::UnsupportedAlgorithm,
            _ => Self::InvalidCertificate,
        }
    }
}

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Expired => "the certificate has expired",
            Self::NotYetValid => "the certificate is not valid yet",
            Self::WrongName => "the certificate is for another name",
            Self::UnknownIssuer => "the certificate's issuer is not trusted",
            Self::IssuerNotCa => "the certificate was issued by a non-CA",
            Self::CertificateSignature => "the certificate's signature is invalid",
            Self::UnsupportedAlgorithm => "the certificate uses an unsupported algorithm",
            Self::InvalidCertificate => "the certificate is invalid",
            Self::HandshakeSignature => "the server's handshake signature is invalid",
            Self::Scheme => "the server uses an unsupported signature scheme",
            Self::Chain => "the server sent no certificate, or too many",
            Self::TooLarge => "the server's certificate is too large",
            Self::RawPublicKey => "the server sent a raw public key",
            Self::BadName => "the host is not a name or an address",
            Self::OutOfOrder => "the server's handshake messages are out of order",
            Self::Unauthenticated => "the server did not prove its identity",
        })
    }
}

impl core::error::Error for Refusal {}

/// How far the verifier has authenticated the server. The handshake's
/// messages must arrive in this order, each exactly once.
enum Stage {
    /// Nothing checked yet: the server's `Certificate` comes next.
    AwaitingCertificate,
    /// The path and the name check out, and the leaf is kept; its
    /// `CertificateVerify` comes next, over the transcript up to the
    /// certificate.
    CertificateVerified(<Suite as TlsCipherSuite>::Hash),
    /// The leaf's key signed the transcript: the server is authenticated.
    SignatureVerified,
    /// The handshake was refused, and why.
    Refused(Refusal),
}

/// Checks the server's certificates against `anchors` at `now`, for
/// `name`, then its `CertificateVerify` signature.
pub struct Verifier<'a> {
    anchors: &'a [TrustAnchor<'a>],
    now: UnixTime,
    name: [u8; MAX_NAME],
    name_len: usize,
    certificate: [u8; MAX_CERTIFICATE],
    certificate_len: usize,
    stage: Stage,
}

impl<'a> Verifier<'a> {
    /// A verifier for `name` (a DNS name or an IP address) at `now`
    /// (seconds since the Unix epoch).
    pub const fn new(anchors: &'a [TrustAnchor<'a>], now: u64) -> Self {
        Self {
            anchors,
            now: UnixTime::since_unix_epoch(core::time::Duration::from_secs(now)),
            name: [0; MAX_NAME],
            name_len: 0,
            certificate: [0; MAX_CERTIFICATE],
            certificate_len: 0,
            stage: Stage::AwaitingCertificate,
        }
    }

    /// Starts over: new anchors and time, no name, nothing remembered.
    pub fn reset(&mut self, anchors: &'a [TrustAnchor<'a>], now: u64) {
        self.anchors = anchors;
        self.now = UnixTime::since_unix_epoch(core::time::Duration::from_secs(now));
        self.name_len = 0;
        self.certificate_len = 0;
        self.stage = Stage::AwaitingCertificate;
    }

    /// Sets the name the certificate must be for. `false` if it is too long.
    pub fn expect_name(&mut self, name: &str) -> bool {
        let Some(slot) = self.name.get_mut(..name.len()) else {
            return false;
        };

        slot.copy_from_slice(name.as_bytes());
        self.name_len = name.len();
        true
    }

    /// Why the last handshake was refused, if the verifier refused it.
    pub fn refusal(&self) -> Option<Refusal> {
        match self.stage {
            Stage::Refused(refusal) => Some(refusal),
            Stage::AwaitingCertificate
            | Stage::CertificateVerified(_)
            | Stage::SignatureVerified => None,
        }
    }

    /// Whether the server proved its identity: its certificate was checked,
    /// then its signature over the handshake.
    pub fn is_authenticated(&self) -> bool {
        matches!(self.stage, Stage::SignatureVerified)
    }

    /// Decides a handshake that `embedded-tls` reported as `opened`: it
    /// succeeds only if the verifier authenticated the server too. A
    /// handshake that completed without that is refused as
    /// [`Refusal::Unauthenticated`].
    ///
    /// # Errors
    ///
    /// [`HandshakeError::Refused`] if the verifier refused the server or
    /// never authenticated it; otherwise [`HandshakeError::Tls`] with
    /// `embedded-tls`'s error.
    pub fn conclude(&mut self, opened: Result<(), TlsError>) -> Result<(), HandshakeError> {
        if let Some(refusal) = self.refusal() {
            return Err(HandshakeError::Refused(refusal));
        }
        opened.map_err(HandshakeError::Tls)?;

        if !self.is_authenticated() {
            self.stage = Stage::Refused(Refusal::Unauthenticated);
            return Err(HandshakeError::Refused(Refusal::Unauthenticated));
        }
        Ok(())
    }

    fn refuse(&mut self, refusal: Refusal) -> TlsError {
        self.stage = Stage::Refused(refusal);

        match refusal {
            Refusal::HandshakeSignature => TlsError::InvalidSignature,
            Refusal::Scheme => TlsError::InvalidSignatureScheme,
            Refusal::Expired
            | Refusal::NotYetValid
            | Refusal::WrongName
            | Refusal::UnknownIssuer
            | Refusal::IssuerNotCa
            | Refusal::CertificateSignature
            | Refusal::UnsupportedAlgorithm
            | Refusal::InvalidCertificate
            | Refusal::Chain
            | Refusal::TooLarge
            | Refusal::RawPublicKey
            | Refusal::BadName
            | Refusal::OutOfOrder
            | Refusal::Unauthenticated => TlsError::InvalidCertificate,
        }
    }

    /// The server's chain as `rustls-webpki` takes it, or why not.
    fn collect_chain<'c>(
        certificate: &CertificateRef<'c>,
    ) -> Result<[CertificateDer<'c>; MAX_CHAIN], Refusal> {
        let count = certificate.entries.len();
        if count == 0 || count > MAX_CHAIN {
            return Err(Refusal::Chain);
        }

        let mut chain: [CertificateDer<'c>; MAX_CHAIN] =
            core::array::from_fn(|_| CertificateDer::from(&[][..]));
        for (slot, entry) in chain.iter_mut().zip(certificate.entries.iter()) {
            match entry {
                CertificateEntryRef::X509(der) => *slot = CertificateDer::from(*der),
                CertificateEntryRef::RawPublicKey(_) => return Err(Refusal::RawPublicKey),
            }
        }
        Ok(chain)
    }

    fn check_path(&mut self, certificate: &CertificateRef<'_>) -> Result<(), Refusal> {
        let chain = Self::collect_chain(certificate)?;
        let sent = chain
            .get(..certificate.entries.len())
            .ok_or(Refusal::Chain)?;
        let (leaf, intermediates) = sent.split_first().ok_or(Refusal::Chain)?;

        let end_entity =
            webpki::EndEntityCert::try_from(leaf).map_err(|error| Refusal::of(&error))?;
        end_entity
            .verify_for_usage(
                ALGORITHMS,
                self.anchors,
                intermediates,
                self.now,
                webpki::KeyUsage::server_auth(),
                None,
                None,
            )
            .map_err(|error| Refusal::of(&error))?;

        let name = self.name.get(..self.name_len).ok_or(Refusal::BadName)?;
        let name = core::str::from_utf8(name).map_err(|_| Refusal::BadName)?;
        let name = ServerName::try_from(name).map_err(|_| Refusal::BadName)?;
        end_entity
            .verify_is_valid_for_subject_name(&name)
            .map_err(|error| Refusal::of(&error))?;

        let bytes = leaf.as_ref();
        self.certificate
            .get_mut(..bytes.len())
            .ok_or(Refusal::TooLarge)?
            .copy_from_slice(bytes);
        self.certificate_len = bytes.len();
        Ok(())
    }

    fn check_signature(
        &self,
        transcript: <Suite as TlsCipherSuite>::Hash,
        verify: &CertificateVerifyRef<'_>,
    ) -> Result<(), Refusal> {
        let algorithm = handshake_algorithm(verify.signature_scheme).ok_or(Refusal::Scheme)?;

        // RFC 8446 §4.4.3: 64 spaces, the context string, a zero byte, and
        // the transcript hash.
        let mut message = [0x20u8; 64 + 34 + 32];
        message[64..98].copy_from_slice(b"TLS 1.3, server CertificateVerify\x00");
        message[98..].copy_from_slice(&transcript.finalize());

        let leaf = self
            .certificate
            .get(..self.certificate_len)
            .ok_or(Refusal::TooLarge)?;
        let der = CertificateDer::from(leaf);
        let end_entity =
            webpki::EndEntityCert::try_from(&der).map_err(|error| Refusal::of(&error))?;
        end_entity
            .verify_signature(algorithm, &message, verify.signature)
            .map_err(|error| {
                if matches!(error, webpki::Error::InvalidSignatureForPublicKey) {
                    Refusal::HandshakeSignature
                } else {
                    Refusal::Scheme
                }
            })
    }
}

impl TlsVerifier<Suite> for Verifier<'_> {
    /// The name was set by [`Verifier::expect_name`]; the one in the
    /// configuration (the SNI) must be the same.
    fn set_hostname_verification(&mut self, hostname: &str) -> Result<(), TlsError> {
        let expected = self.name.get(..self.name_len);
        if expected == Some(hostname.as_bytes()) {
            Ok(())
        } else {
            Err(self.refuse(Refusal::BadName))
        }
    }

    fn verify_certificate(
        &mut self,
        transcript: &<Suite as TlsCipherSuite>::Hash,
        certificate: CertificateRef,
    ) -> Result<(), TlsError> {
        if !matches!(self.stage, Stage::AwaitingCertificate) {
            return Err(self.refuse(Refusal::OutOfOrder));
        }

        self.check_path(&certificate)
            .map_err(|refusal| self.refuse(refusal))?;
        self.stage = Stage::CertificateVerified(transcript.clone());
        Ok(())
    }

    fn verify_signature(&mut self, verify: CertificateVerifyRef) -> Result<(), TlsError> {
        let Stage::CertificateVerified(transcript) = &self.stage else {
            return Err(self.refuse(Refusal::OutOfOrder));
        };

        let transcript = transcript.clone();
        self.check_signature(transcript, &verify)
            .map_err(|refusal| self.refuse(refusal))?;
        self.stage = Stage::SignatureVerified;
        Ok(())
    }
}

/// Why [`open`] gave no authenticated connection.
#[derive(Clone, Copy, Debug)]
pub enum HandshakeError {
    /// The verifier refused the server, or never authenticated it.
    Refused(Refusal),
    /// The handshake failed for another reason.
    Tls(TlsError),
}

impl fmt::Display for HandshakeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Refused(refusal) => refusal.fmt(f),
            Self::Tls(error) => write!(f, "the TLS handshake failed ({error:?})"),
        }
    }
}

impl core::error::Error for HandshakeError {}

/// Runs the handshake on `connection` with `config`. It succeeds only if
/// the handshake completed and `provider`'s verifier authenticated the
/// server ([`Verifier::conclude`]); every TLS caller connects through here.
///
/// # Errors
///
/// As [`Verifier::conclude`].
pub fn open<S, R>(
    connection: &mut TlsConnection<'_, S, Suite>,
    config: &TlsConfig<'_>,
    provider: &mut Provider<'_, '_, R>,
) -> Result<(), HandshakeError>
where
    S: embedded_io::Read + embedded_io::Write,
    R: CryptoRngCore,
{
    let opened = connection.open(TlsContext::new(config, &mut *provider));
    provider.verifier.conclude(opened)
}

/// What `embedded-tls` asks for: random bytes and the verifier, borrowed so
/// its [`Verifier::refusal`] can be read after a failed handshake.
pub struct Provider<'v, 'a, R> {
    pub verifier: &'v mut Verifier<'a>,
    pub rng: R,
}

impl<R: CryptoRngCore> CryptoProvider for Provider<'_, '_, R> {
    type CipherSuite = Suite;
    type Signature = p256::ecdsa::DerSignature;

    fn rng(&mut self) -> impl CryptoRngCore {
        &mut self.rng
    }

    fn verifier(&mut self) -> Result<&mut impl TlsVerifier<Self::CipherSuite>, TlsError> {
        Ok(&mut *self.verifier)
    }
}

#[cfg(test)]
mod tests;
