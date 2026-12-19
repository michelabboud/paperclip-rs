# W3-36 — Plugin registry, lifecycle, examples, UI static alignment

Wave-3 plan. Research: workflow lanes A–F + synthesis (TS
`paperclip@d3d3628`, Rust post-W3-35 `@4c008d8`). Depends on
nothing. Next migration: **0082**.

## Scope (substrate-first, execution deferred loudly)

Build: migration 0082 (`plugins` + `plugin_company_settings`),
registry store ops with the TS lifecycle status machine,
read routes (list/get/health/examples/ui-contributions),
write routes (install/delete/enable/disable/upgrade) with full
TS gate/validation order, audit fan-out, and a DB-backed
UI-static rewrite.

**Deferred loudly:** loader execution (npm/local fetch +
manifest validation, worker activation, bundled
auto-provision, capability-escalation approval, `devUiUrl`
proxy). Install validates fully (gates, manual 400s, cloud
floors) then returns a loud deferred 400 — never fake success.
Enable/disable/upgrade are DB-status-only, mirroring TS prod
wiring (Correction 2: prod lifecycle is constructed without a
loader, so route activation is already state-only upstream).
Other 11 plugin tables (jobs/runs/webhooks/logs/state/
entities/namespaces/migrations/managed-resources/acks/
cursors/legacy-access) are W3-37/38/39 territory.

## Frozen decisions (synthesis Q1–Q12)

1. **Q1** 0082 = `plugins` + `plugin_company_settings` only
   (TEXT house style, `plugin_key` UNIQUE `plugins_plugin_key_idx`,
   `plugins_status_idx`, UNIQUE(company,plugin)); no CHECKs.
2. **Q2** Keep Rust `plugin_configs` (0013) untouched; TS
   `plugin_config` reconciliation deferred (recorded).
3. **Q3** TS `PluginRecord` passthrough serializer (camelCase;
   `manifestJson`, `categories` parsed from TEXT JSON). This
   **replaces** the disk-shape `GET /api/plugins` (Phase-4
   substrate); disk-backed start/stop/restart/config/api-proxy
   routes stay. Existing list assertions in `tests/plugins.rs`
   are adapted to DB-seeded rows.
4. **Q4** Install: full gate + validation order, then loud
   deferred 400 `Plugin installation is not available in this
   build` (no row inserted, no npm fetch). Cloud floors
   implemented if the TS detection is env/simple (read body).
5. **Q5** DB-status-only lifecycle (TS prod parity). No
   PluginManager wiring; no lifecycle bus events (no Rust
   consumers yet); VALID_TRANSITIONS enforced in store ops
   with verbatim guard messages.
6. **Q6** Examples scan root: env `PAPERCLIP_EXAMPLES_ROOT`
   else `$CWD/packages/plugins`; depth ≤4; missing root → 200
   `[]`. Tag/experimental/sort rules per TS handler body.
7. **Q7** Rows may reach `ready` DB-only (TS prod trap parity);
   ui-contributions lists ready rows; tools/jobs remain loud
   `-32004` (existing plugin_host.rs behavior).
8. **Q8** UI-static: FIX the unstripped-UUID `getById` bug
   (documented divergence); preserve public-no-company access,
   ready→ui-entry→company-gate order, cache/ETag/MIME/CORS
   rules. `devUiUrl` proxy OUT (deferred loudly).
9. **Q9** Worker `call_timeout` 15s stays; align in W3-37.
10. **Q10** POST /upgrade: guard ready|upgrade_pending, no
    version fetch, status unchanged (Correction 3); returns
    updated record. No approval endpoint (none in TS routes).
11. **Q11** Audit fan-out implemented (all companies, entity
    `plugin`, verbatim actions/details); live event
    `plugin.ui.updated` emitted only if a cheap existing helper
    exists, else recorded deferred.
12. **Q12** TS-exact gate envelopes via raw JSON where ApiError
    cannot express `code`/`remediation` (agent board denial,
    hidden-settings denial); house helpers otherwise
    (401 `authentication required` for anon).

## Steps (each with its check)

1. **Migration 0082** `0082_plugin_registry.sql` + register;
   `phase13_store.rs` count 81→82. *Check:* `--test phase13_store` green.
2. **Store registry** (`PluginRow`, install/reactivate/conflict,
   get_by_id/get_by_key, list_by_status/list_installed ordered
   `install_order`, update_status CAS, soft/hard uninstall,
   company-settings get/upsert, lifecycle transition guard).
   *Check:* `crates/paperclip-db/tests/plugin_registry_store.rs` —
   conflict, reactivate, transition table, CAS, purge cascade.
3. **Read routes** new `routes_plugin_registry.rs`: list
   (?status 400 verbatim), get (UUID-or-key +404 verbatim),
   health (200-unhealthy inline checks), examples (FS scan),
   ui-contributions (ready-only, `uiEntryFile:"index.js"`).
   Remove disk `list_plugins`; adapt `tests/plugins.rs` list
   assertions. *Check:* inline route tests (gates order, status
   validation, key-vs-UUID, health shape, examples scan on tempdir).
4. **Write routes**: install (gates→validation→cloud floors→
   loud defer), delete (?purge=true exact), enable/disable/
   upgrade (verbatim guards), audit fan-out. *Check:* inline
   tests — DB status after each op, soft vs purge, conflict,
   hidden-settings 403 code, validation order pins.
5. **UI-static rewrite** in `routes_plugins.rs::serve_plugin_ui`:
   DB resolve → ready 403 → ui-entry 404 → optional
   `?companyId` gate → containment → cache/ETag/MIME/CORS/304.
   *Check:* inline/router tests porting TS pins (public
   no-company 200, non-ready 403, traversal 403, cache headers).
6. **Catalog + CI + close-out**: ROUTE_CATALOG rows (note:
   `/api/plugins` GET entry exists — extend methods), CI test
   filters, clippy `-D warnings`, fmt. *Check:* targeted suites
   green; commit/push; CI dispatched.

## ESCALATE triggers

- Existing `tests/plugins.rs` disk-list assertions cannot be
  adapted without breaking start/stop/config flows → stop, name tests.
- TS examples/ui-contributions handler bodies contradict the
  synthesis summary → stop and name the divergence.
- Cloud-managed detection in TS install is not env-simple →
  stop (floors affect validation order).
