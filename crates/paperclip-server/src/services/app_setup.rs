//! What an app asks for when somebody connects it, and what of that goes where
//! (P128, plan `docs/plans/parity/p128-connect-apps.md`; TS
//! `connection-methods.ts`, `remote-url-credentials.ts`, `mcp-remote-headers.ts`).

use std::collections::BTreeSet;

use axum::http::{HeaderName, StatusCode};
use regex::Regex;
use serde_json::{Map, Value, json};

use crate::error::ApiError;
use crate::routes_tool_gallery::{find_gallery_app, resolve_method};
use crate::routes_tool_onboarding::ResolvedField;

/// A key that is part of an address is saved with the whole of it, under this.
pub(crate) const REMOTE_URL: &str = "remote.url";
const APP_KEY: &str = "credentials.authorization";
const LONGEST_HEADER_NAME: usize = 128;
const LONGEST_HEADER_VALUE: usize = 8192;
/// They belong to the way a request is sent, or carry what a browser knows.
const FORBIDDEN_HEADERS: [&str; 20] = [
    "connection",
    "content-length",
    "cookie",
    "cookie2",
    "expect",
    "host",
    "keep-alive",
    "proxy-authenticate",
    "proxy-authorization",
    "proxy-connection",
    "set-cookie",
    "set-cookie2",
    "te",
    "trailer",
    "transfer-encoding",
    "upgrade",
    "via",
    "accept",
    "content-type",
    "mcp-session-id",
];

fn refused(why: &str) -> ApiError {
    ApiError::bad_request(why.to_owned())
}

/// The settings that somebody chose for an app, and where they lead.
#[derive(Debug, Default, PartialEq)]
pub(crate) struct Chosen {
    pub values: Map<String, Value>,
    pub url: Option<String>,
    pub headers: Vec<(String, String)>,
}

/// Looks at the settings for a method of an app (TS
/// `normalizeConnectionMethodConfig`).
pub(crate) fn choose(method: &Value, given: &Map<String, Value>) -> Result<Chosen, ApiError> {
    let of = |name: &str| method[name].as_array().cloned().unwrap_or_default();
    let fields: Vec<Value> = [of("tenantFields"), of("extensionFields")].concat();
    let is_known = |name: &str| fields.iter().any(|field| field["key"] == name);
    if let Some(name) = given.keys().find(|name| !is_known(name)) {
        return Err(refused(&format!("Unknown connection setting: {name}")));
    }
    let mut values = Map::new();
    for field in &fields {
        if let Some(value) = value_of(field, given)? {
            values.insert(field["key"].as_str().unwrap_or("").to_owned(), value);
        }
    }
    if let Some(one_of) = method["configRequirements"]["atLeastOneOf"].as_array() {
        let names: Vec<_> = one_of.iter().filter_map(Value::as_str).collect();
        if !names
            .iter()
            .any(|name| values.get(*name).is_some_and(Value::is_string))
        {
            let why = format!("Provide at least one of: {}", names.join(", "));
            return Err(refused(&why));
        }
    }
    let mut url = match address_of(method, &values)? {
        Some(url) if url.scheme() != "https" => {
            return Err(refused("Connection server URL must use HTTPS"));
        }
        url => url,
    };
    let mut headers = Vec::new();
    for field in &fields {
        let goes = &field["transport"];
        let value = values.get(field["key"].as_str().unwrap_or(""));
        let (Some(name), Some(value)) = (goes["name"].as_str(), value) else {
            continue;
        };
        if *value == json!(false) && goes["omitFalse"] == true {
            continue;
        }
        let text = value
            .as_str()
            .map_or_else(|| value.to_string(), str::to_owned);
        if goes["location"] == "query" {
            if let Some(url) = &mut url {
                set_query(url, name, &text);
            }
            continue;
        }
        check_header(name, &text)?;
        headers.push((name.to_owned(), text));
    }
    Ok(Chosen {
        values,
        url: url.map(String::from),
        headers,
    })
}

fn value_of(field: &Value, given: &Map<String, Value>) -> Result<Option<Value>, ApiError> {
    let name = field["key"].as_str().unwrap_or("");
    let label = field["label"].as_str().unwrap_or(name);
    let raw = given.get(name).filter(|value| !value.is_null());
    let raw = raw.or(Some(&field["defaultValue"]).filter(|value| !value.is_null()));
    if field["type"] == "checkbox" {
        return match raw {
            Some(value) if !value.is_boolean() => {
                Err(refused(&format!("{label} must be true or false")))
            }
            value => Ok(value.cloned()),
        };
    }
    let text = match raw {
        None => "",
        Some(Value::String(text)) => text.trim(),
        Some(_) => return Err(refused(&format!("{label} must be text"))),
    };
    let mut text = text.to_owned();
    if field["transport"]["format"] == "csv" {
        let mut seen = BTreeSet::new();
        let parts = text.split(['\n', ',']).map(str::trim);
        let parts: Vec<_> = parts
            .filter(|part| !part.is_empty() && seen.insert(*part))
            .collect();
        text = parts.join(",");
    }
    if text.is_empty() {
        return match field["required"] == true {
            true => Err(refused(&format!("Missing connection setting: {label}"))),
            false => Ok(None),
        };
    }
    let rule = &field["validation"];
    let longest = rule["maxLength"].as_u64().unwrap_or(u64::MAX);
    if text.encode_utf16().count() as u64 > longest {
        let why = format!("{label} must be at most {longest} characters");
        return Err(refused(&why));
    }
    if let Some(pattern) = rule["pattern"].as_str() {
        let pattern = Regex::new(pattern).map_err(|err| ApiError::internal(err.to_string()))?;
        if !pattern.is_match(&text) {
            return Err(refused(&format!("{label} has an invalid value")));
        }
    }
    let options = field["options"].as_array();
    let is_option = options.is_some_and(|all| all.iter().any(|one| one["value"] == text));
    if field["type"] == "select" && !is_option {
        return Err(refused(&format!("{label} has an invalid option")));
    }
    Ok(Some(json!(text)))
}

/// Where the server of an app is, with the settings in it that belong there.
fn address_of(
    method: &Value,
    values: &Map<String, Value>,
) -> Result<Option<reqwest::Url>, ApiError> {
    let defaults = &method["defaults"];
    let Some(template) = defaults["serverUrlTemplate"].as_str() else {
        let Some(url) = defaults["serverUrl"].as_str() else {
            return Ok(None);
        };
        let url = reqwest::Url::parse(url);
        return url
            .map(Some)
            .map_err(|err| ApiError::internal(err.to_string()));
    };
    let missing = || refused("Missing or invalid connection settings for the server URL");
    let mut url = String::new();
    let mut rest = template;
    while let Some((before, after)) = rest.split_once('{') {
        let (name, after) = after.split_once('}').ok_or_else(missing)?;
        let value = values
            .get(name)
            .and_then(Value::as_str)
            .ok_or_else(missing)?;
        url.push_str(before);
        url.push_str(&crate::routes_tool_gallery::urlencoding_component(value));
        rest = after;
    }
    url.push_str(rest);
    reqwest::Url::parse(&url).map(Some).map_err(|_| missing())
}

fn set_query(url: &mut reqwest::Url, name: &str, value: &str) {
    let others = url.query_pairs().filter(|(key, _)| key != name);
    let others: Vec<_> = others
        .map(|(key, value)| (key.into_owned(), value.into_owned()))
        .collect();
    let mut all = url.query_pairs_mut();
    all.clear().extend_pairs(others).append_pair(name, value);
}

/// The headers that a connected app always gets: what was chosen for it. What
/// signs us in is not among them.
pub(crate) fn headers_of(config: &Value) -> Vec<(String, String)> {
    let mut headers = Vec::new();
    let source = config["sourceTemplateKey"].as_str();
    if let Some(app) = source.and_then(find_gallery_app)
        && let Some(method) = resolve_method(&app, config["connectionMethodKey"].as_str())
    {
        let given = config["methodConfig"]
            .as_object()
            .cloned()
            .unwrap_or_default();
        // An older connection can lack a setting that is asked for by now.
        if let Ok(chosen) = choose(method, &given) {
            headers = chosen.headers;
        }
    }
    if source == Some("github") {
        // GitHub leaves its Actions out else.
        headers.push(("x-mcp-toolsets".to_owned(), "default,actions".to_owned()));
    }
    headers
}

/// The input of a tool with what its app always wants in it.
pub(crate) fn with_defaults(config: &Value, input: &Value) -> Value {
    let app = config["sourceTemplateKey"]
        .as_str()
        .and_then(find_gallery_app);
    let method = app
        .as_ref()
        .and_then(|app| resolve_method(app, config["connectionMethodKey"].as_str()));
    let always = method.map(|method| &method["defaults"]["toolArgumentDefaults"]);
    match always.filter(|always| always.is_object()) {
        Some(always) => merged(input, always),
        None => input.clone(),
    }
}

fn merged(given: &Value, always: &Value) -> Value {
    let Some(always) = always.as_object() else {
        return always.clone();
    };
    let mut all = given.as_object().cloned().unwrap_or_default();
    for (name, value) in always {
        let before = all.get(name).cloned().unwrap_or(Value::Null);
        all.insert(name.clone(), merged(&before, value));
    }
    Value::Object(all)
}

/// What signs in to a server that somebody only gave the address of: a key, or
/// headers of their own (TS `linkCredentialFields`).
pub(crate) fn link_fields<'a>(
    paths: impl Iterator<Item = &'a str>,
) -> Result<Vec<ResolvedField>, ApiError> {
    let mut fields = Vec::new();
    for path in paths.collect::<BTreeSet<_>>() {
        let (name, prefix) = match path.strip_prefix("headers.").map(str::trim) {
            Some(name) => (name, Value::Null),
            None if path == APP_KEY => ("Authorization", json!("Bearer ")),
            None => continue,
        };
        check_header(name, "")?;
        fields.push(ResolvedField {
            label: match path == APP_KEY {
                true => "App key".to_owned(),
                false => name.to_owned(),
            },
            config_path: path.to_owned(),
            required: path != APP_KEY,
            placement: Some("header".to_owned()),
            key: Some(name.to_owned()),
            prefix: Some(prefix),
        });
    }
    Ok(fields)
}

/// Whether a header may be sent to a server (TS `checkMcpRemoteHeaderName`).
pub(crate) fn check_header(name: &str, value: &str) -> Result<(), ApiError> {
    let lower = name.to_ascii_lowercase();
    let short: String = name.chars().take(LONGEST_HEADER_NAME).collect();
    let starts = ["proxy-", "sec-", "http2-", "mcp-"];
    let why = if name.is_empty() {
        "Header names cannot be blank.".to_owned()
    } else if name.len() > LONGEST_HEADER_NAME {
        format!("Header name \"{short}\" is too long.")
    } else if HeaderName::from_bytes(name.as_bytes()).is_err() {
        format!("\"{short}\" is not a valid header name. Use letters, digits, and dashes.")
    } else if FORBIDDEN_HEADERS.contains(&lower.as_str())
        || starts.iter().any(|start| lower.starts_with(start))
    {
        format!("Paperclip manages the \"{name}\" header and cannot send a custom value for it.")
    } else if value.len() > LONGEST_HEADER_VALUE {
        format!("The value for \"{name}\" is too long.")
    } else if value.chars().any(char::is_control) {
        format!("The value for \"{name}\" contains line breaks or control characters.")
    } else if !value.is_ascii() {
        format!("The value for \"{name}\" contains characters that a header cannot carry.")
    } else {
        return Ok(());
    };
    Err(ApiError::detailed(
        StatusCode::BAD_REQUEST,
        why,
        "mcp_header_rejected",
        json!({ "code": "mcp_header_rejected", "headerName": short }),
    ))
}

/// What agents are told about an app at first.
pub(crate) fn instructions_of(app: &Value) -> Option<Value> {
    let told = app["agentInstructions"].as_object()?;
    Some(json!({
        "enabled": true,
        "text": told["text"],
        "template": { "id": told["id"], "version": told["version"] },
    }))
}

/// Whether new tools of an app wait until somebody looked at them (TS
/// `connectorToolPolicy`).
pub(crate) fn holds_back(app: &Value) -> bool {
    const REVIEWED: [&str; 4] = ["braintrust", "enterpret", "okara", "railway"];
    app["reviewedTools"]["quarantineNewEntries"] == true
        || app["slug"]
            .as_str()
            .is_some_and(|slug| REVIEWED.contains(&slug))
}

/// An address without what is secret in it, and all of it if anything is.
pub(crate) fn split_address(address: &str) -> Result<(String, Option<String>), ApiError> {
    let address = address.trim();
    let public = crate::routes_tool_composio::public_url_of(address);
    let public = public.ok_or_else(|| refused("This is not an address of a server"))?;
    let whole = reqwest::Url::parse(address).map(String::from);
    let is_secret = whole.is_ok_and(|whole| whole != public);
    Ok((public, is_secret.then(|| address.to_owned())))
}

/// Whether an address belongs to an app.
pub(crate) fn is_of_app(app: &Value, link: &str) -> bool {
    let Ok(link) = reqwest::Url::parse(link.trim()) else {
        return false;
    };
    let patterns = app["urlPatterns"].as_array().into_iter().flatten();
    patterns.filter_map(Value::as_str).any(|pattern| {
        let pattern = regex::escape(pattern).replace("\\*", ".*");
        Regex::new(&format!("(?i)^{pattern}$")).is_ok_and(|it| it.is_match(link.as_str()))
    })
}

/// What is suggested when an app is connected (TS `recommendedDefaultsForApp`).
pub(crate) fn suggested(app: Option<&Value>, method: &Value) -> Value {
    let asks_first = match app.and_then(|app| app["slug"].as_str()) {
        Some("enterpret" | "spreadjam" | "okara" | "kitful") => true,
        Some("gmail") => method["capabilityProfile"]["key"] == "archive",
        _ => false,
    };
    let risks = match asks_first {
        true => json!(["write", "destructive"]),
        false => json!([]),
    };
    json!({ "access": "all_agents", "askFirstRiskLevels": risks })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn method_of(app: &str, method: &str) -> Value {
        let app = find_gallery_app(app).unwrap();
        resolve_method(&app, Some(method)).unwrap().clone()
    }

    fn given(values: Value) -> Map<String, Value> {
        values.as_object().unwrap().clone()
    }

    #[test]
    fn settings_go_where_the_app_wants_them() {
        let posthog = method_of("posthog", "mcp-api-key");
        let chosen = given(json!({
            "projectId": " 42 ", "readOnly": true, "features": "flags, errors\nflags",
        }));
        let chosen = choose(&posthog, &chosen).unwrap();
        let project = ("x-posthog-project-id".to_owned(), "42".to_owned());
        assert_eq!(chosen.headers, [project]);
        let url = reqwest::Url::parse(&chosen.url.unwrap()).unwrap();
        let query: Vec<_> = url.query_pairs().into_owned().collect();
        assert!(query.contains(&("readonly".to_owned(), "true".to_owned())));
        assert!(query.contains(&("features".to_owned(), "flags,errors".to_owned())));
        // What is off is not said.
        let chosen = choose(&posthog, &given(json!({ "readOnly": false }))).unwrap();
        assert!(!chosen.url.unwrap().contains("readonly"));
        for wrong in [
            json!({ "projectId": "x" }),
            json!({ "readOnly": "yes" }),
            json!({ "else": "x" }),
            json!({ "mode": "x" }),
        ] {
            assert!(choose(&posthog, &given(wrong.clone())).is_err(), "{wrong}");
        }
    }

    #[test]
    fn an_address_is_made_of_the_settings() {
        let shop = method_of("shopify", "storefront-mcp");
        let chosen = choose(&shop, &given(json!({ "storeDomain": "a.myshopify.com" })));
        let url = chosen.unwrap().url.unwrap();
        assert_eq!(url, "https://a.myshopify.com/api/mcp");
        assert!(choose(&shop, &Map::new()).is_err());
        let evil = json!({ "storeDomain": "evil.test/a.myshopify.com" });
        assert!(choose(&shop, &given(evil)).is_err());
        let ucp = json!({
            "sourceTemplateKey": "shopify", "connectionMethodKey": "ucp-commerce",
        });
        let input = json!({ "q": 1, "meta": { "mine": 2, "ucp-agent": 3 } });
        let input = with_defaults(&ucp, &input);
        assert_eq!(input["q"], 1);
        assert_eq!(input["meta"]["mine"], 2);
        assert!(input["meta"]["ucp-agent"]["profile"].is_string());
    }

    #[test]
    fn headers_of_ones_own_are_looked_at() {
        let paths = ["headers.X-Key", APP_KEY, "credentials.other"];
        let fields = link_fields(paths.into_iter()).unwrap();
        let names: Vec<_> = fields
            .iter()
            .filter_map(|field| field.key.clone())
            .collect();
        assert_eq!(names, ["Authorization", "X-Key"]);
        for name in ["headers.Host", "headers.", "headers.a b", "headers.Sec-X"] {
            assert!(link_fields([name].into_iter()).is_err(), "{name}");
        }
        assert!(check_header("X-Key", "a\r\nb: c").is_err());
        let app = find_gallery_app("zapier").unwrap();
        assert!(is_of_app(&app, "https://mcp.zapier.com/api/x"));
        assert!(!is_of_app(
            &app,
            "https://evil.test/https://mcp.zapier.com/x"
        ));
    }
}
