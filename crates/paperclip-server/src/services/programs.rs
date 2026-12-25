//! Programs that work here from outside (P53; TS `resolveHeadlessActor` in
//! `services/headless-common.ts`): who they are, by which name, and what they
//! may do.

use axum::extract::{FromRef, FromRequestParts};
use axum::http::request::Parts;
use axum::http::{HeaderMap, Method, StatusCode};
use paperclip_db::outside_agents::CompanyCard;
use paperclip_domain::{Agent, AgentStatus};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use super::program_scopes::{Scopes, both};
use super::skill_publish::normalize_agent_url_key;
use crate::AppState;
use crate::auth::{Actor, BoardSource, KeyLimits, actor_of_program};
use crate::error::ApiError;
use crate::routes_issues::board_user_id;

/// The addresses for programs, which are the only ones that a limited key gets
/// to. Each of them asks for a [`Caller`] and says what it does.
const FOR_PROGRAMS: [(Method, &str); 42] = [
    (Method::GET, "/api/whoami"),
    (Method::GET, "/api/companies/resolve-default"),
    (Method::POST, "/api/companies/{}/agents/connect"),
    (Method::PATCH, "/api/companies/{}/agent-identity-policy"),
    (Method::POST, "/api/cli-auth/revoke-current"),
    (Method::GET, "/api/companies/{}/channels"),
    (Method::POST, "/api/companies/{}/channels"),
    (Method::PATCH, "/api/companies/{}/channels"),
    (Method::GET, "/api/companies/{}/channels/members"),
    (Method::POST, "/api/companies/{}/channels/members"),
    (Method::DELETE, "/api/companies/{}/channels/members"),
    (Method::POST, "/api/companies/{}/channels/posts"),
    (Method::GET, "/api/companies/{}/channels/threads"),
    (Method::GET, "/api/companies/{}/events/wait"),
    (Method::GET, "/api/companies/{}/events/stream"),
    (Method::GET, "/api/companies/{}/issues"),
    (Method::GET, "/api/issues/{}"),
    (Method::PATCH, "/api/issues/{}"),
    (Method::POST, "/api/issues/{}/comments"),
    (Method::PATCH, "/api/issues/{}/kv-labels"),
    (Method::POST, "/api/companies/{}/issues/batch"),
    (Method::POST, "/api/companies/{}/tasks/claim"),
    (Method::POST, "/api/issues/{}/claim/renew"),
    (Method::POST, "/api/issues/{}/claim/release"),
    (Method::POST, "/api/issues/{}/claim/complete"),
    (Method::POST, "/api/issues/{}/claim/fail"),
    (Method::POST, "/api/issues/{}/handoff"),
    (Method::POST, "/api/issues/{}/assign"),
    (Method::POST, "/api/issues/{}/cancel"),
    (Method::POST, "/api/issues/{}/reopen"),
    (Method::GET, "/api/issues/{}/dependencies"),
    (Method::POST, "/api/issues/{}/dependencies"),
    (Method::POST, "/api/issues/{}/ask"),
    (Method::POST, "/api/issues/{}/confirm"),
    (Method::POST, "/api/issues/{}/approve"),
    (Method::POST, "/api/issues/{}/reject"),
    (Method::POST, "/api/companies/{}/schedules"),
    (Method::GET, "/api/companies/{}/schedules"),
    (Method::DELETE, "/api/companies/{}/schedules/{}"),
    (Method::GET, "/api/companies/{}/schemas"),
    (Method::POST, "/api/companies/{}/schemas"),
    (Method::GET, "/api/companies/{}/schemas/{}"),
];

pub(crate) fn is_for_programs(method: &Method, path: &str) -> bool {
    FOR_PROGRAMS.iter().any(|(does, shape)| {
        does == method
            && path.split('/').count() == shape.split('/').count()
            && path
                .split('/')
                .zip(shape.split('/'))
                .all(|(part, wanted)| part == wanted || (wanted == "{}" && !part.is_empty()))
    })
}

/// By which names programs may work in a company.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum IdentityPolicy {
    /// By any that no agent has.
    OpenLocalProfiles,
    /// The same, on a server that others reach.
    DelegatedProfiles,
    /// Only as an agent, with its key.
    StrictAgentKeys,
}

impl IdentityPolicy {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::OpenLocalProfiles => "open_local_profiles",
            Self::DelegatedProfiles => "delegated_profiles",
            Self::StrictAgentKeys => "strict_agent_keys",
        }
    }

    pub(crate) fn of(state: &AppState, company: &CompanyCard) -> Self {
        let chosen = company.policy.as_deref();
        let known = [
            Self::OpenLocalProfiles,
            Self::DelegatedProfiles,
            Self::StrictAgentKeys,
        ];
        match known.into_iter().find(|one| Some(one.as_str()) == chosen) {
            Some(policy) => policy,
            None if chosen.is_none() && state.config.is_local_trusted() => Self::OpenLocalProfiles,
            None => Self::StrictAgentKeys,
        }
    }
}

/// Who asks at an address for programs. Unlike `Actor` this also lets a key in
/// that is limited to some of them, so that each address has to say what it
/// does (`Caller::known`).
#[derive(Debug, Clone)]
pub(crate) struct Caller {
    pub(crate) actor: Actor,
    pub(crate) limits: KeyLimits,
    /// The name it says it has.
    pub(crate) profile: Option<String>,
    /// It wants no more than this.
    pub(crate) asks: Option<Scopes>,
    /// Where it found this server.
    pub(crate) base: String,
}

impl<S> FromRequestParts<S> for Caller
where
    S: Send + Sync,
    AppState: FromRef<S>,
{
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, ApiError> {
        let app = AppState::from_ref(state);
        let (actor, limits) = actor_of_program(&app, parts).await?;
        let headers = &parts.headers;
        let asks = said(headers, "x-paperclip-actor-scopes")?
            .map(|text| Scopes::sent(&text).map_err(ApiError::bad_request))
            .transpose()?;
        Ok(Self {
            actor,
            limits,
            profile: said(headers, "x-paperclip-actor-profile")?,
            asks,
            base: base_of(headers),
        })
    }
}

fn said(headers: &HeaderMap, name: &str) -> Result<Option<String>, ApiError> {
    let Some(value) = headers.get(name) else {
        return Ok(None);
    };
    let text = std::str::from_utf8(value.as_bytes())
        .map_err(|_| ApiError::bad_request(format!("The header {name} is not text")))?;
    Ok(Some(text.trim().to_owned()).filter(|text| !text.is_empty()))
}

/// What the program reached, which it is told back. Nothing here trusts it.
fn base_of(headers: &HeaderMap) -> String {
    let first = |name: &str| {
        let text = headers.get(name)?.to_str().ok()?;
        let text = text.split(',').next()?.trim();
        (!text.is_empty()).then(|| text.to_owned())
    };
    let scheme = first("x-forwarded-proto").unwrap_or_else(|| "http".to_owned());
    let host = first("x-forwarded-host").or_else(|| first("host"));
    format!(
        "{scheme}://{}",
        host.unwrap_or_else(|| "127.0.0.1:3100".to_owned())
    )
}

/// A program in one company.
#[derive(Debug, Clone)]
pub(crate) struct Program {
    pub(crate) company: CompanyCard,
    pub(crate) policy: IdentityPolicy,
    pub(crate) kind: &'static str,
    /// The person it works for.
    pub(crate) user: Option<String>,
    pub(crate) agent: Option<(Uuid, String)>,
    /// The name by which it works.
    pub(crate) profile: Option<String>,
    pub(crate) scopes: Option<Scopes>,
}

impl Program {
    /// Whether its key lets it do this.
    pub(crate) fn may(&self, action: &str) -> bool {
        self.scopes.as_ref().is_none_or(|all| all.allows(action))
    }

    /// The same, or why not.
    pub(crate) fn require(&self, action: &str) -> Result<(), ApiError> {
        if self.may(action) {
            return Ok(());
        }
        Err(refuse(
            format!("Caller scopes do not allow action '{action}'"),
            "scope_denied",
            json!({ "action": action }),
        ))
    }

    /// Whether it is not limited to some channels.
    pub(crate) fn is_everywhere(&self) -> bool {
        self.scopes
            .as_ref()
            .is_none_or(|all| all.channels.is_none())
    }

    pub(crate) fn may_use(&self, channel: &str) -> bool {
        (self.scopes.as_ref()).is_none_or(|all| all.allows_channel(channel))
    }

    /// Whether its key is for tasks in this channel, or in none.
    pub(crate) fn reaches(&self, channel: Option<&str>) -> bool {
        channel.map_or_else(|| self.is_everywhere(), |channel| self.may_use(channel))
    }

    /// The same as `may_use`, or why not.
    pub(crate) fn require_channel(&self, channel: &str) -> Result<(), ApiError> {
        if self.may_use(channel) {
            return Ok(());
        }
        Err(refuse(
            format!("Caller scopes do not allow channel '{channel}'"),
            "scope_denied",
            json!({ "channel": channel }),
        ))
    }
}

fn refuse(why: String, code: &str, details: Value) -> ApiError {
    ApiError::detailed(StatusCode::FORBIDDEN, why, code, details)
}

/// Whether somebody calls from a run on a task that not everybody may read.
/// What it files is private then, but what has no place below that task is not.
pub(crate) async fn is_in_private(
    state: &AppState,
    actor: &Actor,
    company: Uuid,
) -> Result<bool, ApiError> {
    let Some(run) = actor.run_id() else {
        return Ok(false);
    };
    let Some(task) = state.store.task_of_run(company, run).await? else {
        return Ok(false);
    };
    Ok(state.store.get_issue(task).await?.visibility != "open")
}

pub(crate) fn scope_denied(why: &str) -> ApiError {
    refuse(why.to_owned(), "scope_denied", json!({}))
}

fn is_named(agent: &Agent, name: &str) -> bool {
    is_name_of(&agent.name, name) || agent.id.to_string() == name.trim().to_lowercase()
}

/// Whether an agent called `theirs` is meant by `name`, which can be as in its
/// address (TS `deriveAgentUrlKey`).
pub(crate) fn is_name_of(theirs: &str, name: &str) -> bool {
    let name = name.trim().to_lowercase();
    theirs.trim().to_lowercase() == name || normalize_agent_url_key(theirs).as_ref() == Some(&name)
}

/// The agent of a company with this name that has not been let go.
pub(crate) async fn agent_named(
    state: &AppState,
    company: Uuid,
    name: &str,
) -> Result<Option<Agent>, ApiError> {
    let all = state.store.list_agents(company).await?;
    Ok(all
        .into_iter()
        .find(|agent| agent.status != AgentStatus::Terminated && is_named(agent, name)))
}

impl Caller {
    /// Somebody who comes without anything that only programs say.
    pub(crate) fn of(actor: Actor) -> Self {
        Self {
            actor,
            limits: KeyLimits::default(),
            profile: None,
            asks: None,
            base: String::new(),
        }
    }

    /// Whether it may do only some of what programs do. Then only the
    /// addresses that know these limits may answer it.
    pub(crate) fn is_limited(&self) -> bool {
        let all = [&self.asks, &self.limits.scopes];
        all.into_iter().flatten().any(Scopes::is_narrow)
    }

    /// Whether it says or is limited to something that only programs are.
    pub(crate) fn is_program(&self) -> bool {
        let limits = &self.limits;
        self.profile.is_some()
            || self.asks.is_some()
            || limits.profile.is_some()
            || limits.scopes.is_some()
    }

    /// Who this is in a company, if it may do this there. None is only to be
    /// told who it is.
    pub(crate) async fn known(
        &self,
        state: &AppState,
        company: Uuid,
        action: Option<&str>,
    ) -> Result<Program, ApiError> {
        self.actor.require_company(company)?;
        let company = state.store.company_card(company).await?;
        let company = company.ok_or_else(ApiError::resource_not_found)?;
        let policy = IdentityPolicy::of(state, &company);
        let program = match &self.actor {
            Actor::Agent {
                agent_id,
                responsible_user_id,
                ..
            } => {
                let agent = state.store.get_agent(*agent_id).await?;
                if let Some(name) = &self.profile
                    && !is_named(&agent, name)
                {
                    return Err(refuse(
                        format!(
                            "Authenticated agent '@{}' cannot impersonate profile '{name}'",
                            agent.name
                        ),
                        "profile_locked",
                        json!({}),
                    ));
                }
                let person = super::authorization::agent_person(responsible_user_id);
                Program {
                    company,
                    policy,
                    kind: "agent",
                    user: person.or_else(|| {
                        (responsible_user_id == "local-board").then(|| responsible_user_id.clone())
                    }),
                    profile: Some(agent.name.clone()),
                    agent: Some((agent.id, agent.name)),
                    scopes: self.asks.clone(),
                }
            }
            actor => {
                let profile = self.profile_in(state, &company, policy).await?;
                let is_local = matches!(
                    actor,
                    Actor::Board {
                        source: BoardSource::LocalImplicit,
                        ..
                    }
                );
                Program {
                    company,
                    policy,
                    kind: if is_local { "local_trusted" } else { "user" },
                    user: Some(board_user_id(actor)),
                    agent: None,
                    profile,
                    scopes: both(self.limits.scopes.clone(), self.asks.clone()),
                }
            }
        };
        if let Some(action) = action {
            program.require(action)?;
        }
        Ok(program)
    }

    /// The name by which a program of a person works. It is not proven, so it
    /// cannot be that of an agent.
    async fn profile_in(
        &self,
        state: &AppState,
        company: &CompanyCard,
        policy: IdentityPolicy,
    ) -> Result<Option<String>, ApiError> {
        let only = self.limits.profile.as_deref().map(str::trim);
        let only = only.filter(|name| !name.is_empty());
        if let (Some(only), Some(name)) = (only, &self.profile)
            && only.to_lowercase() != name.to_lowercase()
        {
            return Err(refuse(
                format!("Board API key is locked to profile '{only}'"),
                "profile_locked",
                json!({}),
            ));
        }
        let Some(name) = only.or(self.profile.as_deref()) else {
            return Ok(None);
        };
        let next = |name: &str| {
            json!([
                format!("paperclipai agent connect {name}"),
                format!("paperclipai agent login --name {name}"),
            ])
        };
        if policy == IdentityPolicy::StrictAgentKeys {
            return Err(refuse(
                format!(
                    "Company policy 'strict_agent_keys' requires a registered agent API key \
                     instead of ephemeral profile '{name}'"
                ),
                "agent_key_required",
                json!({ "next": next(name) }),
            ));
        }
        if let Some(agent) = agent_named(state, company.id, name).await? {
            return Err(ApiError::detailed(
                StatusCode::CONFLICT,
                format!(
                    "Profile '{name}' matches registered agent '@{}'. Use that agent's API key \
                     instead of an unverified profile header.",
                    agent.name
                ),
                "profile_matches_registered_agent",
                json!({ "agentId": agent.id, "agentName": agent.name, "next": next(&agent.name) }),
            ));
        }
        Ok(Some(name.to_owned()))
    }

    /// Refuse a key that is limited to a name or to channels, or that has the
    /// plain list: it cannot make itself anything that is not.
    pub(crate) fn refuse_limited(&self, what: &str) -> Result<(), ApiError> {
        if self.limits.profile.is_some() {
            return Err(refuse(
                format!("Profile-locked credentials cannot {what}"),
                "profile_locked",
                json!({}),
            ));
        }
        let scopes = both(self.limits.scopes.clone(), self.asks.clone());
        if self.limits.has_plain_scopes || scopes.is_some_and(|all| all.channels.is_some()) {
            return Err(scope_denied(&format!("Scoped credentials cannot {what}")));
        }
        Ok(())
    }
}
