use apicloud_core::error::{AppError, AppResult};
use redis::AsyncCommands;
use std::collections::HashMap;
use std::sync::LazyLock;

use crate::client::RedisPool;
use crate::lua::{
    account_concurrency_key, account_wait_order_key, api_key_quota_key, response_owner_key,
    sticky_session_key, user_quota_key,
};

static RELEASE_ACCOUNT_SLOT_SCRIPT: LazyLock<redis::Script> = LazyLock::new(|| {
    redis::Script::new(
        r#"
        local removed = redis.call('ZREM', KEYS[1], ARGV[1])
        if redis.call('ZCARD', KEYS[1]) == 0 then
            redis.call('ZREM', KEYS[2], KEYS[1])
        end
        if removed > 0 and redis.call('ZCARD', KEYS[3]) > 0 then
            redis.call('PUBLISH', 'apicloud:slot_released:' .. ARGV[2], '1')
        end
        return removed
        "#,
    )
});

static IP_RATE_LIMIT_SCRIPT: LazyLock<redis::Script> = LazyLock::new(|| {
    redis::Script::new(
        r#"
        local c = redis.call('INCR', KEYS[1])
        if c == 1 or redis.call('TTL', KEYS[1]) < 0 then
            redis.call('EXPIRE', KEYS[1], tonumber(ARGV[1]))
        end
        return c
        "#,
    )
});

static ACQUIRE_WS_INGRESS_LEASE_SCRIPT: LazyLock<redis::Script> = LazyLock::new(|| {
    redis::Script::new(
        r#"
        redis.call('ZREMRANGEBYSCORE', KEYS[1], '-inf', tonumber(ARGV[1]))
        local cur = redis.call('ZCARD', KEYS[1])
        if cur >= tonumber(ARGV[2]) then
            return 0
        end
        redis.call('ZADD', KEYS[1], tonumber(ARGV[1]) + tonumber(ARGV[3]), ARGV[4])
        redis.call('EXPIRE', KEYS[1], tonumber(ARGV[3]) + 30)
        return 1
        "#,
    )
});

static REFRESH_WS_INGRESS_LEASE_SCRIPT: LazyLock<redis::Script> = LazyLock::new(|| {
    redis::Script::new(
        r#"
        local updated = redis.call('ZADD', KEYS[1], 'XX', 'CH', tonumber(ARGV[1]) + tonumber(ARGV[2]), ARGV[3])
        if updated > 0 or redis.call('ZSCORE', KEYS[1], ARGV[3]) then
            redis.call('EXPIRE', KEYS[1], tonumber(ARGV[2]) + 30)
            return 1
        end
        return 0
        "#,
    )
});

static CLEAR_STICKY_CAS_SCRIPT: LazyLock<redis::Script> = LazyLock::new(|| {
    redis::Script::new(
        r#"
        if redis.call('GET', KEYS[1]) == ARGV[1] then
            return redis.call('DEL', KEYS[1])
        end
        return 0
        "#,
    )
});

static RELEASE_OAUTH_LOCK_CAS_SCRIPT: LazyLock<redis::Script> = LazyLock::new(|| {
    redis::Script::new(
        r#"
        if redis.call('GET', KEYS[1]) == ARGV[1] then
            return redis.call('DEL', KEYS[1])
        end
        return 0
        "#,
    )
});

/// Sliding-window IP rate limiter (atomic Lua INCR + EXPIRE, zero orphaned keys on crash).
pub async fn check_ip_rate_limit(
    redis: &RedisPool,
    prefix: &str,
    ip: &str,
    limit: u64,
    window_secs: u64,
) -> AppResult<bool> {
    let mut conn = redis.manager();
    let key = format!("ratelimit:{prefix}:{ip}");
    let count: u64 = IP_RATE_LIMIT_SCRIPT
        .key(&key)
        .arg(window_secs as i64)
        .invoke_async(&mut conn)
        .await
        .map_err(|e| AppError::Redis(format!("rate limit script failed: {e}")))?;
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

/// Distributed WebSocket ingress lease per API Key (atomic Lua; TTL 60s, refreshed every 20s).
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
    let ok: i64 = ACQUIRE_WS_INGRESS_LEASE_SCRIPT
        .key(&key)
        .arg(now_sec)
        .arg(max_conns as i64)
        .arg(ttl_sec)
        .arg(conn_id)
        .invoke_async(&mut conn)
        .await
        .map_err(|e| AppError::Redis(e.to_string()))?;
    Ok(ok == 1)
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
    let _: i64 = REFRESH_WS_INGRESS_LEASE_SCRIPT
        .key(&key)
        .arg(now_sec)
        .arg(ttl_sec)
        .arg(conn_id)
        .invoke_async(&mut conn)
        .await
        .map_err(|e| AppError::Redis(e.to_string()))?;
    Ok(())
}

/// Actively clear a sticky session binding when the pinned account suffers a post-commit overload
/// so the very next turn escapes immediately instead of getting stuck on an overloaded account (#9183).
/// When `expected_account_id` is provided, uses CAS so a newer healthy binding is never clobbered.
pub async fn clear_sticky_session(
    redis: &RedisPool,
    group_id: i64,
    session_hash: &str,
    expected_account_id: Option<i64>,
) -> AppResult<()> {
    if session_hash.is_empty() {
        return Ok(());
    }
    let mut conn = redis.manager();
    let key = sticky_session_key(group_id, session_hash);
    if let Some(aid) = expected_account_id {
        let _: i64 = CLEAR_STICKY_CAS_SCRIPT
            .key(&key)
            .arg(aid.to_string())
            .invoke_async(&mut conn)
            .await
            .map_err(|e| AppError::Redis(e.to_string()))?;
    } else {
        let _: i64 = conn
            .del(&key)
            .await
            .map_err(|e| AppError::Redis(e.to_string()))?;
    }
    Ok(())
}

/// Immediately release a single upstream account concurrency slot on failover retry
/// and wake up any FIFO sticky waiter on `apicloud:slot_released:{account_id}`.
pub async fn release_account_concurrency_slot(
    redis: &RedisPool,
    account_id: i64,
    req_id: &str,
) -> AppResult<()> {
    let mut conn = redis.manager();
    let conc_key = account_concurrency_key(account_id);
    let wait_key = account_wait_order_key(account_id);
    let _: i64 = RELEASE_ACCOUNT_SLOT_SCRIPT
        .key(&conc_key)
        .key("concurrency:account:active_index")
        .key(&wait_key)
        .arg(req_id)
        .arg(account_id.to_string())
        .invoke_async(&mut conn)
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

/// Distributed OAuth refresh lock (`SET key owner_token NX EX 30`) with CAS owner release.
pub async fn acquire_oauth_refresh_lock(
    redis: &RedisPool,
    account_id: i64,
    owner_token: &str,
) -> AppResult<bool> {
    let mut conn = redis.manager();
    let key = format!("oauth:refresh_lock:{account_id}");
    let ok: Option<String> = redis::cmd("SET")
        .arg(&key)
        .arg(owner_token)
        .arg("NX")
        .arg("EX")
        .arg(30)
        .query_async(&mut conn)
        .await
        .map_err(|e| AppError::Redis(e.to_string()))?;
    Ok(ok.is_some())
}

pub async fn release_oauth_refresh_lock(
    redis: &RedisPool,
    account_id: i64,
    owner_token: &str,
) -> AppResult<()> {
    let mut conn = redis.manager();
    let key = format!("oauth:refresh_lock:{account_id}");
    let _: i64 = RELEASE_OAUTH_LOCK_CAS_SCRIPT
        .key(&key)
        .arg(owner_token)
        .invoke_async(&mut conn)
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
