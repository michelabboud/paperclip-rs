# Phase 27 review — path log redaction + provenance (checkpoint/0.1.29)

Date: 2026-12-09. Base: `checkpoint/0.1.28` (1287 tests enumerated).
Result: **1298 tests enumerated** (coordinator `--list` verified;
full workspace run 1298 passed / 0 failed). Migration 0050
added (through 0050), zero new routes (catalog unchanged
279/364), zero new dependencies.

Workflow: 11 agents (2 verify, architect, DB, L2, SRV-P1,
INT, security + correctness reviews, gap-fix, synthesis).
Reviews ran as independent session-model lanes (muse-wonder
ids still not in this session's catalog — Phase-21…26
precedent).

## Slice verdicts

- L2 path-segment log redaction — PASS exact (E27-1).
  `request_log_uri` drops the secret segment on exactly six
  templates: `/api/board-claim/{seg}` (+`/claim`) and
  `/api/invites/{seg}` (+`/accept`, `/onboarding`,
  `/onboarding.txt`). Method-blind exact-template matching
  on the raw path; position-only pinning was rejected
  because it would swallow UUID segments
  (`companies/{cid}`, `invites/{inviteId}/revoke`). Query
  redaction composes unchanged. Non-canonical and deeper
  shapes stay verbatim by pin (404-only shapes in axum's
  raw-path matching).
- P1 skills provenance substrate + gate — PASS
  divergent-bounded (E27-2/E27-4/E27-6/E27-7). Migration
  0050: `access_source_id` (no FK) + `company_skill_sources`
  + `project_skill_sources`; upstream partial uniques and
  producer columns omitted loud (E27-5). Two read ops +
  `accessSourceId` projection (10 feeders widened). Gate
  provenance scan after approved-roots: three protected
  roots shipped with no omissions (`__versions__/<id>`,
  `__runtime__/<buildSkillRuntimeName>`, locator dir for
  local_path/catalog), canonicalize-skip-on-error,
  both-direction component overlap, first-overlap-wins.
  Surface order per the upstream body (E27-2 corrected the
  contract's hedge): invisible ⇒ 404 `Skill not found`;
  visible ⇒ 422 provenance verbatim. Board visibility bound:
  same-company `company`-scope visible; project/orphan/
  cross-company invisible fail-closed. No producers
  (E27-3): the column stays NULL in production until a
  later slice grants sources; `project_skill_sources`
  unread this phase. E25-2 discharged for gate+substrate.

## Reviews

Both lanes COMPLIANT — no BLOCKER, no MEDIUM. Gap-fix made
zero edits: every finding is LOW, and four would contradict
§12 pins (correctly stopped for amendment, not touched).

## Carried LOWs (loud, deferred)

Non-canonical shapes (trailing slash, double-slash,
dot-segments, encoded/case variants) log the credential
verbatim — bounded to 404-only shapes; advertised
unregistered `/api/invites/{token}/skills/index` logs the
token (MUST gain a seventh template if that route is ever
registered — flagged loud); NULL `source_type` skips the
locator root (unreachable without producers);
canonicalize-failing roots skipped (fail-closed);
unsanitized slug in the runtime root (false-deny only);
`/`-canonicalizing root over-denies; `fork_skill_db_only`
omits `access_source_id` (latent until producers);
hashed runtime-name branch lacks an end-to-end test;
case-sensitive TEXT visibility compare and `to_string_lossy`
root skip (both fail-closed). Standing: decideReads
visibility, producers, shared-tx (E24-2/E25-11), connection
arm (E24-8), Blockers A–D, D1, D6, OAuth-AS, PG proof
0006–0050, skills remote arms (SSRF).

## Coordinator gates (0.1.29)

fmt `--check` clean; enumeration exactly 1298; full workspace
1298 passed / 0 failed (gemini flake absent); clippy
`-D warnings` clean; audit 0 vulnerabilities (1 allowed
chrono RUSTSEC-2026-0543); zero dependency changes
(Cargo.lock version-only); both smokes PASS; scenarios 10/10.

Dispositions: contract §13. Inventory: §24 addendum. Next:
Phase 28 — smaller chunk per BACKLOG.
