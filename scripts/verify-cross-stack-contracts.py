#!/usr/bin/env python3
"""APICloud Cross-Stack Contract Verifier v2 (stdlib only).

Checks:
  C1  Error code bidirectional contract (dynamic crate scan, non-literal guard, ERROR_CODE_ZH, auth 401/403 handlers)
  C2  API routes, query parameter contracts & Vite proxy contract (frontend apiFetch/prefetchPrivate <-> backend .route() & AppQuery<T>)
  C3  Environment variables three-way alignment (backend ops env vars <-> .env.example / compose / test compose)
  C4  Version, Node version, and crawler policy docs alignment (Cargo.toml, package.json, robots.txt, tdmrep.json, Dockerfile, workflow, READMEs)
  C5  RuntimeSettings alignment (sanitize_clamped <-> validate_runtime_settings <-> UI bounds/default models/log_level, TS types.ts)
  C6  Built frontend dist security & optional pre-compression check (--check-frontend-dist <dir> [--require-precompressed])
  C7  Text maxLength & 5 core control-plane DTOs bidirectional contract (AccountItem, ProxyItem, ErrorLogItem, TeamMemberItem, GroupItem)
  C8  ErrorCategory exhaustive mapping & InvalidationEvent publish/consume/serde lifecycle contract
  C9  Coverage thresholds, raw fetch guard & Codex model presets alignment
  C10 Shell script portability (Bash 3.2 / bash -n / SC2088 / SC2155) & optional ShellCheck static guard

Usage:
  python3 scripts/verify-cross-stack-contracts.py
  python3 scripts/verify-cross-stack-contracts.py --check-frontend-dist frontend/dist [--require-precompressed]
"""

from __future__ import annotations

import argparse
import json
import re
import shutil
import subprocess
import sys
from html.parser import HTMLParser
from pathlib import Path
from typing import Dict, Iterable, List, Optional, Set, Tuple

ROOT = Path(__file__).resolve().parent.parent

# Shrink-only exclude list for pure `/v1/*` data-plane files and `AppError` core definition
# whose error codes are consumed by Codex CLI / OpenAI SDK rather than Web UI `ERROR_CODE_ZH`.
# Every excluded file is asserted NOT to contain `/api/v1/` control-plane routes.
C1_DATA_PLANE_EXCLUDE = {
    "backend/crates/apicloud-server/src/routes/gateway_routes.rs",
    "backend/crates/apicloud-openai/src/ws.rs",
    "backend/crates/apicloud-openai/src/sse.rs",
    "backend/crates/apicloud-scheduler/src/scheduler.rs",
    "backend/crates/apicloud-core/src/client_gate.rs",
    "backend/crates/apicloud-core/src/budget.rs",
    "backend/crates/apicloud-core/src/error.rs",
}

# Explicit helper functions allowed to forward a variable error code into `AppError::*`
# because their call sites (or local match tables) are verified directly for literal codes.
C1_NON_LITERAL_ALLOWED_HELPERS = {
    ("backend/crates/apicloud-server/src/http_error.rs", "from_request"),
    ("backend/crates/apicloud-server/src/routes/admin_routes.rs", "validate_text_field"),
    ("backend/crates/apicloud-server/src/routes/admin_routes.rs", "map_pg_unique_or_db"),
}

C1_APP_ERROR_NON_CTOR_METHODS = {
    "status_code",
    "user_safe_message",
    "from",
    "fmt",
    "into",
}

C1_REVERSE_ALLOWLIST = {"INVALID_RESPONSE_FORMAT"}
C1_AUTH_401_403_REQUIRED = {
    "USER_DISABLED",
    "ADMIN_INACTIVE",
    "TEAM_DISABLED",
    "ADMIN_REQUIRED",
    "TEAM_LEAD_REQUIRED",
    "TEAM_ACCESS_DENIED",
    "TEAM_REQUIRED",
}

# C5+ frontend AdminSettingsLogsPage.tsx state variable -> RuntimeSettings field mappings
C5_FE_PARSE_BOUNDED_INT_MAP = {
    "firstOutputTimeout": "first_output_timeout_seconds",
    "highReasoningFirstOutputTimeout": "high_reasoning_first_output_timeout_seconds",
    "wsIngressMultiplier": "ws_ingress_max_conns_multiplier",
}

C5_FE_COOLDOWN_STATE_MAP = {
    "cdRateLimit429": "rate_limit_429_default_seconds",
    "cdOverload529": "overload_529_default_seconds",
    "cdRetryAfterMax": "retry_after_max_seconds",
    "cdProxyAuth": "proxy_auth_cooldown_seconds",
    "cdReachability": "reachability_cooldown_seconds",
    "cdH2Threshold": "h2_fallback_error_threshold",
    "cdH2Window": "h2_fallback_window_seconds",
    "cdH2Ttl": "h2_fallback_ttl_seconds",
}

C5_FE_INPUT_BOUND_MAP = {
    "weightPriority": "weight_priority",
    "weightLoad": "weight_load",
    "defaultPause5h": "default_threshold_5h",
    "defaultPause7d": "default_threshold_7d",
    "firstOutputTimeout": "first_output_timeout_seconds",
    "highReasoningFirstOutputTimeout": "high_reasoning_first_output_timeout_seconds",
    "wsIngressMultiplier": "ws_ingress_max_conns_multiplier",
    **C5_FE_COOLDOWN_STATE_MAP,
}

# C7: Text maxLength contracts (backend validate_text_field <-> frontend <input maxLength={N}>)
# Tuple: (label, err_code, field_name, [(fe_rel_path, state_var_name), ...])
C7_TEXT_MAX_LENGTH_CONTRACTS = [
    (
        "Team name",
        "INVALID_TEAM_NAME",
        "name",
        [
            ("frontend/src/pages/AdminTeamsUsersPage.tsx", "teamName"),
            ("frontend/src/pages/AdminTeamsUsersPage.tsx", "tName"),
        ],
    ),
    (
        "Group name",
        "INVALID_GROUP_NAME",
        "name",
        [
            ("frontend/src/pages/AdminKeysGroupsProxiesPage.tsx", "gName"),
            ("frontend/src/pages/AdminKeysGroupsProxiesPage.tsx", "egName"),
        ],
    ),
    (
        "Proxy name",
        "INVALID_PROXY_NAME",
        "name",
        [
            ("frontend/src/pages/AdminKeysGroupsProxiesPage.tsx", "pName"),
            ("frontend/src/pages/AdminKeysGroupsProxiesPage.tsx", "eName"),
        ],
    ),
    (
        "Account name",
        "INVALID_ACCOUNT_NAME",
        "name",
        [
            ("frontend/src/pages/AdminAccountsPage.tsx", "editName"),
            ("frontend/src/pages/AdminAccountsPage.tsx", "oauthName"),
        ],
    ),
    (
        "Codex canonical_client_version",
        "INVALID_CODEX_POLICY",
        "canonical_client_version",
        [
            ("frontend/src/pages/AdminSettingsLogsPage.tsx", "canonicalClientVersion"),
        ],
    ),
]

# C7: 5 core control-plane DTO bidirectional alignment specs with explicit shrink-only allowlists.
# Tuple: (ts_interface, [(be_rel_path, fn_name, required_marker_keys), ...], be_only_allowlist, ts_only_allowlist)
C7_CORE_DTO_CONTRACTS = [
    (
        "AccountItem",
        [
            (
                "backend/crates/apicloud-server/src/routes/admin_routes.rs",
                "list_accounts",
                {"auth_type", "runtime_status"},
            ),
        ],
        set(),
        set(),
    ),
    (
        "ProxyItem",
        [
            (
                "backend/crates/apicloud-server/src/routes/admin_routes.rs",
                "list_proxies",
                {"protocol", "host", "port"},
            ),
        ],
        set(),
        set(),
    ),
    (
        "GroupItem",
        [
            (
                "backend/crates/apicloud-server/src/routes/admin_routes.rs",
                "list_groups",
                {"rate_multiplier", "model_allowlist"},
            ),
        ],
        set(),
        set(),
    ),
    (
        "TeamMemberItem",
        [
            (
                "backend/crates/apicloud-server/src/routes/team_routes.rs",
                "team_members",
                {"user_id", "team_role", "join_status"},
            ),
        ],
        {"window_5h_start", "window_1d_start", "window_7d_start"},
        {"role"},
    ),
    (
        "ErrorLogItem",
        [
            (
                "backend/crates/apicloud-server/src/routes/admin_routes.rs",
                "list_admin_errors",
                {"request_id", "status_code", "error_phase"},
            ),
            (
                "backend/crates/apicloud-server/src/routes/team_routes.rs",
                "team_error_logs",
                {"request_id", "status_code", "category"},
            ),
            (
                "backend/crates/apicloud-server/src/routes/member_routes.rs",
                "list_member_errors",
                {"request_id", "status_code", "category"},
            ),
        ],
        set(),
        set(),
    ),
]

# C8: Known safe user_safe_category buckets & ops-only manual Redis invalidation events
C8_USER_SAFE_BUCKETS = {
    "auth",
    "service_unavailable",
    "upstream",
    "internal",
    "rate_limit",
    "quota",
    "invalid_request",
    "content_policy",
    "other",
}

# Explicitly ops-only hot-reload events triggered via manual Redis PUBLISH (not emitted by app code).
C8_OPS_ONLY_INVALIDATION_EVENTS = {"PricingOverrides"}

C2_BACKEND_UNCONSUMED_ALLOWLIST = {
    "POST /api/v1/admin/accounts",
    "POST /api/v1/public/key-lookup",
    # Retained strictly read-only TL endpoints after Team Portal UI simplification
    "GET /api/v1/team/{team_id}/keys",
    "GET /api/v1/team/{team_id}/pools",
}

C3_REQUIRED_OPS_VARS = [
    "API_KEY_PREFIX",
    "JWT_EXPIRE_HOUR",
    "MAX_BODY_SIZE_BYTES",
    "PARTITION_RETENTION_MONTHS",
    "DATABASE_MAX_CONNECTIONS",
    "PUBLIC_BASE_URL",
    "CORS_ALLOWED_ORIGINS",
    "TRUST_PROXY_HEADERS",
    "TRUSTED_PROXY_CIDRS",
    "PROXY_IP_HEADER",
    "AUTH_EMAIL_VERIFICATION_MODE",
    "SMTP_HOST",
    "SMTP_PORT",
    "SMTP_USERNAME",
    "SMTP_PASSWORD",
    "SMTP_FROM",
    "TZ",
    "RUST_LOG",
    "BODY_MEMORY_BUDGET_MB",
]

C3_NON_OPS_ENV_IGNORE = {
    "TEST_DATABASE_URL",
    "TEST_REDIS_URL",
    "APICLOUD_ALLOW_DESTRUCTIVE_TESTS",
    "APICLOUD_BE04_CHILD_CHECK",
    "APICLOUD_TEST_SUBPROC_PROXY_CFG",
    # Container-fixed or derived in compose templates
    "SERVER_HOST",
    "SERVER_PORT",
    "STATIC_DIR",
    "DATABASE_URL",
    "REDIS_URL",
}

UPPER_CODE_RE = re.compile(r"^[A-Z][A-Z0-9]*(?:_[A-Z0-9]+)+$")


def rel_path(p: Path) -> str:
    try:
        return p.resolve().relative_to(ROOT).as_posix()
    except ValueError:
        return str(p)


def line_number_at(text: str, offset: int) -> int:
    return text.count("\n", 0, offset) + 1


# ---------------------------------------------------------------------------
# Rust lexer helpers (comment stripping, #[cfg(test)] stripping, string decode)
# ---------------------------------------------------------------------------

def _is_ident_char(ch: str) -> bool:
    return ch.isalnum() or ch == "_"


def strip_rust_comments_keep_newlines(src: str, blank_strings: bool = False) -> str:
    """Replace Rust line/block comments with spaces while preserving line numbers.

    Strings (regular, byte, raw) and char literals are respected so `//` or `/*`
    inside strings are never misclassified as comments.
    """
    n = len(src)
    out: List[str] = []
    i = 0
    while i < n:
        ch = src[i]
        nxt = src[i + 1] if i + 1 < n else ""

        # Line comment
        if ch == "/" and nxt == "/":
            while i < n and src[i] != "\n":
                out.append(" ")
                i += 1
            continue

        # Nested block comment
        if ch == "/" and nxt == "*":
            depth = 1
            out.append("  ")
            i += 2
            while i < n and depth > 0:
                if i + 1 < n and src[i] == "/" and src[i + 1] == "*":
                    depth += 1
                    out.append("  ")
                    i += 2
                elif i + 1 < n and src[i] == "*" and src[i + 1] == "/":
                    depth -= 1
                    out.append("  ")
                    i += 2
                elif src[i] == "\n":
                    out.append("\n")
                    i += 1
                else:
                    out.append(" ")
                    i += 1
            continue

        # Raw string literal: r"...", r#"..."#, br#"..."#, cr#"..."#
        raw_start = -1
        if ch == "r" and (i == 0 or not _is_ident_char(src[i - 1])):
            raw_start = i + 1
        elif ch in ("b", "c") and nxt == "r" and (i == 0 or not _is_ident_char(src[i - 1])):
            raw_start = i + 2
        if raw_start != -1:
            j = raw_start
            while j < n and src[j] == "#":
                j += 1
            if j < n and src[j] == '"':
                hashes = j - raw_start
                closer = '"' + ("#" * hashes)
                end = src.find(closer, j + 1)
                end_idx = n if end == -1 else end + len(closer)
                chunk = src[i:end_idx]
                if blank_strings:
                    out.append("".join("\n" if c == "\n" else " " for c in chunk))
                else:
                    out.append(chunk)
                i = end_idx
                continue

        # Regular / byte / c-string literal
        is_str = ch == '"' or (
            ch in ("b", "c") and nxt == '"' and (i == 0 or not _is_ident_char(src[i - 1]))
        )
        if is_str:
            quote_idx = i if ch == '"' else i + 1
            out.append(" " * (quote_idx - i + 1) if blank_strings else src[i : quote_idx + 1])
            i = quote_idx + 1
            while i < n:
                c = src[i]
                if c == "\\" and i + 1 < n:
                    esc = src[i : i + 2]
                    if blank_strings:
                        out.append("\n" if esc[1] == "\n" else "  ")
                    else:
                        out.append(esc)
                    i += 2
                    continue
                if c == '"':
                    out.append(" " if blank_strings else c)
                    i += 1
                    break
                out.append("\n" if c == "\n" else (" " if blank_strings else c))
                i += 1
            continue

        # Char / byte literal (avoid lifetimes like `'a`)
        q_idx = -1
        if ch == "'":
            q_idx = i
        elif ch == "b" and nxt == "'" and (i == 0 or not _is_ident_char(src[i - 1])):
            q_idx = i + 1
        if q_idx != -1 and q_idx + 1 < n:
            if src[q_idx + 1] == "\\":
                k = q_idx + 2
                if k < n:
                    k += 1
                while k < n and src[k] not in ("'", "\n"):
                    k += 1
                if k < n and src[k] == "'":
                    chunk = src[i : k + 1]
                    out.append(" " * len(chunk) if blank_strings else chunk)
                    i = k + 1
                    continue
            elif q_idx + 2 < n and src[q_idx + 2] == "'":
                chunk = src[i : q_idx + 3]
                out.append(" " * len(chunk) if blank_strings else chunk)
                i = q_idx + 3
                continue

        out.append(ch)
        i += 1
    return "".join(out)


def strip_rust_cfg_test(src: str) -> str:
    """Return Rust source with comments and `#[cfg(test)]` items blanked out, preserving line numbers."""
    no_comments = strip_rust_comments_keep_newlines(src, blank_strings=False)
    code_only = strip_rust_comments_keep_newlines(src, blank_strings=True)

    chars = list(no_comments)
    n = len(code_only)
    cfg_re = re.compile(r"#\s*\[\s*cfg\s*\(\s*test\s*\)\s*\]")

    pos = 0
    while True:
        m = cfg_re.search(code_only, pos)
        if not m:
            break
        start = m.start()
        j = m.end()
        # Walk forward over optional attributes (#[...]) to find `{...}` or `;`
        brace_depth = 0
        end = n
        while j < n:
            c = code_only[j]
            if c == "{":
                brace_depth += 1
                j += 1
                while j < n and brace_depth > 0:
                    if code_only[j] == "{":
                        brace_depth += 1
                    elif code_only[j] == "}":
                        brace_depth -= 1
                    j += 1
                end = j
                break
            if c == ";":
                end = j + 1
                break
            j += 1
        for k in range(start, end):
            if chars[k] != "\n":
                chars[k] = " "
        pos = end
    return "".join(chars)


def decode_rust_string_literal(src: str, start_idx: int) -> Tuple[str, int]:
    """Decode a Rust normal string literal starting at `"` (index `start_idx`)."""
    assert src[start_idx] == '"'
    n = len(src)
    i = start_idx + 1
    out: List[str] = []
    while i < n:
        c = src[i]
        if c == '"':
            return "".join(out), i + 1
        if c == "\\":
            i += 1
            if i >= n:
                break
            esc = src[i]
            if esc == "\n":
                i += 1
                while i < n and src[i] in (" ", "\t", "\r", "\n"):
                    i += 1
            elif esc == "\r" and i + 1 < n and src[i + 1] == "\n":
                i += 2
                while i < n and src[i] in (" ", "\t", "\r", "\n"):
                    i += 1
            elif esc == "n":
                out.append("\n")
                i += 1
            elif esc == "r":
                out.append("\r")
                i += 1
            elif esc == "t":
                out.append("\t")
                i += 1
            elif esc == "\\":
                out.append("\\")
                i += 1
            elif esc == '"':
                out.append('"')
                i += 1
            elif esc == "'":
                out.append("'")
                i += 1
            elif esc == "0":
                out.append("\0")
                i += 1
            elif esc == "x" and i + 2 < n:
                out.append(chr(int(src[i + 1 : i + 3], 16)))
                i += 3
            elif esc == "u" and i + 1 < n and src[i + 1] == "{":
                close = src.find("}", i + 2)
                if close != -1:
                    out.append(chr(int(src[i + 2 : close], 16)))
                    i = close + 1
                else:
                    raise ValueError(f"Unterminated \\u escape at {i}")
            else:
                out.append(esc)
                i += 1
        else:
            out.append(c)
            i += 1
    raise ValueError(f"Unterminated Rust string literal at {start_idx}")


def extract_rust_const_str(src: str, const_name: str) -> Tuple[str, int]:
    """Extract and decode `const <NAME>: &str = ...;` from Rust source."""
    m = re.search(rf"\bconst\s+{re.escape(const_name)}\s*:\s*&(?:'static\s+)?str\s*=\s*", src)
    if not m:
        raise ValueError(f"Constant {const_name} not found")
    ln = line_number_at(src, m.start())
    i = m.end()
    if i < len(src) and src[i] == '"':
        val, _ = decode_rust_string_literal(src, i)
        return val, ln
    raw_m = re.match(r'r(#*)"', src[i:])
    if raw_m:
        hashes = raw_m.group(1)
        content_start = i + raw_m.end()
        closer = '"' + hashes
        end = src.find(closer, content_start)
        if end == -1:
            raise ValueError(f"Unterminated raw string for {const_name}")
        return src[content_start:end], ln
    raise ValueError(f"Unsupported string initializer for {const_name} at line {ln}")


_JS_REGEX_PREFIX_KEYWORDS = {
    "return",
    "case",
    "throw",
    "in",
    "of",
    "typeof",
    "void",
    "delete",
    "await",
    "yield",
    "new",
    "else",
    "do",
    "instanceof",
}

_JS_REGEX_PREFIX_PUNCTS = {
    "(",
    "[",
    "{",
    ",",
    ":",
    ";",
    "=",
    "!",
    "?",
    "&",
    "|",
    "^",
    "~",
    "+",
    "-",
    "*",
    "%",
    "=>",
}


def _scan_js_regex_literal(src: str, start_idx: int, limit: int) -> int:
    """Scan a JS/TS regex literal `/pattern/flags` starting at `start_idx`.

    Returns index immediately after flags, or -1 if not a valid single-line regex literal.
    """
    if start_idx >= limit or src[start_idx] != "/":
        return -1
    if start_idx + 1 >= limit or src[start_idx + 1] in ("/", "*", "\n", "\r"):
        return -1
    i = start_idx + 1
    in_class = False
    while i < limit:
        c = src[i]
        if c in ("\n", "\r"):
            return -1
        if c == "\\" and i + 1 < limit:
            if src[i + 1] in ("\n", "\r"):
                return -1
            i += 2
            continue
        if c == "[":
            in_class = True
            i += 1
            continue
        if c == "]":
            in_class = False
            i += 1
            continue
        if c == "/" and not in_class:
            i += 1
            while i < limit and src[i].isalpha():
                i += 1
            return i
        i += 1
    return -1


def _rust_advance_non_code(text: str, i: int, limit: int) -> int:
    """If `text[i]` starts a Rust comment, raw/normal/byte/c string, or char/byte literal,
    return the index immediately after that token; otherwise return -1.

    Rust lifetimes (`'a`, `'static`, `'_`) return -1 so they are NEVER treated as strings.
    """
    ch = text[i]
    nxt = text[i + 1] if i + 1 < limit else ""

    # Line comment
    if ch == "/" and nxt == "/":
        j = i + 2
        while j < limit and text[j] != "\n":
            j += 1
        return j

    # Nested block comment
    if ch == "/" and nxt == "*":
        depth = 1
        j = i + 2
        while j < limit and depth > 0:
            if j + 1 < limit and text[j] == "/" and text[j + 1] == "*":
                depth += 1
                j += 2
            elif j + 1 < limit and text[j] == "*" and text[j + 1] == "/":
                depth -= 1
                j += 2
            else:
                j += 1
        return j

    # Raw string literal: r"...", r#"..."#, br#"..."#, cr#"..."#
    raw_start = -1
    if ch == "r" and (i == 0 or not _is_ident_char(text[i - 1])):
        raw_start = i + 1
    elif ch in ("b", "c") and nxt == "r" and (i == 0 or not _is_ident_char(text[i - 1])):
        raw_start = i + 2
    if raw_start != -1:
        j = raw_start
        while j < limit and text[j] == "#":
            j += 1
        if j < limit and text[j] == '"':
            hashes = j - raw_start
            closer = '"' + ("#" * hashes)
            end = text.find(closer, j + 1, limit)
            return limit if end == -1 else end + len(closer)

    # Regular / byte / c-string literal
    is_str = ch == '"' or (
        ch in ("b", "c") and nxt == '"' and (i == 0 or not _is_ident_char(text[i - 1]))
    )
    if is_str:
        j = (i if ch == '"' else i + 1) + 1
        while j < limit:
            c = text[j]
            if c == "\\" and j + 1 < limit:
                j += 2
                continue
            if c == '"':
                return j + 1
            j += 1
        return limit

    # Char / byte literal (strictly distinguish from lifetimes like `'a`, `'static`, `'_`)
    q_idx = -1
    if ch == "'":
        q_idx = i
    elif ch == "b" and nxt == "'" and (i == 0 or not _is_ident_char(text[i - 1])):
        q_idx = i + 1
    if q_idx != -1 and q_idx + 1 < limit:
        if text[q_idx + 1] == "\\":
            k = q_idx + 2
            if k < limit:
                k += 1
            while k < limit and text[k] not in ("'", "\n"):
                k += 1
            if k < limit and text[k] == "'":
                return k + 1
        elif q_idx + 2 < limit and text[q_idx + 1] != "\n" and text[q_idx + 2] == "'":
            return q_idx + 3

    return -1


def find_rust_balanced_span(text: str, open_idx: int, open_ch: str, close_ch: str) -> int:
    """Find matching close delimiter in Rust source, respecting raw strings, char literals,
    comments, and Rust lifetimes (`'a`, `'static`, `'_`)."""
    n = len(text)
    depth = 0
    i = open_idx
    while i < n:
        adv = _rust_advance_non_code(text, i, n)
        if adv != -1:
            i = adv
            continue
        c = text[i]
        if c == open_ch:
            depth += 1
        elif c == close_ch:
            depth -= 1
            if depth == 0:
                return i
        i += 1
    return -1


def _skip_ts_template_literal(text: str, start_idx: int, limit: int) -> int:
    """Skip a JS/TS template literal starting at `` ` `` (`start_idx`), recursively
    handling nested `${ ... }` expressions (including nested template literals, strings,
    comments, and regex literals). Returns index immediately after closing `` ` ``."""
    i = start_idx + 1
    while i < limit:
        c = text[i]
        if c == "\\" and i + 1 < limit:
            i += 2
            continue
        if c == "`":
            return i + 1
        if c == "$" and i + 1 < limit and text[i + 1] == "{":
            close_b = find_balanced_span(text, i + 1, "{", "}")
            if close_b == -1:
                return limit
            i = close_b + 1
            continue
        i += 1
    return limit


def _strip_ts_template_literal(src: str, start_idx: int, limit: int, out: List[str]) -> int:
    """Copy a JS/TS template literal starting at `` ` `` into `out`, stripping comments inside
    any nested `${ ... }` expressions while preserving line numbers."""
    out.append("`")
    i = start_idx + 1
    while i < limit:
        c = src[i]
        if c == "\\" and i + 1 < limit:
            out.append(src[i : i + 2])
            i += 2
            continue
        if c == "`":
            out.append("`")
            return i + 1
        if c == "$" and i + 1 < limit and src[i + 1] == "{":
            close_b = find_balanced_span(src, i + 1, "{", "}")
            if close_b == -1:
                out.append(src[i:limit])
                return limit
            out.append("${")
            out.append(strip_ts_comments_keep_newlines(src[i + 2 : close_b]))
            out.append("}")
            i = close_b + 1
            continue
        out.append(c)
        i += 1
    return limit


def find_balanced_span(text: str, open_idx: int, open_ch: str, close_ch: str) -> int:
    """Find matching close delimiter index in JS/TS source, skipping strings, nested template literals, comments, and regex literals."""
    n = len(text)
    depth = 0
    i = open_idx
    prev_kind = "start"
    prev_val = ""
    while i < n:
        c = text[i]
        nxt = text[i + 1] if i + 1 < n else ""
        if c in (" ", "\t", "\r", "\n"):
            i += 1
            continue
        if c == "/" and nxt == "/":
            i += 2
            while i < n and text[i] != "\n":
                i += 1
            continue
        if c == "/" and nxt == "*":
            i += 2
            while i < n:
                if i + 1 < n and text[i] == "*" and text[i + 1] == "/":
                    i += 2
                    break
                i += 1
            continue
        if c == "`":
            i = _skip_ts_template_literal(text, i, n)
            prev_kind = "string"
            prev_val = "`"
            continue
        if c in ('"', "'"):
            quote = c
            i += 1
            while i < n:
                if text[i] == "\\" and i + 1 < n:
                    i += 2
                    continue
                if text[i] == quote:
                    i += 1
                    break
                i += 1
            prev_kind = "string"
            prev_val = quote
            continue
        if c == "/" and (
            prev_kind == "start"
            or (prev_kind == "punct" and prev_val in _JS_REGEX_PREFIX_PUNCTS)
            or (prev_kind == "word" and prev_val in _JS_REGEX_PREFIX_KEYWORDS)
        ):
            re_end = _scan_js_regex_literal(text, i, n)
            if re_end != -1:
                i = re_end
                prev_kind = "regex"
                prev_val = "/"
                continue
        if c == open_ch:
            depth += 1
        elif c == close_ch:
            depth -= 1
            if depth == 0:
                return i
        if c.isalpha() or c in ("_", "$"):
            j = i + 1
            while j < n and (text[j].isalnum() or text[j] in ("_", "$")):
                j += 1
            prev_kind = "word"
            prev_val = text[i:j]
            i = j
            continue
        if c.isdigit():
            j = i + 1
            while j < n and (text[j].isalnum() or text[j] in (".", "_")):
                j += 1
            prev_kind = "number"
            prev_val = text[i:j]
            i = j
            continue
        if c == "=" and nxt == ">":
            prev_kind = "punct"
            prev_val = "=>"
            i += 2
            continue
        if c in (")", "]", "}"):
            prev_kind = "close"
            prev_val = c
        else:
            prev_kind = "punct"
            prev_val = c
        i += 1
    return -1


def extract_rust_fn_span(src: str, fn_name: str) -> Tuple[int, int, int]:
    """Return `(body_start_offset, body_end_offset, start_line)` for `fn <fn_name>(...)`."""
    m = re.search(rf"\bfn\s+{re.escape(fn_name)}\b", src)
    if not m:
        raise ValueError(f"Function {fn_name} not found")
    ln = line_number_at(src, m.start())
    # Find opening `{` after balanced parameter list
    paren = src.find("(", m.end())
    if paren == -1:
        raise ValueError(f"Function {fn_name} missing parameter list")
    close_paren = find_rust_balanced_span(src, paren, "(", ")")
    if close_paren == -1:
        raise ValueError(f"Function {fn_name} unterminated parameter list")
    brace = src.find("{", close_paren)
    if brace == -1:
        raise ValueError(f"Function {fn_name} missing body brace")
    close_brace = find_rust_balanced_span(src, brace, "{", "}")
    if close_brace == -1:
        raise ValueError(f"Function {fn_name} unterminated body brace")
    return brace + 1, close_brace, ln


def extract_rust_fn_body(src: str, fn_name: str) -> Tuple[str, int]:
    """Return `(body_text, start_line)` for `fn <fn_name>(...)`."""
    b_start, b_end, ln = extract_rust_fn_span(src, fn_name)
    return src[b_start:b_end], ln


def extract_rust_impl_body(src: str, type_name: str) -> Tuple[str, int]:
    """Return `(body_text, start_line)` for `impl <type_name> { ... }` (inherent impl)."""
    m = re.search(rf"\bimpl\s+{re.escape(type_name)}\s*\{{", src)
    if not m:
        raise ValueError(f"impl {type_name} not found")
    brace = m.end() - 1
    close_brace = find_rust_balanced_span(src, brace, "{", "}")
    if close_brace == -1:
        raise ValueError(f"impl {type_name} unterminated brace")
    return src[brace + 1 : close_brace], line_number_at(src, m.start())


def parse_rust_enum_variants(src: str, enum_name: str) -> List[Tuple[str, int]]:
    """Parse top-level variant names of `pub enum <enum_name> { ... }`."""
    m = re.search(rf"\bpub\s+enum\s+{re.escape(enum_name)}\s*\{{", src)
    if not m:
        raise ValueError(f"Enum {enum_name} not found")
    brace = m.end() - 1
    close_brace = find_rust_balanced_span(src, brace, "{", "}")
    if close_brace == -1:
        raise ValueError(f"Enum {enum_name} unterminated brace")
    body = src[brace + 1 : close_brace]
    base = brace + 1
    variants: List[Tuple[str, int]] = []
    i = 0
    n = len(body)
    depth_brace = depth_paren = depth_brack = 0
    while i < n:
        c = body[i]
        if c == "#":
            # Skip attribute `#[...]`
            j = i + 1
            while j < n and body[j] in (" ", "\t", "\r", "\n"):
                j += 1
            if j < n and body[j] == "[":
                end_b = find_rust_balanced_span(body, j, "[", "]")
                i = n if end_b == -1 else end_b + 1
                continue
        if c == "{":
            depth_brace += 1
            i += 1
            continue
        if c == "}":
            depth_brace = max(0, depth_brace - 1)
            i += 1
            continue
        if c == "(":
            depth_paren += 1
            i += 1
            continue
        if c == ")":
            depth_paren = max(0, depth_paren - 1)
            i += 1
            continue
        if c == "[":
            depth_brack += 1
            i += 1
            continue
        if c == "]":
            depth_brack = max(0, depth_brack - 1)
            i += 1
            continue
        if depth_brace == 0 and depth_paren == 0 and depth_brack == 0 and (c.isupper()):
            if i == 0 or not _is_ident_char(body[i - 1]):
                vm = re.match(r"[A-Z][A-Za-z0-9_]*", body[i:])
                if vm:
                    variants.append((vm.group(0), line_number_at(src, base + i)))
                    i += vm.end()
                    # Advance to next top-level comma
                    while i < n:
                        cc = body[i]
                        if cc == "{":
                            end_s = find_rust_balanced_span(body, i, "{", "}")
                            i = n if end_s == -1 else end_s + 1
                        elif cc == "(":
                            end_s = find_rust_balanced_span(body, i, "(", ")")
                            i = n if end_s == -1 else end_s + 1
                        elif cc == ",":
                            i += 1
                            break
                        else:
                            i += 1
                    continue
        i += 1
    return variants


def is_rust_test_file(rel: str) -> bool:
    """Return True if a Rust source path under backend/crates/*/src/ is a dedicated test file."""
    fname = Path(rel).name
    return (
        "/src/tests/" in rel
        or fname in ("test_support.rs", "tests.rs")
        or fname.endswith("_tests.rs")
        or fname.endswith("_test.rs")
    )


def iter_backend_prod_rs_files() -> List[Tuple[str, Path]]:
    """Dynamically discover all non-test Rust source files under `backend/crates/*/src/**/*.rs`."""
    crates_dir = ROOT / "backend" / "crates"
    if not crates_dir.is_dir():
        return []
    out: List[Tuple[str, Path]] = []
    for p in sorted(crates_dir.glob("*/src/**/*.rs")):
        if not p.is_file():
            continue
        rel = rel_path(p)
        if is_rust_test_file(rel):
            continue
        out.append((rel, p))
    return out


def extract_rust_json_macro_top_keys_list(body: str) -> List[Tuple[int, Set[str]]]:
    """Return list of `(offset, top_level_keys)` for every `json!({ ... })` object literal in `body`."""
    blocks: List[Tuple[int, Set[str]]] = []
    for m in re.finditer(r"\bjson!\s*\(\s*\{", body):
        open_i = m.end() - 1
        close_i = find_rust_balanced_span(body, open_i, "{", "}")
        if close_i == -1:
            continue
        inner = body[open_i + 1 : close_i]
        keys: Set[str] = set()
        depth_brace = depth_paren = depth_brack = 0
        i = 0
        n = len(inner)
        while i < n:
            c = inner[i]
            if c == '"':
                if depth_brace == 0 and depth_paren == 0 and depth_brack == 0:
                    try:
                        val, end_i = decode_rust_string_literal(inner, i)
                    except ValueError:
                        i += 1
                        continue
                    j = end_i
                    while j < n and inner[j] in (" ", "\t", "\r", "\n"):
                        j += 1
                    if j < n and inner[j] == ":":
                        keys.add(val)
                    i = end_i
                    continue
                try:
                    _, end_i = decode_rust_string_literal(inner, i)
                    i = end_i
                    continue
                except ValueError:
                    i += 1
                    continue
            adv = _rust_advance_non_code(inner, i, n)
            if adv != -1:
                i = adv
                continue
            if c == "{":
                depth_brace += 1
            elif c == "}":
                depth_brace = max(0, depth_brace - 1)
            elif c == "(":
                depth_paren += 1
            elif c == ")":
                depth_paren = max(0, depth_paren - 1)
            elif c == "[":
                depth_brack += 1
            elif c == "]":
                depth_brack = max(0, depth_brack - 1)
            i += 1
        blocks.append((m.start(), keys))
    return blocks


def iter_jsx_input_tags(src: str) -> List[Tuple[int, str]]:
    """Lexically extract `<input ...>` JSX tags respecting `{...}` expressions (e.g. `=>`),
    strings, nested template literals, and regex literals."""
    cleaned = strip_ts_comments_keep_newlines(src)
    n = len(cleaned)
    tags: List[Tuple[int, str]] = []
    for m in re.finditer(r"<input(?=\s)", cleaned):
        start = m.start()
        i = m.end()
        while i < n:
            c = cleaned[i]
            if c == "`":
                i = _skip_ts_template_literal(cleaned, i, n)
                continue
            if c in ('"', "'"):
                quote = c
                i += 1
                while i < n:
                    if cleaned[i] == "\\" and i + 1 < n:
                        i += 2
                        continue
                    if cleaned[i] == quote:
                        i += 1
                        break
                    i += 1
                continue
            if c == "{":
                close_b = find_balanced_span(cleaned, i, "{", "}")
                if close_b == -1:
                    break
                i = close_b + 1
                continue
            if c == ">":
                tags.append((line_number_at(cleaned, start), cleaned[start : i + 1]))
                break
            i += 1
    return tags


def split_rust_top_level_args(arg_str: str) -> List[str]:
    """Split a Rust comma-separated argument string respecting delimiters, strings, raw strings, char literals, and lifetimes."""
    parts: List[str] = []
    cur: List[str] = []
    depth_paren = depth_brack = depth_brace = 0
    i = 0
    n = len(arg_str)
    while i < n:
        adv = _rust_advance_non_code(arg_str, i, n)
        if adv != -1:
            cur.append(arg_str[i:adv])
            i = adv
            continue
        c = arg_str[i]
        if c == "(":
            depth_paren += 1
        elif c == ")":
            depth_paren -= 1
        elif c == "[":
            depth_brack += 1
        elif c == "]":
            depth_brack -= 1
        elif c == "{":
            depth_brace += 1
        elif c == "}":
            depth_brace -= 1
        elif c == "," and depth_paren == 0 and depth_brack == 0 and depth_brace == 0:
            parts.append("".join(cur).strip())
            cur = []
            i += 1
            continue
        cur.append(c)
        i += 1
    tail = "".join(cur).strip()
    if tail:
        parts.append(tail)
    return parts


def split_top_level_args(arg_str: str) -> List[str]:
    """Split a JS/TS comma-separated argument string respecting nested delimiters, quotes, and regex literals."""
    parts: List[str] = []
    cur: List[str] = []
    depth_paren = depth_brack = depth_brace = 0
    i = 0
    n = len(arg_str)
    prev_kind = "start"
    prev_val = ""
    while i < n:
        c = arg_str[i]
        nxt = arg_str[i + 1] if i + 1 < n else ""
        if c in (" ", "\t", "\r", "\n"):
            cur.append(c)
            i += 1
            continue
        if c == "`":
            end_tpl = _skip_ts_template_literal(arg_str, i, n)
            cur.append(arg_str[i:end_tpl])
            i = end_tpl
            prev_kind = "string"
            prev_val = "`"
            continue
        if c in ('"', "'"):
            quote = c
            cur.append(c)
            i += 1
            while i < n:
                ch = arg_str[i]
                cur.append(ch)
                if ch == "\\" and i + 1 < n:
                    i += 1
                    cur.append(arg_str[i])
                elif ch == quote:
                    i += 1
                    break
                i += 1
            prev_kind = "string"
            prev_val = quote
            continue
        if c == "/" and (
            prev_kind == "start"
            or (prev_kind == "punct" and prev_val in _JS_REGEX_PREFIX_PUNCTS)
            or (prev_kind == "word" and prev_val in _JS_REGEX_PREFIX_KEYWORDS)
        ):
            re_end = _scan_js_regex_literal(arg_str, i, n)
            if re_end != -1:
                cur.append(arg_str[i:re_end])
                i = re_end
                prev_kind = "regex"
                prev_val = "/"
                continue
        if c == "(":
            depth_paren += 1
        elif c == ")":
            depth_paren -= 1
        elif c == "[":
            depth_brack += 1
        elif c == "]":
            depth_brack -= 1
        elif c == "{":
            depth_brace += 1
        elif c == "}":
            depth_brace -= 1
        elif c == "," and depth_paren == 0 and depth_brack == 0 and depth_brace == 0:
            parts.append("".join(cur).strip())
            cur = []
            prev_kind = "punct"
            prev_val = ","
            i += 1
            continue
        if c.isalpha() or c in ("_", "$"):
            j = i + 1
            while j < n and (arg_str[j].isalnum() or arg_str[j] in ("_", "$")):
                j += 1
            cur.append(arg_str[i:j])
            prev_kind = "word"
            prev_val = arg_str[i:j]
            i = j
            continue
        if c == "=" and nxt == ">":
            cur.append("=>")
            prev_kind = "punct"
            prev_val = "=>"
            i += 2
            continue
        prev_kind = "close" if c in (")", "]", "}") else "punct"
        prev_val = c
        cur.append(c)
        i += 1
    tail = "".join(cur).strip()
    if tail:
        parts.append(tail)
    return parts


# ---------------------------------------------------------------------------
# C1: Error codes bidirectional contract
# ---------------------------------------------------------------------------

def extract_ts_object_keys(src: str, var_name: str) -> Dict[str, int]:
    """Extract top-level string/identifier keys and their line numbers from a TS object literal."""
    m = re.search(rf"\bexport\s+const\s+{re.escape(var_name)}\b[^=]*=\s*\{{", src)
    if not m:
        raise ValueError(f"Object literal {var_name} not found")
    brace_start = m.end() - 1
    brace_end = find_balanced_span(src, brace_start, "{", "}")
    if brace_end == -1:
        raise ValueError(f"Object literal {var_name} unterminated")
    body = src[brace_start + 1 : brace_end]
    base_offset = brace_start + 1
    keys: Dict[str, int] = {}
    for km in re.finditer(r"""^\s*(?:'([^']+)'|"([^"]+)"|([A-Z][A-Z0-9_]+))\s*:""", body, re.M):
        key = km.group(1) or km.group(2) or km.group(3)
        keys[key] = line_number_at(src, base_offset + km.start())
    return keys


def extract_ts_set_items(src: str, var_name: str) -> Set[str]:
    m = re.search(rf"\bexport\s+const\s+{re.escape(var_name)}\s*=\s*new\s+Set\s*\(\s*\[(.*?)\]\s*\)", src, re.S)
    if not m:
        raise ValueError(f"Set {var_name} not found")
    return set(re.findall(r"""['"]([A-Z][A-Z0-9_]+)['"]""", m.group(1)))


def check_c1_error_codes() -> List[str]:
    errors: List[str] = []
    backend_codes: Dict[str, Tuple[str, int]] = {}  # code -> (file, line)
    auth_401_403_codes: Dict[str, int] = {}

    def record(code: str, fpath: str, ln: int) -> None:
        if not UPPER_CODE_RE.match(code):
            return
        backend_codes.setdefault(code, (fpath, ln))

    app_err_re = re.compile(r"\bAppError::([a-z_][a-z0-9_]*)\s*\(")
    json_code_re = re.compile(r'"code"\s*:\s*"([A-Z][A-Z0-9_]+)"')
    vtf_re = re.compile(r"\bvalidate_text_field\s*\(")
    pg_uniq_re = re.compile(r"\bmap_pg_unique_or_db\s*\(")
    tuple_code_re = re.compile(r'=>\s*\(\s*"([A-Z][A-Z0-9_]+)"\s*,')
    struct_code_re = re.compile(r'\bcode\s*:\s*"([A-Z][A-Z0-9_]+)"')
    strict_code_lit_re = re.compile(r'^"([A-Z][A-Z0-9_]+)"$')

    prod_rs_files = iter_backend_prod_rs_files()
    if not prod_rs_files:
        return ["C1 backend/crates:1 discovered zero Rust source files under backend/crates/*/src"]

    for rel, p in prod_rs_files:
        raw = p.read_text(encoding="utf-8")
        # Excluded data-plane / core error files: verify no control-plane `/api/v1/` routes leaked in.
        if rel in C1_DATA_PLANE_EXCLUDE:
            if "/api/v1/" in raw:
                cleaned = strip_rust_cfg_test(raw)
                cp_m = re.search(r'"/api/v1/', cleaned)
                if cp_m:
                    ln = line_number_at(cleaned, cp_m.start())
                    errors.append(
                        f"C1 {rel}:{ln} is listed in C1_DATA_PLANE_EXCLUDE but references '/api/v1/' control-plane route"
                    )
            continue

        cleaned = strip_rust_cfg_test(raw)

        # Collect byte spans of explicitly allowlisted helper functions in this file.
        allowed_spans: List[Tuple[int, int]] = []
        for allow_rel, allow_fn in C1_NON_LITERAL_ALLOWED_HELPERS:
            if allow_rel == rel:
                try:
                    b_start, b_end, _ = extract_rust_fn_span(cleaned, allow_fn)
                    allowed_spans.append((b_start, b_end))
                except ValueError:
                    pass

        def in_allowed_helper(offset: int) -> bool:
            return any(s <= offset <= e for s, e in allowed_spans)

        # 1. AppError::<ctor>(...) — require direct string literal error codes outside allowlisted helpers.
        for m in app_err_re.finditer(cleaned):
            ctor = m.group(1)
            if ctor in C1_APP_ERROR_NON_CTOR_METHODS:
                continue
            open_idx = m.end() - 1
            close_idx = find_rust_balanced_span(cleaned, open_idx, "(", ")")
            if close_idx == -1:
                continue
            args = split_rust_top_level_args(cleaned[open_idx + 1 : close_idx])
            code_arg = ""
            if ctor == "service_unavailable" and len(args) >= 2:
                code_arg = args[1]
            elif args:
                code_arg = args[0]
            code_arg_stripped = code_arg.strip()
            ln = line_number_at(cleaned, m.start())
            cm = strict_code_lit_re.match(code_arg_stripped)
            if cm and UPPER_CODE_RE.match(cm.group(1)):
                record(cm.group(1), rel, ln)
                if rel.endswith("/auth.rs") and ctor in ("unauthorized", "forbidden"):
                    auth_401_403_codes.setdefault(cm.group(1), ln)
            elif not in_allowed_helper(m.start()):
                errors.append(
                    f"C1 {rel}:{ln} AppError::{ctor}() uses non-literal or malformed error code "
                    f"'{code_arg_stripped}' outside C1_NON_LITERAL_ALLOWED_HELPERS"
                )

        # 2. "code": "CODE" in json!({...})
        for m in json_code_re.finditer(cleaned):
            record(m.group(1), rel, line_number_at(cleaned, m.start()))

        # 3. validate_text_field(..., "CODE") — skip fn definition itself; enforce literal code at call sites.
        for m in vtf_re.finditer(cleaned):
            prefix = cleaned[max(0, m.start() - 16) : m.start()]
            if re.search(r"\bfn\s+$", prefix):
                continue
            open_idx = m.end() - 1
            close_idx = find_rust_balanced_span(cleaned, open_idx, "(", ")")
            if close_idx == -1:
                continue
            args = split_rust_top_level_args(cleaned[open_idx + 1 : close_idx])
            if args:
                ln = line_number_at(cleaned, m.start())
                arg_str = args[-1].strip()
                cm = strict_code_lit_re.match(arg_str)
                if cm and UPPER_CODE_RE.match(cm.group(1)):
                    record(cm.group(1), rel, ln)
                elif not in_allowed_helper(m.start()):
                    errors.append(
                        f"C1 {rel}:{ln} validate_text_field() uses non-literal error code '{arg_str}'"
                    )

        # 3b. map_pg_unique_or_db(e, "CODE", msg) — skip fn definition itself; enforce literal code.
        for m in pg_uniq_re.finditer(cleaned):
            prefix = cleaned[max(0, m.start() - 16) : m.start()]
            if re.search(r"\bfn\s+$", prefix):
                continue
            open_idx = m.end() - 1
            close_idx = find_rust_balanced_span(cleaned, open_idx, "(", ")")
            if close_idx == -1:
                continue
            args = split_rust_top_level_args(cleaned[open_idx + 1 : close_idx])
            if len(args) >= 2:
                ln = line_number_at(cleaned, m.start())
                arg_str = args[1].strip()
                cm = strict_code_lit_re.match(arg_str)
                if cm and UPPER_CODE_RE.match(cm.group(1)):
                    record(cm.group(1), rel, ln)
                elif not in_allowed_helper(m.start()):
                    errors.append(
                        f"C1 {rel}:{ln} map_pg_unique_or_db() uses non-literal error code '{arg_str}'"
                    )

        # 4. http_error.rs JsonRejection match arms `=> ("CODE", ...)`
        if rel.endswith("/http_error.rs"):
            for m in tuple_code_re.finditer(cleaned):
                record(m.group(1), rel, line_number_at(cleaned, m.start()))
            for m in re.finditer(r'_\s*=>\s*\(\s*"([A-Z][A-Z0-9_]+)"', cleaned):
                record(m.group(1), rel, line_number_at(cleaned, m.start()))

        # 5. Struct literal `code: "CODE"`
        for m in struct_code_re.finditer(cleaned):
            record(m.group(1), rel, line_number_at(cleaned, m.start()))

    client_rel = "frontend/src/api/client.ts"
    client_src = strip_ts_comments_keep_newlines((ROOT / client_rel).read_text(encoding="utf-8"))
    fe_codes = extract_ts_object_keys(client_src, "ERROR_CODE_ZH")

    # Forward: backend -> frontend
    for code, (fpath, ln) in sorted(backend_codes.items()):
        if code not in fe_codes:
            errors.append(
                f"C1 {fpath}:{ln} emits error code '{code}' missing from {client_rel} ERROR_CODE_ZH"
            )

    # Reverse: frontend -> backend (no dead keys outside allowlist)
    for code, ln in sorted(fe_codes.items()):
        if code not in backend_codes and code not in C1_REVERSE_ALLOWLIST:
            errors.append(
                f"C1 {client_rel}:{ln} ERROR_CODE_ZH contains dead key '{code}' not emitted by scanned backend files"
            )

    # Auth 401/403 handler coverage
    s_401 = extract_ts_set_items(client_src, "SESSION_INVALID_401_CODES")
    p_403 = extract_ts_set_items(client_src, "PERMISSION_CHANGED_403_CODES")
    fn_m = re.search(r"function\s+isSessionInvalidStatusCode\b[^{]*\{([^}]*)\}", client_src, re.S)
    fn_body = fn_m.group(1) if fn_m else ""
    fn_codes = set(re.findall(r"""['"]([A-Z][A-Z0-9_]+)['"]""", fn_body))
    covered = s_401 | p_403 | fn_codes

    for req_code in sorted(C1_AUTH_401_403_REQUIRED):
        if req_code not in covered:
            ln = auth_401_403_codes.get(req_code, 1)
            errors.append(
                f"C1 {client_rel}:1 auth code '{req_code}' (auth.rs:{ln}) is not handled by "
                "SESSION_INVALID_401_CODES / PERMISSION_CHANGED_403_CODES / isSessionInvalidStatusCode"
            )

    return errors


# ---------------------------------------------------------------------------
# C2: API routes, query parameter contracts & Vite proxy contract
# ---------------------------------------------------------------------------

def axum_path_to_regex(path: str) -> re.Pattern[str]:
    parts: List[str] = []
    pos = 0
    for m in re.finditer(r"\{(\*?[a-zA-Z0-9_]+)\}", path):
        parts.append(re.escape(path[pos : m.start()]))
        param = m.group(1)
        if param.startswith("*"):
            parts.append(".+")
        else:
            parts.append("[^/]+")
        pos = m.end()
    parts.append(re.escape(path[pos:]))
    return re.compile("^" + "".join(parts) + "$")


def parse_backend_routes_with_handlers() -> List[Tuple[str, str, str, int]]:
    """Return list of `(METHOD, route_path, handler_ref, line_no)` from `lib.rs`."""
    lib_rel = "backend/crates/apicloud-server/src/lib.rs"
    cleaned = strip_rust_cfg_test((ROOT / lib_rel).read_text(encoding="utf-8"))
    routes: List[Tuple[str, str, str, int]] = []
    method_re = re.compile(r"(?:^|[.\s:(])(get|post|put|delete|patch|head|options|any)\s*\(")
    for m in re.finditer(r"\.route\s*\(", cleaned):
        open_idx = m.end() - 1
        close_idx = find_rust_balanced_span(cleaned, open_idx, "(", ")")
        if close_idx == -1:
            continue
        args = split_rust_top_level_args(cleaned[open_idx + 1 : close_idx])
        if len(args) < 2:
            continue
        pm = re.match(r'^"([^"]+)"$', args[0])
        if not pm:
            continue
        route_path = pm.group(1)
        handler_expr = args[1]
        ln = line_number_at(cleaned, m.start())
        seen_meths: Set[str] = set()
        for mm in method_re.finditer(handler_expr):
            meth = mm.group(1).upper()
            if meth in seen_meths:
                continue
            seen_meths.add(meth)
            h_open = mm.end() - 1
            h_close = find_rust_balanced_span(handler_expr, h_open, "(", ")")
            inner = handler_expr[h_open + 1 : h_close].strip() if h_close != -1 else ""
            # Normalize `crate::routes::admin_routes::list_accounts` -> `admin_routes::list_accounts`
            segs = [s.strip() for s in inner.split("::") if s.strip()]
            handler_ref = "::".join(segs[-2:]) if len(segs) >= 2 else (segs[0] if segs else "")
            routes.append((meth, route_path, handler_ref, ln))
    return routes


def _apply_serde_rename_all(field_name: str, rename_all: Optional[str]) -> str:
    if rename_all == "camelCase":
        parts = field_name.split("_")
        return parts[0] + "".join(p.capitalize() for p in parts[1:])
    if rename_all == "kebab-case":
        return field_name.replace("_", "-")
    return field_name


def parse_backend_query_contracts() -> Dict[str, Tuple[str, Set[str], Set[str], str]]:
    """Parse backend `routes/*.rs` query structs (any visibility, with `#[serde(rename)]`)
    and `AppQuery<T>` handler bindings.

    Returns `{handler_key: (struct_name, struct_wire_fields, used_wire_fields, struct_rel_path)}`
    where `handler_key` is indexed by both `module::fn_name` and `fn_name`.
    """
    routes_dir = ROOT / "backend" / "crates" / "apicloud-server" / "src" / "routes"
    if not routes_dir.is_dir():
        return {}

    # struct_name -> (rust_field_to_wire_map, rel_path)
    struct_defs: Dict[str, Tuple[Dict[str, str], str]] = {}
    handler_specs: List[Tuple[str, str, str, str, str]] = []  # (mod, fn, struct, var, body)

    app_query_re = re.compile(
        r"AppQuery\s*\(\s*(?:mut\s+)?([a-zA-Z_][a-zA-Z0-9_]*)\s*\)\s*:\s*AppQuery<\s*(?:[a-zA-Z0-9_]+::)*([A-Z][A-Za-z0-9_]*)\s*>"
    )
    struct_re = re.compile(r"\b(?:pub(?:\s*\([^)]*\))?\s+)?struct\s+([A-Z][A-Za-z0-9_]*)\s*\{")
    fn_sig_re = re.compile(r"\b(?:pub(?:\s*\([^)]*\))?\s+)?async\s+fn\s+([a-z_][a-z0-9_]*)\s*\(")
    field_re = re.compile(r"^\s*(?:pub(?:\s*\([^)]*\))?\s+)?([a-z_][a-z0-9_]*)\s*:")

    for rs_path in sorted(routes_dir.glob("*.rs")):
        rel = rel_path(rs_path)
        if is_rust_test_file(rel):
            continue
        cleaned = strip_rust_cfg_test(rs_path.read_text(encoding="utf-8"))
        mod_name = rs_path.stem

        # 1. Collect all structs (pub, pub(crate), or private) and build rust_field -> wire_name map
        for sm in struct_re.finditer(cleaned):
            sname = sm.group(1)
            brace_open = sm.end() - 1
            brace_close = find_rust_balanced_span(cleaned, brace_open, "{", "}")
            if brace_close == -1:
                continue
            attr_window = cleaned[max(0, sm.start() - 300) : sm.start()]
            ra_m = re.search(r'#\[\s*serde\([^)]*\brename_all\s*=\s*"([^"]+)"', attr_window)
            rename_all = ra_m.group(1) if ra_m else None
            body = cleaned[brace_open + 1 : brace_close]
            rust_to_wire: Dict[str, str] = {}
            pending_rename: Optional[str] = None
            for line in body.splitlines():
                ren_m = re.search(r'#\[\s*serde\([^)]*\brename\s*=\s*"([^"]+)"', line)
                if ren_m:
                    pending_rename = ren_m.group(1)
                fm = field_re.match(line)
                if fm:
                    rust_name = fm.group(1)
                    wire_name = pending_rename or _apply_serde_rename_all(rust_name, rename_all)
                    rust_to_wire[rust_name] = wire_name
                    pending_rename = None
            if rust_to_wire:
                struct_defs[sname] = (rust_to_wire, rel)

        # 2. Collect all handlers (any visibility) with AppQuery<Struct>
        for fm in fn_sig_re.finditer(cleaned):
            fn_name = fm.group(1)
            p_open = fm.end() - 1
            p_close = find_rust_balanced_span(cleaned, p_open, "(", ")")
            if p_close == -1:
                continue
            params = cleaned[p_open + 1 : p_close]
            qm = app_query_re.search(params)
            if not qm:
                continue
            var_name = qm.group(1)
            struct_name = qm.group(2)
            brace_open = cleaned.find("{", p_close)
            if brace_open == -1:
                continue
            brace_close = find_rust_balanced_span(cleaned, brace_open, "{", "}")
            if brace_close == -1:
                continue
            fn_body = cleaned[brace_open + 1 : brace_close]
            handler_specs.append((mod_name, fn_name, struct_name, var_name, fn_body))

    contracts: Dict[str, Tuple[str, Set[str], Set[str], str]] = {}
    for mod_name, fn_name, struct_name, var_name, fn_body in handler_specs:
        if struct_name not in struct_defs:
            continue
        rust_to_wire, struct_rel = struct_defs[struct_name]
        struct_wire_fields = set(rust_to_wire.values())
        raw_used = set(re.findall(rf"\b{re.escape(var_name)}\.([a-z_][a-z0-9_]*)\b", fn_body))
        used_wire_fields = {rust_to_wire[rf] for rf in raw_used if rf in rust_to_wire}
        val = (struct_name, struct_wire_fields, used_wire_fields, struct_rel)
        contracts[f"{mod_name}::{fn_name}"] = val
        contracts.setdefault(fn_name, val)
    return contracts


def _split_query_segments_top_level(query_str: str) -> List[str]:
    """Split a URL query string on `&` outside `${...}` template interpolations."""
    segs: List[str] = []
    cur: List[str] = []
    i = 0
    n = len(query_str)
    depth_interp = 0
    while i < n:
        c = query_str[i]
        if c == "$" and i + 1 < n and query_str[i + 1] == "{":
            depth_interp += 1
            cur.append("${")
            i += 2
            continue
        if depth_interp > 0:
            if c == "{":
                depth_interp += 1
            elif c == "}":
                depth_interp -= 1
            cur.append(c)
            i += 1
            continue
        if c == "&":
            segs.append("".join(cur))
            cur = []
            i += 1
            continue
        cur.append(c)
        i += 1
    if cur:
        segs.append("".join(cur))
    return segs


def _extract_url_search_params_keys_from_block(block: str) -> Set[str]:
    keys: Set[str] = set()
    for m in re.finditer(r"""\.(?:set|append)\s*\(\s*['"]([A-Za-z_][A-Za-z0-9_]*)['"]""", block):
        keys.add(m.group(1))
    for m in re.finditer(r"\bnew\s+URLSearchParams\s*\(\s*\{", block):
        b_open = m.end() - 1
        b_close = find_balanced_span(block, b_open, "{", "}")
        if b_close != -1:
            inner = block[b_open + 1 : b_close]
            for km in re.finditer(r"""(?:^|[,{\s])(?:'([^']+)'|"([^"]+)"|([A-Za-z_][A-Za-z0-9_]*))\s*:""", inner):
                k = km.group(1) or km.group(2) or km.group(3)
                if k:
                    keys.add(k)
    for m in re.finditer(r"""\bnew\s+URLSearchParams\s*\(\s*['"]([^'"]+)['"]\s*\)""", block):
        for seg in m.group(1).lstrip("?").split("&"):
            km = re.match(r"^([A-Za-z_][A-Za-z0-9_]*)=", seg.strip())
            if km:
                keys.add(km.group(1))
    return keys


def _find_ts_fn_body(src: str, fn_name: str, near_offset: int) -> Optional[str]:
    """Find the body of `const <fn_name> = (...) => { ... }` or `function <fn_name>(...) { ... }`."""
    patterns = [
        re.compile(rf"\b(?:const|let|var)\s+{re.escape(fn_name)}\s*=\s*\([^)]*\)\s*(?::[^=]+)?=>\s*\{{", re.S),
        re.compile(rf"\bfunction\s+{re.escape(fn_name)}\s*\([^)]*\)\s*(?::[^{{]+)?\{{", re.S),
    ]
    candidates: List[Tuple[int, str]] = []
    for pat in patterns:
        for m in pat.finditer(src):
            b_open = m.end() - 1
            b_close = find_balanced_span(src, b_open, "{", "}")
            if b_close != -1:
                candidates.append((m.start(), src[b_open + 1 : b_close]))
    if not candidates:
        return None
    # Prefer the closest preceding definition to the call site
    before = [c for c in candidates if c[0] <= near_offset]
    chosen = max(before, key=lambda x: x[0]) if before else candidates[0]
    return chosen[1]


def _extract_interpolations_from_template_chunk(chunk: str) -> List[str]:
    """Extract top-level `${...}` expression bodies from a template literal chunk."""
    exprs: List[str] = []
    i = 0
    n = len(chunk)
    while i < n:
        if chunk[i] == "$" and i + 1 < n and chunk[i + 1] == "{":
            close_i = find_balanced_span(chunk, i + 1, "{", "}")
            if close_i == -1:
                break
            exprs.append(chunk[i + 2 : close_i])
            i = close_i + 1
            continue
        i += 1
    return exprs


def _extract_keys_from_ts_interp_literals(expr: str, allow_leading_key: bool) -> Set[str]:
    """Scan static string/template fragments inside a `${...}` expression for `[?&]key=` (or leading `key=`)."""
    keys: Set[str] = set()
    i = 0
    n = len(expr)
    while i < n:
        c = expr[i]
        if c in ("'", '"', "`"):
            quote = c
            i += 1
            buf: List[str] = []
            while i < n:
                ch = expr[i]
                if ch == "\\" and i + 1 < n:
                    buf.append(expr[i : i + 2])
                    i += 2
                    continue
                if quote == "`" and ch == "$" and i + 1 < n and expr[i + 1] == "{":
                    # Recurse into nested template interpolation & flush static text before it
                    nested_close = find_balanced_span(expr, i + 1, "{", "}")
                    if nested_close == -1:
                        break
                    buf.append("VAL")
                    keys |= _extract_keys_from_ts_interp_literals(
                        expr[i + 2 : nested_close], allow_leading_key=False
                    )
                    i = nested_close + 1
                    continue
                if ch == quote:
                    i += 1
                    break
                buf.append(ch)
                i += 1
            frag = "".join(buf)
            for km in re.finditer(r"(?:[?&])([A-Za-z_][A-Za-z0-9_]*)=(?!=)", frag):
                keys.add(km.group(1))
            if allow_leading_key:
                lead = re.match(r"^\s*([A-Za-z_][A-Za-z0-9_]*)=(?!=)", frag)
                if lead:
                    keys.add(lead.group(1))
            continue
        i += 1
    return keys


def _resolve_ts_query_var_keys(
    ts_src: str,
    var_name: str,
    call_offset: int,
    visited: Optional[Set[str]] = None,
) -> Tuple[Set[str], List[str]]:
    """Resolve query keys produced by a local variable (URLSearchParams, indirect `.toString()`,
    builder call assignment, or static query string literal)."""
    seen = set(visited) if visited else set()
    if var_name in seen:
        return set(), []
    next_seen = seen | {var_name}
    keys: Set[str] = set()
    warnings: List[str] = []
    win_start = max(0, call_offset - 4000)
    window = ts_src[win_start:call_offset]

    # 1. Direct `var.set('k', ...)` / `var.append('k', ...)`
    for sm in re.finditer(
        rf"\b{re.escape(var_name)}\.(?:set|append)\s*\(\s*['\"]([A-Za-z_][A-Za-z0-9_]*)['\"]",
        window,
    ):
        keys.add(sm.group(1))

    # 2. `const/let/var varName = new URLSearchParams(...)`
    for cm in re.finditer(
        rf"\b(?:const|let|var)\s+{re.escape(var_name)}\s*=\s*new\s+URLSearchParams\s*\(",
        window,
    ):
        p_open = cm.end() - 1
        p_close = find_balanced_span(window, p_open, "(", ")")
        if p_close != -1:
            keys |= _extract_url_search_params_keys_from_block(window[cm.start() : p_close + 1])

    # 3. Indirect `.toString()`: `const qs = params.toString()`
    for im in re.finditer(
        rf"\b(?:const|let|var)\s+{re.escape(var_name)}\s*=\s*([A-Za-z_$][A-Za-z0-9_$]*)\.toString\s*\(\s*\)",
        window,
    ):
        src_var = im.group(1)
        sub_keys, sub_warns = _resolve_ts_query_var_keys(
            ts_src, src_var, win_start + im.start(), next_seen
        )
        keys |= sub_keys
        warnings.extend(sub_warns)

    # 4. Indirect builder call: `const qs = buildErrParams()`
    for bm in re.finditer(
        rf"\b(?:const|let|var)\s+{re.escape(var_name)}\s*=\s*([A-Za-z_$][A-Za-z0-9_$]*)\s*\([^)]*\)",
        window,
    ):
        callee = bm.group(1)
        if callee in ("String", "encodeURIComponent"):
            continue
        fn_body = _find_ts_fn_body(ts_src, callee, win_start + bm.start())
        if fn_body is not None:
            keys |= _extract_url_search_params_keys_from_block(fn_body)

    # 5. Direct string/template assignment: `const qs = 'a=1&b=2'` / `` const qs = `a=${x}` ``
    for lm in re.finditer(
        rf"\b(?:const|let|var)\s+{re.escape(var_name)}\s*=\s*(['\"`])",
        window,
    ):
        q_start = lm.end() - 1
        quote = window[q_start]
        lit_expr: Optional[str] = None
        if quote == "`":
            tpl_end = _skip_ts_template_literal(window, q_start, len(window))
            if tpl_end > q_start + 1 and window[tpl_end - 1] == "`":
                lit_expr = window[q_start:tpl_end]
        else:
            j = q_start + 1
            while j < len(window):
                if window[j] == "\\" and j + 1 < len(window):
                    j += 2
                    continue
                if window[j] == quote:
                    lit_expr = window[q_start : j + 1]
                    break
                j += 1
        if lit_expr is not None:
            sub_keys, sub_warns = extract_fe_query_keys(
                ts_src, quote + "/dummy?" + lit_expr[1:-1] + quote, win_start + lm.start()
            )
            keys |= sub_keys
            warnings.extend(sub_warns)

    return keys, warnings


def extract_fe_query_keys(
    ts_src: str, raw_url_expr: str, call_offset: int
) -> Tuple[Set[str], List[str]]:
    """Extract query parameter keys from a frontend URL literal/template expression.

    Supports inline `k=v`, `buildFn()`, direct & indirect `URLSearchParams` variables
    (fail-closed if unresolved), and conditional template interpolations (`?page=1${cond ? `&k=${x}` : ''}`).
    Returns `(keys, parse_warnings)`.
    """
    raw = raw_url_expr.strip()
    if (raw.startswith("'") and raw.endswith("'")) or (raw.startswith('"') and raw.endswith('"')) or (
        raw.startswith("`") and raw.endswith("`")
    ):
        inner = raw[1:-1]
    else:
        return set(), []
    if "?" not in inner:
        return set(), []

    _path_part, query_part = inner.split("?", 1)
    query_part = query_part.split("#", 1)[0]

    keys: Set[str] = set()
    warnings: List[str] = []

    for seg_idx, seg in enumerate(_split_query_segments_top_level(query_part)):
        seg = seg.strip()
        if not seg:
            continue
        kv_m = re.match(r"^([A-Za-z_][A-Za-z0-9_]*)=", seg)
        if kv_m:
            keys.add(kv_m.group(1))
            # Also inspect any trailing `${...}` conditional splices attached to the value
            # e.g. `?page=1${cond ? `&fake=${x}` : ''}`
            tail_after_eq = seg[kv_m.end() :]
            for expr in _extract_interpolations_from_template_chunk(tail_after_eq):
                keys |= _extract_keys_from_ts_interp_literals(expr, allow_leading_key=False)
            continue
        fn_m = re.match(r"^\$\{\s*([A-Za-z_$][A-Za-z0-9_$]*)\s*\([^)]*\)\s*\}$", seg)
        if fn_m:
            fn_name = fn_m.group(1)
            fn_body = _find_ts_fn_body(ts_src, fn_name, call_offset)
            if fn_body is None:
                warnings.append(f"could not locate query builder function '{fn_name}'")
            else:
                extracted = _extract_url_search_params_keys_from_block(fn_body)
                if not extracted:
                    warnings.append(f"query builder function '{fn_name}' yielded zero query keys")
                keys |= extracted
            continue
        var_m = re.match(r"^\$\{\s*([A-Za-z_$][A-Za-z0-9_$]*)(?:\.toString\(\s*\))?\s*\}$", seg)
        if var_m:
            var_name = var_m.group(1)
            resolved_keys, var_warns = _resolve_ts_query_var_keys(ts_src, var_name, call_offset)
            warnings.extend(var_warns)
            if not resolved_keys and not var_warns:
                warnings.append(f"query variable '{var_name}' yielded zero extractable query keys")
            keys |= resolved_keys
            continue
        # Arbitrary dynamic interpolation segment (e.g. `?${cond ? `fake=${x}` : ''}`)
        interps = _extract_interpolations_from_template_chunk(seg)
        if interps:
            seg_keys: Set[str] = set()
            for expr in interps:
                seg_keys |= _extract_keys_from_ts_interp_literals(
                    expr, allow_leading_key=(seg_idx == 0)
                )
            if not seg_keys:
                warnings.append(f"dynamic query segment '{seg}' yielded zero extractable query keys")
            keys |= seg_keys
    return keys, warnings


def normalize_fe_path(raw_expr: str) -> Optional[str]:
    raw_expr = raw_expr.strip()
    if (raw_expr.startswith("'") and raw_expr.endswith("'")) or (
        raw_expr.startswith('"') and raw_expr.endswith('"')
    ):
        val = raw_expr[1:-1]
    elif raw_expr.startswith("`") and raw_expr.endswith("`"):
        inner = raw_expr[1:-1]
        val = re.sub(r"\$\{[^}]+\}", "PARAM", inner)
    else:
        return None
    if not val.startswith("/"):
        return None
    val = val.split("?", 1)[0]
    val = val.split("#", 1)[0]
    return val


def extract_http_method_from_opts(opts_expr: str) -> str:
    m = re.search(r"""\bmethod\s*:\s*['"]([A-Za-z]+)['"]""", opts_expr)
    return m.group(1).upper() if m else "GET"


def check_c2_routes_and_proxy() -> List[str]:
    errors: List[str] = []
    lib_rel = "backend/crates/apicloud-server/src/lib.rs"
    routes_with_handlers = parse_backend_routes_with_handlers()
    compiled = [
        (meth, rpath, href, ln, axum_path_to_regex(rpath))
        for meth, rpath, href, ln in routes_with_handlers
    ]
    query_contracts = parse_backend_query_contracts()
    matched_backend: Set[str] = set()

    # Scan frontend/src/** for apiFetch / prefetchPrivate calls (including nested generics)
    fe_root = ROOT / "frontend" / "src"
    call_re = re.compile(r"\b(apiFetch|prefetchPrivate)(?:<(?:[^<>]|<[^<>]*>)*>)?\s*\(")
    for ts_file in sorted(fe_root.rglob("*")):
        if ts_file.suffix not in (".ts", ".tsx"):
            continue
        name = ts_file.name
        if ".test." in name or ".spec." in name:
            continue
        text = ts_file.read_text(encoding="utf-8")
        cleaned_ts = strip_ts_comments_keep_newlines(text)
        rel = rel_path(ts_file)
        for m in call_re.finditer(cleaned_ts):
            fn_name = m.group(1)
            # Skip function declarations (`function apiFetch` / `function prefetchPrivate`)
            prefix = cleaned_ts[max(0, m.start() - 20) : m.start()]
            if re.search(r"\bfunction\s*$", prefix):
                continue
            open_idx = m.end() - 1
            close_idx = find_balanced_span(cleaned_ts, open_idx, "(", ")")
            if close_idx == -1:
                continue
            args = split_top_level_args(cleaned_ts[open_idx + 1 : close_idx])
            ln = line_number_at(cleaned_ts, m.start())
            if fn_name == "apiFetch":
                if not args:
                    continue
                raw_url_expr = args[0]
                fe_path = normalize_fe_path(raw_url_expr)
                method = extract_http_method_from_opts(args[1]) if len(args) >= 2 else "GET"
            else:  # prefetchPrivate(qc, key, path, ...)
                if len(args) < 3:
                    continue
                raw_url_expr = args[2]
                fe_path = normalize_fe_path(raw_url_expr)
                method = "GET"
            if fe_path is None:
                continue

            hits = [
                (rm, rp, href)
                for rm, rp, href, _rln, cre in compiled
                if (rm == method or rm == "ANY") and cre.match(fe_path)
            ]
            if not hits and fe_path.endswith("PARAM"):
                trimmed = fe_path[:-5]
                if trimmed and not trimmed.endswith("/"):
                    hits = [
                        (rm, rp, href)
                        for rm, rp, href, _rln, cre in compiled
                        if (rm == method or rm == "ANY") and cre.match(trimmed)
                    ]
            if not hits:
                errors.append(
                    f"C2 {rel}:{ln} calls '{method} {fe_path}' which matches no route in {lib_rel}"
                )
            else:
                for rm, rp, _href in hits:
                    matched_backend.add(f"{rm} {rp}")

                # C2+: Validate frontend query parameter keys against backend AppQuery<T> struct & handler usage
                fe_qkeys, q_warns = extract_fe_query_keys(cleaned_ts, raw_url_expr, m.start())
                for w in q_warns:
                    errors.append(f"C2 {rel}:{ln} {w} for '{method} {fe_path}'")
                if fe_qkeys:
                    for rm, rp, href in hits:
                        if not rp.startswith("/api/v1/"):
                            continue
                        qc_entry = query_contracts.get(href) or query_contracts.get(
                            href.split("::")[-1]
                        )
                        if qc_entry is None:
                            errors.append(
                                f"C2 {rel}:{ln} sends query params {sorted(fe_qkeys)} to '{rm} {rp}', "
                                f"but backend handler '{href}' declares no AppQuery<T>"
                            )
                            continue
                        struct_name, struct_fields, used_fields, struct_rel = qc_entry
                        for qk in sorted(fe_qkeys):
                            if qk not in struct_fields:
                                errors.append(
                                    f"C2 {rel}:{ln} sends unknown query param '{qk}' to '{rm} {rp}' "
                                    f"(not in {struct_name} at {struct_rel})"
                                )
                            elif used_fields and qk not in used_fields:
                                errors.append(
                                    f"C2 {rel}:{ln} sends query param '{qk}' to '{rm} {rp}' "
                                    f"which is not read by handler '{href}'"
                                )

    # Backend /api/v1/* routes not consumed by frontend
    for meth, rpath, _href, ln in routes_with_handlers:
        if not rpath.startswith("/api/v1/"):
            continue
        key = f"{meth} {rpath}"
        if key not in matched_backend and key not in C2_BACKEND_UNCONSUMED_ALLOWLIST:
            errors.append(
                f"C2 {lib_rel}:{ln} exposes '/api/v1' route '{key}' not called by frontend and not in allowlist"
            )

    # Vite server.proxy keys must be valid backend routes or prefixes
    vite_rel = "frontend/vite.config.ts"
    vite_src = strip_ts_comments_keep_newlines((ROOT / vite_rel).read_text(encoding="utf-8"))
    proxy_m = re.search(r"\bproxy\s*:\s*\{", vite_src)
    if not proxy_m:
        errors.append(f"C2 {vite_rel}:1 missing server.proxy configuration")
    else:
        p_open = proxy_m.end() - 1
        p_close = find_balanced_span(vite_src, p_open, "{", "}")
        p_body = vite_src[p_open + 1 : p_close]
        p_offset = p_open + 1
        all_paths = [rp for _m, rp, _h, _l in routes_with_handlers]
        for km in re.finditer(r"""^\s*['"](/[^'"]+)['"]\s*:""", p_body, re.M):
            pkey = km.group(1)
            pln = line_number_at(vite_src, p_offset + km.start())
            if not any(rp == pkey or rp.startswith(pkey.rstrip("/") + "/") for rp in all_paths):
                errors.append(
                    f"C2 {vite_rel}:{pln} proxy key '{pkey}' does not match any backend route or prefix in {lib_rel}"
                )

    return errors


# ---------------------------------------------------------------------------
# C3: Environment variables three-way alignment
# ---------------------------------------------------------------------------

def collect_backend_ops_env_vars() -> Dict[str, Tuple[str, int]]:
    found: Dict[str, Tuple[str, int]] = {}
    targets = [
        "backend/crates/apicloud-core/src/config.rs",
        "backend/crates/apicloud-db/src/partitions.rs",
        "backend/crates/apicloud-server/src/lib.rs",
        "backend/crates/apicloud-server/src/auth.rs",
        "backend/crates/apicloud-server/src/main.rs",
    ]
    env_var_re = re.compile(r'\b(?:std::)?env::var(?:_os)?\s*\(\s*"([A-Z][A-Z0-9_]+)"\s*\)')
    cfg_get_re = re.compile(r'\b(?:get|parse_env_opt|parse_env_bool)\s*\(\s*(?:get\s*,\s*)?"([A-Z][A-Z0-9_]+)"')

    for rel in targets:
        cleaned = strip_rust_cfg_test((ROOT / rel).read_text(encoding="utf-8"))
        for m in env_var_re.finditer(cleaned):
            name = m.group(1)
            if name not in C3_NON_OPS_ENV_IGNORE:
                found.setdefault(name, (rel, line_number_at(cleaned, m.start())))
        if rel.endswith("config.rs"):
            for m in cfg_get_re.finditer(cleaned):
                name = m.group(1)
                if name not in C3_NON_OPS_ENV_IGNORE:
                    found.setdefault(name, (rel, line_number_at(cleaned, m.start())))
    return found


def parse_env_example_keys(path: Path) -> Set[str]:
    keys: Set[str] = set()
    for line in path.read_text(encoding="utf-8").splitlines():
        m = re.match(r"^\s*#?\s*([A-Z][A-Z0-9_]+)\s*=", line)
        if m:
            keys.add(m.group(1))
    return keys


def parse_compose_env_keys(path: Path) -> Set[str]:
    """Extract environment variable keys strictly inside services.apicloud.environment."""
    keys: Set[str] = set()
    in_apicloud = False
    apicloud_indent: Optional[int] = None
    in_env = False
    env_indent: Optional[int] = None
    for line in path.read_text(encoding="utf-8").splitlines():
        if not line.strip() or line.lstrip().startswith("#"):
            continue
        indent = len(line) - len(line.lstrip(" "))
        stripped = line.strip()
        if re.match(r"^apicloud:\s*$", stripped):
            in_apicloud = True
            apicloud_indent = indent
            in_env = False
            env_indent = None
            continue
        if in_apicloud and apicloud_indent is not None and indent <= apicloud_indent:
            in_apicloud = False
            in_env = False
            continue
        if in_apicloud:
            if re.match(r"^environment:\s*$", stripped):
                in_env = True
                env_indent = indent
                continue
            if in_env and env_indent is not None and indent <= env_indent:
                in_env = False
                continue
            if in_env:
                m = re.match(r"^([A-Z][A-Z0-9_]+)\s*:", stripped)
                if m:
                    keys.add(m.group(1))
    return keys


def check_c3_env_alignment() -> List[str]:
    errors: List[str] = []
    scanned = collect_backend_ops_env_vars()
    for var in C3_REQUIRED_OPS_VARS:
        scanned.setdefault(var, ("(required list)", 1))

    env_ex_rel = "deploy/.env.example"
    compose_rel = "deploy/docker-compose.yml"
    test_compose_rel = "deploy/docker-compose.test.yml"

    env_ex_keys = parse_env_example_keys(ROOT / env_ex_rel)
    compose_keys = parse_compose_env_keys(ROOT / compose_rel)
    test_compose_keys = parse_compose_env_keys(ROOT / test_compose_rel)

    for var, (src_file, src_ln) in sorted(scanned.items()):
        for label, keyset in [
            (env_ex_rel, env_ex_keys),
            (compose_rel, compose_keys),
            (test_compose_rel, test_compose_keys),
        ]:
            if var not in keyset:
                errors.append(
                    f"C3 {label}:1 missing env var '{var}' (declared at {src_file}:{src_ln})"
                )
    return errors


# ---------------------------------------------------------------------------
# C4: Version, Node version, and crawler policy docs alignment
# ---------------------------------------------------------------------------

def check_c4_versions_and_policies() -> List[str]:
    errors: List[str] = []

    # Workspace Cargo.toml version == frontend/package.json version == edge/Cargo.toml version
    cargo_rel = "backend/Cargo.toml"
    cargo_txt = (ROOT / cargo_rel).read_text(encoding="utf-8")
    ws_m = re.search(r"\[workspace\.package\][^\[]*?\bversion\s*=\s*\"([^\"]+)\"", cargo_txt, re.S)
    cargo_ver = ws_m.group(1) if ws_m else None
    cargo_ln = line_number_at(cargo_txt, ws_m.start()) if ws_m else 1

    pkg_rel = "frontend/package.json"
    pkg_txt = (ROOT / pkg_rel).read_text(encoding="utf-8")
    pkg_ver = json.loads(pkg_txt).get("version")
    pkg_ver_m = re.search(r'"version"\s*:', pkg_txt)
    pkg_ln = line_number_at(pkg_txt, pkg_ver_m.start()) if pkg_ver_m else 1

    if not cargo_ver or cargo_ver != pkg_ver:
        errors.append(
            f"C4 {cargo_rel}:{cargo_ln} version '{cargo_ver}' != {pkg_rel}:{pkg_ln} version '{pkg_ver}'"
        )

    edge_rel = "edge/Cargo.toml"
    edge_path = ROOT / edge_rel
    if not edge_path.is_file():
        errors.append(f"C4 {edge_rel}:1 missing standalone edge Cargo.toml")
    else:
        edge_txt = edge_path.read_text(encoding="utf-8")
        edge_m = re.search(r"\[package\][^\[]*?\bversion\s*=\s*\"([^\"]+)\"", edge_txt, re.S)
        edge_ver = edge_m.group(1) if edge_m else None
        edge_ln = line_number_at(edge_txt, edge_m.start()) if edge_m else 1
        if not cargo_ver or edge_ver != cargo_ver:
            errors.append(
                f"C4 {edge_rel}:{edge_ln} version '{edge_ver}' != {cargo_rel}:{cargo_ln} version '{cargo_ver}'"
            )

    # robots.txt and tdmrep.json exact match with lib.rs constants
    lib_rel = "backend/crates/apicloud-server/src/lib.rs"
    lib_txt = (ROOT / lib_rel).read_text(encoding="utf-8")
    for const_name, file_rel in [
        ("ROBOTS_TXT_CONTENT", "frontend/public/robots.txt"),
        ("TDMREP_JSON_CONTENT", "frontend/public/.well-known/tdmrep.json"),
    ]:
        try:
            const_val, const_ln = extract_rust_const_str(lib_txt, const_name)
        except ValueError as exc:
            errors.append(f"C4 {lib_rel}:1 failed to parse {const_name}: {exc}")
            continue
        file_val = (ROOT / file_rel).read_text(encoding="utf-8")
        if file_val != const_val:
            errors.append(
                f"C4 {file_rel}:1 content diverges from {lib_rel}:{const_ln} {const_name}"
            )

    # Node major version alignment: Dockerfile, _frontend-verify.yml, README.md, README_CN.md
    df_rel = "deploy/Dockerfile"
    df_txt = (ROOT / df_rel).read_text(encoding="utf-8")
    df_m = re.search(r"^FROM\s+node:(\d+)", df_txt, re.M)
    df_node = df_m.group(1) if df_m else None
    df_ln = line_number_at(df_txt, df_m.start()) if df_m else 1

    for wf_rel in (".github/workflows/_frontend-verify.yml", ".github/workflows/security.yml"):
        wf_txt = (ROOT / wf_rel).read_text(encoding="utf-8")
        matches = list(re.finditer(r"node-version:\s*['\"]?(\d+)['\"]?", wf_txt))
        if not matches:
            errors.append(f"C4 {wf_rel}:1 missing node-version declaration")
            continue
        for wm in matches:
            wf_node = wm.group(1)
            wf_ln = line_number_at(wf_txt, wm.start())
            if not df_node or df_node != wf_node:
                errors.append(
                    f"C4 {df_rel}:{df_ln} FROM node:{df_node} != {wf_rel}:{wf_ln} node-version: {wf_node}"
                )

    for readme_rel in ("README.md", "README_CN.md"):
        rt = (ROOT / readme_rel).read_text(encoding="utf-8")
        rm = re.search(r"\*\*Node\.js\*\*\s*`(\d+)\+`", rt)
        r_node = rm.group(1) if rm else None
        r_ln = line_number_at(rt, rm.start()) if rm else 1
        if not df_node or r_node != df_node:
            errors.append(
                f"C4 {readme_rel}:{r_ln} documents Node.js {r_node}+ != {df_rel}:{df_ln} node:{df_node}"
            )

    return errors


# ---------------------------------------------------------------------------
# C5: RuntimeSettings fields & UI log_level enum consistency
# ---------------------------------------------------------------------------

def parse_rust_struct_fields(src: str, struct_name: str) -> List[Tuple[str, str, int]]:
    """Return list of `(field_name, field_type, line_no)` for a Rust struct."""
    m = re.search(rf"\bpub\s+struct\s+{re.escape(struct_name)}\s*\{{", src)
    if not m:
        raise ValueError(f"Struct {struct_name} not found")
    brace_open = m.end() - 1
    brace_close = find_rust_balanced_span(src, brace_open, "{", "}")
    if brace_close == -1:
        raise ValueError(f"Struct {struct_name} unterminated")
    body = src[brace_open + 1 : brace_close]
    base = brace_open + 1
    fields: List[Tuple[str, str, int]] = []
    for fm in re.finditer(r"^\s*pub\s+([a-z_][a-z0-9_]*)\s*:\s*([^,\n]+)\s*,?", body, re.M):
        fname = fm.group(1)
        ftype = fm.group(2).strip()
        fln = line_number_at(src, base + fm.start())
        fields.append((fname, ftype, fln))
    return fields


def strip_ts_comments_keep_newlines(src: str) -> str:
    """Replace TS/JS line & block comments with spaces while preserving line numbers,
    strings, template literals, and regex literals (preventing quotes inside `/.../` from desyncing)."""
    n = len(src)
    out: List[str] = []
    i = 0
    prev_kind = "start"
    prev_val = ""
    while i < n:
        ch = src[i]
        nxt = src[i + 1] if i + 1 < n else ""
        if ch in (" ", "\t", "\r", "\n"):
            out.append(ch)
            i += 1
            continue
        if ch == "`":
            i = _strip_ts_template_literal(src, i, n, out)
            prev_kind = "string"
            prev_val = "`"
            continue
        if ch in ('"', "'"):
            quote = ch
            out.append(ch)
            i += 1
            while i < n:
                c = src[i]
                out.append(c)
                if c == "\\" and i + 1 < n:
                    i += 1
                    out.append(src[i])
                    i += 1
                    continue
                i += 1
                if c == quote:
                    break
            prev_kind = "string"
            prev_val = quote
            continue
        if ch == "/" and nxt == "/":
            while i < n and src[i] != "\n":
                out.append(" ")
                i += 1
            continue
        if ch == "/" and nxt == "*":
            out.append("  ")
            i += 2
            while i < n:
                if i + 1 < n and src[i] == "*" and src[i + 1] == "/":
                    out.append("  ")
                    i += 2
                    break
                out.append("\n" if src[i] == "\n" else " ")
                i += 1
            continue
        if ch == "/" and (
            prev_kind == "start"
            or (prev_kind == "punct" and prev_val in _JS_REGEX_PREFIX_PUNCTS)
            or (prev_kind == "word" and prev_val in _JS_REGEX_PREFIX_KEYWORDS)
        ):
            re_end = _scan_js_regex_literal(src, i, n)
            if re_end != -1:
                out.append(src[i:re_end])
                i = re_end
                prev_kind = "regex"
                prev_val = "/"
                continue
        if ch.isalpha() or ch in ("_", "$"):
            j = i + 1
            while j < n and (src[j].isalnum() or src[j] in ("_", "$")):
                j += 1
            word = src[i:j]
            out.append(word)
            prev_kind = "word"
            prev_val = word
            i = j
            continue
        if ch.isdigit():
            j = i + 1
            while j < n and (src[j].isalnum() or src[j] in (".", "_")):
                j += 1
            out.append(src[i:j])
            prev_kind = "number"
            prev_val = src[i:j]
            i = j
            continue
        if ch == "=" and nxt == ">":
            out.append("=>")
            prev_kind = "punct"
            prev_val = "=>"
            i += 2
            continue
        out.append(ch)
        prev_kind = "close" if ch in (")", "]", "}") else "punct"
        prev_val = ch
        i += 1
    return "".join(out)


def _skip_ts_balanced_angles(cleaned_src: str, start_idx: int, limit: int) -> int:
    """Skip balanced `<...>` starting at `start_idx` (`cleaned_src[start_idx] == '<'`),
    respecting strings, `=>` arrows, and nested delimiters. Returns index after closing `>` or -1."""
    if start_idx >= limit or cleaned_src[start_idx] != "<":
        return -1
    depth_angle = 0
    depth_paren = depth_brack = depth_brace = 0
    i = start_idx
    while i < limit:
        c = cleaned_src[i]
        if c in ('"', "'", "`"):
            quote = c
            i += 1
            while i < limit:
                if cleaned_src[i] == "\\" and i + 1 < limit:
                    i += 2
                    continue
                if cleaned_src[i] == quote:
                    i += 1
                    break
                i += 1
            continue
        if c == "(":
            depth_paren += 1
        elif c == ")":
            depth_paren = max(0, depth_paren - 1)
        elif c == "[":
            depth_brack += 1
        elif c == "]":
            depth_brack = max(0, depth_brack - 1)
        elif c == "{":
            depth_brace += 1
        elif c == "}":
            depth_brace = max(0, depth_brace - 1)
        elif depth_paren == 0 and depth_brack == 0 and depth_brace == 0:
            if c == "<":
                depth_angle += 1
            elif c == ">" and not (i > 0 and cleaned_src[i - 1] == "="):
                depth_angle -= 1
                if depth_angle == 0:
                    return i + 1
        i += 1
    return -1


def _split_ts_top_level_union_intersection(
    cleaned_src: str, start_idx: int, end_idx: int
) -> List[Tuple[int, int]]:
    """Split a TS type expression slice on top-level `|` and `&` into `(sub_start, sub_end)` spans."""
    spans: List[Tuple[int, int]] = []
    cur_start = start_idx
    depth_paren = depth_brack = depth_brace = depth_angle = 0
    i = start_idx
    while i < end_idx:
        c = cleaned_src[i]
        if c in ('"', "'", "`"):
            quote = c
            i += 1
            while i < end_idx:
                if cleaned_src[i] == "\\" and i + 1 < end_idx:
                    i += 2
                    continue
                if cleaned_src[i] == quote:
                    i += 1
                    break
                i += 1
            continue
        if c == "(":
            depth_paren += 1
        elif c == ")":
            depth_paren = max(0, depth_paren - 1)
        elif c == "[":
            depth_brack += 1
        elif c == "]":
            depth_brack = max(0, depth_brack - 1)
        elif c == "{":
            depth_brace += 1
        elif c == "}":
            depth_brace = max(0, depth_brace - 1)
        elif c == "<":
            depth_angle += 1
        elif c == ">" and not (i > 0 and cleaned_src[i - 1] == "="):
            depth_angle = max(0, depth_angle - 1)
        elif depth_paren == 0 and depth_brack == 0 and depth_brace == 0 and depth_angle == 0:
            if c in ("|", "&"):
                if i > cur_start:
                    spans.append((cur_start, i))
                cur_start = i + 1
        i += 1
    if end_idx > cur_start:
        spans.append((cur_start, end_idx))
    return spans


def _split_ts_top_level_commas(text: str) -> List[str]:
    """Split a TS clause (e.g. `extends A<K, V>, B`) on top-level commas."""
    parts: List[str] = []
    cur: List[str] = []
    depth_paren = depth_brack = depth_brace = depth_angle = 0
    i = 0
    n = len(text)
    while i < n:
        c = text[i]
        if c in ('"', "'", "`"):
            quote = c
            cur.append(c)
            i += 1
            while i < n:
                ch = text[i]
                cur.append(ch)
                if ch == "\\" and i + 1 < n:
                    i += 1
                    cur.append(text[i])
                elif ch == quote:
                    i += 1
                    break
                i += 1
            continue
        if c == "(":
            depth_paren += 1
        elif c == ")":
            depth_paren = max(0, depth_paren - 1)
        elif c == "[":
            depth_brack += 1
        elif c == "]":
            depth_brack = max(0, depth_brack - 1)
        elif c == "{":
            depth_brace += 1
        elif c == "}":
            depth_brace = max(0, depth_brace - 1)
        elif c == "<":
            depth_angle += 1
        elif c == ">" and not (i > 0 and text[i - 1] == "="):
            depth_angle = max(0, depth_angle - 1)
        elif (
            c == ","
            and depth_paren == 0
            and depth_brack == 0
            and depth_brace == 0
            and depth_angle == 0
        ):
            seg = "".join(cur).strip()
            if seg:
                parts.append(seg)
            cur = []
            i += 1
            continue
        cur.append(c)
        i += 1
    tail = "".join(cur).strip()
    if tail:
        parts.append(tail)
    return parts


def _find_ts_type_alias_rhs_end(cleaned_src: str, start_idx: int) -> int:
    """Find the end offset of a top-level `type X = <RHS>` expression."""
    n = len(cleaned_src)
    i = start_idx
    depth_paren = depth_brack = depth_brace = depth_angle = 0
    last_non_ws = "="
    while i < n:
        c = cleaned_src[i]
        if c in ('"', "'", "`"):
            quote = c
            i += 1
            while i < n:
                if cleaned_src[i] == "\\" and i + 1 < n:
                    i += 2
                    continue
                if cleaned_src[i] == quote:
                    i += 1
                    break
                i += 1
            last_non_ws = quote
            continue
        if c == "(":
            depth_paren += 1
            last_non_ws = c
        elif c == ")":
            depth_paren = max(0, depth_paren - 1)
            last_non_ws = c
        elif c == "[":
            depth_brack += 1
            last_non_ws = c
        elif c == "]":
            depth_brack = max(0, depth_brack - 1)
            last_non_ws = c
        elif c == "{":
            depth_brace += 1
            last_non_ws = c
        elif c == "}":
            depth_brace = max(0, depth_brace - 1)
            last_non_ws = c
        elif c == "<":
            depth_angle += 1
            last_non_ws = c
        elif c == ">" and not (i > 0 and cleaned_src[i - 1] == "="):
            depth_angle = max(0, depth_angle - 1)
            last_non_ws = c
        elif depth_paren == 0 and depth_brack == 0 and depth_brace == 0 and depth_angle == 0:
            if c == ";":
                return i
            if c == "\n":
                if last_non_ws in ("|", "&", "=", ":", "?", "<"):
                    i += 1
                    continue
                j = i + 1
                while j < n and cleaned_src[j] in (" ", "\t", "\r", "\n"):
                    j += 1
                if j < n and cleaned_src[j] in ("|", "&"):
                    i = j
                    continue
                return i
            if c not in (" ", "\t", "\r"):
                last_non_ws = c
        elif c not in (" ", "\t", "\r", "\n"):
            last_non_ws = c
        i += 1
    return n


def _is_ts_array_type(branch_txt: str) -> bool:
    """Return True if a trimmed TS type branch represents an array/tuple type rather than an object."""
    s = branch_txt.strip()
    if s.startswith("readonly "):
        s = s[len("readonly ") :].strip()
    if s.endswith("[]"):
        return True
    if re.match(r"^(?:Array|ReadonlyArray)\s*<", s):
        return True
    return False


def _resolve_ts_type_expr_members(
    cleaned_src: str,
    start_idx: int,
    end_idx: int,
    seen_types: Set[str],
) -> Optional[Dict[str, Tuple[int, Optional[Dict[str, int]]]]]:
    """Resolve a complete TS type expression into `{field: (line_no, nested_or_None)}`.

    Supports inline `{ ... }`, `null | { ... }`, `({ ... })`, top-level & nested
    intersections `A & B & { ... }`, utility wrappers (`Partial<T>`, `Required<T>`,
    `Readonly<T>`), and local `interface` / `type` references (with `extends` and
    generic arguments), while excluding arrays (`T[]`, `Array<T>`, `ReadonlyArray<T>`).
    """
    branches = _split_ts_top_level_union_intersection(cleaned_src, start_idx, end_idx)
    if not branches:
        return None

    combined: Dict[str, Tuple[int, Optional[Dict[str, int]]]] = {}
    found_object = False

    for b_start, b_end in branches:
        while True:
            while b_start < b_end and cleaned_src[b_start] in (" ", "\t", "\r", "\n"):
                b_start += 1
            while b_end > b_start and cleaned_src[b_end - 1] in (" ", "\t", "\r", "\n"):
                b_end -= 1
            if b_start < b_end and cleaned_src[b_start] == "(":
                p_close = find_balanced_span(cleaned_src, b_start, "(", ")")
                if p_close == b_end - 1:
                    b_start += 1
                    b_end -= 1
                    continue
            break

        if b_start >= b_end:
            continue

        branch_txt = cleaned_src[b_start:b_end]
        if branch_txt in ("null", "undefined", "never", "void"):
            continue

        # Explicitly exclude array types (`Sub[]`, `{ a: number }[]`, `Array<T>`, `ReadonlyArray<T>`)
        if _is_ts_array_type(branch_txt):
            continue

        # Re-split if unwrapping outer parentheses exposed top-level `|` or `&`
        inner_branches = _split_ts_top_level_union_intersection(cleaned_src, b_start, b_end)
        if len(inner_branches) > 1:
            sub = _resolve_ts_type_expr_members(cleaned_src, b_start, b_end, seen_types)
            if sub is not None:
                found_object = True
                combined.update(sub)
            continue

        # 1. Inline object literal `{ ... }` spanning the entire branch
        if cleaned_src[b_start] == "{":
            sub_close = find_balanced_span(cleaned_src, b_start, "{", "}")
            if sub_close == b_end - 1:
                sub_members = parse_ts_object_members(cleaned_src, b_start, sub_close, seen_types)
                found_object = True
                combined.update(sub_members)
                continue

        # 2. Utility wrappers `Partial<...>`, `Required<...>`, `Readonly<...>`
        wrap_m = re.match(r"(Partial|Required|Readonly)\s*<", branch_txt)
        if wrap_m:
            angle_start = b_start + wrap_m.end() - 1
            angle_after = _skip_ts_balanced_angles(cleaned_src, angle_start, b_end)
            if angle_after == b_end:
                sub = _resolve_ts_type_expr_members(
                    cleaned_src, angle_start + 1, angle_after - 1, seen_types
                )
                if sub is not None:
                    found_object = True
                    combined.update(sub)
                continue

        # 3. Direct reference to a local `interface` or `type` (optionally parameterized `Base<T>`)
        ref_m = re.match(r"([A-Z][A-Za-z0-9_]*)\s*(?:<|$)", branch_txt)
        if ref_m:
            ref_name = ref_m.group(1)
            # Ensure the entire branch is just `RefName` or `RefName<...>` (no trailing `[]` etc.)
            rest_start = b_start + len(ref_name)
            while rest_start < b_end and cleaned_src[rest_start] in (" ", "\t", "\r", "\n"):
                rest_start += 1
            valid_ref = False
            if rest_start == b_end:
                valid_ref = True
            elif cleaned_src[rest_start] == "<":
                after_ang = _skip_ts_balanced_angles(cleaned_src, rest_start, b_end)
                valid_ref = after_ang == b_end
            if (
                valid_ref
                and ref_name not in ("Array", "ReadonlyArray", "Record", "Map", "Set", "Promise")
                and ref_name not in seen_types
            ):
                resolved = resolve_ts_type_members(cleaned_src, ref_name, seen_types)
                if resolved is not None:
                    _rln, rmembers = resolved
                    found_object = True
                    combined.update(rmembers)

    return combined if found_object else None


def resolve_ts_type_members(
    cleaned_src: str,
    type_name: str,
    visited: Optional[Set[str]] = None,
) -> Optional[Tuple[int, Dict[str, Tuple[int, Optional[Dict[str, int]]]]]]:
    """Resolve an `interface` (recursively merging `extends` parents) or `type` alias
    (including top-level `A & { ... }` intersections) into `(decl_line, members_dict)`."""
    seen = set(visited) if visited else set()
    if type_name in seen:
        return None
    next_seen = seen | {type_name}
    n = len(cleaned_src)

    # 1. `interface <Name>[<...>][extends Base1, Base2] { ... }`
    for m in re.finditer(rf"\b(?:export\s+)?interface\s+{re.escape(type_name)}\b", cleaned_src):
        i = m.end()
        while i < n and cleaned_src[i] in (" ", "\t", "\r", "\n"):
            i += 1
        if i < n and cleaned_src[i] == "<":
            nxt = _skip_ts_balanced_angles(cleaned_src, i, n)
            if nxt == -1:
                continue
            i = nxt
        extends_start = i
        open_idx = -1
        while i < n:
            c = cleaned_src[i]
            if c in (" ", "\t", "\r", "\n"):
                i += 1
                continue
            if c == "<":
                nxt = _skip_ts_balanced_angles(cleaned_src, i, n)
                if nxt == -1:
                    break
                i = nxt
                continue
            if c == "{":
                open_idx = i
                break
            if c == ";":
                break
            i += 1
        if open_idx == -1:
            continue
        close_idx = find_balanced_span(cleaned_src, open_idx, "{", "}")
        if close_idx == -1:
            continue

        members: Dict[str, Tuple[int, Optional[Dict[str, int]]]] = {}
        header_tail = cleaned_src[extends_start:open_idx].strip()
        ext_m = re.match(r"^extends\b(.*)$", header_tail, re.S)
        if ext_m:
            for base_expr in _split_ts_top_level_commas(ext_m.group(1)):
                bm = re.match(r"^([A-Z][A-Za-z0-9_]*)", base_expr.strip())
                if bm:
                    base_name = bm.group(1)
                    parent = resolve_ts_type_members(cleaned_src, base_name, next_seen)
                    if parent is not None:
                        members.update(parent[1])

        own_members = parse_ts_object_members(cleaned_src, open_idx, close_idx, next_seen)
        members.update(own_members)
        return line_number_at(cleaned_src, m.start()), members

    # 2. `type <Name>[<...>] = <TypeExpr>` (supports `{ ... }`, `A & { ... }`, `Partial<A> & { ... }`, etc.)
    for m in re.finditer(rf"\b(?:export\s+)?type\s+{re.escape(type_name)}\b", cleaned_src):
        i = m.end()
        while i < n and cleaned_src[i] in (" ", "\t", "\r", "\n"):
            i += 1
        if i < n and cleaned_src[i] == "<":
            nxt = _skip_ts_balanced_angles(cleaned_src, i, n)
            if nxt == -1:
                continue
            i = nxt
        while i < n and cleaned_src[i] in (" ", "\t", "\r", "\n"):
            i += 1
        if i >= n or cleaned_src[i] != "=":
            continue
        rhs_start = i + 1
        rhs_end = _find_ts_type_alias_rhs_end(cleaned_src, rhs_start)
        resolved = _resolve_ts_type_expr_members(cleaned_src, rhs_start, rhs_end, next_seen)
        if resolved is not None:
            return line_number_at(cleaned_src, m.start()), resolved

    return None


def _extract_ts_nested_fields_from_type_expr(
    cleaned_src: str,
    start_idx: int,
    end_idx: int,
    seen_ifaces: Set[str],
) -> Optional[Dict[str, int]]:
    """Extract nested object fields from a complete TS member type expression."""
    resolved = _resolve_ts_type_expr_members(cleaned_src, start_idx, end_idx, seen_ifaces)
    if resolved is None:
        return None
    return {k: ln for k, (ln, _child) in resolved.items()}


def parse_ts_object_members(
    cleaned_src: str,
    open_brace_idx: int,
    close_brace_idx: int,
    visited: Optional[Set[str]] = None,
) -> Dict[str, Tuple[int, Optional[Dict[str, int]]]]:
    """Parse direct members of a TS `{ ... }` interface/object block.

    Returns `{field_name: (line_no, nested_fields_or_None)}`.
    """
    seen_ifaces = set(visited) if visited else set()
    members: Dict[str, Tuple[int, Optional[Dict[str, int]]]] = {}
    i = open_brace_idx + 1
    prop_re = re.compile(
        r"(?:readonly\s+)?(?:([A-Za-z_$][A-Za-z0-9_$]*)|'([^']+)'|\"([^\"]+)\")\s*\??\s*:"
    )

    while i < close_brace_idx:
        # Skip whitespace and separators
        while i < close_brace_idx and cleaned_src[i] in (" ", "\t", "\r", "\n", ";", ","):
            i += 1
        if i >= close_brace_idx:
            break

        pm = prop_re.match(cleaned_src, i)
        if not pm:
            # Skip unrecognized token line to stay resilient
            nl = cleaned_src.find("\n", i, close_brace_idx)
            i = close_brace_idx if nl == -1 else nl + 1
            continue

        fname = pm.group(1) or pm.group(2) or pm.group(3)
        fln = line_number_at(cleaned_src, pm.start())
        i = pm.end()
        while i < close_brace_idx and cleaned_src[i] in (" ", "\t", "\r", "\n"):
            i += 1

        # Phase 1: Collect the full member type expression span `[type_start, type_end)`
        # handling both leading and trailing `|`/`&` multiline continuations.
        type_start = i
        type_end = close_brace_idx
        depth_paren = depth_brack = depth_brace = depth_angle = 0
        last_non_ws = ""
        while i < close_brace_idx:
            c = cleaned_src[i]
            if c in ('"', "'", "`"):
                quote = c
                i += 1
                while i < close_brace_idx:
                    if cleaned_src[i] == "\\" and i + 1 < close_brace_idx:
                        i += 2
                        continue
                    if cleaned_src[i] == quote:
                        i += 1
                        break
                    i += 1
                last_non_ws = quote
                continue
            if c == "(":
                depth_paren += 1
                last_non_ws = c
            elif c == ")":
                depth_paren = max(0, depth_paren - 1)
                last_non_ws = c
            elif c == "[":
                depth_brack += 1
                last_non_ws = c
            elif c == "]":
                depth_brack = max(0, depth_brack - 1)
                last_non_ws = c
            elif c == "{":
                depth_brace += 1
                last_non_ws = c
            elif c == "}":
                depth_brace = max(0, depth_brace - 1)
                last_non_ws = c
            elif c == "<":
                depth_angle += 1
                last_non_ws = c
            elif c == ">" and not (i > 0 and cleaned_src[i - 1] == "="):
                depth_angle = max(0, depth_angle - 1)
                last_non_ws = c
            elif depth_paren == 0 and depth_brack == 0 and depth_brace == 0 and depth_angle == 0:
                if c in (";", ","):
                    type_end = i
                    i += 1
                    break
                if c == "\n":
                    if last_non_ws in ("|", "&", "=", ":", "?", "<"):
                        i += 1
                        continue
                    j = i + 1
                    while j < close_brace_idx and cleaned_src[j] in (" ", "\t", "\r", "\n"):
                        j += 1
                    if j < close_brace_idx and cleaned_src[j] in ("|", "&"):
                        i = j
                        continue
                    type_end = i
                    i += 1
                    break
                if c not in (" ", "\t", "\r"):
                    last_non_ws = c
            elif c not in (" ", "\t", "\r", "\n"):
                last_non_ws = c
            i += 1

        # Phase 2: Resolve nested object fields from the complete type expression
        nested = _extract_ts_nested_fields_from_type_expr(
            cleaned_src, type_start, type_end, seen_ifaces
        )
        members[fname] = (fln, nested)

    return members


def _parse_numeric_literal(raw: str) -> float:
    return float(raw.replace("_", "").strip())


def extract_rust_numeric_bounds(body: str) -> Dict[str, Tuple[float, float]]:
    """Extract `{field_name: (min_val, max_val)}` from Rust `.clamp(lo, hi)` and `(lo..=hi).contains(...)`."""
    bounds: Dict[str, Tuple[float, float]] = {}

    # 1. Direct `.field.clamp(lo, hi)`
    for m in re.finditer(
        r"\.([a-z0-9_]+)\s*\.clamp\s*\(\s*([0-9_]+(?:\.[0-9_]+)?)\s*,\s*([0-9_]+(?:\.[0-9_]+)?)\s*\)",
        body,
    ):
        bounds[m.group(1)] = (_parse_numeric_literal(m.group(2)), _parse_numeric_literal(m.group(3)))

    # 2. Closure helper `let clamp_weight = |w: f64| ... w.clamp(lo, hi)` applied to `clamp_weight(...field)`
    cw_m = re.search(
        r"let\s+clamp_weight\s*=.*?\.clamp\s*\(\s*([0-9_]+(?:\.[0-9_]+)?)\s*,\s*([0-9_]+(?:\.[0-9_]+)?)\s*\)",
        body,
        re.S,
    )
    if cw_m:
        lo, hi = _parse_numeric_literal(cw_m.group(1)), _parse_numeric_literal(cw_m.group(2))
        for m in re.finditer(r"\bclamp_weight\s*\([^)]*\.([a-z0-9_]+)\s*\)", body):
            bounds[m.group(1)] = (lo, hi)

    # 3. Direct `(lo..=hi).contains(&...field)`
    for m in re.finditer(
        r"\(\s*([0-9_]+(?:\.[0-9_]+)?)\s*\.\.=\s*([0-9_]+(?:\.[0-9_]+)?)\s*\)\s*\.contains\s*\(\s*&[^)]*\.([a-z0-9_]+)\s*\)",
        body,
    ):
        bounds[m.group(3)] = (_parse_numeric_literal(m.group(1)), _parse_numeric_literal(m.group(2)))

    # 4. Loop over weight tuples `for (name, val) in [ ("weight_...", sc.weight_...), ... ] { ... (lo..=hi).contains(&val) ... }`
    for loop_m in re.finditer(
        r"for\s*\(\s*[a-z_][a-z0-9_]*\s*,\s*([a-z_][a-z0-9_]*)\s*\)\s*in\s*\[(.*?)\]\s*\{",
        body,
        re.S,
    ):
        val_var = loop_m.group(1)
        arr_txt = loop_m.group(2)
        b_open = loop_m.end() - 1
        b_close = find_rust_balanced_span(body, b_open, "{", "}")
        if b_close == -1:
            continue
        loop_body = body[b_open + 1 : b_close]
        rm = re.search(
            rf"\(\s*([0-9_]+(?:\.[0-9_]+)?)\s*\.\.=\s*([0-9_]+(?:\.[0-9_]+)?)\s*\)\s*\.contains\s*\(\s*&{re.escape(val_var)}\s*\)",
            loop_body,
        )
        if rm:
            lo, hi = _parse_numeric_literal(rm.group(1)), _parse_numeric_literal(rm.group(2))
            for fm in re.finditer(r"\.([a-z0-9_]+)\b", arr_txt):
                bounds[fm.group(1)] = (lo, hi)

    return bounds


def extract_fe_settings_bounds(
    page_src: str,
    page_rel: str = "frontend/src/pages/AdminSettingsLogsPage.tsx",
) -> Tuple[List[Tuple[str, float, float, int, str]], List[str]]:
    """Extract numeric bounds `(field_name, min_val, max_val, line_no, source_desc)` and
    non-silent completeness errors from AdminSettingsLogsPage.tsx."""
    cleaned = strip_ts_comments_keep_newlines(page_src)
    found: List[Tuple[str, float, float, int, str]] = []
    fe_errors: List[str] = []

    seen_pbi_vars: Set[str] = set()
    seen_cd_keys: Set[str] = set()
    seen_input_vars: Set[str] = set()

    # Detect which settings state variables are actually referenced/declared in this page
    present_state_vars: Set[str] = set()
    for state_var in set(C5_FE_INPUT_BOUND_MAP) | set(C5_FE_PARSE_BOUNDED_INT_MAP) | set(C5_FE_COOLDOWN_STATE_MAP):
        if re.search(rf"\b{re.escape(state_var)}\b", cleaned):
            present_state_vars.add(state_var)

    # 1. `parseBoundedInt(varName, min, max)` calls
    for m in re.finditer(
        r"\bparseBoundedInt\s*\(\s*([A-Za-z_][A-Za-z0-9_]*)\s*,\s*([0-9_]+(?:\.[0-9_]+)?)\s*,\s*([0-9_]+(?:\.[0-9_]+)?)\s*\)",
        cleaned,
    ):
        var_name = m.group(1)
        field_name = C5_FE_PARSE_BOUNDED_INT_MAP.get(var_name)
        if field_name:
            seen_pbi_vars.add(var_name)
            found.append(
                (
                    field_name,
                    _parse_numeric_literal(m.group(2)),
                    _parse_numeric_literal(m.group(3)),
                    line_number_at(cleaned, m.start()),
                    f"parseBoundedInt({var_name})",
                )
            )

    # 2. `cooldownFields` entries `{ key: '...', ..., min: ..., max: ... }` (fail if min/max omitted)
    cd_m = re.search(r"\bconst\s+cooldownFields\s*=\s*\[", cleaned)
    if cd_m:
        arr_open = cd_m.end() - 1
        arr_close = find_balanced_span(cleaned, arr_open, "[", "]")
        if arr_close != -1:
            arr_body = cleaned[arr_open + 1 : arr_close]
            arr_base = arr_open + 1
            pos = 0
            while pos < len(arr_body):
                obj_start = arr_body.find("{", pos)
                if obj_start == -1:
                    break
                obj_end = find_balanced_span(arr_body, obj_start, "{", "}")
                if obj_end == -1:
                    break
                entry_txt = arr_body[obj_start : obj_end + 1]
                entry_ln = line_number_at(cleaned, arr_base + obj_start)
                key_m = re.search(r"\bkey\s*:\s*['\"]([a-z0-9_]+)['\"]", entry_txt)
                if key_m:
                    ekey = key_m.group(1)
                    seen_cd_keys.add(ekey)
                    min_m = re.search(r"\bmin\s*:\s*([0-9_]+(?:\.[0-9_]+)?)", entry_txt)
                    max_m = re.search(r"\bmax\s*:\s*([0-9_]+(?:\.[0-9_]+)?)", entry_txt)
                    if not (min_m and max_m):
                        fe_errors.append(
                            f"C5 {page_rel}:{entry_ln} cooldownFields[{ekey}] is missing min or max bound"
                        )
                    else:
                        found.append(
                            (
                                ekey,
                                _parse_numeric_literal(min_m.group(1)),
                                _parse_numeric_literal(max_m.group(1)),
                                entry_ln,
                                f"cooldownFields[{ekey}]",
                            )
                        )
                pos = obj_end + 1

    # 3. `<input ... value={stateVar} ... />` — any input mapped in C5_FE_INPUT_BOUND_MAP MUST declare min & max
    for ln, tag in iter_jsx_input_tags(page_src):
        val_m = re.search(r"\bvalue=\{\s*([A-Za-z_][A-Za-z0-9_]*)\s*\}", tag)
        if not val_m:
            continue
        state_var = val_m.group(1)
        field_name = C5_FE_INPUT_BOUND_MAP.get(state_var)
        if not field_name:
            continue
        seen_input_vars.add(state_var)
        min_m = re.search(r"""\bmin=(?:["']([0-9_.]+)["']|\{\s*([0-9_.]+)\s*\})""", tag)
        max_m = re.search(r"""\bmax=(?:["']([0-9_.]+)["']|\{\s*([0-9_.]+)\s*\})""", tag)
        if not (min_m and max_m):
            fe_errors.append(
                f"C5 {page_rel}:{ln} <input value={{{state_var}}}> for '{field_name}' is missing min or max attribute"
            )
            continue
        lo = _parse_numeric_literal(min_m.group(1) or min_m.group(2))
        hi = _parse_numeric_literal(max_m.group(1) or max_m.group(2))
        found.append((field_name, lo, hi, ln, f"<input value={{{state_var}}}>"))

    # 4. Completeness guards: every declared/referenced settings state var must not be silently dropped
    for state_var, field_name in sorted(C5_FE_PARSE_BOUNDED_INT_MAP.items()):
        if state_var in present_state_vars and state_var not in seen_pbi_vars:
            fe_errors.append(
                f"C5 {page_rel}:1 state '{state_var}' is present but missing parseBoundedInt({state_var}, min, max) for '{field_name}'"
            )
    for state_var, field_name in sorted(C5_FE_COOLDOWN_STATE_MAP.items()):
        if state_var in present_state_vars and field_name not in seen_cd_keys:
            fe_errors.append(
                f"C5 {page_rel}:1 cooldown state '{state_var}' is present but missing from cooldownFields for '{field_name}'"
            )
    for state_var, field_name in sorted(C5_FE_INPUT_BOUND_MAP.items()):
        if state_var in present_state_vars and state_var not in seen_input_vars:
            fe_errors.append(
                f"C5 {page_rel}:1 state '{state_var}' is present but missing bounded <input value={{{state_var}}}> for '{field_name}'"
            )

    return found, fe_errors


def check_c5_runtime_settings_and_log_level() -> List[str]:
    errors: List[str] = []
    cfg_rel = "backend/crates/apicloud-core/src/config.rs"
    cfg_cleaned = strip_rust_cfg_test((ROOT / cfg_rel).read_text(encoding="utf-8"))

    admin_rel = "backend/crates/apicloud-server/src/routes/admin_routes.rs"
    admin_cleaned = strip_rust_cfg_test((ROOT / admin_rel).read_text(encoding="utf-8"))

    try:
        sanitize_body, sanitize_ln = extract_rust_fn_body(cfg_cleaned, "sanitize_clamped")
        validate_body, validate_ln = extract_rust_fn_body(admin_cleaned, "validate_runtime_settings")
        validate_sched_body, _ = extract_rust_fn_body(admin_cleaned, "validate_scheduler_settings")
    except ValueError as exc:
        return [f"C5 {exc}"]

    # Remove trailing `s.sanitize_clamped();` so validate_runtime_settings check is non-vacuous
    validate_explicit = re.sub(r"\bs\.sanitize_clamped\s*\(\s*\)\s*;?", "", validate_body)
    validate_combined = validate_explicit + "\n" + validate_sched_body

    local_structs = set(re.findall(r"\bpub\s+struct\s+([A-Z][A-Za-z0-9_]*)\s*\{", cfg_cleaned))
    top_fields = parse_rust_struct_fields(cfg_cleaned, "RuntimeSettings")

    numeric_rust_types = {"u8", "u16", "u32", "u64", "usize", "i8", "i16", "i32", "i64", "isize", "f32", "f64"}
    fields_to_check: List[Tuple[str, str, int]] = []
    numeric_fields_to_bound: List[Tuple[str, str, int]] = []
    backend_nested_fields: Dict[str, Tuple[str, int, List[Tuple[str, str, int]]]] = {}
    backend_top_map: Dict[str, Tuple[str, int]] = {}
    for fname, ftype, fln in top_fields:
        backend_top_map[fname] = (ftype, fln)
        if ftype in local_structs and ftype != "RuntimeSettings":
            sub_fields = parse_rust_struct_fields(cfg_cleaned, ftype)
            backend_nested_fields[fname] = (ftype, fln, sub_fields)
            for sub_name, sub_type, sub_ln in sub_fields:
                if sub_type != "bool":
                    fields_to_check.append((f"{ftype}.{sub_name}", sub_name, sub_ln))
                if sub_type in numeric_rust_types:
                    numeric_fields_to_bound.append((f"{ftype}.{sub_name}", sub_name, sub_ln))
        elif ftype != "bool":
            fields_to_check.append((f"RuntimeSettings.{fname}", fname, fln))
            if ftype in numeric_rust_types:
                numeric_fields_to_bound.append((f"RuntimeSettings.{fname}", fname, fln))

    for qual_name, short_name, fln in fields_to_check:
        pat = re.compile(rf"\.{re.escape(short_name)}\b")
        if not pat.search(sanitize_body):
            errors.append(
                f"C5 {cfg_rel}:{fln} non-bool field '{qual_name}' is not handled in sanitize_clamped()"
            )
        if not pat.search(validate_combined):
            errors.append(
                f"C5 {cfg_rel}:{fln} non-bool field '{qual_name}' is not explicitly validated/clamped in "
                f"{admin_rel} validate_runtime_settings()/validate_scheduler_settings()"
            )

    # C5+: Three-way numeric [min, max] bounds alignment:
    # config.rs::sanitize_clamped <-> admin_routes.rs::validate_runtime_settings <-> AdminSettingsLogsPage.tsx
    san_bounds = extract_rust_numeric_bounds(sanitize_body)
    val_bounds = extract_rust_numeric_bounds(validate_combined)

    for qual_name, short_name, fln in numeric_fields_to_bound:
        sb = san_bounds.get(short_name)
        vb = val_bounds.get(short_name)
        if sb is None:
            errors.append(
                f"C5 {cfg_rel}:{fln} numeric field '{qual_name}' has no extractable [min, max] clamp in sanitize_clamped()"
            )
        if vb is None:
            errors.append(
                f"C5 {admin_rel}:{validate_ln} numeric field '{qual_name}' has no extractable [min, max] bound in validate_runtime_settings()"
            )
        if sb is not None and vb is not None and sb != vb:
            errors.append(
                f"C5 {cfg_rel}:{sanitize_ln} sanitize_clamped() bound for '{short_name}' {sb} != "
                f"{admin_rel}:{validate_ln} validate_runtime_settings() bound {vb}"
            )

    # Also catch any extra/drifted bounds extracted in sanitize_clamped vs validate_runtime_settings
    for field_name in sorted(set(san_bounds) | set(val_bounds)):
        sb = san_bounds.get(field_name)
        vb = val_bounds.get(field_name)
        if sb is not None and vb is not None and sb != vb:
            msg = (
                f"C5 {cfg_rel}:{sanitize_ln} sanitize_clamped() bound for '{field_name}' {sb} != "
                f"{admin_rel}:{validate_ln} validate_runtime_settings() bound {vb}"
            )
            if msg not in errors:
                errors.append(msg)

    # Bidirectional RuntimeSettings (config.rs) <-> RuntimeSettingsResponse (frontend/src/types.ts)
    # Uses upgraded resolve_ts_type_members() supporting `interface extends` and `type = A & { ... }`.
    types_rel = "frontend/src/types.ts"
    types_cleaned = strip_ts_comments_keep_newlines((ROOT / types_rel).read_text(encoding="utf-8"))
    ts_resolved = resolve_ts_type_members(types_cleaned, "RuntimeSettingsResponse")
    if ts_resolved is None:
        errors.append(f"C5 {types_rel}:1 could not locate interface/type RuntimeSettingsResponse")
    else:
        ts_iface_ln, ts_members = ts_resolved

        # Forward: every backend RuntimeSettings top-level & nested field (including bool) must exist in TS
        for fname, (ftype, fln) in backend_top_map.items():
            if fname not in ts_members:
                errors.append(
                    f"C5 {types_rel}:{ts_iface_ln} RuntimeSettingsResponse is missing backend "
                    f"RuntimeSettings field '{fname}' ({cfg_rel}:{fln})"
                )
                continue
            ts_field_ln, ts_nested = ts_members[fname]
            if fname in backend_nested_fields:
                sub_struct, _parent_ln, sub_fields = backend_nested_fields[fname]
                if ts_nested is None:
                    errors.append(
                        f"C5 {types_rel}:{ts_field_ln} RuntimeSettingsResponse.{fname} must declare nested "
                        f"object fields matching {cfg_rel} {sub_struct}"
                    )
                    continue
                backend_sub_names: Set[str] = set()
                for sub_name, _sub_type, sub_ln in sub_fields:
                    backend_sub_names.add(sub_name)
                    if sub_name not in ts_nested:
                        errors.append(
                            f"C5 {types_rel}:{ts_field_ln} RuntimeSettingsResponse.{fname} is missing backend "
                            f"{sub_struct} field '{sub_name}' ({cfg_rel}:{sub_ln})"
                        )
                # Reverse for nested fields: catch typos / removed backend fields
                for ts_sub_name, ts_sub_ln in sorted(ts_nested.items()):
                    if ts_sub_name not in backend_sub_names:
                        errors.append(
                            f"C5 {types_rel}:{ts_sub_ln} RuntimeSettingsResponse.{fname} declares unknown "
                            f"field '{ts_sub_name}' not present in {cfg_rel} {sub_struct}"
                        )
            elif ts_nested is not None:
                errors.append(
                    f"C5 {types_rel}:{ts_field_ln} RuntimeSettingsResponse.{fname} declares a nested object, "
                    f"but {cfg_rel}:{fln} RuntimeSettings.{fname} has non-struct type '{ftype}'"
                )

        # Reverse for top-level fields: catch typos / removed backend fields
        for ts_name, (ts_field_ln, _ts_nested) in sorted(ts_members.items()):
            if ts_name not in backend_top_map:
                errors.append(
                    f"C5 {types_rel}:{ts_field_ln} RuntimeSettingsResponse declares unknown top-level "
                    f"field '{ts_name}' not present in {cfg_rel} RuntimeSettings"
                )

    page_rel = "frontend/src/pages/AdminSettingsLogsPage.tsx"
    page_src = (ROOT / page_rel).read_text(encoding="utf-8")

    # C5+: Frontend AdminSettingsLogsPage.tsx numeric bounds must match backend bounds
    fe_bounds, fe_bound_errors = extract_fe_settings_bounds(page_src, page_rel)
    errors.extend(fe_bound_errors)
    if not fe_bounds:
        errors.append(f"C5 {page_rel}:1 extracted zero numeric settings bounds from AdminSettingsLogsPage.tsx")
    for field_name, fe_lo, fe_hi, fe_ln, src_desc in fe_bounds:
        be_bound = san_bounds.get(field_name) or val_bounds.get(field_name)
        if be_bound is None:
            errors.append(
                f"C5 {page_rel}:{fe_ln} {src_desc} references unknown backend settings bound '{field_name}'"
            )
        elif (fe_lo, fe_hi) != be_bound:
            errors.append(
                f"C5 {page_rel}:{fe_ln} {src_desc} bound for '{field_name}' {(fe_lo, fe_hi)} != "
                f"backend bound {be_bound} ({cfg_rel}:{sanitize_ln})"
            )

    # C5+: Default curated_monitor_models exact item-for-item alignment
    be_curated_m = re.search(r"\bcurated_monitor_models\s*:\s*vec!\s*\[(.*?)\]", cfg_cleaned, re.S)
    fe_curated_m = re.search(
        r"\bconst\s+DEFAULT_CURATED_MONITOR_MODELS\s*=\s*\[(.*?)\]",
        strip_ts_comments_keep_newlines(page_src),
        re.S,
    )
    if not be_curated_m:
        errors.append(f"C5 {cfg_rel}:1 could not parse default curated_monitor_models vec![]")
    elif not fe_curated_m:
        errors.append(f"C5 {page_rel}:1 could not parse DEFAULT_CURATED_MONITOR_MODELS array")
    else:
        be_models = re.findall(r'"([^"]+)"', be_curated_m.group(1))
        fe_models = re.findall(r"""['"]([^'"]+)['"]""", fe_curated_m.group(1))
        be_ln = line_number_at(cfg_cleaned, be_curated_m.start())
        fe_ln = line_number_at(page_src, fe_curated_m.start())
        if not be_models or be_models != fe_models:
            errors.append(
                f"C5 {page_rel}:{fe_ln} DEFAULT_CURATED_MONITOR_MODELS {fe_models} != "
                f"{cfg_rel}:{be_ln} RuntimeSettings::default().curated_monitor_models {be_models}"
            )

    # log_level enum alignment between config.rs and AdminSettingsLogsPage.tsx
    lvl_m = re.search(
        r'matches!\s*\(\s*lvl\.as_str\(\)\s*,\s*([^)]+)\)',
        sanitize_body,
    )
    if not lvl_m:
        errors.append(f"C5 {cfg_rel}:1 could not parse log_level matches! allowlist in sanitize_clamped()")
        return errors
    backend_levels = re.findall(r'"([a-z]+)"', lvl_m.group(1))

    sel_m = re.search(r"<select[^>]*value=\{logLevel\}[^>]*>(.*?)</select>", page_src, re.S)
    if not sel_m:
        errors.append(f"C5 {page_rel}:1 could not locate <select value={{logLevel}}> block")
        return errors
    sel_ln = line_number_at(page_src, sel_m.start())
    ui_levels = set(re.findall(r'<option\s+value="([a-z]+)"', sel_m.group(1)))

    for lvl in backend_levels:
        if lvl not in ui_levels:
            errors.append(
                f"C5 {page_rel}:{sel_ln} logLevel <select> is missing backend log_level option '{lvl}'"
            )

    # C5++: Default initial state alignment in AdminSettingsLogsPage.tsx vs config.rs Default
    default_pairs = [
        ("canonicalClientVersion", "canonical_client_version"),
        ("firstOutputTimeout", "first_output_timeout_seconds"),
        ("highReasoningFirstOutputTimeout", "high_reasoning_first_output_timeout_seconds"),
        ("wsIngressMultiplier", "ws_ingress_max_conns_multiplier"),
    ]
    cfg_prod = strip_rust_cfg_test((ROOT / cfg_rel).read_text(encoding="utf-8"))
    page_clean = strip_ts_comments_keep_newlines(page_src)
    for ts_state, rs_field in default_pairs:
        ts_m = re.search(
            rf"\bset{ts_state[0].upper()}{ts_state[1:]}\s*\(\s*['\"]([^'\"]+)['\"]\s*\)|\bconst\s*\[\s*{ts_state}\s*,\s*[^\]]+\]\s*=\s*useState\(\s*['\"]([^'\"]+)['\"]\s*\)",
            page_clean,
        )
        rs_m = re.search(rf"\b{rs_field}\s*:\s*(?:\"([^\"]+)\"|(\d+))", cfg_prod)
        if not ts_m:
            errors.append(
                f"C5++ {page_rel}:1 could not find initial state default for '{ts_state}'"
            )
            continue
        if not rs_m:
            errors.append(
                f"C5++ {cfg_rel}:1 could not find Default value for '{rs_field}'"
            )
            continue
        ts_val = ts_m.group(1) or ts_m.group(2)
        rs_val = rs_m.group(1) or rs_m.group(2)
        if ts_val != rs_val:
            errors.append(
                f"C5++ {page_rel}:1 initial state '{ts_state}'='{ts_val}' drifts from {cfg_rel} default '{rs_field}'='{rs_val}'"
            )

    return errors


# ---------------------------------------------------------------------------
# C6: Frontend dist security & optional pre-compression check
# ---------------------------------------------------------------------------

class _DistHtmlInspector(HTMLParser):
    def __init__(self) -> None:
        super().__init__(convert_charrefs=True)
        self.inline_scripts: List[int] = []
        self.inline_handlers: List[Tuple[int, str, str]] = []
        self.external_refs: List[Tuple[int, str, str]] = []
        self.asset_refs: List[Tuple[int, str, str]] = []

    def handle_starttag(self, tag: str, attrs: List[Tuple[str, Optional[str]]]) -> None:
        tag_l = tag.lower()
        line_no, _ = self.getpos()
        attr_map: Dict[str, str] = {}
        for k, v in attrs:
            kl = k.lower()
            val = v or ""
            attr_map[kl] = val
            if re.match(r"^on[a-z]+$", kl):
                self.inline_handlers.append((line_no, tag_l, kl))

        if tag_l == "script":
            src = attr_map.get("src")
            if src is None or not src.strip():
                self.inline_scripts.append(line_no)
            else:
                if re.match(r"^https?://", src, re.I):
                    self.external_refs.append((line_no, "script src", src))
                else:
                    self.asset_refs.append((line_no, "script src", src))
        elif tag_l == "link":
            rel_tokens = {tok.lower() for tok in attr_map.get("rel", "").split()}
            href = attr_map.get("href", "")
            if rel_tokens & {"stylesheet", "modulepreload"} and href:
                if re.match(r"^https?://", href, re.I):
                    self.external_refs.append((line_no, f"link rel={attr_map.get('rel','')}", href))
                else:
                    self.asset_refs.append((line_no, f"link rel={attr_map.get('rel','')}", href))


def check_c6_frontend_dist(dist_dir: Path, require_precompressed: bool) -> List[str]:
    errors: List[str] = []
    index_path = dist_dir / "index.html"
    if not index_path.is_file() or index_path.stat().st_size == 0:
        return [f"C6 {rel_path(index_path)}:1 missing or empty index.html"]

    html_txt = index_path.read_text(encoding="utf-8")
    inspector = _DistHtmlInspector()
    inspector.feed(html_txt)
    idx_rel = rel_path(index_path)

    for ln in inspector.inline_scripts:
        errors.append(f"C6 {idx_rel}:{ln} forbidden inline <script> without src attribute")

    for ln, tag, attr in inspector.inline_handlers:
        errors.append(f"C6 {idx_rel}:{ln} forbidden inline event handler '{attr}' on <{tag}>")

    for ln, kind, url in inspector.external_refs:
        errors.append(f"C6 {idx_rel}:{ln} forbidden external {kind} URL '{url}'")

    hashed_asset_re = re.compile(r"^/assets/[^/]+-[A-Za-z0-9_-]{8,}\.(?:js|css)$")
    for ln, kind, ref in inspector.asset_refs:
        if not hashed_asset_re.match(ref):
            errors.append(
                f"C6 {idx_rel}:{ln} {kind} '{ref}' must point to /assets/*-<8+hash>.(js|css)"
            )

    dup_theme = dist_dir / "theme-init.js"
    if dup_theme.exists():
        errors.append(f"C6 {rel_path(dup_theme)}:1 unhashed duplicate theme-init.js must not exist in dist")

    if require_precompressed:
        target_exts = {".js", ".css", ".html", ".svg", ".json"}
        for fpath in sorted(dist_dir.rglob("*")):
            if not fpath.is_file():
                continue
            if fpath.suffix.lower() not in target_exts:
                continue
            for sidecar_ext in (".gz", ".br"):
                sidecar = Path(str(fpath) + sidecar_ext)
                if not sidecar.is_file() or sidecar.stat().st_size == 0:
                    errors.append(
                        f"C6 {rel_path(fpath)}:1 missing or empty pre-compressed sidecar {sidecar.name}"
                    )

    return errors


# ---------------------------------------------------------------------------
# C7: Text maxLength & 5 core control-plane DTOs bidirectional contract
# ---------------------------------------------------------------------------

def _extract_backend_validate_text_fields(
    admin_cleaned: str,
) -> List[Tuple[str, int, str, int]]:
    """Extract `(field_name, max_chars, err_code, line_no)` from `validate_text_field(...)` calls."""
    out: List[Tuple[str, int, str, int]] = []
    for m in re.finditer(r"\bvalidate_text_field\s*\(", admin_cleaned):
        prefix = admin_cleaned[max(0, m.start() - 16) : m.start()]
        if re.search(r"\bfn\s+$", prefix):
            continue
        open_idx = m.end() - 1
        close_idx = find_rust_balanced_span(admin_cleaned, open_idx, "(", ")")
        if close_idx == -1:
            continue
        args = split_rust_top_level_args(admin_cleaned[open_idx + 1 : close_idx])
        if len(args) != 5:
            continue
        fm = re.fullmatch(r'"([^"]+)"', args[0].strip())
        mm = re.fullmatch(r"([0-9_]+)", args[3].strip())
        cm = re.fullmatch(r'"([A-Z][A-Z0-9_]+)"', args[4].strip())
        if fm and mm and cm:
            out.append(
                (
                    fm.group(1),
                    int(mm.group(1).replace("_", "")),
                    cm.group(1),
                    line_number_at(admin_cleaned, m.start()),
                )
            )
    return out


def check_c7_text_limits_and_core_dtos() -> List[str]:
    errors: List[str] = []

    # Part 1: Text maxLength alignment (backend validate_text_field <-> frontend <input maxLength={N}>)
    admin_rel = "backend/crates/apicloud-server/src/routes/admin_routes.rs"
    admin_cleaned = strip_rust_cfg_test((ROOT / admin_rel).read_text(encoding="utf-8"))
    vtf_calls = _extract_backend_validate_text_fields(admin_cleaned)

    fe_input_cache: Dict[str, List[Tuple[int, str]]] = {}

    for label, err_code, field_name, fe_targets in C7_TEXT_MAX_LENGTH_CONTRACTS:
        matches = [
            (max_c, ln)
            for fname, max_c, code, ln in vtf_calls
            if code == err_code and fname == field_name
        ]
        if not matches:
            errors.append(
                f"C7 {admin_rel}:1 missing validate_text_field(\"{field_name}\", ..., \"{err_code}\") for {label}"
            )
            continue
        distinct_max = sorted({mc for mc, _ln in matches})
        if len(distinct_max) > 1:
            errors.append(
                f"C7 {admin_rel}:{matches[0][1]} inconsistent backend max_chars {distinct_max} "
                f"for {label} ({err_code})"
            )
            continue
        be_max, be_ln = matches[0]

        for fe_rel, state_var in fe_targets:
            fe_path = ROOT / fe_rel
            if fe_rel not in fe_input_cache:
                fe_input_cache[fe_rel] = iter_jsx_input_tags(fe_path.read_text(encoding="utf-8"))
            val_pat = re.compile(rf"\bvalue=\{{\s*{re.escape(state_var)}\s*\}}")
            matched_inputs = [
                (ln, tag) for ln, tag in fe_input_cache[fe_rel] if val_pat.search(tag)
            ]
            if not matched_inputs:
                errors.append(
                    f"C7 {fe_rel}:1 could not find <input value={{{state_var}}}> for {label}"
                )
                continue
            for ln, tag in matched_inputs:
                ml_m = re.search(r"""\bmaxLength=(?:\{\s*(\d+)\s*\}|["'](\d+)["'])""", tag)
                if not ml_m:
                    errors.append(
                        f"C7 {fe_rel}:{ln} {label} <input value={{{state_var}}}> is missing maxLength={{{be_max}}} "
                        f"(backend {admin_rel}:{be_ln})"
                    )
                else:
                    fe_max = int(ml_m.group(1) or ml_m.group(2))
                    if fe_max != be_max:
                        errors.append(
                            f"C7 {fe_rel}:{ln} {label} <input value={{{state_var}}}> has maxLength={fe_max}, "
                            f"expected {be_max} (backend {admin_rel}:{be_ln})"
                        )

    # Part 2: 5 core control-plane DTOs bidirectional field alignment
    types_rel = "frontend/src/types.ts"
    types_cleaned = strip_ts_comments_keep_newlines((ROOT / types_rel).read_text(encoding="utf-8"))
    rust_file_cache: Dict[str, str] = {admin_rel: admin_cleaned}

    for ts_iface, be_sources, be_only_allow, ts_only_allow in C7_CORE_DTO_CONTRACTS:
        resolved = resolve_ts_type_members(types_cleaned, ts_iface)
        if resolved is None:
            errors.append(f"C7 {types_rel}:1 could not locate interface/type {ts_iface}")
            continue
        ts_ln, ts_members = resolved
        ts_keys = set(ts_members.keys())

        be_keys: Set[str] = set()
        for be_rel, fn_name, marker_keys in be_sources:
            if be_rel not in rust_file_cache:
                rust_file_cache[be_rel] = strip_rust_cfg_test(
                    (ROOT / be_rel).read_text(encoding="utf-8")
                )
            cleaned_rs = rust_file_cache[be_rel]
            try:
                fn_body, fn_ln = extract_rust_fn_body(cleaned_rs, fn_name)
            except ValueError as exc:
                errors.append(f"C7 {be_rel}:1 {exc}")
                continue

            matched_blocks = [
                (off, keys)
                for off, keys in extract_rust_json_macro_top_keys_list(fn_body)
                if marker_keys.issubset(keys)
            ]
            if not matched_blocks:
                errors.append(
                    f"C7 {be_rel}:{fn_ln} {fn_name}() yielded no json!({{...}}) DTO block matching markers {sorted(marker_keys)}"
                )
                continue

            # If a single handler returns multiple DTO branches (e.g. pending vs active in team_members),
            # assert every branch emits the exact same key schema.
            first_keys = matched_blocks[0][1]
            for _off, blk_keys in matched_blocks[1:]:
                if blk_keys != first_keys:
                    diff_a = sorted(first_keys - blk_keys)
                    diff_b = sorted(blk_keys - first_keys)
                    errors.append(
                        f"C7 {be_rel}:{fn_ln} {fn_name}() emits inconsistent DTO keys across branches "
                        f"(only-in-first={diff_a}, only-in-other={diff_b})"
                    )
                be_keys |= blk_keys
            be_keys |= first_keys

            # Capture dynamic `obj.insert("key"..., ...)` top-level DTO additions (e.g. list_accounts)
            for im in re.finditer(r'\bobj\.insert\s*\(\s*"([a-z0-9_]+)"', fn_body):
                be_keys.add(im.group(1))

        for missing_k in sorted(be_keys - ts_keys - be_only_allow):
            errors.append(
                f"C7 {types_rel}:{ts_ln} {ts_iface} is missing backend DTO field '{missing_k}'"
            )
        for extra_k in sorted(ts_keys - be_keys - ts_only_allow):
            extra_ln = ts_members[extra_k][0]
            errors.append(
                f"C7 {types_rel}:{extra_ln} {ts_iface} declares stale/unknown field '{extra_k}' "
                "not emitted by backend"
            )

    return errors


# ---------------------------------------------------------------------------
# C8: ErrorCategory exhaustive mapping & InvalidationEvent lifecycle contract
# ---------------------------------------------------------------------------

def _extract_rust_match_str_arms(fn_body: str, enum_name: str) -> Dict[str, str]:
    """Extract `{variant_name: mapped_str}` from explicit match arms in a Rust function body."""
    m = re.search(r"\bmatch\b[^{]*\{", fn_body)
    if not m:
        return {}
    open_b = m.end() - 1
    close_b = find_rust_balanced_span(fn_body, open_b, "{", "}")
    if close_b == -1:
        return {}
    inner = fn_body[open_b + 1 : close_b]
    mapping: Dict[str, str] = {}
    variant_re = re.compile(rf"\b(?:Self|{re.escape(enum_name)})::([A-Z][A-Za-z0-9_]*)\b")

    # Split match arms at top level: each arm has `<pattern> => <expr>[,]`
    i = 0
    n = len(inner)
    while i < n:
        while i < n and inner[i] in (" ", "\t", "\r", "\n", ","):
            i += 1
        if i >= n:
            break
        # Find top-level `=>`
        pat_start = i
        arrow_idx = -1
        d_brace = d_paren = d_brack = 0
        while i < n:
            adv = _rust_advance_non_code(inner, i, n)
            if adv != -1:
                i = adv
                continue
            c = inner[i]
            if c == "{":
                d_brace += 1
            elif c == "}":
                d_brace = max(0, d_brace - 1)
            elif c == "(":
                d_paren += 1
            elif c == ")":
                d_paren = max(0, d_paren - 1)
            elif c == "[":
                d_brack += 1
            elif c == "]":
                d_brack = max(0, d_brack - 1)
            elif d_brace == 0 and d_paren == 0 and d_brack == 0 and c == "=" and i + 1 < n and inner[i + 1] == ">":
                arrow_idx = i
                break
            i += 1
        if arrow_idx == -1:
            break
        pat_txt = inner[pat_start:arrow_idx]
        # Advance across RHS expression until top-level `,` or end of block `{ ... }`
        j = arrow_idx + 2
        while j < n and inner[j] in (" ", "\t", "\r", "\n"):
            j += 1
        rhs_start = j
        if j < n and inner[j] == "{":
            b_end = find_rust_balanced_span(inner, j, "{", "}")
            rhs_end = n if b_end == -1 else b_end + 1
            i = rhs_end
        else:
            d_brace = d_paren = d_brack = 0
            while j < n:
                adv = _rust_advance_non_code(inner, j, n)
                if adv != -1:
                    j = adv
                    continue
                c = inner[j]
                if c == "{":
                    d_brace += 1
                elif c == "}":
                    d_brace = max(0, d_brace - 1)
                elif c == "(":
                    d_paren += 1
                elif c == ")":
                    d_paren = max(0, d_paren - 1)
                elif c == "[":
                    d_brack += 1
                elif c == "]":
                    d_brack = max(0, d_brack - 1)
                elif d_brace == 0 and d_paren == 0 and d_brack == 0 and c == ",":
                    break
                j += 1
            rhs_end = j
            i = j + 1
        rhs_txt = inner[rhs_start:rhs_end].strip()
        str_m = re.search(r'"([^"]+)"', rhs_txt)
        if str_m:
            val = str_m.group(1)
            for vm in variant_re.finditer(pat_txt):
                mapping[vm.group(1)] = val
    return mapping


def _extract_invalidation_match_consumers(rust_prod_src: str) -> Set[str]:
    """Extract all `InvalidationEvent::<Variant>` explicitly matched on the LHS of `=>` in `match` blocks."""
    consumed: Set[str] = set()
    variant_re = re.compile(r"\bInvalidationEvent::([A-Z][A-Za-z0-9_]*)\b")
    for m in re.finditer(r"\bmatch\b[^{;]*\{", rust_prod_src):
        open_b = m.end() - 1
        close_b = find_rust_balanced_span(rust_prod_src, open_b, "{", "}")
        if close_b == -1:
            continue
        inner = rust_prod_src[open_b + 1 : close_b]
        if "InvalidationEvent::" not in inner:
            continue
        i = 0
        n = len(inner)
        while i < n:
            while i < n and inner[i] in (" ", "\t", "\r", "\n", ","):
                i += 1
            if i >= n:
                break
            pat_start = i
            arrow_idx = -1
            d_brace = d_paren = d_brack = 0
            while i < n:
                adv = _rust_advance_non_code(inner, i, n)
                if adv != -1:
                    i = adv
                    continue
                c = inner[i]
                if c == "{":
                    d_brace += 1
                elif c == "}":
                    d_brace = max(0, d_brace - 1)
                elif c == "(":
                    d_paren += 1
                elif c == ")":
                    d_paren = max(0, d_paren - 1)
                elif c == "[":
                    d_brack += 1
                elif c == "]":
                    d_brack = max(0, d_brack - 1)
                elif d_brace == 0 and d_paren == 0 and d_brack == 0 and c == "=" and i + 1 < n and inner[i + 1] == ">":
                    arrow_idx = i
                    break
                i += 1
            if arrow_idx == -1:
                break
            pat_txt = inner[pat_start:arrow_idx]
            for vm in variant_re.finditer(pat_txt):
                consumed.add(vm.group(1))
            j = arrow_idx + 2
            while j < n and inner[j] in (" ", "\t", "\r", "\n"):
                j += 1
            if j < n and inner[j] == "{":
                b_end = find_rust_balanced_span(inner, j, "{", "}")
                i = n if b_end == -1 else b_end + 1
            else:
                d_brace = d_paren = d_brack = 0
                while j < n:
                    adv = _rust_advance_non_code(inner, j, n)
                    if adv != -1:
                        j = adv
                        continue
                    c = inner[j]
                    if c == "{":
                        d_brace += 1
                    elif c == "}":
                        d_brace = max(0, d_brace - 1)
                    elif c == "(":
                        d_paren += 1
                    elif c == ")":
                        d_paren = max(0, d_paren - 1)
                    elif c == "[":
                        d_brack += 1
                    elif c == "]":
                        d_brack = max(0, d_brack - 1)
                    elif d_brace == 0 and d_paren == 0 and d_brack == 0 and c == ",":
                        break
                    j += 1
                i = j + 1
    return consumed


def check_c8_error_category_and_invalidation_events() -> List[str]:
    errors: List[str] = []

    # Part 1: ErrorCategory exhaustive mapping in as_str() and user_safe_category()
    err_rel = "backend/crates/apicloud-core/src/error.rs"
    err_cleaned = strip_rust_cfg_test((ROOT / err_rel).read_text(encoding="utf-8"))
    try:
        cat_variants = parse_rust_enum_variants(err_cleaned, "ErrorCategory")
        cat_impl_body, _ = extract_rust_impl_body(err_cleaned, "ErrorCategory")
        as_str_body, as_str_ln = extract_rust_fn_body(cat_impl_body, "as_str")
        safe_cat_body, safe_cat_ln = extract_rust_fn_body(cat_impl_body, "user_safe_category")
    except ValueError as exc:
        errors.append(f"C8 {err_rel}:1 {exc}")
        cat_variants = []
        as_str_body = safe_cat_body = ""
        as_str_ln = safe_cat_ln = 1

    if cat_variants:
        as_str_map = _extract_rust_match_str_arms(as_str_body, "ErrorCategory")
        safe_map = _extract_rust_match_str_arms(safe_cat_body, "ErrorCategory")

        seen_as_str: Dict[str, str] = {}
        for var, vln in cat_variants:
            if var not in as_str_map:
                errors.append(
                    f"C8 {err_rel}:{vln} ErrorCategory::{var} is missing explicit mapping in as_str() (impl offset L{as_str_ln})"
                )
            else:
                sval = as_str_map[var]
                if not re.fullmatch(r"[a-z0-9_]+", sval):
                    errors.append(
                        f"C8 {err_rel}:{vln} ErrorCategory::{var}.as_str() mapped to non-snake_case '{sval}'"
                    )
                elif sval in seen_as_str:
                    errors.append(
                        f"C8 {err_rel}:{vln} ErrorCategory::{var}.as_str() duplicates '{sval}' already used by {seen_as_str[sval]}"
                    )
                else:
                    seen_as_str[sval] = var

            if var not in safe_map:
                errors.append(
                    f"C8 {err_rel}:{vln} ErrorCategory::{var} is missing explicit mapping in user_safe_category() (impl offset L{safe_cat_ln})"
                )
            else:
                bucket = safe_map[var]
                if bucket not in C8_USER_SAFE_BUCKETS:
                    errors.append(
                        f"C8 {err_rel}:{vln} ErrorCategory::{var}.user_safe_category() mapped to unknown bucket '{bucket}'"
                    )

    # Part 2: InvalidationEvent consume + serde + publish lifecycle closure
    cache_rel = "backend/crates/apicloud-redis/src/cache.rs"
    lib_rel = "backend/crates/apicloud-server/src/lib.rs"
    cache_raw = (ROOT / cache_rel).read_text(encoding="utf-8")
    cache_prod = strip_rust_cfg_test(cache_raw)
    cache_with_tests = strip_rust_comments_keep_newlines(cache_raw, blank_strings=False)
    lib_prod = strip_rust_cfg_test((ROOT / lib_rel).read_text(encoding="utf-8"))

    try:
        inv_variants = parse_rust_enum_variants(cache_prod, "InvalidationEvent")
    except ValueError as exc:
        errors.append(f"C8 {cache_rel}:1 {exc}")
        return errors

    if not inv_variants:
        errors.append(f"C8 {cache_rel}:1 parsed zero variants for InvalidationEvent")
        return errors

    # 2a. Consumer branches across cache.rs (AuthAll/AuthKey) + lib.rs (Scheduler/Settings/ModelsCache/EwmaReset/ProxyEvict/PricingOverrides)
    consumed_variants = _extract_invalidation_match_consumers(cache_prod) | _extract_invalidation_match_consumers(lib_prod)

    # 2b. Serde round-trip test coverage in cache.rs
    serde_fn_found = False
    serde_covered: Set[str] = set()
    try:
        serde_body, _ = extract_rust_fn_body(
            cache_with_tests, "test_invalidation_event_serde_all_variants"
        )
        serde_fn_found = True
        serde_covered = set(re.findall(r"\bInvalidationEvent::([A-Z][A-Za-z0-9_]*)\b", serde_body))
    except ValueError:
        errors.append(
            f"C8 {cache_rel}:1 missing serde round-trip test fn test_invalidation_event_serde_all_variants()"
        )

    # 2c. Production publisher coverage across all non-test Rust crates
    published_variants: Set[str] = set()
    pub_call_re = re.compile(r"\bpublish_invalidation(?:_cluster|_from)?\s*\(")
    for _rel, p in iter_backend_prod_rs_files():
        raw = p.read_text(encoding="utf-8")
        if "InvalidationEvent::" not in raw or "publish_invalidation" not in raw:
            continue
        cleaned = strip_rust_cfg_test(raw)
        for pm in pub_call_re.finditer(cleaned):
            open_i = pm.end() - 1
            close_i = find_rust_balanced_span(cleaned, open_i, "(", ")")
            if close_i == -1:
                continue
            call_args = cleaned[open_i + 1 : close_i]
            for vm in re.finditer(r"\bInvalidationEvent::([A-Z][A-Za-z0-9_]*)\b", call_args):
                published_variants.add(vm.group(1))

    for var, vln in inv_variants:
        if var not in consumed_variants:
            errors.append(
                f"C8 {cache_rel}:{vln} InvalidationEvent::{var} has no explicit consumer match branch in {cache_rel} or {lib_rel}"
            )
        if serde_fn_found and var not in serde_covered:
            errors.append(
                f"C8 {cache_rel}:{vln} InvalidationEvent::{var} is not covered by test_invalidation_event_serde_all_variants() in {cache_rel}"
            )
        if var not in C8_OPS_ONLY_INVALIDATION_EVENTS and var not in published_variants:
            errors.append(
                f"C8 {cache_rel}:{vln} InvalidationEvent::{var} has no production publisher (publish_invalidation*) and is not in C8_OPS_ONLY_INVALIDATION_EVENTS"
            )

    # Part 3 (C8+): DETERMINISTIC_CONTENT_POLICY_CODES three-way sync across
    # upstream_error.rs <-> gateway_routes.rs (classify_client_4xx_category & classify_in_stream_client_4xx)
    ue_rel = "backend/crates/apicloud-openai/src/upstream_error.rs"
    gw_rel = "backend/crates/apicloud-server/src/routes/gateway_routes.rs"
    ue_prod = strip_rust_cfg_test((ROOT / ue_rel).read_text(encoding="utf-8"))
    gw_prod = strip_rust_cfg_test((ROOT / gw_rel).read_text(encoding="utf-8"))
    const_m = re.search(
        r"pub\s+const\s+DETERMINISTIC_CONTENT_POLICY_CODES\s*:\s*&\[&str\]\s*=\s*&\[([^\]]+)\]",
        ue_prod,
    )
    if not const_m:
        errors.append(f"C8+ {ue_rel}:1 missing DETERMINISTIC_CONTENT_POLICY_CODES constant")
    else:
        policy_codes = re.findall(r'"([a-z0-9_]+)"', const_m.group(1))
        if not policy_codes:
            errors.append(f"C8+ {ue_rel}:1 DETERMINISTIC_CONTENT_POLICY_CODES is empty")
        try:
            c4_body, _ = extract_rust_fn_body(gw_prod, "classify_client_4xx_category")
            if "DETERMINISTIC_CONTENT_POLICY_CODES" not in c4_body:
                for pc in policy_codes:
                    if f'"{pc}"' not in c4_body:
                        errors.append(
                            f"C8+ {gw_rel}: classify_client_4xx_category missing policy code '{pc}'"
                        )
        except ValueError as exc:
            errors.append(f"C8+ {gw_rel}:1 {exc}")
        try:
            cis_body, _ = extract_rust_fn_body(gw_prod, "classify_in_stream_client_4xx")
            if "is_deterministic_content_policy_code(" not in cis_body:
                for pc in policy_codes:
                    if f'"{pc}"' not in cis_body:
                        errors.append(
                            f"C8+ {gw_rel}: classify_in_stream_client_4xx missing policy code '{pc}'"
                        )
        except ValueError as exc:
            errors.append(f"C8+ {gw_rel}:1 {exc}")

    return errors


# ---------------------------------------------------------------------------
# C9: Coverage thresholds & /backend-api/codex/models cross-stack alignment
# ---------------------------------------------------------------------------

def check_c9_coverage_and_codex_models_alignment(root: Optional[Path] = None) -> List[str]:
    base = root if root is not None else ROOT
    errors: List[str] = []

    be_wf = (base / ".github/workflows/_backend-verify.yml").read_text(encoding="utf-8")
    fe_wf = (base / ".github/workflows/_frontend-verify.yml").read_text(encoding="utf-8")
    cov_sh = (base / "scripts/coverage-report.sh").read_text(encoding="utf-8")

    def extract_nums(pattern: str, text: str, label: str) -> Optional[str]:
        m = re.search(pattern, text)
        if not m:
            errors.append(f"C9 missing threshold pattern ({label})")
            return None
        return m.group(1)

    be_pairs = [
        (
            "MIN_BE_LINES",
            r'\("Lines",\s*pct\([^)]+\),\s*[^,]+,\s*[^,]+,\s*(\d+\.\d+)\)',
            r"MIN_BE_LINES\s+\(default:\s*(\d+\.\d+)\)",
            r'env_float\("MIN_BE_LINES",\s*(\d+\.\d+)\)',
        ),
        (
            "MIN_BE_FUNCTIONS",
            r'\("Functions",\s*pct\([^)]+\),\s*[^,]+,\s*[^,]+,\s*(\d+\.\d+)\)',
            r"MIN_BE_FUNCTIONS\s+\(default:\s*(\d+\.\d+)\)",
            r'env_float\("MIN_BE_FUNCTIONS",\s*(\d+\.\d+)\)',
        ),
        (
            "MIN_BE_REGIONS",
            r'\("Regions",\s*pct\([^)]+\),\s*[^,]+,\s*[^,]+,\s*(\d+\.\d+)\)',
            r"MIN_BE_REGIONS\s+\(default:\s*(\d+\.\d+)\)",
            r'env_float\("MIN_BE_REGIONS",\s*(\d+\.\d+)\)',
        ),
    ]
    for name, wf_pat, sh_doc_pat, sh_code_pat in be_pairs:
        wf_v = extract_nums(wf_pat, be_wf, f"_backend-verify.yml {name}")
        sh_doc_v = extract_nums(sh_doc_pat, cov_sh, f"coverage-report.sh comment {name}")
        sh_code_v = extract_nums(sh_code_pat, cov_sh, f"coverage-report.sh code {name}")
        if wf_v is not None and sh_doc_v is not None and wf_v != sh_doc_v:
            errors.append(f"C9 coverage threshold drift for {name}: _backend-verify.yml={wf_v} vs coverage-report.sh comment={sh_doc_v}")
        if wf_v is not None and sh_code_v is not None and wf_v != sh_code_v:
            errors.append(f"C9 coverage threshold drift for {name}: _backend-verify.yml={wf_v} vs coverage-report.sh code={sh_code_v}")

    fe_pairs = [
        (
            "MIN_FE_LINES",
            r'"lines"\s*:\s*(\d+\.\d+)',
            r"MIN_FE_LINES\s+\(default:\s*(\d+\.\d+)\)",
            r'"MIN_FE_LINES",\s*(\d+\.\d+)\)',
        ),
        (
            "MIN_FE_STATEMENTS",
            r'"statements"\s*:\s*(\d+\.\d+)',
            r"MIN_FE_STATEMENTS\s+\(default:\s*(\d+\.\d+)\)",
            r'"MIN_FE_STATEMENTS",\s*(\d+\.\d+)\)',
        ),
        (
            "MIN_FE_FUNCTIONS",
            r'"functions"\s*:\s*(\d+\.\d+)',
            r"MIN_FE_FUNCTIONS\s+\(default:\s*(\d+\.\d+)\)",
            r'"MIN_FE_FUNCTIONS",\s*(\d+\.\d+)\)',
        ),
        (
            "MIN_FE_BRANCHES",
            r'"branches"\s*:\s*(\d+\.\d+)',
            r"MIN_FE_BRANCHES\s+\(default:\s*(\d+\.\d+)\)",
            r'"MIN_FE_BRANCHES",\s*(\d+\.\d+)\)',
        ),
    ]
    for name, wf_pat, sh_doc_pat, sh_code_pat in fe_pairs:
        wf_v = extract_nums(wf_pat, fe_wf, f"_frontend-verify.yml {name}")
        sh_doc_v = extract_nums(sh_doc_pat, cov_sh, f"coverage-report.sh comment {name}")
        sh_code_v = extract_nums(sh_code_pat, cov_sh, f"coverage-report.sh code {name}")
        if wf_v is not None and sh_doc_v is not None and wf_v != sh_doc_v:
            errors.append(f"C9 coverage threshold drift for {name}: _frontend-verify.yml={wf_v} vs coverage-report.sh comment={sh_doc_v}")
        if wf_v is not None and sh_code_v is not None and wf_v != sh_code_v:
            errors.append(f"C9 coverage threshold drift for {name}: _frontend-verify.yml={wf_v} vs coverage-report.sh code={sh_code_v}")

    # Verify backend-api/codex/models path is aligned across router, nginx example, modal, and setup script
    for rel in [
        "backend/crates/apicloud-server/src/lib.rs",
        "deploy/nginx.conf.example",
        "frontend/src/components/CodexConfigModal.tsx",
        "backend/crates/apicloud-server/assets/codex-apicloud-setup.sh",
    ]:
        p = base / rel
        if not p.exists():
            errors.append(f"C9 {rel}: required alignment file is missing")
            continue
        txt = p.read_text(encoding="utf-8")
        if "backend-api/codex/models" not in txt:
            errors.append(f"C9 {rel}: missing 'backend-api/codex/models' route/path alignment")

    # Verify 3-way exact order & membership of the 5 Codex model presets (GPT 6.3 / 6.2 / 6.1 only)
    modal_path = base / "frontend/src/components/CodexConfigModal.tsx"
    setup_sh_path = base / "backend/crates/apicloud-server/assets/codex-apicloud-setup.sh"
    defaults_path = base / "backend/assets/codex_defaults.json"
    missing_preset_files = [
        rel
        for rel, p in [
            ("frontend/src/components/CodexConfigModal.tsx", modal_path),
            ("backend/crates/apicloud-server/assets/codex-apicloud-setup.sh", setup_sh_path),
            ("backend/assets/codex_defaults.json", defaults_path),
        ]
        if not p.exists()
    ]
    if missing_preset_files:
        for rel in missing_preset_files:
            errors.append(f"C9 {rel}: required preset alignment file is missing")
    else:
        modal_txt = strip_ts_comments_keep_newlines(modal_path.read_text(encoding="utf-8"))
        setup_txt = "\n".join(
            ln
            for ln in setup_sh_path.read_text(encoding="utf-8").splitlines()
            if not ln.lstrip().startswith("#")
        )
        defaults_data = json.loads(defaults_path.read_text(encoding="utf-8"))

        m_presets = re.search(
            r"export\s+const\s+CODEX_MODEL_PRESETS\s*=\s*\[(.*?)\]\s*as\s+const",
            modal_txt,
            re.DOTALL,
        )
        fe_presets = (
            re.findall(r"""['"]([^'"]+)['"]""", m_presets.group(1))
            if m_presets
            else []
        )
        sh_menu = re.findall(
            r'printf\s+"  %b([0-9]+)\)%b\s+([A-Za-z0-9._-]+)',
            setup_txt,
        )
        sh_case = re.findall(
            r'^\s*([0-9]+)\)\s*SELECTED_MODEL="([^"]+)";\s*(?:break|return 0)\s*;;',
            setup_txt,
            re.MULTILINE,
        )
        expected_nums = ["1", "2", "3", "4", "5"]
        sh_menu_nums = [idx for idx, _ in sh_menu]
        sh_case_nums = [idx for idx, _ in sh_case]
        if sh_menu_nums != expected_nums:
            errors.append(
                f"C9 setup.sh menu numbering order drift: expected {expected_nums}, got {sh_menu_nums}"
            )
        if sh_case_nums != expected_nums:
            errors.append(
                f"C9 setup.sh case numbering order drift: expected {expected_nums}, got {sh_case_nums}"
            )
        sh_menu_ids = [m for _, m in sh_menu]
        sh_case_ids = [m for _, m in sh_case]
        default_ids = {
            m.get("id")
            for m in defaults_data.get("models", [])
            if isinstance(m, dict) and isinstance(m.get("id"), str)
        }
        if len(fe_presets) != 5:
            errors.append(
                f"C9 CodexConfigModal.tsx: expected 5 CODEX_MODEL_PRESETS, found {len(fe_presets)}: {fe_presets}"
            )
        if fe_presets != sh_menu_ids:
            errors.append(
                f"C9 Codex model preset drift (modal vs setup.sh menu): {fe_presets} vs {sh_menu_ids}"
            )
        if fe_presets != sh_case_ids:
            errors.append(
                f"C9 Codex model preset drift (modal vs setup.sh case): {fe_presets} vs {sh_case_ids}"
            )
        missing_defaults = [p for p in fe_presets if p not in default_ids]
        if missing_defaults:
            errors.append(
                f"C9 backend/assets/codex_defaults.json missing preset model(s): {missing_defaults}"
            )
        # Guard against a second unguarded hardcoded preset list drifting inside setup.sh:
        # every preset model literal must appear ONLY in the single menu print + single case selector (2x5 = 10).
        all_preset_literals = re.findall(r"\bgpt-[0-9]+\.[0-9]+-[a-z0-9-]+\b", setup_txt)
        if len(all_preset_literals) != len(fe_presets) * 2:
            errors.append(
                f"C9 setup.sh must keep a single source of truth for model presets "
                f"(expected {len(fe_presets) * 2} occurrences across menu+selector, found {len(all_preset_literals)}: {all_preset_literals})"
            )

    # Forbid raw fetch('/api/v1/...') outside frontend/src/api/client.ts
    fe_src_dir = base / "frontend/src"
    if fe_src_dir.exists():
        for ts_path in sorted(fe_src_dir.rglob("*.ts*")):
            if "__tests__" in ts_path.parts or ts_path.name == "client.ts":
                continue
            cleaned = strip_ts_comments_keep_newlines(ts_path.read_text(encoding="utf-8"))
            if re.search(r"(?<![A-Za-z0-9_])fetch\s*\(\s*['\"`]/api/v1/", cleaned):
                errors.append(
                    f"C2++ {ts_path.relative_to(base)}: raw fetch('/api/v1/...') bypasses apiFetch()"
                )

    return errors


# ---------------------------------------------------------------------------
# C10: Shell script portability & ShellCheck static guard
# ---------------------------------------------------------------------------

_C10_SC2088_RE = re.compile(r"""(?:"~/|'~/)""")
_C10_DECLARE_ASSOC_RE = re.compile(r"\bdeclare\b(?:\s+-[A-Za-z]+)*\s+-[A-Za-z]*A[A-Za-z]*\b")
_C10_READARRAY_RE = re.compile(r"\b(?:readarray|mapfile)\b")
_C10_AMP_APPEND_RE = re.compile(r"&>>")


def _scan_sh_line(line: str) -> Tuple[str, str, List[Tuple[str, bool]]]:
    """Scan one shell line outside heredoc body.

    Returns:
      (code_no_comment, code_no_quotes, heredoc_openers)
    where heredoc_openers is a list of (delimiter, strip_leading_tabs).
    """
    n = len(line)
    in_single = False
    in_double = False
    escape = False
    arith_depth = 0

    no_comment: List[str] = []
    no_quotes: List[str] = []
    heredocs: List[Tuple[str, bool]] = []

    i = 0
    while i < n:
        ch = line[i]
        nxt = line[i + 1] if i + 1 < n else ""

        if escape:
            no_comment.append(ch)
            if not in_single and not in_double:
                no_quotes.append(ch)
            escape = False
            i += 1
            continue

        if in_single:
            no_comment.append(ch)
            if ch == "'":
                in_single = False
                no_quotes.append(" ")
            i += 1
            continue

        if in_double:
            no_comment.append(ch)
            if ch == "\\":
                escape = True
            elif ch == '"':
                in_double = False
                no_quotes.append(" ")
            i += 1
            continue

        # Unquoted context
        if ch == "\\":
            escape = True
            no_comment.append(ch)
            no_quotes.append(ch)
            i += 1
            continue

        if ch == "#" and (i == 0 or line[i - 1] in " \t;|&()<>"):
            break

        if ch == "'":
            in_single = True
            no_comment.append(ch)
            no_quotes.append(" ")
            i += 1
            continue

        if ch == '"':
            in_double = True
            no_comment.append(ch)
            no_quotes.append(" ")
            i += 1
            continue

        if ch == "(" and nxt == "(":
            arith_depth += 1
            no_comment.append("((")
            no_quotes.append("((")
            i += 2
            continue

        if ch == ")" and nxt == ")" and arith_depth > 0:
            arith_depth -= 1
            no_comment.append("))")
            no_quotes.append("))")
            i += 2
            continue

        # Detect unquoted heredoc redirection `<<` or `<<-` (skip `<<<` and arithmetic shifts)
        if ch == "<" and nxt == "<" and arith_depth == 0:
            prev = line[i - 1] if i > 0 else ""
            third = line[i + 2] if i + 2 < n else ""
            if prev != "<" and third != "<":
                j = i + 2
                strip_tabs = False
                if j < n and line[j] == "-":
                    strip_tabs = True
                    j += 1
                while j < n and line[j] in " \t":
                    j += 1
                delim = ""
                if j < n and line[j] in ("'", '"'):
                    q = line[j]
                    k = j + 1
                    while k < n and line[k] != q:
                        k += 1
                    if k < n and k > j + 1:
                        delim = line[j + 1 : k]
                elif j < n and (line[j] == "\\" or line[j].isalpha() or line[j] == "_"):
                    k = j
                    buf: List[str] = []
                    while k < n:
                        c = line[k]
                        if c == "\\":
                            if k + 1 < n and (line[k + 1].isalnum() or line[k + 1] in "_.-"):
                                buf.append(line[k + 1])
                                k += 2
                                continue
                            break
                        if c.isalnum() or c in "_.-":
                            buf.append(c)
                            k += 1
                            continue
                        break
                    if buf:
                        delim = "".join(buf)
                if delim:
                    heredocs.append((delim, strip_tabs))

        no_comment.append(ch)
        no_quotes.append(ch)
        i += 1

    return "".join(no_comment), "".join(no_quotes), heredocs


def _split_sh_unquoted_commands(code: str) -> List[str]:
    """Split a comment-stripped shell line on unquoted `;`, `&&`, `||`, `|`, `{`, `}`."""
    parts: List[str] = []
    cur: List[str] = []
    in_single = False
    in_double = False
    escape = False
    i = 0
    n = len(code)
    while i < n:
        ch = code[i]
        nxt = code[i + 1] if i + 1 < n else ""
        if escape:
            cur.append(ch)
            escape = False
            i += 1
            continue
        if in_single:
            cur.append(ch)
            if ch == "'":
                in_single = False
            i += 1
            continue
        if in_double:
            cur.append(ch)
            if ch == "\\":
                escape = True
            elif ch == '"':
                in_double = False
            i += 1
            continue
        if ch == "\\":
            escape = True
            cur.append(ch)
            i += 1
            continue
        if ch == "'":
            in_single = True
            cur.append(ch)
            i += 1
            continue
        if ch == '"':
            in_double = True
            cur.append(ch)
            i += 1
            continue
        if ch in (";", "{", "}"):
            parts.append("".join(cur))
            cur = []
            i += 1
            continue
        if ch == "&" and nxt == "&":
            parts.append("".join(cur))
            cur = []
            i += 2
            continue
        if ch == "|" and nxt == "|":
            parts.append("".join(cur))
            cur = []
            i += 2
            continue
        if ch == "|":
            parts.append("".join(cur))
            cur = []
            i += 1
            continue
        cur.append(ch)
        i += 1
    parts.append("".join(cur))
    return parts


def _contains_active_cmd_subst(text: str) -> bool:
    """Return True if `text` contains `$(` or backtick outside single quotes / escapes."""
    in_single = False
    in_double = False
    escape = False
    i = 0
    n = len(text)
    while i < n:
        ch = text[i]
        nxt = text[i + 1] if i + 1 < n else ""
        if escape:
            escape = False
            i += 1
            continue
        if in_single:
            if ch == "'":
                in_single = False
            i += 1
            continue
        if in_double:
            if ch == "\\":
                escape = True
                i += 1
                continue
            if ch == '"':
                in_double = False
                i += 1
                continue
            if (ch == "$" and nxt == "(") or ch == "`":
                return True
            i += 1
            continue
        if ch == "\\":
            escape = True
            i += 1
            continue
        if ch == "'":
            in_single = True
            i += 1
            continue
        if ch == '"':
            in_double = True
            i += 1
            continue
        if (ch == "$" and nxt == "(") or ch == "`":
            return True
        i += 1
    return False


def _line_has_sc2155(code_no_comment: str) -> bool:
    for seg in _split_sh_unquoted_commands(code_no_comment):
        s = seg.lstrip()
        m = re.match(r"^(?:(?:then|do|else)\s+)?local(?:\s+-[A-Za-z]+)*\s+(.*)$", s)
        if not m:
            continue
        rest = m.group(1)
        if re.search(r"[A-Za-z_][A-Za-z0-9_]*\+?=.*", rest) and _contains_active_cmd_subst(rest):
            return True
    return False


def _find_unquoted_char(text: str, target: str, start: int = 0) -> int:
    in_single = False
    in_double = False
    escape = False
    i = start
    n = len(text)
    while i < n:
        ch = text[i]
        if escape:
            escape = False
            i += 1
            continue
        if in_single:
            if ch == "'":
                in_single = False
            i += 1
            continue
        if in_double:
            if ch == "\\":
                escape = True
            elif ch == '"':
                in_double = False
            i += 1
            continue
        if ch == "\\":
            escape = True
            i += 1
            continue
        if ch == "'":
            in_single = True
            i += 1
            continue
        if ch == '"':
            in_double = True
            i += 1
            continue
        if ch == target:
            return i
        i += 1
    return -1


def _find_unquoted_in_keyword(text: str, start: int) -> int:
    """Return index immediately after the first unquoted standalone `in` keyword, or -1."""
    in_single = False
    in_double = False
    escape = False
    i = start
    n = len(text)
    while i < n:
        ch = text[i]
        if escape:
            escape = False
            i += 1
            continue
        if in_single:
            if ch == "'":
                in_single = False
            i += 1
            continue
        if in_double:
            if ch == "\\":
                escape = True
            elif ch == '"':
                in_double = False
            i += 1
            continue
        if ch == "\\":
            escape = True
            i += 1
            continue
        if ch == "'":
            in_single = True
            i += 1
            continue
        if ch == '"':
            in_double = True
            i += 1
            continue
        if ch == "i" and i + 1 < n and text[i + 1] == "n":
            prev_ok = i == start or text[i - 1] in " \t"
            nxt_ok = i + 2 == n or text[i + 2] in " \t"
            if prev_ok and nxt_ok:
                return i + 2
        i += 1
    return -1


def _check_case_sc2088(code_no_comment: str, case_stack: List[bool]) -> bool:
    """Update `case_stack` for one comment-stripped line and return True if SC2088 hits."""
    hit = False
    i = 0
    n = len(code_no_comment)
    in_single = False
    in_double = False
    escape = False
    at_cmd_start = True

    while i < n:
        # Skip whitespace
        if not in_single and not in_double and not escape and code_no_comment[i] in " \t":
            i += 1
            continue

        # Expecting a case pattern arm before unquoted `)`
        if case_stack and case_stack[-1] and not in_single and not in_double and not escape:
            close_p = _find_unquoted_char(code_no_comment, ")", i)
            if close_p == -1:
                segment = code_no_comment[i:]
                if segment.strip().startswith("esac") and re.match(r"^esac(?:\s|$|[;|&)])", segment.strip()):
                    case_stack.pop()
                    return hit
                if _C10_SC2088_RE.search(segment):
                    hit = True
                return hit
            pattern_part = code_no_comment[i:close_p]
            if _C10_SC2088_RE.search(pattern_part):
                hit = True
            case_stack[-1] = False
            i = close_p + 1
            at_cmd_start = True
            continue

        ch = code_no_comment[i]
        nxt = code_no_comment[i + 1] if i + 1 < n else ""
        if escape:
            escape = False
            i += 1
            continue
        if in_single:
            if ch == "'":
                in_single = False
            i += 1
            continue
        if in_double:
            if ch == "\\":
                escape = True
            elif ch == '"':
                in_double = False
            i += 1
            continue
        if ch == "\\":
            escape = True
            i += 1
            continue
        if ch == "'":
            in_single = True
            at_cmd_start = False
            i += 1
            continue
        if ch == '"':
            in_double = True
            at_cmd_start = False
            i += 1
            continue

        # Case arm terminators `;;&`, `;&`, `;;`
        if case_stack and not case_stack[-1]:
            if code_no_comment[i : i + 3] == ";;&":
                case_stack[-1] = True
                i += 3
                at_cmd_start = True
                continue
            if code_no_comment[i : i + 2] in (";;", ";&"):
                case_stack[-1] = True
                i += 2
                at_cmd_start = True
                continue

        if ch in (";", "{", "}", "("):
            at_cmd_start = True
            i += 1
            continue
        if (ch == "&" and nxt == "&") or (ch == "|" and nxt == "|"):
            at_cmd_start = True
            i += 2
            continue
        if ch == "|":
            at_cmd_start = True
            i += 1
            continue

        if at_cmd_start and (ch.isalpha() or ch == "_"):
            j = i
            while j < n and (code_no_comment[j].isalnum() or code_no_comment[j] == "_"):
                j += 1
            word = code_no_comment[i:j]
            if word == "case" and (j == n or code_no_comment[j] in " \t"):
                # Locate matching unquoted `in` keyword on this line
                in_end = _find_unquoted_in_keyword(code_no_comment, j)
                if in_end != -1:
                    case_stack.append(True)
                    i = in_end
                    at_cmd_start = True
                    continue
            elif word == "esac" and case_stack and (j == n or code_no_comment[j] in " \t;|&);"):
                case_stack.pop()
                i = j
                at_cmd_start = True
                continue
            elif word in ("do", "then", "else", "elif"):
                at_cmd_start = True
                i = j
                continue
            else:
                at_cmd_start = False
                i = j
                continue

        at_cmd_start = False
        i += 1

    return hit


def check_c10_shell_portability_and_lint(root: Optional[Path] = None) -> List[str]:
    base = root if root is not None else ROOT
    errors: List[str] = []

    target_paths: List[Path] = []
    seen: Set[Path] = set()

    setup_path = base / "backend/crates/apicloud-server/assets/codex-apicloud-setup.sh"
    if not setup_path.is_file():
        errors.append(
            "C10 backend/crates/apicloud-server/assets/codex-apicloud-setup.sh: missing required shell script"
        )
    else:
        resolved = setup_path.resolve()
        seen.add(resolved)
        target_paths.append(setup_path)

    scripts_dir = base / "scripts"
    if scripts_dir.is_dir():
        for sp in sorted(scripts_dir.glob("*.sh")):
            if sp.is_file():
                resolved = sp.resolve()
                if resolved not in seen:
                    seen.add(resolved)
                    target_paths.append(sp)

    shellcheck_bin = shutil.which("shellcheck")

    for path in target_paths:
        rel = path.relative_to(base).as_posix()

        # 1. Bash syntax check
        syntax = subprocess.run(
            ["/bin/bash", "-n", str(path)],
            capture_output=True,
            text=True,
            check=False,
        )
        if syntax.returncode != 0:
            detail = (syntax.stderr or syntax.stdout).strip().splitlines()
            first_line = detail[0] if detail else f"exit {syntax.returncode}"
            errors.append(f"C10 {rel}: /bin/bash -n syntax check failed: {first_line}")

        # 2. Builtin portability / ShellCheck high-risk rules (comments & heredoc bodies skipped)
        lines = path.read_text(encoding="utf-8").splitlines()
        heredoc_queue: List[Tuple[str, bool]] = []
        case_stack: List[bool] = []

        for lineno, raw_line in enumerate(lines, 1):
            if heredoc_queue:
                delim, strip_tabs = heredoc_queue[0]
                candidate = raw_line.lstrip("\t") if strip_tabs else raw_line
                if candidate == delim:
                    heredoc_queue.pop(0)
                continue

            if raw_line.lstrip().startswith("#"):
                continue

            code_no_comment, code_no_quotes, new_heredocs = _scan_sh_line(raw_line)
            if _check_case_sc2088(code_no_comment, case_stack):
                errors.append(
                    f"C10 {rel}:{lineno}: SC2088 quoted tilde path in case pattern (use [~]/*) instead of \"~/\" or '~/')"
                )
            if _line_has_sc2155(code_no_comment):
                errors.append(
                    f"C10 {rel}:{lineno}: SC2155 declare and assign separately to avoid masking return values"
                )
            if _C10_DECLARE_ASSOC_RE.search(code_no_quotes):
                errors.append(
                    f"C10 {rel}:{lineno}: Bash 3.2 incompatible 'declare -A' (associative arrays require Bash 4+)"
                )
            if _C10_READARRAY_RE.search(code_no_quotes):
                errors.append(
                    f"C10 {rel}:{lineno}: Bash 3.2 incompatible 'readarray'/'mapfile' (requires Bash 4+)"
                )
            if _C10_AMP_APPEND_RE.search(code_no_quotes):
                errors.append(
                    f"C10 {rel}:{lineno}: Bash 3.2 incompatible '&>>' redirection (use '>>file 2>&1')"
                )

            if new_heredocs:
                heredoc_queue.extend(new_heredocs)

        # 3. Optional real ShellCheck execution when installed
        if shellcheck_bin:
            sc = subprocess.run(
                [shellcheck_bin, "-S", "warning", str(path)],
                capture_output=True,
                text=True,
                check=False,
            )
            if sc.returncode != 0:
                sc_out = (sc.stdout or sc.stderr).strip()
                errors.append(f"C10 {rel}: shellcheck -S warning failed:\n{sc_out}")

    return errors


# ---------------------------------------------------------------------------
# Entry point
# ---------------------------------------------------------------------------

def main(argv: Optional[List[str]] = None) -> int:
    parser = argparse.ArgumentParser(description="APICloud cross-stack contract verifier")
    parser.add_argument(
        "--check-frontend-dist",
        metavar="DIR",
        help="Run ONLY C6 security/asset checks against built frontend dist directory",
    )
    parser.add_argument(
        "--require-precompressed",
        action="store_true",
        help="With --check-frontend-dist, require non-empty .gz and .br sidecars for static assets",
    )
    args = parser.parse_args(argv)

    if args.check_frontend_dist:
        dist_dir = Path(args.check_frontend_dist)
        if not dist_dir.is_absolute():
            dist_dir = (Path.cwd() / dist_dir).resolve()
        c6_errors = check_c6_frontend_dist(dist_dir, args.require_precompressed)
        if c6_errors:
            print(f"[FAIL] C6 frontend dist checks ({len(c6_errors)} issue(s)):", file=sys.stderr)
            for err in c6_errors:
                print(f"  - {err}", file=sys.stderr)
            return 1
        mode = " + pre-compressed .gz/.br" if args.require_precompressed else ""
        print(f"[PASS] C6 frontend dist checks ({rel_path(dist_dir)}{mode})")
        return 0

    if args.require_precompressed:
        parser.error("--require-precompressed requires --check-frontend-dist")

    checks = [
        ("C1 Error codes bidirectional contract", check_c1_error_codes),
        ("C2 API routes, query params & Vite proxy contract", check_c2_routes_and_proxy),
        ("C3 Environment variables three-way alignment", check_c3_env_alignment),
        ("C4 Versions, Node & crawler policy alignment", check_c4_versions_and_policies),
        ("C5 RuntimeSettings, bounds, default models & log_level alignment", check_c5_runtime_settings_and_log_level),
        ("C7 Text maxLength & core control-plane DTOs contract", check_c7_text_limits_and_core_dtos),
        ("C8 ErrorCategory, InvalidationEvent & policy codes contract", check_c8_error_category_and_invalidation_events),
        ("C9 Coverage thresholds, raw fetch & codex models alignment", check_c9_coverage_and_codex_models_alignment),
        ("C10 Shell script portability & ShellCheck static guard", check_c10_shell_portability_and_lint),
    ]

    total_errors = 0
    for title, fn in checks:
        errs = fn()
        if errs:
            total_errors += len(errs)
            print(f"[FAIL] {title} ({len(errs)} issue(s)):", file=sys.stderr)
            for e in errs:
                print(f"  - {e}", file=sys.stderr)
        else:
            print(f"[PASS] {title}")

    if total_errors > 0:
        print(f"\nCross-stack contract verification FAILED with {total_errors} issue(s).", file=sys.stderr)
        return 1
    print("\nAll cross-stack contract checks PASSED.")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
