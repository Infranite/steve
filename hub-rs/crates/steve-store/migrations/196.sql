-- 196: project-level custom reclaimable build artifact paths (JSON array of relative paths).
ALTER TABLE projects ADD COLUMN build_artifact_paths TEXT NOT NULL DEFAULT '[]';
