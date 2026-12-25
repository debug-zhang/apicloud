use apicloud_core::error::{AppError, AppResult};
use redis::AsyncCommands;
use std::collections::HashMap;
use std::sync::LazyLock;

use crate::client::RedisPool;
use crate::lua::{
    account_concurrency_key, account_wait_lease_key, account_wait_order_key, api_key_quota_key,
    response_owner_key, sticky_session_key, user_concurrency_key, user_quota_key,
};

static RELEASE_ACCOUNT_SLOT_SCRIPT: LazyLock<redis::Script> = LazyLock::new(|| {
    redis::Script::new(
        r#"
        local removed = redis.call('ZREM', KEYS[1], ARGV[1])
        if removed > 0 and redis.call('ZCARD', KEYS[2]) > 0 then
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

/// Atomic dual-layer (API Key + User) WebSocket ingress lease acquisition (R2-005).
static ACQUIRE_WS_INGRESS_LEASE_SCRIPT: LazyLock<redis::Script> = LazyLock::new(|| {
    redis::Script::new(
        r#"
        local now_sec = tonumber(ARGV[1])
        local max_key = tonumber(ARGV[2])
        local max_user = tonumber(ARGV[3])
        local ttl = tonumber(ARGV[4])
        local conn_id = ARGV[5]

        redis.call('ZREMRANGEBYSCORE', KEYS[1], '-inf', now_sec)
        redis.call('ZREMRANGEBYSCORE', KEYS[2], '-inf', now_sec)

        if redis.call('ZCARD', KEYS[1]) >= max_key then
            return 0
        end
        if max_user > 0 and redis.call('ZCARD', KEYS[2]) >= max_user then
            return 0
        end

        local exp = now_sec + ttl
        redis.call('ZADD', KEYS[1], exp, conn_id)
        redis.call('EXPIRE', KEYS[1], ttl + 30)
        redis.call('ZADD', KEYS[2], exp, conn_id)
        redis.call('EXPIRE', KEYS[2], ttl + 30)
        return 1
        "#,
    )
});

/// Atomic dual-layer WebSocket lease refresh returning 1 if active or 0 if evicted (R2-030, R2-203).
static REFRESH_WS_INGRESS_LEASE_SCRIPT: LazyLock<redis::Script> = LazyLock::new(|| {
    redis::Script::new(
        r#"
        local now_sec = tonumber(ARGV[1])
        local ttl = tonumber(ARGV[2])
        local conn_id = ARGV[3]
        local exp = now_sec + ttl

        local k_ok = redis.call('ZSCORE', KEYS[1], conn_id)
        local u_ok = redis.call('ZSCORE', KEYS[2], conn_id)
        if not k_ok or not u_ok then
            return 0
        end
        redis.call('ZADD', KEYS[1], 'XX', exp, conn_id)
        redis.call('EXPIRE', KEYS[1], ttl + 30)
        redis.call('ZADD', KEYS[2], 'XX', exp, conn_id)
        redis.call('EXPIRE', KEYS[2], ttl + 30)
        return 1
        "#,
    )
});

/// Refresh active request concurrency & inflight slot leases for long-running streams >900s (R2-028).
static REFRESH_REQUEST_SLOTS_SCRIPT: LazyLock<redis::Script> = LazyLock::new(|| {
    redis::Script::new(
        r#"
        local req_id = ARGV[1]
        local exp = tonumber(ARGV[2])
        local ttl = tonumber(ARGV[3])
        local has_acc = ARGV[4] == '1'

        if redis.call('ZSCORE', KEYS[1], req_id) then
            redis.call('ZADD', KEYS[1], 'XX', exp, req_id)
            redis.call('EXPIRE', KEYS[1], ttl + 60)
        end
        if has_acc and redis.call('ZSCORE', KEYS[2], req_id) then
            redis.call('ZADD', KEYS[2], 'XX', exp, req_id)
            redis.call('EXPIRE', KEYS[2], ttl + 60)
        end
        if redis.call('ZSCORE', KEYS[3], req_id) then
            redis.call('ZADD', KEYS[3], 'XX', exp, req_id)
            redis.call('EXPIRE', KEYS[3], ttl + 60)
            redis.call('EXPIRE', KEYS[4], ttl + 60)
        end
        if redis.call('ZSCORE', KEYS[5], req_id) then
            redis.call('ZADD', KEYS[5], 'XX', exp, req_id)
            redis.call('EXPIRE', KEYS[5], ttl + 60)
            redis.call('EXPIRE', KEYS[6], ttl + 60)
        end
        return 1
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

static DECR_RPM_IF_POS_SCRIPT: LazyLock<redis::Script> = LazyLock::new(|| {
    redis::Script::new(
        r#"
        local v = tonumber(redis.call('GET', KEYS[1]) or '0') or 0
        if v > 0 then
            return redis.call('DECR', KEYS[1])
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
        .map_err(|e| AppError::Redis(format!("rate limit script failed: {:?}", e.kind())))?;
    Ok(count <= limit)
}

/// Roll back user/group RPM counter when a request fails purely in routing/pool unavailability (503)
/// without ever reaching upstream (R2-239).
pub async fn rollback_rpm_counters(
    redis: &RedisPool,
    user_id: i64,
    group_id: i64,
    min_bucket: i64,
    has_user_rpm: bool,
    has_group_rpm: bool,
) {
    let mut conn = redis.manager();
    if has_user_rpm {
        let key = format!("rpm:user:{user_id}:{min_bucket}");
        let _: Result<i64, _> = DECR_RPM_IF_POS_SCRIPT.key(&key).invoke_async(&mut conn).await;
    }
    if has_group_rpm {
        let key = format!("rpm:group:{group_id}:{min_bucket}");
        let _: Result<i64, _> = DECR_RPM_IF_POS_SCRIPT.key(&key).invoke_async(&mut conn).await;
    }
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
        .set_ex(
            response_owner_key(group_id, response_id),
            val,
            ttl_sec.max(60),
        )
        .await
        .map_err(|e| AppError::Redis(format!("set_response_owner failed: {:?}", e.kind())))?;
    Ok(())
}

pub fn parse_response_owner(raw: &str) -> Option<(i64, i64, i64)> {
    let mut parts = raw.split(':');
    let a = parts.next()?.parse().ok()?;
    let u = parts.next()?.parse().ok()?;
    let k = parts.next()?.parse().ok()?;
    Some((a, u, k))
}

/// Distributed WebSocket ingress lease enforced at BOTH API Key and User dimensions (R2-005).
#[allow(clippy::too_many_arguments)]
pub async fn acquire_ws_ingress_lease(
    redis: &RedisPool,
    user_id: i64,
    api_key_id: i64,
    conn_id: &str,
    max_key_conns: usize,
    max_user_conns: usize,
    now_sec: i64,
    ttl_sec: i64,
) -> AppResult<bool> {
    let mut conn = redis.manager();
    let key_k = format!("concurrency:ws_ingress:key:{api_key_id}");
    let user_k = format!("concurrency:ws_ingress:user:{user_id}");
    let ok: i64 = ACQUIRE_WS_INGRESS_LEASE_SCRIPT
        .key(&key_k)
        .key(&user_k)
        .arg(now_sec)
        .arg(max_key_conns as i64)
        .arg(max_user_conns as i64)
        .arg(ttl_sec.max(10))
        .arg(conn_id)
        .invoke_async(&mut conn)
        .await
        .map_err(|e| AppError::Redis(format!("{:?}", e.kind())))?;
    Ok(ok == 1)
}

/// Refresh dual-layer WS ingress lease; returns `Ok(false)` if the lease was evicted (R2-030, R2-203).
pub async fn refresh_ws_ingress_lease(
    redis: &RedisPool,
    user_id: i64,
    api_key_id: i64,
    conn_id: &str,
    now_sec: i64,
    ttl_sec: i64,
) -> AppResult<bool> {
    let mut conn = redis.manager();
    let key_k = format!("concurrency:ws_ingress:key:{api_key_id}");
    let user_k = format!("concurrency:ws_ingress:user:{user_id}");
    let ok: i64 = REFRESH_WS_INGRESS_LEASE_SCRIPT
        .key(&key_k)
        .key(&user_k)
        .arg(now_sec)
        .arg(ttl_sec.max(10))
        .arg(conn_id)
        .invoke_async(&mut conn)
        .await
        .map_err(|e| AppError::Redis(format!("{:?}", e.kind())))?;
    Ok(ok == 1)
}

pub async fn release_ws_ingress_lease(
    redis: &RedisPool,
    user_id: i64,
    api_key_id: i64,
    conn_id: &str,
) -> AppResult<()> {
    let mut conn = redis.manager();
    let key_k = format!("concurrency:ws_ingress:key:{api_key_id}");
    let user_k = format!("concurrency:ws_ingress:user:{user_id}");
    let mut pipe = redis::pipe();
    pipe.atomic()
        .zrem(&key_k, conn_id)
        .ignore()
        .zrem(&user_k, conn_id)
        .ignore();
    pipe.query_async::<()>(&mut conn)
        .await
        .map_err(|e| AppError::Redis(format!("{:?}", e.kind())))?;
    Ok(())
}

/// Renew user/account concurrency and inflight reservation TTLs for long-running streams (R2-028).
pub async fn refresh_request_slots(
    redis: &RedisPool,
    user_id: i64,
    api_key_id: i64,
    account_id: Option<i64>,
    req_id: &str,
    now_sec: i64,
    ttl_sec: u64,
) -> AppResult<()> {
    let mut conn = redis.manager();
    let (has_acc, acc_k) = match account_id {
        Some(aid) => ("1", account_concurrency_key(aid)),
        None => ("0", "concurrency:account:none".to_string()),
    };
    let ttl = ttl_sec.max(60) as i64;
    let _: i64 = REFRESH_REQUEST_SLOTS_SCRIPT
        .key(user_concurrency_key(user_id))
        .key(acc_k)
        .key(format!("inflight:user:{user_id}"))
        .key(format!("inflight:user:amt:{user_id}"))
        .key(format!("inflight:key:{api_key_id}"))
        .key(format!("inflight:key:amt:{api_key_id}"))
        .arg(req_id)
        .arg(now_sec + ttl)
        .arg(ttl)
        .arg(has_acc)
        .invoke_async(&mut conn)
        .await
        .map_err(|e| AppError::Redis(format!("{:?}", e.kind())))?;
    Ok(())
}

/// Actively clear a sticky session binding when the pinned account suffers a post-commit overload.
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
            .map_err(|e| AppError::Redis(format!("{:?}", e.kind())))?;
    } else {
        let _: i64 = conn
            .del(&key)
            .await
            .map_err(|e| AppError::Redis(format!("{:?}", e.kind())))?;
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
        .key(&wait_key)
        .arg(req_id)
        .arg(account_id.to_string())
        .invoke_async(&mut conn)
        .await
        .map_err(|e| AppError::Redis(format!("{:?}", e.kind())))?;
    Ok(())
}

/// Clean up auxiliary Redis keys associated with a deleted account (R2-258).
pub async fn cleanup_account_redis_keys(redis: &RedisPool, account_id: i64) -> AppResult<()> {
    let mut conn = redis.manager();
    let keys = [
        account_concurrency_key(account_id),
        account_wait_order_key(account_id),
        account_wait_lease_key(account_id),
        format!("wait_seq:account:{account_id}"),
        format!("sched:acc:last_used:{account_id}"),
    ];
    let _: i64 = conn
        .del(&keys)
        .await
        .map_err(|e| AppError::Redis(format!("{:?}", e.kind())))?;
    Ok(())
}

/// Delete user/key quota hash strictly on explicit Admin Quota Reset or deletion.
pub async fn delete_user_quota_cache(redis: &RedisPool, user_id: i64) -> AppResult<()> {
    let mut conn = redis.manager();
    let _: i64 = conn
        .del(user_quota_key(user_id))
        .await
        .map_err(|e| AppError::Redis(format!("{:?}", e.kind())))?;
    Ok(())
}

pub async fn delete_api_key_quota_cache(redis: &RedisPool, api_key_id: i64) -> AppResult<()> {
    let mut conn = redis.manager();
    let _: i64 = conn
        .del(api_key_quota_key(api_key_id))
        .await
        .map_err(|e| AppError::Redis(format!("{:?}", e.kind())))?;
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
        .map_err(|e| AppError::Redis(format!("{:?}", e.kind())))?;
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
        .map_err(|e| AppError::Redis(format!("{:?}", e.kind())))?;
    Ok(())
}

/// Batch-read current concurrency counts AND sticky wait queue depths across accounts in 1 pipelined RTT (R2-067, R2-070).
pub async fn get_account_concurrency_and_wait_batch(
    redis: &RedisPool,
    account_ids: &[i64],
    now_sec: i64,
) -> AppResult<(HashMap<i64, i64>, HashMap<i64, i64>)> {
    if account_ids.is_empty() {
        return Ok((HashMap::new(), HashMap::new()));
    }
    let mut conn = redis.manager();
    let mut pipe = redis::pipe();
    for &aid in account_ids {
        pipe.zcount(account_concurrency_key(aid), now_sec + 1, "+inf");
    }
    for &aid in account_ids {
        pipe.zcard(account_wait_order_key(aid));
    }
    let counts: Vec<i64> = pipe
        .query_async(&mut conn)
        .await
        .map_err(|e| AppError::Redis(format!("concurrency batch failed: {:?}", e.kind())))?;
    let n = account_ids.len();
    let mut conc_out = HashMap::with_capacity(n);
    let mut wait_out = HashMap::with_capacity(n);
    for (i, &aid) in account_ids.iter().enumerate() {
        conc_out.insert(aid, counts.get(i).copied().unwrap_or(0));
        wait_out.insert(aid, counts.get(n + i).copied().unwrap_or(0));
    }
    Ok((conc_out, wait_out))
}

/// Backward-compatible wrapper returning only concurrency counts.
pub async fn get_account_concurrency_batch(
    redis: &RedisPool,
    account_ids: &[i64],
    now_sec: i64,
) -> AppResult<HashMap<i64, i64>> {
    let (conc, _) = get_account_concurrency_and_wait_batch(redis, account_ids, now_sec).await?;
    Ok(conc)
}

/// Redis-backed Codex Manifest cache (keyed by group_policy_hash + client_version + format).
pub async fn get_models_manifest_cache(redis: &RedisPool, cache_key: &str) -> AppResult<Option<String>> {
    let mut conn = redis.manager();
    let val: Option<String> = conn
        .get(cache_key)
        .await
        .map_err(|e| AppError::Redis(format!("{:?}", e.kind())))?;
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
        .set_ex(cache_key, payload, ttl_sec.max(10))
        .await
        .map_err(|e| AppError::Redis(format!("{:?}", e.kind())))?;
    Ok(())
}

/// Non-blocking SCAN-based eviction of Redis L2 Codex models manifest cache keys (R2-023).
pub async fn invalidate_models_manifest_l2(redis: &RedisPool) -> AppResult<()> {
    let mut conn = redis.manager();
    let mut cursor: u64 = 0;
    loop {
        let (next_cursor, keys): (u64, Vec<String>) = redis::cmd("SCAN")
            .arg(cursor)
            .arg("MATCH")
            .arg("models:codex:*")
            .arg("COUNT")
            .arg(100)
            .query_async(&mut conn)
            .await
            .map_err(|e| AppError::Redis(format!("{:?}", e.kind())))?;
        if !keys.is_empty() {
            let _: i64 = conn
                .del(&keys)
                .await
                .map_err(|e| AppError::Redis(format!("{:?}", e.kind())))?;
        }
        if next_cursor == 0 {
            break;
        }
        cursor = next_cursor;
    }
    Ok(())
}

/// Store OAuth PKCE state in Redis bound to the initiating admin user_id (R2-014, R2-027).
pub async fn store_oauth_pkce_state(
    redis: &RedisPool,
    state_token: &str,
    actor_user_id: i64,
    code_verifier: &str,
    redirect_uri: &str,
    ttl_sec: u64,
) -> AppResult<()> {
    let mut conn = redis.manager();
    let key = format!("oauth:pkce:{state_token}");
    let payload = serde_json::json!({
        "actor_user_id": actor_user_id,
        "code_verifier": code_verifier,
        "redirect_uri": redirect_uri,
    })
    .to_string();
    let _: () = conn
        .set_ex(&key, payload, ttl_sec.max(60))
        .await
        .map_err(|e| AppError::Redis(format!("{:?}", e.kind())))?;
    Ok(())
}

fn parse_oauth_pkce_payload(raw: Option<String>) -> Option<(i64, String, String)> {
    let s = raw?;
    let v = serde_json::from_str::<serde_json::Value>(&s).ok()?;
    let actor = v.get("actor_user_id").and_then(|x| x.as_i64())?;
    let verifier = v
        .get("code_verifier")
        .and_then(|x| x.as_str())?
        .to_string();
    let redirect = v
        .get("redirect_uri")
        .and_then(|x| x.as_str())?
        .to_string();
    Some((actor, verifier, redirect))
}

/// Peek OAuth PKCE state from Redis without consuming it yet (validates params before consuming, R2-027).
pub async fn peek_oauth_pkce_state(
    redis: &RedisPool,
    state_token: &str,
) -> AppResult<Option<(i64, String, String)>> {
    let mut conn = redis.manager();
    let key = format!("oauth:pkce:{state_token}");
    let raw: Option<String> = conn
        .get(&key)
        .await
        .map_err(|e| AppError::Redis(format!("{:?}", e.kind())))?;
    Ok(parse_oauth_pkce_payload(raw))
}

/// Atomically consume OAuth PKCE state in Redis via single-shot `GETDEL` (eliminates replay races, R2-014).
pub async fn consume_oauth_pkce_state(
    redis: &RedisPool,
    state_token: &str,
) -> AppResult<Option<(i64, String, String)>> {
    let mut conn = redis.manager();
    let key = format!("oauth:pkce:{state_token}");
    let raw: Option<String> = redis::cmd("GETDEL")
        .arg(&key)
        .query_async(&mut conn)
        .await
        .map_err(|e| AppError::Redis(format!("{:?}", e.kind())))?;
    Ok(parse_oauth_pkce_payload(raw))
}
