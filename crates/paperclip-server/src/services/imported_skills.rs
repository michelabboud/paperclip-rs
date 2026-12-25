//! Skills of a package, and which of its agents has which (P84; TS
//! `importPackageFiles` in `services/company-skills.ts`). It is decided before
//! anything is written, so that the preview says what comes of it. A package is
//! from somebody else, and may say anything of where its skills are from.

use std::collections::{HashMap, HashSet};

use paperclip_db::normalize_skill_key;
use serde_json::{Map, Value, json};
use uuid::Uuid;

use super::agent_files::file_path;
use super::agent_skills::{MOST, with_more};
use super::built_in_skills;
use super::company_package::{
    LONGEST_PATH, MOST_SKILL_FILES, Warnings, items, settings_of, text, text_below, texts,
};
use super::imported_files::{bytes_of, size_of};
use super::skill_policy::{SkillPolicyPrincipal, evaluate, normalize_source_type};
use super::skill_publish::normalize_agent_url_key as url_key;
use super::skill_scan::{MAX_SCAN_BYTES, MAX_SCAN_FILES, classify_inventory_kind, snapshot_file};

const SKILL: &str = "SKILL.md";
/// Keys that begin so are of skills that come with Paperclip or its catalog.
/// Others may be taken for them.
const OURS: &str = "paperclipai/";
/// Runs have a folder of this name.
const LONGEST_SLUG: usize = 200;
const LONGEST_KEY: usize = 1000;
/// As long as the rules of a company may say it.
const LONGEST_LOCATOR: usize = 2048;
/// A skill has all that is below it, also other skills. So much more than there
/// is may come of it.
const SPARE: u64 = 64 * 1024 * 1024;
const TIMES: u64 = 2;
/// What is kept of where a skill of GitHub is from. All else means something
/// here that a package cannot know, or says that somebody looked at it.
const OF_GITHUB: [&str; 6] = [
    "owner",
    "repo",
    "ref",
    "trackingRef",
    "repoSkillDir",
    "hostname",
];

/// A skill that the company has already.
#[derive(Debug, Clone)]
pub(crate) struct Has {
    pub id: Option<String>,
    pub key: String,
    pub slug: String,
    /// Whether whoever brings the package in may know of it.
    pub is_seen: bool,
}

/// The skills of the company that they go to, and its rules.
pub(crate) struct Library<'a> {
    pub company: Uuid,
    pub has: &'a [Has],
    /// Keep a skill that is there instead of bringing it in with another name.
    pub skips: bool,
    /// The rules of the company for skills, and for whom they are asked. A new
    /// company has none.
    pub rules: Option<&'a (Value, SkillPolicyPrincipal)>,
}

#[derive(Debug)]
struct New {
    id: Uuid,
    key: String,
    slug: String,
    name: String,
    description: Option<String>,
    kind: &'static str,
    locator: Option<String>,
    metadata: Map<String, Value>,
    /// Where its `SKILL.md` is in the package.
    path: String,
    /// Its other files, as they are called in it.
    more: Vec<String>,
}

#[derive(Debug, Default)]
pub(crate) struct ImportedSkills {
    new: Vec<New>,
    /// What became of each one, for whoever brings them in.
    pub told: Vec<Value>,
    by_key: HashMap<String, String>,
    /// Only names that one skill of the package has.
    by_slug: HashMap<String, String>,
    pub errors: Vec<String>,
    pub warnings: Warnings,
}

/// Those that come with this server. A new company gets them a little later.
pub(crate) fn built_in() -> impl Iterator<Item = Has> {
    built_in_skills::names().map(|(key, slug)| Has {
        id: None,
        key: key.to_owned(),
        slug: slug.to_owned(),
        is_seen: true,
    })
}

/// A key as it is looked for, however somebody wrote it.
fn key_of(said: &str) -> String {
    normalize_skill_key(said).unwrap_or_else(|| said.trim().to_owned())
}

fn slug_of(one: &Value) -> String {
    let slug = text(&one["slug"]).and_then(|slug| url_key(&slug));
    slug.unwrap_or_else(|| "skill".to_owned())
}

/// From where a skill says to be. That it is of a catalog cannot be seen, as
/// each export changes it, so it is one of the company then.
fn kind_of(one: &Value) -> &'static str {
    match one["sourceType"].as_str() {
        Some("github") => "github",
        Some("skills_sh") => "skills_sh",
        Some("url") => "url",
        _ => "managed",
    }
}

/// Whether the rules of the company let somebody bring in this skill. That it is
/// from a place which is allowed is only said by the package, so what counts for
/// skills of unknown origin has to allow it too.
fn may_come(
    (policy, who): &(Value, SkillPolicyPrincipal),
    one: &Value,
    kind: &str,
    keys: [&str; 2],
) -> bool {
    // Whoever says so itself is taken at its word when that is forbidden.
    let told = normalize_source_type(one["sourceType"].as_str());
    let mut from = vec![("workspace", None), (told, None)];
    if kind != "managed" {
        let of = |key: &str| text(&one["metadata"][key]);
        let host = of("hostname").unwrap_or_else(|| "github.com".to_owned());
        let repository = of("owner").zip(of("repo"));
        let repository = repository.map(|(owner, repo)| format!("https://{host}/{owner}/{repo}"));
        let locator = text(&one["sourceLocator"]);
        // `https://host/owner/repo` of a longer one.
        let parts = locator.iter().flat_map(|at| at.split('/').take(5));
        let short = parts.collect::<Vec<_>>().join("/");
        let kind = if kind == "url" { "unknown" } else { "git" };
        for at in [repository, Some(short), locator].into_iter().flatten() {
            from.extend([(kind, Some(at.clone())), (told, Some(at))]);
        }
    }
    let mut asked = vec![json!({ "sourceType": "workspace" })];
    for (kind, at) in from {
        asked.extend(
            keys.map(|key| json!({ "sourceType": kind, "sourceLocator": at, "skillKey": key })),
        );
    }
    asked
        .iter()
        .all(|asked| evaluate(policy, who, "skills.import", asked)["allowed"] == true)
}

fn metadata_of(one: &Value, kind: &str) -> Map<String, Value> {
    let of = |key: &str| text(&one["metadata"][key]);
    let mut kept = Map::new();
    if matches!(kind, "github" | "skills_sh") {
        for key in OF_GITHUB {
            if let Some(said) = of(key) {
                kept.insert(key.to_owned(), json!(said));
            }
        }
        kept.insert("sourceRef".to_owned(), one["sourceRef"].clone());
    }
    if let Some(id) = of("catalogId") {
        kept.insert("importedFromCatalogId".to_owned(), json!(id));
    }
    kept.insert("sourceKind".to_owned(), json!(kind));
    kept
}

pub(crate) fn is_commit(text: &str) -> bool {
    text.len() == 40 && text.bytes().all(|sign| sign.is_ascii_hexdigit())
}

/// The first of these that is free.
fn free(base: &str, taken: &HashSet<String>) -> String {
    let more = (2..).map(|number| format!("{base}-{number}"));
    let mut all = std::iter::once(base.to_owned()).chain(more);
    all.find(|name| !taken.contains(name))
        .expect("there is always one more")
}

/// The place in the package of a file that a skill calls so.
fn place_of(path: &str, name: &str) -> String {
    match path.rsplit_once('/') {
        Some((folder, _)) => format!("{folder}/{name}"),
        None => name.to_owned(),
    }
}

/// Looks for the files of one skill after another.
struct Finder<'a> {
    files: &'a Map<String, Value>,
    /// How many more all skills together may have.
    left: usize,
    /// Whether what is in a file can be read, as one may belong to many skills.
    readable: HashMap<String, bool>,
}

impl Finder<'_> {
    /// How large the file is, or why it cannot be had.
    fn look(&mut self, place: String, name: &str) -> Result<u64, String> {
        let Some(entry) = self.files.get(&place) else {
            return Err(format!("its file {name} is missing from the package"));
        };
        let is_readable = self
            .readable
            .entry(place)
            .or_insert_with(|| entry.is_string() || bytes_of(entry).is_some());
        match *is_readable {
            true => Ok(size_of(entry)),
            false => Err(format!("its file {name} cannot be read")),
        }
    }

    /// The other files of a skill and how large all are, or why it cannot be
    /// brought in.
    fn find(&mut self, one: &Value) -> Result<(Vec<String>, u64), String> {
        let path = one["path"].as_str().unwrap_or_default();
        let count = one["fileInventory"].as_array().map_or(0, Vec::len);
        if path.len() > LONGEST_PATH {
            return Err("its path is too long".to_owned());
        }
        let left = self.left.checked_sub(count);
        self.left = left.ok_or("the skills of the package have too many files")?;
        let main = self.files.get(path).and_then(Value::as_str);
        let main = main.ok_or_else(|| format!("its file {SKILL} is missing from the package"))?;
        let says = |key: &str| one[key].as_str().unwrap_or_default();
        if [main, says("name"), says("description")]
            .iter()
            .any(|text| text.contains('\0'))
        {
            return Err("there is a character in its text that cannot be kept".to_owned());
        }
        let mut size = self.look(path.to_owned(), SKILL)?;
        let (mut all, mut seen) = (Vec::new(), HashSet::from([SKILL]));
        let named = items(&one["fileInventory"]).filter_map(|file| file["path"].as_str());
        for name in named {
            if !seen.insert(name) {
                continue;
            }
            if file_path(name).is_err() {
                return Err("the name of one of its files cannot be used here".to_owned());
            }
            size += self.look(place_of(path, name), name)?;
            all.push(name.to_owned());
        }
        if all.len() >= MAX_SCAN_FILES || size > MAX_SCAN_BYTES {
            return Err("it is too large".to_owned());
        }
        Ok((all, size))
    }
}

/// Why nothing of a package may come in that has a skill like this.
fn refusal(slug: &str, kind: &str, one: &Value, files: &[String]) -> Option<String> {
    if kind == "managed" {
        return None;
    }
    if files
        .iter()
        .any(|name| classify_inventory_kind(name) == "script")
    {
        return Some(format!(
            "External skill source \"{slug}\" contains executable scripts and cannot be imported."
        ));
    }
    let is_pinned = text(&one["sourceRef"]).is_some_and(|commit| is_commit(&commit));
    (kind != "url" && !is_pinned).then(|| {
        format!(
            "External skill source \"{slug}\" must resolve to a pinned Git commit before import."
        )
    })
}

impl ImportedSkills {
    /// Decide what becomes of the skills of a package.
    pub(crate) fn plan(
        manifest: &Value,
        files: &Map<String, Value>,
        library: &Library<'_>,
    ) -> Self {
        let mut plan = Self::default();
        let mut keys: HashSet<String> = library.has.iter().map(|has| has.key.clone()).collect();
        let mut slugs: HashSet<String> = library.has.iter().map(|has| has.slug.clone()).collect();
        let mut of_key: HashMap<&str, &Has> = HashMap::new();
        let mut of_slug: HashMap<&str, &Has> = HashMap::new();
        let (seen, hidden): (Vec<_>, Vec<_>) = library.has.iter().partition(|has| has.is_seen);
        for has in seen.into_iter().chain(hidden) {
            of_key.entry(&has.key).or_insert(has);
            of_slug.entry(&has.slug).or_insert(has);
        }
        let mut counts: HashMap<String, usize> = HashMap::new();
        for one in items(&manifest["skills"]) {
            *counts.entry(slug_of(one)).or_default() += 1;
        }
        let there = files.values().map(size_of).fold(0, u64::saturating_add);
        let mut room = there.saturating_mul(TIMES).saturating_add(SPARE);
        let mut came: HashSet<String> = HashSet::new();
        let mut finder = Finder {
            files,
            left: MOST_SKILL_FILES,
            readable: HashMap::new(),
        };

        for one in items(&manifest["skills"]) {
            let slug = slug_of(one);
            let said = text(&one["key"]).map_or_else(|| slug.clone(), |key| key_of(&key));
            let mut left_out = |why: &str| {
                let slug: String = slug.chars().take(LONGEST_SLUG).collect();
                plan.warnings
                    .push(format!("Skill {slug} was left out because {why}."));
            };
            if slug.len() > LONGEST_SLUG || said.len() > LONGEST_KEY {
                left_out("its name is too long");
                continue;
            }
            // Without a key of its own it is one of this company.
            let key = match said.contains('/') {
                true => said.clone(),
                false => format!("company/{}/{said}", library.company),
            };
            if !came.insert(key.clone()) {
                left_out("another one of the package has the same key");
                continue;
            }
            let mut told = |action: &str, id: Value, to: (&str, &str), reason: Value| {
                plan.told.push(json!({
                    "originalKey": said, "originalSlug": slug, "action": action,
                    "id": id, "key": to.0, "slug": to.1, "reason": reason,
                }));
                plan.by_key.insert(said.clone(), to.0.to_owned());
                if counts[&slug] == 1 {
                    plan.by_slug.insert(slug.clone(), to.0.to_owned());
                }
            };
            if key.starts_with(built_in_skills::PREFIX) {
                // They are only taken from the server itself.
                match of_key.get(key.as_str()) {
                    Some(has) => told(
                        "skipped",
                        json!(has.id),
                        (has.key.as_str(), has.slug.as_str()),
                        json!("It comes with Paperclip."),
                    ),
                    None => left_out("only Paperclip itself brings skills with such a key"),
                }
                continue;
            }
            let locator = one["sourceLocator"].as_str().unwrap_or_default();
            if locator.len() > LONGEST_LOCATOR || locator.contains('\0') {
                left_out("what it says of where it is from cannot be kept");
                continue;
            }
            let kind = kind_of(one);
            if library
                .rules
                .is_some_and(|rules| !may_come(rules, one, kind, [&said, &key]))
            {
                left_out("the rules of the company do not let you bring it in");
                continue;
            }
            let (more, size) = match finder.find(one) {
                Ok(found) => found,
                Err(why) => {
                    left_out(&why);
                    continue;
                }
            };
            if let Some(why) = refusal(&slug, kind, one, &more) {
                plan.errors.push(why);
                continue;
            }
            let conflict = of_key
                .get(key.as_str())
                .or_else(|| of_slug.get(slug.as_str()));
            if let Some(has) = conflict.filter(|has| library.skips && has.is_seen) {
                let why = json!("Existing skill matched; skip strategy.");
                let to = (has.key.as_str(), has.slug.as_str());
                told("skipped", json!(has.id), to, why);
                plan.warnings.push(format!(
                    "Skill {slug} is not brought in; the skill {} that is there is kept.",
                    has.slug
                ));
                continue;
            }
            if size > room {
                left_out("the skills of the package are too large together");
                continue;
            }
            room -= size;
            let mut metadata = metadata_of(one, kind);
            let (mut new_key, mut new_slug) = (key, slug.clone());
            let (mut action, mut reason) = ("created", Value::Null);
            let id = paperclip_domain::new_id();
            // Whoever sets up an agent of Paperclip later would take it for the
            // skill of that agent.
            if conflict.is_some() || new_key.starts_with(OURS) {
                new_slug = free(&slug, &slugs);
                new_key = free(&format!("company/{}/{new_slug}", library.company), &keys);
                metadata.insert("importedFromSkillKey".to_owned(), json!(said));
                metadata.insert("importedFromSkillSlug".to_owned(), json!(slug));
                action = "renamed";
                reason = json!(format!("Its key or name is taken; it is {new_key} here."));
            }
            told(action, json!(id), (&new_key, &new_slug), reason);
            if action == "renamed" {
                plan.warnings.push(format!(
                    "Skill {slug} comes in as {new_slug} with the key {new_key}, as its own is taken."
                ));
            }
            let path = one["path"].as_str().unwrap_or_default().to_owned();
            let main = files.get(&path).and_then(Value::as_str);
            if main.is_none_or(|main| text_below(main).is_empty()) {
                plan.warnings.push(format!(
                    "Skill {slug} has no text; the package only says where it is from."
                ));
            }
            metadata.insert("skillKey".to_owned(), json!(new_key));
            keys.insert(new_key.clone());
            slugs.insert(new_slug.clone());
            came.insert(new_key.clone());
            plan.new.push(New {
                id,
                key: new_key,
                slug: new_slug,
                name: text(&one["name"]).unwrap_or_else(|| slug.clone()),
                description: text(&one["description"]),
                kind,
                locator: text(&one["sourceLocator"]).filter(|_| kind != "managed"),
                metadata,
                path,
                more,
            });
        }
        plan
    }

    /// What the company calls a skill that an agent of the package has.
    fn here(&self, said: &str) -> Option<&str> {
        let found = self.by_key.get(said).or_else(|| self.by_slug.get(said));
        found.map(String::as_str)
    }

    /// Say which skills of these agents nobody has.
    pub(crate) fn miss<'a>(&mut self, agents: impl Iterator<Item = &'a Value>, has: &[Has]) {
        let seen = has.iter().filter(|has| has.is_seen);
        let there: HashSet<&str> = seen
            .flat_map(|has| [has.key.as_str(), has.slug.as_str()])
            .collect();
        for agent in agents {
            let slug = agent["slug"].as_str().unwrap_or_default();
            for said in texts(&agent["skills"]) {
                let key = key_of(&said);
                if self.here(&key).is_none() && !there.contains(key.as_str()) {
                    self.warnings.push(format!(
                        "Agent {slug} references skill {said}, but that skill is not present in the package."
                    ));
                }
            }
        }
    }

    /// The settings of an agent of the package, with its skills.
    pub(crate) fn give(&self, agent: &Value, config: &Value, warnings: &mut Vec<String>) -> Value {
        let all = texts(&agent["skills"]);
        if all.len() > MOST {
            warnings.push(format!(
                "Agent {} has only the first {MOST} of its skills, as no agent can have more.",
                agent["slug"].as_str().unwrap_or_default()
            ));
        }
        let all: Vec<String> = all.iter().take(MOST).map(|said| key_of(said)).collect();
        let keys = all.iter().map(|key| self.here(key).unwrap_or(key));
        with_more(config, &keys.collect::<Vec<_>>())
    }

    /// All that is new with its files, to be written.
    pub(crate) fn written(&self, files: &Map<String, Value>) -> Vec<Value> {
        let write = |new: &New| {
            let main = (SKILL, new.path.clone());
            let more = new
                .more
                .iter()
                .map(|name| (name.as_str(), place_of(&new.path, name)));
            let own = std::iter::once(main)
                .chain(more)
                .filter_map(|(name, place)| {
                    let bytes = bytes_of(files.get(&place)?)?;
                    let file = snapshot_file(name, &classify_inventory_kind(name), &bytes, false);
                    let mut written = json!({ "path": file.path, "kind": file.kind });
                    if let Some(encoding) = file.encoding {
                        written["encoding"] = json!(encoding);
                    }
                    written["content"] = Value::String(file.content);
                    Some(written)
                });
            let own = Value::Array(own.collect()).to_string();
            let markdown = files.get(&new.path).and_then(Value::as_str);
            let markdown = markdown.unwrap_or_default();
            let head = settings_of(markdown);
            let metadata = &head["metadata"];
            let lists = [
                &head["categories"],
                &head["tags"],
                &metadata["categories"],
                &metadata["tags"],
            ];
            let mut seen = HashSet::new();
            let mut categories: Vec<String> = lists.into_iter().flat_map(texts).collect();
            categories.retain(|one| seen.insert(one.to_lowercase()));
            let mut written = json!({
                "id": new.id, "key": new.key, "slug": new.slug, "name": new.name,
                "description": new.description, "markdown": markdown, "categories": categories,
                "source_type": new.kind, "source_locator": new.locator, "metadata": new.metadata,
            });
            written["files"] = Value::String(own);
            written
        };
        self.new.iter().map(write).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const COMMIT: &str = "0123456789012345678901234567890123456789";

    fn skill(key: &str, slug: &str, kind: &str) -> Value {
        json!({
            "key": key, "slug": slug, "name": slug, "path": format!("skills/{slug}/SKILL.md"),
            "sourceType": kind, "sourceRef": COMMIT,
            "fileInventory": [{ "path": "SKILL.md" }],
        })
    }

    fn files(slugs: &[&str]) -> Map<String, Value> {
        let all = slugs
            .iter()
            .map(|slug| (format!("skills/{slug}/SKILL.md"), json!("Do it.")));
        all.collect()
    }

    fn has(key: &str, slug: &str, is_seen: bool) -> Has {
        Has {
            id: Some("1".to_owned()),
            key: key.to_owned(),
            slug: slug.to_owned(),
            is_seen,
        }
    }

    /// A company that takes nothing from two places, and no skill of this key.
    fn plan(
        skills: &[Value],
        files: &Map<String, Value>,
        has: &[Has],
        skips: bool,
    ) -> ImportedSkills {
        let deny = |id: &str, resources: Value| {
            json!({
                "id": id, "priority": 1, "effect": "deny", "subject": { "type": "all_agents" },
                "actions": ["skills.import"], "resources": resources,
            })
        };
        let policy = json!({
            "materialized": true, "revision": 1, "defaultEffect": "allow",
            "rules": [
                deny("a", json!({
                    "sourceLocators": ["https://bad.example", "https://github.com/bad/repo"],
                })),
                deny("b", json!({
                    "skillKeys": ["bad/key", format!("company/{}/kept", Uuid::nil())],
                })),
            ],
        });
        plan_by(&policy, skills, files, has, skips)
    }

    fn plan_by(
        policy: &Value,
        skills: &[Value],
        files: &Map<String, Value>,
        has: &[Has],
        skips: bool,
    ) -> ImportedSkills {
        let rules = (policy.clone(), SkillPolicyPrincipal::agent("a", None));
        let library = Library {
            company: Uuid::nil(),
            has,
            skips,
            rules: Some(&rules),
        };
        ImportedSkills::plan(&json!({ "skills": skills }), files, &library)
    }

    fn done(plan: &ImportedSkills) -> Vec<(&str, &str)> {
        let all = plan.told.iter();
        all.map(|one| {
            (
                one["action"].as_str().unwrap(),
                one["key"].as_str().unwrap(),
            )
        })
        .collect()
    }

    #[test]
    fn agents_get_the_skills_under_the_names_they_have_here() {
        let own = format!("company/{}", Uuid::nil());
        let all = [
            skill("fly", "fly", "catalog"),
            skill("acme/dive", "dive", "catalog"),
            skill("acme/swim", "swim", "catalog"),
        ];
        let files = files(&["fly", "dive", "swim"]);
        let there = [
            has("acme/dive", "deep", true),
            has("hidden/swim", "swim", false),
        ];
        let agent =
            json!({ "slug": "ada", "skills": ["Fly", "Acme/dive", "swim", "gone", "deep"] });
        for (skips, dives) in [
            (true, "acme/dive".to_owned()),
            (false, format!("{own}/dive")),
        ] {
            let mut plan = plan(&all, &files, &there, skips);
            let (flies, swims) = (format!("{own}/fly"), format!("{own}/swim-2"));
            let action = if skips { "skipped" } else { "renamed" };
            // Nobody is told of one that they may not see.
            assert_eq!(
                done(&plan),
                [
                    ("created", &*flies),
                    (action, &*dives),
                    ("renamed", &*swims)
                ]
            );
            let given = plan.give(&agent, &json!({ "model": "x" }), &mut Vec::new());
            assert_eq!(
                given["paperclipSkillSync"]["desiredSkills"],
                json!([flies, dives, swims, "gone", "deep"])
            );
            plan.warnings = Warnings::default();
            plan.miss(std::iter::once(&agent), &there);
            assert_eq!(plan.warnings.all.len(), 1, "{:?}", plan.warnings);
            assert_eq!(plan.written(&files).len(), if skips { 2 } else { 3 });
        }
    }

    #[test]
    fn a_package_cannot_say_that_a_skill_is_from_somebody_else() {
        let there: Vec<Has> = built_in().collect();
        let known = &there[0];
        let mut told = skill("acme/told", "told", "catalog");
        told["metadata"] = json!({
            "catalogId": "c", "sourceKind": "paperclip_bundled", "accessSourceId": "a",
            "auditVerdict": "pass", "skillSourceId": "s", "installedHash": "h",
        });
        // The skill that an agent of Paperclip gets as soon as somebody sets it up.
        let coach = "paperclipai/bundled/paperclip-operations/reflection-coach";
        let all = [
            skill(&known.key, "other", "catalog"),
            skill("PaperclipAI/paperclip/new", "new", "github"),
            told,
            skill(coach, "coach", "catalog"),
        ];
        let files = files(&["other", "new", "told", "coach"]);
        let plan = plan(&all, &files, &there, false);
        let own = format!("company/{}/coach", Uuid::nil());
        assert_eq!(
            done(&plan),
            [
                ("skipped", &*known.key),
                ("created", "acme/told"),
                ("renamed", &*own),
            ]
        );
        let agent = json!({ "skills": [coach] });
        let given = plan.give(&agent, &json!({}), &mut Vec::new());
        assert_eq!(given["paperclipSkillSync"]["desiredSkills"], json!([own]));
        let written = plan.written(&files);
        assert_eq!(written[0]["source_type"], "managed");
        assert_eq!(
            written[0]["metadata"],
            json!({
                "importedFromCatalogId": "c", "sourceKind": "managed", "skillKey": "acme/told",
            })
        );
    }

    #[test]
    fn the_rules_of_the_company_hold_whatever_a_package_says() {
        let files = files(&["a", "b", "c", "d", "e", "kept"]);
        let from = |mut one: Value, owner: &str| {
            one["metadata"] = json!({ "owner": owner, "repo": "Repo" });
            one["sourceLocator"] = json!(format!("https://github.com/{owner}/Repo/tree/x/a"));
            one
        };
        let mut link = skill("url/x/c", "c", "url");
        link["sourceLocator"] = json!("https://bad.example");
        let mut only_link = skill("o/r/e", "e", "github");
        only_link["sourceLocator"] = json!("https://github.com/bad/repo/tree/x/e");
        let all = [
            only_link,
            skill("kept", "kept", "catalog"),
            from(skill("o/r/a", "a", "github"), "Bad"),
            skill("Bad/Key", "b", "catalog"),
            link,
            from(skill("o/r/d", "d", "github"), "good"),
        ];
        let plan_of = plan(&all, &files, &[], false);
        assert_eq!(done(&plan_of), [("created", "o/r/d")]);
        assert_eq!(plan_of.warnings.all.len(), 5);

        // That something is from an allowed place is no proof.
        let policy = json!({
            "materialized": true, "revision": 1, "defaultEffect": "deny",
            "rules": [{
                "id": "a", "priority": 1, "effect": "allow", "subject": { "type": "all_agents" },
                "actions": ["skills.import"],
                "resources": { "sourceTypes": ["catalog", "git"] },
            }],
        });
        let mut said = skill("acme/x", "b", "catalog");
        said["metadata"] = json!({ "catalogId": "x" });
        let all = [said, from(skill("o/r/d", "d", "github"), "good")];
        let plan = plan_by(&policy, &all, &files, &[], false);
        assert!(plan.told.is_empty(), "{:?}", plan.told);
    }

    #[test]
    fn skills_from_outside_have_no_scripts_and_do_not_change() {
        let mut files = files(&["a", "b", "d"]);
        files.insert("skills/a/run.sh".to_owned(), json!("x"));
        let mut with_script = skill("o/r/a", "a", "github");
        with_script["fileInventory"] = json!([{ "path": "run.sh", "kind": "other" }]);
        let mut moves = skill("o/r/b", "b", "github");
        moves["sourceRef"] = json!("main");
        let good = skill("o/r/d", "d", "github");
        let plan_of = plan(&[with_script.clone(), moves, good], &files, &[], false);
        assert_eq!(plan_of.errors.len(), 2, "{:?}", plan_of.errors);
        assert_eq!(done(&plan_of), [("created", "o/r/d")]);

        // One that was made in a company may have them.
        with_script["sourceType"] = json!("catalog");
        let plan = plan(&[with_script], &files, &[], false);
        assert_eq!(files_in(&plan.written(&files)[0])[1]["kind"], "script");
    }

    fn files_in(written: &Value) -> Value {
        serde_json::from_str(written["files"].as_str().unwrap()).unwrap()
    }

    #[test]
    fn what_is_wrong_with_a_skill_leaves_it_out() {
        let mut files = files(&["a", "b", "large"]);
        files.insert(
            "skills/b/x".to_owned(),
            json!({ "encoding": "base64", "data": "AP8=" }),
        );
        let below = |path: &str| {
            let mut one = skill("x/b", "b", "catalog");
            one["fileInventory"] = json!([{ "path": path }]);
            one
        };
        files.insert(
            "skills/b/bad".to_owned(),
            json!({ "encoding": "base64", "data": "?" }),
        );
        files.insert("skills/nul/SKILL.md".to_owned(), json!("a\0b"));
        // What a manifest says that was not made from the files.
        let mut deep = below("x");
        let path = format!("{}/SKILL.md", "x".repeat(LONGEST_PATH));
        files.insert(path.clone(), json!("Do it."));
        deep["path"] = json!(path);
        let mut nowhere = below("x");
        nowhere["sourceLocator"] = json!("https://a.example/\0");
        let mut far = below("x");
        far["sourceLocator"] = json!("x".repeat(LONGEST_LOCATOR + 1));
        let mut many = below("x");
        many["fileInventory"] = json!(vec![json!({ "path": "x" }); MOST_SKILL_FILES + 1]);
        for wrong in [
            below("../a/SKILL.md"),
            below("gone"),
            skill("x/gone", "gone", "catalog"),
            skill("x/long", &"x".repeat(LONGEST_SLUG + 1), "catalog"),
            below("bad"),
            skill("x/nul", "nul", "catalog"),
            deep,
            many,
            nowhere,
            far,
        ] {
            let plan = plan(&[wrong], &files, &[], false);
            assert_eq!((plan.new.len(), plan.warnings.all.len()), (0, 1));
        }
        let twice = [skill("x/a", "a", "catalog"), skill("x/a", "b", "catalog")];
        assert_eq!(plan(&twice, &files, &[], false).new.len(), 1);
        let plan = plan(&[below("x")], &files, &[], false);
        assert_eq!(
            files_in(&plan.written(&files)[0])[1],
            json!({ "path": "x", "kind": "other", "encoding": "base64", "content": "AP8=" })
        );
    }

    #[test]
    fn a_large_file_is_not_copied_for_many_skills() {
        let large = "x".repeat(40 * 1024 * 1024);
        let mut files: Map<String, Value> = Map::new();
        files.insert("skills/large".to_owned(), json!(large));
        let all: Vec<_> = (0..9)
            .map(|at| {
                let mut one = skill(&format!("x/{at}"), &format!("s{at}"), "catalog");
                one["path"] = json!("skills/SKILL.md");
                one["fileInventory"] = json!([{ "path": "large" }]);
                one
            })
            .collect();
        files.insert("skills/SKILL.md".to_owned(), json!("Do it."));
        let plan = plan(&all, &files, &[], false);
        // Twice what there is, and 64 MiB.
        assert_eq!((plan.new.len(), plan.warnings.all.len()), (3, 6));
    }
}
