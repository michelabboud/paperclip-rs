# Phase 33 review — worker trigger + connection reads (checkpoint/0.1.35)

Date: 2026-12-11. Base: `checkpoint/0.1.34` (1344 tests enumerated).
Result: **1363 tests enumerated** (coordinator `--list` verified;
full workspace run 1363 passed / 0 failed). No migration
(through 0052), +2 routes (catalog 285 paths / 370 ops recounted
exact), zero new dependencies.

Workflow: 13 agents (6 research, architect, DB, SRV-W, SRV-C,
security + correctness reviews, synthesis). DB lane ran alone
first; SRV-W and SRV-C were sequentialized by lane map despite
disjoint files. Reviews are independent session-model lanes
(muse-wonder ids still not in this session's catalog). Gap-fix
lane was skipped by a workflow-script data-read miss (review
evidence arrived via result notes; the script's filtered
finding arrays read empty) — coordinator dispositioned inline
and records it loud here.

## Slice verdicts

- W worker trigger — PASS as bounded by §12/§13
  (E33-1…E33-9). Upstream trigger is the delivery-work
  coordinator (deadline + wake + 5s retry, global-10 across
  companies); Rust ships a 5s ticker service mirroring the
  routines pattern instead — coordinator/wake divergence
  recorded loud. The worker op gained: budget + authorize
  callback signature, projects-only stamp guard (Phase-32
  LOW-1 discharged; company-scope reuse links unstamped),
  admit-tx + per-binding txs with E33-8 error rows (LOW-3
  discharged, E32-4d superseded), admit GitHub filter
  (LOW-2 discharged). Closure enforces agent deny,
  missing-setup deny, and `skills.import` policy evaluate
  with verbatim upstream denial messages, policy loaded per
  company per sweep. The platform re-decide arm
  (`project:read` / `skill_config:update` over stored setup
  actors) is BLOCKED — no Rust `decide()` substrate exists.
- C connection reads — PASS as bounded (E33-10…E33-14).
  Store list/get_by_id/count over 0052; board-only
  `GET /api/companies/{companyId}/tools/connections` and
  `GET /api/tool-connections/{connectionId}`; bounded
  6-key projection (id, companyId, credentialRefs,
  credentialSecretRefs, createdAt, updatedAt — refs only,
  never secret values); list envelope
  `{connections, hiddenCount}` with hiddenCount computed
  from the count query. Divergences loud: board-only vs
  upstream agent capability reads, UUID-only get ids,
  Rust-defined `created_at,id` ordering pending the
  untraced upstream service bodies.

## Reviews

Security: no BLOCKER; one MEDIUM — the BLOCKED platform arm
(revoked setup user still processed by the unattended
ticker), bounded to company scope with projects-only stamp,
no cross-company bleed and no Phase-27 visibility
escalation. Correctness rated the same item no-MEDIUM as
contracted divergence and otherwise COMPLIANT
E33-1…E33-14. Coordinator resolution: the MEDIUM stands as
carried risk until the authorization-substrate lane lands;
no upstream worker-parity claim until then. Both reviewers
independently reran targeted suites green (24+5+5) and
verified the +2 catalog delta; coordinator recount exact.

## Carried LOWs (loud, deferred)

(1) GET `/api/tool-connections/{id}` existence oracle for
already-known UUIDs (401/403 vs 404; contract-accepted
house composition). (2) Worker authorizes on the selection
snapshot, not in-tx setup fields (board re-pend race;
same-company only). (3) E33-7 generic StoreError fallback
arm has no direct test (no fault-injection seam; same
UPDATE shape as the tested denial arm). Standing:
authorization substrate (unblocks E33-6 arm + decideReads),
connection CRUD/routes/grants, worker scan/publish/lease/
backoff + coordinator semantics, Blockers A–D, D1, D6,
OAuth-AS, PG proof 0006–0052.

## Coordinator gates (0.1.35)

fmt `--check` clean; enumeration exactly 1363; full workspace
1363 passed / 0 failed; clippy `-D warnings` clean; audit 0
vulnerabilities (1 allowed chrono RUSTSEC-2026-0543); zero
dependency changes (Cargo.lock version-only); catalog
285/370 exact; both smokes PASS; scenarios 10/10.

Disk note: workflow lane builds filled the disk to 422M free
mid-gates (SRV-W clippy hit ENOSPC with no diagnostics). A
pre-gate `cargo clean` freed 34.5G; the test build ran with
`CARGO_INCREMENTAL=0` and all gates went green after.
Standing risk unchanged: scenario/build 500s and linker
failures at very low free disk (see Phase-32 review).

Dispositions: contract §13. Inventory: §30 addendum. Next:
Phase 34 — authorization-substrate lane first (unblocks the
E33-6 arm), then connection CRUD; smaller chunk per BACKLOG.
