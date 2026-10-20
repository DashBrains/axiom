//! The guest's RSA (`tls_client::rsa`) against an independent one: `ring` signs with the test PKI's committed keys (2,048, 3,072, and
//! 4,096 bits), and malformed encodings, written here from RFC 8017 again,
//! are signed with the raw private key (`crypto-bigint`). Hashes come from
//! `tls_client::sha2`, the guest's own build of the crate: a second build
//! of it here would break per-package feature resolution.

use crypto_bigint::modular::runtime_mod::{DynResidue, DynResidueParams};
use crypto_bigint::{Encoding, U4096};
use ring::rand::SystemRandom;
use ring::signature::{self, RsaEncoding, RsaKeyPair};
use tls_client::rsa::{Hash, PublicKey, Signed, parse_key, verify_pkcs1, verify_pss};
use tls_client::sha2::{Digest, Sha256, Sha384, Sha512};

const KEYS: [&[u8]; 3] = [
    include_bytes!("../../certs/rsa-valid.key"),
    include_bytes!("../../certs/deep-rsa-2.key"),
    include_bytes!("../../certs/rsa-ca.key"),
];
const KEY_2049: &[u8] = include_bytes!("../../certs/rsa-2049.key");
const HASHES: [Hash; 3] = [Hash::Sha256, Hash::Sha384, Hash::Sha512];

/// The hash of `parts`, one after another.
fn digest(hash: Hash, parts: &[&[u8]]) -> Vec<u8> {
    fn run<D: Digest>(parts: &[&[u8]]) -> Vec<u8> {
        let mut hasher = D::new();
        for part in parts {
            hasher.update(part);
        }
        hasher.finalize().to_vec()
    }
    match hash {
        Hash::Sha256 => run::<Sha256>(parts),
        Hash::Sha384 => run::<Sha384>(parts),
        Hash::Sha512 => run::<Sha512>(parts),
    }
}

/// RFC 8017 §9.2, note 1.
fn digest_info(hash: Hash) -> Vec<u8> {
    let (id, length) = match hash {
        Hash::Sha256 => (1, 32),
        Hash::Sha384 => (2, 48),
        Hash::Sha512 => (3, 64),
    };
    let mut out = vec![0x30, 0x11 + length, 0x30, 0x0d, 0x06, 0x09];
    out.extend_from_slice(&[0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x02, id]);
    out.extend_from_slice(&[0x05, 0x00, 0x04, length]);
    out
}

/// MGF1 (RFC 8017 B.2.1).
fn mgf1(hash: Hash, seed: &[u8], out: &mut [u8]) {
    for (counter, chunk) in out.chunks_mut(hash.digest_len()).enumerate() {
        let mask = digest(
            hash,
            &[seed, &u32::try_from(counter).unwrap().to_be_bytes()],
        );
        chunk.copy_from_slice(&mask[..chunk.len()]);
    }
}

/// A DER element's contents and what follows (test keys only).
fn element(input: &[u8]) -> (&[u8], &[u8]) {
    let (length, header) = match input[1] {
        n @ 0..=0x7f => (usize::from(n), 2),
        0x81 => (usize::from(input[2]), 3),
        0x82 => (usize::from(input[2]) << 8 | usize::from(input[3]), 4),
        _ => panic!("a longer length"),
    };
    input[header..].split_at(length)
}

/// An RSA private key: its modulus, private exponent, and size.
struct Private {
    n: Vec<u8>,
    d: Vec<u8>,
    /// `RSAPublicKey` in DER, what the guest parses.
    public: Vec<u8>,
    bytes: usize,
}

/// The parts of a PKCS#8 RSA key (RFC 5208, RFC 8017 A.1.2).
fn private(pkcs8: &[u8]) -> Private {
    let (info, _) = element(pkcs8);
    let (_version, rest) = element(info);
    let (_algorithm, rest) = element(rest);
    let (key, _) = element(rest);
    let (key, _) = element(key);
    let (_version, rest) = element(key);
    let (n, rest) = element(rest);
    let (e, rest) = element(rest);
    let (d, _) = element(rest);
    let strip = |v: &[u8]| v.strip_prefix(&[0]).unwrap_or(v).to_vec();
    let mut public = Vec::new();
    for value in [n, e] {
        public.push(0x02);
        push_length(&mut public, value.len());
        public.extend_from_slice(value);
    }
    let mut sequence = vec![0x30];
    push_length(&mut sequence, public.len());
    sequence.extend(public);
    let n = strip(n);
    Private {
        bytes: n.len(),
        n,
        d: strip(d),
        public: sequence,
    }
}

fn push_length(out: &mut Vec<u8>, length: usize) {
    let [_, _, _, _, _, _, high, low] = length.to_be_bytes();
    match length {
        0..=0x7f => out.push(low),
        0x80..=0xff => out.extend_from_slice(&[0x81, low]),
        _ => out.extend_from_slice(&[0x82, high, low]),
    }
}

fn padded(value: &[u8]) -> U4096 {
    let mut out = [0u8; 512];
    out[512 - value.len()..].copy_from_slice(value);
    U4096::from_be_slice(&out)
}

/// `encoded^d mod n`, as long as the modulus: a signature on any encoding.
fn raw_sign(key: &Private, encoded: &[u8]) -> Vec<u8> {
    let params = DynResidueParams::new(&padded(&key.n));
    let s = DynResidue::new(&padded(encoded), params)
        .pow(&padded(&key.d))
        .retrieve()
        .to_be_bytes();
    s[512 - key.bytes..].to_vec()
}

fn ours(key: &Private) -> PublicKey {
    parse_key(&key.public).expect("a valid key")
}

fn ring_sign(pkcs8: &[u8], padding: &'static dyn RsaEncoding, message: &[u8]) -> Vec<u8> {
    let pair = RsaKeyPair::from_pkcs8(pkcs8).unwrap();
    let mut signature = vec![0; pair.public().modulus_len()];
    pair.sign(padding, &SystemRandom::new(), message, &mut signature)
        .unwrap();
    signature
}

fn pkcs1_padding(hash: Hash) -> &'static dyn RsaEncoding {
    match hash {
        Hash::Sha256 => &signature::RSA_PKCS1_SHA256,
        Hash::Sha384 => &signature::RSA_PKCS1_SHA384,
        Hash::Sha512 => &signature::RSA_PKCS1_SHA512,
    }
}

fn pss_padding(hash: Hash) -> &'static dyn RsaEncoding {
    match hash {
        Hash::Sha256 => &signature::RSA_PSS_SHA256,
        Hash::Sha384 => &signature::RSA_PSS_SHA384,
        Hash::Sha512 => &signature::RSA_PSS_SHA512,
    }
}

#[test]
fn both_paddings_verify_with_every_key_and_hash() {
    for (index, pkcs8) in KEYS.iter().enumerate() {
        let key = ours(&private(pkcs8));
        assert_eq!(key.bits(), [2048, 3072, 4096][index]);
        for hash in HASHES {
            for message in [&b""[..], b"a message", &[0x5a; 1000]] {
                let pkcs1 = ring_sign(pkcs8, pkcs1_padding(hash), message);
                assert!(
                    verify_pkcs1(
                        &key,
                        hash,
                        &Signed {
                            message,
                            signature: &pkcs1
                        }
                    ),
                    "{index} {hash:?}"
                );
                let pss = ring_sign(pkcs8, pss_padding(hash), message);
                assert!(
                    verify_pss(
                        &key,
                        hash,
                        &Signed {
                            message,
                            signature: &pss
                        }
                    ),
                    "{index} {hash:?}"
                );
                // Each padding is refused as the other.
                assert!(!verify_pss(
                    &key,
                    hash,
                    &Signed {
                        message,
                        signature: &pkcs1
                    }
                ));
                assert!(!verify_pkcs1(
                    &key,
                    hash,
                    &Signed {
                        message,
                        signature: &pss
                    }
                ));
            }
        }
    }
}

#[test]
fn any_change_is_refused() {
    let raw = private(KEYS[0]);
    let key = ours(&raw);
    let message = b"the handshake";
    for hash in HASHES {
        let other = HASHES.iter().find(|&&h| h != hash).copied().unwrap();
        for (padding, signature) in [
            ("pkcs1", ring_sign(KEYS[0], pkcs1_padding(hash), message)),
            ("pss", ring_sign(KEYS[0], pss_padding(hash), message)),
        ] {
            let verify = |hash: Hash, message: &[u8], signature: &[u8]| match padding {
                "pkcs1" => verify_pkcs1(&key, hash, &Signed { message, signature }),
                _ => verify_pss(&key, hash, &Signed { message, signature }),
            };
            assert!(verify(hash, message, &signature));
            assert!(!verify(hash, b"the handshake!", &signature), "{padding}");
            assert!(!verify(other, message, &signature), "{padding}");
            for at in (0..signature.len()).step_by(7) {
                let mut damaged = signature.clone();
                damaged[at] ^= 0x10;
                assert!(!verify(hash, message, &damaged), "{padding} at {at}");
            }
            // A byte more or less, and values at or above the modulus.
            assert!(!verify(hash, message, &signature[1..]));
            let mut longer = vec![0];
            longer.extend_from_slice(&signature);
            assert!(!verify(hash, message, &longer));
            assert!(!verify(hash, message, &raw.n));
            let mut above = raw.n.clone();
            *above.last_mut().unwrap() = 0xff;
            assert!(!verify(hash, message, &above));
            assert!(!verify(hash, message, &vec![0xff; signature.len()]));
        }
    }
}

/// A PSS encoding built by hand (RFC 8017 §9.1.1) from `db` before the
/// mask; a case breaks the `trailer` or the `top_bit` above emBits.
struct PssEncoding<'a> {
    bits: usize,
    hash: Hash,
    db: &'a [u8],
    h: &'a [u8],
    trailer: u8,
    top_bit: bool,
}

impl PssEncoding<'_> {
    fn encode(&self) -> Vec<u8> {
        let em_len = (self.bits - 1).div_ceil(8);
        let mut masked = vec![0u8; self.db.len()];
        mgf1(self.hash, self.h, &mut masked);
        for (byte, plain) in masked.iter_mut().zip(self.db) {
            *byte ^= plain;
        }
        let unused = 8 * em_len - (self.bits - 1);
        masked[0] &= 0xff >> unused;
        if self.top_bit {
            masked[0] |= 0x80;
        }

        let mut em = masked;
        em.extend_from_slice(self.h);
        em.push(self.trailer);
        assert_eq!(em.len(), em_len);

        em
    }
}

/// What a PSS signature is over: the message and the salt.
struct Salted<'a> {
    message: &'a [u8],
    salt: &'a [u8],
}

/// A valid PSS signature on `salted.message` with a salt of `salted.salt`,
/// built by hand.
fn pss_by_hand(raw: &Private, hash: Hash, salted: &Salted<'_>) -> Vec<u8> {
    let Salted { message, salt } = *salted;
    let bits = ours(raw).bits();
    let em_len = (bits - 1).div_ceil(8);
    let h = digest(hash, &[&[0u8; 8], &digest(hash, &[message]), salt]);
    let mut db = vec![0u8; em_len - hash.digest_len() - salt.len() - 2];
    db.push(0x01);
    db.extend_from_slice(salt);
    let encoding = PssEncoding {
        bits,
        hash,
        db: &db,
        h: &h,
        trailer: 0xbc,
        top_bit: false,
    };

    raw_sign(raw, &encoding.encode())
}

#[test]
fn pss_takes_only_a_salt_as_long_as_the_hash() {
    let raw = private(KEYS[1]);
    let key = ours(&raw);
    for hash in HASHES {
        let good = pss_by_hand(
            &raw,
            hash,
            &Salted {
                message: b"m",
                salt: &vec![0x33; hash.digest_len()],
            },
        );
        assert!(
            verify_pss(
                &key,
                hash,
                &Signed {
                    message: b"m",
                    signature: &good
                }
            ),
            "{hash:?}"
        );
        for salt in [0, 20, hash.digest_len() - 1, hash.digest_len() + 1, 64] {
            if salt == hash.digest_len() {
                continue;
            }
            let signature = pss_by_hand(
                &raw,
                hash,
                &Salted {
                    message: b"m",
                    salt: &vec![0x33; salt],
                },
            );
            assert!(
                !verify_pss(
                    &key,
                    hash,
                    &Signed {
                        message: b"m",
                        signature: &signature
                    }
                ),
                "{hash:?} {salt}"
            );
        }
    }
}

#[test]
fn malformed_pkcs1_encodings_are_refused() {
    let raw = private(KEYS[0]);
    let key = ours(&raw);
    let k = raw.bytes;
    let digest = digest(Hash::Sha256, &[b"m"]);
    let good = |ps: usize| {
        let mut em = vec![0x00, 0x01];
        em.extend(std::iter::repeat_n(0xff, ps));
        em.push(0);
        em.extend_from_slice(&digest_info(Hash::Sha256));
        em.extend_from_slice(&digest);
        em
    };
    let ps = k - 3 - 19 - 32;
    assert!(verify_pkcs1(
        &key,
        Hash::Sha256,
        &Signed {
            message: b"m",
            signature: &raw_sign(&raw, &good(ps))
        }
    ));
    let mut cases: Vec<(&str, Vec<u8>)> = Vec::new();
    let mut e = good(ps);
    e[1] = 0x02;
    cases.push(("block type 2", e));
    let mut e = good(ps);
    e[10] = 0xfe;
    cases.push(("a padding byte not 0xff", e));
    let mut e = good(ps);
    e[2 + ps] = 0x01;
    cases.push(("no zero separator", e));
    // The DigestInfo without its NULL parameters (a lenient form).
    let mut e = vec![0x00, 0x01];
    e.extend(std::iter::repeat_n(0xff, ps + 2));
    e.push(0);
    e.extend_from_slice(&[
        0x30, 0x2f, 0x30, 0x0b, 0x06, 0x09, 0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x02, 0x01,
        0x04, 0x20,
    ]);
    e.extend_from_slice(&digest);
    cases.push(("DigestInfo without NULL", e));
    // Garbage after the digest, with the padding shortened to make room.
    let mut e = good(ps - 4);
    e.extend_from_slice(&[0, 0, 0, 0]);
    cases.push(("bytes after the digest", e));
    for (what, encoded) in cases {
        assert_eq!(encoded.len(), k, "{what}");
        assert!(
            !verify_pkcs1(
                &key,
                Hash::Sha256,
                &Signed {
                    message: b"m",
                    signature: &raw_sign(&raw, &encoded)
                }
            ),
            "{what}"
        );
    }
}

#[test]
fn malformed_pss_encodings_are_refused() {
    let raw = private(KEYS[0]);
    let key = ours(&raw);
    let hash = Hash::Sha256;
    let bits = key.bits();
    let em_len = (bits - 1).div_ceil(8);
    let salt = [0x5au8; 32];
    let m_hash = digest(hash, &[b"m"]);
    let h_of = |salt: &[u8]| digest(hash, &[&[0u8; 8], &m_hash, salt]);
    let db_len = em_len - 32 - 1;
    let db = |ps_byte: Option<(usize, u8)>, separator: u8, salt: &[u8]| {
        let mut db = vec![0u8; db_len - salt.len() - 1];
        if let Some((at, value)) = ps_byte {
            db[at] = value;
        }
        db.push(separator);
        db.extend_from_slice(salt);
        db
    };
    let sign = |em: &[u8]| {
        let mut full = vec![0u8; raw.bytes - em.len()];
        full.extend_from_slice(em);
        raw_sign(&raw, &full)
    };
    let encode = |db: Vec<u8>, h: Vec<u8>, trailer: u8, top_bit: bool| {
        PssEncoding {
            bits,
            hash,
            db: &db,
            h: &h,
            trailer,
            top_bit,
        }
        .encode()
    };
    let good = encode(db(None, 0x01, &salt), h_of(&salt), 0xbc, false);
    assert!(
        verify_pss(
            &key,
            hash,
            &Signed {
                message: b"m",
                signature: &sign(&good)
            }
        ),
        "the hand-built one"
    );
    let short_salt = [0x5au8; 20];
    for (what, em) in [
        (
            "a non-zero padding byte",
            encode(db(Some((3, 0x01)), 0x01, &salt), h_of(&salt), 0xbc, false),
        ),
        (
            "no 0x01 separator",
            encode(db(None, 0x02, &salt), h_of(&salt), 0xbc, false),
        ),
        (
            "a wrong trailer",
            encode(db(None, 0x01, &salt), h_of(&salt), 0xbb, false),
        ),
        (
            "a bit set above emBits",
            encode(db(None, 0x01, &salt), h_of(&salt), 0xbc, true),
        ),
        (
            "a shorter salt",
            encode(db(None, 0x01, &short_salt), h_of(&short_salt), 0xbc, false),
        ),
    ] {
        assert!(
            !verify_pss(
                &key,
                hash,
                &Signed {
                    message: b"m",
                    signature: &sign(&em)
                }
            ),
            "{what}"
        );
    }
}

/// `s + n` reduces to a valid signature; it must be refused as not below
/// the modulus (RFC 8017 §5.2.2), never reduced.
#[test]
fn a_signature_plus_the_modulus_is_refused() {
    let raw = private(KEYS[0]);
    let key = ours(&raw);
    let mut tried = 0;
    for round in 0u32.. {
        let message = round.to_be_bytes();
        let signature = ring_sign(KEYS[0], pkcs1_padding(Hash::Sha256), &message);
        let (lifted, carry) = padded(&signature).adc(&padded(&raw.n), crypto_bigint::Limb::ZERO);
        let lifted = lifted.to_be_bytes();
        if carry.0 != 0 || lifted[..512 - raw.bytes].iter().any(|&byte| byte != 0) {
            continue;
        }
        let lifted = &lifted[512 - raw.bytes..];
        assert!(verify_pkcs1(
            &key,
            Hash::Sha256,
            &Signed {
                message: &message,
                signature: &signature
            }
        ));
        assert!(
            !verify_pkcs1(
                &key,
                Hash::Sha256,
                &Signed {
                    message: &message,
                    signature: lifted
                }
            ),
            "round {round}"
        );
        tried += 1;
        if tried == 3 {
            break;
        }
    }
}

#[test]
fn keys_are_strict_der_within_bounds() {
    let raw = private(KEYS[0]);
    let der = raw.public.clone();
    assert!(parse_key(&der).is_some());
    let encode = |n: &[u8], e: &[u8]| {
        let integer = |value: &[u8]| {
            let mut out = vec![0x02];
            push_length(&mut out, value.len());
            out.extend_from_slice(value);
            out
        };
        let mut body = integer(n);
        body.extend(integer(e));
        let mut out = vec![0x30];
        push_length(&mut out, body.len());
        out.extend(body);
        out
    };
    let n = {
        let mut n = vec![0];
        n.extend(&raw.n);
        n
    };
    let e = [0x01, 0x00, 0x01];
    assert_eq!(encode(&n, &e), der, "the encoder matches");
    let mut trailing = der.clone();
    trailing.push(0);
    let mut negative = n.clone();
    negative.remove(0);
    let mut padded_n = n.clone();
    padded_n.insert(0, 0);
    let mut even = n.clone();
    *even.last_mut().unwrap() &= 0xfe;
    let small = {
        let mut small = vec![0];
        small.extend(&n[1..129]);
        *small.last_mut().unwrap() |= 1;
        small
    };
    let large = {
        let mut large = vec![0, 0xc0];
        large.extend(vec![0x11; 512]);
        large
    };
    for (what, bad) in [
        ("trailing bytes", trailing),
        ("a negative modulus", encode(&negative, &e)),
        ("a non-minimal modulus", encode(&padded_n, &e)),
        ("an even modulus", encode(&even, &e)),
        ("1,024 bits", encode(&small, &e)),
        ("over 4,096 bits", encode(&large, &e)),
        ("exponent 1", encode(&n, &[1])),
        ("an even exponent", encode(&n, &[0x01, 0x00, 0x00])),
        ("a 5-byte exponent", encode(&n, &[0x01, 0, 0, 0, 1])),
        (
            "a non-minimal exponent",
            encode(&n, &[0x00, 0x01, 0x00, 0x01]),
        ),
        ("empty", vec![]),
        ("a wrong tag", {
            let mut d = der.clone();
            d[0] = 0x31;
            d
        }),
    ] {
        assert!(parse_key(&bad).is_none(), "{what}");
    }
    // Truncated anywhere: never a key, never a panic.
    for cut in 0..der.len() {
        assert!(parse_key(&der[..cut]).is_none(), "cut at {cut}");
    }
    // Exponent 3 and a 4,096-bit key are taken.
    assert!(parse_key(&encode(&n, &[3])).is_some());
    assert_eq!(ours(&private(KEYS[2])).bits(), 4096);
}

/// A modulus of 8n + 1 bits puts PSS's encoding one byte short of the
/// modulus (RFC 8017 §9.1.2 step 2's I2OSP to emLen).
#[test]
fn pss_with_a_modulus_of_8n_plus_1_bits() {
    let raw = private(KEY_2049);
    let key = ours(&raw);
    assert_eq!((key.bits(), key.bytes()), (2049, 257));
    for hash in HASHES {
        let salt = vec![0x42; hash.digest_len()];
        let signature = pss_by_hand(
            &raw,
            hash,
            &Salted {
                message: b"odd",
                salt: &salt,
            },
        );
        assert!(
            verify_pss(
                &key,
                hash,
                &Signed {
                    message: b"odd",
                    signature: &signature
                }
            ),
            "{hash:?}"
        );
        assert!(!verify_pss(
            &key,
            hash,
            &Signed {
                message: b"even",
                signature: &signature
            }
        ));
    }
}
