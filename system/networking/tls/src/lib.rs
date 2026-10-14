//! TLS for user programs (M25, ADR 0029): `embedded-tls`'s TLS 1.3 client,
//! with every certificate decision made by `rustls-webpki`.
//!
//! - **What a connection is:** TLS 1.3 only, `TLS_AES_128_GCM_SHA256`,
//!   `secp256r1` key exchange, and `ecdsa_secp256r1_sha256` signatures,
//!   both in the handshake and on certificates. No PSK, 0-RTT, client
//!   certificates, or RSA.
//! - **The verifier:**
//!   - builds a path from the server's certificate to a trust anchor
//!     (basicConstraints, key usage, server-auth EKU, validity at the
//!     given time);
//!   - checks the name (DNS or IP address);
//!   - checks `CertificateVerify` over the transcript;
//!   - remembers why it refused ([`Refusal`]).
//! - **Trust anchors** are a versioned file ([`parse_anchors`]), read by
//!   the program and parsed without allocating.
//! - **Memory:** nothing here allocates. The record buffers and the
//!   [`Provider`] (which holds a copy of the server's certificate) belong in
//!   the caller's statics.
//!
//! No `unsafe`.

#![cfg_attr(not(test), no_std)]

use core::fmt;

pub use embedded_io;
pub use embedded_tls::blocking::{Aes128GcmSha256, TlsConfig, TlsConnection, TlsContext, TlsError};
use embedded_tls::blocking::{
    CertificateEntryRef, CertificateRef, CertificateVerifyRef, CryptoProvider, TlsCipherSuite,
    TlsVerifier,
};
use embedded_tls::{CryptoRngCore, SignatureScheme};
pub use pki_types::TrustAnchor;
use pki_types::{
    AlgorithmIdentifier, CertificateDer, Der, InvalidSignature, ServerName,
    SignatureVerificationAlgorithm, UnixTime, alg_id,
};
use sha2::Digest;

/// The one cipher suite.
pub type Suite = Aes128GcmSha256;
/// A full record (16 KiB of plaintext) and its overhead.
pub const READ_BUFFER: usize = 16_640;
/// Records we write: the ClientHello and requests.
pub const WRITE_BUFFER: usize = 4_096;
/// The largest server certificate kept for `CertificateVerify`.
pub const MAX_CERTIFICATE: usize = 4_096;
/// Certificates the server may send: its own and one intermediate. Path
/// building recurses per intermediate, and this depth is the one measured
/// against the 32 KiB user stack (ADR 0029).
pub const MAX_CHAIN: usize = 2;
/// The longest name checked against a certificate.
pub const MAX_NAME: usize = 253;

/// ECDSA on P-256 with SHA-256: the one signature algorithm, as
/// `rustls-webpki` asks for it. Glue over `p256`'s verifier.
#[derive(Debug)]
pub struct EcdsaP256Sha256;

impl SignatureVerificationAlgorithm for EcdsaP256Sha256 {
    fn verify_signature(
        &self,
        public_key: &[u8],
        message: &[u8],
        signature: &[u8],
    ) -> Result<(), InvalidSignature> {
        use p256::ecdsa::signature::Verifier as _;
        use p256::ecdsa::{Signature, VerifyingKey};
        let key = VerifyingKey::from_sec1_bytes(public_key).map_err(|_| InvalidSignature)?;
        let signature = Signature::from_der(signature).map_err(|_| InvalidSignature)?;
        key.verify(message, &signature)
            .map_err(|_| InvalidSignature)
    }

    fn public_key_alg_id(&self) -> AlgorithmIdentifier {
        alg_id::ECDSA_P256
    }

    fn signature_alg_id(&self) -> AlgorithmIdentifier {
        alg_id::ECDSA_SHA256
    }
}

static ECDSA_P256_SHA256: EcdsaP256Sha256 = EcdsaP256Sha256;
/// Every algorithm a certificate may be signed with.
pub static ALGORITHMS: &[&dyn SignatureVerificationAlgorithm] = &[&ECDSA_P256_SHA256];

/// The trust-anchor file, version 1: `AXTA`, the version, a count (1 to
/// [`MAX_ANCHORS`]), then per anchor the subject and the
/// subjectPublicKeyInfo contents (what [`TrustAnchor`] holds), each with a
/// 16-bit little-endian length. No name constraints.
pub const ANCHORS_MAGIC: &[u8; 4] = b"AXTA";
pub const ANCHORS_VERSION: u8 = 1;
pub const MAX_ANCHORS: usize = 4;
/// The largest anchors file.
pub const MAX_ANCHORS_FILE: usize = 4_096;

/// Why an anchors file was refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AnchorsError {
    /// Not `AXTA`, or another version.
    NotAnchors,
    /// No anchors, or more than [`MAX_ANCHORS`].
    BadCount,
    /// A length runs past the end, or bytes follow the last anchor.
    Malformed,
    /// Over [`MAX_ANCHORS_FILE`].
    TooLarge,
}

/// A placeholder that fills an anchors array before parsing.
pub const NO_ANCHOR: TrustAnchor<'static> = TrustAnchor {
    subject: Der::from_slice(&[]),
    subject_public_key_info: Der::from_slice(&[]),
    name_constraints: None,
};

/// Parses an anchors file into `out`; returns how many (the first ones).
pub fn parse_anchors<'a>(
    bytes: &'a [u8],
    out: &mut [TrustAnchor<'a>; MAX_ANCHORS],
) -> Result<usize, AnchorsError> {
    if bytes.len() > MAX_ANCHORS_FILE {
        return Err(AnchorsError::TooLarge);
    }
    let (header, mut rest) = bytes.split_at_checked(6).ok_or(AnchorsError::NotAnchors)?;
    if header[..4] != ANCHORS_MAGIC[..] || header[4] != ANCHORS_VERSION {
        return Err(AnchorsError::NotAnchors);
    }
    let count = usize::from(header[5]);
    if count == 0 || count > MAX_ANCHORS {
        return Err(AnchorsError::BadCount);
    }
    let field = |rest: &mut &'a [u8]| -> Result<&'a [u8], AnchorsError> {
        let (length, tail) = rest.split_at_checked(2).ok_or(AnchorsError::Malformed)?;
        let length = usize::from(u16::from_le_bytes([length[0], length[1]]));
        let (value, tail) = tail
            .split_at_checked(length)
            .ok_or(AnchorsError::Malformed)?;
        if value.is_empty() {
            return Err(AnchorsError::Malformed);
        }
        *rest = tail;
        Ok(value)
    };
    for slot in out.iter_mut().take(count) {
        let subject = field(&mut rest)?;
        let spki = field(&mut rest)?;
        *slot = TrustAnchor {
            subject: Der::from_slice(subject),
            subject_public_key_info: Der::from_slice(spki),
            name_constraints: None,
        };
    }
    if !rest.is_empty() {
        return Err(AnchorsError::Malformed);
    }
    Ok(count)
}

/// Encodes anchors (subject and SPKI contents) in the version-1 format;
/// returns the length, or `None` if they do not fit `out` or the format.
pub fn encode_anchors(anchors: &[(&[u8], &[u8])], out: &mut [u8]) -> Option<usize> {
    if anchors.is_empty() || anchors.len() > MAX_ANCHORS {
        return None;
    }
    let mut at = 0;
    let mut put = |bytes: &[u8]| -> Option<()> {
        out.get_mut(at..at + bytes.len())?.copy_from_slice(bytes);
        at += bytes.len();
        Some(())
    };
    put(ANCHORS_MAGIC)?;
    put(&[ANCHORS_VERSION, anchors.len() as u8])?;
    for (subject, spki) in anchors {
        for value in [subject, spki] {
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
    /// A signature algorithm other than ECDSA P-256 with SHA-256.
    UnsupportedAlgorithm,
    /// Anything else `rustls-webpki` refuses (malformed, wrong usage, ...).
    InvalidCertificate,
    /// `CertificateVerify` does not verify with the certificate's key.
    HandshakeSignature,
    /// A handshake signature scheme other than ECDSA P-256 with SHA-256.
    Scheme,
    /// No certificate, or more than [`MAX_CHAIN`].
    Chain,
    /// The server's certificate is over [`MAX_CERTIFICATE`] bytes.
    TooLarge,
    /// A raw public key instead of a certificate.
    RawPublicKey,
    /// The name to check is not a DNS name or an IP address.
    BadName,
}

impl Refusal {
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
        })
    }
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
    transcript: Option<<Suite as TlsCipherSuite>::Hash>,
    refusal: Option<Refusal>,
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
            transcript: None,
            refusal: None,
        }
    }

    /// Starts over: new anchors and time, no name, nothing remembered.
    pub fn reset(&mut self, anchors: &'a [TrustAnchor<'a>], now: u64) {
        self.anchors = anchors;
        self.now = UnixTime::since_unix_epoch(core::time::Duration::from_secs(now));
        self.name_len = 0;
        self.certificate_len = 0;
        self.transcript = None;
        self.refusal = None;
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
        self.refusal
    }

    fn refuse(&mut self, refusal: Refusal) -> TlsError {
        self.refusal = Some(refusal);
        match refusal {
            Refusal::HandshakeSignature => TlsError::InvalidSignature,
            Refusal::Scheme => TlsError::InvalidSignatureScheme,
            _ => TlsError::InvalidCertificate,
        }
    }

    fn check_path(&mut self, certificate: CertificateRef<'_>) -> Result<(), Refusal> {
        let mut chain: [CertificateDer<'_>; MAX_CHAIN] =
            core::array::from_fn(|_| CertificateDer::from(&[][..]));
        if certificate.entries.is_empty() || certificate.entries.len() > MAX_CHAIN {
            return Err(Refusal::Chain);
        }
        for (slot, entry) in chain.iter_mut().zip(certificate.entries.iter()) {
            match entry {
                CertificateEntryRef::X509(der) => *slot = CertificateDer::from(*der),
                CertificateEntryRef::RawPublicKey(_) => return Err(Refusal::RawPublicKey),
            }
        }
        let count = certificate.entries.len();
        let (leaf, intermediates) = chain[..count].split_first().ok_or(Refusal::Chain)?;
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
        let name =
            core::str::from_utf8(&self.name[..self.name_len]).map_err(|_| Refusal::BadName)?;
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

    fn check_signature(&mut self, verify: &CertificateVerifyRef<'_>) -> Result<(), Refusal> {
        if verify.signature_scheme != SignatureScheme::EcdsaSecp256r1Sha256 {
            return Err(Refusal::Scheme);
        }
        let transcript = self.transcript.take().ok_or(Refusal::Chain)?;
        // RFC 8446 §4.4.3: 64 spaces, the context string, a zero byte, and
        // the transcript hash.
        let mut message = [0x20u8; 64 + 34 + 32];
        message[64..98].copy_from_slice(b"TLS 1.3, server CertificateVerify\x00");
        message[98..].copy_from_slice(&transcript.finalize());
        let der = CertificateDer::from(&self.certificate[..self.certificate_len]);
        let end_entity =
            webpki::EndEntityCert::try_from(&der).map_err(|error| Refusal::of(&error))?;
        end_entity
            .verify_signature(&ECDSA_P256_SHA256, &message, verify.signature)
            .map_err(|_| Refusal::HandshakeSignature)
    }
}

impl TlsVerifier<Suite> for Verifier<'_> {
    /// The name was set by [`Verifier::expect_name`]; the one in the
    /// configuration (the SNI) must be the same.
    fn set_hostname_verification(&mut self, hostname: &str) -> Result<(), TlsError> {
        if hostname.as_bytes() == &self.name[..self.name_len] {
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
        self.check_path(certificate)
            .map_err(|refusal| self.refuse(refusal))?;
        self.transcript = Some(transcript.clone());
        Ok(())
    }

    fn verify_signature(&mut self, verify: CertificateVerifyRef) -> Result<(), TlsError> {
        self.check_signature(&verify)
            .map_err(|refusal| self.refuse(refusal))
    }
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
