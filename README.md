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
  <a href="#-performance--best-practices">Performance &amp; Best Practices</a> •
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
| **OpenAI & Codex Protocols** | Full support for Responses API (HTTP SSE, non-streaming, `/compact`, `/input_tokens`, bidirectional WebSocket with incremental `previous_response_id`), Chat Completions bridge, zero-copy pre-compressed (`br`/`gzip`/`zstd`) & passive `models-etag` catalog caching, `>= 16 KiB` non-`/compact` auto-zstd request compression, Embeddings, Images, and Alpha Search |
| **High-Performance Routing** | Lock-free `ArcSwap` snapshots, FIFO sticky session queue, Efraimidis–Spirakis weighted Top-K scheduling, `CapacityShed` isolation & overload escape, proxy WAF cooldown & shared-proxy dispersion, adaptive concurrency throttling, and traffic-ratio preview |
| **Zero-Money Quota Governance** | Calendar-window fair-use limits (**1d**: `00:00–23:59`, **7d**: `Mon 00:00–Sun 23:59`; `NULL` = unlimited, `0` = blocked) enforced in 2–3 RTT via Redis 8 integer micro-unit (`10^-8` USD) Lua scripts, plus Admin **1d/7d Quota Planner** recommendations & batch apply |
| **Team Access Control (RBAC)** | Three-tier model in one console: **Member** (self-service API keys, Codex CLI config generator, usage/errors), **TL** (strictly read-only `GET`-only team dashboard), and **Admin** (full governance & audit trail) |
| **Pool Reliability & Diagnostics** | Isolated per-account/proxy HTTP/2 (300s idle reuse, `TCP_NODELAY`, bounded 30s / 256-entry SSRF-safe DNS cache) & WebSocket pools with active keepalive, H2 burst-collapse & downgrade, OAuth anti-ban alignment (fingerprint stripping, OS profile & isolated infra cookies), progressive SSE/WS first-output commit (1.2s fault-observation grace preserving instant failover), configurable 5h/7d & extended quota watermark auto-pause, non-SLA / pre-header `499` audit separation, and rich error-diagnostic context |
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

> **Tip**: Pre-built `linux/amd64` images are published to GHCR at `ghcr.io/debug-zhang/apicloud:latest` (tracking `main`, including post-`0.2.1` additions such as bounded inbound `zstd`/`gzip` request decoding and setup script option `7` diagnostics; the `v0.2.1` tag predates those `main`-branch commits).

Verify service health and readiness:

```bash
curl -fsS http://127.0.0.1:8080/health
# {"service":"apicloud","status":"ok","version":"0.2.1"}

curl -fsS http://127.0.0.1:8080/readyz
# {"postgres":"ok","redis":"ok","status":"ready","version":"0.2.1"}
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
websocket_connect_timeout_ms = 5000
wire_api = "responses"
```

Or run the built-in one-click setup script (macOS / Linux) to merge into `~/.codex/config.toml` non-destructively (preserves MCP servers & profiles, prompts for API key silently without saving to shell history, supports 1–5 model switch, 6 restore, 7 read-only network & config diagnostics, and `a` macOS Apple Silicon `apicloud-edge` accelerator):

```bash
bash <(curl -fsSL 'https://your-team-apicloud.example/codex-apicloud-setup.sh')
```

> [!TIP]
> **Why `supports_websockets = true` matters**: Codex CLI defaults custom `[model_providers.*]` entries to `supports_websockets = false`, which forces multi-megabyte full conversation history re-uploads over HTTP SSE on every turn. Enabling `supports_websockets = true` switches multi-turn sessions to persistent `wss://` with incremental `previous_response_id` (cutting per-turn upload size by >99%) while automatically falling back to HTTP SSE if a restricted network blocks WebSockets.

### macOS Apple Silicon Local Accelerator (`apicloud-edge`, Optional)

For macOS Apple Silicon (`arm64`) workstations experiencing high cold-dial latency or proxy jitter, APICloud includes a standalone local loopback accelerator (`edge/`, single Rust binary, zero Codex Plugin / zero MCP) listening on `127.0.0.1:18789`:

- **Hot Connection & Tunnel Prewarming**: Persistent HTTP/2 pool (`900s` idle + `25s` H2 `PING`, zero origin `/health` noise), per-route isolated TLS 1.3 session cache (`rustls` + `ring`, shared across H2 & WS on the same route), RFC 8305 Happy Eyeballs dialing, and startup / `/models` / replenish-on-take single-slot prewarmed `TCP + Proxy (HTTP CONNECT / SOCKS5h) + TLS 1.3 (ALPN=http/1.1)` WebSocket tunnel so Codex's `wss://` turns skip cold handshake latency without holding any server concurrency slot.
- **Transparent Single-Frame Zstd Upload & Gate-Safe `/models` SWR Cache**: Compresses eligible `8 KiB–16 MiB` JSON POST payloads with single-frame `zstd` (auto `415` plaintext fallback + 0-byte connect failover across buffered JSON POSTs), deduplicates cold `/models` misses via Singleflight with `zstd → gzip/identity` local transcoding, and serves cached `/v1/models` & `/backend-api/codex/models` in `< 1 ms` with client `If-None-Match` 304 support and instant `401` / permission-`403` eviction.
- **macOS Route & Anti-Hijack Safety**: Reads `scutil --proxy` & env proxies with automatic loop prevention (`508`), validates local loopback traffic via a TCP 4-tuple anti-hijack probe before switching `~/.codex/config.toml` (`base_url` + `model_catalog_url`), supports zero-downtime `reload` (`SIGHUP`) preserving hot H2 pools when routes are unchanged, and manages a `launchd` user agent (`io.apicloud.edge`).

Install and enable directly from menu `a)` of `codex-apicloud-setup.sh`, or manage manually once installed:

```bash
apicloud-edge enable --upstream https://your-team-apicloud.example
apicloud-edge status
apicloud-edge reload
apicloud-edge bench
apicloud-edge doctor
apicloud-edge disable
```

> **Self-hosted binary mirror**: Teams can optionally host `manifest.json` (`no-cache`) and versioned `apicloud-edge-*-darwin-arm64.tar.gz` (`immutable`) under `/downloads/` on their gateway Nginx (see commented `/downloads/` blocks in [deploy/nginx.conf.example](deploy/nginx.conf.example)); `codex-apicloud-setup.sh` automatically falls back to GitHub Releases on `404`.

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

## 🚀 Performance & Best Practices

APICloud is engineered for low-latency coding sessions out of the box, and pairs cleanly with modern Linux + Nginx 1.30+ edge stacks.

### Built-in Gateway Optimizations

| Layer | Default Behavior | Impact |
| :--- | :--- | :--- |
| **Codex WebSocket Transport** | Full `GET /v1/responses` WSS proxy + 8-slot per-bucket idle `UpstreamWsPool` + speculative post-upgrade WSS pre-dial | Eliminates per-turn TLS/HTTP handshakes and multi-MB full-context re-uploads when `supports_websockets = true`, hiding 400–800ms cold proxy+WSS dial latency |
| **Progressive SSE / WS Commit** | Commits staged frames after a `1.2s` fault-observation grace window once `>= 2` staged events arrive including a progress lifecycle frame (`response.in_progress` / `response.output_item.added`), and immediately on `response.output_item.done` | Removes 6–19s blank UI stalls during high-reasoning turns while preserving transparent pre-output failover and configured first-output timeouts |
| **Pre-Compressed Models Cache** | Zero-copy singleflight `models_encoded_l1` (`br` / `gzip` / `zstd` via strict RFC 9110 `Accept-Encoding` + representation-scoped strong `ETag`/`304` + background prewarm) | Cuts ~800 KB Codex model catalog payloads to ~48 KB with `O(1)` memory serving and zero concurrent re-compression spikes |
| **Auto-Zstd Request Compression & Inbound Decoding** | Compresses `>= 16 KiB` non-`/compact` OAuth requests with zstd level 1 (auto uncompressed fallback) and accepts bounded inbound `Content-Encoding: zstd` / `gzip` request bodies (capped zstd window log + strict post-decompression size & memory-budget guards) | Shrinks mid/large HTTP SSE prompts by 70–85% on both ingress (for compressed clients/accelerators) and upstream proxy hops at minimal CPU cost |
| **Low-Latency Socket & Pool Tuning** | Axum `backlog=4096` + per-connection `TCP_NODELAY`; upstream `pool_idle_timeout=300s`, `pool_max_idle_per_host=32`, `TCP_NODELAY`, bounded `30s` / `256`-entry SSRF-safe DNS cache | Keeps hot HTTP/2 & SOCKS5 connections warm across coding think-time and avoids repeated blocking DNS lookups |

### Production Nginx Reverse Proxy (Nginx 1.30+ Stable)

For production deployments, upgrade beyond the minimal starter in [deploy/nginx.conf.example](deploy/nginx.conf.example) with **official Nginx 1.30+ stable** (`http2`, native HTTP/3 `quic`, upstream keep-alive, and large in-memory request buffers):

```nginx
# /etc/nginx/conf.d/apicloud.conf
# IMPORTANT: Map empty $http_upgrade to "" (NOT "close") so upstream keepalive stays active for HTTP/SSE POSTs!
map $http_upgrade $connection_upgrade {
    default upgrade;
    ''      "";
}

upstream apicloud_backend {
    server 127.0.0.1:8080;
    keepalive 128;
    keepalive_requests 50000;
    keepalive_timeout 120s;
}

server {
    listen 443 ssl;
    listen [::]:443 ssl;
    # Open UDP/443 in host & cloud firewalls for HTTP/3 QUIC.
    # Declare `reuseport` on ONLY ONE server per ip:port (the default_server blackhole below;
    # if you omit a separate default_server, append `reuseport` to these two `quic` lines).
    listen 443 quic;
    listen [::]:443 quic;
    http2 on;
    http3 on;
    quic_gso on;
    quic_retry on;
    http2_max_concurrent_streams 512;

    server_name your-team-apicloud.example;
    server_tokens off;

    ssl_certificate     /etc/letsencrypt/live/your-team-apicloud.example/fullchain.pem;
    ssl_certificate_key /etc/letsencrypt/live/your-team-apicloud.example/privkey.pem;
    ssl_protocols       TLSv1.2 TLSv1.3;
    add_header Alt-Svc 'h3=":443"; ma=86400' always;

    # 8 MiB in-memory read buffer for large Codex prompts (also prevents disk spooling on buffered routes)
    client_max_body_size 256m;
    client_body_buffer_size 8m;
    http2_body_preread_size 256k;
    ssl_buffer_size 4k;
    # Keep origin `ssl_early_data` off (default): see TLS tip below regarding 0-RTT replay safety.

    # Client-IP header rule (apply the SAME mode consistently across ALL three `location` blocks below):
    # - Direct (non-CDN) vhost (shown below): overwrite X-Real-IP / X-Forwarded-For with $remote_addr
    #   and clear CF-Connecting-IP "" to prevent client header spoofing.
    # - Behind a trusted CDN (e.g. Cloudflare, with firewall restricted to CDN origin IPs):
    #   set `PROXY_IP_HEADER=cf-connecting-ip` in `.env` and REPLACE those 3 lines in EVERY location with:
    #     proxy_set_header CF-Connecting-IP $http_cf_connecting_ip;
    #     proxy_set_header X-Real-IP        $http_cf_connecting_ip;
    #     proxy_set_header X-Forwarded-For  $http_cf_connecting_ip;

    # Buffer immutable hashed frontend static assets
    location ^~ /assets/ {
        proxy_pass http://apicloud_backend;
        proxy_http_version 1.1;
        proxy_set_header Host              $host;
        proxy_set_header Connection        "";
        proxy_set_header X-Forwarded-Proto https;
        proxy_set_header X-Real-IP         $remote_addr;
        proxy_set_header X-Forwarded-For   $remote_addr;
        proxy_set_header CF-Connecting-IP  "";
        proxy_buffering on;
        proxy_buffers 16 64k;
    }

    # Buffer pre-compressed models catalog endpoints (client-IP headers required for API key IP rules)
    location ~ ^/(?:v1/models|models|backend-api/codex/models)$ {
        proxy_pass http://apicloud_backend;
        proxy_http_version 1.1;
        proxy_set_header Host              $host;
        proxy_set_header Connection        "";
        proxy_set_header X-Forwarded-Proto https;
        proxy_set_header X-Real-IP         $remote_addr;
        proxy_set_header X-Forwarded-For   $remote_addr;
        proxy_set_header CF-Connecting-IP  "";
        proxy_buffering on;
        proxy_buffers 16 64k;
    }

    # Unbuffered SSE streaming & long-lived WebSocket sessions
    location / {
        proxy_pass http://apicloud_backend;
        proxy_http_version 1.1;
        proxy_set_header Host              $host;
        proxy_set_header Upgrade           $http_upgrade;
        proxy_set_header Connection        $connection_upgrade;
        proxy_set_header X-Forwarded-Proto https;
        proxy_set_header X-Real-IP         $remote_addr;
        proxy_set_header X-Forwarded-For   $remote_addr;
        proxy_set_header CF-Connecting-IP  "";

        proxy_socket_keepalive on;
        proxy_buffering off;
        proxy_request_buffering off;
        proxy_read_timeout 1800s;
        proxy_send_timeout 1800s;
    }
}
```

> [!TIP]
> **TLS 1.3 Session Resumption, 0-RTT Safety & Hardening**:
> - Leaving `ssl_session_tickets off` disables TLS 1.3 session resumption in OpenSSL 3. If you enable `ssl_session_tickets on`, store 3 rotating 80-byte keys in memory-only `tmpfs` (e.g. `/run/nginx-tls-tickets/`) and rotate every 12 hours via a `systemd` timer to preserve 36-hour Perfect Forward Secrecy (PFS).
> - Keep origin `ssl_early_data` at its default (`off`): APICloud includes a defense-in-depth RFC 8470 `425 Too Early` guard when proxies forward `Early-Data: 1` on non-idempotent requests or WebSocket upgrades, but raw origin 0-RTT without forwarding `Early-Data $ssl_early_data` would bypass it and expose `POST /v1/responses` and mutating `/api/v1/*` endpoints to replay attacks. If you want 0-RTT for safe `GET`/`HEAD` requests, enable it at the CDN edge (or pass `proxy_set_header Early-Data $ssl_early_data;` and keep non-`GET`/`HEAD` rejected with `425`).
> - Configure a default blackhole `server` covering both TCP and QUIC over IPv4/IPv6 (`listen 443 ssl default_server reuseport backlog=8192 fastopen=256;`, `listen [::]:443 ssl default_server reuseport backlog=8192 fastopen=256;`, `listen 443 quic default_server reuseport;`, `listen [::]:443 quic default_server reuseport;`) with `ssl_reject_handshake on;` to silently drop direct-IP scanners and unknown SNI probes (declaring `reuseport` once per `ip:port` here rather than on business vhosts).

### Linux Host, Container & Edge Routing Tips

- **BBR + Low-Queue `sysctl` Tuning**: Enable `net.core.default_qdisc=fq`, `net.ipv4.tcp_congestion_control=bbr`, `net.ipv4.tcp_notsent_lowat=16384` (minimizes H2/SSE kernel send-buffer bloat), `net.ipv4.tcp_slow_start_after_idle=0`, and `net.core.somaxconn=16384`. On multi-queue (`mq`) virtual NICs, verify `tc qdisc show dev eth0` and attach `fq pacing` per queue if the interface still defaults to `fq_codel`.
- **Zero-NAT Host Networking (Dedicated Gateway Hosts)**: On a dedicated single-purpose VPS, running `apicloud`, PostgreSQL 19, and Redis 8 with `network_mode: host` removes `docker-proxy` / veth / SNAT latency and inherits host TCP tuning directly — **provided all three services strictly bind to `127.0.0.1` (`SERVER_HOST=127.0.0.1` for APICloud, NOT just `BIND_HOST`; ports `8080`, `5432`, `6379`) and host/cloud firewalls block external access**. Remember to set `TRUST_PROXY_HEADERS=true`, `TRUSTED_PROXY_CIDRS=127.0.0.1/32,::1/128`, and `PROXY_IP_HEADER` accordingly.
- **CDN Edge vs. Direct Trade-offs**: Keeping your primary domain behind a CDN/WAF (with HTTP/3, edge 0-RTT for safe `GET`/`HEAD`, H2 Prioritization, Brotli, WebSockets, and free **Smart Tiered Caching** enabled so distant PoPs funnel through a nearby upper-tier node over persistent H2 connections) hides the origin IP and absorbs scans/DDoS. Note that free-tier CDN Anycast may route unproxied cross-border traffic through distant PoPs; rather than exposing the primary origin to `0.0.0.0/0`, prefer either team proxy access, an allowlisted corporate-IP entry, or an isolated low-cost stateless relay hop.
- **Upstream Proxy Hygiene**: Place static SOCKS5/HTTPS exit proxies geographically close to the APICloud host (low TCP RTT), keep `≤ 5` OAuth accounts per proxy, and avoid frequently changing `proxy_id` on active OAuth accounts.

---

## ⚙ Configuration

All runtime environment variables are listed in [deploy/.env.example](deploy/.env.example).

| Variable | Required | Default | Description |
| :--- | :---: | :--- | :--- |
| `SERVER_HOST` / `SERVER_PORT` | No | `127.0.0.1` / `8080` | HTTP listen address and port read by the binary (`127.0.0.1` bare-binary default; Docker images and bridge `docker-compose.yml` set `ENV SERVER_HOST=0.0.0.0`, so `network_mode: host` containers **must** explicitly set `SERVER_HOST=127.0.0.1`) |
| `BIND_HOST` | No | `127.0.0.1` | Host interface binding for Docker Compose bridge `ports:` mapping only (not read by the binary) |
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
├── edge/                         # Standalone Rust macOS Apple Silicon local accelerator (`apicloud-edge`)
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

- This README describes the current `main` source tree (including features added after the `v0.2.1` tag; check `git log` or GitHub Releases for exact tag boundaries).
- Informed by real-world OpenAI gateway protocol practices from the open-source community (including [sub2api](https://github.com/Wei-Shaw/sub2api) and [new-api](https://github.com/QuantumNous/new-api)).
- Licensed under the **MIT + NO CLAUDE License (MITNC-1.0)** — see [LICENSE](LICENSE), [CLAUDE.md](CLAUDE.md), and [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md).
