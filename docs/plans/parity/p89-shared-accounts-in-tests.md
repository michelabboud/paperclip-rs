# P89 · Accounts of the company in the test of a new agent

Status: landed 2026-12-26 (bbeb665). Written 2026-12-25. Mode: production. **Lane** `lane/p89-shared-accounts-in-tests`, from P88 · **Next** P90 (reports of costs)

**What it is.** Before an agent is made, its settings can be tested (P45), also with an AI account. An account of the company that not all agents have was refused there, though whoever tests may give it
to the new agent (P78). Now the test and the making of an agent go by the same rule. TS: `canInstallSharedAiConnectionForNewAgent`, as `test-environment` in `routes/agents.ts` asks it.

**Threats.**
- Somebody tests with an account that they could not give an agent, and has their own program read its key. The test asks the same function as the making of an agent: whoever connected the account, or
  looks after connections, and nobody who only looks on.
- An agent that is saved is tested with an account that it does not have. There nothing changes: it has to have it.
- A key of a person that is only for some things. It tests with no account, as it makes no agent with one. This holds for an agent that is there and has an account, too.

**Parts.** `services/agent_accounts.rs` (`for_new`, `whole_key`), `services/setup_test.rs`, `routes_adapters.rs`.

**Checks.** `services/run_accounts.rs`: the test and the making of an agent give the same answer for each role and right, and the program gets the key only then.
