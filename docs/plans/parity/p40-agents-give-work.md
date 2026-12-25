# P40 · Agents that give work to agents

Status: landed 2026-12-25 (867f8a2). Written 2026-12-25. Mode: production. Follows P37 to P39.

**Goal.** A leading agent hands parts of its work to others, as the skills of Paperclip tell it to: it makes tasks for them, gives them tasks
that nobody has, and changes what it handed out.

**Threat sketch.** An agent does what it reads, so somebody can make it do these things.
- It writes into a task of another person, whose run then does that with this person's rights. An agent changes only its own tasks and those
  whose person it works for now. Everywhere else it can comment. What it gives to others has to be work of that person as well, also when the
  task is its own.
- A run for nobody has others work for somebody, as their runs find a person to speak for. It can change and give away only where they would
  find none, as where only the operator of the computer is. A run that reads what everybody may (summaries, status cards) can do neither.
- It makes tasks for agents although its person may not. That person needs `tasks:assign`.
- A private task gets readers. Only a person who manages its access can give it to somebody else; an agent can give it back to whose it is or
  who made it, not to whoever tells it so.
- A run without trust reaches out of its boundary. It changes only its own task.
- It changes what another agent works on at this moment. Refused, with the advice to comment.
- Agents keep each other busy and spend money. A run changes or comments on other tasks at most 20 times, as in TS, and makes at most 100;
  an agent that calls without a run may do that much in an hour. Work can be handed on 10 times as new tasks until a person says something on
  the last one, and agents make at most 200 tasks for others in an hour for one person. After
  30 runs of a task without a person, agents do not wake its agent any more; the feed says so (`issue.wake_held_back`), and a word of a
  person starts it again.

**Decisions.**
- **AG-a** In TS an agent may change every task it sees ("default-open visible-issue write"). Here only those of its person, for the first
  reason above.
- **AG-b** TS lets a run without trust give work to agents within its boundary. Here to none, until that is asked for.
- **AG-c** What a run did to others is counted from the feed (migration 0159 has the index), without entries of its own. Which
  tasks it made itself comes from the tasks, as agents can file entries. Requests at the same moment can go over the limit by as many as
  they are.
- **AG-e** TS refuses comments and changes on other tasks without a run. Here they are counted by the hour, as agents with a key of their own
  could comment before.
- **AG-d** Agents that wait for approval or are gone get no work, whoever gives it.

**Not yet.** Policies of agents and projects that say who may give them work (`assignmentPolicy`, `protectedAgent`), which cannot be set here
so far; `tasks:manage_active_checkouts`; naming an agent by its name.

**Checks.** Tests in `routes_issues.rs`: a part and a task of its person given away, one of another person, one at work, unknown agents and
people, handing back, private, without trust, for nobody, without a run, and the limits but the 100 and 200 new tasks.
