-- W4-24 agent setup progress handoff.
-- TS schema/agent_setup_progress.ts:21-45, DDL
-- 0504_lucky_pepper_potts.sql (no later ALTERs). One row per
-- handoff checklist: the board creates it, an outside agent
-- updates it via a short-lived bearer token (only the SHA-256 hex
-- hash is stored; plaintext returned once at creation). items is
-- a JSON array as TEXT ({key,title,status,detail} elements, no
-- child table). status is app-stamped (no DB default on insert
-- paths other than the house rule: waiting/in_progress/done/
-- failed CHECK only). expires_at is app-stamped now+6h; rows are
-- cleaned up 24h past expiry (per-create + startup sweep).
-- subject_id / created_by_user_id deliberately carry no FK
-- (validated app-side / plain actor stamp).

CREATE TABLE agent_setup_progress (
  id TEXT PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  purpose TEXT NOT NULL,
  subject_id TEXT,
  token_hash TEXT NOT NULL,
  status TEXT NOT NULL CHECK (status IN ('waiting', 'in_progress', 'done', 'failed')),
  items TEXT NOT NULL DEFAULT '[]',
  summary TEXT,
  update_count INTEGER NOT NULL DEFAULT 0,
  created_by_user_id TEXT,
  expires_at TEXT NOT NULL,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL
);

CREATE INDEX agent_setup_progress_company_idx
  ON agent_setup_progress (company_id);

CREATE INDEX agent_setup_progress_expires_idx
  ON agent_setup_progress (expires_at);
