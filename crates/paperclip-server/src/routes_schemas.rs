//! What the data that programs send along has to be like, and who says so (P62;
//! TS `services/headless-schemas.ts`).

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::routing::get;
use axum::{Json, Router};
use paperclip_db::post_schemas::{PostSchema, SchemaAdded, SchemaAuthor, SchemaLimits, SchemaRoom};
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::AppState;
use crate::auth::Actor;
use crate::error::ApiError;
use crate::routes_agent_instructions::parsed;
use crate::routes_core::path_uuid;
use crate::routes_issues::board_user_id;
use crate::routes_privacy::note_change;
use crate::routes_program_posts::wrong;
use crate::services::agent_files::to_the_end;
use crate::services::post_schemas::{
    BUILT_IN, BuiltIn, SchemaRef, built_in, is_same, is_schema_name, is_version, usable,
};
use crate::services::programs::{Caller, is_in_private};
use crate::services::trust_preset::agent_has_standard_trust;

const LONGEST_DESCRIPTION: usize = 1000;
/// So many a company can have, and one agent or person of them. None is ever
/// taken away, as posts name them, so nobody can fill it all.
const MOST_SCHEMAS: SchemaLimits = SchemaLimits {
    company: SchemaRoom {
        count: 500,
        size: 2_000_000,
    },
    author: SchemaRoom {
        count: 100,
        size: 500_000,
    },
};

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/companies/{companyId}/schemas", get(list).post(create))
        .route("/api/companies/{companyId}/schemas/{ref}", get(one))
}

fn view(company: Uuid, one: PostSchema) -> Value {
    let mut view = json!({
        "id": one.id,
        "companyId": company,
        "name": one.name,
        "version": one.version,
        "ref": format!("{}@{}", one.name, one.version),
        "description": one.description,
        "jsonSchema": null,
        "builtIn": false,
        "createdAt": one.created_at,
    });
    // It can be large.
    view["jsonSchema"] = one.schema;
    view
}

fn built_in_view(one: &BuiltIn) -> Value {
    let named = format!("{}@1", one.name);
    json!({
        "id": format!("builtin:{named}"),
        "companyId": null,
        "name": one.name,
        "version": 1,
        "ref": named,
        "description": one.description,
        "jsonSchema": one.schema,
        "builtIn": true,
        "createdAt": "1970-01-01T00:00:00.000Z",
    })
}

async fn list(
    State(state): State<AppState>,
    caller: Caller,
    Path(company): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let company = path_uuid(&company)?;
    caller.known(&state, company, Some("read")).await?;
    let own = state.store.post_schemas(company).await?;
    let mut items: Vec<Value> = own.into_iter().map(|one| view(company, one)).collect();
    items.extend(BUILT_IN.iter().map(built_in_view));
    items.sort_by_key(|one| {
        let name = one["name"].as_str().unwrap_or_default().to_owned();
        (name, one["version"].as_i64())
    });
    Ok(Json(json!({ "items": items })))
}

fn read_ref(said: &str) -> Result<SchemaRef, ApiError> {
    SchemaRef::read(said).ok_or_else(|| {
        ApiError::detailed(
            StatusCode::BAD_REQUEST,
            "Invalid schema reference: say its name and version, such as finding@1",
            "invalid_schema_ref",
            json!({}),
        )
    })
}

async fn one(
    State(state): State<AppState>,
    caller: Caller,
    Path((company, named)): Path<(String, String)>,
) -> Result<Json<Value>, ApiError> {
    let company = path_uuid(&company)?;
    caller.known(&state, company, Some("read")).await?;
    let at = read_ref(&named)?;
    if let Some(built_in) = built_in(&at) {
        return Ok(Json(built_in_view(built_in)));
    }
    let found = state.store.post_schema(company, &at.name, at.version);
    let found = found.await?.ok_or_else(|| {
        ApiError::detailed(
            StatusCode::NOT_FOUND,
            format!("Schema '{at}' not found"),
            "schema_not_found",
            json!({ "ref": at.to_string() }),
        )
    })?;
    Ok(Json(view(company, found)))
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct NewBody {
    /// Its name and version in one, or each by itself.
    #[serde(rename = "ref")]
    named: Option<String>,
    name: Option<String>,
    version: Option<i64>,
    description: Option<String>,
    json_schema: Value,
}

impl NewBody {
    fn at(&self) -> Result<SchemaRef, ApiError> {
        let Some(named) = &self.named else {
            let (Some(name), Some(version)) = (&self.name, self.version) else {
                return Err(wrong(
                    "Say ref, such as finding@1, or both name and version",
                ));
            };
            if !is_schema_name(name) || !is_version(version) {
                return Err(wrong(
                    "name must have 1 to 64 lower-case letters, digits, '-' and '_', and version \
                     must be from 1 to 2147483647",
                ));
            }
            return Ok(SchemaRef {
                name: name.clone(),
                version,
            });
        };
        let at = read_ref(named)?;
        let agrees = self.name.as_ref().is_none_or(|name| *name == at.name)
            && self.version.is_none_or(|version| version == at.version);
        if !agrees {
            return Err(wrong("ref disagrees with name or version"));
        }
        Ok(at)
    }
}

fn is_another(at: &SchemaRef) -> ApiError {
    ApiError::detailed(
        StatusCode::CONFLICT,
        format!(
            "Schema '{at}' is there already and says something else. Take the next version, \
             {}@{}",
            at.name,
            at.version.saturating_add(1)
        ),
        "schema_version_immutable",
        json!({ "ref": at.to_string() }),
    )
}

async fn create(
    State(state): State<AppState>,
    caller: Caller,
    Path(company): Path<String>,
    Json(body): Json<Value>,
) -> Result<(StatusCode, Json<Value>), ApiError> {
    let company = path_uuid(&company)?;
    let program = caller.known(&state, company, Some("post")).await?;
    // Everybody in the company reads it.
    if let Actor::Agent {
        agent_id, run_id, ..
    } = caller.actor
        && !agent_has_standard_trust(&state.store, company, agent_id, run_id).await?
    {
        return Err(ApiError::forbidden(
            "This agent works with limited trust and cannot add schemas",
        ));
    }
    if is_in_private(&state, &caller.actor, company).await? {
        return Err(ApiError::forbidden(
            "A run on a private task cannot add schemas, as everybody in the company reads them",
        ));
    }
    let mut body: NewBody = parsed(body)?;
    let at = body.at()?;
    if (body.description.as_ref()).is_some_and(|text| text.chars().count() > LONGEST_DESCRIPTION) {
        return Err(wrong(&format!(
            "description can have at most {LONGEST_DESCRIPTION} characters"
        )));
    }
    body.json_schema = usable(company, body.json_schema.take()).await?;
    if let Some(built_in) = built_in(&at) {
        if !is_same(&built_in.schema, &body.json_schema) {
            return Err(is_another(&at));
        }
        let told = json!({ "schema": built_in_view(built_in), "created": false });
        return Ok((StatusCode::OK, Json(told)));
    }
    let agent = program.agent.as_ref().map(|agent| agent.0);
    let by = SchemaAuthor {
        agent,
        user: agent.is_none().then(|| board_user_id(&caller.actor)),
        profile: program.profile.clone(),
    };
    let new = PostSchema {
        id: String::new(),
        name: at.name.clone(),
        version: at.version,
        description: body.description,
        schema: body.json_schema.clone(),
        created_at: String::new(),
    };
    to_the_end(async move {
        let store = &state.store;
        match store
            .add_post_schema(company, new, &by, &MOST_SCHEMAS)
            .await?
        {
            SchemaAdded::New(one) => {
                let details = json!({ "ref": at.to_string() });
                let id = one.id.parse::<Uuid>();
                let id = id.map_err(|_| ApiError::internal("a schema has no id"))?;
                let on = ("company_schema", id);
                note_change(
                    &state,
                    &caller.actor,
                    company,
                    "schema.created",
                    on,
                    &details,
                )
                .await;
                let told = json!({ "schema": view(company, one), "created": true });
                Ok((StatusCode::CREATED, Json(told)))
            }
            SchemaAdded::There(one) if is_same(&one.schema, &body.json_schema) => {
                let told = json!({ "schema": view(company, one), "created": false });
                Ok((StatusCode::OK, Json(told)))
            }
            SchemaAdded::There(_) => Err(is_another(&at)),
            SchemaAdded::TooMany => {
                let (all, one) = (MOST_SCHEMAS.company, MOST_SCHEMAS.author);
                Err(ApiError::conflict(format!(
                    "A company can have at most {} schemas of {} characters together, and one \
                     agent or person {} of {}",
                    all.count, all.size, one.count, one.size
                )))
            }
        }
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::routes_program_identity::tests::{asks, plain};
    use crate::routes_summary_slots::tests::{World, id_in};

    /// A company with a key of Ann and an agent from outside.
    struct Lab {
        w: World,
        ann: String,
        tool: String,
    }

    impl Lab {
        async fn new() -> Self {
            let w = World::new().await;
            let ann = w.limited_key(None, None).await;
            let told = w.connects(&plain(&w.ann), json!({ "name": "Tool" })).await;
            let tool = told.unwrap()["apiKey"].as_str().unwrap().to_owned();
            Self { w, ann, tool }
        }

        async fn asks(&self, key: &str, how: &str, more: &str, body: Value) -> (u16, Value) {
            let at = format!("/api/companies/{}/{more}", self.w.company);
            asks(&self.w, Some(key), (how, &at), body).await
        }

        async fn on(&self, key: &str, task: &Value, what: &str, body: Value) -> (u16, Value) {
            let at = format!("/api/issues/{}/{what}", task["id"].as_str().unwrap());
            asks(&self.w, Some(key), ("POST", &at), body).await
        }

        /// A schema with a number, which is `score@1`.
        async fn scores(&self) {
            let schema = json!({ "type": "object", "required": ["score"], "properties": {
                "score": { "type": "integer" },
            } });
            let new = json!({ "ref": "score@1", "jsonSchema": schema });
            let made = self.asks(&self.ann, "POST", "schemas", new).await;
            assert_eq!(made.0, 201, "{}", made.1);
        }

        async fn events(&self, kind: &str) -> Vec<Value> {
            let sql = "SELECT payload FROM board_events WHERE event_type = ? ORDER BY seq";
            let all: Vec<String> = sqlx::query_scalar(sql)
                .bind(kind.to_owned())
                .fetch_all(self.w.state.store.pool())
                .await
                .unwrap();
            let read = |text: &String| serde_json::from_str(text).unwrap();
            all.iter().map(read).collect()
        }
    }

    #[tokio::test]
    async fn a_version_of_a_schema_never_changes() {
        let l = Lab::new().await;
        l.scores().await;
        let new = |schema: Value| json!({ "name": "score", "version": 1, "jsonSchema": schema });
        let same = json!({ "properties": { "score": { "type": "integer" } },
            "required": ["score"], "type": "object" });
        let again = l.asks(&l.tool, "POST", "schemas", new(same)).await;
        assert_eq!((again.0, &again.1["created"]), (200, &json!(false)));
        let other = l.asks(&l.tool, "POST", "schemas", new(json!({}))).await;
        assert_eq!(
            (other.0, &other.1["code"]),
            (409, &json!("schema_version_immutable"))
        );
        let next = json!({ "ref": "score@2", "jsonSchema": {} });
        assert_eq!(l.asks(&l.tool, "POST", "schemas", next).await.0, 201);
        let ours = json!({ "ref": "finding@1", "jsonSchema": {} });
        assert_eq!(l.asks(&l.ann, "POST", "schemas", ours).await.0, 409);

        let all = l.asks(&l.tool, "GET", "schemas", json!({})).await.1;
        let all = all["items"].as_array().unwrap();
        let all: Vec<&str> = all.iter().map(|one| one["ref"].as_str().unwrap()).collect();
        assert_eq!(
            all,
            [
                "finding@1",
                "git-commit@1",
                "pull-request@1",
                "score@1",
                "score@2",
                "test-report@1"
            ]
        );
        for (named, status) in [
            ("score@2", 200),
            ("finding@1", 200),
            ("score@3", 404),
            ("score", 400),
        ] {
            let at = format!("schemas/{named}");
            let told = l.asks(&l.ann, "GET", &at, json!({})).await;
            assert_eq!(told.0, status, "{named}");
        }
        for (body, status) in [
            (json!({ "jsonSchema": {} }), 400),
            (json!({ "ref": "a", "jsonSchema": {} }), 400),
            (json!({ "ref": "a@1", "version": 2, "jsonSchema": {} }), 400),
            (
                json!({ "ref": "a@1", "jsonSchema": { "pattern": "(" } }),
                400,
            ),
            (json!({ "ref": "a@1" }), 422),
        ] {
            let done = l.asks(&l.ann, "POST", "schemas", body.clone()).await;
            assert_eq!(done.0, status, "{body}");
        }
        // One cannot fill it for all.
        let large = "x".repeat(60_000);
        for version in 1..=9 {
            let new = json!({ "ref": format!("large@{version}"),
                "jsonSchema": { "description": large } });
            let status = if version < 9 { 201 } else { 409 };
            let done = l.asks(&l.ann, "POST", "schemas", new).await;
            assert_eq!(done.0, status, "{version}");
        }
        let small = json!({ "ref": "small@1", "jsonSchema": {} });
        assert_eq!(l.asks(&l.tool, "POST", "schemas", small).await.0, 201);
        l.w.distrust().await;
        let new = json!({ "ref": "b@1", "jsonSchema": {} });
        assert_eq!(l.asks(&l.tool, "POST", "schemas", new).await.0, 403);
    }

    #[tokio::test]
    async fn data_comes_with_posts_and_answers() {
        let l = Lab::new().await;
        l.scores().await;
        let post = |score: Value| {
            json!({ "channel": "lab", "idempotencyKey": "k",
                "schema": { "ref": "score@1", "data": { "score": score } } })
        };
        let bad = l
            .asks(&l.tool, "POST", "channels/posts", post(json!("x")))
            .await;
        assert_eq!(
            (bad.0, &bad.1["code"]),
            (422, &json!("schema_validation_failed"))
        );
        let made = l
            .asks(&l.tool, "POST", "channels/posts", post(json!(5)))
            .await;
        assert_eq!(made.0, 201, "{}", made.1);
        let block = json!({ "schema": "score", "version": 1, "data": { "score": 5 } });
        assert_eq!(made.1["title"], "[score@1]");
        assert_eq!(made.1["blocks"], json!([block]));
        let text = made.1["description"].as_str().unwrap();
        assert!(text.starts_with("```json schema=score@1\n"), "{text}");
        let again = l
            .asks(&l.tool, "POST", "channels/posts", post(json!(5)))
            .await;
        assert_eq!((again.0, &again.1["id"]), (200, &made.1["id"]));
        assert_eq!(
            l.asks(&l.tool, "POST", "channels/posts", post(json!(6)))
                .await
                .0,
            409
        );

        let says = json!({ "blocks": [block] });
        let said = l.on(&l.tool, &made.1, "comments", says).await;
        assert_eq!(said.0, 201, "{}", said.1);
        assert_eq!(said.1["blocks"], json!([block]));
        let unknown = json!({ "text": "x", "blocks": [
            { "schema": "none", "version": 1, "data": {} },
        ] });
        assert_eq!(l.on(&l.tool, &made.1, "comments", unknown).await.0, 422);
        assert_eq!(l.events("thread.posted").await[0]["blocks"], json!([block]));
        assert_eq!(
            l.events("comment.posted").await[0]["blocks"],
            json!([block])
        );

        for (schema, is) in [("score", true), ("score@1", true), ("score@2", false)] {
            let log = format!("events/wait?after=evt_0&timeoutMs=0&schema={schema}");
            let told = l.asks(&l.ann, "GET", &log, json!({})).await;
            assert_eq!(told.0, if is { 200 } else { 204 }, "{}", told.1);
            // Only the first is told.
            let is_told = told.1.to_string().contains("thread.posted");
            assert_eq!(is_told, is, "{schema}: {}", told.1);
        }

        // Whoever takes back what they said takes back the data too.
        let at = format!(
            "/api/issues/{}/comments/{}",
            made.1["id"].as_str().unwrap(),
            said.1["id"].as_str().unwrap()
        );
        let gone = asks(&l.w, Some(&l.ann), ("DELETE", &at), json!({})).await;
        assert!((200..300).contains(&gone.0), "{}", gone.1);
        assert_eq!(l.events("comment.posted").await[0]["blocks"], json!([]));
    }

    #[tokio::test]
    async fn a_task_can_ask_for_a_result() {
        let l = Lab::new().await;
        l.scores().await;
        let post = |schema: &str| json!({ "channel": "lab", "title": "Rate", "status": "todo", "resultSchema": schema });
        let none = l
            .asks(&l.ann, "POST", "channels/posts", post("none@1"))
            .await;
        assert_eq!((none.0, &none.1["code"]), (422, &json!("schema_not_found")));
        let task = l
            .asks(&l.ann, "POST", "channels/posts", post("score@1"))
            .await
            .1;
        assert_eq!(task["resultSchemaRef"], "score@1");
        let mine = l.asks(&l.tool, "POST", "tasks/claim", json!({})).await.1;
        assert_eq!(id_in(&mine["issue"]["id"]), id_in(&task["id"]));
        let token = &mine["claimToken"];
        for (body, status) in [
            (json!({ "claimToken": token }), 422),
            (
                json!({ "claimToken": token, "data": { "score": "x" } }),
                422,
            ),
            (json!({ "claimToken": token, "data": 1 }), 400),
            (
                json!({ "claimToken": token, "resultSchema": "score@2", "data": { "score": 1 } }),
                409,
            ),
        ] {
            let done = l.on(&l.tool, &task, "claim/complete", body.clone()).await;
            assert_eq!(done.0, status, "{body}: {}", done.1);
        }
        // An agent does not free itself from that by handing the task on.
        let hands = json!({ "claimToken": token, "resultSchema": null });
        assert_eq!(l.on(&l.tool, &task, "handoff", hands).await.0, 403);
        // What comes as data is the result, and not a block of the same kind.
        let other = json!([{ "schema": "score", "version": 1, "data": { "score": 3 } }]);
        let body = json!({ "claimToken": token, "data": { "score": 7 }, "blocks": other });
        let done = l.on(&l.tool, &task, "claim/complete", body).await;
        assert_eq!(
            (done.0, &done.1["status"]),
            (200, &json!("done")),
            "{}",
            done.1
        );
        let block = json!({ "schema": "score", "version": 1, "data": { "score": 7 } });
        assert_eq!(
            l.events("task.completed").await[0]["blocks"],
            json!([block])
        );
        let said = &l.events("comment.posted").await[0];
        assert_eq!(said["blocks"], json!([block]));

        let task = l
            .asks(&l.ann, "POST", "channels/posts", post("score@1"))
            .await
            .1;
        let free = json!({ "resultSchema": null });
        let free = l.on(&l.ann, &task, "handoff", free).await;
        assert_eq!((free.0, &free.1["resultSchemaRef"]), (200, &Value::Null));
        // Nothing says what this is like.
        let loose = json!({ "data": { "score": 1 } });
        assert_eq!(l.on(&l.ann, &task, "claim/complete", loose).await.0, 400);
        let asks_for = json!({ "resultSchema": "finding@1" });
        let asks_for = l.on(&l.tool, &task, "handoff", asks_for).await;
        assert_eq!(asks_for.0, 200, "{}", asks_for.1);
        assert_eq!(asks_for.1["resultSchemaRef"], "finding@1");
    }
}
