use apicloud_core::crypto::hash_api_key;
use apicloud_core::error::{AppError, AppResult};
use apicloud_core::validation::validate_response_id;
use redis::Script;
use std::sync::LazyLock;

use crate::client::RedisPool;

static ADMIT_SCRIPT: LazyLock<Script> =
    LazyLock::new(|| Script::new(include_str!("../lua/admit_request.lua")));
static HYDRATE_SCRIPT: LazyLock<Script> =
    LazyLock::new(|| Script::new(include_str!("../lua/hydrate_quota_cache.lua")));
static UPDATE_LIMITS_SCRIPT: LazyLock<Script> =
    LazyLock::new(|| Script::new(include_str!("../lua/update_quota_limits.lua")));
static TRY_STICKY_SCRIPT: LazyLock<Script> =
    LazyLock::new(|| Script::new(include_str!("../lua/try_acquire_sticky.lua")));
static ACQUIRE_TOPK_SCRIPT: LazyLock<Script> =
    LazyLock::new(|| Script::new(include_str!("../lua/acquire_topk_account.lua")));
static SETTLE_SCRIPT: LazyLock<Script> =
    LazyLock::new(|| Script::new(include_str!("../lua/settle_request.lua")));

/// Atomic sticky wait queue removal with successor wakeup (R2-067, R2-256).
static LEAVE_STICKY_WAIT_SCRIPT: LazyLock<Script> = LazyLock::new(|| {
    Script::new(
        r#"
        local r1 = redis.call('ZREM', KEYS[1], ARGV[1])
        redis.call('ZREM', KEYS[2], ARGV[1])
        if r1 > 0 and redis.call('ZCARD', KEYS[1]) > 0 then
            redis.call('PUBLISH', 'apicloud:slot_released:' .. ARGV[2], '1')
        end
        return r1
        "#,
    )
});

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AdmitOutcome {
    Allowed {
        sticky_account_id: Option<i64>,
        response_owner_raw: Option<String>,
    },
    CacheMiss {
        which: String, // "user" | "key" | "both"
    },
    Rejected {
        code: String,
        detail: String,
    },
}

#[derive(Debug, Clone)]
pub struct AdmitParams {
    pub user_id: i64,
    pub api_key_id: i64,
    pub group_id: i64,
    pub req_id: String,
    pub user_concurrency_limit: i32,
    pub slot_ttl_sec: u64,
    pub user_rpm_limit: i32, // -1 = unlimited
    pub group_rpm_limit: i32, // -1 = unlimited (R2-066)
    pub est_cost_micros: i64,
    pub inflight_ttl_sec: u64,
    pub now_sec: i64,
    pub today_midnight_tz_sec: i64,
    pub week_monday_midnight_tz_sec: i64,
    pub sticky_session_hash: Option<String>,
    pub previous_response_id: Option<String>,
}

#[derive(Debug, Clone)]
pub struct QuotaHydration {
    pub limit_5h: i64,
    pub limit_1d: i64,
    pub limit_7d: i64,
    pub limit_total: i64,
    pub usage_5h: i64,
    pub usage_1d: i64,
    pub usage_7d: i64,
    pub usage_total: i64,
    pub win_5h: i64,
    pub win_1d: i64,
    pub win_7d: i64,
    /// ABA quota reset timestamp in Unix epoch seconds (`0` if never reset) (R2-017).
    pub reset_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StickyAcquireOutcome {
    Acquired { current_concurrency: i64 },
    WaitEnqueued { queue_len: i64 },
    WaitKeep { queue_len: i64 },
    WaitFull { queue_len: i64 },
}

#[derive(Debug, Clone)]
pub struct SettleParams {
    pub user_id: i64,
    pub api_key_id: i64,
    pub group_id: i64,
    pub req_id: String,
    pub actual_cost_micros: i64,
    pub now_sec: i64,
    pub admitted_at_sec: i64,
    pub today_midnight_tz_sec: i64,
    pub week_monday_midnight_tz_sec: i64,
    pub account_id: Option<i64>,
    pub sticky_session_hash: Option<String>,
    pub sticky_ttl_sec: u64,
    pub expected_prev_sticky_account: Option<i64>,
}

pub fn user_quota_key(uid: i64) -> String {
    format!("quota:user:{uid}")
}

pub fn api_key_quota_key(kid: i64) -> String {
    format!("quota:key:{kid}")
}

pub fn user_concurrency_key(uid: i64) -> String {
    format!("concurrency:user:{uid}")
}

pub fn account_concurrency_key(aid: i64) -> String {
    format!("concurrency:account:{aid}")
}

pub fn account_wait_order_key(aid: i64) -> String {
    format!("wait_order:account:{aid}")
}

pub fn account_wait_lease_key(aid: i64) -> String {
    format!("wait_lease:account:{aid}")
}

pub fn sticky_session_key(gid: i64, hash: &str) -> String {
    format!("sticky_session:{gid}:{hash}")
}

/// Bounded-length Redis key for `previous_response_id` (R2-245):
/// Valid short response IDs (`<= 128` visible ASCII) are used directly; any oversized or unusual
/// value is hashed to a fixed 32-char hex digest so untrusted payloads can never bloat Redis keys.
pub fn response_owner_key(gid: i64, resp_id: &str) -> String {
    if let Some(clean) = validate_response_id(resp_id) {
        format!("openai:resp:{gid}:{clean}")
    } else {
        let digest = hash_api_key(resp_id);
        let mut hex = String::with_capacity(32);
        for b in &digest[..16] {
            use std::fmt::Write as _;
            let _ = write!(&mut hex, "{b:02x}");
        }
        format!("openai:resp:{gid}:h:{hex}")
    }
}

pub async fn admit_request(redis: &RedisPool, p: &AdmitParams) -> AppResult<AdmitOutcome> {
    let mut conn = redis.manager();
    let min_bucket = p.now_sec / 60;
    let (has_sticky, sticky_k) = match &p.sticky_session_hash {
        Some(h) if !h.is_empty() => ("1", sticky_session_key(p.group_id, h)),
        _ => ("0", "sticky_session:none".to_string()),
    };
    // R2-245: Only query Redis response_owner when previous_response_id passes strict validation
    let (has_resp, resp_k) = match p
        .previous_response_id
        .as_deref()
        .and_then(validate_response_id)
    {
        Some(rid) => ("1", response_owner_key(p.group_id, rid)),
        None => ("0", "openai:resp:none".to_string()),
    };
    let safe_est = p.est_cost_micros.max(0);

    let res: Vec<String> = ADMIT_SCRIPT
        .key(user_quota_key(p.user_id))
        .key(api_key_quota_key(p.api_key_id))
        .key(user_concurrency_key(p.user_id))
        .key(format!("inflight:user:{}", p.user_id))
        .key(format!("inflight:user:amt:{}", p.user_id))
        .key(format!("rpm:user:{}:{min_bucket}", p.user_id))
        .key(sticky_k)
        .key(resp_k)
        .key(format!("inflight:key:{}", p.api_key_id))
        .key(format!("inflight:key:amt:{}", p.api_key_id))
        .key(format!("rpm:group:{}:{min_bucket}", p.group_id))
        .arg(&p.req_id)
        .arg(p.user_concurrency_limit.max(1))
        .arg(p.slot_ttl_sec.max(10))
        .arg(p.user_rpm_limit)
        .arg(safe_est.to_string())
        .arg(p.inflight_ttl_sec.max(10))
        .arg(p.now_sec)
        .arg(p.today_midnight_tz_sec)
        .arg(has_sticky)
        .arg(has_resp)
        .arg(p.week_monday_midnight_tz_sec)
        .arg(p.group_rpm_limit)
        .invoke_async(&mut conn)
        .await
        .map_err(|e| AppError::Redis(format!("admit_request Lua failed: {:?}", e.kind())))?;

    if res.len() < 3 {
        return Err(AppError::Redis(format!(
            "Unexpected admit_request response: {res:?}"
        )));
    }
    match res[0].as_str() {
        "OK" => {
            let sticky_account_id = if res[1].is_empty() {
                None
            } else {
                res[1].parse::<i64>().ok()
            };
            let response_owner_raw = if res[2].is_empty() {
                None
            } else {
                Some(res[2].clone())
            };
            Ok(AdmitOutcome::Allowed {
                sticky_account_id,
                response_owner_raw,
            })
        }
        "ERR" if res[1] == "CACHE_MISS" => Ok(AdmitOutcome::CacheMiss {
            which: res[2].clone(),
        }),
        "ERR" => Ok(AdmitOutcome::Rejected {
            code: res[1].clone(),
            detail: res[2].clone(),
        }),
        other => Err(AppError::Redis(format!("Unknown admit status: {other}"))),
    }
}

pub async fn hydrate_quota_cache(
    redis: &RedisPool,
    key: &str,
    h: &QuotaHydration,
    ttl_sec: u64,
) -> AppResult<bool> {
    let mut conn = redis.manager();
    let safe_ttl = ttl_sec.max(60);
    let written: i64 = HYDRATE_SCRIPT
        .key(key)
        .arg(h.limit_5h.to_string())
        .arg(h.limit_1d.to_string())
        .arg(h.limit_7d.to_string())
        .arg(h.limit_total.to_string())
        .arg(h.usage_5h.to_string())
        .arg(h.usage_1d.to_string())
        .arg(h.usage_7d.to_string())
        .arg(h.usage_total.to_string())
        .arg(h.win_5h.to_string())
        .arg(h.win_1d.to_string())
        .arg(h.win_7d.to_string())
        .arg(safe_ttl)
        .arg(h.reset_at.max(0).to_string())
        .invoke_async(&mut conn)
        .await
        .map_err(|e| AppError::Redis(format!("hydrate_quota_cache failed: {:?}", e.kind())))?;
    Ok(written == 1)
}

pub async fn update_quota_limits_in_place(
    redis: &RedisPool,
    key: &str,
    limit_5h: i64,
    limit_1d: i64,
    limit_7d: i64,
    limit_total: i64,
) -> AppResult<bool> {
    let mut conn = redis.manager();
    let updated: i64 = UPDATE_LIMITS_SCRIPT
        .key(key)
        .arg(limit_5h.to_string())
        .arg(limit_1d.to_string())
        .arg(limit_7d.to_string())
        .arg(limit_total.to_string())
        .invoke_async(&mut conn)
        .await
        .map_err(|e| AppError::Redis(format!("update_quota_limits failed: {:?}", e.kind())))?;
    Ok(updated == 1)
}

#[allow(clippy::too_many_arguments)]
pub async fn try_acquire_sticky(
    redis: &RedisPool,
    account_id: i64,
    req_id: &str,
    account_concurrency: i32,
    slot_ttl_sec: u64,
    max_waiting: usize,
    _now_sec: i64,
    _now_ms: i64,
    lease_ttl_ms: i64,
) -> AppResult<StickyAcquireOutcome> {
    let mut conn = redis.manager();
    let clamped_waiting = max_waiting.min(1000) as i64;
    let res: Vec<String> = TRY_STICKY_SCRIPT
        .key(account_concurrency_key(account_id))
        .key(account_wait_order_key(account_id))
        .key(account_wait_lease_key(account_id))
        .key(format!("wait_seq:account:{account_id}"))
        .arg(req_id)
        .arg(account_concurrency.max(1))
        .arg(slot_ttl_sec.max(10))
        .arg(clamped_waiting)
        .arg(lease_ttl_ms.max(500))
        .arg(account_id.to_string())
        .invoke_async(&mut conn)
        .await
        .map_err(|e| AppError::Redis(format!("try_acquire_sticky failed: {:?}", e.kind())))?;

    if res.len() < 2 {
        return Err(AppError::Redis(format!(
            "Unexpected try_acquire_sticky response: {res:?}"
        )));
    }
    let count = res[1].parse::<i64>().map_err(|_| {
        AppError::Redis(format!(
            "Malformed try_acquire_sticky count: {:?}",
            res[1]
        ))
    })?;
    match res[0].as_str() {
        "ACQUIRED" => Ok(StickyAcquireOutcome::Acquired {
            current_concurrency: count,
        }),
        "WAIT_ENQUEUED" => Ok(StickyAcquireOutcome::WaitEnqueued { queue_len: count }),
        "WAIT_KEEP" => Ok(StickyAcquireOutcome::WaitKeep { queue_len: count }),
        "WAIT_FULL" => Ok(StickyAcquireOutcome::WaitFull { queue_len: count }),
        other => Err(AppError::Redis(format!("Unknown sticky status: {other}"))),
    }
}

/// Atomically remove a waiter from both wait_order and wait_lease and wake successor (R2-067, R2-256).
pub async fn leave_sticky_wait_queue(
    redis: &RedisPool,
    account_id: i64,
    req_id: &str,
) -> AppResult<()> {
    let mut conn = redis.manager();
    let _: i64 = LEAVE_STICKY_WAIT_SCRIPT
        .key(account_wait_order_key(account_id))
        .key(account_wait_lease_key(account_id))
        .arg(req_id)
        .arg(account_id.to_string())
        .invoke_async(&mut conn)
        .await
        .map_err(|e| AppError::Redis(format!("leave_sticky_wait_queue failed: {:?}", e.kind())))?;
    Ok(())
}

/// Acquire a slot from Top-K candidate accounts with every touched key explicitly declared in KEYS[] (R2-255).
pub async fn acquire_topk_account(
    redis: &RedisPool,
    req_id: &str,
    slot_ttl_sec: u64,
    _now_sec: i64,
    _now_ms: i64,
    candidates: &[(i64, i32)],
) -> AppResult<Option<i64>> {
    if candidates.is_empty() {
        return Ok(None);
    }
    let slice = &candidates[..candidates.len().min(8)];
    let mut conn = redis.manager();
    let mut inv = ACQUIRE_TOPK_SCRIPT.prepare_invoke();
    for &(aid, _) in slice {
        inv.key(account_concurrency_key(aid))
            .key(account_wait_order_key(aid))
            .key(account_wait_lease_key(aid));
    }
    inv.arg(req_id).arg(slot_ttl_sec.max(10));
    for &(aid, conc) in slice {
        inv.arg(aid.to_string()).arg(conc.max(1).to_string());
    }
    let res: Vec<String> = inv
        .invoke_async(&mut conn)
        .await
        .map_err(|e| AppError::Redis(format!("acquire_topk_account failed: {:?}", e.kind())))?;
    if res.len() < 2 {
        return Err(AppError::Redis(format!(
            "Unexpected acquire_topk_account response: {res:?}"
        )));
    }
    match res[0].as_str() {
        "ACQUIRED" => {
            let aid = res[1].parse::<i64>().map_err(|_| {
                AppError::Redis(format!(
                    "Malformed acquire_topk_account winner id: {:?}",
                    res[1]
                ))
            })?;
            Ok(Some(aid))
        }
        "POOL_FULL" => Ok(None),
        other => Err(AppError::Redis(format!(
            "Unknown acquire_topk_account status: {other}"
        ))),
    }
}

pub async fn settle_request(redis: &RedisPool, p: &SettleParams) -> AppResult<()> {
    let mut conn = redis.manager();
    let (has_acc, a_conc_k, aid_str, wait_k) = match p.account_id {
        Some(aid) => (
            "1",
            account_concurrency_key(aid),
            aid.to_string(),
            account_wait_order_key(aid),
        ),
        None => (
            "0",
            "concurrency:account:none".to_string(),
            String::new(),
            "wait_order:account:none".to_string(),
        ),
    };
    let (has_sticky, sticky_k) = match &p.sticky_session_hash {
        Some(h) if !h.is_empty() => ("1", sticky_session_key(p.group_id, h)),
        _ => ("0", "sticky_session:none".to_string()),
    };
    let expected_prev = p
        .expected_prev_sticky_account
        .map(|v| v.to_string())
        .unwrap_or_default();
    let safe_cost = p.actual_cost_micros.max(0);
    let admitted_sec = if p.admitted_at_sec > 0 {
        p.admitted_at_sec
    } else {
        p.now_sec
    };

    let reply: String = SETTLE_SCRIPT
        .key(user_quota_key(p.user_id))
        .key(api_key_quota_key(p.api_key_id))
        .key(user_concurrency_key(p.user_id))
        .key(a_conc_k)
        .key(format!("inflight:user:{}", p.user_id))
        .key(format!("inflight:user:amt:{}", p.user_id))
        .key(sticky_k)
        .key(wait_k)
        .key(format!("inflight:key:{}", p.api_key_id))
        .key(format!("inflight:key:amt:{}", p.api_key_id))
        .key(format!("settle:dedup:{}", p.req_id))
        .arg(&p.req_id)
        .arg(safe_cost.to_string())
        .arg(p.now_sec.to_string())
        .arg(p.today_midnight_tz_sec.to_string())
        .arg(has_acc)
        .arg(aid_str)
        .arg(has_sticky)
        .arg(p.sticky_ttl_sec)
        .arg(expected_prev)
        .arg(604_800i64)
        .arg(p.week_monday_midnight_tz_sec.to_string())
        .arg(admitted_sec.to_string())
        .invoke_async(&mut conn)
        .await
        .map_err(|e| AppError::Redis(format!("settle_request Lua failed: {:?}", e.kind())))?;
    if reply != "OK" {
        return Err(AppError::Redis(format!(
            "Unexpected settle_request reply: {reply}"
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::set_response_owner;
    use crate::test_support::{MockRespServer, cleanup_keys, connect_test_redis, unique_id};
    use futures_util::StreamExt;
    use redis::AsyncCommands;
    use std::sync::Arc;
    use std::time::Duration;

    fn unlimited_hydration() -> QuotaHydration {
        QuotaHydration {
            limit_5h: -1,
            limit_1d: -1,
            limit_7d: -1,
            limit_total: -1,
            usage_5h: 0,
            usage_1d: 0,
            usage_7d: 0,
            usage_total: 0,
            win_5h: 0,
            win_1d: 0,
            win_7d: 0,
            reset_at: 0,
        }
    }

    fn base_admit(uid: i64, kid: i64, gid: i64, req_id: &str, now_sec: i64) -> AdmitParams {
        AdmitParams {
            user_id: uid,
            api_key_id: kid,
            group_id: gid,
            req_id: req_id.to_string(),
            user_concurrency_limit: 5,
            slot_ttl_sec: 900,
            user_rpm_limit: -1,
            group_rpm_limit: -1,
            est_cost_micros: 100_000,
            inflight_ttl_sec: 900,
            now_sec,
            today_midnight_tz_sec: now_sec - 3600,
            week_monday_midnight_tz_sec: now_sec - 86_400,
            sticky_session_hash: None,
            previous_response_id: None,
        }
    }

    #[test]
    fn test_key_builders_and_response_owner_key_bounding_r2_245() {
        assert_eq!(user_quota_key(7), "quota:user:7");
        assert_eq!(api_key_quota_key(8), "quota:key:8");
        assert_eq!(user_concurrency_key(7), "concurrency:user:7");
        assert_eq!(account_concurrency_key(9), "concurrency:account:9");
        assert_eq!(account_wait_order_key(9), "wait_order:account:9");
        assert_eq!(account_wait_lease_key(9), "wait_lease:account:9");
        assert_eq!(sticky_session_key(3, "abc"), "sticky_session:3:abc");

        // Valid short response_id used verbatim
        assert_eq!(
            response_owner_key(3, "resp_01abcXYZ"),
            "openai:resp:3:resp_01abcXYZ"
        );
        // Oversized (>128) or whitespace/control response_id hashed to fixed 32-hex
        let oversized = "x".repeat(200);
        let hashed = response_owner_key(3, &oversized);
        assert!(hashed.starts_with("openai:resp:3:h:"));
        assert_eq!(hashed.len(), "openai:resp:3:h:".len() + 32);

        let with_space = response_owner_key(3, "resp bad\nkey");
        assert!(with_space.starts_with("openai:resp:3:h:"));
    }

    #[tokio::test]
    async fn test_hydrate_and_update_limits_in_place_preserves_usage() {
        let pool = connect_test_redis().await;
        let uid = unique_id();
        let uk = user_quota_key(uid);

        // Update on missing key returns false (R2-016)
        assert!(!update_quota_limits_in_place(&pool, &uk, 100, 200, 300, 400).await.unwrap());

        // Hydrate with ttl < 60 clamped to 60 (R2-252) and negative reset_at clamped to 0
        let mut h = unlimited_hydration();
        h.limit_1d = 1_000_000;
        h.usage_1d = 250_000;
        h.win_1d = 1_700_000_000;
        h.reset_at = -5;
        assert!(hydrate_quota_cache(&pool, &uk, &h, 5).await.unwrap());
        // Second hydrate must NOT overwrite existing hash
        let mut h2 = unlimited_hydration();
        h2.usage_1d = 999_999;
        assert!(!hydrate_quota_cache(&pool, &uk, &h2, 600).await.unwrap());

        let mut conn = pool.manager();
        let ttl: i64 = redis::cmd("TTL").arg(&uk).query_async(&mut conn).await.unwrap();
        assert!((50..=60).contains(&ttl), "expected clamped ttl ~60, got {ttl}");
        assert_eq!(conn.hget::<_, _, String>(&uk, "reset_at").await.unwrap(), "0");

        // In-place update changes limits while strictly preserving usage/window counters
        assert!(update_quota_limits_in_place(&pool, &uk, 500_000, 2_000_000, -1, 9_000_000).await.unwrap());
        assert_eq!(conn.hget::<_, _, String>(&uk, "limit_5h").await.unwrap(), "500000");
        assert_eq!(conn.hget::<_, _, String>(&uk, "limit_1d").await.unwrap(), "2000000");
        assert_eq!(conn.hget::<_, _, String>(&uk, "limit_7d").await.unwrap(), "-1");
        assert_eq!(conn.hget::<_, _, String>(&uk, "limit_total").await.unwrap(), "9000000");
        assert_eq!(conn.hget::<_, _, String>(&uk, "usage_1d").await.unwrap(), "250000");
        assert_eq!(conn.hget::<_, _, String>(&uk, "win_1d").await.unwrap(), "1700000000");

        cleanup_keys(&pool, &[uk]).await;
    }

    #[tokio::test]
    async fn test_admit_request_cache_miss_all_windows_rpm_concurrency_and_f016_key_inflight() {
        let pool = connect_test_redis().await;
        let uid = unique_id();
        let kid = unique_id();
        let gid = unique_id();
        let now = 1_800_000_000i64;
        let midnight = now - 3600;
        let monday = now - 86_400;
        let uk = user_quota_key(uid);
        let kk = api_key_quota_key(kid);

        // 1. CACHE_MISS: both -> key -> user
        let p = base_admit(uid, kid, gid, "r_miss", now);
        assert_eq!(
            admit_request(&pool, &p).await.unwrap(),
            AdmitOutcome::CacheMiss { which: "both".into() }
        );
        hydrate_quota_cache(&pool, &uk, &unlimited_hydration(), 600).await.unwrap();
        assert_eq!(
            admit_request(&pool, &p).await.unwrap(),
            AdmitOutcome::CacheMiss { which: "key".into() }
        );
        cleanup_keys(&pool, std::slice::from_ref(&uk)).await;
        hydrate_quota_cache(&pool, &kk, &unlimited_hydration(), 600).await.unwrap();
        assert_eq!(
            admit_request(&pool, &p).await.unwrap(),
            AdmitOutcome::CacheMiss { which: "user".into() }
        );
        hydrate_quota_cache(&pool, &uk, &unlimited_hydration(), 600).await.unwrap();

        // 2. Test all 4 user windows (limit == 0 & exceeded & rollover)
        let mut conn = pool.manager();
        for (field, code) in [
            ("limit_5h", "USER_QUOTA_5H_EXCEEDED"),
            ("limit_1d", "USER_QUOTA_1D_EXCEEDED"),
            ("limit_7d", "USER_QUOTA_7D_EXCEEDED"),
            ("limit_total", "USER_QUOTA_TOTAL_EXCEEDED"),
        ] {
            let _: () = conn.hset(&uk, field, "0").await.unwrap();
            assert_eq!(
                admit_request(&pool, &p).await.unwrap(),
                AdmitOutcome::Rejected { code: code.into(), detail: String::new() }
            );
            let _: () = conn.hset(&uk, field, "-1").await.unwrap();
        }

        // Test all 4 API key sub-limit windows
        for (field, code) in [
            ("limit_5h", "KEY_QUOTA_5H_EXCEEDED"),
            ("limit_1d", "KEY_QUOTA_1D_EXCEEDED"),
            ("limit_7d", "KEY_QUOTA_7D_EXCEEDED"),
            ("limit_total", "KEY_QUOTA_TOTAL_EXCEEDED"),
        ] {
            let _: () = conn.hset(&kk, field, "0").await.unwrap();
            assert_eq!(
                admit_request(&pool, &p).await.unwrap(),
                AdmitOutcome::Rejected { code: code.into(), detail: String::new() }
            );
            let _: () = conn.hset(&kk, field, "-1").await.unwrap();
        }

        // 3. Calendar rollover (1d/7d) & rolling 5h expiry allow fresh usage
        let _: () = redis::cmd("HSET")
            .arg(&uk)
            .arg("limit_5h").arg("100000")
            .arg("usage_5h").arg("999999")
            .arg("win_5h").arg((now - 18_000).to_string()) // exactly expired
            .arg("limit_1d").arg("100000")
            .arg("usage_1d").arg("999999")
            .arg("win_1d").arg((midnight - 1).to_string()) // yesterday
            .arg("limit_7d").arg("100000")
            .arg("usage_7d").arg("999999")
            .arg("win_7d").arg((monday - 1).to_string()) // last week
            .query_async(&mut conn)
            .await
            .unwrap();
        let mut p_exact = base_admit(uid, kid, gid, "r_exact", now);
        p_exact.est_cost_micros = 100_000; // == limit (exact boundary allowed)
        assert_eq!(
            admit_request(&pool, &p_exact).await.unwrap(),
            AdmitOutcome::Allowed {
                sticky_account_id: None,
                response_owner_raw: None,
            }
        );

        // Active (unexpired) 5h/1d/7d usage + inflight blocks second request
        let mut p_over = base_admit(uid, kid, gid, "r_over", now);
        p_over.est_cost_micros = 1;
        assert_eq!(
            admit_request(&pool, &p_over).await.unwrap(),
            AdmitOutcome::Rejected {
                code: "USER_QUOTA_5H_EXCEEDED".into(),
                detail: String::new(),
            }
        );

        // Verify expired inflight entries are purged automatically
        let mut p_after_inf = base_admit(uid, kid, gid, "r_after_inf", now + 901);
        p_after_inf.today_midnight_tz_sec = midnight;
        p_after_inf.week_monday_midnight_tz_sec = monday;
        p_after_inf.est_cost_micros = 0; // est_cost == 0 skips inflight write
        assert!(matches!(
            admit_request(&pool, &p_after_inf).await.unwrap(),
            AdmitOutcome::Allowed { .. }
        ));
        let k_inf_z = format!("inflight:key:{kid}");
        assert_eq!(conn.zcard::<_, i64>(&k_inf_z).await.unwrap(), 0);

        // 4. F-016 regression: Key-level inflight blocks concurrent burst
        update_quota_limits_in_place(&pool, &uk, -1, -1, -1, -1).await.unwrap();
        update_quota_limits_in_place(&pool, &kk, -1, 10_000_000, -1, -1).await.unwrap(); // $0.10
        let mut allowed_cnt = 0;
        let mut rejected_cnt = 0;
        for i in 0..6 {
            let mut pk = base_admit(uid, kid, gid, &format!("r_f016_{i}"), now + 2000);
            pk.user_concurrency_limit = 20;
            pk.est_cost_micros = 5_000_000; // $0.05 each -> only 2 fit in $0.10
            match admit_request(&pool, &pk).await.unwrap() {
                AdmitOutcome::Allowed { .. } => allowed_cnt += 1,
                AdmitOutcome::Rejected { code, .. } => {
                    assert_eq!(code, "KEY_QUOTA_1D_EXCEEDED");
                    rejected_cnt += 1;
                }
                other => panic!("unexpected: {other:?}"),
            }
        }
        assert_eq!(allowed_cnt, 2, "F-016: key inflight must strictly cap at 2x $0.05 = $0.10");
        assert_eq!(rejected_cnt, 4);

        // 5. User RPM & Group RPM (R2-066) & User Concurrency Full + Sticky/Resp lookup
        update_quota_limits_in_place(&pool, &kk, -1, -1, -1, -1).await.unwrap();
        let rpm_now = now + 5000;
        let mut p_rpm0 = base_admit(uid, kid, gid, "r_rpm0", rpm_now);
        p_rpm0.user_rpm_limit = 0;
        assert_eq!(
            admit_request(&pool, &p_rpm0).await.unwrap(),
            AdmitOutcome::Rejected { code: "USER_RPM_EXCEEDED".into(), detail: String::new() }
        );
        p_rpm0.user_rpm_limit = -1;
        p_rpm0.group_rpm_limit = 0;
        assert_eq!(
            admit_request(&pool, &p_rpm0).await.unwrap(),
            AdmitOutcome::Rejected { code: "GROUP_RPM_EXCEEDED".into(), detail: String::new() }
        );

        // Pre-seed sticky & response owner
        let sess_h = format!("sess_{gid}");
        let sk = sticky_session_key(gid, &sess_h);
        let _: () = conn.set_ex(&sk, "777", 120).await.unwrap();
        let valid_resp = format!("resp_valid_{gid}");
        set_response_owner(&pool, gid, &valid_resp, 777, uid, kid, 120).await.unwrap();

        let mut p_ok = base_admit(uid, kid, gid, "r_rpm1", rpm_now);
        p_ok.user_concurrency_limit = 1;
        p_ok.user_rpm_limit = 2;
        p_ok.group_rpm_limit = 1;
        p_ok.est_cost_micros = -50; // negative clamped to 0
        p_ok.sticky_session_hash = Some(sess_h.clone());
        p_ok.previous_response_id = Some(valid_resp.clone());
        assert_eq!(
            admit_request(&pool, &p_ok).await.unwrap(),
            AdmitOutcome::Allowed {
                sticky_account_id: Some(777),
                response_owner_raw: Some(format!("777:{uid}:{kid}")),
            }
        );

        // Group RPM hit (limit 1 already consumed)
        let mut p_grpm = p_ok.clone();
        p_grpm.req_id = "r_grpm_hit".into();
        p_grpm.user_concurrency_limit = 5;
        assert_eq!(
            admit_request(&pool, &p_grpm).await.unwrap(),
            AdmitOutcome::Rejected { code: "GROUP_RPM_EXCEEDED".into(), detail: String::new() }
        );

        // User concurrency full (limit 1 held by r_rpm1)
        let mut p_cfull = p_ok.clone();
        p_cfull.req_id = "r_cfull".into();
        p_cfull.group_rpm_limit = -1;
        p_cfull.user_concurrency_limit = 1;
        assert_eq!(
            admit_request(&pool, &p_cfull).await.unwrap(),
            AdmitOutcome::Rejected { code: "USER_CONCURRENCY_FULL".into(), detail: "1".into() }
        );

        // User RPM hit after consuming 2nd slot
        let mut p_urpm2 = p_ok.clone();
        p_urpm2.req_id = "r_rpm2".into();
        p_urpm2.group_rpm_limit = -1;
        p_urpm2.user_concurrency_limit = 5;
        p_urpm2.sticky_session_hash = Some(String::new());
        p_urpm2.previous_response_id = Some("x".repeat(200)); // R2-245 invalid skipped
        assert_eq!(
            admit_request(&pool, &p_urpm2).await.unwrap(),
            AdmitOutcome::Allowed { sticky_account_id: None, response_owner_raw: None }
        );
        let mut p_urpm3 = p_urpm2.clone();
        p_urpm3.req_id = "r_rpm3".into();
        assert_eq!(
            admit_request(&pool, &p_urpm3).await.unwrap(),
            AdmitOutcome::Rejected { code: "USER_RPM_EXCEEDED".into(), detail: String::new() }
        );

        let min_bucket = rpm_now / 60;
        cleanup_keys(
            &pool,
            &[
                uk,
                kk,
                user_concurrency_key(uid),
                format!("inflight:user:{uid}"),
                format!("inflight:user:amt:{uid}"),
                k_inf_z,
                format!("inflight:key:amt:{kid}"),
                format!("rpm:user:{uid}:{min_bucket}"),
                format!("rpm:group:{gid}:{min_bucket}"),
                sk,
                response_owner_key(gid, &valid_resp),
            ],
        )
        .await;
    }

    #[tokio::test]
    async fn test_settle_request_dedup_aba_fence_windows_tz_shift_and_sticky_cas() {
        let pool = connect_test_redis().await;
        let uid = unique_id();
        let kid = unique_id();
        let gid = unique_id();
        let aid1 = unique_id();
        let aid2 = unique_id();
        let uk = user_quota_key(uid);
        let kk = api_key_quota_key(kid);
        let mut conn = pool.manager();

        let base_t = 1_800_100_000i64;
        let day1 = base_t - 3600;
        let week1 = base_t - 86_400;

        let mut h = unlimited_hydration();
        h.reset_at = base_t;
        hydrate_quota_cache(&pool, &uk, &h, 600).await.unwrap();
        hydrate_quota_cache(&pool, &kk, &h, 600).await.unwrap();

        // 1. R2-017 ABA reset_at fence: stale request admitted BEFORE reset_at must NOT pollute usage,
        //    yet MUST still release its concurrency & inflight slots!
        let stale_req = format!("req_stale_{uid}");
        let mut pa = base_admit(uid, kid, gid, &stale_req, base_t + 10);
        pa.est_cost_micros = 500_000;
        assert!(matches!(admit_request(&pool, &pa).await.unwrap(), AdmitOutcome::Allowed { .. }));

        settle_request(
            &pool,
            &SettleParams {
                user_id: uid,
                api_key_id: kid,
                group_id: gid,
                req_id: stale_req.clone(),
                actual_cost_micros: 999_000,
                now_sec: base_t + 20,
                admitted_at_sec: base_t - 1, // strictly < reset_at
                today_midnight_tz_sec: day1,
                week_monday_midnight_tz_sec: week1,
                account_id: Some(aid1),
                sticky_session_hash: None,
                sticky_ttl_sec: 0,
                expected_prev_sticky_account: None,
            },
        )
        .await
        .unwrap();
        assert_eq!(conn.hget::<_, _, String>(&uk, "usage_total").await.unwrap(), "0");
        assert_eq!(conn.zcard::<_, i64>(user_concurrency_key(uid)).await.unwrap(), 0);
        assert_eq!(conn.zcard::<_, i64>(format!("inflight:user:{uid}")).await.unwrap(), 0);

        // 2. R2-225: cost == 0 (or negative clamped to 0) must NOT anchor win_5h
        let zero_req = format!("req_zero_{uid}");
        settle_request(
            &pool,
            &SettleParams {
                user_id: uid,
                api_key_id: kid,
                group_id: gid,
                req_id: zero_req.clone(),
                actual_cost_micros: -100,
                now_sec: base_t + 30,
                admitted_at_sec: 0, // fallback to now_sec
                today_midnight_tz_sec: day1,
                week_monday_midnight_tz_sec: week1,
                account_id: None,
                sticky_session_hash: None,
                sticky_ttl_sec: 0,
                expected_prev_sticky_account: None,
            },
        )
        .await
        .unwrap();
        assert_eq!(conn.hget::<_, _, String>(&uk, "win_5h").await.unwrap(), "0");

        // 3. R2-028 + F-068: Settlement succeeds even if 900s slot ALREADY expired, AND replay is idempotent!
        let slow_req = format!("req_slow_{uid}");
        let mut p_slow = base_admit(uid, kid, gid, &slow_req, base_t + 40);
        p_slow.slot_ttl_sec = 10;
        p_slow.inflight_ttl_sec = 10;
        admit_request(&pool, &p_slow).await.unwrap();
        // Trigger expiry cleanup via another admit at +20s
        let p_evict = base_admit(uid, kid, gid, &format!("req_evict_{uid}"), base_t + 60);
        admit_request(&pool, &p_evict).await.unwrap();
        assert_eq!(
            conn.zscore::<_, _, Option<f64>>(user_concurrency_key(uid), &slow_req)
                .await
                .unwrap(),
            None
        );

        let settle_slow = SettleParams {
            user_id: uid,
            api_key_id: kid,
            group_id: gid,
            req_id: slow_req.clone(),
            actual_cost_micros: 300_000,
            now_sec: base_t + 1000,
            admitted_at_sec: base_t + 40,
            today_midnight_tz_sec: day1,
            week_monday_midnight_tz_sec: week1,
            account_id: None,
            sticky_session_hash: None,
            sticky_ttl_sec: 0,
            expected_prev_sticky_account: None,
        };
        settle_request(&pool, &settle_slow).await.unwrap();
        assert_eq!(conn.hget::<_, _, String>(&uk, "usage_5h").await.unwrap(), "300000");
        assert_eq!(conn.hget::<_, _, String>(&uk, "usage_1d").await.unwrap(), "300000");
        assert_eq!(conn.hget::<_, _, String>(&uk, "usage_7d").await.unwrap(), "300000");
        assert_eq!(conn.hget::<_, _, String>(&uk, "usage_total").await.unwrap(), "300000");
        assert_eq!(conn.hget::<_, _, String>(&kk, "usage_total").await.unwrap(), "300000");

        // Replay exact same req_id -> MUST NOT double deduct!
        settle_request(&pool, &settle_slow).await.unwrap();
        assert_eq!(conn.hget::<_, _, String>(&uk, "usage_total").await.unwrap(), "300000");

        // 4. R2-042 5h 300s out-of-order jitter tolerance vs >300s ignored + R2-226 TZ shift (w > boundary)
        let ooo_ok = format!("req_ooo_ok_{uid}");
        settle_request(
            &pool,
            &SettleParams {
                user_id: uid,
                api_key_id: kid,
                group_id: gid,
                req_id: ooo_ok.clone(),
                actual_cost_micros: 50_000,
                now_sec: base_t + 800, // 200s before win_5h (<= 300s tolerance)
                admitted_at_sec: base_t + 800,
                today_midnight_tz_sec: day1 - 28_800, // R2-226: w1 > midnight_num!
                week_monday_midnight_tz_sec: week1 - 28_800, // R2-226: w7 > week_mon_num!
                account_id: None,
                sticky_session_hash: None,
                sticky_ttl_sec: 0,
                expected_prev_sticky_account: None,
            },
        )
        .await
        .unwrap();
        assert_eq!(conn.hget::<_, _, String>(&uk, "usage_5h").await.unwrap(), "350000");
        assert_eq!(conn.hget::<_, _, String>(&uk, "usage_1d").await.unwrap(), "350000");
        assert_eq!(conn.hget::<_, _, String>(&uk, "usage_7d").await.unwrap(), "350000");

        // > 300s older than win_5h -> excluded from 5h window, still counted in 1d/7d/total
        let ooo_old = format!("req_ooo_old_{uid}");
        settle_request(
            &pool,
            &SettleParams {
                user_id: uid,
                api_key_id: kid,
                group_id: gid,
                req_id: ooo_old.clone(),
                actual_cost_micros: 20_000,
                now_sec: base_t + 699, // 301s before win_5h
                admitted_at_sec: base_t + 699,
                today_midnight_tz_sec: day1,
                week_monday_midnight_tz_sec: week1,
                account_id: None,
                sticky_session_hash: None,
                sticky_ttl_sec: 0,
                expected_prev_sticky_account: None,
            },
        )
        .await
        .unwrap();
        assert_eq!(conn.hget::<_, _, String>(&uk, "usage_5h").await.unwrap(), "350000");
        assert_eq!(conn.hget::<_, _, String>(&uk, "usage_1d").await.unwrap(), "370000");

        // 5. Window rollover (next 5h, next day, next week)
        let roll_req = format!("req_roll_{uid}");
        let day2 = day1 + 86_400;
        let week2 = week1 + 7 * 86_400;
        settle_request(
            &pool,
            &SettleParams {
                user_id: uid,
                api_key_id: kid,
                group_id: gid,
                req_id: roll_req.clone(),
                actual_cost_micros: 40_000,
                now_sec: base_t + 19_000, // >= 18000s after win_5h
                admitted_at_sec: base_t + 19_000,
                today_midnight_tz_sec: day2,
                week_monday_midnight_tz_sec: week2,
                account_id: None,
                sticky_session_hash: None,
                sticky_ttl_sec: 0,
                expected_prev_sticky_account: None,
            },
        )
        .await
        .unwrap();
        assert_eq!(conn.hget::<_, _, String>(&uk, "usage_5h").await.unwrap(), "40000");
        assert_eq!(conn.hget::<_, _, String>(&uk, "usage_1d").await.unwrap(), "40000");
        assert_eq!(conn.hget::<_, _, String>(&uk, "usage_7d").await.unwrap(), "40000");
        assert_eq!(conn.hget::<_, _, String>(&uk, "usage_total").await.unwrap(), "410000");

        // 6. Sticky CAS semantics (F-064 & R2-252) + wait_order PUBLISH wakeup
        let sh = format!("sh_{gid}");
        let sk = sticky_session_key(gid, &sh);
        let wait_k = account_wait_order_key(aid1);
        let _: i64 = conn.zadd(&wait_k, "w_notify", 1).await.unwrap();

        let mut pubsub = pool.client().get_async_pubsub().await.unwrap();
        pubsub
            .subscribe(format!("apicloud:slot_released:{aid1}"))
            .await
            .unwrap();
        let mut stream = pubsub.into_on_message();

        // R2-252: sticky_ttl == 0 must not crash and MUST still publish wakeup
        let r_ttl0 = format!("req_ttl0_{uid}");
        settle_request(
            &pool,
            &SettleParams {
                user_id: uid,
                api_key_id: kid,
                group_id: gid,
                req_id: r_ttl0.clone(),
                actual_cost_micros: 0,
                now_sec: base_t + 20_000,
                admitted_at_sec: base_t + 20_000,
                today_midnight_tz_sec: day2,
                week_monday_midnight_tz_sec: week2,
                account_id: Some(aid1),
                sticky_session_hash: Some(sh.clone()),
                sticky_ttl_sec: 0,
                expected_prev_sticky_account: None,
            },
        )
        .await
        .unwrap();
        assert!(
            tokio::time::timeout(Duration::from_secs(2), stream.next())
                .await
                .is_ok()
        );
        assert_eq!(conn.get::<_, Option<String>>(&sk).await.unwrap(), None);

        // F-064: If sticky was deleted and expected_prev == aid1 == aid_str, do NOT resurrect aid1!
        let r_f064 = format!("req_f064_{uid}");
        settle_request(
            &pool,
            &SettleParams {
                user_id: uid,
                api_key_id: kid,
                group_id: gid,
                req_id: r_f064.clone(),
                actual_cost_micros: 0,
                now_sec: base_t + 20_001,
                admitted_at_sec: base_t + 20_001,
                today_midnight_tz_sec: day2,
                week_monday_midnight_tz_sec: week2,
                account_id: Some(aid1),
                sticky_session_hash: Some(sh.clone()),
                sticky_ttl_sec: 120,
                expected_prev_sticky_account: Some(aid1),
            },
        )
        .await
        .unwrap();
        assert_eq!(conn.get::<_, Option<String>>(&sk).await.unwrap(), None);

        // Bind fresh when empty (expected_prev=None)
        let r_bind = format!("req_bind_{uid}");
        settle_request(
            &pool,
            &SettleParams {
                user_id: uid,
                api_key_id: kid,
                group_id: gid,
                req_id: r_bind.clone(),
                actual_cost_micros: 0,
                now_sec: base_t + 20_002,
                admitted_at_sec: base_t + 20_002,
                today_midnight_tz_sec: day2,
                week_monday_midnight_tz_sec: week2,
                account_id: Some(aid1),
                sticky_session_hash: Some(sh.clone()),
                sticky_ttl_sec: 120,
                expected_prev_sticky_account: None,
            },
        )
        .await
        .unwrap();
        assert_eq!(conn.get::<_, Option<String>>(&sk).await.unwrap(), Some(aid1.to_string()));

        // CAS switch from aid1 -> aid2 succeeds when expected_prev == aid1
        let r_cas = format!("req_cas_{uid}");
        settle_request(
            &pool,
            &SettleParams {
                user_id: uid,
                api_key_id: kid,
                group_id: gid,
                req_id: r_cas.clone(),
                actual_cost_micros: 0,
                now_sec: base_t + 20_003,
                admitted_at_sec: base_t + 20_003,
                today_midnight_tz_sec: day2,
                week_monday_midnight_tz_sec: week2,
                account_id: Some(aid2),
                sticky_session_hash: Some(sh.clone()),
                sticky_ttl_sec: 120,
                expected_prev_sticky_account: Some(aid1),
            },
        )
        .await
        .unwrap();
        assert_eq!(conn.get::<_, Option<String>>(&sk).await.unwrap(), Some(aid2.to_string()));

        // Stale caller trying to overwrite aid2 back to aid1 (expected_prev=None) is ignored
        let r_noov = format!("req_noov_{uid}");
        settle_request(
            &pool,
            &SettleParams {
                user_id: uid,
                api_key_id: kid,
                group_id: gid,
                req_id: r_noov.clone(),
                actual_cost_micros: 0,
                now_sec: base_t + 20_004,
                admitted_at_sec: base_t + 20_004,
                today_midnight_tz_sec: day2,
                week_monday_midnight_tz_sec: week2,
                account_id: Some(aid1),
                sticky_session_hash: Some(sh.clone()),
                sticky_ttl_sec: 120,
                expected_prev_sticky_account: None,
            },
        )
        .await
        .unwrap();
        assert_eq!(conn.get::<_, Option<String>>(&sk).await.unwrap(), Some(aid2.to_string()));

        // 7. Missing quota hash: settle must NOT create a partial zero-history hash
        cleanup_keys(&pool, &[uk.clone(), kk.clone()]).await;
        let r_missing = format!("req_missing_{uid}");
        settle_request(
            &pool,
            &SettleParams {
                user_id: uid,
                api_key_id: kid,
                group_id: gid,
                req_id: r_missing.clone(),
                actual_cost_micros: 1000,
                now_sec: base_t + 20_010,
                admitted_at_sec: base_t + 20_010,
                today_midnight_tz_sec: day2,
                week_monday_midnight_tz_sec: week2,
                account_id: None,
                sticky_session_hash: None,
                sticky_ttl_sec: 0,
                expected_prev_sticky_account: None,
            },
        )
        .await
        .unwrap();
        assert_eq!(conn.exists::<_, i64>(&uk).await.unwrap(), 0);

        cleanup_keys(
            &pool,
            &[
                user_concurrency_key(uid),
                account_concurrency_key(aid1),
                account_concurrency_key(aid2),
                wait_k,
                sk,
                format!("inflight:user:{uid}"),
                format!("inflight:user:amt:{uid}"),
                format!("inflight:key:{kid}"),
                format!("inflight:key:amt:{kid}"),
                format!("settle:dedup:{stale_req}"),
                format!("settle:dedup:{slow_req}"),
                format!("settle:dedup:{ooo_ok}"),
                format!("settle:dedup:{ooo_old}"),
                format!("settle:dedup:{roll_req}"),
                format!("settle:dedup:{r_missing}"),
            ],
        )
        .await;
    }

    #[tokio::test]
    async fn test_try_acquire_sticky_fifo_orphan_purge_chain_wake_and_leave() {
        let pool = connect_test_redis().await;
        let aid = unique_id();
        let mut conn = pool.manager();

        // Inject orphaned head-of-line entry into wait_order WITHOUT wait_lease (R2-256)
        let _: i64 = conn.zadd(account_wait_order_key(aid), "orphan_1", 1).await.unwrap();
        // Inject expired dead waiter & expired concurrency slot
        let _: i64 = conn.zadd(account_wait_order_key(aid), "dead_w", 2).await.unwrap();
        let _: i64 = conn.zadd(account_wait_lease_key(aid), "dead_w", 1).await.unwrap();
        let _: i64 = conn.zadd(account_concurrency_key(aid), "expired_c", 1).await.unwrap();

        // Slot 1 acquired immediately after purging expired/orphan entries (cap = 1)
        assert_eq!(
            try_acquire_sticky(&pool, aid, "req_1", 1, 120, 2, 0, 0, 2000)
                .await
                .unwrap(),
            StickyAcquireOutcome::Acquired { current_concurrency: 1 }
        );

        // Enqueue req_2 and req_3, then req_4 hits WAIT_FULL
        assert_eq!(
            try_acquire_sticky(&pool, aid, "req_2", 1, 120, 2, 0, 0, 2000)
                .await
                .unwrap(),
            StickyAcquireOutcome::WaitEnqueued { queue_len: 1 }
        );
        assert_eq!(
            try_acquire_sticky(&pool, aid, "req_2", 1, 120, 2, 0, 0, 2000)
                .await
                .unwrap(),
            StickyAcquireOutcome::WaitKeep { queue_len: 1 }
        );
        assert_eq!(
            try_acquire_sticky(&pool, aid, "req_3", 1, 120, 2, 0, 0, 2000)
                .await
                .unwrap(),
            StickyAcquireOutcome::WaitEnqueued { queue_len: 2 }
        );
        assert_eq!(
            try_acquire_sticky(&pool, aid, "req_4", 1, 120, 2, 0, 0, 2000)
                .await
                .unwrap(),
            StickyAcquireOutcome::WaitFull { queue_len: 2 }
        );
        // max_waiting == 0 immediately returns WaitFull
        assert_eq!(
            try_acquire_sticky(&pool, aid, "req_5", 1, 120, 0, 0, 0, 2000)
                .await
                .unwrap(),
            StickyAcquireOutcome::WaitFull { queue_len: 2 }
        );

        // Release req_1 -> strict FIFO blocks barge-in by req_3 or req_new; only head req_2 acquires!
        let _: i64 = conn.zrem(account_concurrency_key(aid), "req_1").await.unwrap();
        assert_eq!(
            try_acquire_sticky(&pool, aid, "req_3", 1, 120, 2, 0, 0, 2000)
                .await
                .unwrap(),
            StickyAcquireOutcome::WaitKeep { queue_len: 2 }
        );

        // Subscribe to slot_released to verify R2-224 chain-wake (cap=2 so after req_2 acquires, cap remains for req_3!)
        let mut pubsub = pool.client().get_async_pubsub().await.unwrap();
        let ch = format!("apicloud:slot_released:{aid}");
        pubsub.subscribe(&ch).await.unwrap();
        let mut stream = pubsub.into_on_message();

        assert_eq!(
            try_acquire_sticky(&pool, aid, "req_2", 2, 120, 2, 0, 0, 2000)
                .await
                .unwrap(),
            StickyAcquireOutcome::Acquired { current_concurrency: 1 }
        );
        let msg = tokio::time::timeout(Duration::from_secs(2), stream.next())
            .await
            .expect("chain wakeup must fire when capacity & waiters remain")
            .unwrap();
        assert_eq!(msg.get_channel_name(), ch);

        // leave_sticky_wait_queue removes waiter & wakes successor
        let _: i64 = conn.zadd(account_wait_order_key(aid), "req_tail", 999).await.unwrap();
        let _: i64 = conn
            .zadd(account_wait_lease_key(aid), "req_tail", 9_999_999_999_000i64)
            .await
            .unwrap();
        leave_sticky_wait_queue(&pool, aid, "req_3").await.unwrap();
        let msg2 = tokio::time::timeout(Duration::from_secs(2), stream.next())
            .await
            .expect("leave_sticky_wait_queue must wake successor")
            .unwrap();
        assert_eq!(msg2.get_channel_name(), ch);
        assert_eq!(
            conn.zscore::<_, _, Option<f64>>(account_wait_order_key(aid), "req_3")
                .await
                .unwrap(),
            None
        );

        crate::state::cleanup_account_redis_keys(&pool, aid).await.unwrap();
    }

    #[tokio::test]
    async fn test_acquire_topk_overflow_orphan_purge_and_high_concurrency_cap() {
        let pool = connect_test_redis().await;
        // Empty candidates -> Ok(None) without hitting Redis
        assert_eq!(acquire_topk_account(&pool, "r0", 60, 0, 0, &[]).await.unwrap(), None);

        let a1 = unique_id();
        let a2 = unique_id();
        let a3 = unique_id();
        let mut conn = pool.manager();

        // Fill a1, put active waiter on a2, put orphan + expired slot on a3 -> must pick a3!
        let _: i64 = conn
            .zadd(account_concurrency_key(a1), "busy", 9_999_999_999i64)
            .await
            .unwrap();
        let _: i64 = conn.zadd(account_wait_order_key(a2), "live_w", 1).await.unwrap();
        let _: i64 = conn
            .zadd(account_wait_lease_key(a2), "live_w", 9_999_999_999_000i64)
            .await
            .unwrap();
        let _: i64 = conn.zadd(account_concurrency_key(a3), "exp_c", 1).await.unwrap();
        let _: i64 = conn.zadd(account_wait_order_key(a3), "orphan_w", 1).await.unwrap();
        let _: i64 = conn.zadd(account_wait_order_key(a3), "dead_w", 2).await.unwrap();
        let _: i64 = conn.zadd(account_wait_lease_key(a3), "dead_w", 1).await.unwrap();

        let won = acquire_topk_account(&pool, "req_topk_1", 120, 0, 0, &[(a1, 1), (a2, 5), (a3, 1)])
            .await
            .unwrap();
        assert_eq!(won, Some(a3));

        // Now all 3 full/waiting -> POOL_FULL (None)
        let full = acquire_topk_account(&pool, "req_topk_2", 120, 0, 0, &[(a1, 1), (a2, 5), (a3, 1)])
            .await
            .unwrap();
        assert_eq!(full, None);

        // Concurrent Tokio race: 40 tasks competing for an account with concurrency = 7
        let race_acc = unique_id();
        let pool_arc = Arc::new(pool.clone());
        let mut tasks = Vec::new();
        for i in 0..40 {
            let p = pool_arc.clone();
            tasks.push(tokio::spawn(async move {
                acquire_topk_account(&p, &format!("race_{i}"), 120, 0, 0, &[(race_acc, 7)])
                    .await
                    .unwrap()
            }));
        }
        let mut acquired = 0usize;
        for t in tasks {
            if t.await.unwrap() == Some(race_acc) {
                acquired += 1;
            }
        }
        assert_eq!(acquired, 7, "Concurrency limit 7 must be strictly honored under 40-way race");
        assert_eq!(conn.zcard::<_, i64>(account_concurrency_key(race_acc)).await.unwrap(), 7);

        for a in [a1, a2, a3, race_acc] {
            crate::state::cleanup_account_redis_keys(&pool, a).await.unwrap();
        }
    }

    #[tokio::test]
    async fn test_lua_malformed_and_error_responses_via_mock_server() {
        // 1. Short / unexpected arrays and unknown statuses
        let mock_short = MockRespServer::start(|cmd, _| match cmd {
            "CLIENT" | "SELECT" | "AUTH" => Some(b"+OK\r\n".to_vec()),
            "HELLO" => Some(b"-ERR unknown command\r\n".to_vec()),
            "EVALSHA" | "EVAL" => Some(b"*1\r\n$3\r\nBAD\r\n".to_vec()),
            _ => Some(b"+OK\r\n".to_vec()),
        })
        .await;
        let p_short = RedisPool::connect(&mock_short.url).await.unwrap();
        assert!(admit_request(&p_short, &base_admit(1, 1, 1, "r", 100)).await.is_err());
        assert!(try_acquire_sticky(&p_short, 1, "r", 1, 60, 1, 0, 0, 1000).await.is_err());
        assert!(acquire_topk_account(&p_short, "r", 60, 0, 0, &[(1, 1)]).await.is_err());

        // 2. Unknown status codes & malformed integer parsing
        let mock_unknown = MockRespServer::start(|cmd, _| match cmd {
            "CLIENT" | "SELECT" | "AUTH" => Some(b"+OK\r\n".to_vec()),
            "HELLO" => Some(b"-ERR unknown command\r\n".to_vec()),
            "EVALSHA" | "EVAL" => Some(b"*3\r\n$5\r\nWEIRD\r\n$3\r\nNaN\r\n$0\r\n\r\n".to_vec()),
            _ => Some(b"+OK\r\n".to_vec()),
        })
        .await;
        let p_unk = RedisPool::connect(&mock_unknown.url).await.unwrap();
        assert!(admit_request(&p_unk, &base_admit(1, 1, 1, "r", 100)).await.is_err());
        assert!(try_acquire_sticky(&p_unk, 1, "r", 1, 60, 1, 0, 0, 1000).await.is_err());
        assert!(acquire_topk_account(&p_unk, "r", 60, 0, 0, &[(1, 1)]).await.is_err());

        // 3. Valid int count but unknown sticky status + malformed ACQUIRED winner id
        let mock_sticky_unk = MockRespServer::start(|cmd, _| match cmd {
            "CLIENT" | "SELECT" | "AUTH" => Some(b"+OK\r\n".to_vec()),
            "HELLO" => Some(b"-ERR unknown command\r\n".to_vec()),
            "EVALSHA" | "EVAL" => Some(b"*2\r\n$7\r\nUNKNOWN\r\n$1\r\n3\r\n".to_vec()),
            _ => Some(b"+OK\r\n".to_vec()),
        })
        .await;
        let p_su = RedisPool::connect(&mock_sticky_unk.url).await.unwrap();
        assert!(try_acquire_sticky(&p_su, 1, "r", 1, 60, 1, 0, 0, 1000).await.is_err());

        let mock_topk_nan = MockRespServer::start(|cmd, _| match cmd {
            "CLIENT" | "SELECT" | "AUTH" => Some(b"+OK\r\n".to_vec()),
            "HELLO" => Some(b"-ERR unknown command\r\n".to_vec()),
            "EVALSHA" | "EVAL" => Some(b"*2\r\n$8\r\nACQUIRED\r\n$3\r\nNaN\r\n".to_vec()),
            _ => Some(b"+OK\r\n".to_vec()),
        })
        .await;
        let p_tn = RedisPool::connect(&mock_topk_nan.url).await.unwrap();
        assert!(acquire_topk_account(&p_tn, "r", 60, 0, 0, &[(1, 1)]).await.is_err());

        // 4. Unexpected settle reply ("NOT_OK")
        let mock_settle = MockRespServer::start(|cmd, _| match cmd {
            "CLIENT" | "SELECT" | "AUTH" => Some(b"+OK\r\n".to_vec()),
            "HELLO" => Some(b"-ERR unknown command\r\n".to_vec()),
            "EVALSHA" | "EVAL" => Some(b"+NOT_OK\r\n".to_vec()),
            _ => Some(b"+OK\r\n".to_vec()),
        })
        .await;
        let p_set = RedisPool::connect(&mock_settle.url).await.unwrap();
        let err = settle_request(
            &p_set,
            &SettleParams {
                user_id: 1,
                api_key_id: 1,
                group_id: 1,
                req_id: "r".into(),
                actual_cost_micros: 0,
                now_sec: 100,
                admitted_at_sec: 100,
                today_midnight_tz_sec: 0,
                week_monday_midnight_tz_sec: 0,
                account_id: None,
                sticky_session_hash: None,
                sticky_ttl_sec: 0,
                expected_prev_sticky_account: None,
            },
        )
        .await
        .unwrap_err();
        assert!(matches!(err, AppError::Redis(ref m) if m.contains("Unexpected settle_request reply")));

        // 5. Hard Redis error across all Lua wrappers
        let mock_err = MockRespServer::start(|cmd, _| match cmd {
            "CLIENT" | "SELECT" | "AUTH" => Some(b"+OK\r\n".to_vec()),
            "HELLO" => Some(b"-ERR unknown command\r\n".to_vec()),
            _ => Some(b"-ERR lua_fault\r\n".to_vec()),
        })
        .await;
        let p_err = RedisPool::connect(&mock_err.url).await.unwrap();
        assert!(admit_request(&p_err, &base_admit(1, 1, 1, "r", 100)).await.is_err());
        assert!(hydrate_quota_cache(&p_err, "k", &unlimited_hydration(), 60).await.is_err());
        assert!(update_quota_limits_in_place(&p_err, "k", -1, -1, -1, -1).await.is_err());
        assert!(try_acquire_sticky(&p_err, 1, "r", 1, 60, 1, 0, 0, 1000).await.is_err());
        assert!(leave_sticky_wait_queue(&p_err, 1, "r").await.is_err());
        assert!(acquire_topk_account(&p_err, "r", 60, 0, 0, &[(1, 1)]).await.is_err());
        assert!(
            settle_request(
                &p_err,
                &SettleParams {
                    user_id: 1,
                    api_key_id: 1,
                    group_id: 1,
                    req_id: "r".into(),
                    actual_cost_micros: 0,
                    now_sec: 100,
                    admitted_at_sec: 100,
                    today_midnight_tz_sec: 0,
                    week_monday_midnight_tz_sec: 0,
                    account_id: None,
                    sticky_session_hash: None,
                    sticky_ttl_sec: 0,
                    expected_prev_sticky_account: None,
                },
            )
            .await
            .is_err()
        );
    }

    #[tokio::test]
    async fn test_lua_chunked_unpack_cleans_over_8500_expired_entries_be17() {
        let pool = connect_test_redis().await;
        let mut conn = pool.manager();
        let expired_count: usize = 8_600;
        let now_sec = 1_800_000_000i64;

        // 1. admit_request.lua: >8,500 expired inflight entries on BOTH user and key ZSET+HASH
        let uid = unique_id();
        let kid = unique_id();
        let gid = unique_id();
        let uk = user_quota_key(uid);
        let kk = api_key_quota_key(kid);
        let u_inf_z = format!("inflight:user:{uid}");
        let u_inf_h = format!("inflight:user:amt:{uid}");
        let k_inf_z = format!("inflight:key:{kid}");
        let k_inf_h = format!("inflight:key:amt:{kid}");
        let u_conc = user_concurrency_key(uid);

        hydrate_quota_cache(&pool, &uk, &unlimited_hydration(), 600)
            .await
            .unwrap();
        hydrate_quota_cache(&pool, &kk, &unlimited_hydration(), 600)
            .await
            .unwrap();

        for chunk_start in (0..expired_count).step_by(500) {
            let chunk_end = (chunk_start + 500).min(expired_count);
            let mut uz = redis::cmd("ZADD");
            uz.arg(&u_inf_z);
            let mut uh = redis::cmd("HSET");
            uh.arg(&u_inf_h);
            let mut kz = redis::cmd("ZADD");
            kz.arg(&k_inf_z);
            let mut kh = redis::cmd("HSET");
            kh.arg(&k_inf_h);
            for i in chunk_start..chunk_end {
                let member = format!("exp_{i}");
                uz.arg(now_sec - 10).arg(&member);
                uh.arg(&member).arg("100");
                kz.arg(now_sec - 10).arg(&member);
                kh.arg(&member).arg("100");
            }
            let _: () = redis::pipe()
                .add_command(uz)
                .add_command(uh)
                .add_command(kz)
                .add_command(kh)
                .query_async(&mut conn)
                .await
                .unwrap();
        }
        assert_eq!(conn.zcard::<_, usize>(&u_inf_z).await.unwrap(), expired_count);
        assert_eq!(conn.zcard::<_, usize>(&k_inf_z).await.unwrap(), expired_count);

        let admit_res = admit_request(&pool, &base_admit(uid, kid, gid, "req_be17_live", now_sec))
            .await
            .expect("BE-17: admit_request must chunk unpack without Lua stack overflow");
        assert!(matches!(admit_res, AdmitOutcome::Allowed { .. }));
        assert_eq!(conn.zcard::<_, usize>(&u_inf_z).await.unwrap(), 1);
        assert_eq!(conn.hlen::<_, usize>(&u_inf_h).await.unwrap(), 1);
        assert_eq!(conn.zcard::<_, usize>(&k_inf_z).await.unwrap(), 1);
        assert_eq!(conn.hlen::<_, usize>(&k_inf_h).await.unwrap(), 1);

        // 2. try_acquire_sticky.lua: >8,500 expired waiters in wait_lease + wait_order
        let aid_sticky = unique_id();
        let s_wl = account_wait_lease_key(aid_sticky);
        let s_wo = account_wait_order_key(aid_sticky);
        for chunk_start in (0..expired_count).step_by(500) {
            let chunk_end = (chunk_start + 500).min(expired_count);
            let mut wl = redis::cmd("ZADD");
            wl.arg(&s_wl);
            let mut wo = redis::cmd("ZADD");
            wo.arg(&s_wo);
            for i in chunk_start..chunk_end {
                let member = format!("dead_s_{i}");
                wl.arg(1i64).arg(&member);
                wo.arg(i as i64).arg(&member);
            }
            let _: () = redis::pipe()
                .add_command(wl)
                .add_command(wo)
                .query_async(&mut conn)
                .await
                .unwrap();
        }
        assert_eq!(conn.zcard::<_, usize>(&s_wl).await.unwrap(), expired_count);
        let sticky_res = try_acquire_sticky(
            &pool,
            aid_sticky,
            "req_be17_sticky",
            2,
            60,
            5,
            now_sec,
            now_sec * 1000,
            2000,
        )
        .await
        .expect("BE-17: try_acquire_sticky must chunk unpack without Lua stack overflow");
        assert_eq!(
            sticky_res,
            StickyAcquireOutcome::Acquired {
                current_concurrency: 1
            }
        );
        assert_eq!(conn.zcard::<_, usize>(&s_wl).await.unwrap(), 0);
        assert_eq!(conn.zcard::<_, usize>(&s_wo).await.unwrap(), 0);

        // 3. acquire_topk_account.lua: >8,500 expired waiters in wait_lease + wait_order
        let aid_topk = unique_id();
        let t_wl = account_wait_lease_key(aid_topk);
        let t_wo = account_wait_order_key(aid_topk);
        for chunk_start in (0..expired_count).step_by(500) {
            let chunk_end = (chunk_start + 500).min(expired_count);
            let mut wl = redis::cmd("ZADD");
            wl.arg(&t_wl);
            let mut wo = redis::cmd("ZADD");
            wo.arg(&t_wo);
            for i in chunk_start..chunk_end {
                let member = format!("dead_t_{i}");
                wl.arg(1i64).arg(&member);
                wo.arg(i as i64).arg(&member);
            }
            let _: () = redis::pipe()
                .add_command(wl)
                .add_command(wo)
                .query_async(&mut conn)
                .await
                .unwrap();
        }
        assert_eq!(conn.zcard::<_, usize>(&t_wl).await.unwrap(), expired_count);
        let topk_res = acquire_topk_account(
            &pool,
            "req_be17_topk",
            60,
            now_sec,
            now_sec * 1000,
            &[(aid_topk, 2)],
        )
        .await
        .expect("BE-17: acquire_topk_account must chunk unpack without Lua stack overflow");
        assert_eq!(topk_res, Some(aid_topk));
        assert_eq!(conn.zcard::<_, usize>(&t_wl).await.unwrap(), 0);
        assert_eq!(conn.zcard::<_, usize>(&t_wo).await.unwrap(), 0);

        cleanup_keys(
            &pool,
            &[uk, kk, u_inf_z, u_inf_h, k_inf_z, k_inf_h, u_conc],
        )
        .await;
        crate::state::cleanup_account_redis_keys(&pool, aid_sticky)
            .await
            .unwrap();
        crate::state::cleanup_account_redis_keys(&pool, aid_topk)
            .await
            .unwrap();
    }
}
