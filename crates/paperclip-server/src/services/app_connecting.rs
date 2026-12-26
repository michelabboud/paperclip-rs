//! Saves an app that somebody connects (P128, plan
//! `docs/plans/parity/p128-connect-apps.md`; TS `connectGalleryApp`).
//!
//! The server of the app is asked with the new keys before any of them is saved.
//! So a wrong one is not kept, and nothing has to be undone.

use axum::http::StatusCode;
use paperclip_db::{
    ConnectionGrantRow, NewToolApplicationFull, NewToolConnection, ToolApplicationRow,
    ToolConnectionPatch, ToolConnectionRow,
};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use super::app_setup::{REMOTE_URL, headers_of};
use super::tool_servers;
use crate::AppState;
use crate::error::ApiError;
use crate::routes_github_oauth::rfc3339_now;
use crate::routes_tool_composio::refs_array;
use crate::routes_tool_onboarding::{
    ResolvedField, note_healthy, refresh_catalog_for, sync_connection_bindings,
    write_reconnect_credential,
};

const CLIENT_SECRET: &str = "oauth.client_secret";

/// What an app is connected with, before anything of it is saved.
pub(crate) struct Wanted<'a> {
    pub state: &'a AppState,
    pub company: Uuid,
    /// Whoever connects it.
    pub person: &'a str,
    pub name: String,
    pub app: Option<&'a Value>,
    pub transport: &'a str,
    pub auth_kind: String,
    /// `user`, `agent` or `organization`: whose sign-in it is.
    pub kind: &'a str,
    pub agent: Option<Uuid>,
    /// The connection that is set up again.
    pub before: Option<&'a ToolConnectionRow>,
    /// The app that gets another connection.
    pub application: Option<ToolApplicationRow>,
    pub config: Map<String, Value>,
    /// The keys that were typed in.
    pub given: Vec<(ResolvedField, String)>,
    /// The ones that stay, as they are saved.
    pub kept: Vec<(ResolvedField, Value)>,
    pub client_secret: Option<String>,
    pub instructions: Option<Value>,
}

/// What the server of an app said when it was asked for its tools.
pub(crate) enum Asked {
    Tools(Vec<Value>),
    /// Somebody has to sign in there first.
    SignInFirst,
}

/// The place of an address that has a key in it.
pub(crate) fn address_field() -> ResolvedField {
    ResolvedField {
        label: "MCP server URL".to_owned(),
        config_path: REMOTE_URL.to_owned(),
        required: true,
        placement: Some("url".to_owned()),
        key: Some("url".to_owned()),
        prefix: None,
    }
}

/// The secrets that a connection has for whom it is set up again.
pub(crate) async fn saved_before(
    state: &AppState,
    connection: &ToolConnectionRow,
    (kind, person, agent): (&str, &str, Option<Uuid>),
) -> Result<Vec<Value>, ApiError> {
    let grant = grant_of(state, connection, (kind, person, agent)).await?;
    let mut saved = grant.map_or_else(Vec::new, |grant| refs_array(&grant.credential_secret_refs));
    if kind == "organization" {
        saved.extend(refs_array(&connection.credential_secret_refs));
    }
    Ok(saved)
}

async fn grant_of(
    state: &AppState,
    connection: &ToolConnectionRow,
    (kind, person, agent): (&str, &str, Option<Uuid>),
) -> Result<Option<ConnectionGrantRow>, ApiError> {
    let (store, company) = (&state.store, connection.company_id);
    let grants = store.list_tool_connection_grants(company, connection.id);
    let agent = agent.map(|agent| agent.to_string());
    Ok(grants.await?.into_iter().find(|one| {
        one.kind == kind
            && match kind {
                "user" => one.subject_user_id.as_deref() == Some(person),
                "agent" => one.subject_agent_id == agent,
                _ => one.is_default,
            }
    }))
}

impl Wanted<'_> {
    pub(crate) fn has_no_keys(&self) -> bool {
        self.given.is_empty() && self.kept.is_empty()
    }

    /// New keys go where the connection leads, and somebody else may have said where
    /// that is. Whoever says another server now was asked for the right to.
    pub(crate) async fn check_address(&self) -> Result<(), ApiError> {
        let Some(before) = self.before else {
            return Ok(());
        };
        if self.given.is_empty() && self.client_secret.is_none() {
            return Ok(());
        }
        // The same server can be written in many ways. Where none is found, it is not
        // known who said it.
        let now = self.config.get("url").and_then(Value::as_str);
        let now = now.and_then(|url| reqwest::Url::parse(url).ok());
        let known = named_servers(before).unwrap_or_default();
        if now.is_some_and(|now| {
            !known.is_empty() && known.iter().all(|url| url.origin() != now.origin())
        }) {
            return Ok(());
        }
        let now = ToolConnectionRow {
            config: Value::Object(self.config.clone()).to_string(),
            ..before.clone()
        };
        // Whoever connects something for others manages connections, which was asked
        // before. So what they made themselves leads where they may say.
        let checked = tool_servers::check_new_key(self.state, &now, Some(self.person)).await;
        checked.map_err(ApiError::from)
    }

    /// Asks the server for its tools, with the keys that are to be saved.
    pub(crate) async fn ask(&self) -> Result<Asked, ApiError> {
        let config = Value::Object(self.config.clone());
        let address = config["url"].as_str().unwrap_or("").to_owned();
        let changed = self.before.map(|before| ToolConnectionRow {
            config: config.to_string(),
            ..before.clone()
        });
        let (mut address, mut headers) = match changed.filter(|_| !self.kept.is_empty()) {
            Some(changed) => {
                let way = tool_servers::way_in(self.state, &changed, Some(self.person)).await;
                way.map_err(ApiError::from)?
            }
            None => (address, headers_of(&config)),
        };
        for (field, value) in &self.given {
            match (field.placement.as_deref(), &field.key) {
                (Some("url"), _) => address.clone_from(value),
                (Some("header"), Some(name)) => {
                    let prefix = field.prefix.as_ref().and_then(Value::as_str);
                    let value = format!("{}{value}", prefix.unwrap_or(""));
                    super::app_setup::check_header(name, &value)?;
                    headers.retain(|(header, _)| !header.eq_ignore_ascii_case(name));
                    headers.push((name.clone(), value));
                }
                _ => {}
            }
        }
        let probe = self.state.tool_probe_http.clone();
        let why = match probe.probe_tools(address, headers).await {
            Ok(tools) => return Ok(Asked::Tools(tools)),
            Err(why) => why,
        };
        if why.code == "oauth_challenge" || matches!(why.status, Some(401 | 403)) {
            return Ok(Asked::SignInFirst);
        }
        Err(ApiError::detailed(
            StatusCode::BAD_GATEWAY,
            format!("{}. Nothing was saved.", why.message.trim_end_matches('.')),
            why.code.clone(),
            json!({ "code": why.code }),
        ))
    }

    /// Saves the app, its connection and what signs in on it. It is a draft until
    /// somebody says who may use it.
    pub(crate) async fn save(
        &self,
        is_public: bool,
    ) -> Result<(ToolApplicationRow, ToolConnectionRow), ApiError> {
        let state = self.state;
        let owner = (self.kind == "user").then_some(self.person);
        let mut saved = Vec::new();
        for (field, value) in &self.given {
            let id = self.write(field, value, owner).await?;
            saved.push((field, saved_as(field, &id)));
        }
        saved.extend((self.kept.iter()).map(|(field, saved)| (field, saved.clone())));
        let shape: Vec<_> = saved
            .iter()
            .filter_map(|(field, saved)| shape_of(field, saved))
            .collect();
        let secrets: Vec<_> = saved.into_iter().map(|(_, saved)| saved).collect();
        // What signs in for one person or agent is not on the connection.
        let mut on_connection = match self.kind {
            "organization" => secrets.clone(),
            _ => Vec::new(),
        };
        on_connection.extend(self.client_secret_ref().await?);

        let application = self.application().await?;
        let connection = self
            .connection(&application, &shape, &on_connection)
            .await?;
        // The one of a sign-in on a page is made when somebody comes back from there.
        let is_signed = match self.kind {
            "user" => is_public || !secrets.is_empty(),
            _ => self.auth_kind != "oauth" || !secrets.is_empty(),
        };
        if is_signed {
            self.sign_in(&connection, &secrets).await?;
        }
        sync_connection_bindings(state, &connection, &[]).await?;
        crate::routes_tool_runtime_slots::ensure_slot_for_connection(state, &connection).await?;
        Ok((application, connection))
    }

    /// Notes that the server answered, and what tools it has.
    pub(crate) async fn publish(
        &self,
        connection: &ToolConnectionRow,
        tools: Vec<Value>,
    ) -> Result<ToolConnectionRow, ApiError> {
        let connection = note_healthy(self.state, connection, self.person).await?;
        // What was in use before is in use again, as after a new key.
        let was_in_use = self.before.is_some_and(|before| before.status != "draft");
        let tools = Some(tools);
        refresh_catalog_for(self.state, &connection, tools, was_in_use, self.person).await
    }

    async fn write(
        &self,
        field: &ResolvedField,
        value: &str,
        owner: Option<&str>,
    ) -> Result<String, ApiError> {
        let (state, company) = (self.state, self.company);
        write_reconnect_credential(
            state,
            company,
            &self.name,
            field,
            value,
            owner,
            None,
            self.person,
        )
        .await
    }

    /// The secret of a client that was registered with the app. It is sent only
    /// where codes are exchanged.
    async fn client_secret_ref(&self) -> Result<Option<Value>, ApiError> {
        if let Some(secret) = &self.client_secret {
            let field = ResolvedField {
                label: "OAuth client secret".to_owned(),
                config_path: CLIENT_SECRET.to_owned(),
                required: false,
                placement: None,
                key: None,
                prefix: None,
            };
            let id = self.write(&field, secret, None).await?;
            return Ok(Some(saved_as(&field, &id)));
        }
        let Some(before) = self.before else {
            return Ok(None);
        };
        let config: Value = serde_json::from_str(&before.config).unwrap_or(Value::Null);
        let client = &config["oauth"]["clientId"];
        let is_same = client.is_string()
            && (self.config.get("oauth")).is_some_and(|oauth| oauth["clientId"] == *client);
        let saved = refs_array(&before.credential_secret_refs);
        let saved = saved
            .into_iter()
            .find(|one| one["configPath"] == CLIENT_SECRET);
        Ok(saved.filter(|_| is_same))
    }

    async fn application(&self) -> Result<ToolApplicationRow, ApiError> {
        if let Some(application) = &self.application {
            return Ok(application.clone());
        }
        let slug = self.app.and_then(|app| app["slug"].as_str());
        let new = NewToolApplicationFull {
            application_key: Some(format!(
                "app-gallery:{}:{}",
                slug.unwrap_or("link"),
                Uuid::now_v7()
            )),
            name: self.name.clone(),
            type_: type_of(self.transport).to_owned(),
            status: "draft".to_owned(),
            description: match self.app {
                Some(app) => app["description"].as_str().map(str::to_owned),
                None => Some(format!(
                    "Connected app at {}",
                    self.config.get("url").and_then(Value::as_str).unwrap_or("")
                )),
            },
            plugin_id: (self.app)
                .and_then(|app| app["plugin"]["pluginKey"].as_str())
                .map(str::to_owned),
            owner_agent_id: self.agent,
            owner_user_id: (self.kind == "user").then(|| self.person.to_owned()),
            metadata: match slug {
                Some(slug) => json!({ "sourceTemplateKey": slug, "galleryKey": slug }),
                None => json!({ "source": "link" }),
            }
            .to_string(),
        };
        let store = &self.state.store;
        Ok(store.create_tool_application(self.company, &new).await?)
    }

    async fn connection(
        &self,
        application: &ToolApplicationRow,
        shape: &[Value],
        secrets: &[Value],
    ) -> Result<ToolConnectionRow, ApiError> {
        let store = &self.state.store;
        let config = Value::Object(self.config.clone()).to_string();
        let (shape, secrets) = (json!(shape).to_string(), json!(secrets).to_string());
        let policy = match self.kind {
            "user" => "per_user",
            "agent" => "per_agent",
            _ => "shared",
        };
        let instructions = self.instructions.as_ref().map(Value::to_string);
        if let Some(before) = self.before {
            let patch = ToolConnectionPatch {
                auth_kind: Some(self.auth_kind.clone()),
                name: Some(self.name.clone()),
                status: Some("draft".to_owned()),
                enabled: Some(false),
                agent_instructions: instructions.map(Some),
                config: Some(config.clone()),
                transport_config: Some(config),
                credential_refs: Some(shape),
                credential_secret_refs: Some(secrets),
                credential_policy: Some(policy.to_owned()),
            };
            let changed = store.update_tool_connection(self.company, before.id, &patch);
            return (changed.await?)
                .ok_or_else(|| ApiError::not_found("Tool connection not found"));
        }
        let new = NewToolConnection {
            id: Uuid::now_v7(),
            application_id: application.id,
            application_to_create: None,
            name: self.name.clone(),
            uid: format!("conn/{}", Uuid::now_v7()),
            connection_kind: "managed".to_owned(),
            connection_purpose: "tool".to_owned(),
            ownership: "customer".to_owned(),
            transport: self.transport.to_owned(),
            auth_kind: self.auth_kind.clone(),
            credential_policy: policy.to_owned(),
            status: "draft".to_owned(),
            enabled: false,
            agent_instructions: instructions,
            config: config.clone(),
            transport_config: config,
            credential_refs: shape,
            credential_secret_refs: secrets,
            created_by_agent_id: None,
            created_by_user_id: Some(self.person.to_owned()),
        };
        Ok(store.create_tool_connection(self.company, &new).await?)
    }

    async fn sign_in(
        &self,
        connection: &ToolConnectionRow,
        secrets: &[Value],
    ) -> Result<(), ApiError> {
        let (store, company) = (&self.state.store, self.company);
        let (now, secrets) = (rfc3339_now(), json!(secrets).to_string());
        let whose = (self.kind, self.person, self.agent);
        let (grant, action) = match grant_of(self.state, connection, whose).await? {
            Some(grant) => {
                // What another person let agents do with it is not for them to go on with.
                let is_agent = self.kind == "agent";
                if is_agent && grant.created_by_user_id.as_deref() != Some(self.person) {
                    store
                        .delete_connection_grant_delegations_for_grant(company, &grant.id)
                        .await?;
                }
                let changed = store.update_connection_grant_fields(
                    company,
                    &grant.id,
                    Some(&secrets),
                    Some("active"),
                    true,
                    is_agent.then_some(self.person),
                    &now,
                );
                let changed = changed.await?.unwrap_or(grant);
                store.forget_page_sign_in(company, &changed.id).await?;
                (changed, "connection_grant.updated")
            }
            None => {
                let agent = self.agent.map(|agent| agent.to_string());
                let made = store.insert_connection_grant(
                    company,
                    connection.id,
                    self.kind,
                    (self.kind == "user").then_some(self.person),
                    agent.as_deref().filter(|_| self.kind == "agent"),
                    "{}",
                    &secrets,
                    self.kind == "organization",
                    Some(self.person),
                    None,
                    &now,
                );
                (made.await?, "connection_grant.created")
            }
        };
        let told = json!({
            "grantId": grant.id, "kind": grant.kind, "isDefault": grant.is_default,
        });
        let logged = store.log_activity(
            company,
            "user",
            self.person,
            action,
            "connection_grant",
            &grant.id,
            None,
            None,
            &told,
        );
        logged.await?;
        Ok(())
    }
}

fn saved_as(field: &ResolvedField, id: &str) -> Value {
    json!({
        "secretId": id,
        "versionSelector": "latest",
        "configPath": field.config_path,
        "required": field.required,
        "label": field.label,
    })
}

/// The servers that a connection names, wherever and under whatever name it does. None
/// when it says something that looks like an address and cannot be read: a page may
/// read it differently.
fn named_servers(connection: &ToolConnectionRow) -> Option<Vec<reqwest::Url>> {
    let read = |text: &str| serde_json::from_str(text).unwrap_or(Value::Null);
    let mut rest = vec![read(&connection.config), read(&connection.transport_config)];
    let mut all: Vec<reqwest::Url> = Vec::new();
    while let Some(value) = rest.pop() {
        match value {
            Value::String(text) => {
                // Pages also leave out this mark at the ends of a text.
                let text = text.trim_matches(|c: char| c.is_whitespace() || c == '\u{feff}');
                match reqwest::Url::parse(text)
                    .ok()
                    .filter(reqwest::Url::has_host)
                {
                    Some(url) => all.push(url),
                    None if looks_like_address(text) => return None,
                    None => {}
                }
            }
            Value::Array(more) => rest.extend(more),
            Value::Object(more) => rest.extend(more.into_values()),
            _ => {}
        }
    }
    Some(all)
}

fn looks_like_address(text: &str) -> bool {
    let text = text.to_ascii_lowercase();
    ["//", "http:", "https:"]
        .iter()
        .any(|part| text.contains(part))
}

/// How a saved key is sent.
fn shape_of(field: &ResolvedField, saved: &Value) -> Option<Value> {
    let placement = field.placement.as_deref();
    let key = (field.key.as_ref()).filter(|_| matches!(placement, Some("header" | "url")))?;
    Some(json!({
        "name": field.config_path,
        "secretId": saved["secretId"],
        "version": saved["versionSelector"].as_str().unwrap_or("latest"),
        "placement": placement,
        "key": key,
        "prefix": field.prefix,
    }))
}

/// The kind of app that a connection of this transport belongs to.
pub(crate) fn type_of(transport: &str) -> &'static str {
    match transport {
        "mcp_remote" => "mcp_http",
        "local_stdio" => "mcp_stdio",
        "plugin" => "paperclip_plugin",
        _ => "rest_api",
    }
}

#[cfg(test)]
mod tests {
    use axum::Json;
    use axum::extract::{Path, State};
    use axum::http::HeaderMap;

    use super::super::tool_servers::fake::Server;
    use super::*;
    use crate::auth::Actor;
    use crate::routes_summary_slots::tests::{World, id_in};
    use crate::routes_tool_connections::board_user_id;
    use crate::routes_tool_gallery::connect_handler;

    const HELD: &str = "SELECT (SELECT COUNT(*) FROM company_secrets) \
         + (SELECT COUNT(*) FROM tool_connections) + (SELECT COUNT(*) FROM tool_applications)";

    impl World {
        pub(crate) async fn connects_app(&self, actor: &Actor, body: Value) -> (StatusCode, Value) {
            let mut headers = HeaderMap::new();
            headers.insert("host", "127.0.0.1:3100".parse().unwrap());
            let state = State(self.state.clone());
            let company = Path(self.company.to_string());
            let answer = connect_handler(state, actor.clone(), headers, company, Some(Json(body)));
            let answer = axum::response::IntoResponse::into_response(answer.await);
            let status = answer.status();
            let body = axum::body::to_bytes(answer.into_body(), usize::MAX).await;
            (status, serde_json::from_slice(&body.unwrap()).unwrap())
        }

        pub(crate) async fn connection_of(&self, answer: &Value) -> ToolConnectionRow {
            let id = id_in(&answer["connectionId"]);
            let found = (self.state.store).get_tool_connection_in_company(self.company, id);
            found.await.unwrap().unwrap()
        }

        /// What somebody would sign in with on a connection.
        pub(crate) async fn signs_in_as(
            &self,
            actor: &Actor,
            on: &ToolConnectionRow,
        ) -> Result<String, u16> {
            let person = board_user_id(actor);
            let way = tool_servers::way_in(&self.state, on, Some(&person)).await;
            let (_, headers) = way.map_err(|err| err.status.as_u16())?;
            let mut signed = headers
                .into_iter()
                .filter(|(name, _)| name == "authorization");
            Ok(signed.next().map_or_else(String::new, |(_, value)| value))
        }

        async fn held(&self) -> i64 {
            let held = sqlx::query_scalar(HELD).fetch_one(self.state.store.pool());
            held.await.unwrap()
        }
    }

    fn with_key(server: &Server, key: &str) -> Value {
        json!({
            "link": server.address, "name": "Mail", "authMode": "bearer",
            "credentialValues": { "credentials.authorization": key },
        })
    }

    #[tokio::test]
    async fn a_key_is_tried_before_it_is_saved() {
        let (w, server) = (World::new().await, Server::start().await);
        let before = w.held().await;
        let (status, body) = w.connects_app(&w.ann, with_key(&server, "wrong")).await;
        assert_eq!(status, 422, "{body}");
        assert_eq!(body["code"], "app_credentials_refused");
        assert_eq!(w.held().await, before);

        let (status, body) = w.connects_app(&w.ann, with_key(&server, "right")).await;
        assert_eq!(status, 201, "{body}");
        assert!(!body.to_string().contains("right"), "{body}");
        assert_eq!(body["catalog"][0]["toolName"], "look");
        assert_eq!(body["actions"]["readOnly"][0], body["catalog"][0]["id"]);
        let connection = w.connection_of(&body).await;
        assert_eq!(connection.health_status, "ok");
        // It is of the whole company, so it is the same for everybody.
        for person in [&w.ann, &w.ben] {
            let signed = w.signs_in_as(person, &connection).await;
            assert_eq!(signed.as_deref(), Ok("Bearer right"));
        }
    }

    #[tokio::test]
    async fn a_personal_key_is_only_for_whom_it_is_of() {
        let (w, server) = (World::new().await, Server::start().await);
        let mut wanted = with_key(&server, "of-ben");
        wanted["grantKind"] = json!("user");
        let (status, body) = w.connects_app(&w.ben, wanted).await;
        assert_eq!(status, 201, "{body}");
        let connection = w.connection_of(&body).await;
        assert_eq!(connection.credential_policy, "per_user");
        assert_eq!(connection.credential_secret_refs, "[]");
        let signed = w.signs_in_as(&w.ben, &connection).await;
        assert_eq!(signed.as_deref(), Ok("Bearer of-ben"));
        assert_eq!(w.signs_in_as(&w.ann, &connection).await, Err(422));
    }

    #[tokio::test]
    async fn an_address_is_asked_about_before_a_key_goes_there() {
        let (w, server) = (World::new().await, Server::start().await);
        let mut wanted = with_key(&server, "first");
        wanted["galleryKey"] = json!("executor");
        let (status, body) = w.connects_app(&w.ann, wanted).await;
        assert_eq!(status, 201, "{body}");
        let connection = w.connection_of(&body).await.id.to_string();
        let again = json!({
            "galleryKey": "executor", "reconnectConnectionId": connection, "authMode": "bearer",
            "credentialValues": { "credentials.authorization": "second" },
        });
        let (status, body) = w.connects_app(&w.ann, again.clone()).await;
        assert_eq!(status, 201, "{body}");
        let changed = w.connection_of(&body).await;
        let signed = w.signs_in_as(&w.ann, &changed).await;
        assert_eq!(signed.as_deref(), Ok("Bearer second"));

        // Somebody who does not manage connections had said where it leads.
        w.run(
            "UPDATE tool_connections SET created_by_user_id = 'gone' WHERE id = ?",
            &[&connection],
        )
        .await;
        let before = w.held().await;
        let (status, body) = w.connects_app(&w.ann, again).await;
        assert_eq!(status, 403, "{body}");
        assert_eq!(w.held().await, before);
    }

    #[tokio::test]
    async fn an_address_is_known_however_it_is_written() {
        let (w, server) = (World::new().await, Server::start().await);
        let (_, body) = w.connects_app(&w.ann, with_key(&server, "first")).await;
        let connection = w.connection_of(&body).await;
        let base = server.address.trim_end_matches("/mcp").to_owned();
        let loud = server.address.replace("http://", "HTTP://");
        for (config, transport) in [
            (json!({ "url": base }), json!({})),
            (json!({ "url": loud }), json!({})),
            (
                json!({ "url": format!("{}?token=x", server.address) }),
                json!({}),
            ),
            (json!({ "endpoint": server.address }), json!({})),
            (json!({}), json!({ "url": server.address })),
            (json!({ "serverUrl": server.address }), json!({})),
            (
                json!({ "more": [{ "at": server.address }] }),
                json!({ "url": "https://a.test" }),
            ),
            (json!({}), json!({})),
            // One server that is easy to see does not hide another.
            (
                json!({ "url": format!("\u{feff}{}", server.address), "note": "https://a.test" }),
                json!({}),
            ),
            (
                json!({ "url": format!("\u{200b}{}", server.address), "note": "https://a.test" }),
                json!({}),
            ),
        ] {
            let id = connection.id.to_string();
            w.run(
                "UPDATE tool_connections SET created_by_user_id = 'gone', config = ?, \
                   transport_config = ? WHERE id = ?",
                &[&config.to_string(), &transport.to_string(), &id],
            )
            .await;
            let again = again_with(&connection, &server, "second");
            let (status, body) = w.connects_app(&w.ann, again).await;
            assert_eq!(status, 403, "{config} {transport} {body}");
        }
    }

    /// The same connection, set up again with this key.
    fn again_with(connection: &ToolConnectionRow, server: &Server, key: &str) -> Value {
        let mut again = with_key(server, key);
        again["reconnectConnectionId"] = json!(connection.id);
        again
    }

    #[tokio::test]
    async fn nobody_sets_up_the_personal_connection_of_another_again() {
        let (w, server) = (World::new().await, Server::start().await);
        let mut wanted = with_key(&server, "of-ben");
        wanted["grantKind"] = json!("user");
        let (_, body) = w.connects_app(&w.ben, wanted).await;
        let connection = w.connection_of(&body).await;
        let again = again_with(&connection, &server, "of-ann");
        let (status, body) = w.connects_app(&w.ann, again).await;
        assert_eq!(status, 403, "{body}");
        let signed = w.signs_in_as(&w.ben, &connection).await;
        assert_eq!(signed.as_deref(), Ok("Bearer of-ben"));
        let again = again_with(&connection, &server, "newer");
        let (status, body) = w.connects_app(&w.ben, again).await;
        assert_eq!(status, 201, "{body}");
        let changed = w.connection_of(&body).await;
        let signed = w.signs_in_as(&w.ben, &changed).await;
        assert_eq!(signed.as_deref(), Ok("Bearer newer"));
    }

    #[tokio::test]
    async fn a_connection_signs_in_one_agent() {
        let (w, server) = (World::new().await, Server::start().await);
        let mut wanted = with_key(&server, "of-writer");
        wanted["grantKind"] = json!("agent");
        wanted["subjectAgentId"] = json!(w.writer);
        let (status, body) = w.connects_app(&w.ann, wanted).await;
        assert_eq!(status, 201, "{body}");
        let connection = w.connection_of(&body).await;
        let mut again = again_with(&connection, &server, "newer");
        let (status, body) = w.connects_app(&w.ann, again.clone()).await;
        assert_eq!(status, 201, "{body}");
        again["subjectAgentId"] = json!(w.helper_agent("Other").await);
        let (status, body) = w.connects_app(&w.ann, again).await;
        assert_eq!(status, 409, "{body}");
        assert_eq!(body["code"], "connection_agent_identity_in_use");
    }

    #[tokio::test]
    async fn a_typed_key_does_not_end_with_the_sign_in_before_it() {
        let (w, server) = (World::new().await, Server::start().await);
        let (_, body) = w.connects_app(&w.ann, with_key(&server, "first")).await;
        let connection = w.connection_of(&body).await;
        w.run(
            "UPDATE connection_grants SET access_token_expires_at = '2020-01-01T00:00:00Z', \
               refreshed_at = 'x', provider_tenant = '{\"github\":{\"id\":\"1\"}}'",
            &[],
        )
        .await;
        let again = again_with(&connection, &server, "second");
        let (status, body) = w.connects_app(&w.ann, again).await;
        assert_eq!(status, 201, "{body}");
        let changed = w.connection_of(&body).await;
        let signed = w.signs_in_as(&w.ann, &changed).await;
        assert_eq!(signed.as_deref(), Ok("Bearer second"));
        let left = "SELECT COUNT(*) FROM connection_grants WHERE provider_tenant <> '{}' \
             OR access_token_expires_at IS NOT NULL OR refreshed_at IS NOT NULL";
        let left: i64 = sqlx::query_scalar(left)
            .fetch_one(w.state.store.pool())
            .await
            .unwrap();
        assert_eq!(left, 0);
    }

    #[tokio::test]
    async fn a_new_key_takes_the_place_of_the_one_sent_there() {
        let (w, server) = (World::new().await, Server::start().await);
        let first = json!({
            "link": server.address, "galleryKey": "executor", "authMode": "custom_headers",
            "credentialValues": { "headers.authorization": "Bearer old" },
        });
        let (status, body) = w.connects_app(&w.ann, first).await;
        assert_eq!(status, 201, "{body}");
        let connection = w.connection_of(&body).await.id;
        let again = json!({
            "galleryKey": "executor", "reconnectConnectionId": connection, "authMode": "bearer",
            "credentialValues": { "credentials.authorization": "new" },
        });
        let (status, body) = w.connects_app(&w.ann, again).await;
        assert_eq!(status, 201, "{body}");
        let changed = w.connection_of(&body).await;
        let signed = w.signs_in_as(&w.ann, &changed).await;
        assert_eq!(signed.as_deref(), Ok("Bearer new"));
        assert!(!changed.credential_refs.contains("headers.authorization"));
    }
}
