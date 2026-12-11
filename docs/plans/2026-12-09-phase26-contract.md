# Phase 26 contract — log-redaction sweep + chat endpoint lifecycle (0.1.28)

Smaller chunk per owner direction (2 slices). L1 closes the
Phase-23 carried observation: token-bearing GET paths other
than the preview (invite accept, cli-auth poll, live-events
already handled) still write full query strings — including
`?token=` — into request logs. C1 lands the bounded chat
endpoint lifecycle remainder (finish/test/test-status/
activity) from the management family.

Base: `checkpoint/0.1.27` (1262 tests enumerated, catalog 277
distinct paths / 362 ops — HANDOFF.md:3-9, opened). Migrations
through 0048. Zero new dependencies (standing rule).

## 1. Substrates (opened bodies; lanes re-verify by symbol)

- `request_log_uri` (`crates/paperclip-server/src/lib.rs:389-397`,
  opened): path-only for live-events + identity-preview
  paths; full `path_and_query` otherwise. Unit tests
  `:2001-2025` (opened) pin both forms. Phase-23 gap-fix
  added the preview predicate; its own review recorded
  other token paths still exposed (contract Phase-23 §13).
- Token-query route candidates in Rust: preview
  (`routes_chat.rs:1337` token query), access token query
  (`routes_access.rs:4266`), live-events ws (already
  redacted). V-lane MUST enumerate EVERY Rust route reading
  a secret from the query string (token, and siblings the
  V-lane finds: keys/codes/secrets) by opening each handler.
- Chat endpoints substrate: `chat_endpoints` table +
  Phase-23 0047 resources/principals; Rust registers
  setup/setup-secret/principals/resources/conversations/
  publications (catalog opened). Upstream-only remainder
  (route grep opened this contract):
  `{id}/finish`, `{id}/test`, `{id}/test-status`,
  `{id}/activity`, `{id}/actions/{actionId}/resolve`,
  `{id}/deliveries/{deliveryId}/replay`,
  `{id}/provider-work/{actionId}/retry`, `{id}/photon/inspect`,
  `{id}/slack/test-message`, slack oauth callbacks (×2),
  agentmail + public-a/b slack webhooks.

## 2. Slice map

| Slice | Lane | Change | Inventory slice id | Disposition |
|---|---|---|---|---|
| L1 | L-SRV | Generalize `request_log_uri`: redact secret-bearing query params on ALL paths (param-name based, V-lane pinned set); keep path + non-secret params | cross-cutting log hygiene (Phase-23 carry) | GO per §5.1 pins |
| C1 | L-DB only if V-lane proves a column gap, then L-SRV | Register bounded lifecycle routes among finish/test/test-status/activity (+actions resolve only if substrate already exists) | chat-channels-management-core — lifecycle | GO per §5.2 pins; unbounded members deferred loud by §12 |

## 3. Store ops

### 3.1 L1 — zero ops, zero migrations.

### 3.2 C1 — zero new ops expected

Lifecycle routes read/write existing endpoint rows. If the
V-lane proves a missing column (e.g. finish timestamp), ONE
bounded op and/or migration 0049 needs a §12 amendment
BEFORE lanes start — default: none.

## 4. Routes

### 4.1 L1 — no route changes; logging only

`request_log_uri` rewrite: parse query pairs; for params in
the pinned secret set (default: `token` — V-lane confirms
siblings from handler bodies), replace value with a fixed
redaction marker (pin: drop pair vs `token=REDACTED` — §12
decides with rationale); all other pairs preserved verbatim
(order + encoding preserved as upstream of the log span —
no decode/re-encode churn). The two existing path-only
predicates (live-events ws, preview) KEEP path-only form
(Phase-23 pins stand; their tokens are one-time
capabilities, stricter). Unit tests: each V-lane-enumerated
token route's URI shape redacts; ordinary queries unchanged
(existing test `:2011` stays green); param-name case rules
pinned (exact `token` vs case-insensitive — V-lane pins from
handler reads, handlers read exact names today).

### 4.2 C1 — lifecycle routes, upstream shapes verbatim

Register only the §12-bound subset of:
`POST {id}/finish`, `POST {id}/test`, `GET {id}/test-status`,
`GET {id}/activity` (methods per V-lane route pins, exact
upstream path templates with `{id}` Rust spelling +
catalog rows). Bodies/responses/guards verbatim from
upstream route handlers (V-lane opens each). Slack
test-message, photon inspect, provider-work retry, actions
resolve, deliveries replay, oauth callbacks, agentmail/
public webhooks: ABSENT-FEASIBLE deferred loud unless the
V-lane proves one is trivially substrate-complete (then §12
may admit it pre-lane, never mid-lane).

## 5. Tests

- L1 unit tests in `lib.rs` (extend `:2001` block): preview
  + ws path-only unchanged; `?token=` on arbitrary paths
  redacted (≥3 shapes: invite-style, cli-auth-poll-style,
  ws-style); non-secret params preserved; repeated token
  params all redacted; no-query URIs unchanged.
- C1 route tests (new `routes_chat_lifecycle.rs` or pinned
  sibling): each shipped route happy path + upstream guard
  errors (404 unknown endpoint, company scope), persisted
  state read-back where the route writes.
- Enumeration: 1262 + new − 0 flips outside §12-authorized
  pins (L1 may flip the `:2011` keeps-other-forms test ONLY
  if its fixture URI carries a now-redacted param — check:
  it uses `status=active`, expect NO flip).

## 6. Deferred loud / owner gates

- Chat remainder beyond §12 subset (deliveries runtime,
  actions, oauth callbacks, photon, test-message…).
- Skills provenance half (E25-2), shared-tx (E24-2/E25-11),
  connection arm (E24-8), Blockers A–D, D1, D6, OAuth-AS,
  PG proof 0006–0048, skills remote arms (SSRF).

## 7. Inventory block (verbatim append to phase11-inventory §23)

### 23. Phase 26 addendum (2026-12-09-phase26-contract)

| Slice id | Routes | Phase-26 classification |
|---|---|---|
| cross-cutting — log redaction sweep (L1) | 0 new | PRESENT DIVERGENT-BOUNDED (request_log_uri redacts pinned secret query params on all paths, non-secret params preserved; live-events + identity-preview keep stricter path-only form; Phase-23 token-log carry discharged) |
| chat-channels-management-core — lifecycle (C1) | per §12 subset of finish/test/test-status/activity | PRESENT DIVERGENT-BOUNDED (upstream route bodies/guards verbatim on existing endpoint substrate; unshipped remainder ABSENT-FEASIBLE deferred loud) |

## 8. Acceptance gates (normative, Phase 26)

Coordinator runs gates at close-out; lanes keep tests green
and do NOT commit. Every lane runs with
`CARGO_HOME=/tmp/pl-cargo-home`.

1. Cargo test (workspace): base **1262 tests enumerated**
   (1261 passed + 1 isolated-green gemini flake at base).
   Final = 1262 + new (§5) − 0 flips outside §12 pins.
2. Clippy `-D warnings` clean. 3. fmt `--all --check` clean.
4. Zero dependency changes; audit 1 allowed chrono.
5. Both smokes PASS; scenarios 10/10 at 0.1.28.
6. Catalog = 277 + C1-shipped paths / 362 + ops (INT
   recount exact).

### 8.1 Pins

Any flip beyond §5's named none = BLOCKED → §12 amendment.

## 9. Coordinator defaults (stand unless §12 amends)

- E26-1: redaction = drop secret pairs entirely (no marker)
  unless V-lane proves a consumer parses logs.
- E26-2: secret param set starts `{token}`; siblings only
  on opened-handler evidence.
- E26-3: C1 ships only substrate-complete lifecycle routes;
  slack/photon/oauth/webhook variants deferred loud.
- E26-4: no migration 0049 without §12 amendment.

## 10. Research-lane obligations

V1 (L1): enumerate every Rust handler reading secrets from
query (open bodies); upstream log behavior for the same
routes if any. V2 (C1): open upstream finish/test/
test-status/activity handlers (+actions resolve substrate
check): guards, bodies, writes; Rust endpoint row fields
they need. Contradiction with §1 = BLOCKED → amendment.

## 11. Amendment protocol (binding until close-out)

As Phase-25 §11. BLOCKED: C1 needs migration beyond §12;
L1 param set unbounded (handlers read arbitrary names);
any unlisted pin flip.

## 12. Coordinator amendment (recorded pre-lane, 0.1.28)

Dated 2026-12-09 (architect lane). V1/V2 evidence
re-verified against opened bodies this session (Rust
handlers, migrations 0034/0047, store ops; upstream
`chat-channels.ts` routes + `setup-probes.ts` service).
No §11 BLOCKED fires: the L1 param set is bounded, and
C1's proven column gap is discharged here under §3.2's
own amendment route, recorded BEFORE lanes start — not
mid-lane. §1 stands with one clarification: the Rust
chat substrate projects only `setup.step` +
`webhookVerifiedAt` of the upstream setup JSONB (0034
header), which is why E26-5/E26-6 below are bounded
divergences, not verbatim ports.

### E26-1 — CONFIRMED: drop, no marker

Secret pairs are dropped entirely; no `token=REDACTED`
marker (no log consumer is proven; §4.1's marker option
is rejected). If every pair drops, the logged URI is the
bare path (no trailing `?`).

### E26-2 — AMENDED: exact set {`token`, `code`}

- `token`: Rust-handler-proven, complete set of three
  readers, all exact lowercase — preview
  (`routes_chat.rs:1337`, HashMap `get("token")`),
  cli-auth poll (`routes_access.rs:4262` +
  `CliAuthPollQuery:4106`, the live unredacted leak),
  live ws (`routes_live.rs:93` via `query_token:356`).
  Both path-only predicates stay path-only (§4.1 stands).
- `code`: admitted on ONE opened-handler basis — the
  board-claim pair is live in Rust (`routes_auth.rs:643`
  `Path(token)`, query ignored today) and upstream reads
  optional `?code=` on that same path
  (`access.ts:2654-2658`, V1-opened). A parity client
  sending the one-time code in query would otherwise log
  a live credential. Narrowly this route only; generic
  `code` params elsewhere are over-redacted in the log
  only (no functional effect).
- NOT admitted: `approval_code`, `user_code`, `state`,
  `claim_id` (upstream-only readers, no Rust route;
  `state` is a live non-secret param in Rust). If those
  routes ever ship, the set grows by a new amendment.

Matching (supersedes §4.1 wording): a pair is secret iff
percent-DECODE(key) ASCII-lowercased ∈ set. Decode is
comparison-only — axum handlers percent-decode keys
(probe-verified in V1), so a raw `key == "token"` compare
would leak `%74oken=SECRET`, an accepted credential on
preview/cli-poll; decoding only for comparison closes it
while non-secret pairs emit byte-verbatim (order +
encoding preserved, bare keys and empty values kept). A
bare `token`/`code` pair (no `=`) is secret and drops.
Case-insensitive matching is deliberate superset defense
(handlers today are exact-lowercase only; upstream's own
redactor lowercases) — it can only over-redact log text.
ALL matching pairs drop, any position/count (covers
HashMap last-wins, struct duplicate-400, and live
first-non-empty readers alike). Test `:2011`
(`status=active`) stays green — NO flip authorized.
Out of scope, deferred loud: path-segment secrets
(invite/board-claim/runner-ticket tokens are logged
verbatim today; L1 is query-only) and plugin-proxy
pass-through query params beyond the pinned names
(unknowable first-party).

### E26-4 — AMENDED by E26-5: migration 0049 admitted (narrow)

### E26-5 — 0049 = `test_started_at` column ONLY (L-DB lane)

V2 proved no lifecycle route is verbatim-shippable:
`test_started_at`, `test_skipped`, `runtime_generation`,
`setup.github`, `tool_connections`, and `chat_actions`
are all absent (0034 projects two setup fields only).
Truly needed (one column): `test-status` without a
start stamp can only ever answer `null` — a silent fake.
0049 scope, nothing more:

- `ALTER TABLE chat_endpoints ADD COLUMN test_started_at TEXT`
  (nullable, house TEXT style; PG-sealed deferred like
  0034–0048).
- Store: `ChatEndpointRow.test_started_at: Option<String>`;
  `ChatEndpointUpdate` gains `stamp_test_started_at` /
  `clear_test_started_at` mirroring the existing
  `stamp_/clear_webhook_verified_at` pair; `endpoint_json`
  `setup` gains `"testStartedAt"`.
- Writers: `setup_chat_endpoint` configure arm stamps
  `test_started_at = now` (upstream's writer site is
  configure, `configuration.ts:842` per V2; Rust's
  configure arm today patches secrets only,
  `routes_chat.rs:702-733` — stamping there is the
  bounded port); finish clears it.
- ONE new read op: earliest qualifying delivery for
  `(endpoint_id, principal_ids, since)` →
  `Option<String>` created_at. No other new ops; link
  checks reuse `list_chat_identity_links_for_endpoint`
  + in-handler filter (status `linked`, user match).
  `runtime_generation` / `test_skipped` columns are NOT
  added (no writer exists; display/gate divergences
  recorded in E26-6 instead).

### E26-3/E26-6 — C1 shipped subset: {finish, test-status} ONLY

Register exactly two routes (upstream methods verified
at `chat-channels.ts:481,487`; `{id}` Rust spelling +
catalog rows per existing `routes_chat.rs:113-183`
pattern). Guards follow the recorded Rust precedent
(`load_endpoint` company check + `require_board_or_assigned`,
`routes_chat.rs:292-314`) in place of upstream
`connectionManagementGuard` — standing divergence,
`routes_chat.rs:43-47`.

`POST /api/chat-endpoints/{id}/finish` — no body (ignored).
Order: load (existing 404/company behavior) →
board-or-assigned (403 existing) → signed-in board user
else 400 `A signed-in Paperclip user is required`
verbatim (nil-user board and agent actors) → gates →
write → 200 `endpoint_json`. Gates verbatim from
`setup-probes.ts:116-142` optional-slack-test branch,
bounded: (a) `status != "verifying"` → 409
`chat_endpoint_not_testing` (`This connection is not
waiting for a setup test`); upstream's `setup.step ==
"test"` conjunct DROPPED (no Rust writer ever sets the
column step to `test` — only `complete` at
`routes_chat.rs:744`); (b) provider `speko` → 409
`Verify the Speko connection before finishing setup`
ALWAYS (runtime-generation substrate absent; recorded);
(c) provider `slack|github`: `provider_account_id`
and/or `webhook_verified_at` missing → 409 `Verify the
connection before finishing setup`, then no `linked`
identity link for the user → 403 `Connect your account
before finishing setup`; (d) any other provider → same
409 as (c) (upstream else-branch verbatim). Write via
one `update_chat_endpoint`: `status=active`,
`setup_step=complete`, `health_message="Connected;
conversation test optional"`, `stamp_activated_at`
(existing coalesce-to-unset semantics, db `lib.rs:23857`),
clear `test_started_at`. Recorded dropped divergences:
credential-mutation lease, CAS (generation/testStartedAt
match + superseded 409), GitHub verified-checks gate,
principal-authorization re-lock, `tool_connections`
activation (no table), work/health notifications, and
the `chat.setup_completed` activity log.

`GET /api/chat-endpoints/{id}/test-status` — read guard
as `get_chat_endpoint` (no board-or-assigned restriction;
upstream endpoint-access only) + signed-in board user
else 400 verbatim as above; `Cache-Control: no-store`.
Response `{messageReceivedAt: string|null}` verbatim
(`setup-probes.ts:76-100`): null when `test_started_at`
is null; null when no linked principal for
(company, endpoint, user); else earliest delivery
`created_at` over linked principals, `event_kind ∈
{message, mention}`, `created_at >= test_started_at`
(E26-5 op). Recorded divergence: the upstream
`chatActions kind=slash_task_start` term is dropped
(no `chat_actions` table) — `messageReceivedAt` is the
deliveries-only earliest, never fabricated.

DEFERRED LOUD, unregistered (authenticated 404, never
fake success): `POST {id}/test` (success join requires
a `published` publication; Rust publications never
leave `pending`), `GET {id}/activity` (8-source merge;
6 of 8 sources have no Rust substrate — a two-source
variant would fake cursor/examined completeness), and
`POST {id}/actions/{actionId}/resolve` (no `chat_actions`
table — §4.2 pin confirmed correct). §4.2's accessory
list (slack test-message, photon inspect, provider-work
retry, deliveries replay, oauth callbacks,
agentmail/public webhooks) stays deferred unchanged.

### Arithmetic (supersedes §8.6 formula instantiation)

Catalog = 277 + 2 = **279 paths / 362 + 2 = 364 ops**.
Tests = 1262 + new (§5 as bounded above: L1 URI shapes
incl. `%74oken`, `TOKEN=`, bare `token`, repeated-token,
all-dropped→bare-path; C1 finish happy-path + each gate
409/403/400 + persisted read-back incl. configure-stamp /
finish-clear, test-status null/stamp/link/earliest cases)
− **0 flips** (`:2011` stays green; any other flip =
BLOCKED per §8.1).

## 13. Close-out dispositions (coordinator, 0.1.28)

- **L1 PASS exact.** `request_log_uri` drops `{token, code}`
  query pairs (percent-decoded key match, comparison-only)
  on all paths; preview + live-ws keep stricter path-only
  form; non-secret pairs byte-verbatim. Phase-23 token-log
  carry discharged. Path-segment secrets remain query-only
  scope, deferred loud.
- **C1 PASS subset {finish, test-status}.** E26-5 narrow
  0049 (test_started_at only) + one read op RATIFIED;
  E26-6 dropped finish divergences recorded (lease, CAS,
  GitHub checks, re-lock, tool_connections, notifications,
  log) + test-status chatActions term dropped. POST test
  (published-join unreachable) and GET activity (6/8
  sources absent) ABSENT-FEASIBLE deferred loud. Catalog
  279/364 INT-exact.
- **Migration-ledger flips 48→49 RATIFIED** (phase13_store,
  store, phase19_store — same class as E24-11; 0049 was
  §12-admitted pre-lane).
- **Reviews COMPLIANT both lanes** (no BLOCKER/MEDIUM);
  gap-fix correctly no-op. INT applied one disclosed
  clippy let-chain fix (`lib.rs:428`) semantics-preserving.
- **Carried LOWs loud:** inherited company-UUID echo in
  load_endpoint 404s (pre-existing, low-sensitivity);
  inert `;`/second-`?` pseudo-params in log text (no
  handler accepts them as credentials); path-segment
  secrets log verbatim (E26-2 scope); earliest-delivery op
  omits companyId filter + linked_principal filter omits
  memberships join (both E26-5/E26-6-pinned signatures;
  fix needs amendment — recorded, not silently widened);
  trailing empty query segment logs `/x?` (cosmetic).
  Standing: provenance half, shared-tx, connection arm,
  Blockers A–D, D1, D6, OAuth-AS, PG proof 0006–0049.
