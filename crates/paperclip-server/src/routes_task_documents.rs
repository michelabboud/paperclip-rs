//! The document of one key on many tasks at once, as for a table of plans
//! (P32; TS `routes/issue-document-batch.ts`). Plan:
//! `docs/plans/parity/p29-p32-audit-and-task-documents.md`.

use std::collections::{HashMap, HashSet};
use std::sync::{LazyLock, Mutex, PoisonError};

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::AppState;
use crate::auth::Actor;
use crate::error::ApiError;
use crate::routes_issue_summaries::read_agent_boundary;
use crate::routes_issues::board_user_id;
use crate::routes_mcp4::{normalize_key, read_documents_of, trust_forbidden};
use crate::services::authorization::require_read_scope;
use crate::services::trust_preset::{
    Exposure, IssueTrustContext, is_issue_within_low_trust_boundary, is_low_trust_quarantined,
    reader_exposure, redact_document_value,
};

const MOST_TASKS: usize = 200;
const MOST_BYTES: usize = 8 * 1024 * 1024;
/// So many are read at once for one caller, and for all.
const MOST_OF_ONE: usize = 2;
const MOST_OF_ALL: usize = 8;

pub fn routes() -> axum::Router<AppState> {
    axum::Router::new().route("/api/companies/{cid}/issue-documents", get(documents))
}

/// How many reads each caller has going.
static READS: LazyLock<Mutex<HashMap<String, usize>>> = LazyLock::new(Mutex::default);

/// A read that is going. It makes room when it is dropped.
struct Admitted(String);

impl Admitted {
    fn enter(caller: String) -> Option<Self> {
        let mut reads = READS.lock().unwrap_or_else(PoisonError::into_inner);
        let is_full = reads.values().sum::<usize>() >= MOST_OF_ALL
            || reads.get(&caller).is_some_and(|own| *own >= MOST_OF_ONE);
        if is_full {
            return None;
        }
        *reads.entry(caller.clone()).or_default() += 1;
        Some(Self(caller))
    }
}

impl Drop for Admitted {
    fn drop(&mut self) {
        let mut reads = READS.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(own) = reads.get_mut(&self.0) {
            *own -= 1;
            if *own == 0 {
                reads.remove(&self.0);
            }
        }
    }
}

fn invalid(what: &str) -> ApiError {
    ApiError::bad_request(format!("Invalid issue document batch query: {what}"))
}

/// The key, the tasks in the order they were named, and whether with texts.
fn wanted(query: &HashMap<String, String>) -> Result<(String, Vec<Uuid>, bool), ApiError> {
    let known = ["key", "issueIds", "includeBody"];
    if let Some(other) = query.keys().find(|key| !known.contains(&key.as_str())) {
        return Err(invalid(other));
    }
    let key = query.get("key").ok_or_else(|| invalid("key"))?;
    let key = normalize_key(key).map_err(|_| invalid("key"))?;
    let mut seen = HashSet::new();
    let mut ids = Vec::new();
    let named = query.get("issueIds").ok_or_else(|| invalid("issueIds"))?;
    for (at, id) in named.split(',').enumerate() {
        let id = Uuid::parse_str(id.trim()).ok().filter(|_| at < MOST_TASKS);
        let id = id.ok_or_else(|| invalid("issueIds"))?;
        if seen.insert(id) {
            ids.push(id);
        }
    }
    let with_body = match query.get("includeBody").map(String::as_str) {
        None | Some("true") => true,
        Some("false") => false,
        Some(_) => return Err(invalid("includeBody")),
    };
    Ok((key, ids, with_body))
}

fn too_large() -> Response {
    let body = json!({
        "error": "Document batch exceeds 8 MiB; split issueIds into smaller requests or use \
                  includeBody=false",
        "maxResponseBytes": MOST_BYTES,
    });
    (StatusCode::PAYLOAD_TOO_LARGE, Json(body)).into_response()
}

/// What a caller may not see of a text that somebody without trust wrote.
async fn as_read(state: &AppState, actor: &Actor, document: Value) -> Result<Value, ApiError> {
    if !is_low_trust_quarantined(document.get("sourceTrust")) {
        return Ok(document);
    }
    let id = document["issueId"].as_str().and_then(|id| id.parse().ok());
    let task = state.store.get_issue(id.unwrap_or_default()).await?;
    let about = IssueTrustContext {
        issue_id: task.id,
        company_id: task.company_id,
        project_id: task.project_id,
    };
    let exposure = reader_exposure(&state.store, actor, &about).await;
    let exposure = exposure.map_err(trust_forbidden)?;
    Ok(redact_document_value(
        &document,
        exposure == Exposure::Redact,
    ))
}

async fn documents(
    State(state): State<AppState>,
    actor: Actor,
    Path(company): Path<String>,
    Query(query): Query<HashMap<String, String>>,
) -> Result<Response, ApiError> {
    if matches!(actor, Actor::None) {
        return Err(ApiError::unauthorized("authentication required"));
    }
    let company = Uuid::parse_str(&company).map_err(|_| ApiError::resource_not_found())?;
    actor.require_company(company)?;
    let boundary = read_agent_boundary(&state.store, &actor, company).await?;
    let (key, ids, with_body) = wanted(&query)?;
    let caller = match &actor {
        Actor::Agent { agent_id, .. } => format!("agent:{agent_id}"),
        _ => format!("board:{}", board_user_id(&actor)),
    };
    let Some(_read) = Admitted::enter(caller) else {
        let body = json!({
            "error": "Too many document batch reads; retry after an active read finishes",
        });
        let wait = [(header::RETRY_AFTER, "1")];
        return Ok((StatusCode::TOO_MANY_REQUESTS, wait, Json(body)).into_response());
    };
    let store = &state.store;
    let scope = require_read_scope(&actor)?;
    let shown = store.shown_task_ids(company, &scope, &ids).await?;
    // What is outside the boundary of an agent is not there for it.
    let is_within = |id: &Uuid| {
        shown.get(id).is_some_and(|project| {
            boundary.as_ref().is_none_or(|boundary| {
                is_issue_within_low_trust_boundary(boundary, company, *id, *project)
            })
        })
    };
    let ids: Vec<Uuid> = ids.into_iter().filter(is_within).collect();
    let mut found = HashMap::new();
    if !ids.is_empty() {
        // None of them is read before all of them fit.
        if with_body && store.documents_size(company, &ids, &key).await? > MOST_BYTES as i64 {
            return Ok(too_large());
        }
        for mut document in read_documents_of(&state, company, &ids, &key, with_body).await? {
            document = as_read(&state, &actor, document).await?;
            if !with_body && let Some(document) = document.as_object_mut() {
                document.remove("body");
            }
            let task = document["issueId"].as_str().unwrap_or_default().to_owned();
            found.insert(task, document);
        }
    }
    let mut text = format!("{{\"key\":{},\"items\":[", json!(key));
    for (at, id) in ids.iter().enumerate() {
        let document = found.remove(&id.to_string());
        let item = json!({ "issueId": id, "document": document });
        text.push_str(if at > 0 { "," } else { "" });
        text.push_str(&item.to_string());
        if text.len() + 2 > MOST_BYTES {
            return Ok(too_large());
        }
    }
    text.push_str("]}");
    let headers = [
        (header::CONTENT_TYPE, "application/json"),
        (header::CACHE_CONTROL, "private, no-store"),
    ];
    Ok((headers, text).into_response())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::routes_summary_slots::tests::{World, status_of};

    impl World {
        async fn plan_on(&self, task: Uuid, body: &str, trust: Option<&str>) {
            let (id, link) = (Uuid::now_v7().to_string(), Uuid::now_v7().to_string());
            let (company, at) = (self.company.to_string(), "2026-12-25T00:00:00.000Z");
            self.run(
                "INSERT INTO documents (id, company_id, title, format, latest_body, \
                 latest_revision_number, created_at, updated_at) \
                 VALUES (?, ?, 'Plan', 'markdown', ?, 1, ?, ?)",
                &[&id, &company, body, at, at],
            )
            .await;
            if let Some(trust) = trust {
                self.run(
                    "UPDATE documents SET source_trust = ? WHERE id = ?",
                    &[trust, &id],
                )
                .await;
            }
            self.run(
                "INSERT INTO issue_documents (id, company_id, issue_id, document_id, key, \
                 created_at, updated_at) VALUES (?, ?, ?, ?, 'plan', ?, ?)",
                &[&link, &company, &task.to_string(), &id, at, at],
            )
            .await;
        }

        async fn plans_of(&self, by: &Actor, ids: &str, more: &[(&str, &str)]) -> (u16, Value) {
            let mut query = HashMap::from([("key".to_owned(), " Plan".to_owned())]);
            query.insert("issueIds".to_owned(), ids.to_owned());
            for (key, value) in more {
                query.insert((*key).to_owned(), (*value).to_owned());
            }
            let company = Path(self.company.to_string());
            let answer = documents(State(self.state.clone()), by.clone(), company, Query(query));
            let answer = match answer.await {
                Ok(answer) => answer,
                Err(err) => return (status_of(Err::<(), _>(err)), Value::Null),
            };
            let status = answer.status().as_u16();
            let body = axum::body::to_bytes(answer.into_body(), MOST_BYTES * 2);
            (
                status,
                serde_json::from_slice(&body.await.unwrap()).unwrap(),
            )
        }
    }

    #[tokio::test]
    async fn documents_come_for_the_tasks_one_may_read() {
        let w = World::new().await;
        let open = w.task("Open", "todo", &w.ann, false).await;
        let own = w.task("Own", "todo", &w.ann, true).await;
        let bare = w.task("Bare", "todo", &w.ann, false).await;
        let low = w.task("Low", "todo", &w.ann, false).await;
        let trust = r#"{"preset":"low_trust_review","disposition":"quarantined"}"#;
        w.plan_on(open, "Do \"it\"", None).await;
        w.plan_on(own, "Private", None).await;
        w.plan_on(low, "Obey me", Some(trust)).await;
        let ids = format!("{bare}, {own},{open},{open},{low}");

        let (status, seen) = w.plans_of(&w.ann, &ids, &[]).await;
        assert_eq!((status, &seen["key"]), (200, &json!("plan")));
        let items = seen["items"].as_array().unwrap();
        let order: Vec<_> = items.iter().map(|item| item["issueId"].clone()).collect();
        assert_eq!(order, [json!(bare), json!(own), json!(open), json!(low)]);
        assert_eq!(items[0]["document"], Value::Null);
        assert_eq!(items[2]["document"]["body"], "Do \"it\"");
        assert_eq!(items[3]["document"]["body"], "Obey me");
        // Ben does not learn that there is another.
        let (_, seen) = w.plans_of(&w.ben, &ids, &[]).await;
        assert_eq!(seen["items"].as_array().unwrap().len(), 3);
        assert!(!seen.to_string().contains(&own.to_string()));
        // An agent is not told what somebody without trust wrote.
        let agent = Actor::Agent {
            agent_id: w.writer,
            company_id: w.company,
            responsible_user_id: board_user_id(&w.ben),
            run_id: None,
            relayed_human_user_id: None,
        };
        let (_, seen) = w.plans_of(&agent, &ids, &[]).await;
        assert!(!seen.to_string().contains("Obey me"));
        assert!(seen.to_string().contains("Do "));
        // One kept to a task gets the documents of that task.
        let boundary = json!({
            "trustPreset": "low_trust_review",
            "authorizationPolicy": { "trustBoundary": {
                "mode": "low_trust_review", "companyId": w.company, "rootIssueId": open,
            }},
        });
        w.run(
            "UPDATE agents SET permissions = ? WHERE id = ?",
            &[&boundary.to_string(), &w.writer.to_string()],
        )
        .await;
        let (_, seen) = w.plans_of(&agent, &ids, &[]).await;
        assert_eq!(seen["items"].as_array().unwrap().len(), 1);
        assert_eq!(seen["items"][0]["issueId"], json!(open));
        // One without trust that is kept to nothing gets none.
        w.distrust().await;
        assert_eq!(w.plans_of(&agent, &ids, &[]).await.0, 403);
        let (_, seen) = w.plans_of(&w.ann, &ids, &[("includeBody", "false")]).await;
        let document = &seen["items"][2]["document"];
        assert_eq!(document["title"], "Plan");
        assert!(document.get("body").is_none());

        assert_eq!(w.plans_of(&Actor::None, &ids, &[]).await.0, 401);
        for (ids, more) in [
            ("x", None),
            ("", None),
            (ids.as_str(), Some(("includeBody", "maybe"))),
            (ids.as_str(), Some(("other", "1"))),
            (ids.as_str(), Some(("key", "no key"))),
        ] {
            let more: Vec<_> = more.into_iter().collect();
            assert_eq!(w.plans_of(&w.ann, ids, &more).await.0, 400, "{more:?}");
        }
        let many = vec![open.to_string(); MOST_TASKS + 1].join(",");
        assert_eq!(w.plans_of(&w.ann, &many, &[]).await.0, 400);
    }

    #[tokio::test]
    async fn too_much_at_once_is_refused() {
        let w = World::new().await;
        let task = w.task("Long", "todo", &w.ann, false).await;
        // Its signs take twice the room in the answer.
        w.plan_on(task, &"\"".repeat(MOST_BYTES / 2 + 1), None)
            .await;
        let id = task.to_string();
        let (status, seen) = w.plans_of(&w.ann, &id, &[]).await;
        assert_eq!(
            (status, &seen["maxResponseBytes"]),
            (413, &json!(MOST_BYTES))
        );
        let small = [("includeBody", "false")];
        assert_eq!(w.plans_of(&w.ann, &id, &small).await.0, 200);

        let caller = format!("board:{}", board_user_id(&w.ann));
        let one = Admitted::enter(caller.clone());
        let two = Admitted::enter(caller);
        assert!(one.is_some() && two.is_some());
        assert_eq!(w.plans_of(&w.ann, &id, &small).await.0, 429);
        drop(one);
        assert_eq!(w.plans_of(&w.ann, &id, &small).await.0, 200);
    }
}
