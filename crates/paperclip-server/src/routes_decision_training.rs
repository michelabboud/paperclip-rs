//! Examples of decisions to learn from (W4-20; TS
//! `routes/decision-training.ts`). Plan:
//! `docs/plans/parity/w4-20-decision-training.md`.

use axum::Json;
use axum::extract::rejection::{JsonRejection, QueryRejection};
use axum::extract::{Path, Query, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use paperclip_db::StoreError;
use paperclip_db::decision_queues::{Source, SourceKind, SourceReader};
use paperclip_db::decision_training::{
    TrainingExample, TrainingKind, TrainingQuery, TrainingSource,
};
use paperclip_db::resource_visibility::ReadScope;
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::AppState;
use crate::auth::Actor;
use crate::error::ApiError;
use crate::routes_issues::board_user_id;
use crate::routes_privacy::{log_change, note_change};
use crate::routes_project_workspaces::shown_address;
use crate::services::authorization::{redact_issue_references, require_read_scope};

type Body<T> = Result<Json<T>, JsonRejection>;

const LONGEST_NOTES: usize = 100_000;
const LONGEST_SEARCH: usize = 500;
const EXAMPLE: &str = "decision_training_example";

pub fn routes() -> axum::Router<AppState> {
    let all = "/api/companies/{cid}/decision-training";
    axum::Router::new()
        .route(all, get(list).post(create))
        .route(&format!("{all}/preview"), post(preview))
        .route(&format!("{all}/export.jsonl"), get(export))
        .route(
            "/api/decision-training/{id}",
            get(read).patch(change).delete(remove),
        )
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct SourceBody {
    source_kind: String,
    source_id: Uuid,
    issue_id: Uuid,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct CreateBody {
    source_kind: String,
    source_id: Uuid,
    issue_id: Uuid,
    #[serde(default)]
    notes: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ChangeBody {
    notes: String,
}

#[derive(Debug, Default, Deserialize)]
struct ListQuery {
    project: Option<Uuid>,
    kind: Option<String>,
    author: Option<String>,
    q: Option<String>,
}

fn body_of<T>(body: Body<T>) -> Result<T, ApiError> {
    match body {
        Ok(Json(body)) => Ok(body),
        Err(err) => Err(ApiError::bad_request(err.body_text())),
    }
}

fn kind_of(word: &str) -> Result<TrainingKind, ApiError> {
    TrainingKind::parse(word).ok_or_else(|| {
        ApiError::bad_request("sourceKind must be interaction, approval or execution_decision")
    })
}

fn require_short(notes: &str) -> Result<(), ApiError> {
    if notes.chars().count() > LONGEST_NOTES {
        return Err(ApiError::bad_request(format!(
            "notes must have at most {LONGEST_NOTES} characters"
        )));
    }
    Ok(())
}

fn no_example() -> ApiError {
    ApiError::not_found("Decision training example not found")
}

fn require_person(actor: &Actor) -> Result<(), ApiError> {
    match actor {
        Actor::Board { .. } => Ok(()),
        Actor::None => Err(ApiError::unauthorized("authentication required")),
        Actor::Agent { .. } => Err(ApiError::forbidden(
            "Decision training requires a human user",
        )),
    }
}

/// A person of this company, and what they may read.
fn visit(actor: &Actor, cid: &str) -> Result<(Uuid, ReadScope), ApiError> {
    if matches!(actor, Actor::None) {
        return Err(ApiError::unauthorized("authentication required"));
    }
    let company = Uuid::parse_str(cid).map_err(|_| ApiError::resource_not_found())?;
    actor.require_company(company)?;
    require_person(actor)?;
    Ok((company, require_read_scope(actor)?))
}

/// The decision that is meant, if the person may read it and its task.
async fn source_of(
    state: &AppState,
    (company, scope): (Uuid, ReadScope),
    body: &SourceBody,
) -> Result<TrainingSource, ApiError> {
    let kind = kind_of(&body.source_kind)?;
    let missing = || ApiError::not_found("Decision training source not found");
    let source_kind = match kind {
        TrainingKind::Interaction => SourceKind::Interaction,
        TrainingKind::Approval => SourceKind::Approval,
        TrainingKind::ExecutionDecision => return Err(missing()),
    };
    let source = Source {
        kind: source_kind,
        id: body.source_id.to_string(),
    };
    let ids = [body.issue_id].into();
    let store = &state.store;
    let tasks = store.readable_issue_ids(company, &scope, &ids).await?;
    let reader = SourceReader {
        scope,
        agent: None,
        sees_joins: false,
    };
    if tasks.is_empty() || !store.source_readable(company, &source, &reader).await? {
        return Err(missing());
    }
    Ok(TrainingSource {
        company,
        kind,
        id: body.source_id,
        issue: body.issue_id,
        shown_address,
    })
}

/// Leave out what tells of a parent, a project or a workspace that the reader
/// may not open. Asked on every reading, as somebody else made the copy.
async fn leave_out_closed(
    state: &AppState,
    actor: &Actor,
    company: Uuid,
    snapshot: &mut Value,
    workspace: Option<Uuid>,
) -> Result<(), ApiError> {
    let store = &state.store;
    let had_project = snapshot["issue"]["projectId"].is_string();
    let issue = std::slice::from_mut(&mut snapshot["issue"]);
    redact_issue_references(store, actor, company, issue).await?;
    let mut is_closed = had_project && !snapshot["issue"]["projectId"].is_string();
    if let Some(workspace) = workspace.filter(|_| !is_closed) {
        let scope = require_read_scope(actor)?;
        let is_open = store.execution_workspace_readable(company, &scope, workspace);
        is_closed = !is_open.await?;
    }
    if is_closed {
        snapshot["code"] = json!({
            "repoUrl": null, "ref": null, "commitSha": null, "resolution": "none",
        });
    }
    Ok(())
}

/// The examples that are wanted, as this person may read them.
async fn shown(
    state: &AppState,
    actor: &Actor,
    company: Uuid,
    wanted: &TrainingQuery,
) -> Result<Vec<TrainingExample>, ApiError> {
    let scope = require_read_scope(actor)?;
    let mut found = state
        .store
        .training_examples(company, &scope, wanted)
        .await?;
    for one in &mut found {
        let snapshot = &mut one.example["snapshot"];
        leave_out_closed(state, actor, company, snapshot, one.workspace).await?;
    }
    Ok(found)
}

fn missing_source(err: StoreError) -> ApiError {
    match err {
        StoreError::NotFound(_) => ApiError::not_found("Decision training source not found"),
        err => err.into(),
    }
}

async fn create(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid): Path<String>,
    body: Body<CreateBody>,
) -> Result<(StatusCode, Json<Value>), ApiError> {
    let (company, scope) = visit(&actor, &cid)?;
    let body = body_of(body)?;
    require_short(&body.notes)?;
    let about = SourceBody {
        source_kind: body.source_kind,
        source_id: body.source_id,
        issue_id: body.issue_id,
    };
    let source = source_of(&state, (company, scope), &about).await?;
    let person = board_user_id(&actor);
    let made = state.store.create_training(source, &body.notes, &person);
    let id = made.await.map_err(missing_source)?;
    let details = json!({
        "sourceKind": source.kind.as_str(),
        "sourceId": source.id,
        "issueId": source.issue,
    });
    let what = "decision_training.created";
    note_change(&state, &actor, company, what, (EXAMPLE, id), &details).await;
    let example = one(&state, &actor, company, id).await?;
    Ok((StatusCode::CREATED, Json(example.example)))
}

async fn preview(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid): Path<String>,
    body: Body<SourceBody>,
) -> Result<Json<Value>, ApiError> {
    let visit = visit(&actor, &cid)?;
    let company = visit.0;
    let source = source_of(&state, visit, &body_of(body)?).await?;
    let captured = state.store.preview_training(source).await;
    let mut captured = captured.map_err(missing_source)?;
    let (snapshot, workspace) = (&mut captured.snapshot, captured.workspace);
    leave_out_closed(&state, &actor, company, snapshot, workspace).await?;
    Ok(Json(json!({
        "cutoffAt": captured.cutoff_at,
        "decisionOutcome": captured.outcome,
        "snapshot": captured.snapshot,
    })))
}

async fn list(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid): Path<String>,
    query: Result<Query<ListQuery>, QueryRejection>,
) -> Result<Json<Value>, ApiError> {
    let (company, _) = visit(&actor, &cid)?;
    let wrong = || ApiError::bad_request("Invalid decision training query");
    let Query(query) = query.map_err(|_| wrong())?;
    let kind = query.kind.as_deref().map(kind_of).transpose();
    let search = query.q.map(|text| text.trim().to_owned());
    if search
        .as_ref()
        .is_some_and(|text| text.chars().count() > LONGEST_SEARCH)
    {
        return Err(wrong());
    }
    let wanted = TrainingQuery {
        id: None,
        project: query.project,
        kind: kind.map_err(|_| wrong())?,
        author: query.author.filter(|author| !author.is_empty()),
        search: search.filter(|text| !text.is_empty()),
    };
    let found = shown(&state, &actor, company, &wanted).await?;
    let rows = found.into_iter().map(|one| {
        json!({
            "example": one.example,
            "issueTitle": one.issue_title,
            "issueIdentifier": one.issue_identifier,
        })
    });
    Ok(Json(rows.collect()))
}

/// All examples that the person may read, one in a line. It is logged before
/// it is given.
async fn export(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid): Path<String>,
) -> Result<Response, ApiError> {
    let (company, _) = visit(&actor, &cid)?;
    let found = shown(&state, &actor, company, &TrainingQuery::default()).await?;
    let ids: Vec<_> = found.iter().map(|one| one.id).collect();
    let mut body = String::new();
    for one in found {
        let line = json!({
            "retentionPolicy": one.example["retentionPolicy"],
            "state": one.example["snapshot"],
            "label": { "outcome": one.example["decisionOutcome"], "notes": one.notes },
        });
        body.push_str(&line.to_string());
        body.push('\n');
    }
    let details = json!({ "exampleCount": ids.len(), "exampleIds": ids });
    let what = "decision_training.exported";
    let entity = ("decision_training_export", company);
    log_change(&state, &actor, company, what, entity, &details).await?;
    let headers = [
        (header::CONTENT_TYPE, "application/x-ndjson"),
        (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
    ];
    Ok((headers, body).into_response())
}

/// An example that may be read.
async fn one(
    state: &AppState,
    actor: &Actor,
    company: Uuid,
    id: Uuid,
) -> Result<TrainingExample, ApiError> {
    let wanted = TrainingQuery {
        id: Some(id),
        ..TrainingQuery::default()
    };
    let mut found = shown(state, actor, company, &wanted).await?;
    found.pop().ok_or_else(no_example)
}

/// An example of a company of the caller.
struct Known {
    id: Uuid,
    company: Uuid,
    issue: Uuid,
    author: String,
}

/// The example at this address. Whether there is one is told only to who may
/// read it, or made it.
async fn known(state: &AppState, actor: &Actor, id: &str) -> Result<Known, ApiError> {
    require_person(actor)?;
    let id = Uuid::parse_str(id).map_err(|_| no_example())?;
    let found = state.store.training_author(id).await?;
    let (company, issue, author) = found
        .filter(|(company, ..)| actor.can_access_company(*company))
        .ok_or_else(no_example)?;
    if board_user_id(actor) != author {
        one(state, actor, company, id).await?;
    }
    actor.require_company(company)?;
    Ok(Known {
        id,
        company,
        issue,
        author,
    })
}

fn require_author(actor: &Actor, author: &str) -> Result<(), ApiError> {
    if board_user_id(actor) != author {
        return Err(ApiError::forbidden(
            "Only the example author can change decision training examples",
        ));
    }
    Ok(())
}

async fn read(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let Known { id, company, .. } = known(&state, &actor, &id).await?;
    let found = one(&state, &actor, company, id).await?;
    let details = json!({
        "sourceKind": found.example["sourceKind"],
        "sourceId": found.example["sourceId"],
        "issueId": found.example["issueId"],
    });
    let what = "decision_training.read";
    note_change(&state, &actor, company, what, (EXAMPLE, id), &details).await;
    Ok(Json(found.example))
}

async fn change(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
    body: Body<ChangeBody>,
) -> Result<Json<Value>, ApiError> {
    let Known {
        id,
        company,
        issue,
        author,
    } = known(&state, &actor, &id).await?;
    let notes = body_of(body)?.notes;
    require_short(&notes)?;
    // The answer holds the copy, so the author has to be able to read it.
    one(&state, &actor, company, id).await?;
    require_author(&actor, &author)?;
    if state.store.note_training(id, &author, &notes).await? {
        let details = json!({ "issueId": issue });
        let what = "decision_training.notes_updated";
        note_change(&state, &actor, company, what, (EXAMPLE, id), &details).await;
    }
    Ok(Json(one(&state, &actor, company, id).await?.example))
}

/// The author can delete it also when they may no longer read it.
async fn remove(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
) -> Result<StatusCode, ApiError> {
    let Known {
        id,
        company,
        issue,
        author,
    } = known(&state, &actor, &id).await?;
    require_author(&actor, &author)?;
    if !state.store.delete_training(id).await? {
        return Err(no_example());
    }
    let details = json!({ "issueId": issue, "deletedByUserId": author });
    let what = "decision_training.deleted";
    note_change(&state, &actor, company, what, (EXAMPLE, id), &details).await;
    Ok(StatusCode::NO_CONTENT)
}

#[cfg(test)]
mod tests {
    use paperclip_domain::now;
    use time::Duration;

    use super::*;
    use crate::routes_mcp4::fmt_time;
    use crate::routes_summary_slots::tests::{World, status_of};

    impl World {
        async fn train(
            &self,
            by: &Actor,
            (kind, id): (&str, &str),
            task: Uuid,
        ) -> Result<Value, ApiError> {
            let body = json!({
                "sourceKind": kind, "sourceId": id, "issueId": task, "notes": "Because",
            });
            let body = Ok(Json(serde_json::from_value(body).unwrap()));
            let (state, cid) = (State(self.state.clone()), Path(self.company.to_string()));
            let (_, made) = create(state, by.clone(), cid, body).await?;
            Ok(made.0)
        }

        async fn trained(&self, by: &Actor, query: Value) -> Vec<Value> {
            let query = Ok(Query(serde_json::from_value(query).unwrap()));
            let (state, cid) = (State(self.state.clone()), Path(self.company.to_string()));
            let found = list(state, by.clone(), cid, query).await.unwrap();
            found.as_array().unwrap().clone()
        }

        async fn example(&self, by: &Actor, id: &str) -> Result<Value, ApiError> {
            let path = Path(id.to_owned());
            let found = read(State(self.state.clone()), by.clone(), path).await?;
            Ok(found.0)
        }

        async fn note(&self, by: &Actor, id: &str, notes: &str) -> Result<Value, ApiError> {
            let body = Ok(Json(ChangeBody {
                notes: notes.to_owned(),
            }));
            let path = Path(id.to_owned());
            let changed = change(State(self.state.clone()), by.clone(), path, body).await?;
            Ok(changed.0)
        }

        async fn untrain(&self, by: &Actor, id: &str) -> Result<StatusCode, ApiError> {
            remove(State(self.state.clone()), by.clone(), Path(id.to_owned())).await
        }

        async fn lines(&self, by: &Actor) -> Vec<Value> {
            let (state, cid) = (State(self.state.clone()), Path(self.company.to_string()));
            let answer = export(state, by.clone(), cid).await.unwrap();
            let body = axum::body::to_bytes(answer.into_body(), usize::MAX).await;
            let text = String::from_utf8(body.unwrap().to_vec()).unwrap();
            let read = |line: &str| serde_json::from_str(line).unwrap();
            text.lines().map(read).collect()
        }

        /// A comment of ann. Returns its id.
        async fn remark(&self, task: Uuid, body: &str, at: &str) -> Uuid {
            let id = Uuid::now_v7();
            let company = self.company.to_string();
            self.run(
                "INSERT INTO issue_comments (id, company_id, issue_id, author_user_id, body, \
                 created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?, ?)",
                &[
                    &id.to_string(),
                    &company,
                    &task.to_string(),
                    &board_user_id(&self.ann),
                    body,
                    at,
                    at,
                ],
            )
            .await;
            id
        }

        /// A connection whose application has this metadata. Returns its id.
        async fn connected(&self, metadata: &str) -> String {
            let [app, connection] = [Uuid::now_v7(), Uuid::now_v7()].map(|id| id.to_string());
            let (company, at) = (self.company.to_string(), before(3));
            self.run(
                "INSERT INTO tool_applications (id, company_id, application_key, name, type, \
                 metadata, created_at, updated_at) \
                 VALUES (?, ?, 'mail', 'Mail', 'mcp_http', ?, ?, ?)",
                &[&app, &company, metadata, &at, &at],
            )
            .await;
            self.run(
                "INSERT INTO tool_connections (id, company_id, application_id, name, uid, \
                 transport, config, transport_config, created_at, updated_at) \
                 VALUES (?, ?, ?, 'Mail', 'mail', 'mcp_remote', '{}', '{}', ?, ?)",
                &[&connection, &company, &app, &at, &at],
            )
            .await;
            connection
        }

        /// A run on this task that is over.
        async fn past_run(&self, task: Uuid, context: Value, at: &str) -> String {
            let id = Uuid::now_v7().to_string();
            self.run(
                "INSERT INTO heartbeat_runs (id, company_id, agent_id, scope_kind, issue_id, \
                 status, started_at, finished_at, context_snapshot, result_json, \
                 stdout_excerpt, created_at, updated_at) \
                 VALUES (?, ?, ?, 'issue', ?, 'succeeded', ?, ?, ?, ?, 'Read the mail', ?, ?)",
                &[
                    &id,
                    &self.company.to_string(),
                    &self.writer.to_string(),
                    &task.to_string(),
                    at,
                    at,
                    &context.to_string(),
                    "{\"text\":\"Done\",\"sessionId\":\"s1\"}",
                    at,
                    at,
                ],
            )
            .await;
            id
        }
    }

    const QUESTION: &str = "interaction";

    fn before(hours: i64) -> String {
        fmt_time(now() - Duration::hours(hours))
    }

    /// A question on this task that was answered two hours ago.
    async fn answered(w: &World, task: Uuid) -> String {
        let ask = json!({ "title": "Ship?", "at": before(5), "payload": { "prompt": "Now?" } });
        let id = w.question(task, "request_confirmation", ask).await;
        w.run(
            "UPDATE issue_thread_interactions SET status = 'accepted', resolved_at = ?, \
             resolved_by_user_id = ?, result = '{\"outcome\":\"accepted\"}' WHERE id = ?",
            &[&before(2), &board_user_id(&w.ann), &id],
        )
        .await;
        id
    }

    #[tokio::test]
    async fn an_example_holds_what_was_known_then() {
        let w = World::new().await;
        let task = w.task("Open", "todo", &w.ann, false).await;
        let id = answered(&w, task).await;
        let early = w.remark(task, "Looks good", &before(4)).await;
        let gone = w.remark(task, "My secret", &before(3)).await;
        w.remark(task, "Too late", &before(1)).await;
        let store = &w.state.store;
        let ann = board_user_id(&w.ann);
        store
            .soft_delete_comment(gone, None, Some(&ann))
            .await
            .unwrap();
        let context = json!({ "git": { "headSha": "abc1234" }, "secretContext": "x" });
        let run = w.past_run(task, context, &before(3)).await;

        let made = w.train(&w.ann, (QUESTION, &id), task).await.unwrap();
        assert_eq!(made["decisionOutcome"], "accepted");
        assert_eq!(made["notes"], "Because");
        let snapshot = &made["snapshot"];
        assert_eq!(snapshot["cutoff"]["commentCount"], 2);
        assert_eq!(snapshot["cutoff"]["lastCommentId"], json!(gone));
        assert_eq!(snapshot["comments"][0]["id"], json!(early));
        assert_eq!(snapshot["comments"][0]["body"], "Looks good");
        assert_eq!(snapshot["comments"][1]["body"], "");
        assert_eq!(snapshot["runs"][0]["id"], json!(run));
        assert_eq!(snapshot["runs"][0]["resultJson"], json!({ "text": "Done" }));
        assert_eq!(snapshot["code"]["commitSha"], "abc1234");
        assert_eq!(snapshot["code"]["resolution"], "nearest_run");
        assert_eq!(snapshot["decision"]["payload"]["title"], "Ship?");
        assert_eq!(snapshot["issue"]["title"], "Open");
        let hidden = [
            "My secret",
            "Too late",
            "secretContext",
            "sessionId",
            "Read the mail",
        ];
        for left_out in hidden {
            assert!(!made.to_string().contains(left_out), "{left_out}");
        }

        // Once for each person, and the card says it.
        assert_eq!(status_of(w.train(&w.ann, (QUESTION, &id), task).await), 409);
        assert_eq!(status_of(w.train(&w.ben, (QUESTION, &id), task).await), 200);
        assert_eq!(w.trained(&w.ann, json!({})).await.len(), 2);
        for (query, count) in [
            (json!({ "author": ann }), 1),
            (json!({ "kind": "approval" }), 0),
            (json!({ "q": "BECAUSE" }), 2),
            (json!({ "q": "%" }), 0),
            (json!({ "project": w.project }), 2),
        ] {
            assert_eq!(
                w.trained(&w.ann, query.clone()).await.len(),
                count,
                "{query}"
            );
        }

        // What is deleted later goes from the copies as well.
        store
            .soft_delete_comment(early, None, Some(&ann))
            .await
            .unwrap();
        store
            .finish_run_scrub(w.company, &run, &before(0))
            .await
            .unwrap();
        let lines = w.lines(&w.ben).await;
        assert_eq!(lines.len(), 2);
        for line in &lines {
            assert_eq!(line["label"]["outcome"], "accepted");
            assert_eq!(line["state"]["runs"][0]["contentDeleted"], true);
            let text = line.to_string();
            assert!(!text.contains("Looks good") && !text.contains("Done"));
        }
        store.delete_issue(task).await.unwrap();
        assert!(w.trained(&w.ann, json!({})).await.is_empty());
    }

    #[tokio::test]
    async fn what_came_from_google_is_not_kept() {
        let w = World::new().await;
        let task = w.task("Open", "todo", &w.ann, false).await;
        let id = answered(&w, task).await;
        let run = w.past_run(task, json!({}), &before(3)).await;
        let made = w.train(&w.ann, (QUESTION, &id), task).await.unwrap();
        assert_eq!(made["snapshot"]["runs"][0]["resultJson"]["text"], "Done");

        // The connection turns out to be one to Google.
        let (company, at) = (w.company.to_string(), before(3));
        w.run("PRAGMA foreign_keys = OFF", &[]).await;
        let connection = w.connected("{\"sourceTemplateKey\":\"gmail\"}").await;
        w.run(
            "INSERT INTO tool_call_events (id, company_id, event_type, actor_type, run_id, \
             connection_id, created_at) VALUES (?, ?, 'call_completed', 'agent', ?, ?, ?)",
            &[
                &Uuid::now_v7().to_string(),
                &company,
                &run,
                &connection,
                &at,
            ],
        )
        .await;
        let id = made["id"].as_str().unwrap();
        let read = w.example(&w.ann, id).await.unwrap();
        let shown = &read["snapshot"]["runs"][0];
        assert_eq!(shown["googleWorkspaceContentOmitted"], true);
        assert_eq!(shown["resultJson"], Value::Null);
        assert_eq!(w.lines(&w.ann).await[0]["state"]["runs"][0], *shown);
    }

    #[tokio::test]
    async fn deleting_what_a_tool_did_takes_it_out_of_the_copies() {
        let w = World::new().await;
        let task = w.task("Open", "todo", &w.ann, false).await;
        let question = answered(&w, task).await;
        let action = json!({
            "prompt": "Send?", "detailsMarkdown": "To Eve",
            "toolAction": { "previewMarkdown": "Dear Eve", "argumentsSummaryJson": "{}" },
        });
        let result = json!({ "outcome": "accepted", "toolAction": { "resultSummary": "Sent it" } });
        w.run(
            "UPDATE issue_thread_interactions SET payload = ?, result = ? WHERE id = ?",
            &[&action.to_string(), &result.to_string(), &question],
        )
        .await;
        let run = w.past_run(task, json!({}), &before(3)).await;
        let made = w.train(&w.ann, (QUESTION, &question), task).await.unwrap();
        assert!(made.to_string().contains("Dear Eve"));

        w.run("PRAGMA foreign_keys = OFF", &[]).await;
        let connection = w.connected("{}").await;
        let [call, request] = [Uuid::now_v7(), Uuid::now_v7()].map(|id| id.to_string());
        let (company, at, late) = (w.company.to_string(), before(3), before(0));
        w.run(
            "INSERT INTO tool_invocations (id, company_id, tool_name, run_id, connection_id, \
             status, arguments_summary, created_at, updated_at) \
             VALUES (?, ?, 'send', ?, ?, 'completed', '{\"to\":\"Eve\"}', ?, ?)",
            &[&call, &company, &run, &connection, &at, &at],
        )
        .await;
        w.run(
            "INSERT INTO tool_action_requests (id, company_id, invocation_id, interaction_id, \
             status, canonical_arguments_hash, canonical_arguments_summary, preview_markdown, \
             created_at, updated_at) VALUES (?, ?, ?, ?, 'completed', 'h', '{}', 'Dear Eve', ?, ?)",
            &[&request, &company, &call, &question, &at, &at],
        )
        .await;
        // The question itself was cleaned before something went wrong.
        w.run(
            "UPDATE issue_thread_interactions SET payload = '{}', result = NULL WHERE id = ?",
            &[&question],
        )
        .await;
        // So was the run.
        w.run(
            "UPDATE heartbeat_runs SET stdout_excerpt = NULL, result_json = '{}' WHERE id = ?",
            &[&run],
        )
        .await;
        let store = &w.state.store;
        let connection = connection.parse().unwrap();
        store
            .scrub_invocations_batch(w.company, connection, &late, &late, None)
            .await
            .unwrap();
        for left in [1, 0] {
            let counts = store.connection_stored_content_counts(w.company, connection);
            assert_eq!(counts.await.unwrap().runs, left);
            let done = store.finish_run_scrub(w.company, &run, &late);
            done.await.unwrap();
        }
        let text = w.lines(&w.ann).await[0].to_string();
        for gone in ["Eve", "Sent it", "Done"] {
            assert!(!text.contains(gone), "{gone}");
        }
        assert!(text.contains("Send?"));
    }

    #[tokio::test]
    async fn an_example_tells_nothing_of_a_closed_project() {
        let w = World::new().await;
        let task = w.task("Open", "todo", &w.ann, false).await;
        let id = answered(&w, task).await;
        let (company, project, at) = (w.company.to_string(), w.project.to_string(), before(5));
        w.run(
            "INSERT INTO project_workspaces (id, company_id, project_id, name, repo_url, repo_ref, \
             created_at, updated_at) VALUES (?, ?, ?, 'Main', \
             'https://me:word@host.test/a.git?private_token=key1', 'secret-branch', ?, ?)",
            &[&Uuid::now_v7().to_string(), &company, &project, &at, &at],
        )
        .await;
        let made = w.train(&w.ann, (QUESTION, &id), task).await.unwrap();
        let code = &made["snapshot"]["code"];
        assert_eq!(code["repoUrl"], "https://host.test/a.git");
        assert_eq!(code["ref"], "secret-branch");

        // Ann still sees her task, but not the project.
        w.run(
            "UPDATE projects SET visibility = 'private' WHERE id = ?",
            &[&project],
        )
        .await;
        let example = made["id"].as_str().unwrap();
        let read = w.example(&w.ann, example).await.unwrap();
        assert_eq!(read["snapshot"]["code"]["resolution"], "none");
        let line = w.lines(&w.ann).await.remove(0);
        for shown in [read, line] {
            let text = shown.to_string();
            assert!(!text.contains("host.test") && !text.contains("secret-branch"));
            assert!(!text.contains(&project));
        }
    }

    #[tokio::test]
    async fn nobody_else_hears_of_an_example() {
        let w = World::new().await;
        let own = w.task("Own", "todo", &w.ann, true).await;
        let id = answered(&w, own).await;
        let made = w.train(&w.ann, (QUESTION, &id), own).await.unwrap();
        w.lines(&w.ann).await;
        for (by, seen) in [(&w.ann, 1), (&w.ben, 0)] {
            let scope = require_read_scope(by).unwrap();
            let log = w.state.store.list_activity(w.company, &scope, 50).await;
            let log = log.unwrap();
            let is_one = |one: &&Value| {
                let kind = one["entityType"].as_str().unwrap();
                kind.starts_with("decision_training")
            };
            assert_eq!(log.iter().filter(is_one).count(), seen);
        }
        // The same whether there is one or not.
        let example = made["id"].as_str().unwrap();
        let none = Uuid::now_v7().to_string();
        let agent = Actor::Agent {
            agent_id: w.writer,
            company_id: w.company,
            responsible_user_id: "unknown".to_owned(),
            run_id: None,
            relayed_human_user_id: None,
        };
        for (by, status) in [(&w.viewer(), 404), (&agent, 403)] {
            for id in [example, &none] {
                assert_eq!(status_of(w.note(by, id, "Mine").await), status);
                assert_eq!(status_of(w.untrain(by, id).await), status);
            }
        }
    }

    #[tokio::test]
    async fn only_who_may_read_the_task_and_the_author() {
        let w = World::new().await;
        let own = w.task("Own", "todo", &w.ann, true).await;
        let id = answered(&w, own).await;
        assert_eq!(status_of(w.train(&w.ben, (QUESTION, &id), own).await), 404);
        let made = w.train(&w.ann, (QUESTION, &id), own).await.unwrap();
        let example = made["id"].as_str().unwrap();
        assert!(w.trained(&w.ben, json!({})).await.is_empty());
        assert!(w.lines(&w.ben).await.is_empty());
        assert_eq!(status_of(w.example(&w.ben, example).await), 404);
        assert_eq!(status_of(w.note(&w.ben, example, "Mine").await), 404);
        assert_eq!(status_of(w.untrain(&w.ben, example).await), 404);
        assert_eq!(status_of(w.example(&Actor::None, example).await), 401);

        // Another task does not lead to it, nor a kind that is not there.
        let open = w.task("Open", "todo", &w.ann, false).await;
        assert_eq!(status_of(w.train(&w.ann, (QUESTION, &id), open).await), 404);
        assert_eq!(status_of(w.train(&w.ben, (QUESTION, &id), open).await), 404);
        let review = ("execution_decision", id.as_str());
        assert_eq!(status_of(w.train(&w.ann, review, own).await), 404);
        assert_eq!(status_of(w.train(&w.ann, ("review", &id), own).await), 400);

        let id = answered(&w, open).await;
        assert_eq!(
            status_of(w.train(&w.viewer(), (QUESTION, &id), open).await),
            403
        );
        let made = w.train(&w.ann, (QUESTION, &id), open).await.unwrap();
        let example = made["id"].as_str().unwrap();
        assert_eq!(status_of(w.note(&w.ben, example, "Mine").await), 403);
        assert_eq!(status_of(w.untrain(&w.ben, example).await), 403);
        let changed = w.note(&w.ann, example, "Better").await.unwrap();
        assert_eq!(changed["notes"], "Better");
        assert_eq!(changed["notesHistory"][0]["body"], "Because");
        let same = w.note(&w.ann, example, "Better").await.unwrap();
        assert_eq!(same["notesHistory"].as_array().unwrap().len(), 1);
        let long = "x".repeat(LONGEST_NOTES + 1);
        assert_eq!(status_of(w.note(&w.ann, example, &long).await), 400);
        assert_eq!(
            w.untrain(&w.ann, example).await.unwrap(),
            StatusCode::NO_CONTENT
        );
        assert_eq!(status_of(w.untrain(&w.ann, example).await), 404);
    }

    #[tokio::test]
    async fn an_open_approval_is_kept_without_an_outcome() {
        let w = World::new().await;
        let task = w.task("Open", "todo", &w.ann, false).await;
        let id = w.approval(Some(task)).await;
        let about = SourceBody {
            source_kind: "approval".to_owned(),
            source_id: id.parse().unwrap(),
            issue_id: task,
        };
        let (state, cid) = (State(w.state.clone()), Path(w.company.to_string()));
        let shown = preview(state, w.ann.clone(), cid, Ok(Json(about)))
            .await
            .unwrap();
        assert_eq!(shown["decisionOutcome"], Value::Null);
        assert!(w.trained(&w.ann, json!({})).await.is_empty());
        let made = w.train(&w.ann, ("approval", &id), task).await.unwrap();
        let payload = &made["snapshot"]["decision"]["payload"];
        assert_eq!(payload["payload"]["title"], "Pay");
        let feed = w.view(&w.ann, "all").await;
        assert_eq!(feed["items"][0]["trainingExampleId"], made["id"]);
        let feed = w.view(&w.ben, "all").await;
        assert_eq!(feed["items"][0]["trainingExampleId"], Value::Null);

        // It is about another, private task as well from now on.
        let own = w.task("Own", "todo", &w.ann, true).await;
        w.run(
            "INSERT INTO issue_approvals (issue_id, approval_id, company_id, created_at) \
             VALUES (?, ?, ?, ?)",
            &[&own.to_string(), &id, &w.company.to_string(), &before(0)],
        )
        .await;
        assert!(w.trained(&w.ben, json!({})).await.is_empty());
        assert_eq!(w.trained(&w.ann, json!({})).await.len(), 1);
    }
}
