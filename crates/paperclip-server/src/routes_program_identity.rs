//! Who a program from outside is, and how it becomes an agent (P53; TS
//! `routes/headless-identity.ts`, `services/headless-identity.ts`).

use axum::extract::{Path, Query, State};
use axum::http::{Method, StatusCode};
use axum::routing::{get, patch, post};
use axum::{Json, Router};
use paperclip_db::StoreError;
use paperclip_db::outside_agents::{CompanyCard, NewAgentKey, NewOutsider};
use paperclip_domain::{AgentRole, AgentStatus, now};
use serde::Deserialize;
use serde_json::{Value, json};
use time::Duration;
use uuid::Uuid;

use crate::AppState;
use crate::auth::{Actor, BoardSource, hash_agent_key, require_agent_key_delegation};
use crate::error::ApiError;
use crate::routes_access::{assert_company_permission, grants_for_human_role, resolve_actor_role};
use crate::routes_core::{agent_value, path_uuid, require_agent_manager};
use crate::routes_issues::board_user_id;
use crate::routes_privacy::note_change;
use crate::services::agent_files::to_the_end;
use crate::services::built_in_skills;
use crate::services::programs::{Caller, IdentityPolicy, agent_named, is_name_of};

/// The company that is made for whoever begins on their own machine without
/// one.
const FIRST_COMPANY: (&str, &str) = ("Workspace", "PC");
/// So many prefixes are tried for it.
const MOST_PREFIXES: usize = 10;
const LONGEST_NAME: usize = 120;
const LONGEST_ROLE: usize = 60;

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/whoami", get(whoami))
        .route("/api/companies/resolve-default", get(resolve_default))
        .route("/api/companies/{companyId}/agents/connect", post(connect))
        .route(
            "/api/companies/{companyId}/agent-identity-policy",
            patch(set_policy),
        )
}

#[derive(Debug, Deserialize)]
struct WhichCompany {
    company: Option<String>,
    #[serde(rename = "companyId")]
    company_id: Option<String>,
}

fn named(text: Option<&str>) -> Option<&str> {
    text.map(str::trim).filter(|text| !text.is_empty())
}

/// The company that somebody means: the one of this id, prefix or name, else
/// the oldest they have.
async fn company_of(
    state: &AppState,
    caller: &Caller,
    name: Option<&str>,
) -> Result<CompanyCard, ApiError> {
    if matches!(caller.actor, Actor::None) {
        return Err(ApiError::unauthorized("authentication required"));
    }
    let store = &state.store;
    let all = store.active_company_cards().await?;
    let theirs = |all: Vec<CompanyCard>| -> Vec<CompanyCard> {
        all.into_iter()
            .filter(|one| caller.actor.can_access_company(one.id))
            .collect()
    };
    let is_operator = matches!(
        caller.actor,
        Actor::Board {
            source: BoardSource::LocalImplicit,
            ..
        }
    );
    let mut all = theirs(all);
    if all.is_empty() && name.is_none() && is_operator {
        make_first(state, &caller.actor).await?;
        all = theirs(store.active_company_cards().await?);
    }
    let found = match name {
        None => all.into_iter().next(),
        Some(name) => {
            let is = |text: &str| text.trim().to_lowercase() == name.to_lowercase();
            let at = match Uuid::parse_str(name) {
                Ok(id) => all.iter().position(|one| one.id == id),
                Err(_) => (all.iter().position(|one| is(&one.prefix)))
                    .or_else(|| all.iter().position(|one| is(&one.name))),
            };
            at.map(|at| all.swap_remove(at))
        }
    };
    found.ok_or_else(|| {
        let why = match name {
            Some(name) => format!("Company '{name}' not found"),
            None => "no_company_found".to_owned(),
        };
        ApiError::detailed(StatusCode::NOT_FOUND, why, "no_company_found", json!({}))
    })
}

/// Make a company for whoever has none on their own machine, unless somebody
/// was faster.
async fn make_first(state: &AppState, actor: &Actor) -> Result<(), ApiError> {
    let (name, prefix) = FIRST_COMPANY;
    let grants = grants_for_human_role("owner");
    for more in 0..MOST_PREFIXES {
        if !state.store.active_company_cards().await?.is_empty() {
            return Ok(());
        }
        let prefix = format!("{prefix}{}", "A".repeat(more));
        let owner = board_user_id(actor);
        let made = state
            .store
            .create_company_with_owner(name, &prefix, &owner, &grants);
        match made.await {
            Ok(_) => {
                built_in_skills::company_made();
                return Ok(());
            }
            // One that is no longer at work has it, or the one just made.
            Err(StoreError::Conflict(_)) => {}
            Err(err) => return Err(err.into()),
        }
    }
    Ok(())
}

async fn resolve_default(
    State(state): State<AppState>,
    caller: Caller,
    Query(query): Query<WhichCompany>,
) -> Result<Json<Value>, ApiError> {
    let company = company_of(&state, &caller, named(query.company.as_deref())).await?;
    let policy = IdentityPolicy::of(&state, &company);
    Ok(Json(json!({
        "id": company.id,
        "name": company.name,
        "issuePrefix": company.prefix,
        "agentIdentityPolicy": policy,
    })))
}

async fn whoami(
    State(state): State<AppState>,
    caller: Caller,
    Query(query): Query<WhichCompany>,
) -> Result<Json<Value>, ApiError> {
    let name = named(query.company_id.as_deref()).or(named(query.company.as_deref()));
    let company = match name.map(Uuid::parse_str) {
        Some(Ok(id)) => id,
        _ => company_of(&state, &caller, name).await?.id,
    };
    let me = caller.known(&state, company, None).await?;
    let (agent_id, agent_name) = me.agent.unzip();
    Ok(Json(json!({
        "apiBase": caller.base,
        "companyId": me.company.id,
        "companyPrefix": me.company.prefix,
        "companyName": me.company.name,
        "principalType": me.kind,
        "userId": me.user,
        "agentId": agent_id,
        "agentName": agent_name,
        "actorProfile": me.profile,
        "agentIdentityPolicy": me.policy,
        "scopes": me.scopes,
    })))
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ConnectBody {
    name: String,
    role: Option<String>,
    ttl_sec: Option<u32>,
}

/// A key for the agent with this name, which is made when there is none.
async fn connect(
    State(state): State<AppState>,
    caller: Caller,
    Path(company): Path<String>,
    Json(body): Json<ConnectBody>,
) -> Result<(StatusCode, Json<Value>), ApiError> {
    caller.actor.require_board()?;
    let company = path_uuid(&company)?;
    caller
        .known(&state, company, Some("agents.connect"))
        .await?;
    caller.refuse_limited("mint registered agent API keys")?;
    let name = body.name.trim().to_owned();
    if !(1..=LONGEST_NAME).contains(&name.chars().count()) {
        return Err(ApiError::validation(format!(
            "name must have 1 to {LONGEST_NAME} characters"
        )));
    }
    let role = body.role.as_deref().map(str::trim).unwrap_or("general");
    if !(1..=LONGEST_ROLE).contains(&role.chars().count()) {
        return Err(ApiError::validation(format!(
            "role must have 1 to {LONGEST_ROLE} characters"
        )));
    }
    // One that is not known here is no reason to refuse a program.
    let role: AgentRole = role.to_lowercase().parse().unwrap_or(AgentRole::General);
    if body.ttl_sec == Some(0) {
        return Err(ApiError::validation("ttlSec must be positive"));
    }
    let expires_at = (body.ttl_sec).map(|ttl| now() + Duration::seconds(i64::from(ttl)));
    require_agent_manager(&state, &caller.actor, company).await?;
    let person = board_user_id(&caller.actor);
    require_agent_key_delegation(&state.store, company, &person, &Method::POST).await?;
    let there = agent_named(&state, company, &name).await?;
    if let Some(agent) = &there {
        if agent.status == AgentStatus::PendingApproval {
            return Err(needs_approval(
                "Agent is pending board approval and cannot receive an API key until approved.",
            ));
        }
        assert_company_permission(&state, &caller.actor, company, "agents:configure").await?;
    } else {
        let company = state.store.get_company(company).await?;
        if company.require_board_approval_for_new_agents {
            return Err(needs_approval(
                "Direct agent creation requires board approval. Use POST \
                 /api/companies/:companyId/agent-hires to create a pending hire approval.",
            ));
        }
    }
    to_the_end(async move {
        let actor = &caller.actor;
        let is_new = there.is_none();
        let raw = format!("pc_{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
        let stamp = crate::routes_mcp4::fmt_time(now()).replace(':', "-");
        let (key_name, hash) = (format!("cli-{name}-{stamp}"), hash_agent_key(&raw));
        let key = NewAgentKey {
            name: &key_name,
            hash: &hash,
            person: &person,
            expires_at,
        };
        let agent = there.map(|agent| agent.id).ok_or(NewOutsider {
            name: &name,
            role,
            created_by: &person,
            is_name_of,
        });
        let (agent, key_id) = state.store.connect_agent(company, agent, &key).await?;
        let agent = state.store.get_agent(agent).await?;
        let entity = ("agent", agent.id);
        if is_new {
            let details = json!({ "adapterType": agent.adapter_type });
            note_change(&state, actor, company, "agent.created", entity, &details).await;
        }
        let details = json!({
            "agentId": agent.id,
            "agentName": agent.name,
            "agentApiKeyId": key_id,
            "name": key_name,
        });
        let action = "agent_api_key.created";
        note_change(&state, actor, company, action, entity, &details).await;
        let told = json!({
            "agent": agent_value(actor, &agent)?,
            "agentId": agent.id,
            "agentName": agent.name,
            "companyId": company,
            "apiKey": raw,
            "token": raw,
            "key": {
                "id": key_id,
                "name": key_name,
                "token": raw,
                "createdAt": crate::routes_mcp4::fmt_time(now()),
                "expiresAt": expires_at.map(crate::routes_mcp4::fmt_time),
            },
        });
        Ok((StatusCode::CREATED, Json(told)))
    })
    .await
}

fn needs_approval(why: &str) -> ApiError {
    let code = "board_approval_required";
    ApiError::detailed(StatusCode::CONFLICT, why, code, json!({}))
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PolicyBody {
    agent_identity_policy: IdentityPolicy,
}

async fn set_policy(
    State(state): State<AppState>,
    caller: Caller,
    Path(company): Path<String>,
    Json(body): Json<PolicyBody>,
) -> Result<Json<Value>, ApiError> {
    caller.actor.require_board()?;
    let company = path_uuid(&company)?;
    caller
        .known(&state, company, Some("company.policy.update"))
        .await?;
    caller.refuse_limited("update company identity policy")?;
    let role = resolve_actor_role(&state, &caller.actor, company).await?;
    if !matches!(role.as_deref(), Some("owner" | "admin")) {
        return Err(ApiError::forbidden(
            "Owner or admin membership required to update identity policy",
        ));
    }
    let policy = body.agent_identity_policy;
    to_the_end(async move {
        let store = &state.store;
        store
            .set_agent_identity_policy(company, policy.as_str())
            .await?;
        let (entity, details) = (
            ("company", company),
            json!({ "agentIdentityPolicy": policy }),
        );
        let action = "company.agent_identity_policy_updated";
        note_change(&state, &caller.actor, company, action, entity, &details).await;
        Ok(Json(
            json!({ "id": company, "agentIdentityPolicy": policy }),
        ))
    })
    .await
}

#[cfg(test)]
pub(crate) mod tests {
    use axum::body::Body;
    use axum::extract::FromRequestParts;
    use axum::http::Request;

    use super::*;
    use crate::auth::sha256_hex;
    use crate::routes_summary_slots::tests::{World, id_in, status_of};

    pub(crate) fn plain(actor: &Actor) -> Caller {
        Caller {
            actor: actor.clone(),
            limits: Default::default(),
            profile: None,
            asks: None,
            base: String::new(),
        }
    }

    impl World {
        /// Who asks with this key and these headers.
        async fn caller(&self, key: &str, more: &[(&str, &str)]) -> Result<Caller, ApiError> {
            let mut request = Request::builder()
                .method("POST")
                .uri("/")
                .header("host", "paperclip.test")
                .header("authorization", format!("Bearer {key}"));
            for (name, value) in more {
                request = request.header(*name, *value);
            }
            let (mut parts, _) = request.body(Body::empty()).unwrap().into_parts();
            Caller::from_request_parts(&mut parts, &self.state).await
        }

        /// A key of Ann with these limits.
        pub(crate) async fn limited_key(
            &self,
            scopes: Option<Value>,
            profile: Option<&str>,
        ) -> String {
            let key = format!("pcp_board_{}", Uuid::new_v4().simple());
            let ann = board_user_id(&self.ann).parse().unwrap();
            let scopes = scopes.map(|scopes| scopes.to_string());
            let (store, hash) = (&self.state.store, sha256_hex(&key));
            let made = store.create_board_key(
                ann,
                Some(self.company),
                "key",
                &hash,
                scopes.as_deref(),
                profile,
                None,
            );
            made.await.unwrap();
            key
        }

        pub(crate) async fn connects(
            &self,
            caller: &Caller,
            body: Value,
        ) -> Result<Value, ApiError> {
            let (state, at) = (State(self.state.clone()), Path(self.company.to_string()));
            let body = Json(serde_json::from_value(body).unwrap());
            connect(state, caller.clone(), at, body)
                .await
                .map(|(_, Json(told))| told)
        }

        async fn who_is(&self, caller: &Caller) -> Result<Value, ApiError> {
            let query = Query(WhichCompany {
                company: Some("sum".to_owned()),
                company_id: None,
            });
            let told = whoami(State(self.state.clone()), caller.clone(), query).await;
            told.map(|Json(told)| told)
        }

        async fn allows_names(&self, caller: &Caller, policy: &str) -> Result<(), ApiError> {
            let (state, at) = (State(self.state.clone()), Path(self.company.to_string()));
            let body =
                Json(serde_json::from_value(json!({ "agentIdentityPolicy": policy })).unwrap());
            set_policy(state, caller.clone(), at, body)
                .await
                .map(|_| ())
        }
    }

    #[tokio::test]
    async fn a_program_becomes_an_agent_that_nobody_starts() {
        let w = World::new().await;
        let ann = plain(&w.ann);
        let new = json!({ "name": " My Tool ", "role": "engineer", "ttlSec": 60 });
        let told = w.connects(&ann, new).await.unwrap();
        assert_eq!(told["agent"]["adapterType"], "headless");
        assert_eq!(told["agentName"], "My Tool");
        assert!(told["key"]["expiresAt"].is_string());
        let agent = id_in(&told["agentId"]);

        // By its name in an address it is the same.
        let again = w
            .connects(&ann, json!({ "name": "my-tool" }))
            .await
            .unwrap();
        assert_eq!(id_in(&again["agentId"]), agent);
        assert_ne!(again["apiKey"], told["apiKey"]);

        let program = w
            .caller(told["apiKey"].as_str().unwrap(), &[])
            .await
            .unwrap();
        let me = w.who_is(&program).await.unwrap();
        assert_eq!(me["principalType"], "agent");
        assert_eq!(me["agentId"], json!(agent));
        assert_eq!(me["apiBase"], "http://paperclip.test");
        assert_eq!(
            status_of(w.connects(&program, json!({ "name": "x" })).await),
            403
        );

        // It gets tasks, and no run is begun for them.
        let new = json!({ "title": "Build it", "assigneeAgentId": agent });
        let task = w.files_task(&w.ann, new).await;
        assert!(w.awaits(task).await.is_empty());
        let runs: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM heartbeat_runs")
            .fetch_one(w.state.store.pool())
            .await
            .unwrap();
        assert_eq!(runs, 0);
    }

    /// Through all that is before an address.
    pub(crate) async fn asks(
        w: &World,
        key: Option<&str>,
        (method, path): (&str, &str),
        body: Value,
    ) -> (u16, Value) {
        let mut request = Request::builder()
            .method(method)
            .uri(path)
            .header("host", "localhost")
            .header("content-type", "application/json");
        if let Some(key) = key {
            request = request.header("authorization", format!("Bearer {key}"));
        }
        let request = request.body(Body::from(body.to_string())).unwrap();
        let app = crate::app(w.state.clone());
        let answer = tower::ServiceExt::oneshot(app, request).await.unwrap();
        let status = answer.status().as_u16();
        let body = axum::body::to_bytes(answer.into_body(), usize::MAX).await;
        let body = serde_json::from_slice(&body.unwrap()).unwrap_or_default();
        (status, body)
    }

    #[tokio::test]
    async fn a_limited_key_gets_to_the_addresses_for_programs() {
        let w = World::new().await;
        let scopes = json!({ "actions": ["agents.connect"] });
        let key = w.limited_key(Some(scopes), None).await;
        let me = asks(&w, Some(&key), ("GET", "/api/whoami"), json!({})).await;
        assert_eq!((me.0, &me.1["companyPrefix"]), (200, &json!("SUM")));
        let at = format!("/api/companies/{}/agents/connect", w.company);
        let new = json!({ "name": "Tool" });
        let told = asks(&w, Some(&key), ("POST", &at), new).await;
        assert_eq!(told.0, 201, "{}", told.1);
        // Everything else is closed to it, and says so before it is looked for.
        for path in ["agents", "agents/connect", "nothing"] {
            let at = format!("/api/companies/{}/{path}", w.company);
            let got = asks(&w, Some(&key), ("GET", &at), json!({})).await;
            assert_eq!(got.0, 403, "{path}");
        }
        let wrong = Some("pcp_board_x");
        for key in [Some("x"), wrong] {
            let got = asks(&w, key, ("GET", "/api/whoami"), json!({})).await;
            assert_eq!(got.0, 401);
        }
        // It can be given up by whoever has it.
        let at = ("POST", "/api/cli-auth/revoke-current");
        assert_eq!(asks(&w, Some(&key), at, json!({})).await.0, 200);
        let gone = asks(&w, Some(&key), ("GET", "/api/whoami"), json!({})).await;
        assert_eq!(gone.0, 401);
    }

    #[tokio::test]
    async fn an_agent_that_nobody_starts_checks_out_its_tasks() {
        let w = World::new().await;
        let told = w.connects(&plain(&w.ann), json!({ "name": "Tool" })).await;
        let told = told.unwrap();
        let (agent, key) = (id_in(&told["agentId"]), told["apiKey"].as_str().unwrap());
        for by in ["agent", "person"] {
            let new = json!({ "title": "Build it", "assigneeAgentId": agent });
            let task = w.files_task(&w.ann, new).await;
            let at = format!("/api/issues/{task}/checkout");
            let person = w.limited_key(None, None).await;
            let (key, body) = match by {
                "agent" => (key, json!({})),
                _ => (person.as_str(), json!({ "agentId": agent })),
            };
            let got = asks(&w, Some(key), ("POST", &at), body).await;
            assert_eq!(got.0, 201, "{by}: {}", got.1);
            let status = w.state.store.get_issue(task).await.unwrap().status;
            assert_eq!(status.as_str(), "in_progress");
        }
        // To start it is another matter.
        let at = format!("/api/agents/{agent}/wakeup");
        let person = w.limited_key(None, None).await;
        let got = asks(&w, Some(&person), ("POST", &at), json!({})).await;
        assert_eq!((got.0, &got.1["status"]), (202, &json!("skipped")));
    }

    #[tokio::test]
    async fn only_who_may_make_agents_connects_programs() {
        let w = World::new().await;
        let new = json!({ "name": "Tool" });
        assert_eq!(
            status_of(w.connects(&plain(&w.viewer()), new.clone()).await),
            403
        );
        assert_eq!(
            status_of(w.connects(&plain(&Actor::None), new.clone()).await),
            401
        );
        w.run("UPDATE agents SET status = 'pending_approval'", &[])
            .await;
        let pending = json!({ "name": "Summarizer" });
        assert_eq!(status_of(w.connects(&plain(&w.ann), pending).await), 409);
        w.run(
            "UPDATE companies SET require_board_approval_for_new_agents = 1",
            &[],
        )
        .await;
        assert_eq!(status_of(w.connects(&plain(&w.ann), new).await), 409);
        let sql = "SELECT COUNT(*) FROM agent_api_keys";
        let keys = sqlx::query_scalar::<_, i64>(sql);
        assert_eq!(keys.fetch_one(w.state.store.pool()).await.unwrap(), 0);
    }

    #[tokio::test]
    async fn a_limited_key_does_only_what_it_says() {
        let w = World::new().await;
        let new = json!({ "name": "Tool" });
        for (scopes, profile, expected) in [
            (Some(json!({ "actions": ["agents.*"] })), None, 200),
            (Some(json!({ "actions": ["issues.*"] })), None, 403),
            (Some(json!({ "channels": ["team"] })), None, 403),
            (Some(json!(["write"])), None, 403),
            (None, Some("ci"), 403),
        ] {
            let key = w.limited_key(scopes.clone(), profile).await;
            let caller = w.caller(&key, &[]).await.unwrap();
            let told = w.connects(&caller, new.clone()).await;
            assert_eq!(status_of(told), expected, "{scopes:?} {profile:?}");
        }
        // Elsewhere nobody would know of its limits.
        let key = w
            .limited_key(Some(json!({ "actions": ["*x"] })), None)
            .await;
        let store = &w.state.store;
        let used = crate::auth::board_key_actor(store, &sha256_hex(&key), &Method::GET).await;
        assert_eq!(status_of(used), 403);
        // It asks for less than its key has, and gets no more.
        let key = w
            .limited_key(Some(json!({ "actions": ["agents.*"] })), None)
            .await;
        let asks = [("x-paperclip-actor-scopes", r#"{"actions":["issues.*"]}"#)];
        let caller = w.caller(&key, &asks).await.unwrap();
        assert_eq!(status_of(w.connects(&caller, new).await), 403);
        let wrong = [("x-paperclip-actor-scopes", "x")];
        assert_eq!(status_of(w.caller(&key, &wrong).await), 400);
    }

    #[tokio::test]
    async fn a_name_that_is_not_proven_is_nobody_elses() {
        let w = World::new().await;
        let key = w.limited_key(None, None).await;
        let as_name = |name: &'static str| [("x-paperclip-actor-profile", name)];
        let ci = w.caller(&key, &as_name("ci")).await.unwrap();
        // On a server that others reach, only agents have names.
        w.allows_names(&plain(&w.ann), "strict_agent_keys")
            .await
            .unwrap_err();
        w.run(
            "UPDATE company_memberships SET membership_role = 'admin'",
            &[],
        )
        .await;
        w.allows_names(&plain(&w.ann), "strict_agent_keys")
            .await
            .unwrap();
        assert_eq!(status_of(w.who_is(&ci).await), 403);
        w.allows_names(&plain(&w.ann), "delegated_profiles")
            .await
            .unwrap();
        let me = w.who_is(&ci).await.unwrap();
        assert_eq!(me["actorProfile"], "ci");
        assert_eq!(me["principalType"], "user");
        let writer = w.caller(&key, &as_name("summarizer")).await.unwrap();
        assert_eq!(status_of(w.who_is(&writer).await), 409);

        let locked = w.limited_key(None, Some("ci")).await;
        let other = w.caller(&locked, &as_name("cd")).await.unwrap();
        assert_eq!(status_of(w.who_is(&other).await), 403);
        let same = w.caller(&locked, &[]).await.unwrap();
        assert_eq!(w.who_is(&same).await.unwrap()["actorProfile"], "ci");
        assert_eq!(
            status_of(w.allows_names(&same, "open_local_profiles").await),
            403
        );
    }

    #[tokio::test]
    async fn a_company_is_found_by_what_people_call_it() {
        let w = World::new().await;
        let asks = async |by: &Actor, company: Option<&str>| {
            let query = Query(WhichCompany {
                company: company.map(str::to_owned),
                company_id: None,
            });
            let told = resolve_default(State(w.state.clone()), plain(by), query).await;
            told.map(|Json(told)| told)
        };
        for name in [None, Some("sum"), Some(" COMPANY ")] {
            let told = asks(&w.ann, name).await.unwrap();
            assert_eq!(told["id"], json!(w.company));
        }
        let id = w.company.to_string();
        assert_eq!(asks(&w.ann, Some(&id)).await.unwrap()["issuePrefix"], "SUM");
        assert_eq!(status_of(asks(&w.ann, Some("else")).await), 404);
        let other = w.state.store.create_company("Other", "OTH").await.unwrap();
        let id = other.id.to_string();
        assert_eq!(status_of(asks(&w.ann, Some(&id)).await), 404);
        assert_eq!(status_of(asks(&w.ann, Some("oth")).await), 404);
        assert_eq!(status_of(asks(&Actor::None, None).await), 401);

        // Whoever begins on their own machine gets one.
        w.run("UPDATE companies SET status = 'archived'", &[]).await;
        assert_eq!(status_of(asks(&w.ann, None).await), 404);
        let operator = Actor::Board {
            user_id: Uuid::nil(),
            source: BoardSource::LocalImplicit,
            company_scope: None,
            instance_admin: true,
            memberships: Vec::new(),
            read_only_companies: Vec::new(),
            read_only: false,
            restricted_key: false,
        };
        let told = asks(&operator, None).await.unwrap();
        assert_eq!(told["name"], "Workspace");
        assert_eq!(asks(&operator, None).await.unwrap()["id"], told["id"]);
    }
}
