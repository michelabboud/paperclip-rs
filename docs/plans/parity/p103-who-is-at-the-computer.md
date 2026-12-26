# P103 · Who is at the computer

Status: landed 2026-12-26 (ed8c2a9). Written 2026-12-26. Mode: production. **Lane** `lane/p103-who-is-at-the-computer`, from P102 · **Next** see `HANDOFF.md`

**What it is.** In `local_trusted` nobody signs in: a request from this computer without a token counts as the person who sits there, who may do everything. Programs of agents are on the same computer. They have a token of their own (the server makes the secret for it once and keeps it in `secrets/run-tokens.key`, unless `PAPERCLIP_SIGNING_SECRET` is set), and one that sends none is nobody now, as in TS (`middleware/local-agent-process-boundary.ts`).

**How.** Once for each connection the server looks up which process has its other end (Linux: `/proc`, macOS: `netstat` and `ps`), and goes from there to its parents. It is not the person when one of them has the marks of a run in its environment (`PAPERCLIP_RUN_ID` and others), when this server started it, or when nobody can be found. Making an account asks the same.

**Threats.**
- An agent leaves its token out to get more rights. It is refused, also when its tool forgets the variables it was started with.
- The person is taken for an agent and locked out of their own board. A browser and a terminal have no such marks; what cannot be read of a process that hides does not count against it, when its parents can be seen.
- This is no wall. A program that cleared its variables and whose parents ended all, or one of Windows that outlived what started it, cannot be told from one of the person. An agent runs as the same user of the system and can reach what that user can. Who does not trust their agents uses `authenticated`, and runs them as somebody else.

**Decisions.**
- **WC-a** (more than TS) Whatever this server itself started is not the person, with or without marks. Services of workspaces outlive it and have a mark of their own.
- **WC-b** (differs from TS) Inside of Windows (WSL) a browser of Windows comes through a process of the system's administrator that no list shows. That one counts as the person, unless a program of Windows that an agent started, or one of the administrator, runs at that time; TS refuses it always. A container that an agent starts with the network of the host counts as the person too: who may start one is an administrator already. Seen on WSL 2 with `nat`.
- **WC-c** On other systems nothing can be looked up, and all stays as it was; the log says so once.
- **WC-e** What some programs have open cannot be read (`sshd`, keepers of keys). All of those that have parents must be the person's; one without parents says nothing, as such run all the time and nobody could come in by `ssh -L` (TS refuses). So one of an agent that hides and lost its parents is not told apart either.
- **WC-f** An answer that could not be found out, or a refusal that is a guess (WC-b, WC-e), is not kept: the next request asks again. A format of `netstat` that nobody knows counts as in WC-c.
- **WC-d** A server that a run started itself, as when agents work on Paperclip, takes the programs of that run as its person, as in TS.

**Who has to use a key or sign in now.** As in TS, the server sees none of these as the person: a browser of somebody else than the user the server runs as (a system service with a user of its own), one outside of the container that the server runs in, and maybe one of Windows where WSL has the network mode `mirrored` (not tried). The log names both ways out.

**Checks.** `services/local_callers.rs`, with real programs on Linux.
