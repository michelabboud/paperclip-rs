-- Case documents link (Phase 11 contract S2.1, migration 0030):
-- mirrors upstream `case_documents`
-- (packages/db/src/schema/cases.ts) TEXT-style over the shared
-- documents/document_revisions tables (0010).

CREATE TABLE IF NOT EXISTS case_documents (
  id TEXT PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  case_id TEXT NOT NULL REFERENCES cases (id) ON DELETE CASCADE,
  document_id TEXT NOT NULL REFERENCES documents (id) ON DELETE CASCADE,
  key TEXT NOT NULL,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL,
  UNIQUE (company_id, case_id, key),
  UNIQUE (document_id)
);
CREATE INDEX IF NOT EXISTS case_documents_company_case_updated_idx
  ON case_documents (company_id, case_id, updated_at);
