# Phase 44 review: issue tree control (checkpoint/0.1.47)

Date: 2026-12-13. Base: `checkpoint/0.1.46`. Dev mode: none recorded for this repository.
Scope: pause, resume, cancel and restore for an issue and everything below it, and the ownership of running work.
Migration 0059, six new routes, no new dependency.
Contract: `docs/plans/2026-12-13-phase44-tree-control-contract.md`. Decision: `docs/adr/0002-execution-lease.md`.

## Who did what

| Work | By |
|---|---|
| First version and every fix round | `gpt-6.2-sol` xhigh, via hexe |
| Deep reviews, rounds 1 and 2 | `gpt-6.2-sol` xhigh, fresh sessions, via hexe |
| Review of the lease design (round 3) and of its fixes (round 4) | Claude Opus 5.5 xhigh, fresh sessions, via hexe |
| Validation of findings against source, the retake fix, merges, gates | Claude Opus 5.5 |

## Rounds 1 and 2: proof that processes had exited

Round 1 listed 16 points, grouped into ten fixes: checkouts released while a process still ran, private references in
hold history and in conflict answers, pause checks missed just before a command starts, lost resumes after a reply,
stale confirmation cards, cancellation from another server, and an unindexed settlement query. All ten were fixed.

Round 2 returned BLOCK with eleven findings. Ten came from one idea: releasing a checkout only after the operating
system proved that every process had exited. That could release too early (R1, R2), never release (R3, R7), stall other
database writers (R8), lose results that had already been parsed (R9) and break ordinary runs that leave a background
helper (R10). R5, R6 and R11 were errors in resume and claim rules. R4 concerned code outside this phase and is tracked
separately.

The design was replaced by a lease (see the decision record). R1 to R3 and R5 to R11 were closed by that change or
fixed with it.

## Round 3: the lease

Verdict: PASS WITH FINDINGS. Every finding was confirmed against source.

| ID | Severity | Finding | Disposition |
|---|---|---|---|
| F1 | MEDIUM | One failed status read cancelled a healthy run | fixed: logged and read again; the lease bounds a real outage |
| F2 | MEDIUM | A failed admission left the run and its checkout stuck for about an hour | fixed: the run fails and the checkout is free at once |
| F3 | MEDIUM | After a crash, a leftover helper or a reused process number could delay recovery without limit | fixed: only the same leader, matched by start time, delays it; the delay is logged |
| F4 | LOW | The cost of a run was dropped when its settlement was refused | fixed |
| F5 | LOW | An agent could not release its own issue during its run | fixed as upstream allows it; other runs still wait until that run ends |
| F6 | LOW | Viewers got 404 instead of 403 on tree changes | fixed |
| F7 | LOW | Force-release can overlap the running job | documented; upstream behaves the same |
| F8 | LOW | Server shutdown looked like an operator cancel and had no time limit | fixed: own reason, 135-second limit, second signal exits |
| F9 | LOW | After an adapter panic only the first process was stopped | fixed: the whole group |
| F10 | LOW | Missing tests for lease loss, shutdown and failed admission | added |
| F11 | NIT | Leftover code and an unclear reason text | fixed |

While validating F5, the coordinator found that the run could not take its own released issue back. Fixed, with a test
that failed first.

## Round 4: the fixes

Verdict: BLOCK, at `3415117`. The fixes of round 3 held, except that F2 and F8 were incomplete. All five findings were
confirmed against source.

| ID | Severity | Finding | Disposition |
|---|---|---|---|
| P44-1 | HIGH | One Ctrl-C on `paperclipai run` reached the server twice, from the terminal and from the command-line tool. The server took the copy for a second request, exited at once and left agents running. 17 of 18 trials; never in 0.1.46 | fixed: a repeat within two seconds is the same request |
| P44-2 | MEDIUM | A forced exit left agents running | fixed: their process groups are killed first |
| P44-3 | LOW | Checking out an issue that a live run had released answered "claimed concurrently" | fixed: the message names the real cause |
| P44-4 | LOW | The runbook allowed 90 seconds for a stop; the server may take 135 | fixed |
| P44-5 | LOW | A failed admission was recorded with one attempt only | fixed: bounded retry, as for normal results |

The full test suite had passed on this commit. It had no test that stopped the server the way a person does, through the
command-line tool in a terminal. One was added (`crates/paperclip-server/tests/cli_shutdown.rs`): it failed in 3 of 3 runs
with the fix switched off and passed in 5 of 5 with it. It needs both built binaries, so it is marked ignored and runs as
its own step.

The coordinator reviewed these last fixes line by line. They did not get another separate review session.

## Found by the release checks: overlapping SQLite writes

The live scenarios failed once after the round 4 fixes, with a server error. Repeated runs failed in 5 of 15 on the
candidate (`8379207`) and in 3 of 15 on `checkpoint/0.1.46`, so the defect is older than this phase. The difference
between the two counts is too small to say whether this phase made it more frequent.

Cause: a transaction that reads first and writes later cannot wait for another writer in SQLite. It fails at once with
"database is locked", whatever the busy timeout. Most write transactions in the store had this shape. A second effect was
confirmed in two saved databases: when the error hit between claiming a run and its lease, the run stayed `running` with
no owner and held back the agent's next run for up to an hour.

Fix: every transaction that can write now takes the SQLite write lock before its first read (`Store::begin_write`), and a
clippy rule flags new transactions that do not. Every error between claiming a run and its lease now settles the run.
While converting `update_agent`, the lane found that two overlapping partial edits of an agent could overwrite each
other; that is fixed too. The seven new regressions were seen to fail first.

The coordinator reviewed this change line by line and made one change to it: where a filesystem cannot provide SQLite's
write-ahead log, the server warns and continues, as before, instead of refusing to start. There was no separate review
session.

One test also failed, `expired_ticket_closes_at_hello`. The host's clock stepped back 1.1 seconds every 31 seconds, and
the test waited exactly that long for a ticket to expire. The test now waits longer; the server code is unchanged.

## Gates

On the released code:

| Check | Result |
|---|---|
| Workspace tests | 1884 passed, 0 failed, 2 ignored (a helper for the signal tests, and the Ctrl-C test below) |
| Real Ctrl-C test, run on its own | 3 of 3 passed |
| Clippy with warnings as errors, formatting | clean |
| `cargo audit` | 0 vulnerabilities, 1 allowed notice (RUSTSEC-2026-0543, chrono unmaintained) |
| Both live startup checks | passed |
| Live scenarios | 10 of 10 in each of 20 runs, no server error logged |

## Not covered

- PostgreSQL: not run (see BACKLOG).
- A real container restart, a suspended machine, and a process stuck in the kernel: reasoned from the code only.
- Remote agent providers that ignore a stop request (see BACKLOG).
