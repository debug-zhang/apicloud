use apicloud_core::error::{AppError, AppResult};
use redis::aio::{ConnectionManager, ConnectionManagerConfig};
use redis::Client;
use std::sync::Arc;
use std::time::Duration;

#[derive(Clone)]
pub struct RedisPool {
    client: Client,
    manager: ConnectionManager,
}

impl RedisPool {
    /// Connect to Redis with explicit connection & response timeouts (R2-074, R2-192)
    /// and bounded exponential reconnect backoff (factor=2, max_delay=2s) so a half-open
    /// TCP socket or transient blip never hangs the gateway for 60s+ per retry.
    pub async fn connect(redis_url: &str) -> AppResult<Self> {
        let config = ConnectionManagerConfig::new()
            .set_connection_timeout(Some(Duration::from_secs(5)))
            .set_response_timeout(Some(Duration::from_secs(5)))
            .set_exponent_base(2.0)
            .set_max_delay(Duration::from_millis(2_000));
        Self::connect_with_config(redis_url, config).await
    }

    async fn connect_with_config(
        redis_url: &str,
        config: ConnectionManagerConfig,
    ) -> AppResult<Self> {
        let client = Client::open(redis_url)
            .map_err(|_| AppError::Redis("Invalid Redis URL configuration".to_string()))?;
        let manager = ConnectionManager::new_with_config(client.clone(), config)
            .await
            .map_err(|e| AppError::Redis(format!("Failed to connect Redis: {:?}", e.kind())))?;
        Ok(Self { client, manager })
    }

    pub fn manager(&self) -> ConnectionManager {
        self.manager.clone()
    }

    pub fn client(&self) -> &Client {
        &self.client
    }

    pub async fn ping(&self) -> AppResult<()> {
        let mut conn = self.manager();
        let pong: String = redis::cmd("PING")
            .query_async(&mut conn)
            .await
            .map_err(|e| AppError::Redis(format!("Redis PING failed: {:?}", e.kind())))?;
        if pong != "PONG" {
            return Err(AppError::Redis(format!("Unexpected PING reply: {pong}")));
        }
        Ok(())
    }
}

pub type SharedRedis = Arc<RedisPool>;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{MockRespServer, connect_test_redis};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[tokio::test]
    async fn test_connect_invalid_url_and_unreachable_and_tls_scheme() {
        let err = RedisPool::connect("not-a-valid-redis-url").await.err().unwrap();
        assert!(matches!(err, AppError::Redis(ref m) if m.contains("Invalid Redis URL")));

        let fast_cfg = ConnectionManagerConfig::new()
            .set_connection_timeout(Some(Duration::from_millis(500)))
            .set_response_timeout(Some(Duration::from_millis(500)))
            .set_number_of_retries(0);

        // 1. Auth rejection on MockRespServer -> Failed to connect Redis immediately
        let mock_reject = MockRespServer::start(|cmd, _| match cmd {
            "AUTH" => Some(b"-WRONGPASS invalid username-password pair\r\n".to_vec()),
            "HELLO" => Some(b"-ERR unknown command\r\n".to_vec()),
            _ => Some(b"-ERR rejected\r\n".to_vec()),
        })
        .await;
        let auth_url = mock_reject.url.replace("redis://", "redis://:badpass@");
        let err = RedisPool::connect_with_config(&auth_url, fast_cfg.clone())
            .await
            .err()
            .unwrap();
        assert!(
            matches!(err, AppError::Redis(ref m) if m.contains("Failed to connect Redis")),
            "got {err:?}"
        );

        // 2. rediss:// TLS scheme parses & initiates TLS handshake (fails cleanly against non-TLS socket)
        let tls_url = mock_reject.url.replace("redis://", "rediss://");
        let err = RedisPool::connect_with_config(&tls_url, fast_cfg)
            .await
            .err()
            .unwrap();
        assert!(
            matches!(err, AppError::Redis(ref m) if m.contains("Failed to connect Redis")),
            "got {err:?}"
        );
    }

    #[tokio::test]
    async fn test_connect_and_ping_success_and_clone() {
        let pool = connect_test_redis().await;
        let cloned = pool.clone();
        assert!(cloned.ping().await.is_ok());
        let _mgr = cloned.manager();
        let _cli = cloned.client();
    }

    #[tokio::test]
    async fn test_ping_unexpected_reply_and_redis_error_branches() {
        // 1. Unexpected PING reply branch ("NOT_PONG")
        let mock_weird = MockRespServer::start(|cmd, _| match cmd {
            "CLIENT" | "SELECT" | "AUTH" => Some(b"+OK\r\n".to_vec()),
            "HELLO" => Some(b"-ERR unknown command\r\n".to_vec()),
            "PING" => Some(b"+NOT_PONG\r\n".to_vec()),
            _ => Some(b"+OK\r\n".to_vec()),
        })
        .await;
        let pool = RedisPool::connect(&mock_weird.url).await.unwrap();
        let err = pool.ping().await.unwrap_err();
        assert!(
            matches!(err, AppError::Redis(ref m) if m.contains("Unexpected PING reply: NOT_PONG")),
            "got {err:?}"
        );

        // 2. PING command failure branch
        let ping_calls = Arc::new(AtomicUsize::new(0));
        let pc = ping_calls.clone();
        let mock_err = MockRespServer::start(move |cmd, _| match cmd {
            "CLIENT" | "SELECT" | "AUTH" => Some(b"+OK\r\n".to_vec()),
            "HELLO" => Some(b"-ERR unknown command\r\n".to_vec()),
            "PING" => {
                let _ = pc.fetch_add(1, Ordering::SeqCst);
                Some(b"-ERR mock_ping_failed\r\n".to_vec())
            }
            _ => Some(b"+OK\r\n".to_vec()),
        })
        .await;
        let pool_err = RedisPool::connect(&mock_err.url).await.unwrap();
        let err = pool_err.ping().await.unwrap_err();
        assert!(
            matches!(err, AppError::Redis(ref m) if m.contains("Redis PING failed")),
            "got {err:?}"
        );
    }
}
