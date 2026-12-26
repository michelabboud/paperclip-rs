# P108 · Switching adapters off

Status: landed 2026-12-26 (88008b5). Written 2026-12-26. Mode: production. **Lane** `lane/p108-adapters`, from P107 · **Next** see `HANDOFF.md`

**What it is.** The rest of TS `routes/adapters.ts`: `GET`, `PATCH` and `DELETE /adapters/{type}`, `install`, `override`, `reload`, `reinstall` and `ui-parser.js`.

**How.** `routes_adapter_switches.rs`, `paperclip-db/src/adapter_switches.rs`, migration `0186_disabled_adapters`. An administrator of the instance switches a kind of adapter off. New agents cannot have it then, in whichever way they come: hired, set up as a built-in agent, with a company or a team that is imported, by a request to join, or with the first setup. It cannot be tested for one either. Agents that have it go on. Every company gets a log entry.

**Threats.**
- Somebody in one company changes what all companies can use: only administrators of the instance do, and not where `PAPERCLIP_HIDDEN_SETTINGS` names `instance.adapters`.
- Code of others gets into the server: none is loaded.

**Decisions.**
- **PY-a** (differs from TS) Adapters of others are not supported. In TS they are npm packages that run inside its server, which a Rust program cannot do. `install` answers 422 with `adapter_code_not_supported`; the others answer as TS does when nothing is installed. A program of one's own can be an agent through the `process` and `http` adapters.
- **PY-b** (differs from TS) The switches are in the database and not in `adapter-settings.json`.

- **PY-c** (stricter than TS) This holds for all kinds. TS asks on some of these ways only for those with its own runner. Agents of programs from outside have no adapter of ours, so they come as before.
- **PY-d** `acpx_local` and `paperclip_runner` are no kinds that can be switched, as this server does not offer them.

**Checks.** `routes_adapter_switches::tests`, and a test named `…_that_is_switched_off` at each way in.
