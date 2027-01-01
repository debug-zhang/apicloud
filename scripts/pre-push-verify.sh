#!/usr/bin/env bash
# APICloud local pre-push verification script (Bash 3.2 & ShellCheck 0.9.0 clean)
#
# Usage:
#   ./scripts/pre-push-verify.sh [--quick] [--frontend] [--edge] [--no-edge] [--with-coverage] [-h|--help]

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
ROOT_DIR="$(cd "${SCRIPT_DIR}/.." && pwd)"

QUICK_MODE=0
RUN_FRONTEND=0
RUN_EDGE=0
if [ "$(uname -s 2>/dev/null || true)" = "Darwin" ] && [ -f "${ROOT_DIR}/edge/Cargo.toml" ]; then
  RUN_EDGE=1
fi
RUN_COVERAGE=0

print_usage() {
  printf "Usage: %s [--quick] [--frontend] [--edge] [--no-edge] [--with-coverage] [-h|--help]\n" "$0"
  printf "\nOptions:\n"
  printf "  --quick          Run fast Rust unit/guard tests instead of full workspace suite\n"
  printf "  --frontend       Run frontend typecheck, tests, build, and C6 dist check\n"
  printf "  --edge           Run standalone edge/ (apicloud-edge) clippy, zero aws-lc-rs guard, and tests (default ON on macOS)\n"
  printf "  --no-edge        Skip standalone edge/ checks\n"
  printf "  --with-coverage  Run ./scripts/coverage-report.sh --enforce-thresholds\n"
  printf "  -h, --help       Show this help message and exit\n"
}

for arg in "$@"; do
  case "${arg}" in
    --quick)
      QUICK_MODE=1
      ;;
    --frontend)
      RUN_FRONTEND=1
      ;;
    --edge)
      RUN_EDGE=1
      ;;
    --no-edge)
      RUN_EDGE=0
      ;;
    --with-coverage)
      RUN_COVERAGE=1
      ;;
    -h|--help)
      print_usage
      exit 0
      ;;
    *)
      printf "Unknown argument: %s\n" "${arg}" >&2
      print_usage >&2
      exit 2
      ;;
  esac
done

TEST_DATABASE_URL="${TEST_DATABASE_URL:-postgres://apicloud:apicloud_dev_password@127.0.0.1:5439/apicloud_test}"
TEST_REDIS_URL="${TEST_REDIS_URL:-redis://:apicloud_dev_redis_pass@127.0.0.1:6389/15}"

cd "${ROOT_DIR}" || exit 1

printf "==> [Step 1] Sensitive files guard & git diff --check...\n"
forbidden=""
forbidden="$(git ls-files \
  | grep -E '(^|/)(AGENTS\.md|\.agents/|ops/|\.cloudflare/|\.env($|\.)|frontend/(coverage|dist)/|edge/target/|prebuilt/|(id_rsa|id_ed25519)(\.|$))|\.(pem|key|p12|pfx|dump|sql\.bak|sql\.gz)$' \
  | grep -Ev '(^|/)\.env\.example$' || true)"
if [ -n "${forbidden}" ]; then
  printf "ERROR: Forbidden sensitive/local-only files tracked in git:\n" >&2
  printf '%s\n' "${forbidden}" >&2
  exit 1
fi
git diff --check

if command -v shellcheck >/dev/null 2>&1; then
  printf "==> [Step 1.5] ShellCheck (-S warning) on repository shell scripts...\n"
  shellcheck -S warning \
    backend/crates/apicloud-server/assets/codex-apicloud-setup.sh \
    scripts/coverage-report.sh \
    scripts/pre-push-verify.sh
fi

printf "==> [Step 2] Contract verifier unit tests & cross-stack checks...\n"
python3 -m unittest discover -s scripts/tests -p 'test_*.py'
python3 scripts/verify-cross-stack-contracts.py

printf "==> [Step 3] Backend cargo clippy & optional RustSec cargo-audit...\n"
(
  cd "${ROOT_DIR}/backend" || exit 1
  if command -v cargo-audit >/dev/null 2>&1; then
    cargo audit
  fi
  cargo clippy --locked --workspace --all-targets -- -D warnings
)

printf "==> [Step 4] Backend cargo test...\n"
if [ "${QUICK_MODE}" -eq 1 ]; then
  (
    cd "${ROOT_DIR}/backend" || exit 1
    TEST_DATABASE_URL="${TEST_DATABASE_URL}" \
    TEST_REDIS_URL="${TEST_REDIS_URL}" \
    cargo test --locked -p apicloud-core -p apicloud-openai -p apicloud-scheduler
    TEST_DATABASE_URL="${TEST_DATABASE_URL}" \
    TEST_REDIS_URL="${TEST_REDIS_URL}" \
    cargo test --locked -p apicloud-server --lib \
      --test architecture_guard_tests \
      --test infra_runtime_tests \
      --test setup_script_tests
  )
else
  (
    cd "${ROOT_DIR}/backend" || exit 1
    TEST_DATABASE_URL="${TEST_DATABASE_URL}" \
    TEST_REDIS_URL="${TEST_REDIS_URL}" \
    cargo test --locked --workspace
  )
fi

if [ "${RUN_FRONTEND}" -eq 1 ]; then
  printf "==> [Frontend] audit, typecheck, test, build & C6 dist check...\n"
  pnpm --dir frontend audit --prod --audit-level=high
  pnpm --dir frontend typecheck
  pnpm --dir frontend test
  pnpm --dir frontend build
  python3 scripts/verify-cross-stack-contracts.py --check-frontend-dist frontend/dist
fi

if [ "${RUN_EDGE}" -eq 1 ] && [ -f "${ROOT_DIR}/edge/Cargo.toml" ]; then
  printf "==> [Edge] audit, zero aws-lc-rs guard, clippy & tests...\n"
  (
    cd "${ROOT_DIR}/edge" || exit 1
    if command -v cargo-audit >/dev/null 2>&1; then
      cargo audit
    fi
    if cargo tree --locked | grep -qi 'aws-lc'; then
      printf "ERROR: aws-lc-rs detected in edge/ dependency tree!\n" >&2
      exit 1
    fi
    cargo clippy --locked --all-targets -- -D warnings
    cargo test --locked
  )
fi

if [ "${RUN_COVERAGE}" -eq 1 ]; then
  printf "==> [Coverage] Running unified coverage report with threshold enforcement...\n"
  TEST_DATABASE_URL="${TEST_DATABASE_URL}" \
  TEST_REDIS_URL="${TEST_REDIS_URL}" \
  ./scripts/coverage-report.sh --enforce-thresholds
fi

printf "==> All selected pre-push checks PASSED.\n"
