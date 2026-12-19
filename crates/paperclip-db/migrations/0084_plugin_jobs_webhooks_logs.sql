-- W3-39: plugin jobs, runs, webhook deliveries, logs final TS
-- shape (packages/db/src/schema/plugin_jobs.ts, plugin_webhooks.ts,
-- plugin_logs.ts; house TEXT style). Status/trigger vocabularies
-- are unconstrained TEXT (no CHECKs; TS enums live in TypeScript).
-- Posted values follow TS code, not stale schema comments:
-- job status failed (not error), delivery success (not
-- succeeded), run trigger schedule (not scheduled).
CREATE TABLE plugin_jobs (
  id TEXT PRIMARY KEY,
  plugin_id TEXT NOT NULL REFERENCES plugins (id) ON DELETE CASCADE,
  job_key TEXT NOT NULL,
  schedule TEXT NOT NULL,
  status TEXT NOT NULL DEFAULT 'active',
  last_run_at TEXT,
  next_run_at TEXT,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL
);
CREATE UNIQUE INDEX plugin_jobs_unique_idx ON plugin_jobs (plugin_id, job_key);
CREATE INDEX plugin_jobs_plugin_idx ON plugin_jobs (plugin_id);
CREATE INDEX plugin_jobs_next_run_idx ON plugin_jobs (next_run_at);
CREATE TABLE plugin_job_runs (
  id TEXT PRIMARY KEY,
  job_id TEXT NOT NULL REFERENCES plugin_jobs (id) ON DELETE CASCADE,
  plugin_id TEXT NOT NULL REFERENCES plugins (id) ON DELETE CASCADE,
  company_id TEXT REFERENCES companies (id) ON DELETE CASCADE,
  trigger TEXT NOT NULL,
  status TEXT NOT NULL DEFAULT 'pending',
  duration_ms INTEGER,
  error TEXT,
  logs TEXT NOT NULL DEFAULT '[]',
  started_at TEXT,
  finished_at TEXT,
  created_at TEXT NOT NULL
);
CREATE INDEX plugin_job_runs_job_idx ON plugin_job_runs (job_id);
CREATE INDEX plugin_job_runs_plugin_idx ON plugin_job_runs (plugin_id);
CREATE INDEX plugin_job_runs_company_idx ON plugin_job_runs (company_id);
CREATE INDEX plugin_job_runs_status_idx ON plugin_job_runs (status);
CREATE TABLE plugin_webhook_deliveries (
  id TEXT PRIMARY KEY,
  plugin_id TEXT NOT NULL REFERENCES plugins (id) ON DELETE CASCADE,
  company_id TEXT REFERENCES companies (id) ON DELETE CASCADE,
  webhook_key TEXT NOT NULL,
  external_id TEXT,
  status TEXT NOT NULL DEFAULT 'pending',
  duration_ms INTEGER,
  error TEXT,
  payload TEXT NOT NULL,
  headers TEXT NOT NULL DEFAULT '{}',
  started_at TEXT,
  finished_at TEXT,
  created_at TEXT NOT NULL
);
CREATE INDEX plugin_webhook_deliveries_plugin_idx
  ON plugin_webhook_deliveries (plugin_id);
CREATE INDEX plugin_webhook_deliveries_company_idx
  ON plugin_webhook_deliveries (company_id);
CREATE INDEX plugin_webhook_deliveries_status_idx
  ON plugin_webhook_deliveries (status);
CREATE INDEX plugin_webhook_deliveries_key_idx
  ON plugin_webhook_deliveries (webhook_key);
CREATE TABLE plugin_logs (
  id TEXT PRIMARY KEY,
  plugin_id TEXT NOT NULL REFERENCES plugins (id) ON DELETE CASCADE,
  company_id TEXT REFERENCES companies (id) ON DELETE CASCADE,
  level TEXT NOT NULL DEFAULT 'info',
  message TEXT NOT NULL,
  meta TEXT,
  created_at TEXT NOT NULL
);
CREATE INDEX plugin_logs_plugin_time_idx ON plugin_logs (plugin_id, created_at);
CREATE INDEX plugin_logs_company_idx ON plugin_logs (company_id);
CREATE INDEX plugin_logs_level_idx ON plugin_logs (level);
