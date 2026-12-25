//! Whether the programs of agents are signed in on this machine, and signing
//! in to Claude there (P47).

use std::path::Path as FilePath;
use std::time::Duration;

use axum::extract::{Path, Query, State};
use axum::http::HeaderValue;
use axum::http::header::CACHE_CONTROL;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use paperclip_adapters::shell_job::{ProgramJob, run_program_job};
use paperclip_db::{StoreError, UserSecretDefinitionRow};
use paperclip_domain::redaction::{REDACTED, redact_text};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::io::AsyncReadExt;
use tokio::sync::Semaphore;
use uuid::Uuid;

use crate::AppState;
use crate::auth::Actor;
use crate::error::ApiError;
use crate::routes_adapters::concrete;
use crate::routes_core::{fetch_agent, path_uuid, require_agent_manager};
use crate::routes_issues::board_user_id;
use crate::routes_privacy::note_change;
use crate::services::heartbeat::{config_env, ensure_home_env};

/// The personal secret that a sign-in to Claude is kept in (TS
/// `CLAUDE_CODE_OAUTH_DEFINITION`).
const CLAUDE_TOKEN: &str = "CLAUDE_CODE_OAUTH_TOKEN";
const CLAUDE_TOKEN_NAME: &str = "Claude Code OAuth token";
const NO_TOKEN: &str = "Setup-token login session not found.";
/// The file with the sign-in of Codex is a few kilobytes.
const MOST_OF_CODEX: u64 = 64 * 1024;
/// So long somebody has to sign in, in the browser.
const SIGN_IN_TIME: Duration = Duration::from_secs(5 * 60);
/// It is one account for the whole machine.
static SIGNING_IN: Semaphore = Semaphore::const_new(1);

pub fn routes() -> Router<AppState> {
    Router::new()
        .route(
            "/api/companies/{cid}/adapters/{type}/auth-signal",
            get(auth_signal),
        )
        .route(
            "/api/companies/{cid}/claude-oauth-token-status",
            get(claude_token),
        )
        .route("/api/agents/{id}/claude-login", post(claude_login))
}

/// An answer that nobody in between keeps.
fn fresh(answer: impl IntoResponse) -> Response {
    let mut answer = answer.into_response();
    let headers = answer.headers_mut();
    headers.insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    answer
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SignalQuery {
    environment_id: Option<String>,
}

/// `GET …/adapters/{type}/auth-signal`: `present`, `absent` or `unknown`.
/// Nothing is started or called for it.
async fn auth_signal(
    State(state): State<AppState>,
    actor: Actor,
    Path((cid, type_id)): Path<(String, String)>,
    Query(query): Query<SignalQuery>,
) -> Result<Response, ApiError> {
    let company = path_uuid(&cid)?;
    require_agent_manager(&state, &actor, company).await?;
    let type_id = concrete(&type_id)?;
    let mut is_here = true;
    if let Some(id) = query.environment_id.filter(|id| !id.trim().is_empty()) {
        let found = match id.trim().parse() {
            Ok(id) => state.store.get_environment(id).await?,
            Err(_) => None,
        };
        let found = found.ok_or_else(|| ApiError::not_found("Environment not found"))?;
        is_here = found.driver == "local";
    }
    let found = match type_id {
        // This machine says nothing about another.
        _ if !is_here => None,
        "claude_local" => match token_of(&state, company, &board_user_id(&actor)).await {
            Ok(token) => Some(token.is_some()),
            Err(err) => {
                tracing::warn!(%err, "whether Claude is signed in is not known");
                None
            }
        },
        "codex_local" => match state.adapter_models.home() {
            Some(home) => Some(is_codex_signed_in(&home.join(".codex/auth.json")).await),
            None => None,
        },
        _ => None,
    };
    let status = match found {
        Some(true) => "present",
        Some(false) => "absent",
        None => "unknown",
    };
    Ok(fresh(Json(json!({ "status": status }))))
}

/// The secret in which this person keeps their sign-in to Claude, and its
/// version.
async fn token_of(
    state: &AppState,
    company: Uuid,
    person: &str,
) -> Result<Option<(Uuid, i64)>, StoreError> {
    let store = &state.store;
    let kept = store.get_user_secret_definition_by_key(company, CLAUDE_TOKEN);
    let is_ours = |kept: &UserSecretDefinitionRow| {
        kept.name == CLAUDE_TOKEN_NAME
            && kept.provider == "local_encrypted"
            && kept.managed_mode == "paperclip_managed"
            && kept.status == "active"
    };
    let Some(kept) = kept.await?.filter(is_ours) else {
        return Ok(None);
    };
    let value = store
        .get_user_secret_value(company, person, kept.id)
        .await?;
    Ok(value.map(|value| (value.id, value.version)))
}

/// Whether Codex has a key or an account in this file (TS
/// `hasUsableAuthPayload`).
async fn is_codex_signed_in(file: &FilePath) -> bool {
    let Ok(file) = tokio::fs::File::open(file).await else {
        return false;
    };
    let mut text = Vec::new();
    if file
        .take(MOST_OF_CODEX)
        .read_to_end(&mut text)
        .await
        .is_err()
    {
        return false;
    }
    let kept: Value = serde_json::from_slice(&text).unwrap_or_default();
    let is_set = |value: &Value| value.as_str().is_some_and(|set| !set.trim().is_empty());
    let tokens = &kept["tokens"];
    let has_token = ["id_token", "access_token", "refresh_token"]
        .iter()
        .any(|name| is_set(&tokens[*name]));
    is_set(&kept["OPENAI_API_KEY"]) || (has_token && is_set(&tokens["account_id"]))
}

/// `GET …/claude-oauth-token-status`: which secret holds the sign-in to Claude
/// of whoever asks. It looks the same for who has none and who is no member.
async fn claude_token(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid): Path<String>,
) -> Result<Response, ApiError> {
    actor.require_board()?;
    let company = path_uuid(&cid)?;
    let kept = match actor.can_access_company(company) {
        true => token_of(&state, company, &board_user_id(&actor)).await?,
        false => None,
    };
    Ok(match kept {
        Some((id, version)) => fresh(Json(json!({ "secretId": id, "latestVersion": version }))),
        None => fresh(ApiError::not_found(NO_TOKEN)),
    })
}

/// `POST /api/agents/{id}/claude-login`: start the sign-in of Claude Code on
/// this machine, as for this agent, and wait until it ends. All agents that
/// have no key use that account, so that it is for administrators.
async fn claude_login(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
) -> Result<Response, ApiError> {
    let agent = fetch_agent(&state.store, path_uuid(&id)?).await?;
    actor.require_company(agent.company_id)?;
    actor.require_instance_admin()?;
    if agent.adapter_type.as_str() != "claude_local" {
        return Err(ApiError::bad_request(
            "Login is only supported for claude_local agents",
        ));
    }
    let Ok(_turn) = SIGNING_IN.try_acquire() else {
        return Err(ApiError::conflict(
            "Somebody is signing in to Claude on this machine already",
        ));
    };
    let command = agent.adapter_config["command"].as_str().map(str::trim);
    let command = command.filter(|command| !command.is_empty());
    // Where its runs look for it (`signs_in_at_home`). It needs none of the secrets for that.
    let mut env = config_env(&agent.adapter_config);
    let home = state.adapter_models.home();
    let own_home = home
        .as_ref()
        .map(|home| home.to_string_lossy().into_owned());
    ensure_home_env(&mut env, true, own_home);
    if let Ok(path) = std::env::var("PATH") {
        env.entry("PATH".to_owned()).or_insert(path);
    }
    // Filed first, as whoever asked can go away meanwhile.
    note_change(
        &state,
        &actor,
        agent.company_id,
        "agent.claude_login_started",
        ("agent", agent.id),
        &json!({}),
    )
    .await;
    let mut hidden: Vec<String> = env
        .iter()
        .filter(|(name, value)| value.len() >= 4 && !["HOME", "PATH"].contains(&name.as_str()))
        .map(|(_, value)| value.clone())
        .collect();
    // One can begin with another.
    hidden.sort_by_key(|value| std::cmp::Reverse(value.len()));
    let told = |said: &str| {
        let said = hidden
            .iter()
            .fold(said.to_owned(), |said, value| said.replace(value, REDACTED));
        redact_text(&said)
    };
    let done = run_program_job(ProgramJob {
        program: command.unwrap_or("claude").to_owned(),
        args: vec!["login".to_owned()],
        cwd: home.unwrap_or_else(|| "/".into()),
        env,
        timeout: SIGN_IN_TIME,
        stop: state.shutdown.clone(),
    });
    let done = done.await.map_err(|err| {
        tracing::warn!(%err, agent = %agent.id, "the sign-in to Claude does not start");
        ApiError::validation("Claude Code could not be started on this machine")
    })?;
    let said = format!("{}\n{}", done.stdout.text, done.stderr.text);
    Ok(fresh(Json(json!({
        "exitCode": done.exit_code,
        "signal": null,
        "timedOut": done.timed_out,
        "loginUrl": address_in(&said),
        "stdout": told(&done.stdout.text),
        "stderr": told(&done.stderr.text),
    }))))
}

/// The address to sign in at (TS `extractClaudeLoginUrl`, which loses all that
/// comes after a question mark).
fn address_in(said: &str) -> Option<&str> {
    let ends = |one: char| one.is_whitespace() || one.is_control() || "'\"`<>()[]{}".contains(one);
    let mut found = said.split(ends).filter_map(|word| {
        let start = word.find("https://").or_else(|| word.find("http://"))?;
        let address = word[start..].trim_end_matches(['.', '!', ',', '?', ';', ':']);
        (!address.ends_with("//")).then_some(address)
    });
    let is_theirs = |address: &&str| {
        let of = ["claude", "anthropic", "auth"];
        of.iter().any(|of| address.contains(of))
    };
    let first = found.clone().next();
    found.find(is_theirs).or(first)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::routes_summary_slots::tests::{World, status_of};
    use crate::services::adapter_models::AdapterModels;

    async fn told(answer: Response) -> Value {
        assert_eq!(answer.headers()[CACHE_CONTROL], "no-store");
        let body = axum::body::to_bytes(answer.into_body(), usize::MAX).await;
        serde_json::from_slice(&body.unwrap()).unwrap()
    }

    impl World {
        async fn signal(&self, type_id: &str, environment: Option<&str>) -> Value {
            let at = Path((self.company.to_string(), type_id.to_owned()));
            let environment_id = environment.map(str::to_owned);
            let query = Query(SignalQuery { environment_id });
            let answer = auth_signal(State(self.state.clone()), self.ann.clone(), at, query);
            told(answer.await.unwrap()).await["status"].clone()
        }

        async fn token(&self, by: &Actor, company: Uuid) -> Response {
            let at = Path(company.to_string());
            let answer = claude_token(State(self.state.clone()), by.clone(), at);
            answer.await.unwrap()
        }
    }

    #[test]
    fn the_address_is_whole() {
        let said = "See https://example.test/help. Open \u{1b}[4mhttps://claude.ai/oauth\
                    ?code=true&state=a,b\u{1b}[0m to go on!";
        assert_eq!(
            address_in(said),
            Some("https://claude.ai/oauth?code=true&state=a,b")
        );
        assert_eq!(
            address_in("(http://localhost:1/x)."),
            Some("http://localhost:1/x")
        );
        assert_eq!(address_in("no https:// here"), None);
    }

    #[tokio::test]
    async fn what_is_signed_in_is_told() {
        let mut w = World::new().await;
        let home = std::env::temp_dir().join(format!("p47-{}", Uuid::new_v4()));
        std::fs::create_dir_all(home.join(".codex")).unwrap();
        let env = [("HOME".to_owned(), home.to_str().unwrap().to_owned())];
        w.state.adapter_models = Arc::new(AdapterModels::new(env.into()));

        // Only who may make agents is told.
        let at = Path((w.company.to_string(), "codex_local".to_owned()));
        let environment_id = None;
        let query = Query(SignalQuery { environment_id });
        w.run(
            "UPDATE company_memberships SET membership_role = 'viewer'",
            &[],
        )
        .await;
        let refused = auth_signal(State(w.state.clone()), w.ann.clone(), at, query).await;
        assert_eq!(status_of(refused), 403);
        w.run(
            "UPDATE company_memberships SET membership_role = 'owner'",
            &[],
        )
        .await;

        assert_eq!(w.signal("codex_local", None).await, "absent");
        for (kept, status) in [
            ("{", "absent"),
            (r#"{"OPENAI_API_KEY":" "}"#, "absent"),
            (r#"{"tokens":{"access_token":"t"}}"#, "absent"),
            (r#"{"OPENAI_API_KEY":"k"}"#, "present"),
            (
                r#"{"tokens":{"access_token":"t","account_id":"a"}}"#,
                "present",
            ),
        ] {
            std::fs::write(home.join(".codex/auth.json"), kept).unwrap();
            assert_eq!(w.signal("codex_local", None).await, status, "{kept}");
        }
        assert_eq!(w.signal("pi_local", None).await, "unknown");
        let nothing = json!({});
        let elsewhere = w.state.store.create_environment(
            "Far",
            None,
            "ssh",
            Some("active"),
            &nothing,
            &nothing,
            &nothing,
        );
        let elsewhere = elsewhere.await.unwrap().id.to_string();
        assert_eq!(w.signal("codex_local", Some(&elsewhere)).await, "unknown");
        std::fs::remove_dir_all(home).unwrap();
    }

    #[tokio::test]
    async fn everybody_finds_only_their_own_token() {
        let w = World::new().await;
        w.run(
            "UPDATE company_memberships SET membership_role = 'owner'",
            &[],
        )
        .await;
        assert_eq!(w.token(&w.ann, w.company).await.status(), 404);
        assert_eq!(w.signal("claude_local", None).await, "absent");
        let (company, kept) = (w.company.to_string(), Uuid::new_v4().to_string());
        let (secret, at) = (Uuid::new_v4().to_string(), "2026-01-01T00:00:00Z");
        w.run(
            "INSERT INTO user_secret_definitions (id, company_id, key, name, created_at, \
             updated_at) VALUES (?, ?, ?, ?, ?, ?)",
            &[&kept, &company, CLAUDE_TOKEN, CLAUDE_TOKEN_NAME, at, at],
        )
        .await;
        w.run(
            "INSERT INTO company_secrets (id, company_id, name, scope, ciphertext, version, \
             created_at, updated_at, owner_user_id, user_secret_definition_id) \
             VALUES (?, ?, 'Claude', 'user', 'x', 3, ?, ?, ?, ?)",
            &[&secret, &company, at, at, &board_user_id(&w.ann), &kept],
        )
        .await;
        let found = told(w.token(&w.ann, w.company).await).await;
        assert_eq!(found, json!({ "secretId": secret, "latestVersion": 3 }));
        assert_eq!(w.signal("claude_local", None).await, "present");
        assert_eq!(w.token(&w.ben, w.company).await.status(), 404);
        assert_eq!(w.token(&w.ann, Uuid::new_v4()).await.status(), 404);

        // Somebody else's secret with the same key is none.
        w.run("UPDATE user_secret_definitions SET name = 'Other'", &[])
            .await;
        assert_eq!(w.token(&w.ann, w.company).await.status(), 404);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn an_administrator_signs_in_to_claude() {
        use std::os::unix::fs::PermissionsExt;
        let mut w = World::new().await;
        let home = std::env::temp_dir().join(format!("p47-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&home).unwrap();
        let env = [("HOME".to_owned(), home.to_str().unwrap().to_owned())];
        w.state.adapter_models = Arc::new(AdapterModels::new(env.into()));
        let program = home.join("claude");
        let does = "#!/bin/sh\necho \"$1 $HOME $PLAIN\"\n\
                    echo 'Open https://claude.ai/oauth?state=1' >&2\nexit 3\n";
        std::fs::write(&program, does).unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
        let mut admin = w.ann.clone();
        if let Actor::Board { instance_admin, .. } = &mut admin {
            *instance_admin = true;
        }
        let login = |by: &Actor| {
            let at = Path(w.writer.to_string());
            claude_login(State(w.state.clone()), by.clone(), at)
        };
        w.run("UPDATE agents SET adapter_type = 'process'", &[])
            .await;
        assert_eq!(status_of(login(&admin).await), 400);
        let config = json!({ "command": program, "env": { "PLAIN": "hidden" } });
        w.run(
            "UPDATE agents SET adapter_type = 'claude_local', adapter_config = ?",
            &[&config.to_string()],
        )
        .await;
        assert_eq!(status_of(login(&w.ann).await), 403);
        let told = told(login(&admin).await.unwrap()).await;
        assert_eq!(told["exitCode"], 3, "{told}");
        assert_eq!(told["timedOut"], false);
        assert_eq!(told["loginUrl"], "https://claude.ai/oauth?state=1");
        let said = format!("login {} {REDACTED}\n", home.display());
        assert_eq!(told["stdout"], said);
        std::fs::remove_file(&program).unwrap();
        assert_eq!(status_of(login(&admin).await), 422);
        std::fs::remove_dir_all(home).unwrap();
    }
}
