//! Asymmetric Web Crypto algorithms: RSASSA-PKCS1-v1_5, RSA-PSS, RSA-OAEP,
//! ECDSA and ECDH (P-256, P-384, P-521), Ed25519 and X25519.
//!
//! Keys cross the script boundary in one canonical encoding: a private key
//! is its PKCS #8 `PrivateKeyInfo` DER, a public key its X.509
//! `SubjectPublicKeyInfo` DER. Every import is decoded strictly (malformed
//! DER, a wrong algorithm identifier or curve, an invalid point or an
//! inconsistent key are a `DataError`) and re-encoded, so exports are
//! canonical; operations decode the stored form again.
//!
//! The arithmetic comes from the RustCrypto `rsa`, `p256`/`p384`/`p521`
//! (`ecdsa`, `ecdh`) crates and from `ed25519-dalek`/`x25519-dalek`, all
//! pure Rust with constant-time secret-dependent code paths. RSA private
//! operations are blinded. ECDSA signatures are deterministic (RFC 6979).
//! Ed25519 verification is the strict variant (small-order keys and `R`
//! values and non-canonical `S` are rejected), as Web Crypto requires.

use pkcs8::der::asn1::{BitStringRef, OctetStringRef};
use pkcs8::der::{Decode, Encode};
use pkcs8::{EncodePrivateKey, PrivateKeyInfoRef};
use rsa::pkcs1::{DecodeRsaPrivateKey, DecodeRsaPublicKey, EncodeRsaPrivateKey};
use rsa::traits::PublicKeyParts;
use spki::{EncodePublicKey, ObjectIdentifier, SubjectPublicKeyInfoRef};

use super::{CResult, CryptoError, Hash};

const RSA_ENCRYPTION: ObjectIdentifier = ObjectIdentifier::new_unwrap("1.2.840.113549.1.1.1");
const EC_PUBLIC_KEY: ObjectIdentifier = ObjectIdentifier::new_unwrap("1.2.840.10045.2.1");
const EC_DH: ObjectIdentifier = ObjectIdentifier::new_unwrap("1.3.132.1.12");
const ED25519_OID: ObjectIdentifier = ObjectIdentifier::new_unwrap("1.3.101.112");
const X25519_OID: ObjectIdentifier = ObjectIdentifier::new_unwrap("1.3.101.110");

/// Smallest and largest RSA modulus accepted (bits).
pub const RSA_MIN_BITS: u32 = 1024;
/// See [`RSA_MIN_BITS`]; also bounds key generation time.
pub const RSA_MAX_BITS: u32 = 8192;

/// A NIST curve.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Curve {
    /// P-256 (secp256r1).
    P256,
    /// P-384 (secp384r1).
    P384,
    /// P-521 (secp521r1).
    P521,
}

impl Curve {
    /// Parses a Web Crypto `namedCurve` (case-sensitive).
    pub fn from_name(name: &str) -> Option<Curve> {
        match name {
            "P-256" => Some(Curve::P256),
            "P-384" => Some(Curve::P384),
            "P-521" => Some(Curve::P521),
            _ => None,
        }
    }

    /// Size of a field element / scalar in bytes.
    pub fn field_len(self) -> usize {
        match self {
            Curve::P256 => 32,
            Curve::P384 => 48,
            Curve::P521 => 66,
        }
    }

    fn oid(self) -> ObjectIdentifier {
        match self {
            Curve::P256 => ObjectIdentifier::new_unwrap("1.2.840.10045.3.1.7"),
            Curve::P384 => ObjectIdentifier::new_unwrap("1.3.132.0.34"),
            Curve::P521 => ObjectIdentifier::new_unwrap("1.3.132.0.35"),
        }
    }
}

/// The key family of an algorithm (what its keys look like).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Family {
    /// RSASSA-PKCS1-v1_5, RSA-PSS, RSA-OAEP.
    Rsa,
    /// ECDSA or ECDH on a curve; `true` for ECDH (which also accepts the
    /// `id-ecDH` algorithm identifier).
    Ec(Curve, bool),
    /// Ed25519.
    Ed25519,
    /// X25519.
    X25519,
}

/// An RSA signature padding.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RsaPadding {
    /// RSASSA-PKCS1-v1_5.
    Pkcs1,
    /// RSA-PSS with this salt length in bytes.
    Pss(usize),
}

/// Whether a key is the public or the private half.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyType {
    /// SPKI-encoded.
    Public,
    /// PKCS #8-encoded.
    Private,
}

fn data_err(_: impl Sized) -> CryptoError {
    CryptoError::Data("invalid key data")
}

const fn op_err(m: &'static str) -> impl Fn(rsa::Error) -> CryptoError {
    move |_| CryptoError::Operation(m)
}

macro_rules! with_curve {
    ($curve:expr, $m:ident => $body:expr) => {
        match $curve {
            Curve::P256 => {
                use p256 as $m;
                $body
            }
            Curve::P384 => {
                use p384 as $m;
                $body
            }
            Curve::P521 => {
                use p521 as $m;
                $body
            }
        }
    };
}

macro_rules! with_digest {
    ($hash:expr, $d:ident => $body:expr) => {
        match $hash {
            Hash::Sha1 => {
                type $d = sha1::Sha1;
                $body
            }
            Hash::Sha256 => {
                type $d = sha2::Sha256;
                $body
            }
            Hash::Sha384 => {
                type $d = sha2::Sha384;
                $body
            }
            Hash::Sha512 => {
                type $d = sha2::Sha512;
                $body
            }
        }
    };
}

// ------------------------------------------------------------ DER helpers

fn spki_of(der: &[u8]) -> CResult<SubjectPublicKeyInfoRef<'_>> {
    SubjectPublicKeyInfoRef::from_der(der).map_err(data_err)
}

fn pkcs8_of(der: &[u8]) -> CResult<PrivateKeyInfoRef<'_>> {
    PrivateKeyInfoRef::from_der(der).map_err(data_err)
}

fn bit_string(spki: &SubjectPublicKeyInfoRef<'_>) -> CResult<Vec<u8>> {
    spki.subject_public_key
        .as_bytes()
        .map(<[u8]>::to_vec)
        .ok_or(CryptoError::Data("invalid public key bit string"))
}

/// An `AlgorithmIdentifier` without parameters (RFC 8410 keys).
fn okp_oid(family: Family) -> ObjectIdentifier {
    if family == Family::Ed25519 {
        ED25519_OID
    } else {
        X25519_OID
    }
}

fn okp_spki(family: Family, public: &[u8; 32]) -> CResult<Vec<u8>> {
    let spki = spki::SubjectPublicKeyInfo {
        algorithm: spki::AlgorithmIdentifierRef {
            oid: okp_oid(family),
            parameters: None,
        },
        subject_public_key: BitStringRef::new(0, public).map_err(data_err)?,
    };
    spki.to_der().map_err(data_err)
}

fn okp_pkcs8(family: Family, seed: &[u8; 32]) -> CResult<Vec<u8>> {
    let inner = OctetStringRef::new(seed)
        .map_err(data_err)?
        .to_der()
        .map_err(data_err)?;
    let info = PrivateKeyInfoRef::new(
        spki::AlgorithmIdentifierRef {
            oid: okp_oid(family),
            parameters: None,
        },
        OctetStringRef::new(&inner).map_err(data_err)?,
    );
    info.to_der().map_err(data_err)
}

fn okp_public_of_seed(family: Family, seed: &[u8; 32]) -> [u8; 32] {
    if family == Family::Ed25519 {
        ed25519_dalek::SigningKey::from_bytes(seed)
            .verifying_key()
            .to_bytes()
    } else {
        x25519_dalek::PublicKey::from(&x25519_dalek::StaticSecret::from(*seed)).to_bytes()
    }
}

fn okp_seed(der: &[u8], family: Family) -> CResult<[u8; 32]> {
    let info = pkcs8_of(der)?;
    if info.algorithm.oid != okp_oid(family) || info.algorithm.parameters.is_some() {
        return Err(CryptoError::Data("the key is not for this algorithm"));
    }
    let inner = <&OctetStringRef>::from_der(info.private_key.as_bytes()).map_err(data_err)?;
    inner
        .as_bytes()
        .try_into()
        .map_err(|_| CryptoError::Data("the private key must be 32 bytes"))
}

fn okp_public(der: &[u8], family: Family) -> CResult<[u8; 32]> {
    let spki = spki_of(der)?;
    if spki.algorithm.oid != okp_oid(family) || spki.algorithm.parameters.is_some() {
        return Err(CryptoError::Data("the key is not for this algorithm"));
    }
    bit_string(&spki)?
        .as_slice()
        .try_into()
        .map_err(|_| CryptoError::Data("the public key must be 32 bytes"))
}

fn ec_check_spki_alg(spki: &SubjectPublicKeyInfoRef<'_>, curve: Curve, ecdh: bool) -> CResult<()> {
    let oid = spki.algorithm.oid;
    if oid != EC_PUBLIC_KEY && !(ecdh && oid == EC_DH) {
        return Err(CryptoError::Data("the key is not an EC key"));
    }
    match spki.algorithm.parameters_oid() {
        Ok(c) if c == curve.oid() => Ok(()),
        _ => Err(CryptoError::Data("the key is not on the requested curve")),
    }
}

fn ec_check_pkcs8_alg(info: &PrivateKeyInfoRef<'_>, curve: Curve, ecdh: bool) -> CResult<()> {
    let oid = info.algorithm.oid;
    if oid != EC_PUBLIC_KEY && !(ecdh && oid == EC_DH) {
        return Err(CryptoError::Data("the key is not an EC key"));
    }
    match info.algorithm.parameters_oid() {
        Ok(c) if c == curve.oid() => Ok(()),
        _ => Err(CryptoError::Data("the key is not on the requested curve")),
    }
}

/// The SEC 1 uncompressed point of an EC public key (SPKI).
fn ec_point(der: &[u8], curve: Curve) -> CResult<Vec<u8>> {
    let spki = spki_of(der)?;
    let bytes = bit_string(&spki)?;
    with_curve!(curve, m => {
        let pk = m::PublicKey::from_sec1_bytes(&bytes).map_err(data_err)?;
        Ok(pk.uncompressed())
    })
}

/// Uncompressed SEC 1 encoding of a curve's public key type.
trait EcUncompressed {
    fn uncompressed(&self) -> Vec<u8>;
}

macro_rules! impl_uncompressed {
    ($($m:ident),*) => {$(
        impl EcUncompressed for $m::PublicKey {
            fn uncompressed(&self) -> Vec<u8> {
                use $m::elliptic_curve::sec1::ToSec1Point;
                self.to_sec1_point(false).as_bytes().to_vec()
            }
        }
    )*};
}
impl_uncompressed!(p256, p384, p521);

fn rsa_public_of(der: &[u8]) -> CResult<rsa::PublicKey> {
    let spki = spki_of(der)?;
    if spki.algorithm.oid != RSA_ENCRYPTION {
        return Err(CryptoError::Data("the key is not an RSA key"));
    }
    rsa::PublicKey::from_pkcs1_der(&bit_string(&spki)?).map_err(data_err)
}

fn rsa_private_of(der: &[u8]) -> CResult<rsa::PrivateKey> {
    let info = pkcs8_of(der)?;
    if info.algorithm.oid != RSA_ENCRYPTION {
        return Err(CryptoError::Data("the key is not an RSA key"));
    }
    rsa::PrivateKey::from_pkcs1_der(info.private_key.as_bytes()).map_err(data_err)
}

fn rsa_spki(key: &rsa::PublicKey) -> CResult<Vec<u8>> {
    Ok(key.to_public_key_der().map_err(data_err)?.into_vec())
}

fn rsa_pkcs8(key: &rsa::PrivateKey) -> CResult<Vec<u8>> {
    Ok(key.to_pkcs8_der().map_err(data_err)?.as_bytes().to_vec())
}

// ------------------------------------------------------------ generateKey

/// A generated key pair: `(PKCS #8 private key, SPKI public key)`.
pub type KeyPair = (Vec<u8>, Vec<u8>);

fn rng() -> getrandom::SysRng {
    getrandom::SysRng
}

/// `generateKey`. For RSA, `modulus_bits` and `exponent` (big-endian)
/// give the key size and public exponent.
pub fn generate(family: Family, modulus_bits: u32, exponent: &[u8]) -> CResult<KeyPair> {
    match family {
        Family::Rsa => {
            if !(RSA_MIN_BITS..=RSA_MAX_BITS).contains(&modulus_bits)
                || !modulus_bits.is_multiple_of(8)
            {
                return Err(CryptoError::Operation(
                    "the RSA modulus length must be a multiple of 8 from 1024 to 8192 bits",
                ));
            }
            let e = exponent_u64(exponent)
                .filter(|&e| e == 3 || e == 65537)
                .ok_or(CryptoError::Operation(
                    "the RSA public exponent must be 3 or 65537",
                ))?;
            let key = rsa::PrivateKey::new_with_exp(
                &mut rng(),
                modulus_bits as usize,
                rsa::BoxedUint::from(e),
            )
            .map_err(op_err("RSA key generation failed"))?;
            Ok((rsa_pkcs8(&key)?, rsa_spki(&key.to_public_key())?))
        }
        Family::Ec(curve, _) => with_curve!(curve, m => {
            use m::elliptic_curve::Generate;
            let secret = m::SecretKey::try_generate_from_rng(&mut rng())
                .map_err(|_| CryptoError::Operation("the system random number generator failed"))?;
            let private = secret
                .to_pkcs8_der()
                .map_err(|_| CryptoError::Operation("EC key encoding failed"))?
                .as_bytes()
                .to_vec();
            let public = secret
                .public_key()
                .to_public_key_der()
                .map_err(|_| CryptoError::Operation("EC key encoding failed"))?
                .into_vec();
            Ok((private, public))
        }),
        Family::Ed25519 | Family::X25519 => {
            let mut seed = [0u8; 32];
            super::fill_random(&mut seed)?;
            let public = okp_public_of_seed(family, &seed);
            let pair = (okp_pkcs8(family, &seed)?, okp_spki(family, &public)?);
            seed.fill(0);
            Ok(pair)
        }
    }
}

fn exponent_u64(bytes: &[u8]) -> Option<u64> {
    let start = bytes.iter().position(|&b| b != 0).unwrap_or(bytes.len());
    let b = &bytes[start..];
    if b.len() > 8 {
        return None;
    }
    Some(b.iter().fold(0u64, |acc, &x| (acc << 8) | u64::from(x)))
}

// ------------------------------------------------------------ importKey

/// A key format with a binary encoding.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    /// `raw` (EC points, Ed25519/X25519 public keys).
    Raw,
    /// `spki`.
    Spki,
    /// `pkcs8`.
    Pkcs8,
}

/// `importKey` in the `raw`, `spki` or `pkcs8` format: the key's type and
/// canonical encoding.
pub fn import(family: Family, format: Format, data: &[u8]) -> CResult<(KeyType, Vec<u8>)> {
    match (family, format) {
        (Family::Rsa, Format::Spki) => Ok((KeyType::Public, rsa_spki(&rsa_public_of(data)?)?)),
        (Family::Rsa, Format::Pkcs8) => Ok((KeyType::Private, rsa_pkcs8(&rsa_private_of(data)?)?)),
        (Family::Rsa, Format::Raw) => Err(CryptoError::NotSupported(
            "RSA keys cannot be imported in the raw format",
        )),
        (Family::Ec(curve, ecdh), Format::Spki) => {
            let spki = spki_of(data)?;
            ec_check_spki_alg(&spki, curve, ecdh)?;
            let point = bit_string(&spki)?;
            Ok((KeyType::Public, ec_spki_from_point(curve, &point)?))
        }
        (Family::Ec(curve, _), Format::Raw) => {
            Ok((KeyType::Public, ec_spki_from_point(curve, data)?))
        }
        (Family::Ec(curve, ecdh), Format::Pkcs8) => {
            let info = pkcs8_of(data)?;
            ec_check_pkcs8_alg(&info, curve, ecdh)?;
            with_curve!(curve, m => {
                let secret = m::SecretKey::from_sec1_der(info.private_key.as_bytes())
                    .map_err(data_err)?;
                let der = secret.to_pkcs8_der().map_err(data_err)?;
                Ok((KeyType::Private, der.as_bytes().to_vec()))
            })
        }
        (Family::Ed25519 | Family::X25519, Format::Spki) => {
            let public = okp_public(data, family)?;
            Ok((KeyType::Public, okp_spki(family, &public)?))
        }
        (Family::Ed25519 | Family::X25519, Format::Raw) => {
            let public: [u8; 32] = data
                .try_into()
                .map_err(|_| CryptoError::Data("the public key must be 32 bytes"))?;
            Ok((KeyType::Public, okp_spki(family, &public)?))
        }
        (Family::Ed25519 | Family::X25519, Format::Pkcs8) => {
            let mut seed = okp_seed(data, family)?;
            let der = okp_pkcs8(family, &seed);
            seed.fill(0);
            Ok((KeyType::Private, der?))
        }
    }
}

fn ec_spki_from_point(curve: Curve, point: &[u8]) -> CResult<Vec<u8>> {
    with_curve!(curve, m => {
        let pk = m::PublicKey::from_sec1_bytes(point).map_err(data_err)?;
        Ok(pk.to_public_key_der().map_err(data_err)?.into_vec())
    })
}

/// JWK members of a key, base64url-decoded, in a fixed order per family:
/// RSA `n e d p q dp dq qi`, EC `x y d`, OKP `x d`. Absent members are
/// `None`.
pub type JwkParts = Vec<Option<Vec<u8>>>;

fn part(parts: &JwkParts, i: usize) -> Option<&[u8]> {
    parts.get(i).and_then(|p| p.as_deref())
}

fn uint(b: &[u8]) -> CResult<rsa::pkcs1::UintRef<'_>> {
    rsa::pkcs1::UintRef::new(b).map_err(data_err)
}

fn strip(b: &[u8]) -> &[u8] {
    let start = b.iter().position(|&x| x != 0).unwrap_or(b.len());
    &b[start..]
}

/// `importKey` in the `jwk` format, from the decoded members (the script
/// side checks `kty`, `crv`, `alg`, `use`, `key_ops` and `ext`).
pub fn import_jwk(family: Family, parts: &JwkParts) -> CResult<(KeyType, Vec<u8>)> {
    let missing = || CryptoError::Data("a required JWK member is missing");
    match family {
        Family::Rsa => {
            let n = part(parts, 0).ok_or_else(missing)?;
            let e = part(parts, 1).ok_or_else(missing)?;
            let Some(d) = part(parts, 2) else {
                let der = rsa::pkcs1::RsaPublicKeyRef {
                    modulus: uint(n)?,
                    public_exponent: uint(e)?,
                }
                .to_der()
                .map_err(data_err)?;
                let key = rsa::PublicKey::from_pkcs1_der(&der).map_err(data_err)?;
                return Ok((KeyType::Public, rsa_spki(&key)?));
            };
            let mut crt = Vec::with_capacity(5);
            for i in 3..8 {
                crt.push(part(parts, i).ok_or_else(missing)?);
            }
            let der = rsa::pkcs1::RsaPrivateKeyRef {
                modulus: uint(n)?,
                public_exponent: uint(e)?,
                private_exponent: uint(d)?,
                prime1: uint(crt[0])?,
                prime2: uint(crt[1])?,
                exponent1: uint(crt[2])?,
                exponent2: uint(crt[3])?,
                coefficient: uint(crt[4])?,
                other_prime_infos: None,
            }
            .to_der()
            .map_err(data_err)?;
            let key = rsa::PrivateKey::from_pkcs1_der(&der).map_err(data_err)?;
            // The decoder derives the CRT values itself: the given ones
            // must agree with them.
            let canonical = key.to_pkcs1_der().map_err(data_err)?;
            let c =
                rsa::pkcs1::RsaPrivateKeyRef::from_der(canonical.as_bytes()).map_err(data_err)?;
            let same = [
                (c.exponent1.as_bytes(), crt[2]),
                (c.exponent2.as_bytes(), crt[3]),
                (c.coefficient.as_bytes(), crt[4]),
            ]
            .iter()
            .all(|(a, b)| super::constant_time_eq(strip(a), strip(b)));
            if !same {
                return Err(CryptoError::Data("the JWK CRT parameters are inconsistent"));
            }
            Ok((KeyType::Private, rsa_pkcs8(&key)?))
        }
        Family::Ec(curve, _) => {
            let n = curve.field_len();
            let x = part(parts, 0).ok_or_else(missing)?;
            let y = part(parts, 1).ok_or_else(missing)?;
            if x.len() != n || y.len() != n {
                return Err(CryptoError::Data(
                    "the JWK coordinates have the wrong length",
                ));
            }
            let mut point = Vec::with_capacity(1 + 2 * n);
            point.push(4);
            point.extend_from_slice(x);
            point.extend_from_slice(y);
            let spki = ec_spki_from_point(curve, &point)?;
            let Some(d) = part(parts, 2) else {
                return Ok((KeyType::Public, spki));
            };
            if d.len() != n {
                return Err(CryptoError::Data(
                    "the JWK private key has the wrong length",
                ));
            }
            with_curve!(curve, m => {
                let secret = m::SecretKey::from_slice(d).map_err(data_err)?;
                if secret.public_key().uncompressed() != point {
                    return Err(CryptoError::Data("the JWK public and private keys do not match"));
                }
                let der = secret.to_pkcs8_der().map_err(data_err)?;
                Ok((KeyType::Private, der.as_bytes().to_vec()))
            })
        }
        Family::Ed25519 | Family::X25519 => {
            let x: [u8; 32] = part(parts, 0)
                .ok_or_else(missing)?
                .try_into()
                .map_err(|_| CryptoError::Data("the JWK 'x' member must be 32 bytes"))?;
            let Some(d) = part(parts, 1) else {
                return Ok((KeyType::Public, okp_spki(family, &x)?));
            };
            let mut seed: [u8; 32] = d
                .try_into()
                .map_err(|_| CryptoError::Data("the JWK 'd' member must be 32 bytes"))?;
            let matches = okp_public_of_seed(family, &seed) == x;
            let der = okp_pkcs8(family, &seed);
            seed.fill(0);
            if !matches {
                return Err(CryptoError::Data(
                    "the JWK public and private keys do not match",
                ));
            }
            Ok((KeyType::Private, der?))
        }
    }
}

// ------------------------------------------------------------ exportKey

/// `exportKey` in the `raw` format (public EC/OKP keys; the script side
/// handles `spki` and `pkcs8`, which are the stored forms).
pub fn export_raw(family: Family, der: &[u8]) -> CResult<Vec<u8>> {
    match family {
        Family::Ec(curve, _) => ec_point(der, curve),
        Family::Ed25519 | Family::X25519 => Ok(okp_public(der, family)?.to_vec()),
        Family::Rsa => Err(CryptoError::NotSupported(
            "RSA keys cannot be exported in the raw format",
        )),
    }
}

/// `exportKey` in the `jwk` format: the members in [`JwkParts`] order
/// (all present for the key's type).
pub fn export_jwk(family: Family, ty: KeyType, der: &[u8]) -> CResult<Vec<Vec<u8>>> {
    match (family, ty) {
        (Family::Rsa, KeyType::Public) => {
            let key = rsa_public_of(der)?;
            Ok(vec![
                strip(&key.n().to_be_bytes()).to_vec(),
                strip(&key.e().to_be_bytes()).to_vec(),
            ])
        }
        (Family::Rsa, KeyType::Private) => {
            let info = pkcs8_of(der)?;
            let k = rsa::pkcs1::RsaPrivateKeyRef::from_der(info.private_key.as_bytes())
                .map_err(data_err)?;
            Ok([
                k.modulus,
                k.public_exponent,
                k.private_exponent,
                k.prime1,
                k.prime2,
                k.exponent1,
                k.exponent2,
                k.coefficient,
            ]
            .iter()
            .map(|u| strip(u.as_bytes()).to_vec())
            .collect())
        }
        (Family::Ec(curve, _), KeyType::Public) => {
            let p = ec_point(der, curve)?;
            let n = curve.field_len();
            Ok(vec![p[1..1 + n].to_vec(), p[1 + n..].to_vec()])
        }
        (Family::Ec(curve, _), KeyType::Private) => {
            let info = pkcs8_of(der)?;
            with_curve!(curve, m => {
                let secret = m::SecretKey::from_sec1_der(info.private_key.as_bytes())
                    .map_err(data_err)?;
                let p = secret.public_key().uncompressed();
                let n = curve.field_len();
                Ok(vec![p[1..1 + n].to_vec(), p[1 + n..].to_vec(), secret.to_bytes().to_vec()])
            })
        }
        (Family::Ed25519 | Family::X25519, KeyType::Public) => {
            Ok(vec![okp_public(der, family)?.to_vec()])
        }
        (Family::Ed25519 | Family::X25519, KeyType::Private) => {
            let seed = okp_seed(der, family)?;
            Ok(vec![
                okp_public_of_seed(family, &seed).to_vec(),
                seed.to_vec(),
            ])
        }
    }
}

/// The SPKI public key of a PKCS #8 private key.
pub fn public_of(family: Family, der: &[u8]) -> CResult<Vec<u8>> {
    match family {
        Family::Rsa => rsa_spki(&rsa_private_of(der)?.to_public_key()),
        Family::Ec(curve, _) => {
            let info = pkcs8_of(der)?;
            with_curve!(curve, m => {
                let secret = m::SecretKey::from_sec1_der(info.private_key.as_bytes())
                    .map_err(data_err)?;
                Ok(secret.public_key().to_public_key_der().map_err(data_err)?.into_vec())
            })
        }
        Family::Ed25519 | Family::X25519 => {
            let seed = okp_seed(der, family)?;
            okp_spki(family, &okp_public_of_seed(family, &seed))
        }
    }
}

/// An RSA key's `modulusLength` (bits) and `publicExponent` (big-endian).
pub fn rsa_info(ty: KeyType, der: &[u8]) -> CResult<(u32, Vec<u8>)> {
    let (n, e) = match ty {
        KeyType::Public => {
            let k = rsa_public_of(der)?;
            (k.n().to_be_bytes(), k.e().to_be_bytes())
        }
        KeyType::Private => {
            let k = rsa_private_of(der)?;
            (k.n().to_be_bytes(), k.e().to_be_bytes())
        }
    };
    let n = strip(&n);
    let bits = n
        .first()
        .map_or(0, |&b| (n.len() as u32 - 1) * 8 + (8 - b.leading_zeros()));
    Ok((bits, strip(&e).to_vec()))
}

// ------------------------------------------------------------ operations

/// `sign` (`hash` is ignored for Ed25519; `padding` only applies to RSA).
pub fn sign(
    family: Family,
    hash: Hash,
    padding: RsaPadding,
    der: &[u8],
    data: &[u8],
) -> CResult<Vec<u8>> {
    match family {
        Family::Rsa => {
            let key = rsa_private_of(der).map_err(|_| CryptoError::Operation("invalid key"))?;
            let digest = super::digest(hash, data);
            let mut r = rng();
            with_digest!(hash, D => match padding {
                RsaPadding::Pkcs1 => key
                    .sign_with_rng(&mut r, rsa::Pkcs1v15Sign::new::<D>(), &digest)
                    .map_err(op_err("RSA signing failed")),
                RsaPadding::Pss(salt) => key
                    .sign_with_rng(&mut r, rsa::Pss::<D>::new_with_salt(salt), &digest)
                    .map_err(op_err("RSA-PSS signing failed (is the salt too long?)")),
            })
        }
        Family::Ec(curve, _) => {
            let info = pkcs8_of(der).map_err(|_| CryptoError::Operation("invalid key"))?;
            let digest = super::digest(hash, data);
            with_curve!(curve, m => {
                use m::ecdsa::signature::hazmat::PrehashSigner;
                let key = m::ecdsa::SigningKey::from_slice(
                    &m::SecretKey::from_sec1_der(info.private_key.as_bytes())
                        .map_err(|_| CryptoError::Operation("invalid key"))?
                        .to_bytes(),
                )
                .map_err(|_| CryptoError::Operation("invalid key"))?;
                let sig: m::ecdsa::Signature = key
                    .sign_prehash(&digest)
                    .map_err(|_| CryptoError::Operation("ECDSA signing failed"))?;
                Ok(sig.to_bytes().to_vec())
            })
        }
        Family::Ed25519 => {
            use ed25519_dalek::Signer;
            let mut seed =
                okp_seed(der, family).map_err(|_| CryptoError::Operation("invalid key"))?;
            let key = ed25519_dalek::SigningKey::from_bytes(&seed);
            seed.fill(0);
            Ok(key.sign(data).to_bytes().to_vec())
        }
        Family::X25519 => Err(CryptoError::NotSupported("X25519 keys cannot sign")),
    }
}

/// `verify`: whether `sig` is a valid signature of `data`.
pub fn verify(
    family: Family,
    hash: Hash,
    padding: RsaPadding,
    der: &[u8],
    sig: &[u8],
    data: &[u8],
) -> CResult<bool> {
    match family {
        Family::Rsa => {
            let key = rsa_public_of(der).map_err(|_| CryptoError::Operation("invalid key"))?;
            if sig.len() != key.size() {
                return Ok(false);
            }
            let digest = super::digest(hash, data);
            Ok(with_digest!(hash, D => match padding {
                RsaPadding::Pkcs1 => key.verify(rsa::Pkcs1v15Sign::new::<D>(), &digest, sig),
                RsaPadding::Pss(salt) => key.verify(rsa::Pss::<D>::new_with_salt(salt), &digest, sig),
            })
            .is_ok())
        }
        Family::Ec(curve, _) => {
            if sig.len() != 2 * curve.field_len() {
                return Ok(false);
            }
            let spki = spki_of(der).map_err(|_| CryptoError::Operation("invalid key"))?;
            let point = bit_string(&spki)?;
            let digest = super::digest(hash, data);
            with_curve!(curve, m => {
                use m::ecdsa::signature::hazmat::PrehashVerifier;
                let key = m::ecdsa::VerifyingKey::from_sec1_bytes(&point)
                    .map_err(|_| CryptoError::Operation("invalid key"))?;
                let Ok(sig) = m::ecdsa::Signature::from_slice(sig) else {
                    return Ok(false);
                };
                Ok(key.verify_prehash(&digest, &sig).is_ok())
            })
        }
        Family::Ed25519 => {
            let public =
                okp_public(der, family).map_err(|_| CryptoError::Operation("invalid key"))?;
            let Ok(sig) = <[u8; 64]>::try_from(sig) else {
                return Ok(false);
            };
            let Ok(key) = ed25519_dalek::VerifyingKey::from_bytes(&public) else {
                return Ok(false);
            };
            let sig = ed25519_dalek::Signature::from_bytes(&sig);
            Ok(key.verify_strict(data, &sig).is_ok())
        }
        Family::X25519 => Err(CryptoError::NotSupported("X25519 keys cannot verify")),
    }
}

/// RSA-OAEP `encrypt` (with the public key) or `decrypt` (with the
/// private key).
pub fn rsa_oaep(
    encrypt: bool,
    hash: Hash,
    der: &[u8],
    data: &[u8],
    label: &[u8],
) -> CResult<Vec<u8>> {
    let mut r = rng();
    let label = label.to_vec().into_boxed_slice();
    if encrypt {
        let key = rsa_public_of(der).map_err(|_| CryptoError::Operation("invalid key"))?;
        with_digest!(hash, D => key
            .encrypt(&mut r, rsa::Oaep::<D>::new_with_label(label), data)
            .map_err(op_err("RSA-OAEP encryption failed (is the data too long?)")))
    } else {
        let key = rsa_private_of(der).map_err(|_| CryptoError::Operation("invalid key"))?;
        with_digest!(hash, D => key
            .decrypt_blinded(&mut r, rsa::Oaep::<D>::new_with_label(label), data)
            .map_err(op_err("RSA-OAEP decryption failed")))
    }
}

/// ECDH / X25519 `deriveBits`: the full shared secret of `private_der`
/// (PKCS #8) and `public_der` (SPKI).
pub fn derive(family: Family, private_der: &[u8], public_der: &[u8]) -> CResult<Vec<u8>> {
    let bad = |_| CryptoError::Operation("invalid key");
    match family {
        Family::Ec(curve, _) => {
            let info = pkcs8_of(private_der).map_err(bad)?;
            let point = bit_string(&spki_of(public_der).map_err(bad)?)?;
            with_curve!(curve, m => {
                let secret = m::SecretKey::from_sec1_der(info.private_key.as_bytes())
                    .map_err(|_| CryptoError::Operation("invalid key"))?;
                let public = m::PublicKey::from_sec1_bytes(&point)
                    .map_err(|_| CryptoError::Operation("invalid key"))?;
                let shared = m::ecdh::diffie_hellman(secret.to_nonzero_scalar(), public.as_affine());
                Ok(shared.raw_secret_bytes().to_vec())
            })
        }
        Family::X25519 => {
            let mut seed = okp_seed(private_der, family).map_err(bad)?;
            let public = okp_public(public_der, family).map_err(bad)?;
            let secret = x25519_dalek::StaticSecret::from(seed);
            seed.fill(0);
            let shared = secret.diffie_hellman(&x25519_dalek::PublicKey::from(public));
            if !shared.was_contributory() {
                return Err(CryptoError::Operation(
                    "the X25519 shared secret is all zeros (small-order public key)",
                ));
            }
            Ok(shared.as_bytes().to_vec())
        }
        _ => Err(CryptoError::NotSupported("not a key agreement algorithm")),
    }
}

#[cfg(test)]
mod tests {
    //! Known-answer tests: RFC 6979 (ECDSA), RFC 8032 (Ed25519), RFC 7748
    //! (X25519), and RSA / ECDH / P-521 vectors produced by OpenSSL.

    use super::*;

    fn hex(s: &str) -> Vec<u8> {
        let s: String = s.chars().filter(|c| !c.is_whitespace()).collect();
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).expect("hex"))
            .collect()
    }

    const P256: Family = Family::Ec(Curve::P256, false);
    const P384_DH: Family = Family::Ec(Curve::P384, true);
    const P521: Family = Family::Ec(Curve::P521, false);

    const RSA_PKCS8: &str = "\
        30820276020100300d06092a864886f70d0101010500048202603082025c02010002818100b7d65bf0fcc3278b86b107\
        9fee8f1c51356cb839ebf4c008823141d10c86f4ede9e4675d1ffcaffabd25fd034f5fba0a05589bd12b7f6299d213da\
        db43c1f77256020da500d2b567fca6b2f3bd2ea6771db9a197c2f3f25a53daadada0be676ce5f701fa33c4829fe9acb7\
        42fff6219e4418ceb3d308a971899b8b8d986e9bf702030100010281810086da1d737756888996f2014fd624f076b9a3\
        d8b7d458230d9ac31b2e87ebef7b1e1947a14e3783b7804c7f7e9018fe551f7ad241eb9073f9b5da8eae4cd3d9f8ab6a\
        66fec2ab1824fcba2006898e33c403c8ad44695b8c9cf2c325ee30e7c131f118c58ba38f2d5dedb0a3e8e681a0f4aa27\
        6f1bcbb6c2dda560382952505981024100ee275afe9dfcb593b8ba84c46bcfb981a7a626d81dd980254a27e28072f315\
        520679a87f417ecb98ec3e4d8f10a69ce4ff3846f725f920729c559bb77a1988a1024100c59d0523fc7a286d6ebb0bfb\
        bdae0cc7d6856391607e9f5c90749a699a9babc561c5340d982ab8e811113c6ba3828eab62c84e09bf5ad7072b39f532\
        27c7e5970240659f1b7ffc704216e7c38735bd7f64fc034aadd6985e200549705d814c0b97f46958ee6266d331136ef3\
        62eb0242e63dfcfdc9a25a6cc4c0c31ef0944920ae210240656091638dc1c97da281d8baf3eb176969b71286611f7477\
        d32fce8b80a27df38b9dd47f68e1f9ec2bdd50c6d3a245b8ccbb7fb566729ebf71c090f6830bfccf02406012cec009b5\
        9d3b7b13db7d4e07e45670e810f4aa1a0f61b9d6eac4221675f326ff521c1d5cb71fe92b46623b6b0513229bcdc0da51\
        b2ed4cb6974672ea1cba";
    const RSA_SPKI: &str = "\
        30819f300d06092a864886f70d010101050003818d0030818902818100b7d65bf0fcc3278b86b1079fee8f1c51356cb8\
        39ebf4c008823141d10c86f4ede9e4675d1ffcaffabd25fd034f5fba0a05589bd12b7f6299d213dadb43c1f77256020d\
        a500d2b567fca6b2f3bd2ea6771db9a197c2f3f25a53daadada0be676ce5f701fa33c4829fe9acb742fff6219e4418ce\
        b3d308a971899b8b8d986e9bf70203010001";
    const RSA_PKCS1_SHA256_ABC: &str = "\
        0cbf744ac9817a344b7b7617d8587aaa52498d27f5b920b7b1860920fa7025c06dad121112059d2c74ebba44c9f8dac3\
        964561bb4b616e2a33c180365646d4096514d5affc36f8bea574d3c5636d0d40cd396a5121c79679fb44fb8ae2c09f50\
        718093d9548c4ae35b115a392b824b34d887dececab2d2294ff960d833cea1a7";
    const RSA_PSS_SHA256_SALT32_ABC: &str = "\
        6700201996f9f6579141fe7d9daca3ea74047cf0c43dbf4f16d1c78bb8c1a5d7b0e69d4fe941d9dbe56068dea25fdb54\
        7a453be195fafb9dc2c57479d1a7829bbda6bc68292191b619326ba7b4e8daf720d36ec8597db5bdb60384b4735c8b4d\
        945754ce31a2173663b0a5916e6d21095f85532a7d74d54669ac26d6cca99fd4";
    const RSA_OAEP_SHA256_LBL_SECRET: &str = "\
        3cdb931c927b94f471213763e145df4b2634b91ed065e13448e66b0cf47278484d2ba82b0bb4ab90c0a96647d0028487\
        2829cd45f3f8ae496bf2332b9f9adb251f362a91942d7c1089ea1f2fe347e9401a3ea23ac889e911342ccfb508094753\
        fcc7b737c853fc8a61f6cdb283cd6adfb3f4a554ba4407db248c9bed1a990af1";
    const P384_A_PKCS8: &str = "\
        3081b6020100301006072a8648ce3d020106052b8104002204819e30819b02010104301f5698e85ee83988f65bc6e549\
        4e193f6ffccdeed596e6e2644e38ad7924c1b78370c866aa6a15c66e631b94f49a5174a16403620004a2ec8f4ff55bfe\
        e05e518bed7b3782937b17ea746031fd788d5abc5fbcff6d6bdbd31ed5746cc7431fd3bff6bc8b47c40a0af9fc2bfb60\
        cd409167f7a564102ff068f17c3af8a1ba9a4b224f3bf6505d17532fd88f0ec1815a67a2eecfd9b01c";
    const P384_B_SPKI: &str = "\
        3076301006072a8648ce3d020106052b810400220362000465fc79b6ef916760f3ed767cc5049caf5dd499caab813340\
        831a9e9db3961fed8b0fe9e0072431da6d3522c99454993ce39040aeca97cf1d7817b9c9d3f2141382727ca66feefacf\
        ecbae7dfd7dc6ca703cb4461497dc1a11e7ad475b22a9b21";
    const P384_SHARED: &str = "\
        d4c339af3f41054a7f65d2ba5ccd170a5812f4b0419968a7b8ae69e16dd96713eaadd1f7da0ed6c4b4bff396a894485f";
    const P521_SPKI: &str = "\
        30819b301006072a8648ce3d020106052b81040023038186000401342b86a5162010329f3d44ccb7696cf435c4aa5203\
        e4a0016f2c54049305147af0e97797ee8eacee7d1c89ec3eed5dda84978265e3b2a62cc7a57365dd4eefb84500c650ac\
        0238eba11c1abf4c031331542a216402310737d4db561c2af6146af2c64c23423b29b03efacc8da0be3b47f81ea08636\
        c4f8afe384e24a338c80269eb9c5";
    const P521_SHA512_ABC: &str = "\
        000cb472be16120097b67d486f44aca5f95e8041c7792139dc8925771c2d20ec77d682ac3a5d12f10e79ea2284e99351\
        cb16c3c1bd8da59283e9f161d6048812de0100cf06b80f5f1613f8756c87ce166119805ff57b65e1e6b0cc1347480668\
        366c5900e65da9b0c047fe00021eb74982760edf8aecac7e7d54a3b8614b299071032704";

    #[test]
    fn rsa_matches_openssl() {
        let pkcs8 = hex(RSA_PKCS8);
        let spki = hex(RSA_SPKI);
        // Imports are canonical re-encodings: these round-trip unchanged.
        assert_eq!(
            import(Family::Rsa, Format::Pkcs8, &pkcs8),
            Ok((KeyType::Private, pkcs8.clone()))
        );
        assert_eq!(
            import(Family::Rsa, Format::Spki, &spki),
            Ok((KeyType::Public, spki.clone()))
        );
        assert_eq!(public_of(Family::Rsa, &pkcs8), Ok(spki.clone()));
        assert_eq!(rsa_info(KeyType::Public, &spki), Ok((1024, vec![1, 0, 1])));
        assert_eq!(
            rsa_info(KeyType::Private, &pkcs8),
            Ok((1024, vec![1, 0, 1]))
        );

        // RSASSA-PKCS1-v1_5 is deterministic.
        let sig = sign(Family::Rsa, Hash::Sha256, RsaPadding::Pkcs1, &pkcs8, b"abc").expect("sign");
        assert_eq!(sig, hex(RSA_PKCS1_SHA256_ABC));
        let v =
            |pad, sig: &[u8], data: &[u8]| verify(Family::Rsa, Hash::Sha256, pad, &spki, sig, data);
        assert_eq!(v(RsaPadding::Pkcs1, &sig, b"abc"), Ok(true));
        assert_eq!(v(RsaPadding::Pkcs1, &sig, b"abd"), Ok(false));
        assert_eq!(v(RsaPadding::Pkcs1, &sig[1..], b"abc"), Ok(false));

        // RSA-PSS: OpenSSL's signature with a 32-byte salt.
        let pss = hex(RSA_PSS_SHA256_SALT32_ABC);
        assert_eq!(v(RsaPadding::Pss(32), &pss, b"abc"), Ok(true));
        assert_eq!(v(RsaPadding::Pss(20), &pss, b"abc"), Ok(false));
        assert_eq!(v(RsaPadding::Pkcs1, &pss, b"abc"), Ok(false));
        let ours = sign(
            Family::Rsa,
            Hash::Sha256,
            RsaPadding::Pss(0),
            &pkcs8,
            b"abc",
        )
        .expect("pss");
        assert_eq!(v(RsaPadding::Pss(0), &ours, b"abc"), Ok(true));
        // A salt longer than the encoded message allows is an OperationError.
        assert!(matches!(
            sign(
                Family::Rsa,
                Hash::Sha512,
                RsaPadding::Pss(100),
                &pkcs8,
                b"abc"
            ),
            Err(CryptoError::Operation(_))
        ));

        // RSA-OAEP: OpenSSL's ciphertext with the label "lbl".
        let ct = hex(RSA_OAEP_SHA256_LBL_SECRET);
        assert_eq!(
            rsa_oaep(false, Hash::Sha256, &pkcs8, &ct, b"lbl"),
            Ok(b"secret".to_vec())
        );
        assert!(rsa_oaep(false, Hash::Sha256, &pkcs8, &ct, b"").is_err());
        assert!(rsa_oaep(false, Hash::Sha1, &pkcs8, &ct, b"lbl").is_err());
        let ct2 = rsa_oaep(true, Hash::Sha1, &spki, b"hello", b"").expect("encrypt");
        assert_eq!(
            rsa_oaep(false, Hash::Sha1, &pkcs8, &ct2, b""),
            Ok(b"hello".to_vec())
        );
        // Too long for a 1024-bit key with SHA-512 (128 - 2 * 64 - 2 < 0).
        assert!(rsa_oaep(true, Hash::Sha512, &spki, b"x", b"").is_err());

        // JWK round trip, and inconsistent CRT parameters.
        let parts: JwkParts = export_jwk(Family::Rsa, KeyType::Private, &pkcs8)
            .expect("jwk")
            .into_iter()
            .map(Some)
            .collect();
        assert_eq!(parts.len(), 8);
        assert_eq!(
            import_jwk(Family::Rsa, &parts),
            Ok((KeyType::Private, pkcs8.clone()))
        );
        let public: JwkParts = parts[..2].to_vec();
        assert_eq!(
            import_jwk(Family::Rsa, &public),
            Ok((KeyType::Public, spki.clone()))
        );
        let mut bad = parts.clone();
        if let Some(Some(dp)) = bad.get_mut(5) {
            dp[0] ^= 1;
        }
        assert!(matches!(
            import_jwk(Family::Rsa, &bad),
            Err(CryptoError::Data(_))
        ));
        let mut missing = parts;
        missing[7] = None;
        assert!(matches!(
            import_jwk(Family::Rsa, &missing),
            Err(CryptoError::Data(_))
        ));

        // Malformed and mismatched data.
        assert!(matches!(
            import(Family::Rsa, Format::Spki, &spki[1..]),
            Err(CryptoError::Data(_))
        ));
        assert!(matches!(
            import(Family::Rsa, Format::Spki, &pkcs8),
            Err(CryptoError::Data(_))
        ));
        assert!(matches!(
            import(Family::Rsa, Format::Raw, &spki),
            Err(CryptoError::NotSupported(_))
        ));
    }

    #[test]
    fn ecdsa_matches_rfc_6979_and_openssl() {
        // RFC 6979 A.2.5, P-256 with SHA-256, message "sample".
        let parts: JwkParts = [
            "60FED4BA255A9D31C961EB74C6356D68C049B8923B61FA6CE669622E60F29FB6",
            "7903FE1008B8BC99A41AE9E95628BC64F2F1B20C2D7E9F5177A3C294D4462299",
            "C9AFA9D845BA75166B5C215767B1D6934E50C3DB36E89B127B8A622B120F6721",
        ]
        .iter()
        .map(|h| Some(hex(h)))
        .collect();
        let (ty, private) = import_jwk(P256, &parts).expect("jwk");
        assert_eq!(ty, KeyType::Private);
        let sig = sign(P256, Hash::Sha256, RsaPadding::Pkcs1, &private, b"sample").expect("sign");
        assert_eq!(
            sig,
            hex(
                "EFD48B2AACB6A8FD1140DD9CD45E81D69D2C877B56AAF991C34D0EA84EAF3716\
                 F7CB1C942D657C41D436C7A1B6E29F65F3E900DBB9AFF4064DC4AB2F843ACDA8"
            )
        );
        let (_, public) = import_jwk(P256, &parts[..2].to_vec()).expect("jwk");
        assert_eq!(public_of(P256, &private), Ok(public.clone()));
        let v = |hash, sig: &[u8], data: &[u8]| {
            verify(P256, hash, RsaPadding::Pkcs1, &public, sig, data)
        };
        assert_eq!(v(Hash::Sha256, &sig, b"sample"), Ok(true));
        assert_eq!(v(Hash::Sha256, &sig, b"test"), Ok(false));
        assert_eq!(v(Hash::Sha384, &sig, b"sample"), Ok(false));
        assert_eq!(v(Hash::Sha256, &sig[..63], b"sample"), Ok(false));
        // Any hash works with any curve.
        let sig1 = sign(P256, Hash::Sha1, RsaPadding::Pkcs1, &private, b"sample").expect("sha1");
        assert_eq!(v(Hash::Sha1, &sig1, b"sample"), Ok(true));
        let jwk = export_jwk(P256, KeyType::Private, &private).expect("export");
        assert_eq!(
            jwk,
            parts
                .iter()
                .map(|p| p.clone().expect("part"))
                .collect::<Vec<_>>()
        );
        // The JWK private key must match its public key.
        let mut mismatched = parts.clone();
        mismatched[2] = Some(vec![1; 32]);
        assert!(matches!(
            import_jwk(P256, &mismatched),
            Err(CryptoError::Data(_))
        ));

        // P-521 / SHA-512 signature from OpenSSL (66-byte r and s).
        let spki = hex(P521_SPKI);
        assert_eq!(
            import(P521, Format::Spki, &spki),
            Ok((KeyType::Public, spki.clone()))
        );
        let sig = hex(P521_SHA512_ABC);
        let v = |sig: &[u8], data: &[u8]| {
            verify(P521, Hash::Sha512, RsaPadding::Pkcs1, &spki, sig, data)
        };
        assert_eq!(v(&sig, b"abc"), Ok(true));
        assert_eq!(v(&sig, b"abd"), Ok(false));
        let mut bad = sig.clone();
        bad[70] ^= 1;
        assert_eq!(v(&bad, b"abc"), Ok(false));
        // Compressed points are accepted and exported uncompressed.
        let raw = export_raw(P521, &spki).expect("raw");
        assert_eq!(raw.len(), 133);
        let mut compressed = vec![2 + (raw[132] & 1)];
        compressed.extend_from_slice(&raw[1..67]);
        assert_eq!(
            import(P521, Format::Raw, &compressed),
            Ok((KeyType::Public, spki.clone()))
        );
        // The curve must match.
        assert!(matches!(
            import(P256, Format::Spki, &spki),
            Err(CryptoError::Data(_))
        ));
        assert!(matches!(
            import(P521, Format::Raw, &raw[..132]),
            Err(CryptoError::Data(_))
        ));
    }

    #[test]
    fn ecdh_matches_openssl() {
        let a = hex(P384_A_PKCS8);
        let b = hex(P384_B_SPKI);
        let (ty, a_canonical) = import(P384_DH, Format::Pkcs8, &a).expect("pkcs8");
        assert_eq!(ty, KeyType::Private);
        assert_eq!(derive(P384_DH, &a_canonical, &b), Ok(hex(P384_SHARED)));
        // An ECDSA key on the same curve is the same key material.
        assert!(import(Family::Ec(Curve::P384, false), Format::Pkcs8, &a).is_ok());
        assert!(matches!(
            import(Family::Ec(Curve::P256, true), Format::Pkcs8, &a),
            Err(CryptoError::Data(_))
        ));
    }

    #[test]
    fn ed25519_matches_rfc_8032() {
        // Test 1 (empty message).
        let seed = hex("9d61b19deffd5a60ba844af492ec2cc44449c5697b326919703bac031cae7f60");
        let x = hex("d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a");
        let (_, private) =
            import_jwk(Family::Ed25519, &vec![Some(x.clone()), Some(seed)]).expect("jwk");
        let (_, public) = import(Family::Ed25519, Format::Raw, &x).expect("raw");
        let sig = sign(
            Family::Ed25519,
            Hash::Sha256,
            RsaPadding::Pkcs1,
            &private,
            b"",
        )
        .expect("sign");
        assert_eq!(
            sig,
            hex(
                "e5564300c360ac729086e2cc806e828a84877f1eb8e5d974d873e065224901555fb8821590a33bacc61e39701cf9b46bd25bf5f0595bbe24655141438e7a100b"
            )
        );
        let v = |key: &[u8], sig: &[u8], data: &[u8]| {
            verify(
                Family::Ed25519,
                Hash::Sha256,
                RsaPadding::Pkcs1,
                key,
                sig,
                data,
            )
        };
        assert_eq!(v(&public, &sig, b""), Ok(true));
        assert_eq!(v(&public, &sig, b"x"), Ok(false));
        assert_eq!(v(&public, &sig[..63], b""), Ok(false));
        assert_eq!(export_raw(Family::Ed25519, &public), Ok(x.clone()));
        assert_eq!(public_of(Family::Ed25519, &private), Ok(public));
        // A small-order public key (the identity) never verifies.
        let mut identity = [0u8; 32];
        identity[0] = 1;
        let (_, weak) = import(Family::Ed25519, Format::Raw, &identity).expect("raw");
        let mut forged = [0u8; 64];
        forged[0] = 1;
        assert_eq!(v(&weak, &forged, b""), Ok(false));
        // The JWK private key must match its public key.
        let mut other = x;
        other[0] ^= 1;
        assert!(matches!(
            import_jwk(Family::Ed25519, &vec![Some(other), Some(vec![7; 32])]),
            Err(CryptoError::Data(_))
        ));
        assert!(matches!(
            import(Family::Ed25519, Format::Raw, &[0; 31]),
            Err(CryptoError::Data(_))
        ));
    }

    #[test]
    fn x25519_matches_rfc_7748() {
        // Section 6.1.
        let alice = hex("77076d0a7318a57d3c16c17251b26645df4c2f87ebc0992ab177fba51db92c2a");
        let alice_pub = hex("8520f0098930a754748b7ddcb43ef75a0dbf3a0d26381af4eba4a98eaa9b4e6a");
        let bob_pub = hex("de9edb7d7b7dc1b4d35b61c2ece435373f8343c85b78674dadfc7e146f882b4f");
        let (_, private) =
            import_jwk(Family::X25519, &vec![Some(alice_pub.clone()), Some(alice)]).expect("jwk");
        let (_, public) = import(Family::X25519, Format::Raw, &bob_pub).expect("raw");
        assert_eq!(
            derive(Family::X25519, &private, &public),
            Ok(hex(
                "4a5d9d5ba4ce2de1728e3bf480350f25e07e21c947d19e3376f09b3c1e161742"
            ))
        );
        assert_eq!(
            export_jwk(Family::X25519, KeyType::Private, &private).expect("jwk")[0],
            alice_pub
        );
        // A small-order public key gives an all-zero secret: OperationError.
        let (_, zero) = import(Family::X25519, Format::Raw, &[0; 32]).expect("raw");
        assert!(matches!(
            derive(Family::X25519, &private, &zero),
            Err(CryptoError::Operation(_))
        ));
    }

    #[test]
    fn generated_keys_work() {
        for family in [P256, P384_DH, P521, Family::Ed25519, Family::X25519] {
            let (private, public) = generate(family, 0, &[]).expect("generate");
            assert_eq!(public_of(family, &private), Ok(public.clone()));
            assert_eq!(
                import(family, Format::Pkcs8, &private),
                Ok((KeyType::Private, private.clone()))
            );
            assert_eq!(
                import(family, Format::Spki, &public),
                Ok((KeyType::Public, public.clone()))
            );
            if matches!(family, Family::X25519 | Family::Ec(_, true)) {
                let (private2, public2) = generate(family, 0, &[]).expect("generate");
                assert_eq!(
                    derive(family, &private, &public2),
                    derive(family, &private2, &public)
                );
            } else {
                let sig =
                    sign(family, Hash::Sha384, RsaPadding::Pkcs1, &private, b"m").expect("sign");
                assert_eq!(
                    verify(family, Hash::Sha384, RsaPadding::Pkcs1, &public, &sig, b"m"),
                    Ok(true)
                );
            }
            if let Family::Ec(curve, _) = family {
                // Private scalars are always padded to the field size.
                let jwk = export_jwk(family, KeyType::Private, &private).expect("jwk");
                assert!(jwk.iter().all(|p| p.len() == curve.field_len()));
            }
        }
        let (private, public) = generate(Family::Rsa, 1024, &[1, 0, 1]).expect("rsa");
        assert_eq!(
            rsa_info(KeyType::Public, &public),
            Ok((1024, vec![1, 0, 1]))
        );
        let sig = sign(Family::Rsa, Hash::Sha1, RsaPadding::Pss(20), &private, b"m").expect("sign");
        let ok = verify(
            Family::Rsa,
            Hash::Sha1,
            RsaPadding::Pss(20),
            &public,
            &sig,
            b"m",
        );
        assert_eq!(ok, Ok(true));
        assert!(generate(Family::Rsa, 1000, &[1, 0, 1]).is_err());
        assert!(generate(Family::Rsa, 1024, &[1]).is_err());
    }
}
