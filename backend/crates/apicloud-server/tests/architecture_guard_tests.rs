//! Hard static architecture invariants (G1..G16) covering the Rust backend workspace.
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

fn strip_comments_and_strings_for_attr_check(line: &str) -> String {
    let bytes = line.as_bytes();
    let mut out = String::with_capacity(line.len());
    let mut i = 0usize;
    let mut in_str = false;
    while i < bytes.len() {
        if in_str {
            if bytes[i] == b'\\' {
                i += 2;
                continue;
            }
            if bytes[i] == b'"' {
                in_str = false;
            }
            i += 1;
            continue;
        }
        if bytes[i] == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'/' {
            break;
        }
        if bytes[i] == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'*' {
            i += 2;
            while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                i += 1;
            }
            i = (i + 2).min(bytes.len());
            continue;
        }
        if bytes[i] == b'"' {
            in_str = true;
            i += 1;
            continue;
        }
        out.push(bytes[i] as char);
        i += 1;
    }
    out
}

/// Partition lines into `(1-indexed line_no, line, is_test_line)`.
fn split_rust_non_test_lines(content: &str) -> Vec<(usize, &str, bool)> {
    let mut out = Vec::new();
    let mut pending_cfg_test = false;
    let mut in_cfg_test = false;
    let mut brace_depth: i32 = 0;
    let mut lex = RustBraceLexerState::default();

    for (idx, line) in content.lines().enumerate() {
        let was_outside_multiline =
            !lex.in_string && lex.raw_string_hashes.is_none() && lex.block_comment_depth == 0;
        let (opens, closes, ends_semi) = scan_line_code_braces(line, &mut lex);

        let is_cfg_test_attr = {
            let code_only = strip_comments_and_strings_for_attr_check(line);
            let compact: String = code_only.chars().filter(|c| !c.is_ascii_whitespace()).collect();
            compact.contains("#[cfg(test)]")
        };
        if !in_cfg_test && was_outside_multiline && is_cfg_test_attr {
            if opens > 0 {
                pending_cfg_test = false;
                brace_depth = opens - closes;
                if brace_depth > 0 {
                    in_cfg_test = true;
                } else {
                    in_cfg_test = false;
                    brace_depth = 0;
                }
            } else {
                pending_cfg_test = !ends_semi;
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
/// reusing `skip_rust_literal` (handling char `'\"'`, byte `b'\"'`, raw `r#"..."#`, and normal
/// `"..."` literals) so literals never corrupt string state or truncate code at `//`.
fn split_code_and_comment(line: &str) -> (String, String) {
    let bytes = line.as_bytes();
    let mut code = String::with_capacity(line.len());
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'/' {
            return (code, line[i + 2..].to_string());
        }
        if let Some(end) = skip_rust_literal(line, i) {
            code.push_str(&" ".repeat(end - i));
            i = end;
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

    // Self-check: char literal `'"'` and raw string `r#"http://..."#` must not corrupt code/comment split
    let (code_q, cmt_q) = split_code_and_comment(r#"let q = '"'; let _ = env::var("X"); // note"#);
    assert!(
        code_q.contains("env::var") && cmt_q.trim() == "note",
        "split_code_and_comment must handle char literal '\"': code={code_q:?}, cmt={cmt_q:?}"
    );
    let (code_r, cmt_r) = split_code_and_comment(r###"let u = r#"http://example.com"#; let _ = env::var("Y"); // raw"###);
    assert!(
        code_r.contains("env::var") && cmt_r.trim() == "raw",
        "split_code_and_comment must handle raw strings: code={code_r:?}, cmt={cmt_r:?}"
    );
}

// =============================================================================
// G2+: Client-facing AppError messages must never interpolate raw error `e`
//      (covers full workspace src, AppError::Api/quota_exceeded, positional {}
//       and single-hop local variable leaks)
// =============================================================================
fn is_raw_error_ident(ident: &str) -> bool {
    matches!(ident, "e" | "err" | "error" | "_e")
}

fn contains_raw_err_to_string(expr: &str) -> bool {
    for var in ["e", "err", "error", "_e"] {
        let pat = format!("{var}.to_string()");
        let mut off = 0usize;
        while let Some(pos) = expr[off..].find(&pat) {
            let abs = off + pos;
            let left_ok = abs == 0 || !is_ident_char(expr.as_bytes()[abs - 1]);
            if left_ok {
                return true;
            }
            off = abs + pat.len();
        }
    }
    false
}

fn has_positional_placeholder(fmt: &str) -> bool {
    let bytes = fmt.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'{' {
            if i + 1 < bytes.len() && bytes[i + 1] == b'{' {
                i += 2;
                continue;
            }
            if let Some(rel_end) = fmt[i + 1..].find('}') {
                let inner = &fmt[i + 1..i + 1 + rel_end];
                let is_numeric_pos = !inner.is_empty() && inner.bytes().all(|b| b.is_ascii_digit());
                let is_numeric_with_spec = inner
                    .split_once(':')
                    .is_some_and(|(idx, _)| !idx.is_empty() && idx.bytes().all(|b| b.is_ascii_digit()));
                if inner.is_empty()
                    || inner.starts_with(':')
                    || is_numeric_pos
                    || is_numeric_with_spec
                {
                    return true;
                }
                i = i + 1 + rel_end + 1;
                continue;
            }
        } else if bytes[i] == b'}' && i + 1 < bytes.len() && bytes[i + 1] == b'}' {
            i += 2;
            continue;
        }
        i += 1;
    }
    false
}

fn arg_references_raw_error(arg: &str) -> bool {
    let t = arg.trim();
    if t.is_empty() {
        return false;
    }
    let stripped = t.trim_start_matches('&').trim_start_matches("mut ").trim();
    if is_raw_error_ident(stripped) {
        return true;
    }
    if contains_raw_err_to_string(t) {
        return true;
    }
    // Check simple wrappers like `e.as_ref()`, `format!("{e}")`, `&*err`, `?err`
    for var in ["e", "err", "error", "_e"] {
        let dot_ref = format!("{var}.");
        if stripped.starts_with(&dot_ref)
            && !stripped.starts_with(&format!("{var}.code"))
            && !stripped.starts_with(&format!("{var}.status"))
        {
            return true;
        }
    }
    stripped.contains("format!(") && expr_leaks_raw_error(stripped)
}

fn expr_leaks_raw_error(expr: &str) -> bool {
    if contains_raw_err_to_string(expr) {
        return true;
    }
    for (_, lit) in extract_string_literals(expr) {
        if lit.contains("{e}")
            || lit.contains("{e:")
            || lit.contains("{err}")
            || lit.contains("{err:")
            || lit.contains("{error}")
            || lit.contains("{error:")
            || lit.contains("{_e}")
            || lit.contains("{_e:")
        {
            return true;
        }
    }
    // Inspect `format!(...)` calls for positional `{}` / `{:?}` bound to raw error args
    let needle = "format!(";
    let bytes = expr.as_bytes();
    let mut off = 0usize;
    while let Some(pos) = expr[off..].find(needle) {
        let abs = off + pos;
        let left_ok = abs == 0 || !is_ident_char(bytes[abs - 1]);
        if left_ok {
            let open_idx = abs + "format!".len();
            if let Some(close_idx) = find_balanced_rust_delimiter(expr, open_idx, b'(', b')') {
                let parts = split_top_level_rust_args(&expr[open_idx + 1..close_idx]);
                if parts.len() >= 2 {
                    let fmt_lits = extract_string_literals(parts[0]);
                    if fmt_lits
                        .iter()
                        .any(|(_, s)| has_positional_placeholder(s))
                        && parts[1..].iter().any(|arg| arg_references_raw_error(arg))
                    {
                        return true;
                    }
                }
                off = close_idx + 1;
                continue;
            }
        }
        off = abs + needle.len();
    }
    false
}

fn has_safe_client_err_marker(src_lines: &[&str], start_idx: usize, end_idx: usize) -> bool {
    if src_lines.is_empty() {
        return false;
    }
    let lo = start_idx.saturating_sub(1);
    let hi = end_idx.min(src_lines.len() - 1);
    if lo > hi {
        return false;
    }
    src_lines[lo..=hi]
        .iter()
        .any(|l| split_code_and_comment(l).1.contains("SAFE-CLIENT-ERR:"))
}

/// Remove `.map_err(...)` balanced call segments from a `let` RHS when the expression
/// unwraps with `?` (the bound variable receives the `Ok` value, never the mapped `Err`).
fn strip_map_err_calls(expr: &str) -> String {
    let mut out = String::with_capacity(expr.len());
    let needle = ".map_err(";
    let mut i = 0usize;
    while let Some(rel) = expr[i..].find(needle) {
        let abs = i + rel;
        out.push_str(&expr[i..abs]);
        let open_idx = abs + ".map_err".len();
        if let Some(close_idx) = find_balanced_rust_delimiter(expr, open_idx, b'(', b')') {
            i = close_idx + 1;
        } else {
            out.push_str(&expr[abs..abs + needle.len()]);
            i = abs + needle.len();
        }
    }
    out.push_str(&expr[i..]);
    out
}

/// Remove string literals from `src`, replacing each with spaces (for code-token matching).
fn strip_string_literals_to_spaces(src: &str) -> String {
    let mut out = String::with_capacity(src.len());
    let bytes = src.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if (bytes[i] == b'"'
            || ((bytes[i] == b'r' || bytes[i] == b'b' || bytes[i] == b'c')
                && (i == 0 || !is_ident_char(bytes[i - 1]))))
            && let Some(end) = skip_rust_literal(src, i)
            && bytes[i..end].contains(&b'"')
        {
            out.push(' ');
            i = end;
            continue;
        }
        let ch = src[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn args_use_tainted_local(args: &str, name: &str) -> bool {
    let code_only = strip_string_literals_to_spaces(args);
    if contains_word(&code_only, name) {
        return true;
    }
    let brace_exact = format!("{{{name}}}");
    let brace_fmt = format!("{{{name}:");
    for (_, lit) in extract_string_literals(args) {
        if lit.contains(&brace_exact) || lit.contains(&brace_fmt) {
            return true;
        }
    }
    false
}

fn collect_tainted_err_locals(
    cleaned_fn: &str,
    fn_start_line: usize,
    src_lines: &[&str],
) -> Vec<(usize, usize, String, bool)> {
    // Returns `(decl_end_byte, scope_end_byte, var_name, is_tainted)` in declaration order.
    let mut events = Vec::new();
    let bytes = cleaned_fn.as_bytes();
    let len = bytes.len();
    let mut scope_ends: Vec<usize> = Vec::new();
    let mut i = 0usize;
    while i < len {
        if let Some(end) = skip_rust_literal(cleaned_fn, i) {
            i = end;
            continue;
        }
        if bytes[i] == b'{' {
            if let Some(close) = find_balanced_rust_delimiter(cleaned_fn, i, b'{', b'}') {
                scope_ends.push(close);
            }
            i += 1;
            continue;
        }
        if bytes[i] == b'}' {
            if scope_ends.last().copied() == Some(i) {
                scope_ends.pop();
            }
            i += 1;
            continue;
        }
        if cleaned_fn[i..].starts_with("let") {
            let left_ok = i == 0 || !is_ident_char(bytes[i - 1]);
            let after_let = i + 3;
            let right_ok = after_let < len && bytes[after_let].is_ascii_whitespace();
            if left_ok && right_ok {
                let mut k = after_let;
                while k < len && bytes[k].is_ascii_whitespace() {
                    k += 1;
                }
                if cleaned_fn[k..].starts_with("mut")
                    && k + 3 < len
                    && bytes[k + 3].is_ascii_whitespace()
                {
                    k += 3;
                    while k < len && bytes[k].is_ascii_whitespace() {
                        k += 1;
                    }
                }
                let name_start = k;
                while k < len && is_ident_char(bytes[k]) {
                    k += 1;
                }
                let var_name = &cleaned_fn[name_start..k];
                if !var_name.is_empty() && var_name != "_" {
                    // Find `=` before `;` at depth 0
                    let mut j = k;
                    let mut dp = 0i32;
                    let mut dbk = 0i32;
                    let mut dbr = 0i32;
                    let mut eq_pos = None;
                    while j < len {
                        if let Some(end) = skip_rust_literal(cleaned_fn, j) {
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
                            b'=' if dp == 0 && dbk == 0 && dbr == 0 => {
                                let next_is_eq_or_gt = j + 1 < len
                                    && (bytes[j + 1] == b'=' || bytes[j + 1] == b'>');
                                if !next_is_eq_or_gt {
                                    eq_pos = Some(j);
                                }
                                break;
                            }
                            b';' if dp == 0 && dbk == 0 && dbr == 0 => break,
                            _ => {}
                        }
                        j += 1;
                    }
                    if let Some(eq) = eq_pos {
                        let mut r = eq + 1;
                        let mut rdp = 0i32;
                        let mut rdbk = 0i32;
                        let mut rdbr = 0i32;
                        while r < len {
                            if let Some(end) = skip_rust_literal(cleaned_fn, r) {
                                r = end;
                                continue;
                            }
                            match bytes[r] {
                                b'(' => rdp += 1,
                                b')' => rdp -= 1,
                                b'[' => rdbk += 1,
                                b']' => rdbk -= 1,
                                b'{' => rdbr += 1,
                                b'}' => rdbr -= 1,
                                b';' if rdp == 0 && rdbk == 0 && rdbr == 0 => break,
                                _ => {}
                            }
                            r += 1;
                        }
                        let rhs = &cleaned_fn[eq + 1..r];
                        let rhs_checked = if rhs.trim_end().ends_with('?') {
                            strip_map_err_calls(rhs)
                        } else {
                            rhs.to_string()
                        };
                        let rel_line_start = cleaned_fn[..i].bytes().filter(|&b| b == b'\n').count();
                        let rel_line_end = cleaned_fn[..r].bytes().filter(|&b| b == b'\n').count();
                        let abs_line_start_idx = fn_start_line.saturating_sub(1) + rel_line_start;
                        let abs_line_end_idx = fn_start_line.saturating_sub(1) + rel_line_end;
                        let safe = has_safe_client_err_marker(
                            src_lines,
                            abs_line_start_idx,
                            abs_line_end_idx,
                        );
                        let tainted = !safe && expr_leaks_raw_error(&rhs_checked);
                        let scope_end = scope_ends.last().copied().unwrap_or(len);
                        events.push((r, scope_end, var_name.to_string(), tainted));
                    }
                }
            }
        }
        i += 1;
    }
    events
}

fn check_g2_source(rel: &str, non_test_src: &str) -> (usize, Vec<String>) {
    let src_lines: Vec<&str> = non_test_src.lines().collect();
    let cleaned = strip_rust_comments(non_test_src);
    let mut violations = Vec::new();
    let mut ctor_hits = 0usize;

    let paren_constructors = [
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
        "AppError::quota_exceeded(",
    ];

    let fn_spans = extract_fn_spans(&cleaned);

    let check_scope = |scope_src: &str,
                       scope_start_line: usize,
                       tainted_events: &[(usize, usize, String, bool)],
                       ctor_hits: &mut usize,
                       violations: &mut Vec<String>| {
        // 1. Paren constructors
        for ctor in paren_constructors {
            let mut offset = 0usize;
            while let Some(pos) = scope_src[offset..].find(ctor) {
                let abs = offset + pos;
                let open_idx = abs + ctor.len() - 1;
                let Some(close_idx) =
                    find_balanced_rust_delimiter(scope_src, open_idx, b'(', b')')
                else {
                    offset = abs + ctor.len();
                    continue;
                };
                *ctor_hits += 1;
                let args = &scope_src[open_idx + 1..close_idx];
                let rel_start_idx = scope_src[..abs].bytes().filter(|&b| b == b'\n').count();
                let rel_end_idx = scope_src[..close_idx].bytes().filter(|&b| b == b'\n').count();
                let abs_start_idx = scope_start_line.saturating_sub(1) + rel_start_idx;
                let abs_end_idx = scope_start_line.saturating_sub(1) + rel_end_idx;
                let line_no = abs_start_idx + 1;
                if !has_safe_client_err_marker(&src_lines, abs_start_idx, abs_end_idx) {
                    let mut active_tainted: std::collections::HashSet<&str> =
                        std::collections::HashSet::new();
                    for (decl_end, scope_end, name, is_tainted) in tainted_events {
                        if *decl_end <= abs && abs <= *scope_end {
                            if *is_tainted {
                                active_tainted.insert(name.as_str());
                            } else {
                                active_tainted.remove(name.as_str());
                            }
                        }
                    }
                    let direct_leak = expr_leaks_raw_error(args);
                    let local_leak = active_tainted
                        .iter()
                        .copied()
                        .find(|name| args_use_tainted_local(args, name));
                    if direct_leak || local_leak.is_some() {
                        let reason = if let Some(var) = local_leak {
                            format!("via local `{var}`")
                        } else {
                            "directly".to_string()
                        };
                        violations.push(format!(
                            "{rel}:{line_no}: raw error leaked {reason} in {ctor}...): {}",
                            args.trim().replace('\n', " ")
                        ));
                    }
                }
                offset = close_idx + 1;
            }
        }

        // 2. Struct constructor `AppError::Api { ... }`
        let api_needle = "AppError::Api";
        let bytes = scope_src.as_bytes();
        let mut offset = 0usize;
        while let Some(pos) = scope_src[offset..].find(api_needle) {
            let abs = offset + pos;
            let after = abs + api_needle.len();
            if after < bytes.len() && is_ident_char(bytes[after]) {
                offset = after;
                continue;
            }
            let rest = &scope_src[after..];
            let ws_len = rest.len() - rest.trim_start().len();
            let open_idx = after + ws_len;
            if open_idx >= bytes.len() || bytes[open_idx] != b'{' {
                offset = after;
                continue;
            }
            let Some(close_idx) = find_balanced_rust_delimiter(scope_src, open_idx, b'{', b'}')
            else {
                offset = open_idx + 1;
                continue;
            };
            *ctor_hits += 1;
            let body = &scope_src[open_idx + 1..close_idx];
            let rel_start_idx = scope_src[..abs].bytes().filter(|&b| b == b'\n').count();
            let rel_end_idx = scope_src[..close_idx].bytes().filter(|&b| b == b'\n').count();
            let abs_start_idx = scope_start_line.saturating_sub(1) + rel_start_idx;
            let abs_end_idx = scope_start_line.saturating_sub(1) + rel_end_idx;
            let line_no = abs_start_idx + 1;
            if !has_safe_client_err_marker(&src_lines, abs_start_idx, abs_end_idx) {
                let mut active_tainted: std::collections::HashSet<&str> =
                    std::collections::HashSet::new();
                for (decl_end, scope_end, name, is_tainted) in tainted_events {
                    if *decl_end <= abs && abs <= *scope_end {
                        if *is_tainted {
                            active_tainted.insert(name.as_str());
                        } else {
                            active_tainted.remove(name.as_str());
                        }
                    }
                }
                let direct_leak = expr_leaks_raw_error(body);
                let local_leak = active_tainted
                    .iter()
                    .copied()
                    .find(|name| args_use_tainted_local(body, name));
                if direct_leak || local_leak.is_some() {
                    let reason = if let Some(var) = local_leak {
                        format!("via local `{var}`")
                    } else {
                        "directly".to_string()
                    };
                    violations.push(format!(
                        "{rel}:{line_no}: raw error leaked {reason} in AppError::Api {{...}}: {}",
                        body.trim().replace('\n', " ")
                    ));
                }
            }
            offset = close_idx + 1;
        }
    };

    for (_, start_line, byte_start, byte_end) in &fn_spans {
        let fn_slice = &cleaned[*byte_start..*byte_end];
        let tainted_events = collect_tainted_err_locals(fn_slice, *start_line, &src_lines);
        check_scope(
            fn_slice,
            *start_line,
            &tainted_events,
            &mut ctor_hits,
            &mut violations,
        );
    }

    (ctor_hits, violations)
}

fn extract_fn_spans(src: &str) -> Vec<(String, usize, usize, usize)> {
    let bytes = src.as_bytes();
    let len = bytes.len();
    let mut spans = Vec::new();
    let mut line_starts = Vec::new();
    line_starts.push(0usize);
    for (idx, &b) in bytes.iter().enumerate() {
        if b == b'\n' && idx < len {
            line_starts.push(idx + 1);
        }
    }
    let lines: Vec<&str> = src.lines().collect();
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
                || trimmed.starts_with("pub(super) fn ")
                || trimmed.starts_with("async fn ")
                || trimmed.starts_with("pub async fn ")
                || trimmed.starts_with("pub(crate) async fn ")
                || trimmed.starts_with("pub(super) async fn ")
                || trimmed.starts_with("const fn ")
                || trimmed.starts_with("pub const fn "));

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
            let byte_start = line_starts[i];
            while j < lines.len() {
                let (o, c, semi) = scan_line_code_braces(lines[j], &mut local_lex);
                cur_depth += o - c;
                if o > 0 && cur_depth > fn_base_depth {
                    entered_body = true;
                }
                if !entered_body && semi && o == 0 {
                    break;
                }
                if entered_body && cur_depth <= fn_base_depth {
                    let byte_end = if j + 1 < line_starts.len() {
                        line_starts[j + 1]
                    } else {
                        len
                    };
                    spans.push((fn_name, start_line, byte_start, byte_end));
                    break;
                }
                j += 1;
            }
        }

        let (o, c, _) = scan_line_code_braces(line, &mut lex);
        brace_depth += o - c;
        i += 1;
    }

    spans
}

#[test]
fn g2_no_raw_error_leak_in_client_app_error_messages() {
    let mut files = collect_crate_src_rs_files();
    files.retain(|f| !is_test_only_file(&rel_path(f)));
    assert!(
        files.len() >= 20,
        "G2 non-vacuous guard: expected >= 20 non-test .rs files, found {}",
        files.len()
    );

    let mut total_ctors = 0usize;
    let mut violations = Vec::new();
    for file in files {
        let rel = rel_path(&file);
        let content = std::fs::read_to_string(&file).expect("read rs");
        let src = extract_non_test_source(&content);
        let (hits, mut file_viols) = check_g2_source(&rel, &src);
        total_ctors += hits;
        violations.append(&mut file_viols);
    }

    assert!(
        total_ctors >= 50,
        "G2 non-vacuous guard: expected >= 50 AppError constructor calls, found {total_ctors}"
    );
    assert!(
        violations.is_empty(),
        "G2 violations:\n{}",
        violations.join("\n")
    );

    // Negative & positive self-checks
    let bad_api = r#"
        fn handler(e: std::io::Error) -> AppError {
            AppError::Api {
                status: 500,
                code: "BOOM".into(),
                message: format!("{e}"),
                category: ErrorCategory::Internal,
                retry_after: None,
            }
        }
    "#;
    assert_eq!(check_g2_source("syn_api.rs", bad_api).1.len(), 1);

    let bad_pos = r#"
        fn handler(e: std::io::Error, err: String) -> AppError {
            let _ = AppError::bad_request("X", format!("boom: {}", e));
            let _ = AppError::bad_request("X0", format!("boom: {0}", e));
            let _ = AppError::bad_request("X1", format!("boom: {0:?}", err));
            AppError::quota_exceeded("Q", format!("limit debug: {:?}", err))
        }
    "#;
    assert_eq!(check_g2_source("syn_pos.rs", bad_pos).1.len(), 4);

    let bad_local = r#"
        fn handler(err: std::io::Error) -> AppError {
            let msg = format!("db failed: {}", err);
            AppError::service_unavailable("DB", msg)
        }
    "#;
    assert_eq!(check_g2_source("syn_local.rs", bad_local).1.len(), 1);

    let bad_shadow = r#"
        fn handler(e: std::io::Error, cond: bool) -> AppError {
            let msg = e.to_string();
            if cond {
                let msg = "safe";
                let _ = AppError::bad_request("INNER_OK", msg);
            }
            AppError::bad_request("OUTER_LEAK", msg)
        }
    "#;
    let shadow_hits = check_g2_source("syn_shadow.rs", bad_shadow).1;
    assert_eq!(
        shadow_hits.len(),
        1,
        "G2 must keep outer tainted local across inner-block shadow: {shadow_hits:?}"
    );
    assert!(shadow_hits[0].contains("OUTER_LEAK"));

    let good = r#"
        fn handler(value: usize, e: std::io::Error) -> AppError {
            let permitted: i64 = sqlx::query_scalar("SELECT 1")
                .map_err(|e| AppError::Database(e.to_string()))?;
            let safe_local = format!("invalid value: {}", value);
            let _ = AppError::bad_request("X", safe_local);
            let _ = AppError::conflict("P", "not permitted for this team");
            // SAFE-CLIENT-ERR: sanitized internal diagnostic for unit test
            AppError::bad_request("Y", format!("detail: {}", e))
        }
    "#;
    assert!(
        check_g2_source("syn_ok.rs", good).1.is_empty(),
        "G2 self-check must allow non-error values and SAFE-CLIENT-ERR exemptions"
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
// G7+: Dead-field drift guard for RuntimeSettings (recursive nested structs)
//      and Snapshot structs
// =============================================================================
fn try_extract_struct_pub_fields_with_types(
    src: &str,
    struct_name: &str,
) -> Option<Vec<(String, String)>> {
    let marker = format!("pub struct {struct_name}");
    let bytes = src.as_bytes();
    let mut off = 0usize;
    let found_pos = loop {
        let rel_pos = src[off..].find(&marker)?;
        let abs = off + rel_pos;
        let after_idx = abs + marker.len();
        if after_idx < bytes.len() && is_ident_char(bytes[after_idx]) {
            off = after_idx;
            continue;
        }
        break abs;
    };
    let after = &src[found_pos + marker.len()..];
    let rest_ws = after.len() - after.trim_start().len();
    if after.as_bytes().get(rest_ws) != Some(&b'{') {
        return None;
    }
    let open = rest_ws;
    let close = find_balanced_rust_delimiter(after, open, b'{', b'}')?;
    let body = &after[open + 1..close];
    let mut fields = Vec::new();
    for line in body.lines() {
        let t = line.trim();
        if let Some(rest) = t.strip_prefix("pub ")
            && let Some((name, ty)) = rest.split_once(':')
        {
            let name = name.trim();
            let ty = ty.trim().trim_end_matches(',').trim();
            if !name.is_empty() && name.bytes().all(is_ident_char) {
                fields.push((name.to_string(), ty.to_string()));
            }
        }
    }
    Some(fields)
}

fn unwrap_type_idents(ty: &str) -> Vec<String> {
    let mut idents = Vec::new();
    let bytes = ty.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i].is_ascii_alphabetic() || bytes[i] == b'_' {
            let start = i;
            i += 1;
            while i < bytes.len() && is_ident_char(bytes[i]) {
                i += 1;
            }
            let word = &ty[start..i];
            if !matches!(
                word,
                "bool"
                    | "char"
                    | "str"
                    | "String"
                    | "u8"
                    | "u16"
                    | "u32"
                    | "u64"
                    | "u128"
                    | "usize"
                    | "i8"
                    | "i16"
                    | "i32"
                    | "i64"
                    | "i128"
                    | "isize"
                    | "f32"
                    | "f64"
                    | "Option"
                    | "Vec"
                    | "Box"
                    | "Arc"
                    | "Rc"
                    | "HashMap"
                    | "BTreeMap"
                    | "HashSet"
                    | "BTreeSet"
                    | "PathBuf"
                    | "Duration"
            ) {
                idents.push(word.to_string());
            }
        } else {
            i += 1;
        }
    }
    idents
}

fn collect_nested_runtime_structs(
    config_src: &str,
    root_name: &str,
) -> Vec<(String, Vec<String>)> {
    let mut result = Vec::new();
    let mut visited = std::collections::HashSet::new();
    let mut queue = std::collections::VecDeque::new();
    queue.push_back(root_name.to_string());
    visited.insert(root_name.to_string());

    while let Some(cur) = queue.pop_front() {
        let Some(fields_with_types) = try_extract_struct_pub_fields_with_types(config_src, &cur)
        else {
            continue;
        };
        let field_names: Vec<String> = fields_with_types.iter().map(|(n, _)| n.clone()).collect();
        if cur != root_name {
            result.push((cur.clone(), field_names));
        }
        for (_, ty) in fields_with_types {
            for ident in unwrap_type_idents(&ty) {
                if !visited.contains(&ident)
                    && try_extract_struct_pub_fields_with_types(config_src, &ident).is_some()
                {
                    visited.insert(ident.clone());
                    queue.push_back(ident);
                }
            }
        }
    }
    result
}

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
        "user_email",
    ];

    let config_rs =
        std::fs::read_to_string(repo_root().join("backend/crates/apicloud-core/src/config.rs"))
            .expect("read config.rs");
    let config_cleaned = strip_rust_comments(&extract_non_test_source(&config_rs));
    let domain_rs =
        std::fs::read_to_string(repo_root().join("backend/crates/apicloud-core/src/domain.rs"))
            .expect("read domain.rs");

    let rs_fields = extract_struct_pub_fields(&config_cleaned, "RuntimeSettings");
    assert!(
        rs_fields.len() >= 8,
        "G7 non-vacuous guard: expected >= 8 RuntimeSettings fields, found {}",
        rs_fields.len()
    );
    let nested_structs = collect_nested_runtime_structs(&config_cleaned, "RuntimeSettings");
    assert!(
        nested_structs.len() >= 6,
        "G7 non-vacuous guard: expected >= 6 nested RuntimeSettings structs, found {}: {:?}",
        nested_structs.len(),
        nested_structs.iter().map(|(n, _)| n).collect::<Vec<_>>()
    );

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

    let field_used = |field: &str| -> bool {
        let dot_pat = format!(".{field}");
        prod_sources.iter().any(|(rel, src)| {
            if rel.ends_with("/apicloud-core/src/config.rs") {
                let mut offset = 0usize;
                while let Some(pos) = src[offset..].find(&dot_pat) {
                    let abs = offset + pos;
                    let after = abs + dot_pat.len();
                    if after == src.len() || !is_ident_char(src.as_bytes()[after]) {
                        return true;
                    }
                    offset = after;
                }
                false
            } else {
                contains_word(src, field)
            }
        })
    };

    for field in &rs_fields {
        if !field_used(field) {
            violations.push(format!(
                "backend/crates/apicloud-core/src/config.rs: RuntimeSettings.{field} is never referenced in non-test production code"
            ));
        }
    }

    for (sname, fields) in &nested_structs {
        for field in fields {
            if !field_used(field) {
                violations.push(format!(
                    "backend/crates/apicloud-core/src/config.rs: {sname}.{field} (nested in RuntimeSettings) is never referenced in non-test production code"
                ));
            }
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

    // Self-check: Option<T>/Vec<T> unwrapping & recursive nested discovery
    let syn_cfg = r#"
        pub struct RuntimeSettings {
            pub opt_sub: Option<SubA>,
            pub vec_sub: Vec<SubB>,
        }
        pub struct SubA { pub field_a: u64, }
        pub struct SubB { pub field_b: String, }
    "#;
    let discovered = collect_nested_runtime_structs(syn_cfg, "RuntimeSettings");
    assert_eq!(discovered.len(), 2, "G7 self-check must unwrap Option/Vec nested structs: {discovered:?}");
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
        ("backend/crates/apicloud-server/tests/gw_datapath_fault_tests.rs", 693, "MockAction::JsonOk delay_ms"),
        ("backend/crates/apicloud-server/tests/gw_datapath_fault_tests.rs", 713, "MockAction::Raw delay_ms"),
        ("backend/crates/apicloud-server/tests/gw_datapath_fault_tests.rs", 738, "MockAction::Sse abort delay"),
        ("backend/crates/apicloud-server/tests/gw_datapath_fault_tests.rs", 814, "MockAction delay_ms"),
        ("backend/crates/apicloud-server/tests/gw_datapath_fault_tests.rs", 830, "MockAction delay_ms"),
        ("backend/crates/apicloud-server/tests/redis_db_anomaly_tests.rs", 1222, "untouched legacy waiter settle yield"),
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

                // 3. Bare non-loop sleep (`tokio::time::sleep(` / `std::thread::sleep(`)
                let has_std_thread_sleep = code_only.contains("std::thread::sleep(");
                if has_std_thread_sleep {
                    violations.push(format!(
                        "{rel}:{line_no}: forbidden `std::thread::sleep(` in test code (blocks Tokio worker thread)"
                    ));
                }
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

/// Extract `(1-based start_line, inner_start_byte, inner_block_slice)` for every `tokio::select! { ... }`.
fn extract_tokio_select_blocks(src: &str) -> Vec<(usize, usize, &str)> {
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
            blocks.push((line_no, open_idx + 1, &src[open_idx + 1..close_idx]));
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

fn is_simple_ident(s: &str) -> bool {
    let t = s.trim();
    !t.is_empty()
        && (t.as_bytes()[0].is_ascii_alphabetic() || t.as_bytes()[0] == b'_')
        && t.bytes().all(is_ident_char)
}

/// Find the opening byte index of the innermost `loop {` or `while ... {` block strictly
/// containing `target_idx`, returning the prefix slice `src[loop_open+1..target_idx]`.
fn enclosing_loop_prefix(src: &str, target_idx: usize) -> Option<&str> {
    let prefix = &src[..target_idx];
    let mut best_open: Option<usize> = None;
    let bytes = prefix.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if let Some(end) = skip_rust_literal(prefix, i) {
            i = end;
            continue;
        }
        let is_kw = (prefix[i..].starts_with("loop")
            && (i == 0 || !is_ident_char(bytes[i - 1]))
            && i + 4 < bytes.len()
            && !is_ident_char(bytes[i + 4]))
            || (prefix[i..].starts_with("while")
                && (i == 0 || !is_ident_char(bytes[i - 1]))
                && i + 5 < bytes.len()
                && !is_ident_char(bytes[i + 5]));
        if is_kw {
            // Scan forward to the loop's opening `{`
            let mut k = i;
            let mut dp = 0i32;
            while k < bytes.len() {
                if let Some(end) = skip_rust_literal(prefix, k) {
                    k = end;
                    continue;
                }
                match bytes[k] {
                    b'(' => dp += 1,
                    b')' => dp -= 1,
                    b'{' if dp == 0 => {
                        if let Some(close) = find_balanced_rust_delimiter(src, k, b'{', b'}')
                            && close > target_idx
                        {
                            best_open = Some(k);
                        }
                        break;
                    }
                    b';' if dp == 0 => break,
                    _ => {}
                }
                k += 1;
            }
        }
        i += 1;
    }
    best_open.map(|open| &src[open + 1..target_idx])
}

fn is_loop_local_budget_var(src: &str, select_inner_start: usize, var_name: &str) -> bool {
    let Some(loop_prefix) = enclosing_loop_prefix(src, select_inner_start) else {
        return false;
    };
    // Look for a binding (`let var_name = ...` or `let (var_name, ...) = ...`) in loop_prefix
    // whose statement computes a remaining budget via `saturating_duration_since`, `Instant::`, or `deadline`.
    let mut off = 0usize;
    let bytes = loop_prefix.as_bytes();
    while let Some(pos) = loop_prefix[off..].find("let") {
        let abs = off + pos;
        let left_ok = abs == 0 || !is_ident_char(bytes[abs - 1]);
        let after = abs + 3;
        let right_ok = after < bytes.len() && bytes[after].is_ascii_whitespace();
        if left_ok && right_ok {
            let mut j = after;
            let mut dp = 0i32;
            let mut dbk = 0i32;
            let mut dbr = 0i32;
            while j < bytes.len() {
                if let Some(end) = skip_rust_literal(loop_prefix, j) {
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
                    b';' if dp == 0 && dbk == 0 && dbr == 0 => break,
                    _ => {}
                }
                j += 1;
            }
            let stmt = &loop_prefix[after..j];
            if let Some((lhs, rhs)) = stmt.split_once('=')
                && contains_word(lhs, var_name)
                && (rhs.contains("saturating_duration_since")
                    || rhs.contains("Instant::")
                    || rhs.contains("deadline"))
            {
                return true;
            }
            off = j + 1;
            continue;
        }
        off = after;
    }
    false
}

fn arm_ends_with_unconditional_break_or_return(body: &str) -> bool {
    let bytes = body.as_bytes();
    let mut stmts = Vec::new();
    let mut start = 0usize;
    let mut i = 0usize;
    let mut dp = 0i32;
    let mut dbk = 0i32;
    let mut dbr = 0i32;
    while i < bytes.len() {
        if let Some(end) = skip_rust_literal(body, i) {
            i = end;
            continue;
        }
        match bytes[i] {
            b'(' => dp += 1,
            b')' => dp -= 1,
            b'[' => dbk += 1,
            b']' => dbk -= 1,
            b'{' => dbr += 1,
            b'}' => dbr -= 1,
            b';' if dp == 0 && dbk == 0 && dbr == 0 => {
                let s = body[start..i].trim();
                if !s.is_empty() {
                    stmts.push(s);
                }
                start = i + 1;
            }
            _ => {}
        }
        i += 1;
    }
    let tail = body[start..].trim();
    if !tail.is_empty() {
        stmts.push(tail);
    }
    let Some(last) = stmts.last() else {
        return false;
    };
    let last_trim = last.trim();
    (last_trim == "break"
        || last_trim.starts_with("break ")
        || last_trim.starts_with("break\t")
        || last_trim.starts_with("break'"))
        || (last_trim == "return"
            || last_trim.starts_with("return ")
            || last_trim.starts_with("return\t")
            || last_trim.starts_with("return("))
}

fn check_g9_source(rel: &str, cleaned_src: &str) -> (usize, usize, Vec<String>) {
    let mut violations = Vec::new();
    let mut total_select_count = 0usize;
    let mut keepalive_select_count = 0usize;

    for (select_line, select_inner_start, block) in extract_tokio_select_blocks(cleaned_src) {
        total_select_count += 1;
        let has_keepalive = block.contains("keepalive_ticker");
        if has_keepalive {
            keepalive_select_count += 1;
        }

        for (arm_line_off, header, body) in parse_select_arms(block) {
            let arm_line = select_line + arm_line_off;

            // Rule 1: Inside a keepalive_ticker select!, forbid fixed Duration literals OR
            // loop-outside fixed Duration variables passed to `tokio::time::timeout(..., ...next())`
            // or `tokio::time::sleep(...)`.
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
                            let dur_arg = args[0].trim();
                            let fut_arg = args[1];
                            let fixed_lit = dur_arg.contains("Duration::from_secs(")
                                || dur_arg.contains("Duration::from_millis(")
                                || dur_arg.contains("Duration::from_secs_f64(")
                                || dur_arg.contains("Duration::from_micros(")
                                || dur_arg.contains("Duration::new(");
                            let fixed_var = is_simple_ident(dur_arg)
                                && !is_loop_local_budget_var(
                                    cleaned_src,
                                    select_inner_start,
                                    dur_arg,
                                );
                            if (fixed_lit || fixed_var) && fut_arg.contains(".next()") {
                                violations.push(format!(
                                    "{rel}:{arm_line}: keepalive select! arm passes fixed Duration `{dur_arg}` to tokio::time::timeout(..., .next()); compute remaining budget from an Instant deadline inside the loop"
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
                        let dur_arg = header[open_idx + 1..close_idx].trim();
                        let fixed_lit = dur_arg.contains("Duration::from_secs(")
                            || dur_arg.contains("Duration::from_millis(")
                            || dur_arg.contains("Duration::from_secs_f64(")
                            || dur_arg.contains("Duration::from_micros(")
                            || dur_arg.contains("Duration::new(");
                        let fixed_var = is_simple_ident(dur_arg)
                            && !is_loop_local_budget_var(
                                cleaned_src,
                                select_inner_start,
                                dur_arg,
                            );
                        if fixed_lit || fixed_var {
                            violations.push(format!(
                                "{rel}:{arm_line}: keepalive select! arm passes fixed Duration `{dur_arg}` to tokio::time::sleep(...); compute remaining budget from an Instant deadline inside the loop"
                            ));
                        }
                        s_off = close_idx + 1;
                    } else {
                        break;
                    }
                }
            }

            // Rule 2: Forbid unguarded `shutdown_token.cancelled() => { ... }` unless the last
            // top-level statement in the arm body is an unconditional `break` or `return`.
            if let Some(cancel_pos) = header.find("shutdown_token.cancelled()") {
                let after_cancel = &header[cancel_pos + "shutdown_token.cancelled()".len()..];
                let compact_after: String =
                    after_cancel.chars().filter(|c| !c.is_whitespace()).collect();
                let has_branch_guard =
                    compact_after.contains(",if") && !compact_after.contains(",iftrue=>");
                if !has_branch_guard && !arm_ends_with_unconditional_break_or_return(body) {
                    violations.push(format!(
                        "{rel}:{arm_line}: unguarded `shutdown_token.cancelled() =>` does not end with unconditional `break`/`return` (SIGTERM 100% CPU busy-spin risk); add `, if ...` branch guard or unconditional break/return"
                    ));
                }
            }
        }
    }

    (total_select_count, keepalive_select_count, violations)
}

// =============================================================================
// G9+: Keepalive select! timeout starvation & SIGTERM shutdown branch guard
//      (scans all non-test crate src .rs files)
// =============================================================================
#[test]
fn g9_select_keepalive_and_shutdown_guard() {
    let mut files = collect_crate_src_rs_files();
    files.retain(|f| !is_test_only_file(&rel_path(f)));

    let mut total_select_count = 0usize;
    let mut keepalive_select_count = 0usize;
    let mut violations = Vec::new();
    for file in files {
        let rel = rel_path(&file);
        let content = std::fs::read_to_string(&file).expect("read rs");
        let cleaned = strip_rust_comments(&extract_non_test_source(&content));
        let (sel, ka, mut file_viols) = check_g9_source(&rel, &cleaned);
        total_select_count += sel;
        keepalive_select_count += ka;
        violations.append(&mut file_viols);
    }

    assert!(
        total_select_count >= 8,
        "G9 non-vacuous guard: expected >= 8 tokio::select! blocks across workspace, found {total_select_count}"
    );
    assert!(
        keepalive_select_count >= 2,
        "G9 non-vacuous guard: expected >= 2 keepalive_ticker tokio::select! blocks across workspace, found {keepalive_select_count}"
    );
    assert!(
        violations.is_empty(),
        "G9 violations:\n{}",
        violations.join("\n")
    );

    // Self-check non-vacuity against synthetic anti-patterns
    let bad_sample = r#"
        let fixed_to = std::time::Duration::from_secs(300);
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
                res2 = tokio::time::timeout(fixed_to, stream.next()) => {
                    let _ = res2;
                }
                _ = tokio::time::sleep(fixed_to) => {}
            }
        }
    "#;
    let (_, _, bad_hits) = check_g9_source("synthetic.rs", bad_sample);
    assert_eq!(
        bad_hits.len(),
        4,
        "G9 self-check must catch fixed literal timeout, loop-outside fixed Duration var timeout/sleep, and unguarded non-break shutdown arm: {bad_hits:?}"
    );

    let good_sample = r#"
        loop {
            let rem = deadline.saturating_duration_since(Instant::now());
            tokio::select! {
                _ = keepalive_ticker.tick() => { tick(); }
                _ = state.shutdown_token.cancelled() => {
                    cleanup();
                    break 'session;
                }
                res = tokio::time::timeout(rem, stream.next()) => { let _ = res; }
            }
        }
    "#;
    let (_, _, good_hits) = check_g9_source("synthetic_ok.rs", good_sample);
    assert!(
        good_hits.is_empty(),
        "G9 self-check must accept loop-local Instant budget and unconditional break shutdown arm: {good_hits:?}"
    );
}

/// Extract `(1-based start_line, arm_body)` for every match arm matching `needle`.
/// Automatically skips `matches!(expr, needle ...)` expressions (no `=>`).
fn extract_match_arms_for_pattern<'a>(src: &'a str, needle: &str) -> Vec<(usize, &'a str)> {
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

/// Extract `(1-based start_line, branch_body)` for every `if <cond_var> { ... }` or
/// `else if <cond_var> { ... }` block (ignoring negated `!cond_var` or compound conditions).
fn extract_if_branch_bodies<'a>(src: &'a str, cond_var: &str) -> Vec<(usize, &'a str)> {
    let bytes = src.as_bytes();
    let len = bytes.len();
    let mut branches = Vec::new();
    let mut off = 0usize;
    while let Some(pos) = src[off..].find("if") {
        let abs = off + pos;
        let left_ok = abs == 0 || !is_ident_char(bytes[abs - 1]);
        let after_if = abs + 2;
        let right_ok = after_if < len && bytes[after_if].is_ascii_whitespace();
        if !left_ok || !right_ok {
            off = after_if;
            continue;
        }
        let rest = &src[after_if..];
        let ws = rest.len() - rest.trim_start().len();
        let cond_start = after_if + ws;
        if !src[cond_start..].starts_with(cond_var) {
            off = after_if;
            continue;
        }
        let after_cond = cond_start + cond_var.len();
        if after_cond < len && is_ident_char(bytes[after_cond]) {
            off = after_if;
            continue;
        }
        let after_cond_rest = &src[after_cond..];
        let ws2 = after_cond_rest.len() - after_cond_rest.trim_start().len();
        let open_idx = after_cond + ws2;
        if open_idx < len
            && bytes[open_idx] == b'{'
            && let Some(close_idx) = find_balanced_rust_delimiter(src, open_idx, b'{', b'}')
        {
            let line_no = src[..abs].bytes().filter(|&b| b == b'\n').count() + 1;
            branches.push((line_no, &src[open_idx + 1..close_idx]));
            off = close_idx + 1;
            continue;
        }
        off = after_cond;
    }
    branches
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
// G10+: CapacityShed isolation (incl. InStreamCapacityShed & WS failover +
//       sticky session bans), H2 protocol error strictness (gateway_routes +
//       pool.rs) & legacy beta header ban
// =============================================================================
#[test]
fn g10_capacity_shed_isolation_and_protocol_headers() {
    let mut violations = Vec::new();

    let gw_rel = "backend/crates/apicloud-server/src/routes/gateway_routes.rs";
    let gw_raw = std::fs::read_to_string(repo_root().join(gw_rel)).expect("read gateway_routes.rs");
    let gw_cleaned = strip_rust_comments(&extract_non_test_source(&gw_raw));

    let pool_rel = "backend/crates/apicloud-openai/src/pool.rs";
    let pool_raw = std::fs::read_to_string(repo_root().join(pool_rel)).expect("read pool.rs");
    let pool_cleaned = strip_rust_comments(&extract_non_test_source(&pool_raw));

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

    // 2. Inspect `is_h2_protocol_error*` bodies in both gateway_routes.rs and apicloud-openai/src/pool.rs
    let mut found_gw_h2 = false;
    for (fn_name, start_line, body) in extract_fn_bodies(&gw_cleaned) {
        if fn_name.starts_with("is_h2_protocol_error") {
            found_gw_h2 = true;
            check_g10_h2_fn_body(gw_rel, start_line, &body, &mut violations);
        }
    }
    let gw_h2_delegated = gw_cleaned.matches("record_proxy_h2_transport_error(").count()
        + gw_cleaned.matches("handle_transport_error(").count();
    assert!(
        found_gw_h2 || gw_h2_delegated >= 2,
        "G10 non-vacuous guard: expected `is_h2_protocol_error*` or >= 2 transport H2 handler calls in {gw_rel}, found {gw_h2_delegated}"
    );

    let mut found_pool_h2 = false;
    let mut found_pool_transport_delegation = false;
    for (fn_name, start_line, body) in extract_fn_bodies(&pool_cleaned) {
        if fn_name.starts_with("is_h2_protocol_error") {
            found_pool_h2 = true;
            check_g10_h2_fn_body(pool_rel, start_line, &body, &mut violations);
        } else if fn_name == "record_proxy_h2_transport_error"
            && (body.contains("join_error_source_chain(") || body.contains(".source()"))
            && (body.contains("record_proxy_h2_error_if_detected(")
                || body.contains("is_h2_protocol_error_message("))
        {
            found_pool_transport_delegation = true;
        }
    }
    assert!(
        found_pool_h2,
        "G10 non-vacuous guard: `is_h2_protocol_error_message` not found in {pool_rel}"
    );
    assert!(
        found_pool_transport_delegation,
        "G10 non-vacuous guard: `record_proxy_h2_transport_error` in {pool_rel} must traverse `.source()` chain via `join_error_source_chain` and delegate to `record_proxy_h2_error_if_detected`"
    );

    // 2b. Forbid calling H2 classifiers directly on `.to_string()` (loses `.source()` chain) or
    //     calling `record_proxy_h2_error(` directly outside `pool.rs`.
    for file in collect_crate_src_rs_files() {
        let rel = rel_path(&file);
        if is_test_only_file(&rel) {
            continue;
        }
        let raw = std::fs::read_to_string(&file).expect("read rs");
        let cleaned = strip_rust_comments(&extract_non_test_source(&raw));
        let compact: String = cleaned.chars().filter(|c| !c.is_whitespace()).collect();
        if compact.contains("is_h2_protocol_error_message(&e.to_string())")
            || compact.contains("is_h2_protocol_error_message(&err.to_string())")
            || compact.contains("record_proxy_h2_error_if_detected(") && rel != pool_rel
        {
            violations.push(format!(
                "{rel}: must use `handle_transport_error` / `record_proxy_h2_transport_error` so `.source()` chain is preserved"
            ));
        }
        if rel != pool_rel && cleaned.contains("record_proxy_h2_error(") {
            violations.push(format!(
                "{rel}: direct `record_proxy_h2_error(` outside `pool.rs` bypasses `.source()` detection"
            ));
        }
    }

    // 3. Inspect CapacityShed arms across:
    //    - `UpstreamErrorAction::CapacityShed`
    //    - `SseStageExit::InStreamCapacityShed`
    //    - `if ws_need_capacity_shed_failover { ... }`
    let cs_arms = extract_match_arms_for_pattern(&gw_cleaned, "UpstreamErrorAction::CapacityShed");
    assert!(
        cs_arms.len() >= 5,
        "G10 non-vacuous guard: expected >= 5 UpstreamErrorAction::CapacityShed match arms in {gw_rel}, found {}",
        cs_arms.len()
    );
    let in_stream_arms =
        extract_match_arms_for_pattern(&gw_cleaned, "SseStageExit::InStreamCapacityShed");
    assert!(
        !in_stream_arms.is_empty(),
        "G10 non-vacuous guard: expected >= 1 SseStageExit::InStreamCapacityShed match arm in {gw_rel}"
    );
    let ws_cs_branches = extract_if_branch_bodies(&gw_cleaned, "ws_need_capacity_shed_failover");
    assert!(
        ws_cs_branches.len() >= 2,
        "G10 non-vacuous guard: expected >= 2 `if ws_need_capacity_shed_failover` branches in {gw_rel}, found {}",
        ws_cs_branches.len()
    );

    let forbidden_cs_calls = [
        "set_account_overload",
        "set_account_rate_limited",
        "set_account_temp_unschedulable",
        "set_account_error",
        "record_overload",
        "record_error",
        "record_model_transient_failure",
        "record_stream_timeout",
        "record_forbidden_403",
        "trigger_scheduler_reload_and_broadcast",
        "clear_sticky_session",
        "skip_sticky_update",
    ];
    let cp_arms =
        extract_match_arms_for_pattern(&gw_cleaned, "UpstreamErrorAction::ClientOrPolicyError");
    assert!(
        cp_arms.len() >= 3,
        "G10 non-vacuous guard: expected >= 3 UpstreamErrorAction::ClientOrPolicyError match arms in {gw_rel}, found {}",
        cp_arms.len()
    );
    for (label, arms) in [
        ("UpstreamErrorAction::CapacityShed", cs_arms),
        ("UpstreamErrorAction::ClientOrPolicyError", cp_arms),
        ("SseStageExit::InStreamCapacityShed", in_stream_arms),
        ("if ws_need_capacity_shed_failover", ws_cs_branches),
    ] {
        for (arm_line, arm_body) in arms {
            for forbidden in forbidden_cs_calls {
                if contains_word(arm_body, forbidden) {
                    violations.push(format!(
                        "{gw_rel}:{arm_line}: {label} branch must never call `{forbidden}`"
                    ));
                }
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
        r#"fn is_h2_protocol_error_message(s: &str) -> bool { contains_delimited_h2_token(&s.to_ascii_lowercase(), "stream error") }"#,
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
        r#"fn is_h2_protocol_error_message(s: &str) -> bool { s.contains("h2") || s.contains("reset") || s.contains("stream error") }"#,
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
                state.ewma.record_model_transient_failure(acc.id, "gpt-5");
                let _ = state.ewma.record_stream_timeout(acc.id);
                let _ = state.ewma.record_forbidden_403(acc.id);
                let _ = set_account_overload(&state.db, acc.id, until).await;
                let _ = set_account_rate_limited(&state.db, acc.id, until).await;
                let _ = set_account_temp_unschedulable(&state.db, acc.id, until, "x").await;
                let _ = set_account_error(&state.db, acc.id, "err").await;
                state.trigger_scheduler_reload_and_broadcast();
                let _ = clear_sticky_session(&state.redis, 1, "h", Some(acc.id)).await;
                guard.skip_sticky_update();
            }
            _ => {}
        }
        match stage_exit {
            SseStageExit::InStreamCapacityShed(_) => {
                let _ = clear_sticky_session(&state.redis, 1, "h", Some(acc.id)).await;
            }
            _ => {}
        }
        if ws_need_capacity_shed_failover {
            guard.skip_sticky_update();
        }
    "#;
    let bad_arms = extract_match_arms_for_pattern(bad_cs_src, "UpstreamErrorAction::CapacityShed");
    assert_eq!(bad_arms.len(), 1);
    for forbidden in forbidden_cs_calls {
        assert!(
            contains_word(bad_arms[0].1, forbidden),
            "G10 self-check must detect `{forbidden}` inside CapacityShed arm"
        );
    }
    let bad_in_stream = extract_match_arms_for_pattern(bad_cs_src, "SseStageExit::InStreamCapacityShed");
    assert_eq!(bad_in_stream.len(), 1);
    assert!(contains_word(bad_in_stream[0].1, "clear_sticky_session"));
    let bad_ws_cs = extract_if_branch_bodies(bad_cs_src, "ws_need_capacity_shed_failover");
    assert_eq!(bad_ws_cs.len(), 1);
    assert!(contains_word(bad_ws_cs[0].1, "skip_sticky_update"));
}

// =============================================================================
// G11: `UPDATE accounts SET ... credentials_encrypted` CAS & whitelist guard
// =============================================================================
fn strip_sql_comments(sql: &str) -> String {
    let bytes = sql.as_bytes();
    let len = bytes.len();
    let mut out = String::with_capacity(len);
    let mut i = 0usize;
    let mut block_depth = 0usize;
    while i < len {
        if block_depth > 0 {
            if i + 1 < len && bytes[i] == b'/' && bytes[i + 1] == b'*' {
                block_depth += 1;
                i += 2;
            } else if i + 1 < len && bytes[i] == b'*' && bytes[i + 1] == b'/' {
                block_depth -= 1;
                i += 2;
            } else {
                if bytes[i] == b'\n' {
                    out.push('\n');
                }
                i += 1;
            }
            continue;
        }
        if i + 1 < len && bytes[i] == b'-' && bytes[i + 1] == b'-' {
            while i < len && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if i + 1 < len && bytes[i] == b'/' && bytes[i + 1] == b'*' {
            block_depth = 1;
            i += 2;
            continue;
        }
        let ch = sql[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn check_g11_sql_update(rel: &str, line_no: usize, sql: &str, violations: &mut Vec<String>) -> bool {
    const WHITELIST_PATHS: &[&str] = &["backend/crates/apicloud-server/src/state.rs"];
    let cleaned = strip_sql_comments(sql);
    let low = cleaned.to_ascii_lowercase();
    let bytes = low.as_bytes();
    let mut matched = false;
    let mut off = 0usize;

    while let Some(rel_pos) = low[off..].find("update") {
        let abs = off + rel_pos;
        let next_off = abs + "update".len();
        let left_ok = abs == 0 || !is_ident_char(bytes[abs - 1]);
        let right_ok = next_off < bytes.len() && !is_ident_char(bytes[next_off]);
        off = next_off;
        if !left_ok || !right_ok {
            continue;
        }
        let mut after_upd = low[next_off..].trim_start();
        if let Some(s) = after_upd.strip_prefix("only") {
            after_upd = s.trim_start();
        }
        if let Some(s) = after_upd.strip_prefix("public.") {
            after_upd = s.trim_start();
        }
        if !after_upd.starts_with("accounts") {
            continue;
        }
        let rest_after_table = &after_upd["accounts".len()..];
        if rest_after_table
            .as_bytes()
            .first()
            .is_some_and(|&b| is_ident_char(b))
        {
            continue;
        }
        let Some(set_pos) = rest_after_table.find("set") else {
            continue;
        };
        let after_set = &rest_after_table[set_pos + "set".len()..];
        // Distinguish SET assignment from WHERE-only mention
        let (set_clause, where_clause) = match after_set.find("where") {
            Some(w) => (&after_set[..w], &after_set[w + "where".len()..]),
            None => (after_set, ""),
        };
        if !set_clause.contains("credentials_encrypted") {
            continue;
        }
        matched = true;
        if !WHITELIST_PATHS.contains(&rel) {
            violations.push(format!(
                "{rel}:{line_no}: `UPDATE accounts SET ... credentials_encrypted` is outside whitelist {WHITELIST_PATHS:?}"
            ));
        }
        let compact_where: String = where_clause
            .chars()
            .filter(|c| !c.is_ascii_whitespace())
            .collect();
        if !compact_where.contains("credentials_encrypted=$")
            && !compact_where.contains("andcredentials_encrypted=")
        {
            violations.push(format!(
                "{rel}:{line_no}: `UPDATE accounts SET ... credentials_encrypted` lacks atomic CAS predicate `AND credentials_encrypted = $...` in WHERE clause"
            ));
        }
    }
    matched
}

#[test]
fn g11_credentials_encrypted_cas_whitelist() {
    let mut violations = Vec::new();
    let mut matched_updates = 0usize;

    let mut rs_files = collect_crate_src_rs_files();
    rs_files.retain(|f| !is_test_only_file(&rel_path(f)));
    assert!(
        rs_files.len() >= 20,
        "G11 non-vacuous guard: expected >= 20 non-test .rs files"
    );

    for file in rs_files {
        let rel = rel_path(&file);
        let content = std::fs::read_to_string(&file).expect("read rs");
        let src = extract_non_test_source(&content);
        for (line_no, lit) in extract_string_literals(&src) {
            if check_g11_sql_update(&rel, line_no, &lit, &mut violations) {
                matched_updates += 1;
            }
        }
    }

    let mut sql_files = Vec::new();
    collect_files_with_ext(&repo_root().join("backend/crates"), "sql", &mut sql_files);
    sql_files.sort();
    for file in sql_files {
        let rel = rel_path(&file);
        let content = std::fs::read_to_string(&file).expect("read sql");
        for (stmt_idx, stmt) in content.split(';').enumerate() {
            if check_g11_sql_update(&rel, stmt_idx + 1, stmt, &mut violations) {
                matched_updates += 1;
            }
        }
    }

    assert!(
        matched_updates >= 2,
        "G11 non-vacuous guard: expected >= 2 whitelisted CAS `UPDATE accounts SET credentials_encrypted` statements, found {matched_updates}"
    );
    assert!(
        violations.is_empty(),
        "G11 violations:\n{}",
        violations.join("\n")
    );

    // Negative & positive self-checks
    let mut bad_no_cas = Vec::new();
    assert!(check_g11_sql_update(
        "backend/crates/apicloud-server/src/state.rs",
        10,
        "UPDATE accounts SET credentials_encrypted = $1 WHERE id = $2",
        &mut bad_no_cas
    ));
    assert_eq!(bad_no_cas.len(), 1, "G11 must catch missing CAS condition: {bad_no_cas:?}");

    let mut bad_outside = Vec::new();
    assert!(check_g11_sql_update(
        "backend/crates/apicloud-server/src/routes/admin_routes.rs",
        20,
        "UPDATE accounts SET credentials_encrypted = $1 WHERE id = $2",
        &mut bad_outside
    ));
    assert_eq!(bad_outside.len(), 2, "G11 must catch both non-whitelist path and missing CAS: {bad_outside:?}");

    let mut good_cas = Vec::new();
    assert!(check_g11_sql_update(
        "backend/crates/apicloud-server/src/state.rs",
        30,
        "UPDATE accounts SET credentials_encrypted = $2, updated_at = now() WHERE id = $1 AND deleted_at IS NULL AND credentials_encrypted = $3",
        &mut good_cas
    ));
    assert!(good_cas.is_empty(), "G11 must allow whitelisted CAS update: {good_cas:?}");

    let mut bad_cte = Vec::new();
    assert!(check_g11_sql_update(
        "backend/crates/apicloud-server/src/state.rs",
        40,
        "WITH updated_rows AS (SELECT 1) UPDATE accounts SET credentials_encrypted = $1 WHERE id = $2",
        &mut bad_cte
    ));
    assert_eq!(bad_cte.len(), 1, "G11 must catch CTE prefix containing `update`: {bad_cte:?}");

    let mut bad_cmt = Vec::new();
    assert!(check_g11_sql_update(
        "backend/crates/apicloud-server/src/state.rs",
        50,
        "-- update note\nUPDATE accounts SET credentials_encrypted = $1 WHERE id = $2",
        &mut bad_cmt
    ));
    assert_eq!(bad_cmt.len(), 1, "G11 must catch SQL comment prefix containing `update`: {bad_cmt:?}");
}

// =============================================================================
// G12: Hot-path zero-alloc capacity-shed fast-screen & no pointer-cast ABA keys
// =============================================================================
fn check_g12_fast_screen_fn(label: &str, fn_body: &str, violations: &mut Vec<String>) {
    let fast_pos = fn_body.find("may_contain_capacity_shed_marker");
    let parse_pos = fn_body.find("serde_json::from_");
    match (fast_pos, parse_pos) {
        (None, _) => violations.push(format!(
            "{label}: missing `may_contain_capacity_shed_marker` zero-allocation fast-screen before JSON parsing"
        )),
        (Some(_), None) => violations.push(format!(
            "{label}: expected `serde_json::from_*` call after fast-screen (check if refactored)"
        )),
        (Some(fp), Some(pp)) if fp >= pp => violations.push(format!(
            "{label}: `may_contain_capacity_shed_marker` must run strictly BEFORE `serde_json::from_*`"
        )),
        _ => {}
    }
}

fn check_g12_pointer_aba(rel: &str, cleaned_src: &str, violations: &mut Vec<String>) {
    let bytes = cleaned_src.as_bytes();
    let len = bytes.len();

    // 1. `.as_ptr() as usize|u64|u128|isize` and Rust 2024 `.addr()`
    let mut off = 0usize;
    while let Some(pos) = cleaned_src[off..].find("as_ptr()") {
        let abs = off + pos;
        let after = abs + "as_ptr()".len();
        let line_no = cleaned_src[..abs].bytes().filter(|&b| b == b'\n').count() + 1;
        let tail = cleaned_src[after..].trim_start();
        if let Some(after_as) = tail.strip_prefix("as") {
            let after_as_trim = after_as.trim_start();
            let hits_int = ["usize", "u64", "u128", "isize"].iter().any(|int_ty| {
                after_as_trim.starts_with(int_ty)
                    && after_as_trim
                        .as_bytes()
                        .get(int_ty.len())
                        .is_none_or(|&b| !is_ident_char(b))
            });
            if hits_int {
                violations.push(format!(
                    "{rel}:{line_no}: forbidden `as_ptr() as <int>` pointer-to-integer key (ABA hazard)"
                ));
            }
        }
        off = after;
    }
    // Forbid `std::ptr::from_ref(...).addr()` within the same statement (avoids unrelated socket `.addr()` hits)
    for stmt in cleaned_src.split(';') {
        if stmt.contains("from_ref(") && stmt.contains(".addr()") {
            violations.push(format!(
                "{rel}: forbidden `from_ref(...).addr()` pointer address key (ABA hazard)"
            ));
        }
    }

    // 2. `as *const <T> as usize` / `as *mut <T> as usize`
    for ptr_kw in ["*const", "*mut"] {
        let mut p_off = 0usize;
        while let Some(pos) = cleaned_src[p_off..].find(ptr_kw) {
            let abs = p_off + pos;
            let before = cleaned_src[..abs].trim_end();
            if let Some(before_as) = before.strip_suffix("as")
                && before_as
                    .as_bytes()
                    .last()
                    .is_none_or(|&b| !is_ident_char(b))
            {
                // Scan forward up to statement/expression terminator for `as usize`
                let start = abs + ptr_kw.len();
                let mut end = start;
                while end < len && !matches!(bytes[end], b';' | b',' | b')' | b'{' | b'}' | b'\n') {
                    end += 1;
                }
                let seg = &cleaned_src[start..end];
                let compact: String = seg.chars().filter(|c| !c.is_ascii_whitespace()).collect();
                if compact.contains("asusize") {
                    let line_no = cleaned_src[..abs].bytes().filter(|&b| b == b'\n').count() + 1;
                    violations.push(format!(
                        "{rel}:{line_no}: forbidden `as {ptr_kw} ... as usize` pointer-to-integer cast (ABA hazard)"
                    ));
                }
            }
            p_off = abs + ptr_kw.len();
        }
    }
}

#[test]
fn g12_hotpath_fast_screen_and_no_pointer_aba_keys() {
    let mut violations = Vec::new();

    // (a) SSE & WS capacity-shed rewriters must fast-screen before serde_json::from_*
    let targets = [
        (
            "backend/crates/apicloud-openai/src/sse.rs",
            "rewrite_capacity_shed_sse_event",
        ),
        (
            "backend/crates/apicloud-openai/src/ws.rs",
            "rewrite_capacity_shed_ws_frame",
        ),
    ];
    for (rel, target_fn) in targets {
        let raw = std::fs::read_to_string(repo_root().join(rel)).expect("read rs");
        let cleaned = strip_rust_comments(&extract_non_test_source(&raw));
        let mut found = false;
        for (fn_name, start_line, body) in extract_fn_bodies(&cleaned) {
            if fn_name == target_fn {
                found = true;
                check_g12_fast_screen_fn(&format!("{rel}:{start_line} `{fn_name}`"), &body, &mut violations);
            }
        }
        assert!(found, "G12 non-vacuous guard: `{target_fn}` not found in {rel}");
    }

    // (b) Ban pointer-to-usize ABA casts across all non-test crate src .rs files
    let mut files = collect_crate_src_rs_files();
    files.retain(|f| !is_test_only_file(&rel_path(f)));
    assert!(
        files.len() >= 20,
        "G12 non-vacuous guard: expected >= 20 non-test .rs files"
    );
    for file in files {
        let rel = rel_path(&file);
        let raw = std::fs::read_to_string(&file).expect("read rs");
        let cleaned = strip_rust_comments(&extract_non_test_source(&raw));
        check_g12_pointer_aba(&rel, &cleaned, &mut violations);
    }

    assert!(
        violations.is_empty(),
        "G12 violations:\n{}",
        violations.join("\n")
    );

    // Negative self-checks
    let mut bad_fast = Vec::new();
    check_g12_fast_screen_fn(
        "syn_ws.rs",
        r#"fn rewrite_capacity_shed_ws_frame(s: &str) -> Option<String> { let v = serde_json::from_str::<Value>(s).ok()?; if !may_contain_capacity_shed_marker(s.as_bytes()) { return None; } Some(v.to_string()) }"#,
        &mut bad_fast,
    );
    assert_eq!(bad_fast.len(), 1, "G12(a) must catch JSON parse before fast-screen: {bad_fast:?}");

    let mut bad_aba = Vec::new();
    let bad_aba_src = r#"
        let k1 = state.as_ptr() as usize;
        let k2 = self as *const _ as usize;
        let k3 = ptr as *mut u8 as usize;
    "#;
    check_g12_pointer_aba("syn_aba.rs", bad_aba_src, &mut bad_aba);
    assert_eq!(bad_aba.len(), 3, "G12(b) must catch all pointer-to-usize ABA casts: {bad_aba:?}");
}

// =============================================================================
// G13: InvalidationEvent completeness, eviction pairing & channel_monitor_l1 resync
// =============================================================================
fn parse_invalidation_event_variants(cache_src: &str) -> Vec<String> {
    let marker = "pub enum InvalidationEvent";
    let pos = cache_src
        .find(marker)
        .expect("pub enum InvalidationEvent not found");
    let after = &cache_src[pos + marker.len()..];
    let open = after.find('{').expect("InvalidationEvent open brace");
    let close = find_balanced_rust_delimiter(after, open, b'{', b'}')
        .expect("InvalidationEvent close brace");
    let body = &after[open + 1..close];
    let mut variants = Vec::new();
    for line in body.lines() {
        let t = line.trim();
        if t.is_empty() || t.starts_with("//") || t.starts_with("#[") {
            continue;
        }
        let ident: String = t
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
            .collect();
        if !ident.is_empty() {
            variants.push(ident);
        }
    }
    variants
}

fn check_g13_eviction_pairing(
    rel: &str,
    fn_name: &str,
    start_line: usize,
    body: &str,
    violations: &mut Vec<String>,
) -> (bool, bool, bool) {
    let mut saw_proxy_evict = false;
    let mut saw_account_evict = false;
    let mut saw_ewma_reset = false;

    if body.contains("evict_proxy(") {
        saw_proxy_evict = true;
        if !body.contains("http_pool.evict_proxy(") || !body.contains("ws_pool.evict_proxy(") {
            violations.push(format!(
                "{rel}:{start_line}: fn `{fn_name}` must evict proxy from BOTH `http_pool` and `ws_pool`"
            ));
        }
        if !body.contains("InvalidationEvent::ProxyEvict") {
            violations.push(format!(
                "{rel}:{start_line}: fn `{fn_name}` calls `evict_proxy` without broadcasting `InvalidationEvent::ProxyEvict`"
            ));
        }
    }

    // Ignore onboarding temp slot cleanup `evict_account(0)` (allowing whitespace)
    let evicts_real_account = body.contains("evict_account(")
        && body.split("evict_account(").skip(1).any(|after| {
            let compact: String = after
                .chars()
                .take_while(|c| *c != ')')
                .filter(|c| !c.is_ascii_whitespace())
                .collect();
            compact != "0"
        });
    if evicts_real_account {
        saw_account_evict = true;
        if !body.contains("http_pool.evict_account(") || !body.contains("ws_pool.evict_account(") {
            violations.push(format!(
                "{rel}:{start_line}: fn `{fn_name}` must evict account from BOTH `http_pool` and `ws_pool`"
            ));
        }
        if !body.contains("InvalidationEvent::EwmaReset") {
            violations.push(format!(
                "{rel}:{start_line}: fn `{fn_name}` calls `evict_account` without broadcasting `InvalidationEvent::EwmaReset`"
            ));
        }
    }

    if body.contains("ewma.reset_account(") {
        saw_ewma_reset = true;
        if !body.contains("InvalidationEvent::EwmaReset") {
            violations.push(format!(
                "{rel}:{start_line}: fn `{fn_name}` calls `ewma.reset_account` without broadcasting `InvalidationEvent::EwmaReset`"
            ));
        }
    }

    (saw_proxy_evict, saw_account_evict, saw_ewma_reset)
}

fn check_g13_lib_channel_monitor_resync(lib_cleaned: &str, violations: &mut Vec<String>) {
    // 1. `InvalidationEvent::Settings => { ... }` arm must invalidate channel_monitor_l1
    let settings_arms = extract_match_arms_for_pattern(lib_cleaned, "InvalidationEvent::Settings");
    if settings_arms.is_empty() {
        violations.push("backend/crates/apicloud-server/src/lib.rs: missing `InvalidationEvent::Settings` match arm".to_string());
    } else if !settings_arms
        .iter()
        .any(|(_, b)| b.contains("channel_monitor_l1.invalidate_all()"))
    {
        violations.push("backend/crates/apicloud-server/src/lib.rs: `InvalidationEvent::Settings` arm must call `channel_monitor_l1.invalidate_all()`".to_string());
    }

    // 2. Resync closure passed to `spawn_pubsub_listener_with_resync` must invalidate channel_monitor_l1
    let Some(pos) = lib_cleaned.find("spawn_pubsub_listener_with_resync(") else {
        violations.push("backend/crates/apicloud-server/src/lib.rs: missing `spawn_pubsub_listener_with_resync(` call".to_string());
        return;
    };
    let open_idx = pos + "spawn_pubsub_listener_with_resync".len();
    let Some(close_idx) = find_balanced_rust_delimiter(lib_cleaned, open_idx, b'(', b')') else {
        violations.push("backend/crates/apicloud-server/src/lib.rs: unbalanced `spawn_pubsub_listener_with_resync(...)`".to_string());
        return;
    };
    let args = split_top_level_rust_args(&lib_cleaned[open_idx + 1..close_idx]);
    let Some(resync_arg) = args.last() else {
        violations.push("backend/crates/apicloud-server/src/lib.rs: missing resync closure arg".to_string());
        return;
    };
    if !resync_arg.contains("channel_monitor_l1.invalidate_all()") {
        violations.push("backend/crates/apicloud-server/src/lib.rs: PubSub reconnect resync closure must call `channel_monitor_l1.invalidate_all()`".to_string());
    }
}

#[test]
fn g13_invalidation_event_and_cluster_eviction_completeness() {
    let mut violations = Vec::new();

    // (a) Every InvalidationEvent variant has a consumer arm and (except PricingOverrides) a producer publish
    let cache_rel = "backend/crates/apicloud-redis/src/cache.rs";
    let cache_raw = std::fs::read_to_string(repo_root().join(cache_rel)).expect("read cache.rs");
    let cache_cleaned = strip_rust_comments(&extract_non_test_source(&cache_raw));
    let variants = parse_invalidation_event_variants(&cache_cleaned);
    assert!(
        variants.len() >= 8,
        "G13 non-vacuous guard: expected >= 8 InvalidationEvent variants, found {}: {variants:?}",
        variants.len()
    );

    let mut prod_sources = Vec::new();
    for file in collect_crate_src_rs_files() {
        let rel = rel_path(&file);
        if is_test_only_file(&rel) {
            continue;
        }
        let raw = std::fs::read_to_string(&file).expect("read rs");
        let cleaned = strip_rust_comments(&extract_non_test_source(&raw));
        prod_sources.push((rel, cleaned));
    }

    for variant in &variants {
        let pat = format!("InvalidationEvent::{variant}");
        let consumed = prod_sources
            .iter()
            .any(|(_, src)| !extract_match_arms_for_pattern(src, &pat).is_empty());
        if !consumed {
            violations.push(format!(
                "G13(a): `{pat}` has no match consumption arm in non-test production code"
            ));
        }
        if variant == "PricingOverrides" {
            // Explicitly ops hot-reload only (triggered via Redis PubSub externally).
            continue;
        }
        let published = prod_sources.iter().any(|(_, src)| {
            let mut off = 0usize;
            while let Some(p) = src[off..].find("publish_invalidation") {
                let abs = off + p;
                if let Some(open_rel) = src[abs..].find('(') {
                    let open_idx = abs + open_rel;
                    if let Some(close_idx) =
                        find_balanced_rust_delimiter(src, open_idx, b'(', b')')
                    {
                        let args = &src[open_idx + 1..close_idx];
                        if contains_word(args, variant) && args.contains("InvalidationEvent::") {
                            return true;
                        }
                        off = close_idx + 1;
                        continue;
                    }
                }
                off = abs + "publish_invalidation".len();
            }
            false
        });
        if !published {
            violations.push(format!(
                "G13(a): `{pat}` has no `publish_invalidation*` producer call in non-test production code"
            ));
        }
    }

    // (b) Eviction & cluster broadcast pairing in admin_routes.rs + state.rs OAuth refresh
    let admin_rel = "backend/crates/apicloud-server/src/routes/admin_routes.rs";
    let admin_raw = std::fs::read_to_string(repo_root().join(admin_rel)).expect("read admin_routes.rs");
    let admin_cleaned = strip_rust_comments(&extract_non_test_source(&admin_raw));
    let mut proxy_evict_fns = 0usize;
    let mut account_evict_fns = 0usize;
    let mut ewma_reset_fns = 0usize;
    for (fn_name, start_line, body) in extract_fn_bodies(&admin_cleaned) {
        let (pe, ae, er) =
            check_g13_eviction_pairing(admin_rel, &fn_name, start_line, &body, &mut violations);
        if pe {
            proxy_evict_fns += 1;
        }
        if ae {
            account_evict_fns += 1;
        }
        if er {
            ewma_reset_fns += 1;
        }
    }
    assert!(
        proxy_evict_fns >= 2,
        "G13(b) non-vacuous guard: expected >= 2 proxy eviction fns in admin_routes.rs, found {proxy_evict_fns}"
    );
    assert!(
        account_evict_fns >= 3,
        "G13(b) non-vacuous guard: expected >= 3 account eviction fns in admin_routes.rs"
    );
    assert!(
        ewma_reset_fns >= 4,
        "G13(b) non-vacuous guard: expected >= 4 ewma.reset_account fns in admin_routes.rs, found {ewma_reset_fns}"
    );

    let state_rel = "backend/crates/apicloud-server/src/state.rs";
    let state_raw = std::fs::read_to_string(repo_root().join(state_rel)).expect("read state.rs");
    let state_cleaned = strip_rust_comments(&extract_non_test_source(&state_raw));
    let mut found_state_evict = false;
    for (fn_name, start_line, body) in extract_fn_bodies(&state_cleaned) {
        if body.contains("self.ws_pool.evict_account(") {
            found_state_evict = true;
            if !body.contains("InvalidationEvent::Scheduler") {
                violations.push(format!(
                    "{state_rel}:{start_line}: fn `{fn_name}` calls `self.ws_pool.evict_account` without broadcasting `InvalidationEvent::Scheduler`"
                ));
            }
        }
    }
    assert!(found_state_evict, "G13(b) non-vacuous guard: expected `self.ws_pool.evict_account` in state.rs");

    // (c) lib.rs Settings consumer & reconnect resync invalidate channel_monitor_l1
    let lib_rel = "backend/crates/apicloud-server/src/lib.rs";
    let lib_raw = std::fs::read_to_string(repo_root().join(lib_rel)).expect("read lib.rs");
    let lib_cleaned = strip_rust_comments(&extract_non_test_source(&lib_raw));
    check_g13_lib_channel_monitor_resync(&lib_cleaned, &mut violations);

    assert!(
        violations.is_empty(),
        "G13 violations:\n{}",
        violations.join("\n")
    );

    // Negative self-checks for (b) and (c)
    let mut bad_pair = Vec::new();
    check_g13_eviction_pairing(
        "syn_admin.rs",
        "bad_delete_proxy",
        1,
        "state.http_pool.evict_proxy(proxy_id);",
        &mut bad_pair,
    );
    assert_eq!(bad_pair.len(), 2, "G13(b) must catch missing ws_pool evict and missing ProxyEvict broadcast: {bad_pair:?}");

    let mut bad_lib = Vec::new();
    check_g13_lib_channel_monitor_resync(
        r#"
        match ev {
            InvalidationEvent::Settings => { st.reload_runtime_settings().await; }
            _ => {}
        }
        spawn_pubsub_listener_with_resync(r, c, n, move |ev| {}, move || { st.reload_runtime_settings().await; });
        "#,
        &mut bad_lib,
    );
    assert_eq!(bad_lib.len(), 2, "G13(c) must catch missing channel_monitor_l1.invalidate_all() in both Settings and resync: {bad_lib:?}");
}

// =============================================================================
// G14: WS/SSE protocol parity & WHAM CodexClientPolicy propagation
// =============================================================================
fn check_g14_ws_interrupted_guard(rel: &str, gw_cleaned: &str, violations: &mut Vec<String>) -> usize {
    let mut hits = 0usize;
    let needle = "\"UPSTREAM_WS_INTERRUPTED\"";
    let mut off = 0usize;
    while let Some(pos) = gw_cleaned[off..].find(needle) {
        let abs = off + pos;
        hits += 1;
        let line_no = gw_cleaned[..abs].bytes().filter(|&b| b == b'\n').count() + 1;
        // Find the innermost enclosing `if <cond> { ... }` containing `abs` instead of a blind byte window.
        let before = &gw_cleaned[..abs];
        let mut guard_found = false;
        let mut scan = before.len();
        let mut brace_bal: i32 = 0;
        while scan > 0 {
            scan -= 1;
            match before.as_bytes()[scan] {
                b'}' => brace_bal += 1,
                b'{' => {
                    if brace_bal == 0 {
                        let cond_end = scan;
                        let cond_start = before[..cond_end]
                            .rfind([';', '{', '}'])
                            .map(|p| p + 1)
                            .unwrap_or(0);
                        let header = before[cond_start..cond_end].trim_start();
                        if (header.starts_with("if ")
                            || header.starts_with("if\n")
                            || header.starts_with("else if "))
                            && header.contains("!forwarded_terminal_frame")
                        {
                            guard_found = true;
                            break;
                        }
                    } else {
                        brace_bal -= 1;
                    }
                }
                _ => {}
            }
        }
        if !guard_found {
            violations.push(format!(
                "{rel}:{line_no}: `UPSTREAM_WS_INTERRUPTED` fallback must be inside an enclosing `if` guarded by `!forwarded_terminal_frame`"
            ));
        }
        off = abs + needle.len();
    }
    hits
}

fn check_g14_wham_policy(
    rel: &str,
    cleaned_src: &str,
    is_oauth_rs: bool,
    violations: &mut Vec<String>,
) {
    // 1. Forbid `build_codex_oauth_client_headers(None)` in non-test production code
    let mut off = 0usize;
    while let Some(pos) = cleaned_src[off..].find("build_codex_oauth_client_headers(") {
        let abs = off + pos;
        let open_idx = abs + "build_codex_oauth_client_headers".len();
        if let Some(close_idx) = find_balanced_rust_delimiter(cleaned_src, open_idx, b'(', b')') {
            let arg = cleaned_src[open_idx + 1..close_idx].trim();
            if arg == "None" || arg == "Option::None" {
                let line_no = cleaned_src[..abs].bytes().filter(|&b| b == b'\n').count() + 1;
                violations.push(format!(
                    "{rel}:{line_no}: forbidden `build_codex_oauth_client_headers(None)` in non-test production code"
                ));
            }
            off = close_idx + 1;
            continue;
        }
        off = open_idx + 1;
    }

    // 2. Outside oauth.rs, forbid calling bare non-policy WHAM functions
    if !is_oauth_rs {
        for bare in [
            "fetch_wham_usage(",
            "fetch_wham_usage_at(",
            "fetch_wham_reset_credits(",
            "fetch_wham_reset_credits_at(",
            "consume_wham_reset_credit(",
            "consume_wham_reset_credit_at(",
            "fetch_subscription_expiry(",
            "fetch_subscription_expiry_at(",
        ] {
            let mut b_off = 0usize;
            while let Some(pos) = cleaned_src[b_off..].find(bare) {
                let abs = b_off + pos;
                let line_no = cleaned_src[..abs].bytes().filter(|&b| b == b'\n').count() + 1;
                violations.push(format!(
                    "{rel}:{line_no}: forbidden bare WHAM call `{bare}...)`; use `*_with_policy` variant"
                ));
                b_off = abs + bare.len();
            }
        }
    }
}

#[test]
fn g14_ws_sse_protocol_parity_and_wham_policy() {
    let mut violations = Vec::new();

    let gw_rel = "backend/crates/apicloud-server/src/routes/gateway_routes.rs";
    let gw_raw = std::fs::read_to_string(repo_root().join(gw_rel)).expect("read gateway_routes.rs");
    let gw_cleaned = strip_rust_comments(&extract_non_test_source(&gw_raw));

    // (a) WS post-commit UPSTREAM_WS_INTERRUPTED must be guarded by `!forwarded_terminal_frame`
    let ws_int_hits = check_g14_ws_interrupted_guard(gw_rel, &gw_cleaned, &mut violations);
    assert!(
        ws_int_hits >= 1,
        "G14(a) non-vacuous guard: expected >= 1 `UPSTREAM_WS_INTERRUPTED` in {gw_rel}"
    );

    // (b) Shared ACTIVE_PROGRESS_EVENT_TYPES / is_active_progress_event_type & classify_in_stream_client_4xx
    let sse_rel = "backend/crates/apicloud-openai/src/sse.rs";
    let sse_raw = std::fs::read_to_string(repo_root().join(sse_rel)).expect("read sse.rs");
    let sse_cleaned = strip_rust_comments(&extract_non_test_source(&sse_raw));
    if !sse_cleaned.contains("pub const ACTIVE_PROGRESS_EVENT_TYPES")
        || !sse_cleaned.contains("pub fn is_active_progress_event_type")
    {
        violations.push(format!(
            "{sse_rel}: must export `ACTIVE_PROGRESS_EVENT_TYPES` and `is_active_progress_event_type`"
        ));
    }
    if sse_cleaned.matches("is_active_progress_event_type(").count() < 2 {
        violations.push(format!(
            "{sse_rel}: must call `is_active_progress_event_type(...)` inside SSE inspection"
        ));
    }
    if !gw_cleaned.contains("is_active_progress_event_type(") {
        violations.push(format!(
            "{gw_rel}: WS handler must reuse `is_active_progress_event_type(...)`"
        ));
    }
    let c4xx_calls = gw_cleaned.matches("classify_in_stream_client_4xx(").count();
    if c4xx_calls < 4 {
        // 1 definition + >= 3 call sites (pre-commit SSE, post-commit SSE, WS)
        violations.push(format!(
            "{gw_rel}: expected `classify_in_stream_client_4xx(` def + >= 3 call sites (SSE & WS), found {c4xx_calls}"
        ));
    }

    // (c) WHAM CodexClientPolicy propagation across oauth.rs & all other non-test src files
    let oauth_rel = "backend/crates/apicloud-openai/src/oauth.rs";
    let oauth_raw = std::fs::read_to_string(repo_root().join(oauth_rel)).expect("read oauth.rs");
    let oauth_cleaned = strip_rust_comments(&extract_non_test_source(&oauth_raw));
    let mut wham_at_profile_fns = 0usize;
    for (fn_name, start_line, body) in extract_fn_bodies(&oauth_cleaned) {
        if fn_name.ends_with("_at_with_profile") {
            wham_at_profile_fns += 1;
            if !body.contains("with_codex_wham_headers_for_profile(")
                || !contains_word(&body, "codex_cfg")
            {
                violations.push(format!(
                    "{oauth_rel}:{start_line}: `{fn_name}` must forward `codex_cfg` into `with_codex_wham_headers_for_profile`"
                ));
            }
        }
    }
    assert!(
        wham_at_profile_fns >= 4,
        "G14(c) non-vacuous guard: expected >= 4 `*_at_with_profile` WHAM fns in oauth.rs, found {wham_at_profile_fns}"
    );

    let admin_rel = "backend/crates/apicloud-server/src/routes/admin_routes.rs";
    let admin_raw = std::fs::read_to_string(repo_root().join(admin_rel)).expect("read admin_routes.rs");
    let admin_cleaned = strip_rust_comments(&extract_non_test_source(&admin_raw));
    let policy_calls = admin_cleaned.matches("_with_policy(").count()
        + admin_cleaned.matches("_with_profile(").count();
    assert!(
        policy_calls >= 6,
        "G14(c) non-vacuous guard: expected >= 6 `*_with_policy(` / `*_with_profile(` calls in admin_routes.rs, found {policy_calls}"
    );

    let mut files = collect_crate_src_rs_files();
    files.retain(|f| !is_test_only_file(&rel_path(f)));
    for file in files {
        let rel = rel_path(&file);
        let raw = std::fs::read_to_string(&file).expect("read rs");
        let cleaned = strip_rust_comments(&extract_non_test_source(&raw));
        check_g14_wham_policy(&rel, &cleaned, rel == oauth_rel, &mut violations);
    }

    assert!(
        violations.is_empty(),
        "G14 violations:\n{}",
        violations.join("\n")
    );

    // Negative self-checks
    let mut bad_ws = Vec::new();
    let bad_ws_hits = check_g14_ws_interrupted_guard(
        "syn_gw.rs",
        r#"if turn_failed && !turn_completed { let c = "UPSTREAM_WS_INTERRUPTED"; }"#,
        &mut bad_ws,
    );
    assert_eq!(bad_ws_hits, 1);
    assert_eq!(bad_ws.len(), 1, "G14(a) must catch missing `!forwarded_terminal_frame` guard");

    let mut bad_wham = Vec::new();
    check_g14_wham_policy(
        "syn_admin.rs",
        r#"let _ = build_codex_oauth_client_headers(None); let _ = fetch_wham_usage(&pool, 1, None, "t", None).await;"#,
        false,
        &mut bad_wham,
    );
    assert_eq!(bad_wham.len(), 2, "G14(c) must catch None policy header and bare WHAM call: {bad_wham:?}");
}

// =============================================================================
// G15: Multi-account integration tests must disable weighted scheduling
//      (or carry an explicit `// WEIGHTED-SAFE:` rationale comment)
// =============================================================================
fn count_account_creations(cleaned_body: &str) -> usize {
    let mut cnt = 0usize;
    for helper in ["create_account(", "seed_apikey_account(", "insert_account("] {
        let mut off = 0usize;
        while let Some(pos) = cleaned_body[off..].find(helper) {
            let abs = off + pos;
            let left_ok = abs == 0 || !is_ident_char(cleaned_body.as_bytes()[abs - 1]);
            if left_ok {
                cnt += 1;
            }
            off = abs + helper.len();
        }
    }
    for (_, lit) in extract_string_literals(cleaned_body) {
        let low = lit.to_ascii_lowercase();
        let mut off = 0usize;
        while let Some(pos) = low[off..].find("insert") {
            let abs = off + pos;
            let left_ok = abs == 0 || !is_ident_char(low.as_bytes()[abs - 1]);
            let rest = low[abs + "insert".len()..].trim_start();
            if left_ok
                && let Some(after_into) = rest.strip_prefix("into")
            {
                let after_into_trim = after_into.trim_start();
                if let Some(after_tbl) = after_into_trim.strip_prefix("accounts")
                    && after_tbl
                        .as_bytes()
                        .first()
                        .is_none_or(|&b| !is_ident_char(b))
                {
                    cnt += 1;
                }
            }
            off = abs + "insert".len();
        }
    }
    cnt
}

fn check_g15_source(rel: &str, content: &str) -> (usize, Vec<String>) {
    let lines: Vec<&str> = content.lines().collect();
    let mut multi_account_tests = 0usize;
    let mut violations = Vec::new();
    let mut i = 0usize;

    while i < lines.len() {
        let trimmed = lines[i].trim();
        if trimmed.starts_with("#[tokio::test") || trimmed.starts_with("#[test") {
            let attr_start = i;
            let mut comment_start = attr_start;
            while comment_start > 0 {
                let prev = lines[comment_start - 1].trim();
                if prev.starts_with("//") || prev.starts_with("#[") {
                    comment_start -= 1;
                } else {
                    break;
                }
            }
            let mut j = i + 1;
            while j < lines.len() {
                let t = lines[j].trim();
                if t.is_empty() || t.starts_with("#[") || t.starts_with("//") {
                    j += 1;
                } else {
                    break;
                }
            }
            if j < lines.len()
                && let Some(fn_pos) = lines[j].find("fn ")
            {
                let fn_name = lines[j][fn_pos + 3..]
                    .split(['(', '<', ' '])
                    .next()
                    .unwrap_or("unknown");
                let mut lex = RustBraceLexerState::default();
                let mut depth = 0i32;
                let mut entered = false;
                let mut k = j;
                while k < lines.len() {
                    let (o, c, _) = scan_line_code_braces(lines[k], &mut lex);
                    depth += o - c;
                    if o > 0 {
                        entered = true;
                    }
                    if entered && depth <= 0 {
                        break;
                    }
                    k += 1;
                }
                let raw_with_comments = lines[comment_start..=k.min(lines.len() - 1)].join("\n");
                let raw_body = lines[j..=k.min(lines.len() - 1)].join("\n");
                let cleaned_body = strip_rust_comments(&raw_body);
                let cnt = count_account_creations(&cleaned_body);
                if cnt >= 2 {
                    multi_account_tests += 1;
                    let compact_code: String = cleaned_body
                        .chars()
                        .filter(|c| !c.is_ascii_whitespace())
                        .collect();
                    let disables_weighted = compact_code.contains("weighted_enabled=false")
                        || compact_code.contains("weighted_enabled:false");
                    let has_safe_marker = raw_with_comments.contains("WEIGHTED-SAFE:");
                    if !disables_weighted && !has_safe_marker {
                        violations.push(format!(
                            "{rel}:{}: test `{fn_name}` creates {cnt} upstream accounts without `weighted_enabled = false` or `// WEIGHTED-SAFE:` rationale",
                            j + 1
                        ));
                    }
                }
                i = k + 1;
                continue;
            }
        }
        i += 1;
    }

    (multi_account_tests, violations)
}

#[test]
fn g15_multi_account_tests_disable_weighted_scheduling() {
    let tests_dir = repo_root().join("backend/crates/apicloud-server/tests");
    let mut files = Vec::new();
    collect_files_with_ext(&tests_dir, "rs", &mut files);
    files.retain(|f| !rel_path(f).ends_with("/architecture_guard_tests.rs"));
    files.sort();
    assert!(
        !files.is_empty(),
        "G15 non-vacuous guard: expected integration test files under {tests_dir:?}"
    );

    let mut total_multi = 0usize;
    let mut violations = Vec::new();
    for file in files {
        let rel = rel_path(&file);
        let content = std::fs::read_to_string(&file).expect("read test rs");
        let (cnt, mut file_viols) = check_g15_source(&rel, &content);
        total_multi += cnt;
        violations.append(&mut file_viols);
    }

    assert!(
        total_multi >= 10,
        "G15 non-vacuous guard: expected >= 10 multi-account tests"
    );

    // Self-check non-vacuity before asserting repository violations
    let bad_sample = r#"
        #[tokio::test]
        async fn test_multi_without_disable() {
            let _a1 = create_account(&pool, "a1").await;
            let _a2 = create_account(&pool, "a2").await;
        }
    "#;
    let (bad_cnt, bad_hits) = check_g15_source("synthetic.rs", bad_sample);
    assert_eq!(bad_cnt, 1);
    assert_eq!(bad_hits.len(), 1, "G15 self-check must flag multi-account test without weighted_enabled = false");

    let good_sample = r#"
        // WEIGHTED-SAFE: asserts aggregate pool behavior independent of selection order
        #[tokio::test]
        async fn test_multi_with_marker() {
            let _a1 = create_account(&pool, "a1").await;
            let _a2 = create_account(&pool, "a2").await;
        }
        #[tokio::test]
        async fn test_multi_with_disabled() {
            settings.scheduler.weighted_enabled = false;
            let _a1 = create_account(&pool, "a1").await;
            let _a2 = create_account(&pool, "a2").await;
        }
    "#;
    let (good_cnt, good_hits) = check_g15_source("synthetic_ok.rs", good_sample);
    assert_eq!(good_cnt, 2);
    assert!(good_hits.is_empty(), "G15 self-check must allow WEIGHTED-SAFE and weighted_enabled = false: {good_hits:?}");

    assert!(
        violations.is_empty(),
        "G15 violations:\n{}",
        violations.join("\n")
    );
}

// ---------------------------------------------------------------------------
// G16: Cross-table personal quota + per-key usage snapshot isolation
//      `list_member_keys` must read `users` and `api_keys` inside a single
//      `REPEATABLE READ READ ONLY` transaction so personal overview and per-key
//      usage never diverge across separate queries or concurrent billing writes.
// ---------------------------------------------------------------------------

fn check_g16_list_member_keys_body(body: &str) -> Vec<String> {
    let code = strip_rust_comments(body);
    let mut violations = Vec::new();
    let begin_idx = code.find(".begin()");
    let iso_idx = code.find("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY");
    let users_idx = code.find("FROM users");
    let keys_idx = code.find("FROM api_keys");
    let commit_idx = code.find("tx.commit()");

    if begin_idx.is_none() {
        violations.push("missing `.begin()` transaction for cross-table snapshot read".to_string());
    }
    if iso_idx.is_none() {
        violations.push(
            "missing `SET TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY`".to_string(),
        );
    }
    if users_idx.is_none() || keys_idx.is_none() {
        violations.push(
            "must query both `FROM users` and `FROM api_keys` in the same handler".to_string(),
        );
    }
    for banned in [
        ".fetch_all(&state.db)",
        ".fetch_optional(&state.db)",
        ".fetch_one(&state.db)",
        ".fetch(&state.db)",
        ".execute(&state.db)",
        "= &state.db",
    ] {
        let compact_code: String = code.chars().filter(|c| !c.is_ascii_whitespace()).collect();
        let compact_banned: String = banned.chars().filter(|c| !c.is_ascii_whitespace()).collect();
        if compact_code.contains(&compact_banned) {
            violations.push(format!(
                "must execute queries/statements on `&mut *tx`, not directly via `{banned}`"
            ));
        }
    }
    if commit_idx.is_none() {
        violations.push(
            "must explicitly commit the read-only transaction to release connection promptly"
                .to_string(),
        );
    }
    if let (Some(b), Some(i), Some(u), Some(k), Some(c)) =
        (begin_idx, iso_idx, users_idx, keys_idx, commit_idx)
        && !(b < i && i < u && i < k && u < c && k < c)
    {
        violations.push(
            "transaction ordering violation: require .begin() < SET TRANSACTION ... < (FROM users & FROM api_keys) < tx.commit()".to_string(),
        );
    }
    if !code.contains("\"USER_NOT_FOUND\"") || !code.contains("AppError::unauthorized(") {
        violations.push(
            "must fail closed with 401 `AppError::unauthorized(\"USER_NOT_FOUND\", ...)` when user row is soft-deleted".to_string(),
        );
    }
    for field in ["\"keys\"", "\"quota\"", "\"concurrency_limit\"", "\"rpm_limit\""] {
        if !code.contains(field) {
            violations.push(format!("response payload missing same-snapshot field {field}"));
        }
    }
    violations
}

#[test]
fn g16_cross_table_quota_snapshot_isolation() {
    let member_routes_path =
        repo_root().join("backend/crates/apicloud-server/src/routes/member_routes.rs");
    let raw = std::fs::read_to_string(&member_routes_path).expect("read member_routes.rs");
    let prod_src = extract_non_test_source(&raw);
    let fns = extract_fn_bodies(&prod_src);
    let (_, _, list_body) = fns
        .iter()
        .find(|(name, _, _)| name == "list_member_keys")
        .expect("G16 non-vacuous guard: list_member_keys must exist in member_routes.rs");

    // Self-check non-vacuity: broken implementations must be caught
    let bad_split_queries = r#"{
        // SET TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY
        let rows = sqlx::query("SELECT * FROM api_keys WHERE user_id = $1")
            .fetch_all(&state.db).await?;
        Ok(Json(json!({ "keys": rows })))
    }"#;
    let bad_hits = check_g16_list_member_keys_body(bad_split_queries);
    assert!(
        bad_hits.len() >= 5,
        "G16 self-check must ignore comments and reject non-transactional / quota-less list_member_keys, got: {bad_hits:?}"
    );

    let bad_direct_db = r#"{
        let mut tx = state.db.begin().await?;
        sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY").execute(&state.db).await?;
        let _u = sqlx::query("SELECT 1 FROM users").fetch_optional(&state.db).await?;
        let _k = sqlx::query("SELECT 1 FROM api_keys").fetch_all(&mut *tx).await?;
        tx.commit().await?;
        let _err = AppError::unauthorized("USER_NOT_FOUND", "missing");
        Ok(json!({ "keys": [], "quota": {}, "concurrency_limit": 1, "rpm_limit": null }))
    }"#;
    let direct_hits = check_g16_list_member_keys_body(bad_direct_db);
    assert_eq!(
        direct_hits.len(),
        2,
        "G16 self-check must catch direct `&state.db` execute & fetch_optional bypassing `&mut *tx`: {direct_hits:?}"
    );

    let bad_ordering = r#"{
        let mut tx = state.db.begin().await?;
        let _u = sqlx::query("SELECT 1 FROM users").fetch_optional(&mut *tx).await?;
        sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY").execute(&mut *tx).await?;
        let _k = sqlx::query("SELECT 1 FROM api_keys").fetch_all(&mut *tx).await?;
        tx.commit().await?;
        let _err = AppError::unauthorized("USER_NOT_FOUND", "missing");
        Ok(json!({ "keys": [], "quota": {}, "concurrency_limit": 1, "rpm_limit": null }))
    }"#;
    let order_hits = check_g16_list_member_keys_body(bad_ordering);
    assert_eq!(
        order_hits.len(),
        1,
        "G16 self-check must catch SET TRANSACTION placed after FROM users: {order_hits:?}"
    );

    let violations = check_g16_list_member_keys_body(list_body);
    assert!(
        violations.is_empty(),
        "G16 violations in member_routes.rs::list_member_keys:\n{}",
        violations.join("\n")
    );
}

// =============================================================================
// Lexer self-check: single-line `#[cfg(test)]` must not swallow production code
// =============================================================================
#[test]
fn lexer_single_line_cfg_test_does_not_swallow_prod() {
    let sample = r##"
#[cfg(test)] fn helper() { let _ = "TEST_ONLY"; }
#[allow(dead_code)] #[cfg(test)] mod t { fn x() { let _ = "TEST_ONLY"; } }
// comment mentioning #[cfg(test)] must NOT swallow next fn
pub fn prod_fn() { let _ = "PROD_LINE"; }
pub fn prod_str() -> &'static str { let _ = "#[cfg(test)]"; "PROD_STR" }
"##;
    let prod = extract_non_test_source(sample);
    assert!(!prod.contains("TEST_ONLY"), "cfg(test) items must be stripped");
    assert!(
        prod.contains("PROD_LINE") && prod.contains("PROD_STR"),
        "single-line #[cfg(test)] or comment/string mentions must NOT swallow subsequent production fn"
    );
}

// =============================================================================
// G14++ / G9++ parity invariants: PostCompleteDrain, SlowReasoningCommit,
// HTTP <-> WS budget & single-source event/error helpers
// =============================================================================
fn check_g14_http_ws_parity(gw_cleaned: &str, sse_cleaned: &str) -> Vec<String> {
    let mut violations = Vec::new();
    // 1. WS must reuse `compute_failover_wall_budget` and never hardcode `> 512 * 1024` wall budget split
    if !gw_cleaned.contains("ws_failover_wall_budget = compute_failover_wall_budget(") {
        violations.push(
            "run_ws_session must compute `ws_failover_wall_budget` via `compute_failover_wall_budget(...)`"
                .to_string(),
        );
    }
    if gw_cleaned.contains("text.len() > 512 * 1024") {
        violations.push(
            "forbidden hardcoded `text.len() > 512 * 1024` WS failover budget split (starves Hop 2 on large payloads)"
                .to_string(),
        );
    }
    // 2. Single-source error & event helpers must be used across both SSE and WS
    if !sse_cleaned.contains("is_invalid_encrypted_or_account_bound_error(") {
        violations.push(
            "sse.rs must call `is_invalid_encrypted_or_account_bound_error(...)` instead of ad-hoc substring checks"
                .to_string(),
        );
    }
    if !gw_cleaned.contains("is_invalid_encrypted_or_account_bound_error(") {
        violations.push(
            "gateway_routes.rs WS/classifier must call `is_invalid_encrypted_or_account_bound_error(...)`"
                .to_string(),
        );
    }
    if !gw_cleaned.contains("is_safety_buffering_metadata_event(") {
        violations.push(
            "gateway_routes.rs WS turn loop must reuse `is_safety_buffering_metadata_event(...)`"
                .to_string(),
        );
    }
    if !gw_cleaned.contains("is_semantic_delta_event_type(") {
        violations.push(
            "gateway_routes.rs WS turn loop must reuse `is_semantic_delta_event_type(...)`"
                .to_string(),
        );
    }
    // 3. PostCompleteDrain must precede DisconnectDrain and normalize UpstreamReadError
    let pcd = gw_cleaned.find("if let Some(dl) = post_complete_drain_deadline");
    let dcd = gw_cleaned.find("else if let Some(dl) = disconnect_drain_deadline");
    match (pcd, dcd) {
        (Some(p), Some(d)) if p < d => {}
        _ => violations.push(
            "SSE loop must evaluate `post_complete_drain_deadline` strictly before `disconnect_drain_deadline`"
                .to_string(),
        ),
    }
    if !gw_cleaned.contains("SseAbortReason::IdleTimeout | SseAbortReason::UpstreamReadError") {
        violations.push(
            "`normalize_post_commit_sse_abort` must normalize both `IdleTimeout` and `UpstreamReadError` after `response.completed`"
                .to_string(),
        );
    }
    if !gw_cleaned.contains("should_commit_sse_on_stage_timeout(") {
        violations.push(
            "SSE staging timeout must delegate to `should_commit_sse_on_stage_timeout(...)`"
                .to_string(),
        );
    }
    violations
}

#[test]
fn g14_http_ws_parity_and_drain_invariants() {
    let gw_raw = std::fs::read_to_string(
        repo_root().join("backend/crates/apicloud-server/src/routes/gateway_routes.rs"),
    )
    .expect("read gateway_routes.rs");
    let sse_raw = std::fs::read_to_string(
        repo_root().join("backend/crates/apicloud-openai/src/sse.rs"),
    )
    .expect("read sse.rs");
    let gw_cleaned = strip_rust_comments(&extract_non_test_source(&gw_raw));
    let sse_cleaned = strip_rust_comments(&extract_non_test_source(&sse_raw));

    let bad = check_g14_http_ws_parity(
        "if text.len() > 512 * 1024 { 60 } else { 90 }",
        "if code == \"invalid_encrypted_content\" {}",
    );
    assert!(
        bad.len() >= 7,
        "G14++ self-check must reject drifted WS budget / missing shared helpers / missing drain ordering: {bad:?}"
    );

    let violations = check_g14_http_ws_parity(&gw_cleaned, &sse_cleaned);
    assert!(
        violations.is_empty(),
        "G14++ HTTP/WS parity violations:\n{}",
        violations.join("\n")
    );
}

// =============================================================================
// G17: All outbound HTTP/WS/OAuth `.send()` & stream-read error paths must
//      use `handle_transport_error` (H2 source chain + scoped evict + redact
//      BEFORE truncate) and never log raw `error = %e`.
// =============================================================================
fn check_g17_transport_redaction_and_pool_handling(
    pool_cleaned: &str,
    ws_cleaned: &str,
    oauth_cleaned: &str,
    gw_cleaned: &str,
) -> Vec<String> {
    let mut violations = Vec::new();
    // 1. `format_redacted_error_source_chain` must redact BEFORE truncating
    let fns = extract_fn_bodies(pool_cleaned);
    match fns
        .iter()
        .find(|(name, _, _)| name == "format_redacted_error_source_chain")
    {
        Some((_, _, red_body)) => {
            let redact_pos = red_body.find("redact_transport_error_for_log(");
            let take_pos = red_body.find(".take(400)");
            match (redact_pos, take_pos) {
                (Some(r), Some(t)) if r < t => {}
                _ => violations.push(
                    "pool.rs::format_redacted_error_source_chain must call `redact_transport_error_for_log` BEFORE `.take(400)`"
                        .to_string(),
                ),
            }
        }
        None => violations.push("pool.rs missing `format_redacted_error_source_chain`".to_string()),
    }

    // 2. ws.rs must invoke `handle_transport_error` >= 2 times (dial + upgrade) and never log raw `error = %e`
    let ws_calls = ws_cleaned.matches("handle_transport_error(").count();
    if ws_calls < 2 {
        violations.push(format!(
            "ws.rs must call `handle_transport_error(` for both dial & upgrade errors (found {ws_calls})"
        ));
    }
    let has_raw_err_log = |src: &str| -> bool {
        let compact: String = src.chars().filter(|c| !c.is_ascii_whitespace()).collect();
        compact.contains("error=%e,")
            || compact.contains("error=%e)")
            || compact.contains("error=%err,")
            || compact.contains("error=%err)")
    };
    if has_raw_err_log(ws_cleaned) {
        violations.push("ws.rs logs raw unredacted `error = %e`".to_string());
    }

    // 3. oauth.rs must route all 6 `.send()` errors through `handle_oauth_transport_error` -> `handle_transport_error`
    let oauth_sends = oauth_cleaned.matches(".send()").count();
    let oauth_handlers = oauth_cleaned.matches("handle_oauth_transport_error(").count();
    if oauth_sends < 6 || oauth_handlers < oauth_sends + 1 {
        violations.push(format!(
            "oauth.rs must route all {oauth_sends} `.send()` failures through `handle_oauth_transport_error` (found {oauth_handlers} mentions including def)"
        ));
    }
    if has_raw_err_log(oauth_cleaned) {
        violations.push("oauth.rs logs raw unredacted `error = %e`".to_string());
    }

    // 4. gateway_routes.rs must use `handle_transport_error` for send & SSE read errors (>= 4)
    let gw_handlers = gw_cleaned.matches("handle_transport_error(").count();
    if gw_handlers < 4 {
        violations.push(format!(
            "gateway_routes.rs must call `handle_transport_error(` across HTTP send, /v1/models send, SSE staging read, and SSE post-commit read (found {gw_handlers})"
        ));
    }
    if gw_cleaned.contains("read_response_bytes_bounded(") {
        violations.push(
            "gateway_routes.rs should use `read_response_bytes_bounded_tracked(` for upstream account-bound body reads"
                .to_string(),
        );
    }
    // 5. No bare `error = %e` in upstream SSE read warnings
    if gw_cleaned.contains("Upstream SSE read error during staging: {e}")
        || gw_cleaned.contains("Upstream SSE chunk error post-commit: {e}")
    {
        violations.push(
            "gateway_routes.rs logs unredacted `{e}` on SSE read errors".to_string(),
        );
    }
    violations
}

#[test]
fn g17_all_outbound_transport_errors_h2_evict_and_redact() {
    let pool_raw = std::fs::read_to_string(
        repo_root().join("backend/crates/apicloud-openai/src/pool.rs"),
    )
    .expect("read pool.rs");
    let ws_raw = std::fs::read_to_string(
        repo_root().join("backend/crates/apicloud-openai/src/ws.rs"),
    )
    .expect("read ws.rs");
    let oauth_raw = std::fs::read_to_string(
        repo_root().join("backend/crates/apicloud-openai/src/oauth.rs"),
    )
    .expect("read oauth.rs");
    let gw_raw = std::fs::read_to_string(
        repo_root().join("backend/crates/apicloud-server/src/routes/gateway_routes.rs"),
    )
    .expect("read gateway_routes.rs");

    let bad = check_g17_transport_redaction_and_pool_handling(
        "fn format_redacted_error_source_chain(e: &str) { let s = e.chars().take(400); redact_transport_error_for_log(&s); }",
        "warn!(error = %e, \"fail\");",
        "req.send(); warn!(error = %e, \"fail\");",
        "read_response_bytes_bounded(r, 1, d); Upstream SSE read error during staging: {e}",
    );
    assert!(
        bad.len() >= 6,
        "G17 self-check must catch truncate-before-redact, missing handle_transport_error, and raw %e: {bad:?}"
    );

    let violations = check_g17_transport_redaction_and_pool_handling(
        &strip_rust_comments(&extract_non_test_source(&pool_raw)),
        &strip_rust_comments(&extract_non_test_source(&ws_raw)),
        &strip_rust_comments(&extract_non_test_source(&oauth_raw)),
        &strip_rust_comments(&extract_non_test_source(&gw_raw)),
    );
    assert!(
        violations.is_empty(),
        "G17 violations:\n{}",
        violations.join("\n")
    );

    // Verify every `.send()` in admin_routes.rs is explicitly annotated as `// NON-POOL-PROBE:`
    let admin_raw = std::fs::read_to_string(
        repo_root().join("backend/crates/apicloud-server/src/routes/admin_routes.rs"),
    )
    .expect("read admin_routes.rs");
    let admin_lines: Vec<(usize, &str, bool)> = split_rust_non_test_lines(&admin_raw);
    let mut admin_sends = 0usize;
    for idx in 0..admin_lines.len() {
        let (ln, line, is_test) = admin_lines[idx];
        if is_test || !line.contains(".send()") {
            continue;
        }
        admin_sends += 1;
        let prev = if idx > 0 { admin_lines[idx - 1].1 } else { "" };
        assert!(
            line.contains("NON-POOL-PROBE") || prev.contains("NON-POOL-PROBE"),
            "admin_routes.rs:{ln}: outbound `.send()` must be annotated `// NON-POOL-PROBE:` or use `handle_transport_error`"
        );
    }
    assert!(admin_sends >= 3, "G17 non-vacuous guard: expected >= 3 admin probe `.send()` sites");
}

// =============================================================================
// G18: EWMA `record_success` must receive per-hop latency, never cumulative
//      `started.elapsed()` / `turn_started.elapsed()` / `first_token_ms` / `first_ms`.
// =============================================================================
fn check_g18_ewma_per_hop_latency(rel: &str, cleaned_src: &str) -> (usize, Vec<String>) {
    let mut calls = 0usize;
    let mut violations = Vec::new();
    let needle = "ewma.record_success(";
    let mut off = 0usize;
    while let Some(pos) = cleaned_src[off..].find(needle) {
        let abs = off + pos;
        let open_idx = abs + "ewma.record_success".len();
        if let Some(close_idx) = find_balanced_rust_delimiter(cleaned_src, open_idx, b'(', b')') {
            calls += 1;
            let args = split_top_level_rust_args(&cleaned_src[open_idx + 1..close_idx]);
            if let Some(lat_arg) = args.get(1) {
                let t = lat_arg.trim();
                for forbidden in ["started.elapsed", "turn_started.elapsed", "first_token_ms", "first_ms"] {
                    if contains_word(t, forbidden) || t.contains(forbidden) {
                        let line_no = cleaned_src[..abs].bytes().filter(|&b| b == b'\n').count() + 1;
                        violations.push(format!(
                            "{rel}:{line_no}: `ewma.record_success` passes cross-hop/cumulative `{t}` instead of per-hop latency"
                        ));
                    }
                }
            }
            off = close_idx + 1;
            continue;
        }
        off = open_idx + 1;
    }
    (calls, violations)
}

#[test]
fn g18_ewma_per_hop_ttft_isolation() {
    let gw_rel = "backend/crates/apicloud-server/src/routes/gateway_routes.rs";
    let gw_raw = std::fs::read_to_string(repo_root().join(gw_rel)).expect("read gateway_routes.rs");
    let gw_cleaned = strip_rust_comments(&extract_non_test_source(&gw_raw));

    let (bad_calls, bad_viols) = check_g18_ewma_per_hop_latency(
        "syn.rs",
        "state.ewma.record_success(id, started.elapsed().as_millis() as f64); state.ewma.record_success(id, first_ms);",
    );
    assert_eq!(bad_calls, 2);
    assert_eq!(bad_viols.len(), 2, "G18 self-check must reject cumulative TTFT args: {bad_viols:?}");

    let (calls, violations) = check_g18_ewma_per_hop_latency(gw_rel, &gw_cleaned);
    assert!(
        calls >= 2,
        "G18 non-vacuous guard: expected >= 2 `ewma.record_success(` calls (unified SSE + WS) in {gw_rel}, found {calls}"
    );
    assert!(
        violations.is_empty(),
        "G18 violations:\n{}",
        violations.join("\n")
    );
}

// =============================================================================
// G19: Single-entry `try_strip_encrypted_for_retry` across all 4 retry paths
//      and zero SLA pollution for ClientOrPolicyError / InvalidEncryptedContent
// =============================================================================
fn check_g19_encrypted_strip_single_entry(gw_cleaned: &str) -> Vec<String> {
    let mut violations = Vec::new();
    let fns = extract_fn_bodies(gw_cleaned);
    let helper_body = fns
        .iter()
        .find(|(n, _, _)| n == "try_strip_encrypted_for_retry")
        .map(|(_, _, b)| b.as_str());
    match helper_body {
        Some(b) => {
            let pre_pos = b.find("has_unstrippable_account_bound_reference(");
            let strip_pos = b.find("strip_invalid_encrypted_content_in_value(");
            match (pre_pos, strip_pos) {
                (Some(pre), Some(strip)) => {
                    if pre >= strip {
                        violations.push(
                            "try_strip_encrypted_for_retry must call `has_unstrippable_account_bound_reference(` strictly before `strip_invalid_encrypted_content_in_value(`"
                                .to_string(),
                        );
                    }
                }
                (None, _) => {
                    violations.push(
                        "try_strip_encrypted_for_retry must check `has_unstrippable_account_bound_reference(`"
                            .to_string(),
                    );
                }
                (Some(_), None) => {
                    violations.push(
                        "try_strip_encrypted_for_retry must call `strip_invalid_encrypted_content_in_value(`"
                            .to_string(),
                    );
                }
            }
            let compact: String = b.chars().filter(|c| !c.is_whitespace()).collect();
            let after_strip = strip_pos
                .and_then(|_| compact.find("strip_invalid_encrypted_content_in_value("))
                .map(|idx| &compact[idx..])
                .unwrap_or(compact.as_str());
            let has_empty_input_guard = after_strip
                .find("get(\"input\")")
                .zip(after_strip.find("is_empty()"))
                .is_some_and(|(get_pos, empty_pos)| get_pos < empty_pos);
            if !has_empty_input_guard {
                violations.push(
                    "try_strip_encrypted_for_retry must reject retrying when stripped `input` is empty (`get(\"input\")` + `is_empty()`)"
                        .to_string(),
                );
            }
        }
        None => violations.push("missing `try_strip_encrypted_for_retry` helper".to_string()),
    }
    let direct_calls = gw_cleaned
        .matches("strip_invalid_encrypted_content_in_value(")
        .count();
    if direct_calls != 1 {
        violations.push(format!(
            "gateway_routes.rs must call `strip_invalid_encrypted_content_in_value(` only once (inside `try_strip_encrypted_for_retry`), found {direct_calls}"
        ));
    }
    let retry_calls = gw_cleaned
        .matches("try_strip_encrypted_for_retry(")
        .count()
        .saturating_sub(gw_cleaned.matches("fn try_strip_encrypted_for_retry(").count());
    if retry_calls < 4 {
        violations.push(format!(
            "gateway_routes.rs must route all 4 channels (HTTP 400 / SSE / NonStream-SSE / WS) through `try_strip_encrypted_for_retry(` (found {retry_calls} call sites)"
        ));
    }
    if gw_cleaned.contains("UPSTREAM_ENCRYPTED_CONTENT_FAILED") {
        violations.push(
            "gateway_routes.rs must return 400 INVALID_REQUEST_ERROR (non-SLA), not 502 UPSTREAM_ENCRYPTED_CONTENT_FAILED"
                .to_string(),
        );
    }
    let client_policy_non_sla = gw_cleaned.matches("!is_client_policy,").count();
    if client_policy_non_sla < 3 {
        violations.push(format!(
            "gateway_routes.rs must pass `!is_client_policy` as count_in_sla on all 3 HTTP ClientOrPolicyError paths (found {client_policy_non_sla})"
        ));
    }
    if !gw_cleaned.contains("final_count_in_sla")
        || !gw_cleaned.contains("phase: ErrorPhase::Client")
    {
        violations.push(
            "gateway_routes.rs WS post-loop must exclude `ErrorPhase::Client` from SLA via `final_count_in_sla`"
                .to_string(),
        );
    }
    violations
}

#[test]
fn g19_invalid_encrypted_single_entry_and_client_4xx_non_sla() {
    let gw_raw = std::fs::read_to_string(
        repo_root().join("backend/crates/apicloud-server/src/routes/gateway_routes.rs"),
    )
    .expect("read gateway_routes.rs");
    let gw_cleaned = strip_rust_comments(&extract_non_test_source(&gw_raw));

    let bad = check_g19_encrypted_strip_single_entry(
        r#"fn try_strip_encrypted_for_retry(v: &mut Value) { strip_invalid_encrypted_content_in_value(v); }
           fn f(v: &mut Value) { strip_invalid_encrypted_content_in_value(v); let _ = "UPSTREAM_ENCRYPTED_CONTENT_FAILED"; }"#,
    );
    assert!(
        bad.len() >= 5,
        "G19 self-check must catch missing guard, direct strip call, 502 encrypted failure, and missing non-SLA gates: {bad:?}"
    );

    let bad_order = check_g19_encrypted_strip_single_entry(
        r#"fn try_strip_encrypted_for_retry(v: &mut Value) {
               let r = strip_invalid_encrypted_content_in_value(v);
               if v.get("input").and_then(Value::as_array).is_some_and(|a| a.is_empty()) { return false; }
               r > 0 && !has_unstrippable_account_bound_reference(v)
           }"#,
    );
    assert!(
        bad_order
            .iter()
            .any(|v| v.contains("strictly before `strip_invalid_encrypted_content_in_value(`")),
        "G19 self-check must catch strip-before-check ordering: {bad_order:?}"
    );

    let bad_empty_input = check_g19_encrypted_strip_single_entry(
        r#"fn try_strip_encrypted_for_retry(v: &mut Value) {
               if has_unstrippable_account_bound_reference(v) { return false; }
               strip_invalid_encrypted_content_in_value(v) > 0
           }"#,
    );
    assert!(
        bad_empty_input
            .iter()
            .any(|v| v.contains("stripped `input` is empty")),
        "G19 self-check must catch missing empty `input` guard: {bad_empty_input:?}"
    );

    let violations = check_g19_encrypted_strip_single_entry(&gw_cleaned);
    assert!(
        violations.is_empty(),
        "G19 violations:\n{}",
        violations.join("\n")
    );
}

// =============================================================================
// G20: Safe Codex response header allowlist never forwards secrets/quotas
// =============================================================================
fn check_g20_safe_response_headers(gw_cleaned: &str) -> Vec<String> {
    let mut violations = Vec::new();
    let Some(pos) = gw_cleaned.find("SAFE_CODEX_RESPONSE_HEADERS") else {
        violations.push("missing `SAFE_CODEX_RESPONSE_HEADERS` allowlist".to_string());
        return violations;
    };
    let tail = &gw_cleaned[pos..];
    let Some(semi) = tail.find(';') else {
        violations.push("unterminated `SAFE_CODEX_RESPONSE_HEADERS`".to_string());
        return violations;
    };
    let decl = &tail[..semi];
    let lits = extract_string_literals(decl);
    if lits.is_empty() {
        violations.push("empty `SAFE_CODEX_RESPONSE_HEADERS`".to_string());
    }
    for (_, name) in lits {
        let low = name.to_ascii_lowercase();
        let forbidden = matches!(low.as_str(), "set-cookie" | "authorization" | "cookie")
            || low.starts_with("x-codex-primary-")
            || low.starts_with("x-codex-secondary-")
            || low.starts_with("x-codex-credits-")
            || low.starts_with("x-ratelimit-");
        if forbidden {
            violations.push(format!(
                "SAFE_CODEX_RESPONSE_HEADERS must never expose sensitive/quota header `{name}`"
            ));
        }
    }
    if gw_cleaned.matches("forward_safe_codex_response_headers(").count() < 2 {
        violations.push(
            "gateway_routes.rs must use `forward_safe_codex_response_headers(` on SSE and non-stream responses"
                .to_string(),
        );
    }
    violations
}

#[test]
fn g20_safe_codex_response_header_allowlist() {
    let gw_raw = std::fs::read_to_string(
        repo_root().join("backend/crates/apicloud-server/src/routes/gateway_routes.rs"),
    )
    .expect("read gateway_routes.rs");
    let gw_cleaned = strip_rust_comments(&extract_non_test_source(&gw_raw));

    let bad = check_g20_safe_response_headers(
        r#"const SAFE_CODEX_RESPONSE_HEADERS: &[&str] = &["set-cookie", "x-codex-primary-used-percent"];"#,
    );
    assert!(
        bad.len() >= 3,
        "G20 self-check must reject set-cookie, quota headers, and missing helper calls: {bad:?}"
    );

    let violations = check_g20_safe_response_headers(&gw_cleaned);
    assert!(
        violations.is_empty(),
        "G20 violations:\n{}",
        violations.join("\n")
    );
}

// =============================================================================
// G21: Scheduler Sticky Escape tests using `RuntimeSettings::default()` must
//      explicitly pin `cfg.sticky_escape_ttft_ms = ...` to avoid brittle drift.
// =============================================================================
fn check_g21_no_implicit_ttft_default_magic(rel: &str, src: &str) -> Vec<String> {
    let mut violations = Vec::new();
    let uses_default_sched = src.contains("RuntimeSettings::default().scheduler")
        || src.contains("SchedulerSettings::default()");
    if uses_default_sched
        && (src.contains("ewma.record_success(aid1, 35_000.0)")
            || src.contains("ewma.record_success(aid1, 30_000.0)"))
        && !src.contains("sticky_escape_ttft_ms =")
    {
        violations.push(format!(
            "{rel}: Sticky Escape TTFT test uses default SchedulerSettings with hardcoded ms threshold without explicit `sticky_escape_ttft_ms = ...`"
        ));
    }
    violations
}

#[test]
fn g21_sticky_escape_tests_pin_explicit_threshold() {
    let sched_rel = "backend/crates/apicloud-scheduler/src/scheduler.rs";
    let sched_raw = std::fs::read_to_string(repo_root().join(sched_rel)).expect("read scheduler.rs");
    let bad = check_g21_no_implicit_ttft_default_magic(
        "syn_sched.rs",
        "let cfg = RuntimeSettings::default().scheduler; ewma.record_success(aid1, 35_000.0);",
    );
    assert_eq!(bad.len(), 1, "G21 self-check must catch unpinned default TTFT magic literal");
    let violations = check_g21_no_implicit_ttft_default_magic(sched_rel, &sched_raw);
    assert!(
        violations.is_empty(),
        "G21 violations:\n{}",
        violations.join("\n")
    );
}

// =============================================================================
// G22: H2 keepalive lower bounds (`interval >= 20s`, `timeout >= 15s`) and
//      burst-collapse window + reset in `record_proxy_h2_error_at`
// =============================================================================
fn parse_duration_from_secs_after_setting(tail: &str) -> Option<u64> {
    let mut s = tail.trim_start();
    if let Some(rest) = s.strip_prefix('=') {
        s = rest.trim_start();
    }
    if let Some(rest) = s.strip_prefix('(') {
        s = rest.trim_start();
    }
    if let Some(rest) = s.strip_prefix("Some") {
        let rest = rest.trim_start();
        let rest = rest.strip_prefix('(')?;
        s = rest.trim_start();
    }
    let rest = s.strip_prefix("Duration::from_secs")?;
    let rest = rest.trim_start().strip_prefix('(')?;
    let digits: String = rest
        .trim_start()
        .chars()
        .take_while(|c| c.is_ascii_digit() || *c == '_')
        .filter(|c| *c != '_')
        .collect();
    if digits.is_empty() {
        return None;
    }
    digits.parse::<u64>().ok()
}

fn check_g22_h2_keepalive_and_burst_collapse(
    rel: &str,
    pool_cleaned: &str,
) -> (usize, Vec<String>) {
    let mut violations = Vec::new();
    let fns = extract_fn_bodies(pool_cleaned);

    let mut interval_hits = 0usize;
    let mut timeout_hits = 0usize;
    match fns.iter().find(|(n, _, _)| n == "build_wreq_client") {
        Some((_, _, body)) => {
            for (field, min_secs, counter) in [
                ("keep_alive_interval", 20u64, &mut interval_hits),
                ("keep_alive_timeout", 15u64, &mut timeout_hits),
            ] {
                let mut offset = 0usize;
                let bytes = body.as_bytes();
                while let Some(pos) = body[offset..].find(field) {
                    let abs = offset + pos;
                    let end = abs + field.len();
                    offset = end;
                    let left_ok = abs == 0 || !is_ident_char(bytes[abs - 1]);
                    let right_ok = end == bytes.len() || !is_ident_char(bytes[end]);
                    if !left_ok || !right_ok {
                        continue;
                    }
                    match parse_duration_from_secs_after_setting(&body[end..]) {
                        Some(secs) => {
                            *counter += 1;
                            if secs < min_secs {
                                violations.push(format!(
                                    "{rel}: `build_wreq_client` sets `{field}` to {secs}s (must be >= {min_secs}s)"
                                ));
                            }
                        }
                        None => violations.push(format!(
                            "{rel}: `build_wreq_client` sets `{field}` with non-literal duration (must use `Duration::from_secs(N)`)"
                        )),
                    }
                }
            }
            if interval_hits < 2 || timeout_hits < 2 {
                violations.push(format!(
                    "{rel}: `build_wreq_client` must configure >= 2 pairs of `keep_alive_interval`/`keep_alive_timeout` (found interval={interval_hits}, timeout={timeout_hits})"
                ));
            }
        }
        None => violations.push(format!("{rel}: missing `build_wreq_client` function")),
    }

    match fns.iter().find(|(n, _, _)| n == "record_proxy_h2_error_at") {
        Some((_, _, body)) => {
            let compact: String = body.chars().filter(|c| !c.is_whitespace()).collect();
            if !contains_word(body, "last_error_at")
                || !body.contains("saturating_duration_since")
            {
                violations.push(format!(
                    "{rel}: `record_proxy_h2_error_at` must collapse concurrent H2 error bursts using `last_error_at` and `saturating_duration_since`"
                ));
            }
            let trip_branches = extract_if_branch_bodies(body, "entry.errors");
            let trip_resets_last_error = trip_branches
                .iter()
                .any(|(_, b)| {
                    let c: String = b.chars().filter(|ch| !ch.is_whitespace()).collect();
                    c.contains("fallback_until=Some(") && c.contains("last_error_at=None")
                })
                || compact
                    .find("entry.errors>=threshold")
                    .and_then(|idx| {
                        let tail = &compact[idx..];
                        let open = tail.find('{')?;
                        let close = find_balanced_rust_delimiter(tail, open, b'{', b'}')?;
                        Some(&tail[open + 1..close])
                    })
                    .is_some_and(|block| block.contains("last_error_at=None"));
            if !trip_resets_last_error {
                violations.push(format!(
                    "{rel}: `record_proxy_h2_error_at` must reset `last_error_at = None` when tripping H1 fallback"
                ));
            }
        }
        None => violations.push(format!(
            "{rel}: missing `record_proxy_h2_error_at` function"
        )),
    }

    (interval_hits.min(timeout_hits), violations)
}

#[test]
fn g22_h2_keepalive_bounds_and_burst_collapse() {
    let pool_rel = "backend/crates/apicloud-openai/src/pool.rs";
    let pool_raw = std::fs::read_to_string(repo_root().join(pool_rel)).expect("read pool.rs");
    let pool_cleaned = strip_rust_comments(&extract_non_test_source(&pool_raw));

    let bad_timeout_and_burst = r#"
        fn build_wreq_client() {
            h2.keep_alive_interval = Some(Duration::from_secs(30));
            h2.keep_alive_timeout = Duration::from_secs(10);
            let _ = Http2Options::builder()
                .keep_alive_interval(Duration::from_secs(15))
                .keep_alive_timeout(Duration::from_secs(20));
        }
        fn record_proxy_h2_error_at(&self, now: Instant) {
            if entry.errors >= threshold {
                entry.fallback_until = Some(now);
                entry.errors = 0;
            }
        }
    "#;
    let (_, bad_hits) =
        check_g22_h2_keepalive_and_burst_collapse("syn_pool.rs", bad_timeout_and_burst);
    assert!(
        bad_hits.iter().any(|v| v.contains("keep_alive_timeout") && v.contains("10s")),
        "G22 self-check must catch 10s keep_alive_timeout: {bad_hits:?}"
    );
    assert!(
        bad_hits.iter().any(|v| v.contains("keep_alive_interval") && v.contains("15s")),
        "G22 self-check must catch 15s keep_alive_interval: {bad_hits:?}"
    );
    assert!(
        bad_hits.iter().any(|v| v.contains("last_error_at") && v.contains("saturating_duration_since")),
        "G22 self-check must catch missing burst-collapse window: {bad_hits:?}"
    );
    assert!(
        bad_hits.iter().any(|v| v.contains("last_error_at = None")),
        "G22 self-check must catch missing `last_error_at = None` reset on trip: {bad_hits:?}"
    );

    let (pair_count, violations) =
        check_g22_h2_keepalive_and_burst_collapse(pool_rel, &pool_cleaned);
    assert!(
        pair_count >= 2,
        "G22 non-vacuous guard: expected >= 2 keepalive pairs in {pool_rel}, found {pair_count}"
    );
    assert!(
        violations.is_empty(),
        "G22 violations:\n{}",
        violations.join("\n")
    );
}

// =============================================================================
// G23: Gateway transport/stream/capacity-shed 503 errors must carry explicit
//      semantic ErrorCategory (never fall back to default generic/rate-limit)
// =============================================================================
fn check_g23_gateway_error_categories(
    rel: &str,
    gw_cleaned: &str,
) -> (usize, usize, Vec<String>) {
    let mut violations = Vec::new();
    let mut svc_unavail_calls = 0usize;
    let mut transport_cat_calls = 0usize;

    let needle = "AppError::service_unavailable(";
    let mut off = 0usize;
    while let Some(pos) = gw_cleaned[off..].find(needle) {
        let abs = off + pos;
        let open_paren = abs + needle.len() - 1;
        off = abs + needle.len();
        let Some(close_paren) =
            find_balanced_rust_delimiter(gw_cleaned, open_paren, b'(', b')')
        else {
            continue;
        };
        svc_unavail_calls += 1;
        let line_no = gw_cleaned[..abs].bytes().filter(|&b| b == b'\n').count() + 1;
        let args = split_top_level_rust_args(&gw_cleaned[open_paren + 1..close_paren]);
        if args.len() >= 2 {
            let phase_compact: String = args[0].chars().filter(|c| !c.is_whitespace()).collect();
            if phase_compact == "ErrorPhase::Upstream" {
                for (_, code) in extract_string_literals(args[1]) {
                    let forbidden = matches!(
                        code.as_str(),
                        "UPSTREAM_TRANSPORT_ERROR"
                            | "UPSTREAM_EMPTY_STREAM"
                            | "UPSTREAM_CAPACITY_SHED"
                    ) || code.starts_with("UPSTREAM_STREAM_");
                    if forbidden {
                        violations.push(format!(
                            "{rel}:{line_no}: `{code}` must use `AppError::upstream_service_unavailable(..., ErrorCategory::*, ...)`, not `AppError::service_unavailable(ErrorPhase::Upstream, ...)`"
                        ));
                    }
                }
            }
        }
    }

    let up_needle = "AppError::upstream_service_unavailable(";
    let mut up_off = 0usize;
    while let Some(pos) = gw_cleaned[up_off..].find(up_needle) {
        let abs = up_off + pos;
        let open_paren = abs + up_needle.len() - 1;
        up_off = abs + up_needle.len();
        let Some(close_paren) =
            find_balanced_rust_delimiter(gw_cleaned, open_paren, b'(', b')')
        else {
            continue;
        };
        let line_no = gw_cleaned[..abs].bytes().filter(|&b| b == b'\n').count() + 1;
        let args = split_top_level_rust_args(&gw_cleaned[open_paren + 1..close_paren]);
        if args.len() >= 3
            && extract_string_literals(args[0])
                .iter()
                .any(|(_, s)| s == "UPSTREAM_TRANSPORT_ERROR")
        {
            let cat_compact: String = args[2].chars().filter(|c| !c.is_whitespace()).collect();
            if cat_compact == "ErrorCategory::TransportOrStream" {
                transport_cat_calls += 1;
            } else {
                violations.push(format!(
                    "{rel}:{line_no}: `UPSTREAM_TRANSPORT_ERROR` must pass `ErrorCategory::TransportOrStream`, got `{}`",
                    args[2].trim()
                ));
            }
        }
    }

    if transport_cat_calls < 2 {
        violations.push(format!(
            "{rel}: expected >= 2 `UPSTREAM_TRANSPORT_ERROR` calls via `AppError::upstream_service_unavailable` with `ErrorCategory::TransportOrStream`, found {transport_cat_calls}"
        ));
    }

    (svc_unavail_calls, transport_cat_calls, violations)
}

#[test]
fn g23_gateway_semantic_error_category_not_rate_limit() {
    let gw_rel = "backend/crates/apicloud-server/src/routes/gateway_routes.rs";
    let gw_raw = std::fs::read_to_string(repo_root().join(gw_rel)).expect("read gateway_routes.rs");
    let gw_cleaned = strip_rust_comments(&extract_non_test_source(&gw_raw));

    let bad_src = r#"
        fn f() {
            let _ = AppError::service_unavailable(ErrorPhase::Upstream, "UPSTREAM_TRANSPORT_ERROR", "x", Some(5));
            let _ = AppError::service_unavailable(ErrorPhase::Upstream, "UPSTREAM_EMPTY_STREAM", "x", Some(5));
            let _ = AppError::service_unavailable(ErrorPhase::Upstream, "UPSTREAM_CAPACITY_SHED", "x", Some(5));
            let _ = AppError::service_unavailable(ErrorPhase::Upstream, "UPSTREAM_STREAM_BROKEN", "x", Some(5));
        }
    "#;
    let (bad_svc, _, bad_hits) = check_g23_gateway_error_categories("syn_gw.rs", bad_src);
    assert_eq!(bad_svc, 4, "G23 self-check must scan all 4 calls");
    assert!(
        bad_hits.len() >= 5,
        "G23 self-check must reject all 4 forbidden codes plus missing TransportOrStream calls: {bad_hits:?}"
    );

    let (svc_calls, transport_calls, violations) =
        check_g23_gateway_error_categories(gw_rel, &gw_cleaned);
    assert!(
        svc_calls >= 5,
        "G23 non-vacuous guard: expected >= 5 `AppError::service_unavailable(` calls in {gw_rel}, found {svc_calls}"
    );
    assert!(
        transport_calls >= 2,
        "G23 non-vacuous guard: expected >= 2 `UPSTREAM_TRANSPORT_ERROR` `TransportOrStream` calls in {gw_rel}, found {transport_calls}"
    );
    assert!(
        violations.is_empty(),
        "G23 violations:\n{}",
        violations.join("\n")
    );
}

// =============================================================================
// G24: `AccountDeactivated` must rely strictly on structured error code/type
//      (all 24 literals), never free-text `err_msg` / `lower` / `body_text`
// =============================================================================
fn check_g24_account_deactivated_structured_only(
    rel: &str,
    src_cleaned: &str,
) -> (usize, usize, Vec<String>) {
    let mut violations = Vec::new();
    let fns = extract_fn_bodies(src_cleaned);
    let mut branch_count = 0usize;

    let forbidden_free_text = [
        "err_msg.contains(",
        "lower.contains(",
        "body_text.contains(",
        "msg.contains(",
        "snippet.contains(",
    ];

    match fns.iter().find(|(n, _, _)| n == "classify_upstream_error") {
        Some((_, _, body)) => {
            let needle = "UpstreamErrorAction::AccountDeactivated";
            let mut off = 0usize;
            while let Some(pos) = body[off..].find(needle) {
                let abs = off + pos;
                off = abs + needle.len();
                let prefix = &body[..abs];
                let Some(if_pos) = prefix.rfind("if ") else {
                    violations.push(format!(
                        "{rel}: `UpstreamErrorAction::AccountDeactivated` must sit inside an explicit `if` branch"
                    ));
                    continue;
                };
                branch_count += 1;
                let branch_tail = &body[if_pos..];
                let Some(open_brace) = branch_tail.find('{') else {
                    violations.push(format!(
                        "{rel}: malformed `if` guard for `UpstreamErrorAction::AccountDeactivated`"
                    ));
                    continue;
                };
                let cond = &branch_tail[..open_brace];
                let cond_compact: String = cond.chars().filter(|c| !c.is_whitespace()).collect();
                for pat in forbidden_free_text {
                    if cond_compact.contains(pat) {
                        violations.push(format!(
                            "{rel}: `AccountDeactivated` condition must never use free-text `{pat}`"
                        ));
                    }
                }
                if !cond.contains("is_openai_account_deactivated_code(") {
                    violations.push(format!(
                        "{rel}: `AccountDeactivated` condition must delegate to `is_openai_account_deactivated_code(`"
                    ));
                }
                if let Some(close_brace) =
                    find_balanced_rust_delimiter(branch_tail, open_brace, b'{', b'}')
                {
                    let arm_body_compact: String = branch_tail[open_brace + 1..close_brace]
                        .chars()
                        .filter(|c| !c.is_whitespace())
                        .collect();
                    for pat in forbidden_free_text {
                        if arm_body_compact.contains(pat) {
                            violations.push(format!(
                                "{rel}: `AccountDeactivated` branch body must never use free-text `{pat}`"
                            ));
                        }
                    }
                }
            }
            if branch_count == 0 {
                violations.push(format!(
                    "{rel}: `classify_upstream_error` must contain an `UpstreamErrorAction::AccountDeactivated` branch"
                ));
            }
        }
        None => violations.push(format!("{rel}: missing `classify_upstream_error` function")),
    }

    let nouns = ["account", "workspace", "organization", "org"];
    let adjs = ["deactivated", "disabled", "suspended"];
    let mut expected = std::collections::BTreeSet::new();
    for noun in nouns {
        for adj in adjs {
            expected.insert(format!("{noun}_{adj}"));
            expected.insert(format!("{adj}_{noun}"));
        }
    }
    debug_assert_eq!(expected.len(), 24);

    let mut literal_count = 0usize;
    match fns
        .iter()
        .find(|(n, _, _)| n == "is_openai_account_deactivated_code")
    {
        Some((_, _, body)) => {
            let found: std::collections::BTreeSet<String> = extract_string_literals(body)
                .into_iter()
                .map(|(_, s)| s)
                .collect();
            literal_count = found.len();
            let missing: Vec<&String> = expected.difference(&found).collect();
            if !missing.is_empty() {
                violations.push(format!(
                    "{rel}: `is_openai_account_deactivated_code` is missing {} expected literals: {:?}",
                    missing.len(),
                    missing
                ));
            }
        }
        None => violations.push(format!(
            "{rel}: missing `is_openai_account_deactivated_code` function"
        )),
    }

    (branch_count, literal_count, violations)
}

#[test]
fn g24_account_deactivated_structured_code_only_no_free_text() {
    let err_rel = "backend/crates/apicloud-openai/src/upstream_error.rs";
    let err_raw =
        std::fs::read_to_string(repo_root().join(err_rel)).expect("read upstream_error.rs");
    let err_cleaned = strip_rust_comments(&extract_non_test_source(&err_raw));

    let bad_src = r#"
        fn is_openai_account_deactivated_code(code: &str) -> bool {
            matches!(code, "account_deactivated")
        }
        fn classify_upstream_error(status: u16, err_msg: &str) -> UpstreamErrorAction {
            if matches!(status, 401 | 403) && err_msg.contains("account_deactivated") {
                return UpstreamErrorAction::AccountDeactivated { snippet: String::new() };
            }
            UpstreamErrorAction::ClientOrPolicyError
        }
    "#;
    let (_, _, bad_hits) = check_g24_account_deactivated_structured_only("syn_err.rs", bad_src);
    assert!(
        bad_hits.iter().any(|v| v.contains("err_msg.contains(")),
        "G24 self-check must reject free-text `err_msg.contains(`"
    );
    assert!(
        bad_hits.iter().any(|v| v.contains("missing 23 expected literals")),
        "G24 self-check must catch incomplete deactivation code list"
    );

    let (branch_count, literal_count, violations) =
        check_g24_account_deactivated_structured_only(err_rel, &err_cleaned);
    assert!(
        branch_count >= 1,
        "G24 non-vacuous guard: expected >= 1 `AccountDeactivated` branch in {err_rel}"
    );
    assert!(
        literal_count >= 24,
        "G24 non-vacuous guard: expected >= 24 deactivation literals in {err_rel}"
    );
    assert!(
        violations.is_empty(),
        "G24 violations:\n{}",
        violations.join("\n")
    );
}

// =============================================================================
// G25: `QuotaPersistDecision::PersistQuiet`, idle zero-usage reset suppression,
//      and bounded `node_id`-keyed `*_DEBOUNCE` DashMaps
// =============================================================================
fn check_g25_quota_quiet_and_debouncers(rel: &str, gw_cleaned: &str) -> (usize, Vec<String>) {
    let mut violations = Vec::new();
    let fns = extract_fn_bodies(gw_cleaned);

    // 1. Enum QuotaPersistDecision must include PersistQuiet
    match gw_cleaned.find("enum QuotaPersistDecision") {
        Some(pos) => {
            let tail = &gw_cleaned[pos..];
            match tail
                .find('{')
                .and_then(|o| find_balanced_rust_delimiter(tail, o, b'{', b'}').map(|c| &tail[o + 1..c]))
            {
                Some(body) if contains_word(body, "PersistQuiet") => {}
                _ => violations.push(format!(
                    "{rel}: `enum QuotaPersistDecision` must define `PersistQuiet`"
                )),
            }
        }
        None => violations.push(format!("{rel}: missing `enum QuotaPersistDecision`")),
    }

    // 2. `quota_reset_at_changed` must suppress idle zero-usage drift (`<= 0.0`)
    match fns.iter().find(|(n, _, _)| n == "quota_reset_at_changed") {
        Some((_, _, body)) => {
            let compact: String = body.chars().filter(|c| !c.is_whitespace()).collect();
            if !compact.contains("<=0.0") {
                violations.push(format!(
                    "{rel}: `quota_reset_at_changed` must suppress zero-usage drift via `<= 0.0`"
                ));
            }
        }
        None => violations.push(format!("{rel}: missing `quota_reset_at_changed` function")),
    }

    // 3. `should_persist_codex_quota_patch` must invoke `quota_reset_at_changed(`
    match fns
        .iter()
        .find(|(n, _, _)| n == "should_persist_codex_quota_patch")
    {
        Some((_, _, body)) => {
            if !body.contains("quota_reset_at_changed(") {
                violations.push(format!(
                    "{rel}: `should_persist_codex_quota_patch` must call `quota_reset_at_changed(`"
                ));
            }
        }
        None => violations.push(format!(
            "{rel}: missing `should_persist_codex_quota_patch` function"
        )),
    }

    // 4. Every module-level `static *_DEBOUNCE: LazyLock<DashMap<...>>` must key by String
    //    (node_id) and enforce bounded capacity eviction.
    let mut debouncers = Vec::new();
    let mut off = 0usize;
    while let Some(pos) = gw_cleaned[off..].find("static ") {
        let abs = off + pos;
        off = abs + "static ".len();
        let bytes = gw_cleaned.as_bytes();
        if abs > 0 && is_ident_char(bytes[abs - 1]) {
            continue;
        }
        let after_static = &gw_cleaned[off..];
        let name: String = after_static
            .trim_start()
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
            .collect();
        if !name.ends_with("_DEBOUNCE") {
            continue;
        }
        let rest_after_name = after_static.trim_start()[name.len()..].trim_start();
        let Some(ty_part) = rest_after_name.strip_prefix(':') else {
            continue;
        };
        let Some(dm_pos) = ty_part.find("DashMap<") else {
            violations.push(format!(
                "{rel}: `{name}` must use `LazyLock<DashMap<...>>`"
            ));
            continue;
        };
        if !ty_part[..dm_pos].contains("LazyLock") {
            violations.push(format!(
                "{rel}: `{name}` must be wrapped in `LazyLock<DashMap<...>>`"
            ));
            continue;
        }
        let open_angle = dm_pos + "DashMap".len();
        let Some(close_angle) = find_balanced_rust_delimiter(ty_part, open_angle, b'<', b'>')
        else {
            violations.push(format!("{rel}: unterminated `DashMap<...>` for `{name}`"));
            continue;
        };
        let dm_args = split_top_level_rust_args(&ty_part[open_angle + 1..close_angle]);
        let key_ty = dm_args.first().copied().unwrap_or("").trim();
        let first_key_elem = if key_ty.starts_with('(') && key_ty.ends_with(')') {
            let inner = &key_ty[1..key_ty.len() - 1];
            split_top_level_rust_args(inner)
                .first()
                .copied()
                .unwrap_or("")
                .trim()
        } else {
            key_ty
        };
        let first_elem_compact: String = first_key_elem
            .chars()
            .filter(|c| !c.is_whitespace() && *c != '&')
            .collect();
        if first_elem_compact != "String" {
            violations.push(format!(
                "{rel}: `{name}` key first element must be `String` (node_id) to avoid cross-node collisions, found `{key_ty}`"
            ));
        }

        let has_bounded_eviction = fns.iter().any(|(_, _, body)| {
            if !contains_word(body, &name) {
                return false;
            }
            let c: String = body.chars().filter(|ch| !ch.is_whitespace()).collect();
            let has_len_cap = c.contains(&format!("{name}.len()>"))
                || c.contains(&format!("{name}.len()>="));
            let has_evict = c.contains(&format!("{name}.retain("))
                || c.contains(&format!("{name}.remove("))
                || c.contains(&format!("{name}.clear("));
            has_len_cap && has_evict
        });
        if !has_bounded_eviction {
            violations.push(format!(
                "{rel}: `{name}` lacks bounded capacity eviction (`.len() >=/> ...` + `.retain`/`.remove`/`.clear`)"
            ));
        }

        debouncers.push(name);
    }

    if !debouncers.iter().any(|n| n == "CODEX_QUOTA_PERSIST_DEBOUNCE") {
        violations.push(format!(
            "{rel}: missing `CODEX_QUOTA_PERSIST_DEBOUNCE`"
        ));
    }
    if !debouncers.iter().any(|n| n == "LOCAL_429_LOG_DEBOUNCE") {
        violations.push(format!("{rel}: missing `LOCAL_429_LOG_DEBOUNCE`"));
    }

    (debouncers.len(), violations)
}

#[test]
fn g25_quota_quiet_refresh_and_bounded_node_id_debouncers() {
    let gw_rel = "backend/crates/apicloud-server/src/routes/gateway_routes.rs";
    let gw_raw = std::fs::read_to_string(repo_root().join(gw_rel)).expect("read gateway_routes.rs");
    let gw_cleaned = strip_rust_comments(&extract_non_test_source(&gw_raw));

    let bad_src = r#"
        enum QuotaPersistDecision { Skip, PersistDebounced, PersistImmediate }
        fn quota_reset_at_changed() -> bool {
            true
        }
        fn should_persist_codex_quota_patch() -> QuotaPersistDecision {
            QuotaPersistDecision::Skip
        }
        static FOO_DEBOUNCE: LazyLock<DashMap<(usize, i64), Instant>> = LazyLock::new(DashMap::new);
        static BAR_DEBOUNCE: LazyLock<DashMap<(String, i64), Instant>> = LazyLock::new(DashMap::new);
        fn use_debouncers() {
            FOO_DEBOUNCE.insert((1, 2), Instant::now());
            BAR_DEBOUNCE.insert(("n1".into(), 2), Instant::now());
        }
    "#;
    let (bad_count, bad_hits) = check_g25_quota_quiet_and_debouncers("syn_gw.rs", bad_src);
    assert_eq!(bad_count, 2);
    assert!(
        bad_hits.iter().any(|v| v.contains("PersistQuiet")),
        "G25 self-check must catch missing PersistQuiet: {bad_hits:?}"
    );
    assert!(
        bad_hits.iter().any(|v| v.contains("<= 0.0")),
        "G25 self-check must catch missing zero-usage drift suppression: {bad_hits:?}"
    );
    assert!(
        bad_hits.iter().any(|v| v.contains("quota_reset_at_changed(")),
        "G25 self-check must catch missing call to quota_reset_at_changed: {bad_hits:?}"
    );
    assert!(
        bad_hits.iter().any(|v| v.contains("FOO_DEBOUNCE") && v.contains("String")),
        "G25 self-check must catch non-String node_id key: {bad_hits:?}"
    );
    assert!(
        bad_hits.iter().any(|v| v.contains("BAR_DEBOUNCE") && v.contains("bounded capacity eviction")),
        "G25 self-check must catch unbounded debouncer map: {bad_hits:?}"
    );

    let (debouncer_count, violations) = check_g25_quota_quiet_and_debouncers(gw_rel, &gw_cleaned);
    assert!(
        debouncer_count >= 2,
        "G25 non-vacuous guard: expected >= 2 `*_DEBOUNCE` maps in {gw_rel}, found {debouncer_count}"
    );
    assert!(
        violations.is_empty(),
        "G25 violations:\n{}",
        violations.join("\n")
    );
}

// =============================================================================
// G26: WS stale residual terminal frame dedup completeness (all 6 events) &
//      `client_gate.rs` originator prefix lock
// =============================================================================
fn check_g26_ws_terminal_dedup(rel: &str, gw_cleaned: &str) -> (usize, Vec<String>) {
    let mut violations = Vec::new();
    let mut dedup_sites = 0usize;
    let mut covered_events = std::collections::BTreeSet::new();
    let mut seen_ifs = std::collections::BTreeSet::new();

    let needle = "last_completed_response_id";
    let mut off = 0usize;
    while let Some(pos) = gw_cleaned[off..].find(needle) {
        let abs = off + pos;
        let end = abs + needle.len();
        off = end;
        let bytes = gw_cleaned.as_bytes();
        if (abs > 0 && is_ident_char(bytes[abs - 1]))
            || (end < bytes.len() && is_ident_char(bytes[end]))
        {
            continue;
        }
        // Skip declaration (`let mut last_completed_response_id`) and assignment (`last_completed_response_id = ...`)
        let line_start = gw_cleaned[..abs].rfind('\n').map_or(0, |i| i + 1);
        let before_on_line = gw_cleaned[line_start..abs].trim();
        let after_trim = gw_cleaned[end..].trim_start();
        if before_on_line.starts_with("let ")
            || (after_trim.starts_with('=') && !after_trim.starts_with("=="))
        {
            continue;
        }
        // Deduplicate multiple references within the same `if ... { ... }` block
        let Some(if_pos) = gw_cleaned[..abs].rfind("if ") else {
            continue;
        };
        let tail = &gw_cleaned[if_pos..];
        let Some(open_brace) = tail.find('{') else {
            continue;
        };
        if if_pos + open_brace < abs {
            continue;
        }
        let cond = &tail[..open_brace];
        if !cond.contains("ev_t") {
            continue;
        }
        if !seen_ifs.insert(if_pos) {
            continue;
        }
        dedup_sites += 1;
        for (_, lit) in extract_string_literals(cond) {
            if lit.starts_with("response.") {
                covered_events.insert(lit);
            }
        }
    }

    let required_events = [
        "response.completed",
        "response.done",
        "response.incomplete",
        "response.cancelled",
        "response.canceled",
        "response.failed",
    ];
    for ev in required_events {
        if !covered_events.contains(ev) {
            violations.push(format!(
                "{rel}: WS stale residual terminal dedup via `last_completed_response_id` is missing `{ev}`"
            ));
        }
    }
    if dedup_sites < 2 {
        violations.push(format!(
            "{rel}: expected >= 2 WS residual terminal dedup `if` guards using `last_completed_response_id`, found {dedup_sites}"
        ));
    }

    (dedup_sites, violations)
}

fn check_g26_client_gate_originator(rel: &str, cg_cleaned: &str) -> Vec<String> {
    let mut violations = Vec::new();
    let fns = extract_fn_bodies(cg_cleaned);

    match fns
        .iter()
        .find(|(n, _, _)| n == "is_codex_official_originator")
    {
        Some((_, _, body)) => {
            let mut off = 0usize;
            while let Some(pos) = body[off..].find("starts_with(") {
                let abs = off + pos;
                let open_paren = abs + "starts_with".len();
                off = open_paren + 1;
                if let Some(close_paren) =
                    find_balanced_rust_delimiter(body, open_paren, b'(', b')')
                {
                    let args = &body[open_paren + 1..close_paren];
                    if extract_string_literals(args)
                        .iter()
                        .any(|(_, s)| s == "codex ")
                    {
                        violations.push(format!(
                            "{rel}: `is_codex_official_originator` must never allow bare `starts_with(\"codex \")`"
                        ));
                    }
                }
            }
            let lits: std::collections::BTreeSet<String> = extract_string_literals(body)
                .into_iter()
                .map(|(_, s)| s)
                .collect();
            for required in ["claude", "anthropic"] {
                if !lits.contains(required) {
                    violations.push(format!(
                        "{rel}: `is_codex_official_originator` must explicitly reject `{required}`"
                    ));
                }
            }
            if !body.contains("OFFICIAL_CODEX_APP_SERVER_ORIGINATORS") {
                violations.push(format!(
                    "{rel}: `is_codex_official_originator` must check `OFFICIAL_CODEX_APP_SERVER_ORIGINATORS` exclusion"
                ));
            }
        }
        None => violations.push(format!(
            "{rel}: missing `is_codex_official_originator` function"
        )),
    }

    match cg_cleaned.find("const OFFICIAL_CODEX_APP_SERVER_ORIGINATORS") {
        Some(pos) => {
            let tail = &cg_cleaned[pos..];
            match tail.find(';').map(|s| &tail[..s]) {
                Some(decl) => {
                    let has_spaced = extract_string_literals(decl)
                        .iter()
                        .any(|(_, s)| s == "codex app server");
                    if !has_spaced {
                        violations.push(format!(
                            "{rel}: `OFFICIAL_CODEX_APP_SERVER_ORIGINATORS` must include `\"codex app server\"`"
                        ));
                    }
                }
                None => violations.push(format!(
                    "{rel}: unterminated `OFFICIAL_CODEX_APP_SERVER_ORIGINATORS` declaration"
                )),
            }
        }
        None => violations.push(format!(
            "{rel}: missing `OFFICIAL_CODEX_APP_SERVER_ORIGINATORS` constant"
        )),
    }

    violations
}

#[test]
fn g26_ws_terminal_dedup_completeness_and_client_gate_prefix_lock() {
    let gw_rel = "backend/crates/apicloud-server/src/routes/gateway_routes.rs";
    let gw_raw = std::fs::read_to_string(repo_root().join(gw_rel)).expect("read gateway_routes.rs");
    let gw_cleaned = strip_rust_comments(&extract_non_test_source(&gw_raw));

    let cg_rel = "backend/crates/apicloud-core/src/client_gate.rs";
    let cg_raw = std::fs::read_to_string(repo_root().join(cg_rel)).expect("read client_gate.rs");
    let cg_cleaned = strip_rust_comments(&extract_non_test_source(&cg_raw));

    let bad_ws = r#"
        fn ws_loop() {
            if matches!(ev_t, "response.completed" | "response.done" | "response.incomplete" | "response.cancelled")
                && last_completed_response_id.is_some()
                && ev_resp_id == last_completed_response_id.as_deref()
            {
                continue;
            }
        }
    "#;
    let (_, bad_ws_hits) = check_g26_ws_terminal_dedup("syn_gw.rs", bad_ws);
    assert!(
        bad_ws_hits.iter().any(|v| v.contains("response.canceled"))
            && bad_ws_hits.iter().any(|v| v.contains("response.failed")),
        "G26 self-check must catch missing response.canceled / response.failed: {bad_ws_hits:?}"
    );

    let bad_cg = r#"
        const OFFICIAL_CODEX_APP_SERVER_ORIGINATORS: &[&str] = &["codex_app_server"];
        pub fn is_codex_official_originator(originator: Option<&str>) -> bool {
            let v = originator.unwrap_or("");
            v.starts_with("codex ")
        }
    "#;
    let bad_cg_hits = check_g26_client_gate_originator("syn_cg.rs", bad_cg);
    assert!(
        bad_cg_hits.iter().any(|v| v.contains("starts_with(\"codex \")")),
        "G26 self-check must catch bare starts_with(\"codex \"): {bad_cg_hits:?}"
    );
    assert!(
        bad_cg_hits.iter().any(|v| v.contains("`claude`"))
            && bad_cg_hits.iter().any(|v| v.contains("`anthropic`")),
        "G26 self-check must catch missing claude/anthropic reject checks: {bad_cg_hits:?}"
    );
    assert!(
        bad_cg_hits.iter().any(|v| v.contains("codex app server")),
        "G26 self-check must catch missing \"codex app server\": {bad_cg_hits:?}"
    );

    let (dedup_sites, mut violations) = check_g26_ws_terminal_dedup(gw_rel, &gw_cleaned);
    assert!(
        dedup_sites >= 2,
        "G26 non-vacuous guard: expected >= 2 WS terminal dedup sites in {gw_rel}, found {dedup_sites}"
    );
    violations.extend(check_g26_client_gate_originator(cg_rel, &cg_cleaned));
    assert!(
        violations.is_empty(),
        "G26 violations:\n{}",
        violations.join("\n")
    );
}

// =============================================================================
// G27: Block OAuth direct fallback + proactive OAuth PermanentRejection disable
// =============================================================================

fn check_g27_oauth_direct_fallback(rel: &str, cleaned: &str) -> (usize, Vec<String>) {
    let mut violations = Vec::new();
    let mut sites = 0usize;
    let fns = extract_fn_bodies(cleaned);
    for (name, line, body) in &fns {
        for (idx, _) in body.match_indices("fallback_mode == \"direct\"") {
            sites += 1;
            // Include the enclosing `if` / `else if` condition prefix since the last `;` or `{`
            // so both `if !is_oauth && ... { push }` and `if ... { if !is_oauth { push } }` match
            // without bleeding across adjacent `if` blocks.
            let prefix = &body[..idx];
            let cond_start = prefix
                .rfind([';', '{'])
                .map_or(0, |pos| pos + 1);
            let cond_head = &body[cond_start..idx];
            let tail = &body[idx..];
            let scoped = match tail.find('{') {
                Some(open_rel) => {
                    let after_open = &tail[open_rel..];
                    match find_balanced_rust_delimiter(after_open, 0, b'{', b'}') {
                        Some(close_rel) => &tail[..open_rel + close_rel + 1],
                        None => tail,
                    }
                }
                None => tail,
            };
            let combined = format!("{cond_head}{scoped}");
            let after_safe: String = combined.chars().take(600).collect();
            let compact: String = after_safe.chars().filter(|c| !c.is_whitespace()).collect();
            if name == "fetch_codex_models_manifest_from_upstream" {
                if compact.contains("push((None,None))") {
                    violations.push(format!(
                        "{rel}:{line} fn `{name}` must never push `(None, None)` direct fallback for OAuth manifest probes"
                    ));
                }
            } else if compact.contains("push((None,None))") && !compact.contains("!is_oauth") {
                violations.push(format!(
                    "{rel}:{line} fn `{name}` pushes direct fallback `(None, None)` without `!is_oauth` guard"
                ));
            }
        }
    }
    (sites, violations)
}

fn check_g27_proactive_oauth_rejection(rel: &str, cleaned: &str) -> (usize, Vec<String>) {
    let mut violations = Vec::new();
    let mut sites = 0usize;
    for (line, arm) in extract_match_arms_for_pattern(cleaned, "OAuthRefreshOutcome::PermanentlyRejected") {
        if !arm.contains("Proactive OAuth") {
            continue;
        }
        sites += 1;
        if !arm.contains("set_account_error(") {
            violations.push(format!(
                "{rel}:{line} proactive OAuth PermanentlyRejected arm must call `set_account_error`"
            ));
        }
        if !arm.contains("trigger_scheduler_reload_and_broadcast(") {
            violations.push(format!(
                "{rel}:{line} proactive OAuth PermanentlyRejected arm must call `trigger_scheduler_reload_and_broadcast`"
            ));
        }
    }
    (sites, violations)
}

#[test]
fn g27_oauth_no_direct_fallback_and_proactive_refresh_permanent_rejection() {
    let gw_rel = "backend/crates/apicloud-server/src/routes/gateway_routes.rs";
    let gw_raw = std::fs::read_to_string(repo_root().join(gw_rel)).expect("read gateway_routes.rs");
    let gw_cleaned = strip_rust_comments(&extract_non_test_source(&gw_raw));

    let lib_rel = "backend/crates/apicloud-server/src/lib.rs";
    let lib_raw = std::fs::read_to_string(repo_root().join(lib_rel)).expect("read lib.rs");
    let lib_cleaned = strip_rust_comments(&extract_non_test_source(&lib_raw));

    // Negative self-checks (including a second unguarded occurrence inside the same function)
    let bad_gw = r#"
        fn send_upstream_with_ct_and_proxy_failover() {
            if primary_proxy.is_some_and(|p| p.fallback_mode == "direct") {
                if !is_oauth {
                    proxies_to_try.push((None, None));
                }
            }
            if other_proxy.is_some_and(|p| p.fallback_mode == "direct") {
                proxies_to_try.push((None, None));
            }
        }
        fn fetch_codex_models_manifest_from_upstream() {
            if p.fallback_mode == "direct" {
                proxies_to_try.push((None, None));
            }
        }
    "#;
    let (bad_gw_sites, bad_gw_hits) = check_g27_oauth_direct_fallback("syn_gw.rs", bad_gw);
    assert_eq!(bad_gw_sites, 3, "G27 self-check must inspect every occurrence");
    assert!(
        bad_gw_hits.iter().any(|v| v.contains("!is_oauth"))
            && bad_gw_hits.iter().any(|v| v.contains("fetch_codex_models_manifest_from_upstream")),
        "G27 self-check must catch unguarded OAuth direct fallback (incl. 2nd site)"
    );

    let bad_lib = r#"
        fn loop_refresh() {
            match outcome {
                OAuthRefreshOutcome::PermanentlyRejected(msg) => {
                    warn!(error = %msg, "Proactive OAuth token refresh permanently rejected");
                }
            }
        }
    "#;
    let (_, bad_lib_hits) = check_g27_proactive_oauth_rejection("syn_lib.rs", bad_lib);
    assert!(
        bad_lib_hits.iter().any(|v| v.contains("set_account_error"))
            && bad_lib_hits.iter().any(|v| v.contains("trigger_scheduler_reload_and_broadcast")),
        "G27 self-check must catch missing set_account_error / reload"
    );

    let (gw_sites, mut violations) = check_g27_oauth_direct_fallback(gw_rel, &gw_cleaned);
    assert!(
        gw_sites >= 3,
        "G27 non-vacuous guard: expected >= 3 direct fallback sites in {gw_rel}"
    );
    let (lib_sites, lib_violations) = check_g27_proactive_oauth_rejection(lib_rel, &lib_cleaned);
    assert!(
        lib_sites >= 1,
        "G27 non-vacuous guard: expected >= 1 proactive PermanentlyRejected arm in {lib_rel}"
    );
    violations.extend(lib_violations);
    assert!(
        violations.is_empty(),
        "G27 violations:\n{}",
        violations.join("\n")
    );
}

// =============================================================================
// G28: OAuth profile headers + refresh_reason + fingerprint stripping/budget
// =============================================================================

fn check_g28_oauth_profile_and_reason(rel: &str, cleaned: &str) -> (usize, Vec<String>) {
    let mut violations = Vec::new();
    let mut sites = 0usize;
    for (name, line, body) in extract_fn_bodies(cleaned) {
        if name == "exchange_oauth_code_at_with_policy" {
            sites += 1;
            if !body.contains("build_codex_oauth_client_headers_for_profile(") {
                violations.push(format!(
                    "{rel}:{line} fn `{name}` must call `build_codex_oauth_client_headers_for_profile`"
                ));
            }
        } else if name == "refresh_oauth_token_at_with_policy" {
            sites += 1;
            if !body.contains("build_codex_oauth_client_headers_for_profile(") {
                violations.push(format!(
                    "{rel}:{line} fn `{name}` must call `build_codex_oauth_client_headers_for_profile`"
                ));
            }
            if !body.contains("\"refresh_reason\"") {
                violations.push(format!(
                    "{rel}:{line} fn `{name}` must send `\"refresh_reason\"`"
                ));
            }
        }
    }
    (sites, violations)
}

fn check_g28_fingerprint_stripping(rel: &str, cleaned: &str) -> (usize, Vec<String>) {
    let mut violations = Vec::new();
    let mut sites = 0usize;
    for (name, line, body) in extract_fn_bodies(cleaned) {
        if name == "apply_fingerprint_headers" {
            sites += 1;
            for hdr in [
                "x-oai-attestation",
                "traceparent",
                "tracestate",
                "x-responsesapi-include-timing-metrics",
                "x-codex-parent-thread-id",
            ] {
                if !body.contains(&format!("\"{hdr}\"")) {
                    violations.push(format!(
                        "{rel}:{line} fn `{name}` must strip header `{hdr}`"
                    ));
                }
            }
        } else if name == "rewrite_turn_metadata_json" {
            sites += 1;
            if !body.contains("\"workspaces\"") {
                violations.push(format!(
                    "{rel}:{line} fn `{name}` must strip `\"workspaces\"`"
                ));
            }
            if !body.contains("MAX_TURN_METADATA_BYTES") {
                violations.push(format!(
                    "{rel}:{line} fn `{name}` must enforce `MAX_TURN_METADATA_BYTES`"
                ));
            }
        }
    }
    (sites, violations)
}

#[test]
fn g28_oauth_profile_headers_refresh_reason_and_fingerprint_stripping() {
    let oauth_rel = "backend/crates/apicloud-openai/src/oauth.rs";
    let oauth_raw = std::fs::read_to_string(repo_root().join(oauth_rel)).expect("read oauth.rs");
    let oauth_cleaned = strip_rust_comments(&extract_non_test_source(&oauth_raw));

    let fp_rel = "backend/crates/apicloud-openai/src/fingerprint.rs";
    let fp_raw = std::fs::read_to_string(repo_root().join(fp_rel)).expect("read fingerprint.rs");
    let fp_cleaned = strip_rust_comments(&extract_non_test_source(&fp_raw));

    // Negative self-checks
    let bad_oauth = r#"
        pub async fn exchange_oauth_code_at_with_policy() {
            let _ = build_codex_oauth_client_headers(None);
        }
        pub async fn refresh_oauth_token_at_with_policy() {
            let _ = build_codex_oauth_client_headers(None);
        }
    "#;
    let (_, bad_oauth_hits) = check_g28_oauth_profile_and_reason("syn_oauth.rs", bad_oauth);
    assert!(
        bad_oauth_hits.len() >= 3,
        "G28 self-check must catch missing profile helper and refresh_reason"
    );

    let bad_fp = r#"
        pub fn apply_fingerprint_headers(headers: &mut Vec<(String, String)>) {
            headers.retain(|(k, _)| !k.eq_ignore_ascii_case("x-oai-attestation"));
        }
        fn rewrite_turn_metadata_json(raw: &str) -> Option<String> {
            Some(raw.to_string())
        }
    "#;
    let (_, bad_fp_hits) = check_g28_fingerprint_stripping("syn_fp.rs", bad_fp);
    assert!(
        bad_fp_hits.iter().any(|v| v.contains("traceparent"))
            && bad_fp_hits.iter().any(|v| v.contains("workspaces"))
            && bad_fp_hits.iter().any(|v| v.contains("MAX_TURN_METADATA_BYTES")),
        "G28 self-check must catch missing header/metadata stripping: {bad_fp_hits:?}"
    );

    let (oauth_sites, mut violations) = check_g28_oauth_profile_and_reason(oauth_rel, &oauth_cleaned);
    assert_eq!(
        oauth_sites, 2,
        "G28 non-vacuous guard: expected 2 OAuth functions in oauth.rs"
    );
    let (fp_sites, fp_violations) = check_g28_fingerprint_stripping(fp_rel, &fp_cleaned);
    assert_eq!(
        fp_sites, 2,
        "G28 non-vacuous guard: expected 2 fingerprint functions in {fp_rel}, found {fp_sites}"
    );
    violations.extend(fp_violations);
    assert!(
        violations.is_empty(),
        "G28 violations:\n{}",
        violations.join("\n")
    );
}

// =============================================================================
// G29: 403 window preservation + infra cookie hygiene + alpha_search 401 symmetry
// =============================================================================

fn check_g29_ewma_no_403_clear(rel: &str, cleaned: &str) -> (usize, Vec<String>) {
    let mut violations = Vec::new();
    let mut sites = 0usize;
    for (name, line, body) in extract_fn_bodies(cleaned) {
        if matches!(name.as_str(), "record_success_at" | "record_success_no_ttft_at") {
            sites += 1;
            let compact: String = body.chars().filter(|c| !c.is_whitespace()).collect();
            if compact.contains("recent_forbidden_403s.clear()") {
                violations.push(format!(
                    "{rel}:{line} fn `{name}` must never call `recent_forbidden_403s.clear()`"
                ));
            }
        }
    }
    (sites, violations)
}

fn check_g29_pool_infra_cookies(rel: &str, cleaned: &str) -> (usize, Vec<String>) {
    let mut violations = Vec::new();
    let mut sites = 0usize;
    for (name, line, body) in extract_fn_bodies(cleaned) {
        if name == "is_allowed_chatgpt_infra_cookie_name" {
            sites += 1;
            for (_, lit) in extract_string_literals(&body) {
                let low = lit.to_ascii_lowercase();
                if low.contains('*')
                    || low.contains("session")
                    || low.contains("auth")
                    || low.contains("token")
                    || low == "sid"
                {
                    violations.push(format!(
                        "{rel}:{line} infra cookie allowlist must not include wildcard/session cookie `{lit}`"
                    ));
                }
            }
        } else if matches!(
            name.as_str(),
            "evict_account" | "evict_proxy" | "evict_account_for_proxy"
        ) {
            sites += 1;
            if !body.contains("infra_cookies") {
                violations.push(format!(
                    "{rel}:{line} fn `{name}` must evict `infra_cookies`"
                ));
            }
        }
    }
    (sites, violations)
}

fn check_g29_alpha_search_401_symmetry(rel: &str, cleaned: &str) -> (usize, Vec<String>) {
    let mut violations = Vec::new();
    let mut sites = 0usize;
    for (name, line, body) in extract_fn_bodies(cleaned) {
        if name != "alpha_search" {
            continue;
        }
        for (_, arm) in extract_match_arms_for_pattern(&body, "UpstreamErrorAction::OAuthTokenInvalid") {
            sites += 1;
            let err_calls = arm.matches("set_account_error(").count();
            if err_calls < 3 {
                violations.push(format!(
                    "{rel}:{line} alpha_search OAuthTokenInvalid arm must call `set_account_error` for missing_scope, PermanentlyRejected, and post-refresh 401 (found {err_calls})"
                ));
            }
            if !arm.contains("if *missing_scope") && !arm.contains("if missing_scope") {
                violations.push(format!(
                    "{rel}:{line} alpha_search OAuthTokenInvalid arm must explicitly handle `missing_scope` with `set_account_error`"
                ));
            }
        }
    }
    (sites, violations)
}

#[test]
fn g29_ewma_403_window_infra_cookies_and_alpha_search_401_symmetry() {
    let ewma_rel = "backend/crates/apicloud-scheduler/src/ewma.rs";
    let ewma_raw = std::fs::read_to_string(repo_root().join(ewma_rel)).expect("read ewma.rs");
    let ewma_cleaned = strip_rust_comments(&extract_non_test_source(&ewma_raw));

    let pool_rel = "backend/crates/apicloud-openai/src/pool.rs";
    let pool_raw = std::fs::read_to_string(repo_root().join(pool_rel)).expect("read pool.rs");
    let pool_cleaned = strip_rust_comments(&extract_non_test_source(&pool_raw));

    let gw_rel = "backend/crates/apicloud-server/src/routes/gateway_routes.rs";
    let gw_raw = std::fs::read_to_string(repo_root().join(gw_rel)).expect("read gateway_routes.rs");
    let gw_cleaned = strip_rust_comments(&extract_non_test_source(&gw_raw));

    // Negative self-checks
    let bad_ewma = r#"
        pub(crate) fn record_success_at(&self) {
            entry.recent_forbidden_403s.clear();
        }
        pub(crate) fn record_success_no_ttft_at(&self) {
            entry.recent_forbidden_403s.clear();
        }
    "#;
    let (_, bad_ewma_hits) = check_g29_ewma_no_403_clear("syn_ewma.rs", bad_ewma);
    assert_eq!(bad_ewma_hits.len(), 2, "G29 self-check must catch 403 clear: {bad_ewma_hits:?}");

    let bad_pool = r#"
        pub fn is_allowed_chatgpt_infra_cookie_name(name: &str) -> bool {
            matches!(name, "__cf_bm" | "session_id" | "cf_*")
        }
        pub fn evict_account(&self, id: i64) {
            self.clients.retain(|_, _| true);
        }
        pub fn evict_proxy(&self, id: i64) {
            self.clients.retain(|_, _| true);
        }
        pub fn evict_account_for_proxy(&self, id: i64, p: Option<i64>) {
            self.clients.retain(|_, _| true);
        }
    "#;
    let (_, bad_pool_hits) = check_g29_pool_infra_cookies("syn_pool.rs", bad_pool);
    assert!(
        bad_pool_hits.len() >= 5,
        "G29 self-check must catch session/wildcard cookie & missing evictions: {bad_pool_hits:?}"
    );

    let bad_gw = r#"
        pub async fn alpha_search() {
            match action {
                UpstreamErrorAction::OAuthTokenInvalid { missing_scope, .. } => {
                    if !missing_scope {
                        let _ = set_account_error(&db, 1, "x").await;
                    }
                }
            }
        }
    "#;
    let (_, bad_gw_hits) = check_g29_alpha_search_401_symmetry("syn_gw.rs", bad_gw);
    assert!(
        bad_gw_hits.len() >= 2,
        "G29 self-check must catch alpha_search 401 asymmetry: {bad_gw_hits:?}"
    );

    let (ewma_sites, mut violations) = check_g29_ewma_no_403_clear(ewma_rel, &ewma_cleaned);
    assert_eq!(ewma_sites, 2, "G29 non-vacuous guard: expected 2 EWMA success fns, found {ewma_sites}");
    let (pool_sites, pool_violations) = check_g29_pool_infra_cookies(pool_rel, &pool_cleaned);
    assert_eq!(pool_sites, 4, "G29 non-vacuous guard: expected 4 pool fns, found {pool_sites}");
    let (gw_sites, gw_violations) = check_g29_alpha_search_401_symmetry(gw_rel, &gw_cleaned);
    assert!(gw_sites >= 1, "G29 non-vacuous guard: expected >= 1 alpha_search 401 arm, found {gw_sites}");
    violations.extend(pool_violations);
    violations.extend(gw_violations);
    assert!(
        violations.is_empty(),
        "G29 violations:\n{}",
        violations.join("\n")
    );
}

// =============================================================================
// G30: CodeQL production anti-regression guard
//      (1) No `Vec::with_capacity(req.<field>.len()...)` (rust/uncontrolled-allocation-size)
//      (2) No deprecated `Nonce::from_slice` or zero-init `[0u8; 12]` nonce in crypto.rs
//      (3) `OAuthRefreshOutcome` keeps custom redacted `fmt::Debug` (no `#[derive(Debug)]`)
//      (4) `verify_jwt` keeps `validate_nbf = true` and `set_required_spec_claims`
// =============================================================================

fn check_g30_prod_source(rel: &str, non_test_cleaned: &str) -> (usize, Vec<String>) {
    let mut violations = Vec::new();
    let mut checks = 0usize;

    for (idx, line) in non_test_cleaned.lines().enumerate() {
        let trimmed = line.trim();
        if trimmed.contains("Vec::with_capacity(") {
            checks += 1;
            if trimmed.contains("req.") && trimmed.contains(".len()") {
                violations.push(format!(
                    "{rel}:{}: Vec::with_capacity uses request length (CodeQL rust/uncontrolled-allocation-size); validate upper bound and use Vec::new()",
                    idx + 1
                ));
            }
        }
    }

    if rel.ends_with("apicloud-core/src/crypto.rs") {
        checks += 1;
        if non_test_cleaned.contains("Nonce::from_slice(") {
            violations.push(format!(
                "{rel}: uses deprecated Nonce::from_slice; use Nonce::from([u8; 12])"
            ));
        }
        if non_test_cleaned.contains("let mut nonce_bytes = [0u8; 12]")
            || non_test_cleaned.contains("let mut nonce = [0u8; 12]")
        {
            violations.push(format!(
                "{rel}: zero-initializes AES-GCM nonce array (CodeQL rust/hard-coded-cryptographic-value); use `rand::rng().random()`"
            ));
        }
    }

    if rel.ends_with("apicloud-server/src/state.rs") {
        checks += 1;
        if !non_test_cleaned.contains("impl std::fmt::Debug for OAuthRefreshOutcome")
            && !non_test_cleaned.contains("impl fmt::Debug for OAuthRefreshOutcome")
        {
            violations.push(format!(
                "{rel}: OAuthRefreshOutcome must keep custom redacting fmt::Debug impl"
            ));
        }
        if !non_test_cleaned.contains("\"<redacted>\"") {
            violations.push(format!(
                "{rel}: OAuthRefreshOutcome custom Debug must redact refreshed tokens"
            ));
        }
    }

    if rel.ends_with("apicloud-server/src/auth.rs") {
        checks += 1;
        if !non_test_cleaned.contains("validation.validate_nbf = true;") {
            violations.push(format!(
                "{rel}: verify_jwt must keep `validation.validate_nbf = true;`"
            ));
        }
        if !non_test_cleaned.contains("validation.set_required_spec_claims(") {
            violations.push(format!(
                "{rel}: verify_jwt must keep `validation.set_required_spec_claims(...)`"
            ));
        }
    }

    (checks, violations)
}

#[test]
fn g30_codeql_prod_security_invariants() {
    // Negative self-checks
    let (_, bad_alloc) = check_g30_prod_source(
        "syn_routes.rs",
        "let mut v = Vec::with_capacity(req.ip_whitelist.len().min(64));",
    );
    assert_eq!(bad_alloc.len(), 1, "G30 self-check must catch req.<field>.len() in Vec::with_capacity");

    let (_, bad_crypto) = check_g30_prod_source(
        "backend/crates/apicloud-core/src/crypto.rs",
        "let mut nonce_bytes = [0u8; 12]; let n = Nonce::from_slice(&nonce_bytes);",
    );
    assert_eq!(bad_crypto.len(), 2, "G30 self-check must catch zero nonce & Nonce::from_slice");

    let (_, bad_state) = check_g30_prod_source(
        "backend/crates/apicloud-server/src/state.rs",
        "#[derive(Debug, Clone)] pub enum OAuthRefreshOutcome { Refreshed(String) }",
    );
    assert_eq!(bad_state.len(), 2, "G30 self-check must catch missing redacted Debug impl");

    let (_, bad_auth) = check_g30_prod_source(
        "backend/crates/apicloud-server/src/auth.rs",
        "pub fn verify_jwt() { let mut validation = Validation::new(Algorithm::HS256); }",
    );
    assert_eq!(bad_auth.len(), 2, "G30 self-check must catch missing validate_nbf & required_spec_claims");

    let mut total_checks = 0usize;
    let mut matched_core_files = 0usize;
    let mut violations = Vec::new();
    for path in collect_crate_src_rs_files() {
        let rel = rel_path(&path);
        if is_test_only_file(&rel) {
            continue;
        }
        if rel.ends_with("crates/apicloud-core/src/crypto.rs")
            || rel.ends_with("crates/apicloud-server/src/state.rs")
            || rel.ends_with("crates/apicloud-server/src/auth.rs")
        {
            matched_core_files += 1;
        }
        let raw = std::fs::read_to_string(&path).expect("read crate src file");
        let cleaned = strip_rust_comments(&extract_non_test_source(&raw));
        let (cnt, mut hits) = check_g30_prod_source(&rel, &cleaned);
        total_checks += cnt;
        violations.append(&mut hits);
    }

    assert_eq!(
        matched_core_files, 3,
        "G30 non-vacuous guard: expected crypto.rs, state.rs, and auth.rs to all be scanned"
    );
    assert!(
        total_checks >= 5,
        "G30 non-vacuous guard: expected >= 5 checked sites"
    );
    assert!(
        violations.is_empty(),
        "G30 violations:\n{}",
        violations.join("\n")
    );
}

// =============================================================================
// G31: CodeQL test-suite hygiene guard (shift-left defense against repeat alerts)
//      (1) Forbids string-literal passwords in `.register_member(email, "...")`
//      (2) Forbids `got {other:?}` / `got {outcome:?}` on OAuthRefreshOutcome panic/assert
//      (3) Forbids interpolating sensitive-named locals in assert/panic format strings
// =============================================================================

fn check_g31_test_source(rel: &str, cleaned: &str) -> (usize, Vec<String>) {
    let mut violations = Vec::new();
    let mut scanned_calls = 0usize;

    // 1. Scan `.register_member(` calls: second argument must NOT be a string literal
    let needle = ".register_member(";
    let bytes = cleaned.as_bytes();
    let mut pos = 0usize;
    while let Some(found) = cleaned[pos..].find(needle) {
        let call_start = pos + found + needle.len();
        scanned_calls += 1;
        // Find top-level comma separating arg1 (email) and arg2 (pw)
        let mut depth = 0i32;
        let mut i = call_start;
        let mut arg2_start = None;
        while i < bytes.len() {
            if let Some(next_i) = skip_rust_literal(cleaned, i) {
                i = next_i;
                continue;
            }
            match bytes[i] {
                b'(' | b'[' | b'{' => depth += 1,
                b')' | b']' | b'}' => {
                    if depth == 0 {
                        break;
                    }
                    depth -= 1;
                }
                b',' if depth == 0 => {
                    arg2_start = Some(i + 1);
                    break;
                }
                _ => {}
            }
            i += 1;
        }
        if let Some(a2) = arg2_start {
            let rest = cleaned[a2..].trim_start();
            if rest.starts_with('"') || rest.starts_with("r\"") || rest.starts_with("r#\"") {
                let line_no = cleaned[..call_start].bytes().filter(|&b| b == b'\n').count() + 1;
                violations.push(format!(
                    "{rel}:{line_no}: register_member uses a hard-coded string literal password (CodeQL rust/hard-coded-cryptographic-value); use fixture_pw()"
                ));
            }
        }
        pos = call_start;
    }

    // 2. Scan lines for known CodeQL rust/cleartext-logging sink patterns in tests
    let lines: Vec<&str> = cleaned.lines().collect();
    let tainted_interpolations = [
        "{oauth_res",
        "{outcome:?",
        "{rot_outcome:?",
        "{bad_oauth_hits",
        "{oauth_rel}",
        "{oauth_sites}",
        "{account_evict_fns}",
        "{secret:?",
    ];
    for (idx, line) in lines.iter().enumerate() {
        let trimmed = line.trim();
        for pat in tainted_interpolations {
            if trimmed.contains(pat) {
                violations.push(format!(
                    "{rel}:{}: sensitive-named interpolation `{pat}` in test message triggers CodeQL rust/cleartext-logging",
                    idx + 1
                ));
            }
        }
        // Catch `other => panic!("... {other:?}")` (single-line or rustfmt-wrapped) inside OAuthRefreshOutcome match blocks
        if trimmed.contains("other =>") {
            let fwd_end = (idx + 3).min(lines.len().saturating_sub(1));
            let arm_snippet = lines[idx..=fwd_end].join(" ");
            if arm_snippet.contains("panic!(") && arm_snippet.contains("{other:?}") {
                let win_start = idx.saturating_sub(12);
                let context = lines[win_start..=idx].join("\n");
                if context.contains("OAuthRefreshOutcome") {
                    violations.push(format!(
                        "{rel}:{}: OAuthRefreshOutcome catch-all panic interpolates `{{other:?}}` (CodeQL rust/cleartext-logging); match explicit variants with `(_)`",
                        idx + 1
                    ));
                }
            }
        }
    }

    (scanned_calls, violations)
}

#[test]
fn g31_codeql_test_hygiene_no_cleartext_or_hardcoded_passwords() {
    // Negative self-checks (including multi-line rustfmt-wrapped panic arm)
    let bad_sample = r#"
        let _ = h.register_member("u@example.com", "HardCodedPass!123").await;
        match res {
            OAuthRefreshOutcome::Refreshed(t) => assert_eq!(t, "x"),
            other => panic!("unexpected: {other:?}"),
        }
        match res2 {
            OAuthRefreshOutcome::Refreshed(t) => {
                assert_eq!(t, "y");
                assert!(!t.is_empty());
                let _ = t.len();
                let _ = t.as_bytes();
                assert_ne!(t, "z");
            }
            other => panic!(
                "unexpected wrapped: {other:?}"
            ),
        }
        assert!(ok, "failed: {oauth_res}");
    "#;
    let (bad_calls, bad_hits) = check_g31_test_source("syn_test.rs", bad_sample);
    assert_eq!(bad_calls, 1, "G31 self-check must count register_member calls");
    assert_eq!(bad_hits.len(), 4, "G31 self-check must catch all 4 CodeQL anti-patterns");

    // Positive self-check
    let good_sample = r#"
        let pw = fixture_pw();
        let _ = h.register_member("u@example.com", &pw).await;
        match res {
            OAuthRefreshOutcome::Refreshed(t) => assert_eq!(t, "x"),
            OAuthRefreshOutcome::InProgressOrTransient(_) => panic!("transient"),
            OAuthRefreshOutcome::PermanentlyRejected(_) => panic!("rejected"),
        }
    "#;
    let (_, good_hits) = check_g31_test_source("syn_good.rs", good_sample);
    assert!(good_hits.is_empty(), "G31 positive self-check must pass cleanly");

    let mut test_files = Vec::new();
    collect_files_with_ext(
        &repo_root().join("backend/crates/apicloud-server/tests"),
        "rs",
        &mut test_files,
    );
    let mut total_calls = 0usize;
    let mut violations = Vec::new();
    for path in &test_files {
        let rel = rel_path(path);
        // Skip G31's own synthetic self-check literals in this file
        if rel.ends_with("architecture_guard_tests.rs") {
            continue;
        }
        let raw = std::fs::read_to_string(path).expect("read integration test file");
        let cleaned = strip_rust_comments(&raw);
        let (calls, mut hits) = check_g31_test_source(&rel, &cleaned);
        total_calls += calls;
        violations.append(&mut hits);
    }

    assert!(
        test_files.len() >= 8 && total_calls >= 15,
        "G31 non-vacuous guard: expected >= 8 test files and >= 15 register_member calls"
    );
    assert!(
        violations.is_empty(),
        "G31 violations:\n{}",
        violations.join("\n")
    );
}

fn check_g32_gateway_source(src: &str) -> (usize, Vec<String>) {
    let cleaned = strip_rust_comments(&extract_non_test_source(src));
    let mut checks = 0usize;
    let mut violations = Vec::new();
    let snippet = |s: &str, idx: usize| -> String {
        s[idx..].chars().take(80).collect::<String>().replace('\n', " ")
    };

    // 1. GatewayErrorLogKind enum + isolated failover-hop WARN message
    checks += 1;
    let failover_msg = "Gateway upstream failover hop recorded (non-SLA)";
    let cancel_msg = "Gateway client cancellation recorded (non-SLA)";
    let local_429_msg = "Gateway local rate/concurrency rejection recorded (non-SLA)";
    if !cleaned.contains("enum GatewayErrorLogKind") {
        violations.push("missing enum GatewayErrorLogKind".to_string());
    }
    let failover_hits: Vec<usize> = cleaned
        .match_indices(failover_msg)
        .map(|(i, _)| i)
        .collect();
    if failover_hits.len() != 1 {
        violations.push(format!(
            "expected exactly 1 occurrence of '{failover_msg}', found {}",
            failover_hits.len()
        ));
    }
    if let Some((fn_idx, _)) = cleaned.match_indices("fn record_gateway_error_inner").next() {
        if let Some(open_rel) = cleaned[fn_idx..].find('{') {
            let open_idx = fn_idx + open_rel;
            if let Some(close_idx) = find_balanced_rust_delimiter(&cleaned, open_idx, b'{', b'}') {
                let fn_body = &cleaned[open_idx..=close_idx];
                if let Some((hop_idx, _)) = fn_body
                    .match_indices("GatewayErrorLogKind::UpstreamFailoverHop =>")
                    .next()
                {
                    if let Some(rel) = fn_body[hop_idx..].find('{')
                        && let Some(hop_close) =
                            find_balanced_rust_delimiter(fn_body, hop_idx + rel, b'{', b'}')
                    {
                        let hop_body = &fn_body[hop_idx + rel..=hop_close];
                        if !hop_body.contains(failover_msg) {
                            violations.push(
                                "UpstreamFailoverHop arm missing failover hop message".to_string(),
                            );
                        }
                    } else {
                        violations.push(
                            "could not parse arm body for GatewayErrorLogKind::UpstreamFailoverHop =>"
                                .to_string(),
                        );
                    }
                } else {
                    violations.push("missing UpstreamFailoverHop match arm".to_string());
                }
                for (arm, expected_msg) in [
                    ("GatewayErrorLogKind::ClientCancelled =>", cancel_msg),
                    ("GatewayErrorLogKind::LocalRateLimit =>", local_429_msg),
                ] {
                    if let Some((arm_idx, _)) = fn_body.match_indices(arm).next() {
                        let arm_open_rel = fn_body[arm_idx..].find('{');
                        if let Some(rel) = arm_open_rel
                            && let Some(arm_close) =
                                find_balanced_rust_delimiter(fn_body, arm_idx + rel, b'{', b'}')
                        {
                            let arm_body = &fn_body[arm_idx + rel..=arm_close];
                            if !arm_body.contains(expected_msg) {
                                violations.push(format!(
                                    "{arm} missing distinct message '{expected_msg}'"
                                ));
                            }
                            if arm_body.contains(failover_msg) {
                                violations.push(format!(
                                    "{arm} wrongly reuses failover hop message: {}",
                                    snippet(arm_body, 0)
                                ));
                            }
                        } else {
                            violations.push(format!("could not parse arm body for {arm}"));
                        }
                    } else {
                        violations.push(format!("missing match arm {arm}"));
                    }
                }
            }
        }
    } else {
        violations.push("missing fn record_gateway_error_inner".to_string());
    }

    // 2. PreResponseCancelAuditGuard Drop records 499 non-SLA ClientCancelled + handle_responses_inner disarms
    checks += 1;
    if let Some((drop_idx, _)) = cleaned
        .match_indices("impl Drop for PreResponseCancelAuditGuard")
        .next()
    {
        if let Some(open_rel) = cleaned[drop_idx..].find('{') {
            let open_idx = drop_idx + open_rel;
            if let Some(close_idx) = find_balanced_rust_delimiter(&cleaned, open_idx, b'{', b'}') {
                let drop_body = &cleaned[open_idx..=close_idx];
                for needle in [
                    "status: 499",
                    "ErrorCategory::ClientCancelled",
                    "GatewayErrorLogKind::ClientCancelled",
                    "false,",
                ] {
                    if !drop_body.contains(needle) {
                        violations.push(format!(
                            "PreResponseCancelAuditGuard::drop missing '{needle}'"
                        ));
                    }
                }
            }
        }
    } else {
        violations.push("missing impl Drop for PreResponseCancelAuditGuard".to_string());
    }
    let fn_bodies = extract_fn_bodies(&cleaned);
    let disarm_hits = fn_bodies
        .iter()
        .find(|(name, _, _)| name == "handle_responses_inner")
        .map(|(_, _, body)| body.match_indices("cancel_audit.disarm()").count())
        .unwrap_or(0);
    if disarm_hits < 5 {
        violations.push(format!(
            "handle_responses_inner expected >= 5 cancel_audit.disarm() exits, found {disarm_hits}"
        ));
    }

    // 3. MODELS_ETAG_HINT_STATE keyed by (String, String) with bounded eviction
    checks += 1;
    if !cleaned.contains(
        "static MODELS_ETAG_HINT_STATE: LazyLock<DashMap<(String, String), (String, Instant)>>",
    ) {
        violations.push(
            "MODELS_ETAG_HINT_STATE must use (String, String) key starting with node_id"
                .to_string(),
        );
    }
    if let Some((eval_idx, _)) = cleaned.match_indices("fn evaluate_models_etag_hint").next() {
        if let Some(open_rel) = cleaned[eval_idx..].find('{') {
            let open_idx = eval_idx + open_rel;
            if let Some(close_idx) = find_balanced_rust_delimiter(&cleaned, open_idx, b'{', b'}') {
                let eval_body = &cleaned[open_idx..=close_idx];
                if !eval_body.contains("MAX_MODELS_ETAG_HINTS")
                    || !eval_body.contains(".remove(")
                    || !eval_body.contains(".retain(")
                {
                    violations.push(
                        "evaluate_models_etag_hint missing bounded MAX_MODELS_ETAG_HINTS eviction"
                            .to_string(),
                    );
                }
            }
        }
    } else {
        violations.push("missing fn evaluate_models_etag_hint".to_string());
    }

    (checks, violations)
}

fn check_g32_upstream_error_source(src: &str) -> (usize, Vec<String>) {
    let cleaned = strip_rust_comments(&extract_non_test_source(src));
    let mut hits = 0usize;
    let mut violations = Vec::new();
    let Some((sq_idx, _)) = cleaned.match_indices("let structured_quota_code").next() else {
        violations.push("missing structured_quota_code in upstream_error.rs".to_string());
        return (hits, violations);
    };
    let tail: String = cleaned[sq_idx..].chars().take(1200).collect();
    for code in [
        "api_key_spend_limit_exceeded",
        "project_spend_limit_exceeded",
        "organization_spend_limit_exceeded",
    ] {
        hits += 1;
        if !tail.contains(code) {
            violations.push(format!("structured_quota_code missing '{code}'"));
        }
    }
    (hits, violations)
}

#[test]
fn g32_non_sla_log_separation_pre_header_499_models_etag_and_spend_codes() {
    // Negative self-checks
    let bad_gw = r#"
        fn record_gateway_error_inner() {
            warn!("Gateway upstream failover hop recorded (non-SLA)");
            warn!("Gateway upstream failover hop recorded (non-SLA)");
        }
        fn handle_responses_inner() {}
    "#;
    let (_, bad_gw_hits) = check_g32_gateway_source(bad_gw);
    assert!(
        bad_gw_hits.len() >= 4,
        "G32 negative self-check must flag missing enum/guard/etag/dup message, got {bad_gw_hits:?}"
    );
    let bad_hop_moved = r#"
        enum GatewayErrorLogKind { UpstreamFailoverHop, ClientCancelled, LocalRateLimit }
        fn record_gateway_error_inner() {
            match kind {
                GatewayErrorLogKind::UpstreamFailoverHop => {
                    warn!("wrong message");
                }
                GatewayErrorLogKind::ClientCancelled => {
                    debug!("Gateway client cancellation recorded (non-SLA)");
                }
                GatewayErrorLogKind::LocalRateLimit => {
                    info!("Gateway local rate/concurrency rejection recorded (non-SLA)");
                }
                _ => {
                    warn!("Gateway upstream failover hop recorded (non-SLA)");
                }
            }
        }
    "#;
    let (_, bad_hop_hits) = check_g32_gateway_source(bad_hop_moved);
    assert!(
        bad_hop_hits
            .iter()
            .any(|v| v.contains("UpstreamFailoverHop arm missing failover hop message")),
        "G32 negative self-check must catch failover hop message moved to a later arm, got {bad_hop_hits:?}"
    );
    let bad_ue = r#"let structured_quota_code = matches!(code, "usage_limit_reached");"#;
    let (_, bad_ue_hits) = check_g32_upstream_error_source(bad_ue);
    assert_eq!(
        bad_ue_hits.len(),
        3,
        "G32 negative self-check must catch all 3 missing spend limit codes"
    );

    let gw_path = repo_root().join("backend/crates/apicloud-server/src/routes/gateway_routes.rs");
    let gw_src = std::fs::read_to_string(&gw_path).expect("read gateway_routes.rs");
    let (gw_checks, gw_violations) = check_g32_gateway_source(&gw_src);
    assert_eq!(gw_checks, 3, "G32 gateway non-vacuous check count");
    assert!(
        gw_violations.is_empty(),
        "G32 gateway_routes.rs violations:\n{}",
        gw_violations.join("\n")
    );

    let ue_path = repo_root().join("backend/crates/apicloud-openai/src/upstream_error.rs");
    let ue_src = std::fs::read_to_string(&ue_path).expect("read upstream_error.rs");
    let (ue_checks, ue_violations) = check_g32_upstream_error_source(&ue_src);
    assert_eq!(ue_checks, 3, "G32 upstream_error non-vacuous check count");
    assert!(
        ue_violations.is_empty(),
        "G32 upstream_error.rs violations:\n{}",
        ue_violations.join("\n")
    );
}

fn extract_g33_fn_sig_and_body<'a>(cleaned: &'a str, fn_name: &str) -> Option<(&'a str, &'a str)> {
    let needle = format!("fn {fn_name}(");
    let mut search_from = 0usize;
    while let Some(rel) = cleaned[search_from..].find(&needle) {
        let idx = search_from + rel;
        let prev_ok = idx == 0
            || !cleaned.as_bytes()[idx - 1].is_ascii_alphanumeric()
                && cleaned.as_bytes()[idx - 1] != b'_';
        if prev_ok {
            let paren_open = idx + needle.len() - 1;
            if let Some(paren_close) =
                find_balanced_rust_delimiter(cleaned, paren_open, b'(', b')')
                && let Some(brace_rel) = cleaned[paren_close + 1..].find('{')
            {
                let brace_open = paren_close + 1 + brace_rel;
                if let Some(brace_close) =
                    find_balanced_rust_delimiter(cleaned, brace_open, b'{', b'}')
                {
                    return Some((
                        &cleaned[idx..brace_open],
                        &cleaned[brace_open..=brace_close],
                    ));
                }
            }
        }
        search_from = idx + needle.len();
    }
    None
}

fn check_g33_gateway_inbound_decompression_source(src: &str) -> (usize, Vec<String>) {
    let cleaned = strip_rust_comments(&extract_non_test_source(src));
    let mut checks = 0usize;
    let mut violations = Vec::new();

    // 1. Pre-auth middleware must validate Content-Encoding before buffering POST bodies
    if let Some((_, body)) = extract_g33_fn_sig_and_body(&cleaned, "gateway_pre_auth_middleware") {
        checks += 1;
        if !body.contains("parse_inbound_content_encoding") {
            violations.push(
                "gateway_pre_auth_middleware must call parse_inbound_content_encoding before buffering POST bodies".into(),
            );
        }
    } else {
        violations.push("missing gateway_pre_auth_middleware".into());
    }

    // 2. All 8 data-plane POST handlers must use `GatewayBytes` extractor (never bare `Bytes`, which
    //    produces plain-text 413 on chunked/streamed requests without Content-Length)
    let required_handlers = [
        "responses_http",
        "responses_compact",
        "responses_input_tokens",
        "chat_completions",
        "embeddings",
        "images_generations",
        "images_edits",
        "alpha_search",
    ];
    for name in required_handlers {
        if let Some((sig, _)) = extract_g33_fn_sig_and_body(&cleaned, name) {
            checks += 1;
            if !sig.contains("GatewayBytes(") {
                violations.push(format!(
                    "{name} must extract body via GatewayBytes(...) to guarantee JSON 413 envelopes on chunked uploads"
                ));
            }
        } else {
            violations.push(format!("missing gateway POST handler {name}"));
        }
    }

    // 3. All 4 ingress decode entrypoints must call `decode_inbound_request_body`
    for entry in [
        "handle_responses_inner",
        "responses_input_tokens",
        "alpha_search",
        "proxy_apikey_json_endpoint",
    ] {
        if let Some((_, body)) = extract_g33_fn_sig_and_body(&cleaned, entry) {
            checks += 1;
            if !body.contains("decode_inbound_request_body") {
                violations.push(format!(
                    "{entry} must decode inbound bodies via decode_inbound_request_body"
                ));
            }
        } else {
            violations.push(format!("missing ingress entrypoint {entry}"));
        }
    }

    // 4. Forbid unbounded decompression helpers in production gateway_routes.rs
    checks += 1;
    if cleaned.contains("zstd::stream::decode_all") || cleaned.contains("read_to_end(") {
        violations.push(
            "production gateway_routes.rs must never call unbounded zstd::stream::decode_all or read_to_end()".into(),
        );
    }

    // 5. `decompress_inbound_bounded` must enforce window accounting & post-decompression shrinking
    if let Some((_, body)) = extract_g33_fn_sig_and_body(&cleaned, "decompress_inbound_bounded") {
        checks += 1;
        if !body.contains("inspect_zstd_first_frame_header")
            || !body.contains("window_log_max(")
            || !body.contains("shrink_to(")
        {
            violations.push(
                "decompress_inbound_bounded must inspect zstd window header, cap window_log_max, and shrink_to decoded size".into(),
            );
        }
    } else {
        violations.push("missing decompress_inbound_bounded".into());
    }

    (checks, violations)
}

#[test]
fn g33_gateway_inbound_decompression_and_json_body_envelope() {
    // Negative self-checks
    let bad_src = r#"
        pub async fn gateway_pre_auth_middleware() {}
        pub async fn responses_http(body: Bytes) {}
        pub async fn responses_compact(body: Bytes) {}
        pub async fn responses_input_tokens(body: Bytes) { let _ = zstd::stream::decode_all(&body[..]); }
        pub async fn chat_completions(body: Bytes) {}
        pub async fn embeddings(body: Bytes) {}
        pub async fn images_generations(body: Bytes) {}
        pub async fn images_edits(body: Bytes) {}
        pub async fn alpha_search(body: Bytes) {}
        async fn handle_responses_inner() {}
        async fn proxy_apikey_json_endpoint() {}
        fn decompress_inbound_bounded() {}
    "#;
    let (_, bad_hits) = check_g33_gateway_inbound_decompression_source(bad_src);
    assert!(
        bad_hits.len() >= 14,
        "G33 negative self-check must flag bare Bytes, missing pre-auth/decode_inbound/window/shrink, and decode_all; got {bad_hits:?}"
    );

    let gw_path = repo_root().join("backend/crates/apicloud-server/src/routes/gateway_routes.rs");
    let gw_src = std::fs::read_to_string(&gw_path).expect("read gateway_routes.rs");
    let (checks, violations) = check_g33_gateway_inbound_decompression_source(&gw_src);
    assert_eq!(checks, 15, "G33 non-vacuous check count");
    assert!(
        violations.is_empty(),
        "G33 gateway_routes.rs violations:\n{}",
        violations.join("\n")
    );
}

// =============================================================================
// G34: Upstream WS affinity/reuse cap (<= 50m), Codex metadata parity & routing cookie isolation
// =============================================================================

fn check_g34_ws_source(src: &str) -> (usize, Vec<String>) {
    let non_test = extract_non_test_source(src);
    let cleaned = strip_rust_comments(&non_test);
    let mut checks = 0usize;
    let mut violations = Vec::new();

    // 1. MAX_WS_CONN_REUSE_AGE must be declared <= 50m and referenced >= 5 times in non-test code
    checks += 1;
    let reuse_age_uses = cleaned.matches("MAX_WS_CONN_REUSE_AGE").count();
    if reuse_age_uses < 6 {
        // 1 definition + >= 5 usages across is_expired, has_idle, checkout, keepalive, checkin
        violations.push(format!(
            "ws.rs must define and reference MAX_WS_CONN_REUSE_AGE >= 5 times in non-test code (found {reuse_age_uses} total occurrences)"
        ));
    }

    checks += 1;
    let has_safe_age = cleaned.contains("MAX_WS_CONN_REUSE_AGE: Duration = Duration::from_secs(45 * 60)")
        || cleaned.contains("MAX_WS_CONN_REUSE_AGE: Duration = Duration::from_secs(2700)");
    if !has_safe_age || cleaned.contains("Duration::from_secs(60 * 60)") {
        violations.push(
            "ws.rs must cap MAX_WS_CONN_REUSE_AGE at <= 50m (45m) and never regress to 60 * 60".into(),
        );
    }

    // 2. Affinity checkout entrypoints must exist
    checks += 1;
    if !cleaned.contains("fn checkout_idle_exact_response_id")
        || !cleaned.contains("fn checkout_or_dial_with_affinity")
        || !cleaned.contains("last_response_id")
    {
        violations.push(
            "ws.rs must expose checkout_idle_exact_response_id, checkout_or_dial_with_affinity, and last_response_id tracking".into(),
        );
    }

    (checks, violations)
}

fn check_g34_pool_source(src: &str) -> (usize, Vec<String>) {
    let non_test = extract_non_test_source(src);
    let cleaned = strip_rust_comments(&non_test);
    let mut checks = 0usize;
    let mut violations = Vec::new();

    checks += 1;
    if !cleaned.contains("routing_affinity_cookies")
        || !cleaned.contains("fn record_infra_cookies_from_response_with_affinity")
        || !cleaned.contains("fn infra_cookie_header_for_request_with_affinity")
    {
        violations.push(
            "pool.rs must isolate LB routing cookies in routing_affinity_cookies via *_with_affinity APIs".into(),
        );
    }

    for fn_name in ["evict_account", "evict_account_for_proxy", "evict_proxy"] {
        if let Some((_, body)) = extract_g33_fn_sig_and_body(&cleaned, fn_name) {
            checks += 1;
            if !body.contains("routing_affinity_cookies") {
                violations.push(format!(
                    "pool.rs::{fn_name} must evict routing_affinity_cookies alongside infra_cookies"
                ));
            }
        } else {
            violations.push(format!("pool.rs missing {fn_name}"));
        }
    }

    (checks, violations)
}

fn check_g34_metadata_parity_source(sse_src: &str, gw_src: &str) -> (usize, Vec<String>) {
    let sse_cleaned = strip_rust_comments(&extract_non_test_source(sse_src));
    let gw_cleaned = strip_rust_comments(&extract_non_test_source(gw_src));
    let mut checks = 0usize;
    let mut violations = Vec::new();

    checks += 1;
    if !sse_cleaned.contains("\"response.metadata\"")
        || !sse_cleaned.contains("\"codex.response.metadata\"")
        || !sse_cleaned.contains("\"codex.rate_limits\"")
        || !sse_cleaned.contains("\"responsesapi.websocket_timing\"")
    {
        violations.push(
            "sse.rs must handle response.metadata, codex.response.metadata, codex.rate_limits, and responsesapi.websocket_timing".into(),
        );
    }

    checks += 1;
    if !gw_cleaned.contains("\"response.metadata\"")
        || !gw_cleaned.contains("\"codex.response.metadata\"")
        || !gw_cleaned.contains("\"codex.rate_limits\"")
        || !gw_cleaned.contains("\"responsesapi.websocket_timing\"")
    {
        violations.push(
            "gateway_routes.rs must handle response.metadata, codex.response.metadata, codex.rate_limits, and responsesapi.websocket_timing".into(),
        );
    }

    (checks, violations)
}

#[test]
fn g34_ws_affinity_reuse_cap_codex_metadata_and_routing_cookie_isolation() {
    // Negative self-checks
    let bad_ws = r#"
        const MAX_WS_CONN_REUSE_AGE: Duration = Duration::from_secs(60 * 60);
        pub fn checkout_or_dial() {}
    "#;
    let (_, bad_ws_hits) = check_g34_ws_source(bad_ws);
    assert_eq!(
        bad_ws_hits.len(),
        3,
        "G34 ws negative self-check must flag all 3 violations; got {bad_ws_hits:?}"
    );

    let bad_pool = r#"
        pub fn evict_account(&self, _id: i64) { self.infra_cookies.clear(); }
        pub fn evict_account_for_proxy(&self, _id: i64, _p: Option<i64>) {}
        pub fn evict_proxy(&self, _p: i64) {}
    "#;
    let (_, bad_pool_hits) = check_g34_pool_source(bad_pool);
    assert_eq!(
        bad_pool_hits.len(),
        4,
        "G34 pool negative self-check must flag all 4 violations; got {bad_pool_hits:?}"
    );

    let (_, bad_meta_hits) = check_g34_metadata_parity_source(
        "fn f() { let _ = \"response.metadata\"; }",
        "fn g() { let _ = \"response.metadata\"; }",
    );
    assert_eq!(
        bad_meta_hits.len(),
        2,
        "G34 metadata parity negative self-check must flag both sse.rs and gateway_routes.rs; got {bad_meta_hits:?}"
    );

    let ws_src = std::fs::read_to_string(repo_root().join("backend/crates/apicloud-openai/src/ws.rs"))
        .expect("read ws.rs");
    let (ws_checks, ws_violations) = check_g34_ws_source(&ws_src);
    assert_eq!(ws_checks, 3, "G34 ws non-vacuous check count");
    assert!(ws_violations.is_empty(), "G34 ws violations:\n{}", ws_violations.join("\n"));

    let pool_src = std::fs::read_to_string(repo_root().join("backend/crates/apicloud-openai/src/pool.rs"))
        .expect("read pool.rs");
    let (pool_checks, pool_violations) = check_g34_pool_source(&pool_src);
    assert_eq!(pool_checks, 4, "G34 pool non-vacuous check count");
    assert!(pool_violations.is_empty(), "G34 pool violations:\n{}", pool_violations.join("\n"));

    let sse_src = std::fs::read_to_string(repo_root().join("backend/crates/apicloud-openai/src/sse.rs"))
        .expect("read sse.rs");
    let gw_src = std::fs::read_to_string(
        repo_root().join("backend/crates/apicloud-server/src/routes/gateway_routes.rs"),
    )
    .expect("read gateway_routes.rs");
    let (meta_checks, meta_violations) = check_g34_metadata_parity_source(&sse_src, &gw_src);
    assert_eq!(meta_checks, 2, "G34 metadata non-vacuous check count");
    assert!(
        meta_violations.is_empty(),
        "G34 metadata violations:\n{}",
        meta_violations.join("\n")
    );
}
