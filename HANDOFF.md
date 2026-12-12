# Handoff

Current seam: migration Phases 8-37 done + live scenarios 10/10.

Repo: /home/michel/projects/paperclip-rs — Rust rewrite of
/home/michel/projects/paperclip (read-only reference).
HEAD: checkpoint/0.1.39 (see VERSION). 1476 workspace tests
enumerated (known ETXTBSY flakes isolated-green; SELECT*
class fully closed in Phase 20 — grep zero in all forms).
Phase records: docs/reviews/2026-12-09-phase8-review.md …
phase37-review.md; scenarios: docs/reviews/2026-12-09-scenarios.md
(script: scenarios/pc-scenarios.py, port 3100 troll-claimed).

Run gates: CARGO_HOME=/tmp/pl-cargo-home cargo test --workspace;
cargo clippy --workspace --all-targets -- -D warnings;
cargo fmt --all --check; cargo audit; python3 /tmp/pc-smoke.py;
python3 /tmp/pc-smoke15.py (smokes live in /tmp, not committed).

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

Next: Phase 38+ in SMALLER chunks from BACKLOG.md
(DL-B publish tx first over the DL-A scan result;
snapshotHash ICU decision E37-10 needs golden vectors
pinned BEFORE any hash stamping; then DL-C create/
import wiring, DL-D real adapters. Disk: coordinator
cargo clean BEFORE gates whenever free disk < 30G,
and build BOTH paperclip-server AND paperclip-cli
before scenarios. Workflow findings can still strand
in notes or reach gap-fix partially — coordinator MUST
read the full result index and disposition everything
inline. Lanes MUST run clippy -D warnings locally.)
(2-3 slices each; cleanup after every phase: cargo clean +
/tmp sweep + df check). Method per phase:
6 research lanes -> contract docs/plans/<date>-phaseN-contract.md
-> 4 parallel lanes (DB/MCP/plugin/CLI disjoint files) ->
integration -> security+correctness reviews -> gap-fix ->
coordinator gates -> review doc -> bump/tag/push/ls-remote.
