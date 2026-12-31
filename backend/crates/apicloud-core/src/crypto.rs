use aes_gcm::{
    Aes256Gcm, Nonce,
    aead::{Aead, KeyInit},
};
use base64::{Engine as _, engine::general_purpose::STANDARD as B64};
use hmac::{Hmac, KeyInit as HmacKeyInit, Mac};
use rand::{Rng, RngExt};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use zeroize::Zeroizing;

use crate::error::{AppError, AppResult};

type HmacSha256 = Hmac<Sha256>;

/// Derive a 32-byte AES-256 key from arbitrary secret string (hex or passphrase).
pub fn derive_aes_key(secret: &str) -> [u8; 32] {
    if secret.len() == 64
        && let Ok(bytes) = hex::decode(secret)
        && bytes.len() == 32
    {
        let mut out = Zeroizing::new([0u8; 32]);
        out.copy_from_slice(&bytes);
        return *out;
    }
    let mut hasher = Sha256::new();
    hasher.update(secret.as_bytes());
    let digest = hasher.finalize();
    let mut out = Zeroizing::new([0u8; 32]);
    out.copy_from_slice(&digest);
    *out
}

/// Encrypt sensitive string with AES-256-GCM; format: `v1:<base64(nonce12 || ciphertext)>`.
pub fn encrypt_secret(key: &[u8; 32], plaintext: &str) -> AppResult<String> {
    let cipher = Aes256Gcm::new_from_slice(key)
        .map_err(|e| AppError::Internal(anyhow::anyhow!("AES key init failed: {e}")))?;
    let nonce_bytes: [u8; 12] = rand::rng().random();
    let nonce = Nonce::from(nonce_bytes);
    let ciphertext = cipher
        .encrypt(&nonce, plaintext.as_bytes())
        .map_err(|e| AppError::Internal(anyhow::anyhow!("AES encrypt failed: {e}")))?;
    let mut combined = Vec::with_capacity(12 + ciphertext.len());
    combined.extend_from_slice(&nonce_bytes);
    combined.extend_from_slice(&ciphertext);
    Ok(format!("v1:{}", B64.encode(combined)))
}

/// Decrypt `v1:<base64(nonce12 || ciphertext)>` secret.
pub fn decrypt_secret(key: &[u8; 32], encoded: &str) -> AppResult<String> {
    let payload = encoded
        .strip_prefix("v1:")
        .ok_or_else(|| AppError::Internal(anyhow::anyhow!("Unsupported secret cipher version")))?;
    let combined = B64
        .decode(payload)
        .map_err(|e| AppError::Internal(anyhow::anyhow!("Invalid base64 secret: {e}")))?;
    // AES-256-GCM requires 12-byte nonce + 16-byte authentication tag minimum = 28 bytes (R2-262).
    if combined.len() < 28 {
        return Err(AppError::Internal(anyhow::anyhow!(
            "Ciphertext too short"
        )));
    }
    let (nonce_bytes, ciphertext) = combined.split_at(12);
    let nonce_arr: [u8; 12] = nonce_bytes
        .try_into()
        .map_err(|_| AppError::Internal(anyhow::anyhow!("Invalid AES nonce length")))?;
    let nonce = Nonce::from(nonce_arr);
    let cipher = Aes256Gcm::new_from_slice(key)
        .map_err(|e| AppError::Internal(anyhow::anyhow!("AES key init failed: {e}")))?;
    let plaintext = Zeroizing::new(
        cipher
            .decrypt(&nonce, ciphertext)
            .map_err(|e| AppError::Internal(anyhow::anyhow!("AES decrypt failed: {e}")))?,
    );
    String::from_utf8(plaintext.to_vec())
        .map_err(|e| AppError::Internal(anyhow::anyhow!("Invalid UTF-8 secret: {e}")))
}

/// SHA-256 hash of API key plaintext (32 bytes, stored in `api_keys.key_hash`).
pub fn hash_api_key(plaintext: &str) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(plaintext.as_bytes());
    let digest = hasher.finalize();
    let mut out = [0u8; 32];
    out.copy_from_slice(&digest);
    out
}

/// Generate a new cryptographically random `sk-` API key + `(key_hash, key_prefix, key_last4)`.
pub fn generate_api_key(prefix: &str) -> (String, [u8; 32], String, String) {
    let mut raw = [0u8; 32];
    rand::rng().fill_bytes(&mut raw);
    let body = hex::encode(raw);
    let full = format!("{prefix}{body}");
    let hash = hash_api_key(&full);
    // R2-262: Use character count rather than byte length to avoid over-exposing random bytes with multi-byte prefixes.
    let key_prefix = full.chars().take(prefix.chars().count() + 6).collect::<String>();
    let key_last4 = full
        .chars()
        .rev()
        .take(4)
        .collect::<String>()
        .chars()
        .rev()
        .collect::<String>();
    (full, hash, key_prefix, key_last4)
}

/// Format masked key display (e.g. `sk-a1b2c3…9f0e`).
pub fn mask_api_key(prefix: &str, last4: &str) -> String {
    format!("{prefix}…{last4}")
}

/// Derive a domain-separated 32-byte HMAC subkey so AES-256-GCM master key is never
/// reused directly across cryptographic primitives (SEC-10).
pub fn derive_hmac_subkey(master_key: &[u8; 32], domain: &str) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(b"apicloud-hmac-subkey-v1:");
    hasher.update(domain.as_bytes());
    hasher.update(b":");
    hasher.update(master_key);
    hasher.finalize().into()
}

/// Constant-time byte slice equality check for MAC / join_code verification (F-003, R2-026).
pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && bool::from(a.ct_eq(b))
}

/// Verify HMAC-SHA256 using `hmac::Mac::verify_slice` (R2-026).
pub fn verify_hmac_sha256(key: &[u8; 32], data: &str, expected_mac: &[u8]) -> bool {
    let Ok(mut mac) = <HmacSha256 as HmacKeyInit>::new_from_slice(key) else {
        return false;
    };
    mac.update(data.as_bytes());
    mac.verify_slice(expected_mac).is_ok()
}

/// HMAC-SHA256 for OTP codes / join codes.
pub fn hmac_sha256(key: &[u8; 32], data: &str) -> Vec<u8> {
    let mut mac = <HmacSha256 as HmacKeyInit>::new_from_slice(key).expect("HMAC key");
    mac.update(data.as_bytes());
    mac.finalize().into_bytes().to_vec()
}

/// Uniformly random 6-digit OTP without modulo bias.
pub fn generate_otp_6digits() -> String {
    let n = rand::rng().random_range(0..1_000_000u32);
    format!("{n:06}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_aes_roundtrip() {
        let key = derive_aes_key("test-secret-key");
        let enc = encrypt_secret(&key, "sk-super-secret-oauth-token").unwrap();
        assert!(enc.starts_with("v1:"));
        let dec = decrypt_secret(&key, &enc).unwrap();
        assert_eq!(dec, "sk-super-secret-oauth-token");
    }

    #[test]
    fn test_api_key_generation_and_mask() {
        let (full, hash, prefix, last4) = generate_api_key("sk-");
        assert!(full.starts_with("sk-"));
        assert_eq!(hash_api_key(&full), hash);
        assert_eq!(prefix.len(), 9);
        assert_eq!(last4.len(), 4);
        assert!(mask_api_key(&prefix, &last4).contains('…'));
    }

    #[test]
    fn test_derive_aes_key_hex_vs_passphrase() {
        let hex_lower = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        let hex_upper = "0123456789ABCDEF0123456789ABCDEF0123456789ABCDEF0123456789ABCDEF";
        let k_low = derive_aes_key(hex_lower);
        let k_up = derive_aes_key(hex_upper);
        assert_eq!(k_low, k_up);
        assert_eq!(k_low[0], 0x01);
        assert_eq!(k_low[1], 0x23);
        assert_eq!(k_low[31], 0xef);

        // 64 chars but non-hex falls back to SHA-256
        let non_hex_64 = "zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz";
        assert_eq!(non_hex_64.len(), 64);
        let k_non_hex = derive_aes_key(non_hex_64);
        assert_eq!(k_non_hex, hash_api_key(non_hex_64));

        // Empty and arbitrary UTF-8 passphrases fall back deterministically to SHA-256
        assert_eq!(derive_aes_key(""), hash_api_key(""));
        assert_eq!(derive_aes_key("密码🔑pass"), hash_api_key("密码🔑pass"));
    }

    #[test]
    fn test_aes_gcm_edge_cases_tampering_and_invalid_utf8() {
        let key = derive_aes_key("master-secret-key-for-testing");
        let wrong_key = derive_aes_key("different-master-secret-key");

        // Empty plaintext roundtrip -> exact 12-byte nonce + 16-byte tag = 28 bytes
        let enc_empty = encrypt_secret(&key, "").unwrap();
        let raw_empty = B64.decode(enc_empty.strip_prefix("v1:").unwrap()).unwrap();
        assert_eq!(raw_empty.len(), 28);
        assert_eq!(decrypt_secret(&key, &enc_empty).unwrap(), "");

        // Large multi-byte UTF-8 roundtrip + nonce uniqueness
        let big_utf8 = "你好世界🚀APICloud\n\t\r".repeat(2000);
        let e1 = encrypt_secret(&key, &big_utf8).unwrap();
        let e2 = encrypt_secret(&key, &big_utf8).unwrap();
        assert_ne!(e1, e2); // random 96-bit nonce
        assert_eq!(decrypt_secret(&key, &e1).unwrap(), big_utf8);
        assert_eq!(decrypt_secret(&key, &e2).unwrap(), big_utf8);

        // Wrong key fails authentication
        assert!(decrypt_secret(&wrong_key, &e1).is_err());

        // Missing or wrong version prefix
        assert!(decrypt_secret(&key, "").is_err());
        assert!(decrypt_secret(&key, "v2:AAAA").is_err());
        assert!(decrypt_secret(&key, "plain-text").is_err());

        // Invalid base64
        assert!(decrypt_secret(&key, "v1:!!!not-valid-base64!!!").is_err());

        // R2-262: Ciphertext shorter than 28 bytes (12 nonce + 16 GCM tag) rejected cleanly
        for len in [0usize, 1, 12, 13, 27] {
            let short = format!("v1:{}", B64.encode(vec![0u8; len]));
            assert!(decrypt_secret(&key, &short).is_err(), "len={len} should fail");
        }

        // Flip every byte of a ciphertext (nonce, body, and auth tag) -> every tamper rejected
        let enc = encrypt_secret(&key, "sensitive-payload").unwrap();
        let bytes = B64.decode(enc.strip_prefix("v1:").unwrap()).unwrap();
        for idx in 0..bytes.len() {
            let mut tampered = bytes.clone();
            tampered[idx] ^= 0x01;
            let tampered_enc = format!("v1:{}", B64.encode(&tampered));
            assert!(
                decrypt_secret(&key, &tampered_enc).is_err(),
                "bit flip at byte {idx} was not detected"
            );
        }

        // Valid AES-GCM ciphertext containing non-UTF-8 bytes fails UTF-8 decoding
        let cipher = Aes256Gcm::new_from_slice(&key).unwrap();
        let nonce_bytes: [u8; 12] = std::array::from_fn(|_| 7u8);
        let nonce = Nonce::from(nonce_bytes);
        let ct = cipher
            .encrypt(&nonce, [0xffu8, 0xfe, 0x80].as_ref())
            .unwrap();
        let mut combined = Vec::with_capacity(12 + ct.len());
        combined.extend_from_slice(&nonce_bytes);
        combined.extend_from_slice(&ct);
        let non_utf8_enc = format!("v1:{}", B64.encode(combined));
        assert!(decrypt_secret(&key, &non_utf8_enc).is_err());

        // Random 96-bit nonces across 128 encryptions must all be distinct and non-zero
        let mut nonces = std::collections::HashSet::with_capacity(128);
        let zero_nonce = [0u8; 12];
        for _ in 0..128 {
            let ct_enc = encrypt_secret(&key, "nonce-uniqueness-check").unwrap();
            let raw = B64.decode(ct_enc.strip_prefix("v1:").unwrap()).unwrap();
            let nonce: [u8; 12] = raw[..12].try_into().unwrap();
            assert_ne!(nonce, zero_nonce, "AES-GCM nonce must never be all-zero");
            assert!(nonces.insert(nonce), "AES-GCM nonce collision detected");
        }
    }

    #[test]
    fn test_api_key_multibyte_prefix_hmac_constant_time_and_otp() {
        // R2-262: Multi-byte prefix counts characters (not UTF-8 bytes) so random key material is not over-exposed
        let (full_mb, hash_mb, pref_mb, last4_mb) = generate_api_key("密钥-");
        assert!(full_mb.starts_with("密钥-"));
        assert_eq!(hash_api_key(&full_mb), hash_mb);
        assert_eq!(pref_mb.chars().count(), "密钥-".chars().count() + 6);
        assert_eq!(last4_mb.chars().count(), 4);
        assert_eq!(mask_api_key(&pref_mb, &last4_mb), format!("{pref_mb}…{last4_mb}"));

        // Empty prefix
        let (full_empty, _, pref_empty, last4_empty) = generate_api_key("");
        assert_eq!(full_empty.len(), 64);
        assert_eq!(pref_empty.len(), 6);
        assert_eq!(last4_empty.len(), 4);

        // Known SHA-256 test vector for empty string
        assert_eq!(
            hex::encode(hash_api_key("")),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );

        // SEC-10: Domain-separated HMAC subkeys differ across domains & from master key
        let master = derive_aes_key("master-key-1");
        let master2 = derive_aes_key("master-key-2");
        let sub_otp = derive_hmac_subkey(&master, "otp");
        let sub_join = derive_hmac_subkey(&master, "join_code");
        let sub_otp2 = derive_hmac_subkey(&master2, "otp");
        assert_ne!(sub_otp, master);
        assert_ne!(sub_otp, sub_join);
        assert_ne!(sub_otp, sub_otp2);
        assert_eq!(sub_otp, derive_hmac_subkey(&master, "otp"));

        // HMAC-SHA256 sign & verify (R2-026)
        let mac = hmac_sha256(&sub_otp, "user@example.com:123456");
        assert_eq!(mac.len(), 32);
        assert!(verify_hmac_sha256(&sub_otp, "user@example.com:123456", &mac));
        assert!(!verify_hmac_sha256(&sub_otp, "user@example.com:123457", &mac));
        assert!(!verify_hmac_sha256(&sub_join, "user@example.com:123456", &mac));
        assert!(!verify_hmac_sha256(&sub_otp, "user@example.com:123456", &mac[..31]));
        let mut bad_mac = mac.clone();
        bad_mac[0] ^= 0x80;
        assert!(!verify_hmac_sha256(&sub_otp, "user@example.com:123456", &bad_mac));

        // Constant-time equality
        assert!(constant_time_eq(b"", b""));
        assert!(constant_time_eq(b"secret-join-code", b"secret-join-code"));
        assert!(!constant_time_eq(b"secret-join-code", b"secret-join-codf"));
        assert!(!constant_time_eq(b"secret", b"secret!"));
        assert!(!constant_time_eq(b"a", b"b"));

        // OTP format & range across 1000 samples
        let mut unique = std::collections::HashSet::new();
        for _ in 0..1000 {
            let otp = generate_otp_6digits();
            assert_eq!(otp.len(), 6);
            assert!(otp.bytes().all(|b| b.is_ascii_digit()));
            unique.insert(otp);
        }
        assert!(unique.len() > 900);
    }

    #[test]
    fn test_hmac_sha256_reference_vectors_and_rng_uniqueness() {
        // Fixed HMAC-SHA256 reference vectors lock byte-for-byte compatibility across hmac/sha2 upgrades.
        let key_0b: [u8; 32] = std::array::from_fn(|_| 0x0bu8);
        assert_eq!(
            hex::encode(hmac_sha256(&key_0b, "Hi There")),
            "198a607eb44bfbc69903a0f1cf2bbdc5ba0aa3f3d9ae3c1c7a3b1696a0b68cf7"
        );
        assert!(verify_hmac_sha256(
            &key_0b,
            "Hi There",
            &hex::decode("198a607eb44bfbc69903a0f1cf2bbdc5ba0aa3f3d9ae3c1c7a3b1696a0b68cf7")
                .unwrap()
        ));

        let key_seq: [u8; 32] = std::array::from_fn(|i| i as u8);
        assert_eq!(
            hex::encode(hmac_sha256(&key_seq, "")),
            "d38b42096d80f45f826b44a9d5607de72496a415d3f4a1a8c88e3bb9da8dc1cb"
        );

        // APICloud domain-separated subkey + OTP MAC fixed vector (protects persisted OTP/join_code hashes).
        let master = derive_aes_key("apicloud-compat-master");
        let subkey = derive_hmac_subkey(&master, "otp");
        assert_eq!(
            hex::encode(subkey),
            "af86fd1f191d5a9768ef57d8f5aea3d641eff08d90169e3515d17cf2be5d7517"
        );
        let mac = hmac_sha256(&subkey, "alice@corp.test:register:123456");
        assert_eq!(
            hex::encode(&mac),
            "6ccd3b83469a252a7edd66f4db14e7a4fe876e9fbd562332140281eae2c42f62"
        );
        assert!(verify_hmac_sha256(
            &subkey,
            "alice@corp.test:register:123456",
            &mac
        ));

        // API key generation produces distinct high-entropy keys (rand regression guard).
        let mut keys = std::collections::HashSet::with_capacity(128);
        let zero_body = "0".repeat(64);
        for _ in 0..128 {
            let (full, hash, prefix, last4) = generate_api_key("sk-");
            assert_eq!(full.len(), 67);
            assert_ne!(&full[3..], zero_body);
            assert_eq!(hash_api_key(&full), hash);
            assert_eq!(prefix.len(), 9);
            assert_eq!(last4.len(), 4);
            assert!(keys.insert(full), "generated API keys must be unique");
        }
    }

    #[test]
    fn test_aes_gcm_v1_frozen_golden_vector_backward_compat() {
        // Frozen AES-256-GCM v1 ciphertext generated independently (nonce = 0x01..=0x0c,
        // key = SHA-256("apicloud-golden-compat-v1-key")) so future aes-gcm/base64 upgrades
        // cannot silently break decryption of persisted DB credentials.
        const GOLDEN_V1: &str =
            "v1:AQIDBAUGBwgJCgsMPnMfiFPO+5pITp5OJwvL8+wXYkMjtiJsl2JRnHZG3deqje8CHQmbkIabzh5y7dmR0jDCCg==";
        let key = derive_aes_key("apicloud-golden-compat-v1-key");
        let wrong_key = derive_aes_key("apicloud-golden-compat-v1-wrong-key");
        assert_eq!(
            decrypt_secret(&key, GOLDEN_V1).unwrap(),
            "apicloud-aes256gcm-v1-golden-payload"
        );
        assert!(decrypt_secret(&wrong_key, GOLDEN_V1).is_err());
    }
}
