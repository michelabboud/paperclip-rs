//! What agents say about their work: what hinders them and what could be
//! better (P95; TS `routes/agent-commentary.ts`). Plan:
//! `docs/plans/parity/p95-agent-commentary.md`.

use std::collections::HashMap;

use axum::Json;
use axum::extract::{DefaultBodyLimit, Path, Query, State};
use axum::http::StatusCode;
use axum::routing::get;
use paperclip_db::agent_commentary::{CommentaryFilter, Filed, NewCommentary};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::AppState;
use crate::auth::Actor;
use crate::error::ApiError;
use crate::routes_access::assert_company_permission;
use crate::services::agent_files::to_the_end;
use crate::services::authorization::require_read_scope;
use crate::services::run_secrets;

const RIGHT: &str = "commentary:view";
const KINDS: [&str; 2] = ["complaint", "suggestion"];
/// As long as a document of a task may be.
const LONGEST_BODY: usize = 524_288;
const LONGEST_KEY: usize = 240;
const LONGEST_SEARCH: usize = 200;
/// The longest text can take several bytes for each of its characters.
const LARGEST_REQUEST: usize = 10 * 1024 * 1024;
const USUAL_PAGE: i64 = 50;
const LONGEST_PAGE: i64 = 100;
const LAST_OFFSET: i64 = 100_000;
const NO_RUN: &str = "Feedback requires an authenticated agent run";

type Said = HashMap<String, String>;

pub fn routes() -> axum::Router<AppState> {
    axum::Router::new()
        .route(
            "/api/companies/{cid}/agent-commentary",
            get(list).post(submit),
        )
        .route("/api/companies/{cid}/agent-commentary/{id}", get(read))
        .layer(DefaultBodyLimit::max(LARGEST_REQUEST))
}

fn company_in(id: &str, actor: &Actor) -> Result<Uuid, ApiError> {
    let company = Uuid::parse_str(id).map_err(|_| ApiError::resource_not_found())?;
    actor.require_company(company)?;
    Ok(company)
}

/// As the script of the skill counts.
fn length(text: &str) -> usize {
    text.encode_utf16().count()
}

/// The kind, the text and the key of a request.
fn sent(body: &Value) -> Option<(&str, &str, &str)> {
    let fields = body.as_object()?;
    if fields.len() != 3 {
        return None;
    }
    let said = |name: &str| fields.get(name)?.as_str();
    let (kind, text) = (said("kind")?, said("body")?);
    let key = said("idempotencyKey")?.trim();
    let fits = KINDS.contains(&kind)
        && !text.trim().is_empty()
        && length(text) <= LONGEST_BODY
        && (1..=LONGEST_KEY).contains(&length(key));
    fits.then_some((kind, text, key))
}

async fn submit(
    State(state): State<AppState>,
    actor: Actor,
    Path(company): Path<String>,
    Json(body): Json<Value>,
) -> Result<(StatusCode, Json<Value>), ApiError> {
    let company = company_in(&company, &actor)?;
    let Actor::Agent {
        agent_id,
        run_id: Some(run),
        ..
    } = actor
    else {
        return Err(ApiError::forbidden(NO_RUN));
    };
    // Else it could be saved and nobody be told of it.
    to_the_end(async move { file(&state, (company, agent_id, run), &body).await }).await
}

async fn file(
    state: &AppState,
    (company, agent, run): (Uuid, Uuid, Uuid),
    body: &Value,
) -> Result<(StatusCode, Json<Value>), ApiError> {
    let Some((kind, text, key)) = sent(body) else {
        return Err(ApiError::bad_request(format!(
            "Feedback requires a kind, nonempty body of at most {LONGEST_BODY} characters, and a \
             retry key of at most {LONGEST_KEY} characters; no other fields are accepted"
        )));
    };
    let digest = Sha256::digest(json!([kind, text]).to_string().as_bytes());
    let hash: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
    // Else a secret could be shown to all who read here.
    let Some(shown) = run_secrets::hide(run, text) else {
        tracing::warn!(%run, "what an agent said is not kept, as the secrets of its run are not known");
        return Err(not_stored());
    };
    let new = NewCommentary {
        company,
        agent,
        run,
        kind,
        body: &shown,
        key,
        hash: &hash,
    };
    match state.store.file_commentary(new).await {
        Ok(Filed::There(receipt)) => {
            if receipt["replayed"] == json!(true) {
                return Ok((StatusCode::OK, Json(receipt)));
            }
            state.log_bell.ring(company);
            Ok((StatusCode::CREATED, Json(receipt)))
        }
        Ok(Filed::NotNow) => Err(ApiError::forbidden(
            "The agent run is no longer authorized to submit feedback",
        )),
        Ok(Filed::OtherText) => Err(ApiError::conflict(
            "Feedback retry key was already used with different content",
        )),
        Err(error) => {
            tracing::warn!(%run, %error, "could not keep what an agent said about its work");
            Err(not_stored())
        }
    }
}

fn not_stored() -> ApiError {
    ApiError::detailed(
        StatusCode::SERVICE_UNAVAILABLE,
        "Feedback could not be stored. Continue the primary task without retrying.",
        "commentary_not_stored",
        json!({}),
    )
}

fn invalid(what: &str) -> ApiError {
    ApiError::bad_request(format!("Invalid agent commentary filters: {what}"))
}

fn wanted(query: &Said) -> Result<CommentaryFilter, ApiError> {
    let number = |name: &str, usual: i64, least: i64, most: i64| match query.get(name) {
        None => Ok(usual),
        Some(said) => {
            let number = said.trim().parse().ok();
            let number = number.filter(|number| (least..=most).contains(number));
            number.ok_or_else(|| invalid(name))
        }
    };
    let agent = query.get("agentId").map(|id| Uuid::parse_str(id));
    let kind = query.get("kind").cloned();
    if kind.as_deref().is_some_and(|kind| !KINDS.contains(&kind)) {
        return Err(invalid("kind"));
    }
    let words = query.get("q").map(|words| words.trim().to_owned());
    let words = words.filter(|words| !words.is_empty());
    if words
        .as_deref()
        .is_some_and(|words| length(words) > LONGEST_SEARCH)
    {
        return Err(invalid("q"));
    }
    Ok(CommentaryFilter {
        agent: agent.transpose().map_err(|_| invalid("agentId"))?,
        kind,
        words,
        limit: number("limit", USUAL_PAGE, 1, LONGEST_PAGE)?,
        offset: number("offset", 0, 0, LAST_OFFSET)?,
    })
}

/// Whose entries somebody may read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Whose {
    All,
    /// Of this agent.
    Own(Uuid),
}

async fn whose(state: &AppState, actor: &Actor, company: Uuid) -> Result<Whose, ApiError> {
    match assert_company_permission(state, actor, company, RIGHT).await {
        Ok(()) => Ok(Whose::All),
        Err(err) if err.status() != StatusCode::FORBIDDEN => Err(err),
        Err(_) => match actor {
            Actor::Agent { agent_id, .. } => Ok(Whose::Own(*agent_id)),
            _ => Err(ApiError::forbidden(format!("Missing permission: {RIGHT}"))),
        },
    }
}

/// Tell an agent who can read it instead.
async fn only_own(state: &AppState, company: Uuid) -> ApiError {
    let company = match state.store.get_company(company).await {
        Ok(company) => company,
        Err(err) => return err.into(),
    };
    let remediation = format!(
        "Agents read only their own commentary unless granted {RIGHT}. People with commentary \
         access can read it on the Commentary page; give them this link: \
         [Commentary](/{}/activity/commentary).",
        company.issue_prefix
    );
    ApiError::detailed(
        StatusCode::FORBIDDEN,
        "Board access required",
        "commentary_own_only",
        json!({ "remediation": remediation }),
    )
}

async fn list(
    State(state): State<AppState>,
    actor: Actor,
    Path(company): Path<String>,
    Query(query): Query<Said>,
) -> Result<Json<Value>, ApiError> {
    let company = company_in(&company, &actor)?;
    let filter = wanted(&query)?;
    if let Whose::Own(agent) = whose(&state, &actor, company).await?
        && filter.agent != Some(agent)
    {
        return Err(only_own(&state, company).await);
    }
    let scope = require_read_scope(&actor)?;
    let page = state.store.commentary_page(company, &filter, &scope);
    let (items, total) = page.await?;
    Ok(Json(json!({
        "items": items, "total": total, "limit": filter.limit, "offset": filter.offset,
    })))
}

async fn read(
    State(state): State<AppState>,
    actor: Actor,
    Path((company, id)): Path<(String, String)>,
) -> Result<Json<Value>, ApiError> {
    let company = company_in(&company, &actor)?;
    let whose = whose(&state, &actor, company).await?;
    let scope = require_read_scope(&actor)?;
    let entry = match Uuid::parse_str(&id) {
        Ok(id) => state.store.commentary_entry(company, id, &scope).await?,
        Err(_) => None,
    };
    if let Whose::Own(agent) = whose {
        let by = entry.as_ref().map(|entry| &entry["agent"]["id"]);
        if by != Some(&json!(agent)) {
            return Err(only_own(&state, company).await);
        }
    }
    entry
        .map(Json)
        .ok_or_else(|| ApiError::not_found("Commentary not found"))
}

#[cfg(test)]
mod tests {
    use paperclip_domain::AgentRole;

    use super::*;
    use crate::routes_issues::board_user_id;
    use crate::routes_secrets::{agent_me_secret_value, create_agent_proposal};
    use crate::routes_summary_slots::tests::{World, id_in, status_of};
    use crate::services::run_secrets::Kept;
    use crate::services::secrets::global_provider;

    impl World {
        /// The first agent in a run of its own, for this person.
        async fn in_a_run(&self, on: Option<Uuid>, by: &Actor) -> (Actor, String, Kept) {
            let run = self.failed_run(self.writer, on).await;
            let person = board_user_id(by);
            self.run(
                "UPDATE heartbeat_runs SET status = 'running', invocation_source = 'timer', \
                   responsible_user_id = ? WHERE id = ?",
                &[&person, &run],
            )
            .await;
            let agent = Actor::Agent {
                agent_id: self.writer,
                company_id: self.company,
                responsible_user_id: person,
                run_id: Some(run.parse().unwrap()),
                relayed_human_user_id: None,
            };
            let kept = run_secrets::keep(run.parse().unwrap(), Vec::new());
            (agent, run, kept)
        }

        async fn gives_feedback(&self, by: &Actor, body: Value) -> Result<(u16, Value), ApiError> {
            let (state, at) = (State(self.state.clone()), Path(self.company.to_string()));
            let (status, told) = submit(state, by.clone(), at, Json(body)).await?;
            Ok((status.as_u16(), told.0))
        }

        async fn finds_feedback(
            &self,
            by: &Actor,
            query: &[(&str, &str)],
        ) -> Result<Value, ApiError> {
            let query = query.iter().map(|(key, value)| (*key, *value));
            let query = query.map(|(key, value)| (key.to_owned(), value.to_owned()));
            let (state, at) = (State(self.state.clone()), Path(self.company.to_string()));
            let shown = list(state, by.clone(), at, Query(query.collect())).await?;
            Ok(shown.0)
        }

        async fn reads_feedback(&self, by: &Actor, id: &Value) -> Result<Value, ApiError> {
            let at = (self.company.to_string(), id_in(id).to_string());
            let shown = read(State(self.state.clone()), by.clone(), Path(at)).await?;
            Ok(shown.0)
        }
    }

    fn feedback(key: &str, text: &str) -> Value {
        json!({ "kind": "complaint", "body": text, "idempotencyKey": key })
    }

    #[test]
    fn a_request_has_three_fields_that_fit() {
        let good = feedback(" one ", "WHY 😭\n\nThis tool again.");
        let (_, text, key) = sent(&good).unwrap();
        assert_eq!((text, key), ("WHY 😭\n\nThis tool again.", "one"));
        // Two units each, as JavaScript counts them.
        let most = "🙂".repeat(LONGEST_BODY / 2);
        assert!(sent(&feedback("one", &most)).is_some());
        assert!(sent(&feedback("one", &format!("{most}x"))).is_none());
        for (name, value) in [
            ("body", json!(" \n\t")),
            ("body", json!(1)),
            ("kind", json!("other")),
            ("idempotencyKey", json!(" ")),
            ("idempotencyKey", json!("x".repeat(241))),
            ("agentId", json!("spoof")),
        ] {
            let mut bad = good.clone();
            bad[name] = value;
            assert!(sent(&bad).is_none(), "{bad}");
        }
        assert!(sent(&json!([])).is_none());
    }

    #[tokio::test]
    async fn an_agent_says_something_once_and_without_its_secrets() {
        let w = World::new().await;
        let task = w.task("Open", "in_progress", &w.ann, false).await;
        let (agent, run, kept) = w.in_a_run(Some(task), &w.ann).await;
        run_secrets::add(run.parse().unwrap(), "plum-tree-42").unwrap();
        let said = feedback("one", "Plum-tree-42 is not plum-tree-42.");
        let (status, told) = w.gives_feedback(&agent, said.clone()).await.unwrap();
        assert_eq!((status, &told["replayed"]), (201, &json!(false)));
        let (status, again) = w.gives_feedback(&agent, said).await.unwrap();
        assert_eq!((status, &again["replayed"]), (200, &json!(true)));
        assert_eq!(again["id"], told["id"]);
        let other = w.gives_feedback(&agent, feedback("one", "Else.")).await;
        assert_eq!(other.unwrap_err().status().as_u16(), 409);

        let one = w.reads_feedback(&w.ben, &told["id"]).await.unwrap();
        assert_eq!(one["body"], "Plum-tree-42 is not ***REDACTED***.");
        assert_eq!(one["task"]["title"], "Open");
        assert_eq!(one["runId"], json!(run));
        let log: String = sqlx::query_scalar(
            "SELECT details FROM activity_log WHERE action = 'agent.commentary_submitted'",
        )
        .fetch_one(w.state.store.pool())
        .await
        .unwrap();
        assert_eq!(log, r#"{"kind":"complaint"}"#);
        // This server knows no longer what must not be shown.
        drop(kept);
        let late = w.gives_feedback(&agent, feedback("two", "Hm.")).await;
        assert_eq!(status_of(late), 503);
    }

    #[tokio::test]
    async fn what_an_agent_fetches_or_proposes_is_not_shown() {
        let w = World::new().await;
        let task = w.task("Open", "in_progress", &w.ann, false).await;
        let (agent, _, _kept) = w.in_a_run(Some(task), &w.ann).await;
        let provider = global_provider(&w.state.config).unwrap();
        let company = w.company.to_string();
        let sealed = provider.encrypt(&company, "pear-tree-7").unwrap();
        let secret = w.state.store.create_secret_wide(paperclip_db::NewSecret {
            company_id: w.company,
            name: "KEY".to_owned(),
            key: Some("KEY".to_owned()),
            scope: "company".to_owned(),
            ciphertext: sealed,
            created_by_user_id: None,
            provider: Some("local_encrypted".to_owned()),
            description: None,
            external_ref: None,
            provider_config_id: None,
            owner_user_id: None,
            user_secret_definition_id: None,
            owner_agent_id: None,
            owner_project_id: None,
            owner_plugin_id: None,
            value_sha256: String::new(),
            fingerprint_sha256: String::new(),
        });
        let secret = secret.await.unwrap().id.to_string();
        w.run(
            "INSERT INTO company_secret_bindings (id, company_id, secret_id, target_type, \
               target_id, config_path, created_at, updated_at) \
             VALUES ('b', ?, ?, 'agent', ?, 'access.KEY', '2026-01-01', '2026-01-01')",
            &[&company, &secret, &w.writer.to_string()],
        )
        .await;
        let state = || State(w.state.clone());
        let fetched = agent_me_secret_value(state(), agent.clone(), Path("KEY".to_owned()));
        assert_eq!(fetched.await.unwrap().status(), StatusCode::OK);
        let proposal = json!({
            "kind": "secret", "name": "other", "justification": "Found it", "value": "fig-tree-9",
        });
        let made = create_agent_proposal(state(), agent.clone(), Json(proposal)).await;
        assert_eq!(made.unwrap().status(), StatusCode::CREATED);
        let said = feedback("one", "Neither pear-tree-7 nor fig-tree-9 works.");
        let told = w.gives_feedback(&agent, said).await.unwrap().1;
        let one = w.reads_feedback(&w.ann, &told["id"]).await.unwrap();
        assert_eq!(
            one["body"],
            "Neither ***REDACTED*** nor ***REDACTED*** works."
        );
    }

    #[tokio::test]
    async fn only_a_run_that_works_says_something() {
        let w = World::new().await;
        let task = w.task("Open", "in_progress", &w.ann, false).await;
        let (agent, run, _kept) = w.in_a_run(Some(task), &w.ann).await;
        let refused = |answer: Result<(u16, Value), ApiError>| status_of(answer) == 403;
        assert!(refused(
            w.gives_feedback(&w.ann, feedback("a", "Hm.")).await
        ));
        let mut without = agent.clone();
        if let Actor::Agent { run_id, .. } = &mut without {
            *run_id = None;
        }
        assert!(refused(
            w.gives_feedback(&without, feedback("a", "Hm.")).await
        ));
        let empty = w.gives_feedback(&agent, feedback("a", " ")).await;
        assert_eq!(status_of(empty), 400);
        // Another run has the task.
        let next = w.failed_run(w.writer, Some(task)).await;
        w.run("UPDATE issues SET execution_run_id = ?", &[&next])
            .await;
        assert!(refused(
            w.gives_feedback(&agent, feedback("a", "Hm.")).await
        ));
        w.run("UPDATE issues SET execution_run_id = ?", &[&run])
            .await;
        assert!(w.gives_feedback(&agent, feedback("a", "Hm.")).await.is_ok());
        w.run("UPDATE heartbeat_runs SET status = 'cancelled'", &[])
            .await;
        // Also not the same again.
        assert!(refused(
            w.gives_feedback(&agent, feedback("a", "Hm.")).await
        ));
    }

    #[tokio::test]
    async fn everybody_reads_of_what_they_may_see() {
        let w = World::new().await;
        let open = w.task("Open", "in_progress", &w.ann, false).await;
        let own = w.task("Own", "in_progress", &w.ann, true).await;
        let mut ids = Vec::new();
        for (key, on) in [("open", Some(open)), ("own", Some(own)), ("none", None)] {
            let (agent, _, _kept) = w.in_a_run(on, &w.ann).await;
            let said = feedback(key, &format!("100% {key} Ärger"));
            ids.push(w.gives_feedback(&agent, said).await.unwrap().1["id"].clone());
        }
        let total = |page: Result<Value, ApiError>| page.unwrap()["total"].clone();
        assert_eq!(total(w.finds_feedback(&w.ann, &[]).await), 3);
        // A private task, and the timer of an agent that works for Ann.
        assert_eq!(total(w.finds_feedback(&w.ben, &[]).await), 1);
        w.run(
            "UPDATE company_memberships SET membership_role = 'viewer' WHERE principal_id = ?",
            &[&board_user_id(&w.ben)],
        )
        .await;
        assert_eq!(total(w.finds_feedback(&w.ben, &[]).await), 1);
        // The log says no more.
        let logged = async |by: &Actor| {
            let scope = require_read_scope(by).unwrap();
            let log = w.state.store.list_activity(w.company, &scope, 50).await;
            let log = log.unwrap();
            log.iter()
                .filter(|one| ids.contains(&one["entityId"]))
                .count()
        };
        assert_eq!((logged(&w.ann).await, logged(&w.ben).await), (3, 1));
        for id in &ids[1..] {
            assert_eq!(status_of(w.reads_feedback(&w.ben, id).await), 404);
        }
        let page = w
            .finds_feedback(&w.ann, &[("limit", "1"), ("offset", "1")])
            .await;
        let page = page.unwrap();
        assert_eq!(page["items"].as_array().unwrap().len(), 1);
        assert_eq!((&page["total"], &page["offset"]), (&json!(3), &json!(1)));
        assert_eq!(
            total(w.finds_feedback(&w.ann, &[("q", " 100% O")]).await),
            2
        );
        assert_eq!(total(w.finds_feedback(&w.ann, &[("q", "Ärger")]).await), 3);
        assert_eq!(total(w.finds_feedback(&w.ann, &[("q", "1_0")]).await), 0);
        assert_eq!(
            total(w.finds_feedback(&w.ann, &[("kind", "suggestion")]).await),
            0
        );
        for bad in [
            ("limit", "0"),
            ("offset", "-1"),
            ("kind", "x"),
            ("agentId", "x"),
        ] {
            assert_eq!(
                status_of(w.finds_feedback(&w.ann, &[bad]).await),
                400,
                "{bad:?}"
            );
        }
        // Without its task nobody reads it any more.
        w.run("DELETE FROM issues WHERE id = ?", &[&own.to_string()])
            .await;
        assert_eq!(total(w.finds_feedback(&w.ann, &[]).await), 2);
        assert_eq!(status_of(w.reads_feedback(&w.ann, &ids[1]).await), 404);
        assert_eq!(logged(&w.ann).await, 2);
    }

    #[tokio::test]
    async fn an_agent_reads_its_own_and_with_the_right_all() {
        let w = World::new().await;
        let task = w.task("Open", "in_progress", &w.ann, false).await;
        let (agent, _, _kept) = w.in_a_run(Some(task), &w.ann).await;
        let told = w
            .gives_feedback(&agent, feedback("one", "Hm."))
            .await
            .unwrap()
            .1;
        let kind = "claude_local".parse().unwrap();
        let plain = json!({});
        let other = w.state.store.create_agent(
            w.company,
            "Other",
            AgentRole::General,
            &kind,
            &plain,
            None,
            false,
        );
        let other = Actor::Agent {
            agent_id: other.await.unwrap().id,
            company_id: w.company,
            responsible_user_id: board_user_id(&w.ann),
            run_id: None,
            relayed_human_user_id: None,
        };
        let writer = w.writer.to_string();
        let of_writer = [("agentId", writer.as_str())];
        assert_eq!(status_of(w.finds_feedback(&agent, &[]).await), 403);
        assert_eq!(
            w.finds_feedback(&agent, &of_writer).await.unwrap()["total"],
            1
        );
        assert!(w.reads_feedback(&agent, &told["id"]).await.is_ok());
        let refused = w.finds_feedback(&other, &of_writer).await.unwrap_err();
        assert_eq!(refused.status().as_u16(), 403);
        // It is not told whether there is one.
        for id in [told["id"].clone(), json!(Uuid::now_v7())] {
            assert_eq!(status_of(w.reads_feedback(&other, &id).await), 403);
        }
        let Actor::Agent { agent_id, .. } = &other else {
            unreachable!()
        };
        w.run(
            "INSERT INTO principal_permission_grants (id, company_id, principal_type, \
               principal_id, permission_key, created_at, updated_at) \
             VALUES ('g', ?, 'agent', ?, 'commentary:view', '2026-01-01', '2026-01-01')",
            &[&w.company.to_string(), &agent_id.to_string()],
        )
        .await;
        assert_eq!(w.finds_feedback(&other, &[]).await.unwrap()["total"], 1);
        assert!(w.reads_feedback(&other, &told["id"]).await.is_ok());
        let missing = w.reads_feedback(&other, &json!(Uuid::now_v7())).await;
        assert_eq!(status_of(missing), 404);
    }
}
