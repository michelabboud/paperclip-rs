-- Which project was made for a key, for whoever asks again (P112). TS keeps
-- these in the activity of the company.
CREATE TABLE project_creation_keys (
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  key TEXT NOT NULL,
  project_id TEXT NOT NULL REFERENCES projects (id) ON DELETE CASCADE,
  -- Of all that was said about it.
  asked_sha256 TEXT NOT NULL,
  created_at TEXT NOT NULL,
  PRIMARY KEY (company_id, key)
);
CREATE INDEX project_creation_keys_project ON project_creation_keys (project_id);
