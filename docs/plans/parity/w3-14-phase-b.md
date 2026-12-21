# W3-14 Phase B — Stored-content scrub phases + real counts

Addendum to `w3-14-stored-content-deletion.md` (Phase A landed earlier:
0078 table, store ops, routes, no-op worker ticker). Frozen from the
W3-14 Phase B research workflow (5 primaries + critic + synthesis).
No migration. TS: `services/tool-access/connections/content-deletion.ts`
(972 lines), `content-deletion-request.ts`, `content-cleaning.ts`,
`tool-invocation-liveness.ts`, `run-copies.ts`, `run-session-reset.ts`;
tests `tool-connection-content-deletion.test.ts` (957 lines).

## Frozen decisions

- **OD-1 appViews:** `tool_mcp_app_views` absent (W3-30 owns it) — phase
  returns done immediately, `counts.appViews` stays 0. Divergence D-A.
- **OD-2 copies legs:** documents leg implemented (0010 tables exist);
  training-examples/native-run-results/agent-task-sessions/agent-runtime
  legs skipped (absent tables) returning unchanged. Divergence D-B.
- **OD-3 settledRunSql finalizations leg:** omitted (no
  `native_run_finalizations` table) — settled = status in
  {succeeded,failed,cancelled,timed_out,interrupted} AND finished_at
  NOT NULL AND cost_accounting_pending=0. Divergence D-C.
- **OD-4 run-log stage:** heartbeat_runs has no log_store/log_ref columns
  and no object-store trait exists — stage is a no-op (CAS-clear leg
  skipped); saved-results asset leg inert (no
  runner_api_response_reservations). Divergence D-D.
- **OD-5 fail semantics:** adopt TS core (attempts+1, last_error =
  truncated 500 / fallback `content deletion failed`, NO not_before
  backoff) but keep house updated_at CAS (thread final expected from
  worker). Divergence D-E (CAS kept).
- **OD-6 op names:** synthesis proposals adopted:
  `scrub_invocations_batch`, `scrub_call_events_batch`,
  `scrub_audit_events_batch`, `clear_delivered_results_batch`,
  `discover_runs_batch`, `scrub_run_events_page`, `finish_run_scrub`,
  `count_open_work`. Plus fixes: save threads waiting+not_before;
  complete gains phase='done' AND waiting<>'true' guard (progress JSON
  reads via json_extract in SQL).
- **OD-7 waiting:** implement connection-scope waiting (requested never
  waits; others wait via open-work count with TS cadence
  60s/300s/24h/1h-long). Issue-scope jobs deferred (no table/routes).
- **OD-8 clocks:** clearedSummary stamp = job.requested_at (deletedAt);
  runs-phase stamps = now. Two clocks preserved (critic C10).

## Scrub contracts (mask unless DELETE stated; BATCH=200, EVENT=1000,
RUN=50, DELIVERY=50, step budget 10s)

clearedSummary(col) = col || {summary:'', contentDeletedAt:requested_at}
(NULL stays NULL; sizeBytes/sha256 siblings preserved).

1. **invocations** — mask `tool_invocations.arguments_summary/result_summary`
   (+progress=null, abandoned unsettled-not-live → status cancelled,
   error_code content_deleted, completed_at=now, error_message=null);
   mask `tool_action_requests.canonical_arguments_summary`, null
   preview_markdown + signed_arguments (settled only); scrub
   `issue_thread_interactions` payload/result paths. Keyset cursor
   (created_at,id) LIMIT 200. Eligible = (run null or settled) and not
   open-invocation; ineligible ⇒ itemsInProgress += skipped.
   toolCalls += cleared, approvals += cleared requests.
2. **events** — mask `tool_call_events` arguments/request/result summaries
   (=cleared), error_message=null (eligible only); counts.auditEvents += .
3. **auditEvents** — mask only `details.argumentsSummary` in
   `tool_access_audit_events.details` (json merge summary:'' +
   contentDeletedAt where absent); counts.auditEvents += (shared).
4. **appViews** — no-op done (OD-1).
5. **deliveredResults** — in-place mask `resultSummary=''` inside
   heartbeat_runs.context_snapshot + agent_wakeup_requests.payload nodes
   whose toolActionRequestId in scope ids; unsettled run/wake skips
   itemsInProgress += 1 each; no toolCalls/approvals increments.
6. **runs** — discover batches of 50 (runsWithStoredContent predicate);
   per run: events pages (batch 1000, mask message/payload for
   non-structural event types, rows retained), finish (result_json
   cleaner: drop top-level / blank nested RESULT_TEXT_KEYS, answer
   scrub with kept-paths + sha256 hashing + DELETED_TEXT, documents leg,
   session id nulling on the run row), log stage no-op (OD-4);
   counts.runs += 1 only when changed at log stage; unsettled runs
   runsInProgress += 1 and dropped this pass.
7. **done/waiting** — reset cursor fields on phase transition; at done,
   waitMs from open work (OD-7): waiting=true + notBefore=now+waitMs, or
   complete (CAS phase done + not waiting). Recheck on wake: open==0 ⇒
   full restart from invocations preserving cumulative counts with
   in-progress zeroed.

Inventory counts (`connection_stored_content_counts`, real predicates):
toolCalls = invocations in scope with any summary present and no
contentDeletedAt marker (live included); approvals = joined requests
with canonical marker absent OR preview present; appViews = 0 (OD-1);
runs/runsInProgress over runsWithStoredContent predicate (cutoff=now).

## Steps

- **S0** Store fixes: fail (drop not_before), save (+waiting/not_before),
  complete (+done/waiting guard), worker progress_with_phase reset-on-done.
  Check: existing store tests pass (fail expectation updated).
- **S1** Real `connection_stored_content_counts`. Check: seeded-counts
  test (toolCalls incl. live, approvals, runs incl. bridge run).
- **S2** invocations scrub op + worker phase. Check: mask-not-delete,
  hashes retained, requests/interactions scrubbed, counts.
- **S3** events + auditEvents scrub ops + worker phases (shared count).
  Check: rows retained masked; counts.auditEvents=2-style combined.
- **S4** deliveredResults op + phase. Check: snapshot/payload SECRET-free,
  ids retained, skip increments.
- **S5** runs: discovery + events pages + finish (+documents leg).
  Check: events retained-masked, result_json cleaned w/ markers kept,
  counts.runs only-on-change.
- **S6** Waiting loop (count_open_work + done/waiting + worker recheck).
  Check: requested completes w/ runsInProgress; system-reason job waits
  (pending + future not_before), completes after settle + rewind.
- **S7** Close-out: fmt/clippy -D warnings, regressions (content-deletion
  routes lane + store lane), CI lane, commit/push/CI.

## Divergences

D-A appViews deferred (W3-30) · D-B copies legs for absent tables skipped
· D-C finalizations leg omitted · D-D run-log/object-store stages inert
· D-E fail keeps updated_at CAS · D-F issue-scope jobs deferred ·
D-G SQLite JSON via json_extract/json_set approximations of PG JSONB
predicates (documented at each op).
