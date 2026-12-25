//! Labels with values, such as `env=prod`, that programs put on tasks and look
//! for (P55; TS `packages/shared/src/headless/labels.ts`).

use std::collections::BTreeMap;

use axum::http::StatusCode;
use paperclip_db::channel_posts::LabelFilter;
use serde_json::json;

use crate::error::ApiError;

/// A task can have so many.
pub(crate) const MOST_LABELS: usize = 64;
const LONGEST_NAME: usize = 64;
const LONGEST_VALUE: usize = 256;
/// Only the server puts these on.
const RESERVED: &str = "paperclip.";

fn is_name(name: &str) -> bool {
    let is_plain = |byte: u8| byte.is_ascii_lowercase() || byte.is_ascii_digit();
    name.len() <= LONGEST_NAME
        && name.bytes().next().is_some_and(is_plain)
        && name
            .bytes()
            .all(|byte| is_plain(byte) || matches!(byte, b'_' | b'.' | b'-'))
}

fn is_value(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= LONGEST_VALUE
        && !value.bytes().any(|byte| byte.is_ascii_control())
}

fn refuse(why: String, code: &str) -> ApiError {
    ApiError::detailed(StatusCode::BAD_REQUEST, why, code, json!({}))
}

/// What somebody puts on a task, if they may.
pub(crate) fn checked(labels: &BTreeMap<String, String>) -> Result<(), ApiError> {
    if labels.len() > MOST_LABELS {
        let why = format!("A task can have at most {MOST_LABELS} labels with values");
        return Err(refuse(why, "validation_error"));
    }
    for (name, value) in labels {
        if name.starts_with(RESERVED) {
            let why = format!("Label keys starting with '{RESERVED}' are reserved");
            return Err(refuse(why, "reserved_label"));
        }
        if !is_name(name) {
            let why = format!(
                "A label key has at most {LONGEST_NAME} lower-case letters, digits, '_', '.' and \
                 '-', and begins with a letter or a digit"
            );
            return Err(refuse(why, "validation_error"));
        }
        if !is_value(value) {
            let why = format!(
                "The value of label '{name}' must have 1 to {LONGEST_VALUE} bytes and no control \
                 characters"
            );
            return Err(refuse(why, "validation_error"));
        }
    }
    Ok(())
}

/// What somebody looks for: `env`, `env=prod` or `env=prod|test`.
pub(crate) fn filter(said: &str) -> Result<LabelFilter, ApiError> {
    let wrong = || {
        let why = "A label filter is a key, key=value or key=one|other".to_owned();
        refuse(why, "invalid_label_filter")
    };
    let (name, values) = match said.trim().split_once('=') {
        None => (said.trim(), None),
        Some((name, values)) => (name.trim(), Some(values)),
    };
    if !is_name(name) {
        return Err(wrong());
    }
    let Some(values) = values else {
        return Ok(LabelFilter::Has(name.to_owned()));
    };
    let values: Vec<String> = values.split('|').map(|one| one.trim().to_owned()).collect();
    if values.len() > MOST_LABELS || !values.iter().all(|value| is_value(value)) {
        return Err(wrong());
    }
    Ok(LabelFilter::Is(name.to_owned(), values))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn labels_are_plain_names_with_values() {
        let one = |name: &str, value: &str| {
            checked(&BTreeMap::from([(name.to_owned(), value.to_owned())])).is_ok()
        };
        assert!(one("env", "prod") && one("a.b-c_1", "Ä ü = |"));
        for name in [
            "",
            "Env",
            ".a",
            "a b",
            "a\"b",
            "paperclip.x",
            &"a".repeat(65),
        ] {
            assert!(!one(name, "x"), "{name}");
        }
        assert!(!one("env", "") && !one("env", "a\nb") && !one("env", &"x".repeat(257)));
        let many = (0..65)
            .map(|at| (format!("a{at}"), "x".to_owned()))
            .collect();
        assert!(checked(&many).is_err());
    }

    #[test]
    fn filters_are_read_as_people_write_them() {
        let is = |values: &[&str]| {
            let values = values.iter().map(|&one| one.to_owned()).collect();
            LabelFilter::Is("env".to_owned(), values)
        };
        assert_eq!(filter(" env ").unwrap(), LabelFilter::Has("env".to_owned()));
        assert_eq!(filter("env = prod").unwrap(), is(&["prod"]));
        assert_eq!(filter("env=a| b").unwrap(), is(&["a", "b"]));
        assert_eq!(filter("env=a=b").unwrap(), is(&["a=b"]));
        for wrong in ["", "=a", "env=", "env=a||b", "E=1"] {
            assert!(filter(wrong).is_err(), "{wrong}");
        }
    }
}
