//! The verifier against the test PKI `netpeer` serves
//! (`tools/netpeer/certs`), at the tests' pinned time; and the anchors format.

use embedded_tls::SignatureScheme;
use embedded_tls::blocking::{CertificateEntryRef, CertificateRef, CertificateVerifyRef};
use p256::ecdsa::signature::Signer;
use p256::ecdsa::{DerSignature, SigningKey};
use p256::pkcs8::DecodePrivateKey;
use sha2::{Digest, Sha256};

use super::*;

const ANCHORS: &[u8] = include_bytes!("../../../../tools/netpeer/certs/anchors");
const CA: &[u8] = include_bytes!("../../../../tools/netpeer/certs/ca.der");
const INTERMEDIATE: &[u8] = include_bytes!("../../../../tools/netpeer/certs/intermediate.der");
const VALID: &[u8] = include_bytes!("../../../../tools/netpeer/certs/valid.der");
const VALID_KEY: &[u8] = include_bytes!("../../../../tools/netpeer/certs/valid.key");
const VIA_INTERMEDIATE: &[u8] =
    include_bytes!("../../../../tools/netpeer/certs/via-intermediate.der");
const WRONG_NAME: &[u8] = include_bytes!("../../../../tools/netpeer/certs/wrong-name.der");
const EXPIRED: &[u8] = include_bytes!("../../../../tools/netpeer/certs/expired.der");
const NOT_YET_VALID: &[u8] = include_bytes!("../../../../tools/netpeer/certs/not-yet-valid.der");
const UNKNOWN_ISSUER: &[u8] = include_bytes!("../../../../tools/netpeer/certs/unknown-issuer.der");
const NOT_A_CA: &[u8] = include_bytes!("../../../../tools/netpeer/certs/not-a-ca.der");
const OTHER_CA: &[u8] = include_bytes!("../../../../tools/netpeer/certs/other-ca.der");
const RSA_INTERMEDIATE: &[u8] =
    include_bytes!("../../../../tools/netpeer/certs/rsa-intermediate.der");
const RSA_VALID: &[u8] = include_bytes!("../../../../tools/netpeer/certs/rsa-valid.der");
const P384_VALID: &[u8] = include_bytes!("../../../../tools/netpeer/certs/p384-valid.der");
const P384_VALID_KEY: &[u8] = include_bytes!("../../../../tools/netpeer/certs/p384-valid.key");
const DEEP_RSA_1: &[u8] = include_bytes!("../../../../tools/netpeer/certs/deep-rsa-1.der");
const DEEP_RSA_2: &[u8] = include_bytes!("../../../../tools/netpeer/certs/deep-rsa-2.der");
const DEEP_P384: &[u8] = include_bytes!("../../../../tools/netpeer/certs/deep-p384.der");
const DEEP_VALID: &[u8] = include_bytes!("../../../../tools/netpeer/certs/deep-valid.der");

/// The tests' pinned clock: a few seconds after the guest's boot time, inside
/// every valid certificate's window.
const PINNED: u64 = 1_709_208_005;

fn anchors() -> Vec<TrustAnchor<'static>> {
    let mut out = [NO_ANCHOR; MAX_ANCHORS];
    let count = parse_anchors(ANCHORS, &mut out).unwrap();

    out.into_iter().take(count).collect()
}

/// A verifier for `peer.axiom.test` at the pinned time.
fn peer_verifier<'a>(anchors: &'a [TrustAnchor<'a>]) -> Verifier<'a> {
    let mut verifier = Verifier::new(anchors, PINNED);
    assert!(verifier.expect_name("peer.axiom.test"));

    verifier
}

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

/// The transcript every handshake test signs or checks.
fn handshake_transcript() -> Sha256 {
    let mut transcript = Sha256::new();
    transcript.update(b"the handshake so far");

    transcript
}

/// The `CertificateVerify` message for `transcript` (RFC 8446 §4.4.3).
fn verify_message(transcript: &Sha256) -> Vec<u8> {
    let mut message = vec![0x20u8; 64];
    message.extend_from_slice(b"TLS 1.3, server CertificateVerify\x00");
    message.extend_from_slice(&transcript.clone().finalize());

    message
}

/// `valid`'s key's `CertificateVerify` signature over `transcript`.
fn valid_signature(transcript: &Sha256) -> DerSignature {
    let key = SigningKey::from_pkcs8_der(VALID_KEY).unwrap();

    key.sign(&verify_message(transcript))
}

fn certificate_verify(signature: &DerSignature) -> CertificateVerifyRef<'_> {
    CertificateVerifyRef {
        signature_scheme: SignatureScheme::EcdsaSecp256r1Sha256,
        signature: signature.as_bytes(),
    }
}

/// The verifier's decision on `chain` for `name` at `now`.
fn check(chain: &[&[u8]], name: &str, now: u64) -> Result<(), Option<Refusal>> {
    let anchors = anchors();
    let mut verifier = Verifier::new(&anchors, now);
    assert!(verifier.expect_name(name));

    verifier
        .verify_certificate(&Sha256::new(), certificate_of(chain))
        .map_err(|_| verifier.refusal())
}

/// The verifier's answer to `signature` under `scheme`, after `chain`.
fn handshake(
    chain: &[&[u8]],
    scheme: SignatureScheme,
    signature: &[u8],
) -> Result<(), Option<Refusal>> {
    let anchors = anchors();
    let mut verifier = peer_verifier(&anchors);
    verifier
        .verify_certificate(&handshake_transcript(), certificate_of(chain))
        .unwrap();

    verifier
        .verify_signature(CertificateVerifyRef {
            signature_scheme: scheme,
            signature,
        })
        .map_err(|_| verifier.refusal())
}

#[test]
fn the_committed_anchors_are_the_three_test_roots() {
    let anchors = anchors();

    assert_eq!(anchors.len(), 3);
    assert!(
        anchors
            .iter()
            .all(|anchor| anchor.name_constraints.is_none())
    );

    // Each root validates its own leaf.
    assert_eq!(check(&[VALID], "peer.axiom.test", PINNED), Ok(()));
    assert_eq!(
        check(&[RSA_VALID, RSA_INTERMEDIATE], "peer.axiom.test", PINNED),
        Ok(())
    );
    assert_eq!(check(&[P384_VALID], "peer.axiom.test", PINNED), Ok(()));
    assert!(CA.len() > 100);
}

#[test]
fn rsa_p384_and_deep_chains_are_accepted_and_damage_refused() {
    let at = |chain: &[&[u8]]| check(chain, "peer.axiom.test", PINNED);
    let forged = |der: &[u8]| {
        let mut der = der.to_vec();
        *der.last_mut().unwrap() ^= 1;
        der
    };
    let deep = [DEEP_VALID, DEEP_P384, DEEP_RSA_2, DEEP_RSA_1, OTHER_CA];

    // Five certificates, three intermediates on the path, one unused.
    assert_eq!(at(&deep), Ok(()));
    assert_eq!(at(&deep[..4]), Ok(()), "without the unused one");
    assert_eq!(
        at(&[deep.as_slice(), &[CA]].concat()),
        Err(Some(Refusal::Chain))
    );

    // A missing link leaves no path: the issuer is reported.
    assert_eq!(
        at(&[DEEP_VALID, DEEP_P384, DEEP_RSA_2]),
        Err(Some(Refusal::UnknownIssuer))
    );
    assert_eq!(at(&[RSA_VALID]), Err(Some(Refusal::UnknownIssuer)));

    assert_eq!(
        at(&[&forged(RSA_VALID), RSA_INTERMEDIATE]),
        Err(Some(Refusal::CertificateSignature))
    );
    assert_eq!(
        at(&[RSA_VALID, &forged(RSA_INTERMEDIATE)]),
        Err(Some(Refusal::CertificateSignature))
    );
    assert_eq!(
        at(&[&forged(P384_VALID)]),
        Err(Some(Refusal::CertificateSignature))
    );
    assert_eq!(
        at(&[DEEP_VALID, &forged(DEEP_P384), DEEP_RSA_2, DEEP_RSA_1]),
        Err(Some(Refusal::CertificateSignature))
    );

    // Names and windows apply to every algorithm.
    assert_eq!(
        check(&[P384_VALID], "other.axiom.test", PINNED),
        Err(Some(Refusal::WrongName))
    );
    assert_eq!(
        check(
            &[RSA_VALID, RSA_INTERMEDIATE],
            "peer.axiom.test",
            2_082_758_401
        ),
        Err(Some(Refusal::Expired))
    );
}

#[test]
fn valid_chains_are_accepted_by_name_and_address() {
    assert_eq!(check(&[VALID], "peer.axiom.test", PINNED), Ok(()));
    assert_eq!(check(&[VALID], "10.0.2.2", PINNED), Ok(()));
    assert_eq!(
        check(&[VIA_INTERMEDIATE, INTERMEDIATE], "peer.axiom.test", PINNED),
        Ok(())
    );

    // Today (the smoke test's clock) is inside the window too.
    assert_eq!(check(&[VALID], "peer.axiom.test", 1_790_000_000), Ok(()));
}

#[test]
fn every_bad_certificate_is_refused_by_reason() {
    let at = |chain: &[&[u8]], name: &str| check(chain, name, PINNED);
    let mut forged = VALID.to_vec();
    *forged.last_mut().unwrap() ^= 1;

    assert_eq!(
        at(&[VALID], "other.axiom.test"),
        Err(Some(Refusal::WrongName))
    );
    assert_eq!(at(&[VALID], "10.0.2.3"), Err(Some(Refusal::WrongName)));
    assert_eq!(
        at(&[WRONG_NAME], "peer.axiom.test"),
        Err(Some(Refusal::WrongName))
    );
    assert_eq!(
        at(&[EXPIRED], "peer.axiom.test"),
        Err(Some(Refusal::Expired))
    );
    assert_eq!(
        at(&[NOT_YET_VALID], "peer.axiom.test"),
        Err(Some(Refusal::NotYetValid))
    );
    assert_eq!(
        at(&[UNKNOWN_ISSUER], "peer.axiom.test"),
        Err(Some(Refusal::UnknownIssuer))
    );

    // A leaf that signs another: only basicConstraints refuses it.
    assert_eq!(
        at(&[NOT_A_CA, VALID], "peer.axiom.test"),
        Err(Some(Refusal::IssuerNotCa))
    );

    // The intermediate is needed: alone, the leaf has no path.
    assert_eq!(
        at(&[VIA_INTERMEDIATE], "peer.axiom.test"),
        Err(Some(Refusal::UnknownIssuer))
    );
    assert_eq!(
        at(&[&forged], "peer.axiom.test"),
        Err(Some(Refusal::CertificateSignature))
    );

    // The anchor itself is not a server certificate.
    assert!(at(&[CA], "peer.axiom.test").is_err());

    // Garbage, and the chain's bounds.
    assert_eq!(
        at(&[b"not a certificate"], "peer.axiom.test"),
        Err(Some(Refusal::InvalidCertificate))
    );
    assert_eq!(at(&[], "peer.axiom.test"), Err(Some(Refusal::Chain)));
    assert_eq!(
        at(&[VALID; MAX_CHAIN + 1], "peer.axiom.test"),
        Err(Some(Refusal::Chain))
    );
    assert_eq!(at(&[VALID], "not a name"), Err(Some(Refusal::BadName)));

    // The window's edges, around the valid certificate.
    assert_eq!(
        check(&[VALID], "peer.axiom.test", 1_704_067_199),
        Err(Some(Refusal::NotYetValid))
    );
    assert_eq!(
        check(&[VALID], "peer.axiom.test", 2_082_758_401),
        Err(Some(Refusal::Expired))
    );
}

#[test]
fn a_raw_public_key_and_a_mismatched_sni_are_refused() {
    let anchors = anchors();
    let mut verifier = peer_verifier(&anchors);
    let mut certificate = CertificateRef::with_context(&[]);
    certificate
        .entries
        .push(CertificateEntryRef::RawPublicKey(&[4; 65]))
        .unwrap();

    assert!(
        verifier
            .verify_certificate(&Sha256::new(), certificate)
            .is_err()
    );
    assert_eq!(verifier.refusal(), Some(Refusal::RawPublicKey));

    assert!(
        TlsVerifier::<Suite>::set_hostname_verification(&mut verifier, "peer.axiom.test").is_ok()
    );
    assert!(TlsVerifier::<Suite>::set_hostname_verification(&mut verifier, "elsewhere").is_err());
    assert_eq!(verifier.refusal(), Some(Refusal::BadName));
    assert!(!verifier.expect_name(&"a".repeat(MAX_NAME + 1)));
}

/// `CertificateVerify`: signed by the certificate's key over the transcript.
#[test]
fn the_handshake_signature_must_match_the_certificate_and_transcript() {
    let anchors = anchors();
    let transcript = handshake_transcript();
    let signature = valid_signature(&transcript);
    let verify = |signature: &[u8], scheme: SignatureScheme, transcript: &Sha256| {
        let mut verifier = peer_verifier(&anchors);
        verifier
            .verify_certificate(transcript, certificate_of(&[VALID]))
            .unwrap();

        verifier
            .verify_signature(CertificateVerifyRef {
                signature_scheme: scheme,
                signature,
            })
            .map_err(|_| verifier.refusal())
    };

    assert_eq!(
        verify(
            signature.as_bytes(),
            SignatureScheme::EcdsaSecp256r1Sha256,
            &transcript
        ),
        Ok(())
    );

    let mut other = Sha256::new();
    other.update(b"another handshake");
    assert_eq!(
        verify(
            signature.as_bytes(),
            SignatureScheme::EcdsaSecp256r1Sha256,
            &other
        ),
        Err(Some(Refusal::HandshakeSignature))
    );

    let mut damaged = signature.as_bytes().to_vec();
    let last = damaged.len() - 1;
    damaged[last] ^= 1;
    assert_eq!(
        verify(&damaged, SignatureScheme::EcdsaSecp256r1Sha256, &transcript),
        Err(Some(Refusal::HandshakeSignature))
    );
    assert_eq!(
        verify(signature.as_bytes(), SignatureScheme::Ed25519, &transcript),
        Err(Some(Refusal::Scheme))
    );

    // Another curve's scheme with this key.
    assert_eq!(
        verify(
            signature.as_bytes(),
            SignatureScheme::EcdsaSecp384r1Sha384,
            &transcript
        ),
        Err(Some(Refusal::Scheme))
    );
}

#[test]
fn p384_handshake_signatures_are_checked() {
    let message = verify_message(&handshake_transcript());
    let damage = |signature: &[u8]| {
        let mut damaged = signature.to_vec();
        let middle = damaged.len() / 2;
        damaged[middle] ^= 1;
        damaged
    };
    let key = p384::ecdsa::SigningKey::from_pkcs8_der(P384_VALID_KEY).unwrap();
    let signature: p384::ecdsa::DerSignature = key.sign(&message);
    let p384 = [P384_VALID];

    // P-384 with SHA-384.
    let scheme = SignatureScheme::EcdsaSecp384r1Sha384;
    assert_eq!(handshake(&p384, scheme, signature.as_bytes()), Ok(()));
    assert_eq!(
        handshake(&p384, scheme, &damage(signature.as_bytes())),
        Err(Some(Refusal::HandshakeSignature))
    );
    assert_eq!(
        handshake(
            &p384,
            SignatureScheme::EcdsaSecp256r1Sha256,
            signature.as_bytes()
        ),
        Err(Some(Refusal::Scheme))
    );

    // RSA-PSS is checked in `netpeer`'s tests, against the `rsa` crate.
    assert_eq!(
        handshake(
            &p384,
            SignatureScheme::RsaPssRsaeSha256,
            signature.as_bytes()
        ),
        Err(Some(Refusal::Scheme))
    );
}

#[test]
fn the_anchors_format_round_trips_and_refuses_damage() {
    let anchor =
        |subject: &'static [u8], key: &'static [u8], constraints: Option<&'static [u8]>| {
            TrustAnchor {
                subject: Der::from_slice(subject),
                subject_public_key_info: Der::from_slice(key),
                name_constraints: constraints.map(Der::from_slice),
            }
        };
    let refused = |bytes: &[u8]| {
        let mut anchors = [NO_ANCHOR; MAX_ANCHORS];
        parse_anchors(bytes, &mut anchors).unwrap_err()
    };

    let mut out = vec![0u8; MAX_ANCHORS_FILE];
    let n = encode_anchors(
        &[
            anchor(b"subject", b"key", None),
            anchor(b"s2", b"k2", Some(b"nc")),
        ],
        &mut out,
    )
    .unwrap();
    let good = out[..n].to_vec();

    let mut anchors = [NO_ANCHOR; MAX_ANCHORS];
    assert_eq!(parse_anchors(&good, &mut anchors), Ok(2));
    assert_eq!(anchors[1].subject.as_ref(), b"s2");
    assert_eq!(anchors[0].subject_public_key_info.as_ref(), b"key");
    assert_eq!(anchors[0].name_constraints, None);
    assert_eq!(
        anchors[1].name_constraints.as_ref().map(|c| c.as_ref()),
        Some(&b"nc"[..])
    );

    assert_eq!(refused(b""), AnchorsError::NotAnchors);
    assert_eq!(refused(b"AXTB\x02\x01\x00"), AnchorsError::NotAnchors);
    let mut version = good.clone();
    version[4] = 1;
    assert_eq!(refused(&version), AnchorsError::NotAnchors, "version 1");

    for count in [0u16, u16::try_from(MAX_ANCHORS).unwrap() + 1] {
        let mut bad = good.clone();
        bad[5..7].copy_from_slice(&count.to_le_bytes());
        assert_eq!(refused(&bad), AnchorsError::BadCount);
    }

    // More anchors than room given.
    let mut small = [NO_ANCHOR; 1];
    assert_eq!(
        parse_anchors(&good, &mut small),
        Err(AnchorsError::BadCount)
    );

    let mut more = good.clone();
    more[5] = 3;
    assert_eq!(refused(&more), AnchorsError::Malformed);
    let mut trailing = good.clone();
    trailing.push(0);
    assert_eq!(refused(&trailing), AnchorsError::Malformed);
    for cut in 7..good.len() {
        assert_eq!(
            refused(&good[..cut]),
            AnchorsError::Malformed,
            "cut at {cut}"
        );
    }

    // An empty subject or key is refused; empty constraints are none.
    let mut empty_subject = good.clone();
    empty_subject[7..9].copy_from_slice(&[0, 0]);
    assert_eq!(refused(&empty_subject), AnchorsError::Malformed);
    assert_eq!(
        refused(&vec![0; MAX_ANCHORS_FILE + 1]),
        AnchorsError::TooLarge
    );

    assert_eq!(encode_anchors(&[], &mut out), None);
    assert_eq!(encode_anchors(&[anchor(b"", b"k", None)], &mut out), None);
    let many = vec![anchor(b"a", b"b", None); MAX_ANCHORS + 1];
    assert_eq!(encode_anchors(&many, &mut out), None);
    assert_eq!(
        encode_anchors(&[anchor(b"a", b"b", None)], &mut [0u8; 8]),
        None
    );
}

/// `embedded-tls` accepts a server `Finished` with no `Certificate` and no
/// `CertificateVerify` before it; the verifier must not.
#[test]
fn a_handshake_that_skipped_the_certificate_is_refused() {
    let anchors = anchors();
    let mut verifier = peer_verifier(&anchors);

    assert!(!verifier.is_authenticated());
    assert!(matches!(
        verifier.conclude(Ok(())),
        Err(HandshakeError::Refused(Refusal::Unauthenticated))
    ));
    assert_eq!(verifier.refusal(), Some(Refusal::Unauthenticated));
    assert!(!verifier.is_authenticated());
}

#[test]
fn a_handshake_that_skipped_the_signature_is_refused() {
    let anchors = anchors();
    let mut verifier = peer_verifier(&anchors);
    verifier
        .verify_certificate(&Sha256::new(), certificate_of(&[VALID]))
        .unwrap();

    assert!(!verifier.is_authenticated());
    assert!(matches!(
        verifier.conclude(Ok(())),
        Err(HandshakeError::Refused(Refusal::Unauthenticated))
    ));
}

#[test]
fn a_signature_before_the_certificate_is_refused() {
    let anchors = anchors();
    let mut verifier = peer_verifier(&anchors);
    let transcript = Sha256::new();
    let signature = valid_signature(&transcript);

    assert!(
        verifier
            .verify_signature(certificate_verify(&signature))
            .is_err()
    );
    assert_eq!(verifier.refusal(), Some(Refusal::OutOfOrder));
    assert!(matches!(
        verifier.conclude(Ok(())),
        Err(HandshakeError::Refused(Refusal::OutOfOrder))
    ));
}

#[test]
fn a_repeated_certificate_or_signature_is_refused() {
    let anchors = anchors();
    let transcript = Sha256::new();
    let signature = valid_signature(&transcript);

    let mut verifier = peer_verifier(&anchors);
    verifier
        .verify_certificate(&transcript, certificate_of(&[VALID]))
        .unwrap();
    assert!(
        verifier
            .verify_certificate(&transcript, certificate_of(&[VALID]))
            .is_err()
    );
    assert_eq!(verifier.refusal(), Some(Refusal::OutOfOrder));

    let mut verifier = peer_verifier(&anchors);
    verifier
        .verify_certificate(&transcript, certificate_of(&[VALID]))
        .unwrap();
    verifier
        .verify_signature(certificate_verify(&signature))
        .unwrap();
    assert!(
        verifier
            .verify_signature(certificate_verify(&signature))
            .is_err()
    );
    assert_eq!(verifier.refusal(), Some(Refusal::OutOfOrder));
    assert!(!verifier.is_authenticated());
}

#[test]
fn only_a_certificate_then_its_signature_authenticates() {
    let anchors = anchors();
    let transcript = Sha256::new();
    let signature = valid_signature(&transcript);
    let mut verifier = peer_verifier(&anchors);

    verifier
        .verify_certificate(&transcript, certificate_of(&[VALID]))
        .unwrap();
    verifier
        .verify_signature(certificate_verify(&signature))
        .unwrap();

    assert!(verifier.is_authenticated());
    assert!(verifier.conclude(Ok(())).is_ok());
    assert!(matches!(
        verifier.conclude(Err(TlsError::IoError)),
        Err(HandshakeError::Tls(TlsError::IoError))
    ));

    verifier.reset(&anchors, PINNED);
    assert!(!verifier.is_authenticated());
    assert_eq!(verifier.refusal(), None);
}

/// The verifier's reason outranks the error `embedded-tls` reports for it.
#[test]
fn a_refusal_is_reported_over_the_handshake_error() {
    let anchors = anchors();
    let mut verifier = Verifier::new(&anchors, PINNED);
    assert!(verifier.expect_name("other.axiom.test"));

    assert!(
        verifier
            .verify_certificate(&Sha256::new(), certificate_of(&[VALID]))
            .is_err()
    );
    assert!(matches!(
        verifier.conclude(Err(TlsError::InvalidCertificate)),
        Err(HandshakeError::Refused(Refusal::WrongName))
    ));
}
