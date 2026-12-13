# Handoff

Current seam: migration Phases 8-44 and access release 0.1.46 done + live scenarios 10/10.

Repo: /home/michel/projects/paperclip-rs — Rust rewrite of
/home/michel/projects/paperclip (read-only reference).
HEAD: checkpoint/0.1.52 (see VERSION). 1891 workspace tests
enumerated (known ETXTBSY flakes isolated-green; SELECT*
class fully closed in Phase 20 — grep zero in all forms).
Phase records: docs/reviews/2026-12-09-phase8-review.md …
phase43-review.md, 2026-12-13-access-release-review.md,
2026-12-13-phase44-review.md;
scenarios: docs/reviews/2026-12-09-scenarios.md
(script: scenarios/pc-scenarios.py, port 3100 troll-claimed).

Run gates: CARGO_HOME=/tmp/pl-cargo-home cargo test --workspace;
cargo clippy --workspace --all-targets -- -D warnings;
cargo fmt --all --check; cargo audit; python3 /tmp/pc-smoke.py;
python3 /tmp/pc-smoke15.py (smokes live in /tmp, not committed).
Then the real Ctrl-C test, which needs both binaries and a free
loopback port: cargo build --workspace --bins, then
cargo test -p paperclip-server --test cli_shutdown -- --ignored.
Agent lanes cannot run it: their sandbox blocks signals and ports.

Owner rules: never destructive commands; troll for ports;
temp/in-memory SQLite only, never existing DBs; fake CLIs only
in tests; workflow max fan-out per phase; commit + tag
checkpoint/<VERSION> + push each phase (solo main); cargo
clean after each phase commit (disk discipline). Phase 21+:
route code-review and gap-fix lanes to muse-wonder (owner
instruction 2026-12-09) — NOTE: muse-wonder and
muse-wonder-1.1 are NOT in this session's model catalog
(provider meta, profile tbh); both ids were rejected at
admission in Phase 21 and review lanes fell back to a
labeled gap-fix self-review. If the session model is
switched to a catalogued muse-wonder id, routing resumes.
Phase 22 reviews ran as independent session-model lanes.

Development runs on Ari through hexe (owner direction
2026-12-13); the coordinator commits, gates and releases.

Next: docs/plans/2026-12-13-github-sign-in-plan.md (replaces
E43-8, refresh for grants) and
docs/plans/2026-12-13-run-identity-plan.md, both approved
2026-12-14, step by step. All missing features:
docs/plans/2026-12-14-parity-program.md (plans written by a
strong model, built by muse-ember-1.1). Then the rest of BACKLOG.md in SMALLER chunks
(never API-billed profiles. Disk: coordinator cargo
clean BEFORE gates whenever free disk < 30G, build
BOTH binaries before scenarios. Workflow findings
can strand in notes — coordinator MUST read the full
result index and disposition everything inline.
Lanes MUST run clippy -D warnings locally.)
(2-3 slices each; cleanup after every phase: cargo clean +
/tmp sweep + df check). Method per phase:
6 research lanes -> contract docs/plans/<date>-phaseN-contract.md
-> 4 parallel lanes (DB/MCP/plugin/CLI disjoint files) ->
integration -> security+correctness reviews -> gap-fix ->
coordinator gates -> review doc -> bump/tag/push/ls-remote.
