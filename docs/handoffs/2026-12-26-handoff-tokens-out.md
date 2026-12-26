# Handoff 2026-12-26, 08:00: stopped as the tokens run out

By order of Michel: hand off, start nothing new. All work is committed and pushed. Nothing runs on this machine for it, only tests on GitHub. The older `2026-12-26-handoff-landing-train.md` still holds for how to land.

## State

This lane (`lane/w2-42-recovery-actions`) has everything up to P124, migration 0196. Its test run on `fa20b927` was not finished.

Waiting, each on top of the one before:

| Lane | Tip | Review | Test run |
|---|---|---|---|
| `lane/p126-tool-servers` | `39bef1ce` | accepted | 51904269566 |
| `lane/p128-connect-apps` | `5de0a8d2` | accepted (fifth round) | 51905694045 |
| `lane/p127-assigned-tools` | `c736b865` | accepted | 51905275616 (on `50574d4f`; since then only P128's last fix was merged in, which the P129 run covers) |
| `lane/p129-app-sign-in` | `cff04ad9` | accepted | 51905723571 |
| `lane/p125-slack-files` | `8e9b70d3` | **none yet** | its first run started with the push; **the code was never compiled** |

## Next, in this order

1. Look at the runs. Only the seven old tests about migration 0074 in `store-2` may fail (`fresh_migrate_applies_0001_through_0074`, `migration_0050`, `0051`, `0052`, `0054`, `0055`, `0059`). Do not change those without Michel's word.
2. Land P126, P128, P127, P129 here, each with `--no-ff`. Mark the plans as landed, and update HANDOFF, PROGRESS and CHANGELOG. P126 brings migration 0197, so the next number is 0198. Fetch before each push. P123 is only on this lane, so it needs its own run after the merges.
3. P125: mend what does not compile or pass, then a deep review by a fresh reviewer on a commit. Plan: `docs/plans/parity/p125-slack-files.md`. Land it only after that.
4. Then Slack's own search, and the rest of the plan index and BACKLOG.

## Rules that hold

- No large build on this machine until Uncle writes that the deploy of Mai is done. GitHub builds and tests.
- No Fable without Michel's consent. No force-push, release tag or merge to `main`.
- The repository is public: open security details stay out of it.
- Worktrees: the main folder is on `lane/p125-slack-files`; `paperclip-rs_lanes/p126` is on `lane/p127-assigned-tools`; `paperclip-rs_lanes/main-lane` is on this lane. The last two are locked and can go once all has landed.

## Waits for Michel's word

- May the seven old database tests get the new expected migration number?
- When somebody else changes an agent's settings, should its runs get no personal secrets until the owner approves? (Recommended: yes.)
- Should only the member or an administrator say whom a routine works for? (Recommended: yes.)
- When a person leaves, should their queued runs and tasks wait until somebody takes them over? (Recommended: yes.)
- May votes on the work of agents be sent anywhere, and where to?
- May the group's write permission be taken off this repository's folder and `.git`, so that hexe can clean up its old entries?
