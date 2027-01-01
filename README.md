<div align="center">

<img src="./frontend/public/favicon.svg" alt="APICloud Logo" width="72" height="72" />

# APICloud

**A lightweight, self-hosted OpenAI collaboration gateway for small teams**

*Clean-room Rust & TypeScript · PostgreSQL 19 · Redis 8 · Public-Interest & Non-Commercial*

<p align="center">
  <strong>English</strong> |
  <a href="./README_CN.md">简体中文</a>
</p>

<p align="center">
  <a href="LICENSE"><img src="https://img.shields.io/badge/License-MITNC--1.0-d93025?style=flat-square" alt="License" /></a>
  <a href="CLAUDE.md"><img src="https://img.shields.io/badge/Anthropic_Claude-Opted_Out-dc2626?style=flat-square" alt="Anthropic Claude: Opted Out" /></a>
  <a href="https://github.com/debug-zhang/apicloud/actions/workflows/docker-publish.yml"><img src="https://img.shields.io/github/actions/workflow/status/debug-zhang/apicloud/docker-publish.yml?branch=main&style=flat-square&label=GHCR%20Build" alt="GHCR Build" /></a>
  <img src="https://img.shields.io/badge/Rust-1.101%2B-orange?style=flat-square&logo=rust&logoColor=white" alt="Rust" />
  <img src="https://img.shields.io/badge/TypeScript-7.1%2B-3178C6?style=flat-square&logo=typescript&logoColor=white" alt="TypeScript" />
  <img src="https://img.shields.io/badge/PostgreSQL-19-4169E1?style=flat-square&logo=postgresql&logoColor=white" alt="PostgreSQL 19" />
  <img src="https://img.shields.io/badge/Redis-8-DC382D?style=flat-square&logo=redis&logoColor=white" alt="Redis 8" />
</p>

<p align="center">
  <a href="#-project-description">Project Description</a> •
  <a href="#-capabilities">Capabilities</a> •
  <a href="#-architecture">Architecture</a> •
  <a href="#-quick-start">Quick Start</a> •
  <a href="#-client-integration">Client Integration</a> •
  <a href="#-configuration">Configuration</a> •
  <a href="#-development">Development</a>
</p>

</div>

---

## 📝 Project Description

**APICloud** is a lightweight, self-hosted OpenAI gateway built in **Rust** and **TypeScript** for **small engineering teams**. It provides a single internal entry point to manage authorized OpenAI access, team memberships, routing pools, fair-use quotas, usage analytics, and error diagnostics in one unified console.

Unlike commercial or public-facing multi-provider relay platforms, APICloud is developed as a **public-interest, strictly non-commercial** source-available tool for **private small-team collaboration**: it intentionally omits payment gateways, top-up wallets, billing invoices, and reselling workflows. Virtual USD quotas exist solely as internal fair-use guardrails to keep shared team resources stable.

> [!IMPORTANT]
> - This project is intended **solely for lawful, authorized private deployment and small-team internal collaboration** — including organization-level authentication, OpenAI routing management, usage analytics, and non-monetary fair-use quota governance.
> - Users must lawfully obtain all upstream accounts, API keys, and interface permissions, and must comply with upstream Terms of Service and all applicable laws and regulations.
> - This project is released on a **public-interest, non-commercial basis** with zero built-in monetization, recharge, or API resale functionality.
> - Registration is restricted to an admin-configured organization email domain allowlist (fail-closed in PostgreSQL) and is not intended for anonymous public sign-up.

<!-- -->

> [!WARNING]
> APICloud is **not designed for** and **does not support** operating a public generative AI service or commercial API resale station. Any deployer who exposes generative AI services to the public must independently fulfill all filing, licensing, content safety, real-name verification, log retention, tax, and upstream authorization obligations required by their jurisdiction.

---

## ✨ Capabilities

| Area | What you can do |
| :--- | :--- |
| **OpenAI & Codex Protocols** | Full support for Responses API (HTTP SSE, non-streaming, `/compact`, `/input_tokens`, bidirectional WebSocket), Chat Completions bridge, passive `models-etag` catalog caching, Embeddings, Images, and Alpha Search |
| **High-Performance Routing** | Lock-free `ArcSwap` snapshots, FIFO sticky session queue, Efraimidis–Spirakis weighted Top-K scheduling, `CapacityShed` isolation & overload escape, proxy WAF cooldown & shared-proxy dispersion, adaptive concurrency throttling, and traffic-ratio preview |
| **Zero-Money Quota Governance** | Calendar-window fair-use limits (**1d**: `00:00–23:59`, **7d**: `Mon 00:00–Sun 23:59`; `NULL` = unlimited, `0` = blocked) enforced in 2–3 RTT via Redis 8 integer micro-unit (`10^-8` USD) Lua scripts, plus Admin **1d/7d Quota Planner** recommendations & batch apply |
| **Team Access Control (RBAC)** | Three-tier model in one console: **Member** (self-service API keys, Codex CLI config generator, usage/errors), **TL** (strictly read-only `GET`-only team dashboard), and **Admin** (full governance & audit trail) |
| **Pool Reliability & Diagnostics** | Isolated per-account/proxy HTTP/2 & WebSocket pools with active keepalive, H2 burst-collapse & downgrade, OAuth anti-ban alignment (fingerprint stripping, OS profile & isolated infra cookies), first-output staging & timeouts, configurable 5h/7d & extended quota watermark auto-pause, non-SLA / pre-header `499` audit separation, and rich error-diagnostic context |
| **Unified Web Console** | Embedded React 19 + Tailwind CSS v4 **Luminescent Spatial M3** interface (Light & True Dark) with `⌘K` command palette, inline account status/schedulable switches, proxy expiry tracking & batch import, shareable 3-step OAuth PKCE onboarding, and live log-level reload |

### Protocols & Endpoints

| Interface | Supported Endpoints |
| :--- | :--- |
| **Responses (HTTP & SSE)** | `POST /v1/responses`, `/v1/responses/compact`, `/v1/responses/input_tokens`, `/backend-api/codex/responses` |
| **Responses (WebSocket)** | `GET /v1/responses` (WebSocket upgrade, isolated `ctx_pool`, multi-attempt failover, per-turn settlement) |
| **Chat Completions** | `POST /v1/chat/completions` (automatic Responses SSE/JSON translation & passthrough) |
| **Models Catalog** | `GET /v1/models`, `GET /v1/models/{model}`, `GET /backend-api/codex/models` (Singleflight group-isolated cache) |
| **Multimodal & Search** | `POST /v1/embeddings`, `POST /v1/images/generations`, `POST /v1/images/edits`, `POST /v1/alpha/search` |
| **Self-Service Usage** | `GET /v1/usage`, `GET /v1/usage/errors` |

### Why Lightweight Rust for Small Teams?

- **Minimal Server Cost**: Single static binary + embedded UI with low idle memory footprint in Docker (`linux/amd64` with `tikv-jemallocator`), easily hosted on an entry-level team VPS.
- **Zero-Copy Hot Path**: Single-pass `bytes::Bytes` ingress, `memchr` SSE scanning, bounded `BodyMemoryBudget`, and transactional PostgreSQL `UNNEST` micro-batching keep tail latency low under bursty team coding sessions.
- **Zero Financial Bloat**: No wallets, payment integrations, or commercial billing tables to maintain or audit.

---

## 🏗 Architecture

```mermaid
flowchart TB
    Client["Team Clients (Codex Official Clients / OpenAI SDK)"] --> Ingress["APICloud Gateway (Axum 0.8 + Tokio)"]

    subgraph Core["Rust Data & Control Plane"]
        Ingress --> Auth["Client Allowlist · L1 Moka Cache · BodyMemoryBudget"]
        Auth --> Quota["Redis 8 Atomic Lua Fair-Use Gate (10^-8 USD micro-units)"]
        Quota --> Sched["4-Layer Scheduler (ArcSwap + FIFO Sticky + Overload Escape + Adaptive Concurrency)"]
        Sched --> Pool["Isolated Upstream Pool (HTTP/2 + WSS · Per Account & Proxy)"]
        Pool --> Batch["Transactional Micro-Batcher (UNNEST + quota_reset_at Fence)"]
    end

    Pool --> Proxy["Optional Static Exit Proxies (HTTP / HTTPS / SOCKS5)"]
    Proxy --> OpenAI["Authorized OpenAI Upstream"]

    Quota <--> Redis[("Redis 8\nLua Quotas · Concurrency · Pub/Sub")]
    Batch --> PG[("PostgreSQL 19\nMonthly Partitions · Settings · Audit")]
    Ingress -.-> UI["Embedded React 19 + Tailwind v4 Console\n(Material 3 Light / True Dark)"]
```

---

## ⚡ Quick Start

### Docker Compose (Recommended)

```bash
git clone https://github.com/debug-zhang/apicloud.git
cd apicloud/deploy
cp .env.example .env
```

Edit `.env` to configure your secrets (`POSTGRES_PASSWORD`, `REDIS_PASSWORD`, `JWT_SECRET`, `ENCRYPTION_KEY`, `ADMIN_EMAIL`, `ADMIN_PASSWORD`), then start the stack:

```bash
docker compose up -d
```

> **Tip**: Pre-built `linux/amd64` images are published to GHCR at `ghcr.io/debug-zhang/apicloud:latest`.

Verify service health and readiness:

```bash
curl -fsS http://127.0.0.1:8080/health
# {"service":"apicloud","status":"ok","version":"0.2.0"}

curl -fsS http://127.0.0.1:8080/readyz
# {"postgres":"ok","redis":"ok","status":"ready","version":"0.2.0"}
```

### Initial Team Setup Checklist

1. Sign in at `http://127.0.0.1:8080/login` using your bootstrap `ADMIN_EMAIL` / `ADMIN_PASSWORD`.
2. **Organization Email Allowlist**: Open **Admin → Settings & Scheduling** and configure allowed organization email domain(s) (stored in PostgreSQL; registration stays closed when empty).
3. **Proxies & Routing Groups**: Optionally add static proxies (supports multi-line **Quick Import**) and create routing groups.
4. **Add Team OpenAI Accounts**: Under **Admin → OpenAI Accounts**, complete the 3-step OAuth PKCE flow and bind accounts to routing groups.
5. **Create Teams**: Under **Admin → Teams & Leads**, configure join policy, default routing pool, and default weekly fair-use quota, then optionally assign read-only Team Leads.

---

## 🔌 Client Integration

### Codex CLI (`~/.codex/config.toml`)

```toml
model_provider = "OpenAI"
model = "gpt-6.3-astra"
model_reasoning_effort = "high"

[model_providers.OpenAI]
base_url = "https://your-team-apicloud.example/v1"
experimental_bearer_token = "sk-your-generated-key"
model_catalog_url = "https://your-team-apicloud.example/backend-api/codex/models"
name = "OpenAI"
requires_openai_auth = false
supports_websockets = true
wire_api = "responses"
```

Or run the built-in one-click setup script (macOS / Linux) to merge into `~/.codex/config.toml` non-destructively (preserves MCP servers & profiles, prompts for API key silently without saving to shell history, supports 1–7 model switch and 8 restore):

```bash
bash <(curl -fsSL 'https://your-team-apicloud.example/codex-apicloud-setup.sh')
```

### OpenAI SDK (Python)

```python
from openai import OpenAI

client = OpenAI(
    base_url="https://your-team-apicloud.example/v1",
    api_key="sk-your-generated-key",
)

resp = client.responses.create(
    model="gpt-5.4",
    input="Summarize the key benefits of zero-copy streaming.",
)
print(resp.output_text)
```

---

## ⚙ Configuration

All runtime environment variables are listed in [deploy/.env.example](deploy/.env.example).

| Variable | Required | Default | Description |
| :--- | :---: | :--- | :--- |
| `BIND_HOST` / `SERVER_PORT` | No | `127.0.0.1` / `8080` | HTTP listen address and port |
| `TZ` | No | `Asia/Shanghai` | Business timezone for `1d` / `7d` calendar quota windows |
| `RUST_LOG` | No | `info` | Initial log level (hot-reloadable in Admin Settings) |
| `BODY_MEMORY_BUDGET_MB` / `MAX_BODY_SIZE_BYTES` | No | `512` / `268435456` | Global in-flight request body memory cap and single-request size cap (`256 MiB`) |
| `API_KEY_PREFIX` / `JWT_EXPIRE_HOUR` / `PARTITION_RETENTION_MONTHS` | No | `sk-` / `24` / `12` | Generated API key prefix, JWT TTL in hours, and monthly log partition retention |
| `POSTGRES_USER` / `POSTGRES_PASSWORD` / `POSTGRES_DB` | Yes | — | PostgreSQL 19 credentials (`DATABASE_MAX_CONNECTIONS` defaults to `50` in Compose, `25` in binary) |
| `REDIS_PASSWORD` | Yes | — | Redis 8 authentication password |
| `JWT_SECRET` | Yes | — | 64-char hex secret (`openssl rand -hex 32`) |
| `ENCRYPTION_KEY` | Yes | — | 64-char hex AES-256-GCM key for stored tokens & proxy passwords |
| `ADMIN_EMAIL` / `ADMIN_PASSWORD` | Yes | — | Initial super-admin bootstrap account |
| `TRUST_PROXY_HEADERS` | No | `false` | Trust reverse-proxy forwarding headers (set `true` only behind trusted Nginx/Cloudflare) |
| `TRUSTED_PROXY_CIDRS` / `PROXY_IP_HEADER` | No | *(empty)* | Optional explicit trusted proxy CIDRs and authoritative client IP header (e.g. `cf-connecting-ip` or `x-real-ip`) |
| `CORS_ALLOWED_ORIGINS` | No | *(empty)* | Optional comma-separated CORS origin allowlist (same-origin works without setting this) |
| `PUBLIC_BASE_URL` | No | *(empty)* | Optional canonical public base URL for setup script links |
| `AUTH_EMAIL_VERIFICATION_MODE` | No | `smtp` | `smtp` for real email delivery, `dev_log` for local development |
| `SMTP_HOST` / `SMTP_PORT` / `SMTP_USERNAME` / `SMTP_PASSWORD` / `SMTP_FROM` | No | `587` | Optional SMTP server for registration OTP verification |

> **Security Note**: Allowed organization email domains are **never** hardcoded or stored in `.env`. They are managed exclusively by Admins in **Admin → Settings & Scheduling** and persisted in PostgreSQL.

---

## 📂 Project Structure

```text
apicloud/
├── backend/
│   ├── crates/
│   │   ├── apicloud-core/        # Config, pricing, billing, client gate, AES/JWT, validation
│   │   ├── apicloud-db/          # SQLx PostgreSQL 19 pool, embedded migrations, micro-batcher, monthly partitions
│   │   ├── apicloud-redis/       # Atomic Lua quota/concurrency scripts & Pub/Sub invalidation
│   │   ├── apicloud-scheduler/   # ArcSwap snapshots, FIFO sticky queue, overload escape, adaptive limits
│   │   ├── apicloud-openai/      # Isolated HTTP/WSS pools, protocol transforms, error classifier, OAuth PKCE
│   │   └── apicloud-server/      # Axum 0.8 gateway, RBAC APIs, E2E integration tests
│   └── migrations/               # Embedded SQL migrations
├── frontend/                     # React 19 + TypeScript 7.1 + Tailwind CSS v4 + Vite 8 + Vitest 4
├── deploy/                       # Self-build Dockerfile, CI Dockerfile.prebuilt, Nginx & Compose stacks
├── scripts/                      # Cross-stack contract verifier (C1–C10), pre-push & coverage gates
└── .github/workflows/            # CI verification, GHCR linux/amd64 publish, Trivy & scheduled security audits
```

---

## 🛠 Development

### Prerequisites

- **Rust** `1.101+` (`clippy`, `rustfmt`) + native build tools (`cmake`, `clang`, `make`, `perl`)
- **Node.js** `26+` & **pnpm** `10+`
- **Docker** (PostgreSQL 19 + Redis 8)

### Local Commands

```bash
# Start local PostgreSQL 19 & Redis 8
make dev-deps

# Start Rust backend (runs embedded migrations automatically)
make dev-backend

# Start Vite frontend dev server
make dev-frontend

# Run static checks (clippy -D warnings, tsc), unit/E2E tests, and frontend production build
make lint
make test
make build-frontend

# Run cross-stack contract checks (C1–C10, including built frontend/dist) & pre-push gate
python3 scripts/verify-cross-stack-contracts.py --check-frontend-dist frontend/dist
# pre-push-verify.sh defaults to DB `apicloud_test`; pass `--frontend` to include frontend & dist checks
TEST_DATABASE_URL="postgres://apicloud:apicloud_dev_password@127.0.0.1:5439/apicloud" \
TEST_REDIS_URL="redis://:apicloud_dev_redis_pass@127.0.0.1:6389/15" \
APICLOUD_ALLOW_DESTRUCTIVE_TESTS=1 \
./scripts/pre-push-verify.sh --frontend
```

---

## 🙏 Acknowledgments & License

- This README describes the current source tree.
- Informed by real-world OpenAI gateway protocol practices from the open-source community (including [sub2api](https://github.com/Wei-Shaw/sub2api) and [new-api](https://github.com/QuantumNous/new-api)).
- Licensed under the **MIT + NO CLAUDE License (MITNC-1.0)** — see [LICENSE](LICENSE), [CLAUDE.md](CLAUDE.md), and [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md).
