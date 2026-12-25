# P15 Agent settings history and permissions

Status: running, 2026-12-25. Covers `GET /agents/:id/configuration`, `GET /companies/:companyId/agent-configurations`,
`GET /agents/:id/config-revisions`, `GET …/config-revisions/:revisionId`, `POST …/:revisionId/rollback` and
`PATCH /agents/:id/permissions`. TS: `routes/agents.ts` 4285-4570 and 5240-5320, `services/agents.ts`,
`services/agent-configuration.ts`, `lib/agent-records.ts`, `lib/agent-permissions.ts`. P16 builds on it.

## Threat sketch

- History keeps secrets somebody removed, or shows them. They are masked before they are saved, and again when shown.
- Going back is a way around the checks of an ordinary change. It takes the same right and runs the same code.
- Somebody gives an agent a right they do not have, or brings one back into the company that was taken out.
- An agent widens what it, or another one, may do. Only people use the two routes that change something.

## Decisions

- **S-1. Whoever writes settings notes the change**, in the same transaction: an ordinary change, a budget, a secret
  proposal, a renamed skill, a deleted secret, going back. TS notes only some of these.
- **S-2. A changed secret is noted as a change**, without either value. TS compares what is masked, and misses it.
- **S-3. Until the server has said how to mask, the store hides all of it.** A forgotten call shows too little.
- **S-4. Going back keeps the secrets of today.** TS refuses every revision with a masked value, which is each one of
  an agent with a plain variable. The answer and the feed name each setting that stayed, as a whole command or address
  with a secret in it is one. A secret the agent does not have any more is refused, as nothing could be put there.
- **S-5. Going back is for people**, as other changes of settings are here, and not to another kind of adapter, which
  cannot be changed here yet. Settings that read instructions from a folder of the host take an administrator, both ways.
- **S-6. An agent sees its own settings; those of others with `agents:read`, `agents:configure` or
  `agents:suggest-changes`** and standard trust, as in TS.
- **S-7. `configurationRevision` marks a version** and a change can name the one it was made from
  (`expectedConfigurationRevision`). It is keyed, so that nobody can try out secrets against it.
- **S-8. An agent that waits for its approval keeps its settings and permissions**, as in TS, and no other status is a
  way round it. An accepted proposal of a secret still adds that secret.
- **S-9. Nobody reports to somebody who reports to them**, as in TS. Going back could make such a circle.
- **S-10. Permissions are changed by people who may create agents.** In TS a CEO agent may too. Letting an agent assign
  tasks takes that right oneself. An agent whose membership is not active is refused; TS makes it active again.
- **S-11. The list has the newest 100 changes.** TS has all of them. Each one can still be read by its id.
- **S-12. A monthly budget in an ordinary change sets the spending limit too**, as in TS. Only its own route did here.

## Not in this step

- Pictures of agents in the history (since in [P31](p31-agent-avatars.md)), and the kind of adapter as something that can be changed.
