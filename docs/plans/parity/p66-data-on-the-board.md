# P66 · Labels, data and results on the board

Status: landed 2026-12-25 (70e308b). Written 2026-12-25. Mode: production. Fourteenth part of what programs from outside need. TS: `services/issue-structured-fields.ts`,
`services/schema-fence-scanner.ts` and their use in `routes/issues.ts`, `services/native-runtime/native-result-schema-gate.ts`.

**Goal.** What programs can give a task, people and agents can as well at the addresses of the board: labels with values, data, what its result has to
be like, and a channel. Data can be written into a description or a comment as a block of code. An agent ends a task that asks for a result only
with one. The pages of the board show all of it.

**Threat sketch.** Who: an agent at work, or somebody who writes a text. Through: `POST` and `PATCH` of tasks and comments, and their lists. They must
not free a task from the result that is asked for, hold up the server with a text, bring a task where others read it, or show what an agent without
trust said by way of its data.

**How.** `services/task_data.rs` reads the new fields and makes of them what programs already have: `NewPost`, `ProgramChange`, `ProgramComment`. So all
is checked and saved in one way. `services/schema_fences.rs` reads blocks of code, each text once from front to back.

**Decisions.**
- **DB-a** The result of an agent has to be in data that comes with the end, or in a comment. What the task came with does not count, as that is where
  whoever asks shows what they want. In TS it does.
- **DB-b** A comment of an agent without trust counts only for that agent itself. In TS it counts for all here, and not for a run that ends by itself.
- **DB-c** When a description is changed, the data written in the one before goes. In TS it stays, so that after 32 changes nothing can be saved.
- **DB-d** A description that is sent as it was is not read again, so an old text that would be refused now is no obstacle to other changes.
- **DB-e** A task goes into a channel, or out of one, only where everybody reads both, as when it is handed on. In TS it can become private so.
- **DB-f** Agents take no task out of its channel. TS gives it a scope `agent` then, which is not known here.
- **DB-g** `kvLabel=name` also finds a label without a value, as at the addresses for programs.
- **DB-h** What the result has to be like is compared again when the end is saved. A result is not, as comments are seldom deleted in that moment.
- **DB-i** People end a task without its result, as in TS.
- **DB-j** The list of the board leaves out what is filed in channels only, but not where it is asked for by channel or by label.
- **DB-k** A program that changes the description of a task writes data into it as the board does.

**Not here.** Runs of native runtimes that end a task by themselves, as none do here. Data in the text of new tasks and comments of programs, which is only
looked at for the result. Managed pools.

**Checks.** Tests in `services/task_data.rs` and `services/schema_fences.rs`.
