# P104 · Sign-ins among the secrets

Status: landed 2026-12-26 (ed8c2a9). Written 2026-12-26. Mode: production. **Lane** `lane/p104-sign-ins-among-secrets`, from P103 · **Next** see `HANDOFF.md`

**What it is.** What a connection, a shared AI account or a chat channel signs in with is kept among the secrets of the company. It is given to use, and not to be known: reading it, changing it, or having something else use it takes the right to manage connections. So does choosing a saved secret for a connection or a channel.

**How.** Migration 0185 marks such a secret (`company_secrets.signs_in`) by triggers, whoever writes the reference, and the mark stays. `check_sign_in` (`routes_secrets.rs`) asks for it wherever a value is read by a person or by name, changed, or named anew: in the settings of a new, changed or joining agent, in the environment or a trigger of a routine, in the profile of a managed agent, and when somebody approves that an agent gets a secret. The answer is 403 with `secret_used_by_connection`.

**Threats.** Whoever may hire agents, but not manage connections, must not get a shared key by a way around, nor put another one in its place. Runs that use the account as intended are not touched.

**Decisions.**
- **SI-a** (more than TS) The right is the one that adding a shared account takes. Owners and admins have it.
- **SI-b** What signed in once stays marked, as its key may still open something.
- **SI-c** What an agent or routine names already stays when somebody else changes the rest of it. Who may change an agent can have it use what it has in another way, as in TS.
- **SI-d** Agents never get such a secret by name. What they are given for a run comes with the run.
- **SI-e** Personal secrets are not concerned: only their owner reads them.
- **SI-f** A connection is changed or removed by whoever made it or by those who manage them, as in TS. Its address changes only by them too when it has secrets that somebody else saved.
- **SI-g** Who manages connections is what was saved for them when they joined, as in TS, so that the right can be taken away. The role decides for members for whom nothing was ever saved. Before, it always did.

**Checks.** `routes_secrets::tests`.
