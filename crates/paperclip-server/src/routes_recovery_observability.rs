//! Recovery observability overview (P33):
//! `GET /api/companies/{cid}/recovery-observability` — weekly
//! recovery rate against a threshold, recovery actions grouped
//! by cause and latest run error code, manager-takeover handoff
//! classification, and historical system-recovery backfill
//! counts. Read-only analytics over `issue_recovery_actions`
//! (W2-42, migration 0075), `heartbeat_runs`, and
//! `agent_wakeup_requests`; all aggregation runs in Rust over
//! portable `?`-bound SQL so SQLite and Postgres agree.
//!
//! Differences from TS: 404 instead of 403 for companies the
//! caller cannot reach or a malformed UUID (house
//! `require_company` divergence); deterministic tie-breaking in
//! `byCause`/`perCauseRouting` sorts (TS leaves ties in
//! database order).

use std::collections::HashMap;

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use paperclip_db::{HistoricalRecoveryCounts, RecoveryActionFactRow};
use serde::Serialize;
use serde_json::{Value, json};
use time::{Date, Duration, OffsetDateTime, UtcOffset};
use uuid::Uuid;

use crate::AppState;
use crate::auth::Actor;
use crate::error::ApiError;

pub const DEFAULT_RECOVERY_RATE_THRESHOLD_PERCENT: f64 = 2.0;
pub const DEFAULT_WINDOW_WEEKS: usize = 8;
pub const MAX_WINDOW_WEEKS: usize = 104;

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WeeklyRecoveryRate {
    pub week_start: String,
    pub runs: i64,
    pub recovery_actions: i64,
    pub rate_percent: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RecoveryRateAlert {
    pub threshold_percent: f64,
    pub breached: bool,
    pub breached_weeks: Vec<WeeklyRecoveryRate>,
    pub latest_week: Option<WeeklyRecoveryRate>,
    pub latest_week_breached: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HandoffClass {
    SelfRecovery,
    HandedBack,
    OwnerCompleted,
    BoardOwned,
    SystemOwned,
    Active,
    Other,
}

pub fn routes() -> axum::Router<AppState> {
    axum::Router::new().route(
        "/api/companies/{cid}/recovery-observability",
        get(recovery_observability),
    )
}

type HandlerResult = Result<Response, ApiError>;

// -- pure helpers --------------------------------------------------------------

fn round2(value: f64) -> f64 {
    (value * 100.0).round() / 100.0
}

fn date_string(date: Date) -> String {
    format!(
        "{}-{:02}-{:02}",
        date.year(),
        u8::from(date.month()),
        date.day()
    )
}

fn utc_week_monday(dt: OffsetDateTime) -> Date {
    let date = dt.to_offset(UtcOffset::UTC).date();
    date - Duration::days(i64::from(date.weekday().number_days_from_monday()))
}

fn evaluate_recovery_rate_alert(
    weekly: &[WeeklyRecoveryRate],
    threshold_percent: f64,
) -> RecoveryRateAlert {
    let breached_weeks: Vec<WeeklyRecoveryRate> = weekly
        .iter()
        .filter(|week| week.rate_percent > threshold_percent)
        .cloned()
        .collect();
    let latest_week = weekly.last().cloned();
    let latest_week_breached = latest_week
        .as_ref()
        .is_some_and(|week| week.rate_percent > threshold_percent);
    RecoveryRateAlert {
        threshold_percent,
        breached: !breached_weeks.is_empty(),
        breached_weeks,
        latest_week,
        latest_week_breached,
    }
}

#[allow(clippy::too_many_arguments)]
fn classify_recovery_handoff(
    owner_type: &str,
    status: &str,
    owner_agent_id: Option<&str>,
    return_owner_agent_id: Option<&str>,
    final_assignee_agent_id: Option<&str>,
    final_issue_status: Option<&str>,
) -> HandoffClass {
    if owner_type == "system" {
        return HandoffClass::SystemOwned;
    }
    if status == "active" || status == "escalated" {
        return HandoffClass::Active;
    }
    if owner_agent_id.is_none() {
        return HandoffClass::BoardOwned;
    }
    if owner_agent_id == return_owner_agent_id {
        return HandoffClass::SelfRecovery;
    }
    if final_assignee_agent_id.is_some() && final_assignee_agent_id != owner_agent_id {
        return HandoffClass::HandedBack;
    }
    if final_assignee_agent_id == owner_agent_id && final_issue_status == Some("done") {
        return HandoffClass::OwnerCompleted;
    }
    HandoffClass::Other
}

fn latest_run_error_code(evidence: &Value) -> String {
    match evidence.get("latestRunErrorCode") {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Bool(_)) | Some(Value::Number(_)) => evidence["latestRunErrorCode"].to_string(),
        _ => "(none)".to_owned(),
    }
}

fn parse_weeks(query: &HashMap<String, String>) -> usize {
    let parsed = query.get("weeks").map(|raw| raw.trim()).and_then(|raw| {
        if raw.is_empty() {
            None
        } else {
            raw.parse::<f64>().ok()
        }
    });
    let raw_weeks = match parsed {
        Some(value) if value.is_finite() && value > 0.0 => value.min(MAX_WINDOW_WEEKS as f64),
        _ => DEFAULT_WINDOW_WEEKS as f64,
    };
    raw_weeks.floor().clamp(1.0, MAX_WINDOW_WEEKS as f64) as usize
}

fn parse_threshold(query: &HashMap<String, String>) -> f64 {
    let parsed = query
        .get("threshold")
        .map(|raw| raw.trim())
        .and_then(|raw| {
            if raw.is_empty() {
                None
            } else {
                raw.parse::<f64>().ok()
            }
        });
    match parsed {
        Some(value) if value.is_finite() && value > 0.0 => value,
        _ => DEFAULT_RECOVERY_RATE_THRESHOLD_PERCENT,
    }
}

// -- report building -----------------------------------------------------------

#[derive(Default)]
struct ByCauseCounts {
    count: i64,
    active_count: i64,
    resolved_count: i64,
    cancelled_count: i64,
}

#[derive(Default)]
struct HandoffCounts {
    resolved_takeovers: i64,
    handed_back: i64,
    owner_completed: i64,
    other_takeover: i64,
    self_recovery: i64,
    board_owned: i64,
    system_owned: i64,
    active_takeovers: i64,
}

#[derive(Default)]
struct RoutingCounts {
    total: i64,
    active: i64,
    retried_by_original_succeeded: i64,
    handed_back: i64,
    owner_completed: i64,
    escalated: i64,
    false_positive: i64,
    cancelled: i64,
}

fn build_recovery_observability_report(
    company_id: Uuid,
    now_dt: OffsetDateTime,
    weeks: usize,
    threshold_percent: f64,
    run_times: &[OffsetDateTime],
    facts: &[RecoveryActionFactRow],
    historical: HistoricalRecoveryCounts,
) -> Value {
    let this_monday = utc_week_monday(now_dt);
    let since_monday = this_monday - Duration::days(7 * ((weeks - 1) as i64));

    let mut weekly: Vec<WeeklyRecoveryRate> = Vec::with_capacity(weeks);
    for index in 0..weeks {
        let bucket = since_monday + Duration::days(7 * (index as i64));
        let runs = run_times
            .iter()
            .filter(|created| utc_week_monday(**created) == bucket)
            .count() as i64;
        let recovery_actions = facts
            .iter()
            .filter(|fact| utc_week_monday(fact.created_at) == bucket)
            .count() as i64;
        let rate_percent = if runs > 0 {
            round2((recovery_actions as f64 / runs as f64) * 100.0)
        } else {
            0.0
        };
        weekly.push(WeeklyRecoveryRate {
            week_start: date_string(bucket),
            runs,
            recovery_actions,
            rate_percent,
        });
    }
    let alert = evaluate_recovery_rate_alert(&weekly, threshold_percent);

    let mut by_cause: HashMap<(String, String), ByCauseCounts> = HashMap::new();
    for fact in facts {
        let key = (fact.cause.clone(), latest_run_error_code(&fact.evidence));
        let counts = by_cause.entry(key).or_default();
        counts.count += 1;
        match fact.status.as_str() {
            "active" | "escalated" => counts.active_count += 1,
            "resolved" => counts.resolved_count += 1,
            "cancelled" => counts.cancelled_count += 1,
            _ => {}
        }
    }
    let mut by_cause_rows: Vec<((String, String), ByCauseCounts)> = by_cause.into_iter().collect();
    by_cause_rows.sort_by(|a, b| {
        b.1.count
            .cmp(&a.1.count)
            .then_with(|| a.0.0.cmp(&b.0.0))
            .then_with(|| a.0.1.cmp(&b.0.1))
    });

    let mut handoff = HandoffCounts::default();
    let mut routing_by_cause: HashMap<String, RoutingCounts> = HashMap::new();
    for fact in facts {
        if fact.final_issue_status.is_none() {
            continue;
        }
        let routing = routing_by_cause.entry(fact.cause.clone()).or_default();
        routing.total += 1;
        let klass = classify_recovery_handoff(
            &fact.owner_type,
            &fact.status,
            fact.owner_agent_id.as_deref(),
            fact.return_owner_agent_id.as_deref(),
            fact.final_assignee_agent_id.as_deref(),
            fact.final_issue_status.as_deref(),
        );
        if klass == HandoffClass::Active {
            routing.active += 1;
            if fact.status == "escalated" {
                routing.escalated += 1;
            }
            if fact.owner_agent_id.is_none() {
                handoff.board_owned += 1;
            } else if fact.owner_agent_id != fact.return_owner_agent_id {
                handoff.active_takeovers += 1;
            }
            continue;
        }
        if fact.status == "escalated" {
            routing.escalated += 1;
        }
        if fact.outcome.as_deref() == Some("false_positive") {
            routing.false_positive += 1;
        }
        if fact.status == "cancelled" && fact.outcome.as_deref() != Some("false_positive") {
            routing.cancelled += 1;
        }
        match klass {
            HandoffClass::SystemOwned => {
                handoff.system_owned += 1;
                if matches!(fact.status.as_str(), "active" | "escalated") {
                    routing.active += 1;
                }
            }
            HandoffClass::SelfRecovery => {
                handoff.self_recovery += 1;
                if fact.status == "resolved" {
                    routing.retried_by_original_succeeded += 1;
                }
            }
            HandoffClass::HandedBack => {
                handoff.handed_back += 1;
                handoff.resolved_takeovers += 1;
                routing.handed_back += 1;
            }
            HandoffClass::OwnerCompleted => {
                handoff.owner_completed += 1;
                handoff.resolved_takeovers += 1;
                routing.owner_completed += 1;
            }
            HandoffClass::BoardOwned => {
                handoff.board_owned += 1;
            }
            HandoffClass::Other => {
                if fact.owner_agent_id.is_some()
                    && fact.owner_agent_id != fact.return_owner_agent_id
                {
                    handoff.other_takeover += 1;
                }
            }
            HandoffClass::Active => {}
        }
    }
    let mut routing_rows: Vec<(String, RoutingCounts)> = routing_by_cause.into_iter().collect();
    routing_rows.sort_by(|a, b| b.1.total.cmp(&a.1.total).then_with(|| a.0.cmp(&b.0)));

    let decided = handoff.handed_back + handoff.owner_completed;
    let (handed_back_ratio, owner_completed_ratio) = if decided > 0 {
        (
            Some(round2(handoff.handed_back as f64 / decided as f64 * 100.0)),
            Some(round2(
                handoff.owner_completed as f64 / decided as f64 * 100.0,
            )),
        )
    } else {
        (None, None)
    };

    json!({
        "companyId": company_id.to_string(),
        "generatedAt": now_dt
            .format(&time::format_description::well_known::Rfc3339)
            .unwrap_or_default(),
        "window": {
            "weeks": weeks,
            "since": date_string(since_monday),
        },
        "thresholdPercent": threshold_percent,
        "weekly": weekly,
        "alert": alert,
        "byCause": by_cause_rows
            .iter()
            .map(|((cause, code), counts)| json!({
                "cause": cause,
                "latestRunErrorCode": code,
                "count": counts.count,
                "activeCount": counts.active_count,
                "resolvedCount": counts.resolved_count,
                "cancelledCount": counts.cancelled_count,
            }))
            .collect::<Vec<Value>>(),
        "handoff": {
            "resolvedTakeovers": handoff.resolved_takeovers,
            "handedBack": handoff.handed_back,
            "ownerCompleted": handoff.owner_completed,
            "otherTakeover": handoff.other_takeover,
            "selfRecovery": handoff.self_recovery,
            "boardOwned": handoff.board_owned,
            "systemOwned": handoff.system_owned,
            "activeTakeovers": handoff.active_takeovers,
            "handedBackRatio": handed_back_ratio,
            "ownerCompletedRatio": owner_completed_ratio,
        },
        "perCauseRouting": routing_rows
            .iter()
            .map(|(cause, counts)| json!({
                "cause": cause,
                "total": counts.total,
                "active": counts.active,
                "retriedByOriginalSucceeded": counts.retried_by_original_succeeded,
                "handedBack": counts.handed_back,
                "ownerCompleted": counts.owner_completed,
                "escalated": counts.escalated,
                "falsePositive": counts.false_positive,
                "cancelled": counts.cancelled,
            }))
            .collect::<Vec<Value>>(),
        "historicalRecovery": {
            "classified": historical.classified,
            "repaired": historical.repaired,
            "waitingInputDelivered": historical.waiting_input_delivered,
            "awaitingRetry": historical.awaiting_retry,
            "unresolvedSources": historical.unresolved_sources,
        },
    })
}

async fn recovery_observability(
    State(state): State<AppState>,
    actor: Actor,
    Path(raw_cid): Path<String>,
    Query(query): Query<HashMap<String, String>>,
) -> HandlerResult {
    let cid = Uuid::parse_str(raw_cid.trim()).map_err(|_| ApiError::resource_not_found())?;
    actor.require_company(cid)?;
    state.store.get_company(cid).await.map_err(ApiError::from)?;

    let weeks = parse_weeks(&query);
    let threshold_percent = parse_threshold(&query);
    let now_dt = paperclip_domain::now();
    let this_monday = utc_week_monday(now_dt);
    let since_monday = this_monday - Duration::days(7 * ((weeks - 1) as i64));
    let since = since_monday.midnight().assume_utc();

    let run_times = state
        .store
        .list_heartbeat_run_times_since(cid, since)
        .await
        .map_err(ApiError::from)?;
    let facts = state
        .store
        .list_recovery_action_facts_since(cid, since)
        .await
        .map_err(ApiError::from)?;
    let historical = state
        .store
        .historical_recovery_counts(cid)
        .await
        .map_err(ApiError::from)?;
    let report = build_recovery_observability_report(
        cid,
        now_dt,
        weeks,
        threshold_percent,
        &run_times,
        &facts,
        historical,
    );
    Ok((StatusCode::OK, Json(report)).into_response())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::BoardSource;
    use crate::routes_core;
    use std::net::{IpAddr, SocketAddr};

    use axum::Router;
    use axum::body::Body;
    use axum::extract::ConnectInfo;
    use axum::http::{Method, Request};
    use tower::ServiceExt;

    fn peer(octet: u8) -> SocketAddr {
        SocketAddr::new(IpAddr::from([127, 0, 0, octet]), 49152)
    }

    fn local_config() -> crate::config::Config {
        let home = std::env::temp_dir().join(format!(
            "paperclip-recovery-observability-route-test-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        crate::config::Config::from_getter(|key| match key {
            "PAPERCLIP_HOME" => Some(home.to_string_lossy().into_owned()),
            _ => None,
        })
        .expect("local config")
    }

    async fn local_router() -> (Router, AppState) {
        let store = paperclip_db::Store::connect_memory()
            .await
            .expect("memory store");
        let state = AppState::new(store, local_config());
        let router = Router::new()
            .merge(routes_core::routes())
            .merge(routes())
            .with_state(state.clone());
        (router, state)
    }

    fn board_request(method: Method, uri: &str, body: Option<Value>) -> Request<Body> {
        let mut req = Request::builder()
            .method(method)
            .uri(uri)
            .header("host", "localhost")
            .header("content-type", "application/json")
            .body(match body {
                Some(value) => Body::from(value.to_string()),
                None => Body::empty(),
            })
            .expect("request");
        req.extensions_mut().insert(ConnectInfo(peer(1)));
        req
    }

    fn agent_request(method: Method, uri: &str, key: &str, body: Option<Value>) -> Request<Body> {
        Request::builder()
            .method(method)
            .uri(uri)
            .header("host", "localhost")
            .header("content-type", "application/json")
            .header(axum::http::header::AUTHORIZATION, format!("Bearer {key}"))
            .body(match body {
                Some(value) => Body::from(value.to_string()),
                None => Body::empty(),
            })
            .expect("request")
    }

    fn anonymous_request(method: Method, uri: &str) -> Request<Body> {
        Request::builder()
            .method(method)
            .uri(uri)
            .header("host", "localhost")
            .body(Body::empty())
            .expect("request")
    }

    async fn send(router: Router, req: Request<Body>) -> (StatusCode, Value) {
        let response = router.oneshot(req).await.expect("oneshot");
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body");
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    async fn create_company(router: &Router, prefix: &str) -> Uuid {
        let (status, company) = send(
            router.clone(),
            board_request(
                Method::POST,
                "/api/companies",
                Some(json!({ "name": format!("{prefix}Co"), "issuePrefix": prefix })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{company}");
        Uuid::parse_str(company["id"].as_str().expect("company id")).expect("uuid")
    }

    async fn agent_key(router: &Router, cid: Uuid) -> String {
        let (status, agent) = send(
            router.clone(),
            board_request(
                Method::POST,
                &format!("/api/companies/{cid}/agents"),
                Some(json!({ "name": "Worker" })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{agent}");
        let agent_id = agent["id"].as_str().expect("agent id");
        let (status, key_body) = send(
            router.clone(),
            board_request(
                Method::POST,
                &format!("/api/agents/{agent_id}/keys"),
                Some(json!({ "name": "k1", "responsibleUserId": "user-1" })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{key_body}");
        key_body["key"].as_str().expect("plaintext key").to_owned()
    }

    fn session_board(user_id: Uuid, memberships: Vec<Uuid>) -> Actor {
        Actor::Board {
            user_id,
            source: BoardSource::Session,
            company_scope: None,
            instance_admin: false,
            memberships,
            read_only_companies: Vec::new(),
            read_only: false,
            restricted_key: false,
        }
    }

    fn uri(cid: Uuid) -> String {
        format!("/api/companies/{cid}/recovery-observability")
    }

    fn stamp(dt: OffsetDateTime) -> String {
        let utc = dt.to_offset(UtcOffset::UTC);
        format!(
            "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}.000Z",
            utc.year(),
            u8::from(utc.month()),
            utc.day(),
            utc.hour(),
            utc.minute(),
            utc.second()
        )
    }

    fn week_stamp(weeks_ago: i64) -> String {
        let monday = utc_week_monday(paperclip_domain::now());
        let day = monday - Duration::days(7 * weeks_ago) + Duration::days(1);
        stamp(day.midnight().assume_utc() + Duration::hours(10))
    }

    fn week_start_string(weeks_ago: i64) -> String {
        date_string(utc_week_monday(paperclip_domain::now()) - Duration::days(7 * weeks_ago))
    }

    async fn make_agent(state: &AppState, cid: Uuid) -> Uuid {
        state
            .store
            .create_agent(
                cid,
                "Worker",
                paperclip_domain::AgentRole::Engineer,
                &paperclip_domain::AdapterType::new("process").expect("adapter type"),
                &json!({}),
                Some("user-1"),
                false,
            )
            .await
            .expect("create agent")
            .id
    }

    async fn seed_issue(state: &AppState, cid: Uuid, title: &str) -> Uuid {
        state
            .store
            .create_issue(
                cid,
                paperclip_db::NewIssue {
                    project_id: None,
                    goal_id: None,
                    parent_id: None,
                    title: title.to_owned(),
                    description: None,
                    priority: paperclip_domain::IssuePriority::Medium,
                    assignee_agent_id: None,
                    assignee_user_id: None,
                    blocked_by_issue_ids: vec![],
                },
            )
            .await
            .expect("create issue")
            .id
    }

    async fn set_issue_final(
        state: &AppState,
        issue_id: Uuid,
        assignee: Option<Uuid>,
        status: &str,
        execution_run_id: Option<&str>,
    ) {
        sqlx::query(
            "UPDATE issues SET assignee_agent_id = ?, status = ?, execution_run_id = ? \
             WHERE id = ?",
        )
        .bind(assignee.map(|id| id.to_string()))
        .bind(status)
        .bind(execution_run_id)
        .bind(issue_id.to_string())
        .execute(state.store.pool())
        .await
        .expect("set issue final state");
    }

    async fn seed_run(state: &AppState, cid: Uuid, agent_id: Uuid, created_at: &str) {
        sqlx::query(
            "INSERT INTO heartbeat_runs (id, company_id, agent_id, scope_kind, issue_id, \
             status, context_snapshot, created_at, updated_at) \
             VALUES (?, ?, ?, 'company', NULL, 'succeeded', '{}', ?, ?)",
        )
        .bind(Uuid::now_v7().to_string())
        .bind(cid.to_string())
        .bind(agent_id.to_string())
        .bind(created_at)
        .bind(created_at)
        .execute(state.store.pool())
        .await
        .expect("seed run");
    }

    #[allow(clippy::too_many_arguments)]
    async fn seed_recovery_fact(
        state: &AppState,
        cid: Uuid,
        issue_id: Uuid,
        cause: &str,
        status: &str,
        outcome: Option<&str>,
        owner_type: &str,
        owner_agent_id: Option<Uuid>,
        return_owner_agent_id: Option<Uuid>,
        evidence: Value,
        created_at: &str,
    ) -> Uuid {
        let id = Uuid::now_v7();
        let resolved_at = if matches!(status, "resolved" | "cancelled") {
            Some(created_at)
        } else {
            None
        };
        sqlx::query(
            "INSERT INTO issue_recovery_actions (id, company_id, source_issue_id, kind, \
             status, owner_type, owner_agent_id, return_owner_agent_id, cause, fingerprint, \
             evidence, next_action, attempt_count, outcome, resolved_at, created_at, \
             updated_at) \
             VALUES (?, ?, ?, 'stranded_assigned_issue', ?, ?, ?, ?, ?, ?, ?, 'Seeded', 1, \
             ?, ?, ?, ?)",
        )
        .bind(id.to_string())
        .bind(cid.to_string())
        .bind(issue_id.to_string())
        .bind(status)
        .bind(owner_type)
        .bind(owner_agent_id.map(|v| v.to_string()))
        .bind(return_owner_agent_id.map(|v| v.to_string()))
        .bind(cause)
        .bind(format!("fp-{id}"))
        .bind(evidence.to_string())
        .bind(outcome)
        .bind(resolved_at)
        .bind(created_at)
        .bind(created_at)
        .execute(state.store.pool())
        .await
        .expect("seed recovery fact");
        id
    }

    async fn seed_wakeup(
        state: &AppState,
        cid: Uuid,
        agent_id: Uuid,
        status: &str,
        actor_type: Option<&str>,
        run_id: Option<&str>,
        payload: Option<Value>,
    ) {
        let now = stamp(paperclip_domain::now());
        sqlx::query(
            "INSERT INTO agent_wakeup_requests (id, company_id, agent_id, source, payload, \
             status, requested_by_actor_type, run_id, requested_at, created_at, updated_at) \
             VALUES (?, ?, ?, 'test', ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(Uuid::now_v7().to_string())
        .bind(cid.to_string())
        .bind(agent_id.to_string())
        .bind(payload.map(|v| v.to_string()))
        .bind(status)
        .bind(actor_type)
        .bind(run_id)
        .bind(&now)
        .bind(&now)
        .bind(&now)
        .execute(state.store.pool())
        .await
        .expect("seed wakeup");
    }

    async fn body_of(response: Response) -> (StatusCode, Value) {
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body");
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    async fn call_direct(
        state: &AppState,
        actor: Actor,
        cid_raw: &str,
        query: HashMap<String, String>,
    ) -> (StatusCode, Value) {
        match recovery_observability(
            State(state.clone()),
            actor,
            Path(cid_raw.to_owned()),
            Query(query),
        )
        .await
        {
            Ok(response) => body_of(response).await,
            Err(err) => body_of(err.into_response()).await,
        }
    }

    #[test]
    fn evaluate_recovery_rate_alert_checks_threshold() {
        let week = |week_start: &str, rate_percent: f64| WeeklyRecoveryRate {
            week_start: week_start.to_owned(),
            runs: 100,
            recovery_actions: 0,
            rate_percent,
        };
        let weekly = vec![
            week("2026-06-29", 1.0),
            week("2026-07-06", 2.5),
            week("2026-07-13", 1.0),
        ];
        let alert = evaluate_recovery_rate_alert(&weekly, 2.0);
        assert!(alert.breached);
        assert_eq!(alert.breached_weeks.len(), 1);
        assert_eq!(alert.breached_weeks[0].week_start, "2026-07-06");
        assert!(!alert.latest_week_breached);
        assert_eq!(
            alert.latest_week.as_ref().expect("latest week").week_start,
            "2026-07-13"
        );

        let mut flipped = weekly;
        flipped[2].rate_percent = 3.0;
        let alert = evaluate_recovery_rate_alert(&flipped, 2.0);
        assert!(alert.breached);
        assert_eq!(alert.breached_weeks.len(), 2);
        assert!(alert.latest_week_breached);
    }

    #[test]
    fn classify_recovery_handoff_covers_all_classes() {
        let original = "agent-original";
        let specialist = "agent-specialist";
        assert_eq!(
            classify_recovery_handoff("system", "active", None, None, Some(original), Some("todo")),
            HandoffClass::SystemOwned
        );
        assert_eq!(
            classify_recovery_handoff(
                "agent",
                "escalated",
                Some(original),
                Some(specialist),
                Some(specialist),
                Some("in_progress")
            ),
            HandoffClass::Active
        );
        assert_eq!(
            classify_recovery_handoff(
                "board",
                "resolved",
                None,
                None,
                Some(original),
                Some("done")
            ),
            HandoffClass::BoardOwned
        );
        assert_eq!(
            classify_recovery_handoff(
                "agent",
                "resolved",
                Some(original),
                Some(original),
                Some(original),
                Some("done")
            ),
            HandoffClass::SelfRecovery
        );
        assert_eq!(
            classify_recovery_handoff(
                "agent",
                "resolved",
                Some(original),
                Some(specialist),
                Some(specialist),
                Some("in_progress")
            ),
            HandoffClass::HandedBack
        );
        assert_eq!(
            classify_recovery_handoff(
                "agent",
                "resolved",
                Some(original),
                Some(specialist),
                Some(original),
                Some("done")
            ),
            HandoffClass::OwnerCompleted
        );
        assert_eq!(
            classify_recovery_handoff(
                "agent",
                "resolved",
                Some(original),
                Some(specialist),
                Some(original),
                Some("in_review")
            ),
            HandoffClass::Other
        );
    }

    #[tokio::test]
    async fn empty_company_returns_zeroed_window() {
        let (router, _state) = local_router().await;
        let cid = create_company(&router, "EA").await;
        let (status, body) =
            send(router.clone(), board_request(Method::GET, &uri(cid), None)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["companyId"], cid.to_string());
        assert_eq!(body["window"]["weeks"], 8);
        assert_eq!(body["thresholdPercent"], 2.0);
        let weekly = body["weekly"].as_array().expect("weekly array");
        assert_eq!(weekly.len(), 8);
        for week in weekly {
            assert_eq!(week["runs"], 0);
            assert_eq!(week["recoveryActions"], 0);
            assert_eq!(week["ratePercent"], 0.0);
        }
        assert_eq!(body["alert"]["breached"], false);
        assert_eq!(body["alert"]["latestWeekBreached"], false);
        assert!(body["byCause"].as_array().expect("byCause").is_empty());
        assert!(
            body["perCauseRouting"]
                .as_array()
                .expect("perCauseRouting")
                .is_empty()
        );
        assert_eq!(body["handoff"]["handedBackRatio"], Value::Null);
        assert_eq!(body["handoff"]["ownerCompletedRatio"], Value::Null);
        assert_eq!(body["historicalRecovery"]["classified"], 0);
        assert_eq!(body["historicalRecovery"]["repaired"], 0);
    }

    #[tokio::test]
    async fn threshold_alert_and_weekly_rates_are_computed() {
        let (router, state) = local_router().await;
        let cid = create_company(&router, "EB").await;
        let agent = make_agent(&state, cid).await;

        for _ in 0..100 {
            seed_run(&state, cid, agent, &week_stamp(0)).await;
        }
        for _ in 0..100 {
            seed_run(&state, cid, agent, &week_stamp(1)).await;
        }
        let latest_issue = seed_issue(&state, cid, "Latest").await;
        seed_recovery_fact(
            &state,
            cid,
            latest_issue,
            "cause_latest",
            "resolved",
            Some("restored"),
            "agent",
            Some(agent),
            Some(agent),
            json!({}),
            &week_stamp(0),
        )
        .await;
        for index in 0..3 {
            let issue = seed_issue(&state, cid, &format!("Prev {index}")).await;
            seed_recovery_fact(
                &state,
                cid,
                issue,
                "cause_prev",
                "resolved",
                Some("restored"),
                "agent",
                Some(agent),
                Some(agent),
                json!({}),
                &week_stamp(1),
            )
            .await;
        }

        let (status, body) = send(
            router,
            board_request(
                Method::GET,
                &format!("{}?weeks=8&threshold=2", uri(cid)),
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["alert"]["breached"], true);
        let breached = body["alert"]["breachedWeeks"]
            .as_array()
            .expect("breachedWeeks");
        assert_eq!(breached.len(), 1, "{body}");
        assert_eq!(breached[0]["weekStart"], week_start_string(1));
        assert_eq!(body["alert"]["latestWeekBreached"], false);
        assert_eq!(body["alert"]["latestWeek"]["ratePercent"], 1.0);
        let weekly = body["weekly"].as_array().expect("weekly");
        assert_eq!(weekly[weekly.len() - 2]["ratePercent"], 3.0);
        assert_eq!(weekly[weekly.len() - 1]["ratePercent"], 1.0);
    }

    #[tokio::test]
    async fn handoff_ratios_by_cause_and_routing_are_aggregated() {
        let (router, state) = local_router().await;
        let cid = create_company(&router, "EC").await;
        let original = make_agent(&state, cid).await;
        let specialist = make_agent(&state, cid).await;
        let now = week_stamp(0);

        // Two owner-completed takeovers (cause_x).
        for index in 0..2 {
            let issue = seed_issue(&state, cid, &format!("Done {index}")).await;
            set_issue_final(&state, issue, Some(original), "done", None).await;
            seed_recovery_fact(
                &state,
                cid,
                issue,
                "cause_x",
                "resolved",
                Some("owner_completed"),
                "agent",
                Some(original),
                Some(specialist),
                json!({}),
                &now,
            )
            .await;
        }
        // Two handed-back takeovers (cause_y), one with an error code.
        for (index, evidence) in [
            json!({ "latestRunErrorCode": "provider_timeout" }),
            json!({}),
        ]
        .into_iter()
        .enumerate()
        {
            let issue = seed_issue(&state, cid, &format!("Handed {index}")).await;
            set_issue_final(&state, issue, Some(specialist), "in_progress", None).await;
            seed_recovery_fact(
                &state,
                cid,
                issue,
                "cause_y",
                "resolved",
                Some("handed_back"),
                "agent",
                Some(original),
                Some(specialist),
                evidence,
                &now,
            )
            .await;
        }
        // One self-recovery by the original owner (cause_y).
        let self_issue = seed_issue(&state, cid, "Self").await;
        set_issue_final(&state, self_issue, Some(original), "in_progress", None).await;
        seed_recovery_fact(
            &state,
            cid,
            self_issue,
            "cause_y",
            "resolved",
            Some("restored"),
            "agent",
            Some(original),
            Some(original),
            json!({}),
            &now,
        )
        .await;
        // One escalated active takeover (cause_z).
        let esc_issue = seed_issue(&state, cid, "Escalated").await;
        set_issue_final(&state, esc_issue, Some(specialist), "in_progress", None).await;
        seed_recovery_fact(
            &state,
            cid,
            esc_issue,
            "cause_z",
            "escalated",
            Some("escalated"),
            "agent",
            Some(original),
            Some(specialist),
            json!({}),
            &now,
        )
        .await;
        // One false-positive cancellation classified Other (cause_z).
        let fp_issue = seed_issue(&state, cid, "False positive").await;
        set_issue_final(&state, fp_issue, Some(original), "in_progress", None).await;
        seed_recovery_fact(
            &state,
            cid,
            fp_issue,
            "cause_z",
            "cancelled",
            Some("false_positive"),
            "agent",
            Some(original),
            Some(specialist),
            json!({}),
            &now,
        )
        .await;
        // One system-owned active row (cause_z).
        let sys_issue = seed_issue(&state, cid, "System").await;
        set_issue_final(&state, sys_issue, Some(original), "in_progress", None).await;
        seed_recovery_fact(
            &state,
            cid,
            sys_issue,
            "cause_z",
            "active",
            None,
            "system",
            None,
            None,
            json!({}),
            &now,
        )
        .await;

        let (status, body) = send(router, board_request(Method::GET, &uri(cid), None)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let handoff = &body["handoff"];
        assert_eq!(handoff["ownerCompleted"], 2, "{body}");
        assert_eq!(handoff["handedBack"], 2);
        assert_eq!(handoff["resolvedTakeovers"], 4);
        assert_eq!(handoff["selfRecovery"], 1);
        assert_eq!(handoff["activeTakeovers"], 1);
        assert_eq!(handoff["otherTakeover"], 1);
        assert_eq!(handoff["systemOwned"], 1);
        assert_eq!(handoff["boardOwned"], 0);
        assert_eq!(handoff["handedBackRatio"], 50.0);
        assert_eq!(handoff["ownerCompletedRatio"], 50.0);

        let by_cause = body["byCause"].as_array().expect("byCause");
        assert_eq!(by_cause.len(), 4, "{body}");
        assert_eq!(by_cause[0]["cause"], "cause_z");
        assert_eq!(by_cause[0]["count"], 3);
        assert_eq!(by_cause[0]["latestRunErrorCode"], "(none)");
        let timeout_group = by_cause
            .iter()
            .find(|row| row["latestRunErrorCode"] == "provider_timeout")
            .expect("timeout group");
        assert_eq!(timeout_group["cause"], "cause_y");
        assert_eq!(timeout_group["count"], 1);

        let routing = body["perCauseRouting"].as_array().expect("perCauseRouting");
        assert_eq!(routing.len(), 3, "{body}");
        assert_eq!(routing[0]["cause"], "cause_y");
        assert_eq!(routing[0]["total"], 3);
        assert_eq!(routing[0]["handedBack"], 2);
        assert_eq!(routing[0]["retriedByOriginalSucceeded"], 1);
        assert_eq!(routing[1]["cause"], "cause_z");
        assert_eq!(routing[1]["active"], 2);
        assert_eq!(routing[1]["escalated"], 1);
        assert_eq!(routing[1]["falsePositive"], 1);
        assert_eq!(routing[2]["cause"], "cause_x");
        assert_eq!(routing[2]["ownerCompleted"], 2);
    }

    #[tokio::test]
    async fn active_board_action_does_not_count_as_active_takeover() {
        let (router, state) = local_router().await;
        let cid = create_company(&router, "ED").await;
        let issue = seed_issue(&state, cid, "Board owned").await;
        set_issue_final(&state, issue, None, "in_progress", None).await;
        seed_recovery_fact(
            &state,
            cid,
            issue,
            "cause_board",
            "active",
            None,
            "board",
            None,
            None,
            json!({}),
            &week_stamp(0),
        )
        .await;

        let (status, body) = send(router, board_request(Method::GET, &uri(cid), None)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["handoff"]["boardOwned"], 1);
        assert_eq!(body["handoff"]["activeTakeovers"], 0);
        let routing = body["perCauseRouting"].as_array().expect("perCauseRouting");
        assert_eq!(routing.len(), 1, "{body}");
        assert_eq!(routing[0]["active"], 1);
        assert_eq!(routing[0]["total"], 1);
    }

    #[tokio::test]
    async fn historical_recovery_counts_track_policy_v1_states() {
        let (router, state) = local_router().await;
        let cid = create_company(&router, "EE").await;
        let agent = make_agent(&state, cid).await;
        let now = week_stamp(0);

        let j1 = seed_issue(&state, cid, "Awaiting").await;
        set_issue_final(&state, j1, Some(agent), "todo", None).await;
        let j2 = seed_issue(&state, cid, "Delivered").await;
        set_issue_final(&state, j2, Some(agent), "done", None).await;
        let j3 = seed_issue(&state, cid, "Running").await;
        set_issue_final(&state, j3, Some(agent), "in_progress", Some("run-live")).await;
        let j4 = seed_issue(&state, cid, "Deferred").await;
        set_issue_final(&state, j4, Some(agent), "todo", None).await;

        let sys = |state_val: &str, version: Value| json!({ "systemRecovery": { "policyVersion": version, "state": state_val } });
        // R1: complete, no continuation -> repairing + awaiting retry.
        seed_recovery_fact(
            &state,
            cid,
            j1,
            "workspace_validation",
            "resolved",
            Some("restored"),
            "system",
            None,
            None,
            sys("complete", json!(1)),
            &now,
        )
        .await;
        // R2: complete with a delivered user continuation run.
        let mut delivered = sys("complete", json!(1));
        delivered["explicitUserContinuation"] = json!({ "runId": "run-delivered" });
        seed_recovery_fact(
            &state,
            cid,
            j2,
            "workspace_validation",
            "resolved",
            Some("restored"),
            "system",
            None,
            None,
            delivered,
            &now,
        )
        .await;
        seed_wakeup(
            &state,
            cid,
            agent,
            "coalesced",
            Some("user"),
            Some("run-delivered"),
            None,
        )
        .await;
        // R3: complete (string policy version), source already running.
        seed_recovery_fact(
            &state,
            cid,
            j3,
            "workspace_validation",
            "resolved",
            Some("restored"),
            "system",
            None,
            None,
            sys("complete", json!("1")),
            &now,
        )
        .await;
        // R4: complete, but a deferred wakeup holds the source.
        seed_recovery_fact(
            &state,
            cid,
            j4,
            "workspace_validation",
            "resolved",
            Some("restored"),
            "system",
            None,
            None,
            sys("complete", json!(1)),
            &now,
        )
        .await;
        seed_wakeup(
            &state,
            cid,
            agent,
            "deferred_issue_execution",
            Some("user"),
            None,
            Some(json!({ "issueId": j4.to_string() })),
        )
        .await;
        // R5: policy v1 mid-recovery state -> unresolved source.
        seed_recovery_fact(
            &state,
            cid,
            j1,
            "workspace_validation",
            "active",
            None,
            "system",
            None,
            None,
            sys("preserving", json!(1)),
            &now,
        )
        .await;
        // R6: policy v2 -> ignored. R7: no systemRecovery -> ignored.
        seed_recovery_fact(
            &state,
            cid,
            j2,
            "workspace_validation",
            "resolved",
            Some("restored"),
            "system",
            None,
            None,
            sys("complete", json!(2)),
            &now,
        )
        .await;
        seed_recovery_fact(
            &state,
            cid,
            j3,
            "workspace_validation",
            "resolved",
            Some("restored"),
            "agent",
            Some(agent),
            Some(agent),
            json!({}),
            &now,
        )
        .await;

        let (status, body) = send(router, board_request(Method::GET, &uri(cid), None)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let historical = &body["historicalRecovery"];
        assert_eq!(historical["classified"], 5, "{body}");
        assert_eq!(historical["repaired"], 4);
        assert_eq!(historical["waitingInputDelivered"], 1);
        assert_eq!(historical["awaitingRetry"], 1);
        assert_eq!(historical["unresolvedSources"], 1);
    }

    #[tokio::test]
    async fn query_params_cap_weeks_and_fall_back_on_bad_input() {
        let (router, _state) = local_router().await;
        let cid = create_company(&router, "EF").await;

        let (status, body) = send(
            router.clone(),
            board_request(Method::GET, &format!("{}?weeks=100000", uri(cid)), None),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["window"]["weeks"], 104);
        assert_eq!(body["weekly"].as_array().expect("weekly").len(), 104);

        for (suffix, weeks, threshold) in [
            ("?weeks=-5&threshold=bad", 8, 2.0),
            ("?weeks=0&threshold=-1", 8, 2.0),
            ("?weeks=2.9", 2, 2.0),
            ("?weeks=%20&threshold=", 8, 2.0),
        ] {
            let (status, body) = send(
                router.clone(),
                board_request(Method::GET, &format!("{}{suffix}", uri(cid)), None),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{suffix}: {body}");
            assert_eq!(body["window"]["weeks"], weeks, "{suffix}");
            assert_eq!(body["thresholdPercent"], threshold, "{suffix}");
        }
    }

    #[tokio::test]
    async fn other_companies_and_other_persons_are_isolated_and_refused() {
        let (router, state) = local_router().await;
        let company_a = create_company(&router, "GA").await;
        let company_b = create_company(&router, "GB").await;
        let agent_a = make_agent(&state, company_a).await;
        let agent_b = make_agent(&state, company_b).await;
        let issue_a = seed_issue(&state, company_a, "A issue").await;
        set_issue_final(&state, issue_a, Some(agent_a), "todo", None).await;
        seed_recovery_fact(
            &state,
            company_a,
            issue_a,
            "cause_a",
            "resolved",
            Some("restored"),
            "agent",
            Some(agent_a),
            Some(agent_a),
            json!({}),
            &week_stamp(0),
        )
        .await;
        let issue_b = seed_issue(&state, company_b, "B issue").await;
        set_issue_final(&state, issue_b, Some(agent_b), "todo", None).await;
        seed_recovery_fact(
            &state,
            company_b,
            issue_b,
            "cause_b",
            "resolved",
            Some("restored"),
            "agent",
            Some(agent_b),
            Some(agent_b),
            json!({}),
            &week_stamp(0),
        )
        .await;

        let (status, body) = send(
            router.clone(),
            board_request(Method::GET, &uri(company_a), None),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let by_cause = body["byCause"].as_array().expect("byCause");
        assert_eq!(by_cause.len(), 1, "{body}");
        assert_eq!(by_cause[0]["cause"], "cause_a");

        let (status, body) = call_direct(
            &state,
            session_board(Uuid::new_v4(), vec![company_b]),
            &company_a.to_string(),
            HashMap::new(),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");

        let (status, body) = send(
            router.clone(),
            board_request(Method::GET, &uri(Uuid::new_v4()), None),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");

        let (status, body) = send(
            router,
            board_request(
                Method::GET,
                "/api/companies/not-a-uuid/recovery-observability",
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    }

    #[tokio::test]
    async fn rights_matrix_allows_company_readers_and_refuses_others() {
        let (router, state) = local_router().await;
        let cid = create_company(&router, "HA").await;
        let foreign_cid = create_company(&router, "HB").await;

        let (status, body) = send(router.clone(), anonymous_request(Method::GET, &uri(cid))).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
        assert_eq!(body["error"], "authentication required");

        let foreign_key = agent_key(&router, foreign_cid).await;
        let (status, body) = send(
            router.clone(),
            agent_request(Method::GET, &uri(cid), &foreign_key, None),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");

        let own_key = agent_key(&router, cid).await;
        let (status, body) = send(
            router.clone(),
            agent_request(Method::GET, &uri(cid), &own_key, None),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");

        // Viewer/member stand-in: session board with membership and
        // no read-only companies (house GET gate; see module docs).
        let (status, body) = call_direct(
            &state,
            session_board(Uuid::new_v4(), vec![cid]),
            &cid.to_string(),
            HashMap::new(),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");

        let admin = Actor::Board {
            user_id: Uuid::new_v4(),
            source: BoardSource::Session,
            company_scope: None,
            instance_admin: true,
            memberships: Vec::new(),
            read_only_companies: Vec::new(),
            read_only: false,
            restricted_key: false,
        };
        let (status, body) = call_direct(&state, admin, &cid.to_string(), HashMap::new()).await;
        assert_eq!(status, StatusCode::OK, "{body}");

        let (status, body) = send(router, board_request(Method::GET, &uri(cid), None)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }

    #[tokio::test]
    async fn repeated_calls_return_identical_metrics() {
        let (router, state) = local_router().await;
        let cid = create_company(&router, "IA").await;
        let agent = make_agent(&state, cid).await;
        seed_run(&state, cid, agent, &week_stamp(0)).await;
        let issue = seed_issue(&state, cid, "Stable").await;
        set_issue_final(&state, issue, Some(agent), "todo", None).await;
        seed_recovery_fact(
            &state,
            cid,
            issue,
            "cause_stable",
            "resolved",
            Some("restored"),
            "agent",
            Some(agent),
            Some(agent),
            json!({}),
            &week_stamp(0),
        )
        .await;

        let (first_status, first) =
            send(router.clone(), board_request(Method::GET, &uri(cid), None)).await;
        let (second_status, second) =
            send(router, board_request(Method::GET, &uri(cid), None)).await;
        assert_eq!(first_status, StatusCode::OK);
        assert_eq!(second_status, StatusCode::OK);
        for key in [
            "window",
            "weekly",
            "alert",
            "byCause",
            "handoff",
            "perCauseRouting",
            "historicalRecovery",
        ] {
            assert_eq!(first[key], second[key], "key {key}");
        }
    }
}
