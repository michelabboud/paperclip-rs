-- The log of a run by bytes, and the sessions that go on from run to run
-- (P17, P18; TS `heartbeat_runs.log_bytes`, `agent_task_sessions`,
-- `agent_runtime_state`).

-- How long the log is, and where the line of an event ends in it. Runs that
-- began before this have neither.
ALTER TABLE heartbeat_runs ADD COLUMN log_bytes BIGINT;
ALTER TABLE heartbeat_run_events ADD COLUMN log_end BIGINT;
CREATE INDEX IF NOT EXISTS heartbeat_run_events_log_end_idx
  ON heartbeat_run_events (run_id, log_end) WHERE log_end IS NOT NULL;

-- The first of the sessions that a run goes on from. Some programs give a new
-- id at each run, and all of them remember what the first one read.
ALTER TABLE heartbeat_runs ADD COLUMN session_root TEXT;
CREATE INDEX IF NOT EXISTS heartbeat_runs_session_root_idx
  ON heartbeat_runs (session_root) WHERE session_root IS NOT NULL;

-- The session an agent goes on with at its next run on a task. The digest
-- stands for all that has to be the same for that.
CREATE TABLE IF NOT EXISTS agent_task_sessions (
  id TEXT PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  agent_id TEXT NOT NULL REFERENCES agents (id) ON DELETE CASCADE,
  issue_id TEXT NOT NULL REFERENCES issues (id) ON DELETE CASCADE,
  adapter_type TEXT NOT NULL,
  session_id TEXT NOT NULL,
  session_root TEXT NOT NULL,
  cwd TEXT NOT NULL,
  settings_digest TEXT NOT NULL,
  last_run_id TEXT REFERENCES heartbeat_runs (id) ON DELETE SET NULL,
  last_error TEXT,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL
);
CREATE UNIQUE INDEX IF NOT EXISTS agent_task_sessions_task_uq
  ON agent_task_sessions (agent_id, issue_id, adapter_type);
CREATE INDEX IF NOT EXISTS agent_task_sessions_company_agent_idx
  ON agent_task_sessions (company_id, agent_id, updated_at);
CREATE INDEX IF NOT EXISTS agent_task_sessions_issue_idx
  ON agent_task_sessions (issue_id);
CREATE INDEX IF NOT EXISTS agent_task_sessions_run_idx
  ON agent_task_sessions (last_run_id);

-- When somebody last had an agent forget its sessions. Runs that began before
-- do not save theirs.
CREATE TABLE IF NOT EXISTS agent_session_resets (
  agent_id TEXT PRIMARY KEY REFERENCES agents (id) ON DELETE CASCADE,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  reset_at TEXT NOT NULL
);

-- The audit reads what happened to cases by time.
CREATE INDEX IF NOT EXISTS case_events_company_created_idx
  ON case_events (company_id, created_at);
