# Dependency vetting — 2026-12-09

Rule 1.5 record for every direct dependency this repo takes. Method: each
candidate's latest stable (non-yanked, non-prerelease) version and MSRV were
read live from the sparse index at `https://index.crates.io` on 2026-12-09
(not from memory, not from a cache listing). Health judged on maintenance
activity and ecosystem adoption; the compile in this repo is the final
verification (feature names in `Cargo.toml` are checked by building).

Host toolchain: rustc/cargo 1.98.1. Workspace MSRV floor: 1.94 (sqlx).

## Adopted for Phase 1

| Crate | Version | MSRV | Role | Alternatives weighed |
| --- | --- | --- | --- | --- |
| tokio | 1.54.1 | 1.85 | async runtime, process, signals | async-std (stalled) rejected |
| axum | 0.8.9 | 1.80 | HTTP server, extractors | actix-web (own ecosystem/runtime conventions), warp (maintenance slowed), poem (smaller) — axum's tower/hyper composition matches the middleware shape upstream uses |
| tower-http | 0.7.1 | 1.65 | trace, CORS, compression, ServeDir | hand-rolled static — rejected, cache/fallback rules are subtle |
| sqlx | 0.9.1 | 1.94 | Postgres + SQLite, migrations, pools | sea-orm 2.0.4 (active-record macros hide the explicit SQL checkout/budget paths need; second query model to audit), diesel 2.4.1 (sync-first API fights tokio tasks; one dialect per build) |
| serde | 1.0.230 | 1.71 | (de)serialization | — |
| serde_json | 1.0.157 | 1.71 | JSON values (adapter/plugin payloads) | — |
| clap | 4.6.10 | 1.85 | CLI derive parser | bpaf/lexopt (fine, smaller); clap is the ecosystem default agents already know |
| reqwest | 0.13.5 | 1.85 | HTTP adapter + CLI client (rustls) | ureq (blocking, wrong shape for async server) |
| uuid | 1.29.3 | 1.89 | v7 time-ordered ids | ulid (non-UUID wire type breaks upstream clients) |
| time | 0.3.55 | 1.88 | RFC3339 timestamps | chrono 0.4.45 (viable; time chosen for strict parsing + no leap-second surprises in stored strings) |
| thiserror | 2.0.21 | 1.77 | library error enums | snafu (heavier) |
| anyhow | 1.0.105 | 1.68 | binary error boundary | — |
| tracing | 0.1.44 | 1.65 | spans/events | log/env_logger (no spans) |
| tracing-subscriber | 0.3.23 | 1.65 | fmt + env-filter layers | tracing-logger variants |
| utoipa | 6.0.0 | 1.88 | OpenAPI from types | hand-written schema (upstream's 14k-line file) rejects itself |
| garde | 0.23.0 | 1.87 | DTO validation derive | validator 0.21.0 (close; garde chosen for composable rules without a second error type) |
| secrecy | 0.10.3 | 1.60 | SecretString/SecretBox tokens | plain String rejected by design |
| argon2 | 0.6.0 | 1.85 | password hashing (Phase 1.5 sessions) | bcrypt — argon2 is current PHC guidance |
| subtle | 2.6.1 | — | constant-time compares (keys, HS256) | manual loops rejected (timing) |
| tokio-util | 0.7.20 | 1.85 | CancellationToken | ad-hoc AtomicBool plumbing rejected (adapters lane) |
| dotenvy | 0.15.7 | 1.56 | `.env` no-override loading | dotenv (unmaintained fork lineage) |
| cron | 0.17.0 | — | routine schedule parsing/next-fire | tokio-cron-scheduler (owns the loop; we want parse-only + our ticker) |
| base64 | 0.23.1 | 1.71 | token/JWT encoding | — |
| sha2 | 0.11.3 | 1.88 | key hashing, HS256 | — |
| hmac | 0.13.0 | 1.85 | HS256 signing | jsonwebtoken 12.0.0 rejected: one fixed algorithm, no alg negotiation surface wanted in a security path |
| rand | 0.10.4 | 1.85 | key/token generation | getrandom directly (rand wraps it; API keys need CSPRNG words) |
| getrandom | 0.4.4 | 1.85 | CSPRNG for uuid v7 + keys | — |
| async-trait | 0.1.92 | 1.71 | dyn Adapter trait objects | native AFIT (still awkward for dyn dispatch in this shape) |
| futures | 0.3.34 | 1.71 | stream combinators for adapter logs | tokio-stream alone (futures is the superset already pulled by axum) |

## Vetted, deferred until the code lands (no dependency taken yet)

| Crate | Latest stable read | Planned use | Gate |
| --- | --- | --- | --- |
| aes-gcm | 0.11.1 (MSRV 1.85) | `local_encrypted` secret provider, Phase 1.5 | Add with the secrets code, not before |
| rmcp | 3.12.1 (MSRV 1.88) | MCP server, Phase 3 | Official MCP Rust SDK; pin then |
| figment | 0.10.19 | config layering, Phase 2 | Only if TOML config needs layering beyond env+file |
| config | 0.15.27 | same | Either/or with figment, never both |
| tower-sessions | 0.15.0 | browser sessions, Phase 1.5 | May lose to sqlx-backed session rows + JWT; decide in 1.5 design |
| leptos / yew / dioxus | 0.8.23 / 0.23.0 / 0.7.10 | not planned | UI stays React SPA (see ADR 0001) |
| sea-orm / diesel | 2.0.4 / 2.4.1 | not planned | sqlx won; recorded so the choice is auditable |

`serde_yaml 0.9.34+deprecated` was read and rejected outright (upstream
deprecated marker) — YAML config, if ever needed, goes through a maintained
parser vetted at that time.

## Notes

- Feature flags are part of the choice: reqwest ships rustls only (no native
  TLS), sqlx ships runtime-tokio + rustls. OpenSSL/native-tls surfaces are
  deliberately not taken.
- `cargo audit` runs at phase close (rule 6.3) and before any release tag;
  transitive advisories are handled there, direct ones here.
- A dependency with no Phase-1 code path does not enter `Cargo.toml`
  (workspace table included) — `jsonwebtoken` was removed on exactly this
  ground during design review.
