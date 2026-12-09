-- Approval-domain tables (Phase 6 contract section 5.1, slices
-- A+B): issue<->approval links and approval comments. Portable
-- TEXT id/timestamp shape after 0006/0007; FKs cascade with their
-- parent rows on both engines.

CREATE TABLE IF NOT EXISTS issue_approvals (
  issue_id TEXT NOT NULL REFERENCES issues (id) ON DELETE CASCADE,
  approval_id TEXT NOT NULL REFERENCES approvals (id) ON DELETE CASCADE,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  created_by_agent_id TEXT,
  created_by_user_id TEXT,
  created_at TEXT NOT NULL,
  PRIMARY KEY (issue_id, approval_id)
);
CREATE TABLE IF NOT EXISTS approval_comments (
  id TEXT PRIMARY KEY,
  approval_id TEXT NOT NULL REFERENCES approvals (id) ON DELETE CASCADE,
  author_agent_id TEXT,
  author_user_id TEXT,
  body TEXT NOT NULL,
  created_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS approval_comments_by_approval
  ON approval_comments (approval_id, created_at, id);
