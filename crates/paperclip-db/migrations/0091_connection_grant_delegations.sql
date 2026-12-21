-- W3-02: connection_grant_delegations (agent delegations of personal
-- grants + dedicated-agent sharing), verbatim TS shape
-- (packages/db/src/schema/tool_access.ts:301-320). Standing rows:
-- no status/expiry — removal is deletion; subject is implicit via
-- the parent grant (subject_user_id for kind=user, subject_agent_id
-- for kind=agent).
CREATE TABLE IF NOT EXISTS connection_grant_delegations (
    id TEXT PRIMARY KEY,
    company_id TEXT NOT NULL REFERENCES companies(id) ON DELETE CASCADE,
    grant_id TEXT NOT NULL,
    agent_id TEXT NOT NULL REFERENCES agents(id) ON DELETE CASCADE,
    created_by_user_id TEXT NOT NULL,
    created_at TEXT NOT NULL,
    CONSTRAINT connection_grant_delegations_company_grant_fk
        FOREIGN KEY (company_id, grant_id)
        REFERENCES connection_grants(company_id, id) ON DELETE CASCADE
);
CREATE INDEX IF NOT EXISTS connection_grant_delegations_company_agent_idx
    ON connection_grant_delegations(company_id, agent_id);
CREATE UNIQUE INDEX IF NOT EXISTS connection_grant_delegations_grant_agent_uq
    ON connection_grant_delegations(grant_id, agent_id);
