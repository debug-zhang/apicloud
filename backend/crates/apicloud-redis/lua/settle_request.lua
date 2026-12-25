-- settle_request.lua
-- Single-RTT idempotent settlement & release:
--   1. Releases user concurrency slot, account concurrency slot, user & key inflight reservations
--   2. Independent idempotent cost deduction via settle:dedup:{req_id} SET NX EX 7200 (R2-028: decoupled from 900s slot TTL!)
--   3. Enforces per-entity ABA reset_at fence using request admitted_at_sec (R2-017)
--   4. Tolerates small concurrent out-of-order 5h window jitter (R2-042) and never drops usage when w > boundary on TZ shifts (R2-226)
--   5. Guards sticky_ttl > 0 before SET EX to prevent half-committed Lua crash skipping PUBLISH (R2-252)
--   6. CAS updates sticky session binding without resurrecting an explicitly cleared overloaded binding (F-064)
--   7. Publishes apicloud:slot_released:{aid} if wait_order has live waiters
--
-- KEYS:
--   1: quota:user:{uid}
--   2: quota:key:{kid}
--   3: concurrency:user:{uid}
--   4: concurrency:account:{aid}         (placeholder if no account acquired)
--   5: inflight:user:{uid}
--   6: inflight:user:amt:{uid}
--   7: sticky_session:{gid}:{hash}       (placeholder if none)
--   8: wait_order:account:{aid}          (placeholder if none)
--   9: inflight:key:{kid}
--  10: inflight:key:amt:{kid}
--  11: settle:dedup:{req_id}
--
-- ARGV:
--   1: req_id
--   2: cost_micros_str (exact integer string formatted by Rust, e.g. "123456")
--   3: now_sec_str
--   4: today_midnight_tz_sec_str
--   5: has_account ("1" or "0")
--   6: account_id_str
--   7: has_sticky ("1" or "0")
--   8: sticky_ttl_sec
--   9: expected_prev_sticky_account_str ("" means only bind if empty; otherwise CAS match)
--  10: quota_ttl_sec (e.g. 604800 = 7d)
--  11: week_monday_midnight_tz_sec_str
--  12: admitted_at_sec_str (for ABA reset_at fence)

local u_quota_key  = KEYS[1]
local k_quota_key  = KEYS[2]
local u_conc_key   = KEYS[3]
local a_conc_key   = KEYS[4]
local u_inf_zset   = KEYS[5]
local u_inf_hash   = KEYS[6]
local sticky_key   = KEYS[7]
local wait_order   = KEYS[8]
local k_inf_zset   = KEYS[9]
local k_inf_hash   = KEYS[10]
local dedup_key    = KEYS[11]

local req_id        = ARGV[1]
local cost_str      = ARGV[2]
local cost_num      = tonumber(cost_str) or 0
local now_sec_str   = ARGV[3]
local now_sec       = tonumber(now_sec_str) or 0
local midnight_str  = ARGV[4]
local midnight_num  = tonumber(midnight_str) or 0
local has_account   = ARGV[5] == "1"
local aid_str       = ARGV[6]
local has_sticky    = ARGV[7] == "1"
local sticky_ttl    = tonumber(ARGV[8]) or 0
local expected_prev = ARGV[9] or ""
local quota_ttl     = math.max(60, tonumber(ARGV[10]) or 604800)
local week_mon_str  = ARGV[11] or midnight_str
local week_mon_num  = tonumber(week_mon_str) or midnight_num
local admitted_sec  = tonumber(ARGV[12]) or now_sec

-- 1. Release concurrency slots & user/key inflight reservations
redis.call('ZREM', u_conc_key, req_id)
redis.call('ZREM', u_inf_zset, req_id)
redis.call('HDEL', u_inf_hash, req_id)
redis.call('ZREM', k_inf_zset, req_id)
redis.call('HDEL', k_inf_hash, req_id)

if has_account then
    redis.call('ZREM', a_conc_key, req_id)
end

-- 2. Independent idempotent cost deduction (R2-028): never tied to 900s slot expiration
local first_cost_settle = false
if cost_num > 0 then
    local ok = redis.call('SET', dedup_key, '1', 'NX', 'EX', 7200)
    if ok then
        first_cost_settle = true
    end
end

local function apply_cost(hkey)
    if redis.call('EXISTS', hkey) == 0 then
        -- Never create a partial zero-history hash; PG micro-batcher is authoritative.
        return
    end
    if cost_num <= 0 then
        return
    end

    -- R2-017: ABA reset_at fence — skip stale in-flight requests admitted prior to an admin quota reset
    local reset_at = tonumber(redis.call('HGET', hkey, 'reset_at') or '0') or 0
    if reset_at > 0 and admitted_sec < reset_at then
        return
    end

    -- 5h rolling window (18000s) with 300s concurrent jitter tolerance (R2-042)
    local w5 = tonumber(redis.call('HGET', hkey, 'win_5h') or '0') or 0
    if w5 == 0 or (now_sec - w5) >= 18000 then
        redis.call('HSET', hkey, 'win_5h', now_sec_str, 'usage_5h', '0')
        redis.call('HINCRBY', hkey, 'usage_5h', cost_str)
    elseif now_sec >= w5 or (w5 - now_sec) <= 300 then
        redis.call('HINCRBY', hkey, 'usage_5h', cost_str)
    end

    -- 1d window: calendar day (00:00:00 - 23:59:59 in business timezone)
    -- R2-226: when w1 > midnight_num (e.g. TZ shift eastward), still accumulate cost instead of dropping!
    local w1 = tonumber(redis.call('HGET', hkey, 'win_1d') or '0') or 0
    if w1 == 0 or w1 < midnight_num then
        redis.call('HSET', hkey, 'win_1d', midnight_str, 'usage_1d', '0')
        redis.call('HINCRBY', hkey, 'usage_1d', cost_str)
    else
        redis.call('HINCRBY', hkey, 'usage_1d', cost_str)
    end

    -- 7d window: calendar week (Monday 00:00:00 - Sunday 23:59:59 in business timezone)
    -- R2-226: never silently drop usage when w7 > week_mon_num
    local w7 = tonumber(redis.call('HGET', hkey, 'win_7d') or '0') or 0
    if w7 == 0 or w7 < week_mon_num then
        redis.call('HSET', hkey, 'win_7d', week_mon_str, 'usage_7d', '0')
        redis.call('HINCRBY', hkey, 'usage_7d', cost_str)
    else
        redis.call('HINCRBY', hkey, 'usage_7d', cost_str)
    end

    -- Total cumulative usage
    redis.call('HINCRBY', hkey, 'usage_total', cost_str)
    redis.call('EXPIRE', hkey, quota_ttl)
end

if first_cost_settle then
    apply_cost(u_quota_key)
    apply_cost(k_quota_key)
end

-- 3. CAS sticky session binding (F-064, R2-252: strictly require sticky_ttl > 0)
if has_sticky and has_account and aid_str ~= '' and sticky_ttl > 0 then
    local cur = redis.call('GET', sticky_key)
    if cur then
        if (cur == aid_str) or (expected_prev ~= '' and cur == expected_prev) then
            redis.call('SET', sticky_key, aid_str, 'EX', sticky_ttl)
        end
    else
        if expected_prev == '' or aid_str ~= expected_prev then
            redis.call('SET', sticky_key, aid_str, 'EX', sticky_ttl)
        end
    end
end

-- 4. Notify waiting sticky requests if any
if has_account and aid_str ~= '' then
    if redis.call('ZCARD', wait_order) > 0 then
        redis.call('PUBLISH', 'apicloud:slot_released:' .. aid_str, '1')
    end
end

return 'OK'
