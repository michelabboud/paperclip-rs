-- Labels (Phase 11 contract S2.2, migration 0031): mirrors
-- upstream `labels` (labels.ts) + `case_labels` (cases.ts)
-- TEXT-style. FK cascades clear case_labels on label delete.

CREATE TABLE IF NOT EXISTS labels (
  id TEXT PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  name TEXT NOT NULL,
  color TEXT NOT NULL,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL,
  UNIQUE (company_id, name)
);
CREATE INDEX IF NOT EXISTS labels_company_idx
  ON labels (company_id);

CREATE TABLE IF NOT EXISTS case_labels (
  id TEXT PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  case_id TEXT NOT NULL REFERENCES cases (id) ON DELETE CASCADE,
  label_id TEXT NOT NULL REFERENCES labels (id) ON DELETE CASCADE,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL,
  UNIQUE (case_id, label_id)
);
CREATE INDEX IF NOT EXISTS case_labels_company_case_idx
  ON case_labels (company_id, case_id);
CREATE INDEX IF NOT EXISTS case_labels_label_idx
  ON case_labels (label_id);
