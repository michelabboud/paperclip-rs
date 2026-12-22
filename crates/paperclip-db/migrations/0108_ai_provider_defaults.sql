-- W5-20 (D51/D52): ai_provider_defaults, mirror TS
-- packages/db/src/schema/ai_provider_defaults.ts. One selected
-- personal account per (company, user, provider); the legacy
-- ai_connection_defaults table is NOT created (current TS
-- service never reads/writes it). Composite FK to
-- connection_grants(company_id, id) (UNIQUE since 0057); no
-- cascade (TS declares none). Provider CHECK mirrors TS.

CREATE TABLE ai_provider_defaults (
  id TEXT PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  user_id TEXT NOT NULL,
  provider TEXT NOT NULL
    CHECK (provider IN ('anthropic', 'openai', 'openrouter', 'xai', 'google', 'github')),
  grant_id TEXT,
  updated_at TEXT NOT NULL,
  FOREIGN KEY (company_id, grant_id)
    REFERENCES connection_grants (company_id, id),
  UNIQUE (company_id, user_id, provider)
);
