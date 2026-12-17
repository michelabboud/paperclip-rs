CREATE TABLE queued_comments (
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  issue_id TEXT NOT NULL,
  queue_id TEXT NOT NULL REFERENCES agent_wakeup_requests (id) ON DELETE CASCADE,
  comment_id TEXT NOT NULL,
  position INTEGER NOT NULL CHECK (position >= 0 AND position < 500),
  created_at TEXT NOT NULL,
  PRIMARY KEY (company_id, queue_id, comment_id),
  FOREIGN KEY (company_id, issue_id) REFERENCES issues (company_id, id) ON DELETE CASCADE,
  FOREIGN KEY (company_id, comment_id) REFERENCES issue_comments (company_id, id) ON DELETE CASCADE
);
CREATE INDEX queued_comments_company_issue_idx ON queued_comments (company_id, issue_id, queue_id, position);
CREATE INDEX queued_comments_company_comment_idx ON queued_comments (company_id, comment_id);
