-- 155: mark items whose title came from deterministic fallback so the UI can flag them for renaming (#671).
ALTER TABLE items ADD COLUMN title_fallback INTEGER NOT NULL DEFAULT 0;
