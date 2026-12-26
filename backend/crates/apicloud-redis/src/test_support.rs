use crate::client::RedisPool;
use std::sync::atomic::{AtomicI64, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::tcp::OwnedReadHalf;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Mutex, Notify};

static NEXT_ID: AtomicI64 = AtomicI64::new(910_000_000);
static GLOBAL_REDIS_LOCK: OnceLock<Mutex<()>> = OnceLock::new();

pub fn global_redis_lock() -> &'static Mutex<()> {
    GLOBAL_REDIS_LOCK.get_or_init(|| Mutex::new(()))
}

pub fn unique_id() -> i64 {
    let pid_salt = (std::process::id() as i64 % 1000) * 100_000;
    pid_salt + NEXT_ID.fetch_add(1, Ordering::Relaxed)
}

pub fn assert_safe_redis_url(redis_url: &str) {
    let allow_destructive = std::env::var("APICLOUD_ALLOW_DESTRUCTIVE_TESTS")
        .ok()
        .map(|v| matches!(v.as_str(), "1" | "true" | "TRUE" | "yes"))
        .unwrap_or(false);
    if allow_destructive {
        return;
    }
    let redis_db = redis_url
        .rsplit('/')
        .next()
        .unwrap_or("0")
        .split('?')
        .next()
        .unwrap_or("0");
    assert!(
        !redis_db.is_empty() && redis_db != "0",
        "Refusing to run apicloud-redis tests against Redis DB 0 (F-055). Set TEST_REDIS_URL to an isolated DB (e.g. .../11)."
    );
}

pub fn test_redis_url() -> String {
    let url = std::env::var("TEST_REDIS_URL")
        .expect("TEST_REDIS_URL must be explicitly set for apicloud-redis tests");
    assert_safe_redis_url(&url);
    url
}

pub async fn connect_test_redis() -> RedisPool {
    let url = test_redis_url();
    RedisPool::connect(&url)
        .await
        .expect("connect TEST_REDIS_URL")
}

/// Delete a list of test keys cleanly without touching other keys in DB.
pub async fn cleanup_keys(pool: &RedisPool, keys: &[String]) {
    if keys.is_empty() {
        return;
    }
    let mut conn = pool.manager();
    let _: Result<i64, _> = redis::cmd("DEL").arg(keys).query_async(&mut conn).await;
}

/// Parse exactly ONE complete RESP2 array/inline command frame from a buffered reader,
/// properly supporting pipelined commands (`SELECT` + `CLIENT SETINFO`, `MULTI`/`EXEC`, etc.).
async fn read_resp_command(reader: &mut BufReader<OwnedReadHalf>) -> Option<String> {
    let mut line = String::new();
    let n = reader.read_line(&mut line).await.ok()?;
    if n == 0 {
        return None;
    }
    let trimmed = line.trim_end_matches(['\r', '\n']);
    if let Some(rest) = trimmed.strip_prefix('*') {
        let count: usize = rest.parse().ok()?;
        let mut cmd_name: Option<String> = None;
        for i in 0..count {
            let mut len_line = String::new();
            if reader.read_line(&mut len_line).await.ok()? == 0 {
                return None;
            }
            let len_str = len_line.trim_end_matches(['\r', '\n']);
            let bulk_len: isize = len_str.strip_prefix('$')?.parse().ok()?;
            if bulk_len < 0 {
                continue;
            }
            let mut data = vec![0u8; bulk_len as usize + 2]; // payload + \r\n
            reader.read_exact(&mut data).await.ok()?;
            if i == 0 {
                let raw = String::from_utf8_lossy(&data[..bulk_len as usize]);
                cmd_name = Some(raw.to_ascii_uppercase());
            }
        }
        cmd_name
    } else {
        trimmed
            .split_whitespace()
            .next()
            .map(|s| s.to_ascii_uppercase())
    }
}

/// Lightweight programmable RESP server for injecting protocol/error faults into RedisPool / Lua / PubSub.
pub struct MockRespServer {
    pub url: String,
    handle: tokio::task::JoinHandle<()>,
}

impl Drop for MockRespServer {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

impl MockRespServer {
    /// Start a mock RESP server where `responder` receives `(cmd_name, call_index)` and returns
    /// `Some(raw_resp_bytes)` to write or `None` to immediately drop the TCP connection.
    pub async fn start<F>(responder: F) -> Self
    where
        F: Fn(&str, usize) -> Option<Vec<u8>> + Send + Sync + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let responder = Arc::new(responder);
        let counter = Arc::new(AtomicUsize::new(0));
        let handle = tokio::spawn(async move {
            loop {
                let Ok((socket, _)) = listener.accept().await else {
                    break;
                };
                let responder = responder.clone();
                let counter = counter.clone();
                tokio::spawn(async move {
                    let (rd, mut wr) = socket.into_split();
                    let mut reader = BufReader::new(rd);
                    while let Some(cmd) = read_resp_command(&mut reader).await {
                        let idx = counter.fetch_add(1, Ordering::SeqCst);
                        match responder(&cmd, idx) {
                            Some(bytes) => {
                                if wr.write_all(&bytes).await.is_err() {
                                    break;
                                }
                            }
                            None => break,
                        }
                    }
                });
            }
        });
        Self {
            url: format!("redis://127.0.0.1:{}/11", addr.port()),
            handle,
        }
    }
}

/// Controllable TCP relay pointing to the real TEST_REDIS_URL so we can inject real disconnect/reconnect
/// cycles into `spawn_pubsub_listener_with_resync` without affecting Redis itself.
pub struct ControllableRedisProxy {
    pub url: String,
    drop_notify: Arc<Notify>,
    handle: tokio::task::JoinHandle<()>,
}

impl Drop for ControllableRedisProxy {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

impl ControllableRedisProxy {
    pub async fn start_from_test_url() -> Self {
        let real_url = test_redis_url();
        let without_scheme = real_url
            .strip_prefix("redis://")
            .or_else(|| real_url.strip_prefix("rediss://"))
            .expect("redis scheme");
        let (auth_part, host_and_db) = match without_scheme.rsplit_once('@') {
            Some((a, h)) => (Some(a.to_string()), h),
            None => (None, without_scheme),
        };
        let (host_port, db_suffix) = match host_and_db.split_once('/') {
            Some((hp, db)) => (hp.to_string(), format!("/{db}")),
            None => (host_and_db.to_string(), String::new()),
        };

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let local_port = listener.local_addr().unwrap().port();
        let drop_notify = Arc::new(Notify::new());

        let dn = drop_notify.clone();
        let target = host_port.clone();
        let handle = tokio::spawn(async move {
            loop {
                let Ok((mut inbound, _)) = listener.accept().await else {
                    break;
                };
                let Ok(mut outbound) = TcpStream::connect(&target).await else {
                    drop(inbound);
                    continue;
                };
                let dn_conn = dn.clone();
                tokio::spawn(async move {
                    tokio::select! {
                        _ = tokio::io::copy_bidirectional(&mut inbound, &mut outbound) => {}
                        _ = dn_conn.notified() => {}
                    }
                });
            }
        });

        let proxy_url = match auth_part {
            Some(a) => format!("redis://{a}@127.0.0.1:{local_port}{db_suffix}"),
            None => format!("redis://127.0.0.1:{local_port}{db_suffix}"),
        };
        Self {
            url: proxy_url,
            drop_notify,
            handle,
        }
    }

    pub fn cut_connections(&self) {
        self.drop_notify.notify_waiters();
    }
}
