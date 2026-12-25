# P77 · AI accounts that are used up

Status: landed 2026-12-25 (8e1e1f2). Written 2026-12-25. Mode: production. **Lane** `lane/p77-used-up-accounts`, from P76 · **Next** P78 (accounts of new agents)

**What it is.** When a provider says that an account is used up, other runs of the agent with the same account are not started, as they would only be told the
same. They wait until the account is free, or until the agent works with another one. TS: `heartbeat/provider-limit-wait.ts`, `native-startup-retry.ts`.

**Threats.**
- An agent says that its account is used up to hold others back. Only runs of the same agent go by it, and never longer than a day.
- Work waits for something that is not true any more. Whoever starts the agent by hand is not held, nor is a talk; a run that goes well ends the wait for
  the ones after it.
- Somebody learns from the wait whose account it is. It names the ids of the account, as the run itself does, and neither its name nor its owner.

**Parts.**
| Part | Where |
|---|---|
| Until when an account is used up, holding, letting go | db `used_up.rs` |
| The run that comes after | db `run_retries.rs`, `Ended::Held` |
| When it happens | `services/used_up_accounts.rs`, called before a run takes its task |
| Letting go | the settings of the agent, the usual account of a person, a connection that is revoked or archived |

**A run that waits** ends as `cancelled` with `provider_limit_wait` and `providerLimitWait` (`resetAt`, `resetReported`, `grantId`, `connectionId`,
`sourceRunId`), and the next one is there with the reason `ai_connection_pool_wait`. The run that heard it keeps `retryNotBefore`.

**Decisions.**
- **AX-a** What an agent heard counts for a day. Without a time it is tried again an hour later. Both as in TS.
- **AX-b** Waiting is not counted as trying, so that work does not end by waiting.
- **AX-e** A run that waited goes by the rules of a first run and keeps what it was woken for: a comment on a task that is in review, set aside or blocked is
  still heard. Tried again by hand, it is not held.
- **AX-f** A limit that was heard without an account of the company is that of the host's sign-in for one program, and does not hold back another one.
- **AX-c** Only runs of the same agent say something about an account. Others with the same account each hear it once themselves. TS does the same.
- **AX-d** When it cannot be found out whether an account is used up, the run goes on: the provider says it then.

**Known limits.** Pools of accounts that take turns come with the plugins (W5-22): in TS a plugin chooses the account, and they are off unless an operator turns them on. The time a provider gives outside of its words, in a header, is not read.

**Checks.** `services/used_up_accounts.rs` with whole runs, `run_retries.rs` in the db for the time of the next one.
