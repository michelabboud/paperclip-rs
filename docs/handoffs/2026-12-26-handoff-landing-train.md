# Handoff 2026-12-26: slices wait in a row and land from the front

For whoever takes over the migration of paperclip to Rust. `HANDOFF.md` says what
is landed; this says what is under way and how to go on.

## State

- Main lane: `lane/w2-42-recovery-actions`, landed up to P106 (ed8c2a9), migration
  0185. All tests on GitHub pass but the 7 ledger pins of 0074 in `store-2`, which
  nobody changes without Michel's word, and a test of Grok whose fix is in P111.
- Lanes on top, each holding all before it. All are pushed.

| Lane | What | Review | Tests |
|---|---|---|---|
| `lane/p107-chats` (ba758e4) | people and agents start chats | accepted | run with P110 |
| `lane/p108-adapters` (5a3396e) | adapters can be switched off; migration 0186 | accepted | run with P110 |
| `lane/p109-task-labels` (f7f1b73) | labels of tasks | accepted | run with P110 |
| `lane/p110-who-unblocks` (b72a5f9) | a blocked task says who unblocks it; migration 0187 | accepted | run |
| `lane/p111-new-tasks` (297c6d6) | a new task brings its plan and is made once; migration 0188 | accepted | run with P112 |
| `lane/p112-project-tools` (d366cf9) | agents get tools for projects and new tasks; migration 0189 | open | run |

- Nothing runs on this machine for it. Work trees: only the main folder.

## Go on, in this order

1. P101 to P106: landed.
2. P107 to P110: land them when the tests of the P110 tip show only the 7 pins and
   the test of Grok.
3. P112: settle its review, then land P111 and P112.
4. Then the addresses that are still missing. In rough order: pools of
   AI accounts (4), traces of single calls (6), the
   goal of a runner (2), sign-in sessions of adapters (11), workload identity with
   the AWS connector (4). Wave 5: channels of Slack, GitHub and Photon (35), email
   (14), voice (15), environments (13), browser use (9), Slack tools (7),
   Tailscale (7), smoke lab (15) and smaller ones.
5. Last: about 10 scenarios on Rust and on TS, compared in a report.

## How a slice goes

1. Read the TS source at d3d362864e, write a short plan in `docs/plans/parity/`
   (what, addresses, threats, decisions marked as different from TS), build, format.
2. Migrations: the `.sql`, its line in `crates/paperclip-db/src/lib.rs`, the pin in
   `tests/phase13_store.rs` with the count. The next number is 0190.
3. Fetch, look for new branches, push the lane. GitHub compiles and tests; this
   machine is mostly too busy. Small parts can be tried in a scratch crate.
4. A deep review by a fresh session on the commit, reading git objects only. What
   blocks is fixed and looked at again before anything lands.
5. Land with `git merge --no-ff` into the main lane. `crates` and `.github` must be
   the same as at the tip that was tested. Then `HANDOFF.md`, `PROGRESS.md`,
   `PLAN.md` and the plans, as `[skip ci]`, and the main lane goes into the newest.

## Know this

- The store in tests has one connection: whoever uses the pool while holding a
  transaction waits for ever.
- Helpers in `impl World` of tests share one name space in the whole server crate.
- GitHub's clippy covers the db and server crates with `-D warnings`.
- `git stash@{0}` is an old try at storage (E4b). It is superseded.
- Open security gaps are not in this repository. They are in the private notes of
  the session, for Michel.

## Waits for Michel's word

- May the 7 old tests expect the current migration number?
- Should runs of an agent stop getting personal secrets when somebody else changed
  its settings, until the owner approves?
- Who may name the person a routine works for: only that person and admins?
- May votes on the work of agents be sent anywhere, and where?
- Should tasks and queued runs of somebody who left wait until another one takes
  them over?
- Closing the records of removed work trees that hexe still lists.
