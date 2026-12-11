# Phase 23 review — chat foundation + heartbeat guard (checkpoint/0.1.25)

Date: 2026-12-09. Base: `checkpoint/0.1.24` (1183 tests enumerated).
Result: **1213 tests enumerated** (coordinator `--list` verified;
full workspace run 1213 passed / 0 failed). Migration 0047
added (through 0047), +8 routes on 7 paths (catalog 276 paths /
361 ops), zero new dependencies.

Workflow: verify/architect/DB/server/INT + security and
correctness reviews + gap-fix + synthesis (session-model lanes;
muse-wonder ids still not in this session's catalog — inherited
per Phase-21/22 precedent). INT landed 1210 green pre-gap-fix
(one gemini probe flake, isolated-green); gap-fix added 3 tests
for the 1213 final.

## Slice verdicts

- E1 chat foundation — PASS post-gap-fix. Migration
  `0047_chat_foundation.sql` (chat_endpoint_resources,
  chat_external_principals, chat_identity_links TEXT mirrors +
  deliveries.principal_id) + 12 store ops + 8 routes:
  GET/PUT resources (direct_message excluded; PUT netting with
  foreign-id 422 + unavailable-enable 409 verbatim), GET
  principals, POST link-intent (sha256-hex token, TTL 300..86400
  default 1800), DELETE link, POST confirm, POST
  request-access (registered loud 403), GET preview. Principals
  upserted at ingress on (company, provider, account ?? unknown,
  external_id); delivery stamped. Links NOT consulted at
  ingress — deferred loud; comments stay low-trust
  guest-authored. Slack chat_actions effects ABSENT
  (lastConnectAt null, selfService false); reconciliation,
  defaults normalization, provider-enabled gate ABSENT-FEASIBLE
  deferred loud.
- E2 heartbeat guard — PASS, guard-only. `resolve_user_secret_env`
  in `run_once` resolves agent.env user_secret_ref entries on
  0045 declarations: definition-active, responsible, declaration
  tuple, owner value, latest-only decrypt; upstream failure
  strings/codes verbatim (incl. widened `definition_inactive` /
  `binding_invalid`); optional omits, required fails the run;
  one access event per attempt. Route declaration-sync writers
  ABSENT-FEASIBLE deferred loud to Phase 24 — the sync op stays
  test-seeded only (B21-7 stands). Hand-written required refs
  now fail closed (upstream parity).

## Reviews and gap-fix

- Security review: 1 MEDIUM — preview `?token=` leaked into
  request logs via TraceLayer. Correctness review: 1 MEDIUM —
  confirm different-user conflict unreachable on the
  same-endpoint path (pin-2(i) text gap).
- Gap-fix fixed both at root, both mutation-proved: (1)
  `request_log_uri` logs path-only for the preview route (+2
  unit tests); (2) confirm cross-endpoint different-user check
  at route layer via new
  `list_linked_identity_links_for_principal` AND re-checked in
  the CAS op (+R11). Coordinator ratified the INT
  ownership-bound breach (log fix site) as minimal and correct.
- Ratified as built: local-implicit board 401 on
  confirm/preview/request-access (contract-pinned; upstream
  local-mode divergence loud); confirm-replay 422 pin-3
  reading; preview inactive-endpoint uniform 404 (fail-closed
  extension). DB micro-deviations ratified (token_hash CAS
  param, company-match Conflict, scoped intent validation,
  named links unique index, plain ORDER BY).

## Carried LOWs (loud, deferred)

Correctness LOW-1..6: account-equality lookup reimposed over
`unknown` canonicalization; request-access 403 without lookup;
providerAccountLabel = account id; expiresInSeconds null →
default; guard parse path untested + extra widened codes;
unnamed `*_external_uq` indexes. Security LOWs: ingress
principal squat (kind/is_bot poisoned for the future
consulted-links slice — inherits at authorization time);
principals email fallback to agent actor; executionDefaults
cross-company projectId verbatim; confirm validity oracle
(upstream parity); PG advisory lock-key mismatch
create-vs-confirm; heartbeat raw store errors into run.error;
optional-ref downgrade (parity). Gap-fix own observation:
other token-bearing paths (invite GETs, cli-auth poll) still
log the full URI — future log-redaction sweep candidate.

## Coordinator gates (0.1.25)

fmt `--check` clean; enumeration exactly 1213; full workspace
1213 passed / 0 failed; clippy `-D warnings` clean; audit 0
vulnerabilities (1 allowed chrono RUSTSEC-2026-0543); zero
dependency changes (Cargo.lock version-only, 5 workspace
crates); both smokes PASS; scenarios 10/10.

Dispositions: contract §13. Inventory: §20 addendum. Next:
Phase 24 — declaration sync writers + skills legacy import
(0048 candidate; URL arm behind owner SSRF decision).
