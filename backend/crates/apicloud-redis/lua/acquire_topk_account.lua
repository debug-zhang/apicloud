-- acquire_topk_account.lua (Phase 2: Overflow Top-K acquisition after weighted random shuffle)
-- Iterates through Rust-shuffled Top-K candidate accounts in 1 RTT.
-- Purges expired slots and >2s dead waiters; skips accounts with live sticky waiters or full slots.
--
-- KEYS:
--   1: concurrency:account:active_index
--
-- ARGV:
--   1: req_id
--   2: slot_ttl_sec (int)
--   3: now_sec (int)
--   4: now_ms (int)
--   5..N: pairs of (account_id_str, concurrency_limit_str)

local active_idx = KEYS[1]
local req_id     = ARGV[1]
local slot_ttl   = tonumber(ARGV[2])
local now_sec    = tonumber(ARGV[3])
local now_ms     = tonumber(ARGV[4])

for i = 5, #ARGV, 2 do
    local aid_str = ARGV[i]
    local acc_conc = tonumber(ARGV[i + 1])
    if aid_str and acc_conc and acc_conc > 0 then
        local conc_key   = 'concurrency:account:' .. aid_str
        local wait_order = 'wait_order:account:' .. aid_str
        local wait_lease = 'wait_lease:account:' .. aid_str
        local last_used  = 'sched:acc:last_used:' .. aid_str

        redis.call('ZREMRANGEBYSCORE', conc_key, '-inf', now_sec)
        local dead = redis.call('ZRANGEBYSCORE', wait_lease, '-inf', now_ms)
        if #dead > 0 then
            redis.call('ZREM', wait_lease, unpack(dead))
            redis.call('ZREM', wait_order, unpack(dead))
        end

        local q_len = redis.call('ZCARD', wait_order)
        if q_len == 0 then
            local cur_conc = redis.call('ZCARD', conc_key)
            if cur_conc < acc_conc then
                redis.call('ZADD', conc_key, now_sec + slot_ttl, req_id)
                redis.call('EXPIRE', conc_key, slot_ttl + 60)
                redis.call('ZADD', active_idx, now_sec + slot_ttl, conc_key)
                redis.call('SET', last_used, tostring(now_sec), 'EX', 86400)
                return {'ACQUIRED', aid_str}
            end
        end
    end
end

return {'POOL_FULL', ''}
