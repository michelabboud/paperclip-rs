-- News of the maker of the program (P28; TS `announcement_publications`,
-- `announcement_dismissals`): which there were, and who closed them.
CREATE TABLE IF NOT EXISTS announcement_publications (
  announcement_id TEXT PRIMARY KEY
);
CREATE TABLE IF NOT EXISTS announcement_dismissals (
  user_id TEXT NOT NULL,
  announcement_id TEXT NOT NULL,
  dismissed_at TEXT NOT NULL,
  PRIMARY KEY (user_id, announcement_id)
);
