# Handoff

Current seam: migration Phases 8-12 done + live scenarios 10/10.

Repo: /home/michel/projects/paperclip-rs — Rust rewrite of
/home/michel/projects/paperclip (read-only reference).
HEAD: checkpoint/0.1.14 (see VERSION). 894 workspace tests
enumerated (two known parallel-load flakes, isolated-green).
Phase records: docs/reviews/2026-12-09-phase8-review.md …
phase12-review.md; scenarios: docs/reviews/2026-12-09-scenarios.md
(script: scenarios/pc-scenarios.py, port 3100 troll-claimed).

Run gates: CARGO_HOME=/tmp/pl-cargo-home cargo test --workspace;
cargo clippy --workspace --all-targets -- -D warnings;
cargo fmt --all --check; cargo audit; python3 /tmp/pc-smoke.py;
python3 /tmp/pc-smoke15.py (smokes live in /tmp, not committed).

Owner rules: never destructive commands; troll for ports;
temp/in-memory SQLite only, never existing DBs; fake CLIs only
in tests; workflow max fan-out per phase; commit + tag
checkpoint/<VERSION> + push each phase (solo main).

Next: Phase 13+ from BACKLOG.md inventory long tail
(chat management remainder, access Tier B/C + OAuth-AS,
secrets providers/user-secrets, issues tail, import waves,
decisions remaining effects, skills DELETE/rename/import,
plugin registry decisions D1/D5/D6, runner gate,
Postgres live proof on an owned instance). Method per phase:
6 research lanes -> contract docs/plans/<date>-phaseN-contract.md
-> 4 parallel lanes (DB/MCP/plugin/CLI disjoint files) ->
integration -> security+correctness reviews -> gap-fix ->
coordinator gates -> review doc -> bump/tag/push/ls-remote.
