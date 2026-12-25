<div align="center">

# APICloud

**High-Performance, OpenAI-Only API Relay & Team Quota Governance Platform**

*Clean-room Rust & TypeScript architecture · PostgreSQL 19 · Redis 8 · Zero-Money Team Governance*

[![License: MITNC-1.0](https://img.shields.io/badge/License-MITNC--1.0-d93025?style=flat-square)](LICENSE)
[![Build](https://img.shields.io/github/actions/workflow/status/debug-zhang/apicloud/docker-publish.yml?branch=main&style=flat-square&label=GHCR%20Build)](https://github.com/debug-zhang/apicloud/actions/workflows/docker-publish.yml)
[![Rust](https://img.shields.io/badge/Rust-1.101%2B-orange?style=flat-square&logo=rust&logoColor=white)](https://www.rust-lang.org/)
[![TypeScript](https://img.shields.io/badge/TypeScript-7.1%2B-3178C6?style=flat-square&logo=typescript&logoColor=white)](https://www.typescriptlang.org/)
[![PostgreSQL](https://img.shields.io/badge/PostgreSQL-19-4169E1?style=flat-square&logo=postgresql&logoColor=white)](https://www.postgresql.org/)
[![Redis](https://img.shields.io/badge/Redis-8-DC382D?style=flat-square&logo=redis&logoColor=white)](https://redis.io/)

**English** · [简体中文](README_CN.md)

[Why APICloud](#-why-apicloud) · [Features](#-core-features) · [Architecture](#-architecture) · [Quick Start](#-quick-start) · [Client Usage](#-client-integration) · [Configuration](#-configuration) · [Development](#-development)

</div>

---

## ✨ Why APICloud?

Most LLM API gateways try to bundle dozens of providers, payment wallets, and legacy admin dashboards into one heavy monolith. **APICloud** takes the opposite approach: it is laser-focused on **OpenAI & Codex relay performance, account longevity, and enterprise team quota governance**.

| Dimension | APICloud | Typical Multi-Provider Gateways |
| :--- | :--- | :--- |
| **Runtime Footprint** | Single Rust binary + static UI (**~6 MiB idle RSS** measured in production Docker) | 150–500+ MiB runtime memory |
| **Hot Path Latency** | Zero-copy `bytes::Bytes` + `memchr` SSE framing + **2–3 RTT Redis Lua** | Multi-hop JSON decode/re-encode + DB roundtrips |
| **Quota Accuracy** | Fixed-point integer micro-units (`10^-8` USD) + ABA `quota_reset_at` fence | Floating-point drift & race conditions under concurrency |
| **Quota Model** | **Zero-money virtual USD limits** (`1d` / `7d` calendar windows) for teams | Complex top-up wallets, invoices & recharge flows |
| **Account Protection** | BoringSSL Firefox TLS/H2/WSS pool, 5h/7d auto-pause thresholds, proxy change lock | Shared generic HTTP clients & manual recovery |
| **Operations Console** | Unified Material 3 Light / True Dark UI covering Member, Read-Only TL & Admin | Fragmented status, panel & admin apps |

---

## 🚀 Core Features

### 1. Full OpenAI & Codex Protocol Coverage

| Endpoint | Capabilities |
| :--- | :--- |
| `POST /v1/responses` | HTTP SSE streaming, non-streaming, `/v1/responses/compact`, `/v1/responses/input_tokens`, `/backend-api/codex/responses` |
| `GET /v1/responses` | Bidirectional WebSocket relay with handshake-isolated `ctx_pool`, exclusive per-turn lease, background `Ping`/`Pong` keepalive, and per-turn quota settlement |
| `POST /v1/chat/completions` | Automatic OAuth → Responses SSE/JSON translation + direct passthrough |
| `GET /v1/models` & `/{model}` | Group-policy-isolated Singleflight Codex Manifest cache with shrunk-catalog poisoning gate |
| `POST /v1/embeddings` · `/v1/images/*` · `/v1/alpha/search` | Native OpenAI embeddings, image generations/edits, and Codex alpha search |
| `GET /v1/usage` · `/v1/usage/errors` | Self-service API Key consumption metrics and sanitized error diagnostics |

- **Strict Client Access Control**: Gateway allows **Codex CLI** and **OpenAI SDK** clients by default (rejecting browsers, curl, and unauthorized clients), with both a global strict toggle and per-account **Codex Official Clients Only** switch for OAuth accounts.

### 2. Zero-Copy Rust Engine & Production Reliability

- **High-Throughput Data Plane**: Built on Axum 0.8 + Tokio + `tikv-jemallocator`, using single-pass `bytes::Bytes` ingress, zero-copy `memchr` SSE inspection, and a bounded `BodyMemoryBudget` guard.
- **Lock-Free 4-Layer Scheduling**:
  1. `ArcSwap` immutable routing snapshots with zero-lock reads on the hot path.
  2. Strict FIFO sticky session wait queue (`2s` short-lease heartbeat + RAII disconnect release).
  3. Efraimidis–Spirakis weighted random Top-K overflow (configurable priority & load weights).
  4. Real-time **Interactive Weighted Scheduler Simulator** in Admin UI to preview pool traffic distribution before applying changes.
- **Resilient Upstream Protection**:
  - Unified `wreq` **BoringSSL Firefox TLS/HTTP2/WebSocket** fingerprint pool isolated per `(account_id, proxy_id, protocol_mode)` with H2 `PING` health probes.
  - **First-Output Staging**: detects in-stream `server_is_overloaded` before first token delivery, applies soft cooldown, and fails over seamlessly; automatically strips `invalid_encrypted_content` on cross-account retries.
  - **Proactive OAuth Token Refresh** with Redis distributed lock (both background 10-minute lookahead and on-demand 401 retry).
  - **Per-Account & Global Quota Auto-Pause**: 5h / 7d usage watermark monitoring with global defaults (`Admin → Settings`) and per-account overrides (`0` = disabled, blank = inherit global), plus automatic recovery on window reset.

### 3. Zero-Money Team Governance & Three-Tier RBAC

No billing ledgers, no top-ups, no payment webhooks. Quotas are pure engineering guardrails using calendar windows (**1d**: `00:00–23:59`, **7d**: `Mon 00:00–Sun 23:59`; `NULL` = unlimited, `0` = blocked).

| Role | Permissions & Console Scope |
| :--- | :--- |
| **Member** | Self-register with admin-approved email domain + SMTP OTP · Join a team · Create/revoke multiple API keys with built-in Codex CLI config generator · View channel availability pulse matrix (`3h` / `12h` / `24h` / `3d`), personal usage & sanitized error logs |
| **Team Lead (TL)** | Full Member capabilities **plus** a strictly **read-only (`GET`-only)** Team Console: inspect all team members & quotas, masked team keys, team usage/error logs, and anonymized pool health |
| **Admin** | Full platform governance: manage teams (with one-click member quota sync), users, routing groups (with direct account binding picker), OAuth PKCE shareable 3-step account onboarding, quick batch proxy import & custom density thresholds, global settings, live log level reload, and audit logs |

---

## 🏗 Architecture

```mermaid
flowchart TB
    Client["Codex CLI / OpenAI SDK"] --> Ingress["APICloud Gateway (Axum 0.8 + Tokio)"]

    subgraph Core["Rust Data & Control Plane"]
        Ingress --> Auth["Client Gate · L1 Moka Cache · BodyMemoryBudget"]
        Auth --> Quota["Redis 8 Atomic Lua Gate (10^-8 USD micro-units)"]
        Quota --> Sched["4-Layer Scheduler (ArcSwap + FIFO Sticky + Weighted Top-K)"]
        Sched --> Pool["wreq BoringSSL Firefox Pool (HTTP/2 + WSS · per Account & Proxy)"]
        Pool --> Batch["Transactional Micro-Batcher (UNNEST + quota_reset_at Fence)"]
    end

    Pool --> Proxy["Static Exit Proxies (HTTP / HTTPS / SOCKS5)"]
    Proxy --> OpenAI["OpenAI / ChatGPT Codex Upstream"]

    Quota <--> Redis[("Redis 8\nLua Quota · Concurrency · Pub/Sub")]
    Batch --> PG[("PostgreSQL 19\nMonthly Partitions · Settings · Audit")]
    Ingress -.-> UI["Embedded React 19 + Tailwind v4 Console\n(Material 3 Light / True Dark)"]
```

---

## ⚡ Quick Start

### Option A: Docker Compose (Recommended)

```bash
git clone https://github.com/debug-zhang/apicloud.git
cd apicloud/deploy
cp .env.example .env
```

Edit `.env` and fill in your secrets (`POSTGRES_PASSWORD`, `REDIS_PASSWORD`, `JWT_SECRET`, `ENCRYPTION_KEY`, `ADMIN_EMAIL`, `ADMIN_PASSWORD`), then launch:

```bash
docker compose up -d
```

> **Tip**: Pre-built `linux/amd64` images are published automatically to GHCR at `ghcr.io/debug-zhang/apicloud:latest`.

Verify service health:

```bash
curl -fsS http://127.0.0.1:8080/health
# {"service":"apicloud","status":"ok","version":"0.1.0"}
```

### Initial Setup Checklist

1. Open `http://127.0.0.1:8080/login` and sign in with your bootstrap `ADMIN_EMAIL` / `ADMIN_PASSWORD`.
2. **Registration Domain Allowlist**: Go to **Admin → Settings** and add your organization's allowed email domain(s) (persisted in PostgreSQL; fail-closed when empty).
3. **Proxies & Routing Groups**: Add static exit proxies (supports multi-line **Quick Import** like `socks5://user:pass@host:port`) and create a routing group.
4. **Onboard OpenAI Accounts**: Under **Admin → Accounts**, click **OAuth PKCE Authorization** to generate a shareable 30-minute link and paste the callback URL/code.
5. **Create Teams**: Under **Admin → Teams**, configure join policy, default routing pool, and default weekly quota.

---

## 🔌 Client Integration

### Codex CLI (`~/.codex/config.toml`)

```toml
model_provider = "apicloud"
model = "gpt-6.3-astra"

[model_providers.apicloud]
name = "APICloud"
base_url = "https://your-apicloud-domain.example/v1"
env_key = "APICLOUD_API_KEY"
wire_api = "responses"
```

```bash
export APICLOUD_API_KEY="sk-your-generated-key"
codex
```

### OpenAI SDK (Python / Node.js)

```python
from openai import OpenAI

client = OpenAI(
    base_url="https://your-apicloud-domain.example/v1",
    api_key="sk-your-generated-key",
)

resp = client.responses.create(
    model="gpt-6.3-astra",
    input="Summarize the key benefits of zero-copy streaming.",
)
print(resp.output_text)
```

---

## ⚙ Configuration

All runtime environment variables are documented in [deploy/.env.example](deploy/.env.example).

| Variable | Required | Default | Description |
| :--- | :---: | :--- | :--- |
| `BIND_HOST` / `SERVER_PORT` | No | `127.0.0.1` / `8080` | HTTP listen address and port |
| `TZ` | No | `Asia/Shanghai` | Business timezone for `1d` / `7d` calendar quota windows |
| `RUST_LOG` | No | `info` | Initial log level (hot-reloadable in Admin Settings) |
| `BODY_MEMORY_BUDGET_MB` | No | `512` | Global in-flight request body memory cap |
| `POSTGRES_USER` / `POSTGRES_PASSWORD` / `POSTGRES_DB` | Yes | — | PostgreSQL 19 credentials |
| `REDIS_PASSWORD` | Yes | — | Redis 8 authentication password |
| `JWT_SECRET` | Yes | — | 64-char hex secret (`openssl rand -hex 32`) |
| `ENCRYPTION_KEY` | Yes | — | 64-char hex AES-256-GCM key for stored tokens & proxy passwords |
| `ADMIN_EMAIL` / `ADMIN_PASSWORD` | Yes | — | Initial super-admin bootstrap account |
| `SMTP_HOST` / `SMTP_PORT` / `SMTP_USERNAME` / `SMTP_PASSWORD` / `SMTP_FROM` | No | `587` | SMTP server for email registration & password-reset OTP |

> **Security Note**: Allowed registration email domains are **never** hardcoded or stored in `.env`. They are managed exclusively by Admins via **Admin → Settings** and stored in PostgreSQL.

---

## 📂 Project Structure

```text
apicloud/
├── backend/
│   ├── crates/
│   │   ├── apicloud-core/        # Config, pricing, billing, client gate, AES/JWT, validation
│   │   ├── apicloud-db/          # SQLx PostgreSQL 19 pool, embedded migrations, monthly partitions
│   │   ├── apicloud-redis/       # Atomic Lua quota/concurrency scripts & Pub/Sub invalidation
│   │   ├── apicloud-scheduler/   # ArcSwap snapshots, FIFO sticky queue, weighted Top-K, quota pause
│   │   ├── apicloud-openai/      # wreq BoringSSL Firefox HTTP/WSS pool, SSE inspector, OAuth PKCE
│   │   └── apicloud-server/      # Axum 0.8 gateway, RBAC APIs, micro-batcher, E2E integration tests
│   └── migrations/               # Embedded SQL migrations
├── frontend/                     # React 19 + TypeScript 7.1 + Tailwind CSS v4 + Vite + Vitest
├── deploy/                       # Multi-stage BuildKit Dockerfile & Docker Compose stacks
└── .github/workflows/            # Automated GHCR linux/amd64 container builds
```

---

## 🛠 Development

### Prerequisites

- **Rust** `1.101+` (`clippy`, `rustfmt`) + native BoringSSL/jemalloc toolchain (`cmake`, `clang`, `make`, `perl`)
- **Node.js** `24+` & **pnpm** `10+`
- **Docker** (PostgreSQL 19 + Redis 8)

### Local Commands

```bash
# Start local PostgreSQL 19 & Redis 8
make dev-deps

# Start Rust backend with auto-migrations
make dev-backend

# Start Vite frontend dev server
make dev-frontend

# Run full workspace checks (clippy -D warnings, Rust unit + E2E tests, tsc, Vitest, Vite build)
make test
```

---

## 🙏 Acknowledgments & License

- Inspired by the operational lessons and protocol compatibility of [sub2api](https://github.com/Wei-Shaw/sub2api).
- Licensed under the **MIT + NO CLAUDE License (MITNC-1.0)** — see [LICENSE](LICENSE) and [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md).
