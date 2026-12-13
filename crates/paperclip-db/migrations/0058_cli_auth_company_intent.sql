-- Public challenge creation stores the company selection without verifying it.
-- Keep the historical FK column for existing databases and snapshot its value.
ALTER TABLE cli_auth_challenges ADD COLUMN requested_company_intent TEXT;
UPDATE cli_auth_challenges
SET requested_company_intent = requested_company_id
WHERE requested_company_id IS NOT NULL;

-- Legacy company creation did not enroll the administrator. Preserve access
-- for unrevoked keys without reactivating or changing any existing membership.
-- Owner grants are resolved from the membership role at request time.
-- Reuse one key UUID per company and user as the membership ID.
WITH unrevoked_keys AS (
  SELECT id, company_id, LOWER(TRIM(responsible_user_id)) AS user_id, created_at
  FROM agent_api_keys
  WHERE revoked_at IS NULL
  UNION ALL
  SELECT id, company_id, user_id, created_at
  FROM board_api_keys
  WHERE revoked_at IS NULL AND company_id IS NOT NULL
)
INSERT INTO company_memberships (id, company_id, principal_type, principal_id,
                                 status, membership_role, created_at, updated_at)
SELECT MIN(k.id), k.company_id, 'user', u.id, 'active', 'owner',
       MIN(k.created_at), MIN(k.created_at)
FROM unrevoked_keys k
JOIN "user" u ON k.user_id IN (u.id, REPLACE(u.id, '-', ''),
                              '{' || u.id || '}', 'urn:uuid:' || u.id)
WHERE u.is_instance_admin = 1
  AND NOT EXISTS (
    SELECT 1 FROM company_memberships m
    WHERE m.company_id = k.company_id AND m.principal_type = 'user' AND m.principal_id = u.id
  )
GROUP BY k.company_id, u.id;

-- The old heartbeat wrote the status alone when a budget hold was requested.
UPDATE agents
SET pause_reason = 'budget'
WHERE status = 'paused' AND pause_reason IS NULL
  AND EXISTS (
    SELECT 1 FROM approvals a
    WHERE a.company_id = agents.company_id
      AND a.requested_by_agent_id = agents.id
      AND a.status = 'pending' AND a.type = 'budget_override_required'
  );
