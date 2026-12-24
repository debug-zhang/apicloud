SHELL := /bin/zsh
export PATH := $(HOME)/.cargo/bin:$(HOME)/.local/bin:$(PATH)
export DOCKER_HOST ?= unix://$(HOME)/.colima/default/docker.sock

.PHONY: dev-deps dev-deps-down dev-backend dev-frontend build-frontend build-backend test lint fmt docker-build

dev-deps:
	docker compose -f deploy/docker-compose.dev.yml up -d --wait

dev-deps-down:
	docker compose -f deploy/docker-compose.dev.yml down

dev-backend:
	cd backend && cargo run --bin apicloud

dev-frontend:
	pnpm --dir frontend dev

build-frontend:
	pnpm --dir frontend build

build-backend:
	cd backend && cargo build --release --bin apicloud

fmt:
	cd backend && cargo fmt --all -- --check

lint:
	cd backend && cargo clippy --workspace --all-targets -- -D warnings
	pnpm --dir frontend typecheck
	pnpm --dir frontend lint

test:
	cd backend && cargo test --workspace
	pnpm --dir frontend test

docker-build:
	docker build -f deploy/Dockerfile -t apicloud:local .
