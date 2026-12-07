-- 180: per-Node Hub-enforced upgrade download rate limit in bytes/sec (NULL = unlimited)
-- and the pre-cancel phase recorded when a Node upgrade is abandoned.
ALTER TABLE nodes ADD COLUMN upgrade_rate_limit_bps INTEGER
  CHECK (upgrade_rate_limit_bps IS NULL OR (upgrade_rate_limit_bps >= 65536 AND upgrade_rate_limit_bps <= 1073741824));
ALTER TABLE node_upgrades ADD COLUMN cancelled_from TEXT
  CHECK (cancelled_from IS NULL OR cancelled_from IN ('preparing', 'staging', 'staged', 'draining'));
