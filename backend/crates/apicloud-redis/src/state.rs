use apicloud_core::error::{AppError, AppResult};
use redis::AsyncCommands;
use std::collections::HashMap;

use crate::client::RedisPool;
use crate::lua::{
    account_concurrency_key, api_key_quota_key, response_owner_key, user_quota_key,
};

/// Sliding-window IP rate limiter (protects registration, OTP, login, /key-lookup, /v1/usage*).
pub async fn check_ip_rate_limit(
    redis: &RedisPool,
    prefix: &str,
    ip: &str,
    limit: u64,
    window_secs: u64,
) -> AppResult<bool> {
    let mut conn = redis.manager();
    let key = format!("ratelimit:{prefix}:{ip}");
    let count: u64 = conn
        .incr(&key, 1u64)
        .await
        .map_err(|e| AppError::Redis(format!("rate limit INCR failed: {e}")))?;
    if count == 1 {
        let _: bool = conn
            .expire(&key, window_secs as i64)
            .await
            .map_err(|e| AppError::Redis(format!("rate limit EXPIRE failed: {e}")))?;
    }
    Ok(count <= limit)
}

/// Persist `previous_response_id -> account_id|user_id|api_key_id` for Layer 1 routing.
pub async fn set_response_owner(
    redis: &RedisPool,
    group_id: i64,
    response_id: &str,
    account_id: i64,
    user_id: i64,
    api_key_id: i64,
    ttl_sec: u64,
) -> AppResult<()> {
    let mut conn = redis.manager();
    let val = format!("{account_id}:{user_id}:{api_key_id}");
    let _: () = conn
        .set_ex(response_owner_key(group_id, response_id), val, ttl_sec)
        .await
        .map_err(|e| AppError::Redis(format!("set_response_owner failed: {e}")))?;
    Ok(())
}

pub fn parse_response_owner(raw: &str) -> Option<(i64, i64, i64)> {
    let mut parts = raw.split(':');
    let a = parts.next()?.parse().ok()?;
    let u = parts.next()?.parse().ok()?;
    let k = parts.next()?.parse().ok()?;
    Some((a, u, k))
}

/// Distributed WebSocket ingress lease per API Key (TTL 60s, refreshed every 20s).
pub async fn acquire_ws_ingress_lease(
    redis: &RedisPool,
    api_key_id: i64,
    conn_id: &str,
    max_conns: usize,
    now_sec: i64,
    ttl_sec: i64,
) -> AppResult<bool> {
    let mut conn = redis.manager();
    let key = format!("concurrency:ws_ingress:key:{api_key_id}");
    let _: i64 = conn
        .zrembyscore(&key, "-inf", now_sec)
        .await
        .map_err(|e| AppError::Redis(e.to_string()))?;
    let cur: usize = conn
        .zcard(&key)
        .await
        .map_err(|e| AppError::Redis(e.to_string()))?;
    if cur >= max_conns {
        return Ok(false);
    }
    let _: () = conn
        .zadd(&key, conn_id, now_sec + ttl_sec)
        .await
        .map_err(|e| AppError::Redis(e.to_string()))?;
    let _: bool = conn
        .expire(&key, ttl_sec + 30)
        .await
        .map_err(|e| AppError::Redis(e.to_string()))?;
    Ok(true)
}

pub async fn refresh_ws_ingress_lease(
    redis: &RedisPool,
    api_key_id: i64,
    conn_id: &str,
    now_sec: i64,
    ttl_sec: i64,
) -> AppResult<()> {
    let mut conn = redis.manager();
    let key = format!("concurrency:ws_ingress:key:{api_key_id}");
    let _: () = conn
        .zadd(&key, conn_id, now_sec + ttl_sec)
        .await
        .map_err(|e| AppError::Redis(e.to_string()))?;
    Ok(())
}

pub async fn release_ws_ingress_lease(
    redis: &RedisPool,
    api_key_id: i64,
    conn_id: &str,
) -> AppResult<()> {
    let mut conn = redis.manager();
    let key = format!("concurrency:ws_ingress:key:{api_key_id}");
    let _: i64 = conn
        .zrem(&key, conn_id)
        .await
        .map_err(|e| AppError::Redis(e.to_string()))?;
    Ok(())
}

/// Delete user/key quota hash strictly on explicit Admin Quota Reset (paired with PG quota_reset_at).
pub async fn delete_user_quota_cache(redis: &RedisPool, user_id: i64) -> AppResult<()> {
    let mut conn = redis.manager();
    let _: i64 = conn
        .del(user_quota_key(user_id))
        .await
        .map_err(|e| AppError::Redis(e.to_string()))?;
    Ok(())
}

pub async fn delete_api_key_quota_cache(redis: &RedisPool, api_key_id: i64) -> AppResult<()> {
    let mut conn = redis.manager();
    let _: i64 = conn
        .del(api_key_quota_key(api_key_id))
        .await
        .map_err(|e| AppError::Redis(e.to_string()))?;
    Ok(())
}

/// Distributed OAuth refresh lock (`SET NX EX 30`).
pub async fn acquire_oauth_refresh_lock(redis: &RedisPool, account_id: i64) -> AppResult<bool> {
    let mut conn = redis.manager();
    let key = format!("oauth:refresh_lock:{account_id}");
    let ok: Option<String> = redis::cmd("SET")
        .arg(&key)
        .arg("1")
        .arg("NX")
        .arg("EX")
        .arg(30)
        .query_async(&mut conn)
        .await
        .map_err(|e| AppError::Redis(e.to_string()))?;
    Ok(ok.is_some())
}

pub async fn release_oauth_refresh_lock(redis: &RedisPool, account_id: i64) -> AppResult<()> {
    let mut conn = redis.manager();
    let _: i64 = conn
        .del(format!("oauth:refresh_lock:{account_id}"))
        .await
        .map_err(|e| AppError::Redis(e.to_string()))?;
    Ok(())
}

/// Batch-read current concurrency counts across a list of account IDs in 1 pipelined RTT.
pub async fn get_account_concurrency_batch(
    redis: &RedisPool,
    account_ids: &[i64],
    now_sec: i64,
) -> AppResult<HashMap<i64, i64>> {
    if account_ids.is_empty() {
        return Ok(HashMap::new());
    }
    let mut conn = redis.manager();
    let mut pipe = redis::pipe();
    for &aid in account_ids {
        pipe.zcount(account_concurrency_key(aid), now_sec + 1, "+inf");
    }
    let counts: Vec<i64> = pipe
        .query_async(&mut conn)
        .await
        .map_err(|e| AppError::Redis(format!("concurrency batch failed: {e}")))?;
    let mut out = HashMap::with_capacity(account_ids.len());
    for (aid, cnt) in account_ids.iter().copied().zip(counts) {
        out.insert(aid, cnt);
    }
    Ok(out)
}

/// Redis-backed Codex Manifest cache (keyed by group_policy_hash + client_version + format).
pub async fn get_models_manifest_cache(redis: &RedisPool, cache_key: &str) -> AppResult<Option<String>> {
    let mut conn = redis.manager();
    let val: Option<String> = conn
        .get(cache_key)
        .await
        .map_err(|e| AppError::Redis(e.to_string()))?;
    Ok(val)
}

pub async fn set_models_manifest_cache(
    redis: &RedisPool,
    cache_key: &str,
    payload: &str,
    ttl_sec: u64,
) -> AppResult<()> {
    let mut conn = redis.manager();
    let _: () = conn
        .set_ex(cache_key, payload, ttl_sec)
        .await
        .map_err(|e| AppError::Redis(e.to_string()))?;
    Ok(())
}
