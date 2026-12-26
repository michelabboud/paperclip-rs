//! Makes the app of a Slack connection, has it installed and connects it (P119,
//! plan `docs/plans/parity/p119-slack-app.md`; TS `connectors/slack/setup/`).
//!
//! The token that makes the app is only used and never kept. What Slack answers
//! is not told, only what it means here.

use axum::http::StatusCode;
use base64::Engine;
use base64::prelude::BASE64_URL_SAFE_NO_PAD;
use paperclip_db::chat_slack_app::{Installed, MadeApp, SlackApp, SlackInstall, SlackNames};
use paperclip_db::{ChatEndpointRow, StoreError};
use serde_json::{Map, Value, json};
use time::Duration;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::chat_sending::message_waits;
use super::secrets::global_provider;
use super::slack_api::{REFUSED, SCOPES, Slack, UNCLEAR};
use crate::AppState;
use crate::auth::{Actor, sha256_hex};
use crate::error::ApiError;
use crate::routes_chat::{channel_secret, connect_slack, endpoint_json, ingress_plaintext};
use crate::routes_issues::board_user_id;
use crate::routes_privacy::note_change;

const AUTHORIZE: &str = "https://slack.com/oauth/v2/authorize";
const INSTALL_WITHIN: Duration = Duration::minutes(10);
const LONGEST_CODE: usize = 4_096;
const LONGEST_DESCRIPTION: usize = 140;
/// How many people are greeted in one go.
const GREETINGS: usize = 5;
/// The app is there, but does not know yet what to tell us of.
const EVENTS_MISSING: &str = "slack_manifest_update_pending";
/// What the tools for agents need besides (TS `SLACK_BOT_TOOL_SCOPES`).
pub(super) const TOOL_SCOPES: [&str; 14] = [
    "im:write",
    "emoji:read",
    "pins:read",
    "pins:write",
    "bookmarks:read",
    "bookmarks:write",
    "channels:manage",
    "channels:write.topic",
    "groups:write",
    "groups:write.topic",
    "canvases:read",
    "canvases:write",
    "lists:read",
    "lists:write",
];
/// What Slack is to tell us of.
const EVENTS: [&str; 21] = [
    "agent_session_stopped",
    "app_mention",
    "message.channels",
    "message.groups",
    "message.im",
    "message.mpim",
    "member_joined_channel",
    "member_left_channel",
    "channel_left",
    "group_left",
    "reaction_added",
    "reaction_removed",
    "channel_archive",
    "group_archive",
    "channel_unarchive",
    "group_unarchive",
    "channel_deleted",
    "channel_rename",
    "group_rename",
    "app_uninstalled",
    "tokens_revoked",
];

/// What people are told of a code (TS `slackRegistrationErrorMessage`).
fn words_for(code: &str) -> &'static str {
    match code {
        "slack_configuration_token_invalid" => {
            "Slack rejected the app configuration access token. Generate a new access token and \
             try again."
        }
        "slack_manifest_invalid" => {
            "Slack rejected this app configuration. Check the app details or use manual setup."
        }
        "slack_setup_rate_limited" => {
            "Slack is limiting setup requests. Wait a minute and try again."
        }
        "slack_setup_permission_denied" => {
            "Slack requires permission to create or install this app. Ask your workspace \
             administrator."
        }
        "slack_approval_required" => {
            "Your Slack workspace requires approval. Continue in Slack to request it."
        }
        "slack_approval_pending" => {
            "Slack is waiting for your workspace administrator to approve this app."
        }
        "slack_approval_denied" => {
            "Your Slack administrator declined this installation. Contact them to continue."
        }
        _ => "Slack setup could not be completed. Resume setup and try again.",
    }
}

fn refused(code: &'static str) -> ApiError {
    let code = if code == REFUSED { UNCLEAR } else { code };
    let status = StatusCode::UNPROCESSABLE_ENTITY;
    ApiError::detailed(status, words_for(code), code, json!({}))
}

/// How an app is called when nobody says (TS `defaultSlackAppConfiguration`).
pub(crate) fn names_after(agent: &str) -> SlackNames {
    let mut bot = String::new();
    for letter in agent.to_lowercase().chars() {
        let is_plain = letter.is_ascii_alphanumeric() || matches!(letter, '.' | '_' | '-');
        match letter {
            letter if is_plain => bot.push(letter),
            _ if bot.ends_with('-') => {}
            _ => bot.push('-'),
        }
    }
    let bot: String = bot.trim_matches('-').chars().take(24).collect();
    let bot = match bot.is_empty() {
        true => "paperclip-agent".to_owned(),
        false => bot,
    };
    let mut command = String::from("/");
    for letter in bot.chars() {
        match letter {
            '.' | '_' if command.ends_with('-') => {}
            '.' | '_' => command.push('-'),
            letter => command.push(letter),
        }
    }
    SlackNames {
        app: format!("{bot}-paperclip"),
        bot,
        command,
    }
}

/// How somebody wants to get an app for Slack, and how it is to be called.
pub(crate) fn read_wishes(
    provider: &str,
    sent: &Map<String, Value>,
) -> Result<(Option<String>, Option<SlackNames>), ApiError> {
    let (method, names) = (sent.get("slackSetupMethod"), sent.get("slackApp"));
    if provider != "slack" && (method.is_some() || names.is_some()) {
        return Err(ApiError::validation(
            "slackApp and slackSetupMethod only apply to Slack connections",
        ));
    }
    let method = match method.map(Value::as_str) {
        None => None,
        Some(Some("managed")) => {
            return Err(ApiError::forbidden("Managed Slack setup is unavailable"));
        }
        Some(Some(method @ ("automatic" | "manual" | "existing"))) => Some(method.to_owned()),
        Some(_) => {
            return Err(ApiError::validation(
                "slackSetupMethod must be automatic, manual or existing",
            ));
        }
    };
    Ok((method, names.map(read_names).transpose()?))
}

/// How somebody wants the app to be called.
fn read_names(value: &Value) -> Result<SlackNames, ApiError> {
    let wrong = |what: &str| ApiError::validation(format!("slackApp.{what}"));
    let fields = value
        .as_object()
        .ok_or_else(|| wrong("must be an object"))?;
    if fields.len() != 3 {
        return Err(wrong("has appName, botName and command, and nothing else"));
    }
    let field = |name: &str| fields.get(name).and_then(Value::as_str).map(str::trim);
    let is_of = |text: &str, more: &str| {
        let is_plain = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit();
        text.bytes()
            .all(|b| is_plain(b) || more.as_bytes().contains(&b))
    };
    let app = field("appName").filter(|app| (1..=35).contains(&app.chars().count()));
    let app = app.ok_or_else(|| wrong("appName must have 1 to 35 characters"))?;
    let bot = field("botName").filter(|bot| (1..=80).contains(&bot.len()) && is_of(bot, "._-"));
    let bot = bot.ok_or_else(|| {
        wrong("botName has lowercase letters, numbers, dots, hyphens or underscores")
    })?;
    let command = field("command").filter(|command| {
        let name = command.strip_prefix('/').unwrap_or_default();
        (1..=31).contains(&name.len()) && is_of(name, "_-")
    });
    let command = command.ok_or_else(|| {
        wrong("command starts with / and has lowercase letters, numbers, hyphens or underscores")
    })?;
    Ok(SlackNames {
        app: app.to_owned(),
        bot: bot.to_owned(),
        command: command.to_owned(),
    })
}

/// Where Slack reaches this server. It only calls and leads to such addresses.
pub(super) fn origin(state: &AppState) -> Result<String, ApiError> {
    let Some(origin) = state.config.public_mcp_origin.as_deref() else {
        return Err(ApiError::bad_request(
            "Configure a public HTTPS URL before creating a Slack app",
        ));
    };
    let url = reqwest::Url::parse(origin).ok().filter(|url| {
        url.scheme() == "https"
            && url.username().is_empty()
            && url.password().is_none()
            && url.path() == "/"
            && url.query().is_none()
            && url.fragment().is_none()
    });
    let url = url.ok_or_else(|| {
        ApiError::bad_request("Slack setup requires a configured public HTTPS origin")
    })?;
    Ok(url.origin().ascii_serialization())
}

fn callback_of(origin: &str) -> String {
    format!("{origin}/api/chat-slack/oauth/callback")
}

fn webhook_of(origin: &str, endpoint: &ChatEndpointRow) -> String {
    format!("{origin}/api/chat-webhooks/{}/slack", endpoint.public_id)
}

/// What the app is and may do (TS `buildSlackAppManifest`).
fn manifest(names: &SlackNames, agent: &str, webhook: &str, callback: &str) -> Value {
    let about = format!("Talk to {agent} and manage work in Paperclip.");
    let about: String = about.chars().take(LONGEST_DESCRIPTION).collect();
    let scopes: Vec<_> = SCOPES.iter().chain(&TOOL_SCOPES).collect();
    json!({
        "display_information": { "name": names.app, "description": about },
        "features": {
            "app_home": {
                "home_tab_enabled": false,
                "messages_tab_enabled": true,
                "messages_tab_read_only_enabled": false,
            },
            "agent_view": {
                "agent_description": "Work with a Paperclip agent in a task-backed conversation.",
            },
            "bot_user": { "display_name": names.bot },
            "slash_commands": [{
                "command": names.command,
                "description": format!("Start or manage work with {agent}"),
                "usage_hint": "status | new | close | <task>",
                "should_escape": false,
                "url": webhook,
            }],
        },
        "oauth_config": { "scopes": { "bot": scopes }, "redirect_urls": [callback] },
        "settings": {
            "org_deploy_enabled": false,
            "socket_mode_enabled": false,
            "token_rotation_enabled": false,
            "event_subscriptions": { "request_url": webhook, "bot_events": EVENTS },
            "interactivity": { "is_enabled": true, "request_url": webhook },
        },
    })
}

/// The app was made for the addresses that this server had then.
fn check_addresses(
    state: &AppState,
    app: &SlackApp,
    endpoint: &ChatEndpointRow,
) -> Result<(), ApiError> {
    let origin = origin(state)?;
    let told = |what: &str| {
        ApiError::conflict(format!(
            "{what} changed. Restore its configured address or update the Slack app and use \
             manual setup."
        ))
    };
    if app.callback.as_deref() != Some(callback_of(&origin).as_str()) {
        return Err(told("The Paperclip URL"));
    }
    let manifest = app.manifest.as_ref().unwrap_or(&Value::Null);
    let events = &manifest["settings"]["event_subscriptions"]["request_url"];
    if events.as_str() != Some(webhook_of(&origin, endpoint).as_str()) {
        return Err(told("The Slack webhook address"));
    }
    Ok(())
}

async fn note(state: &AppState, actor: &Actor, app: &SlackApp, what: &str, code: Option<&str>) {
    let mut details = json!({ "endpointId": app.endpoint, "appId": app.app_id });
    if let Some(code) = code {
        details["code"] = json!(code);
    }
    let action = format!("chat_slack.{what}");
    let entity = ("chat_endpoint", app.endpoint);
    note_change(state, actor, app.company, &action, entity, &details).await;
}

fn sealed(state: &AppState, company: Uuid, secret: &str) -> Result<String, ApiError> {
    let provider = global_provider(&state.config);
    let sealed = provider.and_then(|keys| keys.encrypt(&company.to_string(), secret));
    sealed.map_err(|err| ApiError::internal(err.to_string()))
}

fn opened(state: &AppState, company: Uuid, secret: Option<&str>) -> Option<String> {
    let provider = global_provider(&state.config).ok()?;
    provider.decrypt(&company.to_string(), secret?).ok()
}

/// A name that Slack gives, such as `T012AB`.
pub(super) fn is_name(text: &str, first: &[u8]) -> bool {
    let bytes = text.as_bytes();
    bytes.len() > 1
        && first.contains(&bytes[0])
        && bytes[1..]
            .iter()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
}

async fn app_of(state: &AppState, endpoint: Uuid) -> Result<SlackApp, ApiError> {
    let app = state.store.slack_app(endpoint).await?;
    app.ok_or_else(|| ApiError::conflict("Slack registration is unavailable"))
}

/// What somebody asks for an app with.
pub(crate) struct MakeApp {
    pub(crate) request: Uuid,
    pub(crate) token: String,
    /// They looked in Slack, and it is not there.
    pub(crate) is_not_there: bool,
}

/// Has Slack make the app of a new connection. When that does not go well, the
/// connection tells how far it got.
pub(crate) async fn make(
    state: &AppState,
    actor: &Actor,
    endpoint: &ChatEndpointRow,
    asked: &MakeApp,
    slack: &Slack,
) -> Result<(), ApiError> {
    let store = &state.store;
    let app = app_of(state, endpoint.id).await?;
    if app.method != "automatic" || app.status.as_deref() == Some("removed") {
        return Err(ApiError::conflict("Resume the selected Slack setup method"));
    }
    if app.app_id.is_some() {
        if app.error.as_deref() == Some(EVENTS_MISSING) && endpoint.status == "draft" {
            set_events(state, actor, endpoint, &app, &asked.token, slack).await?;
        }
        return Ok(());
    }
    let is_open = matches!(app.status.as_deref(), Some("creating" | "uncertain"));
    if app.request.as_deref() == Some(asked.request.to_string().as_str())
        || (is_open && !asked.is_not_there)
    {
        return Ok(());
    }
    if endpoint.status != "draft" || endpoint.bot_external_id.is_some() {
        return Err(ApiError::conflict(
            "Automatic creation is only available for a new Slack connection",
        ));
    }
    let origin = origin(state)?;
    let agent = store.get_agent(endpoint.assigned_agent_id).await?;
    let (webhook, callback) = (webhook_of(&origin, endpoint), callback_of(&origin));
    let whole = manifest(&app.names, &agent.name, &webhook, &callback);
    let (text, token) = (whole.to_string(), Some(asked.token.as_str()));
    let fields = [("manifest", text.as_str())];
    let checked = slack.call("apps.manifest.validate", &fields, token).await;
    checked.map_err(refused)?;

    let by = board_user_id(actor);
    let request = (asked.request, asked.is_not_there);
    if !store
        .begin_slack_app(endpoint.id, request, (&whole, &callback), &by)
        .await?
    {
        return Ok(());
    }
    let app = app_of(state, endpoint.id).await?;
    note(state, actor, &app, "creation_started", None).await;
    // Slack asks at the address for events whether it is ours, and we can only
    // answer that with the secret that comes with the app.
    let mut first = whole.clone();
    if let Some(settings) = first["settings"].as_object_mut() {
        settings.remove("event_subscriptions");
    }
    let text = first.to_string();
    let fields = [("manifest", text.as_str())];
    let kept = match slack.call("apps.manifest.create", &fields, token).await {
        Ok(made) => keep(state, actor, endpoint, &app, &made).await,
        Err(code) => Err(code),
    };
    if let Err(code) = kept {
        // Only a clear no says that there is none.
        let (status, code) = match code {
            UNCLEAR | REFUSED => ("uncertain", "slack_creation_uncertain"),
            code => ("failed", code),
        };
        store.note_slack_app(&app, Some(status), Some(code)).await?;
        note(state, actor, &app, "creation_failed", Some(code)).await;
        return Ok(());
    }
    let app = app_of(state, endpoint.id).await?;
    note(state, actor, &app, "app_created", None).await;
    set_events(state, actor, endpoint, &app, &asked.token, slack).await
}

/// Keeps what came with a new app.
async fn keep(
    state: &AppState,
    actor: &Actor,
    endpoint: &ChatEndpointRow,
    app: &SlackApp,
    made: &Value,
) -> Result<(), &'static str> {
    let secrets = &made["credentials"];
    let told = |value: &Value| {
        value
            .as_str()
            .filter(|text| !text.is_empty())
            .map(str::to_owned)
    };
    let is_number = |text: &str| !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit());
    let id = told(&made["app_id"]).filter(|id| is_name(id, b"A"));
    let client = told(&secrets["client_id"]).filter(|id| {
        id.split_once('.')
            .is_some_and(|(one, two)| is_number(one) && is_number(two))
    });
    let both = (
        told(&secrets["client_secret"]),
        told(&secrets["signing_secret"]),
    );
    let (Some(id), Some(client_id), (Some(secret), Some(signing))) = (id, client, both) else {
        return Err(UNCLEAR);
    };
    let lost = |err: ApiError| {
        // By its name somebody finds it in Slack.
        tracing::error!(%err, endpoint = %app.endpoint, app = %id, "a new Slack app could not be kept");
        UNCLEAR
    };
    let made = MadeApp {
        id: id.clone(),
        client_id,
        client_secret: sealed(state, app.company, &secret).map_err(lost)?,
        signing_secret: channel_secret(state, endpoint, "ingress", &signing).map_err(lost)?,
    };
    let by = board_user_id(actor);
    let kept = state.store.slack_app_made(app, &made, Some(&by)).await;
    kept.map_err(|err| lost(err.into()))
}

/// Tells the app what to send here. That can be done again.
async fn set_events(
    state: &AppState,
    actor: &Actor,
    endpoint: &ChatEndpointRow,
    app: &SlackApp,
    token: &str,
    slack: &Slack,
) -> Result<(), ApiError> {
    check_addresses(state, app, endpoint)?;
    let (Some(id), Some(manifest)) = (&app.app_id, &app.manifest) else {
        return Err(ApiError::conflict("Slack registration is unavailable"));
    };
    let manifest = manifest.to_string();
    let fields = [("app_id", id.as_str()), ("manifest", manifest.as_str())];
    let done = slack
        .call("apps.manifest.update", &fields, Some(token))
        .await;
    let (what, left) = match done {
        Ok(_) => ("manifest_updated", None),
        Err(code) => {
            tracing::warn!(code, endpoint = %app.endpoint, "a Slack app does not know its events yet");
            ("manifest_update_failed", Some(EVENTS_MISSING))
        }
    };
    state.store.note_slack_app(app, None, left).await?;
    note(state, actor, app, what, left).await;
    Ok(())
}

/// Where somebody installs the app. Only they can finish that.
pub(crate) async fn begin_install(
    state: &AppState,
    actor: &Actor,
    endpoint: &ChatEndpointRow,
    session: &str,
) -> Result<Value, ApiError> {
    let app = app_of(state, endpoint.id).await?;
    let (Some(client), false) = (&app.client_id, app.status.as_deref() == Some("removed")) else {
        return Err(ApiError::conflict(
            "Create this Slack app before installing it",
        ));
    };
    if app.error.as_deref() == Some(EVENTS_MISSING) {
        return Err(ApiError::conflict(
            "Finish configuring the saved Slack app before installing it",
        ));
    }
    if app.method != "automatic"
        || matches!(endpoint.status.as_str(), "paused" | "revoked" | "archived")
    {
        return Err(ApiError::conflict(
            "Resume this connection before installing it",
        ));
    }
    check_addresses(state, &app, endpoint)?;
    let mut raw = [0_u8; 32];
    getrandom::fill(&mut raw).map_err(|err| ApiError::internal(err.to_string()))?;
    let secret = BASE64_URL_SAFE_NO_PAD.encode(raw);
    let until = paperclip_domain::now() + INSTALL_WITHIN;
    let (hash, person) = (sha256_hex(&secret), board_user_id(actor));
    let who = (person.as_str(), session);
    state
        .store
        .begin_slack_install(&app, &hash, who, until)
        .await?;
    let scopes: Vec<_> = SCOPES.iter().chain(&TOOL_SCOPES).copied().collect();
    let scopes = scopes.join(",");
    let mut fields = vec![
        ("client_id", client.as_str()),
        ("scope", scopes.as_str()),
        ("state", secret.as_str()),
        ("redirect_uri", app.callback.as_deref().unwrap_or_default()),
    ];
    if let Some(team) = &app.workspace {
        fields.push(("team", team));
    }
    let url = reqwest::Url::parse_with_params(AUTHORIZE, &fields);
    let url = url.map_err(|err| ApiError::internal(err.to_string()))?;
    note(state, actor, &app, "installation_started", None).await;
    Ok(json!({ "authorizationUrl": url.as_str(), "expiresAt": paperclip_db::fmt_time(until) }))
}

/// The installation with that secret, when it is for them.
pub(crate) async fn install_of(
    state: &AppState,
    actor: &Actor,
    (secret, session): (&str, &str),
) -> Result<SlackInstall, ApiError> {
    let found = match secret.len() {
        43 => state.store.slack_install(&sha256_hex(secret)).await?,
        _ => return Err(ApiError::bad_request("Invalid Slack authorization state")),
    };
    let person = board_user_id(actor);
    let found = found.filter(|one| one.person == person && one.session == session);
    found.ok_or_else(|| {
        ApiError::forbidden(
            "Slack authorization expired or belongs to another session. Resume setup and install \
             again.",
        )
    })
}

/// Somebody comes back from Slack, with a code or with why there is none. What
/// came of it is told with the connection.
pub(crate) async fn finish_install(
    state: &AppState,
    actor: &Actor,
    (install, secret): (&SlackInstall, &str),
    came: Result<&str, &str>,
    slack: &Slack,
) -> Result<(), ApiError> {
    let (store, app) = (&state.store, &install.app);
    let endpoint = store.get_chat_endpoint(app.endpoint).await?;
    if !install.is_over {
        if matches!(endpoint.status.as_str(), "paused" | "revoked" | "archived") {
            return Err(ApiError::conflict(
                "Slack setup changed. Resume the saved connection and install again.",
            ));
        }
        check_addresses(state, app, &endpoint)?;
    }
    if !store.end_slack_install(&sha256_hex(secret)).await? {
        return Err(ApiError::conflict(
            "This Slack authorization was already used",
        ));
    }
    let got = match came {
        _ if install.is_over => Err("slack_install_expired"),
        Err("access_denied") => Err("slack_install_declined"),
        Err(_) => Err("slack_install_failed"),
        Ok(code) => trade(state, (app, &endpoint), code, slack).await,
    };
    let got = match got {
        Ok((workspace, bot_user, token, account)) => Installed {
            workspace,
            bot_user,
            bot_token: sealed(state, app.company, &token)?,
            account,
            person: board_user_id(actor),
        },
        Err(code) => {
            store.note_slack_app(app, None, Some(code)).await?;
            note(state, actor, app, "installation_failed", Some(code)).await;
            return Ok(());
        }
    };
    store.slack_app_installed(app, &got).await?;
    resume(state, actor, app.endpoint, slack).await
}

/// Trades the code for the token of the bot. The workspace, the bot, its token
/// and who installed it.
async fn trade(
    state: &AppState,
    (app, endpoint): (&SlackApp, &ChatEndpointRow),
    code: &str,
    slack: &Slack,
) -> Result<(String, String, String, String), &'static str> {
    const FAILED: &str = "slack_install_failed";
    const OTHER: &str = "slack_install_identity_mismatch";
    let secret = opened(state, app.company, app.client_secret.as_deref());
    let (Some(secret), 1..=LONGEST_CODE) = (secret, code.len()) else {
        return Err(FAILED);
    };
    let fields = [
        ("code", code),
        ("client_id", app.client_id.as_deref().unwrap_or_default()),
        ("client_secret", secret.as_str()),
        ("redirect_uri", app.callback.as_deref().unwrap_or_default()),
    ];
    let got = slack.call("oauth.v2.access", &fields, None);
    let got = got.await.map_err(|_| FAILED)?;
    let told = |value: &Value| value.as_str().map(str::to_owned);
    let team = told(&got["team"]["id"]).filter(|id| is_name(id, b"T"));
    let bot = told(&got["bot_user_id"]).filter(|id| is_name(id, b"UW"));
    let token = told(&got["access_token"]).filter(|token| token.starts_with("xoxb-"));
    let is_app = got["app_id"].as_str() == app.app_id.as_deref() && got["token_type"] == "bot";
    let (true, Some(team), Some(bot), Some(token)) = (is_app, team, bot, token) else {
        return Err(OTHER);
    };
    let is_same = |known: &Option<String>, now: &String| known.as_ref().is_none_or(|k| k == now);
    if !is_same(&app.workspace, &team)
        || !is_same(&app.bot_user, &bot)
        || !is_same(&endpoint.provider_account_id, &team)
        || !is_same(&endpoint.bot_external_id, &bot)
    {
        return Err(OTHER);
    }
    let granted = got["scope"].as_str().unwrap_or_default();
    let granted: Vec<_> = granted.split(',').map(str::trim).collect();
    let mut wanted = SCOPES.iter().chain(&TOOL_SCOPES);
    if !wanted.all(|scope| granted.contains(scope)) {
        return Err("slack_install_scopes_missing");
    }
    let who = told(&got["authed_user"]["id"]);
    let who = who.filter(|id| is_name(id, b"UW") && *id != bot);
    let who = who.ok_or("slack_install_account_missing")?;
    Ok((team, bot, token, who))
}

/// Goes on with an app that is installed.
pub(crate) async fn resume(
    state: &AppState,
    actor: &Actor,
    endpoint: Uuid,
    slack: &Slack,
) -> Result<(), ApiError> {
    let app = app_of(state, endpoint).await?;
    match app.status.as_deref() {
        Some("configured") => {
            message_waits();
            return Ok(());
        }
        Some("credentials_saved") => {}
        _ => {
            return Err(ApiError::conflict(
                "Install this Slack app before connecting it",
            ));
        }
    }
    let (what, code) = match connect(state, actor, &app, slack).await {
        Ok(()) => {
            state.store.slack_app_connected(&app).await?;
            ("installation_completed", None)
        }
        Err(code) => {
            state.store.note_slack_app(&app, None, Some(code)).await?;
            ("configuration_failed", Some(code))
        }
    };
    note(state, actor, &app, what, code).await;
    message_waits();
    Ok(())
}

/// Connects the bot of the app, and whoever installed it with who they are
/// here.
async fn connect(
    state: &AppState,
    actor: &Actor,
    app: &SlackApp,
    slack: &Slack,
) -> Result<(), &'static str> {
    const UNDONE: &str = "slack_configuration_incomplete";
    let lost = |err: StoreError| {
        tracing::error!(%err, endpoint = %app.endpoint, "a Slack app could not be connected");
        UNDONE
    };
    let store = &state.store;
    let endpoint = store.get_chat_endpoint(app.endpoint).await.map_err(lost)?;
    check_addresses(state, app, &endpoint).map_err(|_| UNDONE)?;
    let token = opened(state, app.company, app.bot_token.as_deref()).ok_or(UNDONE)?;
    let who = slack.call("auth.test", &[], Some(&token)).await;
    let who = who.map_err(|code| match code {
        "slack_configuration_token_invalid" => "slack_install_token_invalid",
        _ => UNDONE,
    })?;
    if who["team_id"].as_str() != app.workspace.as_deref()
        || who["user_id"].as_str() != app.bot_user.as_deref()
    {
        return Err("slack_install_identity_mismatch");
    }
    let sent = json!({ "botToken": token });
    let connected = connect_slack(state, actor, &endpoint, &sent, slack).await;
    connected.map_err(|err| match err.code() {
        Some("chat_provider_permissions_missing") => "slack_install_scopes_missing",
        _ if err.told().contains("already represents another") => "slack_bot_already_connected",
        _ => UNDONE,
    })?;
    let missing = "slack_install_account_missing";
    let account = app.account.as_ref().ok_or(missing)?;
    // Who works at the server itself has no account to link.
    if account.is_linked || Uuid::parse_str(&account.person).is_err() {
        return Ok(());
    }
    let fields = [("user", account.id.as_str())];
    let answer = slack.call("users.info", &fields, Some(&token)).await;
    let user = answer.map_err(|_| UNDONE)?["user"].take();
    let workspace = app.workspace.as_deref().unwrap_or_default();
    if user["id"] != json!(account.id) || !is_a_person(&user, workspace) {
        return Err(missing);
    }
    let known = known_as(state, app.company, workspace, &user).await;
    let known = known.map_err(lost)?;
    let whose = (app.company, app.endpoint);
    let linked = store.link_slack_account(whose, known, &account.person);
    linked.await.map_err(|err| match err {
        StoreError::Conflict(_) => "slack_install_account_conflict",
        err => lost(err),
    })
}

/// Whether an account in Slack is one of somebody in that workspace.
pub(super) fn is_a_person(user: &Value, workspace: &str) -> bool {
    user["id"].as_str().is_some_and(|id| is_name(id, b"UW"))
        && user["id"] != "USLACKBOT"
        && user["team_id"] == workspace
        && user["is_bot"] == false
        && user["is_app_user"] != true
        && user["deleted"] != true
}

/// What an account in Slack is kept as here.
pub(super) async fn known_as(
    state: &AppState,
    company: Uuid,
    workspace: &str,
    user: &Value,
) -> Result<Uuid, StoreError> {
    let known = state.store.upsert_chat_external_principal(
        company,
        "slack",
        Some(workspace),
        user["id"].as_str().unwrap_or_default(),
        "user",
        user["real_name"].as_str(),
        user["name"].as_str(),
        false,
    );
    Ok(known.await?.id)
}

/// Greets who installed an app, and tells them once that Slack reaches us.
pub(super) async fn greet(
    state: &AppState,
    slack: &Slack,
    shutdown: &CancellationToken,
) -> Result<(), StoreError> {
    let store = &state.store;
    for _ in 0..GREETINGS {
        if shutdown.is_cancelled() {
            break;
        }
        let Some(greeting) = store.take_slack_greeting().await? else {
            break;
        };
        let words = match greeting.is_welcome {
            true => format!(
                "Hi, I’m {}. Your Slack account is connected to Paperclip.",
                greeting.agent_name
            ),
            false => "Your Slack connection is working! Now ask me a question about your \
                      Paperclip instance."
                .to_owned(),
        };
        let endpoint = store.get_chat_endpoint(greeting.endpoint).await?;
        let token = ingress_plaintext(state, &endpoint, Some(greeting.bot_token)).await;
        let how = match token {
            None => "failed",
            Some(token) => {
                let fields = [
                    ("channel", greeting.account.as_str()),
                    ("text", words.as_str()),
                    ("unfurl_links", "false"),
                    ("unfurl_media", "false"),
                ];
                match slack.call("chat.postMessage", &fields, Some(&token)).await {
                    Ok(_) => "sent",
                    Err(UNCLEAR) => "uncertain",
                    Err(_) => "failed",
                }
            }
        };
        store.slack_greeting_went(&greeting, how).await?;
    }
    Ok(())
}

/// A connection with how far its app got.
pub(crate) async fn shown(state: &AppState, endpoint: &ChatEndpointRow) -> Result<Value, ApiError> {
    let mut shown = endpoint_json(state, endpoint);
    if endpoint.provider != "slack" {
        return Ok(shown);
    }
    let app = state.store.slack_app(endpoint.id).await?;
    let (method, names) = match &app {
        Some(app) => (app.method.clone(), app.names.clone()),
        // From before Paperclip could make one.
        None => {
            let agent = state.store.get_agent(endpoint.assigned_agent_id).await?;
            ("manual".to_owned(), names_after(&agent.name))
        }
    };
    if let Some(setup) = shown["setup"].as_object_mut() {
        add_app(setup, &method, &names, app.as_ref());
    }
    Ok(shown)
}

fn add_app(
    setup: &mut Map<String, Value>,
    method: &str,
    names: &SlackNames,
    app: Option<&SlackApp>,
) {
    let mut add = |name: &str, value: Value| setup.insert(name.to_owned(), value);
    add("slackSetupMethod", json!(method));
    add("command", json!(names.command));
    add(
        "slackApp",
        json!({ "appName": names.app, "botName": names.bot, "command": names.command }),
    );
    add(
        "authorizationUrl",
        json!("https://api.slack.com/apps?new_app=1"),
    );
    add("providerUrl", json!("https://app.slack.com/"));
    let Some(app) = app else {
        return;
    };
    if let Some(status) = &app.status {
        let page = match &app.app_id {
            Some(id) => format!("https://api.slack.com/apps/{id}"),
            None => "https://api.slack.com/apps".to_owned(),
        };
        let made = json!({
            "status": status,
            "appId": app.app_id,
            "managementUrl": page,
            "errorCode": app.error,
        });
        add("slackRegistration", made);
    }
    if let Some(account) = &app.account {
        let account = json!({
            "externalUserId": account.id,
            "paperclipUserId": account.person,
            "status": if account.is_linked { "linked" } else { "pending" },
            "welcomeStatus": account.welcome,
            "verificationStatus": account.verification,
        });
        add("slackAccount", account);
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};

    use axum::Json;
    use axum::extract::{Path, Query, State};
    use axum::http::{HeaderMap, HeaderValue, Uri, header};
    use axum::response::{IntoResponse, Response};

    use super::*;
    use crate::auth::BoardSource;
    use crate::routes_chat::setup_chat_endpoint;
    use crate::routes_chat_slack_app::{come_back, finish, install_app};
    use crate::routes_summary_slots::tests::{World, status_of};

    const ORIGIN: &str = "https://clip.example";

    /// What was asked: the method, its fields and the token.
    pub(crate) type Asked = (String, HashMap<String, String>, String);

    /// Stands for Slack. It makes and installs one app, unless told otherwise.
    #[derive(Clone, Default)]
    pub(crate) struct AppMaker {
        asked: Arc<Mutex<Vec<Asked>>>,
        instead: Arc<Mutex<HashMap<String, Value>>>,
    }

    impl AppMaker {
        async fn serve(&self) -> Slack {
            let me = self.clone();
            let app = axum::Router::new().fallback(
                move |uri: Uri, headers: HeaderMap, body: String| async move {
                    me.answer(&uri, &headers, &body)
                },
            );
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let origin = format!("http://{}", listener.local_addr().unwrap());
            tokio::spawn(async move { axum::serve(listener, app).await });
            Slack {
                files: origin.clone(),
                origin,
            }
        }

        fn answer(&self, uri: &Uri, headers: &HeaderMap, body: &str) -> Response {
            let method = uri.path().trim_start_matches("/api/").to_owned();
            let form = reqwest::Url::parse(&format!("http://x/?{body}")).unwrap();
            let fields = form.query_pairs().into_owned().collect();
            let token = headers.get(header::AUTHORIZATION);
            let token = token.map_or("", |token| token.to_str().unwrap()).to_owned();
            let scopes: Vec<_> = SCOPES.iter().chain(&TOOL_SCOPES).copied().collect();
            let scopes = scopes.join(",");
            let usual = match method.as_str() {
                "apps.manifest.create" => json!({
                    "ok": true,
                    "app_id": "A1",
                    "credentials": {
                        "client_id": "11.22",
                        "client_secret": "client-shh",
                        "signing_secret": "signing-shh",
                    },
                }),
                "oauth.v2.access" => json!({
                    "ok": true,
                    "app_id": "A1",
                    "token_type": "bot",
                    "access_token": "xoxb-good",
                    "scope": scopes,
                    "bot_user_id": "UBOT",
                    "team": { "id": "T1" },
                    "authed_user": { "id": "UANN" },
                }),
                "auth.test" => {
                    json!({ "ok": true, "team_id": "T1", "user_id": "UBOT", "user": "bot" })
                }
                "users.info" => json!({
                    "ok": true,
                    "user": {
                        "id": "UANN",
                        "team_id": "T1",
                        "name": "ann",
                        "real_name": "Ann",
                        "is_bot": false,
                        "deleted": false,
                    },
                }),
                _ => json!({ "ok": true, "channel": "D1", "ts": "1.1" }),
            };
            let answer = self.instead.lock().unwrap().get(&method).cloned();
            self.asked.lock().unwrap().push((method, fields, token));
            if let Some(Value::String(content)) = answer {
                return content.into_response();
            }
            let answer = Json(answer.unwrap_or(usual));
            ([("x-oauth-scopes", scopes)], answer).into_response()
        }

        pub(crate) fn says(&self, method: &str, answer: Value) {
            let mut instead = self.instead.lock().unwrap();
            instead.insert(method.to_owned(), answer);
        }

        /// What it was told to say.
        pub(crate) fn last_said(&self, method: &str) -> Value {
            self.instead.lock().unwrap()[method].clone()
        }

        pub(crate) fn is_itself_again(&self) {
            self.instead.lock().unwrap().clear();
        }

        pub(crate) fn times(&self, method: &str) -> usize {
            let asked = self.asked.lock().unwrap();
            asked.iter().filter(|(name, _, _)| name == method).count()
        }

        pub(crate) fn last(&self, method: &str) -> Asked {
            let asked = self.asked.lock().unwrap();
            let mut found = asked.iter().rev();
            found.find(|(name, _, _)| name == method).unwrap().clone()
        }
    }

    fn try_with(request: Uuid) -> MakeApp {
        MakeApp {
            request,
            token: "xoxe-1".to_owned(),
            is_not_there: false,
        }
    }

    /// A world that Slack can reach, with a new connection for it.
    async fn planned() -> (World, Uuid, AppMaker, Slack) {
        let mut w = World::new().await;
        w.state.config.public_mcp_origin = Some(ORIGIN.to_owned());
        w.run(
            "UPDATE company_memberships SET membership_role = 'admin'",
            &[],
        )
        .await;
        let store = &w.state.store;
        let made =
            store.create_chat_endpoint(w.company, "slack", w.writer, None, None, None, None, None);
        let endpoint = made.await.unwrap().id;
        let names = names_after("Summarizer");
        let plan = store.plan_slack_app((w.company, endpoint), "automatic", &names);
        plan.await.unwrap();
        let maker = AppMaker::default();
        let slack = maker.serve().await;
        (w, endpoint, maker, slack)
    }

    /// One where Ann had the app made and installed.
    pub(crate) async fn installed() -> (World, Uuid, AppMaker, Slack) {
        let (w, id, maker, slack) = planned().await;
        assert_eq!(
            w.makes_app(id, &try_with(Uuid::now_v7()), &slack).await,
            200
        );
        let to = w.goes_to_slack(id).await.unwrap();
        let query = [("state", to["state"].as_str()), ("code", "c1")];
        w.comes_back(&w.ann, &query, &slack).await.unwrap();
        (w, id, maker, slack)
    }

    impl World {
        async fn makes_app(&self, id: Uuid, asked: &MakeApp, slack: &Slack) -> u16 {
            let endpoint = self.state.store.get_chat_endpoint(id).await.unwrap();
            status_of(make(&self.state, &self.ann, &endpoint, asked, slack).await)
        }

        async fn app_setup(&self, id: Uuid) -> Value {
            let endpoint = self.state.store.get_chat_endpoint(id).await.unwrap();
            shown(&self.state, &endpoint).await.unwrap()["setup"].take()
        }

        /// Goes to Slack. What the address there says.
        async fn goes_to_slack(&self, id: Uuid) -> Result<HashMap<String, String>, ApiError> {
            let endpoint = self.state.store.get_chat_endpoint(id).await?;
            let told = begin_install(&self.state, &self.ann, &endpoint, "").await?;
            let url = reqwest::Url::parse(told["authorizationUrl"].as_str().unwrap()).unwrap();
            assert!(url.as_str().starts_with(AUTHORIZE));
            Ok(url.query_pairs().into_owned().collect())
        }

        async fn comes_back(
            &self,
            by: &Actor,
            query: &[(&str, &str)],
            slack: &Slack,
        ) -> Result<Response, ApiError> {
            let query = query.iter();
            let query = query
                .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
                .collect();
            finish(&self.state, by, (&HeaderMap::new(), ""), &query, slack).await
        }
    }

    #[tokio::test]
    async fn an_app_is_made_installed_and_greets() {
        let (w, id, maker, slack) = planned().await;
        assert_eq!(
            w.makes_app(id, &try_with(Uuid::now_v7()), &slack).await,
            200
        );
        // Slack asks for our answer only once we have the secret for it.
        let (_, first, token) = maker.last("apps.manifest.create");
        assert_eq!(token, "Bearer xoxe-1");
        let first: Value = serde_json::from_str(&first["manifest"]).unwrap();
        assert_eq!(first["settings"]["event_subscriptions"], Value::Null);
        let (_, whole, _) = maker.last("apps.manifest.update");
        assert_eq!(whole["app_id"], "A1");
        let whole: Value = serde_json::from_str(&whole["manifest"]).unwrap();
        let endpoint = w.state.store.get_chat_endpoint(id).await.unwrap();
        assert_eq!(
            whole["settings"]["event_subscriptions"]["request_url"],
            webhook_of(ORIGIN, &endpoint)
        );
        let secret = ingress_plaintext(&w.state, &endpoint, endpoint.signing_secret_id).await;
        assert_eq!(secret.as_deref(), Some("signing-shh"));
        let setup = w.app_setup(id).await;
        assert_eq!(setup["slackRegistration"]["status"], "install");
        assert_eq!(setup["slackRegistration"]["errorCode"], Value::Null);

        let to = w.goes_to_slack(id).await.unwrap();
        assert_eq!(to["redirect_uri"], callback_of(ORIGIN));
        let query = [("state", to["state"].as_str()), ("code", "c1")];
        let back = w.comes_back(&w.ann, &query, &slack).await.unwrap();
        assert_eq!(back.status(), StatusCode::SEE_OTHER);
        assert_eq!(
            back.headers()[header::LOCATION],
            format!("/SUM/apps/chat/connect?provider=slack&resume={id}")
        );
        let (_, trade, _) = maker.last("oauth.v2.access");
        assert_eq!(trade["client_secret"], "client-shh");

        let endpoint = w.state.store.get_chat_endpoint(id).await.unwrap();
        assert_eq!(endpoint.bot_external_id.as_deref(), Some("UBOT"));
        let setup = w.app_setup(id).await;
        assert_eq!(setup["slackRegistration"]["status"], "configured");
        let account = &setup["slackAccount"];
        assert_eq!(account["status"], "linked");
        assert_eq!(account["paperclipUserId"], board_user_id(&w.ann));
        let app = w.state.store.slack_app(id).await.unwrap().unwrap();
        assert_eq!(app.bot_token, None);
        assert!(!app.client_secret.unwrap().contains("client-shh"));
        assert!(!setup.to_string().contains("shh"), "{setup}");

        // One hello, and one more when Slack reaches us.
        for _ in 0..2 {
            greet(&w.state, &slack, &CancellationToken::new())
                .await
                .unwrap();
        }
        assert_eq!(maker.times("chat.postMessage"), 1);
        let (_, hello, token) = maker.last("chat.postMessage");
        assert_eq!(token, "Bearer xoxb-good");
        assert_eq!(hello["channel"], "UANN");
        assert!(hello["text"].contains("Summarizer"));
        w.run(
            "UPDATE chat_endpoints SET webhook_verified_at = '2026-12-26T10:00:00.000Z'",
            &[],
        )
        .await;
        for _ in 0..2 {
            greet(&w.state, &slack, &CancellationToken::new())
                .await
                .unwrap();
        }
        assert_eq!(maker.times("chat.postMessage"), 2);

        // The way back is good for one use.
        let again = w.comes_back(&w.ann, &query, &slack).await;
        assert_eq!(status_of(again), 403);
        assert_eq!(maker.times("oauth.v2.access"), 1);
    }

    #[tokio::test]
    async fn an_app_that_may_be_there_is_not_made_again() {
        let (w, id, maker, slack) = planned().await;
        let made = "apps.manifest.create";
        maker.says(made, json!({ "ok": false, "error": "internal_error" }));
        let request = Uuid::now_v7();
        assert_eq!(w.makes_app(id, &try_with(request), &slack).await, 200);
        let setup = w.app_setup(id).await;
        assert_eq!(setup["slackRegistration"]["status"], "uncertain");
        maker.is_itself_again();
        for request in [request, Uuid::now_v7()] {
            assert_eq!(w.makes_app(id, &try_with(request), &slack).await, 200);
        }
        assert_eq!(maker.times(made), 1);
        assert_eq!(w.goes_to_slack(id).await.unwrap_err().status(), 409);
        // Somebody looked.
        let looked = MakeApp {
            is_not_there: true,
            ..try_with(Uuid::now_v7())
        };
        assert_eq!(w.makes_app(id, &looked, &slack).await, 200);
        assert_eq!(maker.times(made), 2);
        assert_eq!(
            w.app_setup(id).await["slackRegistration"]["status"],
            "install"
        );
    }

    #[tokio::test]
    async fn a_clear_no_can_be_tried_again() {
        let (w, id, maker, slack) = planned().await;
        maker.says(
            "apps.manifest.validate",
            json!({ "ok": false, "error": "token_expired" }),
        );
        assert_eq!(
            w.makes_app(id, &try_with(Uuid::now_v7()), &slack).await,
            422
        );
        assert_eq!(
            w.app_setup(id).await["slackRegistration"],
            Value::Null,
            "nothing was begun"
        );
        maker.is_itself_again();
        maker.says(
            "apps.manifest.create",
            json!({ "ok": false, "error": "invalid_manifest" }),
        );
        assert_eq!(
            w.makes_app(id, &try_with(Uuid::now_v7()), &slack).await,
            200
        );
        let setup = w.app_setup(id).await;
        assert_eq!(setup["slackRegistration"]["status"], "failed");
        assert_eq!(
            setup["slackRegistration"]["errorCode"],
            "slack_manifest_invalid"
        );
        maker.is_itself_again();

        // The app is there now, and only does not know its events.
        let update = "apps.manifest.update";
        maker.says(update, json!({ "ok": false, "error": "internal_error" }));
        assert_eq!(
            w.makes_app(id, &try_with(Uuid::now_v7()), &slack).await,
            200
        );
        let setup = w.app_setup(id).await;
        assert_eq!(setup["slackRegistration"]["errorCode"], EVENTS_MISSING);
        assert_eq!(w.goes_to_slack(id).await.unwrap_err().status(), 409);
        maker.is_itself_again();
        assert_eq!(
            w.makes_app(id, &try_with(Uuid::now_v7()), &slack).await,
            200
        );
        assert_eq!(
            (maker.times("apps.manifest.create"), maker.times(update)),
            (2, 2)
        );
        w.goes_to_slack(id).await.unwrap();
    }

    #[tokio::test]
    async fn only_who_went_to_slack_comes_back() {
        let (w, id, maker, slack) = planned().await;
        w.makes_app(id, &try_with(Uuid::now_v7()), &slack).await;
        let to = w.goes_to_slack(id).await.unwrap();
        let query = [("state", to["state"].as_str()), ("code", "c1")];
        let told = w.comes_back(&w.ben, &query, &slack).await;
        assert_eq!(status_of(told), 403);
        let told = w.comes_back(&w.ann, &[("code", "c1")], &slack).await;
        assert_eq!(status_of(told), 400);

        // From another page the browser first asks once more.
        let mut headers = HeaderMap::new();
        for (name, value) in [
            ("accept", "text/html"),
            ("sec-fetch-site", "cross-site"),
            ("sec-fetch-mode", "navigate"),
        ] {
            headers.insert(name, HeaderValue::from_static(value));
        }
        let asked: HashMap<_, _> = query
            .iter()
            .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
            .collect();
        let page = finish(&w.state, &w.ann, (&headers, ""), &asked, &slack).await;
        assert_eq!(page.unwrap().status(), StatusCode::OK);

        // Not when it took too long, and that is told.
        w.run(
            "UPDATE chat_slack_apps SET install_until = '2020-01-01T00:00:00.000Z'",
            &[],
        )
        .await;
        w.comes_back(&w.ann, &query, &slack).await.unwrap();
        assert_eq!(maker.times("oauth.v2.access"), 0);
        let setup = w.app_setup(id).await;
        assert_eq!(
            setup["slackRegistration"]["errorCode"],
            "slack_install_expired"
        );

        // Nor when they said no there, or manage no connections any more.
        let to = w.goes_to_slack(id).await.unwrap();
        let query = [("state", to["state"].as_str()), ("error", "access_denied")];
        w.comes_back(&w.ann, &query, &slack).await.unwrap();
        let setup = w.app_setup(id).await;
        assert_eq!(
            setup["slackRegistration"]["errorCode"],
            "slack_install_declined"
        );
        let to = w.goes_to_slack(id).await.unwrap();
        w.run(
            "UPDATE company_memberships SET membership_role = 'operator'",
            &[],
        )
        .await;
        let query = [("state", to["state"].as_str()), ("code", "c1")];
        let told = w.comes_back(&w.ann, &query, &slack).await;
        assert_eq!(status_of(told), 403);
        assert_eq!(maker.times("oauth.v2.access"), 0);
    }

    #[tokio::test]
    async fn what_is_not_of_this_app_is_not_kept() {
        let (w, id, maker, slack) = planned().await;
        w.makes_app(id, &try_with(Uuid::now_v7()), &slack).await;
        let good = json!({
            "ok": true,
            "app_id": "A1",
            "token_type": "bot",
            "access_token": "xoxb-good",
            "scope": "chat:write",
            "bot_user_id": "UBOT",
            "team": { "id": "T1" },
            "authed_user": { "id": "UANN" },
        });
        let mut other = good.clone();
        other["app_id"] = json!("A2");
        let mut personal = good.clone();
        personal["access_token"] = json!("xoxp-1");
        for (answer, code) in [
            (other, "slack_install_identity_mismatch"),
            (personal, "slack_install_identity_mismatch"),
            (good, "slack_install_scopes_missing"),
        ] {
            maker.says("oauth.v2.access", answer);
            let to = w.goes_to_slack(id).await.unwrap();
            let query = [("state", to["state"].as_str()), ("code", "c1")];
            w.comes_back(&w.ann, &query, &slack).await.unwrap();
            let setup = w.app_setup(id).await;
            assert_eq!(setup["slackRegistration"]["errorCode"], code);
            let app = w.state.store.slack_app(id).await.unwrap().unwrap();
            assert_eq!((app.workspace, app.bot_token), (None, None));
        }
        // Without a way in from outside there is no app.
        let mut w = w;
        w.state.config.public_mcp_origin = Some("http://clip.example".to_owned());
        assert_eq!(w.goes_to_slack(id).await.unwrap_err().status(), 400);
    }

    #[tokio::test]
    async fn what_is_installed_can_be_connected_later() {
        let (w, id, maker, slack) = planned().await;
        w.makes_app(id, &try_with(Uuid::now_v7()), &slack).await;
        maker.says("users.info", json!({ "ok": false, "error": "fatal_error" }));
        let to = w.goes_to_slack(id).await.unwrap();
        let query = [("state", to["state"].as_str()), ("code", "c1")];
        w.comes_back(&w.ann, &query, &slack).await.unwrap();
        let setup = w.app_setup(id).await;
        assert_eq!(setup["slackRegistration"]["status"], "credentials_saved");
        assert_eq!(
            setup["slackRegistration"]["errorCode"],
            "slack_configuration_incomplete"
        );
        maker.is_itself_again();
        resume(&w.state, &w.ann, id, &slack).await.unwrap();
        let setup = w.app_setup(id).await;
        assert_eq!(setup["slackRegistration"]["status"], "configured");
        assert_eq!(setup["slackAccount"]["status"], "linked");
        assert_eq!(maker.times("oauth.v2.access"), 1);
    }

    #[tokio::test]
    async fn a_key_installs_nothing() {
        let (w, id, _, slack) = planned().await;
        w.makes_app(id, &try_with(Uuid::now_v7()), &slack).await;
        for source in [BoardSource::BoardKey, BoardSource::Session] {
            let mut by = w.ann.clone();
            if let Actor::Board { source: of, .. } = &mut by {
                *of = source;
            }
            // The second one has no session that is still good.
            let asked = (State(w.state.clone()), by, Path(id.to_string()));
            let (state, by, path) = asked;
            let told =
                install_app(state, by.clone(), path, HeaderMap::new(), Json(json!({}))).await;
            assert_eq!(status_of(told), 403);
            let to = w.goes_to_slack(id).await.unwrap();
            let query = [("state", &to["state"]), ("code", &"c1".to_owned())];
            let query = query.map(|(name, value)| (name.to_owned(), value.clone()));
            let state = State(w.state.clone());
            let told = come_back(state, by, HeaderMap::new(), Query(HashMap::from(query))).await;
            assert_eq!(told.status(), StatusCode::FORBIDDEN);
        }
    }

    #[tokio::test]
    async fn another_app_by_hand_does_not_inherit_from_the_first() {
        let (w, id, maker, slack) = planned().await;
        w.makes_app(id, &try_with(Uuid::now_v7()), &slack).await;
        let verified = "UPDATE chat_endpoints SET webhook_verified_at = '2026-12-26T10:00:00.000Z'";
        w.run(verified, &[]).await;
        let store = &w.state.store;
        let to = w.goes_to_slack(id).await.unwrap();
        store
            .replan_slack_app(id, Some("manual"), None)
            .await
            .unwrap();
        let endpoint = store.get_chat_endpoint(id).await.unwrap();
        assert_eq!(endpoint.signing_secret_id, None);
        assert_eq!(endpoint.webhook_verified_at, None);
        let query = [("state", to["state"].as_str()), ("code", "c1")];
        let told = w.comes_back(&w.ann, &query, &slack).await;
        assert_eq!(status_of(told), 403);
        assert_eq!(maker.times("oauth.v2.access"), 0);

        // The same when they only bring the secrets of another one.
        let (w, id, _, slack) = planned().await;
        w.makes_app(id, &try_with(Uuid::now_v7()), &slack).await;
        w.run(verified, &[]).await;
        let store = &w.state.store;
        let endpoint = store.get_chat_endpoint(id).await.unwrap();
        let sent = json!({ "botToken": "xoxb-good", "signingSecret": "other" });
        let made = connect_slack(&w.state, &w.ann, &endpoint, &sent, &slack).await;
        assert_eq!(made.unwrap().webhook_verified_at, None);
        assert_eq!(
            w.app_setup(id).await["slackRegistration"]["status"],
            "removed"
        );
    }

    #[tokio::test]
    async fn an_app_that_comes_too_late_changes_nothing() {
        let (w, id, _, slack) = planned().await;
        let store = &w.state.store;
        let (request, manifest) = (Uuid::now_v7(), json!({}));
        let begun = store.begin_slack_app(id, (request, false), (&manifest, ORIGIN), "ann");
        assert!(begun.await.unwrap());
        let app = store.slack_app(id).await.unwrap().unwrap();
        let endpoint = store.get_chat_endpoint(id).await.unwrap();
        let sent = json!({ "botToken": "xoxb-good", "signingSecret": "other" });
        connect_slack(&w.state, &w.ann, &endpoint, &sent, &slack)
            .await
            .unwrap();
        let made = json!({
            "app_id": "A1",
            "credentials": {
                "client_id": "1.2", "client_secret": "c", "signing_secret": "late",
            },
        });
        let kept = keep(&w.state, &w.ann, &endpoint, &app, &made).await;
        assert_eq!(kept, Err(UNCLEAR));
        let endpoint = store.get_chat_endpoint(id).await.unwrap();
        let secret = ingress_plaintext(&w.state, &endpoint, endpoint.signing_secret_id).await;
        assert_eq!(secret.as_deref(), Some("other"));
        assert_eq!(
            w.makes_app(id, &try_with(Uuid::now_v7()), &slack).await,
            409
        );
    }

    #[tokio::test]
    async fn a_greeting_that_slack_refuses_is_over() {
        let (w, id, maker, slack) = installed().await;
        maker.says(
            "chat.postMessage",
            json!({ "ok": false, "error": "channel_not_found" }),
        );
        for _ in 0..2 {
            greet(&w.state, &slack, &CancellationToken::new())
                .await
                .unwrap();
        }
        assert_eq!(maker.times("chat.postMessage"), 1);
        let setup = w.app_setup(id).await;
        assert_eq!(setup["slackAccount"]["welcomeStatus"], "failed");
    }

    #[tokio::test]
    async fn a_removed_connection_keeps_no_secrets_of_its_app() {
        let (w, id, _, slack) = planned().await;
        w.makes_app(id, &try_with(Uuid::now_v7()), &slack).await;
        let path = Path(id.to_string());
        let body = Json(json!({ "action": "remove" }));
        let state = State(w.state.clone());
        let removed = setup_chat_endpoint(state, w.ann.clone(), path, body).await;
        assert_eq!(removed.unwrap().0["status"], "archived");
        let app = w.state.store.slack_app(id).await.unwrap().unwrap();
        assert_eq!(app.client_secret, None);
        assert_eq!(app.status.as_deref(), Some("removed"));
    }

    #[test]
    fn names_are_ones_that_slack_takes() {
        let names = names_after("  Ann's Helper_1.0 ");
        assert_eq!(names.bot, "ann-s-helper_1.0");
        assert_eq!(names.app, "ann-s-helper_1.0-paperclip");
        assert_eq!(names.command, "/ann-s-helper-1-0");
        assert_eq!(names_after("日本").bot, "paperclip-agent");

        let wishes = |provider: &str, sent: Value| {
            let sent = sent.as_object().unwrap().clone();
            status_of(read_wishes(provider, &sent))
        };
        let good = json!({ "appName": "Ann", "botName": "ann", "command": "/ann" });
        assert_eq!(wishes("slack", json!({ "slackApp": good })), 200);
        assert_eq!(wishes("github", json!({ "slackApp": good })), 422);
        for (field, value) in [
            ("appName", ""),
            ("botName", "Ann"),
            ("command", "ann"),
            ("command", "/"),
            ("command", "/a b"),
        ] {
            let mut bad = good.clone();
            bad[field] = json!(value);
            assert_eq!(wishes("slack", json!({ "slackApp": bad })), 422, "{value}");
        }
        for (method, status) in [("automatic", 200), ("managed", 403), ("magic", 422)] {
            let sent = json!({ "slackSetupMethod": method });
            assert_eq!(wishes("slack", sent), status);
        }
    }
}
