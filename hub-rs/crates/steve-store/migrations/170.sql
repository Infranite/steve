-- 170: remove unused workspace settings `lang` and `home` (IA B1).
-- Per-device UI language (browser localStorage) and per-person contact language (`ad_lang`) are untouched.
DELETE FROM settings WHERE key IN ('lang', 'home');
