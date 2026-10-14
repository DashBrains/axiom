//! The verifier against the test PKI `netpeer` serves (`tools/netpeer/certs`,
//! ADR 0029), at the tests' pinned time; and the anchors format.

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

/// The tests' pinned clock, a few seconds after boot (ADR 0028).
const PINNED: u64 = 1_709_208_005;

fn anchors() -> Vec<TrustAnchor<'static>> {
    let mut out = [NO_ANCHOR; MAX_ANCHORS];
    let count = parse_anchors(ANCHORS, &mut out).unwrap();
    out.into_iter().take(count).collect()
}

/// The verifier's decision on `chain` for `name` at `now`.
fn check(chain: &[&[u8]], name: &str, now: u64) -> Result<(), Option<Refusal>> {
    let anchors = anchors();
    let mut verifier = Verifier::new(&anchors, now);
    assert!(verifier.expect_name(name));
    let mut certificate = CertificateRef::with_context(&[]);
    for der in chain {
        certificate
            .entries
            .push(CertificateEntryRef::X509(der))
            .unwrap();
    }
    verifier
        .verify_certificate(&Sha256::new(), certificate)
        .map_err(|_| verifier.refusal())
}

#[test]
fn the_committed_anchors_are_the_test_ca() {
    let anchors = anchors();
    assert_eq!(anchors.len(), 1);
    // The CA validates its own leaf: the anchor is `ca`.
    assert_eq!(check(&[VALID], "peer.axiom.test", PINNED), Ok(()));
    assert!(CA.len() > 100);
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
    let mut forged = VALID.to_vec();
    *forged.last_mut().unwrap() ^= 1;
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
        at(&[VALID; 3], "peer.axiom.test"),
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
    let mut verifier = Verifier::new(&anchors, PINNED);
    assert!(verifier.expect_name("peer.axiom.test"));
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
    let key = SigningKey::from_pkcs8_der(VALID_KEY).unwrap();
    let mut transcript = Sha256::new();
    transcript.update(b"the handshake so far");
    let mut message = vec![0x20u8; 64];
    message.extend_from_slice(b"TLS 1.3, server CertificateVerify\x00");
    message.extend_from_slice(&transcript.clone().finalize());
    let signature: DerSignature = key.sign(&message);

    let verify = |signature: &[u8], scheme: SignatureScheme, transcript: &Sha256| {
        let mut verifier = Verifier::new(&anchors, PINNED);
        assert!(verifier.expect_name("peer.axiom.test"));
        let mut certificate = CertificateRef::with_context(&[]);
        certificate
            .entries
            .push(CertificateEntryRef::X509(VALID))
            .unwrap();
        verifier
            .verify_certificate(transcript, certificate)
            .unwrap();
        let verify = CertificateVerifyRef {
            signature_scheme: scheme,
            signature,
        };
        verifier
            .verify_signature(verify)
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
}

#[test]
fn the_anchors_format_round_trips_and_refuses_damage() {
    let mut out = [0u8; MAX_ANCHORS_FILE];
    let n = encode_anchors(&[(b"subject", b"key"), (b"s2", b"k2")], &mut out).unwrap();
    let mut anchors = [NO_ANCHOR; MAX_ANCHORS];
    assert_eq!(parse_anchors(&out[..n], &mut anchors), Ok(2));
    assert_eq!(anchors[1].subject.as_ref(), b"s2");
    assert_eq!(anchors[0].subject_public_key_info.as_ref(), b"key");
    let good = out[..n].to_vec();
    let refused = |bytes: &[u8]| {
        let mut anchors = [NO_ANCHOR; MAX_ANCHORS];
        parse_anchors(bytes, &mut anchors).unwrap_err()
    };
    assert_eq!(refused(b""), AnchorsError::NotAnchors);
    assert_eq!(refused(b"AXTB\x01\x01"), AnchorsError::NotAnchors);
    let mut version = good.clone();
    version[4] = 2;
    assert_eq!(refused(&version), AnchorsError::NotAnchors);
    for count in [0u8, 5] {
        let mut bad = good.clone();
        bad[5] = count;
        assert_eq!(refused(&bad), AnchorsError::BadCount);
    }
    let mut more = good.clone();
    more[5] = 3;
    assert_eq!(refused(&more), AnchorsError::Malformed);
    let mut trailing = good.clone();
    trailing.push(0);
    assert_eq!(refused(&trailing), AnchorsError::Malformed);
    for cut in 6..good.len() {
        assert_eq!(
            refused(&good[..cut]),
            AnchorsError::Malformed,
            "cut at {cut}"
        );
    }
    let mut empty_field = good.clone();
    empty_field[6] = 0;
    empty_field[7] = 0;
    assert_eq!(refused(&empty_field), AnchorsError::Malformed);
    assert_eq!(
        refused(&vec![0; MAX_ANCHORS_FILE + 1]),
        AnchorsError::TooLarge
    );
    assert_eq!(encode_anchors(&[], &mut out), None);
    let pair: (&[u8], &[u8]) = (b"a", b"b");
    assert_eq!(encode_anchors(&[pair; 5], &mut out), None);
    assert_eq!(encode_anchors(&[(b"a", b"b")], &mut [0u8; 8]), None);
}
