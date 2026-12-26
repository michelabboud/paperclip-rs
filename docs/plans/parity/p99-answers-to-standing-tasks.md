# P99 · Answers about tasks that stand still

Status: landed 2026-12-26 (729c5a5). Written 2026-12-26. Mode: production. **Lane** `lane/p99-answers-to-standing-tasks`, from P98 · **Next** see `HANDOFF.md`

**What it is.** When an agent went on with a task several times and it still stands still, a person is asked (P98). Now they can answer where they are asked, as in TS (`routes/issues.ts`, `recovery-actions/resolve`).

**Addresses.**
- `POST /issues/:id/recovery-actions/resolve`: `outcome` (`restored`, `false_positive`, `blocked`, `cancelled`), `sourceIssueStatus`, and maybe `actionId` and `resolutionNote`. With `restored` and `todo` the agent goes on; `done`, `in_review` and `blocked` change the task.
- A task shows what is asked about it as `activeRecoveryAction`.

**Threats.**
- An agent answers for people and starts itself again without end. Only people may answer, and to have an agent go on they need what a retry of the task needs.
- One press starts several runs. The question itself is the key of the retry, so the same answer again gives the same run.
- An old question is answered after the task went another way. Its agent has to be the same, the task still `todo` or `in_progress`, and no newer run may be there; else 409. A newer run also ends the question by itself.

**Decisions.**
- **RA-a** (differs from TS) Agents get 403. In TS the agent of the task may answer too; here it is asked exactly because it did not end the task, and it can still end it.
- **RA-b** (differs from TS) When the agent goes on, the task keeps its status until the run begins. In TS such a task was blocked before.
- **RA-c** `executionReconciliation` and `workspaceBaseRef` answer 409, as nothing on this server asks for them. The six addresses for workspaces come with what makes such questions.
- **RA-d** Two people can answer at once, or the server sees first that the task goes on. The first answer stands, and what the other said is filed on the task (`alreadySettled`). An answer that was cut off after the run was asked for can be finished by anybody, without another run.

**Checks.** `routes_recovery_actions.rs`.
