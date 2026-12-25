//! What a responsibility is measured by: its metrics, how they are drawn, and
//! their readings (W4-35; TS `routes/responsibility-metrics.ts`,
//! `services/responsibility-metrics.ts`). Plan:
//! `docs/plans/parity/w4-35-responsibility-metrics.md`.

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::routing::{get, patch, post};
use paperclip_db::fmt_time;
use paperclip_db::responsibility_metrics::{
    Bar, HISTORY, MOST_SUPPORTING, Metric, NewMetric, PastReading, ReadBy, Recorded, WEEKS,
    WorkCounts, usual_display,
};
use serde::Deserialize;
use serde_json::{Value, json};
use time::format_description::well_known::Rfc3339;
use time::{Duration, OffsetDateTime, UtcOffset};
use uuid::Uuid;

use crate::AppState;
use crate::auth::Actor;
use crate::automation_rules::RECENT_DAYS;
use crate::error::ApiError;
use crate::responsibility_bars::{self as bars, Reading};
use crate::routes_automation::automated_share;
use crate::routes_privacy::note_change;
use crate::routes_responsibility::{
    LoadedResponsibility, assert_enabled, load_responsibility, load_to_report,
};
use crate::routes_responsibility_work::{id_of, named_missing, sent};
use crate::services::authorization::require_read_scope;

/// Names the bar's own metric in a path.
const PRIMARY: &str = "primary";
const MOST_READINGS: usize = 12;
const MOST_VALUE: f64 = 1e15;
const STALE_AFTER: Duration = Duration::days(14);
/// Clocks differ a little.
const GRACE: Duration = Duration::minutes(1);
/// The bar's reading and its entry in the history can differ by this much.
const SAME_READING: Duration = Duration::seconds(1);
const FUTURE: &str = "A reading cannot be in the future";
const PERCENT: &str = "A percent reading is a share from 0 to 100";

type Answer = Result<Json<Value>, ApiError>;

pub fn routes() -> axum::Router<AppState> {
    axum::Router::new()
        .route("/api/responsibilities/{id}/metrics", get(show).put(set))
        .route(
            "/api/responsibilities/{id}/metrics/{metric}",
            patch(draw).delete(remove),
        )
        .route(
            "/api/responsibilities/{id}/metrics/{metric}/readings",
            post(record),
        )
}

#[derive(Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Display {
    Number,
    Percent,
    Line,
    Bar,
}

impl Display {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Number => "number",
            Self::Percent => "percent",
            Self::Line => "line",
            Self::Bar => "bar",
        }
    }
}

#[derive(Deserialize, Clone, Copy)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Direction {
    AtLeast,
    AtMost,
}

impl Direction {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::AtLeast => "at_least",
            Self::AtMost => "at_most",
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct Past {
    value: f64,
    recorded_at: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub(crate) struct Definition {
    title: String,
    description: String,
    display: Display,
    unit: Option<String>,
    target: Option<f64>,
    direction: Option<Direction>,
    #[serde(default)]
    readings: Vec<Past>,
    readings_evidence: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct SetBody {
    primary_display: Option<Display>,
    metrics: Vec<Definition>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DrawBody {
    display: Display,
}

#[derive(Deserialize, Clone, Copy)]
#[serde(untagged)]
pub(crate) enum Sent {
    YesNo(bool),
    Number(f64),
}

impl Sent {
    pub(crate) fn reading(self, key: &str) -> Result<Reading, ApiError> {
        Ok(match self {
            Self::YesNo(is_so) => Reading::Bool(is_so),
            Self::Number(value) => Reading::Number(number(key, value)?),
        })
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct RecordBody {
    value: Sent,
    recorded_at: Option<String>,
    reading_id: Option<Uuid>,
    note: Option<String>,
}

fn invalid(message: impl Into<String>) -> ApiError {
    ApiError::validation(message.into())
}

/// Text of 1 to `most` characters without the spaces around it.
pub(crate) fn words(key: &str, text: &str, most: usize) -> Result<String, ApiError> {
    let text = text.trim();
    if text.is_empty() || text.chars().count() > most {
        return Err(invalid(format!("{key} must have 1 to {most} characters")));
    }
    Ok(text.to_owned())
}

pub(crate) fn number(key: &str, value: f64) -> Result<f64, ApiError> {
    if value.is_finite() && value.abs() <= MOST_VALUE {
        return Ok(value);
    }
    Err(invalid(format!("{key} must be a number up to 1e15")))
}

fn is_share(value: f64) -> bool {
    (0.0..=100.0).contains(&value)
}

/// When a reading was taken, not later than `now`.
fn when(text: &str, now: OffsetDateTime) -> Result<OffsetDateTime, ApiError> {
    let at = OffsetDateTime::parse(text, &Rfc3339).ok();
    let at = at.and_then(|at| at.checked_to_offset(UtcOffset::UTC));
    // The store sorts by the text, which needs a year of four digits.
    let at = at.filter(|at| (0..=9999).contains(&at.year()));
    let at = at.ok_or_else(|| invalid("recordedAt must be a time with its offset"))?;
    if at > now + GRACE {
        return Err(invalid(FUTURE));
    }
    Ok(at)
}

impl Definition {
    fn checked(self, now: OffsetDateTime) -> Result<NewMetric, ApiError> {
        let is_percent = self.display == Display::Percent;
        let unit = match &self.unit {
            Some(unit) => Some(words("unit", unit, 40)?),
            None => None,
        };
        if is_percent && unit.as_deref().is_some_and(|unit| unit != "%") {
            return Err(invalid("A percent metric's unit is always %"));
        }
        let target = match self.target {
            Some(target) => Some(number("target", target)?),
            None => None,
        };
        if is_percent && target.is_some_and(|target| !is_share(target)) {
            return Err(invalid("A percent target is a share from 0 to 100"));
        }
        if self.direction.is_some() && target.is_none() {
            return Err(invalid(
                "A direction needs a target; leave both out when there is none",
            ));
        }
        if self.readings.len() > MOST_READINGS {
            return Err(invalid(format!("readings must be at most {MOST_READINGS}")));
        }
        let mut readings = Vec::with_capacity(self.readings.len());
        for past in &self.readings {
            let value = number("value", past.value)?;
            if is_percent && !is_share(value) {
                return Err(invalid(PERCENT));
            }
            readings.push(PastReading {
                value,
                recorded_at: fmt_time(when(&past.recorded_at, now)?),
            });
        }
        readings.sort_by(|a, b| a.recorded_at.cmp(&b.recorded_at));
        let evidence = match &self.readings_evidence {
            Some(text) => Some(words("readingsEvidence", text, 500)?),
            None => None,
        };
        Ok(NewMetric {
            title: words("title", &self.title, 120)?,
            description: words("description", &self.description, 300)?,
            display: self.display.as_str().to_owned(),
            unit: if is_percent {
                Some("%".to_owned())
            } else {
                unit
            },
            target,
            direction: target.map(|_| {
                let direction = self.direction.unwrap_or(Direction::AtLeast);
                direction.as_str().to_owned()
            }),
            readings,
            evidence,
        })
    }
}

/// The metrics to set beside that of a bar. Each measures something else.
pub(crate) fn beside(
    bar: Option<&str>,
    definitions: Vec<Definition>,
) -> Result<Vec<NewMetric>, ApiError> {
    if definitions.len() > MOST_SUPPORTING {
        return Err(invalid(format!(
            "metrics must be at most {MOST_SUPPORTING}"
        )));
    }
    let now = paperclip_domain::now();
    let mut titles: Vec<String> = bar.iter().map(|title| title.to_lowercase()).collect();
    let mut metrics = Vec::with_capacity(definitions.len());
    for definition in definitions {
        let metric = definition.checked(now)?;
        let title = metric.title.to_lowercase();
        if titles.contains(&title) {
            return Err(invalid(
                "Each metric measures something different: a title repeats the bar's metric or another metric",
            ));
        }
        titles.push(title);
        metrics.push(metric);
    }
    Ok(metrics)
}

/// The ways the bar's own metric can be drawn.
pub(crate) fn bar_displays(kind: &str) -> &'static [&'static str] {
    match kind {
        "percentage" => &["percent", "line", "bar", "number"],
        "yes_no" => &["number"],
        _ => &["number", "line", "bar"],
    }
}

/// Load it for its owner, who alone sets metrics. Somebody else's is not found.
async fn owned(
    state: &AppState,
    actor: &Actor,
    id: &str,
) -> Result<(Uuid, String, LoadedResponsibility), ApiError> {
    assert_enabled(state).await?;
    let loaded = load_responsibility(state, actor, id, false).await?;
    match actor {
        Actor::Board { user_id, .. } => Ok((id_of(id)?, user_id.to_string(), loaded)),
        _ => Err(ApiError::forbidden("board access required")),
    }
}

async fn show(State(state): State<AppState>, actor: Actor, Path(id): Path<String>) -> Answer {
    assert_enabled(&state).await?;
    let loaded = load_responsibility(&state, &actor, &id, false).await?;
    read(&state, &actor, id_of(&id)?, &loaded).await
}

async fn set(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Answer {
    let (id, user, loaded) = owned(&state, &actor, &id).await?;
    let body: SetBody = sent(body)?;
    let bar = Bar::of(&loaded.row);
    let display = body.primary_display.map(Display::as_str);
    if let (Some(display), Some(bar)) = (display, &bar) {
        assert_drawn("This bar's metric", display, bar_displays(bar.kind))?;
    }
    let metrics = beside(bar.as_ref().map(|bar| bar.title.as_str()), body.metrics)?;
    let company = loaded.company_id;
    state
        .store
        .set_responsibility_metrics(company, id, bar.as_ref(), &metrics, display, &user)
        .await?;
    let named = metrics.iter().map(|metric| {
        json!({
            "title": metric.title,
            "display": metric.display,
            "readings": metric.readings.len(),
        })
    });
    let details = json!({
        "source": "owner",
        "primaryDisplay": display,
        "metrics": named.collect::<Vec<_>>(),
    });
    let on = ("responsibility", id);
    note_change(
        &state,
        &actor,
        company,
        "responsibility.metrics_set",
        on,
        &details,
    )
    .await;
    read(&state, &actor, id, &loaded).await
}

pub(crate) fn assert_drawn(what: &str, display: &str, ways: &[&str]) -> Result<(), ApiError> {
    if ways.contains(&display) {
        return Ok(());
    }
    Err(invalid(format!(
        "{what} can be drawn as {}",
        ways.join(", ")
    )))
}

/// The metric beside the bar's own that has this id.
async fn supporting(state: &AppState, id: Uuid, metric: &str) -> Result<Metric, ApiError> {
    let metrics = state.store.responsibility_metrics(id).await?;
    let mut metrics = metrics.into_iter().map(|(metric, _)| metric);
    let wanted = metric.to_lowercase();
    metrics
        .find(|metric| metric.position != 0 && metric.id == wanted)
        .ok_or_else(|| ApiError::not_found("Metric not found"))
}

async fn draw(
    State(state): State<AppState>,
    actor: Actor,
    Path((id, metric)): Path<(String, String)>,
    Json(body): Json<Value>,
) -> Answer {
    let (id, user, loaded) = owned(&state, &actor, &id).await?;
    let body: DrawBody = sent(body)?;
    let (company, display) = (loaded.company_id, body.display.as_str());
    let store = &state.store;
    let (metric, title, from) = if metric == PRIMARY {
        let bar = Bar::of(&loaded.row)
            .ok_or_else(|| invalid("This responsibility's bar has no metric to draw yet"))?;
        // Bars per week say nothing about a range.
        let ways: &[&str] = match bar.kind {
            "range" => &["number", "line"],
            kind => bar_displays(kind),
        };
        assert_drawn("This bar's metric", display, ways)?;
        let from = store
            .show_bar_metric(company, id, &bar, display, &user)
            .await?;
        (metric, bar.title, from)
    } else {
        let metric = supporting(&state, id, &metric).await?;
        let is_share = metric.display == "percent" || metric.unit.as_deref() == Some("%");
        let ways = bar_displays(if is_share { "percentage" } else { "volume" });
        assert_drawn("This metric", display, ways)?;
        store
            .show_metric(id, &metric.id, display)
            .await
            .map_err(named_missing)?;
        (metric.id, metric.title, Some(metric.display))
    };
    let details = json!({
        "metric": metric, "metricTitle": title, "from": from, "to": display,
    });
    let action = "responsibility.metric_display_changed";
    let on = ("responsibility", id);
    note_change(&state, &actor, company, action, on, &details).await;
    read(&state, &actor, id, &loaded).await
}

async fn remove(
    State(state): State<AppState>,
    actor: Actor,
    Path((id, metric)): Path<(String, String)>,
) -> Answer {
    let (id, _, loaded) = owned(&state, &actor, &id).await?;
    let metric = supporting(&state, id, &metric).await?;
    let store = &state.store;
    let gone = store.archive_metric(id, &metric.id).await;
    gone.map_err(named_missing)?;
    let details = json!({ "metricId": metric.id, "title": metric.title });
    let (action, on) = ("responsibility.metric_removed", ("responsibility", id));
    note_change(&state, &actor, loaded.company_id, action, on, &details).await;
    read(&state, &actor, id, &loaded).await
}

async fn record(
    State(state): State<AppState>,
    actor: Actor,
    Path((id, metric)): Path<(String, String)>,
    Json(body): Json<Value>,
) -> Result<(StatusCode, Json<Value>), ApiError> {
    assert_enabled(&state).await?;
    let loaded = load_to_report(&state, &actor, &id, false).await?;
    let id = id_of(&id)?;
    let body: RecordBody = sent(body)?;
    let status = loaded.row["status"].as_str().unwrap_or_default();
    if !matches!(status, "proposed" | "active") {
        return Err(invalid(
            "Readings are recorded only on a proposed or active responsibility",
        ));
    }
    let agent = match &actor {
        Actor::Agent { agent_id, .. } => Some(*agent_id),
        _ => None,
    };
    if agent.is_some() && body.recorded_at.is_some() {
        return Err(ApiError::forbidden(
            "An agent records what is true now: leave recordedAt out. Only the owner can record a past reading",
        ));
    }
    if agent.is_some() && body.reading_id.is_some() {
        return Err(ApiError::forbidden("Only the owner can correct a reading"));
    }
    let at = match &body.recorded_at {
        Some(at) => Some(when(at, paperclip_domain::now())?),
        None => None,
    };
    let note = match &body.note {
        Some(note) => Some(words("note", note, 500)?),
        None => None,
    };
    let by = ReadBy {
        agent,
        user: agent.is_none().then(|| loaded.owner.clone()),
        at,
        note,
    };
    let is_primary = metric == PRIMARY;
    let (title, value, done) = if is_primary {
        record_bar(&state, id, &loaded, &body, &by).await?
    } else {
        let metric = supporting(&state, id, &metric).await?;
        record_other(&state, id, &loaded, &metric, &body, &by).await?
    };
    let shown = match is_primary {
        true => PRIMARY,
        false => done.metric.as_str(),
    };
    let is_corrected = body.reading_id.is_some();
    let details = json!({
        "metricId": done.metric,
        "metric": shown,
        "metricTitle": title,
        "value": value,
        "recordedAt": done.at,
        "backdated": body.recorded_at.is_some(),
        "corrected": is_corrected,
    });
    let company = loaded.company_id;
    let action = "responsibility.metric_reading_recorded";
    let on = ("responsibility", id);
    note_change(&state, &actor, company, action, on, &details).await;
    let was = &loaded.row["metricCurrent"];
    if let Some(row) = done.changed.filter(|row| row["metricCurrent"] != *was) {
        let details = json!({
            "metricName": row["metricName"], "from": was, "to": row["metricCurrent"],
        });
        let action = "responsibility.metric_updated";
        note_change(&state, &actor, company, action, on, &details).await;
    }
    let reading = json!({
        "metric": shown,
        "value": value,
        "recordedAt": done.at,
        "corrected": is_corrected,
        "current": !done.is_past,
    });
    Ok((StatusCode::CREATED, Json(json!({ "reading": reading }))))
}

type Read = (String, f64, Recorded);

async fn record_bar(
    state: &AppState,
    id: Uuid,
    loaded: &LoadedResponsibility,
    body: &RecordBody,
    by: &ReadBy,
) -> Result<Read, ApiError> {
    let bar = Bar::of(&loaded.row)
        .ok_or_else(|| invalid("This responsibility's bar has no metric to read yet"))?;
    let reading = body.value.reading("value")?;
    if let Some(issue) = bars::reading_issue(bar.kind, Some(reading)) {
        return Err(invalid(issue));
    }
    let value =
        bars::normalize_reading(Some(reading)).ok_or_else(|| invalid("value is missing"))?;
    let (store, company) = (&state.store, loaded.company_id);
    let done = match body.reading_id {
        Some(reading) => {
            let corrected = (value, by.note.as_deref());
            store
                .correct_bar_reading(company, id, &bar, reading, corrected)
                .await
        }
        None => store.record_bar_reading(company, id, &bar, value, by).await,
    };
    Ok((bar.title, value, done.map_err(named_missing)?))
}

async fn record_other(
    state: &AppState,
    id: Uuid,
    loaded: &LoadedResponsibility,
    metric: &Metric,
    body: &RecordBody,
    by: &ReadBy,
) -> Result<Read, ApiError> {
    let value = match body.value {
        Sent::YesNo(_) => return Err(invalid("A supporting metric's reading is a number")),
        Sent::Number(value) => number("value", value)?,
    };
    if metric.display == "percent" && !is_share(value) {
        return Err(invalid(PERCENT));
    }
    let (store, company) = (&state.store, loaded.company_id);
    let done = match body.reading_id {
        Some(reading) => {
            let corrected = (value, by.note.as_deref());
            store
                .correct_metric_reading(&metric.id, reading, corrected)
                .await
        }
        None => {
            store
                .record_metric_reading(company, id, &metric.id, value, by)
                .await
        }
    };
    Ok((metric.title.clone(), value, done.map_err(named_missing)?))
}

/// A value that nobody recorded.
fn point(value: impl Into<Value>, at: OffsetDateTime) -> Value {
    json!({
        "id": null,
        "value": value.into(),
        "recordedAt": fmt_time(at),
        "recordedByAgentId": null,
        "recordedByUserId": null,
    })
}

fn time_of(text: &Value) -> Option<OffsetDateTime> {
    OffsetDateTime::parse(text.as_str()?, &Rfc3339).ok()
}

fn is_old(time: &Value, now: OffsetDateTime) -> bool {
    time_of(time).is_some_and(|at| now - at > STALE_AFTER)
}

/// The history of the bar, with what the bar reads when it is not in there: it
/// is older than the history.
fn with_bar_reading(row: &Value, mut history: Vec<Value>) -> Vec<Value> {
    let (Some(value), Some(at)) = (
        row["metricCurrent"].as_f64(),
        time_of(&row["metricUpdatedAt"]),
    ) else {
        return history;
    };
    let newest = history.last().and_then(|last| time_of(&last["recordedAt"]));
    if newest.is_none_or(|newest| newest < at - SAME_READING) {
        history.push(point(value, at));
    }
    let most = usize::try_from(HISTORY).unwrap_or_default();
    let extra = history.len().saturating_sub(most);
    history.split_off(extra)
}

fn period(display: &str) -> Option<&'static str> {
    (display == "bar").then_some("week")
}

fn bar_view(
    row: &Value,
    readings: &[Value],
    display: &str,
    is_starter: bool,
    now: OffsetDateTime,
) -> Option<Value> {
    let metric = bars::bar_metric_from_row(row)?;
    let latest = readings.last();
    let is_stale = row["metricCurrent"].is_number() && is_old(&row["metricUpdatedAt"], now);
    Some(json!({
        "key": if is_starter { "starter:bar_metric" } else { PRIMARY },
        "id": null,
        "role": "primary",
        "starter": is_starter.then_some("bar_metric"),
        "title": metric.name,
        "description": bars::status_rule(&metric),
        "display": display,
        "unit": metric.unit,
        "target": metric.target,
        "direction": metric.direction,
        "kind": metric.kind,
        "low": metric.low,
        "high": metric.high,
        "latest": latest,
        "readings": readings,
        "period": period(display),
        "stale": is_stale || latest.is_some_and(|last| is_old(&last["recordedAt"], now)),
        "note": null,
        "health": bars::row_health(row),
    }))
}

fn supporting_view(metric: &Metric, readings: &[Value], now: OffsetDateTime) -> Value {
    let latest = readings.last();
    json!({
        "key": metric.id,
        "id": metric.id,
        "role": "supporting",
        "starter": null,
        "title": metric.title,
        "description": metric.description,
        "display": metric.display,
        "unit": if metric.display == "percent" { Some("%") } else { metric.unit.as_deref() },
        "target": metric.target,
        "direction": metric.direction,
        "kind": null,
        "low": null,
        "high": null,
        "latest": latest,
        "readings": readings,
        "period": period(&metric.display),
        "stale": latest.is_some_and(|last| is_old(&last["recordedAt"], now)),
        "note": null,
        "health": null,
    })
}

/// A metric that comes from the work, shown while nobody chose any.
fn starter_view(starter: (&str, &str), text: (&str, String), readings: &[Value]) -> Value {
    let ((key, display), (title, description)) = (starter, text);
    json!({
        "key": format!("starter:{key}"),
        "id": null,
        "role": "supporting",
        "starter": key,
        "title": title,
        "description": description,
        "display": display,
        "unit": null,
        "target": null,
        "direction": null,
        "kind": null,
        "low": null,
        "high": null,
        "latest": readings.last(),
        "readings": readings,
        "period": period(display),
        "stale": false,
        "note": null,
        "health": null,
    })
}

fn open_tasks(counts: &WorkCounts, now: OffsetDateTime) -> Value {
    let text = "Tasks under this responsibility that are not done or cancelled, counted now.";
    let mut view = starter_view(
        ("open_tasks", "number"),
        ("Open tasks", text.to_owned()),
        &[point(counts.open, now)],
    );
    if counts.blocked > 0 {
        view["note"] = json!(format!("{} blocked", counts.blocked));
    }
    view
}

fn finished_tasks(counts: &WorkCounts, now: OffsetDateTime) -> Value {
    let weeks = counts.finished.iter().zip(0_i64..);
    let first = now - Duration::weeks(i64::try_from(WEEKS).unwrap_or_default());
    let readings: Vec<_> = weeks
        .map(|(count, week)| point(*count, first + Duration::weeks(week)))
        .collect();
    let text = format!(
        "Tasks under this responsibility marked done, per week, over the last {WEEKS} weeks."
    );
    starter_view(
        ("tasks_finished", "bar"),
        ("Tasks finished per week", text),
        &readings,
    )
}

fn automated_work(share: f64, now: OffsetDateTime) -> Value {
    let text = format!(
        "Running routines as a share of running routines and the tasks done by hand in the last \
         {RECENT_DAYS} days."
    );
    // From 0 to 100.
    let share = (share * 100.0).round() as i64;
    let mut view = starter_view(
        ("automation_share", "percent"),
        ("Work that runs on routines", text),
        &[point(share, now)],
    );
    view["unit"] = json!("%");
    view
}

/// What the work says, after the bar's own metric when it has one, three at
/// most. A chart with nothing in it is never shown.
fn starters(
    bar: Option<Value>,
    counts: &WorkCounts,
    share: Option<f64>,
    now: OffsetDateTime,
) -> Vec<Value> {
    let is_alone = bar.is_none();
    let mut shown: Vec<_> = bar.into_iter().collect();
    let has_finished = counts.finished.iter().any(|count| *count > 0);
    if counts.blocked > 0 {
        shown.push(open_tasks(counts, now));
    }
    if has_finished {
        shown.push(finished_tasks(counts, now));
    }
    shown.extend(share.map(|share| automated_work(share, now)));
    let has_open = counts.open > 0 && counts.blocked == 0;
    if has_open || (is_alone && shown.is_empty()) {
        shown.push(open_tasks(counts, now));
    }
    shown.truncate(MOST_SUPPORTING + 1);
    shown
}

async fn read(state: &AppState, actor: &Actor, id: Uuid, loaded: &LoadedResponsibility) -> Answer {
    let (store, row) = (&state.store, &loaded.row);
    let now = paperclip_domain::now();
    let bar = Bar::of(row);
    let mut own = None;
    let mut others = Vec::new();
    for (metric, readings) in store.responsibility_metrics(id).await? {
        if metric.position != 0 {
            others.push((metric, readings));
        } else if bar.as_ref().is_some_and(|bar| bar.is_measured_by(&metric)) {
            own = Some((metric, readings));
        }
    }
    let (own, history) = own.map_or((None, Vec::new()), |(own, history)| (Some(own), history));
    let history = with_bar_reading(row, history);
    let usual = bar
        .as_ref()
        .map_or("number", |bar| usual_display(bar.kind, history.len()));
    let mut all = others.iter().map(|(metric, _)| metric).chain(&own);
    let chooser = all.find(|metric| metric.is_chosen());
    let (metrics, chosen_by) = if others.is_empty() && chooser.is_none() {
        let scope = require_read_scope(actor)?;
        let counts = store
            .responsibility_work_counts(loaded.company_id, id, &scope, now)
            .await?;
        let own = bar_view(row, &history, usual, true, now);
        let of = (loaded.owner.as_str(), id);
        let share = match row["status"].as_str() {
            Some("active") => automated_share(state, loaded.company_id, of, &scope).await?,
            _ => None,
        };
        (starters(own, &counts, share, now), None)
    } else {
        let display = own.as_ref().map_or(usual, |metric| metric.display.as_str());
        let kind = bar.as_ref().map_or("volume", |bar| bar.kind);
        let display = match bar_displays(kind).contains(&display) {
            true => display,
            false => usual,
        };
        let mut metrics: Vec<_> = bar_view(row, &history, display, false, now)
            .into_iter()
            .collect();
        let others = others.iter();
        metrics.extend(others.map(|(metric, readings)| supporting_view(metric, readings, now)));
        let by = chooser.map(|by| json!({ "agentId": by.by_agent, "userId": by.by_user }));
        (metrics, by)
    };
    let is_chosen = chooser.is_some() || !others.is_empty();
    Ok(Json(json!({
        "responsibilityId": id,
        "source": if is_chosen { "chosen" } else { "starter" },
        "chosenBy": chosen_by,
        "metrics": metrics,
        "historyLimit": HISTORY,
    })))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::routes_responsibility::patch_responsibility;
    use crate::routes_summary_slots::tests::{World, id_in, status_of};

    impl World {
        /// Something Ann is responsible for: mail answered in at most two days.
        async fn gauge(&self, status: &str) -> Uuid {
            self.duties_on().await;
            let Actor::Board { user_id, .. } = &self.ann else {
                unreachable!("Ann is a person");
            };
            let new = json!({
                "title": "Mail", "status": status, "standard": "Quick answers",
                "metricKind": "volume", "metricName": "Days to answer", "metricUnit": "days",
                "metricDirection": "at_most", "metricTarget": 2.0,
            });
            let store = &self.state.store;
            let made = store
                .create_responsibility(self.company, &user_id.to_string(), &new)
                .await;
            id_in(&made.unwrap()["id"])
        }

        async fn measured(&self, by: &Actor, duty: Uuid) -> Answer {
            show(
                State(self.state.clone()),
                by.clone(),
                Path(duty.to_string()),
            )
            .await
        }

        async fn measure(&self, by: &Actor, duty: Uuid, body: Value) -> Answer {
            let state = State(self.state.clone());
            set(state, by.clone(), Path(duty.to_string()), Json(body)).await
        }

        async fn drawn(&self, duty: Uuid, metric: &str, display: &str) -> Answer {
            let path = Path((duty.to_string(), metric.to_owned()));
            let body = Json(json!({ "display": display }));
            draw(State(self.state.clone()), self.ann.clone(), path, body).await
        }

        async fn took(
            &self,
            by: &Actor,
            duty: Uuid,
            metric: &str,
            body: Value,
        ) -> Result<Value, ApiError> {
            let path = Path((duty.to_string(), metric.to_owned()));
            let state = State(self.state.clone());
            let made = record(state, by.clone(), path, Json(body)).await;
            made.map(|(_, Json(made))| made["reading"].clone())
        }

        async fn reads(&self, duty: Uuid) -> Value {
            let store = &self.state.store;
            store.get_responsibility(duty).await.unwrap()["metricCurrent"].clone()
        }

        async fn reported(&self, by: &Actor, duty: Uuid, body: Value) -> u16 {
            let (state, path) = (State(self.state.clone()), Path(duty.to_string()));
            status_of(patch_responsibility(state, by.clone(), path, Json(body)).await)
        }
    }

    fn keys(shown: &Value) -> Vec<&str> {
        let metrics = shown["metrics"].as_array().unwrap().iter();
        metrics.map(|one| one["key"].as_str().unwrap()).collect()
    }

    fn values(metric: &Value) -> Vec<f64> {
        let readings = metric["readings"].as_array().unwrap().iter();
        readings.map(|one| one["value"].as_f64().unwrap()).collect()
    }

    fn definition(title: &str) -> Value {
        json!({ "title": title, "description": "Counted by hand", "display": "number" })
    }

    #[tokio::test]
    async fn every_reading_of_the_bar_joins_its_history() {
        let w = World::new().await;
        let duty = w.gauge("active").await;
        let shown = w.measured(&w.ann, duty).await.unwrap();
        assert_eq!(shown["source"], "starter");
        assert_eq!(keys(&shown), ["starter:bar_metric"]);
        let own = &shown["metrics"][0];
        assert_eq!(own["latest"], Value::Null);
        assert_eq!(own["health"], "not_measured");
        assert_eq!(
            own["description"],
            "On track at 2 or less; at risk up to 2.67"
        );

        // By the older way, by the new one, and one from before.
        let status = w
            .reported(&w.ann, duty, json!({ "metricCurrent": 4 }))
            .await;
        assert_eq!(status, 200);
        let took = w.took(&w.ann, duty, PRIMARY, json!({ "value": 2 })).await;
        assert_eq!(took.unwrap()["current"], true);
        let past = json!({ "value": 9, "recordedAt": "2020-01-01T02:00:00+02:00", "note": "Then" });
        let took = w.took(&w.ann, duty, PRIMARY, past).await.unwrap();
        assert_eq!(took["current"], false);
        assert_eq!(took["recordedAt"], "2020-01-01T00:00:00.000Z");
        assert_eq!(w.reads(duty).await, json!(2.0));
        let shown = w.measured(&w.ann, duty).await.unwrap();
        let own = &shown["metrics"][0];
        assert_eq!(values(own), [9.0, 4.0, 2.0]);
        assert_eq!(
            (&own["display"], &own["health"]),
            (&json!("line"), &json!("on_track"))
        );

        // The newest one is what the bar reads, so correcting it changes both.
        let ids: Vec<_> = (0..3).map(|at| own["readings"][at]["id"].clone()).collect();
        for (id, value) in [(&ids[2], 3), (&ids[0], 8)] {
            let body = json!({ "value": value, "readingId": id });
            let took = w.took(&w.ann, duty, PRIMARY, body).await.unwrap();
            assert_eq!(took["corrected"], true);
        }
        assert_eq!(w.reads(duty).await, json!(3.0));
        let shown = w.measured(&w.ann, duty).await.unwrap();
        assert_eq!(values(&shown["metrics"][0]), [8.0, 4.0, 3.0]);
        // One that was cleared does not come back.
        let status = w
            .reported(&w.ann, duty, json!({ "metricCurrent": null }))
            .await;
        assert_eq!(status, 200);
        let body = json!({ "value": 1, "readingId": ids[2] });
        let _ = w.took(&w.ann, duty, PRIMARY, body).await.unwrap();
        assert_eq!(w.reads(duty).await, Value::Null);

        // Another template starts another history.
        let other = json!({ "metricKind": "percentage", "metricUnit": "%", "metricCurrent": 50 });
        assert_eq!(w.reported(&w.ann, duty, other).await, 200);
        let shown = w.measured(&w.ann, duty).await.unwrap();
        assert_eq!(values(&shown["metrics"][0]), [50.0]);
        for wrong in [
            json!({ "value": 101 }),
            json!({ "value": true }),
            json!({ "value": 1, "recordedAt": "2999-01-01T00:00:00Z" }),
            json!({ "value": 1, "recordedAt": "yesterday" }),
            json!({ "value": 1, "note": " " }),
            json!({ "value": "1" }),
        ] {
            assert_eq!(status_of(w.took(&w.ann, duty, PRIMARY, wrong).await), 422);
        }
        let body = json!({ "value": 1, "readingId": Uuid::now_v7() });
        assert_eq!(status_of(w.took(&w.ann, duty, PRIMARY, body).await), 404);
    }

    #[tokio::test]
    async fn a_value_for_another_bar_is_not_stored() {
        let w = World::new().await;
        let duty = w.gauge("active").await;
        let store = &w.state.store;
        let row = store.get_responsibility(duty).await.unwrap();
        let bar = Bar::of(&row).unwrap();
        let renamed = json!({ "metricName": "Letters" });
        assert_eq!(w.reported(&w.ann, duty, renamed).await, 200);
        let by = ReadBy::default();
        let done = store
            .record_bar_reading(w.company, duty, &bar, 3.0, &by)
            .await;
        assert!(matches!(done, Err(paperclip_db::StoreError::Conflict(_))));
        // Nor by the older way.
        let set = json!({ "metricCurrent": 3.0 });
        let done = store
            .update_responsibility(w.company, duty, &set, &by, Some(&row))
            .await;
        assert!(matches!(done, Err(paperclip_db::StoreError::Conflict(_))));
        assert_eq!(w.reads(duty).await, Value::Null);
        // What does not touch the bar is stored.
        let set = json!({ "title": "Post" });
        let done = store
            .update_responsibility(w.company, duty, &set, &by, Some(&row))
            .await;
        assert_eq!(done.unwrap()["title"], "Post");
    }

    #[tokio::test]
    async fn a_correction_changes_what_the_bar_reads_only_when_it_reads_it() {
        let w = World::new().await;
        let duty = w.gauge("active").await;
        let _ = w.took(&w.ann, duty, PRIMARY, json!({ "value": 4 })).await;
        let shown = w.measured(&w.ann, duty).await.unwrap();
        let newest = shown["metrics"][0]["latest"]["id"].clone();
        let none = json!({ "metricCurrent": null });
        assert_eq!(w.reported(&w.ann, duty, none).await, 200);
        let past = json!({ "value": 9, "recordedAt": "2020-01-01T00:00:00Z" });
        let _ = w.took(&w.ann, duty, PRIMARY, past).await.unwrap();
        assert_eq!(w.reads(duty).await, json!(9.0));
        let body = json!({ "value": 5, "readingId": newest });
        let _ = w.took(&w.ann, duty, PRIMARY, body).await.unwrap();
        assert_eq!(w.reads(duty).await, json!(9.0));
    }

    #[tokio::test]
    async fn a_newer_reading_stays() {
        let w = World::new().await;
        let duty = w.gauge("active").await;
        // A clock that is a little ahead.
        let soon = fmt_time(paperclip_domain::now() + Duration::seconds(30));
        let ahead = json!({ "value": 7, "recordedAt": soon });
        let _ = w.took(&w.ann, duty, PRIMARY, ahead).await.unwrap();
        let status = w
            .reported(&w.ann, duty, json!({ "metricCurrent": 1 }))
            .await;
        assert_eq!(status, 200);
        assert_eq!(w.reads(duty).await, json!(7.0));
        let shown = w.measured(&w.ann, duty).await.unwrap();
        assert_eq!(values(&shown["metrics"][0]), [1.0, 7.0]);
    }

    #[tokio::test]
    async fn an_agent_that_runs_it_reports_without_seeing_it() {
        let w = World::new().await;
        let duty = w.gauge("active").await;
        let body = json!({ "metrics": [definition("Letters")] });
        let shown = w.measure(&w.ann, duty, body).await.unwrap();
        let letters = shown["metrics"][1]["id"].as_str().unwrap().to_owned();
        let key = |person: &str| Actor::Agent {
            agent_id: w.writer,
            company_id: w.company,
            responsible_user_id: person.to_owned(),
            run_id: None,
            relayed_human_user_id: None,
        };
        let value = || json!({ "metricCurrent": 1 });
        assert_eq!(w.reported(&key("unknown"), duty, value()).await, 403);
        w.run(
            "UPDATE responsibilities SET run_by_agent_id = ?",
            &[&w.writer.to_string()],
        )
        .await;
        for person in ["unknown", crate::auth::EVERYBODY] {
            let agent = key(person);
            let (state, path) = (State(w.state.clone()), Path(duty.to_string()));
            let made = patch_responsibility(state, agent.clone(), path, Json(value())).await;
            let body = axum::body::to_bytes(made.unwrap().into_body(), usize::MAX).await;
            let told: Value = serde_json::from_slice(&body.unwrap()).unwrap();
            assert_eq!(told["metricCurrent"], json!(1.0));
            assert_eq!(told.as_object().unwrap().len(), 4);
            let took = w.took(&agent, duty, &letters, json!({ "value": 5 })).await;
            assert_eq!(took.unwrap()["value"], json!(5.0));
            assert_eq!(status_of(w.measured(&agent, duty).await), 403);
        }
        // Not when it works for the local operator, whose this is not.
        assert_eq!(w.reported(&key("local-board"), duty, value()).await, 403);
    }

    #[tokio::test]
    async fn an_agent_reports_on_what_it_works_under() {
        let w = World::new().await;
        let duty = w.gauge("active").await;
        let task = w.task("Open", "todo", &w.ann, false).await;
        let agent = w.at_work(task, &w.ann).await;
        let value = || json!({ "value": 1 });
        let same = json!({ "metricCurrent": 2 });
        // It has nothing under it yet.
        assert_eq!(status_of(w.took(&agent, duty, PRIMARY, value()).await), 403);
        w.run(
            "UPDATE issues SET assignee_agent_id = ? WHERE id = ?",
            &[&w.writer.to_string(), &task.to_string()],
        )
        .await;
        let body = json!({ "items": [{ "kind": "task", "id": task }] });
        let _ = w.put_under(&w.ann, duty, body).await.unwrap();
        let took = w.took(&agent, duty, PRIMARY, value()).await.unwrap();
        assert_eq!(took["current"], true);
        assert_eq!(w.reported(&agent, duty, same.clone()).await, 200);
        assert_eq!(w.reads(duty).await, json!(2.0));
        let shown = w.measured(&agent, duty).await.unwrap();
        let readings = &shown["metrics"][0]["readings"];
        assert_eq!(readings[1]["recordedByAgentId"], json!(w.writer));
        assert_eq!(readings[1]["recordedByUserId"], Value::Null);

        // Only what is true now, and nothing else.
        for wrong in [
            json!({ "value": 1, "recordedAt": "2020-01-01T00:00:00Z" }),
            json!({ "value": 1, "readingId": readings[0]["id"] }),
        ] {
            assert_eq!(status_of(w.took(&agent, duty, PRIMARY, wrong).await), 403);
        }
        let none = json!({ "metrics": [] });
        assert_eq!(status_of(w.measure(&agent, duty, none).await), 403);

        // Not in a run for somebody else, nor on what is not active.
        let other = w.at_work(task, &w.ben).await;
        assert_ne!(status_of(w.took(&other, duty, PRIMARY, value()).await), 200);
        assert_ne!(w.reported(&other, duty, same.clone()).await, 200);
        w.run("UPDATE responsibilities SET status = 'proposed'", &[])
            .await;
        assert_eq!(status_of(w.took(&agent, duty, PRIMARY, value()).await), 403);
        // By the older way it does what Ann could, as she directs the run.
        assert_eq!(w.reported(&agent, duty, same.clone()).await, 200);
        // Ann may, until she lets it go.
        let _ = w.took(&w.ann, duty, PRIMARY, value()).await.unwrap();
        w.run("UPDATE responsibilities SET status = 'let_go'", &[])
            .await;
        assert_eq!(status_of(w.took(&w.ann, duty, PRIMARY, value()).await), 422);
        w.run("UPDATE responsibilities SET status = 'active'", &[])
            .await;
        w.distrust().await;
        assert_eq!(status_of(w.took(&agent, duty, PRIMARY, value()).await), 403);
    }

    #[tokio::test]
    async fn an_owner_sets_two_more() {
        let w = World::new().await;
        let duty = w.gauge("active").await;
        let mut share = definition("Answered");
        share["display"] = json!("percent");
        share["target"] = json!(90);
        share["readings"] = json!([
            { "value": 70, "recordedAt": "2026-02-01T00:00:00Z" },
            { "value": 60, "recordedAt": "2026-01-01T00:00:00Z" },
        ]);
        let body = json!({ "primaryDisplay": "bar", "metrics": [share, definition("Letters")] });
        let shown = w.measure(&w.ann, duty, body).await.unwrap();
        assert_eq!(shown["source"], "chosen");
        assert!(shown["chosenBy"]["userId"].is_string());
        let metrics = &shown["metrics"];
        assert_eq!(metrics[0]["key"], PRIMARY);
        assert_eq!(
            (&metrics[0]["display"], &metrics[0]["period"]),
            (&json!("bar"), &json!("week"))
        );
        assert_eq!(values(&metrics[1]), [60.0, 70.0]);
        assert_eq!(
            (&metrics[1]["unit"], &metrics[1]["direction"]),
            (&json!("%"), &json!("at_least"))
        );
        assert_eq!(metrics[1]["stale"], true);
        let (first, second) = (
            metrics[1]["id"].as_str().unwrap(),
            metrics[2]["id"].as_str().unwrap(),
        );

        let _ = w
            .took(&w.ann, duty, second, json!({ "value": 5 }))
            .await
            .unwrap();
        for wrong in [json!({ "value": 120 }), json!({ "value": true })] {
            assert_eq!(status_of(w.took(&w.ann, duty, first, wrong).await), 422);
        }
        // Drawn in the ways its values allow.
        let shown = w.drawn(duty, first, "line").await.unwrap();
        assert_eq!(shown["metrics"][1]["display"], "line");
        assert_eq!(status_of(w.drawn(duty, second, "percent").await), 422);
        assert_eq!(status_of(w.drawn(duty, PRIMARY, "percent").await), 422);
        let shown = w.drawn(duty, PRIMARY, "number").await.unwrap();
        assert_eq!(shown["metrics"][0]["display"], "number");

        let path = Path((duty.to_string(), first.to_owned()));
        let state = State(w.state.clone());
        let shown = remove(state, w.ann.clone(), path).await.unwrap();
        assert_eq!(keys(&shown), [PRIMARY, second]);
        assert_eq!(
            status_of(w.took(&w.ann, duty, first, json!({ "value": 5 })).await),
            404
        );
        // Another set takes the place of this one.
        let body = json!({ "metrics": [definition("Calls")] });
        let shown = w.measure(&w.ann, duty, body).await.unwrap();
        assert_eq!(shown["metrics"][1]["title"], "Calls");
        assert_eq!(shown["metrics"].as_array().unwrap().len(), 2);
        // A metric of another responsibility is not there.
        let other = w.gauge("active").await;
        let calls = shown["metrics"][1]["id"].as_str().unwrap();
        assert_eq!(status_of(w.drawn(other, calls, "line").await), 404);
    }

    #[tokio::test]
    async fn a_wrong_set_changes_nothing() {
        let w = World::new().await;
        let duty = w.gauge("active").await;
        let with = |key: &str, value: Value| {
            let mut metric = definition("Letters");
            metric[key] = value;
            json!({ "metrics": [metric] })
        };
        let three = vec![definition("A"), definition("B"), definition("C")];
        let late = json!([{ "value": 1, "recordedAt": "2999-01-01T00:00:00Z" }]);
        for wrong in [
            json!({ "metrics": three }),
            json!({ "metrics": [definition("A"), definition(" a ")] }),
            json!({ "metrics": [definition("days to answer")] }),
            json!({ "metrics": [], "primaryDisplay": "percent" }),
            json!({ "metrics": [], "more": 1 }),
            with("title", json!(" ")),
            with("description", json!("x".repeat(301))),
            with("direction", json!("at_most")),
            with("target", json!(1e16)),
            with("display", json!("pie")),
            with("readings", late),
        ] {
            assert_eq!(status_of(w.measure(&w.ann, duty, wrong).await), 422);
        }
        assert_eq!(w.measured(&w.ann, duty).await.unwrap()["source"], "starter");
        let none = || json!({ "metrics": [] });
        assert_eq!(status_of(w.measure(&w.ben, duty, none()).await), 404);
        assert_eq!(status_of(w.measured(&w.ben, duty).await), 404);
        assert_eq!(status_of(w.measure(&w.viewer(), duty, none()).await), 403);
        let body = json!({ "value": 1 });
        assert_eq!(status_of(w.took(&w.ben, duty, PRIMARY, body).await), 404);
    }

    #[tokio::test]
    async fn the_work_speaks_while_nobody_chose() {
        let w = World::new().await;
        w.duties_on().await;
        let duty = w.duty(&w.ann, "Plain", "active").await;
        let shown = w.measured(&w.ann, duty).await.unwrap();
        assert_eq!(keys(&shown), ["starter:open_tasks"]);
        assert_eq!(values(&shown["metrics"][0]), [0.0]);
        let body = json!({ "value": 1 });
        assert_eq!(status_of(w.took(&w.ann, duty, PRIMARY, body).await), 422);

        let body = json!({ "items": [{ "kind": "project", "id": w.project }] });
        let _ = w.put_under(&w.ann, duty, body).await.unwrap();
        w.task("Open", "todo", &w.ann, false).await;
        w.task("Stuck", "blocked", &w.ann, false).await;
        // One of Ben's that Ann cannot read, put where it would count.
        let his = w.task("His", "todo", &w.ben, true).await;
        w.run(
            "INSERT INTO responsibility_links (id, company_id, responsibility_id, issue_id, \
             created_at) VALUES ('l', ?, ?, ?, '2026-01-01')",
            &[&w.company.to_string(), &duty.to_string(), &his.to_string()],
        )
        .await;
        let done = w.task("Done", "done", &w.ann, false).await;
        let old = w.task("Old", "done", &w.ann, false).await;
        let now = paperclip_domain::now();
        for (task, days) in [(done, 8), (old, 60)] {
            w.run(
                "UPDATE issues SET completed_at = ? WHERE id = ?",
                &[&fmt_time(now - Duration::days(days)), &task.to_string()],
            )
            .await;
        }
        let routine = w.routine().await;
        w.run(
            "UPDATE routines SET status = 'active', assignee_agent_id = ?",
            &[&w.writer.to_string()],
        )
        .await;
        let body = json!({ "items": [{ "kind": "routine", "id": routine }] });
        let _ = w.put_under(&w.ann, duty, body).await.unwrap();
        let shown = w.measured(&w.ann, duty).await.unwrap();
        let expected = ["open_tasks", "tasks_finished", "automation_share"];
        assert_eq!(keys(&shown), expected.map(|key| format!("starter:{key}")));
        // One routine beside three tasks by hand.
        let share = &shown["metrics"][2];
        assert_eq!((values(share), &share["unit"]), (vec![25.0], &json!("%")));
        let (open, finished) = (&shown["metrics"][0], &shown["metrics"][1]);
        assert_eq!(
            (values(open), &open["note"]),
            (vec![2.0], &json!("1 blocked"))
        );
        assert_eq!(values(finished), [0.0, 0.0, 0.0, 0.0, 1.0, 0.0]);
    }

    #[test]
    fn a_reading_from_before_the_history_is_shown() {
        let row = json!({ "metricCurrent": 4.0, "metricUpdatedAt": "2026-01-02T00:00:00.000Z" });
        let old = json!({ "value": 1.0, "recordedAt": "2026-01-01T00:00:00.000Z" });
        let same = json!({ "value": 4.0, "recordedAt": "2026-01-02T00:00:00.000Z" });
        assert_eq!(with_bar_reading(&row, vec![]).len(), 1);
        assert_eq!(with_bar_reading(&row, vec![old.clone()])[1]["value"], 4.0);
        assert_eq!(with_bar_reading(&row, vec![old.clone(), same]).len(), 2);
        assert_eq!(with_bar_reading(&row, vec![old; 12]).len(), 12);
        assert!(with_bar_reading(&json!({}), vec![]).is_empty());
    }
}
