-- 173: typed failure facts of Hub-run Node upgrades; `error` stays the plain English diagnostic.
ALTER TABLE node_upgrades ADD COLUMN failure TEXT
  CHECK (failure IS NULL OR json_valid(failure));
