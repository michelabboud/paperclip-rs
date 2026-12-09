-- Responsibilities core (Phase 10 contract section S1.4):
-- areas, responsibilities, links. Metric values are DOUBLE
-- PRECISION (the one recorded REAL exception: responsibility
-- metrics are portable f64, not money). The composite
-- owned-area FK is NOT declared; the owner invariant is
-- enforced in the store (recorded divergence).

CREATE TABLE IF NOT EXISTS responsibility_areas (
  id TEXT PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  owner_user_id TEXT,
  title TEXT NOT NULL,
  description TEXT,
  status TEXT NOT NULL DEFAULT 'active' CHECK (status IN ('proposed', 'active', 'archived')),
  source TEXT NOT NULL DEFAULT 'manual' CHECK (source IN ('manual', 'onboarding')),
  proposed_by_agent_id TEXT REFERENCES agents (id) ON DELETE SET NULL,
  sort_order INTEGER NOT NULL DEFAULT 0,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS responsibility_areas_company_status_idx
  ON responsibility_areas (company_id, status);
CREATE UNIQUE INDEX IF NOT EXISTS responsibility_areas_owner_title_uq
  ON responsibility_areas (company_id, owner_user_id, lower(title))
  WHERE status <> 'archived';

CREATE TABLE IF NOT EXISTS responsibilities (
  id TEXT PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  owner_user_id TEXT NOT NULL,
  area_id TEXT REFERENCES responsibility_areas (id) ON DELETE SET NULL,
  title TEXT NOT NULL,
  description TEXT,
  standard TEXT,
  metric_kind TEXT,
  metric_name TEXT,
  metric_unit TEXT,
  metric_target DOUBLE PRECISION,
  metric_low DOUBLE PRECISION,
  metric_high DOUBLE PRECISION,
  metric_current DOUBLE PRECISION,
  metric_direction TEXT NOT NULL DEFAULT 'at_least'
    CHECK (metric_direction IS NULL OR metric_direction IN ('at_least', 'at_most')),
  metric_updated_at TEXT,
  run_by_agent_id TEXT REFERENCES agents (id) ON DELETE SET NULL,
  status TEXT NOT NULL DEFAULT 'proposed'
    CHECK (status IN ('proposed', 'active', 'let_go', 'dismissed')),
  source TEXT NOT NULL DEFAULT 'manual' CHECK (source IN ('manual', 'onboarding')),
  evidence TEXT,
  health_override TEXT CHECK (health_override IS NULL OR health_override IN ('behind', 'at_risk', 'on_track')),
  health_note TEXT,
  sort_order INTEGER NOT NULL DEFAULT 0,
  proposed_by_agent_id TEXT REFERENCES agents (id) ON DELETE SET NULL,
  confirmed_at TEXT,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS responsibilities_company_owner_status_idx
  ON responsibilities (company_id, owner_user_id, status);
CREATE INDEX IF NOT EXISTS responsibilities_area_idx
  ON responsibilities (area_id);

CREATE TABLE IF NOT EXISTS responsibility_links (
  id TEXT PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  responsibility_id TEXT NOT NULL REFERENCES responsibilities (id) ON DELETE CASCADE,
  project_id TEXT REFERENCES projects (id) ON DELETE CASCADE,
  issue_id TEXT REFERENCES issues (id) ON DELETE CASCADE,
  routine_id TEXT REFERENCES routines (id) ON DELETE CASCADE,
  skill_id TEXT REFERENCES company_skills (id) ON DELETE CASCADE,
  created_at TEXT NOT NULL,
  CHECK ((CASE WHEN project_id IS NOT NULL THEN 1 ELSE 0 END)
       + (CASE WHEN issue_id IS NOT NULL THEN 1 ELSE 0 END)
       + (CASE WHEN routine_id IS NOT NULL THEN 1 ELSE 0 END)
       + (CASE WHEN skill_id IS NOT NULL THEN 1 ELSE 0 END) = 1)
);
CREATE INDEX IF NOT EXISTS responsibility_links_responsibility_idx
  ON responsibility_links (responsibility_id);
CREATE UNIQUE INDEX IF NOT EXISTS responsibility_links_responsibility_project_uq
  ON responsibility_links (responsibility_id, project_id)
  WHERE project_id IS NOT NULL;
CREATE UNIQUE INDEX IF NOT EXISTS responsibility_links_responsibility_issue_uq
  ON responsibility_links (responsibility_id, issue_id)
  WHERE issue_id IS NOT NULL;
CREATE UNIQUE INDEX IF NOT EXISTS responsibility_links_responsibility_routine_uq
  ON responsibility_links (responsibility_id, routine_id)
  WHERE routine_id IS NOT NULL;
CREATE UNIQUE INDEX IF NOT EXISTS responsibility_links_responsibility_skill_uq
  ON responsibility_links (responsibility_id, skill_id)
  WHERE skill_id IS NOT NULL;
CREATE INDEX IF NOT EXISTS responsibility_links_project_idx
  ON responsibility_links (project_id);
CREATE INDEX IF NOT EXISTS responsibility_links_issue_idx
  ON responsibility_links (issue_id);
CREATE INDEX IF NOT EXISTS responsibility_links_routine_idx
  ON responsibility_links (routine_id);
CREATE INDEX IF NOT EXISTS responsibility_links_skill_idx
  ON responsibility_links (skill_id);
