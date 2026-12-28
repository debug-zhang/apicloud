#!/usr/bin/env python3
"""APICloud Cross-Stack Contract Verifier (stdlib only).

Checks:
  C1  Error code bidirectional contract (backend -> ERROR_CODE_ZH, reverse dead keys, auth 401/403 handlers)
  C2  API routes & Vite proxy contract (frontend apiFetch/prefetchPrivate <-> backend .route(), Vite proxy keys)
  C3  Environment variables three-way alignment (backend ops env vars <-> .env.example / compose / test compose)
  C4  Version, Node version, and crawler policy docs alignment (Cargo.toml, package.json, robots.txt, tdmrep.json, Dockerfile, workflow, READMEs)
  C5  RuntimeSettings alignment (sanitize_clamped, validate_runtime_settings, RuntimeSettingsResponse in types.ts) & UI log_level options
  C6  Built frontend dist security & optional pre-compression check (--check-frontend-dist <dir> [--require-precompressed])

Usage:
  python3 scripts/verify-cross-stack-contracts.py
  python3 scripts/verify-cross-stack-contracts.py --check-frontend-dist frontend/dist [--require-precompressed]
"""

from __future__ import annotations

import argparse
import json
import re
import sys
from html.parser import HTMLParser
from pathlib import Path
from typing import Dict, Iterable, List, Optional, Set, Tuple

ROOT = Path(__file__).resolve().parent.parent

# Note: `gateway_routes.rs` is intentionally excluded because `/v1/*` data-plane errors
# are consumed by Codex CLI / OpenAI SDK clients rather than the Web UI ERROR_CODE_ZH table.
C1_BACKEND_FILES = [
    "backend/crates/apicloud-server/src/auth.rs",
    "backend/crates/apicloud-server/src/http_error.rs",
    "backend/crates/apicloud-server/src/lib.rs",
    "backend/crates/apicloud-server/src/state.rs",
    "backend/crates/apicloud-server/src/routes/admin_routes.rs",
    "backend/crates/apicloud-server/src/routes/auth_routes.rs",
    "backend/crates/apicloud-server/src/routes/member_routes.rs",
    "backend/crates/apicloud-server/src/routes/public_routes.rs",
    "backend/crates/apicloud-server/src/routes/team_routes.rs",
    "backend/crates/apicloud-core/src/validation.rs",
    "backend/crates/apicloud-db/src/repos.rs",
    "backend/crates/apicloud-openai/src/oauth.rs",
    "backend/crates/apicloud-openai/src/pool.rs",
    "backend/crates/apicloud-openai/src/transform.rs",
]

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


def find_balanced_span(text: str, open_idx: int, open_ch: str, close_ch: str) -> int:
    """Find matching close delimiter index starting from `open_idx`, skipping JS/TS/Rust strings."""
    n = len(text)
    depth = 0
    i = open_idx
    while i < n:
        c = text[i]
        if c in ('"', "'", "`"):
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
            continue
        if c == open_ch:
            depth += 1
        elif c == close_ch:
            depth -= 1
            if depth == 0:
                return i
        i += 1
    return -1


def extract_rust_fn_body(src: str, fn_name: str) -> Tuple[str, int]:
    """Return `(body_text, start_line)` for `fn <fn_name>(...)`."""
    m = re.search(rf"\bfn\s+{re.escape(fn_name)}\b", src)
    if not m:
        raise ValueError(f"Function {fn_name} not found")
    ln = line_number_at(src, m.start())
    # Find opening `{` after balanced parameter list
    paren = src.find("(", m.end())
    if paren == -1:
        raise ValueError(f"Function {fn_name} missing parameter list")
    close_paren = find_balanced_span(src, paren, "(", ")")
    if close_paren == -1:
        raise ValueError(f"Function {fn_name} unterminated parameter list")
    brace = src.find("{", close_paren)
    if brace == -1:
        raise ValueError(f"Function {fn_name} missing body brace")
    close_brace = find_balanced_span(src, brace, "{", "}")
    if close_brace == -1:
        raise ValueError(f"Function {fn_name} unterminated body brace")
    return src[brace + 1 : close_brace], ln


def split_top_level_args(arg_str: str) -> List[str]:
    """Split a comma-separated argument string respecting nested delimiters and quotes."""
    parts: List[str] = []
    cur: List[str] = []
    depth_paren = depth_brack = depth_brace = 0
    i = 0
    n = len(arg_str)
    while i < n:
        c = arg_str[i]
        if c in ('"', "'", "`"):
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
            i += 1
            continue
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

    app_err_re = re.compile(r"\bAppError::([a-z_]+)\s*\(")
    json_code_re = re.compile(r'"code"\s*:\s*"([A-Z][A-Z0-9_]+)"')
    vtf_re = re.compile(r"\bvalidate_text_field\s*\(")
    pg_uniq_re = re.compile(r"\bmap_pg_unique_or_db\s*\(")
    tuple_code_re = re.compile(r'=>\s*\(\s*"([A-Z][A-Z0-9_]+)"\s*,')
    struct_code_re = re.compile(r'\bcode\s*:\s*"([A-Z][A-Z0-9_]+)"')

    for rel in C1_BACKEND_FILES:
        p = ROOT / rel
        raw = p.read_text(encoding="utf-8")
        cleaned = strip_rust_cfg_test(raw)

        # 1. AppError::<ctor>(...)
        for m in app_err_re.finditer(cleaned):
            ctor = m.group(1)
            open_idx = m.end() - 1
            close_idx = find_balanced_span(cleaned, open_idx, "(", ")")
            if close_idx == -1:
                continue
            args = split_top_level_args(cleaned[open_idx + 1 : close_idx])
            code_arg = ""
            if ctor == "service_unavailable" and len(args) >= 2:
                code_arg = args[1]
            elif args:
                code_arg = args[0]
            cm = re.search(r'"([A-Z][A-Z0-9_]+)"', code_arg)
            if cm:
                ln = line_number_at(cleaned, m.start())
                record(cm.group(1), rel, ln)
                if rel.endswith("/auth.rs") and ctor in ("unauthorized", "forbidden"):
                    auth_401_403_codes.setdefault(cm.group(1), ln)

        # 2. "code": "CODE" in json!({...})
        for m in json_code_re.finditer(cleaned):
            record(m.group(1), rel, line_number_at(cleaned, m.start()))

        # 3. validate_text_field(..., "CODE")
        for m in vtf_re.finditer(cleaned):
            open_idx = m.end() - 1
            close_idx = find_balanced_span(cleaned, open_idx, "(", ")")
            if close_idx == -1:
                continue
            args = split_top_level_args(cleaned[open_idx + 1 : close_idx])
            if args:
                cm = re.search(r'"([A-Z][A-Z0-9_]+)"', args[-1])
                if cm:
                    record(cm.group(1), rel, line_number_at(cleaned, m.start()))

        # 3b. map_pg_unique_or_db(e, "CODE", msg)
        for m in pg_uniq_re.finditer(cleaned):
            open_idx = m.end() - 1
            close_idx = find_balanced_span(cleaned, open_idx, "(", ")")
            if close_idx == -1:
                continue
            args = split_top_level_args(cleaned[open_idx + 1 : close_idx])
            if len(args) >= 2:
                cm = re.search(r'"([A-Z][A-Z0-9_]+)"', args[1])
                if cm:
                    record(cm.group(1), rel, line_number_at(cleaned, m.start()))

        # 4. http_error.rs JsonRejection match arms `=> ("CODE", ...)`
        if rel.endswith("/http_error.rs"):
            for m in tuple_code_re.finditer(cleaned):
                record(m.group(1), rel, line_number_at(cleaned, m.start()))
            # Also handle match arm with bare tuple `( "CODE", ... )` inside `match rej`
            for m in re.finditer(r'_\s*=>\s*\(\s*"([A-Z][A-Z0-9_]+)"', cleaned):
                record(m.group(1), rel, line_number_at(cleaned, m.start()))
            for m in re.finditer(r'AppError::bad_request\s*\(\s*"([A-Z][A-Z0-9_]+)"', cleaned):
                record(m.group(1), rel, line_number_at(cleaned, m.start()))

        # 5. Struct literal `code: "CODE"`
        for m in struct_code_re.finditer(cleaned):
            record(m.group(1), rel, line_number_at(cleaned, m.start()))

    client_rel = "frontend/src/api/client.ts"
    client_src = (ROOT / client_rel).read_text(encoding="utf-8")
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
# C2: API routes & Vite proxy contract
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


def parse_backend_routes() -> List[Tuple[str, str, int]]:
    lib_rel = "backend/crates/apicloud-server/src/lib.rs"
    cleaned = strip_rust_cfg_test((ROOT / lib_rel).read_text(encoding="utf-8"))
    routes: List[Tuple[str, str, int]] = []
    method_re = re.compile(r"(?:^|[.\s:(])(get|post|put|delete|patch|head|options|any)\s*\(")
    for m in re.finditer(r"\.route\s*\(", cleaned):
        open_idx = m.end() - 1
        close_idx = find_balanced_span(cleaned, open_idx, "(", ")")
        if close_idx == -1:
            continue
        args = split_top_level_args(cleaned[open_idx + 1 : close_idx])
        if len(args) < 2:
            continue
        pm = re.match(r'^"([^"]+)"$', args[0])
        if not pm:
            continue
        route_path = pm.group(1)
        handler_expr = args[1]
        ln = line_number_at(cleaned, m.start())
        methods = [mm.group(1).upper() for mm in method_re.finditer(handler_expr)]
        if not methods:
            continue
        for meth in sorted(set(methods)):
            routes.append((meth, route_path, ln))
    return routes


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
    routes = parse_backend_routes()
    compiled = [
        (meth, rpath, ln, axum_path_to_regex(rpath))
        for meth, rpath, ln in routes
    ]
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
        rel = rel_path(ts_file)
        for m in call_re.finditer(text):
            fn_name = m.group(1)
            # Skip function declarations (`function apiFetch` / `function prefetchPrivate`)
            prefix = text[max(0, m.start() - 20) : m.start()]
            if re.search(r"\bfunction\s*$", prefix):
                continue
            open_idx = m.end() - 1
            close_idx = find_balanced_span(text, open_idx, "(", ")")
            if close_idx == -1:
                continue
            args = split_top_level_args(text[open_idx + 1 : close_idx])
            ln = line_number_at(text, m.start())
            if fn_name == "apiFetch":
                if not args:
                    continue
                fe_path = normalize_fe_path(args[0])
                method = extract_http_method_from_opts(args[1]) if len(args) >= 2 else "GET"
            else:  # prefetchPrivate(qc, key, path, ...)
                if len(args) < 3:
                    continue
                fe_path = normalize_fe_path(args[2])
                method = "GET"
            if fe_path is None:
                continue

            # Check query-string variable suffix glued right onto path template (e.g. `/api/...PARAM` from `${qs}`)
            # If template ended directly with `${...}` after an endpoint segment, allow stripping trailing `PARAM` only if exact fails
            hits = [
                (rm, rp)
                for rm, rp, _rln, cre in compiled
                if (rm == method or rm == "ANY") and cre.match(fe_path)
            ]
            if not hits and fe_path.endswith("PARAM"):
                trimmed = fe_path[:-5]
                if trimmed and not trimmed.endswith("/"):
                    hits = [
                        (rm, rp)
                        for rm, rp, _rln, cre in compiled
                        if (rm == method or rm == "ANY") and cre.match(trimmed)
                    ]
            if not hits:
                errors.append(
                    f"C2 {rel}:{ln} calls '{method} {fe_path}' which matches no route in {lib_rel}"
                )
            else:
                for rm, rp in hits:
                    matched_backend.add(f"{rm} {rp}")

    # Backend /api/v1/* routes not consumed by frontend
    for meth, rpath, ln in routes:
        if not rpath.startswith("/api/v1/"):
            continue
        key = f"{meth} {rpath}"
        if key not in matched_backend and key not in C2_BACKEND_UNCONSUMED_ALLOWLIST:
            errors.append(
                f"C2 {lib_rel}:{ln} exposes '/api/v1' route '{key}' not called by frontend and not in allowlist"
            )

    # Vite server.proxy keys must be valid backend routes or prefixes
    vite_rel = "frontend/vite.config.ts"
    vite_src = (ROOT / vite_rel).read_text(encoding="utf-8")
    proxy_m = re.search(r"\bproxy\s*:\s*\{", vite_src)
    if not proxy_m:
        errors.append(f"C2 {vite_rel}:1 missing server.proxy configuration")
    else:
        p_open = proxy_m.end() - 1
        p_close = find_balanced_span(vite_src, p_open, "{", "}")
        p_body = vite_src[p_open + 1 : p_close]
        p_offset = p_open + 1
        all_paths = [rp for _m, rp, _l in routes]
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

    # Workspace Cargo.toml version == frontend/package.json version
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
    brace_close = find_balanced_span(src, brace_open, "{", "}")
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
    """Replace TS line/block comments with spaces while preserving line numbers and strings."""
    n = len(src)
    out: List[str] = []
    i = 0
    while i < n:
        ch = src[i]
        nxt = src[i + 1] if i + 1 < n else ""
        if ch in ('"', "'", "`"):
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
        out.append(ch)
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


def find_ts_interface_span(cleaned_src: str, type_name: str) -> Optional[Tuple[int, int, int]]:
    """Return `(decl_line, open_brace_idx, close_brace_idx)` for `interface <name>[<...>][extends ...] { ... }`
    or `type <name>[<...>] = { ... }`."""
    n = len(cleaned_src)

    # 1. `interface <Name>[<...>][extends ...] { ... }`
    for m in re.finditer(rf"\b(?:export\s+)?interface\s+{re.escape(type_name)}\b", cleaned_src):
        i = m.end()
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
        if open_idx != -1:
            close_idx = find_balanced_span(cleaned_src, open_idx, "{", "}")
            if close_idx != -1:
                return line_number_at(cleaned_src, m.start()), open_idx, close_idx

    # 2. `type <Name>[<...>] = { ... }` (also allows leading `(` around `{ ... }`)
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
        i += 1
        while i < n and cleaned_src[i] in (" ", "\t", "\r", "\n", "("):
            i += 1
        if i < n and cleaned_src[i] == "{":
            close_idx = find_balanced_span(cleaned_src, i, "{", "}")
            if close_idx != -1:
                return line_number_at(cleaned_src, m.start()), i, close_idx

    return None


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


def _extract_ts_nested_fields_from_type_expr(
    cleaned_src: str,
    start_idx: int,
    end_idx: int,
    seen_ifaces: Set[str],
) -> Optional[Dict[str, int]]:
    """Extract nested object fields from a complete TS member type expression.

    Handles inline `{ ... }`, `null | { ... }`, `({ ... })`, `Base & { ... }`,
    utility wrappers (`Partial<T>`, `Required<T>`, `Readonly<T>`), and local
    `interface` / `type` object alias references while ignoring arrays (`T[]`, `Array<T>`).
    """
    branches = _split_ts_top_level_union_intersection(cleaned_src, start_idx, end_idx)
    if not branches:
        return None

    combined: Dict[str, int] = {}
    found_object = False

    for b_start, b_end in branches:
        # Trim surrounding whitespace and redundant outer parentheses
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

        # Re-split if unwrapping outer parentheses exposed top-level `|` or `&`
        inner_branches = _split_ts_top_level_union_intersection(cleaned_src, b_start, b_end)
        if len(inner_branches) > 1:
            sub = _extract_ts_nested_fields_from_type_expr(cleaned_src, b_start, b_end, seen_ifaces)
            if sub is not None:
                found_object = True
                combined.update(sub)
            continue

        # 1. Inline object literal `{ ... }` spanning the entire branch
        if cleaned_src[b_start] == "{":
            sub_close = find_balanced_span(cleaned_src, b_start, "{", "}")
            if sub_close == b_end - 1:
                sub_members = parse_ts_object_members(cleaned_src, b_start, sub_close, seen_ifaces)
                found_object = True
                combined.update({k: ln for k, (ln, _child) in sub_members.items()})
                continue

        # 2. Utility wrappers `Partial<...>`, `Required<...>`, `Readonly<...>`
        wrap_m = re.match(r"(Partial|Required|Readonly)\s*<", branch_txt)
        if wrap_m:
            angle_start = b_start + wrap_m.end() - 1
            angle_after = _skip_ts_balanced_angles(cleaned_src, angle_start, b_end)
            if angle_after == b_end:
                sub = _extract_ts_nested_fields_from_type_expr(
                    cleaned_src, angle_start + 1, angle_after - 1, seen_ifaces
                )
                if sub is not None:
                    found_object = True
                    combined.update(sub)
                continue

        # 3. Direct reference to a local `interface` or `type` object alias (not an array `T[]`)
        if re.fullmatch(r"[A-Z][A-Za-z0-9_]*", branch_txt) and branch_txt not in seen_ifaces:
            ref_span = find_ts_interface_span(cleaned_src, branch_txt)
            if ref_span is not None:
                _rln, ropen, rclose = ref_span
                sub_members = parse_ts_object_members(
                    cleaned_src, ropen, rclose, seen_ifaces | {branch_txt}
                )
                found_object = True
                combined.update({k: ln for k, (ln, _child) in sub_members.items()})

    return combined if found_object else None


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


def check_c5_runtime_settings_and_log_level() -> List[str]:
    errors: List[str] = []
    cfg_rel = "backend/crates/apicloud-core/src/config.rs"
    cfg_cleaned = strip_rust_cfg_test((ROOT / cfg_rel).read_text(encoding="utf-8"))

    admin_rel = "backend/crates/apicloud-server/src/routes/admin_routes.rs"
    admin_cleaned = strip_rust_cfg_test((ROOT / admin_rel).read_text(encoding="utf-8"))

    try:
        sanitize_body, _ = extract_rust_fn_body(cfg_cleaned, "sanitize_clamped")
        validate_body, _ = extract_rust_fn_body(admin_cleaned, "validate_runtime_settings")
        validate_sched_body, _ = extract_rust_fn_body(admin_cleaned, "validate_scheduler_settings")
    except ValueError as exc:
        return [f"C5 {exc}"]

    # Remove trailing `s.sanitize_clamped();` so validate_runtime_settings check is non-vacuous
    validate_explicit = re.sub(r"\bs\.sanitize_clamped\s*\(\s*\)\s*;?", "", validate_body)
    validate_combined = validate_explicit + "\n" + validate_sched_body

    local_structs = set(re.findall(r"\bpub\s+struct\s+([A-Z][A-Za-z0-9_]*)\s*\{", cfg_cleaned))
    top_fields = parse_rust_struct_fields(cfg_cleaned, "RuntimeSettings")

    fields_to_check: List[Tuple[str, str, int]] = []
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
        elif ftype != "bool":
            fields_to_check.append((f"RuntimeSettings.{fname}", fname, fln))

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

    # Bidirectional RuntimeSettings (config.rs) <-> RuntimeSettingsResponse (frontend/src/types.ts) field coverage
    types_rel = "frontend/src/types.ts"
    types_cleaned = strip_ts_comments_keep_newlines((ROOT / types_rel).read_text(encoding="utf-8"))
    ts_span = find_ts_interface_span(types_cleaned, "RuntimeSettingsResponse")
    if ts_span is None:
        errors.append(f"C5 {types_rel}:1 could not locate interface RuntimeSettingsResponse")
    else:
        ts_iface_ln, ts_open, ts_close = ts_span
        ts_members = parse_ts_object_members(
            types_cleaned, ts_open, ts_close, {"RuntimeSettingsResponse"}
        )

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

    # log_level enum alignment between config.rs and AdminSettingsLogsPage.tsx
    lvl_m = re.search(
        r'matches!\s*\(\s*lvl\.as_str\(\)\s*,\s*([^)]+)\)',
        sanitize_body,
    )
    if not lvl_m:
        errors.append(f"C5 {cfg_rel}:1 could not parse log_level matches! allowlist in sanitize_clamped()")
        return errors
    backend_levels = re.findall(r'"([a-z]+)"', lvl_m.group(1))

    page_rel = "frontend/src/pages/AdminSettingsLogsPage.tsx"
    page_src = (ROOT / page_rel).read_text(encoding="utf-8")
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
        ("C2 API routes & Vite proxy contract", check_c2_routes_and_proxy),
        ("C3 Environment variables three-way alignment", check_c3_env_alignment),
        ("C4 Versions, Node & crawler policy alignment", check_c4_versions_and_policies),
        ("C5 RuntimeSettings & log_level enum alignment", check_c5_runtime_settings_and_log_level),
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
