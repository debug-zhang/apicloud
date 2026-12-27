-- acquire_topk_account.lua (Phase 2: Overflow Top-K acquisition after weighted random shuffle)
-- R2-255: Every touched key is explicitly declared in KEYS[] (3 keys per candidate: conc, wait_order, wait_lease).
-- R2-224: Uses authoritative Redis server TIME for expiration checks.
-- R2-256: Purges orphaned wait_order heads lacking wait_lease.
--
-- KEYS:
--   For candidate idx k = 0..(N-1):
--     KEYS[3*k + 1]: concurrency:account:{aid}
--     KEYS[3*k + 2]: wait_order:account:{aid}
--     KEYS[3*k + 3]: wait_lease:account:{aid}
--
-- ARGV:
--   1: req_id
--   2: slot_ttl_sec (int)
--   3..(2 + 2*N): pairs of (account_id_str, concurrency_limit_str)

local req_id   = ARGV[1]
local slot_ttl = math.max(10, tonumber(ARGV[2]) or 900)

local t = redis.call('TIME')
local now_sec = tonumber(t[1])
local now_ms = now_sec * 1000 + math.floor(tonumber(t[2]) / 1000)

local k_idx = 0
for i = 3, #ARGV, 2 do
    local aid_str = ARGV[i]
    local acc_conc = tonumber(ARGV[i + 1])
    local base = k_idx * 3
    k_idx = k_idx + 1
    local conc_key   = KEYS[base + 1]
    local wait_order = KEYS[base + 2]
    local wait_lease = KEYS[base + 3]

    if aid_str and acc_conc and acc_conc > 0 and conc_key and wait_order and wait_lease then
        redis.call('ZREMRANGEBYSCORE', conc_key, '-inf', now_sec)
        local dead = redis.call('ZRANGEBYSCORE', wait_lease, '-inf', now_ms)
        if #dead > 0 then
            for idx = 1, #dead, 500 do
                local j = math.min(idx + 499, #dead)
                redis.call('ZREM', wait_lease, unpack(dead, idx, j))
                redis.call('ZREM', wait_order, unpack(dead, idx, j))
            end
        end

        -- Purge orphaned wait_order heads lacking wait_lease (R2-256)
        local guard_steps = 0
        while guard_steps < 32 do
            local h = redis.call('ZRANGE', wait_order, 0, 0)
            if #h == 0 then break end
            if redis.call('ZSCORE', wait_lease, h[1]) then
                break
            end
            redis.call('ZREM', wait_order, h[1])
            guard_steps = guard_steps + 1
        end

        local q_len = redis.call('ZCARD', wait_order)
        if q_len == 0 then
            local cur_conc = redis.call('ZCARD', conc_key)
            if cur_conc < acc_conc then
                redis.call('ZADD', conc_key, now_sec + slot_ttl, req_id)
                redis.call('EXPIRE', conc_key, slot_ttl + 60)
                return {'ACQUIRED', aid_str}
            end
        end
    end
end

return {'POOL_FULL', ''}
