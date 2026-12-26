-- The kinds of adapters that new agents can not have here (P108). Agents that
-- have one already go on with it.
ALTER TABLE instance_settings ADD COLUMN disabled_adapters TEXT NOT NULL DEFAULT '[]';
