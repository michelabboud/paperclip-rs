-- By which names programs from outside may work in a company (P53). NULL is
-- what is usual for the server: any name on one's own machine, only keys of
-- agents on one that others reach.

ALTER TABLE companies ADD COLUMN agent_identity_policy TEXT
  CHECK (agent_identity_policy IN ('open_local_profiles', 'delegated_profiles', 'strict_agent_keys'));
