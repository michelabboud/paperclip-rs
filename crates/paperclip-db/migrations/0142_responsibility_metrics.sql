-- What a responsibility is measured by (W4-35, TS migration 0496): up to three
-- metrics with their readings. The one at position 0 carries the history of
-- the bar's own metric, whose newest reading stays on the responsibility.

CREATE TABLE IF NOT EXISTS responsibility_metrics (
  id TEXT PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  responsibility_id TEXT NOT NULL REFERENCES responsibilities (id) ON DELETE CASCADE,
  position BIGINT NOT NULL DEFAULT 0,
  title TEXT NOT NULL,
  description TEXT,
  display TEXT NOT NULL CHECK (display IN ('number', 'percent', 'line', 'bar')),
  unit TEXT,
  target DOUBLE PRECISION,
  direction TEXT CHECK (direction IS NULL OR direction IN ('at_least', 'at_most')),
  status TEXT NOT NULL DEFAULT 'active' CHECK (status IN ('active', 'archived')),
  created_by_agent_id TEXT REFERENCES agents (id) ON DELETE SET NULL,
  created_by_user_id TEXT,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL
);
CREATE UNIQUE INDEX IF NOT EXISTS responsibility_metrics_active_uq
  ON responsibility_metrics (responsibility_id, position)
  WHERE status = 'active';

CREATE TABLE IF NOT EXISTS responsibility_metric_readings (
  id TEXT PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  metric_id TEXT NOT NULL REFERENCES responsibility_metrics (id) ON DELETE CASCADE,
  value DOUBLE PRECISION NOT NULL,
  recorded_at TEXT NOT NULL,
  recorded_by_agent_id TEXT REFERENCES agents (id) ON DELETE SET NULL,
  recorded_by_user_id TEXT,
  note TEXT,
  created_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS responsibility_metric_readings_newest_idx
  ON responsibility_metric_readings (metric_id, recorded_at, created_at);
