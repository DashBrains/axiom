//! RSA signature verification (M27, ADR 0031): PKCS#1 v1.5 and PSS (RFC
//! 8017 §8.2.2, §9.1.2, §9.2), for keys of 2,048 to 4,096 bits, on
//! `crypto-bigint`'s modular arithmetic. Every value here is public (a
//! key, a message, a signature), so nothing needs constant time.
//!
//! - **Keys** are `RSAPublicKey` (RFC 8017 A.1.1) in strict DER: minimal
//!   lengths and integers, a positive modulus of 2,048 to 4,096 bits, and
//!   an odd exponent from 3 to 2^32 - 1.
//! - **Signatures** are exactly as long as the modulus, and below it.
//! - **PKCS#1 v1.5** builds the one valid encoding and compares it whole:
//!   nothing in it is parsed.
//! - **PSS** follows RFC 8017 §9.1.2, with MGF1 over the same hash and a
//!   salt as long as the hash (RFC 8446 §4.2.3; what `rustls-webpki`'s
//!   PSS algorithm identifiers name).

use crypto_bigint::modular::runtime_mod::{DynResidue, DynResidueParams};
use crypto_bigint::{Encoding, U4096};
use sha2::{Digest, Sha256, Sha384, Sha512};

/// The largest modulus, in bytes.
const MAX_BYTES: usize = 512;
const MIN_BITS: usize = 2048;
const MAX_BITS: usize = 4096;

/// The hash a signature is over.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Hash {
    Sha256,
    Sha384,
    Sha512,
}

impl Hash {
    /// The digest's length in bytes.
    pub fn digest_len(self) -> usize {
        match self {
            Self::Sha256 => 32,
            Self::Sha384 => 48,
            Self::Sha512 => 64,
        }
    }

    /// The DER `DigestInfo` before the digest (RFC 8017 §9.2, note 1).
    fn digest_info(self) -> &'static [u8] {
        match self {
            Self::Sha256 => &[
                0x30, 0x31, 0x30, 0x0d, 0x06, 0x09, 0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x02,
                0x01, 0x05, 0x00, 0x04, 0x20,
            ],
            Self::Sha384 => &[
                0x30, 0x41, 0x30, 0x0d, 0x06, 0x09, 0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x02,
                0x02, 0x05, 0x00, 0x04, 0x30,
            ],
            Self::Sha512 => &[
                0x30, 0x51, 0x30, 0x0d, 0x06, 0x09, 0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x02,
                0x03, 0x05, 0x00, 0x04, 0x40,
            ],
        }
    }

    /// The hash of `parts`, one after another, in `out`'s first
    /// [`Hash::digest_len`] bytes.
    pub(crate) fn digest<'o>(self, parts: &[&[u8]], out: &'o mut [u8; 64]) -> &'o [u8] {
        fn run<D: Digest>(parts: &[&[u8]], out: &mut [u8]) {
            let mut hasher = D::new();
            for part in parts {
                hasher.update(part);
            }
            out.copy_from_slice(&hasher.finalize());
        }
        let out = &mut out[..self.digest_len()];
        match self {
            Self::Sha256 => run::<Sha256>(parts, out),
            Self::Sha384 => run::<Sha384>(parts, out),
            Self::Sha512 => run::<Sha512>(parts, out),
        }
        out
    }
}

/// A checked public key.
pub struct PublicKey {
    modulus: U4096,
    exponent: u32,
    /// The modulus's length in bytes (`k` in RFC 8017) and in bits.
    bytes: usize,
    bits: usize,
}

impl PublicKey {
    /// The modulus's length in bits.
    pub fn bits(&self) -> usize {
        self.bits
    }

    /// The modulus's length in bytes, which every signature has.
    pub fn bytes(&self) -> usize {
        self.bytes
    }
}

/// One DER element with `tag`: its contents and what follows. Lengths
/// must be minimal and at most 65,535.
fn element(input: &[u8], tag: u8) -> Option<(&[u8], &[u8])> {
    let (&found, rest) = input.split_first()?;
    let (&first, rest) = rest.split_first()?;
    if found != tag {
        return None;
    }
    let (length, rest) = match first {
        0..=0x7f => (usize::from(first), rest),
        0x81 => {
            let (&length, rest) = rest.split_first()?;
            (length >= 0x80).then_some((usize::from(length), rest))?
        }
        0x82 => {
            let (bytes, rest) = rest.split_first_chunk::<2>()?;
            let length = usize::from(u16::from_be_bytes(*bytes));
            (length >= 0x100).then_some((length, rest))?
        }
        _ => return None,
    };
    rest.split_at_checked(length)
}

/// A positive DER INTEGER's magnitude, without its sign byte.
fn positive(contents: &[u8]) -> Option<&[u8]> {
    match contents {
        [] => None,
        [first, ..] if first & 0x80 != 0 => None,
        [0, next, rest @ ..] if next & 0x80 != 0 => Some(&contents[1..2 + rest.len()]),
        [0, _, ..] => None,
        _ => Some(contents),
    }
}

/// Parses `RSAPublicKey` (the subjectPublicKey of an `rsaEncryption`
/// key).
pub fn parse_key(der: &[u8]) -> Option<PublicKey> {
    let (sequence, rest) = element(der, 0x30)?;
    if !rest.is_empty() {
        return None;
    }
    let (modulus, rest) = element(sequence, 0x02)?;
    let (exponent, rest) = element(rest, 0x02)?;
    if !rest.is_empty() {
        return None;
    }
    let modulus = positive(modulus)?;
    let exponent = positive(exponent)?;
    let &top = modulus.first()?;
    let bits = modulus.len() * 8 - top.leading_zeros() as usize;
    if !(MIN_BITS..=MAX_BITS).contains(&bits) || modulus.last()? & 1 == 0 {
        return None;
    }
    if exponent.len() > 4 {
        return None;
    }
    let mut word = [0u8; 4];
    word[4 - exponent.len()..].copy_from_slice(exponent);
    let exponent = u32::from_be_bytes(word);
    if exponent < 3 || exponent & 1 == 0 {
        return None;
    }
    let mut padded = [0u8; MAX_BYTES];
    padded[MAX_BYTES - modulus.len()..].copy_from_slice(modulus);
    Some(PublicKey {
        modulus: U4096::from_be_slice(&padded),
        exponent,
        bytes: modulus.len(),
        bits,
    })
}

/// `signature^e mod n` (RFC 8017 RSAVP1), big-endian in the last
/// `key.bytes` bytes; `None` if the signature is not exactly as long as
/// the modulus, or not below it.
fn open(key: &PublicKey, signature: &[u8]) -> Option<[u8; MAX_BYTES]> {
    if signature.len() != key.bytes {
        return None;
    }
    let mut padded = [0u8; MAX_BYTES];
    padded[MAX_BYTES - signature.len()..].copy_from_slice(signature);
    let value = U4096::from_be_slice(&padded);
    if value >= key.modulus {
        return None;
    }
    // `parse_key` took only odd moduli, the one thing `new` asserts.
    let params = DynResidueParams::new(&key.modulus);
    let base = DynResidue::new(&value, params);
    // Left to right, square and multiply: the exponent is public.
    let mut result = base;
    let bits = 32 - key.exponent.leading_zeros();
    for bit in (0..bits - 1).rev() {
        result = result.square();
        if key.exponent >> bit & 1 == 1 {
            result = result.mul(&base);
        }
    }
    Some(result.retrieve().to_be_bytes())
}

/// RSASSA-PKCS1-v1_5 verification (RFC 8017 §8.2.2).
pub fn verify_pkcs1(key: &PublicKey, hash: Hash, message: &[u8], signature: &[u8]) -> bool {
    let Some(opened) = open(key, signature) else {
        return false;
    };
    let encoded = &opened[MAX_BYTES - key.bytes..];
    let prefix = hash.digest_info();
    let t_len = prefix.len() + hash.digest_len();
    // EM = 0x00 0x01 PS(0xff, at least 8) 0x00 T
    let Some(ps_len) = key.bytes.checked_sub(t_len + 3).filter(|&n| n >= 8) else {
        return false;
    };
    let mut digest = [0u8; 64];
    let digest = hash.digest(&[message], &mut digest);
    let (head, t) = encoded.split_at(key.bytes - t_len);
    let (info, value) = t.split_at(prefix.len());
    head[..2] == [0x00, 0x01]
        && head[2..2 + ps_len].iter().all(|&byte| byte == 0xff)
        && head[2 + ps_len] == 0x00
        && info == prefix
        && value == digest
}

/// MGF1 over `hash` (RFC 8017 B.2.1): fills `out`.
fn mgf1(hash: Hash, seed: &[u8], out: &mut [u8]) {
    let mut block = [0u8; 64];
    for (counter, chunk) in out.chunks_mut(hash.digest_len()).enumerate() {
        let counter = (counter as u32).to_be_bytes();
        let mask = hash.digest(&[seed, &counter], &mut block);
        chunk.copy_from_slice(&mask[..chunk.len()]);
    }
}

/// RSASSA-PSS verification (RFC 8017 §9.1.2), the salt as long as the
/// hash, MGF1 over the same hash.
pub fn verify_pss(key: &PublicKey, hash: Hash, message: &[u8], signature: &[u8]) -> bool {
    let Some(opened) = open(key, signature) else {
        return false;
    };
    let em_bits = key.bits - 1;
    let em_len = em_bits.div_ceil(8);
    // I2OSP(m, emLen): the k-byte value's extra leading byte (when the
    // modulus has 8n + 1 bits) must be zero.
    let start = MAX_BYTES - em_len;
    if key.bytes > em_len && opened[MAX_BYTES - key.bytes] != 0 {
        return false;
    }
    let encoded = &opened[start..];
    let (h_len, s_len) = (hash.digest_len(), hash.digest_len());
    if em_len < h_len + s_len + 2 || encoded[em_len - 1] != 0xbc {
        return false;
    }
    let db_len = em_len - h_len - 1;
    let (masked, rest) = encoded.split_at(db_len);
    let h = &rest[..h_len];
    // The bits above emBits are zero.
    let unused = 8 * em_len - em_bits;
    let top = 0xffu8.checked_shl(8 - unused as u32).unwrap_or(0);
    if masked[0] & top != 0 {
        return false;
    }
    let mut db = [0u8; MAX_BYTES];
    let db = &mut db[..db_len];
    mgf1(hash, h, db);
    for (byte, mask) in db.iter_mut().zip(masked) {
        *byte ^= mask;
    }
    db[0] &= !top;
    let ps_len = em_len - h_len - s_len - 2;
    if db[..ps_len].iter().any(|&byte| byte != 0) || db[ps_len] != 0x01 {
        return false;
    }
    let salt = &db[db_len - s_len..];
    let mut m_hash = [0u8; 64];
    let m_hash = hash.digest(&[message], &mut m_hash);
    let mut expected = [0u8; 64];
    let expected = hash.digest(&[&[0u8; 8], m_hash, salt], &mut expected);
    h == expected
}
