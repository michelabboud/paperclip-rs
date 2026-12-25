# P53 · Programs from outside: who they are

Status: landed 2026-12-25 (d5f0f6a). Written 2026-12-25. Mode: production. First part of what programs from outside need ("headless" in TS). TS: `routes/headless-identity.ts`,
`services/headless-identity.ts`, the first half of `services/headless-common.ts`.

**Goal.** A program that nobody here starts can work in a company: it asks which company and who it is, and it becomes an agent with a key of
its own. All later addresses for programs (channels, events, claims) build on this.

**Threat sketch.** Whoever may use a key for programs must not get more with it: one key could make another without its limits, a name in a header
could pass for an agent, or an address that does not know of limits could let a limited key in. So a key that is limited to actions or channels is
refused wherever limits are not looked at, which is the default (`board_key_actor`). A limited key makes no key unless it may do just that, and
never when it is limited to a name or a channel. A name in a header is no proof: it cannot be that of an agent. A company that one may not see is
"not found", as everywhere.

**How.** `Caller` (`services/programs.rs`) is `Actor` for programs, with the limits of the key, the name and the scopes that were sent. An address
asks `Caller::known(company, action)`. Scopes are in `services/program_scopes.rs`. Agents of type `headless` are never started here:
`runtimeConfig.heartbeat.wakeOnDemand` and its older names are respected now for all agents, which they were not (`outside_agents.rs`).

**Decisions.**
- **PI-a** A key can now have `{actions, channels}`, as in TS, or the plain list (`read`, `write`) as before. Other names in it are refused, as
  they would look like a limit and be none. A key with the plain list cannot make keys, as before.
- **PI-b** An agent that nobody starts gets no note of what it would have been started for. TS files a skipped request. It finds its tasks by asking.
- **PI-c** Its key works for the person who made it. In TS, a key made by the local operator works for the person the company names.
- **PI-d** The first company of a new machine is made only for the local operator, and complete as by `POST /api/companies`. In TS it has no owner.
- **PI-e** Such an agent is nobody's first agent to talk to.
- **PI-f** A key with an end date can make an agent key without one, as in TS: whoever has it may make agents anyway.
- **PI-g** Limited keys get only to the addresses in `FOR_PROGRAMS` (`services/programs.rs`). The gate before all addresses knows them too. A limited
  key can be given up with itself (`POST /api/cli-auth/revoke-current`), one that only reads cannot, as before.
- **PI-h** Checking out a task for such an agent works, as it starts nobody. A start by hand answers 202 `skipped`, a skill test is refused.

**Not here.** Channels, the numbered log of events, claims and the short addresses for tasks come next.

**Checks.** Tests in `program_scopes.rs`, `outside_agents.rs`, `redaction.rs` and `routes_program_identity.rs`, some through the whole server.
