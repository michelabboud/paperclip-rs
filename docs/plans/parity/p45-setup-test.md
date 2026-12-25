# P45 · Whether an agent could work

Status: landed 2026-12-25 (867f8a2). Written 2026-12-25. Mode: production. TS: `POST /companies/:companyId/adapters/:type/test-environment` in
`routes/agents.ts` and `testEnvironment` of each adapter. It is the second part of the adapter checks (P21).

**Goal.** Before somebody saves an agent, or when one does not work, they press "Test" and see what is wrong.

**Threat sketch.** Who may make agents makes the server start a program with settings of their choice. They could do the same by making the
agent and giving it a task, and need the same rights here: `agents:create`, for a saved agent `agents:configure` too, and administrators for
settings that read files of the host, saved or sent. Of personal secrets a test uses only those of who runs it, and of the company's only those bound to the agent. What was masked is put back only for the same
agent and the same type. The answer tells an error in at most 300 characters, without secrets. Each test is filed before it begins. At most four programs answer at a time.

**The answer** is `{ adapterType, status, checks, testedAt }`, `status` being the worst of the checks: `pass`, `warn` or `fail`. For programs
on the host the checks are the folder, the settings, whether the program is there, whether a key is set, and whether it says hello. It is
started as a run starts it, for at most 45 seconds (`helloProbeTimeoutSec`, up to 120), not in a saved session. Without a `cwd` it gets an empty
folder. A command with another name than the usual is not started, nor one for ACP. A folder that is not there is an
error, as a run does not make it (TS does). For all other types only the settings are checked.

`testCredentials` are keys for this test only. They are not saved.

**Decisions.**
- **ST-a** One test for all programs, by the adapter that runs them. TS has one for each, which can pass while a run fails.
- **ST-b** Saved AI connections and environments other than this host are refused, as agents cannot use them here.
- **ST-c** Secrets among the variables are used only for a saved agent, to which they are bound. Else there is a warning.
- **ST-d** `GET …/auth-signal` comes with the sign-in to programs (P22), as it tells of those.

**Checks.** Tests in `routes_adapters.rs` (a program that says hello, is not signed in, is not there, is another one; who may test) and
`services/setup_test.rs` (what counts as hello, why it failed).
