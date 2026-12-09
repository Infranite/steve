-- 194: persist validated structured owner decision card payload (`decisions.card`, #730).
ALTER TABLE decisions ADD COLUMN card TEXT;
