# Phase 9 review — workflow run and coordinator close-out

Workflow (16 agents): 6 research lanes (plugin spawn+secrets
audit, evaluator+documents, env-setters+webhook modes, UI
batch-1 scope, CLI lifecycle+budget, runner assessment+risk),
architect contract (`docs/plans/2026-12-09-phase9-contract.md`),
parallel DB/MCP/plugin/CLI lanes, integration, security +
correctness reviews, gap-fix, synthesis. Zero new dependencies.

## Delivered

- **S1 Plugin spawn trigger**: explicit per-company
  start/stop/restart routes (board + company gate), boot seed
  over configured companies, config-PUT auto-start only when no
  record exists (Crashed incumbents never resurrected).
  Auto-start on call_api rejected with upstream evidence.
  `secrets.resolve` DEFER-LOUD: R1 audit proved zero binding
  substrate (no `company_secret_bindings`); bounded design
  recorded for Phase 10.
- **S2 Evaluator E1 (pure-fn parity)**: widened signature with
  review-restriction + relayed-human branches; producers
  (system actor, relayed minting, review restriction) deferred
  — branches unreachable over HTTP today, fail-closed.
- **S3 Documents AV1+RS1**: annotation threads/comments/
  reactions with anchor verify+remap wired into document
  PUT/restore (0019); reference-mention sync on issue/comment/
  document writes + `GET /related-work` read (0020).
  sourceTrust resolver FIRM-DEFERRED with re-entry terms
  (policy columns + heartbeat writer + quarantine consumer all
  absent; shipping now would be dead code claiming quarantine).
- **S4 Env setters + webhook modes**: instance settings
  GET/PATCH + experimental GET/PATCH (instance-admin writes,
  strict bodies, blast-radius now API-reachable); webhook
  bearer/github_hmac/app_webhook modes + delivery receipts;
  `none` mode deliberately NOT shipped (stricter than research
  proposal); anonymous-fire auth exemption fixed load-bearing;
  env setters were the one IN defect flagged at integration
  and cured by gap-fix with mutation proof.
- **S5 Catalog reads**: skill detail-lite + categories,
  skills/teams catalog list+detail over vendored manifests
  (files routes deferred loud — manifests carry no bodies).
- **S6 CLI bounded + Budget B1**: `service` verbs with
  byte-pinned systemd/launchd renderers, injectable runner,
  dry-run proof path, `run --instance`, schemaVersion-1
  runtime-info; JSON config compat subset (premise correction:
  upstream has no TOML instance config; `database.mode=sqlite`
  now loud-unsupported); cost breakdown routes (by-agent-model/
  provider/biller/project, window-spend, issue summary, budget
  overview/policies/incident-resolve) with widened CostEvent.
  Finance Tier B2 deferred (migration 0021 reserved).
- **Runner**: NO-GO reaffirmed (Phase 6 §8 a–c all unmet;
  honest sizing in contract). Only flip: `paperclip_runner`
  adapter type now fails loud `coordinator_required` instead
  of process-fallback executing `{command:/bin/true}`.

## Reviews

Security: no BLOCKERs (its env-setter finding pre-dated the
gap-fix cure; import/export has no surface — deferred).
Correctness reviewed the committed HEAD archive, so its three
"partials" describe Phase 8 state superseded by Phase 9 bodies;
synthesis adjudicated. Two security LOWs fixed in gap-fix as
contract-aligned hardening.

## Coordinator close-out

Disk 117G avail. `cargo fmt --all --check` clean; 691 workspace
tests pass; clippy `-D warnings` clean; `cargo audit` 0
vulnerabilities (1 allowed unmaintained-`chrono` warning);
both live smokes PASS. Lockfile diff is version-only.

## Residuals (BACKLOG Phase 10)

Responsibilities core; decisions (signing key + effects);
cases core; company import/export bounded slices; skills
full (versions/stars/fork/test-inputs) + teams install;
plugin `secrets.resolve` bindings + registry prerequisite for
tools/jobs/db.*; finance B2 (0021); webhook `none` mode +
idempotency dedup; sourceTrust re-entry (policy substrate);
runner spike lane (fake-WS handshake) per R6 GO criteria;
Postgres live proof for 0006–0020.
