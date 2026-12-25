//! Signing in to a plan of an AI provider with its program on this server
//! (P75; TS `routes/ai-connections.ts`, `/ai-connections/local…` and
//! `/ai-connections/login…`).

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use paperclip_db::fmt_time;
use paperclip_db::plan_sign_ins::PlanSignIn;
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::AppState;
use crate::auth::Actor;
use crate::error::ApiError;
use crate::routes_ai_connections::{
    AiPrincipal, CreateInput, HandlerResult, ai_guard, canonical_uuid, company_path_uuid,
    encrypted, no_store_json, parse_target, require_create_access, saved_json, to_save,
};
use crate::routes_privacy::note_change;
use crate::services::plan_sign_ins as attempts;

const NOT_FOUND: &str = "Local sign-in attempt not found.";
const NOT_FOR_IT: &str = "Local sign-in attempt not found for this connection.";
/// As long as TS lets the code of Claude be.
const LONGEST_CODE: usize = 512;

pub fn routes() -> Router<AppState> {
    Router::new()
        .route(
            "/api/companies/{companyId}/ai-connections/local/attempts",
            post(start),
        )
        .route(
            "/api/companies/{companyId}/ai-connections/local/attempts/{sessionId}",
            delete(cancel),
        )
        .route(
            "/api/companies/{companyId}/ai-connections/local/attempts/{sessionId}/code",
            post(give_code),
        )
        .route(
            "/api/companies/{companyId}/ai-connections/local/check",
            post(check),
        )
        .route(
            "/api/companies/{companyId}/ai-connections/local",
            post(complete),
        )
        .route(
            "/api/companies/{companyId}/ai-connections/login/{sessionId}",
            get(what_came_of_it),
        )
        .route(
            "/api/companies/{companyId}/ai-connections/login/{sessionId}/setup",
            get(what_it_is_for),
        )
}

fn require_offered(state: &AppState) -> Result<(), ApiError> {
    if attempts::is_offered(state) {
        return Ok(());
    }
    Err(ApiError::validation(
        "Server-host subscription sign-in is unavailable on this hosted instance. Choose a \
         supported sign-in environment or use an API key.",
    ))
}

/// The account that somebody wants to sign in to.
struct Wish {
    company: Uuid,
    who: AiPrincipal,
    account: CreateInput,
    /// The same as TS keeps it.
    intent: Value,
}

/// Read what is asked for, and see whether they may have it.
async fn wish(
    state: &AppState,
    actor: &Actor,
    company: &str,
    body: &Map<String, Value>,
) -> Result<Wish, ApiError> {
    let company = company_path_uuid(company)?;
    let who = ai_guard(&state.store, actor, company, true).await?;
    let account = parse_target(body)?;
    require_offered(state)?;
    require_create_access(state, actor, company, &who, &account).await?;
    let mut intent = json!({
        "provider": account.provider,
        "method": account.method,
        "name": account.name,
        "ownership": if account.personal { "personal" } else { "shared" },
        "agentIds": account.agent_ids,
        "allAgents": account.all_agents,
    });
    if let Some(connection) = account.connection_id {
        intent["connectionId"] = json!(connection);
    }
    Ok(Wish {
        company,
        who,
        account,
        intent,
    })
}

fn object(body: Value) -> Result<Map<String, Value>, ApiError> {
    match body {
        Value::Object(body) => Ok(body),
        _ => Err(ApiError::validation("Body must be an object")),
    }
}

fn attempt_id(raw: &str) -> Result<Uuid, ApiError> {
    canonical_uuid(raw).ok_or_else(|| ApiError::validation("Invalid sessionId"))
}

/// `POST …/local/attempts`: start the program of the provider, or go on with
/// what the person began.
async fn start(
    State(state): State<AppState>,
    actor: Actor,
    Path(company): Path<String>,
    Json(body): Json<Value>,
) -> HandlerResult {
    let mut body = object(body)?;
    let restart = match body.remove("restart") {
        None => false,
        Some(Value::Bool(restart)) => restart,
        Some(_) => return Err(ApiError::validation("Invalid restart")),
    };
    let wish = wish(&state, &actor, &company, &body).await?;
    let wanted = attempts::Wanted {
        company: wish.company,
        person: wish.who.person.clone(),
        provider: wish.account.provider.clone(),
        intent: wish.intent,
    };
    let begun = attempts::start(&state, wanted, restart).await?;
    if let Some(replaced) = &begun.replaced {
        note(&state, &actor, replaced, "cancelled").await;
    }
    if begun.is_new {
        note(&state, &actor, &begun.attempt, "started").await;
    }
    let begun = begun.attempt;
    let mut told = json!({ "sessionId": begun.id, "expiresAt": fmt_time(begun.expires_at) });
    if matches!(actor, Actor::Agent { .. }) {
        let company = state.store.get_company(wish.company).await?;
        // An agent can only ask for it.
        told["requiredUserAction"] = json!({
            "kind": "authenticate",
            "userId": wish.who.person,
            "resource": { "type": "ai_login", "id": begun.id, "companyId": wish.company },
            "setupPath": format!("/{}/apps/connect?aiLogin={}", company.issue_prefix, begun.id),
            "reason": "Complete the provider sign-in for this saved AI account.",
            "continuation":
                "Inspect this saved setup after the addressed user completes the required step.",
        });
    }
    Ok(no_store_json(StatusCode::CREATED, told))
}

async fn note(state: &AppState, actor: &Actor, of: &PlanSignIn, what: &str) {
    let action = format!("ai_connection.local_login_{what}");
    let details = json!({ "provider": of.provider });
    let entity = ("adapter_auth_session", of.id);
    note_change(state, actor, of.company, &action, entity, &details).await;
}

/// The attempt that a body names, when it is for the account it names too.
async fn named(
    state: &AppState,
    wish: &Wish,
    session: Option<Value>,
) -> Result<PlanSignIn, ApiError> {
    let id = match session {
        None => {
            return Err(ApiError::validation(
                "Start browser sign-in for this connection before connecting.",
            ));
        }
        Some(id) => id.as_str().and_then(canonical_uuid),
    };
    let id = id.ok_or_else(|| ApiError::validation("Invalid localSessionId"))?;
    let found = state.store.plan_sign_in(wish.company, &wish.who.person, id);
    found
        .await?
        .filter(|found| attempts::is_same(&found.intent, &wish.intent))
        .ok_or_else(|| ApiError::not_found(NOT_FOR_IT))
}

/// `POST …/local/check`: how far the person is. Nothing is saved.
async fn check(
    State(state): State<AppState>,
    actor: Actor,
    Path(company): Path<String>,
    Json(body): Json<Value>,
) -> HandlerResult {
    let mut body = object(body)?;
    let session = body.remove("localSessionId");
    let wish = wish(&state, &actor, &company, &body).await?;
    let found = named(&state, &wish, session).await?;
    let told = attempts::look(&state, &found).await?;
    Ok(no_store_json(StatusCode::OK, told))
}

/// `POST …/local`: save the account that the person signed in to. Asked again,
/// it tells the same.
async fn complete(
    State(state): State<AppState>,
    actor: Actor,
    Path(company): Path<String>,
    Json(body): Json<Value>,
) -> HandlerResult {
    let mut body = object(body)?;
    let session = body.remove("localSessionId");
    let wanted = wish(&state, &actor, &company, &body).await?;
    let found = named(&state, &wanted, session).await?;
    if let Some(saved) = found.saved {
        return Ok(no_store_json(StatusCode::CREATED, saved_json(saved)));
    }
    if !found.is_open() {
        return Err(attempts::over());
    }
    let credential = match attempts::verified(&state, &found).await {
        Ok(credential) => credential,
        Err(err) => {
            // Asked twice at once, the other one can have saved it by now.
            let found = state
                .store
                .plan_sign_in(found.company, &found.person, found.id)
                .await?;
            let saved = found.and_then(|found| found.saved).ok_or(err)?;
            return Ok(no_store_json(StatusCode::CREATED, saved_json(saved)));
        }
    };
    let credential = encrypted(&state, wanted.company, &credential)?;
    // The provider may take seconds; authority must still hold.
    let wanted = wish(&state, &actor, &company, &body).await?;
    let mut account = to_save(
        (wanted.company, &wanted.who, &actor),
        wanted.account,
        Some(credential),
        found.created_at,
    );
    account.is_signed_in_apart = true;
    let saved = attempts::save(&state, found.id, account).await?;
    let saved = crate::routes_ai_connections::outcome(saved.ok_or_else(attempts::over)?)?;
    Ok(no_store_json(StatusCode::CREATED, saved_json(saved)))
}

/// The attempt of whoever asks, by the id in the path.
async fn own(
    state: &AppState,
    actor: &Actor,
    (company, id): (&str, &str),
    changes: bool,
) -> Result<Option<PlanSignIn>, ApiError> {
    let company = company_path_uuid(company)?;
    let who = ai_guard(&state.store, actor, company, changes).await?;
    let id = attempt_id(id)?;
    Ok(state.store.plan_sign_in(company, &who.person, id).await?)
}

/// `DELETE …/local/attempts/{id}`
async fn cancel(
    State(state): State<AppState>,
    actor: Actor,
    Path((company, id)): Path<(String, String)>,
) -> HandlerResult {
    let found = own(&state, &actor, (&company, &id), true).await?;
    let found = found.ok_or_else(|| ApiError::not_found(NOT_FOUND))?;
    if attempts::cancel(&state, found.id).await? {
        note(&state, &actor, &found, "cancelled").await;
    }
    Ok(no_store_json(StatusCode::OK, json!({ "ok": true })))
}

/// `POST …/local/attempts/{id}/code`: the code that the page of Claude showed.
/// Only the person has it.
async fn give_code(
    State(state): State<AppState>,
    actor: Actor,
    Path((company, id)): Path<(String, String)>,
    Json(body): Json<Value>,
) -> HandlerResult {
    actor.require_board()?;
    let found = own(&state, &actor, (&company, &id), true).await?;
    require_offered(&state)?;
    let mut body = object(body)?;
    let code = body.remove("browserCode");
    let is_code = |code: &str| {
        (1..=LONGEST_CODE).contains(&code.len()) && code.bytes().all(|sign| sign.is_ascii_graphic())
    };
    let code = match code {
        Some(Value::String(code)) if body.is_empty() && is_code(&code) => code,
        _ => return Err(ApiError::validation("The browser code is invalid.")),
    };
    let found = found.filter(|found| found.provider == "anthropic");
    let found = found.ok_or_else(|| ApiError::not_found(NOT_FOUND))?;
    attempts::give_code(&state, &found, code)?;
    note(&state, &actor, &found, "code_submitted").await;
    Ok(no_store_json(StatusCode::OK, json!({ "ok": true })))
}

/// `GET …/login/{id}`: the account that came of it.
async fn what_came_of_it(
    State(state): State<AppState>,
    actor: Actor,
    Path((company, id)): Path<(String, String)>,
) -> HandlerResult {
    let found = own(&state, &actor, (&company, &id), false).await?;
    let saved = found.and_then(|found| found.saved);
    let saved = saved.ok_or_else(|| ApiError::not_found("The login has not saved a connection"))?;
    Ok(no_store_json(StatusCode::OK, saved_json(saved)))
}

/// `GET …/login/{id}/setup`: what it is for, for a person whom an agent asked to
/// sign in.
async fn what_it_is_for(
    State(state): State<AppState>,
    actor: Actor,
    Path((company, id)): Path<(String, String)>,
) -> HandlerResult {
    let found = own(&state, &actor, (&company, &id), false).await?;
    let is_of_use = |found: &PlanSignIn| {
        found.is_open() || (found.saved.is_some() && found.expires_at > paperclip_domain::now())
    };
    let found = found.filter(is_of_use);
    let found = found.ok_or_else(|| ApiError::not_found("Saved sign-in is no longer available"))?;
    let (connection, grant) = found.saved.unzip();
    Ok(no_store_json(
        StatusCode::OK,
        json!({
            "sessionId": found.id,
            "intent": found.intent,
            "environmentId": found.environment,
            "status": found.status,
            "connectionId": connection,
            "grantId": grant,
        }),
    ))
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use std::os::unix::fs::PermissionsExt;
    use std::sync::Arc;
    use std::time::Duration;

    use super::*;
    use crate::config::DeploymentMode;
    use crate::routes_ai_connections::tests::{accept_all, stored_key};
    use crate::routes_summary_slots::tests::World;
    use crate::services::adapter_models::AdapterModels;
    use crate::services::plan_sign_ins::tests::{
        at_work, has_folder, look_again, put_folder, time_is_up,
    };

    const TOKEN: &str = "sk-ant-oat01-abcdefghijklmnopqrstuvwxyz0123456789";

    /// A world where the program of a provider does this.
    async fn world(name: &str, does: &str) -> World {
        let mut w = World::new().await;
        accept_all(&mut w.state);
        let folder = w.state.config.paperclip_home.join("programs");
        std::fs::create_dir_all(&folder).unwrap();
        let program = folder.join(name);
        std::fs::write(&program, format!("#!/bin/sh\n{does}\n")).unwrap();
        std::fs::set_permissions(&program, PermissionsExt::from_mode(0o755)).unwrap();
        let env = [
            ("PATH", format!("{}:/usr/bin:/bin", folder.display())),
            ("HOME", folder.display().to_string()),
            ("ANTHROPIC_API_KEY", "of-the-server".to_owned()),
        ];
        let env = env.map(|(key, value)| (key.to_owned(), value)).into();
        w.state.adapter_models = Arc::new(AdapterModels::new(env));
        w
    }

    fn mine(provider: &str) -> Value {
        json!({
            "provider": provider, "method": "subscription", "name": " Mine ",
            "ownership": "personal",
        })
    }

    fn with(mut body: Value, key: &str, value: impl Into<Value>) -> Value {
        body[key] = value.into();
        body
    }

    async fn told(answer: HandlerResult) -> Result<Value, ApiError> {
        let answer = answer?;
        assert_eq!(answer.headers()["cache-control"], "no-store");
        let body = axum::body::to_bytes(answer.into_body(), usize::MAX).await;
        Ok(serde_json::from_slice(&body.unwrap()).unwrap())
    }

    impl World {
        async fn begins(&self, by: &Actor, body: Value) -> Result<Value, ApiError> {
            let at = Path(self.company.to_string());
            told(start(State(self.state.clone()), by.clone(), at, Json(body)).await).await
        }

        async fn checks(&self, by: &Actor, body: Value) -> Result<Value, ApiError> {
            let at = Path(self.company.to_string());
            told(check(State(self.state.clone()), by.clone(), at, Json(body)).await).await
        }

        async fn is_saved(&self, by: &Actor, body: Value) -> Result<Value, ApiError> {
            let at = Path(self.company.to_string());
            told(complete(State(self.state.clone()), by.clone(), at, Json(body)).await).await
        }

        async fn types(&self, by: &Actor, id: &Value, code: &str) -> Result<Value, ApiError> {
            let at = Path((self.company.to_string(), id.as_str().unwrap().to_owned()));
            let body = Json(json!({ "browserCode": code }));
            told(give_code(State(self.state.clone()), by.clone(), at, body).await).await
        }

        async fn calls_off(&self, by: &Actor, id: &Value) -> Result<Value, ApiError> {
            let at = Path((self.company.to_string(), id.as_str().unwrap().to_owned()));
            told(cancel(State(self.state.clone()), by.clone(), at).await).await
        }

        /// Check until it tells this.
        async fn waits_for(&self, body: &Value, is: impl Fn(&Value) -> bool) -> Value {
            for _ in 0..400 {
                let told = self.checks(&self.ann, body.clone()).await.unwrap();
                if is(&told) {
                    return told;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            panic!("it does not come to that");
        }
    }

    /// As Claude does it: a link, a field for the code, and the token.
    const CLAUDE: &str = "env > \"$HOME/env.txt\"; echo \"$@\" >> \"$HOME/env.txt\"
        echo 'Use the url below to sign in'
        echo 'https://claude.ai/oauth/authorize?code=true&state=st'
        echo 'Paste code here if prompted'
        read -r code
        if [ \"$code\" = 'good#st' ]; then
          echo 'Your OAuth token (valid for 1 year):'
          echo 'sk-ant-oat01-abcdefghijklmnopqrstuvwxyz0123456789'
          echo 'Store this token securely.'
        else echo 'OAuth error: no'; sleep 20; fi";

    #[tokio::test]
    async fn somebody_signs_in_to_claude() {
        let w = world("claude", CLAUDE).await;
        let begun = w.begins(&w.ann, mine("anthropic")).await.unwrap();
        let id = begun["sessionId"].clone();
        let body = with(mine("anthropic"), "localSessionId", id.clone());
        let has_link = |told: &Value| told["authorizationUrl"].is_string();
        let seen = w.waits_for(&body, has_link).await;
        assert_eq!(seen["status"], "sign_in_required");
        assert_eq!(
            seen["authorizationUrl"],
            "https://claude.ai/oauth/authorize?code=true&state=st"
        );
        let at = Path((w.company.to_string(), id.as_str().unwrap().to_owned()));
        let setup = what_it_is_for(State(w.state.clone()), w.ann.clone(), at).await;
        let setup = told(setup).await.unwrap();
        assert_eq!(setup["intent"]["name"], "Mine");
        assert_eq!(setup["status"], "waiting_for_user");
        // It finds nothing of the server's own.
        let home = w.state.config.paperclip_home.join("programs");
        let env = std::fs::read_to_string(home.join("env.txt")).unwrap();
        assert!(env.contains("setup-token\n") && env.contains("CLAUDE_CONFIG_DIR="));
        assert!(!env.contains("of-the-server"), "{env}");
        // Coming back is no new one, and nobody else sees it.
        let again = w.begins(&w.ann, mine("anthropic")).await.unwrap();
        assert_eq!(again["sessionId"], id);
        assert_eq!(
            w.checks(&w.ben, body.clone()).await.unwrap_err().status(),
            404
        );
        assert_eq!(w.types(&w.ben, &id, "x").await.unwrap_err().status(), 404);
        let other = with(body.clone(), "ownership", "shared");
        assert!(w.checks(&w.ann, other).await.is_err());
        // Not before the person is signed in.
        assert_eq!(
            w.is_saved(&w.ann, body.clone()).await.unwrap_err().status(),
            422
        );
        assert_eq!(w.types(&w.ann, &id, "a b").await.unwrap_err().status(), 422);

        w.types(&w.ann, &id, "good#st").await.unwrap();
        assert!(w.types(&w.ann, &id, "good#st").await.is_err());
        w.waits_for(&body, |told| told["status"] == "ready").await;
        let saved = w.is_saved(&w.ann, body.clone()).await.unwrap();
        let grant = saved["grantId"].as_str().unwrap();
        assert_eq!(stored_key(&w.state, w.company, grant).await.1, TOKEN);
        let key = id.as_str().unwrap();
        assert!(!has_folder(&w.state, key));
        assert_eq!(w.is_saved(&w.ann, body.clone()).await.unwrap(), saved);
        let seen = w.checks(&w.ann, body).await.unwrap();
        assert_eq!(seen["status"], "expired");
        let at = Path((w.company.to_string(), key.to_owned()));
        let came = what_came_of_it(State(w.state.clone()), w.ann.clone(), at).await;
        assert_eq!(told(came).await.unwrap(), saved);
    }

    #[tokio::test]
    async fn a_code_that_is_wrong_is_told() {
        let w = world("claude", CLAUDE).await;
        for (code, why) in [
            ("good#other", "different sign-in"),
            ("bad", "could not finish"),
        ] {
            let body = with(mine("anthropic"), "restart", true);
            let id = w.begins(&w.ann, body).await.unwrap()["sessionId"].clone();
            let body = with(mine("anthropic"), "localSessionId", id.clone());
            w.waits_for(&body, |told| told["authorizationUrl"].is_string())
                .await;
            w.types(&w.ann, &id, code).await.unwrap();
            let told = w.waits_for(&body, |told| told["error"].is_string()).await;
            assert!(told["error"].as_str().unwrap().contains(why), "{told}");
        }
    }

    const GROK: &str = "stty -icanon -echo
        printf 'Choose a sign-in method\\n> Sign in with Grok Build\\n  Sign in \
                        with Grok\\n\\nSelect'
        dd bs=1 count=4 2>/dev/null | od -An -c > \"$HOME/typed.txt\"
        echo 'Open:'
        echo 'https://cursor.com/loginDeepControl?challenge=0123456789abcdef&uuid=096b46be-1111-4222-84a8-7a0b4c6b2ba8'
        umask 077
        while [ ! -f \"$HOME/go\" ]; do sleep 0.05; done
        echo '{\"x::1\":{\"key\":\"k\",\"refresh_token\":\"r\"}}' > \"$GROK_HOME/auth.json\"";

    #[tokio::test]
    async fn somebody_signs_in_to_grok_for_all() {
        let w = world("grok", GROK).await;
        let body = with(mine("xai"), "ownership", "shared");
        assert_eq!(
            w.begins(&w.ann, body.clone()).await.unwrap_err().status(),
            403
        );
        w.run(
            "UPDATE company_memberships SET membership_role = 'admin'",
            &[],
        )
        .await;
        let id = w.begins(&w.ann, body.clone()).await.unwrap()["sessionId"].clone();
        let body = with(body, "localSessionId", id.clone());
        w.waits_for(&body, |told| told["authorizationUrl"].is_string())
            .await;
        // Only Claude takes a code.
        assert_eq!(w.types(&w.ann, &id, "x").await.unwrap_err().status(), 404);
        let home = w.state.config.paperclip_home.join("programs");
        let typed = std::fs::read_to_string(home.join("typed.txt")).unwrap();
        assert!(typed.contains("033") && typed.contains('B'), "{typed}");
        std::fs::write(home.join("go"), "").unwrap();
        w.waits_for(&body, |told| told["status"] == "ready").await;
        let saved = w.is_saved(&w.ann, body).await.unwrap();
        let grant = saved["grantId"].as_str().unwrap();
        let kept = stored_key(&w.state, w.company, grant).await.1;
        assert!(kept.contains("refresh_token"), "{kept}");
        let config: String = sqlx::query_scalar("SELECT config FROM tool_connections")
            .fetch_one(w.state.store.pool())
            .await
            .unwrap();
        assert!(
            config.contains("\"aiIsolatedSubscription\":true"),
            "{config}"
        );
    }

    #[tokio::test]
    async fn an_attempt_ends_when_it_is_called_off_or_too_late() {
        let w = world("codex", "echo waits; exec sleep 60").await;
        let first = w.begins(&w.ann, mine("openai")).await.unwrap()["sessionId"].clone();
        let other = with(mine("openai"), "allAgents", true);
        w.run(
            "UPDATE company_memberships SET membership_role = 'admin'",
            &[],
        )
        .await;
        // It is for another account, so that it has to be asked for.
        assert_eq!(
            w.begins(&w.ann, other.clone()).await.unwrap_err().status(),
            422
        );
        let other = with(other, "restart", true);
        let second = w.begins(&w.ann, other).await.unwrap()["sessionId"].clone();
        assert_ne!(first, second);
        let (one, two) = (first.as_str().unwrap(), second.as_str().unwrap());
        assert!(!has_folder(&w.state, one) && has_folder(&w.state, two));
        let body = with(mine("openai"), "localSessionId", first.clone());
        let told = w.checks(&w.ann, body).await.unwrap();
        assert_eq!(told["status"], "expired");
        assert_eq!(
            w.calls_off(&w.ben, &second).await.unwrap_err().status(),
            404
        );
        w.calls_off(&w.ann, &second).await.unwrap();
        assert!(!has_folder(&w.state, two));
        w.calls_off(&w.ann, &second).await.unwrap();

        let third = w.begins(&w.ann, mine("openai")).await.unwrap()["sessionId"].clone();
        let id = third.as_str().unwrap();
        time_is_up(&w.state, id).await;
        assert!(!has_folder(&w.state, id));
        let body = with(mine("openai"), "localSessionId", third.clone());
        assert_eq!(w.is_saved(&w.ann, body).await.unwrap_err().status(), 422);
    }

    /// Whoever asked for it is gone before it is done.
    #[tokio::test]
    async fn an_attempt_goes_on_when_nobody_waits_for_the_answer() {
        let w = world("codex", "echo waits; exec sleep 60").await;
        for polls in 1..12 {
            let mut asked = Box::pin(w.begins(&w.ann, mine("openai")));
            for _ in 0..polls {
                let one = std::future::poll_fn(|cx| {
                    std::task::Poll::Ready(asked.as_mut().poll(cx).is_ready())
                });
                if one.await {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(3)).await;
            }
            drop(asked);
            let id = w.begins(&w.ann, mine("openai")).await.unwrap()["sessionId"].clone();
            let body = with(mine("openai"), "localSessionId", id.clone());
            let told = w.checks(&w.ann, body).await.unwrap();
            assert!(told.get("error").is_none(), "{told}");
            // Only the program is left of all that was asked for.
            for _ in 0..400 {
                if w.state.workspace_jobs.len() == 1 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            w.calls_off(&w.ann, &id).await.unwrap();
            assert_eq!(at_work(&w.state), 0);
            assert!(!has_folder(&w.state, id.as_str().unwrap()));
        }
    }

    #[tokio::test]
    async fn two_at_once_get_the_same_attempt() {
        let w = world("codex", "echo waits; exec sleep 60").await;
        let (one, two) = tokio::join!(
            w.begins(&w.ann, mine("openai")),
            w.begins(&w.ann, mine("openai"))
        );
        let (one, two) = (one.unwrap(), two.unwrap());
        assert_eq!(one["sessionId"], two["sessionId"]);
        assert_eq!(at_work(&w.state), 1);
        let count = "SELECT COUNT(*) FROM activity_log WHERE action = \
                     'ai_connection.local_login_started'";
        let started: i64 = sqlx::query_scalar(count)
            .fetch_one(w.state.store.pool())
            .await
            .unwrap();
        assert_eq!(started, 1);
        w.calls_off(&w.ann, &one["sessionId"]).await.unwrap();
    }

    #[tokio::test]
    async fn what_an_attempt_had_goes_also_later() {
        let w = world("claude", CLAUDE).await;
        let id = w.begins(&w.ann, mine("anthropic")).await.unwrap()["sessionId"].clone();
        let body = with(mine("anthropic"), "localSessionId", id.clone());
        w.waits_for(&body, |told| told["authorizationUrl"].is_string())
            .await;
        w.types(&w.ann, &id, "good#st").await.unwrap();
        w.waits_for(&body, |told| told["status"] == "ready").await;
        let (one, two) = tokio::join!(
            w.is_saved(&w.ann, body.clone()),
            w.is_saved(&w.ann, body.clone())
        );
        assert_eq!(one.unwrap(), two.unwrap());
        assert_eq!(at_work(&w.state), 0);
        // As when the server ended in between.
        let id = id.as_str().unwrap();
        put_folder(&w.state, id);
        look_again(&w.state).await;
        assert!(!has_folder(&w.state, id));
    }

    #[tokio::test]
    async fn it_is_not_offered_everywhere_nor_for_everything() {
        let mut w = world("other", "exit 0").await;
        let google = w.begins(&w.ann, mine("google")).await.unwrap_err();
        assert_eq!(google.status(), 422);
        for (key, value) in [
            ("method", json!("api_key")),
            ("apiKey", json!("k")),
            ("restart", json!(1)),
            ("name", json!(" ")),
        ] {
            let body = with(mine("openai"), key, value);
            assert_eq!(
                w.begins(&w.ann, body).await.unwrap_err().status(),
                422,
                "{key}"
            );
        }
        // The program is not there.
        let id = w.begins(&w.ann, mine("openai")).await.unwrap()["sessionId"].clone();
        let body = with(mine("openai"), "localSessionId", id);
        let told = w.waits_for(&body, |told| told["error"].is_string()).await;
        assert!(
            told["error"].as_str().unwrap().contains("requires Codex"),
            "{told}"
        );
        w.state.config.deployment_mode = DeploymentMode::Authenticated;
        w.state.config.deployment_exposure = "public".to_owned();
        w.state.trusted_runtime_host = None;
        assert_eq!(
            w.begins(&w.ann, mine("openai")).await.unwrap_err().status(),
            422
        );
        assert!(!attempts::is_offered(&w.state));
    }
}
