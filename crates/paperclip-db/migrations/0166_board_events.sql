-- What programs from outside follow (P55): each change to what is in channels,
-- numbered in the order in which they were saved.

CREATE TABLE IF NOT EXISTS board_events (
  seq INTEGER PRIMARY KEY AUTOINCREMENT,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  event_type TEXT NOT NULL,
  channel_id TEXT REFERENCES channels (id) ON DELETE SET NULL,
  channel_path TEXT,
  issue_id TEXT REFERENCES issues (id) ON DELETE CASCADE,
  identifier TEXT,
  actor_type TEXT NOT NULL CHECK (actor_type IN ('user', 'agent', 'system')),
  actor_id TEXT,
  actor_name TEXT,
  actor_profile TEXT,
  payload TEXT NOT NULL DEFAULT '{}',
  created_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS board_events_company_idx ON board_events (company_id, seq);
CREATE INDEX IF NOT EXISTS board_events_issue_idx ON board_events (issue_id, seq);

-- Labels of a task with values, as JSON, and by which name it was made.
ALTER TABLE issues ADD COLUMN kv_labels TEXT NOT NULL DEFAULT '{}';
ALTER TABLE issues ADD COLUMN created_by_profile TEXT;

CREATE TABLE IF NOT EXISTS issue_labels (
  issue_id TEXT NOT NULL REFERENCES issues (id) ON DELETE CASCADE,
  label_id TEXT NOT NULL REFERENCES labels (id) ON DELETE CASCADE,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  created_at TEXT NOT NULL,
  PRIMARY KEY (issue_id, label_id)
);
CREATE INDEX IF NOT EXISTS issue_labels_label_idx ON issue_labels (label_id);

-- Whoever files something twice with the same key finds the first.
CREATE INDEX IF NOT EXISTS issues_filed_by_key_idx ON issues (company_id, origin_id)
  WHERE origin_kind = 'manual' AND origin_id IS NOT NULL;
