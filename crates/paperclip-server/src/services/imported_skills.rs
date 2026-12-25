//! Skills of a package, and which of its agents has which (P84; TS
//! `importPackageFiles` in `services/company-skills.ts`). It is decided before
//! anything is written, so that the preview says what comes of it. A package is
//! from somebody else, and may say anything of where its skills are from.

use std::collections::{HashMap, HashSet};

use serde_json::{Map, Value, json};
use uuid::Uuid;

use super::agent_files::file_path;
use super::agent_skills::{MOST, with_more};
use super::built_in_skills;
use super::company_package::{items, settings_of, text, texts};
use super::imported_files::{bytes_of, size_of};
use super::skill_policy::normalize_source_type;
use super::skill_publish::normalize_agent_url_key as url_key;
use super::skill_scan::{MAX_SCAN_BYTES, MAX_SCAN_FILES, classify_inventory_kind, snapshot_file};

const SKILL: &str = "SKILL.md";
/// Runs have a folder of this name.
const LONGEST_SLUG: usize = 200;
const LONGEST_KEY: usize = 1000;
/// A skill has all that is below it, also other skills. So much more than there
/// is may come of it.
const SPARE: u64 = 64 * 1024 * 1024;
const TIMES: u64 = 2;
/// What may be kept of where a skill is from. The rest means something here that
/// a package cannot know, or says that somebody looked at it.
const OF_GITHUB: [&str; 6] = [
    "owner",
    "repo",
    "ref",
    "trackingRef",
    "repoSkillDir",
    "hostname",
];
const OF_CATALOG: [&str; 11] = [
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

/// From where a skill is, as the rules of a company name it.
pub(crate) type Origin = (&'static str, Option<String>);

/// The skills of the company that they go to, and its rules.
pub(crate) struct Library<'a> {
    pub company: Uuid,
    pub has: &'a [Has],
    /// Keep a skill that is there instead of bringing it in with another name.
    pub skips: bool,
    /// From where the company does not let this person bring in skills.
    pub denied: &'a HashSet<Origin>,
}

#[derive(Debug)]
struct New {
    id: Uuid,
    key: String,
    slug: String,
    name: String,
    description: Option<String>,
    origin: Origin,
    metadata: Map<String, Value>,
    /// Where its files are in the package, and what they are called in it.
    files: Vec<(String, String)>,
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
    pub warnings: Vec<String>,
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

fn slug_of(one: &Value) -> String {
    let slug = text(&one["slug"]).and_then(|slug| url_key(&slug));
    slug.unwrap_or_else(|| "skill".to_owned())
}

fn has_catalog(one: &Value) -> bool {
    OF_CATALOG
        .iter()
        .any(|key| text(&one["metadata"][key]).is_some())
}

/// From where a skill of a package says to be.
pub(crate) fn origin_of(one: &Value) -> Origin {
    let locator = text(&one["sourceLocator"]);
    match one["sourceType"].as_str() {
        Some("github") => ("github", locator),
        Some("skills_sh") => ("skills_sh", locator),
        Some("url") => ("url", locator),
        Some("catalog") if has_catalog(one) => ("catalog", None),
        _ => ("managed", None),
    }
}

/// All of them, each once, as the rules of a company see them.
pub(crate) fn origins(manifest: &Value) -> HashSet<Origin> {
    items(&manifest["skills"]).map(origin_of).collect()
}

/// The same for a question to these rules.
pub(crate) fn asked((kind, locator): &Origin) -> Value {
    json!({ "sourceType": normalize_source_type(Some(kind)), "sourceLocator": locator })
}

fn metadata_of(one: &Value, kind: &str) -> Map<String, Value> {
    let keys: &[&str] = match kind {
        "github" | "skills_sh" => &OF_GITHUB,
        "catalog" => &OF_CATALOG,
        _ => &[],
    };
    let said = keys
        .iter()
        .filter_map(|key| Some(((*key).to_owned(), json!(text(&one["metadata"][key])?))));
    let mut kept: Map<String, Value> = said.collect();
    kept.insert("sourceKind".to_owned(), json!(kind));
    if let Some(reference) = text(&one["sourceRef"]) {
        kept.insert("sourceRef".to_owned(), json!(reference));
    }
    kept
}

fn is_commit(text: &str) -> bool {
    text.len() == 40 && text.bytes().all(|sign| sign.is_ascii_hexdigit())
}

/// The first of these that is free.
fn free(base: &str, taken: &HashSet<String>) -> String {
    let more = (2..).map(|number| format!("{base}-{number}"));
    let mut all = std::iter::once(base.to_owned()).chain(more);
    all.find(|name| !taken.contains(name))
        .expect("there is always one more")
}

/// The files of a skill, or why it cannot be brought in, and how large it is.
fn files_of(
    one: &Value,
    files: &Map<String, Value>,
) -> Result<(Vec<(String, String)>, u64), String> {
    let path = one["path"].as_str().unwrap_or_default();
    let folder = path.rsplit_once('/').map(|(folder, _)| folder);
    let (mut all, mut seen, mut size) = (Vec::new(), HashSet::new(), 0);
    let named = items(&one["fileInventory"]).filter_map(|file| file["path"].as_str());
    for name in std::iter::once(SKILL).chain(named) {
        if !seen.insert(name) {
            continue;
        }
        if file_path(name).is_err() {
            return Err("the name of one of its files cannot be used here".to_owned());
        }
        let from = match (name, folder) {
            (SKILL, _) => path.to_owned(),
            (_, Some(folder)) => format!("{folder}/{name}"),
            (_, None) => name.to_owned(),
        };
        let entry = files
            .get(&from)
            .filter(|entry| name != SKILL || entry.is_string());
        let Some(entry) = entry else {
            return Err(format!("its file {name} is missing from the package"));
        };
        size += size_of(entry);
        all.push((from, name.to_owned()));
    }
    if all.len() > MAX_SCAN_FILES || size > MAX_SCAN_BYTES {
        return Err("it is too large".to_owned());
    }
    Ok((all, size))
}

/// Why nothing of a package may come in that has a skill like this.
fn refusal(slug: &str, kind: &str, one: &Value, files: &[(String, String)]) -> Option<String> {
    if !matches!(kind, "github" | "skills_sh" | "url") {
        return None;
    }
    if files
        .iter()
        .any(|(_, name)| classify_inventory_kind(name) == "script")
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
        for has in library.has {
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

        for one in items(&manifest["skills"]) {
            let slug = slug_of(one);
            let said = text(&one["key"]).unwrap_or_else(|| slug.clone());
            let mut left_out = |why: &str| {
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
            let conflict = of_key
                .get(key.as_str())
                .or_else(|| of_slug.get(slug.as_str()));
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
                        (&has.key, &has.slug),
                        json!("It comes with Paperclip."),
                    ),
                    None => left_out("only Paperclip itself brings skills with such a key"),
                }
                continue;
            }
            let origin = origin_of(one);
            if library.denied.contains(&origin) {
                left_out("the company does not let you bring in skills from there");
                continue;
            }
            let (own, size) = match files_of(one, files) {
                Ok(own) => own,
                Err(why) => {
                    left_out(&why);
                    continue;
                }
            };
            if let Some(why) = refusal(&slug, origin.0, one, &own) {
                plan.errors.push(why);
                continue;
            }
            if let Some(has) = conflict.filter(|has| library.skips && has.is_seen) {
                let why = json!("Existing skill matched; skip strategy.");
                told("skipped", json!(has.id), (&has.key, &has.slug), why);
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
            let mut metadata = metadata_of(one, origin.0);
            let (mut new_key, mut new_slug) = (key, slug.clone());
            let (id, mut action, mut reason) = (paperclip_domain::new_id(), "created", Value::Null);
            if conflict.is_some() {
                new_slug = free(&slug, &slugs);
                new_key = free(&format!("company/{}/{new_slug}", library.company), &keys);
                metadata.insert("importedFromSkillKey".to_owned(), json!(said));
                metadata.insert("importedFromSkillSlug".to_owned(), json!(slug));
                action = "renamed";
                reason = json!(format!("Existing skill matched; renamed to {new_slug}."));
            }
            told(action, json!(id), (&new_key, &new_slug), reason);
            if conflict.is_some() {
                plan.warnings.push(format!(
                    "Skill {slug} comes in as {new_slug}, as there is another one of its name."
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
                origin,
                metadata,
                files: own,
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
                if self.here(&said).is_none() && !there.contains(said.as_str()) {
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
        let all = all.iter().take(MOST);
        let keys: Vec<&str> = all.map(|said| self.here(said).unwrap_or(said)).collect();
        with_more(config, &keys)
    }

    /// All that is new with its files, to be written.
    pub(crate) fn written(&self, files: &Map<String, Value>) -> Vec<Value> {
        let write = |new: &New| {
            let own = new.files.iter().filter_map(|(from, name)| {
                let bytes = bytes_of(files.get(from)?)?;
                let file = snapshot_file(name, &classify_inventory_kind(name), &bytes, false);
                let mut written = json!({ "path": file.path, "kind": file.kind });
                if let Some(encoding) = file.encoding {
                    written["encoding"] = json!(encoding);
                }
                written["content"] = Value::String(file.content);
                Some(written)
            });
            let own: Vec<Value> = own.collect();
            let markdown = new.files.first().and_then(|(from, _)| files.get(from));
            let markdown = markdown.and_then(Value::as_str).unwrap_or_default();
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
            json!({
                "id": new.id, "key": new.key, "slug": new.slug, "name": new.name,
                "description": new.description, "markdown": markdown, "categories": categories,
                "source_type": new.origin.0, "source_locator": new.origin.1,
                "metadata": new.metadata, "files": own,
            })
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

    fn plan(
        skills: &[Value],
        files: &Map<String, Value>,
        has: &[Has],
        skips: bool,
    ) -> ImportedSkills {
        let library = Library {
            company: Uuid::nil(),
            has,
            skips,
            denied: &HashSet::from([("url", Some("https://bad.example".to_owned()))]),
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
            json!({ "slug": "ada", "skills": ["fly", "acme/dive", "swim", "gone", "deep"] });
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
            plan.warnings.clear();
            plan.miss(std::iter::once(&agent), &there);
            assert_eq!(plan.warnings.len(), 1, "{:?}", plan.warnings);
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
            "auditVerdict": "pass", "skillSourceId": "s",
        });
        let all = [
            skill(&known.key, "other", "catalog"),
            skill("paperclipai/paperclip/new", "new", "github"),
            told,
        ];
        let files = files(&["other", "new", "told"]);
        let plan = plan(&all, &files, &there, false);
        assert_eq!(
            done(&plan),
            [("skipped", &*known.key), ("created", "acme/told")]
        );
        let written = plan.written(&files);
        assert_eq!(
            written[0]["metadata"],
            json!({
                "catalogId": "c", "sourceKind": "catalog", "skillKey": "acme/told",
                "sourceRef": COMMIT,
            })
        );
    }

    #[test]
    fn skills_from_outside_have_no_scripts_and_do_not_change() {
        let mut files = files(&["a", "b", "c", "d"]);
        files.insert("skills/a/run.sh".to_owned(), json!("x"));
        let mut with_script = skill("o/r/a", "a", "github");
        with_script["fileInventory"] = json!([{ "path": "run.sh", "kind": "other" }]);
        let mut moves = skill("o/r/b", "b", "github");
        moves["sourceRef"] = json!("main");
        let mut denied = skill("url/x/c", "c", "url");
        denied["sourceLocator"] = json!("https://bad.example");
        let good = skill("o/r/d", "d", "github");
        let plan_of = plan(
            &[with_script.clone(), moves, denied, good],
            &files,
            &[],
            false,
        );
        assert_eq!(plan_of.errors.len(), 2, "{:?}", plan_of.errors);
        assert_eq!(done(&plan_of), [("created", "o/r/d")]);
        assert_eq!(plan_of.warnings.len(), 1);

        // One that was made in a company may have them.
        with_script["sourceType"] = json!("catalog");
        let plan = plan(&[with_script], &files, &[], false);
        assert_eq!(plan.written(&files)[0]["files"][1]["kind"], "script");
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
        for wrong in [
            below("../a/SKILL.md"),
            below("gone"),
            skill("x/gone", "gone", "catalog"),
            skill("x/long", &"x".repeat(LONGEST_SLUG + 1), "catalog"),
        ] {
            let plan = plan(&[wrong], &files, &[], false);
            assert_eq!((plan.new.len(), plan.warnings.len()), (0, 1));
        }
        let twice = [skill("x/a", "a", "catalog"), skill("x/a", "b", "catalog")];
        assert_eq!(plan(&twice, &files, &[], false).new.len(), 1);
        let plan = plan(&[below("x")], &files, &[], false);
        assert_eq!(
            plan.written(&files)[0]["files"][1],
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
        assert_eq!((plan.new.len(), plan.warnings.len()), (3, 6));
    }
}
