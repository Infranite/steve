-- 161: track explicitly owner-disabled connection capabilities (`connections.disabled_caps`)
-- so default-on capabilities declared by connector profiles (e.g. `calendar.v1` -> `cal.read`)
-- are distinguished from explicit opt-outs. One-time convergence of existing `ext_ws` connector
-- rows runs atomically in `db::run_pending`.
ALTER TABLE connections ADD COLUMN disabled_caps TEXT NOT NULL DEFAULT '[]';
