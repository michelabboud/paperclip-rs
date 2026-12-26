//! The GitHub repositories of a project (P36; TS `routes/projects.ts:307-346`):
//! which there are to choose, which it works on, and whose sign-in it may use
//! for them.

use axum::Json;
use axum::extract::{Path, State};
use axum::routing::{get, put};
use paperclip_db::StoreError;
use paperclip_db::project_repositories::ChosenRepository;
use paperclip_db::project_workspaces::WorkspacePlace;
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::AppState;
use crate::auth::{Actor, BoardSource};
use crate::error::ApiError;
use crate::routes_access::assert_company_permission;
use crate::routes_privacy::readable_project;
use crate::routes_project_workspaces::{may_change_workspaces, note, shown, told, writable};
use crate::services::repository_catalog::{Catalog, load};
use crate::services::workspace_policy::{self, has_commands};
use crate::services::workspace_repositories::checked_address;

const MAX_REPOSITORIES: usize = 200;
/// Addresses sent with a new project.
const MAX_WRITTEN: usize = 100;

pub fn routes() -> axum::Router<AppState> {
    axum::Router::new()
        .route(
            "/api/companies/{companyId}/project-repositories",
            get(list_repositories),
        )
        .route("/api/projects/{id}/repositories", put(choose_repositories))
        .route(
            "/api/projects/{id}/git-authorization",
            get(read_authorization).put(set_authorization),
        )
}

pub(crate) async fn list_repositories(
    State(state): State<AppState>,
    actor: Actor,
    Path(company_id): Path<String>,
) -> Result<Json<Catalog>, ApiError> {
    let company_id = Uuid::parse_str(&company_id).map_err(|_| ApiError::resource_not_found())?;
    actor.require_company(company_id)?;
    Ok(Json(load(&state, &actor, company_id).await?))
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ChoiceBody {
    repository_ids: Vec<String>,
}

/// The repositories of these ids as they are now, or as the project has them
/// when nobody who asks reaches them.
fn chosen(
    ids: &[String],
    catalog: &Catalog,
    saved: &[Value],
) -> Result<Vec<ChosenRepository>, ApiError> {
    let mut all: Vec<ChosenRepository> = Vec::new();
    for id in ids {
        if all.iter().any(|one| one.id == *id) {
            continue;
        }
        let known = catalog.repositories.iter().find(|one| one.id == *id);
        let known = known.map(|one| ChosenRepository {
            id: one.id.clone(),
            full_name: one.full_name.clone(),
            url: one.url.clone(),
            private: one.private,
        });
        let kept = || {
            let mut kept = saved.iter().filter_map(ChosenRepository::of_workspace);
            kept.find(|one| one.id == *id)
        };
        all.push(known.or_else(kept).ok_or_else(|| {
            ApiError::validation(
                "A selected GitHub repository is no longer available. Refresh repositories and \
                 try again.",
            )
        })?);
    }
    Ok(all)
}

/// What is chosen from the list is fetched with sign-ins people lend, so a
/// key of somebody does not choose for them.
fn require_person(actor: &Actor) -> Result<(), ApiError> {
    let local = matches!(
        actor,
        Actor::Board {
            source: BoardSource::LocalImplicit,
            ..
        }
    );
    if local || actor.browser_user_id().is_some() {
        return Ok(());
    }
    Err(ApiError::forbidden(
        "Only people who are signed in choose from the list of GitHub repositories",
    ))
}

fn check_ids(ids: &[String]) -> Result<(), ApiError> {
    let is_id =
        |id: &String| (1..=31).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_digit());
    if ids.len() > MAX_REPOSITORIES || !ids.iter().all(is_id) {
        return Err(ApiError::validation("repositoryIds are not valid"));
    }
    Ok(())
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct NewProjectBody {
    repository_ids: Option<Vec<String>>,
    repository_urls: Option<Vec<String>>,
    workspace: Option<Value>,
}

/// The repositories a new project begins with.
#[derive(Debug, Default)]
pub(crate) struct FirstRepositories {
    chosen: Vec<ChosenRepository>,
    /// Addresses somebody wrote.
    written: Vec<String>,
}

impl FirstRepositories {
    /// What was sent with a project that is to be created, looked at before
    /// that. `None` when nothing was.
    pub(crate) async fn sent(
        state: &AppState,
        actor: &Actor,
        company_id: Uuid,
        body: &Value,
    ) -> Result<Option<Self>, ApiError> {
        let sent: NewProjectBody = serde_json::from_value(body.clone())
            .map_err(|_| ApiError::validation("repositoryIds or repositoryUrls are not valid"))?;
        let named = sent.repository_ids.is_some() || sent.repository_urls.is_some();
        if named && sent.workspace.is_some() {
            return Err(ApiError::validation(
                "Use either workspace or repositoryIds/repositoryUrls when creating a project",
            ));
        }
        let ids = sent.repository_ids.unwrap_or_default();
        let urls = sent.repository_urls.unwrap_or_default();
        // The page of the original sends empty lists.
        if ids.is_empty() && urls.is_empty() {
            return Ok(None);
        }
        may_change_workspaces(state, actor, company_id).await?;
        let mut found = Self::default();
        if !ids.is_empty() {
            require_person(actor)?;
            check_ids(&ids)?;
            let catalog = load(state, actor, company_id).await?;
            found.chosen = chosen(&ids, &catalog, &[])?;
        }
        if urls.len() > MAX_WRITTEN {
            return Err(ApiError::validation("Too many repositoryUrls"));
        }
        for url in &urls {
            let url = checked_address(url).map_err(|_| {
                ApiError::validation(
                    "repositoryUrls must be https://github.com/<owner>/<repository>",
                )
            })?;
            let same = |other: &String| other.eq_ignore_ascii_case(&url);
            let known = found.chosen.iter().map(|one| &one.url);
            if !known.chain(&found.written).any(same) {
                found.written.push(url);
            }
        }
        Ok(Some(found))
    }

    /// For the activity feed.
    pub(crate) fn told(&self) -> Value {
        let chosen = self.chosen.iter().map(|one| {
            json!({
                "id": one.id, "name": one.full_name, "url": one.url,
            })
        });
        let written = self
            .written
            .iter()
            .map(|url| json!({ "id": url, "url": url }));
        chosen.chain(written).collect()
    }

    /// The chosen ones and the addresses, to be saved with the project.
    pub(crate) fn taken(self) -> (Vec<ChosenRepository>, Vec<String>) {
        (self.chosen, self.written)
    }
}

async fn choose_repositories(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
    Json(body): Json<ChoiceBody>,
) -> Result<Json<Value>, ApiError> {
    require_person(&actor)?;
    let place = writable(&state, &actor, &id).await?;
    let ids = &body.repository_ids;
    check_ids(ids)?;
    let store = &state.store;
    let catalog = if ids.is_empty() {
        Catalog::default()
    } else {
        load(&state, &actor, place.company_id).await?
    };
    let saved = store.project_workspaces(place).await?;
    let chosen = chosen(ids, &catalog, &saved)?;
    let policy = store.get_project_execution_policy(place.project_id).await?;
    let may = assert_company_permission(&state, &actor, place.company_id, "agents:configure");
    let may = may.await.is_ok();
    let commands = policy.as_ref().is_some_and(has_commands);
    let workspaces = store
        .replace_project_repositories(place, &chosen, commands, may)
        .await
        .map_err(told)?;
    let ids: Vec<&String> = chosen.iter().map(|one| &one.id).collect();
    let details = json!({ "repositoryIds": ids });
    note(
        &state,
        &actor,
        place,
        "project.repositories_updated",
        details,
    )
    .await;
    let project = readable_project(&state, &actor, &id).await?;
    let mut project = serde_json::to_value(&project)
        .map_err(|_| ApiError::internal("the project cannot be shown"))?;
    project["executionWorkspacePolicy"] = workspace_policy::shown(policy.as_ref());
    project["workspaces"] = workspaces.into_iter().map(shown).collect();
    Ok(Json(project))
}

/// What the project may use, and what whoever asks could let it use.
async fn authorization(
    state: &AppState,
    actor: &Actor,
    company_id: Uuid,
    project_id: Uuid,
) -> Result<Json<Value>, ApiError> {
    let store = &state.store;
    let now = store
        .project_git_authorization(company_id, project_id)
        .await?;
    let own = match actor.browser_user_id() {
        Some(user) => {
            store
                .own_github_sign_ins(company_id, &user.to_string())
                .await?
        }
        None => Vec::new(),
    };
    let options: Vec<Value> = own
        .iter()
        .map(|own| {
            json!({
                "grantId": own.grant_id, "connectionName": own.connection_name, "login": own.login,
            })
        })
        .collect();
    Ok(Json(json!({
        "grantId": now.as_ref().map(|now| &now.grant_id),
        "authorizedByUserId": now.as_ref().map(|now| &now.user_id),
        "options": options,
    })))
}

async fn read_authorization(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    actor.require_board()?;
    let project = readable_project(&state, &actor, &id).await?;
    authorization(&state, &actor, project.company_id, project.id).await
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct AuthorizationBody {
    /// `null` takes it back.
    #[serde(deserialize_with = "Option::deserialize")]
    grant_id: Option<Uuid>,
}

/// Whoever may change where the work of a project happens can take a sign-in
/// from it. To give one takes the person it belongs to, signed in themself.
async fn set_authorization(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
    Json(body): Json<AuthorizationBody>,
) -> Result<Json<Value>, ApiError> {
    actor.require_board()?;
    let place = writable(&state, &actor, &id).await?;
    let WorkspacePlace {
        company_id,
        project_id,
        ..
    } = place;
    let store = &state.store;
    let action = if let Some(grant_id) = body.grant_id {
        let user = actor
            .browser_user_id()
            .ok_or_else(|| ApiError::forbidden("A signed-in user session is required"))?;
        let (user, grant) = (user.to_string(), grant_id.to_string());
        store
            .authorize_project_git(company_id, project_id, &user, &grant)
            .await
            .map_err(|err| match err {
                StoreError::NotFound(_) => ApiError::forbidden(
                    "Select your own active company-installed GitHub authorization",
                ),
                other => other.into(),
            })?;
        Some("project.git_authorized")
    } else {
        let had = store.withdraw_project_git(company_id, project_id).await?;
        had.then_some("project.git_authorization_revoked")
    };
    if let Some(action) = action {
        let details = json!({ "grantId": body.grant_id });
        note(&state, &actor, place, action, details).await;
    }
    authorization(&state, &actor, company_id, project_id).await
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use axum::http::{HeaderMap, StatusCode, Uri, header};
    use axum::response::IntoResponse;

    use paperclip_adapters::git_login::Login;
    use paperclip_db::IssueCreator;
    use paperclip_db::new_projects::{NewProject, ProjectMade};
    use paperclip_db::project_workspaces::TaskFolder;
    use paperclip_db::workspace_repositories::{
        AskedRepository, ChosenBy, LOCAL_BOARD, RepositoryPlace, WorkspaceRepository,
    };
    use tokio_util::sync::CancellationToken;

    use super::*;
    use crate::auth::sha256_hex;
    use crate::services::project_checkout::{Checkouts, GitHubAccess, RunHost};
    use crate::services::secrets::global_provider;
    use crate::services::workspace_repositories::Fetching;

    const AT: &str = "2026-01-01T00:00:00.000Z";

    fn repository(id: u64, name: &str) -> Value {
        json!({ "id": id, "full_name": name, "private": id == 11, "owner": { "type": "User" } })
    }

    /// GitHub, for three tokens. The first one has its list on two pages.
    fn answer(token: &str, path: &str, second: bool) -> Option<(Value, bool)> {
        let one = "/user/installations/1/repositories";
        let of = |rows: Vec<Value>| json!({ "total_count": 9, "repositories": rows });
        Some(match (token, path) {
            ("ghu_ann" | "ghu_ben", "/user/installations") => {
                let gone = json!({ "id": 2, "suspended_at": AT });
                (json!({ "installations": [{ "id": 1 }, gone] }), false)
            }
            ("ghu_ann", path) if path == one && !second => {
                (of(vec![repository(11, "acme/secret")]), true)
            }
            ("ghu_ann", path) if path == one => (of(vec![repository(12, "Acme/widgets")]), false),
            ("ghu_ben", path) if path == one => (
                of(vec![
                    repository(12, "Acme/widgets"),
                    repository(13, "ben/own"),
                ]),
                false,
            ),
            ("ghu_ann", "/repos/acme/secret") => (repository(11, "acme/secret"), false),
            ("ghp_team", "/user/repos") => (json!([repository(12, "Acme/widgets")]), false),
            _ => return None,
        })
    }

    struct World {
        state: AppState,
        company: Uuid,
        project: Uuid,
        ann: Actor,
        ben: Actor,
        ann_grant: Uuid,
        asked: Arc<Mutex<Vec<String>>>,
    }

    async fn run(state: &AppState, sql: &'static str, values: &[&str]) {
        let mut query = sqlx::query(sql);
        for value in values {
            query = query.bind((*value).to_owned());
        }
        query.execute(state.store.pool()).await.expect(sql);
    }

    fn signed_in(user_id: Uuid, company: Uuid) -> Actor {
        Actor::Board {
            user_id,
            source: BoardSource::Session,
            company_scope: None,
            instance_admin: false,
            memberships: vec![company],
            read_only_companies: Vec::new(),
            read_only: false,
            restricted_key: false,
        }
    }

    impl World {
        async fn new(prefix: &str) -> Self {
            let asked = Arc::new(Mutex::new(Vec::new()));
            let seen = Arc::clone(&asked);
            let github =
                axum::Router::new().fallback(move |uri: Uri, headers: HeaderMap| async move {
                    seen.lock().unwrap().push(uri.to_string());
                    let token = headers[header::AUTHORIZATION].to_str().unwrap();
                    let token = token.strip_prefix("Bearer ").unwrap();
                    let second = uri.query().unwrap_or_default().contains("page=2");
                    match answer(token, uri.path(), second) {
                        None => StatusCode::UNAUTHORIZED.into_response(),
                        Some((body, true)) => {
                            let next =
                                "<https://api.test/?page=2>; rel=\"next\", <x>; rel=\"last\"";
                            ([(header::LINK, next)], Json(body)).into_response()
                        }
                        Some((body, false)) => Json(body).into_response(),
                    }
                });
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let base = format!("http://{}", listener.local_addr().unwrap());
            tokio::spawn(async move { axum::serve(listener, github).await });
            let home = std::env::temp_dir().join(format!("paperclip-p36-{}", Uuid::new_v4()));
            let config = crate::config::Config::from_getter(move |key| match key {
                "PAPERCLIP_HOME" => Some(home.to_string_lossy().into_owned()),
                "PAPERCLIP_GITHUB_WEB_BASE_URL" | "PAPERCLIP_GITHUB_API_BASE_URL" => {
                    Some(base.clone())
                }
                _ => None,
            });
            let store = paperclip_db::Store::connect_memory().await.unwrap();
            let state = AppState::new(store, config.unwrap());
            let store = &state.store;
            let company = store.create_company("Company", prefix).await.unwrap().id;
            let project = Uuid::new_v4();
            run(
                &state,
                "INSERT INTO projects (id, company_id, name, status, created_at, updated_at) \
                 VALUES (?, ?, 'P', 'backlog', ?, ?)",
                &[&project.to_string(), &company.to_string(), AT, AT],
            )
            .await;
            let mut world = Self {
                ann: Actor::None,
                ben: Actor::None,
                ann_grant: Uuid::nil(),
                state,
                company,
                project,
                asked,
            };
            let ann = world.member("ann", "operator").await;
            let ben = world.member("ben", "operator").await;
            let own = world.connection("Own", "oauth", "per_user").await;
            let team = world.connection("Team", "api_key", "shared").await;
            world.ann_grant = world.grant(own, Some(ann), "ghu_ann", "ann").await;
            world.grant(own, Some(ben), "ghu_ben", "ben").await;
            let shared = world.grant(team, None, "ghp_team", "team").await;
            // The one of the team is for Ben alone.
            run(
                &world.state,
                "INSERT INTO connection_grant_members (id, company_id, grant_id, subject_type, \
                 subject_id, created_at) VALUES (?, ?, ?, 'user', ?, ?)",
                &[
                    &Uuid::new_v4().to_string(),
                    &company.to_string(),
                    &shared.to_string(),
                    &ben.to_string(),
                    AT,
                ],
            )
            .await;
            world.ann = signed_in(ann, company);
            world.ben = signed_in(ben, company);
            world
        }

        async fn member(&self, name: &str, role: &str) -> Uuid {
            let store = &self.state.store;
            let mail = format!("{name}@example.test");
            let user = store.create_user(name, &mail, None).await.unwrap().id;
            store
                .ensure_membership(self.company, "user", &user.to_string(), Some(role))
                .await
                .unwrap();
            user
        }

        async fn connection(&self, name: &str, auth: &str, policy: &str) -> Uuid {
            let (id, app) = (Uuid::new_v4().to_string(), Uuid::new_v4().to_string());
            let company = self.company.to_string();
            run(
                &self.state,
                "INSERT INTO tool_applications (id, company_id, name, type, created_at, \
                 updated_at) VALUES (?, ?, ?, 'rest_api', ?, ?)",
                &[&app, &company, name, AT, AT],
            )
            .await;
            run(
                &self.state,
                "INSERT INTO tool_connections (id, company_id, application_id, name, uid, \
                 transport, status, enabled, auth_kind, credential_policy, config, created_at, \
                 updated_at) VALUES (?, ?, ?, ?, ?, 'rest_api', 'active', 1, ?, ?, \
                 '{\"sourceTemplateKey\":\"github\"}', ?, ?)",
                &[&id, &company, &app, name, &id, auth, policy, AT, AT],
            )
            .await;
            run(
                &self.state,
                "INSERT INTO tool_connection_installs (id, company_id, connection_id, \
                 target_type, target_id, created_at) VALUES (?, ?, ?, 'company', ?, ?)",
                &[&Uuid::new_v4().to_string(), &company, &id, &company, AT],
            )
            .await;
            Uuid::parse_str(&id).unwrap()
        }

        /// The sign-in of this person, or of the organization.
        async fn grant(&self, of: Uuid, user: Option<Uuid>, token: &str, login: &str) -> Uuid {
            let (state, company) = (&self.state, self.company.to_string());
            let path = "oauth.access_token";
            let definition = format!("{of}.{path}");
            let user = user.map(|user| user.to_string());
            if user.is_some() {
                run(
                    state,
                    "INSERT OR IGNORE INTO user_secret_definitions (id, company_id, key, name, \
                     created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?)",
                    &[&definition, &company, &definition, &definition, AT, AT],
                )
                .await;
                run(
                    state,
                    "INSERT OR IGNORE INTO user_secret_declarations (id, company_id, \
                     user_secret_definition_id, target_type, target_id, config_path, env_key, \
                     created_at, updated_at) VALUES (?, ?, ?, 'tool_connection', ?, ?, 'T', ?, ?)",
                    &[
                        &definition,
                        &company,
                        &definition,
                        &of.to_string(),
                        path,
                        AT,
                        AT,
                    ],
                )
                .await;
            }
            let provider = global_provider(&state.config).unwrap();
            let sealed = provider.encrypt(&company, token).unwrap();
            let secret = paperclip_db::NewSecret {
                company_id: self.company,
                name: token.to_owned(),
                key: Some(token.to_owned()),
                scope: if user.is_some() { "user" } else { "company" }.to_owned(),
                value_sha256: sha256_hex(token),
                fingerprint_sha256: sha256_hex(&sealed),
                ciphertext: sealed,
                created_by_user_id: None,
                provider: Some("local_encrypted".to_owned()),
                description: None,
                external_ref: None,
                provider_config_id: None,
                owner_user_id: user.clone(),
                user_secret_definition_id: user.is_some().then_some(definition),
                owner_agent_id: None,
                owner_project_id: None,
                owner_plugin_id: None,
            };
            let secret = state.store.create_secret_wide(secret).await.unwrap().id;
            let refs = json!([{ "secretId": secret, "configPath": path }]).to_string();
            let tenant = json!({ "github": { "id": format!("id-{login}"), "login": login } });
            let id = Uuid::new_v4();
            let kind = if user.is_some() {
                "user"
            } else {
                "organization"
            };
            sqlx::query(
                "INSERT INTO connection_grants (id, company_id, connection_id, kind, \
                 subject_user_id, provider_tenant, credential_secret_refs, status, is_default, \
                 created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?, ?, 'active', 0, ?, ?)",
            )
            .bind(id.to_string())
            .bind(company)
            .bind(of.to_string())
            .bind(kind)
            .bind(user)
            .bind(tenant.to_string())
            .bind(refs)
            .bind(AT)
            .bind(AT)
            .execute(state.store.pool())
            .await
            .unwrap();
            id
        }

        /// An agent that works for this person: a task of the project, a run
        /// on it, and one without a task.
        async fn runs_for(&self, person: &Actor) -> (Uuid, Vec<Actor>) {
            let store = &self.state.store;
            let kind = paperclip_domain::AdapterType::new("process").unwrap();
            let role = paperclip_domain::AgentRole::Engineer;
            let settings = json!({});
            let agent =
                store.create_agent(self.company, "Worker", role, &kind, &settings, None, false);
            let agent = agent.await.unwrap().id;
            let task = Uuid::new_v4();
            let (company, project) = (self.company.to_string(), self.project.to_string());
            run(
                &self.state,
                "INSERT INTO issues (id, company_id, project_id, title, status, priority, \
                 created_at, updated_at) VALUES (?, ?, ?, 'T', 'todo', 'medium', ?, ?)",
                &[&task.to_string(), &company, &project, AT, AT],
            )
            .await;
            let person = person.browser_user_id().unwrap().to_string();
            let mut actors = Vec::new();
            for on_task in [true, false] {
                let id = Uuid::new_v4();
                sqlx::query(
                    "INSERT INTO heartbeat_runs (id, company_id, agent_id, status, scope_kind, \
                     issue_id, responsible_user_id, created_at, updated_at) \
                     VALUES (?, ?, ?, 'running', ?, ?, ?, ?, ?)",
                )
                .bind(id.to_string())
                .bind(&company)
                .bind(agent.to_string())
                .bind(if on_task { "issue" } else { "company" })
                .bind(on_task.then(|| task.to_string()))
                .bind(&person)
                .bind(AT)
                .bind(AT)
                .execute(store.pool())
                .await
                .unwrap();
                actors.push(Actor::Agent {
                    agent_id: agent,
                    company_id: self.company,
                    responsible_user_id: person.clone(),
                    run_id: Some(id),
                    relayed_human_user_id: None,
                });
            }
            (task, actors)
        }

        async fn list(&self, actor: &Actor) -> Result<Value, ApiError> {
            let company = Path(self.company.to_string());
            let list = list_repositories(State(self.state.clone()), actor.clone(), company).await?;
            Ok(json!(list.0))
        }

        async fn choose(&self, actor: &Actor, ids: &[&str]) -> Result<Value, ApiError> {
            let body = ChoiceBody {
                repository_ids: ids.iter().map(|id| (*id).to_owned()).collect(),
            };
            let project = Path(self.project.to_string());
            let state = State(self.state.clone());
            let done = choose_repositories(state, actor.clone(), project, Json(body)).await?;
            Ok(done.0)
        }

        async fn authorize(&self, actor: &Actor, grant: Option<Uuid>) -> Result<Value, ApiError> {
            let project = Path(self.project.to_string());
            let state = State(self.state.clone());
            let body = Json(AuthorizationBody { grant_id: grant });
            let done = set_authorization(state, actor.clone(), project, body).await?;
            Ok(done.0)
        }
    }

    fn names(list: &Value) -> Vec<&str> {
        let all = list["repositories"].as_array().unwrap();
        all.iter()
            .map(|one| one["fullName"].as_str().unwrap())
            .collect()
    }

    #[tokio::test]
    async fn everybody_sees_what_their_own_sign_ins_reach() {
        let world = World::new("PRLA").await;
        let list = world.list(&world.ann).await.unwrap();
        assert_eq!(names(&list), ["acme/secret", "Acme/widgets"]);
        assert_eq!(list["connectionCount"], 1);
        assert_eq!(list["failedConnectionCount"], 0);
        assert_eq!(list["repositories"][0]["private"], true);
        assert_eq!(list["repositories"][0]["id"], "11");
        assert_eq!(list["repositories"][0]["ownerType"], "personal");
        // Nothing was asked of the installation that is suspended.
        let asked = world.asked.lock().unwrap().clone();
        assert!(!asked.iter().any(|path| path.contains("installations/2")));
        assert!(asked.contains(&"/user/installations?per_page=100&page=1".to_owned()));

        let list = world.list(&world.ben).await.unwrap();
        assert_eq!(names(&list), ["Acme/widgets", "ben/own"]);
        assert_eq!(
            list["repositories"][0]["connections"]
                .as_array()
                .unwrap()
                .len(),
            2
        );

        // Those who may not use credentials, and those who are no members.
        let viewer = signed_in(world.member("vic", "viewer").await, world.company);
        let guest = signed_in(Uuid::new_v4(), world.company);
        let mut admin = signed_in(Uuid::new_v4(), world.company);
        if let Actor::Board { instance_admin, .. } = &mut admin {
            *instance_admin = true;
        }
        for actor in [viewer, guest, admin] {
            let list = world.list(&actor).await.unwrap();
            assert_eq!(
                (names(&list).len(), &list["connectionCount"]),
                (0, &json!(0))
            );
        }
        // One GitHub does not take any more is counted, and says no more.
        let path = "UPDATE connection_grants SET credential_secret_refs = '[]' WHERE id = ?";
        run(&world.state, path, &[&world.ann_grant.to_string()]).await;
        let list = world.list(&world.ann).await.unwrap();
        assert_eq!(
            (names(&list).len(), &list["failedConnectionCount"]),
            (0, &json!(1))
        );
        // It takes nothing from the others.
        let path = "UPDATE tool_connections SET auth_kind = 'oauth' WHERE name = 'Team'";
        run(&world.state, path, &[]).await;
        let list = world.list(&world.ben).await.unwrap();
        assert_eq!(names(&list), ["Acme/widgets", "ben/own"]);
        assert_eq!(list["connectionCount"], 2);
        assert_eq!(list["failedConnectionCount"], 1);
    }

    /// Whoever an agent works for did not let it use what is theirs alone.
    #[tokio::test]
    async fn an_agent_sees_what_the_organization_reaches() {
        let world = World::new("PRLD").await;
        let (_, actors) = world.runs_for(&world.ben).await;
        let list = world.list(&actors[0]).await.unwrap();
        assert_eq!(names(&list), ["Acme/widgets"]);
        assert_eq!(list["connections"][0]["name"], "Team");
        assert_eq!(list["connectionCount"], 1);
        let refused = world.list(&actors[1]).await;
        assert!(matches!(refused, Err(ApiError::Forbidden(_))));
    }

    /// What a private repository of a project is fetched with.
    #[tokio::test]
    async fn a_project_uses_the_sign_in_it_was_given() {
        let world = World::new("PRLE").await;
        let store = &world.state.store;
        // The agent works for somebody else than who gave it.
        let (task, actors) = world.runs_for(&world.ben).await;
        let Actor::Agent {
            agent_id, run_id, ..
        } = &actors[0]
        else {
            panic!("no agent");
        };
        let agent = store.get_agent(*agent_id).await.unwrap();
        let work = store.get_run(run_id.unwrap()).await.unwrap();
        let task = store.get_issue(task).await.unwrap();
        world.choose(&world.ann, &["11"]).await.unwrap();
        let folders = store.folders_of_task(world.company, task.id).await.unwrap();
        let mut secret = folders[0].clone();
        assert_eq!(secret.repository_id.as_deref(), Some("11"));
        // Sign-ins of another GitHub are not for this one.
        assert!(GitHubAccess::of(&world.state).is_none());
        let github = GitHubAccess {
            shared: world.state.skill_scan_shared.clone(),
            api_base: world.state.config.github_api_base_url.clone(),
            provider: global_provider(&world.state.config).unwrap(),
            local: false,
        };
        let home = std::env::temp_dir();
        let host = RunHost::at(&home).with_github(Some(github));
        let address = "https://github.com/acme/secret";
        assert_eq!(host.address_of(&secret).as_deref(), Some(address));
        let never = CancellationToken::new();
        let checkouts = Checkouts {
            store,
            host: &host,
            agent: &agent,
            run: &work,
            issue: &task,
            until: tokio::time::Instant::now() + std::time::Duration::from_secs(60),
            cancelled: &never,
        };
        let refused = async |of: &TaskFolder, address: &str| {
            let found = checkouts.login(of, address).await;
            found.unwrap_err().to_string()
        };
        let none = "Let the project use a GitHub sign-in";
        assert!(refused(&secret, address).await.contains(none));
        world
            .authorize(&world.ann, Some(world.ann_grant))
            .await
            .unwrap();
        let login = checkouts.login(&secret, address).await.unwrap();
        assert!(login == Login::new(address, "ghu_ann"));
        // Another one of that name is not what was chosen, and one it does
        // not reach is not fetched with it.
        secret.repository_id = Some("99".to_owned());
        let why = refused(&secret, address).await;
        assert!(why.contains("another repository"), "{why}");
        // An address somebody wrote, as an agent can, is not one chosen.
        secret.repository_id = None;
        let why = refused(&secret, address).await;
        assert!(why.contains("chosen from the list"), "{why}");
        secret.repository_id = Some("11".to_owned());
        let why = refused(&secret, "https://github.com/acme/other").await;
        assert!(why.contains("does not reach it"), "{why}");
        // Nothing of it is used once any of this is over.
        for (over, back) in [
            (
                "UPDATE projects SET archived_at = '2026-01-01T00:00:00.000Z'",
                "UPDATE projects SET archived_at = NULL",
            ),
            (
                "UPDATE company_memberships SET membership_role = 'viewer'",
                "UPDATE company_memberships SET membership_role = 'operator'",
            ),
            (
                "UPDATE tool_connections SET enabled = 0",
                "UPDATE tool_connections SET enabled = 1",
            ),
            (
                "UPDATE connection_grants SET status = 'revoked'",
                "UPDATE connection_grants SET status = 'active'",
            ),
        ] {
            run(&world.state, over, &[]).await;
            assert!(refused(&secret, address).await.contains(none), "{over}");
            run(&world.state, back, &[]).await;
            assert!(checkouts.login(&secret, address).await.is_ok(), "{back}");
        }
        // Nor for a project its giver cannot see any more.
        let hide = "UPDATE projects SET visibility = 'private'";
        run(&world.state, hide, &[]).await;
        assert!(refused(&secret, address).await.contains(none));
        run(&world.state, "UPDATE projects SET visibility = 'open'", &[]).await;
        assert!(checkouts.login(&secret, address).await.is_ok());
        // Nor for work that is not trusted, which gets no checkout either.
        let low = json!({ "authorizationPolicy": { "trustPreset": "low_trust_review" } });
        let trust = "UPDATE agents SET permissions = ?";
        run(&world.state, trust, &[&low.to_string()]).await;
        let why = refused(&secret, address).await;
        assert!(why.contains("work is trusted"), "{why}");
        let why = checkouts.have(&secret, address, false).await.err().unwrap();
        assert!(why.to_string().contains("work is trusted"), "{why}");
    }

    /// What a repository is fetched with that somebody chose for one task.
    #[tokio::test]
    async fn a_task_gets_what_a_person_chose_for_it() {
        let world = World::new("PRLF").await;
        let store = &world.state.store;
        let company = world.company;
        let (task, actors) = world.runs_for(&world.ben).await;
        let issue = store.get_issue(task).await.unwrap();
        let choose = async |actor: &Actor| {
            crate::routes_task_workspace::chosen_from_list(&world.state, actor, &issue, "11").await
        };
        let (url, by_ann) = choose(&world.ann).await.unwrap();
        assert_eq!(url, "https://github.com/acme/secret");
        // Nobody else, no key of hers, and not where the run would refuse her.
        let mut key = world.ann.clone();
        if let Actor::Board { source, .. } = &mut key {
            *source = BoardSource::BoardKey;
        }
        for actor in [&world.ben, &actors[0], &key] {
            let refused = choose(actor).await;
            assert!(matches!(refused, Err(ApiError::Forbidden(_))));
        }
        let hide = "UPDATE issues SET visibility = 'private'";
        run(&world.state, hide, &[]).await;
        let refused = choose(&world.ann).await;
        assert!(matches!(refused, Err(ApiError::Forbidden(_))));
        run(&world.state, "UPDATE issues SET visibility = 'open'", &[]).await;
        let Actor::Agent {
            agent_id, run_id, ..
        } = &actors[0]
        else {
            panic!("no agent");
        };
        let agent = store.get_agent(*agent_id).await.unwrap();
        let work = store.get_run(run_id.unwrap()).await.unwrap();
        let mut github = GitHubAccess {
            shared: world.state.skill_scan_shared.clone(),
            api_base: world.state.config.github_api_base_url.clone(),
            provider: global_provider(&world.state.config).unwrap(),
            local: false,
        };
        let home = std::env::temp_dir();
        let host = RunHost::at(&home).with_github(Some(github.clone()));
        github.local = true;
        let local = RunHost::at(&home).with_github(Some(github));
        let never = CancellationToken::new();
        let fetching = |host| Fetching {
            store,
            agent: &agent,
            run: &work,
            issue: &issue,
            until: tokio::time::Instant::now() + std::time::Duration::from_secs(60),
            cancelled: &never,
            host,
        };
        let ask = async |key: &str, chosen: Option<ChosenBy>| {
            let asked = AskedRepository {
                company_id: company,
                issue_id: task,
                place: RepositoryPlace::Task(task),
                identity: url.clone(),
                url: url.clone(),
                relative_path: "x".to_owned(),
                reference: "HEAD".to_owned(),
                key: key.to_owned(),
                chosen,
                absent_since: None,
            };
            let answer = store.ask_for_repository(&asked).await?;
            Ok::<_, StoreError>(answer.repository().clone())
        };
        let refused = async |wanted: &WorkspaceRepository| {
            let found = fetching(&host).login(wanted).await;
            found.unwrap_err().to_string()
        };
        // An address alone, as an agent can give it, uses nobody's sign-in.
        let written = ask("a", None).await.unwrap();
        let why = refused(&written).await;
        assert!(why.contains("can choose it from the list"), "{why}");
        store
            .leave_repository(written.id, Some("repository_preparation_failed"))
            .await
            .unwrap();
        // Chosen later, the same request goes on with it, and stays so.
        let chosen = ask("b", Some(by_ann.clone())).await.unwrap();
        assert_eq!((chosen.id, &*chosen.state), (written.id, "pending"));
        let same = ask("c", None).await.unwrap();
        assert_eq!(same.chosen_by_user_id.as_ref(), Some(&by_ann.user_id));
        // A run does not begin with what was read before it was chosen, and
        // nobody else is taken for it while it is fetched.
        assert!(!store.begin_repository(&written).await.unwrap());
        assert!(store.begin_repository(&chosen).await.unwrap());
        let by_ben = ChosenBy {
            user_id: world.ben.browser_user_id().unwrap().to_string(),
            ..by_ann
        };
        let refused_now = ask("d", Some(by_ben)).await;
        assert!(matches!(refused_now, Err(StoreError::Conflict(_))));
        let login = fetching(&host).login(&chosen).await.unwrap();
        assert!(login == Login::new(&url, "ghu_ann"));
        let mut other = chosen.clone();
        other.catalog_repository_id = Some("99".to_owned());
        let why = refused(&other).await;
        assert!(why.contains("another repository"), "{why}");
        // Ben does not reach it, and a board without users is only there on a
        // local installation.
        other.catalog_repository_id = Some("11".to_owned());
        other.chosen_by_user_id = Some(world.ben.browser_user_id().unwrap().to_string());
        let why = refused(&other).await;
        assert!(why.contains("does not reach it"), "{why}");
        other.chosen_by_user_id = Some(LOCAL_BOARD.to_owned());
        let gone = "cannot use it here any more";
        assert!(refused(&other).await.contains(gone));
        let found = fetching(&local).login(&other).await;
        assert!(!found.unwrap_err().to_string().contains(gone));
        // Nor once whoever chose it is gone, signed out, or sees no task.
        for (over, back) in [
            (
                "UPDATE company_memberships SET status = 'archived'",
                "UPDATE company_memberships SET status = 'active'",
            ),
            (
                "UPDATE connection_grants SET status = 'revoked'",
                "UPDATE connection_grants SET status = 'active'",
            ),
            (
                "UPDATE issues SET visibility = 'private'",
                "UPDATE issues SET visibility = 'open'",
            ),
            (
                "UPDATE agents SET permissions = \
                 '{\"authorizationPolicy\":{\"trustPreset\":\"low_trust_review\"}}'",
                "UPDATE agents SET permissions = '{}'",
            ),
        ] {
            run(&world.state, over, &[]).await;
            assert!(fetching(&host).login(&chosen).await.is_err(), "{over}");
            run(&world.state, back, &[]).await;
            assert!(fetching(&host).login(&chosen).await.is_ok(), "{back}");
        }
    }

    #[tokio::test]
    async fn a_project_has_the_repositories_somebody_chose() {
        let world = World::new("PRLB").await;
        let project = world.choose(&world.ann, &["11", "12", "11"]).await.unwrap();
        let all = project["workspaces"].as_array().unwrap();
        assert_eq!(all.len(), 2);
        assert_eq!(all[0]["repoUrl"], "https://github.com/acme/secret");
        assert_eq!(
            all[0]["metadata"],
            json!({
                "githubRepositoryId": "11",
                "githubRepositoryUrl": "https://github.com/acme/secret",
                "githubRepositoryPrivate": true,
            })
        );
        // Ben does not reach the first one. It can stay, and nothing else he
        // does not reach can come.
        let project = world.choose(&world.ben, &["11", "13"]).await.unwrap();
        let all = project["workspaces"].as_array().unwrap();
        let named: Vec<_> = all
            .iter()
            .map(|one| one["name"].as_str().unwrap())
            .collect();
        assert_eq!(named, ["acme/secret", "ben/own"]);
        world.choose(&world.ben, &["13"]).await.unwrap();
        for ids in [["13", "11"], ["13", "x"]] {
            let refused = world.choose(&world.ben, &ids).await;
            assert!(
                matches!(refused, Err(ApiError::Validation(_))),
                "{refused:?}"
            );
        }
        // Nor does a key of hers choose.
        let mut key = world.ann.clone();
        if let Actor::Board { source, .. } = &mut key {
            *source = BoardSource::BoardKey;
        }
        assert!(matches!(
            world.choose(&key, &["11"]).await,
            Err(ApiError::Forbidden(_))
        ));
        let viewer = signed_in(world.member("vic", "viewer").await, world.company);
        assert!(matches!(
            world.choose(&viewer, &[]).await,
            Err(ApiError::Forbidden(_))
        ));
        let project = world.choose(&world.ann, &[]).await.unwrap();
        assert_eq!(project["workspaces"], json!([]));
    }

    #[tokio::test]
    async fn a_project_begins_with_repositories() {
        let world = World::new("PRLG").await;
        let sent = async |actor: &Actor, body: Value| {
            FirstRepositories::sent(&world.state, actor, world.company, &body).await
        };
        assert!(
            sent(&world.ann, json!({ "name": "x" }))
                .await
                .unwrap()
                .is_none()
        );
        let site = "https://github.com/acme/site";
        let body = json!({ "repositoryIds": ["11"],
            "repositoryUrls": [site, "https://github.com/Acme/site.git", "https://github.com/ACME/secret"] });
        let found = sent(&world.ann, body.clone()).await.unwrap().unwrap();
        let told = json!([
            { "id": "11", "name": "acme/secret", "url": "https://github.com/acme/secret" },
            { "id": site, "url": site },
        ]);
        assert_eq!(found.told(), told);
        // Without any, no right is asked for.
        let viewer = signed_in(world.member("vic", "viewer").await, world.company);
        let none = json!({ "repositoryIds": [], "repositoryUrls": [] });
        assert!(sent(&viewer, none).await.unwrap().is_none());
        assert!(sent(&viewer, body.clone()).await.is_err());
        let new = NewProject {
            name: "New".to_owned(),
            repositories: Some(found.taken()),
            ..Default::default()
        };
        let nobody = IssueCreator::default();
        let store = &world.state.store;
        let made = store.make_project(world.company, &new, &nobody).await;
        let ProjectMade::New(_, all) = made.unwrap() else {
            panic!("it is new");
        };
        let all: Vec<_> = all.into_iter().map(shown).collect();
        let of = |key: &str| all.iter().map(|one| one[key].clone()).collect::<Vec<_>>();
        assert_eq!(of("name"), ["acme/secret", "acme/site"]);
        assert_eq!(all[0]["metadata"]["githubRepositoryId"], "11");
        // An address is no choice from the list.
        assert_eq!(all[1]["metadata"], Value::Null);
        assert_eq!(all[1]["repoUrl"], site);
        // Nobody begins with one they do not reach, nor an agent from the list.
        let (_, actors) = world.runs_for(&world.ann).await;
        assert!(matches!(
            sent(&world.ben, body.clone()).await,
            Err(ApiError::Validation(_))
        ));
        assert!(sent(&actors[0], body).await.is_err());
        for odd in [
            json!({ "repositoryUrls": ["https://example.test/a/b"] }),
            json!({ "repositoryIds": [], "workspace": {} }),
            json!({ "repositoryIds": ["x"] }),
            json!({ "repositoryIds": "11" }),
        ] {
            let refused = sent(&world.ann, odd).await;
            assert!(matches!(refused, Err(ApiError::Validation(_))));
        }
    }

    #[tokio::test]
    async fn a_sign_in_is_given_to_a_project_by_whom_it_belongs_to() {
        let world = World::new("PRLC").await;
        let grant = world.ann_grant;
        let given = world.authorize(&world.ann, Some(grant)).await.unwrap();
        assert_eq!(given["grantId"], json!(grant));
        assert_eq!(given["options"][0]["login"], "ann");
        assert_eq!(given["options"].as_array().unwrap().len(), 1);
        // Not by somebody else, and not by a key, also when it is hers.
        let refused = world.authorize(&world.ben, Some(grant)).await;
        assert!(matches!(refused, Err(ApiError::Forbidden(_))));
        let mut key = world.ann.clone();
        if let Actor::Board { source, .. } = &mut key {
            *source = BoardSource::BoardKey;
        }
        let refused = world.authorize(&key, Some(grant)).await;
        assert!(matches!(refused, Err(ApiError::Forbidden(_))));
        // It is not for another account she signs in with.
        let tenant = "UPDATE connection_grants SET provider_tenant = ? WHERE id = ?";
        let other = json!({ "github": { "id": "id-new", "login": "ann2" } }).to_string();
        run(&world.state, tenant, &[&other, &grant.to_string()]).await;
        let read = async || {
            let (state, id) = (State(world.state.clone()), Path(world.project.to_string()));
            let read = read_authorization(state, world.ben.clone(), id).await;
            read.unwrap().0["grantId"].clone()
        };
        assert_eq!(read().await, Value::Null);
        world.authorize(&world.ann, Some(grant)).await.unwrap();
        assert_eq!(read().await, json!(grant));
        // Everybody who may change the project can take it back.
        world.authorize(&world.ben, None).await.unwrap();
        assert_eq!(read().await, Value::Null);
        // Nor after they signed out, or left.
        world.authorize(&world.ann, Some(grant)).await.unwrap();
        for (gone, back) in [
            (
                "UPDATE connection_grants SET status = 'revoked' WHERE kind = 'user'",
                "UPDATE connection_grants SET status = 'active' WHERE kind = 'user'",
            ),
            (
                "UPDATE company_memberships SET status = 'archived'",
                "UPDATE company_memberships SET status = 'active'",
            ),
        ] {
            let read = async || {
                let store = &world.state.store;
                let read = store.project_git_authorization(world.company, world.project);
                read.await.unwrap().is_some()
            };
            assert!(read().await);
            run(&world.state, gone, &[]).await;
            assert!(!read().await, "{gone}");
            run(&world.state, back, &[]).await;
        }
        // What was taken back stays so when they sign in again.
        let config = json!({ "sourceTemplateKey": "github", "oauth": { "clientId": "c" } });
        let path = "UPDATE tool_connections SET config = ? WHERE name = 'Own'";
        run(&world.state, path, &[&config.to_string()]).await;
        run(
            &world.state,
            "UPDATE connection_grants SET status = 'revoked' WHERE id = ?",
            &[&grant.to_string()],
        )
        .await;
        let store = &world.state.store;
        let own = store.list_tool_connections(world.company).await.unwrap();
        let own = own.iter().find(|one| one.name == "Own").unwrap().id;
        let sealed = global_provider(&world.state.config).unwrap();
        let sealed = sealed.encrypt(&world.company.to_string(), "ghu_ann");
        let sealed = sealed.unwrap();
        let again = paperclip_db::CompleteGithubSigninInput {
            company_id: world.company,
            connection_id: own,
            actor_user_id: world.ann.browser_user_id().unwrap().to_string(),
            expected_client_id: "c".to_owned(),
            expected_policy: "per_user".to_owned(),
            access: paperclip_db::CompleteGithubSigninSecret {
                value_sha256: sha256_hex("ghu_ann"),
                fingerprint_sha256: sha256_hex(&sealed),
                ciphertext: sealed,
            },
            refresh: None,
            access_expires_at: None,
            refresh_expires_at: None,
            github_id: "id-new".to_owned(),
            github_login: "ann2".to_owned(),
            now: AT.to_owned(),
        };
        let again = store.complete_github_oauth_signin(&again).await.unwrap();
        assert_eq!(
            again,
            paperclip_db::CompleteGithubSigninOutcome::Connected {
                grant_id: grant.to_string()
            }
        );
        assert_eq!(read().await, Value::Null);
        world.authorize(&world.ann, Some(grant)).await.unwrap();
        assert_eq!(read().await, json!(grant));
        // Only through a connection the whole company has.
        run(&world.state, "DELETE FROM tool_connection_installs", &[]).await;
        let refused = world.authorize(&world.ann, Some(grant)).await;
        assert!(matches!(refused, Err(ApiError::Forbidden(_))));
    }
}
