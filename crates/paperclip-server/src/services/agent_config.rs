//! An agent's settings as people see them: what can be a secret is masked,
//! and what comes back masked stands for what is saved (TS
//! `redactAgentAdapterConfig`, `restoreAgentConfigurationRedactions`).
//! Stricter than TS: every header is masked, and a secret in a list stays
//! with its entry.

use paperclip_domain::redaction::{REDACTED, redact_text};
use serde_json::{Map, Value, json};

use crate::error::ApiError;
use crate::routes_core::{
    looks_like_credential_token, parse_plain_secret_binding, parse_user_secret_binding,
};
use crate::routes_portability::{
    ArgvPending, bare_flag_pending, is_credential_header_value, is_credential_key, key_segments,
};

/// Last words of a name whose number is a secret, not a count.
const SECRET_NOUNS: [&str; 8] = [
    "password", "passwd", "passcode", "pwd", "pin", "secret", "token", "key",
];

/// Whether what goes by this name is a secret. The key of a skill is not,
/// nor what an agent is trusted with.
pub(crate) fn is_secret_name(name: &str) -> bool {
    is_credential_key(name) && !matches!(name, "key" | "skillKey" | "authorizationPolicy")
}

fn is_number_secret(name: &str) -> bool {
    let words = key_segments(name);
    let last = words.last().map(String::as_str);
    name != "key" && last.is_some_and(|word| SECRET_NOUNS.contains(&word))
}

/// It names a secret, and holds none.
fn is_reference(value: &Value) -> bool {
    parse_plain_secret_binding(value).is_some() || parse_user_secret_binding(value).is_some()
}

/// What a reference says, and nothing somebody put beside it.
fn shown_reference(value: &Value) -> Value {
    const SAYS: [&str; 8] = [
        "type",
        "secretId",
        "key",
        "version",
        "required",
        "allowMissingOverride",
        "projectionClass",
        "projectionAllowlistKey",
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

/// Every text in it is a secret.
fn hidden(value: &Value) -> Value {
    match value {
        Value::String(text) if text.trim().is_empty() => value.clone(),
        Value::String(_) => json!(REDACTED),
        reference if is_reference(reference) => shown_reference(reference),
        Value::Object(map) => map
            .iter()
            .map(|(key, value)| {
                let shown = match value {
                    Value::Number(_) if is_number_secret(key) => json!(REDACTED),
                    _ => hidden(value),
                };
                (key.clone(), shown)
            })
            .collect::<Map<_, _>>()
            .into(),
        Value::Array(items) => items.iter().map(hidden).collect(),
        other => other.clone(),
    }
}

/// Whether an address carries a login or a secret. The user `git` is what
/// everyone logs in as; `hooks.` hosts have the secret in the path.
fn is_telling_address(text: &str) -> bool {
    let Some((_, rest)) = text.split_once("://") else {
        return false;
    };
    let host = rest.split(['/', '?', '#']).next().unwrap_or_default();
    let login = host.rsplit_once('@').map(|(login, _)| login);
    let mut query = rest.split(['?', '&', '#', ';']).skip(1);
    login.is_some_and(|login| login != "git")
        || (host.starts_with("hooks.") && rest.len() > host.len() + 1)
        || query.any(|pair| {
            pair.split_once('=').is_some_and(|(name, value)| {
                !value.is_empty() && (is_credential_key(name) || looks_like_credential_token(value))
            })
        })
}

/// Whether the word after this flag is a secret: not when it is another
/// flag, a variable to be filled in, or a count.
fn is_secret_after(flag: &str, word: &str) -> bool {
    let count = word.parse::<f64>().is_ok() && !is_number_secret(flag);
    bare_flag_pending(flag) == ArgvPending::CredentialValue
        && !word.starts_with("--")
        && !word.starts_with('$')
        && !count
}

/// Whether this is a header with a secret said in it, not filled in later.
fn is_telling_header(text: &str) -> bool {
    let value = text.split_once(':').map_or("", |(_, value)| value);
    let last = value.split_whitespace().last();
    is_credential_header_value(text) && last.is_some_and(|word| !word.starts_with('$'))
}

/// A text with nothing in it that tells a secret. A command line and an
/// address that do are masked whole.
fn masked_text(text: &str) -> Value {
    let bare = |word: &str| word.trim_matches(['"', '\'']).to_owned();
    let words: Vec<String> = text.split_whitespace().map(bare).collect();
    let word_tells = |word: &String| {
        let last = word.rsplit(['=', ':', ',']).next().unwrap_or(word);
        is_flag_with_secret(word)
            || looks_like_credential_token(word)
            || looks_like_credential_token(last)
            || is_telling_address(word)
    };
    let pair_tells = |at: usize| {
        let (flag, word) = (&words[at], &words[at + 1]);
        let header = bare_flag_pending(flag) == ArgvPending::HeaderValue && {
            // Its value is one word, or two as in `Bearer <secret>`.
            let scheme = words.get(at + 2).is_some_and(|word| {
                ["bearer", "basic", "token"].contains(&word.to_ascii_lowercase().as_str())
            });
            let end = words.len().min(at + 3 + usize::from(scheme));
            is_telling_header(&words[at + 1..end].join(" "))
        };
        header || is_secret_after(flag, word)
    };
    if looks_like_credential_token(text)
        || words.iter().any(word_tells)
        || (1..words.len()).any(|at| pair_tells(at - 1))
    {
        return json!(REDACTED);
    }
    json!(redact_text(text))
}

fn is_flag_with_secret(text: &str) -> bool {
    let flag = text.trim_start().strip_prefix("--");
    flag.and_then(|rest| rest.split_once('='))
        .is_some_and(|(flag, value)| {
            let count = value.parse::<f64>().is_ok() && !is_number_secret(flag);
            !value.is_empty() && !value.starts_with('$') && !count && is_credential_key(flag)
        })
}

/// Settings with everything masked that is, or may be, a secret. Of an
/// environment that is every value: only its names and references show.
pub(crate) fn masked(config: &Value) -> Value {
    match config {
        reference if is_reference(reference) => shown_reference(reference),
        Value::Object(map) => {
            // A pair: `{"name": "GH_TOKEN", "value": ...}`.
            let named = map.get("name").and_then(Value::as_str);
            let secret = named.is_some_and(is_secret_name);
            let shown = map.iter().map(|(key, value)| {
                let shown = match key.as_str() {
                    "value" if secret => hidden(value),
                    _ => masked_field(key, value),
                };
                (key.clone(), shown)
            });
            Value::Object(shown.collect())
        }
        Value::Array(items) => {
            let shown = items.iter().enumerate().map(|(at, item)| {
                let flag = at.checked_sub(1).and_then(|at| items[at].as_str());
                let secret = flag.is_some_and(|flag| match (bare_flag_pending(flag), item) {
                    (ArgvPending::HeaderValue, Value::String(text)) => is_telling_header(text),
                    (ArgvPending::CredentialValue, Value::String(text)) => {
                        is_secret_after(flag, text)
                    }
                    (pending, _) => pending == ArgvPending::CredentialValue,
                });
                if secret { hidden(item) } else { masked(item) }
            });
            shown.collect()
        }
        Value::String(text) => masked_text(text),
        other => other.clone(),
    }
}

fn masked_field(key: &str, value: &Value) -> Value {
    let name = key.to_ascii_lowercase();
    match value {
        Value::Object(env) if name == "env" => env
            .iter()
            .map(|(name, value)| (name.clone(), masked_variable(value)))
            .collect::<Map<_, _>>()
            .into(),
        _ if name == "envvars" || name == "env_vars" || name.ends_with("headers") => hidden(value),
        Value::Number(_) if is_number_secret(key) => json!(REDACTED),
        _ if is_secret_name(key) => hidden(value),
        _ => masked(value),
    }
}

fn has_mask(value: &Value) -> bool {
    match value {
        Value::String(text) => text.contains(REDACTED),
        Value::Array(items) => items.iter().any(has_mask),
        Value::Object(map) => map.values().any(has_mask),
        _ => false,
    }
}

/// Where settings that were shown have something masked.
pub(crate) fn masked_places(shown: &Value) -> Vec<String> {
    fn look(at: &str, value: &Value, found: &mut Vec<String>) {
        match value {
            Value::String(text) if text.contains(REDACTED) => found.push(at.to_owned()),
            Value::Array(items) => {
                for (nth, item) in items.iter().enumerate() {
                    look(&format!("{at}.{nth}"), item, found);
                }
            }
            Value::Object(map) => {
                for (key, item) in map {
                    look(&format!("{at}.{key}"), item, found);
                }
            }
            _ => {}
        }
    }
    let mut found = Vec::new();
    for (key, value) in shown.as_object().into_iter().flatten() {
        look(key, value, &mut found);
    }
    found
}

/// Put back what `sent` holds masked, from what is saved. A mask that is
/// somewhere else than it was shown is refused, so that it neither
/// overwrites a secret nor carries one to another place.
pub(crate) fn unmasked(sent: &Value, saved: &Value) -> Result<Value, ApiError> {
    let whole = restore(sent, saved, &masked(saved))?;
    // Whether something is masked can hang on what stands beside it, such as
    // the name of a pair. Changed, it must not uncover what was hidden.
    if uncovers(sent, &masked(&whole)) {
        return Err(moved());
    }
    Ok(whole)
}

/// Whether a mask in `sent` is none any more in `shown`.
fn uncovers(sent: &Value, shown: &Value) -> bool {
    match sent {
        Value::String(text) => text.contains(REDACTED) && !has_mask(shown),
        Value::Array(items) => {
            (items.iter().enumerate()).any(|(at, item)| uncovers(item, &shown[at]))
        }
        Value::Object(map) => map.iter().any(|(key, item)| uncovers(item, &shown[key])),
        _ => false,
    }
}

fn moved() -> ApiError {
    ApiError::validation(
        "A redacted value was changed or moved. Keep it unchanged, remove it, or replace the \
         entire value.",
    )
}

fn restore(sent: &Value, saved: &Value, shown: &Value) -> Result<Value, ApiError> {
    if sent == shown {
        return Ok(saved.clone());
    }
    match sent {
        Value::String(text) if text.contains(REDACTED) => Err(moved()),
        Value::Array(items) => (0..items.len())
            .map(|at| restore_item(items, at, saved, shown))
            .collect(),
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

/// An entry of a list has no name to find it by. One that holds a mask has
/// to be as it was shown, and there must be no doubt which it was: a text
/// is known by the one before it, as in `--token <secret>`. Those that look
/// the same are taken in their order, while there are as many as before. An
/// entry with a `name` no other one has is known by that, and may change.
fn restore_item(
    items: &[Value],
    at: usize,
    saved: &Value,
    shown: &Value,
) -> Result<Value, ApiError> {
    let item = &items[at];
    if !has_mask(item) {
        return Ok(item.clone());
    }
    let empty = Vec::new();
    let shown = shown.as_array().unwrap_or(&empty);
    let alike = |list: &[Value]| -> Vec<usize> {
        (0..list.len()).filter(|&at| list[at] == *item).collect()
    };
    let (now, was) = (alike(items), alike(shown));
    let before = |list: &[Value], at: usize| at.checked_sub(1).map(|at| list[at].clone());
    let flag = before(items, at);
    let fits = |was: usize| item.is_object() || before(shown, was) == flag;
    if now.len() == was.len()
        && let Some(nth) = now.iter().position(|&now| now == at)
        && fits(was[nth])
    {
        return Ok(saved[was[nth]].clone());
    }
    let named = |list: &[Value]| -> Option<usize> {
        let name = item.get("name")?.as_str()?;
        let mut same = (0..list.len()).filter(|&at| list[at]["name"] == name);
        same.next().filter(|_| same.next().is_none())
    };
    if named(items).is_some()
        && let Some(was) = named(shown)
    {
        return restore(item, &saved[was], &shown[was]);
    }
    let told_by = item.is_object() || flag.as_ref().is_some_and(|flag| !has_mask(flag));
    let mut found = was.into_iter().filter(|&was| told_by && fits(was));
    match (found.next(), found.next()) {
        (Some(only), None) => Ok(saved[only].clone()),
        _ => Err(moved()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECRET: &str = "0193d2a0-0000-7000-8000-000000000001";

    fn saved() -> Value {
        json!({
            "model": "opus",
            "maxTokens": 5,
            "apiKey": "key-1",
            "url": "https://example.test",
            "headers": { "Authorization": "Bearer abcdefghijkl", "Accept": "text/plain" },
            "token": { "type": "secret_ref", "secretId": SECRET },
            "env": {
                "REGION": "eu",
                "PLAIN": { "type": "plain", "value": "words" },
                "GH": { "type": "secret_ref", "secretId": SECRET, "version": "latest" },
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
                "headers": { "Authorization": REDACTED, "Accept": REDACTED },
                "token": { "type": "secret_ref", "secretId": SECRET },
                "env": {
                    "REGION": hidden,
                    "PLAIN": hidden,
                    "GH": { "type": "secret_ref", "secretId": SECRET, "version": "latest" },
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
        sent["servers"].as_array_mut().unwrap().remove(1);
        let mut wanted = saved.clone();
        wanted["model"] = json!("sonnet");
        wanted["env"]["REGION"] = json!("us");
        wanted["env"].as_object_mut().unwrap().remove("PLAIN");
        wanted["servers"].as_array_mut().unwrap().remove(1);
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
            json!({ "servers": [{ "name": "two", "password": REDACTED }] }),
        ] {
            assert!(unmasked(&sent, &saved).is_err(), "{sent}");
        }
        assert!(unmasked(&json!({ "apiKey": REDACTED }), &Value::Null).is_err());
        assert_eq!(unmasked(&json!({}), &saved).unwrap(), json!({}));
        assert_eq!(unmasked(&Value::Null, &Value::Null).unwrap(), Value::Null);
    }

    #[test]
    fn a_secret_in_a_list_stays_with_its_entry() {
        let server = |name: &str, value: &str| json!({ "name": name, "headers": { "Authorization": value } });
        let list = json!([server("a", "one"), server("b", "two")]);
        let (first, second) = (server("a", REDACTED), server("b", REDACTED));
        for (sent, wanted) in [
            (json!([second]), json!([server("b", "two")])),
            (
                json!([second, first]),
                json!([server("b", "two"), server("a", "one")]),
            ),
            (
                json!([server("c", "new"), second]),
                json!([server("c", "new"), server("b", "two")]),
            ),
        ] {
            assert_eq!(unmasked(&sent, &list).unwrap(), wanted);
        }
        assert!(unmasked(&json!([server("c", REDACTED)]), &list).is_err());
        // Two that look the same.
        let twins = json!([server("a", "one"), server("a", "two")]);
        assert_eq!(unmasked(&masked(&twins), &twins).unwrap(), twins);
        assert!(unmasked(&json!([first]), &twins).is_err());

        let args = json!(["run", "--token", "one", "--password", "two"]);
        let shown = json!(["run", "--token", REDACTED, "--password", REDACTED]);
        assert_eq!(masked(&args), shown);
        let sent = json!(["--password", REDACTED, "run", "-v"]);
        assert_eq!(
            unmasked(&sent, &args).unwrap(),
            json!(["--password", "two", "run", "-v"])
        );
        for sent in [
            json!(["--print", REDACTED]),
            json!([REDACTED]),
            json!(["run", REDACTED, "--token", "one"]),
        ] {
            assert!(unmasked(&sent, &args).is_err(), "{sent}");
        }
    }

    #[test]
    fn arguments_that_look_the_same_keep_their_order() {
        let args = json!(["-H", "Authorization: one", "-H", "Cookie: two"]);
        let sent = json!(["-v", "-H", REDACTED, "-H", REDACTED]);
        assert_eq!(
            unmasked(&sent, &args).unwrap(),
            json!(["-v", "-H", "Authorization: one", "-H", "Cookie: two"])
        );
        assert!(unmasked(&json!(["-H", REDACTED]), &args).is_err());
        let args = json!(["--api-key=one", "--token=two"]);
        assert_eq!(masked(&args), json!([REDACTED, REDACTED]));
        assert!(unmasked(&json!([REDACTED]), &args).is_err());
        let args = json!(["--token", "one", "--password", "two"]);
        let sent = json!(["--password", REDACTED, "--token", REDACTED]);
        assert_eq!(
            unmasked(&sent, &args).unwrap(),
            json!(["--password", "two", "--token", "one"])
        );
    }

    #[test]
    fn every_secret_the_server_keeps_is_masked() {
        for name in crate::routes_core::ADAPTER_CONFIG_CREDENTIAL_ALLOWLIST
            .iter()
            .chain(&[
                "devicePrivateKeyPem",
                "privateKey",
                "connectionString",
                "jwt",
                "bearer",
                "X-Auth",
                "accessKey",
                "masterKey",
                "encryptionKey",
                "signingKey",
            ])
        {
            let shown = masked(&json!({ *name: "some words" }));
            assert_eq!(shown[*name], REDACTED, "{name}");
        }
        let token = "ghp_abcdefghijklmnopqrstuvwxyz0123456789";
        for config in [
            json!({ "envVars": { "DATABASE_URL": "words" } }),
            json!({ "url": "https://host/run?token=words" }),
            json!({ "url": "postgres://me:words@host/db" }),
            json!({ "command": "tool --api-key words" }),
            json!({ "command": "tool --api-key=words" }),
            json!({ "args": ["-H", "Authorization: words"] }),
            json!({ "note": format!("words {token}") }),
            json!({ "password": { "current": "words" } }),
            json!({ "command": "curl -H 'Authorization: Bearer words' https://host" }),
            json!({ "list": [{ "name": "GH_TOKEN", "value": "words" }] }),
            json!({ "url": "https://hooks.host.test/services/words" }),
            json!({ "pem": "-----BEGIN RSA PRIVATE KEY-----\nwords" }),
        ] {
            let shown = masked(&config).to_string();
            assert!(!shown.contains("words"), "{shown}");
        }
        assert_eq!(masked(&json!({ "password": 12_345 }))["password"], REDACTED);
        // These are none.
        let plain = json!({
            "maxTokens": 5,
            "tokenLimit": 5,
            "sessionCompaction": { "enabled": true, "maxRuns": 3 },
            "url": "https://host/run?page=2",
            "command": "tool --max-tokens 4000 --no-auth --verbose --token $TOKEN",
            "args": ["--max-tokens", "4000", "-H", "Authorization: Basic $KEY"],
            "repository": "ssh://git@github.com/team/app",
            "paperclipSkillSync": { "desiredSkills": [{ "key": "review", "versionId": null }] },
        });
        assert_eq!(masked(&plain), plain);
    }

    #[test]
    fn a_named_entry_can_change_around_its_masks() {
        let saved = json!([
            { "name": "web", "port": 1, "env": { "REGION": "eu" } },
            { "name": "db", "env": { "REGION": "us" } },
        ]);
        let mut sent = masked(&saved);
        sent[0]["port"] = json!(2);
        sent.as_array_mut().unwrap().swap(0, 1);
        let mut whole = saved.clone();
        whole[0]["port"] = json!(2);
        whole.as_array_mut().unwrap().swap(0, 1);
        assert_eq!(unmasked(&sent, &saved).unwrap(), whole);
        // Two of one name are not told apart once they change.
        let twice = json!([saved[0], { "name": "web", "env": { "REGION": "us" } }]);
        let mut sent = masked(&twice);
        sent[0]["port"] = json!(2);
        assert!(unmasked(&sent, &twice).is_err());
    }

    #[test]
    fn a_new_name_does_not_uncover_a_value() {
        let saved = json!({ "name": "NPM_TOKEN", "value": "words" });
        let shown = masked(&saved);
        assert_eq!(shown["value"], REDACTED);
        assert_eq!(unmasked(&shown, &saved).unwrap(), saved);
        for (saved, mut sent) in [
            (saved.clone(), shown.clone()),
            (json!([saved]), json!([shown])),
        ] {
            let pair = if sent.is_array() {
                &mut sent[0]
            } else {
                &mut sent
            };
            pair["name"] = json!("note");
            assert!(unmasked(&sent, &saved).is_err());
        }
    }
}
