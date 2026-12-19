-- W3-36: plugin registry final TS shape (packages/db/src/schema/
-- plugins.ts; TS migration 0029, house TEXT style). Status is
-- unconstrained TEXT (no CHECK, TS parity; the 6-value enum lives
-- in TypeScript). The other 11 plugin tables (jobs, runs,
-- webhooks, logs, state, entities, namespaces, migrations,
-- managed resources, lifecycle acks/cursors, connector legacy)
-- are deferred to W3-37/38/39 — not here.
--
-- LOUD DEFERRAL: loader execution (npm/local fetch + manifest
-- validation, worker activation, bundled auto-provision,
-- capability-escalation approval, devUiUrl proxy) is NOT wired in
-- W3-36. Install validates fully then defers loudly; lifecycle
-- ops are DB-status-only (mirrors TS prod wiring, where the route
-- lifecycle is constructed without a loader).
CREATE TABLE plugins (
  id TEXT PRIMARY KEY,
  plugin_key TEXT NOT NULL,
  package_name TEXT NOT NULL,
  version TEXT NOT NULL,
  api_version INTEGER NOT NULL DEFAULT 1,
  categories TEXT NOT NULL DEFAULT '[]',
  manifest_json TEXT NOT NULL,
  status TEXT NOT NULL DEFAULT 'installed',
  install_order INTEGER,
  package_path TEXT,
  last_error TEXT,
  installed_at TEXT NOT NULL,
  updated_at TEXT NOT NULL
);
CREATE UNIQUE INDEX plugins_plugin_key_idx ON plugins (plugin_key);
CREATE INDEX plugins_status_idx ON plugins (status);
CREATE TABLE plugin_company_settings (
  id TEXT PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  plugin_id TEXT NOT NULL REFERENCES plugins (id) ON DELETE CASCADE,
  enabled INTEGER NOT NULL DEFAULT 1,
  settings_json TEXT NOT NULL DEFAULT '{}',
  last_error TEXT,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL
);
CREATE UNIQUE INDEX plugin_company_settings_company_plugin_idx
  ON plugin_company_settings (company_id, plugin_id);
