# W3-11 — Machine sign-in, AWS OIDC setup, Railway SSH

Plan: frozen from the W3-11 research workflow (7 primaries + critic + synthesis; critic corrections adopted). TS: `tool-access.ts:1164/1184/1191/1200/1220/1236/2085`, `oauth/client-credentials-service.ts`, `oauth/client-credentials.ts`, `connectors/aws/setup.ts`, `services/railway-ssh.ts`. **No migration** — TS has no `tool_machine_sign_ins` table (critic-falsified premise); state folds into `tool_connections.config` + credential refs + grant refs (OD-1). Latest migration stays 0093.

## Frozen decisions

- **OD-1 persistence:** fold (config jsonb + refs + `create_secret_wide`/`rotate_secret`). Concurrency: read-compare `signInState` (clientAuth+clientId+credentialRevision+refs) before patch; SQLite writer serialization approximates FOR UPDATE (divergence D1).
- **OD-2 AWS:** setup-template route only; STS minter (`assumeRoleWithWebIdentity` + CreateOAuth2TokenWithIAM) is follow-up **W3-11b** (D2).
- **OD-3 test depth:** pinned recheck (simplified: re-fetch advertised issuers from resource origin metadata; mismatch → 422 `client_credentials_issuer_changed`) → token → live `tools/list` probe → save vault+config → org grant → activate → catalog insert from probe tools. Skills/plugin-catalog load skipped (D3).
- **OD-4 guards:** house bundles — create: board + active non-viewer + quiet-manager (403 org reason verbatim); get/test/rotate/complete/aws/railway: configure access (creator-or-manager, verbatim 403); agents refused (D4).
- **OD-5 validation:** strict schemas → 400 `Validation error`.
- **OD-6 vault:** `create_secret_wide` (value_sha256/fingerprint caller-computed) + `rotate_secret` in-place version bumps; secret names = configPath-derived (`oauth.client_private_key` etc. as secret NAME like W3-10 connect flow, refs carry configPath).
- **OD-7 health/catalog:** probe tools/list counts as health; catalog rows inserted via new local helper mirroring gallery insert (widen gallery fn pub(crate) if clean, else duplicate small).
- **OD-8 crypto:** NO new deps (none exist). Keygen/signing via `openssl` CLI subprocess (genpkey RSA-2048 / EC prime256v1; `dgst -sha256 -sign`), SPKI DER parsed in-house for JWK + RFC7638 thumbprint, ES256 DER→raw conversion. Randomness from `/dev/urandom`. Railway ed25519 via `/usr/bin/ssh-keygen` subprocess BEFORE tx (critic correction; D5). Missing binaries → 422 verbatim-ish messages (D6).

## Contracts (verbatim-ish; codes in messages only per house envelope D8-precedent)

### Machine sign-in settings (config.oauth gate)
Readable iff `grantType=client_credentials` + `clientAuth.method`∈{private_key_jwt,client_secret_basic,client_secret_post} + `tokenUrl` string. Preconditions (get/test/rotate/complete): removed/cancelled → 422 `This connection was removed and can no longer be used.`; policy≠shared → 422 `Machine sign-in is only for connections your organization shares with every agent.`; no settings → 422 `This connection doesn't use machine sign-in`.

### POST /api/companies/{companyId}/tools/machine-sign-in (create, 201)
Strict `{link, name?, authorizationServer?, method, clientId?, clientSecret?, scopes?, applicationId?}`. URL-embedded secret → 400 `Remove the key from the server address and paste it into the secret field instead.` Application missing → 400. Discovery: authorizationServer verbatim-as-tokenUrl (issuer null) → advertised (POST server/discover challenge + PRM authorization_servers) → origin well-knowns; metadata requires token_endpoint + issuer match; grant_types_supported must include client_credentials else 422. Method checks (auth methods / signing algs). paperclip_key: keygen (RS256 preferred unless only ES256). Persist draft+disabled connection (shared policy), vault key/secret BEFORE insert, orphan cleanup on failure. Resp `{connectionId, connection, machineSignIn}`. Activity `tool_connection.machine_sign_in_created` identifiers only.

### GET /api/tool-connections/{connectionId}/machine-sign-in (200 status)
`{connectionId, method, clientId, issuer, tokenUrl, scopes, publicKey, pendingPublicKey, hasClientSecret, lastTokenAt}`.

### POST .../machine-sign-in/test (200 ConnectToolAppResult)
Strict optional `{clientId?, clientSecret?, scopes?}`. Pinned recheck → trial token (form encodings per method; private_key_jwt assertion aud=tokenUrl 60s) → probe Bearer tools/list → save (vault `oauth.access_token` required-ref + optional secret replacement; config.oauth stamps; credentialRevision+1) → ensure org grant (+providerTenant.oauth stamps, clear expired refreshLease) → activate (connection+application active/enabled; removed → 409) → catalog insert. Resp `{connectionId, application, connection, catalog, actions{readOnly,canMakeChanges}, suggestedDefaults:{access:"all_agents",askFirstRiskLevels:[]}, auth:null}`.

### POST .../machine-sign-in/rotate
Secret: trial token with NEW secret first; save replaces secret ref, drops key refs; `completed:true`. Key: stage pending (config `clientAuth.pendingKey` public + vault `oauth.client_private_key_next`); `completed:false`.

### POST .../machine-sign-in/rotate/complete (no body)
No pending → 422 `There's no new key waiting. Start a key rotation first.` Vault missing → 422. Kid mismatch → 409. Trial token with staged key → promote (rotate in place onto `oauth.client_private_key`, refs swap, revision+1), delete retired vault rows post-commit.

### GET /api/tool-connections/{connectionId}/aws-setup
Configure access. Non-AWS-role → 422 `This connection does not use an AWS role.` Availability reasons verbatim (`no_public_url|not_https|has_port|loopback|address_changed`); issuer `{origin}/oidc/companies/{companyId}`; subject `connection:{connectionId}`; audience `sts.amazonaws.com`; roleName `paperclip-{connectionId}` sanitized/truncated 64; trustPolicy + CloudFormation JSON (OIDCProvider Retain + Role, read_only default ReadOnlyAccess, full → required ARN param pattern); console URL hardcoded string; `savedRoleArn` (non-draft + name match + ARN pattern); `issuerPublished` from workload-identity key set (house op if exists else false — D7).

### POST /api/tool-connections/{connectionId}/railway/ssh
Strict discriminated `{action:prepare|enable|remove, grantId, knownHosts?}`. Railway predicate (mcp_remote+oauth+paperclip_vault+sourceTemplateKey railway+methodKey mcp-oauth+url https://mcp.railway.com) else 422 `Connect Railway before configuring container access.` Grant active else 422 `Select an active Railway authorization.`; user-grant owner mismatch 403 `Only this authorization's owner can configure its SSH key.`; other grant configured 409 `Remove the existing container key before choosing another authorization.` Prepare: idempotent if ref+publicKey exist; else ssh-keygen BEFORE tx, vault secret `railway.ssh_private_key` on GRANT refs, config.railwaySsh={grantId,publicKey,knownHosts:"",enabled:false}. Enable: knownHosts validated (≤5 lines `ssh.railway.com <type> <b64>`, else 400 `Paste verified known_hosts lines for ssh.railway.com only, without aliases, wildcards or comments.`). Remove: delete secret row, railwaySsh null. Resp setup|null. Missing ssh-keygen → 422 `Generating a Railway key requires system OpenSSH (ssh-keygen) on the Paperclip runtime.`

## Steps

- **S0** Crypto helpers (`machine_crypto.rs` in-module): urandom bytes, openssl keygen/sign subprocess (tempdir 0600), SPKI DER→JWK+thumbprint, JWT assertion. Check: unit tests (RSA+EC keygen→thumbprint stable, RS256 verify via openssl dgst -verify, ES256 sig raw conversion).
- **S1** Settings/status readers + GET route + preconditions. Check: parse fixtures (missing algs → ES256 fallback), status shape, personal-refused 422.
- **S2** Create route + discovery. Check: stub AS metadata → 201 draft, vault written, no private key in resp/config; url-secret 400; unsupported grant 422.
- **S3** Token request core (3 auth methods, pinned SSRF client). Check: basic has no body secret; post has body pair; jwt claims aud/kid; invalid_client 422 rejected; invalid_scope 422.
- **S4** Test route end-to-end vs stub AS+MCP. Check: pre-register 422 draft untouched; success active+catalog+access_token vault; failed retest keeps creds.
- **S5** Rotate secret + key stage + complete. Check: two-phase (old signs while pending; complete promotes, next ref gone); wrong secret keeps old; no-pending 422 verbatim.
- **S6** AWS setup route. Check: happy 200 fields; full vs read_only template diff; address_changed; non-aws 422.
- **S7** Railway SSH route. Check: prepare pubkey format + grant ref; enable validation 400s; owner mismatch 403; remove deletes secret+config null.
- **S8** Close-out: fmt/clippy, regressions (gallery, handoff, oauth lanes), CI lane `routes_tool_machine_signin`, commit/push/CI.

## Divergences

D1 optimistic concurrency approx · D2 AWS STS minter deferred (W3-11b) · D3 test skills/plugin load skipped; pinned recheck simplified · D4 agents refused on all routes · D5 keygen before tx (railway) · D6 openssl/ssh-keygen CLI runtime deps · D7 issuerPublished false if no house key-set op · D8 error codes not echoed (house envelope).
