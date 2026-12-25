//! Accounts that are used up (P77; TS `native-startup-retry.ts` and
//! `heartbeat/provider-limit-wait.ts`): work that would only be told so again
//! waits until its account is free, or until it gets another one.

use paperclip_domain::{HeartbeatRun, HeartbeatRunStatus, now};
use serde_json::{Value, json};
use sqlx::AnyConnection;
use time::{Duration, OffsetDateTime};
use uuid::Uuid;

use super::run_retries::{BY_HAND, Ended};
use super::{RunSettlement, Store, StoreResult, fmt_time, json_text, opt_text, parse_time, text};

/// What a run is told that ended because of it, and one that waits for it.
pub(super) const USED_UP: &str = "provider_quota";
pub(super) const WAITS: &str = "provider_limit_wait";
/// What was heard longer ago does not count, nor does anything wait longer.
const COUNTS: Duration = Duration::hours(24);
/// How long to wait when nobody said until when.
const UNTOLD: Duration = Duration::hours(1);
/// So many runs are looked at, the last ones first.
const MOST_RUNS: i64 = 200;

/// Until when an account cannot be used.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Limit {
    pub until: OffsetDateTime,
    /// The provider said so. Else it is only tried again then.
    pub is_told: bool,
    /// The run that heard it.
    pub run: Uuid,
}

/// The runs that wait for an account.
#[derive(Debug, Clone, Copy)]
pub(super) enum Waiting<'a> {
    Of(Uuid),
    ForGrant(&'a str),
    ForConnection(Uuid),
}

/// What is kept with a run that was told so: until when, and the program, as
/// each one has its own sign-in on the host.
pub(super) async fn heard_on(
    conn: &mut AnyConnection,
    run: Uuid,
    until: Option<OffsetDateTime>,
) -> StoreResult<Value> {
    let adapter: Option<String> = sqlx::query_scalar(
        "SELECT a.adapter_type FROM heartbeat_runs r JOIN agents a ON a.id = r.agent_id \
         WHERE r.id = ?",
    )
    .bind(run.to_string())
    .fetch_optional(conn)
    .await?;
    let mut heard = json!({ "adapterType": adapter });
    if let Some(until) = until {
        heard["retryNotBefore"] = json!(fmt_time(until));
    }
    Ok(heard)
}

impl Store {
    /// Whether it has to be looked at which account this run would work with.
    /// Not for what somebody started by hand, to see whether it works again,
    /// nor when somebody waits for an answer.
    pub async fn could_be_used_up(&self, run: Uuid, at: OffsetDateTime) -> StoreResult<bool> {
        let found: Option<String> = sqlx::query_scalar(
            "SELECT r.id FROM heartbeat_runs r LEFT JOIN issues i ON i.id = r.issue_id \
             WHERE i.conversation_agent_id IS NULL \
               AND NOT (r.invocation_source = 'on_demand' \
                        AND COALESCE(r.trigger_detail, '') = 'manual') \
               AND json_extract(r.context_snapshot, ?) IS NULL \
               AND r.id = ? \
               AND EXISTS (SELECT 1 FROM heartbeat_runs o WHERE o.company_id = r.company_id \
                 AND o.agent_id = r.agent_id AND o.id <> r.id AND o.error_code = ? \
                 AND o.started_at >= ?)",
        )
        .bind(format!("$.{BY_HAND}"))
        .bind(run.to_string())
        .bind(USED_UP)
        .bind(fmt_time(at - COUNTS))
        .fetch_optional(self.pool())
        .await?;
        Ok(found.is_some())
    }

    /// Until when the account of this grant is used up, by what the runs of the
    /// agent heard last. No grant is the sign-in of the host.
    pub async fn used_up_until(
        &self,
        run: &HeartbeatRun,
        grant: Option<&str>,
        at: OffsetDateTime,
    ) -> StoreResult<Option<Limit>> {
        let rows = sqlx::query(
            "SELECT id, status, result_json, context_snapshot, \
             (SELECT adapter_type FROM agents WHERE id = heartbeat_runs.agent_id) AS program, \
             COALESCE(finished_at, updated_at) AS ended_at FROM heartbeat_runs \
             WHERE company_id = ? AND agent_id = ? AND id <> ? AND started_at >= ? \
               AND (status = 'succeeded' OR error_code = ?) \
             ORDER BY COALESCE(finished_at, updated_at) DESC, id DESC LIMIT ?",
        )
        .bind(run.company_id.to_string())
        .bind(run.agent_id.to_string())
        .bind(run.id.to_string())
        .bind(fmt_time(at - COUNTS))
        .bind(USED_UP)
        .bind(MOST_RUNS)
        .fetch_all(self.pool())
        .await?;
        let mut limit: Option<Limit> = None;
        for row in &rows {
            let context = json_text(row, "context_snapshot").unwrap_or_default();
            // What another account was told says nothing of this one.
            if context["aiConnection"]["grantId"].as_str() != grant {
                continue;
            }
            if text(row, "status")? == HeartbeatRunStatus::Succeeded.as_str() {
                break;
            }
            let result = json_text(row, "result_json").unwrap_or_default();
            let program = opt_text(row, "program")?;
            if result["adapterType"].is_string()
                && result["adapterType"].as_str() != program.as_deref()
            {
                continue;
            }
            let told = result["retryNotBefore"].as_str();
            let told = told.and_then(|until| parse_time("retryNotBefore", until).ok());
            let until = match told {
                Some(until) => until,
                None => parse_time("ended_at", &text(row, "ended_at")?)? + UNTOLD,
            };
            if limit.as_ref().is_none_or(|limit| limit.until < until) {
                limit = Some(Limit {
                    until: until.min(at + COUNTS),
                    is_told: told.is_some(),
                    run: super::parse_uuid("id", &text(row, "id")?)?,
                });
            }
        }
        Ok(limit.filter(|limit| limit.until > at))
    }

    /// End a run before it did anything, and have it begin again when its
    /// account is free. `account` is the grant and its connection.
    pub async fn hold_run(
        &self,
        run: &HeartbeatRun,
        limit: &Limit,
        account: Option<(&str, &str)>,
        why: &str,
    ) -> StoreResult<HeartbeatRun> {
        let until = fmt_time(limit.until);
        let told = json!({
            "executionRecovery": { "kind": "ai_connection_wait", "providerWorkStarted": false },
            "providerLimitWait": {
                "resetAt": until,
                "resetReported": limit.is_told,
                "category": "quota_exhausted",
                "sourceRunId": limit.run,
                "grantId": account.map(|(grant, _)| grant),
                "connectionId": account.map(|(_, connection)| connection),
                "actionUrl": format!("/agents/{}/runtime", run.agent_id),
            },
        });
        let end = RunSettlement {
            error: Some(why),
            result: Some(&told),
            // A moment later, as clocks are not all the same.
            ended: Some(Ended::Held(limit.until + Duration::SECOND)),
            ..RunSettlement::default()
        };
        self.settle_run_with(run.id, HeartbeatRunStatus::Cancelled, &end)
            .await
    }

    /// The same for an account that is taken away.
    pub(super) async fn let_go_of_connection(
        &self,
        conn: &mut AnyConnection,
        company: Uuid,
        connection: Uuid,
    ) -> StoreResult<()> {
        let which = Waiting::ForConnection(connection);
        let by = ("system", "provider-limit-wait", "ai_connection_revoked");
        self.let_go_on(conn, company, which, by).await?;
        Ok(())
    }

    /// Have runs that wait for an account look again now. They wait on when it
    /// is still the same and still used up (TS `releaseProviderLimitWaits`).
    pub(super) async fn let_go_on(
        &self,
        conn: &mut AnyConnection,
        company: Uuid,
        which: Waiting<'_>,
        (kind, who, why): (&str, &str, &str),
    ) -> StoreResult<usize> {
        let stamp = fmt_time(now());
        let rows = sqlx::query(
            "SELECT r.id, r.agent_id, r.issue_id, p.result_json, p.context_snapshot \
             FROM heartbeat_runs r JOIN heartbeat_runs p \
               ON p.id = r.retry_of_run_id AND p.company_id = r.company_id \
             WHERE r.company_id = ? AND r.status = 'scheduled_retry' \
               AND r.scheduled_retry_at > ? AND p.error_code IN (?, ?)",
        )
        .bind(company.to_string())
        .bind(&stamp)
        .bind(WAITS)
        .bind(USED_UP)
        .fetch_all(&mut *conn)
        .await?;
        let mut all = 0;
        for row in &rows {
            let agent = super::parse_uuid("agent_id", &text(row, "agent_id")?)?;
            let result = json_text(row, "result_json").unwrap_or_default();
            let context = json_text(row, "context_snapshot").unwrap_or_default();
            let account = |name: &str| -> Option<String> {
                let held = &result["providerLimitWait"];
                let of: &Value = if held.is_object() {
                    held
                } else {
                    &context["aiConnection"]
                };
                of[name].as_str().map(str::to_owned)
            };
            let is_one = match which {
                Waiting::Of(one) => agent == one,
                Waiting::ForGrant(grant) => account("grantId").as_deref() == Some(grant),
                Waiting::ForConnection(id) => account("connectionId") == Some(id.to_string()),
            };
            if !is_one {
                continue;
            }
            let run = text(row, "id")?;
            sqlx::query(
                "UPDATE heartbeat_runs SET scheduled_retry_at = ?, updated_at = ? \
                 WHERE company_id = ? AND id = ? AND status = 'scheduled_retry'",
            )
            .bind(&stamp)
            .bind(&stamp)
            .bind(company.to_string())
            .bind(&run)
            .execute(&mut *conn)
            .await?;
            let task = opt_text(row, "issue_id")?;
            let entity = match &task {
                Some(task) => ("issue", task),
                None => ("heartbeat_run", &run),
            };
            self.log_activity_on(
                conn,
                company,
                kind,
                who,
                "issue.scheduled_retry_retry_now",
                entity.0,
                entity.1,
                Some(agent),
                Some(super::parse_uuid("id", &run)?),
                &json!({ "source": "provider_limit_recheck", "reason": why }),
            )
            .await?;
            all += 1;
        }
        Ok(all)
    }
}
