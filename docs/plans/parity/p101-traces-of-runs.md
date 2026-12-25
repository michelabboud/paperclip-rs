# P101 · What agents' programs tell about their runs

Status: running. Written 2026-12-26. Mode: production. **Lane** `lane/p101-traces-of-runs`, from P100 · **Next** see `HANDOFF.md`

**What it is.** Claude Code and Codex can tell a service, by OpenTelemetry, what they do: prompts, answers, tools, times. A company says once where that goes, and all its agents' programs do it (TS `services/agent-observability.ts`, `routes/agent-observability.ts`).

**Addresses.** All under `/companies/:id/observability`. `GET`, `PUT` and `DELETE` read, save and remove it, `GET /status` says whether it is on, and `POST /test` sends one record and one span and says what became of them. The place is Braintrust (project and key) or any OTLP receiver over HTTP (address and up to 16 headers). Whoever saves names the version they saw; 409 when it is another by now.

**Threats.**
- The key gets out. It is a secret of the company, never answered, sealed in the database, and hidden in the output of runs in each form in which it can show there. What Codex starts does not see the variables with it.
- Somebody changes the address and so gets the saved key. A saved key stays with the scheme, host and port it was given for; elsewhere it has to be given again.
- The test reaches into the server's own network. It goes through the same guard as connections do, and follows no redirect.
- A company tells less than it wants to keep back. Codex is told of it only in the version that is known to obey (`0.170.0`); any other tells nobody.
- An agent changes where it goes. What the company says comes last and removes the agent's own settings.

**Who.** Those who manage connections. Other people of the company see that they may not; everybody, agents too, sees by `/status` whether it is on, but not where it goes.

**Decisions.**
- **TR-a** (differs from TS) A company that never set this up leaves the settings of its agents alone. TS turns their own telemetry off then.
- **TR-b** (differs from TS) Codex gets its settings as `-c` on the command line, after all others, and not as a file in its home. The key is only in the environment.
- **TR-c** Codex tells only when it runs as a command with an AI account of Paperclip, as its home is somebody else's otherwise. The run says so (`agent_observability.unavailable`) and goes on. The same for programs that cannot do it, and when the key cannot be opened.
- **TR-d** (differs from TS) The address is hidden in the output of runs too.
- **TR-e** Each time the key is opened, that is filed as with other secrets.

**Not here.** Programs that Paperclip itself could tell of, and traces of single AI calls (`BACKLOG.md`).

**Checks.** `routes_agent_observability.rs`, `services/agent_observability.rs`, `services/otlp.rs`, `vendor/codex.rs`.
