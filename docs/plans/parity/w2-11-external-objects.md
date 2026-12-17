# W2-11 · External objects linked to tasks

Dev mode is production. For the builder, read `docs/guides/small-model-lanes.md` first. Size is 3 routes, 2 tables.
At close-out the coordinator starts [W2-11b](w2-11b-external-objects-refresh.md), the strong builder's refresh lane.

**Threat sketch.** Readers control issue references and batches. Authors control link text. Check company, project,
issue and conversation visibility before projection. Strip URL credentials and omit quarantined sources. Read routes
use stored snapshots and perform no network calls. W2-11b owns provider calls and refresh writes.

**Goal.** Show linked objects and their cached statuses on one issue or across a batch of visible issues. Keep object
identity company-scoped and preserve each mention's origin.

**Copy from** `crates/paperclip-server/src/routes_tree_control.rs` for issue loading, scoped reads and request errors.

| File | Change |
|---|---|
| `crates/paperclip-db/migrations/NNNN_external_objects.sql` | New. The coordinator assigns NNNN. |
| `crates/paperclip-db/src/lib.rs` | Append to `MIGRATIONS` and add `pub mod external_objects;`. |
| `crates/paperclip-db/tests/phase13_store.rs` | Append the migration assertion to `fresh_migrate_applies_0001_through_0059_in_order` (currently 59); raise its length and use the assigned number in its name. |
| `crates/paperclip-db/src/external_objects.rs` | New store types, source synchronization and projections. |
| `crates/paperclip-server/src/routes_external_objects.rs` | New three handlers, access and source helpers, and inline tests. |
| `crates/paperclip-server/src/routes_issues.rs` and `routes_mcp4.rs` | Hook the existing issue/comment and document reference-sync paths. |
| `crates/paperclip-server/src/issue_references.rs` | Expose the existing Markdown, punctuation and issue-link parsers as `pub(crate)`. |
| `crates/paperclip-server/src/routes_environments.rs` | Permit `enableExternalObjects` in the existing experimental settings PATCH. |
| `crates/paperclip-server/src/lib.rs` | Module, merge and three API description entries. |

## Step 1 · Migration

```sql
CREATE TABLE external_objects (
  id TEXT NOT NULL PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  provider_key TEXT NOT NULL,
  plugin_id TEXT,
  object_type TEXT NOT NULL,
  external_id TEXT NOT NULL,
  sanitized_canonical_url TEXT,
  canonical_identity_hash TEXT,
  display_key TEXT,
  icon_key TEXT,
  display_title TEXT,
  status_key TEXT,
  status_label TEXT,
  status_icon_key TEXT,
  status_category TEXT NOT NULL DEFAULT 'unknown',
  status_tone TEXT NOT NULL DEFAULT 'neutral',
  liveness TEXT NOT NULL DEFAULT 'unknown',
  is_terminal INTEGER NOT NULL DEFAULT 0 CHECK (is_terminal IN (0, 1)),
  data_json TEXT NOT NULL DEFAULT '{}',
  remote_version TEXT,
  etag TEXT,
  last_resolved_at TEXT,
  last_changed_at TEXT,
  last_error_at TEXT,
  next_refresh_at TEXT,
  refresh_started_at TEXT,
  refresh_token TEXT,
  last_error_code TEXT,
  last_error_message TEXT,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL,
  UNIQUE (company_id, provider_key, object_type, external_id),
  UNIQUE (company_id, provider_key, object_type, canonical_identity_hash)
);
CREATE TABLE external_object_mentions (
  id TEXT NOT NULL PRIMARY KEY,
  company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE,
  source_issue_id TEXT NOT NULL REFERENCES issues (id) ON DELETE CASCADE,
  source_kind TEXT NOT NULL CHECK (source_kind IN ('title', 'description', 'comment', 'document', 'property', 'plugin')),
  source_record_id TEXT,
  document_key TEXT,
  property_key TEXT,
  matched_text_redacted TEXT,
  sanitized_display_url TEXT,
  canonical_identity_hash TEXT,
  canonical_identity_json TEXT,
  object_id TEXT REFERENCES external_objects (id) ON DELETE SET NULL,
  provider_key TEXT,
  detector_key TEXT,
  object_type TEXT,
  confidence TEXT NOT NULL DEFAULT 'exact' CHECK (confidence IN ('exact', 'likely', 'possible')),
  created_by_plugin_id TEXT,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL
);
CREATE INDEX external_object_mentions_company_issue_idx
  ON external_object_mentions (company_id, source_issue_id, source_kind, created_at, id);
CREATE INDEX external_object_mentions_company_object_idx
  ON external_object_mentions (company_id, object_id);
CREATE UNIQUE INDEX external_object_mentions_source_identity_uq ON external_object_mentions
  (company_id, source_issue_id, source_kind, (COALESCE(source_record_id, '')), (COALESCE(document_key, '')),
   (COALESCE(property_key, '')), canonical_identity_hash);
```

Append to `MIGRATIONS` and assert at index NNNN minus 1 in the migration test. Check with `cargo test -j 8 -p paperclip-db`.

## Step 2 · Store reads and mention writers

Add these items in the database module. Use step 4's camelCase values, `time::OffsetDateTime` and the parent's row helpers.

```rust
#[derive(Clone, Copy)]
pub enum ExternalSource { Title, Description, Comment(Uuid), Document(Uuid) }

pub struct ExternalMentionInput {
    pub canonical_url: String,
    pub canonical_identity: Value,
    pub canonical_hash: String,
    pub provider_key: String,
    pub detector_key: String,
    pub object_type: String,
    pub external_id: String,
    pub display_key: Option<String>,
    pub icon_key: Option<String>,
    pub display_title: String,
    pub confidence: String,
}

// On impl Store
pub async fn external_objects_enabled(&self) -> StoreResult<bool>;
pub async fn list_external_object_groups(
    &self, cid: Uuid, ids: &BTreeSet<Uuid>, at: OffsetDateTime,
) -> StoreResult<BTreeMap<Uuid, Vec<Value>>>;
pub async fn list_external_source_records(
    &self, cid: Uuid, issue: Uuid,
) -> StoreResult<Vec<ExternalSource>>;
pub async fn sync_external_object_source(
    &self, cid: Uuid, issue: Uuid, source: ExternalSource,
    detect: impl FnOnce(&str, Option<&Value>) -> Vec<ExternalMentionInput>,
) -> StoreResult<()>;
```

- For groups, query explicit mention and object columns with a left join on both object ID and company ID.
  Filter on company and requested source issue IDs (chunks of 200). Check both companies on every source join.
  Require a live comment for a comment mention and a live matching issue-document link for a document mention.
  Order by `source_kind, created_at, id`. Group in first-seen order by object ID, or by mention ID if the object is
  null. Missing IDs yield no map entry. Sample time once per response. For nonterminal objects only, project a stored
  `fresh` as `stale` when `nextRefreshAt <= at`. Reads leave the stored liveness alone.
- `list_external_source_records` returns title, description, live comment IDs and linked document IDs for the issue,
  in that order and then by ID. Use the company on the issue, comments, document and link joins.
- For sync use `self.begin_write().await?`, then take the issue row lock using
  `UPDATE issues SET id = id WHERE company_id = ? AND id = ?`. Zero rows means a deleted or unavailable issue; return
  successfully without creating data. Read the latest source on the same transaction: `issues.title` or
  `issues.description`, `issue_comments.body` for a live comment, or `documents.latest_body` joined to
  `issue_documents` (take `key` from the link). Read each source's `source_trust` JSON. Missing or null source text
  yields an empty detection list. Decode invalid source JSON as a store error.
- Upsert by `(company_id, provider_key, object_type, external_id)` in that key order. On a hit keep its snapshot,
  ID and original timestamp. New rows get the initial display fields, canonical identity and unknown status/liveness.
  Re-read its ID after insert/conflict. Reconcile mentions for exactly the selected source: keep IDs and `created_at`
  for surviving hashes, update changed fields and delete vanished hashes. Title and description have null
  `source_record_id`, comments/documents have their UUID. Store the sanitized URL as both redacted text and display
  URL. `property_key` and plugin fields are null for these writers. Keep unreferenced object caches. Mint IDs with
  `new_id()`, bind values, and use one `fmt_time(now())` timestamp in the write transaction.

Check with `cargo check -j 8 -p paperclip-db`.

## Step 3 · Produce links and apply issue visibility

Add these functions to `routes_external_objects.rs` for this lane and W2-11b. Reuse the named symbols in
`services/trust_preset.rs`, `routes_tree_control.rs`, `routes_issues.rs`, `auth.rs` and `services/authorization.rs`.

```rust
pub(crate) async fn issue_for_external_objects(
    state: &AppState, actor: &Actor, reference: &str,
) -> Result<Issue, ApiError>;
async fn readable_external_ids(
    state: &AppState, actor: &Actor, cid: Uuid, ids: BTreeSet<Uuid>,
) -> Result<BTreeSet<Uuid>, ApiError>;
pub(crate) async fn external_objects_enabled(state: &AppState) -> Result<bool, ApiError>;
pub(crate) fn detect_external_links(text: &str, trust: Option<&Value>) -> Vec<ExternalMentionInput>;
pub(crate) async fn sync_external_source_safely(
    state: &AppState, cid: Uuid, issue: Uuid, source: ExternalSource,
);
```

Read `experimental_json` on the default singleton through the new store method. Treat an absent row as disabled.
Add the boolean key to `ALLOWED` in `patch_instance_experimental` and its required-fields text. Use the existing
instance-admin and validation logic. Hook synchronization after `replace_issue_reference_mentions` succeeds in
`routes_issues::sync_issue_references` (title, description and ordinary comment) and
`routes_mcp4::sync_reference_source` (only document). Call the store sync with `detect_external_links`. Skip sync
when disabled. Warn with the source kind and IDs only on failure so the existing mutation still returns success.

Detector rules, in order:

1. Skip quarantined sources using `is_low_trust_quarantined`. Reuse `issue_references::strip_markdown_code`,
   `trim_trailing_punctuation` and `parse_issue_reference_href`. Scan HTTP(S) tokens case-insensitively, ending at
   whitespace or angle brackets/parentheses. Skip relative and issue-reference links. Parse with `reqwest::Url`.
   Refuse credentials in the authority, missing hosts, URLs over 2048 bytes or paths changed by `paperclip_domain::redaction::redact_text`.
   Strip query and fragment. Lowercase the host, preserve port if non-default and keep path (default `/`).
   The canonical identity is `{"host":<host and optional port>,"path":<path>,"scheme":<scheme>}`.
   Hash its compact JSON with those keys in alphabetical order using `auth::sha256_hex`. Keep first per hash, up to
   50 accepted URLs per source. Never persist the complete token from the input.
2. HTTPS GitHub links on `github.com` or `www.github.com` at the default port, with exactly
   `/owner/repo/pull/number` or `/owner/repo/issues/number`, become provider/detector `github`. Owner and repo
   consist of ASCII letters, digits, dot, underscore or dash, excluding dot and dot-dot. Number is a positive
   decimal integer with no leading zero and at most JavaScript's safe integer limit. Normalize GitHub host to
   `github.com` and owner/repo to lowercase for stored identity; repeat canonical hashing after normalization.
   Object type is `pull_request` or `issue`, external ID is `owner/repo#pull/number` or `owner/repo#issues/number`,
   display key is `GitHub Pull Request` or `GitHub Issue`, icon key `github`, display title `owner/repo#number`,
   confidence `exact`.
3. Other accepted links use provider `url`, detector `generic-url`, type `link`, hash as external ID, sanitized
   URL as title, null display/icon keys and confidence `possible`.

For single-issue reads require authentication, use `Store::get_issue_by_ref` with a trimmed, uppercased reference,
then `actor.can_access_company` and the same issue visibility filter as bulk. Missing, unreadable or inaccessible
issues share 404 `Issue not found`. For bulk require authentication, parse the company UUID, check
`can_access_company` and `Store::get_company`. A wrong, missing or inaccessible company gives 404 `resource not found`.

Intersect all IDs with real issues in that company before access checks. For board use `tree_board_actor` and
`Store::readable_tree_issues`. Also require matching `conversation_user_id` for personal conversations, even for
administrators. For agents, check `load_authorization_inputs` plus `authorization::decide(ProjectRead)` for the
agent's project access, passing its verified responsible user into the inputs and `DecideActor::Agent`. Require
that user's active membership when present. After project access, allow an open issue. For a private issue use the
responsible user's non-admin `TreeControlActor` read scope when present, and otherwise require the calling agent
to be the assignee or creator. For conversations require the exact `conversation_agent_id` and matching
responsible/conversation user. Treat a blank responsible ID as absent.
Select `visibility`, `created_by_agent_id` and other access fields directly from `issues` in company-scoped
batches of at most 200. Never assume those fields are on the Rust `Issue` struct. Use
`resolve_actor_source_trust_state` with the real issue context to honor the existing low-trust run boundary for
agent reads; its denial conceals the issue. Reuse these checks for the refresh gate.

Check with `cargo check -j 8 -p paperclip-server`.

## Step 4 · Routes and exact responses

| Address and handler | 200 body |
|---|---|
| `GET /api/issues/{id}/external-objects` · `list_external_objects` | Array of `{"object":object-or-null,"mentions":[mention],"mentionCount":1,"sourceLabels":["Title"]}`. Empty/disabled is `[]`. |
| `GET /api/issues/{id}/external-object-summary` · `get_external_object_summary` | Summary. Empty/disabled uses the default below. |
| `POST /api/companies/{companyId}/issues/external-object-summaries` · `get_external_object_summaries` | `{"summaries":{"<issue UUID>":summary}}`. Include readable issues with an object row, including `unknown` liveness. Empty/disabled is `{"summaries":{}}`. |

Handlers take `State<AppState>, Actor, Path<String>`. POST adds `Result<Json<Value>, JsonRejection>`. Return `Result<Response, ApiError>`.

Object keys are `id, companyId, providerKey, pluginId, objectType, externalId, sanitizedCanonicalUrl,
canonicalIdentityHash, displayKey, iconKey, displayTitle, statusKey, statusLabel, statusIconKey, statusCategory,
statusTone, liveness, isTerminal, data, remoteVersion, etag, lastResolvedAt, lastChangedAt, lastErrorAt,
nextRefreshAt, refreshStartedAt, lastErrorCode, lastErrorMessage, createdAt, updatedAt`. Convert `is_terminal`
to a boolean and `data_json` to an object. Keep missing values null. The refresh token is internal.
Mention keys are `id, companyId, sourceIssueId, sourceKind, sourceRecordId, documentKey, propertyKey,
matchedTextRedacted, sanitizedDisplayUrl, canonicalIdentityHash, canonicalIdentity, objectId, providerKey,
detectorKey, objectType, confidence, createdByPluginId, createdAt, updatedAt`. Parse `canonicalIdentity` as an
object or null. Labels in first-seen order are `Title`, `Description`, `Comment`, `Document: <key>`,
`Property: <key>` and `Plugin`. With no key use `Document` or `Property`. Remove duplicate labels.

Summary default is `{"total":0,"byStatusCategory":{},"byLiveness":{},"highestSeverity":"neutral","staleCount":0,"authRequiredCount":0,"unreachableCount":0,"objects":[]}`.
Count each non-null grouped object once. Omit zero categories. The `objects` list projects
`id, providerKey, objectType, displayKey, iconKey, displayTitle, statusIconKey, statusCategory, statusTone,
liveness, isTerminal` in group order. Choose the highest severity by `neutral`/`muted` (rank 0, ties keep
`neutral`), `success`, `info`, `warning`, `danger`. Use danger for `auth_required` or `unreachable`,
warning for `rate_limited` or `stale`, and the stored tone otherwise when calculating that rank.

Before checking feature state, validate bulk body as a strict JSON object `{"issueIds":[UUID strings]}`. Allow zero
to 1000 entries before deduplication; accept standard hyphenated UUIDs regardless of case, canonicalize and
deduplicate. Return 400 `Invalid JSON body` for syntax errors and 400 `Validation error` for other bad input.
Use `ApiError` and the `{"error":"..."}` envelope. Database or projection errors return 500 `internal server error`.

| Caller | Both issue GETs | Company batch POST |
|---|---|---|
| Nobody signed in | 401 `authentication required` | Same |
| Agent of this company | 200 on a readable issue; otherwise 404 `Issue not found` | 200, only readable in-company issues |
| Agent of another company | 404 `Issue not found` | 404 `resource not found` |
| Viewer | 200 on a readable issue | 200, filtered |
| Member | 200 on a readable issue | 200, filtered |
| Administrator | Same; only effective instance admins have the existing tree-admin visibility | 200, filtered |
| Local board | 200 on a readable issue | 200, filtered |

For board readers outside the authorized company use the same 404s. Restricted read-only board keys retain the
auth extractor's 403 `read-only board key` on POST. Add `pub mod routes_external_objects;` beside
`routes_issues`, merge after it, and add one entry per address using the above methods in the API description
list of `crates/paperclip-server/src/lib.rs`. Check with `cargo check -j 8 -p paperclip-server`.

## Step 5 · Tests

Run with the in-memory store and direct router requests. Seed provider snapshots using the new store or SQL, with
no network. Exercise source writers through the existing issue/comment/document routes.

| Test | Input | Expected |
|---|---|---|
| `external_groups_track_real_sources` | Same GitHub link in title, description and comment, plus a generic document link | Two objects, correct source labels/count/order. Editing/removing sources removes their mentions. |
| `external_sync_is_safe_and_repeatable` | Repeated identical source, embedded credentials, query/fragment, code samples and quarantined comment | One stable mention for the accepted distinct URL. No credentials, query, fragment, code or quarantined text enter the cache. |
| `external_summary_counts_unique_objects` | Multiple mentions, stale due date, terminal object, auth/rate failures and unresolved mention | One count per object, correct liveness ranks and severity, explicit null fields. Unresolved mention excluded from summary. |
| `external_permissions_hide_other_companies_and_people` | Signed out, foreign agent, inaccessible project/private conversation, viewer and local board | Rights as above. Rejected bulk IDs are omitted without counts. A valid second reader cannot see another person's conversation. |
| `external_batch_validates_before_querying_objects` | Missing array, extra key, null, malformed ID, 1001 entries, then empty and repeated IDs | 400 for invalid bodies; empty map for empty request. Repeated IDs yield one key. |
| `external_flags_gate_all_reads` | Disabled with existing cached rows, then enable through experimental admin PATCH | Empty GET and batch shapes while disabled, rows visible after enable, no write on read. |

Check with `cargo test -j 8 -p paperclip-server --lib routes_external_objects`, then formatting and clippy from the guide.

## Differences from the original

- The original uses two tables. Keep mentions in their own table so issues can share a cached object without
  sharing mention provenance. Plugin identity columns are nullable text because Rust has no corresponding plugin table.
- Rust's existing project, issue and trust projections govern access. Quarantined sources do not enter the shared
  cache. The typed Rust error envelope and concealed company 404s replace Express authorization/validation details.
- Cap URL count and length for bounded synchronous indexing. Prior issues are indexed on supported writes or the W2-11b
  refresh; the read path never backfills. Plugin/property mention producers and periodic refresh have their own scope.

For the coordinator, TypeScript `server/src/routes/issues.ts:536` and `:11564`,
`server/src/services/external-objects.ts:565` and `:691`, `packages/db/src/schema/external_object_mentions.ts:8`,
`packages/shared/src/types/external-object.ts:9`, and `server/src/__tests__/external-object-routes.test.ts:205`.
