-- Chat publications staging ledger (Phase 22 D1, migration
-- 0046): mirrors upstream `chat_publications`
-- (`packages/db/src/schema/chat_channels.ts`) TEXT-adapted to
-- house style (0034 precedent). Creation stages `pending`
-- rows only; live provider dispatch stays deferred loud (no
-- worker claim this phase, rows carry the dispatch-deferred
-- `redacted_error` string). Deliberate divergences:
-- - Composite tenant FKs `(company, endpoint/conversation/
--   issue/comment)` are NOT ported (0034 precedent): single-
--   column FKs plus `UNIQUE (company_id, id)`; tenancy is
--   enforced by store-scoped predicates.
-- - `payload` is the JSON safe-payload text; this phase
--   stages single-part `{"text": ...}` payloads only.

CREATE TABLE IF NOT EXISTS chat_publications (
  id TEXT PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  endpoint_id TEXT NOT NULL REFERENCES chat_endpoints (id) ON DELETE CASCADE,
  conversation_id TEXT NOT NULL REFERENCES chat_conversations (id) ON DELETE CASCADE,
  issue_id TEXT NOT NULL REFERENCES issues (id) ON DELETE RESTRICT,
  comment_id TEXT REFERENCES issue_comments (id) ON DELETE SET NULL,
  idempotency_key TEXT NOT NULL,
  payload TEXT NOT NULL,
  state TEXT NOT NULL DEFAULT 'pending' CHECK (state IN ('pending', 'streaming', 'published', 'retry', 'delivery_unknown', 'failed', 'cancelled', 'awaiting_consent')),
  provider_message_id TEXT,
  provider_url TEXT,
  attempts INTEGER NOT NULL DEFAULT 0,
  redacted_error TEXT,
  next_attempt_at TEXT,
  published_at TEXT,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL,
  UNIQUE (company_id, id),
  UNIQUE (company_id, idempotency_key)
);
CREATE INDEX IF NOT EXISTS chat_publications_work_idx
  ON chat_publications (state, next_attempt_at);
CREATE INDEX IF NOT EXISTS chat_publications_comment_destination_idx
  ON chat_publications (company_id, comment_id, endpoint_id, conversation_id)
  WHERE comment_id IS NOT NULL;
