CREATE TABLE external_objects (
  id TEXT NOT NULL PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  provider_key TEXT NOT NULL,
  plugin_id TEXT,
  object_type TEXT NOT NULL,
  external_id TEXT NOT NULL,
  sanitized_canonical_url TEXT,
  canonical_identity_hash TEXT,
  display_key TEXT,
  icon_key TEXT,
  display_title TEXT,
  status_key TEXT,
  status_label TEXT,
  status_icon_key TEXT,
  status_category TEXT NOT NULL DEFAULT 'unknown',
  status_tone TEXT NOT NULL DEFAULT 'neutral',
  liveness TEXT NOT NULL DEFAULT 'unknown',
  is_terminal INTEGER NOT NULL DEFAULT 0 CHECK (is_terminal IN (0, 1)),
  data_json TEXT NOT NULL DEFAULT '{}',
  remote_version TEXT,
  etag TEXT,
  last_resolved_at TEXT,
  last_changed_at TEXT,
  last_error_at TEXT,
  next_refresh_at TEXT,
  refresh_started_at TEXT,
  refresh_token TEXT,
  last_error_code TEXT,
  last_error_message TEXT,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL,
  UNIQUE (company_id, provider_key, object_type, external_id),
  UNIQUE (company_id, provider_key, object_type, canonical_identity_hash)
);
CREATE TABLE external_object_mentions (
  id TEXT NOT NULL PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  source_issue_id TEXT NOT NULL REFERENCES issues (id) ON DELETE CASCADE,
  source_kind TEXT NOT NULL CHECK (source_kind IN ('title', 'description', 'comment', 'document', 'property', 'plugin')),
  source_record_id TEXT,
  document_key TEXT,
  property_key TEXT,
  matched_text_redacted TEXT,
  sanitized_display_url TEXT,
  canonical_identity_hash TEXT,
  canonical_identity_json TEXT,
  object_id TEXT REFERENCES external_objects (id) ON DELETE SET NULL,
  provider_key TEXT,
  detector_key TEXT,
  object_type TEXT,
  confidence TEXT NOT NULL DEFAULT 'exact' CHECK (confidence IN ('exact', 'likely', 'possible')),
  created_by_plugin_id TEXT,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL
);
CREATE INDEX external_object_mentions_company_issue_idx
  ON external_object_mentions (company_id, source_issue_id, source_kind, created_at, id);
CREATE INDEX external_object_mentions_company_object_idx
  ON external_object_mentions (company_id, object_id);
CREATE UNIQUE INDEX external_object_mentions_source_identity_uq ON external_object_mentions
  (company_id, source_issue_id, source_kind, (COALESCE(source_record_id, '')), (COALESCE(document_key, '')),
   (COALESCE(property_key, '')), canonical_identity_hash);
