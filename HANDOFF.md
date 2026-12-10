# Handoff

Current seam: migration Phases 8-19 done + live scenarios 10/10.

Repo: /home/michel/projects/paperclip-rs — Rust rewrite of
/home/michel/projects/paperclip (read-only reference).
HEAD: checkpoint/0.1.21 (see VERSION). 1118 workspace tests
enumerated (known ETXTBSY flakes isolated-green; phase8
SELECT* race FIXED by Phase 19 A1).
Phase records: docs/reviews/2026-12-09-phase8-review.md …
phase19-review.md; scenarios: docs/reviews/2026-12-09-scenarios.md
(script: scenarios/pc-scenarios.py, port 3100 troll-claimed).

Run gates: CARGO_HOME=/tmp/pl-cargo-home cargo test --workspace;
cargo clippy --workspace --all-targets -- -D warnings;
cargo fmt --all --check; cargo audit; python3 /tmp/pc-smoke.py;
python3 /tmp/pc-smoke15.py (smokes live in /tmp, not committed).

Owner rules: never destructive commands; troll for ports;
temp/in-memory SQLite only, never existing DBs; fake CLIs only
in tests; workflow max fan-out per phase; commit + tag
checkpoint/<VERSION> + push each phase (solo main); cargo
clean after each phase commit (disk discipline).

Next: Phase 20+ in SMALLER chunks from BACKLOG.md
(2-3 slices each; cleanup after every phase: cargo clean +
/tmp sweep + df check). Method per phase:
6 research lanes -> contract docs/plans/<date>-phaseN-contract.md
-> 4 parallel lanes (DB/MCP/plugin/CLI disjoint files) ->
integration -> security+correctness reviews -> gap-fix ->
coordinator gates -> review doc -> bump/tag/push/ls-remote.
