-- hydrate_quota_cache.lua
-- Atomically populates a missing quota hash from authoritative PostgreSQL state.
-- Only writes if EXISTS == 0 (never overwrites an already-hydrated live hash).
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

local key = KEYS[1]
if redis.call('EXISTS', key) == 1 then
    return 0
end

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
    'win_7d', ARGV[11]
)
redis.call('EXPIRE', key, tonumber(ARGV[12]))
return 1
