-- W3-12: Vercel Connect credential columns (TS tool_access.ts
-- credentialSource/externalCredential, deferred since 0054).
-- credential_source backfills 'paperclip_vault' for every existing
-- row. The PG one-of CHECKs (external credential rows must carry
-- empty credential refs) have no SQLite jsonb equivalent; the
-- route layer enforces the empty-refs gate (0057 precedent).
ALTER TABLE tool_connections ADD COLUMN credential_source TEXT NOT NULL DEFAULT 'paperclip_vault'
    CHECK (credential_source IN ('paperclip_vault', 'vercel_connect'));
ALTER TABLE tool_connections ADD COLUMN external_credential TEXT;
ALTER TABLE connection_grants ADD COLUMN external_credential TEXT;
