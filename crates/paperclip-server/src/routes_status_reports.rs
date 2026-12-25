//! How responsibilities stand, in words (W4-27, W4-09; TS
//! `routes/responsibility-status-reports.ts`). Plan:
//! `docs/plans/parity/w4-27-status-reports.md`.

use std::collections::HashMap;

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::routing::{get, post};
use paperclip_db::status_reports::{Asked, HISTORY, NewReport, Report, Standing, Which};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use time::format_description::well_known::Rfc3339;
use time::{Duration, OffsetDateTime};
use uuid::Uuid;

use crate::AppState;
use crate::auth::Actor;
use crate::error::ApiError;
use crate::routes_access::can_assign_agent;
use crate::routes_issues::sync_issue_title_description;
use crate::routes_privacy::note_change;
use crate::routes_responsibility::{
    LoadedResponsibility, agent_of, assert_enabled, dashboard_owner, load_as_reporter,
    load_responsibility, log_change,
};
use crate::routes_responsibility_work::{sent, wake_assigned};
use crate::services::authorization::issue_creator;

/// An older report is out of date.
pub(crate) const FRESH: Duration = Duration::days(7);
pub(crate) const MOST_MESSAGE: usize = 200;
pub(crate) const MOST_DETAIL: usize = 800;
const MOST_LINES: usize = 4;
const MOST_TITLE: usize = 200;

type Answer = Result<Json<Value>, ApiError>;
type Made = Result<(StatusCode, Json<Value>), ApiError>;

pub fn routes() -> axum::Router<AppState> {
    axum::Router::new()
        .route(
            "/api/companies/{cid}/responsibilities/status-reports",
            get(overview),
        )
        .route(
            "/api/responsibilities/{id}/status-report",
            get(show).post(write),
        )
        .route(
            "/api/responsibilities/{id}/status-report/request",
            post(ask),
        )
}

fn entry(report: &Report) -> Value {
    json!({
        "status": report.status,
        "message": report.message,
        "agentId": report.agent,
        "userId": report.user,
        "writtenAt": report.at,
    })
}

fn current(report: &Report, now: OffsetDateTime) -> Value {
    let mut shown = entry(report);
    let at = OffsetDateTime::parse(&report.at, &Rfc3339);
    shown["detail"] = json!(report.detail);
    shown["outOfDate"] = json!(at.is_ok_and(|at| now - at > FRESH));
    shown
}

fn summary(standing: &Standing, now: OffsetDateTime) -> Value {
    let reporter = standing.reporter.as_ref();
    json!({
        "responsibilityId": standing.id,
        "current": standing.latest.as_ref().map(|report| current(report, now)),
        "reporterAgentId": reporter.map(|(agent, _)| agent),
        "reporterBasis": reporter.map(|(_, basis)| basis.as_str()),
        "updateRequested": standing.is_asked,
    })
}

async fn overview(
    State(state): State<AppState>,
    actor: Actor,
    Path(company): Path<String>,
    Query(query): Query<HashMap<String, String>>,
) -> Answer {
    assert_enabled(&state).await?;
    let company =
        Uuid::parse_str(&company).map_err(|_| ApiError::not_found("company not found"))?;
    actor.require_company(company)?;
    let asked = query.get("ownerUserId").map(String::as_str);
    let owner = dashboard_owner(&state, &actor, company, asked).await?;
    let standings = state.store.standings(company, &owner, Which::Active);
    let standings = standings.await?;
    let now = paperclip_domain::now();
    let reports: Vec<Value> = standings.iter().map(|one| summary(one, now)).collect();
    Ok(Json(json!({
        "ownerUserId": owner,
        "freshDays": FRESH.whole_days(),
        "reports": reports,
    })))
}

fn id_of(loaded: &LoadedResponsibility) -> Result<Uuid, ApiError> {
    let id = loaded.row["id"].as_str().and_then(|id| id.parse().ok());
    id.ok_or_else(|| ApiError::internal("responsibility row without an id"))
}

async fn standing(state: &AppState, loaded: &LoadedResponsibility) -> Result<Standing, ApiError> {
    let which = Which::One(id_of(loaded)?);
    let found = state
        .store
        .standings(loaded.company_id, &loaded.owner, which);
    let found = found.await?.into_iter().next();
    found.ok_or_else(|| ApiError::not_found("Responsibility not found"))
}

async fn state_of(state: &AppState, loaded: &LoadedResponsibility) -> Result<Value, ApiError> {
    let standing = standing(state, loaded).await?;
    let history = state.store.status_reports(id_of(loaded)?, HISTORY).await?;
    let now = paperclip_domain::now();
    Ok(json!({
        "current": history.first().map(|report| current(report, now)),
        "reporterAgentId": standing.reporter.map(|(agent, _)| agent),
        "updateRequested": standing.is_asked,
        "history": history.iter().map(entry).collect::<Vec<_>>(),
    }))
}

async fn show(State(state): State<AppState>, actor: Actor, Path(id): Path<String>) -> Answer {
    assert_enabled(&state).await?;
    let loaded = load_responsibility(&state, &actor, &id, false).await?;
    Ok(Json(state_of(&state, &loaded).await?))
}

#[derive(Deserialize, Serialize, Clone, Copy)]
#[serde(rename_all = "snake_case")]
enum Status {
    Behind,
    AtRisk,
    OnTrack,
    Unknown,
}

impl Status {
    fn as_str(self) -> &'static str {
        match self {
            Self::Behind => "behind",
            Self::AtRisk => "at_risk",
            Self::OnTrack => "on_track",
            Self::Unknown => "unknown",
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Body {
    status: Status,
    /// One plain line saying why.
    message: String,
    detail: Option<String>,
}

/// Whether it has a heading, bold text, a link or code in it.
fn is_marked_up(text: &str) -> bool {
    let after = text.trim_start_matches('#');
    let marks = text.len() - after.len();
    let is_heading = (1..=6).contains(&marks) && after.starts_with(char::is_whitespace);
    let is_link = text.split_once('[').is_some_and(|(_, rest)| {
        let mut parts = rest.split("](").skip(1);
        parts.any(|part| part.contains(')'))
    });
    is_heading || is_link || text.contains("**") || text.contains('`')
}

fn says_only_a_status(text: &str) -> bool {
    let text = text.to_lowercase();
    let plain: String = text
        .chars()
        .filter(|one| one.is_ascii_lowercase() || *one == ' ')
        .collect();
    let words: Vec<&str> = plain.split_whitespace().collect();
    matches!(
        words.join(" ").as_str(),
        "behind"
            | "at risk"
            | "on track"
            | "unknown"
            | "cant tell yet"
            | "ok"
            | "fine"
            | "good"
            | "bad"
    )
}

/// The message and the detail, as they are kept.
fn checked(body: &Body) -> Result<(&str, Option<&str>), ApiError> {
    let wrong = |what: String| Err(ApiError::validation(what));
    let message = body.message.trim();
    let detail = body.detail.as_deref().map(str::trim);
    if !(3..=MOST_MESSAGE).contains(&message.chars().count()) {
        return wrong(format!("message must have 3 to {MOST_MESSAGE} characters"));
    }
    if message.contains(['\r', '\n']) {
        return wrong("Keep the message to one line; put anything more in detail".to_owned());
    }
    if is_marked_up(message) {
        return wrong("Write the message as plain words, without markdown".to_owned());
    }
    if says_only_a_status(message) {
        return wrong(
            "Say why, not only the status: what moved, and what it depends on".to_owned(),
        );
    }
    if let Some(detail) = detail {
        if !(1..=MOST_DETAIL).contains(&detail.chars().count()) {
            return wrong(format!("detail must have 1 to {MOST_DETAIL} characters"));
        }
        let lines = detail.lines().filter(|line| !line.trim().is_empty());
        if lines.count() > MOST_LINES {
            return wrong("Keep the detail to a few sentences".to_owned());
        }
    }
    Ok((message, detail))
}

fn not_active() -> ApiError {
    ApiError::detailed(
        StatusCode::CONFLICT,
        "Only an active responsibility carries a status",
        "responsibility_status_not_active",
        json!({}),
    )
}

/// An agent writes when it reports on it or works under it, a person when it
/// is theirs. Who wrote it is never in the body.
async fn write(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Made {
    assert_enabled(&state).await?;
    let store = &state.store;
    let agent = agent_of(&actor);
    let loaded = match agent {
        Some(agent) => {
            let (loaded, _) = load_as_reporter(&state, &actor, &id).await?;
            let duty = id_of(&loaded)?;
            let standing = standing(&state, &loaded).await?;
            let reporter = standing.reporter.map(|(agent, _)| agent);
            if loaded.row["runByAgentId"] != json!(agent)
                && reporter != Some(agent.to_string())
                && !store.agent_has_work_under(duty, agent).await?
            {
                return Err(ApiError::forbidden(
                    "Only the agent that reports on this responsibility, or an agent working under it, can write its status",
                ));
            }
            loaded
        }
        None => load_responsibility(&state, &actor, &id, false).await?,
    };
    let body: Body = sent(body)?;
    let (message, detail) = checked(&body)?;
    let new = NewReport {
        status: body.status.as_str(),
        message,
        detail,
        agent,
        user: agent.is_none().then_some(loaded.owner.as_str()),
    };
    let (company, duty) = (loaded.company_id, id_of(&loaded)?);
    let written = store.write_status_report(company, duty, &new).await?;
    let (report, written) = written.ok_or_else(not_active)?;
    let details = json!({
        "reportId": report,
        "status": body.status,
        "writtenBy": if agent.is_some() { "agent" } else { "user" },
        "hasDetail": detail.is_some(),
    });
    let (action, on) = ("responsibility.status_reported", ("responsibility", duty));
    if loaded.is_seen {
        let owner = &loaded.owner;
        log_change(&state, &actor, company, owner, (action, on), details).await;
        return Ok((StatusCode::CREATED, Json(state_of(&state, &loaded).await?)));
    }
    note_change(&state, &actor, company, action, on, &details).await;
    // Who may report does not see the dashboard by that, but for its own words.
    let shown = json!({
        "current": current(&written, paperclip_domain::now()),
        "reporterAgentId": Value::Null,
        "updateRequested": false,
        "history": [entry(&written)],
    });
    Ok((StatusCode::CREATED, Json(shown)))
}

/// The owner asks whoever reports on it for an update.
async fn ask(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
    body: Option<Json<Value>>,
) -> Made {
    assert_enabled(&state).await?;
    let loaded = load_responsibility(&state, &actor, &id, false).await?;
    if agent_of(&actor).is_some() {
        return Err(ApiError::forbidden("board access required"));
    }
    if body.is_some_and(|Json(body)| body != json!({})) {
        return Err(ApiError::validation("request body must be empty"));
    }
    if loaded.row["status"] != "active" {
        return Err(not_active());
    }
    let (store, company, owner) = (&state.store, loaded.company_id, &loaded.owner);
    let duty = id_of(&loaded)?;
    let reporter = standing(&state, &loaded).await?.reporter;
    let reporter = reporter.and_then(|(agent, _)| Uuid::parse_str(&agent).ok());
    let reporter = reporter.ok_or_else(|| {
        ApiError::detailed(
            StatusCode::UNPROCESSABLE_ENTITY,
            "No agent in this organization can take work, so nobody can write this status; write it yourself",
            "responsibility_status_no_agent",
            json!({}),
        )
    })?;
    if !can_assign_agent(&state, &actor, company, reporter).await? {
        return Err(ApiError::forbidden("You cannot assign work to this agent"));
    }
    let title = loaded.row["title"].as_str().unwrap_or_default();
    let prefix = store.get_company(company).await?.issue_prefix;
    let description = format!(
        "Where does **{title}** stand? Look at the work under it and write its status: behind, at \
         risk or on track, with one plain line saying why.\n\n\
         [Back to {title}](/{prefix}/responsibilities/{duty})"
    );
    let title: String = format!("Status update: {title}")
        .chars()
        .take(MOST_TITLE)
        .collect();
    let by = issue_creator(&actor);
    let task = (reporter, title.as_str(), description.as_str());
    let asked = store.ask_for_status(company, owner, duty, task, &by);
    let status = match asked.await? {
        Asked::NotActive => return Err(not_active()),
        Asked::Already => StatusCode::OK,
        Asked::New(issue) => {
            if let Err(err) = sync_issue_title_description(&state, &issue).await {
                tracing::error!(?err, issue = %issue.id, "references of a status request not kept");
            }
            let details = json!({
                "title": issue.title, "identifier": issue.identifier, "responsibilityId": duty,
            });
            let on = ("issue", issue.id);
            note_change(&state, &actor, company, "issue.created", on, &details).await;
            let details = json!({
                "issueId": issue.id, "identifier": issue.identifier, "agentId": reporter,
            });
            let action = "responsibility.status_update_requested";
            let on = ("responsibility", duty);
            note_change(&state, &actor, company, action, on, &details).await;
            wake_assigned(&state, &actor, &issue, "responsibility.status_update").await;
            StatusCode::CREATED
        }
    };
    Ok((status, Json(state_of(&state, &loaded).await?)))
}

#[cfg(test)]
mod tests {
    use std::net::SocketAddr;

    use axum::body::{Body as Bytes, to_bytes};
    use axum::extract::ConnectInfo;
    use axum::http::Request;
    use tower::ServiceExt;

    use super::*;
    use crate::auth::BoardSource;
    use crate::routes_issues::{board_user_id, load_issue_by_ref};
    use crate::routes_summary_slots::tests::{World, id_in, status_of};
    use crate::services::status_guidance;

    impl World {
        async fn stand(&self, by: &Actor, duty: Uuid) -> Answer {
            show(
                State(self.state.clone()),
                by.clone(),
                Path(duty.to_string()),
            )
            .await
        }

        async fn stands_all(&self, by: &Actor) -> Answer {
            let (state, path) = (State(self.state.clone()), Path(self.company.to_string()));
            overview(state, by.clone(), path, Query(HashMap::new())).await
        }

        async fn says(&self, by: &Actor, duty: Uuid, message: &str) -> Made {
            let (state, path) = (State(self.state.clone()), Path(duty.to_string()));
            let body = json!({ "status": "at_risk", "message": message, "detail": "More" });
            write(state, by.clone(), path, Json(body)).await
        }

        async fn asks(&self, by: &Actor, duty: Uuid) -> Made {
            let (state, path) = (State(self.state.clone()), Path(duty.to_string()));
            ask(state, by.clone(), path, None).await
        }

        async fn told_in(&self, issue: Uuid) -> Option<String> {
            let store = &self.state.store;
            let run = store.claim_next_run(self.writer).await.unwrap().unwrap();
            assert_eq!(run.issue_id, Some(issue));
            let issue = store.get_issue(issue).await.unwrap();
            let told = status_guidance::for_run(store, &run, &issue, true)
                .await
                .unwrap();
            self.end_runs().await;
            told
        }

        async fn requests(&self) -> Vec<Uuid> {
            let sql = "SELECT id FROM issues WHERE origin_kind = 'responsibility_status_update' \
                 ORDER BY created_at, id";
            let ids: Vec<String> = sqlx::query_scalar(sql)
                .fetch_all(self.state.store.pool())
                .await
                .unwrap();
            ids.iter().map(|id| id.parse().unwrap()).collect()
        }
    }

    #[test]
    fn a_message_says_why_in_plain_words() {
        let is_fine = |message: &str, detail: Option<&str>| {
            let body = Body {
                status: Status::Behind,
                message: message.to_owned(),
                detail: detail.map(str::to_owned),
            };
            checked(&body).is_ok()
        };
        for message in [
            "Mail is #1 [again]",
            "It is on track (since May)",
            "ok, but slow",
        ] {
            assert!(
                is_fine(message, Some("One\nTwo\n\nThree\nFour")),
                "{message}"
            );
        }
        let long = "a".repeat(MOST_MESSAGE + 1);
        for message in [
            "no",
            "one\ntwo",
            "# Title",
            "so **much**",
            "see [this](that)",
            "`code`",
            "On track.",
            "Can't tell yet!",
            &long,
        ] {
            assert!(!is_fine(message, None), "{message}");
        }
        assert!(!is_fine("Slow mail", Some(" ")));
        assert!(!is_fine("Slow mail", Some("1\n2\n3\n4\n5")));
    }

    #[tokio::test]
    async fn an_update_is_asked_for_and_written() {
        let w = World::new().await;
        let off = w.stands_all(&w.ann).await;
        assert_eq!(status_of(off), 404);
        w.duties_on().await;
        let duty = w.duty(&w.ann, "Mail", "active").await;
        let _ = w.duty(&w.ann, "Later", "proposed").await;
        let shown = w.stand(&w.ann, duty).await.unwrap();
        assert_eq!(
            *shown,
            json!({
                "current": null, "reporterAgentId": w.writer, "updateRequested": false,
                "history": [],
            })
        );
        let (status, shown) = w.asks(&w.ann, duty).await.unwrap();
        assert_eq!(
            (status, &shown["updateRequested"]),
            (StatusCode::CREATED, &json!(true))
        );
        let (status, _) = w.asks(&w.ann, duty).await.unwrap();
        assert_eq!((status, w.requests().await.len()), (StatusCode::OK, 1));

        // The task is hers and its agent's.
        let task = w.requests().await[0];
        let told = w.told_in(task).await.unwrap();
        assert!(told.contains("- Title: Mail\n- What must be true: Every day\n"));
        let mut admin = w.ben.clone();
        if let Actor::Board { instance_admin, .. } = &mut admin {
            *instance_admin = true;
        }
        for other in [&w.ben, &admin, &w.at_work(task, &w.ben).await] {
            let read = load_issue_by_ref(&w.state, other, &task.to_string()).await;
            assert_eq!(status_of(read), 404);
        }
        let issue = load_issue_by_ref(&w.state, &w.ann, &task.to_string()).await;
        assert_eq!(issue.unwrap().title, "Status update: Mail");

        let agent = w.at_work(task, &w.ann).await;
        let (status, shown) = w.says(&agent, duty, "Slow this week").await.unwrap();
        assert_eq!(status, StatusCode::CREATED);
        let now = &shown["current"];
        assert_eq!(
            (&now["message"], &now["detail"], &now["agentId"]),
            (&json!("Slow this week"), &json!("More"), &json!(w.writer))
        );
        assert_eq!(
            (&now["outOfDate"], &shown["updateRequested"]),
            (&json!(false), &json!(false))
        );
        // It is answered, so she can ask again while the task is still open.
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        let (status, _) = w.asks(&w.ann, duty).await.unwrap();
        assert_eq!((status, w.requests().await.len()), (StatusCode::CREATED, 2));

        let (_, shown) = w.says(&w.ann, duty, "Better by hand").await.unwrap();
        assert_eq!(shown["current"]["userId"], json!(board_user_id(&w.ann)));
        assert_eq!(shown["history"][1]["message"], "Slow this week");
        w.run(
            "UPDATE responsibility_status_reports SET created_at = '2026-01-01T00:00:00.000Z'",
            &[],
        )
        .await;
        let all = w.stands_all(&w.ann).await.unwrap();
        let reports = all["reports"].as_array().unwrap();
        assert_eq!((reports.len(), &all["freshDays"]), (1, &json!(7)));
        assert_eq!(reports[0]["current"]["outOfDate"], true);
        assert_eq!(reports[0]["reporterBasis"], "top_agent");
        assert_eq!(reports[0]["updateRequested"], true);

        w.run("UPDATE responsibilities SET status = 'let_go'", &[])
            .await;
        assert_eq!(status_of(w.asks(&w.ann, duty).await), 409);
        assert_eq!(status_of(w.says(&w.ann, duty, "It is over").await), 409);
    }

    /// What its person or the agent cannot read is not told, nor counted.
    #[tokio::test]
    async fn an_agent_is_told_only_what_it_may_read() {
        let w = World::new().await;
        w.duties_on().await;
        let duty = w.duty(&w.ann, "Mail", "active").await;
        let open = w.task("Letters", "todo", &w.ann, false).await;
        let hidden = w.task("Task secret", "todo", &w.ben, true).await;
        let store = &w.state.store;
        let project = store.create_project(w.company, None, "Project secret", None);
        let project = project.await.unwrap().id.to_string();
        let routine = w.routine().await.to_string();
        w.run(
            "UPDATE projects SET visibility = 'private' WHERE id = ?",
            &[&project],
        )
        .await;
        w.run(
            "UPDATE routines SET title = 'Routine secret', project_id = ? WHERE id = ?",
            &[&project, &routine],
        )
        .await;
        let new = || Uuid::now_v7().to_string();
        let (company, duty_id) = (w.company.to_string(), duty.to_string());
        for task in [open, hidden] {
            w.run(
                "INSERT INTO responsibility_links (id, company_id, responsibility_id, issue_id, \
                 created_at) VALUES (?, ?, ?, ?, '2026-01-01')",
                &[&new(), &company, &duty_id, &task.to_string()],
            )
            .await;
        }
        w.run(
            "INSERT INTO responsibility_links (id, company_id, responsibility_id, project_id, \
             created_at) VALUES (?, ?, ?, ?, '2026-01-01')",
            &[&new(), &company, &duty_id, &project],
        )
        .await;
        let _ = w.asks(&w.ann, duty).await.unwrap();
        let told = w.told_in(w.requests().await[0]).await.unwrap();
        assert!(told.contains("Letters (todo, nobody assigned)"), "{told}");
        assert!(!told.contains("secret"), "{told}");
        assert!(!told.contains("more open tasks"), "{told}");
        // One that cannot write a status is told nothing.
        w.run(
            "UPDATE issues SET status = 'done' WHERE personal_to IS NOT NULL",
            &[],
        )
        .await;
        let _ = w.asks(&w.ann, duty).await.unwrap();
        w.distrust().await;
        assert!(w.told_in(w.requests().await[1]).await.is_none());
    }

    /// Nothing on it names the local operator, who has no account.
    #[tokio::test]
    async fn the_local_operator_finds_what_they_asked() {
        let w = World::new().await;
        w.duties_on().await;
        let mut local = w.ann.clone();
        if let Actor::Board {
            user_id, source, ..
        } = &mut local
        {
            (*user_id, *source) = (Uuid::nil(), BoardSource::LocalImplicit);
        }
        let duty = w.duty(&local, "Mail", "active").await;
        let _ = w.asks(&local, duty).await.unwrap();
        let task = w.requests().await[0].to_string();
        // The inbox has what somebody took part in.
        w.run(
            "INSERT INTO issue_comments (id, company_id, issue_id, author_user_id, body, \
             created_at, updated_at) VALUES (?, ?, ?, 'local-board', 'Please', \
             '2026-01-01T00:00:00.000Z', '2026-01-01T00:00:00.000Z')",
            &[&Uuid::now_v7().to_string(), &w.company.to_string(), &task],
        )
        .await;
        for place in [
            "search?q=Status".to_owned(),
            "inbox/mine".to_owned(),
            format!("issues/summaries?ids={task}"),
        ] {
            let request = Request::builder()
                .uri(format!("/api/companies/{}/{place}", w.company))
                .header("host", "localhost");
            let mut request = request.body(Bytes::empty()).unwrap();
            let from = SocketAddr::from(([127, 0, 0, 1], 49152));
            request.extensions_mut().insert(ConnectInfo(from));
            let answer = crate::app(w.state.clone()).oneshot(request).await.unwrap();
            let body = to_bytes(answer.into_body(), usize::MAX).await.unwrap();
            let text = String::from_utf8_lossy(&body);
            assert!(text.contains(&task), "{place}: {text}");
        }
    }

    #[tokio::test]
    async fn a_status_is_for_its_owner() {
        let w = World::new().await;
        w.duties_on().await;
        let duty = w.duty(&w.ann, "Mail", "active").await;
        let _ = w.says(&w.ann, duty, "A secret worry").await.unwrap();
        assert_eq!(status_of(w.stand(&w.ben, duty).await), 404);
        assert_eq!(status_of(w.says(&w.ben, duty, "Not mine").await), 404);
        assert_eq!(status_of(w.asks(&w.ben, duty).await), 404);
        assert_eq!(status_of(w.stand(&w.viewer(), duty).await), 403);
        let his = w.stands_all(&w.ben).await.unwrap();
        assert_eq!(his["reports"], json!([]));

        // A run that works for somebody else has no say.
        let task = w.task("Bens", "todo", &w.ben, false).await;
        let for_ben = w.at_work(task, &w.ben).await;
        assert_eq!(status_of(w.says(&for_ben, duty, "For Ben").await), 404);
        // One that works for nobody reports, and sees only its own words.
        let mut for_nobody = for_ben.clone();
        if let Actor::Agent {
            responsible_user_id,
            ..
        } = &mut for_nobody
        {
            *responsible_user_id = "unknown".to_owned();
        }
        assert_eq!(status_of(w.stand(&for_nobody, duty).await), 403);
        assert_eq!(status_of(w.asks(&for_nobody, duty).await), 403);
        let (_, shown) = w
            .says(&for_nobody, duty, "Seen from outside")
            .await
            .unwrap();
        assert_eq!(shown["history"].as_array().unwrap().len(), 1);
        assert!(!shown.to_string().contains("secret"));
        w.distrust().await;
        assert_eq!(status_of(w.says(&for_nobody, duty, "Once more").await), 403);
    }

    #[tokio::test]
    async fn who_reports_is_reminded_in_work_for_the_owner() {
        let w = World::new().await;
        w.duties_on().await;
        let duty = w.duty(&w.ann, "Mail", "active").await;
        for (by, is_told) in [(&w.ann, true), (&w.ben, false)] {
            let task = w.task("Sort", "todo", by, false).await;
            w.run(
                "UPDATE issues SET assignee_agent_id = ? WHERE id = ?",
                &[&w.writer.to_string(), &task.to_string()],
            )
            .await;
            let item = json!({ "items": [{ "kind": "task", "id": task }] });
            let _ = w.put_under(&w.ann, duty, item).await.unwrap();
            let issue = w.state.store.get_issue(task).await.unwrap();
            wake_assigned(&w.state, by, &issue, "test").await;
            let told = w.told_in(task).await;
            assert_eq!(told.is_some(), is_told);
            if let Some(told) = told {
                assert!(told.contains(&format!("\"Mail\" (id {duty})")), "{told}");
            }
        }
        // Work that only falls to her, as it names nobody else, is not told.
        let task = w.task("Fell to her", "todo", &w.ben, false).await;
        let (writer, id) = (w.writer.to_string(), task.to_string());
        w.run(
            "UPDATE issues SET assignee_agent_id = ?, responsible_user_id = ? WHERE id = ?",
            &[&writer, &board_user_id(&w.ann), &id],
        )
        .await;
        let item = json!({ "items": [{ "kind": "task", "id": task }] });
        let _ = w.put_under(&w.ann, duty, item).await.unwrap();
        let store = &w.state.store;
        let issue = store.get_issue(task).await.unwrap();
        wake_assigned(&w.state, &w.ben, &issue, "test").await;
        let run = store.claim_next_run(w.writer).await.unwrap().unwrap();
        w.run(
            "UPDATE heartbeat_runs SET responsible_user_id = ? WHERE issue_id = ?",
            &[&board_user_id(&w.ann), &id],
        )
        .await;
        let told = status_guidance::for_run(store, &run, &issue, true).await;
        assert_eq!(told.unwrap(), None);
        let all = w.stands_all(&w.ann).await.unwrap();
        assert_eq!(all["reports"][0]["reporterBasis"], "works_under");
        // Nobody takes work, so nobody can be asked.
        w.run("UPDATE agents SET status = 'paused'", &[]).await;
        assert_eq!(status_of(w.asks(&w.ann, duty).await), 422);
        assert_eq!(id_in(&all["reports"][0]["responsibilityId"]), duty);
    }
}
