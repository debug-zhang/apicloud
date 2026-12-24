use apicloud_core::error::{AppError, AppResult};
use redis::aio::ConnectionManager;
use redis::Client;
use std::sync::Arc;

#[derive(Clone)]
pub struct RedisPool {
    client: Client,
    manager: ConnectionManager,
}

impl RedisPool {
    pub async fn connect(redis_url: &str) -> AppResult<Self> {
        let client = Client::open(redis_url)
            .map_err(|e| AppError::Redis(format!("Invalid Redis URL: {e}")))?;
        let manager = ConnectionManager::new(client.clone())
            .await
            .map_err(|e| AppError::Redis(format!("Failed to connect Redis: {e}")))?;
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
            .map_err(|e| AppError::Redis(format!("Redis PING failed: {e}")))?;
        if pong != "PONG" {
            return Err(AppError::Redis(format!("Unexpected PING reply: {pong}")));
        }
        Ok(())
    }
}

pub type SharedRedis = Arc<RedisPool>;
