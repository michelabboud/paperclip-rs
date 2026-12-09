# Phase-1 review record — 2026-12-09

Input: `11061fb` (Phase-1 built). Two independent reviews (security,
correctness; correctness re-ran the suite: 105 passed at that commit).
Mode: mvp. All High findings had attack stories and were fixed before
tagging; remaining Mediums were fixed in the same wave unless noted.

## Security Highs → fixes

| # | Finding | Fix |
| --- | --- | --- |
| H1 | Any company agent could read other agents' adapter secrets | Agent JSON strips adapter/runtime config for non-board actors |
| H2 | Budget hard-stop dead: settle never recorded cost | Settle converts adapter usage (amountSubCents/costCents/costUsd) to an idempotent run-keyed cost event + spend rollups |
| H3 | CEO agent could raise own budget / disable hire gate | CEO PATCH allowlist = name/description; budget fields board-only, ≥0 validated |
| H4 | Forged cost attribution / budget DoS | Agent costs forced to actor, refs must belong to company, amount caps + range checks |
| H5 | Cross-company references accepted (oracle + corrupt links) | Store validates every FK ref same-company (Conflict); route checks return 422 |

Mediums fixed: routines board-or-assignee + status enum; approval type
restrictions + resubmit ownership; duration clamps (no panic), kill_on_drop,
DNS pinning, userinfo stripping, redaction hold-back across chunks;
paused/error agents write-blocked in extractor; terminate revokes keys;
auth-ordering middleware kills the 404/401 oracle; DB URL redacted in logs
and CLI `env`; wakeup queue cap 100; dispatcher semaphore 4 + stuck-run
reaper; LD_/DYLD_ env denylist; CLI redirect-off + timeout + 0600 `.env`.

## Correctness Highs → fixes

| # | Finding | Fix |
| --- | --- | --- |
| 1 | SPA fallback swallowed unknown `/api` and missing assets | Fallback handler: `/api/*` → JSON 404, `/assets/*` missing → 404 from ServeDir, shell only for client routes |
| 2 | Settle never recorded cost | Same fix as H2 above |
| 3 | Budget override spam + no resume path | One open override per agent (dedupe); approving resumes the agent |
| 4 | Board cancel didn't stop running adapter | Run-token registry; cancel route signals the token (SIGTERM→grace→SIGKILL in adapter) |
| 5 | Orphaned `running` runs wedged forever | Non-conflict checkout errors settle Failed; adapter panic caught → Failed; dispatcher reaps runs stuck >3660s |

Mediums fixed: wake replay any-status + concurrent re-select; hire hook
recovery on already-decided approvals; routines advance-first CAS
(at-most-once), invalid-cron disable, inactive skip; checkout uses
hold-state enqueue+checkout (no dispatcher race); release false-success →
Conflict; malformed UUIDs → 404 everywhere; missing route aliases added
(agent-hires, company archive, agent budgets, force-release, comment GET).

Deferred honestly (BACKLOG): trigger PATCH/DELETE routes, costs long tail,
upstream-shaped auth endpoints (Phase 1.5 sessions), trigger timezone
semantics (UTC only Phase 1), claim-lease protocol columns unused.

## Verification at tag

- `cargo test --workspace`: 130 passed, 0 failed (domain 9, db 11,
  adapters 11, cli 14, server 85 across suites).
- `cargo clippy --workspace --all-targets -- -D warnings`: clean.
- `cargo audit`: clean (unused cron/utoipa removed; chrono transitive gone).
- Live TCP smoke: company → process agent → issue PAP-1 → wake →
  dispatcher settles succeeded → events, locks released, host guard.
