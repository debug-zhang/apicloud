-- admit_request.lua
-- Single-RTT admission check:
-- 1. Detects CACHE_MISS on user or key quota hash (never falls through as 0!)
-- 2. Enforces user RPM + user concurrency slot ZSET
-- 3. Enforces user & key 5h/1d/7d/total quotas (in exact 10^-8 integer micro-units; -1 = NULL unlimited, 0 = blocked)
-- 4. Reserves BOTH user-level and key-level inflight quota (F-016) + acquires user concurrency slot + updates active_index
-- 5. Reads sticky session & previous_response_id affinity in the same RTT
--
-- KEYS:
--   1: quota:user:{uid}
--   2: quota:key:{kid}
--   3: concurrency:user:{uid}
--   4: concurrency:user:active_index
--   5: inflight:user:{uid}           (ZSET req_id -> expire_sec)
--   6: inflight:user:amt:{uid}       (HASH req_id -> micros_str)
--   7: rpm:user:{uid}:{min_bucket}
--   8: sticky_session:{gid}:{hash}   (may be placeholder if no session)
--   9: openai:resp:{gid}:{resp_id}   (may be placeholder if no previous_response_id)
--  10: inflight:key:{kid}            (ZSET req_id -> expire_sec)
--  11: inflight:key:amt:{kid}        (HASH req_id -> micros_str)
--
-- ARGV:
--   1: req_id
--   2: user_concurrency_limit (int)
--   3: slot_ttl_sec (int)
--   4: user_rpm_limit (-1 = unlimited, >=0 = cap)
--   5: est_cost_micros_str (integer string, e.g. "500000")
--   6: inflight_ttl_sec (int)
--   7: now_sec (int)
--   8: today_midnight_tz_sec (int)
--   9: has_sticky_key ("1" or "0")
--  10: has_resp_key ("1" or "0")
--  11: week_monday_midnight_tz_sec (int)

local u_quota_key  = KEYS[1]
local k_quota_key  = KEYS[2]
local u_conc_key   = KEYS[3]
local u_active_idx = KEYS[4]
local u_inf_zset   = KEYS[5]
local u_inf_hash   = KEYS[6]
local u_rpm_key    = KEYS[7]
local sticky_key   = KEYS[8]
local resp_key     = KEYS[9]
local k_inf_zset   = KEYS[10]
local k_inf_hash   = KEYS[11]

local req_id         = ARGV[1]
local u_conc_limit   = tonumber(ARGV[2])
local slot_ttl       = tonumber(ARGV[3])
local u_rpm_limit    = tonumber(ARGV[4])
local est_cost_str   = ARGV[5]
local est_cost       = tonumber(est_cost_str) or 0
local inf_ttl        = tonumber(ARGV[6])
local now_sec        = tonumber(ARGV[7])
local today_midnight = tonumber(ARGV[8])
local has_sticky     = ARGV[9] == "1"
local has_resp       = ARGV[10] == "1"
local week_monday    = tonumber(ARGV[11]) or today_midnight

-- 1. Strictly detect missing quota caches
local u_exists = redis.call('EXISTS', u_quota_key)
local k_exists = redis.call('EXISTS', k_quota_key)
if u_exists == 0 and k_exists == 0 then
    return {'ERR', 'CACHE_MISS', 'both'}
elseif u_exists == 0 then
    return {'ERR', 'CACHE_MISS', 'user'}
elseif k_exists == 0 then
    return {'ERR', 'CACHE_MISS', 'key'}
end

-- Helper to compute effective calendar window usage (0 if unset or stored window precedes current boundary)
local function eff_calendar_usage(hkey, u_field, w_field, boundary_sec)
    local used = tonumber(redis.call('HGET', hkey, u_field) or '0') or 0
    local w_start = tonumber(redis.call('HGET', hkey, w_field) or '0') or 0
    if w_start == 0 or w_start < boundary_sec then
        return 0
    end
    return used
end

-- Helper to compute effective rolling 5h window usage (18000s)
local function eff_rolling_5h_usage(hkey)
    local used = tonumber(redis.call('HGET', hkey, 'usage_5h') or '0') or 0
    local w_start = tonumber(redis.call('HGET', hkey, 'win_5h') or '0') or 0
    if w_start == 0 or (now_sec - w_start) >= 18000 then
        return 0
    end
    return used
end

-- Helper to purge expired inflight reservations & sum active inflight micros
local function sum_active_inflight(zkey, hkey)
    local expired = redis.call('ZRANGEBYSCORE', zkey, '-inf', now_sec)
    if #expired > 0 then
        redis.call('ZREM', zkey, unpack(expired))
        redis.call('HDEL', hkey, unpack(expired))
    end
    local vals = redis.call('HVALS', hkey)
    local total = 0
    for i = 1, #vals do
        total = total + (tonumber(vals[i]) or 0)
    end
    return total
end

local user_inflight = sum_active_inflight(u_inf_zset, u_inf_hash)
local key_inflight  = sum_active_inflight(k_inf_zset, k_inf_hash)

-- 2. Check Quota Windows (-1 = NULL unlimited; 0 = blocked)
--    5h = rolling 5h, 1d = calendar day (00:00-23:59), 7d = calendar week (Mon 00:00-Sun 23:59)
local function check_window(hkey, lim_field, u_field, w_field, boundary_sec, is_5h, inflight_add, err_code)
    local lim = tonumber(redis.call('HGET', hkey, lim_field) or '-1')
    if lim == nil or lim < 0 then
        return nil
    end
    if lim == 0 then
        return err_code
    end
    local used
    if is_5h then
        used = eff_rolling_5h_usage(hkey)
    elseif boundary_sec > 0 then
        used = eff_calendar_usage(hkey, u_field, w_field, boundary_sec)
    else
        used = tonumber(redis.call('HGET', hkey, u_field) or '0') or 0
    end
    if (used + inflight_add + est_cost) > lim then
        return err_code
    end
    return nil
end

local err = check_window(u_quota_key, 'limit_5h', 'usage_5h', 'win_5h', 0, true, user_inflight, 'USER_QUOTA_5H_EXCEEDED')
if err then return {'ERR', err, ''} end
err = check_window(u_quota_key, 'limit_1d', 'usage_1d', 'win_1d', today_midnight, false, user_inflight, 'USER_QUOTA_1D_EXCEEDED')
if err then return {'ERR', err, ''} end
err = check_window(u_quota_key, 'limit_7d', 'usage_7d', 'win_7d', week_monday, false, user_inflight, 'USER_QUOTA_7D_EXCEEDED')
if err then return {'ERR', err, ''} end
err = check_window(u_quota_key, 'limit_total', 'usage_total', '', 0, false, user_inflight, 'USER_QUOTA_TOTAL_EXCEEDED')
if err then return {'ERR', err, ''} end

-- 3. Check API Key Sub-Limits (with real key_inflight reservation! F-016)
err = check_window(k_quota_key, 'limit_5h', 'usage_5h', 'win_5h', 0, true, key_inflight, 'KEY_QUOTA_5H_EXCEEDED')
if err then return {'ERR', err, ''} end
err = check_window(k_quota_key, 'limit_1d', 'usage_1d', 'win_1d', today_midnight, false, key_inflight, 'KEY_QUOTA_1D_EXCEEDED')
if err then return {'ERR', err, ''} end
err = check_window(k_quota_key, 'limit_7d', 'usage_7d', 'win_7d', week_monday, false, key_inflight, 'KEY_QUOTA_7D_EXCEEDED')
if err then return {'ERR', err, ''} end
err = check_window(k_quota_key, 'limit_total', 'usage_total', '', 0, false, key_inflight, 'KEY_QUOTA_TOTAL_EXCEEDED')
if err then return {'ERR', err, ''} end

-- 4. Check User RPM
if u_rpm_limit >= 0 then
    if u_rpm_limit == 0 then
        return {'ERR', 'USER_RPM_EXCEEDED', ''}
    end
    local cur_rpm = tonumber(redis.call('GET', u_rpm_key) or '0') or 0
    if cur_rpm >= u_rpm_limit then
        return {'ERR', 'USER_RPM_EXCEEDED', ''}
    end
end

-- 5. Clean & Acquire User Concurrency Slot
redis.call('ZREMRANGEBYSCORE', u_conc_key, '-inf', now_sec)
local u_cur_conc = redis.call('ZCARD', u_conc_key)
if u_cur_conc >= u_conc_limit then
    return {'ERR', 'USER_CONCURRENCY_FULL', tostring(u_cur_conc)}
end

-- Commit mutations atomically
redis.call('ZADD', u_conc_key, now_sec + slot_ttl, req_id)
redis.call('EXPIRE', u_conc_key, slot_ttl + 60)
redis.call('ZADD', u_active_idx, now_sec + slot_ttl, u_conc_key)

if u_rpm_limit > 0 then
    local n = redis.call('INCR', u_rpm_key)
    if n == 1 then
        redis.call('EXPIRE', u_rpm_key, 120)
    end
end

if est_cost > 0 then
    redis.call('ZADD', u_inf_zset, now_sec + inf_ttl, req_id)
    redis.call('HSET', u_inf_hash, req_id, est_cost_str)
    redis.call('EXPIRE', u_inf_zset, inf_ttl + 60)
    redis.call('EXPIRE', u_inf_hash, inf_ttl + 60)

    redis.call('ZADD', k_inf_zset, now_sec + inf_ttl, req_id)
    redis.call('HSET', k_inf_hash, req_id, est_cost_str)
    redis.call('EXPIRE', k_inf_zset, inf_ttl + 60)
    redis.call('EXPIRE', k_inf_hash, inf_ttl + 60)
end

local sticky_val = ''
if has_sticky then
    sticky_val = redis.call('GET', sticky_key) or ''
end
local resp_val = ''
if has_resp then
    resp_val = redis.call('GET', resp_key) or ''
end

return {'OK', sticky_val, resp_val}
