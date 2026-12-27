use std::io::{ErrorKind, Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::process::Command;
use std::thread;
use std::time::{Duration, Instant};

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(|p| p.parent())
        .and_then(|p| p.parent())
        .expect("workspace repo root")
        .to_path_buf()
}

#[test]
fn test_binary_jemalloc_conf_cli_and_healthcheck() {
    let bin = env!("CARGO_BIN_EXE_apicloud");
    let malloc_conf = "dirty_decay_ms:5000,muzzy_decay_ms:5000";

    // 1. --version runs under real tikv-jemallocator + production _RJEM_MALLOC_CONF with clean stderr
    let ver = Command::new(bin)
        .arg("--version")
        .env("_RJEM_MALLOC_CONF", malloc_conf)
        .output()
        .expect("spawn apicloud --version");
    assert!(
        ver.status.success(),
        "apicloud --version failed: {:?}",
        ver.status
    );
    let ver_stdout = String::from_utf8_lossy(&ver.stdout);
    let ver_stderr = String::from_utf8_lossy(&ver.stderr);
    assert!(
        ver_stdout.starts_with("apicloud "),
        "unexpected --version stdout: {ver_stdout}"
    );
    assert!(
        ver_stderr.trim().is_empty(),
        "unexpected stderr under _RJEM_MALLOC_CONF: {ver_stderr}"
    );

    // 2. --help exits 0 cleanly
    let help = Command::new(bin)
        .arg("--help")
        .env("_RJEM_MALLOC_CONF", malloc_conf)
        .output()
        .expect("spawn apicloud --help");
    assert!(help.status.success());
    assert!(String::from_utf8_lossy(&help.stdout).contains("healthcheck"));
    assert!(String::from_utf8_lossy(&help.stderr).trim().is_empty());

    // 3. Unknown flag exits 2
    let unknown = Command::new(bin)
        .arg("--definitely-unknown-flag")
        .env("_RJEM_MALLOC_CONF", malloc_conf)
        .output()
        .expect("spawn apicloud unknown flag");
    assert_eq!(unknown.status.code(), Some(2));

    // 4. Builtin healthcheck succeeds against a live HTTP /health 200 endpoint
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
    listener
        .set_nonblocking(true)
        .expect("set mock health listener nonblocking");
    let port = listener.local_addr().unwrap().port();
    let srv = thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    let _ = stream.set_nonblocking(false);
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                    let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
                    let mut buf = [0u8; 512];
                    let _ = stream.read(&mut buf);
                    let _ = stream.write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 15\r\nConnection: close\r\n\r\n{\"status\":\"ok\"}",
                    );
                    let _ = stream.flush();
                    return;
                }
                Err(e) if e.kind() == ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(10));
                }
                Err(_) => return,
            }
        }
    });

    let hc_ok = Command::new(bin)
        .arg("healthcheck")
        .env("_RJEM_MALLOC_CONF", malloc_conf)
        .env("SERVER_HOST", "127.0.0.1")
        .env("SERVER_PORT", port.to_string())
        .output()
        .expect("spawn apicloud healthcheck (ok)");
    srv.join().expect("mock health server thread");
    assert!(
        hc_ok.status.success(),
        "healthcheck should succeed against 200 OK: stderr={}",
        String::from_utf8_lossy(&hc_ok.stderr)
    );
    assert!(
        String::from_utf8_lossy(&hc_ok.stderr).trim().is_empty(),
        "unexpected stderr during healthcheck: {}",
        String::from_utf8_lossy(&hc_ok.stderr)
    );

    // 5. Builtin healthcheck fails non-zero when port is closed
    let hc_fail = Command::new(bin)
        .arg("healthcheck")
        .env("_RJEM_MALLOC_CONF", malloc_conf)
        .env("SERVER_HOST", "127.0.0.1")
        .env("SERVER_PORT", port.to_string())
        .output()
        .expect("spawn apicloud healthcheck (closed)");
    assert!(!hc_fail.status.success());
}

#[test]
fn test_dockerfiles_and_workflows_invariants() {
    let root = repo_root();

    let dockerfile = std::fs::read_to_string(root.join("deploy/Dockerfile"))
        .expect("read deploy/Dockerfile");
    let prebuilt = std::fs::read_to_string(root.join("deploy/Dockerfile.prebuilt"))
        .expect("read deploy/Dockerfile.prebuilt");
    let ci_yml = std::fs::read_to_string(root.join(".github/workflows/ci.yml"))
        .expect("read .github/workflows/ci.yml");
    let docker_pub_yml = std::fs::read_to_string(root.join(".github/workflows/docker-publish.yml"))
        .expect("read .github/workflows/docker-publish.yml");
    let security_yml = std::fs::read_to_string(root.join(".github/workflows/security.yml"))
        .expect("read .github/workflows/security.yml");
    let backend_reusable_yml =
        std::fs::read_to_string(root.join(".github/workflows/_backend-verify.yml"))
            .expect("read .github/workflows/_backend-verify.yml");
    let frontend_reusable_yml =
        std::fs::read_to_string(root.join(".github/workflows/_frontend-verify.yml"))
            .expect("read .github/workflows/_frontend-verify.yml");

    // Both Dockerfiles enforce non-root runtime, TLS roots, tzdata, jemalloc conf, and HEALTHCHECK
    for (name, content) in [
        ("deploy/Dockerfile", &dockerfile),
        ("deploy/Dockerfile.prebuilt", &prebuilt),
    ] {
        assert!(
            content.contains("USER 1000:1000"),
            "{name} must run as non-root UID/GID 1000:1000"
        );
        assert!(
            content.contains("ca-certificates"),
            "{name} must install ca-certificates"
        );
        assert!(
            content.contains("apt-get upgrade -y"),
            "{name} must apply OS security updates during image build"
        );
        assert!(content.contains("tzdata"), "{name} must install tzdata");
        assert!(
            content.contains("_RJEM_MALLOC_CONF=dirty_decay_ms:5000,muzzy_decay_ms:5000"),
            "{name} must configure jemalloc decay settings"
        );
        assert!(
            content.contains("CMD [\"/app/apicloud\", \"healthcheck\"]"),
            "{name} must declare builtin HEALTHCHECK"
        );
    }

    // deploy/Dockerfile must not invoke unbundled corepack (removed in Node 25+)
    assert!(
        !dockerfile.contains("corepack enable"),
        "deploy/Dockerfile must not depend on removed Node 25+ bundled corepack"
    );
    assert!(dockerfile.contains("FROM node:26-alpine"));
    assert!(dockerfile.contains("Node 26 + pnpm + Vite 8"));
    assert!(dockerfile.contains("pnpm@10"));
    assert!(dockerfile.contains("pnpm install --frozen-lockfile"));
    assert!(dockerfile.contains("pnpm run typecheck && pnpm run build"));
    assert!(dockerfile.contains("gzip -k -9"));
    assert!(dockerfile.contains("brotli -k -9"));

    let prod_compose = std::fs::read_to_string(root.join("deploy/docker-compose.yml"))
        .expect("read deploy/docker-compose.yml");
    let test_compose = std::fs::read_to_string(root.join("deploy/docker-compose.test.yml"))
        .expect("read deploy/docker-compose.test.yml");
    assert!(
        prod_compose.contains("cap_drop:") && prod_compose.contains("- ALL"),
        "deploy/docker-compose.yml must drop all Linux capabilities on apicloud"
    );
    assert!(
        prod_compose.contains("no-new-privileges:true"),
        "deploy/docker-compose.yml must enforce no-new-privileges"
    );
    assert!(
        test_compose.contains("PUBLIC_BASE_URL:") && test_compose.contains("CORS_ALLOWED_ORIGINS:"),
        "deploy/docker-compose.test.yml must pass through PUBLIC_BASE_URL and CORS_ALLOWED_ORIGINS"
    );

    // All third-party GitHub Actions across every workflow must be pinned to 40-char commit SHAs,
    // and no workflow may silence `pnpm audit` failures with `|| true`.
    let workflows = [
        (".github/workflows/ci.yml", &ci_yml),
        (".github/workflows/docker-publish.yml", &docker_pub_yml),
        (".github/workflows/security.yml", &security_yml),
        (".github/workflows/_backend-verify.yml", &backend_reusable_yml),
        (".github/workflows/_frontend-verify.yml", &frontend_reusable_yml),
    ];
    for (name, content) in workflows {
        for (line_idx, line) in content.lines().enumerate() {
            let trimmed = line.trim();
            if trimmed.contains("pnpm audit") || trimmed.contains("cargo audit") {
                assert!(
                    !trimmed.contains("|| true") && !trimmed.contains("|| :"),
                    "{name}:{} must not silence audit failures: {trimmed}",
                    line_idx + 1
                );
            }
            if let Some(rest) = trimmed
                .strip_prefix("uses:")
                .or_else(|| trimmed.strip_prefix("- uses:"))
            {
                let target = rest.split('#').next().unwrap_or("").trim();
                if target.starts_with("./.github/workflows/") {
                    continue;
                }
                let Some((_, rev)) = target.rsplit_once('@') else {
                    panic!("{name} action missing @rev pin: {target}");
                };
                assert!(
                    rev.len() == 40 && rev.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')),
                    "{name} third-party action must be pinned to a 40-char commit SHA: {target}"
                );
            }
        }
    }

    // Reusable verification workflows stay DRY and aligned with deploy/Dockerfile (Node 26, backend -> target)
    assert!(ci_yml.contains("name: CI Gate"));
    assert!(ci_yml.contains("uses: ./.github/workflows/_backend-verify.yml"));
    assert!(ci_yml.contains("uses: ./.github/workflows/_frontend-verify.yml"));
    assert!(ci_yml.contains("shellcheck -S warning"));
    assert!(ci_yml.contains("actionlint"));
    assert!(ci_yml.contains("cargo audit"));
    assert!(ci_yml.contains("Full Source Dockerfile Smoke Test"));

    assert!(docker_pub_yml.contains("release-version-check"));
    assert!(docker_pub_yml.contains("uses: ./.github/workflows/_backend-verify.yml"));
    assert!(docker_pub_yml.contains("uses: ./.github/workflows/_frontend-verify.yml"));
    assert!(docker_pub_yml.contains("name: frontend-dist"));
    assert!(docker_pub_yml.contains("path: frontend/dist"));
    assert!(docker_pub_yml.contains("file: deploy/Dockerfile.prebuilt"));
    assert!(docker_pub_yml.contains("strip prebuilt/apicloud"));
    assert!(docker_pub_yml.contains("Smoke-test release container image before push"));
    assert!(docker_pub_yml.contains("aquasecurity/trivy-action@"));
    assert!(docker_pub_yml.contains("workspaces: backend -> target"));

    assert!(backend_reusable_yml.contains("workspaces: backend -> target"));
    assert!(backend_reusable_yml.contains("Smoke-test deploy/Dockerfile.prebuilt runtime image"));

    assert!(frontend_reusable_yml.contains("node-version: 26"));
    assert!(frontend_reusable_yml.contains("pnpm audit --prod --audit-level=high"));
    assert!(frontend_reusable_yml.contains("pnpm run test:coverage"));
    assert!(frontend_reusable_yml.contains("name: frontend-dist"));
    assert!(frontend_reusable_yml.contains("path: frontend/dist"));
    assert!(frontend_reusable_yml.contains("Smoke-test deploy/Dockerfile frontend-builder stage"));

    assert!(security_yml.contains("cron:"));
    assert!(security_yml.contains("cargo audit"));
    assert!(security_yml.contains("pnpm audit --prod --audit-level=high"));
    assert!(security_yml.contains("aquasecurity/trivy-action@"));
    assert!(security_yml.contains("./scripts/coverage-report.sh"));

    // Guard for `backend/.cargo/audit.toml` RUSTSEC-2026-0459 exemption:
    // `sqlx` must stay strictly PostgreSQL-only so `sqlx-sqlite` / `libsqlite3-sys` is never compiled.
    let backend_cargo_toml =
        std::fs::read_to_string(root.join("backend/Cargo.toml")).expect("read backend/Cargo.toml");
    let sqlx_line = backend_cargo_toml
        .lines()
        .find(|line| line.trim_start().starts_with("sqlx ="))
        .expect("sqlx dependency declaration in backend/Cargo.toml");
    assert!(
        sqlx_line.contains("default-features = false") && sqlx_line.contains("\"postgres\""),
        "sqlx must disable default features and enable postgres: {sqlx_line}"
    );
    assert!(
        !sqlx_line.contains("\"sqlite\"") && !sqlx_line.contains("\"mysql\""),
        "sqlx must not enable sqlite or mysql features: {sqlx_line}"
    );
}

fn collect_rs_files(dir: &std::path::Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_rs_files(&path, out);
        } else if path.extension().and_then(|e| e.to_str()) == Some("rs") {
            out.push(path);
        }
    }
}

#[derive(Default)]
struct RustBraceLexerState {
    in_string: bool,
    raw_string_hashes: Option<usize>,
    block_comment_depth: usize,
}

/// Count `{` and `}` outside Rust line/block comments, string literals (including raw strings),
/// and char/byte literals (CR Nit-3). Returns `(opens, closes, ends_with_semicolon_outside_literals)`.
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

        // Line comment
        if i + 1 < len && bytes[i] == b'/' && bytes[i + 1] == b'/' {
            break;
        }
        // Block comment start
        if i + 1 < len && bytes[i] == b'/' && bytes[i + 1] == b'*' {
            st.block_comment_depth = 1;
            i += 2;
            continue;
        }

        // Raw string start: `r"..."`, `r#"..."#`, `br#"..."#`, `cr#"..."#`
        let raw_start = if bytes[i] == b'r' {
            Some(i + 1)
        } else if (bytes[i] == b'b' || bytes[i] == b'c') && i + 1 < len && bytes[i + 1] == b'r' {
            Some(i + 2)
        } else {
            None
        };
        if let Some(mut j) = raw_start {
            // Ensure `r`/`br`/`cr` is not the tail of an identifier (e.g. `for`, `str`).
            let prev_is_ident = i > 0
                && (bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_');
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

        // Regular string start: `"..."`, `b"..."`, `c"..."`
        if bytes[i] == b'"' {
            st.in_string = true;
            last_code_byte = Some(b'"');
            i += 1;
            continue;
        }

        // Char or byte literal (`'{'`, `'\''`, `'\u{7b}'`, `b'{'`) — distinguish from lifetimes `'a`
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
                let mut chars = rest.chars();
                if let Some(ch) = chars.next() {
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

fn scan_non_test_rust_source_for_forbidden_token(content: &str, token: &str) -> Vec<usize> {
    let mut hits = Vec::new();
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
            continue;
        }

        if pending_cfg_test {
            if opens > 0 {
                in_cfg_test = true;
                pending_cfg_test = false;
                brace_depth = opens - closes;
                if brace_depth <= 0 {
                    in_cfg_test = false;
                    brace_depth = 0;
                }
                continue;
            } else if ends_semi {
                pending_cfg_test = false;
                continue;
            }
            continue;
        }

        if in_cfg_test {
            brace_depth += opens - closes;
            if brace_depth <= 0 {
                in_cfg_test = false;
                brace_depth = 0;
            }
            continue;
        }

        if line.contains(token) {
            hits.push(idx + 1);
        }
    }
    hits
}

#[test]
fn test_static_scanner_ignores_braces_in_literals_and_comments() {
    let sample = r###"
pub fn prod_ok() -> &'static str { "safe" }

#[cfg(test)]
mod tests {
    #[test]
    fn tricky_literals() {
        let _a = "}}}}";
        let _b = r#"}}} {"#;
        let _c = '}';
        let _d = b'}';
        let _e = '\'';
        /* }}}} */
        // }}}}
        let _allowed_in_test = "APICLOUD_ALLOW_PRIVATE_UPSTREAM";
    }
}

pub fn prod_bad() -> &'static str {
    "APICLOUD_ALLOW_PRIVATE_UPSTREAM"
}
"###;
    let hits =
        scan_non_test_rust_source_for_forbidden_token(sample, "APICLOUD_ALLOW_PRIVATE_UPSTREAM");
    assert_eq!(
        hits,
        vec![20],
        "scanner must skip braces inside literals/comments in #[cfg(test)] and still catch prod line 20"
    );
}

#[test]
fn test_no_private_upstream_env_bypass_in_production_source() {
    let crates_dir = repo_root().join("backend/crates");
    let mut rs_files = Vec::new();
    for entry in std::fs::read_dir(&crates_dir).expect("read backend/crates").flatten() {
        let src_dir = entry.path().join("src");
        if src_dir.is_dir() {
            collect_rs_files(&src_dir, &mut rs_files);
        }
    }
    assert!(
        !rs_files.is_empty(),
        "expected Rust source files under backend/crates/*/src"
    );

    for file in rs_files {
        let rel = file
            .strip_prefix(repo_root())
            .unwrap_or(&file)
            .to_string_lossy()
            .replace('\\', "/");
        // Skip dedicated test-only modules/directories under src/tests/
        if rel.contains("/src/tests/") || rel.ends_with("/tests.rs") {
            continue;
        }
        let content = std::fs::read_to_string(&file).expect("read rust source file");
        for forbidden in [
            "APICLOUD_ALLOW_PRIVATE_UPSTREAM",
            "allow_private_upstream_for_tests",
        ] {
            let hits = scan_non_test_rust_source_for_forbidden_token(&content, forbidden);
            assert!(
                hits.is_empty(),
                "BE-04 violation: forbidden token '{forbidden}' found in non-test production source {rel} at lines {hits:?}"
            );
        }
    }
}
