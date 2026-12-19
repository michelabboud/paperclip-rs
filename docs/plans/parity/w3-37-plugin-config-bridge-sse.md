# W3-37 — Plugin config mutations, bridge RPC, SSE stream

Wave-3 plan. Research: workflow lanes A–F + synthesis (TS
`paperclip@d3d3628`, Rust post-W3-36 `@2ad5f63`). Depends on
W3-36. Next migration: **0083**.

## Scope

Build: config row API + migration 0083, hand-ported instance
schema validator, config routes (GET / POST save / POST test)
replacing the divergent disk PUT, generic `PluginManager::call`
bridge substrate, the 4 bridge routes (data/action ×
body-key/path-key), TS-parity pending-fate + `config.get`
scope errors, streams.* notification fate, and the SSE route
at TS-prod parity (501, bus unwired).

**Deferred loudly:** loader activation for registry-only
plugins (bridge calls find no worker → 502 WORKER_UNAVAILABLE;
config persists), host→worker methods beyond
initialize/health/shutdown/configChanged/handleApiRequest/
getData/performAction/validateConfig (existing loud -32004),
wired SSE bus (follow-up), executeTool/jobs/webhooks/loginPty/
duplex (W3-38/39), heartbeat environmentTask injection.

## Frozen decisions (synthesis Q1–Q13)

1. **Q1** Keep TEXT storage key (`plugin_configs.plugin_id` =
   manifest/plugin key); 0083 adds `id` + `last_error`.
   Routes translate registry row → key; response `pluginId`
   is the registry row UUID. Binding `target_id` stays the key
   (worker-side consistency; recorded divergence from TS UUID
   target).
2. **Q2** GET config ships in W3-37.
3. **Q3** Remove divergent PUT `/config`; rewrite its tests to
   the POST trio.
4. **Q4** Per-company incarnations kept. Bridge call routing:
   company-scoped → that incarnation; global (admin, no
   company) → instance incarnation; missing → WORKER_UNAVAILABLE.
   `validateConfig` routes to the instance incarnation.
5. **Q5** `configChanged` delivered only to an already-running
   company incarnation with `{config, companyId}` (string);
   no spawn-on-save (TS parity); NOT_IMPLEMENTED → restart
   (existing behavior kept).
6. **Q6** Hand-port Ajv subset validator (no new dependency):
   type/properties/required/additionalProperties/items/
   allOf/anyOf/oneOf/enum/const/numeric+string bounds/pattern/
   common formats + `secretRefsAsIds` walk. Ajv message strings.
7. **Q7** SSE parity-501 (bus unwired, TS prod parity).
8. **Q8** Generic call timeout resolution: explicit honoured
   uncapped; default 30s. `call_api` keeps its 15s config.
9. **Q9** Pending calls fail WORKER_UNAVAILABLE on exit
   (shared `fail_pending` code change; `-32099` only for
   non-exit failures).
10. **Q10** Worker→host `config.get` company mismatch/unknown
    scope → `-32005` (was UNKNOWN).
11. **Q11** Activity fan-out per company (existing
    `log_plugin_activity`) with TS details shape.
12. **Q12** Deleted-secret check added (422 messages verbatim;
    POST save catch-all → 400; config/test → 502 UNKNOWN).
13. **Q13** Anchor errata recorded here only (no split-doc edits).

## Steps (each with its check)

1. **Migration 0083** (`id`, `last_error`, backfill id from
   plugins join) + row API (`get_plugin_config_row`,
   sync_and_set sets id/last_error). *Check:* store tests green.
2. **Validator port** `plugin_config_validator.rs` +
   secretRefsAsIds. *Check:* ported TS validator test cases.
3. **Config routes** GET/POST/test in
   `routes_plugin_registry.rs`; remove PUT + adapt tests.
   *Check:* gate-order, secret-ref 400s, schema fieldErrors,
   activity, configChanged delivery to fake worker.
4. **Generic `PluginManager::call`** + timeout resolution +
   pending fate. *Check:* fake-worker NDJSON integration
   (getData/performAction/validateConfig), timeout override,
   crash-mid-call WORKER_UNAVAILABLE.
5. **Bridge routes ×4** + error mapping + actorContext +
   scope override. SSE parity-501 route. streams.* classified
   drop in reader. *Check:* gate matrix (no-company non-admin
   403 ×4, spoof override, ready-502, 501 stream).
6. **Close-out**: catalog rows, CI filters, clippy `-D
   warnings`, fmt, regression suites, commit/push/CI.

## ESCALATE triggers

- Existing PUT-dependent flows beyond route tests (worker
  ctx.config.set callers) break on removal → stop, name them.
- `extract_secret_ref_bindings` messages differ from TS
  verbatim strings at the route surface → stop, name diffs.
- Fake-worker test harness cannot drive generic calls without
  spawning real processes → stop, name the blocker.
