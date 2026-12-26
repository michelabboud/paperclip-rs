# P111 · What comes with a new task

Status: running. Written 2026-12-26. Mode: production. **Lane** `lane/p111-new-tasks`, from P110 · **Next** P112, the project tools of agents, which use this

**What it is.** Three things of `POST /api/companies/{id}/issues` (and of `/children`) that the skills of agents use, and that were dropped without a word:
- `initialPlan`: the document `plan` that the task begins with, saved together with it.
- `idempotencyKey`: asked for again with the same key within a week, it is the same task (200, `deduplicated`). Without `allowDuplicate` this is also so for an open task with the same title beside it that is less than 48 hours old, as in TS.
- No title: the beginning of the description is the title, `titleNeedsGeneration` is true, and the agent hears that it has to give the task one. `PUT …/title` takes `onlyIfProvisional` and a key, and answers with `id`, `title`, `titleNeedsGeneration` and `changed`.

**How.** `paperclip-db/src/new_tasks.rs`, `services/new_tasks.rs`, migration `0188_new_tasks`. All in the transaction that makes the task.

**Threats.**
- Somebody hears of a private task by its key or title: a key of one gives 409, and a title is only compared with tasks that they may read.
- An agent changes titles of others: it needs the run that works on the task.
- A secret stands in a title: those of the run and what looks like one are taken out, also when a title is changed with other things.

**Decisions.**
- **QA-a** (differs from TS) A key that belongs to a task that one may not read is refused, where TS answers with the task.
- **QA-b** Whether an agent may have a task that is there already is asked as if it made it new, as TS does.
- **QA-c** Parts of an accepted plan and tasks in one batch have keys of their own kind. These two do not count there.
- **QA-d** What a run was told for a title is in a table of its own, not in the result of the run.

**Checks.** `services::new_tasks::tests`, `run_wake::tests::a_run_hears_that_its_task_needs_a_title`.
