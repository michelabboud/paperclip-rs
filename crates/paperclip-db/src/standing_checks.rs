//! Checks that an agent does each time it wakes up by itself (W4-21; TS
//! `services/routine-standing-checks.ts`). Plan:
//! `docs/plans/parity/w4-21-automation.md`.
//!
//! A standing check is a routine with a trigger that never fires. What the
//! agent found is kept as a run of the routine.

use std::collections::{BTreeSet, HashMap};

use serde_json::{Value, json};
use sqlx::any::AnyRow;
use uuid::Uuid;

use super::resource_visibility::{ReadScope, issue_read_condition, readable_issue_ids_on};
use super::{Store, StoreResult, fmt_time, new_id, now, opt_text, text};

/// The kind of the trigger, and the source of the runs.
pub const STANDING_CHECK: &str = "heartbeat";

/// In what is kept of a report: it named a task.
pub const ABOUT_TASK: &str = "aboutTask";

/// So many ids are named in one query.
const CHUNK: usize = 400;

/// A check that an agent does.
#[derive(Debug, Clone)]
pub struct StandingCheck {
    pub routine: String,
    pub title: String,
    pub instructions: Option<String>,
}

/// What came of one.
#[derive(Debug)]
pub struct CheckReport<'a> {
    pub routine: Uuid,
    pub agent: Uuid,
    /// It did something, else nothing was needed.
    pub acted: bool,
    pub note: Option<&'a str>,
    /// A task that it made or changed.
    pub issue: Option<Uuid>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CheckRefused {
    Missing,
    /// Another agent runs it.
    NotYours,
    NotACheck,
    /// It is paused, turned off or archived.
    NotActive,
    /// The task is not there for this agent.
    NoTask,
}

impl Store {
    /// The checks that an agent does, by title.
    pub async fn standing_checks(
        &self,
        company: Uuid,
        agent: Uuid,
    ) -> StoreResult<Vec<StandingCheck>> {
        let rows = sqlx::query(
            "SELECT ro.id, ro.title, ro.description FROM routines ro \
             WHERE ro.company_id = ? AND ro.assignee_agent_id = ? AND ro.status = 'active' \
             AND EXISTS (SELECT 1 FROM routine_triggers t WHERE t.routine_id = ro.id \
               AND t.company_id = ro.company_id AND t.kind = ? AND t.enabled = 1 \
               AND t.archived = 0) ORDER BY ro.title, ro.id",
        )
        .bind(company.to_string())
        .bind(agent.to_string())
        .bind(STANDING_CHECK)
        .fetch_all(self.pool())
        .await?;
        let check = |row: &AnyRow| {
            Ok(StandingCheck {
                routine: text(row, "id")?,
                title: text(row, "title")?,
                instructions: opt_text(row, "description")?,
            })
        };
        rows.iter().map(check).collect()
    }

    /// What was found the last time, for each routine that has it. A task
    /// that this reader cannot see is left out.
    pub async fn last_checks(
        &self,
        company: Uuid,
        routines: &[String],
        scope: &ReadScope,
    ) -> StoreResult<HashMap<String, Value>> {
        let readable = issue_read_condition("i", scope);
        let mut found = HashMap::new();
        for ids in routines.chunks(CHUNK) {
            let marks = vec!["?"; ids.len()].join(", ");
            let sql = format!(
                "SELECT rr.routine_id, rr.triggered_at, rr.trigger_payload, rr.linked_issue_id, \
                   i.id AS issue_id, i.identifier, i.title \
                 FROM routine_runs rr LEFT JOIN issues i ON i.id = rr.linked_issue_id \
                   AND i.company_id = rr.company_id AND i.hidden_at IS NULL AND {} \
                 WHERE rr.id IN (SELECT (SELECT l.id FROM routine_runs l \
                     WHERE l.routine_id = ro.id AND l.company_id = ro.company_id \
                       AND l.source = 'heartbeat' \
                     ORDER BY l.created_at DESC, l.id DESC LIMIT 1) \
                   FROM routines ro WHERE ro.company_id = ? AND ro.id IN ({marks}))",
                readable.sql
            );
            let mut query = sqlx::query(sqlx::AssertSqlSafe(sql));
            for value in &readable.binds {
                query = query.bind(value.clone());
            }
            query = query.bind(company.to_string());
            for id in ids {
                query = query.bind(id.clone());
            }
            for row in query.fetch_all(self.pool()).await? {
                let payload = opt_text(&row, "trigger_payload")?.unwrap_or_default();
                let payload: Value = serde_json::from_str(&payload).unwrap_or_default();
                let acted = payload["outcome"] == "acted";
                let issue = opt_text(&row, "issue_id")?;
                // What it says of a task is for who may read that.
                // A task that was deleted is not linked any more.
                let named = payload[ABOUT_TASK] == true;
                let named = named || opt_text(&row, "linked_issue_id")?.is_some();
                let is_hidden = issue.is_none() && named;
                let task = json!({
                    "id": issue,
                    "identifier": opt_text(&row, "identifier")?,
                    "title": opt_text(&row, "title")?,
                });
                let last = json!({
                    "checkedAt": text(&row, "triggered_at")?,
                    "outcome": if acted { "acted" } else { "nothing_needed" },
                    "note": payload["note"].as_str().filter(|_| !is_hidden),
                    "issue": issue.is_some().then_some(task),
                });
                found.insert(text(&row, "routine_id")?, last);
            }
        }
        Ok(found)
    }

    /// Keep what an agent found. Returns the run of the routine, and when it
    /// was.
    pub async fn report_check(
        &self,
        company: Uuid,
        report: &CheckReport<'_>,
        scope: &ReadScope,
    ) -> StoreResult<Result<(Uuid, String), CheckRefused>> {
        let mut tx = self.begin_write().await?;
        let routine = report.routine.to_string();
        let row = sqlx::query(
            "SELECT status, assignee_agent_id FROM routines WHERE id = ? AND company_id = ?",
        )
        .bind(routine.clone())
        .bind(company.to_string())
        .fetch_optional(&mut *tx)
        .await?;
        let Some(row) = row else {
            return Ok(Err(CheckRefused::Missing));
        };
        if opt_text(&row, "assignee_agent_id")? != Some(report.agent.to_string()) {
            return Ok(Err(CheckRefused::NotYours));
        }
        // One that is on, when there are several.
        let trigger: Option<(String, i64)> = sqlx::query_as(
            "SELECT id, CAST(enabled AS BIGINT) FROM routine_triggers \
             WHERE routine_id = ? AND company_id = ? AND kind = ? AND archived = 0 \
             ORDER BY enabled DESC, created_at, id LIMIT 1",
        )
        .bind(routine.clone())
        .bind(company.to_string())
        .bind(STANDING_CHECK)
        .fetch_optional(&mut *tx)
        .await?;
        let Some((trigger, enabled)) = trigger else {
            return Ok(Err(CheckRefused::NotACheck));
        };
        if text(&row, "status")? != "active" || enabled == 0 {
            return Ok(Err(CheckRefused::NotActive));
        }
        if let Some(issue) = report.issue {
            let ids = BTreeSet::from([issue]);
            let there = readable_issue_ids_on(&mut tx, company, scope, &ids).await?;
            if there.is_empty() {
                return Ok(Err(CheckRefused::NoTask));
            }
        }
        let (run, at) = (new_id(), fmt_time(now()));
        let outcome = if report.acted {
            "acted"
        } else {
            "nothing_needed"
        };
        let mut payload = json!({ "outcome": outcome, "note": report.note });
        if report.issue.is_some() {
            payload[ABOUT_TASK] = json!(true);
        }
        sqlx::query(
            "INSERT INTO routine_runs (id, company_id, routine_id, trigger_id, source, status, \
             triggered_at, completed_at, trigger_payload, linked_issue_id, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, 'completed', ?, ?, ?, ?, ?, ?)",
        )
        .bind(run.to_string())
        .bind(company.to_string())
        .bind(routine.clone())
        .bind(trigger.clone())
        .bind(STANDING_CHECK)
        .bind(at.clone())
        .bind(at.clone())
        .bind(payload.to_string())
        .bind(report.issue.map(|id| id.to_string()))
        .bind(at.clone())
        .bind(at.clone())
        .execute(&mut *tx)
        .await?;
        // Everybody in the company reads this at the routine, and a task can
        // become private later.
        let result = match (report.acted, report.note) {
            (true, Some(note)) if report.issue.is_none() => format!("Acted: {note}"),
            (true, _) => "Acted".to_owned(),
            (false, _) => "Nothing needed".to_owned(),
        };
        sqlx::query(
            "UPDATE routine_triggers SET last_fired_at = ?, last_result = ?, updated_at = ? \
             WHERE id = ?",
        )
        .bind(at.clone())
        .bind(result)
        .bind(at.clone())
        .bind(trigger)
        .execute(&mut *tx)
        .await?;
        sqlx::query("UPDATE routines SET last_triggered_at = ? WHERE id = ?")
            .bind(at.clone())
            .bind(routine)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(Ok((run, at)))
    }
}
