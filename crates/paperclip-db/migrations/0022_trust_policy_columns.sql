-- sourceTrust substrate columns (Phase 10 contract section
-- S10.1, fused slice parts (i)): execution policy payloads on
-- projects and issues. TEXT JSON, NULL when unset. The
-- `issues.source_trust` column is explicitly deferred loud
-- (no issue-stamping writers this phase).

ALTER TABLE projects ADD COLUMN execution_workspace_policy TEXT;
ALTER TABLE issues ADD COLUMN execution_policy TEXT;
