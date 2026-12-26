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
    assert!(dockerfile.contains("pnpm@10"));
    assert!(dockerfile.contains("pnpm install --frozen-lockfile"));
    assert!(dockerfile.contains("pnpm run typecheck && pnpm run build"));
    assert!(dockerfile.contains("gzip -k -9"));
    assert!(dockerfile.contains("brotli -k -9"));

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
