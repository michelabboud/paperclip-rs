//! Claude managed agents that a company set up at Anthropic (W4-31, W4-07;
//! TS `routes/managed-agent-profiles.ts`). A profile names the agent there
//! and the secret with the API key. What was qualified once stays as it is.

use axum::Json;
use axum::extract::rejection::JsonRejection;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::routing::get;
use paperclip_db::managed_agent_profiles::{BETA_VERSION, NewManagedProfile, SERVICE};
use serde_json::{Map, Value, json};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;
use uuid::Uuid;

use crate::AppState;
use crate::auth::{Actor, sha256_hex};
use crate::error::ApiError;
use crate::routes_issues::board_user_id;
use crate::routes_remote_agent_profiles::{gate, has_credential_shape, name_field, sort_value};

const MODEL: &str = "claude-sonnet-5";
const ENVIRONMENT_POLICY: &str = "limited_no_hosts_no_packages";
const CAPABILITIES: &str = "no_tools_no_mcp_no_skills_no_multiagent";
const DEFAULT_COST_USD: f64 = 1.0;
/// The most that a number of JavaScript holds exactly.
const MOST_CENTS: f64 = 9_007_199_254_740_991.0;

const FIELDS: [&str; 11] = [
    "profileKey",
    "displayName",
    "anthropicAgentId",
    "agentVersion",
    "environmentId",
    "defaultModel",
    "defaultMaxListCostUsd",
    "apiKeySecretId",
    "enabled",
    "retentionAcknowledged",
    "qualification",
];

pub fn routes() -> axum::Router<AppState> {
    axum::Router::new().route(
        "/api/companies/{cid}/managed-agent-profiles",
        get(list).post(save),
    )
}

fn wrong(why: &str) -> ApiError {
    ApiError::validation(why)
}

/// The version of an agent: a whole number, without zeros before it.
fn version_of(value: Option<&Value>) -> Result<String, ApiError> {
    let said = match value {
        Some(Value::String(said)) => said.trim().to_owned(),
        Some(Value::Number(said)) => said.to_string(),
        _ => String::new(),
    };
    if said.is_empty() {
        return Err(wrong("Agent version is required"));
    }
    match said.parse::<i32>() {
        Ok(version) if version > 0 && version.to_string() == said => Ok(said),
        _ => Err(wrong(
            "Agent version must be a canonical positive 32-bit integer",
        )),
    }
}

fn cents_of(value: Option<&Value>) -> Result<i64, ApiError> {
    let wrong = || wrong("Managed Agent default spend ceiling must be positive");
    let dollars = match value {
        None => DEFAULT_COST_USD,
        Some(value) => value.as_f64().ok_or_else(wrong)?,
    };
    let cents = (dollars * 100.0).round();
    if (1.0..=MOST_CENTS).contains(&cents) {
        Ok(cents as i64)
    } else {
        Err(wrong())
    }
}

/// Whether it is attested what the agent there can do. It can say nothing
/// about it as long as it is not used.
fn is_attested(said: &Map<String, Value>, required: bool) -> Result<bool, ApiError> {
    if said.is_empty() {
        return match required {
            true => Err(wrong(
                "Claude Managed qualification attestation is required before enablement",
            )),
            false => Ok(false),
        };
    }
    let keys = [
        "probedAt",
        "betaVersion",
        "environmentPolicy",
        "agentCapabilities",
    ];
    if said.len() != keys.len() || !keys.iter().all(|key| said.contains_key(*key)) {
        return Err(wrong(
            "Claude Managed qualification must contain the exact qualification attestation fields",
        ));
    }
    let probed = said["probedAt"].as_str().filter(|at| {
        [
            "YYYY-MM-DDTHH:MM:SSZ".len(),
            "YYYY-MM-DDTHH:MM:SS.mmmZ".len(),
        ]
        .contains(&at.len())
            && at.as_bytes()[10] == b'T'
            && at.ends_with('Z')
            && OffsetDateTime::parse(at, &Rfc3339).is_ok()
    });
    if probed.is_none() {
        return Err(wrong(
            "qualification.probedAt must be an ISO-8601 UTC timestamp",
        ));
    }
    if said["betaVersion"] != BETA_VERSION
        || said["environmentPolicy"] != ENVIRONMENT_POLICY
        || said["agentCapabilities"] != CAPABILITIES
    {
        return Err(wrong(
            "Claude Managed qualification attestation does not match the qualified profile",
        ));
    }
    Ok(true)
}

fn parse(body: Result<Json<Value>, JsonRejection>) -> Result<NewManagedProfile, ApiError> {
    let body = body.ok().map(|Json(body)| body);
    let Some(Value::Object(body)) = body else {
        return Err(wrong("Managed Agent profile body is required"));
    };
    if body.keys().any(|key| !FIELDS.contains(&key.as_str())) {
        return Err(wrong("Unsupported Managed Agent profile field"));
    }
    let flag = |key: &str| match body.get(key) {
        None => Ok(false),
        Some(Value::Bool(flag)) => Ok(*flag),
        Some(_) => Err(wrong("enabled and retentionAcknowledged must be booleans")),
    };
    let (enabled, retention_acknowledged) = (flag("enabled")?, flag("retentionAcknowledged")?);
    let profile_key = name_field(&body, "profileKey", "Profile key is required")?;
    if Uuid::parse_str(&profile_key).is_ok() {
        return Err(wrong("Profile key must not be UUID-shaped"));
    }
    let display_name = name_field(&body, "displayName", "Display name is required")?;
    let agent = name_field(&body, "anthropicAgentId", "Anthropic Agent ID is required")?;
    let agent_version = version_of(body.get("agentVersion"))?;
    let environment = name_field(
        &body,
        "environmentId",
        "Anthropic Environment ID is required",
    )?;
    if body.get("defaultModel").is_some_and(|model| model != MODEL) {
        return Err(wrong(&format!("Managed Agent model must be {MODEL}")));
    }
    let max_cost_cents = cents_of(body.get("defaultMaxListCostUsd"))?;
    let secret = body.get("apiKeySecretId").and_then(Value::as_str);
    let secret = secret
        .map(str::trim)
        .filter(|secret| !secret.is_empty())
        .ok_or_else(|| wrong("Managed Agent API-key secret ID is required"))?;
    let api_key_secret = Uuid::parse_str(secret)
        .map_err(|_| wrong("Managed Agent API-key secret ID must be a UUID"))?;
    if [&profile_key, &display_name, &agent, &environment]
        .into_iter()
        .any(|value| has_credential_shape(value))
    {
        return Err(wrong(
            "Managed Agent profile must not contain credential-shaped keys or values",
        ));
    }
    if enabled && !retention_acknowledged {
        return Err(wrong(
            "Enabling Managed Agents requires the retention acknowledgement",
        ));
    }
    let qualification = match body.get("qualification") {
        None => Map::new(),
        Some(Value::Object(said)) => said.clone(),
        Some(_) => {
            return Err(wrong("Claude Managed qualification must be an object"));
        }
    };
    let revision = is_attested(&qualification, enabled)?.then(|| {
        let qualified = json!({
            "service": SERVICE,
            "anthropicAgentId": agent,
            "agentVersion": agent_version,
            "environmentId": environment,
            "betaVersion": BETA_VERSION,
            "retentionAcknowledged": retention_acknowledged,
            "qualification": qualification,
        });
        format!("sha256:{}", sha256_hex(&sort_value(&qualified).to_string()))
    });
    Ok(NewManagedProfile {
        profile_key,
        display_name,
        anthropic_agent_id: agent,
        agent_version,
        environment_id: environment,
        default_model: MODEL.to_owned(),
        max_cost_cents,
        api_key_secret,
        enabled,
        retention_acknowledged,
        qualification: Value::Object(qualification),
        revision,
    })
}

async fn list(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let company = gate(&state, &actor, &cid, false).await?;
    let all = state.store.managed_agent_profiles(company).await?;
    Ok(Json(Value::Array(all)))
}

async fn save(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid): Path<String>,
    body: Result<Json<Value>, JsonRejection>,
) -> Result<(StatusCode, Json<Value>), ApiError> {
    let company = gate(&state, &actor, &cid, true).await?;
    let new = parse(body)?;
    let key = new.api_key_secret;
    crate::routes_secrets::check_readable(&state, &actor, company, [key]).await?;
    let by = board_user_id(&actor);
    let saved = state.store.save_managed_agent_profile(company, &new, &by);
    let saved = saved
        .await?
        .ok_or_else(|| wrong("Managed Agent API-key secret reference is invalid"))?;
    Ok((StatusCode::CREATED, Json(saved)))
}

#[cfg(test)]
mod tests {
    use paperclip_db::secret_removal::SecretRemovalError;

    use super::*;
    use crate::routes_summary_slots::tests::{World, id_in, status_of};
    use crate::services::authorization::issue_creator;

    type Saved = Result<Value, ApiError>;

    impl World {
        async fn secret(&self, name: &str) -> Uuid {
            let store = &self.state.store;
            store
                .create_secret(self.company, name, "company", "sealed", None)
                .await
                .unwrap()
        }

        async fn profile(&self, by: &Actor, body: Value) -> Saved {
            let company = Path(self.company.to_string());
            let saved = save(
                State(self.state.clone()),
                by.clone(),
                company,
                Ok(Json(body)),
            );
            saved.await.map(|(_, Json(saved))| saved)
        }

        async fn profiles(&self, by: &Actor) -> Saved {
            let company = Path(self.company.to_string());
            let all = list(State(self.state.clone()), by.clone(), company).await;
            all.map(|Json(all)| all)
        }
    }

    fn body(secret: Uuid) -> Value {
        json!({
            "profileKey": "helper",
            "displayName": "Helper",
            "anthropicAgentId": "agent_01",
            "agentVersion": "3",
            "environmentId": "env_01",
            "apiKeySecretId": secret,
        })
    }

    fn enabled(secret: Uuid) -> Value {
        let mut body = body(secret);
        body["enabled"] = json!(true);
        body["retentionAcknowledged"] = json!(true);
        body["qualification"] = json!({
            "probedAt": "2026-12-01T10:00:00.000Z",
            "betaVersion": BETA_VERSION,
            "environmentPolicy": ENVIRONMENT_POLICY,
            "agentCapabilities": CAPABILITIES,
        });
        body
    }

    #[tokio::test]
    async fn a_profile_is_saved_and_then_qualified() {
        let w = World::new().await;
        let secret = w.secret("KEY").await;
        assert_eq!(w.profiles(&w.ann).await.unwrap(), json!([]));
        let saved = w.profile(&w.ann, body(secret)).await.unwrap();
        assert_eq!(saved["enabled"], false);
        assert_eq!(saved["defaultModel"], MODEL);
        assert_eq!(saved["defaultMaxListCostCents"], 100);
        assert_eq!(saved["qualifiedRevision"], json!(null));
        assert_eq!(id_in(&saved["apiKeySecretId"]), secret);

        let on = w.profile(&w.ann, enabled(secret)).await.unwrap();
        assert_eq!(on["id"], saved["id"]);
        // The same as TS computes.
        assert_eq!(
            on["qualifiedRevision"],
            "sha256:009d023e6b343f4101c10308d0393ec39d17b33bc20b7fe13017af888b5b3806"
        );
        let mut cheaper = enabled(secret);
        cheaper["defaultMaxListCostUsd"] = json!(0.25);
        cheaper["displayName"] = json!("Cheap helper");
        let cheaper = w.profile(&w.ann, cheaper).await.unwrap();
        assert_eq!(cheaper["defaultMaxListCostCents"], 25);
        assert_eq!(cheaper["qualifiedAt"], on["qualifiedAt"]);
        assert_eq!(w.profiles(&w.ben).await.unwrap(), json!([cheaper]));

        let mut newer = enabled(secret);
        newer["agentVersion"] = json!(4);
        assert_eq!(status_of(w.profile(&w.ann, newer.clone()).await), 409);
        assert_eq!(status_of(w.profile(&w.ann, body(secret)).await), 409);
        newer["profileKey"] = json!("helper-4");
        assert!(w.profile(&w.ann, newer).await.is_ok());
        // One key for each version there.
        let mut twice = enabled(secret);
        twice["profileKey"] = json!("twin");
        assert_eq!(status_of(w.profile(&w.ann, twice).await), 409);
    }

    #[tokio::test]
    async fn a_profile_has_to_be_right() {
        let w = World::new().await;
        let secret = w.secret("KEY").await;
        for (key, value) in [
            ("profileKey", json!(" ")),
            ("displayName", json!("my sk-abcdefgh12")),
            ("displayName", json!("github_pat_11ABCDEFG0abcdefgh")),
            ("profileKey", json!(Uuid::now_v7())),
            ("displayName", json!("Bearer abcdefghij")),
            ("agentVersion", json!("03")),
            ("agentVersion", json!("2147483648")),
            ("agentVersion", json!(0)),
            ("environmentId", json!(null)),
            ("defaultModel", json!("other")),
            ("defaultMaxListCostUsd", json!(0)),
            ("defaultMaxListCostUsd", json!("1")),
            ("apiKeySecretId", json!("KEY")),
            ("apiKeySecretId", json!(Uuid::now_v7())),
            ("enabled", json!("yes")),
            ("apiKey", json!("mine")),
            ("retentionAcknowledged", json!(false)),
            ("qualification", json!({})),
            ("qualification", json!({ "probedAt": "now" })),
        ] {
            let mut bad = enabled(secret);
            bad[key] = value.clone();
            let answer = w.profile(&w.ann, bad).await;
            assert_eq!(status_of(answer), 422, "{key}: {value}");
        }
        for (key, value) in [
            ("probedAt", json!("2026-13-01T10:00:00.000Z")),
            ("probedAt", json!("2026-12-01T10:00:00+01:00")),
            ("agentCapabilities", json!("all")),
        ] {
            let mut bad = enabled(secret);
            bad["qualification"][key] = value;
            assert_eq!(status_of(w.profile(&w.ann, bad).await), 422, "{key}");
        }
        assert_eq!(w.profiles(&w.ann).await.unwrap(), json!([]));
    }

    #[tokio::test]
    async fn only_people_of_the_company_see_profiles() {
        let w = World::new().await;
        let secret = w.secret("KEY").await;
        let other = w.state.store.create_company("Other", "OTH").await.unwrap();
        let foreign = w
            .state
            .store
            .create_secret(other.id, "KEY", "company", "sealed", None);
        let foreign = foreign.await.unwrap();
        assert_eq!(status_of(w.profile(&w.ann, body(foreign)).await), 422);
        for (company_id, status) in [(w.company, 403), (other.id, 404)] {
            let agent = Actor::Agent {
                agent_id: w.writer,
                company_id,
                responsible_user_id: String::new(),
                run_id: None,
                relayed_human_user_id: None,
            };
            assert_eq!(status_of(w.profiles(&agent).await), status);
            assert_eq!(status_of(w.profile(&agent, body(secret)).await), status);
        }
        assert_eq!(status_of(w.profiles(&Actor::None).await), 401);
        assert_eq!(status_of(w.profile(&w.viewer(), body(secret)).await), 403);
        // A word that only looks like the beginning of a key.
        let mut plain = body(secret);
        plain["profileKey"] = json!("task-management");
        plain["displayName"] = json!("Risk-assessment helper");
        assert!(w.profile(&w.ann, plain).await.is_ok());
    }

    #[tokio::test]
    async fn the_key_of_a_profile_is_not_deleted() {
        let w = World::new().await;
        let (secret, spare) = (w.secret("KEY").await, w.secret("SPARE").await);
        w.profile(&w.ann, enabled(secret)).await.unwrap();
        let (store, by) = (&w.state.store, issue_creator(&w.ann));
        // Nor when the connection goes that used it as well.
        let ids = [secret.to_string(), spare.to_string()];
        let used = store.secret_ids_referenced_elsewhere(w.company, Uuid::now_v7(), &ids);
        let used = used.await.unwrap();
        assert!(used.contains(&ids[0]) && !used.contains(&ids[1]));
        let kept = store.remove_company_secret(w.company, secret, &[], &by);
        let kept = kept.await.unwrap_err();
        assert!(matches!(kept, SecretRemovalError::ApiKey(name) if name == "Helper"));
        // The key can be another one without qualifying anew.
        w.profile(&w.ann, enabled(spare)).await.unwrap();
        let gone = store.remove_company_secret(w.company, secret, &[], &by);
        assert!(gone.await.is_ok());
    }
}
