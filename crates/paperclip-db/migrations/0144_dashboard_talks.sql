-- The conversations in which an agent and a person work on the person's
-- dashboard (W4-22): one is open at a time, found by its person.

CREATE INDEX IF NOT EXISTS issues_dashboard_talks_idx
  ON issues (company_id, origin_id, created_at, id)
  WHERE origin_kind = 'responsibility_dashboard';
