# P54 · Channels

Status: landed 2026-12-25 (3509859). Written 2026-12-25. Mode: production. Second part of what programs from outside need. TS: `services/headless-channels.ts`,
`headless-channel-write-helpers.ts`, `headless-channel-admin.ts`, `routes/headless-channels-schemas.ts`.

**Goal.** Programs and people file tasks in places with names, such as `team/build`. A channel can be private: then it, its tasks and what is below
it are there for its members only.

**Threat sketch.** Somebody without access must not learn of a private channel or its tasks: not by a list, a search, the feed of changes, a guess
at its name for a new one (but see CH-k), or a channel below it. Letting somebody in must not show them tasks that were private for other reasons. A key that
is limited to channels must not name others. A name of a project that one may not read must not be confirmed.

**How.** Tables `channels` and `channel_access_members`, and `issues.channel_id` (migration 0165). `channel_read_condition` says who may read a
channel; the one rule for tasks (`principal_condition`) asks it too, so every reader of tasks respects it. Addresses:
`GET/POST/PATCH /companies/:id/channels`, `GET/POST/DELETE /companies/:id/channels/members`.

**Decisions.**
- **CH-a** For an agent, both it and the person it works for have to be members, as for private projects. In TS one of them is enough for the
  channel, but not for its tasks. An agent that makes a private channel brings its person along.
- **CH-b** What is below a private channel is always private, also if one of the two is put away. In TS one that was put away stays open.
- **CH-c** Closing a channel closes the tasks below its tasks too. In TS those stay open to everyone.
- **CH-d** Members read a task because of the channel only if the channel is why it is private (`issues.closed_by_channel`). In TS a task that
  somebody had made private for themselves is shown to all members once its channel is closed.
- **CH-e** Opening a channel leaves its tasks private, as in TS, and its members keep them.
- **CH-f** Counts are of the tasks that one may read, and the project of a channel is shown to those who may read that.
- **CH-g** Only people of the company can be members, by TS anybody's id. Notes about a channel are shown to those who may read it.
- **CH-i** Whoever is not in the private channel of a task reads neither that nor what is below it, not even as its assignee. So a task there is
  not given to anybody who is not in it. In TS an assignee keeps the tasks below. When a channel is closed, tasks in it stay with whoever has
  them, who cannot read them until let in.
- **CH-j** To close a channel one has to manage every open one below it, and a key has to cover them all. In TS neither is asked.
- **CH-k** A name that is taken by a hidden channel is refused as "not found", so whoever tries names learns that one is taken. Names are one per
  company, so this cannot be hidden, only the rest of it.
- **CH-h** Managed pools are refused until something here works on them.

**Not here.** Filing tasks in channels, their threads, events and claims come next. Until then the settings for handing out tasks are kept only.

**Checks.** Tests in `routes_program_channels.rs`, through the whole server.
