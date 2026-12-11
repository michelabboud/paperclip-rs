# Phase 26 review — log sweep + chat lifecycle (checkpoint/0.1.28)

Date: 2026-12-09. Base: `checkpoint/0.1.27` (1262 tests enumerated).
Result: **1287 tests enumerated** (coordinator `--list` verified;
full workspace run 1287 passed / 0 failed — the known gemini
flake did not fire). Migration 0049 added (through 0049), +2
routes (catalog 279 paths / 364 ops), zero new dependencies.

Workflow: 11 agents (2 verify, architect, L1, DB, C1, INT,
security + correctness reviews, gap-fix, synthesis). Reviews
ran as independent session-model lanes (muse-wonder ids still
not in this session's catalog — Phase-21…25 precedent). INT
applied one disclosed semantics-preserving clippy let-chain
fix; coordinator gates re-verified the final tree.

## Slice verdicts

- L1 log-redaction sweep — PASS exact. `request_log_uri`
  drops `{token, code}` query pairs on all paths
  (percent-decoded, ASCII-lowercased key match,
  comparison-only — closes the `%74oken` encoding trick);
  all-dropped ⇒ bare path; non-secret pairs byte-verbatim
  in order; identity-preview + live-events keep the
  stricter Phase-23 path-only form. The cli-auth poll
  `?token=` — the live leak — is now covered, as is the
  board-claim `code`. Phase-23 token-log carry discharged.
  Path-segment secrets stay query-only scope, deferred loud.
- C1 chat endpoint lifecycle — PASS subset {finish,
  test-status}. Narrow 0049 (`test_started_at` only) + one
  read op (`earliest_qualifying_chat_delivery_at`) admitted
  pre-lane (E26-5). `POST /{id}/finish`: load →
  board-or-assigned → signed-in board user (400) → status
  409 → provider verify gates (409/403 verbatim) → one write
  (active/complete, clears test stamp). `GET
  /{id}/test-status`: read guard + signed-in check,
  `Cache-Control: no-store`, deliveries-only
  `{messageReceivedAt}`. Configure stamps `test_started_at`.
  POST test (published-join unreachable) and GET activity
  (6/8 sources absent) ABSENT-FEASIBLE deferred loud;
  actions resolve / deliveries replay / provider-work retry
  / photon / test-message / oauth callbacks / agentmail +
  public webhooks unchanged deferred.

## Reviews

Both lanes COMPLIANT — no BLOCKER, no MEDIUM. Gap-fix
correctly no-op (zero code changed). Coordinator ratified:
E26-5 narrow 0049, E26-6 dropped finish divergences
(lease, CAS/superseded, GitHub checks, principal re-lock,
tool_connections, notifications, setup_completed log;
test-status chatActions term), and the 48→49
migration-ledger flips (phase13_store, store, phase19_store
— same class as E24-11).

## Carried LOWs (loud, deferred)

Inherited company-UUID echo in `load_endpoint` 404 bodies
(pre-existing on GET/PATCH/setup; low-sensitivity);
inert `;`/second-`?` pseudo-params survive in log text
(no handler accepts them as credentials — dangerous
direction covered); path-segment secrets log verbatim
(E26-2 query-only scope); `earliest_qualifying_chat_
delivery_at` omits upstream companyId filter and
`linked_principal_ids` omits the companyMemberships inner
join (both pinned signatures E26-5/E26-6 — fixing needs an
amendment, recorded not silently widened); trailing empty
query segment logs `/x?` (cosmetic). Standing: provenance
half (E25-2), shared-tx (E24-2/E25-11), connection arm
(E24-8), Blockers A–D, D1, D6, OAuth-AS, PG proof
0006–0049, skills remote arms (SSRF).

## Coordinator gates (0.1.28)

fmt `--check` clean; enumeration exactly 1287; full workspace
1287 passed / 0 failed (gemini flake absent; isolated rerun
green in INT); clippy `-D warnings` clean; audit 0
vulnerabilities (1 allowed chrono RUSTSEC-2026-0543); zero
dependency changes (Cargo.lock version-only); both smokes
PASS; scenarios 10/10.

Dispositions: contract §13. Inventory: §23 addendum. Next:
Phase 27 — smaller chunk per BACKLOG.
