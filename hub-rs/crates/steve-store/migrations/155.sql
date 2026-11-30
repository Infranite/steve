-- 155: persist validated structured owner decision card payload (`decisions.card`).
ALTER TABLE decisions ADD COLUMN card TEXT;
