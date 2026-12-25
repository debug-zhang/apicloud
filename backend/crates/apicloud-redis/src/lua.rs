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
