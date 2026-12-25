# P74 · Agents work with the company's AI accounts

Status: landed 2026-12-25 (75c387d). Written 2026-12-25. Mode: production. TS: `services/ai-connection-runtime.ts`, `select` of `services/ai-connections.ts`,
`services/ai-provider-routing.ts`, `services/heartbeat/execution-configuration.ts`.

**Goal.** The settings of an agent name an AI connection (`runtimeConfig.aiConnection`): the one that whoever it works for chose, one of the company, or one
of a person. Its runs then sign in with that and with nothing else, and the costs say whose account it was.

**Threat sketch.** Who: a member who wants to work at the cost of somebody else, a project that wants to have the key, an agent, and whoever finds what a
stopped server left. Through: the ids in the settings, the settings of the project and of the agent, and the files of a run. They must not work with an
account that is not shared with the person of the run, have the key sent to another address, find the key after the run, or read what an agent said for
somebody else.

**How.** When a run begins, the account is looked up and all rights with it: the person and the owner are still in the company, the account is shared with the
person and installed for the agent, it works, and it goes with the program and the model. Then it is opened, which is listed, and put where the program looks:
variables, or files in a folder of this run alone. Other sign-ins of the settings are left out. The folder goes with the run.

**Decisions.**
- **AR-a** Rights are looked up at each run, not only when an agent is saved: they change in between.
- **AR-b** Claude, Codex and Grok keep the usual `HOME` and only get another folder for their own files, so that tools of a project (Rust, Node) still find
  theirs. Others look for sign-ins in `HOME`, and get an empty one with the way to the git and GitHub settings of the server's user, if they are trusted. TS
  gives all of them an empty one.
- **AR-c** What an agent said with an account stays, in a folder for this agent, account and person, so that the next run goes on with it. In TS each run on
  the host begins anew.
- **AR-d** Variables of AWS and Google that tools need stay, unless the account is one of that cloud. TS leaves out all of them.
- **AR-e** A run does not begin when its settings, or those of the project, send the program to another address or sign in otherwise (as in TS). Settings in
  the home of the server's user are no reason, as the program does not read them then. More files are looked at than in TS, for the programs that read them,
  the addresses of the providers are always said, and Claude has to use its CLI engine.
- **AR-f** A sign-in that a program renewed is saved before the folder goes, if it is of the same account and later than the one that is saved.
- **AR-g** `runtimeConfig` counts when an agent is made, too. It was left out without a word before.
- **AR-h** An account of somebody is given to an agent only by whoever may use it. The choice "whoever it works for" needs no account yet.
- **AR-j** Programs that keep their talks with their account's folder (OpenCode, Gemini and Hermes) begin anew at each run with an account.
- **AR-i** The test of a setup works with the account, and an agent that tests one with those of its person.

**Known limits.** Pools of accounts, signing in to plans, GitHub Copilot and Antigravity are not here. When the server is killed during a run, a sign-in that
was renewed just then is lost. A new agent can only be given a named account that the whole company has installed. A run that waits for an account asks nobody
for one yet (TS connection requests).

**Checks.** Tests in `services/run_accounts.rs` (with a program that writes down what it is given) and `services/agent_accounts.rs`. No real provider was
asked.
