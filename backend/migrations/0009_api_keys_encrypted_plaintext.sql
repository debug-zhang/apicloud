-- 0009_api_keys_encrypted_plaintext.sql
-- Store AES-256-GCM encrypted API key plaintext so owners can always reveal & copy their own keys.
-- Legacy keys created before this migration remain NULL (one-way SHA-256 hash cannot be reversed).

ALTER TABLE api_keys
    ADD COLUMN IF NOT EXISTS key_encrypted TEXT;
