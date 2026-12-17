# W4-04 Remote agent profile metadata

Builder: small (`muse-ember-1.1`). Dev mode: production. First: none. Size: 2 routes, 1 table, 2 new files.
The coordinator assigns the migration number and starts the next ready plan after checks and acceptance.
Read `docs/guides/small-model-lanes.md` first.

**Goal.** A board operator can list and save company profiles for the Amazon Web Services (AWS) AgentCore runner.
Record only the named resource identifiers, retention acknowledgement and qualification metadata. A qualified
revision is immutable. The handler completes entirely in the local database.

**Threat sketch.** A caller could cross a company boundary, submit credential material in metadata or overwrite a
qualified profile concurrently. Reuse board/company access, validate the fixed field set and values before
persistence, and serialize same-company profile writes. Workload identity and invocation admission belong to the
runner, outside these two routes.

**Copy from** `crates/paperclip-server/src/routes_workspace_preferences.rs` for the company gate and tests.

| File | Change |
|---|---|
| `crates/paperclip-db/migrations/NNNN_remote_agent_profiles.sql` | New migration below |
| `crates/paperclip-db/src/lib.rs` | Migration entry, types and two methods near `set_workspace_preference` |
| `crates/paperclip-db/tests/phase13_store.rs` | Append ordered version assertion and increase its expected length |
| `crates/paperclip-server/src/routes_remote_agent_profiles.rs` | New handlers and tests |
| `crates/paperclip-server/src/lib.rs` | Module, merge and one description entry |

## Step 1. Migration

```sql
CREATE TABLE IF NOT EXISTS remote_agent_profiles (
  id TEXT NOT NULL PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  profile_key TEXT NOT NULL,
  display_name TEXT NOT NULL,
  service TEXT NOT NULL CHECK (service = 'aws_bedrock_agentcore_harness'),
  configuration TEXT NOT NULL,
  enabled INTEGER NOT NULL DEFAULT 0 CHECK (enabled IN (0, 1)),
  retention_acknowledged INTEGER NOT NULL DEFAULT 0 CHECK (retention_acknowledged IN (0, 1)),
  qualification TEXT NOT NULL DEFAULT '{}',
  qualified_at TEXT,
  qualified_revision TEXT,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL,
  UNIQUE (company_id, profile_key),
  CHECK ((qualified_at IS NULL AND qualified_revision IS NULL) OR
         (qualified_at IS NOT NULL AND qualified_revision IS NOT NULL))
);
CREATE INDEX IF NOT EXISTS remote_agent_profiles_company_name_idx
  ON remote_agent_profiles (company_id, display_name, id);
```

Append `("NNNN_remote_agent_profiles", include_str!("../migrations/NNNN_remote_agent_profiles.sql"))` to
`MIGRATIONS`. Check with `cargo test -j 8 -p paperclip-db`.

## Step 2. Store

Add the input type below. Project the public object in one helper used by both methods. Parse stored configuration
and qualification using the store's JSON parser. A storage or parse failure is a 500, never a partially shaped row.

```rust
pub struct PutRemoteAgentProfile {
    pub profile_key: String,
    pub display_name: String,
    pub configuration: Value,
    pub enabled: bool,
    pub retention_acknowledged: bool,
    pub qualification: Value,
    pub revision: Option<String>,
}
```

| Function on `Store` | Behavior |
|---|---|
| `pub async fn list_remote_agent_profiles(&self, company_id: Uuid) -> StoreResult<Vec<Value>>` | Select the explicit profile columns below, only this company, ordered by display name and id. Every stored row has the supported service. |
| `pub async fn put_remote_agent_profile(&self, company_id: Uuid, actor_id: &str, input: &PutRemoteAgentProfile) -> StoreResult<Value>` | Insert or update one row by company and profile key. Return the saved projection. |

The setter uses `self.begin_write().await?`. Acquire the company's writer lock with
`UPDATE companies SET updated_at = updated_at WHERE id = ?`. If it touches no row return `StoreError::NotFound`.
Read any existing row by company and key on that connection. If it has `qualified_at` and the input revision is
missing or different, return `StoreError::Conflict("Qualified Remote Agent configuration revision is immutable; create a new profile key".to_owned())`.
Otherwise upsert on `(company_id,profile_key)`, keeping id and creation time. Set both qualification columns on
the first enabled, attested save. Once set they are sticky, including when disabled. Both are null on a never-enabled
profile. Use `new_id()` and `fmt_time(now())`. Always update `updated_at`. Use explicit column names for
`RETURNING` and build the answer before committing. Store the validated JSON strings and integer booleans.

Inside the same transaction write the activity using the column list of `Store::log_activity`, action
`remote_agent_profile.upserted`, actor type `user` and actor id from the caller, entity type
`remote_agent_profile`, entity id the profile id, both agent and run id null. Details contain
`profileKey,service,enabled,retentionAcknowledged,qualifiedRevision` only.

Check with `cargo check -j 8 -p paperclip-db`.

## Step 3. Routes

| Route | Answer |
|---|---|
| `GET /api/companies/{cid}/remote-agent-profiles` | 200 list. Optional `service=aws_bedrock_agentcore_harness` gives the same list. |
| `POST /api/companies/{cid}/remote-agent-profiles` | 201 saved profile on either insert or update. |

Each profile is exactly `{"id","companyId","profileKey","displayName","service","configuration","enabled","retentionAcknowledged","qualification","qualifiedAt","qualifiedRevision","createdAt","updatedAt"}`.
Map each to its underscore-separated column. All ids and times are strings. Both qualification result fields are
null until the first successful enable. Booleans are booleans. `configuration` and `qualification` are objects.

After the authenticated API layer, parse the company UUID. Check `actor.can_access_company`, then
`actor.require_board()`. On POST also call `actor.require_company` for the viewer write check. Confirm
`state.store.get_company` on both paths and derive the audit id with `crate::routes_issues::board_user_id`.
A malformed, missing or inaccessible company is 404 `resource not found`.

| Caller | GET | POST |
|---|---|---|
| Nobody signed in | 401 `authentication required` | Same |
| Agent of this company | 403 `board access required` | Same |
| Agent of another company | 404 `resource not found` | Same |
| Viewer | Allowed | 403 `Viewer access is read-only` |
| Member | Allowed | Allowed |
| Administrator | Allowed in accessible company | Same |
| Local board | Allowed in existing company | Same |

### Input

Check the gate before examining a `Result<Json<Value>, JsonRejection>` or query result. GET permits a single
`service` parameter with the literal value above. Incorrect or repeated service is 422
`Unsupported remote agent service`. Other query fields are ignored.

POST requires a JSON object or 422 `Remote Agent profile body is required`. Process fields in the following order.
All semantic errors use `ApiError::validation` (422). Other store failures are 500 `internal server error`.

1. Refuse a `credentialSecretId` key (including null) with `AWS AgentCore profiles use workload identity, not a credential secret`.
   Require `service` equal to `aws_bedrock_agentcore_harness` or `Unsupported remote agent service`.
   Accept only these further top-level keys: `profileKey,displayName,configuration,enabled,retentionAcknowledged,qualification`.
   Unknown key gives `Unsupported Remote Agent profile field`, without repeating its text. The two flags
   default false when omitted. A nonboolean gives `enabled and retentionAcknowledged must be booleans`.
2. Trim `profileKey` and `displayName`, require strings of 1–200 characters, no controls. For invalid values use
   `Profile key is required` or `Display name is required`. If `Uuid::parse_str` accepts the key, answer
   `Profile key must not be UUID-shaped`. Reject credential-shaped text as below.
3. `configuration` is an object. Its required string keys are `region,accountId,harnessArn,harnessVersion,endpointArn,endpointQualifier,agentRuntimeArn,memoryArn,memoryId,invocationRoleArn,contextBucket,contextPrefix,contextKmsKeyArn,qualificationRevision,defaultModel`.
   Strings must have a nonblank trim and at most 2048 characters without controls. Preserve exact text for digest.
   A missing/bad field gives `configuration.<field> is required`. Permit only those keys and `eventExpiryDays`
   and `defaultMaxEstimatedSessionCostUsd`. For an unknown key give `Unsupported configuration field`.
   A missing/nonobject configuration gives `Remote Agent configuration must be an object`.
4. Require `eventExpiryDays` numerically equal to 90, `qualificationRevision` exactly
   `aws-agentcore-harness-context-v2`, `defaultModel` exactly `global.anthropic.claude-sonnet-4-6`, and a
   finite positive numeric `defaultMaxEstimatedSessionCostUsd`. Error texts in that order:
   `AWS AgentCore profile requires a 90-day Memory expiry`,
   `AWS AgentCore profile requires the qualified harness revision`,
   `Remote Agent model must be global.anthropic.claude-sonnet-4-6`,
   `AWS AgentCore default estimated spend ceiling must be positive`.
5. `enabled:true` requires acknowledgement or `Enabling a remote agent requires retention acknowledgement`.
   Qualification omitted or `{}` means unattested. A nonobject gives `AWS AgentCore qualification must be an object`.
   Enabled and unattested gives `AWS AgentCore qualification attestation is required before enablement`. A nonempty
   object must have exactly one key, `suite`, or `AWS AgentCore qualification must contain the exact qualification attestation fields`.
   Its value must equal `aws-agentcore-harness-context-v2` or
   `AWS AgentCore qualification attestation does not match the qualified harness suite`.

Add `fn has_credential_shape(value: &str) -> bool` in the new route file. Reuse
`paperclip_domain::redaction::redact_text` to detect bearer/basic, credential pairs and JWT-shaped fragments
by comparing redacted and original text. Also refuse trimmed case-insensitive Basic/Bearer words followed by
whitespace and any nonblank token, the prefix `sk-` followed by at least 8 ASCII alphanumeric/underscore/hyphen
bytes, any of `gho_`, `ghp_`, `ghu_`, `ghs_`, `ghr_` followed by at least 12 ASCII alphanumerics,
`xoxb-`/`xoxa-`/`xoxp-`/`xoxr-`/`xoxs-` followed by nonwhitespace, `AKIA` plus 16 ASCII uppercase
letters or digits, or a PEM private key header. Use ASCII tests and prefix stripping, without a dependency.
Exempt the exact fixed public model literal. Apply the check to both names, each configuration string and
qualification's string value before persistence. Use `<label> must not contain credential-shaped keys or values`,
where label is `Remote Agent profile`, `Remote Agent configuration`, or `Remote Agent qualification`.
Strict object keys forbid credential fields at every level. Never interpolate a guessed secret into an error.

Add `fn qualification_revision(input: &PutRemoteAgentProfile) -> Result<Option<String>, ApiError>`.
If qualification is empty, return None. Otherwise build an object with `service`, `configuration`,
`retentionAcknowledged`, and `qualification`. For this hash only, `configuration` omits `defaultModel` and
`defaultMaxEstimatedSessionCostUsd`. Normalize `eventExpiryDays` to integer 90 in the hash. Sort keys lexically
recursively by building the JSON object from a `BTreeMap`, serialize compactly with `serde_json`, and wrap
`crate::auth::sha256_hex` as `sha256:<digest>`. An already-qualified row with a different digest yields the
409 store error specified above. Input never supplies `qualifiedAt` or `qualifiedRevision` directly.

Register `pub mod routes_remote_agent_profiles;` and `routes_remote_agent_profiles::routes()` after
`routes_workspace_preferences` in their lists. Add `("/api/companies/{cid}/remote-agent-profiles", &["get", "post"],
"List or save remote agent profiles")` after the company workspace-preference description.
Check with `cargo check -j 8 -p paperclip-server`.

## Step 4. Tests

Use the in-memory test harness and two companies. A valid synthetic fixture uses region `us-east-1`,
account id `123456789012`, nonsecret example identifiers for the required string fields and the exact
model/suite/expiry values above. Use an IAM role ARN with dummy account as `invocationRoleArn` and spend ceiling 1.

| Test | Input | Expected |
|---|---|---|
| `remote_profile_disabled_then_enabled` | Save disabled with valid attestation, enable with acknowledgement | 201 both, stable id/creation time, then non-null qualification timestamp and digest |
| `remote_profile_repeat_and_allowed_change` | Repeat enabled write and change display name and spend ceiling | 201, one row, same qualification timestamp/digest, sorted list contains updated profile |
| `remote_profile_qualified_revision_is_immutable` | Change role identifier or drop attestation after qualification | 409, saved values unchanged |
| `remote_profile_bad_metadata_is_refused` | Credential field, unknown config key, secret-shaped names/values, wrong suite/model/expiry, missing/zero spend | 422, corresponding error, nothing stored or audited |
| `remote_profile_gate_and_viewer` | Anonymous, same and foreign agents, viewer, second member of same company | 401/403/404 as in the rights table. A viewer can read the same company data as a member and receives 403 on POST |
| `remote_profile_company_isolation` | Repeat same key in two companies, then look up foreign company | One distinct row each. Inaccessible company 404 |
| `remote_profile_concurrent_first_qualification` | Two inputs with different immutable configs for one company and key | One establishes the digest, the second sees conflict, exactly one qualified row |

Check with `cargo test -j 8 -p paperclip-server --lib routes_remote_agent_profiles`, then format and clippy from the guide.

## Differences from the original

- The port uses strict JSON field types, input bounds and explicit unknown-key rejection. Errors avoid echoing
  arbitrary field names which could contain credential material.
- The digest uses Rust's lexically sorted serialization. It is stable in this port. Qualified rows here are
  created by this port. Same-company writer serialization protects the first qualified revision.
- The shared company fence returns 404 for invisible companies before the board check.

Source anchors for the coordinator are `server/src/routes/remote-agent-profiles.ts:20–86`,
`server/src/services/remote-agent-profiles.ts:43–289`, `server/src/services/provider-profile-qualification.ts:14–172`,
`packages/db/src/schema/remote_agent_profiles.ts`, and `server/src/services/remote-agent-profiles.test.ts`.
