-- admit_request.lua
-- Single-RTT admission check:
-- 1. Detects CACHE_MISS on user or key quota hash (never falls through as 0!)
-- 2. Enforces user RPM + user concurrency slot ZSET
-- 3. Enforces user & key 5h/1d/7d/total quotas (in exact 10^-8 integer micro-units; -1 = NULL unlimited, 0 = blocked)
-- 4. Reserves inflight quota + acquires user concurrency slot + updates active_index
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
--   8: sticky_session:{gid}:{hash}   (may be empty string key if no session)
--   9: openai:resp:{gid}:{resp_id}   (may be empty string key if no previous_response_id)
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

local u_quota_key = KEYS[1]
local k_quota_key = KEYS[2]
local u_conc_key  = KEYS[3]
local u_active_idx = KEYS[4]
local u_inf_zset  = KEYS[5]
local u_inf_hash  = KEYS[6]
local u_rpm_key   = KEYS[7]
local sticky_key  = KEYS[8]
local resp_key    = KEYS[9]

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

-- Helper to compute effective window usage accounting for expiration
local function eff_usage(hkey, u_field, w_field, window_secs)
    local used = tonumber(redis.call('HGET', hkey, u_field) or '0') or 0
    local w_start = tonumber(redis.call('HGET', hkey, w_field) or '0') or 0
    if w_start > 0 and (now_sec >= w_start + window_secs) then
        return 0
    end
    return used
end

-- Purge expired inflight reservations & sum active inflight micros
local expired_inf = redis.call('ZRANGEBYSCORE', u_inf_zset, '-inf', now_sec)
if #expired_inf > 0 then
    redis.call('ZREM', u_inf_zset, unpack(expired_inf))
    redis.call('HDEL', u_inf_hash, unpack(expired_inf))
end
local inf_vals = redis.call('HVALS', u_inf_hash)
local total_inflight = 0
for i = 1, #inf_vals do
    total_inflight = total_inflight + (tonumber(inf_vals[i]) or 0)
end

-- 2. Check User Quota Windows (-1 = NULL unlimited; 0 = blocked)
local function check_window(hkey, lim_field, u_field, w_field, window_secs, inflight_add, err_code)
    local lim = tonumber(redis.call('HGET', hkey, lim_field) or '-1')
    if lim == nil or lim < 0 then
        return nil
    end
    if lim == 0 then
        return err_code
    end
    local used = (window_secs > 0) and eff_usage(hkey, u_field, w_field, window_secs)
        or (tonumber(redis.call('HGET', hkey, u_field) or '0') or 0)
    if (used + inflight_add + est_cost) > lim then
        return err_code
    end
    return nil
end

local err = check_window(u_quota_key, 'limit_5h', 'usage_5h', 'win_5h', 18000, total_inflight, 'USER_QUOTA_5H_EXCEEDED')
if err then return {'ERR', err, ''} end
err = check_window(u_quota_key, 'limit_1d', 'usage_1d', 'win_1d', 86400, total_inflight, 'USER_QUOTA_1D_EXCEEDED')
if err then return {'ERR', err, ''} end
err = check_window(u_quota_key, 'limit_7d', 'usage_7d', 'win_7d', 604800, total_inflight, 'USER_QUOTA_7D_EXCEEDED')
if err then return {'ERR', err, ''} end
err = check_window(u_quota_key, 'limit_total', 'usage_total', '', 0, total_inflight, 'USER_QUOTA_TOTAL_EXCEEDED')
if err then return {'ERR', err, ''} end

-- 3. Check API Key Sub-Limits
err = check_window(k_quota_key, 'limit_5h', 'usage_5h', 'win_5h', 18000, 0, 'KEY_QUOTA_5H_EXCEEDED')
if err then return {'ERR', err, ''} end
err = check_window(k_quota_key, 'limit_1d', 'usage_1d', 'win_1d', 86400, 0, 'KEY_QUOTA_1D_EXCEEDED')
if err then return {'ERR', err, ''} end
err = check_window(k_quota_key, 'limit_7d', 'usage_7d', 'win_7d', 604800, 0, 'KEY_QUOTA_7D_EXCEEDED')
if err then return {'ERR', err, ''} end
err = check_window(k_quota_key, 'limit_total', 'usage_total', '', 0, 0, 'KEY_QUOTA_TOTAL_EXCEEDED')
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
