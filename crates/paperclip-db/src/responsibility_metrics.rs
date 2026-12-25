//! What a responsibility is measured by, and the readings (W4-35; TS
//! `services/responsibility-metric-store.ts`,
//! `services/responsibility-metrics.ts`). Plan:
//! `docs/plans/parity/w4-35-responsibility-metrics.md`.
//!
//! The bar's own metric is on the responsibility. Its history hangs on a
//! metric at position 0 that measures the same thing. When the bar starts to
//! measure something else, that one is archived and the next reading starts a
//! new one.

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::AnyConnection;
use sqlx::any::AnyRow;
use time::{Duration, OffsetDateTime};
use uuid::Uuid;

use super::resource_visibility::{ReadScope, issue_read_condition};
use super::responsibility_work::{MEMBER_ROUTINES, MEMBER_TASKS};
use super::{
    RESPONSIBILITY, Store, StoreError, StoreResult, fmt_time, int, new_id, now, opt_text,
    p10_opt_f64, responsibility_from, text,
};

/// Metrics beside the bar's own.
pub const MOST_SUPPORTING: usize = 2;
/// So many of the newest readings are shown.
pub const HISTORY: i64 = 12;
/// So many weeks the finished tasks are counted for.
pub const WEEKS: usize = 6;

const METRIC: &str = "id, position, title, description, display, unit, target, direction, \
     created_by_agent_id, created_by_user_id";

/// What makes a bar, but for its reading.
const BAR: [&str; 7] = [
    "metricKind",
    "metricName",
    "metricUnit",
    "metricDirection",
    "metricTarget",
    "metricLow",
    "metricHigh",
];

/// The template a bar follows. Without one, a unit of "%" makes it a
/// percentage and anything else a volume.
pub fn metric_kind(kind: Option<&str>, unit: Option<&str>) -> &'static str {
    match kind {
        Some("volume") => "volume",
        Some("percentage") => "percentage",
        Some("yes_no") => "yes_no",
        Some("range") => "range",
        _ if unit.is_some_and(|unit| unit.trim() == "%") => "percentage",
        _ => "volume",
    }
}

/// How the bar's metric is drawn when nobody chose.
pub fn usual_display(kind: &str, readings: usize) -> &'static str {
    match kind {
        "percentage" => "percent",
        "yes_no" => "number",
        _ if readings >= 2 => "line",
        _ => "number",
    }
}

/// What a bar measures.
#[derive(Debug, Clone, PartialEq)]
pub struct Bar {
    pub kind: &'static str,
    pub title: String,
    pub unit: Option<String>,
    target: Option<f64>,
    direction: Option<String>,
}

impl Bar {
    /// From a responsibility as the store shows it. `None` without a metric.
    pub fn of(row: &Value) -> Option<Self> {
        let said = |key: &str| {
            let text = row[key].as_str().map(str::trim);
            text.filter(|text| !text.is_empty()).map(str::to_owned)
        };
        let title = said("metricName")?;
        let kind = metric_kind(row["metricKind"].as_str(), row["metricUnit"].as_str());
        let has_target = matches!(kind, "volume" | "percentage");
        let direction = || said("metricDirection").unwrap_or_else(|| "at_least".to_owned());
        Some(Self {
            kind,
            title,
            unit: match kind {
                "percentage" => Some("%".to_owned()),
                "yes_no" => None,
                _ => said("metricUnit"),
            },
            target: row["metricTarget"].as_f64().filter(|_| has_target),
            direction: has_target.then(direction),
        })
    }

    /// Whether `metric` carries the history of this bar.
    pub fn is_measured_by(&self, metric: &Metric) -> bool {
        metric.position == 0
            && metric.title.trim().to_lowercase() == self.title.to_lowercase()
            && metric.unit == self.unit
    }

    fn measures_the_same(&self, other: &Self) -> bool {
        (self.kind, &self.title, &self.unit) == (other.kind, &other.title, &other.unit)
    }
}

#[derive(Debug, Clone)]
pub struct Metric {
    pub id: String,
    /// 0 for the one that carries the bar's history.
    pub position: i64,
    pub title: String,
    pub description: Option<String>,
    pub display: String,
    pub unit: Option<String>,
    pub target: Option<f64>,
    pub direction: Option<String>,
    pub by_agent: Option<String>,
    pub by_user: Option<String>,
}

impl Metric {
    /// Whether somebody chose it. One that only carries readings has nobody.
    pub fn is_chosen(&self) -> bool {
        self.by_agent.is_some() || self.by_user.is_some()
    }
}

/// A reading from before a metric was set.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PastReading {
    pub value: f64,
    pub recorded_at: String,
}

/// A metric to set beside the bar's own, as a card that proposes it holds it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NewMetric {
    pub title: String,
    pub description: String,
    pub display: String,
    pub unit: Option<String>,
    pub target: Option<f64>,
    pub direction: Option<String>,
    pub readings: Vec<PastReading>,
    /// How those were counted.
    #[serde(rename = "readingsEvidence")]
    pub evidence: Option<String>,
}

/// Who chose a metric: the agent that proposed it, or a person.
#[derive(Debug, Clone, Copy)]
pub(super) enum Chooser<'a> {
    Agent(Uuid),
    User(&'a str),
}

impl Chooser<'_> {
    fn agent(self) -> Option<Uuid> {
        match self {
            Self::Agent(id) => Some(id),
            Self::User(_) => None,
        }
    }

    fn user(self) -> Option<String> {
        match self {
            Self::Agent(_) => None,
            Self::User(id) => Some(id.to_owned()),
        }
    }

    /// A reading that comes with what they chose.
    pub(super) fn reads(self, note: Option<String>) -> ReadBy {
        ReadBy {
            agent: self.agent(),
            user: self.user(),
            at: None,
            note,
        }
    }
}

/// Who read a value, when, and what they say about it.
#[derive(Debug, Clone, Default)]
pub struct ReadBy {
    pub agent: Option<Uuid>,
    pub user: Option<String>,
    /// Now, when left out.
    pub at: Option<OffsetDateTime>,
    pub note: Option<String>,
}

/// The work under a responsibility that its reader can see.
#[derive(Debug, Clone, Default)]
pub struct WorkCounts {
    pub open: i64,
    pub blocked: i64,
    /// Finished per week, the oldest first. The last week ends now.
    pub finished: Vec<i64>,
}

/// What became of a reading.
#[derive(Debug, Clone)]
pub struct Recorded {
    pub metric: String,
    pub at: String,
    /// The responsibility, when its bar reads something else now.
    pub changed: Option<Value>,
    /// It is older than what the bar reads and only joined the history.
    pub is_past: bool,
}

fn metric_from(row: &AnyRow) -> StoreResult<Metric> {
    Ok(Metric {
        id: text(row, "id")?,
        position: int(row, "position")?,
        title: text(row, "title")?,
        description: opt_text(row, "description")?,
        display: text(row, "display")?,
        unit: opt_text(row, "unit")?,
        target: p10_opt_f64(row, "target")?,
        direction: opt_text(row, "direction")?,
        by_agent: opt_text(row, "created_by_agent_id")?,
        by_user: opt_text(row, "created_by_user_id")?,
    })
}

fn missing(what: &str) -> StoreError {
    StoreError::NotFound(format!("{what} not found"))
}

impl Store {
    /// The metrics of a responsibility, each with its newest readings, the
    /// oldest of them first.
    pub async fn responsibility_metrics(
        &self,
        responsibility: Uuid,
    ) -> StoreResult<Vec<(Metric, Vec<Value>)>> {
        let mut conn = self.pool().acquire().await?;
        let mut found = Vec::new();
        for metric in metrics_on(&mut conn, &responsibility.to_string()).await? {
            let rows = sqlx::query(
                "SELECT id, value, recorded_at, recorded_by_agent_id, recorded_by_user_id \
                 FROM responsibility_metric_readings WHERE metric_id = ? \
                 ORDER BY recorded_at DESC, created_at DESC, id DESC LIMIT ?",
            )
            .bind(metric.id.clone())
            .bind(HISTORY)
            .fetch_all(&mut *conn)
            .await?;
            let reading = |row: &AnyRow| {
                Ok(json!({
                    "id": text(row, "id")?,
                    "value": p10_opt_f64(row, "value")?,
                    "recordedAt": text(row, "recorded_at")?,
                    "recordedByAgentId": opt_text(row, "recorded_by_agent_id")?,
                    "recordedByUserId": opt_text(row, "recorded_by_user_id")?,
                }))
            };
            let readings: StoreResult<Vec<_>> = rows.iter().rev().map(reading).collect();
            found.push((metric, readings?));
        }
        Ok(found)
    }

    /// Count the tasks under a responsibility that `scope` may read.
    pub async fn responsibility_work_counts(
        &self,
        company: Uuid,
        responsibility: Uuid,
        scope: &ReadScope,
        until: OffsetDateTime,
    ) -> StoreResult<WorkCounts> {
        let readable = issue_read_condition("i", scope);
        let weeks: String = (0..WEEKS)
            .map(|week| {
                format!(
                    ", COALESCE(SUM(CASE WHEN i.status = 'done' \
                       AND COALESCE(i.completed_at, i.updated_at) > ? \
                       AND COALESCE(i.completed_at, i.updated_at) <= ? \
                       THEN 1 ELSE 0 END), 0) AS week_{week}"
                )
            })
            .collect();
        let sql = format!(
            "WITH member_tasks (id) AS ({MEMBER_TASKS}) \
             SELECT COALESCE(SUM(CASE WHEN i.status NOT IN ('done', 'cancelled') \
                 THEN 1 ELSE 0 END), 0) AS open, \
               COALESCE(SUM(CASE WHEN i.status = 'blocked' THEN 1 ELSE 0 END), 0) AS blocked{weeks} \
             FROM member_tasks t CROSS JOIN issues i \
             WHERE i.id = t.id AND i.company_id = ? AND i.hidden_at IS NULL AND {}",
            readable.sql
        );
        let id = responsibility.to_string();
        let mut query = sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(id.clone())
            .bind(id);
        for week in 0..WEEKS {
            let back = i64::try_from(WEEKS - week).unwrap_or_default();
            let start = until - Duration::weeks(back);
            query = query
                .bind(fmt_time(start))
                .bind(fmt_time(start + Duration::weeks(1)));
        }
        query = query.bind(company.to_string());
        for value in readable.binds {
            query = query.bind(value);
        }
        let row = query.fetch_one(self.pool()).await?;
        let finished = (0..WEEKS).map(|week| int(&row, &format!("week_{week}")));
        Ok(WorkCounts {
            open: int(&row, "open")?,
            blocked: int(&row, "blocked")?,
            finished: finished.collect::<StoreResult<_>>()?,
        })
    }

    /// Whether an agent has a task, or a routine that is not archived, under a
    /// responsibility.
    pub async fn agent_works_under(
        &self,
        company: Uuid,
        responsibility: Uuid,
        agent: Uuid,
        scope: &ReadScope,
    ) -> StoreResult<bool> {
        let readable = issue_read_condition("i", scope);
        let sql = format!(
            "WITH member_tasks (id) AS ({MEMBER_TASKS}), member_routines (id) AS ({MEMBER_ROUTINES}) \
             SELECT CAST(COUNT(*) AS BIGINT) FROM (SELECT 1 AS one WHERE EXISTS \
                 (SELECT 1 FROM member_routines m CROSS JOIN routines ro \
                  WHERE ro.id = m.id AND ro.company_id = ? AND ro.assignee_agent_id = ? \
                    AND ro.status <> 'archived') \
               OR EXISTS (SELECT 1 FROM member_tasks t CROSS JOIN issues i \
                  WHERE i.id = t.id AND i.company_id = ? AND i.assignee_agent_id = ? \
                    AND i.hidden_at IS NULL AND {})) works",
            readable.sql
        );
        let mut query = sqlx::query_scalar::<_, i64>(sqlx::AssertSqlSafe(sql));
        for _ in 0..4 {
            query = query.bind(responsibility.to_string());
        }
        for _ in 0..2 {
            query = query.bind(company.to_string()).bind(agent.to_string());
        }
        for value in readable.binds {
            query = query.bind(value);
        }
        Ok(query.fetch_one(self.pool()).await? > 0)
    }

    /// Set the metrics beside the bar's own, in place of those there, and how
    /// the bar's own is drawn.
    pub async fn set_responsibility_metrics(
        &self,
        company: Uuid,
        responsibility: Uuid,
        bar: Option<&Bar>,
        metrics: &[NewMetric],
        display: Option<&str>,
        user: &str,
    ) -> StoreResult<()> {
        let mut tx = self.begin_write().await?;
        locked(&mut tx, company, responsibility, bar).await?;
        let (id, chooser) = (responsibility.to_string(), Chooser::User(user));
        replace_supporting(&mut tx, company, &id, metrics, chooser).await?;
        if let Some(bar) = bar {
            carrier(&mut tx, company, &id, bar, display, Some(chooser)).await?;
        }
        tx.commit().await?;
        Ok(())
    }

    /// Draw the bar's own metric in another way. Returns the way until now.
    /// Who chose the metric stays, or it is `user` when nobody did.
    pub async fn show_bar_metric(
        &self,
        company: Uuid,
        responsibility: Uuid,
        bar: &Bar,
        display: &str,
        user: &str,
    ) -> StoreResult<Option<String>> {
        let mut tx = self.begin_write().await?;
        locked(&mut tx, company, responsibility, Some(bar)).await?;
        let id = responsibility.to_string();
        let there = metrics_on(&mut tx, &id).await?;
        let there = there.into_iter().find(|metric| bar.is_measured_by(metric));
        let chooser = match &there {
            Some(metric) if metric.is_chosen() => None,
            _ => Some(Chooser::User(user)),
        };
        carrier(&mut tx, company, &id, bar, Some(display), chooser).await?;
        tx.commit().await?;
        Ok(there.map(|metric| metric.display))
    }

    /// Draw a metric beside the bar's own in another way.
    pub async fn show_metric(
        &self,
        responsibility: Uuid,
        metric: &str,
        display: &str,
    ) -> StoreResult<()> {
        let set = "display = ?";
        self.change_metric(responsibility, metric, set, display)
            .await
    }

    /// Take a metric beside the bar's own away. Its readings stay with it.
    pub async fn archive_metric(&self, responsibility: Uuid, metric: &str) -> StoreResult<()> {
        self.change_metric(responsibility, metric, "status = ?", "archived")
            .await
    }

    async fn change_metric(
        &self,
        responsibility: Uuid,
        metric: &str,
        set: &'static str,
        to: &str,
    ) -> StoreResult<()> {
        let sql = format!(
            "UPDATE responsibility_metrics SET {set}, updated_at = ? \
             WHERE id = ? AND responsibility_id = ? AND status = 'active' AND position <> 0"
        );
        let done = sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(to.to_owned())
            .bind(fmt_time(now()))
            .bind(metric.to_owned())
            .bind(responsibility.to_string())
            .execute(self.pool())
            .await?;
        match done.rows_affected() {
            0 => Err(missing("Metric")),
            _ => Ok(()),
        }
    }

    /// Record a reading of the bar's own metric. The bar reads it from now on,
    /// unless what it reads is newer.
    pub async fn record_bar_reading(
        &self,
        company: Uuid,
        responsibility: Uuid,
        bar: &Bar,
        value: f64,
        by: &ReadBy,
    ) -> StoreResult<Recorded> {
        let stamp = now();
        let at = fmt_time(by.at.unwrap_or(stamp));
        let mut tx = self.begin_write().await?;
        let row = locked(&mut tx, company, responsibility, Some(bar)).await?;
        let is_past = reads_newer(&row, &at);
        let id = responsibility.to_string();
        if !is_past {
            sqlx::query(
                "UPDATE responsibilities SET metric_current = ?, metric_updated_at = ?, \
                 updated_at = ? WHERE id = ?",
            )
            .bind(value)
            .bind(at.clone())
            .bind(fmt_time(stamp))
            .bind(id.clone())
            .execute(&mut *tx)
            .await?;
        }
        let metric = carrier(&mut tx, company, &id, bar, None, None).await?;
        add_reading(&mut tx, company, &metric, value, &at, by).await?;
        let changed = match is_past {
            true => None,
            false => Some(responsibility_on(&mut tx, company, responsibility).await?),
        };
        tx.commit().await?;
        Ok(Recorded {
            metric,
            at,
            changed,
            is_past,
        })
    }

    /// Correct a reading of the bar's own metric. When it is what the bar
    /// reads, the bar follows.
    pub async fn correct_bar_reading(
        &self,
        company: Uuid,
        responsibility: Uuid,
        bar: &Bar,
        reading: Uuid,
        corrected: (f64, Option<&str>),
    ) -> StoreResult<Recorded> {
        let mut tx = self.begin_write().await?;
        let row = locked(&mut tx, company, responsibility, Some(bar)).await?;
        let id = responsibility.to_string();
        let metric = carrier(&mut tx, company, &id, bar, None, None).await?;
        let at = correct(&mut tx, &metric, reading, corrected).await?;
        let newest: String = sqlx::query_scalar(
            "SELECT id FROM responsibility_metric_readings WHERE metric_id = ? \
             ORDER BY recorded_at DESC, created_at DESC, id DESC LIMIT 1",
        )
        .bind(metric.clone())
        .fetch_one(&mut *tx)
        .await?;
        let mut changed = None;
        // The bar can read another one, or none.
        if newest == reading.to_string()
            && row["metricCurrent"].is_number()
            && row["metricUpdatedAt"] == at.as_str()
        {
            sqlx::query(
                "UPDATE responsibilities SET metric_current = ?, updated_at = ? WHERE id = ?",
            )
            .bind(corrected.0)
            .bind(fmt_time(now()))
            .bind(id)
            .execute(&mut *tx)
            .await?;
            changed = Some(responsibility_on(&mut tx, company, responsibility).await?);
        }
        tx.commit().await?;
        Ok(Recorded {
            metric,
            at,
            changed,
            is_past: false,
        })
    }

    /// Record a reading of a metric beside the bar's own.
    pub async fn record_metric_reading(
        &self,
        company: Uuid,
        responsibility: Uuid,
        metric: &str,
        value: f64,
        by: &ReadBy,
    ) -> StoreResult<Recorded> {
        let stamp = now();
        let at = fmt_time(by.at.unwrap_or(stamp));
        let mut tx = self.begin_write().await?;
        let touched = sqlx::query(
            "UPDATE responsibility_metrics SET updated_at = ? \
             WHERE id = ? AND responsibility_id = ? AND status = 'active' AND position <> 0",
        )
        .bind(fmt_time(stamp))
        .bind(metric.to_owned())
        .bind(responsibility.to_string())
        .execute(&mut *tx)
        .await?;
        if touched.rows_affected() == 0 {
            return Err(missing("Metric"));
        }
        add_reading(&mut tx, company, metric, value, &at, by).await?;
        tx.commit().await?;
        Ok(Recorded {
            metric: metric.to_owned(),
            at,
            changed: None,
            is_past: false,
        })
    }

    /// Correct a reading of a metric beside the bar's own.
    pub async fn correct_metric_reading(
        &self,
        metric: &str,
        reading: Uuid,
        corrected: (f64, Option<&str>),
    ) -> StoreResult<Recorded> {
        let mut tx = self.begin_write().await?;
        let at = correct(&mut tx, metric, reading, corrected).await?;
        tx.commit().await?;
        Ok(Recorded {
            metric: metric.to_owned(),
            at,
            changed: None,
            is_past: false,
        })
    }
}

/// What was checked against the bar of `loaded` holds only while it is the
/// same.
pub(crate) fn assert_same_bar(loaded: &Value, is_now: &Value, set: &Value) -> StoreResult<()> {
    let is_about_bar = set
        .as_object()
        .is_some_and(|set| set.keys().any(|key| key.starts_with("metric")));
    let differs = BAR.iter().any(|key| loaded[*key] != is_now[*key]);
    if is_about_bar && differs {
        return Err(changed_meanwhile());
    }
    Ok(())
}

fn changed_meanwhile() -> StoreError {
    StoreError::Conflict("The bar of this responsibility changed meanwhile".to_owned())
}

/// Whether the bar reads something newer than `at`.
pub(crate) fn reads_newer(row: &Value, at: &str) -> bool {
    row["metricCurrent"].is_number() && row["metricUpdatedAt"].as_str().is_some_and(|has| has > at)
}

pub(crate) async fn responsibility_on(
    conn: &mut AnyConnection,
    company: Uuid,
    id: Uuid,
) -> StoreResult<Value> {
    let sql =
        format!("SELECT {RESPONSIBILITY} FROM responsibilities WHERE id = ? AND company_id = ?");
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id.to_string())
        .bind(company.to_string())
        .fetch_optional(&mut *conn)
        .await?;
    responsibility_from(&row.ok_or_else(|| missing("Responsibility"))?)
}

/// The responsibility, which has to measure what `bar` says still: a value was
/// checked against that.
async fn locked(
    conn: &mut AnyConnection,
    company: Uuid,
    id: Uuid,
    bar: Option<&Bar>,
) -> StoreResult<Value> {
    let row = responsibility_on(conn, company, id).await?;
    let same = match (bar, Bar::of(&row)) {
        (Some(bar), Some(has)) => bar.measures_the_same(&has),
        (None, None) => true,
        _ => false,
    };
    if !same {
        return Err(changed_meanwhile());
    }
    Ok(row)
}

async fn metrics_on(conn: &mut AnyConnection, responsibility: &str) -> StoreResult<Vec<Metric>> {
    let sql = format!(
        "SELECT {METRIC} FROM responsibility_metrics \
         WHERE responsibility_id = ? AND status = 'active' ORDER BY position"
    );
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(responsibility.to_owned())
        .fetch_all(&mut *conn)
        .await?;
    rows.iter().map(metric_from).collect()
}

/// The history of the bar ends here: it measures something else now.
pub(crate) async fn end_history(conn: &mut AnyConnection, responsibility: &str) -> StoreResult<()> {
    sqlx::query(
        "UPDATE responsibility_metrics SET status = 'archived', updated_at = ? \
         WHERE responsibility_id = ? AND status = 'active' AND position = 0",
    )
    .bind(fmt_time(now()))
    .bind(responsibility.to_owned())
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// Set the metrics beside the bar's own, in place of those there.
pub(super) async fn replace_supporting(
    conn: &mut AnyConnection,
    company: Uuid,
    responsibility: &str,
    metrics: &[NewMetric],
    chooser: Chooser<'_>,
) -> StoreResult<()> {
    sqlx::query(
        "UPDATE responsibility_metrics SET status = 'archived', updated_at = ? \
         WHERE responsibility_id = ? AND status = 'active' AND position <> 0",
    )
    .bind(fmt_time(now()))
    .bind(responsibility.to_owned())
    .execute(&mut *conn)
    .await?;
    for (new, position) in metrics.iter().take(MOST_SUPPORTING).zip(1_i64..) {
        let metric = Metric {
            id: new_id().to_string(),
            position,
            title: new.title.clone(),
            description: Some(new.description.clone()),
            display: new.display.clone(),
            unit: new.unit.clone(),
            target: new.target,
            direction: new.direction.clone(),
            by_agent: chooser.agent().map(|id| id.to_string()),
            by_user: chooser.user(),
        };
        insert_metric(conn, company, responsibility, &metric).await?;
        let by = chooser.reads(new.evidence.clone());
        for past in &new.readings {
            let at = &past.recorded_at;
            add_reading(conn, company, &metric.id, past.value, at, &by).await?;
        }
    }
    Ok(())
}

/// The metric that carries the history of `bar`, made when there is none.
/// `display` and `chooser` change it when they are given.
pub(super) async fn carrier(
    conn: &mut AnyConnection,
    company: Uuid,
    responsibility: &str,
    bar: &Bar,
    display: Option<&str>,
    chooser: Option<Chooser<'_>>,
) -> StoreResult<String> {
    let there = metrics_on(conn, responsibility).await?;
    let there = there.into_iter().find(|metric| metric.position == 0);
    if let Some(metric) = there {
        if bar.is_measured_by(&metric) {
            sqlx::query(
                "UPDATE responsibility_metrics SET target = ?, direction = ?, \
                 display = COALESCE(?, display), updated_at = ? WHERE id = ?",
            )
            .bind(bar.target)
            .bind(bar.direction.clone())
            .bind(display.map(str::to_owned))
            .bind(fmt_time(now()))
            .bind(metric.id.clone())
            .execute(&mut *conn)
            .await?;
            if let Some(chooser) = chooser {
                sqlx::query(
                    "UPDATE responsibility_metrics SET created_by_agent_id = ?, \
                     created_by_user_id = ? WHERE id = ?",
                )
                .bind(chooser.agent().map(|id| id.to_string()))
                .bind(chooser.user())
                .bind(metric.id.clone())
                .execute(&mut *conn)
                .await?;
            }
            return Ok(metric.id);
        }
        end_history(conn, responsibility).await?;
    }
    let metric = Metric {
        id: new_id().to_string(),
        position: 0,
        title: bar.title.clone(),
        description: None,
        display: display.unwrap_or(usual_display(bar.kind, 0)).to_owned(),
        unit: bar.unit.clone(),
        target: bar.target,
        direction: bar.direction.clone(),
        by_agent: chooser.and_then(Chooser::agent).map(|id| id.to_string()),
        by_user: chooser.and_then(Chooser::user),
    };
    insert_metric(conn, company, responsibility, &metric).await?;
    Ok(metric.id)
}

/// Put a reading that the bar shows already into its history.
pub(crate) async fn keep_reading(
    conn: &mut AnyConnection,
    company: Uuid,
    responsibility: &Value,
    value: f64,
    at: &str,
    by: &ReadBy,
) -> StoreResult<()> {
    let (Some(bar), Some(id)) = (Bar::of(responsibility), responsibility["id"].as_str()) else {
        return Ok(());
    };
    let metric = carrier(conn, company, id, &bar, None, None).await?;
    add_reading(conn, company, &metric, value, at, by).await
}

async fn insert_metric(
    conn: &mut AnyConnection,
    company: Uuid,
    responsibility: &str,
    new: &Metric,
) -> StoreResult<()> {
    let stamp = fmt_time(now());
    sqlx::query(
        "INSERT INTO responsibility_metrics (id, company_id, responsibility_id, position, title, \
         description, display, unit, target, direction, status, created_by_agent_id, \
         created_by_user_id, created_at, updated_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, 'active', ?, ?, ?, ?)",
    )
    .bind(new.id.clone())
    .bind(company.to_string())
    .bind(responsibility.to_owned())
    .bind(new.position)
    .bind(new.title.clone())
    .bind(new.description.clone())
    .bind(new.display.clone())
    .bind(new.unit.clone())
    .bind(new.target)
    .bind(new.direction.clone())
    .bind(new.by_agent.clone())
    .bind(new.by_user.clone())
    .bind(stamp.clone())
    .bind(stamp)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

async fn add_reading(
    conn: &mut AnyConnection,
    company: Uuid,
    metric: &str,
    value: f64,
    at: &str,
    by: &ReadBy,
) -> StoreResult<()> {
    sqlx::query(
        "INSERT INTO responsibility_metric_readings (id, company_id, metric_id, value, \
         recorded_at, recorded_by_agent_id, recorded_by_user_id, note, created_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(new_id().to_string())
    .bind(company.to_string())
    .bind(metric.to_owned())
    .bind(value)
    .bind(at.to_owned())
    .bind(by.agent.map(|id| id.to_string()))
    .bind(by.user.clone())
    .bind(by.note.clone())
    .bind(fmt_time(now()))
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// Returns when the corrected reading was taken.
async fn correct(
    conn: &mut AnyConnection,
    metric: &str,
    reading: Uuid,
    (value, note): (f64, Option<&str>),
) -> StoreResult<String> {
    let at: Option<String> = sqlx::query_scalar(
        "UPDATE responsibility_metric_readings SET value = ?, note = ? \
         WHERE id = ? AND metric_id = ? RETURNING recorded_at",
    )
    .bind(value)
    .bind(note.map(str::to_owned))
    .bind(reading.to_string())
    .bind(metric.to_owned())
    .fetch_optional(&mut *conn)
    .await?;
    at.ok_or_else(|| missing("Reading"))
}
