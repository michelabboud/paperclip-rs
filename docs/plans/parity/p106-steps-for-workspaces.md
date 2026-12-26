# P106 · Steps for workspaces that were left behind

Status: landed 2026-12-26 (ed8c2a9). Written 2026-12-26. Mode: production. **Lane** `lane/p106-steps-for-workspaces`, from P105 · **Next** see `HANDOFF.md`

**What it is.** The seven steps of TS under `POST /issues/{id}/recovery-actions/`: `recover-workspace`, `resume-workspace-finalization`, `confirm-run-stopped`, `confirm-controller-stopped`, `confirm-owner-gone`, `retry-workspace-export` and `reconstruct-workspace`.

**How.** `routes_workspace_recovery.rs`. They repair native runs, which keep a coordinator, a saved export and an owner that may be gone. The Rust server has no such runs, and so never asks for one of these. Rights and what is sent are checked as in TS. The answer is the one TS gives when nothing waits for the step: 409 with its code.

**Threats.**
- Somebody says that a program has stopped while it runs, and a second one starts beside it: nothing starts from these steps, and only owners and administrators may say so.
- A task that somebody may not read is probed: it is not found, before anything else is said.

**Decisions.**
- **PW-a** These answers are real refusals and no placeholders: with runs that are programs of the server nothing is left to repair. When native runs come, each step gets its work here.
- **PW-b** What is sent wrong answers 422, as elsewhere on this server (TS: 400).

**Checks.** `routes_workspace_recovery::tests`.
