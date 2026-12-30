#!/usr/bin/env bash
# APICloud Unified Coverage Report (Backend cargo-llvm-cov + Frontend Vitest V8)
#
# Usage:
#   ./scripts/coverage-report.sh [--backend-only | --frontend-only] [--enforce-thresholds]
#
# Environment overrides:
#   TEST_DATABASE_URL                 (default: postgres://apicloud:apicloud_dev_password@127.0.0.1:5439/apicloud_test)
#   TEST_REDIS_URL                    (default: redis://:apicloud_dev_redis_pass@127.0.0.1:6389/15)
#   APICLOUD_ALLOW_DESTRUCTIVE_TESTS  (default: 1)
#   BACKEND_COV_ARGS                  (optional extra args for cargo llvm-cov, default: --workspace)
#   FRONTEND_TEST_ARGS                (optional extra args for vitest run --coverage)
#   MIN_BE_LINES                      (default: 93.0)
#   MIN_BE_FUNCTIONS                  (default: 83.0)
#   MIN_BE_REGIONS                    (default: 91.0)
#   MIN_FE_LINES                      (default: 95.0)
#   MIN_FE_STATEMENTS                 (default: 95.0)
#   MIN_FE_BRANCHES                   (default: 85.0)
#   MIN_FE_FUNCTIONS                  (default: 90.0)

set -uo pipefail

SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
ROOT_DIR="$(cd "${SCRIPT_DIR}/.." && pwd)"

RUN_BACKEND=1
RUN_FRONTEND=1
ENFORCE_THRESHOLDS=0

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
    --enforce-thresholds)
      ENFORCE_THRESHOLDS=1
      ;;
    -h|--help)
      printf "Usage: %s [--backend-only | --frontend-only] [--enforce-thresholds]\n" "$0"
      exit 0
      ;;
    *)
      printf "Unknown argument: %s\n" "$arg" >&2
      printf "Usage: %s [--backend-only | --frontend-only] [--enforce-thresholds]\n" "$0" >&2
      exit 2
      ;;
  esac
done

TEST_DATABASE_URL="${TEST_DATABASE_URL:-postgres://apicloud:apicloud_dev_password@127.0.0.1:5439/apicloud_test}"
TEST_REDIS_URL="${TEST_REDIS_URL:-redis://:apicloud_dev_redis_pass@127.0.0.1:6389/15}"
APICLOUD_ALLOW_DESTRUCTIVE_TESTS="${APICLOUD_ALLOW_DESTRUCTIVE_TESTS:-1}"
IGNORE_REGEX='(/test_support\.rs$|/src/tests/)'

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
  printf "==> Cleaning stale backend LLVM coverage artifacts...\n"
  if ! (cd "${ROOT_DIR}/backend" && cargo llvm-cov clean --workspace); then
    printf "[WARN] cargo llvm-cov clean failed; continuing with existing artifacts\n" >&2
  fi
  printf "==> Running Rust backend coverage (cargo-llvm-cov)...\n"
  (
    cd "${ROOT_DIR}/backend" &&
      if [ -n "${BACKEND_COV_ARGS:-}" ]; then
        # shellcheck disable=SC2086
        TEST_DATABASE_URL="$TEST_DATABASE_URL" \
        TEST_REDIS_URL="$TEST_REDIS_URL" \
        APICLOUD_ALLOW_DESTRUCTIVE_TESTS="$APICLOUD_ALLOW_DESTRUCTIVE_TESTS" \
        cargo llvm-cov --locked $BACKEND_COV_ARGS \
          --ignore-filename-regex "$IGNORE_REGEX" \
          --summary-only --json --output-path "$BACKEND_JSON"
      else
        TEST_DATABASE_URL="$TEST_DATABASE_URL" \
        TEST_REDIS_URL="$TEST_REDIS_URL" \
        APICLOUD_ALLOW_DESTRUCTIVE_TESTS="$APICLOUD_ALLOW_DESTRUCTIVE_TESTS" \
        cargo llvm-cov --locked --workspace \
          --ignore-filename-regex "$IGNORE_REGEX" \
          --summary-only --json --output-path "$BACKEND_JSON"
      fi
  ) || BACKEND_STATUS=$?
fi

if [ "$RUN_FRONTEND" -eq 1 ]; then
  if ! command -v pnpm >/dev/null 2>&1; then
    printf "[ERR] pnpm not found in PATH.\n" >&2
    exit 1
  fi
  printf "\n==> Running Frontend Vitest V8 coverage...\n"
  rm -f "$ROOT_DIR/frontend/coverage/coverage-summary.json"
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
REPORT_STATUS=0
python3 - "$BACKEND_JSON" "$FRONTEND_JSON" "$RUN_BACKEND" "$RUN_FRONTEND" "$BACKEND_STATUS" "$FRONTEND_STATUS" "$ENFORCE_THRESHOLDS" <<'PY' || REPORT_STATUS=$?
import json
import os
import sys
from collections import defaultdict

backend_json, frontend_json, run_be, run_fe, be_rc, fe_rc, enforce = (
    sys.argv[1],
    sys.argv[2],
    int(sys.argv[3]),
    int(sys.argv[4]),
    int(sys.argv[5]),
    int(sys.argv[6]),
    int(sys.argv[7]),
)

def pct(covered, total):
    return 100.0 if total == 0 else (covered / total) * 100.0

def env_float(name, default):
    raw = os.environ.get(name, "").strip()
    if not raw:
        return default
    return float(raw)

failures = []

print("================================================================================")
print("                        APICloud Coverage Summary Report                        ")
print("================================================================================")

if run_be:
    print("\n[Backend - Rust (cargo-llvm-cov)]")
    if be_rc != 0 or not os.path.isfile(backend_json):
        print(f"  FAILED (exit code {be_rc})")
        if enforce:
            failures.append(f"Backend coverage run failed (exit code {be_rc})")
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
        be_l_pct = pct(total_l[0], total_l[1])
        be_f_pct = pct(total_f[0], total_f[1])
        be_r_pct = pct(total_r[0], total_r[1])
        print(f"  {'-'*22} {'-'*18} {'-'*18} {'-'*18}")
        print(
            f"  {'BACKEND TOTAL':<22} "
            f"{be_l_pct:6.2f}% ({total_l[0]}/{total_l[1]})".rjust(18) + " "
            f"{be_f_pct:6.2f}% ({total_f[0]}/{total_f[1]})".rjust(18) + " "
            f"{be_r_pct:6.2f}% ({total_r[0]}/{total_r[1]})".rjust(18)
        )
        if enforce:
            for label, actual, min_val in [
                ("Backend Lines", be_l_pct, env_float("MIN_BE_LINES", 93.0)),
                ("Backend Functions", be_f_pct, env_float("MIN_BE_FUNCTIONS", 83.0)),
                ("Backend Regions", be_r_pct, env_float("MIN_BE_REGIONS", 91.0)),
            ]:
                if actual < min_val:
                    failures.append(f"{label}: {actual:.2f}% < {min_val:.1f}%")

if run_fe:
    print("\n[Frontend - React/TS (Vitest V8)]")
    if fe_rc != 0 or not os.path.isfile(frontend_json):
        print(f"  FAILED (exit code {fe_rc})")
        if enforce:
            failures.append(f"Frontend coverage run failed (exit code {fe_rc})")
    else:
        with open(frontend_json, "r", encoding="utf-8") as f:
            fe = json.load(f)
        tot = fe.get("total", {})
        print(f"  {'Metric':<18} {'Coverage':>10} {'Covered / Total':>20}")
        print(f"  {'-'*18} {'-'*10} {'-'*20}")
        for label, key, env_key, default_min in [
            ("Lines", "lines", "MIN_FE_LINES", 95.0),
            ("Statements", "statements", "MIN_FE_STATEMENTS", 95.0),
            ("Branches", "branches", "MIN_FE_BRANCHES", 85.0),
            ("Functions", "functions", "MIN_FE_FUNCTIONS", 90.0),
        ]:
            m = tot.get(key, {})
            cov = m.get("covered", 0)
            cnt = m.get("total", 0)
            p = float(m.get("pct", 0.0))
            print(f"  {label:<18} {p:9.2f}% {f'{cov}/{cnt}':>20}")
            if enforce:
                min_val = env_float(env_key, default_min)
                if p < min_val:
                    failures.append(f"Frontend {label}: {p:.2f}% < {min_val:.1f}%")

print("================================================================================")
if failures:
    print("\n[FAIL] Coverage threshold enforcement failed:", file=sys.stderr)
    for reason in failures:
        print(f"  - {reason}", file=sys.stderr)
    sys.exit(1)
PY

if [ "$BACKEND_STATUS" -ne 0 ] || [ "$FRONTEND_STATUS" -ne 0 ] || [ "$REPORT_STATUS" -ne 0 ]; then
  exit 1
fi
exit 0
