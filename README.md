# APICloud

[![License: MITNC-1.0](https://img.shields.io/badge/License-MITNC--1.0-red.svg)](LICENSE)
[![Rust](https://img.shields.io/badge/Rust-1.101%2B-orange.svg)](https://www.rust-lang.org/)
[![TypeScript](https://img.shields.io/badge/TypeScript-7.1%2B-3178C6.svg)](https://www.typescriptlang.org/)

[English](README.md) | [简体中文](README_CN.md)

**APICloud** is a clean-room, high-performance **OpenAI-only API relay and team quota governance platform** written in **Rust** and **TypeScript**, backed by **PostgreSQL** and **Redis**.

---

## Key Highlights

- **Pure OpenAI & Codex Full Protocol Support**
  - `POST /v1/responses` (HTTP SSE streaming, non-streaming, `/v1/responses/compact`, `/v1/responses/input_tokens`, `/backend-api/codex/responses`)
  - `GET /v1/responses` (WebSocket relay with handshake-isolated `ctx_pool`, exclusive per-turn checkout, background `Ping`/`Pong` keepalive, and per-turn quota admission/settlement)
  - `POST /v1/chat/completions` (automatic OAuth → Responses bridge + API Key passthrough)
  - `GET /v1/models` & `GET /v1/models/{model}` (with built-in group-policy-isolated Singleflight Codex Manifest caching & shrunk-catalog poisoning protection)
  - `POST /v1/embeddings`, `POST /v1/images/generations`, `POST /v1/images/edits`, `POST /v1/alpha/search`
  - **Strict Client Access Control (aligned with `sub2api`)**: gateway allows **Codex CLI** and **OpenAI SDK** clients only (rejecting Claude Code, browsers, and unauthorized clients), plus per-account **Codex Official Clients Only** toggle for OpenAI OAuth accounts
  - `GET /v1/usage`, `GET /v1/usage/errors`, `GET /v1/sub2api/billing` (API Key self-service metrics & sanitized error diagnostics)
- **Built for Extreme Performance (Rust + Zero-Copy Hot Path)**
  - Single-pass `bytes::Bytes` ingress & zero-copy `memchr` SSE framing with `tikv-jemallocator`
  - **2–3 RTT Redis hot path** using atomic Lua scripts with fixed-point integer micro-units (`10^-8` USD) and `CACHE_MISS` micro-batch flush barrier
  - Lock-free `ArcSwap` scheduler snapshots, `DashMap` per-`(account_id, proxy_id, protocol_mode)` connection pools, and transactional PostgreSQL `UNNEST` micro-batch settlement
  - Unified `wreq` BoringSSL Firefox TLS/HTTP2/WebSocket fingerprint pool for `chatgpt.com` & `auth.openai.com`
- **Production-Hardened Reliability**
  - Two-phase scheduling: strict FIFO sticky wait queue (with `2s` short-lease heartbeat & RAII disconnect release) before Efraimidis–Spirakis weighted random Top-K overflow
  - First-Output Staging with in-stream `server_is_overloaded` soft-cooldown + seamless failover, plus `invalid_encrypted_content` auto-strip retry
  - First-class 8-tier runtime account status (including live `quota_paused`), automatic subscription expiry sync, and `proxy_id` modification safety lock
- **Zero-Money Team Quota Governance & Unified Google-Aesthetic Console**
  - **No billing/payment bloat**: virtual USD quota windows (`1d` 00:00–23:59 / `7d` Mon 00:00–Sun 23:59 / `total`) strictly enforce `NULL` = unlimited and `0` = blocked
  - **Admin-managed DB email domain allowlist** (always enforced, never hardcoded, never stored in `.env`) + strict ASCII single-account-per-email uniqueness + OTP verification
  - **Three-tier RBAC** in one Material 3 / Google Cloud–inspired Light & True Dark UI:
    - **Member**: self-register, join a team, manage multiple API keys (with Codex CLI `env_key` config generator), view channel availability pulse matrix, usage & sanitized error logs
    - **Team Lead (TL)**: full member capabilities + strict read-only team console (all team members, masked keys, usage/error logs, and anonymized pool health)
    - **Admin**: full platform governance, interactive weighted scheduler simulator, one-click atomic quota reset, account/proxy/team/setting management, and audit logs

---

## Architecture

```text
Clients (Codex CLI / OpenAI SDK)
  │
  ▼
APICloud (Axum 0.8 + Tokio + /app/static)
  ├── Ingress & Auth (Client Gate + L1 moka + Negative Cache + BodyMemoryBudget)
  ├── 4-Layer Weighted Scheduler (ArcSwap + FIFO Sticky Queue + Weighted Shuffle)
  ├── Unified OAuth Pool (wreq BoringSSL Firefox · HTTP + WSS · per account+proxy)
  ├── API Key Pool (wreq HTTP/2 PING · per account+proxy)
  ├── Singleflight Models Cache (group_policy_hash isolated · Health Gate)
  ├── Transactional Micro-Batcher (Dedup sorted · quota_reset_at fence · Graceful Drain)
  ├── PostgreSQL (latest stable · UUIDv7 monthly partitions + DEFAULT fallback)
  └── Redis 8 (Atomic Lua · integer micro-units · PSUBSCRIBE wakeup)
```

---

## Quick Start (Docker Compose)

```bash
git clone https://github.com/debug-zhang/apicloud.git
cd apicloud/deploy
cp .env.example .env
# Edit .env: set POSTGRES_PASSWORD, REDIS_PASSWORD, JWT_SECRET, ENCRYPTION_KEY, ADMIN_EMAIL, ADMIN_PASSWORD
docker compose up -d
```

Check health:

```bash
curl -fsS http://127.0.0.1:8080/health
```

Then sign in as Admin at `http://127.0.0.1:8080/login`, configure your allowed registration email domain(s) under **Admin → Settings → Registration**, create a routing pool and team, and add your OpenAI accounts.

---

## Development

### Prerequisites

- **Rust** latest stable (`1.101+`) with `clippy` & `rustfmt`
- **Node.js** `24+` & **pnpm** `10+` (TypeScript `7.1+`)
- **Docker** (PostgreSQL + Redis)
- Native build tools for BoringSSL/jemalloc (`cmake`, `clang`, `make`, `perl`)

### Run Locally

```bash
# Start local Postgres + Redis
make dev-deps

# Run Rust backend
make dev-backend

# Run TypeScript frontend (Vite)
make dev-frontend

# Run full checks & tests
make test
```

---

## License

APICloud is licensed under the **MIT + NO CLAUDE License (MITNC-1.0)** — see [LICENSE](LICENSE) and [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md).
