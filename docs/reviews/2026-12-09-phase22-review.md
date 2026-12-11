# Phase 22 review — chat publications staging ledger (checkpoint/0.1.24)

Date: 2026-12-09. Base: `checkpoint/0.1.23` (1158 tests enumerated).
Result: **1183 tests enumerated** (coordinator `--list` verified;
full workspace run 1183 passed / 0 failed). Migration 0046
added (through 0046), +3 routes (catalog 269 paths / 353 ops),
zero new dependencies.

Workflow: 11 agents (3 verify, architect, DB, server, INT,
security + correctness reviews, gap-fix, synthesis). Reviews
ran as independent session-model lanes (muse-wonder ids are
not in this session's catalog — Phase-21 precedent; no model
field set after two documented rejections).

## Slice verdicts

- D1 chat publications staging ledger — PASS post-gap-fix.
  Migration `0046_chat_publications.sql` (17 cols, state
  CHECK, both uniques, work + partial comment indexes;
  single-column FKs, composite-FK divergence loud) + store
  `create_chat_publication` / `get_chat_publication` /
  `list_chat_publications_for_batch` (serialized begins,
  explicit lists) + routes: create widened (comment arm +
  board arm, upstream idempotency keys verbatim,
  idempotent head return), status (batch counters/head
  verbatim), replay/resolve (upstream 409 guards verbatim,
  zero writes). Live dispatch deferred loud: rows stay
  `pending`, `redacted_error` carries
  `CHAT_PUBLICATION_DISPATCH_DEFERRED` verbatim, no
  `published` state producible. Catalog +3 rows
  (INT census delta exact; absolute 269/353).
- Security review: no BLOCKER/HIGH; 2 MEDIUM + 5 LOW.
  AuthZ/tenancy/SQLi/CAS/honesty clean. Correctness:
  COMPLIANT, same F1 MEDIUM + LOWs; D22-1/D22-3 ratified
  as built by the reviewer.
- Gap-fix fixed both MEDIUM groups at root cause,
  mutation-proved both directions:
  - F1 board-arm atomicity: NEW
    `create_board_chat_publication` op — existing-key
    check + comment insert + publication insert + activity
    in ONE serialized transaction; duplicates write no
    comment/activity; failures roll back all writes
    (also resolves the swallowed-audit LOW for this arm).
  - F2 staging payload projection: `project_publication_text`
    (hidden-block strip, URL sanitization, credential
    redaction, broadcast neutralization) at BOTH arms;
    issue comments still store verbatim (upstream parity).
    Coordinator RATIFIED projected payload over pin-3
    shorthand `{"text": <body>}` (contract §13).
- D2 heartbeat runtime guard = NONE this phase, by
  SEQUENCING not infeasibility (V-diff correction in
  contract §13): V2 pinned a bounded no-migration slice
  (agent-env `user_secret_ref` resolution in `run_once`
  on landed 0045 primitives). Deferred to pair with
  route declaration-sync writers; queued Phase 23.

## Coordinator rulings recorded

- D22-1 dispatch deferred string/placement RATIFIED.
- D22-2 batch-head semantics verbatim RATIFIED.
- D22-3 attachment pre-write 422 RATIFIED (upstream 409
  receipt `chat_board_send_attachments_already_bound`
  deliberately not ported).
- D22-4 `fileTransfer` 422 refusal RATIFIED.
- D22-5 gates (board-only create/replay/resolve;
  board-or-assigned status; `tools:manage_connections`
  not faked) RATIFIED.
- D22-6 explicit-mode 422 RATIFIED.
- D22-7 D2=NONE RATIFIED as sequencing (see above);
  §7/§12 architect wording corrected in §13.
- F6 `local-board` author fallback RATIFIED loud (§10
  BLOCKED trigger discharged; house precedent severity).
- Projected payload at staging RATIFIED (upstream bodies
  govern over pin shorthand).

## Residuals carried loud (LOW)

- F3 comment-arm key returns cross-scope row (upstream-
  verbatim key; same company/endpoint, board-only,
  misleading head, no tenant leak).
- F4 validator laxity: `fileTransfer.phase` any-non-empty
  accepted before D22-4 refusal; `attachmentIds: null`
  tolerated as absent (both zero-write 422s).
- F7 `conversation_id` parsed after board gate (403 vs
  404 for agents on malformed ids; no oracle).
- F2 port divergences: upstream length-limit throws not
  ported; interior-whitespace URLs stricter; credential
  marker mix (`***REDACTED***` vs `[REDACTED]`); PG
  advisory-lock branch live-unproven.
- Carried: X16-9, W15-1/4/5, Y17-7, D1 (both senses),
  resolve-from-comment Blockers A–D.

## Deferred loud (never fake success)

live dispatch/worker (no `published` producible);
chat providers ingress remainder + 48-8 mgmt routes
(V3 census: resources/principals/identity-links are the
next bounded foundation slice, 0047 candidate);
Teams transfers/attachments receipts; transport
splitting + internal producers; heartbeat runtime guard
+ route sync writers (Phase 23 candidate pair); skills
legacy import family; OAuth-AS (owner decision);
Postgres live proof 0006–0046.

## Counts

1158 → 1183 enumerated (+25: phase22_store 8 incl. 2
gap-fix, routes_chat_publications 12 incl. 3 gap-fix,
5 inline projection units; flips net 0). Coordinator
gates: fmt clean; full workspace 1183 passed / 0 failed
(69 suites); clippy clean; audit 0 vulnerabilities
(1 allowed chrono); both smokes PASS; scenarios 10/10 at
0.1.24. Catalog 269/353 (+3/+3, INT census). Inventory
§19 appended at EOF (B20-style corrections for gap-fix
atomicity/projection + D2 sequencing noted in §13).

Known flakes unchanged (isolated-green): adapters
gemini probe load flake; ETXTBSY spawn class (none
observed this run).
