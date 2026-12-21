-- W3-08: widen tool_oauth_states with the generic OAuth start
-- fields TS connect/startOAuth persists (subjectAgentId,
-- returnTo, issueId, interactionId, requestedScopes). All
-- nullable: the W3-01 GitHub sign-in rows never set them.
ALTER TABLE tool_oauth_states ADD COLUMN subject_agent_id TEXT;
ALTER TABLE tool_oauth_states ADD COLUMN return_to TEXT;
ALTER TABLE tool_oauth_states ADD COLUMN issue_id TEXT;
ALTER TABLE tool_oauth_states ADD COLUMN interaction_id TEXT;
ALTER TABLE tool_oauth_states ADD COLUMN requested_scopes TEXT;
