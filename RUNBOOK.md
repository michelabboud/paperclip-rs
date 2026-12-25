# Runbook — paperclip-rs

Operating notes for the Rust port: ports, databases, start/stop, data
directories, backup, and troubleshooting. Behavior below describes the
code as implemented for Phase 1 unless a section says Phase 1.5 or
Phase 2. Architecture intent lives in [ARCHITECTURE.md](ARCHITECTURE.md);
where code and that document disagree, this runbook follows the code
and says so.

## 1. Ports (troll)

Ports on this machine are coordinated by `troll`, not by convention
alone. Never hand-write registry or claim files — troll owns them.

### Permanent claims

| Variable | Port | Claim |
| --- | --- | --- |
| `PORT_SERVER` | 3100 | project `paperclip-rs`, service `server`, bind `127.0.0.1`, web `/api/health`, content tag `fde2316c02d436b5` |
| `PORT_UI` | 10000 | component `ui` under project `paperclip-rs`, content tag `3d555c27d7f98ed2` |

3100 is also the server's built-in default when `PORT` is unset. The
claim matters because it reserves the number for this project and lets
any operator see who owns it and what is listening.

Useful read-only commands:

```sh
troll env paperclip-rs          # PORT_SERVER / PORT_UI assignments
troll check 3100 --json         # claim, content tag, container, web URL
troll check 10000 --json
troll explain 3100 --json       # claims + leases + live listener + red zones + next step
troll list --drift --json       # claims whose listener disagrees
troll doctor --json             # registry health
```

To change a claim, edit it — never release and re-claim (editing keeps
the port allocated and preserves history). Read the current tag with
`troll check`, then pass it as `--tag` to `troll edit` so a concurrent
edit is caught instead of overwritten. Before releasing any permanent
claim, confirm it with `troll check PORT --json` and pass its tag with
`--if-tag`; review dependent projects before using `--force-shared`.
Release never stops a running process.

### Temporary runs (leases)

For a short-lived run that needs its port number before it starts —
for example a second server instance for a manual test — take a lease
instead of a permanent claim:

```sh
troll with --project paperclip-rs --purpose dev -- cargo run -p paperclip-server
```

`troll with` leases a port, sets `PORT` (and `TROLL_PORT`) in the
child's environment, and attempts to release the lease when the child
exits. The server reads `PORT`, so no code change is needed.

For manual leases, keep the `port` and `leased_at` from your own
`troll lease --json` reply and pass both when renewing or releasing:

```sh
troll lease --project paperclip-rs --purpose dev --json   # note port + leased_at
troll renew "$LEASE_PORT" --leased-at "$LEASED_AT" --for 1h --json
troll release "$LEASE_PORT" --leased-at "$LEASED_AT" --json
```

If you have lost your `leased_at`, do not guess and do not release by
port alone — a lookup may show someone else's replacement lease. Let
the lease expire instead.

### Tests

Tests bind port 0 (or use tower `oneshot` without a socket) and
register nothing with troll. Ephemeral ports are read back from the
OS-assigned listener; a leased or claimed port in a test is a bug.

### Sandbox note

Inside the agent shell sandbox, troll's registry
(`~/.config/fleet/ports/`) is read-only and commands fail with
`could not open registry lock ... Read-only file system`. Run troll
commands outside the sandbox (escalated shell) when you need the live
registry. Nothing about the claims changes because of this; it is a
permission boundary of the sandbox only.

## 2. Databases

### Owner consent rule (read first)

**Never use an existing Postgres, Redis, or any existing database
without the explicit consent of its owner for that exact instance.**
This applies to discovery too: do not probe default ports, try
well-known credentials, or fall back to a database you found running.
The only databases paperclip-rs may touch are:

- the embedded SQLite file it creates itself (below), and
- a Postgres instance the operator deliberately names in
  `DATABASE_URL` because they own or are authorized to use it.

There is no Redis anywhere in Phase 1 — no dependency, no code path,
no fallback. If a runbook, script, or test seems to need one, stop.

### Dev default: embedded SQLite

With `DATABASE_URL` unset, the server uses an embedded SQLite file
and creates its parent directory on first start. Which file depends
on the entrypoint — this divergence is real in the current code:

- **Direct server** (`cargo run -p paperclip-server`):
  `$PAPERCLIP_HOME/data/paperclip.db` (`sqlite://…?mode=rwc`).
- **CLI onboard / CLI run**: `onboard -y` writes an instance `.env`
  naming `$PAPERCLIP_HOME/instances/default/paperclip.db`, and the
  CLI's `env` output reports that instance path as the default.

So after `onboard -y`, the CLI-started server opens the instance
file; a direct server started without that `.env` in scope opens the
`data/` file instead. They are different databases. Before debugging
"my data disappeared", check which file the running process opened:
the server logs its `database=` value at startup, and
`paperclipai env` prints the CLI view. When in doubt, set
`DATABASE_URL=sqlite:///absolute/path/paperclip.db` explicitly — an
explicit value always wins over `.env` and defaults.

### Tests

Test stores are in-memory SQLite (`Store::connect_memory`, a single
connection to `sqlite::memory:`) or throwaway temp files. Tests never
share the dev database file and never need a running Postgres.

### Postgres (operator-authorized only)

Postgres is the production target. It is selected only when the
operator sets it explicitly:

```sh
DATABASE_URL=postgres://paperclip:…@…:5432/paperclip cargo run -p paperclip-server
```

The server never probes for, auto-discovers, or silently falls back
from Postgres. Unknown URL schemes fail with the driver error rather
than quietly using SQLite. `DATABASE_MIGRATION_URL` is named in
ARCHITECTURE.md but is not read by the current code — migrations run
over the same connection as the app.

## 3. Start and stop

### First run (optional onboarding)

```sh
cargo run -p paperclip-cli -- onboard -y
```

This writes the default instance `config.json`, `.env`, and
`secrets/master.key` (0600) under `$PAPERCLIP_HOME/instances/default/`
and preserves files that already exist. Without `-y` it prints a dry
run and writes nothing.

### Build both binaries before `run`

`paperclipai run` does not embed the server. It execs a sibling
`paperclip-server` binary (next to the CLI executable, or
`$PAPERCLIP_SERVER_BIN` if set) because Rust cannot import its own
binary in-process. `cargo run -p paperclip-cli -- run` alone leaves
no sibling server next to the freshly built CLI, so build both first:

```sh
cargo build -p paperclip-server -p paperclip-cli
cargo run -p paperclip-cli -- run
# or point at a server built elsewhere:
PAPERCLIP_SERVER_BIN="$PWD/target/debug/paperclip-server" \
  cargo run -p paperclip-cli -- run
```

`run` first executes the CLI's doctor checks (config, port
availability, home writability) and refuses to start if they fail;
`--force` skips that gate. It also writes `runtime-info.json`
(pid + port) in the instance directory while the server is up.

### Direct server

```sh
cargo run -p paperclip-server
# explicit overrides:
PORT=3100 HOST=127.0.0.1 cargo run -p paperclip-server
```

Defaults: bind `127.0.0.1:3100`, `local_trusted` mode. `cargo run`
forwards signals to the server; the CLI `run` path forwards one
SIGINT/SIGTERM to its child and exits with the child's status (or
128 + signal number).

### Health check

```sh
curl http://127.0.0.1:3100/api/health
```

### Stop

Send Ctrl-C or SIGTERM to the foreground process (CLI or server).
The server shuts down gracefully via axum's graceful shutdown: it
stops accepting new work, drains in-flight requests, stops running
agent commands and stores their results. That wait is limited to 135
seconds. A second Ctrl-C or SIGTERM sent more than two seconds after
the first kills the running agents and exits at once. Exit codes: 0
after a clean stop, 1 when the 135 seconds ran out, 130 or 143 after
a second signal. Interrupted runs are marked cancelled and are not
started again; wake the agent to continue. Jobs of workspaces are
stopped as well and filed as failed. Work cut off without a
clean stop is recovered about a minute later by a running server. Do not reach
for SIGKILL first — a killed process can leave the SQLite WAL
uncheckpointed (recoverable, but avoidable).

When wrapping the server in a container or service unit (packaging
is Phase 2 — there is no `paperclipai service` command yet), allow
up to 150 seconds for stop:

```yaml
# docker compose
stop_grace_period: 150s
```

```ini
# systemd unit (Phase 2 packaging)
TimeoutStopSec=150s
```

## 4. Data directory layout

`PAPERCLIP_HOME` defaults to `~/.paperclip-rs`, deliberately distinct
from upstream Paperclip's `~/.paperclip` so both installs can coexist
on one machine. Current layout:

```text
$PAPERCLIP_HOME/                      (default ~/.paperclip-rs)
├── .env                              loaded by the server (no-override) when PAPERCLIP_HOME is set
├── context.json                      CLI connection profiles (apiBase/companyId/apiKey)
├── data/
│   └── paperclip.db                  direct-server default SQLite file (+ -wal/-shm sidecars)
├── run-folders/                      0700, folders of runs that have no other ("Folders of runs")
├── runtime-service-logs/             0700, logs of services ("Services of workspaces")
└── instances/default/                (or -d/--data-dir DIR)
    ├── config.json                   server.port / server.bind / database.mode (onboard)
    ├── .env                          PORT/HOST/PAPERCLIP_HOME/DATABASE_URL (onboard)
    ├── paperclip.db                  onboard/CLI-default SQLite file (+ -wal/-shm)
    ├── secrets/
    │   └── master.key                0600, generated once by onboard -y; never regenerate it
    └── runtime-info.json             pid/port while `paperclipai run` is active; removed on exit
```

Logs go to stdout/stderr through `tracing` (filter with `RUST_LOG`);
the server binary does not create a `logs/` directory. ARCHITECTURE.md
describes an `instances/<id>/{config, db, logs/, data/}` layout — the
table above is what the current code actually creates.

Precedence for server config: real environment > `.env` (loaded with
no-override semantics) > built-in defaults.

## 5. Sandbox build note

Inside the agent shell sandbox, cargo's default cache locations are
not writable. Point `CARGO_HOME` at the writable temp tree for
sandboxed builds:

```sh
CARGO_HOME=/tmp/pl-cargo-home cargo build --workspace
CARGO_HOME=/tmp/pl-cargo-home cargo test --workspace
```

Expect a one-time re-download of crates into that home. Outside the
sandbox, the normal `CARGO_HOME` works and this override is
unnecessary. Builds still write artifacts under `./target` in the
workspace.

## 6. Backup

Always take a backup with the server stopped, or with a tool that
knows the format. A live file copy of a WAL-mode SQLite database can
miss committed transactions sitting in the `-wal` sidecar.

### SQLite (dev default)

```sh
# 1. stop the server (Ctrl-C / SIGTERM)
cp "$PAPERCLIP_HOME/data/paperclip.db" "paperclip-$(date +%F).db"
cp "$PAPERCLIP_HOME/instances/default/paperclip.db" "paperclip-instance-$(date +%F).db"  # if that is your live file
# back up secrets/master.key and .env alongside the database
```

While stopped, copying the `.db` file alone is consistent (a clean
shutdown checkpoints the WAL); if `-wal`/`-shm` files are still
present, copy them with the main file or checkpoint first. Restore by
stopping the server, replacing the file at the path your
`DATABASE_URL` (or default) names, and starting again. `secrets/master.key`
must be backed up with the database — material encrypted under it
(Phase 1.5 `local_encrypted` secrets) is unrecoverable without it,
and onboard deliberately never regenerates an existing key.

### Postgres (operator-authorized instances only)

Only against a Postgres instance the operator owns or is authorized
to back up (see the owner consent rule):

```sh
pg_dump "$DATABASE_URL" > "paperclip-$(date +%F).sql"
```

Never point `pg_dump` at an instance you merely found running.

## 7. Troubleshooting

### Port 3100 already busy

```sh
troll explain 3100 --json     # who claims it, who listens, recommended next step
troll check 3100 --json
curl http://127.0.0.1:3100/api/health
```

If the listener is a paperclip-rs server you started, stop it or use
a `troll with` lease for the temporary instance. If the listener is
something else, do not kill it on suspicion — `explain` reports the
owner where troll knows it. The CLI `run` doctor gate will refuse to
start over a busy port; `--force` bypasses doctor and then fails at
bind time, which proves nothing — prefer fixing the conflict. In
tests, this error means a fixed port leaked into a test: bind port 0.

### Stale schema

As implemented today, `Store::connect` always applies the embedded
migration set idempotently (ledger table `schema_migrations`,
version `0001_phase1`) — there is no refusal prompt and
`PAPERCLIP_MIGRATION_AUTO_APPLY` is not currently read by any crate.
ARCHITECTURE.md describes the intended Phase-1 gate — refuse to start
on a stale schema unless `PAPERCLIP_MIGRATION_AUTO_APPLY=true` (or a
non-TTY) — but that gate is **not yet implemented**; treat the env
var as reserved for when it lands. If startup reports schema errors:
stop the server, take the §6 backup first, then let the next start
apply migrations on the backed-up database. Never edit
`schema_migrations` by hand to fake a version.

### Placeholder signing secret refused

Startup fails with `invalid PAPERCLIP_SIGNING_SECRET: the known
placeholder value is not a secret; set a real PAPERCLIP_SIGNING_SECRET`
when the secret equals `change-me-local-dev-only` — the exact value
shipped in `.env.example`. That refusal is deliberate and applies in
every mode; copying `.env.example` verbatim will not boot. Fix by
setting a long random value:

```sh
PAPERCLIP_SIGNING_SECRET="$(head -c 32 /dev/urandom | base64)"  # example; store it outside the repo
```

In `authenticated` mode the secret must also be at least 16
characters. In `local_trusted` mode it may be unset. Error messages
never echo the configured value. Authenticated browser sessions
arrive in Phase 1.5; agent API keys already work in both modes.

### `local_trusted` refuses a non-loopback bind

`local_trusted` grants implicit board access, so startup refuses it
on any bind other than loopback/`localhost`. Bind `127.0.0.1` for
local use, or switch to authenticated mode (which then requires the
signing secret above).

### `paperclip-server binary not found`

The CLI looked for `$PAPERCLIP_SERVER_BIN`, then for a sibling
`paperclip-server` next to the CLI executable, and found neither.
Build it (`cargo build -p paperclip-server` in the same target
directory), run the server directly, or set `PAPERCLIP_SERVER_BIN`.

### Wrong database file opened

See §2: direct-server and CLI-onboard defaults name two different
SQLite files. Confirm with the startup `database=` log line or
`paperclipai env`, and pin `DATABASE_URL` explicitly when running
both entrypoints against what should be one database.

### Troll registry not writable (sandbox)

`could not open registry lock … Read-only file system` means you are
inside the sandbox (§1). Re-run troll outside it. Do not hand-edit
anything under `~/.config/fleet/ports/` to work around it.

## Folders of runs

A run works in the folder of its task's project, else in the one set for the
agent. Without either it has one of its own in
`<PAPERCLIP_HOME>/run-folders/tasks/<task id>` or `agents/<agent id>`, readable
by the server's user alone. These are not cleaned up by themselves. One of a
task that is done can be removed by hand. Codex refuses to work outside of a
git repository unless `skipGitRepoCheck` is set for the agent.

### Worktrees of tasks

Off until an administrator of the installation sends
`{"enableIsolatedWorkspaces": true}` to
`PATCH /api/instance/settings/experimental`. A task in the mode
`isolated_workspace` then works in
`<repository>/.paperclip/worktrees/<branch>` (`/` in the branch becomes `+`),
or below the `worktreeParentDir` of the project. The server fetches the base
as its own user, so that user needs access to the remote without a prompt
(an ssh agent, or a helper for logins).

A run that cannot get its worktree fails and says why; the folders are in the
log of the server only. "Is the working copy of another task": two tasks
come to the same branch, so change the `branchTemplate`. "Is there and is no
worktree of it": somebody made that folder by hand; move it away, or remove
it with `git worktree remove` once nothing in it is needed.

The worktree of a finished task closes by itself after a day, when all in it
is committed and in the base; files git ignores go with it.
`PAPERCLIP_WORKSPACE_REAPER_COOLDOWN_DAYS` says how long it stays, `36500`
that it always does. Others stay until somebody closes them with
`PATCH /api/execution-workspaces/<id>` and `{"status": "archived"}`; what was
not committed is then on a branch `paperclip/rescue/<task>/<time>`. In the
state `cleanup_failed` the reason is in `cleanupReason`, and it can be closed
again; the task gets no worktree before that. Files the
server may not delete (made by a container as root) are such a reason: change
their owner, then close it again. The next run of the task opens a closed one
again, from its branch. "Is not there any more": the folder of the
project was moved. Move it back, or close the workspace of the task.

**Commands of worktrees.** `provisionCommand` and `teardownCommand` in the
`workspaceStrategy` of a project run as the server's user, before each run and
when the worktree is closed. `PAPERCLIP_WORKSPACE_CREATED` is `true` until the
first one went well. What they wrote:
`GET /api/execution-workspaces/<id>/workspace-operations`, and in full
`GET /api/workspace-operations/<id>/log`. That is kept as it was written, for
all who may read the task: a command should print no secrets. "Came with a
package, or from before it had an effect": save the cleanup command of the
project's workspace once more, as somebody who may configure agents. "Nobody
who may name commands agreed to the branch": save the workspace settings of
the task, the ref of the project's workspace, or the settings of the project,
once more as such a person, also with nothing changed. A worktree that was made
from another ref before that has to be closed, and its branch deleted or
renamed; its commands do not run then.

**A wrong branch.** `POST /api/execution-workspaces/<id>/reconcile-branch` with
`{"mode": "forward"}` records the branch that is checked out when it goes on
from the recorded one, `override` with a `reason` any other, and
`quarantine_restore` saves what is not committed on a rescue branch and goes
back to the recorded one. Stop its services first.

## Fonts for pictures

`GET /api/companies/{cid}/org.png` draws the names of agents with the fonts
of the host. A slim container has none: the server then logs `no fonts are
installed` at the first picture, and draws the chart without names. Install
some, as `fonts-dejavu-core`, `fonts-noto-cjk` and `fonts-noto-color-emoji`,
and restart: the fonts are read once.

## Services of workspaces

A service that somebody started for a workspace (a development server, for
example) runs on when Paperclip stops. The next start finds it by the
process that was written down and shows it as running, or as stopped when it
is gone.

- One of the worktree of a task is started and stopped with
  `POST /api/execution-workspaces/<id>/runtime-services/<start|stop|restart>`.
  With a fixed port only one of all worktrees and the project can run it; set
  `"port": { "type": "auto" }`. "The work on another task controls the
  services": an agent of that task used them last; people can go on.
- The `workspaceRuntime` in the policy of a project is started for each run in
  the worktree of its task. A run that says "the services of this task are not
  ready" did not begin; what they wrote is with the operations of the
  workspace. They run on after it unless their `stopPolicy` is
  `{"type": "on_run_finish"}` or `{"type": "idle_timeout", "idleSeconds": 1800}`,
  or their `lifecycle` is `ephemeral`.
- What it writes is in `<PAPERCLIP_HOME>/runtime-service-logs/<service id>.log`,
  readable by the server's user alone. A log over 10 MiB is moved to `.log.1`
  at the next start of the service, in place of the one before.
- To end all of them, stop them in the workspace before stopping Paperclip.
  Ending a container or a systemd unit ends them as well.
- Stopping a service ends all that it started, also what went into the
  background, such as a tmux server or a build daemon that began with it.
- After a start of the host, Paperclip starts the services again that people
  left running. To keep one from it, stop it in the workspace.
- A service has to stay in the foreground. One that turns itself into a
  daemon and clears its environment is shown as failed but runs on, and has to
  be ended by hand.
- After a restart of Paperclip it is not known how a service ended. One that
  crashed is shown as running while something it left in the background runs.
- Services run on Linux only.
