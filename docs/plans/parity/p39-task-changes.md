# P39 · Changing a task and talking about it in one call, and what it waits for

Status: running. Written 2026-12-25. Mode: production. Follows P37 and P38.

**Goal.** What the skills of Paperclip tell agents to do, and what the board sends, works in one call: a new status with a comment, a comment
that stops the run at work, and which other tasks a task waits for.

**Threat sketch.**
- A task is made to wait for one the caller may not see, or an answer tells that such a one exists. Each is checked as if it were read; a
  hidden one is refused as a missing one. Hidden ones a task waits for already stay, whatever list is sent.
- A run without trust steers other work by what waits for what. It is refused, as is taking up tasks.
- An agent stops somebody else's run. Only people can interrupt, and only where they may write.
- A task taken from an agent goes on being worked on with its rights. Its run is stopped, but not the one that hands the task on itself.
- Tasks that wait for each other in a circle rest for ever. The list is refused, under the lock of the company.

**`PATCH /issues/:id`** also takes
- `comment` with `commentClientRequestId`, `attachmentIds`, `reopen`, `resume` and `interrupt`. All that can be refused is, before anything is
  saved. The change comes first, then the comment, so that its agent hears it only where the task still is to be worked on. With a `status` of
  its own the comment does not take up the task again. A comment and nothing else is allowed wherever a comment of its own is. The answer has
  the `comment`.
- `blockedByIssueIds`, all of them. In the feed as `issue.blockers_updated`.
- `in_progress` is refused without an assignee and while the task waits. An agent that moves a blocked or closed task on is held to what holds
  for `resume`.

**`POST` of a task** takes `blockedByIssueIds`; its agent is woken once they are done. **`POST` of a comment** takes `interrupt`.

**Decisions.**
- **TC-a** The locks of a task are kept while its run lives, also when the status changes. TS lets go of them, so that a second run can begin
  while the first still finishes.
- **TC-b** TS refuses `blocked` when nothing says what the task waits for. That needs its `unblockDescriptor`, which is not there yet, so
  `blocked` is taken without a reason.

**Not yet.** Labels of tasks; agents that give tasks to others (P40); `in_progress` when a run begins.

**Checks.** Tests in `routes_issues.rs`: both in one call, nothing saved when a part is refused, interrupting, taking a task away and handing
it on, waiting for others with one that is hidden, circles.
