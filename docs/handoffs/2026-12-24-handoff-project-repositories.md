# Handoff, 2026-12-24 11:10: GitHub renewal, project repositories, checkouts

Written at Michel's word (usage at 98 %). Everything named here is pushed.

## Branches

| Branch | Commit | State |
|---|---|---|
| lane/w2-42-recovery-actions | a54543a + this handoff | main lane; W2-41 T2 and T3 landed; CI fails only on the 7 old 0074 pins |
| lane/w3-01-github-renewal | ed51700 | sign-ins of GitHub are renewed; review ACCEPT, lint green, full tests were still running |
| lane/w3-02-project-repositories | wip on 08c2065 | P36 step 1; review REJECT on 8ca75a1, fixes half written, does not compile |
| lane/p36-checkouts | wip | P36 step 2 on top of 08c2065; never compiled |

Nothing is uncommitted. `git stash@{0}` (E4b storage) is superseded and may be dropped.

## Next steps, in order

1. **Land the renewal.** When the CI of ed51700 fails only on the 7 pins (fresh_migrate_applies_0001_through_0074,
   migration_0050, 0051, 0052, 0054, 0055, 0059, all in `store-2`), merge it into the main lane and push.
2. **Finish P36 step 1.** The review's findings are in the private notes (memory file `open-security-gaps.md`),
   not here. In the wip: the db part, `skill_github_auth.rs`, `SharedGitHubDeps::apart`. Missing:
   - `services/repository_catalog.rs`: map each page to `Repository` at once and add to a list the caller holds, so
     what was read stays when a page fails; leave out an odd row; `_` in owner names; one deadline for the whole
     list; a semaphore of its own; use `skill_scan_shared.apart()`.
   - `routes_tool_connections.rs`, `routes_access.rs`: write the activity row inside the removal task.
   - Compile error E0716 at `routes_github_oauth.rs:4486`: bind `found.expect("there")` with `let` first.
   - Tests: an agent on a task and one without; a failed connection beside a working one; consent after signing out
     and after leaving; an instance admin without membership; a running job rolls a change back.
   - Decisions R-9 and R-10 in `docs/plans/parity/p36-project-repositories.md`; the P36 row in PLAN.md needs 3 columns.
   - Then lint, all tests, a second look by the reviewer, land. The migration is 0129.
3. **Finish P36 step 2** (design C-1 to C-7 in the plan on that branch). Merge step 1 into it. Missing: `login: None` in
   the `WorktreePlan` literals (tests of `git_worktree.rs`, `task_worktree.rs`, `tests/task_privacy_routes.rs`) and in
   the `RepositoryPlan` of `git_close.rs`; the server part (`services/project_checkout.rs`, `folders_of_task` and
   `find_folder` for workspaces that have only a repository, the GitHub access passed through
   `run_once_with_shutdown`); tests, docs, the W2-40 E2a line in BACKLOG.md. Security floor: deep review before landing.
4. W2-41 T4, then agents' GitHub credentials, `repositoryIds` when a project is created, then P16, the W4 cluster, the
   rest of wave 5, and the final comparison.

## Gotchas

- paperclip-db has no tokio in tests: `sqlx::test_block_on`.
- Nothing is built here; GitHub CI does it on every push to `lane/**` (20 to 35 minutes, `[skip ci]` for documents).
- Deep reviews: a fresh Opus at xhigh on a commit SHA. No Ari until about 12-27, no Fable without Michel's consent.

## Waiting for Michel

- May the expected migration number in the seven old database tests be updated to the current one?
- When someone else changes an agent's settings, should its runs stop getting personal secrets until its owner agrees?
- Who may name the person a routine works for?
- "Close the records": let hexe settle its entries of worktrees that are gone.

## Left running

Nothing on this machine but two waiters that read CI results. No server, no container, no worktree beside the main one.
