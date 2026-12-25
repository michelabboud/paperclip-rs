-- W4-19: what Paperclip delivered with its built-in agents, so that it can
-- tell what somebody changed since. A company has one agent of each kind.
CREATE TABLE built_in_managed_resources (
  id TEXT PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  bundle_key TEXT NOT NULL,
  resource_kind TEXT NOT NULL,
  resource_key TEXT NOT NULL,
  resource_id TEXT NOT NULL,
  stock_version TEXT NOT NULL,
  stock_hash TEXT NOT NULL,
  defaults_json TEXT NOT NULL DEFAULT '{}',
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL
);
CREATE UNIQUE INDEX built_in_managed_resources_company_bundle_resource_uq
  ON built_in_managed_resources (company_id, bundle_key, resource_kind, resource_key);
CREATE INDEX built_in_managed_resources_resource_idx
  ON built_in_managed_resources (resource_kind, resource_id);

CREATE UNIQUE INDEX agents_company_built_in_agent_key_unique_idx
  ON agents (company_id, json_extract(metadata, '$.paperclipBuiltInAgent.key'))
  WHERE json_extract(metadata, '$.paperclipBuiltInAgent.key') IS NOT NULL
    AND status <> 'terminated';
