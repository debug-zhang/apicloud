-- try_acquire_sticky.lua (Phase 1: Single sticky account slot or strict FIFO wait queue)
-- Features:
--   - Purges expired concurrency slots
--   - Purges expired >2s short-lease dead waiters from BOTH wait_lease and wait_order (anti-SIGKILL HOL block)
--   - Enforces strict FIFO anti-barge-in: slot can only be acquired if wait_order is empty OR req_id is head-of-line
--   - Refreshes 2s short-lease heartbeat on every ~500ms re-probe
--
-- KEYS:
--   1: concurrency:account:{aid}
--   2: concurrency:account:active_index
--   3: wait_order:account:{aid}
--   4: wait_lease:account:{aid}
--   5: wait_seq:account:{aid}
--   6: sched:acc:last_used:{aid}
--
-- ARGV:
--   1: req_id
--   2: account_concurrency (int)
--   3: slot_ttl_sec (int)
--   4: max_waiting (int)
--   5: now_sec (int)
--   6: now_ms (int)
--   7: lease_ttl_ms (int, e.g. 2000)

local conc_key   = KEYS[1]
local active_idx = KEYS[2]
local wait_order = KEYS[3]
local wait_lease = KEYS[4]
local wait_seq   = KEYS[5]
local last_used  = KEYS[6]

local req_id       = ARGV[1]
local acc_conc     = tonumber(ARGV[2])
local slot_ttl     = tonumber(ARGV[3])
local max_waiting  = tonumber(ARGV[4])
local now_sec      = tonumber(ARGV[5])
local now_ms       = tonumber(ARGV[6])
local lease_ttl_ms = tonumber(ARGV[7])

-- 1. Purge expired concurrency slots
redis.call('ZREMRANGEBYSCORE', conc_key, '-inf', now_sec)

-- 2. Purge dead waiters whose 2s short lease expired (anti-SIGKILL head-of-line block)
local dead = redis.call('ZRANGEBYSCORE', wait_lease, '-inf', now_ms)
if #dead > 0 then
    redis.call('ZREM', wait_lease, unpack(dead))
    redis.call('ZREM', wait_order, unpack(dead))
end

local cur_conc = redis.call('ZCARD', conc_key)
local q_len = redis.call('ZCARD', wait_order)
local head = nil
if q_len > 0 then
    local h = redis.call('ZRANGE', wait_order, 0, 0)
    head = h[1]
end

-- 3. Strict FIFO acquisition check: empty queue OR we are head-of-line
if cur_conc < acc_conc and (q_len == 0 or head == req_id) then
    redis.call('ZADD', conc_key, now_sec + slot_ttl, req_id)
    redis.call('EXPIRE', conc_key, slot_ttl + 60)
    redis.call('ZADD', active_idx, now_sec + slot_ttl, conc_key)
    redis.call('ZREM', wait_order, req_id)
    redis.call('ZREM', wait_lease, req_id)
    redis.call('SET', last_used, tostring(now_sec), 'EX', 86400)
    return {'ACQUIRED', tostring(cur_conc + 1)}
end

-- 4. Already queued? Refresh 2s short lease heartbeat
if redis.call('ZSCORE', wait_order, req_id) then
    redis.call('ZADD', wait_lease, now_ms + lease_ttl_ms, req_id)
    redis.call('EXPIRE', wait_lease, 180)
    redis.call('EXPIRE', wait_order, 180)
    return {'WAIT_KEEP', tostring(q_len)}
end

-- 5. Not queued yet: enqueue if capacity remains
if max_waiting > 0 and q_len < max_waiting then
    local seq = redis.call('INCR', wait_seq)
    redis.call('EXPIRE', wait_seq, 86400)
    redis.call('ZADD', wait_order, seq, req_id)
    redis.call('ZADD', wait_lease, now_ms + lease_ttl_ms, req_id)
    redis.call('EXPIRE', wait_order, 180)
    redis.call('EXPIRE', wait_lease, 180)
    return {'WAIT_ENQUEUED', tostring(q_len + 1)}
end

return {'WAIT_FULL', tostring(q_len)}
