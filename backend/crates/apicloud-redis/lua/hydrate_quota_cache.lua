-- hydrate_quota_cache.lua
-- Atomically populates a missing quota hash from authoritative PostgreSQL state.
-- Only writes if EXISTS == 0 (never overwrites an already-hydrated live hash).
-- R2-017: Stores `reset_at` (epoch sec) for ABA reset fencing in settle_request.lua.
-- R2-252: Clamps TTL >= 60s so `ttl_sec = 0` can never delete the freshly written hash.
--
-- KEYS[1]: quota:{user|key}:{id}
-- ARGV:
--   1: limit_5h_str      ("-1" for NULL)
--   2: limit_1d_str
--   3: limit_7d_str
--   4: limit_total_str
--   5: usage_5h_str
--   6: usage_1d_str
--   7: usage_7d_str
--   8: usage_total_str
--   9: win_5h_str        ("0" if NULL)
--  10: win_1d_str
--  11: win_7d_str
--  12: ttl_sec
--  13: reset_at_sec_str  ("0" if NULL)

local key = KEYS[1]
if redis.call('EXISTS', key) == 1 then
    return 0
end

local ttl = math.max(60, tonumber(ARGV[12]) or 604800)
local reset_at = ARGV[13] or '0'

redis.call('HSET', key,
    'limit_5h', ARGV[1],
    'limit_1d', ARGV[2],
    'limit_7d', ARGV[3],
    'limit_total', ARGV[4],
    'usage_5h', ARGV[5],
    'usage_1d', ARGV[6],
    'usage_7d', ARGV[7],
    'usage_total', ARGV[8],
    'win_5h', ARGV[9],
    'win_1d', ARGV[10],
    'win_7d', ARGV[11],
    'reset_at', reset_at
)
redis.call('EXPIRE', key, ttl)
return 1
