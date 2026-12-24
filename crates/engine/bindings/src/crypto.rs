//! Web Crypto (requirement API-014): the native half of `crypto` and
//! `crypto.subtle`.
//!
//! The script-facing API (`Crypto`, `SubtleCrypto`, `CryptoKey`, algorithm
//! normalization, key formats, promises) is written in JavaScript
//! ([`CRYPTO_PRELUDE`]); it calls the byte-level operations here through a
//! small object of native functions. Primitives come from `ring` (already
//! used by rustls: SHA, HMAC, PBKDF2, HKDF and the OS CSPRNG) and the
//! RustCrypto `aes` block cipher, on which the CBC, CTR, GCM and KW modes
//! are built here: `ring`'s and RustCrypto's AES-GCM lack 192-bit keys
//! (ring), IVs of any length and 32/64-bit tags, and no vetted CTR mode
//! wraps a counter of any bit length, all of which Web Crypto requires.
//! GHASH is the RustCrypto `ghash` crate (constant time, carry-less
//! multiplication instructions when available). The
//! asymmetric algorithms are in [`asym`] (RustCrypto `rsa`, `p256`/`p384`/
//! `p521`, `ed25519-dalek`, `x25519-dalek`).
//!
//! Supported (W3C Web Cryptography API):
//!
//! | Algorithm | Operations |
//! |---|---|
//! | SHA-1, SHA-256, SHA-384, SHA-512 | `digest` |
//! | HMAC | `sign`, `verify`, `generateKey`, `importKey`/`exportKey` (raw, jwk) |
//! | AES-GCM, AES-CBC, AES-CTR (128/192/256-bit keys) | `encrypt`, `decrypt`, `wrapKey`, `unwrapKey`, keys (raw, jwk) |
//! | AES-KW | `wrapKey`, `unwrapKey`, keys (raw, jwk) |
//! | PBKDF2, HKDF | `deriveBits`, `deriveKey`, `importKey` (raw) |
//! | RSASSA-PKCS1-v1_5, RSA-PSS | `sign`, `verify`, `generateKey`, keys (spki, pkcs8, jwk) |
//! | RSA-OAEP | `encrypt`, `decrypt`, `wrapKey`, `unwrapKey`, `generateKey`, keys (spki, pkcs8, jwk) |
//! | ECDSA (P-256, P-384, P-521) | `sign`, `verify`, `generateKey`, keys (raw, spki, pkcs8, jwk) |
//! | ECDH (P-256, P-384, P-521), X25519 | `deriveBits`, `deriveKey`, `generateKey`, keys (raw, spki, pkcs8, jwk) |
//! | Ed25519 | `sign`, `verify`, `generateKey`, keys (raw, spki, pkcs8, jwk) |
//!
//! `crypto.getRandomValues` and `crypto.randomUUID` are available in every
//! context; `crypto.subtle` (and `CryptoKey`) only in secure contexts
//! (`https:`, `file:`, `localhost`).

use std::num::NonZeroU32;

use aes::cipher::{Array, BlockCipherDecrypt, BlockCipherEncrypt, KeyInit};
use oxide_js::vm::object::{ArrayBufferData, ObjectKind};
use oxide_js::vm::{CallCtx, JsResult, PropertyKey, Value, Vm};
use ring::rand::SecureRandom;

pub mod asym;

/// The script-facing implementation, in JavaScript.
pub const CRYPTO_PRELUDE: &str = include_str!("crypto.js");

/// Longest PBKDF2 output (bytes): bounds the memory and time a page can
/// make the renderer spend in one call.
pub const MAX_DERIVED_BYTES: u32 = 1 << 20;

/// Largest `getRandomValues` request (bytes).
pub const MAX_RANDOM_BYTES: usize = 65536;

/// A hash function of the supported set.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Hash {
    /// SHA-1 (legacy; allowed by Web Crypto for HMAC, PBKDF2, HKDF, digest).
    Sha1,
    /// SHA-256.
    Sha256,
    /// SHA-384.
    Sha384,
    /// SHA-512.
    Sha512,
}

impl Hash {
    /// Parses a normalized algorithm name (`SHA-256`, case-insensitive).
    pub fn from_name(name: &str) -> Option<Hash> {
        match name.to_ascii_uppercase().as_str() {
            "SHA-1" => Some(Hash::Sha1),
            "SHA-256" => Some(Hash::Sha256),
            "SHA-384" => Some(Hash::Sha384),
            "SHA-512" => Some(Hash::Sha512),
            _ => None,
        }
    }

    fn digest_alg(self) -> &'static ring::digest::Algorithm {
        match self {
            Hash::Sha1 => &ring::digest::SHA1_FOR_LEGACY_USE_ONLY,
            Hash::Sha256 => &ring::digest::SHA256,
            Hash::Sha384 => &ring::digest::SHA384,
            Hash::Sha512 => &ring::digest::SHA512,
        }
    }

    fn hmac_alg(self) -> ring::hmac::Algorithm {
        match self {
            Hash::Sha1 => ring::hmac::HMAC_SHA1_FOR_LEGACY_USE_ONLY,
            Hash::Sha256 => ring::hmac::HMAC_SHA256,
            Hash::Sha384 => ring::hmac::HMAC_SHA384,
            Hash::Sha512 => ring::hmac::HMAC_SHA512,
        }
    }

    fn pbkdf2_alg(self) -> ring::pbkdf2::Algorithm {
        match self {
            Hash::Sha1 => ring::pbkdf2::PBKDF2_HMAC_SHA1,
            Hash::Sha256 => ring::pbkdf2::PBKDF2_HMAC_SHA256,
            Hash::Sha384 => ring::pbkdf2::PBKDF2_HMAC_SHA384,
            Hash::Sha512 => ring::pbkdf2::PBKDF2_HMAC_SHA512,
        }
    }

    fn hkdf_alg(self) -> ring::hkdf::Algorithm {
        match self {
            Hash::Sha1 => ring::hkdf::HKDF_SHA1_FOR_LEGACY_USE_ONLY,
            Hash::Sha256 => ring::hkdf::HKDF_SHA256,
            Hash::Sha384 => ring::hkdf::HKDF_SHA384,
            Hash::Sha512 => ring::hkdf::HKDF_SHA512,
        }
    }

    /// Output length in bytes.
    pub fn output_len(self) -> usize {
        self.digest_alg().output_len()
    }
}

/// Why an operation failed (mapped to a `DOMException` name by the script
/// side).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CryptoError {
    /// `OperationError`.
    Operation(&'static str),
    /// `NotSupportedError`.
    NotSupported(&'static str),
    /// `DataError` (malformed or inconsistent key data).
    Data(&'static str),
}

impl CryptoError {
    fn message(&self) -> String {
        match self {
            CryptoError::Operation(m) => format!("OperationError:{m}"),
            CryptoError::NotSupported(m) => format!("NotSupportedError:{m}"),
            CryptoError::Data(m) => format!("DataError:{m}"),
        }
    }
}

type CResult<T> = Result<T, CryptoError>;

/// Fills `buf` from the OS CSPRNG.
pub fn fill_random(buf: &mut [u8]) -> CResult<()> {
    ring::rand::SystemRandom::new()
        .fill(buf)
        .map_err(|_| CryptoError::Operation("the system random number generator failed"))
}

/// A random (version 4) UUID string.
pub fn random_uuid() -> CResult<String> {
    let mut b = [0u8; 16];
    fill_random(&mut b)?;
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    let hex: String = b.iter().map(|x| format!("{x:02x}")).collect();
    Ok(format!(
        "{}-{}-{}-{}-{}",
        &hex[0..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..32]
    ))
}

/// `digest`.
pub fn digest(hash: Hash, data: &[u8]) -> Vec<u8> {
    ring::digest::digest(hash.digest_alg(), data)
        .as_ref()
        .to_vec()
}

/// HMAC `sign`.
pub fn hmac_sign(hash: Hash, key: &[u8], data: &[u8]) -> Vec<u8> {
    let key = ring::hmac::Key::new(hash.hmac_alg(), key);
    ring::hmac::sign(&key, data).as_ref().to_vec()
}

/// HMAC `verify` (constant time).
pub fn hmac_verify(hash: Hash, key: &[u8], data: &[u8], signature: &[u8]) -> bool {
    let key = ring::hmac::Key::new(hash.hmac_alg(), key);
    ring::hmac::verify(&key, data, signature).is_ok()
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// An AES key of any supported size.
enum Aes {
    A128(Box<aes::Aes128>),
    A192(Box<aes::Aes192>),
    A256(Box<aes::Aes256>),
}

impl Aes {
    fn new(key: &[u8]) -> CResult<Aes> {
        let bad = |_| CryptoError::Operation("invalid AES key");
        Ok(match key.len() {
            16 => Aes::A128(Box::new(aes::Aes128::new_from_slice(key).map_err(bad)?)),
            24 => Aes::A192(Box::new(aes::Aes192::new_from_slice(key).map_err(bad)?)),
            32 => Aes::A256(Box::new(aes::Aes256::new_from_slice(key).map_err(bad)?)),
            _ => return Err(CryptoError::Operation("AES keys are 128, 192 or 256 bits")),
        })
    }

    fn encrypt(&self, block: &mut [u8; 16]) {
        let mut b = Array::from(*block);
        match self {
            Aes::A128(c) => c.encrypt_block(&mut b),
            Aes::A192(c) => c.encrypt_block(&mut b),
            Aes::A256(c) => c.encrypt_block(&mut b),
        }
        block.copy_from_slice(&b);
    }

    fn decrypt(&self, block: &mut [u8; 16]) {
        let mut b = Array::from(*block);
        match self {
            Aes::A128(c) => c.decrypt_block(&mut b),
            Aes::A192(c) => c.decrypt_block(&mut b),
            Aes::A256(c) => c.decrypt_block(&mut b),
        }
        block.copy_from_slice(&b);
    }
}

/// `1` if `a < b`, else `0`, without branches.
fn ct_lt(a: u8, b: u8) -> u8 {
    (u16::from(a).wrapping_sub(u16::from(b)) >> 15) as u8
}

fn iv16(iv: &[u8]) -> CResult<[u8; 16]> {
    iv.try_into()
        .map_err(|_| CryptoError::Operation("the IV (counter) must be 16 bytes"))
}

/// AES-CBC with PKCS#7 padding.
pub fn aes_cbc(encrypt: bool, key: &[u8], iv: &[u8], data: &[u8]) -> CResult<Vec<u8>> {
    let cipher = Aes::new(key)?;
    let mut prev = iv16(iv)?;
    if encrypt {
        let pad = 16 - data.len() % 16;
        let mut input = data.to_vec();
        input.extend(std::iter::repeat_n(pad as u8, pad));
        let mut out = Vec::with_capacity(input.len());
        for chunk in input.as_chunks::<16>().0 {
            let mut block = [0u8; 16];
            for (i, b) in block.iter_mut().enumerate() {
                *b = chunk[i] ^ prev[i];
            }
            cipher.encrypt(&mut block);
            out.extend_from_slice(&block);
            prev = block;
        }
        Ok(out)
    } else {
        if data.is_empty() || !data.len().is_multiple_of(16) {
            return Err(CryptoError::Operation(
                "the ciphertext length is not a multiple of 16 bytes",
            ));
        }
        let mut out = Vec::with_capacity(data.len());
        for chunk in data.as_chunks::<16>().0 {
            let mut block = *chunk;
            let saved = block;
            cipher.decrypt(&mut block);
            for (i, b) in block.iter_mut().enumerate() {
                *b ^= prev[i];
            }
            out.extend_from_slice(&block);
            prev = saved;
        }
        // PKCS #7 padding, checked in constant time (the bytes examined
        // and the work done do not depend on the padding value).
        let n = out.len();
        let pad = out[n - 1];
        let mut bad = ct_lt(pad, 1) | ct_lt(16, pad);
        for i in 0..16u8 {
            let in_pad = 0u8.wrapping_sub(ct_lt(i, pad));
            bad |= (out[n - 1 - usize::from(i)] ^ pad) & in_pad;
        }
        if bad != 0 {
            return Err(CryptoError::Operation("bad padding"));
        }
        out.truncate(n - usize::from(pad));
        Ok(out)
    }
}

/// AES-CTR: the rightmost `length` bits of `counter` are incremented per
/// block (encryption and decryption are the same operation).
pub fn aes_ctr(key: &[u8], counter: &[u8], length: u32, data: &[u8]) -> CResult<Vec<u8>> {
    if !(1..=128).contains(&length) {
        return Err(CryptoError::Operation(
            "the counter length must be 1 to 128 bits",
        ));
    }
    let cipher = Aes::new(key)?;
    let initial = u128::from_be_bytes(iv16(counter)?);
    let mask = if length == 128 {
        u128::MAX
    } else {
        (1u128 << length) - 1
    };
    let blocks = data.len().div_ceil(16) as u128;
    if length < 128 && blocks > (1u128 << length) {
        return Err(CryptoError::Operation("the counter would wrap around"));
    }
    let mut out = Vec::with_capacity(data.len());
    for (i, chunk) in data.chunks(16).enumerate() {
        let c = (initial & !mask) | ((initial & mask).wrapping_add(i as u128) & mask);
        let mut block = c.to_be_bytes();
        cipher.encrypt(&mut block);
        out.extend(chunk.iter().zip(block).map(|(a, b)| a ^ b));
    }
    Ok(out)
}

/// GHASH (NIST SP 800-38D §6.4) over `aad` and `ct`, each zero-padded to
/// whole blocks, and their bit lengths.
fn ghash(h: &[u8; 16], aad: &[u8], ct: &[u8]) -> u128 {
    use ghash::universal_hash::UniversalHash;
    let mut g = ghash::GHash::new(&ghash::Key::from(*h));
    g.update_padded(aad);
    g.update_padded(ct);
    let lens = ((aad.len() as u128 * 8) << 64) | (ct.len() as u128 * 8);
    g.update(&[ghash::Block::from(lens.to_be_bytes())]);
    let tag: [u8; 16] = g.finalize().into();
    u128::from_be_bytes(tag)
}

/// AES-GCM (NIST SP 800-38D) for every key size, IV length and tag length
/// Web Crypto allows. Encryption returns `ciphertext || tag`; decryption
/// expects that and returns the plaintext.
pub fn aes_gcm(
    encrypt: bool,
    key: &[u8],
    iv: &[u8],
    data: &[u8],
    aad: &[u8],
    tag_bits: u32,
) -> CResult<Vec<u8>> {
    if !matches!(tag_bits, 32 | 64 | 96 | 104 | 112 | 120 | 128) {
        return Err(CryptoError::Operation("invalid AES-GCM tag length"));
    }
    if iv.is_empty() {
        return Err(CryptoError::Operation("the AES-GCM IV must not be empty"));
    }
    let cipher = Aes::new(key)?;
    let mut h = [0u8; 16];
    cipher.encrypt(&mut h);
    let j0 = if iv.len() == 12 {
        let mut b = [0u8; 16];
        b[..12].copy_from_slice(iv);
        b[15] = 1;
        u128::from_be_bytes(b)
    } else {
        ghash(&h, &[], iv)
    };
    let ctr = |input: &[u8]| -> Vec<u8> {
        let mut out = Vec::with_capacity(input.len());
        for (i, chunk) in input.chunks(16).enumerate() {
            let low = (j0 as u32).wrapping_add(1).wrapping_add(i as u32);
            let mut block = ((j0 & !0xffff_ffff) | u128::from(low)).to_be_bytes();
            cipher.encrypt(&mut block);
            out.extend(chunk.iter().zip(block).map(|(a, b)| a ^ b));
        }
        out
    };
    let tag_len = (tag_bits / 8) as usize;
    let tag = |ct: &[u8]| -> [u8; 16] {
        let mut ek = j0.to_be_bytes();
        cipher.encrypt(&mut ek);
        (u128::from_be_bytes(ek) ^ ghash(&h, aad, ct)).to_be_bytes()
    };
    if encrypt {
        let mut out = ctr(data);
        let t = tag(&out);
        out.extend_from_slice(&t[..tag_len]);
        return Ok(out);
    }
    if data.len() < tag_len {
        return Err(CryptoError::Operation("the data is shorter than the tag"));
    }
    let (ct, given) = data.split_at(data.len() - tag_len);
    if !constant_time_eq(&tag(ct)[..tag_len], given) {
        return Err(CryptoError::Operation("decryption failed"));
    }
    Ok(ctr(ct))
}

/// AES-KW (RFC 3394 key wrap): `wrap` the key data (a multiple of 8
/// bytes, at least 16) or unwrap and check the integrity value.
pub fn aes_kw(wrap: bool, key: &[u8], data: &[u8]) -> CResult<Vec<u8>> {
    const IV: u64 = 0xa6a6_a6a6_a6a6_a6a6;
    let cipher = Aes::new(key)?;
    if !data.len().is_multiple_of(8) || data.len() < if wrap { 16 } else { 24 } {
        return Err(CryptoError::Operation(
            "AES-KW data must be a multiple of 8 bytes",
        ));
    }
    let word = |b: &[u8]| u64::from_be_bytes(b.try_into().unwrap_or([0; 8]));
    if wrap {
        let mut r: Vec<u64> = data.chunks(8).map(word).collect();
        let n = r.len() as u64;
        let mut a = IV;
        for j in 0..6u64 {
            for (i, ri) in r.iter_mut().enumerate() {
                let mut b = [0u8; 16];
                b[..8].copy_from_slice(&a.to_be_bytes());
                b[8..].copy_from_slice(&ri.to_be_bytes());
                cipher.encrypt(&mut b);
                a = word(&b[..8]) ^ (n * j + i as u64 + 1);
                *ri = word(&b[8..]);
            }
        }
        let mut out = a.to_be_bytes().to_vec();
        for ri in r {
            out.extend_from_slice(&ri.to_be_bytes());
        }
        return Ok(out);
    }
    let mut a = word(&data[..8]);
    let mut r: Vec<u64> = data[8..].chunks(8).map(word).collect();
    let n = r.len() as u64;
    for j in (0..6u64).rev() {
        for i in (0..r.len()).rev() {
            let mut b = [0u8; 16];
            b[..8].copy_from_slice(&(a ^ (n * j + i as u64 + 1)).to_be_bytes());
            b[8..].copy_from_slice(&r[i].to_be_bytes());
            cipher.decrypt(&mut b);
            a = word(&b[..8]);
            r[i] = word(&b[8..]);
        }
    }
    if !constant_time_eq(&a.to_be_bytes(), &IV.to_be_bytes()) {
        return Err(CryptoError::Operation("AES-KW integrity check failed"));
    }
    Ok(r.iter().flat_map(|w| w.to_be_bytes()).collect())
}

/// PBKDF2 `deriveBits`.
pub fn pbkdf2(
    hash: Hash,
    password: &[u8],
    salt: &[u8],
    iterations: u32,
    bits: u32,
) -> CResult<Vec<u8>> {
    if bits == 0 || !bits.is_multiple_of(8) {
        return Err(CryptoError::Operation(
            "the length must be a non-zero multiple of 8",
        ));
    }
    if bits / 8 > MAX_DERIVED_BYTES {
        return Err(CryptoError::Operation("the length is too large"));
    }
    let iterations = NonZeroU32::new(iterations)
        .ok_or(CryptoError::Operation("the iteration count must not be 0"))?;
    let mut out = vec![0u8; (bits / 8) as usize];
    ring::pbkdf2::derive(hash.pbkdf2_alg(), iterations, salt, password, &mut out);
    Ok(out)
}

struct Len(usize);

impl ring::hkdf::KeyType for Len {
    fn len(&self) -> usize {
        self.0
    }
}

/// HKDF `deriveBits`.
pub fn hkdf(hash: Hash, ikm: &[u8], salt: &[u8], info: &[u8], bits: u32) -> CResult<Vec<u8>> {
    if !bits.is_multiple_of(8) {
        return Err(CryptoError::Operation("the length must be a multiple of 8"));
    }
    let len = (bits / 8) as usize;
    if len > 255 * hash.output_len() {
        return Err(CryptoError::Operation("the length is too large for HKDF"));
    }
    if len == 0 {
        return Ok(Vec::new());
    }
    let prk = ring::hkdf::Salt::new(hash.hkdf_alg(), salt).extract(ikm);
    let info = [info];
    let okm = prk
        .expand(&info, Len(len))
        .map_err(|_| CryptoError::Operation("HKDF failed"))?;
    let mut out = vec![0u8; len];
    okm.fill(&mut out)
        .map_err(|_| CryptoError::Operation("HKDF failed"))?;
    Ok(out)
}

// ------------------------------------------------------------ natives

fn array_buffer(vm: &mut Vm, bytes: Vec<u8>) -> Value {
    let proto = vm.current_realm().intrinsics.array_buffer_prototype;
    Value::Object(vm.new_object_with(
        Some(proto),
        ObjectKind::ArrayBuffer(Box::new(ArrayBufferData {
            bytes: Some(bytes).into(),
            max_len: None,
            shared: false,
            detach_key: Value::Undefined,
        })),
    ))
}

/// The bytes of an `ArrayBuffer` argument (the script side copies views
/// into fresh buffers first); anything else is empty.
fn bytes(vm: &Vm, v: &Value) -> Vec<u8> {
    match v {
        Value::Object(o) => match &vm.obj_for_kind(*o).kind {
            ObjectKind::ArrayBuffer(b) => b.bytes.get().map(<[u8]>::to_vec).unwrap_or_default(),
            _ => Vec::new(),
        },
        _ => Vec::new(),
    }
}

fn string(vm: &mut Vm, v: &Value) -> JsResult<String> {
    Ok(vm.to_string(v)?.to_rust_string())
}

fn uint(vm: &mut Vm, v: &Value) -> JsResult<u32> {
    let n = vm.to_number(v)?;
    Ok(if n.is_finite() && n >= 0.0 {
        n.min(f64::from(u32::MAX)) as u32
    } else {
        0
    })
}

fn hash_arg(vm: &mut Vm, v: &Value) -> JsResult<Option<Hash>> {
    Ok(Hash::from_name(&string(vm, v)?))
}

fn result(vm: &mut Vm, r: CResult<Vec<u8>>) -> Value {
    match r {
        Ok(b) => array_buffer(vm, b),
        Err(e) => Value::str(&e.message()),
    }
}

const UNSUPPORTED_HASH: CryptoError = CryptoError::NotSupported("unsupported hash");

/// `N.random(n)`: `n` random bytes (at most [`MAX_RANDOM_BYTES`]).
fn n_random(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let n = (uint(vm, &c.arg(0))? as usize).min(MAX_RANDOM_BYTES);
    let mut buf = vec![0u8; n];
    let r = fill_random(&mut buf).map(|()| buf);
    Ok(result(vm, r))
}

fn n_uuid(_vm: &mut Vm, _c: &CallCtx<'_>) -> JsResult<Value> {
    Ok(match random_uuid() {
        Ok(s) => Value::str(&s),
        Err(e) => Value::str(&e.message()),
    })
}

/// `N.digest(hash, data)`.
fn n_digest(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let hash = hash_arg(vm, &c.arg(0))?;
    let data = bytes(vm, &c.arg(1));
    let r = hash.map(|h| digest(h, &data)).ok_or(UNSUPPORTED_HASH);
    Ok(result(vm, r))
}

/// `N.hmac(hash, key, data)`.
fn n_hmac(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let hash = hash_arg(vm, &c.arg(0))?;
    let key = bytes(vm, &c.arg(1));
    let data = bytes(vm, &c.arg(2));
    let r = hash
        .map(|h| hmac_sign(h, &key, &data))
        .ok_or(UNSUPPORTED_HASH);
    Ok(result(vm, r))
}

/// `N.hmacVerify(hash, key, data, signature)` → boolean.
fn n_hmac_verify(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let hash = hash_arg(vm, &c.arg(0))?;
    let key = bytes(vm, &c.arg(1));
    let data = bytes(vm, &c.arg(2));
    let sig = bytes(vm, &c.arg(3));
    Ok(Value::Bool(
        hash.is_some_and(|h| hmac_verify(h, &key, &data, &sig)),
    ))
}

/// `N.aes(mode, encrypt, key, iv, data, aad, param)`: `param` is the tag
/// length (GCM) or the counter length (CTR).
fn n_aes(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let mode = string(vm, &c.arg(0))?;
    let encrypt = c.arg(1).to_boolean();
    let key = bytes(vm, &c.arg(2));
    let iv = bytes(vm, &c.arg(3));
    let data = bytes(vm, &c.arg(4));
    let aad = bytes(vm, &c.arg(5));
    let param = uint(vm, &c.arg(6))?;
    let r = match mode.as_str() {
        "AES-GCM" => aes_gcm(encrypt, &key, &iv, &data, &aad, param),
        "AES-CBC" => aes_cbc(encrypt, &key, &iv, &data),
        "AES-CTR" => aes_ctr(&key, &iv, param, &data),
        "AES-KW" => aes_kw(encrypt, &key, &data),
        _ => Err(CryptoError::NotSupported("unsupported AES mode")),
    };
    Ok(result(vm, r))
}

/// `N.pbkdf2(hash, password, salt, iterations, bits)`.
fn n_pbkdf2(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let hash = hash_arg(vm, &c.arg(0))?;
    let password = bytes(vm, &c.arg(1));
    let salt = bytes(vm, &c.arg(2));
    let iterations = uint(vm, &c.arg(3))?;
    let bits = uint(vm, &c.arg(4))?;
    let r = match hash {
        Some(h) => pbkdf2(h, &password, &salt, iterations, bits),
        None => Err(UNSUPPORTED_HASH),
    };
    Ok(result(vm, r))
}

/// `N.hkdf(hash, ikm, salt, info, bits)`.
fn n_hkdf(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let hash = hash_arg(vm, &c.arg(0))?;
    let ikm = bytes(vm, &c.arg(1));
    let salt = bytes(vm, &c.arg(2));
    let info = bytes(vm, &c.arg(3));
    let bits = uint(vm, &c.arg(4))?;
    let r = match hash {
        Some(h) => hkdf(h, &ikm, &salt, &info, bits),
        None => Err(UNSUPPORTED_HASH),
    };
    Ok(result(vm, r))
}

// ------------------------------------------------------------ asymmetric natives

/// The key family named by the script side: `RSA`, `ECDSA`, `ECDH` (with a
/// curve), `Ed25519` or `X25519`.
fn family(vm: &mut Vm, name: &Value, curve: &Value) -> JsResult<CResult<asym::Family>> {
    let name = string(vm, name)?;
    Ok(match name.as_str() {
        "RSA" => Ok(asym::Family::Rsa),
        "ECDSA" | "ECDH" => {
            let curve = string(vm, curve)?;
            asym::Curve::from_name(&curve)
                .map(|c| asym::Family::Ec(c, name == "ECDH"))
                .ok_or(CryptoError::NotSupported("unsupported named curve"))
        }
        "Ed25519" => Ok(asym::Family::Ed25519),
        "X25519" => Ok(asym::Family::X25519),
        _ => Err(CryptoError::NotSupported("unsupported algorithm")),
    })
}

fn key_type(vm: &mut Vm, v: &Value) -> JsResult<asym::KeyType> {
    Ok(if string(vm, v)? == "private" {
        asym::KeyType::Private
    } else {
        asym::KeyType::Public
    })
}

fn array(vm: &mut Vm, items: Vec<Value>) -> Value {
    Value::Object(vm.new_array(items))
}

fn type_name(t: asym::KeyType) -> Value {
    Value::str(match t {
        asym::KeyType::Public => "public",
        asym::KeyType::Private => "private",
    })
}

fn error(e: &CryptoError) -> Value {
    Value::str(&e.message())
}

/// `N.asymGenerate(family, curve, modulusLength, publicExponent)` →
/// `[pkcs8, spki]`.
fn n_asym_generate(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let fam = family(vm, &c.arg(0), &c.arg(1))?;
    let bits = uint(vm, &c.arg(2))?;
    let exponent = bytes(vm, &c.arg(3));
    Ok(match fam.and_then(|f| asym::generate(f, bits, &exponent)) {
        Ok((private, public)) => {
            let a = array_buffer(vm, private);
            let b = array_buffer(vm, public);
            array(vm, vec![a, b])
        }
        Err(e) => error(&e),
    })
}

/// `N.asymImport(family, curve, format, data)` → `[type, der]`; for the
/// `jwk` format `data` is an array of the decoded members (or undefined).
fn n_asym_import(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let fam = family(vm, &c.arg(0), &c.arg(1))?;
    let format = string(vm, &c.arg(2))?;
    let data = c.arg(3);
    let r = if format == "jwk" {
        let mut parts = Vec::new();
        if let Value::Object(o) = data {
            let recv = Value::Object(o);
            for i in 0..8u32 {
                let v = vm.get(o, &PropertyKey::from(i), &recv)?;
                parts.push(match v {
                    Value::Object(_) => Some(bytes(vm, &v)),
                    _ => None,
                });
            }
        }
        fam.and_then(|f| asym::import_jwk(f, &parts))
    } else {
        let format = match format.as_str() {
            "raw" => asym::Format::Raw,
            "spki" => asym::Format::Spki,
            _ => asym::Format::Pkcs8,
        };
        let data = bytes(vm, &data);
        fam.and_then(|f| asym::import(f, format, &data))
    };
    Ok(match r {
        Ok((t, der)) => {
            let der = array_buffer(vm, der);
            array(vm, vec![type_name(t), der])
        }
        Err(e) => error(&e),
    })
}

/// `N.asymExport(family, curve, type, der, format)`: the `raw` bytes, or
/// for `jwk` an array of the members.
fn n_asym_export(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let fam = family(vm, &c.arg(0), &c.arg(1))?;
    let ty = key_type(vm, &c.arg(2))?;
    let der = bytes(vm, &c.arg(3));
    let format = string(vm, &c.arg(4))?;
    if format == "jwk" {
        return Ok(match fam.and_then(|f| asym::export_jwk(f, ty, &der)) {
            Ok(parts) => {
                let items = parts.into_iter().map(|p| array_buffer(vm, p)).collect();
                array(vm, items)
            }
            Err(e) => error(&e),
        });
    }
    let r = fam.and_then(|f| asym::export_raw(f, &der));
    Ok(result(vm, r))
}

/// `N.asymPublic(family, curve, pkcs8)` → the SPKI of the public half.
fn n_asym_public(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let fam = family(vm, &c.arg(0), &c.arg(1))?;
    let der = bytes(vm, &c.arg(2));
    let r = fam.and_then(|f| asym::public_of(f, &der));
    Ok(result(vm, r))
}

/// `N.rsaInfo(type, der)` → `[modulusLength, publicExponent]`.
fn n_rsa_info(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let ty = key_type(vm, &c.arg(0))?;
    let der = bytes(vm, &c.arg(1));
    Ok(match asym::rsa_info(ty, &der) {
        Ok((bits, e)) => {
            let e = array_buffer(vm, e);
            array(vm, vec![Value::Number(f64::from(bits)), e])
        }
        Err(e) => error(&e),
    })
}

/// The hash and RSA padding arguments of sign/verify: `saltLength` is
/// negative for RSASSA-PKCS1-v1_5.
fn sig_params(
    vm: &mut Vm,
    hash: &Value,
    salt: &Value,
) -> JsResult<(Option<Hash>, asym::RsaPadding)> {
    let hash = hash_arg(vm, hash)?;
    let salt = vm.to_number(salt)?;
    let padding = if salt >= 0.0 {
        asym::RsaPadding::Pss(salt.min(f64::from(u32::MAX)) as usize)
    } else {
        asym::RsaPadding::Pkcs1
    };
    Ok((hash, padding))
}

/// `N.asymSign(family, curve, hash, saltLength, pkcs8, data)`.
fn n_asym_sign(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let fam = family(vm, &c.arg(0), &c.arg(1))?;
    let (hash, padding) = sig_params(vm, &c.arg(2), &c.arg(3))?;
    let der = bytes(vm, &c.arg(4));
    let data = bytes(vm, &c.arg(5));
    let r = fam.and_then(|f| asym::sign(f, hash.unwrap_or(Hash::Sha256), padding, &der, &data));
    Ok(result(vm, r))
}

/// `N.asymVerify(family, curve, hash, saltLength, spki, signature, data)`
/// → boolean.
fn n_asym_verify(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let fam = family(vm, &c.arg(0), &c.arg(1))?;
    let (hash, padding) = sig_params(vm, &c.arg(2), &c.arg(3))?;
    let der = bytes(vm, &c.arg(4));
    let sig = bytes(vm, &c.arg(5));
    let data = bytes(vm, &c.arg(6));
    let hash = hash.unwrap_or(Hash::Sha256);
    let r = fam.and_then(|f| asym::verify(f, hash, padding, &der, &sig, &data));
    Ok(match r {
        Ok(b) => Value::Bool(b),
        Err(e) => error(&e),
    })
}

/// `N.rsaOaep(encrypt, hash, der, data, label)`.
fn n_rsa_oaep(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let encrypt = c.arg(0).to_boolean();
    let hash = hash_arg(vm, &c.arg(1))?;
    let der = bytes(vm, &c.arg(2));
    let data = bytes(vm, &c.arg(3));
    let label = bytes(vm, &c.arg(4));
    let r = match hash {
        Some(h) => asym::rsa_oaep(encrypt, h, &der, &data, &label),
        None => Err(UNSUPPORTED_HASH),
    };
    Ok(result(vm, r))
}

/// `N.asymDerive(family, curve, pkcs8, spki)` → the shared secret.
fn n_asym_derive(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let fam = family(vm, &c.arg(0), &c.arg(1))?;
    let private = bytes(vm, &c.arg(2));
    let public = bytes(vm, &c.arg(3));
    let r = fam.and_then(|f| asym::derive(f, &private, &public));
    Ok(result(vm, r))
}

// ------------------------------------------------------------ structured clone

/// The internal slots of a `CryptoKey` (`CryptoKey` is serializable). The
/// structured clone of a key carries them in a host object without
/// properties ([`seal`]), so a non-extractable key travels to another realm,
/// thread or IndexedDB without its bytes ever being visible to script.
#[derive(Debug, Clone, PartialEq)]
pub struct SealedKey {
    /// `[[type]]`: `secret`, `private` or `public`.
    pub key_type: String,
    /// `[[extractable]]`.
    pub extractable: bool,
    /// `[[algorithm]]`, as the JSON the script side writes.
    pub algorithm: String,
    /// `[[usages]]`, comma-separated.
    pub usages: String,
    /// The key bytes (raw secret, PKCS #8 or SPKI).
    pub data: Vec<u8>,
}

impl oxide_js::vm::object::HostPayload for SealedKey {}

static SEALED_KEY_CLASS: oxide_js::vm::object::HostClass = oxide_js::vm::object::HostClass {
    name: "SealedCryptoKey",
    parent: None,
    exotic: None,
};

/// Wraps `key` in an opaque host object (no prototype, no properties).
pub fn seal(vm: &mut Vm, key: SealedKey) -> Value {
    let mut hd = oxide_js::vm::object::HostData::new(&SEALED_KEY_CLASS);
    hd.payload = Some(Box::new(key));
    Value::Object(vm.new_object_with(None, ObjectKind::Host(Box::new(hd))))
}

/// The key sealed in `v` by [`seal`], if it is one.
pub fn unseal(vm: &Vm, v: &Value) -> Option<SealedKey> {
    let Value::Object(o) = v else { return None };
    match &vm.obj_for_kind(*o).kind {
        ObjectKind::Host(hd) if std::ptr::eq(hd.class, &SEALED_KEY_CLASS) => {
            hd.payload::<SealedKey>().cloned()
        }
        _ => None,
    }
}

impl SealedKey {
    /// A byte encoding (length-prefixed fields), for storage.
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(32 + self.algorithm.len() + self.data.len());
        for field in [
            self.key_type.as_bytes(),
            self.algorithm.as_bytes(),
            self.usages.as_bytes(),
            &self.data,
        ] {
            out.extend_from_slice(&(field.len() as u32).to_le_bytes());
            out.extend_from_slice(field);
        }
        out.push(u8::from(self.extractable));
        out
    }

    /// The inverse of [`SealedKey::encode`] (`None` if malformed).
    pub fn decode(mut b: &[u8]) -> Option<SealedKey> {
        let mut field = || -> Option<Vec<u8>> {
            let n = u32::from_le_bytes(b.get(..4)?.try_into().ok()?) as usize;
            let v = b.get(4..4 + n)?.to_vec();
            b = &b[4 + n..];
            Some(v)
        };
        let key_type = String::from_utf8(field()?).ok()?;
        let algorithm = String::from_utf8(field()?).ok()?;
        let usages = String::from_utf8(field()?).ok()?;
        let data = field()?;
        let extractable = match b {
            [0] => false,
            [1] => true,
            _ => return None,
        };
        Some(SealedKey {
            key_type,
            extractable,
            algorithm,
            usages,
            data,
        })
    }
}

/// `N.seal(type, extractable, algorithmJson, usages, data)` → a sealed key.
fn n_seal(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let key = SealedKey {
        key_type: string(vm, &c.arg(0))?,
        extractable: c.arg(1).to_boolean(),
        algorithm: string(vm, &c.arg(2))?,
        usages: string(vm, &c.arg(3))?,
        data: bytes(vm, &c.arg(4)),
    };
    Ok(seal(vm, key))
}

/// `N.unseal(sealed)` → `[type, extractable, algorithmJson, usages, data]`
/// or undefined.
fn n_unseal(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let Some(k) = unseal(vm, &c.arg(0)) else {
        return Ok(Value::Undefined);
    };
    let data = array_buffer(vm, k.data);
    let items = vec![
        Value::str(&k.key_type),
        Value::Bool(k.extractable),
        Value::str(&k.algorithm),
        Value::str(&k.usages),
        data,
    ];
    Ok(array(vm, items))
}

/// `sealedBytes(sealed)` (a storage native): [`SealedKey::encode`] of a
/// sealed key, as an ArrayBuffer (undefined if `sealed` is not one).
pub(crate) fn n_sealed_bytes(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    Ok(match unseal(vm, &c.arg(0)) {
        Some(k) => array_buffer(vm, k.encode()),
        None => Value::Undefined,
    })
}

/// `sealedFromBytes(buffer)` (a storage native): the inverse of
/// [`n_sealed_bytes`] (undefined if malformed).
pub(crate) fn n_sealed_from_bytes(vm: &mut Vm, c: &CallCtx<'_>) -> JsResult<Value> {
    let b = bytes(vm, &c.arg(0));
    Ok(match SealedKey::decode(&b) {
        Some(k) => seal(vm, k),
        None => Value::Undefined,
    })
}

/// Whether a document at `url` is a secure context on its own
/// (<https://w3c.github.io/webappsec-secure-contexts/#is-origin-trustworthy>):
/// `Some(true)` for `https:`, `wss:`, `file:` and loopback hosts,
/// `Some(false)` for other URLs, `None` for `about:blank` / `about:srcdoc`
/// (which inherit their creator's).
pub fn url_is_secure(url: &str) -> Option<bool> {
    let Ok(u) = rustomium_url::Url::parse(url) else {
        return Some(false);
    };
    match u.scheme() {
        "https" | "wss" | "file" => Some(true),
        "about" => None,
        "http" | "ws" => {
            let host = u.hostname().to_ascii_lowercase();
            Some(
                host == "localhost"
                    || host.ends_with(".localhost")
                    || host == "[::1]"
                    || host.starts_with("127."),
            )
        }
        _ => Some(false),
    }
}

/// Whether the window of `realm` is a secure context.
pub fn is_secure_context(vm: &Vm, realm: oxide_js::vm::RealmId) -> bool {
    // A worker thread's runtime: its owner's (set when it started).
    if let Some(secure) = crate::workers::current_thread_secure_context() {
        return secure;
    }
    let env = crate::state::env(vm);
    let mut window = crate::frames::window_for_realm(&env, realm);
    for _ in 0..crate::frames::MAX_FRAME_DEPTH + 1 {
        let Some(w) = window else { return false };
        let url = match (w.frame, w.document.get()) {
            (Some(_), Some(doc)) => env
                .dom
                .borrow()
                .document_data(doc)
                .and_then(|d| d.url.as_deref().map(str::to_owned))
                .unwrap_or_else(|| "about:blank".into()),
            _ => env.url.borrow().clone(),
        };
        if let Some(secure) = url_is_secure(&url) {
            return secure;
        }
        match w.parent {
            Some(p) => window = crate::frames::window_for_global(&env, p),
            // A top-level about:blank (a new tab) is treated as secure.
            None => return true,
        }
    }
    false
}

/// Removes the `[SecureContext]` members (`crypto.subtle`, `SubtleCrypto`,
/// `CryptoKey`, `navigator.keyboard`, `navigator.getBattery()`, Web Locks,
/// `navigator.registerProtocolHandler()`, `HTMLMediaElement.setSinkId()`)
/// from `realm`'s global if its window is not a secure context. Called
/// once the window's document URL is known.
pub fn apply_secure_context(vm: &mut Vm, realm: oxide_js::vm::RealmId) {
    if is_secure_context(vm, realm) {
        return;
    }
    let Some(global) = vm.realms.get(realm as usize).map(|r| r.global) else {
        return;
    };
    for name in [
        "SubtleCrypto",
        "CryptoKey",
        "Keyboard",
        "KeyboardLayoutMap",
        "BatteryManager",
        "Lock",
        "LockManager",
        "WakeLock",
        "WakeLockSentinel",
    ]
    .into_iter()
    .chain(crate::credentials::GLOBALS.iter().copied())
    .chain(crate::desktop::GLOBALS.iter().copied())
    {
        let _ = vm.delete(global, &PropertyKey::from_static(name));
    }
    for (interface, members) in [
        ("Crypto", &["subtle"][..]),
        (
            "Navigator",
            &[
                "keyboard",
                "getBattery",
                "registerProtocolHandler",
                "unregisterProtocolHandler",
                "locks",
                "wakeLock",
                "share",
                "canShare",
                "credentials",
            ][..],
        ),
        ("HTMLMediaElement", &["sinkId", "setSinkId"][..]),
    ] {
        // Own data properties only: a lazily loaded prelude's stub (the
        // crypto prelude, see `workers::lazy`) is not loaded for this; the
        // prelude removes its members itself when it loads.
        let class = vm
            .ordinary_get_own(global, &PropertyKey::from_static(interface))
            .and_then(|d| d.value);
        if let Some(Value::Object(c)) = class
            && let Ok(Value::Object(proto)) =
                vm.get_v(&Value::Object(c), &PropertyKey::from_static("prototype"))
        {
            for &m in members {
                let _ = vm.delete(proto, &PropertyKey::from_static(m));
            }
        }
    }
}

fn n_secure(vm: &mut Vm, _c: &CallCtx<'_>) -> JsResult<Value> {
    let realm = vm.realm;
    Ok(Value::Bool(is_secure_context(vm, realm)))
}

const NATIVES: &[(&str, u32, oxide_js::vm::NativeFn)] = &[
    ("secure", 0, n_secure),
    ("random", 1, n_random),
    ("uuid", 0, n_uuid),
    ("digest", 2, n_digest),
    ("hmac", 3, n_hmac),
    ("hmacVerify", 4, n_hmac_verify),
    ("aes", 7, n_aes),
    ("pbkdf2", 5, n_pbkdf2),
    ("hkdf", 5, n_hkdf),
    ("asymGenerate", 4, n_asym_generate),
    ("asymImport", 4, n_asym_import),
    ("asymExport", 5, n_asym_export),
    ("asymPublic", 3, n_asym_public),
    ("rsaInfo", 2, n_rsa_info),
    ("asymSign", 6, n_asym_sign),
    ("asymVerify", 7, n_asym_verify),
    ("rsaOaep", 5, n_rsa_oaep),
    ("asymDerive", 4, n_asym_derive),
    ("seal", 5, n_seal),
    ("unseal", 1, n_unseal),
];

/// Runs [`CRYPTO_PRELUDE`] in the current realm.
pub(crate) fn install_crypto_prelude(vm: &mut Vm) {
    crate::view::run_prelude_module(vm, "rustomium:crypto", CRYPTO_PRELUDE, NATIVES);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(s: &str) -> Vec<u8> {
        let s: String = s.chars().filter(|c| !c.is_whitespace()).collect();
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).expect("hex"))
            .collect()
    }

    #[test]
    fn digests_match_fips_180_vectors() {
        assert_eq!(
            digest(Hash::Sha1, b"abc"),
            hex("a9993e364706816aba3e25717850c26c9cd0d89d")
        );
        assert_eq!(
            digest(Hash::Sha256, b"abc"),
            hex("ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad")
        );
        assert_eq!(
            digest(Hash::Sha384, b"abc"),
            hex(
                "cb00753f45a35e8bb5a03d699ac65007272c32ab0eded1631a8b605a43ff5bed\
                 8086072ba1e7cc2358baeca134c825a7"
            )
        );
        assert_eq!(
            digest(Hash::Sha512, b"abc"),
            hex(
                "ddaf35a193617abacc417349ae20413112e6fa4e89a97ea20a9eeee64b55d39a\
                 2192992a274fc1a836ba3c23a3feebbd454d4423643ce80e2a9ac94fa54ca49f"
            )
        );
        assert_eq!(Hash::from_name("sha-256"), Some(Hash::Sha256));
        assert_eq!(Hash::from_name("MD5"), None);
    }

    #[test]
    fn hmac_matches_rfc_4231() {
        // Test case 2.
        let key = b"Jefe";
        let data = b"what do ya want for nothing?";
        let mac = hmac_sign(Hash::Sha256, key, data);
        assert_eq!(
            mac,
            hex("5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843")
        );
        assert!(hmac_verify(Hash::Sha256, key, data, &mac));
        assert!(!hmac_verify(Hash::Sha256, key, b"other", &mac));
        assert_eq!(
            hmac_sign(Hash::Sha512, key, data),
            hex(
                "164b7a7bfcf819e2e395fbe73b56e0a387bd64222e831fd610270cd7ea250554\
                 9758bf75c05a994a6d034f65f8f0e6fdcaeab1a34d4a6b4b636e070a38bce737"
            )
        );
    }

    #[test]
    fn aes_cbc_matches_sp800_38a() {
        // F.2.1 CBC-AES128.Encrypt, first two blocks, plus PKCS#7 padding.
        let key = hex("2b7e151628aed2a6abf7158809cf4f3c");
        let iv = hex("000102030405060708090a0b0c0d0e0f");
        let pt = hex("6bc1bee22e409f96e93d7e117393172aae2d8a571e03ac9c9eb76fac45af8e51");
        let ct = aes_cbc(true, &key, &iv, &pt).expect("encrypt");
        assert_eq!(
            &ct[..32],
            &hex("7649abac8119b246cee98e9b12e9197d5086cb9b507219ee95db113a917678b2")[..]
        );
        assert_eq!(ct.len(), 48);
        assert_eq!(aes_cbc(false, &key, &iv, &ct).expect("decrypt"), pt);
        assert!(aes_cbc(false, &key, &iv, &ct[..31]).is_err());
        assert!(aes_cbc(true, &key[..15], &iv, &pt).is_err());
        // AES-256 (F.2.5).
        let key = hex("603deb1015ca71be2b73aef0857d77811f352c073b6108d72d9810a30914dff4");
        let ct = aes_cbc(true, &key, &iv, &pt[..16]).expect("encrypt");
        assert_eq!(&ct[..16], &hex("f58c4c04d6e5f1ba779eabfb5f7bfbd6")[..]);
    }

    #[test]
    fn aes_ctr_matches_sp800_38a() {
        // F.5.1 CTR-AES128.Encrypt.
        let key = hex("2b7e151628aed2a6abf7158809cf4f3c");
        let ctr = hex("f0f1f2f3f4f5f6f7f8f9fafbfcfdfeff");
        let pt = hex("6bc1bee22e409f96e93d7e117393172aae2d8a571e03ac9c9eb76fac45af8e51");
        let ct = aes_ctr(&key, &ctr, 128, &pt).expect("ctr");
        assert_eq!(
            ct,
            hex("874d6191b620e3261bef6864990db6ce9806f66b7970fdff8617187bb9fffdff")
        );
        assert_eq!(aes_ctr(&key, &ctr, 128, &ct).expect("ctr"), pt);
        // A 1-bit counter allows only two blocks.
        assert!(aes_ctr(&key, &ctr, 1, &[0; 48]).is_err());
        assert!(aes_ctr(&key, &ctr, 0, &pt).is_err());
    }

    #[test]
    fn aes_gcm_matches_gcm_spec_vectors() {
        // McGrew & Viega test case 4 (AES-128, 96-bit IV, AAD).
        let key = hex("feffe9928665731c6d6a8f9467308308");
        let iv = hex("cafebabefacedbaddecaf888");
        let pt = hex(
            "d9313225f88406e5a55909c5aff5269a86a7a9531534f7da2e4c303d8a318a72\
                      1c3c0c95956809532fcf0e2449a6b525b16aedf5aa0de657ba637b39",
        );
        let aad = hex("feedfacedeadbeeffeedfacedeadbeefabaddad2");
        let out = aes_gcm(true, &key, &iv, &pt, &aad, 128).expect("seal");
        let (ct, tag) = out.split_at(pt.len());
        assert_eq!(
            ct,
            &hex(
                "42831ec2217774244b7221b784d0d49ce3aa212f2c02a4e035c17e2329aca12e\
                  21d514b25466931c7d8f6a5aac84aa051ba30b396a0aac973d58e091"
            )[..]
        );
        assert_eq!(tag, &hex("5bc94fbc3221a5db94fae95ae7121a47")[..]);
        assert_eq!(
            aes_gcm(false, &key, &iv, &out, &aad, 128).expect("open"),
            pt
        );
        // Truncated tags.
        let short = aes_gcm(true, &key, &iv, &pt, &aad, 96).expect("seal");
        assert_eq!(short.len(), pt.len() + 12);
        assert_eq!(
            aes_gcm(false, &key, &iv, &short, &aad, 96).expect("open"),
            pt
        );
        let mut bad = short.clone();
        let last = bad.len() - 1;
        bad[last] ^= 1;
        assert!(aes_gcm(false, &key, &iv, &bad, &aad, 96).is_err());
        let mut bad = out.clone();
        bad[0] ^= 1;
        assert!(aes_gcm(false, &key, &iv, &bad, &aad, 128).is_err());
        // Other IV lengths and key sizes (GCM spec test cases 6 and 9).
        let iv60 = hex(
            "9313225df88406e555909c5aff5269aa6a7a9538534f7da1e4c303d2a318a728                        c3c0c95156809539fcf0e2429a6b525416aedbf5a0de6a57a637b39b",
        );
        let out = aes_gcm(true, &key, &iv60, &pt, &aad, 128).expect("seal");
        assert_eq!(
            &out[pt.len()..],
            &hex("619cc5aefffe0bfa462af43c1699d050")[..]
        );
        let key192 = hex("feffe9928665731c6d6a8f9467308308feffe9928665731c");
        let out = aes_gcm(true, &key192, &iv, &pt, &aad, 128).expect("seal");
        assert_eq!(
            &out[pt.len()..],
            &hex("2519498e80f1478f37ba55bd6d27618c")[..]
        );
        assert_eq!(
            aes_gcm(false, &key192, &iv, &out, &aad, 128).expect("open"),
            pt
        );
        assert!(aes_gcm(true, &key, &[], &pt, &aad, 128).is_err());
        assert!(aes_gcm(false, &key, &iv, &[1, 2], &aad, 128).is_err());
    }

    #[test]
    fn aes_cbc_rejects_bad_padding() {
        let key = [7u8; 16];
        let iv = [9u8; 16];
        // Encrypts one raw block (no padding added) so the decrypted last
        // block is `last`.
        let raw = |last: [u8; 16]| {
            let mut b = last;
            for (x, v) in b.iter_mut().zip(iv) {
                *x ^= v;
            }
            Aes::new(&key).expect("key").encrypt(&mut b);
            b
        };
        let ok = |last: [u8; 16]| aes_cbc(false, &key, &iv, &raw(last));
        assert_eq!(ok([16; 16]), Ok(Vec::new()));
        let mut one = [0u8; 16];
        one[15] = 1;
        assert_eq!(ok(one).map(|v| v.len()), Ok(15));
        let mut three = [5u8; 16];
        three[13..].copy_from_slice(&[3, 3, 3]);
        assert_eq!(ok(three).map(|v| v.len()), Ok(13));
        for bad in [[0u8; 16], [17u8; 16]] {
            assert_eq!(ok(bad), Err(CryptoError::Operation("bad padding")));
        }
        let mut uneven = [3u8; 16];
        uneven[14] = 2;
        assert_eq!(ok(uneven), Err(CryptoError::Operation("bad padding")));
        let mut sixteen = [16u8; 16];
        sixteen[0] = 15;
        assert_eq!(ok(sixteen), Err(CryptoError::Operation("bad padding")));
        assert!(aes_cbc(false, &key, &iv, &[]).is_err());
    }

    #[test]
    fn aes_ctr_wraps_only_the_counter_bits() {
        let key = hex("2b7e151628aed2a6abf7158809cf4f3c");
        let ctr = hex("000102030405060708090a0b0c0d0eff");
        let mut wrapped = ctr.clone();
        wrapped[15] = 0;
        let block = |c: &[u8]| aes_ctr(&key, c, 128, &[0; 16]).expect("ctr");
        let mut expected = block(&ctr);
        expected.extend(block(&wrapped));
        // An 8-bit counter: 0xff + 1 wraps to 0x00 without carrying.
        assert_eq!(aes_ctr(&key, &ctr, 8, &[0; 32]), Ok(expected));
        // A 128-bit counter carries into the next byte.
        let mut carried = ctr.clone();
        carried[15] = 0;
        carried[14] = 0x0f;
        assert_eq!(
            aes_ctr(&key, &ctr, 128, &[0; 32]).expect("ctr")[16..],
            block(&carried)[..]
        );
        // 2^8 blocks fit an 8-bit counter, one more does not.
        assert!(aes_ctr(&key, &ctr, 8, &[0; 256 * 16]).is_ok());
        assert!(aes_ctr(&key, &ctr, 8, &[0; 256 * 16 + 1]).is_err());
        assert!(aes_ctr(&key, &ctr, 129, &[0; 16]).is_err());
        assert!(aes_ctr(&key, &ctr[..15], 64, &[0; 16]).is_err());
    }

    #[test]
    fn aes_gcm_matches_gcm_spec_zero_vectors() {
        // McGrew & Viega test cases 1 and 2 (all-zero key and IV).
        let key = [0u8; 16];
        let iv = [0u8; 12];
        assert_eq!(
            aes_gcm(true, &key, &iv, &[], &[], 128),
            Ok(hex("58e2fccefa7e3061367f1d57a4e7455a"))
        );
        assert_eq!(
            aes_gcm(true, &key, &iv, &[0; 16], &[], 128),
            Ok(hex(
                "0388dace60b6a392f328c2b971b2fe78ab6e47d42cec13bdf53a67b21257bddf"
            ))
        );
        // A 32-bit tag is the first four bytes of the full one.
        assert_eq!(
            aes_gcm(true, &key, &iv, &[0; 16], &[], 32),
            Ok(hex("0388dace60b6a392f328c2b971b2fe78ab6e47d4"))
        );
        assert!(aes_gcm(true, &key, &iv, &[], &[], 48).is_err());
    }

    #[test]
    fn aes_kw_matches_rfc_3394() {
        // 4.1: 128 bits of key data with a 128-bit KEK.
        let kek = hex("000102030405060708090A0B0C0D0E0F");
        let data = hex("00112233445566778899AABBCCDDEEFF");
        let wrapped = aes_kw(true, &kek, &data).expect("wrap");
        assert_eq!(
            wrapped,
            hex("1FA68B0A8112B447AEF34BD8FB5A7B829D3E862371D2CFE5")
        );
        assert_eq!(aes_kw(false, &kek, &wrapped).expect("unwrap"), data);
        let mut bad = wrapped.clone();
        bad[3] ^= 1;
        assert!(aes_kw(false, &kek, &bad).is_err());
        assert!(aes_kw(true, &kek, &data[..12]).is_err());
    }

    #[test]
    fn pbkdf2_matches_rfc_6070() {
        assert_eq!(
            pbkdf2(Hash::Sha1, b"password", b"salt", 2, 160).expect("pbkdf2"),
            hex("ea6c014dc72d6f8ccd1ed92ace1d41f0d8de8957")
        );
        assert_eq!(
            pbkdf2(Hash::Sha1, b"password", b"salt", 4096, 160).expect("pbkdf2"),
            hex("4b007901b765489abead49d926f721d065a429c1")
        );
        assert!(pbkdf2(Hash::Sha256, b"p", b"s", 0, 256).is_err());
        assert!(pbkdf2(Hash::Sha256, b"p", b"s", 1, 7).is_err());
    }

    #[test]
    fn hkdf_matches_rfc_5869() {
        // Test case 1.
        let ikm = hex("0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b");
        let salt = hex("000102030405060708090a0b0c");
        let info = hex("f0f1f2f3f4f5f6f7f8f9");
        assert_eq!(
            hkdf(Hash::Sha256, &ikm, &salt, &info, 42 * 8).expect("hkdf"),
            hex(
                "3cb25f25faacd57a90434f64d0362f2a2d2d0a90cf1a5a4c5db02d56ecc4c5bf\
                 34007208d5b887185865"
            )
        );
        assert!(hkdf(Hash::Sha256, &ikm, &salt, &info, 256 * 32 * 8).is_err());
        assert_eq!(
            hkdf(Hash::Sha256, &ikm, &salt, &info, 0).expect("empty"),
            b""
        );
    }

    #[test]
    fn random_values_and_uuids() {
        let mut a = [0u8; 32];
        let mut b = [0u8; 32];
        fill_random(&mut a).expect("rng");
        fill_random(&mut b).expect("rng");
        assert_ne!(a, b);
        let u = random_uuid().expect("uuid");
        assert_eq!(u.len(), 36);
        assert_eq!(&u[14..15], "4");
        assert!(matches!(&u[19..20], "8" | "9" | "a" | "b"));
    }
}
