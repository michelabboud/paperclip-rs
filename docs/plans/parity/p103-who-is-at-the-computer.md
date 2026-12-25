# P103 · Who is at the computer

Status: running. Written 2026-12-26. Mode: production. **Lane** `lane/p103-who-is-at-the-computer`, from P102 · **Next** see `HANDOFF.md`

**What it is.** In `local_trusted` nobody signs in: a request from this computer without a token counts as the person who sits there, who may do everything. Programs of agents are on the same computer. They have a token of their own, and one that sends none is nobody now, as in TS (`middleware/local-agent-process-boundary.ts`).

**How.** Once for each connection the server looks up which process has its other end (Linux: `/proc`, macOS: `netstat` and `ps`), and goes from there to its parents. It is not the person when one of them has the marks of a run in its environment (`PAPERCLIP_RUN_ID` and others), when this server started it, or when nobody can be found.

**Threats.**
- An agent leaves its token out to get more rights. It is refused, also when its tool forgets the variables it was started with.
- The person is taken for an agent and locked out of their own board. A browser and a terminal have no such marks; what cannot be read of a process that hides does not count against it, when its parents can be seen.
- This is no wall. An agent runs as the same user of the system and can reach what that user can. Who does not trust their agents uses `authenticated`, and runs them as somebody else.

**Decisions.**
- **WC-a** (more than TS) Whatever this server itself started is not the person, with or without marks.
- **WC-b** (differs from TS) Inside of Windows (WSL) a browser of Windows comes through a process of the system's administrator that no list shows. That one counts as the person; TS refuses it. Seen on WSL 2 with `nat`.
- **WC-c** On other systems nothing can be looked up, and all stays as it was; the log says so once.
- **WC-d** A server that a run started itself, as when agents work on Paperclip, takes the programs of that run as its person, as in TS.

**Checks.** `services/local_callers.rs`, with real programs on Linux.
