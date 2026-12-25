//! Which skills of its company an agent has (P17 b; TS
//! `readPaperclipSkillSyncPreference` and what goes with it in
//! `packages/adapter-utils/src/server-utils.ts`, and
//! `resolveDesiredSkillAssignment` in `routes/agents.ts`).

use std::collections::HashSet;

use paperclip_db::{Store, StoreError, normalize_skill_key, normalize_skill_slug_segment};
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use super::skill_access::{filter_visible_skills, skill_visibility};
use crate::auth::Actor;
use crate::error::ApiError;

/// Where the settings of an agent have them.
const SETTING: &str = "paperclipSkillSync";
/// How to work with this server. Whoever has it in the library has these.
const ALWAYS: [&str; 3] = [
    "paperclipai/paperclip/paperclip",
    "paperclipai/paperclip/complain",
    "paperclipai/paperclip/suggestion-box",
];
/// An agent is told of each one in every run.
pub(crate) const MOST: usize = 500;

/// Whether what runs with this adapter can read files of this server, and
/// hears what it is told before its task.
pub(crate) fn has_skills(adapter_type: &str) -> bool {
    const THOSE: [&str; 10] = [
        "acpx_local",
        "claude_local",
        "codex_local",
        "cursor",
        "gemini_local",
        "grok_local",
        "hermes_local",
        "kimi_local",
        "opencode_local",
        "pi_local",
    ];
    THOSE.contains(&adapter_type)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Choice {
    pub key: String,
    /// None for the newest, whichever that is.
    pub version: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Mode {
    Add,
    Remove,
    Replace,
}

/// The first of each key.
fn unique(all: Vec<Choice>) -> Vec<Choice> {
    let mut seen = HashSet::new();
    let mut all = all;
    all.retain(|one| !one.key.is_empty() && seen.insert(one.key.clone()));
    all
}

/// What the settings say. Anything else in them is passed over.
pub(crate) fn choices(config: &Value) -> Vec<Choice> {
    let said = config[SETTING]["desiredSkills"].as_array();
    let read = |one: &Value| {
        let key = one.as_str().or_else(|| one["key"].as_str())?.trim();
        let version = one.get("versionId").and_then(Value::as_str);
        let version = version.map(str::trim).filter(|id| !id.is_empty());
        Some(Choice {
            key: key.to_owned(),
            version: version.map(str::to_owned),
        })
    };
    unique(said.into_iter().flatten().filter_map(read).collect())
}

/// The settings with these skills.
fn with_choices(config: &Value, all: &[Choice]) -> Value {
    let mut config = config.clone();
    if !config.is_object() {
        config = json!({});
    }
    if !config[SETTING].is_object() {
        config[SETTING] = json!({});
    }
    let is_pinned = all.iter().any(|one| one.version.is_some());
    let written = all.iter().map(|one| match is_pinned {
        true => json!({ "key": one.key, "versionId": one.version }),
        false => json!(one.key),
    });
    config[SETTING]["desiredSkills"] = written.collect();
    config
}

/// The settings with these skills as well, where they do not name them yet.
pub(crate) fn with_more(config: &Value, keys: &[&str]) -> Value {
    let mut all = choices(config);
    let had = all.len();
    for key in keys {
        if !all.iter().any(|one| one.key == *key) {
            all.push(Choice {
                key: (*key).to_owned(),
                version: None,
            });
        }
    }
    match all.len() > had {
        true => with_choices(config, &all),
        false => config.clone(),
    }
}

/// What a request asks for: keys, or keys with a version.
pub(crate) fn asked(said: &Value) -> Result<Vec<Choice>, ApiError> {
    let wrong = || {
        ApiError::validation(
            "desiredSkills must be a list of skill keys, or of { key, versionId } with an id or null",
        )
    };
    let said = said.as_array().ok_or_else(wrong)?;
    if said.len() > MOST {
        return Err(ApiError::validation(format!(
            "An agent can have at most {MOST} skills"
        )));
    }
    let read = |one: &Value| {
        let (key, version) = match one {
            Value::String(key) => (key.as_str(), None),
            Value::Object(fields) => {
                let key = fields.get("key").and_then(Value::as_str);
                let version = match fields.get("versionId") {
                    None | Some(Value::Null) => None,
                    Some(id) => {
                        let id = id.as_str().and_then(|id| Uuid::parse_str(id).ok());
                        Some(id.ok_or_else(wrong)?.to_string())
                    }
                };
                (key.ok_or_else(wrong)?, version)
            }
            _ => return Err(wrong()),
        };
        if key.is_empty() {
            return Err(wrong());
        }
        Ok(Choice {
            key: key.trim().to_owned(),
            version,
        })
    };
    let all: Result<Vec<_>, ApiError> = said.iter().map(read).collect();
    Ok(unique(all?))
}

/// Whether an agent may stay with a version of a skill. Else it always has the
/// newest one, also where its settings name another.
pub(crate) async fn may_pin(store: &Store) -> Result<bool, StoreError> {
    let settings = store.get_instance_settings().await?;
    Ok(settings["experimental"]["enableBetaSkills"] == true)
}

pub(crate) fn field<'v>(skill: &'v Value, name: &str) -> &'v str {
    skill[name].as_str().unwrap_or_default()
}

/// The skills of a company that somebody may see.
pub(crate) struct Library(pub Vec<Value>);

enum Found<'a> {
    One(&'a Value),
    Several,
    None,
}

impl Library {
    pub async fn seen_by(store: &Store, by: &Actor, company: Uuid) -> Result<Self, StoreError> {
        let visibility = skill_visibility(store, Some(by), company).await?;
        let mut all = store.list_company_skills(company, None).await?;
        all = filter_visible_skills(all, &visibility);
        all.sort_by(|a, b| field(a, "key").cmp(field(b, "key")));
        Ok(Self(all))
    }

    /// By its id, its key, or its short name where only one has it.
    fn find(&self, name: &str) -> Found<'_> {
        let by = |what: &str, value: &str| self.0.iter().find(|one| field(one, what) == value);
        if let Some(one) = by("id", name) {
            return Found::One(one);
        }
        if let Some(one) = normalize_skill_key(name).and_then(|key| by("key", &key)) {
            return Found::One(one);
        }
        let slug = normalize_skill_slug_segment(name).unwrap_or_default();
        let mut of_name = self.0.iter().filter(|one| field(one, "slug") == slug);
        match (of_name.next(), of_name.next()) {
            (Some(one), None) => Found::One(one),
            (Some(_), Some(_)) => Found::Several,
            _ => Found::None,
        }
    }

    /// The same with the keys of the library. What it does not have stays as
    /// it is, so that it is seen and can be taken away.
    fn settled(&self, all: &[Choice]) -> Vec<Choice> {
        let settle = |one: &Choice| match self.find(&one.key) {
            Found::One(skill) => Choice {
                key: field(skill, "key").to_owned(),
                version: one.version.clone(),
            },
            Found::Several | Found::None => one.clone(),
        };
        unique(all.iter().map(settle).collect())
    }

    /// Those an agent with these settings has, in the order of its settings,
    /// with those that every agent has first.
    pub fn choices(&self, config: &Value) -> Vec<Choice> {
        let has = |key: &str| self.0.iter().any(|one| field(one, "key") == key);
        let always = ALWAYS.into_iter().filter(|&key| has(ALWAYS[0]) && has(key));
        let always = always.map(|key| Choice {
            key: key.to_owned(),
            version: None,
        });
        let own = self.settled(&choices(config));
        // A version that was chosen for one of these counts.
        let always = always.map(|one| {
            let chosen = own.iter().find(|other| other.key == one.key);
            chosen.cloned().unwrap_or(one)
        });
        let always: Vec<_> = always.collect();
        unique(always.into_iter().chain(own.iter().cloned()).collect())
    }

    /// Why this one cannot be had. Whether it is there and hidden is not said.
    pub fn why_not(&self, name: &str) -> &'static str {
        match self.find(name) {
            Found::Several => "several skills have this name, so one of them has to be chosen",
            _ => "it is not in the library of the company, or may not be seen",
        }
    }

    pub fn of_key(&self, key: &str) -> Option<&Value> {
        self.0.iter().find(|one| field(one, "key") == key)
    }
}

/// The settings of an agent after somebody asked for these skills, and which
/// ones it has then.
///
/// `is_new` when the agent is about to be made: then each one must be there.
pub(crate) async fn chosen(
    store: &Store,
    by: &Actor,
    company: Uuid,
    config: &Value,
    (mode, all): (Mode, &[Choice]),
    is_new: bool,
) -> Result<(Value, Vec<Choice>), ApiError> {
    let library = Library::seen_by(store, by, company).await?;
    let (mut several, mut missing) = (Vec::new(), Vec::new());
    // What cannot be told apart can still be taken away as it was written.
    for one in all.iter().filter(|_| mode != Mode::Remove) {
        match library.find(&one.key) {
            Found::One(skill) => pinned_one(store, company, skill, one).await?,
            Found::Several => several.push(one.key.as_str()),
            Found::None => missing.push(one.key.as_str()),
        }
    }
    if !is_new {
        missing.clear();
    }
    let mut problems = Vec::new();
    for (what, mut names) in [("ambiguous", several), ("unknown", missing)] {
        if !names.is_empty() {
            names.sort_unstable();
            problems.push(format!("{what} references: {}", names.join(", ")));
        }
    }
    if !problems.is_empty() {
        let problems = problems.join("; ");
        return Err(ApiError::validation(format!(
            "Invalid company skill selection ({problems})."
        )));
    }
    let asked = library.settled(all);
    let mut next = library.settled(&choices(config));
    let is_asked = |key: &str| asked.iter().any(|one| one.key == key);
    match mode {
        Mode::Replace => next = asked,
        Mode::Remove => next.retain(|one| !is_asked(&one.key)),
        Mode::Add => {
            for one in asked {
                match next.iter_mut().find(|had| had.key == one.key) {
                    Some(had) => *had = one,
                    None => next.push(one),
                }
            }
        }
    }
    if next.len() > MOST {
        return Err(ApiError::validation(format!(
            "An agent can have at most {MOST} skills"
        )));
    }
    Ok((with_choices(config, &next), next))
}

/// A version that is asked for must be one of that skill.
async fn pinned_one(
    store: &Store,
    company: Uuid,
    skill: &Value,
    one: &Choice,
) -> Result<(), ApiError> {
    let Some(version) = &one.version else {
        return Ok(());
    };
    if !may_pin(store).await? {
        return Err(ApiError::bad_request(
            "Beta skill version pins require the Beta skills experimental setting to be enabled.",
        ));
    }
    let ids = Uuid::parse_str(field(skill, "id")).and_then(|id| Ok((id, version.parse()?)));
    let (id, version) = ids.map_err(|_| ApiError::internal("a skill without an id"))?;
    match store.get_skill_version(company, id, version).await {
        Ok(_) => Ok(()),
        Err(StoreError::NotFound(_)) => Err(ApiError::validation(
            "Selected skill version does not belong to the requested company skill.",
        )),
        Err(err) => Err(err.into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn library(keys: &[(&str, &str)]) -> Library {
        let row = |(key, slug): &(&str, &str)| json!({ "id": key, "key": key, "slug": slug });
        Library(keys.iter().map(row).collect())
    }

    fn keys(all: &[Choice]) -> Vec<&str> {
        all.iter().map(|one| one.key.as_str()).collect()
    }

    #[test]
    fn settings_are_read_as_they_were_written() {
        let id = Uuid::new_v4().to_string();
        let config = json!({ "model": "a", "paperclipSkillSync": { "other": 1, "desiredSkills": [
            " review ", { "key": "plan", "versionId": id }, { "key": "review" }, 3, "", { "a": 1 },
        ]}});
        let read = choices(&config);
        assert_eq!(keys(&read), ["review", "plan"]);
        assert_eq!(read[1].version.as_ref(), Some(&id));
        let written = with_choices(&config, &read);
        assert_eq!(written["model"], "a");
        assert_eq!(
            written["paperclipSkillSync"],
            json!({ "other": 1, "desiredSkills": [
                { "key": "review", "versionId": null }, { "key": "plan", "versionId": id },
            ]})
        );
        assert_eq!(choices(&written), read);
        let plain = with_choices(&Value::Null, &read[..1]);
        assert_eq!(
            plain,
            json!({ "paperclipSkillSync": { "desiredSkills": ["review"] } })
        );
        for nothing in [json!({}), json!({ "paperclipSkillSync": [1] }), Value::Null] {
            assert!(choices(&nothing).is_empty(), "{nothing}");
        }
    }

    #[test]
    fn a_request_names_skills() {
        let id = Uuid::new_v4().to_string();
        let all = asked(&json!(["a", { "key": "b", "versionId": id }, "a"])).unwrap();
        assert_eq!(keys(&all), ["a", "b"]);
        for wrong in [
            json!(null),
            json!("a"),
            json!([1]),
            json!([""]),
            json!([{ "versionId": null }]),
            json!([{ "key": "a", "versionId": "1" }]),
            json!(vec!["a"; MOST + 1]),
        ] {
            assert!(asked(&wrong).is_err(), "{wrong}");
        }
    }

    #[test]
    fn a_skill_goes_by_its_key_or_by_a_name_that_only_it_has() {
        let has = library(&[
            ("us/review", "review"),
            ("us/plan", "plan"),
            ("a/plan", "plan"),
        ]);
        let config = |all: &[&str]| json!({ "paperclipSkillSync": { "desiredSkills": all } });
        let found = has.choices(&config(&["Review", "us/review", "plan", "US/Plan", "gone"]));
        assert_eq!(keys(&found), ["us/review", "plan", "us/plan", "gone"]);
        assert!(has.choices(&json!({})).is_empty());

        // How to work with the server is always among them.
        let [server, complain, _] = ALWAYS;
        let has = library(&[(server, "paperclip"), (complain, "complain"), ("a", "a")]);
        let found = has.choices(&config(&["a", "complain"]));
        assert_eq!(keys(&found), [server, complain, "a"]);
        let has = library(&[(complain, "complain")]);
        assert!(has.choices(&json!({})).is_empty());
    }
}
