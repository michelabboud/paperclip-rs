# Access release review (checkpoint/0.1.46)

Date: 2026-12-13. Base: `checkpoint/0.1.45`. Dev mode: none recorded for this repository.
Scope: who may do what with board keys, agent keys, command-line logins, plugins, approvals and joins.
Migration 0058 landed. No new route and no new dependency.

## Who did what

| Work | By |
|---|---|
| First version and the two fix rounds | `gpt-6.2-sol` xhigh, via hexe |
| Deep review, round 1 | `gpt-6.2-sol` xhigh, fresh session, via hexe. Verdict: BLOCK, 12 findings |
| Blind review, round 1 | `gpt-6-luna` max, via hexe. Verdict: BLOCK, 3 findings, all overlapping except the signed-out lookup difference |
| Deep review, round 2 | Claude Opus 5.5 xhigh, fresh session, via hexe. Verdict: BLOCK, 12 findings |
| Validation of every finding against source, one extra fix (R-13), merge, gates | Claude Opus 5.5 |

Round 2 was first sent to `gpt-6.2-sol`. The provider stopped it with a `cyber_policy` refusal before it reported
anything. The brief was not reworded to get past the filter; the same brief went to Claude Opus 5.5.

## Round 1

| ID | Finding | Disposition |
|---|---|---|
| CA-01 | A budget approval could name an agent of another company, and approving it resumed that agent | fixed |
| CA-02 | Any signed-in user could manage instance plugins | fixed; plugin screens corrected in R-07 |
| CA-03 | Restricted board keys could list, mint and revoke agent keys | fixed; the join route closed in R-05 |
| CA-04 | A wider company-access rule | deferred: it needs a data backfill first |
| CA-05 | Queued project adoption kept authority its requester had lost | fixed: rechecked by the worker |
| CA-06 | Identity links and human invites accepted API keys | fixed: browser session required |
| CA-07 | The first-administrator fallback accepted an API key | fixed |
| CA-08 | Keys could be issued that outlived or exceeded their owner's access | fixed; see R-01, R-02, R-04 |
| CA-09 | Different answers for foreign and missing records | fixed; the remaining fields closed in R-06 |
| CA-10 | Public command-line login challenges checked the company before sign-in; key claim revealed state before the secret was proved | fixed |
| CA-11 | Quadratic work in the issue-reference scanner on inline code | fixed: linear |
| CA-12 | Issue references after certain Unicode characters were lost | fixed |

## Round 2

| ID | Severity | Finding | Disposition |
|---|---|---|---|
| R-01 | HIGH | Upgrading disabled live keys of an administrator with no membership record | fixed: migration 0058 adds the missing owner membership |
| R-02 | HIGH | Approving a join could issue a key that never worked and use up its secret | fixed: checked at approval and again before the secret is consumed |
| R-03 | MEDIUM | Agents paused for budget before the upgrade never resumed | fixed: migration 0058 restores the marker |
| R-04 | MEDIUM | Administrator command-line login failed when a company was configured | fixed: the company is a hint, as upstream |
| R-05 | MEDIUM | A restricted board key could obtain an agent key by approving a join | fixed. Stricter than upstream |
| R-06 | LOW/MEDIUM | Four more lookups answered differently for foreign and missing records; secrets accepted another company's vault id | fixed |
| R-07 | LOW/MEDIUM | Plugin screens required an instance administrator | fixed: organization access, as upstream |
| R-08 | LOW | The key check scanned the membership table | fixed: indexed lookup |
| R-09 | LOW | Run tokens skipped the responsible-user check | fixed for runs that name a user; none do yet |
| R-10 | LOW | A budget approval without a requesting agent was refused | fixed |
| R-11 | LOW | An unchanged status edit erased the budget marker | fixed |
| R-12 | LOW | No release notes | this release |
| R-13 | MEDIUM | Found while validating R-02: an agent approving a join from a heartbeat run carries the placeholder `unknown` as its responsible user, which would have been stamped on the new key | fixed: treated as absent |

Each behaviour fix has a regression test that was seen to fail first.

## Not covered

- A refused request against a running instance plugin: the gate is unit-tested, not exercised with a live worker.
- PostgreSQL: not run (see BACKLOG).
- Agent keys that 0.1.45 issued through a join approved by an agent stay refused; they name the agent, not a person.

## Gates (coordinator, final tree)

All on `51eac45`; the release commit after it changes documents only.

- Workspace tests: 1,782 passed, 0 failed, 0 ignored, including the tests that open sockets.
- `cargo clippy --workspace --all-targets -- -D warnings`: clean. `cargo fmt --all --check`: clean.
- `cargo audit`: 0 vulnerabilities, 1 allowed warning (RUSTSEC-2026-0543, chrono, unmaintained).
- Live, on the built binaries: both smoke scripts pass; `scenarios/pc-scenarios.py` 10/10.
