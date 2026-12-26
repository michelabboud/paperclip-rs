# Handoff 2026-12-26: slices wait in a row and land from the front

For whoever takes over the migration of paperclip to Rust. `HANDOFF.md` says what
is landed; this says what is under way and how to go on.

## State

- Main lane: `lane/w2-42-recovery-actions`, landed up to P121 and P123 (85082b3), migration 0195.
  All tests on GitHub pass but the 7 ledger pins of 0074 in `store-2`, which nobody
  changes without Michel's word.
- Lanes on top. All are pushed.

| Lane | What | Review | Tests |
|---|---|---|---|
| `lane/p122-slack-writing` | agents write in Slack, held by the rules for tools; migration 0196 | accepted | run |
| `lane/p124-approved-actions` | what a person approved is done (on top of P122) | accepted | run |
| `lane/p126-tool-servers` | calls to connected apps really happen (on top of P124); migration 0197 | accepted | run |
| `lane/p128-connect-apps` | connecting an app saves what a call needs (on top of P126) | running | run |
| `lane/p127-assigned-tools` | runs of agents get the tools of the apps they were given (on top of P128) | running | run |
| `lane/p129-app-sign-in` | signing in to an app on its own page works for all apps and is renewed (on top of P127) | not yet | run |

- Nothing runs on this machine for it. Work trees: the main folder (P128), and
  `main-lane` and `p126` in `~/projects/paperclip-rs_lanes`, each locked with its owner.

## Go on, in this order

1. P101 to P121 and P123: landed.
2. P122 and P124: land each once its tests show only the 7 pins and its review
   accepts it.
3. Then P126 calls to tool servers outside really work, P128 connecting such an app saves
   what a call needs, P127 agents' runs get the tools of the company, P125 files, canvases
   and lists of Slack.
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
   `tests/phase13_store.rs` with the count. The next number is 0198 (0196 and 0197 wait in lanes).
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
