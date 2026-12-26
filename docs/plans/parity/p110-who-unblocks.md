# P110 · Who unblocks a blocked task

Status: landed 2026-12-26 (88008b5). Written 2026-12-26. Mode: production. **Lane** `lane/p110-who-unblocks`, from P109 · **Next** see `HANDOFF.md`

**What it is.** `unblockDescriptor` of a task: who (`agentId`, `userId` or `board`) has to do what so that it can go on. The skills that agents get tell them to say so, and it was dropped without a word until now. A task becomes blocked only by something that can be seen: an open task it waits for, an open question or approval, or this. Else the answer is 422, as in TS.

**How.** `services/task_unblocking.rs`, `paperclip-db/src/task_unblocking.rs`, migration `0187_who_unblocks`. Triggers note since when a task is blocked and forget both when it is not any more, as many places change the status. Tasks show `unblockDescriptor` and `blockedTransitionAt`. A person who is named, or whoever answers for the task when it is the board, gets a card with the action in the attention feed; it takes the place of the one that says that the task hangs. The agent of the task is woken with `issue_unblock_requested`.

**Threats.**
- An agent sends people to do something: it can name only itself.
- Somebody outside the company is named: only active members can be.
- A card tells of a private task: only who may read the task gets it.

**Decisions.**
- **PZ-a** (differs from TS) Only the agent that has the task can be named. A run of another one could not work on it here, so nobody would hear of it.
- **PZ-b** What changes a task from inside the server, and programs with their own rules, need name nobody, as in TS.
- **PZ-c** `blockedOwnerNotifiedAt` is not kept: the agent is woken when the task becomes blocked, and only then.
- **PZ-d** An agent that blocks its own task from its run is not woken by that: it knows it, and would only go on in a circle. Whoever answers for the task gets the card that it hangs.
- **PZ-e** Only what somebody still has to do counts as blocking: no cancelled task among those named with the change, and no card that only proposes something. The agent of a watchdog asks with a card or a task, as it can name nobody for a task it does not have.
- **PZ-f** The text and the status are saved together. Who wrote it without trust takes back that somebody vouched for the task.

**Checks.** `services::task_unblocking::tests`, `routes_attention::tests::whoever_is_named_is_asked_to_unblock_a_task`.
