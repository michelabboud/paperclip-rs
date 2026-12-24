//! An agent's settings as people see them: what can be a secret is masked,
//! and what comes back masked stands for what is saved (TS
//! `redactAgentAdapterConfig`, `restoreAgentConfigurationRedactions`).

use paperclip_domain::redaction::{REDACTED, redact_value};
use serde_json::{Map, Value, json};

use crate::error::ApiError;

/// It names a secret, and holds none.
fn is_reference(value: &Value) -> bool {
    let kind = value["type"].as_str();
    let named = match kind {
        Some("secret_ref") => value["secretId"].as_str(),
        Some("user_secret_ref") => value["key"].as_str(),
        _ => None,
    };
    named.is_some()
}

/// What a reference says, and nothing somebody put beside it.
fn shown_reference(value: &Value) -> Value {
    const SAYS: [&str; 7] = [
        "type",
        "secretId",
        "key",
        "version",
        "required",
        "allowMissingOverride",
        "projectionClass",
    ];
    let map = value.as_object().into_iter().flatten();
    map.map(|(key, value)| {
        let known = SAYS.contains(&key.as_str());
        let shown = if known {
            value.clone()
        } else {
            json!(REDACTED)
        };
        (key.clone(), shown)
    })
    .collect::<Map<_, _>>()
    .into()
}

fn masked_variable(value: &Value) -> Value {
    match value {
        Value::Null => Value::Null,
        Value::String(_) => json!({ "type": "plain", "value": REDACTED }),
        Value::Object(map) if map.get("type").is_some_and(|kind| kind == "plain") => {
            json!({ "type": "plain", "value": REDACTED })
        }
        reference if is_reference(reference) => shown_reference(reference),
        _ => json!(REDACTED),
    }
}

/// Settings with everything masked that is, or may be, a secret. Of an
/// environment that is every value: only its names and references show.
pub(crate) fn masked(config: &Value) -> Value {
    match config {
        Value::Object(map) => {
            let shown = map.iter().map(|(key, value)| {
                let shown = match value {
                    Value::Object(env) if key == "env" => {
                        let env = env.iter();
                        env.map(|(name, value)| (name.clone(), masked_variable(value)))
                            .collect::<Map<_, _>>()
                            .into()
                    }
                    reference if is_reference(reference) => shown_reference(reference),
                    _ => {
                        let mut alone = redact_value(&json!({ key: value }));
                        let alone = alone[key].take();
                        let whole = alone == REDACTED && !value.is_string();
                        match value {
                            Value::Object(_) | Value::Array(_) if !whole => masked(value),
                            _ => alone,
                        }
                    }
                };
                (key.clone(), shown)
            });
            Value::Object(shown.collect())
        }
        Value::Array(items) => items.iter().map(masked).collect(),
        other => redact_value(other),
    }
}

/// Put back what `sent` holds masked, from what is saved. A mask that is
/// somewhere else than it was shown is refused, so that it neither
/// overwrites a secret nor carries one to another place.
pub(crate) fn unmasked(sent: &Value, saved: &Value) -> Result<Value, ApiError> {
    restore(sent, saved, &masked(saved))
}

fn restore(sent: &Value, saved: &Value, shown: &Value) -> Result<Value, ApiError> {
    if sent == shown {
        return Ok(saved.clone());
    }
    match sent {
        Value::String(text) if text.contains(REDACTED) => Err(ApiError::validation(
            "A redacted value was changed or moved. Keep it unchanged, remove it, or replace the \
             entire value.",
        )),
        Value::Array(items) => {
            let items = items.iter().enumerate();
            items
                .map(|(at, item)| restore(item, &saved[at], &shown[at]))
                .collect()
        }
        Value::Object(map) => {
            let mut whole = Map::new();
            for (key, value) in map {
                whole.insert(key.clone(), restore(value, &saved[key], &shown[key])?);
            }
            Ok(Value::Object(whole))
        }
        other => Ok(other.clone()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn saved() -> Value {
        json!({
            "model": "opus",
            "maxTokens": 5,
            "apiKey": "key-1",
            "url": "https://example.test",
            "headers": { "Authorization": "Bearer abcdefghijkl", "Accept": "text/plain" },
            "token": { "type": "secret_ref", "secretId": "a" },
            "env": {
                "REGION": "eu",
                "PLAIN": { "type": "plain", "value": "words" },
                "GH": { "type": "secret_ref", "secretId": "b", "version": "latest" },
                "OWN": { "type": "user_secret_ref", "key": "gh" },
                "ODD": ["words"],
                "NONE": null,
            },
            "servers": [{ "name": "one", "password": "pass-1" }, "plain"],
        })
    }

    #[test]
    fn settings_show_no_secret() {
        let shown = masked(&saved());
        let hidden = json!({ "type": "plain", "value": REDACTED });
        assert_eq!(
            shown,
            json!({
                "model": "opus",
                "maxTokens": 5,
                "apiKey": REDACTED,
                "url": "https://example.test",
                "headers": { "Authorization": REDACTED, "Accept": "text/plain" },
                "token": { "type": "secret_ref", "secretId": "a" },
                "env": {
                    "REGION": hidden,
                    "PLAIN": hidden,
                    "GH": { "type": "secret_ref", "secretId": "b", "version": "latest" },
                    "OWN": { "type": "user_secret_ref", "key": "gh" },
                    "ODD": REDACTED,
                    "NONE": null,
                },
                "servers": [{ "name": "one", "password": REDACTED }, "plain"],
            })
        );
    }

    #[test]
    fn what_comes_back_masked_is_what_was_saved() {
        let saved = saved();
        assert_eq!(unmasked(&masked(&saved), &saved).unwrap(), saved);
        let mut sent = masked(&saved);
        sent["model"] = json!("sonnet");
        sent["env"]["REGION"] = json!("us");
        sent["env"].as_object_mut().unwrap().remove("PLAIN");
        sent["servers"][0]["name"] = json!("two");
        let mut wanted = saved.clone();
        wanted["model"] = json!("sonnet");
        wanted["env"]["REGION"] = json!("us");
        wanted["env"].as_object_mut().unwrap().remove("PLAIN");
        wanted["servers"][0]["name"] = json!("two");
        assert_eq!(unmasked(&sent, &saved).unwrap(), wanted);
    }

    #[test]
    fn a_mask_does_not_move() {
        let saved = saved();
        let hidden = json!({ "type": "plain", "value": REDACTED });
        for sent in [
            json!({ "model": REDACTED }),
            json!({ "url": format!("https://x/?k={REDACTED}") }),
            json!({ "env": { "OTHER": hidden } }),
            json!({ "servers": ["plain", { "name": "one", "password": REDACTED }] }),
        ] {
            assert!(unmasked(&sent, &saved).is_err(), "{sent}");
        }
        assert!(unmasked(&json!({ "apiKey": REDACTED }), &Value::Null).is_err());
        assert_eq!(unmasked(&json!({}), &saved).unwrap(), json!({}));
        assert_eq!(unmasked(&Value::Null, &Value::Null).unwrap(), Value::Null);
    }
}
