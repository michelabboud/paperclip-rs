# W2-11b · Refresh external objects

Builder: strong. Refresh calls GitHub and can use a company-scoped GitHub credential.
Dev mode is production. Read `docs/guides/small-model-lanes.md` first. Size is 1 route, 0 migrations.
Requires W2-11. The coordinator accepts the evidence and starts the next authorized task at close-out.

**Threat sketch.** An issue writer can submit arbitrary link text and object IDs. Recheck issue scope and exact run
ownership, restrict credentials to their company, and use a fixed provider origin. Cap requests and responses. Store
only validated projections and fixed error messages. Refresh claims fence competing writers across server processes.

**Goal.** Refresh one issue's linked GitHub objects and return the current snapshots, including when a refresh fails
or is skipped. Reconcile links on an issue from before W2-11 without requiring a content edit.

**Copy from** `crates/paperclip-server/src/services/skill_github_http.rs` for bounded HTTP reads and a hardened client.
Use the existing API and store types listed below and the JSON object keys in W2-11.

| File | Change |
|---|---|
| `crates/paperclip-db/src/external_objects.rs` | Add refresh read, claim and completion methods. Extract the object projection used by W2-11 for both paths. |
| `crates/paperclip-server/src/routes_external_objects.rs` | Add the POST and inline tests. |
| `crates/paperclip-server/src/services/external_object_refresh.rs` | New resolver, fixed error mapping and injectable transport for tests. |
| `crates/paperclip-server/src/services/mod.rs` | Add `pub mod external_object_refresh;` by the GitHub services. |
| `crates/paperclip-server/src/lib.rs` | Add one API description entry after the W2-11 addresses. |

## Step 1 · Store claim and completion

Add these store signatures to the W2-11 database module. These `Value` parameters/returns are JSON objects with the
fields in W2-11. Use `time::OffsetDateTime` and the parent's `fmt_time` and `new_id`.

```rust
pub enum ExternalRefreshClaim {
    Gone,
    Backoff(Value),
    InProgress(Value),
    Claimed { object: Value, token: Uuid },
    AgentAuthorityChanged,
}

pub enum ExternalRefreshOutcome {
    NoResolver,
    Resolved(Value),
    Failed { liveness: &'static str, error_code: &'static str,
             error_message: &'static str, retry_after_secs: u32 },
}
pub struct ExternalRefreshActor<'a> {
    pub actor_id: &'a str, pub agent_id: Option<Uuid>, pub run_id: Option<Uuid>,
    pub responsible_user_id: Option<&'a str>,
}

// On impl Store
pub async fn claim_external_refresh(
    &self, cid: Uuid, issue: Uuid, id: Uuid, at: OffsetDateTime,
    actor: &ExternalRefreshActor<'_>,
) -> StoreResult<ExternalRefreshClaim>;
pub async fn complete_external_refresh(
    &self, cid: Uuid, issue: Uuid, id: Uuid, token: Uuid, at: OffsetDateTime,
    outcome: &ExternalRefreshOutcome, actor: &ExternalRefreshActor<'_>,
) -> StoreResult<Option<(Value, bool)>>;
```

- Claim under `self.begin_tree_write(cid).await?`, using the SQLite writer and PostgreSQL company lock that
  `Store::checkout_issue` uses. The helper is in `crates/paperclip-db/src/tree_control.rs`. Under that lock
  recheck the current issue, agent assignment and run checkout from step 3. Changed agent ownership gives
  `AgentAuthorityChanged`. Lock the same-company object with a no-op UPDATE if a scoped mention with a live
  source still links that issue to it. Zero rows returns `Gone`. Read explicit columns. Future
  `next_refresh_at` returns `Backoff`. A claim younger than
  300 seconds returns `InProgress`. Otherwise set `refresh_started_at`, new `refresh_token` and `updated_at`,
  commit, and return the claimed object (without the token in its JSON) and the separate lease token.
- Complete in `self.begin_write().await?`. Lock and update only where company, object ID and token all match.
  If the link disappeared, clear this token's lease and return `None`. If it remains linked but the token
  changed, return the current object and false. For an applied result return the projected object and true.
  Insert any resolved status-change activity in this transaction using the previous status from before the update.
- In all applied outcomes clear `refresh_started_at` and `refresh_token` and update `updated_at`.
  `NoResolver` sets `next_refresh_at = at + 300 seconds`. Keep old status and terminal flag; a nonterminal
  previously fresh object becomes stale.
  `Failed` keeps display/status fields and last-resolved/changed times, sets the supplied liveness and error
  fields, records `last_error_at`, clears `is_terminal`, and retries after the supplied seconds.
- `Resolved` updates display/status fields, terminal flag, allowlisted data, remote version and ETag.
  Copy the previous display fields, data, remote version or ETag when the corresponding input is null.
  Set `liveness = 'fresh'`, set `last_resolved_at`, clear all error fields and use a 300-second refresh interval.
  Bump `last_changed_at` only if one of `status_key, status_label, status_icon_key, status_category,
  status_tone, is_terminal` actually changed.
- Use bound values, one clock sample per transaction and W2-11's object projection. A dropped request's lease
  expires, and a later owner fences off the dropped request's write. Never hold a transaction during HTTP.

Check with `cargo check -j 8 -p paperclip-db`.

## Step 2 · Provider

Use `reqwest::Url` and the already-built no-redirect, no-proxy `state.skill_scan_shared.client`. Factor HTTP
into a private generic transport boundary so tests return status, selected headers and bounded bytes in memory.
Add `pub(crate) async fn resolve_external_object(state: &AppState, cid: Uuid, object: &Value) -> ExternalRefreshOutcome`
in the service. Wrap the full provider operation in a ten-second deadline. Limit each response to 1 MiB using a
streamed length cap even when content length is absent. Reject excess bytes, redirects and malformed JSON. Do not log
request headers, raw bodies, URLs from provider errors, or credential material.

Other than a provider/type pair of GitHub `issue` or `pull_request`, return `NoResolver` without HTTP.
Parse stored `externalId` by W2-11's exact GitHub identity rules, including the matching type. Invalid stored
identity is a failed refresh. Build requests exclusively under `https://api.github.com/repos/{owner}/{repo}`,
using URL path segments for owner/repo and appending `issues/{number}` or `pulls/{number}`. The stored canonical
URL is display-only. Use the `application/vnd.github+json` accept header, API version `2022-11-28`, and
`paperclip-external-object-resolver` user agent.

Resolve the first usable active company-scoped `GITHUB_TOKEN`, `GH_TOKEN`, or `PAPERCLIP_GITHUB_TOKEN` from
`Store::get_secret_by_name(cid, name, "company")` and `Store::get_active_company_secret`.
Require provider `local_encrypted` and absent owner user/agent/project/plugin and external reference. Use
`services::secrets::global_provider` and `SecretProvider::decrypt` with the same company ID and latest stored
ciphertext. Trim empty values. If no active supported credential exists, use anonymous HTTP.
If matching active supported material exists but all its resolutions fail, return `github_token_unavailable`
with no HTTP. Never use an instance-wide or user-owned token. Send a resolved token only as Bearer to the fixed
GitHub origin. Keep credentials outside the refresh outcome, response and activity records.

| Provider result | Result reason/liveness and error code | Stored error text |
|---|---|---|
| Invalid stored identity | `unreachable`, `github_invalid_identity` | `GitHub object identity is invalid.` |
| Credential resolution fails | `auth_required`, `github_token_unavailable` | `Configured GitHub credentials could not be resolved.` |
| Timeout or transport failure | `unreachable`, `github_fetch_failed` | `GitHub could not be reached while refreshing this object.` |
| 401 | `auth_required`, `github_auth_required` | `GitHub authentication is required to refresh this object.` |
| 403 with remaining limit other than zero | `auth_required`, `github_forbidden` | `GitHub rejected the configured credentials for this object.` |
| 429 or 403 with remaining limit zero | `rate_limited`, `github_rate_limited` | `GitHub rate limit reached while refreshing this object.` |
| 404 and repository probe gets 403 or 404 without a rate limit | `auth_required`, `github_repo_not_accessible` | `GitHub could not verify access to this repository.` |
| 404 and repository probe gives any other uncertain result | `unreachable`, `github_repo_probe_failed` | `GitHub could not verify this repository while checking this object.` |
| 5xx | `unreachable`, `github_unreachable` | `GitHub is unavailable while refreshing this object.` |
| Other non-2xx | `unreachable`, `github_unexpected_response` | `GitHub returned an unexpected status while refreshing this object.` |
| 2xx with invalid JSON, a non-object or oversized body | `unreachable`, `github_invalid_response` | `GitHub returned an invalid object response.` |

When an object request returns 404, probe the repository URL with the same credential. A 2xx JSON object
confirms visibility and resolves a terminal archived object with `not_found`, `Not found`, icon `archive`,
tone `muted`, base display title and data `provider, owner, repo, number, notFound:true, probeVerified:true`.
Map rate-limit responses from the probe with the same rate-limit row. Use a 300-second default retry interval.
For rate limits prefer numeric `Retry-After`, then `X-RateLimit-Reset` minus current Unix seconds, clamped to
1–3600 seconds. Persist fixed status copy only.

For valid object bodies, `displayKey` and `iconKey` stay as in W2-11. Use
`owner/repo#number: title` when GitHub returns a nonempty title and the base display otherwise.
Set `remoteVersion` from `updated_at` and `etag` from the ETag header. String fields from the provider get
credential-pattern redaction, control-character removal, and a 512-character cap. Remove the resolved token's
literal value wherever it appears before applying the pattern redactor, including in the ETag. Allow only
non-negative safe integers and explicit typed values. Never persist the remote `body` or arbitrary payload keys.

| Kind and state (first match) | `statusKey`, `statusLabel`, `statusIconKey`, `statusCategory`, `statusTone`, `isTerminal` |
|---|---|
| PR merged (`merged:true` or nonempty `merged_at`) | `merged`, `Merged`, `git-merge`, `succeeded`, `success`, true |
| PR closed | `closed`, `Closed`, `x-circle`, `closed`, `muted`, true |
| PR draft | `draft`, `Draft`, `clock`, `waiting`, `warning`, false |
| PR open | `open`, `Open`, `git-pull-request`, `open`, `info`, false |
| PR unknown | `unknown`, `Unknown`, `git-pull-request`, `unknown`, `neutral`, false |
| Issue closed | `closed` or `closed_<state_reason>`, `Closed` or `Closed: <reason with spaces for underscores>`, `circle`, `closed`, `muted`, true |
| Issue open | `open`, `Open`, `circle-dot`, `open`, `info`, false |
| Issue unknown | `unknown`, `Unknown`, `circle-dot`, `unknown`, `neutral`, false |

The data object has `provider:"github", owner, repo, number, state` (GitHub `open` or `closed`, otherwise
`unknown`). For issues add `stateReason` from `state_reason` and `authorLogin` from `user.login` when present.
For PRs include `merged,draft,title,mergeable` (last two nullable) and optional `authorLogin,headRef,headSha,
baseRef,reviewDecision,additions,deletions,changedFiles` from `user.login,head.ref,head.sha,base.ref,review_decision,
additions,deletions,changed_files` respectively. Unknown or wrongly typed optional inputs produce no data key.

Check with `cargo check -j 8 -p paperclip-server`.

## Step 3 · POST refresh and activity

Register `POST /api/issues/{id}/external-objects/refresh` in `routes_external_objects::routes()` as
`refresh_external_objects(State<AppState>, Actor, Path<String>, Result<Json<Value>, JsonRejection>) -> Result<Response, ApiError>`.
Add the `post`
description entry in `crates/paperclip-server/src/lib.rs` for the same address. Load with W2-11's
`issue_for_external_objects` and reject unreadable issues as 404 before mutation denial or body validation.
Require writable company access using `actor.require_company` after the issue-read check. W2-11 uses
`can_access_company` at the read gate so a viewer sees the write denial only on a visible issue.

For an agent, revalidate the authenticated agent's issue trust with `resolve_actor_source_trust_state` and
`stamp()`. Deny a quarantined or unverified source with 403 `Agent cannot refresh external objects in this trust context`.
For an open agent mutation apply the following rules in order:

- An unassigned issue is allowed if its human assignee, if any, is the agent's responsible user.
  A mismatched human assignee gives 403 `Agent cannot mutate another person's issue`.
- A readable issue owned by a different agent gives 403 `Agent cannot mutate another agent's issue` outside
  `in_progress`; during `in_progress` give 409 `Issue checkout conflict` with
  `details.code = "issue_write_assignee_run_lock"`.
- The assigned agent can refresh an idle issue. During `in_progress` it must present a verified `Actor::Agent.run_id`
  (missing gives 401 `Agent run id required`). Use `Store::get_run` and current issue checkout: require same company,
  agent, issue, status `Running`, `checkout_run_id = run_id` and any `execution_run_id` equal to it. A mismatch
  gives 409 `Issue checkout conflict` with the same code. Successful authorization uses the existing checkout.
  Recheck ownership in the claim transaction and map `AgentAuthorityChanged` to the same 409.

| Caller | Answer after standard authentication |
|---|---|
| Nobody signed in | 401 `authentication required` |
| Agent of this company | 200 after read and mutation gates. A concealed issue gives 404 `Issue not found`. |
| Agent of another company | 404 `Issue not found` |
| Viewer | 403 `Viewer access is read-only` for a readable issue, otherwise 404 `Issue not found` |
| Member | 200 for a writable, readable issue |
| Administrator | 200 for a writable, readable issue. No bypass of another person's conversation scope. |
| Local board | 200 for a readable issue |

Accept the strict JSON object `{}` or `{"objectIds":[UUID strings]}` with at most 50 IDs before deduplication.
Normalize standard hyphenated UUIDs to lowercase. JSON syntax errors give 400 `Invalid JSON body`. Unknown
fields, explicit null, other bad input and missing body give 400 `Validation error`. An empty list selects nothing. Unknown IDs, unlinked IDs and
other-company IDs silently select nothing. Use `ApiError` and the `{"error":"..."}` envelope. For the 409 use
the status of `ApiError::conflict` and attach `{"details":{"code":"issue_write_assignee_run_lock"}}`.
Internal database or projection errors give 500 `internal server error`. The auth extractor can refuse
a restricted read-only board key with 403 `read-only board key`.

If enabled, reconcile current title, description, live comments and linked documents using W2-11's
`list_external_source_records`, `sync_external_object_source` and `detect_external_links`. Then list groups
for this issue and select linked object IDs in group order. Use at most 50 per call; explicit lists let the
caller select another group. Use `futures::StreamExt::buffered(4)` to keep result order and bound work per call. Use W2-11's
projection and always return `{"refreshed":[{"object":<object>,"refreshed":<boolean>,"reason":<string>}]}`.
Skip a vanished link. Disabled or empty selection returns `{"refreshed":[]}`.

| Outcome | `refreshed` | `reason` |
|---|---|---|
| Future due date | false | `backoff` |
| Existing lease | false | `refresh_in_progress` |
| Completion lost its lease | false | `refresh_superseded` |
| Applied no-resolver result | false | `no_resolver` |
| Applied provider snapshot | true | `resolved` |
| Applied provider failure | true | `auth_required`, `rate_limited` or `unreachable` as stored |

Use `Store::log_activity` with the authenticated actor (`user` and `board_user_id`, or `agent` and verified
agent/run IDs) to record `external_object.refresh_requested` once per permitted POST, including an empty or disabled
result, with entity `issue` and details `{"issueId":<issue UUID>,"objectIds":[<returned IDs>]}`.
In the completion transaction write `external_object.status_changed`, entity `external_object`, with
`providerKey,objectType,statusCategory,statusLabel,_previous` in details. `_previous` holds the two prior status
fields. Use the explicit column and redaction pattern of `Store::log_activity` on that transaction, with
`new_id()` and `fmt_time(now())`. Persisted due dates and claims still govern retries after
a request-audit write failure.

Check with `cargo check -j 8 -p paperclip-server`.

## Step 4 · Tests

Use in-memory fixtures, inject the provider transport in tests, and control timestamps for lease and backoff cases.
Assert no provider calls on failures before the claim.

| Test | Input | Expected |
|---|---|---|
| `external_refresh_board_and_checked_out_agent` | Existing link, board request and distinct checked-out agent request | 200 and one applied snapshot per due object; request and status activities scoped to issue company. |
| `external_refresh_scope_before_mutation` | Signed out, viewer, foreign agent/board, another person's private issue, wrong assignee/run and missing run | 401, 403, 404 or 409 per the rights and ownership rules. No network or audit. |
| `external_refresh_validation_and_subset` | Null, malformed UUID, extra key, 51 IDs, then repeated valid ID mixed with foreign/unlinked IDs | 400 for invalid bodies. One refresh for the valid linked object only. |
| `external_refresh_repairs_prior_sources` | Pre-W2-11 issue with a stored GitHub link and no mention | POST indexes the link and refreshes it. Next GET returns the snapshot. |
| `external_refresh_repeated_and_concurrent` | Hold one lease, then repeat before and after finishing, then supersede an expired lease | `refresh_in_progress`, then `backoff`. Old owner cannot overwrite the new snapshot. |
| `external_refresh_provider_failures_are_sanitized` | Mock 401, 429, redirect, timeout, oversized response and two types of 404 | Exact stored reason and code. Never follow redirect or return remote body/credentials. |
| `external_refresh_never_uses_another_company_credential` | Company token seeded in company A; company B resolves same repo | Company B uses anonymous transport. A global or app-level token is never sent. |
| `external_refresh_disabled_and_unresolved` | Disabled flag; then generic URL with no resolver | Empty with no HTTP while disabled. Generic object returns `no_resolver` with retry time and still no HTTP. |

Check with `cargo test -j 8 -p paperclip-server --lib routes_external_objects`, then formatting and clippy from the guide.

## Differences from the original

- The Rust route requires the existing checkout receipt for active agent work. It does not grant management/watchdog
  overrides or take over stale locks. Those behaviors need the corresponding authority and execution services.
- Resolve with an active company secret or anonymously. Deployment-wide credentials can cross company boundaries.
  Plugin resolver/RPC dispatch requires the plugin-runtime lane. Unsupported providers return the original no-resolver result.
- A bounded per-call selection and fixed error messages limit request duration and remote data in the cache.
  Rust's existing activity stream carries the audit records. This slice adds no separate external-object broadcast.
- Refresh synchronizes historical issue sources because the Rust feature had no index previously. Lease expiry handles
  dropped requests, and in-flight requests get the existing retry reason in place of a process-local promise join.

For the coordinator, TypeScript `server/src/routes/issues.ts:6096` and `:11607`,
`server/src/services/external-objects.ts:899` and `:1066`,
`server/src/services/github-external-object-provider.ts:475`,
`server/src/__tests__/external-object-routes.test.ts:283` and `server/src/__tests__/external-objects-service.test.ts`.
