//! Bitwarden client cryptography: KDFs, HKDF key stretching, EncString decryption.
//!
//! Errors intentionally omit keys, passwords, hashes, and decrypted plaintexts.

use std::fmt;

use aes::Aes256;
use anyhow::{Result, anyhow, bail};
use argon2::{Algorithm, Argon2, Params, Version};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use cipher::{BlockModeDecrypt, KeyIvInit, block_padding::Pkcs7};
use hkdf::Hkdf;
use hmac::{Hmac, KeyInit, Mac};
use pbkdf2::pbkdf2_hmac;
use rsa::pkcs8::DecodePrivateKey;
use rsa::{Oaep, RsaPrivateKey};
use sha1::Sha1;
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use zeroize::{Zeroize, Zeroizing};

const MAX_PBKDF2_ITERATIONS: u32 = 10_000_000;
const MAX_ARGON2_ITERATIONS: u32 = 100;
const MAX_ARGON2_MEMORY_MIB: u32 = 1024;
const MAX_ARGON2_PARALLELISM: u32 = 64;

/// 64-byte Bitwarden symmetric key: 32-byte AES-256-CBC key + 32-byte HMAC-SHA256 key.
#[derive(Clone)]
pub struct SymmetricKey {
    pub enc: [u8; 32],
    pub mac: [u8; 32],
}

impl Zeroize for SymmetricKey {
    fn zeroize(&mut self) {
        self.enc.zeroize();
        self.mac.zeroize();
    }
}

impl Drop for SymmetricKey {
    fn drop(&mut self) {
        self.zeroize();
    }
}

impl fmt::Debug for SymmetricKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("SymmetricKey([REDACTED])")
    }
}

impl SymmetricKey {
    pub fn from_bytes(bytes: &[u8]) -> Result<Self> {
        if bytes.len() != 64 {
            bail!(
                "invalid Bitwarden symmetric key length: expected 64 bytes, got {}",
                bytes.len()
            );
        }
        let mut enc = [0u8; 32];
        let mut mac = [0u8; 32];
        enc.copy_from_slice(&bytes[..32]);
        mac.copy_from_slice(&bytes[32..]);
        Ok(Self { enc, mac })
    }
}

/// Bitwarden account KDF parameters returned by `POST /accounts/prelogin`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KdfParams {
    Pbkdf2Sha256 {
        iterations: u32,
    },
    Argon2id {
        iterations: u32,
        memory_mib: u32,
        parallelism: u32,
    },
}

/// Normalize an email address the way Bitwarden KDFs require: trimmed and lowercased.
pub fn normalize_email(email: &str) -> String {
    email.trim().to_ascii_lowercase()
}

/// Derive the 32-byte master key from `password` and normalized `email_norm`.
pub fn derive_master_key(
    password: &str,
    email_norm: &str,
    kdf: KdfParams,
) -> Result<Zeroizing<[u8; 32]>> {
    let mut out = Zeroizing::new([0u8; 32]);
    match kdf {
        KdfParams::Pbkdf2Sha256 { iterations } => {
            if iterations == 0 || iterations > MAX_PBKDF2_ITERATIONS {
                bail!("invalid PBKDF2 iteration count: {iterations}");
            }
            pbkdf2_hmac::<Sha256>(
                password.as_bytes(),
                email_norm.as_bytes(),
                iterations,
                &mut *out,
            );
        }
        KdfParams::Argon2id {
            iterations,
            memory_mib,
            parallelism,
        } => {
            if iterations == 0 || iterations > MAX_ARGON2_ITERATIONS {
                bail!("invalid Argon2id iteration count: {iterations}");
            }
            if memory_mib == 0 || memory_mib > MAX_ARGON2_MEMORY_MIB {
                bail!("invalid Argon2id memory setting: {memory_mib} MiB");
            }
            if parallelism == 0 || parallelism > MAX_ARGON2_PARALLELISM {
                bail!("invalid Argon2id parallelism: {parallelism}");
            }
            let salt = Sha256::digest(email_norm.as_bytes());
            let memory_kib = memory_mib
                .checked_mul(1024)
                .ok_or_else(|| anyhow!("Argon2id memory overflow"))?;
            let params = Params::new(memory_kib, iterations, parallelism, Some(32))
                .map_err(|e| anyhow!("invalid Argon2id parameters: {e}"))?;
            let argon2 = Argon2::new(Algorithm::Argon2id, Version::V0x13, params);
            argon2
                .hash_password_into(password.as_bytes(), &salt, &mut *out)
                .map_err(|e| anyhow!("Argon2id key derivation failed: {e}"))?;
        }
    }
    Ok(out)
}

/// Derive the base64-encoded master password hash sent to the token endpoint:
/// `base64(PBKDF2-SHA256(password = master_key, salt = password, iterations = 1))`.
pub fn derive_master_password_hash(master_key: &[u8; 32], password: &str) -> Zeroizing<String> {
    let mut hash = Zeroizing::new([0u8; 32]);
    pbkdf2_hmac::<Sha256>(master_key, password.as_bytes(), 1, &mut *hash);
    Zeroizing::new(STANDARD.encode(*hash))
}

/// Stretch a 32-byte master key into a 64-byte symmetric key using HKDF-SHA256
/// Expand (RFC 5869 Expand only, no Extract step) with info `"enc"` and `"mac"`.
pub fn stretch_master_key(master_key: &[u8; 32]) -> Result<SymmetricKey> {
    let hk =
        Hkdf::<Sha256>::from_prk(master_key).map_err(|_| anyhow!("HKDF key stretching failed"))?;
    let mut enc = [0u8; 32];
    let mut mac = [0u8; 32];
    hk.expand(b"enc", &mut enc)
        .map_err(|_| anyhow!("HKDF expand `enc` failed"))?;
    hk.expand(b"mac", &mut mac)
        .map_err(|_| anyhow!("HKDF expand `mac` failed"))?;
    Ok(SymmetricKey { enc, mac })
}

/// Decrypt a Bitwarden EncString into raw plaintext bytes.
///
/// Supported types:
/// - `2.<iv>|<ct>|<mac>`: AES-256-CBC + HMAC-SHA256 (Encrypt-then-MAC, verified in constant time)
/// - `3.<ct>`: RSA-2048-OAEP-SHA256
/// - `4.<ct>`: RSA-2048-OAEP-SHA1
pub fn decrypt_bytes(
    enc_str: &str,
    sym: Option<&SymmetricKey>,
    rsa_priv: Option<&RsaPrivateKey>,
) -> Result<Zeroizing<Vec<u8>>> {
    let (enc_type, payload) = enc_str
        .split_once('.')
        .ok_or_else(|| anyhow!("malformed Bitwarden EncString"))?;

    match enc_type {
        "2" => {
            let key = sym.ok_or_else(|| anyhow!("symmetric key required for EncString type 2"))?;
            decrypt_type2(payload, key)
        }
        "3" => {
            let priv_key =
                rsa_priv.ok_or_else(|| anyhow!("RSA private key required for EncString type 3"))?;
            let ct = decode_b64_zeroizing(payload)?;
            let pt = priv_key
                .decrypt(Oaep::<Sha256>::new(), &ct)
                .map_err(|_| anyhow!("RSA-OAEP-SHA256 decryption failed"))?;
            Ok(Zeroizing::new(pt))
        }
        "4" => {
            let priv_key =
                rsa_priv.ok_or_else(|| anyhow!("RSA private key required for EncString type 4"))?;
            let ct = decode_b64_zeroizing(payload)?;
            let pt = priv_key
                .decrypt(Oaep::<Sha1>::new(), &ct)
                .map_err(|_| anyhow!("RSA-OAEP-SHA1 decryption failed"))?;
            Ok(Zeroizing::new(pt))
        }
        other => bail!("unsupported Bitwarden EncString type `{other}`"),
    }
}

fn decrypt_type2(payload: &str, key: &SymmetricKey) -> Result<Zeroizing<Vec<u8>>> {
    let mut parts = payload.split('|');
    let iv_b64 = parts
        .next()
        .ok_or_else(|| anyhow!("malformed EncString type 2: missing IV"))?;
    let ct_b64 = parts
        .next()
        .ok_or_else(|| anyhow!("malformed EncString type 2: missing ciphertext"))?;
    let mac_b64 = parts
        .next()
        .ok_or_else(|| anyhow!("malformed EncString type 2: missing MAC"))?;
    if parts.next().is_some() {
        bail!("malformed EncString type 2: unexpected extra segments");
    }

    let iv = STANDARD
        .decode(iv_b64.as_bytes())
        .map_err(|_| anyhow!("invalid base64 IV in EncString"))?;
    if iv.len() != 16 {
        bail!(
            "invalid AES-CBC IV length: expected 16 bytes, got {}",
            iv.len()
        );
    }

    let ct = STANDARD
        .decode(ct_b64.as_bytes())
        .map_err(|_| anyhow!("invalid base64 ciphertext in EncString"))?;
    if ct.is_empty() || ct.len() % 16 != 0 {
        bail!("invalid AES-CBC ciphertext length");
    }

    let mac = STANDARD
        .decode(mac_b64.as_bytes())
        .map_err(|_| anyhow!("invalid base64 MAC in EncString"))?;
    if mac.len() != 32 {
        bail!(
            "invalid HMAC-SHA256 length: expected 32 bytes, got {}",
            mac.len()
        );
    }

    // Verify Encrypt-then-MAC in constant time over raw `iv || ct` BEFORE decrypting.
    let mut hmac = Hmac::<Sha256>::new_from_slice(&key.mac)
        .map_err(|_| anyhow!("HMAC initialization failed"))?;
    hmac.update(&iv);
    hmac.update(&ct);
    let expected_mac = hmac.finalize().into_bytes();
    if expected_mac.as_slice().ct_eq(&mac).unwrap_u8() != 1 {
        bail!("EncString MAC verification failed");
    }

    let mut buf = Zeroizing::new(ct);
    let decryptor = cbc::Decryptor::<Aes256>::new_from_slices(&key.enc, &iv)
        .map_err(|_| anyhow!("AES-256-CBC initialization failed"))?;
    let pt_len = decryptor
        .decrypt_padded::<Pkcs7>(&mut buf)
        .map_err(|_| anyhow!("AES-256-CBC padding invalid"))?
        .len();
    buf.truncate(pt_len);
    Ok(buf)
}

fn decode_b64_zeroizing(b64: &str) -> Result<Zeroizing<Vec<u8>>> {
    let bytes = STANDARD
        .decode(b64.as_bytes())
        .map_err(|_| anyhow!("invalid base64 in EncString"))?;
    Ok(Zeroizing::new(bytes))
}

/// Decrypt a symmetric EncString into a UTF-8 `Zeroizing<String>`.
pub fn decrypt_string(enc_str: &str, key: &SymmetricKey) -> Result<Zeroizing<String>> {
    let bytes = decrypt_bytes(enc_str, Some(key), None)?;
    let s = String::from_utf8(bytes.to_vec())
        .map_err(|_| anyhow!("decrypted Bitwarden field is not valid UTF-8"))?;
    Ok(Zeroizing::new(s))
}

/// Decrypt a 64-byte symmetric key wrapped in a symmetric or RSA EncString.
pub fn decrypt_symmetric_key(
    enc_str: &str,
    sym: Option<&SymmetricKey>,
    rsa_priv: Option<&RsaPrivateKey>,
) -> Result<Zeroizing<SymmetricKey>> {
    let bytes = decrypt_bytes(enc_str, sym, rsa_priv)?;
    Ok(Zeroizing::new(SymmetricKey::from_bytes(&bytes)?))
}

/// Parse a PKCS#8 DER-encoded RSA private key.
pub fn parse_rsa_private_key(pkcs8_der: &[u8]) -> Result<RsaPrivateKey> {
    RsaPrivateKey::from_pkcs8_der(pkcs8_der)
        .map_err(|_| anyhow!("failed to parse Bitwarden RSA private key"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::Deserialize;

    #[derive(Deserialize)]
    struct Vectors {
        pbkdf2: Pbkdf2Vectors,
        argon2id: Argon2idVectors,
    }

    #[derive(Deserialize)]
    struct Pbkdf2Vectors {
        email: String,
        password: String,
        iterations: u32,
        master_key_hex: String,
        master_password_hash: String,
        stretched_enc_hex: String,
        stretched_mac_hex: String,
        user_key_hex: String,
        user_key_enc: String,
        private_key_enc: String,
        org_key_hex: String,
        org_key_enc_type4: String,
        org_key_enc_type3: String,
        sample_plain: String,
        sample_ct: String,
    }

    #[derive(Deserialize)]
    struct Argon2idVectors {
        email: String,
        password: String,
        iterations: u32,
        memory_mib: u32,
        parallelism: u32,
        master_key_hex: String,
        master_password_hash: String,
        stretched_enc_hex: String,
        stretched_mac_hex: String,
        user_key_enc: String,
        bob_item_name: String,
        bob_item_notes: String,
    }

    fn load_vectors() -> Vectors {
        serde_json::from_str(include_str!("../../tests/fixtures/vectors.json")).unwrap()
    }

    #[test]
    fn pbkdf2_hkdf_user_key_rsa_and_encstring_match_python_oracle() {
        let v = load_vectors().pbkdf2;
        let email_norm = normalize_email(&v.email);
        assert_eq!(email_norm, "alice@example.com");

        let mk = derive_master_key(
            &v.password,
            &email_norm,
            KdfParams::Pbkdf2Sha256 {
                iterations: v.iterations,
            },
        )
        .unwrap();
        assert_eq!(hex::encode(*mk), v.master_key_hex);

        let pw_hash = derive_master_password_hash(&mk, &v.password);
        assert_eq!(*pw_hash, v.master_password_hash);

        let stretched = stretch_master_key(&mk).unwrap();
        assert_eq!(hex::encode(stretched.enc), v.stretched_enc_hex);
        assert_eq!(hex::encode(stretched.mac), v.stretched_mac_hex);

        let user_key = decrypt_symmetric_key(&v.user_key_enc, Some(&stretched), None).unwrap();
        let mut user_key_raw = Vec::with_capacity(64);
        user_key_raw.extend_from_slice(&user_key.enc);
        user_key_raw.extend_from_slice(&user_key.mac);
        assert_eq!(hex::encode(user_key_raw), v.user_key_hex);

        let priv_der = decrypt_bytes(&v.private_key_enc, Some(&user_key), None).unwrap();
        let rsa_priv = parse_rsa_private_key(&priv_der).unwrap();

        let org_key_4 = decrypt_symmetric_key(&v.org_key_enc_type4, None, Some(&rsa_priv)).unwrap();
        let mut org_raw_4 = Vec::with_capacity(64);
        org_raw_4.extend_from_slice(&org_key_4.enc);
        org_raw_4.extend_from_slice(&org_key_4.mac);
        assert_eq!(hex::encode(org_raw_4), v.org_key_hex);

        let org_key_3 = decrypt_symmetric_key(&v.org_key_enc_type3, None, Some(&rsa_priv)).unwrap();
        let mut org_raw_3 = Vec::with_capacity(64);
        org_raw_3.extend_from_slice(&org_key_3.enc);
        org_raw_3.extend_from_slice(&org_key_3.mac);
        assert_eq!(hex::encode(org_raw_3), v.org_key_hex);

        let pt = decrypt_string(&v.sample_ct, &user_key).unwrap();
        assert_eq!(*pt, v.sample_plain);
    }

    #[test]
    fn argon2id_kdf_and_decrypt_match_python_oracle() {
        let v = load_vectors().argon2id;
        let email_norm = normalize_email(&v.email);
        assert_eq!(email_norm, "bob@example.org");

        let mk = derive_master_key(
            &v.password,
            &email_norm,
            KdfParams::Argon2id {
                iterations: v.iterations,
                memory_mib: v.memory_mib,
                parallelism: v.parallelism,
            },
        )
        .unwrap();
        assert_eq!(hex::encode(*mk), v.master_key_hex);

        let pw_hash = derive_master_password_hash(&mk, &v.password);
        assert_eq!(*pw_hash, v.master_password_hash);

        let stretched = stretch_master_key(&mk).unwrap();
        assert_eq!(hex::encode(stretched.enc), v.stretched_enc_hex);
        assert_eq!(hex::encode(stretched.mac), v.stretched_mac_hex);

        let user_key = decrypt_symmetric_key(&v.user_key_enc, Some(&stretched), None).unwrap();
        assert_eq!(
            &*decrypt_string(&v.bob_item_name, &user_key).unwrap(),
            "Bob Note"
        );
        assert_eq!(
            &*decrypt_string(&v.bob_item_notes, &user_key).unwrap(),
            "bob-secret-note"
        );
    }

    #[test]
    fn tampered_mac_or_ciphertext_is_rejected_without_leaking_secrets() {
        let v = load_vectors().pbkdf2;
        let mk = derive_master_key(
            &v.password,
            &normalize_email(&v.email),
            KdfParams::Pbkdf2Sha256 {
                iterations: v.iterations,
            },
        )
        .unwrap();
        let stretched = stretch_master_key(&mk).unwrap();
        let user_key = decrypt_symmetric_key(&v.user_key_enc, Some(&stretched), None).unwrap();

        let mut parts: Vec<String> = v.sample_ct.split('|').map(str::to_string).collect();
        let mut mac_bytes = STANDARD.decode(parts[2].as_bytes()).unwrap();
        mac_bytes[0] ^= 0xff;
        parts[2] = STANDARD.encode(&mac_bytes);
        let tampered = parts.join("|");

        let err = decrypt_string(&tampered, &user_key)
            .unwrap_err()
            .to_string();
        assert!(err.contains("MAC"), "{err}");
        assert!(!err.contains(&v.sample_plain));
        assert!(!err.contains(&v.password));
    }

    #[test]
    fn unsupported_encstring_type_is_rejected() {
        let key = SymmetricKey {
            enc: [1u8; 32],
            mac: [2u8; 32],
        };
        let err = decrypt_bytes("0.aaaa|bbbb", Some(&key), None)
            .unwrap_err()
            .to_string();
        assert!(err.contains("unsupported"), "{err}");
    }
}
