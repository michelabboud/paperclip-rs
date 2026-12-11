-- User secret declarations (Phase 21 C1, migration 0045):
-- mirrors upstream `user_secret_declarations`
-- (`packages/db/src/schema/user_secret_declarations.ts`)
-- TEXT-adapted to house style (0039 precedent). A declaration
-- binds one user-secret definition to one consumer target at
-- one config path; the unique target-path index is the sync
-- op's replace key. No CHECK on `config_path` grammar at DDL
-- (upstream has none; the store validates).

CREATE TABLE IF NOT EXISTS user_secret_declarations (
  id TEXT PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  user_secret_definition_id TEXT NOT NULL REFERENCES user_secret_definitions (id) ON DELETE CASCADE,
  target_type TEXT NOT NULL,
  target_id TEXT NOT NULL,
  config_path TEXT NOT NULL,
  env_key TEXT NOT NULL,
  version_selector TEXT NOT NULL DEFAULT 'latest',
  required INTEGER NOT NULL DEFAULT 1 CHECK (required IN (0, 1)),
  allow_missing_override INTEGER NOT NULL DEFAULT 0 CHECK (allow_missing_override IN (0, 1)),
  label TEXT,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS user_secret_declarations_company_idx
  ON user_secret_declarations (company_id);
CREATE INDEX IF NOT EXISTS user_secret_declarations_definition_idx
  ON user_secret_declarations (user_secret_definition_id);
CREATE INDEX IF NOT EXISTS user_secret_declarations_target_idx
  ON user_secret_declarations (company_id, target_type, target_id);
CREATE INDEX IF NOT EXISTS user_secret_declarations_company_required_idx
  ON user_secret_declarations (company_id, required);
CREATE UNIQUE INDEX IF NOT EXISTS user_secret_declarations_target_path_uq
  ON user_secret_declarations (company_id, target_type, target_id, config_path);
CREATE INDEX IF NOT EXISTS user_secret_declarations_required_override_idx
  ON user_secret_declarations (company_id, allow_missing_override)
  WHERE allow_missing_override = 1;
