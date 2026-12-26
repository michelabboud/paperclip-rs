//! Where a company sends what its agents' programs tell about their runs
//! (P101; TS `routes/agent-observability.ts`). Plan:
//! `docs/plans/parity/p101-traces-of-runs.md`.

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::routing::{get, post};
use axum::{Json, Router};
use paperclip_db::agent_observability::{Credentials, NewObservability, Observability};
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::AppState;
use crate::auth::Actor;
use crate::error::ApiError;
use crate::routes_ai_connections::{AiPrincipal, ai_guard};
use crate::routes_core::path_uuid;
use crate::services::agent_files::to_the_end;
use crate::services::agent_observability::{
    Capture, Destination, Headers, Opener, as_kept, header_name, header_value, headers_fit, open,
    target, test,
};
use crate::services::secrets::global_provider;
use crate::ssrf::allow_private_for;

pub fn routes() -> Router<AppState> {
    let path = "/api/companies/{cid}/observability";
    Router::new()
        .route(path, get(read).put(save).delete(remove))
        .route("/api/companies/{cid}/observability/status", get(status))
        .route("/api/companies/{cid}/observability/test", post(try_it))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct SaveBody {
    expected_revision: Option<Uuid>,
    enabled: bool,
    #[serde(default)]
    capture: Capture,
    destination: Destination,
    credentials: Given,
}

/// What it is to sign in with. No Debug, as it has secrets.
#[derive(Deserialize)]
#[serde(
    tag = "mode",
    rename_all = "snake_case",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
enum Given {
    Keep {},
    Replace {
        api_key: Option<String>,
        headers: Option<Vec<GivenHeader>>,
    },
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GivenHeader {
    name: String,
    /// The one that is saved, when nothing is given.
    value: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct SeenBody {
    expected_revision: Uuid,
}

fn missing(word: &str, message: &str) -> ApiError {
    let status = StatusCode::UNPROCESSABLE_ENTITY;
    ApiError::detailed(status, message, word, json!({ "code": word }))
}

fn changed() -> ApiError {
    let word = "observability_revision_conflict";
    ApiError::detailed(
        StatusCode::CONFLICT,
        "Agent observability settings changed. Reload saved settings before saving again.",
        word,
        json!({ "code": word }),
    )
}

fn not_set_up() -> ApiError {
    ApiError::not_found("Agent observability is not configured")
}

/// A person of the company.
async fn person(state: &AppState, actor: &Actor, company: Uuid) -> Result<AiPrincipal, ApiError> {
    if matches!(actor, Actor::Agent { .. }) {
        return Err(ApiError::forbidden("Board access required"));
    }
    ai_guard(&state.store, actor, company, false).await
}

async fn manager(state: &AppState, actor: &Actor, company: Uuid) -> Result<String, ApiError> {
    let person = person(state, actor, company).await?;
    if !person.manager {
        return Err(ApiError::forbidden(
            "Manage connections permission is required",
        ));
    }
    Ok(person.person)
}

fn shown(saved: &Observability) -> Value {
    json!({
        "companyId": saved.company,
        "revision": saved.revision,
        "enabled": saved.enabled,
        "destination": saved.destination,
        "capture": saved.capture,
        "credentialsConfigured": saved.sealed.is_some(),
        "headerNames": saved.header_names,
        "updatedAt": saved.updated_at,
        "lastTest": saved.last_test,
    })
}

async fn read(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let company = path_uuid(&cid)?;
    let can_manage = person(&state, &actor, company).await?.manager;
    let saved = match can_manage {
        true => state.store.observability(company).await?,
        false => None,
    };
    Ok(Json(json!({
        "canManage": can_manage,
        "settings": saved.as_ref().map(shown),
    })))
}

/// For everybody in the company, agents too: whether, but not where.
async fn status(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let company = path_uuid(&cid)?;
    actor.require_company(company)?;
    let saved = state.store.observability(company).await?;
    let saved = saved.as_ref();
    let last = saved.and_then(|saved| saved.last_test.as_ref());
    Ok(Json(json!({
        "configured": saved.is_some(),
        "enabled": saved.is_some_and(|saved| saved.enabled),
        "provider": saved.map(|saved| &saved.destination["provider"]),
        "credentialsConfigured": saved.is_some_and(|saved| saved.sealed.is_some()),
        "updatedAt": saved.map(|saved| &saved.updated_at),
        "lastTest": last.map(|test| json!({
            "status": test["status"],
            "finishedAt": test["finishedAt"],
        })),
    })))
}

/// The headers that are given, with those that are saved where none is.
async fn headers_of(
    state: &AppState,
    person: &str,
    saved: Option<&Observability>,
    given: Vec<GivenHeader>,
) -> Result<Headers, ApiError> {
    let needs_saved = given.iter().any(|one| one.value.is_none());
    let had = match saved {
        Some(saved) if needs_saved => {
            let by = Opener {
                person: Some(person),
                ..Opener::default()
            };
            let provider = global_provider(&state.config);
            let opened = open(&state.store, provider, saved, &by).await;
            opened.map_err(|_| {
                let word = "observability_header_value_required";
                missing(
                    word,
                    "The saved credentials are unavailable. Enter them again",
                )
            })?
        }
        _ => Headers::new(),
    };
    let mut headers = Headers::new();
    for GivenHeader { name, value } in given {
        let name = header_name(&name).map_err(ApiError::validation)?;
        let value = value.or_else(|| had.get(&name).cloned()).ok_or_else(|| {
            let word = "observability_header_value_required";
            missing(word, "New or renamed headers require a value")
        })?;
        header_value(&value).map_err(ApiError::validation)?;
        if headers.insert(name, value).is_some() {
            return Err(ApiError::validation("Header names must be unique."));
        }
    }
    Ok(headers)
}

fn sealed(state: &AppState, company: Uuid, headers: &Headers) -> Result<Credentials, ApiError> {
    if headers.is_empty() {
        return Ok(Credentials::Nothing);
    }
    headers_fit(headers).map_err(ApiError::validation)?;
    let plain = as_kept(headers);
    let provider = global_provider(&state.config);
    let value = provider
        .and_then(|provider| provider.encrypt(&company.to_string(), &plain))
        .map_err(|err| ApiError::internal(err.to_string()))?;
    Ok(Credentials::Sealed {
        value,
        names: headers.keys().cloned().collect(),
    })
}

async fn save(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid): Path<String>,
    Json(body): Json<SaveBody>,
) -> Result<Json<Value>, ApiError> {
    const REQUIRED: &str = "observability_credentials_required";
    let company = path_uuid(&cid)?;
    let person = manager(&state, &actor, company).await?;
    let destination = body.destination.checked().map_err(ApiError::validation)?;
    let saved = state.store.observability(company).await?;
    if saved.as_ref().map(|saved| saved.revision) != body.expected_revision {
        return Err(changed());
    }
    let before = saved.as_ref().and_then(|saved| {
        let before = serde_json::from_value::<Destination>(saved.destination.clone());
        before.ok().map(|before| (saved, before))
    });
    // What was meant for one place is not sent to another.
    let is_same_kind = before
        .as_ref()
        .is_some_and(|(_, was)| was.is_braintrust() == destination.is_braintrust());
    let is_same_place = before
        .as_ref()
        .is_some_and(|(_, was)| was.is_same_place(&destination));
    let elsewhere = || {
        let again = "Re-enter every header value for the new endpoint, or remove the header";
        missing(REQUIRED, again)
    };
    let credentials = match (body.credentials, destination.is_braintrust()) {
        (Given::Keep {}, _) => {
            if !is_same_kind {
                let new = "Provide credentials when choosing a new destination";
                return Err(missing(REQUIRED, new));
            }
            let had = saved.as_ref().is_some_and(|it| !it.header_names.is_empty());
            if had && !is_same_place {
                return Err(elsewhere());
            }
            Credentials::Keep
        }
        (
            Given::Replace {
                api_key: Some(key),
                headers: None,
            },
            true,
        ) => {
            header_value(&key).map_err(ApiError::validation)?;
            let said = format!("Bearer {key}");
            header_value(&said).map_err(ApiError::validation)?;
            let headers = Headers::from([("authorization".to_owned(), said)]);
            sealed(&state, company, &headers)?
        }
        (
            Given::Replace {
                api_key: None,
                headers: Some(given),
            },
            false,
        ) => {
            let is_partial = given.iter().any(|one| one.value.is_none());
            if is_partial && is_same_kind && !is_same_place {
                return Err(elsewhere());
            }
            let saved = saved.as_ref().filter(|_| is_same_place);
            let headers = headers_of(&state, &person, saved, given).await?;
            sealed(&state, company, &headers)?
        }
        _ => {
            return Err(ApiError::validation(
                "credentials must have an apiKey for Braintrust, and headers for others",
            ));
        }
    };
    let has_key = match &credentials {
        Credentials::Keep => saved.as_ref().is_some_and(|saved| saved.sealed.is_some()),
        Credentials::Nothing => false,
        Credentials::Sealed { .. } => true,
    };
    if body.enabled && destination.is_braintrust() && !has_key {
        return Err(missing(REQUIRED, "Provide a Braintrust API key"));
    }
    let as_value = |value: Result<Value, serde_json::Error>| {
        value.map_err(|err| ApiError::internal(err.to_string()))
    };
    let destination = as_value(serde_json::to_value(&destination))?;
    let capture = as_value(serde_json::to_value(body.capture))?;
    let (seen, enabled) = (body.expected_revision, body.enabled);
    let saved = to_the_end(async move {
        let new = NewObservability {
            company,
            person: &person,
            seen,
            enabled,
            destination: &destination,
            capture: &capture,
            credentials,
        };
        let saved = state.store.save_observability(&new).await?;
        saved.ok_or_else(changed)
    })
    .await?;
    Ok(Json(
        json!({ "canManage": true, "settings": shown(&saved) }),
    ))
}

async fn remove(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid): Path<String>,
    Json(body): Json<SeenBody>,
) -> Result<Json<Value>, ApiError> {
    let company = path_uuid(&cid)?;
    let person = manager(&state, &actor, company).await?;
    let store = &state.store;
    let seen = body.expected_revision;
    if !store.remove_observability(company, &person, seen).await? {
        return Err(match store.observability(company).await? {
            Some(_) => changed(),
            None => not_set_up(),
        });
    }
    Ok(Json(json!({ "canManage": true, "settings": null })))
}

async fn try_it(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid): Path<String>,
    Json(body): Json<SeenBody>,
) -> Result<Json<Value>, ApiError> {
    let company = path_uuid(&cid)?;
    let person = manager(&state, &actor, company).await?;
    let store = &state.store;
    let saved = store.observability(company).await?.ok_or_else(not_set_up)?;
    if saved.revision != body.expected_revision {
        return Err(changed());
    }
    let by = Opener {
        person: Some(&person),
        ..Opener::default()
    };
    let found = target(store, global_provider(&state.config), &saved, &by).await;
    let allow_private = allow_private_for(&state.config);
    let receipt = test(company, saved.revision, &found, allow_private).await;
    let what = (saved.revision, &receipt);
    if !store
        .note_observability_test(company, &person, what)
        .await?
    {
        return Err(changed());
    }
    Ok(Json(receipt))
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use axum::http::HeaderMap;
    use paperclip_adapters::ExecCtx;
    use paperclip_domain::HeartbeatRunStatus;

    use super::*;
    use crate::routes_ai_connections::tests::post as save_account;
    use crate::routes_issues::board_user_id;
    use crate::routes_summary_slots::tests::{World, id_in, status_of};
    use crate::services::agent_observability::lend;
    use crate::services::run_accounts::tests::{names, own, works_for, world};

    /// What came to a receiver: where, with what key, and how long.
    type Came = Arc<Mutex<Vec<(String, String, usize)>>>;

    /// A receiver that takes logs and turns down one span.
    async fn receiver() -> (String, Came) {
        let came = Came::default();
        let kept = came.clone();
        let takes = |name: &'static str, answer: &'static [u8]| {
            let kept = kept.clone();
            post(
                move |headers: HeaderMap, body: axum::body::Bytes| async move {
                    let key = headers.get("x-key").and_then(|key| key.to_str().ok());
                    let one = (
                        name.to_owned(),
                        key.unwrap_or_default().to_owned(),
                        body.len(),
                    );
                    kept.lock().unwrap().push(one);
                    ([("content-type", "application/x-protobuf")], answer)
                },
            )
        };
        let app: Router = Router::new()
            .route("/in/v1/logs", takes("logs", b""))
            .route("/in/v1/traces", takes("traces", &[0x0a, 2, 0x08, 1]));
        let door = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let at = format!("http://{}/in/", door.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(door, app).await });
        (at, came)
    }

    impl World {
        /// Ann manages connections and Ben only reads.
        async fn with_connections() -> Self {
            let w = Self::new().await;
            for (person, role) in [(&w.ann, "admin"), (&w.ben, "viewer")] {
                let id = board_user_id(person);
                let store = &w.state.store;
                let joined = store.ensure_membership(w.company, "user", &id, Some(role));
                joined.await.unwrap();
            }
            w
        }

        async fn sends_to(&self, by: &Actor, body: Value) -> Result<Value, ApiError> {
            let body = serde_json::from_value(body);
            let body = body.map_err(|err| ApiError::validation(err.to_string()))?;
            let (state, at) = (State(self.state.clone()), Path(self.company.to_string()));
            let saved = save(state, by.clone(), at, Json(body)).await?;
            Ok(saved.0["settings"].clone())
        }

        async fn tries_receiver(&self, seen: &Value) -> Result<Value, ApiError> {
            let seen = Json(SeenBody {
                expected_revision: id_in(seen),
            });
            let (state, at) = (State(self.state.clone()), Path(self.company.to_string()));
            try_it(state, self.ann.clone(), at, seen)
                .await
                .map(|told| told.0)
        }

        /// What it signs in with is no secret of the company, which more people
        /// may read.
        async fn secrets_kept(&self) -> i64 {
            sqlx::query_scalar("SELECT COUNT(*) FROM company_secrets")
                .fetch_one(self.state.store.pool())
                .await
                .unwrap()
        }
    }

    fn otlp(at: &str, seen: Value, credentials: Value) -> Value {
        json!({
            "expectedRevision": seen, "enabled": true,
            "destination": { "provider": "otlp", "endpointBaseUrl": at },
            "credentials": credentials,
        })
    }

    fn with_key(value: Value) -> Value {
        json!({ "mode": "replace", "headers": [{ "name": "X-Key", "value": value }] })
    }

    #[tokio::test]
    async fn a_receiver_is_saved_tried_and_removed() {
        let w = World::with_connections().await;
        let (at, came) = receiver().await;
        let body = otlp(&at, Value::Null, with_key(json!("plum-tree-42")));
        assert_eq!(status_of(w.sends_to(&w.ben, body.clone()).await), 403);
        let saved = w.sends_to(&w.ann, body.clone()).await.unwrap();
        assert!(!saved.to_string().contains("plum"));
        assert_eq!(saved["headerNames"], json!(["x-key"]));
        assert_eq!(
            saved["destination"]["endpointBaseUrl"],
            at.trim_end_matches('/')
        );
        assert_eq!(saved["capture"]["userPrompts"], true);
        // Somebody else saved it meanwhile.
        assert_eq!(status_of(w.sends_to(&w.ann, body).await), 409);

        let told = w.tries_receiver(&saved["revision"]).await.unwrap();
        assert_eq!(told["status"], "partial", "{told}");
        assert_eq!(told["signals"]["logs"]["status"], "accepted");
        assert_eq!(told["signals"]["traces"]["rejectedRecords"], 1);
        let mut seen = came.lock().unwrap().clone();
        seen.sort();
        assert_eq!(seen.len(), 2);
        assert!(
            seen.iter()
                .all(|(_, key, size)| key == "plum-tree-42" && *size > 200)
        );

        let (state, cid) = (State(w.state.clone()), Path(w.company.to_string()));
        let shown = read(state.clone(), w.ben.clone(), Path(cid.clone())).await;
        let shown = shown.unwrap().0;
        assert_eq!(shown, json!({ "canManage": false, "settings": null }));
        let shown = status(state.clone(), w.agent_in(None), Path(cid.clone())).await;
        let shown = shown.unwrap().0;
        assert_eq!(shown["lastTest"]["status"], "partial");
        assert_eq!(shown["provider"], "otlp");
        assert!(!shown.to_string().contains("127.0.0.1"));

        let seen = SeenBody {
            expected_revision: id_in(&saved["revision"]),
        };
        assert_eq!(w.secrets_kept().await, 0);
        let gone = remove(state, w.ann.clone(), cid, Json(seen)).await;
        assert_eq!(gone.unwrap().0["settings"], Value::Null);
        assert_eq!(w.secrets_kept().await, 0);
        assert_eq!(status_of(w.tries_receiver(&saved["revision"]).await), 404);
    }

    #[tokio::test]
    async fn a_key_stays_with_the_place_it_was_given_for() {
        let w = World::with_connections().await;
        let first = otlp("https://a.example/x", Value::Null, with_key(json!("one-1")));
        let saved = w.sends_to(&w.ann, first).await.unwrap();
        let mut seen = saved["revision"].clone();
        let keep = json!({ "mode": "keep" });
        let braintrust = |seen: &Value, credentials: Value| {
            json!({
                "expectedRevision": seen, "enabled": true, "credentials": credentials,
                "destination": { "provider": "braintrust", "projectId": Uuid::nil() },
            })
        };
        for body in [
            otlp("https://b.example", seen.clone(), keep.clone()),
            otlp("https://b.example", seen.clone(), with_key(Value::Null)),
            braintrust(&seen, keep.clone()),
            braintrust(&seen, with_key(json!("one-1"))),
            otlp("https://a.example?x=1", seen.clone(), keep.clone()),
            json!({ "expectedRevision": seen, "enabled": true }),
        ] {
            let told = w.sends_to(&w.ann, body.clone()).await;
            assert_eq!(status_of(told), 422, "{body}");
        }
        // At the same place the saved one still does.
        for credentials in [keep.clone(), with_key(Value::Null)] {
            let body = otlp("https://a.example/y", seen.clone(), credentials);
            let saved = w.sends_to(&w.ann, body).await.unwrap();
            assert_eq!(saved["headerNames"], json!(["x-key"]));
            seen = saved["revision"].clone();
        }
        assert_eq!(w.secrets_kept().await, 0);
        let key = json!({ "mode": "replace", "apiKey": "bt-key-1" });
        let saved = w.sends_to(&w.ann, braintrust(&seen, key)).await.unwrap();
        assert_eq!(saved["headerNames"], json!(["authorization"]));
        // Without its secret it says so, and sends nothing.
        w.run("UPDATE company_observability SET credentials = 'x'", &[])
            .await;
        let told = w.tries_receiver(&saved["revision"]).await.unwrap();
        assert_eq!(told["status"], "failed");
        assert_eq!(
            told["signals"]["logs"]["errorCode"],
            "credentials_unavailable"
        );
    }

    impl World {
        /// What the program of a run would get.
        async fn lent_to(&self, kind: &str, has_account: bool) -> ExecCtx {
            let named = "UPDATE agents SET adapter_type = ?, adapter_config = '{}'";
            self.run(named, &[kind]).await;
            let store = &self.state.store;
            let run = self.failed_run(self.writer, None).await;
            let run = store.get_run(run.parse().unwrap()).await.unwrap();
            let agent = store.get_agent(self.writer).await.unwrap();
            let folder = std::env::temp_dir();
            let mut ctx = ExecCtx::new(run.id, agent.id, self.company, json!({}), folder);
            for (name, value) in [("OTEL_LOGS_EXPORTER", "console"), ("MINE", "1")] {
                ctx.env.insert(name.to_owned(), value.to_owned());
            }
            let provider = global_provider(&self.state.config).ok();
            let whose = (&agent, &run);
            lend(store, provider.as_ref(), whose, None, has_account, &mut ctx).await;
            assert_eq!(ctx.env["MINE"], "1");
            ctx
        }

        async fn not_told(&self) -> Vec<String> {
            let said = "SELECT json_extract(payload, '$.reason') FROM heartbeat_run_events \
                 WHERE event_type = 'agent_observability.unavailable' ORDER BY created_at, id";
            let pool = self.state.store.pool();
            sqlx::query_scalar(said).fetch_all(pool).await.unwrap()
        }
    }

    #[tokio::test]
    async fn programs_are_told_where_to_send_what_they_do() {
        let w = World::with_connections().await;
        // A company that says nothing leaves the settings of its agents alone.
        let ctx = w.lent_to("claude_local", false).await;
        assert_eq!(ctx.env["OTEL_LOGS_EXPORTER"], "console");

        let mut body = otlp(
            "https://a.example",
            Value::Null,
            with_key(json!("Bearer a b")),
        );
        body["capture"] = json!({
            "userPrompts": false, "assistantResponses": true,
            "toolDetails": true, "toolContent": false,
        });
        let saved = w.sends_to(&w.ann, body.clone()).await.unwrap();
        let ctx = w.lent_to("claude_local", false).await;
        let env = &ctx.env;
        assert_eq!(env["CLAUDE_CODE_ENABLE_TELEMETRY"], "1");
        assert_eq!(env["OTEL_LOG_USER_PROMPTS"], "0");
        assert_eq!(env["OTEL_LOG_TOOL_DETAILS"], "1");
        assert_eq!(
            env["OTEL_EXPORTER_OTLP_TRACES_ENDPOINT"],
            "https://a.example/v1/traces"
        );
        let headers = "x-key=Bearer%20a%20b";
        assert_eq!(env["OTEL_EXPORTER_OTLP_LOGS_HEADERS"], headers);
        // Neither the key nor the place is in what it writes.
        let secrets = ctx.secret_values();
        for secret in [headers, "Bearer a b", "https://a.example/v1/logs"] {
            assert!(secrets.iter().any(|one| one == secret), "{secret}");
        }
        for plain in ["otlp", "http/protobuf", "3000", "https://a.example"] {
            assert!(!secrets.iter().any(|one| one == plain), "{plain}");
        }

        let ctx = w.lent_to("codex_local", true).await;
        assert_eq!(ctx.env["OTEL_EXPORTER_OTLP_LOGS_HEADERS"], headers);
        assert!(!ctx.env.contains_key("OTEL_LOGS_EXPORTER"));
        let telemetry = ctx.telemetry.unwrap();
        assert!(telemetry.is_on);
        for setting in [
            "otel.exporter={otlp-http={endpoint=\"https://a.example/v1/logs\",\
             protocol=\"binary\",headers={}}}",
            "otel.log_user_prompt=false",
            "otel.log_agent_responses=true",
            "otel.tool_result={max_bytes=0}",
        ] {
            assert!(
                telemetry.settings.iter().any(|one| one == setting),
                "{setting}"
            );
        }
        assert!(!telemetry.settings.concat().contains("Bearer"));
        assert!(w.not_told().await.is_empty());

        // What Codex finds elsewhere is somebody else's.
        assert_eq!(w.lent_to("codex_local", false).await.telemetry, None);
        let _ = w.lent_to("gemini_local", false).await;
        w.run("UPDATE company_observability SET credentials = 'x'", &[])
            .await;
        let ctx = w.lent_to("claude_local", false).await;
        assert_eq!(ctx.env["CLAUDE_CODE_ENABLE_TELEMETRY"], "0");
        assert_eq!(ctx.env["OTEL_LOGS_EXPORTER"], "none");
        let reasons = [
            "unsupported_home_mode",
            "unsupported_harness",
            "credentials_unavailable",
        ];
        assert_eq!(w.not_told().await, reasons);

        // Turned off, nobody hears anything.
        body["expectedRevision"] = saved["revision"].clone();
        body["enabled"] = json!(false);
        w.sends_to(&w.ann, body).await.unwrap();
        let ctx = w.lent_to("codex_local", true).await;
        let telemetry = ctx.telemetry.unwrap();
        assert!(!telemetry.is_on);
        assert_eq!(telemetry.settings[0], "otel.exporter=\"none\"");
        assert_eq!(w.not_told().await.len(), 3);
    }

    #[tokio::test]
    async fn codex_tells_only_in_the_version_that_is_known() {
        let does = "if [ \"$1\" = --version ]; then cat \"$(dirname \"$0\")/version\"; exit; fi\n\
            echo '{\"type\":\"thread.started\",\"thread_id\":\"talk-1\"}'\n\
            echo '{\"type\":\"item.completed\",\"item\":{\"type\":\"agent_message\",\"text\":\"done\"}}'\n\
            echo '{\"type\":\"turn.completed\",\"usage\":{\"input_tokens\":1,\"output_tokens\":1}}'";
        let (w, told) = world("codex_local", does).await;
        names(&w, own("openai")).await;
        let body = json!({
            "provider": "openai", "method": "api_key", "name": "Mine",
            "ownership": "personal", "apiKey": "key-of-ann", "allAgents": true,
        });
        let saved = save_account(&w.state, w.ann.clone(), w.company, body);
        saved.await.unwrap();
        let body = otlp(
            "https://a.example",
            Value::Null,
            with_key(json!("plum-tree")),
        );
        w.sends_to(&w.ann, body).await.unwrap();
        for (version, tells) in [("codex-cli 0.170.0", true), ("codex-cli 0.171.0", false)] {
            std::fs::write(told.with_file_name("version"), version).unwrap();
            let run = works_for(&w, &w.ann).await;
            assert_eq!(run.status, HeartbeatRunStatus::Succeeded, "{:?}", run.error);
            let said = std::fs::read_to_string(&told).unwrap();
            assert_eq!(
                said.contains("_LOGS_HEADERS=x-key=plum-tree"),
                tells,
                "{said}"
            );
            assert_eq!(said.contains("https://a.example/v1/logs"), tells);
            assert_eq!(said.contains("otel.exporter=\"none\""), !tells);
        }
    }
}
