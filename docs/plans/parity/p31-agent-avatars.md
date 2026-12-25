# P31 Pictures of agents

Status: landed 2026-12-25 (b42bf85), written 2026-12-25. Follows W2-10; needs W2-06 (files). TS: `routes/agent-avatars.ts`,
`routes/agent-profile-avatar.ts`, `services/agent-avatars.ts`, `services/agent-profile-avatar.ts`,
`packages/shared/src/agent-appearance.ts`.

## Goal

Each agent has a character with colors of its own, drawn in nine poses, and everything that shows an agent says which.
A person who may configure the agent, or the agent itself, can put a picture there instead and have the character back.

## Threats

- An uploaded picture is read by a decoder: a small file may ask for much memory, or be something else than it says.
- A picture may hold more than is seen: the place it was taken, or a script behind it.
- `appearance` names a file. Whoever sets it by the settings, a rollback or an import must not get a file of somebody else.
- The characters are drawn for anybody without a login, so drawing must not keep the server busy.

## Steps

1. `appearance.rs` in the domain crate: colors, versions, what a request may say. Migration 0155; agents that are there
   get the character that TS derives from their id.
2. `scripts/agent-avatars`: the shapes, taken once from the original renderer ([ADR 0003](../../adr/0003-characters-from-packed-shapes.md)).
3. `services/agent_pictures.rs`: draws a character, makes an uploaded picture anew.
4. `routes_agent_avatars.rs`: `GET /agent-avatars/:version/:palette/:file`, `PUT /companies/:id/agents/:id/avatar`.
5. `appearance` and `avatarUrl` in agents, live runs, the overview, the history of settings, exports and imports.

## What differs from TS

- **AV-a** The characters are drawn from packed shapes. Against the pictures of TS no pixel is off by more than 40 of
  255, and the mean is below 3.
- **AV-b** Drawn pictures are kept in memory (16 MB), not in the storage. Two are drawn at once; who waits for more than
  10 seconds gets 503. TS counts for each client. Here one client
  can hold up other sizes and poses, but not the pictures that `avatarUrl` names: those have their own turn and stay.
- **AV-c** A picture that somebody uploaded is not exported; the export says so and has the character.
- **AV-d** An agent changes its own picture by the picture route only, not by `appearance` in its settings.
- **AV-e** Color profiles in an uploaded picture are dropped, not converted.
- **AV-f** Earlier pictures of an agent stay, so that its settings can go back to them.
- **AV-g** A JPEG that is cut short is taken, and the missing part is gray. TS refuses it. A PNG or WebP is refused.

- **AV-h** An import whose `appearance` is unknown gets another character and a warning. TS refuses the import.

Tests: `appearance.rs`, `services/agent_pictures.rs`, `routes_agent_avatars.rs`.
