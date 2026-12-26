# P104 · Sign-ins among the secrets

Status: running. Written 2026-12-26. Mode: production. **Lane** `lane/p104-sign-ins-among-secrets`, from P103 · **Next** see `HANDOFF.md`

**What it is.** What a connection, a shared AI account, a chat channel or a managed agent signs in with is kept among the secrets of the company. It is given to use, and not to be known: reading it, giving it a new value, or having something else use it takes the right to manage connections.

**How.** `Store::secret_ever_signed_in` says what a secret belongs to. `check_sign_in` (`routes_secrets.rs`) asks it wherever a value is read by a person or by name, replaced, or named anew: in the settings of a new or changed agent, in the environment of a routine, and when somebody approves that an agent gets a secret. The answer is 403 with `secret_used_by_connection`.

**Threats.** Whoever may hire agents, but not manage connections, must not get a shared key by a way around. Runs that use the account as intended are not touched.

**Decisions.**
- **SI-a** (more than TS) The right is the one that adding a shared account takes. Owners and admins have it.
- **SI-b** A connection that ended counts too, as its key may still open something.
- **SI-c** What an agent or routine names already stays when somebody else changes the rest of it.
- **SI-d** Agents get such a secret by name never. What they are given for a run comes with the run.
- **SI-e** Personal secrets are not concerned: only their owner reads them.

**Checks.** `routes_secrets::tests`.
