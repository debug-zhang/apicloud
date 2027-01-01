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

/// Read-only lookup of a sticky session binding (used for speculative upstream WS pre-dial).
pub async fn get_sticky_session(
    redis: &RedisPool,
    group_id: i64,
    session_hash: &str,
) -> AppResult<Option<i64>> {
    if session_hash.is_empty() {
        return Ok(None);
    }
    let mut conn = redis.manager();
    let key = sticky_session_key(group_id, session_hash);
    let raw: Option<String> = conn
        .get(&key)
        .await
        .map_err(|e| AppError::Redis(format!("{:?}", e.kind())))?;
    Ok(raw.and_then(|s| s.trim().parse::<i64>().ok()))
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{
        MockRespServer, cleanup_keys, connect_test_redis, global_redis_lock, unique_id,
    };
    use futures_util::StreamExt;
    use std::sync::Arc;
    use std::time::Duration;

    #[test]
    fn test_parse_response_owner_and_oauth_pkce_payload_edge_cases() {
        assert_eq!(parse_response_owner("10:20:30"), Some((10, 20, 30)));
        assert_eq!(parse_response_owner("10:20"), None);
        assert_eq!(parse_response_owner("abc:20:30"), None);
        assert_eq!(parse_response_owner("10:abc:30"), None);
        assert_eq!(parse_response_owner("10:20:abc"), None);
        assert_eq!(parse_response_owner(""), None);

        assert_eq!(parse_oauth_pkce_payload(None), None);
        assert_eq!(parse_oauth_pkce_payload(Some("not-json".into())), None);
        assert_eq!(
            parse_oauth_pkce_payload(Some(r#"{"code_verifier":"v","redirect_uri":"r"}"#.into())),
            None
        );
        assert_eq!(
            parse_oauth_pkce_payload(Some(r#"{"actor_user_id":1,"redirect_uri":"r"}"#.into())),
            None
        );
        assert_eq!(
            parse_oauth_pkce_payload(Some(r#"{"actor_user_id":1,"code_verifier":"v"}"#.into())),
            None
        );
        assert_eq!(
            parse_oauth_pkce_payload(Some(
                r#"{"actor_user_id":7,"code_verifier":"v1","redirect_uri":"https://cb"}"#.into()
            )),
            Some((7, "v1".into(), "https://cb".into()))
        );
    }

    #[tokio::test]
    async fn test_ip_rate_limit_and_rpm_rollback() {
        let pool = connect_test_redis().await;
        let id = unique_id();
        let prefix = format!("test_rl_{id}");
        let ip = "198.51.100.7";
        let rl_key = format!("ratelimit:{prefix}:{ip}");

        assert!(check_ip_rate_limit(&pool, &prefix, ip, 2, 60).await.unwrap());
        assert!(check_ip_rate_limit(&pool, &prefix, ip, 2, 60).await.unwrap());
        assert!(!check_ip_rate_limit(&pool, &prefix, ip, 2, 60).await.unwrap());

        // Simulate orphaned key without TTL (crash recovery branch TTL < 0)
        let mut conn = pool.manager();
        let _: () = redis::cmd("PERSIST")
            .arg(&rl_key)
            .query_async(&mut conn)
            .await
            .unwrap();
        let _ = check_ip_rate_limit(&pool, &prefix, ip, 10, 45).await.unwrap();
        let ttl: i64 = redis::cmd("TTL")
            .arg(&rl_key)
            .query_async(&mut conn)
            .await
            .unwrap();
        assert!(ttl > 0 && ttl <= 45);

        // RPM rollback: decrements positive counters, never goes below zero
        let uid = unique_id();
        let gid = unique_id();
        let bucket = 29_000_000i64;
        let u_rpm_k = format!("rpm:user:{uid}:{bucket}");
        let g_rpm_k = format!("rpm:group:{gid}:{bucket}");
        let _: () = conn.set(&u_rpm_k, 2i64).await.unwrap();
        let _: () = conn.set(&g_rpm_k, 1i64).await.unwrap();

        rollback_rpm_counters(&pool, uid, gid, bucket, true, true).await;
        assert_eq!(conn.get::<_, i64>(&u_rpm_k).await.unwrap(), 1);
        assert_eq!(conn.get::<_, i64>(&g_rpm_k).await.unwrap(), 0);

        // Calling again when group is already 0 must keep group at 0; also cover user-only rollback
        rollback_rpm_counters(&pool, uid, gid, bucket, false, true).await;
        assert_eq!(conn.get::<_, i64>(&u_rpm_k).await.unwrap(), 1);
        assert_eq!(conn.get::<_, i64>(&g_rpm_k).await.unwrap(), 0);
        rollback_rpm_counters(&pool, uid, gid, bucket, true, false).await;
        assert_eq!(conn.get::<_, i64>(&u_rpm_k).await.unwrap(), 0);

        cleanup_keys(&pool, &[rl_key, u_rpm_k, g_rpm_k]).await;
    }

    #[tokio::test]
    async fn test_response_owner_and_ws_ingress_dual_lease_no_arg_inversion() {
        let pool = connect_test_redis().await;
        let gid = unique_id();
        let uid = unique_id();
        let kid1 = unique_id();
        let kid2 = unique_id();
        let resp_id = format!("resp_test_{gid}");

        set_response_owner(&pool, gid, &resp_id, 55, uid, kid1, 30)
            .await
            .unwrap();
        let mut conn = pool.manager();
        let raw: String = conn
            .get(response_owner_key(gid, &resp_id))
            .await
            .unwrap();
        assert_eq!(parse_response_owner(&raw), Some((55, uid, kid1)));

        // WS ingress lease: verify (user_id, api_key_id) are NEVER inverted
        let now = 1_800_000_000i64;
        assert!(
            acquire_ws_ingress_lease(&pool, uid, kid1, "conn-1", 2, 2, now, 60)
                .await
                .unwrap()
        );
        let key1_k = format!("concurrency:ws_ingress:key:{kid1}");
        let key2_k = format!("concurrency:ws_ingress:key:{kid2}");
        let user_k = format!("concurrency:ws_ingress:user:{uid}");
        let wrong_key_k = format!("concurrency:ws_ingress:key:{uid}");
        let wrong_user_k = format!("concurrency:ws_ingress:user:{kid1}");

        let score_k: Option<f64> = conn.zscore(&key1_k, "conn-1").await.unwrap();
        let score_u: Option<f64> = conn.zscore(&user_k, "conn-1").await.unwrap();
        assert_eq!(score_k, Some((now + 60) as f64));
        assert_eq!(score_u, Some((now + 60) as f64));
        assert_eq!(conn.zscore::<_, _, Option<f64>>(&wrong_key_k, "conn-1").await.unwrap(), None);
        assert_eq!(conn.zscore::<_, _, Option<f64>>(&wrong_user_k, "conn-1").await.unwrap(), None);

        // R2-005: Second key of same user shares user cap (max_user=2)
        assert!(
            acquire_ws_ingress_lease(&pool, uid, kid2, "conn-2", 2, 2, now, 60)
                .await
                .unwrap()
        );
        // Third connection rejected by user cap even though kid2 has key headroom
        assert!(
            !acquire_ws_ingress_lease(&pool, uid, kid2, "conn-3", 2, 2, now, 60)
                .await
                .unwrap()
        );
        // Key cap rejection (max_key=1 while user has headroom)
        assert!(
            !acquire_ws_ingress_lease(&pool, uid, kid1, "conn-4", 1, 10, now, 60)
                .await
                .unwrap()
        );

        // Refresh active lease -> true & extends expiry
        assert!(
            refresh_ws_ingress_lease(&pool, uid, kid1, "conn-1", now + 30, 60)
                .await
                .unwrap()
        );
        assert_eq!(
            conn.zscore::<_, _, Option<f64>>(&key1_k, "conn-1").await.unwrap(),
            Some((now + 90) as f64)
        );

        // R2-030: Refresh evicted lease (removed from key or user side) -> false
        assert!(
            !refresh_ws_ingress_lease(&pool, uid, kid1, "conn-ghost", now + 30, 60)
                .await
                .unwrap()
        );
        let _: i64 = conn.zrem(&key2_k, "conn-2").await.unwrap();
        assert!(
            !refresh_ws_ingress_lease(&pool, uid, kid2, "conn-2", now + 30, 60)
                .await
                .unwrap()
        );

        // Release clears both layers
        release_ws_ingress_lease(&pool, uid, kid1, "conn-1")
            .await
            .unwrap();
        release_ws_ingress_lease(&pool, uid, kid2, "conn-2")
            .await
            .unwrap();
        assert_eq!(conn.zcard::<_, i64>(&key1_k).await.unwrap(), 0);
        assert_eq!(conn.zcard::<_, i64>(&user_k).await.unwrap(), 0);

        // Expired entries are purged on next acquire (also tests max_user_conns == 0 unlimited)
        assert!(
            acquire_ws_ingress_lease(&pool, uid, kid1, "conn-old", 1, 0, now, 10)
                .await
                .unwrap()
        );
        assert!(
            acquire_ws_ingress_lease(&pool, uid, kid1, "conn-new", 1, 0, now + 11, 60)
                .await
                .unwrap()
        );
        release_ws_ingress_lease(&pool, uid, kid1, "conn-new")
            .await
            .unwrap();

        cleanup_keys(
            &pool,
            &[response_owner_key(gid, &resp_id), key1_k, key2_k, user_k],
        )
        .await;
    }

    #[tokio::test]
    async fn test_refresh_request_slots_sticky_cas_account_release_and_cleanup() {
        let pool = connect_test_redis().await;
        let uid = unique_id();
        let kid = unique_id();
        let aid = unique_id();
        let gid = unique_id();
        let req_id = format!("req_{uid}");
        let mut conn = pool.manager();

        let u_conc = user_concurrency_key(uid);
        let a_conc = account_concurrency_key(aid);
        let u_inf_z = format!("inflight:user:{uid}");
        let u_inf_h = format!("inflight:user:amt:{uid}");
        let k_inf_z = format!("inflight:key:{kid}");
        let k_inf_h = format!("inflight:key:amt:{kid}");
        let wait_ord = account_wait_order_key(aid);
        let wait_lease = account_wait_lease_key(aid);
        let wait_seq = format!("wait_seq:account:{aid}");
        let last_used = format!("sched:acc:last_used:{aid}");

        // Seed slots & inflight
        let _: i64 = conn.zadd(&u_conc, &req_id, 1000).await.unwrap();
        let _: i64 = conn.zadd(&a_conc, &req_id, 1000).await.unwrap();
        let _: i64 = conn.zadd(&u_inf_z, &req_id, 1000).await.unwrap();
        let _: i64 = conn.hset(&u_inf_h, &req_id, "500").await.unwrap();
        let _: i64 = conn.zadd(&k_inf_z, &req_id, 1000).await.unwrap();
        let _: i64 = conn.hset(&k_inf_h, &req_id, "500").await.unwrap();

        // R2-028: Refresh request slots extends all 4 ZSETs when present
        refresh_request_slots(&pool, uid, kid, Some(aid), &req_id, 2000, 300)
            .await
            .unwrap();
        assert_eq!(conn.zscore::<_, _, Option<f64>>(&u_conc, &req_id).await.unwrap(), Some(2300.0));
        assert_eq!(conn.zscore::<_, _, Option<f64>>(&a_conc, &req_id).await.unwrap(), Some(2300.0));
        assert_eq!(conn.zscore::<_, _, Option<f64>>(&u_inf_z, &req_id).await.unwrap(), Some(2300.0));
        assert_eq!(conn.zscore::<_, _, Option<f64>>(&k_inf_z, &req_id).await.unwrap(), Some(2300.0));

        // Calling with None account_id & non-existent req_id does not fabricate entries
        refresh_request_slots(&pool, uid, kid, None, "nonexistent", 2500, 30)
            .await
            .unwrap();
        assert_eq!(conn.zscore::<_, _, Option<f64>>(&u_conc, "nonexistent").await.unwrap(), None);

        // Sticky session get & clear: empty hash no-op, get reads binding, CAS mismatch preserves, CAS match deletes, None deletes
        assert_eq!(get_sticky_session(&pool, gid, "").await.unwrap(), None);
        assert_eq!(get_sticky_session(&pool, gid, "sess_hash").await.unwrap(), None);
        clear_sticky_session(&pool, gid, "", Some(aid)).await.unwrap();
        let sk = sticky_session_key(gid, "sess_hash");
        let _: () = conn.set_ex(&sk, aid.to_string(), 120).await.unwrap();
        assert_eq!(get_sticky_session(&pool, gid, "sess_hash").await.unwrap(), Some(aid));
        clear_sticky_session(&pool, gid, "sess_hash", Some(aid + 1))
            .await
            .unwrap();
        assert_eq!(conn.get::<_, Option<String>>(&sk).await.unwrap(), Some(aid.to_string()));
        clear_sticky_session(&pool, gid, "sess_hash", Some(aid))
            .await
            .unwrap();
        assert_eq!(conn.get::<_, Option<String>>(&sk).await.unwrap(), None);

        let _: () = conn.set_ex(&sk, aid.to_string(), 120).await.unwrap();
        clear_sticky_session(&pool, gid, "sess_hash", None).await.unwrap();
        assert_eq!(conn.get::<_, Option<String>>(&sk).await.unwrap(), None);

        // release_account_concurrency_slot publishes wakeup when wait_order non-empty and never removes others
        let _: i64 = conn.zadd(&a_conc, "other_req", 3000).await.unwrap();
        let _: i64 = conn.zadd(&wait_ord, "waiter_1", 1).await.unwrap();
        let mut pubsub = pool.client().get_async_pubsub().await.unwrap();
        let ch = format!("apicloud:slot_released:{aid}");
        pubsub.subscribe(&ch).await.unwrap();
        let mut stream = pubsub.into_on_message();

        // Wrong req_id does not remove other_req
        release_account_concurrency_slot(&pool, aid, "wrong_req")
            .await
            .unwrap();
        assert_eq!(conn.zcard::<_, i64>(&a_conc).await.unwrap(), 2);

        // Real req_id removes itself and notifies waiter
        release_account_concurrency_slot(&pool, aid, &req_id)
            .await
            .unwrap();
        assert_eq!(conn.zcard::<_, i64>(&a_conc).await.unwrap(), 1);
        assert!(conn.zscore::<_, _, Option<f64>>(&a_conc, "other_req").await.unwrap().is_some());
        let msg = tokio::time::timeout(Duration::from_secs(2), stream.next())
            .await
            .expect("wakeup published")
            .unwrap();
        assert_eq!(msg.get_channel_name(), ch);

        // R2-258: cleanup_account_redis_keys deletes all 5 keys
        let _: i64 = conn.zadd(&wait_lease, "waiter_1", 9999).await.unwrap();
        let _: () = conn.set(&wait_seq, 5).await.unwrap();
        let _: () = conn.set(&last_used, 12345).await.unwrap();
        cleanup_account_redis_keys(&pool, aid).await.unwrap();
        for (idx, k) in [&a_conc, &wait_ord, &wait_lease, &wait_seq, &last_used]
            .iter()
            .enumerate()
        {
            let exists: i64 = conn.exists(k).await.unwrap();
            assert_eq!(exists, 0, "expected account redis key #{idx} to be deleted");
        }

        // Delete user/key quota cache helpers
        let uk = user_quota_key(uid);
        let kk = api_key_quota_key(kid);
        let _: () = conn.hset(&uk, "limit_1d", "100").await.unwrap();
        let _: () = conn.hset(&kk, "limit_1d", "100").await.unwrap();
        delete_user_quota_cache(&pool, uid).await.unwrap();
        delete_api_key_quota_cache(&pool, kid).await.unwrap();
        assert_eq!(conn.exists::<_, i64>(&uk).await.unwrap(), 0);
        assert_eq!(conn.exists::<_, i64>(&kk).await.unwrap(), 0);

        cleanup_keys(&pool, &[u_conc, u_inf_z, u_inf_h, k_inf_z, k_inf_h, sk]).await;
    }

    #[tokio::test]
    async fn test_oauth_lock_cas_batch_counts_manifest_scan_and_pkce_atomic_getdel() {
        let _guard = global_redis_lock().lock().await;
        let pool = connect_test_redis().await;
        let mut conn = pool.manager();

        // 1. OAuth refresh lock CAS ownership
        let aid = unique_id();
        assert!(acquire_oauth_refresh_lock(&pool, aid, "owner-A").await.unwrap());
        assert!(!acquire_oauth_refresh_lock(&pool, aid, "owner-B").await.unwrap());
        // Wrong owner cannot release lock
        release_oauth_refresh_lock(&pool, aid, "owner-B").await.unwrap();
        assert!(!acquire_oauth_refresh_lock(&pool, aid, "owner-B").await.unwrap());
        // Right owner releases lock
        release_oauth_refresh_lock(&pool, aid, "owner-A").await.unwrap();
        assert!(acquire_oauth_refresh_lock(&pool, aid, "owner-B").await.unwrap());
        release_oauth_refresh_lock(&pool, aid, "owner-B").await.unwrap();

        // 2. Batch concurrency + wait queue depths
        assert!(
            get_account_concurrency_and_wait_batch(&pool, &[], 1000)
                .await
                .unwrap()
                .0
                .is_empty()
        );
        let a1 = unique_id();
        let a2 = unique_id();
        let _: i64 = conn.zadd(account_concurrency_key(a1), "expired", 1000).await.unwrap();
        let _: i64 = conn.zadd(account_concurrency_key(a1), "active1", 1001).await.unwrap();
        let _: i64 = conn.zadd(account_concurrency_key(a1), "active2", 2000).await.unwrap();
        let _: i64 = conn.zadd(account_wait_order_key(a1), "w1", 1).await.unwrap();
        let _: i64 = conn.zadd(account_wait_order_key(a1), "w2", 2).await.unwrap();
        let _: i64 = conn.zadd(account_concurrency_key(a2), "active3", 1500).await.unwrap();

        let (conc_map, wait_map) =
            get_account_concurrency_and_wait_batch(&pool, &[a1, a2], 1000)
                .await
                .unwrap();
        assert_eq!(conc_map.get(&a1), Some(&2));
        assert_eq!(conc_map.get(&a2), Some(&1));
        assert_eq!(wait_map.get(&a1), Some(&2));
        assert_eq!(wait_map.get(&a2), Some(&0));

        let conc_only = get_account_concurrency_batch(&pool, &[a1, a2], 1000)
            .await
            .unwrap();
        assert_eq!(conc_only, conc_map);

        cleanup_account_redis_keys(&pool, a1).await.unwrap();
        cleanup_account_redis_keys(&pool, a2).await.unwrap();

        // 3. Models manifest L2 cache + multi-page SCAN invalidation (> 120 keys)
        let sentinel_other = format!("other:sentinel:{}", unique_id());
        let _: () = conn.set_ex(&sentinel_other, "keep", 120).await.unwrap();
        let sample_key = format!("models:codex:test:{}:0", unique_id());
        set_models_manifest_cache(&pool, &sample_key, r#"{"models":[]}"#, 5)
            .await
            .unwrap();
        assert_eq!(
            get_models_manifest_cache(&pool, &sample_key).await.unwrap(),
            Some(r#"{"models":[]}"#.into())
        );
        for i in 1..=125 {
            let k = format!("models:codex:batch:{aid}:{i}");
            set_models_manifest_cache(&pool, &k, "v", 60).await.unwrap();
        }
        invalidate_models_manifest_l2(&pool).await.unwrap();
        assert_eq!(
            get_models_manifest_cache(&pool, &sample_key).await.unwrap(),
            None
        );
        assert_eq!(
            conn.get::<_, Option<String>>(&sentinel_other).await.unwrap(),
            Some("keep".into())
        );
        cleanup_keys(&pool, &[sentinel_other]).await;

        // 4. OAuth PKCE: store -> peek (non-destructive) -> concurrent GETDEL single-shot consume (R2-014, R2-027)
        let state_tok = format!("pkce_state_{}", unique_id());
        store_oauth_pkce_state(&pool, &state_tok, 42, "verifier-xyz", "https://cb.local", 120)
            .await
            .unwrap();
        let p1 = peek_oauth_pkce_state(&pool, &state_tok).await.unwrap();
        let p2 = peek_oauth_pkce_state(&pool, &state_tok).await.unwrap();
        assert_eq!(
            p1,
            Some((42, "verifier-xyz".into(), "https://cb.local".into()))
        );
        assert_eq!(p2, p1);

        // 20 concurrent consumers race on GETDEL: strictly 1 wins, 19 get None
        let pool_arc = Arc::new(pool.clone());
        let mut futs = Vec::new();
        for _ in 0..20 {
            let pa = pool_arc.clone();
            let st = state_tok.clone();
            futs.push(tokio::spawn(async move {
                consume_oauth_pkce_state(&pa, &st).await.unwrap()
            }));
        }
        let mut winners = 0usize;
        for f in futs {
            if let Some((actor, ver, redir)) = f.await.unwrap() {
                assert_eq!(actor, 42);
                assert_eq!(ver, "verifier-xyz");
                assert_eq!(redir, "https://cb.local");
                winners += 1;
            }
        }
        assert_eq!(winners, 1, "GETDEL must allow strictly one single-shot consume");
        assert_eq!(peek_oauth_pkce_state(&pool, &state_tok).await.unwrap(), None);
        assert_eq!(consume_oauth_pkce_state(&pool, &state_tok).await.unwrap(), None);
    }

    #[tokio::test]
    async fn test_state_redis_error_paths_via_mock_server() {
        let mock = MockRespServer::start(|cmd, _| match cmd {
            "CLIENT" | "SELECT" | "AUTH" => Some(b"+OK\r\n".to_vec()),
            "HELLO" => Some(b"-ERR unknown command\r\n".to_vec()),
            _ => Some(b"-ERR injected_state_fault\r\n".to_vec()),
        })
        .await;
        let pool = RedisPool::connect(&mock.url).await.unwrap();

        assert!(check_ip_rate_limit(&pool, "p", "1.2.3.4", 5, 60).await.is_err());
        rollback_rpm_counters(&pool, 1, 1, 100, true, true).await;
        assert!(set_response_owner(&pool, 1, "resp_1", 1, 1, 1, 60).await.is_err());
        assert!(acquire_ws_ingress_lease(&pool, 1, 1, "c1", 1, 1, 100, 60).await.is_err());
        assert!(refresh_ws_ingress_lease(&pool, 1, 1, "c1", 100, 60).await.is_err());
        assert!(release_ws_ingress_lease(&pool, 1, 1, "c1").await.is_err());
        assert!(refresh_request_slots(&pool, 1, 1, Some(1), "r1", 100, 60).await.is_err());
        assert!(clear_sticky_session(&pool, 1, "h1", Some(1)).await.is_err());
        assert!(clear_sticky_session(&pool, 1, "h1", None).await.is_err());
        assert!(release_account_concurrency_slot(&pool, 1, "r1").await.is_err());
        assert!(cleanup_account_redis_keys(&pool, 1).await.is_err());
        assert!(delete_user_quota_cache(&pool, 1).await.is_err());
        assert!(delete_api_key_quota_cache(&pool, 1).await.is_err());
        assert!(acquire_oauth_refresh_lock(&pool, 1, "tok").await.is_err());
        assert!(release_oauth_refresh_lock(&pool, 1, "tok").await.is_err());
        assert!(get_account_concurrency_and_wait_batch(&pool, &[1], 100).await.is_err());
        assert!(get_models_manifest_cache(&pool, "k").await.is_err());
        assert!(set_models_manifest_cache(&pool, "k", "v", 60).await.is_err());
        assert!(invalidate_models_manifest_l2(&pool).await.is_err());
        assert!(store_oauth_pkce_state(&pool, "s", 1, "v", "r", 60).await.is_err());
        assert!(peek_oauth_pkce_state(&pool, "s").await.is_err());
        assert!(consume_oauth_pkce_state(&pool, "s").await.is_err());

        // Cover DEL failure inside invalidate_models_manifest_l2 after SCAN succeeds with keys
        let mock_scan_del_err = MockRespServer::start(|cmd, _| match cmd {
            "CLIENT" | "SELECT" | "AUTH" => Some(b"+OK\r\n".to_vec()),
            "HELLO" => Some(b"-ERR unknown command\r\n".to_vec()),
            "SCAN" => Some(b"*2\r\n$1\r\n0\r\n*1\r\n$15\r\nmodels:codex:k1\r\n".to_vec()),
            "DEL" => Some(b"-ERR del_failed\r\n".to_vec()),
            _ => Some(b"+OK\r\n".to_vec()),
        })
        .await;
        let pool_del_err = RedisPool::connect(&mock_scan_del_err.url).await.unwrap();
        assert!(invalidate_models_manifest_l2(&pool_del_err).await.is_err());
    }
}
