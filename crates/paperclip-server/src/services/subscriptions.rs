//! Find out which plans are behind the connections of a company (P73; TS
//! `services/subscription-identity.ts` and `subscription-refresh.ts`).

use std::collections::HashSet;
use std::sync::{Arc, Mutex, PoisonError};

use base64::Engine;
use paperclip_db::AiConnectionRow;
use paperclip_db::subscriptions::{PlanConnection, PlanIdentity};
use serde_json::{Value, json};
use time::Duration;
use tokio::sync::Semaphore;
use uuid::Uuid;

use crate::AppState;
use crate::auth::{Actor, sha256_hex};
use crate::error::ApiError;
use crate::routes_ai_connections::{PlanAccount, open_credential, plan_accounts};
use crate::services::ai_account_probe::{ProbeFailure, claude_profile, probe_usage};

/// A provider is asked about an account at most so often.
const AGAIN_AFTER: Duration = Duration::hours(6);
/// So many providers are asked at once, by everybody together.
const AT_ONCE: usize = 4;
/// So many people can have it looked up at once.
const MOST_LOOKS: usize = 20;
const LONGEST: usize = 200;
const LONGEST_TOKEN: usize = 32_768;

/// Who has plans looked up now.
#[derive(Debug, Clone)]
pub struct PlanLooks {
    now: Arc<Mutex<HashSet<(Uuid, String)>>>,
    asking: Arc<Semaphore>,
}

impl Default for PlanLooks {
    fn default() -> Self {
        Self {
            now: Arc::default(),
            asking: Arc::new(Semaphore::new(AT_ONCE)),
        }
    }
}

/// Looks until this is dropped.
struct Look {
    who: (Uuid, String),
    now: Arc<Mutex<HashSet<(Uuid, String)>>>,
}

impl Drop for Look {
    fn drop(&mut self) {
        let mut now = self.now.lock().unwrap_or_else(PoisonError::into_inner);
        now.remove(&self.who);
    }
}

impl PlanLooks {
    #[cfg(test)]
    pub(crate) fn is_idle(&self) -> bool {
        self.now.lock().unwrap().is_empty()
    }

    /// None when these are looked up already.
    fn begin(&self, who: (Uuid, String)) -> Result<Option<Look>, ApiError> {
        let mut now = self.now.lock().unwrap_or_else(PoisonError::into_inner);
        if now.contains(&who) {
            return Ok(None);
        }
        if now.len() >= MOST_LOOKS {
            return Err(ApiError::too_many_requests(
                "Subscription account checks are busy. Try again shortly.",
            ));
        }
        now.insert(who.clone());
        let now = self.now.clone();
        Ok(Some(Look { who, now }))
    }
}

/// A digest that says nothing of what it is made of, and is another one in each
/// company.
fn digest(company: Uuid, provider: &str, parts: &[&str]) -> String {
    let mut all = vec![company.to_string(), provider.to_owned()];
    all.extend(parts.iter().map(|part| (*part).to_owned()));
    sha256_hex(&json!(all).to_string())
}

fn short(value: &Value) -> Option<&str> {
    let text = value.as_str()?;
    (1..=LONGEST).contains(&text.len()).then_some(text)
}

/// What a token says of itself. It is only worth something once the provider
/// took the token.
fn claims(token: &Value) -> Value {
    let read = || {
        let token = token
            .as_str()
            .filter(|token| token.len() <= LONGEST_TOKEN)?;
        let middle = token.split('.').nth(1)?.trim_end_matches('=');
        let engine = base64::engine::general_purpose::URL_SAFE_NO_PAD;
        serde_json::from_slice(&engine.decode(middle).ok()?).ok()
    };
    read().unwrap_or_default()
}

fn claude_plan(profile: &Value) -> Option<&'static str> {
    let of = &profile["organization"];
    let (kind, tier) = (
        short(&of["organization_type"])?,
        short(&of["rate_limit_tier"]),
    );
    match (kind, tier) {
        ("claude_max", Some("default_claude_max_5x")) => Some("max_5x"),
        ("claude_max", Some("default_claude_max_20x")) => Some("max_20x"),
        ("claude_max", _) => Some("max"),
        ("claude_pro", _) => Some("pro"),
        ("claude_team", _) => Some("team"),
        ("claude_enterprise", _) => Some("enterprise"),
        _ => None,
    }
}

/// Whose plan it is, as the provider says.
pub(crate) async fn identify(
    state: &AppState,
    company: Uuid,
    provider: &str,
    credential: &str,
) -> Result<PlanIdentity, ProbeFailure> {
    let known = |workspace: &str, seat: &str, plan: Option<&str>| PlanIdentity {
        account_key: digest(company, provider, &["account", workspace, seat]),
        is_verified: true,
        plan: plan.map(str::to_owned),
    };
    let reader = &state.ai_account_reader;
    let nothing = ProbeFailure::InvalidResponse;
    if provider == "anthropic" {
        let profile = claude_profile(reader, credential).await?;
        let seat = short(&profile["account"]["uuid"]).ok_or(nothing)?;
        let workspace = short(&profile["organization"]["uuid"]).ok_or(nothing)?;
        return Ok(known(workspace, seat, claude_plan(&profile)));
    }
    let usage = probe_usage(reader, provider, credential).await;
    if usage["status"] != "ok" {
        return Err(nothing);
    }
    let plan = short(&usage["planType"]);
    if provider == "openai" {
        // This very token was taken just now, so what it says is true. What
        // stands beside it can be changed by anybody.
        let auth: Value = serde_json::from_str(credential).unwrap_or_default();
        let of = |nested: &str, flat: &str| match &auth["tokens"][nested] {
            Value::Null => auth[flat].clone(),
            found => found.clone(),
        };
        let token = claims(&of("access_token", "accessToken"));
        let account = &token["https://api.openai.com/auth"];
        let workspace = short(&account["chatgpt_account_id"]);
        let seat = short(&account["chatgpt_user_id"]).or(short(&token["sub"]));
        let chosen = of("account_id", "accountId");
        if let (Some(workspace), Some(seat)) = (workspace, seat)
            && short(&chosen).is_none_or(|chosen| chosen == workspace)
        {
            return Ok(known(workspace, seat, plan));
        }
    }
    Ok(PlanIdentity {
        account_key: String::new(),
        is_verified: false,
        plan: plan.map(str::to_owned),
    })
}

/// What a subscription is found by.
pub(crate) fn plan_connection(
    company: Uuid,
    row: &AiConnectionRow,
    provider: &str,
    credential: &str,
) -> PlanConnection {
    PlanConnection {
        company,
        connection: row.connection_id.clone(),
        grant: row.grant_id.clone(),
        provider: provider.to_owned(),
        credential_key: digest(company, provider, &["credential", credential]),
    }
}

async fn look_at(
    state: &AppState,
    actor: &Actor,
    (company, person): (Uuid, &str),
    of: &PlanAccount,
) -> Result<(), ApiError> {
    let credential = open_credential(state, actor, company, person, &of.row).await?;
    let connection = plan_connection(company, &of.row, &of.provider, &credential);
    let store = &state.store;
    let plan = store.register_plan(&connection, None).await?;
    let asking = state.plan_looks.asking.acquire().await;
    let _asking = asking.map_err(|err| ApiError::internal(err.to_string()))?;
    if !store.claim_plan_check(company, &plan, AGAIN_AFTER).await? {
        return Ok(());
    }
    match identify(state, company, &of.provider, &credential).await {
        Ok(seen) => {
            let saved = store.register_plan(&connection, Some(&seen)).await;
            if saved.is_err() {
                store.plan_check_failed(company, &plan).await?;
            }
            saved?;
        }
        Err(_) => store.plan_check_failed(company, &plan).await?,
    }
    Ok(())
}

/// Look up the plans that this person may work with. It goes on after the
/// answer. Only the person's own ones and those that are shared with them are
/// looked at, also when they look after the company.
pub(crate) fn look_up(
    state: &AppState,
    actor: &Actor,
    company: Uuid,
    person: &str,
) -> Result<(), ApiError> {
    let Some(look) = state.plan_looks.begin((company, person.to_owned()))? else {
        return Ok(());
    };
    // Nothing new is begun before the server is updated.
    let Some(under_way) = state.drain.planned() else {
        return Ok(());
    };
    let (state, actor) = (state.clone(), actor.clone());
    tokio::spawn(async move {
        let _until_done = under_way;
        let person = look.who.1.as_str();
        let accounts = match plan_accounts(&state.store, company, person).await {
            Ok(accounts) => accounts,
            Err(err) => {
                tracing::warn!(%company, ?err, "the plans of a company cannot be looked up");
                return;
            }
        };
        for account in accounts.iter().filter(|account| account.is_connected) {
            if let Err(err) = look_at(&state, &actor, (company, person), account).await {
                let connection = &account.row.connection_id;
                tracing::warn!(%company, %connection, ?err, "a plan cannot be looked up");
            }
        }
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_plan_of_claude_is_told_by_its_limits() {
        let of = |kind: &str, tier: &str| {
            claude_plan(&json!({ "organization": {
                "organization_type": kind, "rate_limit_tier": tier,
            } }))
        };
        assert_eq!(of("claude_max", "default_claude_max_20x"), Some("max_20x"));
        assert_eq!(of("claude_max", "new"), Some("max"));
        assert_eq!(of("claude_pro", ""), Some("pro"));
        assert_eq!(of("api", ""), None);
    }

    #[test]
    fn a_token_says_who_it_is_of() {
        let engine = base64::engine::general_purpose::URL_SAFE_NO_PAD;
        let token = format!("a.{}.b", engine.encode(r#"{"sub":"me"}"#));
        assert_eq!(claims(&json!(token))["sub"], "me");
        for bad in [json!("x"), json!("a.!.b"), json!(null)] {
            assert_eq!(claims(&bad), Value::Null);
        }
    }

    #[test]
    fn only_so_many_look_at_once() {
        let looks = PlanLooks::default();
        let company = Uuid::new_v4();
        let begin = |name: String| looks.begin((company, name));
        let first = begin("0".to_owned()).unwrap();
        assert!(begin("0".to_owned()).unwrap().is_none());
        let _others: Vec<_> = (1..MOST_LOOKS).map(|n| begin(n.to_string())).collect();
        assert!(begin("more".to_owned()).is_err());
        drop(first);
        assert!(begin("more".to_owned()).unwrap().is_some());
    }
}
