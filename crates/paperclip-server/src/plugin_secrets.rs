//! Plugin `secret_ref` config bindings (Phase 10 S5.2).
//!
//! Pure port of upstream `plugin-secrets-handler.ts:43-125`
//! (`parseSecretRefBinding` / `assertSecretRefBinding` /
//! `extractSecretRefBindingsFromConfig`) over
//! `envBindingSecretRefSchema` (`validators/secret.ts:67-73`) and
//! `json-schema-secret-refs.ts` (`collectSecretRefPaths`,
//! `readConfigValueAtPath`, `isUuidSecretRef`). No store access:
//! the config PUT validates company ownership of every extracted
//! secret and then persists refs via the store sync op.

use serde_json::{Value, json};
use uuid::Uuid;

/// `SECRET_PROJECTION_CLASSES` (upstream `constants.ts:955`).
const PROJECTION_CLASSES: [&str; 2] = ["unclassified", "class_3_static_lease"];

/// Requested secret version: `latest` or a positive integer
/// (`secretVersionSelectorSchema`, `validators/secret.ts:12`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VersionSelector {
    Latest,
    Number(i64),
}

impl VersionSelector {
    /// Stored/compared rendering (`String(versionSelector)` upstream):
    /// `"latest"` or the decimal integer.
    pub fn render(self) -> String {
        match self {
            VersionSelector::Latest => "latest".to_owned(),
            VersionSelector::Number(n) => n.to_string(),
        }
    }
}

/// One validated `{type:"secret_ref", ...}` binding object.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SecretRefBinding {
    pub secret_id: Uuid,
    pub version: VersionSelector,
    pub projection_class: Option<String>,
    pub projection_allowlist_key: Option<String>,
}

/// GUID shape (`UUID_RE`, `json-schema-secret-refs.ts`): stricter
/// than `Uuid::parse_str` (no braced/urn forms).
fn is_uuid_secret_ref(text: &str) -> bool {
    let bytes = text.as_bytes();
    if bytes.len() != 36 {
        return false;
    }
    bytes.iter().enumerate().all(|(index, byte)| {
        if matches!(index, 8 | 13 | 18 | 23) {
            *byte == b'-'
        } else {
            byte.is_ascii_hexdigit()
        }
    })
}

/// Parse one `envBindingSecretRefSchema` value; `None` on any
/// mismatch (upstream `parseSecretRefBinding` safeParse). Unknown
/// keys are stripped by the zod object, so they are ignored here.
pub fn parse_secret_ref_binding(value: &Value) -> Option<SecretRefBinding> {
    let record = value.as_object()?;
    if record.get("type").and_then(Value::as_str) != Some("secret_ref") {
        return None;
    }
    let secret_text = record.get("secretId")?.as_str()?.trim();
    if !is_uuid_secret_ref(secret_text) {
        return None;
    }
    let secret_id = Uuid::parse_str(secret_text).ok()?;
    let version = match record.get("version") {
        None | Some(Value::Null) => VersionSelector::Latest,
        Some(Value::String(text)) if text == "latest" => VersionSelector::Latest,
        Some(Value::Number(_)) => {
            let n = record.get("version").and_then(Value::as_i64)?;
            if n <= 0 {
                return None;
            }
            VersionSelector::Number(n)
        }
        Some(_) => return None,
    };
    let projection_class = match record.get("projectionClass") {
        None | Some(Value::Null) => None,
        Some(Value::String(text)) if PROJECTION_CLASSES.contains(&text.as_str()) => {
            Some(text.clone())
        }
        Some(_) => return None,
    };
    let projection_allowlist_key = match record.get("projectionAllowlistKey") {
        None | Some(Value::Null) => None,
        Some(Value::String(text)) => {
            let trimmed = text.trim();
            if trimmed.is_empty() || trimmed.chars().count() > 160 {
                return None;
            }
            Some(trimmed.to_owned())
        }
        Some(_) => return None,
    };
    Some(SecretRefBinding {
        secret_id,
        version,
        projection_class,
        projection_allowlist_key,
    })
}

/// One extracted binding row, in the pinned refs shape the store
/// sync op consumes (Phase 10 S5.1).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginConfigSecretRefBinding {
    pub secret_id: Uuid,
    pub config_path: String,
    pub version_selector: VersionSelector,
    pub required: bool,
    pub label: String,
    pub projection_class: Option<String>,
    pub projection_allowlist_key: Option<String>,
}

impl PluginConfigSecretRefBinding {
    pub fn to_value(&self) -> Value {
        json!({
            "secretId": self.secret_id.to_string(),
            "configPath": self.config_path,
            "versionSelector": self.version_selector.render(),
            "required": self.required,
            "label": self.label,
            "projectionClass": self.projection_class,
            "projectionAllowlistKey": self.projection_allowlist_key,
        })
    }
}

/// `collectSecretRefPaths` (`json-schema-secret-refs.ts`): every
/// dot path whose schema node carries `format: "secret-ref"`,
/// walking `allOf`/`anyOf`/`oneOf` branches at the same prefix and
/// recursing through `properties`. Order-preserving dedup.
pub fn collect_secret_ref_paths(schema: &Value) -> Vec<String> {
    let mut paths: Vec<String> = Vec::new();
    fn walk(node: &Value, prefix: &str, paths: &mut Vec<String>) {
        let Some(record) = node.as_object() else {
            return;
        };
        for keyword in ["allOf", "anyOf", "oneOf"] {
            if let Some(branches) = record.get(keyword).and_then(Value::as_array) {
                for branch in branches {
                    walk(branch, prefix, paths);
                }
            }
        }
        let Some(properties) = record.get("properties").and_then(Value::as_object) else {
            return;
        };
        for (key, property_schema) in properties {
            let path = if prefix.is_empty() {
                key.clone()
            } else {
                format!("{prefix}.{key}")
            };
            if property_schema.get("format").and_then(Value::as_str) == Some("secret-ref")
                && !paths.contains(&path)
            {
                paths.push(path.clone());
            }
            walk(property_schema, &path, paths);
        }
    }
    walk(schema, "", &mut paths);
    paths
}

/// `readConfigValueAtPath`: dot-path lookup over objects (arrays by
/// numeric segment); any non-traversable step yields `None`.
fn read_config_value_at_path<'a>(config: &'a Value, dot_path: &str) -> Option<&'a Value> {
    let mut current = config;
    for segment in dot_path.split('.') {
        current = match current {
            Value::Object(map) => map.get(segment)?,
            Value::Array(items) => items.get(segment.parse::<usize>().ok()?)?,
            _ => return None,
        };
    }
    Some(current)
}

/// `assertSecretRefBinding`: a `secret_ref`-typed record must parse
/// (else loud `Err`); a bare-UUID string is loud only when
/// `reject_legacy_uuid` (schema-declared paths).
fn assert_secret_ref_binding(
    value: &Value,
    path: &str,
    reject_legacy_uuid: bool,
) -> Result<Option<SecretRefBinding>, String> {
    if reject_legacy_uuid
        && let Some(text) = value.as_str()
        && is_uuid_secret_ref(text.trim())
    {
        return Err(format!(
            "Plugin secret ref at {path} must use {{ type: \"secret_ref\", secretId, version? }}"
        ));
    }
    let is_ref_record = value
        .as_object()
        .is_some_and(|record| record.get("type").and_then(Value::as_str) == Some("secret_ref"));
    if !is_ref_record {
        return Ok(None);
    }
    parse_secret_ref_binding(value)
        .map(Some)
        .ok_or_else(|| format!("Invalid secret_ref binding at {path}"))
}

/// Extract every secret binding from plugin config (upstream
/// `extractSecretRefBindingsFromConfig`): schema-declared
/// `secret-ref` paths first (legacy bare UUIDs rejected there),
/// then a whole-config walk; dedup by config path (later wins,
/// position kept — upstream `Map.set` semantics).
pub fn extract_secret_ref_bindings(
    config: &Value,
    schema: Option<&Value>,
) -> Result<Vec<PluginConfigSecretRefBinding>, String> {
    if matches!(
        config,
        Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_)
    ) {
        return Ok(Vec::new());
    }
    let mut refs: Vec<PluginConfigSecretRefBinding> = Vec::new();
    let mut add_ref = |binding: SecretRefBinding, config_path: &str| {
        let row = PluginConfigSecretRefBinding {
            secret_id: binding.secret_id,
            config_path: config_path.to_owned(),
            version_selector: binding.version,
            required: true,
            label: config_path.to_owned(),
            projection_class: binding.projection_class,
            projection_allowlist_key: binding.projection_allowlist_key,
        };
        if let Some(existing) = refs.iter_mut().find(|r| r.config_path == config_path) {
            *existing = row;
        } else {
            refs.push(row);
        }
    };

    if let Some(schema) = schema {
        for dot_path in collect_secret_ref_paths(schema) {
            let Some(current) = read_config_value_at_path(config, &dot_path) else {
                continue;
            };
            if let Some(binding) = assert_secret_ref_binding(current, &dot_path, true)? {
                add_ref(binding, &dot_path);
            }
        }
    }

    fn walk(
        value: &Value,
        path: &str,
        refs: &mut Vec<PluginConfigSecretRefBinding>,
    ) -> Result<(), String> {
        let display_path = if path.is_empty() { "$" } else { path };
        if let Some(binding) = assert_secret_ref_binding(value, display_path, false)? {
            let row = PluginConfigSecretRefBinding {
                secret_id: binding.secret_id,
                config_path: display_path.to_owned(),
                version_selector: binding.version,
                required: true,
                label: display_path.to_owned(),
                projection_class: binding.projection_class,
                projection_allowlist_key: binding.projection_allowlist_key,
            };
            if let Some(existing) = refs.iter_mut().find(|r| r.config_path == display_path) {
                *existing = row;
            } else {
                refs.push(row);
            }
            return Ok(());
        }
        match value {
            Value::Array(items) => {
                for (index, item) in items.iter().enumerate() {
                    let child = if path.is_empty() {
                        index.to_string()
                    } else {
                        format!("{path}.{index}")
                    };
                    walk(item, &child, refs)?;
                }
            }
            Value::Object(map) => {
                for (key, child) in map {
                    let child_path = if path.is_empty() {
                        key.clone()
                    } else {
                        format!("{path}.{key}")
                    };
                    walk(child, &child_path, refs)?;
                }
            }
            _ => {}
        }
        Ok(())
    }
    walk(config, "", &mut refs)?;
    Ok(refs)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECRET_A: &str = "11111111-2222-4333-8444-555555555555";
    const SECRET_B: &str = "22222222-3333-4444-8555-666666666666";

    fn secret_ref(secret_id: &str) -> Value {
        json!({ "type": "secret_ref", "secretId": secret_id })
    }

    #[test]
    fn parse_binding_versions_and_projection() {
        let latest = parse_secret_ref_binding(&secret_ref(SECRET_A)).expect("latest");
        assert_eq!(latest.version, VersionSelector::Latest);
        assert_eq!(latest.version.render(), "latest");
        let numeric = parse_secret_ref_binding(
            &json!({ "type": "secret_ref", "secretId": SECRET_A, "version": 3 }),
        )
        .expect("numeric");
        assert_eq!(numeric.version, VersionSelector::Number(3));
        assert_eq!(numeric.version.render(), "3");
        // Unknown keys stripped (zod default), allowlist trimmed.
        let projected = parse_secret_ref_binding(&json!({
            "type": "secret_ref", "secretId": SECRET_A, "version": null,
            "projectionClass": "class_3_static_lease",
            "projectionAllowlistKey": "  slack.bot_token  ",
            "extra": true,
        }))
        .expect("projected");
        assert_eq!(
            projected.projection_class.as_deref(),
            Some("class_3_static_lease")
        );
        assert_eq!(
            projected.projection_allowlist_key.as_deref(),
            Some("slack.bot_token")
        );
    }

    #[test]
    fn parse_binding_rejects_malformed() {
        for value in [
            secret_ref("not-a-uuid"),
            json!({ "type": "secret_ref", "secretId": SECRET_A, "version": 0 }),
            json!({ "type": "secret_ref", "secretId": SECRET_A, "version": -1 }),
            json!({ "type": "secret_ref", "secretId": SECRET_A, "version": "3" }),
            json!({ "type": "secret_ref", "secretId": SECRET_A, "projectionClass": "nope" }),
            json!({ "type": "secret_ref", "secretId": SECRET_A, "projectionAllowlistKey": "  " }),
            json!({ "type": "other", "secretId": SECRET_A }),
            json!(SECRET_A),
            Value::Null,
        ] {
            assert_eq!(parse_secret_ref_binding(&value), None, "{value}");
        }
    }

    #[test]
    fn extract_walks_nested_and_arrays() {
        let config = json!({
            "apiKey": secret_ref(SECRET_A),
            "nested": { "items": [1, { "token": secret_ref(SECRET_B) }] },
            "plain": "hello",
        });
        let refs = extract_secret_ref_bindings(&config, None).expect("extract");
        let paths: Vec<&str> = refs.iter().map(|r| r.config_path.as_str()).collect();
        assert_eq!(paths, ["apiKey", "nested.items.1.token"]);
        assert!(refs.iter().all(|r| r.required && r.label == r.config_path));
        assert_eq!(refs[1].to_value()["versionSelector"], json!("latest"));
    }

    #[test]
    fn extract_rejects_legacy_uuid_only_at_schema_paths() {
        let schema = json!({
            "properties": { "apiKey": { "format": "secret-ref" } }
        });
        let legacy = json!({ "apiKey": SECRET_A });
        let err = extract_secret_ref_bindings(&legacy, Some(&schema))
            .expect_err("legacy bare UUID at schema path refused");
        assert!(err.contains("apiKey"), "{err}");
        // Same value in an undeclared path is not a binding (walk
        // ignores bare strings) and does not error.
        let undeclared = json!({ "other": SECRET_A });
        assert!(
            extract_secret_ref_bindings(&undeclared, Some(&schema))
                .expect("undeclared bare uuid ignored")
                .is_empty()
        );
        // Object-shaped binding at the schema path extracts once.
        let shaped = json!({ "apiKey": secret_ref(SECRET_A) });
        let refs = extract_secret_ref_bindings(&shaped, Some(&schema)).expect("extract");
        assert_eq!(refs.len(), 1);
        assert_eq!(refs[0].config_path, "apiKey");
    }

    #[test]
    fn extract_rejects_malformed_secret_ref_anywhere() {
        let config = json!({ "deep": { "bad": { "type": "secret_ref", "secretId": "x" } } });
        let err = extract_secret_ref_bindings(&config, None).expect_err("malformed refused");
        assert!(err.contains("deep.bad"), "{err}");
    }

    #[test]
    fn extract_collects_schema_paths_through_combinators() {
        let schema = json!({
            "allOf": [
                { "properties": { "a": { "format": "secret-ref" } } }
            ],
            "properties": {
                "nested": {
                    "properties": { "b": { "format": "secret-ref" } }
                }
            }
        });
        assert_eq!(
            collect_secret_ref_paths(&schema),
            ["a".to_owned(), "nested.b".to_owned()]
        );
        // Non-object configs extract nothing (upstream early return).
        assert!(
            extract_secret_ref_bindings(&json!("x"), None)
                .expect("string config")
                .is_empty()
        );
        assert!(
            extract_secret_ref_bindings(&Value::Null, None)
                .expect("null config")
                .is_empty()
        );
    }
}
