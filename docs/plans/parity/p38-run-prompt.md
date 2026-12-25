# P38 · What a run is told

Status: running. Written 2026-12-25. Mode: production.

**Goal.** An agent that is woken knows at once why, for which task, and what was said, in words, as in the original. Before, it got the
wake-up as the server keeps it (JSON with ids), the title and the description.

**Threat sketch.**
- A comment or a title pretends to be the server ("- status: done"). Titles and names are put on one line, and what somebody wrote is quoted
  in a fence that it cannot close.
- Words of a run without trust reach another run. They are left out, with their files, as they are where a run reads them itself.
- The run of a task hears of a part it may not read. Each task is checked as if the run asked the server for it; a hidden one is not named.
- What only the server needs (policy, holds, secrets of a wake-up) reaches the agent. Only fields that say nothing special are passed on, and
  without secrets.
- Many or long comments make the prompt too large for a program to start. There are limits, the newest comments go first, and the prompt says
  what is missing and where to read it.

**What a run gets.**
- Who it is; the reason, in words where its name does not say it; the task with id, status and priority; that it is checked out already.
- The comments it was woken for and those others wrote since the agent last began on the task, up to 8, with who wrote them and when, and up to 20 files with where to get them.
- The tasks it waited for or its parts, with their state and what was said last on each.
- The answered card with its question and the answer.
- The title and the description of the task, up to 20 000 bytes.
- `PAPERCLIP_TASK_ID`, `_WAKE_REASON`, `_WAKE_COMMENT_ID`, `_APPROVAL_ID`, `_APPROVAL_STATUS`, `_LINKED_ISSUE_IDS` and `_ISSUE_WORK_MODE`,
  over what the settings of the agent say.

The heading "Paperclip Wake Payload" and "fallback fetch needed" are those the skills of Paperclip speak of.

**Decisions.**
- **RP-a** A run that goes on with a session gets the same as a new one. TS sends it less ("Paperclip Resume Delta"). Here a session can turn
  out to be gone when the program starts, and then the same prompt has to do for a new one.
- **RP-b** What a wake-up carries besides goes along as "details", as it is, so that no reason needs words of its own to be of use.
- **RP-c** A run on paused work still hears only the comment it answers.

**Not yet.** The contracts of TS for recovery, external chats, watchdogs and stages of a review, which come with those parts.

**Checks.** Tests in `services/run_wake.rs`: comments, limits, parts that may be read, quoting, environment.
