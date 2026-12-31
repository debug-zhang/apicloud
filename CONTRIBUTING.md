# Contributing to APICloud

Thank you for your interest in contributing to **APICloud**. This guide covers project scope, local development setup, verification gates, and pull request expectations.

## Project Scope & Non-Goals

APICloud is a lightweight, self-hosted, **public-interest and non-commercial** OpenAI collaboration gateway designed for **small engineering teams**.

Before investing time in a large feature, please confirm it aligns with the project scope. The following are explicitly **out of scope** and will not be merged:

- Commercial billing, payment gateways, top-up wallets, invoicing, or API resale workflows.
- Non-OpenAI provider proxies (for example, Anthropic / Claude or Gemini relay endpoints).
- Anonymous public sign-up flows or bypassing the PostgreSQL-backed organization email domain allowlist.

If you are unsure whether a change fits, open an issue first to discuss the design before writing code.

## Community Standards & License

- **Code of Conduct**: All participation is governed by the [Code of Conduct](CODE_OF_CONDUCT.md).
- **Security**: Never disclose security vulnerabilities in public issues or PRs. Follow [SECURITY.md](SECURITY.md).
- **Language**: Please write GitHub issues, pull requests, commit messages, and code comments in **English**. User-facing overview updates should keep [README.md](README.md) and [README_CN.md](README_CN.md) in sync.
- **License**: By contributing, you agree that your contributions will be licensed under the project's [MIT + NO CLAUDE License (MITNC-1.0)](LICENSE).

## Repository Layout

```text
apicloud/
├── backend/
│   ├── crates/
│   │   ├── apicloud-core/        # Config, pricing, client gate, AES/JWT, validation
│   │   ├── apicloud-db/          # SQLx PostgreSQL 19 pool, embedded migrations, micro-batcher
│   │   ├── apicloud-redis/       # Atomic Lua quota/concurrency scripts & Pub/Sub invalidation
│   │   ├── apicloud-scheduler/   # ArcSwap snapshots, FIFO sticky queue, overload escape
│   │   ├── apicloud-openai/      # Isolated HTTP/WSS pools, protocol transforms, OAuth PKCE
│   │   └── apicloud-server/      # Axum 0.8 gateway, RBAC APIs, setup script, E2E tests
│   └── migrations/               # Embedded SQL migrations
├── frontend/                     # React 19 + TypeScript 7.1 + Tailwind CSS v4 + Vite 8 + Vitest 4
├── deploy/                       # Dockerfiles, Nginx example & Docker Compose templates
├── scripts/                      # Cross-stack contract verifier (C1–C10), pre-push & coverage gates
└── .github/workflows/            # CI, GHCR image publish & scheduled security workflows
```

## Local Development Setup

### Prerequisites

- **Rust** `1.101+` with `clippy` and `rustfmt`
- Native build toolchain for BoringSSL (`wreq`): `cmake`, `clang`, `make`, `perl`, `pkg-config` (plus `libclang-dev` / `build-essential` on Linux)
- **Node.js** `26+` and **pnpm** `10+`
- **Docker** (used to run local PostgreSQL 19 and Redis 8)

### Starting Local Dependencies & Dev Servers

```bash
# 1. Start local PostgreSQL 19 (port 5439) and Redis 8 (port 6389)
docker compose -f deploy/docker-compose.dev.yml up -d --wait

# 2. Run the Rust backend (dev defaults match docker-compose.dev.yml; migrations run automatically)
cd backend && cargo run --bin apicloud

# 3. Install frontend dependencies and start the Vite dev server (in a separate terminal)
pnpm --dir frontend install --frozen-lockfile
pnpm --dir frontend dev
```

To stop the local database and Redis containers:

```bash
docker compose -f deploy/docker-compose.dev.yml down
```

> **Note**: Convenience targets in [Makefile](Makefile) default to `SHELL := /bin/zsh` and Colima's `DOCKER_HOST`. The direct commands above work across macOS and Linux with any Docker runtime.

## Running Checks & Tests

All pull requests must pass the same quality gates enforced in [.github/workflows/ci.yml](.github/workflows/ci.yml).

### Backend Checks

```bash
cd backend
cargo clippy --locked --workspace --all-targets -- -D warnings
```

Please format only the Rust code you touch (avoid running `cargo fmt --all` across unrelated files so pull requests remain focused).

The backend database/Redis integration test suites under `backend/crates/apicloud-server/tests/` (`integration_tests`, `contract_and_matrix_tests`, `ctl_*`, `gw_*`, `protocol_perf_and_invariants_tests`, and `redis_db_anomaly_tests`) reset database and Redis state between runs. As a safety guard, they require `TEST_DATABASE_URL` and `TEST_REDIS_URL` to be set explicitly (and refuse to run against the default `apicloud` database or Redis DB `0` unless `APICLOUD_ALLOW_DESTRUCTIVE_TESTS=1` is provided). The offline static/script guard suites (`architecture_guard_tests`, `setup_script_tests`, and `infra_runtime_tests`) do not require PostgreSQL or Redis.

Against the local `deploy/docker-compose.dev.yml` containers:

```bash
cd backend
TEST_DATABASE_URL="postgres://apicloud:apicloud_dev_password@127.0.0.1:5439/apicloud" \
TEST_REDIS_URL="redis://:apicloud_dev_redis_pass@127.0.0.1:6389/15" \
APICLOUD_ALLOW_DESTRUCTIVE_TESTS=1 \
cargo test --locked --workspace
```

### Frontend Checks

```bash
pnpm --dir frontend install --frozen-lockfile
pnpm --dir frontend typecheck
pnpm --dir frontend test
pnpm --dir frontend build
```

### Codex Setup Script & Cross-Stack Contracts Check

If you modify `backend/crates/apicloud-server/assets/codex-apicloud-setup.sh`, verify syntax, ShellCheck compliance, and PTY behavior (keeping macOS default Bash 3.2 and BSD `awk` compatibility):

```bash
/bin/bash -n backend/crates/apicloud-server/assets/codex-apicloud-setup.sh
cd backend && cargo test --locked -p apicloud-server --test setup_script_tests
```

Before opening a pull request, after running `pnpm --dir frontend build`, run the cross-stack contract verifier (C1–C10) and pre-push gate (note that `pre-push-verify.sh` defaults to database `apicloud_test` and includes frontend/dist checks when `--frontend` is passed):

```bash
python3 scripts/verify-cross-stack-contracts.py --check-frontend-dist frontend/dist
TEST_DATABASE_URL="postgres://apicloud:apicloud_dev_password@127.0.0.1:5439/apicloud" \
TEST_REDIS_URL="redis://:apicloud_dev_redis_pass@127.0.0.1:6389/15" \
APICLOUD_ALLOW_DESTRUCTIVE_TESTS=1 \
./scripts/pre-push-verify.sh --frontend
```

## Pull Request Guidelines

1. **Fork and branch** from `main` with a focused, descriptive branch name (e.g., `fix/ws-reauth-race` or `feat/usage-export`).
2. **Keep commits atomic** and follow [Conventional Commits](https://www.conventionalcommits.org/) (`feat:`, `fix:`, `perf:`, `refactor:`, `docs:`, `test:`, `chore:`).
3. **Add regression tests** for bug fixes, RBAC rules, quota accounting, protocol handling, or frontend state transitions.
4. **Preserve security invariants**:
   - Keep Team Lead (`team_role = 'tl'`) endpoints strictly read-only with no cross-team or credential leaks.
   - Never hardcode or store allowed organization email domains in `.env`.
   - Use character-safe string truncation (`.chars().take(n)`) rather than raw UTF-8 byte slicing.
   - Never commit `.env*`, real tokens, private keys, or environment-specific local files.
5. **Complete the PR template** with clear motivation, linked issues, and verification output.
