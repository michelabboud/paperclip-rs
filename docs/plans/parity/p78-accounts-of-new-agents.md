# P78 · Accounts of new agents, and sign-ins that are left

Status: landed 2026-12-25 (8e1e1f2). Written 2026-12-25. Mode: production. **Lane** `lane/p78-accounts-of-new-agents`, from P77 · **Next** P79 (bringing a company in, P25)

**What it is.** An agent that is made with an AI account in its settings may use it from the start; until now somebody had to let it use the account first. And
a sign-in of a plan that a program renewed while the server was killed is saved when the server finds the folder of that run. TS:
`validateManagedAgentBinding`, `canInstallSharedAiConnectionForNewAgent`, `aiConnectionInstall` in `agent-hiring.ts`. The second part is not in TS.

**Threats.**
- Somebody makes an agent to work with an account that is not for them. A person gives only their own account, or one of the company when they made it or look
  after connections. An agent that makes another one gives only that of whom it works for, or what all agents have.
- A sign-in that somebody put into a folder takes the place of the right one. It has to be of the same account and later, the run has to be one of that agent
  with that account, and the folder is only for the user of the server, as while the run goes on.

**Parts.**
| Part | Where |
|---|---|
| Which connection a new agent gets | `services/agent_accounts.rs` `of_new_agent`, called by `hire` |
| Letting it use that, in the same step as making it | db `install_connection_on` |
| Saving what is left | `agent_accounts::save_left`, called by `run_skills::clear_left` before a folder goes |

**Decisions.**
- **AY-a** A person without an account can make such an agent all the same; the first run asks for it (P76). As in TS.
- **AY-b** Agents do not give accounts of the company that not all agents have, whatever rights they were given. TS lets those do it that manage connections.
- **AY-c** A folder stays when its sign-in could not be saved, and is looked at again: also when the secret of the account is switched off, or cannot be decrypted,
  as either may be put right. It goes when it is of no use, as when the secret was put away.
- **AY-d** A key that is only for some things makes no agent with an account, as it does not get at accounts otherwise. TS only looks at this for the account routes.
- **AY-e** As in TS, an agent is refused when whoever makes it is no member of the company, or when their own account does not go with its program and model.

**Known limits.** A run that begins before the server has looked at the folders still gets the old sign-in, and is refused; the mark goes when the new one is saved.
The test of settings before an agent is made refuses an account of the company that not all agents have.

**Checks.** `services/run_accounts.rs`.
