-- 160: persist provider-reported bot_count (NULL = unknown) and live membership verification metadata on spaces.
ALTER TABLE spaces ADD COLUMN bot_count INTEGER;
ALTER TABLE spaces ADD COLUMN membership_verified_conn TEXT;
ALTER TABLE spaces ADD COLUMN membership_verified_at INTEGER;
