# Wave 5 split: channels and outside services, 134 routes in 22 plans

Written 2026-12-15 against checkpoint 0.1.52, from section 5 of
[the route gap report](../../reports/2026-12-14-route-gap.md). Every route of that section is in exactly one plan below.
Addresses are the original's, under `/api`.

**Builder.** *Strong* means a strong model builds the plan, per
[the parity program](../2026-12-14-parity-program.md): every Wave 5 plan touches channels, outside provider requests,
credentials, OAuth sign-ins, webhook signatures, or starting and routing agent work.

**Order.** Headless identity and channels come before queues, schemas, and event streams; the chat-actions ledger comes
before Slack/GitHub/email/voice extensions so existing `routes_chat.rs` foundations are completed without table
collisions. A plan waits only for the plans in its "first" column.

| Plan | Title | Routes | Builder | First |
|---|---|---|---|---|
| W5-01 | Headless company and agent identity | 4 | strong | none |
| W5-02 | Headless channels and membership | 8 | strong | W5-01 |
| W5-03 | Board events and scheduled posts | 5 | strong | W5-02 |
| W5-04 | Structured schemas, KV labels and batch tasks | 5 | strong | W5-03 |
| W5-05 | Headless task queue, workflows and dependencies | 11 | strong | W5-04 |
| W5-06 | Headless thread questions and approvals | 4 | strong | W5-05 |
| W5-07 | Chat actions, activity and delivery replay | 4 | strong | none |
| W5-08 | Chat endpoint live probes | 2 | strong | W5-07 |
| W5-09 | Slack app registration and OAuth install | 5 | strong | W5-07 |
| W5-10 | Slack managed OAuth and manager grants | 5 | strong | W5-09, Wave 3 tool-access |
| W5-11 | Slack search OAuth and task connector tools | 7 | strong | W5-09, Wave 3 tool-access |
| W5-12 | GitHub App registration and identity wizard | 11 | strong | W5-07, GitHub sign-in plan |
| W5-13 | GitHub Chat configuration and repository access | 6 | strong | W5-12 |
| W5-14 | GitHub Chat PR reviews | 2 | strong | W5-13 |
| W5-15 | Email connections and inbox setup | 9 | strong | W5-07 |
| W5-16 | Email send, threads and AgentMail webhook | 5 | strong | W5-15 |
| W5-17 | Voice sessions, callbacks and Speko tool webhook | 9 | strong | W5-07 |
| W5-18 | Voice inbound phone lines and call lifecycle | 6 | strong | W5-17 |
| W5-19 | Browser Use Cloud viewer, control and settings | 9 | strong | none |
| W5-20 | AI connections, defaults and provider probes | 6 | strong | run identity step 1 |
| W5-21 | AI subscription local login and session lookup | 7 | strong | W5-20, Wave 1 P22/P23 |
| W5-22 | AI connection pools | 4 | strong | W5-20 |

Total 134. Small: 0 plans, 0 routes. Strong: 22 plans, 134 routes.

## Data this port does not record yet

Existing foundations in this port: `chat_endpoints`, `chat_conversations`, `chat_deliveries`, and `chat_message_links`
exist (`0034`); `chat_publications` exists (`0046`); `chat_endpoint_resources`, `chat_external_principals`, and
`chat_identity_links` exist (`0047`); `chat_endpoints.test_started_at` exists (`0049`); `tool_applications`,
`tool_connections`, `connection_grants`, and `connection_grant_members` exist (`0052`, `0054`, `0057`); `issues`
already carries `scope` and `claim_epoch`..`claim_attempt_count`, and `issue_relations` and
`issue_thread_interactions` exist (`0001`, `0011`).

These routes need additional tables, columns, or upstream prerequisites before they can work end to end:

- **Headless company policy and channels** (W5-01, W5-02): `companies.agent_identity_policy` does not exist; `channels`
  and `channel_access_members` do not exist; `issues.channel_id` does not exist.
- **Board events and schedules** (W5-03): `board_events` and `scheduled_board_posts` do not exist, and no background
  dispatcher fires due scheduled posts.
- **Schemas, KV labels and batch idempotency** (W5-04): `company_schemas` and `issue_batch_idempotency_keys` do not
  exist; `issues` lacks `kv_labels`, `schema_blocks`, and `result_schema_ref`, and `issue_comments` lacks `kv_labels`,
  `schema_blocks`, `no_sync`, and `actor_profile` (`0044`).
- **Headless claim holder profile** (W5-05): `issues` has `claim_*` columns from `0001`, but lacks
  `claim_holder_profile`.
- **Chat actions, leases, and `tool_connections` link** (W5-07..W5-18): `chat_actions` and `chat_endpoint_leases` do not
  exist (`routes_chat.rs` leaves `POST /chat-endpoints/{id}/test` and `GET /chat-endpoints/{id}/activity` absent-feasible
  deferred loud, `request-access` 403 loud, and `test-status` deliveries-only). Also `chat_endpoints.connection_id` in
  `0034` is an unlinked generated UUID with no `tool_connections` row; Slack search, GitHub identity, email, and voice
  expect `chat_endpoints.connection_id` to join `tool_connections(company_id, id)`.
- **Slack OAuth states and registrations** (W5-09, W5-10, W5-11): `chat_slack_registrations` and
  `chat_slack_manager_grants` do not exist; `tool_oauth_states` belongs to Wave 3 `tool-access`.
- **GitHub Chat tables and personal grants** (W5-12, W5-13, W5-14): `chat_github_registrations`,
  `chat_github_configurations`, and `chat_github_reviews` do not exist; `personal-connections` and `github/identity`
  read personal GitHub `connection_grants` provisioned by the approved [GitHub sign-in plan](../2026-12-13-github-sign-in-plan.md).
- **Email tables** (W5-15, W5-16): `email_endpoints`, `email_messages`, and `email_sends` do not exist.
- **Voice tables** (W5-17, W5-18): `chat_voice_sessions`, `chat_voice_callbacks`, `chat_voice_reports`,
  `chat_voice_tool_calls`, `chat_voice_replies`, `chat_voice_phone_lines`, and `chat_voice_inbound_calls` do not exist.
- **Browser Use tables** (W5-19): `browser_use_settings`, `browser_use_sessions`, `browser_use_runs`, and
  `browser_use_browsers` do not exist.
- **AI connection defaults, login sessions and pools** (W5-20, W5-21, W5-22): `ai_connection_defaults` (and
  `ai_provider_defaults`), `ai_connection_pools`, `ai_connection_router_cursors`, and `ai_connection_task_pins` do not
  exist; `adapter_auth_sessions` belongs to Wave 1 P22/P23.

## The plans

Files: every plan adds `crates/paperclip-server/src/routes_<name>.rs` (or extends `routes_chat.rs` where noted) and
registers it in `crates/paperclip-server/src/lib.rs`; a plan with new schema adds one migration, its entry in
`crates/paperclip-db/src/lib.rs`, and the line in `crates/paperclip-db/tests/phase13_store.rs`. Only other shared files
are named below.

**W5-01 Headless company and agent identity.** `GET /companies/resolve-default`, `GET /whoami`,
`POST /companies/:companyId/agents/connect`, `PATCH /companies/:companyId/agent-identity-policy`. Adds
`agent_identity_policy` on `companies` (and `responsible_user_id` / scope support on `agent_api_keys` if absent). Strong:
mints `pcp_...` agent keys, blocks profile-locked or channel-scoped board keys, enforces owner/admin membership on policy
updates, and resolves default workspace company in `local_trusted` mode.

**W5-02 Headless channels and membership.** `GET`, `POST`, `PATCH /companies/:companyId/channels`, `GET`, `POST`,
`DELETE /companies/:companyId/channels/members`, `POST /companies/:companyId/channels/posts`,
`GET /companies/:companyId/channels/threads`. Tables `channels`, `channel_access_members`; adds `channel_id` on `issues`.
Strong: enforces private channel access membership, channel-scoped actor restrictions, and managed-pool agent dispatch on
`todo` posts.

**W5-03 Board events and scheduled posts.** `POST`, `GET /companies/:companyId/schedules`,
`DELETE /companies/:companyId/schedules/:id`, `GET /companies/:companyId/events/wait`,
`GET /companies/:companyId/events/stream`. Tables `board_events`, `scheduled_board_posts`. Strong: long-poll and SSE
streaming with `Last-Event-ID` cursor replay, per-subscriber channel/task visibility filtering, and background timer
dispatch for due scheduled posts.

**W5-04 Structured schemas, KV labels and batch tasks.** `GET`, `POST /companies/:companyId/schemas`,
`GET /companies/:companyId/schemas/:ref`, `PATCH /issues/:id/kv-labels`, `POST /companies/:companyId/issues/batch`.
Tables `company_schemas`, `issue_batch_idempotency_keys`; adds `kv_labels`, `schema_blocks`, `result_schema_ref` on
`issues` (and `kv_labels`, `schema_blocks`, `no_sync`, `actor_profile` on `issue_comments`), and wires schema/label
validation into `W5-02` posts and `W5-03` schedules. Strong: idempotent batch task creation, safe-regex JSON Schema
validation, and managed-pool agent dispatch.

**W5-05 Headless task queue, workflows and dependencies.** `POST /companies/:companyId/tasks/claim`,
`POST /issues/:id/claim/renew`, `POST /issues/:id/claim/release`, `POST /issues/:id/claim/complete`,
`POST /issues/:id/claim/fail`, `POST /issues/:id/assign`, `POST /issues/:id/handoff`, `POST /issues/:id/cancel`,
`POST /issues/:id/reopen`, `GET`, `POST /issues/:id/dependencies`. Adds `claim_holder_profile` on `issues` (uses
existing `claim_*` columns and `issue_relations` from `0001`). Strong: lease-token verification, `tasks:assign` policy
checks, agent wakeups, and managed-pool dispatch on release/complete/cancel.

**W5-06 Headless thread questions and approvals.** `POST /issues/:id/ask`, `POST /issues/:id/confirm`,
`POST /issues/:id/approve`, `POST /issues/:id/reject`. No table (uses `issue_thread_interactions` from `0011` and
`board_events` from `W5-03`). Strong: enforces `effective_resolver_policy` and wakes the assignee via `heartbeat.rs`.

**W5-07 Chat actions, activity and delivery replay.** `GET /chat-endpoints/:endpointId/activity`,
`POST /chat-endpoints/:endpointId/deliveries/:deliveryId/replay`,
`POST /chat-endpoints/:endpointId/actions/:actionId/resolve`,
`POST /chat-endpoints/:endpointId/provider-work/:actionId/retry`. Tables `chat_actions` and `chat_endpoint_leases`;
touches `routes_chat.rs` (removes the absent-feasible deferred stub on `GET .../activity` and unblocks `chat_actions`
updates in `test-status`). Strong: replays inbound deliveries, resolves/retries provider actions, and gates access by
connection-management permissions. *Done in P117 without `actions/.../resolve`, `provider-work/.../retry` and both
tables: they come with the first plan that makes such actions (P117, QH-d), so plans that name W5-07 for them bring them.*

**W5-08 Chat endpoint live probes.** `POST /chat-endpoints/:endpointId/test`,
`POST /chat-endpoints/:endpointId/photon/inspect`. No table; touches `routes_chat.rs` (replaces the absent-feasible
deferred stub on `POST .../test`). Strong: makes outbound verification calls to Slack/Discord/Teams/Telegram/Photon using
stored credentials and advances `verifying` endpoints to `active`.

**W5-09 Slack app registration and OAuth install.** `POST /chat-endpoints/:endpointId/slack/registration`,
`POST /chat-endpoints/:endpointId/slack/install`, `POST /chat-endpoints/:endpointId/slack/resume`,
`GET /chat-slack/oauth/callback`, `POST /chat-endpoints/:endpointId/slack/test-message`. Table
`chat_slack_registrations` (plus endpoint setup metadata columns if needed). Strong: Slack manifest creation, OAuth
token exchange with single-use state and cross-site interstitial HTML, encrypted secret storage, and outbound Slack test
DMs.

**W5-10 Slack managed OAuth and manager grants.** `GET /companies/:companyId/chat-slack/setup-options`,
`POST /chat-endpoints/:endpointId/slack/managed/authorize`, `POST /chat-endpoints/:endpointId/slack/managed/provision`,
`DELETE /companies/:companyId/chat-slack/manager-grants/:grantId`, `GET /chat-slack/managed/oauth/callback`. Table
`chat_slack_manager_grants` (links to `chat_slack_registrations` from `W5-09`, `chat_actions` from `W5-07`, and
`tool_oauth_states` from Wave 3 `tool-access`). Strong: managed Slack broker OAuth, manager token storage, and automated
app provisioning/install.

**W5-11 Slack search OAuth and task connector tools.** `GET /slack/search/callback`,
`GET /companies/:companyId/slack/endpoints/:endpointId/capabilities`,
`GET`, `PUT`, `DELETE /companies/:companyId/slack/endpoints/:endpointId/search`,
`POST /companies/:companyId/slack/endpoints/:endpointId/search/connect`,
`POST /companies/:companyId/slack/tasks/:issueId/tools`. No new table (uses `chat_endpoints`, `tool_connections`,
`connection_grants`, and Wave 3 `tool_oauth_states`). Strong: per-user Slack search OAuth tokens and agent-run-gated
Slack connector tool execution.

**W5-12 GitHub App registration and identity wizard.** `POST /chat-endpoints/:endpointId/github/registration`,
`POST /chat-endpoints/:endpointId/github/registration/restart`, `PUT /chat-endpoints/:endpointId/github/draft`,
`POST /chat-endpoints/:endpointId/github/setup`, `POST /chat-endpoints/:endpointId/github/app`,
`POST /chat-endpoints/:endpointId/github/verify`, `PUT /chat-endpoints/:endpointId/github/progress`,
`POST /chat-endpoints/:endpointId/github/identity/start`, `POST /chat-endpoints/:endpointId/github/identity/confirm`,
`POST /chat-endpoints/:endpointId/github/identity`, `GET /chat-endpoints/:endpointId/github/personal-connections`. Table
`chat_github_registrations`. Strong: stores encrypted GitHub App private keys and webhook secrets, calls GitHub App APIs,
and verifies operator GitHub identity against personal `connection_grants`.

**W5-13 GitHub Chat configuration and repository access.** `GET`, `PUT /chat-endpoints/:endpointId/github/configuration`,
`POST /chat-endpoints/:endpointId/github/people/lookup`, `POST /chat-endpoints/:endpointId/github/repositories/refresh`,
`GET /chat-endpoints/:endpointId/github/repositories`, `PUT /chat-endpoints/:endpointId/github/repositories/access`. Table
`chat_github_configurations` (repositories sync into existing `chat_endpoint_resources` from `0047`). Strong: calls
GitHub installation APIs and governs which GitHub users and repositories may trigger agent work.

**W5-14 GitHub Chat PR reviews.** `GET /chat-endpoints/:endpointId/github/reviews`,
`GET /chat-endpoints/:endpointId/github/reviews/:reviewId`. Table `chat_github_reviews`. Strong: filters PR review
projections by task readability and connection-management rights.

**W5-15 Email connections and inbox setup.** `GET`, `POST /companies/:companyId/email/connections`,
`POST /companies/:companyId/email/connections/:connectionId/inspect`,
`POST /companies/:companyId/email/connections/:connectionId/check-address`, `GET`, `POST /companies/:companyId/email/inboxes`,
`POST /companies/:companyId/email/inspect`, `POST /email/inboxes/:endpointId/control`,
`POST /email/inboxes/:endpointId/reconnect`. Table `email_endpoints` (extends `chat_endpoints`, `tool_connections`,
`company_secrets`, and `chat_endpoint_leases` from `W5-07`). Strong: stores AgentMail API keys, provisions inboxes and
webhooks against AgentMail, and enforces `tools:manage_connections`.

**W5-16 Email send, threads and AgentMail webhook.** `POST /companies/:companyId/email/send`,
`GET /companies/:companyId/email/tasks/:issueId`, `GET /companies/:companyId/email/deliveries/:publicationId`,
`POST /companies/:companyId/email/deliveries/:publicationId/resolve`, `POST /chat-webhooks/agentmail/:publicId`. Tables
`email_messages`, `email_sends` (uses `chat_conversations`, `chat_deliveries`, `chat_publications`, `chat_message_links`).
Strong: Svix raw-body webhook signature verification, outbound AgentMail send dispatch, and assigned-agent/task read
isolation.

**W5-17 Voice sessions, callbacks and Speko tool webhook.** `GET`, `PUT /companies/:companyId/voice-callbacks/:endpointId`,
`GET /companies/:companyId/voice-history/:endpointId`, `GET /companies/:companyId/voice-sessions/:sessionId/report`,
`POST /companies/:companyId/voice-sessions`, `GET /companies/:companyId/voice-sessions/:sessionId`,
`POST /companies/:companyId/voice-sessions/:sessionId/end`,
`GET /companies/:companyId/voice-sessions/:sessionId/notification`, `POST /voice-webhooks/:publicId/tools`. Tables
`chat_voice_sessions`, `chat_voice_callbacks`, `chat_voice_reports`, `chat_voice_tool_calls`, `chat_voice_replies` (uses
`chat_actions` from `W5-07` for reply outbox and delivery diagnostics). Strong: calls Speko APIs, verifies signed
webhooks and per-session `tool_token_hash`, and isolates private caller sessions.

**W5-18 Voice inbound phone lines and call lifecycle.** `GET`, `PUT /companies/:companyId/voice-phone/:endpointId`,
`GET /companies/:companyId/voice-phone/:endpointId/incoming`,
`GET /companies/:companyId/voice-phone/:endpointId/history`,
`POST /companies/:companyId/voice-phone/:endpointId/incoming/:callId`, `POST /voice-webhooks/:publicId/events`. Tables
`chat_voice_phone_lines`, `chat_voice_inbound_calls`. Strong: signed Speko lifecycle webhook, inbound caller approval
queue with rate limits, and low-trust `guest_intake` isolation.

**W5-19 Browser Use Cloud viewer, control and settings.** `GET /issues/:issueId/browsers`,
`GET /issues/:issueId/browsers/:browserId/viewer`, `POST /issues/:issueId/browsers/:browserId/presence`,
`POST /issues/:issueId/browsers/:browserId/viewport`, `POST /issues/:issueId/browsers/:browserId/viewport/release`,
`POST /issues/:issueId/browsers/:browserId/control`,
`GET /companies/:companyId/browser-use-cloud/grants/:grantId/profiles`,
`GET`, `PUT /companies/:companyId/browser-use-cloud/grants/:grantId/settings`. Tables `browser_use_settings`,
`browser_use_sessions`, `browser_use_runs`, `browser_use_browsers` (uses `connection_grants` from `0057`). Strong:
calls Browser Use Cloud APIs, serves live viewer URLs with `Referrer-Policy: no-referrer` and `Cache-Control: no-store`,
and enforces grant subject ownership.

**W5-20 AI connections, defaults and provider probes.** `GET`, `POST /companies/:companyId/ai-connections`,
`PUT /companies/:companyId/ai-connections/default`, `GET /companies/:companyId/ai-connections/:connectionId/usage`,
`GET /companies/:companyId/ai-connections/:connectionId/identity`,
`GET /companies/:companyId/ai-connections/:connectionId/active-runs`. Table `ai_connection_defaults` (and
`ai_provider_defaults`; uses `tool_connections`, `connection_grants`, `heartbeat_runs`). Strong: validates and stores
provider API keys and Copilot tokens, probes provider usage/identity endpoints, and requires
[run identity step 1](../2026-12-13-run-identity-plan.md) for agent callers.

**W5-21 AI subscription local login and session lookup.** `POST /companies/:companyId/ai-connections/local/attempts`,
`POST /companies/:companyId/ai-connections/local/check`,
`DELETE /companies/:companyId/ai-connections/local/attempts/:sessionId`,
`POST /companies/:companyId/ai-connections/local/attempts/:sessionId/code`, `POST /companies/:companyId/ai-connections/local`,
`GET /companies/:companyId/ai-connections/login/:sessionId/setup`,
`GET /companies/:companyId/ai-connections/login/:sessionId`. No new table once `adapter_auth_sessions` lands in Wave 1
P22/P23 (adds `ai_connection*` columns if not already included there). Strong: provider subscription sign-in flows and
credential secret persistence.

**W5-22 AI connection pools.** `GET`, `POST /companies/:companyId/ai-connection-pools`,
`GET /companies/:companyId/ai-connection-pools/:poolId/inspection`,
`DELETE /companies/:companyId/ai-connection-pools/:poolId`. Tables `ai_connection_pools`,
`ai_connection_router_cursors`, `ai_connection_task_pins`; updates `W5-20`'s `GET /companies/:companyId/ai-connections`
to include selectable pools. Strong: connection-management capability checks, optimistic revision locking, and member
connection inspection.
