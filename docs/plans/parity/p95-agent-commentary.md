# P95 · What agents say about their work

Status: landed 2026-12-26 (729c5a5). Written 2026-12-26. Mode: production. **Lane** `lane/p95-agent-commentary`, from P94 · **Next** the addresses that are still missing (queued comments, recovery actions)

**What it is.** Two skills that come with Paperclip (`complain`, `suggestion-box`) tell agents to say what hinders them and what could be better. Their script posts to an address that answers 404 here. TS: `routes/agent-commentary.ts`, `services/agent-commentary.ts`, `services/agent-commentary-reader.ts`, `doc/agent-commentary.md`.

**Addresses.**
- `POST /companies/:id/agent-commentary` with `kind`, `body`, `idempotencyKey` and nothing else: 201, or 200 for the same again, 409 for another text with the same key. Only from a run.
- `GET /companies/:id/agent-commentary` (`agentId`, `kind`, `q`, `limit`, `offset`) and `/:id`. People need `commentary:view`, which every role has. An agent reads its own, and all with that right.

**How.** Table `agent_commentary` (0182). In one step: check that the run still works for this agent and that nobody else has its task, look for the key, write the entry and a line without its text in the activity log. A failure of the database is a 503 that tells the agent to go on with its work.

**Threats.**
- A secret of the run gets into a text that many read. What looks like a credential is taken out, and each secret value that the run was given, fetched or proposed itself; the same goes for its log. The server keeps those values only in memory, from the start of the run until it is settled. Where it does not know them (another server started the run) nothing is stored: 503. A run gets at most 1,000 of them and 1 MB.
- Somebody reads of a private task. An entry is shown to who may read its task. When the task is deleted nobody sees it any more.
- An agent speaks for another, or for a run that is over. Agent, run and task come from its token.

**Decisions.**
- **AC-a** (differs from TS) What a run said that had no task is shown to who may see that run: of the timer of an agent only the person that it works for, and admins. TS shows it to all.
- **AC-b** An entry keeps the id of its task without a foreign key, so that it does not look like one without a task when that is deleted.
- **AC-c** The tools `submit_complaint` and `submit_suggestion` belong to the native runtime, which is not built.

**Checks.** `routes_agent_commentary.rs`, `services/run_secrets.rs`.
