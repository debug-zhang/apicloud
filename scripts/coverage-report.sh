#!/usr/bin/env bash
# APICloud Unified Coverage Report (Backend cargo-llvm-cov + Frontend Vitest V8)
#
# Usage:
#   ./scripts/coverage-report.sh [--backend-only | --frontend-only]
#
# Environment overrides:
#   TEST_DATABASE_URL  (default: postgres://apicloud:apicloud_dev_password@127.0.0.1:5439/apicloud_test)
#   TEST_REDIS_URL     (default: redis://:apicloud_dev_redis_pass@127.0.0.1:6389/15)
#   BACKEND_COV_ARGS   (optional extra args for cargo llvm-cov, default: --workspace)
#   FRONTEND_TEST_ARGS (optional extra args for vitest run --coverage)

set -uo pipefail

SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
ROOT_DIR="$(cd "${SCRIPT_DIR}/.." && pwd)"

RUN_BACKEND=1
RUN_FRONTEND=1

for arg in "$@"; do
  case "$arg" in
    --backend-only)
      RUN_BACKEND=1
      RUN_FRONTEND=0
      ;;
    --frontend-only)
      RUN_BACKEND=0
      RUN_FRONTEND=1
      ;;
    -h|--help)
      printf "Usage: %s [--backend-only | --frontend-only]\n" "$0"
      exit 0
      ;;
    *)
      printf "Unknown argument: %s\n" "$arg" >&2
      printf "Usage: %s [--backend-only | --frontend-only]\n" "$0" >&2
      exit 2
      ;;
  esac
done

TEST_DATABASE_URL="${TEST_DATABASE_URL:-postgres://apicloud:apicloud_dev_password@127.0.0.1:5439/apicloud_test}"
TEST_REDIS_URL="${TEST_REDIS_URL:-redis://:apicloud_dev_redis_pass@127.0.0.1:6389/15}"

TMP_DIR="$(mktemp -d "${TMPDIR:-/tmp}/apicloud-cov.XXXXXX")"
cleanup() {
  rm -rf "$TMP_DIR"
}
trap cleanup EXIT

BACKEND_JSON="${TMP_DIR}/backend-llvm-cov.json"
FRONTEND_JSON="${ROOT_DIR}/frontend/coverage/coverage-summary.json"

BACKEND_STATUS=0
FRONTEND_STATUS=0

if [ "$RUN_BACKEND" -eq 1 ]; then
  if ! command -v cargo-llvm-cov >/dev/null 2>&1; then
    printf "[ERR] cargo-llvm-cov not found. Install via: rustup component add llvm-tools-preview && cargo install cargo-llvm-cov --locked\n" >&2
    exit 1
  fi
  printf "==> Running Rust backend coverage (cargo-llvm-cov)...\n"
  (
    cd "${ROOT_DIR}/backend" &&
      if [ -n "${BACKEND_COV_ARGS:-}" ]; then
        # shellcheck disable=SC2086
        TEST_DATABASE_URL="$TEST_DATABASE_URL" \
        TEST_REDIS_URL="$TEST_REDIS_URL" \
        cargo llvm-cov --locked $BACKEND_COV_ARGS --summary-only --json --output-path "$BACKEND_JSON"
      else
        TEST_DATABASE_URL="$TEST_DATABASE_URL" \
        TEST_REDIS_URL="$TEST_REDIS_URL" \
        cargo llvm-cov --locked --workspace --summary-only --json --output-path "$BACKEND_JSON"
      fi
  ) || BACKEND_STATUS=$?
fi

if [ "$RUN_FRONTEND" -eq 1 ]; then
  if ! command -v pnpm >/dev/null 2>&1; then
    printf "[ERR] pnpm not found in PATH.\n" >&2
    exit 1
  fi
  printf "\n==> Running Frontend Vitest V8 coverage...\n"
  (
    cd "$ROOT_DIR" &&
      if [ -n "${FRONTEND_TEST_ARGS:-}" ]; then
        # shellcheck disable=SC2086
        pnpm --dir frontend test:coverage $FRONTEND_TEST_ARGS
      else
        pnpm --dir frontend test:coverage
      fi
  ) || FRONTEND_STATUS=$?
fi

printf "\n"
python3 - "$BACKEND_JSON" "$FRONTEND_JSON" "$RUN_BACKEND" "$RUN_FRONTEND" "$BACKEND_STATUS" "$FRONTEND_STATUS" <<'PY'
import json
import os
import sys
from collections import defaultdict

backend_json, frontend_json, run_be, run_fe, be_rc, fe_rc = (
    sys.argv[1],
    sys.argv[2],
    int(sys.argv[3]),
    int(sys.argv[4]),
    int(sys.argv[5]),
    int(sys.argv[6]),
)

def pct(covered, total):
    return 100.0 if total == 0 else (covered / total) * 100.0

print("================================================================================")
print("                        APICloud Coverage Summary Report                        ")
print("================================================================================")

if run_be:
    print("\n[Backend - Rust (cargo-llvm-cov)]")
    if be_rc != 0 or not os.path.isfile(backend_json):
        print(f"  FAILED (exit code {be_rc})")
    else:
        with open(backend_json, "r", encoding="utf-8") as f:
            data = json.load(f)
        entries = data.get("data", [])
        crate_stats = defaultdict(lambda: [0, 0, 0, 0, 0, 0])  # l_cov, l_tot, f_cov, f_tot, r_cov, r_tot
        total_l = [0, 0]
        total_f = [0, 0]
        total_r = [0, 0]
        for entry in entries:
            for fobj in entry.get("files", []):
                fname = fobj.get("filename", "")
                summary = fobj.get("summary", {})
                lines = summary.get("lines", {})
                funcs = summary.get("functions", {})
                regs = summary.get("regions", {})

                crate = "other"
                marker = "/crates/"
                if marker in fname:
                    rest = fname.split(marker, 1)[1]
                    crate = rest.split("/", 1)[0]

                s = crate_stats[crate]
                s[0] += lines.get("covered", 0)
                s[1] += lines.get("count", 0)
                s[2] += funcs.get("covered", 0)
                s[3] += funcs.get("count", 0)
                s[4] += regs.get("covered", 0)
                s[5] += regs.get("count", 0)

                total_l[0] += lines.get("covered", 0)
                total_l[1] += lines.get("count", 0)
                total_f[0] += funcs.get("covered", 0)
                total_f[1] += funcs.get("count", 0)
                total_r[0] += regs.get("covered", 0)
                total_r[1] += regs.get("count", 0)

        print(f"  {'Crate':<22} {'Lines':>18} {'Functions':>18} {'Regions':>18}")
        print(f"  {'-'*22} {'-'*18} {'-'*18} {'-'*18}")
        for crate in sorted(crate_stats.keys()):
            lc, lt, fc, ft, rc, rt = crate_stats[crate]
            print(
                f"  {crate:<22} "
                f"{pct(lc, lt):6.2f}% ({lc}/{lt})".rjust(18) + " "
                f"{pct(fc, ft):6.2f}% ({fc}/{ft})".rjust(18) + " "
                f"{pct(rc, rt):6.2f}% ({rc}/{rt})".rjust(18)
            )
        print(f"  {'-'*22} {'-'*18} {'-'*18} {'-'*18}")
        print(
            f"  {'BACKEND TOTAL':<22} "
            f"{pct(total_l[0], total_l[1]):6.2f}% ({total_l[0]}/{total_l[1]})".rjust(18) + " "
            f"{pct(total_f[0], total_f[1]):6.2f}% ({total_f[0]}/{total_f[1]})".rjust(18) + " "
            f"{pct(total_r[0], total_r[1]):6.2f}% ({total_r[0]}/{total_r[1]})".rjust(18)
        )

if run_fe:
    print("\n[Frontend - React/TS (Vitest V8)]")
    if fe_rc != 0 or not os.path.isfile(frontend_json):
        print(f"  FAILED (exit code {fe_rc})")
    else:
        with open(frontend_json, "r", encoding="utf-8") as f:
            fe = json.load(f)
        tot = fe.get("total", {})
        print(f"  {'Metric':<18} {'Coverage':>10} {'Covered / Total':>20}")
        print(f"  {'-'*18} {'-'*10} {'-'*20}")
        for label, key in [
            ("Lines", "lines"),
            ("Statements", "statements"),
            ("Branches", "branches"),
            ("Functions", "functions"),
        ]:
            m = tot.get(key, {})
            cov = m.get("covered", 0)
            cnt = m.get("total", 0)
            p = m.get("pct", 0.0)
            print(f"  {label:<18} {p:9.2f}% {f'{cov}/{cnt}':>20}")

print("================================================================================")
PY

if [ "$BACKEND_STATUS" -ne 0 ] || [ "$FRONTEND_STATUS" -ne 0 ]; then
  exit 1
fi
exit 0
