# Phase 35 review — decideReads consumers + producers (checkpoint/0.1.37)

Date: 2026-12-11. Base: `checkpoint/0.1.36` (1395 tests enumerated).
Result: **1418 tests enumerated** (coordinator `--list` verified;
full workspace run 1418 passed / 0 failed). No migration
(through 0053), zero new routes (catalog unchanged, 285 paths /
370 ops recounted exact), zero new dependencies.

Workflow: 13 agents (6 research, architect, DB, SRV-V, SRV-P,
security + correctness reviews, synthesis). DB lane ran alone
first; SRV-V absorbed the contract's A-lane substrate (it did
not exist in tree) plus V1/V2 consumers; SRV-P verified zero
edits. Reviews are independent session-model lanes (muse-wonder
ids still not in this session's catalog). Gap-fix was skipped
again by the script's findings-in-notes blind spot — the
synthesis recovered both reviews and the coordinator applied
the named MEDIUM fix inline (below).

## Slice verdicts

- V decideReads consumers — PASS as bounded (E35-1…E35-9).
  `decide_reads` wrapper + batch loader
  (`load_authorization_inputs_for_projects`: shared base,
  500-id chunks, 1:1 order incl duplicates, cross-company →
  None) + `skill_access` service wired into: skills list
  filter, `resolve_skill` choke point (all callers
  actor-threaded), catalog detail + category counts over the
  visible subset only, provenance gate (422 visible / 404
  invisible), sources list + settings (upstream-faithful
  period vs no-period 404s), project-repositories
  readable-skip, activity skill/source arms. Company-scope
  unconditional; projects-scope visible iff any bound
  project passes `project:read`; null `accessSourceId`
  always visible; undefined actor (unrestricted) kept
  distinct from explicit none (denied). E35-5.4 discharged.
- P producers — PARTIAL as bounded (E35-10/E35-11 landed;
  E35-12/E35-13 BLOCKED). Worker producer verified landed.
  Fork retain clone landed in `fork_skill_db_only`: live
  projects-scope origin mints a removed/disabled clone with
  inactive ready snapshot bindings and the fork binds the
  clone; missing/removed/company origins bind verbatim;
  fork-of-fork mints no second clone. Manual create and
  `importFromUrl` remain BLOCKED on the scan/publish/
  entries substrate (contract §8; Remote arm stays loud).
- L loader existence — PASS (E35-14/E35-15).
  `principal_user_exists` gate after LocalImplicit (pinned
  stricter-than-upstream, fail-closed; Phase-34 LOW-1
  discharged); responsible zeroing mirrors upstream
  `user ? membership : null`.

## Reviews

Both reviewers: no BLOCKER. One shared MEDIUM — on UUID-ref
surfaces the absent body (`company skill {id}` store
NotFound) distinguished absent from invisible-restricted
skills, an existence oracle on known UUIDs (upstream absent
is always `Skill not found`). FIXED inline by the
coordinator before close-out: NotFound remapped to
`Skill not found` at the `resolve_skill` UUID arm and the
catalog detail arm; the visibility test now byte-matches an
absent UUID as well. Coordinator also factored the DB lane's
overlay map into a `ProjectVisibilityOverlay` alias
(`clippy::type_complexity` under `-D warnings`); behavior-
identical, phase35_store rerun green. All other reviewer
checks COMPLIANT incl mutation sensitivity (binding-delete
flips list/detail/sources/settings/provenance).

## Carried LOWs (loud, deferred)

Visibility-None pass-through (upstream parity); binding
insert admits a source id with no source row (unreachable —
no hard-delete op); `skill_visibility` None→Unrestricted
fallback (upstream undefined-actor parity, unreachable via
HTTP); `decide_reads` Project-only pin is `debug_assert`
(sole caller builds Project only); activity project entity
arm unfiltered (E35-9 deferral, pre-existing);
`can_read_company` precedence divergence (unreachable via
extractors); activity computes visibility in two lazy loads
(mutation window vs upstream single snapshot); E35-2
empty-batch zero-query pin code-inspected only. Standing:
scan/publish/entries substrate lane, issue/project
read-privacy slice, connection CRUD/routes/grants,
Blockers A–D, D1, D6, OAuth-AS, PG proof 0006–0053.

## Coordinator gates (0.1.37)

fmt `--check` clean; enumeration exactly 1418; full workspace
1418 passed / 0 failed; clippy `-D warnings` clean (after
the alias fix); audit 0 vulnerabilities (1 allowed chrono
RUSTSEC-2026-0543); zero dependency changes (Cargo.lock
version-only); catalog 285/370 exact; both smokes PASS;
scenarios 10/10. Disk: pre-gate `cargo clean` per the
Phase-34 lesson (31G free was borderline) — no ENOSPC this
round.

Dispositions: contract §10. Inventory: §32 addendum. Next:
Phase 36 — scan/publish substrate discovery first (unblocks
E35-12/E35-13), or connection CRUD if discovery shows the
substrate is larger than one chunk; smaller chunk per BACKLOG.
