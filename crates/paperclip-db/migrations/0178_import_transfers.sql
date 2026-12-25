-- Packages that somebody uploads in parts, to go on after a broken connection
-- (P81; TS `company_transfer_runs`). The parts themselves are files.
CREATE TABLE IF NOT EXISTS import_transfers (
  id TEXT NOT NULL PRIMARY KEY,
  -- Who uploads it. Nobody else finds it.
  person TEXT NOT NULL,
  -- Made of what is in it, so that the same package goes on where it stopped.
  content_key TEXT NOT NULL,
  zip_sha256 TEXT NOT NULL,
  total_bytes BIGINT NOT NULL,
  part_count BIGINT NOT NULL,
  status TEXT NOT NULL DEFAULT 'running'
    CHECK (status IN ('running', 'applying', 'completed', 'failed', 'cancelled')),
  -- What came of it.
  company_id TEXT REFERENCES companies (id) ON DELETE SET NULL,
  error TEXT,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL
);

CREATE INDEX IF NOT EXISTS import_transfers_person_idx
  ON import_transfers (person, content_key);
CREATE INDEX IF NOT EXISTS import_transfers_status_idx
  ON import_transfers (status, updated_at);
CREATE INDEX IF NOT EXISTS import_transfers_company_idx
  ON import_transfers (company_id);
-- One for each package of a person, unless it is over.
CREATE UNIQUE INDEX IF NOT EXISTS import_transfers_open_uq
  ON import_transfers (person, content_key)
  WHERE status IN ('running', 'applying', 'failed');

-- Only of those that are not over.
CREATE TABLE IF NOT EXISTS import_transfer_parts (
  transfer_id TEXT NOT NULL REFERENCES import_transfers (id) ON DELETE CASCADE,
  position BIGINT NOT NULL,
  byte_size BIGINT NOT NULL,
  sha256 TEXT NOT NULL,
  is_here BIGINT NOT NULL DEFAULT 0 CHECK (is_here IN (0, 1)),
  PRIMARY KEY (transfer_id, position)
);
