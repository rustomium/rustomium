//! str0m's crypto provider on the network service's own crypto stack:
//! DTLS by `dimpl` (its RustCrypto backend), certificates by `rcgen` on
//! ring (as for the test servers' TLS), SHA-1/SHA-256/HMAC-SHA1 and
//! AES-GCM by ring (rustls' provider), AES-CTR and the SRTP key
//! derivation's AES-ECB by RustCrypto `aes` (already used by Web Crypto).
//! No OpenSSL, no aws-lc (it needs CMake/NASM on Windows, D-16 keeps one
//! C crypto library).

use std::sync::Arc;
use std::time::Instant;

use aes::cipher::{Array, BlockCipherEncrypt, KeyInit};
use str0m::config::{CryptoProvider, DtlsCert};
use str0m::crypto::dtls::{
    DtlsImplError, DtlsInstance, DtlsOutput, DtlsProvider, DtlsVersion, ProtocolVersion,
};
use str0m::crypto::{
    AeadAes128GcmCipher, AeadAes256GcmCipher, Aes128CmSha1_80Cipher, CryptoError, Sha1HmacProvider,
    Sha1Provider, Sha256Provider, SrtpProvider, SupportedAeadAes128Gcm, SupportedAeadAes256Gcm,
    SupportedAes128CmSha1_80,
};

/// The provider every peer connection uses.
pub(crate) fn provider() -> Arc<CryptoProvider> {
    static P: std::sync::OnceLock<Arc<CryptoProvider>> = std::sync::OnceLock::new();
    P.get_or_init(|| {
        Arc::new(CryptoProvider {
            srtp_provider: &Srtp,
            sha1_hmac_provider: &Hmac,
            sha1_provider: &Sha1,
            sha256_provider: &Sha256,
            dtls_provider: &Dtls,
        })
    })
    .clone()
}

/// A new self-signed ECDSA P-256 certificate (what Chrome generates by
/// default), valid from now for `days`.
pub(crate) fn generate_certificate(days: i64) -> Option<DtlsCert> {
    use rcgen::{CertificateParams, DistinguishedName, DnType, KeyPair, PKCS_ECDSA_P256_SHA256};
    let key = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256).ok()?;
    let mut params = CertificateParams::new(Vec::<String>::new()).ok()?;
    let mut dn = DistinguishedName::new();
    // Chrome's certificates carry the common name "WebRTC".
    dn.push(DnType::CommonName, "WebRTC");
    params.distinguished_name = dn;
    let now = time::OffsetDateTime::now_utc();
    // Chrome back-dates by a day against clock skew.
    params.not_before = now - time::Duration::days(1);
    params.not_after = now + time::Duration::days(days);
    // Serials must be unique across machines (Firefox rejects repeats).
    let mut serial = [0u8; 16];
    ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut serial).ok()?;
    serial[0] &= 0x7f;
    params.serial_number = Some(serial.to_vec().into());
    let cert = params.self_signed(&key).ok()?;
    Some(DtlsCert {
        certificate: cert.der().to_vec(),
        private_key: key.serialize_der(),
    })
}

/// SHA-256 of `data`.
pub(crate) fn sha256(data: &[u8]) -> [u8; 32] {
    let d = ring::digest::digest(&ring::digest::SHA256, data);
    let mut out = [0u8; 32];
    out.copy_from_slice(d.as_ref());
    out
}

#[derive(Debug)]
struct Sha1;

impl Sha1Provider for Sha1 {
    fn sha1(&self, data: &[u8]) -> [u8; 20] {
        let d = ring::digest::digest(&ring::digest::SHA1_FOR_LEGACY_USE_ONLY, data);
        let mut out = [0u8; 20];
        out.copy_from_slice(d.as_ref());
        out
    }
}

#[derive(Debug)]
struct Sha256;

impl Sha256Provider for Sha256 {
    fn sha256(&self, data: &[u8]) -> [u8; 32] {
        sha256(data)
    }
}

#[derive(Debug)]
struct Hmac;

impl Sha1HmacProvider for Hmac {
    fn sha1_hmac(&self, key: &[u8], payloads: &[&[u8]]) -> [u8; 20] {
        let key = ring::hmac::Key::new(ring::hmac::HMAC_SHA1_FOR_LEGACY_USE_ONLY, key);
        let mut ctx = ring::hmac::Context::with_key(&key);
        for p in payloads {
            ctx.update(p);
        }
        let mut out = [0u8; 20];
        out.copy_from_slice(ctx.sign().as_ref());
        out
    }
}

#[derive(Debug)]
struct Dtls;

impl DtlsProvider for Dtls {
    fn generate_certificate(&self) -> Option<DtlsCert> {
        generate_certificate(30)
    }

    fn new_dtls(
        &self,
        cert: &DtlsCert,
        now: Instant,
        version: DtlsVersion,
        mtu: Option<usize>,
    ) -> Result<Box<dyn DtlsInstance>, CryptoError> {
        // ICE checked return routability already: no server cookies (as
        // str0m's own providers).
        let mut builder = dimpl::Config::builder().use_server_cookie(false);
        if let Some(mtu) = mtu {
            builder = builder.mtu(mtu);
        }
        let config = Arc::new(
            builder
                .build()
                .map_err(|e| CryptoError::Other(format!("DTLS configuration: {e}")))?,
        );
        let cert = dimpl::DtlsCertificate {
            certificate: cert.certificate.clone(),
            private_key: cert.private_key.clone(),
        };
        let dtls = match version {
            DtlsVersion::Dtls13 => dimpl::Dtls::new_13(config, cert, now),
            DtlsVersion::Auto => dimpl::Dtls::new_auto(config, cert, now),
            _ => dimpl::Dtls::new_12(config, cert, now),
        };
        Ok(Box::new(DtlsEndpoint(dtls)))
    }
}

struct DtlsEndpoint(dimpl::Dtls);

impl std::fmt::Debug for DtlsEndpoint {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("DtlsEndpoint")
    }
}

impl DtlsInstance for DtlsEndpoint {
    fn set_active(&mut self, active: bool) {
        self.0.set_active(active);
    }
    fn handle_packet(&mut self, packet: &[u8]) -> Result<(), DtlsImplError> {
        self.0.handle_packet(packet)
    }
    fn poll_output<'a>(&mut self, buf: &'a mut [u8]) -> DtlsOutput<'a> {
        self.0.poll_output(buf)
    }
    fn handle_timeout(&mut self, now: Instant) -> Result<(), DtlsImplError> {
        self.0.handle_timeout(now)
    }
    fn send_application_data(&mut self, data: &[u8]) -> Result<usize, DtlsImplError> {
        self.0.send_application_data(data)
    }
    fn is_active(&self) -> bool {
        self.0.is_active()
    }
    fn protocol_version(&self) -> Option<ProtocolVersion> {
        self.0.protocol_version()
    }
    fn is_closing(&self) -> bool {
        self.0.is_closing()
    }
    fn is_closed(&self) -> bool {
        self.0.is_closed()
    }
    fn close(&mut self) -> Result<(), DtlsImplError> {
        self.0.close()
    }
}

// ------------------------------------------------------------------ SRTP

#[derive(Debug)]
struct Srtp;

/// One AES block of `key` over `block`.
fn aes_block(key: &[u8], block: &mut [u8; 16]) {
    let mut b = Array::from(*block);
    match key.len() {
        16 => {
            if let Ok(c) = aes::Aes128::new_from_slice(key) {
                c.encrypt_block(&mut b);
            }
        }
        _ => {
            if let Ok(c) = aes::Aes256::new_from_slice(key) {
                c.encrypt_block(&mut b);
            }
        }
    }
    block.copy_from_slice(&b);
}

/// The SRTP key derivation's "ECB round": the input block, then a PKCS#7
/// padding block (32 output bytes).
fn ecb_round(key: &[u8], input: &[u8], output: &mut [u8]) {
    if input.len() < 16 || output.len() < 32 {
        return;
    }
    let mut a = [0u8; 16];
    a.copy_from_slice(&input[..16]);
    aes_block(key, &mut a);
    output[..16].copy_from_slice(&a);
    let mut b = [0x10u8; 16];
    aes_block(key, &mut b);
    output[16..32].copy_from_slice(&b);
}

impl SrtpProvider for Srtp {
    fn aes_128_cm_sha1_80(&self) -> &'static dyn SupportedAes128CmSha1_80 {
        &Srtp
    }
    fn aead_aes_128_gcm(&self) -> &'static dyn SupportedAeadAes128Gcm {
        &Srtp
    }
    fn aead_aes_256_gcm(&self) -> &'static dyn SupportedAeadAes256Gcm {
        &Srtp
    }
    fn srtp_aes_128_ecb_round(&self, key: &[u8], input: &[u8], output: &mut [u8]) {
        ecb_round(key, input, output);
    }
    fn srtp_aes_256_ecb_round(&self, key: &[u8], input: &[u8], output: &mut [u8]) {
        ecb_round(key, input, output);
    }
}

impl SupportedAes128CmSha1_80 for Srtp {
    fn create_cipher(&self, key: [u8; 16], _encrypt: bool) -> Box<dyn Aes128CmSha1_80Cipher> {
        Box::new(Ctr(Box::new(aes::Aes128::new(&key.into()))))
    }
}

/// AES-128 in counter mode (RFC 3711 §4.1.1: the IV is the initial
/// counter block, incremented as a 128-bit big-endian number).
struct Ctr(Box<aes::Aes128>);

impl std::fmt::Debug for Ctr {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Ctr")
    }
}

impl Ctr {
    fn apply(&self, iv: &[u8; 16], input: &[u8], output: &mut [u8]) -> Result<(), CryptoError> {
        if output.len() < input.len() {
            return Err(CryptoError::Other("SRTP output buffer too small".into()));
        }
        let mut counter = u128::from_be_bytes(*iv);
        for (i, chunk) in input.chunks(16).enumerate() {
            let mut block = Array::from(counter.to_be_bytes());
            self.0.encrypt_block(&mut block);
            let out = &mut output[i * 16..i * 16 + chunk.len()];
            for ((o, k), x) in out.iter_mut().zip(block.iter()).zip(chunk) {
                *o = k ^ x;
            }
            counter = counter.wrapping_add(1);
        }
        Ok(())
    }
}

impl Aes128CmSha1_80Cipher for Ctr {
    fn encrypt(
        &mut self,
        iv: &[u8; 16],
        input: &[u8],
        output: &mut [u8],
    ) -> Result<(), CryptoError> {
        self.apply(iv, input, output)
    }
    fn decrypt(
        &mut self,
        iv: &[u8; 16],
        input: &[u8],
        output: &mut [u8],
    ) -> Result<(), CryptoError> {
        self.apply(iv, input, output)
    }
}

/// AES-GCM by ring.
struct Gcm(ring::aead::LessSafeKey);

impl std::fmt::Debug for Gcm {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Gcm")
    }
}

impl Gcm {
    fn new(alg: &'static ring::aead::Algorithm, key: &[u8]) -> Gcm {
        // Key lengths are fixed by the callers' array types.
        let key = ring::aead::UnboundKey::new(alg, key).unwrap_or_else(|_| {
            ring::aead::UnboundKey::new(alg, &vec![0; alg.key_len()]).expect("zero key")
        });
        Gcm(ring::aead::LessSafeKey::new(key))
    }

    fn seal(
        &self,
        iv: &[u8; 12],
        aad: &[u8],
        input: &[u8],
        output: &mut [u8],
    ) -> Result<(), CryptoError> {
        let tag_len = self.0.algorithm().tag_len();
        if output.len() < input.len() + tag_len {
            return Err(CryptoError::Other("SRTP output buffer too small".into()));
        }
        output[..input.len()].copy_from_slice(input);
        let tag = self
            .0
            .seal_in_place_separate_tag(
                ring::aead::Nonce::assume_unique_for_key(*iv),
                ring::aead::Aad::from(aad),
                &mut output[..input.len()],
            )
            .map_err(|_| CryptoError::Other("AES-GCM seal failed".into()))?;
        output[input.len()..input.len() + tag_len].copy_from_slice(tag.as_ref());
        Ok(())
    }

    fn open(
        &self,
        iv: &[u8; 12],
        aads: &[&[u8]],
        input: &[u8],
        output: &mut [u8],
    ) -> Result<usize, CryptoError> {
        let tag_len = self.0.algorithm().tag_len();
        // str0m sizes `output` for the plaintext (the input without its tag).
        if input.len() < tag_len || output.len() < input.len() - tag_len {
            return Err(CryptoError::Other("SRTP input too short".into()));
        }
        let aad: Vec<u8> = aads.concat();
        let mut buf = input.to_vec();
        let plain = self
            .0
            .open_in_place(
                ring::aead::Nonce::assume_unique_for_key(*iv),
                ring::aead::Aad::from(&aad[..]),
                &mut buf,
            )
            .map_err(|_| CryptoError::Other("AES-GCM open failed".into()))?;
        let n = plain.len();
        output[..n].copy_from_slice(plain);
        Ok(n)
    }
}

impl SupportedAeadAes128Gcm for Srtp {
    fn create_cipher(&self, key: [u8; 16], _encrypt: bool) -> Box<dyn AeadAes128GcmCipher> {
        Box::new(Gcm::new(&ring::aead::AES_128_GCM, &key))
    }
}

impl SupportedAeadAes256Gcm for Srtp {
    fn create_cipher(&self, key: [u8; 32], _encrypt: bool) -> Box<dyn AeadAes256GcmCipher> {
        Box::new(Gcm::new(&ring::aead::AES_256_GCM, &key))
    }
}

impl AeadAes128GcmCipher for Gcm {
    fn encrypt(
        &mut self,
        iv: &[u8; 12],
        aad: &[u8],
        input: &[u8],
        output: &mut [u8],
    ) -> Result<(), CryptoError> {
        self.seal(iv, aad, input, output)
    }
    fn decrypt(
        &mut self,
        iv: &[u8; 12],
        aads: &[&[u8]],
        input: &[u8],
        output: &mut [u8],
    ) -> Result<usize, CryptoError> {
        self.open(iv, aads, input, output)
    }
}

impl AeadAes256GcmCipher for Gcm {
    fn encrypt(
        &mut self,
        iv: &[u8; 12],
        aad: &[u8],
        input: &[u8],
        output: &mut [u8],
    ) -> Result<(), CryptoError> {
        self.seal(iv, aad, input, output)
    }
    fn decrypt(
        &mut self,
        iv: &[u8; 12],
        aads: &[&[u8]],
        input: &[u8],
        output: &mut [u8],
    ) -> Result<usize, CryptoError> {
        self.open(iv, aads, input, output)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aes_ctr_matches_rfc3711_test_vector() {
        // RFC 3711 B.2: AES-CM keystream for the session key and IV.
        let key: [u8; 16] = [
            0x2B, 0x7E, 0x15, 0x16, 0x28, 0xAE, 0xD2, 0xA6, 0xAB, 0xF7, 0x15, 0x88, 0x09, 0xCF,
            0x4F, 0x3C,
        ];
        let iv: [u8; 16] = [
            0xF0, 0xF1, 0xF2, 0xF3, 0xF4, 0xF5, 0xF6, 0xF7, 0xF8, 0xF9, 0xFA, 0xFB, 0xFC, 0xFD,
            0x00, 0x00,
        ];
        let mut c = Srtp.aes_128_cm_sha1_80().create_cipher(key, true);
        let zeros = [0u8; 48];
        let mut out = [0u8; 48];
        c.encrypt(&iv, &zeros, &mut out).unwrap();
        assert_eq!(
            &out[..16],
            &[
                0xE0, 0x3E, 0xAD, 0x09, 0x35, 0xC9, 0x5E, 0x80, 0xE1, 0x66, 0xB1, 0x6D, 0xD9, 0x2B,
                0x4E, 0xB4
            ]
        );
        assert_eq!(
            &out[16..32],
            &[
                0xD2, 0x35, 0x13, 0x16, 0x2B, 0x02, 0xD0, 0xF7, 0x2A, 0x43, 0xA2, 0xFE, 0x4A, 0x5F,
                0x97, 0xAB
            ]
        );
    }

    #[test]
    fn gcm_round_trips() {
        let mut c = Srtp.aead_aes_128_gcm().create_cipher([7; 16], true);
        let mut sealed = [0u8; 21];
        c.encrypt(&[1; 12], &[9; 12], b"hello", &mut sealed)
            .unwrap();
        // The output holds just the plaintext (str0m sizes it so).
        let mut plain = [0u8; 5];
        let n = c
            .decrypt(&[1; 12], &[&[9; 6], &[9; 6]], &sealed, &mut plain)
            .unwrap();
        assert_eq!(&plain[..n], b"hello");
        sealed[0] ^= 1;
        assert!(
            c.decrypt(&[1; 12], &[&[9; 12]], &sealed, &mut plain)
                .is_err()
        );
    }

    #[test]
    fn certificates_and_hmac() {
        let cert = generate_certificate(30).unwrap();
        assert!(cert.certificate.len() > 100);
        // RFC 2202 test case 2.
        let mac = Hmac.sha1_hmac(b"Jefe", &[b"what do ya want ", b"for nothing?"]);
        assert_eq!(mac[..4], [0xef, 0xfc, 0xdf, 0x6a]);
    }
}
