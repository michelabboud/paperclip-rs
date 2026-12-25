//! The environment variables of a routine (P10 S5d): the form they are
//! saved in, and their values for a run.

use std::collections::BTreeMap;
use std::sync::Arc;

use paperclip_db::routine_env::{ROUTINE, SecretRefused};
use paperclip_db::{NewSecretAccessEvent, Store};
use paperclip_domain::redaction::{REDACTED, redact_value};
use paperclip_domain::{HeartbeatRun, Issue};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use super::heartbeat::{env_key_skipped, resolve_user_secret_env_for};
use super::secrets::{SecretProvider, record_secret_access_event};
use crate::error::ApiError;
use crate::routes_core::{
    is_env_var_name, looks_like_credential_token, parse_plain_secret_binding,
    parse_user_secret_binding,
};

/// TS has no limits. Every revision of a routine keeps a copy.
const MAX_NAMES: usize = 100;
const MAX_VALUE: usize = 32 * 1024;

/// Names that change how a run's shell or the server's own tools start.
const RESERVED: [&str; 7] = [
    "AGENT_HOME",
    "BASH_ENV",
    "BASHOPTS",
    "SHELLOPTS",
    "PS4",
    "ZDOTDIR",
    "GH_CONFIG_DIR",
];

/// Whether only the server sets this name.
fn reserved(name: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    env_key_skipped(&upper) || upper.starts_with("PAPERCLIP_") || RESERVED.contains(&upper.as_str())
}

/// Bring what was sent into the form it is saved in (TS
/// `normalizeEnvBindingsForPersistence`). Nothing set is no environment.
pub(crate) fn normalize(env: &Value) -> Result<Option<Value>, ApiError> {
    if env.is_null() {
        return Ok(None);
    }
    let sent = env
        .as_object()
        .ok_or_else(|| ApiError::validation("env must be an object"))?;
    if sent.len() > MAX_NAMES {
        return Err(ApiError::validation(format!(
            "env can hold at most {MAX_NAMES} variables"
        )));
    }
    let mut env = Map::new();
    for (name, binding) in sent {
        if looks_like_credential_token(name) {
            return Err(ApiError::validation(
                "Environment variable name looks like a secret or API token. Put the variable \
                 name (for example GH_TOKEN) in Name and store the token in Value as a secret.",
            ));
        }
        if !is_env_var_name(name) {
            return Err(ApiError::validation(format!(
                "Invalid environment variable name: {name}"
            )));
        }
        if reserved(name) {
            return Err(ApiError::validation(format!(
                "{name} is set by the server and cannot be changed"
            )));
        }
        env.insert(name.clone(), normal_binding(name, binding)?);
    }
    Ok((!env.is_empty()).then_some(Value::Object(env)))
}

fn normal_binding(name: &str, binding: &Value) -> Result<Value, ApiError> {
    let invalid = || ApiError::validation(format!("Invalid environment binding for key: {name}"));
    let version = |selector: &str| match selector {
        "latest" => Ok(json!("latest")),
        number => number
            .parse::<i64>()
            .map(Value::from)
            .map_err(|_| invalid()),
    };
    let plain = match (binding, binding["type"].as_str()) {
        (Value::String(value), _) => value,
        (_, Some("plain")) => match &binding["value"] {
            Value::String(value) => value,
            _ => return Err(invalid()),
        },
        (_, Some("secret_ref")) => {
            let named = parse_plain_secret_binding(binding).ok_or_else(invalid)?;
            if named.projection_class.as_deref() == Some("class_3_static_lease") {
                return Err(ApiError::validation(
                    "Class-3 static lease binding is outside the approved allowlist",
                ));
            }
            let mut kept = json!({
                "type": "secret_ref",
                "secretId": named.secret_id,
                "version": version(&named.version_selector)?,
            });
            if let Some(class) = named.projection_class {
                kept["projectionClass"] = json!(class);
            }
            return Ok(kept);
        }
        (_, Some("user_secret_ref")) => {
            let named = parse_user_secret_binding(binding).ok_or_else(invalid)?;
            if named.version_selector != "latest" {
                return Err(ApiError::validation(format!(
                    "{name} can only use the latest version of a person's own secret"
                )));
            }
            return Ok(json!({
                "type": "user_secret_ref",
                "key": named.key,
                "version": "latest",
                "required": named.required,
                "allowMissingOverride": named.allow_missing_override,
            }));
        }
        _ => return Err(invalid()),
    };
    if plain.contains(REDACTED) {
        return Err(ApiError::validation(format!(
            "Refusing to persist redacted placeholder for key: {name}"
        )));
    }
    if plain.len() > MAX_VALUE || plain.contains('\0') {
        return Err(ApiError::validation(format!(
            "The value of {name} is too long or not text"
        )));
    }
    // Everyone who sees the routine sees this (TS refuses it in strict mode).
    // A number or a switch is none, whatever its name (MAX_TOKENS).
    let shown = json!({ name: plain });
    let text = plain.trim();
    let harmless = text.is_empty()
        || matches!(text, "true" | "false")
        || (text.len() <= 9 && text.bytes().all(|byte| byte.is_ascii_digit()));
    if !harmless && (looks_like_credential_token(text) || redact_value(&shown) != shown) {
        return Err(ApiError::validation(format!(
            "{name} looks like a secret. Save it as a company secret and choose that here."
        )));
    }
    Ok(json!({ "type": "plain", "value": plain }))
}

/// The company secrets an environment names.
pub(crate) fn named_secrets(env: &Value) -> Vec<Uuid> {
    let bindings = env.as_object().into_iter().flat_map(Map::values);
    bindings
        .filter(|binding| binding["type"] == "secret_ref")
        .filter_map(|binding| Uuid::parse_str(binding["secretId"].as_str()?).ok())
        .collect()
}

/// Add the environment of the routine that made this run's task, over what
/// the agent has. An error fails the run, and is told to whoever may read
/// it: it names no value.
pub(crate) async fn add_routine_env(
    store: &Store,
    provider: Option<&Arc<dyn SecretProvider>>,
    run: &HeartbeatRun,
    issue: Option<&Issue>,
    responsible: Option<&str>,
    low_trust_allowed: Option<&[Uuid]>,
    out: &mut BTreeMap<String, String>,
) -> Result<(), String> {
    let Some(issue) = issue else {
        return Ok(());
    };
    let found = store.routine_run_env(issue).await;
    let Some(routine) = found.map_err(|_| "The routine's environment could not be read")? else {
        return Ok(());
    };
    let empty = Map::new();
    let env = routine.env.as_object().unwrap_or(&empty);
    for (name, binding) in env.iter().filter(|(name, _)| !reserved(name)) {
        match binding["type"].as_str() {
            Some("plain") => {
                let value = binding["value"].as_str().unwrap_or_default();
                out.insert(name.clone(), value.to_owned());
            }
            Some("secret_ref") => {
                let user = SecretUser {
                    company: run.company_id,
                    agent: run.agent_id,
                    run: Some(run.id),
                    issue: run.issue_id,
                    person: responsible,
                    owner: (ROUTINE, routine.routine_id),
                    allowed: low_trust_allowed,
                };
                let value = company_secret(store, provider, &user, (name, binding)).await?;
                out.insert(name.clone(), value);
            }
            _ => {}
        }
    }
    let own: Map<String, Value> = env
        .iter()
        .filter(|(name, binding)| !reserved(name) && binding["type"] == "user_secret_ref")
        .map(|(name, binding)| (name.clone(), binding.clone()))
        .collect();
    if own.is_empty() {
        return Ok(());
    }
    // Someone else's run does not lend the routine their secrets, nor get
    // those of the routine's person.
    let person = responsible.filter(|person| routine.person.as_deref() == Some(*person));
    resolve_user_secret_env_for(
        store,
        provider,
        run.company_id,
        run.agent_id,
        (ROUTINE, routine.routine_id),
        Some(run.id),
        person,
        low_trust_allowed,
        &Value::Object(own),
        out,
    )
    .await
    .map_err(|why| match person {
        Some(_) => why,
        None => "This routine uses its responsible person's own secrets. They are only for runs \
                 that a schedule or that person started, while the task says what it said then \
                 and nobody else has written under it"
            .to_owned(),
    })
}

/// Who gets a company secret, for what has it among its variables.
pub(crate) struct SecretUser<'a> {
    pub(crate) company: Uuid,
    pub(crate) agent: Uuid,
    pub(crate) run: Option<Uuid>,
    pub(crate) issue: Option<Uuid>,
    pub(crate) person: Option<&'a str>,
    /// Its kind and id.
    pub(crate) owner: (&'a str, Uuid),
    /// The only bindings that a run without trust may use.
    pub(crate) allowed: Option<&'a [Uuid]>,
}

/// The value of a company secret under this name. The error names no value.
pub(crate) async fn company_secret(
    store: &Store,
    provider: Option<&Arc<dyn SecretProvider>>,
    user: &SecretUser<'_>,
    (name, binding): (&str, &Value),
) -> Result<String, String> {
    refuse_shown(name)?;
    let (company_id, owner) = (user.company, user.owner);
    let mut event = NewSecretAccessEvent {
        company_id,
        secret_id: None,
        user_secret_definition_id: None,
        secret_scope: "company".to_owned(),
        version: None,
        provider: "local_encrypted".to_owned(),
        responsible_user_id: user.person.map(str::to_owned),
        credential_owner_user_id: None,
        credential_subject_type: None,
        credential_subject_id: None,
        actor_type: "agent".to_owned(),
        actor_id: Some(user.agent.to_string()),
        consumer_type: owner.0.to_owned(),
        consumer_id: owner.1.to_string(),
        config_path: Some(format!("env.{name}")),
        issue_id: user.issue,
        heartbeat_run_id: user.run,
        plugin_id: None,
        outcome: "failure".to_owned(),
        error_code: None,
    };
    let found = store
        .bound_secret(company_id, owner, name, binding, user.allowed)
        .await;
    let (code, why) = match found {
        Ok(Ok(secret)) => {
            event.secret_id = Some(secret.id);
            event.version = Some(secret.version);
            event.provider = secret.provider;
            let value = provider
                .map(|provider| provider.decrypt(&company_id.to_string(), &secret.ciphertext));
            match value {
                Some(Ok(value)) => {
                    event.outcome = "success".to_owned();
                    record_secret_access_event(store, event).await;
                    return Ok(value);
                }
                Some(Err(_)) => ("provider_error", "could not be decrypted"),
                None => ("provider_unavailable", "cannot be read: no secret provider"),
            }
        }
        Ok(Err(SecretRefused::NotBound)) => (
            "binding_missing",
            match owner.0 {
                ROUTINE => "is not bound to the routine any more. Run the routine again",
                _ => "is not bound to the agent. Save its settings again",
            },
        ),
        Ok(Err(SecretRefused::NotAllowed)) => (
            "binding_not_allowed",
            "may not be used by a run with low trust",
        ),
        Ok(Err(SecretRefused::Missing)) => ("secret_missing", "is deleted or turned off"),
        Ok(Err(SecretRefused::NoSuchVersion)) => (
            "version_missing",
            "no longer has the version that was chosen",
        ),
        Err(_) => ("provider_error", "could not be read"),
    };
    if code != "secret_missing" && event.secret_id.is_none() {
        let id = binding["secretId"].as_str();
        event.secret_id = id.and_then(|id| Uuid::parse_str(id).ok());
    }
    event.error_code = Some(code.to_owned());
    record_secret_access_event(store, event).await;
    Err(format!("The secret for {name} {why}"))
}

/// A secret under a name that is not masked would be seen in the log.
pub(crate) fn refuse_shown(name: &str) -> Result<(), String> {
    match paperclip_adapters::is_shown(name) {
        true => Err(format!(
            "{name} is set by the server and cannot hold a secret"
        )),
        false => Ok(()),
    }
}

/// Add the company secrets among the variables of an agent. An error fails the
/// run, as with those of a routine.
pub(crate) async fn add_agent_secrets(
    store: &Store,
    provider: Option<&Arc<dyn SecretProvider>>,
    user: &SecretUser<'_>,
    env: &Value,
    out: &mut BTreeMap<String, String>,
) -> Result<(), String> {
    for (name, binding) in env.as_object().into_iter().flatten() {
        if binding["type"] == "secret_ref" && !env_key_skipped(name) {
            let value = company_secret(store, provider, user, (name, binding)).await?;
            out.insert(name.clone(), value);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_secret_is_under_a_name_that_is_shown() {
        for name in ["PAPERCLIP_API_URL", "AGENT_HOME", "PAPERCLIP_TASK_ID"] {
            assert!(refuse_shown(name).is_err(), "{name}");
        }
        // An account can set the region itself, but an agent can have it as one.
        for name in ["GH_TOKEN", "AWS_REGION", "ANTHROPIC_MODEL"] {
            assert!(refuse_shown(name).is_ok(), "{name}");
        }
    }

    #[test]
    fn an_environment_is_saved_in_one_form() {
        let secret = Uuid::now_v7();
        let sent = json!({
            "REGION": "eu",
            "MODE": { "type": "plain", "value": "fast", "more": 1 },
            "GH_TOKEN": { "type": "secret_ref", "secretId": secret },
            "OLD_TOKEN": { "type": "secret_ref", "secretId": secret, "version": 2 },
            "MY_TOKEN": { "type": "user_secret_ref", "key": " gh ", "required": false },
        });
        let kept = normalize(&sent).unwrap().unwrap();
        assert_eq!(
            kept,
            json!({
                "REGION": { "type": "plain", "value": "eu" },
                "MODE": { "type": "plain", "value": "fast" },
                "GH_TOKEN": { "type": "secret_ref", "secretId": secret, "version": "latest" },
                "OLD_TOKEN": { "type": "secret_ref", "secretId": secret, "version": 2 },
                "MY_TOKEN": {
                    "type": "user_secret_ref", "key": "gh", "version": "latest",
                    "required": false, "allowMissingOverride": false,
                },
            })
        );
        assert_eq!(normalize(&kept).unwrap(), Some(kept.clone()));
        assert_eq!(named_secrets(&kept), [secret, secret]);
        assert_eq!(normalize(&Value::Null).unwrap(), None);
        assert_eq!(normalize(&json!({})).unwrap(), None);
    }

    #[test]
    fn an_environment_that_would_do_harm_is_refused() {
        let secret = Uuid::now_v7();
        let many: Map<String, Value> = (0..=MAX_NAMES)
            .map(|n| (format!("N{n}"), json!("x")))
            .collect();
        let long = "x".repeat(MAX_VALUE + 1);
        let class = "class_3_static_lease";
        for env in [
            json!([]),
            json!("A=b"),
            Value::Object(many),
            json!({ "1A": "x" }),
            json!({ "A B": "x" }),
            json!({ "": "x" }),
            json!({ "ghp_abcdefghijklmnopqrstuvwxyz0123456789": "x" }),
            json!({ "LD_PRELOAD": "x" }),
            json!({ "ld_preload": "x" }),
            json!({ "Paperclip_Api_Key": "x" }),
            json!({ "BASH_ENV": "x" }),
            json!({ "A": 1 }),
            json!({ "A": null }),
            json!({ "A": { "type": "plain" } }),
            json!({ "A": { "type": "other", "value": "x" } }),
            json!({ "A": { "type": "secret_ref", "secretId": "x" } }),
            json!({ "A": { "type": "secret_ref", "secretId": secret, "version": 0 } }),
            json!({ "A": { "type": "secret_ref", "secretId": secret, "projectionClass": class } }),
            json!({ "A": { "type": "user_secret_ref", "key": "" } }),
            json!({ "A": long }),
            json!({ "A": "a\u{0}b" }),
            json!({ "A": REDACTED }),
            json!({ "GH_TOKEN": "x" }),
            json!({ "HEADER": "Bearer abcdefghijkl" }),
            json!({ "DEPLOY": "ghp_abcdefghijklmnopqrstuvwxyz0123456789" }),
            json!({ "SHELLOPTS": "xtrace" }),
            json!({ "A": { "type": "user_secret_ref", "key": "gh", "version": 2 } }),
        ] {
            assert!(normalize(&env).is_err(), "{env}");
        }
        // These hold no secret.
        for value in ["", "true", "32000"] {
            assert!(normalize(&json!({ "MAX_OUTPUT_TOKENS": value })).is_ok());
        }
    }
}
