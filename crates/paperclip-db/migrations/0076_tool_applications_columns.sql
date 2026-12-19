-- W3-06 tool applications management: widen tool_applications
-- (0054) to the TS 14-column shape. The five columns deferred
-- since 0054 arrive here; plugin_id carries no FK because this
-- port has no plugins catalog table (plugin_state /
-- plugin_entities are keyed by manifest id), so the FK and the
-- plugin existence check land with the plugin substrate.
ALTER TABLE tool_applications ADD COLUMN description TEXT;
ALTER TABLE tool_applications ADD COLUMN plugin_id TEXT;
ALTER TABLE tool_applications ADD COLUMN owner_agent_id TEXT
  REFERENCES agents (id) ON DELETE SET NULL;
ALTER TABLE tool_applications ADD COLUMN owner_user_id TEXT;
ALTER TABLE tool_applications ADD COLUMN archived_at TEXT;
