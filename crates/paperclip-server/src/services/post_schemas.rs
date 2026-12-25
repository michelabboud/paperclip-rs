//! What the data that programs send along has to be like (P62; TS
//! `packages/shared/src/headless/schemas.ts` and
//! `services/headless-schemas.ts`). It is a small part of JSON Schema: what is
//! not looked at here is kept, and holds nobody back.

use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet};
use std::iter::Peekable;
use std::str::Chars;
use std::sync::{Arc, LazyLock, Mutex, PoisonError};

use axum::http::StatusCode;
use paperclip_domain::redaction::redact_value;
use regex::{Regex, RegexBuilder};
use serde_json::{Map, Value, json};
use tokio::sync::{AcquireError, OwnedSemaphorePermit, Semaphore, SemaphorePermit};
use uuid::Uuid;

use crate::AppState;
use crate::error::ApiError;
use crate::routes_program_posts::wrong;
use crate::services::agent_files::blocking;

const LONGEST_NAME: usize = 64;
/// As the database can keep it anywhere.
const LAST_VERSION: i64 = i32::MAX as i64;
/// Of a schema, as JSON.
pub(crate) const LARGEST_SCHEMA: usize = 64 * 1024;
/// Of all data that comes with one post, as JSON.
const LARGEST_DATA: usize = 64 * 1024;
pub(crate) const MOST_BLOCKS: usize = 32;
const MOST_CHOICES: usize = 1000;
const LONGEST_PATTERN: usize = 512;
/// Of a pattern once it is made ready, in bytes. Work grows with that and with
/// the text, of which there is no more than data.
const LARGEST_PATTERN: usize = 64 * 1024;
/// Different ones in a schema.
const MOST_PATTERNS: usize = 64;
/// How much is looked at until data is refused: a value, a choice or a name
/// each count as one, and a pattern that is made ready as many.
const MOST_STEPS: usize = 1_000_000;
const STEPS_OF_A_PATTERN: usize = 5_000;
/// Data that is longer is not laid out over many lines.
const LARGEST_LAID_OUT: usize = 4 * 1024;
/// A longer text is not compared to a pattern.
const LONGEST_MATCHED: usize = 16_384;
/// So many mistakes are told.
const MOST_MISTAKES: usize = 20;
const LONGEST_MISTAKE: usize = 300;

/// The code of the error when data is not as its schema says.
const NOT_VALID: &str = "schema_validation_failed";

const TYPES: [&str; 7] = [
    "string", "number", "integer", "boolean", "object", "array", "null",
];

/// So many schemas are looked at or used at once, so that the rest of the server
/// goes on, and so many of them for one company, so that others do too.
const AT_ONCE: usize = 4;
const AT_ONCE_FOR_ONE: usize = 2;
/// So many of a company can be at it or wait for it.
const MOST_IN_LINE: usize = 32;
static LOOKS: Semaphore = Semaphore::const_new(AT_ONCE);
static LINES: LazyLock<Mutex<HashMap<Uuid, Arc<Semaphore>>>> = LazyLock::new(Mutex::default);

/// Somebody can look at schemas for as long as they have this.
struct Place {
    _own: OwnedSemaphorePermit,
    _all: SemaphorePermit<'static>,
}

/// Wait for a place, before anything large is loaded.
async fn place(company: Uuid) -> Result<Place, ApiError> {
    let line = {
        let mut lines = LINES.lock().unwrap_or_else(PoisonError::into_inner);
        // Whoever is in a line holds on to it.
        lines.retain(|_, line| Arc::strong_count(line) > 1);
        let line = lines
            .entry(company)
            .or_insert_with(|| Arc::new(Semaphore::new(AT_ONCE_FOR_ONE)));
        if Arc::strong_count(line) > MOST_IN_LINE {
            return Err(ApiError::detailed(
                StatusCode::TOO_MANY_REQUESTS,
                "Too much data is compared to schemas right now. Try again in a moment",
                "schemas_busy",
                json!({}),
            ));
        }
        line.clone()
    };
    let closed = |err: AcquireError| ApiError::internal(err.to_string());
    Ok(Place {
        _own: line.acquire_owned().await.map_err(closed)?,
        _all: LOOKS.acquire().await.map_err(closed)?,
    })
}

/// Do such work away from that of others. It keeps its place until it is done,
/// also when whoever asked has gone.
async fn aside<T: Send + 'static>(
    place: Place,
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<T, ApiError> {
    blocking(move || {
        let done = work();
        drop(place);
        Ok(done)
    })
    .await
}

pub(crate) fn is_version(version: i64) -> bool {
    (1..=LAST_VERSION).contains(&version)
}

/// The place of something in data or in a schema. One that would not be told
/// whole anyway does not grow further.
fn below(path: &str, more: std::fmt::Arguments<'_>) -> String {
    if path.len() > LONGEST_MISTAKE {
        path.to_owned()
    } else {
        format!("{path}{more}")
    }
}

/// `name@version`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SchemaRef {
    pub(crate) name: String,
    pub(crate) version: i64,
}

impl std::fmt::Display for SchemaRef {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}@{}", self.name, self.version)
    }
}

pub(crate) fn is_schema_name(name: &str) -> bool {
    let is_plain = |byte: u8| byte.is_ascii_lowercase() || byte.is_ascii_digit();
    name.len() <= LONGEST_NAME
        && name.bytes().next().is_some_and(is_plain)
        && name
            .bytes()
            .all(|byte| is_plain(byte) || matches!(byte, b'-' | b'_'))
}

impl SchemaRef {
    pub(crate) fn read(said: &str) -> Option<Self> {
        let (name, version) = said.trim().split_once('@')?;
        let is_number = version.bytes().all(|byte| byte.is_ascii_digit());
        let version = version
            .parse()
            .ok()
            .filter(|version| is_version(*version))?;
        (is_number && is_schema_name(name)).then(|| Self {
            name: name.to_owned(),
            version,
        })
    }
}

pub(crate) fn invalid_ref(said: &str) -> String {
    let said: String = said.chars().take(LONGEST_NAME * 2).collect();
    format!("Invalid schema reference \"{said}\": say its name and version, such as finding@1")
}

pub(crate) struct BuiltIn {
    pub(crate) name: &'static str,
    pub(crate) description: &'static str,
    pub(crate) schema: Value,
}

/// Those that every company has, each in version 1.
pub(crate) static BUILT_IN: LazyLock<[BuiltIn; 4]> = LazyLock::new(|| {
    let text = || json!({ "type": "string" });
    let filled = || json!({ "type": "string", "minLength": 1 });
    let count = || json!({ "type": "integer", "minimum": 0 });
    let from_one = || json!({ "type": "integer", "minimum": 1 });
    let object = |required: &[&str], properties: Value| {
        json!({
            "type": "object",
            "required": required,
            "additionalProperties": true,
            "properties": properties,
        })
    };
    [
        BuiltIn {
            name: "finding",
            description: "Structured code, security, or audit finding",
            schema: object(
                &["severity", "title"],
                json!({
                    "severity": {
                        "type": "string",
                        "enum": ["critical", "high", "medium", "low", "info"],
                    },
                    "title": { "type": "string", "minLength": 1, "maxLength": 300 },
                    "summary": text(),
                    "path": text(),
                    "line": from_one(),
                    "category": text(),
                    "cve": text(),
                }),
            ),
        },
        BuiltIn {
            name: "git-commit",
            description: "Structured git commit reference",
            schema: object(
                &["sha"],
                json!({
                    "sha": { "type": "string", "pattern": "^[0-9a-fA-F]{7,64}$" },
                    "branch": filled(),
                    "repo": filled(),
                    "message": text(),
                    "filesChanged": count(),
                }),
            ),
        },
        BuiltIn {
            name: "pull-request",
            description: "Structured pull request reference",
            schema: object(
                &["url"],
                json!({
                    "url": { "type": "string", "pattern": "^https?://" },
                    "number": from_one(),
                    "repo": filled(),
                    "title": text(),
                    "state": {
                        "type": "string",
                        "enum": ["open", "draft", "merged", "closed"],
                    },
                    "branch": text(),
                }),
            ),
        },
        BuiltIn {
            name: "test-report",
            description: "Structured test execution summary",
            schema: object(
                &["passed"],
                json!({
                    "passed": { "type": "boolean" },
                    "total": count(),
                    "failed": count(),
                    "skipped": count(),
                    "command": text(),
                    "summary": text(),
                    "failures": {
                        "type": "array",
                        "items": object(&["name"], json!({
                            "name": filled(),
                            "message": text(),
                        })),
                    },
                }),
            ),
        },
    ]
});

pub(crate) fn built_in(at: &SchemaRef) -> Option<&'static BuiltIn> {
    let mut all = BUILT_IN.iter();
    all.find(|one| at.version == 1 && one.name == at.name)
}

/// What JavaScript takes for a space, as a class without its brackets.
const SPACES: &str = r"\t\n\x0B\x0C\r \x{A0}\x{1680}\x{2000}-\x{200A}\x{2028}\x{2029}\x{202F}\x{205F}\x{3000}\x{FEFF}";

/// One thing in a pattern.
enum Atom {
    /// A character, which stands for itself.
    One(char),
    /// Any of some, which can also stand in brackets.
    Class(String),
    /// A place between two characters.
    Place(&'static str),
}

/// What comes after a backslash.
fn escaped(all: &mut Peekable<Chars<'_>>) -> Result<Atom, String> {
    let next = all.next().ok_or("it ends with a backslash")?;
    let digits = match next {
        'x' => 2,
        'u' => 4,
        _ => 0,
    };
    if digits > 0 {
        let code: String = all.by_ref().take(digits).collect();
        let is_code = code.len() == digits && code.bytes().all(|byte| byte.is_ascii_hexdigit());
        let one = u32::from_str_radix(&code, 16).ok().and_then(char::from_u32);
        return one
            .filter(|_| is_code)
            .map(Atom::One)
            .ok_or_else(|| format!("\\{next} needs {digits} digits that name a character"));
    }
    Ok(match next {
        'd' => Atom::Class("[0-9]".to_owned()),
        'D' => Atom::Class("[^0-9]".to_owned()),
        'w' => Atom::Class("[0-9A-Za-z_]".to_owned()),
        'W' => Atom::Class("[^0-9A-Za-z_]".to_owned()),
        's' => Atom::Class(format!("[{SPACES}]")),
        'S' => Atom::Class(format!("[^{SPACES}]")),
        'b' => Atom::Place(r"(?-u:\b)"),
        'B' => Atom::Place(r"(?-u:\B)"),
        't' => Atom::One('\t'),
        'n' => Atom::One('\n'),
        'r' => Atom::One('\r'),
        'f' => Atom::One('\u{c}'),
        'v' => Atom::One('\u{b}'),
        next if next.is_ascii_alphanumeric() => {
            return Err(format!("\\{next} is not known in patterns"));
        }
        next => Atom::One(next),
    })
}

/// What stands in brackets, of which the first is read already.
fn bracketed(all: &mut Peekable<Chars<'_>>, made: &mut String) -> Result<(), String> {
    made.push('[');
    if all.next_if_eq(&'^').is_some() {
        made.push('^');
    }
    if all.peek() == Some(&']') {
        return Err("it has empty brackets".to_owned());
    }
    // What a range can begin with, and whether one has begun.
    let (mut first, mut is_range): (Option<char>, bool) = (None, false);
    loop {
        let atom = match all.next().ok_or("its brackets do not end")? {
            ']' if is_range => {
                // A line before the end stands for itself.
                made.push_str(r"\-]");
                return Ok(());
            }
            ']' => {
                made.push(']');
                return Ok(());
            }
            '-' if first.is_some() && !is_range => {
                is_range = true;
                continue;
            }
            '\\' => escaped(all)?,
            c => Atom::One(c),
        };
        match atom {
            Atom::One(c) => {
                if is_range {
                    made.push('-');
                }
                made.push_str(&regex::escape(&c.to_string()));
                // `a-c-e` is a range, a line and an e.
                first = (!is_range).then_some(c);
            }
            // JavaScript takes that for no range, but few would.
            Atom::Class(_) if is_range => {
                return Err("it has a range up to a class in brackets".to_owned());
            }
            Atom::Class(class) => {
                made.push_str(&class);
                if all.next_if_eq(&'-').is_some() {
                    if all.peek() != Some(&']') {
                        return Err("it has a range from a class in brackets".to_owned());
                    }
                    made.push_str(r"\-");
                }
                first = None;
            }
            Atom::Place(_) => return Err(r"it has \b or \B in brackets".to_owned()),
        }
        is_range = false;
    }
}

/// `{2}`, `{2,}` or `{2,5}`, of which the first bracket is read already.
fn counted(all: &mut Peekable<Chars<'_>>) -> Option<String> {
    let mut said = String::new();
    loop {
        match all.next()? {
            '}' => break,
            c => said.push(c),
        }
    }
    let is_number = |text: &str| !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit());
    let is_right = match said.split_once(',') {
        Some((least, most)) => is_number(least) && (most.is_empty() || is_number(most)),
        None => is_number(&said),
    };
    is_right.then(|| format!("{{{said}}}"))
}

/// What can be repeated.
#[derive(Clone, Copy, PartialEq)]
enum Before {
    Nothing,
    Atom,
    /// A repeat, after which `?` asks for the shortest.
    Repeat,
}

/// A pattern as JavaScript means it, for an engine whose work grows only with
/// the length of pattern and text. Each thing in it is read here and said anew,
/// and what the two read differently or is not known is refused.
fn pattern(said: &str) -> Result<Regex, String> {
    if said.chars().count() > LONGEST_PATTERN {
        return Err(format!("it has more than {LONGEST_PATTERN} characters"));
    }
    let mut made = String::with_capacity(said.len());
    let mut all = said.chars().peekable();
    let mut before = Before::Nothing;
    while let Some(c) = all.next() {
        let now = match c {
            '*' | '+' | '{' | '?' => {
                let is_short = c == '?' && before == Before::Repeat;
                if before != Before::Atom && !is_short {
                    return Err(format!("it has nothing to repeat before {c}"));
                }
                if c == '{' {
                    let count = counted(&mut all);
                    made.push_str(&count.ok_or("{ needs one or two numbers and }")?);
                } else {
                    made.push(c);
                }
                if is_short {
                    Before::Nothing
                } else {
                    Before::Repeat
                }
            }
            '^' | '$' | '|' => {
                made.push(c);
                Before::Nothing
            }
            '(' => {
                made.push('(');
                if all.next_if_eq(&'?').is_some() {
                    made.push('?');
                    match all.next() {
                        Some(':') => made.push(':'),
                        Some('<') if !matches!(all.peek(), Some('=' | '!')) => {
                            made.push('<');
                            for c in all.by_ref().take_while(|c| *c != '>') {
                                if !(c.is_ascii_alphanumeric() || c == '_') {
                                    return Err(
                                        "the name of a group has only letters, digits and \
                                                '_'"
                                        .to_owned(),
                                    );
                                }
                                made.push(c);
                            }
                            made.push('>');
                        }
                        // Else it looks around, or is a flag.
                        _ => {
                            return Err(
                                "only (?: and (?<name> are known after a bracket".to_owned()
                            );
                        }
                    }
                }
                Before::Nothing
            }
            ')' => {
                made.push(')');
                Before::Atom
            }
            '[' => {
                bracketed(&mut all, &mut made)?;
                Before::Atom
            }
            '.' => {
                made.push_str(r"[^\n\r\x{2028}\x{2029}]");
                Before::Atom
            }
            '\\' => match escaped(&mut all)? {
                Atom::One(c) => {
                    made.push_str(&regex::escape(&c.to_string()));
                    Before::Atom
                }
                Atom::Class(class) => {
                    made.push_str(&class);
                    Before::Atom
                }
                Atom::Place(place) => {
                    made.push_str(place);
                    Before::Nothing
                }
            },
            c => {
                made.push_str(&regex::escape(&c.to_string()));
                Before::Atom
            }
        };
        before = now;
    }
    RegexBuilder::new(&made)
        .size_limit(LARGEST_PATTERN)
        .dfa_size_limit(LARGEST_PATTERN)
        .build()
        .map_err(|_| "it is no pattern that can be used here, or too large".to_owned())
}

/// A new schema, if it can be used.
pub(crate) async fn usable(company: Uuid, schema: Value) -> Result<Value, ApiError> {
    let (schema, why) = aside(place(company).await?, move || {
        let why = unusable(&schema);
        (schema, why)
    })
    .await?;
    match why {
        Some(why) => Err(wrong(&why)),
        None => Ok(schema),
    }
}

fn unusable(schema: &Value) -> Option<String> {
    if schema.to_string().len() > LARGEST_SCHEMA {
        return Some(format!(
            "jsonSchema can have at most {LARGEST_SCHEMA} bytes"
        ));
    }
    unusable_at(schema, "$", &mut HashSet::new())
}

/// Whether these are texts, each only once.
fn are_names(all: &Value) -> bool {
    let mut seen = HashSet::new();
    all.as_array().is_some_and(|all| {
        all.iter()
            .all(|one| one.as_str().is_some_and(|one| seen.insert(one)))
    })
}

/// `patterns` are those that were found good so far.
fn unusable_at<'a>(node: &'a Value, path: &str, patterns: &mut HashSet<&'a str>) -> Option<String> {
    let Some(node) = node.as_object() else {
        return Some(format!("{path}: must be an object"));
    };
    if let Some(kinds) = node.get("type") {
        let is_known = |kind: &Value| kind.as_str().is_some_and(|kind| TYPES.contains(&kind));
        let is_known = match kinds {
            Value::Array(all) => !all.is_empty() && are_names(kinds) && all.iter().all(is_known),
            kind => is_known(kind),
        };
        if !is_known {
            return Some(format!("{path}.type: must be one of {}", TYPES.join(", ")));
        }
    }
    if let Some(said) = node.get("pattern") {
        let why = match said.as_str() {
            Some(said) if patterns.contains(said) => None,
            Some(_) if patterns.len() >= MOST_PATTERNS => {
                Some(format!("a schema can have at most {MOST_PATTERNS} of them"))
            }
            Some(said) => {
                patterns.insert(said);
                pattern(said).err()
            }
            None => Some("it is no text".to_owned()),
        };
        if let Some(why) = why {
            return Some(format!("{path}.pattern: {why}"));
        }
    }
    if node.get("required").is_some_and(|names| !are_names(names)) {
        return Some(format!(
            "{path}.required: must be a list of different names"
        ));
    }
    for limit in ["minLength", "maxLength", "minimum", "maximum"] {
        if node.get(limit).is_some_and(|limit| !limit.is_number()) {
            return Some(format!("{path}.{limit}: must be a number"));
        }
    }
    if let Some(choices) = node.get("enum")
        && (choices.as_array()).is_none_or(|all| all.len() > MOST_CHOICES)
    {
        return Some(format!(
            "{path}.enum: must be a list of at most {MOST_CHOICES} values"
        ));
    }
    if let Some(properties) = node.get("properties") {
        let Some(properties) = properties.as_object() else {
            return Some(format!("{path}.properties: must be an object"));
        };
        for (name, node) in properties {
            let at = below(path, format_args!(".properties.{name}"));
            let why = unusable_at(node, &at, patterns);
            if why.is_some() {
                return why;
            }
        }
    }
    match node.get("items") {
        Some(Value::Array(all)) => {
            for (at, node) in all.iter().enumerate() {
                let at = below(path, format_args!(".items[{at}]"));
                let why = unusable_at(node, &at, patterns);
                if why.is_some() {
                    return why;
                }
            }
        }
        Some(node) => {
            let at = below(path, format_args!(".items"));
            let why = unusable_at(node, &at, patterns);
            if why.is_some() {
                return why;
            }
        }
        None => {}
    }
    match node.get("additionalProperties") {
        None | Some(Value::Bool(_)) => None,
        Some(node) => {
            let at = below(path, format_args!(".additionalProperties"));
            unusable_at(node, &at, patterns)
        }
    }
}

/// Whether two values are the same, where 1 is 1.0.
pub(crate) fn is_same(one: &Value, other: &Value) -> bool {
    match (one, other) {
        (Value::Number(one), Value::Number(other)) => {
            one == other || one.as_f64() == other.as_f64()
        }
        (Value::Array(one), Value::Array(other)) => {
            one.len() == other.len()
                && one
                    .iter()
                    .zip(other)
                    .all(|(one, other)| is_same(one, other))
        }
        (Value::Object(one), Value::Object(other)) => {
            one.len() == other.len()
                && one
                    .iter()
                    .all(|(name, value)| other.get(name).is_some_and(|other| is_same(value, other)))
        }
        (one, other) => one == other,
    }
}

fn is_kind(value: &Value, kind: &str) -> bool {
    match kind {
        "null" => value.is_null(),
        "boolean" => value.is_boolean(),
        "string" => value.is_string(),
        "number" => value.is_number(),
        "integer" => value.as_f64().is_some_and(|number| number.fract() == 0.0),
        "array" => value.is_array(),
        "object" => value.is_object(),
        _ => false,
    }
}

fn kind_of(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

/// Somebody who compares data to a schema, and what they found.
#[derive(Default)]
struct Checking<'a> {
    patterns: HashMap<&'a str, Option<Regex>>,
    mistakes: Vec<String>,
    steps: usize,
}

impl<'a> Checking<'a> {
    fn is_over(&self) -> bool {
        self.mistakes.len() >= MOST_MISTAKES || self.steps > MOST_STEPS
    }

    /// Whether it can go on with so much more to look at.
    fn goes_on(&mut self, steps: usize) -> bool {
        self.steps = self.steps.saturating_add(steps);
        !self.is_over()
    }

    fn wrong(&mut self, path: &str, why: &str) {
        let told = format!("{path}: {why}");
        self.mistakes
            .push(told.chars().take(LONGEST_MISTAKE).collect());
    }

    fn matches(&mut self, said: &'a str, text: &str) -> bool {
        if !self.patterns.contains_key(said) {
            if !self.goes_on(STEPS_OF_A_PATTERN) {
                return false;
            }
            // Only so many are kept at once.
            if self.patterns.len() >= MOST_PATTERNS {
                self.patterns.clear();
            }
        }
        let made = self.patterns.entry(said);
        let made = made.or_insert_with(|| pattern(said).ok());
        made.as_ref().is_some_and(|made| made.is_match(text))
    }

    fn look(&mut self, schema: &'a Value, value: &Value, path: &str) {
        if !self.goes_on(1) {
            return;
        }
        let Some(schema) = schema.as_object() else {
            return;
        };
        if let Some(kinds) = schema.get("type") {
            let kinds: Vec<&str> = match kinds {
                Value::Array(kinds) => kinds.iter().filter_map(Value::as_str).collect(),
                kind => kind.as_str().into_iter().collect(),
            };
            if !kinds.iter().any(|kind| is_kind(value, kind)) {
                let why = format!(
                    "expected type {}, got {}",
                    kinds.join(" | "),
                    kind_of(value)
                );
                return self.wrong(path, &why);
            }
        }
        if let Some(choices) = schema.get("enum").and_then(Value::as_array)
            && self.goes_on(choices.len())
            && !choices.iter().any(|choice| is_same(value, choice))
        {
            let first = choices.iter().take(MOST_MISTAKES).map(Value::to_string);
            let first: Vec<String> = first.collect();
            self.wrong(path, &format!("expected one of [{}]", first.join(", ")));
        }
        let limit = |name: &str| schema.get(name).and_then(Value::as_f64);
        match value {
            Value::String(text) => {
                let length = text.encode_utf16().count();
                if let Some(least) = limit("minLength").filter(|least| (length as f64) < *least) {
                    let why = format!("string length {length} is less than minLength {least}");
                    self.wrong(path, &why);
                }
                if let Some(most) = limit("maxLength").filter(|most| (length as f64) > *most) {
                    let why = format!("string length {length} exceeds maxLength {most}");
                    self.wrong(path, &why);
                }
                if let Some(said) = schema.get("pattern").and_then(Value::as_str) {
                    if length > LONGEST_MATCHED {
                        let why = format!(
                            "string length {length} exceeds pattern validation limit \
                             {LONGEST_MATCHED}"
                        );
                        self.wrong(path, &why);
                    } else if !self.matches(said, text) {
                        self.wrong(path, &format!("string does not match pattern {said}"));
                    }
                }
            }
            Value::Number(number) => {
                let number = number.as_f64().unwrap_or_default();
                if let Some(least) = limit("minimum").filter(|least| number < *least) {
                    self.wrong(path, &format!("{number} is less than minimum {least}"));
                }
                if let Some(most) = limit("maximum").filter(|most| number > *most) {
                    self.wrong(path, &format!("{number} exceeds maximum {most}"));
                }
            }
            Value::Array(all) => {
                for (at, one) in all.iter().enumerate() {
                    if self.is_over() {
                        return;
                    }
                    let node = match schema.get("items") {
                        Some(Value::Array(items)) => items.get(at),
                        items => items,
                    };
                    let Some(node) = node else { break };
                    self.look(node, one, &below(path, format_args!("[{at}]")));
                }
            }
            Value::Object(all) => self.look_below(schema, all, path),
            Value::Null | Value::Bool(_) => {}
        }
    }

    fn look_below(&mut self, schema: &'a Map<String, Value>, all: &Map<String, Value>, path: &str) {
        let required = schema.get("required").and_then(Value::as_array);
        for name in required.into_iter().flatten().filter_map(Value::as_str) {
            if !self.goes_on(1) {
                return;
            }
            if !all.contains_key(name) {
                self.wrong(path, &format!("missing required property \"{name}\""));
            }
        }
        let known = schema.get("properties").and_then(Value::as_object);
        for (name, value) in all {
            if self.is_over() {
                return;
            }
            let at = below(path, format_args!(".{name}"));
            if let Some(node) = known.and_then(|known| known.get(name)) {
                self.look(node, value, &at);
                continue;
            }
            match schema.get("additionalProperties") {
                Some(Value::Bool(false)) => {
                    let why = format!("additional property \"{name}\" is not allowed");
                    self.wrong(&at, &why);
                }
                Some(node) => self.look(node, value, &at),
                None => {}
            }
        }
    }
}

impl<'a> Checking<'a> {
    /// What is wrong with some data, at most a few things.
    fn mistakes(&mut self, schema: &'a Value, data: &Value) -> Vec<String> {
        self.look(schema, data, "$");
        let mut mistakes = std::mem::take(&mut self.mistakes);
        if self.steps > MOST_STEPS {
            mistakes.push("$: there is too much to compare".to_owned());
        }
        mistakes
    }
}

/// Data that comes with a post, and what it has to be like.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Block {
    pub(crate) schema: SchemaRef,
    pub(crate) data: Value,
}

impl Block {
    pub(crate) fn stored(&self) -> Value {
        json!({ "schema": self.schema.name, "version": self.schema.version, "data": self.data })
    }

    fn read(said: Value) -> Option<Self> {
        let Value::Object(mut said) = said else {
            return None;
        };
        let (name, version) = (said.remove("schema")?, said.remove("version")?);
        let data = said.remove("data").filter(Value::is_object)?;
        let schema = SchemaRef {
            name: name
                .as_str()
                .filter(|name| is_schema_name(name))?
                .to_owned(),
            version: version.as_i64().filter(|version| is_version(*version))?,
        };
        said.is_empty().then_some(Self { schema, data })
    }

    /// `{ref, data}`, as one block can be said in short.
    fn read_short(said: Value) -> Option<Self> {
        let Value::Object(mut said) = said else {
            return None;
        };
        let schema = SchemaRef::read(said.remove("ref")?.as_str()?)?;
        let data = said.remove("data").filter(Value::is_object)?;
        said.is_empty().then_some(Self { schema, data })
    }
}

/// The data that is said to come with a post, which is not looked at yet.
pub(crate) fn said_blocks(
    blocks: Option<Vec<Value>>,
    short: Option<Value>,
) -> Result<Vec<Block>, ApiError> {
    let blocks = blocks.unwrap_or_default();
    if blocks.len() + usize::from(short.is_some()) > MOST_BLOCKS {
        return Err(refuse(
            format!("A post can have at most {MOST_BLOCKS} blocks"),
            json!({}),
        ));
    }
    let mut all = Vec::new();
    for (at, block) in blocks.into_iter().enumerate() {
        all.push(Block::read(block).ok_or_else(|| {
            wrong(&format!(
                "blocks[{at}] must have a schema, its version, and data that is an object"
            ))
        })?);
    }
    if let Some(short) = short {
        let why = "schema must have ref, such as finding@1, and data that is an object";
        all.push(Block::read_short(short).ok_or_else(|| wrong(why))?);
    }
    Ok(all)
}

pub(crate) fn refuse(why: String, details: Value) -> ApiError {
    ApiError::detailed(StatusCode::UNPROCESSABLE_ENTITY, why, NOT_VALID, details)
}

/// What a schema says, if the company has it.
pub(crate) async fn schema_named(
    state: &AppState,
    company: Uuid,
    at: &SchemaRef,
) -> Result<Option<Value>, ApiError> {
    if let Some(built_in) = built_in(at) {
        return Ok(Some(built_in.schema.clone()));
    }
    let found = state.store.post_schema(company, &at.name, at.version);
    Ok(found.await?.map(|found| found.schema))
}

/// Blocks as they are saved, if all are as they have to be.
pub(crate) async fn checked_blocks(
    state: &AppState,
    company: Uuid,
    blocks: &[Block],
) -> Result<Vec<Value>, ApiError> {
    if blocks.is_empty() {
        return Ok(Vec::new());
    }
    let stored: Vec<Value> = blocks.iter().map(Block::stored).collect();
    let size: usize = stored.iter().map(|block| block.to_string().len()).sum();
    if size > LARGEST_DATA {
        return Err(refuse(
            format!("The blocks of a post can have at most {LARGEST_DATA} bytes"),
            json!({}),
        ));
    }
    let place = place(company).await?;
    let mut known: HashMap<String, Value> = HashMap::new();
    for block in blocks {
        let Entry::Vacant(free) = known.entry(block.schema.to_string()) else {
            continue;
        };
        let Some(schema) = schema_named(state, company, &block.schema).await? else {
            let why = format!("Unknown schema '{}'", block.schema);
            return Err(refuse(
                why.clone(),
                json!({ "schema": free.key(), "errors": [why] }),
            ));
        };
        free.insert(schema);
    }
    let blocks = blocks.to_vec();
    let wrong = aside(place, move || {
        let mut checking = Checking::default();
        blocks.iter().find_map(|block| {
            let name = block.schema.to_string();
            let mistakes = checking.mistakes(known.get(&name)?, &block.data);
            (!mistakes.is_empty()).then_some((name, mistakes))
        })
    });
    match wrong.await? {
        None => Ok(stored),
        Some((name, mistakes)) => Err(refuse(
            format!(
                "Block '{name}' failed schema validation: {}",
                mistakes.join("; ")
            ),
            json!({ "schema": name, "errors": mistakes }),
        )),
    }
}

/// What is wrong with the first of these, unless any of them is as the schema
/// says: then nothing.
pub(crate) async fn none_is_right(
    company: Uuid,
    schema: Value,
    all: Vec<Value>,
) -> Result<Vec<String>, ApiError> {
    let place = place(company).await?;
    aside(place, move || {
        let mut checking = Checking::default();
        let mut first = Vec::new();
        for data in &all {
            let mistakes = checking.mistakes(&schema, data);
            if mistakes.is_empty() {
                return mistakes;
            }
            if first.is_empty() {
                first = mistakes;
            }
        }
        first
    })
    .await
}

/// The schema of a result that somebody names, if the company has it.
pub(crate) async fn known_schema(
    state: &AppState,
    company: Uuid,
    said: &str,
) -> Result<String, ApiError> {
    let refuse = |why: String, code: &str| {
        ApiError::detailed(StatusCode::UNPROCESSABLE_ENTITY, why, code, json!({}))
    };
    let at = SchemaRef::read(said);
    let at = at.ok_or_else(|| refuse(invalid_ref(said), "invalid_schema_ref"))?;
    match schema_named(state, company, &at).await? {
        Some(_) => Ok(at.to_string()),
        None => Err(refuse(format!("Unknown schema '{at}'"), "schema_not_found")),
    }
}

/// The result of a task: what was said with the end of it, together with
/// `data`, if that is what the task asks for.
pub(crate) async fn result_blocks(
    state: &AppState,
    company: Uuid,
    asked: Option<&str>,
    (data, said, mut blocks): (Option<Value>, Option<String>, Vec<Block>),
) -> Result<Vec<Value>, ApiError> {
    let said = match said {
        Some(said) => {
            let at = SchemaRef::read(&said);
            Some(at.ok_or_else(|| wrong(&invalid_ref(&said)))?)
        }
        None => None,
    };
    let asked = asked.and_then(SchemaRef::read);
    if let (Some(asked), Some(said)) = (&asked, &said)
        && asked != said
    {
        return Err(ApiError::detailed(
            StatusCode::CONFLICT,
            format!("The task asks for a result like '{asked}', not like '{said}'"),
            "result_schema_mismatch",
            json!({ "requiredResultSchema": asked.to_string() }),
        ));
    }
    let Some(schema) = asked.or(said) else {
        if data.is_some() {
            return Err(wrong(
                "Say in resultSchema what data is like, as the task does not ask for any",
            ));
        }
        return checked_blocks(state, company, &blocks).await;
    };
    let missing = |why: String| {
        ApiError::detailed(
            StatusCode::UNPROCESSABLE_ENTITY,
            why.clone(),
            "result_schema_validation_failed",
            json!({ "schema": schema.to_string(), "errors": [why] }),
        )
    };
    if let Some(data) = data {
        if !data.is_object() {
            return Err(wrong("data must be an object"));
        }
        // Else it would not be clear which of the two is the result.
        blocks.retain(|block| block.schema != schema);
        let schema = schema.clone();
        blocks.push(Block { schema, data });
    } else if !blocks.iter().any(|block| block.schema == schema) {
        return Err(missing(format!(
            "The task asks for a result like '{schema}' in data"
        )));
    }
    let checked = checked_blocks(state, company, &blocks).await;
    checked.map_err(|err| match err {
        ApiError::Detailed {
            status,
            message,
            code,
            details,
        } if code == NOT_VALID => {
            let code = "result_schema_validation_failed";
            ApiError::detailed(status, message, code, details)
        }
        err => err,
    })
}

/// Blocks as they are saved, in words, where nothing else is said.
pub(crate) fn in_words(blocks: &[Value]) -> Option<String> {
    let one = |block: &Value| {
        let name = block["schema"].as_str().unwrap_or_default();
        // As where the data itself is told. Words would not show it as a secret.
        let data = redact_value(&block["data"]);
        let short = data.to_string();
        let data = if short.len() > LARGEST_LAID_OUT {
            short
        } else {
            serde_json::to_string_pretty(&data).unwrap_or(short)
        };
        format!("```json schema={name}@{}\n{data}\n```", block["version"])
    };
    let all: Vec<String> = blocks.iter().map(one).collect();
    (!all.is_empty()).then(|| all.join("\n\n"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_schema_is_named_with_its_version() {
        let at = SchemaRef::read(" finding@12 ").unwrap();
        assert_eq!((at.name.as_str(), at.version), ("finding", 12));
        assert_eq!(at.to_string(), "finding@12");
        for wrong in [
            "finding",
            "finding@",
            "finding@0",
            "finding@+1",
            "finding@1.0",
            "Finding@1",
            "@1",
            "a b@1",
            "-a@1",
            "a@99999999999999999999",
            "a@2147483648",
        ] {
            assert!(SchemaRef::read(wrong).is_none(), "{wrong}");
        }
    }

    #[test]
    fn patterns_mean_what_they_do_in_javascript() {
        for (said, text, is) in [
            (r"^\d+$", "12", true),
            (r"^\d+$", "\u{0661}", false),
            (r"^[\d.-]+$", "1.2-3", true),
            (r"^\w+$", "aé", false),
            (r"^[^\W_]+$", "a1", true),
            (r"^[^\W_]+$", "a_", false),
            (r"\bfoo\b", "a foo", true),
            (r"^[a[]+$", "a[", true),
            (r"^[a&&b]+$", "a&b", true),
            (r"^https?:\/\/", "https://x", true),
            (r"^(?:ab|a)+$", "abab", true),
            (r"^(?<year>\d{4})$", "2026", true),
            (r"^.$", "é", true),
            (r"^.$", "\r", false),
            (r"^.$", "\u{2028}", false),
            (r"^\s$", "\u{feff}", true),
            (r"^\s$", "\u{85}", false),
            (r"^[^\s]$", "\u{85}", true),
            (r"^\S$", "\u{a0}", false),
            (r"^\x41\u0042$", "AB", true),
            (r"^[a-c-e]+$", "b-e", true),
            (r"^[a-c-e]+$", "d", false),
            (r"^[-a]+$", "-a", true),
            (r"^[a-]+$", "-a", true),
            (r"^[\w-]+$", "a-b", true),
            (r"^[\w.-]+@[\w-]+$", "a.b@c", true),
            (r"^[+\-*/]$", "-", true),
            (r"^[.]$", "a", false),
            (r"^[\]\\]+$", "]\\", true),
            (r"a\Bb", "ab", true),
            (r"a\B", "a", false),
            (r"^a{2,3}?$", "aa", true),
            (r"^\$\{x\}$", "${x}", true),
            (r"^a]}$", "a]}", true),
            (r"^\<$", "<", true),
            (r"^#é $", "#é ", true),
        ] {
            let made = pattern(said).unwrap_or_else(|why| panic!("{said}: {why}"));
            assert_eq!(made.is_match(text), is, "{said} {text}");
        }
        for wrong in [
            r"(a)\1",
            r"(?=a)",
            r"(?!a)b",
            r"(?<=a)b",
            r"(?i)a",
            r"[]",
            r"[^]",
            r"[a--b]",
            r"a\",
            r"(",
            r"[a",
            r"\Aa",
            r"^[+-\d]+$",
            r"[\w-.]",
            r"[\d-a]",
            r"[c-a]",
            r"[\b]",
            r"\pL",
            r"\p{L}",
            r"\a",
            r"\0",
            r"\cA",
            r"\x4",
            r"\x{41}",
            r"\u{41}",
            r"\ud800",
            r"a{,5}",
            r"a{x}",
            r"a{2",
            r"a**",
            r"a{2}{3}",
            r"*a",
            r"^*",
            r"(?P<a>b)",
            r"(?<a.b>x)",
            r"(?<1a>x)",
            r"(?<>x)",
            r"(?<a",
            r"(?:(?:a{1000}){1000}){1000}",
        ] {
            assert!(pattern(wrong).is_err(), "{wrong}");
        }
        assert!(pattern(&"a".repeat(LONGEST_PATTERN + 1)).is_err());
    }

    fn mistakes(schema: &Value, data: &Value) -> Vec<String> {
        Checking::default().mistakes(schema, data)
    }

    #[test]
    fn nobody_is_kept_busy_for_long() {
        let many = |count: usize| {
            let one = |at: usize| {
                (
                    format!("a{at}"),
                    json!({ "pattern": format!("^a{{{at}}}$") }),
                )
            };
            json!({ "properties": (0..count).map(one).collect::<Map<_, _>>() })
        };
        assert_eq!(unusable(&many(MOST_PATTERNS)), None);
        assert!(unusable(&many(MOST_PATTERNS + 1)).is_some());
        // One that is there again counts once.
        let same: Vec<Value> = vec![json!({ "pattern": "^a$" }); 500];
        assert_eq!(unusable(&json!({ "items": same })), None);

        let choices: Vec<usize> = (0..MOST_CHOICES).collect();
        let schema = json!({ "items": { "enum": choices } });
        assert_eq!(unusable(&schema), None);
        assert!(mistakes(&schema, &json!(vec![999; 500])).is_empty());
        assert_eq!(
            mistakes(&schema, &json!(vec![999; 5000])),
            ["$: there is too much to compare"]
        );
        // The same holds for all that comes with one post.
        let mut checking = Checking::default();
        let some = json!(vec![999; 700]);
        assert!(checking.mistakes(&schema, &some).is_empty());
        assert!(!checking.mistakes(&schema, &some).is_empty());
    }

    #[tokio::test]
    async fn one_company_does_not_keep_others_waiting() {
        let company = Uuid::new_v4();
        let mut held = Vec::new();
        for _ in 0..AT_ONCE_FOR_ONE {
            held.push(place(company).await.unwrap());
        }
        for _ in held.len()..MOST_IN_LINE {
            tokio::spawn(place(company));
        }
        while Arc::strong_count(&LINES.lock().unwrap()[&company]) <= MOST_IN_LINE {
            tokio::task::yield_now().await;
        }
        let refused = place(company).await.err().unwrap();
        assert_eq!(refused.status(), StatusCode::TOO_MANY_REQUESTS);
        assert!(place(Uuid::new_v4()).await.is_ok());
    }

    #[test]
    fn data_in_words_shows_no_secret_and_stays_short() {
        let block = |data: Value| [json!({ "schema": "a", "version": 1, "data": data })];
        let told = in_words(&block(json!({ "password": "hunter2hunter2", "b": 1 }))).unwrap();
        assert!(
            !told.contains("hunter2") && told.contains("\"b\": 1"),
            "{told}"
        );
        let deep = (0..100).fold(json!(1), |inner, _| json!([inner]));
        let told = in_words(&block(json!({ "a": vec![deep; 100] }))).unwrap();
        assert!(told.len() < 30_000, "{}", told.len());
        assert_eq!(in_words(&[]), None);
    }

    #[test]
    fn data_is_compared_to_its_schema() {
        let schema = json!({
            "type": "object",
            "required": ["a"],
            "additionalProperties": false,
            "properties": {
                "a": { "type": ["string", "null"], "minLength": 2, "maxLength": 3 },
                "b": { "type": "integer", "minimum": 1, "maximum": 5 },
                "c": { "enum": [1, "x", { "y": [1] }] },
                "d": { "type": "array", "items": { "type": "boolean" } },
                "e": { "additionalProperties": { "type": "number" } },
                "f": { "type": "array", "items": [{ "type": "string" }] },
            },
        });
        assert_eq!(unusable(&schema), None);
        for right in [
            json!({ "a": "ab" }),
            json!({ "a": null, "b": 5.0, "c": 1.0 }),
            json!({ "a": "ab", "c": { "y": [1] }, "d": [true, false] }),
            json!({ "a": "ab", "e": { "z": 1.5 }, "f": ["x", 1] }),
        ] {
            assert!(mistakes(&schema, &right).is_empty(), "{right}");
        }
        for (wrong, why) in [
            (json!([]), "$: expected type object, got array"),
            (json!({}), "$: missing required property \"a\""),
            (
                json!({ "a": 1 }),
                "$.a: expected type string | null, got number",
            ),
            (
                json!({ "a": "a" }),
                "$.a: string length 1 is less than minLength 2",
            ),
            (
                json!({ "a": "abcd" }),
                "$.a: string length 4 exceeds maxLength 3",
            ),
            (
                json!({ "a": "ab", "b": 1.5 }),
                "$.b: expected type integer, got number",
            ),
            (
                json!({ "a": "ab", "b": 0 }),
                "$.b: 0 is less than minimum 1",
            ),
            (json!({ "a": "ab", "b": 6 }), "$.b: 6 exceeds maximum 5"),
            (
                json!({ "a": "ab", "d": [true, 1] }),
                "$.d[1]: expected type boolean, got number",
            ),
            (
                json!({ "a": "ab", "e": { "z": "" } }),
                "$.e.z: expected type number, got string",
            ),
            (
                json!({ "a": "ab", "x": 1 }),
                "$.x: additional property \"x\" is not allowed",
            ),
        ] {
            assert_eq!(mistakes(&schema, &wrong), [why], "{wrong}");
        }
        let all = json!({ "type": "array", "items": { "type": "string" } });
        let many = mistakes(&all, &json!(vec![1; 5000]));
        assert_eq!(many.len(), MOST_MISTAKES);
    }

    #[test]
    fn what_a_schema_cannot_say() {
        for one in BUILT_IN.iter() {
            assert_eq!(unusable(&one.schema), None, "{}", one.name);
        }
        for wrong in [
            json!([]),
            json!({ "type": "text" }),
            json!({ "type": [] }),
            json!({ "pattern": 1 }),
            json!({ "type": ["string", "string"] }),
            json!({ "required": "a" }),
            json!({ "required": ["a", 1] }),
            json!({ "required": ["a", "a"] }),
            json!({ "minLength": "2" }),
            json!({ "maximum": null }),
            json!({ "enum": "a" }),
            json!({ "enum": vec![1; MOST_CHOICES + 1] }),
            json!({ "properties": { "a": { "pattern": "(" } } }),
            json!({ "properties": [] }),
            json!({ "items": [{ "pattern": "(" }] }),
            json!({ "additionalProperties": { "items": { "type": "x" } } }),
            json!({ "description": "x".repeat(LARGEST_SCHEMA) }),
        ] {
            assert!(unusable(&wrong).is_some(), "{wrong}");
        }
    }

    #[test]
    fn blocks_are_read_strictly() {
        let right = json!({ "schema": "finding", "version": 1, "data": {} });
        let short = json!({ "ref": "finding@1", "data": {} });
        let all = said_blocks(Some(vec![right.clone()]), Some(short)).unwrap();
        assert_eq!(all[0], all[1]);
        assert_eq!(all[0].stored(), right);
        for wrong in [
            json!({ "schema": "finding", "version": 1 }),
            json!({ "schema": "finding", "version": 1, "data": [] }),
            json!({ "schema": "finding", "version": 0, "data": {} }),
            json!({ "schema": "F", "version": 1, "data": {} }),
            json!({ "schema": "finding", "version": 1, "data": {}, "more": 1 }),
            json!("finding"),
        ] {
            assert!(
                said_blocks(Some(vec![wrong.clone()]), None).is_err(),
                "{wrong}"
            );
        }
        assert!(said_blocks(None, Some(json!({ "ref": "finding", "data": {} }))).is_err());
        assert!(said_blocks(Some(vec![right; MOST_BLOCKS + 1]), None).is_err());
    }
}
