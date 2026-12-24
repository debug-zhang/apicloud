-- update_quota_limits.lua
-- In-place limit update when Admin changes limits WITHOUT resetting usage.
-- Never deletes the live usage hash (prevents 200ms micro-batch lag evaporation).
--
-- KEYS[1]: quota:{user|key}:{id}
-- ARGV:
--   1: limit_5h_str ("-1" for NULL)
--   2: limit_1d_str
--   3: limit_7d_str
--   4: limit_total_str

local key = KEYS[1]
if redis.call('EXISTS', key) == 0 then
    return 0
end

redis.call('HSET', key,
    'limit_5h', ARGV[1],
    'limit_1d', ARGV[2],
    'limit_7d', ARGV[3],
    'limit_total', ARGV[4]
)
return 1
