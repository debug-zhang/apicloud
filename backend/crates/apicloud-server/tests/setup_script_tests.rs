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
    assert!(cfg.contains("supports_websockets = true"));
    assert!(cfg.contains("websocket_connect_timeout_ms = 5000"));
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

    // Invalid option loops & retries (8 is rejected now that menu is 1-7), then accepts padded choice with CR (R2-116)
    let res_retry = run_script_pty(
        &script,
        &[
            ("HOME", home.to_str().unwrap()),
            ("APICLOUD_API_KEY", "sk-menu-retry-01"),
        ],
        &["CODEX_HOME"],
        vec![
            json!({"wait": "请选择菜单项", "send": "8\n"}),
            json!({"wait": "无效选项: 8", "send": "  5 \r\n"}),
        ],
    );
    assert_eq!(res_retry.exit_code, 0, "menu retry failed:\n{}", res_retry.output);
    assert!(
        !res_retry.output.contains("gpt-5") && !res_retry.output.contains("gpt-6-luna"),
        "menu must exclude GPT-5 and base gpt-6 models:\n{}",
        res_retry.output
    );
    let cfg = fs::read_to_string(home.join(".codex/config.toml")).unwrap();
    assert!(cfg.contains("model = \"gpt-6.1-terra\""));

    // Verify default enter picks option 1 and options 2..5 map to expected 6.3/6.2/6.1 models
    let cases = [
        ("", "gpt-6.3-astra"),
        ("2", "gpt-6.2-astra"),
        ("3", "gpt-6.2-sol"),
        ("4", "gpt-6.1-sol"),
        ("5", "gpt-6.1-terra"),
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
fn test_utf8_bom_install_and_option_6_uninstall_regression() {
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

    // Rewrite BOM file directly and test option 6 directly against BOM header (R2-081)
    fs::write(codex_dir.join("config.toml"), &bom_cfg).unwrap();
    let (code, _out, err) = run_script_headless_pipe(
        &script,
        &[
            ("HOME", tmp.path().to_str().unwrap()),
            ("CODEX_HOME", codex_dir.to_str().unwrap()),
        ],
        &[],
        "6\n",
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

    let after_6_first = run_opt("6");
    assert_eq!(after_6_first, user_seed, "option 6 must restore user config losslessly");

    let run1_again = run_opt("1");
    assert_eq!(run1_again, run1, "1 -> 6 -> 1 must be identical");

    let after_6_second = run_opt("6");
    assert_eq!(after_6_second, user_seed, "1 -> 6 -> 1 -> 6 must restore exact user config");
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

    for opt in ["1", "6"] {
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
            json!({"wait": "第 2/3 次尝试", "send": "   \n"}),
            json!({"wait": "第 3/3 次尝试", "send": "   \n"}),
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

    // 2b. Multiline newline injection payload & embedded CR in APICLOUD_API_KEY:
    // sanitize_api_key must fail closed (exit 2) without writing config.toml or firing curl (F-023)
    for bad_multiline_key in [
        "sk-firstline\nheader = \"X-Injected: pwned\"",
        "\nsk-after-leading-nl",
        "sk-first\rsecond",
        "sk-first\n\x01bad",
    ] {
        let reqs_before = server.requests().len();
        let (code, _out, _err) = run_script_headless_pipe(
            &script,
            &[
                ("HOME", tmp.path().to_str().unwrap()),
                ("CODEX_HOME", codex_dir.to_str().unwrap()),
                ("APICLOUD_API_KEY", bad_multiline_key),
            ],
            &[],
            "1\n",
        );
        assert_ne!(
            code, 0,
            "sanitize_api_key must fail closed on multiline/embedded-CR key {:?} (F-023)",
            bad_multiline_key
        );
        assert!(
            !codex_dir.join("config.toml").exists(),
            "config.toml must NOT be written for rejected key {:?}",
            bad_multiline_key
        );
        assert_eq!(
            server.requests().len(),
            reqs_before,
            "curl probe must NOT fire for rejected key {:?}",
            bad_multiline_key
        );
    }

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
            json!({"wait": "直接回车沿用当前 sk-singl...", "send": "\n"}),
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
            json!({"wait": "第 2/3 次尝试", "send": "\n"}),
            json!({"wait": "第 3/3 次尝试", "send": "\n"}),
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
    //    option 6 truncates target to empty (0600) while preserving symlink (R2-084)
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
        "6\n",
    );
    assert_eq!(code, 0, "symlink option 6 failed: stderr={err}");
    assert!(
        fs::symlink_metadata(&cfg_link).unwrap().file_type().is_symlink(),
        "option 6 must preserve dotfiles symlink (R2-084)"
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
fn test_option_6_uninstall_empty_nonexistent_and_preserves_custom_provider_after_multiline() {
    let tmp = TestTempDir::new("opt6");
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
        "6\n",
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
        "6\n",
    );
    assert_eq!(code, 0, "option 6 custom provider failed: stderr={err}");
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

    // 3. Only APICloud content in regular file -> option 6 removes empty config.toml cleanly
    let only_apicloud = "# Managed by APICloud (https://x.test)\nmodel_provider = \"OpenAI\"\nmodel = \"gpt-6.3-astra\"\n\n[model_providers.OpenAI]\nexperimental_bearer_token = \"sk-only\"\n";
    fs::write(codex_dir.join("config.toml"), only_apicloud).unwrap();
    let (code, stdout, err) = run_script_headless_pipe(
        &script,
        &[
            ("HOME", tmp.path().to_str().unwrap()),
            ("CODEX_HOME", codex_dir.to_str().unwrap()),
        ],
        &[],
        "6\n",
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
        assert_eq!(reqs.len(), 2, "expected /v1/models + /backend-api/codex/models probes, got {reqs:?}");
        assert!(reqs[0].request_line.starts_with("GET /v1/models HTTP/"));
        assert!(reqs[1].request_line.starts_with("GET /backend-api/codex/models HTTP/"));
        for req in &reqs {
            assert_eq!(
                req.headers.get("authorization").map(String::as_str),
                Some("Bearer sk-probe-secret-42")
            );
            assert_eq!(
                req.headers.get("user-agent").map(String::as_str),
                Some("codex_cli_rs/0.180.0")
            );
            assert_eq!(
                req.headers.get("originator").map(String::as_str),
                Some("codex_cli_rs")
            );
        }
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

    // 2. Option 6 (restore/uninstall): preserves user's `model_catalog_json` untouched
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
        "6\n",
    );
    assert_eq!(ucode, 0, "uninstall failed:\nstdout:\n{uout}\nstderr:\n{uerr}");

    let after_uninstall = fs::read_to_string(codex_uninstall.join("config.toml")).unwrap();
    assert_valid_toml_structure(&after_uninstall);
    assert!(
        after_uninstall.contains("model_catalog_json = \"/Users/demo/.codex/custom-models.json\""),
        "option 6 uninstall must preserve user's model_catalog_json:\n{after_uninstall}"
    );
    assert!(!after_uninstall.contains("[model_providers.OpenAI]"));
}

#[test]
fn test_round2_toml_escapes_inline_parent_tables_and_validator() {
    let tmp = TestTempDir::new("r2_toml");
    let server = start_ok_mock_server();
    let script = materialize_script(tmp.path(), &server.origin(), &server.base_url());

    // 1. Unicode-escaped table headers/keys + managed comment note preservation
    let c_esc = tmp.path().join("c_esc");
    fs::create_dir_all(&c_esc).unwrap();
    let esc_input = r#"# Managed by APICloud (my personal note)
# Managed by APICloud (https://old.example.com)
"\u006dodel_provider" = "OpenAI"
"\u006dodel" = "old-unicode-model"
"model_reasoning_\u0065ffort" = "low"
desc_dq = """
para1


   
para2
"""
desc_sq = '''
s1


s2
'''

[model_providers."Open\u0041I"]
base_url = "https://old.example.com/v1"
experimental_bearer_token = "sk-old-unicode"

["\u006dodel_providers".OpenAI.headers]
X-Old-Unicode = "drop"

[mcp_servers.keep]
command = "echo"
"#;
    fs::write(c_esc.join("config.toml"), esc_input).unwrap();
    let (code, stdout, stderr) = run_script_headless_pipe(
        &script,
        &[
            ("HOME", tmp.path().to_str().unwrap()),
            ("CODEX_HOME", c_esc.to_str().unwrap()),
            ("APICLOUD_API_KEY", "sk-esc-new"),
        ],
        &[],
        "1\n",
    );
    assert_eq!(code, 0, "unicode escape merge failed: stdout={stdout}\nstderr={stderr}");
    let out = fs::read_to_string(c_esc.join("config.toml")).unwrap();
    assert_valid_toml_structure(&out);
    assert!(out.contains("# Managed by APICloud (my personal note)"));
    assert!(!out.contains("https://old.example.com"));
    assert!(!out.contains("old-unicode-model"));
    assert!(!out.contains("sk-old-unicode"));
    assert!(!out.contains("X-Old-Unicode"));
    assert!(out.contains("para1\n\n\n   \npara2"), "multiline dq blanks corrupted:\n{out}");
    assert!(out.contains("s1\n\n\ns2"), "multiline sq blanks corrupted:\n{out}");
    assert!(out.contains("sk-esc-new"));
    assert!(out.contains("[mcp_servers.keep]"));

    // 2. Parent [model_providers] table: keeps sibling other.base_url, strips OpenAI.*,
    //    and drops empty [model_providers] header when OpenAI was the only key.
    let c_parent = tmp.path().join("c_parent");
    fs::create_dir_all(&c_parent).unwrap();
    fs::write(
        c_parent.join("config.toml"),
        "[model_providers]\nOpenAI.base_url = \"https://old.test/v1\"\nOpenAI.experimental_bearer_token = \"sk-pold\"\n",
    )
    .unwrap();
    let (code, _out, err) = run_script_headless_pipe(
        &script,
        &[
            ("HOME", tmp.path().to_str().unwrap()),
            ("CODEX_HOME", c_parent.to_str().unwrap()),
            ("APICLOUD_API_KEY", "sk-pnew"),
        ],
        &[],
        "1\n",
    );
    assert_eq!(code, 0, "parent empty drop failed: stderr={err}");
    let p_out = fs::read_to_string(c_parent.join("config.toml")).unwrap();
    assert_valid_toml_structure(&p_out);
    assert!(!p_out.contains("sk-pold"));
    assert!(!p_out.contains("\n[model_providers]\n"));
    assert!(p_out.contains("[model_providers.OpenAI]"));

    fs::write(
        c_parent.join("config.toml"),
        "[model_providers]\nOpenAI = { base_url = \"https://old.test/v1\" }\nother.base_url = \"https://other.test/v1\"\n",
    )
    .unwrap();
    let (code, _out, err) = run_script_headless_pipe(
        &script,
        &[
            ("HOME", tmp.path().to_str().unwrap()),
            ("CODEX_HOME", c_parent.to_str().unwrap()),
            ("APICLOUD_API_KEY", "sk-pnew2"),
        ],
        &[],
        "1\n",
    );
    assert_eq!(code, 0, "parent sibling keep failed: stderr={err}");
    let p_out2 = fs::read_to_string(c_parent.join("config.toml")).unwrap();
    assert_valid_toml_structure(&p_out2);
    assert!(!p_out2.contains("https://old.test/v1"));
    assert!(p_out2.contains("[model_providers]"));
    assert!(p_out2.contains("other.base_url = \"https://other.test/v1\""));

    // 3. Top-level inline `model_providers = { ... }`:
    //    OpenAI-only stripped cleanly on write; OpenAI + other fails closed on write & strips only OpenAI on 8.
    let c_inline = tmp.path().join("c_inline");
    fs::create_dir_all(&c_inline).unwrap();
    fs::write(
        c_inline.join("config.toml"),
        "model_providers = { OpenAI = { base_url = \"https://old.test/v1\" } }\n",
    )
    .unwrap();
    let (code, _out, err) = run_script_headless_pipe(
        &script,
        &[
            ("HOME", tmp.path().to_str().unwrap()),
            ("CODEX_HOME", c_inline.to_str().unwrap()),
            ("APICLOUD_API_KEY", "sk-inew"),
        ],
        &[],
        "1\n",
    );
    assert_eq!(code, 0, "inline OpenAI-only write failed: stderr={err}");
    let i_out = fs::read_to_string(c_inline.join("config.toml")).unwrap();
    assert_valid_toml_structure(&i_out);
    assert!(!i_out.contains("model_providers = {"));
    assert!(i_out.contains("sk-inew"));

    let inline_mixed = "model_providers = { OpenAI = { base_url = \"https://old.test/v1\" }, other = { base_url = \"https://other.test/v1\" } }\n";
    fs::write(c_inline.join("config.toml"), inline_mixed).unwrap();
    let (code, _out, _err) = run_script_headless_pipe(
        &script,
        &[
            ("HOME", tmp.path().to_str().unwrap()),
            ("CODEX_HOME", c_inline.to_str().unwrap()),
            ("APICLOUD_API_KEY", "sk-imixed"),
        ],
        &[],
        "1\n",
    );
    assert_ne!(code, 0, "inline mixed model_providers must fail closed on write");
    assert_eq!(fs::read_to_string(c_inline.join("config.toml")).unwrap(), inline_mixed);

    let (code, _out, err) = run_script_headless_pipe(
        &script,
        &[
            ("HOME", tmp.path().to_str().unwrap()),
            ("CODEX_HOME", c_inline.to_str().unwrap()),
        ],
        &[],
        "6\n",
    );
    assert_eq!(code, 0, "inline mixed restore 6 failed: stderr={err}");
    let i_restored = fs::read_to_string(c_inline.join("config.toml")).unwrap();
    assert_valid_toml_structure(&i_restored);
    assert!(!i_restored.contains("OpenAI"));
    assert!(i_restored.contains("other = { base_url = \"https://other.test/v1\" }"));

    // 4. NUL-byte binary config fails closed on both write and restore
    let c_nul = tmp.path().join("c_nul");
    fs::create_dir_all(&c_nul).unwrap();
    let nul_bytes = b"keep = \"before\0after\"\n[model_providers.OpenAI]\n";
    fs::write(c_nul.join("config.toml"), nul_bytes).unwrap();
    for opt in ["1", "6"] {
        let (code, _out, _err) = run_script_headless_pipe(
            &script,
            &[
                ("HOME", tmp.path().to_str().unwrap()),
                ("CODEX_HOME", c_nul.to_str().unwrap()),
                ("APICLOUD_API_KEY", "sk-nul"),
            ],
            &[],
            &format!("{opt}\n"),
        );
        assert_ne!(code, 0, "NUL-byte config must fail closed for option {opt}");
        assert_eq!(fs::read(c_nul.join("config.toml")).unwrap(), nul_bytes);
    }

    // 5. BSD awk validator rejects invalid TOML even without python3/tomllib
    let no_py_bin = tmp.path().join("bin_no_py");
    fs::create_dir_all(&no_py_bin).unwrap();
    for tool in [
        "bash", "awk", "mkdir", "chmod", "cp", "rm", "mv", "mktemp", "cat", "date", "dirname",
        "readlink", "stty", "tr", "grep", "cmp", "sed", "wc", "sort", "head", "tail", "cut",
    ] {
        for base in ["/bin", "/usr/bin"] {
            let candidate = Path::new(base).join(tool);
            if candidate.exists() && !no_py_bin.join(tool).exists() {
                let _ = symlink(&candidate, no_py_bin.join(tool));
            }
        }
    }
    let bad_tomls = [
        ("dup_table", "[mcp_servers.a]\nx = 1\n[mcp_servers.a]\ny = 2\n"),
        ("extend_inline", "a = { x = 1 }\n[a.sub]\ny = 2\n"),
        ("bad_nest", "x = [{ a = 1 ]}\n"),
        ("header_junk", "[mcp_servers.a] junk\nx = 1\n"),
        ("dup_key", "k = 1\nk = 2\n"),
        ("bad_esc", "k = \"\\q\"\n"),
        ("raw_ctrl", "k = \"a\x01b\"\n"),
        ("trailing_comma", "a = { x = 1, }\n"),
        ("bare_cr", "a = 1\rb = 2\n"),
        ("missing_eq", "just_garbage\n"),
        ("ml_junk", "x = \"\"\"a\"\"\" junk\n"),
    ];
    for (idx, (label, payload)) in bad_tomls.iter().enumerate() {
        let dir = tmp.path().join(format!("bad_toml_{idx}"));
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("config.toml"), payload).unwrap();
        let (code, _out, _err) = run_script_headless_pipe(
            &script,
            &[
                ("HOME", tmp.path().to_str().unwrap()),
                ("CODEX_HOME", dir.to_str().unwrap()),
                ("APICLOUD_API_KEY", "sk-badtoml"),
                ("PATH", no_py_bin.to_str().unwrap()),
            ],
            &[],
            "1\n",
        );
        assert_ne!(code, 0, "invalid TOML case '{label}' must fail closed without python3");
        assert_eq!(fs::read_to_string(dir.join("config.toml")).unwrap(), *payload);
    }
}

#[test]
fn test_round2_detect_existing_key_escapes_and_unclosed() {
    let tmp = TestTempDir::new("r2_detect");
    let codex_dir = tmp.path().join("codex");
    fs::create_dir_all(&codex_dir).unwrap();
    let server = start_ok_mock_server();
    let script = materialize_script(tmp.path(), &server.origin(), &server.base_url());

    // 1. \u0041 and \U00000042 decode accurately to A and B on Enter reuse
    fs::write(
        codex_dir.join("config.toml"),
        "[model_providers.OpenAI]\nexperimental_bearer_token = \"sk-\\u0041\\U00000042-123456\"\n",
    )
    .unwrap();
    let res = run_script_pty(
        &script,
        &[
            ("HOME", tmp.path().to_str().unwrap()),
            ("CODEX_HOME", codex_dir.to_str().unwrap()),
        ],
        &["APICLOUD_API_KEY"],
        vec![
            json!({"wait": "请选择菜单项", "send": "1\n"}),
            json!({"wait": "直接回车沿用当前", "send": "\n"}),
        ],
    );
    assert_eq!(res.exit_code, 0, "unicode escaped key reuse failed:\n{}", res.output);
    let cfg = fs::read_to_string(codex_dir.join("config.toml")).unwrap();
    assert!(
        cfg.contains("experimental_bearer_token = \"sk-AB-123456\""),
        "expected decoded sk-AB-123456, got:\n{cfg}"
    );

    // 2. \n, \r, \b, \f, \q, and unclosed quote must NOT be silently reused
    for raw_line in [
        "experimental_bearer_token = \"sk-a\\nb-12345\"",
        "experimental_bearer_token = \"sk-a\\rb-12345\"",
        "experimental_bearer_token = \"sk-a\\bb-12345\"",
        "experimental_bearer_token = \"sk-a\\fb-12345\"",
        "experimental_bearer_token = \"sk-a\\qb-12345\"",
        "experimental_bearer_token = \"sk-unclosed-12345",
    ] {
        fs::write(
            codex_dir.join("config.toml"),
            format!("[model_providers.OpenAI]\n{raw_line}\n"),
        )
        .unwrap();
        let res_bad = run_script_pty(
            &script,
            &[
                ("HOME", tmp.path().to_str().unwrap()),
                ("CODEX_HOME", codex_dir.to_str().unwrap()),
            ],
            &["APICLOUD_API_KEY"],
            vec![
                json!({"wait": "请选择菜单项", "send": "1\n"}),
                json!({"wait": "请输入 APICloud API Key (sk-...", "send": "\n"}),
                json!({"wait": "第 2/3 次尝试", "send": "\n"}),
                json!({"wait": "第 3/3 次尝试", "send": "\n"}),
            ],
        );
        assert_ne!(
            res_bad.exit_code, 0,
            "invalid/unclosed key line `{raw_line}` must NOT reuse on Enter:\n{}",
            res_bad.output
        );
        assert!(
            !res_bad.output.contains("直接回车沿用当前"),
            "must not offer reuse for invalid/unclosed line `{raw_line}`"
        );
    }
}

#[test]
fn test_round2_codex_0177_compatibility_and_warnings() {
    let tmp = TestTempDir::new("r2_codex0177");
    let codex_dir = tmp.path().join("codex");
    fs::create_dir_all(&codex_dir).unwrap();
    let server = start_ok_mock_server();
    let script = materialize_script(tmp.path(), &server.origin(), &server.base_url());

    // Pre-create auth.json and V2 profile file to trigger compatibility warnings
    fs::write(codex_dir.join("auth.json"), r#"{"OPENAI_API_KEY":"sk-old-auth"}"#).unwrap();
    fs::write(codex_dir.join("work.config.toml"), "model = \"o3\"\n").unwrap();

    let seed = r#"profile = "legacy"
forced_login_method = "chatgpt"

[profiles.legacy]
model = "gpt-5.4"

[model_providers.openai]
base_url = "https://reserved.example/v1"
wire_api = "responses"

[model_providers.openai.http_headers]
X-Res = "1"

[model_providers.OPENAI]
name = "UpperOpenAI"
base_url = "https://upper.example/v1"

[model_providers.chat_relay]
wire_api = "chat"
"#;
    fs::write(codex_dir.join("config.toml"), seed).unwrap();

    let run1 = run_script_headless_pipe(
        &script,
        &[
            ("HOME", tmp.path().to_str().unwrap()),
            ("CODEX_HOME", codex_dir.to_str().unwrap()),
            ("APICLOUD_API_KEY", "sk-compat-key"),
            ("OPENAI_API_KEY", "sk-env-shadow"),
        ],
        &[],
        "1\n",
    );
    assert_eq!(run1.0, 0, "compat run1 failed: stdout={}\nstderr={}", run1.1, run1.2);
    let cfg1 = fs::read_to_string(codex_dir.join("config.toml")).unwrap();
    assert_valid_toml_structure(&cfg1);
    assert!(!cfg1.contains("\nprofile = \"legacy\""), "legacy profile must be stripped:\n{cfg1}");
    assert!(cfg1.contains("[profiles.legacy]"), "[profiles.legacy] must be preserved");
    assert!(
        cfg1.contains("# [APICloud disabled reserved openai] [model_providers.openai]"),
        "reserved lowercase openai must be commented out:\n{cfg1}"
    );
    assert!(
        cfg1.contains("[model_providers.OPENAI]"),
        "uppercase OPENAI must remain untouched:\n{cfg1}"
    );
    for expected_warn in [
        "wire_api",
        "name",
        "forced_login_method",
        "auth.json",
        "work.config.toml",
        "OPENAI_API_KEY",
    ] {
        assert!(
            run1.1.contains(expected_warn) || run1.2.contains(expected_warn),
            "expected warning mentioning '{expected_warn}', stdout={}\nstderr={}",
            run1.1,
            run1.2
        );
    }

    // Repeat option 1 must be byte-identical (no double-commenting reserved openai)
    let run2 = run_script_headless_pipe(
        &script,
        &[
            ("HOME", tmp.path().to_str().unwrap()),
            ("CODEX_HOME", codex_dir.to_str().unwrap()),
            ("APICLOUD_API_KEY", "sk-compat-key"),
        ],
        &[],
        "1\n",
    );
    assert_eq!(run2.0, 0, "compat run2 failed: stderr={}", run2.2);
    let cfg2 = fs::read_to_string(codex_dir.join("config.toml")).unwrap();
    assert_eq!(cfg1, cfg2, "repeat run must not double-comment reserved openai");

    // Option 6 keeps the commented-out reserved section intact
    let run6 = run_script_headless_pipe(
        &script,
        &[
            ("HOME", tmp.path().to_str().unwrap()),
            ("CODEX_HOME", codex_dir.to_str().unwrap()),
        ],
        &[],
        "6\n",
    );
    assert_eq!(run6.0, 0, "compat option 6 failed: stderr={}", run6.2);
    let cfg6 = fs::read_to_string(codex_dir.join("config.toml")).unwrap();
    assert!(cfg6.contains("# [APICloud disabled reserved openai] [model_providers.openai]"));
    assert!(!cfg6.contains("[model_providers.OpenAI]"));

    // Empty [model_providers.openai] stays untouched
    let c_empty_res = tmp.path().join("c_empty_res");
    fs::create_dir_all(&c_empty_res).unwrap();
    fs::write(c_empty_res.join("config.toml"), "[model_providers.openai]\n").unwrap();
    let r_empty = run_script_headless_pipe(
        &script,
        &[
            ("HOME", tmp.path().to_str().unwrap()),
            ("CODEX_HOME", c_empty_res.to_str().unwrap()),
            ("APICLOUD_API_KEY", "sk-empty-res"),
        ],
        &[],
        "1\n",
    );
    assert_eq!(r_empty.0, 0, "empty reserved openai failed: stderr={}", r_empty.2);
    let out_empty = fs::read_to_string(c_empty_res.join("config.toml")).unwrap();
    assert!(out_empty.contains("\n[model_providers.openai]\n"));

    // Conditional real `codex doctor --json` check (skipped automatically if codex is absent on CI)
    let codex_bin = Command::new("which")
        .arg("codex")
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| PathBuf::from(String::from_utf8_lossy(&o.stdout).trim().to_string()))
        .or_else(|| {
            let candidate = PathBuf::from(std::env::var_os("HOME")?)
                .join(".local/bin/codex");
            candidate.is_file().then_some(candidate)
        });
    if let Some(bin) = codex_bin {
        let c_doc = tmp.path().join("c_doc");
        fs::create_dir_all(&c_doc).unwrap();
        fs::write(
            c_doc.join("config.toml"),
            "profile = \"old\"\n[model_providers.openai]\nbase_url = \"https://r.test/v1\"\n",
        )
        .unwrap();
        let r_doc = run_script_headless_pipe(
            &script,
            &[
                ("HOME", tmp.path().to_str().unwrap()),
                ("CODEX_HOME", c_doc.to_str().unwrap()),
                ("APICLOUD_API_KEY", "sk-doc-verify"),
            ],
            &[],
            "1\n",
        );
        assert_eq!(r_doc.0, 0, "doctor setup failed: stderr={}", r_doc.2);
        let doctor = Command::new(bin)
            .args(["doctor", "--json"])
            .env("HOME", tmp.path())
            .env("CODEX_HOME", &c_doc)
            .output()
            .expect("run codex doctor --json");
        assert!(
            doctor.status.success(),
            "codex doctor --json failed: stdout={}\nstderr={}",
            String::from_utf8_lossy(&doctor.stdout),
            String::from_utf8_lossy(&doctor.stderr)
        );
    }
}

#[test]
fn test_round2_security_curl_fs_and_restore_noop() {
    let tmp = TestTempDir::new("r2_sec");
    let server = start_ok_mock_server();

    // 1. curl -q prevents ~/.curlrc trace-ascii from leaking Bearer token
    let curlrc_home = tmp.path().join("curlrc_home");
    let curlrc_codex = curlrc_home.join(".codex");
    fs::create_dir_all(&curlrc_codex).unwrap();
    let trace_file = tmp.path().join("curl_trace.log");
    fs::write(
        curlrc_home.join(".curlrc"),
        format!("trace-ascii \"{}\"\n", trace_file.display()),
    )
    .unwrap();
    // Trailing slash in base_url must normalize to /v1/models (not /v1//models)
    let trailing_base = format!("{}/", server.base_url());
    let script_slash = materialize_script(tmp.path(), &format!("{}/", server.origin()), &trailing_base);
    let (code, stdout, err) = run_script_headless_pipe(
        &script_slash,
        &[
            ("HOME", curlrc_home.to_str().unwrap()),
            ("CODEX_HOME", curlrc_codex.to_str().unwrap()),
            ("APICLOUD_API_KEY", "sk-no-curlrc-leak-999"),
        ],
        &[],
        "1\n",
    );
    assert_eq!(code, 0, "curl -q test failed: stdout={stdout}\nstderr={err}");
    assert!(!trace_file.exists(), "~/.curlrc trace-ascii must be blocked by curl -q");
    let reqs = server.requests();
    assert!(
        reqs.iter().any(|r| r.request_line.starts_with("GET /v1/models HTTP/")),
        "expected normalized GET /v1/models, got {:?}",
        reqs
    );
    assert!(
        reqs.iter().all(|r| !r.request_line.contains("/v1//models")),
        "must not emit double slash /v1//models: {:?}",
        reqs
    );

    // 2. Loopback userinfo bypass rejected without explicit confirmation
    let script_userinfo = materialize_script(
        tmp.path(),
        "http://localhost:8080@evil.example",
        "http://localhost:8080@evil.example/v1",
    );
    let c_ui = tmp.path().join("c_ui");
    let res_ui = run_script_pty(
        &script_userinfo,
        &[
            ("HOME", tmp.path().to_str().unwrap()),
            ("CODEX_HOME", c_ui.to_str().unwrap()),
            ("APICLOUD_API_KEY", "sk-userinfo-blocked"),
        ],
        &[],
        vec![
            json!({"wait": "请选择菜单项", "send": "1\n"}),
            json!({"wait": "确认继续使用明文 HTTP", "send": "n\n"}),
        ],
    );
    assert_ne!(res_ui.exit_code, 0, "userinfo loopback bypass must require confirmation");
    assert!(!c_ui.join("config.toml").exists());

    // 3. Whitespace-only CODEX_HOME rejected; leading ~/ expanded against HOME
    let script = materialize_script(tmp.path(), &server.origin(), &server.base_url());
    let (code_ws, _out, _err) = run_script_headless_pipe(
        &script,
        &[
            ("HOME", tmp.path().to_str().unwrap()),
            ("CODEX_HOME", "   "),
            ("APICLOUD_API_KEY", "sk-ws"),
        ],
        &[],
        "1\n",
    );
    assert_ne!(code_ws, 0, "whitespace-only CODEX_HOME must be rejected");

    let tilde_home = tmp.path().join("tilde_home");
    fs::create_dir_all(&tilde_home).unwrap();
    let (code_td, _out, err_td) = run_script_headless_pipe(
        &script,
        &[
            ("HOME", tilde_home.to_str().unwrap()),
            ("CODEX_HOME", "~/custom_codex"),
            ("APICLOUD_API_KEY", "sk-tilde"),
        ],
        &[],
        "1\n",
    );
    assert_eq!(code_td, 0, "tilde CODEX_HOME failed: stderr={err_td}");
    assert!(tilde_home.join("custom_codex/config.toml").is_file());

    // 4. CODEX_HOME starting with '-' works for both install and restore (needs relative cwd)
    let dash_parent = tmp.path().join("dash_parent");
    fs::create_dir_all(&dash_parent).unwrap();
    let py_dash = format!(
        r#"
import os, subprocess, sys
env = dict(os.environ)
env["PATH"] = "/usr/bin:/bin:/usr/sbin:/sbin"
env["HOME"] = {home:?}
env["CODEX_HOME"] = "-dashdir"
env["APICLOUD_API_KEY"] = "sk-dash-ok"
env["APICLOUD_NO_PROXY"] = "1"
r1 = subprocess.run(["/bin/bash", {script:?}], input=b"1\n", cwd={cwd:?}, env=env, capture_output=True, start_new_session=True, timeout=15)
r6 = subprocess.run(["/bin/bash", {script:?}], input=b"6\n", cwd={cwd:?}, env=env, capture_output=True, start_new_session=True, timeout=15)
if r1.returncode != 0 or r6.returncode != 0:
    sys.stderr.write(f"r1={{r1.returncode}} out={{r1.stdout!r}} err={{r1.stderr!r}}\nr6={{r6.returncode}} out={{r6.stdout!r}} err={{r6.stderr!r}}\n")
    sys.exit(1)
sys.exit(0)
"#,
        home = tmp.path().to_str().unwrap(),
        script = script.to_str().unwrap(),
        cwd = dash_parent.to_str().unwrap()
    );
    let dash_out = Command::new("python3").arg("-c").arg(py_dash).output().unwrap();
    assert!(
        dash_out.status.success(),
        "-dashdir CODEX_HOME failed: {}",
        String::from_utf8_lossy(&dash_out.stderr)
    );

    // 5. Symlink target parent directory permissions (0755) are NOT overwritten to 0700
    let sym_dir = tmp.path().join("sym_codex");
    let dot_dir = tmp.path().join("dot_parent");
    fs::create_dir_all(&sym_dir).unwrap();
    fs::create_dir_all(&dot_dir).unwrap();
    fs::set_permissions(&dot_dir, fs::Permissions::from_mode(0o755)).unwrap();
    let dot_target = dot_dir.join("config.toml");
    fs::write(&dot_target, "keep = 1\n").unwrap();
    symlink(&dot_target, sym_dir.join("config.toml")).unwrap();
    let (code_sym, _out, err_sym) = run_script_headless_pipe(
        &script,
        &[
            ("HOME", tmp.path().to_str().unwrap()),
            ("CODEX_HOME", sym_dir.to_str().unwrap()),
            ("APICLOUD_API_KEY", "sk-sym-mode"),
        ],
        &[],
        "1\n",
    );
    assert_eq!(code_sym, 0, "symlink mode test failed: stderr={err_sym}");
    assert_eq!(
        fs::metadata(&dot_dir).unwrap().permissions().mode() & 0o777,
        0o755,
        "must NOT chmod 700 symlink target parent directory"
    );

    // 6. Existing 0500 CODEX_DIR is NOT overridden to 0700 (skip if uid == 0)
    if fs::metadata(&dot_dir).unwrap().uid() != 0 {
        let ro_codex = tmp.path().join("ro_codex_0500");
        fs::create_dir_all(&ro_codex).unwrap();
        fs::write(ro_codex.join("config.toml"), "keep = 1\n").unwrap();
        fs::set_permissions(&ro_codex, fs::Permissions::from_mode(0o500)).unwrap();
        let (code_ro, _out, _err) = run_script_headless_pipe(
            &script,
            &[
                ("HOME", tmp.path().to_str().unwrap()),
                ("CODEX_HOME", ro_codex.to_str().unwrap()),
                ("APICLOUD_API_KEY", "sk-ro-dir"),
            ],
            &[],
            "1\n",
        );
        assert_ne!(code_ro, 0, "0500 CODEX_DIR must not be silently chmodded to 0700");
        assert_eq!(
            fs::metadata(&ro_codex).unwrap().permissions().mode() & 0o777,
            0o500
        );
    }

    // 7. Dangling symlink on option 6 fails cleanly without creating target file or raw mktemp error
    let dang_dir = tmp.path().join("dang_codex");
    fs::create_dir_all(&dang_dir).unwrap();
    let dang_target = tmp.path().join("should_not_be_created.toml");
    symlink(&dang_target, dang_dir.join("config.toml")).unwrap();
    let (code_dang, _out, err_dang) = run_script_headless_pipe(
        &script,
        &[
            ("HOME", tmp.path().to_str().unwrap()),
            ("CODEX_HOME", dang_dir.to_str().unwrap()),
        ],
        &[],
        "6\n",
    );
    assert_ne!(code_dang, 0, "dangling symlink on option 6 must fail cleanly");
    assert!(!dang_target.exists(), "must not create dangling symlink target file");
    assert!(!err_dang.contains("mkstemp"), "must not emit raw mktemp error: {err_dang}");

    // 8. Option 6 on pure non-APICloud config is a true no-op (no backup created)
    let noop_dir = tmp.path().join("noop_codex");
    fs::create_dir_all(&noop_dir).unwrap();
    let pure_user = "model = \"o3\"\n[mcp_servers.fs]\ncommand = \"npx\"\n";
    fs::write(noop_dir.join("config.toml"), pure_user).unwrap();
    let (code_noop, _out, err_noop) = run_script_headless_pipe(
        &script,
        &[
            ("HOME", tmp.path().to_str().unwrap()),
            ("CODEX_HOME", noop_dir.to_str().unwrap()),
        ],
        &[],
        "6\n",
    );
    assert_eq!(code_noop, 0, "noop option 6 failed: stderr={err_noop}");
    assert_eq!(fs::read_to_string(noop_dir.join("config.toml")).unwrap(), pure_user);
    assert!(
        !noop_dir.join("config.toml.apicloud.bak").exists(),
        "noop option 6 must not create backup"
    );

    // 9. Backup rotation strict glob preserves manual config.toml.apicloud.2020-manual-keep
    let rot_dir = tmp.path().join("rot_codex");
    fs::create_dir_all(&rot_dir).unwrap();
    fs::write(rot_dir.join("config.toml"), "keep = 1\n").unwrap();
    let manual_bak = rot_dir.join("config.toml.apicloud.2020-manual-keep");
    fs::write(&manual_bak, "manual = true\n").unwrap();
    for idx in 1..=6 {
        let (code_r, _out, err_r) = run_script_headless_pipe(
            &script,
            &[
                ("HOME", tmp.path().to_str().unwrap()),
                ("CODEX_HOME", rot_dir.to_str().unwrap()),
                ("APICLOUD_API_KEY", &format!("sk-rot-{idx}")),
            ],
            &[],
            "1\n",
        );
        assert_eq!(code_r, 0, "rot {idx} failed: stderr={err_r}");
    }
    assert!(manual_bak.is_file(), "backup rotation must preserve unrelated manual backup");

    // 10. Option 6 prints backup guidance when modifying an APICloud-managed config
    let (code_o6, out_o6, err_o6) = run_script_headless_pipe(
        &script,
        &[
            ("HOME", tmp.path().to_str().unwrap()),
            ("CODEX_HOME", rot_dir.to_str().unwrap()),
        ],
        &[],
        "6\n",
    );
    assert_eq!(code_o6, 0, "opt6 guidance run failed: stderr={err_o6}");
    assert!(
        out_o6.contains("config.toml.apicloud.bak"),
        "option 6 must mention backup file location:\n{out_o6}"
    );

    // 11. SIGQUIT and SIGTERM traps restore PTY ECHO immediately
    // (Note: macOS Bash 3.2.57 defers SIGHUP while blocked inside `read -r` until EOF/newline;
    //  the EXIT/HUP trap still runs on hangup/exit.)
    for sig in ["SIGQUIT", "SIGTERM"] {
        let sig_home = tmp.path().join(format!("sig_{sig}"));
        fs::create_dir_all(&sig_home).unwrap();
        let res_sig = run_script_pty(
            &script,
            &[("HOME", sig_home.to_str().unwrap())],
            &["CODEX_HOME", "APICLOUD_API_KEY"],
            vec![
                json!({"wait": "请选择菜单项", "send": "1\n"}),
                json!({"wait": "API Key", "wait_echo_off": true, "signal": sig}),
            ],
        );
        assert_ne!(res_sig.exit_code, 0, "{sig} must exit non-zero");
        assert!(res_sig.echo_after_exit, "TTY ECHO must be restored after {sig}");
    }
}

#[test]
fn test_round2_cr_backfill_inline_comments_validator_and_warnings() {
    let tmp = TestTempDir::new("r2_cr_bf");
    let server = start_ok_mock_server();
    let script = materialize_script(tmp.path(), &server.origin(), &server.base_url());

    // 1. Inline model_providers with trailing `# comment with } brace` on write (1)
    let c_brace = tmp.path().join("c_brace");
    fs::create_dir_all(&c_brace).unwrap();
    fs::write(
        c_brace.join("config.toml"),
        "model_providers = { OpenAI = { base_url = \"https://old.example\" } } # comment with } brace\n",
    )
    .unwrap();
    let (code, stdout, stderr) = run_script_headless_pipe(
        &script,
        &[
            ("HOME", tmp.path().to_str().unwrap()),
            ("CODEX_HOME", c_brace.to_str().unwrap()),
            ("APICLOUD_API_KEY", "sk-cr-brace-01"),
        ],
        &[],
        "1\n",
    );
    assert_eq!(code, 0, "trailing brace comment write failed: stdout={stdout}\nstderr={stderr}");
    let out_brace = fs::read_to_string(c_brace.join("config.toml")).unwrap();
    assert_valid_toml_structure(&out_brace);
    assert!(!out_brace.contains("https://old.example"));
    assert!(out_brace.contains("sk-cr-brace-01"));

    // 2. Multiline inline model_providers with `# keep me` comment on restore (8)
    let c_ml_inline = tmp.path().join("c_ml_inline");
    fs::create_dir_all(&c_ml_inline).unwrap();
    fs::write(
        c_ml_inline.join("config.toml"),
        "model_providers = {\n  OpenAI = { base_url = \"https://old.example\" },\n  crs = { name = \"crs\" } # keep me\n}\n",
    )
    .unwrap();
    let (code, stdout, stderr) = run_script_headless_pipe(
        &script,
        &[
            ("HOME", tmp.path().to_str().unwrap()),
            ("CODEX_HOME", c_ml_inline.to_str().unwrap()),
        ],
        &[],
        "6\n",
    );
    assert_eq!(code, 0, "multiline inline restore failed: stdout={stdout}\nstderr={stderr}");
    let out_ml = fs::read_to_string(c_ml_inline.join("config.toml")).unwrap();
    assert_valid_toml_structure(&out_ml);
    assert!(!out_ml.contains("https://old.example"));
    assert!(
        out_ml.contains("[model_providers]\ncrs = { name = \"crs\" } # keep me"),
        "expected TOML 1.0 [model_providers] table expansion:\n{out_ml}"
    );
    assert!(
        !out_ml.contains("model_providers = {"),
        "must NOT emit multiline inline table (TOML 1.0 violation):\n{out_ml}"
    );

    // 2b. Failed restore (invalid TOML after trace match) must NOT create a stray backup
    let c_fail_bak = tmp.path().join("c_fail_bak");
    fs::create_dir_all(&c_fail_bak).unwrap();
    let invalid_traced = "model_provider = \"OpenAI\"\n[mcp_servers.a]\nx = 1\n[mcp_servers.a]\ny = 2\n";
    fs::write(c_fail_bak.join("config.toml"), invalid_traced).unwrap();
    let (code, _out, _err) = run_script_headless_pipe(
        &script,
        &[
            ("HOME", tmp.path().to_str().unwrap()),
            ("CODEX_HOME", c_fail_bak.to_str().unwrap()),
        ],
        &[],
        "6\n",
    );
    assert_ne!(code, 0, "invalid traced restore must fail closed");
    assert!(
        !c_fail_bak.join("config.toml.apicloud.bak").exists(),
        "failed restore must NOT create a stray backup"
    );
    assert_eq!(fs::read_to_string(c_fail_bak.join("config.toml")).unwrap(), invalid_traced);

    // 3. Validator cases without python3/tomllib (all must fail closed)
    let no_py_bin = tmp.path().join("bin_no_py_cr");
    fs::create_dir_all(&no_py_bin).unwrap();
    for tool in [
        "bash", "awk", "mkdir", "chmod", "cp", "rm", "mv", "mktemp", "cat", "date", "dirname",
        "readlink", "stty", "tr", "grep", "cmp", "sed", "wc", "sort", "head", "tail", "cut",
    ] {
        for base in ["/bin", "/usr/bin"] {
            let candidate = Path::new(base).join(tool);
            if candidate.exists() && !no_py_bin.join(tool).exists() {
                let _ = symlink(&candidate, no_py_bin.join(tool));
            }
        }
    }
    let bad_cases = [
        ("str_garbage", "x = \"hello\" garbage\n"),
        ("adj_str", "x = \"a\" \"b\"\n"),
        ("adj_num", "x = 123 456\n"),
        ("inline_dup_key", "x = { a = 1, a = 2 }\n"),
        ("ctrl_in_comment", "x = 1 # bad\x01comment\n"),
        ("inline_missing_comma_num", "x = { a = 1 b = 2 }\n"),
        ("inline_missing_comma_str", "x = { a = \"hi\" b = 2 }\n"),
        ("inline_missing_comma_arr", "x = { a = [1] b = 2 }\n"),
        ("inline_missing_comma_tbl", "x = { a = { c = 1 } b = 2 }\n"),
        ("inline_adj_num", "x = { a = 1 2 }\n"),
        ("inline_double_eq", "x = { a = = 1 }\n"),
        ("inline_missing_comma_ml", "x = { a = \"\"\"hi\"\"\" b = 2 }\n"),
    ];
    for (idx, (label, payload)) in bad_cases.iter().enumerate() {
        let dir = tmp.path().join(format!("cr_bad_{idx}"));
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("config.toml"), payload).unwrap();
        let (code, _out, _err) = run_script_headless_pipe(
            &script,
            &[
                ("HOME", tmp.path().to_str().unwrap()),
                ("CODEX_HOME", dir.to_str().unwrap()),
                ("APICLOUD_API_KEY", "sk-cr-bad"),
                ("PATH", no_py_bin.to_str().unwrap()),
            ],
            &[],
            "1\n",
        );
        assert_ne!(code, 0, "CR validator case '{label}' must fail closed without python3");
        assert_eq!(fs::read_to_string(dir.join("config.toml")).unwrap(), *payload);
    }

    // 3b. Valid inline tables & ISO datetime pass without python3
    let c_valid_no_py = tmp.path().join("cr_valid_no_py");
    fs::create_dir_all(&c_valid_no_py).unwrap();
    fs::write(
        c_valid_no_py.join("config.toml"),
        "dt = 2026-12-30 10:00:00Z\ntbl = { a = 1, b = { c = \"ok\" } }\n",
    )
    .unwrap();
    let (code, _out, err) = run_script_headless_pipe(
        &script,
        &[
            ("HOME", tmp.path().to_str().unwrap()),
            ("CODEX_HOME", c_valid_no_py.to_str().unwrap()),
            ("APICLOUD_API_KEY", "sk-cr-valid"),
            ("PATH", no_py_bin.to_str().unwrap()),
        ],
        &[],
        "1\n",
    );
    assert_eq!(code, 0, "valid TOML without python3 failed: stderr={err}");

    // 4. Reserved lowercase [model_providers.openai] + [model_providers.openai.http_headers] 1->1 byte-identical
    let c_res_idem = tmp.path().join("c_res_idem");
    fs::create_dir_all(&c_res_idem).unwrap();
    fs::write(
        c_res_idem.join("config.toml"),
        "[model_providers.openai]\nbase_url = \"https://res.example/v1\"\n\n[model_providers.openai.http_headers]\nX-Res = \"1\"\n",
    )
    .unwrap();
    let (c1, _o1, e1) = run_script_headless_pipe(
        &script,
        &[
            ("HOME", tmp.path().to_str().unwrap()),
            ("CODEX_HOME", c_res_idem.to_str().unwrap()),
            ("APICLOUD_API_KEY", "sk-res-idem"),
        ],
        &[],
        "1\n",
    );
    assert_eq!(c1, 0, "res idem run1 failed: stderr={e1}");
    let out1 = fs::read_to_string(c_res_idem.join("config.toml")).unwrap();
    let (c2, _o2, e2) = run_script_headless_pipe(
        &script,
        &[
            ("HOME", tmp.path().to_str().unwrap()),
            ("CODEX_HOME", c_res_idem.to_str().unwrap()),
            ("APICLOUD_API_KEY", "sk-res-idem"),
        ],
        &[],
        "1\n",
    );
    assert_eq!(c2, 0, "res idem run2 failed: stderr={e2}");
    let out2 = fs::read_to_string(c_res_idem.join("config.toml")).unwrap();
    assert_eq!(out1, out2, "reserved openai 1->1 must be byte-identical:\n---RUN1---\n{out1}\n---RUN2---\n{out2}");

    // 5. Option 6 trace detection for unicode-escaped model_provider = "Open\u0041I"
    let c_uni_trace = tmp.path().join("c_uni_trace");
    fs::create_dir_all(&c_uni_trace).unwrap();
    fs::write(
        c_uni_trace.join("config.toml"),
        "model_provider = \"Open\\u0041I\"\nmodel = \"gpt-6.3-astra\"\n",
    )
    .unwrap();
    let (code, stdout, stderr) = run_script_headless_pipe(
        &script,
        &[
            ("HOME", tmp.path().to_str().unwrap()),
            ("CODEX_HOME", c_uni_trace.to_str().unwrap()),
        ],
        &[],
        "6\n",
    );
    assert_eq!(code, 0, "unicode trace restore failed: stdout={stdout}\nstderr={stderr}");
    assert!(
        !c_uni_trace.join("config.toml").exists(),
        "unicode-escaped APICloud trace should be detected and removed cleanly"
    );

    // 6. warn_codex_conflicts detects whitespace-only name and unicode-escaped wire_api = "ch\u0061t"
    let c_warn = tmp.path().join("c_warn");
    fs::create_dir_all(&c_warn).unwrap();
    fs::write(
        c_warn.join("config.toml"),
        "[model_providers.ws_name]\nname = \"   \"\nbase_url = \"https://ws.example/v1\"\n\n[model_providers.uni_chat]\nname = \"UniChat\"\nwire_api = \"ch\\u0061t\"\n",
    )
    .unwrap();
    let (code, stdout, stderr) = run_script_headless_pipe(
        &script,
        &[
            ("HOME", tmp.path().to_str().unwrap()),
            ("CODEX_HOME", c_warn.to_str().unwrap()),
            ("APICLOUD_API_KEY", "sk-warn-check"),
        ],
        &[],
        "1\n",
    );
    assert_eq!(code, 0, "warn check failed: stdout={stdout}\nstderr={stderr}");
    let combined = format!("{stdout}\n{stderr}");
    assert!(
        combined.contains("ws_name") && combined.contains("name"),
        "expected warning for whitespace-only name in ws_name, got:\n{combined}"
    );
    assert!(
        combined.contains("uni_chat") && combined.contains("wire_api"),
        "expected warning for unicode-escaped wire_api=chat in uni_chat, got:\n{combined}"
    );
}

#[test]
fn test_round4_codex_reserved_ids_provider_errors_coexistence_and_codex_home() {
    let tmp = TestTempDir::new("r4_compat");
    let server = start_ok_mock_server();
    let script = materialize_script(tmp.path(), &server.origin(), &server.base_url());

    // 1. Reserved built-in IDs (ollama, lmstudio, amazon-bedrock, gcp) + inactive provider hard errors
    let c_res = tmp.path().join("c_res");
    fs::create_dir_all(&c_res).unwrap();
    fs::write(
        c_res.join("config.toml"),
        r#"[model_providers.ollama]
name = "LocalOllama"
base_url = "http://127.0.0.1:11434/v1"

[model_providers.lmstudio]
name = "LMStudio"
base_url = "http://127.0.0.1:1234/v1"

[model_providers.amazon-bedrock]
name = "BadBedrock"
base_url = "https://bedrock.example"

[model_providers.amazon-bedrock.aws]
region = "us-east-1"
bad_aws_field = "nope"

[model_providers.gcp]
name = "BadGcp"
project_id = "my-proj"

[model_providers.bad_wire]
name = "BadWire"
wire_api = "grpc"

[model_providers.bad_aws_non_bedrock]
name = "BadAws"
aws.region = "us-west-2"

[model_providers.bad_auth_sub]
name = "BadAuthSub"
env_key = "SOME_KEY"

[model_providers.bad_auth_sub.auth]
command = "   "

[model_providers.bad_auth_dotted]
name = "BadAuthDotted"
auth.command = ""
experimental_bearer_token = "sk-x"

[model_providers.bad_auth_inline]
name = "BadAuthInline"
auth = { command = " " }
requires_openai_auth = true
"#,
    )
    .unwrap();
    let (code, stdout, stderr) = run_script_headless_pipe(
        &script,
        &[
            ("HOME", tmp.path().to_str().unwrap()),
            ("CODEX_HOME", c_res.to_str().unwrap()),
            ("APICLOUD_API_KEY", "sk-r4-check"),
        ],
        &[],
        "1\n",
    );
    assert_eq!(code, 0, "r4 reserved/error scan failed: stdout={stdout}\nstderr={stderr}");
    let combined = format!("{stdout}\n{stderr}");
    for expected in [
        "ollama",
        "lmstudio",
        "amazon-bedrock",
        "gcp",
        "bad_wire",
        "grpc",
        "bad_aws_non_bedrock",
        "bad_auth_sub",
        "bad_auth_dotted",
        "bad_auth_inline",
        "auth.command",
    ] {
        assert!(
            combined.contains(expected),
            "expected warning mentioning '{expected}', got:\n{combined}"
        );
    }

    // 1b. Valid amazon-bedrock & gcp overrides must NOT emit reserved-override warnings
    let c_valid_cloud = tmp.path().join("c_valid_cloud");
    fs::create_dir_all(&c_valid_cloud).unwrap();
    fs::write(
        c_valid_cloud.join("config.toml"),
        r#"[model_providers.amazon-bedrock]
base_url = "https://bedrock.example"

[model_providers.amazon-bedrock.aws]
profile = "dev"
region = "us-east-1"

[model_providers.gcp]
project_id = "my-proj"
location = "us-central1"
credential_file = "/tmp/cred.json"
"#,
    )
    .unwrap();
    let (code, stdout, stderr) = run_script_headless_pipe(
        &script,
        &[
            ("HOME", tmp.path().to_str().unwrap()),
            ("CODEX_HOME", c_valid_cloud.to_str().unwrap()),
            ("APICLOUD_API_KEY", "sk-r4-cloud-ok"),
        ],
        &[],
        "1\n",
    );
    assert_eq!(code, 0, "valid cloud overrides failed: stdout={stdout}\nstderr={stderr}");
    let cloud_out = format!("{stdout}\n{stderr}");
    assert!(
        !cloud_out.contains("amazon-bedrock") && !cloud_out.contains("gcp"),
        "valid bedrock/gcp overrides must NOT warn, got:\n{cloud_out}"
    );

    // 2. Coexistence diagnostics: matching vs mismatching forced_login_method, forced_chatgpt_workspace_id, model_instructions_file
    let c_match = tmp.path().join("c_match");
    fs::create_dir_all(&c_match).unwrap();
    fs::write(c_match.join("auth.json"), r#"{"tokens":{"access_token":"tok"}}"#).unwrap();
    fs::write(
        c_match.join("config.toml"),
        "forced_login_method = \"chatgpt\"\nforced_chatgpt_workspace_id = \"ws_abc\"\nmodel_instructions_file = \"/tmp/instr.md\"\n",
    )
    .unwrap();
    let (code, stdout, stderr) = run_script_headless_pipe(
        &script,
        &[
            ("HOME", tmp.path().to_str().unwrap()),
            ("CODEX_HOME", c_match.to_str().unwrap()),
            ("APICLOUD_API_KEY", "sk-r4-match"),
        ],
        &[],
        "1\n",
    );
    assert_eq!(code, 0, "coexistence match failed: stderr={stderr}");
    let match_out = format!("{stdout}\n{stderr}");
    assert!(
        match_out.contains("forced_chatgpt_workspace_id"),
        "expected forced_chatgpt_workspace_id warning, got:\n{match_out}"
    );
    assert!(
        match_out.contains("model_instructions_file") && match_out.contains("base_instructions"),
        "expected model_instructions_file info note, got:\n{match_out}"
    );
    assert!(
        match_out.contains("forced_login_method") && !match_out.contains("与 auth.json 不匹配"),
        "matching forced_login_method must not emit mismatch warning, got:\n{match_out}"
    );
    assert!(
        !match_out.contains("tok"),
        "auth.json secret token must never appear in output"
    );

    let c_mismatch = tmp.path().join("c_mismatch");
    fs::create_dir_all(&c_mismatch).unwrap();
    fs::write(c_mismatch.join("auth.json"), r#"{"tokens":{"access_token":"tok-secret"}}"#).unwrap();
    fs::write(c_mismatch.join("config.toml"), "forced_login_method = \"api\"\n").unwrap();
    let (code, stdout, stderr) = run_script_headless_pipe(
        &script,
        &[
            ("HOME", tmp.path().to_str().unwrap()),
            ("CODEX_HOME", c_mismatch.to_str().unwrap()),
            ("APICLOUD_API_KEY", "sk-r4-mismatch"),
        ],
        &[],
        "1\n",
    );
    assert_eq!(code, 0, "coexistence mismatch failed: stderr={stderr}");
    let mismatch_out = format!("{stdout}\n{stderr}");
    assert!(
        mismatch_out.contains("WARN") && mismatch_out.contains("forced_login_method") && mismatch_out.contains("auth.json"),
        "mismatching forced_login_method must emit strong WARN, got:\n{mismatch_out}"
    );
    assert!(!mismatch_out.contains("tok-secret"), "auth.json secret must never leak");

    // 3. Inline-table model_providers with reserved lowercase openai mentions reserved built-in ID
    let c_inline_oi = tmp.path().join("c_inline_oi");
    fs::create_dir_all(&c_inline_oi).unwrap();
    fs::write(
        c_inline_oi.join("config.toml"),
        "model_providers = { openai = { base_url = \"https://r.example/v1\" }, other = { name = \"other\" } }\n",
    )
    .unwrap();
    let (code, stdout, stderr) = run_script_headless_pipe(
        &script,
        &[
            ("HOME", tmp.path().to_str().unwrap()),
            ("CODEX_HOME", c_inline_oi.to_str().unwrap()),
            ("APICLOUD_API_KEY", "sk-r4-inline"),
        ],
        &[],
        "1\n",
    );
    assert_ne!(code, 0, "inline mixed openai must fail closed");
    let inline_err = format!("{stdout}\n{stderr}");
    assert!(
        inline_err.contains("openai") && inline_err.contains("保留"),
        "inline error should mention lowercase openai is reserved, got:\n{inline_err}"
    );

    // 4. CODEX_HOME leading/trailing whitespace rejected; HOME="/" + CODEX_HOME="~/foo" avoids //foo
    for bad_codex_home in ["~ ", " ~", "  /tmp/padded  ", "/tmp/padded "] {
        let (code, _out, _err) = run_script_headless_pipe(
            &script,
            &[
                ("HOME", tmp.path().to_str().unwrap()),
                ("CODEX_HOME", bad_codex_home),
                ("APICLOUD_API_KEY", "sk-r4-ws"),
            ],
            &[],
            "1\n",
        );
        assert_ne!(code, 0, "CODEX_HOME {:?} with leading/trailing space must be rejected", bad_codex_home);
    }

    if fs::metadata(tmp.path()).unwrap().uid() != 0 {
        let (code, stdout, stderr) = run_script_headless_pipe(
            &script,
            &[
                ("HOME", "/"),
                ("CODEX_HOME", "~/apicloud_no_double_slash_probe"),
                ("APICLOUD_API_KEY", "sk-r4-root"),
            ],
            &[],
            "1\n",
        );
        assert_ne!(code, 0, "writing to /apicloud_no_double_slash_probe as non-root must fail");
        let root_out = format!("{stdout}\n{stderr}");
        assert!(
            !root_out.contains("//apicloud_no_double_slash_probe"),
            "HOME=/ + CODEX_HOME=~/... must not emit double leading slash, got:\n{root_out}"
        );
    }
}

#[test]
fn test_round6_toml_nul_esc_arrays_scalars_unquoted_hash_and_auth_cmd() {
    let tmp = TestTempDir::new("r6_toml");
    let server = start_ok_mock_server();
    let script = materialize_script(tmp.path(), &server.origin(), &server.base_url());

    // Build python3-less PATH to exercise pure-awk validator directly
    let no_py_bin = tmp.path().join("bin_no_py_r6");
    fs::create_dir_all(&no_py_bin).unwrap();
    for tool in [
        "bash", "awk", "mkdir", "chmod", "cp", "rm", "mv", "mktemp", "cat", "date", "dirname",
        "readlink", "stty", "tr", "grep", "cmp", "sed", "wc", "sort", "head", "tail", "cut",
    ] {
        for base in ["/bin", "/usr/bin"] {
            let candidate = Path::new(base).join(tool);
            if candidate.exists() && !no_py_bin.join(tool).exists() {
                let _ = symlink(&candidate, no_py_bin.join(tool));
            }
        }
    }

    // 1. Valid TOML 1.0 \u0000 / \U00000000 escapes pass syntax validation (without python3)
    let c_nul_esc = tmp.path().join("c_nul_esc");
    fs::create_dir_all(&c_nul_esc).unwrap();
    fs::write(
        c_nul_esc.join("config.toml"),
        "s1 = \"a\\u0000b\"\ns2 = \"c\\U00000000d\"\ns3 = \"\"\"e\\u0000f\"\"\"\n",
    )
    .unwrap();
    let (code, _out, err) = run_script_headless_pipe(
        &script,
        &[
            ("HOME", tmp.path().to_str().unwrap()),
            ("CODEX_HOME", c_nul_esc.to_str().unwrap()),
            ("APICLOUD_API_KEY", "sk-r6-nul-esc"),
            ("PATH", no_py_bin.to_str().unwrap()),
        ],
        &[],
        "1\n",
    );
    assert_eq!(code, 0, "valid \\u0000 escape in TOML string must pass: stderr={err}");

    // 1b. detect_existing_key must STILL reject \u0000 in API key
    let c_nul_key = tmp.path().join("c_nul_key");
    fs::create_dir_all(&c_nul_key).unwrap();
    fs::write(
        c_nul_key.join("config.toml"),
        "[model_providers.OpenAI]\nexperimental_bearer_token = \"sk-bad\\u0000key\"\n",
    )
    .unwrap();
    let res_nul_key = run_script_pty(
        &script,
        &[
            ("HOME", tmp.path().to_str().unwrap()),
            ("CODEX_HOME", c_nul_key.to_str().unwrap()),
        ],
        &["APICLOUD_API_KEY"],
        vec![
            json!({"wait": "请选择菜单项", "send": "1\n"}),
            json!({"wait": "请输入 APICloud API Key (sk-...", "send": "\n"}),
            json!({"wait": "第 2/3 次尝试", "send": "\n"}),
            json!({"wait": "第 3/3 次尝试", "send": "\n"}),
        ],
    );
    assert_ne!(res_nul_key.exit_code, 0, "\\u0000 in API key must NOT be reused");
    assert!(!res_nul_key.output.contains("直接回车沿用当前"));

    // 2. Repeated [[array_of_tables]] with descendant [[a.b]] passes validation
    for (idx, payload) in [
        "[[a]]\n[[a.b]]\nx = 1\n[[a]]\nb = 2\n",
        "[[a]]\n[[a.b]]\nx = 1\n[[a]]\n[a.b]\ny = 2\n",
    ]
    .iter()
    .enumerate()
    {
        let dir = tmp.path().join(format!("c_aot_{idx}"));
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("config.toml"), payload).unwrap();
        let (code, _out, err) = run_script_headless_pipe(
            &script,
            &[
                ("HOME", tmp.path().to_str().unwrap()),
                ("CODEX_HOME", dir.to_str().unwrap()),
                ("APICLOUD_API_KEY", "sk-r6-aot"),
                ("PATH", no_py_bin.to_str().unwrap()),
            ],
            &[],
            "1\n",
        );
        assert_eq!(code, 0, "repeated [[a]] case {idx} failed: stderr={err}");
    }

    // 3. Inline model_providers with `#` inside quoted URL stays single-line TOML 1.0 on restore (8)
    let c_hash_url = tmp.path().join("c_hash_url");
    fs::create_dir_all(&c_hash_url).unwrap();
    fs::write(
        c_hash_url.join("config.toml"),
        "model_providers = { OpenAI = { base_url = \"https://old\" }, other = { url = \"https://x/#frag\" } }\n",
    )
    .unwrap();
    let (code, _out, err) = run_script_headless_pipe(
        &script,
        &[
            ("HOME", tmp.path().to_str().unwrap()),
            ("CODEX_HOME", c_hash_url.to_str().unwrap()),
        ],
        &[],
        "6\n",
    );
    assert_eq!(code, 0, "quoted #frag restore failed: stderr={err}");
    let restored = fs::read_to_string(c_hash_url.join("config.toml")).unwrap();
    assert_eq!(
        restored.trim(),
        "model_providers = { other = { url = \"https://x/#frag\" } }",
        "quoted # must NOT force multiline inline table:\n{restored}"
    );

    // 4. Pure-awk validator rejects dotted subtable extension, bad array commas, invalid bare scalars
    let invalid_cases = [
        ("dotted_ext_tbl", "[a.b]\nx = 1\n[a]\nb.y = 2\n"),
        ("dotted_ext_arr", "[[a.b]]\nx = 1\n[a]\nb.y = 2\n"),
        ("arr_no_comma_num", "a = [1 2]\n"),
        ("arr_no_comma_str", "a = [\"a\" \"b\"]\n"),
        ("arr_double_comma", "a = [1,, 2]\n"),
        ("arr_leading_comma", "a = [, 1]\n"),
        ("arr_no_comma_arr", "a = [[1] [2]]\n"),
        ("arr_no_comma_tbl", "a = [{x=1} {y=2}]\n"),
        ("scalar_bare_word", "a = not_a_value\n"),
        ("scalar_num_alpha", "a = 123abc\n"),
        ("scalar_truee", "a = truee\n"),
        ("scalar_bad_hex", "a = 0xZZZ\n"),
        ("scalar_double_dot", "a = 1..2\n"),
        ("scalar_leading_zero", "a = 0123\n"),
        ("scalar_plus_expr", "a = 1+2\n"),
        ("scalar_in_inline", "a = { x = foo }\n"),
        ("scalar_in_arr", "a = [foo]\n"),
        ("scalar_trailing_us", "a = 1_\n"),
        ("scalar_double_us", "a = 1__0\n"),
    ];
    for (idx, (label, payload)) in invalid_cases.iter().enumerate() {
        let dir = tmp.path().join(format!("r6_bad_{idx}"));
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("config.toml"), payload).unwrap();
        let (code, _out, _err) = run_script_headless_pipe(
            &script,
            &[
                ("HOME", tmp.path().to_str().unwrap()),
                ("CODEX_HOME", dir.to_str().unwrap()),
                ("APICLOUD_API_KEY", "sk-r6-bad"),
                ("PATH", no_py_bin.to_str().unwrap()),
            ],
            &[],
            "1\n",
        );
        assert_ne!(code, 0, "pure-awk case '{label}' must fail closed");
    }

    // 4b. Valid TOML 1.0 cases pass pure-awk validator
    let c_valid_r6 = tmp.path().join("r6_valid");
    fs::create_dir_all(&c_valid_r6).unwrap();
    fs::write(
        c_valid_r6.join("config.toml"),
        r#"b1 = true
b2 = false
f1 = inf
f2 = nan
h1 = 0xDEAD_BEEF
o1 = 0o755
bin1 = 0b1010
n1 = 1_000_000
e1 = 1e10
d1 = 2026-12-30T10:00:00Z
a0 = []
a1 = [1, 2,]
a2 = [[1], [2,]]

[a.b]
x = 1

[a]
c.d = 2
"#,
    )
    .unwrap();
    let (code, _out, err) = run_script_headless_pipe(
        &script,
        &[
            ("HOME", tmp.path().to_str().unwrap()),
            ("CODEX_HOME", c_valid_r6.to_str().unwrap()),
            ("APICLOUD_API_KEY", "sk-r6-valid"),
            ("PATH", no_py_bin.to_str().unwrap()),
        ],
        &[],
        "1\n",
    );
    assert_eq!(code, 0, "valid TOML 1.0 scalars/arrays/sibling dotted failed: stderr={err}");

    // 5. warn_codex_conflicts check_inline_auth_cmd: unicode-escaped key & TOML 1.0 multiline command string, no false positive
    let c_auth_warn = tmp.path().join("c_auth_warn");
    fs::create_dir_all(&c_auth_warn).unwrap();
    fs::write(
        c_auth_warn.join("config.toml"),
        r#"[model_providers.uni_auth]
name = "UniAuth"
auth = { "comm\u0061nd" = "" }

[model_providers.ml_auth]
name = "MlAuth"

[model_providers.ml_auth.auth]
command = """   """

[model_providers.good_auth]
name = "GoodAuth"
auth = { args = ["command = ''"], command = "/bin/true" }
"#,
    )
    .unwrap();
    let (code, stdout, stderr) = run_script_headless_pipe(
        &script,
        &[
            ("HOME", tmp.path().to_str().unwrap()),
            ("CODEX_HOME", c_auth_warn.to_str().unwrap()),
            ("APICLOUD_API_KEY", "sk-r6-auth"),
        ],
        &[],
        "1\n",
    );
    assert_eq!(code, 0, "inline auth warn test failed: stdout={stdout}\nstderr={stderr}");
    let auth_out = format!("{stdout}\n{stderr}");
    assert!(auth_out.contains("uni_auth"), "expected warning for uni_auth:\n{auth_out}");
    assert!(auth_out.contains("ml_auth"), "expected warning for ml_auth:\n{auth_out}");
    assert!(
        !auth_out.contains("good_auth"),
        "good_auth must NOT trigger false-positive warning:\n{auth_out}"
    );

    // 5b. Multiline inline table (illegal in TOML 1.0 / Python 3.12 tomllib) must be rejected
    let c_ml_inline_bad = tmp.path().join("c_ml_inline_bad");
    fs::create_dir_all(&c_ml_inline_bad).unwrap();
    fs::write(
        c_ml_inline_bad.join("config.toml"),
        "[model_providers.bad_ml]\nname = \"BadMl\"\nauth = {\n  command = \"   \"\n}\n",
    )
    .unwrap();
    let (bad_code, _bad_out, _bad_err) = run_script_headless_pipe(
        &script,
        &[
            ("HOME", tmp.path().to_str().unwrap()),
            ("CODEX_HOME", c_ml_inline_bad.to_str().unwrap()),
            ("APICLOUD_API_KEY", "sk-r6-ml-bad"),
            ("PATH", no_py_bin.to_str().unwrap()),
        ],
        &[],
        "1\n",
    );
    assert_ne!(
        bad_code, 0,
        "multiline inline table must be rejected to match TOML 1.0 / Python 3.12 tomllib"
    );

    // 5c. Round 12 inline-table comment/multiline-string boundaries (under no_py_bin)
    for (label, payload) in [
        ("comment_in_inline", "a = { k = 1 # c\n}\n"),
        ("nl_after_ml_in_inline", "a = { k = \"\"\"\nhello\n\"\"\"\n}\n"),
    ] {
        let dir = tmp.path().join(format!("r12_bad_{label}"));
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("config.toml"), payload).unwrap();
        let (rc, _out, _err) = run_script_headless_pipe(
            &script,
            &[
                ("HOME", tmp.path().to_str().unwrap()),
                ("CODEX_HOME", dir.to_str().unwrap()),
                ("APICLOUD_API_KEY", "sk-r12-bad"),
                ("PATH", no_py_bin.to_str().unwrap()),
            ],
            &[],
            "1\n",
        );
        assert_ne!(rc, 0, "round 12 invalid inline case '{label}' must fail closed");
    }

    let c_r12_ok = tmp.path().join("r12_ok_ml_str_in_inline");
    fs::create_dir_all(&c_r12_ok).unwrap();
    fs::write(
        c_r12_ok.join("config.toml"),
        "a = { k = \"\"\"\nhello\n\"\"\" }\nb = { k = '''\nworld\n''' }\n",
    )
    .unwrap();
    let (rc, _out, err) = run_script_headless_pipe(
        &script,
        &[
            ("HOME", tmp.path().to_str().unwrap()),
            ("CODEX_HOME", c_r12_ok.to_str().unwrap()),
            ("APICLOUD_API_KEY", "sk-r12-ok"),
            ("PATH", no_py_bin.to_str().unwrap()),
        ],
        &[],
        "1\n",
    );
    assert_eq!(rc, 0, "valid multiline string inside single-line inline table must pass: stderr={err}");

    let c_r12_restore = tmp.path().join("r12_restore_ml_str");
    fs::create_dir_all(&c_r12_restore).unwrap();
    fs::write(
        c_r12_restore.join("config.toml"),
        "model_providers = { OpenAI = { base_url = \"https://old\" }, other = { note = \"\"\"\nhello\n\"\"\" } }\n",
    )
    .unwrap();
    let (rc, _out, err) = run_script_headless_pipe(
        &script,
        &[
            ("HOME", tmp.path().to_str().unwrap()),
            ("CODEX_HOME", c_r12_restore.to_str().unwrap()),
            ("PATH", no_py_bin.to_str().unwrap()),
        ],
        &[],
        "6\n",
    );
    assert_eq!(rc, 0, "r12 restore multiline string entry failed: stderr={err}");
    let r12_out = fs::read_to_string(c_r12_restore.join("config.toml")).unwrap();
    assert!(
        r12_out.contains("[model_providers]\nother = { note = \"\"\"\nhello\n\"\"\" }"),
        "expected TOML 1.0 [model_providers] expansion:\n{r12_out}"
    );
}

struct MockRouterServer {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl MockRouterServer {
    fn start<F>(handler: F) -> Self
    where
        F: Fn(&str, Option<&str>) -> (&'static str, &'static str, Vec<u8>) + Send + Sync + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock router server");
        let addr = listener.local_addr().expect("local_addr");
        let stop = Arc::new(AtomicBool::new(false));
        let stop_clone = Arc::clone(&stop);
        let handler = Arc::new(handler);
        let handle = thread::spawn(move || {
            while let Ok((mut stream, _)) = listener.accept() {
                if stop_clone.load(Ordering::Relaxed) {
                    break;
                }
                if let Some(req) = read_http_request(&mut stream) {
                    let path = req
                        .request_line
                        .split_whitespace()
                        .nth(1)
                        .unwrap_or("/");
                    let auth = req.headers.get("authorization").map(String::as_str);
                    let (status, ct, body) = handler(path, auth);
                    let head = format!(
                        "HTTP/1.1 {status}\r\nContent-Type: {ct}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = stream.write_all(head.as_bytes());
                    let _ = stream.write_all(&body);
                    let _ = stream.flush();
                }
            }
        });
        Self {
            addr,
            stop,
            handle: Some(handle),
        }
    }

    fn origin(&self) -> String {
        format!("http://{}", self.addr)
    }

    fn base_url(&self) -> String {
        format!("http://{}/v1", self.addr)
    }
}

impl Drop for MockRouterServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        let _ = TcpStream::connect(self.addr);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

#[test]
fn test_round7_validate_connection_catalog_probe_and_key_ux() {
    let tmp = TestTempDir::new("r7_probe_ux");

    // 1. Strict /v1/models 200 JSON validation (both with python3 and without python3)
    let no_py_bin = tmp.path().join("bin_no_py_r7");
    fs::create_dir_all(&no_py_bin).unwrap();
    for tool in [
        "bash", "awk", "mkdir", "chmod", "cp", "rm", "mv", "mktemp", "cat", "date", "dirname",
        "readlink", "stty", "tr", "grep", "cmp", "sed", "wc", "sort", "head", "tail", "cut",
        "curl", "gzip",
    ] {
        for base in ["/bin", "/usr/bin"] {
            let candidate = Path::new(base).join(tool);
            if candidate.exists() && !no_py_bin.join(tool).exists() {
                let _ = symlink(&candidate, no_py_bin.join(tool));
            }
        }
    }

    let json_parity_cases = [
        ("empty_data", r#"{"object":"list","data":[]}"#, false, "模型列表为空"),
        ("empty_models", r#"{"models":[]}"#, false, "模型列表为空"),
        ("error_data_null", r#"{"error":{"message":"bad"},"data":null}"#, false, "非预期模型 JSON"),
        ("error_obj_with_data", r#"{"error":{"message":"bad"},"data":[{"id":"x"}]}"#, false, "非预期模型 JSON"),
        ("error_empty_arr_with_data", r#"{"error":[],"data":[{"id":"x"}]}"#, true, "连通性校验通过"),
        ("nested_empty_models_in_data", r#"{"data":[{"id":"a","models":[]}]}"#, true, "连通性校验通过"),
        ("error_zero_with_data", r#"{"error":0,"data":[{"id":"x"}]}"#, false, "非预期模型 JSON"),
        ("error_false_with_data", r#"{"error":false,"data":[{"id":"x"}]}"#, true, "连通性校验通过"),
    ];
    for (idx, (label, body, expect_ok, expected)) in json_parity_cases.iter().enumerate() {
        let srv = MockHttpServer::start("200 OK", "application/json", body);
        let script = materialize_script(tmp.path(), &srv.origin(), &srv.base_url());
        for (mode, path_env) in [
            ("with_py", "/usr/bin:/bin:/usr/sbin:/sbin"),
            ("no_py", no_py_bin.to_str().unwrap()),
        ] {
            let dir = tmp.path().join(format!("json_{idx}_{mode}"));
            fs::create_dir_all(&dir).unwrap();
            let (code, stdout, stderr) = run_script_headless_pipe(
                &script,
                &[
                    ("HOME", tmp.path().to_str().unwrap()),
                    ("CODEX_HOME", dir.to_str().unwrap()),
                    ("APICLOUD_API_KEY", "sk-r7-json-check"),
                    ("PATH", path_env),
                ],
                &[],
                "1\n",
            );
            assert_eq!(code, 0, "{label}/{mode} failed: stderr={stderr}");
            assert_eq!(
                stdout.contains("连通性校验通过"),
                *expect_ok,
                "{label}/{mode} ok mismatch (expect_ok={expect_ok}):\n{stdout}"
            );
            assert!(
                stdout.contains(expected),
                "{label}/{mode} expected '{expected}', got:\n{stdout}"
            );
        }
    }

    // 2. Specific HTTP 404/500/502/503/504 warnings + curl_rc=63 (>5MB response)
    for (idx, (status, expected)) in [
        ("404 Not Found", "HTTP 404"),
        ("500 Internal Server Error", "HTTP 500"),
        ("502 Bad Gateway", "HTTP 502"),
        ("503 Service Unavailable", "HTTP 503"),
        ("504 Gateway Timeout", "HTTP 504"),
    ]
    .iter()
    .enumerate()
    {
        let srv = MockHttpServer::start(status, "application/json", r#"{"error":"x"}"#);
        let script = materialize_script(tmp.path(), &srv.origin(), &srv.base_url());
        let dir = tmp.path().join(format!("http_err_{idx}"));
        let (code, stdout, _err) = run_script_headless_pipe(
            &script,
            &[
                ("HOME", tmp.path().to_str().unwrap()),
                ("CODEX_HOME", dir.to_str().unwrap()),
                ("APICLOUD_API_KEY", "sk-r7-http"),
            ],
            &[],
            "1\n",
        );
        assert_eq!(code, 0);
        assert!(stdout.contains(expected), "expected {expected}, got:\n{stdout}");
    }

    {
        let srv = MockRouterServer::start(|_path, _auth| {
            ("200 OK", "application/json", vec![b'x'; 5_500_000])
        });
        let script = materialize_script(tmp.path(), &srv.origin(), &srv.base_url());
        let dir = tmp.path().join("over_5mb");
        let (code, stdout, _err) = run_script_headless_pipe(
            &script,
            &[
                ("HOME", tmp.path().to_str().unwrap()),
                ("CODEX_HOME", dir.to_str().unwrap()),
                ("APICLOUD_API_KEY", "sk-r7-big"),
            ],
            &[],
            "1\n",
        );
        assert_eq!(code, 0);
        assert!(
            stdout.contains("5 MB"),
            "curl_rc=63 >5MB must emit 5 MB limit warning, got:\n{stdout}"
        );
    }

    // 3. /backend-api/codex/models catalog probe matrix
    let catalog_cases: [(&str, &'static str, &'static str, &'static str, &str); 5] = [
        (
            "ok",
            "200 OK",
            "application/json",
            r#"{"models":[{"slug":"gpt-6.3-astra"}]}"#,
            "实时模型目录校验通过",
        ),
        ("empty", "200 OK", "application/json", r#"{"models":[]}"#, "返回空列表 []"),
        (
            "wrong_shape",
            "200 OK",
            "application/json",
            r#"{"object":"list","data":[{"id":"gpt-6.3-astra"}]}"#,
            "返回结构异常",
        ),
        ("not_found", "404 Not Found", "application/json", r#"{"error":"nf"}"#, "HTTP 404"),
        (
            "html",
            "200 OK",
            "text/html",
            "<html>login</html>",
            "非 JSON 响应",
        ),
    ];
    for (label, cat_status, cat_ct, cat_body, expected) in catalog_cases {
        let srv = MockRouterServer::start(move |path, _auth| {
            if path.starts_with("/v1/models") {
                (
                    "200 OK",
                    "application/json",
                    br#"{"object":"list","data":[{"id":"gpt-6.3-astra"}]}"#.to_vec(),
                )
            } else {
                (cat_status, cat_ct, cat_body.as_bytes().to_vec())
            }
        });
        let script = materialize_script(tmp.path(), &srv.origin(), &srv.base_url());
        let dir = tmp.path().join(format!("cat_{label}"));
        let (code, stdout, err) = run_script_headless_pipe(
            &script,
            &[
                ("HOME", tmp.path().to_str().unwrap()),
                ("CODEX_HOME", dir.to_str().unwrap()),
                ("APICLOUD_API_KEY", "sk-r7-cat"),
            ],
            &[],
            "1\n",
        );
        assert_eq!(code, 0, "catalog {label} failed: stderr={err}");
        assert!(stdout.contains("连通性校验通过 (HTTP 200 JSON)"));
        assert!(
            stdout.contains(expected),
            "catalog {label} expected '{expected}', got:\n{stdout}"
        );
    }

    // 4. Key UX: short key masking, placeholder rejection, Bearer prefix hint, menu status, 401 retry
    let srv_auth = MockRouterServer::start(|path, auth| {
        if auth != Some("Bearer sk-valid-retry-key-01") {
            return (
                "401 Unauthorized",
                "application/json",
                br#"{"error":"unauthorized"}"#.to_vec(),
            );
        }
        if path.starts_with("/v1/models") {
            (
                "200 OK",
                "application/json",
                br#"{"object":"list","data":[{"id":"gpt-6.3-astra"}]}"#.to_vec(),
            )
        } else {
            (
                "200 OK",
                "application/json",
                br#"{"models":[{"slug":"gpt-6.3-astra"}]}"#.to_vec(),
            )
        }
    });
    let script_auth = materialize_script(tmp.path(), &srv_auth.origin(), &srv_auth.base_url());
    let c_ux = tmp.path().join("c_ux");
    fs::create_dir_all(&c_ux).unwrap();

    // Short key `sk-12` (len 5) must mask as `***` and never print `sk-12`
    let (code, stdout, _err) = run_script_headless_pipe(
        &script_auth,
        &[
            ("HOME", tmp.path().to_str().unwrap()),
            ("CODEX_HOME", c_ux.to_str().unwrap()),
            ("APICLOUD_API_KEY", "sk-12"),
        ],
        &[],
        "1\n",
    );
    assert_eq!(code, 0);
    assert!(stdout.contains("(***)"), "short key must mask to (***), got:\n{stdout}");
    assert!(!stdout.contains("sk-12"), "short key must never leak in output:\n{stdout}");

    // Placeholder rejected in APICLOUD_API_KEY env var
    let (code, stdout, stderr) = run_script_headless_pipe(
        &script_auth,
        &[
            ("HOME", tmp.path().to_str().unwrap()),
            ("CODEX_HOME", c_ux.to_str().unwrap()),
            ("APICLOUD_API_KEY", "sk-your-apicloud-key"),
        ],
        &[],
        "1\n",
    );
    assert_ne!(code, 0, "placeholder env key must fail");
    assert!(format!("{stdout}\n{stderr}").contains("sk-your-apicloud-key"));

    // Bearer prefix hint
    let (code, stdout, stderr) = run_script_headless_pipe(
        &script_auth,
        &[
            ("HOME", tmp.path().to_str().unwrap()),
            ("CODEX_HOME", c_ux.to_str().unwrap()),
            ("APICLOUD_API_KEY", "Bearer sk-abc12345"),
        ],
        &[],
        "1\n",
    );
    assert_ne!(code, 0, "Bearer-prefixed key must fail");
    assert!(
        format!("{stdout}\n{stderr}").contains("Bearer "),
        "expected Bearer prefix hint, got:\n{stdout}\n{stderr}"
    );

    // Menu shows current configured model + interactive 401 retry succeeds with valid key
    let res_retry_401 = run_script_pty(
        &script_auth,
        &[
            ("HOME", tmp.path().to_str().unwrap()),
            ("CODEX_HOME", c_ux.to_str().unwrap()),
        ],
        &["APICLOUD_API_KEY"],
        vec![
            json!({"wait": "当前配置: APICloud (gpt-6.3-astra)", "send": "1\n"}),
            json!({"wait": "直接回车沿用当前 ***", "send": "sk-wrong-key-999\n"}),
            json!({"wait": "是否立即重新输入", "send": "y\n"}),
            json!({"wait": "请输入 APICloud API Key (sk-...", "send": "sk-valid-retry-key-01\n"}),
        ],
    );
    assert_eq!(
        res_retry_401.exit_code, 0,
        "interactive 401 retry failed:\n{}",
        res_retry_401.output
    );
    assert!(
        res_retry_401.output.contains("连通性校验通过 (HTTP 200 JSON)")
            && res_retry_401.output.contains("实时模型目录校验通过"),
        "expected retry to succeed with both probes:\n{}",
        res_retry_401.output
    );
    let final_cfg = fs::read_to_string(c_ux.join("config.toml")).unwrap();
    assert!(final_cfg.contains("experimental_bearer_token = \"sk-valid-retry-key-01\""));
}

#[test]
fn test_round10_gzip_bomb_json_rfc8259_parity_and_redteam_polish() {
    let tmp = TestTempDir::new("r10_rt");

    let no_py_bin = tmp.path().join("bin_no_py_r10");
    fs::create_dir_all(&no_py_bin).unwrap();
    for tool in [
        "bash", "awk", "mkdir", "chmod", "cp", "rm", "mv", "mktemp", "cat", "date", "dirname",
        "readlink", "stty", "tr", "grep", "cmp", "sed", "wc", "sort", "head", "tail", "cut",
        "curl", "gzip",
    ] {
        for base in ["/bin", "/usr/bin"] {
            let candidate = Path::new(base).join(tool);
            if candidate.exists() && !no_py_bin.join(tool).exists() {
                let _ = symlink(&candidate, no_py_bin.join(tool));
            }
        }
    }

    // Helper: create a tiny high-ratio gzip bomb payload that decompresses to ~10 MB JSON
    let gz_out = Command::new("python3")
        .args([
            "-c",
            "import gzip, sys; payload = b'{\"object\":\"list\",\"data\":[{\"id\":\"' + (b'a'*10500000) + b'\"}]}'; sys.stdout.buffer.write(gzip.compress(payload))",
        ])
        .output()
        .expect("generate gzip bomb payload");
    assert!(gz_out.status.success());
    let gz_bytes = gz_out.stdout;
    assert!(gz_bytes.len() < 100_000, "compressed payload must be tiny");

    // 1. Gzip bomb (~10 MB decompressed) bounded cleanly on BOTH /v1/models and /backend-api/codex/models
    let send_gz_server = |on_catalog_only: bool| {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind gz server");
        let addr = listener.local_addr().expect("local_addr");
        let stop = Arc::new(AtomicBool::new(false));
        let stop_clone = Arc::clone(&stop);
        let gz = gz_bytes.clone();
        let handle = thread::spawn(move || {
            while let Ok((mut stream, _)) = listener.accept() {
                if stop_clone.load(Ordering::Relaxed) {
                    break;
                }
                if let Some(req) = read_http_request(&mut stream) {
                    let path = req.request_line.split_whitespace().nth(1).unwrap_or("/");
                    if on_catalog_only && path.starts_with("/v1/models") {
                        let body = br#"{"object":"list","data":[{"id":"gpt-6.3-astra"}]}"#;
                        let head = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            body.len()
                        );
                        let _ = stream.write_all(head.as_bytes());
                        let _ = stream.write_all(body);
                    } else {
                        let head = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Encoding: gzip\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            gz.len()
                        );
                        let _ = stream.write_all(head.as_bytes());
                        let _ = stream.write_all(&gz);
                    }
                    let _ = stream.flush();
                }
            }
        });
        (addr, stop, handle)
    };

    for (label, catalog_only) in [("v1_models", false), ("catalog", true)] {
        let (addr, stop, handle) = send_gz_server(catalog_only);
        let origin = format!("http://{addr}");
        let base = format!("http://{addr}/v1");
        let script = materialize_script(tmp.path(), &origin, &base);
        for (mode, path_env) in [
            ("with_py", "/usr/bin:/bin:/usr/sbin:/sbin"),
            ("no_py", no_py_bin.to_str().unwrap()),
        ] {
            let dir = tmp.path().join(format!("gz_{label}_{mode}"));
            fs::create_dir_all(&dir).unwrap();
            let (code, stdout, err) = run_script_headless_pipe(
                &script,
                &[
                    ("HOME", tmp.path().to_str().unwrap()),
                    ("CODEX_HOME", dir.to_str().unwrap()),
                    ("APICLOUD_API_KEY", "sk-r10-gz"),
                    ("PATH", path_env),
                ],
                &[],
                "1\n",
            );
            assert_eq!(code, 0, "gz {label}/{mode} failed: stderr={err}");
            assert!(
                stdout.contains("5 MB"),
                "gz {label}/{mode} must reject >5 MB decompressed payload:\n{stdout}"
            );
            if !catalog_only {
                assert!(
                    !stdout.contains("连通性校验通过"),
                    "gz {label}/{mode} must NOT false-pass:\n{stdout}"
                );
            } else {
                assert!(
                    !stdout.contains("实时模型目录校验通过"),
                    "gz {label}/{mode} must NOT false-pass catalog:\n{stdout}"
                );
            }
        }
        stop.store(true, Ordering::Relaxed);
        let _ = TcpStream::connect(addr);
        let _ = handle.join();
    }

    // 2. RFC 8259 JSON parity matrix (with_py vs no_py) including raw NUL bytes
    let raw_cases: [(&str, &[u8], bool); 10] = [
        ("nul_trailing", b"{\"data\":[{\"id\":\"x\"}]}\0junk", false),
        (
            "esc_error_key",
            br#"{"\u0065rror":{"message":"bad"},"data":[{"id":"x"}]}"#,
            false,
        ),
        ("esc_data_key", br#"{"\u0064ata":[{"id":"x"}]}"#, true),
        (
            "trailing_comma_obj",
            br#"{"data":[{"id":"x"}],}"#,
            false,
        ),
        (
            "trailing_comma_arr",
            br#"{"data":[{"id":"x"},]}"#,
            false,
        ),
        (
            "dup_error_last_wins_null",
            br#"{"error":"bad","error":null,"data":[{"id":"x"}]}"#,
            true,
        ),
        (
            "bad_prim_tru",
            br#"{"data":[{"id":"x"}],"ok":tru}"#,
            false,
        ),
        (
            "bad_prim_nope",
            br#"{"data":[{"id":"x"}],"ok":nope}"#,
            false,
        ),
        ("bad_arr_notjson", br#"{"data":[notjson]}"#, false),
        ("raw_nl_in_str", b"{\"data\":[\"a\nb\"]}", false),
    ];
    for (idx, (label, body_bytes, expect_ok)) in raw_cases.iter().enumerate() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind json raw server");
        let addr = listener.local_addr().expect("local_addr");
        let stop = Arc::new(AtomicBool::new(false));
        let stop_clone = Arc::clone(&stop);
        let body = body_bytes.to_vec();
        let handle = thread::spawn(move || {
            while let Ok((mut stream, _)) = listener.accept() {
                if stop_clone.load(Ordering::Relaxed) {
                    break;
                }
                let _ = read_http_request(&mut stream);
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(head.as_bytes());
                let _ = stream.write_all(&body);
                let _ = stream.flush();
            }
        });
        let origin = format!("http://{addr}");
        let base = format!("http://{addr}/v1");
        let script = materialize_script(tmp.path(), &origin, &base);
        for (mode, path_env) in [
            ("with_py", "/usr/bin:/bin:/usr/sbin:/sbin"),
            ("no_py", no_py_bin.to_str().unwrap()),
        ] {
            let dir = tmp.path().join(format!("rfc_{idx}_{mode}"));
            fs::create_dir_all(&dir).unwrap();
            let (code, stdout, err) = run_script_headless_pipe(
                &script,
                &[
                    ("HOME", tmp.path().to_str().unwrap()),
                    ("CODEX_HOME", dir.to_str().unwrap()),
                    ("APICLOUD_API_KEY", "sk-r10-rfc"),
                    ("PATH", path_env),
                ],
                &[],
                "1\n",
            );
            assert_eq!(code, 0, "rfc {label}/{mode} failed: stderr={err}");
            assert_eq!(
                stdout.contains("连通性校验通过"),
                *expect_ok,
                "rfc {label}/{mode} mismatch (expect_ok={expect_ok}):\n{stdout}"
            );
        }
        stop.store(true, Ordering::Relaxed);
        let _ = TcpStream::connect(addr);
        let _ = handle.join();
    }

    // 3. probe_codex_catalog 401 & 403 hints
    for (label, cat_status, expected) in [
        ("cat_401", "401 Unauthorized", "Authorization"),
        ("cat_403", "403 Forbidden", "HTTP 403"),
    ] {
        let srv = MockRouterServer::start(move |path, _auth| {
            if path.starts_with("/v1/models") {
                (
                    "200 OK",
                    "application/json",
                    br#"{"object":"list","data":[{"id":"gpt-6.3-astra"}]}"#.to_vec(),
                )
            } else {
                (cat_status, "application/json", br#"{"error":"denied"}"#.to_vec())
            }
        });
        let script = materialize_script(tmp.path(), &srv.origin(), &srv.base_url());
        let dir = tmp.path().join(label);
        let (code, stdout, err) = run_script_headless_pipe(
            &script,
            &[
                ("HOME", tmp.path().to_str().unwrap()),
                ("CODEX_HOME", dir.to_str().unwrap()),
                ("APICLOUD_API_KEY", "sk-r10-cat"),
            ],
            &[],
            "1\n",
        );
        assert_eq!(code, 0, "{label} failed: stderr={err}");
        assert!(
            stdout.contains(expected),
            "{label} expected '{expected}', got:\n{stdout}"
        );
    }

    // 4. detect_current_apicloud_model hides label when model_provider != "OpenAI"
    let srv_ok = start_ok_mock_server();
    let script_ok = materialize_script(tmp.path(), &srv_ok.origin(), &srv_ok.base_url());
    let c_crs = tmp.path().join("c_crs_menu");
    fs::create_dir_all(&c_crs).unwrap();
    fs::write(
        c_crs.join("config.toml"),
        "# Managed by APICloud (https://old.example)\nmodel_provider = \"crs\"\nmodel = \"gpt-5.4\"\n",
    )
    .unwrap();
    let res_menu = run_script_pty(
        &script_ok,
        &[
            ("HOME", tmp.path().to_str().unwrap()),
            ("CODEX_HOME", c_crs.to_str().unwrap()),
        ],
        &["APICLOUD_API_KEY"],
        vec![json!({"wait": "请选择菜单项", "send": "q\n"})],
    );
    assert_eq!(res_menu.exit_code, 0, "menu quit failed:\n{}", res_menu.output);
    assert!(
        !res_menu.output.contains("当前配置: APICloud"),
        "must NOT display APICloud status when model_provider != OpenAI:\n{}",
        res_menu.output
    );

    // 5. explain_invalid_key still prints Bearer hint after leading blank line
    let (code, stdout, stderr) = run_script_headless_pipe(
        &script_ok,
        &[
            ("HOME", tmp.path().to_str().unwrap()),
            ("CODEX_HOME", c_crs.to_str().unwrap()),
            ("APICLOUD_API_KEY", "\nBearer sk-abc"),
        ],
        &[],
        "1\n",
    );
    assert_ne!(code, 0);
    assert!(
        format!("{stdout}\n{stderr}").contains("Bearer "),
        "leading newline + Bearer must still show Bearer hint:\n{stdout}\n{stderr}"
    );

    // 6. Empty/whitespace multiline auth.command caught; non-empty multiline allowed
    let c_ml_auth = tmp.path().join("c_ml_auth");
    fs::create_dir_all(&c_ml_auth).unwrap();
    fs::write(
        c_ml_auth.join("config.toml"),
        r#"[model_providers.ml_inline]
name = "MlInline"
auth = { command = """   """ }

[model_providers.ml_sub.auth]
command = '''
  '''

[model_providers.ml_good.auth]
command = """/bin/true"""
"#,
    )
    .unwrap();
    let (code, stdout, stderr) = run_script_headless_pipe(
        &script_ok,
        &[
            ("HOME", tmp.path().to_str().unwrap()),
            ("CODEX_HOME", c_ml_auth.to_str().unwrap()),
            ("APICLOUD_API_KEY", "sk-r10-ml"),
        ],
        &[],
        "1\n",
    );
    assert_eq!(code, 0, "ml auth check failed: stdout={stdout}\nstderr={stderr}");
    let combined = format!("{stdout}\n{stderr}");
    assert!(combined.contains("ml_inline"), "expected warning for ml_inline:\n{combined}");
    assert!(combined.contains("ml_sub"), "expected warning for ml_sub:\n{combined}");
    assert!(!combined.contains("ml_good"), "ml_good must NOT warn:\n{combined}");
}

#[test]
fn test_phase1_websocket_timeout_and_option7_network_diagnostics() {
    let tmp = TestTempDir::new("phase1_diag");
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind diag mock");
    let addr = listener.local_addr().unwrap();
    listener.set_nonblocking(true).unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let stop_bg = stop.clone();
    let handle = thread::spawn(move || {
        while !stop_bg.load(Ordering::Relaxed) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    if let Some(req) = read_http_request(&mut stream) {
                        let resp = if req.request_line.contains(" /health") {
                            // Emit a 103 Early Hints block with `sin` before the final 200 block with lowercase `waw`
                            // to verify final-header-block CF-Ray extraction, case normalization, and expanded EU list
                            "HTTP/1.1 103 Early Hints\r\nCF-Ray: 0000000000000000-sin\r\n\r\nHTTP/1.1 200 OK\r\nContent-Type: application/json\r\nCF-Ray: 9abc1234567890ef-waw\r\nContent-Length: 15\r\nConnection: close\r\n\r\n{\"status\":\"ok\"}"
                        } else if req.request_line.contains(" /v1/responses") {
                            "HTTP/1.1 401 Unauthorized\r\nContent-Type: application/json\r\nContent-Length: 38\r\nConnection: close\r\n\r\n{\"error\":{\"code\":\"API_KEY_REQUIRED\"}}"
                        } else if req.request_line.contains(" /v1/models") {
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 48\r\nConnection: close\r\n\r\n{\"object\":\"list\",\"data\":[{\"id\":\"gpt-6.3-astra\"}]}"
                        } else {
                            "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        };
                        let _ = stream.write_all(resp.as_bytes());
                        let _ = stream.flush();
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(5));
                }
                Err(_) => break,
            }
        }
    });

    let origin = format!("http://{addr}");
    let base_url = format!("{origin}/v1");
    let script = materialize_script(tmp.path(), &origin, &base_url);

    // 1. Modern config with NO spaces around `=` (regression for off-by-one eq_pos+1 bug!):
    //    `supports_websockets=true` must pass AND `websocket_connect_timeout_ms=15000` must report 15000 (NOT 5000!).
    let c_nospace = tmp.path().join("c_nospace");
    fs::create_dir_all(&c_nospace).unwrap();
    let nospace_seed = format!(
        "# Managed by APICloud ({origin})\nmodel_provider=\"OpenAI\"\nmodel=\"gpt-6.3-astra\"\n\n[model_providers.OpenAI]\nbase_url=\"{base_url}/\"\nexperimental_bearer_token=\"sk-secret-must-not-leak-diag\"\nname=\"OpenAI\"\nrequires_openai_auth=false\nsupports_websockets=true\nwebsocket_connect_timeout_ms=15000\nwire_api=\"responses\"\n"
    );
    fs::write(c_nospace.join("config.toml"), &nospace_seed).unwrap();

    let (code, stdout, stderr) = run_script_headless_pipe(
        &script,
        &[
            ("HOME", tmp.path().to_str().unwrap()),
            ("CODEX_HOME", c_nospace.to_str().unwrap()),
            ("APICLOUD_NO_PROXY", "1"),
        ],
        &["HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY", "http_proxy", "https_proxy", "all_proxy", "NO_PROXY", "no_proxy"],
        "7\n",
    );
    let out = format!("{stdout}\n{stderr}");
    assert_eq!(code, 0, "option 7 diag failed:\n{out}");
    assert!(out.contains("base_url 已指向当前网关"), "{out}");
    assert!(out.contains("supports_websockets = true 已启用"), "{out}");
    assert!(out.contains("websocket_connect_timeout_ms = 15000"), "must not eat first digit:\n{out}");
    assert!(out.contains("HTTP 200"), "{out}");
    assert!(out.contains("CF PoP: WAW"), "{out}");
    assert!(out.contains("绕道欧洲节点 (WAW)"), "{out}");
    assert!(out.contains("WebSocket 握手路径可达"), "{out}");
    assert!(!out.contains("sk-secret-must-not-leak-diag"), "option 7 must never print API key:\n{out}");
    assert_eq!(
        fs::read_to_string(c_nospace.join("config.toml")).unwrap(),
        nospace_seed,
        "option 7 must be strictly read-only"
    );
    let backup_files: Vec<_> = fs::read_dir(&c_nospace)
        .unwrap()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().contains(".bak"))
        .collect();
    assert!(backup_files.is_empty(), "option 7 must not create backups: {backup_files:?}");

    // 1b. TOML 1.0 dotted keys, multiline inline table with 4-quote multiline string & comments,
    //     `+5_000` positive int, plus NO_PROXY host:port exact match skipping broken HTTPS_PROXY.
    let c_inline = tmp.path().join("c_inline");
    fs::create_dir_all(&c_inline).unwrap();
    fs::write(
        c_inline.join("config.toml"),
        format!(
            "model_provider = \"OpenAI\"\n\n[model_providers]\nOpenAI = {{\n  note = \"\"\"quoted\"\"\"\",\n  base_url = \"{base_url}\", # inline comment with }}\n  supports_websockets = true,\n  websocket_connect_timeout_ms = +5_000,\n}}\n"
        ),
    )
    .unwrap();
    let (code_in, stdout_in, stderr_in) = run_script_headless_pipe(
        &script,
        &[
            ("HOME", tmp.path().to_str().unwrap()),
            ("CODEX_HOME", c_inline.to_str().unwrap()),
            ("APICLOUD_NO_PROXY", "0"),
            ("HTTPS_PROXY", "http://127.0.0.1:1"),
            ("HTTP_PROXY", "http://127.0.0.1:1"),
            ("NO_PROXY", &format!("localhost,127.0.0.1:{}", addr.port())),
        ],
        &["ALL_PROXY", "http_proxy", "https_proxy", "all_proxy", "no_proxy"],
        "7\n",
    );
    let out_in = format!("{stdout_in}\n{stderr_in}");
    assert_eq!(code_in, 0, "inline table + NO_PROXY diag failed:\n{out_in}");
    assert!(out_in.contains("base_url 已指向当前网关"), "{out_in}");
    assert!(out_in.contains("supports_websockets = true 已启用"), "{out_in}");
    assert!(out_in.contains("websocket_connect_timeout_ms = 5000"), "{out_in}");
    assert!(out_in.contains("命中了 NO_PROXY"), "{out_in}");
    assert!(!out_in.contains("无代理直连对比"), "NO_PROXY match should not probe proxy path:\n{out_in}");

    // 1b-2. NO_PROXY negative regressions (curl parity):
    //       (a) lowercase empty `no_proxy=""` overrides `NO_PROXY=127.0.0.1`
    //       (b) IPv4 suffix `NO_PROXY=0.1` must NOT match `127.0.0.1`
    //       (c) mismatched port `NO_PROXY=127.0.0.1:1` must NOT match `127.0.0.1:<port>`
    for (desc, np_env) in [
        ("lowercase empty no_proxy overrides NO_PROXY", vec![("NO_PROXY", "127.0.0.1"), ("no_proxy", "")]),
        ("IPv4 suffix 0.1 must not match 127.0.0.1", vec![("NO_PROXY", "0.1")]),
        ("mismatched port must not match", vec![("NO_PROXY", "127.0.0.1:1")]),
    ] {
        let mut env_pairs = vec![
            ("HOME", tmp.path().to_str().unwrap()),
            ("CODEX_HOME", c_inline.to_str().unwrap()),
            ("APICLOUD_NO_PROXY", "0"),
            ("HTTP_PROXY", "http://127.0.0.1:1"),
        ];
        env_pairs.extend(np_env);
        let (rc_np, out_np_s, err_np_s) = run_script_headless_pipe(
            &script,
            &env_pairs,
            &["HTTPS_PROXY", "ALL_PROXY", "http_proxy", "https_proxy", "all_proxy", "NO_PROXY", "no_proxy"],
            "7\n",
        );
        let out_np = format!("{out_np_s}\n{err_np_s}");
        assert_eq!(rc_np, 0, "{desc} failed:\n{out_np}");
        assert!(
            !out_np.contains("命中了 NO_PROXY") && out_np.contains("无代理直连对比"),
            "{desc}: should NOT falsely bypass proxy:\n{out_np}"
        );
    }

    // 1c. Top-level dotted keys + invalid leading-zero TOML integer `05000` rejected + mismatched base_url rejected
    let c_dotted_bad = tmp.path().join("c_dotted_bad");
    fs::create_dir_all(&c_dotted_bad).unwrap();
    fs::write(
        c_dotted_bad.join("config.toml"),
        "model_provider = \"OpenAI\"\nmodel_providers.OpenAI.base_url = \"https://other-gateway.example/v1\"\nmodel_providers.OpenAI.supports_websockets = true\nmodel_providers.OpenAI.websocket_connect_timeout_ms = 5000\n",
    )
    .unwrap();
    let (code_mismatch, stdout_m, stderr_m) = run_script_headless_pipe(
        &script,
        &[
            ("HOME", tmp.path().to_str().unwrap()),
            ("CODEX_HOME", c_dotted_bad.to_str().unwrap()),
            ("APICLOUD_NO_PROXY", "1"),
        ],
        &["HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY", "http_proxy", "https_proxy", "all_proxy"],
        "7\n",
    );
    let out_m = format!("{stdout_m}\n{stderr_m}");
    assert_eq!(code_mismatch, 0, "mismatch diag failed:\n{out_m}");
    assert!(out_m.contains("base_url 未指向当前网关"), "{out_m}");
    assert!(!out_m.contains("supports_websockets = true 已启用"), "{out_m}");

    // 1d. Matching base_url with invalid TOML leading-zero integer `05000` & missing supports_websockets
    let c_leadzero = tmp.path().join("c_leadzero");
    fs::create_dir_all(&c_leadzero).unwrap();
    fs::write(
        c_leadzero.join("config.toml"),
        format!(
            "model_provider = \"OpenAI\"\nmodel_providers.OpenAI.base_url = \"{base_url}\"\nmodel_providers.OpenAI.websocket_connect_timeout_ms = 05000\n"
        ),
    )
    .unwrap();
    let (code_lz, stdout_lz, stderr_lz) = run_script_headless_pipe(
        &script,
        &[
            ("HOME", tmp.path().to_str().unwrap()),
            ("CODEX_HOME", c_leadzero.to_str().unwrap()),
            ("APICLOUD_NO_PROXY", "1"),
        ],
        &["HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY", "http_proxy", "https_proxy", "all_proxy"],
        "7\n",
    );
    let out_lz = format!("{stdout_lz}\n{stderr_lz}");
    assert_eq!(code_lz, 0, "leadzero diag failed:\n{out_lz}");
    assert!(out_lz.contains("未启用 supports_websockets = true"), "{out_lz}");
    assert!(out_lz.contains("未设置有效的 websocket_connect_timeout_ms"), "{out_lz}");

    // 2. Hostile configs: non-OpenAI provider with pipe AND array-table [[model_providers.OpenAI]]
    //    with ANSI escape timeout must never false-pass or inject escape codes
    let c_legacy = tmp.path().join("c_legacy");
    fs::create_dir_all(&c_legacy).unwrap();
    fs::write(
        c_legacy.join("config.toml"),
        format!(
            "model_provider = \"other|1|bad\"\n\n[[model_providers.OpenAI]]\nbase_url = \"{base_url}\"\nsupports_websockets = true\nwebsocket_connect_timeout_ms = \"\\u001b[31m9999\"\n"
        ),
    )
    .unwrap();
    let (code2, stdout2, stderr2) = run_script_headless_pipe(
        &script,
        &[
            ("HOME", tmp.path().to_str().unwrap()),
            ("CODEX_HOME", c_legacy.to_str().unwrap()),
            ("APICLOUD_NO_PROXY", "1"),
        ],
        &["HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY", "http_proxy", "https_proxy", "all_proxy"],
        "7\n",
    );
    let out2 = format!("{stdout2}\n{stderr2}");
    assert_eq!(code2, 0, "legacy option 7 diag failed:\n{out2}");
    assert!(out2.contains("当前 model_provider 未指向 APICloud"), "{out2}");
    assert!(!out2.contains("9999"), "hostile websocket_connect_timeout_ms must not echo:\n{out2}");

    // 3. Option 1 -> Option 6 restore removes websocket_connect_timeout_ms cleanly while preserving user sections
    let c_roundtrip = tmp.path().join("c_roundtrip");
    fs::create_dir_all(&c_roundtrip).unwrap();
    let user_seed = "[mcp_servers.demo]\ncommand = \"demo\"\n";
    fs::write(c_roundtrip.join("config.toml"), user_seed).unwrap();
    let (rc_inst, _, err_inst) = run_script_headless_pipe(
        &script,
        &[
            ("HOME", tmp.path().to_str().unwrap()),
            ("CODEX_HOME", c_roundtrip.to_str().unwrap()),
            ("APICLOUD_API_KEY", "sk-phase1-roundtrip"),
            ("APICLOUD_NO_PROXY", "1"),
        ],
        &[],
        "1\n",
    );
    assert_eq!(rc_inst, 0, "install failed: {err_inst}");
    let installed = fs::read_to_string(c_roundtrip.join("config.toml")).unwrap();
    assert!(installed.contains("websocket_connect_timeout_ms = 5000"), "{installed}");
    assert!(
        installed.contains("supports_standalone_web_search = true"),
        "install must write supports_standalone_web_search = true:\n{installed}"
    );
    let (rc_rest, _, err_rest) = run_script_headless_pipe(
        &script,
        &[
            ("HOME", tmp.path().to_str().unwrap()),
            ("CODEX_HOME", c_roundtrip.to_str().unwrap()),
        ],
        &[],
        "6\n",
    );
    assert_eq!(rc_rest, 0, "restore failed: {err_rest}");
    let restored = fs::read_to_string(c_roundtrip.join("config.toml")).unwrap();
    assert!(!restored.contains("websocket_connect_timeout_ms"), "option 6 must remove websocket_connect_timeout_ms:\n{restored}");
    assert!(!restored.contains("supports_websockets"), "option 6 must remove supports_websockets:\n{restored}");
    assert!(
        !restored.contains("supports_standalone_web_search"),
        "option 6 must remove supports_standalone_web_search:\n{restored}"
    );
    assert_eq!(restored, user_seed);

    stop.store(true, Ordering::Relaxed);
    let _ = TcpStream::connect(addr);
    let _ = handle.join();

    // 4. Option 7 against external plain-text HTTP 403 WS block (e.g. corporate WAF/proxy)
    //    must warn as non-gateway 403, NOT report ok, and reject malformed CF-Ray
    let listener403 = TcpListener::bind("127.0.0.1:0").expect("bind 403 mock");
    let addr403 = listener403.local_addr().unwrap();
    listener403.set_nonblocking(true).unwrap();
    let stop403 = Arc::new(AtomicBool::new(false));
    let stop403_bg = stop403.clone();
    let handle403 = thread::spawn(move || {
        while !stop403_bg.load(Ordering::Relaxed) {
            match listener403.accept() {
                Ok((mut stream, _)) => {
                    if let Some(req) = read_http_request(&mut stream) {
                        let resp = if req.request_line.contains(" /health") {
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nCF-Ray: bad-pop\x1b[31m\r\nContent-Length: 15\r\nConnection: close\r\n\r\n{\"status\":\"ok\"}"
                        } else {
                            // External WAF JSON without OpenAI `{"error":{...}}` envelope must still be flagged as non-gateway 403
                            "HTTP/1.1 403 Forbidden\r\nContent-Type: application/json\r\nContent-Length: 21\r\nConnection: close\r\n\r\n{\"code\":\"WAF_DENIED\"}"
                        };
                        let _ = stream.write_all(resp.as_bytes());
                        let _ = stream.flush();
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(5));
                }
                Err(_) => break,
            }
        }
    });
    let origin403 = format!("http://{addr403}");
    let script403 = materialize_script(tmp.path(), &origin403, &format!("{origin403}/v1"));
    let (code403, stdout403, stderr403) = run_script_headless_pipe(
        &script403,
        &[
            ("HOME", tmp.path().to_str().unwrap()),
            ("CODEX_HOME", c_nospace.to_str().unwrap()),
            ("APICLOUD_NO_PROXY", "1"),
        ],
        &["HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY", "http_proxy", "https_proxy", "all_proxy"],
        "7\n",
    );
    let out403 = format!("{stdout403}\n{stderr403}");
    assert_eq!(code403, 0, "option 7 403 diag failed:\n{out403}");
    assert!(out403.contains("返回 HTTP 403（非网关响应）"), "403 WS response must trigger external block warning:\n{out403}");
    assert!(!out403.contains("网关 WS 路由畅通"), "403 WS response must NOT report ok:\n{out403}");
    assert!(!out403.contains("CF PoP:"), "malformed CF-Ray with ANSI escape must be rejected:\n{out403}");

    stop403.store(true, Ordering::Relaxed);
    let _ = TcpStream::connect(addr403);
    let _ = handle403.join();

    // 5. Option 7 against gateway JSON 403 (`CLIENT_NOT_ALLOWED`) distinguishes gateway policy denial
    //    AND HTTP 101 Switching Protocols holding TCP socket open exits immediately (< 3s, no 8s hang!).
    let listener101 = TcpListener::bind("127.0.0.1:0").expect("bind 101 mock");
    let addr101 = listener101.local_addr().unwrap();
    listener101.set_nonblocking(true).unwrap();
    let stop101 = Arc::new(AtomicBool::new(false));
    let stop101_bg = stop101.clone();
    let mode_gw403 = Arc::new(AtomicBool::new(false));
    let mode_gw403_bg = mode_gw403.clone();
    let handle101 = thread::spawn(move || {
        let mut held_streams = Vec::new();
        while !stop101_bg.load(Ordering::Relaxed) {
            match listener101.accept() {
                Ok((mut stream, _)) => {
                    if let Some(req) = read_http_request(&mut stream) {
                        if req.request_line.contains(" /health") {
                            let resp = "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nCF-Ray: 1111-sin\r\nContent-Length: 15\r\nConnection: close\r\n\r\n{\"status\":\"ok\"}";
                            let _ = stream.write_all(resp.as_bytes());
                            let _ = stream.flush();
                        } else if mode_gw403_bg.load(Ordering::Relaxed) {
                            let body = r#"{"error":{"code":"CLIENT_NOT_ALLOWED","message":"blocked"}}"#;
                            let resp = format!(
                                "HTTP/1.1 403 Forbidden\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                                body.len(),
                                body
                            );
                            let _ = stream.write_all(resp.as_bytes());
                            let _ = stream.flush();
                        } else {
                            // Genuine HTTP 101 Switching Protocols that keeps TCP open until server stops!
                            let resp = "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: s3pPLMBiTxaQ9kYGzzhZRbK+xOo=\r\n\r\n";
                            let _ = stream.write_all(resp.as_bytes());
                            let _ = stream.flush();
                            held_streams.push(stream);
                        }
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(5));
                }
                Err(_) => break,
            }
        }
        drop(held_streams);
    });
    let origin101 = format!("http://{addr101}");
    let script101 = materialize_script(tmp.path(), &origin101, &format!("{origin101}/v1"));
    let t0 = std::time::Instant::now();
    let (code101, stdout101, stderr101) = run_script_headless_pipe(
        &script101,
        &[
            ("HOME", tmp.path().to_str().unwrap()),
            ("CODEX_HOME", c_nospace.to_str().unwrap()),
            ("APICLOUD_NO_PROXY", "1"),
        ],
        &["HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY", "http_proxy", "https_proxy", "all_proxy"],
        "7\n",
    );
    let elapsed_101 = t0.elapsed();
    let out101 = format!("{stdout101}\n{stderr101}");
    assert_eq!(code101, 0, "option 7 HTTP 101 diag failed:\n{out101}");
    assert!(out101.contains("HTTP 101"), "{out101}");
    assert!(out101.contains("网关 WS 路由畅通"), "{out101}");
    assert!(out101.contains("CF PoP: SIN"), "{out101}");
    assert!(!out101.contains("绕道欧洲节点"), "{out101}");
    assert!(
        elapsed_101 < Duration::from_secs(4),
        "HTTP 101 probe must exit immediately upon headers instead of hanging 8s (elapsed={elapsed_101:?})"
    );

    mode_gw403.store(true, Ordering::Relaxed);
    let (code_gw403, stdout_gw403, stderr_gw403) = run_script_headless_pipe(
        &script101,
        &[
            ("HOME", tmp.path().to_str().unwrap()),
            ("CODEX_HOME", c_nospace.to_str().unwrap()),
            ("APICLOUD_NO_PROXY", "1"),
        ],
        &["HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY", "http_proxy", "https_proxy", "all_proxy"],
        "7\n",
    );
    let out_gw403 = format!("{stdout_gw403}\n{stderr_gw403}");
    assert_eq!(code_gw403, 0, "option 7 gateway JSON 403 diag failed:\n{out_gw403}");
    assert!(
        out_gw403.contains("收到网关策略拒绝 (HTTP 403, code=CLIENT_NOT_ALLOWED)"),
        "gateway JSON 403 must report error.code:\n{out_gw403}"
    );

    stop101.store(true, Ordering::Relaxed);
    let _ = TcpStream::connect(addr101);
    let _ = handle101.join();
}

#[test]
fn test_phase2_apicloud_edge_coordination_menus_1_6_7_and_a() {
    use std::os::unix::fs::PermissionsExt;
    use std::sync::atomic::AtomicUsize;

    let tmp = TestTempDir::new("phase2_edge");
    let fake_home = tmp.path().join("home");
    let local_bin_dir = fake_home.join(".local/bin");
    let launch_agents_dir = fake_home.join("Library/LaunchAgents");
    fs::create_dir_all(&local_bin_dir).unwrap();
    fs::create_dir_all(&launch_agents_dir).unwrap();

    // Start two mock HTTP servers:
    // - origin_srv: simulates remote APICloud gateway
    // - edge_srv: simulates local apicloud-edge daemon loopback HTTP server
    let origin_srv = MockRouterServer::start(|path, _auth| {
        if path.starts_with("/health") {
            ("200 OK", "application/json", br#"{"status":"ok"}"#.to_vec())
        } else if path.starts_with("/v1/responses") {
            ("401 Unauthorized", "application/json", br#"{"error":{"code":"API_KEY_REQUIRED"}}"#.to_vec())
        } else if path.starts_with("/v1/models") {
            ("200 OK", "application/json", br#"{"object":"list","data":[{"id":"gpt-6.3-astra"}]}"#.to_vec())
        } else if path.starts_with("/backend-api/codex/models") {
            ("200 OK", "application/json", br#"{"models":[{"slug":"gpt-6.3-astra"}]}"#.to_vec())
        } else {
            ("404 Not Found", "application/json", br#"{"error":"not_found"}"#.to_vec())
        }
    });

    let edge_hits = Arc::new(AtomicUsize::new(0));
    let eh = Arc::clone(&edge_hits);
    let edge_srv = MockRouterServer::start(move |path, _auth| {
        eh.fetch_add(1, Ordering::SeqCst);
        if path.starts_with("/v1/models") {
            ("200 OK", "application/json", br#"{"object":"list","data":[{"id":"gpt-6.2-astra"}]}"#.to_vec())
        } else if path.starts_with("/backend-api/codex/models") {
            ("200 OK", "application/json", br#"{"models":[{"slug":"gpt-6.2-astra"}]}"#.to_vec())
        } else {
            ("404 Not Found", "application/json", b"{}".to_vec())
        }
    });

    let script = materialize_script(tmp.path(), &origin_srv.origin(), &origin_srv.base_url());
    let edge_bin_path = local_bin_dir.join("apicloud-edge");
    let edge_log = tmp.path().join("edge_invocations.log");
    let state_flag = tmp.path().join("edge_running.flag");
    fs::write(&state_flag, "1").unwrap();

    // Mock apicloud-edge CLI in ~/.local/bin/apicloud-edge returning the EXACT real `DaemonStatusPayload` JSON schema
    let mock_cli = format!(
        r#"#!/usr/bin/env bash
printf '%s\n' "$*" >> "{log}"
case "${{1:-}}" in
  status)
    running="$(cat "{flag}" 2>/dev/null || echo 0)"
    if [ "$running" = "1" ]; then
      printf '{{"running":true,"version":"0.2.1","git_sha":"deadbee","pid":4242,"listen_addr":"{listen}","upstreams":["{upstream}"],"active_upstream":"{upstream}","active_cf_pop":"SIN","route_mode":"auto","explicit_proxy_redacted":"","active_route_id":"{upstream}|proxy:http://127.0.0.1:7897","routes":[{{"id":"{upstream}|proxy:http://127.0.0.1:7897","upstream":"{upstream}","kind":"proxy","proxy_redacted":"http://127.0.0.1:7897","proxy_source":"scutil","active":true,"healthy":true,"ewma_rtt_ms":42.0,"last_rtt_ms":40.0,"last_http_status":200,"cf_pop":"SIN","consecutive_errors":0}}],"metrics":{{"requests_total":10,"ws_connections_total":2,"ws_prewarm_hits":2,"models_cache_hits":7,"models_cache_misses":1,"zstd_compressed_requests":3,"zstd_raw_bytes":20000,"zstd_compressed_bytes":7655}},"zstd_saved_bytes":12345,"models_cache_entries":1,"ws_prewarm_slots":1}}\n'
    else
      exit 1
    fi
    ;;
  disable)
    rm -f "{plist}"
    ;;
  doctor)
    printf 'ALL CHECKS PASSED\n'
    ;;
  enable)
    printf 'ENABLED %s\n' "$*"
    ;;
esac
"#,
        log = edge_log.display(),
        flag = state_flag.display(),
        listen = edge_srv.addr,
        upstream = origin_srv.origin(),
        plist = launch_agents_dir.join("io.apicloud.edge.plist").display(),
    );
    fs::write(&edge_bin_path, mock_cli).unwrap();
    fs::set_permissions(&edge_bin_path, fs::Permissions::from_mode(0o755)).unwrap();

    // 1. Menu 2 while accelerated config + daemon online -> preserves dual loopback URLs & probes loopback!
    let codex_dir = tmp.path().join("codex_edge");
    fs::create_dir_all(&codex_dir).unwrap();
    fs::write(
        codex_dir.join("config.toml"),
        format!(
            "# Managed by APICloud ({orig})\nmodel_provider = \"OpenAI\"\nmodel = \"gpt-6.3-astra\"\n\n[model_providers.OpenAI]\nbase_url = \"{lb}/v1\"\nexperimental_bearer_token = \"sk-edge-coord-1\"\nmodel_catalog_url = \"{lb}/backend-api/codex/models\"\nname = \"OpenAI\"\nrequires_openai_auth = false\nsupports_websockets = true\nwebsocket_connect_timeout_ms = 5000\nwire_api = \"responses\"\n\n[mcp_servers.demo]\ncommand = \"demo\"\n",
            orig = origin_srv.origin(),
            lb = edge_srv.origin(),
        ),
    )
    .unwrap();

    let (code, stdout, stderr) = run_script_headless_pipe(
        &script,
        &[
            ("HOME", fake_home.to_str().unwrap()),
            ("CODEX_HOME", codex_dir.to_str().unwrap()),
            ("APICLOUD_API_KEY", "sk-edge-coord-1"),
        ],
        &["HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY"],
        "2\n",
    );
    assert_eq!(code, 0, "menu 2 edge preserve failed: stdout={stdout}\nstderr={stderr}");
    assert!(stdout.contains("已保留 apicloud-edge 本地加速双地址"), "{stdout}");
    assert!(stdout.contains("连通性校验通过 (HTTP 200 JSON)"), "{stdout}");
    assert!(edge_hits.load(Ordering::SeqCst) >= 2, "must probe loopback edge server");
    let cfg_after_2 = fs::read_to_string(codex_dir.join("config.toml")).unwrap();
    assert!(cfg_after_2.contains(&format!("base_url = \"{}/v1\"", edge_srv.origin())), "{cfg_after_2}");
    assert!(
        cfg_after_2.contains(&format!("model_catalog_url = \"{}/backend-api/codex/models\"", edge_srv.origin())),
        "{cfg_after_2}"
    );
    assert!(cfg_after_2.contains("model = \"gpt-6.2-astra\""), "{cfg_after_2}");
    assert!(cfg_after_2.contains("[mcp_servers.demo]"), "{cfg_after_2}");

    // 1b. Inline `[model_providers]\nOpenAI = { base_url = ... }` style ALSO preserves edge loopback;
    //     while a DIFFERENT loopback port (unrelated local tool) MUST NOT be hijacked into apicloud-edge!
    let codex_inline = tmp.path().join("codex_edge_inline");
    fs::create_dir_all(&codex_inline).unwrap();
    fs::write(
        codex_inline.join("config.toml"),
        format!(
            "model_provider = \"OpenAI\"\n\n[model_providers]\nOpenAI = {{ base_url = \"{lb}/v1\", experimental_bearer_token = \"sk-inline\" }}\n",
            lb = edge_srv.origin(),
        ),
    )
    .unwrap();
    let (rc_in, out_in, err_in) = run_script_headless_pipe(
        &script,
        &[
            ("HOME", fake_home.to_str().unwrap()),
            ("CODEX_HOME", codex_inline.to_str().unwrap()),
            ("APICLOUD_API_KEY", "sk-inline"),
        ],
        &["HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY"],
        "2\n",
    );
    assert_eq!(rc_in, 0, "inline table edge preserve failed: {out_in}\n{err_in}");
    assert!(out_in.contains("已保留 apicloud-edge 本地加速双地址"), "{out_in}");

    let codex_other_port = tmp.path().join("codex_other_lb_port");
    fs::create_dir_all(&codex_other_port).unwrap();
    let unrelated_port = if edge_srv.addr.port() == 19999 { 19998 } else { 19999 };
    fs::write(
        codex_other_port.join("config.toml"),
        format!(
            "model_provider = \"OpenAI\"\n\n[model_providers.OpenAI]\nbase_url = \"http://127.0.0.1:{unrelated_port}/v1\"\nexperimental_bearer_token = \"sk-other-lb\"\n"
        ),
    )
    .unwrap();
    let (rc_op, out_op, err_op) = run_script_headless_pipe(
        &script,
        &[
            ("HOME", fake_home.to_str().unwrap()),
            ("CODEX_HOME", codex_other_port.to_str().unwrap()),
            ("APICLOUD_API_KEY", "sk-other-lb"),
            ("APICLOUD_NO_PROXY", "1"),
        ],
        &[],
        "1\n",
    );
    assert_eq!(rc_op, 0, "unrelated loopback port fallback failed: {out_op}\n{err_op}");
    assert!(!out_op.contains("已保留 apicloud-edge 本地加速双地址"), "must NOT hijack unrelated local port:\n{out_op}");
    let cfg_op = fs::read_to_string(codex_other_port.join("config.toml")).unwrap();
    assert!(cfg_op.contains(&format!("base_url = \"{}\"", origin_srv.base_url())), "{cfg_op}");

    // 2. Menu 7 diagnostics recognizes accelerated mode without false warning, audits model_catalog_url & NO_PROXY
    let (code7, stdout7, stderr7) = run_script_headless_pipe(
        &script,
        &[
            ("HOME", fake_home.to_str().unwrap()),
            ("CODEX_HOME", codex_dir.to_str().unwrap()),
            ("APICLOUD_NO_PROXY", "1"),
            ("HTTP_PROXY", "http://127.0.0.1:7897"),
        ],
        &["HTTPS_PROXY", "ALL_PROXY", "http_proxy", "https_proxy", "all_proxy", "NO_PROXY", "no_proxy"],
        "7\n",
    );
    let out7 = format!("{stdout7}\n{stderr7}");
    assert_eq!(code7, 0, "menu 7 edge diag failed:\n{out7}");
    assert!(out7.contains("已启用 apicloud-edge 本地加速模式"), "{out7}");
    assert!(!out7.contains("base_url 未指向当前网关"), "must not false-warn:\n{out7}");
    assert!(out7.contains("model_catalog_url 已同步指向本地加速地址"), "{out7}");
    assert!(out7.contains("NO_PROXY 未豁免回环地址"), "{out7}");
    assert!(out7.contains("/models 命中=7"), "{out7}");
    assert!(out7.contains("route=proxy:http://127.0.0.1:7897 "), "route suffix must not glue upstream URL:\n{out7}");
    assert!(out7.contains("Zstd=3 次 (节省 12345 B)"), "{out7}");
    assert!(out7.contains("WS 预热命中=2"), "{out7}");

    // Also verify pure-AWK (no python3) status JSON parsing parity + IPv6 listen_addr bracket preservation
    let no_py_bin = tmp.path().join("bin_no_py_edge");
    fs::create_dir_all(&no_py_bin).unwrap();
    for tool in [
        "bash", "awk", "mkdir", "chmod", "cp", "rm", "mv", "mktemp", "cat", "date", "dirname",
        "readlink", "stty", "tr", "grep", "cmp", "sed", "wc", "sort", "head", "tail", "cut",
        "curl", "gzip", "uname", "id",
    ] {
        for base in ["/bin", "/usr/bin"] {
            let candidate = Path::new(base).join(tool);
            if candidate.exists() && !no_py_bin.join(tool).exists() {
                let _ = symlink(&candidate, no_py_bin.join(tool));
            }
        }
    }
    let (code7_nopy, stdout7_nopy, stderr7_nopy) = run_script_headless_pipe(
        &script,
        &[
            ("HOME", fake_home.to_str().unwrap()),
            ("CODEX_HOME", codex_dir.to_str().unwrap()),
            ("APICLOUD_NO_PROXY", "1"),
            ("PATH", no_py_bin.to_str().unwrap()),
        ],
        &["HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY", "http_proxy", "https_proxy", "all_proxy"],
        "7\n",
    );
    let out7_nopy = format!("{stdout7_nopy}\n{stderr7_nopy}");
    assert_eq!(code7_nopy, 0, "menu 7 no_py edge diag failed:\n{out7_nopy}");
    assert!(out7_nopy.contains("已启用 apicloud-edge 本地加速模式"), "{out7_nopy}");
    assert!(out7_nopy.contains("/models 命中=7"), "{out7_nopy}");
    assert!(out7_nopy.contains("route=proxy:http://127.0.0.1:7897 "), "no_py route suffix must match:\n{out7_nopy}");
    assert!(out7_nopy.contains("Zstd=3 次 (节省 12345 B)"), "{out7_nopy}");
    assert!(out7_nopy.contains("WS 预热命中=2"), "{out7_nopy}");

    // With NO_PROXY exempting loopback -> passes NO_PROXY check cleanly
    let (code7b, stdout7b, stderr7b) = run_script_headless_pipe(
        &script,
        &[
            ("HOME", fake_home.to_str().unwrap()),
            ("CODEX_HOME", codex_dir.to_str().unwrap()),
            ("APICLOUD_NO_PROXY", "1"),
            ("HTTP_PROXY", "http://127.0.0.1:7897"),
            ("NO_PROXY", "127.0.0.1,localhost"),
        ],
        &["HTTPS_PROXY", "ALL_PROXY", "http_proxy", "https_proxy", "all_proxy", "no_proxy"],
        "7\n",
    );
    let out7b = format!("{stdout7b}\n{stderr7b}");
    assert_eq!(code7b, 0, "menu 7b edge diag failed:\n{out7b}");
    assert!(out7b.contains("已对回环地址 (127.0.0.1/localhost/::1) 放行 NO_PROXY"), "{out7b}");

    // 2c. IPv6 `[::1]:port` listen_addr preserves brackets in BOTH python3 and pure-AWK paths,
    //     and checks `::1` in NO_PROXY when base_url is IPv6 loopback!
    let ipv6_home = tmp.path().join("home_ipv6");
    fs::create_dir_all(ipv6_home.join(".local/bin")).unwrap();
    let ipv6_cli = format!(
        r#"#!/usr/bin/env bash
printf '{{"running":true,"version":"0.2.1","git_sha":"deadbee","pid":5151,"listen_addr":"[::1]:18789","upstreams":["{upstream}"],"active_upstream":"{upstream}","active_cf_pop":"NRT","route_mode":"auto","explicit_proxy_redacted":"","active_route_id":"{upstream}|direct","routes":[{{"id":"{upstream}|direct","upstream":"{upstream}","kind":"direct","proxy_redacted":null,"proxy_source":null,"active":true,"healthy":true,"ewma_rtt_ms":20.0,"last_rtt_ms":20.0,"last_http_status":200,"cf_pop":"NRT","consecutive_errors":0}}],"metrics":{{"requests_total":1,"ws_connections_total":0,"ws_prewarm_hits":0,"models_cache_hits":1,"models_cache_misses":0,"zstd_compressed_requests":0,"zstd_raw_bytes":0,"zstd_compressed_bytes":0}},"zstd_saved_bytes":0,"models_cache_entries":1,"ws_prewarm_slots":0}}\n'
"#,
        upstream = origin_srv.origin(),
    );
    fs::write(ipv6_home.join(".local/bin/apicloud-edge"), ipv6_cli).unwrap();
    fs::set_permissions(
        ipv6_home.join(".local/bin/apicloud-edge"),
        fs::Permissions::from_mode(0o755),
    )
    .unwrap();
    let codex_v6 = tmp.path().join("codex_v6");
    fs::create_dir_all(&codex_v6).unwrap();
    fs::write(
        codex_v6.join("config.toml"),
        format!(
            "# Managed by APICloud ({orig})\nmodel_provider = \"OpenAI\"\nmodel = \"gpt-6.3-astra\"\n\n[model_providers.OpenAI]\nbase_url = \"http://[::1]:18789/v1\"\nexperimental_bearer_token = \"sk-v6-test\"\nmodel_catalog_url = \"http://[::1]:18789/backend-api/codex/models\"\nname = \"OpenAI\"\nrequires_openai_auth = false\nsupports_websockets = true\nwebsocket_connect_timeout_ms = 5000\nwire_api = \"responses\"\n",
            orig = origin_srv.origin(),
        ),
    )
    .unwrap();
    for (mode, path_env) in [
        ("with_py", "/usr/bin:/bin:/usr/sbin:/sbin"),
        ("no_py", no_py_bin.to_str().unwrap()),
    ] {
        let (rc_v6, out_v6, err_v6) = run_script_headless_pipe(
            &script,
            &[
                ("HOME", ipv6_home.to_str().unwrap()),
                ("CODEX_HOME", codex_v6.to_str().unwrap()),
                ("APICLOUD_NO_PROXY", "1"),
                ("HTTP_PROXY", "http://127.0.0.1:7897"),
                ("NO_PROXY", "127.0.0.1,localhost"), // intentionally omits ::1
                ("PATH", path_env),
            ],
            &["HTTPS_PROXY", "ALL_PROXY", "http_proxy", "https_proxy", "all_proxy", "no_proxy"],
            "7\n",
        );
        let comb = format!("{out_v6}\n{err_v6}");
        assert_eq!(rc_v6, 0, "ipv6 diag {mode} failed:\n{comb}");
        assert!(comb.contains("listen=[::1]:18789"), "must preserve IPv6 brackets ({mode}):\n{comb}");
        assert!(comb.contains("route=direct "), "must display clean route suffix ({mode}):\n{comb}");
        assert!(comb.contains("NO_PROXY 未豁免回环地址"), "missing ::1 must warn ({mode}):\n{comb}");
    }

    // 3. Daemon offline -> Menu 7 warns AND Menu 1 safely falls back to direct public URLs
    fs::write(&state_flag, "0").unwrap();
    let (code7_off, stdout7_off, stderr7_off) = run_script_headless_pipe(
        &script,
        &[
            ("HOME", fake_home.to_str().unwrap()),
            ("CODEX_HOME", codex_dir.to_str().unwrap()),
            ("APICLOUD_NO_PROXY", "1"),
        ],
        &["HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY"],
        "7\n",
    );
    assert_eq!(code7_off, 0);
    assert!(
        format!("{stdout7_off}\n{stderr7_off}").contains("守护进程未运行或未安装"),
        "{stdout7_off}\n{stderr7_off}"
    );

    let (code1_fb, stdout1_fb, stderr1_fb) = run_script_headless_pipe(
        &script,
        &[
            ("HOME", fake_home.to_str().unwrap()),
            ("CODEX_HOME", codex_dir.to_str().unwrap()),
            ("APICLOUD_API_KEY", "sk-edge-coord-1"),
            ("APICLOUD_NO_PROXY", "1"),
        ],
        &[],
        "1\n",
    );
    assert_eq!(code1_fb, 0, "offline fallback failed: {stdout1_fb}\n{stderr1_fb}");
    assert!(stdout1_fb.contains("已自动回退为直连公网地址"), "{stdout1_fb}");
    let cfg_fb = fs::read_to_string(codex_dir.join("config.toml")).unwrap();
    assert!(cfg_fb.contains(&format!("base_url = \"{}\"", origin_srv.base_url())), "{cfg_fb}");
    assert!(
        cfg_fb.contains(&format!("model_catalog_url = \"{}/backend-api/codex/models\"", origin_srv.origin())),
        "{cfg_fb}"
    );

    // 4. Menu 6 removes io.apicloud.edge.plist via `disable --no-codex-edit` AND restores config.toml losslessly
    let plist_file = launch_agents_dir.join("io.apicloud.edge.plist");
    fs::write(&plist_file, "<plist/>").unwrap();
    let (code6, stdout6, stderr6) = run_script_headless_pipe(
        &script,
        &[
            ("HOME", fake_home.to_str().unwrap()),
            ("CODEX_HOME", codex_dir.to_str().unwrap()),
        ],
        &[],
        "6\n",
    );
    assert_eq!(code6, 0, "menu 6 failed: {stdout6}\n{stderr6}");
    assert!(!plist_file.exists(), "menu 6 must remove io.apicloud.edge.plist");
    assert!(stdout6.contains("已同步停用并卸载 apicloud-edge"), "{stdout6}");
    let log_txt = fs::read_to_string(&edge_log).unwrap();
    assert!(log_txt.contains("disable --no-codex-edit"), "{log_txt}");
    let cfg_restored = fs::read_to_string(codex_dir.join("config.toml")).unwrap();
    assert_eq!(cfg_restored, "[mcp_servers.demo]\ncommand = \"demo\"\n");

    // 5. Menu a) on macOS Apple Silicon: fallback on 404, SHA256 verification, single-member tar check,
    //    new-inode install into ~/.local/bin/apicloud-edge & invocation of `enable --upstream <origin>`.
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    {
        let dl_stage = tmp.path().join("dl_stage");
        fs::create_dir_all(&dl_stage).unwrap();
        let enable_marker = tmp.path().join("enabled_upstream.txt");
        let fake_payload = format!(
            "#!/usr/bin/env bash\nprintf '%s\\n' \"$*\" > \"{}\"\nexit 0\n",
            enable_marker.display()
        );
        fs::write(dl_stage.join("apicloud-edge"), &fake_payload).unwrap();
        fs::set_permissions(dl_stage.join("apicloud-edge"), fs::Permissions::from_mode(0o755)).unwrap();

        let tar_path = tmp.path().join("apicloud-edge-0.2.1-deadbee-darwin-arm64.tar.gz");
        let tar_ok = Command::new("tar")
            .env("COPYFILE_DISABLE", "1")
            .args([
                "--no-xattrs",
                "-czf",
                tar_path.to_str().unwrap(),
                "-C",
                dl_stage.to_str().unwrap(),
                "apicloud-edge",
            ])
            .status()
            .expect("pack valid edge tar");
        assert!(tar_ok.success());
        let tar_bytes = fs::read(&tar_path).unwrap();

        let sha_out = Command::new("shasum")
            .args(["-a", "256", tar_path.to_str().unwrap()])
            .output()
            .expect("shasum tar");
        let valid_sha = String::from_utf8_lossy(&sha_out.stdout)
            .split_whitespace()
            .next()
            .unwrap()
            .to_string();

        let bad_sha = Arc::new(AtomicBool::new(true));
        let bs_bg = Arc::clone(&bad_sha);
        let tar_bytes_bg = tar_bytes.clone();
        let valid_sha_bg = valid_sha.clone();
        let fallback_srv = MockRouterServer::start(move |path, _auth| {
            if path.ends_with("/manifest.json") {
                let sha = if bs_bg.load(Ordering::SeqCst) {
                    "0".repeat(64)
                } else {
                    valid_sha_bg.clone()
                };
                let body = format!(
                    r#"{{"version":"0.2.1","revision":"deadbee","target":"aarch64-apple-darwin","asset":"apicloud-edge-0.2.1-deadbee-darwin-arm64.tar.gz","sha256":"{}"}}"#,
                    sha
                );
                ("200 OK", "application/json", body.into_bytes())
            } else if path.ends_with("apicloud-edge-0.2.1-deadbee-darwin-arm64.tar.gz") {
                ("200 OK", "application/gzip", tar_bytes_bg.clone())
            } else {
                ("404 Not Found", "text/plain", b"not found".to_vec())
            }
        });

        // 5a. Primary origin returns 404 on /downloads/manifest.json -> falls back to fallback_srv ->
        //     tampered SHA256 MUST fail closed without overwriting ~/.local/bin/apicloud-edge
        let install_home = tmp.path().join("install_home");
        fs::create_dir_all(&install_home).unwrap();
        let (rc_bad_sha, out_bs, err_bs) = run_script_headless_pipe(
            &script,
            &[
                ("HOME", install_home.to_str().unwrap()),
                ("CODEX_HOME", codex_dir.to_str().unwrap()),
                ("APICLOUD_EDGE_FALLBACK_BASE", &fallback_srv.origin()),
            ],
            &[],
            "a\n1\n",
        );
        assert_ne!(rc_bad_sha, 0, "tampered SHA256 must fail");
        let combined_bs = format!("{out_bs}\n{err_bs}");
        assert!(combined_bs.contains("SHA-256 校验失败"), "{combined_bs}");
        assert!(!install_home.join(".local/bin/apicloud-edge").exists());

        // 5b. Brand-new user (empty CODEX_HOME without config.toml!) picks menu a) -> 1):
        //     script seamlessly bootstraps ~/.codex/config.toml FIRST, then invokes `enable --upstream <origin>`!
        let fresh_codex_dir = tmp.path().join("fresh_codex_for_menu_a");
        fs::create_dir_all(&fresh_codex_dir).unwrap();
        bad_sha.store(false, Ordering::SeqCst);
        let (rc_ok, out_ok, err_ok) = run_script_headless_pipe(
            &script,
            &[
                ("HOME", install_home.to_str().unwrap()),
                ("CODEX_HOME", fresh_codex_dir.to_str().unwrap()),
                ("APICLOUD_API_KEY", "sk-first-time-edge"),
                ("APICLOUD_EDGE_FALLBACK_BASE", &fallback_srv.origin()),
            ],
            &[],
            "a\n1\n",
        );
        assert_eq!(rc_ok, 0, "menu a fresh-user install failed: stdout={out_ok}\nstderr={err_ok}");
        assert!(out_ok.contains("SHA-256 校验通过"), "{out_ok}");
        assert!(out_ok.contains("先为您完成基础配置再开启本地加速"), "{out_ok}");
        let fresh_cfg = fs::read_to_string(fresh_codex_dir.join("config.toml")).unwrap();
        assert!(fresh_cfg.contains("model_provider = \"OpenAI\""), "{fresh_cfg}");
        assert!(fresh_cfg.contains("[model_providers.OpenAI]"), "{fresh_cfg}");
        assert!(fresh_cfg.contains("sk-first-time-edge"), "{fresh_cfg}");
        assert!(install_home.join(".local/bin/apicloud-edge").is_file());
        let mode = fs::metadata(install_home.join(".local/bin/apicloud-edge"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o755);
        let enabled_args = fs::read_to_string(&enable_marker).unwrap();
        assert!(
            enabled_args.contains(&format!("enable --upstream {}", origin_srv.origin())),
            "unexpected enable args: {enabled_args}"
        );

        // 5b-2 (M3): Stale `[model_providers.OpenAI]` with top-level `model_provider = "other"` MUST
        //     NOT bypass onboarding; menu a) -> 1) must activate `model_provider = "OpenAI"` first!
        let inactive_oai_codex = tmp.path().join("inactive_oai_codex_menu_a");
        fs::create_dir_all(&inactive_oai_codex).unwrap();
        fs::write(
            inactive_oai_codex.join("config.toml"),
            "model_provider = \"other\"\n\n[model_providers.OpenAI]\nbase_url = \"https://stale.example/v1\"\n",
        )
        .unwrap();
        let (rc_inact, out_inact, err_inact) = run_script_headless_pipe(
            &script,
            &[
                ("HOME", install_home.to_str().unwrap()),
                ("CODEX_HOME", inactive_oai_codex.to_str().unwrap()),
                ("APICLOUD_API_KEY", "sk-reactivated-oai"),
                ("APICLOUD_EDGE_FALLBACK_BASE", &fallback_srv.origin()),
            ],
            &[],
            "a\n1\n",
        );
        assert_eq!(
            rc_inact, 0,
            "menu a non-OpenAI provider onboarding failed: stdout={out_inact}\nstderr={err_inact}"
        );
        let reactivated_cfg = fs::read_to_string(inactive_oai_codex.join("config.toml")).unwrap();
        assert!(
            reactivated_cfg.contains("model_provider = \"OpenAI\""),
            "expected model_provider switched to OpenAI, got:\n{reactivated_cfg}"
        );
        assert!(reactivated_cfg.contains("sk-reactivated-oai"), "{reactivated_cfg}");

        // 5b-3 (M4): Placeholder key `sk-your-apicloud-key` MUST trigger onboarding (not bypass it!),
        //     while a real key inside inline table `model_providers = { OpenAI = { ... } }` MUST be
        //     detected by `detect_existing_key` without re-triggering onboarding!
        let placeholder_codex = tmp.path().join("placeholder_key_codex_menu_a");
        fs::create_dir_all(&placeholder_codex).unwrap();
        fs::write(
            placeholder_codex.join("config.toml"),
            format!(
                "model_provider = \"OpenAI\"\n\n[model_providers.OpenAI]\nbase_url = \"{}/v1\"\nexperimental_bearer_token = \"sk-your-apicloud-key\"\n",
                origin_srv.origin()
            ),
        )
        .unwrap();
        let (rc_ph, out_ph, err_ph) = run_script_headless_pipe(
            &script,
            &[
                ("HOME", install_home.to_str().unwrap()),
                ("CODEX_HOME", placeholder_codex.to_str().unwrap()),
                ("APICLOUD_API_KEY", "sk-real-key-after-placeholder"),
                ("APICLOUD_EDGE_FALLBACK_BASE", &fallback_srv.origin()),
            ],
            &[],
            "a\n1\n",
        );
        assert_eq!(rc_ph, 0, "placeholder onboarding failed: stdout={out_ph}\nstderr={err_ph}");
        assert!(out_ph.contains("先为您完成基础配置再开启本地加速"), "{out_ph}");
        let ph_cfg = fs::read_to_string(placeholder_codex.join("config.toml")).unwrap();
        assert!(ph_cfg.contains("sk-real-key-after-placeholder"), "{ph_cfg}");

        let inline_key_codex = tmp.path().join("inline_key_codex_menu_a");
        fs::create_dir_all(&inline_key_codex).unwrap();
        fs::write(
            inline_key_codex.join("config.toml"),
            format!(
                "model_provider = \"OpenAI\"\nmodel_providers = {{ OpenAI = {{ base_url = \"{}/v1\", experimental_bearer_token = \"sk-inline-real-key\" }} }}\n",
                origin_srv.origin()
            ),
        )
        .unwrap();
        let (rc_ik, out_ik, err_ik) = run_script_headless_pipe(
            &script,
            &[
                ("HOME", install_home.to_str().unwrap()),
                ("CODEX_HOME", inline_key_codex.to_str().unwrap()),
                ("APICLOUD_EDGE_FALLBACK_BASE", &fallback_srv.origin()),
            ],
            &[],
            "a\n1\n",
        );
        assert_eq!(rc_ik, 0, "inline-key existing config menu a failed: stdout={out_ik}\nstderr={err_ik}");
        assert!(
            !out_ik.contains("先为您完成基础配置再开启本地加速"),
            "valid inline-table key must NOT trigger redundant onboarding: {out_ik}"
        );

        // 5c. Primary origin returning SPA `200 text/html` for `/downloads/manifest.json` MUST ALSO
        //     automatically fall back to GitHub Release (`APICLOUD_EDGE_FALLBACK_BASE`) and succeed!
        let spa_origin_srv = MockRouterServer::start(|_path, _auth| {
            (
                "200 OK",
                "text/html; charset=utf-8",
                b"<!doctype html><html><body>APICloud SPA</body></html>".to_vec(),
            )
        });
        let spa_script = materialize_script(
            tmp.path(),
            &spa_origin_srv.origin(),
            &spa_origin_srv.base_url(),
        );
        let spa_home = tmp.path().join("install_home_spa");
        fs::create_dir_all(&spa_home).unwrap();
        let (rc_spa, out_spa, err_spa) = run_script_headless_pipe(
            &spa_script,
            &[
                ("HOME", spa_home.to_str().unwrap()),
                ("CODEX_HOME", fresh_codex_dir.to_str().unwrap()),
                ("APICLOUD_EDGE_FALLBACK_BASE", &fallback_srv.origin()),
            ],
            &[],
            "a\n1\n",
        );
        assert_eq!(
            rc_spa, 0,
            "SPA 200 text/html fallback failed: stdout={out_spa}\nstderr={err_spa}"
        );
        assert!(out_spa.contains("SPA HTML fallback"), "{out_spa}");
        assert!(spa_home.join(".local/bin/apicloud-edge").is_file());
    }
}
