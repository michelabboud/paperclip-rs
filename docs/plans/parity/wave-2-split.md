# Wave 2 split: core work, 172 routes in 56 plans

Written 2026-12-15 against checkpoint 0.1.52, from section 2 of
[the route gap report](../../reports/2026-12-14-route-gap.md). Every route of that section is in exactly one plan below.
Addresses are the original's, under `/api`.

**Builder.** *Small* means `muse-ember-1.1` builds it from a plan a strong model writes. *Strong* means a strong model
builds it too, because it touches workspaces, secrets, sign-in or access rights, adapters, files or assets on disk,
backups, outside requests, or starting, stopping and steering agents. Reading rights counts: a plan that decides who
may see a record is strong unless it only reuses a rule that already exists in this port.

**Order.** First task summaries, search, inbox, chat views and work products that users see in the main workspace, then
attachments, queued comments, feedback, privacy and execution controls on tasks, then costs and accounting, then secrets,
environments and workspaces, and finally adapters, onboarding skills, observability, cases, decisions, instance controls
and project tools. A plan waits only for the plans in its "first" column.

| Plan | Title | Routes | Builder | First |
|---|---|---|---|---|
| [W2-01](w2-01-issue-summaries-and-count.md) | Task summaries and blocked count | 3 | strong | none |
| [W2-02](w2-02-company-search.md) | Company task search | 2 | strong | none |
| [W2-03](w2-03-inbox-mine.md) | Personal inbox snapshot | 2 | strong | none |
| [W2-04](w2-04-chats-and-receipts.md) | Chat threads, handoffs and decision receipts | 4 | small | none |
| [W2-05](w2-05-work-products.md) | Task work products and review documents | 6 | strong | none |
| W2-06 | Uploaded assets and company logos | 3 | strong | none |
| W2-07 | Task attachments | 4 | strong | none |
| [W2-08](w2-08-chat-bootstrap.md) | Task chat bootstrap | 2 | small | W2-05, W2-07 |
| W2-09 | Case attachments | 1 | strong | W2-06, W2-07 |
| W2-10 | Task file resources on disk | 4 | strong | none |
| [W2-11](w2-11-external-objects.md) | External objects linked to tasks | 3 | small | none |
| [W2-11b](w2-11b-external-objects-refresh.md) | Refresh one external object from GitHub | 1 | strong | W2-11 |
| [W2-12](w2-12-queued-comments.md) | Queued comments list and edits | 4 | small | none |
| W2-13 | Queued comment interrupt and live steer | 2 | strong | W2-12 |
| [W2-14](w2-14-instance-general-settings.md) | Instance general settings | 2 | small | none |
| W2-15 | Feedback votes and trace bundle capture | 2 | strong | W2-14 |
| [W2-16](w2-16-feedback-reads.md) | Feedback vote and trace reads | 3 | small | W2-15 |
| [W2-17](w2-17-task-privacy.md) | Task privacy and access grants | 4 | strong | none |
| W2-18 | Low-trust output promotion | 1 | strong | W2-05 |
| W2-19 | Resolving confirmations from comments | 1 | strong | none |
| W2-20 | Task watchdog | 3 | strong | none |
| W2-21 | Runner goal control | 2 | strong | wave 1 P17 |
| W2-22 | Task context compaction | 1 | strong | none |
| W2-23 | Task retries and monitor check-now | 3 | strong | none |
| W2-24 | Stalled review decisions | 1 | strong | none |
| W2-25 | Accepted plan decompositions | 2 | strong | W2-20 |
| [W2-26](w2-26-cost-reports.md) | Cost breakdowns by user, subtree, finance events and data quality | 4 | small | none |
| [W2-27](w2-27-billing-invoices.md) | Billing invoices and reconciliation | 3 | strong | none |
| [W2-28](w2-28-accounting-health.md) | Accounting health, inspect and repair | 3 | small | none |
| W2-29 | Cost event adjustments | 2 | strong | W2-27, W2-28 |
| W2-30 | Accounting retry and budget settlement | 2 | strong | W2-28 |
| W2-31 | Provider billing import | 1 | strong | none |
| W2-32 | AI subscriptions and account linking | 4 | strong | none |
| W2-33 | Provider quota windows | 1 | strong | none |
| W2-34 | Secrets and provider configs at the original addresses | 9 | strong | none |
| [W2-35](w2-35-environment-leases.md) | Environment leases and delete blast radius | 3 | small | none |
| W2-36 | Environment secret references | 1 | strong | none |
| W2-37 | Environment capabilities and probing | 3 | strong | none |
| W2-38 | Environment custom image templates | 4 | strong | none |
| W2-39 | Custom image setup sessions | 5 | strong | W2-38 |
| W2-40 | Execution workspaces and runtime controls | 9 | strong | wave 1 P18 |
| W2-41 | Task workspaces and repository overrides | 3 | strong | W2-40 |
| W2-42 | Task recovery actions | 9 | strong | W2-40 |
| W2-43 | Dynamic adapters and UI parsers | 8 | strong | none |
| W2-44 | Invite onboarding logo, skills and test resolution | 4 | strong | W2-06 |
| W2-45 | Public skill index and skill files | 3 | strong | none |
| W2-46 | Agent observability configuration and OTLP test | 5 | strong | none |
| W2-47 | Case handoffs | 4 | strong | none |
| W2-48 | Agent commentary | 3 | strong | none |
| W2-49 | Decision archive proposals | 1 | strong | none |
| [W2-50](w2-50-instance-lifecycle.md) | Instance lifecycle and unarchive primary | 2 | strong | none |
| W2-51 | Instance task drain | 4 | strong | none |
| [W2-52](w2-52-instance-server-metrics.md) | Instance server metrics | 1 | small | none |
| W2-53 | Instance database backups | 1 | strong | none |
| [W2-54](w2-54-llms-docs.md) | Agent configuration and icon reference texts | 3 | small | none |
| W2-55 | MCP project tools | 1 | strong | none |

Total 172. Small: 11 plans, 32 routes. Strong: 45 plans, 140 routes. The written plans moved W2-01, W2-02, W2-03, W2-05, W2-27 and W2-50 to strong, and split the GitHub refresh off W2-11 into W2-11b.

## Data this port does not record yet

Several Wave 2 groups already have partial substrates or routes under another address in this port, while others need new
tables before their reads can return anything beyond empty shapes:

- **Secrets and provider configs** (`W2-34`, 9 routes in `routes/secrets.ts`): all nine operations already exist in
  `crates/paperclip-server/src/routes_secrets.rs` under `/api/companies/{cid}/secrets/...` and
  `/api/companies/{cid}/secret-provider-configs/...`. The original addresses omit `/companies/:companyId` and resolve the
  company from the target row id.
- **Cost reads under other addresses** (`W2-26`): `GET /api/companies/{cid}/finance-events` already exists in
  `routes_issues.rs` (alias needed at `/costs/finance-events`), and `GET /api/companies/{cid}/issues/{issueId}/cost-summary`
  exists only as a company-prefixed, UUID-only, board-only route that returns `422` when `excludeRoot=true|1`.
- **Environment blast radius and leases** (`W2-35`): `GET /api/environments/{id}/blast-radius` already exists in
  `routes_environments.rs`, with lease reasons deferred until `environment_leases` is added.
- **Attachments, assets and file storage** (`W2-06`, `W2-07`, `W2-09`): no `assets`, `issue_attachments`,
  `case_attachments` tables or disk object storage service exist yet; `routes_cases.rs` and `routes_portability.rs`
  currently stub attachment lists as empty or deferred.
- **Work products, external objects, queued comments, feedback, privacy grants, watchdogs, recovery actions and plan decompositions**
  (`W2-05`, `W2-11`, `W2-12`, `W2-15`, `W2-17`, `W2-20`, `W2-25`, `W2-42`): none of these tables exist yet; `W2-08`
  (`chat-bootstrap`) needs `W2-05` and `W2-07` for work products and attachments.
- **Accounting ledger extensions and AI subscriptions** (`W2-27`, `W2-28`, `W2-29`, `W2-31`, `W2-32`): `billing_invoices`,
  `billing_invoice_lines`, `cost_adjustments`, `budget_reservations`, `accounting_runtime_baselines`,
  `provider_billing_snapshots`, `ai_subscriptions` tables, and `heartbeat_runs` retry columns do not exist yet.
- **Confirmations from comments** (`W2-19`): `POST /issues/:id/interactions/:interactionId/resolve-from-comment` is
  explicitly deferred `404` in `crates/paperclip-server/src/lib.rs` (tested in `routes_phase18_substrate.rs`).
- **Execution workspaces** (`W2-40`): `0015_execution_workspaces.sql` and `routes_mcp5.rs` cover only read-only workspace
  listing; runtime commands/services, branch reconciliation, login handoff and workspace operations wait on Wave 1 P18 and
  `W2-40`.

## The plans

Files: every plan adds `crates/paperclip-server/src/routes_<name>.rs` and registers it in
`crates/paperclip-server/src/lib.rs`; a plan with a table adds one migration, its entry in
`crates/paperclip-db/src/lib.rs` and the line in `crates/paperclip-db/tests/phase13_store.rs`. Only other files are
named below.

**W2-01 Task summaries and blocked count.** `GET /issues`, `GET /companies/:companyId/issues/count`,
`GET /companies/:companyId/issues/summaries`. No table. The unprefixed list route returns the static 400 helper error when
`companyId` is omitted; the count and summary routes reuse `readable_tree_issues` and `trust_preset` low-trust boundary
filters (with optional board-only navigation state and blocker attention).

**W2-02 Company task search.** `GET /companies/:companyId/search`, `GET /companies/:companyId/search/extract`. No table.
Reuses `require_company`, `readable_tree_issues`, `readable_project_ids`, and an in-memory per-peer rate limiter
(copying the rate-limiter pattern in `routes_access.rs`), enforcing board-only `assigneeUserId=me`.

**W2-03 Personal inbox snapshot.** `GET /companies/:companyId/inbox/mine`,
`GET /companies/by-prefix/:companyPrefix/inbox/mine`. No table; reads `issues`, `issue_inbox_archives` (0040), and
`heartbeat_runs` using `readable_tree_issues` and existing run-privacy redaction. The prefix lookup rejects query params
and answers 404 for unknown or inaccessible companies to prevent prefix enumeration.

**W2-04 Chat threads, handoffs and decision receipts.** `GET /companies/:companyId/chats`,
`GET /issues/:id/chat-handoffs`, `GET /issues/:id/decision-receipts`, `GET /issues/:id/pending-questions`. No table;
reads `issues` conversation columns (0044), `issue_read_states` (0040), `decisions` (0024), and
`issue_thread_interactions` (0011), enforcing board conversation ownership (`conversation_user_id == board_user_id`).

**W2-05 Task work products and review documents.** `GET /companies/:companyId/issues/pull-request-work-products`,
`GET /issues/:id/work-products`, `POST /issues/:id/work-products`, `PATCH /work-products/:id`,
`DELETE /work-products/:id`, `POST /issues/:id/work-products/:workProductId/review-document`. Table
`issue_work_products`. Reuses existing issue read visibility (`readable_tree_issues`), issue mutation checks, deliverable
run-context guards, low-trust stamping, and review document materialization in `routes_mcp4.rs`.

**W2-06 Uploaded assets and company logos.** `GET /assets/:assetId/content`, `POST /companies/:companyId/assets/images`,
`POST /companies/:companyId/logo`. Table `assets` and `companies.logo_asset_id`. Strong: stores and serves uploaded
bytes on disk, enforces image/SVG sanitization, `X-Content-Type-Options: nosniff`, `Content-Disposition`, and company
branding permissions.

**W2-07 Task attachments.** `GET /issues/:id/attachments`, `POST /companies/:companyId/issues/:issueId/attachments`,
`GET /attachments/:attachmentId/content`, `DELETE /attachments/:attachmentId`. Table `issue_attachments`. Strong:
multipart disk storage, size caps, deliverable run-context gate, conversation-owner check, orphan cleanup on 4xx,
HTTP `Range` validation, and SVG sandbox CSP + `nosniff` headers.

**W2-08 Task chat bootstrap.** `GET /companies/:companyId/issues/chat-bootstrap`, `GET /issues/:ref/chat-bootstrap`. No
table. Batch (up to 10 refs) and single-ref chat bootstrap projections aggregating issue core, documents, work products
(`W2-05`), recent comments, activity, runs, interactions, attachments (`W2-07`), and live presence; rejects task bridge
keys.

**W2-09 Case attachments.** `POST /cases/:id/attachments`. Table `case_attachments`. Touches `routes_cases.rs` and
`routes_assets.rs` / `W2-07` disk storage. Strong: disk file upload gated by `enableCases` and case `sourceTrust` rules.

**W2-10 Task file resources on disk.** `POST /issues/:issueId/file-resources/availability`,
`GET /issues/:issueId/file-resources/list`, `GET /issues/:issueId/file-resources/resolve`,
`GET /issues/:issueId/file-resources/content`. No table. Strong: inspects and streams workspace files on disk with path
confinement, symlink/traversal rejection, size caps, and safe content headers.

**W2-11 External objects linked to tasks.** `GET /issues/:id/external-objects`, `GET /issues/:id/external-object-summary`,
`POST /companies/:companyId/issues/external-object-summaries`. Table `external_objects`. Reuses `readable_tree_issues`
and `assertAgentIssueMutationAllowed` semantics. No network calls.

**W2-11b Refresh one external object from GitHub.** `POST /issues/:id/external-objects/refresh`. No new table (uses
`W2-11`). Strong: calls GitHub with a company-scoped credential, or anonymously when the company has none.

**W2-12 Queued comments list and edits.** `GET /issues/:id/queued-comments`,
`PATCH /issues/:id/queued-comments/:commentId`, `PUT /issues/:id/queued-comments/order`,
`DELETE /issues/:id/queued-comments/:commentId`. Table `queued_comments`. Reuses existing run-secret redaction on reads,
enforces `queueId` and revision optimistic concurrency on board edits/reorders, and checks agent issue-read visibility
before returning 403 on delete.

**W2-13 Queued comment interrupt and live steer.** `POST /issues/:id/queued-comments/interrupt`,
`POST /issues/:id/queued-comments/:commentId/steer`. No table (uses `W2-12`). Touches `services/heartbeat.rs`. Strong:
cancels active agent runs, dispatches successor wakeups, and steers live runner sessions while enforcing conversation
ownership.

**W2-14 Instance general settings.** `GET /instance/settings/general`, `PATCH /instance/settings/general`. Migration adds
`general_json` on `instance_settings`. Reuses `require_read_access` and `require_instance_admin` from
`routes_environments.rs`.

**W2-15 Feedback votes and trace bundle capture.** `POST /issues/:id/feedback-votes`, `GET /feedback-traces/:traceId/bundle`.
Tables `feedback_votes` and `feedback_exports`. Strong: reads agent instructions and run logs from disk, scrubs secrets
before persisting or exporting trace bundles, and updates company and instance consent (`W2-14`).

**W2-16 Feedback vote and trace reads.** `GET /issues/:id/feedback-votes`, `GET /issues/:id/feedback-traces`,
`GET /feedback-traces/:traceId`. No table; reads `W2-15` tables with board-only company access.

**W2-17 Task privacy and access grants.** `GET /issues/:id/access-grants`, `GET /issues/:id/privacy-constraints`,
`POST /issues/:id/access-grants`, `POST /issues/:id/access-grants/:grantId/revoke`. Table `issue_access_grants` plus
privacy ancestry columns on `issues`. Strong: implements `resolveManagedIssueForPrivacy`, recursive grant inheritance,
non-leaking constraint hints, and subject membership validation.

**W2-18 Low-trust output promotion.** `POST /issues/:id/low-trust/promotions`. No table (uses `W2-05`
`issue_work_products` and existing `source_trust` columns). Touches `services/trust_preset.rs`. Strong: blocks low-trust
actors from self-promoting (403), blocks status-only runs, and atomically verifies quarantined state.

**W2-19 Resolving confirmations from comments.** `POST /issues/:id/interactions/:interactionId/resolve-from-comment`. No
table (uses 0011 and 0044). Touches `routes_mcp4.rs`. Strong: sensitive consent-relay boundary restricted to the active
responding assignee run, refusing governed actions, quarantined/stale comments, and generation mismatches.

**W2-20 Task watchdog.** `GET /issues/:id/watchdog`, `PUT /issues/:id/watchdog`, `DELETE /issues/:id/watchdog`. Table
`issue_watchdogs`. Strong: enforces `rejectTaskWatchdogConfigMutation` (least-privilege block on watchdog self-edits),
denies low-trust control-plane writes, and wakes the watchdog evaluator.

**W2-21 Runner goal control.** `GET /issues/:id/runner-goal`, `POST /issues/:id/runner-goal/actions`. Table
`agent_session_goal_actions` (builds on Wave 1 P17 task sessions). Strong: dispatches live runner session goal actions
(set/pause/resume/clear) with agent self-only and issue-write influence checks.

**W2-22 Task context compaction.** `POST /issues/:id/context/compact`. No table. Touches `services/heartbeat.rs` and
`routes_issues.rs`. Strong: starts an agent context-compaction run, requiring board user, `issue:mutate`, and
conversation ownership on chat issues.

**W2-23 Task retries and monitor check-now.** `POST /issues/:id/retry`, `POST /issues/:id/scheduled-retry/retry-now`,
`POST /issues/:id/monitor/check-now`. No table (or adds monitor columns on `issues`). Touches `services/heartbeat.rs`.
Strong: starts/resumes agent runs and enforces `tasks:retry` delegation grants, scoped-key prohibition, run ownership,
daily per-task caps, and monitor management permissions.

**W2-24 Stalled review decisions.** `POST /issues/:id/stalled-review-decision`. No table. Touches
`services/heartbeat.rs`. Strong: non-viewer member resolves a stalled `in_review` task and wakes the assigned agent when
changes are requested.

**W2-25 Accepted plan decompositions.** `GET /issues/:id/accepted-plan-decompositions`,
`POST /issues/:id/accepted-plan-decompositions`. Table `accepted_plan_decompositions`. Strong: bulk-creates child
subtasks, checks `tasks:assign`, monitor and host-workspace-command rules, optionally links watchdog blockers (`W2-20`),
and wakes assigned agents.

**W2-26 Cost breakdowns by user, subtree, finance events and data quality.** `GET /companies/:companyId/costs/by-user`,
`GET /companies/:companyId/costs/data-quality`, `GET /companies/:companyId/costs/finance-events`,
`GET /issues/:id/cost-summary`. No table; reads `cost_events`, `heartbeat_runs`, `company_memberships`, `finance_events`
(0021), and `issues`. Also updates `routes_issues.rs` so `/costs/finance-events` aliases `/finance-events` and
`/issues/:id/cost-summary` supports identifier refs and `excludeRoot` subtree aggregation.

**W2-27 Billing invoices and reconciliation.** `GET /companies/:companyId/accounting/invoices`,
`POST /companies/:companyId/accounting/invoices`, `GET /companies/:companyId/accounting/invoices/:invoiceId`. Tables
`billing_invoices` and `billing_invoice_lines` (1 migration). Board-only idempotent invoice import writing `finance_events`
(0021) and reconciliation reads against `cost_events`.

**W2-28 Accounting health, inspect and repair.** `GET /companies/:companyId/accounting/health`,
`GET /companies/:companyId/accounting/inspect`, `POST /companies/:companyId/accounting/repair`. One migration adding
`accounting_runtime_baselines`, `budget_reservations`, and missing accounting columns on `heartbeat_runs`,
`budget_policies`, and `cost_events`. Board-only SQL health/integrity checks and fingerprint-guarded repair logging.

**W2-29 Cost event adjustments.** `GET /companies/:companyId/accounting/events/:eventId/adjustments`,
`POST /companies/:companyId/accounting/events/:eventId/adjustments`. Table `cost_adjustments`. Strong: transactional
ledger correction updating `cost_events`, checking invoice line reconciliation (`W2-27`), settling `budget_reservations`
(`W2-28`), and invoking budget cancellation hooks.

**W2-30 Accounting retry and budget settlement.** `POST /companies/:companyId/accounting/retry`,
`POST /companies/:companyId/costs/retry-accounting`. No table (uses `W2-28` columns). Touches `services/heartbeat.rs`.
Strong: settles run cost receipts, cancels active runs exceeding budget policies, and checks viewer-role exclusions.

**W2-31 Provider billing import.** `POST /companies/:companyId/accounting/provider-costs/import`. Table
`provider_billing_snapshots`. Strong: requires company owner/admin role, decrypts stored provider admin secrets via
`services/secrets.rs`, and calls external OpenAI/Anthropic billing APIs.

**W2-32 AI subscriptions and account linking.** `GET /companies/:companyId/costs/subscriptions`,
`PATCH /companies/:companyId/costs/subscriptions/:subscriptionId`, `POST /companies/:companyId/costs/subscriptions/refresh`,
`POST /companies/:companyId/costs/subscriptions/:subscriptionId/link`. Migration for `ai_subscriptions`,
`ai_subscription_prices`, `ai_subscription_connections`, and `cost_events.subscription_id`. Strong: enforces
`connection_grants` audience visibility and `canManageAiConnections` rights, decrypts subscription secrets, and runs
external provider identity probes.

**W2-33 Provider quota windows.** `GET /companies/:companyId/costs/quota-windows`. No table (uses 0057
`connection_grants` and `services/secrets.rs`). Strong: decrypts user-scoped provider credentials, refreshes expired OAuth
tokens, and calls external OpenAI/Anthropic quota APIs.

**W2-34 Secrets and provider configs at the original addresses.** `GET /secret-provider-configs/:id`,
`PATCH /secret-provider-configs/:id`, `DELETE /secret-provider-configs/:id`, `POST /secret-provider-configs/:id/default`,
`POST /secret-provider-configs/:id/health`, `PATCH /secrets/:id`, `DELETE /secrets/:id`, `GET /secrets/:id/usage`,
`POST /secrets/:id/rotate`. No table. Touches `crates/paperclip-server/src/routes_secrets.rs`, where all nine already
exist under `/api/companies/{cid}/...`. Strong: resolves company from row id while preserving 404 cross-tenant isolation,
owner-only user-secret gates, and secret rotation/provider health logic.

**W2-35 Environment leases and delete blast radius.** `GET /environments/:id/delete-blast-radius`,
`GET /environments/:id/leases`, `GET /environment-leases/:leaseId`. Table `environment_leases`. Touches
`routes_environments.rs` to alias `/blast-radius` at `/delete-blast-radius` and include active lease reasons under the
existing board organization-access gate.

**W2-36 Environment secret references.** `GET /environments/:id/secret-refs`. No table. Touches `routes_environments.rs`
and `routes_secrets.rs`. Strong: inspects environment configs/envVars for secret references without leaking secret values.

**W2-37 Environment capabilities and probing.** `GET /companies/:companyId/environments/capabilities`,
`POST /environments/:id/probe`, `POST /companies/:companyId/environments/probe-config`. No table. Touches
`routes_environments.rs` and `plugin_host.rs`. Strong: queries live plugin worker environment drivers, probes
local/sandbox environments, and writes server-only probe metadata.

**W2-38 Environment custom image templates.** `GET /environments/:environmentId/custom-image-template`,
`POST /environments/:environmentId/custom-image-template/rollback`,
`POST /environments/:environmentId/custom-image-template/relink`,
`DELETE /environments/:environmentId/custom-image-template`. Table `environment_custom_image_templates`. Strong: manages
sandbox custom-image templates and provider teardown RPCs via plugin workers.

**W2-39 Custom image setup sessions.** `POST /environments/:environmentId/custom-image-setup-sessions`,
`GET /environment-custom-image-setup-sessions/:sessionId`,
`POST /environment-custom-image-setup-sessions/:sessionId/terminal-session-token`,
`POST /environment-custom-image-setup-sessions/:sessionId/finish`,
`POST /environment-custom-image-setup-sessions/:sessionId/cancel`. Table `environment_custom_image_setup_sessions`.
Strong: creates interactive sandbox setup sessions, mints terminal session tokens, and finalizes templates (`W2-38`).

**W2-40 Execution workspaces and runtime controls.** `GET /companies/:companyId/execution-workspaces`,
`GET /companies/:companyId/workspace-overview`, `GET /execution-workspaces/:id/close-readiness`,
`GET /execution-workspaces/:id/workspace-operations`, `PATCH /execution-workspaces/:id`,
`POST /execution-workspaces/:id/login-handoff`, `POST /execution-workspaces/:id/reconcile-branch`,
`POST /execution-workspaces/:id/runtime-commands/:action`, `POST /execution-workspaces/:id/runtime-services/:action`. Uses
`execution_workspaces` / `workspace_runtime_services` (0015) and Wave 1 P18 `workspace_operations`. Strong: workspaces on
disk, git branch reconciliation, runtime command execution, and service lifecycle.

**W2-41 Task workspaces and repository overrides.** `GET /issues/:id/workspace`, `PUT /issues/:id/workspace`,
`POST /issues/:id/workspace/repositories`. Table `issue_workspace_repositories` (or workspace override columns). Strong:
workspace assignment, git repository overrides, and disk path checks building on `W2-40`.

**W2-42 Task recovery actions.** `GET /issues/:id/recovery-actions`,
`POST /issues/:id/recovery-actions/confirm-controller-stopped`, `POST /issues/:id/recovery-actions/confirm-owner-gone`,
`POST /issues/:id/recovery-actions/confirm-run-stopped`, `POST /issues/:id/recovery-actions/reconstruct-workspace`,
`POST /issues/:id/recovery-actions/recover-workspace`, `POST /issues/:id/recovery-actions/resolve`,
`POST /issues/:id/recovery-actions/resume-workspace-finalization`,
`POST /issues/:id/recovery-actions/retry-workspace-export`. Table `issue_recovery_actions`. Strong: enforces
`runtime:confirm_owner_stop` and `runtime:manage` permissions, reconstructs/recovers workspace files on disk (`W2-40`),
promotes deferred work intents, and resumes parked retries.

**W2-43 Dynamic adapters and UI parsers.** `GET /adapters/:type`, `PATCH /adapters/:type`, `PATCH /adapters/:type/override`,
`DELETE /adapters/:type`, `POST /adapters/install`, `POST /adapters/:type/reload`, `POST /adapters/:type/reinstall`,
`GET /adapters/:type/ui-parser.js`. Table `external_adapters`. Touches `routes_adapters.rs`. Strong: installs, reloads,
overrides, and removes adapter packages on disk and serves adapter UI parser scripts under instance-admin control.

**W2-44 Invite onboarding logo, skills and test resolution.** `GET /invites/:token/logo`,
`GET /invites/:token/skills/index`, `GET /invites/:token/skills/:skillName`, `GET /invites/:token/test-resolution`. No
table. Touches `routes_access.rs`. Strong: unauthenticated token-gated endpoints (rate-limited, exempt from `require_auth`
in `lib.rs`); serves company logo assets (`W2-06`), onboarding skills from disk, and connection test diagnostics without
leaking host details.

**W2-45 Public skill index and skill files.** `GET /skills/available`, `GET /skills/index`, `GET /skills/:skillName`. No
table. Touches `routes_skills.rs` / `routes_catalog.rs`. Strong: reads bundled skill files from disk with path-traversal
isolation and skill access controls.

**W2-46 Agent observability configuration and OTLP test.** `GET /companies/:companyId/observability`,
`GET /companies/:companyId/observability/status`, `PUT /companies/:companyId/observability`,
`DELETE /companies/:companyId/observability`, `POST /companies/:companyId/observability/test`. Table
`company_observability_configs`. Strong: stores encrypted/redacted exporter auth headers and sends outbound OTLP test
requests (SSRF and secret-exposure guards).

**W2-47 Case handoffs.** `GET /cases/:caseId/handoffs`, `POST /companies/:companyId/case-handoffs`,
`POST /cases/:caseId/handoffs/:handoffId/retry`, `POST /cases/:caseId/handoffs/:handoffId/cancel`. Table `case_handoffs`.
Touches `routes_cases.rs`. Strong: gated by `enableCases`, case trust rules, authorization checks, and agent wakeups on
handoff dispatch/retry.

**W2-48 Agent commentary.** `GET /companies/:companyId/agent-commentary`, `GET /companies/:companyId/agent-commentary/:id`,
`POST /companies/:companyId/agent-commentary`. Table `agent_commentary`. Touches `routes_access.rs`
(`commentary:view`). Strong: enforces `commentary:view` rights, agent run attribution, and linked task visibility.

**W2-49 Decision archive proposals.** `POST /companies/:companyId/decision-archive-proposals`. No table. Touches
`routes_decisions.rs`. Strong: evaluates and proposes archival of open/stale decisions under `routes_decisions.rs`
provenance and board/agent rights.

**W2-50 Instance lifecycle and unarchive primary.** `GET /instance/lifecycle`,
`POST /instance/lifecycle/unarchive-primary`. No table; reads/updates `companies` archival status. Reuses
`require_instance_admin` from `auth.rs` and `archive_company` conventions in `routes_core.rs`.

**W2-51 Instance task drain.** `GET /instance/task-drain`, `POST /instance/task-drain/status`, `POST /instance/task-drain`,
`DELETE /instance/task-drain`. Table `instance_task_drain` (or columns on `instance_settings`). Touches
`services/heartbeat.rs`. Strong: pauses/drains active agent task execution instance-wide under `require_instance_admin`.

**W2-52 Instance server metrics.** `GET /instance/server-metrics`. No table. Reuses `actor.require_instance_admin()` and
reads process memory, uptime, and SQLite pool/table statistics.

**W2-53 Instance database backups.** `POST /instance/database-backups`. No table. Strong: requires
`require_instance_admin`, runs a consistent SQLite backup snapshot to controlled disk storage, and prevents path
traversal or secret leakage.

**W2-54 Agent configuration and icon reference texts.** `GET /llms/agent-configuration.txt`,
`GET /llms/agent-configuration/:adapterType.txt`, `GET /llms/agent-icons.txt`. No table. Returns plain-text (`text/plain;
charset=utf-8`) reference documents derived from the concrete adapter catalog in `routes_adapters.rs`.

**W2-55 MCP project tools.** `POST /mcp/project-tools`. No table. Touches `routes_mcp3.rs`/`routes_mcp4.rs`/
`routes_tool_connections.rs`. Strong: MCP JSON-RPC dispatch endpoint authenticating agent/run tokens and enforcing project
tool permissions.
