-- P36: whose GitHub sign-in a project may use, by the word of that person,
-- for the GitHub account it was when they said so.
ALTER TABLE projects ADD COLUMN git_authorization_grant_id TEXT
  REFERENCES connection_grants (id) ON DELETE SET NULL;
ALTER TABLE projects ADD COLUMN git_authorized_by_user_id TEXT;
ALTER TABLE projects ADD COLUMN git_authorized_account_id TEXT;
