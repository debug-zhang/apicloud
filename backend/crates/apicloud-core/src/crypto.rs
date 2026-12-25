use aes_gcm::{
    Aes256Gcm, Nonce,
    aead::{Aead, KeyInit},
};
use base64::{Engine as _, engine::general_purpose::STANDARD as B64};
use hmac::{Hmac, Mac};
use rand::{Rng, RngCore};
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
    let mut nonce_bytes = [0u8; 12];
    rand::rng().fill_bytes(&mut nonce_bytes);
    let nonce = Nonce::from_slice(&nonce_bytes);
    let ciphertext = cipher
        .encrypt(nonce, plaintext.as_bytes())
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
    let cipher = Aes256Gcm::new_from_slice(key)
        .map_err(|e| AppError::Internal(anyhow::anyhow!("AES key init failed: {e}")))?;
    let plaintext = Zeroizing::new(
        cipher
            .decrypt(Nonce::from_slice(nonce_bytes), ciphertext)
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
    let digest = hasher.finalize();
    let mut out = [0u8; 32];
    out.copy_from_slice(&digest);
    out
}

/// Constant-time byte slice equality check for MAC / join_code verification (F-003, R2-026).
pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && bool::from(a.ct_eq(b))
}

/// Verify HMAC-SHA256 using `hmac::Mac::verify_slice` (R2-026).
pub fn verify_hmac_sha256(key: &[u8; 32], data: &str, expected_mac: &[u8]) -> bool {
    let Ok(mut mac) = <HmacSha256 as Mac>::new_from_slice(key) else {
        return false;
    };
    mac.update(data.as_bytes());
    mac.verify_slice(expected_mac).is_ok()
}

/// HMAC-SHA256 for OTP codes / join codes.
pub fn hmac_sha256(key: &[u8; 32], data: &str) -> Vec<u8> {
    let mut mac = <HmacSha256 as Mac>::new_from_slice(key).expect("HMAC key");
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
}
