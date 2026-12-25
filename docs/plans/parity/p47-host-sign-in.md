# P47 · Whether programs are signed in here

Status: landed 2026-12-25 (867f8a2). Written 2026-12-25. Mode: production. TS: `GET /companies/:companyId/adapters/:type/auth-signal`,
`GET /companies/:companyId/claude-oauth-token-status` and `POST /agents/:id/claude-login` in `routes/agents.ts`. It is the part of the
sign-in to programs (P22) that works on the machine of the server.

**Goal.** Whoever sets up an agent sees whether Codex is signed in here and whether they saved a sign-in to Claude, and an administrator can start the one of Claude Code.

**Threat sketch.** An account of this machine serves the agents of all companies, so only administrators may change it. TS lets all who may make
agents. Whether Codex is signed in is told to people who may make agents, as `present` or `absent` and nothing else. The secret with a sign-in to
Claude is told only to its owner, as its id and version. All other people get the same 404, and agents a 403. A sign-in is filed before it starts, gets none of
the agent's secrets, and ends after five minutes or when whoever asked goes away. What it wrote is told without secrets.

**Decisions.**
- **HS-a** A sign-in to Claude that others put into an environment is not looked for, as runs here get no variables of an environment. For
  another environment than this machine the answer is `unknown`.
- **HS-b** Codex is looked for only in the home of the server's user, where runs find it: Claude, Codex
  and Grok get that home now. With it their `git` and `gh` also use the settings and sign-ins of that user, as in TS. TS also has a home for each company.
- **HS-c** The address to sign in at is told whole. TS cuts it at the question mark.
- **HS-f** As in TS, a sign-in of Claude Code on this machine does not count as `present`; only a saved one does.
- **HS-d** One sign-in at a time. A second one gets a 409.
- **HS-e** The sign-in sessions of P22 and P23 run in a sandbox that a plugin provides. There is none here yet, so they follow with those.

**Checks.** Tests in `routes_sign_in.rs`.
