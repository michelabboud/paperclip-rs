//! Writes the settings of a package as the original does (P85; TS
//! `renderYamlBlock` in `services/company-portability.ts`): the part of YAML that
//! `company_package` reads.

use serde_json::{Map, Value};

/// These come first, as people look for them. The others follow by name.
const FIRST: [&str; 30] = [
    "name",
    "description",
    "title",
    "schema",
    "kind",
    "slug",
    "reportsTo",
    "reportsToExistingAgentId",
    "reportsToExistingAgentSlug",
    "skills",
    "owner",
    "assignee",
    "project",
    "schedule",
    "version",
    "license",
    "authors",
    "homepage",
    "tags",
    "includes",
    "requirements",
    "role",
    "icon",
    "capabilities",
    "logoPath",
    "adapter",
    "runtime",
    "permissions",
    "permissionGrants",
    "budgetMonthlyCents",
];
/// What goes deeper is written in one line. Whoever reads it has a limit too.
const DEEPEST: usize = 40;

fn sorted(all: &Map<String, Value>) -> Vec<(&String, &Value)> {
    let place = |key: &str| FIRST.iter().position(|first| *first == key);
    let mut all: Vec<_> = all.iter().collect();
    all.sort_by_key(|(key, _)| (place(key).unwrap_or(FIRST.len()), key.as_str()));
    all
}

/// Whether a name reads as itself in front of a colon.
fn is_plain(key: &str) -> bool {
    !key.is_empty()
        && key.trim() == key
        && !key.contains([':', '\n', '\r'])
        && !key.starts_with(['-', '#', '"', '[', '{'])
}

/// What stands on the line of its name.
fn in_line(value: &Value, depth: usize) -> Option<String> {
    let fits = match value {
        Value::Array(all) => all.is_empty() || depth > DEEPEST,
        Value::Object(all) => {
            all.is_empty() || depth > DEEPEST || !all.keys().all(|key| is_plain(key))
        }
        _ => true,
    };
    // With an exponent it would be read as a text.
    fits.then(|| match value.as_f64() {
        Some(number) if value.is_f64() => {
            let said = value.to_string();
            if said.contains(['e', 'E']) {
                number.to_string()
            } else {
                said
            }
        }
        _ => value.to_string(),
    })
}

fn write(value: &Value, depth: usize, out: &mut String) {
    let indent = "  ".repeat(depth);
    let line = |out: &mut String, begin: &str, value: &Value| {
        out.push_str(&indent);
        out.push_str(begin);
        match in_line(value, depth + 1) {
            Some(said) => {
                out.push(' ');
                out.push_str(&said);
                out.push('\n');
            }
            None => {
                out.push('\n');
                write(value, depth + 1, out);
            }
        }
    };
    match value {
        Value::Object(all) => {
            for (key, value) in sorted(all) {
                line(out, &format!("{key}:"), value);
            }
        }
        Value::Array(all) => {
            for value in all {
                line(out, "-", value);
            }
        }
        _ => {}
    }
}

/// A file of settings.
pub(crate) fn file(settings: &Value) -> String {
    let mut out = String::new();
    write(settings, 0, &mut out);
    out
}

/// A Markdown file with settings above its text. Those that are null are left
/// out.
pub(crate) fn markdown(head: &Value, body: &str) -> String {
    let mut head = head.clone();
    if let Some(all) = head.as_object_mut() {
        all.retain(|_, value| !value.is_null());
    }
    let mut out = format!("---\n{}---\n", file(&head));
    let body = body.replace("\r\n", "\n");
    let body = body.trim();
    if body.is_empty() {
        out.push('\n');
    } else {
        out.push_str(&format!("\n{body}\n"));
    }
    out
}

/// Settings without what says nothing. Lists keep all that is in them, as in a
/// list of arguments each has its place.
pub(crate) fn without_empty(value: Value) -> Option<Value> {
    match value {
        Value::Null => None,
        Value::Array(all) if all.is_empty() => None,
        Value::Object(all) => {
            let all = all.into_iter();
            let all = all.filter_map(|(key, value)| Some((key, without_empty(value)?)));
            let all: Map<String, Value> = all.collect();
            (!all.is_empty()).then_some(Value::Object(all))
        }
        value => Some(value),
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::services::company_package::{settings_of, text_below};

    #[test]
    fn what_is_written_is_read_as_the_same() {
        let mut deep = json!("end");
        for _ in 0..60 {
            deep = json!({ "a": [deep] });
        }
        let settings = json!({
            "name": "It's: \"so\"\n- # new", "title": "", "count": 7, "part": -1.5, "small": 1e-7,
            "is": true, "number": "7", "word": "null", "none": [], "nothing": {},
            "list": ["a: b", "- x", 1, null, false, [], [1, ["x"]], { "k": "v", "m": { "n": 1 } }],
            "odd": { "a: b": 1, "ok": 2 }, "more": { "-x": { "y": [1] } },
            "nested": { "b": { "c": [{ "d": [{ "e": "f" }] }] } },
            "deep": deep,
        });
        let written = markdown(&settings, "\r\nHello\r\n---\nyou\n");
        assert_eq!(settings_of(&written), settings, "{written}");
        assert_eq!(text_below(&written), "Hello\n---\nyou");
    }

    #[test]
    fn files_look_like_those_of_the_original() {
        let settings = json!({
            "zeta": 1, "alpha": { "x": [] }, "name": "A", "skills": ["b"],
            "tasks": [{ "title": "T", "body": "B" }],
        });
        assert_eq!(
            file(&settings),
            "name: \"A\"\nskills:\n  - \"b\"\nalpha:\n  x: []\ntasks:\n  -\n    title: \"T\"\n    \
             body: \"B\"\nzeta: 1\n"
        );
        assert_eq!(
            markdown(&json!({ "a": null, "b": 1 }), ""),
            "---\nb: 1\n---\n\n"
        );
    }

    #[test]
    fn what_says_nothing_is_left_out() {
        let value = json!({
            "a": null, "b": [], "c": { "d": { "e": null } }, "f": "", "g": false,
            "args": ["--x", "", null],
        });
        assert_eq!(
            without_empty(value),
            Some(json!({ "f": "", "g": false, "args": ["--x", "", null] }))
        );
        assert_eq!(without_empty(json!({})), None);
    }
}
