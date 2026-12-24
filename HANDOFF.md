# HANDOFF: paperclip-rs migration (updated 2026-12-24)

Goal: finish all Rust migration tasks. Branch
lane/w2-42-recovery-actions. TS original, read-only:
~/projects/paperclip at d3d362864e.

## Where we are

- W5-20 AI connections: closed. S1 to S4 and their review fixes are
  on this lane (last: 66b1480), reviews accepted, CI green.
- W2-17 task privacy, plan docs/plans/parity/w2-17-task-privacy.md:
  done. S1 to S5 are landed, each after an accepted deep review. What
  is left over is in BACKLOG.md.
- P10 routine history and trigger edits: S1 to S5a landed. S5b and S5c
  (schedules, activity gates) landed at ceed16f; S5d
  (environment variables) is in review. All on lane/p10-routine-history.
- CI on this lane now runs all server and db tests. Its only failures
  are 7 of the 0074 ledger pins below.

## Next frontier

Sources: docs/plans/parity/wave-{2,4,5}-split.md and the residuals in
each plan's build record. Running: P10 S5 on lane/p10-routine-history, plan
docs/plans/parity/p10-routine-history.md. Next: P12 project workspaces, plan
docs/plans/parity/p12-project-workspaces.md. Then P16 (no plan file), W2-34
and W2-40 partials, then the W4 cluster (w4-02/w4-03 plans exist;
w4-30/35/36/37 need plans), deferred b/c slices, remaining wave 5
(W5-01..19, W5-21, W5-22; W5-01, W5-07 and W5-19 have no
prerequisites). FINAL PHASE (user-mandated): about 10 scenarios,
simple to complex, run on Rust AND TS (install node modules in
~/projects/paperclip), compared in a full report; TS failures must be
genuine semantics, not technicalities. Coordinator ESCALATE items: the
8 stale 0074 ledger pins (store.rs, phase19/27/31/32/36/37/44_store.rs,
NEVER edit without ESCALATE), and landing tags.

## Who does the work

Since 2026-12-23 Claude sessions develop, test and fix directly: Ari
has no tokens until about 12-27, so no new hexe ari-* runs. No Fable
without Michel's consent. Deep reviews: a fresh Opus 5.5 at xhigh.
Security-floor work gets a deep review per slice, on a commit SHA,
before the next slice builds on it.

## Standing constraints

- Destructive actions only as authorized hygiene: own, idle,
  regenerable, one directory at a time, after the checks.
- Ports only via troll (3100 paperclip-rs, 10000 ui).
- Never foreign databases: temp PAPERCLIP_HOME or in-memory SQLite.
- Cargo: CARGO_INCREMENTAL=0 CARGO_PROFILE_DEV_DEBUG=0
  CARGO_PROFILE_TEST_DEBUG=0, -j 8, -p <crate>, --test-threads=4.
  Heavy steps only below load 25 and with 20 GB free. When the host
  stays busy, CI runs the same fmt and clippy gates on every push to
  lane/**.
- New test modules need their own line in .github/workflows/ci.yml,
  in the job they belong to (lint, store, server-unit, server-routes).
- Commit and push every landing.
- Migrations: 3 edits only (.sql, MIGRATIONS in
  crates/paperclip-db/src/lib.rs, the phase13_store.rs pin). Latest is
  0114 (on lane/p10-routine-history).
- /mnt/d is off-limits. /tmp/paperclip-* may belong to other sessions.
- The repo is public: open security gaps are kept outside the tree.
