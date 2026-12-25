-- Per-proxy configurable account density limit (default 5)
ALTER TABLE proxies
    ADD COLUMN IF NOT EXISTS max_accounts INT NOT NULL DEFAULT 5
    CHECK (max_accounts >= 1 AND max_accounts <= 100);
