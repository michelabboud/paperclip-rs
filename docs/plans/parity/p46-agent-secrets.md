# P46 · Company secrets for agents

Status: landed 2026-12-25 (867f8a2). Written 2026-12-25. Mode: production. TS: `resolveAdapterConfigForRuntime` in `services/secrets.ts`.

**Goal.** A variable of an agent can stand for a company secret (`secret_ref`). It was saved, and no run ever got it.

**Threat sketch.** Who can change an agent can have it use any company secret, as in TS. A run gets only what is bound to the agent under that
name; the binding is made when the settings are saved. A run without trust needs leave for the binding. The value is masked in what the run
writes, as all of its variables. Names of the server that are not masked, such as `PAPERCLIP_API_URL`, cannot hold a secret. Each use is filed with the run and the person.

It works as for routines (P10 S5d), whose code it shares: the newest version or the one that was chosen, and a secret that is gone, turned off or
not bound fails the run and says so. What a routine sets goes over what the agent has. The test of the settings (P45) uses them as well.

**Decision.** **AS-a** Only among the variables. A secret as any other setting, such as the key of a gateway, stays in the backlog.

**Checks.** `a_routines_run_finds_its_environment` in `tests/task_privacy_routes.rs`.
