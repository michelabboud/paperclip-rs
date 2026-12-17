-- Personal sidebar order and hidden inbox items.
CREATE TABLE IF NOT EXISTS user_sidebar_preferences (
  id TEXT NOT NULL PRIMARY KEY,
  user_id TEXT NOT NULL UNIQUE,
  company_order TEXT NOT NULL DEFAULT '[]',
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS company_user_sidebar_preferences (
  id TEXT NOT NULL PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  user_id TEXT NOT NULL,
  project_order TEXT NOT NULL DEFAULT '[]',
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL,
  UNIQUE (company_id, user_id)
);
CREATE INDEX IF NOT EXISTS company_user_sidebar_preferences_user_idx
  ON company_user_sidebar_preferences (user_id);
CREATE TABLE IF NOT EXISTS inbox_dismissals (
  id TEXT NOT NULL PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  user_id TEXT NOT NULL,
  item_key TEXT NOT NULL,
  kind TEXT NOT NULL DEFAULT 'dismiss' CHECK (kind IN ('dismiss', 'snooze')),
  dismissed_at TEXT NOT NULL,
  snoozed_until TEXT,
  fingerprint TEXT,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL,
  UNIQUE (company_id, user_id, item_key)
);
CREATE INDEX IF NOT EXISTS inbox_dismissals_company_item_idx
  ON inbox_dismissals (company_id, item_key);
