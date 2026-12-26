# syntax=docker/dockerfile:1.7

# =============================================================================
# Stage 1: Frontend (Node 24 + pnpm + Vite 7 + Pre-compressed .gz/.br)
# =============================================================================
FROM node:26-alpine AS frontend-builder
WORKDIR /src/frontend
RUN npm install -g pnpm@10
COPY frontend/package.json frontend/pnpm-lock.yaml frontend/pnpm-workspace.yaml ./
RUN --mount=type=cache,id=apicloud-pnpm-store,target=/root/.local/share/pnpm/store \
    pnpm install --frozen-lockfile
COPY frontend/ ./
RUN pnpm run typecheck && pnpm run build
# Pre-compress static assets so Axum ServeDir serves .br/.gz directly from page cache
RUN apk add --no-cache brotli gzip && \
    find dist -type f \( -name '*.js' -o -name '*.css' -o -name '*.html' -o -name '*.svg' -o -name '*.json' \) \
      -exec sh -c 'gzip -k -9 "$1" && brotli -k -9 "$1"' _ {} \;

# =============================================================================
# Stage 2: Rust Backend Builder (BoringSSL via wreq + jemalloc, zero openssl-sys)
# =============================================================================
FROM rust:1-bookworm AS backend-builder
WORKDIR /src/backend
RUN apt-get update && apt-get install -y --no-install-recommends \
      cmake clang libclang-dev build-essential perl pkg-config \
    && rm -rf /var/lib/apt/lists/*
COPY LICENSE /src/LICENSE
COPY backend/ ./
RUN --mount=type=cache,id=apicloud-cargo-registry,target=/usr/local/cargo/registry \
    --mount=type=cache,id=apicloud-cargo-git,target=/usr/local/cargo/git \
    --mount=type=cache,id=apicloud-cargo-target,target=/src/backend/target \
    cargo build --release --locked --bin apicloud && \
    mkdir -p /out && \
    cp /src/backend/target/release/apicloud /out/apicloud && \
    strip /out/apicloud

# =============================================================================
# Stage 3: Minimal Non-Root Runtime Image (debian:bookworm-slim)
# =============================================================================
FROM debian:bookworm-slim AS runtime
RUN apt-get update \
    && apt-get upgrade -y --no-install-recommends \
    && apt-get install -y --no-install-recommends \
      ca-certificates tzdata \
    && rm -rf /var/lib/apt/lists/* \
    && groupadd -g 1000 apicloud \
    && useradd -u 1000 -g 1000 -m -s /usr/sbin/nologin apicloud

WORKDIR /app
COPY --from=backend-builder --chown=root:root /out/apicloud /app/apicloud
COPY --from=frontend-builder --chown=root:root /src/frontend/dist /app/static
COPY --chown=root:root LICENSE THIRD_PARTY_NOTICES.md /app/
RUN chmod 0555 /app/apicloud && chmod 0444 /app/LICENSE /app/THIRD_PARTY_NOTICES.md && chmod -R a+rX,go-w,u-w /app/static

LABEL org.opencontainers.image.licenses="LicenseRef-MITNC-1.0"

USER 1000:1000
ENV SERVER_HOST=0.0.0.0 \
    SERVER_PORT=8080 \
    STATIC_DIR=/app/static \
    RUST_LOG=info \
    _RJEM_MALLOC_CONF=dirty_decay_ms:5000,muzzy_decay_ms:5000

EXPOSE 8080
HEALTHCHECK --interval=15s --timeout=3s --start-period=10s --retries=3 \
  CMD ["/app/apicloud", "healthcheck"]

ENTRYPOINT ["/app/apicloud"]
