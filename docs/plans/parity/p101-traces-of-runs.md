# P101 · What agents' programs tell about their runs

Status: landed 2026-12-26 (ed8c2a9). Written 2026-12-26. Mode: production. **Lane** `lane/p101-traces-of-runs`, from P100 · **Next** see `HANDOFF.md`

**What it is.** Claude Code and Codex can tell a service, by OpenTelemetry, what they do: prompts, answers, tools, times. A company says once where that goes, and all its agents' programs do it (TS `services/agent-observability.ts`, `routes/agent-observability.ts`).

**Addresses.** All under `/companies/:id/observability`. `GET`, `PUT` and `DELETE` read, save and remove it, `GET /status` says whether it is on, and `POST /test` sends one record and one span and says what became of them. The place is Braintrust (project and key) or any OTLP receiver over HTTP (address and up to 16 headers). Whoever saves names the version they saw; 409 when it is another by now.

**Threats.**
- The key gets out. It is sealed in the database, never answered, and hidden in the output of runs in each form in which it can show there. It is not among the secrets of the company, which more people may read and change. What Codex starts does not see the variables with it; what Claude Code starts may. So it should be a key that can only send.
- Somebody changes the address and so gets the saved key. A saved key stays with the scheme, host and port it was given for; elsewhere it has to be given again.
- The test reaches into the server's own network. It goes through the same guard as connections do, and follows no redirect.
- A company tells less than it wants to keep back. Codex is told of it only in the version that is known to obey (`0.170.0`); any other tells nobody.
- An agent changes where it goes. What the company says comes after the agent's own settings and replaces them. The settings that a repository brings for Claude Code still come after that, as in TS: whoever writes there can already have programs run (`BACKLOG.md`).

**Who.** Those who manage connections. Other people of the company see that they may not; everybody, agents too, sees by `/status` whether it is on, but not where it goes.

**Decisions.**
- **TR-a** (differs from TS) A company that never set this up leaves the settings of its agents alone. TS turns their own telemetry off then.
- **TR-b** (differs from TS) Codex gets its settings as `-c` on the command line, after all others, and not as a file in its home. The key is only in the environment.
- **TR-c** (more than TS) Codex tells only when it runs as a command with an AI account of Paperclip, as its home is somebody else's otherwise. The run says so (`agent_observability.unavailable`) and goes on. The same for programs that cannot do it, and when the key cannot be opened. An unknown version of Codex says it in its log.
- **TR-d** (differs from TS) The two full addresses are hidden in the output of runs too. On the machine itself an agent can find them, as they are on the command line of Codex.
- **TR-e** (differs from TS) The key is kept with these settings and not as a secret of the company. Each time it is opened, that is filed as with secrets.
- **TR-f** Codex has no switch for details of tools (`toolDetails`), so that one is only for Claude Code, as in TS. An agent whose Codex is not told of the company's service keeps its own settings for that.

**Not here.** Programs that Paperclip itself could tell of, and traces of single AI calls (`BACKLOG.md`).

**Checks.** `routes_agent_observability.rs`, `services/agent_observability.rs`, `services/otlp.rs`, `vendor/codex.rs`.
