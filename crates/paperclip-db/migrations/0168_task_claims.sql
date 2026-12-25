-- Tasks that somebody took for a while (P58). By which name a program has it.
ALTER TABLE issues ADD COLUMN claim_holder_profile TEXT;

CREATE INDEX IF NOT EXISTS issues_claims_idx ON issues (claim_lease_expires_at)
  WHERE claim_token_hash IS NOT NULL;

-- Whoever moves a task on or gives it to somebody else takes it from who has it.
-- One that nobody has then can be taken again.
CREATE TRIGGER IF NOT EXISTS issues_claim_ends
AFTER UPDATE OF status, assignee_agent_id, assignee_user_id, hidden_at ON issues
WHEN OLD.claim_token_hash IS NOT NULL AND NEW.claim_token_hash IS OLD.claim_token_hash
  AND (NEW.status IS NOT OLD.status
    OR NEW.assignee_agent_id IS NOT OLD.assignee_agent_id
    OR NEW.assignee_user_id IS NOT OLD.assignee_user_id
    OR NEW.hidden_at IS NOT OLD.hidden_at)
BEGIN
  UPDATE issues SET claim_token_hash = NULL, claim_holder_agent_id = NULL,
    claim_holder_user_id = NULL, claim_holder_profile = NULL, claim_leased_at = NULL,
    claim_lease_expires_at = NULL, claim_epoch = claim_epoch + 1,
    status = CASE WHEN NEW.status = 'in_progress' AND NEW.assignee_agent_id IS NULL
      AND NEW.assignee_user_id IS NULL THEN 'todo' ELSE status END
  WHERE id = NEW.id;
END;

-- A task that is taken up again can be tried as often as a new one.
CREATE TRIGGER IF NOT EXISTS issues_claims_begin_anew AFTER UPDATE OF status ON issues
WHEN NEW.claim_attempt_count > 0 AND OLD.status IN ('blocked', 'done', 'cancelled')
  AND NEW.status NOT IN ('blocked', 'done', 'cancelled')
BEGIN
  UPDATE issues SET claim_attempt_count = 0 WHERE id = NEW.id;
END;
