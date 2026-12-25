//! A company as a package of files (P79): Markdown for people, and
//! `.paperclip.yaml` for what only a server needs. Mirrors
//! `buildManifestFromPackageFiles` of TS `services/company-portability.ts`,
//! `portable-path.ts` and `catalog-provenance.ts`.
//!
//! The files are only read here. Whether something in them may be brought in is
//! decided where they are used, as for a manifest that is sent as such.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::str::FromStr;

use axum::http::{StatusCode, Uri};
use paperclip_domain::AgentRole;
use serde_json::{Map, Number, Value, json};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

use super::skill_publish::normalize_agent_url_key as url_key;
use crate::error::ApiError;
use crate::routes_access::PERMISSION_KEYS;

/// What this server writes and reads.
const VERSION: i64 = 7;
/// What a package is of that does not say so.
const VERSION_UNSAID: i64 = 5;
const LABEL_COLOR: &str = "#6366f1";
const ANY_BYTES: &str = "application/octet-stream";
/// How deep settings go. The reader calls itself for each level.
const DEEPEST: usize = 64;
/// How long a name that others refer to may be. It is said again and again.
const LONGEST_SLUG: usize = 200;
pub(crate) const LONGEST_PATH: usize = 1000;
/// How many agents one import makes at most. Each has files of its own.
const MOST_AGENTS: usize = 1000;
/// The same of projects, and of goals.
const MOST_PROJECTS: usize = 1000;
pub(crate) const MOST_TASKS: usize = 20_000;
/// Comments, documents, workspaces and all else that settings have many of.
/// Little of it becomes a lot, as what is not said is written down too.
const MOST_PARTS: usize = 250_000;
/// Those, and each single thing that settings say.
const MOST_VALUES: usize = 2_000_000;
/// Of all files together. Most of it is what comments say.
pub(crate) const LARGEST_SETTINGS: usize = 64 * 1024 * 1024;
/// Of what stands above the text of one Markdown file.
pub(crate) const LARGEST_HEAD: usize = 256 * 1024;
/// Of a list or an object that is written as JSON. It is read at once.
const LARGEST_INLINE: usize = 1024 * 1024;
const MOST_INPUTS: usize = 10_000;
/// All files of all skills. One is of each skill that it is below.
pub(crate) const MOST_SKILL_FILES: usize = 100_000;
/// How many files the company may name. Each is looked for.
const MOST_INCLUDES: usize = 10_000;
pub(crate) const MOST_WARNINGS: usize = 500;
/// Up to here a number of JavaScript is exact.
const LARGEST_WHOLE: f64 = 9_007_199_254_740_992.0;

pub(crate) const COMPANY: &str = "COMPANY.md";
const AGENT: &str = "AGENTS.md";
const PROJECT: &str = "PROJECT.md";
const TASK: &str = "TASK.md";
const SKILL: &str = "SKILL.md";

/// What is in the files of a package.
#[derive(Debug)]
pub(crate) struct Package {
    pub manifest: Value,
    pub warnings: Vec<String>,
}

fn invalid(message: impl Into<String>) -> ApiError {
    ApiError::validation(message.into())
}

/// What is odd about a package, up to a number of it.
#[derive(Debug, Default)]
pub(crate) struct Warnings {
    pub all: Vec<String>,
    left_out: usize,
}

impl Warnings {
    pub(crate) fn push(&mut self, warning: String) {
        if self.all.len() < MOST_WARNINGS {
            self.all.push(warning);
        } else {
            self.left_out += 1;
        }
    }

    pub(crate) fn told(mut self) -> Vec<String> {
        if self.left_out > 0 {
            self.all
                .push(format!("{} more warnings are left out.", self.left_out));
        }
        self.all
    }
}

/// See that others can refer to something by this name.
pub(crate) fn require_slug(slug: &str, of: &str) -> Result<(), ApiError> {
    if slug.len() > LONGEST_SLUG {
        return Err(invalid(format!(
            "The slug of {of} is longer than {LONGEST_SLUG} bytes"
        )));
    }
    // An agent has a folder with this name.
    if slug.contains(['/', '\\']) || slug.chars().any(char::is_control) {
        return Err(invalid(format!(
            "The slug of {of} has a slash or a control character in it"
        )));
    }
    Ok(())
}

/// Which slugs of one kind there are, and of which files.
struct Slugs {
    kind: &'static str,
    seen: BTreeMap<String, String>,
}

impl Slugs {
    fn of(kind: &'static str) -> Self {
        let seen = BTreeMap::new();
        Self { kind, seen }
    }

    /// See that this one is new, as nobody could say otherwise which is meant.
    /// It comes before the settings of a slug are read: those may be large, and
    /// would be read for each file that has it.
    fn take(&mut self, slug: &str, path: &str) -> Result<(), ApiError> {
        require_slug(slug, path)?;
        match self.seen.insert(slug.to_owned(), path.to_owned()) {
            None => Ok(()),
            Some(other) => Err(invalid(format!(
                "{other} and {path} are both the {} \"{slug}\". Give one of them another slug.",
                self.kind
            ))),
        }
    }
}

/// A path inside of the package. It never leads out of it.
pub(crate) fn clean_path(raw: &str) -> String {
    let raw = raw.replace('\\', "/");
    let mut parts = Vec::new();
    for part in raw.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            _ => parts.push(part),
        }
    }
    parts.join("/")
}

/// The files with clean paths, from the folder that the package is in.
pub(crate) fn from_root(files: Map<String, Value>, root: Option<&str>) -> Map<String, Value> {
    let root = root.map(clean_path).filter(|root| !root.is_empty());
    let mut all = Map::new();
    for (path, content) in files {
        let mut path = clean_path(&path);
        if let Some(root) = &root {
            let below = path.strip_prefix(root.as_str());
            if let Some(below) = below.and_then(|rest| rest.strip_prefix('/')) {
                path = below.to_owned();
            } else if &path == root {
                continue;
            }
        }
        if !path.is_empty() {
            all.insert(path, content);
        }
    }
    all
}

fn is_named(path: &str, name: &str) -> bool {
    let rest = path.strip_suffix(name);
    rest.is_some_and(|rest| rest.is_empty() || rest.ends_with('/'))
}

/// The file that makes these files a package.
fn company_file(files: &Map<String, Value>) -> Option<&str> {
    if files.get(COMPANY).is_some_and(Value::is_string) {
        return Some(COMPANY);
    }
    let mut all = files.keys().map(String::as_str);
    all.find(|path| is_named(path, COMPANY))
}

/// Whether these files, with clean paths, are a package.
pub(crate) fn is_package(files: &Map<String, Value>) -> bool {
    company_file(files).is_some()
}

fn folder_of(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(folder, _)| folder)
}

fn name_of(path: &str) -> &str {
    path.rsplit_once('/').map_or(path, |(_, name)| name)
}

// -- settings ----------------------------------------------------------------

#[derive(Clone, Copy)]
struct Line<'t> {
    indent: usize,
    content: &'t str,
}

/// What the settings of one package may still have. It is counted while they are
/// read, as they take much more room in memory than in a file.
#[derive(Debug)]
struct Room {
    bytes: usize,
    parts: usize,
    values: usize,
}

impl Default for Room {
    fn default() -> Self {
        Self {
            bytes: LARGEST_SETTINGS,
            parts: MOST_PARTS,
            values: MOST_VALUES,
        }
    }
}

fn take(room: &mut usize, count: usize, most: usize, what: &str) -> Result<(), ApiError> {
    let left = room.checked_sub(count);
    *room = left.ok_or_else(|| {
        invalid(format!(
            "The settings of the package have more than {most} {what}"
        ))
    })?;
    Ok(())
}

impl Room {
    fn take_bytes(&mut self, count: usize) -> Result<(), ApiError> {
        take(&mut self.bytes, count, LARGEST_SETTINGS, "bytes")
    }

    fn take_parts(&mut self, count: usize) -> Result<(), ApiError> {
        take(&mut self.parts, count, MOST_PARTS, "parts")
    }

    fn take_values(&mut self, count: usize) -> Result<(), ApiError> {
        take(&mut self.values, count, MOST_VALUES, "values")
    }
}

/// The part of YAML that packages are written in (TS `parseYamlFile`). It is
/// not all of YAML on purpose, as another reader would find other values.
struct Reader<'t, 'r> {
    lines: Vec<Line<'t>>,
    at: usize,
    room: &'r mut Room,
}

fn settings(raw: &str, room: &mut Room) -> Result<Value, ApiError> {
    room.take_bytes(raw.len())?;
    let lines = raw.split('\n').map(|line| Line {
        indent: line.len() - line.trim_start_matches(' ').len(),
        content: line.trim(),
    });
    let lines = lines.filter(|line| !line.content.is_empty() && !line.content.starts_with('#'));
    // Each line says something. One more tells that there are too many.
    let lines: Vec<_> = lines.take(room.values + 1).collect();
    room.take_values(lines.len())?;
    let Some(indent) = lines.first().map(|line| line.indent) else {
        return Ok(json!({}));
    };
    let mut reader = Reader { lines, at: 0, room };
    let value = reader.block(indent, 0)?;
    Ok(if value.is_object() { value } else { json!({}) })
}

impl<'t> Reader<'t, '_> {
    /// The next line, when it fits.
    fn next(&self, fits: impl Fn(&Line<'t>) -> bool) -> Option<Line<'t>> {
        self.lines.get(self.at).copied().filter(fits)
    }

    fn block(&mut self, indent: usize, depth: usize) -> Result<Value, ApiError> {
        if depth > DEEPEST {
            return Err(invalid(format!(
                "The settings of the package go deeper than {DEEPEST} levels"
            )));
        }
        let Some(first) = self.next(|line| line.indent >= indent) else {
            return Ok(json!({}));
        };
        if first.indent == indent && first.content.starts_with('-') {
            return self.list(indent, depth);
        }
        let mut all = Map::new();
        while let Some(line) = self.next(|line| line.indent >= indent) {
            self.at += 1;
            // Another indent belongs to nothing.
            let parts = line.content.split_once(':');
            let Some((key, rest)) =
                parts.filter(|(key, _)| line.indent == indent && !key.is_empty())
            else {
                continue;
            };
            let value = match rest.trim() {
                "" => self.block(indent + 2, depth + 1)?,
                rest => self.scalar(rest)?,
            };
            if value.is_object() {
                self.room.take_parts(1)?;
            }
            all.insert(key.trim().to_owned(), value);
        }
        Ok(Value::Object(all))
    }

    fn list(&mut self, indent: usize, depth: usize) -> Result<Value, ApiError> {
        let mut all = Vec::new();
        while let Some(line) = self.next(|line| line.indent == indent) {
            let Some(rest) = line.content.strip_prefix('-').map(str::trim) else {
                break;
            };
            self.at += 1;
            self.room.take_parts(1)?;
            if rest.is_empty() {
                all.push(self.block(indent + 2, depth + 1)?);
                continue;
            }
            let parts = rest.split_once(':');
            let parts =
                parts.filter(|(key, _)| !key.is_empty() && !rest.starts_with(['"', '{', '[']));
            let Some((key, value)) = parts else {
                all.push(self.scalar(rest)?);
                continue;
            };
            let value = self.scalar(value.trim())?;
            let mut one = Map::from_iter([(key.trim().to_owned(), value)]);
            if self.next(|next| next.indent > indent).is_some()
                && let Value::Object(more) = self.block(indent + 2, depth + 1)?
            {
                one.extend(more);
            }
            all.push(Value::Object(one));
        }
        Ok(Value::Array(all))
    }

    /// What stands on one line. Lists and objects may do so too, as JSON.
    fn scalar(&mut self, raw: &str) -> Result<Value, ApiError> {
        let is_many = raw.starts_with(['[', '{']);
        if is_many && raw.len() > LARGEST_INLINE {
            return Err(invalid(format!(
                "A line in the settings of the package has more than {LARGEST_INLINE} bytes of JSON"
            )));
        }
        let value = scalar(raw);
        if is_many {
            self.room.take_values(values(&value))?;
            self.room.take_parts(parts(&value))?;
        }
        Ok(value)
    }
}

/// How many things something says.
fn values(value: &Value) -> usize {
    match value {
        Value::Array(all) => all.len() + all.iter().map(values).sum::<usize>(),
        Value::Object(all) => all.len() + all.values().map(values).sum::<usize>(),
        _ => 0,
    }
}

fn scalar(raw: &str) -> Value {
    match raw {
        "null" | "~" => return Value::Null,
        "true" => return json!(true),
        "false" => return json!(false),
        _ => {}
    }
    if let Some(number) = number(raw) {
        return number;
    }
    if raw.starts_with(['"', '[', '{'])
        && let Ok(value) = serde_json::from_str(raw)
    {
        return value;
    }
    json!(raw)
}

fn number(raw: &str) -> Option<Value> {
    let digits = |text: &str| !text.is_empty() && text.bytes().all(|sign| sign.is_ascii_digit());
    let plain = raw.strip_prefix('-').unwrap_or(raw);
    let is_number = match plain.split_once('.') {
        Some((whole, part)) => digits(whole) && digits(part),
        None => digits(plain),
    };
    let number = raw.parse::<f64>().ok().filter(|_| is_number)?;
    if number.fract() == 0.0 && number.abs() < LARGEST_WHOLE {
        return Some(json!(number as i64));
    }
    Some(Number::from_f64(number).map_or(Value::Null, Value::Number))
}

/// The head of a Markdown file, when it has one, and its text.
fn halves(raw: &str) -> (Option<&str>, &str) {
    let rest = raw.strip_prefix("---\n");
    match rest.and_then(|rest| rest.split_once("\n---\n")) {
        Some((head, body)) => (Some(head.trim()), body.trim()),
        None => (None, raw.trim()),
    }
}

/// The settings at the head of a Markdown file, and its text.
fn document(raw: &str, room: &mut Room) -> Result<(Value, String), ApiError> {
    let raw = raw.replace("\r\n", "\n");
    let (head, body) = halves(&raw);
    let head = head.unwrap_or_default();
    if head.len() > LARGEST_HEAD {
        return Err(invalid(format!(
            "The settings above a text have more than {LARGEST_HEAD} bytes"
        )));
    }
    Ok((settings(head, room)?, body.to_owned()))
}

/// Only the settings of a Markdown file. What was read before can be read again.
pub(crate) fn settings_of(raw: &str) -> Value {
    let read = document(raw, &mut Room::default());
    read.map_or(Value::Null, |(settings, _)| settings)
}

/// The settings of a package that stand in a file of their own.
pub(crate) fn settings_in(raw: &str) -> Value {
    settings(raw, &mut Room::default()).unwrap_or_default()
}

/// Only the text of a Markdown file. Its settings are not read again.
pub(crate) fn text_below(raw: &str) -> String {
    let raw = raw.replace("\r\n", "\n");
    halves(&raw).1.to_owned()
}

// -- fields --------------------------------------------------------------------

pub(crate) fn text(value: &Value) -> Option<String> {
    let text = value.as_str().map(str::trim);
    text.filter(|text| !text.is_empty()).map(str::to_owned)
}

pub(crate) fn whole(value: &Value) -> Option<i64> {
    // `7.0` is one too.
    let number = value.as_f64()?;
    let is_whole = number.fract() == 0.0 && number.abs() < LARGEST_WHOLE;
    is_whole.then_some(number as i64)
}

fn natural(value: &Value) -> Option<i64> {
    whole(value).filter(|number| *number >= 0)
}

/// Null for what is no object.
fn record(value: &Value) -> Value {
    if value.is_object() {
        value.clone()
    } else {
        Value::Null
    }
}

pub(crate) fn items(value: &Value) -> impl Iterator<Item = &Value> {
    value.as_array().into_iter().flatten()
}

fn entries(value: &Value) -> impl Iterator<Item = (&String, &Value)> {
    value.as_object().into_iter().flatten()
}

/// Every text once, in the order that they are in.
pub(crate) fn texts(value: &Value) -> Vec<String> {
    let mut seen = HashSet::new();
    let all = items(value).filter_map(text);
    all.filter(|text| seen.insert(text.clone())).collect()
}

fn key_or(first: Option<&str>, or: &str, last: &str) -> String {
    let key = first.and_then(url_key).or_else(|| url_key(or));
    key.unwrap_or_else(|| last.to_owned())
}

/// A list that somebody may have written wrongly. `None` when there is nothing
/// to read.
fn list_of<'v>(value: &'v Value, warnings: &mut Warnings, (of, what): (&str, &str)) -> &'v [Value] {
    if value.is_null() {
        return &[];
    }
    if let Some(all) = value.as_array() {
        return all;
    }
    warnings.push(format!(
        "{of} {what}s were ignored because they are not an array."
    ));
    &[]
}

// -- parts of the company --------------------------------------------------------

fn sidebar(value: &Value) -> Value {
    let (agents, projects) = (texts(&value["agents"]), texts(&value["projects"]));
    if agents.is_empty() && projects.is_empty() {
        return Value::Null;
    }
    json!({ "agents": agents, "projects": projects })
}

pub(crate) fn labels(value: &Value) -> Vec<Value> {
    let mut all = Vec::new();
    let mut seen = HashSet::new();
    let mut add = |name: Option<String>, color: &Value| {
        if let Some(name) = name.filter(|name| seen.insert(name.clone())) {
            let color = text(color).unwrap_or_else(|| LABEL_COLOR.to_owned());
            all.push((name, color));
        }
    };
    for one in items(value).filter(|one| one.is_object()) {
        add(text(&one["name"]), &one["color"]);
    }
    // People may write names with their colors.
    for (name, one) in entries(value) {
        let color = if one.is_object() { &one["color"] } else { one };
        add(text(&json!(name)), color);
    }
    all.sort_by_cached_key(|(name, _)| (name.to_lowercase(), name.clone()));
    let all = all.into_iter();
    all.map(|(name, color)| json!({ "name": name, "color": color }))
        .collect()
}

fn hash(value: &Value) -> Option<String> {
    text(value).map(|hash| hash.to_lowercase())
}

fn content_type(value: &Value) -> String {
    text(value).unwrap_or_else(|| ANY_BYTES.to_owned())
}

fn blobs(value: &Value) -> Vec<Value> {
    let mut seen = HashSet::new();
    let all = items(value).filter_map(|one| {
        let hash = hash(&one["sha256"])?;
        let size = natural(&one["byteSize"])?;
        seen.insert(hash.clone()).then(|| {
            let kind = content_type(&one["contentType"]);
            json!({ "sha256": hash, "byteSize": size, "contentType": kind })
        })
    });
    all.collect()
}

pub(crate) fn embedded_assets(value: &Value) -> Vec<Value> {
    let mut seen = HashSet::new();
    let all = items(value).filter_map(|one| {
        let (id, sha256) = (hash(&one["assetId"])?, hash(&one["sha256"])?);
        if !seen.insert(id.clone()) {
            return None;
        }
        let mut asset = json!({
            "assetId": id,
            "sha256": sha256,
            "contentType": content_type(&one["contentType"]),
            "originalFilename": text(&one["originalFilename"]),
        });
        let owners = texts(&one["ownedBy"]);
        if !owners.is_empty() {
            asset["ownedBy"] = json!(owners);
        }
        Some(asset)
    });
    all.collect()
}

fn env_inputs(settings: &Value, agent: Option<&str>, project: Option<&str>) -> Vec<Value> {
    let all = entries(&settings["inputs"]["env"]).filter(|(_, one)| one.is_object());
    // One more tells that there are too many.
    let all = all.take(MOST_INPUTS + 1);
    let either = |value: &Value, special: &'static str, usual: &'static str| {
        if value == special { special } else { usual }
    };
    let all = all.map(|(key, one)| {
        json!({
            "key": key,
            "description": text(&one["description"]),
            "agentSlug": agent,
            "projectSlug": project,
            "kind": either(&one["kind"], "plain", "secret"),
            "requirement": either(&one["requirement"], "required", "optional"),
            "defaultValue": one["default"].as_str(),
            "portability": either(&one["portability"], "system_dependent", "portable"),
        })
    });
    all.collect()
}

fn once_each(inputs: Vec<Value>) -> Vec<Value> {
    let mut seen = HashSet::new();
    let word = |one: &Value, key: &str| one[key].as_str().unwrap_or_default().to_owned();
    let first = inputs.into_iter().filter(|one| {
        let key = word(one, "key").to_uppercase();
        seen.insert((word(one, "agentSlug"), word(one, "projectSlug"), key))
    });
    first.collect()
}

fn agent(
    (path, head): (&str, &Value),
    all: &Value,
    slugs: &mut Slugs,
    warnings: &mut Warnings,
) -> Result<(Value, Vec<Value>), ApiError> {
    let usual = key_or(None, name_of(folder_of(path)), "agent");
    let slug = text(&head["slug"]).unwrap_or(usual);
    slugs.take(&slug, path)?;
    let more = &all[&slug];
    let adapter = &more["adapter"];
    let runner = &adapter["runner"];
    let is_known = |runner: &str| ["auto", "paperclip", "legacy"].contains(&runner);
    if adapter.get("runner").is_some() && !runner.as_str().is_some_and(is_known) {
        return Err(ApiError::detailed(
            StatusCode::UNPROCESSABLE_ENTITY,
            format!("Invalid runner choice for agent {slug}. Use auto, paperclip, or legacy."),
            "agent_runner_choice_invalid",
            json!({ "field": format!("agents.{slug}.adapter.runner") }),
        ));
    }
    let role = text(&more["role"]).or_else(|| text(&head["role"]));
    let role = match role
        .as_deref()
        .map(|role| (role, AgentRole::from_str(role)))
    {
        Some((_, Ok(role))) => role,
        // What TS writes when nothing is said.
        None | Some(("agent", _)) => AgentRole::General,
        Some((role, _)) => {
            warnings.push(format!(
                "The role \"{role}\" of agent {slug} is unknown here, so it gets the general one."
            ));
            AgentRole::General
        }
    };
    let grants = items(&more["permissionGrants"]).filter_map(|one| {
        let key = text(&one["permissionKey"])?;
        let is_known = PERMISSION_KEYS.contains(&key.as_str());
        is_known.then(|| json!({ "permissionKey": key, "scope": record(&one["scope"]) }))
    });
    let or_empty = |value: &Value| match value {
        Value::Object(_) => value.clone(),
        _ => json!({}),
    };
    let budget = more["budgetMonthlyCents"].as_f64().unwrap_or(0.0);
    let title = text(&head["title"]);
    let name = text(&head["name"]).or_else(|| title.clone());
    let made = json!({
        "slug": slug,
        "name": name.unwrap_or_else(|| slug.clone()),
        "path": path,
        "skills": skill_refs(&head["skills"]),
        "role": role.as_str(),
        "title": title,
        "icon": text(&more["icon"]),
        "appearance": more["appearance"],
        "capabilities": text(&more["capabilities"]),
        "reportsToSlug": text(&head["reportsTo"]).or_else(|| text(&more["reportsTo"])),
        "reportsToExistingAgentId": text(&more["reportsToExistingAgentId"]),
        "reportsToExistingAgentSlug": text(&more["reportsToExistingAgentSlug"]),
        "runner": runner,
        "adapterType": text(&adapter["type"]).unwrap_or_else(|| "process".to_owned()),
        "adapterConfig": or_empty(&adapter["config"]),
        "runtimeConfig": or_empty(&more["runtime"]),
        "permissions": or_empty(&more["permissions"]),
        "permissionGrants": grants.collect::<Vec<_>>(),
        "budgetMonthlyCents": budget.max(0.0).floor().min(LARGEST_WHOLE - 1.0) as i64,
        "metadata": record(&more["metadata"]),
    });
    let inputs = env_inputs(more, Some(&slug), None);
    Ok((made, inputs))
}

fn skill_refs(value: &Value) -> Vec<String> {
    let mut seen = HashSet::new();
    let all = items(value).filter_map(Value::as_str);
    let all = all.map(|raw| skill_path(raw).unwrap_or_else(|| raw.trim().to_owned()));
    all.filter(|one| !one.is_empty() && seen.insert(one.clone()))
        .collect()
}

/// What a skill is known by.
fn skill_path(raw: &str) -> Option<String> {
    let all: Vec<_> = raw.split('/').filter_map(url_key).collect();
    (!all.is_empty()).then(|| all.join("/"))
}

fn said_key(head: &Value) -> Option<String> {
    let metadata = &head["metadata"];
    let paperclip = &metadata["paperclip"];
    let all = [
        &head["key"],
        &head["skillKey"],
        &metadata["skillKey"],
        &metadata["canonicalKey"],
        &metadata["paperclipSkillKey"],
        &paperclip["skillKey"],
        &paperclip["key"],
    ];
    all.into_iter()
        .find_map(text)
        .and_then(|key| skill_path(&key))
}

/// From where a skill was taken.
struct Origin {
    kind: &'static str,
    locator: Option<String>,
    reference: Option<String>,
    metadata: Value,
}

fn origin(head: &Value, slug: &str) -> Origin {
    let metadata = record(&head["metadata"]);
    let source = items(&metadata["sources"]).find(|one| one.is_object());
    let source = source.unwrap_or(&Value::Null);
    match text(&source["kind"]).as_deref() {
        Some("github-dir" | "github-file") => of_github(head, source, slug),
        Some("url") => Origin {
            kind: "url",
            locator: text(&source["url"]).or_else(|| text(&source["rawUrl"])),
            reference: None,
            metadata: json!({ "sourceKind": "url" }),
        },
        _ => {
            let catalog = &metadata["paperclip"]["catalog"];
            let (reference, metadata) = if catalog.is_object() {
                of_catalog(catalog)
            } else if metadata.is_object() {
                (None, json!({ "sourceKind": "catalog" }))
            } else {
                (None, Value::Null)
            };
            Origin {
                kind: "catalog",
                locator: None,
                reference,
                metadata,
            }
        }
    }
}

fn of_github(head: &Value, source: &Value, slug: &str) -> Origin {
    const GITHUB: &str = "github.com";
    let of = |key: &str| text(&source[key]);
    let (repo, path, commit, branch) = (of("repo"), of("path"), of("commit"), of("trackingRef"));
    let host = of("hostname").unwrap_or_else(|| GITHUB.to_owned());
    let mut parts = repo.as_deref().unwrap_or_default().split('/');
    let (owner, name) = (
        parts.next().unwrap_or_default(),
        parts.next().unwrap_or_default(),
    );
    let is_ours = (owner, name) == ("paperclipai", "paperclip")
        && said_key(head).is_some_and(|key| key.starts_with("paperclipai/paperclip/"));
    let locator = of("url").or_else(|| {
        let at = branch.as_deref().or(commit.as_deref()).unwrap_or("main");
        let below = path.as_deref().map(|path| format!("/tree/{at}/{path}"));
        let below = below.unwrap_or_default();
        repo.as_deref()
            .map(|repo| format!("https://{host}/{repo}{below}"))
    });
    let mut metadata = Value::Null;
    if !owner.is_empty() && !name.is_empty() {
        metadata = json!({
            "sourceKind": if is_ours { "paperclip_bundled" } else { "github" },
            "owner": owner,
            "repo": name,
            "ref": commit,
            "trackingRef": branch,
            "repoSkillDir": path.unwrap_or_else(|| format!("skills/{slug}")),
        });
        if host != GITHUB {
            metadata["hostname"] = json!(host);
        }
    }
    Origin {
        kind: "github",
        locator,
        reference: commit,
        metadata,
    }
}

fn of_catalog(catalog: &Value) -> (Option<String>, Value) {
    const KEPT: [&str; 16] = [
        "skillKey",
        "originHash",
        "catalogId",
        "catalogKey",
        "catalogKind",
        "catalogCategory",
        "catalogPath",
        "packageName",
        "packageVersion",
        "originVersion",
        "installedHash",
        "userModifiedAt",
        "updateHoldReason",
        "auditVerdict",
        "auditScannedAt",
        "auditScanVersion",
    ];
    let reference = text(&catalog["sourceRef"]).or_else(|| text(&catalog["originHash"]));
    let mut kept = json!({ "sourceKind": "catalog" });
    for key in KEPT {
        if let Some(value) = text(&catalog[key]) {
            kept[key] = json!(value);
        }
    }
    if let Some(reference) = &reference
        && kept.get("originHash").is_none()
    {
        kept["originHash"] = json!(reference);
    }
    let codes = catalog["auditCodes"].as_array();
    let codes = codes.and_then(|codes| codes.iter().map(text).collect::<Option<Vec<_>>>());
    if let Some(codes) = codes {
        kept["auditCodes"] = json!(codes);
    }
    (reference, kept)
}

fn skill((path, head): (&str, &Value), paths: &BTreeSet<&str>) -> Value {
    let name = text(&head["name"]);
    let folder = folder_of(path);
    let usual = || key_or(name.as_deref(), name_of(folder), "skill");
    let slug = text(&head["slug"]).unwrap_or_else(usual);
    let origin = origin(head, &slug);
    let key = said_key(head).unwrap_or_else(|| {
        let slug = key_or(Some(&slug), "", "skill");
        let part = |key: &str| text(&origin.metadata[key]).and_then(|part| url_key(&part));
        match (origin.kind, part("owner").zip(part("repo"))) {
            ("github", Some((owner, repo))) => format!("{owner}/{repo}/{slug}"),
            ("url", _) => {
                let host = match &origin.locator {
                    Some(at) => host_of(at),
                    None => Some("url".to_owned()),
                };
                format!("url/{}/{slug}", host.as_deref().unwrap_or("unknown"))
            }
            _ => slug,
        }
    });
    let below = format!("{folder}/");
    let kind_of = |name: &str| match name.split_once('/').map(|(first, _)| first) {
        _ if name == SKILL => "skill",
        Some("references") => "reference",
        Some("scripts") => "script",
        Some("assets") => "asset",
        _ if name.ends_with(".md") => "markdown",
        _ => "other",
    };
    let files = paths.range::<&str, _>(below.as_str()..);
    let files = files.map_while(|path| path.strip_prefix(below.as_str()));
    let mut files: Vec<_> = files
        .map(|name| json!({ "path": name, "kind": kind_of(name) }))
        .collect();
    if folder.is_empty() {
        files.push(json!({ "path": SKILL, "kind": "skill" }));
    }
    json!({
        "key": key,
        "slug": slug,
        "name": name.unwrap_or_else(|| slug.clone()),
        "path": path,
        "description": text(&head["description"]),
        "sourceType": origin.kind,
        "sourceLocator": origin.locator,
        "sourceRef": origin.reference,
        "trustLevel": null,
        "compatibility": "compatible",
        "metadata": origin.metadata,
        "fileInventory": files,
    })
}

fn host_of(address: &str) -> Option<String> {
    let address: Uri = address.parse().ok()?;
    address.scheme()?;
    let host = address.authority()?.as_str().rsplit('@').next()?;
    url_key(host)
}

/// The variables of a project, unless one of them is none (TS
/// `envConfigSchema`).
fn project_env(value: &Value) -> Value {
    let is_one = |one: &Value| match one["type"].as_str() {
        None => one.is_string(),
        Some("plain") => one["value"].is_string(),
        Some("secret_ref") => one["secretId"].is_string(),
        Some("user_secret_ref") => one["key"].is_string(),
        Some(_) => false,
    };
    if entries(value).all(|(_, one)| is_one(one)) {
        record(value)
    } else {
        Value::Null
    }
}

fn project(
    (path, head): (&str, &Value),
    all: &Value,
    slugs: &mut Slugs,
) -> Result<(Value, Vec<Value>), ApiError> {
    let name = text(&head["name"]);
    let usual = || {
        let name = name.as_deref().unwrap_or_else(|| name_of(folder_of(path)));
        key_or(Some(name), path, "project")
    };
    let slug = text(&head["slug"]).unwrap_or_else(usual);
    slugs.take(&slug, path)?;
    let more = &all[&slug];
    let workspaces = entries(&more["workspaces"]).filter(|(_, one)| one.is_object());
    let workspaces = workspaces.filter_map(|(key, one)| {
        let key = url_key(key).or_else(|| text(&json!(key)))?;
        Some(json!({
            "key": key,
            "name": text(&one["name"]).unwrap_or_else(|| key.clone()),
            "sourceType": text(&one["sourceType"]),
            "repoUrl": text(&one["repoUrl"]),
            "repoRef": text(&one["repoRef"]),
            "defaultRef": text(&one["defaultRef"]),
            "visibility": text(&one["visibility"]),
            "setupCommand": text(&one["setupCommand"]),
            "cleanupCommand": text(&one["cleanupCommand"]),
            "metadata": record(&one["metadata"]),
            "isPrimary": one["isPrimary"].as_bool().unwrap_or(false),
        }))
    });
    let made = json!({
        "slug": slug,
        "name": name.clone().unwrap_or_else(|| slug.clone()),
        "path": path,
        "description": text(&head["description"]),
        "ownerAgentSlug": text(&head["owner"]),
        "leadAgentSlug": text(&more["leadAgentSlug"]),
        "targetDate": text(&more["targetDate"]),
        "color": text(&more["color"]),
        "icon": text(&more["icon"]),
        "status": text(&more["status"]),
        "env": project_env(&more["env"]),
        "executionWorkspacePolicy": record(&more["executionWorkspacePolicy"]),
        "workspaces": workspaces.collect::<Vec<_>>(),
        "metadata": record(&more["metadata"]),
    });
    let inputs = env_inputs(more, None, Some(&slug));
    Ok((made, inputs))
}

pub(crate) fn routine(value: &Value) -> Value {
    let triggers = items(&value["triggers"]).filter_map(|one| {
        Some(json!({
            "kind": text(&one["kind"])?,
            "label": text(&one["label"]),
            "enabled": one["enabled"].as_bool().unwrap_or(true),
            "cronExpression": text(&one["cronExpression"]),
            "timezone": text(&one["timezone"]),
            "signingMode": text(&one["signingMode"]),
            "replayWindowSec": whole(&one["replayWindowSec"]),
        }))
    });
    let triggers: Vec<_> = triggers.collect();
    let variables = items(&value["variables"]).filter_map(|one| {
        let name = text(&one["name"])?;
        let kind = text(&one["type"]).unwrap_or_else(|| "text".to_owned());
        let known = ["text", "textarea", "number", "boolean", "select", "date"];
        let usual = &one["defaultValue"];
        let is_plain = usual.is_string() || usual.is_number() || usual.is_boolean();
        known.contains(&kind.as_str()).then(|| {
            json!({
                "name": name,
                "label": text(&one["label"]),
                "type": kind,
                "defaultValue": is_plain.then_some(usual),
                "required": one["required"].as_bool().unwrap_or(true),
                "options": items(&one["options"]).filter_map(text).collect::<Vec<_>>(),
            })
        })
    });
    let variables = value["variables"].as_array().map(|_| variables.collect());
    let variables: Option<Vec<Value>> = variables;
    let policies = ["concurrencyPolicy", "catchUpPolicy"].map(|key| text(&value[key]));
    let is_said = policies.iter().any(Option::is_some)
        || !triggers.is_empty()
        || variables.as_ref().is_some_and(|all| !all.is_empty());
    if !is_said {
        return Value::Null;
    }
    let [concurrency, catch_up] = policies;
    json!({
        "concurrencyPolicy": concurrency,
        "catchUpPolicy": catch_up,
        "variables": variables,
        "triggers": triggers,
    })
}

fn is_only_of(value: &Value, known: &[&str]) -> bool {
    value.is_object() && entries(value).all(|(key, _)| known.contains(&key.as_str()))
}

/// How a comment is shown, with all that is not said. `None` when it is wrong.
pub(crate) fn presentation(value: &Value) -> Option<Value> {
    const FIELDS: [&str; 5] = ["kind", "tone", "title", "detailsDefaultOpen", "density"];
    let one_of = |key: &str, all: &[&str]| match &value[key] {
        Value::Null => value.get(key).is_none(),
        Value::String(word) => all.contains(&word.as_str()),
        _ => false,
    };
    let title = &value["title"];
    let is_fine = is_only_of(value, &FIELDS)
        && one_of("kind", &["message", "system_notice"])
        && one_of("tone", &["neutral", "info", "success", "warning", "danger"])
        && one_of("density", &["compact"])
        && (title.is_null() || text(title).is_some_and(|title| title.chars().count() <= 160))
        && value
            .get("detailsDefaultOpen")
            .is_none_or(Value::is_boolean);
    if !is_fine {
        return None;
    }
    let mut whole = json!({ "kind": "message", "tone": "neutral", "detailsDefaultOpen": false });
    for (key, one) in entries(value) {
        whole[key] = one.clone();
    }
    Some(whole)
}

/// What a comment keeps besides its text. `None` when it is wrong.
pub(crate) fn comment_metadata(value: &Value) -> Option<Value> {
    const FIELDS: [&str; 10] = [
        "version",
        "chatMessage",
        "recoveryResponsibility",
        "onboardingWelcomeAgentId",
        "attachmentPreparation",
        "sourceChannel",
        "sourceRunId",
        "authorizationReason",
        "recovery",
        "sections",
    ];
    let sections = value["sections"].as_array()?;
    let is_enough = !sections.is_empty() || value.get("onboardingWelcomeAgentId").is_some();
    let is_fine = is_only_of(value, &FIELDS)
        && whole(&value["version"]) == Some(1)
        && sections.len() <= 20
        && sections.iter().all(Value::is_object)
        && is_enough;
    is_fine.then(|| value.clone())
}

fn is_time(raw: &str) -> bool {
    OffsetDateTime::parse(raw, &Rfc3339).is_ok()
}

fn comments(value: &Value, warnings: &mut Warnings, of: &str) -> Vec<Value> {
    let mut all = Vec::new();
    for (index, one) in list_of(value, warnings, (of, "comment")).iter().enumerate() {
        let mut leave = |why: &str| {
            warnings.push(format!("{of} comment {} {why}", index + 1));
        };
        if !one.is_object() {
            leave("was ignored because it is not an object.");
            continue;
        }
        let Some(body) = text(&one["body"]) else {
            leave("was ignored because it has no body.");
            continue;
        };
        let (shown, more) = (&one["presentation"], &one["metadata"]);
        let presentation = presentation(shown);
        if presentation.is_none() && !shown.is_null() {
            leave("has invalid presentation metadata and was ignored.");
            continue;
        }
        let metadata = comment_metadata(more);
        if metadata.is_none() && !more.is_null() {
            leave("has invalid hidden metadata and was ignored.");
            continue;
        }
        let (agent, person) = (text(&one["authorAgentSlug"]), text(&one["authorUserId"]));
        let said = one["authorType"].as_str();
        let author = match said.filter(|kind| ["user", "agent", "system"].contains(kind)) {
            Some(kind) => kind,
            None if agent.is_some() => "agent",
            None if person.is_some() => "user",
            None => "system",
        };
        all.push(json!({
            "body": body,
            "authorType": author,
            "authorAgentSlug": agent,
            "authorUserId": person,
            "presentation": presentation,
            "metadata": metadata,
            "createdAt": text(&one["createdAt"]).filter(|raw| is_time(raw)),
        }));
    }
    all
}

fn documents(value: &Value, warnings: &mut Warnings, of: &str) -> Vec<Value> {
    let mut all = Vec::new();
    let mut seen = HashSet::new();
    for (index, one) in list_of(value, warnings, (of, "document"))
        .iter()
        .enumerate()
    {
        let index = index + 1;
        if !one.is_object() {
            warnings.push(format!(
                "{of} document {index} was ignored because it is not an object."
            ));
            continue;
        }
        let Some((key, path)) = text(&one["key"]).zip(text(&one["path"])) else {
            warnings.push(format!(
                "{of} document {index} was ignored because it is missing a key or path."
            ));
            continue;
        };
        if seen.insert(key.clone()) {
            all.push(json!({
                "key": key,
                "title": text(&one["title"]),
                "format": text(&one["format"]).unwrap_or_else(|| "markdown".to_owned()),
                "path": clean_path(&path),
            }));
        }
    }
    all
}

fn attachments(value: &Value, warnings: &mut Warnings, of: &str) -> Vec<Value> {
    let mut all = Vec::new();
    for (index, one) in list_of(value, warnings, (of, "attachment"))
        .iter()
        .enumerate()
    {
        let index = index + 1;
        if !one.is_object() {
            warnings.push(format!(
                "{of} attachment {index} was ignored because it is not an object."
            ));
            continue;
        }
        let Some(hash) = hash(&one["sha256"]) else {
            warnings.push(format!(
                "{of} attachment {index} was ignored because it has no sha256."
            ));
            continue;
        };
        all.push(json!({
            "sha256": hash,
            "contentType": content_type(&one["contentType"]),
            "originalFilename": text(&one["originalFilename"]),
            "byteSize": natural(&one["byteSize"]).unwrap_or(0),
            "commentIndex": natural(&one["commentIndex"]),
        }));
    }
    all
}

pub(crate) fn work_products(value: &Value) -> Vec<Value> {
    let or = |value: &Value, usual: &str| text(value).unwrap_or_else(|| usual.to_owned());
    let all = items(value).filter_map(|one| {
        Some(json!({
            "type": text(&one["type"])?,
            "provider": text(&one["provider"])?,
            "externalId": text(&one["externalId"]),
            "title": text(&one["title"])?,
            "url": text(&one["url"]),
            "status": or(&one["status"], "active"),
            "reviewState": or(&one["reviewState"], "none"),
            "isPrimary": one["isPrimary"].as_bool().unwrap_or(false),
            "healthStatus": or(&one["healthStatus"], "unknown"),
            "summary": text(&one["summary"]),
            "metadata": record(&one["metadata"]),
        }))
    });
    all.collect()
}

pub(crate) fn monitor(value: &Value) -> Value {
    let (notes, by) = (text(&value["notes"]), text(&value["scheduledBy"]));
    let had_schedule = value["hadSchedule"].as_bool().unwrap_or(false);
    if notes.is_none() && by.is_none() && !had_schedule {
        return Value::Null;
    }
    json!({ "notes": notes, "scheduledBy": by, "hadSchedule": had_schedule })
}

fn task(
    (path, head, body): (&str, &Value, String),
    (all, routines): (&Value, &Value),
    slugs: &mut Slugs,
    warnings: &mut Warnings,
) -> Result<Value, ApiError> {
    let usual = || key_or(None, name_of(folder_of(path)), "task");
    let slug = text(&head["slug"]).unwrap_or_else(usual);
    slugs.take(&slug, path)?;
    let of = format!("Task {slug}");
    let (more, repeated) = (&all[&slug], &routines[&slug]);
    let routine = routine(repeated);
    let before = [&head["schedule"]["recurrence"], &more["recurrence"]];
    let before = before.into_iter().find(|one| one.is_object());
    let recurring = head["recurring"] == true || !routine.is_null() || before.is_some();
    let ids = items(&more["labelIds"]).filter(|id| id.is_string());
    let mut made = json!({
        "slug": slug,
        "identifier": text(&more["identifier"]),
        "title": text(&head["name"]).or_else(|| text(&head["title"])).unwrap_or(slug),
        "path": path,
        "projectSlug": text(&head["project"]),
        "projectWorkspaceKey": text(&more["projectWorkspaceKey"]),
        "assigneeAgentSlug": text(&head["assignee"]),
        "description": text(&json!(body)).or_else(|| text(&head["description"])),
        "recurring": recurring,
        "routine": routine,
        "legacyRecurrence": before,
        "legacySchedule": before.map(|_| {
            let schedule = &head["schedule"];
            json!({ "timezone": text(&schedule["timezone"]), "startsAt": text(&schedule["startsAt"]) })
        }),
        "labelIds": ids.collect::<Vec<_>>(),
        "labelNames": texts(&more["labels"]),
        "billingCode": text(&more["billingCode"]),
        "executionWorkspaceSettings": record(&more["executionWorkspaceSettings"]),
        "assigneeAdapterOverrides": record(&more["assigneeAdapterOverrides"]),
        "comments": comments(&more["comments"], warnings, &of),
        "blockedBy": texts(&more["blockedBy"]),
        "documents": documents(&more["documents"], warnings, &of),
        "workProducts": work_products(&more["workProducts"]),
        "monitor": monitor(&more["monitor"]),
        "attachments": attachments(&more["attachments"], warnings, &of),
        "parentSlug": text(&more["parent"]),
        "metadata": record(&more["metadata"]),
    });
    for key in ["status", "priority"] {
        made[key] = json!(text(&more[key]).or_else(|| text(&repeated[key])));
    }
    for key in [
        "createdAt",
        "updatedAt",
        "startedAt",
        "completedAt",
        "cancelledAt",
    ] {
        let at = text(&more[key]).filter(|raw| is_time(raw));
        if at.is_none() && !more[key].is_null() {
            warnings.push(format!(
                "{of} {key} was ignored because it is not a valid timestamp."
            ));
        }
        made[key] = json!(at);
    }
    Ok(made)
}

/// How many parts settings have: all that is in lists, and what is known by a
/// name and has settings of its own.
fn parts(value: &Value) -> usize {
    match value {
        Value::Array(all) => all.len() + all.iter().map(parts).sum::<usize>(),
        Value::Object(all) => {
            let named = all.values().filter(|one| one.is_object()).count();
            named + all.values().map(parts).sum::<usize>()
        }
        _ => 0,
    }
}

/// See that there is not too much of anything.
fn require_few(counts: &[(&str, usize)]) -> Result<(), ApiError> {
    for (kind, count) in counts {
        let most = match *kind {
            "agents" => MOST_AGENTS,
            "projects" | "goals" | "skills" => MOST_PROJECTS,
            _ => MOST_TASKS,
        };
        if *count > most {
            let kind = if *kind == "issues" { "tasks" } else { *kind };
            return Err(invalid(format!(
                "One import brings in at most {most} {kind}"
            )));
        }
    }
    Ok(())
}

/// The same for a manifest that somebody sent as such, or that was read here.
pub(crate) fn require_small(manifest: &Value) -> Result<(), ApiError> {
    let count = |kind| (kind, manifest[kind].as_array().map_or(0, Vec::len));
    require_few(&["agents", "projects", "goals", "issues", "skills"].map(count))?;
    if manifest["envInputs"].as_array().map_or(0, Vec::len) > MOST_INPUTS {
        return Err(invalid(format!(
            "One import asks for at most {MOST_INPUTS} variables"
        )));
    }
    // What is read here says more than what it was read from.
    let most = 2 * MOST_PARTS;
    if parts(&manifest["issues"]) > most {
        return Err(invalid(format!(
            "The tasks have more than {most} comments and other parts"
        )));
    }
    Ok(())
}

// -- the whole -------------------------------------------------------------------

/// The files of one kind: those that the company names, and those that are
/// there.
fn of_kind<'p>(kind: &str, named: &'p [String], paths: &BTreeSet<&'p str>) -> BTreeSet<&'p str> {
    let named = named.iter().map(String::as_str);
    let all = named.chain(paths.iter().copied());
    all.filter(|path| is_named(path, kind)).collect()
}

/// Only these files, with the one that makes them a package.
pub(crate) fn only(files: Map<String, Value>, chosen: &BTreeSet<String>) -> Map<String, Value> {
    let company = company_file(&files).map(str::to_owned);
    let is_chosen = |path: &String| chosen.contains(path) || Some(path) == company.as_ref();
    let all = files.into_iter();
    all.filter(|(path, _)| is_chosen(path)).collect()
}

/// Read what is in a package. The files have clean paths. Where only some were
/// chosen, nobody is told that the others are missing.
pub(crate) fn read(
    files: &Map<String, Value>,
    chosen: Option<&BTreeSet<String>>,
) -> Result<Package, ApiError> {
    let missing = || invalid("Company package is missing COMPANY.md");
    let company_path = company_file(files).ok_or_else(missing)?;
    let said = |path: &str| files.get(path).and_then(Value::as_str);
    let unreadable = || {
        invalid(format!(
            "Company package file is not readable as text: {company_path}"
        ))
    };
    let mut room = Room::default();
    let (head, _) = document(said(company_path).ok_or_else(unreadable)?, &mut room)?;
    let paths: BTreeSet<&str> = files.keys().map(String::as_str).collect();
    if paths.iter().any(|path| path.len() > LONGEST_PATH) {
        return Err(invalid(format!(
            "A path in the package is longer than {LONGEST_PATH} bytes"
        )));
    }
    let names = [".paperclip.yaml", ".paperclip.yml"];
    let at_root = names.into_iter().find(|name| said(name).is_some());
    let more = at_root.or_else(|| {
        let mut all = paths.iter().copied();
        all.find(|path| names.iter().any(|name| is_named(path, name)))
    });
    let more = settings(more.and_then(said).unwrap_or_default(), &mut room)?;
    let version = whole(&more["schemaVersion"]).filter(|version| *version > 0);
    let version = version.unwrap_or(VERSION_UNSAID);
    if version > VERSION {
        return Err(invalid(format!(
            "Company package declares schemaVersion {version}, which was produced by a newer \
             Paperclip; this board reads up to schemaVersion {VERSION}."
        )));
    }

    if items(&head["includes"]).count() > MOST_INCLUDES {
        return Err(invalid(format!(
            "The company names more than {MOST_INCLUDES} files"
        )));
    }
    let named = items(&head["includes"]).filter_map(|one| {
        let path = one.as_str().map(str::to_owned);
        path.or_else(|| text(&one["path"]))
    });
    let folder = folder_of(company_path);
    let named = named.map(|path| clean_path(&format!("{folder}/{path}")));
    let is_chosen = |path: &String| chosen.is_none_or(|chosen| chosen.contains(path));
    let named: Vec<String> = named.filter(is_chosen).collect();
    let has_company = is_chosen(&company_path.to_owned());
    let [agent_paths, project_paths, task_paths, skill_paths] =
        [AGENT, PROJECT, TASK, SKILL].map(|kind| of_kind(kind, &named, &paths));

    let mut warnings = Warnings::default();
    let company = &more["company"];
    let logo = text(&company["logoPath"]).or_else(|| text(&company["logo"]));
    let logo = logo.map(|path| clean_path(&path));
    if let Some(logo) = logo.as_deref().filter(|logo| !files.contains_key(*logo)) {
        warnings.push(format!(
            "Referenced company logo file is missing from package: {logo}"
        ));
    }
    let mut open = |path: &str, kind: &str, warnings: &mut Warnings| {
        let Some(raw) = said(path) else {
            warnings.push(format!(
                "Referenced {kind} file is missing from package: {path}"
            ));
            return Ok(None);
        };
        document(raw, &mut room).map(Some)
    };
    let check_kind = |head: &Value, path: &str, kind: &str, warnings: &mut Warnings| {
        if text(&head["kind"]).is_some_and(|said| said != kind) {
            let mut name = kind.to_owned();
            name[..1].make_ascii_uppercase();
            warnings.push(format!(
                "{name} markdown {path} does not declare kind: {kind} in frontmatter."
            ));
        }
    };

    require_few(&[
        ("agents", agent_paths.len()),
        ("projects", project_paths.len()),
        ("issues", task_paths.len()),
        ("skills", skill_paths.len()),
    ])?;
    let mut inputs = Vec::new();
    let mut take_inputs = |more: Vec<Value>| {
        inputs.extend(more);
        if inputs.len() > MOST_INPUTS {
            return Err(invalid(format!(
                "The package asks for more than {MOST_INPUTS} variables"
            )));
        }
        Ok(())
    };
    let mut agents = Vec::new();
    let mut slugs = Slugs::of("agent");
    for path in agent_paths.iter().copied() {
        if let Some((head, _)) = open(path, "agent", &mut warnings)? {
            let (made, more) = agent((path, &head), &more["agents"], &mut slugs, &mut warnings)?;
            agents.push(made);
            take_inputs(more)?;
            check_kind(&head, path, "agent", &mut warnings);
        }
    }
    let mut skills = Vec::new();
    let mut skill_files = 0;
    for path in skill_paths.iter().copied() {
        if let Some((head, _)) = open(path, "skill", &mut warnings)? {
            let made = skill((path, &head), &paths);
            skill_files += made["fileInventory"].as_array().map_or(0, Vec::len);
            if skill_files > MOST_SKILL_FILES {
                return Err(invalid(format!(
                    "The skills of the package have more than {MOST_SKILL_FILES} files"
                )));
            }
            skills.push(made);
        }
    }
    let mut projects = Vec::new();
    let mut slugs = Slugs::of("project");
    for path in project_paths.iter().copied() {
        if let Some((head, _)) = open(path, "project", &mut warnings)? {
            let (made, more) = project((path, &head), &more["projects"], &mut slugs)?;
            projects.push(made);
            take_inputs(more)?;
            check_kind(&head, path, "project", &mut warnings);
        }
    }
    let mut tasks = Vec::new();
    let mut slugs = Slugs::of("task");
    for path in task_paths.iter().copied() {
        if let Some((head, body)) = open(path, "task", &mut warnings)? {
            let more = (&more["tasks"], &more["routines"]);
            tasks.push(task((path, &head, body), more, &mut slugs, &mut warnings)?);
            check_kind(&head, path, "task", &mut warnings);
        }
    }
    if version < VERSION && !tasks.is_empty() {
        let lacks = if version < 6 {
            "label, blocker, document, work product, monitor, attachment, embedded image, \
             task timestamp, and parent link transfer"
        } else {
            "task timestamp and parent link transfer"
        };
        warnings.push(format!(
            "This package declares schemaVersion {version} and predates {lacks}; \
             that task data imports only if the bundle carries it."
        ));
    }

    let name = text(&head["name"]).unwrap_or_else(|| "Imported Company".to_owned());
    let consents = |key: &str| company[key].as_bool().unwrap_or(false);
    let mut manifest = json!({
        "schemaVersion": version,
        "generatedAt": OffsetDateTime::now_utc().format(&Rfc3339).unwrap_or_default(),
        "source": null,
        "includes": {
            "company": has_company,
            "agents": true,
            "projects": !project_paths.is_empty(),
            "issues": !task_paths.is_empty(),
            "skills": !skill_paths.is_empty(),
        },
        "company": {
            "path": company_path,
            "name": name,
            "description": text(&head["description"]),
            "logoPath": logo,
            "requireBoardApprovalForNewAgents": consents("requireBoardApprovalForNewAgents"),
            "feedbackDataSharingEnabled": consents("feedbackDataSharingEnabled"),
            "feedbackDataSharingConsentAt": company["feedbackDataSharingConsentAt"].as_str(),
            "feedbackDataSharingConsentByUserId":
                text(&company["feedbackDataSharingConsentByUserId"]),
            "feedbackDataSharingTermsVersion": text(&company["feedbackDataSharingTermsVersion"]),
        },
        "sidebar": sidebar(&more["sidebar"]),
        "labels": labels(&more["labels"]),
        "blobs": blobs(&more["blobs"]),
        "embeddedAssets": embedded_assets(&more["embeddedAssets"]),
        "agents": agents,
        "skills": skills,
        "projects": projects,
        "issues": tasks,
        "envInputs": once_each(inputs),
    });
    let warnings = warnings.told();
    if !has_company {
        manifest["company"] = Value::Null;
    }
    Ok(Package { manifest, warnings })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings(raw: &str) -> Result<Value, ApiError> {
        super::settings(raw, &mut Room::default())
    }

    fn document(raw: &str) -> Result<(Value, String), ApiError> {
        super::document(raw, &mut Room::default())
    }

    fn files(all: &[(&str, &str)]) -> Map<String, Value> {
        let all = all.iter();
        from_root(
            all.map(|(path, text)| ((*path).to_owned(), json!(text)))
                .collect(),
            None,
        )
    }

    #[test]
    fn a_path_stays_inside_of_the_package() {
        for (raw, path) in [
            ("./agents/a/AGENTS.md", "agents/a/AGENTS.md"),
            ("/etc/passwd", "etc/passwd"),
            ("../../x", "x"),
            ("a/../../b//c/.", "b/c"),
            ("a\\b", "a/b"),
            ("..", ""),
        ] {
            assert_eq!(clean_path(raw), path, "{raw}");
        }
        let all = [("top/a.md", 1), ("top", 2), ("other/b.md", 3)];
        let all = all.map(|(path, content)| (path.to_owned(), json!(content)));
        let all = from_root(Map::from_iter(all), Some("./top/"));
        assert_eq!(Value::Object(all), json!({ "a.md": 1, "other/b.md": 3 }));
    }

    #[test]
    fn settings_are_read_as_they_are_written() {
        let raw = "\
# Of a company
schemaVersion: 7
name: \"A: b\\n\"
plain: it's # here
nothing: ~
yes: true
part: 1.5
zip: 007
none: []
odd: [a, b]
agents:
  ada:
    adapter:
      type: codex_local
      config: {\"model\":\"m\"}
    empty:
  bob:
    role: qa
triggers:
  - kind: schedule
    label: \"Every: day\"
    enabled: false
  -
    kind: webhook
  - plain
  - \"with: colon\"
      lost: 1
last: 2
";
        let expected = json!({
            "schemaVersion": 7, "name": "A: b\n", "plain": "it's # here", "nothing": null,
            "yes": true, "part": 1.5, "zip": 7, "none": [], "odd": "[a, b]",
            "agents": {
                "ada": {
                    "adapter": { "type": "codex_local", "config": { "model": "m" } },
                    "empty": {},
                },
                "bob": { "role": "qa" },
            },
            "triggers": [
                { "kind": "schedule", "label": "Every: day", "enabled": false },
                { "kind": "webhook" },
                "plain",
                "with: colon",
            ],
            "last": 2,
        });
        assert_eq!(settings(raw).unwrap(), expected);
        assert_eq!(settings("- a\n- b").unwrap(), json!({}));
        assert_eq!(settings("").unwrap(), json!({}));
    }

    #[test]
    fn settings_only_go_so_deep() {
        let nested = |depth: usize| {
            let line = |at: usize| format!("{}k:\n", " ".repeat(at * 2));
            (0..depth).map(line).collect::<String>()
        };
        assert!(settings(&nested(DEEPEST)).is_ok());
        assert_eq!(
            settings(&nested(DEEPEST * 40)).unwrap_err().status(),
            StatusCode::UNPROCESSABLE_ENTITY
        );
        let list = "  -\n".repeat(10_000);
        let read = settings(&format!("all:\n{list}")).unwrap();
        assert_eq!(read["all"].as_array().unwrap().len(), 10_000);
        let deep = |depth: usize| {
            let line = |at: usize| format!("{}-\n", " ".repeat(2 + at * 2));
            let lines = (0..depth).map(line).collect::<String>();
            settings(&format!("all:\n{lines}"))
        };
        assert!(deep(DEEPEST - 1).is_ok());
        assert!(deep(DEEPEST + 1).is_err());
    }

    #[test]
    fn the_head_of_a_file_is_not_its_text() {
        let (head, text) =
            document("---\r\nname: A\r\n---\r\n\r\nHello\r\n---\r\nyou\r\n").unwrap();
        assert_eq!(
            (head, text.as_str()),
            (json!({ "name": "A" }), "Hello\n---\nyou")
        );
        let (head, text) = document("---\nname: A\n").unwrap();
        assert_eq!((head, text.as_str()), (json!({}), "---\nname: A"));
    }

    const MORE: &str = "\
schemaVersion: 7
company:
  requireBoardApprovalForNewAgents: true
  logoPath: images/logo.png
sidebar:
  agents:
    - ada
    - ada
labels:
  Zoo: \"#ffffff\"
  bug:
    color: \"#ff0000\"
agents:
  ada:
    role: engineer
    icon: bot
    budgetMonthlyCents: 12.7
    adapter:
      type: codex_local
      runner: auto
      config:
        model: m
    runtime:
      heartbeat:
        enabled: true
    permissionGrants:
      - permissionKey: tasks:assign
      - permissionKey: rule:everything
    inputs:
      env:
        TOKEN:
          requirement: required
        token:
          kind: plain
        MODE:
          kind: plain
          default: fast
  bob:
    role: wizard
projects:
  rocket:
    leadAgentSlug: ada
    env:
      A: b
    workspaces:
      Main Repo:
        repoUrl: https://example.test/a.git
        isPrimary: true
    inputs:
      env:
        KEY:
          description: For the pad
tasks:
  launch:
    status: todo
    createdAt: 2026-01-02T03:04:05Z
    updatedAt: soon
    blockedBy:
      - fuel
    comments:
      - body: Go
        authorAgentSlug: ada
      - authorUserId: nobody
      - body: Odd
        presentation:
          tone: loud
    attachments:
      - sha256: ABC
routines:
  daily:
    priority: high
    triggers:
      - kind: schedule
        cronExpression: \"0 9 * * *\"
";

    fn whole_package() -> Map<String, Value> {
        files(&[
            (
                "COMPANY.md",
                "---\nname: Moon Shot\ndescription: Up\nincludes:\n  - agents/gone/AGENTS.md\n  \
                 - path: ./more/AGENTS.md\n  - ../COMPANY.md\n---\nHi",
            ),
            (".paperclip.yaml", MORE),
            (
                "agents/ada/AGENTS.md",
                "---\nname: Ada\ntitle: Pilot\nreportsTo: bob\nskills:\n  - Us/Fly It\n---\nFly.",
            ),
            ("agents/ada/docs/map.md", "x"),
            ("agents/bob/AGENTS.md", "---\nkind: robot\n---\nWork."),
            ("more/AGENTS.md", "No settings."),
            (
                "projects/rocket/PROJECT.md",
                "---\nname: Rocket\nowner: ada\n---\n",
            ),
            (
                "tasks/launch/TASK.md",
                "---\nname: Launch\nproject: rocket\n---\nPress it.",
            ),
            ("tasks/daily/TASK.md", "---\nassignee: ada\n---\n"),
            (
                "skills/fly/SKILL.md",
                "---\nname: Fly It\nmetadata:\n  sources:\n    - kind: github-dir\n      \
                 repo: Acme/tools\n      path: skills/fly\n      commit: c0ffee\n---\n",
            ),
            ("skills/fly/scripts/go.sh", "x"),
            ("skills/flying/other.md", "x"),
        ])
    }

    #[test]
    fn a_package_says_what_is_in_a_company() {
        let files = whole_package();
        assert!(is_package(&files));
        let Package { manifest, warnings } = read(&files, None).unwrap();
        let company = &manifest["company"];
        assert_eq!(company["name"], "Moon Shot");
        assert_eq!(company["requireBoardApprovalForNewAgents"], true);
        assert_eq!(
            manifest["sidebar"],
            json!({ "agents": ["ada"], "projects": [] })
        );
        assert_eq!(
            manifest["labels"],
            json!([
                { "name": "bug", "color": "#ff0000" },
                { "name": "Zoo", "color": "#ffffff" },
            ])
        );

        let agents = manifest["agents"].as_array().unwrap();
        let slugs: Vec<_> = agents.iter().map(|one| &one["slug"]).collect();
        assert_eq!(slugs, ["ada", "bob", "more"]);
        let ada = &agents[0];
        for (key, value) in [
            ("name", json!("Ada")),
            ("title", json!("Pilot")),
            ("role", json!("engineer")),
            ("reportsToSlug", json!("bob")),
            ("skills", json!(["us/fly-it"])),
            ("runner", json!("auto")),
            ("adapterType", json!("codex_local")),
            ("adapterConfig", json!({ "model": "m" })),
            ("budgetMonthlyCents", json!(12)),
            (
                "permissionGrants",
                json!([{ "permissionKey": "tasks:assign", "scope": null }]),
            ),
        ] {
            assert_eq!(ada[key], value, "{key}");
        }
        assert_eq!(agents[1]["role"], "general");
        assert_eq!(agents[2]["adapterType"], "process");
        let inputs = manifest["envInputs"].as_array().unwrap();
        let keys: Vec<_> = inputs.iter().map(|one| &one["key"]).collect();
        assert_eq!(keys, ["MODE", "TOKEN", "KEY"]);
        assert_eq!(inputs[0]["defaultValue"], "fast");
        assert_eq!(inputs[1]["kind"], "secret");
        assert_eq!(inputs[1]["requirement"], "required");
        assert_eq!(inputs[2]["projectSlug"], "rocket");

        let rocket = &manifest["projects"][0];
        assert_eq!(rocket["env"], json!({ "A": "b" }));
        assert_eq!(rocket["workspaces"][0]["key"], "main-repo");
        assert_eq!(rocket["workspaces"][0]["isPrimary"], true);

        let (daily, launch) = (&manifest["issues"][0], &manifest["issues"][1]);
        assert_eq!(daily["recurring"], true);
        assert_eq!(daily["priority"], "high");
        assert_eq!(
            daily["routine"]["triggers"][0]["cronExpression"],
            "0 9 * * *"
        );
        assert_eq!(
            (&launch["recurring"], &launch["routine"]),
            (&json!(false), &Value::Null)
        );
        assert_eq!(launch["description"], "Press it.");
        assert_eq!(launch["createdAt"], "2026-01-02T03:04:05Z");
        assert_eq!(launch["updatedAt"], Value::Null);
        assert_eq!(launch["blockedBy"], json!(["fuel"]));
        assert_eq!(launch["comments"].as_array().unwrap().len(), 1);
        assert_eq!(launch["comments"][0]["authorType"], "agent");
        assert_eq!(launch["attachments"][0]["sha256"], "abc");

        let skill = &manifest["skills"][0];
        assert_eq!(skill["key"], "acme/tools/fly-it");
        assert_eq!(
            skill["sourceLocator"],
            "https://github.com/Acme/tools/tree/c0ffee/skills/fly"
        );
        assert_eq!(
            skill["fileInventory"],
            json!([
                { "path": "SKILL.md", "kind": "skill" },
                { "path": "scripts/go.sh", "kind": "script" },
            ])
        );

        let told = warnings.join("\n");
        for part in [
            "logo file is missing from package: images/logo.png",
            "agent file is missing from package: agents/gone/AGENTS.md",
            "Agent markdown agents/bob/AGENTS.md does not declare kind: agent",
            "The role \"wizard\" of agent bob",
            "Task launch comment 2 was ignored because it has no body.",
            "Task launch comment 3 has invalid presentation",
            "Task launch updatedAt was ignored",
        ] {
            assert!(told.contains(part), "{part}\n{told}");
        }
        assert_eq!(warnings.len(), 7, "{told}");
    }

    #[test]
    fn a_skill_is_known_by_what_it_says_or_by_where_it_is_from() {
        let key = |head: Value| {
            let made = skill(("skills/a/SKILL.md", &head), &BTreeSet::new());
            made["key"].as_str().unwrap().to_owned()
        };
        assert_eq!(key(json!({})), "a");
        assert_eq!(key(json!({ "key": "Us/One Two" })), "us/one-two");
        let from = |source: Value| json!({ "metadata": { "sources": [source] } });
        for (source, expected) in [
            (
                json!({ "kind": "url", "url": "https://me:pw@a.b/x" }),
                "url/a-b/a",
            ),
            (
                json!({ "kind": "url", "url": "no address" }),
                "url/unknown/a",
            ),
            (json!({ "kind": "url" }), "url/url/a"),
            (json!({ "kind": "github-dir" }), "a"),
        ] {
            assert_eq!(key(from(source)), expected);
        }
        let catalog = json!({ "sourceRef": "r", "catalogId": "c", "auditCodes": ["x", 1] });
        let head = json!({ "metadata": { "paperclip": { "catalog": catalog } } });
        let made = skill(("SKILL.md", &head), &BTreeSet::new());
        assert_eq!(made["sourceRef"], "r");
        assert_eq!(
            made["metadata"],
            json!({ "sourceKind": "catalog", "catalogId": "c", "originHash": "r" })
        );
    }

    #[test]
    fn a_package_that_cannot_be_read_is_refused() {
        let status = |all: &[(&str, &str)]| read(&files(all), None).unwrap_err().status().as_u16();
        assert_eq!(status(&[("README.md", "x")]), 422);
        let company = ("in/COMPANY.md", "x");
        assert_eq!(
            status(&[company, (".paperclip.yml", "schemaVersion: 8")]),
            422
        );
        let agent = ("in/agents/a/AGENTS.md", "x");
        let runner = "agents:\n  a:\n    adapter:\n      runner: mine";
        let refused = read(&files(&[company, agent, (".paperclip.yaml", runner)]), None);
        let refused = refused.unwrap_err();
        assert_eq!(refused.code(), Some("agent_runner_choice_invalid"));
        let bytes = json!({ "encoding": "base64", "data": "eA==" });
        assert!(read(&Map::from_iter([(COMPANY.to_owned(), bytes)]), None).is_err());
        // One that says nothing of its version is an older one.
        let old = read(&files(&[company, ("in/tasks/a/TASK.md", "x")]), None).unwrap();
        assert_eq!(old.manifest["schemaVersion"], 5);
        assert!(old.warnings[0].contains("predates label"));
    }

    #[test]
    fn little_does_not_become_too_much() {
        let company = ("COMPANY.md", "x");
        let refused = |all: &[(&str, &str)]| {
            let err = read(&files(all), None).unwrap_err();
            assert_eq!(err.status(), StatusCode::UNPROCESSABLE_ENTITY);
            err.to_string()
        };
        // Two folders of one name are two agents that nobody can tell apart.
        let told = refused(&[
            company,
            ("teams/ops/lead/AGENTS.md", "x"),
            ("teams/sales/lead/AGENTS.md", "x"),
        ]);
        assert!(told.contains("teams/ops/lead/AGENTS.md and teams/sales/lead/AGENTS.md"));
        // It is seen before what belongs to the slug is read once more.
        let odd = |of: &str, more: &str| format!("schemaVersion: 7\n{of}:\n  a:\n{more}");
        let odd_agent = odd("agents", "    adapter:\n      runner: mine\n");
        for (name, of) in [(AGENT, "agent"), (PROJECT, "project"), (TASK, "task")] {
            let (one, two) = (format!("one/a/{name}"), format!("two/a/{name}"));
            let told = refused(&[company, (&one, "x"), (&two, "x")]);
            assert!(told.contains(&format!("both the {of} \"a\"")), "{told}");
        }
        let mut slugs = Slugs::of("agent");
        slugs.take("a", "one").unwrap();
        let more = settings(&odd_agent).unwrap();
        let (head, mut warnings) = (json!({}), Warnings::default());
        let twice = agent(
            ("a/AGENTS.md", &head),
            &more["agents"],
            &mut slugs,
            &mut warnings,
        );
        assert!(twice.unwrap_err().to_string().contains("both the agent"));
        let names = "  - x\n".repeat(MOST_INCLUDES + 1);
        let names = format!("---\nincludes:\n{names}\n---\n");
        refused(&[("COMPANY.md", &names)]);
        let long = format!("---\nslug: {}\n---\n", "a".repeat(LONGEST_SLUG + 1));
        for name in [AGENT, PROJECT, TASK] {
            let path = format!("all/a/{name}");
            refused(&[company, (&path, &long)]);
            refused(&[company, (&path, "---\nslug: a/b\n---\n")]);
        }
        refused(&[company, (&"a/".repeat(LONGEST_PATH), "x")]);
        let many = |count: usize, name: &str| {
            let path = |at: usize| (format!("all/{at}/{name}"), json!(""));
            let all = (0..count).map(path);
            let company = (COMPANY.to_owned(), json!("x"));
            Map::from_iter(all.chain([company]))
        };
        assert!(read(&many(MOST_AGENTS, AGENT), None).is_ok());
        assert!(read(&many(MOST_AGENTS + 1, AGENT), None).is_err());
        assert!(read(&many(MOST_PROJECTS + 1, PROJECT), None).is_err());
        assert!(read(&many(MOST_TASKS + 1, TASK), None).is_err());
        // Neither does what is in lists, or has a name.
        let comments = "      - body: x\n".repeat(MOST_PARTS + 1);
        let comments = format!("tasks:\n  a:\n    comments:\n{comments}");
        let told = refused(&[company, (".paperclip.yaml", &comments)]);
        assert!(told.contains("parts"), "{told}");
        let one = settings("a:\n  b:\n    - x\n    - {\"c\": {\"d\": 1}}\n").unwrap();
        assert_eq!(parts(&one), 4);
        let head = format!("---\na: {}\n---\n", "x".repeat(LARGEST_HEAD));
        refused(&[company, ("a/TASK.md", &head)]);
        let inline = format!("a: [{}0]", "0,".repeat(LARGEST_INLINE));
        refused(&[company, (".paperclip.yaml", &inline)]);
        // It is counted over all files, and also what is written as JSON.
        let mut room = Room {
            bytes: 100,
            parts: 3,
            values: 10,
        };
        let mut reads = |raw: &str| super::settings(raw, &mut room).is_ok();
        assert!(reads("a: [1, 2]"));
        assert!(!reads("a: [1, 2]"));
        assert!(reads("a: 1\nb: 1\nc: 1"));
        assert!(!reads("a: 1\nb: 1\nc: 1"));
        assert!(!reads(&"#".repeat(100)));
        let sent = |kind: &str, count: usize| {
            let all = vec![json!({}); count];
            require_small(&json!({ kind: all })).is_ok()
        };
        assert!(sent("issues", MOST_TASKS) && !sent("issues", MOST_TASKS + 1));
        assert!(sent("goals", MOST_PROJECTS) && !sent("goals", MOST_PROJECTS + 1));
        let long = vec![json!("x"); 2 * MOST_PARTS];
        assert!(require_small(&json!({ "issues": [{ "blockedBy": long }] })).is_err());
        // Each skill has those that are below it too.
        let path = |at: usize| (format!("{}{SKILL}", "a/".repeat(at)), json!(""));
        let nested = (0..460).map(path);
        let nested = nested.chain([(COMPANY.to_owned(), json!("x"))]);
        assert!(read(&Map::from_iter(nested), None).is_err());

        let keys = |count: usize| {
            let line = |at: usize| format!("        K{at}:\n");
            let lines = (0..count).map(line).collect::<String>();
            format!("agents:\n  a:\n    inputs:\n      env:\n{lines}")
        };
        let agent = ("agents/a/AGENTS.md", "x");
        let with = |more: &str| read(&files(&[company, agent, (".paperclip.yaml", more)]), None);
        assert!(with(&keys(MOST_INPUTS)).is_ok());
        assert!(with(&keys(MOST_INPUTS + 1)).is_err());

        let odd = "      - 1\n".repeat(MOST_WARNINGS + 7);
        let odd = format!("schemaVersion: 7\ntasks:\n  a:\n    comments:\n{odd}");
        let all = files(&[company, ("t/a/TASK.md", "x"), (".paperclip.yaml", &odd)]);
        let warnings = read(&all, None).unwrap().warnings;
        assert_eq!(warnings.len(), MOST_WARNINGS + 1);
        assert_eq!(warnings[MOST_WARNINGS], "7 more warnings are left out.");
    }

    #[test]
    fn only_what_is_chosen_is_read() {
        let chosen = ["agents/ada/AGENTS.md", ".paperclip.yaml"];
        let chosen = BTreeSet::from(chosen.map(str::to_owned));
        let files = only(whole_package(), &chosen);
        assert_eq!(files.len(), 3);
        let Package { manifest, warnings } = read(&files, Some(&chosen)).unwrap();
        assert_eq!(manifest["company"], Value::Null);
        assert_eq!(manifest["agents"].as_array().unwrap().len(), 1);
        assert_eq!(manifest["issues"], json!([]));
        let told = warnings.join("\n");
        assert!(!told.contains("agent file is missing"), "{told}");
    }
}
