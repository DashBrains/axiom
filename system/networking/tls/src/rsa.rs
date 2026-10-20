//! RSA signature verification: PKCS#1 v1.5 and PSS (RFC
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

    /// The hash of `parts`, one after another.
    pub(crate) fn digest(self, parts: &[&[u8]]) -> Output {
        match self {
            Self::Sha256 => Output::of::<Sha256>(parts),
            Self::Sha384 => Output::of::<Sha384>(parts),
            Self::Sha512 => Output::of::<Sha512>(parts),
        }
    }
}

/// A digest of at most 64 bytes.
pub(crate) struct Output {
    bytes: [u8; 64],
    len: usize,
}

impl Output {
    fn of<D: Digest>(parts: &[&[u8]]) -> Self {
        let mut hasher = D::new();
        for part in parts {
            hasher.update(part);
        }

        let digest = hasher.finalize();
        let mut bytes = [0u8; 64];
        for (slot, &byte) in bytes.iter_mut().zip(digest.iter()) {
            *slot = byte;
        }
        Self {
            bytes,
            len: digest.len(),
        }
    }

    pub(crate) fn as_slice(&self) -> &[u8] {
        self.bytes.get(..self.len).unwrap_or(&[])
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
        [0, next, ..] if next & 0x80 != 0 => contents.get(1..),
        [0, _, ..] => None,
        _ => Some(contents),
    }
}

/// `bytes` right-aligned in a zeroed buffer; `None` if it does not fit.
fn right_aligned(bytes: &[u8]) -> Option<[u8; MAX_BYTES]> {
    let start = MAX_BYTES.checked_sub(bytes.len())?;
    let mut padded = [0u8; MAX_BYTES];
    padded.get_mut(start..)?.copy_from_slice(bytes);
    Some(padded)
}

/// The last `count` bytes of a buffer from [`right_aligned`] or [`open`].
fn last(buffer: &[u8; MAX_BYTES], count: usize) -> Option<&[u8]> {
    let (_, tail) = buffer.split_at_checked(MAX_BYTES.checked_sub(count)?)?;
    Some(tail)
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
    let unused_bits = usize::try_from(top.leading_zeros()).ok()?;
    let bits = (modulus.len() * 8).checked_sub(unused_bits)?;
    if !(MIN_BITS..=MAX_BITS).contains(&bits) || modulus.last()? & 1 == 0 {
        return None;
    }
    if exponent.len() > 4 {
        return None;
    }
    let exponent = exponent
        .iter()
        .fold(0u32, |value, &byte| value << 8 | u32::from(byte));
    if exponent < 3 || exponent & 1 == 0 {
        return None;
    }
    Some(PublicKey {
        modulus: U4096::from_be_slice(&right_aligned(modulus)?),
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
    let value = U4096::from_be_slice(&right_aligned(signature)?);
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

/// A signature to check: the message it is over, and the signature.
#[derive(Clone, Copy, Debug)]
pub struct Signed<'a> {
    pub message: &'a [u8],
    pub signature: &'a [u8],
}

/// RSASSA-PKCS1-v1_5 verification (RFC 8017 §8.2.2).
pub fn verify_pkcs1(key: &PublicKey, hash: Hash, signed: &Signed<'_>) -> bool {
    let Some(opened) = open(key, signed.signature) else {
        return false;
    };
    let Some(encoded) = last(&opened, key.bytes) else {
        return false;
    };
    let prefix = hash.digest_info();
    let t_len = prefix.len() + hash.digest_len();
    // EM = 0x00 0x01 PS(0xff, at least 8) 0x00 T
    let Some(ps_len) = key.bytes.checked_sub(t_len + 3).filter(|&n| n >= 8) else {
        return false;
    };
    let digest = hash.digest(&[signed.message]);

    let Some((head, t)) = encoded.split_at_checked(key.bytes - t_len) else {
        return false;
    };
    let Some((info, value)) = t.split_at_checked(prefix.len()) else {
        return false;
    };
    let Some(after_marker) = head.strip_prefix(&[0x00, 0x01]) else {
        return false;
    };
    let Some((padding, [0x00])) = after_marker.split_at_checked(ps_len) else {
        return false;
    };
    padding.iter().all(|&byte| byte == 0xff) && info == prefix && value == digest.as_slice()
}

/// MGF1 over `hash` (RFC 8017 B.2.1): fills `out`.
fn mgf1(hash: Hash, seed: &[u8], out: &mut [u8]) {
    for (counter, chunk) in (0u32..).zip(out.chunks_mut(hash.digest_len())) {
        let mask = hash.digest(&[seed, &counter.to_be_bytes()]);
        for (slot, &byte) in chunk.iter_mut().zip(mask.as_slice()) {
            *slot = byte;
        }
    }
}

/// RSASSA-PSS verification (RFC 8017 §9.1.2), the salt as long as the
/// hash, MGF1 over the same hash.
pub fn verify_pss(key: &PublicKey, hash: Hash, signed: &Signed<'_>) -> bool {
    let Some(opened) = open(key, signed.signature) else {
        return false;
    };
    let em_bits = key.bits - 1;
    let em_len = em_bits.div_ceil(8);
    // I2OSP(m, emLen): the k-byte value's extra leading byte (when the
    // modulus has 8n + 1 bits) must be zero.
    let Some(&leading) = last(&opened, key.bytes).and_then(<[u8]>::first) else {
        return false;
    };
    if key.bytes > em_len && leading != 0 {
        return false;
    }
    let Some(encoded) = last(&opened, em_len) else {
        return false;
    };
    let (h_len, s_len) = (hash.digest_len(), hash.digest_len());
    if em_len < h_len + s_len + 2 || encoded.last() != Some(&0xbc) {
        return false;
    }
    let db_len = em_len - h_len - 1;
    let Some((masked, rest)) = encoded.split_at_checked(db_len) else {
        return false;
    };
    let Some((h, _)) = rest.split_at_checked(h_len) else {
        return false;
    };
    // The bits above emBits are zero.
    let unused = 8 * em_len - em_bits;
    let Ok(shift) = u32::try_from(8 - unused) else {
        return false;
    };
    let top = 0xffu8.checked_shl(shift).unwrap_or(0);
    if masked.first().is_none_or(|&first| first & top != 0) {
        return false;
    }
    let mut buffer = [0u8; MAX_BYTES];
    let Some((db, _)) = buffer.split_at_mut_checked(db_len) else {
        return false;
    };
    mgf1(hash, h, db);
    for (byte, mask) in db.iter_mut().zip(masked) {
        *byte ^= mask;
    }
    if let Some(first) = db.first_mut() {
        *first &= !top;
    }
    // DB = PS (zeros) 0x01 salt
    let ps_len = em_len - h_len - s_len - 2;
    let Some((padding, [0x01, salt @ ..])) = db.split_at_checked(ps_len) else {
        return false;
    };
    if padding.iter().any(|&byte| byte != 0) {
        return false;
    }
    let m_hash = hash.digest(&[signed.message]);
    let expected = hash.digest(&[&[0u8; 8], m_hash.as_slice(), salt]);
    h == expected.as_slice()
}
