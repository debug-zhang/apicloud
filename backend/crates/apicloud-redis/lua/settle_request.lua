-- settle_request.lua
-- Single-RTT settlement & release:
--   1. Releases user concurrency slot, account concurrency slot, inflight reservation
--   2. ONLY if EXISTS == 1, increments user & key 5h/1d/7d/total windows using exact integer
--      HSET '0' + HINCRBY ARGV[cost_micros_str] (NEVER tostring(tonumber(...))!)
--   3. Rolling 7d window strictly starts at activation-day business midnight + 7 days (604800s)
--   4. CAS updates sticky session binding
--   5. Publishes apicloud:slot_released:{aid} if wait_order has live waiters
--
-- KEYS:
--   1: quota:user:{uid}
--   2: quota:key:{kid}
--   3: concurrency:user:{uid}
--   4: concurrency:account:{aid}         (empty string if no account acquired)
--   5: inflight:user:{uid}
--   6: inflight:user:amt:{uid}
--   7: sticky_session:{gid}:{hash}       (empty string if none)
--   8: wait_order:account:{aid}          (empty string if none)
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

local u_quota_key = KEYS[1]
local k_quota_key = KEYS[2]
local u_conc_key  = KEYS[3]
local a_conc_key  = KEYS[4]
local u_inf_zset  = KEYS[5]
local u_inf_hash  = KEYS[6]
local sticky_key  = KEYS[7]
local wait_order  = KEYS[8]

local req_id         = ARGV[1]
local cost_str       = ARGV[2]
local cost_num       = tonumber(cost_str) or 0
local now_sec_str    = ARGV[3]
local now_sec        = tonumber(now_sec_str)
local midnight_str   = ARGV[4]
local has_account    = ARGV[5] == "1"
local aid_str        = ARGV[6]
local has_sticky     = ARGV[7] == "1"
local sticky_ttl     = tonumber(ARGV[8]) or 3600
local expected_prev  = ARGV[9] or ""
local quota_ttl      = tonumber(ARGV[10]) or 604800

-- 1. Release concurrency slots & inflight reservation
redis.call('ZREM', u_conc_key, req_id)
redis.call('ZREM', u_inf_zset, req_id)
redis.call('HDEL', u_inf_hash, req_id)
if has_account then
    redis.call('ZREM', a_conc_key, req_id)
end

-- 2. Safe rolling window update (strictly integer HINCRBY, never HSET tostring(num)!)
local function apply_cost(hkey)
    if redis.call('EXISTS', hkey) == 0 then
        -- Never create a partial zero-history hash; PG micro-batcher is authoritative.
        return
    end
    if cost_num <= 0 then
        return
    end

    -- 5h window: activation timestamp + 18000s
    local w5 = tonumber(redis.call('HGET', hkey, 'win_5h') or '0') or 0
    if w5 == 0 or now_sec >= (w5 + 18000) then
        redis.call('HSET', hkey, 'win_5h', now_sec_str, 'usage_5h', '0')
    end
    redis.call('HINCRBY', hkey, 'usage_5h', cost_str)

    -- 1d window: activation-day business midnight + 86400s
    local w1 = tonumber(redis.call('HGET', hkey, 'win_1d') or '0') or 0
    if w1 == 0 or now_sec >= (w1 + 86400) then
        redis.call('HSET', hkey, 'win_1d', midnight_str, 'usage_1d', '0')
    end
    redis.call('HINCRBY', hkey, 'usage_1d', cost_str)

    -- 7d window: activation-day business midnight + 604800s (NOT calendar Monday!)
    local w7 = tonumber(redis.call('HGET', hkey, 'win_7d') or '0') or 0
    if w7 == 0 or now_sec >= (w7 + 604800) then
        redis.call('HSET', hkey, 'win_7d', midnight_str, 'usage_7d', '0')
    end
    redis.call('HINCRBY', hkey, 'usage_7d', cost_str)

    -- Total cumulative usage
    redis.call('HINCRBY', hkey, 'usage_total', cost_str)
    redis.call('EXPIRE', hkey, quota_ttl)
end

apply_cost(u_quota_key)
apply_cost(k_quota_key)

-- 3. CAS sticky session binding
if has_sticky and has_account and aid_str ~= '' then
    local cur = redis.call('GET', sticky_key)
    if (not cur) or (cur == aid_str) or (expected_prev ~= '' and cur == expected_prev) then
        redis.call('SET', sticky_key, aid_str, 'EX', sticky_ttl)
    end
end

-- 4. Notify waiting sticky requests if any
if has_account and aid_str ~= '' then
    if redis.call('ZCARD', wait_order) > 0 then
        redis.call('PUBLISH', 'apicloud:slot_released:' .. aid_str, '1')
    end
end

return 'OK'
