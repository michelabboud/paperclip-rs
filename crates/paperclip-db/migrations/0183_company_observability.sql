-- Where a company sends what its agents' programs tell about their runs
-- (P101; TS `company_observability`).
CREATE TABLE IF NOT EXISTS company_observability (
  company_id TEXT NOT NULL PRIMARY KEY REFERENCES companies (id) ON DELETE CASCADE,
  -- Another one each time it is saved.
  revision TEXT NOT NULL,
  enabled INTEGER NOT NULL DEFAULT 0,
  destination TEXT NOT NULL,
  capture TEXT NOT NULL,
  -- With what it signs in there, sealed as secrets of the company are.
  credentials TEXT,
  header_names TEXT NOT NULL DEFAULT '[]',
  last_test TEXT,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL
);
