//! Paperclip store.
//!
//! One portable query set over sqlx `AnyPool`: embedded SQLite for
//! zero-config dev, Postgres for production. All ids are UUID TEXT,
//! timestamps RFC3339 UTC TEXT, money INTEGER 10^-7-cent units — see
//! `migrations/0001_phase1.sql` for the schema contract and the deliberate
//! deviations from upstream Drizzle DDL.
//!
//! Atomic checkout is a single conditional UPDATE
//! (`WHERE checkout_run_id IS NULL AND execution_run_id IS NULL AND …`);
//! correctness never depends on application-level read-then-write.

// Store methods mirror upstream service signatures (company-scoped params);
// grouping them into param structs is deferred churn, not correctness.
#![allow(clippy::too_many_arguments)]

use std::str::FromStr;

use paperclip_domain::{
    AdapterType, Agent, AgentRole, AgentStatus, Approval, ApprovalStatus, ApprovalType,
    BUILT_IN_ADAPTER_TYPES, Company, CompanyStatus, CostEvent, Goal, GoalLevel, GoalStatus,
    HeartbeatRun, HeartbeatRunStatus, Issue, IssuePriority, IssueStatus, Project, ProjectStatus,
    format_issue_identifier, new_id, now,
};
use serde_json::Value;
use sqlx::AnyPool;
use sqlx::{Executor, Row};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;
use uuid::Uuid;

/// Embedded migration set, applied in order; the ledger row name is the
/// gate, so a database at 0001 picks up 0002+ on next connect.
const MIGRATIONS: &[(&str, &str)] = &[
    ("0001_phase1", include_str!("../migrations/0001_phase1.sql")),
    ("0002_auth", include_str!("../migrations/0002_auth.sql")),
    (
        "0003_secrets",
        include_str!("../migrations/0003_secrets.sql"),
    ),
    (
        "0004_run_token",
        include_str!("../migrations/0004_run_token.sql"),
    ),
    (
        "0005_auth_hardening",
        include_str!("../migrations/0005_auth_hardening.sql"),
    ),
    (
        "0006_plugin_state",
        include_str!("../migrations/0006_plugin_state.sql"),
    ),
    (
        "0007_plugin_entities",
        include_str!("../migrations/0007_plugin_entities.sql"),
    ),
    (
        "0008_approval_links_comments",
        include_str!("../migrations/0008_approval_links_comments.sql"),
    ),
    (
        "0009_environments",
        include_str!("../migrations/0009_environments.sql"),
    ),
    (
        "0010_issue_documents",
        include_str!("../migrations/0010_issue_documents.sql"),
    ),
    (
        "0011_issue_thread_interactions",
        include_str!("../migrations/0011_issue_thread_interactions.sql"),
    ),
    (
        "0012_user_workspace_preferences",
        include_str!("../migrations/0012_user_workspace_preferences.sql"),
    ),
    (
        "0013_plugin_configs",
        include_str!("../migrations/0013_plugin_configs.sql"),
    ),
    (
        "0014_company_skills",
        include_str!("../migrations/0014_company_skills.sql"),
    ),
    (
        "0015_execution_workspaces",
        include_str!("../migrations/0015_execution_workspaces.sql"),
    ),
    (
        "0016_issue_question_deliveries",
        include_str!("../migrations/0016_issue_question_deliveries.sql"),
    ),
    (
        "0017_environments_hardening",
        include_str!("../migrations/0017_environments_hardening.sql"),
    ),
    (
        "0018_plugin_lifecycle_inbox",
        include_str!("../migrations/0018_plugin_lifecycle_inbox.sql"),
    ),
    (
        "0019_document_annotations",
        include_str!("../migrations/0019_document_annotations.sql"),
    ),
    (
        "0020_issue_reference_mentions",
        include_str!("../migrations/0020_issue_reference_mentions.sql"),
    ),
    (
        "0021_finance_events",
        include_str!("../migrations/0021_finance_events.sql"),
    ),
    (
        "0022_trust_policy_columns",
        include_str!("../migrations/0022_trust_policy_columns.sql"),
    ),
    (
        "0023_responsibilities",
        include_str!("../migrations/0023_responsibilities.sql"),
    ),
    (
        "0024_decisions",
        include_str!("../migrations/0024_decisions.sql"),
    ),
    ("0025_cases", include_str!("../migrations/0025_cases.sql")),
    (
        "0026_company_secret_bindings",
        include_str!("../migrations/0026_company_secret_bindings.sql"),
    ),
    (
        "0027_routine_run_idempotency",
        include_str!("../migrations/0027_routine_run_idempotency.sql"),
    ),
    (
        "0028_company_skill_widening",
        include_str!("../migrations/0028_company_skill_widening.sql"),
    ),
    (
        "0029_issue_comment_trust",
        include_str!("../migrations/0029_issue_comment_trust.sql"),
    ),
    (
        "0030_case_documents",
        include_str!("../migrations/0030_case_documents.sql"),
    ),
    ("0031_labels", include_str!("../migrations/0031_labels.sql")),
    (
        "0032_company_skill_policies",
        include_str!("../migrations/0032_company_skill_policies.sql"),
    ),
    (
        "0033_decision_effect_executions",
        include_str!("../migrations/0033_decision_effect_executions.sql"),
    ),
    (
        "0034_chat_channels",
        include_str!("../migrations/0034_chat_channels.sql"),
    ),
    (
        "0035_access_invites",
        include_str!("../migrations/0035_access_invites.sql"),
    ),
    (
        "0036_secrets_widening",
        include_str!("../migrations/0036_secrets_widening.sql"),
    ),
    (
        "0037_case_annotations",
        include_str!("../migrations/0037_case_annotations.sql"),
    ),
    (
        "0038_secrets_provider_configs",
        include_str!("../migrations/0038_secrets_provider_configs.sql"),
    ),
    (
        "0039_user_secret_definitions",
        include_str!("../migrations/0039_user_secret_definitions.sql"),
    ),
    (
        "0040_issue_presence",
        include_str!("../migrations/0040_issue_presence.sql"),
    ),
    (
        "0041_cli_auth_challenges",
        include_str!("../migrations/0041_cli_auth_challenges.sql"),
    ),
    (
        "0042_secret_access_events",
        include_str!("../migrations/0042_secret_access_events.sql"),
    ),
    (
        "0043_company_secret_proposals",
        include_str!("../migrations/0043_company_secret_proposals.sql"),
    ),
    (
        "0044_issue_conversation_trust",
        include_str!("../migrations/0044_issue_conversation_trust.sql"),
    ),
    (
        "0045_user_secret_declarations",
        include_str!("../migrations/0045_user_secret_declarations.sql"),
    ),
];

/// Store errors. Database details (SQL text, driver messages) are kept in
/// `Database` for operator logs; API layers map variants to HTTP codes and
/// never echo raw SQL to clients.
#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("database error: {0}")]
    Database(#[from] sqlx::Error),
    #[error("not found: {0}")]
    NotFound(String),
    #[error("conflict: {0}")]
    Conflict(String),
    #[error("invalid stored value for {0}: {1}")]
    InvalidData(String, String),
    #[error("invalid JSON stored for {0}: {1}")]
    InvalidJson(String, String),
    /// Guarded skill delete (Phase 15 W1): an active or
    /// recovering run may still need the skill (unknown pins
    /// fail closed, or a pin names one of its versions). The
    /// route maps it to the upstream-wording 422; message text
    /// lives in the route, never in SQL.
    #[error("skill protected by an active or recovering run")]
    SkillProtected,
    /// Guarded skill delete (Phase 15 W1): agent names (sorted
    /// ascending) whose `desiredSkills` still reference the
    /// skill. The route embeds them in the upstream-wording 422.
    #[error("skill in use by agents: {0:?}")]
    SkillInUse(Vec<String>),
}

pub type StoreResult<T> = Result<T, StoreError>;

fn fmt_time(value: OffsetDateTime) -> String {
    // Canonical form: UTC, fixed millisecond width, trailing Z. Lexical
    // order then equals chronological order on both engines, which the
    // due-trigger scan and month windows rely on.
    let fmt = time::macros::format_description!(
        "[year]-[month]-[day]T[hour]:[minute]:[second].[subsecond digits:3]Z"
    );
    value
        .to_offset(time::UtcOffset::UTC)
        .format(&fmt)
        .expect("OffsetDateTime formats canonically")
}

fn parse_time(what: &str, value: &str) -> StoreResult<OffsetDateTime> {
    OffsetDateTime::parse(value, &Rfc3339)
        .map_err(|_| StoreError::InvalidData(what.to_owned(), value.to_owned()))
}

fn parse_uuid(what: &str, value: &str) -> StoreResult<Uuid> {
    Uuid::parse_str(value).map_err(|_| StoreError::InvalidData(what.to_owned(), value.to_owned()))
}

fn text(row: &sqlx::any::AnyRow, column: &str) -> StoreResult<String> {
    row.try_get::<String, _>(column)
        .map_err(|e| StoreError::InvalidData(column.to_owned(), e.to_string()))
}

fn opt_text(row: &sqlx::any::AnyRow, column: &str) -> StoreResult<Option<String>> {
    row.try_get::<Option<String>, _>(column)
        .map_err(|e| StoreError::InvalidData(column.to_owned(), e.to_string()))
}

fn int(row: &sqlx::any::AnyRow, column: &str) -> StoreResult<i64> {
    row.try_get::<i64, _>(column)
        .map_err(|e| StoreError::InvalidData(column.to_owned(), e.to_string()))
}

fn opt_int(row: &sqlx::any::AnyRow, column: &str) -> StoreResult<Option<i64>> {
    row.try_get::<Option<i64>, _>(column)
        .map_err(|e| StoreError::InvalidData(column.to_owned(), e.to_string()))
}

fn opt_uuid(row: &sqlx::any::AnyRow, column: &str) -> StoreResult<Option<Uuid>> {
    match opt_text(row, column)? {
        Some(value) => Ok(Some(parse_uuid(column, &value)?)),
        None => Ok(None),
    }
}

fn opt_time(row: &sqlx::any::AnyRow, column: &str) -> StoreResult<Option<OffsetDateTime>> {
    match opt_text(row, column)? {
        Some(value) => Ok(Some(parse_time(column, &value)?)),
        None => Ok(None),
    }
}

fn json_text(row: &sqlx::any::AnyRow, column: &str) -> StoreResult<Value> {
    let raw = text(row, column)?;
    serde_json::from_str(&raw)
        .map_err(|e| StoreError::InvalidJson(column.to_owned(), e.to_string()))
}

fn opt_json(row: &sqlx::any::AnyRow, column: &str) -> StoreResult<Option<Value>> {
    match opt_text(row, column)? {
        Some(raw) => serde_json::from_str(&raw)
            .map(Some)
            .map_err(|e| StoreError::InvalidJson(column.to_owned(), e.to_string())),
        None => Ok(None),
    }
}

/// Parsed JSON column or `Value::Null` (Phase 11 S1 trust
/// projections: `sourceTrust` is null when no stamp is stored).
fn opt_json_or_null(row: &sqlx::any::AnyRow, column: &str) -> StoreResult<Value> {
    Ok(opt_json(row, column)?.unwrap_or(Value::Null))
}

fn status<T>(what: &str, value: &str) -> StoreResult<T>
where
    T: FromStr,
    T::Err: std::fmt::Display,
{
    T::from_str(value).map_err(|e| StoreError::InvalidData(what.to_owned(), e.to_string()))
}

/// Single desired-skill usage matcher (Phase 15 W1, contract
/// section 5.1 pin 3). Signature:
/// `desired_entry_for_skill_config(agent_config, source_key,
/// source_slug, source_id) -> Option<Option<String>>`.
///
/// Exact semantics of the server's `desired_entry_for_skill`
/// (pinned shape `paperclipSkillSync.desiredSkills[]` of
/// string | `{key, versionId?}`): `None` = the agent config
/// carries no desired list, or no entry matches the source;
/// `Some(version_id)` = the first matching entry, where the
/// inner `None` means a matched entry with no (non-blank)
/// `versionId`. An entry matches when its slug-normalized
/// key (per `/`-segment, upstream `normalizeSkillKey`:
/// trim, lowercase, runs of non-`[a-z0-9]` collapse to `-`,
/// edge `-` trimmed, empty segments dropped) equals the
/// likewise-normalized source key, slug, or key last
/// segment, or its trimmed lowercased form equals the
/// source id; blank keys and non-string/non-object entries
/// are skipped. Living in the db crate is the point: the
/// guarded delete matches inside its transaction here, and
/// the server fn delegates to this one (the db crate cannot
/// call the server crate) — one matcher, no fork. Recorded
/// safe-direction divergence (unchanged from Phase 14):
/// slug/last-segment/id matches may false-positive block a
/// delete. GAP-FIX (security review MEDIUM/LOW): segment
/// slug-normalization now also counts the non-canonical
/// spellings upstream counts (`a//b`, trailing slash,
/// underscore forms) instead of missing them.
/// One upstream `normalizeAgentUrlKey` segment: trim,
/// lowercase, runs of non-`[a-z0-9]` collapse to a single
/// `-`, edge `-` trimmed; empty result is `None`.
fn normalize_skill_slug_segment(value: &str) -> Option<String> {
    let mut out = String::with_capacity(value.len());
    let mut pending_dash = false;
    for ch in value.trim().chars() {
        if ch.is_ascii_alphanumeric() {
            if pending_dash && !out.is_empty() {
                out.push('-');
            }
            pending_dash = false;
            out.extend(ch.to_lowercase());
        } else {
            pending_dash = true;
        }
    }
    if out.is_empty() { None } else { Some(out) }
}

/// Upstream `normalizeSkillKey`: slug-normalize each
/// `/`-segment, drop empty segments, rejoin with `/`.
fn normalize_skill_key(value: &str) -> Option<String> {
    let segments: Vec<String> = value
        .split('/')
        .filter_map(normalize_skill_slug_segment)
        .collect();
    if segments.is_empty() {
        None
    } else {
        Some(segments.join("/"))
    }
}

pub fn desired_entry_for_skill_config(
    agent_config: &Value,
    source_key: &str,
    source_slug: &str,
    source_id: &str,
) -> Option<Option<String>> {
    let desired = agent_config
        .get("paperclipSkillSync")?
        .get("desiredSkills")?
        .as_array()?;
    let last_segment = source_key.rsplit('/').next().unwrap_or(source_key);
    let source_key_norm = normalize_skill_key(source_key);
    let source_slug_norm = normalize_skill_key(source_slug);
    let last_segment_norm = normalize_skill_key(last_segment);
    let source_id_norm = source_id.trim().to_lowercase();
    for entry in desired {
        let (raw_key, version_id) = match entry {
            Value::String(text) => (text.trim().to_owned(), None),
            Value::Object(map) => {
                let key = map
                    .get("key")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .trim()
                    .to_owned();
                let version = map
                    .get("versionId")
                    .and_then(Value::as_str)
                    .filter(|text| !text.trim().is_empty())
                    .map(str::to_owned);
                (key, version)
            }
            _ => continue,
        };
        if raw_key.is_empty() {
            continue;
        }
        // GAP-FIX: slug-normalize per segment (upstream
        // `normalizeSkillKey`) so non-canonical spellings
        // (`a//b`, trailing slash, underscore forms) count
        // as upstream counts them; the id arm keeps the
        // exact trimmed-lowercase compare.
        let normalized = normalize_skill_key(&raw_key);
        let matches = normalized.is_some()
            && (normalized == source_key_norm
                || normalized == source_slug_norm
                || normalized == last_segment_norm
                || raw_key.trim().to_lowercase() == source_id_norm);
        if matches {
            return Some(version_id);
        }
    }
    None
}

/// Row-level twin of the `desired_entry_for_skill_config`
/// match arms (Phase 20 rename): same normalized
/// key/slug/last-segment/id predicate applied to ONE raw
/// entry key, so the rename rewrite touches exactly the
/// entries the matcher counts.
fn rename_entry_matches(
    raw_key: &str,
    source_key_norm: &Option<String>,
    source_slug_norm: &Option<String>,
    last_segment_norm: &Option<String>,
    source_id_norm: &str,
) -> bool {
    let trimmed = raw_key.trim();
    if trimmed.is_empty() {
        return false;
    }
    let normalized = normalize_skill_key(trimmed);
    normalized.is_some()
        && (&normalized == source_key_norm
            || &normalized == source_slug_norm
            || &normalized == last_segment_norm
            || trimmed.to_lowercase() == source_id_norm)
}

/// Upstream `isPlainYamlScalar` (frontmatter.ts): plain
/// single-line scalars stay bare; anything else is
/// JSON-quoted by `stringifyYamlScalar`. Newline names take
/// the quoted arm here (upstream block-scalars them); the
/// route forbids multiline names, so this is defensive only.
fn is_plain_yaml_scalar(value: &str) -> bool {
    if value.is_empty() || value.trim() != value {
        return false;
    }
    if matches!(value, "null" | "~" | "true" | "false" | "[]" | "{}") {
        return false;
    }
    // /^-?\d+(\.\d+)?$/u
    let digits = value.strip_prefix('-').unwrap_or(value);
    let numeric = {
        let mut parts = digits.splitn(2, '.');
        let int_part = parts.next().unwrap_or_default();
        let frac = parts.next();
        !int_part.is_empty()
            && int_part.bytes().all(|b| b.is_ascii_digit())
            && frac.is_none_or(|f| !f.is_empty() && f.bytes().all(|b| b.is_ascii_digit()))
    };
    if numeric {
        return false;
    }
    if value.chars().any(|c| "\"'[]{}#,>&*!|@`:\n\r".contains(c)) {
        return false;
    }
    true
}

fn yaml_name_scalar(value: &str) -> String {
    if is_plain_yaml_scalar(value) {
        value.to_owned()
    } else {
        serde_json::to_string(value).unwrap_or_default()
    }
}

/// Port of upstream `rewriteFrontmatterName`
/// (company-skills.ts `:663`): within the leading `---`
/// block only (split/join per frontmatter.ts), replace the
/// FIRST line matching `^name\s*:` with the stringified
/// `name: {newName}` line; no block / no name line leaves
/// the markdown byte-unchanged.
fn rewrite_frontmatter_name(markdown: &str, new_name: &str) -> String {
    if !markdown.starts_with("---\n") {
        return markdown.to_owned();
    }
    let Some(closing) = markdown[3..].find("\n---\n").map(|i| i + 3) else {
        return markdown.to_owned();
    };
    let frontmatter_text = if closing >= 4 {
        &markdown[4..closing]
    } else {
        ""
    };
    let body = &markdown[closing + 5..];
    let replacement = format!("name: {}", yaml_name_scalar(new_name));
    let mut replaced = false;
    let mut next_lines: Vec<String> = Vec::new();
    for line in frontmatter_text.split('\n') {
        let is_name_line = line
            .strip_prefix("name")
            .is_some_and(|rest| rest.trim_start().starts_with(':'));
        if !replaced && is_name_line {
            replaced = true;
            next_lines.push(replacement.clone());
        } else {
            next_lines.push(line.to_owned());
        }
    }
    if !replaced {
        return markdown.to_owned();
    }
    format!("---\n{}\n---\n{}", next_lines.join("\n"), body)
}

/// The Phase-1 store. Clone-cheap (pool handle inside).
#[derive(Clone)]
pub struct Store {
    pool: AnyPool,
    /// True when the URL named SQLite (embedded dev mode).
    pub sqlite: bool,
}

impl Store {
    /// Connect and apply pending migrations. `url` may be a `sqlite://`
    /// path (created if missing) or `postgres://…`. Refuses nothing else:
    /// unknown schemes fail with the driver error, never a silent fallback.
    fn pool_options(max_connections: u32) -> sqlx::any::AnyPoolOptions {
        sqlx::any::AnyPoolOptions::new()
            .max_connections(max_connections)
            .after_connect(|conn, _opts| {
                Box::pin(async move {
                    // SQLite-only pragmas; ignored on Postgres where they
                    // are syntax errors. FK enforcement must be ON per
                    // connection or the DDL's REFERENCES are dead code.
                    let _ = conn.execute("PRAGMA foreign_keys=ON").await;
                    let _ = conn.execute("PRAGMA busy_timeout=5000").await;
                    let _ = conn.execute("PRAGMA journal_mode=WAL").await;
                    Ok(())
                })
            })
    }

    pub async fn connect(url: &str) -> StoreResult<Self> {
        // sqlx AnyPool needs driver registration once per process.
        sqlx::any::install_default_drivers();
        let sqlite = url.starts_with("sqlite:");
        let pool = Self::pool_options(if sqlite { 4 } else { 16 })
            .connect(url)
            .await?;
        let store = Self { pool, sqlite };
        store.migrate().await?;
        Ok(store)
    }

    /// In-memory SQLite store for tests (single connection keeps the
    /// database alive for the pool's lifetime).
    pub async fn connect_memory() -> StoreResult<Self> {
        sqlx::any::install_default_drivers();
        let pool = Self::pool_options(1).connect("sqlite::memory:").await?;
        let store = Self { pool, sqlite: true };
        store.migrate().await?;
        Ok(store)
    }

    /// Apply the embedded migration set once (idempotent DDL + ledger).
    pub async fn migrate(&self) -> StoreResult<()> {
        self.pool
            .execute(
                "CREATE TABLE IF NOT EXISTS schema_migrations (version TEXT PRIMARY KEY, applied_at TEXT NOT NULL)",
            )
            .await?;
        for (version, sql) in MIGRATIONS {
            let applied: Option<String> =
                sqlx::query_scalar("SELECT version FROM schema_migrations WHERE version = ?")
                    .bind(version)
                    .fetch_optional(&self.pool)
                    .await?;
            if applied.is_some() {
                continue;
            }
            // One transaction per migration: the DDL batch and its ledger
            // row commit together or not at all, so a crash mid-migration
            // can never leave half-applied schema behind a recorded
            // version (or applied schema with no ledger row).
            let mut tx = self.pool.begin().await?;
            (&mut *tx).execute(*sql).await?;
            sqlx::query("INSERT INTO schema_migrations (version, applied_at) VALUES (?, ?)")
                .bind(version)
                .bind(fmt_time(now()))
                .execute(&mut *tx)
                .await?;
            tx.commit().await?;
        }
        Ok(())
    }

    pub fn pool(&self) -> &AnyPool {
        &self.pool
    }

    /// Wrap an existing pool without connecting or migrating
    /// (Phase 19 A1 harness): staged-schema tests must run
    /// store reads on a pool whose schema predates later
    /// migrations, then re-run them after another `Store`
    /// applies the remaining migrations to the same file.
    /// Callers own migration state; `migrate` is NOT run here.
    pub fn from_pool(pool: AnyPool, sqlite: bool) -> Self {
        Self { pool, sqlite }
    }

    /// Same-company guard for an optional FK reference: when present, the
    /// referenced row must exist and belong to `company_id`. A missing or
    /// cross-company reference is a Conflict (never a raw FK Database
    /// error leaking SQL to the API layer).
    async fn validate_same_company_ref(
        &self,
        table: &str,
        label: &str,
        id: Option<Uuid>,
        company_id: Uuid,
    ) -> StoreResult<()> {
        let Some(id) = id else { return Ok(()) };
        // Literal SQL per table (table is an internal constant at every
        // call site, never user input); sqlx rejects dynamic SQL strings.
        let row = match table {
            "projects" => {
                sqlx::query("SELECT company_id FROM projects WHERE id = ?")
                    .bind(id.to_string())
                    .fetch_optional(&self.pool)
                    .await?
            }
            "goals" => {
                sqlx::query("SELECT company_id FROM goals WHERE id = ?")
                    .bind(id.to_string())
                    .fetch_optional(&self.pool)
                    .await?
            }
            "issues" => {
                sqlx::query("SELECT company_id FROM issues WHERE id = ?")
                    .bind(id.to_string())
                    .fetch_optional(&self.pool)
                    .await?
            }
            "cases" => {
                sqlx::query("SELECT company_id FROM cases WHERE id = ?")
                    .bind(id.to_string())
                    .fetch_optional(&self.pool)
                    .await?
            }
            "agents" => {
                sqlx::query("SELECT company_id FROM agents WHERE id = ?")
                    .bind(id.to_string())
                    .fetch_optional(&self.pool)
                    .await?
            }
            "heartbeat_runs" => {
                sqlx::query("SELECT company_id FROM heartbeat_runs WHERE id = ?")
                    .bind(id.to_string())
                    .fetch_optional(&self.pool)
                    .await?
            }
            other => {
                return Err(StoreError::InvalidData(
                    "table".to_owned(),
                    other.to_owned(),
                ));
            }
        };
        let conflict = || {
            StoreError::Conflict(format!(
                "referenced {label} {id} belongs to another company or does not exist"
            ))
        };
        let Some(row) = row else {
            return Err(conflict());
        };
        let owner = parse_uuid("company_id", &text(&row, "company_id")?)?;
        if owner != company_id {
            Err(conflict())
        } else {
            Ok(())
        }
    }

    /// Transaction-bound variant of `validate_same_company_ref`
    /// (Phase 14 U2): same guard, evaluated on the caller's `conn`
    /// so ref validation, the issue insert, and any relation rows
    /// commit or roll back together. `table` is an internal
    /// constant at every call site, never user input.
    async fn validate_same_company_ref_tx(
        conn: &mut sqlx::AnyConnection,
        table: &str,
        label: &str,
        id: Option<Uuid>,
        company_id: Uuid,
    ) -> StoreResult<()> {
        let Some(id) = id else { return Ok(()) };
        let row = match table {
            "projects" => {
                sqlx::query("SELECT company_id FROM projects WHERE id = ?")
                    .bind(id.to_string())
                    .fetch_optional(&mut *conn)
                    .await?
            }
            "goals" => {
                sqlx::query("SELECT company_id FROM goals WHERE id = ?")
                    .bind(id.to_string())
                    .fetch_optional(&mut *conn)
                    .await?
            }
            "issues" => {
                sqlx::query("SELECT company_id FROM issues WHERE id = ?")
                    .bind(id.to_string())
                    .fetch_optional(&mut *conn)
                    .await?
            }
            "agents" => {
                sqlx::query("SELECT company_id FROM agents WHERE id = ?")
                    .bind(id.to_string())
                    .fetch_optional(&mut *conn)
                    .await?
            }
            other => {
                return Err(StoreError::InvalidData(
                    "table".to_owned(),
                    other.to_owned(),
                ));
            }
        };
        let conflict = || {
            StoreError::Conflict(format!(
                "referenced {label} {id} belongs to another company or does not exist"
            ))
        };
        let Some(row) = row else {
            return Err(conflict());
        };
        let owner = parse_uuid("company_id", &text(&row, "company_id")?)?;
        if owner != company_id {
            Err(conflict())
        } else {
            Ok(())
        }
    }
}

/// Map a constraint violation on insert to Conflict; anything else stays
/// a Database error for operator logs.
/// Map an environments unique violation to the pinned Conflict
/// message: the partial local index (migration 0017) names
/// itself in the driver message on both engines, everything
/// else unique is the name column.
fn environment_unique_conflict(e: sqlx::Error) -> StoreError {
    match e {
        sqlx::Error::Database(ref d) if d.is_unique_violation() => {
            if d.message().contains("local") {
                StoreError::Conflict(
                    "A local environment already exists for this instance.".to_owned(),
                )
            } else {
                StoreError::Conflict("an environment with this name already exists".to_owned())
            }
        }
        other => StoreError::Database(other),
    }
}

fn constraint_conflict(e: sqlx::Error, message: String) -> StoreError {
    match e {
        sqlx::Error::Database(ref d)
            if d.is_unique_violation()
                || d.is_foreign_key_violation()
                || d.is_check_violation() =>
        {
            StoreError::Conflict(message)
        }
        other => StoreError::Database(other),
    }
}

/// Fields for a new issue. The identifier is allocated from the company
/// counter by the store; callers never choose numbers.
///
/// `blocked_by_issue_ids` (Phase 14 U2): issues that block this one;
/// each becomes a `blocks` relation row `(blocker -> new issue)` in
/// the creation transaction. Duplicates are deduped; each blocker
/// must exist in the same company, must not be the new issue
/// itself, and must not close a blocked-by cycle. Normal HTTP
/// create passes an empty vec (no `blockedByIssueIds` input this
/// phase); the decisions `create_issue` executor passes the signed
/// draft list.
pub struct NewIssue {
    pub project_id: Option<Uuid>,
    pub goal_id: Option<Uuid>,
    pub parent_id: Option<Uuid>,
    pub title: String,
    pub description: Option<String>,
    pub priority: IssuePriority,
    pub assignee_agent_id: Option<Uuid>,
    pub assignee_user_id: Option<String>,
    pub blocked_by_issue_ids: Vec<Uuid>,
}

/// Exact decimal rendering of a sub-cent sum: cents with exactly
/// 7 fractional digits (Phase 9 contract section 8.3 pin; sums
/// stay i64 — this is formatting only).
fn cost_exact_cents(amount_sub_cents: i64) -> String {
    let sign = if amount_sub_cents < 0 { "-" } else { "" };
    let magnitude = amount_sub_cents.unsigned_abs();
    format!(
        "{}{}.{:07}",
        sign,
        magnitude / 10_000_000,
        magnitude % 10_000_000
    )
}

/// Display parse of the exact string (never used for storage).
fn cost_spend_cents(amount_sub_cents: i64) -> f64 {
    cost_exact_cents(amount_sub_cents)
        .parse::<f64>()
        .unwrap_or(0.0)
}

/// Canonicalize RFC3339 range bounds to stored-stamp form so
/// lexical comparison is chronological on both engines.
fn cost_range_bounds(
    from: Option<&str>,
    to: Option<&str>,
) -> StoreResult<(Option<String>, Option<String>)> {
    let from = match from {
        Some(v) => Some(fmt_time(parse_time("from", v)?)),
        None => None,
    };
    let to = match to {
        Some(v) => Some(fmt_time(parse_time("to", v)?)),
        None => None,
    };
    Ok((from, to))
}

fn budget_incident_from(row: &sqlx::any::AnyRow) -> StoreResult<Value> {
    Ok(serde_json::json!({
        "id": text(row, "id")?,
        "companyId": text(row, "company_id")?,
        "policyId": text(row, "policy_id")?,
        "scopeType": text(row, "scope_type")?,
        "scopeId": text(row, "scope_id")?,
        "windowKind": text(row, "window_kind")?,
        "windowStart": text(row, "window_start")?,
        "windowEnd": text(row, "window_end")?,
        "thresholdType": text(row, "threshold_type")?,
        "amountLimitCents": int(row, "amount_limit")?,
        "amountObservedSubCents": int(row, "amount_observed_sub_cents")?,
        "status": text(row, "status")?,
        "approvalId": opt_text(row, "approval_id")?,
        "approvalStatus": opt_text(row, "approval_status")?,
        "resolvedAt": opt_text(row, "resolved_at")?,
        "createdAt": text(row, "created_at")?,
        "updatedAt": text(row, "updated_at")?,
    }))
}

fn company_from(row: &sqlx::any::AnyRow) -> StoreResult<Company> {
    Ok(Company {
        id: parse_uuid("id", &text(row, "id")?)?,
        name: text(row, "name")?,
        description: opt_text(row, "description")?,
        status: status("status", &text(row, "status")?)?,
        issue_prefix: text(row, "issue_prefix")?,
        issue_counter: int(row, "issue_counter")?,
        budget_monthly_cents: int(row, "budget_monthly_cents")?,
        spent_sub_cents: int(row, "spent_sub_cents")?,
        require_board_approval_for_new_agents: int(row, "require_board_approval_for_new_agents")?
            != 0,
        created_at: parse_time("created_at", &text(row, "created_at")?)?,
        updated_at: parse_time("updated_at", &text(row, "updated_at")?)?,
    })
}

fn agent_from(row: &sqlx::any::AnyRow) -> StoreResult<Agent> {
    Ok(Agent {
        id: parse_uuid("id", &text(row, "id")?)?,
        company_id: parse_uuid("company_id", &text(row, "company_id")?)?,
        name: text(row, "name")?,
        role: status("role", &text(row, "role")?)?,
        title: opt_text(row, "title")?,
        status: status("status", &text(row, "status")?)?,
        reports_to: opt_uuid(row, "reports_to")?,
        capabilities: opt_text(row, "capabilities")?,
        adapter_type: AdapterType::new(text(row, "adapter_type")?)
            .map_err(|e| StoreError::InvalidData("adapter_type".into(), e.to_string()))?,
        adapter_config: json_text(row, "adapter_config")?,
        runtime_config: json_text(row, "runtime_config")?,
        default_environment_id: opt_uuid(row, "default_environment_id")?,
        budget_monthly_cents: int(row, "budget_monthly_cents")?,
        spent_sub_cents: int(row, "spent_sub_cents")?,
        last_heartbeat_at: opt_time(row, "last_heartbeat_at")?,
        created_at: parse_time("created_at", &text(row, "created_at")?)?,
        updated_at: parse_time("updated_at", &text(row, "updated_at")?)?,
    })
}

fn goal_from(row: &sqlx::any::AnyRow) -> StoreResult<Goal> {
    Ok(Goal {
        id: parse_uuid("id", &text(row, "id")?)?,
        company_id: parse_uuid("company_id", &text(row, "company_id")?)?,
        title: text(row, "title")?,
        description: opt_text(row, "description")?,
        level: status("level", &text(row, "level")?)?,
        status: status("status", &text(row, "status")?)?,
        parent_id: opt_uuid(row, "parent_id")?,
        owner_agent_id: opt_uuid(row, "owner_agent_id")?,
        created_at: parse_time("created_at", &text(row, "created_at")?)?,
        updated_at: parse_time("updated_at", &text(row, "updated_at")?)?,
    })
}

fn project_from(row: &sqlx::any::AnyRow) -> StoreResult<Project> {
    Ok(Project {
        id: parse_uuid("id", &text(row, "id")?)?,
        company_id: parse_uuid("company_id", &text(row, "company_id")?)?,
        goal_id: opt_uuid(row, "goal_id")?,
        name: text(row, "name")?,
        description: opt_text(row, "description")?,
        status: status("status", &text(row, "status")?)?,
        lead_agent_id: opt_uuid(row, "lead_agent_id")?,
        created_at: parse_time("created_at", &text(row, "created_at")?)?,
        updated_at: parse_time("updated_at", &text(row, "updated_at")?)?,
    })
}

fn issue_from(row: &sqlx::any::AnyRow) -> StoreResult<Issue> {
    Ok(Issue {
        id: parse_uuid("id", &text(row, "id")?)?,
        company_id: parse_uuid("company_id", &text(row, "company_id")?)?,
        project_id: opt_uuid(row, "project_id")?,
        goal_id: opt_uuid(row, "goal_id")?,
        parent_id: opt_uuid(row, "parent_id")?,
        title: text(row, "title")?,
        description: opt_text(row, "description")?,
        status: status("status", &text(row, "status")?)?,
        priority: status("priority", &text(row, "priority")?)?,
        assignee_agent_id: opt_uuid(row, "assignee_agent_id")?,
        assignee_user_id: opt_text(row, "assignee_user_id")?,
        checkout_run_id: opt_uuid(row, "checkout_run_id")?,
        execution_run_id: opt_uuid(row, "execution_run_id")?,
        identifier: opt_text(row, "identifier")?,
        issue_number: opt_int(row, "issue_number")?,
        started_at: opt_time(row, "started_at")?,
        completed_at: opt_time(row, "completed_at")?,
        cancelled_at: opt_time(row, "cancelled_at")?,
        source_trust: opt_json(row, "source_trust")?,
        conversation_agent_id: opt_uuid(row, "conversation_agent_id")?,
        conversation_user_id: opt_text(row, "conversation_user_id")?,
        conversation_state: opt_text(row, "conversation_state")?,
        conversation_boundary_comment_id: opt_uuid(row, "conversation_boundary_comment_id")?,
        conversation_session_generation: opt_int(row, "conversation_session_generation")?
            .unwrap_or(0),
        created_at: parse_time("created_at", &text(row, "created_at")?)?,
        updated_at: parse_time("updated_at", &text(row, "updated_at")?)?,
    })
}

fn approval_from(row: &sqlx::any::AnyRow) -> StoreResult<Approval> {
    Ok(Approval {
        id: parse_uuid("id", &text(row, "id")?)?,
        company_id: parse_uuid("company_id", &text(row, "company_id")?)?,
        approval_type: status("type", &text(row, "type")?)?,
        status: status("status", &text(row, "status")?)?,
        requested_by_agent_id: opt_uuid(row, "requested_by_agent_id")?,
        decided_by_user_id: opt_text(row, "decided_by_user_id")?,
        decided_at: opt_time(row, "decided_at")?,
        payload: json_text(row, "payload")?,
        created_at: parse_time("created_at", &text(row, "created_at")?)?,
        updated_at: parse_time("updated_at", &text(row, "updated_at")?)?,
    })
}

impl Store {
    // -- companies -------------------------------------------------------

    pub async fn create_company(&self, name: &str, issue_prefix: &str) -> StoreResult<Company> {
        let id = new_id();
        let stamp = fmt_time(now());
        sqlx::query(
            "INSERT INTO companies (id, name, issue_prefix, created_at, updated_at) VALUES (?, ?, ?, ?, ?)",
        )
        .bind(id.to_string())
        .bind(name)
        .bind(issue_prefix)
        .bind(&stamp)
        .bind(&stamp)
        .execute(&self.pool)
        .await
        .map_err(|e| match e {
            sqlx::Error::Database(ref d) if d.is_unique_violation() => {
                StoreError::Conflict(format!("issue prefix {issue_prefix} already exists"))
            }
            other => StoreError::Database(other),
        })?;
        self.get_company(id).await
    }

    pub async fn get_company(&self, id: Uuid) -> StoreResult<Company> {
        let row = sqlx::query("SELECT id,name,description,status,pause_reason,paused_at,issue_prefix,issue_counter,budget_monthly_cents,spend_month_utc,spent_sub_cents,default_responsible_user_id,require_board_approval_for_new_agents,created_at,updated_at,interaction_resolver_governance FROM companies WHERE id = ?")
            .bind(id.to_string())
            .fetch_optional(&self.pool)
            .await?
            .ok_or_else(|| StoreError::NotFound(format!("company {id}")))?;
        company_from(&row)
    }

    pub async fn list_companies(&self) -> StoreResult<Vec<Company>> {
        let rows = sqlx::query("SELECT id,name,description,status,pause_reason,paused_at,issue_prefix,issue_counter,budget_monthly_cents,spend_month_utc,spent_sub_cents,default_responsible_user_id,require_board_approval_for_new_agents,created_at,updated_at,interaction_resolver_governance FROM companies ORDER BY created_at, id")
            .fetch_all(&self.pool)
            .await?;
        rows.iter().map(company_from).collect()
    }

    /// Allocate the next per-company issue number. One UPDATE … RETURNING;
    /// self-correcting against max(issue_number) like upstream.
    pub async fn allocate_issue_number(&self, company_id: Uuid) -> StoreResult<i64> {
        let row = sqlx::query(
            "UPDATE companies SET issue_counter = CASE \
               WHEN issue_counter >= (SELECT COALESCE(MAX(issue_number), 0) FROM issues WHERE company_id = companies.id) \
               THEN issue_counter + 1 \
               ELSE (SELECT COALESCE(MAX(issue_number), 0) + 1 FROM issues WHERE company_id = companies.id) \
             END, updated_at = ? WHERE id = ? RETURNING issue_counter",
        )
        .bind(fmt_time(now()))
        .bind(company_id.to_string())
        .fetch_optional(&self.pool)
        .await?
        .ok_or_else(|| StoreError::NotFound(format!("company {company_id}")))?;
        int(&row, "issue_counter")
    }

    /// Add spend to the company rollup counters (exact integer sub-cents).
    pub async fn add_company_spend(&self, company_id: Uuid, sub_cents: i64) -> StoreResult<()> {
        sqlx::query(
            "UPDATE companies SET spent_sub_cents = spent_sub_cents + ?, updated_at = ? WHERE id = ?",
        )
        .bind(sub_cents)
        .bind(fmt_time(now()))
        .bind(company_id.to_string())
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    // -- agents ----------------------------------------------------------

    pub async fn create_agent(
        &self,
        company_id: Uuid,
        name: &str,
        role: AgentRole,
        adapter_type: &AdapterType,
        adapter_config: &Value,
        created_by_user_id: Option<&str>,
        pending_approval: bool,
    ) -> StoreResult<Agent> {
        let id = new_id();
        let stamp = fmt_time(now());
        let status = if pending_approval {
            AgentStatus::PendingApproval
        } else {
            AgentStatus::Idle
        };
        sqlx::query(
            "INSERT INTO agents (id, company_id, name, role, status, adapter_type, adapter_config, created_by_user_id, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(id.to_string())
        .bind(company_id.to_string())
        .bind(name)
        .bind(role.as_str())
        .bind(status.as_str())
        .bind(adapter_type.as_str())
        .bind(adapter_config.to_string())
        .bind(created_by_user_id)
        .bind(&stamp)
        .bind(&stamp)
        .execute(&self.pool)
        .await?;
        self.get_agent(id).await
    }

    /// Atomic agent materializer for import apply + teams install
    /// (Phase 11 contract S4.2/S5.2, shared by both lanes). Lane C
    /// implemented this op because the L-DB lane had not landed it
    /// when the lane ran (ownership deviation flagged by the lane;
    /// coordinator to re-own at integration). One transaction: agent
    /// inserts + secret rows + env-binding sync + the reportsTo
    /// second pass. Any failure rolls the whole batch back — zero
    /// partial agents, zero orphan secrets.
    ///
    /// Input element shape (lane-internal, JSON):
    /// `{slug, name, role, title?, capabilities?, adapter_type,
    /// adapter_config?, runtime_config?, permissions?,
    /// budget_monthly_cents?, env_bindings?, reports_to_slug?,
    /// reports_to_id?, pending_approval?, collision_strategy?,
    /// created_by_user_id?}` where `env_bindings` maps a KEY to
    /// `{"kind":"plain","value":...}` or
    /// `{"kind":"secret","secret_key":<slot>}`; `secret_ciphertexts`
    /// maps slot -> ciphertext (computed server-side pre-tx).
    /// Collision identity is the slugified name (agents carry no
    /// slug column): `skip` returns the existing agent untouched
    /// (no secret rows), `rename` suffix-dedupes the display name
    /// deterministically (`Name`, `Name (2)`, ...). Returns, in
    /// input order, `[{slug, id, name, action}]` with action
    /// `created` | `skipped`.
    /// Agents-only delegate of `import_apply_atomic` (existing
    /// caller/test shape unchanged, Phase 12 S5).
    pub async fn import_agents_atomic(
        &self,
        company_id: Uuid,
        inputs: &[Value],
        secret_ciphertexts: &std::collections::BTreeMap<String, String>,
    ) -> StoreResult<Vec<Value>> {
        let out = self
            .import_apply_atomic(company_id, inputs, &[], &[], &[], secret_ciphertexts)
            .await?;
        Ok(out
            .get("agents")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default())
    }

    /// Atomic import apply (Phase 12 S5; goals extension Phase
    /// 18 Z2; issues extension Phase 19 A2): agents section →
    /// projects section → goals section (create → links →
    /// parent second pass) → issues section → reportsTo second
    /// pass, ONE transaction (with `project_inputs`,
    /// `goal_inputs`, and `issue_inputs` empty the behavior is
    /// exactly the former `import_agents_atomic`). Returns
    /// `{"agents": [{slug,id,name,action}], "projects":
    /// [{slug,id,name,action,leadAgentId,leadWarning?}],
    /// "goals": [{slug,id,title,action}], "issues":
    /// [{slug,id,title,action}]}` with goal/issue action
    /// `created` | `skipped`.
    ///
    /// Project input element shape (lane-internal JSON):
    /// `{slug, name, action? ("create"|"skip"|"rename", alias
    /// `collision_strategy`), existing_project_id?,
    /// manifest_slug?, description?, color?, icon?, status?,
    /// visibility?, lead_agent_slug?, lead_agent_id?, env?
    /// (plain KEY->string object), env_bindings? (KEY ->
    /// {kind:"plain",value} | {kind:"secret",secret_key:<slot>}),
    /// execution_workspace_policy? (Value; string values exactly
    /// matching a workspace `key` hydrate to minted ids in-tx),
    /// workspaces? ([{key?, name, source_type?, cwd?, repo_url?,
    /// repo_ref?, default_ref?, visibility?, setup_command?,
    /// cleanup_command?, metadata?, is_primary?}]),
    /// created_by_user_id?}`. A project's own `goal_id` starts
    /// NULL; the goals section may set it (first-link set-if-
    /// NULL). `manifest_slug` records the manifest plan slug so
    /// goal links resolve renamed projects to their NEW ids.
    /// In-tx revalidation is binding (contract S5): slugs/lead/
    /// secret slots/workspace keys are rechecked inside the
    /// transaction — a bad project FK or env aborts the WHOLE
    /// apply including agents (recorded stronger-than-upstream
    /// divergence). The one soft case is an unresolved
    /// `lead_agent_slug`, which maps to a null lead plus a
    /// `leadWarning` on the result row.
    ///
    /// Goal input element shape (Phase 18 Z2 pin 4, lane-internal
    /// JSON; Rust-invented extension — upstream portability has
    /// no goals): `{slug, title, action? ("create"|"skip"|
    /// "rename", alias `collision_strategy`; `rename` creates
    /// under the already-renamed `title`), existing_goal_id?,
    /// description?, level? (default `task`), status? (default
    /// `planned`), parent_slug?, parent_id?, owner_agent_slug?,
    /// owner_agent_id?, project_manifest_slugs? ([string],
    /// aliases `project_slugs` / singular `project_slug`)}`.
    /// Pre-validation (before the tx, whole-apply abort on
    /// violation): slug/title nonempty, action in the enum set,
    /// level/status in the goal enums when present. In-tx:
    /// `skip` resolves `existing_goal_id` in-company else
    /// `InvalidData` abort, then STILL inserts links; `create`/
    /// `rename` INSERTs the goal row INCLUDING `description`/
    /// `status` (never the pool-bound `create_goal`, which omits
    /// them) with parent starting NULL (the parent pass below
    /// fills it); owner resolves at insert from
    /// `owner_agent_slug`/`owner_agent_id`, unknown refs left
    /// NULL silently (the route already warned). Links:
    /// `project_goals` INSERT … ON CONFLICT DO NOTHING per
    /// resolved project (deduped, listed order) + first resolved
    /// link per goal sets `projects.goal_id` only where NULL
    /// (skip-goals too). Resolution order for project refs:
    /// imported-by-manifest-slug FIRST, then the pre-existing
    /// `slugify(name)` map. Parent pass (created goals only):
    /// `parent_slug` resolves manifest-slug FIRST, then
    /// `slugify(title)`; self-parent and unknown parents stay
    /// NULL.
    ///
    /// Issue input element shape (Phase 19 A2 pin 4,
    /// lane-internal JSON): `{slug, title, action?
    /// ("create"|"skip"|"rename", alias `collision_strategy`),
    /// existing_issue_id?, description?, status?, priority?,
    /// billing_code?, project_manifest_slug?,
    /// project_workspace_key?, assignee_agent_slug?,
    /// parent_slug?, blocked_by_slugs? ([string]),
    /// timestamps?{created_at,updated_at,started_at,
    /// completed_at,cancelled_at} (top-level snake/camel keys
    /// also read; invalid RFC3339 ignored), comments?
    /// ([{body, author_type?, author_agent_slug?,
    /// author_user_id?, presentation?, metadata?,
    /// created_at?}]), created_by_user_id?}`. Pre-validation
    /// (before the tx, whole-apply abort): slug/title
    /// nonempty, action in the enum set. In-tx per input, in
    /// listed order: project resolves imported-by-manifest-
    /// slug FIRST, then the `slugify(name)` fallback; the
    /// workspace resolves ONLY from workspaces minted by this
    /// apply's projects section, else NULL; the assignee
    /// resolves imported ∪ existing, with
    /// `pending_approval`/`terminated` agents left NULL; the
    /// goal derives from the resolved project's `goal_id`
    /// (NULL wins) or, projectless, the company's earliest
    /// goal. Creation goes through `create_issue_in_tx`
    /// (`source_trust: None`, identifier allocated by its
    /// in-tx counter, manifest identifiers ignored), then a
    /// post-create UPDATE in the same tx lands status (valid
    /// else `backlog`; `in_progress` without an assignee →
    /// `todo`), `billing_code`, `project_workspace_id`, and
    /// preserved timestamps (`completed_at`/`cancelled_at`
    /// fall back to now for done/cancelled). Comments INSERT
    /// in-tx with author derivation (resolved agent → `agent`,
    /// else manifest `authorType == "user"` with an importing
    /// user (`created_by_user_id`) → `user` attributed to that
    /// importer — manifest author ids are ignored — else
    /// `system`) and verbatim
    /// `presentation`/`metadata` JSON text. Parent and
    /// blocked-by edges resolve against THIS batch's slug map
    /// only (second passes): missing/self/cyclic edges are
    /// skipped silently here (the route already warned), never
    /// passed at create time. `skip` resolves
    /// `existing_issue_id` in-company (`InvalidData` abort
    /// when unresolved, mirroring goals) and creates no row.
    /// `NewIssue` itself is NOT extended.
    pub async fn import_apply_atomic(
        &self,
        company_id: Uuid,
        inputs: &[Value],
        project_inputs: &[Value],
        goal_inputs: &[Value],
        issue_inputs: &[Value],
        secret_ciphertexts: &std::collections::BTreeMap<String, String>,
    ) -> StoreResult<Value> {
        fn slugify(input: &str) -> String {
            let mut slug = String::with_capacity(input.len());
            let mut last_was_dash = true;
            for ch in input.trim().chars() {
                if ch.is_ascii_alphanumeric() {
                    slug.push(ch.to_ascii_lowercase());
                    last_was_dash = false;
                } else if !last_was_dash {
                    slug.push('-');
                }
            }
            while slug.ends_with('-') {
                slug.pop();
            }
            slug
        }
        fn invalid(message: String) -> StoreError {
            StoreError::InvalidData("importAgentsAtomic".into(), message)
        }
        // Preserved import timestamps (Phase 19 A2 pin 4
        // step 5): read `timestamps{...}` first, then top-level
        // snake/camel keys; only valid RFC3339 survives,
        // normalized to the canonical store format.
        fn ts_value(input: &Value, plain: &str, camel: &str) -> Option<String> {
            let raw = input
                .get("timestamps")
                .and_then(|t| t.get(plain).or_else(|| t.get(camel)))
                .and_then(Value::as_str)
                .or_else(|| input.get(plain).and_then(Value::as_str))
                .or_else(|| input.get(camel).and_then(Value::as_str))?;
            let parsed = OffsetDateTime::parse(raw, &Rfc3339).ok()?;
            Some(fmt_time(parsed))
        }
        // Verbatim JSON text for comment presentation/metadata
        // (Phase 19 A2 pin 4 step 6, A19-8): strings as-is,
        // other values serialized, absent/null stays NULL.
        fn json_text(value: Option<&Value>) -> Option<String> {
            match value {
                None | Some(Value::Null) => None,
                Some(Value::String(text)) => Some(text.clone()),
                Some(other) => Some(other.to_string()),
            }
        }

        // Pre-validate every element before opening the transaction.
        let mut parsed: Vec<(String, AgentRole)> = Vec::with_capacity(inputs.len());
        for (index, input) in inputs.iter().enumerate() {
            let slug = input
                .get("slug")
                .and_then(Value::as_str)
                .filter(|text| !text.trim().is_empty())
                .ok_or_else(|| invalid(format!("inputs[{index}].slug is required")))?;
            let role_raw = input
                .get("role")
                .and_then(Value::as_str)
                .ok_or_else(|| invalid(format!("inputs[{index}].role is required")))?;
            let role = AgentRole::from_str(role_raw).map_err(|_| {
                invalid(format!(
                    "inputs[{index}].role \"{role_raw}\" is not a known agent role"
                ))
            })?;
            if input
                .get("name")
                .and_then(Value::as_str)
                .is_none_or(|text| text.trim().is_empty())
            {
                return Err(invalid(format!("inputs[{index}].name is required")));
            }
            if input
                .get("adapter_type")
                .and_then(Value::as_str)
                .is_none_or(|text| text.trim().is_empty())
            {
                return Err(invalid(format!("inputs[{index}].adapter_type is required")));
            }
            parsed.push((slug.to_owned(), role));
        }
        // Project elements pre-validate the same way (S5); the
        // in-tx rechecks below are the binding authority.
        for (index, input) in project_inputs.iter().enumerate() {
            if input
                .get("slug")
                .and_then(Value::as_str)
                .is_none_or(|text| text.trim().is_empty())
            {
                return Err(invalid(format!("project_inputs[{index}].slug is required")));
            }
            if input
                .get("name")
                .and_then(Value::as_str)
                .is_none_or(|text| text.trim().is_empty())
            {
                return Err(invalid(format!("project_inputs[{index}].name is required")));
            }
            let action = input
                .get("action")
                .or_else(|| input.get("collision_strategy"))
                .and_then(Value::as_str)
                .unwrap_or("create");
            if !matches!(action, "create" | "skip" | "rename") {
                return Err(invalid(format!(
                    "project_inputs[{index}].action \"{action}\" is not create, skip, or rename"
                )));
            }
            if let Some(workspaces) = input.get("workspaces") {
                let Some(list) = workspaces.as_array() else {
                    return Err(invalid(format!(
                        "project_inputs[{index}].workspaces must be an array"
                    )));
                };
                for (w_index, workspace) in list.iter().enumerate() {
                    if workspace
                        .get("name")
                        .and_then(Value::as_str)
                        .is_none_or(|text| text.trim().is_empty())
                    {
                        return Err(invalid(format!(
                            "project_inputs[{index}].workspaces[{w_index}].name is required"
                        )));
                    }
                }
            }
        }
        // Goal elements pre-validate the same way (Phase 18 Z2
        // pin 4): slug/title nonempty, action in create|skip|
        // rename, level/status in their enums when present
        // (absent/null defaults to task/planned at insert).
        for (index, input) in goal_inputs.iter().enumerate() {
            if input
                .get("slug")
                .and_then(Value::as_str)
                .is_none_or(|text| text.trim().is_empty())
            {
                return Err(invalid(format!("goal_inputs[{index}].slug is required")));
            }
            if input
                .get("title")
                .and_then(Value::as_str)
                .is_none_or(|text| text.trim().is_empty())
            {
                return Err(invalid(format!("goal_inputs[{index}].title is required")));
            }
            let action = input
                .get("action")
                .or_else(|| input.get("collision_strategy"))
                .and_then(Value::as_str)
                .unwrap_or("create");
            if !matches!(action, "create" | "skip" | "rename") {
                return Err(invalid(format!(
                    "goal_inputs[{index}].action \"{action}\" is not create, skip, or rename"
                )));
            }
            if let Some(level) = input.get("level").filter(|v| !v.is_null()) {
                let Some(level_raw) = level.as_str() else {
                    return Err(invalid(format!(
                        "goal_inputs[{index}].level must be a string"
                    )));
                };
                if GoalLevel::from_str(level_raw).is_err() {
                    return Err(invalid(format!(
                        "goal_inputs[{index}].level \"{level_raw}\" is not a known goal level"
                    )));
                }
            }
            if let Some(status) = input.get("status").filter(|v| !v.is_null()) {
                let Some(status_raw) = status.as_str() else {
                    return Err(invalid(format!(
                        "goal_inputs[{index}].status must be a string"
                    )));
                };
                if GoalStatus::from_str(status_raw).is_err() {
                    return Err(invalid(format!(
                        "goal_inputs[{index}].status \"{status_raw}\" is not a known goal status"
                    )));
                }
            }
            for key in ["project_manifest_slugs", "project_slugs"] {
                if let Some(list) = input.get(key).filter(|v| !v.is_null()) {
                    let Some(items) = list.as_array() else {
                        return Err(invalid(format!(
                            "goal_inputs[{index}].{key} must be an array"
                        )));
                    };
                    for item in items {
                        if !item.is_string() {
                            return Err(invalid(format!(
                                "goal_inputs[{index}].{key} entries must be strings"
                            )));
                        }
                    }
                }
            }
        }

        // Issue elements pre-validate the same way (Phase 19
        // A2 pin 4): slug/title nonempty, action in
        // create|skip|rename. Every other shape is
        // warn-and-continue in-tx (the route already warned).
        for (index, input) in issue_inputs.iter().enumerate() {
            if input
                .get("slug")
                .and_then(Value::as_str)
                .is_none_or(|text| text.trim().is_empty())
            {
                return Err(invalid(format!("issue_inputs[{index}].slug is required")));
            }
            if input
                .get("title")
                .and_then(Value::as_str)
                .is_none_or(|text| text.trim().is_empty())
            {
                return Err(invalid(format!("issue_inputs[{index}].title is required")));
            }
            let action = input
                .get("action")
                .or_else(|| input.get("collision_strategy"))
                .and_then(Value::as_str)
                .unwrap_or("create");
            if !matches!(action, "create" | "skip" | "rename") {
                return Err(invalid(format!(
                    "issue_inputs[{index}].action \"{action}\" is not create, skip, or rename"
                )));
            }
        }

        let mut tx = self.pool.begin().await?;
        let company = sqlx::query("SELECT id FROM companies WHERE id = ?")
            .bind(company_id.to_string())
            .fetch_optional(&mut *tx)
            .await?
            .ok_or_else(|| StoreError::NotFound(format!("company {company_id}")))?;
        let _ = company;

        // Live slug -> (id, name) map: existing roster + batch creates.
        let existing = sqlx::query("SELECT id, name FROM agents WHERE company_id = ?")
            .bind(company_id.to_string())
            .fetch_all(&mut *tx)
            .await?;
        let mut by_slug: std::collections::HashMap<String, (String, String)> =
            std::collections::HashMap::new();
        for row in &existing {
            let id = text(row, "id")?;
            let name = text(row, "name")?;
            let slug = {
                let candidate = slugify(&name);
                if candidate.is_empty() {
                    id.clone()
                } else {
                    candidate
                }
            };
            by_slug.entry(slug).or_insert((id, name));
        }
        let secret_rows = sqlx::query(
            "SELECT name FROM company_secrets WHERE company_id = ? AND scope = 'company'",
        )
        .bind(company_id.to_string())
        .fetch_all(&mut *tx)
        .await?;
        let mut taken_secret_names: std::collections::HashSet<String> = secret_rows
            .iter()
            .filter_map(|row| row.try_get::<String, _>("name").ok())
            .collect();

        let stamp = fmt_time(now());
        let mut results: Vec<Value> = Vec::with_capacity(inputs.len());
        let mut created: Vec<(String, usize)> = Vec::new();
        for (index, input) in inputs.iter().enumerate() {
            let (slug, role) = &parsed[index];
            let planned_name = input
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let strategy = input
                .get("collision_strategy")
                .and_then(Value::as_str)
                .unwrap_or("rename");
            if let Some((existing_id, existing_name)) = by_slug.get(slug)
                && strategy == "skip"
            {
                results.push(serde_json::json!({
                    "slug": slug, "id": existing_id, "name": existing_name, "action": "skipped",
                }));
                continue;
            }
            // rename: deterministic display-name dedupe below.
            let mut final_name = planned_name.to_owned();
            if by_slug.contains_key(slug) {
                let mut suffix = 2u64;
                loop {
                    let candidate = format!("{planned_name} ({suffix})");
                    let candidate_slug = slugify(&candidate);
                    if !by_slug.contains_key(&candidate_slug) {
                        final_name = candidate;
                        break;
                    }
                    suffix += 1;
                }
            }

            // Env bindings: plain values land as plain bindings;
            // secret slots get a fresh secret row in this tx.
            let mut adapter_config = input
                .get("adapter_config")
                .cloned()
                .filter(Value::is_object)
                .unwrap_or_else(|| serde_json::json!({}));
            let mut env_out = adapter_config
                .get("env")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            let created_by = input.get("created_by_user_id").and_then(Value::as_str);
            // Agent id is minted before bindings so secret_ref
            // binding rows can target it in this same tx.
            let agent_id = new_id().to_string();
            if let Some(bindings) = input.get("env_bindings").and_then(Value::as_object) {
                for (key, binding) in bindings {
                    let kind = binding
                        .get("kind")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    match kind {
                        "plain" => {
                            let value = binding
                                .get("value")
                                .and_then(Value::as_str)
                                .unwrap_or_default();
                            env_out.insert(
                                key.clone(),
                                serde_json::json!({"type": "plain", "value": value}),
                            );
                        }
                        "secret" => {
                            let slot = binding
                                .get("secret_key")
                                .and_then(Value::as_str)
                                .ok_or_else(|| {
                                    invalid(format!(
                                        "inputs[{index}].env_bindings.{key} missing secret_key"
                                    ))
                                })?;
                            let ciphertext = secret_ciphertexts.get(slot).ok_or_else(|| {
                                invalid(format!("missing ciphertext for secret slot {slot}"))
                            })?;
                            let base = format!("Imported {key} for {slug}");
                            let mut secret_name = base.clone();
                            let mut suffix = 2u64;
                            while taken_secret_names.contains(&secret_name) {
                                secret_name = format!("{base} ({suffix})");
                                suffix += 1;
                            }
                            taken_secret_names.insert(secret_name.clone());
                            let secret_id = new_id().to_string();
                            sqlx::query(
                                "INSERT INTO company_secrets (id, company_id, name, scope, ciphertext, version, key, created_by_user_id, created_at, updated_at) VALUES (?, ?, ?, 'company', ?, 1, ?, ?, ?, ?)",
                            )
                            .bind(&secret_id)
                            .bind(company_id.to_string())
                            .bind(&secret_name)
                            .bind(ciphertext)
                            .bind(&secret_name)
                            .bind(created_by)
                            .bind(&stamp)
                            .bind(&stamp)
                            .execute(&mut *tx)
                            .await?;
                            env_out.insert(key.clone(), serde_json::json!({
                                "type": "secret_ref", "secretId": secret_id, "version": "latest",
                            }));
                            // Env-binding sync (Phase 11 S4.2, L-DB
                            // re-owned): the secret_ref also lands
                            // as a company_secret_bindings row for
                            // this agent, mirroring upstream
                            // syncEnvBindingsForTarget. Plain
                            // entries stay adapter_config-only.
                            sqlx::query(
                                "INSERT INTO company_secret_bindings (id, company_id, secret_id, target_type, \
                                 target_id, config_path, version_selector, required, label, projection_class, \
                                 projection_allowlist_key, created_at, updated_at) \
                                 VALUES (?, ?, ?, 'agent', ?, ?, 'latest', 1, NULL, 'unclassified', NULL, ?, ?)",
                            )
                            .bind(new_id().to_string())
                            .bind(company_id.to_string())
                            .bind(&secret_id)
                            .bind(&agent_id)
                            .bind(key)
                            .bind(&stamp)
                            .bind(&stamp)
                            .execute(&mut *tx)
                            .await?;
                        }
                        other => {
                            return Err(invalid(format!(
                                "inputs[{index}].env_bindings.{key} kind \"{other}\" is not plain or secret"
                            )));
                        }
                    }
                }
            }
            if !env_out.is_empty() {
                adapter_config["env"] = Value::Object(env_out);
            }

            let status = if input.get("pending_approval").and_then(Value::as_bool) == Some(true) {
                AgentStatus::PendingApproval.as_str()
            } else {
                AgentStatus::Idle.as_str()
            };
            let adapter_type = input
                .get("adapter_type")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let runtime_config = input
                .get("runtime_config")
                .cloned()
                .filter(Value::is_object)
                .unwrap_or_else(|| serde_json::json!({}));
            let permissions = input
                .get("permissions")
                .cloned()
                .filter(Value::is_object)
                .unwrap_or_else(|| serde_json::json!({}));
            let budget = input
                .get("budget_monthly_cents")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            sqlx::query(
                "INSERT INTO agents (id, company_id, name, role, title, status, adapter_type, adapter_config, runtime_config, permissions, budget_monthly_cents, capabilities, created_by_user_id, created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
            )
            .bind(&agent_id)
            .bind(company_id.to_string())
            .bind(&final_name)
            .bind(role.as_str())
            .bind(input.get("title").and_then(Value::as_str))
            .bind(status)
            .bind(adapter_type)
            .bind(adapter_config.to_string())
            .bind(runtime_config.to_string())
            .bind(permissions.to_string())
            .bind(budget)
            .bind(input.get("capabilities").and_then(Value::as_str))
            .bind(created_by)
            .bind(&stamp)
            .bind(&stamp)
            .execute(&mut *tx)
            .await?;
            by_slug
                .entry(slug.clone())
                .or_insert_with(|| (agent_id.clone(), final_name.clone()));
            created.push((agent_id.clone(), index));
            results.push(serde_json::json!({
                "slug": slug, "id": agent_id, "name": final_name, "action": "created",
            }));
        }

        // Projects section (Phase 12 S5): ids minted before any
        // workspace/policy row references them; every FK/env
        // revalidated in-tx (bad input aborts the whole apply).
        // `projects_by_manifest_slug` (Phase 18 Z2) records each
        // imported project's MANIFEST plan slug -> resolved id
        // (created new id, or skipped existing id) so the goals
        // section links renamed projects to their NEW rows.
        let mut project_results: Vec<Value> = Vec::with_capacity(project_inputs.len());
        let mut projects_by_manifest_slug: std::collections::HashMap<String, String> =
            std::collections::HashMap::new();
        // Imported workspace key -> id per project (Phase 19
        // A2 pin 4 step 1): only workspaces minted by this
        // apply's projects section resolve issue workspace
        // keys, keyed by the resolved project id.
        let mut imported_workspaces_by_project: std::collections::HashMap<
            String,
            std::collections::HashMap<String, String>,
        > = std::collections::HashMap::new();
        if !project_inputs.is_empty() {
            fn hydrate_workspace_keys(
                value: &mut Value,
                keys: &std::collections::HashMap<String, String>,
            ) {
                match value {
                    Value::String(text) => {
                        if let Some(id) = keys.get(text.as_str()) {
                            *text = id.clone();
                        }
                    }
                    Value::Array(items) => {
                        for item in items {
                            hydrate_workspace_keys(item, keys);
                        }
                    }
                    Value::Object(map) => {
                        for item in map.values_mut() {
                            hydrate_workspace_keys(item, keys);
                        }
                    }
                    _ => {}
                }
            }
            let existing_projects =
                sqlx::query("SELECT id, name FROM projects WHERE company_id = ?")
                    .bind(company_id.to_string())
                    .fetch_all(&mut *tx)
                    .await?;
            let mut projects_by_slug: std::collections::HashMap<String, (String, String)> =
                std::collections::HashMap::new();
            let mut projects_by_id: std::collections::HashMap<String, String> =
                std::collections::HashMap::new();
            for row in &existing_projects {
                let id = text(row, "id")?;
                let name = text(row, "name")?;
                let slug = {
                    let candidate = slugify(&name);
                    if candidate.is_empty() {
                        id.clone()
                    } else {
                        candidate
                    }
                };
                projects_by_id.insert(id.clone(), name.clone());
                projects_by_slug.entry(slug).or_insert((id, name));
            }
            for (index, input) in project_inputs.iter().enumerate() {
                let slug = input
                    .get("slug")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                let planned_name = input
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                let action = input
                    .get("action")
                    .or_else(|| input.get("collision_strategy"))
                    .and_then(Value::as_str)
                    .unwrap_or("create");
                if action == "skip" {
                    let resolved = match input.get("existing_project_id").and_then(Value::as_str) {
                        Some(want) => projects_by_id
                            .get(want)
                            .map(|name| (want.to_owned(), name.clone())),
                        None => projects_by_slug.get(&slug).cloned(),
                    };
                    let Some((existing_id, existing_name)) = resolved else {
                        return Err(invalid(format!(
                            "project_inputs[{index}] skip target for slug {slug} does not exist in this company"
                        )));
                    };
                    let manifest_slug = input
                        .get("manifest_slug")
                        .and_then(Value::as_str)
                        .unwrap_or(slug.as_str())
                        .to_owned();
                    projects_by_manifest_slug.insert(manifest_slug, existing_id.clone());
                    project_results.push(serde_json::json!({
                        "slug": slug, "id": existing_id, "name": existing_name, "action": "skipped",
                    }));
                    continue;
                }
                if projects_by_slug.contains_key(&slug) {
                    return Err(invalid(format!(
                        "project_inputs[{index}] slug {slug} collides with an existing project"
                    )));
                }
                // Lead: explicit id must exist in-company (abort);
                // slug resolves via imported-existing agent map,
                // unresolved maps to null + warning (S5 apply rule).
                let mut lead_warning: Option<String> = None;
                let lead_agent_id: Option<String> = match input
                    .get("lead_agent_id")
                    .and_then(Value::as_str)
                {
                    Some(want) => {
                        let agent =
                            sqlx::query("SELECT id FROM agents WHERE id = ? AND company_id = ?")
                                .bind(want)
                                .bind(company_id.to_string())
                                .fetch_optional(&mut *tx)
                                .await?;
                        if agent.is_none() {
                            return Err(invalid(format!(
                                "project_inputs[{index}].lead_agent_id {want} does not exist in this company"
                            )));
                        }
                        Some(want.to_owned())
                    }
                    None => match input.get("lead_agent_slug").and_then(Value::as_str) {
                        Some(want_slug) => match by_slug.get(want_slug) {
                            Some((id, _)) => Some(id.clone()),
                            None => {
                                lead_warning = Some(format!(
                                    "lead agent slug {want_slug} unresolved; project lead set to null"
                                ));
                                None
                            }
                        },
                        None => None,
                    },
                };
                // Plain env: verbatim KEY->string object; secret
                // env mints rows + bindings under project slots.
                let mut env_plain: serde_json::Map<String, Value> = serde_json::Map::new();
                if let Some(env) = input.get("env")
                    && !env.is_null()
                {
                    let Some(map) = env.as_object() else {
                        return Err(invalid(format!(
                            "project_inputs[{index}].env must be an object"
                        )));
                    };
                    for (key, value) in map {
                        let Some(text) = value.as_str() else {
                            return Err(invalid(format!(
                                "project_inputs[{index}].env.{key} must be a string"
                            )));
                        };
                        env_plain.insert(key.clone(), Value::String(text.to_owned()));
                    }
                }
                let project_id = new_id().to_string();
                let created_by = input.get("created_by_user_id").and_then(Value::as_str);
                if let Some(bindings) = input.get("env_bindings").and_then(Value::as_object) {
                    for (key, binding) in bindings {
                        let kind = binding
                            .get("kind")
                            .and_then(Value::as_str)
                            .unwrap_or_default();
                        match kind {
                            "plain" => {
                                let value = binding
                                    .get("value")
                                    .and_then(Value::as_str)
                                    .unwrap_or_default();
                                env_plain.insert(key.clone(), Value::String(value.to_owned()));
                            }
                            "secret" => {
                                let slot = binding
                                    .get("secret_key")
                                    .and_then(Value::as_str)
                                    .ok_or_else(|| {
                                        invalid(format!(
                                            "project_inputs[{index}].env_bindings.{key} missing secret_key"
                                        ))
                                    })?;
                                let ciphertext = secret_ciphertexts.get(slot).ok_or_else(|| {
                                    invalid(format!("missing ciphertext for secret slot {slot}"))
                                })?;
                                let base = format!("Imported {key} for project {slug}");
                                let mut secret_name = base.clone();
                                let mut suffix = 2u64;
                                while taken_secret_names.contains(&secret_name) {
                                    secret_name = format!("{base} ({suffix})");
                                    suffix += 1;
                                }
                                taken_secret_names.insert(secret_name.clone());
                                let secret_id = new_id().to_string();
                                sqlx::query(
                                    "INSERT INTO company_secrets (id, company_id, name, scope, ciphertext, version, key, created_by_user_id, created_at, updated_at) VALUES (?, ?, ?, 'company', ?, 1, ?, ?, ?, ?)",
                                )
                                .bind(&secret_id)
                                .bind(company_id.to_string())
                                .bind(&secret_name)
                                .bind(ciphertext)
                                .bind(&secret_name)
                                .bind(created_by)
                                .bind(&stamp)
                                .bind(&stamp)
                                .execute(&mut *tx)
                                .await?;
                                sqlx::query(
                                    "INSERT INTO company_secret_bindings (id, company_id, secret_id, target_type, \
                                     target_id, config_path, version_selector, required, label, projection_class, \
                                     projection_allowlist_key, created_at, updated_at) \
                                     VALUES (?, ?, ?, 'project', ?, ?, 'latest', 1, NULL, 'unclassified', NULL, ?, ?)",
                                )
                                .bind(new_id().to_string())
                                .bind(company_id.to_string())
                                .bind(&secret_id)
                                .bind(&project_id)
                                .bind(key)
                                .bind(&stamp)
                                .bind(&stamp)
                                .execute(&mut *tx)
                                .await?;
                            }
                            other => {
                                return Err(invalid(format!(
                                    "project_inputs[{index}].env_bindings.{key} kind \"{other}\" is not plain or secret"
                                )));
                            }
                        }
                    }
                }
                let env_text: Option<String> = if env_plain.is_empty() {
                    None
                } else {
                    Some(Value::Object(env_plain).to_string())
                };
                // Project row lands BEFORE its workspaces (FK);
                // the policy column fills in after hydration.
                let status = input
                    .get("status")
                    .and_then(Value::as_str)
                    .filter(|s| {
                        matches!(
                            *s,
                            "backlog" | "planned" | "in_progress" | "completed" | "cancelled"
                        )
                    })
                    .unwrap_or("backlog");
                let visibility = input
                    .get("visibility")
                    .and_then(Value::as_str)
                    .filter(|v| matches!(*v, "open" | "private"))
                    .unwrap_or("open");
                sqlx::query(
                    "INSERT INTO projects (id, company_id, goal_id, name, description, \
                     visibility, status, lead_agent_id, color, icon, env, \
                     execution_workspace_policy, created_at, updated_at) \
                     VALUES (?, ?, NULL, ?, ?, ?, ?, ?, ?, ?, ?, NULL, ?, ?)",
                )
                .bind(&project_id)
                .bind(company_id.to_string())
                .bind(&planned_name)
                .bind(input.get("description").and_then(Value::as_str))
                .bind(visibility)
                .bind(status)
                .bind(&lead_agent_id)
                .bind(input.get("color").and_then(Value::as_str))
                .bind(input.get("icon").and_then(Value::as_str))
                .bind(&env_text)
                .bind(&stamp)
                .bind(&stamp)
                .execute(&mut *tx)
                .await?;
                // Workspaces next so the policy can hydrate keys.
                let mut workspace_keys: std::collections::HashMap<String, String> =
                    std::collections::HashMap::new();
                if let Some(list) = input.get("workspaces").and_then(Value::as_array) {
                    for workspace in list {
                        let workspace_id = new_id().to_string();
                        if let Some(key) = workspace.get("key").and_then(Value::as_str) {
                            workspace_keys.insert(key.to_owned(), workspace_id.clone());
                        }
                        let metadata = match workspace.get("metadata") {
                            Some(Value::String(text)) => Some(text.clone()),
                            Some(other) => Some(other.to_string()),
                            None => None,
                        };
                        sqlx::query(
                            "INSERT INTO project_workspaces (id, company_id, project_id, name, \
                             source_type, cwd, repo_url, repo_ref, default_ref, visibility, \
                             setup_command, cleanup_command, metadata, is_primary, \
                             created_at, updated_at) \
                             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
                        )
                        .bind(&workspace_id)
                        .bind(company_id.to_string())
                        .bind(&project_id)
                        .bind(
                            workspace
                                .get("name")
                                .and_then(Value::as_str)
                                .unwrap_or_default(),
                        )
                        .bind(
                            workspace
                                .get("source_type")
                                .and_then(Value::as_str)
                                .unwrap_or("local_path"),
                        )
                        .bind(workspace.get("cwd").and_then(Value::as_str))
                        .bind(workspace.get("repo_url").and_then(Value::as_str))
                        .bind(workspace.get("repo_ref").and_then(Value::as_str))
                        .bind(workspace.get("default_ref").and_then(Value::as_str))
                        .bind(
                            workspace
                                .get("visibility")
                                .and_then(Value::as_str)
                                .unwrap_or("default"),
                        )
                        .bind(workspace.get("setup_command").and_then(Value::as_str))
                        .bind(workspace.get("cleanup_command").and_then(Value::as_str))
                        .bind(&metadata)
                        .bind(i64::from(
                            workspace.get("is_primary").and_then(Value::as_bool) == Some(true),
                        ))
                        .bind(&stamp)
                        .bind(&stamp)
                        .execute(&mut *tx)
                        .await?;
                    }
                }
                if !workspace_keys.is_empty() {
                    imported_workspaces_by_project
                        .insert(project_id.clone(), workspace_keys.clone());
                }
                let mut policy = input
                    .get("execution_workspace_policy")
                    .cloned()
                    .filter(|value| !value.is_null());
                if let Some(policy_value) = policy.as_mut() {
                    hydrate_workspace_keys(policy_value, &workspace_keys);
                }
                if let Some(policy_value) = &policy {
                    sqlx::query("UPDATE projects SET execution_workspace_policy = ? WHERE id = ?")
                        .bind(policy_value.to_string())
                        .bind(&project_id)
                        .execute(&mut *tx)
                        .await?;
                }
                projects_by_slug
                    .entry(slug.clone())
                    .or_insert_with(|| (project_id.clone(), planned_name.clone()));
                let manifest_slug = input
                    .get("manifest_slug")
                    .and_then(Value::as_str)
                    .unwrap_or(slug.as_str())
                    .to_owned();
                projects_by_manifest_slug.insert(manifest_slug, project_id.clone());
                let mut result = serde_json::json!({
                    "slug": slug, "id": project_id, "name": planned_name,
                    "action": "created", "leadAgentId": lead_agent_id,
                });
                if let Some(warning) = lead_warning {
                    result["leadWarning"] = Value::String(warning);
                }
                project_results.push(result);
            }
        }

        // Goals section (Phase 18 Z2 pin 4): agents/projects are
        // already in-tx, so goal rows, `project_goals` links, and
        // the parent pass below land in the SAME transaction — a
        // bad skip target aborts the WHOLE apply (`InvalidData`),
        // while unknown project/parent/owner refs stay silent
        // here (the route already warned warn-and-continue).
        let mut goal_results: Vec<Value> = Vec::with_capacity(goal_inputs.len());
        if !goal_inputs.is_empty() {
            let existing_goals = sqlx::query("SELECT id, title FROM goals WHERE company_id = ?")
                .bind(company_id.to_string())
                .fetch_all(&mut *tx)
                .await?;
            let mut goals_by_slug: std::collections::HashMap<String, (String, String)> =
                std::collections::HashMap::new();
            let mut goals_by_id: std::collections::HashMap<String, String> =
                std::collections::HashMap::new();
            for row in &existing_goals {
                let id = text(row, "id")?;
                let title = text(row, "title")?;
                let slug = {
                    let candidate = slugify(&title);
                    if candidate.is_empty() {
                        id.clone()
                    } else {
                        candidate
                    }
                };
                goals_by_id.insert(id.clone(), title.clone());
                goals_by_slug.entry(slug).or_insert((id, title));
            }
            // Pre-existing project fallback map (post-projects-
            // section state, so it also covers goals-only applies
            // where `project_inputs` was empty).
            let existing_projects_for_goals =
                sqlx::query("SELECT id, name FROM projects WHERE company_id = ?")
                    .bind(company_id.to_string())
                    .fetch_all(&mut *tx)
                    .await?;
            let mut projects_fallback_by_slug: std::collections::HashMap<String, (String, String)> =
                std::collections::HashMap::new();
            for row in &existing_projects_for_goals {
                let id = text(row, "id")?;
                let name = text(row, "name")?;
                let slug = {
                    let candidate = slugify(&name);
                    if candidate.is_empty() {
                        id.clone()
                    } else {
                        candidate
                    }
                };
                projects_fallback_by_slug.entry(slug).or_insert((id, name));
            }
            // Manifest plan slug -> goal id (created new id or
            // skipped existing id), for the parent pass.
            let mut goal_ids_by_manifest_slug: std::collections::HashMap<String, String> =
                std::collections::HashMap::new();
            let mut created_goals: Vec<(String, usize)> = Vec::new();
            for (index, input) in goal_inputs.iter().enumerate() {
                let slug = input
                    .get("slug")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                let planned_title = input
                    .get("title")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                let action = input
                    .get("action")
                    .or_else(|| input.get("collision_strategy"))
                    .and_then(Value::as_str)
                    .unwrap_or("create");
                let (goal_id, goal_title, result_action) = if action == "skip" {
                    let resolved = match input.get("existing_goal_id").and_then(Value::as_str) {
                        Some(want) => goals_by_id
                            .get(want)
                            .map(|title| (want.to_owned(), title.clone())),
                        None => goals_by_slug.get(&slug).cloned(),
                    };
                    let Some((existing_id, existing_title)) = resolved else {
                        return Err(invalid(format!(
                            "goal_inputs[{index}] skip target for slug {slug} does not exist in this company"
                        )));
                    };
                    // First duplicate wins (matches the route
                    // manifest join, which finds the first entry).
                    goal_ids_by_manifest_slug
                        .entry(slug.clone())
                        .or_insert(existing_id.clone());
                    (existing_id, existing_title, "skipped")
                } else {
                    let level = input.get("level").and_then(Value::as_str).unwrap_or("task");
                    let status = input
                        .get("status")
                        .and_then(Value::as_str)
                        .unwrap_or("planned");
                    let owner_agent_id: Option<String> =
                        match input.get("owner_agent_id").and_then(Value::as_str) {
                            Some(want) => {
                                if by_slug.values().any(|(id, _)| id == want) {
                                    Some(want.to_owned())
                                } else {
                                    None
                                }
                            }
                            None => input
                                .get("owner_agent_slug")
                                .and_then(Value::as_str)
                                .and_then(|want| by_slug.get(want))
                                .map(|(id, _)| id.clone()),
                        };
                    let goal_id = new_id().to_string();
                    sqlx::query(
                        "INSERT INTO goals (id, company_id, title, description, level, status, \
                         parent_id, owner_agent_id, created_at, updated_at) \
                         VALUES (?, ?, ?, ?, ?, ?, NULL, ?, ?, ?)",
                    )
                    .bind(&goal_id)
                    .bind(company_id.to_string())
                    .bind(&planned_title)
                    .bind(input.get("description").and_then(Value::as_str))
                    .bind(level)
                    .bind(status)
                    .bind(&owner_agent_id)
                    .bind(&stamp)
                    .bind(&stamp)
                    .execute(&mut *tx)
                    .await?;
                    goals_by_id.insert(goal_id.clone(), planned_title.clone());
                    goals_by_slug
                        .entry(slug.clone())
                        .or_insert_with(|| (goal_id.clone(), planned_title.clone()));
                    goal_ids_by_manifest_slug
                        .entry(slug.clone())
                        .or_insert(goal_id.clone());
                    created_goals.push((goal_id.clone(), index));
                    (goal_id, planned_title, "created")
                };
                // Project links (deduped, listed order): manifest
                // slug resolves FIRST (renamed projects link to
                // their NEW ids), then the slugify(name) fallback.
                let mut refs: Vec<String> = Vec::new();
                for key in ["project_manifest_slugs", "project_slugs"] {
                    if let Some(list) = input.get(key).and_then(Value::as_array) {
                        for item in list {
                            if let Some(reference) = item.as_str()
                                && !refs.iter().any(|seen| seen == reference)
                            {
                                refs.push(reference.to_owned());
                            }
                        }
                    }
                }
                if let Some(reference) = input.get("project_slug").and_then(Value::as_str)
                    && !refs.iter().any(|seen| seen == reference)
                {
                    refs.push(reference.to_owned());
                }
                let mut first_link = true;
                let mut linked_project_ids: std::collections::HashSet<String> =
                    std::collections::HashSet::new();
                for reference in &refs {
                    let resolved =
                        projects_by_manifest_slug
                            .get(reference)
                            .cloned()
                            .or_else(|| {
                                projects_fallback_by_slug
                                    .get(reference)
                                    .map(|(id, _)| id.clone())
                            });
                    let Some(project_id) = resolved else {
                        continue;
                    };
                    if !linked_project_ids.insert(project_id.clone()) {
                        continue;
                    }
                    sqlx::query(
                        "INSERT INTO project_goals (project_id, goal_id, company_id, created_at, updated_at) \
                         VALUES (?, ?, ?, ?, ?) ON CONFLICT(project_id, goal_id) DO NOTHING",
                    )
                    .bind(&project_id)
                    .bind(&goal_id)
                    .bind(company_id.to_string())
                    .bind(&stamp)
                    .bind(&stamp)
                    .execute(&mut *tx)
                    .await?;
                    if first_link {
                        first_link = false;
                        sqlx::query(
                            "UPDATE projects SET goal_id = ?, updated_at = ? \
                             WHERE id = ? AND company_id = ? AND goal_id IS NULL",
                        )
                        .bind(&goal_id)
                        .bind(&stamp)
                        .bind(&project_id)
                        .bind(company_id.to_string())
                        .execute(&mut *tx)
                        .await?;
                    }
                }
                goal_results.push(serde_json::json!({
                    "slug": slug, "id": goal_id, "title": goal_title, "action": result_action,
                }));
            }
            // Parent pass (created goals only, mirror reportsTo):
            // manifest slug FIRST, then slugify(title); self-
            // parent and unknown parents stay NULL.
            //
            // Resolve every edge before writing any, then reject
            // a parent cycle (Phase 18 review MEDIUM) loudly: a
            // manifest cycle (A parent B, B parent A, any length)
            // aborts the whole import tx instead of persisting a
            // corrupt goal tree. Self-parent stays the pinned
            // warn-and-continue NULL case, never a cycle abort.
            // A new cycle can only run through created goals:
            // a pre-existing goal's stored parent chain cannot
            // name a just-minted goal id.
            let mut parent_edges: std::collections::HashMap<String, String> =
                std::collections::HashMap::new();
            for (goal_id, index) in &created_goals {
                let input = &goal_inputs[*index];
                let target: Option<String> = match input.get("parent_slug").and_then(Value::as_str)
                {
                    Some(want) => goal_ids_by_manifest_slug
                        .get(want)
                        .cloned()
                        .or_else(|| goals_by_slug.get(want).map(|(id, _)| id.clone())),
                    None => match input.get("parent_id").and_then(Value::as_str) {
                        Some(want) if goals_by_id.contains_key(want) => Some(want.to_owned()),
                        _ => None,
                    },
                };
                let Some(target) = target else { continue };
                if &target == goal_id {
                    continue;
                }
                parent_edges.insert(goal_id.clone(), target);
            }
            for (goal_id, index) in &created_goals {
                let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
                let mut cursor: Option<String> = Some((*goal_id).clone());
                while let Some(node) = cursor {
                    if !seen.insert(node.clone()) {
                        let slug = goal_inputs[*index]
                            .get("slug")
                            .and_then(Value::as_str)
                            .unwrap_or_default();
                        return Err(invalid(format!(
                            "goal import parent cycle detected involving goal slug {slug}"
                        )));
                    }
                    cursor = parent_edges.get(&node).cloned();
                }
            }
            for (goal_id, target) in &parent_edges {
                sqlx::query(
                    "UPDATE goals SET parent_id = ?, updated_at = ? WHERE id = ? AND company_id = ?",
                )
                .bind(target)
                .bind(&stamp)
                .bind(goal_id)
                .bind(company_id.to_string())
                .execute(&mut *tx)
                .await?;
            }
        }

        // Issues section (Phase 19 A2 pin 4): agents/projects/
        // goals are already in-tx. Per input, in listed order:
        // resolve project/workspace/assignee/goal, create via
        // `create_issue_in_tx` (identifier allocated by its
        // in-tx counter; manifest identifiers ignored), then
        // the post-create UPDATE and in-tx comments. Parent
        // and blocked-by edges land in second passes below
        // against this batch's slug map ONLY. Unresolved refs
        // stay NULL/skipped silently here (route warned);
        // the only in-tx abort is an unresolved skip target.
        let mut issue_results: Vec<Value> = Vec::with_capacity(issue_inputs.len());
        if !issue_inputs.is_empty() {
            let project_rows =
                sqlx::query("SELECT id, name, goal_id FROM projects WHERE company_id = ?")
                    .bind(company_id.to_string())
                    .fetch_all(&mut *tx)
                    .await?;
            let mut projects_by_slug_issues: std::collections::HashMap<String, String> =
                std::collections::HashMap::new();
            let mut goal_by_project: std::collections::HashMap<String, Option<String>> =
                std::collections::HashMap::new();
            for row in &project_rows {
                let id = text(row, "id")?;
                let name = text(row, "name")?;
                let slug = {
                    let candidate = slugify(&name);
                    if candidate.is_empty() {
                        id.clone()
                    } else {
                        candidate
                    }
                };
                projects_by_slug_issues
                    .entry(slug)
                    .or_insert_with(|| id.clone());
                goal_by_project.insert(id, opt_text(row, "goal_id")?);
            }
            let agent_rows = sqlx::query("SELECT id, status FROM agents WHERE company_id = ?")
                .bind(company_id.to_string())
                .fetch_all(&mut *tx)
                .await?;
            let mut agent_status_by_id: std::collections::HashMap<String, String> =
                std::collections::HashMap::new();
            for row in &agent_rows {
                agent_status_by_id.insert(text(row, "id")?, text(row, "status")?);
            }
            let earliest_goal: Option<String> = match sqlx::query(
                "SELECT id FROM goals WHERE company_id = ? ORDER BY created_at, id LIMIT 1",
            )
            .bind(company_id.to_string())
            .fetch_optional(&mut *tx)
            .await?
            {
                Some(row) => Some(text(&row, "id")?),
                None => None,
            };
            // Batch slug -> issue id (first duplicate wins,
            // mirroring the goals parent pass).
            let mut issue_ids_by_slug: std::collections::HashMap<String, String> =
                std::collections::HashMap::new();
            let mut created_issues: Vec<(String, Uuid, usize, Option<String>)> = Vec::new();
            for (index, input) in issue_inputs.iter().enumerate() {
                let slug = input
                    .get("slug")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                let title = input
                    .get("title")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                let action = input
                    .get("action")
                    .or_else(|| input.get("collision_strategy"))
                    .and_then(Value::as_str)
                    .unwrap_or("create");
                let created_by: Option<String> = input
                    .get("created_by_user_id")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                let (issue_uuid, result_action) = if action == "skip" {
                    let existing = match input.get("existing_issue_id").and_then(Value::as_str) {
                        Some(want) => {
                            sqlx::query("SELECT id FROM issues WHERE id = ? AND company_id = ?")
                                .bind(want)
                                .bind(company_id.to_string())
                                .fetch_optional(&mut *tx)
                                .await?
                        }
                        None => None,
                    };
                    let Some(row) = existing else {
                        return Err(invalid(format!(
                            "issue_inputs[{index}] skip target for slug {slug} does not exist in this company"
                        )));
                    };
                    let existing_id = text(&row, "id")?;
                    let existing_uuid = Uuid::parse_str(&existing_id).map_err(|_| {
                        invalid(format!(
                            "issue_inputs[{index}] skip target {existing_id} is not a uuid"
                        ))
                    })?;
                    (existing_uuid, "skipped")
                } else {
                    // Step 1: project (manifest slug FIRST, then
                    // slugify(name) fallback); workspace only
                    // from this apply's imported workspaces.
                    let project_id: Option<Uuid> = input
                        .get("project_manifest_slug")
                        .and_then(Value::as_str)
                        .and_then(|want| {
                            projects_by_manifest_slug
                                .get(want)
                                .cloned()
                                .or_else(|| projects_by_slug_issues.get(want).cloned())
                        })
                        .and_then(|id| Uuid::parse_str(&id).ok());
                    let workspace_id: Option<String> = match (
                        project_id,
                        input.get("project_workspace_key").and_then(Value::as_str),
                    ) {
                        (Some(pid), Some(key)) => imported_workspaces_by_project
                            .get(&pid.to_string())
                            .and_then(|keys| keys.get(key).cloned()),
                        _ => None,
                    };
                    // Step 2: assignee (pending_approval /
                    // terminated agents stay unassigned).
                    let assignee_agent_id: Option<Uuid> = input
                        .get("assignee_agent_slug")
                        .and_then(Value::as_str)
                        .and_then(|want| by_slug.get(want))
                        .and_then(|(id, _)| Uuid::parse_str(id).ok())
                        .filter(|id| {
                            !matches!(
                                agent_status_by_id.get(&id.to_string()).map(String::as_str),
                                Some("pending_approval") | Some("terminated")
                            )
                        });
                    // Step 3: goal derive (project goal NULL
                    // wins; projectless takes the earliest goal).
                    let goal_id: Option<Uuid> = match project_id {
                        Some(pid) => goal_by_project
                            .get(&pid.to_string())
                            .cloned()
                            .flatten()
                            .and_then(|id| Uuid::parse_str(&id).ok()),
                        None => earliest_goal
                            .as_deref()
                            .and_then(|id| Uuid::parse_str(id).ok()),
                    };
                    let priority = input
                        .get("priority")
                        .and_then(Value::as_str)
                        .and_then(|raw| IssuePriority::from_str(raw).ok())
                        .unwrap_or(IssuePriority::Medium);
                    // Step 4: create (no workspace/status/
                    // timestamps on `NewIssue` — step 5 lands
                    // them in the same tx).
                    let pregen_id = new_id();
                    Self::create_issue_in_tx(
                        &mut tx,
                        company_id,
                        pregen_id,
                        &NewIssue {
                            project_id,
                            goal_id,
                            parent_id: None,
                            title: title.clone(),
                            description: input
                                .get("description")
                                .and_then(Value::as_str)
                                .map(str::to_owned),
                            priority,
                            assignee_agent_id,
                            assignee_user_id: None,
                            blocked_by_issue_ids: vec![],
                        },
                        created_by.as_deref(),
                        None,
                    )
                    .await?;
                    // Step 5: post-create UPDATE.
                    let status_raw = input.get("status").and_then(Value::as_str);
                    let valid_status = status_raw.filter(|s| {
                        matches!(
                            *s,
                            "backlog"
                                | "todo"
                                | "in_progress"
                                | "in_review"
                                | "done"
                                | "blocked"
                                | "cancelled"
                        )
                    });
                    let final_status = match valid_status {
                        Some("in_progress") if assignee_agent_id.is_none() => "todo",
                        Some(other) => other,
                        None => "backlog",
                    };
                    let completed_ts = ts_value(input, "completed_at", "completedAt")
                        .or_else(|| (final_status == "done").then(|| stamp.clone()));
                    let cancelled_ts = ts_value(input, "cancelled_at", "cancelledAt")
                        .or_else(|| (final_status == "cancelled").then(|| stamp.clone()));
                    sqlx::query(
                        "UPDATE issues SET status = ?, billing_code = COALESCE(?, billing_code), \
                         project_workspace_id = COALESCE(?, project_workspace_id), \
                         created_at = COALESCE(?, created_at), updated_at = COALESCE(?, updated_at), \
                         started_at = COALESCE(?, started_at), completed_at = COALESCE(?, completed_at), \
                         cancelled_at = COALESCE(?, cancelled_at) \
                         WHERE id = ? AND company_id = ?",
                    )
                    .bind(final_status)
                    .bind(input.get("billing_code").and_then(Value::as_str))
                    .bind(&workspace_id)
                    .bind(ts_value(input, "created_at", "createdAt"))
                    .bind(ts_value(input, "updated_at", "updatedAt"))
                    .bind(ts_value(input, "started_at", "startedAt"))
                    .bind(completed_ts)
                    .bind(cancelled_ts)
                    .bind(pregen_id.to_string())
                    .bind(company_id.to_string())
                    .execute(&mut *tx)
                    .await?;
                    (pregen_id, "created")
                };
                // Step 6: comments, in-tx INSERT (never the
                // pool-bound `create_comment_attributed`).
                if let Some(comments) = input.get("comments").and_then(Value::as_array) {
                    for comment in comments {
                        let Some(body) = comment.get("body").and_then(Value::as_str) else {
                            continue;
                        };
                        let author_agent_id: Option<String> = comment
                            .get("author_agent_slug")
                            .and_then(Value::as_str)
                            .and_then(|want| by_slug.get(want))
                            .map(|(id, _)| id.clone());
                        let (author_type, author_user_id): (&str, Option<String>) =
                            if author_agent_id.is_some() {
                                ("agent", None)
                            } else if matches!(
                                comment
                                    .get("author_type")
                                    .or_else(|| comment.get("authorType"))
                                    .and_then(Value::as_str),
                                Some("user")
                            ) {
                                // Contract pin 4 step 6 + upstream
                                // apply: a user comment is attributed
                                // to the importing user (`created_by`),
                                // never to a manifest-supplied id.
                                match &created_by {
                                    Some(uid) => ("user", Some(uid.clone())),
                                    None => ("system", None),
                                }
                            } else {
                                ("system", None)
                            };
                        let comment_created = comment
                            .get("created_at")
                            .or_else(|| comment.get("createdAt"))
                            .and_then(Value::as_str)
                            .and_then(|raw| OffsetDateTime::parse(raw, &Rfc3339).ok())
                            .map(fmt_time)
                            .unwrap_or_else(|| stamp.clone());
                        sqlx::query(
                            "INSERT INTO issue_comments (id, company_id, issue_id, author_agent_id, \
                             author_user_id, author_type, created_by_run_id, client_request_id, body, \
                             presentation, metadata, created_at, updated_at) \
                             VALUES (?, ?, ?, ?, ?, ?, NULL, NULL, ?, ?, ?, ?, ?)",
                        )
                        .bind(new_id().to_string())
                        .bind(company_id.to_string())
                        .bind(issue_uuid.to_string())
                        .bind(&author_agent_id)
                        .bind(&author_user_id)
                        .bind(author_type)
                        .bind(body)
                        .bind(json_text(comment.get("presentation")))
                        .bind(json_text(comment.get("metadata")))
                        .bind(&comment_created)
                        .bind(&comment_created)
                        .execute(&mut *tx)
                        .await?;
                    }
                }
                issue_ids_by_slug
                    .entry(slug.clone())
                    .or_insert_with(|| issue_uuid.to_string());
                created_issues.push((slug.clone(), issue_uuid, index, created_by.clone()));
                issue_results.push(serde_json::json!({
                    "slug": slug, "id": issue_uuid, "title": title, "action": result_action,
                }));
            }
            // Step 7: parent second pass (batch map only).
            // Edges are accepted in listed order; an edge that
            // would close a cycle through already-accepted
            // edges, a self-parent, or an unknown slug stays
            // NULL silently here (route already warned).
            let mut accepted_parents: std::collections::HashMap<String, String> =
                std::collections::HashMap::new();
            for (_slug, issue_uuid, index, _created_by) in &created_issues {
                let input = &issue_inputs[*index];
                let Some(parent_slug) = input.get("parent_slug").and_then(Value::as_str) else {
                    continue;
                };
                let Some(parent_id) = issue_ids_by_slug.get(parent_slug) else {
                    continue;
                };
                let issue_id = issue_uuid.to_string();
                if *parent_id == issue_id {
                    continue;
                }
                let mut cursor = parent_id.clone();
                let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
                let mut would_cycle = false;
                loop {
                    if cursor == issue_id {
                        would_cycle = true;
                        break;
                    }
                    if !seen.insert(cursor.clone()) {
                        break;
                    }
                    match accepted_parents.get(&cursor) {
                        Some(next) => cursor = next.clone(),
                        None => break,
                    }
                }
                if would_cycle {
                    continue;
                }
                accepted_parents.insert(issue_id, parent_id.clone());
            }
            for (child_id, parent_id) in &accepted_parents {
                sqlx::query("UPDATE issues SET parent_id = ? WHERE id = ? AND company_id = ?")
                    .bind(parent_id)
                    .bind(child_id)
                    .bind(company_id.to_string())
                    .execute(&mut *tx)
                    .await?;
            }
            // Step 8: blocked-by second pass (batch map only,
            // deduped; NEVER passed at create time — forward
            // refs would fail same-company validation). Edge
            // (blocker -> blocked) is `blocks` direction,
            // mirroring `create_issue_in_tx`. Self, missing,
            // duplicate, and cycle-closing edges skip silently.
            let mut blocks_forward: std::collections::HashMap<String, Vec<String>> =
                std::collections::HashMap::new();
            let mut seen_edges: std::collections::HashSet<(String, String)> =
                std::collections::HashSet::new();
            let mut accepted_edges: Vec<(String, String, Option<String>)> = Vec::new();
            for (_slug, issue_uuid, index, created_by) in &created_issues {
                let input = &issue_inputs[*index];
                let Some(list) = input.get("blocked_by_slugs").and_then(Value::as_array) else {
                    continue;
                };
                let blocked_id = issue_uuid.to_string();
                for item in list {
                    let Some(blocker_slug) = item.as_str() else {
                        continue;
                    };
                    let Some(blocker_id) = issue_ids_by_slug.get(blocker_slug) else {
                        continue;
                    };
                    if *blocker_id == blocked_id {
                        continue;
                    }
                    let pair = (blocker_id.clone(), blocked_id.clone());
                    if !seen_edges.insert(pair.clone()) {
                        continue;
                    }
                    // Cycle iff blocked reaches blocker through
                    // already-accepted forward edges.
                    let mut stack: Vec<String> = vec![blocked_id.clone()];
                    let mut seen: std::collections::HashSet<String> =
                        std::collections::HashSet::new();
                    let mut would_cycle = false;
                    while let Some(node) = stack.pop() {
                        if node == *blocker_id {
                            would_cycle = true;
                            break;
                        }
                        if !seen.insert(node.clone()) {
                            continue;
                        }
                        if let Some(next) = blocks_forward.get(&node) {
                            stack.extend(next.iter().cloned());
                        }
                    }
                    if would_cycle {
                        continue;
                    }
                    blocks_forward
                        .entry(blocker_id.clone())
                        .or_default()
                        .push(blocked_id.clone());
                    accepted_edges.push((
                        blocker_id.clone(),
                        blocked_id.clone(),
                        created_by.clone(),
                    ));
                }
            }
            for (blocker_id, blocked_id, edge_created_by) in &accepted_edges {
                sqlx::query(
                    "INSERT INTO issue_relations (id, company_id, issue_id, related_issue_id, \
                     type, created_by_agent_id, created_by_user_id, created_at, updated_at) \
                     VALUES (?, ?, ?, ?, 'blocks', NULL, ?, ?, ?)",
                )
                .bind(new_id().to_string())
                .bind(company_id.to_string())
                .bind(blocker_id)
                .bind(blocked_id)
                .bind(edge_created_by.as_deref())
                .bind(&stamp)
                .bind(&stamp)
                .execute(&mut *tx)
                .await?;
            }
        }

        // Second pass: reportsTo inside the same transaction. A bad
        // target id trips the FK and rolls the whole batch back.
        for (agent_id, index) in &created {
            let input = &inputs[*index];
            let target: Option<String> = match input.get("reports_to_slug").and_then(Value::as_str)
            {
                Some(want) => by_slug.get(want).map(|(id, _)| id.clone()),
                None => input
                    .get("reports_to_id")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
            };
            let Some(target) = target else { continue };
            if &target == agent_id {
                continue;
            }
            sqlx::query(
                "UPDATE agents SET reports_to = ?, updated_at = ? WHERE id = ? AND company_id = ?",
            )
            .bind(&target)
            .bind(&stamp)
            .bind(agent_id)
            .bind(company_id.to_string())
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        Ok(serde_json::json!({
            "agents": results, "projects": project_results, "goals": goal_results,
            "issues": issue_results,
        }))
    }

    pub async fn get_agent(&self, id: Uuid) -> StoreResult<Agent> {
        let row = sqlx::query("SELECT id,company_id,name,role,title,icon,status,lifecycle_state,reports_to,capabilities,adapter_type,adapter_config,runtime_config,default_environment_id,budget_monthly_cents,spend_month_utc,spent_sub_cents,pause_reason,paused_at,error_reason,permissions,last_heartbeat_at,metadata,created_by_user_id,created_at,updated_at FROM agents WHERE id = ?")
            .bind(id.to_string())
            .fetch_optional(&self.pool)
            .await?
            .ok_or_else(|| StoreError::NotFound(format!("agent {id}")))?;
        agent_from(&row)
    }

    pub async fn list_agents(&self, company_id: Uuid) -> StoreResult<Vec<Agent>> {
        let rows = sqlx::query("SELECT id,company_id,name,role,title,icon,status,lifecycle_state,reports_to,capabilities,adapter_type,adapter_config,runtime_config,default_environment_id,budget_monthly_cents,spend_month_utc,spent_sub_cents,pause_reason,paused_at,error_reason,permissions,last_heartbeat_at,metadata,created_by_user_id,created_at,updated_at FROM agents WHERE company_id = ? ORDER BY created_at, id")
            .bind(company_id.to_string())
            .fetch_all(&self.pool)
            .await?;
        rows.iter().map(agent_from).collect()
    }

    pub async fn set_agent_status(&self, agent_id: Uuid, status: AgentStatus) -> StoreResult<()> {
        sqlx::query("UPDATE agents SET status = ?, updated_at = ? WHERE id = ?")
            .bind(status.as_str())
            .bind(fmt_time(now()))
            .bind(agent_id.to_string())
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub async fn add_agent_spend(&self, agent_id: Uuid, sub_cents: i64) -> StoreResult<()> {
        sqlx::query(
            "UPDATE agents SET spent_sub_cents = spent_sub_cents + ?, updated_at = ? WHERE id = ?",
        )
        .bind(sub_cents)
        .bind(fmt_time(now()))
        .bind(agent_id.to_string())
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    // -- goals & projects --------------------------------------------------

    pub async fn create_goal(
        &self,
        company_id: Uuid,
        title: &str,
        level: GoalLevel,
        parent_id: Option<Uuid>,
        owner_agent_id: Option<Uuid>,
    ) -> StoreResult<Goal> {
        self.validate_same_company_ref("goals", "parent goal", parent_id, company_id)
            .await?;
        self.validate_same_company_ref("agents", "agent", owner_agent_id, company_id)
            .await?;
        let id = new_id();
        let stamp = fmt_time(now());
        sqlx::query(
            "INSERT INTO goals (id, company_id, title, level, parent_id, owner_agent_id, created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(id.to_string())
        .bind(company_id.to_string())
        .bind(title)
        .bind(level.as_str())
        .bind(parent_id.map(|u| u.to_string()))
        .bind(owner_agent_id.map(|u| u.to_string()))
        .bind(&stamp)
        .bind(&stamp)
        .execute(&self.pool)
        .await
        .map_err(|e| {
            constraint_conflict(
                e,
                "referenced parent goal or agent belongs to another company or does not exist"
                    .to_owned(),
            )
        })?;
        self.get_goal(id).await
    }

    pub async fn list_goals(&self, company_id: Uuid) -> StoreResult<Vec<Goal>> {
        let rows = sqlx::query("SELECT id,company_id,title,description,level,status,parent_id,owner_agent_id,created_at,updated_at FROM goals WHERE company_id = ? ORDER BY created_at, id")
            .bind(company_id.to_string())
            .fetch_all(&self.pool)
            .await?;
        rows.iter().map(goal_from).collect()
    }

    pub async fn get_goal(&self, id: Uuid) -> StoreResult<Goal> {
        let row = sqlx::query("SELECT id,company_id,title,description,level,status,parent_id,owner_agent_id,created_at,updated_at FROM goals WHERE id = ?")
            .bind(id.to_string())
            .fetch_optional(&self.pool)
            .await?
            .ok_or_else(|| StoreError::NotFound(format!("goal {id}")))?;
        goal_from(&row)
    }

    pub async fn create_project(
        &self,
        company_id: Uuid,
        goal_id: Option<Uuid>,
        name: &str,
        lead_agent_id: Option<Uuid>,
    ) -> StoreResult<Project> {
        self.validate_same_company_ref("goals", "goal", goal_id, company_id)
            .await?;
        self.validate_same_company_ref("agents", "agent", lead_agent_id, company_id)
            .await?;
        let id = new_id();
        let stamp = fmt_time(now());
        sqlx::query(
            "INSERT INTO projects (id, company_id, goal_id, name, lead_agent_id, created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(id.to_string())
        .bind(company_id.to_string())
        .bind(goal_id.map(|u| u.to_string()))
        .bind(name)
        .bind(lead_agent_id.map(|u| u.to_string()))
        .bind(&stamp)
        .bind(&stamp)
        .execute(&self.pool)
        .await
        .map_err(|e| {
            constraint_conflict(
                e,
                "referenced goal or agent belongs to another company or does not exist".to_owned(),
            )
        })?;
        self.get_project(id).await
    }

    pub async fn get_project(&self, id: Uuid) -> StoreResult<Project> {
        let row = sqlx::query("SELECT id,company_id,goal_id,name,description,visibility,status,lead_agent_id,target_date,color,icon,env,archived_at,created_at,updated_at,execution_workspace_policy FROM projects WHERE id = ?")
            .bind(id.to_string())
            .fetch_optional(&self.pool)
            .await?
            .ok_or_else(|| StoreError::NotFound(format!("project {id}")))?;
        project_from(&row)
    }

    pub async fn list_projects(&self, company_id: Uuid) -> StoreResult<Vec<Project>> {
        let rows =
            sqlx::query("SELECT id,company_id,goal_id,name,description,visibility,status,lead_agent_id,target_date,color,icon,env,archived_at,created_at,updated_at,execution_workspace_policy FROM projects WHERE company_id = ? ORDER BY created_at, id")
                .bind(company_id.to_string())
                .fetch_all(&self.pool)
                .await?;
        rows.iter().map(project_from).collect()
    }

    // -- issues ------------------------------------------------------------

    /// Shared in-transaction issue insert (Phase 14 U2, contract
    /// section 5.2 pin 1): validates every reference on `conn`
    /// (project/goal/parent/agent same-company, plus EACH deduped
    /// blocker same-company), refuses a self-block
    /// (`blocker == id`) and any blocked-by cycle reachable from a
    /// blocker — refusals write NO rows — then allocates the
    /// per-company number in-tx, inserts the issue row, and inserts
    /// one `blocks` relation row `(blocker -> id)` per deduped
    /// blocker with `created_by_agent_id` NULL and
    /// `created_by_user_id = created_by_user_id` (the decider on
    /// the decision-effect path, `None` on the plain create path).
    /// `source_trust` (Phase 18 Z1, migration 0044) lands in
    /// the SAME INSERT when `Some` (stamp + issue are atomic);
    /// `None` stores NULL — the plain `create_issue` path, the
    /// decision-effect executor, and internal creators stay
    /// unstamped (upstream parity; the HTTP-create stamp goes
    /// through `create_issue_stamped` with a preallocated id).
    /// Returns the new issue id (the caller-supplied `id`).
    async fn create_issue_in_tx(
        conn: &mut sqlx::AnyConnection,
        company_id: Uuid,
        id: Uuid,
        new: &NewIssue,
        created_by_user_id: Option<&str>,
        source_trust: Option<&Value>,
    ) -> StoreResult<Uuid> {
        if new.assignee_agent_id.is_some() && new.assignee_user_id.is_some() {
            return Err(StoreError::Conflict(
                "issue can only have one assignee".to_owned(),
            ));
        }
        let prefix_row = sqlx::query("SELECT issue_prefix FROM companies WHERE id = ?")
            .bind(company_id.to_string())
            .fetch_optional(&mut *conn)
            .await?
            .ok_or_else(|| StoreError::NotFound(format!("company {company_id}")))?;
        let issue_prefix = text(&prefix_row, "issue_prefix")?;
        Self::validate_same_company_ref_tx(conn, "projects", "project", new.project_id, company_id)
            .await?;
        Self::validate_same_company_ref_tx(conn, "goals", "goal", new.goal_id, company_id).await?;
        Self::validate_same_company_ref_tx(
            conn,
            "issues",
            "parent issue",
            new.parent_id,
            company_id,
        )
        .await?;
        Self::validate_same_company_ref_tx(
            conn,
            "agents",
            "agent",
            new.assignee_agent_id,
            company_id,
        )
        .await?;
        let mut blockers: Vec<Uuid> = Vec::new();
        for blocker in &new.blocked_by_issue_ids {
            if !blockers.contains(blocker) {
                blockers.push(*blocker);
            }
        }
        if blockers.contains(&id) {
            return Err(StoreError::Conflict(
                "an issue cannot block itself".to_owned(),
            ));
        }
        for blocker in &blockers {
            Self::validate_same_company_ref_tx(
                conn,
                "issues",
                "blocked-by issue",
                Some(*blocker),
                company_id,
            )
            .await?;
        }
        // Cycle walk mirroring upstream `syncBlockedByIssueIds`:
        // from each blocker, follow incoming `blocks` edges
        // transitively; reaching the new id would close a cycle.
        // Unreachable for a freshly allocated id (no edges point at
        // it yet); pinned for parity/reuse.
        let mut visited: std::collections::BTreeSet<Uuid> = std::collections::BTreeSet::new();
        let mut stack: Vec<Uuid> = blockers.clone();
        while let Some(current) = stack.pop() {
            if current == id {
                return Err(StoreError::Conflict(
                    "blocked-by relations would create a cycle".to_owned(),
                ));
            }
            if !visited.insert(current) {
                continue;
            }
            let rows = sqlx::query(
                "SELECT issue_id FROM issue_relations \
                 WHERE company_id = ? AND related_issue_id = ? AND type = 'blocks'",
            )
            .bind(company_id.to_string())
            .bind(current.to_string())
            .fetch_all(&mut *conn)
            .await?;
            for row in &rows {
                stack.push(parse_uuid("issue_id", &text(row, "issue_id")?)?);
            }
        }
        let stamp = fmt_time(now());
        // Allocate the number in-tx (tx variant of
        // `allocate_issue_number`); the identifier unique is the
        // arbiter under contention.
        let number_row = sqlx::query(
            "UPDATE companies SET issue_counter = CASE \
               WHEN issue_counter >= (SELECT COALESCE(MAX(issue_number), 0) FROM issues WHERE company_id = companies.id) \
               THEN issue_counter + 1 \
               ELSE (SELECT COALESCE(MAX(issue_number), 0) + 1 FROM issues WHERE company_id = companies.id) \
             END, updated_at = ? WHERE id = ? RETURNING issue_counter",
        )
        .bind(&stamp)
        .bind(company_id.to_string())
        .fetch_optional(&mut *conn)
        .await?
        .ok_or_else(|| StoreError::NotFound(format!("company {company_id}")))?;
        let number = int(&number_row, "issue_counter")?;
        let identifier = format_issue_identifier(&issue_prefix, number)
            .map_err(|e| StoreError::InvalidData("issue_prefix".to_owned(), e.to_string()))?;
        sqlx::query(
            "INSERT INTO issues (id, company_id, project_id, goal_id, parent_id, title, description, \
             priority, assignee_agent_id, assignee_user_id, issue_number, identifier, source_trust, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(id.to_string())
        .bind(company_id.to_string())
        .bind(new.project_id.map(|u| u.to_string()))
        .bind(new.goal_id.map(|u| u.to_string()))
        .bind(new.parent_id.map(|u| u.to_string()))
        .bind(&new.title)
        .bind(new.description.clone())
        .bind(new.priority.as_str())
        .bind(new.assignee_agent_id.map(|u| u.to_string()))
        .bind(new.assignee_user_id.clone())
        .bind(number)
        .bind(&identifier)
        .bind(source_trust.map(p10_encode).transpose()?)
        .bind(&stamp)
        .bind(&stamp)
        .execute(&mut *conn)
        .await
        .map_err(|e| match e {
            sqlx::Error::Database(ref d) if d.is_unique_violation() => {
                StoreError::Conflict("issue identifier allocation contention".to_owned())
            }
            sqlx::Error::Database(ref d)
                if d.is_foreign_key_violation() || d.is_check_violation() =>
            {
                StoreError::Conflict(
                    "referenced project, goal, parent issue or agent belongs to another company or does not exist"
                        .to_owned(),
                )
            }
            other => StoreError::Database(other),
        })?;
        for blocker in &blockers {
            sqlx::query(
                "INSERT INTO issue_relations (id, company_id, issue_id, related_issue_id, \
                 type, created_by_agent_id, created_by_user_id, created_at, updated_at) \
                 VALUES (?, ?, ?, ?, 'blocks', NULL, ?, ?, ?)",
            )
            .bind(new_id().to_string())
            .bind(company_id.to_string())
            .bind(blocker.to_string())
            .bind(id.to_string())
            .bind(created_by_user_id)
            .bind(&stamp)
            .bind(&stamp)
            .execute(&mut *conn)
            .await?;
        }
        Ok(id)
    }

    /// Create an issue (plus `blocks` relation rows for
    /// `NewIssue::blocked_by_issue_ids`, deduped) in one
    /// transaction via `create_issue_in_tx`. Both-assignees is a
    /// `Conflict`; missing/cross-company references (project,
    /// goal, parent, agent, or any blocker) are `Conflict`;
    /// missing company is `NotFound`. Relation rows created here
    /// carry `created_by_user_id` NULL (no creator parameter on
    /// this path); the decision-effect path stamps the decider.
    pub async fn create_issue(&self, company_id: Uuid, new: NewIssue) -> StoreResult<Issue> {
        if new.assignee_agent_id.is_some() && new.assignee_user_id.is_some() {
            return Err(StoreError::Conflict(
                "issue can only have one assignee".to_owned(),
            ));
        }
        let id = new_id();
        let mut tx = self.pool.begin().await?;
        let conn = &mut *tx;
        Self::create_issue_in_tx(conn, company_id, id, &new, None, None).await?;
        tx.commit().await?;
        self.get_issue(id).await
    }

    /// Create an issue under a CALLER-PREALLOCATED `id` with a
    /// server-derived `source_trust` stamp in the same INSERT
    /// (Phase 18 Z1): the route mints `id` first so the trust
    /// resolver can read the (not-yet-inserted) issue's context
    /// before the row exists, then this op stores stamp + row
    /// atomically. Signature:
    /// `create_issue_stamped(company_id, id, source_trust:
    /// Option<&Value>, new: &NewIssue) -> StoreResult<Issue>`.
    /// `source_trust: None` stores NULL (board creators).
    /// Both-assignees is a `Conflict`; missing/cross-company
    /// references are `Conflict`; missing company is
    /// `NotFound` — identical to `create_issue` (which is this
    /// op with a store-minted id and a NULL stamp).
    pub async fn create_issue_stamped(
        &self,
        company_id: Uuid,
        id: Uuid,
        source_trust: Option<&Value>,
        new: &NewIssue,
    ) -> StoreResult<Issue> {
        if new.assignee_agent_id.is_some() && new.assignee_user_id.is_some() {
            return Err(StoreError::Conflict(
                "issue can only have one assignee".to_owned(),
            ));
        }
        let mut tx = self.pool.begin().await?;
        let conn = &mut *tx;
        Self::create_issue_in_tx(conn, company_id, id, new, None, source_trust).await?;
        tx.commit().await?;
        self.get_issue(id).await
    }

    pub async fn get_issue(&self, id: Uuid) -> StoreResult<Issue> {
        let row = sqlx::query("SELECT id,company_id,project_id,goal_id,parent_id,visibility,scope,title,description,status,work_mode,priority,assignee_agent_id,assignee_user_id,checkout_run_id,execution_run_id,execution_locked_at,claim_epoch,claim_token_hash,claim_holder_agent_id,claim_holder_user_id,claim_leased_at,claim_lease_expires_at,claim_attempt_count,issue_number,identifier,origin_kind,origin_id,origin_run_id,origin_issue_id,billing_code,origin_fingerprint,responsible_user_id,created_by_agent_id,created_by_user_id,project_workspace_id,started_at,completed_at,cancelled_at,hidden_at,created_at,updated_at,execution_workspace_id,execution_policy,source_trust,conversation_agent_id,conversation_user_id,conversation_state,conversation_session_generation,conversation_boundary_comment_id FROM issues WHERE id = ?")
            .bind(id.to_string())
            .fetch_optional(&self.pool)
            .await?
            .ok_or_else(|| StoreError::NotFound(format!("issue {id}")))?;
        issue_from(&row)
    }

    /// Resolve by UUID or human identifier (`PAP-12`).
    pub async fn get_issue_by_ref(&self, reference: &str) -> StoreResult<Issue> {
        if let Ok(uuid) = Uuid::parse_str(reference) {
            return self.get_issue(uuid).await;
        }
        let row = sqlx::query("SELECT id,company_id,project_id,goal_id,parent_id,visibility,scope,title,description,status,work_mode,priority,assignee_agent_id,assignee_user_id,checkout_run_id,execution_run_id,execution_locked_at,claim_epoch,claim_token_hash,claim_holder_agent_id,claim_holder_user_id,claim_leased_at,claim_lease_expires_at,claim_attempt_count,issue_number,identifier,origin_kind,origin_id,origin_run_id,origin_issue_id,billing_code,origin_fingerprint,responsible_user_id,created_by_agent_id,created_by_user_id,project_workspace_id,started_at,completed_at,cancelled_at,hidden_at,created_at,updated_at,execution_workspace_id,execution_policy,source_trust,conversation_agent_id,conversation_user_id,conversation_state,conversation_session_generation,conversation_boundary_comment_id FROM issues WHERE identifier = ?")
            .bind(reference)
            .fetch_optional(&self.pool)
            .await?
            .ok_or_else(|| StoreError::NotFound(format!("issue {reference}")))?;
        issue_from(&row)
    }

    pub async fn list_issues(
        &self,
        company_id: Uuid,
        status: Option<IssueStatus>,
        assignee_agent_id: Option<Uuid>,
    ) -> StoreResult<Vec<Issue>> {
        let rows = sqlx::query(
            "SELECT id,company_id,project_id,goal_id,parent_id,visibility,scope,title,description,status,work_mode,priority,assignee_agent_id,assignee_user_id,checkout_run_id,execution_run_id,execution_locked_at,claim_epoch,claim_token_hash,claim_holder_agent_id,claim_holder_user_id,claim_leased_at,claim_lease_expires_at,claim_attempt_count,issue_number,identifier,origin_kind,origin_id,origin_run_id,origin_issue_id,billing_code,origin_fingerprint,responsible_user_id,created_by_agent_id,created_by_user_id,project_workspace_id,started_at,completed_at,cancelled_at,hidden_at,created_at,updated_at,execution_workspace_id,execution_policy,source_trust,conversation_agent_id,conversation_user_id,conversation_state,conversation_session_generation,conversation_boundary_comment_id FROM issues WHERE company_id = ? \
             AND (CAST(? AS TEXT) IS NULL OR status = CAST(? AS TEXT)) \
             AND (CAST(? AS TEXT) IS NULL OR assignee_agent_id = CAST(? AS TEXT)) \
             ORDER BY created_at, id",
        )
        .bind(company_id.to_string())
        .bind(status.map(|s| s.as_str().to_owned()))
        .bind(status.map(|s| s.as_str().to_owned()))
        .bind(assignee_agent_id.map(|u| u.to_string()))
        .bind(assignee_agent_id.map(|u| u.to_string()))
        .fetch_all(&self.pool)
        .await?;
        rows.iter().map(issue_from).collect()
    }

    /// Atomic checkout: one conditional UPDATE claims the issue for `run_id`.
    /// The run must exist, belong to the same company+agent, and be in a
    /// live status — a fabricated run id can never lock an issue.
    /// Returns the checked-out issue, or Conflict when the predicate fails.
    pub async fn checkout_issue(
        &self,
        issue_id: Uuid,
        agent_id: Uuid,
        run_id: Uuid,
    ) -> StoreResult<Issue> {
        let issue = self.get_issue(issue_id).await?;
        if !issue.may_checkout_by(agent_id) {
            return Err(StoreError::Conflict(format!(
                "issue {issue_id} cannot be checked out by agent {agent_id} now"
            )));
        }
        let run = self.get_run(run_id).await?;
        if run.company_id != issue.company_id
            || run.agent_id != agent_id
            || run.issue_id != Some(issue_id)
            || !matches!(
                run.status,
                HeartbeatRunStatus::Queued
                    | HeartbeatRunStatus::Running
                    | HeartbeatRunStatus::ScheduledRetry
            )
        {
            return Err(StoreError::Conflict(format!(
                "run {run_id} is not a live run for agent {agent_id} and issue {issue_id} in company {}",
                issue.company_id
            )));
        }
        let stamp = fmt_time(now());
        let result = sqlx::query(
            "UPDATE issues SET checkout_run_id = ?, execution_run_id = ?, execution_locked_at = ?, \
             started_at = COALESCE(started_at, ?), updated_at = ? \
             WHERE id = ? AND assignee_agent_id = ? AND assignee_user_id IS NULL \
             AND checkout_run_id IS NULL AND execution_run_id IS NULL \
             AND status IN ('backlog', 'todo', 'blocked', 'in_progress')",
        )
        .bind(run_id.to_string())
        .bind(run_id.to_string())
        .bind(&stamp)
        .bind(&stamp)
        .bind(&stamp)
        .bind(issue_id.to_string())
        .bind(agent_id.to_string())
        .execute(&self.pool)
        .await?;
        if result.rows_affected() == 0 {
            return Err(StoreError::Conflict(format!(
                "issue {issue_id} was claimed concurrently"
            )));
        }
        self.get_issue(issue_id).await
    }

    pub async fn release_issue(&self, issue_id: Uuid, run_id: Uuid) -> StoreResult<()> {
        let result = sqlx::query(
            "UPDATE issues SET checkout_run_id = NULL, execution_run_id = NULL, \
             execution_locked_at = NULL, updated_at = ? \
             WHERE id = ? AND (checkout_run_id = ? OR execution_run_id = ?)",
        )
        .bind(fmt_time(now()))
        .bind(issue_id.to_string())
        .bind(run_id.to_string())
        .bind(run_id.to_string())
        .execute(&self.pool)
        .await?;
        if result.rows_affected() == 0 {
            return Err(StoreError::Conflict(format!(
                "issue {issue_id} not locked by this run {run_id}"
            )));
        }
        Ok(())
    }

    /// Board override: clear the checkout/execution locks regardless of
    /// holder. NotFound when the issue does not exist.
    pub async fn force_release_issue(&self, issue_id: Uuid) -> StoreResult<()> {
        self.get_issue(issue_id).await?;
        sqlx::query(
            "UPDATE issues SET checkout_run_id = NULL, execution_run_id = NULL, \
             execution_locked_at = NULL, updated_at = ? WHERE id = ?",
        )
        .bind(fmt_time(now()))
        .bind(issue_id.to_string())
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn set_issue_status(
        &self,
        issue_id: Uuid,
        status: IssueStatus,
        stamp_field: Option<OffsetDateTime>,
    ) -> StoreResult<Issue> {
        let stamp = fmt_time(now());
        let (completed, cancelled) = match status {
            IssueStatus::Done => (stamp_field.map(fmt_time), None),
            IssueStatus::Cancelled => (None, stamp_field.map(fmt_time)),
            _ => (None, None),
        };
        sqlx::query(
            "UPDATE issues SET status = ?, completed_at = ?, cancelled_at = ?, updated_at = ? WHERE id = ?",
        )
        .bind(status.as_str())
        .bind(completed)
        .bind(cancelled)
        .bind(&stamp)
        .bind(issue_id.to_string())
        .execute(&self.pool)
        .await?;
        self.get_issue(issue_id).await
    }

    // -- comments ----------------------------------------------------------

    /// Create a comment. Delegates to `create_comment_attributed`
    /// with `on_behalf_of_user_id = None` (Phase 18 Z1 pin 2 —
    /// signature and behavior preserved for every existing
    /// caller; the only new write is the store-derived
    /// `author_type` stamp inside the attributed INSERT).
    pub async fn create_comment(
        &self,
        company_id: Uuid,
        issue_id: Uuid,
        author_agent_id: Option<Uuid>,
        author_user_id: Option<&str>,
        created_by_run_id: Option<Uuid>,
        body: &str,
        client_request_id: Option<&str>,
        source_trust: Option<&Value>,
    ) -> StoreResult<uuid::Uuid> {
        self.create_comment_attributed(
            company_id,
            issue_id,
            author_agent_id,
            author_user_id,
            created_by_run_id,
            body,
            client_request_id,
            source_trust,
            None,
        )
        .await
    }

    /// Create a comment WITH attribution (Phase 18 Z1 pin 2).
    /// Signature: `create_comment_attributed(company_id,
    /// issue_id, author_agent_id: Option<Uuid>,
    /// author_user_id: Option<&str>, created_by_run_id:
    /// Option<Uuid>, body: &str, client_request_id:
    /// Option<&str>, source_trust: Option<&Value>,
    /// on_behalf_of_user_id: Option<&str>) -> StoreResult<Uuid>`.
    /// `author_type` is derived inside the INSERT (no caller
    /// passes it): `agent` when `author_agent_id` is set, else
    /// `user` when `author_user_id` is set, else `system`
    /// (upstream derivation). `on_behalf_of_user_id` is the
    /// responsible user for agent actors (route-resolved;
    /// plain TEXT, FK-less per Z18-2) and `None` otherwise.
    /// `conversation_session_generation` is always NULL this
    /// slice (no writer stamps it — conversation writers are
    /// deferred loud). Duplicate `(issue, author,
    /// client_request_id)` is a `Conflict`.
    #[allow(clippy::too_many_arguments)]
    pub async fn create_comment_attributed(
        &self,
        company_id: Uuid,
        issue_id: Uuid,
        author_agent_id: Option<Uuid>,
        author_user_id: Option<&str>,
        created_by_run_id: Option<Uuid>,
        body: &str,
        client_request_id: Option<&str>,
        source_trust: Option<&Value>,
        on_behalf_of_user_id: Option<&str>,
    ) -> StoreResult<uuid::Uuid> {
        let author_type = if author_agent_id.is_some() {
            "agent"
        } else if author_user_id.is_some() {
            "user"
        } else {
            "system"
        };
        let id = new_id();
        let stamp = fmt_time(now());
        sqlx::query(
            "INSERT INTO issue_comments (id, company_id, issue_id, author_agent_id, author_user_id, \
             author_type, created_by_run_id, client_request_id, body, source_trust, \
             on_behalf_of_user_id, conversation_session_generation, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, NULL, ?, ?)",
        )
        .bind(id.to_string())
        .bind(company_id.to_string())
        .bind(issue_id.to_string())
        .bind(author_agent_id.map(|u| u.to_string()))
        .bind(author_user_id)
        .bind(author_type)
        .bind(created_by_run_id.map(|u| u.to_string()))
        .bind(client_request_id)
        .bind(body)
        .bind(source_trust.map(p10_encode).transpose()?)
        .bind(on_behalf_of_user_id)
        .bind(&stamp)
        .bind(&stamp)
        .execute(&self.pool)
        .await
        .map_err(|e| match e {
            sqlx::Error::Database(ref d) if d.is_unique_violation() => StoreError::Conflict(
                "duplicate client_request_id for this issue/author".to_owned(),
            ),
            other => StoreError::Database(other),
        })?;
        Ok(id)
    }

    pub async fn list_comments(&self, issue_id: Uuid) -> StoreResult<Vec<Value>> {
        let rows = sqlx::query(
            "SELECT id, company_id, issue_id, author_agent_id, author_user_id, body, source_trust, \
                    author_type, created_by_run_id, conversation_session_generation, on_behalf_of_user_id, created_at \
             FROM issue_comments WHERE issue_id = ? AND deleted_at IS NULL ORDER BY created_at, id",
        )
        .bind(issue_id.to_string())
        .fetch_all(&self.pool)
        .await?;
        let mut out = Vec::with_capacity(rows.len());
        for row in &rows {
            // Read-half redaction (Phase 8 contract section 9, S7):
            // comments are stored verbatim (`create_comment` does
            // not redact), so the credential walker applies here.
            // Plain bodies pass through unchanged.
            out.push(paperclip_domain::redaction::redact_value(
                &serde_json::json!({
                    "id": text(row, "id")?,
                    "companyId": text(row, "company_id")?,
                    "issueId": text(row, "issue_id")?,
                    "authorAgentId": opt_text(row, "author_agent_id")?,
                    "authorUserId": opt_text(row, "author_user_id")?,
                    "body": text(row, "body")?,
                    "sourceTrust": opt_json_or_null(row, "source_trust")?,
                    "authorType": opt_text(row, "author_type")?,
                    "createdByRunId": opt_text(row, "created_by_run_id")?,
                    "conversationSessionGeneration": opt_int(
                        row,
                        "conversation_session_generation",
                    )?,
                    "onBehalfOfUserId": opt_text(row, "on_behalf_of_user_id")?,
                    "createdAt": text(row, "created_at")?,
                }),
            ));
        }
        Ok(out)
    }

    // -- heartbeat-context sub-reads (Phase 8 contract section 3.6,
    //    S1-E1; read-only, company-bound in SQL where a company is
    //    known) -------------------------------------------------------

    /// One live comment by id, or `None` (absent or deleted). The
    /// caller applies the issue-match guard (contract section 3.2).
    /// Defense in depth (Phase 8 review LOW): the SQL also requires
    /// the comment's company to equal its issue's company, so a
    /// corrupt cross-company comment row never surfaces at all.
    pub async fn get_issue_comment(&self, comment_id: Uuid) -> StoreResult<Option<Value>> {
        let row = sqlx::query(
            "SELECT id, company_id, issue_id, author_agent_id, author_user_id, body, source_trust, \
                    author_type, created_by_run_id, conversation_session_generation, on_behalf_of_user_id, created_at \
             FROM issue_comments WHERE id = ? AND deleted_at IS NULL \
             AND EXISTS (SELECT 1 FROM issues \
                         WHERE issues.id = issue_comments.issue_id \
                         AND issues.company_id = issue_comments.company_id)",
        )
        .bind(comment_id.to_string())
        .fetch_optional(&self.pool)
        .await?;
        match row {
            Some(row) => Ok(Some(paperclip_domain::redaction::redact_value(
                &serde_json::json!({
                    "id": text(&row, "id")?,
                    "companyId": text(&row, "company_id")?,
                    "issueId": text(&row, "issue_id")?,
                    "authorAgentId": opt_text(&row, "author_agent_id")?,
                    "authorUserId": opt_text(&row, "author_user_id")?,
                    "body": text(&row, "body")?,
                    "sourceTrust": opt_json_or_null(&row, "source_trust")?,
                    "authorType": opt_text(&row, "author_type")?,
                    "createdByRunId": opt_text(&row, "created_by_run_id")?,
                    "conversationSessionGeneration": opt_int(
                        &row,
                        "conversation_session_generation",
                    )?,
                    "onBehalfOfUserId": opt_text(&row, "on_behalf_of_user_id")?,
                    "createdAt": text(&row, "created_at")?,
                }),
            ))),
            None => Ok(None),
        }
    }

    /// `{totalComments, latestCommentId, latestCommentAt}` over live
    /// comments (`deleted_at IS NULL`); latest is newest
    /// `(created_at, id)`. Empty issue: 0 / null / null.
    pub async fn get_comment_cursor(&self, issue_id: Uuid) -> StoreResult<Value> {
        let issue = issue_id.to_string();
        let total_row = sqlx::query(
            "SELECT COUNT(*) AS total FROM issue_comments \
             WHERE issue_id = ? AND deleted_at IS NULL",
        )
        .bind(&issue)
        .fetch_one(&self.pool)
        .await?;
        let latest = sqlx::query(
            "SELECT id, created_at FROM issue_comments \
             WHERE issue_id = ? AND deleted_at IS NULL \
             ORDER BY created_at DESC, id DESC LIMIT 1",
        )
        .bind(&issue)
        .fetch_optional(&self.pool)
        .await?;
        Ok(serde_json::json!({
            "totalComments": int(&total_row, "total")?,
            "latestCommentId": match &latest {
                Some(row) => Value::String(text(row, "id")?),
                None => Value::Null,
            },
            "latestCommentAt": match &latest {
                Some(row) => Value::String(text(row, "created_at")?),
                None => Value::Null,
            },
        }))
    }

    /// Ancestor chain root-first (`{id, identifier, title, status,
    /// priority}` per node), excluding the issue itself. The CTE
    /// walks `parent_id` (depth-bounded at 50) and stops at a
    /// company change, so a cross-company parent is suppressed —
    /// never leaked (contract section 3.2 authz gates).
    pub async fn list_issue_ancestors(&self, issue_id: Uuid) -> StoreResult<Vec<Value>> {
        let issue = issue_id.to_string();
        let rows = sqlx::query(
            "WITH RECURSIVE anc AS ( \
                 SELECT i.id, i.company_id, i.parent_id, i.identifier, i.title, \
                        i.status, i.priority, 0 AS depth \
                 FROM issues i WHERE i.id = ? \
                 UNION ALL \
                 SELECT p.id, p.company_id, p.parent_id, p.identifier, p.title, \
                        p.status, p.priority, anc.depth + 1 \
                 FROM anc JOIN issues p ON p.id = anc.parent_id \
                 WHERE p.company_id = anc.company_id AND anc.depth < 50 \
             ) \
             SELECT id, identifier, title, status, priority FROM anc \
             WHERE depth > 0 AND id != ? ORDER BY depth DESC, id ASC",
        )
        .bind(&issue)
        .bind(&issue)
        .fetch_all(&self.pool)
        .await?;
        let mut out = Vec::with_capacity(rows.len());
        for row in &rows {
            out.push(serde_json::json!({
                "id": text(row, "id")?,
                "identifier": opt_text(row, "identifier")?,
                "title": text(row, "title")?,
                "status": text(row, "status")?,
                "priority": text(row, "priority")?,
            }));
        }
        Ok(out)
    }

    /// `{blockedBy, blocks}` relation summaries. `blocks` edges
    /// only: blockedBy names issues whose `blocks` edge points at
    /// this issue; blocks names issues this issue's edges point
    /// at. Relation company and related-issue company must both
    /// equal this issue's company in SQL — cross-company nodes are
    /// suppressed (no existence leak). A missing issue reads as
    /// two empty lists; the caller loads the issue first (404).
    pub async fn get_issue_relation_summaries(&self, issue_id: Uuid) -> StoreResult<Value> {
        let issue = issue_id.to_string();
        let summarize = |row: &sqlx::any::AnyRow| -> StoreResult<Value> {
            Ok(serde_json::json!({
                "id": text(row, "id")?,
                "identifier": opt_text(row, "identifier")?,
                "title": text(row, "title")?,
                "status": text(row, "status")?,
                "priority": text(row, "priority")?,
                "assigneeAgentId": opt_text(row, "assignee_agent_id")?,
                "assigneeUserId": opt_text(row, "assignee_user_id")?,
            }))
        };
        let blocked_rows = sqlx::query(
            "SELECT i.id, i.identifier, i.title, i.status, i.priority, \
                    i.assignee_agent_id, i.assignee_user_id \
             FROM issue_relations r JOIN issues i ON i.id = r.issue_id \
             WHERE r.type = 'blocks' AND r.related_issue_id = ? \
               AND r.company_id = (SELECT company_id FROM issues WHERE id = ?) \
               AND i.company_id = r.company_id \
             ORDER BY i.title ASC, i.id ASC",
        )
        .bind(&issue)
        .bind(&issue)
        .fetch_all(&self.pool)
        .await?;
        let blocking_rows = sqlx::query(
            "SELECT i.id, i.identifier, i.title, i.status, i.priority, \
                    i.assignee_agent_id, i.assignee_user_id \
             FROM issue_relations r JOIN issues i ON i.id = r.related_issue_id \
             WHERE r.type = 'blocks' AND r.issue_id = ? \
               AND r.company_id = (SELECT company_id FROM issues WHERE id = ?) \
               AND i.company_id = r.company_id \
             ORDER BY i.title ASC, i.id ASC",
        )
        .bind(&issue)
        .bind(&issue)
        .fetch_all(&self.pool)
        .await?;
        let mut blocked_by = Vec::with_capacity(blocked_rows.len());
        for row in &blocked_rows {
            blocked_by.push(summarize(row)?);
        }
        let mut blocks = Vec::with_capacity(blocking_rows.len());
        for row in &blocking_rows {
            blocks.push(summarize(row)?);
        }
        Ok(serde_json::json!({ "blockedBy": blocked_by, "blocks": blocks }))
    }

    /// Latest document for `(issue, key)`:
    /// `{key, title, body, latestRevisionId, latestRevisionNumber,
    /// updatedAt}` or `None`. Body is `documents.latest_body`.
    pub async fn get_issue_document_by_key(
        &self,
        issue_id: Uuid,
        key: &str,
    ) -> StoreResult<Option<Value>> {
        let row = sqlx::query(
            "SELECT idoc.key AS doc_key, d.title, d.latest_body, \
                    d.latest_revision_id, d.latest_revision_number, d.source_trust, d.updated_at \
             FROM issue_documents idoc \
             JOIN documents d ON d.id = idoc.document_id \
             WHERE idoc.issue_id = ? AND idoc.key = ?",
        )
        .bind(issue_id.to_string())
        .bind(key)
        .fetch_optional(&self.pool)
        .await?;
        match row {
            Some(row) => Ok(Some(serde_json::json!({
                "key": text(&row, "doc_key")?,
                "title": opt_text(&row, "title")?,
                "body": text(&row, "latest_body")?,
                "latestRevisionId": opt_text(&row, "latest_revision_id")?,
                "latestRevisionNumber": int(&row, "latest_revision_number")?,
                "sourceTrust": opt_json_or_null(&row, "source_trust")?,
                "updatedAt": text(&row, "updated_at")?,
            }))),
            None => Ok(None),
        }
    }

    /// Earliest goal in the company (`created_at ASC, id ASC`), or
    /// `None`. Pinned Rust definition (contract section 3.6): the
    /// upstream `getDefaultCompanyGoal` body was not opened, so
    /// this op's body is the definition; signature is normative.
    pub async fn get_default_company_goal(&self, company_id: Uuid) -> StoreResult<Option<Goal>> {
        let row = sqlx::query(
            "SELECT id,company_id,title,description,level,status,parent_id,owner_agent_id,created_at,updated_at FROM goals WHERE company_id = ? \
             ORDER BY created_at ASC, id ASC LIMIT 1",
        )
        .bind(company_id.to_string())
        .fetch_optional(&self.pool)
        .await?;
        match row {
            Some(row) => Ok(Some(goal_from(&row)?)),
            None => Ok(None),
        }
    }

    // -- approvals ---------------------------------------------------------

    pub async fn create_approval(
        &self,
        company_id: Uuid,
        approval_type: ApprovalType,
        requested_by_agent_id: Option<Uuid>,
        requested_by_user_id: Option<&str>,
        payload: &Value,
    ) -> StoreResult<Approval> {
        let id = new_id();
        let stamp = fmt_time(now());
        sqlx::query(
            "INSERT INTO approvals (id, company_id, type, requested_by_agent_id, requested_by_user_id, payload, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(id.to_string())
        .bind(company_id.to_string())
        .bind(approval_type.as_str())
        .bind(requested_by_agent_id.map(|u| u.to_string()))
        .bind(requested_by_user_id)
        .bind(payload.to_string())
        .bind(&stamp)
        .bind(&stamp)
        .execute(&self.pool)
        .await?;
        self.get_approval(id).await
    }

    pub async fn get_approval(&self, id: Uuid) -> StoreResult<Approval> {
        let row = sqlx::query("SELECT id,company_id,type,requested_by_agent_id,requested_by_user_id,status,payload,decision_note,decided_by_user_id,decided_at,created_at,updated_at FROM approvals WHERE id = ?")
            .bind(id.to_string())
            .fetch_optional(&self.pool)
            .await?
            .ok_or_else(|| StoreError::NotFound(format!("approval {id}")))?;
        Ok(Approval {
            id: parse_uuid("id", &text(&row, "id")?)?,
            company_id: parse_uuid("company_id", &text(&row, "company_id")?)?,
            approval_type: status("type", &text(&row, "type")?)?,
            status: status("status", &text(&row, "status")?)?,
            requested_by_agent_id: opt_uuid(&row, "requested_by_agent_id")?,
            decided_by_user_id: opt_text(&row, "decided_by_user_id")?,
            decided_at: opt_time(&row, "decided_at")?,
            payload: json_text(&row, "payload")?,
            created_at: parse_time("created_at", &text(&row, "created_at")?)?,
            updated_at: parse_time("updated_at", &text(&row, "updated_at")?)?,
        })
    }

    pub async fn list_approvals(
        &self,
        company_id: Uuid,
        status_filter: Option<ApprovalStatus>,
    ) -> StoreResult<Vec<Approval>> {
        let rows = sqlx::query(
            "SELECT id,company_id,type,requested_by_agent_id,requested_by_user_id,status,payload,decision_note,decided_by_user_id,decided_at,created_at,updated_at FROM approvals WHERE company_id = ? AND (CAST(? AS TEXT) IS NULL OR status = CAST(? AS TEXT)) ORDER BY created_at, id",
        )
        .bind(company_id.to_string())
        .bind(status_filter.map(|s| s.as_str().to_owned()))
        .bind(status_filter.map(|s| s.as_str().to_owned()))
        .fetch_all(&self.pool)
        .await?;
        let mut out = Vec::with_capacity(rows.len());
        for row in &rows {
            out.push(Approval {
                id: parse_uuid("id", &text(row, "id")?)?,
                company_id: parse_uuid("company_id", &text(row, "company_id")?)?,
                approval_type: status("type", &text(row, "type")?)?,
                status: status("status", &text(row, "status")?)?,
                requested_by_agent_id: opt_uuid(row, "requested_by_agent_id")?,
                decided_by_user_id: opt_text(row, "decided_by_user_id")?,
                decided_at: opt_time(row, "decided_at")?,
                payload: json_text(row, "payload")?,
                created_at: parse_time("created_at", &text(row, "created_at")?)?,
                updated_at: parse_time("updated_at", &text(row, "updated_at")?)?,
            });
        }
        Ok(out)
    }

    /// CAS decide: only pending/revision_requested may transition.
    pub async fn decide_approval(
        &self,
        id: Uuid,
        decision: ApprovalStatus,
        decided_by_user_id: &str,
        note: Option<&str>,
    ) -> StoreResult<Approval> {
        let stamp = fmt_time(now());
        let result = sqlx::query(
            "UPDATE approvals SET status = ?, decided_by_user_id = ?, decided_at = ?, \
             decision_note = ?, updated_at = ? \
             WHERE id = ? AND status IN ('pending', 'revision_requested')",
        )
        .bind(decision.as_str())
        .bind(decided_by_user_id)
        .bind(&stamp)
        .bind(note)
        .bind(&stamp)
        .bind(id.to_string())
        .execute(&self.pool)
        .await?;
        if result.rows_affected() == 0 {
            // Distinguish missing (404) from already-decided (409).
            match self.get_approval(id).await {
                Ok(_) => {
                    return Err(StoreError::Conflict(format!(
                        "approval {id} is not decidable in its current status"
                    )));
                }
                Err(e) => return Err(e),
            }
        }
        self.get_approval(id).await
    }

    // -- approval links & comments (Phase 7 contract section 6.1) ---------
    //
    // The eleven pinned Lane D ops (Phase 6 section 5.1 signatures as
    // repeated in Phase 7 section 6.1; domain `Approval`/`Issue`
    // returns, `author_user_id: Option<String>` deviation for the
    // TEXT sentinel column). Link runs in one tx: both parents load,
    // triple same-company else `NotFound`, idempotent insert.

    /// Parsed `agents.permissions` JSON. The domain `Agent` does not
    /// project the column; the approval-link gate (Phase 7 section
    /// 6.2) reads `canCreateAgents` through here.
    pub async fn get_agent_permissions(&self, id: Uuid) -> StoreResult<Value> {
        let row = sqlx::query("SELECT permissions FROM agents WHERE id = ?")
            .bind(id.to_string())
            .fetch_optional(&self.pool)
            .await?
            .ok_or_else(|| StoreError::NotFound(format!("agent {id}")))?;
        json_text(&row, "permissions")
    }

    pub async fn link_issue_approval(
        &self,
        issue_id: Uuid,
        approval_id: Uuid,
        company_id: Uuid,
        created_by_agent_id: Option<Uuid>,
        created_by_user_id: Option<String>,
    ) -> StoreResult<()> {
        let stamp = fmt_time(now());
        let mut tx = self.pool.begin().await?;
        let issue_company =
            sqlx::query_scalar::<_, String>("SELECT company_id FROM issues WHERE id = ?")
                .bind(issue_id.to_string())
                .fetch_optional(&mut *tx)
                .await?
                .ok_or_else(|| StoreError::NotFound(format!("issue {issue_id}")))?;
        let approval_company =
            sqlx::query_scalar::<_, String>("SELECT company_id FROM approvals WHERE id = ?")
                .bind(approval_id.to_string())
                .fetch_optional(&mut *tx)
                .await?
                .ok_or_else(|| StoreError::NotFound(format!("approval {approval_id}")))?;
        let company_text = company_id.to_string();
        if issue_company != company_text || approval_company != company_text {
            return Err(StoreError::NotFound("resource not found".to_owned()));
        }
        sqlx::query(
            "INSERT INTO issue_approvals \
                 (issue_id, approval_id, company_id, created_by_agent_id, created_by_user_id, created_at) \
             VALUES (?, ?, ?, ?, ?, ?) ON CONFLICT (issue_id, approval_id) DO NOTHING",
        )
        .bind(issue_id.to_string())
        .bind(approval_id.to_string())
        .bind(&company_text)
        .bind(created_by_agent_id.map(|id| id.to_string()))
        .bind(created_by_user_id)
        .bind(&stamp)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }

    pub async fn unlink_issue_approval(
        &self,
        issue_id: Uuid,
        approval_id: Uuid,
    ) -> StoreResult<bool> {
        let result =
            sqlx::query("DELETE FROM issue_approvals WHERE issue_id = ? AND approval_id = ?")
                .bind(issue_id.to_string())
                .bind(approval_id.to_string())
                .execute(&self.pool)
                .await?;
        Ok(result.rows_affected() > 0)
    }

    /// Approvals linked to an issue, newest link first. The JOIN
    /// requires the link row's company to match both parents'
    /// companies, so a corrupted/hand-seeded cross-company row is
    /// excluded in SQL (replacing the per-row fetch loop).
    pub async fn list_approvals_for_issue(&self, issue_id: Uuid) -> StoreResult<Vec<Approval>> {
        let rows = sqlx::query(
            "SELECT a.id, a.company_id, a.type, a.requested_by_agent_id, a.requested_by_user_id, a.status, a.payload, a.decision_note, a.decided_by_user_id, a.decided_at, a.created_at, a.updated_at FROM issue_approvals ia \
             JOIN approvals a ON a.id = ia.approval_id \
             JOIN issues i ON i.id = ia.issue_id \
             WHERE ia.issue_id = ? \
               AND ia.company_id = a.company_id \
               AND ia.company_id = i.company_id \
             ORDER BY ia.created_at DESC, ia.approval_id ASC",
        )
        .bind(issue_id.to_string())
        .fetch_all(&self.pool)
        .await?;
        rows.iter().map(approval_from).collect()
    }

    /// Issues linked to an approval, newest link first (mirror of
    /// `list_approvals_for_issue`).
    pub async fn list_issues_for_approval(&self, approval_id: Uuid) -> StoreResult<Vec<Issue>> {
        let rows = sqlx::query(
            "SELECT i.id, i.company_id, i.project_id, i.goal_id, i.parent_id, i.visibility, i.scope, i.title, i.description, i.status, i.work_mode, i.priority, i.assignee_agent_id, i.assignee_user_id, i.checkout_run_id, i.execution_run_id, i.execution_locked_at, i.claim_epoch, i.claim_token_hash, i.claim_holder_agent_id, i.claim_holder_user_id, i.claim_leased_at, i.claim_lease_expires_at, i.claim_attempt_count, i.issue_number, i.identifier, i.origin_kind, i.origin_id, i.origin_run_id, i.origin_issue_id, i.billing_code, i.origin_fingerprint, i.responsible_user_id, i.created_by_agent_id, i.created_by_user_id, i.project_workspace_id, i.started_at, i.completed_at, i.cancelled_at, i.hidden_at, i.created_at, i.updated_at, i.execution_workspace_id, i.execution_policy, i.source_trust, i.conversation_agent_id, i.conversation_user_id, i.conversation_state, i.conversation_session_generation, i.conversation_boundary_comment_id FROM issue_approvals ia \
             JOIN issues i ON i.id = ia.issue_id \
             JOIN approvals a ON a.id = ia.approval_id \
             WHERE ia.approval_id = ? \
               AND ia.company_id = i.company_id \
               AND ia.company_id = a.company_id \
             ORDER BY ia.created_at DESC, ia.issue_id ASC",
        )
        .bind(approval_id.to_string())
        .fetch_all(&self.pool)
        .await?;
        rows.iter().map(issue_from).collect()
    }

    pub async fn list_approval_comments(
        &self,
        approval_id: Uuid,
    ) -> StoreResult<Vec<ApprovalCommentRow>> {
        let rows = sqlx::query(
            "SELECT id, approval_id, author_agent_id, author_user_id, body, created_at \
             FROM approval_comments WHERE approval_id = ? \
             ORDER BY created_at ASC, id ASC",
        )
        .bind(approval_id.to_string())
        .fetch_all(&self.pool)
        .await?;
        rows.iter().map(approval_comment_from).collect()
    }

    /// Append a comment; the store mints the id and timestamp.
    /// `author_user_id` is TEXT (including the local-board sentinel
    /// `local-board`), not a UUID — see Phase 7 section 6.1.
    pub async fn add_approval_comment(
        &self,
        approval_id: Uuid,
        author_agent_id: Option<Uuid>,
        author_user_id: Option<String>,
        body: &str,
    ) -> StoreResult<ApprovalCommentRow> {
        let exists = sqlx::query_scalar::<_, i64>("SELECT 1 FROM approvals WHERE id = ?")
            .bind(approval_id.to_string())
            .fetch_optional(&self.pool)
            .await?;
        if exists.is_none() {
            return Err(StoreError::NotFound(format!("approval {approval_id}")));
        }
        let id = new_id();
        let stamp = fmt_time(now());
        sqlx::query(
            "INSERT INTO approval_comments \
                 (id, approval_id, author_agent_id, author_user_id, body, created_at) \
             VALUES (?, ?, ?, ?, ?, ?)",
        )
        .bind(id.to_string())
        .bind(approval_id.to_string())
        .bind(author_agent_id.map(|value| value.to_string()))
        .bind(author_user_id.as_deref())
        .bind(body)
        .bind(&stamp)
        .execute(&self.pool)
        .await?;
        Ok(ApprovalCommentRow {
            id,
            approval_id,
            author_agent_id,
            author_user_id,
            body: body.to_owned(),
            created_at: stamp,
        })
    }

    // -- wakeups, runs, events --------------------------------------------

    /// Enqueue a wakeup and its queued run atomically enough for Phase 1
    /// (two inserts, run second; a crash between leaves a queued wakeup
    /// the dispatcher reconciles — documented, not hidden). Idempotency
    /// key replay returns the existing wakeup's run.
    pub async fn enqueue_wakeup(
        &self,
        company_id: Uuid,
        agent_id: Uuid,
        issue_id: Option<Uuid>,
        source: &str,
        trigger_detail: Option<&str>,
        payload: &Value,
        idempotency_key: Option<&str>,
        requested_by_actor_type: Option<&str>,
        requested_by_actor_id: Option<&str>,
    ) -> StoreResult<HeartbeatRun> {
        self.enqueue_wakeup_inner(
            company_id,
            agent_id,
            issue_id,
            source,
            trigger_detail,
            payload,
            idempotency_key,
            requested_by_actor_type,
            requested_by_actor_id,
            "queued",
        )
        .await
    }

    /// Latest wakeup run for (company, idempotency_key), any status:
    /// replay is by key alone, so a settled run replays as itself.
    async fn wakeup_run_by_key(
        &self,
        company_id: Uuid,
        key: &str,
    ) -> StoreResult<Option<HeartbeatRun>> {
        let existing = sqlx::query(
            "SELECT run_id FROM agent_wakeup_requests WHERE company_id = ? AND idempotency_key = ? ORDER BY requested_at DESC, id DESC LIMIT 1",
        )
        .bind(company_id.to_string())
        .bind(key)
        .fetch_optional(&self.pool)
        .await?;
        match existing {
            Some(row) => match opt_uuid(&row, "run_id")? {
                Some(run_id) => Ok(Some(self.get_run(run_id).await?)),
                None => Ok(None),
            },
            None => Ok(None),
        }
    }

    /// Shared wakeup+run insert path. `initial_run_status` is `queued`
    /// for a dispatchable run, or `scheduled_retry` for a run that must
    /// not be claimed until its holder flips it (enqueue_and_checkout).
    #[allow(clippy::too_many_arguments)]
    async fn enqueue_wakeup_inner(
        &self,
        company_id: Uuid,
        agent_id: Uuid,
        issue_id: Option<Uuid>,
        source: &str,
        trigger_detail: Option<&str>,
        payload: &Value,
        idempotency_key: Option<&str>,
        requested_by_actor_type: Option<&str>,
        requested_by_actor_id: Option<&str>,
        initial_run_status: &'static str,
    ) -> StoreResult<HeartbeatRun> {
        if let Some(key) = idempotency_key
            && let Some(run) = self.wakeup_run_by_key(company_id, key).await?
        {
            return Ok(run);
        }
        if let Some(iid) = issue_id {
            let issue = self.get_issue(iid).await?;
            if issue.company_id != company_id || issue.assignee_agent_id != Some(agent_id) {
                return Err(StoreError::Conflict(format!(
                    "issue {iid} is not assigned to agent {agent_id} in this company"
                )));
            }
        }
        // Per-agent queued-run cap: bounds a runaway enqueue loop before it
        // can flood the dispatcher. Idempotent replays returned above do
        // not count against the cap.
        let queued: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM heartbeat_runs WHERE agent_id = ? AND status = 'queued'",
        )
        .bind(agent_id.to_string())
        .fetch_one(&self.pool)
        .await?;
        if queued >= 100 {
            return Err(StoreError::Conflict(format!(
                "agent wakeup queue full for agent {agent_id}"
            )));
        }
        let wakeup_id = new_id();
        let run_id = new_id();
        let stamp = fmt_time(now());
        let scope_kind = if issue_id.is_some() {
            "issue"
        } else {
            "company"
        };
        // Phase 11 S1.2 forge strip: the top-level
        // `executionPolicy` key is server-owned. Clone the
        // payload, drop the forged key, and bind the stripped
        // value to BOTH inserts (wakeup payload + run snapshot);
        // the retain writer is the only later writer of the key.
        // Phase 16 X2 review MEDIUM-2: the top-level
        // `paperclipSecrets` manifest key is server-owned for
        // the same reason (the agent-me reader unions the
        // snapshot's manifest binding ids; no manifest writer
        // exists yet, so no legitimate enqueue caller supplies
        // it) — strip it beside `executionPolicy`.
        let stripped_payload = {
            let mut cloned = payload.clone();
            if let Value::Object(map) = &mut cloned {
                map.remove("executionPolicy");
                map.remove("paperclipSecrets");
            }
            cloned.to_string()
        };
        let wakeup_insert = sqlx::query(
            "INSERT INTO agent_wakeup_requests (id, company_id, agent_id, source, trigger_detail, payload, status, \
             requested_by_actor_type, requested_by_actor_id, idempotency_key, run_id, requested_at, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, ?, 'queued', ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(wakeup_id.to_string())
        .bind(company_id.to_string())
        .bind(agent_id.to_string())
        .bind(source)
        .bind(trigger_detail)
        .bind(&stripped_payload)
        .bind(requested_by_actor_type)
        .bind(requested_by_actor_id)
        .bind(idempotency_key)
        .bind(run_id.to_string())
        .bind(&stamp)
        .bind(&stamp)
        .bind(&stamp)
        .execute(&self.pool)
        .await;
        match wakeup_insert {
            Ok(_) => {}
            Err(sqlx::Error::Database(ref d)) if d.is_unique_violation() => {
                // Concurrent enqueue with the same key won the insert:
                // replay its run instead of erroring.
                if let Some(key) = idempotency_key
                    && let Some(run) = self.wakeup_run_by_key(company_id, key).await?
                {
                    return Ok(run);
                }
                return Err(StoreError::Conflict(
                    "concurrent enqueue with same idempotency key; retry to replay".to_owned(),
                ));
            }
            Err(e) => return Err(StoreError::Database(e)),
        }
        sqlx::query(
            "INSERT INTO heartbeat_runs (id, company_id, agent_id, scope_kind, issue_id, invocation_source, \
             trigger_detail, status, wakeup_request_id, context_snapshot, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(run_id.to_string())
        .bind(company_id.to_string())
        .bind(agent_id.to_string())
        .bind(scope_kind)
        .bind(issue_id.map(|u| u.to_string()))
        .bind(source)
        .bind(trigger_detail)
        .bind(initial_run_status)
        .bind(wakeup_id.to_string())
        .bind(&stripped_payload)
        .bind(&stamp)
        .bind(&stamp)
        .execute(&self.pool)
        .await?;
        self.get_run(run_id).await
    }

    /// Enqueue a run bound to `issue_id`, check the issue out for it, and
    /// flip it live — one call for the dispatch hot path. The run starts
    /// `scheduled_retry` (not dispatchable, so no other worker can claim
    /// it before the checkout), then checkout locks the issue, then a
    /// CAS flips `scheduled_retry → running`. On checkout failure the
    /// run is settled Cancelled and the checkout error is returned, so
    /// no live-but-unlocked run leaks. An idempotent replay of a call
    /// that already holds the checkout returns the held (run, issue).
    #[allow(clippy::too_many_arguments)]
    pub async fn enqueue_and_checkout(
        &self,
        company_id: Uuid,
        agent_id: Uuid,
        issue_id: Uuid,
        source: &str,
        trigger_detail: Option<&str>,
        payload: &Value,
        idempotency_key: Option<&str>,
        requested_by_actor_type: Option<&str>,
        requested_by_actor_id: Option<&str>,
    ) -> StoreResult<(HeartbeatRun, Issue)> {
        let run = self
            .enqueue_wakeup_inner(
                company_id,
                agent_id,
                Some(issue_id),
                source,
                trigger_detail,
                payload,
                idempotency_key,
                requested_by_actor_type,
                requested_by_actor_id,
                "scheduled_retry",
            )
            .await?;
        // Idempotent retry: this run already holds the checkout.
        let current = self.get_issue(issue_id).await?;
        if current.checkout_run_id == Some(run.id) && current.execution_run_id == Some(run.id) {
            self.flip_run_to_running(run.id).await?;
            return Ok((self.get_run(run.id).await?, current));
        }
        match self.checkout_issue(issue_id, agent_id, run.id).await {
            Ok(issue) => {
                self.flip_run_to_running(run.id).await?;
                Ok((self.get_run(run.id).await?, issue))
            }
            Err(e) => {
                // Settle the never-started run so it cannot linger as a
                // live scheduled_retry; the checkout error is the result.
                let _ = self
                    .settle_run(
                        run.id,
                        HeartbeatRunStatus::Cancelled,
                        None,
                        None,
                        Some("cancelled because issue checkout failed"),
                        None,
                        None,
                        None,
                        None,
                        None,
                    )
                    .await;
                Err(e)
            }
        }
    }

    /// CAS `scheduled_retry → running` (started_at = now) for a run this
    /// caller just checked an issue out for. A replayed pre-existing
    /// queued run flips from `queued`; an already-running run is left
    /// as-is. Anything else is a Conflict.
    async fn flip_run_to_running(&self, run_id: Uuid) -> StoreResult<()> {
        let stamp = fmt_time(now());
        let flipped = sqlx::query(
            "UPDATE heartbeat_runs SET status = 'running', started_at = ?, updated_at = ? WHERE id = ? AND status = 'scheduled_retry'",
        )
        .bind(&stamp)
        .bind(&stamp)
        .bind(run_id.to_string())
        .execute(&self.pool)
        .await?;
        if flipped.rows_affected() == 1 {
            sqlx::query(
                "UPDATE agent_wakeup_requests SET status = 'claimed', claimed_at = ?, updated_at = ? WHERE run_id = ? AND status = 'queued'",
            )
            .bind(&stamp)
            .bind(&stamp)
            .bind(run_id.to_string())
            .execute(&self.pool)
            .await?;
            return Ok(());
        }
        let cur = self.get_run(run_id).await?;
        match cur.status {
            HeartbeatRunStatus::Running => Ok(()),
            HeartbeatRunStatus::Queued => {
                let flipped = sqlx::query(
                    "UPDATE heartbeat_runs SET status = 'running', started_at = ?, updated_at = ? WHERE id = ? AND status = 'queued'",
                )
                .bind(&stamp)
                .bind(&stamp)
                .bind(run_id.to_string())
                .execute(&self.pool)
                .await?;
                if flipped.rows_affected() == 1 {
                    Ok(())
                } else {
                    Err(StoreError::Conflict(format!(
                        "run {run_id} could not be flipped to running"
                    )))
                }
            }
            other => Err(StoreError::Conflict(format!(
                "run {run_id} in status {other} cannot be flipped to running"
            ))),
        }
    }

    pub async fn get_run(&self, id: Uuid) -> StoreResult<HeartbeatRun> {
        let row = sqlx::query("SELECT id,company_id,agent_id,scope_kind,issue_id,invocation_source,trigger_detail,status,responsible_user_id,started_at,finished_at,error,wakeup_request_id,exit_code,signal,cost_accounted_at,usage_json,result_json,session_id_before,session_id_after,stdout_excerpt,stderr_excerpt,error_code,external_run_id,retry_of_run_id,scheduled_retry_at,scheduled_retry_attempt,scheduled_retry_reason,context_snapshot,cost_accounting_pending,next_event_seq,created_at,updated_at,run_token_hash,run_token_expires_at FROM heartbeat_runs WHERE id = ?")
            .bind(id.to_string())
            .fetch_optional(&self.pool)
            .await?
            .ok_or_else(|| StoreError::NotFound(format!("heartbeat run {id}")))?;
        run_from(&row)
    }

    pub async fn list_runs(&self, company_id: Uuid, limit: i64) -> StoreResult<Vec<HeartbeatRun>> {
        let rows = sqlx::query(
            "SELECT id,company_id,agent_id,scope_kind,issue_id,invocation_source,trigger_detail,status,responsible_user_id,started_at,finished_at,error,wakeup_request_id,exit_code,signal,cost_accounted_at,usage_json,result_json,session_id_before,session_id_after,stdout_excerpt,stderr_excerpt,error_code,external_run_id,retry_of_run_id,scheduled_retry_at,scheduled_retry_attempt,scheduled_retry_reason,context_snapshot,cost_accounting_pending,next_event_seq,created_at,updated_at,run_token_hash,run_token_expires_at FROM heartbeat_runs WHERE company_id = ? ORDER BY created_at DESC, id DESC LIMIT ?",
        )
        .bind(company_id.to_string())
        .bind(limit)
        .fetch_all(&self.pool)
        .await?;
        rows.iter().map(run_from).collect()
    }

    /// Claim the oldest queued run for an agent (CAS queued→running).
    /// Losing a CAS race tries the next candidate instead of giving up.
    pub async fn claim_next_run(&self, agent_id: Uuid) -> StoreResult<Option<HeartbeatRun>> {
        for _ in 0..5 {
            let candidate = sqlx::query(
                "SELECT id FROM heartbeat_runs WHERE agent_id = ? AND status = 'queued' ORDER BY created_at, id LIMIT 1",
            )
            .bind(agent_id.to_string())
            .fetch_optional(&self.pool)
            .await?;
            let Some(row) = candidate else {
                return Ok(None);
            };
            let run_id = parse_uuid("id", &text(&row, "id")?)?;
            let stamp = fmt_time(now());
            let claimed = sqlx::query(
                "UPDATE heartbeat_runs SET status = 'running', started_at = ?, updated_at = ? WHERE id = ? AND status = 'queued'",
            )
            .bind(&stamp)
            .bind(&stamp)
            .bind(run_id.to_string())
            .execute(&self.pool)
            .await?;
            if claimed.rows_affected() == 1 {
                sqlx::query(
                    "UPDATE agent_wakeup_requests SET status = 'claimed', claimed_at = ?, updated_at = ? WHERE run_id = ? AND status = 'queued'",
                )
                .bind(&stamp)
                .bind(&stamp)
                .bind(run_id.to_string())
                .execute(&self.pool)
                .await?;
                return Ok(Some(self.get_run(run_id).await?));
            }
        }
        Ok(None)
    }

    pub async fn settle_run(
        &self,
        run_id: Uuid,
        status: HeartbeatRunStatus,
        exit_code: Option<i32>,
        signal: Option<&str>,
        error: Option<&str>,
        usage: Option<&Value>,
        result: Option<&Value>,
        stdout_excerpt: Option<&str>,
        stderr_excerpt: Option<&str>,
        session_after: Option<&str>,
    ) -> StoreResult<HeartbeatRun> {
        let stamp = fmt_time(now());
        let settled = sqlx::query(
            "UPDATE heartbeat_runs SET status = ?, exit_code = COALESCE(?, exit_code), signal = COALESCE(?, signal), error = COALESCE(?, error), \
             usage_json = COALESCE(?, usage_json), result_json = COALESCE(?, result_json), \
             stdout_excerpt = COALESCE(?, stdout_excerpt), stderr_excerpt = COALESCE(?, stderr_excerpt), \
             session_id_after = COALESCE(?, session_id_after), run_token_hash = NULL, run_token_expires_at = NULL, \
             finished_at = ?, updated_at = ? \
             WHERE id = ? AND status IN ('queued', 'running', 'scheduled_retry')",
        )
        .bind(status.as_str())
        .bind(exit_code)
        .bind(signal)
        .bind(error)
        .bind(usage.map(|v| v.to_string()))
        .bind(result.map(|v| v.to_string()))
        .bind(stdout_excerpt)
        .bind(stderr_excerpt)
        .bind(session_after)
        .bind(&stamp)
        .bind(&stamp)
        .bind(run_id.to_string())
        .execute(&self.pool)
        .await?;
        if settled.rows_affected() == 0 {
            // Already terminal (or missing): never resurrect a settled run.
            return match self.get_run(run_id).await {
                Ok(_) => Err(StoreError::Conflict(format!(
                    "run {run_id} is already settled"
                ))),
                Err(e) => Err(e),
            };
        }
        // Terminal settle releases the issue locks this run held.
        sqlx::query(
            "UPDATE issues SET checkout_run_id = NULL, execution_run_id = NULL, execution_locked_at = NULL, updated_at = ? \
             WHERE checkout_run_id = ? OR execution_run_id = ?",
        )
        .bind(&stamp)
        .bind(run_id.to_string())
        .bind(run_id.to_string())
        .execute(&self.pool)
        .await?;
        // Wakeup bookkeeping follows the run terminal state.
        let wake_status = match status {
            HeartbeatRunStatus::Succeeded => "completed",
            HeartbeatRunStatus::Cancelled => "cancelled",
            _ => "failed",
        };
        sqlx::query(
            "UPDATE agent_wakeup_requests SET status = ?, finished_at = ?, error = COALESCE(?, error), updated_at = ? WHERE run_id = ?",
        )
        .bind(wake_status)
        .bind(&stamp)
        .bind(error)
        .bind(&stamp)
        .bind(run_id.to_string())
        .execute(&self.pool)
        .await?;
        self.get_run(run_id).await
    }

    /// Reap runs stuck in `running` since before the cutoff — the
    /// server-restart orphan case, where no live process will ever settle
    /// them. Each is settled as Failed; a run settled concurrently since
    /// the scan (Conflict from `settle_run`) is skipped, not an error.
    /// Returns how many runs were reaped.
    pub async fn reap_stuck_runs(&self, older_than_seconds: i64) -> StoreResult<u64> {
        let cutoff = fmt_time(now() - time::Duration::seconds(older_than_seconds));
        let rows = sqlx::query(
            "SELECT id FROM heartbeat_runs WHERE status = 'running' AND started_at IS NOT NULL AND started_at < ? ORDER BY started_at, id",
        )
        .bind(&cutoff)
        .fetch_all(&self.pool)
        .await?;
        let mut reaped: u64 = 0;
        for row in &rows {
            let run_id = parse_uuid("id", &text(row, "id")?)?;
            match self
                .settle_run(
                    run_id,
                    HeartbeatRunStatus::Failed,
                    None,
                    None,
                    Some("orphaned: server restarted during run"),
                    None,
                    None,
                    None,
                    None,
                    None,
                )
                .await
            {
                Ok(_) => reaped += 1,
                Err(StoreError::Conflict(_)) => {}
                Err(e) => return Err(e),
            }
        }
        Ok(reaped)
    }

    /// Append a run event; seq is per-run monotonic via MAX(seq)+1 inside
    /// the caller's serialized settle path (Phase-1 runs settle serially).
    /// Message is truncated to 8192 chars and payload to 65536 chars.
    /// Events past seq 10000 are dropped (seq still advances and is
    /// returned) so a chatty run cannot grow the events table unbounded.
    pub async fn append_run_event(
        &self,
        run_id: Uuid,
        event_type: &str,
        stream: Option<&str>,
        level: Option<&str>,
        message: Option<&str>,
        payload: Option<&Value>,
    ) -> StoreResult<i64> {
        let run = self.get_run(run_id).await?;
        let seq_row = sqlx::query(
            "UPDATE heartbeat_runs SET next_event_seq = next_event_seq + 1, updated_at = ? WHERE id = ? RETURNING next_event_seq",
        )
        .bind(fmt_time(now()))
        .bind(run_id.to_string())
        .fetch_optional(&self.pool)
        .await?
        .ok_or_else(|| StoreError::NotFound(format!("heartbeat run {run_id}")))?;
        let seq = int(&seq_row, "next_event_seq")? - 1;
        if seq > 10_000 {
            // Past the per-run event cap: drop the row, return the seq.
            return Ok(seq);
        }
        let message = message.map(|m| {
            paperclip_domain::redaction::redact_text(m)
                .chars()
                .take(8192)
                .collect::<String>()
        });
        let payload = payload.map(|v| {
            paperclip_domain::redaction::redact_value(v)
                .to_string()
                .chars()
                .take(65536)
                .collect::<String>()
        });
        sqlx::query(
            "INSERT INTO heartbeat_run_events (id, company_id, run_id, agent_id, seq, event_type, stream, level, message, payload, created_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(new_id().to_string())
        .bind(run.company_id.to_string())
        .bind(run_id.to_string())
        .bind(run.agent_id.to_string())
        .bind(seq)
        .bind(event_type)
        .bind(stream)
        .bind(level)
        .bind(message)
        .bind(payload)
        .bind(fmt_time(now()))
        .execute(&self.pool)
        .await?;
        Ok(seq)
    }

    pub async fn list_run_events(&self, run_id: Uuid) -> StoreResult<Vec<Value>> {
        let rows = sqlx::query(
            "SELECT seq, event_type, stream, level, message, payload, created_at FROM heartbeat_run_events WHERE run_id = ? ORDER BY seq",
        )
        .bind(run_id.to_string())
        .fetch_all(&self.pool)
        .await?;
        let mut out = Vec::with_capacity(rows.len());
        for row in &rows {
            // Read-half redaction (Phase 8 contract section 9, S7):
            // write-side already redacts (`append_run_event`); the
            // walker reapplies here so rows seeded or written by
            // other paths still never echo credential material.
            out.push(paperclip_domain::redaction::redact_value(
                &serde_json::json!({
                    "seq": int(row, "seq")?,
                    "eventType": text(row, "event_type")?,
                    "stream": opt_text(row, "stream")?,
                    "level": opt_text(row, "level")?,
                    "message": opt_text(row, "message")?,
                    "payload": opt_json(row, "payload")?,
                    "createdAt": text(row, "created_at")?,
                }),
            ));
        }
        Ok(out)
    }

    // -- costs & budgets -----------------------------------------------------

    /// Insert a cost event idempotently; replay of the same
    /// (company, idempotency_key) returns the existing row's id.
    pub async fn record_cost(&self, event: &CostEvent) -> StoreResult<Uuid> {
        if let Some(key) = &event.idempotency_key {
            let existing = sqlx::query(
                "SELECT id FROM cost_events WHERE company_id = ? AND idempotency_key = ?",
            )
            .bind(event.company_id.to_string())
            .bind(key)
            .fetch_optional(&self.pool)
            .await?;
            if let Some(row) = existing {
                return parse_uuid("id", &text(&row, "id")?);
            }
        }
        self.validate_same_company_ref("agents", "agent", event.agent_id, event.company_id)
            .await?;
        self.validate_same_company_ref("issues", "issue", event.issue_id, event.company_id)
            .await?;
        self.validate_same_company_ref("projects", "project", event.project_id, event.company_id)
            .await?;
        self.validate_same_company_ref(
            "heartbeat_runs",
            "heartbeat run",
            event.heartbeat_run_id,
            event.company_id,
        )
        .await?;
        self.validate_same_company_ref("goals", "goal", event.goal_id, event.company_id)
            .await?;
        sqlx::query(
            "INSERT INTO cost_events (id, company_id, agent_id, issue_id, project_id, heartbeat_run_id, goal_id, \
             responsible_user_id, idempotency_key, provider, biller, billing_type, cost_status, model, \
             input_tokens, cached_input_tokens, output_tokens, amount_sub_cents, occurred_at, created_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(event.id.to_string())
        .bind(event.company_id.to_string())
        .bind(event.agent_id.map(|u| u.to_string()))
        .bind(event.issue_id.map(|u| u.to_string()))
        .bind(event.project_id.map(|u| u.to_string()))
        .bind(event.heartbeat_run_id.map(|u| u.to_string()))
        .bind(event.goal_id.map(|u| u.to_string()))
        .bind(event.responsible_user_id.as_deref())
        .bind(&event.idempotency_key)
        .bind(event.provider.as_deref().unwrap_or("unknown"))
        .bind(event.biller.as_deref().unwrap_or("unknown"))
        .bind(event.billing_type.as_deref().unwrap_or("unknown"))
        .bind(event.status.as_str())
        .bind(event.model.as_deref().unwrap_or("unknown"))
        .bind(event.input_tokens)
        .bind(event.cached_input_tokens)
        .bind(event.output_tokens)
        .bind(event.amount_sub_cents)
        .bind(fmt_time(event.occurred_at))
        .bind(fmt_time(event.created_at))
        .execute(&self.pool)
        .await
        .map_err(|e| match e {
            sqlx::Error::Database(ref d) if d.is_unique_violation() => {
                StoreError::Conflict("concurrent cost insert with same idempotency key".to_owned())
            }
            other => constraint_conflict(
                other,
                "referenced agent, issue, project, goal or heartbeat run belongs to another company or does not exist"
                    .to_owned(),
            ),
        })?;
        Ok(event.id)
    }

    pub async fn cost_summary(&self, company_id: Uuid) -> StoreResult<Value> {
        let total_row = sqlx::query(
            "SELECT COALESCE(SUM(amount_sub_cents), 0) AS total FROM cost_events WHERE company_id = ?",
        )
        .bind(company_id.to_string())
        .fetch_one(&self.pool)
        .await?;
        let total = int(&total_row, "total")?;
        let by_agent = sqlx::query(
            "SELECT agent_id, COALESCE(SUM(amount_sub_cents), 0) AS total FROM cost_events \
             WHERE company_id = ? GROUP BY agent_id ORDER BY total DESC",
        )
        .bind(company_id.to_string())
        .fetch_all(&self.pool)
        .await?;
        let mut agents = Vec::new();
        for row in &by_agent {
            agents.push(serde_json::json!({
                "agentId": opt_text(row, "agent_id")?,
                "amountSubCents": int(row, "total")?,
            }));
        }
        Ok(serde_json::json!({
            "companyId": company_id.to_string(),
            "totalAmountSubCents": total,
            "byAgent": agents,
        }))
    }

    pub async fn spent_this_month(&self, company_id: Uuid) -> StoreResult<i64> {
        let stamp = now();
        let month_start = format!(
            "{:04}-{:02}-01T00:00:00Z",
            stamp.year(),
            stamp.month() as u8
        );
        let row = sqlx::query(
            "SELECT COALESCE(SUM(amount_sub_cents), 0) AS total FROM cost_events WHERE company_id = ? AND occurred_at >= ?",
        )
        .bind(company_id.to_string())
        .bind(month_start)
        .fetch_one(&self.pool)
        .await?;
        int(&row, "total")
    }

    // -- budget breakdowns Tier B1 (Phase 9 contract section 8.3) ---------
    //
    // Additive reads over `cost_events`; the legacy `cost_summary`
    // shape above is unchanged. Money rows carry the i64 sub-cent
    // sum plus the pinned exact rendering (`spendCentsExact`, 7
    // fractional digits) and its f64 display parse (`spendCents`).
    // Range bounds arrive as RFC3339 strings (route layer owns the
    // period/from/to contract) and are canonicalized here so lexical
    // comparison matches stored stamps on both engines. Token sums
    // use the upstream ordinary-input CASE (pre-receipt openai rows
    // stored cache reads inside `input`), inlined as literal SQL.

    pub async fn costs_by_agent_model(
        &self,
        company_id: Uuid,
        from: Option<&str>,
        to: Option<&str>,
    ) -> StoreResult<Vec<Value>> {
        let (from, to) = cost_range_bounds(from, to)?;
        let rows = sqlx::query(
            "SELECT ce.agent_id AS agent_id, a.name AS agent_name, ce.provider AS provider, \
             ce.biller AS biller, ce.billing_type AS billing_type, ce.model AS model, \
             COUNT(*) AS event_count, \
             COALESCE(SUM(CASE WHEN ce.cost_status = 'estimated' THEN 1 ELSE 0 END), 0) AS estimated_count, \
             COALESCE(SUM(CASE WHEN ce.cost_status = 'unpriced' AND ce.billing_type <> 'subscription_included' THEN 1 ELSE 0 END), 0) AS unpriced_count, \
             COALESCE(SUM(CASE WHEN ce.receipt_hash IS NULL AND ce.provider = 'openai' \
             AND ce.model NOT LIKE 'openai/_%' \
             THEN CASE WHEN ce.input_tokens - ce.cached_input_tokens < 0 THEN 0 \
             ELSE ce.input_tokens - ce.cached_input_tokens END ELSE ce.input_tokens END), 0) AS input_tokens, \
             COALESCE(SUM(ce.cached_input_tokens), 0) AS cached_tokens, \
             COALESCE(SUM(ce.output_tokens), 0) AS output_tokens, \
             COALESCE(SUM(ce.amount_sub_cents), 0) AS amount \
             FROM cost_events ce LEFT JOIN agents a ON a.id = ce.agent_id \
             WHERE ce.company_id = ? AND (? IS NULL OR ce.occurred_at >= ?) AND (? IS NULL OR ce.occurred_at <= ?) \
             GROUP BY ce.agent_id, a.name, ce.provider, ce.biller, ce.billing_type, ce.model \
             ORDER BY ce.provider ASC, ce.biller ASC, ce.billing_type ASC, ce.model ASC, ce.agent_id ASC",
        )
        .bind(company_id.to_string())
        .bind(from.clone())
        .bind(from)
        .bind(to.clone())
        .bind(to)
        .fetch_all(&self.pool)
        .await?;
        let mut out = Vec::with_capacity(rows.len());
        for row in &rows {
            let amount = int(row, "amount")?;
            out.push(serde_json::json!({
                "agentId": opt_text(row, "agent_id")?,
                "agentName": opt_text(row, "agent_name")?,
                "provider": text(row, "provider")?,
                "biller": text(row, "biller")?,
                "billingType": text(row, "billing_type")?,
                "model": text(row, "model")?,
                "eventCount": int(row, "event_count")?,
                "estimatedEventCount": int(row, "estimated_count")?,
                "unpricedEventCount": int(row, "unpriced_count")?,
                "inputTokens": int(row, "input_tokens")?,
                "cachedInputTokens": int(row, "cached_tokens")?,
                "outputTokens": int(row, "output_tokens")?,
                "amountSubCents": amount,
                "spendCentsExact": cost_exact_cents(amount),
                "spendCents": cost_spend_cents(amount),
            }));
        }
        Ok(out)
    }

    pub async fn costs_by_provider(
        &self,
        company_id: Uuid,
        from: Option<&str>,
        to: Option<&str>,
    ) -> StoreResult<Vec<Value>> {
        let (from, to) = cost_range_bounds(from, to)?;
        let rows = sqlx::query(
            "SELECT ce.provider AS provider, ce.biller AS biller, ce.billing_type AS billing_type, ce.model AS model, \
             COUNT(*) AS event_count, \
             COALESCE(SUM(CASE WHEN ce.cost_status = 'estimated' THEN 1 ELSE 0 END), 0) AS estimated_count, \
             COALESCE(SUM(CASE WHEN ce.cost_status = 'unpriced' AND ce.billing_type <> 'subscription_included' THEN 1 ELSE 0 END), 0) AS unpriced_count, \
             COALESCE(SUM(CASE WHEN ce.receipt_hash IS NULL AND ce.provider = 'openai' \
             AND ce.model NOT LIKE 'openai/_%' \
             THEN CASE WHEN ce.input_tokens - ce.cached_input_tokens < 0 THEN 0 \
             ELSE ce.input_tokens - ce.cached_input_tokens END ELSE ce.input_tokens END), 0) AS input_tokens, \
             COALESCE(SUM(ce.cached_input_tokens), 0) AS cached_tokens, \
             COALESCE(SUM(ce.output_tokens), 0) AS output_tokens, \
             COUNT(DISTINCT CASE WHEN ce.billing_type = 'metered_api' THEN ce.heartbeat_run_id END) AS api_runs, \
             COUNT(DISTINCT CASE WHEN ce.billing_type IN ('subscription_included', 'subscription_overage') THEN ce.heartbeat_run_id END) AS sub_runs, \
             COALESCE(SUM(ce.amount_sub_cents), 0) AS amount \
             FROM cost_events ce \
             WHERE ce.company_id = ? AND (? IS NULL OR ce.occurred_at >= ?) AND (? IS NULL OR ce.occurred_at <= ?) \
             GROUP BY ce.provider, ce.biller, ce.billing_type, ce.model \
             ORDER BY amount DESC, ce.provider ASC, ce.biller ASC, ce.billing_type ASC, ce.model ASC",
        )
        .bind(company_id.to_string())
        .bind(from.clone())
        .bind(from)
        .bind(to.clone())
        .bind(to)
        .fetch_all(&self.pool)
        .await?;
        let mut out = Vec::with_capacity(rows.len());
        for row in &rows {
            let amount = int(row, "amount")?;
            out.push(serde_json::json!({
                "provider": text(row, "provider")?,
                "biller": text(row, "biller")?,
                "billingType": text(row, "billing_type")?,
                "model": text(row, "model")?,
                "eventCount": int(row, "event_count")?,
                "estimatedEventCount": int(row, "estimated_count")?,
                "unpricedEventCount": int(row, "unpriced_count")?,
                "inputTokens": int(row, "input_tokens")?,
                "cachedInputTokens": int(row, "cached_tokens")?,
                "outputTokens": int(row, "output_tokens")?,
                "apiRunCount": int(row, "api_runs")?,
                "subscriptionRunCount": int(row, "sub_runs")?,
                "amountSubCents": amount,
                "spendCentsExact": cost_exact_cents(amount),
                "spendCents": cost_spend_cents(amount),
            }));
        }
        Ok(out)
    }

    pub async fn costs_by_biller(
        &self,
        company_id: Uuid,
        from: Option<&str>,
        to: Option<&str>,
    ) -> StoreResult<Vec<Value>> {
        let (from, to) = cost_range_bounds(from, to)?;
        let rows = sqlx::query(
            "SELECT ce.biller AS biller, COUNT(*) AS event_count, \
             COALESCE(SUM(CASE WHEN ce.cost_status = 'estimated' THEN 1 ELSE 0 END), 0) AS estimated_count, \
             COALESCE(SUM(CASE WHEN ce.cost_status = 'unpriced' AND ce.billing_type <> 'subscription_included' THEN 1 ELSE 0 END), 0) AS unpriced_count, \
             COALESCE(SUM(CASE WHEN ce.receipt_hash IS NULL AND ce.provider = 'openai' \
             AND ce.model NOT LIKE 'openai/_%' \
             THEN CASE WHEN ce.input_tokens - ce.cached_input_tokens < 0 THEN 0 \
             ELSE ce.input_tokens - ce.cached_input_tokens END ELSE ce.input_tokens END), 0) AS input_tokens, \
             COALESCE(SUM(ce.cached_input_tokens), 0) AS cached_tokens, \
             COALESCE(SUM(ce.output_tokens), 0) AS output_tokens, \
             COUNT(DISTINCT CASE WHEN ce.billing_type = 'metered_api' THEN ce.heartbeat_run_id END) AS api_runs, \
             COUNT(DISTINCT CASE WHEN ce.billing_type IN ('subscription_included', 'subscription_overage') THEN ce.heartbeat_run_id END) AS sub_runs, \
             COUNT(DISTINCT ce.provider) AS provider_count, \
             COUNT(DISTINCT ce.model) AS model_count, \
             COALESCE(SUM(ce.amount_sub_cents), 0) AS amount \
             FROM cost_events ce \
             WHERE ce.company_id = ? AND (? IS NULL OR ce.occurred_at >= ?) AND (? IS NULL OR ce.occurred_at <= ?) \
             GROUP BY ce.biller ORDER BY amount DESC, ce.biller ASC",
        )
        .bind(company_id.to_string())
        .bind(from.clone())
        .bind(from)
        .bind(to.clone())
        .bind(to)
        .fetch_all(&self.pool)
        .await?;
        let mut out = Vec::with_capacity(rows.len());
        for row in &rows {
            let amount = int(row, "amount")?;
            out.push(serde_json::json!({
                "biller": text(row, "biller")?,
                "eventCount": int(row, "event_count")?,
                "estimatedEventCount": int(row, "estimated_count")?,
                "unpricedEventCount": int(row, "unpriced_count")?,
                "inputTokens": int(row, "input_tokens")?,
                "cachedInputTokens": int(row, "cached_tokens")?,
                "outputTokens": int(row, "output_tokens")?,
                "apiRunCount": int(row, "api_runs")?,
                "subscriptionRunCount": int(row, "sub_runs")?,
                "providerCount": int(row, "provider_count")?,
                "modelCount": int(row, "model_count")?,
                "amountSubCents": amount,
                "spendCentsExact": cost_exact_cents(amount),
                "spendCents": cost_spend_cents(amount),
            }));
        }
        Ok(out)
    }

    /// Direct `project_id` grouping only; the run→activity→issue
    /// fallback is deferred loud (contract section 8.3).
    pub async fn costs_by_project(
        &self,
        company_id: Uuid,
        from: Option<&str>,
        to: Option<&str>,
    ) -> StoreResult<Vec<Value>> {
        let (from, to) = cost_range_bounds(from, to)?;
        let rows = sqlx::query(
            "SELECT ce.project_id AS project_id, p.name AS project_name, COUNT(*) AS event_count, \
             COALESCE(SUM(CASE WHEN ce.cost_status = 'estimated' THEN 1 ELSE 0 END), 0) AS estimated_count, \
             COALESCE(SUM(CASE WHEN ce.cost_status = 'unpriced' AND ce.billing_type <> 'subscription_included' THEN 1 ELSE 0 END), 0) AS unpriced_count, \
             COALESCE(SUM(CASE WHEN ce.receipt_hash IS NULL AND ce.provider = 'openai' \
             AND ce.model NOT LIKE 'openai/_%' \
             THEN CASE WHEN ce.input_tokens - ce.cached_input_tokens < 0 THEN 0 \
             ELSE ce.input_tokens - ce.cached_input_tokens END ELSE ce.input_tokens END), 0) AS input_tokens, \
             COALESCE(SUM(ce.cached_input_tokens), 0) AS cached_tokens, \
             COALESCE(SUM(ce.output_tokens), 0) AS output_tokens, \
             COALESCE(SUM(ce.amount_sub_cents), 0) AS amount \
             FROM cost_events ce LEFT JOIN projects p ON p.id = ce.project_id AND p.company_id = ce.company_id \
             WHERE ce.company_id = ? AND (? IS NULL OR ce.occurred_at >= ?) AND (? IS NULL OR ce.occurred_at <= ?) \
             GROUP BY ce.project_id, p.name ORDER BY amount DESC, ce.project_id ASC",
        )
        .bind(company_id.to_string())
        .bind(from.clone())
        .bind(from)
        .bind(to.clone())
        .bind(to)
        .fetch_all(&self.pool)
        .await?;
        let mut out = Vec::with_capacity(rows.len());
        for row in &rows {
            let amount = int(row, "amount")?;
            out.push(serde_json::json!({
                "projectId": opt_text(row, "project_id")?,
                "projectName": opt_text(row, "project_name")?,
                "eventCount": int(row, "event_count")?,
                "estimatedEventCount": int(row, "estimated_count")?,
                "unpricedEventCount": int(row, "unpriced_count")?,
                "inputTokens": int(row, "input_tokens")?,
                "cachedInputTokens": int(row, "cached_tokens")?,
                "outputTokens": int(row, "output_tokens")?,
                "amountSubCents": amount,
                "spendCentsExact": cost_exact_cents(amount),
                "spendCents": cost_spend_cents(amount),
            }));
        }
        Ok(out)
    }

    /// Rolling-window spend per provider over the last 5h / 24h /
    /// 7d (upstream `windowSpend`; flattened in window order).
    pub async fn window_spend(&self, company_id: Uuid) -> StoreResult<Vec<Value>> {
        const WINDOWS: [(&str, i64); 3] = [("5h", 5), ("24h", 24), ("7d", 168)];
        let now_dt = now();
        let until = fmt_time(now_dt);
        let mut out = Vec::new();
        for (label, hours) in WINDOWS {
            let since = fmt_time(now_dt - time::Duration::hours(hours));
            let rows = sqlx::query(
                "SELECT ce.provider AS provider, \
                 CASE WHEN COUNT(DISTINCT ce.biller) = 1 THEN MIN(ce.biller) ELSE 'mixed' END AS biller, \
                 COALESCE(SUM(CASE WHEN ce.receipt_hash IS NULL AND ce.provider = 'openai' \
                 AND ce.model NOT LIKE 'openai/_%' \
                 THEN CASE WHEN ce.input_tokens - ce.cached_input_tokens < 0 THEN 0 \
                 ELSE ce.input_tokens - ce.cached_input_tokens END ELSE ce.input_tokens END), 0) AS input_tokens, \
                 COALESCE(SUM(ce.cached_input_tokens), 0) AS cached_tokens, \
                 COALESCE(SUM(ce.output_tokens), 0) AS output_tokens, \
                 COALESCE(SUM(ce.amount_sub_cents), 0) AS amount \
                 FROM cost_events ce \
                 WHERE ce.company_id = ? AND ce.occurred_at >= ? AND ce.occurred_at <= ? \
                 GROUP BY ce.provider ORDER BY amount DESC, ce.provider ASC",
            )
            .bind(company_id.to_string())
            .bind(&since)
            .bind(&until)
            .fetch_all(&self.pool)
            .await?;
            for row in &rows {
                let amount = int(row, "amount")?;
                out.push(serde_json::json!({
                    "provider": text(row, "provider")?,
                    "biller": text(row, "biller")?,
                    "window": label,
                    "windowHours": hours,
                    "inputTokens": int(row, "input_tokens")?,
                    "cachedInputTokens": int(row, "cached_tokens")?,
                    "outputTokens": int(row, "output_tokens")?,
                    "amountSubCents": amount,
                    "spendCentsExact": cost_exact_cents(amount),
                    "spendCents": cost_spend_cents(amount),
                }));
            }
        }
        Ok(out)
    }

    /// Direct issue charge sums only (no descendant rollup; the
    /// subtree summary stays deferred, contract section 8.3).
    pub async fn issue_cost_summary(&self, company_id: Uuid, issue_id: Uuid) -> StoreResult<Value> {
        let row = sqlx::query(
            "SELECT COUNT(*) AS event_count, \
             COALESCE(SUM(CASE WHEN receipt_hash IS NULL AND provider = 'openai' \
             AND model NOT LIKE 'openai/_%' \
             THEN CASE WHEN input_tokens - cached_input_tokens < 0 THEN 0 \
             ELSE input_tokens - cached_input_tokens END ELSE input_tokens END), 0) AS input_tokens, \
             COALESCE(SUM(cached_input_tokens), 0) AS cached_tokens, \
             COALESCE(SUM(output_tokens), 0) AS output_tokens, \
             COALESCE(SUM(amount_sub_cents), 0) AS amount \
             FROM cost_events \
             WHERE company_id = ? AND issue_id = ?",
        )
        .bind(company_id.to_string())
        .bind(issue_id.to_string())
        .fetch_one(&self.pool)
        .await?;
        let amount = int(&row, "amount")?;
        Ok(serde_json::json!({
            "issueId": issue_id.to_string(),
            "issueCount": 1,
            "includeDescendants": false,
            "eventCount": int(&row, "event_count")?,
            "inputTokens": int(&row, "input_tokens")?,
            "cachedInputTokens": int(&row, "cached_tokens")?,
            "outputTokens": int(&row, "output_tokens")?,
            "amountSubCents": amount,
            "spendCentsExact": cost_exact_cents(amount),
            "spendCents": cost_spend_cents(amount),
        }))
    }

    // -- activity & keys -----------------------------------------------------

    pub async fn log_activity(
        &self,
        company_id: Uuid,
        actor_type: &str,
        actor_id: &str,
        action: &str,
        entity_type: &str,
        entity_id: &str,
        agent_id: Option<Uuid>,
        run_id: Option<Uuid>,
        details: &Value,
    ) -> StoreResult<()> {
        sqlx::query(
            "INSERT INTO activity_log (id, company_id, actor_type, actor_id, action, entity_type, entity_id, agent_id, run_id, details, created_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(new_id().to_string())
        .bind(company_id.to_string())
        .bind(actor_type)
        .bind(actor_id)
        .bind(action)
        .bind(entity_type)
        .bind(entity_id)
        .bind(agent_id.map(|u| u.to_string()))
        .bind(run_id.map(|u| u.to_string()))
        .bind(paperclip_domain::redaction::redact_value(details).to_string())
        .bind(fmt_time(now()))
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    fn activity_value(row: &sqlx::any::AnyRow) -> StoreResult<Value> {
        // `runId` joins the projection (Phase 8 contract section 9,
        // S7 WS runId): the live payload reads it from here.
        // `details` stays unprojected as before. The walker applies
        // on read (S7) even though `log_activity` redacts on write.
        Ok(paperclip_domain::redaction::redact_value(
            &serde_json::json!({
                "id": text(row, "id")?,
                "actorType": text(row, "actor_type")?,
                "actorId": text(row, "actor_id")?,
                "action": text(row, "action")?,
                "entityType": text(row, "entity_type")?,
                "entityId": text(row, "entity_id")?,
                "agentId": opt_text(row, "agent_id")?,
                "runId": opt_text(row, "run_id")?,
                "createdAt": text(row, "created_at")?,
            }),
        ))
    }

    pub async fn list_activity(&self, company_id: Uuid, limit: i64) -> StoreResult<Vec<Value>> {
        let rows = sqlx::query(
            "SELECT id, actor_type, actor_id, action, entity_type, entity_id, agent_id, run_id, created_at \
             FROM activity_log WHERE company_id = ? ORDER BY created_at DESC, id DESC LIMIT ?",
        )
        .bind(company_id.to_string())
        .bind(limit)
        .fetch_all(&self.pool)
        .await?;
        rows.iter().map(Self::activity_value).collect()
    }

    /// Activity rows strictly after the `(created_at, id)` cursor,
    /// oldest first. Canonical fixed-width timestamps make the
    /// lexical tuple comparison chronological on both engines. With
    /// no cursor, returns the oldest rows first (up to `limit`).
    pub async fn list_activity_since(
        &self,
        company_id: Uuid,
        after: Option<&(String, String)>,
        limit: i64,
    ) -> StoreResult<Vec<Value>> {
        let rows = match after {
            Some((created_at, id)) => {
                sqlx::query(
                    "SELECT id, actor_type, actor_id, action, entity_type, entity_id, agent_id, run_id, created_at \
                     FROM activity_log WHERE company_id = ? AND (created_at, id) > (?, ?) \
                     ORDER BY created_at ASC, id ASC LIMIT ?",
                )
                .bind(company_id.to_string())
                .bind(created_at)
                .bind(id)
                .bind(limit)
                .fetch_all(&self.pool)
                .await?
            }
            None => {
                sqlx::query(
                    "SELECT id, actor_type, actor_id, action, entity_type, entity_id, agent_id, run_id, created_at \
                     FROM activity_log WHERE company_id = ? ORDER BY created_at ASC, id ASC LIMIT ?",
                )
                .bind(company_id.to_string())
                .bind(limit)
                .fetch_all(&self.pool)
                .await?
            }
        };
        rows.iter().map(Self::activity_value).collect()
    }

    pub async fn insert_agent_key(
        &self,
        agent_id: Uuid,
        company_id: Uuid,
        name: &str,
        key_hash: &str,
        responsible_user_id: &str,
    ) -> StoreResult<Uuid> {
        let id = new_id();
        sqlx::query(
            "INSERT INTO agent_api_keys (id, agent_id, company_id, name, key_hash, responsible_user_id, created_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(id.to_string())
        .bind(agent_id.to_string())
        .bind(company_id.to_string())
        .bind(name)
        .bind(key_hash)
        .bind(responsible_user_id)
        .bind(fmt_time(now()))
        .execute(&self.pool)
        .await?;
        Ok(id)
    }

    /// (agent_id, company_id, responsible_user_id) for a live key hash.
    pub async fn agent_by_key_hash(
        &self,
        key_hash: &str,
    ) -> StoreResult<Option<(Uuid, Uuid, String)>> {
        let row = sqlx::query(
            "SELECT agent_id, company_id, responsible_user_id FROM agent_api_keys \
             WHERE key_hash = ? AND revoked_at IS NULL AND (expires_at IS NULL OR expires_at > ?)",
        )
        .bind(key_hash)
        .bind(fmt_time(now()))
        .fetch_optional(&self.pool)
        .await?;
        match row {
            Some(row) => Ok(Some((
                parse_uuid("agent_id", &text(&row, "agent_id")?)?,
                parse_uuid("company_id", &text(&row, "company_id")?)?,
                text(&row, "responsible_user_id")?,
            ))),
            None => Ok(None),
        }
    }

    pub async fn revoke_agent_key(&self, key_id: Uuid) -> StoreResult<()> {
        sqlx::query("UPDATE agent_api_keys SET revoked_at = ? WHERE id = ?")
            .bind(fmt_time(now()))
            .bind(key_id.to_string())
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    // -- routines ------------------------------------------------------------

    pub async fn create_routine(
        &self,
        company_id: Uuid,
        title: &str,
        project_id: Option<Uuid>,
        goal_id: Option<Uuid>,
        assignee_agent_id: Option<Uuid>,
        priority: IssuePriority,
    ) -> StoreResult<Value> {
        let id = new_id();
        let stamp = fmt_time(now());
        sqlx::query(
            "INSERT INTO routines (id, company_id, title, project_id, goal_id, assignee_agent_id, priority, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(id.to_string())
        .bind(company_id.to_string())
        .bind(title)
        .bind(project_id.map(|u| u.to_string()))
        .bind(goal_id.map(|u| u.to_string()))
        .bind(assignee_agent_id.map(|u| u.to_string()))
        .bind(priority.as_str())
        .bind(&stamp)
        .bind(&stamp)
        .execute(&self.pool)
        .await?;
        self.get_routine(id).await
    }

    pub async fn get_routine(&self, id: Uuid) -> StoreResult<Value> {
        let row = sqlx::query("SELECT id,company_id,project_id,goal_id,parent_issue_id,title,description,assignee_agent_id,priority,status,concurrency_policy,catch_up_policy,activity_gate_policy,activity_gate_scope,origin_kind,origin_id,variables,env,latest_revision_number,created_by_agent_id,created_by_user_id,responsible_user_id,updated_by_agent_id,updated_by_user_id,last_triggered_at,last_enqueued_at,created_at,updated_at FROM routines WHERE id = ?")
            .bind(id.to_string())
            .fetch_optional(&self.pool)
            .await?
            .ok_or_else(|| StoreError::NotFound(format!("routine {id}")))?;
        Ok(serde_json::json!({
            "id": text(&row, "id")?,
            "companyId": text(&row, "company_id")?,
            "title": text(&row, "title")?,
            "status": text(&row, "status")?,
            "priority": text(&row, "priority")?,
            "projectId": opt_text(&row, "project_id")?,
            "goalId": opt_text(&row, "goal_id")?,
            "assigneeAgentId": opt_text(&row, "assignee_agent_id")?,
            "lastTriggeredAt": opt_text(&row, "last_triggered_at")?,
            "createdAt": text(&row, "created_at")?,
            "updatedAt": text(&row, "updated_at")?,
        }))
    }

    pub async fn list_routines(&self, company_id: Uuid) -> StoreResult<Vec<Value>> {
        let rows =
            sqlx::query("SELECT id FROM routines WHERE company_id = ? ORDER BY created_at, id")
                .bind(company_id.to_string())
                .fetch_all(&self.pool)
                .await?;
        let mut out = Vec::with_capacity(rows.len());
        for row in &rows {
            out.push(
                self.get_routine(parse_uuid("id", &text(row, "id")?)?)
                    .await?,
            );
        }
        Ok(out)
    }

    pub async fn set_routine_status(&self, id: Uuid, status: &str) -> StoreResult<Value> {
        sqlx::query("UPDATE routines SET status = ?, updated_at = ? WHERE id = ?")
            .bind(status)
            .bind(fmt_time(now()))
            .bind(id.to_string())
            .execute(&self.pool)
            .await?;
        self.get_routine(id).await
    }

    pub async fn create_routine_trigger(
        &self,
        company_id: Uuid,
        routine_id: Uuid,
        kind: &str,
        cron_expression: Option<&str>,
        timezone: Option<&str>,
        next_run_at: Option<OffsetDateTime>,
        public_id: Option<&str>,
    ) -> StoreResult<Uuid> {
        let id = new_id();
        let stamp = fmt_time(now());
        sqlx::query(
            "INSERT INTO routine_triggers (id, company_id, routine_id, kind, cron_expression, timezone, next_run_at, public_id, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(id.to_string())
        .bind(company_id.to_string())
        .bind(routine_id.to_string())
        .bind(kind)
        .bind(cron_expression)
        .bind(timezone)
        .bind(next_run_at.map(fmt_time))
        .bind(public_id)
        .bind(&stamp)
        .bind(&stamp)
        .execute(&self.pool)
        .await
        .map_err(|e| match e {
            sqlx::Error::Database(ref d) if d.is_unique_violation() => {
                StoreError::Conflict("public_id already exists".to_owned())
            }
            other => StoreError::Database(other),
        })?;
        Ok(id)
    }

    /// Enabled schedule triggers whose next fire time has arrived.
    pub async fn due_schedule_triggers(&self, now_text: &str) -> StoreResult<Vec<Value>> {
        let rows = sqlx::query(
            "SELECT id,company_id,routine_id,kind,label,enabled,archived,cron_expression,timezone,next_run_at,last_fired_at,public_id,signing_mode,last_result,setup_pending,secret_id,replay_window_sec,last_rotated_at,last_webhook_delivery,created_by_agent_id,created_by_user_id,updated_by_agent_id,updated_by_user_id,created_at,updated_at FROM routine_triggers WHERE enabled = 1 AND archived = 0 AND kind = 'schedule' \
             AND next_run_at IS NOT NULL AND next_run_at <= ? ORDER BY next_run_at, id",
        )
        .bind(now_text)
        .fetch_all(&self.pool)
        .await?;
        let mut out = Vec::with_capacity(rows.len());
        for row in &rows {
            out.push(serde_json::json!({
                "id": text(row, "id")?,
                "companyId": text(row, "company_id")?,
                "routineId": text(row, "routine_id")?,
                "kind": text(row, "kind")?,
                "cronExpression": opt_text(row, "cron_expression")?,
                "timezone": opt_text(row, "timezone")?,
                "nextRunAt": opt_text(row, "next_run_at")?,
            }));
        }
        Ok(out)
    }

    pub async fn mark_trigger_fired(
        &self,
        trigger_id: Uuid,
        next_run_at: Option<OffsetDateTime>,
        result: &str,
    ) -> StoreResult<()> {
        sqlx::query(
            "UPDATE routine_triggers SET last_fired_at = ?, next_run_at = ?, last_result = ?, updated_at = ? WHERE id = ?",
        )
        .bind(fmt_time(now()))
        .bind(next_run_at.map(fmt_time))
        .bind(result)
        .bind(fmt_time(now()))
        .bind(trigger_id.to_string())
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// CAS form of `mark_trigger_fired`: only fires when the trigger's
    /// current `next_run_at` still equals `expected_next_run_at_text`
    /// (another worker has not already claimed this slot). Returns
    /// whether the update landed.
    pub async fn mark_trigger_fired_cas(
        &self,
        trigger_id: Uuid,
        expected_next_run_at_text: &str,
        next_run_at: Option<OffsetDateTime>,
        result: &str,
    ) -> StoreResult<bool> {
        let result_row = sqlx::query(
            "UPDATE routine_triggers SET last_fired_at = ?, next_run_at = ?, last_result = ?, updated_at = ? WHERE id = ? AND next_run_at = ?",
        )
        .bind(fmt_time(now()))
        .bind(next_run_at.map(fmt_time))
        .bind(result)
        .bind(fmt_time(now()))
        .bind(trigger_id.to_string())
        .bind(expected_next_run_at_text)
        .execute(&self.pool)
        .await?;
        Ok(result_row.rows_affected() == 1)
    }

    pub async fn set_trigger_enabled(&self, trigger_id: Uuid, enabled: bool) -> StoreResult<()> {
        sqlx::query("UPDATE routine_triggers SET enabled = ?, updated_at = ? WHERE id = ?")
            .bind(enabled as i64)
            .bind(fmt_time(now()))
            .bind(trigger_id.to_string())
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub async fn trigger_by_public_id(&self, public_id: &str) -> StoreResult<Value> {
        let row = sqlx::query("SELECT id,company_id,routine_id,kind,label,enabled,archived,cron_expression,timezone,next_run_at,last_fired_at,public_id,signing_mode,last_result,setup_pending,secret_id,replay_window_sec,last_rotated_at,last_webhook_delivery,created_by_agent_id,created_by_user_id,updated_by_agent_id,updated_by_user_id,created_at,updated_at FROM routine_triggers WHERE public_id = ?")
            .bind(public_id)
            .fetch_optional(&self.pool)
            .await?
            .ok_or_else(|| {
                StoreError::NotFound(format!("routine trigger public_id {public_id}"))
            })?;
        Ok(serde_json::json!({
            "id": text(&row, "id")?,
            "companyId": text(&row, "company_id")?,
            "routineId": text(&row, "routine_id")?,
            "kind": text(&row, "kind")?,
            "enabled": int(&row, "enabled")? != 0,
            "archived": int(&row, "archived")? != 0,
            "signingMode": opt_text(&row, "signing_mode")?,
            // Webhook fire authentication inputs (Phase 8 contract
            // section 9): the secret reference and replay window the
            // public fire route verifies against. Server-side only.
            "secretId": opt_text(&row, "secret_id")?,
            "replayWindowSec": opt_int(&row, "replay_window_sec")?,
            "lastWebhookDelivery": opt_text(&row, "last_webhook_delivery")?,
        }))
    }

    /// Attach (or clear, with `None`) the HMAC secret reference,
    /// replay window, and signing mode a webhook trigger verifies
    /// fire requests against (Phase 8 contract section 9; mode
    /// extended Phase 9 contract section 2.5 — `None` clears the
    /// mode, and legacy NULL dispatches as timestamped HMAC).
    /// Unknown trigger → `NotFound`.
    pub async fn set_routine_trigger_webhook_secret(
        &self,
        trigger_id: Uuid,
        secret_id: Option<Uuid>,
        replay_window_sec: Option<i64>,
        signing_mode: Option<&str>,
    ) -> StoreResult<()> {
        let result = sqlx::query(
            "UPDATE routine_triggers SET secret_id = ?, replay_window_sec = ?, signing_mode = ?, updated_at = ? \
             WHERE id = ?",
        )
        .bind(secret_id.map(|id| id.to_string()))
        .bind(replay_window_sec)
        .bind(signing_mode)
        .bind(fmt_time(now()))
        .bind(trigger_id.to_string())
        .execute(&self.pool)
        .await?;
        if result.rows_affected() == 0 {
            return Err(StoreError::NotFound(format!(
                "routine trigger {trigger_id}"
            )));
        }
        Ok(())
    }

    /// Record the latest public-fire delivery receipt on the
    /// trigger row (Phase 9 contract section 6.3):
    /// `{status, receivedAt, test}` JSON. Unknown trigger →
    /// `NotFound`.
    pub async fn set_trigger_last_webhook_delivery(
        &self,
        trigger_id: Uuid,
        delivery: &Value,
    ) -> StoreResult<()> {
        let encoded = serde_json::to_string(delivery)
            .map_err(|e| StoreError::InvalidData("delivery".to_owned(), e.to_string()))?;
        let result = sqlx::query(
            "UPDATE routine_triggers SET last_webhook_delivery = ?, updated_at = ? WHERE id = ?",
        )
        .bind(&encoded)
        .bind(fmt_time(now()))
        .bind(trigger_id.to_string())
        .execute(&self.pool)
        .await?;
        if result.rows_affected() == 0 {
            return Err(StoreError::NotFound(format!(
                "routine trigger {trigger_id}"
            )));
        }
        Ok(())
    }

    pub async fn insert_routine_run(
        &self,
        company_id: Uuid,
        routine_id: Uuid,
        trigger_id: Option<Uuid>,
        source: &str,
        linked_issue_id: Option<Uuid>,
        status: &str,
        idempotency_key: Option<&str>,
    ) -> StoreResult<Uuid> {
        let id = new_id();
        let stamp = fmt_time(now());
        sqlx::query(
            "INSERT INTO routine_runs (id, company_id, routine_id, trigger_id, source, status, triggered_at, linked_issue_id, idempotency_key, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(id.to_string())
        .bind(company_id.to_string())
        .bind(routine_id.to_string())
        .bind(trigger_id.map(|u| u.to_string()))
        .bind(source)
        .bind(status)
        .bind(&stamp)
        .bind(linked_issue_id.map(|u| u.to_string()))
        .bind(idempotency_key)
        .bind(&stamp)
        .bind(&stamp)
        .execute(&self.pool)
        .await
        .map_err(|e| {
            constraint_conflict(
                e,
                "a routine run for this delivery already exists".to_owned(),
            )
        })?;
        sqlx::query(
            "UPDATE routines SET last_triggered_at = ?, last_enqueued_at = ?, updated_at = ? WHERE id = ?",
        )
        .bind(&stamp)
        .bind(&stamp)
        .bind(&stamp)
        .bind(routine_id.to_string())
        .execute(&self.pool)
        .await?;
        Ok(id)
    }

    pub async fn list_routine_runs(&self, routine_id: Uuid) -> StoreResult<Vec<Value>> {
        let rows = sqlx::query(
            "SELECT id, source, status, triggered_at, linked_issue_id, failure_reason FROM routine_runs \
             WHERE routine_id = ? ORDER BY created_at DESC, id DESC",
        )
        .bind(routine_id.to_string())
        .fetch_all(&self.pool)
        .await?;
        let mut out = Vec::with_capacity(rows.len());
        for row in &rows {
            out.push(serde_json::json!({
                "id": text(row, "id")?,
                "source": text(row, "source")?,
                "status": text(row, "status")?,
                "triggeredAt": text(row, "triggered_at")?,
                "linkedIssueId": opt_text(row, "linked_issue_id")?,
                "failureReason": opt_text(row, "failure_reason")?,
            }));
        }
        Ok(out)
    }

    // -- budget policies & incidents -----------------------------------------

    pub async fn upsert_budget_policy(
        &self,
        company_id: Uuid,
        scope_type: &str,
        scope_id: &str,
        window_kind: &str,
        amount_cents: i64,
        warn_percent: i64,
        hard_stop_enabled: bool,
    ) -> StoreResult<Value> {
        let id = new_id();
        let stamp = fmt_time(now());
        sqlx::query(
            "INSERT INTO budget_policies (id, company_id, scope_type, scope_id, window_kind, amount_cents, warn_percent, hard_stop_enabled, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?) \
             ON CONFLICT (company_id, scope_type, scope_id, metric, window_kind) DO UPDATE SET \
               amount_cents = excluded.amount_cents, warn_percent = excluded.warn_percent, \
               hard_stop_enabled = excluded.hard_stop_enabled, updated_at = excluded.updated_at",
        )
        .bind(id.to_string())
        .bind(company_id.to_string())
        .bind(scope_type)
        .bind(scope_id)
        .bind(window_kind)
        .bind(amount_cents)
        .bind(warn_percent)
        .bind(hard_stop_enabled as i64)
        .bind(&stamp)
        .bind(&stamp)
        .execute(&self.pool)
        .await?;
        let row = sqlx::query(
            "SELECT id,company_id,scope_type,scope_id,metric,window_kind,amount_cents,warn_percent,hard_stop_enabled,unpriced_usage_policy,notify_enabled,is_active,enforcement_version,created_by_user_id,updated_by_user_id,created_at,updated_at FROM budget_policies WHERE company_id = ? AND scope_type = ? AND scope_id = ? AND metric = 'billed_cents' AND window_kind = ?",
        )
        .bind(company_id.to_string())
        .bind(scope_type)
        .bind(scope_id)
        .bind(window_kind)
        .fetch_one(&self.pool)
        .await?;
        Ok(serde_json::json!({
            "id": text(&row, "id")?,
            "companyId": text(&row, "company_id")?,
            "scopeType": text(&row, "scope_type")?,
            "scopeId": text(&row, "scope_id")?,
            "windowKind": text(&row, "window_kind")?,
            "amountCents": int(&row, "amount_cents")?,
            "warnPercent": int(&row, "warn_percent")?,
            "hardStopEnabled": int(&row, "hard_stop_enabled")? != 0,
        }))
    }

    pub async fn list_budget_policies(&self, company_id: Uuid) -> StoreResult<Vec<Value>> {
        let rows = sqlx::query(
            "SELECT id,company_id,scope_type,scope_id,metric,window_kind,amount_cents,warn_percent,hard_stop_enabled,unpriced_usage_policy,notify_enabled,is_active,enforcement_version,created_by_user_id,updated_by_user_id,created_at,updated_at FROM budget_policies WHERE company_id = ? ORDER BY created_at, id",
        )
        .bind(company_id.to_string())
        .fetch_all(&self.pool)
        .await?;
        let mut out = Vec::with_capacity(rows.len());
        for row in &rows {
            out.push(serde_json::json!({
                "id": text(row, "id")?,
                "scopeType": text(row, "scope_type")?,
                "scopeId": text(row, "scope_id")?,
                "windowKind": text(row, "window_kind")?,
                "amountCents": int(row, "amount_cents")?,
                "hardStopEnabled": int(row, "hard_stop_enabled")? != 0,
                "isActive": int(row, "is_active")? != 0,
            }));
        }
        Ok(out)
    }

    /// Open an incident once per (policy, window, threshold): concurrent or
    /// repeated hard-stop evaluations return the existing open incident.
    pub async fn open_budget_incident(
        &self,
        company_id: Uuid,
        policy_id: Uuid,
        scope_type: &str,
        scope_id: &str,
        window_kind: &str,
        window_start: OffsetDateTime,
        window_end: OffsetDateTime,
        threshold_type: &str,
        amount_limit_cents: i64,
        amount_observed_sub_cents: i64,
        approval_id: Option<Uuid>,
    ) -> StoreResult<Uuid> {
        let id = new_id();
        let stamp = fmt_time(now());
        sqlx::query(
            "INSERT INTO budget_incidents (id, company_id, policy_id, scope_type, scope_id, metric, window_kind, \
             window_start, window_end, threshold_type, amount_limit, amount_observed_sub_cents, approval_id, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, 'billed_cents', ?, ?, ?, ?, ?, ?, ?, ?, ?) \
             ON CONFLICT (policy_id, window_start, threshold_type) WHERE status = 'open' DO NOTHING",
        )
        .bind(id.to_string())
        .bind(company_id.to_string())
        .bind(policy_id.to_string())
        .bind(scope_type)
        .bind(scope_id)
        .bind(window_kind)
        .bind(fmt_time(window_start))
        .bind(fmt_time(window_end))
        .bind(threshold_type)
        .bind(amount_limit_cents)
        .bind(amount_observed_sub_cents)
        .bind(approval_id.map(|u| u.to_string()))
        .bind(&stamp)
        .bind(&stamp)
        .execute(&self.pool)
        .await?;
        let row = sqlx::query(
            "SELECT id FROM budget_incidents WHERE policy_id = ? AND window_start = ? AND threshold_type = ? AND status = 'open'",
        )
        .bind(policy_id.to_string())
        .bind(fmt_time(window_start))
        .bind(threshold_type)
        .fetch_optional(&self.pool)
        .await?
        .ok_or_else(|| StoreError::NotFound("budget incident just opened".to_owned()))?;
        parse_uuid("id", &text(&row, "id")?)
    }

    /// Open incidents for a company, oldest first (Phase 9
    /// contract section 8.3). `approvalStatus` is the joined
    /// approval's status (`null` with no approval).
    pub async fn list_open_budget_incidents(&self, company_id: Uuid) -> StoreResult<Vec<Value>> {
        let rows = sqlx::query(
            "SELECT bi.id, bi.company_id, bi.policy_id, bi.scope_type, bi.scope_id, bi.metric, bi.window_kind, bi.window_start, bi.window_end, bi.threshold_type, bi.amount_limit, bi.amount_observed_sub_cents, bi.status, bi.approval_id, bi.resolved_at, bi.created_at, bi.updated_at, a.status AS approval_status FROM budget_incidents bi \
             LEFT JOIN approvals a ON a.id = bi.approval_id \
             WHERE bi.company_id = ? AND bi.status = 'open' \
             ORDER BY bi.created_at ASC, bi.id ASC",
        )
        .bind(company_id.to_string())
        .fetch_all(&self.pool)
        .await?;
        let mut out = Vec::with_capacity(rows.len());
        for row in &rows {
            out.push(budget_incident_from(row)?);
        }
        Ok(out)
    }

    /// Resolve one open incident (status flip only; approval and
    /// attention side-effects stay deferred, contract section
    /// 8.3). Absent or cross-company → `NotFound`; present but not
    /// open → `Conflict`.
    pub async fn resolve_budget_incident(
        &self,
        company_id: Uuid,
        incident_id: Uuid,
    ) -> StoreResult<Value> {
        let stamp = fmt_time(now());
        let result = sqlx::query(
            "UPDATE budget_incidents SET status = 'resolved', resolved_at = ?, updated_at = ? \
             WHERE id = ? AND company_id = ? AND status = 'open'",
        )
        .bind(&stamp)
        .bind(&stamp)
        .bind(incident_id.to_string())
        .bind(company_id.to_string())
        .execute(&self.pool)
        .await?;
        if result.rows_affected() == 0 {
            let existing =
                sqlx::query("SELECT status FROM budget_incidents WHERE id = ? AND company_id = ?")
                    .bind(incident_id.to_string())
                    .bind(company_id.to_string())
                    .fetch_optional(&self.pool)
                    .await?;
            return Err(match existing {
                Some(_) => {
                    StoreError::Conflict(format!("budget incident {incident_id} is not open"))
                }
                None => StoreError::NotFound(format!("budget incident {incident_id}")),
            });
        }
        let row = sqlx::query(
            "SELECT bi.id, bi.company_id, bi.policy_id, bi.scope_type, bi.scope_id, bi.metric, bi.window_kind, bi.window_start, bi.window_end, bi.threshold_type, bi.amount_limit, bi.amount_observed_sub_cents, bi.status, bi.approval_id, bi.resolved_at, bi.created_at, bi.updated_at, a.status AS approval_status FROM budget_incidents bi \
             LEFT JOIN approvals a ON a.id = bi.approval_id \
             WHERE bi.id = ? AND bi.company_id = ?",
        )
        .bind(incident_id.to_string())
        .bind(company_id.to_string())
        .fetch_one(&self.pool)
        .await?;
        budget_incident_from(&row)
    }

    /// Bounded overview (Phase 9 contract sections 2.5/8.3):
    /// policies and open incidents verbatim, plus paused-scope
    /// and pending-approval counts. Paused means the policy's
    /// scope record is currently paused (agent `status='paused'`;
    /// projects carry no pause substrate in Rust today, so that
    /// join reads zero until a writer exists — never invented).
    /// Budget enforcement evaluation itself stays deferred.
    pub async fn budget_overview(&self, company_id: Uuid) -> StoreResult<Value> {
        let company_text = company_id.to_string();
        let policies = self.list_budget_policies(company_id).await?;
        let active_incidents = self.list_open_budget_incidents(company_id).await?;
        let paused_agents = sqlx::query_scalar::<_, i64>(
            "SELECT COUNT(DISTINCT bp.scope_id) FROM budget_policies bp \
             JOIN agents a ON a.id = bp.scope_id AND a.company_id = bp.company_id \
             WHERE bp.company_id = ? AND bp.scope_type = 'agent' AND a.status = 'paused'",
        )
        .bind(&company_text)
        .fetch_one(&self.pool)
        .await?;
        let paused_projects = sqlx::query_scalar::<_, i64>(
            "SELECT COUNT(DISTINCT bp.scope_id) FROM budget_policies bp \
             JOIN projects p ON p.id = bp.scope_id AND p.company_id = bp.company_id \
             WHERE bp.company_id = ? AND bp.scope_type = 'project' AND p.status = 'paused'",
        )
        .bind(&company_text)
        .fetch_one(&self.pool)
        .await?;
        let pending_approvals = sqlx::query_scalar::<_, i64>(
            "SELECT COUNT(*) FROM budget_incidents bi \
             JOIN approvals a ON a.id = bi.approval_id \
             WHERE bi.company_id = ? AND bi.status = 'open' AND a.status = 'pending'",
        )
        .bind(&company_text)
        .fetch_one(&self.pool)
        .await?;
        Ok(serde_json::json!({
            "companyId": company_text,
            "policies": policies,
            "activeIncidents": active_incidents,
            "pausedAgentCount": paused_agents,
            "pausedProjectCount": paused_projects,
            "pendingApprovalCount": pending_approvals,
        }))
    }
}

/// Fields an agent update may change. `None` leaves the column untouched.
#[derive(Default)]
pub struct AgentUpdate {
    pub name: Option<String>,
    pub title: Option<Option<String>>,
    pub role: Option<AgentRole>,
    pub status: Option<AgentStatus>,
    pub reports_to: Option<Option<Uuid>>,
    pub capabilities: Option<Option<String>>,
    pub adapter_config: Option<Value>,
    pub runtime_config: Option<Value>,
    pub budget_monthly_cents: Option<i64>,
}

/// Fields an issue update may change.
#[derive(Default)]
pub struct IssueUpdate {
    pub title: Option<String>,
    pub description: Option<Option<String>>,
    pub priority: Option<IssuePriority>,
    pub assignee_agent_id: Option<Option<Uuid>>,
    pub assignee_user_id: Option<Option<String>>,
}

impl Store {
    pub async fn update_company(
        &self,
        id: Uuid,
        name: Option<&str>,
        description: Option<Option<&str>>,
        status: Option<CompanyStatus>,
        budget_monthly_cents: Option<i64>,
        require_board_approval_for_new_agents: Option<bool>,
    ) -> StoreResult<Company> {
        let cur = self.get_company(id).await?;
        sqlx::query(
            "UPDATE companies SET name = ?, description = ?, status = ?, budget_monthly_cents = ?,              require_board_approval_for_new_agents = ?, updated_at = ? WHERE id = ?",
        )
        .bind(name.unwrap_or(&cur.name))
        .bind(description.unwrap_or(cur.description.as_deref()))
        .bind(status.unwrap_or(cur.status).as_str())
        .bind(budget_monthly_cents.unwrap_or(cur.budget_monthly_cents))
        .bind(
            require_board_approval_for_new_agents
                .unwrap_or(cur.require_board_approval_for_new_agents) as i64,
        )
        .bind(fmt_time(now()))
        .bind(id.to_string())
        .execute(&self.pool)
        .await?;
        self.get_company(id).await
    }

    pub async fn set_company_budget(&self, id: Uuid, monthly_cents: i64) -> StoreResult<Company> {
        self.update_company(id, None, None, None, Some(monthly_cents), None)
            .await
    }

    /// Archive is the Phase-1 company delete: children keep FK integrity
    /// (upstream hard-delete cascades are a Phase-2 portability feature).
    pub async fn archive_company(&self, id: Uuid) -> StoreResult<Company> {
        self.update_company(id, None, None, Some(CompanyStatus::Archived), None, None)
            .await
    }

    pub async fn update_agent(&self, id: Uuid, upd: AgentUpdate) -> StoreResult<Agent> {
        // Conflict (not InvalidData): API layers map InvalidData to 500,
        // while a negative budget is a client error (409).
        if let Some(budget) = upd.budget_monthly_cents
            && budget < 0
        {
            return Err(StoreError::Conflict(
                "budget_monthly_cents must not be negative".to_owned(),
            ));
        }
        let cur = self.get_agent(id).await?;
        sqlx::query(
            "UPDATE agents SET name = ?, title = ?, role = ?, status = ?, reports_to = ?,              capabilities = ?, adapter_config = ?, runtime_config = ?, budget_monthly_cents = ?, updated_at = ? WHERE id = ?",
        )
        .bind(upd.name.unwrap_or(cur.name.clone()))
        .bind(upd.title.unwrap_or(cur.title.clone()))
        .bind(upd.role.unwrap_or(cur.role).as_str())
        .bind(upd.status.unwrap_or(cur.status).as_str())
        .bind(upd.reports_to.unwrap_or(cur.reports_to).map(|u| u.to_string()))
        .bind(upd.capabilities.unwrap_or(cur.capabilities.clone()))
        .bind(upd.adapter_config.unwrap_or(cur.adapter_config.clone()).to_string())
        .bind(upd.runtime_config.unwrap_or(cur.runtime_config.clone()).to_string())
        .bind(upd.budget_monthly_cents.unwrap_or(cur.budget_monthly_cents))
        .bind(fmt_time(now()))
        .bind(id.to_string())
        .execute(&self.pool)
        .await?;
        self.get_agent(id).await
    }

    /// Terminate is the Phase-1 agent delete (FK-safe soft delete).
    pub async fn terminate_agent(&self, id: Uuid) -> StoreResult<Agent> {
        let agent = self
            .update_agent(
                id,
                AgentUpdate {
                    status: Some(AgentStatus::Terminated),
                    ..Default::default()
                },
            )
            .await?;
        // Termination revokes every live API key so a terminated agent
        // cannot authenticate again.
        sqlx::query(
            "UPDATE agent_api_keys SET revoked_at = ? WHERE agent_id = ? AND revoked_at IS NULL",
        )
        .bind(fmt_time(now()))
        .bind(id.to_string())
        .execute(&self.pool)
        .await?;
        Ok(agent)
    }

    pub async fn list_agent_keys(&self, agent_id: Uuid) -> StoreResult<Vec<Value>> {
        let rows = sqlx::query(
            "SELECT id, name, responsible_user_id, expires_at, last_used_at, revoked_at, created_at              FROM agent_api_keys WHERE agent_id = ? ORDER BY created_at, id",
        )
        .bind(agent_id.to_string())
        .fetch_all(&self.pool)
        .await?;
        let mut out = Vec::with_capacity(rows.len());
        for row in &rows {
            out.push(serde_json::json!({
                "id": text(row, "id")?,
                "name": text(row, "name")?,
                "responsibleUserId": text(row, "responsible_user_id")?,
                "expiresAt": opt_text(row, "expires_at")?,
                "lastUsedAt": opt_text(row, "last_used_at")?,
                "revokedAt": opt_text(row, "revoked_at")?,
                "createdAt": text(row, "created_at")?,
            }));
        }
        Ok(out)
    }

    /// Distinct agents with at least one queued run (dispatcher input).
    pub async fn agents_with_queued_runs(&self) -> StoreResult<Vec<Uuid>> {
        let rows = sqlx::query(
            "SELECT DISTINCT agent_id FROM heartbeat_runs WHERE status = 'queued' ORDER BY agent_id",
        )
        .fetch_all(&self.pool)
        .await?;
        let mut out = Vec::with_capacity(rows.len());
        for row in &rows {
            out.push(parse_uuid("agent_id", &text(row, "agent_id")?)?);
        }
        Ok(out)
    }

    pub async fn update_goal(
        &self,
        id: Uuid,
        title: Option<&str>,
        description: Option<Option<&str>>,
        status: Option<GoalStatus>,
        level: Option<GoalLevel>,
    ) -> StoreResult<Goal> {
        let cur = self.get_goal(id).await?;
        sqlx::query(
            "UPDATE goals SET title = ?, description = ?, status = ?, level = ?, updated_at = ? WHERE id = ?",
        )
        .bind(title.unwrap_or(&cur.title))
        .bind(description.unwrap_or(cur.description.as_deref()))
        .bind(status.unwrap_or(cur.status).as_str())
        .bind(level.unwrap_or(cur.level).as_str())
        .bind(fmt_time(now()))
        .bind(id.to_string())
        .execute(&self.pool)
        .await?;
        self.get_goal(id).await
    }

    /// Soft delete: goals cancel rather than vanish under project FKs.
    pub async fn delete_goal(&self, id: Uuid) -> StoreResult<Goal> {
        self.update_goal(id, None, None, Some(GoalStatus::Cancelled), None)
            .await
    }

    pub async fn update_project(
        &self,
        id: Uuid,
        name: Option<&str>,
        description: Option<Option<&str>>,
        status: Option<ProjectStatus>,
        goal_id: Option<Option<Uuid>>,
        lead_agent_id: Option<Option<Uuid>>,
    ) -> StoreResult<Project> {
        let cur = self.get_project(id).await?;
        sqlx::query(
            "UPDATE projects SET name = ?, description = ?, status = ?, goal_id = ?, lead_agent_id = ?, updated_at = ? WHERE id = ?",
        )
        .bind(name.unwrap_or(&cur.name))
        .bind(description.unwrap_or(cur.description.as_deref()))
        .bind(status.unwrap_or(cur.status).as_str())
        .bind(goal_id.unwrap_or(cur.goal_id).map(|u| u.to_string()))
        .bind(lead_agent_id.unwrap_or(cur.lead_agent_id).map(|u| u.to_string()))
        .bind(fmt_time(now()))
        .bind(id.to_string())
        .execute(&self.pool)
        .await?;
        self.get_project(id).await
    }

    /// Soft delete via archived_at (upstream archives; hard delete later).
    pub async fn delete_project(&self, id: Uuid) -> StoreResult<Project> {
        sqlx::query("UPDATE projects SET archived_at = ?, updated_at = ? WHERE id = ?")
            .bind(fmt_time(now()))
            .bind(fmt_time(now()))
            .bind(id.to_string())
            .execute(&self.pool)
            .await?;
        self.get_project(id).await
    }

    pub async fn update_issue(&self, id: Uuid, upd: IssueUpdate) -> StoreResult<Issue> {
        let cur = self.get_issue(id).await?;
        let assignee_agent = upd.assignee_agent_id.unwrap_or(cur.assignee_agent_id);
        let assignee_user = upd
            .assignee_user_id
            .unwrap_or_else(|| cur.assignee_user_id.clone());
        if assignee_agent.is_some() && assignee_user.is_some() {
            return Err(StoreError::Conflict(
                "issue can only have one assignee".to_owned(),
            ));
        }
        sqlx::query(
            "UPDATE issues SET title = ?, description = ?, priority = ?, assignee_agent_id = ?,              assignee_user_id = ?, updated_at = ? WHERE id = ?",
        )
        .bind(upd.title.unwrap_or(cur.title.clone()))
        .bind(upd.description.unwrap_or(cur.description.clone()))
        .bind(upd.priority.unwrap_or(cur.priority).as_str())
        .bind(assignee_agent.map(|u| u.to_string()))
        .bind(assignee_user)
        .bind(fmt_time(now()))
        .bind(id.to_string())
        .execute(&self.pool)
        .await?;
        self.get_issue(id).await
    }

    pub async fn delete_issue(&self, id: Uuid) -> StoreResult<()> {
        let res = sqlx::query("DELETE FROM issues WHERE id = ?")
            .bind(id.to_string())
            .execute(&self.pool)
            .await?;
        if res.rows_affected() == 0 {
            return Err(StoreError::NotFound(format!("issue {id}")));
        }
        Ok(())
    }

    pub async fn soft_delete_comment(
        &self,
        id: Uuid,
        deleted_by_agent_id: Option<Uuid>,
        deleted_by_user_id: Option<&str>,
    ) -> StoreResult<()> {
        sqlx::query(
            "UPDATE issue_comments SET deleted_at = ?, deleted_by_type = ?, deleted_by_agent_id = ?,              deleted_by_user_id = ?, updated_at = ? WHERE id = ? AND deleted_at IS NULL",
        )
        .bind(fmt_time(now()))
        .bind(if deleted_by_agent_id.is_some() { "agent" } else { "user" })
        .bind(deleted_by_agent_id.map(|u| u.to_string()))
        .bind(deleted_by_user_id)
        .bind(fmt_time(now()))
        .bind(id.to_string())
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Board cancel: terminal settle with a cancellation error (CAS inside
    /// settle_run refuses already-terminal runs as Conflict).
    pub async fn cancel_run(&self, run_id: Uuid) -> StoreResult<HeartbeatRun> {
        self.settle_run(
            run_id,
            HeartbeatRunStatus::Cancelled,
            None,
            None,
            Some("cancelled by board"),
            None,
            None,
            None,
            None,
            None,
        )
        .await
    }
}

/// A board user (row of `"user"`). Db-local: the domain crate has no
/// user type. `password_hash` is deliberately NOT a field — it is only
/// ever read through `get_user_password_hash_by_email`, so this struct
/// is safe to serialize onto the wire as-is.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct User {
    pub id: Uuid,
    pub name: String,
    pub email: String,
    pub email_verified: bool,
    pub image: Option<String>,
    pub is_instance_admin: bool,
    #[serde(with = "paperclip_domain::rfc3339")]
    pub created_at: OffsetDateTime,
    #[serde(with = "paperclip_domain::rfc3339")]
    pub updated_at: OffsetDateTime,
}

/// A company secret row. Contains `ciphertext` — deliberately no
/// `Serialize` derive, so API layers must pick safe fields explicitly
/// and can never leak the ciphertext by serializing this struct.
#[derive(Debug, Clone, PartialEq)]
pub struct SecretRow {
    pub id: Uuid,
    pub company_id: Uuid,
    pub name: String,
    pub scope: String,
    pub ciphertext: String,
    pub version: i64,
    pub created_by_user_id: Option<String>,
    // Phase 12 S3 widening (migration 0036). `key` backfills to
    // `name` for pre-0036 rows; providers stay `local_encrypted`.
    pub key: String,
    pub provider: String,
    pub status: String,
    pub managed_mode: String,
    pub external_ref: Option<String>,
    pub provider_config_id: Option<String>,
    pub description: Option<String>,
    pub owner_user_id: Option<String>,
    pub user_secret_definition_id: Option<String>,
    pub owner_agent_id: Option<String>,
    pub owner_project_id: Option<String>,
    pub owner_plugin_id: Option<String>,
    pub last_resolved_at: Option<OffsetDateTime>,
    pub last_rotated_at: Option<OffsetDateTime>,
    pub deleted_at: Option<OffsetDateTime>,
    pub created_at: OffsetDateTime,
    pub updated_at: OffsetDateTime,
}

/// Parameters for `create_secret_wide` (Phase 12 S3). `key: None`
/// mirrors `name`; `provider: None` means `local_encrypted`.
/// `value_sha256` / `fingerprint_sha256` are caller-computed
/// from the plaintext (the store never sees plaintext).
pub struct NewSecret {
    pub company_id: Uuid,
    pub name: String,
    pub key: Option<String>,
    pub scope: String,
    pub ciphertext: String,
    pub created_by_user_id: Option<String>,
    pub provider: Option<String>,
    pub description: Option<String>,
    pub external_ref: Option<String>,
    pub provider_config_id: Option<String>,
    pub owner_user_id: Option<String>,
    pub user_secret_definition_id: Option<String>,
    pub owner_agent_id: Option<String>,
    pub owner_project_id: Option<String>,
    pub owner_plugin_id: Option<String>,
    pub value_sha256: String,
    pub fingerprint_sha256: String,
}

/// Parameters for `record_secret_access_event` (Phase 16 X2,
/// migration 0042). Field types are pinned by the contract
/// (section 5.2 pin 1): ids the store generates or receives
/// as `Uuid` where the column is a real FK target in this
/// schema; `user_secret_definition_id` stays `String`
/// (definitions are addressed by their TEXT id). The store
/// stamps `created_at` itself (`fmt_time(now())`); callers
/// never supply it, and never put a plaintext value,
/// ciphertext, fingerprint, or raw error string in any field.
pub struct NewSecretAccessEvent {
    pub company_id: Uuid,
    pub secret_id: Option<Uuid>,
    pub user_secret_definition_id: Option<String>,
    pub secret_scope: String,
    pub version: Option<i64>,
    pub provider: String,
    pub responsible_user_id: Option<String>,
    pub credential_owner_user_id: Option<String>,
    pub credential_subject_type: Option<String>,
    pub credential_subject_id: Option<String>,
    pub actor_type: String,
    pub actor_id: Option<String>,
    pub consumer_type: String,
    pub consumer_id: String,
    pub config_path: Option<String>,
    pub issue_id: Option<Uuid>,
    pub heartbeat_run_id: Option<Uuid>,
    pub plugin_id: Option<String>,
    pub outcome: String,
    pub error_code: Option<String>,
}

/// One company secret-proposal row (Phase 17 Y2, migration
/// 0043). Contains `value_ciphertext` — deliberately no
/// `Serialize` derive (cf. `SecretRow`): API layers project
/// explicitly via `secret_proposal_from` plus their own
/// enrichment and can never leak the ciphertext. The
/// ancestor snapshots are JSON-array TEXT of agent id
/// strings (or `None`). Timestamps are `OffsetDateTime`
/// (stored RFC3339 TEXT via `fmt_time` on write).
#[derive(Debug, Clone, PartialEq)]
pub struct SecretProposalRow {
    pub id: Uuid,
    pub company_id: Uuid,
    pub kind: String,
    pub status: String,
    pub proposed_name: Option<String>,
    pub proposed_key: Option<String>,
    pub proposed_description: Option<String>,
    pub justification: String,
    pub value_ciphertext: Option<String>,
    pub value_fingerprint_sha256: Option<String>,
    pub value_length: Option<i64>,
    pub secret_id: Option<Uuid>,
    pub secret_proposal_id: Option<Uuid>,
    pub target_type: Option<String>,
    pub target_id: Option<Uuid>,
    pub config_path: Option<String>,
    pub projection_class: String,
    pub binding_target_policy_snapshot: Option<String>,
    pub proposer_ancestor_ids_snapshot: Option<String>,
    pub target_ancestor_ids_snapshot: Option<String>,
    pub proposed_by_agent_id: Uuid,
    pub origin_issue_id: Option<Uuid>,
    pub origin_run_id: Uuid,
    pub interaction_id: Option<Uuid>,
    pub resolved_by_user_id: Option<String>,
    pub resolved_at: Option<OffsetDateTime>,
    pub resolution_reason: Option<String>,
    pub created_secret_id: Option<Uuid>,
    pub applied_binding_config_path: Option<String>,
    pub ciphertext_scrubbed_at: Option<OffsetDateTime>,
    pub expires_at: OffsetDateTime,
    pub created_at: OffsetDateTime,
    pub updated_at: OffsetDateTime,
}

/// Parameters for `create_secret_proposal` (Phase 17 Y2,
/// migration 0043): mirrors the table columns minus `id`
/// (store-generated). The caller supplies the `created_at` /
/// `updated_at` / `expires_at` stamps (the store stamps
/// nothing itself on create) and the initial `status` /
/// `projection_class` (`pending` / `unclassified` for new
/// proposals); resolved/ciphertext-scrub fields are `None`
/// at create. `value_ciphertext` is the provider envelope
/// string (plaintext never enters the store). The ancestor
/// snapshot fields are JSON-array TEXT of agent id strings.
pub struct NewSecretProposal {
    pub company_id: Uuid,
    pub kind: String,
    pub status: String,
    pub proposed_name: Option<String>,
    pub proposed_key: Option<String>,
    pub proposed_description: Option<String>,
    pub justification: String,
    pub value_ciphertext: Option<String>,
    pub value_fingerprint_sha256: Option<String>,
    pub value_length: Option<i64>,
    pub secret_id: Option<Uuid>,
    pub secret_proposal_id: Option<Uuid>,
    pub target_type: Option<String>,
    pub target_id: Option<Uuid>,
    pub config_path: Option<String>,
    pub projection_class: String,
    pub binding_target_policy_snapshot: Option<String>,
    pub proposer_ancestor_ids_snapshot: Option<String>,
    pub target_ancestor_ids_snapshot: Option<String>,
    pub proposed_by_agent_id: Uuid,
    pub origin_issue_id: Option<Uuid>,
    pub origin_run_id: Uuid,
    pub interaction_id: Option<Uuid>,
    pub resolved_by_user_id: Option<String>,
    pub resolved_at: Option<OffsetDateTime>,
    pub resolution_reason: Option<String>,
    pub created_secret_id: Option<Uuid>,
    pub applied_binding_config_path: Option<String>,
    pub ciphertext_scrubbed_at: Option<OffsetDateTime>,
    pub expires_at: OffsetDateTime,
    pub created_at: OffsetDateTime,
    pub updated_at: OffsetDateTime,
}

fn user_from(row: &sqlx::any::AnyRow) -> StoreResult<User> {
    Ok(User {
        id: parse_uuid("id", &text(row, "id")?)?,
        name: text(row, "name")?,
        email: text(row, "email")?,
        email_verified: int(row, "email_verified")? != 0,
        image: opt_text(row, "image")?,
        is_instance_admin: int(row, "is_instance_admin")? != 0,
        created_at: parse_time("created_at", &text(row, "created_at")?)?,
        updated_at: parse_time("updated_at", &text(row, "updated_at")?)?,
    })
}

fn secret_from(row: &sqlx::any::AnyRow) -> StoreResult<SecretRow> {
    Ok(SecretRow {
        id: parse_uuid("id", &text(row, "id")?)?,
        company_id: parse_uuid("company_id", &text(row, "company_id")?)?,
        name: text(row, "name")?,
        scope: text(row, "scope")?,
        ciphertext: text(row, "ciphertext")?,
        version: int(row, "version")?,
        created_by_user_id: opt_text(row, "created_by_user_id")?,
        key: text(row, "key")?,
        provider: text(row, "provider")?,
        status: text(row, "status")?,
        managed_mode: text(row, "managed_mode")?,
        external_ref: opt_text(row, "external_ref")?,
        provider_config_id: opt_text(row, "provider_config_id")?,
        description: opt_text(row, "description")?,
        owner_user_id: opt_text(row, "owner_user_id")?,
        user_secret_definition_id: opt_text(row, "user_secret_definition_id")?,
        owner_agent_id: opt_text(row, "owner_agent_id")?,
        owner_project_id: opt_text(row, "owner_project_id")?,
        owner_plugin_id: opt_text(row, "owner_plugin_id")?,
        last_resolved_at: opt_time(row, "last_resolved_at")?,
        last_rotated_at: opt_time(row, "last_rotated_at")?,
        deleted_at: opt_time(row, "deleted_at")?,
        created_at: parse_time("created_at", &text(row, "created_at")?)?,
        updated_at: parse_time("updated_at", &text(row, "updated_at")?)?,
    })
}

fn secret_version_from(row: &sqlx::any::AnyRow) -> StoreResult<Value> {
    // Projection never carries `material` (it holds ciphertext).
    Ok(serde_json::json!({
        "id": text(row, "id")?,
        "secretId": text(row, "secret_id")?,
        "version": int(row, "version")?,
        "valueSha256": text(row, "value_sha256")?,
        "providerVersionRef": opt_text(row, "provider_version_ref")?,
        "status": text(row, "status")?,
        "fingerprintSha256": text(row, "fingerprint_sha256")?,
        "rotationJobId": opt_text(row, "rotation_job_id")?,
        "createdByAgentId": opt_text(row, "created_by_agent_id")?,
        "createdByUserId": opt_text(row, "created_by_user_id")?,
        "createdAt": text(row, "created_at")?,
        "revokedAt": opt_text(row, "revoked_at")?,
    }))
}

/// One company secret-provider-config row (Phase 13 T1,
/// migration 0038). `config` / `health_details` are parsed
/// JSON payloads (strict: bad stored text -> `InvalidJson`).
/// No `Serialize` derive (house row rule); lanes project
/// explicitly.
#[derive(Debug, Clone, PartialEq)]
pub struct ProviderConfigRow {
    pub id: Uuid,
    pub company_id: Uuid,
    pub provider: String,
    pub display_name: String,
    pub status: String,
    pub is_default: bool,
    pub config: Value,
    pub health_status: Option<String>,
    pub health_checked_at: Option<OffsetDateTime>,
    pub health_message: Option<String>,
    pub health_details: Option<Value>,
    pub disabled_at: Option<OffsetDateTime>,
    pub created_by_agent_id: Option<String>,
    pub created_by_user_id: Option<String>,
    pub created_at: OffsetDateTime,
    pub updated_at: OffsetDateTime,
}

/// Parameters for `create_provider_config` (Phase 13 T1).
/// `status: None` means `ready`; `config` is stored as given
/// (route lanes pass validated per-provider objects).
pub struct NewProviderConfig {
    pub company_id: Uuid,
    pub provider: String,
    pub display_name: String,
    pub status: Option<String>,
    pub is_default: bool,
    pub config: Value,
    pub created_by_agent_id: Option<String>,
    pub created_by_user_id: Option<String>,
}

/// One user-secret-definition row (Phase 13 T2, migration
/// 0039). Soft-deleted rows carry `deleted_at` + tombstone
/// key and read back only through the delete op's return.
#[derive(Debug, Clone, PartialEq)]
pub struct UserSecretDefinitionRow {
    pub id: Uuid,
    pub company_id: Uuid,
    pub key: String,
    pub name: String,
    pub description: Option<String>,
    pub status: String,
    pub provider: String,
    pub managed_mode: String,
    pub provider_config_id: Option<String>,
    pub provider_metadata: Option<Value>,
    pub usage_guidance: Option<String>,
    pub created_by_agent_id: Option<String>,
    pub created_by_user_id: Option<String>,
    pub updated_by_agent_id: Option<String>,
    pub updated_by_user_id: Option<String>,
    pub deleted_at: Option<OffsetDateTime>,
    pub created_at: OffsetDateTime,
    pub updated_at: OffsetDateTime,
}

/// One user-secret-declaration row (Phase 21 C1,
/// migration 0045). `required` / `allow_missing_override`
/// are the 0045 INTEGER flags read as bools.
#[derive(Debug, Clone, PartialEq)]
pub struct UserSecretDeclarationRow {
    pub id: Uuid,
    pub company_id: Uuid,
    pub user_secret_definition_id: Uuid,
    pub target_type: String,
    pub target_id: String,
    pub config_path: String,
    pub env_key: String,
    pub version_selector: String,
    pub required: bool,
    pub allow_missing_override: bool,
    pub label: Option<String>,
    pub created_at: OffsetDateTime,
    pub updated_at: OffsetDateTime,
}

/// One ref for `sync_user_secret_declarations_for_target`
/// (Phase 21 C1): the definition id is already resolved
/// store-side (upstream resolves `definitionKey` before
/// the sync); `version_selector`/`required`/
/// `allow_missing_override`/`label` `None` take the
/// upstream defaults (`latest` / true / false / NULL).
pub struct UserSecretDeclarationRef {
    pub definition_id: Uuid,
    pub config_path: String,
    pub env_key: String,
    pub version_selector: Option<String>,
    pub required: Option<bool>,
    pub allow_missing_override: Option<bool>,
    pub label: Option<String>,
}

fn user_secret_declaration_from(row: &sqlx::any::AnyRow) -> StoreResult<UserSecretDeclarationRow> {
    Ok(UserSecretDeclarationRow {
        id: parse_uuid("id", &text(row, "id")?)?,
        company_id: parse_uuid("company_id", &text(row, "company_id")?)?,
        user_secret_definition_id: parse_uuid(
            "user_secret_definition_id",
            &text(row, "user_secret_definition_id")?,
        )?,
        target_type: text(row, "target_type")?,
        target_id: text(row, "target_id")?,
        config_path: text(row, "config_path")?,
        env_key: text(row, "env_key")?,
        version_selector: text(row, "version_selector")?,
        required: int(row, "required")? != 0,
        allow_missing_override: int(row, "allow_missing_override")? != 0,
        label: opt_text(row, "label")?,
        created_at: parse_time("created_at", &text(row, "created_at")?)?,
        updated_at: parse_time("updated_at", &text(row, "updated_at")?)?,
    })
}

/// Parameters for `create_user_secret_definition` (Phase 13
/// T2). `status`/`provider`/`managed_mode` `None` take the
/// 0039 defaults (`active` / `local_encrypted` /
/// `paperclip_managed`).
pub struct NewUserSecretDefinition {
    pub company_id: Uuid,
    pub key: String,
    pub name: String,
    pub description: Option<String>,
    pub status: Option<String>,
    pub provider: Option<String>,
    pub managed_mode: Option<String>,
    pub provider_config_id: Option<String>,
    pub provider_metadata: Option<Value>,
    pub usage_guidance: Option<String>,
    pub created_by_agent_id: Option<String>,
    pub created_by_user_id: Option<String>,
}

/// Parameters for `create_cli_auth_challenge` (Phase 13 T4).
/// `secret_hash` / `pending_key_hash` are sha256 hex computed
/// by the route lane (the store never sees plaintext).
pub struct NewCliAuthChallenge {
    pub secret_hash: String,
    pub command: String,
    pub client_name: Option<String>,
    pub requested_access: String,
    pub challenge_kind: String,
    pub requested_agent_name: Option<String>,
    pub requested_agent_role: Option<String>,
    pub requested_company_id: Option<Uuid>,
    pub pending_key_hash: String,
    pub pending_key_name: String,
    pub expires_at: OffsetDateTime,
}

fn p13_invalid(what: &str, message: impl Into<String>) -> StoreError {
    StoreError::InvalidData(what.to_owned(), message.into())
}

/// Locked provider-config statuses (contract T1): `disabled`
/// and `coming_soon` can never hold or take the default.
fn p13_locked_status(status: &str) -> bool {
    status == "disabled" || status == "coming_soon"
}

fn provider_config_from(row: &sqlx::any::AnyRow) -> StoreResult<ProviderConfigRow> {
    Ok(ProviderConfigRow {
        id: parse_uuid("id", &text(row, "id")?)?,
        company_id: parse_uuid("company_id", &text(row, "company_id")?)?,
        provider: text(row, "provider")?,
        display_name: text(row, "display_name")?,
        status: text(row, "status")?,
        is_default: int(row, "is_default")? != 0,
        config: json_text(row, "config")?,
        health_status: opt_text(row, "health_status")?,
        health_checked_at: opt_time(row, "health_checked_at")?,
        health_message: opt_text(row, "health_message")?,
        health_details: opt_json(row, "health_details")?,
        disabled_at: opt_time(row, "disabled_at")?,
        created_by_agent_id: opt_text(row, "created_by_agent_id")?,
        created_by_user_id: opt_text(row, "created_by_user_id")?,
        created_at: parse_time("created_at", &text(row, "created_at")?)?,
        updated_at: parse_time("updated_at", &text(row, "updated_at")?)?,
    })
}

fn user_secret_definition_from(row: &sqlx::any::AnyRow) -> StoreResult<UserSecretDefinitionRow> {
    Ok(UserSecretDefinitionRow {
        id: parse_uuid("id", &text(row, "id")?)?,
        company_id: parse_uuid("company_id", &text(row, "company_id")?)?,
        key: text(row, "key")?,
        name: text(row, "name")?,
        description: opt_text(row, "description")?,
        status: text(row, "status")?,
        provider: text(row, "provider")?,
        managed_mode: text(row, "managed_mode")?,
        provider_config_id: opt_text(row, "provider_config_id")?,
        provider_metadata: opt_json(row, "provider_metadata")?,
        usage_guidance: opt_text(row, "usage_guidance")?,
        created_by_agent_id: opt_text(row, "created_by_agent_id")?,
        created_by_user_id: opt_text(row, "created_by_user_id")?,
        updated_by_agent_id: opt_text(row, "updated_by_agent_id")?,
        updated_by_user_id: opt_text(row, "updated_by_user_id")?,
        deleted_at: opt_time(row, "deleted_at")?,
        created_at: parse_time("created_at", &text(row, "created_at")?)?,
        updated_at: parse_time("updated_at", &text(row, "updated_at")?)?,
    })
}

fn cli_challenge_from(row: &sqlx::any::AnyRow) -> StoreResult<Value> {
    // Carries `secretHash` / `pendingKeyHash` for server-side
    // verification only — never serialize to the wire.
    Ok(serde_json::json!({
        "id": text(row, "id")?,
        "secretHash": text(row, "secret_hash")?,
        "command": text(row, "command")?,
        "clientName": opt_text(row, "client_name")?,
        "requestedAccess": text(row, "requested_access")?,
        "challengeKind": text(row, "challenge_kind")?,
        "requestedAgentName": opt_text(row, "requested_agent_name")?,
        "requestedAgentRole": opt_text(row, "requested_agent_role")?,
        "requestedCompanyId": opt_text(row, "requested_company_id")?,
        "pendingKeyHash": text(row, "pending_key_hash")?,
        "pendingKeyName": text(row, "pending_key_name")?,
        "approvedByUserId": opt_text(row, "approved_by_user_id")?,
        "boardApiKeyId": opt_text(row, "board_api_key_id")?,
        "approvedAgentId": opt_text(row, "approved_agent_id")?,
        "approvedAt": opt_text(row, "approved_at")?,
        "cancelledAt": opt_text(row, "cancelled_at")?,
        "expiresAt": text(row, "expires_at")?,
        "createdAt": text(row, "created_at")?,
        "updatedAt": text(row, "updated_at")?,
    }))
}

fn read_state_from(row: &sqlx::any::AnyRow) -> StoreResult<Value> {
    Ok(serde_json::json!({
        "id": text(row, "id")?,
        "companyId": text(row, "company_id")?,
        "issueId": text(row, "issue_id")?,
        "userId": text(row, "user_id")?,
        "lastReadAt": text(row, "last_read_at")?,
        "createdAt": text(row, "created_at")?,
        "updatedAt": text(row, "updated_at")?,
    }))
}

fn inbox_archive_from(row: &sqlx::any::AnyRow) -> StoreResult<Value> {
    Ok(serde_json::json!({
        "id": text(row, "id")?,
        "companyId": text(row, "company_id")?,
        "issueId": text(row, "issue_id")?,
        "userId": text(row, "user_id")?,
        "archivedByActorType": text(row, "archived_by_actor_type")?,
        "archivedByAgentId": opt_text(row, "archived_by_agent_id")?,
        "archivedByRunId": opt_text(row, "archived_by_run_id")?,
        "archivedAt": text(row, "archived_at")?,
        "createdAt": text(row, "created_at")?,
        "updatedAt": text(row, "updated_at")?,
    }))
}

fn issue_summary_from(row: &sqlx::any::AnyRow) -> StoreResult<Value> {
    Ok(serde_json::json!({
        "id": text(row, "id")?,
        "identifier": opt_text(row, "identifier")?,
        "title": text(row, "title")?,
        "status": text(row, "status")?,
        "priority": text(row, "priority")?,
        "assigneeAgentId": opt_text(row, "assignee_agent_id")?,
        "assigneeUserId": opt_text(row, "assignee_user_id")?,
    }))
}

fn comment_value_from(row: &sqlx::any::AnyRow) -> StoreResult<Value> {
    Ok(paperclip_domain::redaction::redact_value(
        &serde_json::json!({
            "id": text(row, "id")?,
            "companyId": text(row, "company_id")?,
            "issueId": text(row, "issue_id")?,
            "authorAgentId": opt_text(row, "author_agent_id")?,
            "authorUserId": opt_text(row, "author_user_id")?,
            "body": text(row, "body")?,
            "sourceTrust": opt_json_or_null(row, "source_trust")?,
            "authorType": opt_text(row, "author_type")?,
            "createdByRunId": opt_text(row, "created_by_run_id")?,
            "conversationSessionGeneration": opt_int(row, "conversation_session_generation")?,
            "onBehalfOfUserId": opt_text(row, "on_behalf_of_user_id")?,
            "createdAt": text(row, "created_at")?,
        }),
    ))
}

fn activity_value_with_details(row: &sqlx::any::AnyRow) -> StoreResult<Value> {
    // `activity_value` projection PLUS parsed details
    // (Phase 13 T3). `activity_value` itself is unchanged.
    Ok(paperclip_domain::redaction::redact_value(
        &serde_json::json!({
            "id": text(row, "id")?,
            "actorType": text(row, "actor_type")?,
            "actorId": text(row, "actor_id")?,
            "action": text(row, "action")?,
            "entityType": text(row, "entity_type")?,
            "entityId": text(row, "entity_id")?,
            "agentId": opt_text(row, "agent_id")?,
            "runId": opt_text(row, "run_id")?,
            "details": opt_json_or_null(row, "details")?,
            "createdAt": text(row, "created_at")?,
        }),
    ))
}

struct P13VerdictEntry {
    id: String,
    verdict: String,
    reason: String,
}

/// Parse + shape-check a verdicts request value (upstream
/// `submitIssueThreadInteractionVerdictsSchema` copied at
/// impl time): object with `verdicts` array, 1..=200
/// entries `{id (trimmed 1..=120), verdict
/// (approve|reject|defer), reason? (trimmed <= 4000,
/// null/absent = empty)}`, unique ids. Any violation ->
/// `InvalidData` (route 422).
fn p13_parse_verdicts(value: &Value) -> StoreResult<Vec<P13VerdictEntry>> {
    let items = value
        .get("verdicts")
        .and_then(Value::as_array)
        .ok_or_else(|| p13_invalid("verdicts", "verdicts must be an array"))?;
    if items.is_empty() || items.len() > 200 {
        return Err(p13_invalid(
            "verdicts",
            "verdicts must contain between 1 and 200 entries",
        ));
    }
    let mut seen: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let id_raw = item
            .get("id")
            .and_then(Value::as_str)
            .ok_or_else(|| p13_invalid("verdicts", "each verdict requires a string id"))?;
        let id = id_raw.trim().to_owned();
        if id.is_empty() || id.chars().count() > 120 {
            return Err(p13_invalid(
                "verdicts",
                "verdict id must be 1..=120 chars after trim",
            ));
        }
        if !seen.insert(id.clone()) {
            return Err(p13_invalid("verdicts", "verdict item ids must be unique"));
        }
        let verdict = item
            .get("verdict")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        if !matches!(verdict.as_str(), "approve" | "reject" | "defer") {
            return Err(p13_invalid(
                "verdicts",
                format!("unknown verdict value {verdict:?}"),
            ));
        }
        let reason = match item.get("reason") {
            None | Some(Value::Null) => String::new(),
            Some(Value::String(text)) => text.clone(),
            Some(_) => {
                return Err(p13_invalid(
                    "verdicts",
                    "verdict reason must be a string or null",
                ));
            }
        };
        if reason.trim().chars().count() > 4000 {
            return Err(p13_invalid(
                "verdicts",
                "verdict reason exceeds 4000 chars after trim",
            ));
        }
        out.push(P13VerdictEntry {
            id,
            verdict,
            reason,
        });
    }
    Ok(out)
}

// -- Phase 12 S2 access projections (migration 0035) -----------------
// Invite projections NEVER carry `token_hash` (hashed at rest;
// callers resolve by hash and act by id). Join-request
// projections carry `claimSecretHash` for server-side
// timing-safe comparison only — never for the wire (same rule
// as `get_board_claim`'s `codeHash`).

fn invite_from(row: &sqlx::any::AnyRow) -> StoreResult<Value> {
    Ok(serde_json::json!({
        "id": text(row, "id")?,
        "companyId": opt_text(row, "company_id")?,
        "inviteType": text(row, "invite_type")?,
        "allowedJoinTypes": text(row, "allowed_join_types")?,
        "defaultsPayload": opt_json_or_null(row, "defaults_payload")?,
        "expiresAt": text(row, "expires_at")?,
        "invitedByUserId": opt_text(row, "invited_by_user_id")?,
        "revokedAt": opt_text(row, "revoked_at")?,
        "acceptedAt": opt_text(row, "accepted_at")?,
        "createdAt": text(row, "created_at")?,
        "updatedAt": text(row, "updated_at")?,
    }))
}

fn join_request_from(row: &sqlx::any::AnyRow) -> StoreResult<Value> {
    Ok(serde_json::json!({
        "id": text(row, "id")?,
        "inviteId": text(row, "invite_id")?,
        "companyId": text(row, "company_id")?,
        "requestType": text(row, "request_type")?,
        "status": text(row, "status")?,
        "requestIp": text(row, "request_ip")?,
        "requestingUserId": opt_text(row, "requesting_user_id")?,
        "requestEmailSnapshot": opt_text(row, "request_email_snapshot")?,
        "agentName": opt_text(row, "agent_name")?,
        "adapterType": opt_text(row, "adapter_type")?,
        "capabilities": opt_text(row, "capabilities")?,
        "agentDefaultsPayload": opt_json_or_null(row, "agent_defaults_payload")?,
        "claimSecretHash": opt_text(row, "claim_secret_hash")?,
        "claimSecretExpiresAt": opt_text(row, "claim_secret_expires_at")?,
        "claimSecretConsumedAt": opt_text(row, "claim_secret_consumed_at")?,
        "createdAgentId": opt_text(row, "created_agent_id")?,
        "approvedByUserId": opt_text(row, "approved_by_user_id")?,
        "approvedAt": opt_text(row, "approved_at")?,
        "rejectedByUserId": opt_text(row, "rejected_by_user_id")?,
        "rejectedAt": opt_text(row, "rejected_at")?,
        "createdAt": text(row, "created_at")?,
        "updatedAt": text(row, "updated_at")?,
    }))
}

fn membership_from(row: &sqlx::any::AnyRow) -> StoreResult<Value> {
    Ok(serde_json::json!({
        "id": text(row, "id")?,
        "companyId": text(row, "company_id")?,
        "principalType": text(row, "principal_type")?,
        "principalId": text(row, "principal_id")?,
        "status": text(row, "status")?,
        "membershipRole": opt_text(row, "membership_role")?,
        "userName": opt_text(row, "user_name")?,
        "userEmail": opt_text(row, "user_email")?,
        "agentName": opt_text(row, "agent_name")?,
        "createdAt": text(row, "created_at")?,
        "updatedAt": text(row, "updated_at")?,
    }))
}

fn principal_grant_from(row: &sqlx::any::AnyRow) -> StoreResult<Value> {
    Ok(serde_json::json!({
        "id": text(row, "id")?,
        "companyId": text(row, "company_id")?,
        "principalType": text(row, "principal_type")?,
        "principalId": text(row, "principal_id")?,
        "permissionKey": text(row, "permission_key")?,
        "scope": opt_json_or_null(row, "scope")?,
        "grantedByUserId": opt_text(row, "granted_by_user_id")?,
        "createdAt": text(row, "created_at")?,
        "updatedAt": text(row, "updated_at")?,
    }))
}

fn board_key_from(row: &sqlx::any::AnyRow) -> StoreResult<Value> {
    // Never carries `key_hash`. `scopes` is the Rust flat JSON
    // list stored as TEXT; unparseable stored text surfaces as
    // the raw string rather than failing the listing.
    let scopes = match opt_text(row, "scopes")? {
        None => Value::Null,
        Some(raw) => serde_json::from_str(&raw).unwrap_or(Value::String(raw)),
    };
    Ok(serde_json::json!({
        "id": text(row, "id")?,
        "userId": text(row, "user_id")?,
        "companyId": opt_text(row, "company_id")?,
        "name": text(row, "name")?,
        "scopes": scopes,
        "lockedProfile": opt_text(row, "locked_profile")?,
        "lastUsedAt": opt_text(row, "last_used_at")?,
        "revokedAt": opt_text(row, "revoked_at")?,
        "expiresAt": opt_text(row, "expires_at")?,
        "createdAt": text(row, "created_at")?,
    }))
}

impl Store {
    // -- users & instance admin -------------------------------------------

    /// Create a user. The SELECT pre-check gives the common duplicate
    /// its Conflict fast; the 0005 `lower(email)` unique index is the
    /// race-safe backstop, mapped to the same Conflict shape below.
    pub async fn create_user(
        &self,
        name: &str,
        email: &str,
        password_hash: Option<&str>,
    ) -> StoreResult<User> {
        let existing = sqlx::query("SELECT id FROM \"user\" WHERE email = ?")
            .bind(email)
            .fetch_optional(&self.pool)
            .await?;
        if existing.is_some() {
            return Err(StoreError::Conflict(format!(
                "user with email {email} already exists"
            )));
        }
        let id = new_id();
        let stamp = fmt_time(now());
        sqlx::query(
            "INSERT INTO \"user\" (id, name, email, email_verified, image, password_hash, is_instance_admin, created_at, updated_at) \
             VALUES (?, ?, ?, 0, NULL, ?, 0, ?, ?)",
        )
        .bind(id.to_string())
        .bind(name)
        .bind(email)
        .bind(password_hash)
        .bind(&stamp)
        .bind(&stamp)
        .execute(&self.pool)
        .await
        .map_err(|e| match e {
            sqlx::Error::Database(ref d) if d.is_unique_violation() => {
                StoreError::Conflict(format!("user with email {email} already exists"))
            }
            other => StoreError::Database(other),
        })?;
        self.get_user(id).await
    }

    pub async fn get_user(&self, id: Uuid) -> StoreResult<User> {
        let row = sqlx::query("SELECT id,name,email,email_verified,image,created_at,updated_at,password_hash,is_instance_admin FROM \"user\" WHERE id = ?")
            .bind(id.to_string())
            .fetch_optional(&self.pool)
            .await?
            .ok_or_else(|| StoreError::NotFound(format!("user {id}")))?;
        user_from(&row)
    }

    pub async fn get_user_by_email(&self, email: &str) -> StoreResult<Option<User>> {
        let row = sqlx::query("SELECT id,name,email,email_verified,image,created_at,updated_at,password_hash,is_instance_admin FROM \"user\" WHERE email = ?")
            .bind(email)
            .fetch_optional(&self.pool)
            .await?;
        match row {
            Some(row) => Ok(Some(user_from(&row)?)),
            None => Ok(None),
        }
    }

    /// Stored password hash for an email (login verification only;
    /// `None` when the user is unknown or OAuth-only).
    pub async fn get_user_password_hash_by_email(
        &self,
        email: &str,
    ) -> StoreResult<Option<String>> {
        let row = sqlx::query("SELECT password_hash FROM \"user\" WHERE email = ?")
            .bind(email)
            .fetch_optional(&self.pool)
            .await?;
        match row {
            Some(row) => opt_text(&row, "password_hash"),
            None => Ok(None),
        }
    }

    /// `name: None` keeps the current name; `image: None` keeps the
    /// current image, `Some(None)` clears it.
    pub async fn update_user_profile(
        &self,
        id: Uuid,
        name: Option<&str>,
        image: Option<Option<&str>>,
    ) -> StoreResult<User> {
        let cur = self.get_user(id).await?;
        sqlx::query("UPDATE \"user\" SET name = ?, image = ?, updated_at = ? WHERE id = ?")
            .bind(name.unwrap_or(&cur.name))
            .bind(match image {
                None => cur.image.clone(),
                Some(inner) => inner.map(str::to_owned),
            })
            .bind(fmt_time(now()))
            .bind(id.to_string())
            .execute(&self.pool)
            .await?;
        self.get_user(id).await
    }

    pub async fn set_user_password_hash(&self, id: Uuid, password_hash: &str) -> StoreResult<()> {
        let res = sqlx::query("UPDATE \"user\" SET password_hash = ?, updated_at = ? WHERE id = ?")
            .bind(password_hash)
            .bind(fmt_time(now()))
            .bind(id.to_string())
            .execute(&self.pool)
            .await?;
        if res.rows_affected() == 0 {
            return Err(StoreError::NotFound(format!("user {id}")));
        }
        Ok(())
    }

    pub async fn count_instance_admins(&self) -> StoreResult<i64> {
        let row = sqlx::query("SELECT COUNT(*) AS total FROM \"user\" WHERE is_instance_admin = 1")
            .fetch_one(&self.pool)
            .await?;
        int(&row, "total")
    }

    /// Every user (`"user"` row) in the instance. Raw `sqlx::Error` by
    /// contract: callers in the auth lane map it themselves.
    pub async fn count_users(&self) -> Result<i64, sqlx::Error> {
        sqlx::query_scalar::<_, i64>("SELECT COUNT(*) AS total FROM \"user\"")
            .fetch_one(&self.pool)
            .await
    }

    /// Companies where this user holds an active `user` membership
    /// (the `company_memberships` rows the board-claim grant path
    /// writes), ordered by `company_id` for a deterministic result.
    pub async fn list_user_company_ids(&self, user_id: Uuid) -> Result<Vec<Uuid>, sqlx::Error> {
        let rows = sqlx::query_scalar::<_, String>(
            "SELECT company_id FROM company_memberships \
             WHERE principal_type = 'user' AND principal_id = ? AND status = 'active' \
             ORDER BY company_id",
        )
        .bind(user_id.to_string())
        .fetch_all(&self.pool)
        .await?;
        rows.iter()
            .map(|s| Uuid::parse_str(s).map_err(|e| sqlx::Error::Decode(Box::new(e))))
            .collect()
    }

    /// Atomically claim the first-admin slot: succeeds (true) only for
    /// the single user that transitions when no admin exists yet.
    pub async fn claim_first_admin(&self, user_id: Uuid) -> StoreResult<bool> {
        let res = sqlx::query(
            "UPDATE \"user\" SET is_instance_admin = 1, updated_at = ? WHERE id = ? \
             AND (SELECT COUNT(*) FROM \"user\" WHERE is_instance_admin = 1) = 0",
        )
        .bind(fmt_time(now()))
        .bind(user_id.to_string())
        .execute(&self.pool)
        .await;
        match res {
            Ok(res) => Ok(res.rows_affected() == 1),
            // Lost a concurrent claim race against the 0005 partial
            // unique index: another admin won, so this is a refusal,
            // not a failure. Every other error propagates.
            Err(sqlx::Error::Database(ref d)) if d.is_unique_violation() => Ok(false),
            Err(e) => Err(e.into()),
        }
    }

    // -- sessions ----------------------------------------------------------

    pub async fn create_session(
        &self,
        user_id: Uuid,
        token_hash: &str,
        expires_at: OffsetDateTime,
    ) -> StoreResult<Uuid> {
        let id = new_id();
        sqlx::query(
            "INSERT INTO sessions (id, user_id, token_hash, expires_at, created_at) \
             VALUES (?, ?, ?, ?, ?)",
        )
        .bind(id.to_string())
        .bind(user_id.to_string())
        .bind(token_hash)
        .bind(fmt_time(expires_at))
        .bind(fmt_time(now()))
        .execute(&self.pool)
        .await
        .map_err(|e| {
            constraint_conflict(
                e,
                "session token already exists or user does not exist".to_owned(),
            )
        })?;
        Ok(id)
    }

    /// (session_id, user, expires_at) for a live session token hash.
    /// Expired sessions read as `None`. A hit best-effort touches
    /// `last_used_at` (failure to touch never fails the lookup).
    pub async fn get_session_user(
        &self,
        token_hash: &str,
    ) -> StoreResult<Option<(Uuid, User, OffsetDateTime)>> {
        let row = sqlx::query(
            "SELECT id, user_id, expires_at FROM sessions \
             WHERE token_hash = ? AND expires_at > ?",
        )
        .bind(token_hash)
        .bind(fmt_time(now()))
        .fetch_optional(&self.pool)
        .await?;
        let Some(row) = row else { return Ok(None) };
        let session_id = parse_uuid("id", &text(&row, "id")?)?;
        let user_id = parse_uuid("user_id", &text(&row, "user_id")?)?;
        let expires_at = parse_time("expires_at", &text(&row, "expires_at")?)?;
        let _ = sqlx::query("UPDATE sessions SET last_used_at = ? WHERE id = ?")
            .bind(fmt_time(now()))
            .bind(session_id.to_string())
            .execute(&self.pool)
            .await;
        let user = match self.get_user(user_id).await {
            Ok(user) => user,
            Err(StoreError::NotFound(_)) => return Ok(None),
            Err(e) => return Err(e),
        };
        Ok(Some((session_id, user, expires_at)))
    }

    pub async fn delete_session(&self, token_hash: &str) -> StoreResult<()> {
        sqlx::query("DELETE FROM sessions WHERE token_hash = ?")
            .bind(token_hash)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub async fn delete_expired_sessions(&self) -> StoreResult<u64> {
        let res = sqlx::query("DELETE FROM sessions WHERE expires_at <= ?")
            .bind(fmt_time(now()))
            .execute(&self.pool)
            .await?;
        Ok(res.rows_affected())
    }

    // -- board claims & board keys -----------------------------------------

    pub async fn create_board_claim(
        &self,
        token_hash: &str,
        code_hash: &str,
        expires_at: OffsetDateTime,
    ) -> StoreResult<Uuid> {
        let id = new_id();
        sqlx::query(
            "INSERT INTO board_claims (id, token_hash, code_hash, expires_at, created_at) \
             VALUES (?, ?, ?, ?, ?)",
        )
        .bind(id.to_string())
        .bind(token_hash)
        .bind(code_hash)
        .bind(fmt_time(expires_at))
        .bind(fmt_time(now()))
        .execute(&self.pool)
        .await
        .map_err(|e| constraint_conflict(e, "board claim token already exists".to_owned()))?;
        Ok(id)
    }

    /// Claim row as JSON (`id`, `codeHash`, `expiresAt`, `usedAt`,
    /// `createdAt`) for server-side verification — `codeHash` is for
    /// comparing against a presented code, never for the wire. Rows
    /// are returned regardless of expiry; callers check `expiresAt`
    /// and `usedAt`.
    pub async fn get_board_claim(&self, token_hash: &str) -> StoreResult<Option<Value>> {
        let row = sqlx::query(
            "SELECT id, code_hash, expires_at, used_at, created_at, attempts FROM board_claims \
             WHERE token_hash = ?",
        )
        .bind(token_hash)
        .fetch_optional(&self.pool)
        .await?;
        match row {
            Some(row) => Ok(Some(serde_json::json!({
                "id": text(&row, "id")?,
                "codeHash": text(&row, "code_hash")?,
                "expiresAt": text(&row, "expires_at")?,
                "usedAt": opt_text(&row, "used_at")?,
                "createdAt": text(&row, "created_at")?,
                "attempts": int(&row, "attempts")?,
            }))),
            None => Ok(None),
        }
    }

    pub async fn mark_board_claim_used(&self, id: Uuid) -> StoreResult<()> {
        let res = sqlx::query("UPDATE board_claims SET used_at = ? WHERE id = ?")
            .bind(fmt_time(now()))
            .bind(id.to_string())
            .execute(&self.pool)
            .await?;
        if res.rows_affected() == 0 {
            return Err(StoreError::NotFound(format!("board claim {id}")));
        }
        Ok(())
    }

    /// Atomically consume a board claim: stamps `used_at` only while
    /// the claim is still unused and unexpired, so exactly one caller
    /// wins (true) and every later caller loses (false). Raw
    /// `sqlx::Error` by contract.
    pub async fn consume_board_claim(&self, id: Uuid) -> Result<bool, sqlx::Error> {
        let stamp = fmt_time(now());
        let res = sqlx::query(
            "UPDATE board_claims SET used_at = ? \
             WHERE id = ? AND used_at IS NULL AND expires_at > ?",
        )
        .bind(&stamp)
        .bind(id.to_string())
        .bind(&stamp)
        .execute(&self.pool)
        .await?;
        Ok(res.rows_affected() == 1)
    }

    /// Add one failed-attempt tick to a board claim and return the new
    /// count (`RowNotFound` when the claim does not exist). Raw
    /// `sqlx::Error` by contract.
    pub async fn bump_board_claim_attempts(&self, id: Uuid) -> Result<i64, sqlx::Error> {
        let row = sqlx::query(
            "UPDATE board_claims SET attempts = attempts + 1 WHERE id = ? RETURNING attempts",
        )
        .bind(id.to_string())
        .fetch_optional(&self.pool)
        .await?
        .ok_or(sqlx::Error::RowNotFound)?;
        row.try_get::<i64, _>("attempts")
    }

    /// (key_id, user_id) for a live board key hash; same liveness
    /// filter as `get_board_key_by_hash`. Exists so
    /// `POST /api/cli-auth/revoke-current` can resolve the caller's
    /// own key id without guessing.
    pub async fn get_board_key_id_by_hash(&self, hash: &str) -> StoreResult<Option<(Uuid, Uuid)>> {
        let row = sqlx::query(
            "SELECT id, user_id FROM board_api_keys \
             WHERE key_hash = ? AND revoked_at IS NULL AND (expires_at IS NULL OR expires_at > ?)",
        )
        .bind(hash)
        .bind(fmt_time(now()))
        .fetch_optional(&self.pool)
        .await?;
        match row {
            Some(row) => Ok(Some((
                parse_uuid("id", &text(&row, "id")?)?,
                parse_uuid("user_id", &text(&row, "user_id")?)?,
            ))),
            None => Ok(None),
        }
    }

    /// (user_id, company_id, scopes_json) for a live board key hash;
    /// revoked and expired keys read as `None` (same filter as
    /// `agent_by_key_hash`).
    pub async fn get_board_key_by_hash(
        &self,
        hash: &str,
    ) -> StoreResult<Option<(Uuid, Option<Uuid>, Option<String>)>> {
        let row = sqlx::query(
            "SELECT user_id, company_id, scopes FROM board_api_keys \
             WHERE key_hash = ? AND revoked_at IS NULL AND (expires_at IS NULL OR expires_at > ?)",
        )
        .bind(hash)
        .bind(fmt_time(now()))
        .fetch_optional(&self.pool)
        .await?;
        match row {
            Some(row) => Ok(Some((
                parse_uuid("user_id", &text(&row, "user_id")?)?,
                opt_uuid(&row, "company_id")?,
                opt_text(&row, "scopes")?,
            ))),
            None => Ok(None),
        }
    }

    // -- access management (Phase 12 S2, migration 0035) ----------------
    //
    // Token material never round-trips through projections:
    // invites are read by hash and acted on by id; join-request
    // claim hashes stay server-internal. Expiry/revoked checks
    // live in the CAS predicates below so every sub-route gets
    // them by construction; routes re-check for envelope choice.

    pub async fn create_invite(
        &self,
        company_id: Option<Uuid>,
        invite_type: &str,
        token_hash: &str,
        allowed_join_types: &str,
        defaults_payload: Option<&Value>,
        expires_at: OffsetDateTime,
        invited_by_user_id: Option<&str>,
    ) -> StoreResult<Value> {
        let id = new_id();
        let stamp = fmt_time(now());
        sqlx::query(
            "INSERT INTO invites (id, company_id, invite_type, token_hash, allowed_join_types, \
             defaults_payload, expires_at, invited_by_user_id, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(id.to_string())
        .bind(company_id.map(|u| u.to_string()))
        .bind(invite_type)
        .bind(token_hash)
        .bind(allowed_join_types)
        .bind(defaults_payload.map(Value::to_string))
        .bind(fmt_time(expires_at))
        .bind(invited_by_user_id)
        .bind(&stamp)
        .bind(&stamp)
        .execute(&self.pool)
        .await
        .map_err(|e| constraint_conflict(e, "invite token already exists".to_owned()))?;
        self.get_invite_by_id(id)
            .await?
            .ok_or_else(|| StoreError::NotFound(format!("invite {id}")))
    }

    pub async fn get_invite_by_token_hash(&self, token_hash: &str) -> StoreResult<Option<Value>> {
        let row = sqlx::query("SELECT id,company_id,invite_type,token_hash,allowed_join_types,defaults_payload,expires_at,invited_by_user_id,revoked_at,accepted_at,created_at,updated_at FROM invites WHERE token_hash = ?")
            .bind(token_hash)
            .fetch_optional(&self.pool)
            .await?;
        match row {
            Some(row) => Ok(Some(invite_from(&row)?)),
            None => Ok(None),
        }
    }

    pub async fn get_invite_by_id(&self, id: Uuid) -> StoreResult<Option<Value>> {
        let row = sqlx::query("SELECT id,company_id,invite_type,token_hash,allowed_join_types,defaults_payload,expires_at,invited_by_user_id,revoked_at,accepted_at,created_at,updated_at FROM invites WHERE id = ?")
            .bind(id.to_string())
            .fetch_optional(&self.pool)
            .await?;
        match row {
            Some(row) => Ok(Some(invite_from(&row)?)),
            None => Ok(None),
        }
    }

    /// Company invites newest-first. `state`: `pending` (live),
    /// `accepted`, `revoked`, `expired`; `None`/`"all"` = every
    /// row. Unknown states are `InvalidData`.
    pub async fn list_company_invites(
        &self,
        company_id: Uuid,
        state: Option<&str>,
        limit: i64,
        offset: i64,
    ) -> StoreResult<Vec<Value>> {
        let stamp = fmt_time(now());
        let state_filter = match state {
            None | Some("all") => None,
            Some(s @ ("pending" | "accepted" | "revoked" | "expired")) => Some(s),
            Some(other) => {
                return Err(StoreError::InvalidData(
                    "state".to_owned(),
                    format!("unknown invite state {other:?}"),
                ));
            }
        };
        let rows = sqlx::query(
            "SELECT id,company_id,invite_type,token_hash,allowed_join_types,defaults_payload,expires_at,invited_by_user_id,revoked_at,accepted_at,created_at,updated_at FROM invites WHERE company_id = ? AND (? IS NULL OR \
             (? = 'pending' AND revoked_at IS NULL AND accepted_at IS NULL AND expires_at > ?) OR \
             (? = 'accepted' AND accepted_at IS NOT NULL) OR \
             (? = 'revoked' AND revoked_at IS NOT NULL) OR \
             (? = 'expired' AND revoked_at IS NULL AND accepted_at IS NULL AND expires_at <= ?)) \
             ORDER BY created_at DESC, id DESC LIMIT ? OFFSET ?",
        )
        .bind(company_id.to_string())
        .bind(state_filter)
        .bind(state_filter)
        .bind(&stamp)
        .bind(state_filter)
        .bind(state_filter)
        .bind(state_filter)
        .bind(&stamp)
        .bind(limit)
        .bind(offset)
        .fetch_all(&self.pool)
        .await?;
        rows.iter().map(invite_from).collect()
    }

    /// Stamp `revoked_at` once. Already-revoked returns the row
    /// unchanged; accepted invites are a `Conflict`; missing
    /// invites are `NotFound`.
    pub async fn revoke_invite(&self, id: Uuid) -> StoreResult<Value> {
        let stamp = fmt_time(now());
        let res = sqlx::query(
            "UPDATE invites SET revoked_at = ?, updated_at = ? \
             WHERE id = ? AND revoked_at IS NULL AND accepted_at IS NULL",
        )
        .bind(&stamp)
        .bind(&stamp)
        .bind(id.to_string())
        .execute(&self.pool)
        .await?;
        if res.rows_affected() == 1 {
            return self
                .get_invite_by_id(id)
                .await?
                .ok_or_else(|| StoreError::NotFound(format!("invite {id}")));
        }
        let current = self
            .get_invite_by_id(id)
            .await?
            .ok_or_else(|| StoreError::NotFound(format!("invite {id}")))?;
        if current.get("acceptedAt").is_some_and(Value::is_string) {
            return Err(StoreError::Conflict(format!(
                "invite {id} was already accepted"
            )));
        }
        Ok(current)
    }

    /// Single-consume accept CAS: true only for the caller that
    /// stamps `accepted_at` on a live (unrevoked, unexpired,
    /// unaccepted) invite.
    pub async fn accept_invite_cas(&self, id: Uuid) -> StoreResult<bool> {
        let stamp = fmt_time(now());
        let res = sqlx::query(
            "UPDATE invites SET accepted_at = ?, updated_at = ? \
             WHERE id = ? AND revoked_at IS NULL AND accepted_at IS NULL AND expires_at > ?",
        )
        .bind(&stamp)
        .bind(&stamp)
        .bind(id.to_string())
        .bind(&stamp)
        .execute(&self.pool)
        .await?;
        Ok(res.rows_affected() == 1)
    }

    pub async fn create_join_request(
        &self,
        invite_id: Uuid,
        company_id: Uuid,
        request_type: &str,
        request_ip: &str,
        requesting_user_id: Option<&str>,
        request_email_snapshot: Option<&str>,
        agent_name: Option<&str>,
        adapter_type: Option<&str>,
        capabilities: Option<&str>,
        agent_defaults_payload: Option<&Value>,
    ) -> StoreResult<Value> {
        let id = new_id();
        let stamp = fmt_time(now());
        sqlx::query(
            "INSERT INTO join_requests (id, invite_id, company_id, request_type, status, \
             request_ip, requesting_user_id, request_email_snapshot, agent_name, adapter_type, \
             capabilities, agent_defaults_payload, created_at, updated_at) \
             VALUES (?, ?, ?, ?, 'pending_approval', ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(id.to_string())
        .bind(invite_id.to_string())
        .bind(company_id.to_string())
        .bind(request_type)
        .bind(request_ip)
        .bind(requesting_user_id)
        .bind(request_email_snapshot)
        .bind(agent_name)
        .bind(adapter_type)
        .bind(capabilities)
        .bind(agent_defaults_payload.map(Value::to_string))
        .bind(&stamp)
        .bind(&stamp)
        .execute(&self.pool)
        .await
        .map_err(|e| {
            constraint_conflict(
                e,
                "join request conflicts with an existing request".to_owned(),
            )
        })?;
        self.get_join_request(id)
            .await?
            .ok_or_else(|| StoreError::NotFound(format!("join request {id}")))
    }

    pub async fn get_join_request(&self, id: Uuid) -> StoreResult<Option<Value>> {
        let row = sqlx::query("SELECT id,invite_id,company_id,request_type,status,request_ip,requesting_user_id,request_email_snapshot,agent_name,adapter_type,capabilities,agent_defaults_payload,claim_secret_hash,claim_secret_expires_at,claim_secret_consumed_at,created_agent_id,approved_by_user_id,approved_at,rejected_by_user_id,rejected_at,created_at,updated_at FROM join_requests WHERE id = ?")
            .bind(id.to_string())
            .fetch_optional(&self.pool)
            .await?;
        match row {
            Some(row) => Ok(Some(join_request_from(&row)?)),
            None => Ok(None),
        }
    }

    pub async fn list_join_requests(
        &self,
        company_id: Uuid,
        status: Option<&str>,
        request_type: Option<&str>,
        limit: i64,
        offset: i64,
    ) -> StoreResult<Vec<Value>> {
        let rows = sqlx::query(
            "SELECT id,invite_id,company_id,request_type,status,request_ip,requesting_user_id,request_email_snapshot,agent_name,adapter_type,capabilities,agent_defaults_payload,claim_secret_hash,claim_secret_expires_at,claim_secret_consumed_at,created_agent_id,approved_by_user_id,approved_at,rejected_by_user_id,rejected_at,created_at,updated_at FROM join_requests WHERE company_id = ? \
             AND (? IS NULL OR status = ?) AND (? IS NULL OR request_type = ?) \
             ORDER BY created_at DESC, id DESC LIMIT ? OFFSET ?",
        )
        .bind(company_id.to_string())
        .bind(status)
        .bind(status)
        .bind(request_type)
        .bind(request_type)
        .bind(limit)
        .bind(offset)
        .fetch_all(&self.pool)
        .await?;
        rows.iter().map(join_request_from).collect()
    }

    /// CAS status transition (`pending_approval` -> `approved` /
    /// `rejected` in the bounded core). Approving may attach the
    /// agent claim-secret hash+expiry and/or the created agent
    /// id; rejecting stamps the reject actor. True only for the
    /// caller that wins the transition.
    pub async fn update_join_request_status_cas(
        &self,
        id: Uuid,
        expected_status: &str,
        new_status: &str,
        actor_user_id: &str,
        claim_secret_hash: Option<&str>,
        claim_secret_expires_at: Option<OffsetDateTime>,
        created_agent_id: Option<Uuid>,
    ) -> StoreResult<bool> {
        if new_status != "approved" && new_status != "rejected" {
            return Err(StoreError::InvalidData(
                "status".to_owned(),
                format!("unsupported join-request transition to {new_status:?}"),
            ));
        }
        let stamp = fmt_time(now());
        let res = sqlx::query(
            "UPDATE join_requests SET status = ?, updated_at = ?, \
             approved_by_user_id = CASE WHEN ? = 'approved' THEN ? ELSE approved_by_user_id END, \
             approved_at = CASE WHEN ? = 'approved' THEN ? ELSE approved_at END, \
             rejected_by_user_id = CASE WHEN ? = 'rejected' THEN ? ELSE rejected_by_user_id END, \
             rejected_at = CASE WHEN ? = 'rejected' THEN ? ELSE rejected_at END, \
             claim_secret_hash = COALESCE(?, claim_secret_hash), \
             claim_secret_expires_at = COALESCE(?, claim_secret_expires_at), \
             created_agent_id = COALESCE(?, created_agent_id) \
             WHERE id = ? AND status = ?",
        )
        .bind(new_status)
        .bind(&stamp)
        .bind(new_status)
        .bind(actor_user_id)
        .bind(new_status)
        .bind(&stamp)
        .bind(new_status)
        .bind(actor_user_id)
        .bind(new_status)
        .bind(&stamp)
        .bind(claim_secret_hash)
        .bind(claim_secret_expires_at.map(fmt_time))
        .bind(created_agent_id.map(|u| u.to_string()))
        .bind(id.to_string())
        .bind(expected_status)
        .execute(&self.pool)
        .await?;
        Ok(res.rows_affected() == 1)
    }

    /// Agent claim-secret CAS: stamps `claim_secret_consumed_at`
    /// only while the stored hash matches, unconsumed, and
    /// unexpired. Callers compare presented secrets timing-safe
    /// before calling; the hash in the predicate is the race
    /// backstop.
    pub async fn claim_join_request_cas(
        &self,
        id: Uuid,
        claim_secret_hash: &str,
    ) -> StoreResult<bool> {
        let stamp = fmt_time(now());
        let res = sqlx::query(
            "UPDATE join_requests SET claim_secret_consumed_at = ?, updated_at = ? \
             WHERE id = ? AND claim_secret_hash = ? AND claim_secret_consumed_at IS NULL \
             AND claim_secret_expires_at IS NOT NULL AND claim_secret_expires_at > ?",
        )
        .bind(&stamp)
        .bind(&stamp)
        .bind(id.to_string())
        .bind(claim_secret_hash)
        .bind(&stamp)
        .execute(&self.pool)
        .await?;
        Ok(res.rows_affected() == 1)
    }

    // Membership projections join display names below (each
    // query spells the joins literally — sqlx rejects dynamic
    // SQL strings; the principal join is type-gated so
    // user/agent ids never leak across kinds).

    /// Insert-or-reactivate a membership. `membership_role: None`
    /// keeps any existing role (new rows get NULL); a present
    /// role always overwrites. Returns the member projection.
    pub async fn ensure_membership(
        &self,
        company_id: Uuid,
        principal_type: &str,
        principal_id: &str,
        membership_role: Option<&str>,
    ) -> StoreResult<Value> {
        if principal_type != "user" && principal_type != "agent" {
            return Err(StoreError::InvalidData(
                "principalType".to_owned(),
                format!("unknown principal type {principal_type:?}"),
            ));
        }
        let stamp = fmt_time(now());
        sqlx::query(
            "INSERT INTO company_memberships (id, company_id, principal_type, principal_id, \
             status, membership_role, created_at, updated_at) \
             VALUES (?, ?, ?, ?, 'active', ?, ?, ?) \
             ON CONFLICT (company_id, principal_type, principal_id) \
             DO UPDATE SET status = 'active', \
             membership_role = COALESCE(excluded.membership_role, \
             company_memberships.membership_role), updated_at = excluded.updated_at",
        )
        .bind(new_id().to_string())
        .bind(company_id.to_string())
        .bind(principal_type)
        .bind(principal_id)
        .bind(membership_role)
        .bind(&stamp)
        .bind(&stamp)
        .execute(&self.pool)
        .await?;
        self.find_membership(company_id, principal_type, principal_id)
            .await?
            .ok_or_else(|| {
                StoreError::NotFound(format!("membership for {principal_type} {principal_id}"))
            })
    }

    pub async fn get_membership(
        &self,
        company_id: Uuid,
        member_id: Uuid,
    ) -> StoreResult<Option<Value>> {
        let row = sqlx::query(
            "SELECT m.id, m.company_id, m.principal_type, m.principal_id, m.status, \
             m.membership_role, m.created_at, m.updated_at, u.name AS user_name, \
             u.email AS user_email, a.name AS agent_name \
             FROM company_memberships m \
             LEFT JOIN \"user\" u ON u.id = m.principal_id AND m.principal_type = 'user' \
             LEFT JOIN agents a ON a.id = m.principal_id AND m.principal_type = 'agent' \
             AND a.company_id = m.company_id \
             WHERE m.company_id = ? AND m.id = ?",
        )
        .bind(company_id.to_string())
        .bind(member_id.to_string())
        .fetch_optional(&self.pool)
        .await?;
        match row {
            Some(row) => Ok(Some(membership_from(&row)?)),
            None => Ok(None),
        }
    }

    pub async fn find_membership(
        &self,
        company_id: Uuid,
        principal_type: &str,
        principal_id: &str,
    ) -> StoreResult<Option<Value>> {
        let row = sqlx::query(
            "SELECT m.id, m.company_id, m.principal_type, m.principal_id, m.status, \
             m.membership_role, m.created_at, m.updated_at, u.name AS user_name, \
             u.email AS user_email, a.name AS agent_name \
             FROM company_memberships m \
             LEFT JOIN \"user\" u ON u.id = m.principal_id AND m.principal_type = 'user' \
             LEFT JOIN agents a ON a.id = m.principal_id AND m.principal_type = 'agent' \
             AND a.company_id = m.company_id \
             WHERE m.company_id = ? AND m.principal_type = ? AND m.principal_id = ?",
        )
        .bind(company_id.to_string())
        .bind(principal_type)
        .bind(principal_id)
        .fetch_optional(&self.pool)
        .await?;
        match row {
            Some(row) => Ok(Some(membership_from(&row)?)),
            None => Ok(None),
        }
    }

    pub async fn list_company_members(
        &self,
        company_id: Uuid,
        status: Option<&str>,
        limit: i64,
        offset: i64,
    ) -> StoreResult<Vec<Value>> {
        let rows = sqlx::query(
            "SELECT m.id, m.company_id, m.principal_type, m.principal_id, m.status, \
             m.membership_role, m.created_at, m.updated_at, u.name AS user_name, \
             u.email AS user_email, a.name AS agent_name \
             FROM company_memberships m \
             LEFT JOIN \"user\" u ON u.id = m.principal_id AND m.principal_type = 'user' \
             LEFT JOIN agents a ON a.id = m.principal_id AND m.principal_type = 'agent' \
             AND a.company_id = m.company_id \
             WHERE m.company_id = ? AND (? IS NULL OR m.status = ?) \
             ORDER BY m.created_at ASC, m.id ASC LIMIT ? OFFSET ?",
        )
        .bind(company_id.to_string())
        .bind(status)
        .bind(status)
        .bind(limit)
        .bind(offset)
        .fetch_all(&self.pool)
        .await?;
        rows.iter().map(membership_from).collect()
    }

    /// Replace one principal's grant set in one transaction
    /// (`grants` = (permission key, null-or-object scope) pairs;
    /// duplicate keys collapse to the last entry). Returns the
    /// stored grants in key order.
    pub async fn set_principal_grants(
        &self,
        company_id: Uuid,
        principal_type: &str,
        principal_id: &str,
        grants: &[(String, Option<Value>)],
        granted_by_user_id: Option<&str>,
    ) -> StoreResult<Vec<Value>> {
        let mut deduped: std::collections::BTreeMap<String, Option<Value>> =
            std::collections::BTreeMap::new();
        for (key, scope) in grants {
            deduped.insert(key.clone(), scope.clone());
        }
        let stamp = fmt_time(now());
        let mut tx = self.pool.begin().await?;
        sqlx::query(
            "DELETE FROM principal_permission_grants \
             WHERE company_id = ? AND principal_type = ? AND principal_id = ?",
        )
        .bind(company_id.to_string())
        .bind(principal_type)
        .bind(principal_id)
        .execute(&mut *tx)
        .await?;
        for (key, scope) in &deduped {
            sqlx::query(
                "INSERT INTO principal_permission_grants (id, company_id, principal_type, \
                 principal_id, permission_key, scope, granted_by_user_id, created_at, updated_at) \
                 VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
            )
            .bind(new_id().to_string())
            .bind(company_id.to_string())
            .bind(principal_type)
            .bind(principal_id)
            .bind(key)
            .bind(scope.as_ref().map(Value::to_string))
            .bind(granted_by_user_id)
            .bind(&stamp)
            .bind(&stamp)
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        self.list_principal_grants(company_id, principal_type, principal_id)
            .await
    }

    pub async fn list_principal_grants(
        &self,
        company_id: Uuid,
        principal_type: &str,
        principal_id: &str,
    ) -> StoreResult<Vec<Value>> {
        let rows = sqlx::query(
            "SELECT id,company_id,principal_type,principal_id,permission_key,scope,granted_by_user_id,created_at,updated_at FROM principal_permission_grants \
             WHERE company_id = ? AND principal_type = ? AND principal_id = ? \
             ORDER BY permission_key ASC, id ASC",
        )
        .bind(company_id.to_string())
        .bind(principal_type)
        .bind(principal_id)
        .fetch_all(&self.pool)
        .await?;
        rows.iter().map(principal_grant_from).collect()
    }

    /// Member patch + optional grant replacement in one
    /// transaction. `patch` keys: `membershipRole` (string sets,
    /// null clears), `status` (string; null is refused). Absent
    /// keys keep current values. `grants: None` leaves grants
    /// untouched; `Some(...)` replaces the set.
    pub async fn update_member_tx(
        &self,
        company_id: Uuid,
        member_id: Uuid,
        patch: &Value,
        grants: Option<&[(String, Option<Value>)]>,
        actor_user_id: Option<&str>,
    ) -> StoreResult<Value> {
        let current = self
            .get_membership(company_id, member_id)
            .await?
            .ok_or_else(|| StoreError::NotFound(format!("membership {member_id}")))?;
        let role = match patch.get("membershipRole") {
            None => current
                .get("membershipRole")
                .and_then(Value::as_str)
                .map(str::to_owned),
            Some(Value::Null) => None,
            Some(Value::String(text)) => Some(text.clone()),
            Some(_) => {
                return Err(StoreError::InvalidData(
                    "membershipRole".to_owned(),
                    "must be a string or null".to_owned(),
                ));
            }
        };
        let status = match patch.get("status") {
            None => current
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or("active")
                .to_owned(),
            Some(Value::String(text)) => text.clone(),
            Some(_) => {
                return Err(StoreError::InvalidData(
                    "status".to_owned(),
                    "must be a string".to_owned(),
                ));
            }
        };
        let principal_type = current
            .get("principalType")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let principal_id = current
            .get("principalId")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let stamp = fmt_time(now());
        let mut tx = self.pool.begin().await?;
        sqlx::query(
            "UPDATE company_memberships SET membership_role = ?, status = ?, updated_at = ? \
             WHERE company_id = ? AND id = ?",
        )
        .bind(&role)
        .bind(&status)
        .bind(&stamp)
        .bind(company_id.to_string())
        .bind(member_id.to_string())
        .execute(&mut *tx)
        .await?;
        if let Some(grants) = grants {
            let mut deduped: std::collections::BTreeMap<String, Option<Value>> =
                std::collections::BTreeMap::new();
            for (key, scope) in grants {
                deduped.insert(key.clone(), scope.clone());
            }
            sqlx::query(
                "DELETE FROM principal_permission_grants \
                 WHERE company_id = ? AND principal_type = ? AND principal_id = ?",
            )
            .bind(company_id.to_string())
            .bind(&principal_type)
            .bind(&principal_id)
            .execute(&mut *tx)
            .await?;
            for (key, scope) in &deduped {
                sqlx::query(
                    "INSERT INTO principal_permission_grants (id, company_id, principal_type, \
                     principal_id, permission_key, scope, granted_by_user_id, created_at, updated_at) \
                     VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
                )
                .bind(new_id().to_string())
                .bind(company_id.to_string())
                .bind(&principal_type)
                .bind(&principal_id)
                .bind(key)
                .bind(scope.as_ref().map(Value::to_string))
                .bind(actor_user_id)
                .bind(&stamp)
                .bind(&stamp)
                .execute(&mut *tx)
                .await?;
            }
        }
        tx.commit().await?;
        self.get_membership(company_id, member_id)
            .await?
            .ok_or_else(|| StoreError::NotFound(format!("membership {member_id}")))
    }

    /// Archive one member and delete its grants in one
    /// transaction (upstream archive semantics, `access.ts`).
    pub async fn archive_member_tx(&self, company_id: Uuid, member_id: Uuid) -> StoreResult<Value> {
        let current = self
            .get_membership(company_id, member_id)
            .await?
            .ok_or_else(|| StoreError::NotFound(format!("membership {member_id}")))?;
        let principal_type = current
            .get("principalType")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let principal_id = current
            .get("principalId")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let stamp = fmt_time(now());
        let mut tx = self.pool.begin().await?;
        sqlx::query(
            "UPDATE company_memberships SET status = 'archived', updated_at = ? \
             WHERE company_id = ? AND id = ?",
        )
        .bind(&stamp)
        .bind(company_id.to_string())
        .bind(member_id.to_string())
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "DELETE FROM principal_permission_grants \
             WHERE company_id = ? AND principal_type = ? AND principal_id = ?",
        )
        .bind(company_id.to_string())
        .bind(&principal_type)
        .bind(&principal_id)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        self.get_membership(company_id, member_id)
            .await?
            .ok_or_else(|| StoreError::NotFound(format!("membership {member_id}")))
    }

    /// Instance-admin company-access switch: active ensures an
    /// active user membership (role untouched), inactive
    /// archives it. Returns the resulting active state.
    pub async fn set_user_company_access_tx(
        &self,
        user_id: Uuid,
        company_id: Uuid,
        active: bool,
    ) -> StoreResult<bool> {
        let stamp = fmt_time(now());
        let mut tx = self.pool.begin().await?;
        if active {
            sqlx::query(
                "INSERT INTO company_memberships (id, company_id, principal_type, principal_id, \
                 status, membership_role, created_at, updated_at) \
                 VALUES (?, ?, 'user', ?, 'active', NULL, ?, ?) \
                 ON CONFLICT (company_id, principal_type, principal_id) \
                 DO UPDATE SET status = 'active', updated_at = excluded.updated_at",
            )
            .bind(new_id().to_string())
            .bind(company_id.to_string())
            .bind(user_id.to_string())
            .bind(&stamp)
            .bind(&stamp)
            .execute(&mut *tx)
            .await?;
        } else {
            sqlx::query(
                "UPDATE company_memberships SET status = 'archived', updated_at = ? \
                 WHERE company_id = ? AND principal_type = 'user' AND principal_id = ?",
            )
            .bind(&stamp)
            .bind(company_id.to_string())
            .bind(user_id.to_string())
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        let after = self
            .find_membership(company_id, "user", &user_id.to_string())
            .await?;
        Ok(after
            .as_ref()
            .and_then(|row| row.get("status"))
            .and_then(Value::as_str)
            == Some("active"))
    }

    /// Case-insensitive substring search over user name/email
    /// (route pins the limit, contract default 50).
    pub async fn list_users_search(&self, query: &str, limit: i64) -> StoreResult<Vec<User>> {
        let pattern = format!(
            "%{}%",
            query
                .to_lowercase()
                .replace('\\', "\\\\")
                .replace('%', "\\%")
                .replace('_', "\\_")
        );
        let rows = sqlx::query(
            "SELECT id,name,email,email_verified,image,created_at,updated_at,password_hash,is_instance_admin FROM \"user\" \
             WHERE LOWER(name) LIKE ? ESCAPE '\\' OR LOWER(email) LIKE ? ESCAPE '\\' \
             ORDER BY name ASC, email ASC, id ASC LIMIT ?",
        )
        .bind(&pattern)
        .bind(&pattern)
        .bind(limit)
        .fetch_all(&self.pool)
        .await?;
        rows.iter().map(user_from).collect()
    }

    /// Set/clear the instance-admin flag (0035 dropped the
    /// one-admin unique index, so multiple admins coexist).
    pub async fn set_user_instance_admin(
        &self,
        user_id: Uuid,
        is_instance_admin: bool,
    ) -> StoreResult<User> {
        let res =
            sqlx::query("UPDATE \"user\" SET is_instance_admin = ?, updated_at = ? WHERE id = ?")
                .bind(i64::from(is_instance_admin))
                .bind(fmt_time(now()))
                .bind(user_id.to_string())
                .execute(&self.pool)
                .await?;
        if res.rows_affected() == 0 {
            return Err(StoreError::NotFound(format!("user {user_id}")));
        }
        self.get_user(user_id).await
    }

    pub async fn create_board_key(
        &self,
        user_id: Uuid,
        company_id: Option<Uuid>,
        name: &str,
        key_hash: &str,
        scopes_json: Option<&str>,
        locked_profile: Option<&str>,
        expires_at: Option<OffsetDateTime>,
    ) -> StoreResult<Value> {
        let id = new_id();
        sqlx::query(
            "INSERT INTO board_api_keys (id, user_id, company_id, name, key_hash, scopes, \
             locked_profile, expires_at, created_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(id.to_string())
        .bind(user_id.to_string())
        .bind(company_id.map(|u| u.to_string()))
        .bind(name)
        .bind(key_hash)
        .bind(scopes_json)
        .bind(locked_profile)
        .bind(expires_at.map(fmt_time))
        .bind(fmt_time(now()))
        .execute(&self.pool)
        .await
        .map_err(|e| constraint_conflict(e, "board key hash already exists".to_owned()))?;
        let row = sqlx::query("SELECT id,user_id,company_id,name,key_hash,scopes,last_used_at,revoked_at,expires_at,created_at,locked_profile FROM board_api_keys WHERE id = ?")
            .bind(id.to_string())
            .fetch_one(&self.pool)
            .await?;
        board_key_from(&row)
    }

    pub async fn list_board_keys(
        &self,
        user_id: Option<Uuid>,
        company_id: Option<Uuid>,
        include_revoked: bool,
    ) -> StoreResult<Vec<Value>> {
        let rows = sqlx::query(
            "SELECT id,user_id,company_id,name,key_hash,scopes,last_used_at,revoked_at,expires_at,created_at,locked_profile FROM board_api_keys \
             WHERE (? IS NULL OR user_id = ?) AND (? IS NULL OR company_id = ?) \
             AND (? = 1 OR revoked_at IS NULL) \
             ORDER BY created_at DESC, id DESC",
        )
        .bind(user_id.map(|u| u.to_string()))
        .bind(user_id.map(|u| u.to_string()))
        .bind(company_id.map(|u| u.to_string()))
        .bind(company_id.map(|u| u.to_string()))
        .bind(i64::from(include_revoked))
        .fetch_all(&self.pool)
        .await?;
        rows.iter().map(board_key_from).collect()
    }

    /// Stamp `revoked_at` once; already-revoked returns the row
    /// unchanged. Missing key is `NotFound`.
    pub async fn revoke_board_key(&self, id: Uuid) -> StoreResult<Value> {
        sqlx::query("UPDATE board_api_keys SET revoked_at = ? WHERE id = ? AND revoked_at IS NULL")
            .bind(fmt_time(now()))
            .bind(id.to_string())
            .execute(&self.pool)
            .await?;
        let row = sqlx::query("SELECT id,user_id,company_id,name,key_hash,scopes,last_used_at,revoked_at,expires_at,created_at,locked_profile FROM board_api_keys WHERE id = ?")
            .bind(id.to_string())
            .fetch_optional(&self.pool)
            .await?
            .ok_or_else(|| StoreError::NotFound(format!("board key {id}")))?;
        board_key_from(&row)
    }

    // -- company secrets -----------------------------------------------------

    /// Legacy secret insert (pre-0036 shape; `key` mirrors
    /// `name`, no `company_secret_versions` row). Kept for
    /// existing callers/tests; the S3 funnel is
    /// `create_secret_wide` + `rotate_secret`. The 0036 scope
    /// shape is enforced here too so this legacy path cannot
    /// mint an ownerless user-scope secret (the pre-fix bypass):
    /// `user` requires a non-empty `created_by_user_id`, which
    /// is stamped as `owner_user_id`; `company` stamps no owner;
    /// `instance` and unknown scopes are refused.
    pub async fn create_secret(
        &self,
        company_id: Uuid,
        name: &str,
        scope: &str,
        ciphertext: &str,
        created_by_user_id: Option<&str>,
    ) -> StoreResult<Uuid> {
        let owner_user_id: Option<&str> = match scope {
            "company" => None,
            "user" => Some(
                created_by_user_id
                    .filter(|owner| !owner.trim().is_empty())
                    .ok_or_else(|| {
                        StoreError::InvalidData(
                            "scope".to_owned(),
                            "user-scope secrets require an owner user id".to_owned(),
                        )
                    })?,
            ),
            other => {
                return Err(StoreError::InvalidData(
                    "scope".to_owned(),
                    format!("unknown secret scope {other:?}"),
                ));
            }
        };
        let id = new_id();
        let stamp = fmt_time(now());
        sqlx::query(
            "INSERT INTO company_secrets (id, company_id, name, scope, ciphertext, version, key, owner_user_id, created_by_user_id, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, 1, ?, ?, ?, ?, ?)",
        )
        .bind(id.to_string())
        .bind(company_id.to_string())
        .bind(name)
        .bind(scope)
        .bind(ciphertext)
        .bind(name)
        .bind(owner_user_id)
        .bind(created_by_user_id)
        .bind(&stamp)
        .bind(&stamp)
        .execute(&self.pool)
        .await
        .map_err(|e| {
            constraint_conflict(
                e,
                format!("secret {scope}/{name} already exists for this company"),
            )
        })?;
        Ok(id)
    }

    pub async fn get_secret(&self, id: Uuid) -> StoreResult<Option<SecretRow>> {
        let row = sqlx::query("SELECT id,company_id,name,scope,ciphertext,version,created_by_user_id,created_at,updated_at,key,provider,status,managed_mode,external_ref,provider_config_id,description,owner_user_id,user_secret_definition_id,owner_agent_id,owner_project_id,owner_plugin_id,last_resolved_at,last_rotated_at,deleted_at FROM company_secrets WHERE id = ?")
            .bind(id.to_string())
            .fetch_optional(&self.pool)
            .await?;
        match row {
            Some(row) => Ok(Some(secret_from(&row)?)),
            None => Ok(None),
        }
    }

    pub async fn get_secret_by_name(
        &self,
        company_id: Uuid,
        name: &str,
        scope: &str,
    ) -> StoreResult<Option<SecretRow>> {
        let row = sqlx::query(
            "SELECT id,company_id,name,scope,ciphertext,version,created_by_user_id,created_at,updated_at,key,provider,status,managed_mode,external_ref,provider_config_id,description,owner_user_id,user_secret_definition_id,owner_agent_id,owner_project_id,owner_plugin_id,last_resolved_at,last_rotated_at,deleted_at FROM company_secrets WHERE company_id = ? AND name = ? AND scope = ? AND deleted_at IS NULL",
        )
        .bind(company_id.to_string())
        .bind(name)
        .bind(scope)
        .fetch_optional(&self.pool)
        .await?;
        match row {
            Some(row) => Ok(Some(secret_from(&row)?)),
            None => Ok(None),
        }
    }

    /// All live secrets in a company, including ciphertext
    /// (server-side use only; `SecretRow` has no `Serialize` by
    /// design). Soft-deleted rows (`deleted_at`, migration 0036)
    /// are excluded.
    pub async fn list_secrets(&self, company_id: Uuid) -> StoreResult<Vec<SecretRow>> {
        let rows = sqlx::query(
            "SELECT id,company_id,name,scope,ciphertext,version,created_by_user_id,created_at,updated_at,key,provider,status,managed_mode,external_ref,provider_config_id,description,owner_user_id,user_secret_definition_id,owner_agent_id,owner_project_id,owner_plugin_id,last_resolved_at,last_rotated_at,deleted_at FROM company_secrets WHERE company_id = ? AND deleted_at IS NULL ORDER BY name, scope, id",
        )
        .bind(company_id.to_string())
        .fetch_all(&self.pool)
        .await?;
        rows.iter().map(secret_from).collect()
    }

    /// Rotate a secret's ciphertext; returns the new version.
    pub async fn update_secret_ciphertext(&self, id: Uuid, ciphertext: &str) -> StoreResult<i64> {
        let row = sqlx::query(
            "UPDATE company_secrets SET ciphertext = ?, version = version + 1, updated_at = ? \
             WHERE id = ? RETURNING version",
        )
        .bind(ciphertext)
        .bind(fmt_time(now()))
        .bind(id.to_string())
        .fetch_optional(&self.pool)
        .await?
        .ok_or_else(|| StoreError::NotFound(format!("secret {id}")))?;
        int(&row, "version")
    }

    pub async fn delete_secret(&self, id: Uuid) -> StoreResult<()> {
        let res = sqlx::query("DELETE FROM company_secrets WHERE id = ?")
            .bind(id.to_string())
            .execute(&self.pool)
            .await?;
        if res.rows_affected() == 0 {
            return Err(StoreError::NotFound(format!("secret {id}")));
        }
        Ok(())
    }

    /// Fetch by catalog `key` (0036) within one scope; soft-deleted
    /// rows (`deleted_at` set) never resolve.
    pub async fn get_secret_by_key(
        &self,
        company_id: Uuid,
        key: &str,
        scope: &str,
    ) -> StoreResult<Option<SecretRow>> {
        let row = sqlx::query(
            "SELECT id,company_id,name,scope,ciphertext,version,created_by_user_id,created_at,updated_at,key,provider,status,managed_mode,external_ref,provider_config_id,description,owner_user_id,user_secret_definition_id,owner_agent_id,owner_project_id,owner_plugin_id,last_resolved_at,last_rotated_at,deleted_at FROM company_secrets \
             WHERE company_id = ? AND key = ? AND scope = ? AND deleted_at IS NULL",
        )
        .bind(company_id.to_string())
        .bind(key)
        .bind(scope)
        .fetch_optional(&self.pool)
        .await?;
        match row {
            Some(row) => Ok(Some(secret_from(&row)?)),
            None => Ok(None),
        }
    }

    /// Stamp `last_resolved_at` (resolve funnel observability;
    /// `updated_at` is deliberately not bumped).
    pub async fn touch_secret_resolved(&self, id: Uuid) -> StoreResult<()> {
        let res = sqlx::query(
            "UPDATE company_secrets SET last_resolved_at = ? WHERE id = ? AND deleted_at IS NULL",
        )
        .bind(fmt_time(now()))
        .bind(id.to_string())
        .execute(&self.pool)
        .await?;
        if res.rows_affected() == 0 {
            return Err(StoreError::NotFound(format!("secret {id}")));
        }
        Ok(())
    }

    /// Version rows for one secret, newest first. Projection
    /// excludes `material` (ciphertext) by construction.
    pub async fn list_secret_versions(&self, secret_id: Uuid) -> StoreResult<Vec<Value>> {
        let rows = sqlx::query(
            "SELECT id,secret_id,version,material,value_sha256,provider_version_ref,status,fingerprint_sha256,rotation_job_id,created_by_agent_id,created_by_user_id,created_at,revoked_at FROM company_secret_versions WHERE secret_id = ? \
             ORDER BY version DESC, created_at DESC, id DESC",
        )
        .bind(secret_id.to_string())
        .fetch_all(&self.pool)
        .await?;
        rows.iter().map(secret_version_from).collect()
    }

    /// Widened secret insert (Phase 12 S3, migration 0036): the
    /// secret row plus its version-1 `company_secret_versions`
    /// row in one transaction. `value_sha256` /
    /// `fingerprint_sha256` are computed by the caller from the
    /// plaintext before encryption (the store never sees
    /// plaintext). Scope shapes are enforced here (the 0036
    /// header records why no DDL CHECK): `company` requires all
    /// owners null, `user` requires a non-empty `owner_user_id`
    /// and null agent/project/plugin owners, `instance` is
    /// reserved and refused. Providers other than
    /// `local_encrypted` are refused (`InvalidData`); `key`
    /// defaults to `name`.
    pub async fn create_secret_wide(&self, new: NewSecret) -> StoreResult<SecretRow> {
        let provider = new.provider.as_deref().unwrap_or("local_encrypted");
        if provider != "local_encrypted" {
            return Err(StoreError::InvalidData(
                "provider".to_owned(),
                format!("unsupported secret provider {provider:?}"),
            ));
        }
        let bad_shape = |why: &str| StoreError::InvalidData("scope".to_owned(), why.to_owned());
        match new.scope.as_str() {
            "company" => {
                if new.owner_user_id.is_some()
                    || new.user_secret_definition_id.is_some()
                    || new.owner_agent_id.is_some()
                    || new.owner_project_id.is_some()
                    || new.owner_plugin_id.is_some()
                {
                    return Err(bad_shape("company-scope secrets carry no owner references"));
                }
            }
            "user" => {
                if new
                    .owner_user_id
                    .as_deref()
                    .is_none_or(|owner| owner.trim().is_empty())
                {
                    return Err(bad_shape("user-scope secrets require an owner user id"));
                }
                if new.owner_agent_id.is_some()
                    || new.owner_project_id.is_some()
                    || new.owner_plugin_id.is_some()
                {
                    return Err(bad_shape(
                        "user-scope secrets carry no agent/project/plugin owner",
                    ));
                }
            }
            "instance" => {
                return Err(bad_shape("instance-scope secrets are reserved"));
            }
            other => {
                return Err(bad_shape(&format!("unknown secret scope {other:?}")));
            }
        }
        if let Some(agent) = &new.owner_agent_id {
            let agent_id = Uuid::parse_str(agent)
                .map_err(|_| StoreError::InvalidData("ownerAgentId".to_owned(), agent.clone()))?;
            self.validate_same_company_ref("agents", "agent", Some(agent_id), new.company_id)
                .await?;
        }
        if let Some(project) = &new.owner_project_id {
            let project_id = Uuid::parse_str(project).map_err(|_| {
                StoreError::InvalidData("ownerProjectId".to_owned(), project.clone())
            })?;
            self.validate_same_company_ref("projects", "project", Some(project_id), new.company_id)
                .await?;
        }
        let key = new
            .key
            .clone()
            .filter(|text| !text.trim().is_empty())
            .unwrap_or_else(|| new.name.clone());
        let id = new_id();
        let stamp = fmt_time(now());
        let material = serde_json::json!({ "ciphertext": new.ciphertext }).to_string();
        let mut tx = self.pool.begin().await?;
        sqlx::query(
            "INSERT INTO company_secrets (id, company_id, name, scope, ciphertext, version, key, \
             provider, status, managed_mode, external_ref, provider_config_id, description, \
             owner_user_id, user_secret_definition_id, owner_agent_id, owner_project_id, \
             owner_plugin_id, created_by_user_id, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, 1, ?, ?, 'active', 'paperclip_managed', ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(id.to_string())
        .bind(new.company_id.to_string())
        .bind(&new.name)
        .bind(&new.scope)
        .bind(&new.ciphertext)
        .bind(&key)
        .bind(provider)
        .bind(&new.external_ref)
        .bind(&new.provider_config_id)
        .bind(&new.description)
        .bind(&new.owner_user_id)
        .bind(&new.user_secret_definition_id)
        .bind(&new.owner_agent_id)
        .bind(&new.owner_project_id)
        .bind(&new.owner_plugin_id)
        .bind(&new.created_by_user_id)
        .bind(&stamp)
        .bind(&stamp)
        .execute(&mut *tx)
        .await
        .map_err(|e| {
            constraint_conflict(
                e,
                format!(
                    "secret {}/{} already exists for this company",
                    new.scope, new.name
                ),
            )
        })?;
        sqlx::query(
            "INSERT INTO company_secret_versions (id, secret_id, version, material, value_sha256, \
             provider_version_ref, status, fingerprint_sha256, rotation_job_id, \
             created_by_agent_id, created_by_user_id, created_at, revoked_at) \
             VALUES (?, ?, 1, ?, ?, NULL, 'current', ?, NULL, NULL, ?, ?, NULL)",
        )
        .bind(new_id().to_string())
        .bind(id.to_string())
        .bind(&material)
        .bind(&new.value_sha256)
        .bind(&new.fingerprint_sha256)
        .bind(&new.created_by_user_id)
        .bind(&stamp)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        self.get_secret(id)
            .await?
            .ok_or_else(|| StoreError::NotFound(format!("secret {id}")))
    }

    /// Rotate one secret (Phase 12 S3): ciphertext swap, version
    /// bump, prior `current` version superseded, new version row
    /// inserted, `last_rotated_at` stamped — one transaction.
    /// Hashes are caller-computed from the new plaintext.
    pub async fn rotate_secret(
        &self,
        id: Uuid,
        ciphertext: &str,
        value_sha256: &str,
        fingerprint_sha256: &str,
        created_by_user_id: Option<&str>,
        created_by_agent_id: Option<&str>,
    ) -> StoreResult<SecretRow> {
        let mut tx = self.pool.begin().await?;
        let row = sqlx::query("SELECT id,company_id,name,scope,ciphertext,version,created_by_user_id,created_at,updated_at,key,provider,status,managed_mode,external_ref,provider_config_id,description,owner_user_id,user_secret_definition_id,owner_agent_id,owner_project_id,owner_plugin_id,last_resolved_at,last_rotated_at,deleted_at FROM company_secrets WHERE id = ?")
            .bind(id.to_string())
            .fetch_optional(&mut *tx)
            .await?
            .ok_or_else(|| StoreError::NotFound(format!("secret {id}")))?;
        let current = secret_from(&row)?;
        if current.deleted_at.is_some() {
            return Err(StoreError::NotFound(format!("secret {id}")));
        }
        let stamp = fmt_time(now());
        let new_version = current.version + 1;
        sqlx::query(
            "UPDATE company_secret_versions SET status = 'superseded' \
             WHERE secret_id = ? AND status = 'current'",
        )
        .bind(id.to_string())
        .execute(&mut *tx)
        .await?;
        let material = serde_json::json!({ "ciphertext": ciphertext }).to_string();
        sqlx::query(
            "INSERT INTO company_secret_versions (id, secret_id, version, material, value_sha256, \
             provider_version_ref, status, fingerprint_sha256, rotation_job_id, \
             created_by_agent_id, created_by_user_id, created_at, revoked_at) \
             VALUES (?, ?, ?, ?, ?, NULL, 'current', ?, NULL, ?, ?, ?, NULL)",
        )
        .bind(new_id().to_string())
        .bind(id.to_string())
        .bind(new_version)
        .bind(&material)
        .bind(value_sha256)
        .bind(fingerprint_sha256)
        .bind(created_by_agent_id)
        .bind(created_by_user_id)
        .bind(&stamp)
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "UPDATE company_secrets SET ciphertext = ?, version = ?, last_rotated_at = ?, \
             updated_at = ? WHERE id = ?",
        )
        .bind(ciphertext)
        .bind(new_version)
        .bind(&stamp)
        .bind(&stamp)
        .bind(id.to_string())
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        self.get_secret(id)
            .await?
            .ok_or_else(|| StoreError::NotFound(format!("secret {id}")))
    }

    /// Metadata-only secret patch (Phase 12 S3; value rotation
    /// goes through `rotate_secret`, never this op). Present keys
    /// apply: `name`, `key`, `description`, `provider`, `status`,
    /// `managedMode`, `externalRef`, `providerConfigId`,
    /// `ownerUserId`, `userSecretDefinitionId`, `ownerAgentId`,
    /// `ownerProjectId`, `ownerPluginId`. Null clears nullable
    /// fields (description/refs/owners) and is refused for
    /// name/key/provider/status/managedMode. The resulting
    /// owner shape is re-validated against the row scope.
    pub async fn update_secret_metadata(&self, id: Uuid, patch: &Value) -> StoreResult<SecretRow> {
        let current = self
            .get_secret(id)
            .await?
            .ok_or_else(|| StoreError::NotFound(format!("secret {id}")))?;
        fn patched(patch: &Value, key: &str) -> StoreResult<Option<Option<String>>> {
            match patch.get(key) {
                None => Ok(None),
                Some(Value::Null) => Ok(Some(None)),
                Some(Value::String(text)) => Ok(Some(Some(text.clone()))),
                Some(_) => Err(StoreError::InvalidData(
                    key.to_owned(),
                    "must be a string or null".to_owned(),
                )),
            }
        }
        fn required(patch: &Value, key: &str, fallback: &str) -> StoreResult<String> {
            match patched(patch, key)? {
                None => Ok(fallback.to_owned()),
                Some(Some(text)) if !text.trim().is_empty() => Ok(text),
                Some(_) => Err(StoreError::InvalidData(
                    key.to_owned(),
                    "must be a non-empty string".to_owned(),
                )),
            }
        }
        let name = required(patch, "name", &current.name)?;
        let key = required(patch, "key", &current.key)?;
        let provider = required(patch, "provider", &current.provider)?;
        if provider != "local_encrypted" {
            return Err(StoreError::InvalidData(
                "provider".to_owned(),
                format!("unsupported secret provider {provider:?}"),
            ));
        }
        let status = required(patch, "status", &current.status)?;
        let managed_mode = required(patch, "managedMode", &current.managed_mode)?;
        let description = match patched(patch, "description")? {
            None => current.description.clone(),
            Some(cleared) => cleared,
        };
        let external_ref = match patched(patch, "externalRef")? {
            None => current.external_ref.clone(),
            Some(cleared) => cleared,
        };
        let provider_config_id = match patched(patch, "providerConfigId")? {
            None => current.provider_config_id.clone(),
            Some(cleared) => cleared,
        };
        let owner_user_id = match patched(patch, "ownerUserId")? {
            None => current.owner_user_id.clone(),
            Some(cleared) => cleared,
        };
        let user_secret_definition_id = match patched(patch, "userSecretDefinitionId")? {
            None => current.user_secret_definition_id.clone(),
            Some(cleared) => cleared,
        };
        let owner_agent_id = match patched(patch, "ownerAgentId")? {
            None => current.owner_agent_id.clone(),
            Some(cleared) => cleared,
        };
        let owner_project_id = match patched(patch, "ownerProjectId")? {
            None => current.owner_project_id.clone(),
            Some(cleared) => cleared,
        };
        let owner_plugin_id = match patched(patch, "ownerPluginId")? {
            None => current.owner_plugin_id.clone(),
            Some(cleared) => cleared,
        };
        let shape_bad = StoreError::InvalidData(
            "scope".to_owned(),
            "patched owners violate the secret scope shape".to_owned(),
        );
        match current.scope.as_str() {
            "company"
                if owner_user_id.is_some()
                    || user_secret_definition_id.is_some()
                    || owner_agent_id.is_some()
                    || owner_project_id.is_some()
                    || owner_plugin_id.is_some() =>
            {
                return Err(shape_bad);
            }
            "user"
                if owner_user_id
                    .as_deref()
                    .is_none_or(|owner| owner.trim().is_empty())
                    || owner_agent_id.is_some()
                    || owner_project_id.is_some()
                    || owner_plugin_id.is_some() =>
            {
                return Err(shape_bad);
            }
            _ => {}
        }
        sqlx::query(
            "UPDATE company_secrets SET name = ?, key = ?, provider = ?, status = ?, \
             managed_mode = ?, description = ?, external_ref = ?, provider_config_id = ?, \
             owner_user_id = ?, user_secret_definition_id = ?, owner_agent_id = ?, \
             owner_project_id = ?, owner_plugin_id = ?, updated_at = ? WHERE id = ?",
        )
        .bind(&name)
        .bind(&key)
        .bind(&provider)
        .bind(&status)
        .bind(&managed_mode)
        .bind(&description)
        .bind(&external_ref)
        .bind(&provider_config_id)
        .bind(&owner_user_id)
        .bind(&user_secret_definition_id)
        .bind(&owner_agent_id)
        .bind(&owner_project_id)
        .bind(&owner_plugin_id)
        .bind(fmt_time(now()))
        .bind(id.to_string())
        .execute(&self.pool)
        .await
        .map_err(|e| {
            constraint_conflict(
                e,
                format!(
                    "secret {}/{name} already exists for this company",
                    current.scope
                ),
            )
        })?;
        self.get_secret(id)
            .await?
            .ok_or_else(|| StoreError::NotFound(format!("secret {id}")))
    }

    // -- Phase 13 store ops (migrations 0038-0041) ---------------------
    //
    // L-DB lane landed FIRST (phase13 contract section 2): every
    // signature below is the pin server lanes S/I/A/C code
    // against. Store ops enforce DB shapes + transactions only;
    // HTTP gates, per-provider config validation, and envelope
    // mapping stay in the server lanes (InvalidData -> 422,
    // Conflict -> 409, NotFound/None -> 404 at the route).

    /// List provider configs for one company, oldest first
    /// (`created_at ASC, id ASC`). Company-scoped in SQL.
    pub async fn list_provider_configs(
        &self,
        company_id: Uuid,
    ) -> StoreResult<Vec<ProviderConfigRow>> {
        let rows = sqlx::query(
            "SELECT id,company_id,provider,display_name,status,is_default,config,health_status,health_checked_at,health_message,health_details,disabled_at,created_by_agent_id,created_by_user_id,created_at,updated_at FROM company_secret_provider_configs WHERE company_id = ? \
             ORDER BY created_at ASC, id ASC",
        )
        .bind(company_id.to_string())
        .fetch_all(&self.pool)
        .await?;
        rows.iter().map(provider_config_from).collect()
    }

    /// One provider config by id (any company); `None` when
    /// absent. Callers scope by company (cross-company -> 404).
    pub async fn get_provider_config(&self, id: Uuid) -> StoreResult<Option<ProviderConfigRow>> {
        let row = sqlx::query("SELECT id,company_id,provider,display_name,status,is_default,config,health_status,health_checked_at,health_message,health_details,disabled_at,created_by_agent_id,created_by_user_id,created_at,updated_at FROM company_secret_provider_configs WHERE id = ?")
            .bind(id.to_string())
            .fetch_optional(&self.pool)
            .await?;
        match row {
            Some(row) => Ok(Some(provider_config_from(&row)?)),
            None => Ok(None),
        }
    }

    /// Insert a provider config in one transaction: when
    /// `is_default` is effective, same-(company, provider)
    /// defaults are cleared first, so the 0038 partial-unique
    /// can never fire. Effective `disabled`/`coming_soon`
    /// statuses force `is_default = false` (store backstop for
    /// the contract T1 rule; the route still 422s). `status:
    /// None` means `ready`. Blank provider/display name ->
    /// `InvalidData`. Unknown company -> `Conflict` (FK).
    pub async fn create_provider_config(
        &self,
        new: NewProviderConfig,
    ) -> StoreResult<ProviderConfigRow> {
        if new.provider.trim().is_empty() {
            return Err(p13_invalid(
                "provider",
                "provider must be a non-empty string",
            ));
        }
        if new.display_name.trim().is_empty() {
            return Err(p13_invalid(
                "displayName",
                "display name must be a non-empty string",
            ));
        }
        let status = new
            .status
            .clone()
            .filter(|text| !text.trim().is_empty())
            .unwrap_or_else(|| "ready".to_owned());
        let is_default = new.is_default && !p13_locked_status(&status);
        let id = new_id();
        let stamp = fmt_time(now());
        let mut tx = self.pool.begin().await?;
        if is_default {
            sqlx::query(
                "UPDATE company_secret_provider_configs SET is_default = 0, updated_at = ? \
                 WHERE company_id = ? AND provider = ? AND is_default = 1",
            )
            .bind(&stamp)
            .bind(new.company_id.to_string())
            .bind(&new.provider)
            .execute(&mut *tx)
            .await?;
        }
        sqlx::query(
            "INSERT INTO company_secret_provider_configs (id, company_id, provider, \
             display_name, status, is_default, config, health_status, health_checked_at, \
             health_message, health_details, disabled_at, created_by_agent_id, \
             created_by_user_id, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, NULL, NULL, NULL, NULL, NULL, ?, ?, ?, ?)",
        )
        .bind(id.to_string())
        .bind(new.company_id.to_string())
        .bind(&new.provider)
        .bind(&new.display_name)
        .bind(&status)
        .bind(i64::from(is_default))
        .bind(new.config.to_string())
        .bind(&new.created_by_agent_id)
        .bind(&new.created_by_user_id)
        .bind(&stamp)
        .bind(&stamp)
        .execute(&mut *tx)
        .await
        .map_err(|e| constraint_conflict(e, "provider config conflicts".to_owned()))?;
        tx.commit().await?;
        self.get_provider_config(id)
            .await?
            .ok_or_else(|| StoreError::NotFound(format!("provider config {id}")))
    }

    /// Patch one provider config; `None` when absent. Supported
    /// keys (camelCase): `displayName`, `status`, `isDefault`,
    /// `config`. Unknown keys are ignored (house precedent).
    /// Null/blank `displayName`/`status` -> `InvalidData`; null
    /// `config` stores `{}`; non-bool `isDefault` ->
    /// `InvalidData`. Effective `disabled`/`coming_soon`
    /// clears `isDefault`; effective `isDefault = true` clears
    /// same-(company, provider) defaults in the same
    /// transaction. Route lanes still enforce the coming-soon
    /// unlock lock with 422 (contract T1).
    pub async fn update_provider_config(
        &self,
        id: Uuid,
        patch: &Value,
    ) -> StoreResult<Option<ProviderConfigRow>> {
        let mut tx = self.pool.begin().await?;
        let Some(row) = sqlx::query("SELECT id,company_id,provider,display_name,status,is_default,config,health_status,health_checked_at,health_message,health_details,disabled_at,created_by_agent_id,created_by_user_id,created_at,updated_at FROM company_secret_provider_configs WHERE id = ?")
            .bind(id.to_string())
            .fetch_optional(&mut *tx)
            .await?
        else {
            return Ok(None);
        };
        let current = provider_config_from(&row)?;
        let display_name = match patch.get("displayName") {
            None => current.display_name.clone(),
            Some(Value::String(text)) if !text.trim().is_empty() => text.clone(),
            Some(_) => {
                return Err(p13_invalid("displayName", "must be a non-empty string"));
            }
        };
        let status = match patch.get("status") {
            None => current.status.clone(),
            Some(Value::String(text)) if !text.trim().is_empty() => text.clone(),
            Some(_) => {
                return Err(p13_invalid("status", "must be a non-empty string"));
            }
        };
        let is_default_requested = match patch.get("isDefault") {
            None => current.is_default,
            Some(Value::Bool(flag)) => *flag,
            Some(_) => {
                return Err(p13_invalid("isDefault", "must be a boolean"));
            }
        };
        let is_default = is_default_requested && !p13_locked_status(&status);
        let config_text = match patch.get("config") {
            None => current.config.to_string(),
            Some(Value::Null) => "{}".to_owned(),
            Some(value) => value.to_string(),
        };
        let stamp = fmt_time(now());
        if is_default {
            sqlx::query(
                "UPDATE company_secret_provider_configs SET is_default = 0, updated_at = ? \
                 WHERE company_id = ? AND provider = ? AND is_default = 1 AND id != ?",
            )
            .bind(&stamp)
            .bind(current.company_id.to_string())
            .bind(&current.provider)
            .bind(id.to_string())
            .execute(&mut *tx)
            .await?;
        }
        sqlx::query(
            "UPDATE company_secret_provider_configs SET display_name = ?, status = ?, \
             is_default = ?, config = ?, updated_at = ? WHERE id = ?",
        )
        .bind(&display_name)
        .bind(&status)
        .bind(i64::from(is_default))
        .bind(&config_text)
        .bind(&stamp)
        .bind(id.to_string())
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        self.get_provider_config(id).await
    }

    /// Hard-delete one provider config and null every
    /// reference in the same transaction: `company_secrets.
    /// provider_config_id` (T1) and `user_secret_definitions.
    /// provider_config_id` (T2 extension, contract ADJ-1).
    /// Nulled rows get a fresh `updated_at`. Returns the
    /// deleted row; `None` when absent.
    pub async fn delete_provider_config(&self, id: Uuid) -> StoreResult<Option<ProviderConfigRow>> {
        let mut tx = self.pool.begin().await?;
        let Some(row) = sqlx::query("SELECT id,company_id,provider,display_name,status,is_default,config,health_status,health_checked_at,health_message,health_details,disabled_at,created_by_agent_id,created_by_user_id,created_at,updated_at FROM company_secret_provider_configs WHERE id = ?")
            .bind(id.to_string())
            .fetch_optional(&mut *tx)
            .await?
        else {
            return Ok(None);
        };
        let deleted = provider_config_from(&row)?;
        let stamp = fmt_time(now());
        sqlx::query("DELETE FROM company_secret_provider_configs WHERE id = ?")
            .bind(id.to_string())
            .execute(&mut *tx)
            .await?;
        sqlx::query(
            "UPDATE company_secrets SET provider_config_id = NULL, updated_at = ? \
             WHERE provider_config_id = ?",
        )
        .bind(&stamp)
        .bind(id.to_string())
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "UPDATE user_secret_definitions SET provider_config_id = NULL, updated_at = ? \
             WHERE provider_config_id = ?",
        )
        .bind(&stamp)
        .bind(id.to_string())
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(Some(deleted))
    }

    /// Make one config the (company, provider) default in one
    /// transaction (siblings cleared first). `None` when
    /// absent. A `disabled`/`coming_soon` config ->
    /// `InvalidData` (route maps to 422; mirrors the create
    /// lock).
    pub async fn set_default_provider_config(
        &self,
        id: Uuid,
    ) -> StoreResult<Option<ProviderConfigRow>> {
        let mut tx = self.pool.begin().await?;
        let Some(row) = sqlx::query("SELECT id,company_id,provider,display_name,status,is_default,config,health_status,health_checked_at,health_message,health_details,disabled_at,created_by_agent_id,created_by_user_id,created_at,updated_at FROM company_secret_provider_configs WHERE id = ?")
            .bind(id.to_string())
            .fetch_optional(&mut *tx)
            .await?
        else {
            return Ok(None);
        };
        let current = provider_config_from(&row)?;
        if p13_locked_status(&current.status) {
            return Err(p13_invalid(
                "status",
                "locked provider configs cannot become default",
            ));
        }
        let stamp = fmt_time(now());
        sqlx::query(
            "UPDATE company_secret_provider_configs SET is_default = 0, updated_at = ? \
             WHERE company_id = ? AND provider = ? AND is_default = 1 AND id != ?",
        )
        .bind(&stamp)
        .bind(current.company_id.to_string())
        .bind(&current.provider)
        .bind(id.to_string())
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "UPDATE company_secret_provider_configs SET is_default = 1, updated_at = ? \
             WHERE id = ?",
        )
        .bind(&stamp)
        .bind(id.to_string())
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        self.get_provider_config(id).await
    }

    /// Persist one per-config health result: `health_status`,
    /// `health_message`, `health_details` (JSON text, null
    /// clears), `health_checked_at`, and `updated_at` all
    /// move to the checked stamp. `checked_at` must parse as
    /// RFC3339 (`InvalidData` otherwise) and is stored
    /// canonically. Missing config -> `NotFound`.
    pub async fn update_provider_config_health(
        &self,
        id: Uuid,
        status: &str,
        message: Option<&str>,
        details_json: Option<&Value>,
        checked_at: &str,
    ) -> StoreResult<()> {
        let stamp = fmt_time(parse_time("checked_at", checked_at)?);
        let res = sqlx::query(
            "UPDATE company_secret_provider_configs SET health_status = ?, \
             health_message = ?, health_details = ?, health_checked_at = ?, updated_at = ? \
             WHERE id = ?",
        )
        .bind(status)
        .bind(message)
        .bind(details_json.map(Value::to_string))
        .bind(&stamp)
        .bind(&stamp)
        .bind(id.to_string())
        .execute(&self.pool)
        .await?;
        if res.rows_affected() == 0 {
            return Err(StoreError::NotFound(format!("provider config {id}")));
        }
        Ok(())
    }

    /// Create a user-secret definition (migration 0039).
    /// `key`/`name` are trimmed; blank -> `InvalidData`.
    /// Defaults: `status = active`, `provider =
    /// local_encrypted`, `managed_mode = paperclip_managed`.
    /// Duplicate live `(company, key)` -> `Conflict` (the 0039
    /// partial-unique backstop). Unknown company -> `Conflict`
    /// (FK). Provider-config selectability is the route lane's
    /// gate (contract T2); the store keeps the plain-TEXT ref.
    pub async fn create_user_secret_definition(
        &self,
        new: NewUserSecretDefinition,
    ) -> StoreResult<UserSecretDefinitionRow> {
        let key = new.key.trim().to_owned();
        let name = new.name.trim().to_owned();
        if key.is_empty() {
            return Err(p13_invalid("key", "key must be a non-empty string"));
        }
        if name.is_empty() {
            return Err(p13_invalid("name", "name must be a non-empty string"));
        }
        let status = new
            .status
            .clone()
            .filter(|text| !text.trim().is_empty())
            .unwrap_or_else(|| "active".to_owned());
        let provider = new
            .provider
            .clone()
            .filter(|text| !text.trim().is_empty())
            .unwrap_or_else(|| "local_encrypted".to_owned());
        let managed_mode = new
            .managed_mode
            .clone()
            .filter(|text| !text.trim().is_empty())
            .unwrap_or_else(|| "paperclip_managed".to_owned());
        let id = new_id();
        let stamp = fmt_time(now());
        sqlx::query(
            "INSERT INTO user_secret_definitions (id, company_id, key, name, description, \
             status, provider, managed_mode, provider_config_id, provider_metadata, \
             usage_guidance, created_by_agent_id, created_by_user_id, updated_by_agent_id, \
             updated_by_user_id, deleted_at, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, NULL, NULL, NULL, ?, ?)",
        )
        .bind(id.to_string())
        .bind(new.company_id.to_string())
        .bind(&key)
        .bind(&name)
        .bind(&new.description)
        .bind(&status)
        .bind(&provider)
        .bind(&managed_mode)
        .bind(&new.provider_config_id)
        .bind(new.provider_metadata.as_ref().map(Value::to_string))
        .bind(&new.usage_guidance)
        .bind(&new.created_by_agent_id)
        .bind(&new.created_by_user_id)
        .bind(&stamp)
        .bind(&stamp)
        .execute(&self.pool)
        .await
        .map_err(|e| {
            constraint_conflict(
                e,
                format!("user secret definition {key} already exists for this company"),
            )
        })?;
        self.get_user_secret_definition(new.company_id, id)
            .await?
            .ok_or_else(|| StoreError::NotFound(format!("user secret definition {id}")))
    }

    /// One live definition by `(company, id)`; soft-deleted
    /// rows read as `None` (callers 404). Cross-company ->
    /// `None`.
    pub async fn get_user_secret_definition(
        &self,
        company_id: Uuid,
        id: Uuid,
    ) -> StoreResult<Option<UserSecretDefinitionRow>> {
        let row = sqlx::query(
            "SELECT id,company_id,key,name,description,status,provider,managed_mode,provider_config_id,provider_metadata,usage_guidance,created_by_agent_id,created_by_user_id,updated_by_agent_id,updated_by_user_id,deleted_at,created_at,updated_at FROM user_secret_definitions \
             WHERE company_id = ? AND id = ? AND deleted_at IS NULL",
        )
        .bind(company_id.to_string())
        .bind(id.to_string())
        .fetch_optional(&self.pool)
        .await?;
        match row {
            Some(row) => Ok(Some(user_secret_definition_from(&row)?)),
            None => Ok(None),
        }
    }

    /// One live definition by `(company, key)` (exact key,
    /// `deleted_at IS NULL`); inactive rows still resolve —
    /// the caller gates on `status`. `None` when absent,
    /// deleted, or cross-company.
    pub async fn get_user_secret_definition_by_key(
        &self,
        company_id: Uuid,
        key: &str,
    ) -> StoreResult<Option<UserSecretDefinitionRow>> {
        let row = sqlx::query(
            "SELECT id,company_id,key,name,description,status,provider,managed_mode,provider_config_id,provider_metadata,usage_guidance,created_by_agent_id,created_by_user_id,updated_by_agent_id,updated_by_user_id,deleted_at,created_at,updated_at FROM user_secret_definitions \
             WHERE company_id = ? AND key = ? AND deleted_at IS NULL",
        )
        .bind(company_id.to_string())
        .bind(key)
        .fetch_optional(&self.pool)
        .await?;
        match row {
            Some(row) => Ok(Some(user_secret_definition_from(&row)?)),
            None => Ok(None),
        }
    }

    /// Live definitions for one company, newest first
    /// (`created_at DESC, id DESC`; contract "desc" pin).
    pub async fn list_user_secret_definitions(
        &self,
        company_id: Uuid,
    ) -> StoreResult<Vec<UserSecretDefinitionRow>> {
        let rows = sqlx::query(
            "SELECT id,company_id,key,name,description,status,provider,managed_mode,provider_config_id,provider_metadata,usage_guidance,created_by_agent_id,created_by_user_id,updated_by_agent_id,updated_by_user_id,deleted_at,created_at,updated_at FROM user_secret_definitions \
             WHERE company_id = ? AND deleted_at IS NULL \
             ORDER BY created_at DESC, id DESC",
        )
        .bind(company_id.to_string())
        .fetch_all(&self.pool)
        .await?;
        rows.iter().map(user_secret_definition_from).collect()
    }

    /// Patch one live definition; `None` when absent/deleted
    /// or cross-company. Supported keys: `name`,
    /// `description`, `status`, `providerConfigId`,
    /// `providerMetadata`, `usageGuidance`,
    /// `updatedByAgentId`, `updatedByUserId`. Present
    /// `key`/`provider`/`managedMode` -> `InvalidData` (the
    /// upstream update schema excludes them; contract T2 —
    /// the store backstops the route's 422). `status =
    /// "deleted"` delegates to
    /// `soft_delete_user_secret_definition` with the patch's
    /// `updatedBy*` actor. Null clears nullable fields;
    /// blank `name`/`status` -> `InvalidData`.
    pub async fn update_user_secret_definition(
        &self,
        company_id: Uuid,
        id: Uuid,
        patch: &Value,
    ) -> StoreResult<Option<UserSecretDefinitionRow>> {
        for forbidden in ["key", "provider", "managedMode"] {
            if patch.get(forbidden).is_some() {
                let bad = p13_invalid(forbidden, "field is not updatable");
                return Err(bad);
            }
        }
        if patch.get("status").and_then(Value::as_str) == Some("deleted") {
            let updated_by_user = patch.get("updatedByUserId").and_then(Value::as_str);
            let updated_by_agent = patch.get("updatedByAgentId").and_then(Value::as_str);
            return self
                .soft_delete_user_secret_definition(
                    company_id,
                    id,
                    updated_by_user,
                    updated_by_agent,
                )
                .await;
        }
        let Some(current) = self.get_user_secret_definition(company_id, id).await? else {
            return Ok(None);
        };
        fn patched_text(patch: &Value, key: &str) -> StoreResult<Option<Option<String>>> {
            match patch.get(key) {
                None => Ok(None),
                Some(Value::Null) => Ok(Some(None)),
                Some(Value::String(text)) => Ok(Some(Some(text.clone()))),
                Some(_) => Err(p13_invalid(key, "must be a string or null")),
            }
        }
        let name = match patched_text(patch, "name")? {
            None => current.name.clone(),
            Some(Some(text)) if !text.trim().is_empty() => text,
            Some(_) => return Err(p13_invalid("name", "must be a non-empty string")),
        };
        let status = match patched_text(patch, "status")? {
            None => current.status.clone(),
            Some(Some(text)) if !text.trim().is_empty() => text,
            Some(_) => return Err(p13_invalid("status", "must be a non-empty string")),
        };
        let description = match patched_text(patch, "description")? {
            None => current.description.clone(),
            Some(cleared) => cleared,
        };
        let provider_config_id = match patched_text(patch, "providerConfigId")? {
            None => current.provider_config_id.clone(),
            Some(cleared) => cleared,
        };
        let usage_guidance = match patched_text(patch, "usageGuidance")? {
            None => current.usage_guidance.clone(),
            Some(cleared) => cleared,
        };
        let updated_by_agent = match patched_text(patch, "updatedByAgentId")? {
            None => current.updated_by_agent_id.clone(),
            Some(cleared) => cleared,
        };
        let updated_by_user = match patched_text(patch, "updatedByUserId")? {
            None => current.updated_by_user_id.clone(),
            Some(cleared) => cleared,
        };
        let provider_metadata = match patch.get("providerMetadata") {
            None => current.provider_metadata.clone(),
            Some(Value::Null) => None,
            Some(value) => Some(value.clone()),
        };
        sqlx::query(
            "UPDATE user_secret_definitions SET name = ?, description = ?, status = ?, \
             provider_config_id = ?, provider_metadata = ?, usage_guidance = ?, \
             updated_by_agent_id = ?, updated_by_user_id = ?, updated_at = ? \
             WHERE company_id = ? AND id = ? AND deleted_at IS NULL",
        )
        .bind(&name)
        .bind(&description)
        .bind(&status)
        .bind(&provider_config_id)
        .bind(provider_metadata.as_ref().map(Value::to_string))
        .bind(&usage_guidance)
        .bind(&updated_by_agent)
        .bind(&updated_by_user)
        .bind(fmt_time(now()))
        .bind(company_id.to_string())
        .bind(id.to_string())
        .execute(&self.pool)
        .await?;
        self.get_user_secret_definition(company_id, id).await
    }

    /// Soft-delete one definition atomically (contract T2):
    /// every user-scope value of the definition is removed
    /// with its version rows, then the definition row is kept
    /// with `status = deleted`, `deleted_at = now`, and
    /// `key = '{key}__deleted__{id}'` (frees the live key
    /// slot). Returns the deleted row (read back including
    /// the tombstone); `None` when absent/already deleted or
    /// cross-company. Either actor param may be `None`; both
    /// are stamped as given.
    pub async fn soft_delete_user_secret_definition(
        &self,
        company_id: Uuid,
        id: Uuid,
        updated_by_user_id: Option<&str>,
        updated_by_agent_id: Option<&str>,
    ) -> StoreResult<Option<UserSecretDefinitionRow>> {
        let mut tx = self.pool.begin().await?;
        let conn = &mut *tx;
        let Some(row) = sqlx::query(
            "SELECT id,company_id,key,name,description,status,provider,managed_mode,provider_config_id,provider_metadata,usage_guidance,created_by_agent_id,created_by_user_id,updated_by_agent_id,updated_by_user_id,deleted_at,created_at,updated_at FROM user_secret_definitions \
             WHERE company_id = ? AND id = ? AND deleted_at IS NULL",
        )
        .bind(company_id.to_string())
        .bind(id.to_string())
        .fetch_optional(&mut *conn)
        .await?
        else {
            return Ok(None);
        };
        let current = user_secret_definition_from(&row)?;
        sqlx::query(
            "DELETE FROM company_secret_versions WHERE secret_id IN \
             (SELECT id FROM company_secrets \
              WHERE company_id = ? AND user_secret_definition_id = ? AND scope = 'user')",
        )
        .bind(company_id.to_string())
        .bind(id.to_string())
        .execute(&mut *conn)
        .await?;
        sqlx::query(
            "DELETE FROM company_secrets \
             WHERE company_id = ? AND user_secret_definition_id = ? AND scope = 'user'",
        )
        .bind(company_id.to_string())
        .bind(id.to_string())
        .execute(&mut *conn)
        .await?;
        let stamp = fmt_time(now());
        let tombstone_key = format!("{}__deleted__{}", current.key, current.id);
        sqlx::query(
            "UPDATE user_secret_definitions SET key = ?, status = 'deleted', \
             deleted_at = ?, updated_by_user_id = ?, updated_by_agent_id = ?, \
             updated_at = ? WHERE company_id = ? AND id = ?",
        )
        .bind(&tombstone_key)
        .bind(&stamp)
        .bind(updated_by_user_id)
        .bind(updated_by_agent_id)
        .bind(&stamp)
        .bind(company_id.to_string())
        .bind(id.to_string())
        .execute(&mut *conn)
        .await?;
        tx.commit().await?;
        let row = sqlx::query("SELECT id,company_id,key,name,description,status,provider,managed_mode,provider_config_id,provider_metadata,usage_guidance,created_by_agent_id,created_by_user_id,updated_by_agent_id,updated_by_user_id,deleted_at,created_at,updated_at FROM user_secret_definitions WHERE id = ?")
            .bind(id.to_string())
            .fetch_optional(&self.pool)
            .await?;
        match row {
            Some(row) => Ok(Some(user_secret_definition_from(&row)?)),
            None => Ok(None),
        }
    }

    /// The owner's live user-scope value for one definition
    /// (`scope = user`, owner + definition match,
    /// `deleted_at IS NULL`); `None` otherwise. Composes the
    /// 0036 wide rows — creation/rotation stay on
    /// `create_secret_wide` / `rotate_secret`.
    pub async fn get_user_secret_value(
        &self,
        company_id: Uuid,
        owner_user_id: &str,
        definition_id: Uuid,
    ) -> StoreResult<Option<SecretRow>> {
        let row = sqlx::query(
            "SELECT id,company_id,name,scope,ciphertext,version,created_by_user_id,created_at,updated_at,key,provider,status,managed_mode,external_ref,provider_config_id,description,owner_user_id,user_secret_definition_id,owner_agent_id,owner_project_id,owner_plugin_id,last_resolved_at,last_rotated_at,deleted_at FROM company_secrets \
             WHERE company_id = ? AND scope = 'user' AND owner_user_id = ? \
             AND user_secret_definition_id = ? AND deleted_at IS NULL",
        )
        .bind(company_id.to_string())
        .bind(owner_user_id)
        .bind(definition_id.to_string())
        .fetch_optional(&self.pool)
        .await?;
        match row {
            Some(row) => Ok(Some(secret_from(&row)?)),
            None => Ok(None),
        }
    }

    /// All live user-scope values owned by one user in one
    /// company, oldest first (`created_at ASC, id ASC`).
    pub async fn list_user_secret_values(
        &self,
        company_id: Uuid,
        owner_user_id: &str,
    ) -> StoreResult<Vec<SecretRow>> {
        let rows = sqlx::query(
            "SELECT id,company_id,name,scope,ciphertext,version,created_by_user_id,created_at,updated_at,key,provider,status,managed_mode,external_ref,provider_config_id,description,owner_user_id,user_secret_definition_id,owner_agent_id,owner_project_id,owner_plugin_id,last_resolved_at,last_rotated_at,deleted_at FROM company_secrets \
             WHERE company_id = ? AND scope = 'user' AND owner_user_id = ? \
             AND deleted_at IS NULL ORDER BY created_at ASC, id ASC",
        )
        .bind(company_id.to_string())
        .bind(owner_user_id)
        .fetch_all(&self.pool)
        .await?;
        rows.iter().map(secret_from).collect()
    }

    /// Active user-member principal ids for one company,
    /// ordered by principal id (coverage input, contract T2).
    pub async fn list_active_user_member_ids(&self, company_id: Uuid) -> StoreResult<Vec<String>> {
        let rows = sqlx::query_scalar::<_, String>(
            "SELECT principal_id FROM company_memberships \
             WHERE company_id = ? AND principal_type = 'user' AND status = 'active' \
             ORDER BY principal_id ASC",
        )
        .bind(company_id.to_string())
        .fetch_all(&self.pool)
        .await?;
        Ok(rows)
    }

    /// Coverage counts for one live definition (contract T2
    /// exact formula): members are active user memberships;
    /// values are live user-scope rows for the definition;
    /// `configuredCount` counts members owning an `active`
    /// value, `inactiveCount` counts members owning a
    /// non-active value, `missingCount = max(0, members -
    /// configured - inactive)`; values owned by non-members
    /// count nowhere. Returns `{definitionId,
    /// configuredCount, inactiveCount, missingCount}` or
    /// `None` when the definition is absent/deleted/
    /// cross-company.
    pub async fn get_user_secret_coverage(
        &self,
        company_id: Uuid,
        definition_id: Uuid,
    ) -> StoreResult<Option<Value>> {
        if self
            .get_user_secret_definition(company_id, definition_id)
            .await?
            .is_none()
        {
            return Ok(None);
        }
        let members = self.list_active_user_member_ids(company_id).await?;
        let member_set: std::collections::BTreeSet<&str> =
            members.iter().map(String::as_str).collect();
        let rows = sqlx::query(
            "SELECT owner_user_id, status FROM company_secrets \
             WHERE company_id = ? AND scope = 'user' \
             AND user_secret_definition_id = ? AND deleted_at IS NULL",
        )
        .bind(company_id.to_string())
        .bind(definition_id.to_string())
        .fetch_all(&self.pool)
        .await?;
        let mut configured: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
        let mut inactive: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
        for row in &rows {
            let owner = opt_text(row, "owner_user_id")?.unwrap_or_default();
            if !member_set.contains(owner.as_str()) {
                continue;
            }
            if text(row, "status")? == "active" {
                configured.insert(owner);
            } else {
                inactive.insert(owner);
            }
        }
        // An owner with both shapes (impossible under the 0038
        // backstop, defensive): configured wins.
        let configured_count = configured.len() as i64;
        let inactive_count = inactive.difference(&configured).count() as i64;
        let missing = (members.len() as i64 - configured_count - inactive_count).max(0);
        Ok(Some(serde_json::json!({
            "definitionId": definition_id.to_string(),
            "configuredCount": configured_count,
            "inactiveCount": inactive_count,
            "missingCount": missing,
        })))
    }

    // -- user secret declarations (Phase 21 C1, migration 0045) -----
    //
    // Store row + sync/lookup ops mirroring upstream
    // `syncUserSecretDeclarationsForTarget` (secrets.ts) and the
    // declaration lookup inside `resolveUserSecretValue`. No
    // route writes declarations this phase (contract pin 4):
    // the sync op is seeded by tests / future writer slices.

    /// Sync one target's declarations in ONE serialized
    /// transaction (`BEGIN IMMEDIATE` on SQLite,
    /// per-company `pg_advisory_xact_lock` on Postgres — the
    /// Phase-20 `rename_company_skill` house pattern).
    /// Signature: `sync_user_secret_declarations_for_target(
    /// &self, company_id: Uuid, target_type: &str,
    /// target_id: &str, refs: &[UserSecretDeclarationRef],
    /// replace_all: bool, path_prefix: Option<&str>)
    /// -> StoreResult<Value>` returning the normalized refs
    /// as a JSON array (`{definitionId, configPath, envKey,
    /// versionSelector, required, allowMissingOverride,
    /// label}` — upstream `normalizedRefs`). Every
    /// `definition_id` must name a live definition of the
    /// company (absent/foreign/soft-deleted ⇒
    /// `NotFound`, zero writes — upstream resolves-or-404s).
    /// Defaults: `version_selector` None/blank ⇒ `latest`,
    /// `required` None ⇒ true, `allow_missing_override`
    /// None ⇒ false, `label` None ⇒ NULL. Blank
    /// `config_path`/`env_key` ⇒ `InvalidData`. The DELETE
    /// clears all rows for `(company, target)` when
    /// `replace_all`, else only rows whose `config_path`
    /// matches `'{path_prefix}.%'` (`path_prefix` None/blank
    /// ⇒ `env`; exact case-sensitive prefix match, identical
    /// on SQLite and Postgres). All refs then insert (empty refs =
    /// delete-only); a unique `(company, target,
    /// config_path)` collision ⇒ `Conflict` via
    /// `constraint_conflict` and the whole transaction
    /// rolls back. Ids/timestamps are store-generated.
    pub async fn sync_user_secret_declarations_for_target(
        &self,
        company_id: Uuid,
        target_type: &str,
        target_id: &str,
        refs: &[UserSecretDeclarationRef],
        replace_all: bool,
        path_prefix: Option<&str>,
    ) -> StoreResult<Value> {
        for reference in refs {
            if reference.config_path.trim().is_empty() {
                return Err(p13_invalid(
                    "configPath",
                    "configPath must be a non-empty string",
                ));
            }
            if reference.env_key.trim().is_empty() {
                return Err(p13_invalid("envKey", "envKey must be a non-empty string"));
            }
        }
        let mut tx = if self.sqlite {
            self.pool.begin_with("BEGIN IMMEDIATE").await?
        } else {
            let mut tx = self.pool.begin().await?;
            sqlx::query("SELECT pg_advisory_xact_lock(hashtext(?)::bigint)")
                .bind(format!("sync_user_secret_declarations:{company_id}"))
                .execute(&mut *tx)
                .await?;
            tx
        };
        let conn = &mut *tx;
        for reference in refs {
            let found = sqlx::query(
                "SELECT id FROM user_secret_definitions \
                 WHERE company_id = ? AND id = ? AND deleted_at IS NULL",
            )
            .bind(company_id.to_string())
            .bind(reference.definition_id.to_string())
            .fetch_optional(&mut *conn)
            .await?;
            if found.is_none() {
                return Err(StoreError::NotFound(format!(
                    "user secret definition {}",
                    reference.definition_id
                )));
            }
        }
        if replace_all {
            sqlx::query(
                "DELETE FROM user_secret_declarations \
                 WHERE company_id = ? AND target_type = ? AND target_id = ?",
            )
            .bind(company_id.to_string())
            .bind(target_type)
            .bind(target_id)
            .execute(&mut *conn)
            .await?;
        } else {
            let prefix = path_prefix
                .filter(|text| !text.trim().is_empty())
                .unwrap_or("env");
            // Exact prefix match via substr equality, NOT LIKE:
            // SQLite LIKE is ASCII case-insensitive while Postgres
            // LIKE is not, so `LIKE '{prefix}.%'` would delete
            // case-variant paths (`ENV.*`) on SQLite only.
            sqlx::query(
                "DELETE FROM user_secret_declarations \
                 WHERE company_id = ? AND target_type = ? AND target_id = ? \
                 AND substr(config_path, 1, length(?) + 1) = ? || '.'",
            )
            .bind(company_id.to_string())
            .bind(target_type)
            .bind(target_id)
            .bind(prefix)
            .bind(prefix)
            .execute(&mut *conn)
            .await?;
        }
        let stamp = fmt_time(now());
        let mut normalized: Vec<Value> = Vec::with_capacity(refs.len());
        for reference in refs {
            let version_selector = reference
                .version_selector
                .clone()
                .filter(|text| !text.trim().is_empty())
                .unwrap_or_else(|| "latest".to_owned());
            let required = reference.required.unwrap_or(true);
            let allow_missing_override = reference.allow_missing_override.unwrap_or(false);
            sqlx::query(
                "INSERT INTO user_secret_declarations (id, company_id, \
                 user_secret_definition_id, target_type, target_id, config_path, \
                 env_key, version_selector, required, allow_missing_override, \
                 label, created_at, updated_at) \
                 VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
            )
            .bind(new_id().to_string())
            .bind(company_id.to_string())
            .bind(reference.definition_id.to_string())
            .bind(target_type)
            .bind(target_id)
            .bind(&reference.config_path)
            .bind(&reference.env_key)
            .bind(&version_selector)
            .bind(i64::from(required))
            .bind(i64::from(allow_missing_override))
            .bind(&reference.label)
            .bind(&stamp)
            .bind(&stamp)
            .execute(&mut *conn)
            .await
            .map_err(|e| {
                constraint_conflict(
                    e,
                    format!(
                        "user secret declaration already exists for config path {}",
                        reference.config_path
                    ),
                )
            })?;
            normalized.push(serde_json::json!({
                "definitionId": reference.definition_id.to_string(),
                "configPath": reference.config_path,
                "envKey": reference.env_key,
                "versionSelector": version_selector,
                "required": required,
                "allowMissingOverride": allow_missing_override,
                "label": reference.label,
            }));
        }
        tx.commit().await?;
        Ok(Value::Array(normalized))
    }

    /// One declaration by `(company, definition, target,
    /// config_path)` — the mediation read (contract pin
    /// 2(b)); explicit-column SELECT, company-scoped;
    /// absent/cross-company ⇒ `None`.
    pub async fn get_user_secret_declaration(
        &self,
        company_id: Uuid,
        definition_id: Uuid,
        target_type: &str,
        target_id: &str,
        config_path: &str,
    ) -> StoreResult<Option<UserSecretDeclarationRow>> {
        let row = sqlx::query(
            "SELECT id,company_id,user_secret_definition_id,target_type,target_id,config_path,env_key,version_selector,required,allow_missing_override,label,created_at,updated_at FROM user_secret_declarations \
             WHERE company_id = ? AND user_secret_definition_id = ? \
             AND target_type = ? AND target_id = ? AND config_path = ?",
        )
        .bind(company_id.to_string())
        .bind(definition_id.to_string())
        .bind(target_type)
        .bind(target_id)
        .bind(config_path)
        .fetch_optional(&self.pool)
        .await?;
        match row {
            Some(row) => Ok(Some(user_secret_declaration_from(&row)?)),
            None => Ok(None),
        }
    }

    /// Proposer-keyed declaration fallback for a source
    /// config path (coordinator amendment B21-2; upstream
    /// `createBinding` declaration join,
    /// secret-proposals.ts): the declaration for
    /// `(company, 'agent', agent_id, config_path)` joined to
    /// the responsible user's live active user-scope value
    /// of that definition. Returns the value's secret id
    /// (upstream `rows[0].secretId`); wrong owner / inactive
    /// / absent ⇒ `None` (the route answers the upstream
    /// 404, never an oracle).
    pub async fn find_user_secret_declaration_source_secret_id(
        &self,
        company_id: Uuid,
        agent_id: Uuid,
        responsible_user_id: &str,
        config_path: &str,
    ) -> StoreResult<Option<Uuid>> {
        let row = sqlx::query(
            "SELECT cs.id AS secret_id FROM user_secret_declarations d \
             JOIN company_secrets cs \
               ON cs.company_id = ? AND cs.scope = 'user' \
               AND cs.owner_user_id = ? \
               AND cs.user_secret_definition_id = d.user_secret_definition_id \
               AND cs.status = 'active' AND cs.deleted_at IS NULL \
             WHERE d.company_id = ? AND d.target_type = 'agent' \
               AND d.target_id = ? AND d.config_path = ? \
             ORDER BY cs.created_at ASC, cs.id ASC LIMIT 1",
        )
        .bind(company_id.to_string())
        .bind(responsible_user_id)
        .bind(company_id.to_string())
        .bind(agent_id.to_string())
        .bind(config_path)
        .fetch_optional(&self.pool)
        .await?;
        match row {
            Some(row) => Ok(Some(parse_uuid("secret_id", &text(&row, "secret_id")?)?)),
            None => Ok(None),
        }
    }

    // -- issue presence (Phase 13 T3 wave B, migration 0040) ---------
    //
    // Activity rows are written in the same transaction as the
    // presence write (actor_type `user`, entity `issue`):
    // `issue.read_marked` / `issue.read_unmarked` /
    // `issue.inbox_archived` / `issue.inbox_unarchived`.
    // Unread/unarchive log only when a row actually existed.

    /// Upsert the read state keeping the GREATEST `last_read_at`
    /// (monotonic; an older stamp never rewinds). `last_read_at`
    /// must parse as RFC3339 (`InvalidData` otherwise) and is
    /// stored canonically. Returns the row projection
    /// `{id, companyId, issueId, userId, lastReadAt, createdAt,
    /// updatedAt}`. Missing/cross-company issue ->
    /// `NotFound`; missing company -> `Conflict` (FK).
    pub async fn mark_read(
        &self,
        company_id: Uuid,
        issue_id: Uuid,
        user_id: &str,
        last_read_at: &str,
    ) -> StoreResult<Value> {
        let read_stamp = fmt_time(parse_time("lastReadAt", last_read_at)?);
        self.p13_require_issue_company(company_id, issue_id).await?;
        let stamp = fmt_time(now());
        let mut tx = self.pool.begin().await?;
        let conn = &mut *tx;
        sqlx::query(
            "INSERT INTO issue_read_states \
             (id, company_id, issue_id, user_id, last_read_at, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?) \
             ON CONFLICT (company_id, issue_id, user_id) DO UPDATE SET \
             last_read_at = CASE WHEN excluded.last_read_at > issue_read_states.last_read_at \
                                 THEN excluded.last_read_at \
                                 ELSE issue_read_states.last_read_at END, \
             updated_at = excluded.updated_at",
        )
        .bind(new_id().to_string())
        .bind(company_id.to_string())
        .bind(issue_id.to_string())
        .bind(user_id)
        .bind(&read_stamp)
        .bind(&stamp)
        .bind(&stamp)
        .execute(&mut *conn)
        .await
        .map_err(|e| constraint_conflict(e, "issue or company does not exist".to_owned()))?;
        let row = sqlx::query(
            "SELECT id,company_id,issue_id,user_id,last_read_at,created_at,updated_at FROM issue_read_states \
             WHERE company_id = ? AND issue_id = ? AND user_id = ?",
        )
        .bind(company_id.to_string())
        .bind(issue_id.to_string())
        .bind(user_id)
        .fetch_optional(&mut *conn)
        .await?
        .ok_or_else(|| StoreError::NotFound("read state vanished".to_owned()))?;
        let value = read_state_from(&row)?;
        Self::p13_log_presence(
            conn,
            company_id,
            user_id,
            "issue.read_marked",
            issue_id,
            &serde_json::json!({ "userId": user_id, "lastReadAt": read_stamp }),
            &stamp,
        )
        .await?;
        tx.commit().await?;
        Ok(value)
    }

    /// Delete the read state; returns the deleted row
    /// projection, or `None` when no row existed (route maps
    /// to `{id, removed: false}`).
    pub async fn mark_unread(
        &self,
        company_id: Uuid,
        issue_id: Uuid,
        user_id: &str,
    ) -> StoreResult<Option<Value>> {
        let mut tx = self.pool.begin().await?;
        let conn = &mut *tx;
        let Some(row) = sqlx::query(
            "SELECT id,company_id,issue_id,user_id,last_read_at,created_at,updated_at FROM issue_read_states \
             WHERE company_id = ? AND issue_id = ? AND user_id = ?",
        )
        .bind(company_id.to_string())
        .bind(issue_id.to_string())
        .bind(user_id)
        .fetch_optional(&mut *conn)
        .await?
        else {
            return Ok(None);
        };
        let value = read_state_from(&row)?;
        sqlx::query(
            "DELETE FROM issue_read_states \
             WHERE company_id = ? AND issue_id = ? AND user_id = ?",
        )
        .bind(company_id.to_string())
        .bind(issue_id.to_string())
        .bind(user_id)
        .execute(&mut *conn)
        .await?;
        let stamp = fmt_time(now());
        Self::p13_log_presence(
            conn,
            company_id,
            user_id,
            "issue.read_unmarked",
            issue_id,
            &serde_json::json!({ "userId": user_id }),
            &stamp,
        )
        .await?;
        tx.commit().await?;
        Ok(Some(value))
    }

    /// Upsert an inbox archive for `(company, issue, user)`:
    /// re-archiving refreshes actor + `archived_at`. Actor
    /// shape: `user` requires both ids `None`; `agent`
    /// requires BOTH `actor_agent_id` and `actor_run_id`
    /// (upstream invariant, migration 0040 header) — violations
    /// -> `InvalidData`. Returns `{id, companyId, issueId,
    /// userId, archivedByActorType, archivedByAgentId,
    /// archivedByRunId, archivedAt, createdAt, updatedAt}`.
    #[allow(clippy::too_many_arguments)]
    pub async fn archive_inbox(
        &self,
        company_id: Uuid,
        issue_id: Uuid,
        user_id: &str,
        actor_type: &str,
        actor_agent_id: Option<Uuid>,
        actor_run_id: Option<Uuid>,
    ) -> StoreResult<Value> {
        match actor_type {
            "user" if actor_agent_id.is_none() && actor_run_id.is_none() => {}
            "agent" if actor_agent_id.is_some() && actor_run_id.is_some() => {}
            _ => {
                return Err(p13_invalid(
                    "archivedByActorType",
                    "user archives carry no agent/run ids; agent archives require both",
                ));
            }
        }
        self.p13_require_issue_company(company_id, issue_id).await?;
        let stamp = fmt_time(now());
        let mut tx = self.pool.begin().await?;
        let conn = &mut *tx;
        sqlx::query(
            "INSERT INTO issue_inbox_archives \
             (id, company_id, issue_id, user_id, archived_by_actor_type, \
              archived_by_agent_id, archived_by_run_id, archived_at, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?) \
             ON CONFLICT (company_id, issue_id, user_id) DO UPDATE SET \
             archived_by_actor_type = excluded.archived_by_actor_type, \
             archived_by_agent_id = excluded.archived_by_agent_id, \
             archived_by_run_id = excluded.archived_by_run_id, \
             archived_at = excluded.archived_at, \
             updated_at = excluded.updated_at",
        )
        .bind(new_id().to_string())
        .bind(company_id.to_string())
        .bind(issue_id.to_string())
        .bind(user_id)
        .bind(actor_type)
        .bind(actor_agent_id.map(|u| u.to_string()))
        .bind(actor_run_id.map(|u| u.to_string()))
        .bind(&stamp)
        .bind(&stamp)
        .bind(&stamp)
        .execute(&mut *conn)
        .await
        .map_err(|e| constraint_conflict(e, "issue or company does not exist".to_owned()))?;
        let row = sqlx::query(
            "SELECT id,company_id,issue_id,user_id,archived_by_actor_type,archived_by_agent_id,archived_by_run_id,archived_at,created_at,updated_at FROM issue_inbox_archives \
             WHERE company_id = ? AND issue_id = ? AND user_id = ?",
        )
        .bind(company_id.to_string())
        .bind(issue_id.to_string())
        .bind(user_id)
        .fetch_optional(&mut *conn)
        .await?
        .ok_or_else(|| StoreError::NotFound("inbox archive vanished".to_owned()))?;
        let value = inbox_archive_from(&row)?;
        Self::p13_log_presence(
            conn,
            company_id,
            user_id,
            "issue.inbox_archived",
            issue_id,
            &serde_json::json!({
                "userId": user_id,
                "archivedByActorType": actor_type,
            }),
            &stamp,
        )
        .await?;
        tx.commit().await?;
        Ok(value)
    }

    /// Delete the inbox archive; returns the deleted row
    /// projection, or `None` when no row existed (route maps
    /// to the `{ok: true, userId}` fallback).
    pub async fn unarchive_inbox(
        &self,
        company_id: Uuid,
        issue_id: Uuid,
        user_id: &str,
    ) -> StoreResult<Option<Value>> {
        let mut tx = self.pool.begin().await?;
        let conn = &mut *tx;
        let Some(row) = sqlx::query(
            "SELECT id,company_id,issue_id,user_id,archived_by_actor_type,archived_by_agent_id,archived_by_run_id,archived_at,created_at,updated_at FROM issue_inbox_archives \
             WHERE company_id = ? AND issue_id = ? AND user_id = ?",
        )
        .bind(company_id.to_string())
        .bind(issue_id.to_string())
        .bind(user_id)
        .fetch_optional(&mut *conn)
        .await?
        else {
            return Ok(None);
        };
        let value = inbox_archive_from(&row)?;
        sqlx::query(
            "DELETE FROM issue_inbox_archives \
             WHERE company_id = ? AND issue_id = ? AND user_id = ?",
        )
        .bind(company_id.to_string())
        .bind(issue_id.to_string())
        .bind(user_id)
        .execute(&mut *conn)
        .await?;
        let stamp = fmt_time(now());
        Self::p13_log_presence(
            conn,
            company_id,
            user_id,
            "issue.inbox_unarchived",
            issue_id,
            &serde_json::json!({ "userId": user_id }),
            &stamp,
        )
        .await?;
        tx.commit().await?;
        Ok(Some(value))
    }

    /// Presence writes require the issue to live in the
    /// claimed company (the 0040 FKs alone cannot express the
    /// composite); mismatch/missing -> `NotFound` (no oracle).
    async fn p13_require_issue_company(&self, company_id: Uuid, issue_id: Uuid) -> StoreResult<()> {
        let found = sqlx::query_scalar::<_, i64>(
            "SELECT COUNT(*) FROM issues WHERE id = ? AND company_id = ?",
        )
        .bind(issue_id.to_string())
        .bind(company_id.to_string())
        .fetch_one(&self.pool)
        .await?;
        if found == 0 {
            return Err(StoreError::NotFound(format!("issue {issue_id}")));
        }
        Ok(())
    }

    async fn p13_log_presence(
        conn: &mut sqlx::AnyConnection,
        company_id: Uuid,
        user_id: &str,
        action: &str,
        issue_id: Uuid,
        details: &Value,
        stamp: &str,
    ) -> StoreResult<()> {
        sqlx::query(
            "INSERT INTO activity_log (id, company_id, actor_type, actor_id, action, \
             entity_type, entity_id, agent_id, run_id, details, created_at) \
             VALUES (?, ?, 'user', ?, ?, 'issue', ?, NULL, NULL, ?, ?)",
        )
        .bind(new_id().to_string())
        .bind(company_id.to_string())
        .bind(user_id)
        .bind(action)
        .bind(issue_id.to_string())
        .bind(paperclip_domain::redaction::redact_value(details).to_string())
        .bind(stamp)
        .execute(&mut *conn)
        .await?;
        Ok(())
    }

    // -- issue diagnostics/activity reads (Phase 13 T3 waves A/C) ----
    //
    // Company-bound in SQL throughout. Lane I maps these
    // projections onto the upstream builder shapes (contract
    // T3); the store pins the raw row semantics below.

    /// Blocker diagnostics for one issue: every issue whose
    /// `blocks` edge points at this issue (same company,
    /// ordered `title, id`), capped at 100 rows, plus the
    /// dependency-readiness map for the shown blockers.
    /// Returns `{issueId, blockers: [{id, identifier, title,
    /// status, priority, assigneeAgentId, assigneeUserId}],
    /// truncated, omittedCount, dependencyReadiness}` where
    /// `omittedCount` is `total - 100` when truncated else 0,
    /// and `dependencyReadiness` is the
    /// `dependency_readiness_map` object for the shown ids.
    /// A missing/cross-company issue reads as empty lists
    /// (the caller loads the issue first, 404).
    pub async fn get_blocker_diagnostics(
        &self,
        company_id: Uuid,
        issue_id: Uuid,
    ) -> StoreResult<Value> {
        let total: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM issue_relations r \
             JOIN issues i ON i.id = r.issue_id AND i.company_id = r.company_id \
             WHERE r.type = 'blocks' AND r.related_issue_id = ? AND r.company_id = ?",
        )
        .bind(issue_id.to_string())
        .bind(company_id.to_string())
        .fetch_one(&self.pool)
        .await?;
        let rows = sqlx::query(
            "SELECT i.id, i.identifier, i.title, i.status, i.priority, \
                    i.assignee_agent_id, i.assignee_user_id \
             FROM issue_relations r JOIN issues i ON i.id = r.issue_id \
             WHERE r.type = 'blocks' AND r.related_issue_id = ? AND r.company_id = ? \
               AND i.company_id = r.company_id \
             ORDER BY i.title ASC, i.id ASC LIMIT 100",
        )
        .bind(issue_id.to_string())
        .bind(company_id.to_string())
        .fetch_all(&self.pool)
        .await?;
        let mut blockers = Vec::with_capacity(rows.len());
        let mut blocker_ids = Vec::with_capacity(rows.len());
        for row in &rows {
            blockers.push(issue_summary_from(row)?);
            blocker_ids.push(parse_uuid("id", &text(row, "id")?)?);
        }
        let readiness = self
            .dependency_readiness_map(company_id, &blocker_ids)
            .await?;
        let truncated = total > 100;
        Ok(serde_json::json!({
            "issueId": issue_id.to_string(),
            "blockers": blockers,
            "truncated": truncated,
            "omittedCount": if truncated { total - 100 } else { 0 },
            "dependencyReadiness": readiness,
        }))
    }

    /// Dependency readiness per issue id (same company only;
    /// missing/cross-company ids are OMITTED from the map):
    /// `{ "<id>": { "ready": bool, "blockedBy": [ids] } }`
    /// where `blockedBy` lists same-company issues whose
    /// `blocks` edge points at the id and whose status is NOT
    /// terminal (`done`/`cancelled`), ordered by id. `ready`
    /// is `blockedBy` empty. Duplicate input ids collapse.
    pub async fn dependency_readiness_map(
        &self,
        company_id: Uuid,
        issue_ids: &[Uuid],
    ) -> StoreResult<Value> {
        let mut map = serde_json::Map::new();
        let mut seen: std::collections::BTreeSet<Uuid> = std::collections::BTreeSet::new();
        for issue_id in issue_ids {
            if !seen.insert(*issue_id) {
                continue;
            }
            let exists: i64 =
                sqlx::query_scalar("SELECT COUNT(*) FROM issues WHERE id = ? AND company_id = ?")
                    .bind(issue_id.to_string())
                    .bind(company_id.to_string())
                    .fetch_one(&self.pool)
                    .await?;
            if exists == 0 {
                continue;
            }
            let rows = sqlx::query(
                "SELECT r.issue_id FROM issue_relations r \
                 JOIN issues i ON i.id = r.issue_id AND i.company_id = r.company_id \
                 WHERE r.type = 'blocks' AND r.related_issue_id = ? AND r.company_id = ? \
                   AND i.status NOT IN ('done', 'cancelled') \
                 ORDER BY r.issue_id ASC",
            )
            .bind(issue_id.to_string())
            .bind(company_id.to_string())
            .fetch_all(&self.pool)
            .await?;
            let mut blocked_by = Vec::with_capacity(rows.len());
            for row in &rows {
                blocked_by.push(Value::String(text(row, "issue_id")?));
            }
            map.insert(
                issue_id.to_string(),
                serde_json::json!({
                    "ready": blocked_by.is_empty(),
                    "blockedBy": blocked_by,
                }),
            );
        }
        Ok(Value::Object(map))
    }

    /// Wake diagnostics merged from three same-company
    /// sources since `since` (RFC3339, validated + stored
    /// canonically; `InvalidData` on bad input): heartbeat
    /// runs for the issue, wakeup requests linked to those
    /// runs, and issue activity rows. Returns `{issueId,
    /// wakes: [{kind, id, createdAt, status, source, agentId,
    /// runId, action}]}` sorted `(createdAt, id)` ascending,
    /// capped at the 200 most recent entries. `kind` is
    /// `run` | `wakeup` | `activity`; fields outside a kind
    /// are null. Internal-id suppression for agents is the
    /// route lane's builder gate, not the store's.
    pub async fn get_wake_diagnostics(
        &self,
        company_id: Uuid,
        issue_id: Uuid,
        since: &str,
    ) -> StoreResult<Value> {
        let since_stamp = fmt_time(parse_time("since", since)?);
        let mut wakes: Vec<Value> = Vec::new();
        let runs = sqlx::query(
            "SELECT id, agent_id, status, invocation_source, wakeup_request_id, created_at \
             FROM heartbeat_runs \
             WHERE company_id = ? AND issue_id = ? AND created_at >= ? \
             ORDER BY created_at DESC, id DESC LIMIT 200",
        )
        .bind(company_id.to_string())
        .bind(issue_id.to_string())
        .bind(&since_stamp)
        .fetch_all(&self.pool)
        .await?;
        for row in &runs {
            wakes.push(serde_json::json!({
                "kind": "run",
                "id": text(row, "id")?,
                "createdAt": text(row, "created_at")?,
                "status": text(row, "status")?,
                "source": text(row, "invocation_source")?,
                "agentId": text(row, "agent_id")?,
                "runId": text(row, "id")?,
                "action": Value::Null,
            }));
        }
        let wakeups = sqlx::query(
            "SELECT w.id, w.agent_id, w.status, w.source, w.run_id, w.requested_at \
             FROM agent_wakeup_requests w \
             JOIN heartbeat_runs r ON r.wakeup_request_id = w.id \
             WHERE w.company_id = ? AND r.company_id = ? AND r.issue_id = ? \
               AND w.requested_at >= ? \
             ORDER BY w.requested_at DESC, w.id DESC LIMIT 200",
        )
        .bind(company_id.to_string())
        .bind(company_id.to_string())
        .bind(issue_id.to_string())
        .bind(&since_stamp)
        .fetch_all(&self.pool)
        .await?;
        for row in &wakeups {
            wakes.push(serde_json::json!({
                "kind": "wakeup",
                "id": text(row, "id")?,
                "createdAt": text(row, "requested_at")?,
                "status": text(row, "status")?,
                "source": opt_text(row, "source")?,
                "agentId": text(row, "agent_id")?,
                "runId": opt_text(row, "run_id")?,
                "action": Value::Null,
            }));
        }
        let activity = sqlx::query(
            "SELECT id, action, created_at FROM activity_log \
             WHERE company_id = ? AND entity_type = 'issue' AND entity_id = ? \
               AND created_at >= ? \
             ORDER BY created_at DESC, id DESC LIMIT 200",
        )
        .bind(company_id.to_string())
        .bind(issue_id.to_string())
        .bind(&since_stamp)
        .fetch_all(&self.pool)
        .await?;
        for row in &activity {
            wakes.push(serde_json::json!({
                "kind": "activity",
                "id": text(row, "id")?,
                "createdAt": text(row, "created_at")?,
                "status": Value::Null,
                "source": Value::Null,
                "agentId": Value::Null,
                "runId": Value::Null,
                "action": text(row, "action")?,
            }));
        }
        wakes.sort_by(|a, b| {
            let ka = (
                a.get("createdAt")
                    .and_then(Value::as_str)
                    .unwrap_or_default(),
                a.get("id").and_then(Value::as_str).unwrap_or_default(),
            );
            let kb = (
                b.get("createdAt")
                    .and_then(Value::as_str)
                    .unwrap_or_default(),
                b.get("id").and_then(Value::as_str).unwrap_or_default(),
            );
            ka.cmp(&kb)
        });
        if wakes.len() > 200 {
            let excess = wakes.len() - 200;
            wakes.drain(..excess);
        }
        Ok(serde_json::json!({
            "issueId": issue_id.to_string(),
            "wakes": wakes,
        }))
    }

    /// Subtree diagnostics via `WITH RECURSIVE` over
    /// `parent_id` (chosen pin: SQL recursion, company-bound
    /// at every step — a cross-company parent stops the walk).
    /// `max_depth`/`max_nodes` are the route caps (contract
    /// 8/100); either < 1 -> `InvalidData`. Returns
    /// `{issueId, nodes: [{id, identifier, title, status,
    /// priority, parentId, depth}], edges: [{parentId,
    /// childId}], truncated}`; the root is excluded from
    /// `nodes` (depths start at 1). `truncated` is true when
    /// more nodes existed beyond `max_nodes` (one extra row
    /// is probed; `nodes` still caps at `max_nodes`).
    pub async fn get_subtree_diagnostics(
        &self,
        company_id: Uuid,
        issue_id: Uuid,
        max_depth: i64,
        max_nodes: i64,
    ) -> StoreResult<Value> {
        if max_depth < 1 || max_nodes < 1 {
            return Err(p13_invalid(
                "caps",
                "max_depth and max_nodes must be at least 1",
            ));
        }
        let probe_limit = max_nodes + 1;
        let rows = sqlx::query(
            "WITH RECURSIVE sub AS ( \
                 SELECT i.id, i.parent_id, i.identifier, i.title, \
                        i.status, i.priority, 0 AS depth \
                 FROM issues i WHERE i.id = ? AND i.company_id = ? \
                 UNION ALL \
                 SELECT c.id, c.parent_id, c.identifier, c.title, \
                        c.status, c.priority, sub.depth + 1 \
                 FROM sub JOIN issues c ON c.parent_id = sub.id \
                 WHERE c.company_id = ? AND sub.depth < ? \
             ) \
             SELECT id, parent_id, identifier, title, status, priority, depth \
             FROM sub WHERE depth > 0 ORDER BY depth ASC, title ASC, id ASC LIMIT ?",
        )
        .bind(issue_id.to_string())
        .bind(company_id.to_string())
        .bind(company_id.to_string())
        .bind(max_depth)
        .bind(probe_limit)
        .fetch_all(&self.pool)
        .await?;
        let truncated = (rows.len() as i64) > max_nodes;
        let mut nodes = Vec::new();
        let mut edges = Vec::new();
        for row in rows.iter().take(max_nodes.max(0) as usize) {
            let id = text(row, "id")?;
            let parent_id = opt_text(row, "parent_id")?;
            nodes.push(serde_json::json!({
                "id": id,
                "identifier": opt_text(row, "identifier")?,
                "title": text(row, "title")?,
                "status": text(row, "status")?,
                "priority": text(row, "priority")?,
                "parentId": parent_id,
                "depth": int(row, "depth")?,
            }));
            if let Some(parent) = &parent_id {
                edges.push(serde_json::json!({
                    "parentId": parent,
                    "childId": id,
                }));
            }
        }
        Ok(serde_json::json!({
            "issueId": issue_id.to_string(),
            "nodes": nodes,
            "edges": edges,
            "truncated": truncated,
        }))
    }

    /// Details-bearing issue activity, newest first, capped
    /// at `limit` (`limit < 1` -> `InvalidData`). Each row is
    /// the `activity_value` projection PLUS parsed, redacted
    /// `details` (null when the stored column is null; bad
    /// stored JSON -> `InvalidJson`). Existing
    /// `activity_value` / `list_activity` projections are
    /// unchanged for existing callers.
    pub async fn list_issue_activity(
        &self,
        company_id: Uuid,
        issue_id: Uuid,
        limit: i64,
    ) -> StoreResult<Vec<Value>> {
        if limit < 1 {
            return Err(p13_invalid("limit", "limit must be at least 1"));
        }
        let rows = sqlx::query(
            "SELECT id, actor_type, actor_id, action, entity_type, entity_id, \
                    agent_id, run_id, details, created_at \
             FROM activity_log \
             WHERE company_id = ? AND entity_type = 'issue' AND entity_id = ? \
             ORDER BY created_at DESC, id DESC LIMIT ?",
        )
        .bind(company_id.to_string())
        .bind(issue_id.to_string())
        .bind(limit)
        .fetch_all(&self.pool)
        .await?;
        rows.iter().map(activity_value_with_details).collect()
    }

    /// Comment-input facts for the activity `comment-inputs`
    /// view: `{comments: [...], activity: [...]}` where
    /// `comments` are the live comments matching
    /// `comment_ids` (same company + issue, redacted like
    /// `list_comments`, input order preserved, missing ids
    /// skipped) and `activity` is the 200 most recent
    /// details-bearing activity rows for the issue (same
    /// projection as `list_issue_activity`). The upstream
    /// wake/inputFacts predicates over `details` are the
    /// route lane's port (contract T3); this op pins the raw
    /// inputs only.
    pub async fn input_facts_for_issue(
        &self,
        company_id: Uuid,
        issue_id: Uuid,
        comment_ids: &[Uuid],
    ) -> StoreResult<Value> {
        let mut comments = Vec::with_capacity(comment_ids.len());
        for comment_id in comment_ids {
            let row = sqlx::query(
                "SELECT id, company_id, issue_id, author_agent_id, author_user_id, \
                        body, source_trust, author_type, created_by_run_id, \
                        conversation_session_generation, on_behalf_of_user_id, created_at \
                 FROM issue_comments \
                 WHERE id = ? AND company_id = ? AND issue_id = ? AND deleted_at IS NULL",
            )
            .bind(comment_id.to_string())
            .bind(company_id.to_string())
            .bind(issue_id.to_string())
            .fetch_optional(&self.pool)
            .await?;
            if let Some(row) = row {
                comments.push(comment_value_from(&row)?);
            }
        }
        let activity = self.list_issue_activity(company_id, issue_id, 200).await?;
        Ok(serde_json::json!({
            "comments": comments,
            "activity": activity,
        }))
    }

    /// Runs for one issue (company-bound), newest first.
    /// Union of `heartbeat_runs.issue_id = issue` and runs
    /// referenced by issue activity (`activity_log.run_id`).
    /// When `selected_run_ids` is non-empty the result is the
    /// union restricted to those ids; empty means recent
    /// `limit` rows (`limit < 1` -> `InvalidData`). Each row:
    /// `{id, agentId, status, invocationSource, issueId,
    /// createdAt, startedAt, finishedAt, error}`.
    pub async fn runs_for_issue(
        &self,
        company_id: Uuid,
        issue_id: Uuid,
        limit: i64,
        selected_run_ids: &[Uuid],
    ) -> StoreResult<Vec<Value>> {
        if limit < 1 {
            return Err(p13_invalid("limit", "limit must be at least 1"));
        }
        let selected_text: Vec<String> = selected_run_ids.iter().map(Uuid::to_string).collect();
        // sqlx rejects dynamic SQL strings: the selected-set
        // restriction is applied in Rust over the union rows
        // (bounded by the 200-row candidate cap below) rather
        // than interpolated into the query text.
        let rows = sqlx::query(
            "SELECT r.id, r.agent_id, r.status, r.invocation_source, r.issue_id, \
                    r.created_at, r.started_at, r.finished_at, r.error \
             FROM heartbeat_runs r \
             WHERE r.company_id = ? AND (r.issue_id = ? OR r.id IN \
               (SELECT run_id FROM activity_log \
                WHERE company_id = ? AND entity_type = 'issue' AND entity_id = ? \
                  AND run_id IS NOT NULL)) \
             ORDER BY r.created_at DESC, r.id DESC LIMIT 200",
        )
        .bind(company_id.to_string())
        .bind(issue_id.to_string())
        .bind(company_id.to_string())
        .bind(issue_id.to_string())
        .fetch_all(&self.pool)
        .await?;
        let selected: std::collections::BTreeSet<String> = selected_text.into_iter().collect();
        let mut out = Vec::new();
        for row in &rows {
            let id = text(row, "id")?;
            if !selected.is_empty() && !selected.contains(&id) {
                continue;
            }
            out.push(serde_json::json!({
                "id": id,
                "agentId": text(row, "agent_id")?,
                "status": text(row, "status")?,
                "invocationSource": text(row, "invocation_source")?,
                "issueId": opt_text(row, "issue_id")?,
                "createdAt": text(row, "created_at")?,
                "startedAt": opt_text(row, "started_at")?,
                "finishedAt": opt_text(row, "finished_at")?,
                "error": opt_text(row, "error")?,
            }));
            if (out.len() as i64) >= limit {
                break;
            }
        }
        Ok(out)
    }

    /// Issues linked to one run (the run's `issue_id`, joined
    /// same-company in SQL), as summary projections. Missing
    /// run, issue-less run, or cross-company link -> empty
    /// vec (indistinguishable; the route's 200-`[]` oracle
    /// closure composes on this).
    pub async fn issues_for_run(&self, run_id: Uuid) -> StoreResult<Vec<Value>> {
        let rows = sqlx::query(
            "SELECT i.id, i.identifier, i.title, i.status, i.priority, \
                    i.assignee_agent_id, i.assignee_user_id \
             FROM heartbeat_runs r \
             JOIN issues i ON i.id = r.issue_id AND i.company_id = r.company_id \
             WHERE r.id = ?",
        )
        .bind(run_id.to_string())
        .fetch_all(&self.pool)
        .await?;
        rows.iter().map(issue_summary_from).collect()
    }

    /// Context-usage raw inputs for one issue (same company):
    /// `{issueId, companyId, assigneeAgentId, assigneeUserId,
    /// latestRun: {id, agentId, status, createdAt,
    /// contextSnapshot, usageJson, resultJson} | null}`.
    /// `contextSnapshot` / `usageJson` / `resultJson` are the
    /// parsed stored JSON (null when absent). The upstream
    /// JSON-path mapping + compaction availability shape are
    /// the route lane's port-copy (contract T3 section 13).
    /// Missing/cross-company issue -> all-null shape with the
    /// requested ids (caller loads first, 404).
    pub async fn context_usage(&self, company_id: Uuid, issue_id: Uuid) -> StoreResult<Value> {
        let issue_row = sqlx::query(
            "SELECT assignee_agent_id, assignee_user_id FROM issues \
             WHERE id = ? AND company_id = ?",
        )
        .bind(issue_id.to_string())
        .bind(company_id.to_string())
        .fetch_optional(&self.pool)
        .await?;
        let (assignee_agent, assignee_user) = match &issue_row {
            Some(row) => (
                opt_text(row, "assignee_agent_id")?,
                opt_text(row, "assignee_user_id")?,
            ),
            None => (None, None),
        };
        let run_row = sqlx::query(
            "SELECT id, agent_id, status, created_at, context_snapshot, \
                    usage_json, result_json \
             FROM heartbeat_runs \
             WHERE company_id = ? AND issue_id = ? \
             ORDER BY created_at DESC, id DESC LIMIT 1",
        )
        .bind(company_id.to_string())
        .bind(issue_id.to_string())
        .fetch_optional(&self.pool)
        .await?;
        let latest_run = match &run_row {
            None => Value::Null,
            Some(row) => serde_json::json!({
                "id": text(row, "id")?,
                "agentId": text(row, "agent_id")?,
                "status": text(row, "status")?,
                "createdAt": text(row, "created_at")?,
                "contextSnapshot": opt_json_or_null(row, "context_snapshot")?,
                "usageJson": opt_json_or_null(row, "usage_json")?,
                "resultJson": opt_json_or_null(row, "result_json")?,
            }),
        };
        Ok(serde_json::json!({
            "issueId": issue_id.to_string(),
            "companyId": company_id.to_string(),
            "assigneeAgentId": assignee_agent,
            "assigneeUserId": assignee_user,
            "latestRun": latest_run,
        }))
    }

    /// Bounded comment window (company + issue bound, live
    /// rows only, redacted like `list_comments`). `descending`
    /// true = newest first (`created_at DESC, id DESC`),
    /// false = oldest first. `limit < 1` -> `InvalidData`.
    /// `human_only` keeps rows with `author_type = 'user'`,
    /// plus pre-0044 NULL-type rows that carry an
    /// `author_user_id` (upstream predicate form, Phase 18
    /// Z1 pin 4): `(author_type = 'user' OR (author_type IS
    /// NULL AND author_user_id IS NOT NULL))`. Existing
    /// unbounded `list_comments` is untouched.
    pub async fn list_comments_window(
        &self,
        company_id: Uuid,
        issue_id: Uuid,
        descending: bool,
        limit: i64,
        human_only: bool,
    ) -> StoreResult<Vec<Value>> {
        if limit < 1 {
            return Err(p13_invalid("limit", "limit must be at least 1"));
        }
        let rows = if descending {
            sqlx::query(
                "SELECT id, company_id, issue_id, author_agent_id, author_user_id, \
                        body, source_trust, author_type, created_by_run_id, \
                        conversation_session_generation, on_behalf_of_user_id, created_at \
                 FROM issue_comments \
                 WHERE company_id = ? AND issue_id = ? AND deleted_at IS NULL \
                   AND (? = 0 OR (author_type = 'user' OR (author_type IS NULL AND author_user_id IS NOT NULL))) \
                 ORDER BY created_at DESC, id DESC LIMIT ?",
            )
            .bind(company_id.to_string())
            .bind(issue_id.to_string())
            .bind(i64::from(human_only))
            .bind(limit)
            .fetch_all(&self.pool)
            .await?
        } else {
            sqlx::query(
                "SELECT id, company_id, issue_id, author_agent_id, author_user_id, \
                        body, source_trust, author_type, created_by_run_id, \
                        conversation_session_generation, on_behalf_of_user_id, created_at \
                 FROM issue_comments \
                 WHERE company_id = ? AND issue_id = ? AND deleted_at IS NULL \
                   AND (? = 0 OR (author_type = 'user' OR (author_type IS NULL AND author_user_id IS NOT NULL))) \
                 ORDER BY created_at ASC, id ASC LIMIT ?",
            )
            .bind(company_id.to_string())
            .bind(issue_id.to_string())
            .bind(i64::from(human_only))
            .bind(limit)
            .fetch_all(&self.pool)
            .await?
        };
        rows.iter().map(comment_value_from).collect()
    }

    /// Apply partial item verdicts in ONE transaction
    /// (contract T3 wave C; upstream
    /// `submitItemVerdicts` semantics copied at impl time:
    /// kind gate, enabled-verdict + require-reason rules,
    /// first-write-wins per item, payload-order merge).
    /// `verdicts` is the validated `{verdicts: [{id, verdict,
    /// reason?}]}` request value (route re-validates; the
    /// store re-checks every rule it enforces): verdict enum
    /// is `approve|reject|defer`, max 200 entries, unique ids;
    /// violations and unknown item ids -> `InvalidData`
    /// (route 422). Wrong kind (not `request_item_verdicts`)
    /// -> `InvalidData`. Missing scoped interaction ->
    /// `NotFound`. Terminal issue (`done`/`cancelled`) ->
    /// `Conflict` (route 409). Status handling: `pending` ->
    /// merge + guarded update; `answered` replay where every
    /// submitted id is already resolved returns the current
    /// row (`newlyResolvedItemIds: []`), an unanswered id in
    /// an answered row -> `Conflict`; `expired` returns the
    /// row unchanged (newly empty — the stale-target expiry
    /// WRITE needs target-snapshot substrate Rust lacks, so
    /// pending rows are never expired here; recorded
    /// divergence); any other terminal status -> `Conflict`.
    /// Already-resolved ids in a pending row are skipped
    /// (no enabled/reason re-check, upstream order). Merge
    /// stores `{version: 1, outcome: "resolved", complete,
    /// items}` in payload order; complete flips status to
    /// `answered` + resolved stamps, partial stays `pending`
    /// with null resolved stamps. The issue `updated_at` is
    /// touched only when at least one item was newly
    /// resolved. Returns `{interaction: <projection>,
    /// newlyResolvedItemIds: [string], complete: bool}` —
    /// the route wakes ONLY when `newlyResolvedItemIds` is
    /// non-empty (source `issue.interaction.verdicts`, key
    /// `request_item_verdicts:{issueId}:{interactionId}:`
    /// `{bucket}` with a 2000 ms bucket, upstream
    /// `routes/issues.ts:2654-2664`).
    #[allow(clippy::too_many_arguments)]
    pub async fn apply_interaction_verdicts(
        &self,
        company_id: Uuid,
        issue_id: Uuid,
        interaction_id: Uuid,
        verdicts: &Value,
        resolved_by_agent_id: Option<Uuid>,
        resolved_by_run_id: Option<Uuid>,
        resolved_by_user_id: Option<String>,
        stamp: &str,
    ) -> StoreResult<Value> {
        let submitted = p13_parse_verdicts(verdicts)?;
        let mut tx = self.pool.begin().await?;
        let conn = &mut *tx;
        let issue = sqlx::query("SELECT status FROM issues WHERE id = ? AND company_id = ?")
            .bind(issue_id.to_string())
            .bind(company_id.to_string())
            .fetch_optional(&mut *conn)
            .await?
            .ok_or_else(|| StoreError::NotFound(format!("issue {issue_id}")))?;
        let issue_status = text(&issue, "status")?;
        if issue_status == "done" || issue_status == "cancelled" {
            return Err(StoreError::Conflict(format!(
                "issue {issue_id} is closed for interaction resolution"
            )));
        }
        let Some(row) = sqlx::query(
            "SELECT id,company_id,issue_id,kind,status,continuation_policy,requested_resolver_policy,effective_resolver_policy,resolver_policy_provenance,effective_resolver_policy_source,idempotency_key,origin_comment_ids,source_comment_id,source_run_id,title,summary,created_by_agent_id,addressee_agent_id,addressee_user_id,created_by_user_id,resolved_by_agent_id,resolved_by_run_id,resolved_by_user_id,payload,result,resolved_at,dismissed_at,dismissed_by_user_id,created_at,updated_at FROM issue_thread_interactions \
             WHERE company_id = ? AND issue_id = ? AND id = ?",
        )
        .bind(company_id.to_string())
        .bind(issue_id.to_string())
        .bind(interaction_id.to_string())
        .fetch_optional(&mut *conn)
        .await?
        else {
            return Err(StoreError::NotFound(format!(
                "interaction {interaction_id}"
            )));
        };
        let current = interaction_value(&row)?;
        let kind = text(&row, "kind")?;
        if kind != "request_item_verdicts" {
            return Err(p13_invalid(
                "kind",
                "Only request_item_verdicts interactions can receive item verdicts",
            ));
        }
        let payload = json_text(&row, "payload")?;
        let payload_items = payload
            .get("items")
            .and_then(Value::as_array)
            .ok_or_else(|| {
                p13_invalid("payload", "request_item_verdicts payload carries no items")
            })?;
        let payload_ids: Vec<String> = payload_items
            .iter()
            .filter_map(|item| item.get("id").and_then(Value::as_str).map(str::to_owned))
            .collect();
        if payload_ids.is_empty() {
            return Err(p13_invalid(
                "payload",
                "request_item_verdicts payload carries no items",
            ));
        }
        let payload_id_set: std::collections::BTreeSet<&str> =
            payload_ids.iter().map(String::as_str).collect();
        for entry in &submitted {
            if !payload_id_set.contains(entry.id.as_str()) {
                return Err(p13_invalid(
                    "verdicts",
                    format!("Unknown item verdict id: {}", entry.id),
                ));
            }
        }
        let existing = current
            .get("result")
            .and_then(|result| result.get("items"))
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let existing_by_id: std::collections::BTreeMap<String, Value> = existing
            .iter()
            .filter_map(|item| {
                item.get("id")
                    .and_then(Value::as_str)
                    .map(|id| (id.to_owned(), item.clone()))
            })
            .collect();
        let status_text = text(&row, "status")?;
        if status_text == "expired" {
            return Ok(serde_json::json!({
                "interaction": current,
                "newlyResolvedItemIds": [],
                "complete": false,
            }));
        }
        if status_text == "answered" {
            for entry in &submitted {
                if !existing_by_id.contains_key(&entry.id) {
                    return Err(StoreError::Conflict(format!(
                        "interaction {interaction_id} is already resolved"
                    )));
                }
            }
            return Ok(serde_json::json!({
                "interaction": current,
                "newlyResolvedItemIds": [],
                "complete": true,
            }));
        }
        if status_text != "pending" {
            return Err(StoreError::Conflict(format!(
                "interaction {interaction_id} is {status_text}"
            )));
        }
        let enabled: std::collections::BTreeSet<String> = payload
            .get("verdicts")
            .and_then(Value::as_array)
            .map(|values| {
                values
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_else(|| {
                ["approve".to_owned(), "reject".to_owned()]
                    .into_iter()
                    .collect()
            });
        let require_reason_on: std::collections::BTreeSet<String> = payload
            .get("requireReasonOn")
            .and_then(Value::as_array)
            .map(|values| {
                values
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_else(|| ["reject".to_owned()].into_iter().collect());
        let mut newly_ids: Vec<String> = Vec::new();
        let mut newly_by_id: std::collections::BTreeMap<String, Value> =
            std::collections::BTreeMap::new();
        for entry in &submitted {
            if existing_by_id.contains_key(&entry.id) || newly_by_id.contains_key(&entry.id) {
                continue;
            }
            if !enabled.contains(&entry.verdict) {
                return Err(p13_invalid(
                    "verdicts",
                    format!(
                        "Verdict {} is not enabled for this item verdict request",
                        entry.verdict
                    ),
                ));
            }
            let reason = entry.reason.trim();
            if require_reason_on.contains(&entry.verdict) && reason.is_empty() {
                return Err(p13_invalid(
                    "verdicts",
                    format!("A reason is required when verdict is {}", entry.verdict),
                ));
            }
            let mut item = serde_json::json!({
                "id": entry.id,
                "verdict": entry.verdict,
            });
            if !reason.is_empty() {
                item["reason"] = Value::String(reason.to_owned());
            }
            if let Some(user) = &resolved_by_user_id {
                item["resolvedByUserId"] = Value::String(user.clone());
            }
            if let Some(agent) = resolved_by_agent_id {
                item["resolvedByAgentId"] = Value::String(agent.to_string());
            }
            if let Some(run) = resolved_by_run_id {
                item["resolvedByRunId"] = Value::String(run.to_string());
            }
            item["resolvedAt"] = Value::String(stamp.to_owned());
            newly_by_id.insert(entry.id.clone(), item);
            newly_ids.push(entry.id.clone());
        }
        if newly_ids.is_empty() {
            return Ok(serde_json::json!({
                "interaction": current,
                "newlyResolvedItemIds": [],
                "complete": existing_by_id.len() >= payload_ids.len(),
            }));
        }
        let mut merged_by_id = existing_by_id.clone();
        for (id, item) in &newly_by_id {
            merged_by_id.insert(id.clone(), item.clone());
        }
        let items: Vec<Value> = payload_ids
            .iter()
            .filter_map(|id| merged_by_id.get(id).cloned())
            .collect();
        let complete = items.len() == payload_ids.len();
        let result = serde_json::json!({
            "version": 1,
            "outcome": "resolved",
            "complete": complete,
            "items": items,
        });
        let fetched_updated_at = text(&row, "updated_at")?;
        let updated = sqlx::query(
            "UPDATE issue_thread_interactions SET status = ?, result = ?, \
                 resolved_by_agent_id = ?, resolved_by_run_id = ?, \
                 resolved_by_user_id = ?, resolved_at = ?, updated_at = ? \
             WHERE company_id = ? AND issue_id = ? AND id = ? \
               AND status = 'pending' AND updated_at = ?",
        )
        .bind(if complete { "answered" } else { "pending" })
        .bind(result.to_string())
        .bind(if complete {
            resolved_by_agent_id.map(|u| u.to_string())
        } else {
            None
        })
        .bind(if complete {
            resolved_by_run_id.map(|u| u.to_string())
        } else {
            None
        })
        .bind(if complete {
            resolved_by_user_id.clone()
        } else {
            None
        })
        .bind(if complete { Some(stamp) } else { None })
        .bind(stamp)
        .bind(company_id.to_string())
        .bind(issue_id.to_string())
        .bind(interaction_id.to_string())
        .bind(&fetched_updated_at)
        .execute(&mut *conn)
        .await?;
        if updated.rows_affected() == 0 {
            return Err(StoreError::Conflict(format!(
                "interaction {interaction_id} changed concurrently"
            )));
        }
        sqlx::query("UPDATE issues SET updated_at = ? WHERE id = ? AND company_id = ?")
            .bind(stamp)
            .bind(issue_id.to_string())
            .bind(company_id.to_string())
            .execute(&mut *conn)
            .await?;
        let refreshed = sqlx::query(
            "SELECT id,company_id,issue_id,kind,status,continuation_policy,requested_resolver_policy,effective_resolver_policy,resolver_policy_provenance,effective_resolver_policy_source,idempotency_key,origin_comment_ids,source_comment_id,source_run_id,title,summary,created_by_agent_id,addressee_agent_id,addressee_user_id,created_by_user_id,resolved_by_agent_id,resolved_by_run_id,resolved_by_user_id,payload,result,resolved_at,dismissed_at,dismissed_by_user_id,created_at,updated_at FROM issue_thread_interactions \
             WHERE company_id = ? AND issue_id = ? AND id = ?",
        )
        .bind(company_id.to_string())
        .bind(issue_id.to_string())
        .bind(interaction_id.to_string())
        .fetch_optional(&mut *conn)
        .await?
        .ok_or_else(|| StoreError::NotFound(format!("interaction {interaction_id}")))?;
        let projection = interaction_value(&refreshed)?;
        tx.commit().await?;
        Ok(serde_json::json!({
            "interaction": projection,
            "newlyResolvedItemIds": newly_ids,
            "complete": complete,
        }))
    }

    // -- cli-auth challenges (Phase 13 T4, migration 0041) ----------
    //
    // Secrets live only as sha256 hex (`secret_hash`,
    // `pending_key_hash`). Projections carry the hashes for
    // server-side verification (house precedent:
    // `get_board_claim` codeHash) — route lanes must never
    // serialize them to the wire. Status is derived by
    // callers: cancelled > expired > approved > pending.

    /// Insert a challenge row; returns its projection.
    /// Unknown `requested_company_id` -> `Conflict` (FK).
    /// `challenge_kind` CHECK violations -> `Conflict`;
    /// route lanes reject `agent_key` with 422 before calling
    /// (contract T4), so this op never half-mints agent keys.
    pub async fn create_cli_auth_challenge(&self, new: NewCliAuthChallenge) -> StoreResult<Value> {
        let id = new_id();
        let stamp = fmt_time(now());
        sqlx::query(
            "INSERT INTO cli_auth_challenges (id, secret_hash, command, client_name, \
             requested_access, challenge_kind, requested_agent_name, \
             requested_agent_role, requested_company_id, pending_key_hash, \
             pending_key_name, approved_by_user_id, board_api_key_id, \
             approved_agent_id, approved_at, cancelled_at, expires_at, \
             created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, NULL, NULL, NULL, NULL, NULL, ?, ?, ?)",
        )
        .bind(id.to_string())
        .bind(&new.secret_hash)
        .bind(&new.command)
        .bind(&new.client_name)
        .bind(&new.requested_access)
        .bind(&new.challenge_kind)
        .bind(&new.requested_agent_name)
        .bind(&new.requested_agent_role)
        .bind(new.requested_company_id.map(|u| u.to_string()))
        .bind(&new.pending_key_hash)
        .bind(&new.pending_key_name)
        .bind(fmt_time(new.expires_at))
        .bind(&stamp)
        .bind(&stamp)
        .execute(&self.pool)
        .await
        .map_err(|e| constraint_conflict(e, "cli-auth challenge conflicts".to_owned()))?;
        self.get_cli_auth_challenge(id)
            .await?
            .ok_or_else(|| StoreError::NotFound(format!("cli-auth challenge {id}")))
    }

    /// One challenge by id; `None` when absent.
    pub async fn get_cli_auth_challenge(&self, id: Uuid) -> StoreResult<Option<Value>> {
        let row = sqlx::query("SELECT id,secret_hash,command,client_name,requested_access,challenge_kind,requested_agent_name,requested_agent_role,requested_company_id,pending_key_hash,pending_key_name,approved_by_user_id,board_api_key_id,approved_agent_id,approved_at,cancelled_at,expires_at,created_at,updated_at FROM cli_auth_challenges WHERE id = ?")
            .bind(id.to_string())
            .fetch_optional(&self.pool)
            .await?;
        match row {
            Some(row) => Ok(Some(cli_challenge_from(&row)?)),
            None => Ok(None),
        }
    }

    /// One challenge by stored secret hash; `None` when
    /// absent (unknown hash and wrong secret are
    /// indistinguishable to poll callers).
    pub async fn get_cli_auth_challenge_by_secret_hash(
        &self,
        secret_hash: &str,
    ) -> StoreResult<Option<Value>> {
        let row = sqlx::query("SELECT id,secret_hash,command,client_name,requested_access,challenge_kind,requested_agent_name,requested_agent_role,requested_company_id,pending_key_hash,pending_key_name,approved_by_user_id,board_api_key_id,approved_agent_id,approved_at,cancelled_at,expires_at,created_at,updated_at FROM cli_auth_challenges WHERE secret_hash = ?")
            .bind(secret_hash)
            .fetch_optional(&self.pool)
            .await?;
        match row {
            Some(row) => Ok(Some(cli_challenge_from(&row)?)),
            None => Ok(None),
        }
    }

    /// Approve a challenge and mint its board key in ONE
    /// transaction (L-DB refinement of the contract T4 flow:
    /// the pinned `key_name`/`key_hash`/`expires_at` params
    /// are the minted key's inputs, so approval can never
    /// strand an orphan key or lose the key id). Semantics
    /// inside the tx, row locked by the guarded updates:
    /// missing -> `NotFound`; cancelled or expired (`expires_at
    /// <= stamp`) -> current projection unchanged (status
    /// echo); approved by another user -> `Conflict`;
    /// approved by the same user -> current projection
    /// (idempotent replay, no second key minted). Pending:
    /// inserts the `board_api_keys` row (user = approver,
    /// company = `requested_company_id`, unscoped), stamps
    /// `pending_key_name`/`pending_key_hash` to the minted
    /// pair, approval fields, and `board_api_key_id`. The
    /// guarded `UPDATE` (still pending + unexpired +
    /// uncancelled) is the CAS: a lost race surfaces as
    /// `Conflict`. `approver_user_id` must be a UUID user id
    /// (`InvalidData` otherwise — route lanes map the local
    /// implicit board identity before calling). `stamp` is
    /// the caller's RFC3339 clock reading.
    #[allow(clippy::too_many_arguments)]
    pub async fn approve_cli_auth_challenge(
        &self,
        id: Uuid,
        approver_user_id: &str,
        key_name: &str,
        key_hash: &str,
        expires_at: OffsetDateTime,
        stamp: &str,
    ) -> StoreResult<Value> {
        let approver = Uuid::parse_str(approver_user_id).map_err(|_| {
            p13_invalid("approverUserId", "approver must be a user uuid".to_owned())
        })?;
        let mut tx = self.pool.begin().await?;
        let conn = &mut *tx;
        let Some(row) = sqlx::query("SELECT id,secret_hash,command,client_name,requested_access,challenge_kind,requested_agent_name,requested_agent_role,requested_company_id,pending_key_hash,pending_key_name,approved_by_user_id,board_api_key_id,approved_agent_id,approved_at,cancelled_at,expires_at,created_at,updated_at FROM cli_auth_challenges WHERE id = ?")
            .bind(id.to_string())
            .fetch_optional(&mut *conn)
            .await?
        else {
            return Err(StoreError::NotFound(format!("cli-auth challenge {id}")));
        };
        let cancelled_at = opt_text(&row, "cancelled_at")?;
        let approved_at = opt_text(&row, "approved_at")?;
        let approved_by = opt_text(&row, "approved_by_user_id")?;
        let expires_text = text(&row, "expires_at")?;
        if cancelled_at.is_some() || expires_text.as_str() <= stamp {
            return cli_challenge_from(&row);
        }
        if approved_at.is_some() {
            if approved_by.as_deref() == Some(approver_user_id) {
                return cli_challenge_from(&row);
            }
            return Err(StoreError::Conflict(format!(
                "cli-auth challenge {id} was already approved"
            )));
        }
        let requested_company = opt_uuid(&row, "requested_company_id")?;
        let key_id = new_id();
        sqlx::query(
            "INSERT INTO board_api_keys (id, user_id, company_id, name, key_hash, \
             scopes, locked_profile, expires_at, created_at, last_used_at, \
             revoked_at) VALUES (?, ?, ?, ?, ?, NULL, NULL, ?, ?, NULL, NULL)",
        )
        .bind(key_id.to_string())
        .bind(approver.to_string())
        .bind(requested_company.map(|u| u.to_string()))
        .bind(key_name)
        .bind(key_hash)
        .bind(fmt_time(expires_at))
        .bind(stamp)
        .execute(&mut *conn)
        .await
        .map_err(|e| constraint_conflict(e, "board key hash already exists".to_owned()))?;
        let updated = sqlx::query(
            "UPDATE cli_auth_challenges SET approved_by_user_id = ?, \
             pending_key_name = ?, pending_key_hash = ?, board_api_key_id = ?, \
             approved_at = ?, updated_at = ? \
             WHERE id = ? AND approved_at IS NULL AND cancelled_at IS NULL \
               AND expires_at > ?",
        )
        .bind(approver_user_id)
        .bind(key_name)
        .bind(key_hash)
        .bind(key_id.to_string())
        .bind(stamp)
        .bind(stamp)
        .bind(id.to_string())
        .bind(stamp)
        .execute(&mut *conn)
        .await?;
        if updated.rows_affected() == 0 {
            // Lost a concurrent approve/cancel race: the key
            // insert above rolls back with the transaction.
            return Err(StoreError::Conflict(format!(
                "cli-auth challenge {id} changed concurrently"
            )));
        }
        let refreshed = sqlx::query("SELECT id,secret_hash,command,client_name,requested_access,challenge_kind,requested_agent_name,requested_agent_role,requested_company_id,pending_key_hash,pending_key_name,approved_by_user_id,board_api_key_id,approved_agent_id,approved_at,cancelled_at,expires_at,created_at,updated_at FROM cli_auth_challenges WHERE id = ?")
            .bind(id.to_string())
            .fetch_optional(&mut *conn)
            .await?
            .ok_or_else(|| StoreError::NotFound(format!("cli-auth challenge {id}")))?;
        let value = cli_challenge_from(&refreshed)?;
        tx.commit().await?;
        Ok(value)
    }

    /// Cancel a pending challenge: stamps `cancelled_at`
    /// only while unapproved and uncancelled (expired-but-
    /// pending rows may still cancel; derived status prefers
    /// cancelled). Returns the current projection (echo for
    /// already-approved/cancelled rows); `None` when absent.
    /// `stamp` is the caller's RFC3339 clock reading.
    pub async fn cancel_cli_auth_challenge(
        &self,
        id: Uuid,
        stamp: &str,
    ) -> StoreResult<Option<Value>> {
        sqlx::query(
            "UPDATE cli_auth_challenges SET cancelled_at = ?, updated_at = ? \
             WHERE id = ? AND cancelled_at IS NULL AND approved_at IS NULL",
        )
        .bind(stamp)
        .bind(stamp)
        .bind(id.to_string())
        .execute(&self.pool)
        .await?;
        self.get_cli_auth_challenge(id).await
    }

    /// Board-access snapshot for one user (contract T4
    /// `/cli-auth/me` input; ports upstream `board-auth`
    /// resolve): `{userId, isInstanceAdmin, companyIds:
    /// [active user-membership companies], memberships:
    /// [membership projections for those companies]}`.
    /// Missing user -> `NotFound`. BoardKey company narrowing
    /// is the route lane's filter over this snapshot.
    pub async fn resolve_board_access(&self, user_id: Uuid) -> StoreResult<Value> {
        let user = self.get_user(user_id).await?;
        let company_ids = self.list_user_company_ids(user_id).await?;
        let mut memberships = Vec::new();
        for company_id in &company_ids {
            let members = self
                .list_company_members(*company_id, Some("active"), 10_000, 0)
                .await?;
            for member in members {
                if member.get("principalType").and_then(Value::as_str) == Some("user")
                    && member.get("principalId").and_then(Value::as_str)
                        == Some(user_id.to_string().as_str())
                {
                    memberships.push(member);
                }
            }
        }
        Ok(serde_json::json!({
            "userId": user_id.to_string(),
            "isInstanceAdmin": user.is_instance_admin,
            "companyIds": company_ids
                .iter()
                .map(|u| Value::String(u.to_string()))
                .collect::<Vec<_>>(),
            "memberships": memberships,
        }))
    }

    /// `resolve_blocker` decision effect executor (contract
    /// T5-D): mirrors `execute_decision_assign_effect`
    /// (claim-once / existence / strict-staleness / finish).
    /// Claim-once: a terminal execution row replays as-is
    /// (`resolve_blocker` effect type). Missing target issue
    /// (absent or cross-company) finishes `failed` /
    /// `invalid_effect_reference`. Strict-stale
    /// `expected_updated_at` (seconds-normalized compare,
    /// house rule) finishes `skipped` / `target_changed`
    /// with relations untouched. Apply (one tx): read current
    /// `blocks` related ids for `(company, issue)`, compute
    /// `remaining = current - remove_blocked_by` (absent ids
    /// are no-ops; the remainder inherits same-company rows,
    /// so no fresh cycle check — contract reasoning), DELETE
    /// all incoming `blocks` rows (`related_issue_id` =
    /// target), INSERT the remainder as fresh incoming edges
    /// with fresh ids (`created_by_user_id` =
    /// `decided_by_user_id`, `created_by_agent_id` NULL,
    /// current stamp), touch `issues.updated_at`, and finish
    /// `executed` with result
    /// `{"removedBlockedByIssueIds": [verbatim strings in
    /// input order]}`. Generic `IssueUpdate` deliberately
    /// gains no relation field (contract T5-D); this op is
    /// the only writer. Missing decision -> `NotFound`.
    /// Signature: `execute_decision_resolve_blocker_effect(
    /// decision_id, effect_index, company_id, issue_id,
    /// remove_blocked_by, decided_by_user_id, origin_run_id,
    /// expected_updated_at, activity_details)
    /// -> StoreResult<Value>`.
    /// Origin intersection (Phase 16 X1 pin 3, W15-2 positive
    /// predicate): after the target existence finish and
    /// before strict staleness, the target and every deduped
    /// in-company `remove_blocked_by` row must be assigned to
    /// exactly the origin agent, else `failed` /
    /// `deny_decision_intersection` with result `{reason:
    /// "deny_decision_intersection", userReason: null,
    /// originReason: "origin_agent_not_assignee"}` and nothing
    /// applied. Missing/cross-company remove-ids stay no-ops
    /// (X16-3 leniency).
    #[allow(clippy::too_many_arguments)]
    pub async fn execute_decision_resolve_blocker_effect(
        &self,
        decision_id: Uuid,
        effect_index: i64,
        company_id: Uuid,
        issue_id: Uuid,
        remove_blocked_by: &[Uuid],
        decided_by_user_id: &str,
        origin_run_id: Uuid,
        expected_updated_at: Option<&str>,
        activity_details: &Value,
    ) -> StoreResult<Value> {
        let mut tx = self.pool.begin().await?;
        let conn = &mut *tx;
        let decision = sqlx::query(
            "SELECT origin_agent_id, origin_issue_id, chosen_option_id \
             FROM decisions WHERE id = ? AND company_id = ?",
        )
        .bind(decision_id.to_string())
        .bind(company_id.to_string())
        .fetch_optional(&mut *conn)
        .await?
        .ok_or_else(|| StoreError::NotFound(format!("decision {decision_id}")))?;
        let origin_agent = parse_uuid("origin_agent_id", &text(&decision, "origin_agent_id")?)?;
        let origin_issue = parse_uuid("origin_issue_id", &text(&decision, "origin_issue_id")?)?;
        let chosen = opt_text(&decision, "chosen_option_id")?;
        let stamp = fmt_time(now());
        let exec_id = match Self::decision_execution_claim(
            conn,
            decision_id,
            effect_index,
            "resolve_blocker",
            issue_id,
        )
        .await?
        {
            Ok(id) => id,
            Err(terminal) => return Ok(terminal),
        };
        let Some(issue) = Self::decision_effect_issue(conn, company_id, issue_id).await? else {
            let row = Self::decision_effect_finish(
                conn,
                &exec_id,
                "failed",
                Some("invalid_effect_reference"),
                &serde_json::json!({ "reason": "invalid_effect_reference" }),
                company_id,
                decision_id,
                origin_agent,
                origin_issue,
                chosen.as_deref(),
                origin_run_id,
                "resolve_blocker",
                issue_id,
                activity_details,
                &stamp,
            )
            .await?;
            tx.commit().await?;
            return Ok(row);
        };
        // Origin intersection (Phase 16 X1 pin 3): after the
        // target existence finish, before strict staleness
        // (upstream order). Positive predicate (W15-2): the
        // target AND every deduped in-company
        // `removeBlockedByIssueIds` row must be assigned to
        // exactly the origin agent. A missing or
        // cross-company remove-id is a NO-OP (leniency
        // preserved, X16-3) — only an in-company remove-id
        // whose assignee differs denies, and then nothing is
        // applied.
        let mut origin_denied = opt_uuid(&issue, "assignee_agent_id")? != Some(origin_agent);
        if !origin_denied {
            let mut seen: Vec<Uuid> = Vec::new();
            for remove_id in remove_blocked_by {
                if seen.contains(remove_id) {
                    continue;
                }
                seen.push(*remove_id);
                if let Some(remove_issue) =
                    Self::decision_effect_issue(conn, company_id, *remove_id).await?
                    && opt_uuid(&remove_issue, "assignee_agent_id")? != Some(origin_agent)
                {
                    origin_denied = true;
                    break;
                }
            }
        }
        if origin_denied {
            let row = Self::decision_effect_finish(
                conn,
                &exec_id,
                "failed",
                Some("deny_decision_intersection"),
                &serde_json::json!({
                    "reason": "deny_decision_intersection",
                    "userReason": Value::Null,
                    "originReason": "origin_agent_not_assignee",
                }),
                company_id,
                decision_id,
                origin_agent,
                origin_issue,
                chosen.as_deref(),
                origin_run_id,
                "resolve_blocker",
                issue_id,
                activity_details,
                &stamp,
            )
            .await?;
            tx.commit().await?;
            return Ok(row);
        }
        if let Some(expected) = expected_updated_at
            && Self::decision_norm_ts(expected)
                != Self::decision_norm_ts(&text(&issue, "updated_at")?)
        {
            let row = Self::decision_effect_finish(
                conn,
                &exec_id,
                "skipped",
                Some("target_changed"),
                &serde_json::json!({ "reason": "target_changed" }),
                company_id,
                decision_id,
                origin_agent,
                origin_issue,
                chosen.as_deref(),
                origin_run_id,
                "resolve_blocker",
                issue_id,
                activity_details,
                &stamp,
            )
            .await?;
            tx.commit().await?;
            return Ok(row);
        }
        let current_rows = sqlx::query(
            "SELECT issue_id FROM issue_relations \
             WHERE company_id = ? AND related_issue_id = ? AND type = 'blocks' \
             ORDER BY issue_id ASC",
        )
        .bind(company_id.to_string())
        .bind(issue_id.to_string())
        .fetch_all(&mut *conn)
        .await?;
        let remove_set: std::collections::BTreeSet<Uuid> =
            remove_blocked_by.iter().copied().collect();
        let mut remaining: Vec<Uuid> = Vec::new();
        for row in &current_rows {
            let blocker = parse_uuid("issue_id", &text(row, "issue_id")?)?;
            if !remove_set.contains(&blocker) {
                remaining.push(blocker);
            }
        }
        sqlx::query(
            "DELETE FROM issue_relations \
             WHERE company_id = ? AND related_issue_id = ? AND type = 'blocks'",
        )
        .bind(company_id.to_string())
        .bind(issue_id.to_string())
        .execute(&mut *conn)
        .await?;
        for blocker in &remaining {
            sqlx::query(
                "INSERT INTO issue_relations (id, company_id, issue_id, related_issue_id, \
                 type, created_by_agent_id, created_by_user_id, created_at, updated_at) \
                 VALUES (?, ?, ?, ?, 'blocks', NULL, ?, ?, ?)",
            )
            .bind(new_id().to_string())
            .bind(company_id.to_string())
            .bind(blocker.to_string())
            .bind(issue_id.to_string())
            .bind(decided_by_user_id)
            .bind(&stamp)
            .bind(&stamp)
            .execute(&mut *conn)
            .await?;
        }
        sqlx::query("UPDATE issues SET updated_at = ? WHERE id = ? AND company_id = ?")
            .bind(&stamp)
            .bind(issue_id.to_string())
            .bind(company_id.to_string())
            .execute(&mut *conn)
            .await?;
        let row = Self::decision_effect_finish(
            conn,
            &exec_id,
            "executed",
            None,
            &serde_json::json!({
                "removedBlockedByIssueIds": remove_blocked_by
                    .iter()
                    .map(|u| Value::String(u.to_string()))
                    .collect::<Vec<_>>(),
            }),
            company_id,
            decision_id,
            origin_agent,
            origin_issue,
            chosen.as_deref(),
            origin_run_id,
            "resolve_blocker",
            issue_id,
            activity_details,
            &stamp,
        )
        .await?;
        tx.commit().await?;
        Ok(row)
    }

    /// `create_issue` decision effect executor (Phase 14 U2,
    /// contract section 5.2 pin 2): creates a NEW issue from the
    /// signed draft, inside the claim-once transaction, mirroring
    /// `execute_decision_assign_effect` /
    /// `execute_decision_resolve_blocker_effect`.
    ///
    /// Signature: `execute_decision_create_effect(decision_id,
    /// effect_index, company_id, target_issue_id, title,
    /// description, parent_issue_id, project_id, goal_id,
    /// assignee_agent_id, assignee_user_id, blocked_by_issue_ids,
    /// decided_by_user_id, origin_run_id, expected_updated_ats,
    /// activity_details) -> StoreResult<Value>`.
    ///
    /// Steps, ONE tx: load the decision in-company (`NotFound` if
    /// absent); claim via `decision_execution_claim` with effect
    /// type `create_issue` (a terminal row replays as-is — this is
    /// the idempotency mechanism; there is no issue-create
    /// idempotency-key substrate); read the target row
    /// company-scoped plus ALL referenced rows (effective parent,
    /// every deduped blocker, effective project/goal, agent
    /// assignee) — any missing/cross-company finishes
    /// `failed`/`invalid_effect_reference` with NO issue created
    /// (blockers are direct refs: no resolve_blocker-style
    /// foreign-id no-op leniency). Strict mode
    /// (`expected_updated_ats = Some`): EVERY referenced issue's
    /// current `updated_at` (seconds-normalized) must equal its
    /// snapshot or the effect finishes `skipped`/`target_changed`
    /// with no issue; lenient (`None`): no stamp checks. Origin
    /// intersection (GAP-FIX; upstream `decisions.ts:461-478`;
    /// Phase 17 Y1 W15-2 positive form, X16-8 closed): the
    /// origin agent must be the assignee of every referenced
    /// issue (target, effective parent, every blocker) —
    /// unassigned, user-assigned (`assignee_agent_id` NULL),
    /// and other-agent-assigned references all finish
    /// `failed`/`deny_decision_intersection` with no issue
    /// created, matching the other five effect ops. The
    /// decider `tasks:assign` half
    /// is evaluated by the server executor (it owns the
    /// decider Actor) before this op is called.
    /// Assignee shape: neither/agent-only/user-only are valid
    /// (both-set or empty user string is `InvalidData` before the
    /// tx, mirroring the assign op). Defaults: parent =
    /// `parent_issue_id ?? target_issue_id`, project =
    /// `project_id ??` target's CURRENT `project_id`, goal =
    /// `goal_id` as passed, description as passed, priority
    /// `Medium`, title verbatim. The issue inserts via
    /// `create_issue_in_tx` in the same tx (relations stamped
    /// `created_by_user_id = decided_by_user_id`); finish is
    /// `executed` with result exactly `{"issueId": "<new id>"}`.
    /// The execution row's `target_issue_id` stays the SIGNED
    /// target. Activity goes through the shared decision-finish
    /// path.
    #[allow(clippy::too_many_arguments)]
    pub async fn execute_decision_create_effect(
        &self,
        decision_id: Uuid,
        effect_index: i64,
        company_id: Uuid,
        target_issue_id: Uuid,
        title: &str,
        description: Option<&str>,
        parent_issue_id: Option<Uuid>,
        project_id: Option<Uuid>,
        goal_id: Option<Uuid>,
        assignee_agent_id: Option<Uuid>,
        assignee_user_id: Option<&str>,
        blocked_by_issue_ids: &[Uuid],
        decided_by_user_id: &str,
        origin_run_id: Uuid,
        expected_updated_ats: Option<&[(Uuid, &str)]>,
        activity_details: &Value,
    ) -> StoreResult<Value> {
        if assignee_agent_id.is_some() && assignee_user_id.is_some() {
            return Err(p10_invalid("assignee", "issue can only have one assignee"));
        }
        if let Some(user) = assignee_user_id
            && user.trim().is_empty()
        {
            return Err(p10_invalid("assigneeUserId", "must be non-empty"));
        }
        let mut tx = self.pool.begin().await?;
        let conn = &mut *tx;
        let decision = sqlx::query(
            "SELECT origin_agent_id, origin_issue_id, chosen_option_id \
             FROM decisions WHERE id = ? AND company_id = ?",
        )
        .bind(decision_id.to_string())
        .bind(company_id.to_string())
        .fetch_optional(&mut *conn)
        .await?
        .ok_or_else(|| StoreError::NotFound(format!("decision {decision_id}")))?;
        let origin_agent = parse_uuid("origin_agent_id", &text(&decision, "origin_agent_id")?)?;
        let origin_issue = parse_uuid("origin_issue_id", &text(&decision, "origin_issue_id")?)?;
        let chosen = opt_text(&decision, "chosen_option_id")?;
        let stamp = fmt_time(now());
        let exec_id = match Self::decision_execution_claim(
            conn,
            decision_id,
            effect_index,
            "create_issue",
            target_issue_id,
        )
        .await?
        {
            Ok(id) => id,
            Err(terminal) => return Ok(terminal),
        };
        // Every invalid-reference path finishes the claimed row
        // `failed` in this tx and commits (the claim row itself
        // is the replay guard), mirroring the sibling ops.
        macro_rules! finish_failed {
            () => {{
                let row = Self::decision_effect_finish(
                    conn,
                    &exec_id,
                    "failed",
                    Some("invalid_effect_reference"),
                    &serde_json::json!({ "reason": "invalid_effect_reference" }),
                    company_id,
                    decision_id,
                    origin_agent,
                    origin_issue,
                    chosen.as_deref(),
                    origin_run_id,
                    "create_issue",
                    target_issue_id,
                    activity_details,
                    &stamp,
                )
                .await?;
                tx.commit().await?;
                return Ok(row);
            }};
        }
        let target = sqlx::query(
            "SELECT id, project_id, assignee_agent_id, updated_at FROM issues \
             WHERE id = ? AND company_id = ?",
        )
        .bind(target_issue_id.to_string())
        .bind(company_id.to_string())
        .fetch_optional(&mut *conn)
        .await?;
        let Some(target) = target else {
            finish_failed!();
        };
        let effective_parent = parent_issue_id.unwrap_or(target_issue_id);
        let effective_project = project_id.or(opt_uuid(&target, "project_id")?);
        let target_updated_at = text(&target, "updated_at")?;
        // Origin-intersection assignees per referenced issue,
        // collected alongside the stamps below (target first).
        let mut issue_assignees: Vec<(Uuid, Option<Uuid>)> =
            vec![(target_issue_id, opt_uuid(&target, "assignee_agent_id")?)];
        // Current `updated_at` per referenced issue (target,
        // effective parent, every deduped blocker) for the strict
        // multi-ref stamp compare; any missing row fails closed.
        let mut issue_stamps: std::collections::BTreeMap<Uuid, String> =
            std::collections::BTreeMap::new();
        issue_stamps.insert(target_issue_id, target_updated_at);
        let mut blockers: Vec<Uuid> = Vec::new();
        for blocker in blocked_by_issue_ids {
            if !blockers.contains(blocker) {
                blockers.push(*blocker);
            }
        }
        for referenced in std::iter::once(effective_parent).chain(blockers.iter().copied()) {
            if issue_stamps.contains_key(&referenced) {
                continue;
            }
            let row = sqlx::query(
                "SELECT updated_at, assignee_agent_id FROM issues \
                 WHERE id = ? AND company_id = ?",
            )
            .bind(referenced.to_string())
            .bind(company_id.to_string())
            .fetch_optional(&mut *conn)
            .await?;
            let Some(row) = row else {
                finish_failed!();
            };
            issue_stamps.insert(referenced, text(&row, "updated_at")?);
            issue_assignees.push((referenced, opt_uuid(&row, "assignee_agent_id")?));
        }
        if let Some(project) = effective_project {
            let row = sqlx::query("SELECT id FROM projects WHERE id = ? AND company_id = ?")
                .bind(project.to_string())
                .bind(company_id.to_string())
                .fetch_optional(&mut *conn)
                .await?;
            if row.is_none() {
                finish_failed!();
            }
        }
        if let Some(goal) = goal_id {
            let row = sqlx::query("SELECT id FROM goals WHERE id = ? AND company_id = ?")
                .bind(goal.to_string())
                .bind(company_id.to_string())
                .fetch_optional(&mut *conn)
                .await?;
            if row.is_none() {
                finish_failed!();
            }
        }
        if let Some(agent) = assignee_agent_id {
            let row = sqlx::query("SELECT id FROM agents WHERE id = ? AND company_id = ?")
                .bind(agent.to_string())
                .bind(company_id.to_string())
                .fetch_optional(&mut *conn)
                .await?;
            if row.is_none() {
                finish_failed!();
            }
        }
        // Origin intersection (after existence, before
        // staleness — upstream order): the origin agent must
        // hold mutate over EVERY referenced issue. The decider
        // half (`tasks:assign`) is the executor's, evaluated
        // before this op, so `userReason` stays null here: this
        // layer denies on the origin half only.
        let origin_denied = issue_assignees
            .iter()
            .any(|(_, assignee)| *assignee != Some(origin_agent));
        if origin_denied {
            let row = Self::decision_effect_finish(
                conn,
                &exec_id,
                "failed",
                Some("deny_decision_intersection"),
                &serde_json::json!({
                    "reason": "deny_decision_intersection",
                    "userReason": Value::Null,
                    "originReason": "origin_agent_not_assignee",
                }),
                company_id,
                decision_id,
                origin_agent,
                origin_issue,
                chosen.as_deref(),
                origin_run_id,
                "create_issue",
                target_issue_id,
                activity_details,
                &stamp,
            )
            .await?;
            tx.commit().await?;
            return Ok(row);
        }
        if let Some(expected_list) = expected_updated_ats {
            let mut stale = false;
            for (referenced, expected) in expected_list {
                let current = match issue_stamps.get(referenced) {
                    Some(current) => Some(current.clone()),
                    None => {
                        let row = sqlx::query(
                            "SELECT updated_at FROM issues \
                             WHERE id = ? AND company_id = ?",
                        )
                        .bind(referenced.to_string())
                        .bind(company_id.to_string())
                        .fetch_optional(&mut *conn)
                        .await?;
                        row.map(|row| text(&row, "updated_at")).transpose()?
                    }
                };
                match current {
                    Some(current)
                        if Self::decision_norm_ts(expected) == Self::decision_norm_ts(&current) =>
                    {
                        continue;
                    }
                    _ => {
                        stale = true;
                        break;
                    }
                }
            }
            if stale {
                let row = Self::decision_effect_finish(
                    conn,
                    &exec_id,
                    "skipped",
                    Some("target_changed"),
                    &serde_json::json!({ "reason": "target_changed" }),
                    company_id,
                    decision_id,
                    origin_agent,
                    origin_issue,
                    chosen.as_deref(),
                    origin_run_id,
                    "create_issue",
                    target_issue_id,
                    activity_details,
                    &stamp,
                )
                .await?;
                tx.commit().await?;
                return Ok(row);
            }
        }
        let new_issue = NewIssue {
            project_id: effective_project,
            goal_id,
            parent_id: Some(effective_parent),
            title: title.to_owned(),
            description: description.map(str::to_owned),
            priority: IssuePriority::Medium,
            assignee_agent_id,
            assignee_user_id: assignee_user_id.map(str::to_owned),
            blocked_by_issue_ids: blockers,
        };
        let created_id = Self::create_issue_in_tx(
            conn,
            company_id,
            new_id(),
            &new_issue,
            Some(decided_by_user_id),
            None,
        )
        .await?;
        let row = Self::decision_effect_finish(
            conn,
            &exec_id,
            "executed",
            None,
            &serde_json::json!({ "issueId": created_id.to_string() }),
            company_id,
            decision_id,
            origin_agent,
            origin_issue,
            chosen.as_deref(),
            origin_run_id,
            "create_issue",
            target_issue_id,
            activity_details,
            &stamp,
        )
        .await?;
        tx.commit().await?;
        Ok(row)
    }

    /// `cancel_issue_tree` effect executor (Phase 15 W2,
    /// contract section 5.2 pin 3): mirrors
    /// `execute_decision_create_effect` (same claim / finish /
    /// activity machinery, same in-tx order discipline).
    /// Signature:
    /// `execute_decision_cancel_tree_effect(decision_id,
    /// effect_index, company_id, target_issue_id,
    /// signed_descendant_ids: Option<&[Uuid]>, reason_comment,
    /// decided_by_user_id, origin_run_id,
    /// expected_target_updated_at: Option<&str>,
    /// client_request_id, activity_details) -> StoreResult<Value>`,
    /// returning the execution row exactly like sibling arms.
    /// ONE tx, in this order: load the decision in-company
    /// (absent/cross-company `NotFound`, before the tx claim) ->
    /// claim `cancel_issue_tree` (terminal replay returns the
    /// recorded row, never re-executes) -> `signed_descendant_ids
    /// is None` finishes `failed` /
    /// `invalid_signed_cancellation_scope` with result
    /// `{reason: "invalid_signed_cancellation_scope"}` (legacy
    /// rows whose signed snapshot carries no scope fail loud;
    /// the executor never expands scope beyond the signed set)
    /// -> fetch target + deduped signed descendants
    /// company-scoped (`id, status, updated_at,
    /// assignee_agent_id`; any missing/cross-company finishes
    /// `failed` / `invalid_effect_reference`) -> origin deny
    /// over ALL referenced issues (any referenced issue whose
    /// agent assignee is not exactly the origin agent —
    /// unassigned, user-assigned, or assigned to another agent
    /// — finishes `failed` / `deny_decision_intersection` with
    /// result `{reason, userReason: null, originReason:
    /// "origin_agent_not_assignee"}`; GAP-FIX for the security
    /// review HIGH: cancel is tree-wide and destructive, and
    /// this op has no trust/privacy/interaction substrate, so
    /// it fails closed on positive assignee evidence instead
    /// of the sibling CORE-lite no-assignee branch) -> strict check
    /// (`expected_target_updated_at` mismatch under
    /// `decision_norm_ts`, or the deduped signed set differs
    /// from a fresh in-tx BFS collect, finishes `skipped` /
    /// `target_changed`) -> UPDATE each issue in
    /// `reverse([target, ...signed])` order (`status =
    /// 'cancelled'`, `cancelled_at = stamp`, `updated_at =
    /// stamp` WHERE id + company) ->
    /// `decision_effect_insert_comment` on the TARGET only ->
    /// finish `executed` with result exactly
    /// `{cancelledIssueIds: [<reversed ids>]}`. Existence
    /// precedes strict precedes any write; nothing is cancelled
    /// on any deny/skip/fail path. The decider half stays the
    /// server executor's (cancel rides the board-direct branch;
    /// no `decider_can_assign` call at this layer), and the
    /// signed scope itself is produced at create time via
    /// `list_issue_descendant_ids`.
    #[allow(clippy::too_many_arguments)]
    pub async fn execute_decision_cancel_tree_effect(
        &self,
        decision_id: Uuid,
        effect_index: i64,
        company_id: Uuid,
        target_issue_id: Uuid,
        signed_descendant_ids: Option<&[Uuid]>,
        reason_comment: &str,
        decided_by_user_id: &str,
        origin_run_id: Uuid,
        expected_target_updated_at: Option<&str>,
        client_request_id: &str,
        activity_details: &Value,
    ) -> StoreResult<Value> {
        let mut tx = self.pool.begin().await?;
        let conn = &mut *tx;
        let decision = sqlx::query(
            "SELECT origin_agent_id, origin_issue_id, chosen_option_id \
             FROM decisions WHERE id = ? AND company_id = ?",
        )
        .bind(decision_id.to_string())
        .bind(company_id.to_string())
        .fetch_optional(&mut *conn)
        .await?
        .ok_or_else(|| StoreError::NotFound(format!("decision {decision_id}")))?;
        let origin_agent = parse_uuid("origin_agent_id", &text(&decision, "origin_agent_id")?)?;
        let origin_issue = parse_uuid("origin_issue_id", &text(&decision, "origin_issue_id")?)?;
        let chosen = opt_text(&decision, "chosen_option_id")?;
        let stamp = fmt_time(now());
        let exec_id = match Self::decision_execution_claim(
            conn,
            decision_id,
            effect_index,
            "cancel_issue_tree",
            target_issue_id,
        )
        .await?
        {
            Ok(id) => id,
            Err(terminal) => return Ok(terminal),
        };
        // Every terminal finish below lands in this tx and
        // commits (the claim row itself is the replay guard),
        // mirroring the sibling ops.
        macro_rules! finish {
            ($status:expr, $error:expr, $result:expr) => {{
                let row = Self::decision_effect_finish(
                    conn,
                    &exec_id,
                    $status,
                    $error,
                    &$result,
                    company_id,
                    decision_id,
                    origin_agent,
                    origin_issue,
                    chosen.as_deref(),
                    origin_run_id,
                    "cancel_issue_tree",
                    target_issue_id,
                    activity_details,
                    &stamp,
                )
                .await?;
                tx.commit().await?;
                return Ok(row);
            }};
        }
        let Some(signed) = signed_descendant_ids else {
            finish!(
                "failed",
                Some("invalid_signed_cancellation_scope"),
                serde_json::json!({ "reason": "invalid_signed_cancellation_scope" })
            );
        };
        let mut deduped: Vec<Uuid> = Vec::new();
        for id in signed {
            if !deduped.contains(id) {
                deduped.push(*id);
            }
        }
        let target = sqlx::query(
            "SELECT id, status, updated_at, assignee_agent_id FROM issues \
             WHERE id = ? AND company_id = ?",
        )
        .bind(target_issue_id.to_string())
        .bind(company_id.to_string())
        .fetch_optional(&mut *conn)
        .await?;
        let Some(target) = target else {
            finish!(
                "failed",
                Some("invalid_effect_reference"),
                serde_json::json!({ "reason": "invalid_effect_reference" })
            );
        };
        let target_updated_at = text(&target, "updated_at")?;
        // Target first, then every deduped signed descendant, in
        // signed order; any missing/cross-company row fails
        // closed before the origin or strict checks.
        let mut assignees: Vec<Option<Uuid>> = vec![opt_uuid(&target, "assignee_agent_id")?];
        for descendant in &deduped {
            let row = sqlx::query(
                "SELECT id, status, updated_at, assignee_agent_id FROM issues \
                 WHERE id = ? AND company_id = ?",
            )
            .bind(descendant.to_string())
            .bind(company_id.to_string())
            .fetch_optional(&mut *conn)
            .await?;
            let Some(row) = row else {
                finish!(
                    "failed",
                    Some("invalid_effect_reference"),
                    serde_json::json!({ "reason": "invalid_effect_reference" })
                );
            };
            assignees.push(opt_uuid(&row, "assignee_agent_id")?);
        }
        // Origin intersection over ALL referenced issues (after
        // existence, before strictness — upstream order). The
        // decider half is the server executor's, evaluated
        // before this op, so `userReason` stays null here: this
        // layer denies on the origin half only. GAP-FIX
        // (security review HIGH): every referenced issue must
        // be positively assigned to the origin agent. The
        // sibling CORE-lite branch (no agent assignee passes)
        // is not enough for a tree-wide destructive effect in
        // an op with no trust/privacy substrate, so
        // unassigned and user-assigned references deny here
        // exactly like another agent's issue.
        let origin_denied = assignees
            .iter()
            .any(|assignee| *assignee != Some(origin_agent));
        if origin_denied {
            finish!(
                "failed",
                Some("deny_decision_intersection"),
                serde_json::json!({
                    "reason": "deny_decision_intersection",
                    "userReason": Value::Null,
                    "originReason": "origin_agent_not_assignee",
                })
            );
        }
        let stamp_stale = match expected_target_updated_at {
            Some(expected) => {
                Self::decision_norm_ts(expected) != Self::decision_norm_ts(&target_updated_at)
            }
            None => false,
        };
        let fresh =
            Self::collect_decision_descendant_ids(conn, company_id, target_issue_id).await?;
        let tree_changed =
            fresh.len() != deduped.len() || deduped.iter().any(|id| !fresh.contains(id));
        if stamp_stale || tree_changed {
            finish!(
                "skipped",
                Some("target_changed"),
                serde_json::json!({ "reason": "target_changed" })
            );
        }
        let mut cancelled: Vec<Uuid> = std::iter::once(target_issue_id)
            .chain(deduped.iter().copied())
            .collect();
        cancelled.reverse();
        for issue_id in &cancelled {
            sqlx::query(
                "UPDATE issues SET status = 'cancelled', cancelled_at = ?, \
                 updated_at = ? WHERE id = ? AND company_id = ?",
            )
            .bind(&stamp)
            .bind(&stamp)
            .bind(issue_id.to_string())
            .bind(company_id.to_string())
            .execute(&mut *conn)
            .await?;
        }
        Self::decision_effect_insert_comment(
            conn,
            company_id,
            target_issue_id,
            decided_by_user_id,
            origin_run_id,
            client_request_id,
            reason_comment,
            &stamp,
        )
        .await?;
        let result = serde_json::json!({
            "cancelledIssueIds": cancelled
                .iter()
                .map(|id| id.to_string())
                .collect::<Vec<_>>(),
        });
        let row = Self::decision_effect_finish(
            conn,
            &exec_id,
            "executed",
            None,
            &result,
            company_id,
            decision_id,
            origin_agent,
            origin_issue,
            chosen.as_deref(),
            origin_run_id,
            "cancel_issue_tree",
            target_issue_id,
            activity_details,
            &stamp,
        )
        .await?;
        tx.commit().await?;
        Ok(row)
    }

    // -- run tokens ------------------------------------------------------------

    pub async fn set_run_token(
        &self,
        run_id: Uuid,
        token_hash: &str,
        expires_at: OffsetDateTime,
    ) -> StoreResult<()> {
        let res = sqlx::query(
            "UPDATE heartbeat_runs SET run_token_hash = ?, run_token_expires_at = ?, updated_at = ? \
             WHERE id = ?",
        )
        .bind(token_hash)
        .bind(fmt_time(expires_at))
        .bind(fmt_time(now()))
        .bind(run_id.to_string())
        .execute(&self.pool)
        .await?;
        if res.rows_affected() == 0 {
            return Err(StoreError::NotFound(format!("heartbeat run {run_id}")));
        }
        Ok(())
    }

    /// (company_id, agent_id, status, run_token_hash,
    /// run_token_expires_at) for extractor binding; `None` when the
    /// run is missing or carries no token. Expiry is returned raw for
    /// the caller to check against its own clock reading.
    pub async fn get_run_token_row(
        &self,
        run_id: Uuid,
    ) -> StoreResult<Option<(Uuid, Uuid, String, String, String)>> {
        let row = sqlx::query(
            "SELECT company_id, agent_id, status, run_token_hash, run_token_expires_at \
             FROM heartbeat_runs WHERE id = ? AND run_token_hash IS NOT NULL",
        )
        .bind(run_id.to_string())
        .fetch_optional(&self.pool)
        .await?;
        match row {
            Some(row) => Ok(Some((
                parse_uuid("company_id", &text(&row, "company_id")?)?,
                parse_uuid("agent_id", &text(&row, "agent_id")?)?,
                text(&row, "status")?,
                text(&row, "run_token_hash")?,
                text(&row, "run_token_expires_at")?,
            ))),
            None => Ok(None),
        }
    }

    // -- company skills (Phase 8 contract section 3.6, migration
    //    0014) -------------------------------------------------------

    pub async fn list_company_skills(
        &self,
        company_id: Uuid,
        q: Option<&str>,
    ) -> StoreResult<Vec<Value>> {
        let pattern = q.map(|raw| {
            let escaped = raw
                .replace('\\', "\\\\")
                .replace('%', "\\%")
                .replace('_', "\\_");
            format!("%{}%", escaped.to_lowercase())
        });
        let rows = sqlx::query(
            "SELECT id,company_id,key,slug,name,description,markdown,categories_json,sharing_scope,created_at,updated_at,star_count,fork_count,current_version_id,forked_from_skill_id,forked_from_company_id FROM company_skills WHERE company_id = ? \
             AND (? IS NULL OR LOWER(name) LIKE ? ESCAPE '\\' \
                  OR LOWER(key) LIKE ? ESCAPE '\\' \
                  OR LOWER(slug) LIKE ? ESCAPE '\\' \
                  OR LOWER(COALESCE(description, '')) LIKE ? ESCAPE '\\') \
             ORDER BY name ASC, key ASC, id ASC",
        )
        .bind(company_id.to_string())
        .bind(pattern.clone())
        .bind(pattern.clone())
        .bind(pattern.clone())
        .bind(pattern.clone())
        .bind(pattern)
        .fetch_all(&self.pool)
        .await?;
        rows.iter().map(company_skill_from).collect()
    }

    /// Seeding op only (contract section 3.3: no public POST route
    /// this phase). `slug` mirrors `key`; categories start empty.
    /// Duplicate `(company, key)` -> Conflict; bogus/absent
    /// company -> NotFound via `get_company`.
    pub async fn insert_company_skill(
        &self,
        company_id: Uuid,
        key: &str,
        name: &str,
        markdown: &str,
    ) -> StoreResult<Uuid> {
        self.get_company(company_id).await?;
        let id = new_id();
        let stamp = fmt_time(now());
        sqlx::query(
            "INSERT INTO company_skills \
                 (id, company_id, key, slug, name, description, markdown, \
                  categories_json, sharing_scope, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, NULL, ?, '[]', 'company', ?, ?)",
        )
        .bind(id.to_string())
        .bind(company_id.to_string())
        .bind(key)
        .bind(key)
        .bind(name)
        .bind(markdown)
        .bind(&stamp)
        .bind(&stamp)
        .execute(&self.pool)
        .await
        .map_err(|e| match e {
            sqlx::Error::Database(ref d) if d.is_unique_violation() => StoreError::Conflict(
                "a skill with this key already exists in this company".to_owned(),
            ),
            other => StoreError::Database(other),
        })?;
        Ok(id)
    }

    /// One skill scoped to its company; absent or cross-company
    /// is `NotFound` (pinned return is `Value`, not `Option`).
    pub async fn get_company_skill(&self, company_id: Uuid, skill_id: Uuid) -> StoreResult<Value> {
        let row = sqlx::query("SELECT id,company_id,key,slug,name,description,markdown,categories_json,sharing_scope,created_at,updated_at,star_count,fork_count,current_version_id,forked_from_skill_id,forked_from_company_id FROM company_skills WHERE company_id = ? AND id = ?")
            .bind(company_id.to_string())
            .bind(skill_id.to_string())
            .fetch_optional(&self.pool)
            .await?
            .ok_or_else(|| StoreError::NotFound(format!("company skill {skill_id}")))?;
        company_skill_from(&row)
    }

    /// Category tallies over `categories_json` (Phase 9 contract
    /// section 7): `[{slug, count}]`, count DESC then slug ASC.
    /// A skill listing the same slug twice counts once; entries
    /// may be strings or objects carrying `slug` (defensive read).
    pub async fn skill_category_counts(&self, company_id: Uuid) -> StoreResult<Vec<Value>> {
        let rows = sqlx::query("SELECT categories_json FROM company_skills WHERE company_id = ?")
            .bind(company_id.to_string())
            .fetch_all(&self.pool)
            .await?;
        let mut counts: std::collections::BTreeMap<String, i64> = std::collections::BTreeMap::new();
        for row in &rows {
            let categories = json_text(row, "categories_json")?;
            let Some(items) = categories.as_array() else {
                continue;
            };
            let mut seen: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
            for item in items {
                let slug = match item.as_str() {
                    Some(slug) => Some(slug.to_owned()),
                    None => item.get("slug").and_then(Value::as_str).map(str::to_owned),
                };
                if let Some(slug) = slug.filter(|s| !s.is_empty()) {
                    seen.insert(slug);
                }
            }
            for slug in seen {
                *counts.entry(slug).or_insert(0) += 1;
            }
        }
        let mut pairs: Vec<(String, i64)> = counts.into_iter().collect();
        pairs.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        Ok(pairs
            .into_iter()
            .map(|(slug, count)| serde_json::json!({ "slug": slug, "count": count }))
            .collect())
    }

    /// Resolve `reference` as skill id-UUID, else key, else slug,
    /// company-scoped (Phase 9 contract sections 2.5/7). `None`
    /// when nothing matches in this company.
    pub async fn get_company_skill_by_ref(
        &self,
        company_id: Uuid,
        reference: &str,
    ) -> StoreResult<Option<Value>> {
        let company_text = company_id.to_string();
        if let Ok(skill_uuid) = Uuid::parse_str(reference) {
            let row = sqlx::query("SELECT id,company_id,key,slug,name,description,markdown,categories_json,sharing_scope,created_at,updated_at,star_count,fork_count,current_version_id,forked_from_skill_id,forked_from_company_id FROM company_skills WHERE company_id = ? AND id = ?")
                .bind(&company_text)
                .bind(skill_uuid.to_string())
                .fetch_optional(&self.pool)
                .await?;
            if let Some(row) = row {
                return Ok(Some(company_skill_from(&row)?));
            }
        }
        let row = sqlx::query(
            "SELECT id,company_id,key,slug,name,description,markdown,categories_json,sharing_scope,created_at,updated_at,star_count,fork_count,current_version_id,forked_from_skill_id,forked_from_company_id FROM company_skills WHERE company_id = ? AND (key = ? OR slug = ?) \
             ORDER BY key ASC, id ASC",
        )
        .bind(&company_text)
        .bind(reference)
        .bind(reference)
        .fetch_optional(&self.pool)
        .await?;
        match row {
            Some(row) => Ok(Some(company_skill_from(&row)?)),
            None => Ok(None),
        }
    }

    // -- execution workspaces (Phase 8 contract section 3.6,
    //    migration 0015; read tier only) ---------------------------

    pub async fn get_execution_workspace(
        &self,
        id: Uuid,
        include_runtime_services: bool,
    ) -> StoreResult<Option<Value>> {
        let row = sqlx::query("SELECT id,company_id,project_id,project_workspace_id,source_issue_id,mode,strategy_type,name,status,cwd,repo_url,base_ref,branch_name,provider_type,provider_ref,derived_from_execution_workspace_id,last_used_at,opened_at,closed_at,cleanup_eligible_at,cleanup_reason,metadata_json,created_at,updated_at FROM execution_workspaces WHERE id = ?")
            .bind(id.to_string())
            .fetch_optional(&self.pool)
            .await?;
        match row {
            Some(row) => {
                let services = if include_runtime_services {
                    Some(self.workspace_runtime_services(&row, id).await?)
                } else {
                    None
                };
                Ok(Some(execution_workspace_value(&row, services)?))
            }
            None => Ok(None),
        }
    }

    /// All workspaces in a company, oldest first, without
    /// runtime services (store completeness; no list route this
    /// phase, contract section 3.4).
    pub async fn list_execution_workspaces(&self, company_id: Uuid) -> StoreResult<Vec<Value>> {
        let rows = sqlx::query(
            "SELECT id,company_id,project_id,project_workspace_id,source_issue_id,mode,strategy_type,name,status,cwd,repo_url,base_ref,branch_name,provider_type,provider_ref,derived_from_execution_workspace_id,last_used_at,opened_at,closed_at,cleanup_eligible_at,cleanup_reason,metadata_json,created_at,updated_at FROM execution_workspaces WHERE company_id = ? \
             ORDER BY created_at ASC, id ASC",
        )
        .bind(company_id.to_string())
        .fetch_all(&self.pool)
        .await?;
        rows.iter()
            .map(|row| execution_workspace_value(row, None))
            .collect()
    }

    /// The workspace linked from `issues.execution_workspace_id`
    /// (migration 0015), runtime services included; `None` when
    /// the issue is absent, unlinked, the workspace is gone, or
    /// the workspace belongs to another company (Phase 8 review
    /// LOW: a mislinked cross-company workspace id must not leak).
    pub async fn get_execution_workspace_for_issue(
        &self,
        issue_id: Uuid,
    ) -> StoreResult<Option<Value>> {
        let row = sqlx::query(
            "SELECT w.id, w.company_id, w.project_id, w.project_workspace_id, w.source_issue_id, w.mode, w.strategy_type, w.name, w.status, w.cwd, w.repo_url, w.base_ref, w.branch_name, w.provider_type, w.provider_ref, w.derived_from_execution_workspace_id, w.last_used_at, w.opened_at, w.closed_at, w.cleanup_eligible_at, w.cleanup_reason, w.metadata_json, w.created_at, w.updated_at FROM execution_workspaces w \
             JOIN issues i ON i.execution_workspace_id = w.id \
             AND w.company_id = i.company_id WHERE i.id = ?",
        )
        .bind(issue_id.to_string())
        .fetch_optional(&self.pool)
        .await?;
        match row {
            Some(row) => {
                let workspace_id = parse_uuid("id", &text(&row, "id")?)?;
                let services = self.workspace_runtime_services(&row, workspace_id).await?;
                Ok(Some(execution_workspace_value(&row, Some(services))?))
            }
            None => Ok(None),
        }
    }

    async fn workspace_runtime_services(
        &self,
        workspace_row: &sqlx::any::AnyRow,
        workspace_id: Uuid,
    ) -> StoreResult<Vec<Value>> {
        let company_id = text(workspace_row, "company_id")?;
        let rows = sqlx::query(
            "SELECT id,company_id,project_id,project_workspace_id,execution_workspace_id,issue_id,scope_type,scope_id,service_name,status,lifecycle,reuse_key,command,cwd,port,url,provider,provider_ref,owner_agent_id,started_by_run_id,last_used_at,started_at,stopped_at,stop_policy_json,exposure_json,exposure_handle,backend_url,health_status,config_index,created_at,updated_at FROM workspace_runtime_services \
             WHERE execution_workspace_id = ? AND company_id = ? \
             ORDER BY created_at ASC, id ASC",
        )
        .bind(workspace_id.to_string())
        .bind(company_id)
        .fetch_all(&self.pool)
        .await?;
        rows.iter().map(workspace_runtime_service_value).collect()
    }

    // -- issue interactions (Phase 8 contract section 4.4, S2) ----

    /// Scoped interaction fetch (company + issue + id). The SRV
    /// resolver evaluator consumes the raw columns (policies,
    /// addressees, `sourceRunId`, payload, result) from this
    /// projection; presentation redaction is the handler's call.
    pub async fn get_interaction(
        &self,
        company_id: Uuid,
        issue_id: Uuid,
        interaction_id: Uuid,
    ) -> StoreResult<Option<Value>> {
        let row = sqlx::query(
            "SELECT id,company_id,issue_id,kind,status,continuation_policy,requested_resolver_policy,effective_resolver_policy,resolver_policy_provenance,effective_resolver_policy_source,idempotency_key,origin_comment_ids,source_comment_id,source_run_id,title,summary,created_by_agent_id,addressee_agent_id,addressee_user_id,created_by_user_id,resolved_by_agent_id,resolved_by_run_id,resolved_by_user_id,payload,result,resolved_at,dismissed_at,dismissed_by_user_id,created_at,updated_at FROM issue_thread_interactions \
             WHERE company_id = ? AND issue_id = ? AND id = ?",
        )
        .bind(company_id.to_string())
        .bind(issue_id.to_string())
        .bind(interaction_id.to_string())
        .fetch_optional(&self.pool)
        .await?;
        match row {
            Some(row) => Ok(Some(interaction_value(&row)?)),
            None => Ok(None),
        }
    }

    /// Terminal-once claim: `UPDATE ... WHERE status = 'pending'`;
    /// `None` means already resolved (or absent under this
    /// scope) — the caller maps that to 409 after its own scoped
    /// fetch. Returns the claimed row.
    pub async fn claim_interaction_resolution(
        &self,
        company_id: Uuid,
        issue_id: Uuid,
        interaction_id: Uuid,
        new_status: &str,
        result_json: &str,
        resolved_by_agent_id: Option<Uuid>,
        resolved_by_run_id: Option<Uuid>,
        resolved_by_user_id: Option<String>,
        stamp: &str,
    ) -> StoreResult<Option<Value>> {
        let mut conn = self.pool.acquire().await?;
        Self::claim_interaction_resolution_tx(
            &mut conn,
            company_id,
            issue_id,
            interaction_id,
            new_status,
            result_json,
            resolved_by_agent_id,
            resolved_by_run_id,
            resolved_by_user_id,
            stamp,
        )
        .await
    }

    /// Executor variant of `claim_interaction_resolution`: runs
    /// on the caller's transaction connection so the respond
    /// handler composes claim + delivery insert atomically
    /// (contract section 4.4 executor pin).
    pub async fn claim_interaction_resolution_tx(
        conn: &mut sqlx::AnyConnection,
        company_id: Uuid,
        issue_id: Uuid,
        interaction_id: Uuid,
        new_status: &str,
        result_json: &str,
        resolved_by_agent_id: Option<Uuid>,
        resolved_by_run_id: Option<Uuid>,
        resolved_by_user_id: Option<String>,
        stamp: &str,
    ) -> StoreResult<Option<Value>> {
        let updated = sqlx::query(
            "UPDATE issue_thread_interactions SET \
                 status = ?, result = ?, resolved_by_agent_id = ?, \
                 resolved_by_run_id = ?, resolved_by_user_id = ?, \
                 resolved_at = ?, updated_at = ? \
             WHERE company_id = ? AND issue_id = ? AND id = ? AND status = 'pending'",
        )
        .bind(new_status)
        .bind(result_json)
        .bind(resolved_by_agent_id.map(|id| id.to_string()))
        .bind(resolved_by_run_id.map(|id| id.to_string()))
        .bind(resolved_by_user_id)
        .bind(stamp)
        .bind(stamp)
        .bind(company_id.to_string())
        .bind(issue_id.to_string())
        .bind(interaction_id.to_string())
        .execute(&mut *conn)
        .await?;
        if updated.rows_affected() == 0 {
            return Ok(None);
        }
        let row = sqlx::query(
            "SELECT id,company_id,issue_id,kind,status,continuation_policy,requested_resolver_policy,effective_resolver_policy,resolver_policy_provenance,effective_resolver_policy_source,idempotency_key,origin_comment_ids,source_comment_id,source_run_id,title,summary,created_by_agent_id,addressee_agent_id,addressee_user_id,created_by_user_id,resolved_by_agent_id,resolved_by_run_id,resolved_by_user_id,payload,result,resolved_at,dismissed_at,dismissed_by_user_id,created_at,updated_at FROM issue_thread_interactions \
             WHERE company_id = ? AND issue_id = ? AND id = ?",
        )
        .bind(company_id.to_string())
        .bind(issue_id.to_string())
        .bind(interaction_id.to_string())
        .fetch_optional(&mut *conn)
        .await?;
        match row {
            Some(row) => Ok(Some(interaction_value(&row)?)),
            None => Ok(None),
        }
    }

    /// One respond-delivery row (migration 0016). Persistence
    /// only — the delivery consumer is deferred (contract
    /// section 10); this op never claims a live delivery.
    pub async fn insert_question_delivery(
        &self,
        company_id: Uuid,
        issue_id: Uuid,
        interaction_id: Uuid,
        answered_by_agent_id: Option<Uuid>,
        answered_by_user_id: Option<String>,
        result_json: &str,
    ) -> StoreResult<Uuid> {
        let mut conn = self.pool.acquire().await?;
        Self::insert_question_delivery_tx(
            &mut conn,
            company_id,
            issue_id,
            interaction_id,
            answered_by_agent_id,
            answered_by_user_id,
            result_json,
        )
        .await
    }

    /// Executor variant of `insert_question_delivery` for the
    /// atomic claim+delivery respond transaction (section 4.4).
    pub async fn insert_question_delivery_tx(
        conn: &mut sqlx::AnyConnection,
        company_id: Uuid,
        issue_id: Uuid,
        interaction_id: Uuid,
        answered_by_agent_id: Option<Uuid>,
        answered_by_user_id: Option<String>,
        result_json: &str,
    ) -> StoreResult<Uuid> {
        let id = new_id();
        sqlx::query(
            "INSERT INTO issue_question_deliveries \
                 (id, company_id, issue_id, interaction_id, \
                  answered_by_agent_id, answered_by_user_id, result_json, created_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(id.to_string())
        .bind(company_id.to_string())
        .bind(issue_id.to_string())
        .bind(interaction_id.to_string())
        .bind(answered_by_agent_id.map(|v| v.to_string()))
        .bind(answered_by_user_id)
        .bind(result_json)
        .bind(fmt_time(now()))
        .execute(&mut *conn)
        .await
        .map_err(|e| {
            constraint_conflict(
                e,
                "referenced company, issue, interaction or agent does not exist in this scope"
                    .to_owned(),
            )
        })?;
        Ok(id)
    }

    /// Board dismiss: stamps `dismissed_at`/`dismissed_by_user_id`
    /// only (no status claim, no wake — section 4.2). `None` when
    /// already dismissed or absent under this scope (second
    /// concurrent dismiss -> 409 at the handler).
    pub async fn dismiss_interaction(
        &self,
        company_id: Uuid,
        issue_id: Uuid,
        interaction_id: Uuid,
        dismissed_by_user_id: String,
        stamp: &str,
    ) -> StoreResult<Option<Value>> {
        let updated = sqlx::query(
            "UPDATE issue_thread_interactions SET \
                 dismissed_at = ?, dismissed_by_user_id = ?, updated_at = ? \
             WHERE company_id = ? AND issue_id = ? AND id = ? AND dismissed_at IS NULL",
        )
        .bind(stamp)
        .bind(&dismissed_by_user_id)
        .bind(stamp)
        .bind(company_id.to_string())
        .bind(issue_id.to_string())
        .bind(interaction_id.to_string())
        .execute(&self.pool)
        .await?;
        if updated.rows_affected() == 0 {
            return Ok(None);
        }
        self.get_interaction(company_id, issue_id, interaction_id)
            .await
    }

    // -- environments (Phase 7 contract section 6.1, migration 0009) ------
    //
    // Instance-scoped registry ops mirroring the pinned semantics the
    // handlers ran as pool SQL: duplicate name -> `Conflict`, second
    // `local` driver (create or patch-to-local excluding self) ->
    // `Conflict`, COALESCE keep-unchanged update with `updated_at`
    // bump, unparseable stored JSON -> `InvalidJson`.

    pub async fn create_environment(
        &self,
        name: &str,
        description: Option<&str>,
        driver: &str,
        status: Option<&str>,
        config: &Value,
        env_vars: &Value,
        metadata: &Value,
    ) -> StoreResult<EnvironmentRow> {
        // `status` None => `active` (Phase 8 contract section 7
        // pinned signature); enum validation is the handler's.
        let config_text = serde_json::to_string(config)
            .map_err(|e| StoreError::InvalidData("config".to_owned(), e.to_string()))?;
        let env_vars_text = serde_json::to_string(env_vars)
            .map_err(|e| StoreError::InvalidData("env_vars".to_owned(), e.to_string()))?;
        let metadata_text = serde_json::to_string(metadata)
            .map_err(|e| StoreError::InvalidData("metadata".to_owned(), e.to_string()))?;
        let id = new_id();
        let stamp = fmt_time(now());
        let mut tx = self.pool.begin().await?;
        let name_taken = sqlx::query_scalar::<_, i64>("SELECT 1 FROM environments WHERE name = ?")
            .bind(name)
            .fetch_optional(&mut *tx)
            .await?;
        if name_taken.is_some() {
            return Err(StoreError::Conflict(
                "an environment with this name already exists".to_owned(),
            ));
        }
        if driver == "local" {
            let local_taken = sqlx::query_scalar::<_, i64>(
                "SELECT 1 FROM environments WHERE driver = 'local' LIMIT 1",
            )
            .fetch_optional(&mut *tx)
            .await?;
            if local_taken.is_some() {
                return Err(StoreError::Conflict(
                    "A local environment already exists for this instance.".to_owned(),
                ));
            }
        }
        let inserted = sqlx::query(
            "INSERT INTO environments \
                 (id, name, description, driver, status, config_json, env_vars_json, metadata_json, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(id.to_string())
        .bind(name)
        .bind(description)
        .bind(driver)
        .bind(status.unwrap_or("active"))
        .bind(&config_text)
        .bind(&env_vars_text)
        .bind(&metadata_text)
        .bind(&stamp)
        .bind(&stamp)
        .execute(&mut *tx)
        .await;
        // Race backstops (migration 0017): the name UNIQUE and
        // the partial `environments_local_driver_idx` both
        // surface as unique violations; map by driver message
        // so a lost local race is not mislabeled as a name clash.
        if let Err(err) = inserted {
            return Err(environment_unique_conflict(err));
        }
        tx.commit().await?;
        self.get_environment(id)
            .await?
            .ok_or_else(|| StoreError::NotFound(format!("environment {id}")))
    }

    pub async fn get_environment(&self, id: Uuid) -> StoreResult<Option<EnvironmentRow>> {
        let row = sqlx::query("SELECT id,name,description,driver,status,config_json,env_vars_json,metadata_json,created_at,updated_at FROM environments WHERE id = ?")
            .bind(id.to_string())
            .fetch_optional(&self.pool)
            .await?;
        match row {
            Some(row) => Ok(Some(environment_from(&row)?)),
            None => Ok(None),
        }
    }

    pub async fn list_environments(
        &self,
        status: Option<&str>,
        driver: Option<&str>,
    ) -> StoreResult<Vec<EnvironmentRow>> {
        let rows = sqlx::query(
            "SELECT id,name,description,driver,status,config_json,env_vars_json,metadata_json,created_at,updated_at FROM environments \
             WHERE (? IS NULL OR status = ?) AND (? IS NULL OR driver = ?) \
             ORDER BY created_at ASC, name ASC",
        )
        .bind(status)
        .bind(status)
        .bind(driver)
        .bind(driver)
        .fetch_all(&self.pool)
        .await?;
        rows.iter().map(environment_from).collect()
    }

    /// Keep-unchanged update with null-clearing (Phase 8 contract
    /// section 7 pinned signature; encoding recorded here):
    /// outer `None` keeps the stored value for every field;
    /// `description: Some(None)` clears to NULL; `metadata:
    /// Some(None)` clears to stored `'{}'` (presentation shows
    /// null; stored `{}` vs upstream null is the recorded
    /// divergence). `name: Some(..)` renames (duplicate excluding
    /// self -> `Conflict`). Patching an absent row is `NotFound`;
    /// moving the row to `driver='local'` while another local row
    /// exists is `Conflict` (the row itself never counts).
    pub async fn update_environment(
        &self,
        id: Uuid,
        name: Option<&str>,
        description: Option<Option<&str>>,
        driver: Option<&str>,
        status: Option<&str>,
        config: Option<&Value>,
        env_vars: Option<&Value>,
        metadata: Option<Option<&Value>>,
    ) -> StoreResult<EnvironmentRow> {
        let config_text = match config {
            Some(value) => Some(
                serde_json::to_string(value)
                    .map_err(|e| StoreError::InvalidData("config".to_owned(), e.to_string()))?,
            ),
            None => None,
        };
        let env_vars_text = match env_vars {
            Some(value) => Some(
                serde_json::to_string(value)
                    .map_err(|e| StoreError::InvalidData("env_vars".to_owned(), e.to_string()))?,
            ),
            None => None,
        };
        // `metadata` encoding needs the stored row (null-clear
        // writes `{}`), so it resolves after `current` loads.
        let stamp = fmt_time(now());
        let mut tx = self.pool.begin().await?;
        let existing = sqlx::query("SELECT id,name,description,driver,status,config_json,env_vars_json,metadata_json,created_at,updated_at FROM environments WHERE id = ?")
            .bind(id.to_string())
            .fetch_optional(&mut *tx)
            .await?
            .ok_or_else(|| StoreError::NotFound(format!("environment {id}")))?;
        let current = environment_from(&existing)?;
        let next_name = name
            .map(str::to_owned)
            .unwrap_or_else(|| current.name.clone());
        let next_description = match description {
            None => current.description.clone(),
            Some(None) => None,
            Some(Some(text)) => Some(text.to_owned()),
        };
        let next_metadata = match metadata {
            None => current.metadata.clone(),
            Some(None) => serde_json::json!({}),
            Some(Some(value)) => value.clone(),
        };
        let next_metadata_text = serde_json::to_string(&next_metadata)
            .map_err(|e| StoreError::InvalidData("metadata".to_owned(), e.to_string()))?;
        let next_driver = driver.unwrap_or(&current.driver);
        if next_name != current.name {
            let name_taken = sqlx::query_scalar::<_, i64>(
                "SELECT 1 FROM environments WHERE name = ? AND id != ? LIMIT 1",
            )
            .bind(&next_name)
            .bind(id.to_string())
            .fetch_optional(&mut *tx)
            .await?;
            if name_taken.is_some() {
                return Err(StoreError::Conflict(
                    "an environment with this name already exists".to_owned(),
                ));
            }
        }
        if next_driver == "local" {
            let other_local = sqlx::query_scalar::<_, i64>(
                "SELECT 1 FROM environments WHERE driver = 'local' AND id != ? LIMIT 1",
            )
            .bind(id.to_string())
            .fetch_optional(&mut *tx)
            .await?;
            if other_local.is_some() {
                return Err(StoreError::Conflict(
                    "A local environment already exists for this instance.".to_owned(),
                ));
            }
        }
        // Computed full-row write (null-clear semantics above);
        // unique backstops map through the same helper as create.
        let updated_rows = sqlx::query(
            "UPDATE environments SET \
                 name = ?, description = ?, driver = ?, status = ?, \
                 config_json = COALESCE(?, config_json), \
                 env_vars_json = COALESCE(?, env_vars_json), \
                 metadata_json = ?, updated_at = ? \
             WHERE id = ?",
        )
        .bind(&next_name)
        .bind(next_description.as_deref())
        .bind(next_driver)
        .bind(status.unwrap_or(&current.status))
        .bind(config_text.as_deref())
        .bind(env_vars_text.as_deref())
        .bind(&next_metadata_text)
        .bind(&stamp)
        .bind(id.to_string())
        .execute(&mut *tx)
        .await;
        if let Err(err) = updated_rows {
            return Err(environment_unique_conflict(err));
        }
        let row = sqlx::query("SELECT id,name,description,driver,status,config_json,env_vars_json,metadata_json,created_at,updated_at FROM environments WHERE id = ?")
            .bind(id.to_string())
            .fetch_one(&mut *tx)
            .await?;
        let updated = environment_from(&row)?;
        tx.commit().await?;
        Ok(updated)
    }

    pub async fn delete_environment(&self, id: Uuid) -> StoreResult<bool> {
        let result = sqlx::query("DELETE FROM environments WHERE id = ?")
            .bind(id.to_string())
            .execute(&self.pool)
            .await?;
        Ok(result.rows_affected() > 0)
    }

    // -- instance settings (Phase 8 contract section 7, migration
    //    0017 singleton) -------------------------------------------

    /// The singleton settings row as
    /// `{defaultEnvironmentId, general, experimental}` (JSON
    /// columns parsed). A missing singleton row (migration 0017
    /// seeds it; a hand-deleted row is the only way absent) is
    /// re-seeded on read, never invented per call beyond that.
    pub async fn get_instance_settings(&self) -> StoreResult<Value> {
        let row = sqlx::query(
            "SELECT default_environment_id, general_json, experimental_json \
             FROM instance_settings WHERE singleton_key = 'default'",
        )
        .fetch_optional(&self.pool)
        .await?;
        let row = match row {
            Some(row) => row,
            None => {
                let stamp = fmt_time(now());
                sqlx::query(
                    "INSERT INTO instance_settings \
                         (id, singleton_key, default_environment_id, general_json, experimental_json, created_at, updated_at) \
                     VALUES (1, 'default', NULL, '{}', '{}', ?, ?) \
                     ON CONFLICT (singleton_key) DO NOTHING",
                )
                .bind(&stamp)
                .bind(&stamp)
                .execute(&self.pool)
                .await?;
                sqlx::query(
                    "SELECT default_environment_id, general_json, experimental_json \
                     FROM instance_settings WHERE singleton_key = 'default'",
                )
                .fetch_one(&self.pool)
                .await?
            }
        };
        Ok(serde_json::json!({
            "defaultEnvironmentId": opt_text(&row, "default_environment_id")?,
            "general": json_text(&row, "general_json")?,
            "experimental": json_text(&row, "experimental_json")?,
        }))
    }

    /// Upsert the singleton default environment (`None` clears).
    /// A `Some` id that names no environment row is `NotFound`;
    /// the handler gate is instance-admin (contract item 2, at
    /// the route layer; exposed via PATCH
    /// `/api/instance/settings`, Phase 9 contract 6.1).
    pub async fn set_instance_default_environment(
        &self,
        environment_id: Option<Uuid>,
    ) -> StoreResult<()> {
        if let Some(id) = environment_id
            && self.get_environment(id).await?.is_none()
        {
            return Err(StoreError::NotFound(format!("environment {id}")));
        }
        let stamp = fmt_time(now());
        sqlx::query(
            "INSERT INTO instance_settings \
                 (id, singleton_key, default_environment_id, general_json, experimental_json, created_at, updated_at) \
             VALUES (1, 'default', ?, '{}', '{}', ?, ?) \
             ON CONFLICT (singleton_key) DO UPDATE SET \
                 default_environment_id = excluded.default_environment_id, \
                 updated_at = excluded.updated_at",
        )
        .bind(environment_id.map(|id| id.to_string()))
        .bind(&stamp)
        .bind(&stamp)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Shallow-merge `patch` into the singleton experimental
    /// object (Phase 9 contract section 6.1): a `null` value
    /// deletes its key, any other value sets it. Returns the
    /// merged experimental object. Non-object patch →
    /// `InvalidData`. Key-level validation is the route layer's
    /// (the bounded single-key slice lives in L3's handler).
    pub async fn set_instance_experimental(&self, patch: &Value) -> StoreResult<Value> {
        let Some(patch_obj) = patch.as_object() else {
            return Err(StoreError::InvalidData(
                "experimental patch".to_owned(),
                "must be a JSON object".to_owned(),
            ));
        };
        let mut tx = self.pool.begin().await?;
        let row = sqlx::query(
            "SELECT experimental_json FROM instance_settings WHERE singleton_key = 'default'",
        )
        .fetch_optional(&mut *tx)
        .await?;
        let mut merged = match row {
            Some(row) => json_text(&row, "experimental_json")?,
            None => serde_json::json!({}),
        };
        let Some(merged_obj) = merged.as_object_mut() else {
            return Err(StoreError::InvalidData(
                "experimental_json".to_owned(),
                "stored experimental value is not an object".to_owned(),
            ));
        };
        for (key, value) in patch_obj {
            if value.is_null() {
                merged_obj.remove(key);
            } else {
                merged_obj.insert(key.clone(), value.clone());
            }
        }
        let encoded = serde_json::to_string(&merged)
            .map_err(|e| StoreError::InvalidData("experimental".to_owned(), e.to_string()))?;
        let stamp = fmt_time(now());
        sqlx::query(
            "INSERT INTO instance_settings \
                 (id, singleton_key, default_environment_id, general_json, experimental_json, created_at, updated_at) \
             VALUES (1, 'default', NULL, '{}', ?, ?, ?) \
             ON CONFLICT (singleton_key) DO UPDATE SET \
                 experimental_json = excluded.experimental_json, \
                 updated_at = excluded.updated_at",
        )
        .bind(&encoded)
        .bind(&stamp)
        .bind(&stamp)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(merged)
    }

    // -- plugin configs (Phase 7 contract section 7.2, migration 0013) ---

    pub async fn get_plugin_config(
        &self,
        plugin_id: &str,
        company_id: Uuid,
    ) -> StoreResult<Option<Value>> {
        let row = sqlx::query(
            "SELECT config_json FROM plugin_configs \
             WHERE plugin_id = ? AND company_id = ?",
        )
        .bind(plugin_id)
        .bind(company_id.to_string())
        .fetch_optional(&self.pool)
        .await?;
        match row {
            Some(row) => Ok(Some(json_text(&row, "config_json")?)),
            None => Ok(None),
        }
    }

    pub async fn set_plugin_config(
        &self,
        plugin_id: &str,
        company_id: Uuid,
        config: &Value,
    ) -> StoreResult<()> {
        let stamp = fmt_time(now());
        let encoded = serde_json::to_string(config)
            .map_err(|e| StoreError::InvalidData("config".to_owned(), e.to_string()))?;
        let company_text = company_id.to_string();
        // Single atomic upsert (Phase 8 contract section 6.3):
        // the prior SELECT-then-INSERT raced on concurrent
        // first-writes (both saw no row, both inserted, loser
        // surfaced a unique-violation error). `created_at` is
        // insert-only; conflict updates config + `updated_at`.
        sqlx::query(
            "INSERT INTO plugin_configs \
                 (plugin_id, company_id, config_json, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?) \
             ON CONFLICT (plugin_id, company_id) DO UPDATE SET \
                 config_json = excluded.config_json, \
                 updated_at = excluded.updated_at",
        )
        .bind(plugin_id)
        .bind(&company_text)
        .bind(&encoded)
        .bind(&stamp)
        .bind(&stamp)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Every company holding a config row for `plugin_id`,
    /// ascending (Phase 9 contract section 3.1 boot-seed input).
    pub async fn list_plugin_config_companies(&self, plugin_id: &str) -> StoreResult<Vec<Uuid>> {
        let rows = sqlx::query(
            "SELECT company_id FROM plugin_configs WHERE plugin_id = ? ORDER BY company_id ASC",
        )
        .bind(plugin_id)
        .fetch_all(&self.pool)
        .await?;
        let mut out = Vec::with_capacity(rows.len());
        for row in &rows {
            out.push(parse_uuid("company_id", &text(row, "company_id")?)?);
        }
        Ok(out)
    }

    // -- workspace preferences (Phase 7 contract section 8.1, migration
    //    0012) ----------------------------------------------------------
    //
    // Instance-wide per-user row (no company scope). `None` means
    // "not supplied": on update the stored value is kept (so the
    // timezone cannot be cleared through this op — pinned shape);
    // on insert the defaults are coordinator=true/classic=false,
    // time_zone=NULL. `classic` always mirrors `!coordinator`.

    pub async fn get_workspace_preference(
        &self,
        user_id: Uuid,
    ) -> StoreResult<Option<WorkspacePreferenceRow>> {
        let row = sqlx::query("SELECT id,user_id,coordinator_workspace_enabled,classic_workspace_enabled,time_zone,created_at,updated_at FROM user_workspace_preferences WHERE user_id = ?")
            .bind(user_id.to_string())
            .fetch_optional(&self.pool)
            .await?;
        match row {
            Some(row) => Ok(Some(workspace_preference_from(&row)?)),
            None => Ok(None),
        }
    }

    pub async fn set_workspace_preference(
        &self,
        user_id: Uuid,
        coordinator: Option<bool>,
        time_zone: Option<String>,
    ) -> StoreResult<WorkspacePreferenceRow> {
        let stamp = fmt_time(now());
        let user_text = user_id.to_string();
        let mut tx = self.pool.begin().await?;
        let existing = sqlx::query("SELECT id,user_id,coordinator_workspace_enabled,classic_workspace_enabled,time_zone,created_at,updated_at FROM user_workspace_preferences WHERE user_id = ?")
            .bind(&user_text)
            .fetch_optional(&mut *tx)
            .await?;
        let row_id = match existing {
            Some(row) => {
                let current = workspace_preference_from(&row)?;
                let coordinator_next = coordinator.unwrap_or(current.coordinator_workspace_enabled);
                let classic_next = !coordinator_next;
                let time_zone_next = time_zone.or(current.time_zone);
                sqlx::query(
                    "UPDATE user_workspace_preferences SET \
                         coordinator_workspace_enabled = ?, \
                         classic_workspace_enabled = ?, \
                         time_zone = ?, updated_at = ? \
                     WHERE user_id = ?",
                )
                .bind(i64::from(coordinator_next))
                .bind(i64::from(classic_next))
                .bind(time_zone_next)
                .bind(&stamp)
                .bind(&user_text)
                .execute(&mut *tx)
                .await?;
                current.id
            }
            None => {
                let coordinator_next = coordinator.unwrap_or(true);
                let classic_next = !coordinator_next;
                let id = new_id();
                sqlx::query(
                    "INSERT INTO user_workspace_preferences \
                         (id, user_id, coordinator_workspace_enabled, classic_workspace_enabled, time_zone, created_at, updated_at) \
                     VALUES (?, ?, ?, ?, ?, ?, ?)",
                )
                .bind(id.to_string())
                .bind(&user_text)
                .bind(i64::from(coordinator_next))
                .bind(i64::from(classic_next))
                .bind(time_zone)
                .bind(&stamp)
                .bind(&stamp)
                .execute(&mut *tx)
                .await?;
                id
            }
        };
        let row = sqlx::query("SELECT id,user_id,coordinator_workspace_enabled,classic_workspace_enabled,time_zone,created_at,updated_at FROM user_workspace_preferences WHERE id = ?")
            .bind(row_id.to_string())
            .fetch_one(&mut *tx)
            .await?;
        let saved = workspace_preference_from(&row)?;
        tx.commit().await?;
        Ok(saved)
    }

    // -- plugin state (Phase 5 contract section 6A) ---------------------------

    pub async fn get_plugin_state(
        &self,
        plugin_id: &str,
        scope_kind: &str,
        scope_id: Option<&str>,
        namespace: &str,
        state_key: &str,
    ) -> StoreResult<Option<Value>> {
        let row = sqlx::query(
            "SELECT value_json FROM plugin_state \
             WHERE plugin_id = ? AND scope_kind = ? \
               AND coalesce(scope_id, '') = coalesce(?, '') \
               AND namespace = ? AND state_key = ?",
        )
        .bind(plugin_id)
        .bind(scope_kind)
        .bind(scope_id)
        .bind(namespace)
        .bind(state_key)
        .fetch_optional(&self.pool)
        .await?;
        match row {
            Some(row) => Ok(Some(json_text(&row, "value_json")?)),
            None => Ok(None),
        }
    }

    pub async fn set_plugin_state(
        &self,
        plugin_id: &str,
        scope_kind: &str,
        scope_id: Option<&str>,
        namespace: &str,
        state_key: &str,
        value: &Value,
    ) -> StoreResult<()> {
        let stamp = fmt_time(now());
        let encoded = serde_json::to_string(value)
            .map_err(|e| StoreError::InvalidData("value".to_owned(), e.to_string()))?;
        let mut tx = self.pool.begin().await?;
        let existing = sqlx::query_scalar::<_, i64>(
            "SELECT 1 FROM plugin_state \
             WHERE plugin_id = ? AND scope_kind = ? \
               AND coalesce(scope_id, '') = coalesce(?, '') \
               AND namespace = ? AND state_key = ?",
        )
        .bind(plugin_id)
        .bind(scope_kind)
        .bind(scope_id)
        .bind(namespace)
        .bind(state_key)
        .fetch_optional(&mut *tx)
        .await?;
        if existing.is_some() {
            sqlx::query(
                "UPDATE plugin_state SET value_json = ?, updated_at = ? \
                 WHERE plugin_id = ? AND scope_kind = ? \
                   AND coalesce(scope_id, '') = coalesce(?, '') \
                   AND namespace = ? AND state_key = ?",
            )
            .bind(&encoded)
            .bind(&stamp)
            .bind(plugin_id)
            .bind(scope_kind)
            .bind(scope_id)
            .bind(namespace)
            .bind(state_key)
            .execute(&mut *tx)
            .await?;
        } else {
            sqlx::query(
                "INSERT INTO plugin_state (plugin_id, scope_kind, scope_id, namespace, state_key, value_json, created_at, updated_at) \
                 VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
            )
            .bind(plugin_id)
            .bind(scope_kind)
            .bind(scope_id)
            .bind(namespace)
            .bind(state_key)
            .bind(&encoded)
            .bind(&stamp)
            .bind(&stamp)
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        Ok(())
    }

    pub async fn delete_plugin_state(
        &self,
        plugin_id: &str,
        scope_kind: &str,
        scope_id: Option<&str>,
        namespace: &str,
        state_key: &str,
    ) -> StoreResult<()> {
        sqlx::query(
            "DELETE FROM plugin_state \
             WHERE plugin_id = ? AND scope_kind = ? \
               AND coalesce(scope_id, '') = coalesce(?, '') \
               AND namespace = ? AND state_key = ?",
        )
        .bind(plugin_id)
        .bind(scope_kind)
        .bind(scope_id)
        .bind(namespace)
        .bind(state_key)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    // -- plugin entities (Phase 5 contract section 6B) ------------------------

    pub async fn upsert_plugin_entity(
        &self,
        plugin_id: &str,
        company_id: Option<Uuid>,
        entity_type: &str,
        scope_kind: &str,
        scope_id: Option<&str>,
        external_id: Option<&str>,
        title: Option<&str>,
        status: Option<&str>,
        data: &Value,
    ) -> StoreResult<PluginEntityRow> {
        let stamp = fmt_time(now());
        let encoded = serde_json::to_string(data)
            .map_err(|e| StoreError::InvalidData("data".to_owned(), e.to_string()))?;
        let company_text = company_id.map(|id| id.to_string());
        let mut tx = self.pool.begin().await?;
        let existing = sqlx::query(
            "SELECT id,plugin_id,company_id,entity_type,scope_kind,scope_id,external_id,title,status,data_json,created_at,updated_at FROM plugin_entities \
             WHERE coalesce(company_id, '') = coalesce(?, '') \
               AND plugin_id = ? AND entity_type = ? \
               AND coalesce(external_id, '') = coalesce(?, '')",
        )
        .bind(company_text.as_deref())
        .bind(plugin_id)
        .bind(entity_type)
        .bind(external_id)
        .fetch_optional(&mut *tx)
        .await?;
        let id = match existing {
            Some(row) => {
                let existing_id = text(&row, "id")?;
                sqlx::query(
                    "UPDATE plugin_entities \
                     SET scope_kind = ?, scope_id = ?, title = ?, status = ?, \
                         data_json = ?, updated_at = ? \
                     WHERE id = ?",
                )
                .bind(scope_kind)
                .bind(scope_id)
                .bind(title)
                .bind(status)
                .bind(&encoded)
                .bind(&stamp)
                .bind(&existing_id)
                .execute(&mut *tx)
                .await?;
                existing_id
            }
            None => {
                let id = new_id().to_string();
                sqlx::query(
                    "INSERT INTO plugin_entities (id, plugin_id, company_id, entity_type, scope_kind, scope_id, external_id, title, status, data_json, created_at, updated_at) \
                     VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
                )
                .bind(&id)
                .bind(plugin_id)
                .bind(company_text.as_deref())
                .bind(entity_type)
                .bind(scope_kind)
                .bind(scope_id)
                .bind(external_id)
                .bind(title)
                .bind(status)
                .bind(&encoded)
                .bind(&stamp)
                .bind(&stamp)
                .execute(&mut *tx)
                .await?;
                id
            }
        };
        let row = sqlx::query("SELECT id,plugin_id,company_id,entity_type,scope_kind,scope_id,external_id,title,status,data_json,created_at,updated_at FROM plugin_entities WHERE id = ?")
            .bind(&id)
            .fetch_one(&mut *tx)
            .await?;
        let entity = plugin_entity_from(&row)?;
        tx.commit().await?;
        Ok(entity)
    }

    pub async fn list_plugin_entities(
        &self,
        plugin_id: &str,
        company_id: Option<Uuid>,
        scope_kind: Option<&str>,
        scope_id: Option<&str>,
        entity_type: Option<&str>,
        external_id: Option<&str>,
        limit: i64,
        offset: i64,
    ) -> StoreResult<Vec<PluginEntityRow>> {
        // Company filter (Phase 8 contract section 6.4):
        // `Some` reads only that company's rows; `None` reads
        // instance rows only (company_id IS NULL), never
        // another company's rows.
        let company_text = company_id.map(|id| id.to_string());
        let rows = sqlx::query(
            "SELECT id,plugin_id,company_id,entity_type,scope_kind,scope_id,external_id,title,status,data_json,created_at,updated_at FROM plugin_entities \
             WHERE plugin_id = ? \
               AND ((? IS NULL AND company_id IS NULL) OR company_id = ?) \
               AND (? IS NULL OR scope_kind = ?) \
               AND (? IS NULL OR scope_id = ?) \
               AND (? IS NULL OR entity_type = ?) \
               AND (? IS NULL OR external_id = ?) \
             ORDER BY created_at, id \
             LIMIT ? OFFSET ?",
        )
        .bind(plugin_id)
        .bind(company_text.as_deref())
        .bind(company_text.as_deref())
        .bind(scope_kind)
        .bind(scope_kind)
        .bind(scope_id)
        .bind(scope_id)
        .bind(entity_type)
        .bind(entity_type)
        .bind(external_id)
        .bind(external_id)
        .bind(limit)
        .bind(offset)
        .fetch_all(&self.pool)
        .await?;
        rows.iter().map(plugin_entity_from).collect()
    }

    /// Seed one lifecycle inbox row (Phase 8 contract section
    /// 6.5). The core-domain producer is deferred; this op is
    /// the tests/seeding surface only, never a worker-callable
    /// method.
    pub async fn insert_plugin_lifecycle(
        &self,
        plugin_id: &str,
        company_id: Uuid,
        kind: &str,
        payload: &Value,
    ) -> StoreResult<Uuid> {
        let id = Uuid::new_v4();
        let encoded = serde_json::to_string(payload)
            .map_err(|e| StoreError::InvalidData("payload".to_owned(), e.to_string()))?;
        sqlx::query(
            "INSERT INTO plugin_lifecycle_inbox \
                 (id, plugin_id, company_id, kind, payload_json, acked_at, created_at) \
             VALUES (?, ?, ?, ?, ?, NULL, ?)",
        )
        .bind(id.to_string())
        .bind(plugin_id)
        .bind(company_id.to_string())
        .bind(kind)
        .bind(&encoded)
        .bind(fmt_time(now()))
        .execute(&self.pool)
        .await?;
        Ok(id)
    }

    /// Lifecycle inbox rows for one plugin + company, oldest
    /// first (Phase 8 contract section 6.5). Empty inbox
    /// honestly returns an empty vec.
    pub async fn list_plugin_lifecycle(
        &self,
        plugin_id: &str,
        company_id: Uuid,
    ) -> StoreResult<Vec<Value>> {
        let rows = sqlx::query(
            "SELECT id,plugin_id,company_id,kind,payload_json,acked_at,created_at FROM plugin_lifecycle_inbox \
             WHERE plugin_id = ? AND company_id = ? \
             ORDER BY created_at, id",
        )
        .bind(plugin_id)
        .bind(company_id.to_string())
        .fetch_all(&self.pool)
        .await?;
        rows.iter()
            .map(|row| {
                Ok(serde_json::json!({
                    "id": text(row, "id")?,
                    "pluginId": text(row, "plugin_id")?,
                    "companyId": text(row, "company_id")?,
                    "kind": text(row, "kind")?,
                    "payload": json_text(row, "payload_json")?,
                    "ackedAt": opt_text(row, "acked_at")?,
                    "createdAt": text(row, "created_at")?,
                }))
            })
            .collect()
    }

    /// Stamp one inbox row acknowledged. `false` means no row
    /// for this plugin + company + id exists (unknown); an
    /// already-acked known row reports `true` (idempotent ack).
    pub async fn acknowledge_plugin_lifecycle(
        &self,
        plugin_id: &str,
        company_id: Uuid,
        inbox_id: Uuid,
    ) -> StoreResult<bool> {
        let updated = sqlx::query(
            "UPDATE plugin_lifecycle_inbox SET acked_at = ? \
             WHERE id = ? AND plugin_id = ? AND company_id = ? AND acked_at IS NULL",
        )
        .bind(fmt_time(now()))
        .bind(inbox_id.to_string())
        .bind(plugin_id)
        .bind(company_id.to_string())
        .execute(&self.pool)
        .await?;
        if updated.rows_affected() > 0 {
            return Ok(true);
        }
        let existing = sqlx::query_scalar::<_, i64>(
            "SELECT 1 FROM plugin_lifecycle_inbox \
             WHERE id = ? AND plugin_id = ? AND company_id = ?",
        )
        .bind(inbox_id.to_string())
        .bind(plugin_id)
        .bind(company_id.to_string())
        .fetch_optional(&self.pool)
        .await?;
        Ok(existing.is_some())
    }
}

// -- Phase 10 store ops (contract docs/plans/
//    2026-12-09-phase10-contract.md S1-S10; migrations
//    0021-0028) ------------------------------------------------------
//
// Signatures are pinned by the contract verbatim; server lanes
// call these and own HTTP validation/gates. Validation failures
// here are `InvalidData` (route layers map/pre-validate to 422);
// missing or cross-company rows are `NotFound` unless a section
// pins `Conflict`.

fn p10_invalid(what: &str, message: impl Into<String>) -> StoreError {
    StoreError::InvalidData(what.to_owned(), message.into())
}

fn p10_str<'a>(value: &'a Value, key: &str) -> StoreResult<Option<&'a str>> {
    match value.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s)),
        Some(_) => Err(p10_invalid(key, "must be a string")),
    }
}

fn p10_req_str(value: &Value, key: &str) -> StoreResult<String> {
    p10_str(value, key)?
        .map(str::to_owned)
        .ok_or_else(|| p10_invalid(key, "is required"))
}

fn p10_uuid(value: &Value, key: &str) -> StoreResult<Option<Uuid>> {
    match p10_str(value, key)? {
        Some(raw) => Uuid::parse_str(raw)
            .map(Some)
            .map_err(|_| p10_invalid(key, format!("invalid uuid {raw}"))),
        None => Ok(None),
    }
}

fn p10_bool(value: &Value, key: &str, default: bool) -> StoreResult<bool> {
    match value.get(key) {
        None | Some(Value::Null) => Ok(default),
        Some(Value::Bool(b)) => Ok(*b),
        Some(_) => Err(p10_invalid(key, "must be a boolean")),
    }
}

fn p10_i64(value: &Value, key: &str) -> StoreResult<Option<i64>> {
    match value.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(n)) => n
            .as_i64()
            .map(Some)
            .ok_or_else(|| p10_invalid(key, "must be an integer")),
        Some(_) => Err(p10_invalid(key, "must be an integer")),
    }
}

fn p10_f64(value: &Value, key: &str) -> StoreResult<Option<f64>> {
    match value.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(n)) => n
            .as_f64()
            .map(Some)
            .ok_or_else(|| p10_invalid(key, "must be a number")),
        Some(_) => Err(p10_invalid(key, "must be a number")),
    }
}

fn p10_encode(value: &Value) -> StoreResult<String> {
    serde_json::to_string(value).map_err(|e| p10_invalid("json", e.to_string()))
}

fn p10_canonical(value: &Value) -> String {
    match value {
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            let parts: Vec<String> = keys
                .iter()
                .map(|k| {
                    format!(
                        "{}:{}",
                        serde_json::to_string(k.as_str()).unwrap_or_default(),
                        p10_canonical(&map[k.as_str()])
                    )
                })
                .collect();
            format!("{{{}}}", parts.join(","))
        }
        Value::Array(items) => {
            let parts: Vec<String> = items.iter().map(p10_canonical).collect();
            format!("[{}]", parts.join(","))
        }
        other => serde_json::to_string(other).unwrap_or_else(|_| "null".to_owned()),
    }
}

fn p10_sha256_hex(text: &str) -> String {
    use sha2::Digest;
    let digest = sha2::Sha256::digest(text.as_bytes());
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

/// Parse an exact-cents money input (string or number) to i64
/// sub-cents: decimal digits with optional exponent, rounded
/// once half away from zero at 7 fractional places (upstream
/// `money.ts` decimalUnits). Negative magnitudes and values
/// above `i64::MAX` are rejected loud (contract S6.2 pin;
/// upstream numeric(24,7) divergence recorded there).
fn p10_parse_sub_cents(value: &Value) -> StoreResult<i64> {
    let text = match value {
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        _ => {
            return Err(p10_invalid(
                "amountCents",
                "must be a decimal string or number",
            ));
        }
    };
    let t = text.trim();
    if t.is_empty() || t.len() > 160 {
        return Err(p10_invalid("amountCents", "invalid decimal money amount"));
    }
    let (negative, rest) = match t.strip_prefix('-') {
        Some(r) => (true, r),
        None => (false, t.strip_prefix('+').unwrap_or(t)),
    };
    let (mantissa, exponent) = match rest.split_once(['e', 'E']) {
        Some((m, e)) => {
            let exp: i32 = e
                .parse()
                .map_err(|_| p10_invalid("amountCents", "invalid money exponent"))?;
            if exp.unsigned_abs() > 100 {
                return Err(p10_invalid("amountCents", "money exponent out of range"));
            }
            (m, exp)
        }
        None => (rest, 0),
    };
    let (int_part, frac_part) = match mantissa.split_once('.') {
        Some((i, f)) => (i, f),
        None => (mantissa, ""),
    };
    let valid_digits = |s: &str| s.bytes().all(|b| b.is_ascii_digit());
    if int_part.is_empty()
        || !valid_digits(int_part)
        || !valid_digits(frac_part)
        || (mantissa.contains('.') && frac_part.is_empty() && int_part.is_empty())
    {
        return Err(p10_invalid("amountCents", "invalid decimal money amount"));
    }
    let digits_text = format!("{int_part}{frac_part}");
    let significant = digits_text.trim_start_matches('0');
    if significant.len() > 38 {
        return Err(p10_invalid("amountCents", "money exceeds supported range"));
    }
    let digits: u128 = if significant.is_empty() {
        0
    } else {
        significant
            .parse()
            .map_err(|_| p10_invalid("amountCents", "invalid decimal money amount"))?
    };
    let shift: i32 = 7 + exponent - frac_part.len() as i32;
    let magnitude: u128 = if shift >= 0 {
        let factor = 10u128
            .checked_pow(shift as u32)
            .ok_or_else(|| p10_invalid("amountCents", "money exceeds supported range"))?;
        digits
            .checked_mul(factor)
            .ok_or_else(|| p10_invalid("amountCents", "money exceeds supported range"))?
    } else if -shift > 38 {
        0
    } else {
        let divisor = 10u128.pow((-shift) as u32);
        (digits + divisor / 2) / divisor
    };
    if negative && magnitude > 0 {
        return Err(p10_invalid("amountCents", "money cannot be negative"));
    }
    if magnitude > i64::MAX as u128 {
        return Err(p10_invalid(
            "amountCents",
            "money exceeds i64 sub-cent storage",
        ));
    }
    Ok(magnitude as i64)
}

fn p10_opt_f64(row: &sqlx::any::AnyRow, column: &str) -> StoreResult<Option<f64>> {
    row.try_get::<Option<f64>, _>(column)
        .map_err(|e| StoreError::InvalidData(column.to_owned(), e.to_string()))
}

fn p10_merge_meta(base: &Value, extras: &[(&str, Value)]) -> Value {
    let mut object = match base {
        Value::Object(map) => map.clone(),
        _ => serde_json::Map::new(),
    };
    for (key, value) in extras {
        object.insert((*key).to_owned(), value.clone());
    }
    Value::Object(object)
}

const FINANCE_EVENT_KINDS: &[&str] = &[
    "inference_charge",
    "platform_fee",
    "credit_purchase",
    "credit_refund",
    "credit_expiry",
    "byok_fee",
    "gateway_overhead",
    "log_storage_charge",
    "logpush_charge",
    "provisioned_capacity_charge",
    "training_charge",
    "custom_model_import_charge",
    "custom_model_storage_charge",
    "manual_adjustment",
];
const FINANCE_UNITS: &[&str] = &[
    "input_token",
    "output_token",
    "cached_input_token",
    "request",
    "credit_usd",
    "credit_unit",
    "model_unit_minute",
    "model_unit_hour",
    "gb_month",
    "train_token",
    "unknown",
];

fn finance_event_from(row: &sqlx::any::AnyRow) -> StoreResult<Value> {
    let amount = int(row, "amount_sub_cents")?;
    Ok(serde_json::json!({
        "id": text(row, "id")?,
        "companyId": text(row, "company_id")?,
        "agentId": opt_text(row, "agent_id")?,
        "issueId": opt_text(row, "issue_id")?,
        "projectId": opt_text(row, "project_id")?,
        "goalId": opt_text(row, "goal_id")?,
        "heartbeatRunId": opt_text(row, "heartbeat_run_id")?,
        "costEventId": opt_text(row, "cost_event_id")?,
        "idempotencyKey": opt_text(row, "idempotency_key")?,
        "receiptHash": opt_text(row, "receipt_hash")?,
        "billingCode": opt_text(row, "billing_code")?,
        "description": opt_text(row, "description")?,
        "eventKind": text(row, "event_kind")?,
        "direction": text(row, "direction")?,
        "biller": text(row, "biller")?,
        "provider": opt_text(row, "provider")?,
        "executionAdapterType": opt_text(row, "execution_adapter_type")?,
        "pricingTier": opt_text(row, "pricing_tier")?,
        "region": opt_text(row, "region")?,
        "model": opt_text(row, "model")?,
        "quantity": opt_int(row, "quantity")?,
        "unit": opt_text(row, "unit")?,
        "amountSubCents": amount,
        "amountCentsExact": cost_exact_cents(amount),
        "amountCents": cost_spend_cents(amount),
        "currency": text(row, "currency")?,
        "estimated": int(row, "estimated")? != 0,
        "externalInvoiceId": opt_text(row, "external_invoice_id")?,
        "metadataJson": opt_json(row, "metadata_json")?,
        "occurredAt": text(row, "occurred_at")?,
        "createdAt": text(row, "created_at")?,
    }))
}

fn responsibility_area_from(row: &sqlx::any::AnyRow) -> StoreResult<Value> {
    // Mirrors upstream `toResponsibilityArea` (no ownerUserId).
    Ok(serde_json::json!({
        "id": text(row, "id")?,
        "companyId": text(row, "company_id")?,
        "title": text(row, "title")?,
        "description": opt_text(row, "description")?,
        "status": text(row, "status")?,
        "source": text(row, "source")?,
        "proposedByAgentId": opt_text(row, "proposed_by_agent_id")?,
        "sortOrder": int(row, "sort_order")?,
        "createdAt": text(row, "created_at")?,
        "updatedAt": text(row, "updated_at")?,
    }))
}

fn responsibility_from(row: &sqlx::any::AnyRow) -> StoreResult<Value> {
    let metric_kind_raw = opt_text(row, "metric_kind")?;
    let metric_unit = opt_text(row, "metric_unit")?;
    // Upstream legacy default: percentage when unit is "%".
    let metric_kind = Some(metric_kind_raw.unwrap_or_else(|| {
        if metric_unit.as_deref() == Some("%") {
            "percentage".to_owned()
        } else {
            "volume".to_owned()
        }
    }));
    Ok(serde_json::json!({
        "id": text(row, "id")?,
        "companyId": text(row, "company_id")?,
        "ownerUserId": text(row, "owner_user_id")?,
        "areaId": opt_text(row, "area_id")?,
        "title": text(row, "title")?,
        "description": opt_text(row, "description")?,
        "standard": opt_text(row, "standard")?,
        "metricKind": metric_kind,
        "metricName": opt_text(row, "metric_name")?,
        "metricUnit": metric_unit,
        "metricTarget": p10_opt_f64(row, "metric_target")?,
        "metricLow": p10_opt_f64(row, "metric_low")?,
        "metricHigh": p10_opt_f64(row, "metric_high")?,
        "metricCurrent": p10_opt_f64(row, "metric_current")?,
        "metricDirection": opt_text(row, "metric_direction")?,
        "metricUpdatedAt": opt_text(row, "metric_updated_at")?,
        "runByAgentId": opt_text(row, "run_by_agent_id")?,
        "status": text(row, "status")?,
        "source": text(row, "source")?,
        "evidence": opt_text(row, "evidence")?,
        "healthOverride": opt_text(row, "health_override")?,
        "healthNote": opt_text(row, "health_note")?,
        "sortOrder": int(row, "sort_order")?,
        "proposedByAgentId": opt_text(row, "proposed_by_agent_id")?,
        "confirmedAt": opt_text(row, "confirmed_at")?,
        "createdAt": text(row, "created_at")?,
        "updatedAt": text(row, "updated_at")?,
    }))
}

fn responsibility_link_from(row: &sqlx::any::AnyRow) -> StoreResult<Value> {
    Ok(serde_json::json!({
        "id": text(row, "id")?,
        "companyId": text(row, "company_id")?,
        "responsibilityId": text(row, "responsibility_id")?,
        "projectId": opt_text(row, "project_id")?,
        "issueId": opt_text(row, "issue_id")?,
        "routineId": opt_text(row, "routine_id")?,
        "skillId": opt_text(row, "skill_id")?,
        "createdAt": text(row, "created_at")?,
    }))
}

fn decision_bundle_from(row: &sqlx::any::AnyRow) -> StoreResult<Value> {
    Ok(serde_json::json!({
        "id": text(row, "id")?,
        "companyId": text(row, "company_id")?,
        "title": text(row, "title")?,
        "summary": text(row, "summary")?,
        "originAgentId": text(row, "origin_agent_id")?,
        "originIssueId": text(row, "origin_issue_id")?,
        "originRunId": text(row, "origin_run_id")?,
        "createdAt": text(row, "created_at")?,
    }))
}

fn decision_from(row: &sqlx::any::AnyRow) -> StoreResult<Value> {
    Ok(serde_json::json!({
        "id": text(row, "id")?,
        "companyId": text(row, "company_id")?,
        "bundleId": opt_text(row, "bundle_id")?,
        "originAgentId": text(row, "origin_agent_id")?,
        "originIssueId": text(row, "origin_issue_id")?,
        "originRunId": text(row, "origin_run_id")?,
        "ruleKey": opt_text(row, "rule_key")?,
        "title": text(row, "title")?,
        "body": text(row, "body")?,
        "options": json_text(row, "options_json")?,
        "inputs": opt_json(row, "inputs_json")?,
        "status": text(row, "status")?,
        "executionStatus": opt_text(row, "execution_status")?,
        "chosenOptionId": opt_text(row, "chosen_option_id")?,
        "inputValues": opt_json(row, "input_values_json")?,
        "decidedByUserId": opt_text(row, "decided_by_user_id")?,
        "decidedAt": opt_text(row, "decided_at")?,
        "expiresAt": text(row, "expires_at")?,
        "idempotencyKey": opt_text(row, "idempotency_key")?,
        "signedSpec": text(row, "signed_spec")?,
        "targetSnapshots": json_text(row, "target_snapshots_json")?,
        "continuationPolicy": text(row, "continuation_policy")?,
        "metadata": json_text(row, "metadata_json")?,
        "createdAt": text(row, "created_at")?,
        "updatedAt": text(row, "updated_at")?,
    }))
}

fn case_from(row: &sqlx::any::AnyRow) -> StoreResult<Value> {
    Ok(serde_json::json!({
        "id": text(row, "id")?,
        "companyId": text(row, "company_id")?,
        "projectId": opt_text(row, "project_id")?,
        "caseNumber": int(row, "case_number")?,
        "identifier": text(row, "identifier")?,
        "caseType": text(row, "case_type")?,
        "key": opt_text(row, "key")?,
        "title": text(row, "title")?,
        "summary": opt_text(row, "summary")?,
        "status": text(row, "status")?,
        "fields": json_text(row, "fields_json")?,
        "parentCaseId": opt_text(row, "parent_case_id")?,
        "createdByAgentId": opt_text(row, "created_by_agent_id")?,
        "createdByUserId": opt_text(row, "created_by_user_id")?,
        "completedAt": opt_text(row, "completed_at")?,
        "createdAt": text(row, "created_at")?,
        "updatedAt": text(row, "updated_at")?,
    }))
}

fn case_event_from(row: &sqlx::any::AnyRow) -> StoreResult<Value> {
    Ok(serde_json::json!({
        "id": text(row, "id")?,
        "companyId": text(row, "company_id")?,
        "caseId": text(row, "case_id")?,
        "kind": text(row, "kind")?,
        "actorType": text(row, "actor_type")?,
        "actorUserId": opt_text(row, "actor_user_id")?,
        "actorAgentId": opt_text(row, "actor_agent_id")?,
        "runId": opt_text(row, "run_id")?,
        "payload": json_text(row, "payload_json")?,
        "createdAt": text(row, "created_at")?,
        "updatedAt": text(row, "updated_at")?,
    }))
}

fn case_link_from(row: &sqlx::any::AnyRow) -> StoreResult<Value> {
    Ok(serde_json::json!({
        "id": text(row, "id")?,
        "companyId": text(row, "company_id")?,
        "caseId": text(row, "case_id")?,
        "issueId": text(row, "issue_id")?,
        "role": text(row, "role")?,
        "createdByRunId": opt_text(row, "created_by_run_id")?,
        "createdAt": text(row, "created_at")?,
        "updatedAt": text(row, "updated_at")?,
    }))
}

fn label_from(row: &sqlx::any::AnyRow) -> StoreResult<Value> {
    Ok(serde_json::json!({
        "id": text(row, "id")?,
        "companyId": text(row, "company_id")?,
        "name": text(row, "name")?,
        "color": text(row, "color")?,
        "createdAt": text(row, "created_at")?,
        "updatedAt": text(row, "updated_at")?,
    }))
}

/// Case-document joined row (Phase 11 S2): `doc_*` aliases for the
/// `documents` columns plus `link_key`. `with_key_body` adds the
/// upstream `caseDocumentResponse` shape (`key` + `body` alias);
/// `with_latest_body` controls the `latestBody` field (detail
/// embed with bodies excluded upstream selects metadata only).
fn case_document_value(
    row: &sqlx::any::AnyRow,
    with_key_body: bool,
    with_latest_body: bool,
) -> StoreResult<Value> {
    let source_trust: Value = match opt_text(row, "doc_source_trust")? {
        Some(raw) => serde_json::from_str(&raw).unwrap_or(Value::Null),
        None => Value::Null,
    };
    let mut obj = serde_json::json!({
        "id": text(row, "doc_id")?,
        "companyId": text(row, "doc_company_id")?,
        "title": opt_text(row, "doc_title")?,
        "format": text(row, "doc_format")?,
        "latestRevisionId": opt_text(row, "doc_latest_revision_id")?,
        "latestRevisionNumber": int(row, "doc_latest_revision_number")?,
        "createdByAgentId": opt_text(row, "doc_created_by_agent_id")?,
        "createdByUserId": opt_text(row, "doc_created_by_user_id")?,
        "updatedByAgentId": opt_text(row, "doc_updated_by_agent_id")?,
        "updatedByUserId": opt_text(row, "doc_updated_by_user_id")?,
        "lockedAt": opt_text(row, "doc_locked_at")?,
        "lockedByAgentId": opt_text(row, "doc_locked_by_agent_id")?,
        "lockedByUserId": opt_text(row, "doc_locked_by_user_id")?,
        "sourceTrust": source_trust,
        "createdAt": text(row, "doc_created_at")?,
        "updatedAt": text(row, "doc_updated_at")?,
    })
    .as_object()
    .cloned()
    .unwrap_or_default();
    if with_latest_body {
        let latest = text(row, "doc_latest_body")?;
        obj.insert("latestBody".to_owned(), Value::String(latest.clone()));
        if with_key_body {
            obj.insert("body".to_owned(), Value::String(latest));
        }
    }
    if with_key_body {
        obj.insert("key".to_owned(), Value::String(text(row, "link_key")?));
    }
    Ok(Value::Object(obj))
}

const CASE_DOCUMENT_SELECT: &str = "SELECT d.id AS doc_id, d.company_id AS doc_company_id, \
     d.title AS doc_title, d.format AS doc_format, d.latest_body AS doc_latest_body, \
     d.latest_revision_id AS doc_latest_revision_id, \
     d.latest_revision_number AS doc_latest_revision_number, \
     d.created_by_agent_id AS doc_created_by_agent_id, \
     d.created_by_user_id AS doc_created_by_user_id, \
     d.updated_by_agent_id AS doc_updated_by_agent_id, \
     d.updated_by_user_id AS doc_updated_by_user_id, \
     d.locked_at AS doc_locked_at, d.locked_by_agent_id AS doc_locked_by_agent_id, \
     d.locked_by_user_id AS doc_locked_by_user_id, d.source_trust AS doc_source_trust, \
     d.created_at AS doc_created_at, d.updated_at AS doc_updated_at, cd.key AS link_key \
     FROM case_documents cd JOIN documents d ON d.id = cd.document_id \
     WHERE cd.company_id = ? AND d.company_id = cd.company_id";

fn case_revision_from(row: &sqlx::any::AnyRow) -> StoreResult<Value> {
    Ok(serde_json::json!({
        "id": text(row, "id")?,
        "companyId": text(row, "company_id")?,
        "documentId": text(row, "document_id")?,
        "revisionNumber": int(row, "revision_number")?,
        "title": opt_text(row, "title")?,
        "format": text(row, "format")?,
        "body": text(row, "body")?,
        "changeSummary": opt_text(row, "change_summary")?,
        "createdByAgentId": opt_text(row, "created_by_agent_id")?,
        "createdByUserId": opt_text(row, "created_by_user_id")?,
        "createdByRunId": opt_text(row, "created_by_run_id")?,
        "createdAt": text(row, "created_at")?,
    }))
}

fn decision_execution_from(row: &sqlx::any::AnyRow) -> StoreResult<Value> {
    Ok(serde_json::json!({
        "id": text(row, "id")?,
        "decisionId": text(row, "decision_id")?,
        "effectIndex": int(row, "effect_index")?,
        "effectType": text(row, "effect_type")?,
        "targetIssueId": text(row, "target_issue_id")?,
        "status": text(row, "status")?,
        "result": opt_json(row, "result_json")?,
        "error": opt_text(row, "error")?,
        "activityLogId": opt_text(row, "activity_log_id")?,
        "executedAt": opt_text(row, "executed_at")?,
    }))
}

fn secret_binding_from(row: &sqlx::any::AnyRow) -> StoreResult<Value> {
    Ok(serde_json::json!({
        "id": text(row, "id")?,
        "companyId": text(row, "company_id")?,
        "secretId": text(row, "secret_id")?,
        "targetType": text(row, "target_type")?,
        "targetId": text(row, "target_id")?,
        "configPath": text(row, "config_path")?,
        "versionSelector": text(row, "version_selector")?,
        "required": int(row, "required")? != 0,
        "label": opt_text(row, "label")?,
        "projectionClass": text(row, "projection_class")?,
        "projectionAllowlistKey": opt_text(row, "projection_allowlist_key")?,
        "createdAt": text(row, "created_at")?,
        "updatedAt": text(row, "updated_at")?,
    }))
}

fn secret_proposal_row_from(row: &sqlx::any::AnyRow) -> StoreResult<SecretProposalRow> {
    Ok(SecretProposalRow {
        id: parse_uuid("id", &text(row, "id")?)?,
        company_id: parse_uuid("company_id", &text(row, "company_id")?)?,
        kind: text(row, "kind")?,
        status: text(row, "status")?,
        proposed_name: opt_text(row, "proposed_name")?,
        proposed_key: opt_text(row, "proposed_key")?,
        proposed_description: opt_text(row, "proposed_description")?,
        justification: text(row, "justification")?,
        value_ciphertext: opt_text(row, "value_ciphertext")?,
        value_fingerprint_sha256: opt_text(row, "value_fingerprint_sha256")?,
        value_length: opt_int(row, "value_length")?,
        secret_id: opt_uuid(row, "secret_id")?,
        secret_proposal_id: opt_uuid(row, "secret_proposal_id")?,
        target_type: opt_text(row, "target_type")?,
        target_id: opt_uuid(row, "target_id")?,
        config_path: opt_text(row, "config_path")?,
        projection_class: text(row, "projection_class")?,
        binding_target_policy_snapshot: opt_text(row, "binding_target_policy_snapshot")?,
        proposer_ancestor_ids_snapshot: opt_text(row, "proposer_ancestor_ids_snapshot")?,
        target_ancestor_ids_snapshot: opt_text(row, "target_ancestor_ids_snapshot")?,
        proposed_by_agent_id: parse_uuid(
            "proposed_by_agent_id",
            &text(row, "proposed_by_agent_id")?,
        )?,
        origin_issue_id: opt_uuid(row, "origin_issue_id")?,
        origin_run_id: parse_uuid("origin_run_id", &text(row, "origin_run_id")?)?,
        interaction_id: opt_uuid(row, "interaction_id")?,
        resolved_by_user_id: opt_text(row, "resolved_by_user_id")?,
        resolved_at: opt_time(row, "resolved_at")?,
        resolution_reason: opt_text(row, "resolution_reason")?,
        created_secret_id: opt_uuid(row, "created_secret_id")?,
        applied_binding_config_path: opt_text(row, "applied_binding_config_path")?,
        ciphertext_scrubbed_at: opt_time(row, "ciphertext_scrubbed_at")?,
        expires_at: parse_time("expires_at", &text(row, "expires_at")?)?,
        created_at: parse_time("created_at", &text(row, "created_at")?)?,
        updated_at: parse_time("updated_at", &text(row, "updated_at")?)?,
    })
}

/// DB projection for one secret-proposal row (Phase 17 Y2
/// pin 3). Signature: `secret_proposal_from(row:
/// &SecretProposalRow) -> StoreResult<Value>` — camelCase
/// keys for every column EXCEPT `valueCiphertext` and the
/// three snapshot columns (`bindingTargetPolicySnapshot`,
/// `proposerAncestorIdsSnapshot`,
/// `targetAncestorIdsSnapshot`), which never appear; the
/// fingerprint and value length DO appear (the agent route
/// strips those keys server-side). Timestamps render via
/// `fmt_time`; absent optionals render as JSON null.
pub fn secret_proposal_from(row: &SecretProposalRow) -> StoreResult<Value> {
    let stamp = |value: &OffsetDateTime| fmt_time(*value);
    let opt_stamp = |value: &Option<OffsetDateTime>| value.as_ref().map(|value| fmt_time(*value));
    Ok(serde_json::json!({
        "id": row.id.to_string(),
        "companyId": row.company_id.to_string(),
        "kind": row.kind,
        "status": row.status,
        "proposedName": row.proposed_name,
        "proposedKey": row.proposed_key,
        "proposedDescription": row.proposed_description,
        "justification": row.justification,
        "valueFingerprintSha256": row.value_fingerprint_sha256,
        "valueLength": row.value_length,
        "secretId": row.secret_id.map(|id| id.to_string()),
        "secretProposalId": row.secret_proposal_id.map(|id| id.to_string()),
        "targetType": row.target_type,
        "targetId": row.target_id.map(|id| id.to_string()),
        "configPath": row.config_path,
        "projectionClass": row.projection_class,
        "proposedByAgentId": row.proposed_by_agent_id.to_string(),
        "originIssueId": row.origin_issue_id.map(|id| id.to_string()),
        "originRunId": row.origin_run_id.to_string(),
        "interactionId": row.interaction_id.map(|id| id.to_string()),
        "resolvedByUserId": row.resolved_by_user_id,
        "resolvedAt": opt_stamp(&row.resolved_at),
        "resolutionReason": row.resolution_reason,
        "createdSecretId": row.created_secret_id.map(|id| id.to_string()),
        "appliedBindingConfigPath": row.applied_binding_config_path,
        "ciphertextScrubbedAt": opt_stamp(&row.ciphertext_scrubbed_at),
        "expiresAt": stamp(&row.expires_at),
        "createdAt": stamp(&row.created_at),
        "updatedAt": stamp(&row.updated_at),
    }))
}

/// Parse a JSON-array TEXT ancestor snapshot (`None` reads as
/// the empty list, mirroring upstream `?? []`); each entry
/// must be a UUID string. Internal to the binding-approval
/// snapshot check (Phase 17 Y2 pin 4).
fn secret_proposal_snapshot_ids(snapshot: &Option<String>, column: &str) -> StoreResult<Vec<Uuid>> {
    let Some(raw) = snapshot else {
        return Ok(vec![]);
    };
    let values: Vec<String> = serde_json::from_str(raw)
        .map_err(|e| StoreError::InvalidJson(column.to_owned(), e.to_string()))?;
    values
        .iter()
        .map(|value| parse_uuid(column, value))
        .collect()
}

/// `self_and_reports` membership (upstream
/// `bindingTargetAllowed`): the proposer is the target itself
/// or appears in the target's ancestor chain.
fn secret_proposal_target_allowed(
    proposer_agent_id: Uuid,
    target_agent_id: Uuid,
    target_ancestor_ids: &[Uuid],
) -> bool {
    proposer_agent_id == target_agent_id || target_ancestor_ids.contains(&proposer_agent_id)
}

/// Blank adapter-config slot (upstream `isBlankConfigValue`):
/// a missing key (`None`), an empty string, or
/// `{type: "plain", value: ""}`. An explicit JSON null is NOT
/// blank (upstream reads it as a present non-blank value).
fn secret_proposal_config_is_blank(existing: Option<&Value>) -> bool {
    match existing {
        None => true,
        Some(Value::String(value)) => value.is_empty(),
        Some(Value::Object(record)) => {
            record.get("type") == Some(&Value::String("plain".to_owned()))
                && record.get("value") == Some(&Value::String(String::new()))
        }
        Some(_) => false,
    }
}

/// CamelCase projection for one `secret_access_events` row
/// (Phase 16 X2 pin 1; upstream type
/// `packages/shared/src/types/secrets.ts` secret-access-event
/// shape). Signature: `secret_access_event_from(row)
/// -> StoreResult<Value>` with exactly the keys `id,
/// companyId, secretId, userSecretDefinitionId, secretScope,
/// version, provider, responsibleUserId,
/// credentialOwnerUserId, credentialSubjectType,
/// credentialSubjectId, actorType, actorId, consumerType,
/// consumerId, configPath, issueId, heartbeatRunId, pluginId,
/// outcome, errorCode, createdAt`.
fn secret_access_event_from(row: &sqlx::any::AnyRow) -> StoreResult<Value> {
    Ok(serde_json::json!({
        "id": text(row, "id")?,
        "companyId": text(row, "company_id")?,
        "secretId": opt_text(row, "secret_id")?,
        "userSecretDefinitionId": opt_text(row, "user_secret_definition_id")?,
        "secretScope": text(row, "secret_scope")?,
        "version": opt_int(row, "version")?,
        "provider": text(row, "provider")?,
        "responsibleUserId": opt_text(row, "responsible_user_id")?,
        "credentialOwnerUserId": opt_text(row, "credential_owner_user_id")?,
        "credentialSubjectType": opt_text(row, "credential_subject_type")?,
        "credentialSubjectId": opt_text(row, "credential_subject_id")?,
        "actorType": text(row, "actor_type")?,
        "actorId": opt_text(row, "actor_id")?,
        "consumerType": text(row, "consumer_type")?,
        "consumerId": text(row, "consumer_id")?,
        "configPath": opt_text(row, "config_path")?,
        "issueId": opt_text(row, "issue_id")?,
        "heartbeatRunId": opt_text(row, "heartbeat_run_id")?,
        "pluginId": opt_text(row, "plugin_id")?,
        "outcome": text(row, "outcome")?,
        "errorCode": opt_text(row, "error_code")?,
        "createdAt": text(row, "created_at")?,
    }))
}

fn routine_run_delivery_from(row: &sqlx::any::AnyRow) -> StoreResult<Value> {
    Ok(serde_json::json!({
        "id": text(row, "id")?,
        "companyId": text(row, "company_id")?,
        "routineId": text(row, "routine_id")?,
        "triggerId": opt_text(row, "trigger_id")?,
        "source": text(row, "source")?,
        "status": text(row, "status")?,
        "triggeredAt": text(row, "triggered_at")?,
        "linkedIssueId": opt_text(row, "linked_issue_id")?,
        "failureReason": opt_text(row, "failure_reason")?,
        "idempotencyKey": opt_text(row, "idempotency_key")?,
        "createdAt": text(row, "created_at")?,
        "updatedAt": text(row, "updated_at")?,
    }))
}

fn skill_comment_from(row: &sqlx::any::AnyRow) -> StoreResult<Value> {
    Ok(serde_json::json!({
        "id": text(row, "id")?,
        "companyId": text(row, "company_id")?,
        "companySkillId": text(row, "company_skill_id")?,
        "parentCommentId": opt_text(row, "parent_comment_id")?,
        "authorAgentId": opt_text(row, "author_agent_id")?,
        "authorUserId": opt_text(row, "author_user_id")?,
        "body": text(row, "body")?,
        "deletedAt": opt_text(row, "deleted_at")?,
        "createdAt": text(row, "created_at")?,
        "updatedAt": text(row, "updated_at")?,
    }))
}

fn skill_version_from(row: &sqlx::any::AnyRow) -> StoreResult<Value> {
    Ok(serde_json::json!({
        "id": text(row, "id")?,
        "companyId": text(row, "company_id")?,
        "companySkillId": text(row, "company_skill_id")?,
        "revisionNumber": int(row, "revision_number")?,
        "label": opt_text(row, "label")?,
        "releaseId": opt_text(row, "release_id")?,
        "releaseName": opt_text(row, "release_name")?,
        "releasedAt": opt_text(row, "released_at")?,
        "fileInventory": json_text(row, "file_inventory_json")?,
        "authorAgentId": opt_text(row, "author_agent_id")?,
        "authorUserId": opt_text(row, "author_user_id")?,
        "createdAt": text(row, "created_at")?,
    }))
}

// __P10_OPS__

impl Store {
    // -- finance Tier B2 (Phase 10 S6, migration 0021) ----------------

    async fn finance_belongs_to_company(
        &self,
        table: &str,
        label: &str,
        id: Option<Uuid>,
        company_id: Uuid,
    ) -> StoreResult<()> {
        let Some(id) = id else { return Ok(()) };
        let row = match table {
            "agents" => {
                sqlx::query("SELECT company_id FROM agents WHERE id = ?")
                    .bind(id.to_string())
                    .fetch_optional(&self.pool)
                    .await?
            }
            "issues" => {
                sqlx::query("SELECT company_id FROM issues WHERE id = ?")
                    .bind(id.to_string())
                    .fetch_optional(&self.pool)
                    .await?
            }
            "projects" => {
                sqlx::query("SELECT company_id FROM projects WHERE id = ?")
                    .bind(id.to_string())
                    .fetch_optional(&self.pool)
                    .await?
            }
            "goals" => {
                sqlx::query("SELECT company_id FROM goals WHERE id = ?")
                    .bind(id.to_string())
                    .fetch_optional(&self.pool)
                    .await?
            }
            "heartbeat_runs" => {
                sqlx::query("SELECT company_id FROM heartbeat_runs WHERE id = ?")
                    .bind(id.to_string())
                    .fetch_optional(&self.pool)
                    .await?
            }
            "cost_events" => {
                sqlx::query("SELECT company_id FROM cost_events WHERE id = ?")
                    .bind(id.to_string())
                    .fetch_optional(&self.pool)
                    .await?
            }
            other => {
                return Err(p10_invalid("table", other.to_owned()));
            }
        };
        // Contract S6.2 pin: missing or cross-company -> NotFound.
        let Some(row) = row else {
            return Err(StoreError::NotFound(format!("{label} not found")));
        };
        if parse_uuid("company_id", &text(&row, "company_id")?)? != company_id {
            return Err(StoreError::NotFound(format!("{label} not found")));
        }
        Ok(())
    }

    async fn finance_event_by_key(
        &self,
        company_id: Uuid,
        key: &str,
    ) -> StoreResult<Option<Value>> {
        let row = sqlx::query(
            "SELECT id,company_id,agent_id,issue_id,project_id,goal_id,heartbeat_run_id,cost_event_id,idempotency_key,receipt_hash,billing_code,description,event_kind,direction,biller,provider,execution_adapter_type,pricing_tier,region,model,quantity,unit,amount_sub_cents,currency,estimated,external_invoice_id,metadata_json,occurred_at,created_at FROM finance_events WHERE company_id = ? AND idempotency_key = ?",
        )
        .bind(company_id.to_string())
        .bind(key)
        .fetch_optional(&self.pool)
        .await?;
        match row {
            Some(row) => Ok(Some(finance_event_from(&row)?)),
            None => Ok(None),
        }
    }

    pub async fn record_finance_event(
        &self,
        company_id: Uuid,
        input: &Value,
    ) -> StoreResult<Value> {
        if !input.is_object() {
            return Err(p10_invalid("finance event", "must be a JSON object"));
        }
        let idempotency_key = p10_str(input, "idempotencyKey")?.map(str::trim);
        if let Some(key) = idempotency_key
            && (key.is_empty() || key.len() > 200)
        {
            return Err(p10_invalid("idempotencyKey", "must be 1..=200 characters"));
        }
        let agent_id = p10_uuid(input, "agentId")?;
        let issue_id = p10_uuid(input, "issueId")?;
        let project_id = p10_uuid(input, "projectId")?;
        let goal_id = p10_uuid(input, "goalId")?;
        let heartbeat_run_id = p10_uuid(input, "heartbeatRunId")?;
        let cost_event_id = p10_uuid(input, "costEventId")?;
        let billing_code = p10_str(input, "billingCode")?.map(str::to_owned);
        let description = p10_str(input, "description")?.map(str::to_owned);
        if let Some(d) = &description
            && d.len() > 500
        {
            return Err(p10_invalid("description", "must be <= 500 characters"));
        }
        let event_kind = p10_req_str(input, "eventKind")?;
        if !FINANCE_EVENT_KINDS.contains(&event_kind.as_str()) {
            return Err(p10_invalid("eventKind", "unsupported finance event kind"));
        }
        let direction = p10_str(input, "direction")?.unwrap_or("debit").to_owned();
        if direction != "debit" && direction != "credit" {
            return Err(p10_invalid("direction", "must be debit or credit"));
        }
        let biller = p10_req_str(input, "biller")?;
        if biller.trim().is_empty() {
            return Err(p10_invalid("biller", "must not be empty"));
        }
        let provider = p10_str(input, "provider")?.map(str::to_owned);
        let execution_adapter_type = p10_str(input, "executionAdapterType")?.map(str::to_owned);
        if let Some(adapter) = &execution_adapter_type
            && !BUILT_IN_ADAPTER_TYPES.contains(&adapter.as_str())
        {
            return Err(p10_invalid(
                "executionAdapterType",
                "unsupported execution adapter type",
            ));
        }
        let pricing_tier = p10_str(input, "pricingTier")?.map(str::to_owned);
        let region = p10_str(input, "region")?.map(str::to_owned);
        let model = p10_str(input, "model")?.map(str::to_owned);
        let quantity = p10_i64(input, "quantity")?;
        if let Some(q) = quantity
            && q < 0
        {
            return Err(p10_invalid("quantity", "must be nonnegative"));
        }
        let unit = p10_str(input, "unit")?.map(str::to_owned);
        if let Some(u) = &unit
            && !FINANCE_UNITS.contains(&u.as_str())
        {
            return Err(p10_invalid("unit", "unsupported finance unit"));
        }
        let amount_value = input
            .get("amountCents")
            .ok_or_else(|| p10_invalid("amountCents", "is required"))?;
        let amount_sub_cents = p10_parse_sub_cents(amount_value)?;
        let currency_raw = p10_str(input, "currency")?.unwrap_or("USD");
        if currency_raw.len() != 3 || !currency_raw.bytes().all(|b| b.is_ascii_alphabetic()) {
            return Err(p10_invalid("currency", "must be a 3-letter code"));
        }
        let currency = currency_raw.to_uppercase();
        let estimated = p10_bool(input, "estimated", false)?;
        let external_invoice_id = p10_str(input, "externalInvoiceId")?.map(str::to_owned);
        let metadata_json = match input.get("metadataJson") {
            None | Some(Value::Null) => None,
            Some(Value::Object(_)) => Some(input["metadataJson"].clone()),
            Some(_) => {
                return Err(p10_invalid("metadataJson", "must be an object"));
            }
        };
        if let Some(meta) = &metadata_json
            && meta.get("source").and_then(Value::as_str) == Some("provider_cost_report")
        {
            return Err(p10_invalid(
                "metadataJson.source",
                "provider_cost_report source is server-forced",
            ));
        }
        let occurred_raw = p10_req_str(input, "occurredAt")?;
        let occurred_at = fmt_time(parse_time("occurredAt", &occurred_raw)?);
        let receipt_values = serde_json::json!({
            "agentId": agent_id.map(|u| u.to_string()),
            "amountCents": cost_exact_cents(amount_sub_cents),
            "billingCode": billing_code,
            "biller": biller,
            "costEventId": cost_event_id.map(|u| u.to_string()),
            "currency": currency,
            "description": description,
            "direction": direction,
            "estimated": estimated,
            "eventKind": event_kind,
            "executionAdapterType": execution_adapter_type,
            "externalInvoiceId": external_invoice_id,
            "goalId": goal_id.map(|u| u.to_string()),
            "heartbeatRunId": heartbeat_run_id.map(|u| u.to_string()),
            "idempotencyKey": idempotency_key,
            "issueId": issue_id.map(|u| u.to_string()),
            "metadataJson": metadata_json,
            "model": model,
            "occurredAt": occurred_at,
            "pricingTier": pricing_tier,
            "projectId": project_id.map(|u| u.to_string()),
            "provider": provider,
            "quantity": quantity,
            "region": region,
            "unit": unit,
        });
        let receipt_hash = p10_sha256_hex(&p10_canonical(&receipt_values));
        if let Some(key) = idempotency_key
            && let Some(existing) = self.finance_event_by_key(company_id, key).await?
        {
            if existing.get("receiptHash").and_then(Value::as_str) != Some(receipt_hash.as_str()) {
                return Err(StoreError::Conflict(
                    "Idempotency key already used for a different finance receipt".to_owned(),
                ));
            }
            return Ok(existing);
        }
        self.finance_belongs_to_company("agents", "Agent", agent_id, company_id)
            .await?;
        self.finance_belongs_to_company("issues", "Issue", issue_id, company_id)
            .await?;
        self.finance_belongs_to_company("projects", "Project", project_id, company_id)
            .await?;
        self.finance_belongs_to_company("goals", "Goal", goal_id, company_id)
            .await?;
        self.finance_belongs_to_company(
            "heartbeat_runs",
            "Heartbeat run",
            heartbeat_run_id,
            company_id,
        )
        .await?;
        self.finance_belongs_to_company("cost_events", "Cost event", cost_event_id, company_id)
            .await?;
        let id = new_id();
        let stamp = fmt_time(now());
        let uuid_text = |v: Option<Uuid>| v.map(|u| u.to_string());
        let metadata_text = receipt_values["metadataJson"]
            .as_object()
            .map(|_| p10_encode(&receipt_values["metadataJson"]))
            .transpose()?;
        let insert = sqlx::query(
            "INSERT INTO finance_events (id, company_id, agent_id, issue_id, project_id, goal_id, \
             heartbeat_run_id, cost_event_id, idempotency_key, receipt_hash, billing_code, \
             description, event_kind, direction, biller, provider, execution_adapter_type, \
             pricing_tier, region, model, quantity, unit, amount_sub_cents, currency, estimated, \
             external_invoice_id, metadata_json, occurred_at, created_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(id.to_string())
        .bind(company_id.to_string())
        .bind(uuid_text(agent_id))
        .bind(uuid_text(issue_id))
        .bind(uuid_text(project_id))
        .bind(uuid_text(goal_id))
        .bind(uuid_text(heartbeat_run_id))
        .bind(uuid_text(cost_event_id))
        .bind(idempotency_key)
        .bind(&receipt_hash)
        .bind(receipt_values["billingCode"].as_str())
        .bind(receipt_values["description"].as_str())
        .bind(receipt_values["eventKind"].as_str())
        .bind(receipt_values["direction"].as_str())
        .bind(receipt_values["biller"].as_str())
        .bind(receipt_values["provider"].as_str())
        .bind(receipt_values["executionAdapterType"].as_str())
        .bind(receipt_values["pricingTier"].as_str())
        .bind(receipt_values["region"].as_str())
        .bind(receipt_values["model"].as_str())
        .bind(quantity)
        .bind(receipt_values["unit"].as_str())
        .bind(amount_sub_cents)
        .bind(receipt_values["currency"].as_str())
        .bind(estimated as i64)
        .bind(receipt_values["externalInvoiceId"].as_str())
        .bind(metadata_text)
        .bind(receipt_values["occurredAt"].as_str())
        .bind(&stamp)
        .execute(&self.pool)
        .await;
        if let Err(e) = insert {
            let unique = matches!(&e, sqlx::Error::Database(d) if d.is_unique_violation());
            if unique
                && let Some(key) = idempotency_key
                && let Some(existing) = self.finance_event_by_key(company_id, key).await?
            {
                if existing.get("receiptHash").and_then(Value::as_str)
                    != Some(receipt_hash.as_str())
                {
                    return Err(StoreError::Conflict(
                        "Idempotency key already used for a different finance receipt".to_owned(),
                    ));
                }
                return Ok(existing);
            }
            return Err(StoreError::Database(e));
        }
        self.log_activity(
            company_id,
            "system",
            "finance_accounting",
            "finance_event.reported",
            "finance_event",
            &id.to_string(),
            agent_id,
            heartbeat_run_id,
            &serde_json::json!({
                "amountCentsExact": cost_exact_cents(amount_sub_cents),
                "currency": receipt_values["currency"].clone(),
                "biller": receipt_values["biller"].clone(),
                "eventKind": receipt_values["eventKind"].clone(),
                "direction": receipt_values["direction"].clone(),
            }),
        )
        .await?;
        let row = sqlx::query("SELECT id,company_id,agent_id,issue_id,project_id,goal_id,heartbeat_run_id,cost_event_id,idempotency_key,receipt_hash,billing_code,description,event_kind,direction,biller,provider,execution_adapter_type,pricing_tier,region,model,quantity,unit,amount_sub_cents,currency,estimated,external_invoice_id,metadata_json,occurred_at,created_at FROM finance_events WHERE id = ?")
            .bind(id.to_string())
            .fetch_one(&self.pool)
            .await?;
        finance_event_from(&row)
    }

    fn finance_money_row(
        currency: String,
        debit: i64,
        credit: i64,
        estimated_debit: i64,
        event_count: i64,
        provider_reported: i64,
    ) -> Value {
        let net = debit - credit;
        serde_json::json!({
            "currency": currency,
            "debitCents": cost_spend_cents(debit),
            "debitCentsExact": cost_exact_cents(debit),
            "creditCents": cost_spend_cents(credit),
            "creditCentsExact": cost_exact_cents(credit),
            "estimatedDebitCents": cost_spend_cents(estimated_debit),
            "estimatedDebitCentsExact": cost_exact_cents(estimated_debit),
            "providerReportedCentsExact": cost_exact_cents(provider_reported),
            "providerReportedCents": cost_spend_cents(provider_reported),
            "eventCount": event_count,
            "netCents": cost_spend_cents(net),
            "netCentsExact": cost_exact_cents(net),
        })
    }

    pub async fn finance_summary(
        &self,
        company_id: Uuid,
        from_rfc3339: &str,
        to_rfc3339: &str,
    ) -> StoreResult<Value> {
        let (from, to) = cost_range_bounds(Some(from_rfc3339), Some(to_rfc3339))?;
        let rows = sqlx::query(
            "SELECT currency AS currency, \
             COALESCE(SUM(CASE WHEN direction = 'debit' AND json_extract(metadata_json, '$.source') IS NOT 'provider_cost_report' THEN amount_sub_cents ELSE 0 END), 0) AS debit, \
             COALESCE(SUM(CASE WHEN direction = 'credit' AND json_extract(metadata_json, '$.source') IS NOT 'provider_cost_report' THEN amount_sub_cents ELSE 0 END), 0) AS credit, \
             COALESCE(SUM(CASE WHEN direction = 'debit' AND estimated = 1 AND json_extract(metadata_json, '$.source') IS NOT 'provider_cost_report' THEN amount_sub_cents ELSE 0 END), 0) AS estimated_debit, \
             COALESCE(SUM(CASE WHEN json_extract(metadata_json, '$.source') = 'provider_cost_report' THEN CASE WHEN direction = 'credit' THEN -amount_sub_cents ELSE amount_sub_cents END ELSE 0 END), 0) AS provider_reported, \
             COUNT(*) AS event_count \
             FROM finance_events WHERE company_id = ? AND occurred_at >= ? AND occurred_at <= ? \
             GROUP BY currency ORDER BY currency ASC",
        )
        .bind(company_id.to_string())
        .bind(from)
        .bind(to)
        .fetch_all(&self.pool)
        .await?;
        let mut currencies = Vec::with_capacity(rows.len());
        let mut usd: Option<Value> = None;
        for row in &rows {
            let value = Self::finance_money_row(
                text(row, "currency")?,
                int(row, "debit")?,
                int(row, "credit")?,
                int(row, "estimated_debit")?,
                int(row, "event_count")?,
                int(row, "provider_reported")?,
            );
            if value.get("currency").and_then(Value::as_str) == Some("USD") {
                usd = Some(value.clone());
            }
            currencies.push(value);
        }
        let zero = Self::finance_money_row("USD".to_owned(), 0, 0, 0, 0, 0);
        let top = usd.unwrap_or(zero);
        Ok(serde_json::json!({
            "companyId": company_id.to_string(),
            "currency": "USD",
            "providerReportedCentsExact": top["providerReportedCentsExact"],
            "providerReportedCents": top["providerReportedCents"],
            "currencies": currencies,
            "debitCents": top["debitCents"],
            "creditCents": top["creditCents"],
            "netCents": top["netCents"],
            "netCentsExact": top["netCentsExact"],
            "debitCentsExact": top["debitCentsExact"],
            "creditCentsExact": top["creditCentsExact"],
            "estimatedDebitCentsExact": top["estimatedDebitCentsExact"],
            "estimatedDebitCents": top["estimatedDebitCents"],
            "eventCount": top["eventCount"],
        }))
    }

    pub async fn finance_by_biller(
        &self,
        company_id: Uuid,
        from_rfc3339: &str,
        to_rfc3339: &str,
    ) -> StoreResult<Value> {
        let (from, to) = cost_range_bounds(Some(from_rfc3339), Some(to_rfc3339))?;
        let rows = sqlx::query(
            "SELECT biller AS biller, currency AS currency, \
             COALESCE(SUM(CASE WHEN direction = 'debit' THEN amount_sub_cents ELSE 0 END), 0) AS debit, \
             COALESCE(SUM(CASE WHEN direction = 'credit' THEN amount_sub_cents ELSE 0 END), 0) AS credit, \
             COALESCE(SUM(CASE WHEN direction = 'debit' AND estimated = 1 THEN amount_sub_cents ELSE 0 END), 0) AS estimated_debit, \
             COUNT(*) AS event_count, COUNT(DISTINCT event_kind) AS kind_count \
             FROM finance_events \
             WHERE company_id = ? AND occurred_at >= ? AND occurred_at <= ? \
             AND json_extract(metadata_json, '$.source') IS NOT 'provider_cost_report' \
             GROUP BY biller, currency ORDER BY (debit - credit) DESC, biller ASC, currency ASC",
        )
        .bind(company_id.to_string())
        .bind(from)
        .bind(to)
        .fetch_all(&self.pool)
        .await?;
        let mut out = Vec::with_capacity(rows.len());
        for row in &rows {
            let debit = int(row, "debit")?;
            let credit = int(row, "credit")?;
            let estimated_debit = int(row, "estimated_debit")?;
            let net = debit - credit;
            out.push(serde_json::json!({
                "biller": text(row, "biller")?,
                "currency": text(row, "currency")?,
                "debitCents": cost_spend_cents(debit),
                "debitCentsExact": cost_exact_cents(debit),
                "creditCents": cost_spend_cents(credit),
                "creditCentsExact": cost_exact_cents(credit),
                "estimatedDebitCents": cost_spend_cents(estimated_debit),
                "estimatedDebitCentsExact": cost_exact_cents(estimated_debit),
                "eventCount": int(row, "event_count")?,
                "kindCount": int(row, "kind_count")?,
                "netCents": cost_spend_cents(net),
                "netCentsExact": cost_exact_cents(net),
            }));
        }
        Ok(Value::Array(out))
    }

    pub async fn finance_by_kind(
        &self,
        company_id: Uuid,
        from_rfc3339: &str,
        to_rfc3339: &str,
    ) -> StoreResult<Value> {
        let (from, to) = cost_range_bounds(Some(from_rfc3339), Some(to_rfc3339))?;
        let rows = sqlx::query(
            "SELECT event_kind AS event_kind, currency AS currency, \
             COALESCE(SUM(CASE WHEN direction = 'debit' THEN amount_sub_cents ELSE 0 END), 0) AS debit, \
             COALESCE(SUM(CASE WHEN direction = 'credit' THEN amount_sub_cents ELSE 0 END), 0) AS credit, \
             COALESCE(SUM(CASE WHEN direction = 'debit' AND estimated = 1 THEN amount_sub_cents ELSE 0 END), 0) AS estimated_debit, \
             COUNT(*) AS event_count, COUNT(DISTINCT biller) AS biller_count \
             FROM finance_events \
             WHERE company_id = ? AND occurred_at >= ? AND occurred_at <= ? \
             AND json_extract(metadata_json, '$.source') IS NOT 'provider_cost_report' \
             GROUP BY event_kind, currency ORDER BY (debit - credit) DESC, event_kind ASC, currency ASC",
        )
        .bind(company_id.to_string())
        .bind(from)
        .bind(to)
        .fetch_all(&self.pool)
        .await?;
        let mut out = Vec::with_capacity(rows.len());
        for row in &rows {
            let debit = int(row, "debit")?;
            let credit = int(row, "credit")?;
            let estimated_debit = int(row, "estimated_debit")?;
            let net = debit - credit;
            out.push(serde_json::json!({
                "eventKind": text(row, "event_kind")?,
                "currency": text(row, "currency")?,
                "debitCents": cost_spend_cents(debit),
                "debitCentsExact": cost_exact_cents(debit),
                "creditCents": cost_spend_cents(credit),
                "creditCentsExact": cost_exact_cents(credit),
                "estimatedDebitCents": cost_spend_cents(estimated_debit),
                "estimatedDebitCentsExact": cost_exact_cents(estimated_debit),
                "eventCount": int(row, "event_count")?,
                "billerCount": int(row, "biller_count")?,
                "netCents": cost_spend_cents(net),
                "netCentsExact": cost_exact_cents(net),
            }));
        }
        Ok(Value::Array(out))
    }

    pub async fn list_finance_events(
        &self,
        company_id: Uuid,
        from_rfc3339: &str,
        to_rfc3339: &str,
        limit: i64,
    ) -> StoreResult<Value> {
        let (from, to) = cost_range_bounds(Some(from_rfc3339), Some(to_rfc3339))?;
        let limit = if limit <= 0 { 100 } else { limit };
        let rows = sqlx::query(
            "SELECT id,company_id,agent_id,issue_id,project_id,goal_id,heartbeat_run_id,cost_event_id,idempotency_key,receipt_hash,billing_code,description,event_kind,direction,biller,provider,execution_adapter_type,pricing_tier,region,model,quantity,unit,amount_sub_cents,currency,estimated,external_invoice_id,metadata_json,occurred_at,created_at FROM finance_events WHERE company_id = ? AND occurred_at >= ? AND occurred_at <= ? \
             ORDER BY occurred_at DESC, created_at DESC, id DESC LIMIT ?",
        )
        .bind(company_id.to_string())
        .bind(from)
        .bind(to)
        .bind(limit)
        .fetch_all(&self.pool)
        .await?;
        let mut out = Vec::with_capacity(rows.len());
        for row in &rows {
            out.push(finance_event_from(row)?);
        }
        Ok(Value::Array(out))
    }
    // -- sourceTrust substrate (Phase 10 S10, migration 0022) -------
    //
    // Store half only: policy columns + snapshot overwrite.
    // Writers/redaction live in the S10 server lane; the whole
    // slice is conditional on owner decision D2.

    pub async fn get_project_execution_policy(
        &self,
        project_id: Uuid,
    ) -> StoreResult<Option<Value>> {
        let row = sqlx::query("SELECT execution_workspace_policy FROM projects WHERE id = ?")
            .bind(project_id.to_string())
            .fetch_optional(&self.pool)
            .await?;
        match row {
            Some(row) => opt_json(&row, "execution_workspace_policy"),
            None => Ok(None),
        }
    }

    pub async fn get_issue_execution_policy(&self, issue_id: Uuid) -> StoreResult<Option<Value>> {
        let row = sqlx::query("SELECT execution_policy FROM issues WHERE id = ?")
            .bind(issue_id.to_string())
            .fetch_optional(&self.pool)
            .await?;
        match row {
            Some(row) => opt_json(&row, "execution_policy"),
            None => Ok(None),
        }
    }

    pub async fn set_project_execution_policy(
        &self,
        company_id: Uuid,
        project_id: Uuid,
        policy: &Value,
    ) -> StoreResult<Value> {
        // Phase 11 S1.6: explicit null clears the policy.
        if policy.is_null() {
            let result = sqlx::query(
                "UPDATE projects SET execution_workspace_policy = NULL, updated_at = ? \
                 WHERE id = ? AND company_id = ?",
            )
            .bind(fmt_time(now()))
            .bind(project_id.to_string())
            .bind(company_id.to_string())
            .execute(&self.pool)
            .await?;
            if result.rows_affected() == 0 {
                return Err(StoreError::NotFound(format!("project {project_id}")));
            }
            return Ok(Value::Null);
        }
        if !policy.is_object() {
            return Err(p10_invalid("executionPolicy", "must be a JSON object"));
        }
        let encoded = p10_encode(policy)?;
        let result = sqlx::query(
            "UPDATE projects SET execution_workspace_policy = ?, updated_at = ? \
             WHERE id = ? AND company_id = ?",
        )
        .bind(&encoded)
        .bind(fmt_time(now()))
        .bind(project_id.to_string())
        .bind(company_id.to_string())
        .execute(&self.pool)
        .await?;
        if result.rows_affected() == 0 {
            return Err(StoreError::NotFound(format!("project {project_id}")));
        }
        Ok(policy.clone())
    }

    pub async fn set_issue_execution_policy(
        &self,
        company_id: Uuid,
        issue_id: Uuid,
        policy: &Value,
    ) -> StoreResult<Value> {
        // Phase 11 S1.6: explicit null clears the policy.
        if policy.is_null() {
            let result = sqlx::query(
                "UPDATE issues SET execution_policy = NULL, updated_at = ? \
                 WHERE id = ? AND company_id = ?",
            )
            .bind(fmt_time(now()))
            .bind(issue_id.to_string())
            .bind(company_id.to_string())
            .execute(&self.pool)
            .await?;
            if result.rows_affected() == 0 {
                return Err(StoreError::NotFound(format!("issue {issue_id}")));
            }
            return Ok(Value::Null);
        }
        if !policy.is_object() {
            return Err(p10_invalid("executionPolicy", "must be a JSON object"));
        }
        let encoded = p10_encode(policy)?;
        let result = sqlx::query(
            "UPDATE issues SET execution_policy = ?, updated_at = ? \
             WHERE id = ? AND company_id = ?",
        )
        .bind(&encoded)
        .bind(fmt_time(now()))
        .bind(issue_id.to_string())
        .bind(company_id.to_string())
        .execute(&self.pool)
        .await?;
        if result.rows_affected() == 0 {
            return Err(StoreError::NotFound(format!("issue {issue_id}")));
        }
        Ok(policy.clone())
    }

    pub async fn stamp_run_execution_policy(
        &self,
        company_id: Uuid,
        agent_id: Uuid,
        run_id: Uuid,
        policy: &Value,
    ) -> StoreResult<()> {
        if !policy.is_object() {
            return Err(p10_invalid("executionPolicy", "must be a JSON object"));
        }
        // Phase 11 S1.6: single tx, scoped to the running run of
        // this company+agent. Missing run -> NotFound; any scope
        // or status mismatch -> Conflict (inactive execution).
        let mut tx = self.pool.begin().await?;
        let row = sqlx::query(
            "SELECT company_id, agent_id, status, context_snapshot \
             FROM heartbeat_runs WHERE id = ?",
        )
        .bind(run_id.to_string())
        .fetch_optional(&mut *tx)
        .await?
        .ok_or_else(|| StoreError::NotFound(format!("heartbeat run {run_id}")))?;
        let inactive =
            || StoreError::Conflict("Cannot retain policy for an inactive execution".to_owned());
        if text(&row, "company_id")? != company_id.to_string()
            || text(&row, "agent_id")? != agent_id.to_string()
            || text(&row, "status")? != "running"
        {
            return Err(inactive());
        }
        let mut snapshot = match opt_text(&row, "context_snapshot")? {
            Some(raw) => {
                serde_json::from_str::<Value>(&raw).unwrap_or_else(|_| serde_json::json!({}))
            }
            None => serde_json::json!({}),
        };
        if !snapshot.is_object() {
            snapshot = serde_json::json!({});
        }
        snapshot["executionPolicy"] = policy.clone();
        let encoded = p10_encode(&snapshot)?;
        let result = sqlx::query(
            "UPDATE heartbeat_runs SET context_snapshot = ?, updated_at = ? \
             WHERE id = ? AND company_id = ? AND agent_id = ? AND status = 'running'",
        )
        .bind(&encoded)
        .bind(fmt_time(now()))
        .bind(run_id.to_string())
        .bind(company_id.to_string())
        .bind(agent_id.to_string())
        .execute(&mut *tx)
        .await?;
        if result.rows_affected() != 1 {
            return Err(inactive());
        }
        tx.commit().await?;
        Ok(())
    }

    pub async fn get_run_context_snapshot(&self, run_id: Uuid) -> StoreResult<Option<Value>> {
        let row = sqlx::query("SELECT context_snapshot FROM heartbeat_runs WHERE id = ?")
            .bind(run_id.to_string())
            .fetch_optional(&self.pool)
            .await?;
        match row {
            Some(row) => opt_json(&row, "context_snapshot"),
            None => Ok(None),
        }
    }

    // -- responsibilities core (Phase 10 S1, migration 0023)----------

    pub async fn list_responsibility_areas(
        &self,
        company_id: Uuid,
        owner_user_id: &str,
        include_archived: bool,
    ) -> StoreResult<Vec<Value>> {
        let rows = sqlx::query(
            "SELECT id,company_id,owner_user_id,title,description,status,source,proposed_by_agent_id,sort_order,created_at,updated_at FROM responsibility_areas WHERE company_id = ? AND owner_user_id = ? \
             AND (? = 1 OR status <> 'archived') \
             ORDER BY sort_order ASC, lower(title) ASC, created_at ASC, id ASC",
        )
        .bind(company_id.to_string())
        .bind(owner_user_id)
        .bind(include_archived as i64)
        .fetch_all(&self.pool)
        .await?;
        rows.iter().map(responsibility_area_from).collect()
    }

    pub async fn get_responsibility_area_in_company(
        &self,
        company_id: Uuid,
        owner_user_id: &str,
        area_id: Uuid,
    ) -> StoreResult<Option<Value>> {
        let row = sqlx::query(
            "SELECT id,company_id,owner_user_id,title,description,status,source,proposed_by_agent_id,sort_order,created_at,updated_at FROM responsibility_areas \
             WHERE id = ? AND company_id = ? AND owner_user_id = ?",
        )
        .bind(area_id.to_string())
        .bind(company_id.to_string())
        .bind(owner_user_id)
        .fetch_optional(&self.pool)
        .await?;
        match row {
            Some(row) => Ok(Some(responsibility_area_from(&row)?)),
            None => Ok(None),
        }
    }

    async fn responsibility_area_live_by_title(
        &self,
        company_id: Uuid,
        owner_user_id: &str,
        title: &str,
    ) -> StoreResult<Option<Value>> {
        let row = sqlx::query(
            "SELECT id,company_id,owner_user_id,title,description,status,source,proposed_by_agent_id,sort_order,created_at,updated_at FROM responsibility_areas WHERE company_id = ? AND owner_user_id = ? \
             AND lower(title) = lower(?) AND status <> 'archived' \
             ORDER BY created_at ASC, id ASC",
        )
        .bind(company_id.to_string())
        .bind(owner_user_id)
        .bind(title)
        .fetch_optional(&self.pool)
        .await?;
        match row {
            Some(row) => Ok(Some(responsibility_area_from(&row)?)),
            None => Ok(None),
        }
    }

    pub async fn create_responsibility_area(
        &self,
        company_id: Uuid,
        owner_user_id: &str,
        title: &str,
        description: Option<&str>,
        sort_order: i64,
        status: &str,
        source: &str,
        proposed_by_agent_id: Option<Uuid>,
    ) -> StoreResult<(Value, bool)> {
        if !matches!(status, "proposed" | "active" | "archived") {
            return Err(p10_invalid("status", "unsupported area status"));
        }
        if !matches!(source, "manual" | "onboarding") {
            return Err(p10_invalid("source", "unsupported area source"));
        }
        if let Some(existing) = self
            .responsibility_area_live_by_title(company_id, owner_user_id, title)
            .await?
        {
            return Ok((existing, false));
        }
        let id = new_id();
        let stamp = fmt_time(now());
        let result = sqlx::query(
            "INSERT INTO responsibility_areas (id, company_id, owner_user_id, title, description, \
             status, source, proposed_by_agent_id, sort_order, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(id.to_string())
        .bind(company_id.to_string())
        .bind(owner_user_id)
        .bind(title)
        .bind(description)
        .bind(status)
        .bind(source)
        .bind(proposed_by_agent_id.map(|u| u.to_string()))
        .bind(sort_order)
        .bind(&stamp)
        .bind(&stamp)
        .execute(&self.pool)
        .await;
        if let Err(e) = result {
            let unique = matches!(&e, sqlx::Error::Database(d) if d.is_unique_violation());
            if unique
                && let Some(existing) = self
                    .responsibility_area_live_by_title(company_id, owner_user_id, title)
                    .await?
            {
                return Ok((existing, false));
            }
            return Err(constraint_conflict(
                e,
                format!("Another area is already called \"{title}\""),
            ));
        }
        let row = sqlx::query("SELECT id,company_id,owner_user_id,title,description,status,source,proposed_by_agent_id,sort_order,created_at,updated_at FROM responsibility_areas WHERE id = ?")
            .bind(id.to_string())
            .fetch_one(&self.pool)
            .await?;
        Ok((responsibility_area_from(&row)?, true))
    }

    pub async fn update_responsibility_area(
        &self,
        company_id: Uuid,
        area_id: Uuid,
        patch: &Value,
    ) -> StoreResult<Value> {
        let row = sqlx::query("SELECT id,company_id,owner_user_id,title,description,status,source,proposed_by_agent_id,sort_order,created_at,updated_at FROM responsibility_areas WHERE id = ? AND company_id = ?")
            .bind(area_id.to_string())
            .bind(company_id.to_string())
            .fetch_optional(&self.pool)
            .await?
            .ok_or_else(|| StoreError::NotFound(format!("responsibility area {area_id}")))?;
        let title = match patch.get("title") {
            None | Some(Value::Null) => text(&row, "title")?,
            Some(Value::String(s)) => s.clone(),
            Some(_) => return Err(p10_invalid("title", "must be a string")),
        };
        let description = match patch.get("description") {
            None => opt_text(&row, "description")?,
            Some(Value::Null) => None,
            Some(Value::String(s)) => Some(s.clone()),
            Some(_) => return Err(p10_invalid("description", "must be a string")),
        };
        let status = match patch.get("status") {
            None | Some(Value::Null) => text(&row, "status")?,
            Some(Value::String(s)) => {
                if !matches!(s.as_str(), "proposed" | "active" | "archived") {
                    return Err(p10_invalid("status", "unsupported area status"));
                }
                s.clone()
            }
            Some(_) => return Err(p10_invalid("status", "must be a string")),
        };
        let sort_order = match patch.get("sortOrder") {
            None | Some(Value::Null) => int(&row, "sort_order")?,
            Some(Value::Number(n)) => n
                .as_i64()
                .ok_or_else(|| p10_invalid("sortOrder", "must be an integer"))?,
            Some(_) => return Err(p10_invalid("sortOrder", "must be an integer")),
        };
        sqlx::query(
            "UPDATE responsibility_areas SET title = ?, description = ?, status = ?, \
             sort_order = ?, updated_at = ? WHERE id = ? AND company_id = ?",
        )
        .bind(&title)
        .bind(&description)
        .bind(&status)
        .bind(sort_order)
        .bind(fmt_time(now()))
        .bind(area_id.to_string())
        .bind(company_id.to_string())
        .execute(&self.pool)
        .await
        .map_err(|e| {
            constraint_conflict(e, format!("Another area is already called \"{title}\""))
        })?;
        let row = sqlx::query("SELECT id,company_id,owner_user_id,title,description,status,source,proposed_by_agent_id,sort_order,created_at,updated_at FROM responsibility_areas WHERE id = ?")
            .bind(area_id.to_string())
            .fetch_one(&self.pool)
            .await?;
        responsibility_area_from(&row)
    }

    pub async fn remove_responsibility_area(
        &self,
        company_id: Uuid,
        area_id: Uuid,
        move_to: Option<Uuid>,
    ) -> StoreResult<Option<Value>> {
        let mut tx = self.pool.begin().await?;
        let row = sqlx::query("SELECT id,company_id,owner_user_id,title,description,status,source,proposed_by_agent_id,sort_order,created_at,updated_at FROM responsibility_areas WHERE id = ? AND company_id = ?")
            .bind(area_id.to_string())
            .bind(company_id.to_string())
            .fetch_optional(&mut *tx)
            .await?;
        let Some(row) = row else {
            return Ok(None);
        };
        let owner = opt_text(&row, "owner_user_id")?;
        let mut moved: i64 = 0;
        if let Some(target_id) = move_to {
            if target_id == area_id {
                return Err(StoreError::Conflict(
                    "Move its responsibilities to a different area".to_owned(),
                ));
            }
            let target = sqlx::query(
                "SELECT id,company_id,owner_user_id,title,description,status,source,proposed_by_agent_id,sort_order,created_at,updated_at FROM responsibility_areas \
                 WHERE id = ? AND company_id = ? AND owner_user_id = ?",
            )
            .bind(target_id.to_string())
            .bind(company_id.to_string())
            .bind(&owner)
            .fetch_optional(&mut *tx)
            .await?
            .ok_or_else(|| {
                StoreError::NotFound("Area to move responsibilities to not found".to_owned())
            })?;
            if text(&target, "status")? == "archived" {
                return Err(StoreError::Conflict(
                    "That area is archived; restore it or choose another area".to_owned(),
                ));
            }
            let stamp = fmt_time(now());
            let result = sqlx::query(
                "UPDATE responsibilities SET area_id = ?, updated_at = ? \
                 WHERE company_id = ? AND area_id = ?",
            )
            .bind(target_id.to_string())
            .bind(&stamp)
            .bind(company_id.to_string())
            .bind(area_id.to_string())
            .execute(&mut *tx)
            .await?;
            moved = result.rows_affected() as i64;
        }
        let area = responsibility_area_from(&row)?;
        sqlx::query("DELETE FROM responsibility_areas WHERE id = ? AND company_id = ?")
            .bind(area_id.to_string())
            .bind(company_id.to_string())
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        let mut value = area;
        value["movedResponsibilities"] = serde_json::json!(moved);
        Ok(Some(value))
    }

    pub async fn activate_responsibility_area_if_proposed(
        &self,
        company_id: Uuid,
        owner_user_id: &str,
        area_id: Uuid,
    ) -> StoreResult<Option<Value>> {
        let result = sqlx::query(
            "UPDATE responsibility_areas SET status = 'active', updated_at = ? \
             WHERE id = ? AND company_id = ? AND owner_user_id = ? AND status = 'proposed'",
        )
        .bind(fmt_time(now()))
        .bind(area_id.to_string())
        .bind(company_id.to_string())
        .bind(owner_user_id)
        .execute(&self.pool)
        .await?;
        if result.rows_affected() == 0 {
            return Ok(None);
        }
        self.get_responsibility_area_in_company(company_id, owner_user_id, area_id)
            .await
    }

    pub async fn list_responsibilities(
        &self,
        company_id: Uuid,
        owner_user_id: &str,
        include_let_go: bool,
    ) -> StoreResult<Vec<Value>> {
        let rows = sqlx::query(
            "SELECT id,company_id,owner_user_id,area_id,title,description,standard,metric_kind,metric_name,metric_unit,metric_target,metric_low,metric_high,metric_current,metric_direction,metric_updated_at,run_by_agent_id,status,source,evidence,health_override,health_note,sort_order,proposed_by_agent_id,confirmed_at,created_at,updated_at FROM responsibilities WHERE company_id = ? AND owner_user_id = ? \
             AND status <> 'dismissed' AND (? = 1 OR status <> 'let_go') \
             ORDER BY sort_order ASC, created_at ASC, id ASC",
        )
        .bind(company_id.to_string())
        .bind(owner_user_id)
        .bind(include_let_go as i64)
        .fetch_all(&self.pool)
        .await?;
        rows.iter().map(responsibility_from).collect()
    }

    pub async fn get_responsibility(&self, id: Uuid) -> StoreResult<Value> {
        let row = sqlx::query("SELECT id,company_id,owner_user_id,area_id,title,description,standard,metric_kind,metric_name,metric_unit,metric_target,metric_low,metric_high,metric_current,metric_direction,metric_updated_at,run_by_agent_id,status,source,evidence,health_override,health_note,sort_order,proposed_by_agent_id,confirmed_at,created_at,updated_at FROM responsibilities WHERE id = ?")
            .bind(id.to_string())
            .fetch_optional(&self.pool)
            .await?
            .ok_or_else(|| StoreError::NotFound(format!("responsibility {id}")))?;
        responsibility_from(&row)
    }

    async fn responsibility_area_owner_check(
        &self,
        company_id: Uuid,
        owner_user_id: &str,
        area_id: Uuid,
    ) -> StoreResult<()> {
        let row =
            sqlx::query("SELECT company_id, owner_user_id FROM responsibility_areas WHERE id = ?")
                .bind(area_id.to_string())
                .fetch_optional(&self.pool)
                .await?;
        let Some(row) = row else {
            return Err(StoreError::Conflict(format!(
                "responsibility area {area_id} belongs to another owner or does not exist"
            )));
        };
        if parse_uuid("company_id", &text(&row, "company_id")?)? != company_id
            || opt_text(&row, "owner_user_id")?.as_deref() != Some(owner_user_id)
        {
            return Err(StoreError::Conflict(format!(
                "responsibility area {area_id} belongs to another owner or does not exist"
            )));
        }
        Ok(())
    }
    pub async fn create_responsibility(
        &self,
        company_id: Uuid,
        owner_user_id: &str,
        input: &Value,
    ) -> StoreResult<Value> {
        if !input.is_object() {
            return Err(p10_invalid("responsibility", "must be a JSON object"));
        }
        let title = p10_req_str(input, "title")?;
        let area_id = p10_uuid(input, "areaId")?;
        if let Some(area) = area_id {
            self.responsibility_area_owner_check(company_id, owner_user_id, area)
                .await?;
        }
        let description = p10_str(input, "description")?.map(str::to_owned);
        let standard = p10_str(input, "standard")?.map(str::to_owned);
        let metric_kind = p10_str(input, "metricKind")?.map(str::to_owned);
        let metric_name = p10_str(input, "metricName")?.map(str::to_owned);
        let metric_unit = p10_str(input, "metricUnit")?.map(str::to_owned);
        let metric_target = p10_f64(input, "metricTarget")?;
        let metric_low = p10_f64(input, "metricLow")?;
        let metric_high = p10_f64(input, "metricHigh")?;
        let metric_current = p10_f64(input, "metricCurrent")?;
        let metric_direction = p10_str(input, "metricDirection")?
            .unwrap_or("at_least")
            .to_owned();
        if metric_direction != "at_least" && metric_direction != "at_most" {
            return Err(p10_invalid(
                "metricDirection",
                "must be at_least or at_most",
            ));
        }
        let metric_updated_at = if metric_current.is_some() {
            Some(fmt_time(now()))
        } else {
            None
        };
        let run_by_agent_id = p10_uuid(input, "runByAgentId")?;
        let status = p10_str(input, "status")?.unwrap_or("proposed").to_owned();
        if !matches!(
            status.as_str(),
            "proposed" | "active" | "let_go" | "dismissed"
        ) {
            return Err(p10_invalid("status", "unsupported responsibility status"));
        }
        let source = p10_str(input, "source")?.unwrap_or("manual").to_owned();
        if source != "manual" && source != "onboarding" {
            return Err(p10_invalid("source", "unsupported responsibility source"));
        }
        let evidence = p10_str(input, "evidence")?.map(str::to_owned);
        let health_override = p10_str(input, "healthOverride")?.map(str::to_owned);
        if let Some(h) = &health_override
            && !matches!(h.as_str(), "behind" | "at_risk" | "on_track")
        {
            return Err(p10_invalid("healthOverride", "unsupported health override"));
        }
        let health_note = p10_str(input, "healthNote")?.map(str::to_owned);
        let sort_order = p10_i64(input, "sortOrder")?.unwrap_or(0);
        let proposed_by_agent_id = p10_uuid(input, "proposedByAgentId")?;
        let stamp = fmt_time(now());
        let confirmed_at = if status == "active" {
            Some(stamp.clone())
        } else {
            None
        };
        let id = new_id();
        sqlx::query(
            "INSERT INTO responsibilities (id, company_id, owner_user_id, area_id, title, \
             description, standard, metric_kind, metric_name, metric_unit, metric_target, \
             metric_low, metric_high, metric_current, metric_direction, metric_updated_at, \
             run_by_agent_id, status, source, evidence, health_override, health_note, \
             sort_order, proposed_by_agent_id, confirmed_at, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(id.to_string())
        .bind(company_id.to_string())
        .bind(owner_user_id)
        .bind(area_id.map(|u| u.to_string()))
        .bind(&title)
        .bind(&description)
        .bind(&standard)
        .bind(&metric_kind)
        .bind(&metric_name)
        .bind(&metric_unit)
        .bind(metric_target)
        .bind(metric_low)
        .bind(metric_high)
        .bind(metric_current)
        .bind(&metric_direction)
        .bind(&metric_updated_at)
        .bind(run_by_agent_id.map(|u| u.to_string()))
        .bind(&status)
        .bind(&source)
        .bind(&evidence)
        .bind(&health_override)
        .bind(&health_note)
        .bind(sort_order)
        .bind(proposed_by_agent_id.map(|u| u.to_string()))
        .bind(&confirmed_at)
        .bind(&stamp)
        .bind(&stamp)
        .execute(&self.pool)
        .await
        .map_err(|e| constraint_conflict(e, "responsibility reference does not exist".to_owned()))?;
        self.get_responsibility(id).await
    }

    pub async fn update_responsibility(
        &self,
        company_id: Uuid,
        id: Uuid,
        set: &Value,
    ) -> StoreResult<Value> {
        let row = sqlx::query("SELECT id,company_id,owner_user_id,area_id,title,description,standard,metric_kind,metric_name,metric_unit,metric_target,metric_low,metric_high,metric_current,metric_direction,metric_updated_at,run_by_agent_id,status,source,evidence,health_override,health_note,sort_order,proposed_by_agent_id,confirmed_at,created_at,updated_at FROM responsibilities WHERE id = ?")
            .bind(id.to_string())
            .fetch_optional(&self.pool)
            .await?
            .ok_or_else(|| StoreError::NotFound(format!("responsibility {id}")))?;
        if parse_uuid("company_id", &text(&row, "company_id")?)? != company_id {
            return Err(StoreError::NotFound(format!("responsibility {id}")));
        }
        let owner_user_id = text(&row, "owner_user_id")?;
        let has = |key: &str| set.get(key).is_some();
        let new_area_id = if has("areaId") {
            p10_uuid(set, "areaId")?
        } else {
            opt_uuid(&row, "area_id")?
        };
        if has("areaId")
            && let Some(area) = new_area_id
        {
            self.responsibility_area_owner_check(company_id, &owner_user_id, area)
                .await?;
        }
        let pick_str = |key: &str, column: &str| -> StoreResult<Option<String>> {
            if has(key) {
                Ok(p10_str(set, key)?.map(str::to_owned))
            } else {
                opt_text(&row, column)
            }
        };
        let title = match pick_str("title", "title")? {
            Some(t) => t,
            None => return Err(p10_invalid("title", "must not be null")),
        };
        let description = pick_str("description", "description")?;
        let standard = pick_str("standard", "standard")?;
        let metric_kind = pick_str("metricKind", "metric_kind")?;
        let metric_name = pick_str("metricName", "metric_name")?;
        let metric_unit = pick_str("metricUnit", "metric_unit")?;
        let pick_f64 = |key: &str, column: &str| -> StoreResult<Option<f64>> {
            if has(key) {
                p10_f64(set, key)
            } else {
                p10_opt_f64(&row, column)
            }
        };
        let metric_target = pick_f64("metricTarget", "metric_target")?;
        let metric_low = pick_f64("metricLow", "metric_low")?;
        let metric_high = pick_f64("metricHigh", "metric_high")?;
        let metric_current = pick_f64("metricCurrent", "metric_current")?;
        let metric_direction = match pick_str("metricDirection", "metric_direction")? {
            Some(d) => {
                if d != "at_least" && d != "at_most" {
                    return Err(p10_invalid(
                        "metricDirection",
                        "must be at_least or at_most",
                    ));
                }
                d
            }
            None => return Err(p10_invalid("metricDirection", "must not be null")),
        };
        let stamp = fmt_time(now());
        let metric_updated_at = if has("metricCurrent") {
            Some(stamp.clone())
        } else {
            opt_text(&row, "metric_updated_at")?
        };
        let run_by_agent_id = if has("runByAgentId") {
            p10_uuid(set, "runByAgentId")?
        } else {
            opt_uuid(&row, "run_by_agent_id")?
        };
        let status = match pick_str("status", "status")? {
            Some(s) => {
                if !matches!(s.as_str(), "proposed" | "active" | "let_go" | "dismissed") {
                    return Err(p10_invalid("status", "unsupported responsibility status"));
                }
                s
            }
            None => return Err(p10_invalid("status", "must not be null")),
        };
        let source = match pick_str("source", "source")? {
            Some(s) => {
                if s != "manual" && s != "onboarding" {
                    return Err(p10_invalid("source", "unsupported responsibility source"));
                }
                s
            }
            None => return Err(p10_invalid("source", "must not be null")),
        };
        let evidence = pick_str("evidence", "evidence")?;
        let health_override = pick_str("healthOverride", "health_override")?;
        if let Some(h) = &health_override
            && !matches!(h.as_str(), "behind" | "at_risk" | "on_track")
        {
            return Err(p10_invalid("healthOverride", "unsupported health override"));
        }
        let health_note = pick_str("healthNote", "health_note")?;
        let sort_order = if has("sortOrder") {
            p10_i64(set, "sortOrder")?
                .ok_or_else(|| p10_invalid("sortOrder", "must not be null"))?
        } else {
            int(&row, "sort_order")?
        };
        let proposed_by_agent_id = if has("proposedByAgentId") {
            p10_uuid(set, "proposedByAgentId")?
        } else {
            opt_uuid(&row, "proposed_by_agent_id")?
        };
        let confirmed_at = if status == "active" && opt_text(&row, "confirmed_at")?.is_none() {
            Some(stamp.clone())
        } else {
            opt_text(&row, "confirmed_at")?
        };
        sqlx::query(
            "UPDATE responsibilities SET area_id = ?, title = ?, description = ?, standard = ?, \
             metric_kind = ?, metric_name = ?, metric_unit = ?, metric_target = ?, metric_low = ?, \
             metric_high = ?, metric_current = ?, metric_direction = ?, metric_updated_at = ?, \
             run_by_agent_id = ?, status = ?, source = ?, evidence = ?, health_override = ?, \
             health_note = ?, sort_order = ?, proposed_by_agent_id = ?, confirmed_at = ?, \
             updated_at = ? WHERE id = ?",
        )
        .bind(new_area_id.map(|u| u.to_string()))
        .bind(&title)
        .bind(&description)
        .bind(&standard)
        .bind(&metric_kind)
        .bind(&metric_name)
        .bind(&metric_unit)
        .bind(metric_target)
        .bind(metric_low)
        .bind(metric_high)
        .bind(metric_current)
        .bind(&metric_direction)
        .bind(&metric_updated_at)
        .bind(run_by_agent_id.map(|u| u.to_string()))
        .bind(&status)
        .bind(&source)
        .bind(&evidence)
        .bind(&health_override)
        .bind(&health_note)
        .bind(sort_order)
        .bind(proposed_by_agent_id.map(|u| u.to_string()))
        .bind(&confirmed_at)
        .bind(&stamp)
        .bind(id.to_string())
        .execute(&self.pool)
        .await
        .map_err(|e| {
            constraint_conflict(e, "responsibility reference does not exist".to_owned())
        })?;
        self.get_responsibility(id).await
    }

    pub async fn remove_responsibility(
        &self,
        company_id: Uuid,
        id: Uuid,
    ) -> StoreResult<Option<Value>> {
        let existing = sqlx::query("SELECT id,company_id,owner_user_id,area_id,title,description,standard,metric_kind,metric_name,metric_unit,metric_target,metric_low,metric_high,metric_current,metric_direction,metric_updated_at,run_by_agent_id,status,source,evidence,health_override,health_note,sort_order,proposed_by_agent_id,confirmed_at,created_at,updated_at FROM responsibilities WHERE id = ?")
            .bind(id.to_string())
            .fetch_optional(&self.pool)
            .await?;
        let Some(row) = existing else {
            return Ok(None);
        };
        if parse_uuid("company_id", &text(&row, "company_id")?)? != company_id {
            return Ok(None);
        }
        let value = responsibility_from(&row)?;
        sqlx::query("DELETE FROM responsibilities WHERE id = ?")
            .bind(id.to_string())
            .execute(&self.pool)
            .await?;
        Ok(Some(value))
    }

    pub async fn list_responsibility_links(
        &self,
        responsibility_id: Uuid,
    ) -> StoreResult<Vec<Value>> {
        let rows = sqlx::query(
            "SELECT id,company_id,responsibility_id,project_id,issue_id,routine_id,skill_id,created_at FROM responsibility_links WHERE responsibility_id = ? \
             ORDER BY created_at ASC, id ASC",
        )
        .bind(responsibility_id.to_string())
        .fetch_all(&self.pool)
        .await?;
        rows.iter().map(responsibility_link_from).collect()
    }

    pub async fn link_responsibility(
        &self,
        company_id: Uuid,
        responsibility_id: Uuid,
        target_kind: &str,
        target_id: Uuid,
    ) -> StoreResult<(Value, bool)> {
        let (column, label): (&str, &str) = match target_kind {
            "project" => ("project_id", "Project"),
            "issue" => ("issue_id", "Issue"),
            "routine" => ("routine_id", "Routine"),
            "skill" => ("skill_id", "Company skill"),
            other => {
                return Err(p10_invalid(
                    "targetKind",
                    format!("unsupported link target kind {other}"),
                ));
            }
        };
        let resp = sqlx::query("SELECT company_id FROM responsibilities WHERE id = ?")
            .bind(responsibility_id.to_string())
            .fetch_optional(&self.pool)
            .await?
            .ok_or_else(|| StoreError::NotFound(format!("responsibility {responsibility_id}")))?;
        if parse_uuid("company_id", &text(&resp, "company_id")?)? != company_id {
            return Err(StoreError::NotFound(format!(
                "responsibility {responsibility_id}"
            )));
        }
        let target_row = match column {
            "project_id" => {
                sqlx::query("SELECT company_id FROM projects WHERE id = ?")
                    .bind(target_id.to_string())
                    .fetch_optional(&self.pool)
                    .await?
            }
            "issue_id" => {
                sqlx::query("SELECT company_id FROM issues WHERE id = ?")
                    .bind(target_id.to_string())
                    .fetch_optional(&self.pool)
                    .await?
            }
            "routine_id" => {
                sqlx::query("SELECT company_id FROM routines WHERE id = ?")
                    .bind(target_id.to_string())
                    .fetch_optional(&self.pool)
                    .await?
            }
            _ => {
                sqlx::query("SELECT company_id FROM company_skills WHERE id = ?")
                    .bind(target_id.to_string())
                    .fetch_optional(&self.pool)
                    .await?
            }
        };
        let Some(target_row) = target_row else {
            return Err(StoreError::NotFound(format!("{label} {target_id}")));
        };
        if parse_uuid("company_id", &text(&target_row, "company_id")?)? != company_id {
            return Err(StoreError::NotFound(format!("{label} {target_id}")));
        }
        let existing = sqlx::query(
            "SELECT id,company_id,responsibility_id,project_id,issue_id,routine_id,skill_id,created_at FROM responsibility_links WHERE responsibility_id = ? AND project_id = ? \
             OR responsibility_id = ? AND issue_id = ? \
             OR responsibility_id = ? AND routine_id = ? \
             OR responsibility_id = ? AND skill_id = ?",
        )
        .bind(responsibility_id.to_string())
        .bind(if column == "project_id" {
            Some(target_id.to_string())
        } else {
            None
        })
        .bind(responsibility_id.to_string())
        .bind(if column == "issue_id" {
            Some(target_id.to_string())
        } else {
            None
        })
        .bind(responsibility_id.to_string())
        .bind(if column == "routine_id" {
            Some(target_id.to_string())
        } else {
            None
        })
        .bind(responsibility_id.to_string())
        .bind(if column == "skill_id" {
            Some(target_id.to_string())
        } else {
            None
        })
        .fetch_optional(&self.pool)
        .await?;
        if let Some(row) = existing {
            return Ok((responsibility_link_from(&row)?, false));
        }
        let id = new_id();
        let stamp = fmt_time(now());
        let (project_id, issue_id, routine_id, skill_id) = match column {
            "project_id" => (Some(target_id.to_string()), None, None, None),
            "issue_id" => (None, Some(target_id.to_string()), None, None),
            "routine_id" => (None, None, Some(target_id.to_string()), None),
            _ => (None, None, None, Some(target_id.to_string())),
        };
        let result = sqlx::query(
            "INSERT INTO responsibility_links (id, company_id, responsibility_id, project_id, \
             issue_id, routine_id, skill_id, created_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(id.to_string())
        .bind(company_id.to_string())
        .bind(responsibility_id.to_string())
        .bind(&project_id)
        .bind(&issue_id)
        .bind(&routine_id)
        .bind(&skill_id)
        .bind(&stamp)
        .execute(&self.pool)
        .await;
        if let Err(e) = result {
            let unique = matches!(&e, sqlx::Error::Database(d) if d.is_unique_violation());
            if unique {
                for link in &self.list_responsibility_links(responsibility_id).await? {
                    let hit = match column {
                        "project_id" => link["projectId"].as_str() == Some(&target_id.to_string()),
                        "issue_id" => link["issueId"].as_str() == Some(&target_id.to_string()),
                        "routine_id" => link["routineId"].as_str() == Some(&target_id.to_string()),
                        _ => link["skillId"].as_str() == Some(&target_id.to_string()),
                    };
                    if hit {
                        return Ok((link.clone(), false));
                    }
                }
            }
            return Err(constraint_conflict(
                e,
                "responsibility link target does not exist".to_owned(),
            ));
        }
        let row = sqlx::query("SELECT id,company_id,responsibility_id,project_id,issue_id,routine_id,skill_id,created_at FROM responsibility_links WHERE id = ?")
            .bind(id.to_string())
            .fetch_one(&self.pool)
            .await?;
        Ok((responsibility_link_from(&row)?, true))
    }

    pub async fn unlink_responsibility(
        &self,
        responsibility_id: Uuid,
        link_id: Uuid,
    ) -> StoreResult<Option<Value>> {
        let row = sqlx::query(
            "SELECT id,company_id,responsibility_id,project_id,issue_id,routine_id,skill_id,created_at FROM responsibility_links WHERE id = ? AND responsibility_id = ?",
        )
        .bind(link_id.to_string())
        .bind(responsibility_id.to_string())
        .fetch_optional(&self.pool)
        .await?;
        let Some(row) = row else {
            return Ok(None);
        };
        let value = responsibility_link_from(&row)?;
        sqlx::query("DELETE FROM responsibility_links WHERE id = ?")
            .bind(link_id.to_string())
            .execute(&self.pool)
            .await?;
        Ok(Some(value))
    }
    // -- decisions bounded core (Phase 10 S2, migration 0024)--------

    pub async fn get_run_provenance(
        &self,
        run_id: Uuid,
        company_id: Uuid,
        agent_id: Uuid,
    ) -> StoreResult<Option<(Option<Uuid>, Option<String>)>> {
        let row = sqlx::query(
            "SELECT issue_id, responsible_user_id FROM heartbeat_runs \
             WHERE id = ? AND company_id = ? AND agent_id = ?",
        )
        .bind(run_id.to_string())
        .bind(company_id.to_string())
        .bind(agent_id.to_string())
        .fetch_optional(&self.pool)
        .await?;
        match row {
            Some(row) => Ok(Some((
                opt_uuid(&row, "issue_id")?,
                opt_text(&row, "responsible_user_id")?,
            ))),
            None => Ok(None),
        }
    }

    pub async fn create_decision_bundle(
        &self,
        company_id: Uuid,
        origin_agent_id: Uuid,
        origin_issue_id: Uuid,
        origin_run_id: Uuid,
        title: &str,
        summary: &str,
    ) -> StoreResult<Value> {
        let id = new_id();
        sqlx::query(
            "INSERT INTO decision_bundles (id, company_id, title, summary, origin_agent_id, \
             origin_issue_id, origin_run_id, created_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(id.to_string())
        .bind(company_id.to_string())
        .bind(title)
        .bind(summary)
        .bind(origin_agent_id.to_string())
        .bind(origin_issue_id.to_string())
        .bind(origin_run_id.to_string())
        .bind(fmt_time(now()))
        .execute(&self.pool)
        .await
        .map_err(|e| constraint_conflict(e, "decision origin does not exist".to_owned()))?;
        let row = sqlx::query("SELECT id,company_id,title,summary,origin_agent_id,origin_issue_id,origin_run_id,created_at FROM decision_bundles WHERE id = ?")
            .bind(id.to_string())
            .fetch_one(&self.pool)
            .await?;
        decision_bundle_from(&row)
    }

    pub async fn create_decision(
        &self,
        id: Uuid,
        company_id: Uuid,
        bundle_id: Option<Uuid>,
        origin_agent_id: Uuid,
        origin_issue_id: Uuid,
        origin_run_id: Uuid,
        rule_key: Option<&str>,
        title: &str,
        body: &str,
        options: &Value,
        inputs: Option<&Value>,
        expires_at: &str,
        idempotency_key: Option<&str>,
        signed_spec: &str,
        target_snapshots: &Value,
        continuation_policy: &str,
        metadata: &Value,
        target_issue_ids: &[Uuid],
    ) -> StoreResult<Value> {
        if let Some(key) = idempotency_key
            && let Some(existing) = self
                .get_decision_by_idempotency_key(company_id, key)
                .await?
        {
            return Ok(existing);
        }
        let stamp = fmt_time(now());
        let expires = fmt_time(parse_time("expires_at", expires_at)?);
        let mut tx = self.pool.begin().await?;
        let result = sqlx::query(
            "INSERT INTO decisions (id, company_id, bundle_id, origin_agent_id, origin_issue_id, \
             origin_run_id, rule_key, title, body, options_json, inputs_json, status, \
             execution_status, chosen_option_id, input_values_json, decided_by_user_id, \
             decided_at, expires_at, idempotency_key, signed_spec, target_snapshots_json, \
             continuation_policy, metadata_json, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, 'open', NULL, NULL, NULL, NULL, NULL, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(id.to_string())
        .bind(company_id.to_string())
        .bind(bundle_id.map(|u| u.to_string()))
        .bind(origin_agent_id.to_string())
        .bind(origin_issue_id.to_string())
        .bind(origin_run_id.to_string())
        .bind(rule_key)
        .bind(title)
        .bind(body)
        .bind(p10_encode(options)?)
        .bind(inputs.map(p10_encode).transpose()?)
        .bind(&expires)
        .bind(idempotency_key)
        .bind(signed_spec)
        .bind(p10_encode(target_snapshots)?)
        .bind(continuation_policy)
        .bind(p10_encode(metadata)?)
        .bind(&stamp)
        .bind(&stamp)
        .execute(&mut *tx)
        .await;
        if let Err(e) = result {
            tx.rollback().await.ok();
            let unique = matches!(&e, sqlx::Error::Database(d) if d.is_unique_violation());
            if unique
                && let Some(key) = idempotency_key
                && let Some(existing) = self
                    .get_decision_by_idempotency_key(company_id, key)
                    .await?
            {
                return Ok(existing);
            }
            return Err(constraint_conflict(
                e,
                "decision origin does not exist".to_owned(),
            ));
        }
        for target_id in target_issue_ids {
            sqlx::query(
                "INSERT INTO decision_target_issues (decision_id, issue_id, company_id) \
                 VALUES (?, ?, ?) ON CONFLICT (decision_id, issue_id) DO NOTHING",
            )
            .bind(id.to_string())
            .bind(target_id.to_string())
            .bind(company_id.to_string())
            .execute(&mut *tx)
            .await
            .map_err(|e| {
                constraint_conflict(e, "decision target issue does not exist".to_owned())
            })?;
        }
        tx.commit().await?;
        self.get_decision(id).await
    }

    pub async fn get_decision(&self, id: Uuid) -> StoreResult<Value> {
        let row = sqlx::query("SELECT id,company_id,bundle_id,origin_agent_id,origin_issue_id,origin_run_id,rule_key,title,body,options_json,inputs_json,status,execution_status,chosen_option_id,input_values_json,decided_by_user_id,decided_at,expires_at,idempotency_key,signed_spec,target_snapshots_json,continuation_policy,metadata_json,created_at,updated_at FROM decisions WHERE id = ?")
            .bind(id.to_string())
            .fetch_optional(&self.pool)
            .await?
            .ok_or_else(|| StoreError::NotFound(format!("decision {id}")))?;
        decision_from(&row)
    }

    pub async fn get_decision_by_idempotency_key(
        &self,
        company_id: Uuid,
        key: &str,
    ) -> StoreResult<Option<Value>> {
        let row =
            sqlx::query("SELECT id,company_id,bundle_id,origin_agent_id,origin_issue_id,origin_run_id,rule_key,title,body,options_json,inputs_json,status,execution_status,chosen_option_id,input_values_json,decided_by_user_id,decided_at,expires_at,idempotency_key,signed_spec,target_snapshots_json,continuation_policy,metadata_json,created_at,updated_at FROM decisions WHERE company_id = ? AND idempotency_key = ?")
                .bind(company_id.to_string())
                .bind(key)
                .fetch_optional(&self.pool)
                .await?;
        match row {
            Some(row) => Ok(Some(decision_from(&row)?)),
            None => Ok(None),
        }
    }

    pub async fn count_open_decisions(
        &self,
        company_id: Uuid,
        origin_agent_id: Uuid,
    ) -> StoreResult<i64> {
        let row = sqlx::query(
            "SELECT COUNT(*) AS n FROM decisions \
             WHERE company_id = ? AND origin_agent_id = ? AND status = 'open'",
        )
        .bind(company_id.to_string())
        .bind(origin_agent_id.to_string())
        .fetch_one(&self.pool)
        .await?;
        int(&row, "n")
    }

    pub async fn list_decisions(
        &self,
        company_id: Uuid,
        status: Option<&str>,
        bundle_id: Option<Uuid>,
        target_issue_id: Option<Uuid>,
        origin_agent_id: Option<Uuid>,
        limit: i64,
    ) -> StoreResult<Vec<Value>> {
        let limit = if limit <= 0 { 50 } else { limit };
        let rows = sqlx::query(
            "SELECT d.id, d.company_id, d.bundle_id, d.origin_agent_id, d.origin_issue_id, d.origin_run_id, d.rule_key, d.title, d.body, d.options_json, d.inputs_json, d.status, d.execution_status, d.chosen_option_id, d.input_values_json, d.decided_by_user_id, d.decided_at, d.expires_at, d.idempotency_key, d.signed_spec, d.target_snapshots_json, d.continuation_policy, d.metadata_json, d.created_at, d.updated_at FROM decisions d \
             WHERE d.company_id = ? \
             AND (? IS NULL OR d.status = ?) \
             AND (? IS NULL OR d.bundle_id = ?) \
             AND (? IS NULL OR d.origin_agent_id = ?) \
             AND (? IS NULL OR EXISTS (SELECT 1 FROM decision_target_issues t \
                  WHERE t.decision_id = d.id AND t.issue_id = ?)) \
             ORDER BY d.created_at DESC, d.id DESC LIMIT ?",
        )
        .bind(company_id.to_string())
        .bind(status)
        .bind(status)
        .bind(bundle_id.map(|u| u.to_string()))
        .bind(bundle_id.map(|u| u.to_string()))
        .bind(origin_agent_id.map(|u| u.to_string()))
        .bind(origin_agent_id.map(|u| u.to_string()))
        .bind(target_issue_id.map(|u| u.to_string()))
        .bind(target_issue_id.map(|u| u.to_string()))
        .bind(limit)
        .fetch_all(&self.pool)
        .await?;
        rows.iter().map(decision_from).collect()
    }

    /// Claim metadata merge (Phase 11 S3.3): strips the Phase 10
    /// deferred markers and merges `continuationPending=true`
    /// when the decision policy wakes the origin agent.
    async fn decision_claim_metadata(
        &self,
        id: Uuid,
        base: &Value,
        extras: &[(&str, Value)],
    ) -> StoreResult<Value> {
        let policy = sqlx::query_scalar::<_, Option<String>>(
            "SELECT continuation_policy FROM decisions WHERE id = ?",
        )
        .bind(id.to_string())
        .fetch_optional(&self.pool)
        .await?
        .flatten();
        let mut merged = p10_merge_meta(base, extras);
        if let Some(obj) = merged.as_object_mut() {
            obj.remove("effectsDeferred");
            obj.remove("continuationDeferred");
            if policy.as_deref() == Some("wake_origin_agent") {
                obj.insert("continuationPending".to_owned(), Value::Bool(true));
            }
        }
        Ok(merged)
    }

    async fn decision_claim_conflict(&self, id: Uuid) -> StoreResult<StoreError> {
        match self.get_decision(id).await {
            Ok(_) => Ok(StoreError::Conflict("decision_already_resolved".to_owned())),
            Err(StoreError::NotFound(_)) => Ok(StoreError::NotFound(format!("decision {id}"))),
            Err(e) => Err(e),
        }
    }

    pub async fn claim_decision_decide(
        &self,
        id: Uuid,
        option_id: &str,
        input_values: &Value,
        decided_by_user_id: &str,
        decide_idempotency_key: Option<&str>,
        dismissed: bool,
        dismiss_reason: Option<&str>,
        metadata: &Value,
    ) -> StoreResult<Value> {
        let mut extras: Vec<(&str, Value)> = vec![(
            "decideIdempotencyKey",
            decide_idempotency_key.map_or(Value::Null, |k| Value::String(k.to_owned())),
        )];
        if dismissed {
            extras.push(("dismissed", Value::Bool(true)));
            extras.push((
                "dismissReason",
                dismiss_reason.map_or(Value::Null, |r| Value::String(r.to_owned())),
            ));
        }
        let merged = self.decision_claim_metadata(id, metadata, &extras).await?;
        let stamp = fmt_time(now());
        let result = sqlx::query(
            "UPDATE decisions SET status = 'decided', execution_status = 'running', \
             chosen_option_id = ?, \
             input_values_json = ?, decided_by_user_id = ?, decided_at = ?, \
             metadata_json = ?, updated_at = ? WHERE id = ? AND status = 'open'",
        )
        .bind(option_id)
        .bind(p10_encode(input_values)?)
        .bind(decided_by_user_id)
        .bind(&stamp)
        .bind(p10_encode(&merged)?)
        .bind(&stamp)
        .bind(id.to_string())
        .execute(&self.pool)
        .await?;
        if result.rows_affected() == 0 {
            return Err(self.decision_claim_conflict(id).await?);
        }
        self.get_decision(id).await
    }

    pub async fn claim_decision_dismiss(
        &self,
        id: Uuid,
        decided_by_user_id: &str,
        dismiss_reason: Option<&str>,
        metadata: &Value,
    ) -> StoreResult<Value> {
        let merged = self
            .decision_claim_metadata(
                id,
                metadata,
                &[
                    ("dismissed", Value::Bool(true)),
                    (
                        "dismissReason",
                        dismiss_reason.map_or(Value::Null, |r| Value::String(r.to_owned())),
                    ),
                ],
            )
            .await?;
        let stamp = fmt_time(now());
        let result = sqlx::query(
            "UPDATE decisions SET status = 'decided', execution_status = 'succeeded', \
             chosen_option_id = 'dismissed', \
             decided_by_user_id = ?, decided_at = ?, metadata_json = ?, updated_at = ? \
             WHERE id = ? AND status = 'open'",
        )
        .bind(decided_by_user_id)
        .bind(&stamp)
        .bind(p10_encode(&merged)?)
        .bind(&stamp)
        .bind(id.to_string())
        .execute(&self.pool)
        .await?;
        if result.rows_affected() == 0 {
            return Err(self.decision_claim_conflict(id).await?);
        }
        self.get_decision(id).await
    }

    pub async fn claim_decision_cancel(
        &self,
        id: Uuid,
        decided_by_user_id: Option<&str>,
        cancel_reason: Option<&str>,
        metadata: &Value,
    ) -> StoreResult<Value> {
        let extras: Vec<(&str, Value)> = match cancel_reason {
            Some(reason) if !reason.trim().is_empty() => {
                vec![("cancelReason", Value::String(reason.trim().to_owned()))]
            }
            _ => Vec::new(),
        };
        let merged = self.decision_claim_metadata(id, metadata, &extras).await?;
        let stamp = fmt_time(now());
        let result = match decided_by_user_id {
            Some(user_id) => {
                sqlx::query(
                    "UPDATE decisions SET status = 'cancelled', decided_by_user_id = ?, \
                     decided_at = ?, metadata_json = ?, updated_at = ? \
                     WHERE id = ? AND status = 'open'",
                )
                .bind(user_id)
                .bind(&stamp)
                .bind(p10_encode(&merged)?)
                .bind(&stamp)
                .bind(id.to_string())
                .execute(&self.pool)
                .await?
            }
            None => {
                sqlx::query(
                    "UPDATE decisions SET status = 'cancelled', metadata_json = ?, \
                     updated_at = ? WHERE id = ? AND status = 'open'",
                )
                .bind(p10_encode(&merged)?)
                .bind(&stamp)
                .bind(id.to_string())
                .execute(&self.pool)
                .await?
            }
        };
        if result.rows_affected() == 0 {
            // Already-cancelled is idempotent (upstream parity).
            let current = self.get_decision(id).await?;
            if current.get("status").and_then(Value::as_str) == Some("cancelled") {
                return Ok(current);
            }
            return Err(StoreError::Conflict("decision_already_resolved".to_owned()));
        }
        self.get_decision(id).await
    }

    pub async fn expire_decision_if_due(
        &self,
        id: Uuid,
        now_rfc3339: &str,
        metadata: &Value,
    ) -> StoreResult<bool> {
        let due = fmt_time(parse_time("now", now_rfc3339)?);
        let merged = self.decision_claim_metadata(id, metadata, &[]).await?;
        let stamp = fmt_time(now());
        let result = sqlx::query(
            "UPDATE decisions SET status = 'expired', metadata_json = ?, updated_at = ? \
             WHERE id = ? AND status = 'open' AND expires_at <= ?",
        )
        .bind(p10_encode(&merged)?)
        .bind(&stamp)
        .bind(id.to_string())
        .bind(&due)
        .execute(&self.pool)
        .await?;
        Ok(result.rows_affected() > 0)
    }

    // -- decision effect executions (Phase 11 S3, migration 0033) ----
    // Lane P implemented these pinned ops because the L-DB lane had
    // not landed them when the lane ran (ownership deviation;
    // coordinator to re-own at integration, same pattern as Lane C).

    fn decision_norm_ts(raw: &str) -> String {
        // Phase 11 S3.1 strict-compare normalization: snapshot
        // timestamps are seconds-form while stored form is
        // millisecond-form, so both sides truncate to seconds
        // before comparing (raw or ms-exact compares false-skip).
        parse_time("ts", raw)
            .map(|value| {
                value
                    .to_offset(time::UtcOffset::UTC)
                    .format(&time::macros::format_description!(
                        "[year]-[month]-[day]T[hour]:[minute]:[second]Z"
                    ))
                    .expect("OffsetDateTime formats canonically")
            })
            .unwrap_or_else(|_| raw.to_owned())
    }

    /// Claim-or-return-terminal for one effect index inside `conn`:
    /// `Ok(exec_id)` = claimed (new or crashed-claimed), `Err(row)` =
    /// terminal row already recorded (replay, no re-execution).
    async fn decision_execution_claim(
        conn: &mut sqlx::AnyConnection,
        decision_id: Uuid,
        effect_index: i64,
        effect_type: &str,
        target_issue_id: Uuid,
    ) -> StoreResult<Result<String, Value>> {
        let existing = sqlx::query(
            "SELECT id,decision_id,effect_index,effect_type,target_issue_id,status,result_json,error,activity_log_id,executed_at FROM decision_effect_executions \
             WHERE decision_id = ? AND effect_index = ?",
        )
        .bind(decision_id.to_string())
        .bind(effect_index)
        .fetch_optional(&mut *conn)
        .await?;
        if let Some(row) = existing {
            if text(&row, "status")? != "claimed" {
                return Ok(Err(decision_execution_from(&row)?));
            }
            return Ok(Ok(text(&row, "id")?));
        }
        let id = new_id();
        let inserted = sqlx::query(
            "INSERT INTO decision_effect_executions \
             (id, decision_id, effect_index, effect_type, target_issue_id, status) \
             VALUES (?, ?, ?, ?, ?, 'claimed')",
        )
        .bind(id.to_string())
        .bind(decision_id.to_string())
        .bind(effect_index)
        .bind(effect_type)
        .bind(target_issue_id.to_string())
        .execute(&mut *conn)
        .await;
        match inserted {
            Ok(_) => Ok(Ok(id.to_string())),
            Err(e) => {
                let unique = matches!(&e, sqlx::Error::Database(d) if d.is_unique_violation());
                if !unique {
                    return Err(StoreError::Database(e));
                }
                let row = sqlx::query(
                    "SELECT id,decision_id,effect_index,effect_type,target_issue_id,status,result_json,error,activity_log_id,executed_at FROM decision_effect_executions \
                     WHERE decision_id = ? AND effect_index = ?",
                )
                .bind(decision_id.to_string())
                .bind(effect_index)
                .fetch_optional(&mut *conn)
                .await?
                .ok_or_else(|| StoreError::Database(e))?;
                if text(&row, "status")? != "claimed" {
                    return Ok(Err(decision_execution_from(&row)?));
                }
                Ok(Ok(text(&row, "id")?))
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn decision_effect_finish(
        conn: &mut sqlx::AnyConnection,
        exec_id: &str,
        status: &str,
        error: Option<&str>,
        result: &Value,
        company_id: Uuid,
        decision_id: Uuid,
        origin_agent_id: Uuid,
        origin_issue_id: Uuid,
        chosen_option_id: Option<&str>,
        origin_run_id: Uuid,
        effect_type: &str,
        target_issue_id: Uuid,
        activity_details: &Value,
        stamp: &str,
    ) -> StoreResult<Value> {
        let mut details = activity_details.as_object().cloned().unwrap_or_default();
        details.insert(
            "effectType".to_owned(),
            Value::String(effect_type.to_owned()),
        );
        details.insert(
            "targetIssueId".to_owned(),
            Value::String(target_issue_id.to_string()),
        );
        details.insert(
            "originIssueId".to_owned(),
            Value::String(origin_issue_id.to_string()),
        );
        details.insert(
            "originAgentId".to_owned(),
            Value::String(origin_agent_id.to_string()),
        );
        details.insert(
            "chosenOptionId".to_owned(),
            chosen_option_id.map_or(Value::Null, |v| Value::String(v.to_owned())),
        );
        details.insert("executionId".to_owned(), Value::String(exec_id.to_owned()));
        let activity_id = new_id();
        sqlx::query(
            "INSERT INTO activity_log (id, company_id, actor_type, actor_id, action, \
             entity_type, entity_id, agent_id, run_id, details, created_at) \
             VALUES (?, ?, 'system', 'decision-executor', ?, 'decision', ?, ?, ?, ?, ?)",
        )
        .bind(activity_id.to_string())
        .bind(company_id.to_string())
        .bind(format!("decision.effect_{status}"))
        .bind(decision_id.to_string())
        .bind(origin_agent_id.to_string())
        .bind(origin_run_id.to_string())
        .bind(paperclip_domain::redaction::redact_value(&Value::Object(details)).to_string())
        .bind(stamp)
        .execute(&mut *conn)
        .await?;
        sqlx::query(
            "UPDATE decision_effect_executions SET status = ?, result_json = ?, error = ?, \
             activity_log_id = ?, executed_at = ? WHERE id = ?",
        )
        .bind(status)
        .bind(p10_encode(result)?)
        .bind(error)
        .bind(activity_id.to_string())
        .bind(stamp)
        .bind(exec_id)
        .execute(&mut *conn)
        .await?;
        let row = sqlx::query("SELECT id,decision_id,effect_index,effect_type,target_issue_id,status,result_json,error,activity_log_id,executed_at FROM decision_effect_executions WHERE id = ?")
            .bind(exec_id)
            .fetch_one(&mut *conn)
            .await?;
        decision_execution_from(&row)
    }

    /// BFS descendant collector on a caller connection (Phase 15
    /// W2, contract section 5.2 pin 1): queue + visited seeded
    /// with the root; per parent,
    /// `SELECT id FROM issues WHERE company_id = ? AND
    /// parent_id = ?`; a child already visited (cycle, or the
    /// root reached again) is skipped, so the walk always
    /// terminates and each descendant appears once. Returns
    /// descendants in BFS order (parents before children,
    /// per-parent rows in database order), excluding the root.
    /// The single connection helper serves both create-time
    /// signing (via the pool wrapper below) and the cancel-tree
    /// executor's in-tx changed-tree compare, so both sides
    /// walk the tree identically. The recursive-CTE subtree
    /// read is deliberately not reused: capped and
    /// depth/title-ordered — wrong order and shape here.
    async fn collect_decision_descendant_ids(
        conn: &mut sqlx::AnyConnection,
        company_id: Uuid,
        root_id: Uuid,
    ) -> StoreResult<Vec<Uuid>> {
        let mut queue: std::collections::VecDeque<Uuid> = std::collections::VecDeque::new();
        queue.push_back(root_id);
        let mut visited: std::collections::HashSet<Uuid> = std::collections::HashSet::new();
        visited.insert(root_id);
        let mut result: Vec<Uuid> = Vec::new();
        while let Some(parent_id) = queue.pop_front() {
            let rows = sqlx::query("SELECT id FROM issues WHERE company_id = ? AND parent_id = ?")
                .bind(company_id.to_string())
                .bind(parent_id.to_string())
                .fetch_all(&mut *conn)
                .await?;
            for row in &rows {
                let child_id = parse_uuid("id", &text(row, "id")?)?;
                if visited.insert(child_id) {
                    result.push(child_id);
                    queue.push_back(child_id);
                }
            }
        }
        Ok(result)
    }

    /// Pool wrapper for `collect_decision_descendant_ids`.
    /// Signature: `list_issue_descendant_ids(company_id,
    /// root_id) -> StoreResult<Vec<Uuid>>`. For the decisions
    /// create handler's signed-scope snapshot
    /// (`descendantIds` in BFS order for cancel targets). A
    /// leaf root returns an empty vec; a root absent from the
    /// company likewise collects nothing (existence is the
    /// caller's company-scoped fetch, not this walk's).
    pub async fn list_issue_descendant_ids(
        &self,
        company_id: Uuid,
        root_id: Uuid,
    ) -> StoreResult<Vec<Uuid>> {
        let mut conn = self.pool.acquire().await?;
        Self::collect_decision_descendant_ids(&mut conn, company_id, root_id).await
    }

    async fn decision_effect_issue(
        conn: &mut sqlx::AnyConnection,
        company_id: Uuid,
        issue_id: Uuid,
    ) -> StoreResult<Option<sqlx::any::AnyRow>> {
        let row = sqlx::query(
            "SELECT id, company_id, status, updated_at, assignee_agent_id FROM issues \
             WHERE id = ? AND company_id = ?",
        )
        .bind(issue_id.to_string())
        .bind(company_id.to_string())
        .fetch_optional(&mut *conn)
        .await?;
        Ok(row)
    }

    async fn decision_effect_insert_comment(
        conn: &mut sqlx::AnyConnection,
        company_id: Uuid,
        issue_id: Uuid,
        decided_by_user_id: &str,
        origin_run_id: Uuid,
        client_request_id: &str,
        body: &str,
        stamp: &str,
    ) -> StoreResult<String> {
        let id = new_id();
        let inserted = sqlx::query(
            "INSERT INTO issue_comments (id, company_id, issue_id, author_agent_id, \
             author_user_id, author_type, created_by_run_id, client_request_id, body, created_at, updated_at) \
             VALUES (?, ?, ?, NULL, ?, 'user', ?, ?, ?, ?, ?)",
        )
        .bind(id.to_string())
        .bind(company_id.to_string())
        .bind(issue_id.to_string())
        .bind(decided_by_user_id)
        .bind(origin_run_id.to_string())
        .bind(client_request_id)
        .bind(body)
        .bind(stamp)
        .bind(stamp)
        .execute(&mut *conn)
        .await;
        match inserted {
            Ok(_) => Ok(id.to_string()),
            Err(e) => {
                let unique = matches!(&e, sqlx::Error::Database(d) if d.is_unique_violation());
                if !unique {
                    return Err(StoreError::Database(e));
                }
                let existing = sqlx::query_scalar::<_, Option<String>>(
                    "SELECT id FROM issue_comments WHERE issue_id = ? \
                     AND author_user_id = ? AND client_request_id = ?",
                )
                .bind(issue_id.to_string())
                .bind(decided_by_user_id)
                .bind(client_request_id)
                .fetch_optional(&mut *conn)
                .await?
                .flatten()
                .ok_or_else(|| StoreError::Database(e))?;
                Ok(existing)
            }
        }
    }

    /// `comment_on_issue` decision effect executor: mirrors
    /// `execute_decision_assign_effect` (claim-once /
    /// existence / strict-staleness / finish).
    /// Signature: `execute_decision_comment_effect(
    /// decision_id, effect_index, company_id, issue_id, body,
    /// decided_by_user_id, origin_run_id, client_request_id,
    /// expected_updated_at, activity_details)
    /// -> StoreResult<Value>`.
    /// Origin intersection (Phase 16 X1 pin 3, W15-2 positive
    /// predicate): after the existence finish and before
    /// strict staleness, the target must be assigned to
    /// exactly the origin agent, else `failed` /
    /// `deny_decision_intersection` with result `{reason:
    /// "deny_decision_intersection", userReason: null,
    /// originReason: "origin_agent_not_assignee"}` and no
    /// comment inserted. A terminal claim row replays as-is.
    #[allow(clippy::too_many_arguments)]
    pub async fn execute_decision_comment_effect(
        &self,
        decision_id: Uuid,
        effect_index: i64,
        company_id: Uuid,
        issue_id: Uuid,
        body: &str,
        decided_by_user_id: &str,
        origin_run_id: Uuid,
        client_request_id: &str,
        expected_updated_at: Option<&str>,
        activity_details: &Value,
    ) -> StoreResult<Value> {
        let mut tx = self.pool.begin().await?;
        let conn = &mut *tx;
        let decision = sqlx::query(
            "SELECT origin_agent_id, origin_issue_id, chosen_option_id \
             FROM decisions WHERE id = ? AND company_id = ?",
        )
        .bind(decision_id.to_string())
        .bind(company_id.to_string())
        .fetch_optional(&mut *conn)
        .await?
        .ok_or_else(|| StoreError::NotFound(format!("decision {decision_id}")))?;
        let origin_agent = parse_uuid("origin_agent_id", &text(&decision, "origin_agent_id")?)?;
        let origin_issue = parse_uuid("origin_issue_id", &text(&decision, "origin_issue_id")?)?;
        let chosen = opt_text(&decision, "chosen_option_id")?;
        let stamp = fmt_time(now());
        let exec_id = match Self::decision_execution_claim(
            conn,
            decision_id,
            effect_index,
            "comment_on_issue",
            issue_id,
        )
        .await?
        {
            Ok(id) => id,
            Err(terminal) => return Ok(terminal),
        };
        let Some(issue) = Self::decision_effect_issue(conn, company_id, issue_id).await? else {
            let row = Self::decision_effect_finish(
                conn,
                &exec_id,
                "failed",
                Some("invalid_effect_reference"),
                &serde_json::json!({ "reason": "invalid_effect_reference" }),
                company_id,
                decision_id,
                origin_agent,
                origin_issue,
                chosen.as_deref(),
                origin_run_id,
                "comment_on_issue",
                issue_id,
                activity_details,
                &stamp,
            )
            .await?;
            tx.commit().await?;
            return Ok(row);
        };
        // Origin intersection (Phase 16 X1 pin 3): after
        // existence, before strict staleness (upstream order).
        // Positive predicate (W15-2): the target must be
        // assigned to exactly the origin agent.
        if opt_uuid(&issue, "assignee_agent_id")? != Some(origin_agent) {
            let row = Self::decision_effect_finish(
                conn,
                &exec_id,
                "failed",
                Some("deny_decision_intersection"),
                &serde_json::json!({
                    "reason": "deny_decision_intersection",
                    "userReason": Value::Null,
                    "originReason": "origin_agent_not_assignee",
                }),
                company_id,
                decision_id,
                origin_agent,
                origin_issue,
                chosen.as_deref(),
                origin_run_id,
                "comment_on_issue",
                issue_id,
                activity_details,
                &stamp,
            )
            .await?;
            tx.commit().await?;
            return Ok(row);
        }
        if let Some(expected) = expected_updated_at
            && Self::decision_norm_ts(expected)
                != Self::decision_norm_ts(&text(&issue, "updated_at")?)
        {
            let row = Self::decision_effect_finish(
                conn,
                &exec_id,
                "skipped",
                Some("target_changed"),
                &serde_json::json!({ "reason": "target_changed" }),
                company_id,
                decision_id,
                origin_agent,
                origin_issue,
                chosen.as_deref(),
                origin_run_id,
                "comment_on_issue",
                issue_id,
                activity_details,
                &stamp,
            )
            .await?;
            tx.commit().await?;
            return Ok(row);
        }
        let comment_id = Self::decision_effect_insert_comment(
            conn,
            company_id,
            issue_id,
            decided_by_user_id,
            origin_run_id,
            client_request_id,
            body,
            &stamp,
        )
        .await?;
        let row = Self::decision_effect_finish(
            conn,
            &exec_id,
            "executed",
            None,
            &serde_json::json!({ "commentId": comment_id }),
            company_id,
            decision_id,
            origin_agent,
            origin_issue,
            chosen.as_deref(),
            origin_run_id,
            "comment_on_issue",
            issue_id,
            activity_details,
            &stamp,
        )
        .await?;
        tx.commit().await?;
        Ok(row)
    }

    /// `update_issue_status` decision effect executor:
    /// mirrors `execute_decision_comment_effect` (claim-once /
    /// existence / strict-staleness / finish); an unsupported
    /// status is `InvalidData` after the strict check.
    /// Signature: `execute_decision_status_effect(
    /// decision_id, effect_index, company_id, issue_id,
    /// status, comment, decided_by_user_id, origin_run_id,
    /// client_request_id, expected_updated_at,
    /// activity_details) -> StoreResult<Value>`.
    /// Origin intersection (Phase 16 X1 pin 3, W15-2 positive
    /// predicate): after the existence finish and before
    /// strict staleness and the bad-status validation, the
    /// target must be assigned to exactly the origin agent,
    /// else `failed` / `deny_decision_intersection` with
    /// result `{reason: "deny_decision_intersection",
    /// userReason: null, originReason:
    /// "origin_agent_not_assignee"}` and no status change. A
    /// terminal claim row replays as-is.
    #[allow(clippy::too_many_arguments)]
    pub async fn execute_decision_status_effect(
        &self,
        decision_id: Uuid,
        effect_index: i64,
        company_id: Uuid,
        issue_id: Uuid,
        status: &str,
        comment: Option<&str>,
        decided_by_user_id: &str,
        origin_run_id: Uuid,
        client_request_id: &str,
        expected_updated_at: Option<&str>,
        activity_details: &Value,
    ) -> StoreResult<Value> {
        let mut tx = self.pool.begin().await?;
        let conn = &mut *tx;
        let decision = sqlx::query(
            "SELECT origin_agent_id, origin_issue_id, chosen_option_id \
             FROM decisions WHERE id = ? AND company_id = ?",
        )
        .bind(decision_id.to_string())
        .bind(company_id.to_string())
        .fetch_optional(&mut *conn)
        .await?
        .ok_or_else(|| StoreError::NotFound(format!("decision {decision_id}")))?;
        let origin_agent = parse_uuid("origin_agent_id", &text(&decision, "origin_agent_id")?)?;
        let origin_issue = parse_uuid("origin_issue_id", &text(&decision, "origin_issue_id")?)?;
        let chosen = opt_text(&decision, "chosen_option_id")?;
        let stamp = fmt_time(now());
        let exec_id = match Self::decision_execution_claim(
            conn,
            decision_id,
            effect_index,
            "update_issue_status",
            issue_id,
        )
        .await?
        {
            Ok(id) => id,
            Err(terminal) => return Ok(terminal),
        };
        let Some(issue) = Self::decision_effect_issue(conn, company_id, issue_id).await? else {
            let row = Self::decision_effect_finish(
                conn,
                &exec_id,
                "failed",
                Some("invalid_effect_reference"),
                &serde_json::json!({ "reason": "invalid_effect_reference" }),
                company_id,
                decision_id,
                origin_agent,
                origin_issue,
                chosen.as_deref(),
                origin_run_id,
                "update_issue_status",
                issue_id,
                activity_details,
                &stamp,
            )
            .await?;
            tx.commit().await?;
            return Ok(row);
        };
        // Origin intersection (Phase 16 X1 pin 3): after
        // existence, before strict staleness and before the
        // bad-status validation (upstream-consistent: deny
        // precedes apply). Positive predicate (W15-2): the
        // target must be assigned to exactly the origin agent.
        if opt_uuid(&issue, "assignee_agent_id")? != Some(origin_agent) {
            let row = Self::decision_effect_finish(
                conn,
                &exec_id,
                "failed",
                Some("deny_decision_intersection"),
                &serde_json::json!({
                    "reason": "deny_decision_intersection",
                    "userReason": Value::Null,
                    "originReason": "origin_agent_not_assignee",
                }),
                company_id,
                decision_id,
                origin_agent,
                origin_issue,
                chosen.as_deref(),
                origin_run_id,
                "update_issue_status",
                issue_id,
                activity_details,
                &stamp,
            )
            .await?;
            tx.commit().await?;
            return Ok(row);
        }
        if let Some(expected) = expected_updated_at
            && Self::decision_norm_ts(expected)
                != Self::decision_norm_ts(&text(&issue, "updated_at")?)
        {
            let row = Self::decision_effect_finish(
                conn,
                &exec_id,
                "skipped",
                Some("target_changed"),
                &serde_json::json!({ "reason": "target_changed" }),
                company_id,
                decision_id,
                origin_agent,
                origin_issue,
                chosen.as_deref(),
                origin_run_id,
                "update_issue_status",
                issue_id,
                activity_details,
                &stamp,
            )
            .await?;
            tx.commit().await?;
            return Ok(row);
        }
        // Replicates set_issue_status stamp semantics in-tx.
        if !matches!(
            status,
            "backlog" | "todo" | "in_progress" | "in_review" | "done" | "blocked" | "cancelled"
        ) {
            return Err(p10_invalid("status", "unsupported issue status"));
        }
        let completed_at = if status == "done" {
            Some(stamp.as_str())
        } else {
            None
        };
        let cancelled_at = if status == "cancelled" {
            Some(stamp.as_str())
        } else {
            None
        };
        sqlx::query(
            "UPDATE issues SET status = ?, completed_at = ?, cancelled_at = ?, updated_at = ? \
             WHERE id = ? AND company_id = ?",
        )
        .bind(status)
        .bind(completed_at)
        .bind(cancelled_at)
        .bind(&stamp)
        .bind(issue_id.to_string())
        .bind(company_id.to_string())
        .execute(&mut *conn)
        .await?;
        if let Some(text) = comment {
            Self::decision_effect_insert_comment(
                conn,
                company_id,
                issue_id,
                decided_by_user_id,
                origin_run_id,
                client_request_id,
                text,
                &stamp,
            )
            .await?;
        }
        let row = Self::decision_effect_finish(
            conn,
            &exec_id,
            "executed",
            None,
            &serde_json::json!({ "issueId": issue_id.to_string(), "status": status }),
            company_id,
            decision_id,
            origin_agent,
            origin_issue,
            chosen.as_deref(),
            origin_run_id,
            "update_issue_status",
            issue_id,
            activity_details,
            &stamp,
        )
        .await?;
        tx.commit().await?;
        Ok(row)
    }

    /// `assign_issue` effect executor (Phase 12 S6b): mirrors
    /// `execute_decision_status_effect` (claim / existence /
    /// strict-staleness / optional comment / finish). Assignee
    /// validation: exactly one of agent/user (`InvalidData` for
    /// both-set or neither-set, mirroring the status op's bad
    /// status refusal); an agent assignee must exist in the
    /// decision company and a user assignee must be non-empty
    /// (missing agent finishes `failed`/`invalid_effect_reference`).
    /// Signature: `execute_decision_assign_effect(
    /// decision_id, effect_index, company_id, issue_id,
    /// assignee_agent_id, assignee_user_id, comment,
    /// decided_by_user_id, origin_run_id, client_request_id,
    /// expected_updated_at, activity_details)
    /// -> StoreResult<Value>`.
    /// Authority stays board-only + signed-spec (contract D12-4
    /// divergence recorded upstream of this op). Origin
    /// intersection (Phase 16 X1 pin 3, W15-2 positive
    /// predicate): after the existence finish and before
    /// strict staleness / assignee-existence, the target must
    /// be assigned to exactly the origin agent, else
    /// `failed` / `deny_decision_intersection` with result
    /// `{reason: "deny_decision_intersection", userReason:
    /// null, originReason: "origin_agent_not_assignee"}`. The
    /// decider `tasks:assign` half is the server executor's
    /// and runs first (both-fail reports `userReason` only,
    /// X16-9).
    #[allow(clippy::too_many_arguments)]
    pub async fn execute_decision_assign_effect(
        &self,
        decision_id: Uuid,
        effect_index: i64,
        company_id: Uuid,
        issue_id: Uuid,
        assignee_agent_id: Option<Uuid>,
        assignee_user_id: Option<&str>,
        comment: Option<&str>,
        decided_by_user_id: &str,
        origin_run_id: Uuid,
        client_request_id: &str,
        expected_updated_at: Option<&str>,
        activity_details: &Value,
    ) -> StoreResult<Value> {
        if assignee_agent_id.is_some() == assignee_user_id.is_some() {
            return Err(p10_invalid(
                "assignee",
                "exactly one assignee (agent xor user) is required",
            ));
        }
        if let Some(user) = assignee_user_id
            && user.trim().is_empty()
        {
            return Err(p10_invalid("assigneeUserId", "must be non-empty"));
        }
        let mut tx = self.pool.begin().await?;
        let conn = &mut *tx;
        let decision = sqlx::query(
            "SELECT origin_agent_id, origin_issue_id, chosen_option_id \
             FROM decisions WHERE id = ? AND company_id = ?",
        )
        .bind(decision_id.to_string())
        .bind(company_id.to_string())
        .fetch_optional(&mut *conn)
        .await?
        .ok_or_else(|| StoreError::NotFound(format!("decision {decision_id}")))?;
        let origin_agent = parse_uuid("origin_agent_id", &text(&decision, "origin_agent_id")?)?;
        let origin_issue = parse_uuid("origin_issue_id", &text(&decision, "origin_issue_id")?)?;
        let chosen = opt_text(&decision, "chosen_option_id")?;
        let stamp = fmt_time(now());
        let exec_id = match Self::decision_execution_claim(
            conn,
            decision_id,
            effect_index,
            "assign_issue",
            issue_id,
        )
        .await?
        {
            Ok(id) => id,
            Err(terminal) => return Ok(terminal),
        };
        let Some(issue) = Self::decision_effect_issue(conn, company_id, issue_id).await? else {
            let row = Self::decision_effect_finish(
                conn,
                &exec_id,
                "failed",
                Some("invalid_effect_reference"),
                &serde_json::json!({ "reason": "invalid_effect_reference" }),
                company_id,
                decision_id,
                origin_agent,
                origin_issue,
                chosen.as_deref(),
                origin_run_id,
                "assign_issue",
                issue_id,
                activity_details,
                &stamp,
            )
            .await?;
            tx.commit().await?;
            return Ok(row);
        };
        // Origin intersection (Phase 16 X1 pin 3): after
        // existence, before strict staleness and before
        // assignee-existence. Positive predicate (W15-2): the
        // target must be assigned to exactly the origin agent
        // at decide time. The decider `tasks:assign` half is
        // the server executor's, evaluated first, so a
        // both-halves failure reports `userReason` only
        // (recorded divergence, X16-9).
        if opt_uuid(&issue, "assignee_agent_id")? != Some(origin_agent) {
            let row = Self::decision_effect_finish(
                conn,
                &exec_id,
                "failed",
                Some("deny_decision_intersection"),
                &serde_json::json!({
                    "reason": "deny_decision_intersection",
                    "userReason": Value::Null,
                    "originReason": "origin_agent_not_assignee",
                }),
                company_id,
                decision_id,
                origin_agent,
                origin_issue,
                chosen.as_deref(),
                origin_run_id,
                "assign_issue",
                issue_id,
                activity_details,
                &stamp,
            )
            .await?;
            tx.commit().await?;
            return Ok(row);
        }
        if let Some(expected) = expected_updated_at
            && Self::decision_norm_ts(expected)
                != Self::decision_norm_ts(&text(&issue, "updated_at")?)
        {
            let row = Self::decision_effect_finish(
                conn,
                &exec_id,
                "skipped",
                Some("target_changed"),
                &serde_json::json!({ "reason": "target_changed" }),
                company_id,
                decision_id,
                origin_agent,
                origin_issue,
                chosen.as_deref(),
                origin_run_id,
                "assign_issue",
                issue_id,
                activity_details,
                &stamp,
            )
            .await?;
            tx.commit().await?;
            return Ok(row);
        }
        if let Some(agent) = assignee_agent_id {
            let agent_row = sqlx::query("SELECT id FROM agents WHERE id = ? AND company_id = ?")
                .bind(agent.to_string())
                .bind(company_id.to_string())
                .fetch_optional(&mut *conn)
                .await?;
            if agent_row.is_none() {
                let row = Self::decision_effect_finish(
                    conn,
                    &exec_id,
                    "failed",
                    Some("invalid_effect_reference"),
                    &serde_json::json!({ "reason": "invalid_effect_reference" }),
                    company_id,
                    decision_id,
                    origin_agent,
                    origin_issue,
                    chosen.as_deref(),
                    origin_run_id,
                    "assign_issue",
                    issue_id,
                    activity_details,
                    &stamp,
                )
                .await?;
                tx.commit().await?;
                return Ok(row);
            }
        }
        sqlx::query(
            "UPDATE issues SET assignee_agent_id = ?, assignee_user_id = ?, updated_at = ? \
             WHERE id = ? AND company_id = ?",
        )
        .bind(assignee_agent_id.map(|u| u.to_string()))
        .bind(assignee_user_id)
        .bind(&stamp)
        .bind(issue_id.to_string())
        .bind(company_id.to_string())
        .execute(&mut *conn)
        .await?;
        if let Some(text) = comment {
            Self::decision_effect_insert_comment(
                conn,
                company_id,
                issue_id,
                decided_by_user_id,
                origin_run_id,
                client_request_id,
                text,
                &stamp,
            )
            .await?;
        }
        let row = Self::decision_effect_finish(
            conn,
            &exec_id,
            "executed",
            None,
            &serde_json::json!({
                "issueId": issue_id.to_string(),
                "assigneeAgentId": assignee_agent_id.map(|u| u.to_string()),
                "assigneeUserId": assignee_user_id,
            }),
            company_id,
            decision_id,
            origin_agent,
            origin_issue,
            chosen.as_deref(),
            origin_run_id,
            "assign_issue",
            issue_id,
            activity_details,
            &stamp,
        )
        .await?;
        tx.commit().await?;
        Ok(row)
    }

    pub async fn record_deferred_decision_effect(
        &self,
        decision_id: Uuid,
        effect_index: i64,
        effect_type: &str,
        target_issue_id: Uuid,
        activity_details: &Value,
    ) -> StoreResult<Value> {
        let mut tx = self.pool.begin().await?;
        let conn = &mut *tx;
        let decision = sqlx::query(
            "SELECT company_id, origin_agent_id, origin_issue_id, origin_run_id, \
             chosen_option_id FROM decisions WHERE id = ?",
        )
        .bind(decision_id.to_string())
        .fetch_optional(&mut *conn)
        .await?
        .ok_or_else(|| StoreError::NotFound(format!("decision {decision_id}")))?;
        let company_id = parse_uuid("company_id", &text(&decision, "company_id")?)?;
        let origin_agent = parse_uuid("origin_agent_id", &text(&decision, "origin_agent_id")?)?;
        let origin_issue = parse_uuid("origin_issue_id", &text(&decision, "origin_issue_id")?)?;
        let origin_run = parse_uuid("origin_run_id", &text(&decision, "origin_run_id")?)?;
        let chosen = opt_text(&decision, "chosen_option_id")?;
        let stamp = fmt_time(now());
        let exec_id = match Self::decision_execution_claim(
            conn,
            decision_id,
            effect_index,
            effect_type,
            target_issue_id,
        )
        .await?
        {
            Ok(id) => id,
            Err(terminal) => return Ok(terminal),
        };
        let row = Self::decision_effect_finish(
            conn,
            &exec_id,
            "failed",
            Some("deferred_effect_type"),
            &serde_json::json!({
                "reason": "deferred_effect_type",
                "effectType": effect_type,
            }),
            company_id,
            decision_id,
            origin_agent,
            origin_issue,
            chosen.as_deref(),
            origin_run,
            effect_type,
            target_issue_id,
            activity_details,
            &stamp,
        )
        .await?;
        tx.commit().await?;
        Ok(row)
    }

    /// Claim-once `failed` finish with a caller-chosen error +
    /// result (GAP-FIX): the executor's deny half of decision
    /// origin intersection (`deny_decision_intersection` when
    /// the decider lacks `tasks:assign` for an assignee-bearing
    /// `create_issue`/`assign_issue` effect). Mirrors
    /// `record_deferred_decision_effect`'s claim discipline: a
    /// terminal row replays as-is, so a denied effect is never
    /// re-executed and never creates its payload.
    pub async fn record_denied_decision_effect(
        &self,
        decision_id: Uuid,
        effect_index: i64,
        effect_type: &str,
        target_issue_id: Uuid,
        error: &str,
        result: &Value,
        activity_details: &Value,
    ) -> StoreResult<Value> {
        let mut tx = self.pool.begin().await?;
        let conn = &mut *tx;
        let decision = sqlx::query(
            "SELECT company_id, origin_agent_id, origin_issue_id, origin_run_id, \
             chosen_option_id FROM decisions WHERE id = ?",
        )
        .bind(decision_id.to_string())
        .fetch_optional(&mut *conn)
        .await?
        .ok_or_else(|| StoreError::NotFound(format!("decision {decision_id}")))?;
        let company_id = parse_uuid("company_id", &text(&decision, "company_id")?)?;
        let origin_agent = parse_uuid("origin_agent_id", &text(&decision, "origin_agent_id")?)?;
        let origin_issue = parse_uuid("origin_issue_id", &text(&decision, "origin_issue_id")?)?;
        let origin_run = parse_uuid("origin_run_id", &text(&decision, "origin_run_id")?)?;
        let chosen = opt_text(&decision, "chosen_option_id")?;
        let stamp = fmt_time(now());
        let exec_id = match Self::decision_execution_claim(
            conn,
            decision_id,
            effect_index,
            effect_type,
            target_issue_id,
        )
        .await?
        {
            Ok(id) => id,
            Err(terminal) => return Ok(terminal),
        };
        let row = Self::decision_effect_finish(
            conn,
            &exec_id,
            "failed",
            Some(error),
            result,
            company_id,
            decision_id,
            origin_agent,
            origin_issue,
            chosen.as_deref(),
            origin_run,
            effect_type,
            target_issue_id,
            activity_details,
            &stamp,
        )
        .await?;
        tx.commit().await?;
        Ok(row)
    }

    pub async fn list_decision_effect_executions(
        &self,
        decision_id: Uuid,
    ) -> StoreResult<Vec<Value>> {
        let rows = sqlx::query(
            "SELECT id,decision_id,effect_index,effect_type,target_issue_id,status,result_json,error,activity_log_id,executed_at FROM decision_effect_executions WHERE decision_id = ? \
             ORDER BY effect_index ASC",
        )
        .bind(decision_id.to_string())
        .fetch_all(&self.pool)
        .await?;
        rows.iter().map(decision_execution_from).collect()
    }

    pub async fn settle_decision_execution(
        &self,
        decision_id: Uuid,
        execution_status: &str,
        metadata: &Value,
    ) -> StoreResult<Value> {
        if !matches!(execution_status, "succeeded" | "partial" | "failed") {
            return Err(p10_invalid(
                "executionStatus",
                "must be succeeded, partial, or failed",
            ));
        }
        // CAS `running -> settled`; provided metadata merges into
        // the stored document (claim extras such as
        // `continuationPending` survive a settle that carries
        // only its own keys). Missing decision -> NotFound;
        // not-running -> Conflict.
        let current = self.get_decision(decision_id).await?;
        let mut base = current
            .get("metadata")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        if let Some(extra) = metadata.as_object() {
            for (key, value) in extra {
                base.insert(key.clone(), value.clone());
            }
        }
        let merged = Value::Object(base);
        let stamp = fmt_time(now());
        let result = sqlx::query(
            "UPDATE decisions SET execution_status = ?, metadata_json = ?, updated_at = ? \
             WHERE id = ? AND execution_status = 'running'",
        )
        .bind(execution_status)
        .bind(p10_encode(&merged)?)
        .bind(&stamp)
        .bind(decision_id.to_string())
        .execute(&self.pool)
        .await?;
        if result.rows_affected() != 1 {
            return Err(StoreError::Conflict(
                "decision execution is not running".to_owned(),
            ));
        }
        self.get_decision(decision_id).await
    }

    pub async fn mark_decision_continuation_delivered(
        &self,
        decision_id: Uuid,
        delivered_at_rfc3339: &str,
    ) -> StoreResult<bool> {
        let current = self.get_decision(decision_id).await?;
        let mut metadata = current
            .get("metadata")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        if metadata.get("continuationPending") != Some(&Value::Bool(true)) {
            return Ok(false);
        }
        metadata.insert("continuationPending".to_owned(), Value::Bool(false));
        metadata.insert(
            "continuationDeliveredAt".to_owned(),
            Value::String(fmt_time(parse_time("delivered_at", delivered_at_rfc3339)?)),
        );
        let stamp = fmt_time(now());
        let result =
            sqlx::query("UPDATE decisions SET metadata_json = ?, updated_at = ? WHERE id = ?")
                .bind(p10_encode(&Value::Object(metadata))?)
                .bind(&stamp)
                .bind(decision_id.to_string())
                .execute(&self.pool)
                .await?;
        Ok(result.rows_affected() > 0)
    }

    pub async fn decision_stats(
        &self,
        company_id: Uuid,
        origin_agent_id: Option<Uuid>,
        since: Option<&str>,
    ) -> StoreResult<Value> {
        let since_stamp = match since {
            Some(v) => Some(fmt_time(parse_time("since", v)?)),
            None => None,
        };
        let rows = sqlx::query(
            "SELECT rule_key AS rule_key, status AS status, chosen_option_id AS chosen, \
             COALESCE(json_extract(metadata_json, '$.dismissed'), 0) AS dismissed, \
             COUNT(*) AS n FROM decisions \
             WHERE company_id = ? AND (? IS NULL OR origin_agent_id = ?) \
             AND (? IS NULL OR created_at >= ?) \
             GROUP BY rule_key, status, chosen_option_id, dismissed",
        )
        .bind(company_id.to_string())
        .bind(origin_agent_id.map(|u| u.to_string()))
        .bind(origin_agent_id.map(|u| u.to_string()))
        .bind(&since_stamp)
        .bind(&since_stamp)
        .fetch_all(&self.pool)
        .await?;
        #[derive(Default)]
        struct Group {
            proposed: i64,
            accepted: i64,
            rejected: i64,
            expired: i64,
            chosen: std::collections::BTreeMap<String, i64>,
        }
        let mut totals = Group::default();
        let mut groups: std::collections::BTreeMap<Option<String>, Group> =
            std::collections::BTreeMap::new();
        for row in &rows {
            let value = int(row, "n")?;
            let rule_key = opt_text(row, "rule_key")?;
            let status_text = text(row, "status")?;
            let chosen = opt_text(row, "chosen")?;
            let dismissed = int(row, "dismissed")? != 0;
            let group = groups.entry(rule_key).or_default();
            totals.proposed += value;
            group.proposed += value;
            if status_text == "expired" {
                totals.expired += value;
                group.expired += value;
                continue;
            }
            if status_text != "decided" {
                continue;
            }
            let rejected = chosen.as_deref() == Some("dismissed") || dismissed;
            if rejected {
                totals.rejected += value;
                group.rejected += value;
                continue;
            }
            totals.accepted += value;
            group.accepted += value;
            if let Some(option_id) = chosen {
                *group.chosen.entry(option_id).or_insert(0) += value;
            }
        }
        let mut group_rows: Vec<Value> = groups
            .into_iter()
            .map(|(rule_key, group)| {
                let mut chosen_options: Vec<Value> = group
                    .chosen
                    .iter()
                    .map(|(option_id, count)| {
                        serde_json::json!({ "optionId": option_id, "count": count })
                    })
                    .collect();
                chosen_options.sort_by(|a, b| {
                    let ca = a.get("count").and_then(Value::as_i64).unwrap_or(0);
                    let cb = b.get("count").and_then(Value::as_i64).unwrap_or(0);
                    cb.cmp(&ca).then_with(|| {
                        a.get("optionId")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .cmp(
                                b.get("optionId")
                                    .and_then(Value::as_str)
                                    .unwrap_or_default(),
                            )
                    })
                });
                serde_json::json!({
                    "ruleKey": rule_key,
                    "proposed": group.proposed,
                    "accepted": group.accepted,
                    "rejected": group.rejected,
                    "expired": group.expired,
                    "chosenOptions": chosen_options,
                })
            })
            .collect();
        group_rows.sort_by(|a, b| {
            let ka = a.get("ruleKey").cloned().unwrap_or(Value::Null);
            let kb = b.get("ruleKey").cloned().unwrap_or(Value::Null);
            match (&ka, &kb) {
                (Value::Null, Value::Null) => std::cmp::Ordering::Equal,
                (Value::Null, _) => std::cmp::Ordering::Greater,
                (_, Value::Null) => std::cmp::Ordering::Less,
                _ => ka
                    .as_str()
                    .unwrap_or_default()
                    .cmp(kb.as_str().unwrap_or_default()),
            }
        });
        Ok(serde_json::json!({
            "groupBy": "ruleKey",
            "filters": {
                "originAgentId": origin_agent_id.map(|u| u.to_string()),
                "since": since_stamp,
            },
            "totals": {
                "proposed": totals.proposed,
                "accepted": totals.accepted,
                "rejected": totals.rejected,
                "expired": totals.expired,
            },
            "groups": group_rows,
        }))
    }
    // -- cases bounded core (Phase 10 S3, migration 0025)------------

    async fn case_row_in_company(
        &self,
        company_id: Uuid,
        case_id: Uuid,
    ) -> StoreResult<sqlx::any::AnyRow> {
        sqlx::query("SELECT id,company_id,project_id,case_number,identifier,case_type,key,title,summary,status,fields_json,parent_case_id,created_by_agent_id,created_by_user_id,completed_at,created_at,updated_at FROM cases WHERE id = ? AND company_id = ?")
            .bind(case_id.to_string())
            .bind(company_id.to_string())
            .fetch_optional(&self.pool)
            .await?
            .ok_or_else(|| StoreError::NotFound(format!("case {case_id}")))
    }

    fn case_completed_at(status: &str, previous: Option<String>, stamp: &str) -> Option<String> {
        if status == "done" || status == "cancelled" {
            Some(previous.unwrap_or_else(|| stamp.to_owned()))
        } else {
            None
        }
    }

    pub async fn create_case_upsert(
        &self,
        company_id: Uuid,
        input: &Value,
    ) -> StoreResult<(Value, bool)> {
        if !input.is_object() {
            return Err(p10_invalid("case", "must be a JSON object"));
        }
        let case_type = p10_req_str(input, "caseType")?;
        let key = p10_str(input, "key")?.map(str::to_owned);
        let title = p10_req_str(input, "title")?;
        let summary = p10_str(input, "summary")?.map(str::to_owned);
        let status_in = p10_str(input, "status")?.map(str::to_owned);
        if let Some(s) = &status_in
            && !matches!(
                s.as_str(),
                "draft" | "in_progress" | "in_review" | "approved" | "done" | "cancelled"
            )
        {
            return Err(p10_invalid("status", "unsupported case status"));
        }
        let project_id = p10_uuid(input, "projectId")?;
        let parent_case_id = p10_uuid(input, "parentCaseId")?;
        let fields = match input.get("fields") {
            None | Some(Value::Null) => None,
            Some(v @ Value::Object(_)) => Some(v.clone()),
            Some(_) => return Err(p10_invalid("fields", "must be an object")),
        };
        let created_by_agent_id = p10_uuid(input, "createdByAgentId")?;
        let created_by_user_id = p10_str(input, "createdByUserId")?.map(str::to_owned);
        let actor_type: &str = if created_by_agent_id.is_some() {
            "agent"
        } else if created_by_user_id.is_some() {
            "user"
        } else {
            "system"
        };
        if let Some(pid) = project_id {
            self.finance_belongs_to_company("projects", "Project", Some(pid), company_id)
                .await?;
        }
        // Read the prefix before BEGIN: the in-memory pool has one
        // connection, so a pool query inside the tx would deadlock.
        let company = self.get_company(company_id).await?;
        let mut tx = self.pool.begin().await?;
        let existing = sqlx::query(
            "SELECT id,company_id,project_id,case_number,identifier,case_type,key,title,summary,status,fields_json,parent_case_id,created_by_agent_id,created_by_user_id,completed_at,created_at,updated_at FROM cases WHERE company_id = ? AND case_type = ? \
             AND ((key = ? AND ? IS NOT NULL) OR (key IS NULL AND ? IS NULL))",
        )
        .bind(company_id.to_string())
        .bind(&case_type)
        .bind(&key)
        .bind(&key)
        .bind(&key)
        .fetch_optional(&mut *tx)
        .await?;
        let stamp = fmt_time(now());
        if let Some(row) = existing {
            let status = status_in
                .clone()
                .unwrap_or_else(|| text(&row, "status").unwrap_or_else(|_| "draft".to_owned()));
            let completed_at =
                Self::case_completed_at(&status, opt_text(&row, "completed_at")?, &stamp);
            let new_project = project_id.or(opt_uuid(&row, "project_id")?);
            if let Some(pid) = project_id {
                // project checked above against the pool.
                let _ = pid;
            }
            let new_summary = summary.or(opt_text(&row, "summary")?);
            let new_parent = parent_case_id.or(opt_uuid(&row, "parent_case_id")?);
            let new_fields = fields.clone().unwrap_or_else(|| {
                json_text(&row, "fields_json").unwrap_or_else(|_| serde_json::json!({}))
            });
            sqlx::query(
                "UPDATE cases SET project_id = ?, title = ?, summary = ?, status = ?, \
                 fields_json = ?, parent_case_id = ?, completed_at = ?, updated_at = ? \
                 WHERE id = ?",
            )
            .bind(new_project.map(|u| u.to_string()))
            .bind(&title)
            .bind(&new_summary)
            .bind(&status)
            .bind(p10_encode(&new_fields)?)
            .bind(new_parent.map(|u| u.to_string()))
            .bind(&completed_at)
            .bind(&stamp)
            .bind(text(&row, "id")?)
            .execute(&mut *tx)
            .await?;
            sqlx::query(
                "INSERT INTO case_events (id, company_id, case_id, kind, actor_type, \
                 actor_user_id, actor_agent_id, run_id, payload_json, created_at, updated_at) \
                 VALUES (?, ?, ?, 'updated', ?, ?, ?, NULL, ?, ?, ?)",
            )
            .bind(new_id().to_string())
            .bind(company_id.to_string())
            .bind(text(&row, "id")?)
            .bind(actor_type)
            .bind(&created_by_user_id)
            .bind(created_by_agent_id.map(|u| u.to_string()))
            .bind(p10_encode(&serde_json::json!({ "upsert": true }))?)
            .bind(&stamp)
            .bind(&stamp)
            .execute(&mut *tx)
            .await?;
            if let Some(pid) = project_id {
                sqlx::query(
                    "INSERT INTO case_access_sources (id, company_id, case_id, source_kind, \
                     source_id, created_at) VALUES (?, ?, ?, 'project', ?, ?) \
                     ON CONFLICT (case_id, source_kind, source_id) DO NOTHING",
                )
                .bind(new_id().to_string())
                .bind(company_id.to_string())
                .bind(text(&row, "id")?)
                .bind(pid.to_string())
                .bind(&stamp)
                .execute(&mut *tx)
                .await?;
            }
            tx.commit().await?;
            let case_id = parse_uuid("id", &text(&row, "id")?)?;
            let fresh = self.case_row_in_company(company_id, case_id).await?;
            return Ok((case_from(&fresh)?, false));
        }
        // Create path with identity retry (contract: UNIQUE
        // arbiters + retry inside tx). Prefix read pre-BEGIN above.
        let prefix = company.issue_prefix.to_uppercase();
        let status = status_in.unwrap_or_else(|| "draft".to_owned());
        let completed_at = Self::case_completed_at(&status, None, &stamp);
        let fields_value = fields.unwrap_or_else(|| serde_json::json!({}));
        let mut inserted_id: Option<Uuid> = None;
        let mut last_error: Option<sqlx::Error> = None;
        for _attempt in 0..8 {
            let number_row = sqlx::query(
                "SELECT COALESCE(MAX(case_number), 0) AS n FROM cases WHERE company_id = ?",
            )
            .bind(company_id.to_string())
            .fetch_one(&mut *tx)
            .await?;
            let case_number = int(&number_row, "n")? + 1;
            let identifier = format!("{prefix}-C{case_number}");
            let id = new_id();
            let result = sqlx::query(
                "INSERT INTO cases (id, company_id, project_id, case_number, identifier, \
                 case_type, key, title, summary, status, fields_json, parent_case_id, \
                 created_by_agent_id, created_by_user_id, completed_at, created_at, updated_at) \
                 VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
            )
            .bind(id.to_string())
            .bind(company_id.to_string())
            .bind(project_id.map(|u| u.to_string()))
            .bind(case_number)
            .bind(&identifier)
            .bind(&case_type)
            .bind(&key)
            .bind(&title)
            .bind(&summary)
            .bind(&status)
            .bind(p10_encode(&fields_value)?)
            .bind(parent_case_id.map(|u| u.to_string()))
            .bind(created_by_agent_id.map(|u| u.to_string()))
            .bind(&created_by_user_id)
            .bind(&completed_at)
            .bind(&stamp)
            .bind(&stamp)
            .execute(&mut *tx)
            .await;
            match result {
                Ok(_) => {
                    inserted_id = Some(id);
                    break;
                }
                Err(e) => {
                    let unique = matches!(&e, sqlx::Error::Database(d) if d.is_unique_violation());
                    if !unique {
                        tx.rollback().await.ok();
                        return Err(constraint_conflict(
                            e,
                            "case reference does not exist".to_owned(),
                        ));
                    }
                    last_error = Some(e);
                }
            }
        }
        let Some(case_id) = inserted_id else {
            tx.rollback().await.ok();
            return Err(match last_error {
                Some(e) => constraint_conflict(e, "case identity conflict".to_owned()),
                None => StoreError::Conflict("case identity conflict".to_owned()),
            });
        };
        sqlx::query(
            "INSERT INTO case_events (id, company_id, case_id, kind, actor_type, \
             actor_user_id, actor_agent_id, run_id, payload_json, created_at, updated_at) \
             VALUES (?, ?, ?, 'created', ?, ?, ?, NULL, ?, ?, ?)",
        )
        .bind(new_id().to_string())
        .bind(company_id.to_string())
        .bind(case_id.to_string())
        .bind(actor_type)
        .bind(&created_by_user_id)
        .bind(created_by_agent_id.map(|u| u.to_string()))
        .bind(p10_encode(
            &serde_json::json!({ "caseType": case_type, "key": key }),
        )?)
        .bind(&stamp)
        .bind(&stamp)
        .execute(&mut *tx)
        .await?;
        if let Some(pid) = project_id {
            sqlx::query(
                "INSERT INTO case_access_sources (id, company_id, case_id, source_kind, \
                 source_id, created_at) VALUES (?, ?, ?, 'project', ?, ?) \
                 ON CONFLICT (case_id, source_kind, source_id) DO NOTHING",
            )
            .bind(new_id().to_string())
            .bind(company_id.to_string())
            .bind(case_id.to_string())
            .bind(pid.to_string())
            .bind(&stamp)
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        let fresh = self.case_row_in_company(company_id, case_id).await?;
        Ok((case_from(&fresh)?, true))
    }

    pub async fn list_cases(
        &self,
        company_id: Uuid,
        filters: &Value,
        limit: i64,
        offset: i64,
    ) -> StoreResult<Vec<Value>> {
        for unsupported in ["includeAncestors", "groupBy"] {
            if filters.get(unsupported).is_some_and(|v| !v.is_null()) {
                return Err(p10_invalid(
                    unsupported,
                    "case filter is deferred loud (no substrate)",
                ));
            }
        }
        // Label filter (Phase 11 S2.2): `labelId ?? label` keyed
        // via case_labels; unknown label id yields an empty list.
        let label_id = p10_uuid(filters, "labelId")?.or(p10_uuid(filters, "label")?);
        let case_type = p10_str(filters, "caseType")?
            .or(p10_str(filters, "type")?)
            .map(str::to_owned);
        let status = p10_str(filters, "status")?.map(str::to_owned);
        let project_id = p10_uuid(filters, "projectId")?;
        let parent_case_id = p10_uuid(filters, "parentCaseId")?;
        let q = p10_str(filters, "q")?.map(str::to_owned);
        let pattern = q.map(|raw| {
            let escaped = raw
                .replace('\\', "\\\\")
                .replace('%', "\\%")
                .replace('_', "\\_");
            format!("%{}%", escaped.to_lowercase())
        });
        let sort = p10_str(filters, "sort")?.unwrap_or("updated");
        let order = match sort {
            "created" => "ORDER BY created_at DESC, id DESC",
            "title" => "ORDER BY lower(title) ASC, id ASC",
            "updated" => "ORDER BY updated_at DESC, id DESC",
            other => {
                return Err(p10_invalid(
                    "sort",
                    format!("unsupported case sort {other}"),
                ));
            }
        };
        let limit = if limit <= 0 { 100 } else { limit };
        let offset = offset.max(0);
        let sql = format!(
            "SELECT id,company_id,project_id,case_number,identifier,case_type,key,title,summary,status,fields_json,parent_case_id,created_by_agent_id,created_by_user_id,completed_at,created_at,updated_at FROM cases WHERE company_id = ? \
             AND (? IS NULL OR case_type = ?) \
             AND (? IS NULL OR status = ?) \
             AND (? IS NULL OR project_id = ?) \
             AND (? IS NULL OR parent_case_id = ?) \
             AND (? IS NULL OR lower(title) LIKE ? ESCAPE '\\' \
                  OR lower(COALESCE(summary, '')) LIKE ? ESCAPE '\\' \
                  OR lower(identifier) LIKE ? ESCAPE '\\') \
             AND (? IS NULL OR EXISTS (SELECT 1 FROM case_labels cl \
                  WHERE cl.company_id = ? AND cl.case_id = cases.id AND cl.label_id = ?)) \
             {order} LIMIT ? OFFSET ?"
        );
        // `order` is an internal match literal above (sort key
        // validated), never user input; AssertSqlSafe records
        // that audit at the call site.
        let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(company_id.to_string())
            .bind(case_type.clone())
            .bind(&case_type)
            .bind(&status)
            .bind(&status)
            .bind(project_id.map(|u| u.to_string()))
            .bind(project_id.map(|u| u.to_string()))
            .bind(parent_case_id.map(|u| u.to_string()))
            .bind(parent_case_id.map(|u| u.to_string()))
            .bind(&pattern)
            .bind(&pattern)
            .bind(&pattern)
            .bind(&pattern)
            .bind(label_id.map(|u| u.to_string()))
            .bind(company_id.to_string())
            .bind(label_id.map(|u| u.to_string()))
            .bind(limit)
            .bind(offset)
            .fetch_all(&self.pool)
            .await?;
        rows.iter().map(case_from).collect()
    }

    pub async fn list_case_types(&self, company_id: Uuid) -> StoreResult<Vec<String>> {
        let rows = sqlx::query(
            "SELECT DISTINCT case_type AS t FROM cases WHERE company_id = ? ORDER BY t ASC",
        )
        .bind(company_id.to_string())
        .fetch_all(&self.pool)
        .await?;
        rows.iter().map(|row| text(row, "t")).collect()
    }

    pub async fn get_case_by_ref(
        &self,
        company_id: Uuid,
        case_ref: &str,
    ) -> StoreResult<Option<Value>> {
        if let Ok(case_uuid) = Uuid::parse_str(case_ref) {
            let row = sqlx::query("SELECT id,company_id,project_id,case_number,identifier,case_type,key,title,summary,status,fields_json,parent_case_id,created_by_agent_id,created_by_user_id,completed_at,created_at,updated_at FROM cases WHERE id = ? AND company_id = ?")
                .bind(case_uuid.to_string())
                .bind(company_id.to_string())
                .fetch_optional(&self.pool)
                .await?;
            if let Some(row) = row {
                return Ok(Some(case_from(&row)?));
            }
        }
        let row = sqlx::query(
            "SELECT id,company_id,project_id,case_number,identifier,case_type,key,title,summary,status,fields_json,parent_case_id,created_by_agent_id,created_by_user_id,completed_at,created_at,updated_at FROM cases WHERE company_id = ? AND lower(identifier) = lower(?) \
             ORDER BY created_at ASC, id ASC",
        )
        .bind(company_id.to_string())
        .bind(case_ref)
        .fetch_optional(&self.pool)
        .await?;
        match row {
            Some(row) => Ok(Some(case_from(&row)?)),
            None => Ok(None),
        }
    }

    pub async fn patch_case(
        &self,
        company_id: Uuid,
        case_id: Uuid,
        set: &Value,
    ) -> StoreResult<Value> {
        let row = self.case_row_in_company(company_id, case_id).await?;
        let has = |key: &str| set.get(key).is_some();
        let project_id = if has("projectId") {
            p10_uuid(set, "projectId")?
        } else {
            opt_uuid(&row, "project_id")?
        };
        if has("projectId")
            && let Some(pid) = project_id
        {
            self.finance_belongs_to_company("projects", "Project", Some(pid), company_id)
                .await?;
        }
        let title = if has("title") {
            match p10_str(set, "title")? {
                Some(t) => t.to_owned(),
                None => return Err(p10_invalid("title", "must not be null")),
            }
        } else {
            text(&row, "title")?
        };
        let summary = if has("summary") {
            p10_str(set, "summary")?.map(str::to_owned)
        } else {
            opt_text(&row, "summary")?
        };
        let current_status = text(&row, "status")?;
        let status = if has("status") {
            match p10_str(set, "status")? {
                Some(s)
                    if matches!(
                        s,
                        "draft" | "in_progress" | "in_review" | "approved" | "done" | "cancelled"
                    ) =>
                {
                    s.to_owned()
                }
                Some(_) => return Err(p10_invalid("status", "unsupported case status")),
                None => return Err(p10_invalid("status", "must not be null")),
            }
        } else {
            current_status.clone()
        };
        let fields = if has("fields") {
            match set.get("fields") {
                Some(v @ Value::Object(_)) => v.clone(),
                _ => return Err(p10_invalid("fields", "must be an object")),
            }
        } else {
            json_text(&row, "fields_json")?
        };
        let parent_case_id = if has("parentCaseId") {
            p10_uuid(set, "parentCaseId")?
        } else {
            opt_uuid(&row, "parent_case_id")?
        };
        // Label set (Phase 11 S2.2): `labelIds` wins over
        // `labels`; entries must be UUID strings (handler also
        // validates). Belong-check + swap run inside the patch tx.
        let desired_labels: Option<Vec<Uuid>> = if has("labelIds") || has("labels") {
            let raw = if has("labelIds") {
                set.get("labelIds")
            } else {
                set.get("labels")
            };
            match raw {
                Some(Value::Array(items)) => {
                    let mut ids: Vec<Uuid> = Vec::new();
                    for item in items {
                        let parsed = item
                            .as_str()
                            .and_then(|s| Uuid::parse_str(s).ok())
                            .ok_or_else(|| {
                                p10_invalid("labelIds", "each label id must be a UUID string")
                            })?;
                        if !ids.contains(&parsed) {
                            ids.push(parsed);
                        }
                    }
                    Some(ids)
                }
                _ => {
                    return Err(p10_invalid("labelIds", "must be an array of UUID strings"));
                }
            }
        } else {
            None
        };
        let stamp = fmt_time(now());
        let completed_at = if has("status") {
            Self::case_completed_at(&status, opt_text(&row, "completed_at")?, &stamp)
        } else {
            opt_text(&row, "completed_at")?
        };
        let mut tx = self.pool.begin().await?;
        if let Some(desired) = &desired_labels {
            for label_id in desired {
                let exists = sqlx::query_scalar::<_, i64>(
                    "SELECT 1 FROM labels WHERE id = ? AND company_id = ?",
                )
                .bind(label_id.to_string())
                .bind(company_id.to_string())
                .fetch_optional(&mut *tx)
                .await?;
                if exists.is_none() {
                    return Err(p10_invalid(
                        "labels",
                        "One or more labels do not belong to company",
                    ));
                }
            }
        }
        sqlx::query(
            "UPDATE cases SET project_id = ?, title = ?, summary = ?, status = ?, \
             fields_json = ?, parent_case_id = ?, completed_at = ?, updated_at = ? \
             WHERE id = ? AND company_id = ?",
        )
        .bind(project_id.map(|u| u.to_string()))
        .bind(&title)
        .bind(&summary)
        .bind(&status)
        .bind(p10_encode(&fields)?)
        .bind(parent_case_id.map(|u| u.to_string()))
        .bind(&completed_at)
        .bind(&stamp)
        .bind(case_id.to_string())
        .bind(company_id.to_string())
        .execute(&mut *tx)
        .await?;
        // Event kinds (contract S3.3): status_changed when the
        // status actually changes, fields_changed when fields are
        // in the set, else updated. Actor keys ride along in
        // `set` when the handler supplies them.
        let actor_type = p10_str(set, "actorType")?.unwrap_or("system");
        let actor_agent_id = p10_uuid(set, "actorAgentId")?;
        let actor_user_id = p10_str(set, "actorUserId")?.map(str::to_owned);
        // Label swap before the main event (upstream order):
        // removals then additions, each with its own event.
        if let Some(desired) = &desired_labels {
            let current_rows = sqlx::query(
                "SELECT label_id FROM case_labels WHERE company_id = ? AND case_id = ? \
                 ORDER BY label_id ASC",
            )
            .bind(company_id.to_string())
            .bind(case_id.to_string())
            .fetch_all(&mut *tx)
            .await?;
            let mut current_ids: Vec<Uuid> = Vec::new();
            for crow in &current_rows {
                if let Some(id) = opt_uuid(crow, "label_id")? {
                    current_ids.push(id);
                }
            }
            for removed in current_ids.iter().filter(|id| !desired.contains(id)) {
                sqlx::query(
                    "DELETE FROM case_labels WHERE company_id = ? AND case_id = ? AND label_id = ?",
                )
                .bind(company_id.to_string())
                .bind(case_id.to_string())
                .bind(removed.to_string())
                .execute(&mut *tx)
                .await?;
                sqlx::query(
                    "INSERT INTO case_events (id, company_id, case_id, kind, actor_type, \
                     actor_user_id, actor_agent_id, run_id, payload_json, created_at, updated_at) \
                     VALUES (?, ?, ?, 'label_removed', ?, ?, ?, NULL, ?, ?, ?)",
                )
                .bind(new_id().to_string())
                .bind(company_id.to_string())
                .bind(case_id.to_string())
                .bind(actor_type)
                .bind(&actor_user_id)
                .bind(actor_agent_id.map(|u| u.to_string()))
                .bind(p10_encode(
                    &serde_json::json!({ "labelId": removed.to_string() }),
                )?)
                .bind(&stamp)
                .bind(&stamp)
                .execute(&mut *tx)
                .await?;
            }
            for added in desired.iter().filter(|id| !current_ids.contains(id)) {
                sqlx::query(
                    "INSERT INTO case_labels (id, company_id, case_id, label_id, created_at, updated_at) \
                     VALUES (?, ?, ?, ?, ?, ?) ON CONFLICT (case_id, label_id) DO NOTHING",
                )
                .bind(new_id().to_string())
                .bind(company_id.to_string())
                .bind(case_id.to_string())
                .bind(added.to_string())
                .bind(&stamp)
                .bind(&stamp)
                .execute(&mut *tx)
                .await?;
                sqlx::query(
                    "INSERT INTO case_events (id, company_id, case_id, kind, actor_type, \
                     actor_user_id, actor_agent_id, run_id, payload_json, created_at, updated_at) \
                     VALUES (?, ?, ?, 'label_added', ?, ?, ?, NULL, ?, ?, ?)",
                )
                .bind(new_id().to_string())
                .bind(company_id.to_string())
                .bind(case_id.to_string())
                .bind(actor_type)
                .bind(&actor_user_id)
                .bind(actor_agent_id.map(|u| u.to_string()))
                .bind(p10_encode(
                    &serde_json::json!({ "labelId": added.to_string() }),
                )?)
                .bind(&stamp)
                .bind(&stamp)
                .execute(&mut *tx)
                .await?;
            }
        }
        let (kind, payload): (&str, Value) = if has("status") && status != current_status {
            (
                "status_changed",
                serde_json::json!({ "from": current_status, "to": status }),
            )
        } else if has("fields") {
            ("fields_changed", serde_json::json!({}))
        } else {
            ("updated", serde_json::json!({}))
        };
        sqlx::query(
            "INSERT INTO case_events (id, company_id, case_id, kind, actor_type, \
             actor_user_id, actor_agent_id, run_id, payload_json, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, NULL, ?, ?, ?)",
        )
        .bind(new_id().to_string())
        .bind(company_id.to_string())
        .bind(case_id.to_string())
        .bind(kind)
        .bind(actor_type)
        .bind(&actor_user_id)
        .bind(actor_agent_id.map(|u| u.to_string()))
        .bind(p10_encode(&payload)?)
        .bind(&stamp)
        .bind(&stamp)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        let fresh = self.case_row_in_company(company_id, case_id).await?;
        case_from(&fresh)
    }

    pub async fn insert_case_event(
        &self,
        company_id: Uuid,
        case_id: Uuid,
        kind: &str,
        actor_type: &str,
        actor_agent_id: Option<Uuid>,
        payload: &Value,
    ) -> StoreResult<Value> {
        self.case_row_in_company(company_id, case_id).await?;
        const KINDS: &[&str] = &[
            "created",
            "updated",
            "fields_changed",
            "status_changed",
            "issue_linked",
            "issue_unlinked",
            "document_revised",
            "child_linked",
            "attachment_added",
            "label_added",
            "label_removed",
            "handoff_requested",
            "handoff_applied",
            "handoff_delivered",
            "handoff_completed",
            "handoff_cancelled",
        ];
        if !KINDS.contains(&kind) {
            return Err(p10_invalid("kind", "unsupported case event kind"));
        }
        if !matches!(actor_type, "user" | "agent" | "system") {
            return Err(p10_invalid("actorType", "unsupported case actor type"));
        }
        let id = new_id();
        let stamp = fmt_time(now());
        sqlx::query(
            "INSERT INTO case_events (id, company_id, case_id, kind, actor_type, \
             actor_user_id, actor_agent_id, run_id, payload_json, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, NULL, ?, NULL, ?, ?, ?)",
        )
        .bind(id.to_string())
        .bind(company_id.to_string())
        .bind(case_id.to_string())
        .bind(kind)
        .bind(actor_type)
        .bind(actor_agent_id.map(|u| u.to_string()))
        .bind(p10_encode(payload)?)
        .bind(&stamp)
        .bind(&stamp)
        .execute(&self.pool)
        .await?;
        let row = sqlx::query("SELECT id,company_id,case_id,kind,actor_type,actor_user_id,actor_agent_id,run_id,payload_json,created_at,updated_at FROM case_events WHERE id = ?")
            .bind(id.to_string())
            .fetch_one(&self.pool)
            .await?;
        case_event_from(&row)
    }

    pub async fn list_case_events(&self, case_id: Uuid, limit: i64) -> StoreResult<Vec<Value>> {
        let limit = if limit <= 0 { 100 } else { limit.min(500) };
        let rows = sqlx::query(
            "SELECT id,company_id,case_id,kind,actor_type,actor_user_id,actor_agent_id,run_id,payload_json,created_at,updated_at FROM case_events WHERE case_id = ? \
             ORDER BY created_at DESC, id DESC LIMIT ?",
        )
        .bind(case_id.to_string())
        .bind(limit)
        .fetch_all(&self.pool)
        .await?;
        rows.iter().map(case_event_from).collect()
    }

    pub async fn create_case_link(
        &self,
        company_id: Uuid,
        case_id: Uuid,
        issue_id: Uuid,
        role: &str,
        retain_source: bool,
    ) -> StoreResult<Value> {
        if !matches!(role, "origin" | "work" | "reference") {
            return Err(p10_invalid("role", "unsupported case link role"));
        }
        self.case_row_in_company(company_id, case_id).await?;
        self.finance_belongs_to_company("issues", "Issue", Some(issue_id), company_id)
            .await?;
        let mut tx = self.pool.begin().await?;
        let stamp = fmt_time(now());
        let id = new_id();
        let inserted = sqlx::query(
            "INSERT INTO case_issue_links (id, company_id, case_id, issue_id, role, \
             created_by_run_id, created_at, updated_at) VALUES (?, ?, ?, ?, ?, NULL, ?, ?) \
             ON CONFLICT (case_id, issue_id) DO NOTHING",
        )
        .bind(id.to_string())
        .bind(company_id.to_string())
        .bind(case_id.to_string())
        .bind(issue_id.to_string())
        .bind(role)
        .bind(&stamp)
        .bind(&stamp)
        .execute(&mut *tx)
        .await?;
        let is_new = inserted.rows_affected() > 0;
        if retain_source {
            sqlx::query(
                "INSERT INTO case_access_sources (id, company_id, case_id, source_kind, \
                 source_id, created_at) VALUES (?, ?, ?, 'issue', ?, ?) \
                 ON CONFLICT (case_id, source_kind, source_id) DO NOTHING",
            )
            .bind(new_id().to_string())
            .bind(company_id.to_string())
            .bind(case_id.to_string())
            .bind(issue_id.to_string())
            .bind(&stamp)
            .execute(&mut *tx)
            .await?;
        }
        if is_new {
            sqlx::query(
                "INSERT INTO case_events (id, company_id, case_id, kind, actor_type, \
                 actor_user_id, actor_agent_id, run_id, payload_json, created_at, updated_at) \
                 VALUES (?, ?, ?, 'issue_linked', 'system', NULL, NULL, NULL, ?, ?, ?)",
            )
            .bind(new_id().to_string())
            .bind(company_id.to_string())
            .bind(case_id.to_string())
            .bind(p10_encode(
                &serde_json::json!({ "issueId": issue_id.to_string(), "role": role }),
            )?)
            .bind(&stamp)
            .bind(&stamp)
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        let row = sqlx::query("SELECT id,company_id,case_id,issue_id,role,created_by_run_id,created_at,updated_at FROM case_issue_links WHERE case_id = ? AND issue_id = ?")
            .bind(case_id.to_string())
            .bind(issue_id.to_string())
            .fetch_one(&self.pool)
            .await?;
        case_link_from(&row)
    }

    pub async fn list_cases_for_issue(
        &self,
        company_id: Uuid,
        issue_id: Uuid,
    ) -> StoreResult<Vec<Value>> {
        let rows = sqlx::query(
            "SELECT c.id, c.company_id, c.project_id, c.case_number, c.identifier, c.case_type, c.key, c.title, c.summary, c.status, c.fields_json, c.parent_case_id, c.created_by_agent_id, c.created_by_user_id, c.completed_at, c.created_at, c.updated_at FROM cases c JOIN case_issue_links l ON l.case_id = c.id \
             WHERE c.company_id = ? AND l.issue_id = ? \
             ORDER BY c.updated_at DESC, c.id DESC",
        )
        .bind(company_id.to_string())
        .bind(issue_id.to_string())
        .fetch_all(&self.pool)
        .await?;
        rows.iter().map(case_from).collect()
    }

    // -- case documents + labels (Phase 11 S2, migrations 0030/0031)--
    // Lane P implemented these pinned ops because the L-DB lane had
    // not landed them when the lane ran (ownership deviation;
    // coordinator to re-own at integration, same pattern as Lane C).

    async fn case_document_link_row(
        &self,
        company_id: Uuid,
        case_id: Uuid,
        key: &str,
    ) -> StoreResult<Option<sqlx::any::AnyRow>> {
        let sql = format!("{CASE_DOCUMENT_SELECT} AND cd.case_id = ? AND cd.key = ? LIMIT 1");
        let row = sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(company_id.to_string())
            .bind(case_id.to_string())
            .bind(key)
            .fetch_optional(&self.pool)
            .await?;
        Ok(row)
    }

    pub async fn get_case_document(
        &self,
        company_id: Uuid,
        case_id: Uuid,
        key: &str,
    ) -> StoreResult<Option<Value>> {
        self.case_row_in_company(company_id, case_id).await?;
        match self
            .case_document_link_row(company_id, case_id, key)
            .await?
        {
            Some(row) => Ok(Some(case_document_value(&row, true, true)?)),
            None => Ok(None),
        }
    }

    pub async fn list_case_documents(
        &self,
        company_id: Uuid,
        case_id: Uuid,
        include_bodies: bool,
    ) -> StoreResult<Vec<Value>> {
        self.case_row_in_company(company_id, case_id).await?;
        let sql = format!("{CASE_DOCUMENT_SELECT} AND cd.case_id = ? ORDER BY cd.key ASC");
        let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(company_id.to_string())
            .bind(case_id.to_string())
            .fetch_all(&self.pool)
            .await?;
        let mut out = Vec::with_capacity(rows.len());
        for row in &rows {
            out.push(serde_json::json!({
                "key": text(row, "link_key")?,
                "document": case_document_value(row, false, include_bodies)?,
            }));
        }
        Ok(out)
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn put_case_document(
        &self,
        company_id: Uuid,
        case_id: Uuid,
        key: &str,
        title: Option<&str>,
        format: &str,
        body: &str,
        change_summary: Option<&str>,
        base_revision_id: Option<Uuid>,
        actor_type: &str,
        actor_user_id: Option<&str>,
        actor_agent_id: Option<Uuid>,
    ) -> StoreResult<Value> {
        self.case_row_in_company(company_id, case_id).await?;
        let mut tx = self.pool.begin().await?;
        let stamp = fmt_time(now());
        let sql = format!("{CASE_DOCUMENT_SELECT} AND cd.case_id = ? AND cd.key = ? LIMIT 1");
        let existing = sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(company_id.to_string())
            .bind(case_id.to_string())
            .bind(key)
            .fetch_optional(&mut *tx)
            .await?;
        // Locked checked before base-revision rules (upstream order).
        if let Some(row) = &existing
            && opt_text(row, "doc_locked_at")?.is_some()
        {
            return Err(StoreError::Conflict("Document is locked".to_owned()));
        }
        let (document_id, next_number, effective_title) = match &existing {
            Some(row) => {
                let latest_id = opt_text(row, "doc_latest_revision_id")?;
                let latest_uuid = latest_id.as_deref().and_then(|s| Uuid::parse_str(s).ok());
                match base_revision_id {
                    None => {
                        return Err(StoreError::Conflict(
                            "Case document update requires baseRevisionId".to_owned(),
                        ));
                    }
                    Some(base) if Some(base) != latest_uuid => {
                        return Err(StoreError::Conflict(
                            "Case document was updated by someone else".to_owned(),
                        ));
                    }
                    Some(_) => {}
                }
                let eff_title = match title {
                    Some(t) => t.to_owned(),
                    None => opt_text(row, "doc_title")?.unwrap_or_else(|| key.to_owned()),
                };
                (
                    parse_uuid("doc_id", &text(row, "doc_id")?)?,
                    int(row, "doc_latest_revision_number")? + 1,
                    eff_title,
                )
            }
            None => {
                if base_revision_id.is_some() {
                    return Err(StoreError::Conflict(
                        "Case document does not exist yet".to_owned(),
                    ));
                }
                (
                    new_id(),
                    1,
                    title.map(str::to_owned).unwrap_or_else(|| key.to_owned()),
                )
            }
        };
        let revision_id = new_id();
        if existing.is_none() {
            let inserted = sqlx::query(
                "INSERT INTO documents (id, company_id, title, format, latest_body, \
                 latest_revision_id, latest_revision_number, created_by_agent_id, \
                 created_by_user_id, updated_by_agent_id, updated_by_user_id, \
                 source_trust, created_at, updated_at) \
                 VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, NULL, ?, ?) \
                 ON CONFLICT (id) DO NOTHING",
            )
            .bind(document_id.to_string())
            .bind(company_id.to_string())
            .bind(&effective_title)
            .bind(format)
            .bind(body)
            .bind(revision_id.to_string())
            .bind(next_number)
            .bind(actor_agent_id.map(|u| u.to_string()))
            .bind(actor_user_id)
            .bind(actor_agent_id.map(|u| u.to_string()))
            .bind(actor_user_id)
            .bind(&stamp)
            .bind(&stamp)
            .execute(&mut *tx)
            .await;
            match inserted {
                Ok(result) if result.rows_affected() == 1 => {}
                Ok(_) => {
                    return Err(StoreError::Conflict(
                        "Case document was created concurrently".to_owned(),
                    ));
                }
                Err(e) => {
                    return Err(constraint_conflict(
                        e,
                        "Case document was created concurrently".to_owned(),
                    ));
                }
            }
            // Unique arbiter: a concurrent create of the same key
            // collides here and surfaces as Conflict (409).
            let link_inserted = sqlx::query(
                "INSERT INTO case_documents (id, company_id, case_id, document_id, key, \
                 created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?, ?)",
            )
            .bind(new_id().to_string())
            .bind(company_id.to_string())
            .bind(case_id.to_string())
            .bind(document_id.to_string())
            .bind(key)
            .bind(&stamp)
            .bind(&stamp)
            .execute(&mut *tx)
            .await;
            if let Err(e) = link_inserted {
                return Err(constraint_conflict(
                    e,
                    "Case document was created concurrently".to_owned(),
                ));
            }
        } else {
            let expected_latest = match &existing {
                Some(row) => opt_text(row, "doc_latest_revision_id")?,
                None => None,
            };
            let updated = sqlx::query(
                "UPDATE documents SET title = ?, format = ?, latest_body = ?, \
                 latest_revision_id = ?, latest_revision_number = ?, \
                 updated_by_agent_id = ?, updated_by_user_id = ?, updated_at = ? \
                 WHERE id = ? AND company_id = ? \
                 AND ((? IS NULL AND latest_revision_id IS NULL) \
                      OR latest_revision_id = ?)",
            )
            .bind(&effective_title)
            .bind(format)
            .bind(body)
            .bind(revision_id.to_string())
            .bind(next_number)
            .bind(actor_agent_id.map(|u| u.to_string()))
            .bind(actor_user_id)
            .bind(&stamp)
            .bind(document_id.to_string())
            .bind(company_id.to_string())
            .bind(&expected_latest)
            .bind(&expected_latest)
            .execute(&mut *tx)
            .await?;
            if updated.rows_affected() != 1 {
                return Err(StoreError::Conflict(
                    "Case document was updated by someone else".to_owned(),
                ));
            }
            sqlx::query(
                "UPDATE case_documents SET updated_at = ? \
                 WHERE company_id = ? AND case_id = ? AND key = ?",
            )
            .bind(&stamp)
            .bind(company_id.to_string())
            .bind(case_id.to_string())
            .bind(key)
            .execute(&mut *tx)
            .await?;
        }
        sqlx::query(
            "INSERT INTO document_revisions (id, company_id, document_id, revision_number, \
             title, format, body, change_summary, created_by_agent_id, created_by_user_id, \
             created_by_run_id, created_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, NULL, ?)",
        )
        .bind(revision_id.to_string())
        .bind(company_id.to_string())
        .bind(document_id.to_string())
        .bind(next_number)
        .bind(&effective_title)
        .bind(format)
        .bind(body)
        .bind(change_summary)
        .bind(actor_agent_id.map(|u| u.to_string()))
        .bind(actor_user_id)
        .bind(&stamp)
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "INSERT INTO case_events (id, company_id, case_id, kind, actor_type, \
             actor_user_id, actor_agent_id, run_id, payload_json, created_at, updated_at) \
             VALUES (?, ?, ?, 'document_revised', ?, ?, ?, NULL, ?, ?, ?)",
        )
        .bind(new_id().to_string())
        .bind(company_id.to_string())
        .bind(case_id.to_string())
        .bind(actor_type)
        .bind(actor_user_id)
        .bind(actor_agent_id.map(|u| u.to_string()))
        .bind(p10_encode(&serde_json::json!({
            "key": key,
            "documentId": document_id.to_string(),
            "revisionId": revision_id.to_string(),
            "revisionNumber": next_number,
        }))?)
        .bind(&stamp)
        .bind(&stamp)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        let doc_row = self
            .case_document_link_row(company_id, case_id, key)
            .await?
            .ok_or_else(|| StoreError::NotFound("Case document not found".to_owned()))?;
        let document = case_document_value(&doc_row, false, true)?;
        let rev_row = sqlx::query("SELECT id,company_id,document_id,revision_number,title,format,body,change_summary,created_by_agent_id,created_by_user_id,created_by_run_id,created_at FROM document_revisions WHERE id = ?")
            .bind(revision_id.to_string())
            .fetch_one(&self.pool)
            .await?;
        Ok(serde_json::json!({
            "document": document,
            "revision": case_revision_from(&rev_row)?,
        }))
    }

    pub async fn set_case_document_lock(
        &self,
        company_id: Uuid,
        case_id: Uuid,
        key: &str,
        locked: bool,
        actor_agent_id: Option<Uuid>,
        actor_user_id: Option<&str>,
    ) -> StoreResult<Value> {
        self.case_row_in_company(company_id, case_id).await?;
        let mut tx = self.pool.begin().await?;
        let stamp = fmt_time(now());
        let sql = format!("{CASE_DOCUMENT_SELECT} AND cd.case_id = ? AND cd.key = ? LIMIT 1");
        let existing = sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(company_id.to_string())
            .bind(case_id.to_string())
            .bind(key)
            .fetch_optional(&mut *tx)
            .await?
            .ok_or_else(|| StoreError::NotFound("Case document not found".to_owned()))?;
        let document_id = text(&existing, "doc_id")?;
        let is_locked = opt_text(&existing, "doc_locked_at")?.is_some();
        if is_locked != locked {
            if locked {
                sqlx::query(
                    "UPDATE documents SET locked_at = ?, locked_by_agent_id = ?, \
                     locked_by_user_id = ?, updated_at = ? \
                     WHERE id = ? AND company_id = ? AND locked_at IS NULL",
                )
                .bind(&stamp)
                .bind(actor_agent_id.map(|u| u.to_string()))
                .bind(actor_user_id)
                .bind(&stamp)
                .bind(&document_id)
                .bind(company_id.to_string())
                .execute(&mut *tx)
                .await?;
            } else {
                sqlx::query(
                    "UPDATE documents SET locked_at = NULL, locked_by_agent_id = NULL, \
                     locked_by_user_id = NULL, updated_at = ? \
                     WHERE id = ? AND company_id = ? AND locked_at IS NOT NULL",
                )
                .bind(&stamp)
                .bind(&document_id)
                .bind(company_id.to_string())
                .execute(&mut *tx)
                .await?;
            }
            sqlx::query(
                "UPDATE case_documents SET updated_at = ? WHERE document_id = ? AND company_id = ?",
            )
            .bind(&stamp)
            .bind(&document_id)
            .bind(company_id.to_string())
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        let row = self
            .case_document_link_row(company_id, case_id, key)
            .await?
            .ok_or_else(|| StoreError::NotFound("Case document not found".to_owned()))?;
        case_document_value(&row, true, true)
    }

    pub async fn list_case_document_revisions(
        &self,
        company_id: Uuid,
        case_id: Uuid,
        key: &str,
    ) -> StoreResult<Option<Value>> {
        self.case_row_in_company(company_id, case_id).await?;
        let Some(link) = self
            .case_document_link_row(company_id, case_id, key)
            .await?
        else {
            return Ok(None);
        };
        let document_id = text(&link, "doc_id")?;
        let rows = sqlx::query(
            "SELECT id,company_id,document_id,revision_number,title,format,body,change_summary,created_by_agent_id,created_by_user_id,created_by_run_id,created_at FROM document_revisions WHERE company_id = ? AND document_id = ? \
             ORDER BY revision_number DESC",
        )
        .bind(company_id.to_string())
        .bind(&document_id)
        .fetch_all(&self.pool)
        .await?;
        let mut revisions = Vec::with_capacity(rows.len());
        for row in &rows {
            // Enrichment deferred honest nulls (Phase 11 S2.1):
            // actorAgentName and issue resolve in a later slice.
            revisions.push(serde_json::json!({
                "id": text(row, "id")?,
                "companyId": text(row, "company_id")?,
                "documentId": text(row, "document_id")?,
                "revisionNumber": int(row, "revision_number")?,
                "title": opt_text(row, "title")?,
                "format": text(row, "format")?,
                "body": text(row, "body")?,
                "changeSummary": opt_text(row, "change_summary")?,
                "createdAt": text(row, "created_at")?,
                "createdByAgentId": opt_text(row, "created_by_agent_id")?,
                "createdByUserId": opt_text(row, "created_by_user_id")?,
                "createdByRunId": opt_text(row, "created_by_run_id")?,
                "actorAgentName": Value::Null,
                "issue": Value::Null,
            }));
        }
        Ok(Some(serde_json::json!({
            "key": key,
            "document": {
                "id": document_id,
                "title": opt_text(&link, "doc_title")?,
                "format": text(&link, "doc_format")?,
                "latestRevisionId": opt_text(&link, "doc_latest_revision_id")?,
                "latestRevisionNumber": int(&link, "doc_latest_revision_number")?,
            },
            "revisions": revisions,
        })))
    }

    pub async fn restore_case_document(
        &self,
        company_id: Uuid,
        case_id: Uuid,
        key: &str,
        revision_id: Uuid,
        actor_type: &str,
        actor_user_id: Option<&str>,
        actor_agent_id: Option<Uuid>,
    ) -> StoreResult<Value> {
        self.case_row_in_company(company_id, case_id).await?;
        let mut tx = self.pool.begin().await?;
        let stamp = fmt_time(now());
        let sql = format!("{CASE_DOCUMENT_SELECT} AND cd.case_id = ? AND cd.key = ? LIMIT 1");
        let existing = sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(company_id.to_string())
            .bind(case_id.to_string())
            .bind(key)
            .fetch_optional(&mut *tx)
            .await?
            .ok_or_else(|| StoreError::NotFound("Case document not found".to_owned()))?;
        if opt_text(&existing, "doc_locked_at")?.is_some() {
            return Err(StoreError::Conflict("Document is locked".to_owned()));
        }
        let document_id = text(&existing, "doc_id")?;
        let source = sqlx::query(
            "SELECT id,company_id,document_id,revision_number,title,format,body,change_summary,created_by_agent_id,created_by_user_id,created_by_run_id,created_at FROM document_revisions WHERE id = ? AND document_id = ? AND company_id = ?",
        )
        .bind(revision_id.to_string())
        .bind(&document_id)
        .bind(company_id.to_string())
        .fetch_optional(&mut *tx)
        .await?
        .ok_or_else(|| StoreError::NotFound("Case document revision not found".to_owned()))?;
        if opt_text(&existing, "doc_latest_revision_id")?.as_deref()
            == Some(revision_id.to_string().as_str())
        {
            return Err(StoreError::Conflict(
                "Selected revision is already the latest revision".to_owned(),
            ));
        }
        let source_number = int(&source, "revision_number")?;
        let source_title = opt_text(&source, "title")?;
        let source_format = text(&source, "format")?;
        let source_body = text(&source, "body")?;
        let next_number = int(&existing, "doc_latest_revision_number")? + 1;
        let expected_latest = opt_text(&existing, "doc_latest_revision_id")?;
        let new_revision_id = new_id();
        sqlx::query(
            "INSERT INTO document_revisions (id, company_id, document_id, revision_number, \
             title, format, body, change_summary, created_by_agent_id, created_by_user_id, \
             created_by_run_id, created_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, NULL, ?)",
        )
        .bind(new_revision_id.to_string())
        .bind(company_id.to_string())
        .bind(&document_id)
        .bind(next_number)
        .bind(&source_title)
        .bind(&source_format)
        .bind(&source_body)
        .bind(format!("Restored from revision {source_number}"))
        .bind(actor_agent_id.map(|u| u.to_string()))
        .bind(actor_user_id)
        .bind(&stamp)
        .execute(&mut *tx)
        .await?;
        let updated = sqlx::query(
            "UPDATE documents SET title = ?, format = ?, latest_body = ?, \
             latest_revision_id = ?, latest_revision_number = ?, \
             updated_by_agent_id = ?, updated_by_user_id = ?, updated_at = ? \
             WHERE id = ? AND company_id = ? \
             AND ((? IS NULL AND latest_revision_id IS NULL) \
                  OR latest_revision_id = ?)",
        )
        .bind(&source_title)
        .bind(&source_format)
        .bind(&source_body)
        .bind(new_revision_id.to_string())
        .bind(next_number)
        .bind(actor_agent_id.map(|u| u.to_string()))
        .bind(actor_user_id)
        .bind(&stamp)
        .bind(&document_id)
        .bind(company_id.to_string())
        .bind(&expected_latest)
        .bind(&expected_latest)
        .execute(&mut *tx)
        .await?;
        if updated.rows_affected() != 1 {
            return Err(StoreError::Conflict(
                "Case document was updated by someone else".to_owned(),
            ));
        }
        sqlx::query(
            "UPDATE case_documents SET updated_at = ? WHERE document_id = ? AND company_id = ?",
        )
        .bind(&stamp)
        .bind(&document_id)
        .bind(company_id.to_string())
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "INSERT INTO case_events (id, company_id, case_id, kind, actor_type, \
             actor_user_id, actor_agent_id, run_id, payload_json, created_at, updated_at) \
             VALUES (?, ?, ?, 'document_revised', ?, ?, ?, NULL, ?, ?, ?)",
        )
        .bind(new_id().to_string())
        .bind(company_id.to_string())
        .bind(case_id.to_string())
        .bind(actor_type)
        .bind(actor_user_id)
        .bind(actor_agent_id.map(|u| u.to_string()))
        .bind(p10_encode(&serde_json::json!({
            "key": key,
            "documentId": document_id,
            "revisionId": new_revision_id.to_string(),
            "revisionNumber": next_number,
            "restoredFromRevisionId": revision_id.to_string(),
            "restoredFromRevisionNumber": source_number,
        }))?)
        .bind(&stamp)
        .bind(&stamp)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        let doc_row = self
            .case_document_link_row(company_id, case_id, key)
            .await?
            .ok_or_else(|| StoreError::NotFound("Case document not found".to_owned()))?;
        let rev_row = sqlx::query("SELECT id,company_id,document_id,revision_number,title,format,body,change_summary,created_by_agent_id,created_by_user_id,created_by_run_id,created_at FROM document_revisions WHERE id = ?")
            .bind(new_revision_id.to_string())
            .fetch_one(&self.pool)
            .await?;
        Ok(serde_json::json!({
            "document": case_document_value(&doc_row, true, true)?,
            "revision": case_revision_from(&rev_row)?,
            "restoredFromRevisionId": revision_id.to_string(),
            "restoredFromRevisionNumber": source_number,
        }))
    }

    pub async fn delete_case_document(
        &self,
        company_id: Uuid,
        case_id: Uuid,
        key: &str,
    ) -> StoreResult<bool> {
        self.case_row_in_company(company_id, case_id).await?;
        let mut tx = self.pool.begin().await?;
        let sql = format!("{CASE_DOCUMENT_SELECT} AND cd.case_id = ? AND cd.key = ? LIMIT 1");
        let existing = sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(company_id.to_string())
            .bind(case_id.to_string())
            .bind(key)
            .fetch_optional(&mut *tx)
            .await?;
        let Some(row) = existing else {
            return Ok(false);
        };
        if opt_text(&row, "doc_locked_at")?.is_some() {
            return Err(StoreError::Conflict("Document is locked".to_owned()));
        }
        let document_id = text(&row, "doc_id")?;
        sqlx::query("DELETE FROM document_revisions WHERE document_id = ?")
            .bind(&document_id)
            .execute(&mut *tx)
            .await?;
        sqlx::query("DELETE FROM case_documents WHERE document_id = ?")
            .bind(&document_id)
            .execute(&mut *tx)
            .await?;
        sqlx::query("DELETE FROM documents WHERE id = ? AND company_id = ?")
            .bind(&document_id)
            .bind(company_id.to_string())
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(true)
    }

    pub async fn list_labels(&self, company_id: Uuid) -> StoreResult<Vec<Value>> {
        let rows =
            sqlx::query("SELECT id,company_id,name,color,created_at,updated_at FROM labels WHERE company_id = ? ORDER BY name ASC, id ASC")
                .bind(company_id.to_string())
                .fetch_all(&self.pool)
                .await?;
        rows.iter().map(label_from).collect()
    }

    pub async fn create_label(
        &self,
        company_id: Uuid,
        name: &str,
        color: &str,
    ) -> StoreResult<Value> {
        let id = new_id();
        let stamp = fmt_time(now());
        let inserted = sqlx::query(
            "INSERT INTO labels (id, company_id, name, color, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, ?)",
        )
        .bind(id.to_string())
        .bind(company_id.to_string())
        .bind(name)
        .bind(color)
        .bind(&stamp)
        .bind(&stamp)
        .execute(&self.pool)
        .await;
        if let Err(e) = inserted {
            return Err(constraint_conflict(
                e,
                "A label with this name already exists".to_owned(),
            ));
        }
        let row = sqlx::query(
            "SELECT id,company_id,name,color,created_at,updated_at FROM labels WHERE id = ?",
        )
        .bind(id.to_string())
        .fetch_one(&self.pool)
        .await?;
        label_from(&row)
    }

    pub async fn delete_label(&self, company_id: Uuid, id: Uuid) -> StoreResult<Option<Value>> {
        let row = sqlx::query("SELECT id,company_id,name,color,created_at,updated_at FROM labels WHERE id = ? AND company_id = ?")
            .bind(id.to_string())
            .bind(company_id.to_string())
            .fetch_optional(&self.pool)
            .await?;
        let Some(row) = row else {
            return Ok(None);
        };
        let removed = label_from(&row)?;
        let mut tx = self.pool.begin().await?;
        sqlx::query("DELETE FROM case_labels WHERE label_id = ? AND company_id = ?")
            .bind(id.to_string())
            .bind(company_id.to_string())
            .execute(&mut *tx)
            .await?;
        sqlx::query("DELETE FROM labels WHERE id = ? AND company_id = ?")
            .bind(id.to_string())
            .bind(company_id.to_string())
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(Some(removed))
    }

    pub async fn list_case_labels(
        &self,
        company_id: Uuid,
        case_id: Uuid,
    ) -> StoreResult<Vec<Value>> {
        self.case_row_in_company(company_id, case_id).await?;
        let rows = sqlx::query(
            "SELECT l.id, l.company_id, l.name, l.color, l.created_at, l.updated_at FROM case_labels cl JOIN labels l ON l.id = cl.label_id \
             WHERE cl.company_id = ? AND l.company_id = cl.company_id AND cl.case_id = ? \
             ORDER BY l.name ASC, l.id ASC",
        )
        .bind(company_id.to_string())
        .bind(case_id.to_string())
        .fetch_all(&self.pool)
        .await?;
        rows.iter().map(label_from).collect()
    }

    // -- portability fidelity (Phase 10 S4) ---------------------------

    pub async fn portability_fidelity_counts(&self, company_id: Uuid) -> StoreResult<Value> {
        let mut counts = serde_json::Map::new();
        for (name, sql) in [
            (
                "issueBlockerRelations",
                "SELECT COUNT(*) AS n FROM issue_relations WHERE company_id = ?",
            ),
            (
                "issueDocuments",
                "SELECT COUNT(*) AS n FROM issue_documents WHERE company_id = ?",
            ),
            (
                "approvals",
                "SELECT COUNT(*) AS n FROM approvals WHERE company_id = ?",
            ),
            (
                "costEvents",
                "SELECT COUNT(*) AS n FROM cost_events WHERE company_id = ?",
            ),
            (
                "activityLogEntries",
                "SELECT COUNT(*) AS n FROM activity_log WHERE company_id = ?",
            ),
        ] {
            let row = sqlx::query(sql)
                .bind(company_id.to_string())
                .fetch_one(&self.pool)
                .await?;
            counts.insert(name.to_owned(), serde_json::json!(int(&row, "n")?));
        }
        Ok(Value::Object(counts))
    }

    // -- plugin secret bindings (Phase 10 S5, migration 0026)---------

    pub async fn sync_and_set_plugin_config(
        &self,
        plugin_id: &str,
        company_id: Uuid,
        config: &Value,
        refs: &[Value],
    ) -> StoreResult<()> {
        let stamp = fmt_time(now());
        let company_text = company_id.to_string();
        let mut tx = self.pool.begin().await?;
        sqlx::query(
            "DELETE FROM company_secret_bindings WHERE company_id = ? \
             AND target_type = 'plugin' AND target_id = ?",
        )
        .bind(&company_text)
        .bind(plugin_id)
        .execute(&mut *tx)
        .await?;
        for reference in refs {
            let secret_id = p10_uuid(reference, "secretId")?
                .ok_or_else(|| p10_invalid("secretId", "is required"))?;
            let config_path = p10_req_str(reference, "configPath")?;
            let version_selector = p10_str(reference, "versionSelector")?.unwrap_or("latest");
            let required = p10_bool(reference, "required", true)?;
            let label = p10_str(reference, "label")?.map(str::to_owned);
            let projection_class = p10_str(reference, "projectionClass")?.unwrap_or("unclassified");
            let projection_allowlist_key =
                p10_str(reference, "projectionAllowlistKey")?.map(str::to_owned);
            sqlx::query(
                "INSERT INTO company_secret_bindings (id, company_id, secret_id, target_type, \
                 target_id, config_path, version_selector, required, label, projection_class, \
                 projection_allowlist_key, created_at, updated_at) \
                 VALUES (?, ?, ?, 'plugin', ?, ?, ?, ?, ?, ?, ?, ?, ?)",
            )
            .bind(new_id().to_string())
            .bind(&company_text)
            .bind(secret_id.to_string())
            .bind(plugin_id)
            .bind(&config_path)
            .bind(version_selector)
            .bind(required as i64)
            .bind(&label)
            .bind(projection_class)
            .bind(&projection_allowlist_key)
            .bind(&stamp)
            .bind(&stamp)
            .execute(&mut *tx)
            .await
            .map_err(|e| {
                constraint_conflict(
                    e,
                    "plugin secret binding reference does not exist".to_owned(),
                )
            })?;
        }
        let encoded = p10_encode(config)?;
        sqlx::query(
            "INSERT INTO plugin_configs (plugin_id, company_id, config_json, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?) \
             ON CONFLICT (plugin_id, company_id) DO UPDATE SET \
                 config_json = excluded.config_json, updated_at = excluded.updated_at",
        )
        .bind(plugin_id)
        .bind(&company_text)
        .bind(&encoded)
        .bind(&stamp)
        .bind(&stamp)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }

    /// All bindings for one secret in one company (usage read,
    /// Phase 12 S3), newest first. Company-scoped in SQL so a
    /// cross-company secret id never surfaces another company's
    /// bindings.
    pub async fn list_secret_bindings(
        &self,
        company_id: Uuid,
        secret_id: Uuid,
    ) -> StoreResult<Vec<Value>> {
        let rows = sqlx::query(
            "SELECT id,company_id,secret_id,target_type,target_id,config_path,version_selector,required,label,projection_class,projection_allowlist_key,created_at,updated_at FROM company_secret_bindings \
             WHERE company_id = ? AND secret_id = ? \
             ORDER BY created_at DESC, id DESC",
        )
        .bind(company_id.to_string())
        .bind(secret_id.to_string())
        .fetch_all(&self.pool)
        .await?;
        rows.iter().map(secret_binding_from).collect()
    }

    pub async fn list_plugin_secret_bindings(
        &self,
        company_id: Uuid,
        plugin_id: &str,
        secret_id: Uuid,
        config_path: Option<&str>,
    ) -> StoreResult<Vec<Value>> {
        let rows = sqlx::query(
            "SELECT id,company_id,secret_id,target_type,target_id,config_path,version_selector,required,label,projection_class,projection_allowlist_key,created_at,updated_at FROM company_secret_bindings \
             WHERE company_id = ? AND target_type = 'plugin' AND target_id = ? \
             AND secret_id = ? AND (? IS NULL OR config_path = ?) \
             ORDER BY config_path ASC, id ASC",
        )
        .bind(company_id.to_string())
        .bind(plugin_id)
        .bind(secret_id.to_string())
        .bind(config_path)
        .bind(config_path)
        .fetch_all(&self.pool)
        .await?;
        rows.iter().map(secret_binding_from).collect()
    }

    /// Record one secret access event (Phase 16 X2 pin 1,
    /// migration 0042): a single INSERT with a store-generated
    /// id and store-stamped `created_at`, mirroring upstream
    /// `recordAccessEvent`. Signature:
    /// `record_secret_access_event(&self, event:
    /// &NewSecretAccessEvent) -> StoreResult<Value>`, returning
    /// the `secret_access_event_from` projection of the stored
    /// row. FK violations (unknown company/secret/definition/
    /// issue/run ids) surface as `Database` errors; the server
    /// record funnel is best-effort and swallows them.
    pub async fn record_secret_access_event(
        &self,
        event: &NewSecretAccessEvent,
    ) -> StoreResult<Value> {
        let id = new_id();
        let stamp = fmt_time(now());
        sqlx::query(
            "INSERT INTO secret_access_events (id, company_id, secret_id, \
             user_secret_definition_id, secret_scope, version, provider, \
             responsible_user_id, credential_owner_user_id, \
             credential_subject_type, credential_subject_id, actor_type, \
             actor_id, consumer_type, consumer_id, config_path, issue_id, \
             heartbeat_run_id, plugin_id, outcome, error_code, created_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(id.to_string())
        .bind(event.company_id.to_string())
        .bind(event.secret_id.map(|u| u.to_string()))
        .bind(event.user_secret_definition_id.as_deref())
        .bind(&event.secret_scope)
        .bind(event.version)
        .bind(&event.provider)
        .bind(event.responsible_user_id.as_deref())
        .bind(event.credential_owner_user_id.as_deref())
        .bind(event.credential_subject_type.as_deref())
        .bind(event.credential_subject_id.as_deref())
        .bind(&event.actor_type)
        .bind(event.actor_id.as_deref())
        .bind(&event.consumer_type)
        .bind(&event.consumer_id)
        .bind(event.config_path.as_deref())
        .bind(event.issue_id.map(|u| u.to_string()))
        .bind(event.heartbeat_run_id.map(|u| u.to_string()))
        .bind(event.plugin_id.as_deref())
        .bind(&event.outcome)
        .bind(event.error_code.as_deref())
        .bind(&stamp)
        .execute(&self.pool)
        .await?;
        let row = sqlx::query("SELECT id,company_id,secret_id,user_secret_definition_id,secret_scope,version,provider,responsible_user_id,credential_owner_user_id,credential_subject_type,credential_subject_id,actor_type,actor_id,consumer_type,consumer_id,config_path,issue_id,heartbeat_run_id,plugin_id,outcome,error_code,created_at FROM secret_access_events WHERE id = ?")
            .bind(id.to_string())
            .fetch_optional(&self.pool)
            .await?
            .ok_or_else(|| StoreError::NotFound(format!("secret access event {id}")))?;
        secret_access_event_from(&row)
    }

    /// List access events for one secret in one company
    /// (Phase 16 X2 pin 1), newest first, no limit (upstream
    /// `listAccessEvents`). Signature:
    /// `list_secret_access_events(&self, company_id: Uuid,
    /// secret_id: Uuid) -> StoreResult<Vec<Value>>` —
    /// `WHERE company_id = ? AND secret_id = ? ORDER BY
    /// created_at DESC, id DESC`; each row is the
    /// `secret_access_event_from` projection. The company
    /// filter is in SQL, so a cross-company secret id lists
    /// nothing.
    pub async fn list_secret_access_events(
        &self,
        company_id: Uuid,
        secret_id: Uuid,
    ) -> StoreResult<Vec<Value>> {
        let rows = sqlx::query(
            "SELECT id,company_id,secret_id,user_secret_definition_id,secret_scope,version,provider,responsible_user_id,credential_owner_user_id,credential_subject_type,credential_subject_id,actor_type,actor_id,consumer_type,consumer_id,config_path,issue_id,heartbeat_run_id,plugin_id,outcome,error_code,created_at FROM secret_access_events \
             WHERE company_id = ? AND secret_id = ? \
             ORDER BY created_at DESC, id DESC",
        )
        .bind(company_id.to_string())
        .bind(secret_id.to_string())
        .fetch_all(&self.pool)
        .await?;
        rows.iter().map(secret_access_event_from).collect()
    }

    /// Direct agent secret bindings for the agent-me list
    /// (Phase 16 X2 pin 1): `target_type = 'agent'` rows whose
    /// `target_id` is this agent's id, company-scoped in SQL.
    /// Signature: `list_agent_secret_bindings(&self,
    /// company_id: Uuid, agent_id: Uuid)
    /// -> StoreResult<Vec<Value>>` — `secret_binding_from`
    /// projections ordered by `config_path ASC, created_at
    /// ASC, id ASC`.
    pub async fn list_agent_secret_bindings(
        &self,
        company_id: Uuid,
        agent_id: Uuid,
    ) -> StoreResult<Vec<Value>> {
        let rows = sqlx::query(
            "SELECT id,company_id,secret_id,target_type,target_id,config_path,version_selector,required,label,projection_class,projection_allowlist_key,created_at,updated_at FROM company_secret_bindings \
             WHERE company_id = ? AND target_type = 'agent' AND target_id = ? \
             ORDER BY config_path ASC, created_at ASC, id ASC",
        )
        .bind(company_id.to_string())
        .bind(agent_id.to_string())
        .fetch_all(&self.pool)
        .await?;
        rows.iter().map(secret_binding_from).collect()
    }

    /// Bindings by id for the agent-me manifest half (Phase 16
    /// X2 pin 1). Signature: `list_secret_bindings_by_ids(
    /// &self, company_id: Uuid, binding_ids: &[String])
    /// -> StoreResult<Vec<Value>>` — company-scoped `IN`
    /// lookup returning `secret_binding_from` projections;
    /// an empty slice returns `vec![]` without a query.
    /// Unknown ids simply do not appear.
    pub async fn list_secret_bindings_by_ids(
        &self,
        company_id: Uuid,
        binding_ids: &[String],
    ) -> StoreResult<Vec<Value>> {
        if binding_ids.is_empty() {
            return Ok(vec![]);
        }
        let placeholders = binding_ids
            .iter()
            .map(|_| "?")
            .collect::<Vec<_>>()
            .join(", ");
        let sql = format!(
            "SELECT id,company_id,secret_id,target_type,target_id,config_path,version_selector,required,label,projection_class,projection_allowlist_key,created_at,updated_at FROM company_secret_bindings \
             WHERE company_id = ? AND id IN ({placeholders}) \
             ORDER BY config_path ASC, created_at ASC, id ASC"
        );
        // `placeholders` is one literal `?` per id (count
        // only, never id text); every id binds as a parameter.
        // AssertSqlSafe records that audit at the call site.
        let mut query = sqlx::query(sqlx::AssertSqlSafe(sql)).bind(company_id.to_string());
        for binding_id in binding_ids {
            query = query.bind(binding_id);
        }
        let rows = query.fetch_all(&self.pool).await?;
        rows.iter().map(secret_binding_from).collect()
    }

    /// Run secret context for the agent-me gate (Phase 16 X2
    /// pin 1): the run's company, agent, status, and raw
    /// context-snapshot TEXT so the route can re-check
    /// company + agent + `status = "running"` and parse the
    /// manifest itself. Signature:
    /// `get_heartbeat_run_secret_context(&self, run_id: Uuid)
    /// -> StoreResult<Option<(Uuid, Uuid, String,
    /// Option<String>)>>` — `(company_id, agent_id, status,
    /// context_snapshot_text)`; `None` when the run row is
    /// absent. The snapshot-only reader
    /// `get_run_context_snapshot` stays unchanged for its
    /// existing callers.
    pub async fn get_heartbeat_run_secret_context(
        &self,
        run_id: Uuid,
    ) -> StoreResult<Option<(Uuid, Uuid, String, Option<String>)>> {
        let row = sqlx::query(
            "SELECT company_id, agent_id, status, context_snapshot \
             FROM heartbeat_runs WHERE id = ?",
        )
        .bind(run_id.to_string())
        .fetch_optional(&self.pool)
        .await?;
        match row {
            Some(row) => Ok(Some((
                parse_uuid("company_id", &text(&row, "company_id")?)?,
                parse_uuid("agent_id", &text(&row, "agent_id")?)?,
                text(&row, "status")?,
                opt_text(&row, "context_snapshot")?,
            ))),
            None => Ok(None),
        }
    }

    // -- secret proposals (Phase 17 Y2, migration 0043) ----------
    //
    // Signatures pinned by contract section 5.2 pin 3; each op
    // carries its full signature in its doc comment. Plaintext
    // never enters this layer: the value arrives as the
    // provider envelope (`value_ciphertext`) from the route.

    /// Fetch one secret proposal by company + id. Signature:
    /// `get_secret_proposal(&self, company_id: Uuid,
    /// proposal_id: Uuid)
    /// -> StoreResult<Option<SecretProposalRow>>` — `None`
    /// when no row matches (cross-company and missing ids are
    /// indistinguishable, mirroring the other scoped getters).
    pub async fn get_secret_proposal(
        &self,
        company_id: Uuid,
        proposal_id: Uuid,
    ) -> StoreResult<Option<SecretProposalRow>> {
        let row = sqlx::query(
            "SELECT id,company_id,kind,status,proposed_name,proposed_key,proposed_description,justification,value_ciphertext,value_fingerprint_sha256,value_length,secret_id,secret_proposal_id,target_type,target_id,config_path,projection_class,binding_target_policy_snapshot,proposer_ancestor_ids_snapshot,target_ancestor_ids_snapshot,proposed_by_agent_id,origin_issue_id,origin_run_id,interaction_id,resolved_by_user_id,resolved_at,resolution_reason,created_secret_id,applied_binding_config_path,ciphertext_scrubbed_at,expires_at,created_at,updated_at FROM company_secret_proposals \
             WHERE company_id = ? AND id = ?",
        )
        .bind(company_id.to_string())
        .bind(proposal_id.to_string())
        .fetch_optional(&self.pool)
        .await?;
        match row {
            Some(row) => Ok(Some(secret_proposal_row_from(&row)?)),
            None => Ok(None),
        }
    }

    /// Insert one secret proposal. Signature:
    /// `create_secret_proposal(&self, new: &NewSecretProposal)
    /// -> StoreResult<SecretProposalRow>` — a single INSERT
    /// (id generated here; `created_at` / `updated_at` /
    /// `expires_at` come from `new` verbatim, so the caller
    /// owns the stamps) and re-read; activity logging is the
    /// server's. CHECK/FK violations (including the 0043
    /// shape CHECK) map to `Conflict` via
    /// `constraint_conflict`.
    pub async fn create_secret_proposal(
        &self,
        new: &NewSecretProposal,
    ) -> StoreResult<SecretProposalRow> {
        let id = new_id();
        sqlx::query(
            "INSERT INTO company_secret_proposals (id, company_id, kind, status, \
             proposed_name, proposed_key, proposed_description, justification, \
             value_ciphertext, value_fingerprint_sha256, value_length, secret_id, \
             secret_proposal_id, target_type, target_id, config_path, \
             projection_class, binding_target_policy_snapshot, \
             proposer_ancestor_ids_snapshot, target_ancestor_ids_snapshot, \
             proposed_by_agent_id, origin_issue_id, origin_run_id, interaction_id, \
             resolved_by_user_id, resolved_at, resolution_reason, created_secret_id, \
             applied_binding_config_path, ciphertext_scrubbed_at, expires_at, \
             created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, \
             ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(id.to_string())
        .bind(new.company_id.to_string())
        .bind(&new.kind)
        .bind(&new.status)
        .bind(&new.proposed_name)
        .bind(&new.proposed_key)
        .bind(&new.proposed_description)
        .bind(&new.justification)
        .bind(&new.value_ciphertext)
        .bind(&new.value_fingerprint_sha256)
        .bind(new.value_length)
        .bind(new.secret_id.map(|value| value.to_string()))
        .bind(new.secret_proposal_id.map(|value| value.to_string()))
        .bind(&new.target_type)
        .bind(new.target_id.map(|value| value.to_string()))
        .bind(&new.config_path)
        .bind(&new.projection_class)
        .bind(&new.binding_target_policy_snapshot)
        .bind(&new.proposer_ancestor_ids_snapshot)
        .bind(&new.target_ancestor_ids_snapshot)
        .bind(new.proposed_by_agent_id.to_string())
        .bind(new.origin_issue_id.map(|value| value.to_string()))
        .bind(new.origin_run_id.to_string())
        .bind(new.interaction_id.map(|value| value.to_string()))
        .bind(&new.resolved_by_user_id)
        .bind(new.resolved_at.map(fmt_time))
        .bind(&new.resolution_reason)
        .bind(new.created_secret_id.map(|value| value.to_string()))
        .bind(&new.applied_binding_config_path)
        .bind(new.ciphertext_scrubbed_at.map(fmt_time))
        .bind(fmt_time(new.expires_at))
        .bind(fmt_time(new.created_at))
        .bind(fmt_time(new.updated_at))
        .execute(&self.pool)
        .await
        .map_err(|e| {
            constraint_conflict(
                e,
                format!(
                    "secret proposal for company {} violates a constraint",
                    new.company_id
                ),
            )
        })?;
        self.get_secret_proposal(new.company_id, id)
            .await?
            .ok_or_else(|| StoreError::NotFound(format!("secret proposal {id}")))
    }

    /// Pending-proposal count for one proposer (creation
    /// quota, upstream `creationQuotaDenial` pending arm).
    /// Signature: `count_pending_secret_proposals(&self,
    /// company_id: Uuid, agent_id: Uuid) -> StoreResult<i64>`
    /// — `status = 'pending'` rows proposed by this agent in
    /// this company.
    pub async fn count_pending_secret_proposals(
        &self,
        company_id: Uuid,
        agent_id: Uuid,
    ) -> StoreResult<i64> {
        let row = sqlx::query(
            "SELECT COUNT(*) AS n FROM company_secret_proposals \
             WHERE company_id = ? AND proposed_by_agent_id = ? AND status = 'pending'",
        )
        .bind(company_id.to_string())
        .bind(agent_id.to_string())
        .fetch_one(&self.pool)
        .await?;
        int(&row, "n")
    }

    /// Recent-proposal count for one proposer (creation
    /// quota rate arm). Signature:
    /// `count_recent_secret_proposals(&self, company_id:
    /// Uuid, agent_id: Uuid, since_rfc3339: &str)
    /// -> StoreResult<i64>` — rows of ANY status proposed by
    /// this agent with `created_at >= since` (normalized via
    /// `fmt_time(parse_time(..))`, cf.
    /// `count_routine_runs_since`); the server passes
    /// `now - 60s`.
    pub async fn count_recent_secret_proposals(
        &self,
        company_id: Uuid,
        agent_id: Uuid,
        since_rfc3339: &str,
    ) -> StoreResult<i64> {
        let since = fmt_time(parse_time("since", since_rfc3339)?);
        let row = sqlx::query(
            "SELECT COUNT(*) AS n FROM company_secret_proposals \
             WHERE company_id = ? AND proposed_by_agent_id = ? AND created_at >= ?",
        )
        .bind(company_id.to_string())
        .bind(agent_id.to_string())
        .bind(&since)
        .fetch_one(&self.pool)
        .await?;
        int(&row, "n")
    }

    /// Agent-visible proposals (upstream `listForAgent`).
    /// Signature: `list_secret_proposals_for_agent(&self,
    /// company_id: Uuid, agent_id: Uuid, limit: i64,
    /// offset: i64) -> StoreResult<Vec<SecretProposalRow>>`
    /// — rows in this company proposed by the agent OR
    /// binding proposals targeting the agent, ordered
    /// `created_at DESC, id DESC`.
    pub async fn list_secret_proposals_for_agent(
        &self,
        company_id: Uuid,
        agent_id: Uuid,
        limit: i64,
        offset: i64,
    ) -> StoreResult<Vec<SecretProposalRow>> {
        let rows = sqlx::query(
            "SELECT id,company_id,kind,status,proposed_name,proposed_key,proposed_description,justification,value_ciphertext,value_fingerprint_sha256,value_length,secret_id,secret_proposal_id,target_type,target_id,config_path,projection_class,binding_target_policy_snapshot,proposer_ancestor_ids_snapshot,target_ancestor_ids_snapshot,proposed_by_agent_id,origin_issue_id,origin_run_id,interaction_id,resolved_by_user_id,resolved_at,resolution_reason,created_secret_id,applied_binding_config_path,ciphertext_scrubbed_at,expires_at,created_at,updated_at FROM company_secret_proposals \
             WHERE company_id = ? \
             AND (proposed_by_agent_id = ? \
                  OR (kind = 'binding' AND target_id = ?)) \
             ORDER BY created_at DESC, id DESC LIMIT ? OFFSET ?",
        )
        .bind(company_id.to_string())
        .bind(agent_id.to_string())
        .bind(agent_id.to_string())
        .bind(limit)
        .bind(offset)
        .fetch_all(&self.pool)
        .await?;
        rows.iter().map(secret_proposal_row_from).collect()
    }

    /// Board proposal list (upstream `listForBoard`).
    /// Signature: `list_secret_proposals_for_board(&self,
    /// company_id: Uuid, status: Option<&str>,
    /// order_resolved: bool, limit: i64, offset: i64)
    /// -> StoreResult<Vec<SecretProposalRow>>` — `status`
    /// filters only when `Some` (any string; unknown matches
    /// nothing). Created order is `created_at DESC, id DESC`;
    /// resolved order puts resolved rows first by
    /// `resolved_at DESC`, then undecided rows, then
    /// `created_at DESC, id DESC` (`(resolved_at IS NULL)`
    /// sorts non-null first on SQLite — upstream
    /// `resolvedAt DESC NULLS LAST` + `createdAt DESC`).
    pub async fn list_secret_proposals_for_board(
        &self,
        company_id: Uuid,
        status: Option<&str>,
        order_resolved: bool,
        limit: i64,
        offset: i64,
    ) -> StoreResult<Vec<SecretProposalRow>> {
        let rows = match (status, order_resolved) {
            (Some(status), true) => {
                sqlx::query(
                    "SELECT id,company_id,kind,status,proposed_name,proposed_key,proposed_description,justification,value_ciphertext,value_fingerprint_sha256,value_length,secret_id,secret_proposal_id,target_type,target_id,config_path,projection_class,binding_target_policy_snapshot,proposer_ancestor_ids_snapshot,target_ancestor_ids_snapshot,proposed_by_agent_id,origin_issue_id,origin_run_id,interaction_id,resolved_by_user_id,resolved_at,resolution_reason,created_secret_id,applied_binding_config_path,ciphertext_scrubbed_at,expires_at,created_at,updated_at FROM company_secret_proposals \
                     WHERE company_id = ? AND status = ? \
                     ORDER BY (resolved_at IS NULL), resolved_at DESC, \
                     created_at DESC, id DESC LIMIT ? OFFSET ?",
                )
                .bind(company_id.to_string())
                .bind(status)
                .bind(limit)
                .bind(offset)
                .fetch_all(&self.pool)
                .await?
            }
            (Some(status), false) => {
                sqlx::query(
                    "SELECT id,company_id,kind,status,proposed_name,proposed_key,proposed_description,justification,value_ciphertext,value_fingerprint_sha256,value_length,secret_id,secret_proposal_id,target_type,target_id,config_path,projection_class,binding_target_policy_snapshot,proposer_ancestor_ids_snapshot,target_ancestor_ids_snapshot,proposed_by_agent_id,origin_issue_id,origin_run_id,interaction_id,resolved_by_user_id,resolved_at,resolution_reason,created_secret_id,applied_binding_config_path,ciphertext_scrubbed_at,expires_at,created_at,updated_at FROM company_secret_proposals \
                     WHERE company_id = ? AND status = ? \
                     ORDER BY created_at DESC, id DESC LIMIT ? OFFSET ?",
                )
                .bind(company_id.to_string())
                .bind(status)
                .bind(limit)
                .bind(offset)
                .fetch_all(&self.pool)
                .await?
            }
            (None, true) => {
                sqlx::query(
                    "SELECT id,company_id,kind,status,proposed_name,proposed_key,proposed_description,justification,value_ciphertext,value_fingerprint_sha256,value_length,secret_id,secret_proposal_id,target_type,target_id,config_path,projection_class,binding_target_policy_snapshot,proposer_ancestor_ids_snapshot,target_ancestor_ids_snapshot,proposed_by_agent_id,origin_issue_id,origin_run_id,interaction_id,resolved_by_user_id,resolved_at,resolution_reason,created_secret_id,applied_binding_config_path,ciphertext_scrubbed_at,expires_at,created_at,updated_at FROM company_secret_proposals \
                     WHERE company_id = ? \
                     ORDER BY (resolved_at IS NULL), resolved_at DESC, \
                     created_at DESC, id DESC LIMIT ? OFFSET ?",
                )
                .bind(company_id.to_string())
                .bind(limit)
                .bind(offset)
                .fetch_all(&self.pool)
                .await?
            }
            (None, false) => {
                sqlx::query(
                    "SELECT id,company_id,kind,status,proposed_name,proposed_key,proposed_description,justification,value_ciphertext,value_fingerprint_sha256,value_length,secret_id,secret_proposal_id,target_type,target_id,config_path,projection_class,binding_target_policy_snapshot,proposer_ancestor_ids_snapshot,target_ancestor_ids_snapshot,proposed_by_agent_id,origin_issue_id,origin_run_id,interaction_id,resolved_by_user_id,resolved_at,resolution_reason,created_secret_id,applied_binding_config_path,ciphertext_scrubbed_at,expires_at,created_at,updated_at FROM company_secret_proposals \
                     WHERE company_id = ? \
                     ORDER BY created_at DESC, id DESC LIMIT ? OFFSET ?",
                )
                .bind(company_id.to_string())
                .bind(limit)
                .bind(offset)
                .fetch_all(&self.pool)
                .await?
            }
        };
        rows.iter().map(secret_proposal_row_from).collect()
    }

    /// Transaction-bound ancestor walk (Phase 17 Y2 pin 4):
    /// the `reports_to` chain above `agent_id` inside
    /// `company_id`, nearest first, cycle-guarded (the start
    /// agent seeds the seen set; a missing or cross-company
    /// link ends the walk, mirroring upstream `ancestorIds`).
    /// A start agent absent in this company is
    /// `NotFound("Agent not found")`.
    async fn list_agent_ancestors_tx(
        conn: &mut sqlx::AnyConnection,
        company_id: Uuid,
        agent_id: Uuid,
    ) -> StoreResult<Vec<Uuid>> {
        let start = sqlx::query("SELECT reports_to FROM agents WHERE id = ? AND company_id = ?")
            .bind(agent_id.to_string())
            .bind(company_id.to_string())
            .fetch_optional(&mut *conn)
            .await?
            .ok_or_else(|| StoreError::NotFound("Agent not found".to_owned()))?;
        let mut seen: std::collections::BTreeSet<Uuid> = std::collections::BTreeSet::new();
        seen.insert(agent_id);
        let mut ancestors: Vec<Uuid> = Vec::new();
        let mut current = opt_uuid(&start, "reports_to")?;
        while let Some(next) = current {
            if !seen.insert(next) {
                break;
            }
            ancestors.push(next);
            let row = sqlx::query("SELECT reports_to FROM agents WHERE id = ? AND company_id = ?")
                .bind(next.to_string())
                .bind(company_id.to_string())
                .fetch_optional(&mut *conn)
                .await?;
            current = match row {
                Some(row) => opt_uuid(&row, "reports_to")?,
                None => None,
            };
        }
        Ok(ancestors)
    }

    /// Ancestor chain for one agent (upstream `ancestorIds`).
    /// Signature: `list_agent_ancestors(&self, company_id:
    /// Uuid, agent_id: Uuid) -> StoreResult<Vec<Uuid>>` —
    /// `reports_to` walk, nearest ancestor first, excluding
    /// the agent itself, cycle-guarded; `NotFound` when the
    /// agent is absent in this company.
    pub async fn list_agent_ancestors(
        &self,
        company_id: Uuid,
        agent_id: Uuid,
    ) -> StoreResult<Vec<Uuid>> {
        let mut tx = self.pool.begin().await?;
        let ancestors = Self::list_agent_ancestors_tx(&mut tx, company_id, agent_id).await?;
        tx.commit().await?;
        Ok(ancestors)
    }

    /// Origin issue for a run (proposal origin resolution,
    /// upstream `loadRunContext`). Signature:
    /// `get_issue_id_for_run(&self, company_id: Uuid,
    /// run_id: Uuid) -> StoreResult<Option<Uuid>>` — the
    /// first issue in this company (earliest `created_at`,
    /// then `id`) whose `execution_run_id` OR
    /// `checkout_run_id` is this run; `None` when no issue
    /// references the run in this company.
    pub async fn get_issue_id_for_run(
        &self,
        company_id: Uuid,
        run_id: Uuid,
    ) -> StoreResult<Option<Uuid>> {
        let row = sqlx::query(
            "SELECT id FROM issues \
             WHERE company_id = ? AND (execution_run_id = ? OR checkout_run_id = ?) \
             ORDER BY created_at ASC, id ASC LIMIT 1",
        )
        .bind(company_id.to_string())
        .bind(run_id.to_string())
        .bind(run_id.to_string())
        .fetch_optional(&self.pool)
        .await?;
        match row {
            Some(row) => Ok(Some(parse_uuid("id", &text(&row, "id")?)?)),
            None => Ok(None),
        }
    }

    /// Terminal transition for a pending proposal (reject /
    /// withdraw / expire; upstream `transition`). Signature:
    /// `transition_secret_proposal(&self, company_id: Uuid,
    /// proposal_id: Uuid, status: &str, resolved_by:
    /// Option<&str>, reason: Option<&str>)
    /// -> StoreResult<SecretProposalRow>` — `status` must be
    /// `rejected`, `withdrawn`, or `expired` (anything else is
    /// `InvalidData`). One transaction: a missing row is
    /// `NotFound("Secret proposal not found")`, a non-pending
    /// row is `Conflict("Only pending proposals can be
    /// resolved")`, and the pending-only CAS UPDATE stamps
    /// resolved/ciphertext-scrubbed fields (a lost race is
    /// `Conflict("Proposal is no longer pending")`). For a
    /// secret-kind row, pending dependents
    /// (`secret_proposal_id = id`) cascade to `rejected` in
    /// the same transaction with reason `Dependent secret
    /// proposal {id} was {status}` and the same resolved-by.
    /// Activity logging is the server's.
    pub async fn transition_secret_proposal(
        &self,
        company_id: Uuid,
        proposal_id: Uuid,
        status: &str,
        resolved_by: Option<&str>,
        reason: Option<&str>,
    ) -> StoreResult<SecretProposalRow> {
        if !matches!(status, "rejected" | "withdrawn" | "expired") {
            return Err(StoreError::InvalidData(
                "status".to_owned(),
                format!("unsupported secret proposal transition {status:?}"),
            ));
        }
        let mut tx = self.pool.begin().await?;
        let conn = &mut *tx;
        let existing = sqlx::query(
            "SELECT kind, status FROM company_secret_proposals \
             WHERE company_id = ? AND id = ?",
        )
        .bind(company_id.to_string())
        .bind(proposal_id.to_string())
        .fetch_optional(&mut *conn)
        .await?
        .ok_or_else(|| StoreError::NotFound("Secret proposal not found".to_owned()))?;
        if text(&existing, "status")? != "pending" {
            return Err(StoreError::Conflict(
                "Only pending proposals can be resolved".to_owned(),
            ));
        }
        let kind = text(&existing, "kind")?;
        let stamp = fmt_time(now());
        let updated = sqlx::query(
            "UPDATE company_secret_proposals \
             SET status = ?, resolved_by_user_id = ?, resolved_at = ?, \
             resolution_reason = ?, value_ciphertext = NULL, \
             ciphertext_scrubbed_at = ?, updated_at = ? \
             WHERE company_id = ? AND id = ? AND status = 'pending'",
        )
        .bind(status)
        .bind(resolved_by)
        .bind(&stamp)
        .bind(reason)
        .bind(&stamp)
        .bind(&stamp)
        .bind(company_id.to_string())
        .bind(proposal_id.to_string())
        .execute(&mut *conn)
        .await?;
        if updated.rows_affected() != 1 {
            return Err(StoreError::Conflict(
                "Proposal is no longer pending".to_owned(),
            ));
        }
        if kind == "secret" {
            sqlx::query(
                "UPDATE company_secret_proposals \
                 SET status = 'rejected', resolved_by_user_id = ?, \
                 resolved_at = ?, resolution_reason = ?, \
                 value_ciphertext = NULL, ciphertext_scrubbed_at = ?, \
                 updated_at = ? \
                 WHERE company_id = ? AND status = 'pending' \
                 AND secret_proposal_id = ?",
            )
            .bind(resolved_by)
            .bind(&stamp)
            .bind(format!(
                "Dependent secret proposal {proposal_id} was {status}"
            ))
            .bind(&stamp)
            .bind(&stamp)
            .bind(company_id.to_string())
            .bind(proposal_id.to_string())
            .execute(&mut *conn)
            .await?;
        }
        tx.commit().await?;
        self.get_secret_proposal(company_id, proposal_id)
            .await?
            .ok_or_else(|| StoreError::NotFound("Secret proposal not found".to_owned()))
    }

    /// Mark a pending proposal approved (upstream
    /// `markApproved`). Signature:
    /// `mark_secret_proposal_approved(&self, company_id:
    /// Uuid, proposal_id: Uuid, resolved_by: &str,
    /// created_secret_id: Option<Uuid>,
    /// applied_config_path: Option<&str>)
    /// -> StoreResult<SecretProposalRow>` — one CAS UPDATE
    /// `pending -> approved` stamping resolved fields and
    /// scrubbing `value_ciphertext`; a missing row is
    /// `NotFound("Secret proposal not found")` and a lost
    /// race / non-pending row is
    /// `Conflict("Proposal is no longer pending")`. Activity
    /// logging is the server's.
    pub async fn mark_secret_proposal_approved(
        &self,
        company_id: Uuid,
        proposal_id: Uuid,
        resolved_by: &str,
        created_secret_id: Option<Uuid>,
        applied_config_path: Option<&str>,
    ) -> StoreResult<SecretProposalRow> {
        let mut tx = self.pool.begin().await?;
        let conn = &mut *tx;
        let existing = sqlx::query(
            "SELECT id FROM company_secret_proposals \
             WHERE company_id = ? AND id = ?",
        )
        .bind(company_id.to_string())
        .bind(proposal_id.to_string())
        .fetch_optional(&mut *conn)
        .await?;
        if existing.is_none() {
            return Err(StoreError::NotFound("Secret proposal not found".to_owned()));
        }
        let stamp = fmt_time(now());
        let updated = sqlx::query(
            "UPDATE company_secret_proposals \
             SET status = 'approved', resolved_by_user_id = ?, \
             resolved_at = ?, created_secret_id = ?, \
             applied_binding_config_path = ?, value_ciphertext = NULL, \
             ciphertext_scrubbed_at = ?, updated_at = ? \
             WHERE company_id = ? AND id = ? AND status = 'pending'",
        )
        .bind(resolved_by)
        .bind(&stamp)
        .bind(created_secret_id.map(|id| id.to_string()))
        .bind(applied_config_path.map(str::to_owned))
        .bind(&stamp)
        .bind(&stamp)
        .bind(company_id.to_string())
        .bind(proposal_id.to_string())
        .execute(&mut *conn)
        .await?;
        if updated.rows_affected() != 1 {
            return Err(StoreError::Conflict(
                "Proposal is no longer pending".to_owned(),
            ));
        }
        tx.commit().await?;
        self.get_secret_proposal(company_id, proposal_id)
            .await?
            .ok_or_else(|| StoreError::NotFound("Secret proposal not found".to_owned()))
    }

    /// Approve a secret-kind proposal and create its company
    /// secret in ONE transaction (GAP-FIX closing the pinned
    /// Y17-4 two-step orphan race; upstream
    /// `applySecretApproval` + `markApproved` hold one lock +
    /// transaction). Signature:
    /// `apply_secret_proposal_approval(&self, company_id:
    /// Uuid, proposal_id: Uuid, resolved_by: &str,
    /// new_secret: NewSecret)
    /// -> StoreResult<(SecretRow, SecretProposalRow)>`
    /// — the caller has already decrypted the proposed value
    /// and computed both hashes (plaintext never enters the
    /// store). In-trx, before any mutation: missing proposal
    /// `NotFound("Secret proposal not found")`; non-secret
    /// kind `Conflict("Only secret proposals can create a
    /// secret")`; non-pending
    /// `Conflict("Proposal is no longer pending")`; expired
    /// `Conflict("Expired proposals cannot be approved")`.
    /// The `company_secrets` row and its version-1 row insert
    /// first (the proposal's `created_secret_id` FK points at
    /// the secret), then the pending CAS UPDATE scrubbing the
    /// ciphertext — any failure (lost CAS race, name
    /// uniqueness conflict) rolls the whole transaction back,
    /// so a lost resolve race never leaves an orphan secret
    /// and a failed insert never leaves an approved proposal
    /// without its secret. Provider/scope-shape
    /// refusals mirror `create_secret_wide` (`InvalidData`).
    pub async fn apply_secret_proposal_approval(
        &self,
        company_id: Uuid,
        proposal_id: Uuid,
        resolved_by: &str,
        new_secret: NewSecret,
    ) -> StoreResult<(SecretRow, SecretProposalRow)> {
        let provider = new_secret.provider.as_deref().unwrap_or("local_encrypted");
        if provider != "local_encrypted" {
            return Err(StoreError::InvalidData(
                "provider".to_owned(),
                format!("unsupported secret provider {provider:?}"),
            ));
        }
        if new_secret.scope != "company"
            || new_secret.owner_user_id.is_some()
            || new_secret.user_secret_definition_id.is_some()
            || new_secret.owner_agent_id.is_some()
            || new_secret.owner_project_id.is_some()
            || new_secret.owner_plugin_id.is_some()
        {
            return Err(StoreError::InvalidData(
                "scope".to_owned(),
                "company-scope secrets carry no owner references".to_owned(),
            ));
        }
        let key = new_secret
            .key
            .clone()
            .filter(|text| !text.trim().is_empty())
            .unwrap_or_else(|| new_secret.name.clone());
        let secret_id = new_id();
        let stamp = fmt_time(now());
        let material = serde_json::json!({ "ciphertext": new_secret.ciphertext }).to_string();
        let mut tx = self.pool.begin().await?;
        let conn = &mut *tx;
        let proposal_row = sqlx::query(
            "SELECT id,company_id,kind,status,proposed_name,proposed_key,proposed_description,justification,value_ciphertext,value_fingerprint_sha256,value_length,secret_id,secret_proposal_id,target_type,target_id,config_path,projection_class,binding_target_policy_snapshot,proposer_ancestor_ids_snapshot,target_ancestor_ids_snapshot,proposed_by_agent_id,origin_issue_id,origin_run_id,interaction_id,resolved_by_user_id,resolved_at,resolution_reason,created_secret_id,applied_binding_config_path,ciphertext_scrubbed_at,expires_at,created_at,updated_at FROM company_secret_proposals \
             WHERE company_id = ? AND id = ?",
        )
        .bind(company_id.to_string())
        .bind(proposal_id.to_string())
        .fetch_optional(&mut *conn)
        .await?
        .ok_or_else(|| StoreError::NotFound("Secret proposal not found".to_owned()))?;
        let proposal = secret_proposal_row_from(&proposal_row)?;
        if proposal.kind != "secret" {
            return Err(StoreError::Conflict(
                "Only secret proposals can create a secret".to_owned(),
            ));
        }
        if proposal.status != "pending" {
            return Err(StoreError::Conflict(
                "Proposal is no longer pending".to_owned(),
            ));
        }
        if proposal.expires_at <= now() {
            return Err(StoreError::Conflict(
                "Expired proposals cannot be approved".to_owned(),
            ));
        }
        // Insert before the CAS UPDATE: `created_secret_id`
        // FK-references the secret row, and SQLite checks FKs
        // immediately. Atomicity is unaffected — a lost CAS
        // (rows != 1) or any insert failure rolls back the
        // whole transaction, secret included.
        sqlx::query(
            "INSERT INTO company_secrets (id, company_id, name, scope, ciphertext, version, key, \
             provider, status, managed_mode, external_ref, provider_config_id, description, \
             owner_user_id, user_secret_definition_id, owner_agent_id, owner_project_id, \
             owner_plugin_id, created_by_user_id, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, 1, ?, ?, 'active', 'paperclip_managed', ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(secret_id.to_string())
        .bind(new_secret.company_id.to_string())
        .bind(&new_secret.name)
        .bind(&new_secret.scope)
        .bind(&new_secret.ciphertext)
        .bind(&key)
        .bind(provider)
        .bind(&new_secret.external_ref)
        .bind(&new_secret.provider_config_id)
        .bind(&new_secret.description)
        .bind(&new_secret.owner_user_id)
        .bind(&new_secret.user_secret_definition_id)
        .bind(&new_secret.owner_agent_id)
        .bind(&new_secret.owner_project_id)
        .bind(&new_secret.owner_plugin_id)
        .bind(&new_secret.created_by_user_id)
        .bind(&stamp)
        .bind(&stamp)
        .execute(&mut *conn)
        .await
        .map_err(|e| {
            constraint_conflict(
                e,
                format!(
                    "secret {}/{} already exists for this company",
                    new_secret.scope, new_secret.name
                ),
            )
        })?;
        sqlx::query(
            "INSERT INTO company_secret_versions (id, secret_id, version, material, value_sha256, \
             provider_version_ref, status, fingerprint_sha256, rotation_job_id, \
             created_by_agent_id, created_by_user_id, created_at, revoked_at) \
             VALUES (?, ?, 1, ?, ?, NULL, 'current', ?, NULL, NULL, ?, ?, NULL)",
        )
        .bind(new_id().to_string())
        .bind(secret_id.to_string())
        .bind(&material)
        .bind(&new_secret.value_sha256)
        .bind(&new_secret.fingerprint_sha256)
        .bind(&new_secret.created_by_user_id)
        .bind(&stamp)
        .execute(&mut *conn)
        .await?;
        let updated = sqlx::query(
            "UPDATE company_secret_proposals \
             SET status = 'approved', resolved_by_user_id = ?, \
             resolved_at = ?, created_secret_id = ?, \
             value_ciphertext = NULL, ciphertext_scrubbed_at = ?, \
             updated_at = ? \
             WHERE company_id = ? AND id = ? AND status = 'pending'",
        )
        .bind(resolved_by)
        .bind(&stamp)
        .bind(secret_id.to_string())
        .bind(&stamp)
        .bind(&stamp)
        .bind(company_id.to_string())
        .bind(proposal_id.to_string())
        .execute(&mut *conn)
        .await?;
        if updated.rows_affected() != 1 {
            return Err(StoreError::Conflict(
                "Proposal is no longer pending".to_owned(),
            ));
        }
        tx.commit().await?;
        let secret = self
            .get_secret(secret_id)
            .await?
            .ok_or_else(|| StoreError::NotFound(format!("secret {secret_id}")))?;
        let approved = self
            .get_secret_proposal(company_id, proposal_id)
            .await?
            .ok_or_else(|| StoreError::NotFound("Secret proposal not found".to_owned()))?;
        Ok((secret, approved))
    }

    /// Apply an approved binding proposal in one transaction
    /// (Phase 17 Y2 pin 4). Signature:
    /// `apply_secret_binding_approval(&self, company_id:
    /// Uuid, proposal_id: Uuid, secret_id: Uuid,
    /// resolved_by: &str) -> StoreResult<SecretProposalRow>`
    /// — the caller (server) has already resolved `secret_id`
    /// (direct ref, approved prerequisite, or cascade-created
    /// secret) and checked scope deferrals; this op re-reads
    /// the proposal in-trx and, with NO mutation before every
    /// check passes: missing proposal
    /// `NotFound("Secret proposal not found")`; non-binding /
    /// incomplete `Conflict("Binding proposal is
    /// incomplete")`; non-pending
    /// `Conflict("Only pending proposals can be resolved")`;
    /// expired `Conflict("Expired proposals cannot be
    /// approved")`; missing target
    /// `NotFound("Target agent not found")` (checked before
    /// the snapshot walk so a deleted target reports this);
    /// stale snapshot (policy snapshot is not
    /// `self_and_reports` allowing the target, or the CURRENT
    /// ancestor chain no longer allows it)
    /// `Conflict("Binding proposal target is no longer
    /// allowed by its proposal-time and current
    /// chain-of-command policy")`; secret missing /
    /// cross-company / inactive / soft-deleted
    /// `Conflict("Binding proposal secret is not active")`;
    /// adapter slot occupied by a non-blank, non-identical
    /// value `Conflict("Agent config path already exists:
    /// {configPath}")`; an existing binding row for a
    /// DIFFERENT secret `Conflict` (an existing row for the
    /// same secret is reused). On success, in the same tx:
    /// the target's `adapter_config` gains the `secret_ref`
    /// (single-column update — no wholesale agent update, no
    /// binding deletion), the `company_secret_bindings` row
    /// is inserted when absent (`version_selector='latest'`,
    /// `required=1`, `projection_class='unclassified'`), and
    /// the proposal flips approved with
    /// `applied_binding_config_path` set and ciphertext
    /// scrubbed. Activity logging is the server's.
    ///
    /// Phase 21 (coordinator amendment B21-1/B21-4, V1
    /// shape): a user-scope secret takes the declaration
    /// branch in the same serialized transaction
    /// (`BEGIN IMMEDIATE` / per-company advisory lock) —
    /// definition-active gate (NULL/inactive/deleted
    /// definition ⇒
    /// `Conflict("Binding proposal user secret definition
    /// is not active")`, zero writes) → the target's
    /// `adapter_config` gains the verbatim upstream
    /// `user_secret_ref` value (`{type, key, version:
    /// "latest", required: true, allowMissingOverride:
    /// false}`) → the declaration is upserted in-tx →
    /// NO `company_secret_bindings` row. The snapshot /
    /// target / secret-active / adapter-occupied gates
    /// are identical on both arms; expiry stays
    /// route-gated (this op re-checks it as before).
    pub async fn apply_secret_binding_approval(
        &self,
        company_id: Uuid,
        proposal_id: Uuid,
        secret_id: Uuid,
        resolved_by: &str,
    ) -> StoreResult<SecretProposalRow> {
        // Serialized begin (Phase 21 amendment; Phase-20
        // `rename_company_skill` house pattern): the
        // guard-then-write sequence below must not race a
        // concurrent apply on stale reads.
        let mut tx = if self.sqlite {
            self.pool.begin_with("BEGIN IMMEDIATE").await?
        } else {
            let mut tx = self.pool.begin().await?;
            sqlx::query("SELECT pg_advisory_xact_lock(hashtext(?)::bigint)")
                .bind(format!("apply_secret_binding_approval:{company_id}"))
                .execute(&mut *tx)
                .await?;
            tx
        };
        let conn = &mut *tx;
        let proposal_row = sqlx::query(
            "SELECT id,company_id,kind,status,proposed_name,proposed_key,proposed_description,justification,value_ciphertext,value_fingerprint_sha256,value_length,secret_id,secret_proposal_id,target_type,target_id,config_path,projection_class,binding_target_policy_snapshot,proposer_ancestor_ids_snapshot,target_ancestor_ids_snapshot,proposed_by_agent_id,origin_issue_id,origin_run_id,interaction_id,resolved_by_user_id,resolved_at,resolution_reason,created_secret_id,applied_binding_config_path,ciphertext_scrubbed_at,expires_at,created_at,updated_at FROM company_secret_proposals \
             WHERE company_id = ? AND id = ?",
        )
        .bind(company_id.to_string())
        .bind(proposal_id.to_string())
        .fetch_optional(&mut *conn)
        .await?
        .ok_or_else(|| StoreError::NotFound("Secret proposal not found".to_owned()))?;
        let proposal = secret_proposal_row_from(&proposal_row)?;
        let (Some(target_id), Some(config_path)) =
            (proposal.target_id, proposal.config_path.clone())
        else {
            return Err(StoreError::Conflict(
                "Binding proposal is incomplete".to_owned(),
            ));
        };
        if proposal.kind != "binding" {
            return Err(StoreError::Conflict(
                "Binding proposal is incomplete".to_owned(),
            ));
        }
        if proposal.status != "pending" {
            return Err(StoreError::Conflict(
                "Only pending proposals can be resolved".to_owned(),
            ));
        }
        if proposal.expires_at <= now() {
            return Err(StoreError::Conflict(
                "Expired proposals cannot be approved".to_owned(),
            ));
        }
        let target_row =
            sqlx::query("SELECT adapter_config FROM agents WHERE id = ? AND company_id = ?")
                .bind(target_id.to_string())
                .bind(company_id.to_string())
                .fetch_optional(&mut *conn)
                .await?
                .ok_or_else(|| StoreError::NotFound("Target agent not found".to_owned()))?;
        let adapter_config = json_text(&target_row, "adapter_config")?;
        let snapshot_ancestors = secret_proposal_snapshot_ids(
            &proposal.target_ancestor_ids_snapshot,
            "target_ancestor_ids_snapshot",
        )?;
        let snapshot_allowed = proposal.binding_target_policy_snapshot.as_deref()
            == Some("self_and_reports")
            && secret_proposal_target_allowed(
                proposal.proposed_by_agent_id,
                target_id,
                &snapshot_ancestors,
            );
        let current_ancestors = Self::list_agent_ancestors_tx(conn, company_id, target_id).await?;
        let current_allowed = secret_proposal_target_allowed(
            proposal.proposed_by_agent_id,
            target_id,
            &current_ancestors,
        );
        if !snapshot_allowed || !current_allowed {
            return Err(StoreError::Conflict(
                "Binding proposal target is no longer allowed by its proposal-time \
                 and current chain-of-command policy"
                    .to_owned(),
            ));
        }
        let secret_row = sqlx::query(
            "SELECT status, deleted_at, scope, user_secret_definition_id \
             FROM company_secrets \
             WHERE id = ? AND company_id = ?",
        )
        .bind(secret_id.to_string())
        .bind(company_id.to_string())
        .fetch_optional(&mut *conn)
        .await?;
        let secret_active = match &secret_row {
            Some(row) => text(row, "status")? == "active" && opt_text(row, "deleted_at")?.is_none(),
            None => false,
        };
        if !secret_active {
            return Err(StoreError::Conflict(
                "Binding proposal secret is not active".to_owned(),
            ));
        }
        // User-scope branch (amendment B21-1/B21-4): the
        // secret's definition must be live and `active`
        // in-company, else the verbatim upstream Conflict
        // with zero writes. The adapter value is the
        // verbatim upstream `user_secret_ref` naming the
        // definition KEY (never the secret id).
        let (secret_scope, secret_definition_id) = match &secret_row {
            Some(row) => (
                text(row, "scope")?,
                opt_text(row, "user_secret_definition_id")?,
            ),
            None => (String::new(), None),
        };
        let user_definition: Option<(Uuid, String)> = if secret_scope == "user" {
            let not_active = || {
                StoreError::Conflict(
                    "Binding proposal user secret definition is not active".to_owned(),
                )
            };
            let Some(definition_id) = secret_definition_id
                .as_deref()
                .and_then(|raw| Uuid::parse_str(raw).ok())
            else {
                return Err(not_active());
            };
            let definition_row = sqlx::query(
                "SELECT key, status, deleted_at FROM user_secret_definitions \
                 WHERE id = ? AND company_id = ?",
            )
            .bind(definition_id.to_string())
            .bind(company_id.to_string())
            .fetch_optional(&mut *conn)
            .await?;
            match definition_row {
                Some(row)
                    if text(&row, "status")? == "active"
                        && opt_text(&row, "deleted_at")?.is_none() =>
                {
                    Some((definition_id, text(&row, "key")?))
                }
                _ => return Err(not_active()),
            }
        } else {
            None
        };
        let binding_value = match &user_definition {
            Some((_, definition_key)) => serde_json::json!({
                "type": "user_secret_ref",
                "key": definition_key,
                "version": "latest",
                "required": true,
                "allowMissingOverride": false,
            }),
            None => serde_json::json!({
                "type": "secret_ref",
                "secretId": secret_id.to_string(),
                "version": "latest",
            }),
        };
        let mut merged = match adapter_config {
            Value::Object(record) => record,
            _ => serde_json::Map::new(),
        };
        let (namespace, key) = config_path
            .split_once('.')
            .unwrap_or((config_path.as_str(), ""));
        if namespace == "env" {
            let existing = merged
                .get("env")
                .and_then(Value::as_object)
                .and_then(|env| env.get(key));
            if !secret_proposal_config_is_blank(existing) && existing != Some(&binding_value) {
                return Err(StoreError::Conflict(format!(
                    "Agent config path already exists: {config_path}"
                )));
            }
            let env = merged
                .entry("env".to_owned())
                .or_insert_with(|| Value::Object(serde_json::Map::new()));
            if !env.is_object() {
                *env = Value::Object(serde_json::Map::new());
            }
            env.as_object_mut()
                .expect("env normalized to object")
                .insert(key.to_owned(), binding_value.clone());
        } else {
            let existing = merged.get(config_path.as_str());
            if !secret_proposal_config_is_blank(existing) && existing != Some(&binding_value) {
                return Err(StoreError::Conflict(format!(
                    "Agent config path already exists: {config_path}"
                )));
            }
            merged.insert(config_path.clone(), binding_value.clone());
        }
        let stamp = fmt_time(now());
        let agent_updated = sqlx::query(
            "UPDATE agents SET adapter_config = ?, updated_at = ? \
             WHERE id = ? AND company_id = ?",
        )
        .bind(Value::Object(merged).to_string())
        .bind(&stamp)
        .bind(target_id.to_string())
        .bind(company_id.to_string())
        .execute(&mut *conn)
        .await?;
        if agent_updated.rows_affected() != 1 {
            return Err(StoreError::NotFound("Target agent not found".to_owned()));
        }
        if let Some((definition_id, _)) = &user_definition {
            // Declaration arm (amendment B21-1): upsert the
            // declaration in-tx and write NO
            // `company_secret_bindings` row.
            let env_key = if key.is_empty() {
                config_path.as_str()
            } else {
                key
            };
            sqlx::query(
                "INSERT INTO user_secret_declarations (id, company_id, \
                 user_secret_definition_id, target_type, target_id, config_path, \
                 env_key, version_selector, required, allow_missing_override, \
                 label, created_at, updated_at) \
                 VALUES (?, ?, ?, ?, ?, ?, ?, 'latest', 1, 0, NULL, ?, ?) \
                 ON CONFLICT (company_id, target_type, target_id, config_path) \
                 DO UPDATE SET \
                 user_secret_definition_id = excluded.user_secret_definition_id, \
                 env_key = excluded.env_key, version_selector = 'latest', \
                 required = 1, allow_missing_override = 0, \
                 updated_at = excluded.updated_at",
            )
            .bind(new_id().to_string())
            .bind(company_id.to_string())
            .bind(definition_id.to_string())
            .bind(proposal.target_type.as_deref().unwrap_or("agent"))
            .bind(target_id.to_string())
            .bind(&config_path)
            .bind(env_key)
            .bind(&stamp)
            .bind(&stamp)
            .execute(&mut *conn)
            .await?;
        } else {
            let binding_row = sqlx::query(
                "SELECT secret_id FROM company_secret_bindings \
                 WHERE company_id = ? AND target_type = 'agent' \
                 AND target_id = ? AND config_path = ?",
            )
            .bind(company_id.to_string())
            .bind(target_id.to_string())
            .bind(&config_path)
            .fetch_optional(&mut *conn)
            .await?;
            match binding_row {
                Some(row) => {
                    if text(&row, "secret_id")? != secret_id.to_string() {
                        return Err(StoreError::Conflict(format!(
                            "secret binding already exists for config path {config_path} \
                             with a different secret"
                        )));
                    }
                }
                None => {
                    sqlx::query(
                        "INSERT INTO company_secret_bindings (id, company_id, secret_id, \
                         target_type, target_id, config_path, version_selector, \
                         required, label, projection_class, \
                         projection_allowlist_key, created_at, updated_at) \
                         VALUES (?, ?, ?, 'agent', ?, ?, 'latest', 1, NULL, \
                         'unclassified', NULL, ?, ?)",
                    )
                    .bind(new_id().to_string())
                    .bind(company_id.to_string())
                    .bind(secret_id.to_string())
                    .bind(target_id.to_string())
                    .bind(&config_path)
                    .bind(&stamp)
                    .bind(&stamp)
                    .execute(&mut *conn)
                    .await?;
                }
            }
        }
        let approved = sqlx::query(
            "UPDATE company_secret_proposals \
             SET status = 'approved', resolved_by_user_id = ?, \
             resolved_at = ?, applied_binding_config_path = ?, \
             value_ciphertext = NULL, ciphertext_scrubbed_at = ?, \
             updated_at = ? \
             WHERE company_id = ? AND id = ? AND status = 'pending'",
        )
        .bind(resolved_by)
        .bind(&stamp)
        .bind(&config_path)
        .bind(&stamp)
        .bind(&stamp)
        .bind(company_id.to_string())
        .bind(proposal_id.to_string())
        .execute(&mut *conn)
        .await?;
        if approved.rows_affected() != 1 {
            return Err(StoreError::Conflict(
                "Proposal is no longer pending".to_owned(),
            ));
        }
        tx.commit().await?;
        self.get_secret_proposal(company_id, proposal_id)
            .await?
            .ok_or_else(|| StoreError::NotFound("Secret proposal not found".to_owned()))
    }

    /// Due pending proposals for the lazy expiry sweep
    /// (Phase 17 Y2 pin 5; upstream `sweepExpired` selection).
    /// Signature: `sweep_expired_secret_proposals(&self,
    /// company_id: Option<Uuid>, now_rfc3339: &str, limit:
    /// i64) -> StoreResult<Vec<(Uuid, Uuid)>>` — pending rows
    /// with `expires_at <= now` (normalized via
    /// `fmt_time(parse_time(..))`), optionally company-scoped,
    /// ordered `expires_at ASC, id ASC`, bounded by `limit`;
    /// each pair is `(proposal_id, company_id)`. This op only
    /// SELECTS: the caller loops
    /// `transition_secret_proposal(.., "expired", None,
    /// Some("Pending proposal expired"))` per pair.
    pub async fn sweep_expired_secret_proposals(
        &self,
        company_id: Option<Uuid>,
        now_rfc3339: &str,
        limit: i64,
    ) -> StoreResult<Vec<(Uuid, Uuid)>> {
        let due = fmt_time(parse_time("now", now_rfc3339)?);
        let rows = match company_id {
            Some(company_id) => {
                sqlx::query(
                    "SELECT id, company_id FROM company_secret_proposals \
                     WHERE status = 'pending' AND expires_at <= ? \
                     AND company_id = ? \
                     ORDER BY expires_at ASC, id ASC LIMIT ?",
                )
                .bind(&due)
                .bind(company_id.to_string())
                .bind(limit)
                .fetch_all(&self.pool)
                .await?
            }
            None => {
                sqlx::query(
                    "SELECT id, company_id FROM company_secret_proposals \
                     WHERE status = 'pending' AND expires_at <= ? \
                     ORDER BY expires_at ASC, id ASC LIMIT ?",
                )
                .bind(&due)
                .bind(limit)
                .fetch_all(&self.pool)
                .await?
            }
        };
        let mut pairs = Vec::with_capacity(rows.len());
        for row in &rows {
            pairs.push((
                parse_uuid("id", &text(row, "id")?)?,
                parse_uuid("company_id", &text(row, "company_id")?)?,
            ));
        }
        Ok(pairs)
    }
    // -- webhook dedup (Phase 10 S8, migration 0027) -----------------

    pub async fn find_routine_run_by_delivery(
        &self,
        company_id: Uuid,
        routine_id: Uuid,
        trigger_id: Uuid,
        source: &str,
        idempotency_key: &str,
    ) -> StoreResult<Option<Value>> {
        let row = sqlx::query(
            "SELECT id,company_id,routine_id,trigger_id,source,status,triggered_at,responsible_user_id,idempotency_key,trigger_payload,linked_issue_id,failure_reason,routine_revision_id,dispatch_fingerprint,coalesced_into_run_id,completed_at,created_at,updated_at FROM routine_runs WHERE company_id = ? AND routine_id = ? \
             AND trigger_id = ? AND source = ? AND idempotency_key = ? \
             ORDER BY created_at ASC, id ASC",
        )
        .bind(company_id.to_string())
        .bind(routine_id.to_string())
        .bind(trigger_id.to_string())
        .bind(source)
        .bind(idempotency_key)
        .fetch_optional(&self.pool)
        .await?;
        match row {
            Some(row) => Ok(Some(routine_run_delivery_from(&row)?)),
            None => Ok(None),
        }
    }

    pub async fn count_routine_runs_since(
        &self,
        trigger_id: Uuid,
        since_rfc3339: &str,
    ) -> StoreResult<i64> {
        let since = fmt_time(parse_time("since", since_rfc3339)?);
        let row = sqlx::query(
            "SELECT COUNT(*) AS n FROM routine_runs \
             WHERE trigger_id = ? AND created_at >= ?",
        )
        .bind(trigger_id.to_string())
        .bind(&since)
        .fetch_one(&self.pool)
        .await?;
        int(&row, "n")
    }

    // -- skills widening (Phase 10 S7, migration 0028) ----------------

    pub async fn set_skill_star(
        &self,
        company_id: Uuid,
        skill_id: Uuid,
        actor_kind: &str,
        actor_id: &str,
        present: bool,
    ) -> StoreResult<Value> {
        self.get_company_skill(company_id, skill_id).await?;
        if actor_kind != "agent" && actor_kind != "user" {
            return Err(p10_invalid("actorKind", "must be agent or user"));
        }
        let agent_text: Option<String> = if actor_kind == "agent" {
            Some(
                Uuid::parse_str(actor_id)
                    .map_err(|_| p10_invalid("actorId", "invalid agent uuid"))?
                    .to_string(),
            )
        } else {
            None
        };
        let user_text: Option<String> = if actor_kind == "user" {
            Some(actor_id.to_owned())
        } else {
            None
        };
        let mut tx = self.pool.begin().await?;
        if present {
            sqlx::query(
                "INSERT INTO company_skill_stars (id, company_id, company_skill_id, agent_id, \
                 user_id, created_at) VALUES (?, ?, ?, ?, ?, ?) \
                 ON CONFLICT DO NOTHING",
            )
            .bind(new_id().to_string())
            .bind(company_id.to_string())
            .bind(skill_id.to_string())
            .bind(&agent_text)
            .bind(&user_text)
            .bind(fmt_time(now()))
            .execute(&mut *tx)
            .await?;
        } else {
            sqlx::query(
                "DELETE FROM company_skill_stars WHERE company_id = ? AND company_skill_id = ? \
                 AND ((agent_id = ? AND ? IS NOT NULL) OR (user_id = ? AND ? IS NOT NULL))",
            )
            .bind(company_id.to_string())
            .bind(skill_id.to_string())
            .bind(&agent_text)
            .bind(&agent_text)
            .bind(&user_text)
            .bind(&user_text)
            .execute(&mut *tx)
            .await?;
        }
        let count_row = sqlx::query(
            "SELECT COUNT(*) AS n FROM company_skill_stars \
             WHERE company_id = ? AND company_skill_id = ?",
        )
        .bind(company_id.to_string())
        .bind(skill_id.to_string())
        .fetch_one(&mut *tx)
        .await?;
        let star_count = int(&count_row, "n")?;
        sqlx::query(
            "UPDATE company_skills SET star_count = ?, updated_at = ? \
             WHERE id = ? AND company_id = ?",
        )
        .bind(star_count)
        .bind(fmt_time(now()))
        .bind(skill_id.to_string())
        .bind(company_id.to_string())
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(serde_json::json!({
            "skillId": skill_id.to_string(),
            "starred": present,
            "starCount": star_count,
        }))
    }

    pub async fn list_skill_comments(
        &self,
        company_id: Uuid,
        skill_id: Uuid,
    ) -> StoreResult<Vec<Value>> {
        self.get_company_skill(company_id, skill_id).await?;
        let rows = sqlx::query(
            "SELECT id,company_id,company_skill_id,parent_comment_id,author_agent_id,author_user_id,body,deleted_at,created_at,updated_at FROM company_skill_comments \
             WHERE company_id = ? AND company_skill_id = ? AND deleted_at IS NULL \
             ORDER BY created_at ASC, id ASC",
        )
        .bind(company_id.to_string())
        .bind(skill_id.to_string())
        .fetch_all(&self.pool)
        .await?;
        rows.iter().map(skill_comment_from).collect()
    }

    pub async fn create_skill_comment(
        &self,
        company_id: Uuid,
        skill_id: Uuid,
        author_kind: &str,
        author_id: &str,
        body: &str,
        parent_comment_id: Option<Uuid>,
    ) -> StoreResult<Value> {
        self.get_company_skill(company_id, skill_id).await?;
        if author_kind != "agent" && author_kind != "user" {
            return Err(p10_invalid("authorKind", "must be agent or user"));
        }
        let (author_agent_id, author_user_id) = if author_kind == "agent" {
            (
                Some(
                    Uuid::parse_str(author_id)
                        .map_err(|_| p10_invalid("authorId", "invalid agent uuid"))?,
                ),
                None,
            )
        } else {
            (None, Some(author_id.to_owned()))
        };
        if let Some(parent_id) = parent_comment_id {
            let parent = sqlx::query(
                "SELECT id FROM company_skill_comments \
                 WHERE id = ? AND company_id = ? AND company_skill_id = ? \
                 AND deleted_at IS NULL",
            )
            .bind(parent_id.to_string())
            .bind(company_id.to_string())
            .bind(skill_id.to_string())
            .fetch_optional(&self.pool)
            .await?;
            if parent.is_none() {
                return Err(StoreError::NotFound(format!("parent comment {parent_id}")));
            }
        }
        let id = new_id();
        let stamp = fmt_time(now());
        sqlx::query(
            "INSERT INTO company_skill_comments (id, company_id, company_skill_id, \
             parent_comment_id, author_agent_id, author_user_id, body, deleted_at, \
             created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?, ?, NULL, ?, ?)",
        )
        .bind(id.to_string())
        .bind(company_id.to_string())
        .bind(skill_id.to_string())
        .bind(parent_comment_id.map(|u| u.to_string()))
        .bind(author_agent_id.map(|u| u.to_string()))
        .bind(&author_user_id)
        .bind(body)
        .bind(&stamp)
        .bind(&stamp)
        .execute(&self.pool)
        .await?;
        let row = sqlx::query("SELECT id,company_id,company_skill_id,parent_comment_id,author_agent_id,author_user_id,body,deleted_at,created_at,updated_at FROM company_skill_comments WHERE id = ?")
            .bind(id.to_string())
            .fetch_one(&self.pool)
            .await?;
        skill_comment_from(&row)
    }

    async fn skill_comment_row(
        &self,
        company_id: Uuid,
        skill_id: Uuid,
        comment_id: Uuid,
    ) -> StoreResult<sqlx::any::AnyRow> {
        sqlx::query(
            "SELECT id,company_id,company_skill_id,parent_comment_id,author_agent_id,author_user_id,body,deleted_at,created_at,updated_at FROM company_skill_comments \
             WHERE id = ? AND company_id = ? AND company_skill_id = ? \
             AND deleted_at IS NULL",
        )
        .bind(comment_id.to_string())
        .bind(company_id.to_string())
        .bind(skill_id.to_string())
        .fetch_optional(&self.pool)
        .await?
        .ok_or_else(|| StoreError::NotFound(format!("skill comment {comment_id}")))
    }

    pub async fn update_skill_comment(
        &self,
        company_id: Uuid,
        skill_id: Uuid,
        comment_id: Uuid,
        body: &str,
    ) -> StoreResult<Value> {
        self.skill_comment_row(company_id, skill_id, comment_id)
            .await?;
        sqlx::query("UPDATE company_skill_comments SET body = ?, updated_at = ? WHERE id = ?")
            .bind(body)
            .bind(fmt_time(now()))
            .bind(comment_id.to_string())
            .execute(&self.pool)
            .await?;
        let row = self
            .skill_comment_row(company_id, skill_id, comment_id)
            .await?;
        skill_comment_from(&row)
    }

    pub async fn delete_skill_comment(
        &self,
        company_id: Uuid,
        skill_id: Uuid,
        comment_id: Uuid,
    ) -> StoreResult<Value> {
        self.skill_comment_row(company_id, skill_id, comment_id)
            .await?;
        let stamp = fmt_time(now());
        sqlx::query(
            "UPDATE company_skill_comments SET deleted_at = ?, updated_at = ? WHERE id = ?",
        )
        .bind(&stamp)
        .bind(&stamp)
        .bind(comment_id.to_string())
        .execute(&self.pool)
        .await?;
        let row = sqlx::query("SELECT id,company_id,company_skill_id,parent_comment_id,author_agent_id,author_user_id,body,deleted_at,created_at,updated_at FROM company_skill_comments WHERE id = ?")
            .bind(comment_id.to_string())
            .fetch_one(&self.pool)
            .await?;
        skill_comment_from(&row)
    }

    pub async fn list_skill_versions(
        &self,
        company_id: Uuid,
        skill_id: Uuid,
    ) -> StoreResult<Vec<Value>> {
        self.get_company_skill(company_id, skill_id).await?;
        let rows = sqlx::query(
            "SELECT id,company_id,company_skill_id,revision_number,label,release_id,release_name,released_at,file_inventory_json,author_agent_id,author_user_id,created_at FROM company_skill_versions \
             WHERE company_id = ? AND company_skill_id = ? \
             ORDER BY revision_number DESC, created_at DESC, id DESC",
        )
        .bind(company_id.to_string())
        .bind(skill_id.to_string())
        .fetch_all(&self.pool)
        .await?;
        rows.iter().map(skill_version_from).collect()
    }

    pub async fn get_skill_version(
        &self,
        company_id: Uuid,
        skill_id: Uuid,
        version_id: Uuid,
    ) -> StoreResult<Value> {
        let row = sqlx::query(
            "SELECT id,company_id,company_skill_id,revision_number,label,release_id,release_name,released_at,file_inventory_json,author_agent_id,author_user_id,created_at FROM company_skill_versions \
             WHERE id = ? AND company_id = ? AND company_skill_id = ?",
        )
        .bind(version_id.to_string())
        .bind(company_id.to_string())
        .bind(skill_id.to_string())
        .fetch_optional(&self.pool)
        .await?
        .ok_or_else(|| StoreError::NotFound(format!("skill version {version_id}")))?;
        skill_version_from(&row)
    }

    fn skill_version_author(
        author_kind: &str,
        author_id: &str,
    ) -> StoreResult<(Option<Uuid>, Option<String>)> {
        match author_kind {
            "agent" => Ok((
                Some(
                    Uuid::parse_str(author_id)
                        .map_err(|_| p10_invalid("authorId", "invalid agent uuid"))?,
                ),
                None,
            )),
            "user" => Ok((None, Some(author_id.to_owned()))),
            other => Err(p10_invalid(
                "authorKind",
                format!("unsupported author kind {other}"),
            )),
        }
    }

    pub async fn create_skill_version_snapshot(
        &self,
        company_id: Uuid,
        skill_id: Uuid,
        label: Option<&str>,
        author_kind: &str,
        author_id: &str,
    ) -> StoreResult<Value> {
        let (author_agent_id, author_user_id) = Self::skill_version_author(author_kind, author_id)?;
        let mut tx = self.pool.begin().await?;
        let skill = sqlx::query("SELECT id,company_id,key,slug,name,description,markdown,categories_json,sharing_scope,created_at,updated_at,star_count,fork_count,current_version_id,forked_from_skill_id,forked_from_company_id FROM company_skills WHERE id = ? AND company_id = ?")
            .bind(skill_id.to_string())
            .bind(company_id.to_string())
            .fetch_optional(&mut *tx)
            .await?
            .ok_or_else(|| StoreError::NotFound(format!("company skill {skill_id}")))?;
        let markdown = text(&skill, "markdown")?;
        let max_row = sqlx::query(
            "SELECT COALESCE(MAX(revision_number), 0) AS n FROM company_skill_versions \
             WHERE company_id = ? AND company_skill_id = ?",
        )
        .bind(company_id.to_string())
        .bind(skill_id.to_string())
        .fetch_one(&mut *tx)
        .await?;
        let revision = int(&max_row, "n")? + 1;
        // Phase 12 S6a: snapshot the CURRENT inventory verbatim
        // (written files survive version creation); the
        // single-file SKILL.md inventory is only the fallback
        // for pre-version rows.
        let inventory = match opt_text(&skill, "current_version_id")? {
            Some(current_id) => {
                let current = sqlx::query(
                    "SELECT file_inventory_json FROM company_skill_versions \
                     WHERE id = ? AND company_id = ? AND company_skill_id = ?",
                )
                .bind(&current_id)
                .bind(company_id.to_string())
                .bind(skill_id.to_string())
                .fetch_optional(&mut *tx)
                .await?;
                match current {
                    Some(row) => json_text(&row, "file_inventory_json")?,
                    None => serde_json::json!([
                        { "path": "SKILL.md", "kind": "skill", "content": markdown }
                    ]),
                }
            }
            None => serde_json::json!([
                { "path": "SKILL.md", "kind": "skill", "content": markdown }
            ]),
        };
        let version_id = new_id();
        let stamp = fmt_time(now());
        sqlx::query(
            "INSERT INTO company_skill_versions (id, company_id, company_skill_id, \
             revision_number, label, release_id, release_name, released_at, \
             file_inventory_json, author_agent_id, author_user_id, created_at) \
             VALUES (?, ?, ?, ?, ?, NULL, NULL, NULL, ?, ?, ?, ?)",
        )
        .bind(version_id.to_string())
        .bind(company_id.to_string())
        .bind(skill_id.to_string())
        .bind(revision)
        .bind(label)
        .bind(p10_encode(&inventory)?)
        .bind(author_agent_id.map(|u| u.to_string()))
        .bind(&author_user_id)
        .bind(&stamp)
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "UPDATE company_skills SET current_version_id = ?, updated_at = ? WHERE id = ?",
        )
        .bind(version_id.to_string())
        .bind(&stamp)
        .bind(skill_id.to_string())
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        self.get_skill_version(company_id, skill_id, version_id)
            .await
    }

    /// Inventory-aware single-file publish (Phase 12 S6a): apply
    /// one file write (`entry: Some`, stored verbatim — the
    /// route owns base64/canonical validation from the wire
    /// body) or delete (`entry: None`) to the CURRENT version's
    /// `file_inventory_json`, mint a new revision, flip
    /// `current_version_id`, and sync `company_skills.markdown`
    /// when `path` is `SKILL.md`. DB-side backstops (the route
    /// validates first; these keep every entry path honest):
    /// snapshot-path shape, `executable=true` refused,
    /// normalized-path collisions refused, 10000-file /
    /// 100 MiB caps, SKILL.md delete refused, `expected_version_id`
    /// OCC (`Conflict` on mismatch). Entry shape mirrors the
    /// read side: `{path, kind?, content?, encoding?,
    /// executable?}`; a present `entry.path` must equal `path`.
    pub async fn publish_skill_file_version(
        &self,
        company_id: Uuid,
        skill_id: Uuid,
        path: &str,
        entry: Option<&Value>,
        expected_version_id: Option<Uuid>,
        label: Option<&str>,
        author_kind: &str,
        author_id: &str,
    ) -> StoreResult<Value> {
        fn bad_path() -> StoreError {
            StoreError::InvalidData("path".to_owned(), "invalid skill file path".to_owned())
        }
        fn normalize(raw: &str) -> String {
            raw.split('/')
                .filter(|part| !part.is_empty() && *part != ".")
                .collect::<Vec<_>>()
                .join("/")
        }
        const MAX_SKILL_FILES: usize = 10_000;
        const MAX_SKILL_BYTES: u64 = 100 * 1024 * 1024;
        let drive_prefix = path.len() >= 2
            && path.as_bytes()[0].is_ascii_alphabetic()
            && path.as_bytes()[1] == b':';
        let bad_segment = path
            .split('/')
            .any(|part| part.is_empty() || part == "." || part == "..");
        if path.is_empty()
            || path.starts_with('/')
            || path.contains('\\')
            || path.contains('\0')
            || drive_prefix
            || bad_segment
        {
            return Err(bad_path());
        }
        let markdown_sync: Option<String> = match entry {
            Some(value) => {
                let Some(map) = value.as_object() else {
                    return Err(StoreError::InvalidData(
                        "entry".to_owned(),
                        "skill file entry must be an object".to_owned(),
                    ));
                };
                if let Some(declared) = map.get("path").and_then(Value::as_str)
                    && declared != path
                {
                    return Err(StoreError::InvalidData(
                        "path".to_owned(),
                        "entry path does not match publish path".to_owned(),
                    ));
                }
                if map.get("executable").and_then(Value::as_bool) == Some(true) {
                    return Err(StoreError::InvalidData(
                        "executable".to_owned(),
                        "executable skill files are not accepted".to_owned(),
                    ));
                }
                if path == "SKILL.md" {
                    let Some(content) = map.get("content").and_then(Value::as_str) else {
                        return Err(StoreError::InvalidData(
                            "content".to_owned(),
                            "SKILL.md publish requires string content".to_owned(),
                        ));
                    };
                    Some(content.to_owned())
                } else {
                    None
                }
            }
            None => {
                if path == "SKILL.md" {
                    return Err(StoreError::InvalidData(
                        "path".to_owned(),
                        "SKILL.md cannot be deleted".to_owned(),
                    ));
                }
                None
            }
        };
        let (author_agent_id, author_user_id) = Self::skill_version_author(author_kind, author_id)?;
        let mut tx = self.pool.begin().await?;
        let skill = sqlx::query("SELECT id,company_id,key,slug,name,description,markdown,categories_json,sharing_scope,created_at,updated_at,star_count,fork_count,current_version_id,forked_from_skill_id,forked_from_company_id FROM company_skills WHERE id = ? AND company_id = ?")
            .bind(skill_id.to_string())
            .bind(company_id.to_string())
            .fetch_optional(&mut *tx)
            .await?
            .ok_or_else(|| StoreError::NotFound(format!("company skill {skill_id}")))?;
        let current_version_id = opt_uuid(&skill, "current_version_id")?;
        if let Some(expected) = expected_version_id
            && current_version_id != Some(expected)
        {
            return Err(StoreError::Conflict(
                "skill version conflict: expectedVersionId does not match the current version"
                    .to_owned(),
            ));
        }
        let mut inventory: Vec<Value> = match current_version_id {
            Some(current_id) => {
                let row = sqlx::query(
                    "SELECT file_inventory_json FROM company_skill_versions \
                     WHERE id = ? AND company_id = ? AND company_skill_id = ?",
                )
                .bind(current_id.to_string())
                .bind(company_id.to_string())
                .bind(skill_id.to_string())
                .fetch_optional(&mut *tx)
                .await?
                .ok_or_else(|| {
                    StoreError::InvalidData(
                        "currentVersionId".to_owned(),
                        "current skill version row is missing".to_owned(),
                    )
                })?;
                json_text(&row, "file_inventory_json")?
                    .as_array()
                    .cloned()
                    .unwrap_or_default()
            }
            None => serde_json::json!([
                { "path": "SKILL.md", "kind": "skill",
                  "content": text(&skill, "markdown")? }
            ])
            .as_array()
            .cloned()
            .unwrap_or_default(),
        };
        let existed = inventory
            .iter()
            .any(|item| item.get("path").and_then(Value::as_str) == Some(path));
        if entry.is_none() && !existed {
            return Err(StoreError::NotFound(format!("skill file {path}")));
        }
        inventory.retain(|item| item.get("path").and_then(Value::as_str) != Some(path));
        if let Some(value) = entry {
            let mut stored = value.clone();
            stored["path"] = Value::String(path.to_owned());
            inventory.push(stored);
        }
        let mut seen: std::collections::HashMap<String, String> = std::collections::HashMap::new();
        let mut total_bytes: u64 = 0;
        for item in &inventory {
            let Some(raw) = item.get("path").and_then(Value::as_str) else {
                continue;
            };
            let key = normalize(raw);
            if let Some(previous) = seen.insert(key, raw.to_owned()) {
                return Err(StoreError::InvalidData(
                    "path".to_owned(),
                    format!("skill file paths {previous} and {raw} collide after normalization"),
                ));
            }
            if let Some(content) = item.get("content").and_then(Value::as_str) {
                total_bytes += content.len() as u64;
            }
        }
        if inventory.len() > MAX_SKILL_FILES {
            return Err(StoreError::InvalidData(
                "fileInventory".to_owned(),
                format!("skill file count exceeds {MAX_SKILL_FILES}"),
            ));
        }
        if total_bytes > MAX_SKILL_BYTES {
            return Err(StoreError::InvalidData(
                "fileInventory".to_owned(),
                format!("skill inventory exceeds {MAX_SKILL_BYTES} bytes"),
            ));
        }
        let max_row = sqlx::query(
            "SELECT COALESCE(MAX(revision_number), 0) AS n FROM company_skill_versions \
             WHERE company_id = ? AND company_skill_id = ?",
        )
        .bind(company_id.to_string())
        .bind(skill_id.to_string())
        .fetch_one(&mut *tx)
        .await?;
        let revision = int(&max_row, "n")? + 1;
        let version_id = new_id();
        let stamp = fmt_time(now());
        sqlx::query(
            "INSERT INTO company_skill_versions (id, company_id, company_skill_id, \
             revision_number, label, release_id, release_name, released_at, \
             file_inventory_json, author_agent_id, author_user_id, created_at) \
             VALUES (?, ?, ?, ?, ?, NULL, NULL, NULL, ?, ?, ?, ?)",
        )
        .bind(version_id.to_string())
        .bind(company_id.to_string())
        .bind(skill_id.to_string())
        .bind(revision)
        .bind(label)
        .bind(p10_encode(&Value::Array(inventory))?)
        .bind(author_agent_id.map(|u| u.to_string()))
        .bind(&author_user_id)
        .bind(&stamp)
        .execute(&mut *tx)
        .await?;
        if let Some(markdown) = &markdown_sync {
            sqlx::query(
                "UPDATE company_skills SET markdown = ?, current_version_id = ?, \
                 updated_at = ? WHERE id = ? AND company_id = ?",
            )
            .bind(markdown)
            .bind(version_id.to_string())
            .bind(&stamp)
            .bind(skill_id.to_string())
            .bind(company_id.to_string())
            .execute(&mut *tx)
            .await?;
        } else {
            sqlx::query(
                "UPDATE company_skills SET current_version_id = ?, updated_at = ? \
                 WHERE id = ? AND company_id = ?",
            )
            .bind(version_id.to_string())
            .bind(&stamp)
            .bind(skill_id.to_string())
            .bind(company_id.to_string())
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        self.get_skill_version(company_id, skill_id, version_id)
            .await
    }

    /// Managed-DB skill create (Phase 12 S6a; Lane C deviation:
    /// the L-DB lane landed the publish/snapshot ops but not
    /// create/subset-update — coordinator to re-own at
    /// integration, Phase 11 Lane P pattern). Input keys:
    /// `key, slug, name, description? (string|null), markdown,
    /// categories? (string array), sharingScope?`. Inserts the
    /// skill plus an initial version (label "Initial version",
    /// single SKILL.md inventory) in one tx and returns the
    /// full row. Key clash -> Conflict.
    pub async fn create_company_skill_managed(
        &self,
        company_id: Uuid,
        input: &Value,
    ) -> StoreResult<Value> {
        self.get_company(company_id).await?;
        let required_str = |key: &str| -> StoreResult<String> {
            input
                .get(key)
                .and_then(Value::as_str)
                .map(str::to_owned)
                .ok_or_else(|| {
                    StoreError::InvalidData(key.to_owned(), "required string".to_owned())
                })
        };
        let key = required_str("key")?;
        let slug = required_str("slug")?;
        let name = required_str("name")?;
        let markdown = required_str("markdown")?;
        let description = match input.get("description") {
            None | Some(Value::Null) => None,
            Some(Value::String(text)) => Some(text.clone()),
            Some(_) => {
                return Err(StoreError::InvalidData(
                    "description".to_owned(),
                    "must be a string or null".to_owned(),
                ));
            }
        };
        let categories: Vec<String> = match input.get("categories") {
            None | Some(Value::Null) => Vec::new(),
            Some(Value::Array(items)) => items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect(),
            Some(_) => {
                return Err(StoreError::InvalidData(
                    "categories".to_owned(),
                    "must be an array of strings".to_owned(),
                ));
            }
        };
        let sharing_scope = input
            .get("sharingScope")
            .and_then(Value::as_str)
            .unwrap_or("company")
            .to_owned();
        let clash = sqlx::query("SELECT id FROM company_skills WHERE company_id = ? AND key = ?")
            .bind(company_id.to_string())
            .bind(&key)
            .fetch_optional(&self.pool)
            .await?;
        if clash.is_some() {
            return Err(StoreError::Conflict(
                "a skill with this key already exists in this company".to_owned(),
            ));
        }
        let mut tx = self.pool.begin().await?;
        let id = new_id();
        let stamp = fmt_time(now());
        let categories_json = serde_json::to_string(&Value::Array(
            categories
                .iter()
                .map(|c| Value::String(c.clone()))
                .collect(),
        ))
        .map_err(|e| StoreError::InvalidData("categories".to_owned(), e.to_string()))?;
        sqlx::query(
            "INSERT INTO company_skills (id, company_id, key, slug, name, description, \
             markdown, categories_json, sharing_scope, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(id.to_string())
        .bind(company_id.to_string())
        .bind(&key)
        .bind(&slug)
        .bind(&name)
        .bind(&description)
        .bind(&markdown)
        .bind(&categories_json)
        .bind(&sharing_scope)
        .bind(&stamp)
        .bind(&stamp)
        .execute(&mut *tx)
        .await
        .map_err(|e| {
            constraint_conflict(
                e,
                "a skill with this key already exists in this company".to_owned(),
            )
        })?;
        let inventory = serde_json::json!([
            { "path": "SKILL.md", "kind": "skill", "content": markdown }
        ]);
        let version_id = new_id();
        sqlx::query(
            "INSERT INTO company_skill_versions (id, company_id, company_skill_id, \
             revision_number, label, release_id, release_name, released_at, \
             file_inventory_json, author_agent_id, author_user_id, created_at) \
             VALUES (?, ?, ?, 1, 'Initial version', NULL, NULL, NULL, ?, NULL, NULL, ?)",
        )
        .bind(version_id.to_string())
        .bind(company_id.to_string())
        .bind(id.to_string())
        .bind(p10_encode(&inventory)?)
        .bind(&stamp)
        .execute(&mut *tx)
        .await?;
        sqlx::query("UPDATE company_skills SET current_version_id = ? WHERE id = ?")
            .bind(version_id.to_string())
            .bind(id.to_string())
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        self.get_company_skill(company_id, id).await
    }

    /// Skills subset update (Phase 12 S6a): only `description`
    /// (string|null), `categories` (string array), and
    /// `sharingScope` (string) patch keys apply; absent keys
    /// keep current values. Returns the full row.
    pub async fn update_company_skill_subset(
        &self,
        company_id: Uuid,
        skill_id: Uuid,
        patch: &Value,
    ) -> StoreResult<Value> {
        let current = self.get_company_skill(company_id, skill_id).await?;
        let description: Option<String> = match patch.get("description") {
            Some(Value::Null) => None,
            Some(Value::String(text)) => Some(text.clone()),
            Some(_) => {
                return Err(StoreError::InvalidData(
                    "description".to_owned(),
                    "must be a string or null".to_owned(),
                ));
            }
            None => current
                .get("description")
                .and_then(Value::as_str)
                .map(str::to_owned),
        };
        let categories_json = match patch.get("categories") {
            Some(Value::Array(items)) => {
                let strings: Vec<Value> = items
                    .iter()
                    .filter_map(Value::as_str)
                    .map(|text| Value::String(text.to_owned()))
                    .collect();
                serde_json::to_string(&Value::Array(strings))
                    .map_err(|e| StoreError::InvalidData("categories".to_owned(), e.to_string()))?
            }
            Some(_) => {
                return Err(StoreError::InvalidData(
                    "categories".to_owned(),
                    "must be an array of strings".to_owned(),
                ));
            }
            None => serde_json::to_string(
                &current
                    .get("categories")
                    .cloned()
                    .unwrap_or_else(|| serde_json::json!([])),
            )
            .map_err(|e| StoreError::InvalidData("categories".to_owned(), e.to_string()))?,
        };
        let sharing_scope = match patch.get("sharingScope") {
            Some(Value::String(text)) => text.clone(),
            Some(_) => {
                return Err(StoreError::InvalidData(
                    "sharingScope".to_owned(),
                    "must be a string".to_owned(),
                ));
            }
            None => current
                .get("sharingScope")
                .and_then(Value::as_str)
                .unwrap_or("company")
                .to_owned(),
        };
        let stamp = fmt_time(now());
        sqlx::query(
            "UPDATE company_skills SET description = ?, categories_json = ?, \
             sharing_scope = ?, updated_at = ? WHERE id = ? AND company_id = ?",
        )
        .bind(&description)
        .bind(&categories_json)
        .bind(&sharing_scope)
        .bind(&stamp)
        .bind(skill_id.to_string())
        .bind(company_id.to_string())
        .execute(&self.pool)
        .await?;
        self.get_company_skill(company_id, skill_id).await
    }

    /// Hard-delete one company skill (Phase 14 U3, contract
    /// section 5.3 pin 3): fetch-then-DELETE-then-return-row,
    /// mirroring `update_company_skill_subset`'s fetch. Signature:
    /// `delete_company_skill(company_id, skill_id) ->
    /// StoreResult<Value>`, returning the pre-delete row in the
    /// `get_company_skill` projection. Absent or cross-company is
    /// `NotFound` (via `get_company_skill`). The DELETE is the row
    /// only — no tombstone, no filesystem quarantine (Rust skills
    /// are DB-only); FK cascades fire per migration 0028
    /// (versions/stars/comments CASCADE, `forked_from_skill_id`
    /// SET NULL on children) and migration 0023 (responsibility
    /// links CASCADE). Guard ordering (protected pins, then agent
    /// usage) is the route lane's; this op is the store half.
    pub async fn delete_company_skill(
        &self,
        company_id: Uuid,
        skill_id: Uuid,
    ) -> StoreResult<Value> {
        let row = self.get_company_skill(company_id, skill_id).await?;
        sqlx::query("DELETE FROM company_skills WHERE id = ? AND company_id = ?")
            .bind(skill_id.to_string())
            .bind(company_id.to_string())
            .execute(&self.pool)
            .await?;
        Ok(row)
    }

    /// Bounded fail-closed protected-pin read (Phase 14 U3,
    /// contract section 5.3 pins 1+3). Signature:
    /// `heartbeat_skill_protected_pins(company_id) ->
    /// StoreResult<Option<Vec<String>>>`.
    ///
    /// A run is "active or recovering" when its status is NOT IN
    /// (`succeeded`, `failed`, `timed_out`, `cancelled`,
    /// `interrupted`) OR its `finished_at` IS NULL; terminal +
    /// finished runs never block. For every active/recovering run
    /// in the company, `context_snapshot.skillVersions` must be
    /// present and an object whose values are all UUID strings:
    /// absent/not-object/non-string/non-UUID anywhere returns
    /// `None` (fail-closed unknown — the route blocks the delete).
    /// Otherwise returns `Some(pins)` with every pin value
    /// collected across those runs (empty when there are no
    /// active/recovering runs or all pin sets are empty objects);
    /// the route intersects `pins` with the skill's
    /// `company_skill_versions` ids via `list_skill_versions`.
    pub async fn heartbeat_skill_protected_pins(
        &self,
        company_id: Uuid,
    ) -> StoreResult<Option<Vec<String>>> {
        let mut conn = self.pool.acquire().await?;
        Self::heartbeat_skill_protected_pins_on(&mut conn, company_id).await
    }

    /// Executor-generic body of `heartbeat_skill_protected_pins`
    /// (Phase 15 W1, contract section 5.1 pin 1): identical
    /// fail-closed semantics, run on the caller's connection so
    /// `delete_company_skill_guarded` re-reads the pins inside
    /// its transaction. The public signature above is unchanged
    /// (pool executor); its Phase-14 pins hold verbatim.
    async fn heartbeat_skill_protected_pins_on(
        conn: &mut sqlx::AnyConnection,
        company_id: Uuid,
    ) -> StoreResult<Option<Vec<String>>> {
        let rows = sqlx::query(
            "SELECT status, finished_at, context_snapshot \
             FROM heartbeat_runs WHERE company_id = ?",
        )
        .bind(company_id.to_string())
        .fetch_all(&mut *conn)
        .await?;
        const TERMINAL: [&str; 5] = [
            "succeeded",
            "failed",
            "timed_out",
            "cancelled",
            "interrupted",
        ];
        let mut pins: Vec<String> = Vec::new();
        for row in &rows {
            let status = text(row, "status")?;
            let finished_at = opt_text(row, "finished_at")?;
            if TERMINAL.contains(&status.as_str()) && finished_at.is_some() {
                continue;
            }
            let snapshot = opt_json_or_null(row, "context_snapshot")?;
            let Some(versions) = snapshot.get("skillVersions").and_then(Value::as_object) else {
                return Ok(None);
            };
            for value in versions.values() {
                let Some(pin) = value.as_str() else {
                    return Ok(None);
                };
                if Uuid::parse_str(pin).is_err() {
                    return Ok(None);
                }
                pins.push(pin.to_owned());
            }
        }
        Ok(Some(pins))
    }

    /// Guarded company-skill delete (Phase 15 W1, contract
    /// section 5.1 pin 1). Supersedes-not-removes the bare
    /// `delete_company_skill` above: that op stays byte-unchanged
    /// for its Phase-14 store pins, and this op is the only
    /// delete the route may wire. Signature:
    /// `delete_company_skill_guarded(company_id, skill_id) ->
    /// StoreResult<Value>`, returning the pre-delete row in the
    /// `get_company_skill` projection. ONE `pool.begin()`
    /// transaction, in this order: (1) SELECT the skill row
    /// in-company on the tx connection (absent/cross-company is
    /// `NotFound`; the pre-delete projection is captured here);
    /// (2) protected re-read INSIDE the tx via the
    /// executor-generic pin helper above — `None` pins
    /// (absent/malformed pin sets on any active/recovering run),
    /// or any pin naming one of the skill's
    /// `company_skill_versions` ids (SELECT inside the tx),
    /// is `StoreError::SkillProtected`; (3) usage re-read INSIDE
    /// the tx over `SELECT name, adapter_config FROM agents
    /// WHERE company_id = ?`, matched by
    /// `desired_entry_for_skill_config` — sorted names non-empty
    /// is `StoreError::SkillInUse(names)`; (4) DELETE on the tx,
    /// commit, return the pre-delete row. Protected precedes
    /// usage (upstream `assertUnused` order). Both guard verdicts
    /// are computed on the tx connection, never on pool reads:
    /// a handler-side precheck verdict computed before the tx
    /// would leave the usage-attach race in the handler-to-tx
    /// gap. Recorded residual (contract section 5.1 pin 4):
    /// sqlx `AnyPool` transactions are deferred on SQLite with
    /// no BEGIN IMMEDIATE/advisory substrate in this crate, so a
    /// narrow commit-window race remains on file stores (memory
    /// stores serialize fully on one connection); any guard hit
    /// is still a loud error with the row intact, never a fake
    /// success. The DELETE itself is the row only — FK cascades
    /// fire per migrations 0028/0023 exactly as the bare op.
    pub async fn delete_company_skill_guarded(
        &self,
        company_id: Uuid,
        skill_id: Uuid,
    ) -> StoreResult<Value> {
        let mut tx = self.pool.begin().await?;
        let conn = &mut *tx;
        let skill = sqlx::query("SELECT id,company_id,key,slug,name,description,markdown,categories_json,sharing_scope,created_at,updated_at,star_count,fork_count,current_version_id,forked_from_skill_id,forked_from_company_id FROM company_skills WHERE id = ? AND company_id = ?")
            .bind(skill_id.to_string())
            .bind(company_id.to_string())
            .fetch_optional(&mut *conn)
            .await?
            .ok_or_else(|| StoreError::NotFound(format!("company skill {skill_id}")))?;
        let pre_delete = company_skill_from(&skill)?;
        let source_key = text(&skill, "key")?;
        let source_slug = text(&skill, "slug")?;
        let source_id = text(&skill, "id")?;
        // (2) Protected recheck inside the tx (protected FIRST).
        let protected = match Self::heartbeat_skill_protected_pins_on(conn, company_id).await? {
            None => true,
            Some(pins) => {
                if pins.is_empty() {
                    false
                } else {
                    let version_rows = sqlx::query(
                        "SELECT id FROM company_skill_versions \
                         WHERE company_id = ? AND company_skill_id = ?",
                    )
                    .bind(company_id.to_string())
                    .bind(skill_id.to_string())
                    .fetch_all(&mut *conn)
                    .await?;
                    let mut hit = false;
                    for row in &version_rows {
                        if pins.contains(&text(row, "id")?) {
                            hit = true;
                            break;
                        }
                    }
                    hit
                }
            }
        };
        if protected {
            return Err(StoreError::SkillProtected);
        }
        // (3) Usage recheck inside the tx.
        let agent_rows =
            sqlx::query("SELECT name, adapter_config FROM agents WHERE company_id = ?")
                .bind(company_id.to_string())
                .fetch_all(&mut *conn)
                .await?;
        let mut in_use: Vec<String> = Vec::new();
        for row in &agent_rows {
            let Some(config) = opt_json(row, "adapter_config")? else {
                continue;
            };
            if desired_entry_for_skill_config(&config, &source_key, &source_slug, &source_id)
                .is_some()
            {
                in_use.push(text(row, "name")?);
            }
        }
        if !in_use.is_empty() {
            in_use.sort();
            return Err(StoreError::SkillInUse(in_use));
        }
        // (4) Delete, commit, return the pre-delete row.
        sqlx::query("DELETE FROM company_skills WHERE id = ? AND company_id = ?")
            .bind(skill_id.to_string())
            .bind(company_id.to_string())
            .execute(&mut *conn)
            .await?;
        tx.commit().await?;
        Ok(pre_delete)
    }

    pub async fn fork_skill_db_only(
        &self,
        company_id: Uuid,
        source_skill_id: Uuid,
        name: &str,
        slug: &str,
    ) -> StoreResult<Value> {
        let mut tx = self.pool.begin().await?;
        let source = sqlx::query("SELECT id,company_id,key,slug,name,description,markdown,categories_json,sharing_scope,created_at,updated_at,star_count,fork_count,current_version_id,forked_from_skill_id,forked_from_company_id FROM company_skills WHERE id = ? AND company_id = ?")
            .bind(source_skill_id.to_string())
            .bind(company_id.to_string())
            .fetch_optional(&mut *tx)
            .await?
            .ok_or_else(|| StoreError::NotFound(format!("company skill {source_skill_id}")))?;
        let key = format!("company/{company_id}/{slug}");
        let clash = sqlx::query("SELECT id FROM company_skills WHERE company_id = ? AND key = ?")
            .bind(company_id.to_string())
            .bind(&key)
            .fetch_optional(&mut *tx)
            .await?;
        if clash.is_some() {
            return Err(StoreError::Conflict(
                "a skill with this key already exists in this company".to_owned(),
            ));
        }
        let stamp = fmt_time(now());
        let id = new_id();
        sqlx::query(
            "INSERT INTO company_skills (id, company_id, key, slug, name, description, \
             markdown, categories_json, sharing_scope, star_count, fork_count, \
             current_version_id, forked_from_skill_id, forked_from_company_id, \
             created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, 0, 0, NULL, ?, ?, ?, ?)",
        )
        .bind(id.to_string())
        .bind(company_id.to_string())
        .bind(&key)
        .bind(slug)
        .bind(name)
        .bind(&opt_text(&source, "description")?)
        .bind(text(&source, "markdown")?)
        .bind(text(&source, "categories_json")?)
        .bind(text(&source, "sharing_scope")?)
        .bind(source_skill_id.to_string())
        .bind(company_id.to_string())
        .bind(&stamp)
        .bind(&stamp)
        .execute(&mut *tx)
        .await
        .map_err(|e| {
            constraint_conflict(
                e,
                "a skill with this key already exists in this company".to_owned(),
            )
        })?;
        // Phase 12 S6a: fork copies the source CURRENT inventory
        // (fallback single-file markdown for pre-version rows).
        let inventory = match opt_text(&source, "current_version_id")? {
            Some(current_id) => {
                let current = sqlx::query(
                    "SELECT file_inventory_json FROM company_skill_versions \
                     WHERE id = ? AND company_id = ? AND company_skill_id = ?",
                )
                .bind(&current_id)
                .bind(company_id.to_string())
                .bind(source_skill_id.to_string())
                .fetch_optional(&mut *tx)
                .await?;
                match current {
                    Some(row) => json_text(&row, "file_inventory_json")?,
                    None => serde_json::json!([
                        { "path": "SKILL.md", "kind": "skill", "content": text(&source, "markdown")? }
                    ]),
                }
            }
            None => serde_json::json!([
                { "path": "SKILL.md", "kind": "skill", "content": text(&source, "markdown")? }
            ]),
        };
        let version_id = new_id();
        sqlx::query(
            "INSERT INTO company_skill_versions (id, company_id, company_skill_id, \
             revision_number, label, release_id, release_name, released_at, \
             file_inventory_json, author_agent_id, author_user_id, created_at) \
             VALUES (?, ?, ?, 1, NULL, NULL, NULL, NULL, ?, NULL, NULL, ?)",
        )
        .bind(version_id.to_string())
        .bind(company_id.to_string())
        .bind(id.to_string())
        .bind(p10_encode(&inventory)?)
        .bind(&stamp)
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "UPDATE company_skills SET current_version_id = ?, fork_count = fork_count + 1, \
             updated_at = ? WHERE id = ?",
        )
        .bind(version_id.to_string())
        .bind(&stamp)
        .bind(source_skill_id.to_string())
        .execute(&mut *tx)
        .await?;
        sqlx::query("UPDATE company_skills SET current_version_id = ? WHERE id = ?")
            .bind(version_id.to_string())
            .bind(id.to_string())
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        self.get_company_skill(company_id, id).await
    }

    /// DB-managed skill rename (Phase 20 B2, contract section
    /// 5.2 pin 3): bounded analogue of upstream managed-branch
    /// `renameSkill`. Signature:
    /// `rename_company_skill(company_id, skill_id, name,
    /// slug, expected_version_id) -> StoreResult<Value>`
    /// returning `{skill, previousName, previousSlug,
    /// previousKey, reassignments:[{agentId,
    /// previousSkillKey, nextSkillKey}]}`. `slug: None`
    /// derives from the (trimmed) name; a supplied slug that
    /// normalizes empty falls back to the name-derived slug
    /// (upstream `normalizeSkillSlug(slug) ??
    /// normalizeSkillSlug(name)` chain). ONE serialized
    /// transaction (`BEGIN IMMEDIATE` on SQLite, per-company
    /// `pg_advisory_xact_lock` on Postgres — the deferred-tx
    /// guard race would otherwise let concurrent renames pass
    /// OCC/collision on stale reads and silently lost-update):
    /// in-company select (absent/cross-company
    /// `NotFound`) → OCC (`Some(expected)` != current
    /// version, incl. NULL current, is `Conflict` with the
    /// upstream `managedContent.publish` message) → in-tx
    /// slug/key collision vs other skills (same `Conflict`
    /// message for both arms) → normalized no-op
    /// short-circuit (zero writes) → frontmatter `name:`
    /// rewrite in the markdown column + version disposition
    /// (coordinator amendment B20-A, upstream managed-publish
    /// semantics): rewritten `SKILL.md` content identical to
    /// the current version's inventory reuses that version
    /// (fields-only update); changed content appends revision
    /// max+1 and flips `current_version_id`; NULL-current and
    /// dangling-current rows mint revision 1 from the
    /// single-file markdown fallback (upstream managed 422
    /// not carried — recorded divergence) → agent
    /// `desiredSkills` rewrites for matching entries only
    /// (string stays string, object keeps `versionId` + all
    /// other fields; terminated agents included, id order).
    /// Slug normalization reuses
    /// `normalize_skill_slug_segment` (the Rust twin of
    /// upstream `normalizeAgentUrlKey`: trim, lowercase,
    /// non-`[a-z0-9]` runs collapse to `-`, edge `-` trimmed).
    pub async fn rename_company_skill(
        &self,
        company_id: Uuid,
        skill_id: Uuid,
        name: &str,
        slug: Option<&str>,
        expected_version_id: Option<Uuid>,
    ) -> StoreResult<Value> {
        // Serialized begin (Phase 20 security review, MEDIUM):
        // a deferred tx lets two concurrent renames both pass
        // the OCC/collision guards below on stale reads (lost
        // update, duplicate legacy slug, revision clash).
        // SQLite `BEGIN IMMEDIATE` takes the write lock up
        // front; Postgres takes a per-company transaction
        // advisory lock serializing renames in this company.
        let mut tx = if self.sqlite {
            self.pool.begin_with("BEGIN IMMEDIATE").await?
        } else {
            let mut tx = self.pool.begin().await?;
            sqlx::query("SELECT pg_advisory_xact_lock(hashtext(?)::bigint)")
                .bind(format!("rename_company_skill:{company_id}"))
                .execute(&mut *tx)
                .await?;
            tx
        };
        let conn = &mut *tx;
        let skill = sqlx::query("SELECT id,company_id,key,slug,name,description,markdown,categories_json,sharing_scope,created_at,updated_at,star_count,fork_count,current_version_id,forked_from_skill_id,forked_from_company_id FROM company_skills WHERE id = ? AND company_id = ?")
            .bind(skill_id.to_string())
            .bind(company_id.to_string())
            .fetch_optional(&mut *conn)
            .await?
            .ok_or_else(|| StoreError::NotFound(format!("company skill {skill_id}")))?;
        let previous_name = text(&skill, "name")?;
        let previous_slug = text(&skill, "slug")?;
        let previous_key = text(&skill, "key")?;
        let previous_markdown = text(&skill, "markdown")?;
        let current_version_id = opt_text(&skill, "current_version_id")?;

        let new_name = name.trim();
        let new_slug = slug
            .and_then(normalize_skill_slug_segment)
            .or_else(|| normalize_skill_slug_segment(new_name));
        let Some(new_slug) = new_slug.filter(|_| !new_name.is_empty()) else {
            return Err(StoreError::InvalidData(
                "name".to_owned(),
                "Skill name must contain at least one letter or number.".to_owned(),
            ));
        };
        let new_key = format!("company/{company_id}/{new_slug}");

        // OCC (pin 3 step 2): a supplied expectation must
        // equal the current version; NULL current mismatches.
        if let Some(expected) = expected_version_id {
            let current = current_version_id
                .as_deref()
                .and_then(|raw| Uuid::parse_str(raw).ok());
            if current != Some(expected) {
                return Err(StoreError::Conflict(
                    "Skill version changed. Read the current version before retrying.".to_owned(),
                ));
            }
        }

        // Collision (pin 3 step 3): another skill in this
        // company holding the slug or the key. One message
        // for both arms (upstream wording names the slug).
        let collision = sqlx::query(
            "SELECT id FROM company_skills \
             WHERE company_id = ? AND id != ? AND (slug = ? OR key = ?)",
        )
        .bind(company_id.to_string())
        .bind(skill_id.to_string())
        .bind(&new_slug)
        .bind(&new_key)
        .fetch_optional(&mut *conn)
        .await?;
        if collision.is_some() {
            return Err(StoreError::Conflict(format!(
                "A company skill with slug \"{new_slug}\" already exists."
            )));
        }

        // No-op short-circuit (pin 3 step 4): commit nothing.
        if new_name == previous_name && new_slug == previous_slug && new_key == previous_key {
            let current = company_skill_from(&skill)?;
            return Ok(serde_json::json!({
                "skill": current,
                "previousName": previous_name,
                "previousSlug": previous_slug,
                "previousKey": previous_key,
                "reassignments": [],
            }));
        }

        // Frontmatter rewrite + version disposition (pin 3
        // steps 5-6 as amended by coordinator ruling B20-A):
        // identical rewritten content reuses the current
        // version (upstream `reuseCurrentVersion` analogue);
        // changed content appends revision max+1 and flips
        // `current_version_id` (upstream managed publish);
        // NULL-current / dangling-current rows mint revision 1
        // from the single-file markdown fallback (publish
        // precedent `:20035-20042`). A missing `SKILL.md`
        // entry leaves the inventory untouched (reuse path).
        let rewritten_markdown = rewrite_frontmatter_name(&previous_markdown, new_name);
        let stamp = fmt_time(now());
        let mut append_inventory: Option<Value> = None;
        match &current_version_id {
            Some(current_id) => {
                let version_row = sqlx::query(
                    "SELECT file_inventory_json FROM company_skill_versions \
                     WHERE id = ? AND company_id = ? AND company_skill_id = ?",
                )
                .bind(current_id)
                .bind(company_id.to_string())
                .bind(skill_id.to_string())
                .fetch_optional(&mut *conn)
                .await?;
                match version_row {
                    Some(version_row) => {
                        let mut candidate = json_text(&version_row, "file_inventory_json")?;
                        let mut changed = false;
                        if let Some(entries) = candidate.as_array_mut() {
                            let mut seen_skill_md = false;
                            for entry in entries.iter_mut() {
                                let is_skill_md =
                                    entry.get("path").and_then(Value::as_str) == Some("SKILL.md");
                                if is_skill_md && !seen_skill_md {
                                    seen_skill_md = true;
                                    if let Some(object) = entry.as_object_mut() {
                                        let prior = object
                                            .get("content")
                                            .and_then(Value::as_str)
                                            .map(str::to_owned);
                                        if prior.as_deref() != Some(rewritten_markdown.as_str()) {
                                            object.insert(
                                                "content".to_owned(),
                                                Value::String(rewritten_markdown.clone()),
                                            );
                                            changed = true;
                                        }
                                    }
                                }
                            }
                        }
                        if changed {
                            append_inventory = Some(candidate);
                        }
                    }
                    None => {
                        append_inventory = Some(serde_json::json!([
                            { "path": "SKILL.md", "kind": "skill", "content": rewritten_markdown }
                        ]));
                    }
                }
            }
            None => {
                append_inventory = Some(serde_json::json!([
                    { "path": "SKILL.md", "kind": "skill", "content": rewritten_markdown }
                ]));
            }
        }
        let new_version_id: Option<String> = match &append_inventory {
            Some(inventory) => {
                let max_row = sqlx::query(
                    "SELECT COALESCE(MAX(revision_number), 0) AS n FROM company_skill_versions \
                     WHERE company_id = ? AND company_skill_id = ?",
                )
                .bind(company_id.to_string())
                .bind(skill_id.to_string())
                .fetch_one(&mut *conn)
                .await?;
                let revision = int(&max_row, "n")? + 1;
                let version_id = new_id();
                sqlx::query(
                    "INSERT INTO company_skill_versions (id, company_id, company_skill_id, \
                     revision_number, label, release_id, release_name, released_at, \
                     file_inventory_json, author_agent_id, author_user_id, created_at) \
                     VALUES (?, ?, ?, ?, ?, NULL, NULL, NULL, ?, ?, ?, ?)",
                )
                .bind(version_id.to_string())
                .bind(company_id.to_string())
                .bind(skill_id.to_string())
                .bind(revision)
                .bind(Option::<&str>::None)
                .bind(p10_encode(inventory)?)
                .bind(Option::<String>::None)
                .bind(Option::<String>::None)
                .bind(&stamp)
                .execute(&mut *conn)
                .await
                .map_err(|e| {
                    constraint_conflict(
                        e,
                        "Skill version changed. Read the current version before retrying."
                            .to_owned(),
                    )
                })?;
                Some(version_id.to_string())
            }
            None => None,
        };
        sqlx::query(
            "UPDATE company_skills SET name = ?, slug = ?, key = ?, markdown = ?, \
             current_version_id = COALESCE(?, current_version_id), \
             updated_at = ? WHERE id = ? AND company_id = ?",
        )
        .bind(new_name)
        .bind(&new_slug)
        .bind(&new_key)
        .bind(&rewritten_markdown)
        .bind(&new_version_id)
        .bind(&stamp)
        .bind(skill_id.to_string())
        .bind(company_id.to_string())
        .execute(&mut *conn)
        .await
        .map_err(|e| {
            constraint_conflict(
                e,
                format!("A company skill with slug \"{new_slug}\" already exists."),
            )
        })?;

        // Agent reassignments (pin 3 step 7): matcher gate,
        // then rewrite matching entries in place only.
        let source_id = text(&skill, "id")?;
        let source_key_norm = normalize_skill_key(&previous_key);
        let source_slug_norm = normalize_skill_key(&previous_slug);
        let last_segment = previous_key.rsplit('/').next().unwrap_or(&previous_key);
        let last_segment_norm = normalize_skill_key(last_segment);
        let source_id_norm = source_id.trim().to_lowercase();
        let agent_rows =
            sqlx::query("SELECT id, adapter_config FROM agents WHERE company_id = ? ORDER BY id")
                .bind(company_id.to_string())
                .fetch_all(&mut *conn)
                .await?;
        let mut reassignments: Vec<Value> = Vec::new();
        for row in &agent_rows {
            let Some(mut config) = opt_json(row, "adapter_config")? else {
                continue;
            };
            if desired_entry_for_skill_config(&config, &previous_key, &previous_slug, &source_id)
                .is_none()
            {
                continue;
            }
            let agent_id = text(row, "id")?;
            let mut changed = false;
            if let Some(desired) = config
                .get_mut("paperclipSkillSync")
                .and_then(|sync| sync.get_mut("desiredSkills"))
                .and_then(Value::as_array_mut)
            {
                for entry in desired.iter_mut() {
                    match entry {
                        Value::String(text_value) => {
                            if rename_entry_matches(
                                text_value,
                                &source_key_norm,
                                &source_slug_norm,
                                &last_segment_norm,
                                &source_id_norm,
                            ) {
                                *text_value = new_key.clone();
                                changed = true;
                            }
                        }
                        Value::Object(map) => {
                            let raw_key = map
                                .get("key")
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                                .to_owned();
                            if rename_entry_matches(
                                &raw_key,
                                &source_key_norm,
                                &source_slug_norm,
                                &last_segment_norm,
                                &source_id_norm,
                            ) {
                                map.insert("key".to_owned(), Value::String(new_key.clone()));
                                changed = true;
                            }
                        }
                        _ => {}
                    }
                }
            }
            if !changed {
                continue;
            }
            sqlx::query(
                "UPDATE agents SET adapter_config = ?, updated_at = ? \
                 WHERE id = ? AND company_id = ?",
            )
            .bind(config.to_string())
            .bind(&stamp)
            .bind(&agent_id)
            .bind(company_id.to_string())
            .execute(&mut *conn)
            .await?;
            reassignments.push(serde_json::json!({
                "agentId": agent_id,
                "previousSkillKey": previous_key,
                "nextSkillKey": new_key,
            }));
        }

        tx.commit().await?;
        let renamed = self.get_company_skill(company_id, skill_id).await?;
        Ok(serde_json::json!({
            "skill": renamed,
            "previousName": previous_name,
            "previousSlug": previous_slug,
            "previousKey": previous_key,
            "reassignments": reassignments,
        }))
    }

    // -- company skill policy (Phase 11 S6.2, migration 0032) -----
    //
    // Store+evaluate only: no gate wiring this phase (decision
    // D7). Document validation/evaluation lives in the server
    // pure module; these ops own persistence + OCC. No row is
    // the upstream open default, reported honestly with
    // `materialized: false` at revision 0.

    pub async fn get_skill_policy(&self, company_id: Uuid) -> StoreResult<Value> {
        let row = sqlx::query("SELECT company_id,schema_version,revision,default_effect,rules_json,created_at,updated_at FROM company_skill_policies WHERE company_id = ?")
            .bind(company_id.to_string())
            .fetch_optional(&self.pool)
            .await?;
        match row {
            Some(row) => Ok(serde_json::json!({
                "companyId": text(&row, "company_id")?,
                "schemaVersion": int(&row, "schema_version")?,
                "revision": int(&row, "revision")?,
                "defaultEffect": text(&row, "default_effect")?,
                "rules": json_text(&row, "rules_json")?,
                "materialized": true,
                "createdAt": text(&row, "created_at")?,
                "updatedAt": text(&row, "updated_at")?,
            })),
            None => Ok(serde_json::json!({
                "companyId": company_id.to_string(),
                "schemaVersion": 1,
                "revision": 0,
                "defaultEffect": "allow",
                "rules": [],
                "materialized": false,
            })),
        }
    }

    pub async fn replace_skill_policy(
        &self,
        company_id: Uuid,
        expected_revision: i64,
        document: &Value,
    ) -> StoreResult<Value> {
        if expected_revision < 0 {
            return Err(p10_invalid("expectedRevision", "must not be negative"));
        }
        let default_effect = p10_str(document, "defaultEffect")?
            .ok_or_else(|| p10_invalid("defaultEffect", "is required"))?;
        if !matches!(default_effect, "allow" | "deny") {
            return Err(p10_invalid("defaultEffect", "must be allow or deny"));
        }
        let schema_version = p10_i64(document, "schemaVersion")?.unwrap_or(1);
        let rules = match document.get("rules") {
            None | Some(Value::Null) => serde_json::json!([]),
            Some(v @ Value::Array(_)) => v.clone(),
            Some(_) => return Err(p10_invalid("rules", "must be an array")),
        };
        let stamp = fmt_time(now());
        let mut tx = self.pool.begin().await?;
        let current = sqlx::query_scalar::<_, i64>(
            "SELECT revision FROM company_skill_policies WHERE company_id = ?",
        )
        .bind(company_id.to_string())
        .fetch_optional(&mut *tx)
        .await?;
        let current_revision = current.unwrap_or(0);
        if current_revision != expected_revision {
            return Err(StoreError::Conflict(format!(
                "skill policy revision conflict: expected {expected_revision}, stored {current_revision}"
            )));
        }
        let next_revision = expected_revision + 1;
        if current.is_none() {
            // Insert-if-absent (expected_revision == 0 here).
            sqlx::query(
                "INSERT INTO company_skill_policies (company_id, schema_version, revision, \
                 default_effect, rules_json, created_at, updated_at) \
                 VALUES (?, ?, ?, ?, ?, ?, ?)",
            )
            .bind(company_id.to_string())
            .bind(schema_version)
            .bind(next_revision)
            .bind(default_effect)
            .bind(p10_encode(&rules)?)
            .bind(&stamp)
            .bind(&stamp)
            .execute(&mut *tx)
            .await
            .map_err(|e| {
                constraint_conflict(e, "skill policy was created concurrently; retry".to_owned())
            })?;
        } else {
            let updated = sqlx::query(
                "UPDATE company_skill_policies SET schema_version = ?, revision = ?, \
                 default_effect = ?, rules_json = ?, updated_at = ? \
                 WHERE company_id = ? AND revision = ?",
            )
            .bind(schema_version)
            .bind(next_revision)
            .bind(default_effect)
            .bind(p10_encode(&rules)?)
            .bind(&stamp)
            .bind(company_id.to_string())
            .bind(expected_revision)
            .execute(&mut *tx)
            .await?;
            if updated.rows_affected() != 1 {
                return Err(StoreError::Conflict(
                    "skill policy revision conflict".to_owned(),
                ));
            }
        }
        tx.commit().await?;
        self.get_skill_policy(company_id).await
    }

    pub async fn reset_skill_policy(&self, company_id: Uuid) -> StoreResult<bool> {
        let result = sqlx::query("DELETE FROM company_skill_policies WHERE company_id = ?")
            .bind(company_id.to_string())
            .execute(&self.pool)
            .await?;
        Ok(result.rows_affected() > 0)
    }
}

// -- document annotations (Phase 9 contract section 5.1, migration
//    0019) + reference mentions (section 5.2, migration 0020) --------
//
// Thread/comment inputs and outputs are Value JSON (pinned
// signatures carry no row structs). Accepted thread keys:
// `companyId, documentId` (required uuid strings) plus exactly
// one owner (`issueId` XOR `caseId`, Phase 12 S4 / migration
// 0037), `baseRevisionId?`, `baseRevisionNumber` (required),
// `anchorSelector` (or `selector` / `anchorSelectorJson`),
// `quote?`, `position?`, `prefix?`, `suffix?`, `status?`,
// `anchorState?`, `anchorConfidence?`, `anchorReason?`,
// `createdByAgentId?`, `createdByUserId?`, `createdByRunId?`.
// Derived quote/position/prefix/suffix columns fall back to the
// selector (`quote.exact/prefix/suffix`, `position`). Comment
// keys: `companyId, threadId, body` (+ optional author/run/
// issue-comment ids, optional `issueId`/`caseId`/`documentId`/
// `authorType` assertions that must equal the thread's —
// Phase 12 S4; stored owners always stamp from the thread and
// a comment bumps the thread `updated_at`). Phase 11 S1.6 supersedes the Phase 9
// section 5.3 store rule: the S1 handler resolves trust
// server-side and supplies the stamp as `sourceTrust`
// (object -> stored JSON text, null/absent -> NULL); raw body
// keys never reach this op.

impl Store {
    async fn annotation_document_company(
        &self,
        document_id: Uuid,
        company_id: Uuid,
    ) -> StoreResult<()> {
        let row = sqlx::query("SELECT company_id FROM documents WHERE id = ?")
            .bind(document_id.to_string())
            .fetch_optional(&self.pool)
            .await?;
        let conflict = || {
            StoreError::Conflict(format!(
                "referenced document {document_id} belongs to another company or does not exist"
            ))
        };
        let Some(row) = row else {
            return Err(conflict());
        };
        let owner = parse_uuid("company_id", &text(&row, "company_id")?)?;
        if owner != company_id {
            Err(conflict())
        } else {
            Ok(())
        }
    }

    async fn annotation_comments_for(
        &self,
        company_id: Uuid,
        thread_id: Uuid,
    ) -> StoreResult<Vec<Value>> {
        let rows = sqlx::query(
            "SELECT id,company_id,thread_id,issue_id,case_id,document_id,body,author_type,author_agent_id,author_user_id,created_by_run_id,issue_comment_id,source_trust,created_at,updated_at FROM document_annotation_comments \
             WHERE company_id = ? AND thread_id = ? ORDER BY created_at ASC, id ASC",
        )
        .bind(company_id.to_string())
        .bind(thread_id.to_string())
        .fetch_all(&self.pool)
        .await?;
        let mut out = Vec::with_capacity(rows.len());
        for row in &rows {
            let comment_id = parse_uuid("id", &text(row, "id")?)?;
            let mut comment = annotation_comment_from(row)?;
            let reactions = sqlx::query(
                "SELECT reaction, actor_type, actor_id FROM document_annotation_comment_reactions \
                 WHERE company_id = ? AND comment_id = ? AND removed_at IS NULL \
                 ORDER BY reaction ASC, actor_type ASC, actor_id ASC",
            )
            .bind(company_id.to_string())
            .bind(comment_id.to_string())
            .fetch_all(&self.pool)
            .await?;
            let mut reaction_values = Vec::with_capacity(reactions.len());
            for reaction in &reactions {
                reaction_values.push(serde_json::json!({
                    "reaction": text(reaction, "reaction")?,
                    "actorType": text(reaction, "actor_type")?,
                    "actorId": text(reaction, "actor_id")?,
                }));
            }
            comment["reactions"] = Value::Array(reaction_values);
            out.push(comment);
        }
        Ok(out)
    }

    pub async fn create_annotation_thread(&self, thread: &Value) -> StoreResult<Value> {
        let company_id = ann_required_uuid(thread, "companyId")?;
        // Phase 12 S4 (migration 0037): exactly one owner —
        // `issueId` XOR `caseId` (the 0037 CHECK is the backstop;
        // this error names the payload problem).
        let issue_id = ann_opt_uuid(thread, "issueId")?;
        let case_id = ann_opt_uuid(thread, "caseId")?;
        if issue_id.is_some() == case_id.is_some() {
            return Err(StoreError::InvalidData(
                "issueId/caseId".to_owned(),
                "exactly one owner (issueId xor caseId) is required".to_owned(),
            ));
        }
        let document_id = ann_required_uuid(thread, "documentId")?;
        let base_revision_number = thread
            .get("baseRevisionNumber")
            .and_then(Value::as_i64)
            .ok_or_else(|| {
                StoreError::InvalidData(
                    "baseRevisionNumber".to_owned(),
                    "required integer".to_owned(),
                )
            })?;
        if let Some(issue_id) = issue_id {
            self.validate_same_company_ref("issues", "issue", Some(issue_id), company_id)
                .await?;
        }
        if let Some(case_id) = case_id {
            self.validate_same_company_ref("cases", "case", Some(case_id), company_id)
                .await?;
        }
        self.annotation_document_company(document_id, company_id)
            .await?;
        let selector = ann_selector(thread);
        let status = thread
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or("open");
        if status != "open" && status != "resolved" {
            return Err(StoreError::InvalidData(
                "status".to_owned(),
                format!("unknown annotation thread status {status:?}"),
            ));
        }
        let id = match ann_opt_uuid(thread, "id")? {
            Some(id) => id,
            None => new_id(),
        };
        let stamp = fmt_time(now());
        sqlx::query(
            "INSERT INTO document_annotation_threads \
                 (id, company_id, issue_id, case_id, document_id, base_revision_id, base_revision_number, \
                  anchor_selector_json, quote, position_json, prefix, suffix, anchor_state, \
                  anchor_confidence, anchor_reason, status, created_by_agent_id, \
                  created_by_user_id, created_by_run_id, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(id.to_string())
        .bind(company_id.to_string())
        .bind(issue_id.map(|u| u.to_string()))
        .bind(case_id.map(|u| u.to_string()))
        .bind(document_id.to_string())
        .bind(ann_opt_uuid(thread, "baseRevisionId")?.map(|u| u.to_string()))
        .bind(base_revision_number)
        .bind(
            serde_json::to_string(&selector)
                .map_err(|e| StoreError::InvalidData("anchorSelector".to_owned(), e.to_string()))?,
        )
        .bind(ann_quote(thread, &selector))
        .bind(
            serde_json::to_string(&ann_position(thread, &selector))
                .map_err(|e| StoreError::InvalidData("position".to_owned(), e.to_string()))?,
        )
        .bind(ann_prefix(thread, &selector))
        .bind(ann_suffix(thread, &selector))
        .bind(
            thread
                .get("anchorState")
                .and_then(Value::as_str)
                .unwrap_or("matched"),
        )
        .bind(
            thread
                .get("anchorConfidence")
                .and_then(Value::as_str)
                .unwrap_or("exact"),
        )
        .bind(thread.get("anchorReason").and_then(Value::as_str))
        .bind(status)
        .bind(thread.get("createdByAgentId").and_then(Value::as_str))
        .bind(thread.get("createdByUserId").and_then(Value::as_str))
        .bind(thread.get("createdByRunId").and_then(Value::as_str))
        .bind(&stamp)
        .bind(&stamp)
        .execute(&self.pool)
        .await?;
        self.get_annotation_thread_row(company_id, id).await
    }

    async fn get_annotation_thread_row(
        &self,
        company_id: Uuid,
        thread_id: Uuid,
    ) -> StoreResult<Value> {
        let row = sqlx::query(
            "SELECT id,company_id,issue_id,case_id,document_id,base_revision_id,base_revision_number,anchor_selector_json,quote,position_json,prefix,suffix,anchor_state,anchor_confidence,anchor_reason,status,created_by_agent_id,created_by_user_id,created_by_run_id,resolved_by_actor_id,resolved_at,created_at,updated_at FROM document_annotation_threads WHERE company_id = ? AND id = ?",
        )
        .bind(company_id.to_string())
        .bind(thread_id.to_string())
        .fetch_optional(&self.pool)
        .await?
        .ok_or_else(|| StoreError::NotFound(format!("annotation thread {thread_id}")))?;
        annotation_thread_from(&row)
    }

    pub async fn list_annotation_threads(
        &self,
        company_id: Uuid,
        issue_id: Uuid,
        document_id: Uuid,
        status: Option<&str>,
        include_comments: bool,
    ) -> StoreResult<Vec<Value>> {
        let status_filter = match status {
            None | Some("all") => None,
            Some(s @ ("open" | "resolved")) => Some(s),
            Some(other) => {
                return Err(StoreError::InvalidData(
                    "status".to_owned(),
                    format!("unknown annotation thread status {other:?}"),
                ));
            }
        };
        let rows = sqlx::query(
            "SELECT id,company_id,issue_id,case_id,document_id,base_revision_id,base_revision_number,anchor_selector_json,quote,position_json,prefix,suffix,anchor_state,anchor_confidence,anchor_reason,status,created_by_agent_id,created_by_user_id,created_by_run_id,resolved_by_actor_id,resolved_at,created_at,updated_at FROM document_annotation_threads \
             WHERE company_id = ? AND issue_id = ? AND document_id = ? \
               AND (? IS NULL OR status = ?) \
             ORDER BY created_at ASC, id ASC",
        )
        .bind(company_id.to_string())
        .bind(issue_id.to_string())
        .bind(document_id.to_string())
        .bind(status_filter)
        .bind(status_filter)
        .fetch_all(&self.pool)
        .await?;
        let mut out = Vec::with_capacity(rows.len());
        for row in &rows {
            let mut thread = annotation_thread_from(row)?;
            if include_comments {
                let thread_id = parse_uuid("id", &text(row, "id")?)?;
                let comments = self.annotation_comments_for(company_id, thread_id).await?;
                thread["comments"] = Value::Array(comments);
            }
            out.push(thread);
        }
        Ok(out)
    }

    pub async fn get_annotation_thread(
        &self,
        company_id: Uuid,
        thread_id: Uuid,
    ) -> StoreResult<Value> {
        let mut thread = self
            .get_annotation_thread_row(company_id, thread_id)
            .await?;
        let comments = self.annotation_comments_for(company_id, thread_id).await?;
        thread["comments"] = Value::Array(comments);
        Ok(thread)
    }

    /// Case-owned threads for `(case, document)` (Phase 12 S4),
    /// newest-updated first (`updated_at DESC, id DESC` — the
    /// case-vertical ordering pin; the issue op keeps ASC).
    pub async fn list_case_annotation_threads(
        &self,
        company_id: Uuid,
        case_id: Uuid,
        document_id: Uuid,
        status: Option<&str>,
        include_comments: bool,
    ) -> StoreResult<Vec<Value>> {
        let status_filter = match status {
            None | Some("all") => None,
            Some(s @ ("open" | "resolved")) => Some(s),
            Some(other) => {
                return Err(StoreError::InvalidData(
                    "status".to_owned(),
                    format!("unknown annotation thread status {other:?}"),
                ));
            }
        };
        let rows = sqlx::query(
            "SELECT id,company_id,issue_id,case_id,document_id,base_revision_id,base_revision_number,anchor_selector_json,quote,position_json,prefix,suffix,anchor_state,anchor_confidence,anchor_reason,status,created_by_agent_id,created_by_user_id,created_by_run_id,resolved_by_actor_id,resolved_at,created_at,updated_at FROM document_annotation_threads \
             WHERE company_id = ? AND case_id = ? AND document_id = ? \
               AND (? IS NULL OR status = ?) \
             ORDER BY updated_at DESC, id DESC",
        )
        .bind(company_id.to_string())
        .bind(case_id.to_string())
        .bind(document_id.to_string())
        .bind(status_filter)
        .bind(status_filter)
        .fetch_all(&self.pool)
        .await?;
        let mut out = Vec::with_capacity(rows.len());
        for row in &rows {
            let mut thread = annotation_thread_from(row)?;
            if include_comments {
                let thread_id = parse_uuid("id", &text(row, "id")?)?;
                let comments = self.annotation_comments_for(company_id, thread_id).await?;
                thread["comments"] = Value::Array(comments);
            }
            out.push(thread);
        }
        Ok(out)
    }

    /// Open case-owned threads for `(case, document)` — the rows
    /// the case remap wiring recomputes anchors for.
    pub async fn list_open_case_annotation_threads(
        &self,
        company_id: Uuid,
        case_id: Uuid,
        document_id: Uuid,
    ) -> StoreResult<Vec<Value>> {
        let rows = sqlx::query(
            "SELECT id,company_id,issue_id,case_id,document_id,base_revision_id,base_revision_number,anchor_selector_json,quote,position_json,prefix,suffix,anchor_state,anchor_confidence,anchor_reason,status,created_by_agent_id,created_by_user_id,created_by_run_id,resolved_by_actor_id,resolved_at,created_at,updated_at FROM document_annotation_threads \
             WHERE company_id = ? AND case_id = ? AND document_id = ? AND status = 'open' \
             ORDER BY created_at ASC, id ASC",
        )
        .bind(company_id.to_string())
        .bind(case_id.to_string())
        .bind(document_id.to_string())
        .fetch_all(&self.pool)
        .await?;
        let mut out = Vec::with_capacity(rows.len());
        for row in &rows {
            out.push(annotation_thread_from(row)?);
        }
        Ok(out)
    }

    /// Open threads for `(issue, document)` — the rows the L2
    /// remap wiring recomputes anchors for on document PUT.
    pub async fn list_open_annotation_threads(
        &self,
        company_id: Uuid,
        issue_id: Uuid,
        document_id: Uuid,
    ) -> StoreResult<Vec<Value>> {
        let rows = sqlx::query(
            "SELECT id,company_id,issue_id,case_id,document_id,base_revision_id,base_revision_number,anchor_selector_json,quote,position_json,prefix,suffix,anchor_state,anchor_confidence,anchor_reason,status,created_by_agent_id,created_by_user_id,created_by_run_id,resolved_by_actor_id,resolved_at,created_at,updated_at FROM document_annotation_threads \
             WHERE company_id = ? AND issue_id = ? AND document_id = ? AND status = 'open' \
             ORDER BY created_at ASC, id ASC",
        )
        .bind(company_id.to_string())
        .bind(issue_id.to_string())
        .bind(document_id.to_string())
        .fetch_all(&self.pool)
        .await?;
        let mut out = Vec::with_capacity(rows.len());
        for row in &rows {
            out.push(annotation_thread_from(row)?);
        }
        Ok(out)
    }

    pub async fn add_annotation_comment(&self, comment: &Value) -> StoreResult<Value> {
        let company_id = ann_required_uuid(comment, "companyId")?;
        let thread_id = ann_required_uuid(comment, "threadId")?;
        let body = comment.get("body").and_then(Value::as_str).ok_or_else(|| {
            StoreError::InvalidData("body".to_owned(), "required string".to_owned())
        })?;
        // Thread must exist in this company (cross-company reads
        // as NotFound, never a raw FK error).
        let thread_row = self
            .get_annotation_thread_row(company_id, thread_id)
            .await?;
        // Phase 12 S4: optional owner/document assertions must
        // equal the thread's; the stored comment always stamps
        // the thread owners (never trusts the payload copy).
        for (key, column) in [
            ("issueId", "issueId"),
            ("caseId", "caseId"),
            ("documentId", "documentId"),
        ] {
            if let Some(want) = ann_opt_uuid(comment, key)? {
                let have = thread_row.get(column).and_then(Value::as_str);
                if have != Some(want.to_string().as_str()) {
                    return Err(StoreError::InvalidData(
                        key.to_owned(),
                        format!("does not match annotation thread {column}"),
                    ));
                }
            }
        }
        let author_agent = comment.get("authorAgentId").and_then(Value::as_str);
        let derived_author_type = if author_agent.is_some() {
            "agent"
        } else {
            "user"
        };
        if let Some(declared) = comment.get("authorType").and_then(Value::as_str) {
            if declared != "agent" && declared != "user" {
                return Err(StoreError::InvalidData(
                    "authorType".to_owned(),
                    format!("unknown annotation author type {declared:?}"),
                ));
            }
            if declared != derived_author_type {
                return Err(StoreError::InvalidData(
                    "authorType".to_owned(),
                    "does not match authorAgentId presence".to_owned(),
                ));
            }
        }
        let id = match ann_opt_uuid(comment, "id")? {
            Some(id) => id,
            None => new_id(),
        };
        // Phase 11 S1.6: caller supplies the server-resolved
        // stamp under `sourceTrust` (object -> JSON text,
        // null/absent -> NULL); anything else is refused loudly.
        let source_trust = match comment.get("sourceTrust") {
            None | Some(Value::Null) => None,
            Some(v @ Value::Object(_)) => Some(p10_encode(v)?),
            Some(_) => {
                return Err(StoreError::InvalidData(
                    "sourceTrust".to_owned(),
                    "must be an object or null".to_owned(),
                ));
            }
        };
        let stamp = fmt_time(now());
        sqlx::query(
            "INSERT INTO document_annotation_comments \
                 (id, company_id, thread_id, issue_id, case_id, document_id, body, \
                  author_type, author_agent_id, author_user_id, \
                  created_by_run_id, issue_comment_id, source_trust, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(id.to_string())
        .bind(company_id.to_string())
        .bind(thread_id.to_string())
        .bind(thread_row.get("issueId").and_then(Value::as_str))
        .bind(thread_row.get("caseId").and_then(Value::as_str))
        .bind(
            thread_row
                .get("documentId")
                .and_then(Value::as_str)
                .ok_or_else(|| {
                    StoreError::InvalidData(
                        "documentId".to_owned(),
                        "thread document missing".to_owned(),
                    )
                })?,
        )
        .bind(body)
        .bind(derived_author_type)
        .bind(comment.get("authorAgentId").and_then(Value::as_str))
        .bind(comment.get("authorUserId").and_then(Value::as_str))
        .bind(comment.get("createdByRunId").and_then(Value::as_str))
        .bind(ann_opt_uuid(comment, "issueCommentId")?.map(|u| u.to_string()))
        .bind(&source_trust)
        .bind(&stamp)
        .bind(&stamp)
        .execute(&self.pool)
        .await?;
        // Phase 12 S4: a new comment bumps the thread so the
        // case list (updated_at DESC) surfaces activity.
        sqlx::query(
            "UPDATE document_annotation_threads SET updated_at = ? \
             WHERE company_id = ? AND id = ?",
        )
        .bind(&stamp)
        .bind(company_id.to_string())
        .bind(thread_id.to_string())
        .execute(&self.pool)
        .await?;
        let row = sqlx::query(
            "SELECT id,company_id,thread_id,issue_id,case_id,document_id,body,author_type,author_agent_id,author_user_id,created_by_run_id,issue_comment_id,source_trust,created_at,updated_at FROM document_annotation_comments WHERE company_id = ? AND id = ?",
        )
        .bind(company_id.to_string())
        .bind(id.to_string())
        .fetch_one(&self.pool)
        .await?;
        let mut stored = annotation_comment_from(&row)?;
        stored["reactions"] = serde_json::json!([]);
        Ok(stored)
    }

    /// Set/clear one reaction. Returns the changed signal
    /// (Phase 12 S4): true only when the stored state actually
    /// flipped (new row, revived row, or a live row removed);
    /// idempotent re-sets and removing an absent reaction are
    /// false. Issue-vertical callers may ignore the bool.
    pub async fn set_annotation_reaction(
        &self,
        company_id: Uuid,
        comment_id: Uuid,
        reaction: &str,
        actor_type: &str,
        actor_id: &str,
        present: bool,
    ) -> StoreResult<bool> {
        if !matches!(reaction, "done" | "check" | "thumbs_up" | "question") {
            return Err(StoreError::InvalidData(
                "reaction".to_owned(),
                format!("unknown annotation reaction {reaction:?}"),
            ));
        }
        if actor_type != "agent" && actor_type != "user" {
            return Err(StoreError::InvalidData(
                "actorType".to_owned(),
                format!("unknown annotation actor type {actor_type:?}"),
            ));
        }
        let comment = sqlx::query(
            "SELECT id FROM document_annotation_comments WHERE company_id = ? AND id = ?",
        )
        .bind(company_id.to_string())
        .bind(comment_id.to_string())
        .fetch_optional(&self.pool)
        .await?;
        if comment.is_none() {
            return Err(StoreError::NotFound(format!(
                "annotation comment {comment_id}"
            )));
        }
        let stamp = fmt_time(now());
        if present {
            let existing = sqlx::query(
                "SELECT removed_at FROM document_annotation_comment_reactions \
                 WHERE company_id = ? AND comment_id = ? AND reaction = ? \
                   AND actor_type = ? AND actor_id = ?",
            )
            .bind(company_id.to_string())
            .bind(comment_id.to_string())
            .bind(reaction)
            .bind(actor_type)
            .bind(actor_id)
            .fetch_optional(&self.pool)
            .await?;
            let changed = match &existing {
                None => true,
                Some(row) => opt_text(row, "removed_at")?.is_some(),
            };
            sqlx::query(
                "INSERT INTO document_annotation_comment_reactions \
                     (id, company_id, comment_id, reaction, actor_type, actor_id, created_at, removed_at) \
                 VALUES (?, ?, ?, ?, ?, ?, ?, NULL) \
                 ON CONFLICT (comment_id, reaction, actor_type, actor_id) \
                 DO UPDATE SET removed_at = NULL",
            )
            .bind(new_id().to_string())
            .bind(company_id.to_string())
            .bind(comment_id.to_string())
            .bind(reaction)
            .bind(actor_type)
            .bind(actor_id)
            .bind(&stamp)
            .execute(&self.pool)
            .await?;
            Ok(changed)
        } else {
            let res = sqlx::query(
                "UPDATE document_annotation_comment_reactions SET removed_at = ? \
                 WHERE company_id = ? AND comment_id = ? AND reaction = ? \
                   AND actor_type = ? AND actor_id = ? AND removed_at IS NULL",
            )
            .bind(&stamp)
            .bind(company_id.to_string())
            .bind(comment_id.to_string())
            .bind(reaction)
            .bind(actor_type)
            .bind(actor_id)
            .execute(&self.pool)
            .await?;
            Ok(res.rows_affected() == 1)
        }
    }

    pub async fn update_annotation_thread_status(
        &self,
        company_id: Uuid,
        thread_id: Uuid,
        status: &str,
        actor_id: &str,
    ) -> StoreResult<Value> {
        if status != "open" && status != "resolved" {
            return Err(StoreError::InvalidData(
                "status".to_owned(),
                format!("unknown annotation thread status {status:?}"),
            ));
        }
        let stamp = fmt_time(now());
        let (resolved_by, resolved_at): (Option<&str>, Option<&str>) = if status == "resolved" {
            (Some(actor_id), Some(stamp.as_str()))
        } else {
            (None, None)
        };
        let result = sqlx::query(
            "UPDATE document_annotation_threads \
             SET status = ?, resolved_by_actor_id = ?, resolved_at = ?, updated_at = ? \
             WHERE company_id = ? AND id = ?",
        )
        .bind(status)
        .bind(resolved_by)
        .bind(resolved_at)
        .bind(&stamp)
        .bind(company_id.to_string())
        .bind(thread_id.to_string())
        .execute(&self.pool)
        .await?;
        if result.rows_affected() == 0 {
            return Err(StoreError::NotFound(format!(
                "annotation thread {thread_id}"
            )));
        }
        self.get_annotation_thread_row(company_id, thread_id).await
    }

    /// Persist precomputed anchor updates (`{threadId, anchor,
    /// anchorState, anchorConfidence, anchorReason}` per tuple,
    /// anchor logic stays in the caller's pure module). Missing
    /// or cross-company threads are skipped (remap races a
    /// delete); returns the updated rows in input order.
    pub async fn remap_open_annotation_threads(
        &self,
        company_id: Uuid,
        updates: &[(Uuid, Value)],
    ) -> StoreResult<Vec<Value>> {
        let mut tx = self.pool.begin().await?;
        let stamp = fmt_time(now());
        for (thread_id, update) in updates {
            let anchor = update
                .get("anchor")
                .cloned()
                .unwrap_or_else(|| serde_json::json!({}));
            let quote = ann_quote(update, &anchor);
            let prefix = ann_prefix(update, &anchor);
            let suffix = ann_suffix(update, &anchor);
            sqlx::query(
                "UPDATE document_annotation_threads \
                 SET anchor_selector_json = ?, quote = ?, position_json = ?, prefix = ?, suffix = ?, \
                     anchor_state = ?, anchor_confidence = ?, anchor_reason = ?, updated_at = ? \
                 WHERE company_id = ? AND id = ?",
            )
            .bind(serde_json::to_string(&anchor).map_err(|e| {
                StoreError::InvalidData("anchor".to_owned(), e.to_string())
            })?)
            .bind(&quote)
            .bind(
                serde_json::to_string(&ann_position(update, &anchor)).map_err(|e| {
                    StoreError::InvalidData("position".to_owned(), e.to_string())
                })?,
            )
            .bind(&prefix)
            .bind(&suffix)
            .bind(update.get("anchorState").and_then(Value::as_str).unwrap_or("matched"))
            .bind(update.get("anchorConfidence").and_then(Value::as_str).unwrap_or("exact"))
            .bind(update.get("anchorReason").and_then(Value::as_str))
            .bind(&stamp)
            .bind(company_id.to_string())
            .bind(thread_id.to_string())
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        let mut out = Vec::with_capacity(updates.len());
        for (thread_id, _) in updates {
            if let Ok(row) = self.get_annotation_thread_row(company_id, *thread_id).await {
                out.push(row);
            }
        }
        Ok(out)
    }

    /// Replace every mention row for one source tuple
    /// `(company, source issue, kind, record id, document key)`
    /// with `targets` (`(target issue, matched text)` pairs the
    /// caller resolved — this op never invents targets). Empty
    /// `targets` deletes the tuple's rows (document/comment
    /// delete sync). Duplicate and self targets are dropped.
    pub async fn replace_issue_reference_mentions(
        &self,
        company_id: Uuid,
        source_issue_id: Uuid,
        source_kind: &str,
        source_record_id: &str,
        document_key: Option<&str>,
        targets: &[(Uuid, String)],
    ) -> StoreResult<()> {
        if !matches!(
            source_kind,
            "title" | "description" | "comment" | "document"
        ) {
            return Err(StoreError::InvalidData(
                "sourceKind".to_owned(),
                format!("unknown reference source kind {source_kind:?}"),
            ));
        }
        self.validate_same_company_ref("issues", "source issue", Some(source_issue_id), company_id)
            .await?;
        let mut seen: std::collections::BTreeSet<Uuid> = std::collections::BTreeSet::new();
        let mut deduped: Vec<(Uuid, String)> = Vec::with_capacity(targets.len());
        for (target_id, matched_text) in targets {
            if *target_id == source_issue_id {
                continue;
            }
            if seen.insert(*target_id) {
                self.validate_same_company_ref(
                    "issues",
                    "target issue",
                    Some(*target_id),
                    company_id,
                )
                .await?;
                deduped.push((*target_id, matched_text.clone()));
            }
        }
        let stamp = fmt_time(now());
        let mut tx = self.pool.begin().await?;
        sqlx::query(
            "DELETE FROM issue_reference_mentions \
             WHERE company_id = ? AND source_issue_id = ? AND source_kind = ? \
               AND coalesce(source_record_id, '') = coalesce(?, '') \
               AND coalesce(document_key, '') = coalesce(?, '')",
        )
        .bind(company_id.to_string())
        .bind(source_issue_id.to_string())
        .bind(source_kind)
        .bind(source_record_id)
        .bind(document_key)
        .execute(&mut *tx)
        .await?;
        for (target_id, matched_text) in &deduped {
            sqlx::query(
                "INSERT INTO issue_reference_mentions \
                     (id, company_id, source_issue_id, target_issue_id, source_kind, \
                      source_record_id, document_key, matched_text, created_at) \
                 VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
            )
            .bind(new_id().to_string())
            .bind(company_id.to_string())
            .bind(source_issue_id.to_string())
            .bind(target_id.to_string())
            .bind(source_kind)
            .bind(source_record_id)
            .bind(document_key)
            .bind(matched_text)
            .bind(&stamp)
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        Ok(())
    }

    /// `{outbound, inbound}` mention tallies for one issue:
    /// `[{issueId, label, mentionCount}]` sorted mentionCount
    /// DESC then label ASC (label = related issue identifier,
    /// falling back to title, then id). Unknown issue reads as
    /// two empty lists; the caller loads the issue first.
    pub async fn list_issue_reference_summary(
        &self,
        company_id: Uuid,
        issue_id: Uuid,
    ) -> StoreResult<Value> {
        let outbound = sqlx::query(
            "SELECT m.target_issue_id AS issue_id, COUNT(*) AS mention_count, \
                    COALESCE(NULLIF(i.identifier, ''), i.title, i.id) AS label \
             FROM issue_reference_mentions m \
             JOIN issues i ON i.id = m.target_issue_id AND i.company_id = m.company_id \
             WHERE m.company_id = ? AND m.source_issue_id = ? \
             GROUP BY m.target_issue_id, i.identifier, i.title, i.id \
             ORDER BY mention_count DESC, label ASC, issue_id ASC",
        )
        .bind(company_id.to_string())
        .bind(issue_id.to_string())
        .fetch_all(&self.pool)
        .await?;
        let inbound = sqlx::query(
            "SELECT m.source_issue_id AS issue_id, COUNT(*) AS mention_count, \
                    COALESCE(NULLIF(i.identifier, ''), i.title, i.id) AS label \
             FROM issue_reference_mentions m \
             JOIN issues i ON i.id = m.source_issue_id AND i.company_id = m.company_id \
             WHERE m.company_id = ? AND m.target_issue_id = ? \
             GROUP BY m.source_issue_id, i.identifier, i.title, i.id \
             ORDER BY mention_count DESC, label ASC, issue_id ASC",
        )
        .bind(company_id.to_string())
        .bind(issue_id.to_string())
        .fetch_all(&self.pool)
        .await?;
        let summarize = |rows: &[sqlx::any::AnyRow]| -> StoreResult<Vec<Value>> {
            let mut out = Vec::with_capacity(rows.len());
            for row in rows {
                out.push(serde_json::json!({
                    "issueId": text(row, "issue_id")?,
                    "label": text(row, "label")?,
                    "mentionCount": int(row, "mention_count")?,
                }));
            }
            Ok(out)
        };
        Ok(serde_json::json!({
            "outbound": summarize(&outbound)?,
            "inbound": summarize(&inbound)?,
        }))
    }
}

/// One plugin-entity registry row (Phase 5 contract section 6B).
/// Timestamps are the store's canonical RFC3339 TEXT stamps.
#[derive(Debug, Clone)]
pub struct PluginEntityRow {
    pub id: Uuid,
    pub plugin_id: String,
    pub company_id: Option<Uuid>,
    pub entity_type: String,
    pub scope_kind: String,
    pub scope_id: Option<String>,
    pub external_id: Option<String>,
    pub title: Option<String>,
    pub status: Option<String>,
    pub data: Value,
    pub created_at: String,
    pub updated_at: String,
}

fn plugin_entity_from(row: &sqlx::any::AnyRow) -> StoreResult<PluginEntityRow> {
    Ok(PluginEntityRow {
        id: parse_uuid("id", &text(row, "id")?)?,
        plugin_id: text(row, "plugin_id")?,
        company_id: opt_uuid(row, "company_id")?,
        entity_type: text(row, "entity_type")?,
        scope_kind: text(row, "scope_kind")?,
        scope_id: opt_text(row, "scope_id")?,
        external_id: opt_text(row, "external_id")?,
        title: opt_text(row, "title")?,
        status: opt_text(row, "status")?,
        data: json_text(row, "data_json")?,
        created_at: text(row, "created_at")?,
        updated_at: text(row, "updated_at")?,
    })
}

/// One approval-comment row (Phase 7 contract section 6.1).
/// `author_user_id` is TEXT including the local-board sentinel.
#[derive(Debug, Clone)]
pub struct ApprovalCommentRow {
    pub id: Uuid,
    pub approval_id: Uuid,
    pub author_agent_id: Option<Uuid>,
    pub author_user_id: Option<String>,
    pub body: String,
    pub created_at: String,
}

fn approval_comment_from(row: &sqlx::any::AnyRow) -> StoreResult<ApprovalCommentRow> {
    Ok(ApprovalCommentRow {
        id: parse_uuid("id", &text(row, "id")?)?,
        approval_id: parse_uuid("approval_id", &text(row, "approval_id")?)?,
        author_agent_id: opt_uuid(row, "author_agent_id")?,
        author_user_id: opt_text(row, "author_user_id")?,
        body: text(row, "body")?,
        created_at: text(row, "created_at")?,
    })
}

fn ann_opt_uuid(value: &Value, key: &str) -> StoreResult<Option<Uuid>> {
    match value.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => {
            let raw = v.as_str().ok_or_else(|| {
                StoreError::InvalidData(key.to_owned(), "must be a uuid string".to_owned())
            })?;
            Ok(Some(Uuid::parse_str(raw).map_err(|_| {
                StoreError::InvalidData(key.to_owned(), raw.to_owned())
            })?))
        }
    }
}

fn ann_required_uuid(value: &Value, key: &str) -> StoreResult<Uuid> {
    ann_opt_uuid(value, key)?
        .ok_or_else(|| StoreError::InvalidData(key.to_owned(), "required uuid".to_owned()))
}

fn ann_selector(value: &Value) -> Value {
    value
        .get("anchorSelector")
        .or_else(|| value.get("selector"))
        .or_else(|| value.get("anchorSelectorJson"))
        .cloned()
        .unwrap_or_else(|| serde_json::json!({}))
}

fn ann_quote(value: &Value, selector: &Value) -> String {
    if let Some(quote) = value.get("quote").and_then(Value::as_str) {
        return quote.to_owned();
    }
    match selector.get("quote") {
        Some(Value::String(quote)) => quote.clone(),
        Some(quote) => quote
            .get("exact")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned(),
        None => String::new(),
    }
}

fn ann_position(value: &Value, selector: &Value) -> Value {
    value
        .get("position")
        .or_else(|| selector.get("position"))
        .cloned()
        .unwrap_or_else(|| serde_json::json!({}))
}

fn ann_prefix(value: &Value, selector: &Value) -> String {
    value
        .get("prefix")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .or_else(|| {
            selector
                .get("quote")
                .and_then(|q| q.get("prefix"))
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
        .unwrap_or_default()
}

fn ann_suffix(value: &Value, selector: &Value) -> String {
    value
        .get("suffix")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .or_else(|| {
            selector
                .get("quote")
                .and_then(|q| q.get("suffix"))
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
        .unwrap_or_default()
}

fn annotation_thread_from(row: &sqlx::any::AnyRow) -> StoreResult<Value> {
    Ok(serde_json::json!({
        "id": text(row, "id")?,
        "companyId": text(row, "company_id")?,
        "issueId": opt_text(row, "issue_id")?,
        "caseId": opt_text(row, "case_id")?,
        "documentId": text(row, "document_id")?,
        "baseRevisionId": opt_text(row, "base_revision_id")?,
        "baseRevisionNumber": int(row, "base_revision_number")?,
        "anchorSelector": json_text(row, "anchor_selector_json")?,
        "quote": text(row, "quote")?,
        "position": json_text(row, "position_json")?,
        "prefix": text(row, "prefix")?,
        "suffix": text(row, "suffix")?,
        "anchorState": text(row, "anchor_state")?,
        "anchorConfidence": text(row, "anchor_confidence")?,
        "anchorReason": opt_text(row, "anchor_reason")?,
        "status": text(row, "status")?,
        "createdByAgentId": opt_text(row, "created_by_agent_id")?,
        "createdByUserId": opt_text(row, "created_by_user_id")?,
        "createdByRunId": opt_text(row, "created_by_run_id")?,
        "resolvedByActorId": opt_text(row, "resolved_by_actor_id")?,
        "resolvedAt": opt_text(row, "resolved_at")?,
        "createdAt": text(row, "created_at")?,
        "updatedAt": text(row, "updated_at")?,
    }))
}

fn annotation_comment_from(row: &sqlx::any::AnyRow) -> StoreResult<Value> {
    Ok(serde_json::json!({
        "id": text(row, "id")?,
        "companyId": text(row, "company_id")?,
        "threadId": text(row, "thread_id")?,
        "issueId": opt_text(row, "issue_id")?,
        "caseId": opt_text(row, "case_id")?,
        "documentId": text(row, "document_id")?,
        "body": text(row, "body")?,
        "authorType": text(row, "author_type")?,
        "authorAgentId": opt_text(row, "author_agent_id")?,
        "authorUserId": opt_text(row, "author_user_id")?,
        "createdByRunId": opt_text(row, "created_by_run_id")?,
        "issueCommentId": opt_text(row, "issue_comment_id")?,
        "sourceTrust": opt_json_or_null(row, "source_trust")?,
        "createdAt": text(row, "created_at")?,
        "updatedAt": text(row, "updated_at")?,
    }))
}

fn company_skill_from(row: &sqlx::any::AnyRow) -> StoreResult<Value> {
    Ok(serde_json::json!({
        "id": text(row, "id")?,
        "companyId": text(row, "company_id")?,
        "key": text(row, "key")?,
        "slug": text(row, "slug")?,
        "name": text(row, "name")?,
        "description": opt_text(row, "description")?,
        "markdown": text(row, "markdown")?,
        "categories": json_text(row, "categories_json")?,
        "sharingScope": text(row, "sharing_scope")?,
        // Phase 10 widening (migration 0028): star/fork counters
        // and the current-version/fork pointers.
        "starCount": int(row, "star_count")?,
        "forkCount": int(row, "fork_count")?,
        "currentVersionId": opt_text(row, "current_version_id")?,
        "forkedFromSkillId": opt_text(row, "forked_from_skill_id")?,
        "forkedFromCompanyId": opt_text(row, "forked_from_company_id")?,
        "createdAt": text(row, "created_at")?,
        "updatedAt": text(row, "updated_at")?,
    }))
}

/// Compact execution-workspace projection (Phase 8 contract
/// section 3.4 read tier, mirroring upstream
/// `compactIssueExecutionWorkspace` minus `deliveryState`/`config`,
/// which have no columns in the minimal mirror). `runtimeServices`
/// is present only when the caller included services.
fn execution_workspace_value(
    row: &sqlx::any::AnyRow,
    runtime_services: Option<Vec<Value>>,
) -> StoreResult<Value> {
    let mut value = serde_json::json!({
        "id": text(row, "id")?,
        "companyId": text(row, "company_id")?,
        "projectId": opt_text(row, "project_id")?,
        "projectWorkspaceId": opt_text(row, "project_workspace_id")?,
        "sourceIssueId": opt_text(row, "source_issue_id")?,
        "mode": text(row, "mode")?,
        "strategyType": text(row, "strategy_type")?,
        "name": text(row, "name")?,
        "status": text(row, "status")?,
        "cwd": opt_text(row, "cwd")?,
        "repoUrl": opt_text(row, "repo_url")?,
        "baseRef": opt_text(row, "base_ref")?,
        "branchName": opt_text(row, "branch_name")?,
        "providerType": text(row, "provider_type")?,
        "providerRef": opt_text(row, "provider_ref")?,
        "derivedFromExecutionWorkspaceId": opt_text(row, "derived_from_execution_workspace_id")?,
        "lastUsedAt": opt_text(row, "last_used_at")?,
        "openedAt": opt_text(row, "opened_at")?,
        "closedAt": opt_text(row, "closed_at")?,
        "cleanupEligibleAt": opt_text(row, "cleanup_eligible_at")?,
        "cleanupReason": opt_text(row, "cleanup_reason")?,
        "metadata": opt_json(row, "metadata_json")?,
        "createdAt": text(row, "created_at")?,
        "updatedAt": text(row, "updated_at")?,
    });
    if let Some(services) = runtime_services
        && let Some(object) = value.as_object_mut()
    {
        object.insert("runtimeServices".to_owned(), Value::Array(services));
    }
    Ok(value)
}

/// Compact runtime-service projection (mirrors upstream
/// `compactIssueRuntimeService`). Server-private fields
/// (`stop_policy`, `exposure_handle`, `backend_url`) are stored
/// but never projected.
fn workspace_runtime_service_value(row: &sqlx::any::AnyRow) -> StoreResult<Value> {
    Ok(serde_json::json!({
        "id": text(row, "id")?,
        "companyId": text(row, "company_id")?,
        "projectId": opt_text(row, "project_id")?,
        "projectWorkspaceId": opt_text(row, "project_workspace_id")?,
        "executionWorkspaceId": opt_text(row, "execution_workspace_id")?,
        "issueId": opt_text(row, "issue_id")?,
        "scopeType": text(row, "scope_type")?,
        "scopeId": opt_text(row, "scope_id")?,
        "serviceName": text(row, "service_name")?,
        "status": text(row, "status")?,
        "lifecycle": text(row, "lifecycle")?,
        "reuseKey": opt_text(row, "reuse_key")?,
        "command": opt_text(row, "command")?,
        "cwd": opt_text(row, "cwd")?,
        "port": opt_int(row, "port")?,
        "url": opt_text(row, "url")?,
        "provider": text(row, "provider")?,
        "providerRef": opt_text(row, "provider_ref")?,
        "ownerAgentId": opt_text(row, "owner_agent_id")?,
        "startedByRunId": opt_text(row, "started_by_run_id")?,
        "lastUsedAt": opt_text(row, "last_used_at")?,
        "startedAt": opt_text(row, "started_at")?,
        "stoppedAt": opt_text(row, "stopped_at")?,
        "healthStatus": text(row, "health_status")?,
        "exposure": opt_json(row, "exposure_json")?,
        "configIndex": opt_int(row, "config_index")?,
        "createdAt": text(row, "created_at")?,
        "updatedAt": text(row, "updated_at")?,
    }))
}

fn interaction_value(row: &sqlx::any::AnyRow) -> StoreResult<Value> {
    Ok(serde_json::json!({
        "id": text(row, "id")?,
        "companyId": text(row, "company_id")?,
        "issueId": text(row, "issue_id")?,
        "kind": text(row, "kind")?,
        "status": text(row, "status")?,
        "continuationPolicy": text(row, "continuation_policy")?,
        "requestedResolverPolicy": text(row, "requested_resolver_policy")?,
        "effectiveResolverPolicy": text(row, "effective_resolver_policy")?,
        "resolverPolicyProvenance": text(row, "resolver_policy_provenance")?,
        "effectiveResolverPolicySource": text(row, "effective_resolver_policy_source")?,
        "idempotencyKey": opt_text(row, "idempotency_key")?,
        "originCommentIds": json_text(row, "origin_comment_ids")?,
        "sourceCommentId": opt_text(row, "source_comment_id")?,
        "sourceRunId": opt_text(row, "source_run_id")?,
        "title": opt_text(row, "title")?,
        "summary": opt_text(row, "summary")?,
        "createdByAgentId": opt_text(row, "created_by_agent_id")?,
        "addresseeAgentId": opt_text(row, "addressee_agent_id")?,
        "addresseeUserId": opt_text(row, "addressee_user_id")?,
        "createdByUserId": opt_text(row, "created_by_user_id")?,
        "resolvedByAgentId": opt_text(row, "resolved_by_agent_id")?,
        "resolvedByRunId": opt_text(row, "resolved_by_run_id")?,
        "resolvedByUserId": opt_text(row, "resolved_by_user_id")?,
        "payload": json_text(row, "payload")?,
        "result": opt_json(row, "result")?,
        "resolvedAt": opt_text(row, "resolved_at")?,
        "dismissedAt": opt_text(row, "dismissed_at")?,
        "dismissedByUserId": opt_text(row, "dismissed_by_user_id")?,
        "createdAt": text(row, "created_at")?,
        "updatedAt": text(row, "updated_at")?,
    }))
}

/// One environment registry row (Phase 7 contract section 6.1).
/// Timestamps are the store's canonical RFC3339 TEXT stamps;
/// stored JSON parses strictly (`InvalidJson` on bad text).
#[derive(Debug, Clone)]
pub struct EnvironmentRow {
    pub id: Uuid,
    pub name: String,
    pub description: Option<String>,
    pub driver: String,
    pub status: String,
    pub config: Value,
    pub env_vars: Value,
    pub metadata: Value,
    pub created_at: String,
    pub updated_at: String,
}

fn environment_from(row: &sqlx::any::AnyRow) -> StoreResult<EnvironmentRow> {
    Ok(EnvironmentRow {
        id: parse_uuid("id", &text(row, "id")?)?,
        name: text(row, "name")?,
        description: opt_text(row, "description")?,
        driver: text(row, "driver")?,
        status: text(row, "status")?,
        config: json_text(row, "config_json")?,
        env_vars: json_text(row, "env_vars_json")?,
        metadata: json_text(row, "metadata_json")?,
        created_at: text(row, "created_at")?,
        updated_at: text(row, "updated_at")?,
    })
}

/// One user-workspace-preference row (Phase 7 contract section 8.1).
/// Instance-wide per-user (no company scope; the path company is
/// audit context only at the route layer).
#[derive(Debug, Clone)]
pub struct WorkspacePreferenceRow {
    pub id: Uuid,
    pub user_id: Uuid,
    pub coordinator_workspace_enabled: bool,
    pub classic_workspace_enabled: bool,
    pub time_zone: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

fn workspace_preference_from(row: &sqlx::any::AnyRow) -> StoreResult<WorkspacePreferenceRow> {
    Ok(WorkspacePreferenceRow {
        id: parse_uuid("id", &text(row, "id")?)?,
        user_id: parse_uuid("user_id", &text(row, "user_id")?)?,
        coordinator_workspace_enabled: int(row, "coordinator_workspace_enabled")? != 0,
        classic_workspace_enabled: int(row, "classic_workspace_enabled")? != 0,
        time_zone: opt_text(row, "time_zone")?,
        created_at: text(row, "created_at")?,
        updated_at: text(row, "updated_at")?,
    })
}

fn run_from(row: &sqlx::any::AnyRow) -> StoreResult<HeartbeatRun> {
    Ok(HeartbeatRun {
        id: parse_uuid("id", &text(row, "id")?)?,
        company_id: parse_uuid("company_id", &text(row, "company_id")?)?,
        agent_id: parse_uuid("agent_id", &text(row, "agent_id")?)?,
        issue_id: opt_uuid(row, "issue_id")?,
        invocation_source: text(row, "invocation_source")?,
        status: status("status", &text(row, "status")?)?,
        started_at: opt_time(row, "started_at")?,
        finished_at: opt_time(row, "finished_at")?,
        error: opt_text(row, "error")?,
        exit_code: opt_int(row, "exit_code")?.map(|v| v as i32),
        usage_json: opt_json(row, "usage_json")?,
        result_json: opt_json(row, "result_json")?,
        created_at: parse_time("created_at", &text(row, "created_at")?)?,
        updated_at: parse_time("updated_at", &text(row, "updated_at")?)?,
    })
}

// -- chat channels (Phase 12 lane R1 bounded core, migration
//    0034): endpoints, conversations, deliveries, message links.
//    Mirrors upstream `chat_channels.ts` tables TEXT-style, minus
//    the deferred substrate (resources/principals/publications/
//    actions/leases/sdk-state). `capabilities` pins upstream
//    `provider-catalog.ts` CAPABILITIES per provider; the bounded
//    ingress reads only message events regardless.

/// One `chat_endpoints` row. Secret ids are row references only;
/// plaintext resolution (server layer) decrypts company secrets.
#[derive(Debug, Clone)]
pub struct ChatEndpointRow {
    pub id: Uuid,
    pub company_id: Uuid,
    pub connection_id: String,
    pub provider: String,
    pub public_id: String,
    pub name: Option<String>,
    pub assigned_agent_id: Uuid,
    pub sponsor_user_id: Option<String>,
    pub status: String,
    pub deployment_mode: String,
    pub publication_mode: String,
    pub external_execution_policy: String,
    pub provider_account_id: Option<String>,
    pub bot_external_id: Option<String>,
    pub bot_username: Option<String>,
    pub bot_display_name: Option<String>,
    pub installation_id: Option<String>,
    pub signing_secret_id: Option<Uuid>,
    pub webhook_secret_id: Option<Uuid>,
    pub allow_direct_messages: bool,
    pub require_at_mention: bool,
    pub allow_group_chats: bool,
    pub allow_unlinked_people: bool,
    pub concurrency_policy: String,
    pub communication_instructions: String,
    pub execution_defaults: Option<Value>,
    pub capabilities: Value,
    pub setup_step: String,
    pub webhook_verified_at: Option<String>,
    pub health_message: Option<String>,
    pub last_error: Option<String>,
    pub last_event_at: Option<String>,
    pub last_publication_at: Option<String>,
    pub activated_at: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

fn chat_endpoint_from(row: &sqlx::any::AnyRow) -> StoreResult<ChatEndpointRow> {
    Ok(ChatEndpointRow {
        id: parse_uuid("id", &text(row, "id")?)?,
        company_id: parse_uuid("company_id", &text(row, "company_id")?)?,
        connection_id: text(row, "connection_id")?,
        provider: text(row, "provider")?,
        public_id: text(row, "public_id")?,
        name: opt_text(row, "name")?,
        assigned_agent_id: parse_uuid("assigned_agent_id", &text(row, "assigned_agent_id")?)?,
        sponsor_user_id: opt_text(row, "sponsor_user_id")?,
        status: text(row, "status")?,
        deployment_mode: text(row, "deployment_mode")?,
        publication_mode: text(row, "publication_mode")?,
        external_execution_policy: text(row, "external_execution_policy")?,
        provider_account_id: opt_text(row, "provider_account_id")?,
        bot_external_id: opt_text(row, "bot_external_id")?,
        bot_username: opt_text(row, "bot_username")?,
        bot_display_name: opt_text(row, "bot_display_name")?,
        installation_id: opt_text(row, "installation_id")?,
        signing_secret_id: opt_uuid(row, "signing_secret_id")?,
        webhook_secret_id: opt_uuid(row, "webhook_secret_id")?,
        allow_direct_messages: int(row, "allow_direct_messages")? != 0,
        require_at_mention: int(row, "require_at_mention")? != 0,
        allow_group_chats: int(row, "allow_group_chats")? != 0,
        allow_unlinked_people: int(row, "allow_unlinked_people")? != 0,
        concurrency_policy: text(row, "concurrency_policy")?,
        communication_instructions: text(row, "communication_instructions")?,
        execution_defaults: opt_json(row, "execution_defaults")?,
        capabilities: json_text(row, "capabilities")?,
        setup_step: text(row, "setup_step")?,
        webhook_verified_at: opt_text(row, "webhook_verified_at")?,
        health_message: opt_text(row, "health_message")?,
        last_error: opt_text(row, "last_error")?,
        last_event_at: opt_text(row, "last_event_at")?,
        last_publication_at: opt_text(row, "last_publication_at")?,
        activated_at: opt_text(row, "activated_at")?,
        created_at: text(row, "created_at")?,
        updated_at: text(row, "updated_at")?,
    })
}

/// Upstream `CAPABILITIES` (provider-catalog.ts) pinned per
/// provider. Unknown providers get the all-false shape (the route
/// layer rejects them before insert, so this is unreachable).
fn chat_capabilities(provider: &str) -> Value {
    let caps = |threads: bool,
                dm: bool,
                streaming: bool,
                edits: bool,
                deletes: bool,
                reactions: bool,
                files: bool,
                cards: bool,
                actions: bool,
                modals: bool,
                slash: bool,
                ephemeral: bool,
                proactive: bool| {
        serde_json::json!({
            "threads": threads, "directMessages": dm, "nativeStreaming": streaming,
            "messageEdits": edits, "messageDeletes": deletes, "reactions": reactions,
            "files": files, "cards": cards, "actions": actions, "modals": modals,
            "slashCommands": slash, "ephemeralMessages": ephemeral,
            "proactiveDirectMessages": proactive,
        })
    };
    match provider {
        "slack" => caps(
            true, true, true, true, true, true, true, true, true, true, true, true, false,
        ),
        "github" => caps(
            true, false, false, true, true, true, false, true, true, false, false, false, false,
        ),
        "discord" => caps(
            true, true, false, true, true, true, true, true, true, true, false, false, false,
        ),
        "microsoft-teams" => caps(
            true, true, false, true, true, true, true, true, true, true, false, true, false,
        ),
        "telegram" => caps(
            true, true, true, true, false, true, true, true, true, false, false, false, false,
        ),
        "imessage-photon" => caps(
            false, true, false, true, false, false, true, true, true, false, false, false, false,
        ),
        "agentmail" => caps(
            true, true, false, false, false, false, false, false, false, false, false, false, true,
        ),
        _ => caps(
            false, false, false, false, false, false, false, false, false, false, false, false,
            false,
        ),
    }
}

/// Partial endpoint update (read-modify-write in the store).
/// `Some(None)` clears a nullable field; outer `None` leaves it.
#[derive(Debug, Default, Clone)]
pub struct ChatEndpointUpdate {
    pub status: Option<String>,
    pub setup_step: Option<String>,
    pub name: Option<String>,
    pub communication_instructions: Option<String>,
    pub allow_direct_messages: Option<bool>,
    pub require_at_mention: Option<bool>,
    pub allow_group_chats: Option<bool>,
    pub allow_unlinked_people: Option<bool>,
    pub execution_defaults: Option<Option<Value>>,
    pub signing_secret_id: Option<Option<Uuid>>,
    pub webhook_secret_id: Option<Option<Uuid>>,
    pub installation_id: Option<Option<String>>,
    pub provider_account_id: Option<Option<String>>,
    pub bot_external_id: Option<Option<String>>,
    pub health_message: Option<Option<String>>,
    pub clear_webhook_verified_at: bool,
    pub stamp_webhook_verified_at: bool,
    pub stamp_activated_at: bool,
    pub touch_last_event_at: bool,
}

fn chat_conversation_value(row: &sqlx::any::AnyRow) -> StoreResult<Value> {
    Ok(serde_json::json!({
        "id": text(row, "id")?,
        "companyId": text(row, "company_id")?,
        "endpointId": text(row, "endpoint_id")?,
        "issueId": text(row, "issue_id")?,
        "externalConversationId": text(row, "external_conversation_id")?,
        "externalThreadId": text(row, "external_thread_id")?,
        "sessionGeneration": int(row, "session_generation")?,
        "externalLabel": text(row, "external_label")?,
        "externalUrl": opt_text(row, "provider_url")?,
        "isDirectMessage": int(row, "is_direct_message")? != 0,
        "state": text(row, "state")?,
        "lastActivityAt": opt_text(row, "last_activity_at")?,
        "createdAt": text(row, "created_at")?,
        "updatedAt": text(row, "updated_at")?,
    }))
}

fn chat_delivery_value(row: &sqlx::any::AnyRow) -> StoreResult<Value> {
    Ok(serde_json::json!({
        "id": text(row, "id")?,
        "companyId": text(row, "company_id")?,
        "endpointId": text(row, "endpoint_id")?,
        "conversationId": opt_text(row, "conversation_id")?,
        "providerEventId": text(row, "provider_event_id")?,
        "deduplicationKey": text(row, "deduplication_key")?,
        "eventKind": text(row, "event_kind")?,
        "normalizedEvent": json_text(row, "normalized_event")?,
        "state": text(row, "state")?,
        "attempts": int(row, "attempts")?,
        "redactedError": opt_text(row, "redacted_error")?,
        "receivedAt": text(row, "received_at")?,
        "processedAt": opt_text(row, "processed_at")?,
        "createdAt": text(row, "created_at")?,
        "updatedAt": text(row, "updated_at")?,
    }))
}

impl Store {
    /// Create a chat endpoint in `draft` status. `public_id` is 64
    /// hex chars from two UUIDs (upstream: base64url of 32 random
    /// bytes; both satisfy `^[a-zA-Z0-9_-]{32,128}$`). Reach
    /// defaults mirror upstream `endpoints.ts` create.
    #[allow(clippy::too_many_arguments)]
    pub async fn create_chat_endpoint(
        &self,
        company_id: Uuid,
        provider: &str,
        assigned_agent_id: Uuid,
        sponsor_user_id: Option<&str>,
        name: Option<&str>,
        signing_secret_id: Option<Uuid>,
        webhook_secret_id: Option<Uuid>,
        installation_id: Option<&str>,
    ) -> StoreResult<ChatEndpointRow> {
        let agent = self.get_agent(assigned_agent_id).await?;
        if agent.company_id != company_id {
            return Err(StoreError::Conflict(
                "assigned agent belongs to another company".to_owned(),
            ));
        }
        let id = new_id();
        let stamp = fmt_time(now());
        let public_id = format!("{}{}", new_id().simple(), new_id().simple());
        let require_at_mention = provider == "slack";
        let allow_group_chats = !matches!(provider, "microsoft-teams" | "speko");
        let allow_unlinked = !matches!(provider, "slack" | "imessage-photon" | "speko");
        let capabilities = p10_encode(&chat_capabilities(provider))?;
        sqlx::query(
            "INSERT INTO chat_endpoints (id, company_id, connection_id, provider, public_id, name, \
             assigned_agent_id, sponsor_user_id, signing_secret_id, webhook_secret_id, installation_id, \
             require_at_mention, allow_group_chats, allow_unlinked_people, capabilities, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(id.to_string())
        .bind(company_id.to_string())
        .bind(new_id().to_string())
        .bind(provider)
        .bind(&public_id)
        .bind(name)
        .bind(assigned_agent_id.to_string())
        .bind(sponsor_user_id)
        .bind(signing_secret_id.map(|u| u.to_string()))
        .bind(webhook_secret_id.map(|u| u.to_string()))
        .bind(installation_id)
        .bind(i64::from(require_at_mention))
        .bind(i64::from(allow_group_chats))
        .bind(i64::from(allow_unlinked))
        .bind(&capabilities)
        .bind(&stamp)
        .bind(&stamp)
        .execute(&self.pool)
        .await
        .map_err(|e| {
            constraint_conflict(e, "chat endpoint references a missing company, agent or secret".to_owned())
        })?;
        self.get_chat_endpoint(id).await
    }

    pub async fn list_chat_endpoints(&self, company_id: Uuid) -> StoreResult<Vec<ChatEndpointRow>> {
        let rows = sqlx::query(
            "SELECT id,company_id,connection_id,provider,public_id,name,assigned_agent_id,sponsor_user_id,status,deployment_mode,publication_mode,external_execution_policy,provider_account_id,bot_external_id,bot_username,bot_display_name,installation_id,signing_secret_id,webhook_secret_id,allow_direct_messages,require_at_mention,allow_group_chats,allow_unlinked_people,concurrency_policy,communication_instructions,execution_defaults,capabilities,setup_step,webhook_verified_at,health_message,last_error,last_event_at,last_publication_at,activated_at,created_at,updated_at FROM chat_endpoints WHERE company_id = ? ORDER BY created_at, id",
        )
        .bind(company_id.to_string())
        .fetch_all(&self.pool)
        .await?;
        rows.iter().map(chat_endpoint_from).collect()
    }

    pub async fn get_chat_endpoint(&self, id: Uuid) -> StoreResult<ChatEndpointRow> {
        let row = sqlx::query("SELECT id,company_id,connection_id,provider,public_id,name,assigned_agent_id,sponsor_user_id,status,deployment_mode,publication_mode,external_execution_policy,provider_account_id,bot_external_id,bot_username,bot_display_name,installation_id,signing_secret_id,webhook_secret_id,allow_direct_messages,require_at_mention,allow_group_chats,allow_unlinked_people,concurrency_policy,communication_instructions,execution_defaults,capabilities,setup_step,webhook_verified_at,health_message,last_error,last_event_at,last_publication_at,activated_at,created_at,updated_at FROM chat_endpoints WHERE id = ?")
            .bind(id.to_string())
            .fetch_optional(&self.pool)
            .await?
            .ok_or_else(|| StoreError::NotFound(format!("chat endpoint {id}")))?;
        chat_endpoint_from(&row)
    }

    pub async fn get_chat_endpoint_by_public(
        &self,
        provider: &str,
        public_id: &str,
    ) -> StoreResult<Option<ChatEndpointRow>> {
        let row = sqlx::query("SELECT id,company_id,connection_id,provider,public_id,name,assigned_agent_id,sponsor_user_id,status,deployment_mode,publication_mode,external_execution_policy,provider_account_id,bot_external_id,bot_username,bot_display_name,installation_id,signing_secret_id,webhook_secret_id,allow_direct_messages,require_at_mention,allow_group_chats,allow_unlinked_people,concurrency_policy,communication_instructions,execution_defaults,capabilities,setup_step,webhook_verified_at,health_message,last_error,last_event_at,last_publication_at,activated_at,created_at,updated_at FROM chat_endpoints WHERE public_id = ? AND provider = ?")
            .bind(public_id)
            .bind(provider)
            .fetch_optional(&self.pool)
            .await?;
        match row {
            Some(row) => Ok(Some(chat_endpoint_from(&row)?)),
            None => Ok(None),
        }
    }

    /// Read-modify-write patch (see [`ChatEndpointUpdate`]).
    pub async fn update_chat_endpoint(
        &self,
        id: Uuid,
        patch: &ChatEndpointUpdate,
    ) -> StoreResult<ChatEndpointRow> {
        let mut row = self.get_chat_endpoint(id).await?;
        if let Some(v) = &patch.status {
            row.status = v.clone();
        }
        if let Some(v) = &patch.setup_step {
            row.setup_step = v.clone();
        }
        if let Some(v) = &patch.name {
            row.name = Some(v.clone());
        }
        if let Some(v) = &patch.communication_instructions {
            row.communication_instructions = v.clone();
        }
        if let Some(v) = patch.allow_direct_messages {
            row.allow_direct_messages = v;
        }
        if let Some(v) = patch.require_at_mention {
            row.require_at_mention = v;
        }
        if let Some(v) = patch.allow_group_chats {
            row.allow_group_chats = v;
        }
        if let Some(v) = patch.allow_unlinked_people {
            row.allow_unlinked_people = v;
        }
        if let Some(v) = &patch.execution_defaults {
            row.execution_defaults = v.clone();
        }
        if let Some(v) = patch.signing_secret_id {
            row.signing_secret_id = v;
        }
        if let Some(v) = patch.webhook_secret_id {
            row.webhook_secret_id = v;
        }
        if let Some(v) = &patch.installation_id {
            row.installation_id = v.clone();
        }
        if let Some(v) = &patch.provider_account_id {
            row.provider_account_id = v.clone();
        }
        if let Some(v) = &patch.bot_external_id {
            row.bot_external_id = v.clone();
        }
        if let Some(v) = &patch.health_message {
            row.health_message = v.clone();
        }
        let stamp = fmt_time(now());
        if patch.clear_webhook_verified_at {
            row.webhook_verified_at = None;
        }
        if patch.stamp_webhook_verified_at {
            row.webhook_verified_at = Some(stamp.clone());
        }
        if patch.stamp_activated_at && row.activated_at.is_none() {
            row.activated_at = Some(stamp.clone());
        }
        if patch.touch_last_event_at {
            row.last_event_at = Some(stamp.clone());
        }
        let encoded_defaults = match &row.execution_defaults {
            Some(v) => Some(p10_encode(v)?),
            None => None,
        };
        sqlx::query(
            "UPDATE chat_endpoints SET status = ?, setup_step = ?, name = ?, communication_instructions = ?, \
             allow_direct_messages = ?, require_at_mention = ?, allow_group_chats = ?, allow_unlinked_people = ?, \
             execution_defaults = ?, signing_secret_id = ?, webhook_secret_id = ?, installation_id = ?, \
             provider_account_id = ?, bot_external_id = ?, health_message = ?, webhook_verified_at = ?, \
             activated_at = ?, last_event_at = ?, updated_at = ? WHERE id = ?",
        )
        .bind(&row.status)
        .bind(&row.setup_step)
        .bind(&row.name)
        .bind(&row.communication_instructions)
        .bind(i64::from(row.allow_direct_messages))
        .bind(i64::from(row.require_at_mention))
        .bind(i64::from(row.allow_group_chats))
        .bind(i64::from(row.allow_unlinked_people))
        .bind(encoded_defaults)
        .bind(row.signing_secret_id.map(|u| u.to_string()))
        .bind(row.webhook_secret_id.map(|u| u.to_string()))
        .bind(&row.installation_id)
        .bind(&row.provider_account_id)
        .bind(&row.bot_external_id)
        .bind(&row.health_message)
        .bind(&row.webhook_verified_at)
        .bind(&row.activated_at)
        .bind(&row.last_event_at)
        .bind(&stamp)
        .bind(id.to_string())
        .execute(&self.pool)
        .await
        .map_err(|e| constraint_conflict(e, "chat endpoint update references a missing secret".to_owned()))?;
        self.get_chat_endpoint(id).await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn create_chat_conversation(
        &self,
        company_id: Uuid,
        endpoint_id: Uuid,
        issue_id: Uuid,
        external_conversation_id: &str,
        external_thread_id: &str,
        session_generation: i64,
        external_label: &str,
        provider_url: Option<&str>,
        is_direct_message: bool,
    ) -> StoreResult<Value> {
        let id = new_id();
        let stamp = fmt_time(now());
        sqlx::query(
            "INSERT INTO chat_conversations (id, company_id, endpoint_id, issue_id, external_conversation_id, \
             external_thread_id, session_generation, external_label, provider_url, is_direct_message, \
             last_activity_at, created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(id.to_string())
        .bind(company_id.to_string())
        .bind(endpoint_id.to_string())
        .bind(issue_id.to_string())
        .bind(external_conversation_id)
        .bind(external_thread_id)
        .bind(session_generation)
        .bind(external_label)
        .bind(provider_url)
        .bind(i64::from(is_direct_message))
        .bind(&stamp)
        .bind(&stamp)
        .bind(&stamp)
        .execute(&self.pool)
        .await
        .map_err(|e| constraint_conflict(e, "chat conversation references a missing endpoint or issue".to_owned()))?;
        self.get_chat_conversation(id)
            .await?
            .ok_or_else(|| StoreError::NotFound(format!("chat conversation {id}")))
    }

    pub async fn get_chat_conversation(&self, id: Uuid) -> StoreResult<Option<Value>> {
        let row = sqlx::query("SELECT id,company_id,endpoint_id,issue_id,external_conversation_id,external_thread_id,session_generation,external_label,provider_url,is_direct_message,state,last_activity_at,created_at,updated_at FROM chat_conversations WHERE id = ?")
            .bind(id.to_string())
            .fetch_optional(&self.pool)
            .await?;
        match row {
            Some(row) => Ok(Some(chat_conversation_value(&row)?)),
            None => Ok(None),
        }
    }

    pub async fn get_chat_conversation_by_thread(
        &self,
        endpoint_id: Uuid,
        external_conversation_id: &str,
        external_thread_id: &str,
        session_generation: i64,
    ) -> StoreResult<Option<Value>> {
        let row = sqlx::query(
            "SELECT id,company_id,endpoint_id,issue_id,external_conversation_id,external_thread_id,session_generation,external_label,provider_url,is_direct_message,state,last_activity_at,created_at,updated_at FROM chat_conversations WHERE endpoint_id = ? AND external_conversation_id = ? \
             AND external_thread_id = ? AND session_generation = ?",
        )
        .bind(endpoint_id.to_string())
        .bind(external_conversation_id)
        .bind(external_thread_id)
        .bind(session_generation)
        .fetch_optional(&self.pool)
        .await?;
        match row {
            Some(row) => Ok(Some(chat_conversation_value(&row)?)),
            None => Ok(None),
        }
    }

    /// Highest session generation for one external thread (0 when
    /// none); the next generation is this plus one.
    pub async fn max_chat_session_generation(
        &self,
        endpoint_id: Uuid,
        external_conversation_id: &str,
        external_thread_id: &str,
    ) -> StoreResult<i64> {
        let row = sqlx::query(
            "SELECT COALESCE(MAX(session_generation), 0) AS gen FROM chat_conversations \
             WHERE endpoint_id = ? AND external_conversation_id = ? AND external_thread_id = ?",
        )
        .bind(endpoint_id.to_string())
        .bind(external_conversation_id)
        .bind(external_thread_id)
        .fetch_optional(&self.pool)
        .await?;
        match row {
            Some(row) => int(&row, "gen"),
            None => Ok(0),
        }
    }

    pub async fn list_chat_conversations(&self, endpoint_id: Uuid) -> StoreResult<Vec<Value>> {
        let rows = sqlx::query(
            "SELECT id,company_id,endpoint_id,issue_id,external_conversation_id,external_thread_id,session_generation,external_label,provider_url,is_direct_message,state,last_activity_at,created_at,updated_at FROM chat_conversations WHERE endpoint_id = ? ORDER BY created_at, id",
        )
        .bind(endpoint_id.to_string())
        .fetch_all(&self.pool)
        .await?;
        rows.iter().map(chat_conversation_value).collect()
    }

    /// Newest conversation for an issue (chat-binding reads).
    pub async fn get_chat_conversation_for_issue(
        &self,
        issue_id: Uuid,
    ) -> StoreResult<Option<Value>> {
        let row = sqlx::query(
            "SELECT id,company_id,endpoint_id,issue_id,external_conversation_id,external_thread_id,session_generation,external_label,provider_url,is_direct_message,state,last_activity_at,created_at,updated_at FROM chat_conversations WHERE issue_id = ? ORDER BY created_at DESC, id DESC LIMIT 1",
        )
        .bind(issue_id.to_string())
        .fetch_optional(&self.pool)
        .await?;
        match row {
            Some(row) => Ok(Some(chat_conversation_value(&row)?)),
            None => Ok(None),
        }
    }

    /// Insert one ingress delivery. A unique violation on
    /// `(endpoint, provider_event_id)` (or the dedupe key) returns
    /// the existing row with `inserted=false` so the caller can
    /// ack idempotently without a second admit. The normalized
    /// event is redacted before storage.
    pub async fn insert_chat_delivery(
        &self,
        company_id: Uuid,
        endpoint_id: Uuid,
        provider_event_id: &str,
        deduplication_key: &str,
        event_kind: &str,
        normalized_event: &Value,
    ) -> StoreResult<(Value, bool)> {
        let id = new_id();
        let stamp = fmt_time(now());
        let encoded = p10_encode(&paperclip_domain::redaction::redact_value(normalized_event))?;
        let inserted = sqlx::query(
            "INSERT INTO chat_deliveries (id, company_id, endpoint_id, provider_event_id, deduplication_key, \
             event_kind, normalized_event, received_at, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(id.to_string())
        .bind(company_id.to_string())
        .bind(endpoint_id.to_string())
        .bind(provider_event_id)
        .bind(deduplication_key)
        .bind(event_kind)
        .bind(&encoded)
        .bind(&stamp)
        .bind(&stamp)
        .bind(&stamp)
        .execute(&self.pool)
        .await;
        match inserted {
            Ok(_) => {
                let row = self.get_chat_delivery(id).await?;
                let value =
                    row.ok_or_else(|| StoreError::NotFound(format!("chat delivery {id}")))?;
                Ok((value, true))
            }
            Err(sqlx::Error::Database(ref d)) if d.is_unique_violation() => {
                let existing = sqlx::query(
                    "SELECT id,company_id,endpoint_id,conversation_id,provider_event_id,deduplication_key,event_kind,normalized_event,state,attempts,redacted_error,next_attempt_at,received_at,processed_at,created_at,updated_at FROM chat_deliveries WHERE endpoint_id = ? AND (provider_event_id = ? OR deduplication_key = ?)",
                )
                .bind(endpoint_id.to_string())
                .bind(provider_event_id)
                .bind(deduplication_key)
                .fetch_optional(&self.pool)
                .await?;
                match existing {
                    Some(row) => Ok((chat_delivery_value(&row)?, false)),
                    None => Err(StoreError::Conflict(
                        "chat delivery dedupe collision without an existing row".to_owned(),
                    )),
                }
            }
            Err(e) => Err(StoreError::Database(e)),
        }
    }

    pub async fn get_chat_delivery(&self, id: Uuid) -> StoreResult<Option<Value>> {
        let row = sqlx::query("SELECT id,company_id,endpoint_id,conversation_id,provider_event_id,deduplication_key,event_kind,normalized_event,state,attempts,redacted_error,next_attempt_at,received_at,processed_at,created_at,updated_at FROM chat_deliveries WHERE id = ?")
            .bind(id.to_string())
            .fetch_optional(&self.pool)
            .await?;
        match row {
            Some(row) => Ok(Some(chat_delivery_value(&row)?)),
            None => Ok(None),
        }
    }

    pub async fn complete_chat_delivery(
        &self,
        delivery_id: Uuid,
        conversation_id: Option<Uuid>,
        state: &str,
        redacted_error: Option<&str>,
    ) -> StoreResult<()> {
        let stamp = fmt_time(now());
        let result = sqlx::query(
            "UPDATE chat_deliveries SET state = ?, conversation_id = COALESCE(?, conversation_id), \
             redacted_error = ?, processed_at = ?, updated_at = ? WHERE id = ?",
        )
        .bind(state)
        .bind(conversation_id.map(|u| u.to_string()))
        .bind(redacted_error)
        .bind(&stamp)
        .bind(&stamp)
        .bind(delivery_id.to_string())
        .execute(&self.pool)
        .await?;
        if result.rows_affected() == 0 {
            return Err(StoreError::NotFound(format!("chat delivery {delivery_id}")));
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn create_chat_message_link(
        &self,
        company_id: Uuid,
        endpoint_id: Uuid,
        conversation_id: Uuid,
        delivery_id: Option<Uuid>,
        comment_id: Option<Uuid>,
        provider_message_id: &str,
        direction: &str,
    ) -> StoreResult<Uuid> {
        let id = new_id();
        sqlx::query(
            "INSERT INTO chat_message_links (id, company_id, endpoint_id, conversation_id, delivery_id, \
             comment_id, provider_message_id, direction, created_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(id.to_string())
        .bind(company_id.to_string())
        .bind(endpoint_id.to_string())
        .bind(conversation_id.to_string())
        .bind(delivery_id.map(|u| u.to_string()))
        .bind(comment_id.map(|u| u.to_string()))
        .bind(provider_message_id)
        .bind(direction)
        .bind(fmt_time(now()))
        .execute(&self.pool)
        .await
        .map_err(|e| {
            constraint_conflict(
                e,
                "chat message link references a missing conversation, delivery or comment".to_owned(),
            )
        })?;
        Ok(id)
    }
}

#[cfg(test)]
mod phase14_unit_tests {
    use super::*;

    /// Self-block defense (Phase 14 U2): `create_issue_in_tx` with
    /// the new id listed in its own blockers refuses with
    /// `Conflict` and writes no rows (no issue, no relations).
    #[test]
    fn create_issue_in_tx_refuses_self_block_without_writing_rows() {
        sqlx::test_block_on(async {
            let store = Store::connect_memory().await.expect("memory store");
            let company = store
                .create_company("Unit Co", "U14")
                .await
                .expect("company");
            let id = Uuid::now_v7();
            let new = NewIssue {
                project_id: None,
                goal_id: None,
                parent_id: None,
                title: "Self blocked".to_owned(),
                description: None,
                priority: IssuePriority::Medium,
                assignee_agent_id: None,
                assignee_user_id: None,
                blocked_by_issue_ids: vec![id],
            };
            let mut tx = store.pool().begin().await.expect("begin");
            let conn = &mut *tx;
            let err = Store::create_issue_in_tx(conn, company.id, id, &new, Some("user-1"), None)
                .await
                .expect_err("self block must refuse");
            assert!(
                matches!(&err, StoreError::Conflict(message) if message.contains("itself")),
                "{err:?}"
            );
            drop(tx);
            let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM issues WHERE company_id = ?")
                .bind(company.id.to_string())
                .fetch_one(store.pool())
                .await
                .expect("count issues");
            assert_eq!(count, 0);
            let relations: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM issue_relations")
                .fetch_one(store.pool())
                .await
                .expect("count relations");
            assert_eq!(relations, 0);
        });
    }
}
