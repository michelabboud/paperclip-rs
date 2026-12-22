-- W3-29 MCP connection skills (SEP-2640 review substrate).
-- TS schema/tool_access.ts toolMcpSkills/toolMcpSkillFiles, migration
-- 0474_milky_wolf_cub.sql (sole creator; snapshot 0522 unchanged).
-- One row per MCP-published skill; identity is (company, connection,
-- skill URI) and approval binds to manifest_digest. File bytes live only
-- in tool_mcp_skill_files.content_base64, written after size+SHA-256
-- verification (lazy cache; live fetch is W3-29b). There is deliberately
-- NO foreign key between the two tables (TS parity; linkage is logical
-- via company+connection+uri/digest). status/status_reason vocabularies
-- are TS constants only (pending_review|approved|declined|unavailable;
-- new|changed|dynamic|too_large|invalid|verification_failed|removed) —
-- no DB CHECK, mirroring TS. reviewed_by_user_id is plain TEXT, no FK.

CREATE TABLE tool_mcp_skills (
  id TEXT PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  connection_id TEXT NOT NULL REFERENCES tool_connections (id) ON DELETE CASCADE,
  skill_uri TEXT NOT NULL,
  name TEXT NOT NULL,
  description TEXT NOT NULL DEFAULT '',
  frontmatter TEXT NOT NULL,
  manifest TEXT,
  manifest_digest TEXT,
  status TEXT NOT NULL DEFAULT 'pending_review',
  status_reason TEXT,
  approved_manifest_digest TEXT,
  allowed_tools_approved INTEGER NOT NULL DEFAULT 0,
  reviewed_at TEXT,
  reviewed_by_user_id TEXT,
  last_seen_at TEXT NOT NULL,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL
);

CREATE UNIQUE INDEX tool_mcp_skills_connection_uri_idx
  ON tool_mcp_skills (company_id, connection_id, skill_uri);

CREATE INDEX tool_mcp_skills_company_status_idx
  ON tool_mcp_skills (company_id, status);

CREATE TABLE tool_mcp_skill_files (
  id TEXT PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  connection_id TEXT NOT NULL REFERENCES tool_connections (id) ON DELETE CASCADE,
  file_uri TEXT NOT NULL,
  digest TEXT NOT NULL,
  size INTEGER NOT NULL,
  content_base64 TEXT NOT NULL,
  created_at TEXT NOT NULL
);

CREATE UNIQUE INDEX tool_mcp_skill_files_digest_idx
  ON tool_mcp_skill_files (company_id, connection_id, file_uri, digest);
