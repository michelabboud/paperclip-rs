# W3-24b — Tool connection review counts + usage (addendum to `w3-24-tool-connection-read-views.md`)

Prerequisites now landed: W3-22 tables (`tool_invocations`, `tool_action_requests`, migration 0088). Remaining gap: the W3-10 `connection_token_issuances` table does not exist (W3-10 unbuilt).

## Frozen decisions

- **Migration 0089** `connection_token_issuances` minimal substrate for the usage issuance series: `id TEXT PK, company_id TEXT FK companies, connection_id TEXT FK tool_connections, created_at TEXT, outcome TEXT, path TEXT` + index `(company_id, connection_id, created_at)`. Full token-broker columns (agent/run/issue/project/scopes/token_hash/…) land with W3-10 as additive migrations. Latest migration before this slice: 0088.
- Store ops exactly as frozen in the W3-24 plan Step 1: `tool_connection_review_counts(cid, id) -> (i64, i64)`, `tool_connection_usage_groups(cid, id, first_day, next_day) -> ToolUsageGroups { issuances: Vec<(String,String,String,i64)>, invocations: Vec<(String,Option<String>,i64)> }`.
- Routes exactly as frozen in the W3-24 plan Step 2 (`GET /api/tool-connections/{connectionId}/review-counts`, `GET .../usage`), admitted via the existing `can_read_connection` + masked-404 flow in `routes_tool_connection_read_views.rs`. `deliveries` stays zero (TS parity).
- `phase13_store.rs` may be updated for the 0089 ledger entry only; the eight coordinator-owned ledger files stay untouched (standing ESCALATE).

## Steps

- **S1** Migration 0089 + registration + store ops. Check: `cargo check -p paperclip-db`; db store test for counts/groups (signed vs unsigned, archived zero, buckets grouping, foreign connection excluded).
- **S2** Routes. Check: lane tests `review_counts_ignore_unsigned_and_archived`, `usage_fills_utc_buckets`, `tool_views_reject_bad_input` (range cases), personal-visibility on the two new routes.
- **S3** Close-out: fmt, clippy db+server, regressions (read_views, connection_views, execution), commit/push/CI.
