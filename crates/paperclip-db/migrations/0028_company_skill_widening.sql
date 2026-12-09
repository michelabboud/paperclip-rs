-- Company skill widening (Phase 10 contract S7.1, migration 0028):
-- star/fork counters + current-version pointer + fork lineage on
-- company_skills (0014), plus slim stars/comments/versions tables.
-- Package/repository snapshot columns stay deferred loud (contract
-- S7.2): versions carry only the SKILL.md snapshot inventory.

ALTER TABLE company_skills ADD COLUMN star_count INTEGER NOT NULL DEFAULT 0;
ALTER TABLE company_skills ADD COLUMN fork_count INTEGER NOT NULL DEFAULT 0;
ALTER TABLE company_skills ADD COLUMN current_version_id TEXT NULL;
ALTER TABLE company_skills ADD COLUMN forked_from_skill_id TEXT NULL REFERENCES company_skills (id) ON DELETE SET NULL;
ALTER TABLE company_skills ADD COLUMN forked_from_company_id TEXT NULL REFERENCES companies (id) ON DELETE SET NULL;

CREATE TABLE IF NOT EXISTS company_skill_stars (
  id TEXT PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  company_skill_id TEXT NOT NULL REFERENCES company_skills (id) ON DELETE CASCADE,
  agent_id TEXT REFERENCES agents (id) ON DELETE CASCADE,
  user_id TEXT,
  created_at TEXT NOT NULL,
  UNIQUE (company_skill_id, agent_id),
  UNIQUE (company_skill_id, user_id)
);
CREATE INDEX IF NOT EXISTS company_skill_stars_company_skill_idx
  ON company_skill_stars (company_id, company_skill_id);

CREATE TABLE IF NOT EXISTS company_skill_comments (
  id TEXT PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  company_skill_id TEXT NOT NULL REFERENCES company_skills (id) ON DELETE CASCADE,
  parent_comment_id TEXT REFERENCES company_skill_comments (id) ON DELETE SET NULL,
  author_agent_id TEXT REFERENCES agents (id) ON DELETE SET NULL,
  author_user_id TEXT,
  body TEXT NOT NULL,
  deleted_at TEXT,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS company_skill_comments_skill_created_idx
  ON company_skill_comments (company_skill_id, created_at);

CREATE TABLE IF NOT EXISTS company_skill_versions (
  id TEXT PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  company_skill_id TEXT NOT NULL REFERENCES company_skills (id) ON DELETE CASCADE,
  revision_number INTEGER NOT NULL,
  label TEXT,
  release_id TEXT,
  release_name TEXT,
  released_at TEXT,
  file_inventory_json TEXT NOT NULL DEFAULT '[]',
  author_agent_id TEXT REFERENCES agents (id) ON DELETE SET NULL,
  author_user_id TEXT,
  created_at TEXT NOT NULL,
  UNIQUE (company_skill_id, revision_number)
);
CREATE UNIQUE INDEX IF NOT EXISTS company_skill_versions_skill_release_uq
  ON company_skill_versions (company_skill_id, release_id)
  WHERE release_id IS NOT NULL;
CREATE INDEX IF NOT EXISTS company_skill_versions_skill_created_idx
  ON company_skill_versions (company_skill_id, created_at);
