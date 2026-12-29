#![cfg(unix)]

use serde_json::{Value, json};
use std::collections::HashMap;
use std::fs;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use uuid::Uuid;

const SCRIPT_ASSET_PATH: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/assets/codex-apicloud-setup.sh"
);

struct TestTempDir {
    path: PathBuf,
}

impl TestTempDir {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "apicloud_setup_{}_{}_{}",
            tag,
            std::process::id(),
            Uuid::new_v4().simple()
        ));
        fs::create_dir_all(&dir).expect("create isolated temp dir");
        Self { path: dir }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

fn restore_writable_recursive(dir: &Path) {
    if let Ok(meta) = fs::symlink_metadata(dir) {
        if meta.file_type().is_symlink() {
            return;
        }
        if meta.is_dir() {
            let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700));
            if let Ok(entries) = fs::read_dir(dir) {
                for entry in entries.flatten() {
                    restore_writable_recursive(&entry.path());
                }
            }
        } else {
            let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o600));
        }
    }
}

impl Drop for TestTempDir {
    fn drop(&mut self) {
        restore_writable_recursive(&self.path);
        let _ = fs::remove_dir_all(&self.path);
    }
}

#[derive(Debug, Clone)]
struct RecordedHttpRequest {
    request_line: String,
    headers: HashMap<String, String>,
}

struct MockHttpServer {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    recorded: Arc<std::sync::Mutex<Vec<RecordedHttpRequest>>>,
    handle: Option<JoinHandle<()>>,
}

impl MockHttpServer {
    fn start(status_line: &str, content_type: &str, body: &str) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock http server");
        listener
            .set_nonblocking(true)
            .expect("set mock listener nonblocking");
        let addr = listener.local_addr().expect("mock local_addr");
        let stop = Arc::new(AtomicBool::new(false));
        let stop_clone = Arc::clone(&stop);
        let recorded = Arc::new(std::sync::Mutex::new(Vec::new()));
        let recorded_clone = Arc::clone(&recorded);
        let response = format!(
            "HTTP/1.1 {status_line}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );

        let handle = thread::spawn(move || {
            while !stop_clone.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let req = read_http_request(&mut stream);
                        if let Some(parsed) = req
                            && let Ok(mut guard) = recorded_clone.lock()
                        {
                            guard.push(parsed);
                        }
                        let _ = stream.write_all(response.as_bytes());
                        let _ = stream.flush();
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });

        Self {
            addr,
            stop,
            recorded,
            handle: Some(handle),
        }
    }

    fn origin(&self) -> String {
        format!("http://{}", self.addr)
    }

    fn base_url(&self) -> String {
        format!("http://{}/v1", self.addr)
    }

    fn requests(&self) -> Vec<RecordedHttpRequest> {
        self.recorded.lock().expect("lock recorded").clone()
    }
}

impl Drop for MockHttpServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        let _ = TcpStream::connect(self.addr);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn read_http_request(stream: &mut TcpStream) -> Option<RecordedHttpRequest> {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
    let mut buf = Vec::new();
    let mut tmp = [0u8; 2048];
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        match stream.read(&mut tmp) {
            Ok(0) => break,
            Ok(n) => {
                buf.extend_from_slice(&tmp[..n]);
                if buf.windows(4).any(|w| w == b"\r\n\r\n") {
                    break;
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(5));
            }
            Err(_) => break,
        }
    }
    let text = String::from_utf8_lossy(&buf);
    let mut lines = text.split("\r\n");
    let request_line = lines.next()?.to_string();
    let mut headers = HashMap::new();
    for line in lines {
        if line.is_empty() {
            break;
        }
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }
    Some(RecordedHttpRequest {
        request_line,
        headers,
    })
}

fn materialize_script(dir: &Path, origin: &str, base_url: &str) -> PathBuf {
    let raw = fs::read_to_string(SCRIPT_ASSET_PATH).expect("read setup script asset");
    let rendered = raw
        .replace("__APICLOUD_ORIGIN__", origin)
        .replace("__APICLOUD_BASE_URL__", base_url);
    let script_path = dir.join("codex-apicloud-setup.sh");
    fs::write(&script_path, rendered).expect("write rendered script");
    fs::set_permissions(&script_path, fs::Permissions::from_mode(0o700))
        .expect("chmod rendered script");
    script_path
}

#[derive(Debug)]
struct PtyRunResult {
    exit_code: i32,
    output: String,
    echo_samples: Vec<bool>,
    echo_after_exit: bool,
}

const PYTHON_PTY_DRIVER: &str = r#"
import errno
import fcntl
import json
import os
import pty
import select
import signal
import sys
import termios
import time

spec = json.loads(sys.argv[1])
script_path = spec["script_path"]
steps = spec.get("steps", [])
env_overrides = spec.get("env", {})
unset_vars = set(spec.get("unset_env", []))
timeout_sec = float(spec.get("timeout_sec", 15.0))

master_fd, slave_fd = pty.openpty()

# Ensure canonical mode + ECHO enabled initially
attrs = termios.tcgetattr(slave_fd)
attrs[3] |= termios.ECHO
termios.tcsetattr(slave_fd, termios.TCSANOW, attrs)

child_env = dict(os.environ)
for k in unset_vars:
    child_env.pop(k, None)
for k, v in env_overrides.items():
    child_env[k] = v

pid = os.fork()
if pid == 0:
    try:
        os.close(master_fd)
        os.setsid()
        fcntl.ioctl(slave_fd, termios.TIOCSCTTY, 0)
        os.dup2(slave_fd, 0)
        os.dup2(slave_fd, 1)
        os.dup2(slave_fd, 2)
        if slave_fd > 2:
            os.close(slave_fd)
        os.execve("/bin/bash", ["/bin/bash", script_path], child_env)
    except Exception as exc:
        sys.stderr.write(f"exec error: {exc}\n")
        os._exit(127)

os.close(slave_fd)

buf = bytearray()
step_idx = 0
echo_samples = []
deadline = time.monotonic() + timeout_sec
exit_status = None

def read_available():
    while True:
        r, _, _ = select.select([master_fd], [], [], 0.02)
        if not r:
            break
        try:
            chunk = os.read(master_fd, 4096)
            if not chunk:
                break
            buf.extend(chunk)
        except OSError as e:
            if e.errno in (errno.EIO, errno.EAGAIN):
                break
            raise

while time.monotonic() < deadline:
    read_available()
    text = buf.decode("utf-8", errors="replace")

    if step_idx < len(steps):
        step = steps[step_idx]
        wait_for = step.get("wait", "")
        if not wait_for or wait_for in text:
            wait_echo_off = step.get("wait_echo_off", False)
            if wait_echo_off:
                # Wait briefly for stty -echo to take effect after prompt print
                echo_deadline = time.monotonic() + 2.0
                while time.monotonic() < echo_deadline:
                    cur_echo = bool(termios.tcgetattr(master_fd)[3] & termios.ECHO)
                    if not cur_echo:
                        break
                    time.sleep(0.01)
                echo_samples.append(bool(termios.tcgetattr(master_fd)[3] & termios.ECHO))
            elif step.get("sample_echo", False):
                echo_samples.append(bool(termios.tcgetattr(master_fd)[3] & termios.ECHO))

            sig_name = step.get("signal")
            if sig_name:
                sig = getattr(signal, sig_name)
                os.killpg(pid, sig)
            elif "send" in step:
                payload = step["send"].encode("utf-8")
                os.write(master_fd, payload)
            step_idx += 1
            continue

    wpid, status = os.waitpid(pid, os.WNOHANG)
    if wpid == pid:
        exit_status = status
        break
    time.sleep(0.01)

if exit_status is None:
    try:
        os.killpg(pid, signal.SIGKILL)
    except OSError:
        pass
    _, exit_status = os.waitpid(pid, 0)
    buf.extend(b"\n[PTY_DRIVER_TIMEOUT]\n")

read_available()
echo_after_exit = bool(termios.tcgetattr(master_fd)[3] & termios.ECHO)
os.close(master_fd)

if os.WIFEXITED(exit_status):
    code = os.WEXITSTATUS(exit_status)
elif os.WIFSIGNALED(exit_status):
    code = 128 + os.WTERMSIG(exit_status)
else:
    code = -1

print(json.dumps({
    "exit_code": code,
    "output": buf.decode("utf-8", errors="replace"),
    "echo_samples": echo_samples,
    "echo_after_exit": echo_after_exit,
}))
"#;

fn run_script_pty(
    script_path: &Path,
    env: &[(&str, &str)],
    unset_env: &[&str],
    steps: Vec<Value>,
) -> PtyRunResult {
    let mut env_map = serde_json::Map::new();
    // Ensure deterministic PATH with BSD awk & standard macOS/POSIX utilities
    env_map.insert(
        "PATH".to_string(),
        Value::String("/usr/bin:/bin:/usr/sbin:/sbin".to_string()),
    );
    env_map.insert("APICLOUD_NO_PROXY".to_string(), Value::String("1".to_string()));
    for (k, v) in env {
        env_map.insert((*k).to_string(), Value::String((*v).to_string()));
    }
    let spec = json!({
        "script_path": script_path.to_str().expect("utf8 script path"),
        "env": env_map,
        "unset_env": unset_env,
        "steps": steps,
        "timeout_sec": 15.0,
    });

    let output = Command::new("python3")
        .arg("-c")
        .arg(PYTHON_PTY_DRIVER)
        .arg(spec.to_string())
        .output()
        .expect("spawn python3 PTY driver");

    assert!(
        output.status.success(),
        "python3 PTY driver crashed: stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );
    let parsed: Value = serde_json::from_slice(&output.stdout).unwrap_or_else(|e| {
        panic!(
            "invalid JSON from PTY driver: {e}; stdout={}; stderr={}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )
    });

    let echo_samples = parsed["echo_samples"]
        .as_array()
        .unwrap_or(&Vec::new())
        .iter()
        .filter_map(Value::as_bool)
        .collect();

    PtyRunResult {
        exit_code: parsed["exit_code"].as_i64().unwrap_or(-1) as i32,
        output: parsed["output"].as_str().unwrap_or("").to_string(),
        echo_samples,
        echo_after_exit: parsed["echo_after_exit"].as_bool().unwrap_or(false),
    }
}

fn run_script_headless_pipe(
    script_path: &Path,
    env: &[(&str, &str)],
    unset_env: &[&str],
    stdin_data: &str,
) -> (i32, String, String) {
    // Run in a detached session via python3 os.setsid() so /dev/tty is genuinely unavailable
    let py = r#"
import json, os, subprocess, sys
spec = json.loads(sys.argv[1])
env = dict(os.environ)
for k in spec["unset"]:
    env.pop(k, None)
env["PATH"] = "/usr/bin:/bin:/usr/sbin:/sbin"
env["APICLOUD_NO_PROXY"] = "1"
env.update(spec["env"])
proc = subprocess.run(
    ["/bin/bash", spec["script"]],
    input=spec["stdin"].encode("utf-8"),
    stdout=subprocess.PIPE,
    stderr=subprocess.PIPE,
    env=env,
    start_new_session=True,
    timeout=15,
)
print(json.dumps({
    "code": proc.returncode,
    "stdout": proc.stdout.decode("utf-8", errors="replace"),
    "stderr": proc.stderr.decode("utf-8", errors="replace"),
}))
"#;
    let mut env_map = serde_json::Map::new();
    for (k, v) in env {
        env_map.insert((*k).to_string(), Value::String((*v).to_string()));
    }
    let spec = json!({
        "script": script_path.to_str().expect("utf8 script"),
        "env": env_map,
        "unset": unset_env,
        "stdin": stdin_data,
    });
    let out = Command::new("python3")
        .arg("-c")
        .arg(py)
        .arg(spec.to_string())
        .stdin(Stdio::null())
        .output()
        .expect("spawn headless pipe runner");
    assert!(
        out.status.success(),
        "headless runner failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let parsed: Value = serde_json::from_slice(&out.stdout).expect("parse headless json");
    (
        parsed["code"].as_i64().unwrap_or(-1) as i32,
        parsed["stdout"].as_str().unwrap_or("").to_string(),
        parsed["stderr"].as_str().unwrap_or("").to_string(),
    )
}

fn start_ok_mock_server() -> MockHttpServer {
    MockHttpServer::start(
        "200 OK",
        "application/json",
        r#"{"object":"list","data":[{"id":"gpt-6.3-astra"}]}"#,
    )
}

/// Validates TOML structural integrity: balanced quotes, multiline strings, brackets, braces,
/// no UTF-8 BOM anywhere in the output, and no duplicate `[model_providers.OpenAI]` headers.
fn assert_valid_toml_structure(content: &str) {
    assert!(
        !content.as_bytes().starts_with(&[0xEF, 0xBB, 0xBF]),
        "generated TOML must not contain UTF-8 BOM"
    );
    assert!(
        !content.contains('\u{feff}'),
        "generated TOML must not contain embedded BOM"
    );

    let mut in_dq = false;
    let mut in_sq = false;
    let mut bracket_depth: i32 = 0;
    let mut brace_depth: i32 = 0;
    let mut openai_header_count = 0usize;

    for (line_no, raw_line) in content.lines().enumerate() {
        let line = raw_line.trim_end_matches('\r');
        if !in_dq
            && !in_sq
            && bracket_depth == 0
            && brace_depth == 0
            && line.trim() == "[model_providers.OpenAI]"
        {
            openai_header_count += 1;
        }
        let bytes = line.as_bytes();
        let mut i = 0;
        let mut in_dq1 = false;
        let mut in_sq1 = false;
        let mut esc = false;
        while i < bytes.len() {
            let b = bytes[i];
            let tri = bytes.get(i..i + 3);
            if in_dq {
                if esc {
                    esc = false;
                    i += 1;
                    continue;
                }
                if b == b'\\' {
                    esc = true;
                    i += 1;
                    continue;
                }
                if tri == Some(b"\"\"\"") {
                    let mut run = 0;
                    while i + run < bytes.len() && bytes[i + run] == b'"' {
                        run += 1;
                    }
                    in_dq = false;
                    i += run.min(5);
                    continue;
                }
                i += 1;
                continue;
            }
            if in_sq {
                if tri == Some(b"'''") {
                    let mut run = 0;
                    while i + run < bytes.len() && bytes[i + run] == b'\'' {
                        run += 1;
                    }
                    in_sq = false;
                    i += run.min(5);
                    continue;
                }
                i += 1;
                continue;
            }
            if in_dq1 {
                if esc {
                    esc = false;
                    i += 1;
                    continue;
                }
                if b == b'\\' {
                    esc = true;
                    i += 1;
                    continue;
                }
                if b == b'"' {
                    in_dq1 = false;
                }
                i += 1;
                continue;
            }
            if in_sq1 {
                if b == b'\'' {
                    in_sq1 = false;
                }
                i += 1;
                continue;
            }
            if b == b'#' {
                break;
            }
            if tri == Some(b"\"\"\"") {
                in_dq = true;
                i += 3;
                continue;
            }
            if tri == Some(b"'''") {
                in_sq = true;
                i += 3;
                continue;
            }
            if b == b'"' {
                in_dq1 = true;
                i += 1;
                continue;
            }
            if b == b'\'' {
                in_sq1 = true;
                i += 1;
                continue;
            }
            match b {
                b'[' => bracket_depth += 1,
                b']' => {
                    bracket_depth -= 1;
                    assert!(
                        bracket_depth >= 0,
                        "unmatched ']' at line {} in:\n{content}",
                        line_no + 1
                    );
                }
                b'{' => brace_depth += 1,
                b'}' => {
                    brace_depth -= 1;
                    assert!(
                        brace_depth >= 0,
                        "unmatched '}}' at line {} in:\n{content}",
                        line_no + 1
                    );
                }
                _ => {}
            }
            i += 1;
        }
        assert!(
            !in_dq1 && !in_sq1,
            "unclosed single-line quote at line {} in:\n{content}",
            line_no + 1
        );
    }

    assert!(!in_dq, "unclosed multiline basic string in:\n{content}");
    assert!(!in_sq, "unclosed multiline literal string in:\n{content}");
    assert_eq!(bracket_depth, 0, "unclosed '[' in:\n{content}");
    assert_eq!(brace_depth, 0, "unclosed '{{' in:\n{content}");
    assert!(
        openai_header_count <= 1,
        "duplicate [model_providers.OpenAI] sections ({openai_header_count}) in:\n{content}"
    );
}

#[test]
fn test_bash_syntax_and_portability_invariants() {
    let syntax = Command::new("/bin/bash")
        .arg("-n")
        .arg(SCRIPT_ASSET_PATH)
        .output()
        .expect("run /bin/bash -n");
    assert!(
        syntax.status.success(),
        "/bin/bash -n failed: {}",
        String::from_utf8_lossy(&syntax.stderr)
    );

    let content = fs::read_to_string(SCRIPT_ASSET_PATH).expect("read setup script");
    assert!(content.starts_with("#!/usr/bin/env bash\n"));
    assert!(content.contains("umask 077"));
    // Verify no non-portable `read -rs` command invocation exists (comments explaining avoidance are fine)
    for (idx, line) in content.lines().enumerate() {
        let trimmed = line.trim_start();
        if trimmed.starts_with('#') {
            continue;
        }
        assert!(
            !trimmed.contains("read -rs") && !trimmed.contains("read -sr"),
            "non-portable bash read -rs found on line {}: {trimmed}",
            idx + 1
        );
    }
}

#[test]
fn test_missing_or_invalid_home_fails_closed() {
    let tmp = TestTempDir::new("bad_home");
    let server = start_ok_mock_server();
    let script = materialize_script(tmp.path(), &server.origin(), &server.base_url());

    // 1. unset HOME and CODEX_HOME (R2-154)
    let (code, _out, err) =
        run_script_headless_pipe(&script, &[], &["HOME", "CODEX_HOME"], "1\nsk-test\n");
    assert_ne!(code, 0, "unset HOME must exit non-zero");
    assert!(
        err.contains("HOME") || err.contains("CODEX_HOME"),
        "expected HOME diagnostic, got stderr={err}"
    );

    // 2. empty HOME
    let (code, _out, err) =
        run_script_headless_pipe(&script, &[("HOME", "")], &["CODEX_HOME"], "1\nsk-test\n");
    assert_ne!(code, 0, "empty HOME must exit non-zero");
    assert!(err.contains("HOME"), "expected HOME error, got {err}");

    // 3. nonexistent HOME directory
    let ghost = tmp.path().join("does-not-exist");
    let (code, _out, err) = run_script_headless_pipe(
        &script,
        &[("HOME", ghost.to_str().unwrap())],
        &["CODEX_HOME"],
        "1\nsk-test\n",
    );
    assert_ne!(code, 0, "nonexistent HOME must exit non-zero");
    assert!(err.contains("HOME"), "expected HOME error, got {err}");
}

#[test]
fn test_fresh_install_umask_077_permissions_and_clean_temps() {
    let tmp = TestTempDir::new("fresh");
    let home = tmp.path().join("home");
    fs::create_dir_all(&home).unwrap();
    let server = start_ok_mock_server();
    let script = materialize_script(tmp.path(), &server.origin(), &server.base_url());

    let res = run_script_pty(
        &script,
        &[("HOME", home.to_str().unwrap())],
        &["CODEX_HOME", "APICLOUD_API_KEY"],
        vec![
            json!({"wait": "请选择菜单项", "send": "1\n"}),
            json!({"wait": "API Key", "wait_echo_off": true, "send": "sk-fresh-key-001\n"}),
        ],
    );
    assert_eq!(res.exit_code, 0, "fresh install failed:\n{}", res.output);
    assert_eq!(res.echo_samples, vec![false], "ECHO must be disabled during secret input");
    assert!(res.echo_after_exit, "ECHO must be restored after exit");
    assert!(
        !res.output.contains("sk-fresh-key-001"),
        "plaintext API key must never echo to terminal output"
    );
    assert!(
        res.output.contains("连通性校验通过 (HTTP 200 JSON)"),
        "expected HTTP 200 JSON probe ok, got:\n{}",
        res.output
    );

    let codex_dir = home.join(".codex");
    let cfg_path = codex_dir.join("config.toml");
    assert!(cfg_path.is_file());

    // Strict owner-only permissions (R2-083, R2-249)
    let dir_mode = fs::metadata(&codex_dir).unwrap().permissions().mode() & 0o777;
    let file_mode = fs::metadata(&cfg_path).unwrap().permissions().mode() & 0o777;
    assert_eq!(dir_mode, 0o700, ".codex dir must be 0700, got {:o}", dir_mode);
    assert_eq!(file_mode, 0o600, "config.toml must be 0600, got {:o}", file_mode);

    let cfg = fs::read_to_string(&cfg_path).unwrap();
    assert_valid_toml_structure(&cfg);
    assert!(cfg.contains(&format!("# Managed by APICloud ({})", server.origin())));
    assert!(cfg.contains("model_provider = \"OpenAI\""));
    assert!(cfg.contains("model = \"gpt-6.3-astra\""));
    assert!(cfg.contains("model_reasoning_effort = \"high\""));
    assert!(cfg.contains("[model_providers.OpenAI]"));
    assert!(cfg.contains(&format!("base_url = \"{}\"", server.base_url())));
    assert!(cfg.contains("experimental_bearer_token = \"sk-fresh-key-001\""));
    assert!(cfg.contains(&format!(
        "model_catalog_url = \"{}/backend-api/codex/models\"",
        server.origin()
    )));
    assert!(cfg.contains("requires_openai_auth = false"));
    assert!(cfg.contains("wire_api = \"responses\""));

    // No leftover temp files in .codex
    let leftovers: Vec<_> = fs::read_dir(&codex_dir)
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with(".config.toml."))
        .collect();
    assert!(leftovers.is_empty(), "leftover temp files: {:?}", leftovers);
}

#[test]
fn test_menu_whitespace_cr_retry_quit_and_all_models() {
    let tmp = TestTempDir::new("menu");
    let home = tmp.path().join("home");
    fs::create_dir_all(&home).unwrap();
    let server = start_ok_mock_server();
    let script = materialize_script(tmp.path(), &server.origin(), &server.base_url());

    // Quit cleanly without creating ~/.codex/config.toml
    let res_quit = run_script_pty(
        &script,
        &[("HOME", home.to_str().unwrap())],
        &["CODEX_HOME", "APICLOUD_API_KEY"],
        vec![json!({"wait": "请选择菜单项", "send": "  q \r\n"})],
    );
    assert_eq!(res_quit.exit_code, 0, "quit failed:\n{}", res_quit.output);
    assert!(!home.join(".codex/config.toml").exists());

    // Invalid option loops & retries, then accepts padded choice with CR (R2-116)
    let res_retry = run_script_pty(
        &script,
        &[
            ("HOME", home.to_str().unwrap()),
            ("APICLOUD_API_KEY", "sk-menu-retry-01"),
        ],
        &["CODEX_HOME"],
        vec![
            json!({"wait": "请选择菜单项", "send": "99\n"}),
            json!({"wait": "无效选项: 99", "send": "  7 \r\n"}),
        ],
    );
    assert_eq!(res_retry.exit_code, 0, "menu retry failed:\n{}", res_retry.output);
    let cfg = fs::read_to_string(home.join(".codex/config.toml")).unwrap();
    assert!(cfg.contains("model = \"gpt-5.3-codex-spark\""));

    // Verify default enter picks option 1 and options 2..6 map to expected models
    let cases = [
        ("", "gpt-6.3-astra"),
        ("2", "gpt-6.2-astra"),
        ("3", "gpt-6.2-sol"),
        ("4", "gpt-6.1-sol"),
        ("5", "gpt-6-luna"),
        ("6", "gpt-5.4"),
    ];
    for (choice, expected_model) in cases {
        let (code, _stdout, stderr) = run_script_headless_pipe(
            &script,
            &[
                ("HOME", home.to_str().unwrap()),
                ("APICLOUD_API_KEY", "sk-menu-model-check"),
            ],
            &["CODEX_HOME"],
            &format!("{choice}\n"),
        );
        assert_eq!(code, 0, "choice '{choice}' failed: stderr={stderr}");
        let body = fs::read_to_string(home.join(".codex/config.toml")).unwrap();
        assert!(
            body.contains(&format!("model = \"{expected_model}\"")),
            "choice '{choice}' expected {expected_model}, got:\n{body}"
        );
    }
}

#[test]
fn test_codex_home_override_spaces_backup_rotation_and_backslash_paths() {
    let tmp = TestTempDir::new("paths");
    let home = tmp.path().join("home");
    let spaced_codex_home = tmp.path().join("dir with spaces").join("my codex");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&spaced_codex_home).unwrap();
    let server = start_ok_mock_server();
    let script = materialize_script(tmp.path(), &server.origin(), &server.base_url());

    // Pre-populate user config in spaced CODEX_HOME
    fs::write(
        spaced_codex_home.join("config.toml"),
        "# keep comment\n[mcp_servers.demo]\ncommand = \"npx\"\n",
    )
    .unwrap();

    // Run 7 times to verify backup rotation caps timestamped backups at 5 in paths with spaces (R2-086, R2-116)
    for idx in 1..=7 {
        let (code, _out, err) = run_script_headless_pipe(
            &script,
            &[
                ("HOME", home.to_str().unwrap()),
                ("CODEX_HOME", spaced_codex_home.to_str().unwrap()),
                ("APICLOUD_API_KEY", &format!("sk-spaced-key-{idx}")),
            ],
            &[],
            "1\n",
        );
        assert_eq!(code, 0, "run {idx} failed: stderr={err}");
    }

    assert!(
        !home.join(".codex/config.toml").exists(),
        "CODEX_HOME must override default ~/.codex"
    );
    let cfg = fs::read_to_string(spaced_codex_home.join("config.toml")).unwrap();
    assert!(cfg.contains("# keep comment"));
    assert!(cfg.contains("[mcp_servers.demo]"));
    assert!(cfg.contains("experimental_bearer_token = \"sk-spaced-key-7\""));

    let mut ts_backups = Vec::new();
    let mut has_first_bak = false;
    for entry in fs::read_dir(&spaced_codex_home).unwrap().flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name == "config.toml.apicloud.bak" {
            has_first_bak = true;
            let mode = entry.metadata().unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "first backup must be 0600");
        } else if name.starts_with("config.toml.apicloud.") {
            let mode = entry.metadata().unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "timestamped backup must be 0600");
            ts_backups.push(name);
        }
    }
    assert!(has_first_bak, "initial .apicloud.bak must exist");
    assert_eq!(
        ts_backups.len(),
        5,
        "timestamped backups must rotate and retain exactly 5 newest copies even with spaces in path, got {} ({:?})",
        ts_backups.len(),
        ts_backups
    );

    // Backslash escape path regression (R2-082): path contains literal `\t` and `\n`
    let backslash_dir = tmp.path().join(r"home\tdir\nval");
    fs::create_dir_all(&backslash_dir).unwrap();
    fs::write(
        backslash_dir.join("config.toml"),
        "user_flag = true\n\n[mcp_servers.keep_me]\ncommand = \"node\"\n",
    )
    .unwrap();
    let (code, _out, err) = run_script_headless_pipe(
        &script,
        &[
            ("HOME", home.to_str().unwrap()),
            ("CODEX_HOME", backslash_dir.to_str().unwrap()),
            ("APICLOUD_API_KEY", "sk-backslash-safe"),
        ],
        &[],
        "1\n",
    );
    assert_eq!(code, 0, "backslash CODEX_HOME failed: stderr={err}");
    let bs_cfg = fs::read_to_string(backslash_dir.join("config.toml")).unwrap();
    assert_valid_toml_structure(&bs_cfg);
    assert!(bs_cfg.contains("user_flag = true"));
    assert!(bs_cfg.contains("[mcp_servers.keep_me]"));
    assert!(bs_cfg.contains("experimental_bearer_token = \"sk-backslash-safe\""));
}

#[test]
fn test_lossless_merge_complex_toml_and_r2_080_r2_154_regressions() {
    let tmp = TestTempDir::new("complex_toml");
    let codex_dir = tmp.path().join("codex");
    fs::create_dir_all(&codex_dir).unwrap();
    let server = start_ok_mock_server();
    let script = materialize_script(tmp.path(), &server.origin(), &server.base_url());

    let complex_input = r#"# User top-level comment must survive
# Managed by APICloud (https://old.example.com)
"model_provider" = "OpenAI"
model = """
old-multiline-model
still-old-model
"""
model_reasoning_effort = "low"
model_providers.OpenAI.legacy_dotted = "should-be-removed"

user_multiline_dq = """
fake header inside multiline basic string:
[model_providers.OpenAI]
experimental_bearer_token = "sk-decoy-in-dq"
model = "decoy"
"""

user_multiline_sq = '''
[fake_section_in_sq]
quoted = "keeps 'quotes' and [brackets]"
'''

trusted_paths = [
  "/Users/dev/project",
  ["nested", "[not_a_table]"],
]

inline_cfg = { retries = 3, marker = "[still_top_level]" }

[model_providers.OpenAI]
base_url = "https://old.example.com/v1"
experimental_bearer_token = "sk-old-leaked-secret"
# Nested 2D array inside OpenAI section (R2-080)
custom_headers = [
  ["X-Old-Header", "1"],
  ["X-Second", "2"],
]

[model_providers.OpenAI.headers]
X-Sub-Table = "remove-me"

[[model_providers.OpenAI.legacy_arr]]
name = "remove-array-table"

[mcp_servers.github]
command = "npx"
args = ["-y", "@modelcontextprotocol/server-github"]

[profiles.work]
model = "custom-profile-model"
approval_policy = "on-request"

[projects."/Users/dev/app/[slug]/src"]
trust_level = "trusted"

[projects.'/tmp/a.b/[id]']
trust_level = "untrusted"

[[history.entries]]
id = "hist-1"
note = "keep array of tables"
"#;

    fs::write(codex_dir.join("config.toml"), complex_input).unwrap();

    let (code, _out, err) = run_script_headless_pipe(
        &script,
        &[
            ("HOME", tmp.path().to_str().unwrap()),
            ("CODEX_HOME", codex_dir.to_str().unwrap()),
            ("APICLOUD_API_KEY", "sk-new-clean-999"),
        ],
        &[],
        "1\n",
    );
    assert_eq!(code, 0, "complex merge failed: stderr={err}");

    let out = fs::read_to_string(codex_dir.join("config.toml")).unwrap();
    assert_valid_toml_structure(&out);

    // Old managed values, dotted keys, nested 2D array secrets, subtables & array tables must be gone
    for forbidden in [
        "sk-old-leaked-secret",
        "old-multiline-model",
        "still-old-model",
        "legacy_dotted",
        "X-Old-Header",
        "[model_providers.OpenAI.headers]",
        "remove-me",
        "[[model_providers.OpenAI.legacy_arr]]",
        "remove-array-table",
        "https://old.example.com",
    ] {
        assert!(
            !out.contains(forbidden),
            "forbidden old managed artifact '{forbidden}' survived in:\n{out}"
        );
    }

    // All user content must be losslessly preserved
    for preserved in [
        "# User top-level comment must survive",
        "user_multiline_dq = \"\"\"",
        "experimental_bearer_token = \"sk-decoy-in-dq\"",
        "user_multiline_sq = '''",
        "[fake_section_in_sq]",
        "trusted_paths = [",
        "[\"nested\", \"[not_a_table]\"],",
        "inline_cfg = { retries = 3, marker = \"[still_top_level]\" }",
        "[mcp_servers.github]",
        "[profiles.work]",
        "model = \"custom-profile-model\"",
        "[projects.\"/Users/dev/app/[slug]/src\"]",
        "[projects.'/tmp/a.b/[id]']",
        "[[history.entries]]",
        "note = \"keep array of tables\"",
        "experimental_bearer_token = \"sk-new-clean-999\"",
    ] {
        assert!(
            out.contains(preserved),
            "expected user fragment '{preserved}' missing from:\n{out}"
        );
    }
}

#[test]
fn test_utf8_bom_install_and_option_8_uninstall_regression() {
    let tmp = TestTempDir::new("bom");
    let codex_dir = tmp.path().join("codex");
    fs::create_dir_all(&codex_dir).unwrap();
    let server = start_ok_mock_server();
    let script = materialize_script(tmp.path(), &server.origin(), &server.base_url());

    // Case A: UTF-8 BOM right before [model_providers.OpenAI] (R2-081)
    let mut bom_cfg = vec![0xEF, 0xBB, 0xBF];
    bom_cfg.extend_from_slice(
        b"[model_providers.OpenAI]\nexperimental_bearer_token = \"sk-bom-old\"\n\n[mcp_servers.keep]\ncommand = \"echo\"\n",
    );
    fs::write(codex_dir.join("config.toml"), &bom_cfg).unwrap();

    // Option 1 must strip BOM and replace OpenAI section cleanly
    let (code, _out, err) = run_script_headless_pipe(
        &script,
        &[
            ("HOME", tmp.path().to_str().unwrap()),
            ("CODEX_HOME", codex_dir.to_str().unwrap()),
            ("APICLOUD_API_KEY", "sk-bom-new"),
        ],
        &[],
        "1\n",
    );
    assert_eq!(code, 0, "BOM install failed: stderr={err}");
    let after_install = fs::read_to_string(codex_dir.join("config.toml")).unwrap();
    assert_valid_toml_structure(&after_install);
    assert!(!after_install.contains("sk-bom-old"));
    assert!(after_install.contains("sk-bom-new"));
    assert!(after_install.contains("[mcp_servers.keep]"));

    // Rewrite BOM file directly and test option 8 directly against BOM header (R2-081)
    fs::write(codex_dir.join("config.toml"), &bom_cfg).unwrap();
    let (code, _out, err) = run_script_headless_pipe(
        &script,
        &[
            ("HOME", tmp.path().to_str().unwrap()),
            ("CODEX_HOME", codex_dir.to_str().unwrap()),
        ],
        &[],
        "8\n",
    );
    assert_eq!(code, 0, "BOM uninstall failed: stderr={err}");
    let after_uninstall = fs::read_to_string(codex_dir.join("config.toml")).unwrap();
    assert_valid_toml_structure(&after_uninstall);
    assert!(!after_uninstall.contains("sk-bom-old"));
    assert!(!after_uninstall.contains("[model_providers.OpenAI]"));
    assert!(after_uninstall.contains("[mcp_servers.keep]"));
}

#[test]
fn test_idempotent_repeated_runs_and_no_blank_line_growth() {
    let tmp = TestTempDir::new("idempotent");
    let codex_dir = tmp.path().join("codex");
    fs::create_dir_all(&codex_dir).unwrap();
    let server = start_ok_mock_server();
    let script = materialize_script(tmp.path(), &server.origin(), &server.base_url());

    let user_seed = "# top comment\ncustom_flag = 42\n\n[projects.\"/repo/[slug]\"]\ntrust_level = \"trusted\"\n";
    fs::write(codex_dir.join("config.toml"), user_seed).unwrap();

    let run_opt = |opt: &str| {
        let (code, _out, err) = run_script_headless_pipe(
            &script,
            &[
                ("HOME", tmp.path().to_str().unwrap()),
                ("CODEX_HOME", codex_dir.to_str().unwrap()),
                ("APICLOUD_API_KEY", "sk-idem-key"),
            ],
            &[],
            &format!("{opt}\n"),
        );
        assert_eq!(code, 0, "option {opt} failed: stderr={err}");
        fs::read_to_string(codex_dir.join("config.toml")).unwrap()
    };

    let run1 = run_opt("1");
    let run2 = run_opt("1");
    let run3 = run_opt("1");
    assert_eq!(run1, run2, "repeated option 1 must be byte-identical (F-035)");
    assert_eq!(run2, run3, "third option 1 must not accumulate blank lines (F-035)");
    assert!(!run1.contains("\n\n\n"), "must not have consecutive blank lines");

    let after_8_first = run_opt("8");
    assert_eq!(after_8_first, user_seed, "option 8 must restore user config losslessly");

    let run1_again = run_opt("1");
    assert_eq!(run1_again, run1, "1 -> 8 -> 1 must be identical");

    let after_8_second = run_opt("8");
    assert_eq!(after_8_second, user_seed, "1 -> 8 -> 1 -> 8 must restore exact user config");
}

#[test]
fn test_unclosed_multiline_or_bracket_toml_fails_closed() {
    let tmp = TestTempDir::new("broken_toml");
    let codex_dir = tmp.path().join("codex");
    fs::create_dir_all(&codex_dir).unwrap();
    let server = start_ok_mock_server();
    let script = materialize_script(tmp.path(), &server.origin(), &server.base_url());

    // Unclosed multiline string
    let broken_dq = "broken = \"\"\"\nstill open\n[model_providers.OpenAI]\nexperimental_bearer_token = \"sk-old\"\n";
    fs::write(codex_dir.join("config.toml"), broken_dq).unwrap();

    for opt in ["1", "8"] {
        let (code, _out, err) = run_script_headless_pipe(
            &script,
            &[
                ("HOME", tmp.path().to_str().unwrap()),
                ("CODEX_HOME", codex_dir.to_str().unwrap()),
                ("APICLOUD_API_KEY", "sk-new"),
            ],
            &[],
            &format!("{opt}\n"),
        );
        assert_ne!(code, 0, "option {opt} must fail closed on unclosed multiline string (R2-154)");
        assert!(err.contains("未闭合") || err.contains("损坏"), "stderr={err}");
        assert_eq!(
            fs::read_to_string(codex_dir.join("config.toml")).unwrap(),
            broken_dq,
            "original broken file must remain untouched"
        );
    }

    // Unclosed bracket
    let broken_br = "arr = [\n  \"a\",\n[model_providers.OpenAI]\n";
    fs::write(codex_dir.join("config.toml"), broken_br).unwrap();
    let (code, _out, _err) = run_script_headless_pipe(
        &script,
        &[
            ("HOME", tmp.path().to_str().unwrap()),
            ("CODEX_HOME", codex_dir.to_str().unwrap()),
            ("APICLOUD_API_KEY", "sk-new"),
        ],
        &[],
        "1\n",
    );
    assert_ne!(code, 0, "unclosed bracket must fail closed (R2-154)");
    assert_eq!(
        fs::read_to_string(codex_dir.join("config.toml")).unwrap(),
        broken_br
    );
}

#[test]
fn test_pty_sigint_restores_echo_and_cleans_temps() {
    let tmp = TestTempDir::new("sigint");
    let home = tmp.path().join("home");
    fs::create_dir_all(&home).unwrap();
    let server = start_ok_mock_server();
    let script = materialize_script(tmp.path(), &server.origin(), &server.base_url());

    // Interrupt with SIGINT while ECHO is muted at API Key prompt (R2-087)
    let res = run_script_pty(
        &script,
        &[("HOME", home.to_str().unwrap())],
        &["CODEX_HOME", "APICLOUD_API_KEY"],
        vec![
            json!({"wait": "请选择菜单项", "send": "1\n"}),
            json!({"wait": "API Key", "wait_echo_off": true, "signal": "SIGINT"}),
        ],
    );
    assert_ne!(res.exit_code, 0, "SIGINT must exit non-zero");
    assert_eq!(
        res.echo_samples,
        vec![false],
        "ECHO must have been disabled before SIGINT"
    );
    assert!(
        res.echo_after_exit,
        "TTY ECHO MUST be restored after SIGINT (R2-087)"
    );
    assert!(!home.join(".codex/config.toml").exists());
}

#[test]
fn test_invalid_keys_rejected_unicode_spaces_trimmed_and_toml_escaping() {
    let tmp = TestTempDir::new("keys");
    let codex_dir = tmp.path().join("codex");
    fs::create_dir_all(&codex_dir).unwrap();
    let server = start_ok_mock_server();
    let script = materialize_script(tmp.path(), &server.origin(), &server.base_url());

    // 1. Empty interactive key rejected
    let res_empty = run_script_pty(
        &script,
        &[
            ("HOME", tmp.path().to_str().unwrap()),
            ("CODEX_HOME", codex_dir.to_str().unwrap()),
        ],
        &["APICLOUD_API_KEY"],
        vec![
            json!({"wait": "请选择菜单项", "send": "1\n"}),
            json!({"wait": "API Key", "send": "   \n"}),
        ],
    );
    assert_ne!(res_empty.exit_code, 0, "empty key must be rejected");
    assert!(!codex_dir.join("config.toml").exists());

    // 2. Non-ASCII / Chinese / control char / inner space / whitespace-only keys rejected (R2-155)
    for bad_key in [
        "sk-中文非法字符",
        "sk-ctrl\x07\x1bchar",
        "sk-inner space",
        "   \u{00a0}\u{3000}   ",
    ] {
        let (code, _out, _err) = run_script_headless_pipe(
            &script,
            &[
                ("HOME", tmp.path().to_str().unwrap()),
                ("CODEX_HOME", codex_dir.to_str().unwrap()),
                ("APICLOUD_API_KEY", bad_key),
            ],
            &[],
            "1\n",
        );
        assert_ne!(code, 0, "bad key {:?} must be rejected", bad_key);
        assert!(!codex_dir.join("config.toml").exists());
    }

    // 2b. Multiline newline injection payload in APICLOUD_API_KEY: sanitize_api_key deterministically
    // keeps only line 1 and NEVER injects curl --config headers or corrupts TOML (F-023)
    let injected_key = "sk-firstline\nheader = \"X-Injected: pwned\"";
    let reqs_before = server.requests().len();
    let (code, _out, err) = run_script_headless_pipe(
        &script,
        &[
            ("HOME", tmp.path().to_str().unwrap()),
            ("CODEX_HOME", codex_dir.to_str().unwrap()),
            ("APICLOUD_API_KEY", injected_key),
        ],
        &[],
        "1\n",
    );
    assert_eq!(
        code, 0,
        "sanitize_api_key keeps first visible ASCII line without error: stderr={err}"
    );
    assert!(
        codex_dir.join("config.toml").is_file(),
        "config.toml must be written for first-line sanitized key"
    );
    let cfg = fs::read_to_string(codex_dir.join("config.toml")).unwrap();
    assert_valid_toml_structure(&cfg);
    assert!(
        !cfg.contains("X-Injected") && !cfg.contains("pwned"),
        "newline injection payload leaked into config.toml:\n{cfg}"
    );
    assert!(cfg.contains("experimental_bearer_token = \"sk-firstline\""));
    let reqs_after = server.requests();
    assert!(
        reqs_after.len() > reqs_before,
        "expected curl probe request to mock server to fire"
    );
    for req in &reqs_after[reqs_before..] {
        assert_eq!(
            req.headers.get("authorization").map(String::as_str),
            Some("Bearer sk-firstline")
        );
        assert!(
            !req.headers.contains_key("x-injected"),
            "newline injection leaked into curl --config header: {:?}",
            req.headers
        );
    }
    fs::remove_file(codex_dir.join("config.toml")).unwrap();

    // 3. Leading/trailing ASCII space + NBSP (U+00A0) + full-width space (U+3000) + CR stripped (R2-155)
    let padded_key = " \t\u{00a0}\u{3000}sk-trimmed-ok-123\u{3000}\u{00a0}\r ";
    let (code, _out, err) = run_script_headless_pipe(
        &script,
        &[
            ("HOME", tmp.path().to_str().unwrap()),
            ("CODEX_HOME", codex_dir.to_str().unwrap()),
            ("APICLOUD_API_KEY", padded_key),
        ],
        &[],
        "1\n",
    );
    assert_eq!(code, 0, "padded key should sanitize and pass: stderr={err}");
    let cfg = fs::read_to_string(codex_dir.join("config.toml")).unwrap();
    assert!(cfg.contains("experimental_bearer_token = \"sk-trimmed-ok-123\""));

    // 4. Special TOML basic-string characters (`"` and `\`) safely escaped and re-detected
    let tricky_key = r#"sk-quote"slash\end"#;
    let (code, _out, err) = run_script_headless_pipe(
        &script,
        &[
            ("HOME", tmp.path().to_str().unwrap()),
            ("CODEX_HOME", codex_dir.to_str().unwrap()),
            ("APICLOUD_API_KEY", tricky_key),
        ],
        &[],
        "1\n",
    );
    assert_eq!(code, 0, "tricky ASCII key failed: stderr={err}");
    let cfg_escaped = fs::read_to_string(codex_dir.join("config.toml")).unwrap();
    assert_valid_toml_structure(&cfg_escaped);
    assert!(
        cfg_escaped.contains(r#"experimental_bearer_token = "sk-quote\"slash\\end""#),
        "expected properly escaped token, got:\n{cfg_escaped}"
    );

    // Re-running interactively and pressing Enter reuses the decoded key cleanly
    let res_reuse = run_script_pty(
        &script,
        &[
            ("HOME", tmp.path().to_str().unwrap()),
            ("CODEX_HOME", codex_dir.to_str().unwrap()),
        ],
        &["APICLOUD_API_KEY"],
        vec![
            json!({"wait": "请选择菜单项", "send": "2\n"}),
            json!({"wait": "直接回车沿用当前", "send": "\n"}),
        ],
    );
    assert_eq!(res_reuse.exit_code, 0, "reuse escaped key failed:\n{}", res_reuse.output);
    let cfg_reused = fs::read_to_string(codex_dir.join("config.toml")).unwrap();
    assert!(cfg_reused.contains(r#"experimental_bearer_token = "sk-quote\"slash\\end""#));
    assert!(cfg_reused.contains("model = \"gpt-6.2-astra\""));
}

#[test]
fn test_detect_existing_key_boundaries_and_poisoned_key_sanitization() {
    let tmp = TestTempDir::new("detect_key");
    let codex_dir = tmp.path().join("codex");
    fs::create_dir_all(&codex_dir).unwrap();
    let server = start_ok_mock_server();
    let script = materialize_script(tmp.path(), &server.origin(), &server.base_url());

    // 1. Single-quoted literal token in [model_providers.OpenAI] is recognized (R2-085)
    fs::write(
        codex_dir.join("config.toml"),
        "[model_providers.OpenAI]\nexperimental_bearer_token = 'sk-single-quote-88'\n",
    )
    .unwrap();
    let res_sq = run_script_pty(
        &script,
        &[
            ("HOME", tmp.path().to_str().unwrap()),
            ("CODEX_HOME", codex_dir.to_str().unwrap()),
        ],
        &["APICLOUD_API_KEY"],
        vec![
            json!({"wait": "请选择菜单项", "send": "1\n"}),
            json!({"wait": "直接回车沿用当前 sk-single-...", "send": "\n"}),
        ],
    );
    assert_eq!(res_sq.exit_code, 0, "single-quote reuse failed:\n{}", res_sq.output);
    let cfg = fs::read_to_string(codex_dir.join("config.toml")).unwrap();
    assert!(cfg.contains("experimental_bearer_token = \"sk-single-quote-88\""));

    // 2. [[array_table]] resets in_openai; must NOT cross-extract token from unrelated table or multiline string (R2-085)
    fs::write(
        codex_dir.join("config.toml"),
        "doc = \"\"\"\n[model_providers.OpenAI]\nexperimental_bearer_token = \"sk-fake-multiline\"\n\"\"\"\n\n[model_providers.OpenAI]\nname = \"OpenAI\"\n\n[[other_provider.entries]]\nexperimental_bearer_token = \"sk-wrong-array-table\"\n",
    )
    .unwrap();
    let res_no_leak = run_script_pty(
        &script,
        &[
            ("HOME", tmp.path().to_str().unwrap()),
            ("CODEX_HOME", codex_dir.to_str().unwrap()),
        ],
        &["APICLOUD_API_KEY"],
        vec![
            json!({"wait": "请选择菜单项", "send": "1\n"}),
            json!({"wait": "请输入 APICloud API Key (sk-...", "send": "sk-explicit-fresh\n"}),
        ],
    );
    assert_eq!(res_no_leak.exit_code, 0, "array_table boundary failed:\n{}", res_no_leak.output);
    assert!(!res_no_leak.output.contains("直接回车沿用当前"));
    assert!(!res_no_leak.output.contains("sk-fake-multiline"));
    assert!(!res_no_leak.output.contains("sk-wrong-array-table"));

    // 3. Poisoned existing key containing raw ESC control byte must NOT be echoed or reused (R2-249)
    fs::write(
        codex_dir.join("config.toml"),
        "[model_providers.OpenAI]\nexperimental_bearer_token = \"sk-evil\x1b[31mkey\"\n",
    )
    .unwrap();
    let res_poison = run_script_pty(
        &script,
        &[
            ("HOME", tmp.path().to_str().unwrap()),
            ("CODEX_HOME", codex_dir.to_str().unwrap()),
        ],
        &["APICLOUD_API_KEY"],
        vec![
            json!({"wait": "请选择菜单项", "send": "1\n"}),
            json!({"wait": "请输入 APICloud API Key (sk-...", "send": "\n"}),
        ],
    );
    assert_ne!(
        res_poison.exit_code, 0,
        "poisoned key must NOT be silently reused on Enter (R2-249)"
    );
    assert!(
        !res_poison.output.contains("sk-evil"),
        "poisoned key must never be printed to terminal (R2-249)"
    );
}

#[test]
fn test_symlink_dotfiles_preserved_and_filesystem_hazards_rejected() {
    let tmp = TestTempDir::new("fs_safety");
    let codex_dir = tmp.path().join("codex");
    let dotfiles_dir = tmp.path().join("dotfiles");
    fs::create_dir_all(&codex_dir).unwrap();
    fs::create_dir_all(&dotfiles_dir).unwrap();
    let server = start_ok_mock_server();
    let script = materialize_script(tmp.path(), &server.origin(), &server.base_url());

    // 1. Valid dotfiles symlink: option 1 writes through target preserving symlink;
    //    option 8 truncates target to empty (0600) while preserving symlink (R2-084)
    let target = dotfiles_dir.join("codex.toml");
    fs::write(&target, "").unwrap();
    let cfg_link = codex_dir.join("config.toml");
    symlink(&target, &cfg_link).unwrap();

    let (code, _out, err) = run_script_headless_pipe(
        &script,
        &[
            ("HOME", tmp.path().to_str().unwrap()),
            ("CODEX_HOME", codex_dir.to_str().unwrap()),
            ("APICLOUD_API_KEY", "sk-symlink-key"),
        ],
        &[],
        "1\n",
    );
    assert_eq!(code, 0, "symlink install failed: stderr={err}");
    assert!(fs::symlink_metadata(&cfg_link).unwrap().file_type().is_symlink());
    assert!(fs::read_to_string(&target).unwrap().contains("sk-symlink-key"));

    let (code, _out, err) = run_script_headless_pipe(
        &script,
        &[
            ("HOME", tmp.path().to_str().unwrap()),
            ("CODEX_HOME", codex_dir.to_str().unwrap()),
        ],
        &[],
        "8\n",
    );
    assert_eq!(code, 0, "symlink option 8 failed: stderr={err}");
    assert!(
        fs::symlink_metadata(&cfg_link).unwrap().file_type().is_symlink(),
        "option 8 must preserve dotfiles symlink (R2-084)"
    );
    assert_eq!(
        fs::read_to_string(&target).unwrap(),
        "",
        "symlink target must be truncated so plaintext key is erased (R2-084)"
    );
    let target_mode = fs::metadata(&target).unwrap().permissions().mode() & 0o777;
    assert_eq!(target_mode, 0o600);

    // 2. Dangling backup symlink must NOT follow and create victim file (R2-153)
    let victim = tmp.path().join("victim_should_not_exist");
    let bak_link = codex_dir.join("config.toml.apicloud.bak");
    let _ = fs::remove_file(&bak_link);
    symlink(&victim, &bak_link).unwrap();
    fs::write(&target, "keep = 1\n").unwrap();
    let (code, _out, err) = run_script_headless_pipe(
        &script,
        &[
            ("HOME", tmp.path().to_str().unwrap()),
            ("CODEX_HOME", codex_dir.to_str().unwrap()),
            ("APICLOUD_API_KEY", "sk-no-victim"),
        ],
        &[],
        "1\n",
    );
    assert_eq!(code, 0, "install with dangling bak symlink failed: stderr={err}");
    assert!(!victim.exists(), "dangling .apicloud.bak symlink must not create victim (R2-153)");

    // 3. Symlink loop (>16 hops) rejected (R2-249)
    let loop_dir = tmp.path().join("loop_codex");
    fs::create_dir_all(&loop_dir).unwrap();
    symlink(loop_dir.join("b"), loop_dir.join("config.toml")).unwrap();
    symlink(loop_dir.join("config.toml"), loop_dir.join("b")).unwrap();
    let (code, _out, err) = run_script_headless_pipe(
        &script,
        &[
            ("HOME", tmp.path().to_str().unwrap()),
            ("CODEX_HOME", loop_dir.to_str().unwrap()),
            ("APICLOUD_API_KEY", "sk-loop"),
        ],
        &[],
        "1\n",
    );
    assert_ne!(code, 0, "symlink loop must fail closed (R2-249)");
    assert!(err.contains("符号链接循环"), "stderr={err}");

    // 4. config.toml is a directory -> rejected without moving temp file inside or chmod 0600 (R2-153)
    let dir_target_home = tmp.path().join("dir_target_codex");
    let cfg_as_dir = dir_target_home.join("config.toml");
    fs::create_dir_all(&cfg_as_dir).unwrap();
    let orig_dir_mode = fs::metadata(&cfg_as_dir).unwrap().permissions().mode() & 0o777;
    let (code, _out, err) = run_script_headless_pipe(
        &script,
        &[
            ("HOME", tmp.path().to_str().unwrap()),
            ("CODEX_HOME", dir_target_home.to_str().unwrap()),
            ("APICLOUD_API_KEY", "sk-dir-target"),
        ],
        &[],
        "1\n",
    );
    assert_ne!(code, 0, "directory config.toml must be rejected (R2-153)");
    assert!(err.contains("目录"), "stderr={err}");
    assert_eq!(
        fs::metadata(&cfg_as_dir).unwrap().permissions().mode() & 0o777,
        orig_dir_mode
    );
    assert_eq!(fs::read_dir(&cfg_as_dir).unwrap().count(), 0);

    // 5. Read-only config.toml (0444) rejected without overwriting (R2-153)
    let ro_file_home = tmp.path().join("ro_file_codex");
    fs::create_dir_all(&ro_file_home).unwrap();
    let ro_cfg = ro_file_home.join("config.toml");
    fs::write(&ro_cfg, "immutable = true\n").unwrap();
    fs::set_permissions(&ro_cfg, fs::Permissions::from_mode(0o444)).unwrap();
    let (code, _out, err) = run_script_headless_pipe(
        &script,
        &[
            ("HOME", tmp.path().to_str().unwrap()),
            ("CODEX_HOME", ro_file_home.to_str().unwrap()),
            ("APICLOUD_API_KEY", "sk-ro-file"),
        ],
        &[],
        "1\n",
    );
    assert_ne!(code, 0, "read-only 0444 config.toml must fail closed (R2-153)");
    assert!(err.contains("只读"), "stderr={err}");
    assert_eq!(fs::read_to_string(&ro_cfg).unwrap(), "immutable = true\n");

    // 6. Unwritable parent dir (0555) cannot create CODEX_HOME subdir -> fails closed and never prints [  OK  ] (R2-083)
    // Skip only if running as uid 0 (root bypasses DAC 0555)
    if fs::metadata(&ro_file_home).unwrap().uid() != 0 {
        let ro_parent = tmp.path().join("ro_parent_dir");
        fs::create_dir_all(&ro_parent).unwrap();
        fs::set_permissions(&ro_parent, fs::Permissions::from_mode(0o555)).unwrap();
        let blocked_codex_dir = ro_parent.join("codex_sub");
        let (code, stdout, _err) = run_script_headless_pipe(
            &script,
            &[
                ("HOME", tmp.path().to_str().unwrap()),
                ("CODEX_HOME", blocked_codex_dir.to_str().unwrap()),
            ],
            &["APICLOUD_API_KEY"],
            "1\nsk-ro-dir\n",
        );
        assert_ne!(code, 0, "0555 parent blocking mkdir must fail (R2-083)");
        assert!(
            !stdout.contains("[  OK  ]") && !stdout.contains("已无损合并写入"),
            "0555 failure must never print [  OK  ], stdout={stdout}"
        );
    }
}

#[test]
fn test_option_8_uninstall_empty_nonexistent_and_preserves_custom_provider_after_multiline() {
    let tmp = TestTempDir::new("opt8");
    let codex_dir = tmp.path().join("codex");
    fs::create_dir_all(&codex_dir).unwrap();
    let server = start_ok_mock_server();
    let script = materialize_script(tmp.path(), &server.origin(), &server.base_url());

    // 1. No existing config.toml -> exits 0 cleanly
    let (code, stdout, _err) = run_script_headless_pipe(
        &script,
        &[
            ("HOME", tmp.path().to_str().unwrap()),
            ("CODEX_HOME", codex_dir.to_str().unwrap()),
        ],
        &[],
        "8\n",
    );
    assert_eq!(code, 0);
    assert!(stdout.contains("已是默认配置"));

    // 2. Non-OpenAI provider declared AFTER top-level multiline string containing `[fake_hdr]` (R2-084)
    let custom_cfg = r#"banner = """
[fake_section_inside_multiline]
not a real section
"""
model_provider = "custom_corp"
model = "corp-llm-v2"
model_reasoning_effort = "medium"

[model_providers.OpenAI]
base_url = "https://old.example.com/v1"
experimental_bearer_token = "sk-remove-only-openai"

[model_providers.OpenAI.headers]
X-Old = "gone"

[model_providers.custom_corp]
base_url = "https://corp.internal/v1"

[projects."/work/repo/[id]"]
trust_level = "trusted"
"#;
    fs::write(codex_dir.join("config.toml"), custom_cfg).unwrap();

    let (code, _out, err) = run_script_headless_pipe(
        &script,
        &[
            ("HOME", tmp.path().to_str().unwrap()),
            ("CODEX_HOME", codex_dir.to_str().unwrap()),
        ],
        &[],
        "8\n",
    );
    assert_eq!(code, 0, "option 8 custom provider failed: stderr={err}");
    let after = fs::read_to_string(codex_dir.join("config.toml")).unwrap();
    assert_valid_toml_structure(&after);
    assert!(!after.contains("[model_providers.OpenAI]"));
    assert!(!after.contains("sk-remove-only-openai"));
    assert!(!after.contains("X-Old"));
    assert!(
        after.contains("model_provider = \"custom_corp\""),
        "must preserve non-OpenAI model_provider (R2-084), got:\n{after}"
    );
    assert!(
        after.contains("model = \"corp-llm-v2\""),
        "must preserve non-OpenAI model (R2-084), got:\n{after}"
    );
    assert!(after.contains("[model_providers.custom_corp]"));
    assert!(after.contains("[projects.\"/work/repo/[id]\"]"));

    // 3. Only APICloud content in regular file -> option 8 removes empty config.toml cleanly
    let only_apicloud = "# Managed by APICloud (https://x.test)\nmodel_provider = \"OpenAI\"\nmodel = \"gpt-6.3-astra\"\n\n[model_providers.OpenAI]\nexperimental_bearer_token = \"sk-only\"\n";
    fs::write(codex_dir.join("config.toml"), only_apicloud).unwrap();
    let (code, stdout, err) = run_script_headless_pipe(
        &script,
        &[
            ("HOME", tmp.path().to_str().unwrap()),
            ("CODEX_HOME", codex_dir.to_str().unwrap()),
        ],
        &[],
        "8\n",
    );
    assert_eq!(code, 0, "empty restore failed: stderr={err}");
    assert!(stdout.contains("恢复 Codex 默认设置"));
    assert!(
        !codex_dir.join("config.toml").exists(),
        "regular config.toml with no user content remaining should be removed"
    );
}

#[test]
fn test_non_loopback_plain_http_requires_explicit_confirmation() {
    let tmp = TestTempDir::new("http_warn");
    let codex_dir = tmp.path().join("codex");
    fs::create_dir_all(&codex_dir).unwrap();
    let script = materialize_script(
        tmp.path(),
        "http://gateway.example.invalid",
        "http://gateway.example.invalid/v1",
    );

    // 1. Default N / explicit 'n' aborts before writing config (R2-249)
    let res_decline = run_script_pty(
        &script,
        &[
            ("HOME", tmp.path().to_str().unwrap()),
            ("CODEX_HOME", codex_dir.to_str().unwrap()),
            ("APICLOUD_API_KEY", "sk-never-sent-over-http"),
        ],
        &[],
        vec![
            json!({"wait": "请选择菜单项", "send": "1\n"}),
            json!({"wait": "确认继续使用明文 HTTP", "send": "n\n"}),
        ],
    );
    assert_ne!(res_decline.exit_code, 0, "declining plain HTTP must abort (R2-249)");
    assert!(!codex_dir.join("config.toml").exists());

    // 2. Explicit 'y' proceeds (disable curl via empty PATH-less lookup? Keep curl absent using fake bin without curl)
    let safe_bin = tmp.path().join("bin_no_curl");
    fs::create_dir_all(&safe_bin).unwrap();
    for tool in ["bash", "awk", "mkdir", "chmod", "cp", "rm", "mv", "mktemp", "cat", "date", "dirname", "readlink", "stty", "tr", "grep", "python3"] {
        for base in ["/bin", "/usr/bin"] {
            let candidate = Path::new(base).join(tool);
            if candidate.exists() && !safe_bin.join(tool).exists() {
                let _ = symlink(&candidate, safe_bin.join(tool));
            }
        }
    }

    let res_accept = run_script_pty(
        &script,
        &[
            ("HOME", tmp.path().to_str().unwrap()),
            ("CODEX_HOME", codex_dir.to_str().unwrap()),
            ("APICLOUD_API_KEY", "sk-explicit-http-ok"),
            ("PATH", safe_bin.to_str().unwrap()),
        ],
        &[],
        vec![
            json!({"wait": "请选择菜单项", "send": "1\n"}),
            json!({"wait": "确认继续使用明文 HTTP", "send": "y\n"}),
        ],
    );
    assert_eq!(res_accept.exit_code, 0, "confirming plain HTTP with y should succeed:\n{}", res_accept.output);
    assert!(codex_dir.join("config.toml").is_file());
    assert!(res_accept.output.contains("未找到 curl，跳过在线连通性检测"));

    // 3. APICLOUD_ALLOW_INSECURE_HTTP=1 skips interactive prompt
    let (code, stdout, err) = run_script_headless_pipe(
        &script,
        &[
            ("HOME", tmp.path().to_str().unwrap()),
            ("CODEX_HOME", codex_dir.to_str().unwrap()),
            ("APICLOUD_API_KEY", "sk-env-http-ok"),
            ("APICLOUD_ALLOW_INSECURE_HTTP", "1"),
            ("PATH", safe_bin.to_str().unwrap()),
        ],
        &[],
        "1\n",
    );
    assert_eq!(code, 0, "APICLOUD_ALLOW_INSECURE_HTTP=1 failed: stderr={err}");
    assert!(stdout.contains("APICLOUD_ALLOW_INSECURE_HTTP=1"));
}

#[test]
fn test_validate_connection_http_status_matrix_and_headers() {
    let tmp = TestTempDir::new("probe_matrix");

    // 1. 200 JSON -> OK + verify auth/client headers sent via curl --config -
    {
        let server = start_ok_mock_server();
        let codex_dir = tmp.path().join("c200");
        let script = materialize_script(tmp.path(), &server.origin(), &server.base_url());
        let (code, stdout, err) = run_script_headless_pipe(
            &script,
            &[
                ("HOME", tmp.path().to_str().unwrap()),
                ("CODEX_HOME", codex_dir.to_str().unwrap()),
                ("APICLOUD_API_KEY", "sk-probe-secret-42"),
            ],
            &[],
            "1\n",
        );
        assert_eq!(code, 0, "stderr={err}");
        assert!(stdout.contains("连通性校验通过 (HTTP 200 JSON)"), "stdout={stdout}");
        let reqs = server.requests();
        assert_eq!(reqs.len(), 1);
        assert!(reqs[0].request_line.starts_with("GET /v1/models HTTP/"));
        assert_eq!(
            reqs[0].headers.get("authorization").map(String::as_str),
            Some("Bearer sk-probe-secret-42")
        );
        assert_eq!(
            reqs[0].headers.get("user-agent").map(String::as_str),
            Some("codex_cli_rs/0.1.0")
        );
        assert_eq!(
            reqs[0].headers.get("originator").map(String::as_str),
            Some("codex_cli_rs")
        );
    }

    // 2. 200 text/html login portal must NOT false-pass as OK (R2-155)
    {
        let server = MockHttpServer::start(
            "200 OK",
            "text/html; charset=utf-8",
            "<html><body>Login Portal</body></html>",
        );
        let codex_dir = tmp.path().join("c200_html");
        let script = materialize_script(tmp.path(), &server.origin(), &server.base_url());
        let (code, stdout, _err) = run_script_headless_pipe(
            &script,
            &[
                ("HOME", tmp.path().to_str().unwrap()),
                ("CODEX_HOME", codex_dir.to_str().unwrap()),
                ("APICLOUD_API_KEY", "sk-probe-html"),
            ],
            &[],
            "1\n",
        );
        assert_eq!(code, 0);
        assert!(!stdout.contains("连通性校验通过"), "200 HTML must never report OK: {stdout}");
        assert!(stdout.contains("非预期模型 JSON"), "stdout={stdout}");
    }

    // 3. 401 / 403 / 429 / 302 specific diagnostics (R2-155)
    let status_cases = [
        ("401 Unauthorized", "HTTP 401"),
        ("403 Forbidden", "HTTP 403"),
        ("429 Too Many Requests", "HTTP 429"),
        ("302 Found", "重定向 (HTTP 302)"),
    ];
    for (idx, (status_line, expected_msg)) in status_cases.iter().enumerate() {
        let server = MockHttpServer::start(status_line, "application/json", r#"{"error":"x"}"#);
        let codex_dir = tmp.path().join(format!("cstatus_{idx}"));
        let script = materialize_script(tmp.path(), &server.origin(), &server.base_url());
        let (code, stdout, _err) = run_script_headless_pipe(
            &script,
            &[
                ("HOME", tmp.path().to_str().unwrap()),
                ("CODEX_HOME", codex_dir.to_str().unwrap()),
                ("APICLOUD_API_KEY", "sk-probe-status"),
            ],
            &[],
            "1\n",
        );
        assert_eq!(code, 0);
        assert!(
            stdout.contains(expected_msg),
            "status {status_line} expected '{expected_msg}', got:\n{stdout}"
        );
    }

    // 4. Connection refused prints single `HTTP 000`, never `HTTP 000000` (R2-086)
    {
        let closed_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let closed_addr = closed_listener.local_addr().unwrap();
        drop(closed_listener);
        let codex_dir = tmp.path().join("c000");
        let script = materialize_script(
            tmp.path(),
            &format!("http://{closed_addr}"),
            &format!("http://{closed_addr}/v1"),
        );
        let (code, stdout, _err) = run_script_headless_pipe(
            &script,
            &[
                ("HOME", tmp.path().to_str().unwrap()),
                ("CODEX_HOME", codex_dir.to_str().unwrap()),
                ("APICLOUD_API_KEY", "sk-probe-down"),
            ],
            &[],
            "1\n",
        );
        assert_eq!(code, 0);
        assert!(stdout.contains("HTTP 000"), "expected HTTP 000, got:\n{stdout}");
        assert!(
            !stdout.contains("HTTP 000000"),
            "must never duplicate zeros as HTTP 000000 (R2-086), got:\n{stdout}"
        );
    }
}

#[test]
fn test_strip_conflicting_model_catalog_json_on_write_and_preserve_on_uninstall() {
    let tmp = TestTempDir::new("catalog_json");
    let server = start_ok_mock_server();
    let script = materialize_script(tmp.path(), &server.origin(), &server.base_url());

    // 1. Write mode: strips conflicting top-level `model_catalog_json` (including quoted key),
    //    writes `/backend-api/codex/models`, warns user, preserves other sections & untouched `models.json` file.
    let codex_write = tmp.path().join("codex_write");
    fs::create_dir_all(&codex_write).unwrap();
    let stale_models_file = codex_write.join("models.json");
    fs::write(&stale_models_file, r#"{"models":[{"slug":"gpt-6.2-astra"}]}"#).unwrap();
    let initial_cfg = r#"model_catalog_json = "/Users/demo/.codex/models.json"
"model_catalog_json" = """
/Users/demo/.codex/models-v2.json
"""
approval_policy = "on-request"

[mcp_servers.fs]
command = "npx"
"#;
    fs::write(codex_write.join("config.toml"), initial_cfg).unwrap();

    let (code, stdout, stderr) = run_script_headless_pipe(
        &script,
        &[
            ("HOME", tmp.path().to_str().unwrap()),
            ("CODEX_HOME", codex_write.to_str().unwrap()),
            ("APICLOUD_API_KEY", "sk-catalog-test-01"),
        ],
        &[],
        "1\n",
    );
    assert_eq!(code, 0, "write failed:\nstdout:\n{stdout}\nstderr:\n{stderr}");

    let cfg = fs::read_to_string(codex_write.join("config.toml")).unwrap();
    assert_valid_toml_structure(&cfg);
    assert!(
        !cfg.contains("model_catalog_json"),
        "write mode must strip conflicting top-level model_catalog_json:\n{cfg}"
    );
    assert!(
        cfg.contains(&format!(
            "model_catalog_url = \"{}/backend-api/codex/models\"",
            server.origin()
        )),
        "write mode must point model_catalog_url to /backend-api/codex/models:\n{cfg}"
    );
    assert!(cfg.contains("approval_policy = \"on-request\""));
    assert!(cfg.contains("[mcp_servers.fs]"));
    assert!(
        stdout.contains("model_catalog_json"),
        "must warn user that stale model_catalog_json was removed:\n{stdout}"
    );
    assert!(
        stdout.contains("models.json"),
        "must inform user about existing local models.json:\n{stdout}"
    );
    assert!(
        stale_models_file.is_file(),
        "must NOT delete user's local models.json file"
    );
    let backup_cfg = fs::read_to_string(codex_write.join("config.toml.apicloud.bak")).unwrap();
    assert!(
        backup_cfg.contains("model_catalog_json"),
        "backup must preserve original model_catalog_json"
    );

    // 2. Option 8 (restore/uninstall): preserves user's `model_catalog_json` untouched
    let codex_uninstall = tmp.path().join("codex_uninstall");
    fs::create_dir_all(&codex_uninstall).unwrap();
    let uninstall_initial = format!(
        r#"# Managed by APICloud ({origin})
model_provider = "OpenAI"
model = "gpt-6.3-astra"
model_reasoning_effort = "high"
model_catalog_json = "/Users/demo/.codex/custom-models.json"
approval_policy = "on-request"

[model_providers.OpenAI]
base_url = "{base}"
experimental_bearer_token = "sk-old"
model_catalog_url = "{origin}/backend-api/codex/models"
name = "OpenAI"
requires_openai_auth = false
wire_api = "responses"
"#,
        origin = server.origin(),
        base = server.base_url()
    );
    fs::write(codex_uninstall.join("config.toml"), uninstall_initial).unwrap();

    let (ucode, uout, uerr) = run_script_headless_pipe(
        &script,
        &[
            ("HOME", tmp.path().to_str().unwrap()),
            ("CODEX_HOME", codex_uninstall.to_str().unwrap()),
        ],
        &["APICLOUD_API_KEY"],
        "8\n",
    );
    assert_eq!(ucode, 0, "uninstall failed:\nstdout:\n{uout}\nstderr:\n{uerr}");

    let after_uninstall = fs::read_to_string(codex_uninstall.join("config.toml")).unwrap();
    assert_valid_toml_structure(&after_uninstall);
    assert!(
        after_uninstall.contains("model_catalog_json = \"/Users/demo/.codex/custom-models.json\""),
        "option 8 uninstall must preserve user's model_catalog_json:\n{after_uninstall}"
    );
    assert!(!after_uninstall.contains("[model_providers.OpenAI]"));
}
