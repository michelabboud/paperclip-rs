# Phase 22 contract — chat publications staging ledger (migration 0046, dispatch deferred loud); D2 none

Architect lane. No code in this lane. Upstream tree READ-ONLY:
`/home/michel/projects/paperclip` (open bodies, never edit, never
run its server/DB). Rust tree: `/home/michel/projects/paperclip-rs`
at `checkpoint/0.1.23` (`9e262af`, VERSION 0.1.23, migrations end
`0045_user_secret_declarations`, 1158 tests enumerated per
`HANDOFF.md:7-9` and `docs/reviews/2026-12-09-phase21-review.md`
Counts — opened). Route catalog base: **266 paths / 350 ops**
(Phase-21 review `:5-7` — opened).

**Slice choice (recorded here, rationale in section 2): D1 is
the chat publications staging ledger** — migration
`0046_chat_publications.sql` pinned once, publication store ops,
and the four publication routes (create widened from today's
deferred stub, replay/resolve/status newly registered) with
**live provider dispatch deferred loud**: creation stages
`pending` rows that no worker ever claims this phase. Catalog
grows by exactly the three genuinely new paths (create already
carries a catalog row) to **269 paths / 353 ops**, INT-owned.
**D2 is NONE**: the heartbeat declarations runtime guard is not
feasible as a bounded no-migration slice on opened substrate
(section 1), so per the cascade no scope is invented; it stays
deferred loud with exact envelopes (sections 5.2, 6) and
re-entry terms.

Sources for every pin below: `HANDOFF.md:3,7-9,14-17,19-30`
(seam, 1158 tests, gates, muse-wonder catalog note — opened),
`BACKLOG.md:42` (Phase 22+ line naming the publications staging
ledger pinned for migration `0046_chat_publications` + 4 routes
with dispatch deferred and catalog 269/353, the heartbeat
runtime guard, skills legacy import, and the chat management
remainder — opened), the Phase-21 review
(`docs/reviews/2026-12-09-phase21-review.md` — opened; B21-6 at
`:65-68` queues the staging ledger as a real bounded slice with
migration 0046 + 4 routes, dispatch deferred), the Phase-21
contract (`docs/plans/2026-12-09-phase21-contract.md` sections
1, 5.2, 6, 12 B21-6 — opened), and inventory sections 10–18
(`docs/plans/2026-12-09-phase11-inventory.md:2219-2299` —
opened). **Evidence caveat:** no VERIFY handoff parts (no ctx
refs, no resolved prior results) were present in this
architect lane's context, so no V1 (chat publications) / V2
(heartbeat guard) / V3 (chat management census) verdict is
cited as evidence anywhere below. Every load-bearing pin was
re-derived this contract from opened bodies (section 1); the
coordinator MUST diff these pins against the V-lane results
(V1 publications, V2 heartbeat guard, V3 management census)
before any lane starts, and any mismatch is an amendment,
never a silent lane choice (sections 10–11).

Carried loud, not reopened (section 6): **X16-9** (assign
both-fail reports `userReason` only), **W15-1** (skills DELETE
tx-serialization window; rename-only discharge stands),
**W15-4** (skills lease-window parity deferred), **W15-5**
(lenient cancel unreachable), **Y17-7** (proposals quota
advisory-lock absence), **D1** in both recorded senses —
webhook none mode and the secrets `secrets:propose` decide-gate
omission divergence — and **resolve-from-comment Blockers A–D**
(conversation writers + review-policy producer/restriction +
run-write revocation + atomic claim tx; still loud 404). None
of the carried items is touched by D1 except as section 6
states.

Hard rules (owner, all lanes, no exceptions): workspace
`/home/michel/projects/paperclip-rs`; upstream TS read-only at
`/home/michel/projects/paperclip` (never edit it); never run
destructive commands (no rm/truncate/purge/git reset/clean/stash/
history rewrite; coordinator owns cleanup); NO `git add`/commit/
tag/push (coordinator owns registrar); `CARGO_HOME=/tmp/pl-cargo-home`
always; zero new dependencies (no `Cargo.toml`/`Cargo.lock`
edits); tests are oneshot + in-memory/temp SQLite the test
itself creates only; never bind ports (`127.0.0.1:0` if
unavoidable), never touch `DATABASE_URL`, ports 3100/10000, or
any existing DB; fake fixtures only, no real provider/vendor/
cloud calls. Deferred work must answer loud 422/404 (or the
existing deferred envelope), never fake success (section 6).

## 1. Baseline verification (this contract, current tree)

- Committed HEAD is `9e262af` (`checkpoint/0.1.23`, Phase 21);
  VERSION is `0.1.23` (workspace root `VERSION` file — opened).
  Committed migrations end at `0045_user_secret_declarations.sql`
  (listed `crates/paperclip-db/migrations/` this contract:
  `0001`..`0045`). **Exactly one migration is allocated this
  phase**: `0046_chat_publications.sql` (section 3).
  Fresh-migrate pins today:
  `crates/paperclip-db/tests/store.rs:964`
  (`fresh_migrate_applies_0001_through_0045` — opened via
  grep this contract) and twin
  `crates/paperclip-db/tests/phase13_store.rs:271`
  (`fresh_migrate_applies_0001_through_0045_in_order` —
  grep), plus the third pin authorized Phase-21 style at
  `crates/paperclip-db/tests/phase19_store.rs:69-77,162-175`
  (second-store `0044+0045` premise + latest
  `0045_user_secret_declarations` assert — grep). These
  three, and only these three, flip through-0045 →
  through-0046 (section 8.1 exhaustive). Migration registry
  tail in `crates/paperclip-db/src/lib.rs` ends with the
  `0045` entry at `:200-201` (grep this contract); L-DB
  appends the `0046` entry there (section 5.1 pin 1).
- **D1 upstream facts (all opened this contract).** Table
  `chat_publications`
  (`packages/db/src/schema/chat_channels.ts:520-593` —
  opened): `id, company_id→companies CASCADE, endpoint_id,
  conversation_id, issue_id→issues RESTRICT,
  comment_id→issue_comments SET NULL, idempotency_key,
  payload jsonb SafeChatPublicationPayload NOT NULL,
  state DEFAULT 'pending' CHECK in ('pending','streaming',
  'published','retry','delivery_unknown','failed',
  'cancelled','awaiting_consent'), provider_message_id,
  provider_url, attempts DEFAULT 0, redacted_error,
  next_attempt_at, published_at, created_at, updated_at`;
  unique `(company_id,id)`, unique
  `(company_id,idempotency_key)`, work index
  `(state,next_attempt_at)`, partial comment-destination
  index `(company_id,comment_id,endpoint_id,conversation_id)
  WHERE comment_id IS NOT NULL`; composite tenant FKs
  `(company,issue)`, `(company,comment)`, `(company,endpoint)
  CASCADE`, `(company,conversation) CASCADE`. States enum
  (`packages/shared/src/types/chat-channels.ts:74-84` —
  opened); safe payload `{text, attachmentIds?,
  interactionId?, card?, transportPart?, progressState?}`
  (`:425-450` — opened); publication projection fields
  (`:452-468` — opened); summary/batch shapes (`:470-496` —
  opened). Validators (`packages/shared/src/validators/
  chat-channels.ts` — opened): comment arm `{commentId:
  uuid}` strict (`:177-181`); board arm `{body trim 1..
  100000, idempotencyKey trim 16..200, attachmentIds ≤20
  unique uuids optional}` strict (`:183-195`); union
  (`:197-200`); resolve `{action enum mark_delivered|
  retry_anyway|cancel, fileTransfer? {phase enum, version
  positive int} strict}` (`:202-213`).
  Routes (`server/src/routes/chat-channels.ts` — opened):
  publication `replay` board-gated (`:616-626`), `resolve`
  board-gated + validated (`:628-644`), create board-gated
  + validated, comment arm → `publishComment`, board arm →
  `publishBoardMessage` (`:663-695`), batch `status`
  management-guarded (`:697-720`, UUID check → 400).
  Service staging bodies (`server/src/services/chat-channels/
  publications/requests.ts` — opened in full): status
  anchor + comment batch ordered `createdAt, transport
  order key`, never advances the worker (`:30-98`);
  `publishComment` inserts `pending` payload
  `{classification external, source explicit_board_send,
  text comment.body}` under key
  `explicit:{commentId}:{endpointId}` on-conflict-do-nothing,
  then calls the worker (`:100-173`); `publishBoardMessage`
  keys `explicit-board:{endpointId}:{conversationId}:
  {clientKey}` (`:190`), creates the issue comment in-tx,
  stages one pending text publication plus one per
  attachment (`:175-465`); both return the batch head =
  first part with `state !== "published"` else last
  (`:168-172`, `:460-464`). Batch head/counters
  (`server/src/services/chat-publication-batches.ts`
  `projectChatPublicationBatch` — opened): head = first
  `!= published && != cancelled`, else first `cancelled`,
  else last; `settled = published+declined+expired+
  cancelled`; `canDismiss = consistent && settled == total`.
  Replay/resolve guards (`.../publications/resolution.ts`
  — opened): replay only from `failed` else 409 (`:28-47`);
  resolve only from `delivery_unknown` else 409 (`:172-179`),
  transitions published/retry/cancelled (`:223-254`).
- **D1 Rust current state (all opened this contract).**
  No publications table: `0034_chat_channels.sql:16-18`
  states publications are NOT created and creation answers
  deferred-loud 422 (opened); module doc repeats it
  (`routes_chat.rs:22-26` — opened). Create is registered
  as the deferred stub (`routes_chat.rs:111-114` — opened)
  answering 422 `outbound chat delivery is deferred loud
  in the bounded core; no message was sent` after
  endpoint404/board/conversation404 checks (`:864-892` —
  opened). Catalog already carries the create row
  (`crates/paperclip-server/src/lib.rs:850-854` `"Publish
  to a chat conversation (deferred loud)"` — opened), so
  D1 adds exactly **3** catalog rows (replay/resolve/
  status) → 269/353. Chat store ops today cover endpoints/
  conversations/deliveries/message-links only
  (`lib.rs:23170-23586` — grep this contract). Gates:
  `load_endpoint` company check + `require_board` on the
  stub (`routes_chat.rs:245-253`, `:875` — opened);
  `require_board_or_assigned` precedent with the recorded
  divergence vs upstream `tools:manage_connections`
  (`routes_chat.rs:28-33`, `:231-243` — opened). One legacy
  test asserts the stub 422 on a valid board-message seed
  (`crates/paperclip-server/tests/routes_chat.rs:1428-1441`
  — opened); the deferred string itself appears only in
  the handler (grep `crates/` this contract — no other
  assertion sites).
- **D2 heartbeat guard substrate gap (why not feasible;
  opened this contract).** Upstream has two halves:
  generic resolver refuses user-scope outside declarations
  (`User-scoped secrets must be resolved through user
  secret declarations`, `secrets.ts:1444-1448` — opened),
  and `resolveUserSecretValue` requires a declaration row
  for `(definition, consumerType, consumerId, configPath)`
  else `binding_missing`/null-when-optional
  (`secrets.ts:4477-4496` — opened). Rust runtime today
  has no consumer-context resolver of that shape: agents
  resolve company-scope only with user-scope
  indistinguishable from absence, board resolves own
  user-scope (`routes_secrets.rs:887-896` — opened;
  Phase-21 pin-4 posture), and agent-me entries derive
  from `company_secret_bindings` direct/manifest rows
  (`routes_secrets.rs:1242-1337` — opened). The `0045`
  declaration substrate + get/find ops exist, but wiring
  the guard means adding a *new* declared-resolution path
  (responsible-user threading, definition/value fetch,
  version + required/allow-missing semantics) across
  resolve-by-name, agent-me, and heartbeat env
  materialization — multiple files, security-critical
  resolution semantics. Not bounded, not single-lane.
- **V3 census note (grep this contract; coordinator
  V-diff owns the full census).** Inventory still lists
  publications create/status/replay/resolve as
  ABSENT-FEASIBLE rows 52–56
  (`phase11-inventory.md:787-791` — grep) with the 48
  management routes + other-provider ingress (discord/
  microsoft-teams/telegram/imessage-photon) deferred loud
  (`routes_chat.rs:22-26` — opened). D1 lands only the
  publications four; the remainder stays deferred loud
  (section 6) — no V3 scope is pulled into this phase.

## 2. Slice map (smaller chunk: one landed slice + explicit none)

| Slice | Lane | Change | Inventory slice id | Disposition |
|---|---|---|---|---|
| D1 | L-DB then L-SRV (sequential), INT catalog last | Chat publications staging ledger: NEW migration `0046_chat_publications.sql` + publication store ops (L-DB first) + create/replay/resolve/status routes in `crates/paperclip-server/src/routes_chat.rs` staging `pending` rows with dispatch deferred loud (L-SRV second) + 3 INT catalog rows → 269/353 | chat-channels-management-core (publications) | GO per section 5.1 pins; live dispatch stays deferred loud |
| D2 | NONE | No slice. Heartbeat declarations runtime guard deferred loud (sections 5.2, 6); route declaration-sync writers unchanged deferred (B21-7 stands) | secrets-widening (remainder) — runtime guard | NONE per cascade; coordinator amendment only |

**D1 rationale (binding choice):** the staging ledger is
feasible bounded precisely because upstream already separates
staging from dispatch: `publishComment`/`publishBoardMessage`
insert `pending` rows in a tx and only then call
`processPendingPublications()` (requests.ts — opened). Rust
ports the insert half verbatim (table `0046` mirrors the
opened schema; keys, payload projection, batch-head and
counter rules are all opened bodies) and replaces the worker
call with the house deferred-loud posture: rows stay
`pending`, `redacted_error` carries the exact dispatch
string (D22-1), and replay/resolve answer upstream-shaped
409 guards on `pending` rows. No provider SDK, no worker
claim, no fake `published` state is ever produced.

**D2 rationale (binding choice, recorded here):** the guard
fails the bounded/no-migration test on opened bodies
(section 1). Rust has no consumer-context runtime resolver
to guard; the slice would build declared user-secret
resolution itself across three surfaces. That is a new
capability slice with its own contract (responsible-user
source per surface, version/required semantics, agent-me
interaction), not a guard toggle. Per the cascade, **D2 =
NONE** — lanes never invent scope to fill it. The
coordinator may overturn only by recorded amendment
presenting V2 feasibility evidence (exact files + semantics)
before lanes start (D22-7, section 9).

Execution order is binding: **L-DB implements FIRST, alone**
— migration `0046`, the store ops (section 5.1 pins 1–2),
`phase22_store.rs` cases (section 5.1 pin 5), and the three
allowed fresh-pin flips (section 8.1) — and only then does
L-SRV start (routes in `routes_chat.rs` + NEW
`tests/routes_chat_publications.rs`), against the landed
signature. **INT runs last**, adding exactly the three
pinned catalog rows to server `lib.rs` (section 4/5.1 pin
3). A server lane whose store ops have not landed reports
BLOCKED-BY-LDB, never invents a local stub store.

## 3. Migration ledger (pinned once; lanes never renumber)

**Exactly one migration ships**: `0046_chat_publications.sql`
(registry name `0046_chat_publications`). Fresh-migrate
ends at `0001`–`0046`; exactly the three pins in section 8.1
flip through-0045 → through-0046.

| Slice | Migration | Why |
|---|---|---|
| D1 | `0046_chat_publications.sql` (NEW) | Rust has no publications table (section 1; `0034:16-18` header); staging is impossible without it. Mirrors upstream schema TEXT-adapted to house style (`0034` precedent — opened) |
| D2 | none (no slice) | No D2 work; the guard needs no migration (`0045` is its substrate) when its own slice contracts it |

Lanes never renumber, never shadow a number, never edit a
shipped migration. If impl-time verify proves a second
migration is required for D1, the lane stops and reports
BLOCKED — the coordinator amends this ledger first; any
amended Phase-22 migration would be exactly one additional
file `0047_*`, never mid-lane. Postgres live proof extends
to `0006`–`0046` and stays DEFERRED loud (section 6).

## 4. Ownership (INT-only files; one lane per file)

- `crates/paperclip-db/src/lib.rs`: **L-DB lane only, sole
  owner** (D1: `0046` registry entry appended after the
  `0045` entry at `:200-201` — grep this contract; NEW
  publication row type + ops, section 5.1 pin 2). L-DB runs
  FIRST and alone (section 2). Plus L-DB-owned files:
  `crates/paperclip-db/migrations/0046_chat_publications.sql`
  (NEW), `crates/paperclip-db/tests/phase22_store.rs` (NEW),
  and the three section-8.1 flip files ONLY
  (`crates/paperclip-db/tests/store.rs`,
  `crates/paperclip-db/tests/phase13_store.rs`,
  `crates/paperclip-db/tests/phase19_store.rs` — pin lines
  only, no other edit).
  `crates/paperclip-domain/src/lib.rs`: **no lane edits it**
  — publications surface as store rows/projections; no
  domain type change.
- L-SRV: `crates/paperclip-server/src/routes_chat.rs`
  **only** for source (D1 routes at pin 3 + inline tests
  where house style puts them), plus NEW
  `crates/paperclip-server/tests/routes_chat_publications.rs`
  (route matrix, pin 5 — Phase-21 `routes_secrets_phase21.rs`
  precedent, ratified there), plus the single legacy-flip
  block in `crates/paperclip-server/tests/routes_chat.rs`
  (`:1428-1441` publication expectation only — section 8.1;
  the discord-ingress half of that test file is untouched).
  L-SRV starts only after the L-DB landing (section 2). No
  other server file is touched by L-SRV.
- INT: `crates/paperclip-server/src/lib.rs` **catalog rows
  ONLY** — append exactly the three pinned rows (section
  5.1 pin 3 verbatim) at the chat catalog block (after the
  existing publications create row at `:850-854`); no other
  `lib.rs` edit, no `main.rs` edit. The pre-existing create
  row stays byte-unchanged this phase (its summary lag is
  recorded in section 6). Any other INT diff is an
  ownership-audit failure (section 8 gate 9) absent a prior
  recorded amendment.
- `crates/paperclip-server/src/routes_secrets.rs`,
  `routes_skills.rs`, `routes_catalog.rs`, `error.rs`,
  `routes_mcp4.rs`: **no lane edits them** (D2 deferred loud,
  section 6; 404/409/422 mappings exist — `error.rs:33-52`
  opened).
- Shared/existing test files are edited ONLY where section
  8.1 lists a flip (three migration pins + the one legacy
  publication expectation). No lane edits another lane's
  files.
- Upstream tree: read-only for every lane. Lanes do NOT
  commit/`git add` (coordinator commits); every lane runs
  with `CARGO_HOME=/tmp/pl-cargo-home`.

## 5. Slice pins

### 5.1 D1 — chat publications staging ledger, dispatch deferred loud (L-DB first, then L-SRV, INT last)

**Ship gate: satisfied for the staging bound.** Upstream
staging semantics (section 1) map onto opened Rust substrate
with exactly one new table; the worker/dispatch half has no
Rust surface this phase and stays deferred loud (pin 4).
Pins 1–2 + store tests are L-DB; pin 3 + route tests are
L-SRV; the 3 catalog rows are INT. Re-verification duties
are section 10.

Pin 1 — migration `0046` (L-DB,
`crates/paperclip-db/migrations/0046_chat_publications.sql`
NEW + one registry entry after `0045` in
`crates/paperclip-db/src/lib.rs`): TEXT-adapted mirror of
upstream (`chat_channels.ts:520-593` — opened), house style
per `0034` (opened): `id TEXT PRIMARY KEY`, `company_id
TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE`,
`endpoint_id TEXT NOT NULL REFERENCES chat_endpoints (id)
ON DELETE CASCADE`, `conversation_id TEXT NOT NULL
REFERENCES chat_conversations (id) ON DELETE CASCADE`,
`issue_id TEXT NOT NULL REFERENCES issues (id) ON DELETE
RESTRICT`, `comment_id TEXT REFERENCES issue_comments (id)
ON DELETE SET NULL`, `idempotency_key TEXT NOT NULL`,
`payload TEXT NOT NULL` (JSON safe-payload text, pin 4),
`state TEXT NOT NULL DEFAULT 'pending' CHECK (state IN
('pending','streaming','published','retry',
'delivery_unknown','failed','cancelled',
'awaiting_consent'))`, `provider_message_id TEXT`,
`provider_url TEXT`, `attempts INTEGER NOT NULL DEFAULT
0`, `redacted_error TEXT`, `next_attempt_at TEXT`,
`published_at TEXT`, `created_at TEXT NOT NULL`,
`updated_at TEXT NOT NULL`; `UNIQUE (company_id, id)`,
`UNIQUE (company_id, idempotency_key)`, index
`chat_publications_work_idx` on `(state, next_attempt_at)`,
partial index `chat_publications_comment_destination_idx`
on `(company_id, comment_id, endpoint_id,
conversation_id) WHERE comment_id IS NOT NULL`. Composite
tenant FKs are NOT ported (**divergence loud**: upstream
`(company,endpoint)` etc. composite FKs at `:563-591` —
opened; house `0034` single-column FK + `UNIQUE(company_id,id)`
precedent — opened; tenancy is enforced by store-scoped
predicates, pin 2). `IF NOT EXISTS` house style throughout.

Pin 2 — store ops (L-DB, `lib.rs` only). NEW row type
`ChatPublicationRow` (explicit 16-column list = pin-1 DDL
exactly; SELECT* class closed Phase 20 — no `*` anywhere)
+ three ops; exact Rust shapes follow the chat precedents
(`lib.rs:23170-23586` — grep this contract), names and
semantics pinned:
  (a) `create_chat_publication(company_id, endpoint_id,
  conversation_id, issue_id, comment_id: Option,
  idempotency_key, payload_json)` — INSERT one `pending`
  row (`provider_message_id/provider_url/next_attempt_at/
  published_at` NULL, `attempts` 0, `redacted_error` =
  D22-1 default string, timestamps store-side house
  precedents). `UNIQUE(company_id,idempotency_key)`
  conflict ⇒ DO NOTHING semantics: return the pre-existing
  row (upstream `onConflictDoNothing().returning()` +
  batch re-read, requests.ts `:131-167` — opened; caller
  re-reads the batch, pin 3). No other unique collision
  is swallowed.
  (b) `get_chat_publication(company_id, endpoint_id,
  conversation_id: Option, id)` — explicit-column SELECT,
  scoped; absent ⇒ `None`. Status passes `Some(
  conversation_id)` (anchor must match all three —
  requests.ts `:40-51` opened); replay/resolve pass
  `None` (scoped by company+endpoint+id — resolution.ts
  `:29-39` opened).
  (c) `list_chat_publications_for_batch(company_id,
  endpoint_id, conversation_id, comment_id: Option,
  anchor_id)` — anchor-comment batch when `comment_id`
  is `Some` (all parts of that comment in this
  endpoint/conversation), else the anchor row alone
  (requests.ts `:57-88` — opened), ordered `created_at
  ASC, id ASC` (upstream transport-order key —
  **divergence loud**: staging writes single-part rows
  only, so the key never distinguishes parts this phase).
  No existing signature changes (endpoint/conversation/
  delivery ops untouched) — flips stay section 8.1 only.

Pin 3 — routes (L-SRV, `routes_chat.rs` only; INT catalog
rows last). Router gains, beside the existing create route
(`:111-114` — opened):
  `POST /api/chat-endpoints/{id}/publications/{publicationId}/replay`
  `POST /api/chat-endpoints/{id}/publications/{publicationId}/resolve`
  `GET /api/chat-endpoints/{id}/conversations/{conversationId}/publications/{publicationId}/status`
INT appends exactly these three catalog rows verbatim
(after the create row at server `lib.rs:850-854`):
  `("/api/chat-endpoints/{id}/publications/{publicationId}/replay", &["post"], "Replay a failed chat publication (staged; dispatch deferred loud)"),`
  `("/api/chat-endpoints/{id}/publications/{publicationId}/resolve", &["post"], "Resolve an unconfirmed chat publication (staged; dispatch deferred loud)"),`
  `("/api/chat-endpoints/{id}/conversations/{conversationId}/publications/{publicationId}/status", &["get"], "Get chat publication batch status (staged; dispatch deferred loud)"),`
Handler order (all four): `path_uuid` 404s (house
precedent `:149-151` — opened; **divergence loud** vs
upstream status-route 400 for non-UUIDs, chat-channels.ts
`:700-710` — opened) → `load_endpoint` company check
(`:245-253` — opened) → gate (D22-5) → scoped lookups.
  CREATE (replaces `create_chat_publication_deferred`
  `:867-892` — opened; stub order endpoint→board→
  conversation preserved): board-only (`require_board`,
  upstream `assertBoard` `:664` — opened). Conversation
  must exist under this endpoint else 404 `chat
  conversation not found` (stub strings `:881,887` —
  opened, byte-kept). Body is the strict union (validators
  — opened): exactly `{commentId}` XOR `{body,
  idempotencyKey, attachmentIds?}`; unknown/mixed keys,
  non-uuid commentId, body trim length ∉ 1..=100000,
  idempotencyKey trim length ∉ 16..=200, attachmentIds
  >20 or duplicated ⇒ 422 validation, zero writes (house
  `reject_unknown_keys` precedent — impl locates).
  `publication_mode = 'explicit'` ⇒ 422 `Use an explicit
  email send action`, zero writes (D22-6; upstream string
  requests.ts `:106-107` — opened). Non-empty
  `attachmentIds` ⇒ 422 D22-3 string, zero writes (no
  comment created). Comment arm: comment must belong to
  `conversation.issueId` and be undeleted else 404 `Task
  comment not found` (requests.ts `:119-130` — opened;
  lookup impl-locates store precedents); key
  `explicit:{commentId}:{endpointId}`; payload
  `{"text": <comment body>}` (projection output shape —
  opened); insert via pin-2(a), then return the batch
  head: first part `state != "published"` else last part
  of the comment batch (requests.ts `:153-172` — opened).
  Board arm: key `explicit-board:{endpointId}:
  {conversationId}:{clientIdempotencyKey}` (requests.ts
  `:190` — opened); pre-existing publication for the key
  ⇒ return its batch head, NO new comment (requests.ts
  `:221-251` — opened). Else create the issue comment
  (store `create_comment` precedent `routes_chat.rs:
  1262` — opened region; author = acting board user,
  impl-locates `Actor::Board` user id), payload
  `{"text": <body>}`, insert, log activity
  `chat.publication_requested` / entity
  `chat_publication` with `{endpointId, conversationId,
  commentId, source: "explicit_board_send"}` (requests.ts
  `:415-429` — opened; comment arm logs none — opened
  absence). Answers **201** with the publication
  projection `{id, companyId, endpointId,
  conversationId, issueId, commentId, idempotencyKey,
  state, providerMessageId, providerUrl, attempts,
  redactedError, createdAt, updatedAt, publishedAt}`
  (types `:452-468` — opened). **No worker/provider call
  anywhere on this path** (pin 4).
  STATUS: board-or-assigned (D22-5). Anchor via pin-2(b)
  with conversation scope else 404 `Chat publication not
  found` (requests.ts `:51` — opened). Batch via
  pin-2(c). Answers 200 `{publication: <summary head>,
  parts: [<summary>...], total, published,
  awaitingConsent, declined, expired, cancelled,
  settled, canDismiss}` computed by the opened
  `projectChatPublicationBatch` rules verbatim (head =
  first `!=published && !=cancelled`, else first
  `cancelled`, else last; summary =
  `{id, state, providerUrl, attempts, redactedError,
  nextAttemptAt, publishedAt}` — types `:470-496`
  opened; `fileTransfer` field omitted, never faked).
  With staged rows this honestly yields `published=0,
  settled=0, canDismiss=false`.
  REPLAY: board-only (upstream `assertBoard` `:617` —
  opened). Scoped lookup via pin-2(b) else 404
  `Publication not found` (resolution.ts `:39` — opened).
  `state != "failed"` ⇒ 409 `Only a failed publication
  can be replayed` (resolution.ts `:40-46` — opened;
  upstream `code` details dropped — **divergence loud**,
  house `{error}` shape `error.rs:37-39` — opened).
  `state == "failed"` ⇒ 422 D22-1 dispatch string (the
  retry transition itself is dispatch-slice work, pin 4;
  unreachable via routes this phase).
  RESOLVE: board-only (upstream `assertBoard` `:629` —
  opened). Strict body `{action ∈ mark_delivered|
  retry_anyway|cancel, fileTransfer?}` (validator —
  opened); `fileTransfer` present ⇒ 422 D22-4 string,
  zero writes. Scoped lookup else 404 `Publication not
  found`. `state != "delivery_unknown"` ⇒ 409 `Only an
  unconfirmed publication needs an operator resolution`
  (resolution.ts `:172-179` — opened). No transition is
  coded this phase (pin 4).
  Gates unchanged elsewhere: ingress HMAC/dedupe,
  endpoint CRUD, `publicationState: null` in chat-binding
  (`:859` — opened region) all untouched. No
  `tools:manage_connections` decide is faked (D22-5).

Pin 4 — stays deferred / N/A loud (never fake success):
- **Live dispatch / worker**: upstream
  `processPendingPublications()` calls (requests.ts
  `:152,438-439` — opened) are NOT ported. Staged rows
  are never claimed, never transition by route action,
  never gain `provider_message_id/url/published_at`.
  Loudness carrier: `redacted_error` preset at insert =
  `outbound dispatch is deferred loud in the bounded
  core; publication is staged pending and no message was
  sent` (D22-1 default — coordinator may reword BEFORE
  L-DB starts; the string then appears in every create/
  status read). Rows created before any future rewording
  keep their stored string (no backfill in this phase).
- **Transport splitting / progress / rich payloads**:
  single-part text-only payloads (`{"text": ...}`).
  No `transportPart` slicing, no `progressState`, no
  `card`/`interactionId` staging (upstream writers of
  those payloads are run/interaction publications, not
  this route bound) — **divergence loud** vs the full
  `SafeChatPublicationPayload` (types `:425-450` —
  opened).
- **Attachment publications + Teams file intent +
  rejection receipt**: upstream per-attachment rows,
  `stageTeamsBoardFileIntent`, and the durable
  `board_send_rejected` receipt (requests.ts `:253-281,
  382-413` — opened) are NOT ported; any non-empty
  `attachmentIds` is refused pre-write (pin 3, D22-3).
- **Teams file transfers**: no `chat_teams_file_transfers`
  table (not in `0034` — opened list); `fileTransfer`
  resolve precondition and status `fileTransfer`
  projection are absent (D22-4; phases in types `:86-103`
  — opened, cited for the refusal shape only).
- **Replay/resolve transitions**: `failed→retry` and
  `delivery_unknown→published|retry|cancelled`
  transitions (resolution.ts `:78-254` — opened) stay
  deferred to the dispatch slice; unreachable states
  this phase, guards pinned in pin 3.
- **Other providers + 48 management routes**: ingress
  for discord/microsoft-teams/telegram/imessage-photon
  keeps 422 loud (`routes_chat.rs:22-26` — opened);
  management remainder stays unregistered 404 (V3 census
  — section 10 V-diff duty). Slack/GitHub *outbound*
  sends are equally deferred — staging is provider-
  agnostic, dispatch is not ported for any provider.

Pin 5 — D1 test matrix (binding). Store cases in NEW
`crates/paperclip-db/tests/phase22_store.rs` (L-DB, memory
store style; fixtures via endpoint/conversation/comment
precedents in `chat_store.rs` — impl locates exact ops):
(S1) insert+get roundtrip: `pending`, attempts 0,
provider fields NULL, `redacted_error` = D22-1 string,
company-scoped. (S2) idempotency: second insert same
`(company,key)` returns existing row, exactly one row;
same key different company coexists. (S3) batch list:
three parts one comment ordered created_at/id; anchor-
only mode returns one row; wrong company/endpoint/
conversation scope ⇒ empty. (S4) anchor scope: right id
wrong conversation ⇒ `None`. (S5) cascades: delete
endpoint ⇒ publications gone (FK CASCADE, impl verifies
FK enforcement in memory store; absent ⇒ BLOCKED per
section 10); delete comment ⇒ `comment_id` NULL, row
retained (SET NULL). (S6) bogus `state` raw insert ⇒
loud CHECK failure.
Route cases in NEW
`crates/paperclip-server/tests/routes_chat_publications.rs`
(oneshot+memory house style; fixture: board user +
endpoint + admitted conversation + issue comment —
impl locates seed ops from `tests/routes_chat.rs`):
(R1) comment arm: ⇒ 201 `pending`, payload text =
comment body stored, `redactedError` = D22-1 string,
one row. (R2) comment arm replay: same POST again ⇒
201 same head id, still one row. (R3) board arm: ⇒ 201,
comment created + one publication; same
`idempotencyKey` again ⇒ 201 same id, comment count
unchanged. (R4) fences: unknown conversation 404,
foreign-endpoint conversation 404, agent actor 403,
wrong-company endpoint 404 — zero rows each. (R5)
validation: unknown key / mixed arms / short
idempotencyKey / 21 attachments / duplicate attachments
⇒ 422, zero rows, zero comments. (R6) attachments
non-empty (valid single uuid) ⇒ 422 D22-3 string, zero
writes. (R7) `publication_mode='explicit'` endpoint ⇒
422 `Use an explicit email send action`, zero rows.
(R8) status: two staged parts one comment (seed second
via store op) ⇒ 200 `total=2 published=0 settled=0
canDismiss=false`, head = first `pending`, `parts`
ordered; unknown anchor 404; wrong-conversation anchor
404; assigned agent 200; other agent 403. (R9) replay
on `pending` ⇒ 409 exact pin-3 string; resolve on
`pending` ⇒ 409 exact pin-3 string; resolve with
`fileTransfer` ⇒ 422 D22-4 string; replay/resolve
unknown id ⇒ 404. Row stays `pending` after R9 (no
transition faked).

### 5.2 D2 — NONE (no slice; envelopes pinned, never widened)

**Ship gate: not satisfied** (section 1 substrate gap).
D2 ships nothing. Binding envelopes while deferred
(section 6 carries the register rows):
- Agent runtime resolution keeps shipped postures
  byte-for-byte: agents company-scope only (user-scope
  indistinguishable 404, `routes_secrets.rs:887-891` —
  opened); board own user-scope only (`:892-896` —
  opened). Declared user secrets do NOT resolve at
  heartbeat/agent-me runtime this phase; no fake
  resolution, no declaration consulted at runtime.
- Route declaration-sync writers stay deferred loud
  (Phase-21 B21-7 stands): no route writes declarations;
  the Phase-21 store sync op remains test-seeded only.
- A lane that finds itself "almost able" to ship the
  guard reports BLOCKED for amendment — a guard that
  only refuses (without the declared-resolution path)
  would change shipped 404 postures for no user gain
  and is not claimed as D2.

## 6. Deferred register (loud; never fake success)

Every item below answers with the stated envelope. A lane
that cannot honour the envelope reports BLOCKED, never
invents a success shape, a stub store, or a silent ignore.

| Item | Envelope | Re-entry |
|---|---|---|
| Decisions assign both-halves combined deny reasons (upstream `decisions.ts:476-478`) | executor-first `userReason`-only deny stands (unchanged) | combined-deny alignment in executor (X16-9 carried loud) |
| Skills DELETE tx-serialization window (W15-1) | deferred-tx residual stands for DELETE/snapshot ops (rename-only discharge Phase 20 stands); loud errors, never fake success | tx-serialization substrate (W15-1 carry) |
| Skills lease-window protected parity (W15-4) | bounded fail-closed approximation stands; lease parity **deferred** — needs lease substrate/migration | run-pin/lease substrate slice (W15-4 carry) |
| Lenient cancel unreachable (W15-5) | carried loud unchanged | executor alignment (W15-5 carry) |
| Secrets proposals pg advisory quota lock (upstream `createWithinQuota`) | **DIVERGENCE (loud, Y17-7)**: count-then-insert stands; SQLite serialized writes mitigate. D1 adds no lock | quota-lock substrate (Y17-7 carry) |
| Webhook none mode (D1) | **DEFERRED**: none mode not shipped; existing loud behavior unchanged | webhook none-mode slice (D1 carry) |
| Secrets `secrets:propose` decide gate (upstream `secrets.ts:151-158`) | **DIVERGENCE D1 (loud)**: omitted, no decide faked (Phase-17 posture stands) | access/decide substrate (D1 carry) |
| Secrets declarations — heartbeat/agent runtime guard (upstream `resolveUserSecretValue` `secrets.ts:4442-4496` + scope guard `:1444-1448`) | **DEFERRED loud (D2=NONE)**: agents company-scope only / board own user-scope (`routes_secrets.rs:887-896`); declared user secrets do NOT resolve at runtime; no declaration consulted, no fake resolution | runtime-guard slice on `0045` substrate (own contract; D22-7 terms) |
| Secrets declarations — route writers (Phase-21 B21-7) | **DEFERRED loud**: no route writes declarations; store sync op test-seeded only | adapter-config sync slice (own contract) |
| Chat publications — live dispatch/worker (`processPendingPublications`, requests.ts `:152,438-439`) | **DEFERRED loud**: staged `pending` rows never claimed; `redacted_error` = D22-1 string on every staged row; replay `failed` arm + all resolve transitions 422/409 per pin 3; no `published` state ever produced | dispatch slice: worker claim + provider send substrate (own contract) |
| Chat publications — attachments + Teams file transfers (`stageTeamsBoardFileIntent`, `board_send_rejected` receipt, `chat_teams_file_transfers`) | **DEFERRED loud**: non-empty `attachmentIds` ⇒ 422 D22-3 string pre-write; `fileTransfer` in resolve ⇒ 422 D22-4 string; status omits `fileTransfer` | attachment/file-transfer slice (own contract) |
| Chat publications — transport splitting/progress/rich payloads | **DIVERGENCE (loud)**: single-part `{"text": ...}` payloads only; no `transportPart`/`progressState`/`card` staging | dispatch slice with transport substrate |
| Chat publications — composite tenant FKs + transport order key + status UUID 400 + error `code` details | **DIVERGENCE (loud)**: single-column FKs + scoped predicates (pin 1); `created_at,id` order (pin 2c); house 404s + `{error}`-only bodies (pin 3) | parity alignment only if a consumer needs them (recorded, not scheduled) |
| Chat catalog create-row summary (`lib.rs:850-854` `(deferred loud)`) | **DIVERGENCE (loud, minor)**: summary text lags staging behavior this phase; row byte-unchanged per INT pin | INT wording fix in dispatch slice |
| Chat management remainder — other-provider ingress (discord/microsoft-teams/telegram/imessage-photon) + 48 mgmt routes (V3) | **ABSENT-FEASIBLE deferred loud**: ingress 422 loud (`routes_chat.rs:22-26`); mgmt routes unregistered 404, no catalog rows | management slice per V3 census (own contract) |
| Skills import-install family (V3 Phase-21) | **ABSENT-FEASIBLE deferred loud**: unregistered 404, no catalog rows (unchanged from Phase 21) | import slice: FS/catalog-content + audit substrate (queued Phase 22+ per BACKLOG:42) |
| Issues resolve-from-comment (`POST .../interactions/{id}/resolve-from-comment`) | **ABSENT loud 404**: unregistered, no catalog row; `routes_mcp4.rs` untouched (Phase-18–21 posture stands) | Blockers A–D closed: conversation writers + review-policy producer/restriction + run-write revocation + atomic claim tx |
| Postgres live proof `0006`–`0046` | deferred loud (range extends by `0046` only) | owned instance only |

Discharged this phase (not carried): the publications
**staging ledger** itself — the Phase-21 register rows
(`phase21-contract.md` section 6 chat row; B21-6 queued
slice) convert to D1 closure on landed pins, while the
dispatch/attachment/transfer halves stay above as new
deferred rows. Not in this phase and not re-decided here:
access Tier C/OAuth-AS, issues deferred families beyond
substrate, import skills wave + export projects/goals,
teams projects wave, plugin registry, skills legacy import
— all stay as registered in `BACKLOG.md:42` and inventory
addenda through section 18.

## 7. Inventory addendum (append-only; pinned verbatim)

The coordinator appends the block between the markers
below VERBATIM to
`docs/plans/2026-12-09-phase11-inventory.md` at close-out
(this lane edits ONLY this contract file; the append must
be mechanical, at EOF after section 18). This block becomes
section 19. Reclassification applies per landed slice on
verification, never on merge alone. Lanes never edit this
block.

<!-- BEGIN Phase 22 addendum (verbatim) -->
### 19. Phase 22 addendum (2026-12-09-phase22-contract)

| Slice id | Routes | Phase-22 classification |
|---|---|---|
| chat-channels-management-core — publications staging ledger (D1) | 3 new (POST /api/chat-endpoints/{id}/publications/{publicationId}/replay; POST /api/chat-endpoints/{id}/publications/{publicationId}/resolve; GET /api/chat-endpoints/{id}/conversations/{conversationId}/publications/{publicationId}/status) + create widened (existing catalogued POST .../conversations/{conversationId}/publications) | PRESENT DIVERGENT-BOUNDED (0046 chat_publications TEXT mirror + create/get/batch store ops; create stages pending rows — comment arm key explicit:{commentId}:{endpointId} + board arm key explicit-board:{endpointId}:{conversationId}:{clientKey} with comment creation, idempotent head return, upstream batch-head/counter rules verbatim; LIVE DISPATCH ABSENT-FEASIBLE deferred loud — rows never worker-claimed, redacted_error carries `outbound dispatch is deferred loud in the bounded core; publication is staged pending and no message was sent`, replay-on-pending/resolve-on-pending upstream 409 guards verbatim, no published state producible; attachments/fileTransfer refused loud pre-write, transport splitting + composite FKs divergent loud) |
| secrets-widening (remainder) — heartbeat runtime guard (D2 none) | 0 new | ABSENT-FEASIBLE deferred loud unchanged (D2=NONE: no consumer-context runtime resolver exists to guard — declared-resolution path across resolve-by-name/agent-me/heartbeat-env is a new capability slice, own contract on 0045 substrate; agents company-scope-only + board own-user-scope postures byte-unchanged, route declaration-sync writers still deferred per B21-7) |

<!-- END Phase 22 addendum (verbatim) -->

## 8. Acceptance gates (normative, Phase 22)

Coordinator runs gates at close-out; lanes keep tests green
and do NOT commit. Every lane runs with
`CARGO_HOME=/tmp/pl-cargo-home`.

1. Cargo test (workspace): base **1158 tests enumerated, 0
   failed** (`HANDOFF.md:7-9`; Phase-21 review Counts —
   opened; `--list` count reported alongside). Final =
   1158 + new tests (D1 store `phase22_store.rs` S1–S6 +
   D1 route R1–R9 in NEW `routes_chat_publications.rs`) −
   0 flipped assertions outside section 8.1's four entries
   (three migration pins + one legacy publication
   expectation; flips change expectations, not counts).
   Zero failures. Known ETXTBSY flakes stay isolated-green
   per HANDOFF (never counted as regressions; coordinator
   reruns isolated before judging).
2. Clippy: `cargo clippy --workspace --all-targets -- -D
   warnings` clean.
3. Format: `cargo fmt --check` clean (coordinator applies
   fmt at close-out if needed).
4. Dependency audit: `git diff` on Cargo files shows ZERO
   dependency changes (no new crates, no promotions, no
   `Cargo.toml`/`Cargo.lock` edits); `cargo audit` no new
   vulnerabilities.
5. Smokes IF PRESENT (coordinator runs; lanes must not
   break APIs): `/tmp/pc-smoke.py` and `/tmp/pc-smoke15.py`
   if present at close-out (`HANDOFF.md:16-17` — opened).
   Smoke edits are coordinator-owned, never lane-owned.
6. Scenarios (coordinator-run): `scenarios/pc-scenarios.py`
   stays **10/10** on the close-out binary (fake adapters,
   temp home, troll-claimed port only — never lane-bound).
7. Migrations: fresh in-memory migrate applies
   `0001`–`0046` in order on SQLite; **exactly one new
   migration file** (`0046_chat_publications.sql`);
   the three section-8.1 pins flipped, no other pin moves;
   no existing DB touched; no `DATABASE_URL` anywhere.
8. D1 surface gates: catalog grows by exactly the three
   INT rows to **269 paths / 353 ops** (coordinator
   recounts by the Phase-11 inventory section 1 method —
   any other delta = fail); staging matrix per section
   5.1 pin 5 (201 pending + D22-1 string, idempotent
   heads, 404/403 fences, 422 validation/attachments/
   explicit-mode, status counters/head, replay/resolve
   409 guards with rows still `pending`); workspace star
   grep stays ZERO (Phase-20 closure carried — rerun
   `SELECT *` + dotted variants as a cheap guard).
9. Ownership audit: `git diff --stat` shows
   `crates/paperclip-db/src/lib.rs` touched by L-DB only (+
   NEW migration + NEW `phase22_store.rs` + three pin
   files, pin lines only); `routes_chat.rs` by L-SRV only
   (+ NEW `routes_chat_publications.rs` + the one
   `tests/routes_chat.rs` flip block); server `lib.rs`
   touched by INT only (+3 catalog rows, nothing else);
   `main.rs`, `crates/paperclip-domain/src/lib.rs`,
   `error.rs`, `routes_secrets.rs`, `routes_skills.rs`,
   `routes_catalog.rs`, `routes_mcp4.rs` untouched;
   upstream tree untouched; each lane's diff confined to
   its section-4 files (plus its NEW/inline test files and
   section 8.1 flips).

### 8.1 Allowed test flips (exhaustive; anything else red = fail)

- **Migration pins: EXACTLY THREE flips (the only
  migration-pin flips allowed).** (1)
  `crates/paperclip-db/tests/store.rs:964`
  `fresh_migrate_applies_0001_through_0045` →
  `fresh_migrate_applies_0001_through_0046`; body count
  `45` → `46`, latest-version probe `0045%`/
  `0045_user_secret_declarations` →
  `0046%`/`0046_chat_publications`, ledger comment gains
  the Phase-22 `0046` line (grep this contract — pin lines
  only). (2)
  `crates/paperclip-db/tests/phase13_store.rs:271`
  `fresh_migrate_applies_0001_through_0045_in_order` →
  `..._through_0046_in_order`; `versions.len()` `45` →
  `46`, new `versions[45] = "0046_chat_publications"`
  assert (grep — pin lines only). (3)
  `crates/paperclip-db/tests/phase19_store.rs` (grep
  `:69-77,162-175`): second-store premise `0044+0045` →
  `0044+0045+0046` in comments, latest assert
  `0045_user_secret_declarations` →
  `0046_chat_publications`; fn name and pre-0044
  staged-fail asserts unchanged (Phase-21 §12 third-flip
  precedent — pin lines only). If impl-time search finds
  ANY other through-0045 / count-45 / latest-0045
  assertion anywhere, the lane stops and reports BLOCKED
  for an amended flip entry — never flips unlisted.
- **Legacy publication expectation: EXACTLY ONE flip.**
  `crates/paperclip-server/tests/routes_chat.rs:1428-1441`
  (inside `deferred_providers_and_publications_are_loud`,
  `:1351` — opened): the board-message POST expectation
  `422 + error contains "deferred loud"` becomes `201`
  with `state == "pending"` and `redactedError`
  containing `deferred loud`; comment at `:1384-1385`
  updated to staging wording. The discord-ingress half
  (`:1355-1382`) and unknown-conversation 404 half
  (`:1443-1453`) stay byte-identical. L-SRV owns this
  block only (section 4). If impl-time search finds any
  other test asserting the old blanket-422 publication
  stub, the lane stops and reports BLOCKED for an amended
  entry — never flips unlisted. (This contract grepped
  `crates/` for the stub string — hits only the handler
  at `routes_chat.rs:890`, grep this contract.)
- **D1 store: ZERO other flips.** One NEW row type +
  three NEW ops; no existing signature changes
  (endpoint/conversation/delivery/link ops untouched).
- **No-flip pins:** stub conversation-404 strings
  byte-kept (`chat conversation not found`,
  `routes_chat.rs:881,887`); other-provider ingress 422
  strings unchanged (`:1841` region — grep this contract);
  runtime secret postures unchanged (agents
  company-scope only / board own user-scope —
  `routes_secrets.rs:887-896`); catalog create row
  byte-unchanged (INT adds rows, never edits the create
  row — pin 3).
- Everything else stays green byte-identical. NEW tests
  required: D1 store (`phase22_store.rs`, L-DB), D1 route
  (`routes_chat_publications.rs`, L-SRV) per section 5.1
  pin 5.

## 9. Open decisions (loud; lanes never resolve)

- D22-1 — Dispatch-deferred wording/placement (pin 4):
  pinned `redacted_error` preset =
  `outbound dispatch is deferred loud in the bounded
  core; publication is staged pending and no message was
  sent` on every staged row (visible in create + status
  reads; no shape invention). Coordinator may reword or
  move the carrier (e.g. response-only field) BEFORE L-DB
  starts, as a recorded amendment entry. Default: preset
  string above.
- D22-2 — Batch-head semantics (pin 3): pinned upstream
  rules verbatim — create returns first
  `state != "published"` else last (requests.ts
  `:168-172,460-464` — opened); status head = first
  `!=published && !=cancelled`, else first `cancelled`,
  else last (`projectChatPublicationBatch` — opened).
  Coordinator may rule a single shared head helper
  before L-SRV starts. Default: both rules as opened.
- D22-3 — Attachment-rejection receipt shape (pins 3–4):
  pinned pre-write 422 validation with message
  `chat board message attachments are deferred loud in
  the bounded core; no message was sent`, zero writes
  (no comment, no receipt row). Coordinator may instead
  rule the upstream 409 receipt shape (`Selected
  attachments are already bound to another comment` +
  `{code: chat_board_send_attachments_already_bound,
  endpointId, conversationId, idempotencyKey,
  attachmentIds}` details, requests.ts `:432-436` —
  opened) before L-SRV starts, as an amended pin + R6
  replacement. Default: 422 pre-write refusal.
- D22-4 — Teams `fileTransfer` absence (pin 3): pinned
  422 `Teams file transfer resolution is deferred loud
  in the bounded core; no transfer was resolved` whenever
  resolve carries `fileTransfer` (schema-validated
  first), zero writes; status never emits the field.
  Coordinator may rule accept-and-state-guard (field
  ignored, 409 on pending rows) before L-SRV starts.
  Default: 422 refusal.
- D22-5 — Gate divergences (pin 3): pinned create/
  replay/resolve board-only (`require_board`, upstream
  `assertBoard` middleware — opened) and status
  board-or-assigned (`require_board_or_assigned`,
  `routes_chat.rs:231-243` — opened), both after the
  company check. Upstream managementAccess half
  (`tools:manage_connections` for board users /
  connections:test for status, chat-channels.ts
  `:152-188,698` — opened) is NOT ported — recorded
  divergence per the `routes_chat.rs:28-33` precedent
  (no `tool_connections` substrate). Coordinator may
  rule board-only for status too before L-SRV starts.
  Default: as pinned.
- D22-6 — Explicit `publication_mode` (pin 3): pinned
  422 `Use an explicit email send action` (upstream
  string requests.ts `:106-107` — opened; upstream
  status 400 — house 422 divergence loud). Coordinator
  may rule staging allowed under explicit mode before
  L-SRV starts. Default: refuse, zero writes.
- D22-7 — D2=NONE (sections 2, 5.2): pinned NONE on
  opened substrate gap. Coordinator may overturn ONLY
  by presenting V2 V-lane feasibility evidence (bounded
  slice, exact consumer-context semantics + files)
  recorded as an amendment BEFORE any lane starts;
  lanes never self-promote guard work. Default: NONE
  stands, guard + writers deferred loud.

Coordinator rulings already recorded and NOT reopened
here: **X16-9 CARRIED loud** — assign both-fail reports
`userReason` only. **W15-1, W15-4, W15-5 CARRIED loud**
(rename-only W15-1 discharge stands).
**Y17-7 CARRIED loud** — quota count-then-insert. **D1
CARRIED loud** in both senses (webhook none mode deferred;
secrets decide omission divergence) — section 6.
**Resolve-from-comment Blockers A–D CARRIED loud** —
section 6. **B21-1..B21-7 RATIFIED as shipped** (Phase-21
contract sections 12–13 — opened); nothing here reopens
declarations mediation or re-decides B21-6 queueing (D1 is
that queue maturing, D22-7 its guard sibling).

## 10. Research-lane gaps carried (not hidden)

No VERIFY handoff parts were present in this architect
lane's context (no `ctx` refs, no resolved prior results,
no handoff files supplied), so no V-lane verdict is cited
as evidence. Pins were re-derived from bodies opened in
section 1. Items left open — NOT hidden, NOT waived — are
binding impl-time checks; the coordinator MUST diff this
contract against the three VERIFY results (V1 chat
publications, V2 heartbeat guard, V3 chat management
census) before lanes start and amend any mismatch loudly
(amendment is coordinator-owned, recorded before the
affected lane starts):

- V-diff duty (coordinator): compare section 5.1 pins
  against V1 (staging feasibility — especially any
  V1-pinned narrower trim, exact dispatch string, key
  scheme, or route/file name contradicting D22-1..D22-5),
  V2 (heartbeat boundedness claim — any V2-pinned exact
  file set would trigger D22-7 amendment review), V3
  (management census counts/names — D1 must not silently
  absorb or contradict V3 rows). Any V-pinned narrower
  trim, exact string, route/file name, or substrate fact
  contradicting this contract wins only via recorded
  amendment — lanes never pick silently between texts.
- Comment lookup (impl duty): the undeleted-comment
  read for the comment arm is pinned by behavior
  (requests.ts `:119-130` — opened); L-SRV locates the
  exact store op at build time (ingress `create_comment`
  precedent opened; a get-by-id op is expected — impl
  verifies deleted-flag handling, BLOCKED if absent).
- Board user id (impl duty): board-arm comment author
  and activity actor derive from `Actor::Board` (impl
  locates the user-id accessor); if the board actor
  carries no user id on this route, L-SRV reports
  BLOCKED instead of inventing an author — upstream
  requires one (`A board user is required`, routes
  `:680-681` — opened).
- FK enforcement (impl duty): S5 cascade proof depends
  on SQLite FK pragma state in `connect_memory` (not
  opened here). L-DB verifies at build time; absent
  enforcement ⇒ BLOCKED/amendment (section 5.1 pin 5
  S5), never a faked pass.
- Target-line cites: store chat ops cited by grep range
  (`lib.rs:23170-23586`), registry tail by grep
  (`lib.rs:200-201`), pin lines by grep (section 8.1),
  other-provider string by grep (`routes_chat.rs:1841`
  region) — owning lanes body-open by symbol before
  editing near them (pins rest on bodies, not stale
  numbers).
- Postgres: `0046` DDL + staging DML argued PG-safe from
  shared DDL only (no live PG run — section 6 deferred
  stands, Phase-21 carry). Partial-index + FK syntax is
  standard in both dialects; PG proof of `0006`–`0046`
  stays owned-instance-only.

No slice above claims evidence it does not cite.

## 11. Amendment protocol (binding until close-out)

Amendments to this contract (D22 resolutions, V-diff
outcomes, ledger or flip changes, any D2 promotion) are
**coordinator-owned and recorded loud before the affected
lane starts** — as a dated amendment block appended to this
file (Phase-21 sections 12–13 are the precedent), never as
silent lane edits, never mid-lane improvisation. BLOCKED
triggers (report, stop, await amendment): a second
migration proves necessary; any unlisted through-0045/count
assert or stub-422 test surfaces; FK enforcement absent for
S5; comment lookup or board user id unavailable (section
10); V-lane evidence contradicts any section-1 substrate
claim; any dispatch/attachment/transfer partial
implementation tempts itself into existence. At close-out
the coordinator appends the dispositions block (and the
section-7 inventory block at EOF after section 18) in the
same loud style, so the next phase reverses nothing
silently.

## 12. Coordinator amendment (recorded pre-lane, 0.1.24)

No amendment recorded at contract issue. The coordinator
appends D22-1..D22-7 resolutions and V-diff outcomes here
BEFORE the affected lane starts (section 11); an empty
block at lane start means every section-9 default stands.

## 13. Close-out dispositions (coordinator, 0.1.24)

- **D1 PASS post-gap-fix.** Migration 0046 + store ops +
  4 publication routes (create widened + status/replay/
  resolve new; catalog +3 → 269/353, INT census delta
  exact) + dispatch deferred loud via `redacted_error`
  preset (D22-1 RATIFIED as built). D22-2 batch-head
  verbatim RATIFIED; D22-3 attachment pre-write 422
  RATIFIED (upstream 409 receipt deliberately not ported);
  D22-4 fileTransfer 422 refusal RATIFIED; D22-5 gates
  (board-only mutations, board-or-assigned status, no
  `tools:manage_connections` faked) RATIFIED; D22-6
  explicit-mode 422 RATIFIED.
- **V-diff correction to §12/§7 D2 wording:** V2 pinned
  the heartbeat guard FEASIBLE bounded (no migration:
  agent-env `user_secret_ref` resolution in `run_once`
  on landed 0045 primitives + provider plumbing). D22-7
  NONE stands for Phase 22 as SEQUENCING (chunk size +
  pairing with route sync writers per V2's own caveat),
  not infeasibility. Queued Phase 23 candidate loud.
- **Gap-fix MEDIUMs fixed, mutation-proved:** F1 board-arm
  atomicity — new `create_board_chat_publication` op
  (existing-key check + comment + publication + activity
  in ONE serialized tx; duplicate writes nothing; resolves
  security F5 swallow for this arm). F2 staging payload
  projection — `project_publication_text` at both arms
  (upstream `projectSafeChatPublication` parity).
  **Projected payload RATIFIED** over pin-3 shorthand
  `{"text": <body>}` (upstream bodies govern; issue
  comments still store verbatim, only payloads projected).
- **F6 `local-board` author fallback RATIFIED loud:**
  §10 BLOCKED trigger discharged — house local-implicit
  precedent (`routes_core.rs:129` family); forgeability
  bounded to already-trusted local mode.
- **LOWs carried loud:** F3 comment-arm cross-scope key
  return (upstream-verbatim key; same company/endpoint,
  board-only); F4 validator laxity (`fileTransfer.phase`
  any-non-empty, `attachmentIds: null` tolerated — both
  zero-write 422s); F7 conversation-id parse order (403
  vs 404 for agents, no oracle); F2 port divergences
  (length-limit throws, interior-whitespace URLs,
  credential marker mix, PG advisory unproven).
- **Process:** reviews ran as independent session-model
  lanes (muse-wonder ids not catalogued — Phase-21
  precedent recorded; no model field set this phase per
  coordinator decision after two documented rejections).
  INT zero-fail-fix; coordinator gates own the absolute
  269/353 recount (INT delta +3/+3 exact).


