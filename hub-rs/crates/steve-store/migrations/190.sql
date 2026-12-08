-- Per-member attention last-seen timestamp for cross-device away summary (#1205).
ALTER TABLE member_settings
    ADD COLUMN attention_seen_at INTEGER NOT NULL DEFAULT 0 CHECK (attention_seen_at >= 0);
