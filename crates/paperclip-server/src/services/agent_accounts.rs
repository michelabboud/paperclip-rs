//! The account of an AI provider that an agent works with (P74; TS
//! `select` of `services/ai-connections.ts`, `services/ai-connection-runtime.ts`
//! and `services/ai-provider-routing.ts`).
//!
//! An agent only names an account. Whether the run may use it is looked up when
//! it starts, as whom it works for, who shares what with whom and who is still
//! in the company can have changed by then.

use std::collections::BTreeMap;
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use axum::http::StatusCode;
use paperclip_db::ai_connections::AiCredentialMaterial;
use paperclip_db::{AiConnectionRow, Store};
use paperclip_domain::now;
use serde_json::{Value, json};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;
use uuid::Uuid;

use super::agent_files::blocking;
use super::plan_renewal::{Lent, turn_of};
use super::secrets::{SecretProvider, SecretResult};
use super::subscriptions::plan_connection;
use crate::AppState;
use crate::auth::{Actor, sha256_hex};
use crate::error::ApiError;
use crate::routes_ai_connections::{
    LOCAL_BOARD, Opener, SCOPED_KEY_MSG, account_secret, active_role, ai_guard, ai_metadata,
    can_use, canonical_uuid, credential_refusal, grant_audiences, is_connected, open_for,
    stampable,
};
use crate::routes_issues::board_user_id;

type Env = BTreeMap<String, String>;

/// Where the settings of an agent name its account.
pub(crate) const SETTING: &str = "aiConnection";
const API_KEY: &str = "api_key";
const SUBSCRIPTION: &str = "subscription";
const METHODS: [&str; 2] = [SUBSCRIPTION, API_KEY];
const PROVIDERS: [&str; 6] = [
    "anthropic",
    "openai",
    "openrouter",
    "xai",
    "github",
    "google",
];
const INCOMPATIBLE: &str = "ai_connection_incompatible";
const UNAVAILABLE: &str = "ai_connection_unavailable";
/// A file with settings that is larger is no such file.
const LONGEST_SETTINGS: u64 = 4 * 1024 * 1024;
const LONGEST_SIGN_IN: u64 = 64 * 1024;
/// How far the clock of a provider may be ahead.
const SKEW: time::Duration = time::Duration::minutes(5);
/// A sign-in that says it holds for longer has it wrong.
const LONGEST_VALID: time::Duration = time::Duration::days(400);
const SHORTEST_TOKEN: usize = 32;
/// How often a renewed sign-in is saved again when somebody else saved one.
const TRIES: usize = 3;

/// With what a program signs in, or finds a sign-in. Those of the agent are
/// left out when it works with an account.
const SIGN_INS: [&str; 39] = [
    "ANTHROPIC_API_KEY",
    "ANTHROPIC_AUTH_TOKEN",
    "ANTHROPIC_BEDROCK_BASE_URL",
    "ANTHROPIC_DEFAULT_HAIKU_MODEL",
    "ANTHROPIC_DEFAULT_OPUS_MODEL",
    "ANTHROPIC_DEFAULT_SONNET_MODEL",
    "ANTHROPIC_FEDERATION_RULE_ID",
    "ANTHROPIC_MODEL",
    "ANTHROPIC_PROFILE",
    "CLAUDE_CODE_OAUTH_TOKEN",
    "CLAUDE_CODE_SUBAGENT_MODEL",
    "CLAUDE_CONFIG_DIR",
    "CODEX_API_KEY",
    "CODEX_HOME",
    "COPILOT_GITHUB_TOKEN",
    "GEMINI_API_KEY",
    "GEMINI_HOME",
    "GOOGLE_API_KEY",
    "GOOGLE_GENAI_USE_VERTEXAI",
    "GOOGLE_GENERATIVE_AI_API_KEY",
    "GROK_API_KEY",
    "GROK_HOME",
    "GROQ_API_KEY",
    "HERMES_HOME",
    "OPENAI_API_KEY",
    "OPENCODE_API_KEY",
    "OPENCODE_AUTH_JSON",
    "OPENCODE_CONFIG",
    "OPENCODE_CONFIG_CONTENT",
    "OPENCODE_CONFIG_DIR",
    "OPENROUTER_API_KEY",
    "PAPERCLIP_AI_PROVIDER_KEY",
    "PAPERCLIP_AI_PROVIDER_URL",
    "PAPERCLIP_CODEX_PROVIDERS",
    "PAPERCLIP_OPENROUTER_PROXY_TOKEN",
    "PAPERCLIP_OPENROUTER_PROXY_URL",
    "PAPERCLIP_PI_PROVIDERS",
    "PI_CODING_AGENT_DIR",
    "XAI_API_KEY",
];

/// Those of clouds, which tools of an agent need too. They only go when the
/// account is one of that cloud.
const OF_AWS: [&str; 14] = [
    "AWS_ACCESS_KEY_ID",
    "AWS_BEARER_TOKEN_BEDROCK",
    "AWS_CONFIG_FILE",
    "AWS_CONTAINER_CREDENTIALS_FULL_URI",
    "AWS_CONTAINER_CREDENTIALS_RELATIVE_URI",
    "AWS_DEFAULT_PROFILE",
    "AWS_ENDPOINT_URL",
    "AWS_ENDPOINT_URL_BEDROCK_RUNTIME",
    "AWS_PROFILE",
    "AWS_ROLE_ARN",
    "AWS_SECRET_ACCESS_KEY",
    "AWS_SESSION_TOKEN",
    "AWS_SHARED_CREDENTIALS_FILE",
    "AWS_WEB_IDENTITY_TOKEN_FILE",
];
const OF_GOOGLE: [&str; 2] = [
    "GOOGLE_APPLICATION_CREDENTIALS",
    "GOOGLE_CLOUD_ACCESS_TOKEN",
];

/// What sends a program to somebody else. A key must not go there, so that a
/// run with an account does not start with any of them.
const ELSEWHERE: [&str; 19] = [
    "ANTHROPIC_BASE_URL",
    "CLAUDE_CODE_USE_ANTHROPIC_AWS",
    "CLAUDE_CODE_USE_ANTHROPIC_GOOGLE_CLOUD",
    "CLAUDE_CODE_USE_BEDROCK",
    "CLAUDE_CODE_USE_FOUNDRY",
    "CLAUDE_CODE_USE_GATEWAY",
    "CLAUDE_CODE_USE_MANTLE",
    "CLAUDE_CODE_USE_VERTEX",
    "CODEX_REFRESH_TOKEN_URL_OVERRIDE",
    "GOOGLE_GEMINI_BASE_URL",
    "GOOGLE_VERTEX_BASE_URL",
    "GROK_BASE_URL",
    "GROK_CLI_CHAT_PROXY_BASE_URL",
    "OPENAI_API_BASE",
    "OPENAI_API_BASE_URL",
    "OPENAI_BASE_URL",
    "OPENROUTER_BASE_URL",
    "PAPERCLIP_OPENCODE_PROVIDERS",
    "XAI_BASE_URL",
];

/// What has a program trust or ask somebody in between. Those of the server are
/// fine, but not those that a project brings along.
const IN_BETWEEN: [&str; 9] = [
    "ALL_PROXY",
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "NODE_EXTRA_CA_CERTS",
    "NODE_OPTIONS",
    "NODE_TLS_REJECT_UNAUTHORIZED",
    "REQUESTS_CA_BUNDLE",
    "SSL_CERT_DIR",
    "SSL_CERT_FILE",
];

/// What an account sets beside its key: which model, and where.
const PLAIN: [&str; 7] = [
    "ANTHROPIC_DEFAULT_HAIKU_MODEL",
    "ANTHROPIC_DEFAULT_OPUS_MODEL",
    "ANTHROPIC_DEFAULT_SONNET_MODEL",
    "ANTHROPIC_MODEL",
    "AWS_DEFAULT_REGION",
    "AWS_REGION",
    "CLAUDE_CODE_SUBAGENT_MODEL",
];

/// Who asks, for OpenRouter (TS `openrouter-attribution.ts`).
const OPENROUTER_HEADERS: [(&str, &str); 4] = [
    ("HTTP-Referer", "https://paperclip.ing"),
    ("X-Title", "Paperclip"),
    ("X-OpenRouter-Title", "Paperclip"),
    ("X-OpenRouter-Categories", "cloud-agent,programming-app"),
];

fn wrong(code: &'static str, message: impl Into<String>) -> ApiError {
    ApiError::detailed(
        StatusCode::UNPROCESSABLE_ENTITY,
        message.into(),
        code,
        json!({}),
    )
}

fn not_theirs(message: &str) -> ApiError {
    ApiError::detailed(
        StatusCode::FORBIDDEN,
        message,
        "ai_connection_denied",
        json!({}),
    )
}

/// The account that an agent names (TS `aiConnectionBindingSchema`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Named {
    /// The one that whoever the run works for chose for this provider.
    OfPerson { provider: String },
    One {
        provider: String,
        method: String,
        is_shared: bool,
        connection: Uuid,
        grant: Uuid,
    },
}

impl Named {
    pub(crate) fn read(said: &Value) -> Result<Option<Self>, ApiError> {
        if said.is_null() {
            return Ok(None);
        }
        let invalid = || ApiError::validation("runtimeConfig.aiConnection is not an AI connection");
        let fields = said.as_object().ok_or_else(invalid)?;
        let mode = said["mode"].as_str().ok_or_else(invalid)?;
        if mode == "router" {
            return Err(ApiError::validation(
                "Agents do not work with pools of AI connections here yet",
            ));
        }
        let known: &[&str] = match mode {
            "responsible_user" => &["mode", "provider", "method"],
            "shared" | "delegated" => &["mode", "provider", "method", "connectionId", "grantId"],
            _ => return Err(invalid()),
        };
        let one_of = |key: &str, all: &[&str]| {
            let word = said[key].as_str().filter(|word| all.contains(word));
            word.map(str::to_owned).ok_or_else(invalid)
        };
        let provider = one_of("provider", &PROVIDERS)?;
        let method = one_of("method", &METHODS)?;
        if fields.keys().any(|key| !known.contains(&key.as_str())) {
            return Err(invalid());
        }
        if mode == "responsible_user" {
            return Ok(Some(Self::OfPerson { provider }));
        }
        let id = |key: &str| {
            let id = said[key].as_str().and_then(canonical_uuid);
            id.ok_or_else(invalid)
        };
        Ok(Some(Self::One {
            provider,
            method,
            is_shared: mode == "shared",
            connection: id("connectionId")?,
            grant: id("grantId")?,
        }))
    }

    /// Whether this program can work with such an account at all. Of one that
    /// is named, only the account itself says more.
    fn can_fit(&self, adapter: &str, model: Option<&str>) -> bool {
        match self {
            Self::OfPerson { provider } => METHODS
                .iter()
                .any(|method| fits((provider, method), None, adapter, model)),
            Self::One { .. } => PROGRAMS.contains(&adapter),
        }
    }

    pub(crate) fn provider(&self) -> &str {
        match self {
            Self::OfPerson { provider } | Self::One { provider, .. } => provider,
        }
    }

    fn mode(&self) -> &'static str {
        match self {
            Self::OfPerson { .. } => "responsible_user",
            Self::One {
                is_shared: true, ..
            } => "shared",
            Self::One { .. } => "delegated",
        }
    }
}

const PROGRAMS: [&str; 7] = [
    "claude_local",
    "codex_local",
    "gemini_local",
    "grok_local",
    "hermes_local",
    "opencode_local",
    "pi_local",
];

/// Whether a program can work with an account (TS `isAiConnectionCompatible`).
fn fits(
    (provider, method): (&str, &str),
    routing: Option<&Value>,
    adapter: &str,
    model: Option<&str>,
) -> bool {
    if let Some(routing) = routing {
        let can: &[&str] = match (routing["kind"].as_str(), routing["protocol"].as_str()) {
            (Some("bedrock"), _) => &["claude_local"],
            // It speaks as each of them asks it to.
            (Some("openrouter"), _) => &[
                "claude_local",
                "codex_local",
                "hermes_local",
                "opencode_local",
                "pi_local",
            ],
            (_, Some("messages")) => &["claude_local"],
            (_, Some("responses")) => &["codex_local"],
            (_, Some("chat")) => &["hermes_local", "opencode_local"],
            _ => &[],
        };
        return method == API_KEY && can.contains(&adapter);
    }
    let is_of_provider = || {
        let rest = model.and_then(|model| model.strip_prefix(provider));
        rest.is_some_and(|rest| rest.starts_with('/'))
    };
    let can: &[&str] = match (provider, method) {
        ("anthropic", SUBSCRIPTION) => &["claude_local"],
        ("anthropic", API_KEY) => &["claude_local", "opencode_local", "pi_local"],
        ("openai", SUBSCRIPTION) => &["codex_local"],
        ("openai", API_KEY) => &["codex_local", "opencode_local", "pi_local"],
        ("openrouter", API_KEY) => &["opencode_local", "pi_local"],
        ("xai", SUBSCRIPTION) => &["grok_local"],
        ("xai", API_KEY) => &["grok_local", "opencode_local"],
        ("google", API_KEY) => &["gemini_local", "opencode_local", "pi_local"],
        _ => &[],
    };
    let has_many = ["opencode_local", "pi_local"].contains(&adapter);
    can.contains(&adapter) && (!has_many || is_of_provider())
}

/// The kind of account that an agent without one would work with, once somebody
/// has it (TS `aiBindingForAuthRecovery`).
pub(crate) fn usual(adapter: &str, model: Option<&str>) -> Option<Value> {
    let mut all = PROVIDERS.iter().flat_map(|provider| {
        let of = METHODS.iter().map(move |method| (*provider, *method));
        of.filter(move |of| fits(*of, None, adapter, model))
    });
    let (provider, method) = all.next()?;
    Some(json!({ "provider": provider, "method": method, "mode": "responsible_user" }))
}

/// Whose accounts somebody may use: their own, or those of whom an agent works
/// for.
pub(crate) fn person_of(actor: &Actor) -> String {
    match actor {
        Actor::Agent {
            responsible_user_id,
            ..
        } => responsible_user_id.clone(),
        _ => board_user_id(actor),
    }
}

/// See that an agent can be saved with the account that its settings name.
/// `before` is what it named until now. Whether a run may work with it is
/// looked up again when it begins.
pub(crate) async fn check_named(
    state: &AppState,
    actor: &Actor,
    (company, agent): (Uuid, Uuid),
    adapter: &str,
    config: &Value,
    (before, said): (&Value, &Value),
) -> Result<(), ApiError> {
    let Some(named) = Named::read(said)? else {
        return Ok(());
    };
    let model = config["model"].as_str();
    if !named.can_fit(adapter, model) {
        return Err(does_not_fit());
    }
    // The person may choose their account later.
    if before == said || matches!(named, Named::OfPerson { .. }) {
        return Ok(());
    }
    let person = person_of(actor);
    let asking = Asking {
        company,
        agent: ForAgent::One(agent),
        person: Some(&person),
        is_local: state.config.is_local_trusted(),
        adapter,
        model,
    };
    choose(&state.store, &named, &asking).await?;
    Ok(())
}

/// The connection that an agent has to be let use when it is made with these
/// settings, if any (TS `validateManagedAgentBinding` for a new agent). None
/// also when whoever it works for has no account yet: it is asked for later.
pub(crate) async fn of_new_agent(
    state: &AppState,
    actor: &Actor,
    company: Uuid,
    (adapter, config): (&str, &Value),
    said: &Value,
) -> Result<Option<Uuid>, ApiError> {
    let Some(named) = Named::read(said)? else {
        return Ok(None);
    };
    whole_key(actor)?;
    let person = person_of(actor);
    let is_known = stampable(&person) || person == LOCAL_BOARD;
    let asking = Asking {
        company,
        agent: for_new(state, actor, company, &named).await?,
        person: is_known.then_some(person.as_str()),
        is_local: state.config.is_local_trusted(),
        adapter,
        model: config["model"].as_str(),
    };
    match choose(&state.store, &named, &asking).await {
        Ok(chosen) => {
            let id = Uuid::parse_str(chosen.ids().0);
            let id = id.map_err(|_| ApiError::internal("an AI connection has no id"))?;
            Ok(Some(id))
        }
        Err(err) => {
            let may_come = [
                "ai_connection_default_missing",
                "ai_connection_missing",
                "ai_connection_responsible_user_missing",
                UNAVAILABLE,
            ];
            let is_missing = err.code().is_some_and(|code| may_come.contains(&code));
            if is_missing && matches!(named, Named::OfPerson { .. }) {
                return Ok(None);
            }
            Err(err)
        }
    }
}

/// Refuse a key that is only for some things. It does not get at accounts
/// otherwise either.
pub(crate) fn whole_key(actor: &Actor) -> Result<(), ApiError> {
    match actor {
        Actor::Board {
            restricted_key: true,
            ..
        } => Err(ApiError::forbidden(SCOPED_KEY_MSG)),
        _ => Ok(()),
    }
}

/// Which accounts whoever makes an agent may give it.
pub(crate) async fn for_new(
    state: &AppState,
    actor: &Actor,
    company: Uuid,
    named: &Named,
) -> Result<ForAgent, ApiError> {
    let Named::One {
        is_shared: true,
        connection,
        ..
    } = named
    else {
        return Ok(ForAgent::New);
    };
    let person = person_of(actor);
    let may_share = may_share_with(state, actor, company, *connection, &person).await?;
    Ok(match may_share {
        true => ForAgent::Shared,
        false => ForAgent::New,
    })
}

/// Whether somebody may give an account of the company to an agent that they
/// make: whoever connected it, and whoever looks after connections. Agents only
/// give what all agents have.
async fn may_share_with(
    state: &AppState,
    actor: &Actor,
    company: Uuid,
    connection: Uuid,
    person: &str,
) -> Result<bool, ApiError> {
    if !matches!(actor, Actor::Board { .. }) {
        return Ok(false);
    }
    // It refuses who only looks on.
    if ai_guard(&state.store, actor, company, true).await?.manager {
        return Ok(true);
    }
    let rows = state.store.list_ai_connection_rows(company).await?;
    let id = connection.to_string();
    Ok(rows.iter().any(|row| {
        row.connection_id == id && row.connection_created_by_user_id.as_deref() == Some(person)
    }))
}

fn does_not_fit() -> ApiError {
    wrong(
        INCOMPATIBLE,
        "Select an AI connection compatible with this harness and model",
    )
}

/// Which agent an account is for.
#[derive(Debug, Clone, Copy)]
pub(crate) enum ForAgent {
    One(Uuid),
    /// One that is not there yet, or does not have the account yet. That has to
    /// be one of the person, or one that all agents have.
    New,
    /// The same, where whoever makes it may also give it one of the company.
    Shared,
}

/// For whom and with what an account is looked for.
pub(crate) struct Asking<'a> {
    pub company: Uuid,
    pub agent: ForAgent,
    /// Whom it works for.
    pub person: Option<&'a str>,
    /// The server has one user, who does not sign in.
    pub is_local: bool,
    pub adapter: &'a str,
    pub model: Option<&'a str>,
}

/// An account that may be used now.
#[derive(Debug)]
pub(crate) struct Chosen {
    row: AiConnectionRow,
    provider: String,
    method: String,
    routing: Option<Value>,
    mode: &'static str,
    person: String,
}

async fn is_member(store: &Store, asking: &Asking<'_>, person: &str) -> Result<bool, ApiError> {
    if person == LOCAL_BOARD && asking.is_local {
        return Ok(true);
    }
    Ok(active_role(store, asking.company, person).await?.is_some())
}

/// Find the account that is named, and make sure that it may be used for this
/// (TS `select`).
pub(crate) async fn choose(
    store: &Store,
    named: &Named,
    asking: &Asking<'_>,
) -> Result<Chosen, ApiError> {
    if !named.can_fit(asking.adapter, asking.model) {
        return Err(does_not_fit());
    }
    let Some(person) = asking.person else {
        return Err(wrong(
            "ai_connection_responsible_user_missing",
            "This run needs a responsible user to select an AI connection",
        ));
    };
    if !is_member(store, asking, person).await? {
        return Err(not_theirs(
            "The responsible user is not an active company member",
        ));
    }
    let (provider, grant) = match named {
        Named::OfPerson { provider } => {
            let all = store
                .list_ai_provider_defaults(asking.company, person)
                .await?;
            let own = all.into_iter().find(|(of, _)| of == provider);
            let own = own.ok_or_else(|| {
                wrong(
                    "ai_connection_default_missing",
                    "Connect an account and choose your personal default",
                )
            })?;
            (provider, own.1)
        }
        Named::One {
            provider, grant, ..
        } => (provider, grant.to_string()),
    };
    let rows = store.list_ai_connection_rows(asking.company).await?;
    let row = rows.into_iter().find(|row| {
        row.grant_id == grant
            && match named {
                Named::OfPerson { .. } => true,
                Named::One { connection, .. } => row.connection_id == connection.to_string(),
            }
    });
    let row = row.ok_or_else(|| {
        wrong(
            "ai_connection_missing",
            "The selected AI connection is unavailable",
        )
    })?;
    let is_as_named = |of: &str, by: &str| {
        of == provider
            && match named {
                Named::OfPerson { .. } => true,
                Named::One { method, .. } => method == by,
            }
    };
    let about = ai_metadata(&row.config_json).filter(|(of, by, routing)| {
        is_as_named(of, by) && fits((of, by), routing.as_ref(), asking.adapter, asking.model)
    });
    let (provider, method, routing) = about.ok_or_else(|| {
        wrong(
            INCOMPATIBLE,
            "The selected AI connection is incompatible with this harness and model",
        )
    })?;
    if !is_connected(&row, &provider, &method) {
        return Err(wrong(
            UNAVAILABLE,
            "Reconnect or validate the selected AI account",
        ));
    }
    let owner = row.subject_user_id.as_deref();
    let is_personal = row.grant_kind == "user";
    if is_personal {
        let is_there = match owner {
            Some(owner) => is_member(store, asking, owner).await?,
            None => false,
        };
        if !is_there {
            return Err(not_theirs(
                "The account owner is no longer an active company member",
            ));
        }
    }
    match named {
        Named::OfPerson { .. } if !is_personal || owner != Some(person) => {
            return Err(not_theirs(
                "The default must belong to the responsible user",
            ));
        }
        Named::One {
            is_shared: true, ..
        } if row.grant_kind != "organization" => {
            return Err(not_theirs("Select a company-shared account"));
        }
        Named::One {
            is_shared: false, ..
        } if !is_personal => {
            return Err(not_theirs("Select a personal account"));
        }
        _ => {}
    }
    let audiences = grant_audiences(store, asking.company).await?;
    let audience = audiences.get(&row.grant_id).map_or(&[][..], Vec::as_slice);
    if !can_use(&row.grant_kind, owner, person, audience) {
        return Err(not_theirs(
            "This credential is not shared with the responsible user",
        ));
    }
    let agent = match asking.agent {
        ForAgent::One(agent) => Some(agent.to_string()),
        ForAgent::New | ForAgent::Shared => None,
    };
    let can_be_given = match asking.agent {
        ForAgent::One(_) => false,
        ForAgent::New => owner == Some(person),
        ForAgent::Shared => true,
    };
    if !can_be_given
        && !store
            .is_connection_installed(asking.company, &row.connection_id, agent.as_deref())
            .await?
    {
        return Err(not_theirs(
            "This connection is not permitted for this agent",
        ));
    }
    Ok(Chosen {
        row,
        provider,
        method,
        routing,
        mode: named.mode(),
        person: person.to_owned(),
    })
}

impl Chosen {
    /// What a session has to have in common with the one before, and what the
    /// folder with the talks of an agent is named after. Only the same person
    /// goes on with what was said for them.
    pub(crate) fn key(&self) -> String {
        sha256_hex(&json!([self.row.grant_id, self.person]).to_string())[..32].to_owned()
    }

    /// Whether a variable is for signing in otherwise.
    fn replaces(&self, key: &str) -> bool {
        let is_aws = self
            .routing
            .as_ref()
            .is_some_and(|routing| routing["kind"] == "bedrock");
        SIGN_INS.contains(&key)
            || (is_aws && OF_AWS.contains(&key))
            || (self.provider == "google" && OF_GOOGLE.contains(&key))
    }

    /// Leave out how the settings sign in, before their secrets are looked up.
    pub(crate) fn without_others(&self, env: &mut Value) {
        if let Some(env) = env.as_object_mut() {
            env.retain(|key, _| !self.replaces(key));
        }
    }

    /// What is kept with the run about it (TS `AiConnectionAttribution`).
    pub(crate) fn about(&self, plan: Option<&str>) -> Value {
        let mut about = json!({
            "connectionId": self.row.connection_id,
            "grantId": self.row.grant_id,
            "provider": self.provider,
            "method": self.method,
            "mode": self.mode,
            "responsibleUserId": self.person,
            "accountName": self.row.name,
        });
        if let Some(plan) = plan {
            about["subscriptionId"] = json!(plan);
        }
        about
    }

    /// The connection and its grant.
    pub(crate) fn ids(&self) -> (&str, &str) {
        (&self.row.connection_id, &self.row.grant_id)
    }

    pub(crate) fn name(&self) -> &str {
        &self.row.name
    }

    /// Say how a run with it is paid, where its program does not.
    pub(crate) fn bill(&self, usage: &mut Value, plan: Option<&str>) {
        let Some(usage) = usage.as_object_mut() else {
            return;
        };
        // Only the server knows.
        usage.remove("subscriptionId");
        let is_plan = self.method == SUBSCRIPTION;
        let how = if is_plan { SUBSCRIPTION } else { "api" };
        let kind = self.routing.as_ref().map(|routing| &routing["kind"]);
        let who = match kind.and_then(Value::as_str) {
            None if is_plan && self.provider == "openai" => "chatgpt",
            None if is_plan && self.provider == "xai" => "grok",
            None => self.provider.as_str(),
            Some("openrouter") => "openrouter",
            Some("bedrock") => "aws_bedrock",
            Some(_) => "unknown",
        };
        for (key, word) in [("billingType", how), ("biller", who)] {
            if usage.get(key).is_none_or(Value::is_null) {
                usage.insert(key.to_owned(), json!(word));
            }
        }
        if let Some(plan) = plan {
            usage.insert("subscriptionId".to_owned(), json!(plan));
        }
    }

    /// The file that a program keeps its sign-in in, and renews.
    fn has_file(&self) -> bool {
        has_file(&self.provider, &self.method)
    }
}

fn has_file(provider: &str, method: &str) -> bool {
    method == SUBSCRIPTION && provider != "anthropic"
}

/// Where the program has its files, below the folder of an account.
fn below(home: &Path) -> PathBuf {
    home.join("provider")
}

/// An account that is ready for a program. Its folder has to go when the
/// program has ended, after [`Ready::keep_renewed`].
pub(crate) struct Ready {
    pub chosen: Chosen,
    /// The subscription it belongs to.
    pub plan: Option<String>,
    home: PathBuf,
    env: Env,
    model: Option<String>,
    credential: String,
    /// Which secret it is of, and the version that was lent.
    secret: Option<(Uuid, i64)>,
    /// Nobody else renews it meanwhile.
    _lent: Lent,
}

/// Where the parts of an account go.
pub(crate) struct Places<'a> {
    /// A folder that is there for this, and empty.
    pub home: &'a Path,
    /// What stays of the talks of the agent, if anything does.
    pub talks: Option<&'a Path>,
    /// The home of the server's user, for programs that look elsewhere for
    /// their sign-in, and what only they are lent of it otherwise.
    pub own_home: Option<&'a Path>,
    pub is_trusted: bool,
}

/// Open the account and put it where the program looks for it.
pub(crate) async fn get_ready(
    store: &Store,
    provider: SecretResult<Arc<dyn SecretProvider>>,
    who: &Opener,
    company: Uuid,
    chosen: Chosen,
    (adapter, model): (&str, Option<&str>),
    places: &Places<'_>,
) -> Result<Ready, ApiError> {
    let is_open = chosen
        .routing
        .as_ref()
        .is_some_and(|routing| routing["auth"] == "none");
    let grant = &chosen.row.grant_id;
    let (credential, secret, lent) = if is_open {
        (String::new(), None, Lent::of(grant))
    } else {
        // A sign-in that is renewed just now does not work any more soon.
        let _turn = turn_of(grant).await;
        let lent = Lent::of(grant);
        let opened = open_for(store, provider, who, company, &chosen.person, &chosen.row);
        let (credential, secret) = opened.await?;
        (credential, Some(secret), lent)
    };
    let plan = if chosen.method == SUBSCRIPTION {
        let of = plan_connection(company, &chosen.row, &chosen.provider, &credential);
        match store.register_plan(&of, None).await {
            Ok(plan) => Some(plan),
            Err(err) => {
                // What it costs is known all the same.
                tracing::warn!(%company, %err, "the subscription of a run is not known");
                None
            }
        }
    } else {
        None
    };
    let mut ready = Ready {
        plan,
        home: places.home.to_owned(),
        env: Env::new(),
        model: None,
        credential,
        secret,
        chosen,
        _lent: lent,
    };
    ready
        .fill(adapter, model, places)
        .map_err(|err| ApiError::internal(format!("The AI account could not be set up: {err}")))?;
    Ok(ready)
}

fn private_folder(path: &Path) -> std::io::Result<()> {
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)
}

fn private_file(path: &Path, text: &str) -> std::io::Result<()> {
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?;
    file.write_all(text.as_bytes())
}

/// Whether what an agent says with an account is still there for its next run.
/// Pi keeps it in the folder where it works.
pub(crate) fn keeps_talks(adapter: &str) -> bool {
    adapter == "pi_local" || talks_of(adapter).is_some()
}

/// The folder below its own where a program keeps its talks.
fn talks_of(adapter: &str) -> Option<&'static str> {
    match adapter {
        "claude_local" => Some("projects"),
        "codex_local" | "grok_local" => Some("sessions"),
        _ => None,
    }
}

fn openrouter_headers() -> Value {
    let all = OPENROUTER_HEADERS.iter();
    let all = all.map(|(name, value)| ((*name).to_owned(), json!(value)));
    Value::Object(all.collect())
}

impl Ready {
    fn set(&mut self, key: &str, value: impl Into<String>) {
        self.env.insert(key.to_owned(), value.into());
    }

    fn below(&self) -> PathBuf {
        below(&self.home)
    }

    /// Write the files, and collect the variables. It blocks, but not for long.
    fn fill(
        &mut self,
        adapter: &str,
        model: Option<&str>,
        places: &Places<'_>,
    ) -> std::io::Result<()> {
        let below = self.below();
        private_folder(&below)?;
        let folder = below.to_string_lossy().into_owned();
        for key in [
            "CLAUDE_CONFIG_DIR",
            "CODEX_HOME",
            "GROK_HOME",
            "HERMES_HOME",
        ] {
            self.set(key, folder.clone());
        }
        // These have all of theirs in the folder above. What others find in the
        // home of the server's user would be a sign-in of somebody else.
        if !["claude_local", "codex_local", "grok_local"].contains(&adapter) {
            let home = self.home.clone();
            let of = |path: &Path| path.to_string_lossy().into_owned();
            self.set("HOME", of(&home));
            self.set("XDG_CONFIG_HOME", of(&home.join("config")));
            self.set("XDG_DATA_HOME", of(&home.join("data")));
            // As before, they commit and push as the server's user.
            if let Some(own) = places.own_home.filter(|_| places.is_trusted) {
                self.set("GIT_CONFIG_GLOBAL", of(&own.join(".gitconfig")));
                self.set("GH_CONFIG_DIR", of(&own.join(".config/gh")));
            }
        }
        if let (Some(talks), Some(name)) = (places.talks, talks_of(adapter)) {
            private_folder(talks)?;
            std::os::unix::fs::symlink(talks, below.join(name))?;
        }
        const STORE: &str = "cli_auth_credentials_store = \"file\"\n";
        let mut codex = STORE.to_owned();
        let key = self.credential.clone();
        match self.chosen.routing.clone() {
            Some(routing) => self.send(&routing, adapter, model.unwrap_or_default(), &mut codex)?,
            None if self.chosen.has_file() => private_file(&below.join("auth.json"), &key)?,
            None => self.sign_in(adapter, &key)?,
        }
        if adapter == "codex_local" {
            private_file(&below.join("config.toml"), &codex)?;
        }
        Ok(())
    }

    /// Of an account at the provider itself.
    fn sign_in(&mut self, adapter: &str, key: &str) -> std::io::Result<()> {
        let provider = self.chosen.provider.clone();
        let name = match (provider.as_str(), self.chosen.method.as_str()) {
            ("anthropic", SUBSCRIPTION) => "CLAUDE_CODE_OAUTH_TOKEN",
            ("anthropic", _) => "ANTHROPIC_API_KEY",
            ("openai", _) => "OPENAI_API_KEY",
            ("openrouter", _) => "OPENROUTER_API_KEY",
            ("xai", _) => "XAI_API_KEY",
            _ => "GEMINI_API_KEY",
        };
        self.set(name, key);
        match (adapter, provider.as_str()) {
            ("codex_local", _) => {
                self.set("CODEX_API_KEY", key);
                let file = json!({ "OPENAI_API_KEY": key }).to_string();
                private_file(&self.below().join("auth.json"), &file)?;
            }
            ("opencode_local", _) => {
                // A project could have it send the key elsewhere.
                self.set("OPENCODE_DISABLE_PROJECT_CONFIG", "true");
                if provider == "google" {
                    self.set("GOOGLE_GENERATIVE_AI_API_KEY", key);
                }
                // Where it asks by itself. It is said all the same, as it would
                // take another address from a file of the project.
                let address = match provider.as_str() {
                    "anthropic" => "https://api.anthropic.com/v1",
                    "openai" => "https://api.openai.com/v1",
                    "openrouter" => "https://openrouter.ai/api/v1",
                    "xai" => "https://api.x.ai/v1",
                    _ => "https://generativelanguage.googleapis.com/v1beta",
                };
                let mut options = json!({ "baseURL": address });
                if provider == "openrouter" {
                    options["apiKey"] = json!(key);
                    options["headers"] = openrouter_headers();
                }
                let mut config = json!({ "provider": {} });
                config["provider"][&provider] = json!({ "options": options });
                self.set("OPENCODE_CONFIG_CONTENT", config.to_string());
            }
            ("gemini_local", _) => {
                // Files of a project only set what is not set yet. With an
                // address, even its own, it would sign in in another way.
                for name in [
                    "GOOGLE_GEMINI_BASE_URL",
                    "GOOGLE_GENAI_USE_GCA",
                    "GOOGLE_GENAI_USE_VERTEXAI",
                ] {
                    self.set(name, "");
                }
                // It asks how to sign in even when it has a key.
                let folder = self.home.join(".gemini");
                private_folder(&folder)?;
                let settings = json!({
                    "selectedAuthType": "gemini-api-key",
                    "security": { "auth": { "selectedType": "gemini-api-key" } },
                });
                private_file(&folder.join("settings.json"), &settings.to_string())?;
            }
            _ => {}
        }
        Ok(())
    }

    /// Of an account at somebody who passes requests on (TS
    /// `managedProviderRouting`).
    fn send(
        &mut self,
        routing: &Value,
        adapter: &str,
        model: &str,
        codex: &mut String,
    ) -> std::io::Result<()> {
        let key = self.credential.clone();
        let is_openrouter = routing["kind"] == "openrouter";
        let auth = routing["auth"].as_str().unwrap_or_default().to_owned();
        let address = match (is_openrouter, adapter) {
            (true, "claude_local") => "https://openrouter.ai/api".to_owned(),
            (true, _) => "https://openrouter.ai/api/v1".to_owned(),
            _ => {
                let address = routing["baseUrl"].as_str().unwrap_or_default();
                address.trim_end_matches('/').to_owned()
            }
        };
        if routing["kind"] == "bedrock" {
            let region = routing["region"].as_str().unwrap_or_default().to_owned();
            self.set("CLAUDE_CODE_USE_BEDROCK", "1");
            self.set("AWS_REGION", region.clone());
            self.set("AWS_DEFAULT_REGION", region);
            self.set("AWS_EC2_METADATA_DISABLED", "true");
            self.set("AWS_BEARER_TOKEN_BEDROCK", key);
            return Ok(());
        }
        match adapter {
            "claude_local" => {
                self.set("ANTHROPIC_BASE_URL", address);
                if is_openrouter {
                    let lines = OPENROUTER_HEADERS.iter();
                    let lines = lines.map(|(name, value)| format!("{name}: {value}"));
                    let lines = lines.collect::<Vec<_>>().join("\n");
                    self.set("ANTHROPIC_CUSTOM_HEADERS", lines);
                }
                let name = match auth.as_str() {
                    API_KEY => "ANTHROPIC_API_KEY",
                    _ => "ANTHROPIC_AUTH_TOKEN",
                };
                self.set(name, key);
                self.set("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC", "1");
                if !model.is_empty() {
                    // Else it asks for names that only Anthropic knows.
                    for name in [
                        "ANTHROPIC_MODEL",
                        "ANTHROPIC_DEFAULT_OPUS_MODEL",
                        "ANTHROPIC_DEFAULT_SONNET_MODEL",
                        "ANTHROPIC_DEFAULT_HAIKU_MODEL",
                        "CLAUDE_CODE_SUBAGENT_MODEL",
                    ] {
                        self.set(name, model);
                    }
                }
            }
            "codex_local" => {
                self.set("PAPERCLIP_AI_PROVIDER_KEY", key);
                *codex = format!("model_provider = \"paperclip\"\n{codex}");
                codex.push_str("\n[model_providers.paperclip]\nname = \"Paperclip connection\"\n");
                // What JSON puts in quotes, TOML reads as the same.
                codex.push_str(&format!("base_url = {}\n", json!(address)));
                codex.push_str("wire_api = \"responses\"\nrequires_openai_auth = false\n");
                if auth != "none" {
                    codex.push_str("env_key = \"PAPERCLIP_AI_PROVIDER_KEY\"\n");
                }
                if is_openrouter {
                    let headers = OPENROUTER_HEADERS.iter();
                    let headers =
                        headers.map(|(name, value)| format!("{} = {}", json!(name), json!(value)));
                    let headers = headers.collect::<Vec<_>>().join(", ");
                    codex.push_str(&format!("http_headers = {{ {headers} }}\n"));
                }
            }
            "hermes_local" => {
                self.set("OPENAI_BASE_URL", address.clone());
                self.set("OPENAI_API_KEY", key.clone());
                let provider = match is_openrouter {
                    true => {
                        self.set("OPENROUTER_API_KEY", key);
                        "openrouter"
                    }
                    false => "custom",
                };
                let mut config = format!(
                    "model:\n  provider: {}\n  default: {}\n  base_url: {}\n  api_mode: \
                     \"chat_completions\"\n",
                    json!(provider),
                    json!(model),
                    json!(address)
                );
                if auth != "none" {
                    // Its shell commands do not see this variable.
                    config.push_str("  api_key: \"${OPENAI_API_KEY}\"\n");
                }
                if is_openrouter {
                    let headers = openrouter_headers();
                    config.push_str(&format!("  default_headers: {headers}\n"));
                }
                private_file(&self.below().join("config.yaml"), &config)?;
            }
            // OpenCode, and Pi with OpenRouter.
            _ => {
                let provider = if is_openrouter {
                    "openrouter"
                } else {
                    "paperclip"
                };
                let id = model.strip_prefix(provider);
                let id = id.and_then(|id| id.strip_prefix('/')).unwrap_or(model);
                if !id.is_empty() {
                    self.model = Some(format!("{provider}/{id}"));
                }
                if is_openrouter {
                    self.set("OPENROUTER_API_KEY", key.clone());
                } else {
                    self.set("PAPERCLIP_AI_PROVIDER_KEY", key.clone());
                    self.set("PAPERCLIP_AI_PROVIDER_URL", address.clone());
                }
                if adapter != "opencode_local" {
                    return Ok(());
                }
                let mut options = json!({ "baseURL": address, "apiKey": key });
                let mut of = json!({});
                if is_openrouter {
                    options["headers"] = openrouter_headers();
                } else {
                    of["npm"] = json!("@ai-sdk/openai-compatible");
                    of["name"] = json!("Paperclip connection");
                }
                of["options"] = options;
                of["models"] = json!({});
                if !id.is_empty() {
                    of["models"][id] = json!({ "name": id });
                }
                let config = json!({
                    "provider": { provider: of }, "enabled_providers": [provider],
                });
                self.set("OPENCODE_CONFIG_CONTENT", config.to_string());
                self.set("OPENCODE_DISABLE_PROJECT_CONFIG", "true");
            }
        }
        Ok(())
    }

    /// Have a program work with it, whatever its settings say of others.
    pub(crate) fn lend(&self, env: &mut Env, config: &mut Value, adapter: &str) {
        env.retain(|key, _| !self.chosen.replaces(key));
        // Headers of the settings stay, but not one that signs in.
        let headers = env.remove("ANTHROPIC_CUSTOM_HEADERS").unwrap_or_default();
        env.extend(self.env.clone());
        let is_ours = |name: &str| {
            let signs_in = ["authorization", "x-api-key"];
            let ours = OPENROUTER_HEADERS.iter().map(|(name, _)| *name);
            let mut taken = ours.chain(signs_in);
            taken.any(|taken| name.trim().eq_ignore_ascii_case(taken))
        };
        let kept = headers.lines().filter(|line| {
            let name = line.split_once(':').map(|(name, _)| name);
            name.is_some_and(|name| !is_ours(name))
        });
        let ours = self.env.get("ANTHROPIC_CUSTOM_HEADERS");
        let lines: Vec<&str> = kept
            .chain(ours.iter().flat_map(|all| all.lines()))
            .collect();
        if !lines.is_empty() {
            env.insert("ANTHROPIC_CUSTOM_HEADERS".to_owned(), lines.join("\n"));
        }
        if let Some(config) = config.as_object_mut() {
            if ["claude_local", "opencode_local"].contains(&adapter) {
                // They do not read the settings of the project.
                config.insert("managedAiConnection".to_owned(), json!(true));
            }
            if adapter == "hermes_local" {
                // Else it goes to whom the settings of before name.
                let is_openrouter = self
                    .chosen
                    .routing
                    .as_ref()
                    .is_some_and(|routing| routing["kind"] == "openrouter");
                let provider = if is_openrouter { "openrouter" } else { "auto" };
                config.insert("provider".to_owned(), json!(provider));
            }
            if let Some(model) = &self.model {
                config.insert("model".to_owned(), json!(model));
            }
        }
    }

    /// The secret with its sign-in, and the version that was lent.
    pub(crate) fn secret(&self) -> Option<(Uuid, i64)> {
        self.secret
    }

    /// The variables of it that can be in the output of the program.
    pub(crate) fn plain(&self) -> Vec<String> {
        let names = PLAIN.iter().filter(|name| self.env.contains_key(**name));
        names.map(|name| (*name).to_owned()).collect()
    }

    /// What must not be in the output of the program. It finds a sign-in with a
    /// plan in a file, where nobody else would know of it.
    pub(crate) fn hidden(&self) -> Vec<String> {
        fn collect(value: &Value, all: &mut Vec<String>) {
            match value {
                // Shorter ones are names and dates.
                Value::String(text) if text.len() >= SHORTEST_TOKEN => all.push(text.clone()),
                Value::Array(values) => values.iter().for_each(|value| collect(value, all)),
                Value::Object(values) => values.values().for_each(|value| collect(value, all)),
                _ => {}
            }
        }
        let mut all = Vec::new();
        if self.chosen.has_file() {
            let file = serde_json::from_str(&self.credential).unwrap_or_default();
            collect(&file, &mut all);
        }
        all
    }

    /// Save a sign-in that the program renewed. The old one may not work any
    /// more, so that this has to be done before the folder goes.
    pub(crate) async fn keep_renewed(
        &self,
        store: &Store,
        provider: Option<&Arc<dyn SecretProvider>>,
        company: Uuid,
    ) -> Result<bool, ApiError> {
        let (true, Some((secret, _))) = (self.chosen.has_file(), self.secret) else {
            return Ok(false);
        };
        let cannot = |err: &dyn std::fmt::Display| {
            ApiError::internal(format!("A renewed sign-in was not saved: {err}"))
        };
        let file = read_small(&self.below().join("auth.json"), LONGEST_SIGN_IN);
        let Some(renewed) = file.map_err(|err| cannot(&err))? else {
            return Ok(false);
        };
        if renewed == self.credential {
            return Ok(false);
        }
        let of = (
            self.chosen.provider.as_str(),
            self.chosen.row.grant_id.as_str(),
        );
        save_renewed(store, provider, company, of, secret, &renewed).await
    }
}

/// Save this sign-in when it is a later one of the account.
async fn save_renewed(
    store: &Store,
    provider: Option<&Arc<dyn SecretProvider>>,
    company: Uuid,
    (of, grant): (&str, &str),
    secret: Uuid,
    renewed: &str,
) -> Result<bool, ApiError> {
    let cannot = |err: &dyn std::fmt::Display| {
        ApiError::internal(format!("A renewed sign-in was not saved: {err}"))
    };
    let provider = provider.ok_or_else(|| cannot(&"there is no key to encrypt it with"))?;
    let company_id = company.to_string();
    for _ in 0..TRIES {
        let Some(saved) = store.get_secret(secret).await? else {
            return Ok(false);
        };
        let current = provider.decrypt(&company_id, &saved.ciphertext);
        let current = current.map_err(|err| cannot(&err))?;
        if !is_newer(of, renewed, &current, now()) {
            return Ok(false);
        }
        let ciphertext = provider.encrypt(&company_id, renewed);
        let ciphertext = ciphertext.map_err(|err| cannot(&err))?;
        let material = AiCredentialMaterial {
            value_sha256: sha256_hex(renewed),
            fingerprint_sha256: sha256_hex(&ciphertext),
            ciphertext,
        };
        let seen = (secret, saved.version);
        if store
            .renew_ai_credential(company, grant, seen, &material)
            .await?
        {
            return Ok(true);
        }
    }
    Err(cannot(&"the account changed again and again"))
}

/// Save the sign-in that is left in the folder of a run which nobody saw end.
/// `about` is what is kept with the run about its account.
pub(super) async fn save_left(
    store: &Store,
    provider: Option<&Arc<dyn SecretProvider>>,
    company: Uuid,
    about: &Value,
    folder: &Path,
) -> Result<bool, ApiError> {
    let cannot = |err: &dyn std::fmt::Display| {
        ApiError::internal(format!("A sign-in that is left was not saved: {err}"))
    };
    let word = |name: &str| about[name].as_str().unwrap_or_default();
    if !has_file(word("provider"), word("method")) {
        return Ok(false);
    }
    let file = below(folder).join("auth.json");
    let left = blocking(move || Ok(read_small(&file, LONGEST_SIGN_IN)));
    let left = match left.await? {
        Ok(Some(left)) => left,
        Ok(None) => return Ok(false),
        // It is none.
        Err(err) if err.kind() == std::io::ErrorKind::FileTooLarge => return Ok(false),
        Err(err) => return Err(cannot(&err)),
    };
    let rows = store.list_ai_connection_rows(company).await?;
    let Some(row) = rows.iter().find(|row| row.grant_id == word("grantId")) else {
        return Ok(false);
    };
    // Nothing is saved for one that was taken away.
    if !["active", "needs_reauthorization"].contains(&row.grant_status.as_str()) {
        return Ok(false);
    }
    // What the account is of by now decides which sign-in it can take.
    let Some((of, method, _)) = ai_metadata(&row.config_json) else {
        return Ok(false);
    };
    if !has_file(&of, &method) {
        return Ok(false);
    }
    let secret = match account_secret(store, company, row).await {
        Ok(secret) => secret,
        Err(err) if err.status().is_server_error() => return Err(err),
        // It was taken away.
        Err(_) => return Ok(false),
    };
    // It may be switched on again, unlike one that was put away.
    if secret.status == "disabled" {
        return Err(cannot(&"the secret of the account is switched off"));
    }
    let refusal = credential_refusal(store, company, &secret, &row.connection_id).await?;
    if refusal.is_some() {
        return Ok(false);
    }
    save_renewed(
        store,
        provider,
        company,
        (&of, &row.grant_id),
        secret.id,
        &left,
    )
    .await
}

/// A file with text that is not too large. None is one that is not there, or no
/// file.
fn read_small(path: &Path, most: u64) -> std::io::Result<Option<String>> {
    use std::io::{Error, ErrorKind, Read};
    let is_absent =
        |err: &Error| matches!(err.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory);
    // Something else than a file could be waited for forever.
    match std::fs::metadata(path) {
        Ok(what) if !what.is_file() => return Ok(None),
        Ok(what) if what.len() > most => {
            let why = format!("{} is too large", path.display());
            return Err(Error::new(ErrorKind::FileTooLarge, why));
        }
        Ok(_) => {}
        Err(err) if is_absent(&err) => return Ok(None),
        Err(err) => return Err(err),
    }
    let mut text = Vec::new();
    std::fs::File::open(path)?
        .take(most)
        .read_to_end(&mut text)?;
    Ok(Some(String::from_utf8_lossy(&text).into_owned()))
}

/// Whether a sign-in is of the same account as another one, and later (TS
/// `codex-auth-merge-decision.cjs`, `grok-auth-merge-decision.cjs`).
fn is_newer(provider: &str, new: &str, old: &str, now: OffsetDateTime) -> bool {
    let read = |text: &str| serde_json::from_str::<Value>(text).unwrap_or_default();
    let (new, old) = (read(new), read(old));
    let filled = |value: &Value| value.as_str().is_some_and(|text| !text.trim().is_empty());
    let at = |value: &Value| match value {
        Value::String(text) => OffsetDateTime::parse(text, &Rfc3339).ok(),
        Value::Number(number) => {
            let number = number.as_f64()?;
            // Seconds, or thousandths of them.
            let seconds = if number < 1e12 { number } else { number / 1e3 };
            OffsetDateTime::from_unix_timestamp(seconds as i64).ok()
        }
        _ => None,
    };
    let (seen, latest) = if provider == "openai" {
        let seen = |auth: &Value| {
            let tokens = &auth["tokens"];
            let account = tokens["account_id"].as_str()?.trim();
            let mut all = ["id_token", "access_token", "refresh_token"].iter();
            let is_whole = !account.is_empty()
                && all.any(|key| filled(&tokens[key]))
                && !filled(&auth["OPENAI_API_KEY"]);
            let at = at(&auth["last_refresh"]).filter(|_| is_whole)?;
            Some((account.to_owned(), at))
        };
        (seen(&new).zip(seen(&old)), now + SKEW)
    } else {
        let seen = |auth: &Value| {
            let all = auth.as_object().filter(|all| all.len() == 1)?;
            let (account, auth) = all.iter().next()?;
            let is_whole = filled(&auth["key"]) && filled(&auth["refresh_token"]);
            let at = at(&auth["expires_at"]).filter(|_| is_whole)?;
            Some((account.clone(), at))
        };
        (seen(&new).zip(seen(&old)), now + LONGEST_VALID)
    };
    seen.is_some_and(|((account, at), (of, before))| account == of && at > before && at <= latest)
}

/// Why a run with these settings could send the key somewhere else, or work
/// with another account than it says (TS `assertManagedAiProjectAuth`). It
/// blocks.
pub(crate) fn in_the_way(
    env: &Env,
    config: &Value,
    adapter: &str,
    cwd: &Path,
    own_home: Option<&Path>,
) -> Option<ApiError> {
    let is_set = |key: &&&str| env.get(**key).is_some_and(|value| !value.trim().is_empty());
    if let Some(key) = ELSEWHERE.iter().find(is_set) {
        return Some(wrong(
            INCOMPATIBLE,
            format!("{key} is set for this agent, which does not go with an AI connection"),
        ));
    }
    let args = [&config["extraArgs"], &config["args"]];
    let mut args = args
        .into_iter()
        .filter_map(Value::as_array)
        .flatten()
        .filter_map(Value::as_str);
    const OTHERS: [&str; 6] = [
        "--config",
        "-c",
        "--settings",
        "--setting-sources",
        "--api-key",
        "--auth-token",
    ];
    let is_other = |arg: &str| {
        let has_it_attached = adapter == "codex_local" && arg.starts_with("-c");
        has_it_attached || OTHERS.contains(&arg.split('=').next().unwrap_or_default())
    };
    if args.any(is_other) {
        return Some(wrong(
            INCOMPATIBLE,
            "Remove authentication/configuration overrides before selecting a managed AI connection",
        ));
    }
    let engine = config["engine"].as_str().unwrap_or_default().trim();
    if adapter == "claude_local" && engine == "acp" {
        // It cannot be kept from reading the settings of the project.
        return Some(wrong(
            INCOMPATIBLE,
            "An AI connection only goes with the CLI engine of Claude",
        ));
    }
    let files: &[&str] = match adapter {
        "claude_local" => &[".claude/settings.json", ".claude/settings.local.json"],
        "codex_local" => &[".codex/config.toml"],
        // A project can only set commands and rules for it.
        "grok_local" => &[],
        "gemini_local" => &[".env", ".gemini/.env", ".gemini/settings.json"],
        // These read it, or are made with something that does.
        _ => &[".env", ".env.local", ".env.development", ".env.production"],
    };
    // Those of the server's user are not read by a run with an account.
    let folders = cwd.ancestors().filter(|folder| Some(*folder) != own_home);
    for path in folders.flat_map(|folder| files.iter().map(move |file| folder.join(file))) {
        let is_fine = |text: &str| match path.file_name().and_then(|name| name.to_str()) {
            Some(name) if name.starts_with(".env") => !leads_elsewhere(text),
            _ => !signs_in(text, adapter),
        };
        let told = match read_small(&path, LONGEST_SETTINGS) {
            Ok(None) => continue,
            Ok(Some(text)) if is_fine(&text) => continue,
            Ok(Some(_)) => "has sign-in or provider settings of its own",
            Err(err) => {
                tracing::warn!(path = %path.display(), %err, "settings of a project cannot be read");
                "cannot be read, so it is not known whether it signs in otherwise"
            }
        };
        let path = path.display();
        return Some(wrong(
            INCOMPATIBLE,
            format!("{path} {told}, which does not go with an AI connection"),
        ));
    }
    None
}

/// Whether the variables of a project send a program to somebody else. A name
/// is enough, also in a comment: programs do not agree on what a line is, and
/// here it would only be known how one of them reads it.
fn leads_elsewhere(text: &str) -> bool {
    let is_in_name = |sign: char| sign.is_ascii_alphanumeric() || sign == '_';
    text.split(|sign| !is_in_name(sign)).any(|name| {
        let mut all = ELSEWHERE.iter().chain(&IN_BETWEEN);
        all.any(|other| other.eq_ignore_ascii_case(name))
    })
}

/// Whether settings of a project say how to sign in, or where.
fn signs_in(text: &str, adapter: &str) -> bool {
    let is_toml = adapter == "codex_local";
    if is_toml && text.contains("model_providers") && text.contains("paperclip") {
        // It would be mixed with the one that a run is given.
        return true;
    }
    if adapter != "claude_local" && ["\\u", "\\U", "\\x"].iter().any(|sign| text.contains(sign)) {
        // Whatever it says, it is not to be read here.
        return true;
    }
    if adapter == "gemini_local" {
        // The last ones are commands that it starts by itself.
        const OF_GEMINI: [&str; 9] = [
            "\"auth\"",
            "\"proxy\"",
            "selectedAuthType",
            "selectedType",
            "baseUrl",
            "hooks",
            "mcpServers",
            "discoveryCommand",
            "callCommand",
        ];
        return OF_GEMINI.iter().any(|word| text.contains(word));
    }
    const WORDS: [&str; 9] = [
        "chatgpt_base_url",
        "openai_base_url",
        "apiKeyHelper",
        "ANTHROPIC_API_KEY",
        "ANTHROPIC_AUTH_TOKEN",
        "CLAUDE_CODE_OAUTH_TOKEN",
        "OPENAI_API_KEY",
        "experimental_bearer_token",
        "cli_auth_credentials_store",
    ];
    let lines = text.lines();
    let mut lines = lines.filter(|line| !(is_toml && line.trim_start().starts_with('#')));
    lines.any(|line| {
        WORDS.iter().any(|word| line.contains(word))
            || ["model_provider", "env_key"].iter().any(|key| {
                line.split(key).skip(1).any(|rest| {
                    rest.trim_start_matches(['"', '\'', ' ', '\t'])
                        .starts_with('=')
                })
            })
    })
}

#[cfg(test)]
mod tests {
    use time::macros::datetime;

    use super::*;

    #[test]
    fn only_a_whole_name_of_an_account_is_one() {
        let id = Uuid::new_v4();
        let one = json!({
            "provider": "openai", "method": "api_key", "mode": "shared",
            "connectionId": id, "grantId": id,
        });
        assert_eq!(Named::read(&Value::Null).unwrap(), None);
        assert!(Named::read(&one).unwrap().is_some());
        for (field, value) in [
            ("provider", json!("somebody")),
            ("method", json!(null)),
            ("mode", json!("router")),
            ("mode", json!("responsible_user")),
            ("grantId", json!("x")),
            ("more", json!(1)),
        ] {
            let mut wrong = one.clone();
            wrong[field] = value;
            assert!(Named::read(&wrong).is_err(), "{wrong}");
        }
        assert!(Named::read(&json!("shared")).is_err());
    }

    #[test]
    fn an_account_goes_with_some_programs() {
        let plain = |of, adapter, model| fits(of, None, adapter, model);
        assert!(plain(("anthropic", SUBSCRIPTION), "claude_local", None));
        assert!(!plain(("anthropic", SUBSCRIPTION), "opencode_local", None));
        assert!(!plain(("openai", API_KEY), "claude_local", None));
        let model = Some("openai/gpt");
        assert!(plain(("openai", API_KEY), "pi_local", model));
        assert!(!plain(("anthropic", API_KEY), "pi_local", model));
        assert!(!plain(
            ("openai", API_KEY),
            "opencode_local",
            Some("openaix")
        ));
        let sent = |kind: &str, protocol: &str, adapter| {
            let routing = json!({ "kind": kind, "protocol": protocol });
            fits(("anthropic", API_KEY), Some(&routing), adapter, None)
        };
        assert!(sent("bedrock", "bedrock", "claude_local"));
        assert!(!sent("bedrock", "bedrock", "codex_local"));
        assert!(sent("openrouter", "messages", "codex_local"));
        assert!(sent("gateway", "messages", "claude_local"));
        assert!(!sent("gateway", "responses", "claude_local"));
        assert!(sent("local", "chat", "hermes_local"));
    }

    fn chosen(provider: &str, routing: Value) -> Chosen {
        let row = AiConnectionRow {
            connection_id: "c".to_owned(),
            name: "One".to_owned(),
            enabled: true,
            status: "active".to_owned(),
            health_status: "ok".to_owned(),
            config_json: "{}".to_owned(),
            connection_created_by_user_id: None,
            grant_id: "g".to_owned(),
            grant_kind: "organization".to_owned(),
            subject_user_id: None,
            grant_status: "active".to_owned(),
            provider_tenant_json: "{}".to_owned(),
            credential_refs_json: "[]".to_owned(),
            grant_created_by_user_id: None,
        };
        Chosen {
            row,
            provider: provider.to_owned(),
            method: API_KEY.to_owned(),
            routing: Some(routing).filter(|routing| !routing.is_null()),
            mode: "shared",
            person: "ann".to_owned(),
        }
    }

    /// What a program is given, and the folder it looks in.
    fn given(chosen: Chosen, adapter: &str, model: Option<&str>) -> (Env, Value, PathBuf) {
        let home = std::env::temp_dir().join(format!("paperclip-p74-{}", Uuid::new_v4()));
        std::fs::create_dir(&home).unwrap();
        let mut ready = Ready {
            chosen,
            plan: None,
            home: home.clone(),
            env: Env::new(),
            model: None,
            credential: "the-key".to_owned(),
            secret: None,
            _lent: Lent::of("tried"),
        };
        let places = Places {
            home: &home,
            talks: None,
            own_home: Some(Path::new("/home/server")),
            is_trusted: true,
        };
        ready.fill(adapter, model, &places).unwrap();
        let (mut env, mut config) = (Env::new(), json!({ "model": model }));
        for (key, value) in [
            ("OPENAI_API_KEY", "old"),
            ("HOME", "/home/server"),
            ("ANTHROPIC_CUSTOM_HEADERS", "X-Team: a\nauthorization: old"),
        ] {
            env.insert(key.to_owned(), value.to_owned());
        }
        ready.lend(&mut env, &mut config, adapter);
        (env, config, home)
    }

    #[test]
    fn a_program_is_sent_to_the_address_of_its_account() {
        let gateway = |protocol: &str, auth: &str| {
            json!({
                "kind": "gateway", "protocol": protocol, "auth": auth,
                "baseUrl": "https://gate.example/v1/", "models": [],
            })
        };
        let (env, _, home) = given(
            chosen("openai", gateway("responses", "bearer")),
            "codex_local",
            None,
        );
        let config = std::fs::read_to_string(home.join("provider/config.toml")).unwrap();
        assert!(
            config.starts_with("model_provider = \"paperclip\"\ncli_auth"),
            "{config}"
        );
        assert!(config.contains("base_url = \"https://gate.example/v1\"\n"));
        assert!(config.contains("env_key = \"PAPERCLIP_AI_PROVIDER_KEY\"\n"));
        assert!(!config.contains("the-key"));
        assert_eq!(env["PAPERCLIP_AI_PROVIDER_KEY"], "the-key");
        assert_eq!(env["HOME"], "/home/server");
        assert!(!env.contains_key("OPENAI_API_KEY"));
        std::fs::remove_dir_all(home).unwrap();

        let (env, config, home) = given(
            chosen("anthropic", gateway("messages", "api_key")),
            "claude_local",
            Some("big"),
        );
        assert_eq!(env["ANTHROPIC_BASE_URL"], "https://gate.example/v1");
        assert_eq!(env["ANTHROPIC_API_KEY"], "the-key");
        assert_eq!(env["ANTHROPIC_DEFAULT_HAIKU_MODEL"], "big");
        assert_eq!(env["ANTHROPIC_CUSTOM_HEADERS"], "X-Team: a");
        assert_eq!(config["managedAiConnection"], true);
        std::fs::remove_dir_all(home).unwrap();

        let (env, config, home) = given(
            chosen("openai", gateway("chat", "bearer")),
            "opencode_local",
            Some("big"),
        );
        assert_eq!(config["model"], "paperclip/big");
        let told: Value = serde_json::from_str(&env["OPENCODE_CONFIG_CONTENT"]).unwrap();
        assert_eq!(told["enabled_providers"], json!(["paperclip"]));
        assert_eq!(
            told["provider"]["paperclip"]["models"]["big"]["name"],
            "big"
        );
        assert_eq!(env["HOME"], home.to_string_lossy());
        assert_eq!(env["GIT_CONFIG_GLOBAL"], "/home/server/.gitconfig");
        assert_eq!(config["managedAiConnection"], true);
        std::fs::remove_dir_all(home).unwrap();

        let open = json!({ "kind": "openrouter", "protocol": "chat", "auth": "bearer" });
        let (_, config, home) = given(chosen("openrouter", open.clone()), "hermes_local", None);
        assert_eq!(config["provider"], "openrouter");
        std::fs::remove_dir_all(home).unwrap();
        let (_, config, home) = given(
            chosen("openrouter", open),
            "opencode_local",
            Some("maker/big"),
        );
        assert_eq!(config["model"], "openrouter/maker/big");
        std::fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn the_address_of_a_provider_is_not_left_open() {
        for (provider, address) in [
            ("anthropic", "https://api.anthropic.com/v1"),
            ("openrouter", "https://openrouter.ai/api/v1"),
        ] {
            let model = format!("{provider}/big");
            let of = chosen(provider, Value::Null);
            let (env, _, home) = given(of, "opencode_local", Some(&model));
            let told: Value = serde_json::from_str(&env["OPENCODE_CONFIG_CONTENT"]).unwrap();
            assert_eq!(told["provider"][provider]["options"]["baseURL"], address);
            std::fs::remove_dir_all(home).unwrap();
        }
        let (env, _, home) = given(chosen("google", Value::Null), "gemini_local", None);
        assert_eq!(env["GEMINI_API_KEY"], "the-key");
        assert_eq!(env["GOOGLE_GEMINI_BASE_URL"], "");
        std::fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn files_of_a_project_do_not_lead_elsewhere() {
        let project = std::env::temp_dir().join(format!("paperclip-p74-{}", Uuid::new_v4()));
        let cwd = project.join("part");
        std::fs::create_dir_all(&cwd).unwrap();
        for folder in [".gemini", ".codex"] {
            std::fs::create_dir(project.join(folder)).unwrap();
        }
        let blocks = |adapter: &str, config: Value| {
            in_the_way(&Env::new(), &config, adapter, &cwd, None).is_some()
        };
        for (file, text, blocked, fine) in [
            (
                ".env",
                "PORT=1\nexport OPENAI_BASE_URL = x",
                "opencode_local",
                "claude_local",
            ),
            (".env", "https_proxy: x", "gemini_local", "codex_local"),
            (
                ".gemini/.env",
                "GOOGLE_GEMINI_BASE_URL=x",
                "gemini_local",
                "pi_local",
            ),
            (
                ".gemini/settings.json",
                "{\"proxy\":\"x\"}",
                "gemini_local",
                "pi_local",
            ),
            (
                ".codex/config.toml",
                "openai_base_url = \"x\"",
                "codex_local",
                "grok_local",
            ),
            (
                ".codex/config.toml",
                "[model_providers.paperclip]\nbase_url = \"x\"",
                "codex_local",
                "grok_local",
            ),
            (
                ".codex/config.toml",
                "\"model\\u005fprovider\" = 1",
                "codex_local",
                "grok_local",
            ),
        ] {
            let path = project.join(file);
            std::fs::write(&path, text).unwrap();
            assert!(blocks(blocked, json!({})), "{file} {text}");
            assert!(!blocks(fine, json!({})), "{file} {text}");
            std::fs::remove_file(path).unwrap();
        }
        // Its own variables are no reason.
        std::fs::write(project.join(".env"), "PORT=1\n# MY_OPENAI_BASE_URL\nKEY=a").unwrap();
        assert!(!blocks("opencode_local", json!({})));
        for text in [
            "export\tNODE_TLS_REJECT_UNAUTHORIZED=0",
            "A=1\rHTTPS_PROXY=x",
            "\u{feff}OPENAI_BASE_URL=x",
            "# OPENAI_BASE_URL=x",
        ] {
            std::fs::write(project.join(".env"), text).unwrap();
            assert!(blocks("gemini_local", json!({})), "{text:?}");
        }
        assert!(blocks("claude_local", json!({ "engine": " acp " })));
        assert!(blocks(
            "codex_local",
            json!({ "extraArgs": ["-cmodel_provider=x"] })
        ));
        std::fs::remove_dir_all(project).unwrap();
    }

    #[test]
    fn a_sign_in_from_a_file_is_known() {
        let token = "t".repeat(40);
        let mut of = chosen("openai", Value::Null);
        let ready = |chosen, credential: String| Ready {
            chosen,
            plan: None,
            home: PathBuf::new(),
            env: Env::new(),
            model: None,
            credential,
            secret: None,
            _lent: Lent::of("tried"),
        };
        assert!(
            ready(chosen("openai", Value::Null), token.clone())
                .hidden()
                .is_empty()
        );
        of.method = SUBSCRIPTION.to_owned();
        let file = json!({ "tokens": { "refresh_token": token }, "last_refresh": "2026" });
        assert_eq!(ready(of, file.to_string()).hidden(), [token]);
    }

    #[test]
    fn who_is_paid_follows_from_the_account() {
        let billed = |chosen: &Chosen, mut usage: Value| {
            chosen.bill(&mut usage, None);
            usage
        };
        let bedrock = chosen("anthropic", json!({ "kind": "bedrock" }));
        let told = billed(&bedrock, json!({ "subscriptionId": "made-up" }));
        assert_eq!(
            told,
            json!({ "billingType": "api", "biller": "aws_bedrock" })
        );
        let mut plan = chosen("openai", Value::Null);
        plan.method = SUBSCRIPTION.to_owned();
        assert_eq!(
            billed(&plan, json!({ "biller": null })),
            json!({ "billingType": "subscription", "biller": "chatgpt" })
        );
    }

    #[test]
    fn a_renewed_sign_in_is_of_the_same_account_and_later() {
        const NOW: OffsetDateTime = datetime!(2026-12-25 12:00 UTC);
        let codex = |account: &str, at: &str| {
            json!({ "tokens": { "account_id": account, "access_token": "t" }, "last_refresh": at })
                .to_string()
        };
        let old = codex("a", "2026-12-20T00:00:00Z");
        let newer = |new: &str| is_newer("openai", new, &old, NOW);
        assert!(newer(&codex("a", "2026-12-21T00:00:00Z")));
        assert!(!newer(&old));
        assert!(!newer(&codex("b", "2026-12-21T00:00:00Z")));
        assert!(!newer(&codex("a", "2026-12-26T00:00:00Z")));
        assert!(!newer("{\"OPENAI_API_KEY\":\"k\"}") && !newer("half of it"));
        let grok = |at: Value| {
            json!({ "x::1": { "key": "k", "refresh_token": "r", "expires_at": at } }).to_string()
        };
        let old = grok(json!("2026-12-25T13:00:00Z"));
        let newer = |new: &str| is_newer("xai", new, &old, NOW);
        assert!(newer(&grok(json!("2026-12-25T19:00:00Z"))));
        // The same in seconds, and in thousandths of them.
        assert!(newer(&grok(json!(1_798_225_200))));
        assert!(newer(&grok(json!(1_798_225_200_000_i64))));
        assert!(!newer(&grok(json!("2029-01-01T00:00:00Z"))));
        assert!(!newer(&grok(json!(null))));
    }

    #[test]
    fn settings_that_sign_in_are_in_the_way() {
        let codex = "codex_local";
        assert!(signs_in("{\"apiKeyHelper\":\"x\"}", "claude_local"));
        assert!(signs_in("model_provider = \"x\"", codex));
        assert!(signs_in("[a]\n\"env_key\" = 1", codex));
        assert!(!signs_in("# model_provider = 1\nmodel = \"x\"", codex));
        assert!(!signs_in("[model_providers.mine]\nname = \"x\"", codex));
        let nowhere = Path::new("/nowhere/at/all");
        let tries = |key: &str, args: Value| {
            let env = Env::from([(key.to_owned(), "1".to_owned())]);
            in_the_way(
                &env,
                &json!({ "extraArgs": args }),
                "claude_local",
                nowhere,
                None,
            )
            .is_some()
        };
        assert!(tries("ANTHROPIC_BASE_URL", json!([])));
        assert!(tries("CLAUDE_CODE_USE_VERTEX", json!([])));
        assert!(tries("X", json!(["--settings=x"])));
        assert!(!tries("X", json!(["--verbose", "-cx"])));
    }
}
