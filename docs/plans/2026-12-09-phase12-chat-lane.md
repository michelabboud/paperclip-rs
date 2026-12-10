# Phase 12 lane R1 — chat channels ingress bounded core

Slice: `chat-channels-management-core` (58 routes) from
`docs/plans/2026-12-09-phase11-inventory.md` section 6.
BACKLOG Phase 12+ line (`BACKLOG.md:32`): "chat channels
ingress core". Phase 11 review residual
(`docs/reviews/2026-12-09-phase11-review.md:87`): chat ingress
core listed as a Phase 12 candidate; the live-reactivation
precedent counts chat/email ingress FEASIBLE bounded-core with
live provider delivery deferred inside the slice. Base:
`checkpoint/0.1.13` (`68ea110`, VERSION 0.1.13). Upstream read
only: `/home/michel/projects/paperclip`.

## Upstream route inventory (58 + ingress)

Source: `server/src/routes/chat-channels.ts` (830 lines).
Management routes register on `chatChannelRoutes`
(`chat-channels.ts:101`); provider ingress is the separate
mount `chatWebhookRoutes` (`chat-channels.ts:790`, mounted
outside the board guard at `server/src/app.ts:731`, body cap at
`server/src/app.ts:586`).

| # | Route | Upstream evidence | Bounded disposition |
|---|---|---|---|
| 58 | `POST /api/chat-webhooks/:publicId/:provider` | `chat-channels.ts:801` | **IMPLEMENTED** (Slack + GitHub signed; other providers deferred loud) |
| 1 | `GET /api/companies/:companyId/chat-endpoints` | `chat-channels.ts:190` | **IMPLEMENTED** |
| 2 | `POST /api/companies/:companyId/chat-endpoints` | `chat-channels.ts:197` | **IMPLEMENTED** (bounded secret binding) |
| 3 | `GET /api/chat-endpoints/:endpointId` | `chat-channels.ts:214` | **IMPLEMENTED** |
| 33 | `PATCH /api/chat-endpoints/:endpointId` | `chat-channels.ts:420` | **IMPLEMENTED** (subset; slack wizard fields deferred loud) |
| 35 | `POST /api/chat-endpoints/:endpointId/setup` | `chat-channels.ts:437` | **IMPLEMENTED** (bounded actions; credentials/photon deferred loud) |
| 36 | `POST /api/chat-endpoints/:endpointId/setup-secret` | `chat-channels.ts:456` | **IMPLEMENTED** (Slack + GitHub generation) |
| 49 | `GET /api/chat-endpoints/:endpointId/conversations` | `chat-channels.ts:588` | **IMPLEMENTED** |
| 55 | `POST /api/chat-endpoints/:endpointId/conversations/:conversationId/publications` | `chat-channels.ts:663` | **DEFERRED LOUD 422** (registered; sends nothing) |
| 57 | `GET /api/issues/:issueId/chat-binding` | `chat-channels.ts:722` | **IMPLEMENTED** |

All other 48 management routes stay ABSENT (authenticated
404; no fake success): Slack setup/registration/managed grants
and OAuth callbacks (rows 4–13:
`chat-channels.ts:227,233,239,244,250,268,273,279,285,291`),
GitHub configuration/registration/identity/repositories
(rows 14–32: `chat-channels.ts:316,320,324,328,332,341,345,349,353,357,365,370,375,382,388,393,405,409,415`),
Photon inspect (row 34: `chat-channels.ts:431`), provider-work
retry / test / finish / test-status (rows 37,38,39,40:
`chat-channels.ts:471,476,481,487`), resources read/replace
(rows 41,42: `chat-channels.ts:495,500`), principals +
link-intent/link + identity-link confirm/request/preview
(rows 43–48: `chat-channels.ts:516,521,538,550,561,568`),
activity (row 50: `chat-channels.ts:593`), delivery/publication
replay + resolve (rows 51–54: `chat-channels.ts:604,616,628,646`),
publication batch status (row 56: `chat-channels.ts:697`).
Rows 4–32 need live Slack/GitHub OAuth + registration
substrates (owner rule: no fake OAuth, no live provider
calls); rows 34,37–54 need provider-work/publication/
resource substrates deferred below.

## Schema pins (upstream → migration 0034)

Upstream tables in `packages/db/src/schema/chat_channels.ts`:
`chat_endpoints` (:38), `chat_endpoint_resources` (:206),
`chat_external_principals` (:263), `chat_identity_links`
(:309), `chat_conversations` (:363), `chat_deliveries` (:435),
`chat_publications` (:520), `chat_message_links` (:595),
`chat_actions` (:668), `chat_agent_routes` (:769),
`chat_endpoint_leases` (:811), `chat_sdk_state` (:843).

Migration `0034_chat_channels.sql` creates the four ingress
tables only: `chat_endpoints`, `chat_conversations`,
`chat_deliveries`, `chat_message_links` (TEXT house style,
`ON DELETE CASCADE` company fences, upstream CHECK enums and
unique keys preserved). Deferred tables are not created:
resources/principals/identity-links (management substrate),
publications (outbound deferred loud), actions (provider-work
substrate), agent-routes/leases/sdk-state (runtime substrate).

Bounded divergences recorded in the migration header:
`connection_id` has no FK (no `tool_connections` table in the
Rust store); ingress secrets are `company_secrets` ids;
`installation_id` is a plain column; `setup_step` +
`webhook_verified_at` project the upstream `setup` JSONB.

Store ops (`crates/paperclip-db/src/lib.rs`, chat section):
`create_chat_endpoint` (publicId 64-hex from two UUIDs;
upstream `randomBytes(32).toString("base64url")` at
`endpoints.ts:280` — both match `^[a-zA-Z0-9_-]{32,128}$`,
`validators/chat-channels.ts:236`), `list/get/by_public`,
`update_chat_endpoint` (read-modify-write patch),
conversation create/lookup/generation-max/list/for-issue,
delivery insert-with-dedupe + complete, message-link create.

## Signature pins (stub-verified, no live calls)

- Slack: `v0=` + hex HMAC-SHA256(secret, `v0:{ts}:` + rawBody),
  headers `x-slack-request-timestamp` / `x-slack-signature`,
  300s skew, timing-safe compare —
  `server/src/services/chat-channels/slack/callback-verification.ts:46-66`.
  Missing bound secret → 503 (upstream `:283`).
  `url_verification` stamps `webhookVerifiedAt` + health and
  answers `{challenge}` (`:259-307` bounded subset; no OAuth/
  lease substrata).
- GitHub: `sha256=` + hex HMAC-SHA256(secret, rawBody) in
  `x-hub-signature-256`, timing-safe —
  `server/src/services/chat-channels/github/webhook-ingress.ts:187-197`;
  `ping` → `pong` + verified stamp
  (`github/webhook-authentication.ts:103-160` bounded subset).
  Missing bound secret → uniform 401 (invalid-signature path).
- Ingress envelope (upstream `chat-channels.ts:790-830` +
  `middleware/chat-webhook-body.ts`): 1 MiB raw-body cap
  (`http/body-limits.ts:3-4`) answered 413 before routing;
  600 req/min per publicId+peer with `X-RateLimit-*` headers
  and 429 + `Retry-After`; provider gate excludes
  `agentmail`/`speko` (400). Exact signed bytes reach the
  verifier (axum `Bytes`), mirroring
  `chat-channels.webhook.test.ts:75` intent.
- Other providers (discord, microsoft-teams, telegram,
  imessage-photon): verification lives in upstream Chat SDK
  adapters; bounded core answers 422 deferred loud after
  endpoint resolution and admits nothing.

## Admission mapping (bounded)

Slack `event_callback` (`message`/`app_mention`, no subtype,
no `bot_id`) and GitHub `issue_comment` (`action=created`)
normalize to one message shape. Thread key: Slack
`channel + (thread_ts ?? ts)`; GitHub
`repo full_name + issue number`. Dedupe on
`(endpoint, provider_event_id)` (Slack `event_id ?? ts`;
GitHub `x-github-delivery ?? comment:{id}`). Reuse the
active/waiting conversation generation, else open the next
generation with a fresh issue assigned to the endpoint agent
(upstream create gate: same-company invokable agent,
`endpoints.ts:248-275`; validators
`packages/shared/src/validators/chat-channels.ts:82-110`).
Comment author is `chat:{provider}:{external_user}` with no
`sourceTrust` stamp (provenance on delivery/link rows;
stamping deferred — see lane risks). Enforced fences:
paused → 200 ignored; archived/revoked/unknown → 404;
draft/attention message admit → 200 ignored (challenge
events exempt); Slack workspace fence on bound
`provider_account_id`; GitHub bound-installation fence;
Slack mention gate only when `require_at_mention` and bot id
known. DM/group/unlinked policies, files, reactions, edits,
actions/modals/slash payloads, inbound wakeup notices are
deferred (documented in `routes_chat.rs` header).

## Deferred loud register

- Outbound publications (`POST .../publications`): 422,
  nothing sent, no row. Upstream publish paths
  (`services/chat-channels.ts` publication workers) need
  live provider senders — forbidden here (no fake delivery).
- Discord/Teams/Telegram/Photon ingress verification: 422.
- Slack/GitHub registration, OAuth callbacks, resources,
  principals/identity links, activity, replays/resolves,
  test flows: absent 404 (substrate named per row above).
- GitHub event kinds beyond `issue_comment` created +
  installation lifecycle: acknowledged 200 ignored, no row.

## Tests (all loopback oneshot / in-memory; no live calls)

- `crates/paperclip-server/src/routes_chat.rs` unit tests:
  rate-limit window/retry, Slack scheme (tamper/wrong-secret/
  300s-boundary/stale), GitHub scheme.
- `crates/paperclip-server/tests/routes_chat.rs` (9 tests):
  CRUD lifecycle + validation + secret non-echo; agent 403;
  Slack admit/thread/dedupe/binding; Slack refusals (draft,
  bad sig, stale, bot echo, paused, archived, unknown,
  excluded providers, 413, missing-secret 503); mention gate
  + workspace fence; GitHub ping/admit/dedupe/foreign-
  installation/edited/lifecycle; setup-secret generation +
  rotation invalidation + board-only; deferred discord +
  publication 422/404; full-app exemption + catalog rows.
- `crates/paperclip-db/tests/chat_store.rs` (2 tests):
  endpoint defaults/public lookup/patch; conversation
  generations, delivery dedupe, link uniqueness.
- `store.rs` migration-head pin advanced 0033 → 0034.

Fixture secrets only (`slack-test-secret`, `gh-test-secret`,
generated setup-secrets). No vendor CLI, cloud, model API,
chat/provider delivery, or webhook to any external host.
DB is `Store::connect_memory()` per test. No new
dependencies (`hmac`/`sha2`/`subtle`/`getrandom`/`base64`
already in the server tree).

## Residual risks for the coordinator

- Admission stamps no `sourceTrust`: external chat text lands
  as a standard user comment. If the security lane wants
  quarantined-low-trust stamping for ingress comments, that
  is a one-line `create_comment` argument change plus reader
  semantics review (heartbeat-context visibility).
- Rate limiter is process-global (routes_auth precedent);
  multi-process deploys get per-process budgets.
- Concurrent first-messages on one thread can race two
  generations (single-writer assumption, house-wide).
- Postgres proof of migration 0034 still owed (owned
  instance only, Phase 12+ register).
