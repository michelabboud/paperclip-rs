-- Issue conversation/trust substrate (Phase 18 contract Z1,
-- migration 0044): `issues.source_trust` (deferred loud since
-- 0022), conversation identity/session columns (upstream
-- `issues.ts` conversation identity), comment
-- `conversation_session_generation` + `on_behalf_of_user_id`,
-- and `companies.interaction_resolver_governance`. TEXT-adapted
-- to house style.
--
-- `conversation_boundary_comment_id` is plain with NO foreign
-- key (upstream `issues.ts:37` boundary uuid has no FK).
-- `on_behalf_of_user_id` is plain TEXT with NO FK — recorded
-- deviation (Z18-2): upstream FKs auth users, but Rust has no
-- port for that table (board sentinel `local-board` has no
-- user row); precedent is the FK-less `author_user_id`
-- (0001). Governance `'{}'` is the honest value: no Rust
-- writer exists for the interaction resolver yet.
--
-- Backfill: `issue_comments.author_type` exists since 0001
-- but no writer ever stamped it, so existing rows derive from
-- their author columns (agent when `author_agent_id` is set,
-- else user when `author_user_id` is set). Rows with neither
-- author stay NULL and fail closed (the widened `human_only`
-- predicate keeps the NULL-type `author_user_id` arm).
--
-- NOT ported here (deferred loud, contract section 6): the
-- upstream conversation identity CHECK and channel-exclusion
-- CHECK (SQLite cannot ALTER-ADD a constraint and no
-- conversation creator exists to enforce against), derived-
-- author columns, `fast_response_request_id`, and
-- `actor_profile`/`kv_labels`/`schema_blocks`/`no_sync` (no
-- reader in this slice).

ALTER TABLE issues ADD COLUMN source_trust TEXT;
ALTER TABLE issues ADD COLUMN conversation_agent_id TEXT REFERENCES agents(id);
ALTER TABLE issues ADD COLUMN conversation_user_id TEXT;
ALTER TABLE issues ADD COLUMN conversation_state TEXT;
ALTER TABLE issues ADD COLUMN conversation_session_generation INTEGER NOT NULL DEFAULT 0;
ALTER TABLE issues ADD COLUMN conversation_boundary_comment_id TEXT;
CREATE UNIQUE INDEX IF NOT EXISTS issues_conversation_identity_idx
  ON issues(company_id, conversation_agent_id, conversation_user_id);
ALTER TABLE issue_comments ADD COLUMN conversation_session_generation INTEGER;
ALTER TABLE issue_comments ADD COLUMN on_behalf_of_user_id TEXT;
ALTER TABLE companies ADD COLUMN interaction_resolver_governance TEXT NOT NULL DEFAULT '{}';

UPDATE issue_comments SET author_type = 'agent'
  WHERE author_type IS NULL AND author_agent_id IS NOT NULL;
UPDATE issue_comments SET author_type = 'user'
  WHERE author_type IS NULL AND author_agent_id IS NULL AND author_user_id IS NOT NULL;
