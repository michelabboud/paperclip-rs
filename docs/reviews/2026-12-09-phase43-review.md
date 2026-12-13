# Phase 43 review: connection grants (checkpoint/0.1.45)

Date: 2026-12-13. Base: `checkpoint/0.1.44`. Dev mode: none recorded for this repository.
Result: all findings closed or recorded with a reason; gates green.
Migration 0057 landed. No new route and no new dependency.

## Who did what

| Work | By |
|---|---|
| Candidate `3d58af7` (migration, resolver arm, worker rows) | muse and agy sessions; agy ran out of tokens during close-out |
| Deep review of the candidate | `gpt-6.2-sol` xhigh, via hexe. Verdict: BLOCK, 10 findings |
| Blind review of the candidate | `gpt-6-luna` max, via hexe. Verdict: PASS WITH FINDINGS, 3 findings |
| Fix lane B (worker, publishing, re-import) | `gpt-6.2-sol` high, via hexe |
| Fix lane A (credential resolution) | tests mostly by `gpt-6.2-sol`; finished by Claude Opus 5.5 |
| Review of the fixes | `gpt-6.2-sol` xhigh, fresh session, via hexe. Verdict: BLOCK, 9 findings (table below) |
| Fixes for that review (`b48b961`) | Claude Opus 5.5 |
| Check of those fixes | `gpt-6.2-sol` xhigh, fresh session, via hexe. Verdict: PASS WITH FINDINGS, 4 test-coverage gaps: two closed, two recorded under Carried |
| Validation of every finding against source, merge, gates | Claude Opus 5.5 |

Lane A changed hands because the provider stopped it with a `cyber_policy` refusal, a false positive on defensive
work. The brief was not reworded to get past the filter.

## Findings

| ID | Severity | Finding | Disposition |
|---|---|---|---|
| P43-01 | HIGH | A personal grant decrypted its secret without checking that the secret's definition was active and declared for the connection | fixed; found by both reviewers |
| P43-02 | HIGH | A project import that had lost its lease still published its source and skills before the lease check | fixed: one transaction |
| P43-03 | HIGH | Re-import rewrote an existing source with import permission only, and could replace the repository identity | fixed |
| P43-04 | MEDIUM | Sources set up by a removed user, or by a terminated, missing or foreign agent, kept refreshing | fixed |
| P43-05 | MEDIUM | A numeric secret version was read as "latest" | fixed |
| P43-06 | MEDIUM | The store's `?` bind markers do not work on PostgreSQL. Predates this phase and affects the whole store | BACKLOG; blocks any PostgreSQL deployment |
| P43-07 | LOW | Grant and audience were two reads, so a deleted restricted grant could look open | fixed: one statement |
| P43-08 | LOW | A grant id without a connection id resolved anonymously for barred actors | fixed |
| P43-09 | LOW | `id TEXT PRIMARY KEY` accepts NULL on SQLite | fixed in 0057, which was unreleased |
| P43-10 | LOW | The contract and the landed behaviour disagreed | fixed: contract sections 10 and 11 |
| P43-11 | MEDIUM | An instance administrator with no membership could use a company's saved credential | fixed; found by the blind review |
| P43-12 | LOW | The source-create route sent the skill key as `sourceLocator` in its per-skill import check | fixed; found by fix lane B and again by the fix review |

### Second round: review of the fixes

| ID | Severity | Finding | Disposition |
|---|---|---|---|
| F-01 | HIGH | Linking a project source relabelled every skill from the same repository, so one private project's skills could show in another. Present since project imports shipped | fixed: linking no longer touches skills; publication limits the ones it installs, as upstream |
| F-02 | MEDIUM | A skill deleted between the re-import permission check and publication is recreated under update permission | not fixed: upstream has the same gap; BACKLOG |
| F-03 | HIGH | An import whose lease ran out while it waited or scanned was dropped without a retry delay, and charged again each sweep | fixed: the claim token alone proves ownership, as upstream |
| F-04 | LOW | A personal secret disabled in the moment between its read and its use still resolves once | not fixed: the same moment exists upstream, and a re-read only narrows it |
| F-05 | MEDIUM | The source's URL, branch and identity were checked before its lock, not under it | fixed |
| F-06 | MEDIUM | On PostgreSQL a refund could be overwritten by a concurrent reservation | fixed by a row lock; unverified at runtime until P43-06 is done |
| F-07 | LOW | Same as P43-12 | fixed |
| F-08 | LOW | The import-only re-import test passed without the check it names | fixed: removing the check now fails it |
| F-09 | LOW | Migration 0057 was edited in place | not applicable: 0057 was never released |

**0.1.44 is affected by P43-11 in a wider form:** its check refuses only viewers, so any signed-in non-member that
passes the route's company gate also reaches the saved credential. P43-03, P43-04 and F-01 are also present there.

Each fix has a regression test that was seen to fail first. The audience race test pauses the SQLite worker right
after the grant read and deletes the grant before any second read could run. Three existing "denied" fixtures gained a
declaration, so they still fail for the reason they name.

## Carried

- OAuth grant refresh (contract E43-8): next on this substrate, after Phase 44.
- Unpinned grant selection, agent run credentials, status-keyed fallthrough, 403-deactivation: still blocked.
- PostgreSQL bind markers (P43-06).
- Untested: the PostgreSQL budget lock (needs a PostgreSQL run), and an import that loses to a concurrent creator
  mid-publish (SQLite rolls the rival row back with the losing transaction). The per-skill `skillKey` is unasserted on
  source creation because the key depends on a random id.
- Skill labels already written by the old link step are not repaired (F-01); in BACKLOG.
- Numbered secret versions are refused, because this port keeps no version history.

## Gates (coordinator, final tree)

- Workspace tests: 1,724 passed, 1 failed, 0 ignored on `f3c9c77` (102 groups). The failure was a new test case that
  pointed a row at a source that does not exist and hit a foreign key. `9f0b893` corrects that case and changes no
  product code; the 20 worker tests and clippy for the server crate
  then passed on it.
- `cargo clippy --workspace --all-targets -- -D warnings`: clean. `cargo fmt --all --check`: clean.
- `cargo audit`: 0 vulnerabilities, 1 allowed warning (RUSTSEC-2026-0543, chrono, unmaintained).
- Live, on the built binaries: both smoke scripts pass; `scenarios/pc-scenarios.py` 10/10.
