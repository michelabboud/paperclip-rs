# P48 · Tasks of an accepted plan

Status: landed 2026-12-25 (867f8a2). Written 2026-12-25. Mode: production. TS: `GET` and `POST /issues/:id/accepted-plan-decompositions` in `routes/issues.ts`,
`decomposeAcceptedPlan` and `createChild` in `services/issues.ts` (W2-25).

**Goal.** Once somebody accepts the plan of a task, its agent makes the tasks of it in one call. If it is interrupted and asks again, it gets
what is missing and nothing twice.

**Threat sketch.** An agent could make tasks nobody agreed to, or many. It needs a yes to exactly this version of the plan, and what it needs to
change the task and to make each of them (P40): who it works for, to whom it may give work, its trust, and how many. One plan has at most 25.
Who asks sees only those tasks that they may see. The feed names the tasks by their ids.

**How.** `issue_plan_decompositions` (0162) keeps for each version of a plan what was asked for and what is made. All tasks are checked before
the first is made. Each is saved together with its place, so that of two who ask at once only one makes it. Other tasks for the same version
get a 409, unless none is made yet or they begin with those that are made.

Tasks below another (`POST /issues/{id}/children`) now take over its project and its goal, can have `acceptanceCriteria` and
`blockParentUntilDone`, and there are at most 25 open ones, as in TS. All of that was missing.

**Decisions.**
- **PT-a** Tasks that nobody could make do not leave the plan half done: all of them are saved once for trial and taken back before the first
  is made. If one fails later, one may ask for others from there on. TS gives a 409 forever.
- **PT-b** The limits of an agent are looked at before the first task, so one call can go over them by up to 24 tasks.
- **PT-c** The tasks of a watchdog are not made to wait for each other, as there is no watchdog yet (W2-20).

**Checks.** Tests in `routes_plan_splits.rs`.
