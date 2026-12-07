-- 176: per-Node Hub-enforced upgrade download rate limit in bytes/sec (NULL = unlimited).
ALTER TABLE nodes ADD COLUMN upgrade_rate_limit_bps INTEGER
  CHECK (upgrade_rate_limit_bps IS NULL OR upgrade_rate_limit_bps > 0);
