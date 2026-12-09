# Phase 11 review — workflow run and coordinator close-out

Workflow (16 agents): 6 research lanes (route inventory audit,
sourceTrust fused design, cases docs + decisions effects,
import apply + teams install, skills/registry/runner gate,
risk scan), architect contract
(`docs/plans/2026-12-09-phase11-contract.md`), inventory
artifact (`docs/plans/2026-12-09-phase11-inventory.md`),
parallel DB/sourceTrust/cases/CLI lanes, integration,
security + correctness reviews, gap-fix, synthesis.

## Inventory verdict (coordinator-relevant)

1282 upstream routes classified by one stated method:
187 PRESENT + 28 DIVERGENT-BOUNDED (215/1282 ≈ 17% local-server
parity by method+path), 752 ABSENT-FEASIBLE in 102 slices,
63 ABSENT-INERT, 252 deferred on named substrates (OAuth-AS,
cloud, runner plane, embeds, protocol planes). No cloud route
counted feasible. The long tail is genuinely future phases,
not hidden stubs.

## Delivered

- **S10 sourceTrust FUSED (all four parts)**: resolver +
  retain-writer with enqueue forge-strip and server merge
  (Denied settles run Failed, adapter never executes),
  board-only policy writers on project/issue PATCH (agent
  403 incl. null-clear), stamping on document PUT/restore,
  issue comments (0029) and annotation comments, and
  reader-relative redaction (heartbeat-context, document/
  revision/annotation reads, issue comments, cases gate).
  Branches deferred loud inside the slice: workspace-source,
  human-directed, boundary consumers (D6), full policy
  normalization, cases historical scan.
- **S2 Cases documents + labels**: 7 document routes over
  shared substrate (0030 case_documents), 3 label routes
  (0031), detail embeds, atomic label PATCH. Case annotations
  deferred loud (own sub-slice; routes 404 honestly).
- **S3 Decisions effects bounded core**: execute-now set =
  {comment_on_issue, update_issue_status+comment} only, with
  execution rows + succeeded/partial/failed; other types
  stay effectsDeferred loud (no fake succeeded).
- **S4 Import apply bounded (0031)**: single-tx
  company+agents(+memberships), preview-drift recheck at
  apply, slug collisions, secret_ref rebind by portability
  name, CE0 gate, created-rows rollback. Teams/projects
  apply waves deferred loud.
- **S5 Teams install agents-only**: bodies vendored read-only
  (31 team dirs, AGENTS.md only, sha256-pinned vs manifest),
  install = agents only, provenance `paperclip:teams-catalog`
  adapter_config; non-AGENTS files rejected loud.
- **S6 Skills files read**: read-only file routes over
  DB-markdown partition (writes loud 422, traversal-safe).
- **S7 Inventory closures**: static CIMD client-registration
  route (registration_allowed:false) + two missing catalog
  rows. Chat/email ingress, tool-access bulk, muse/dot/grok
  planes stay deferred on named substrates.
- **Runner**: production remains NO-GO (Phase-12 gate
  checklist in contract/inventory; D6 unrecorded).

## Reviews

Security BLOCKERs (all cured in gap-fix with mutation-proven
tests): workspace-policy self-escalation via project PATCH
(board-only gate added; the `mode` key no longer reaches the
validator — residual parity note), effects-deferred flag on
executed decisions hiding failures, import secret_ref
rebinding to a pre-existing same-name secret (now rebinds
only to secrets created by this apply; foreign same-name =
abort+rollback). Correctness: S10 verified fused claim-by-
claim; decisions `executed`/`succeeded` count semantics
pinned to upstream; login/logout routes classified
DIVERGENT (anonymous-session handlers, documented).

## Coordinator close-out

Disk 69G avail (watch). fmt clean; 850 tests enumerated;
two full-suite flakes (adapters 222-suite isolated
222/222 green; server `call_api_strips_credential_headers`
ETXTBSY spawn race, isolated green — both known
parallel-load flakes, files untouched this phase); clippy clean; audit 0
vulnerabilities (1 allowed chrono warning); both smokes
re-run by coordinator.

## Residuals

Phase 12 candidates from inventory feasible list (chat
ingress core, access management, secrets widening,
issues long tail) + case annotations, import waves 2–5,
teams projects wave, decisions remaining effect types,
skills write APIs, plugin registry prerequisites, webhook
none (D1), runner gate (D6), Postgres proof 0006–0031.
