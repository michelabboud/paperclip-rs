-- Phase 24 S1 (contract §12-S): legacy skills-import source
-- columns on company_skills. NULL = legacy-unset; no backfill,
-- no NOT NULL, no source_ref (upstream sourceRef omitted loud
-- on the local arm — E24-7).
ALTER TABLE company_skills ADD COLUMN source_type TEXT;
ALTER TABLE company_skills ADD COLUMN source_locator TEXT;
ALTER TABLE company_skills ADD COLUMN source_metadata_json TEXT;
