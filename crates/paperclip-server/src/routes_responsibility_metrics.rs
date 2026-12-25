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
    Bar, HISTORY, MOST_SUPPORTING, Metric, NewMetric, ReadBy, Recorded, WEEKS, WorkCounts,
    usual_display,
};
use serde::Deserialize;
use serde_json::{Value, json};
use time::format_description::well_known::Rfc3339;
use time::{Duration, OffsetDateTime, UtcOffset};
use uuid::Uuid;

use crate::AppState;
use crate::auth::Actor;
use crate::error::ApiError;
use crate::responsibility_bars::{self as bars, Reading};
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
enum Display {
    Number,
    Percent,
    Line,
    Bar,
}

impl Display {
    fn as_str(self) -> &'static str {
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
enum Direction {
    AtLeast,
    AtMost,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct Past {
    value: f64,
    recorded_at: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct Definition {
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
enum Sent {
    YesNo(bool),
    Number(f64),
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
fn words(key: &str, text: &str, most: usize) -> Result<String, ApiError> {
    let text = text.trim();
    if text.is_empty() || text.chars().count() > most {
        return Err(invalid(format!("{key} must have 1 to {most} characters")));
    }
    Ok(text.to_owned())
}

fn number(key: &str, value: f64) -> Result<f64, ApiError> {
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
            readings.push((value, when(&past.recorded_at, now)?));
        }
        let evidence = match &self.readings_evidence {
            Some(text) => Some(words("readingsEvidence", text, 500)?),
            None => None,
        };
        Ok(NewMetric {
            title: words("title", &self.title, 120)?,
            description: words("description", &self.description, 300)?,
            display: self.display.as_str(),
            unit: if is_percent {
                Some("%".to_owned())
            } else {
                unit
            },
            target,
            direction: target.map(|_| match self.direction {
                Some(Direction::AtMost) => "at_most",
                Some(Direction::AtLeast) | None => "at_least",
            }),
            readings,
            evidence,
        })
    }
}

/// The ways the bar's own metric can be drawn.
fn bar_displays(kind: &str) -> &'static [&'static str] {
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
    if body.metrics.len() > MOST_SUPPORTING {
        return Err(invalid(format!(
            "metrics must be at most {MOST_SUPPORTING}"
        )));
    }
    let bar = Bar::of(&loaded.row);
    let display = body.primary_display.map(Display::as_str);
    if let (Some(display), Some(bar)) = (display, &bar) {
        assert_drawn("This bar's metric", display, bar_displays(bar.kind))?;
    }
    let now = paperclip_domain::now();
    let mut titles: Vec<String> = bar.iter().map(|bar| bar.title.to_lowercase()).collect();
    let mut metrics = Vec::with_capacity(body.metrics.len());
    for definition in body.metrics {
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

fn assert_drawn(what: &str, display: &str, ways: &[&str]) -> Result<(), ApiError> {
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
        let ways = match bar.kind {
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
    let reading = match body.value {
        Sent::YesNo(is_so) => Reading::Bool(is_so),
        Sent::Number(value) => Reading::Number(number("value", value)?),
    };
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

/// What the work says, after the bar's own metric when it has one. A chart
/// with nothing in it is never shown.
fn starters(bar: Option<Value>, counts: &WorkCounts, now: OffsetDateTime) -> Vec<Value> {
    let is_alone = bar.is_none();
    let mut shown: Vec<_> = bar.into_iter().collect();
    let has_finished = counts.finished.iter().any(|count| *count > 0);
    if counts.blocked > 0 {
        shown.push(open_tasks(counts, now));
    }
    if has_finished {
        shown.push(finished_tasks(counts, now));
    }
    let has_open = counts.open > 0 && counts.blocked == 0;
    if has_open || (is_alone && shown.is_empty()) {
        shown.push(open_tasks(counts, now));
    }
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
    let chooser = others.iter().map(|(metric, _)| metric).chain(&own);
    let chooser = chooser.into_iter().find(|metric| metric.is_chosen());
    let (metrics, chosen_by) = if others.is_empty() && chooser.is_none() {
        let scope = require_read_scope(actor)?;
        let counts = store
            .responsibility_work_counts(loaded.company_id, id, &scope, now)
            .await?;
        let own = bar_view(row, &history, usual, true, now);
        (starters(own, &counts, now), None)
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
