# P82 · Tasks of a package come with all they have

Status: landed 2026-12-25 (67570a2). Written 2026-12-25. Mode: production. **Lane** `lane/p82-tasks-with-all-they-have`, from P81 · **Next** P83 (skills, files and pictures of a package)

**What it is.** So far the tasks of a package came with their texts, comments and links only, and one that repeats stopped the import. Now they bring their labels, documents and
results along, and what repeats becomes a routine. TS: `importBundle` and `resolvePortableRoutineDefinition` in `services/company-portability.ts`.

| Of a package | Becomes |
|---|---|
| Labels | The label of that name, which keeps its color here, or a new one |
| Documents | A document with one revision, by whoever brings it in |
| Results (`workProducts`) | The same, without what only means something on the other server |
| What a task waits for outside (`monitor`) | The note. Nobody looks before somebody here turns it on |
| Tasks that repeat | Routines with their schedules, also in the words of older packages (`recurrence`) |

The tasks are not new in the inbox of whoever brings them in.

**Threats.** The package comes from somebody else.
- A result leads to a file of another task, or its link runs a script. Results are checked like those that somebody sends. Those that are files stay behind until files come along
  (P83), and paths on the other server are left out.
- A small package becomes a lot. Each file is one document at most. A package has at most 1000 schedules and a routine 50, and all of
  them make one version of it, as each version holds the whole routine. After twenty that are wrong no more are looked at, as finding out
  that one is never due takes a while.
- A routine begins to work and nobody expected it. The preview says which tasks become routines, `pauseAutomations` leaves them paused, and webhooks are refused as before.
- Half of it is there when something goes wrong. All is written in the one change of the import.

**Parts.** `services/imported_tasks.rs` (what may come in), db `imported_tasks.rs` (writing it), `import_all`, `routes_portability.rs`.

**Decisions.**
- **BC-a** What is wrong with the rules of a routine is an error, and shown in the preview. What is wrong with a document, a label or a result leaves only that one out and says so.
- **BC-b** A second document from the same file is left out. The original makes as many as the package asks for.
- **BC-c** Unknown words for how a result stands become the usual ones, so that the result is not lost.
- **BC-d** A schedule is due when both its day of the month and its day of the week match, as in the original. Before, a day counted here when one of them did, and steps such as
  `*/2` were passed over. This holds for all routines.

Small things of the P81 review are fixed here too: tidying up uploads goes on after an error and tries again after a minute, and what is said beside an upload has to come within one.

**Checks.** In each of the files above, and `tasks_come_with_all_they_have` in `routes_company_import.rs`.
