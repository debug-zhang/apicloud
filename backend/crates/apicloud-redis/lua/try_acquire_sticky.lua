-- try_acquire_sticky.lua (Phase 1: Single sticky account slot or strict FIFO wait queue)
-- Features:
--   - Uses Redis server TIME (R2-224) to eliminate cross-node clock skew false evictions
--   - Purges expired concurrency slots and expired dead waiters
--   - Purges orphaned head-of-line wait_order entries missing from wait_lease (R2-256)
--   - Enforces strict FIFO anti-barge-in
--   - Chain-publishes apicloud:slot_released:{aid} when head acquires and more capacity & waiters remain (R2-224)
--
-- KEYS:
--   1: concurrency:account:{aid}
--   2: wait_order:account:{aid}
--   3: wait_lease:account:{aid}
--   4: wait_seq:account:{aid}
--
-- ARGV:
--   1: req_id
--   2: account_concurrency (int)
--   3: slot_ttl_sec (int)
--   4: max_waiting (int)
--   5: lease_ttl_ms (int, e.g. 2000)
--   6: account_id_str

local conc_key   = KEYS[1]
local wait_order = KEYS[2]
local wait_lease = KEYS[3]
local wait_seq   = KEYS[4]

local req_id       = ARGV[1]
local acc_conc     = tonumber(ARGV[2]) or 1
local slot_ttl     = math.max(10, tonumber(ARGV[3]) or 900)
local max_waiting  = math.max(0, tonumber(ARGV[4]) or 0)
local lease_ttl_ms = math.max(500, tonumber(ARGV[5]) or 2000)
local aid_str      = ARGV[6] or ''

-- Use authoritative Redis server clock (R2-224)
local t = redis.call('TIME')
local now_sec = tonumber(t[1])
local now_ms = now_sec * 1000 + math.floor(tonumber(t[2]) / 1000)

-- 1. Purge expired concurrency slots
redis.call('ZREMRANGEBYSCORE', conc_key, '-inf', now_sec)

-- 2. Purge dead waiters whose short lease expired
local dead = redis.call('ZRANGEBYSCORE', wait_lease, '-inf', now_ms)
if #dead > 0 then
    for i = 1, #dead, 500 do
        local j = math.min(i + 499, #dead)
        redis.call('ZREM', wait_lease, unpack(dead, i, j))
        redis.call('ZREM', wait_order, unpack(dead, i, j))
    end
end

-- 2b. Purge orphaned wait_order heads that lack a wait_lease entry (R2-256)
local guard_steps = 0
while guard_steps < 64 do
    local h = redis.call('ZRANGE', wait_order, 0, 0)
    if #h == 0 then break end
    if redis.call('ZSCORE', wait_lease, h[1]) then
        break
    end
    redis.call('ZREM', wait_order, h[1])
    guard_steps = guard_steps + 1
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
    redis.call('ZREM', wait_order, req_id)
    redis.call('ZREM', wait_lease, req_id)
    local new_conc = cur_conc + 1
    -- R2-224: Chain-wake next waiter if capacity still remains
    if aid_str ~= '' and new_conc < acc_conc and redis.call('ZCARD', wait_order) > 0 then
        redis.call('PUBLISH', 'apicloud:slot_released:' .. aid_str, '1')
    end
    return {'ACQUIRED', tostring(new_conc)}
end

-- 4. Already queued? Refresh short lease heartbeat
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
