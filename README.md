# paperclip-rs

Rust port of [Paperclip](https://github.com/paperclipai/paperclip) — the
control plane for companies of AI agents: org charts, goals, tasks,
heartbeats, budgets, approvals, and routines, with the same `/api`
vocabulary and execution semantics (single-assignee atomic checkout,
budget hard-stops, company tenancy) implemented as one Rust workspace.

Status: Phase 1 in progress (see [PLAN.md](PLAN.md) and
[PROGRESS.md](PROGRESS.md)). The domain crate is real and tested; server,
db, adapters, and CLI land under the plan in
[docs/plans/2026-12-09-rust-migration.md](docs/plans/2026-12-09-rust-migration.md).

## Layout

- `crates/paperclip-domain` — statuses, entities, invariants
- `crates/paperclip-db` — sqlx store + migrations (Postgres prod, SQLite dev)
- `crates/paperclip-adapters` — process/http agent execution
- `crates/paperclip-server` — axum API server
- `crates/paperclip-cli` — `paperclipai` / `pc` command-line client

Design: [ARCHITECTURE.md](ARCHITECTURE.md) ·
Workflow diagrams: [docs/workflow-diagram.md](docs/workflow-diagram.md) ·
Crate vetting: [docs/reports/2026-12-09-dependency-vetting.md](docs/reports/2026-12-09-dependency-vetting.md)

## Quickstart (Phase 1, as it lands)

```sh
cargo run -p paperclip-cli -- run        # zero-config: embedded SQLite, loopback:3100
curl localhost:3100/api/liveness
cargo test --workspace
```

Configuration: copy [.env.example](.env.example) to `.env`. Never commit a
real `.env`; secrets live in the instance dir (`secrets/master.key`).

License: MIT (see [LICENSE](LICENSE)), matching upstream Paperclip.
