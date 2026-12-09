-- Issue reference mentions (Phase 9 contract section 5.2, slice
-- S3-RS1): per-source rewrite rows behind the related-work read.
-- The two partial-unique indexes mirror upstream
-- issue_reference_mentions (packages/db schema): a source tuple
-- rewrites idempotently whether its record id is present or NULL.

CREATE TABLE IF NOT EXISTS issue_reference_mentions (
  id TEXT PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  source_issue_id TEXT NOT NULL REFERENCES issues (id) ON DELETE CASCADE,
  target_issue_id TEXT NOT NULL REFERENCES issues (id) ON DELETE CASCADE,
  source_kind TEXT NOT NULL CHECK (source_kind IN ('title', 'description', 'comment', 'document')),
  source_record_id TEXT,
  document_key TEXT,
  matched_text TEXT,
  created_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS issue_reference_mentions_company_source_issue_idx
  ON issue_reference_mentions (company_id, source_issue_id);
CREATE INDEX IF NOT EXISTS issue_reference_mentions_company_target_issue_idx
  ON issue_reference_mentions (company_id, target_issue_id);
CREATE UNIQUE INDEX IF NOT EXISTS issue_reference_mentions_company_source_mention_record_uq
  ON issue_reference_mentions (company_id, source_issue_id, target_issue_id, source_kind, source_record_id)
  WHERE source_record_id IS NOT NULL;
CREATE UNIQUE INDEX IF NOT EXISTS issue_reference_mentions_company_source_mention_null_record_uq
  ON issue_reference_mentions (company_id, source_issue_id, target_issue_id, source_kind)
  WHERE source_record_id IS NULL;
