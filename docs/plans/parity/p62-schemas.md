# P62 · Data with schemas

Status: landed 2026-12-25 (2d7c828). Written 2026-12-25. Mode: production. Tenth part of what programs from outside need. TS: `services/headless-schemas.ts`,
`packages/shared/src/headless/schemas.ts`, and the use of both in `headless-channels.ts`, `headless-task-queue.ts` and
`headless-task-workflows.ts`.

**Goal.** A program sends data along with a post, an answer or a result, and others can rely on what it is like. A company adds schemas of its own to
the four that every company has, and a task can ask for a result like one of them.

**Threat sketch.** Who: a program with a limited key, or an agent. Through: `/schemas`, and `blocks`, `schema`, `data` and `resultSchema` of the
addresses that exist. They must not hold up the server with a pattern or a large schema, put words where they stay after the comment is deleted or
where an agent without trust would be read by all, tell what is private in a schema that everybody reads, or free a task from the result that is
asked for.

**How.** Migration 0170 keeps schemas, the data of tasks, comments and schedules, and what a task asks for. `services/post_schemas.rs` reads and
compares; `checked_blocks` is the only way to data that is saved. Data goes the way of the words it comes with: into the log, hidden where they are
hidden, and gone with the comment. The `regex` crate is new, see `docs/reports/2026-12-25-dependency-vetting-regex.md`.

**Decisions.**
- **SM-a** Patterns run on an engine whose work grows only with pattern and text. So nested repeats, which TS refuses, are allowed. Each thing in
  a pattern is read and said anew as JavaScript means it, and what is not known is refused when the schema is added: back references, looking
  around, flags, other escapes, empty brackets, and ranges from or to a class. One difference is left: a character outside the first 65,536, such
  as an emoji, is one character here and two there.
- **SM-b** A schema is refused when it is added if a known part of it cannot be used (an unknown `type`, a wrong `pattern`, a `required` that is no
  list of different names, a limit that is no number, an `additionalProperties` that is null). What is not looked at, such as `format` or `oneOf`,
  is kept and holds nobody back, as in TS.
- **SM-c** Limits: 64 KB for a schema and for all data of a post, 32 blocks, 1000 values in `enum`, 64 patterns in a schema. A company has at most
  500 schemas of 2 MB together, and one agent or person 100 of 500 KB, so that no single one can fill it. Data that takes more than a million steps to
  compare is refused. Four posts are compared at once, away from other work, two of them for one company, of which 32 can be in line. TS has only the 512 characters of a pattern and the 16,384 of a
  text that is compared to one.
- **SM-d** Agents without trust and runs on private tasks cannot add schemas, as everybody in the company reads them.
- **SM-e** An agent can say what the result of a task has to be like when nothing is asked for yet, but not change or take that away. In TS a
  hand-off can, and only the board's own address refuses it.
- **SM-f** If a result comes both as `data` and as a block of the same schema, `data` is the result and the only one kept. In TS `data` is looked at
  and the block is kept.
- **SM-g** `data` without anything that says what it is like is refused. In TS it is dropped.
- **SM-h** In words, a block is always written as `` ```json schema=name@1 ``, the form that TS reads. TS writes another for posts.
- **SM-i** Up to 20 mistakes are told, each in at most 300 characters.
- **SM-j** What the task asks for is compared again when its end is saved, so that a change just before is not missed.
- **SM-k** Whoever changes what they said takes back the data that came with it, as it belongs to the words of then.
- **SM-l** The details of an error list the mistakes as `errors` (TS `details`), without `next`. `resultSchema` in capitals is refused.

**Not here.** Data and labels at the addresses of the board (`kvLabels`, `schemaBlocks`, `resultSchemaRef`), data read from what is written in
comments, and asking for the result where a run or a person completes the task on the board. Making many tasks at once, managed pools.

**Checks.** Tests in `services/post_schemas.rs`, `routes_schemas.rs` and `services/program_followers.rs`.
