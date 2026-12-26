-- What a connection or a chat channel signs in with, or did (P104). It is given
-- to use and not to be known, and stays so when the connection lets go of it.
ALTER TABLE company_secrets ADD COLUMN signs_in INTEGER NOT NULL DEFAULT 0;

CREATE TRIGGER IF NOT EXISTS tool_connections_sign_in
AFTER INSERT ON tool_connections
BEGIN
  UPDATE company_secrets SET signs_in = 1
  WHERE company_id = NEW.company_id AND scope = 'company' AND signs_in = 0 AND id IN (
    SELECT lower(json_extract(NEW.credential_refs, r.fullkey || '.secretId'))
      FROM json_each(CASE WHEN json_valid(NEW.credential_refs)
        THEN NEW.credential_refs ELSE '[]' END) r
    UNION SELECT lower(json_extract(NEW.credential_secret_refs, r.fullkey || '.secretId'))
      FROM json_each(CASE WHEN json_valid(NEW.credential_secret_refs)
        THEN NEW.credential_secret_refs ELSE '[]' END) r);
END;

CREATE TRIGGER IF NOT EXISTS tool_connections_other_sign_in
AFTER UPDATE OF credential_refs, credential_secret_refs ON tool_connections
BEGIN
  UPDATE company_secrets SET signs_in = 1
  WHERE company_id = NEW.company_id AND scope = 'company' AND signs_in = 0 AND id IN (
    SELECT lower(json_extract(NEW.credential_refs, r.fullkey || '.secretId'))
      FROM json_each(CASE WHEN json_valid(NEW.credential_refs)
        THEN NEW.credential_refs ELSE '[]' END) r
    UNION SELECT lower(json_extract(NEW.credential_secret_refs, r.fullkey || '.secretId'))
      FROM json_each(CASE WHEN json_valid(NEW.credential_secret_refs)
        THEN NEW.credential_secret_refs ELSE '[]' END) r);
END;

CREATE TRIGGER IF NOT EXISTS connection_grants_sign_in
AFTER INSERT ON connection_grants
BEGIN
  UPDATE company_secrets SET signs_in = 1
  WHERE company_id = NEW.company_id AND scope = 'company' AND signs_in = 0 AND id IN (
    SELECT lower(json_extract(NEW.credential_secret_refs, r.fullkey || '.secretId'))
      FROM json_each(CASE WHEN json_valid(NEW.credential_secret_refs)
        THEN NEW.credential_secret_refs ELSE '[]' END) r);
END;

CREATE TRIGGER IF NOT EXISTS connection_grants_other_sign_in
AFTER UPDATE OF credential_secret_refs ON connection_grants
BEGIN
  UPDATE company_secrets SET signs_in = 1
  WHERE company_id = NEW.company_id AND scope = 'company' AND signs_in = 0 AND id IN (
    SELECT lower(json_extract(NEW.credential_secret_refs, r.fullkey || '.secretId'))
      FROM json_each(CASE WHEN json_valid(NEW.credential_secret_refs)
        THEN NEW.credential_secret_refs ELSE '[]' END) r);
END;

CREATE TRIGGER IF NOT EXISTS chat_endpoints_sign_in
AFTER INSERT ON chat_endpoints
BEGIN
  UPDATE company_secrets SET signs_in = 1
  WHERE company_id = NEW.company_id AND scope = 'company'
    AND id IN (NEW.signing_secret_id, NEW.webhook_secret_id);
END;

CREATE TRIGGER IF NOT EXISTS chat_endpoints_other_sign_in
AFTER UPDATE OF signing_secret_id, webhook_secret_id ON chat_endpoints
BEGIN
  UPDATE company_secrets SET signs_in = 1
  WHERE company_id = NEW.company_id AND scope = 'company'
    AND id IN (NEW.signing_secret_id, NEW.webhook_secret_id);
END;

-- Some are known by their name alone: the secret of an OAuth client, and what a
-- connection keeps under its own id, wherever it writes that down.
CREATE TRIGGER IF NOT EXISTS company_secrets_of_connections
AFTER INSERT ON company_secrets
WHEN NEW.scope = 'company'
  AND (NEW.name LIKE 'tool_oauth:%' OR NEW.name = 'oauth.client_secret'
    OR NEW.name GLOB '????????-????-????-????-????????????:*')
BEGIN
  UPDATE company_secrets SET signs_in = 1 WHERE id = NEW.id;
END;

UPDATE company_secrets SET signs_in = 1
WHERE scope = 'company' AND (
  name LIKE 'tool_oauth:%' OR name = 'oauth.client_secret'
  OR name GLOB '????????-????-????-????-????????????:*'
  OR EXISTS (SELECT 1 FROM chat_endpoints e WHERE e.company_id = company_secrets.company_id
    AND company_secrets.id IN (e.signing_secret_id, e.webhook_secret_id))
  OR EXISTS (SELECT 1 FROM tool_connections c WHERE c.company_id = company_secrets.company_id
    AND (instr(lower(c.credential_refs), '"' || company_secrets.id || '"') > 0
      OR instr(lower(c.credential_secret_refs), '"' || company_secrets.id || '"') > 0))
  OR EXISTS (SELECT 1 FROM connection_grants g WHERE g.company_id = company_secrets.company_id
    AND instr(lower(g.credential_secret_refs), '"' || company_secrets.id || '"') > 0));
