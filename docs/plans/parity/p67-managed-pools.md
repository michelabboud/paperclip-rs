# P67 · Channels that hand their tasks to an agent

Status: landed 2026-12-25 (70e308b). Written 2026-12-25. Mode: production. Fifteenth and last part of what programs from outside need. TS:
`services/headless-managed-pool.ts`, `services/headless-managed-pool-worker.ts`, `services/headless-channel-admin.ts`.

**Goal.** A channel can have a pool: an agent that is given each ready task in it, so many at a time, without anybody asking. So a program files work, and
it is done.

**Threat sketch.** Who: whoever may file in the channel, and an agent that files for itself. Through: `managedPool` in the settings of a channel, and what
is filed there. They must not have an agent act for somebody who did not ask, give it what it may not read, or keep it at work without end.

**How.** Migration 0172 keeps with what whoever set a pool up came, as schedules do (P61). `services/channel_pools.rs` looks when the log of a company
grows, and at all of them every 15 seconds. For each pool it makes that somebody again and asks whether they may still give the agent this task.
`paperclip-db/src/channel_pools.rs` gives the task and queues the run in one transaction, or neither.

**Decisions.**
- **MP-a** The run speaks for the person of the task, not for who set the pool up: they did not write what it is told. A task of nobody goes out only where a
  run on it would speak for nobody.
- **MP-b** Whoever set the pool up is asked for again each time: with their key taken back, or put out of the company or the channel, it stops until somebody
  sets it anew. TS asks who made the channel, whoever set the pool up.
- **MP-c** An agent that sets a pool up gives only what it could give itself, so tasks of the person it works for. In TS it needs a grant and gives all.
- **MP-d** A task that comes back is given again, up to 30 runs without a person, and what agents make for each other ends as elsewhere (P40). In TS the
  second run is taken for the first, and the task stays with an agent that never starts.
- **MP-e** As task and run are saved together, nothing has to be made up for at the start of the server, as in TS.
- **MP-f** The answer to setting a pool up does not wait for the first tasks to be given.
- **MP-g** To make a channel with a pool needs the right to manage channels, not only to file.
- **MP-h** Why a channel hands out nothing is told once in the log of the server, until it is another reason.

- **MP-i** Whoever changes other settings of the channel does not take the pool over: it goes on for who set it up, who is asked for again each time. In TS they
  have to be allowed to have it themselves.
- **MP-j** Tasks that the agent cannot have are passed over, 100 in one look at a channel, and looked at again when they change or after ten minutes. In TS
  each look goes through all of them.
- **MP-k** A task of somebody who has left the company is not handed out, as its run would speak for somebody else.

This takes the place of CH-h (P54).

**Not here.** Projects that are paused, which there are none of here.

**Checks.** Tests in `services/channel_pools.rs`.
