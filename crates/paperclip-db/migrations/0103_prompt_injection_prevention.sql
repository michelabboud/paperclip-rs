-- W3-42 prompt injection prevention settings (substrate only).
-- TS schema/prompt_injection_prevention.ts companyPromptInjectionPrevention
-- (packages/db/src/schema/prompt_injection_prevention.ts:6-14), DDL
-- 0362_large_roughhouse.sql. Singleton per company (company_id PK);
-- absent row means defaults (disabled, default model) — no backfill.
-- connection_id/grant_id carry NO FK deliberately (TS: deletion must
-- leave an explainable, replaceable preference). updated_at has NO
-- default (explicit-stamp house rule); the app stamps fmt_time(now()).
-- The invocations ledger + live classifier defer to W3-42b; TS 0362
-- side-effects on cost_events/budget_reservations already landed in
-- 0001/0071.

CREATE TABLE company_prompt_injection_prevention (
  company_id TEXT PRIMARY KEY REFERENCES companies (id) ON DELETE CASCADE,
  connection_id TEXT,
  grant_id TEXT,
  enabled INTEGER NOT NULL DEFAULT 0 CHECK (enabled IN (0, 1)),
  model TEXT NOT NULL DEFAULT 'openai/gpt-oss-safeguard-20b',
  updated_at TEXT NOT NULL,
  CONSTRAINT company_prompt_injection_configured CHECK (
    (connection_id IS NULL) = (grant_id IS NULL)
    AND (enabled = 0 OR connection_id IS NOT NULL)
  )
);
