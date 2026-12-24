//! The variables of a routine: `{{name}}` in its title and description,
//! filled in when it fires (P10 S5a). Mirrors TS
//! `packages/shared/src/routine-variables.ts` and the variable helpers of
//! `services/routines.ts`. Errors are for whoever sent the value.

use std::collections::{BTreeMap, HashSet};

use serde_json::{Map, Value, json};

/// Known without being asked for.
const BUILTIN: [&str; 2] = ["date", "timestamp"];
const TYPES: [&str; 6] = ["text", "textarea", "number", "boolean", "select", "date"];
const MAX_OPTIONS: usize = 50;
const MAX_TEXT: usize = 120;
/// Most variables of one routine. TS has no limit.
const MAX_VARIABLES: usize = 100;
/// Longest title or description once filled in, in bytes. TS has no limit.
const MAX_FILLED: usize = 1 << 20;

/// Values by variable name.
pub type Values = Map<String, Value>;

/// The placeholder that starts at the head of `text`: its name, and how
/// many bytes it takes. Editors write `_` as `\_`, which counts as `_`.
fn placeholder(text: &str) -> Option<(String, usize)> {
    let inner = text.strip_prefix("{{")?;
    let body = inner.trim_start();
    let mut name = String::new();
    let mut rest = body;
    while let Some(next) = rest.chars().next() {
        if next == '\\' && !name.is_empty() && rest.starts_with("\\_") {
            name.push('_');
            rest = &rest[2..];
        } else if next.is_ascii_alphabetic()
            || (!name.is_empty() && (next.is_ascii_digit() || next == '_'))
        {
            name.push(next);
            rest = &rest[1..];
        } else {
            break;
        }
    }
    let end = rest.trim_start().strip_prefix("}}")?;
    (!name.is_empty()).then(|| (name, text.len() - end.len()))
}

/// Walk a template: plain text, and the placeholders between it.
fn walk<'a>(template: &'a str, mut each: impl FnMut(&'a str, Option<(&str, &'a str)>)) {
    let mut from = 0;
    let mut at = 0;
    while let Some(found) = template[at..].find("{{") {
        let start = at + found;
        match placeholder(&template[start..]) {
            Some((name, length)) => {
                each(
                    &template[from..start],
                    Some((&name, &template[start..start + length])),
                );
                from = start + length;
                at = from;
            }
            None => at = start + 1,
        }
    }
    each(&template[from..], None);
}

fn is_name(name: &str) -> bool {
    let mut letters = name.chars();
    letters
        .next()
        .is_some_and(|first| first.is_ascii_alphabetic())
        && letters.all(|letter| letter.is_ascii_alphanumeric() || letter == '_')
}

fn is_date(text: &str) -> bool {
    let parts: Vec<&str> = text.split('-').collect();
    let [year, month, day] = parts[..] else {
        return false;
    };
    let digits = |part: &str, length: usize| {
        part.len() == length && part.bytes().all(|byte| byte.is_ascii_digit())
    };
    if !(digits(year, 4) && digits(month, 2) && digits(day, 2)) {
        return false;
    }
    let (Ok(year), Ok(month), Ok(day)) = (year.parse(), month.parse::<u8>(), day.parse()) else {
        return false;
    };
    time::Month::try_from(month)
        .is_ok_and(|month| time::Date::from_calendar_date(year, month, day).is_ok())
}

/// A value as it reads in a sentence.
fn as_text(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Null => String::new(),
        Value::Number(number) => match number.as_f64() {
            // JavaScript writes 5.0 as 5.
            Some(float) if number.is_f64() && float.fract() == 0.0 && float.abs() < 1e15 => {
                format!("{float:.0}")
            }
            _ => number.to_string(),
        },
        other => other.to_string(),
    }
}

/// A value in the form its variable asks for, or why it is not one.
fn normalized(variable: &Value, raw: &Value) -> Result<Value, String> {
    if raw.is_null() {
        return Ok(Value::Null);
    }
    let name = variable["name"].as_str().unwrap_or_default();
    let refuse = |what: &str| Err(format!("Variable \"{name}\" must be {what}"));
    match variable["type"].as_str().unwrap_or("text") {
        "boolean" => match as_text(raw).trim().to_lowercase().as_str() {
            "true" | "1" | "yes" | "y" | "on" => Ok(json!(true)),
            "false" | "0" | "no" | "n" | "off" => Ok(json!(false)),
            _ => refuse("a boolean"),
        },
        "number" => match raw {
            Value::Number(_) => Ok(raw.clone()),
            Value::String(text) => {
                let text = text.trim();
                // `parse` also takes words such as "inf" and "nan".
                let plain = text.bytes().all(|byte| {
                    byte.is_ascii_digit() || matches!(byte, b'+' | b'-' | b'.' | b'e' | b'E')
                });
                match text.parse::<f64>() {
                    Ok(number) if plain && number.is_finite() => Ok(json!(number)),
                    _ => refuse("a number"),
                }
            }
            _ => refuse("a number"),
        },
        "date" => match raw.as_str().map(str::trim) {
            Some(text) if is_date(text) => Ok(json!(text)),
            _ => refuse("a valid YYYY-MM-DD date"),
        },
        "select" => {
            let text = as_text(raw);
            let empty = Vec::new();
            let options = variable["options"].as_array().unwrap_or(&empty);
            if options.iter().any(|option| *option == text.as_str()) {
                return Ok(json!(text));
            }
            let names: Vec<String> = options.iter().map(as_text).collect();
            refuse(&format!("one of: {}", names.join(", ")))
        }
        _ => Ok(json!(as_text(raw))),
    }
}

fn is_missing(value: &Value) -> bool {
    value.is_null() || value.as_str().is_some_and(|text| text.trim().is_empty())
}

fn too_many() -> String {
    format!("A routine can have at most {MAX_VARIABLES} variables")
}

/// Check the variables someone sent, and fill in what they left out.
pub fn parse_definitions(sent: &[Value]) -> Result<Vec<Value>, String> {
    if sent.len() > MAX_VARIABLES {
        return Err(too_many());
    }
    let mut variables = Vec::with_capacity(sent.len());
    for variable in sent {
        let name = variable["name"].as_str().map(str::trim).unwrap_or_default();
        if !is_name(name) {
            return Err("variable names are letters, digits and _, starting with a letter".into());
        }
        let kind = match &variable["type"] {
            Value::Null => "text",
            Value::String(kind) if TYPES.contains(&kind.as_str()) => kind,
            _ => return Err(format!("Variable \"{name}\" has an unknown type")),
        };
        let label = match &variable["label"] {
            Value::Null => Value::Null,
            Value::String(label) if label.trim().chars().count() <= MAX_TEXT => {
                json!(label.trim())
            }
            _ => {
                return Err(format!(
                    "The label of variable \"{name}\" must be at most {MAX_TEXT} characters"
                ));
            }
        };
        let required = match &variable["required"] {
            Value::Null => true,
            Value::Bool(required) => *required,
            _ => return Err(format!("Variable \"{name}\": required must be a boolean")),
        };
        let mut options = Vec::new();
        match &variable["options"] {
            Value::Null => {}
            Value::Array(sent) if sent.len() <= MAX_OPTIONS => {
                for option in sent {
                    let option = option.as_str().map(str::trim).unwrap_or_default();
                    if option.is_empty() || option.chars().count() > MAX_TEXT {
                        return Err(format!("Variable \"{name}\" has an invalid option"));
                    }
                    options.push(option.to_owned());
                }
            }
            _ => return Err(format!("Variable \"{name}\" has invalid options")),
        }
        if kind == "select" && options.is_empty() {
            return Err(format!(
                "Variable \"{name}\" must define at least one option"
            ));
        }
        if kind != "select" && !options.is_empty() {
            return Err("Only select variables can define options".into());
        }
        let default = &variable["defaultValue"];
        if default.is_array() || default.is_object() {
            return Err(format!("Variable \"{name}\" has an invalid default"));
        }
        let parsed = json!({
            "name": name,
            "label": label,
            "type": kind,
            "defaultValue": default,
            "required": required,
            "options": options,
        });
        normalized(&parsed, default)?;
        variables.push(parsed);
    }
    Ok(variables)
}

/// The variables a routine has: one for each name its title and
/// description use, as defined, else a plain required one (TS
/// `syncRoutineVariablesWithTemplate`).
pub fn in_step(
    title: &str,
    description: Option<&str>,
    defined: &[Value],
) -> Result<Vec<Value>, String> {
    let mut names: Vec<String> = Vec::new();
    let mut seen = HashSet::new();
    for template in [title, description.unwrap_or_default()] {
        walk(template, |_, found| {
            if let Some((name, _)) = found
                && !BUILTIN.contains(&name)
                && names.len() <= MAX_VARIABLES
                && !seen.contains(name)
            {
                seen.insert(name.to_owned());
                names.push(name.to_owned());
            }
        });
    }
    if names.len() > MAX_VARIABLES {
        return Err(too_many());
    }
    let variables = names
        .into_iter()
        .map(|name| {
            let known = defined
                .iter()
                .rev()
                .find(|variable| variable["name"] == name.as_str());
            known.cloned().unwrap_or_else(|| {
                let date = name.len() > "Date".len() && name.ends_with("Date");
                json!({
                    "name": name,
                    "label": null,
                    "type": if date { "date" } else { "text" },
                    "defaultValue": null,
                    "required": true,
                    "options": [],
                })
            })
        })
        .collect();
    Ok(variables)
}

/// A schedule has nobody to ask: every required variable needs a default.
pub fn check_schedulable(variables: &[Value]) -> Result<(), String> {
    let missing: Vec<&str> = variables
        .iter()
        .filter(|variable| variable["required"] == true)
        .filter(|variable| {
            !normalized(variable, &variable["defaultValue"]).is_ok_and(|value| !is_missing(&value))
        })
        .filter_map(|variable| variable["name"].as_str())
        .collect();
    if missing.is_empty() {
        return Ok(());
    }
    Err(format!(
        "Scheduled routines require defaults for required variables: {}",
        missing.join(", ")
    ))
}

/// The values a run was given: a webhook's own fields, then `variables` in
/// the payload, then those named for this run.
pub fn provided(webhook: bool, payload: Option<&Value>, named: Option<&Values>) -> Values {
    let mut values = Values::new();
    let payload = payload.and_then(Value::as_object);
    if let Some(payload) = payload.filter(|_| webhook) {
        values.extend(payload.clone());
    }
    values.remove("variables");
    if let Some(nested) = payload
        .and_then(|payload| payload.get("variables"))
        .and_then(Value::as_object)
    {
        values.extend(nested.clone());
    }
    if let Some(named) = named {
        values.extend(named.clone());
    }
    values
}

/// What each variable stands for in this run.
pub fn resolve(variables: &[Value], given: &Values) -> Result<Values, String> {
    let mut resolved = Values::new();
    let mut missing = Vec::new();
    for variable in variables {
        let name = variable["name"].as_str().unwrap_or_default();
        let raw = given.get(name).filter(|value| !value.is_null());
        let value = normalized(variable, raw.unwrap_or(&variable["defaultValue"]))?;
        if !is_missing(&value) {
            resolved.insert(name.to_owned(), value);
        } else if variable["required"] == true {
            missing.push(name);
        }
    }
    if missing.is_empty() {
        return Ok(resolved);
    }
    Err(format!("Missing routine variables: {}", missing.join(", ")))
}

/// Fill in a template. Values are put in as they are, not read as
/// templates again. A few words can stand for very many, so the length is
/// limited while it grows.
pub fn fill(template: &str, values: &Values, now: time::OffsetDateTime) -> Result<String, String> {
    let mut texts: BTreeMap<&str, String> = builtin_values(now);
    for (name, value) in values {
        texts.insert(name, as_text(value));
    }
    let mut filled = String::new();
    let mut fits = true;
    walk(template, |plain, found| {
        let value = found.map_or("", |(name, whole)| {
            texts.get(name).map_or(whole, String::as_str)
        });
        fits = fits && filled.len() + plain.len() + value.len() <= MAX_FILLED;
        if fits {
            filled.push_str(plain);
            filled.push_str(value);
        }
    });
    if fits {
        return Ok(filled);
    }
    Err(format!(
        "With its variables filled in, the text is longer than {MAX_FILLED} bytes"
    ))
}

/// `date` as 2026-04-28, `timestamp` as "April 28, 2026 at 12:17 PM UTC".
fn builtin_values(now: time::OffsetDateTime) -> BTreeMap<&'static str, String> {
    let now = now.to_offset(time::UtcOffset::UTC);
    let (year, month, day) = (now.year(), now.month(), now.day());
    let (hour, half) = match now.hour() {
        0 => (12, "AM"),
        hour @ 1..=11 => (hour, "AM"),
        12 => (12, "PM"),
        hour => (hour - 12, "PM"),
    };
    let minute = now.minute();
    BTreeMap::from([
        ("date", format!("{year:04}-{:02}-{day:02}", u8::from(month))),
        (
            "timestamp",
            format!("{month} {day}, {year} at {hour}:{minute:02} {half} UTC"),
        ),
    ])
}

#[cfg(test)]
mod tests {
    use super::*;
    use time::macros::datetime;

    #[test]
    fn a_template_names_its_variables_and_is_filled_in() {
        let defined = [json!({ "name": "pr_url", "type": "text", "required": false })];
        let words = "Look at {{pr\\_url}} from {{ startDate }}, {{date}}, {{}} {{1x}} {{ a b }}";
        let variables = in_step("On {{startDate}}", Some(words), &defined).unwrap();
        let names: Vec<_> = variables.iter().map(|row| row["name"].clone()).collect();
        assert_eq!(names, ["startDate", "pr_url"]);
        assert_eq!(variables[0]["type"], "date");
        assert_eq!(variables[1]["required"], false);

        let given = provided(
            true,
            Some(&json!({ "pr_url": "{{date}}", "variables": { "startDate": "2024-02-29" } })),
            None,
        );
        let values = resolve(&variables, &given).unwrap();
        let now = datetime!(2026-04-28 12:07 UTC);
        assert_eq!(
            fill(words, &values, now).unwrap(),
            "Look at {{date}} from 2024-02-29, 2026-04-28, {{}} {{1x}} {{ a b }}"
        );
        assert_eq!(
            fill("{{timestamp}} é {{", &values, now).unwrap(),
            "April 28, 2026 at 12:07 PM UTC é {{"
        );
        assert_eq!(
            fill("{{timestamp}}", &values, datetime!(2026-01-02 00:30 UTC)).unwrap(),
            "January 2, 2026 at 12:30 AM UTC"
        );
    }

    #[test]
    fn a_few_words_cannot_stand_for_too_many() {
        let now = datetime!(2026-04-28 12:07 UTC);
        let mut values = Values::new();
        values.insert("x".to_owned(), json!("y".repeat(1 << 20)));
        assert_eq!(fill("{{x}}", &values, now).unwrap().len(), 1 << 20);
        // Two megabytes of gaps, each for one: a terabyte if it were made.
        let gaps = "{{x}}".repeat(400_000);
        assert!(fill(&gaps, &values, now).is_err());
        assert_eq!(in_step(&gaps, None, &[]).unwrap().len(), 1);

        let many: String = (0..100).map(|n| format!("{{{{v{n}}}}}")).collect();
        assert_eq!(in_step(&many, None, &[]).unwrap().len(), 100);
        assert!(in_step(&many, Some("{{more}}"), &[]).is_err());
        let sent = vec![json!({ "name": "x" }); 101];
        assert!(parse_definitions(&sent).is_err());
    }

    #[test]
    fn values_take_the_form_of_their_variable() {
        let variable = |kind: &str| json!({ "name": "x", "type": kind, "options": ["a", "b"] });
        for (kind, raw, value) in [
            ("number", json!("1e3"), Some(json!(1000.0))),
            ("number", json!("inf"), None),
            ("number", json!(""), None),
            ("boolean", json!(" Yes "), Some(json!(true))),
            ("boolean", json!(2), None),
            ("date", json!("2026-02-29"), None),
            ("date", json!("2026-2-01"), None),
            ("select", json!("a"), Some(json!("a"))),
            ("select", json!("c"), None),
            ("text", json!(5.0), Some(json!("5"))),
            ("text", json!({ "a": 1 }), Some(json!("{\"a\":1}"))),
        ] {
            assert_eq!(
                normalized(&variable(kind), &raw).ok(),
                value,
                "{kind} {raw}"
            );
        }
    }

    #[test]
    fn definitions_are_checked() {
        for refused in [
            json!({ "name": "1x" }),
            json!({ "name": "x", "type": "color" }),
            json!({ "name": "x", "type": "select" }),
            json!({ "name": "x", "options": ["a"] }),
            json!({ "name": "x", "type": "number", "defaultValue": "many" }),
            json!({ "name": "x", "defaultValue": {} }),
            json!({ "name": "x", "required": "yes" }),
        ] {
            let sent = [refused.clone()];
            assert!(parse_definitions(&sent).is_err(), "{refused}");
        }
        let sent = [
            json!({ "name": "x" }),
            json!({ "name": "y", "defaultValue": 1 }),
        ];
        let parsed = parse_definitions(&sent).unwrap();
        assert_eq!(parsed[0]["required"], true);
        assert_eq!(
            check_schedulable(&parsed).unwrap_err(),
            "Scheduled routines require defaults for required variables: x"
        );
        assert_eq!(
            resolve(&parsed, &Values::new()).unwrap_err(),
            "Missing routine variables: x"
        );
    }
}
