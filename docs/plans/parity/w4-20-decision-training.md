# W4-20 Examples of decisions to learn from

Status: landed 2026-12-25 (90eb0ef), reviewed. Seven operations: `GET` and `POST /companies/:companyId/decision-training`,
`POST preview`, `GET export.jsonl`, and `GET`, `PATCH`, `DELETE /decision-training/:id`. TS:
`routes/decision-training.ts`, `services/decision-training.ts`. Follows W4-17, whose cards say `trainingExampleId`.

What it is: a person marks a decision as a good example and writes why. A copy is kept of what was known when it was
made: the task, its comments, its runs, the code it was about, the question and the answer. All examples can be taken
out as one file, to teach a model with.

## Threat sketch

- Who: a member who may not read a task; a viewer; an agent; somebody whose comment or connection was deleted and who
  relies on that.
- What they want: texts of private tasks out of the copies; what was deleted and lives on in a copy.
- Way in: reading, changing or taking out examples; making one of a decision on somebody else's task.
- Answer: an example is read under the same rules as its task is now, and one of an approval also under those of the
  approval. Only people take part, and only the author changes an example. Deleting a comment, a task or the content of
  a connection takes it out of the copies, in the same step. What came from Google is not copied.

## Decisions

- **T-a** The copy of a run has what a reader of the run can see. Its context, its session and the notes that one run
  leaves the next are not in it; only the commit is taken from there. Its raw output is not either, and what looks like
  a key is left out of its result and its error. TS copies the whole row.
- **T-b** Whether a run got something from Google is asked again on every reading. TS asks again only when taking out.
- **T-c** Changing the notes needs the right to read the task, since the answer holds the whole copy. Deleting does
  not. TS asks for neither.
- **T-d** Of comments that were deleted before the copy is made only the place is kept. A repository's address is kept
  without a name or key in it.
- **T-f** Whoever may read the task but not its project, its parent or the workspace gets the example without what tells
  of them, on every reading. TS shows the copy as it was made.
- **T-g** Deleting the content of any connection takes it out of the copied question too. TS does so for runs alone.
- **T-h** The activity feed shows entries about an example to its readers, and about exports to administrators.
- **T-i** Runs are found by the task they are bound to, not by one that their context names.
- **T-e** Decisions in the stages of a review (`execution_decision`) are not there yet, so they answer 404.
