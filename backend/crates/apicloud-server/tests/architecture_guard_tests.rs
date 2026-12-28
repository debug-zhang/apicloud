//! Hard static architecture invariants (G1..G10) covering the Rust backend workspace.
//! Every rule runs as an independent `#[test]` and reports exact `relative/path:line` locations.

use std::path::{Path, PathBuf};

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(|p| p.parent())
        .and_then(|p| p.parent())
        .expect("workspace repo root")
        .to_path_buf()
}

fn rel_path(path: &Path) -> String {
    path.strip_prefix(repo_root())
        .unwrap_or(path)
        .to_string_lossy()
        .replace('\\', "/")
}

fn collect_files_with_ext(dir: &Path, ext: &str, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let p = entry.path();
        if p.is_dir() {
            collect_files_with_ext(&p, ext, out);
        } else if p.extension().and_then(|e| e.to_str()) == Some(ext) {
            out.push(p);
        }
    }
}

fn collect_crate_src_rs_files() -> Vec<PathBuf> {
    let crates_dir = repo_root().join("backend/crates");
    let mut files = Vec::new();
    for entry in std::fs::read_dir(&crates_dir)
        .expect("read backend/crates")
        .flatten()
    {
        let src_dir = entry.path().join("src");
        if src_dir.is_dir() {
            collect_files_with_ext(&src_dir, "rs", &mut files);
        }
    }
    files.sort();
    files
}

fn is_test_only_file(rel: &str) -> bool {
    rel.contains("/src/tests/") || rel.ends_with("/tests.rs") || rel.ends_with("/test_support.rs")
}

// =============================================================================
// Shared brace- & literal-aware Rust lexical scanner (reused from infra_runtime_tests.rs)
// =============================================================================

#[derive(Default)]
struct RustBraceLexerState {
    in_string: bool,
    raw_string_hashes: Option<usize>,
    block_comment_depth: usize,
}

fn scan_line_code_braces(line: &str, st: &mut RustBraceLexerState) -> (i32, i32, bool) {
    let bytes = line.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    let mut opens = 0i32;
    let mut closes = 0i32;
    let mut last_code_byte: Option<u8> = None;

    while i < len {
        if st.block_comment_depth > 0 {
            if i + 1 < len && bytes[i] == b'/' && bytes[i + 1] == b'*' {
                st.block_comment_depth += 1;
                i += 2;
            } else if i + 1 < len && bytes[i] == b'*' && bytes[i + 1] == b'/' {
                st.block_comment_depth -= 1;
                i += 2;
            } else {
                i += 1;
            }
            continue;
        }

        if let Some(hashes) = st.raw_string_hashes {
            if bytes[i] == b'"' {
                let mut matched = 0usize;
                while matched < hashes && i + 1 + matched < len && bytes[i + 1 + matched] == b'#' {
                    matched += 1;
                }
                if matched == hashes {
                    st.raw_string_hashes = None;
                    i += 1 + hashes;
                    continue;
                }
            }
            i += 1;
            continue;
        }

        if st.in_string {
            if bytes[i] == b'\\' {
                i = (i + 2).min(len);
                continue;
            }
            if bytes[i] == b'"' {
                st.in_string = false;
            }
            i += 1;
            continue;
        }

        if i + 1 < len && bytes[i] == b'/' && bytes[i + 1] == b'/' {
            break;
        }
        if i + 1 < len && bytes[i] == b'/' && bytes[i + 1] == b'*' {
            st.block_comment_depth = 1;
            i += 2;
            continue;
        }

        let raw_start = if bytes[i] == b'r' {
            Some(i + 1)
        } else if (bytes[i] == b'b' || bytes[i] == b'c') && i + 1 < len && bytes[i + 1] == b'r' {
            Some(i + 2)
        } else {
            None
        };
        if let Some(mut j) = raw_start {
            let prev_is_ident =
                i > 0 && (bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_');
            if !prev_is_ident {
                let mut hashes = 0usize;
                while j < len && bytes[j] == b'#' {
                    hashes += 1;
                    j += 1;
                }
                if j < len && bytes[j] == b'"' {
                    st.raw_string_hashes = Some(hashes);
                    last_code_byte = Some(b'"');
                    i = j + 1;
                    continue;
                }
            }
        }

        if bytes[i] == b'"' {
            st.in_string = true;
            last_code_byte = Some(b'"');
            i += 1;
            continue;
        }

        let char_quote_idx = if bytes[i] == b'\'' {
            Some(i)
        } else if bytes[i] == b'b'
            && i + 1 < len
            && bytes[i + 1] == b'\''
            && !(i > 0 && (bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_'))
        {
            Some(i + 1)
        } else {
            None
        };
        if let Some(q) = char_quote_idx {
            if q + 1 < len && bytes[q + 1] == b'\\' {
                let mut k = q + 2;
                if k < len {
                    k += 1;
                }
                while k < len && bytes[k] != b'\'' {
                    k += 1;
                }
                if k < len && bytes[k] == b'\'' {
                    last_code_byte = Some(b'\'');
                    i = k + 1;
                    continue;
                }
            } else if q + 1 < len {
                let rest = &line[q + 1..];
                if let Some(ch) = rest.chars().next() {
                    let next_idx = q + 1 + ch.len_utf8();
                    if next_idx < len && bytes[next_idx] == b'\'' {
                        last_code_byte = Some(b'\'');
                        i = next_idx + 1;
                        continue;
                    }
                }
            }
        }

        match bytes[i] {
            b'{' => {
                opens += 1;
                last_code_byte = Some(b'{');
            }
            b'}' => {
                closes += 1;
                last_code_byte = Some(b'}');
            }
            b if !b.is_ascii_whitespace() => {
                last_code_byte = Some(b);
            }
            _ => {}
        }
        i += 1;
    }

    (opens, closes, last_code_byte == Some(b';'))
}

/// Partition lines into `(1-indexed line_no, line, is_test_line)`.
fn split_rust_non_test_lines(content: &str) -> Vec<(usize, &str, bool)> {
    let mut out = Vec::new();
    let mut pending_cfg_test = false;
    let mut in_cfg_test = false;
    let mut brace_depth: i32 = 0;
    let mut lex = RustBraceLexerState::default();

    for (idx, line) in content.lines().enumerate() {
        let trimmed = line.trim();
        let was_outside_multiline =
            !lex.in_string && lex.raw_string_hashes.is_none() && lex.block_comment_depth == 0;
        let (opens, closes, ends_semi) = scan_line_code_braces(line, &mut lex);

        if !in_cfg_test && was_outside_multiline && trimmed.starts_with("#[cfg(test)]") {
            pending_cfg_test = true;
            if ends_semi && opens == 0 {
                pending_cfg_test = false;
            }
            out.push((idx + 1, line, true));
            continue;
        }

        if pending_cfg_test {
            out.push((idx + 1, line, true));
            if opens > 0 {
                in_cfg_test = true;
                pending_cfg_test = false;
                brace_depth = opens - closes;
                if brace_depth <= 0 {
                    in_cfg_test = false;
                    brace_depth = 0;
                }
            } else if ends_semi {
                pending_cfg_test = false;
            }
            continue;
        }

        if in_cfg_test {
            out.push((idx + 1, line, true));
            brace_depth += opens - closes;
            if brace_depth <= 0 {
                in_cfg_test = false;
                brace_depth = 0;
            }
            continue;
        }

        out.push((idx + 1, line, false));
    }

    out
}

/// Strip `//` line comments and `/* ... */` block comments on a non-test line slice
/// while preserving string literals untouched (for SQL/Lua literal inspection).
fn extract_non_test_source(content: &str) -> String {
    let mut s = String::with_capacity(content.len());
    for (_, line, is_test) in split_rust_non_test_lines(content) {
        if !is_test {
            s.push_str(line);
        }
        s.push('\n');
    }
    s
}

/// Extract Rust string literals (normal `"..."` and raw `r#"..."#`) from source with starting 1-based line number.
fn extract_string_literals(src: &str) -> Vec<(usize, String)> {
    let bytes = src.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    let mut line = 1usize;
    let mut out = Vec::new();
    let mut block_comment = 0usize;

    while i < len {
        if block_comment > 0 {
            if bytes[i] == b'\n' {
                line += 1;
                i += 1;
            } else if i + 1 < len && bytes[i] == b'/' && bytes[i + 1] == b'*' {
                block_comment += 1;
                i += 2;
            } else if i + 1 < len && bytes[i] == b'*' && bytes[i + 1] == b'/' {
                block_comment -= 1;
                i += 2;
            } else {
                i += 1;
            }
            continue;
        }

        if i + 1 < len && bytes[i] == b'/' && bytes[i + 1] == b'/' {
            while i < len && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if i + 1 < len && bytes[i] == b'/' && bytes[i + 1] == b'*' {
            block_comment = 1;
            i += 2;
            continue;
        }

        let raw_start = if bytes[i] == b'r' {
            Some(i + 1)
        } else if (bytes[i] == b'b' || bytes[i] == b'c') && i + 1 < len && bytes[i + 1] == b'r' {
            Some(i + 2)
        } else {
            None
        };
        if let Some(mut j) = raw_start {
            let prev_is_ident =
                i > 0 && (bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_');
            if !prev_is_ident {
                let mut hashes = 0usize;
                while j < len && bytes[j] == b'#' {
                    hashes += 1;
                    j += 1;
                }
                if j < len && bytes[j] == b'"' {
                    let start_line = line;
                    let content_start = j + 1;
                    let mut k = content_start;
                    let mut found_end = None;
                    while k < len {
                        if bytes[k] == b'\n' {
                            line += 1;
                        }
                        if bytes[k] == b'"' {
                            let mut matched = 0usize;
                            while matched < hashes
                                && k + 1 + matched < len
                                && bytes[k + 1 + matched] == b'#'
                            {
                                matched += 1;
                            }
                            if matched == hashes {
                                found_end = Some(k);
                                i = k + 1 + hashes;
                                break;
                            }
                        }
                        k += 1;
                    }
                    if let Some(end) = found_end {
                        out.push((start_line, src[content_start..end].to_string()));
                        continue;
                    }
                    break;
                }
            }
        }

        if bytes[i] == b'"' {
            let start_line = line;
            let content_start = i + 1;
            let mut k = content_start;
            while k < len {
                if bytes[k] == b'\\' {
                    if k + 1 < len && bytes[k + 1] == b'\n' {
                        line += 1;
                    }
                    k = (k + 2).min(len);
                    continue;
                }
                if bytes[k] == b'\n' {
                    line += 1;
                }
                if bytes[k] == b'"' {
                    out.push((start_line, src[content_start..k].to_string()));
                    i = k + 1;
                    break;
                }
                k += 1;
            }
            if k >= len {
                break;
            }
            continue;
        }

        if bytes[i] == b'\n' {
            line += 1;
        }
        i += 1;
    }

    out
}

/// Extract function spans `(fn_name, start_line, body_text)` from non-test Rust source.
fn extract_fn_bodies(src: &str) -> Vec<(String, usize, String)> {
    let lines: Vec<&str> = src.lines().collect();
    let mut fns = Vec::new();
    let mut lex = RustBraceLexerState::default();
    let mut i = 0usize;
    let mut brace_depth: i32 = 0;

    while i < lines.len() {
        let line = lines[i];
        let trimmed = line.trim();
        let outside_lit =
            !lex.in_string && lex.raw_string_hashes.is_none() && lex.block_comment_depth == 0;
        let starts_fn = outside_lit
            && (trimmed.starts_with("fn ")
                || trimmed.starts_with("pub fn ")
                || trimmed.starts_with("pub(crate) fn ")
                || trimmed.starts_with("async fn ")
                || trimmed.starts_with("pub async fn ")
                || trimmed.starts_with("pub(crate) async fn "));

        if starts_fn {
            let fn_name = trimmed
                .split("fn ")
                .nth(1)
                .and_then(|rest| rest.split(['(', '<', ' ']).next())
                .unwrap_or("unknown")
                .to_string();
            let start_line = i + 1;
            let fn_base_depth = brace_depth;
            let mut local_lex = lex_clone(&lex);
            let mut j = i;
            let mut entered_body = false;
            let mut cur_depth = fn_base_depth;
            let mut body = String::new();
            while j < lines.len() {
                let (o, c, semi) = scan_line_code_braces(lines[j], &mut local_lex);
                body.push_str(lines[j]);
                body.push('\n');
                cur_depth += o - c;
                if o > 0 && cur_depth > fn_base_depth {
                    entered_body = true;
                }
                if !entered_body && semi && o == 0 {
                    break;
                }
                if entered_body && cur_depth <= fn_base_depth {
                    fns.push((fn_name, start_line, body));
                    break;
                }
                j += 1;
            }
        }

        let (o, c, _) = scan_line_code_braces(line, &mut lex);
        brace_depth += o - c;
        i += 1;
    }
    fns
}

fn lex_clone(st: &RustBraceLexerState) -> RustBraceLexerState {
    RustBraceLexerState {
        in_string: st.in_string,
        raw_string_hashes: st.raw_string_hashes,
        block_comment_depth: st.block_comment_depth,
    }
}

fn is_ident_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn contains_word(hay: &str, word: &str) -> bool {
    let hb = hay.as_bytes();
    let wb = word.as_bytes();
    if wb.is_empty() || hb.len() < wb.len() {
        return false;
    }
    let mut i = 0usize;
    while i + wb.len() <= hb.len() {
        if &hb[i..i + wb.len()] == wb {
            let left_ok = i == 0 || !is_ident_char(hb[i - 1]);
            let right_ok = i + wb.len() == hb.len() || !is_ident_char(hb[i + wb.len()]);
            if left_ok && right_ok {
                return true;
            }
        }
        i += 1;
    }
    false
}

fn extract_struct_pub_fields(src: &str, struct_name: &str) -> Vec<String> {
    let marker = format!("pub struct {struct_name}");
    let Some(pos) = src.find(&marker) else {
        panic!("struct '{struct_name}' not found");
    };
    let after = &src[pos + marker.len()..];
    let Some(open) = after.find('{') else {
        panic!("struct '{struct_name}' opening brace not found");
    };
    let mut depth = 0i32;
    let mut end = after.len();
    for (idx, b) in after[open..].bytes().enumerate() {
        if b == b'{' {
            depth += 1;
        } else if b == b'}' {
            depth -= 1;
            if depth == 0 {
                end = open + idx;
                break;
            }
        }
    }
    let body = &after[open + 1..end];
    let mut fields = Vec::new();
    for line in body.lines() {
        let t = line.trim();
        if let Some(rest) = t.strip_prefix("pub ")
            && let Some((name, _)) = rest.split_once(':')
        {
            let name = name.trim();
            if !name.is_empty() && name.bytes().all(is_ident_char) {
                fields.push(name.to_string());
            }
        }
    }
    fields
}

/// Returns `(code_without_strings_or_comments, comment_text)` for a single Rust source line,
/// respecting string literals (so `"http://..."` never truncates code) and line comments.
fn split_code_and_comment(line: &str) -> (String, String) {
    let bytes = line.as_bytes();
    let mut code = String::with_capacity(line.len());
    let mut i = 0usize;
    let mut in_str = false;
    while i < bytes.len() {
        let b = bytes[i];
        if in_str {
            if b == b'\\' {
                i += 2;
                continue;
            }
            if b == b'"' {
                in_str = false;
            }
            code.push(' ');
            i += 1;
            continue;
        }
        if b == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'/' {
            return (code, line[i + 2..].to_string());
        }
        if b == b'"' {
            in_str = true;
            code.push(' ');
            i += 1;
            continue;
        }
        let ch = line[i..].chars().next().unwrap();
        code.push(ch);
        i += ch.len_utf8();
    }
    (code, String::new())
}

/// If `src[i..]` starts a Rust raw string (`r#"..."#`/`br#"..."#`/`cr#"..."#`), regular string (`"..."`),
/// or char/byte literal (`'a'`/`'\''`/`'"'`/`b'"'`), return the byte index immediately after it.
fn skip_rust_literal(src: &str, i: usize) -> Option<usize> {
    let bytes = src.as_bytes();
    let len = bytes.len();
    if i >= len {
        return None;
    }
    let b = bytes[i];

    // 1. Raw string literal: r"...", r#"..."#, br#"..."#, cr#"..."#
    let raw_start = if b == b'r' {
        Some(i + 1)
    } else if (b == b'b' || b == b'c') && i + 1 < len && bytes[i + 1] == b'r' {
        Some(i + 2)
    } else {
        None
    };
    if let Some(mut j) = raw_start {
        let prev_is_ident = i > 0 && is_ident_char(bytes[i - 1]);
        if !prev_is_ident {
            let mut hashes = 0usize;
            while j < len && bytes[j] == b'#' {
                hashes += 1;
                j += 1;
            }
            if j < len && bytes[j] == b'"' {
                let mut k = j + 1;
                while k < len {
                    if bytes[k] == b'"' {
                        let mut matched = 0usize;
                        while matched < hashes
                            && k + 1 + matched < len
                            && bytes[k + 1 + matched] == b'#'
                        {
                            matched += 1;
                        }
                        if matched == hashes {
                            return Some(k + 1 + hashes);
                        }
                    }
                    k += 1;
                }
                return Some(len);
            }
        }
    }

    // 2. Normal / byte / c-string literal
    let str_quote = if b == b'"' {
        Some(i)
    } else if (b == b'b' || b == b'c')
        && i + 1 < len
        && bytes[i + 1] == b'"'
        && !(i > 0 && is_ident_char(bytes[i - 1]))
    {
        Some(i + 1)
    } else {
        None
    };
    if let Some(q) = str_quote {
        let mut k = q + 1;
        while k < len {
            if bytes[k] == b'\\' {
                k = (k + 2).min(len);
                continue;
            }
            if bytes[k] == b'"' {
                return Some(k + 1);
            }
            k += 1;
        }
        return Some(len);
    }

    // 3. Char / byte literal (avoid lifetimes like `'a`)
    let char_quote = if b == b'\'' {
        Some(i)
    } else if b == b'b'
        && i + 1 < len
        && bytes[i + 1] == b'\''
        && !(i > 0 && is_ident_char(bytes[i - 1]))
    {
        Some(i + 1)
    } else {
        None
    };
    if let Some(q) = char_quote {
        if q + 1 < len && bytes[q + 1] == b'\\' {
            let mut k = (q + 3).min(len);
            while k < len && bytes[k] != b'\'' && bytes[k] != b'\n' {
                k += 1;
            }
            if k < len && bytes[k] == b'\'' {
                return Some(k + 1);
            }
        } else if q + 1 < len
            && let Some(ch) = src[q + 1..].chars().next()
        {
            let next_idx = q + 1 + ch.len_utf8();
            if next_idx < len && bytes[next_idx] == b'\'' {
                return Some(next_idx + 1);
            }
        }
    }

    None
}

/// Strip Rust `//` line comments and `/* ... */` block comments outside string, raw-string,
/// and char/byte literals while keeping newlines intact for accurate line numbers.
fn strip_rust_comments(src: &str) -> String {
    let bytes = src.as_bytes();
    let len = bytes.len();
    let mut out = String::with_capacity(len);
    let mut i = 0usize;
    let mut block_depth = 0usize;
    while i < len {
        let b = bytes[i];
        if block_depth > 0 {
            if b == b'/' && i + 1 < len && bytes[i + 1] == b'*' {
                block_depth += 1;
                i += 2;
                continue;
            }
            if b == b'*' && i + 1 < len && bytes[i + 1] == b'/' {
                block_depth -= 1;
                i += 2;
                continue;
            }
            if b == b'\n' {
                out.push('\n');
            }
            i += 1;
            continue;
        }
        if b == b'/' && i + 1 < len && bytes[i + 1] == b'/' {
            i += 2;
            while i < len && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if b == b'/' && i + 1 < len && bytes[i + 1] == b'*' {
            block_depth = 1;
            i += 2;
            continue;
        }
        if let Some(end) = skip_rust_literal(src, i) {
            out.push_str(&src[i..end]);
            i = end;
            continue;
        }
        let ch = src[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

// =============================================================================
// G1: No APICLOUD_ALLOW_PRIVATE_UPSTREAM & strict env::var whitelist
// =============================================================================
#[test]
fn g1_no_private_upstream_bypass_and_env_var_whitelist() {
    let allowed_env_paths = [
        "backend/crates/apicloud-core/src/config.rs",
        "backend/crates/apicloud-db/src/partitions.rs",
        "backend/crates/apicloud-server/src/main.rs",
        "backend/crates/apicloud-server/src/lib.rs",
        "backend/crates/apicloud-server/src/auth.rs",
    ];
    let forbidden_env_paths = [
        "backend/crates/apicloud-server/src/state.rs",
        "backend/crates/apicloud-openai/src/oauth.rs",
    ];
    let mut violations = Vec::new();

    for file in collect_crate_src_rs_files() {
        let rel = rel_path(&file);
        if is_test_only_file(&rel) {
            continue;
        }
        let content = std::fs::read_to_string(&file).expect("read rs");
        for (line_no, line, is_test) in split_rust_non_test_lines(&content) {
            if is_test {
                continue;
            }
            let (code, _comment) = split_code_and_comment(line);
            if line.contains("APICLOUD_ALLOW_PRIVATE_UPSTREAM")
                || line.contains("allow_private_upstream_for_tests")
            {
                violations.push(format!("{rel}:{line_no}: forbidden private upstream bypass"));
            }
            let uses_env_var = code.contains("std::env::var")
                || code.contains("env::var")
                || code.contains("std::env::vars")
                || code.contains("env::vars")
                || code.contains("use std::env::{") && code.contains("var");
            if uses_env_var {
                if forbidden_env_paths.contains(&rel.as_str()) {
                    violations.push(format!(
                        "{rel}:{line_no}: env::var strictly forbidden in {rel}"
                    ));
                } else if !allowed_env_paths.contains(&rel.as_str()) {
                    violations.push(format!(
                        "{rel}:{line_no}: env::var outside whitelist {allowed_env_paths:?}"
                    ));
                }
            }
        }
    }

    assert!(
        violations.is_empty(),
        "G1 violations:\n{}",
        violations.join("\n")
    );
}

// =============================================================================
// G2: Client-facing AppError messages must never interpolate raw error `e`
// =============================================================================
#[test]
fn g2_no_raw_error_leak_in_client_app_error_messages() {
    let routes_dir = repo_root().join("backend/crates/apicloud-server/src/routes");
    let mut files = Vec::new();
    collect_files_with_ext(&routes_dir, "rs", &mut files);
    let openai_src_dir = repo_root().join("backend/crates/apicloud-openai/src");
    collect_files_with_ext(&openai_src_dir, "rs", &mut files);
    let repos_rs = repo_root().join("backend/crates/apicloud-db/src/repos.rs");
    if repos_rs.exists() {
        files.push(repos_rs);
    }
    files.retain(|f| !is_test_only_file(&rel_path(f)));
    files.sort();

    let constructors = [
        "AppError::bad_request(",
        "AppError::unauthorized(",
        "AppError::forbidden(",
        "AppError::not_found(",
        "AppError::conflict(",
        "AppError::service_unavailable(",
        "AppError::rate_limited(",
        "AppError::bad_gateway(",
        "AppError::gateway_timeout(",
        "AppError::upstream_service_unavailable(",
        "AppError::upstream_rate_limited(",
    ];
    let mut violations = Vec::new();

    for file in files {
        let rel = rel_path(&file);
        let content = std::fs::read_to_string(&file).expect("read route rs");
        let src = extract_non_test_source(&content);
        let src_lines: Vec<&str> = src.lines().collect();
        for ctor in constructors {
            let mut offset = 0usize;
            while let Some(pos) = src[offset..].find(ctor) {
                let abs = offset + pos;
                let line_idx = src[..abs].bytes().filter(|&b| b == b'\n').count();
                let line_no = line_idx + 1;
                let args_start = abs + ctor.len();
                let mut depth = 1i32;
                let mut end = args_start;
                let mut in_str = false;
                let mut escaped = false;
                for (k, ch) in src[args_start..].char_indices() {
                    if in_str {
                        if escaped {
                            escaped = false;
                        } else if ch == '\\' {
                            escaped = true;
                        } else if ch == '"' {
                            in_str = false;
                        }
                        continue;
                    }
                    if ch == '"' {
                        in_str = true;
                    } else if ch == '(' {
                        depth += 1;
                    } else if ch == ')' {
                        depth -= 1;
                        if depth == 0 {
                            end = args_start + k;
                            break;
                        }
                    }
                }
                let args = &src[args_start..end];
                let end_line_idx = src[..end].bytes().filter(|&b| b == b'\n').count();
                let has_safe_marker = src_lines
                    .get(line_idx.saturating_sub(1)..=end_line_idx.min(src_lines.len() - 1))
                    .map(|slice| {
                        slice
                            .iter()
                            .any(|l| split_code_and_comment(l).1.contains("SAFE-CLIENT-ERR:"))
                    })
                    .unwrap_or(false);
                let leaks_raw = args.contains("e.to_string()")
                    || args.contains("err.to_string()")
                    || args.contains("{e}")
                    || args.contains("{e:")
                    || args.contains("{err}")
                    || args.contains("{err:")
                    || args.contains("{error}")
                    || args.contains("{error:")
                    || args.contains("{_e}");
                if !has_safe_marker && leaks_raw {
                    violations.push(format!(
                        "{rel}:{line_no}: raw error leaked in {ctor}...): {}",
                        args.trim().replace('\n', " ")
                    ));
                }
                offset = end.saturating_add(1).min(src.len());
                if offset >= src.len() {
                    break;
                }
            }
        }
    }

    assert!(
        violations.is_empty(),
        "G2 violations:\n{}",
        violations.join("\n")
    );
}

// =============================================================================
// G3: Forwarded IP/Host/Proto headers require peer_is_trusted_proxy gate
// =============================================================================
#[test]
fn g3_forwarded_headers_require_trusted_proxy_check() {
    let srv_src_dir = repo_root().join("backend/crates/apicloud-server/src");
    let mut files = Vec::new();
    collect_files_with_ext(&srv_src_dir, "rs", &mut files);
    files.sort();

    let hdrs = [
        "\"x-forwarded-for\"",
        "\"x-forwarded-host\"",
        "\"x-forwarded-proto\"",
        "\"x-real-ip\"",
        "\"cf-connecting-ip\"",
    ];
    let mut violations = Vec::new();

    for file in files {
        let rel = rel_path(&file);
        if is_test_only_file(&rel) {
            continue;
        }
        let content = std::fs::read_to_string(&file).expect("read server rs");
        let src = strip_rust_comments(&extract_non_test_source(&content));

        for (fn_name, start_line, body) in extract_fn_bodies(&src) {
            let body_lower = body.to_ascii_lowercase();
            let reads_fwd = hdrs.iter().any(|h| body_lower.contains(h));
            if reads_fwd && !body.contains("peer_is_trusted_proxy") {
                violations.push(format!(
                    "{rel}:{start_line}: fn `{fn_name}` reads forwarded header without peer_is_trusted_proxy check"
                ));
            }
            if rel.ends_with("/auth.rs") && fn_name == "peer_is_trusted_proxy_with_cidrs" {
                let compact: String = body.chars().filter(|c| !c.is_whitespace()).collect();
                if compact.contains("None=>true")
                    || compact.contains("None=>{true}")
                    || compact.contains("_=>true")
                    || compact.contains("_=>{true}")
                {
                    violations.push(format!(
                        "{rel}:{start_line}: peer_is_trusted_proxy_with_cidrs must fail closed for None/wildcard peer"
                    ));
                }
            }
        }
    }

    assert!(
        violations.is_empty(),
        "G3 violations:\n{}",
        violations.join("\n")
    );
}

// =============================================================================
// G4: Partitioned table SQL queries with lower time bound must include upper bound
// =============================================================================
#[test]
fn g4_partitioned_sql_queries_require_bounded_time_window() {
    let routes_dir = repo_root().join("backend/crates/apicloud-server/src/routes");
    let mut files = Vec::new();
    collect_files_with_ext(&routes_dir, "rs", &mut files);
    let repos_rs = repo_root().join("backend/crates/apicloud-db/src/repos.rs");
    if repos_rs.exists() {
        files.push(repos_rs);
    }
    files.sort();

    let mut violations = Vec::new();
    for file in files {
        let rel = rel_path(&file);
        let content = std::fs::read_to_string(&file).expect("read route rs");
        let src = extract_non_test_source(&content);
        for (line_no, lit) in extract_string_literals(&src) {
            let low = lit.to_ascii_lowercase();
            if (low.contains("usage_logs") || low.contains("ops_error_logs"))
                && low.contains("created_at >=")
                && !(low.contains("created_at <=") || low.contains("created_at <"))
            {
                violations.push(format!(
                    "{rel}:{line_no}: SQL literal queries usage_logs/ops_error_logs with `created_at >=` but lacks upper bound (`created_at <=` or `created_at <`)"
                ));
            }
            if low.contains("usage_rollups_hourly")
                && low.contains("hour_bucket >=")
                && !(low.contains("hour_bucket <=") || low.contains("hour_bucket <"))
            {
                violations.push(format!(
                    "{rel}:{line_no}: SQL literal queries usage_rollups_hourly with `hour_bucket >=` but lacks upper bound (`hour_bucket <=` or `hour_bucket <`)"
                ));
            }
        }
    }

    assert!(
        violations.is_empty(),
        "G4 violations:\n{}",
        violations.join("\n")
    );
}

// =============================================================================
// G5: Lua unpack pagination, INCR+EXPIRE TTL self-heal, and LazyLock scripts in routes
// =============================================================================
fn check_lua_source(label: &str, lua: &str, violations: &mut Vec<String>) {
    // 1. Forbid single-argument unpack(ident)
    let bytes = lua.as_bytes();
    let mut idx = 0usize;
    while let Some(pos) = lua[idx..].find("unpack(") {
        let abs = idx + pos;
        let line_no = lua[..abs].bytes().filter(|&b| b == b'\n').count() + 1;
        let prev_ok = abs == 0 || !is_ident_char(bytes[abs - 1]);
        if prev_ok {
            let args_start = abs + "unpack(".len();
            if let Some(close) = lua[args_start..].find(')') {
                let args = &lua[args_start..args_start + close];
                let comma_cnt = args.matches(',').count();
                if comma_cnt != 2 {
                    violations.push(format!(
                        "{label}:{line_no}: Lua unpack({args}) must use 3-arg pagination unpack(t, start, end)"
                    ));
                }
            }
        }
        idx = abs + "unpack(".len();
    }

    // 2. If script contains both word `INCR` and `EXPIRE` (case-insensitive per Redis Lua),
    //    require TTL < 0 self-heal OR unconditional `redis.call('EXPIRE', ...)` immediately after `INCR`.
    let lua_upper = lua.to_ascii_uppercase();
    let has_incr = contains_word(&lua_upper, "INCR");
    let has_expire = contains_word(&lua_upper, "EXPIRE");
    if has_incr && has_expire {
        let has_ttl_heal = contains_word(&lua_upper, "TTL") && lua_upper.contains("< 0");
        let non_empty_lines: Vec<&str> = lua
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty() && !l.starts_with("--"))
            .collect();
        let mut all_incr_unconditionally_expired = true;
        for (i, line) in non_empty_lines.iter().enumerate() {
            let lu = line.to_ascii_uppercase();
            if lu.contains("REDIS.CALL('INCR'") || lu.contains("REDIS.CALL(\"INCR\"") {
                let next_ok = non_empty_lines
                    .get(i + 1)
                    .map(|n| {
                        let nu = n.to_ascii_uppercase();
                        nu.starts_with("REDIS.CALL('EXPIRE'")
                            || nu.starts_with("REDIS.CALL(\"EXPIRE\"")
                    })
                    .unwrap_or(false);
                if !next_ok {
                    all_incr_unconditionally_expired = false;
                }
            }
        }
        if !has_ttl_heal && !all_incr_unconditionally_expired {
            violations.push(format!(
                "{label}: Lua script contains INCR + EXPIRE without TTL < 0 self-heal or unconditional EXPIRE"
            ));
        }
    }
}

#[test]
fn g5_lua_pagination_ttl_self_heal_and_lazylock_scripts() {
    let mut violations = Vec::new();

    // 1. Standalone .lua files
    let lua_dir = repo_root().join("backend/crates/apicloud-redis/lua");
    let mut lua_files = Vec::new();
    collect_files_with_ext(&lua_dir, "lua", &mut lua_files);
    lua_files.sort();
    assert!(!lua_files.is_empty(), "expected .lua files under {lua_dir:?}");
    for file in lua_files {
        let rel = rel_path(&file);
        let content = std::fs::read_to_string(&file).expect("read lua file");
        check_lua_source(&rel, &content, &mut violations);
    }

    // 2. Inline Lua scripts inside non-test .rs files + forbid Script::new inside route fn bodies
    for file in collect_crate_src_rs_files() {
        let rel = rel_path(&file);
        if is_test_only_file(&rel) {
            continue;
        }
        let content = std::fs::read_to_string(&file).expect("read rs");
        let src = extract_non_test_source(&content);
        for (line_no, lit) in extract_string_literals(&src) {
            if lit.contains("redis.call(") {
                check_lua_source(&format!("{rel}:{line_no}"), &lit, &mut violations);
            }
        }
        if rel.contains("/apicloud-server/src/routes/") {
            for (fn_name, start_line, body) in extract_fn_bodies(&src) {
                if body.contains("Script::new(") {
                    violations.push(format!(
                        "{rel}:{start_line}: fn `{fn_name}` constructs redis::Script::new inside a function body (must hoist to LazyLock)"
                    ));
                }
            }
        }
    }

    assert!(
        violations.is_empty(),
        "G5 violations:\n{}",
        violations.join("\n")
    );
}

// =============================================================================
// G6: No .clear() on *_sf DashMap & no reload+snapshots.load() race in same handler
// =============================================================================
#[test]
fn g6_singleflight_clear_and_reload_then_load_race_guard() {
    let mut violations = Vec::new();
    for file in collect_crate_src_rs_files() {
        let rel = rel_path(&file);
        if is_test_only_file(&rel) {
            continue;
        }
        let content = std::fs::read_to_string(&file).expect("read rs");
        for (line_no, line, is_test) in split_rust_non_test_lines(&content) {
            if is_test {
                continue;
            }
            let (code, _) = split_code_and_comment(line);
            let compact: String = code.chars().filter(|c| !c.is_whitespace()).collect();
            if compact.contains("_sf.clear()") {
                violations.push(format!(
                    "{rel}:{line_no}: forbidden `.clear()` on single-flight DashMap"
                ));
            }
        }

        if rel.contains("/apicloud-server/src/routes/") {
            let src = strip_rust_comments(&extract_non_test_source(&content));
            for (fn_name, start_line, body) in extract_fn_bodies(&src) {
                if let Some(reload_pos) = body.find("trigger_scheduler_reload_and_broadcast()") {
                    let after_reload = &body[reload_pos..];
                    if after_reload.contains("state.snapshots.load()") {
                        violations.push(format!(
                            "{rel}:{start_line}: fn `{fn_name}` calls trigger_scheduler_reload_and_broadcast() followed by state.snapshots.load() (stale read race)"
                        ));
                    }
                }
            }
        }
    }

    assert!(
        violations.is_empty(),
        "G6 violations:\n{}",
        violations.join("\n")
    );
}

// =============================================================================
// G7: Dead-field drift guard for RuntimeSettings and Snapshot structs
// =============================================================================
#[test]
fn g7_no_dead_fields_in_runtime_settings_and_snapshots() {
    const KNOWN_LEGACY_DB_COLUMNS: &[&str] = &[
        "allow_messages_dispatch",
        "messages_dispatch_model_config",
        "max_reasoning_effort",
        "max_reasoning_effort_over_limit",
        "reasoning_effort_mappings",
        "parent_account_id",
        "quota_dimension",
        "key_quota_limit",
        "key_rate_limit_5h",
        "key_rate_limit_1d",
        "key_rate_limit_7d",
        "user_email",
        "user_quota_limit_5h",
        "user_quota_limit_1d",
        "user_quota_limit_7d",
        "user_quota_limit_total",
    ];

    let config_rs =
        std::fs::read_to_string(repo_root().join("backend/crates/apicloud-core/src/config.rs"))
            .expect("read config.rs");
    let domain_rs =
        std::fs::read_to_string(repo_root().join("backend/crates/apicloud-core/src/domain.rs"))
            .expect("read domain.rs");

    let rs_fields = extract_struct_pub_fields(&config_rs, "RuntimeSettings");
    let snap_groups = [
        ("GroupSnapshot", extract_struct_pub_fields(&domain_rs, "GroupSnapshot")),
        ("AccountSnapshot", extract_struct_pub_fields(&domain_rs, "AccountSnapshot")),
        ("ApiKeyAuthSnapshot", extract_struct_pub_fields(&domain_rs, "ApiKeyAuthSnapshot")),
    ];

    let mut prod_sources = Vec::new();
    for file in collect_crate_src_rs_files() {
        let rel = rel_path(&file);
        if is_test_only_file(&rel) {
            continue;
        }
        let content = std::fs::read_to_string(&file).expect("read rs");
        let src = extract_non_test_source(&content);
        prod_sources.push((rel, src));
    }

    let mut violations = Vec::new();

    for field in &rs_fields {
        let used = prod_sources.iter().any(|(rel, src)| {
            if rel.ends_with("/apicloud-core/src/config.rs") {
                // Must appear outside its single struct declaration line
                let dot_ref = format!(".{field}");
                src.contains(&dot_ref)
            } else {
                contains_word(src, field)
            }
        });
        if !used {
            violations.push(format!(
                "backend/crates/apicloud-core/src/config.rs: RuntimeSettings.{field} is never referenced in non-test production code"
            ));
        }
    }

    let mut seen_legacy_used = Vec::new();
    for (sname, fields) in &snap_groups {
        for field in fields {
            let dot_pat = format!(".{field}");
            let used_outside_domain_repos = prod_sources.iter().any(|(rel, src)| {
                if rel.ends_with("/domain.rs") || rel.ends_with("/repos.rs") {
                    return false;
                }
                let mut offset = 0usize;
                while let Some(pos) = src[offset..].find(&dot_pat) {
                    let abs = offset + pos;
                    let after = abs + dot_pat.len();
                    let right_ok =
                        after == src.len() || !is_ident_char(src.as_bytes()[after]);
                    if right_ok {
                        return true;
                    }
                    offset = after;
                }
                false
            });
            if KNOWN_LEGACY_DB_COLUMNS.contains(&field.as_str()) {
                if used_outside_domain_repos {
                    seen_legacy_used.push(format!("{sname}.{field}"));
                }
                continue;
            }
            if !used_outside_domain_repos {
                violations.push(format!(
                    "backend/crates/apicloud-core/src/domain.rs: {sname}.{field} has no `.{field}` reference outside domain.rs/repos.rs"
                ));
            }
        }
    }

    assert!(
        seen_legacy_used.is_empty(),
        "G7 shrink-only allowlist drift: these fields are now used and must be removed from KNOWN_LEGACY_DB_COLUMNS: {seen_legacy_used:?}"
    );
    assert!(
        violations.is_empty(),
        "G7 violations:\n{}",
        violations.join("\n")
    );
}

// =============================================================================
// G8: Test hygiene — no conditional `.exists()` / `!allow_private` skips & no bare fixed sleep
// =============================================================================
#[test]
fn g8_test_hygiene_no_conditional_skips_or_bare_sleeps() {
    let mut files = Vec::new();
    let tests_dir = repo_root().join("backend/crates/apicloud-server/tests");
    collect_files_with_ext(&tests_dir, "rs", &mut files);
    files.extend(collect_crate_src_rs_files());
    files.sort();

    // Explicit shrink-only (file, line) legacy allowlist for untouched files/mock handlers outside Step 4 ownership.
    // Any new bare sleep anywhere (even in these same files) fails G8 immediately.
    let legacy_sleep_allowlist: &[(&str, usize, &str)] = &[
        ("backend/crates/apicloud-openai/src/tests/ws_tests.rs", 319, "mock WS handler latency"),
        ("backend/crates/apicloud-openai/src/tests/ws_tests.rs", 331, "mock WS handler latency"),
        ("backend/crates/apicloud-openai/src/tests/ws_tests.rs", 495, "mock WS handler latency"),
        ("backend/crates/apicloud-server/tests/gw_datapath_fault_tests.rs", 693, "MockAction::JsonOk delay_ms"),
        ("backend/crates/apicloud-server/tests/gw_datapath_fault_tests.rs", 713, "MockAction::Raw delay_ms"),
        ("backend/crates/apicloud-server/tests/gw_datapath_fault_tests.rs", 738, "MockAction::Sse abort delay"),
        ("backend/crates/apicloud-server/tests/gw_datapath_fault_tests.rs", 814, "MockAction delay_ms"),
        ("backend/crates/apicloud-server/tests/gw_datapath_fault_tests.rs", 830, "MockAction delay_ms"),
        ("backend/crates/apicloud-server/tests/redis_db_anomaly_tests.rs", 1215, "untouched legacy waiter settle yield"),
    ];
    let mut matched_allowlist = std::collections::HashSet::new();

    let mut violations = Vec::new();
    for file in files {
        let rel = rel_path(&file);
        if rel.ends_with("/architecture_guard_tests.rs") {
            continue;
        }
        let is_in_tests_dir =
            rel.contains("/tests/") || rel.ends_with("/tests.rs");
        let content = std::fs::read_to_string(&file).expect("read rs");
        let lines: Vec<&str> = content.lines().collect();
        let tagged = split_rust_non_test_lines(&content);
        let mut brace_depth: i32 = 0;
        let mut loop_depths: Vec<i32> = Vec::new();
        let mut lex = RustBraceLexerState::default();

        for (idx, (line_no, line, is_cfg_test)) in tagged.iter().enumerate() {
            let (opens, closes, _) = scan_line_code_braces(line, &mut lex);
            let in_test_scope = is_in_tests_dir || *is_cfg_test;
            let (code_only, comment_text) = split_code_and_comment(line);
            let trimmed_code = code_only.trim();

            if in_test_scope {
                if (contains_word(&code_only, "for")
                    || contains_word(&code_only, "while")
                    || contains_word(&code_only, "loop"))
                    && opens > closes
                {
                    loop_depths.push(brace_depth + opens - closes);
                }

                // 1. Conditional skip via `if ...exists() { ... assert!/return`
                if trimmed_code.starts_with("if ") && trimmed_code.contains(".exists()") {
                    let window = lines[idx..(idx + 5).min(lines.len())].join("\n");
                    if window.contains("assert!")
                        || window.contains("assert_eq!")
                        || window.contains("assert_ne!")
                        || window.contains("return;")
                        || window.contains("return ;")
                    {
                        violations.push(format!(
                            "{rel}:{line_no}: conditional `.exists()` skip around assertion/return"
                        ));
                    }
                }

                // 2. Conditional skip via `if !allow_private`
                if trimmed_code.contains("if !allow_private") {
                    violations.push(format!(
                        "{rel}:{line_no}: forbidden `if !allow_private` conditional skip"
                    ));
                }

                // 3. Bare non-loop `tokio::time::sleep(` without adjacent `// POLL-LOOP` or `// MOCK-LATENCY` comment
                if code_only.contains("tokio::time::sleep(") && loop_depths.is_empty() {
                    let prev_comment = if idx > 0 {
                        split_code_and_comment(lines[idx - 1]).1
                    } else {
                        String::new()
                    };
                    let annotated = comment_text.contains("POLL-LOOP")
                        || comment_text.contains("MOCK-LATENCY")
                        || prev_comment.contains("POLL-LOOP")
                        || prev_comment.contains("MOCK-LATENCY");
                    let allowlisted = legacy_sleep_allowlist
                        .iter()
                        .position(|(p, ln, _)| *p == rel && *ln == *line_no);
                    if let Some(pos) = allowlisted {
                        matched_allowlist.insert(pos);
                    } else if !annotated {
                        violations.push(format!(
                            "{rel}:{line_no}: bare fixed `tokio::time::sleep` without adjacent `// POLL-LOOP` or `// MOCK-LATENCY` comment"
                        ));
                    }
                }
            }

            brace_depth += opens - closes;
            while let Some(&d) = loop_depths.last() {
                if brace_depth < d {
                    loop_depths.pop();
                } else {
                    break;
                }
            }
        }
    }

    assert_eq!(
        matched_allowlist.len(),
        legacy_sleep_allowlist.len(),
        "G8 shrink-only allowlist contains stale entries that can be removed"
    );

    assert!(
        violations.is_empty(),
        "G8 violations:\n{}",
        violations.join("\n")
    );
}

// =============================================================================
// Shared balanced-delimiter helpers for G9 & G10 (expects comment-stripped Rust)
// =============================================================================

fn find_balanced_rust_delimiter(src: &str, open_idx: usize, open_ch: u8, close_ch: u8) -> Option<usize> {
    let bytes = src.as_bytes();
    let len = bytes.len();
    if open_idx >= len || bytes[open_idx] != open_ch {
        return None;
    }
    let mut depth = 0i32;
    let mut i = open_idx;
    while i < len {
        if let Some(end) = skip_rust_literal(src, i) {
            i = end;
            continue;
        }
        let b = bytes[i];
        if b == open_ch {
            depth += 1;
        } else if b == close_ch {
            depth -= 1;
            if depth == 0 {
                return Some(i);
            }
        }
        i += 1;
    }
    None
}

fn split_top_level_rust_args(args_str: &str) -> Vec<&str> {
    let bytes = args_str.as_bytes();
    let len = bytes.len();
    let mut parts = Vec::new();
    let mut start = 0usize;
    let mut i = 0usize;
    let mut depth_paren = 0i32;
    let mut depth_brack = 0i32;
    let mut depth_brace = 0i32;

    while i < len {
        if let Some(end) = skip_rust_literal(args_str, i) {
            i = end;
            continue;
        }
        match bytes[i] {
            b'(' => depth_paren += 1,
            b')' => depth_paren -= 1,
            b'[' => depth_brack += 1,
            b']' => depth_brack -= 1,
            b'{' => depth_brace += 1,
            b'}' => depth_brace -= 1,
            b',' if depth_paren == 0 && depth_brack == 0 && depth_brace == 0 => {
                parts.push(args_str[start..i].trim());
                start = i + 1;
            }
            _ => {}
        }
        i += 1;
    }
    let tail = args_str[start..].trim();
    if !tail.is_empty() {
        parts.push(tail);
    }
    parts
}

/// Extract `(1-based start_line, inner_block_slice)` for every `tokio::select! { ... }`.
fn extract_tokio_select_blocks(src: &str) -> Vec<(usize, &str)> {
    let mut blocks = Vec::new();
    let needle = "tokio::select!";
    let mut offset = 0usize;
    while let Some(pos) = src[offset..].find(needle) {
        let abs = offset + pos;
        let after = abs + needle.len();
        let rest = &src[after..];
        let ws_len = rest.len() - rest.trim_start().len();
        let open_idx = after + ws_len;
        if let Some(close_idx) = find_balanced_rust_delimiter(src, open_idx, b'{', b'}') {
            let line_no = src[..abs].bytes().filter(|&b| b == b'\n').count() + 1;
            blocks.push((line_no, &src[open_idx + 1..close_idx]));
            offset = close_idx + 1;
        } else {
            offset = after;
        }
    }
    blocks
}

/// Split a `tokio::select!` block body into top-level `(line_offset, header_before_arrow, arm_body)`.
fn parse_select_arms(block: &str) -> Vec<(usize, &str, &str)> {
    let bytes = block.as_bytes();
    let len = bytes.len();
    let mut arms = Vec::new();
    let mut i = 0usize;

    while i < len {
        while i < len && (bytes[i].is_ascii_whitespace() || bytes[i] == b',') {
            i += 1;
        }
        if i >= len {
            break;
        }
        // Skip optional `biased;` directive
        if block[i..].starts_with("biased") {
            let after_kw = i + "biased".len();
            if after_kw < len
                && !is_ident_char(bytes[after_kw])
                && let Some(semi) = block[after_kw..].find(';')
            {
                i = after_kw + semi + 1;
                continue;
            }
        }

        let arm_start = i;
        let line_offset = block[..arm_start].bytes().filter(|&b| b == b'\n').count();
        let mut depth_paren = 0i32;
        let mut depth_brack = 0i32;
        let mut depth_brace = 0i32;
        let mut arrow_pos = None;

        while i < len {
            if let Some(end) = skip_rust_literal(block, i) {
                i = end;
                continue;
            }
            let b = bytes[i];
            if b == b'='
                && i + 1 < len
                && bytes[i + 1] == b'>'
                && depth_paren == 0
                && depth_brack == 0
                && depth_brace == 0
            {
                arrow_pos = Some(i);
                break;
            }
            match b {
                b'(' => depth_paren += 1,
                b')' => depth_paren -= 1,
                b'[' => depth_brack += 1,
                b']' => depth_brack -= 1,
                b'{' => depth_brace += 1,
                b'}' => depth_brace -= 1,
                _ => {}
            }
            i += 1;
        }

        let Some(arrow) = arrow_pos else {
            break;
        };
        let header = block[arm_start..arrow].trim();
        let mut body_start = arrow + 2;
        while body_start < len && bytes[body_start].is_ascii_whitespace() {
            body_start += 1;
        }
        if body_start >= len {
            break;
        }

        let (arm_body, next_i) = if bytes[body_start] == b'{' {
            if let Some(close) = find_balanced_rust_delimiter(block, body_start, b'{', b'}') {
                (&block[body_start + 1..close], close + 1)
            } else {
                (&block[body_start..], len)
            }
        } else {
            let mut j = body_start;
            let mut dp = 0i32;
            let mut dbk = 0i32;
            let mut dbr = 0i32;
            while j < len {
                if let Some(end) = skip_rust_literal(block, j) {
                    j = end;
                    continue;
                }
                match bytes[j] {
                    b'(' => dp += 1,
                    b')' => dp -= 1,
                    b'[' => dbk += 1,
                    b']' => dbk -= 1,
                    b'{' => dbr += 1,
                    b'}' => dbr -= 1,
                    b',' if dp == 0 && dbk == 0 && dbr == 0 => break,
                    _ => {}
                }
                j += 1;
            }
            (&block[body_start..j], (j + 1).min(len))
        };

        arms.push((line_offset, header, arm_body));
        i = next_i;
    }

    arms
}

fn check_g9_source(rel: &str, cleaned_src: &str) -> (usize, Vec<String>) {
    let mut violations = Vec::new();
    let mut keepalive_select_count = 0usize;

    for (select_line, block) in extract_tokio_select_blocks(cleaned_src) {
        let has_keepalive = block.contains("keepalive_ticker");
        if has_keepalive {
            keepalive_select_count += 1;
        }

        for (arm_line_off, header, body) in parse_select_arms(block) {
            let arm_line = select_line + arm_line_off;

            // Rule 1: Inside a keepalive_ticker select!, forbid fixed Duration::from_* passed directly
            // into `tokio::time::timeout(..., ...next())` or `tokio::time::sleep(...)` arm future.
            if has_keepalive {
                let mut t_off = 0usize;
                while let Some(pos) = header[t_off..].find("tokio::time::timeout(") {
                    let abs = t_off + pos;
                    let open_idx = abs + "tokio::time::timeout".len();
                    if let Some(close_idx) =
                        find_balanced_rust_delimiter(header, open_idx, b'(', b')')
                    {
                        let args = split_top_level_rust_args(&header[open_idx + 1..close_idx]);
                        if args.len() >= 2 {
                            let dur_arg = args[0];
                            let fut_arg = args[1];
                            let fixed_dur = dur_arg.contains("Duration::from_secs(")
                                || dur_arg.contains("Duration::from_millis(");
                            if fixed_dur && fut_arg.contains(".next()") {
                                violations.push(format!(
                                    "{rel}:{arm_line}: keepalive select! arm passes fixed Duration directly to tokio::time::timeout(..., .next()); compute remaining budget from an Instant deadline instead"
                                ));
                            }
                        }
                        t_off = close_idx + 1;
                    } else {
                        break;
                    }
                }

                let mut s_off = 0usize;
                while let Some(pos) = header[s_off..].find("tokio::time::sleep(") {
                    let abs = s_off + pos;
                    let open_idx = abs + "tokio::time::sleep".len();
                    if let Some(close_idx) =
                        find_balanced_rust_delimiter(header, open_idx, b'(', b')')
                    {
                        let dur_arg = &header[open_idx + 1..close_idx];
                        if dur_arg.contains("Duration::from_secs(")
                            || dur_arg.contains("Duration::from_millis(")
                        {
                            violations.push(format!(
                                "{rel}:{arm_line}: keepalive select! arm passes fixed Duration directly to tokio::time::sleep(...); compute remaining budget from an Instant deadline instead"
                            ));
                        }
                        s_off = close_idx + 1;
                    } else {
                        break;
                    }
                }
            }

            // Rule 2: Forbid unguarded `shutdown_token.cancelled() => { if !client_alive { ... } }`
            // which busy-spins at 100% CPU during graceful shutdown while a client is still connected.
            if let Some(cancel_pos) = header.find("shutdown_token.cancelled()") {
                let after_cancel = &header[cancel_pos + "shutdown_token.cancelled()".len()..];
                let compact_after: String =
                    after_cancel.chars().filter(|c| !c.is_whitespace()).collect();
                let has_branch_guard = compact_after.contains(",if");
                let compact_body: String = body.chars().filter(|c| !c.is_whitespace()).collect();
                if !has_branch_guard && compact_body.contains("if!client_alive") {
                    violations.push(format!(
                        "{rel}:{arm_line}: unguarded `shutdown_token.cancelled() =>` nests `if !client_alive` inside the arm body (SIGTERM 100% CPU busy-spin); move guard to `, if !client_alive =>`"
                    ));
                }
            }
        }
    }

    (keepalive_select_count, violations)
}

// =============================================================================
// G9: Keepalive select! timeout starvation & SIGTERM shutdown branch guard
// =============================================================================
#[test]
fn g9_select_keepalive_and_shutdown_guard() {
    let gw_rel = "backend/crates/apicloud-server/src/routes/gateway_routes.rs";
    let content = std::fs::read_to_string(repo_root().join(gw_rel)).expect("read gateway_routes.rs");
    let cleaned = strip_rust_comments(&extract_non_test_source(&content));

    let (keepalive_select_count, violations) = check_g9_source(gw_rel, &cleaned);
    assert!(
        keepalive_select_count >= 2,
        "G9 non-vacuous guard: expected at least 2 keepalive_ticker tokio::select! blocks in {gw_rel}, found {keepalive_select_count}"
    );
    assert!(
        violations.is_empty(),
        "G9 violations:\n{}",
        violations.join("\n")
    );

    // Self-check non-vacuity against synthetic anti-patterns
    let bad_sample = r#"
        loop {
            tokio::select! {
                _ = keepalive_ticker.tick() => { tick(); }
                _ = state_bg.shutdown_token.cancelled() => {
                    if !client_alive {
                        break;
                    }
                }
                res = tokio::time::timeout(std::time::Duration::from_secs(300), stream.next()) => {
                    let _ = res;
                }
            }
        }
    "#;
    let (_, bad_hits) = check_g9_source("synthetic.rs", bad_sample);
    assert_eq!(
        bad_hits.len(),
        2,
        "G9 self-check must catch both fixed timeout starvation and unguarded shutdown busy-spin: {bad_hits:?}"
    );
}

/// Extract `(1-based start_line, arm_body)` for every match arm matching `UpstreamErrorAction::CapacityShed`.
/// Automatically skips `matches!(expr, UpstreamErrorAction::CapacityShed ...)` expressions (no `=>`).
fn extract_capacity_shed_match_arms(src: &str) -> Vec<(usize, &str)> {
    let needle = "UpstreamErrorAction::CapacityShed";
    let bytes = src.as_bytes();
    let len = bytes.len();
    let mut arms = Vec::new();
    let mut offset = 0usize;

    while let Some(pos) = src[offset..].find(needle) {
        let abs = offset + pos;
        let line_no = src[..abs].bytes().filter(|&b| b == b'\n').count() + 1;
        let mut i = abs + needle.len();

        // Advance through optional payload pattern (`{ .. }` / `( .. )`), `|` alternatives, or `if` guard
        // up to `=>`. Abort if we hit `,`, `;`, or `)` at depth 0 (meaning this is not a match arm).
        let mut dp = 0i32;
        let mut dbk = 0i32;
        let mut dbr = 0i32;
        let mut arrow_pos = None;
        while i < len {
            if let Some(end) = skip_rust_literal(src, i) {
                i = end;
                continue;
            }
            let b = bytes[i];
            if b == b'=' && i + 1 < len && bytes[i + 1] == b'>' && dp == 0 && dbk == 0 && dbr == 0 {
                arrow_pos = Some(i);
                break;
            }
            if (b == b',' || b == b';' || b == b')') && dp == 0 && dbk == 0 && dbr == 0 {
                break;
            }
            match b {
                b'(' => dp += 1,
                b')' => dp -= 1,
                b'[' => dbk += 1,
                b']' => dbk -= 1,
                b'{' => dbr += 1,
                b'}' => dbr -= 1,
                _ => {}
            }
            i += 1;
        }

        let Some(arrow) = arrow_pos else {
            offset = abs + needle.len();
            continue;
        };

        let mut body_start = arrow + 2;
        while body_start < len && bytes[body_start].is_ascii_whitespace() {
            body_start += 1;
        }
        if body_start >= len {
            break;
        }

        if bytes[body_start] == b'{' {
            if let Some(close) = find_balanced_rust_delimiter(src, body_start, b'{', b'}') {
                arms.push((line_no, &src[body_start + 1..close]));
                offset = close + 1;
                continue;
            }
            break;
        }

        // Single-expression match arm up to top-level `,` or enclosing `}`
        let mut j = body_start;
        let mut e_dp = 0i32;
        let mut e_dbk = 0i32;
        let mut e_dbr = 0i32;
        while j < len {
            if let Some(end) = skip_rust_literal(src, j) {
                j = end;
                continue;
            }
            let c = bytes[j];
            if (c == b',' || c == b'}') && e_dp == 0 && e_dbk == 0 && e_dbr == 0 {
                break;
            }
            match c {
                b'(' => e_dp += 1,
                b')' => e_dp -= 1,
                b'[' => e_dbk += 1,
                b']' => e_dbk -= 1,
                b'{' => e_dbr += 1,
                b'}' => e_dbr -= 1,
                _ => {}
            }
            j += 1;
        }
        arms.push((line_no, &src[body_start..j]));
        offset = j;
    }

    arms
}

fn check_g10_h2_fn_body(rel: &str, start_line: usize, fn_body: &str, violations: &mut Vec<String>) {
    // 1. Direct bare `.contains("h2")`, `.contains("reset")`, `.contains("stream error")`
    for forbidden_call in [
        ".contains(\"h2\")",
        ".contains(\"reset\")",
        ".contains(\"stream error\")",
    ] {
        if fn_body.contains(forbidden_call) {
            violations.push(format!(
                "{rel}:{start_line}: `is_h2_protocol_error` contains forbidden bare substring check `{forbidden_call}`"
            ));
        }
    }

    // 2. Also block putting bare `"h2"` or `"reset"` into keyword arrays checked via `.any(|kw| lower.contains(kw))`
    for (lit_line, lit) in extract_string_literals(fn_body) {
        let low = lit.to_ascii_lowercase();
        if low == "h2" || low == "reset" {
            violations.push(format!(
                "{rel}:{}: `is_h2_protocol_error` uses bare keyword literal `\"{lit}\"` (risks matching oauth2 / tcp reset)",
                start_line + lit_line.saturating_sub(1)
            ));
        }
    }

    // 3. Ensure `"stream error"` only appears inside a balanced `contains_delimited_h2_token(...)` call
    let mut delimited_spans: Vec<(usize, usize)> = Vec::new();
    let call_name = "contains_delimited_h2_token";
    let fn_bytes = fn_body.as_bytes();
    let mut c_off = 0usize;
    while let Some(pos) = fn_body[c_off..].find(call_name) {
        let abs = c_off + pos;
        let prev_ok = abs == 0 || !is_ident_char(fn_bytes[abs - 1]);
        let after = abs + call_name.len();
        let next_ok = after == fn_bytes.len() || !is_ident_char(fn_bytes[after]);
        if prev_ok && next_ok {
            let rest = &fn_body[after..];
            let ws_len = rest.len() - rest.trim_start().len();
            let open_idx = after + ws_len;
            if let Some(close_idx) = find_balanced_rust_delimiter(fn_body, open_idx, b'(', b')') {
                delimited_spans.push((open_idx + 1, close_idx));
                c_off = close_idx + 1;
                continue;
            }
        }
        c_off = after;
    }

    let mut off = 0usize;
    let tok = "\"stream error\"";
    while let Some(pos) = fn_body[off..].find(tok) {
        let abs = off + pos;
        let tok_end = abs + tok.len();
        let line_no = start_line + fn_body[..abs].bytes().filter(|&b| b == b'\n').count();
        let delimited = delimited_spans
            .iter()
            .any(|&(s, e)| abs >= s && tok_end <= e);
        if !delimited {
            violations.push(format!(
                "{rel}:{line_no}: `is_h2_protocol_error` uses undelimited `\"stream error\"` outside `contains_delimited_h2_token(...)`"
            ));
        }
        off = tok_end;
    }
}

// =============================================================================
// G10: CapacityShed isolation, H2 protocol error strictness & legacy beta header ban
// =============================================================================
#[test]
fn g10_capacity_shed_isolation_and_protocol_headers() {
    let mut violations = Vec::new();

    let gw_rel = "backend/crates/apicloud-server/src/routes/gateway_routes.rs";
    let gw_raw = std::fs::read_to_string(repo_root().join(gw_rel)).expect("read gateway_routes.rs");
    let gw_cleaned = strip_rust_comments(&extract_non_test_source(&gw_raw));

    // 1. Forbid deprecated `"responses=experimental"` in non-test gateway_routes.rs & apicloud-openai/src
    let mut header_scan_files = vec![repo_root().join(gw_rel)];
    collect_files_with_ext(
        &repo_root().join("backend/crates/apicloud-openai/src"),
        "rs",
        &mut header_scan_files,
    );
    header_scan_files.retain(|f| !is_test_only_file(&rel_path(f)));
    header_scan_files.sort();

    for file in header_scan_files {
        let rel = rel_path(&file);
        let raw = std::fs::read_to_string(&file).expect("read rs");
        let cleaned = strip_rust_comments(&extract_non_test_source(&raw));
        for (lit_line, lit) in extract_string_literals(&cleaned) {
            if lit.to_ascii_lowercase().contains("responses=experimental") {
                violations.push(format!(
                    "{rel}:{lit_line}: deprecated `responses=experimental` header literal must not be reintroduced in non-test code"
                ));
            }
        }
    }

    // 2. Inspect `is_h2_protocol_error` body for bare substring regressions
    let mut found_h2_fn = false;
    for (fn_name, start_line, body) in extract_fn_bodies(&gw_cleaned) {
        if fn_name == "is_h2_protocol_error" {
            found_h2_fn = true;
            check_g10_h2_fn_body(gw_rel, start_line, &body, &mut violations);
        }
    }
    assert!(
        found_h2_fn,
        "G10 non-vacuous guard: `is_h2_protocol_error` not found in {gw_rel}"
    );

    // 3. Inspect every `UpstreamErrorAction::CapacityShed` match arm in gateway_routes.rs
    let cs_arms = extract_capacity_shed_match_arms(&gw_cleaned);
    assert!(
        cs_arms.len() >= 5,
        "G10 non-vacuous guard: expected at least 5 UpstreamErrorAction::CapacityShed match arms in {gw_rel}, found {}",
        cs_arms.len()
    );
    let forbidden_cs_calls = [
        "set_account_overload",
        "set_account_rate_limited",
        "set_account_temp_unschedulable",
        "set_account_error",
        "record_overload",
        "record_error",
        "record_stream_timeout",
        "record_forbidden_403",
        "trigger_scheduler_reload_and_broadcast",
    ];
    for (arm_line, arm_body) in cs_arms {
        for forbidden in forbidden_cs_calls {
            if contains_word(arm_body, forbidden) {
                violations.push(format!(
                    "{gw_rel}:{arm_line}: UpstreamErrorAction::CapacityShed arm must never call `{forbidden}`"
                ));
            }
        }
    }

    assert!(
        violations.is_empty(),
        "G10 violations:\n{}",
        violations.join("\n")
    );

    // Self-check non-vacuity & nested-call acceptance against synthetic fixtures
    let mut good_h2_hits = Vec::new();
    check_g10_h2_fn_body(
        "synthetic_ok.rs",
        1,
        r#"fn is_h2_protocol_error(s: &str) -> bool { contains_delimited_h2_token(&s.to_ascii_lowercase(), "stream error") }"#,
        &mut good_h2_hits,
    );
    assert!(
        good_h2_hits.is_empty(),
        "G10 self-check must accept nested call in first arg of contains_delimited_h2_token: {good_h2_hits:?}"
    );

    let mut bad_h2_hits = Vec::new();
    check_g10_h2_fn_body(
        "synthetic.rs",
        1,
        r#"fn is_h2_protocol_error(s: &str) -> bool { s.contains("h2") || s.contains("reset") || s.contains("stream error") }"#,
        &mut bad_h2_hits,
    );
    assert!(
        bad_h2_hits.len() >= 3,
        "G10 self-check must catch bare h2/reset/stream error checks: {bad_h2_hits:?}"
    );

    let bad_cs_src = r#"
        match action {
            UpstreamErrorAction::CapacityShed { .. } => {
                let _ = state.ewma.record_overload(acc.id);
                state.ewma.record_error(acc.id);
                let _ = state.ewma.record_stream_timeout(acc.id);
                let _ = state.ewma.record_forbidden_403(acc.id);
                let _ = set_account_overload(&state.db, acc.id, until).await;
                let _ = set_account_rate_limited(&state.db, acc.id, until).await;
                let _ = set_account_temp_unschedulable(&state.db, acc.id, until, "x").await;
                let _ = set_account_error(&state.db, acc.id, "err").await;
                state.trigger_scheduler_reload_and_broadcast();
            }
            _ => {}
        }
    "#;
    let bad_arms = extract_capacity_shed_match_arms(bad_cs_src);
    assert_eq!(bad_arms.len(), 1);
    for forbidden in forbidden_cs_calls {
        assert!(
            contains_word(bad_arms[0].1, forbidden),
            "G10 self-check must detect `{forbidden}` inside CapacityShed arm"
        );
    }
}
