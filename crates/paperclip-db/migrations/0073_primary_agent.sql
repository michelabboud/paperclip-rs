CREATE TABLE IF NOT EXISTS user_company_preferences (
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  user_id TEXT NOT NULL,
  primary_agent_id TEXT REFERENCES agents (id) ON DELETE SET NULL,
  primary_agent_initialized INTEGER NOT NULL DEFAULT 0 CHECK (primary_agent_initialized IN (0, 1)),
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL,
  PRIMARY KEY (company_id, user_id)
);
CREATE INDEX IF NOT EXISTS user_company_preferences_primary_idx
  ON user_company_preferences (company_id, primary_agent_id);

WITH explicit_hires AS (
  SELECT company_id, actor_id AS user_id, entity_id AS agent_id, created_at, id AS event_id
  FROM activity_log
  WHERE actor_type = 'user' AND entity_type = 'agent'
    AND action IN ('agent.created', 'agent.hire_created')
    AND actor_id NOT IN ('', 'board', 'system', 'unknown', 'unknown-user')
), candidates AS (
  SELECT company_id, user_id, agent_id, created_at, event_id FROM explicit_hires
  UNION ALL
  SELECT a.company_id, a.created_by_user_id, a.id, a.created_at, a.id
  FROM agents a
  WHERE a.created_by_user_id IS NOT NULL
    AND a.created_by_user_id NOT IN ('', 'board', 'system', 'unknown', 'unknown-user')
    AND NOT EXISTS (
      SELECT 1 FROM explicit_hires h WHERE h.company_id = a.company_id AND h.agent_id = a.id
    )
), ranked AS (
  SELECT company_id, user_id, agent_id, created_at,
    ROW_NUMBER() OVER (PARTITION BY company_id, user_id ORDER BY created_at, event_id) AS rn
  FROM candidates
)
INSERT INTO user_company_preferences
  (company_id, user_id, primary_agent_id, primary_agent_initialized, created_at, updated_at)
SELECT h.company_id, h.user_id,
  CASE WHEN a.status <> 'terminated' AND COALESCE(m.state, 'joined') <> 'left' THEN a.id ELSE NULL END,
  1, h.created_at, h.created_at
FROM ranked h
LEFT JOIN agents a ON a.company_id = h.company_id AND a.id = h.agent_id
LEFT JOIN agent_memberships m ON m.company_id = h.company_id AND m.agent_id = a.id AND m.user_id = h.user_id
WHERE h.rn = 1
ON CONFLICT (company_id, user_id) DO NOTHING;
