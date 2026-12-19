//! Plugin instance-config schema validation (W3-37): hand port
//! of TS `plugin-config-validator.ts` (Ajv subset). Covers the
//! keywords plugin manifests use (type/properties/required/
//! additionalProperties/items/combinators/bounds/pattern-less
//! formats) plus the `secretRefsAsIds` walk. Unsupported
//! keywords (`pattern`, `propertyNames`, `contains`,
//! dependent*) are ignored rather than rejected — recorded
//! divergence from full Ajv.

use serde_json::Value;

#[derive(Debug, Clone, PartialEq)]
pub struct ConfigFieldError {
    pub field: String,
    pub message: String,
}

/// Validate `config` against a manifest `instanceConfigSchema`.
/// Ok(()) = valid; Err = Ajv-shaped field errors.
pub fn validate_instance_config(
    config: &Value,
    schema: &Value,
) -> Result<(), Vec<ConfigFieldError>> {
    let rewritten = secret_refs_as_ids(config, schema);
    let mut errors = Vec::new();
    validate(&rewritten, schema, schema, "", &mut errors);
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors)
    }
}

fn is_secret_ref_binding(value: &Value) -> Option<String> {
    let obj = value.as_object()?;
    if obj.get("type").and_then(Value::as_str) != Some("secret_ref") {
        return None;
    }
    let secret_id = obj.get("secretId").and_then(Value::as_str)?;
    if !is_canonical_uuid(secret_id) {
        return None;
    }
    if let Some(version) = obj.get("version") {
        let ok = version.as_str() == Some("latest")
            || version
                .as_i64()
                .is_some_and(|n| n > 0 && version.as_f64().is_some_and(|f| f.fract() == 0.0));
        if !ok {
            return None;
        }
    }
    if let Some(class) = obj.get("projectionClass") {
        let ok = matches!(
            class.as_str(),
            Some("unclassified" | "class_3_static_lease")
        );
        if !ok {
            return None;
        }
    }
    if let Some(key) = obj.get("projectionAllowlistKey")
        && !key.is_null()
    {
        let text = key.as_str()?;
        let trimmed = text.trim();
        if trimmed.is_empty() || trimmed.chars().count() > 160 {
            return None;
        }
    }
    Some(secret_id.to_owned())
}

fn is_canonical_uuid(text: &str) -> bool {
    let bytes = text.as_bytes();
    if bytes.len() != 36 {
        return false;
    }
    text.chars().enumerate().all(|(index, ch)| {
        if matches!(index, 8 | 13 | 18 | 23) {
            ch == '-'
        } else {
            ch.is_ascii_hexdigit()
        }
    })
}

/// TS `secretRefsAsIds`: binding objects at `format: "secret-ref"`
/// nodes are replaced by their secretId string for validation.
fn secret_refs_as_ids(value: &Value, schema: &Value) -> Value {
    let Some(node) = schema.as_object() else {
        return value.clone();
    };
    let mut result = value.clone();
    if node.get("format").and_then(Value::as_str) == Some("secret-ref")
        && let Some(secret_id) = is_secret_ref_binding(value)
    {
        return Value::String(secret_id);
    }
    for keyword in ["allOf", "anyOf", "oneOf"] {
        if let Some(Value::Array(branches)) = node.get(keyword) {
            for branch in branches {
                result = secret_refs_as_ids(&result, branch);
            }
        }
    }
    if let Some(items) = result.as_array() {
        if let Some(item_schema) = node.get("items") {
            let mapped = items
                .iter()
                .enumerate()
                .map(|(index, item)| {
                    let per_item = match item_schema {
                        Value::Array(tuple) => tuple.get(index).unwrap_or(&Value::Null),
                        other => other,
                    };
                    secret_refs_as_ids(item, per_item)
                })
                .collect();
            return Value::Array(mapped);
        }
        return result;
    }
    if let (Some(obj), Some(Value::Object(properties))) =
        (result.as_object(), node.get("properties"))
    {
        let mut record = obj.clone();
        for (key, property_schema) in properties {
            if let Some(current) = record.get(key).cloned() {
                record.insert(key.clone(), secret_refs_as_ids(&current, property_schema));
            }
        }
        result = Value::Object(record);
    }
    result
}

fn err(errors: &mut Vec<ConfigFieldError>, path: &str, message: String) {
    errors.push(ConfigFieldError {
        field: if path.is_empty() {
            "/".to_owned()
        } else {
            path.to_owned()
        },
        message,
    });
}

fn resolve_ref<'a>(root: &'a Value, reference: &str) -> Option<&'a Value> {
    let pointer = reference.strip_prefix('#')?;
    if pointer.is_empty() {
        return Some(root);
    }
    root.pointer(pointer)
}

fn type_matches(value: &Value, type_name: &str) -> bool {
    match type_name {
        "null" => value.is_null(),
        "boolean" => value.is_boolean(),
        "string" => value.is_string(),
        "number" => value.is_number(),
        "integer" => value
            .as_f64()
            .is_some_and(|n| n.is_finite() && n.fract() == 0.0),
        "array" => value.is_array(),
        "object" => value.is_object(),
        _ => true,
    }
}

fn format_valid(format: &str, value: &str) -> bool {
    match format {
        "secret-ref" => true,
        "uuid" => is_canonical_uuid(value),
        "date-time" => {
            time::OffsetDateTime::parse(value, &time::format_description::well_known::Rfc3339)
                .is_ok()
        }
        "date" => {
            let parts: Vec<&str> = value.split('-').collect();
            parts.len() == 3
                && parts[0].len() == 4
                && parts[0].chars().all(|c| c.is_ascii_digit())
                && parts[1].len() == 2
                && parts[1].chars().all(|c| c.is_ascii_digit())
                && parts[2].len() == 2
                && parts[2].chars().all(|c| c.is_ascii_digit())
                && (1..=12).contains(&parts[1].parse::<u32>().unwrap_or(0))
                && (1..=31).contains(&parts[2].parse::<u32>().unwrap_or(0))
        }
        "email" => {
            let mut split = value.splitn(2, '@');
            let (Some(local), Some(domain)) = (split.next(), split.next()) else {
                return false;
            };
            !local.is_empty()
                && domain.contains('.')
                && !domain.starts_with('.')
                && !domain.ends_with('.')
                && !value.chars().any(char::is_whitespace)
        }
        "hostname" => {
            !value.is_empty()
                && value
                    .split('.')
                    .all(|label| !label.is_empty() && label.len() <= 63)
        }
        "ipv4" => value.parse::<std::net::Ipv4Addr>().is_ok(),
        "ipv6" => value.parse::<std::net::Ipv6Addr>().is_ok(),
        "uri" | "uri-reference" | "url" => {
            !value.is_empty() && !value.chars().any(char::is_whitespace)
        }
        // Unknown formats are ignored (Ajv fails open without
        // an assigned format validator in non-strict mode).
        _ => true,
    }
}

fn num_bound(schema: &serde_json::Map<String, Value>, key: &str) -> Option<f64> {
    schema.get(key).and_then(Value::as_f64)
}

fn fmt_bound(schema: &serde_json::Map<String, Value>, key: &str) -> String {
    schema
        .get(key)
        .map(|value| value.to_string())
        .unwrap_or_default()
}

fn validate(
    value: &Value,
    schema: &Value,
    root: &Value,
    path: &str,
    errors: &mut Vec<ConfigFieldError>,
) {
    match schema {
        Value::Bool(true) => return,
        Value::Bool(false) => {
            err(errors, path, "boolean schema is false".to_owned());
            return;
        }
        Value::Object(_) => {}
        _ => return,
    }
    let node = schema.as_object().expect("object checked");
    if let Some(reference) = node.get("$ref").and_then(Value::as_str)
        && let Some(target) = resolve_ref(root, reference)
    {
        validate(value, target, root, path, errors);
    }
    // type
    match node.get("type") {
        Some(Value::String(type_name)) => {
            if !type_matches(value, type_name) {
                err(errors, path, format!("must be {type_name}"));
                return;
            }
        }
        Some(Value::Array(types)) => {
            let names: Vec<String> = types
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect();
            if !names.iter().any(|name| type_matches(value, name)) {
                err(errors, path, format!("must be {}", names.join(",")));
                return;
            }
        }
        _ => {}
    }
    // const / enum
    if let Some(want) = node.get("const")
        && value != want
    {
        err(errors, path, "must be equal to constant".to_owned());
    }
    if let Some(Value::Array(options)) = node.get("enum")
        && !options.iter().any(|option| option == value)
    {
        err(
            errors,
            path,
            "must be equal to one of the allowed values".to_owned(),
        );
    }
    // combinators
    if let Some(Value::Array(branches)) = node.get("allOf") {
        for branch in branches {
            validate(value, branch, root, path, errors);
        }
    }
    if let Some(Value::Array(branches)) = node.get("anyOf") {
        let any_pass = branches.iter().any(|branch| {
            let mut probe = Vec::new();
            validate(value, branch, root, path, &mut probe);
            probe.is_empty()
        });
        if !any_pass {
            err(errors, path, "must match a schema in anyOf".to_owned());
        }
    }
    if let Some(Value::Array(branches)) = node.get("oneOf") {
        let passes = branches
            .iter()
            .filter(|branch| {
                let mut probe = Vec::new();
                validate(value, branch, root, path, &mut probe);
                probe.is_empty()
            })
            .count();
        if passes != 1 {
            err(
                errors,
                path,
                "must match exactly one schema in oneOf".to_owned(),
            );
        }
    }
    if let Some(not_schema) = node.get("not") {
        let mut probe = Vec::new();
        validate(value, not_schema, root, path, &mut probe);
        if probe.is_empty() {
            err(errors, path, "must NOT be valid".to_owned());
        }
    }
    if let (Some(if_schema), Some(then_schema)) = (node.get("if"), node.get("then")) {
        let mut probe = Vec::new();
        validate(value, if_schema, root, path, &mut probe);
        if probe.is_empty() {
            validate(value, then_schema, root, path, errors);
        } else if let Some(else_schema) = node.get("else") {
            validate(value, else_schema, root, path, errors);
        }
    }
    // numbers
    if let Some(number) = value.as_f64() {
        if let Some(min) = num_bound(node, "minimum")
            && number < min
        {
            err(
                errors,
                path,
                format!("must be >= {}", fmt_bound(node, "minimum")),
            );
        }
        if let Some(max) = num_bound(node, "maximum")
            && number > max
        {
            err(
                errors,
                path,
                format!("must be <= {}", fmt_bound(node, "maximum")),
            );
        }
        match node.get("exclusiveMinimum") {
            Some(Value::Number(bound)) => {
                if number <= bound.as_f64().unwrap_or(0.0) {
                    err(
                        errors,
                        path,
                        format!("must be > {}", fmt_bound(node, "exclusiveMinimum")),
                    );
                }
            }
            Some(Value::Bool(true))
                if num_bound(node, "minimum").is_some_and(|min| number <= min) =>
            {
                err(
                    errors,
                    path,
                    format!("must be > {}", fmt_bound(node, "minimum")),
                );
            }
            _ => {}
        }
        match node.get("exclusiveMaximum") {
            Some(Value::Number(bound)) => {
                if number >= bound.as_f64().unwrap_or(0.0) {
                    err(
                        errors,
                        path,
                        format!("must be < {}", fmt_bound(node, "exclusiveMaximum")),
                    );
                }
            }
            Some(Value::Bool(true))
                if num_bound(node, "maximum").is_some_and(|max| number >= max) =>
            {
                err(
                    errors,
                    path,
                    format!("must be < {}", fmt_bound(node, "maximum")),
                );
            }
            _ => {}
        }
        if let Some(multiple) = num_bound(node, "multipleOf")
            && multiple != 0.0
        {
            let quotient = number / multiple;
            if (quotient - quotient.round()).abs() > f64::EPSILON {
                err(
                    errors,
                    path,
                    format!("must be multiple of {}", fmt_bound(node, "multipleOf")),
                );
            }
        }
    }
    // strings
    if let Some(text) = value.as_str() {
        let chars = text.chars().count() as i64;
        if let Some(min) = node.get("minLength").and_then(Value::as_i64)
            && chars < min
        {
            err(
                errors,
                path,
                format!("must NOT have fewer than {min} characters"),
            );
        }
        if let Some(max) = node.get("maxLength").and_then(Value::as_i64)
            && chars > max
        {
            err(
                errors,
                path,
                format!("must NOT have more than {max} characters"),
            );
        }
        if let Some(format) = node.get("format").and_then(Value::as_str)
            && !format_valid(format, text)
        {
            err(errors, path, format!("must match format \"{format}\""));
        }
        // `pattern` intentionally unsupported (no regex engine).
    }
    // arrays
    if let Some(items) = value.as_array() {
        if let Some(min) = node.get("minItems").and_then(Value::as_i64)
            && (items.len() as i64) < min
        {
            err(
                errors,
                path,
                format!("must NOT have fewer than {min} items"),
            );
        }
        if let Some(max) = node.get("maxItems").and_then(Value::as_i64)
            && (items.len() as i64) > max
        {
            err(errors, path, format!("must NOT have more than {max} items"));
        }
        if node.get("uniqueItems").and_then(Value::as_bool) == Some(true) {
            let mut seen: Vec<&Value> = Vec::new();
            let mut dup = false;
            for item in items {
                if seen.contains(&item) {
                    dup = true;
                    break;
                }
                seen.push(item);
            }
            if dup {
                err(errors, path, "must NOT have duplicate items".to_owned());
            }
        }
        let prefix = node
            .get("prefixItems")
            .and_then(Value::as_array)
            .cloned()
            .or_else(|| match node.get("items") {
                Some(Value::Array(tuple)) => Some(tuple.clone()),
                _ => None,
            });
        let item_schema = node.get("items").filter(|v| !v.is_array());
        for (index, item) in items.iter().enumerate() {
            let child_path = format!("{path}/{index}");
            if let Some(prefixes) = &prefix
                && let Some(tuple_schema) = prefixes.get(index)
            {
                validate(item, tuple_schema, root, &child_path, errors);
            } else if let Some(single) = item_schema {
                validate(item, single, root, &child_path, errors);
            }
        }
    }
    // objects
    if let Some(obj) = value.as_object() {
        if let Some(min) = node.get("minProperties").and_then(Value::as_i64)
            && (obj.len() as i64) < min
        {
            err(
                errors,
                path,
                format!("must NOT have fewer than {min} properties"),
            );
        }
        if let Some(max) = node.get("maxProperties").and_then(Value::as_i64)
            && (obj.len() as i64) > max
        {
            err(
                errors,
                path,
                format!("must NOT have more than {max} properties"),
            );
        }
        if let Some(Value::Array(required)) = node.get("required") {
            for name in required.iter().filter_map(Value::as_str) {
                if !obj.contains_key(name) {
                    err(
                        errors,
                        path,
                        format!("must have required property '{name}'"),
                    );
                }
            }
        }
        let properties = node
            .get("properties")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        for (key, property_schema) in &properties {
            if let Some(child) = obj.get(key) {
                validate(
                    child,
                    property_schema,
                    root,
                    &format!("{path}/{key}"),
                    errors,
                );
            }
        }
        match node.get("additionalProperties") {
            Some(Value::Bool(false)) => {
                for key in obj.keys() {
                    if !properties.contains_key(key) {
                        err(
                            errors,
                            path,
                            "must NOT have additional properties".to_owned(),
                        );
                    }
                }
            }
            Some(extra_schema @ Value::Object(_)) => {
                for (key, child) in obj {
                    if !properties.contains_key(key) {
                        validate(child, extra_schema, root, &format!("{path}/{key}"), errors);
                    }
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const SECRET_ID: &str = "11111111-1111-4111-8111-111111111111";

    fn binding() -> Value {
        json!({ "type": "secret_ref", "secretId": SECRET_ID, "version": "latest" })
    }

    fn schema() -> Value {
        json!({
            "type": "object",
            "properties": {
                "apiKey": { "type": "string", "format": "secret-ref" },
                "region": { "type": "string" },
                "auth": {
                    "type": "object",
                    "properties": { "token": { "type": "string", "format": "secret-ref" } },
                    "additionalProperties": false,
                },
            },
            "required": ["apiKey"],
            "additionalProperties": false,
        })
    }

    #[test]
    fn accepts_secret_ref_binding_at_secret_ref_field() {
        let config = json!({
            "apiKey": binding(),
            "region": "us",
            "auth": { "token": { "type": "secret_ref", "secretId": SECRET_ID, "version": 2 } },
        });
        assert_eq!(validate_instance_config(&config, &schema()), Ok(()));
        // Validation does not rewrite what gets stored.
        assert_eq!(config["apiKey"], binding());
    }

    #[test]
    fn enforces_rest_of_schema_around_binding() {
        let bad_region = json!({ "apiKey": binding(), "region": 5 });
        let errors = validate_instance_config(&bad_region, &schema()).expect_err("invalid");
        assert_eq!(errors[0].field, "/region");
        assert_eq!(errors[0].message, "must be string");
        let missing = json!({ "region": "us" });
        let errors = validate_instance_config(&missing, &schema()).expect_err("invalid");
        assert!(
            errors
                .iter()
                .any(|e| e.message == "must have required property 'apiKey'")
        );
    }

    #[test]
    fn rejects_malformed_bindings_and_objects_in_plain_fields() {
        let malformed = json!({ "apiKey": { "type": "secret_ref", "secretId": "not-a-uuid" } });
        let errors = validate_instance_config(&malformed, &schema()).expect_err("invalid");
        assert_eq!(
            errors,
            vec![ConfigFieldError {
                field: "/apiKey".to_owned(),
                message: "must be string".to_owned(),
            }]
        );
        let wrong_field = json!({ "apiKey": binding(), "region": binding() });
        let errors = validate_instance_config(&wrong_field, &schema()).expect_err("invalid");
        assert_eq!(errors[0].field, "/region");
        assert_eq!(errors[0].message, "must be string");
        // Padded secret id rejected (secrets handler parity).
        let padded = json!({
            "apiKey": { "type": "secret_ref", "secretId": format!(" {SECRET_ID} "), "version": "latest" },
        });
        let errors = validate_instance_config(&padded, &schema()).expect_err("invalid");
        assert_eq!(errors[0].field, "/apiKey");
    }

    #[test]
    fn secret_ref_array_items_and_nested_objects() {
        let array_schema = json!({
            "type": "object",
            "properties": {
                "keys": { "type": "array", "items": { "type": "string", "format": "secret-ref" } },
                "accounts": {
                    "type": "array",
                    "items": {
                        "type": "object",
                        "properties": {
                            "name": { "type": "string" },
                            "token": { "type": "string", "format": "secret-ref" },
                        },
                        "required": ["name", "token"],
                        "additionalProperties": false,
                    },
                },
            },
            "additionalProperties": false,
        });
        let mut second = binding();
        second["version"] = json!(3);
        let config = json!({
            "keys": [binding(), second],
            "accounts": [{ "name": "primary", "token": binding() }],
        });
        assert_eq!(validate_instance_config(&config, &array_schema), Ok(()));
        let malformed = json!({
            "keys": [binding(), { "type": "secret_ref", "secretId": "nope" }],
        });
        let errors = validate_instance_config(&malformed, &array_schema).expect_err("invalid");
        assert_eq!(errors[0].field, "/keys/1");
        assert_eq!(errors[0].message, "must be string");
        let wrong = json!({ "accounts": [{ "name": binding(), "token": binding() }] });
        let errors = validate_instance_config(&wrong, &array_schema).expect_err("invalid");
        assert_eq!(errors[0].field, "/accounts/0/name");
    }

    #[test]
    fn core_keywords_and_bounds() {
        let s = json!({
            "type": "object",
            "properties": {
                "count": { "type": "integer", "minimum": 2 },
                "mode": { "enum": ["a", "b"] },
                "tags": { "type": "array", "minItems": 1 },
            },
            "required": ["count"],
        });
        assert_eq!(
            validate_instance_config(&json!({ "count": 3, "mode": "a", "tags": [1] }), &s),
            Ok(())
        );
        let errors =
            validate_instance_config(&json!({ "count": 1, "mode": "z" }), &s).expect_err("invalid");
        assert!(
            errors
                .iter()
                .any(|e| e.field == "/count" && e.message == "must be >= 2")
        );
        assert!(
            errors
                .iter()
                .any(|e| e.field == "/mode" && e.message.contains("allowed values"))
        );
    }
}
