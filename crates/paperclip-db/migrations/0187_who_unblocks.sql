-- Who has to do what so that a blocked task can go on (P110). Mirrors TS
-- `issues.unblock_descriptor` and `issues.blocked_transition_at`.

-- As JSON: `owner`, which is `{"agentId"}`, `{"userId"}` or `"board"`, and `action`.
ALTER TABLE issues ADD COLUMN unblock_descriptor TEXT;
-- Since when it is blocked. Nobody knows that of tasks that are so already.
ALTER TABLE issues ADD COLUMN blocked_transition_at TEXT;

-- Tasks become blocked in many places, so it is noted here.
CREATE TRIGGER IF NOT EXISTS issues_become_blocked AFTER UPDATE OF status ON issues
WHEN NEW.status = 'blocked' AND OLD.status <> 'blocked'
BEGIN
  UPDATE issues SET blocked_transition_at = NEW.updated_at WHERE id = NEW.id;
END;
CREATE TRIGGER IF NOT EXISTS issues_begin_blocked AFTER INSERT ON issues
WHEN NEW.status = 'blocked' AND NEW.blocked_transition_at IS NULL
BEGIN
  UPDATE issues SET blocked_transition_at = NEW.created_at WHERE id = NEW.id;
END;
CREATE TRIGGER IF NOT EXISTS issues_are_unblocked AFTER UPDATE OF status ON issues
WHEN NEW.status <> 'blocked' AND OLD.status = 'blocked'
BEGIN
  UPDATE issues SET blocked_transition_at = NULL, unblock_descriptor = NULL WHERE id = NEW.id;
END;
