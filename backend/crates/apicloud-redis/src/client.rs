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
    /// so a half-open TCP socket never hangs the entire gateway indefinitely.
    pub async fn connect(redis_url: &str) -> AppResult<Self> {
        let client = Client::open(redis_url)
            .map_err(|_| AppError::Redis("Invalid Redis URL configuration".to_string()))?;
        let config = ConnectionManagerConfig::new()
            .set_connection_timeout(Duration::from_secs(5))
            .set_response_timeout(Duration::from_secs(5));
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
