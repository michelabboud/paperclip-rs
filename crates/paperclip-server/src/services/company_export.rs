//! Writes a company as a package that this server and the original can bring in
//! (P85; TS `exportBundle` in `services/company-portability.ts`): the company,
//! its agents with their instructions, and its skills. Secrets stay here. What
//! it works on is in `exported_tasks`.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use paperclip_db::StoreError;
use paperclip_domain::{Agent, AgentStatus, Company};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use tokio::io::AsyncReadExt;
use uuid::Uuid;

use crate::AppState;
use crate::auth::Actor;
use crate::error::ApiError;
use crate::routes_access::PERMISSION_KEYS;
use crate::routes_agent_instructions::{owner_of, require_host_right};
use crate::routes_assets::readable_asset;
use crate::routes_company_import::hex;
use crate::routes_org_chart::drawn;
use crate::routes_portability::{
    drop_top_level_adapter_keys, extract_env_inputs, scrub_value, slugify,
};
use crate::services::agent_files::{FileError, Leaving, MAX_FILE_BYTES, blocking, file_path};
use crate::services::agent_instructions::{Owner, Place, text as setting};
use crate::services::agent_skills;
use crate::services::built_in_skills;
use crate::services::company_package::{
    self, LARGEST_HEAD, LONGEST_PATH, MOST_SKILL_FILES, settings_of, text, text_below,
};
use crate::services::exported_tasks;
use crate::services::imported_files::asset_ids;
use crate::services::imported_skills::is_commit;
use crate::services::package_yaml::{file, markdown, without_empty};
use crate::services::skill_access::{skill_visibility, skill_visible};
use crate::services::skill_publish::normalize_agent_url_key as url_key;
use crate::services::storage::Storage;

pub(crate) const SETTINGS: &str = ".paperclip.yaml";
const COMPANY: &str = "COMPANY.md";
const README: &str = "README.md";
const CHART: &str = "images/org-chart.png";
const AGENT: &str = "AGENTS.md";
const SKILL: &str = "SKILL.md";
const VERSION: i64 = 7;
/// Of all files together. They are one answer, and in memory until it is sent.
const LARGEST: usize = 256 * 1024 * 1024;
/// Of the answer that has them.
pub(crate) const LARGEST_ANSWER: usize = 384 * 1024 * 1024;
/// Each one is asked for by itself.
const MOST_PICTURES: usize = 5000;
/// Of a name that becomes a folder.
pub(super) const LONGEST_NAME: usize = 100;
const LONGEST_FOLDER: usize = 500;
/// Of what stands at the head of a file.
pub(super) const LONGEST_TITLE: usize = 1000;
pub(super) const LONGEST_DESCRIPTION: usize = 100_000;
/// Files that begin something else when they are in a package.
const BEGINNINGS: [&str; 7] = [
    COMPANY,
    AGENT,
    SKILL,
    "PROJECT.md",
    "TASK.md",
    SETTINGS,
    ".paperclip.yml",
];
/// What is told of a skill of the catalog.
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
const ANY_BYTES: &str = "application/octet-stream";
const NO_INSTRUCTIONS: &str = "_No AGENTS instructions were resolved from current agent config._";
/// Where the skills that come with this server are from.
const OUR_REPOSITORY: &str = "paperclipai/paperclip";
const OUR_COMMIT: &str = "d3d362864e979eafc6921b4a6a177e4e8ecd3f16";

/// What somebody wants to have of a company.
#[derive(Debug, Default)]
pub(crate) struct Asked {
    pub company: bool,
    pub agents: bool,
    pub skills: bool,
    pub projects: bool,
    pub issues: bool,
    /// Only these agents, by name or id.
    pub those_agents: Option<Vec<String>>,
    /// Only these skills, by key, name or id.
    pub those_skills: Vec<String>,
    pub those_projects: Vec<String>,
    /// Only these tasks and routines.
    pub those_issues: Vec<String>,
    /// Only the tasks and routines of these projects.
    pub tasks_of: Vec<String>,
    /// Have the files of skills from elsewhere, not only where they are from.
    pub expands: bool,
    pub files: Option<BTreeSet<String>>,
    pub sidebar: Value,
}

#[derive(Default)]
pub(super) struct Export {
    pub files: Map<String, Value>,
    /// Only these are wanted, besides what goes with them.
    chosen: Option<BTreeSet<String>>,
    size: usize,
    pub warnings: Vec<String>,
    /// How large each file is that is named after what is in it.
    blobs: BTreeMap<String, usize>,
}

fn binary(bytes: &[u8], kind: &str) -> Value {
    json!({ "encoding": "base64", "data": STANDARD.encode(bytes), "contentType": kind })
}

/// Text as it is, and everything else as bytes.
fn entry_of(bytes: Vec<u8>) -> Value {
    match String::from_utf8(bytes) {
        Ok(text) => Value::String(text),
        Err(err) => binary(err.as_bytes(), ANY_BYTES),
    }
}

impl Export {
    /// Add a file, if somebody wants it. The company is always there, as nobody
    /// could read the package without it.
    pub fn put(&mut self, path: String, entry: Value) -> Result<(), ApiError> {
        match path == COMPANY || self.wants(&path) {
            true => self.add(path, entry),
            false => Ok(()),
        }
    }

    pub fn wants(&self, path: &str) -> bool {
        self.chosen.as_ref().is_none_or(|all| all.contains(path))
    }

    /// Add a file under the hash of what is in it, which it gives.
    pub fn add_blob(&mut self, bytes: &[u8]) -> Result<String, ApiError> {
        let sha256 = hex(&Sha256::digest(bytes));
        if self.blobs.insert(sha256.clone(), bytes.len()).is_none() {
            self.add(format!("blobs/{sha256}"), binary(bytes, ANY_BYTES))?;
        }
        Ok(sha256)
    }

    fn add(&mut self, path: String, entry: Value) -> Result<(), ApiError> {
        let size = entry.as_str().or_else(|| entry["data"].as_str());
        self.size += size.map_or(0, str::len);
        if self.size > LARGEST {
            return Err(ApiError::payload_too_large(format!(
                "The export is larger than {} MB. Choose fewer agents, skills or tasks.",
                LARGEST / 1024 / 1024
            )));
        }
        self.files.insert(path, entry);
        Ok(())
    }

    pub fn warn(&mut self, warning: String) {
        self.warnings.push(warning);
    }

    /// One of the other files of an agent or a skill.
    pub fn put_below(&mut self, folder: &str, name: &str, entry: Value) -> Result<(), ApiError> {
        let path = format!("{folder}/{name}");
        if file_path(name).is_err() {
            self.warn(format!("Skipped a file of {folder} with an odd name."));
            return Ok(());
        }
        let last = name.rsplit('/').next().unwrap_or(name);
        if BEGINNINGS.contains(&last) {
            self.warn(format!(
                "Skipped {path}, as it would be read as something of its own."
            ));
            return Ok(());
        }
        if path.len() > LONGEST_PATH {
            self.warn(format!(
                "Skipped a file of {folder}, as its path is too long."
            ));
            return Ok(());
        }
        self.put(path, entry)
    }
}

/// A text that is not longer than it may, as the whole package could not be read
/// otherwise.
pub(super) fn cut(text: &str, most: usize) -> &str {
    &text[..text.floor_char_boundary(most)]
}

pub(super) fn plural(count: usize) -> &'static str {
    if count == 1 { "" } else { "s" }
}

/// The first of these that no other has.
pub(super) fn unique(base: &str, taken: &mut HashSet<String>) -> String {
    let more = (2..).map(|number| format!("{base}-{number}"));
    let mut all = std::iter::once(base.to_owned()).chain(more);
    all.find(|name| taken.insert(name.clone()))
        .unwrap_or_default()
}

/// The agents that are wanted, by name, each with a name of its own in the
/// package.
async fn agents_of(
    state: &AppState,
    company: Uuid,
    asked: &Asked,
    warnings: &mut Vec<String>,
) -> Result<Vec<(Agent, String)>, ApiError> {
    if !asked.agents {
        return Ok(Vec::new());
    }
    let mut all = state.store.list_agents(company).await?;
    let ended = all.extract_if(.., |agent| agent.status == AgentStatus::Terminated);
    let ended = ended.count();
    if ended > 0 {
        warnings.push(format!(
            "Skipped {ended} terminated agent{} from export.",
            plural(ended)
        ));
    }
    // Every installation brings its own.
    let built_in = state.store.built_in_agent_ids(company).await?;
    let own = all.extract_if(.., |agent| built_in.contains(&agent.id));
    let own = own.count();
    if own > 0 {
        warnings.push(format!(
            "Skipped {own} built-in managed agent{} from export.",
            plural(own)
        ));
    }
    all.sort_by_key(|agent| (agent.name.to_lowercase(), agent.created_at, agent.id));
    let mut taken = HashSet::new();
    let named = all.into_iter().map(|agent| {
        let slug = slugify(&agent.name);
        let slug = slug[..slug.len().min(LONGEST_NAME)].trim_end_matches('-');
        let slug = if slug.is_empty() { "agent" } else { slug };
        let slug = unique(slug, &mut taken);
        (agent, slug)
    });
    let mut named: Vec<_> = named.collect();
    if let Some(wanted) = &asked.those_agents {
        let is_it = |(agent, slug): &(Agent, String), want: &str| {
            want == slug || want == agent.id.to_string() || want == agent.name
        };
        for want in wanted {
            if !named.iter().any(|one| is_it(one, want)) {
                warnings.push(format!(
                    "Agent selector \"{want}\" was not found and was skipped."
                ));
            }
        }
        named.retain(|one| wanted.iter().any(|want| is_it(one, want)));
    }
    Ok(named)
}

struct Instructions {
    /// What the agent reads first.
    entry: String,
    more: Vec<(String, Value)>,
    warnings: Vec<String>,
}

/// What is in the folder of an agent: its entry file by its name, and the others.
#[derive(Default)]
struct Read {
    entry: Option<String>,
    more: Vec<(String, Value)>,
    warnings: Vec<String>,
    is_too_large: bool,
}

fn read_folder(owner: &Owner, config: &Value, slug: &str) -> Result<Read, FileError> {
    let place = Place::of(owner, config).found(owner, config)?;
    let leaving = match place.is_external(owner) {
        true => Leaving::Clutter,
        false => Leaving::Nothing,
    };
    let mut all = Read {
        warnings: place.warnings,
        ..Read::default()
    };
    let folder = match &place.root {
        Some(root) => owner.open(root)?,
        None => None,
    };
    let Some(folder) = folder else {
        return Ok(all);
    };
    let mut size = 0_usize;
    for listed in folder.list(leaving)? {
        size = size.saturating_add(usize::try_from(listed.size).unwrap_or(usize::MAX));
        if size > LARGEST {
            all.is_too_large = true;
            break;
        }
        let read = folder.inspect(&listed.path, MAX_FILE_BYTES);
        let Some(bytes) = read.ok().flatten().and_then(|read| read.bytes) else {
            all.warnings.push(format!(
                "Agent {slug} file {} could not be read and was skipped.",
                listed.path
            ));
            continue;
        };
        match entry_of(bytes) {
            Value::String(text) if listed.path == place.entry => all.entry = Some(text),
            content => all.more.push((listed.path, content)),
        }
    }
    // Whoever reads the package looks for the agent in a file of this name.
    let count = all.more.len();
    all.more.retain(|(path, _)| path != AGENT);
    if all.more.len() < count {
        all.warnings.push(format!(
            "Agent {slug} begins with {}, which takes the place of its other {AGENT}.",
            place.entry
        ));
    }
    Ok(all)
}

/// It blocks. Of an agent whose folder cannot be read the rest still comes along.
fn instructions_of(owner: &Owner, config: &Value, slug: &str) -> Result<Instructions, ApiError> {
    let read = read_folder(owner, config, slug).unwrap_or_else(|err| Read {
        warnings: vec![format!("The files of agent {slug} were skipped: {err}")],
        ..Read::default()
    });
    if read.is_too_large {
        return Err(ApiError::payload_too_large(format!(
            "The files of agent {slug} are too large to be exported"
        )));
    }
    let prompt = || setting(config, "promptTemplate").map(str::to_owned);
    let entry = read.entry.or_else(prompt);
    Ok(Instructions {
        entry: entry.unwrap_or_else(|| NO_INSTRUCTIONS.to_owned()),
        more: read.more,
        warnings: read.warnings,
    })
}

fn word<T: serde::Serialize>(value: &T) -> Value {
    serde_json::to_value(value).unwrap_or_default()
}

pub(super) fn inputs_of(inputs: &[Value]) -> Value {
    let all = inputs.iter().filter_map(|input| {
        let mut said = json!({
            "kind": input["kind"], "requirement": input["requirement"],
            "default": input["defaultValue"], "description": input["description"],
        });
        if input["portability"] == "system_dependent" {
            said["portability"] = json!("system_dependent");
        }
        Some((input["key"].as_str()?.to_owned(), said))
    });
    Value::Object(all.collect())
}

impl Export {
    /// Write an agent. Gives what the settings of the package say of it.
    fn put_agent(
        &mut self,
        (agent, slug): &(Agent, String),
        manager: Option<&String>,
        read: Instructions,
        inputs: &mut Vec<Value>,
        permissions: &Value,
    ) -> Result<Value, ApiError> {
        let of = |what: &str| format!("Agent {slug} {what}");
        let warnings = &mut self.warnings;
        warnings.extend(read.warnings);
        let own = extract_env_inputs(agent.adapter_config.get("env"), ("Agent", slug), warnings);
        let config = drop_top_level_adapter_keys(&agent.adapter_config, slug, warnings);
        let config = scrub_value(&config, &of("adapterConfig"), warnings);
        let runtime = scrub_value(&agent.runtime_config, &of("runtimeConfig"), warnings);
        let permissions = scrub_value(permissions, &of("permissions"), warnings);
        if agent.appearance.custom_avatar_asset_id.is_some() {
            warnings.push(format!(
                "Agent {slug} has an uploaded avatar, which is not exported; its character is."
            ));
        }
        let title = agent.title.as_deref().unwrap_or_default();
        if agent.name.len().max(title.len()) > LONGEST_TITLE {
            warnings.push(format!(
                "The name or title of agent {slug} is too long and was cut."
            ));
        }
        let skills = agent_skills::choices(&agent.adapter_config);
        let skills: Vec<_> = skills.into_iter().map(|one| one.key).collect();
        let head = json!({
            "name": cut(&agent.name, LONGEST_TITLE),
            "title": agent.title.as_deref().map(|title| cut(title, LONGEST_TITLE)),
            "reportsTo": manager,
            "skills": if skills.is_empty() { Value::Null } else { json!(skills) },
        });
        self.put(
            format!("agents/{slug}/{AGENT}"),
            Value::String(markdown(&head, &read.entry)),
        )?;
        for (path, content) in read.more {
            self.put_below(&format!("agents/{slug}"), &path, content)?;
        }
        let budget = agent.budget_monthly_cents;
        let mut more = json!({
            "role": word(&agent.role),
            "appearance": agent.appearance.character(),
            "capabilities": agent.capabilities,
            "adapter": { "type": word(&agent.adapter_type), "config": config },
            "runtime": runtime,
            "permissions": permissions,
            "budgetMonthlyCents": (budget > 0).then_some(budget),
        });
        if !own.is_empty() {
            more["inputs"] = json!({ "env": inputs_of(&own) });
        }
        inputs.extend(own);
        Ok(without_empty(more).unwrap_or_default())
    }

    /// Write a skill with its files, or only where to get it.
    fn put_skill(
        &mut self,
        skill: &Value,
        folder: &str,
        files: &[Value],
        expands: bool,
    ) -> Result<(), ApiError> {
        let said = |key: &str| text(&skill["metadata"][key]);
        let kind = skill["sourceType"].as_str().unwrap_or_default();
        let slug = skill["slug"].as_str().unwrap_or_default();
        let is_ours = built_in_skills::is_built_in(skill);
        let commit = said("sourceRef").or_else(|| said("ref"));
        let commit = commit.filter(|commit| is_commit(commit));
        let source = match kind {
            _ if is_ours => json!({
                "kind": "github-dir", "repo": OUR_REPOSITORY, "path": format!("skills/{slug}"),
                "commit": OUR_COMMIT, "trackingRef": "master",
                "url": format!("https://github.com/{OUR_REPOSITORY}/tree/master/skills/{slug}"),
            }),
            // Without a commit nobody could say what it was, and nobody takes it.
            "github" | "skills_sh" => match (said("owner"), said("repo"), said("repoSkillDir")) {
                (Some(owner), Some(repo), Some(path)) if commit.is_some() => json!({
                    "kind": "github-dir", "repo": format!("{owner}/{repo}"), "path": path,
                    "commit": commit, "trackingRef": said("trackingRef"),
                    "hostname": said("hostname"), "url": skill["sourceLocator"],
                }),
                _ => Value::Null,
            },
            "url" if skill["sourceLocator"].is_string() => {
                json!({ "kind": "url", "url": skill["sourceLocator"] })
            }
            _ => Value::Null,
        };
        let name = skill["name"].as_str().unwrap_or_default();
        let description = skill["description"].as_str();
        if name.len() > LONGEST_TITLE || description.unwrap_or_default().len() > LONGEST_DESCRIPTION
        {
            self.warn(format!(
                "The name or description of skill {slug} is too long and was cut."
            ));
        }
        let mut head = json!({
            "key": skill["key"], "slug": slug, "name": cut(name, LONGEST_TITLE),
            "description": description.map(|text| cut(text, LONGEST_DESCRIPTION)),
        });
        if kind == "local_path" && files.is_empty() {
            self.warn(format!(
                "Skill {slug} is from a folder of the host, so only its {SKILL} comes along."
            ));
        }
        if !source.is_null() && (is_ours || !expands) {
            head["metadata"] = json!({ "sources": [without_empty(source)] });
            let content = Value::String(markdown(&head, ""));
            return self.put(format!("{folder}/{SKILL}"), content);
        }
        let of_path = |path: &str| files.iter().find(|file| file["path"] == path);
        let main = of_path(SKILL).and_then(|file| file["content"].as_str());
        let main = main.or_else(|| skill["markdown"].as_str());
        let main = main.unwrap_or_default();
        // Whoever brings them in refuses scripts that say to be from elsewhere.
        let has_scripts = files.iter().any(|file| file["kind"] == "script");
        let mut whole = settings_of(main);
        if !whole.is_object() {
            whole = json!({});
        }
        let mut metadata = whole["metadata"].take();
        if !metadata.is_object() {
            metadata = json!({});
        }
        metadata["sources"] = Value::Null;
        if !source.is_null() && !has_scripts {
            metadata["sources"] = json!([without_empty(source)]);
        }
        metadata["skillKey"] = skill["key"].clone();
        metadata["paperclip"] = json!({ "skillKey": skill["key"], "slug": slug });
        if kind == "catalog" {
            let kept = OF_CATALOG.iter().filter_map(|key| Some((*key, said(key)?)));
            let mut catalog: BTreeMap<_, _> = kept.collect();
            if let Some(reference) = said("sourceRef") {
                catalog.insert("sourceRef", reference);
            }
            metadata["paperclip"]["catalog"] = json!(catalog);
        }
        head["metadata"] = without_empty(metadata).unwrap_or_default();
        if let (Some(whole), Some(head)) = (whole.as_object_mut(), head.as_object()) {
            whole.extend(head.clone());
        }
        // It may be longer than what somebody wrote, and then nobody reads it.
        if file(&whole).len() > LARGEST_HEAD {
            self.warn(format!(
                "Skill {slug} has too many settings, so only its name and origin come along."
            ));
            head["metadata"] = json!({ "skillKey": skill["key"] });
            // Signs that cannot be seen take more room when they are written.
            if file(&head).len() > LARGEST_HEAD {
                head["description"] = Value::Null;
            }
            whole = head;
        }
        let content = Value::String(markdown(&whole, &text_below(main)));
        self.put(format!("{folder}/{SKILL}"), content)?;
        for file in files.iter().filter(|file| file["path"] != SKILL) {
            let (Some(path), Some(content)) = (file["path"].as_str(), file["content"].as_str())
            else {
                continue;
            };
            let content = match file["encoding"].as_str() {
                Some("base64") => {
                    json!({ "encoding": "base64", "data": content, "contentType": ANY_BYTES })
                }
                _ => json!(content),
            };
            self.put_below(folder, path, content)?;
        }
        Ok(())
    }
}

/// Where each skill is in the package. None is below another one, as all below
/// a skill belongs to it.
fn folders_of(skills: &[Value], company: Uuid, prefix: &str) -> Vec<String> {
    let own = format!("company/{company}/");
    let mut taken: BTreeSet<String> = BTreeSet::new();
    let folders = skills.iter().map(|skill| {
        let key = skill["key"].as_str().unwrap_or_default();
        let slug = skill["slug"].as_str().and_then(url_key);
        let mut slug = slug.unwrap_or_else(|| "skill".to_owned());
        slug.truncate(slug.floor_char_boundary(LONGEST_NAME));
        let parts: Vec<_> = match key.strip_prefix(&own) {
            Some(_) => vec!["company".to_owned(), prefix.to_lowercase(), slug.clone()],
            None => key.split('/').filter_map(url_key).collect(),
        };
        let folder = format!("skills/{}", parts.join("/"));
        let below = format!("{folder}/");
        let mut above = folder.match_indices('/').map(|(at, _)| &folder[..at]);
        let is_free = !parts.is_empty()
            && folder.len() <= LONGEST_FOLDER
            && !taken.contains(&folder)
            && !above.any(|above| taken.contains(above))
            && taken
                .range(below.clone()..)
                .next()
                .is_none_or(|next| !next.starts_with(&below));
        let folder = match is_free {
            true => folder,
            false => format!("skills/{slug}--{}", &hex(&Sha256::digest(key))[..10]),
        };
        taken.insert(folder.clone());
        folder
    });
    folders.collect()
}

async fn put_skills(
    state: &AppState,
    actor: &Actor,
    company: &Company,
    asked: &Asked,
    export: &mut Export,
) -> Result<(), ApiError> {
    if !asked.skills {
        return Ok(());
    }
    let visible = skill_visibility(&state.store, Some(actor), company.id).await?;
    let mut all = state.store.list_company_skills(company.id, None).await?;
    all.retain(|skill| skill_visible(&visible, skill));
    // The package could not say who may see them.
    let before = all.len();
    all.retain(|skill| skill["accessSourceId"].is_null());
    let hidden = before - all.len();
    if hidden > 0 {
        export.warn(format!(
            "Skipped {hidden} skill{} that not everybody may see, as a package cannot say so.",
            plural(hidden)
        ));
    }
    if !asked.those_skills.is_empty() {
        let is_it = |skill: &Value, want: &str| {
            let key = url_key(want);
            ["id", "key", "slug", "name"].iter().any(|of| {
                skill[*of] == want || (key.is_some() && skill[*of].as_str() == key.as_deref())
            })
        };
        for want in &asked.those_skills {
            if !all.iter().any(|skill| is_it(skill, want.trim())) {
                export.warn(format!(
                    "Skill selector \"{want}\" was not found and was skipped."
                ));
            }
        }
        all.retain(|skill| {
            asked
                .those_skills
                .iter()
                .any(|want| is_it(skill, want.trim()))
        });
    }
    all.sort_by_key(|skill| skill["key"].as_str().unwrap_or_default().to_owned());
    for (skill, folder) in all
        .iter()
        .zip(folders_of(&all, company.id, &company.issue_prefix))
    {
        let id = |key: &str| skill[key].as_str().and_then(|id| Uuid::parse_str(id).ok());
        let version = match (id("id"), id("currentVersionId")) {
            (Some(own), Some(version)) => {
                let version = state.store.get_skill_version(company.id, own, version);
                match version.await {
                    Ok(version) => version,
                    Err(StoreError::NotFound(_)) => Value::Null,
                    Err(err) => return Err(err.into()),
                }
            }
            _ => Value::Null,
        };
        let files = version["fileInventory"].as_array();
        let files = files.map_or(&[][..], Vec::as_slice);
        export.put_skill(skill, &folder, files, asked.expands)?;
    }
    Ok(())
}

/// Managers before those who report to them, each group by name.
fn in_order(agents: &[(Agent, String)]) -> Vec<&str> {
    let there: HashSet<Uuid> = agents.iter().map(|(agent, _)| agent.id).collect();
    let mut below: HashMap<Option<Uuid>, Vec<&(Agent, String)>> = HashMap::new();
    for one in agents {
        let above = one.0.reports_to.filter(|above| there.contains(above));
        below.entry(above).or_default().push(one);
    }
    let mut open: VecDeque<_> = below.remove(&None).unwrap_or_default().into();
    let mut all = Vec::with_capacity(agents.len());
    while let Some((agent, slug)) = open.pop_front() {
        all.push(slug.as_str());
        open.extend(below.remove(&Some(agent.id)).unwrap_or_default());
    }
    all
}

/// A file of the company, when it can be read and there is room for it.
pub(super) async fn bytes_of(
    state: &AppState,
    asset: &paperclip_db::assets::Asset,
    export: &Export,
) -> Option<Vec<u8>> {
    let size = u64::try_from(asset.byte_size).ok()?;
    // As text it is a third longer.
    if size / 3 * 4 > LARGEST.saturating_sub(export.size) as u64 {
        return None;
    }
    let storage = Storage::of(&state.config).ok()?;
    let file = storage.read(asset.company_id, &asset.object_key, 0, size);
    let mut bytes = Vec::new();
    file.await.ok()?.read_to_end(&mut bytes).await.ok()?;
    Some(bytes)
}

fn ending_of(kind: &str) -> &'static str {
    match kind {
        "image/jpeg" | "image/jpg" => ".jpg",
        "image/webp" => ".webp",
        "image/gif" => ".gif",
        "image/svg+xml" => ".svg",
        _ => ".png",
    }
}

async fn put_logo(
    state: &AppState,
    company: Uuid,
    export: &mut Export,
) -> Result<Option<String>, ApiError> {
    let Some(logo) = state.store.company_logo(company).await? else {
        return Ok(None);
    };
    let Some(bytes) = bytes_of(state, &logo, export).await else {
        export.warn(
            "Skipped company logo from export because it is too large or could not be read."
                .to_owned(),
        );
        return Ok(None);
    };
    let path = format!("images/company-logo{}", ending_of(&logo.content_type));
    export.put(path.clone(), binary(&bytes, &logo.content_type))?;
    Ok(Some(path))
}

/// Add the pictures that the texts show. Gives the list of them.
async fn put_pictures(
    state: &AppState,
    actor: &Actor,
    company: Uuid,
    said: &exported_tasks::Said,
    export: &mut Export,
) -> Result<Vec<Value>, ApiError> {
    let mut owners: BTreeMap<Uuid, BTreeSet<&str>> = BTreeMap::new();
    let mut missing = 0;
    for (path, content) in &export.files {
        let mut parts = path.split('/');
        let owner = match (parts.next(), parts.next()) {
            (Some("agents"), _) => "agents",
            (Some("skills"), _) => "skills",
            (Some("projects"), _) => "projects",
            (Some("tasks"), Some(slug)) if said.routines.contains_key(slug) => "routines",
            (Some("tasks"), _) => "tasks",
            _ => "always",
        };
        for id in asset_ids(content.as_str().unwrap_or_default()) {
            if owners.len() < MOST_PICTURES || owners.contains_key(&id) {
                owners.entry(id).or_default().insert(owner);
            } else {
                missing += 1;
            }
        }
    }
    for id in &said.shown {
        if owners.len() < MOST_PICTURES || owners.contains_key(id) {
            owners.entry(*id).or_default().insert("tasks");
        } else {
            missing += 1;
        }
    }
    let owners: Vec<(Uuid, Value)> = owners
        .into_iter()
        .map(|(id, owners)| (id, json!(owners)))
        .collect();
    let mut all = Vec::new();
    for (id, owners) in owners {
        // Whoever writes the address of a file does not get to see it by that.
        let asset = match readable_asset(state, actor, id).await {
            Ok(asset) if asset.company_id == company => Some(asset),
            Ok(_) | Err(ApiError::NotFound(_)) => None,
            Err(err) => return Err(err),
        };
        let bytes = match &asset {
            Some(asset) => bytes_of(state, asset, export).await,
            None => None,
        };
        let (Some(asset), Some(bytes)) = (asset, bytes) else {
            missing += 1;
            continue;
        };
        let sha256 = export.add_blob(&bytes)?;
        all.push(json!({
            "assetId": id, "sha256": sha256, "contentType": asset.content_type,
            "originalFilename": asset.original_filename, "ownedBy": owners,
        }));
    }
    if missing > 0 {
        export.warn(format!(
            "{missing} embedded image reference{} not exported, as the file is missing, too large or not yours to see.",
            if missing == 1 { " was" } else { "s were" }
        ));
    }
    Ok(all)
}

/// A cell of a table, or what stands on one line.
fn cell(text: &str) -> String {
    let words: Vec<_> = text.split_whitespace().collect();
    words.join(" ").replace('|', "\\|")
}

fn role_name(role: &str) -> String {
    match role {
        "ceo" | "cto" | "cmo" | "cfo" | "coo" | "vp" => role.to_uppercase(),
        _ => {
            let mut name = role.to_owned();
            if let Some(first) = name.get_mut(..1) {
                first.make_ascii_uppercase();
            }
            name
        }
    }
}

fn readme(manifest: &Value, company: &Company, has_chart: bool, day: &str) -> String {
    let list = |kind: &str| manifest[kind].as_array().map_or(&[][..], Vec::as_slice);
    let said = |one: &Value, key: &str| match text(&one[key]) {
        Some(text) => cell(&text),
        None => "—".to_owned(),
    };
    let mut lines = vec![format!("# {}", cell(&company.name)), String::new()];
    let mut add = |all: &[String]| {
        lines.extend_from_slice(all);
        lines.push(String::new());
    };
    if let Some(description) = &company.description {
        add(&[format!("> {}", cell(description))]);
    }
    if has_chart {
        add(&[format!("![Org Chart]({CHART})")]);
    }
    add(&["## What's Inside".to_owned()]);
    add(&[
        "> This is an [Agent Company](https://agentcompanies.io) package from \
         [Paperclip](https://paperclip.ing)"
            .to_owned(),
    ]);
    let counts = [
        ("Agents", "agents"),
        ("Projects", "projects"),
        ("Skills", "skills"),
        ("Tasks", "issues"),
    ];
    let counts = counts.map(|(name, kind)| (name, list(kind).len()));
    let counts = counts.iter().filter(|(_, count)| *count > 0);
    let mut table = vec![
        "| Content | Count |".to_owned(),
        "|---------|-------|".to_owned(),
    ];
    table.extend(counts.map(|(name, count)| format!("| {name} | {count} |")));
    if table.len() > 2 {
        add(&table);
    }
    if !list("agents").is_empty() {
        add(&["### Agents".to_owned()]);
        let mut table = vec![
            "| Agent | Role | Reports To |".to_owned(),
            "|-------|------|------------|".to_owned(),
        ];
        table.extend(list("agents").iter().map(|one| {
            let role = role_name(one["role"].as_str().unwrap_or_default());
            format!(
                "| {} | {role} | {} |",
                said(one, "name"),
                said(one, "reportsToSlug")
            )
        }));
        add(&table);
    }
    if !list("projects").is_empty() {
        add(&["### Projects".to_owned()]);
        let lines = list("projects").iter().map(|one| {
            let about = text(&one["description"]);
            let about = about.map(|about| format!(" — {}", cell(cut(&about, LONGEST_TITLE))));
            format!("- **{}**{}", said(one, "name"), about.unwrap_or_default())
        });
        add(&lines.collect::<Vec<_>>());
    }
    if !list("skills").is_empty() {
        add(&["### Skills".to_owned()]);
        let mut table = vec![
            "| Skill | Description | Source |".to_owned(),
            "|-------|-------------|--------|".to_owned(),
        ];
        table.extend(list("skills").iter().map(|one| {
            let kind = said(one, "sourceType");
            let source = match text(&one["sourceLocator"]) {
                Some(at) => format!("[{kind}]({})", cell(&at)),
                None => kind,
            };
            let (name, description) = (said(one, "name"), said(one, "description"));
            format!("| {name} | {description} | {source} |")
        }));
        add(&table);
    }
    add(&["## Getting Started".to_owned()]);
    add(&[
        "```bash".to_owned(),
        "npx paperclipai company import this-github-url-or-folder".to_owned(),
        "```".to_owned(),
    ]);
    add(&["See [Paperclip](https://paperclip.ing) for more information.".to_owned()]);
    add(&[
        "---".to_owned(),
        format!("Exported from [Paperclip](https://paperclip.ing) on {day}"),
    ]);
    lines.join("\n")
}

/// Leave out what the settings say of what was not chosen.
fn choose(files: &Map<String, Value>, more: &mut Value) {
    let has = |slug: &str| files.contains_key(&format!("agents/{slug}/{AGENT}"));
    if let Some(agents) = more["agents"].as_object_mut() {
        agents.retain(|slug, _| has(slug));
    }
    if let Some(agents) = more["sidebar"]["agents"].as_array_mut() {
        agents.retain(|slug| slug.as_str().is_some_and(has));
    }
    if let Some(projects) = more["sidebar"]["projects"].as_array_mut() {
        projects.retain(|slug| {
            let slug = slug.as_str().unwrap_or_default();
            files.contains_key(&exported_tasks::project_file(slug))
        });
    }
    let logo = more["company"]["logoPath"].as_str();
    if logo.is_some_and(|logo| !files.contains_key(logo)) {
        more["company"]["logoPath"] = Value::Null;
    }
}

/// The company as a package. A preview does not draw the picture of its agents.
pub(crate) async fn export(
    state: &AppState,
    actor: &Actor,
    company: &Company,
    asked: &Asked,
    is_preview: bool,
) -> Result<Value, ApiError> {
    let mut out = Export {
        chosen: asked.files.clone(),
        ..Export::default()
    };
    let agents = agents_of(state, company.id, asked, &mut out.warnings).await?;
    let slugs: HashMap<Uuid, &String> = agents.iter().map(|(one, slug)| (one.id, slug)).collect();
    let root = url_key(&company.name).unwrap_or_else(|| "company-package".to_owned());
    let words = company.description.as_deref().unwrap_or_default();
    if company.name.len() > LONGEST_TITLE || words.len() > LONGEST_DESCRIPTION {
        out.warn("The name or description of the company is too long and was cut.".to_owned());
    }
    let head = json!({
        "name": cut(&company.name, LONGEST_TITLE),
        "description": company.description.as_deref().map(|text| cut(text, LONGEST_DESCRIPTION)),
        "schema": "agentcompanies/v1", "slug": root,
    });
    out.put(COMPANY.to_owned(), Value::String(markdown(&head, "")))?;
    let logo = match asked.company {
        true => put_logo(state, company.id, &mut out).await?,
        false => None,
    };
    put_skills(state, actor, company, asked, &mut out).await?;

    let (mut inputs, mut said) = (Vec::new(), Map::new());
    for one in &agents {
        let (agent, slug) = one;
        let folder = format!("agents/{slug}/");
        let mut chosen = out.chosen.iter().flatten();
        if out.chosen.is_some() && !chosen.any(|path| path.starts_with(&folder)) {
            continue;
        }
        let owner = owner_of(state, agent);
        require_host_right(actor, &owner, &agent.adapter_config)?;
        let (config, name) = (agent.adapter_config.clone(), slug.clone());
        let read = blocking(move || instructions_of(&owner, &config, &name)).await?;
        let permissions = state.store.get_agent_permissions(agent.id).await?;
        let manager = agent
            .reports_to
            .and_then(|above| slugs.get(&above).copied());
        let mut more = out.put_agent(one, manager, read, &mut inputs, &permissions)?;
        let id = agent.id.to_string();
        let grants = state.store.list_principal_grants(company.id, "agent", &id);
        let grants = grants.await?;
        let grants = grants.iter().filter_map(|one| {
            let key = one["permissionKey"].as_str()?;
            let is_known = PERMISSION_KEYS.contains(&key);
            is_known.then(|| json!({ "permissionKey": key, "scope": one["scope"] }))
        });
        let grants: Vec<_> = grants.collect();
        if !grants.is_empty() {
            more["permissionGrants"] = json!(grants);
        }
        said.insert(slug.clone(), more);
    }
    // As many as come back.
    let files = out.files.keys().filter(|path| path.starts_with("agents/"));
    if files.count() > MOST_SKILL_FILES {
        out.warn(format!(
            "The agents have more than {MOST_SKILL_FILES} files, which is more than one import brings back."
        ));
    }
    let planned = exported_tasks::plan(state, actor, company.id, asked, &mut out).await?;
    let names = agents.iter().filter(|(_, slug)| said.contains_key(slug));
    let names = names
        .map(|(one, slug)| (one.id.to_string(), slug))
        .collect();
    let work =
        exported_tasks::put(state, company.id, &planned, &names, &mut out, &mut inputs).await?;
    let sidebar = match &asked.sidebar {
        Value::Object(_) => asked.sidebar.clone(),
        _ => {
            let projects = planned.projects.iter().map(|(_, slug)| slug);
            json!({ "agents": in_order(&agents), "projects": projects.collect::<Vec<_>>() })
        }
    };
    let mut more = json!({
        "schema": "paperclip/v1",
        "schemaVersion": VERSION,
        "company": {
            "logoPath": logo,
            "requireBoardApprovalForNewAgents":
                company.require_board_approval_for_new_agents.then_some(true),
        },
        "sidebar": sidebar,
        "agents": said,
    });
    if asked.files.is_some() {
        choose(&out.files, &mut more);
        inputs.retain(|input| {
            input["agentSlug"].as_str().is_none_or(|slug| {
                let path = format!("agents/{slug}/{AGENT}");
                out.files.contains_key(&path)
            })
        });
    }
    more["embeddedAssets"] = json!(put_pictures(state, actor, company.id, &work, &mut out).await?);
    let blobs = out.blobs.iter();
    let blobs = blobs.map(
        |(sha256, size)| json!({ "sha256": sha256, "byteSize": size, "contentType": ANY_BYTES }),
    );
    more["blobs"] = blobs.collect();
    more["labels"] = Value::Array(work.labels);
    more["projects"] = Value::Object(work.projects);
    more["tasks"] = Value::Object(work.tasks);
    more["routines"] = Value::Object(work.routines);
    let more = without_empty(more).unwrap_or_default();
    out.put(SETTINGS.to_owned(), Value::String(file(&more)))?;

    // What the package says is what somebody else will read in it.
    let (mut out, package) = blocking(move || {
        let package = company_package::read(&out.files, None)?;
        Ok((out, package))
    })
    .await?;
    let mut manifest = package.manifest;
    if !asked.company {
        manifest["company"] = Value::Null;
    }
    let count = |kind: &str| manifest[kind].as_array().map_or(0, Vec::len);
    let includes = json!({
        "company": asked.company, "agents": count("agents") > 0,
        "projects": count("projects") > 0, "issues": count("issues") > 0,
        "skills": count("skills") > 0,
    });
    manifest["includes"] = includes;
    manifest["source"] = json!({ "companyId": company.id, "companyName": company.name });
    manifest["envInputs"] = json!(inputs);
    out.warnings.extend(package.warnings);

    let mut has_chart = false;
    // Of those that come along. The package is as good without it.
    let shown = agents.iter().filter(|(_, slug)| {
        let path = format!("agents/{slug}/{AGENT}");
        out.files.contains_key(&path)
    });
    let shown: Vec<_> = shown.map(|(agent, _)| agent.clone()).collect();
    if !is_preview && !shown.is_empty() {
        match drawn(&shown, None).await {
            Ok(Some(png)) => {
                out.add(CHART.to_owned(), binary(&png, "image/png"))?;
                has_chart = true;
            }
            _ => out.warn("The picture of the agents could not be drawn.".to_owned()),
        }
    }
    if out.wants(README) {
        let day = manifest["generatedAt"].as_str().and_then(|at| at.get(..10));
        let text = readme(&manifest, company, has_chart, day.unwrap_or_default());
        out.put(README.to_owned(), Value::String(text))?;
    }
    let mut told = json!({
        "rootPath": root, "warnings": out.warnings, "paperclipExtensionPath": SETTINGS,
    });
    // These are large, and `json!` would copy them.
    told["manifest"] = manifest;
    told["files"] = Value::Object(out.files);
    Ok(told)
}

#[cfg(test)]
pub(super) mod tests {
    use std::net::SocketAddr;

    use axum::body::{Body, to_bytes};
    use axum::extract::ConnectInfo;
    use axum::http::Request;
    use tower::ServiceExt;

    use super::*;
    use crate::routes_company_import::tests::Server;

    const OLD: &str = "0190a000-0000-7000-8000-000000000001";

    pub(crate) async fn exported(
        server: &Server,
        company: &Value,
        path: &str,
        body: Value,
    ) -> Value {
        let company = company.as_str().unwrap();
        let request = Request::post(format!("/api/companies/{company}/{path}"));
        let request = request.header("host", "localhost");
        let request = request.header("content-type", "application/json");
        let mut request = request.body(Body::from(body.to_string())).unwrap();
        let peer = SocketAddr::from(([127, 0, 0, 1], 49152));
        request.extensions_mut().insert(ConnectInfo(peer));
        let router = crate::routes_portability::routes().with_state(server.state.clone());
        let answer = router.oneshot(request).await.unwrap();
        let status = answer.status();
        let told = to_bytes(answer.into_body(), usize::MAX).await.unwrap();
        let told: Value = serde_json::from_slice(&told).unwrap();
        assert_eq!(status, 200, "{told}");
        told
    }

    /// A company with two agents, a skill and pictures.
    fn package() -> Value {
        let picture = hex(&Sha256::digest("picture"));
        let more = format!(
            "schema: paperclip/v1\ncompany:\n  logoPath: images/logo.png\nagents:\n  ada:\n    \
             role: ceo\n    capabilities: \"Leads: all\"\n    adapter:\n      type: claude_local\n      \
             config:\n        model: opus\n    budgetMonthlyCents: 700\n  bob:\n    adapter:\n      \
             type: claude_local\nembeddedAssets:\n  - assetId: {OLD}\n    sha256: {picture}\n    \
             contentType: image/png\n"
        );
        let mut files = json!({
            "COMPANY.md": "---\nname: Moon\ndescription: Up\n---\n",
            ".paperclip.yaml": more,
            "images/logo.png": {
                "encoding": "base64", "data": "bG9nbw==", "contentType": "image/png",
            },
            "agents/ada/AGENTS.md":
                format!("---\nname: Ada\nskills:\n  - fly\n---\nBe kind. ![x](/api/assets/{OLD}/content)"),
            "agents/ada/docs/how.md": "Slowly.",
            "agents/bob/AGENTS.md": "---\nname: Bob\nreportsTo: ada\n---\nHelp.",
            "skills/fly/SKILL.md": "---\nname: Fly\ndescription: How\ntags:\n  - Air\n---\nFlap.",
            "skills/fly/scripts/flap.sh": "flap",
            "skills/fly/wing.bin": { "encoding": "base64", "data": "AP8=" },
        });
        files[format!("blobs/{picture}")] = json!("picture");
        files
    }

    pub(crate) async fn imported(server: &Server, files: &Value) -> Value {
        let sent = json!({
            "source": { "type": "inline", "files": files }, "target": { "mode": "new_company" },
            "include": { "projects": true, "issues": true },
        });
        let (status, told) = server.sends_json("", &sent).await;
        assert_eq!(status, 200, "{told}");
        told["companyId"].clone()
    }

    #[tokio::test]
    async fn what_is_exported_can_be_imported() {
        let server = Server::new(&[]).await;
        let first = imported(&server, &package()).await;
        let asked = || json!({ "include": { "skills": true }, "skills": ["fly"] });
        let told = exported(&server, &first, "export", asked()).await;
        assert_eq!(told["warnings"], json!([]), "{told}");
        let files = &told["files"];
        let folder = files.as_object().unwrap().keys();
        let folder: Vec<_> = folder.filter(|path| path.ends_with(SKILL)).collect();
        let folder = folder[0].strip_suffix("/SKILL.md").unwrap();
        assert!(folder.starts_with("skills/company/") && folder.ends_with("/fly"));
        assert_eq!(files[format!("{folder}/scripts/flap.sh")], "flap");
        assert_eq!(files[format!("{folder}/wing.bin")]["data"], "AP8=");
        assert_eq!(files["agents/ada/docs/how.md"], "Slowly.");
        assert_eq!(files["images/company-logo.png"]["data"], "bG9nbw==");
        assert!(files[CHART]["data"].is_string());
        let readme = files[README].as_str().unwrap();
        for line in [
            "| Agents | 2 |",
            "| Ada | CEO | — |",
            "| Bob | General | ada |",
        ] {
            assert!(readme.contains(line), "{readme}");
        }

        // A second company is the same, but for ids.
        let second = imported(&server, files).await;
        let id = Uuid::parse_str(second.as_str().unwrap()).unwrap();
        built_in_skills::give(&server.state, id).await.unwrap();
        let again = exported(
            &server,
            &second,
            "export",
            json!({ "include": { "skills": true } }),
        );
        let again = again.await;
        let agents = |told: &Value| {
            let all = told["manifest"]["agents"].as_array().unwrap().iter();
            let all = all.map(|one| {
                [
                    "slug",
                    "name",
                    "role",
                    "capabilities",
                    "reportsToSlug",
                    "adapterType",
                    "adapterConfig",
                    "budgetMonthlyCents",
                    "skills",
                ]
                .map(|key| one[key].clone())
            });
            all.collect::<Vec<_>>()
        };
        assert_eq!(agents(&told), agents(&again));
        assert_eq!(agents(&told)[0][3], "Leads: all");
        for path in ["agents/bob/AGENTS.md", "agents/ada/docs/how.md"] {
            assert_eq!(files[path], again["files"][path]);
        }
        // No two companies have one name.
        let company = files[COMPANY].as_str().unwrap();
        let company = company.replace("\"Moon\"", "\"Moon (2)\"");
        let company = company.replace("\"moon\"", "\"moon-2\"");
        assert_eq!(again["files"][COMPANY], company);
        let pictures = |told: &Value| told["files"][AGENT_OF_ADA].as_str().unwrap().to_owned();
        assert_ne!(pictures(&told), pictures(&again));
        assert!(!pictures(&told).contains(OLD));
        let hash = format!("blobs/{}", hex(&Sha256::digest("picture")));
        assert!(again["files"][hash]["data"].is_string());
        let skills = again["manifest"]["skills"].as_array().unwrap();
        let fly = skills.iter().find(|one| one["slug"] == "fly").unwrap();
        assert_eq!(fly["description"], "How");
        assert_eq!(fly["key"], agents(&again)[0][8][0]);
        // Those of Paperclip only say where they are from.
        let ours = skills.iter().find(|one| {
            let key = one["key"].as_str().unwrap();
            key.starts_with("paperclipai/paperclip/")
        });
        assert_eq!(ours.unwrap()["sourceRef"], OUR_COMMIT);
    }

    const AGENT_OF_ADA: &str = "agents/ada/AGENTS.md";

    #[tokio::test]
    async fn only_what_is_chosen_is_exported() {
        let server = Server::new(&[]).await;
        let company = imported(&server, &package()).await;
        let told = exported(&server, &company, "exports/preview", json!({})).await;
        assert_eq!(told["counts"]["agents"], 2, "{told}");
        assert_eq!(told["counts"]["skills"], 0);
        assert!(told["files"].get(CHART).is_none());
        let files = [SETTINGS, "agents/bob/AGENTS.md"];
        let asked = json!({
            "selectedFiles": files, "sidebarOrder": { "agents": ["bob", "ada"] },
        });
        let told = exported(&server, &company, "export", asked).await;
        let paths: Vec<_> = told["files"].as_object().unwrap().keys().collect();
        assert_eq!(paths, [SETTINGS, COMPANY, "agents/bob/AGENTS.md", CHART]);
        assert_eq!(told["manifest"]["sidebar"]["agents"], json!(["bob"]));
        assert_eq!(told["manifest"]["company"]["logoPath"], Value::Null);
        let settings = told["files"][SETTINGS].as_str().unwrap();
        assert!(
            !settings.contains("ada:") && !settings.contains("\"ada\""),
            "{settings}"
        );
        // By name, and one that is not there.
        let asked = json!({ "agents": ["Bob", "eve"] });
        let told = exported(&server, &company, "export", asked).await;
        assert_eq!(told["manifest"]["agents"].as_array().unwrap().len(), 1);
        let warnings = told["warnings"].to_string();
        assert!(warnings.contains("\\\"eve\\\" was not found"), "{warnings}");
    }

    #[tokio::test]
    async fn an_agent_with_many_files_comes_back_with_all_of_them() {
        let server = Server::new(&[]).await;
        let company = imported(&server, &package()).await;
        let id = Uuid::parse_str(company.as_str().unwrap()).unwrap();
        let agents = server.state.store.list_agents(id).await.unwrap();
        let root = |company: Uuid, agents: &[Agent]| {
            let bob = agents.iter().find(|agent| agent.name == "Bob").unwrap();
            Owner::new(&server.home, company, bob.id).managed_root()
        };
        let own = root(id, &agents);
        std::fs::create_dir_all(own.join("memory")).unwrap();
        for day in 0..600 {
            std::fs::write(own.join(format!("memory/{day}.md")), "A day.").unwrap();
        }
        std::fs::write(own.join("long.md"), "x".repeat(1024 * 1024 + 1)).unwrap();
        std::fs::write(own.join("wing.bin"), [0, 255]).unwrap();
        std::fs::write(own.join("memory/AGENTS.md"), "Not me.").unwrap();
        let told = exported(&server, &company, "export", json!({})).await;
        let warnings = told["warnings"].as_array().unwrap();
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(
            warnings[0]
                .as_str()
                .unwrap()
                .contains("agents/bob/memory/AGENTS.md")
        );

        let second = imported(&server, &told["files"]).await;
        let id = Uuid::parse_str(second.as_str().unwrap()).unwrap();
        let agents = server.state.store.list_agents(id).await.unwrap();
        let other = root(id, &agents);
        let count = std::fs::read_dir(other.join("memory")).unwrap().count();
        assert_eq!(count, 600);
        assert_eq!(std::fs::read(other.join("wing.bin")).unwrap(), [0, 255]);
        let long = std::fs::metadata(other.join("long.md")).unwrap();
        assert_eq!(long.len(), 1024 * 1024 + 1);
    }

    #[tokio::test]
    async fn an_export_takes_room_also_when_nobody_waits_for_it() {
        let server = Server::new(&[]).await;
        let company = imported(&server, &package()).await;
        let imports = &server.state.imports;
        let _other = imports.room_to_export().unwrap();
        let mut asks = Box::pin(exported(&server, &company, "export", json!({})));
        while imports.room_to_export().is_ok() {
            tokio::select! {
                biased;
                _ = &mut asks => panic!("it was never seen at work"),
                () = tokio::task::yield_now() => {}
            }
        }
        drop(asks);
        assert!(imports.room_to_export().is_err());
        for _ in 0..500 {
            if imports.room_to_export().is_ok() {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        panic!("the room does not come back");
    }

    #[tokio::test]
    async fn what_is_not_theirs_stays() {
        let server = Server::new(&[]).await;
        let other = imported(&server, &package()).await;
        let company = imported(&server, &package()).await;
        let id = |of: &Value| Uuid::parse_str(of.as_str().unwrap()).unwrap();
        let store = &server.state.store;
        let logo = store.company_logo(id(&other)).await.unwrap().unwrap().id;
        let agents = store.list_agents(id(&company)).await.unwrap();
        let named = |name: &str| agents.iter().find(|agent| agent.name == name).unwrap();
        // Bob names a picture of another company, and has the name of Ada.
        let bob = Owner::new(&server.home, id(&company), named("Bob").id).managed_root();
        let text = format!("![x](/api/assets/{logo}/content)");
        std::fs::write(bob.join("AGENTS.md"), text).unwrap();
        let long = "Ada ".repeat(200);
        for (agent, name) in [("Bob", "Ada"), ("Ada", long.as_str())] {
            sqlx::query("UPDATE agents SET name = ? WHERE id = ?")
                .bind(name)
                .bind(named(agent).id.to_string())
                .execute(store.pool())
                .await
                .unwrap();
        }
        let told = exported(&server, &company, "export", json!({})).await;
        assert_eq!(told["manifest"]["agents"].as_array().unwrap().len(), 2);
        let warnings = told["warnings"].to_string();
        assert!(
            warnings.contains("1 embedded image reference was not"),
            "{warnings}"
        );
        let held = hex(&Sha256::digest("logo"));
        assert!(told["files"].get(format!("blobs/{held}")).is_none());

        // Files of the host are for administrators.
        let config = json!({ "instructionsFilePath": "/etc/hosts" });
        sqlx::query("UPDATE agents SET adapter_config = ? WHERE id = ?")
            .bind(config.to_string())
            .bind(named("Bob").id.to_string())
            .execute(store.pool())
            .await
            .unwrap();
        let whole = store.get_company(id(&company)).await.unwrap();
        let asked = Asked {
            agents: true,
            ..Asked::default()
        };
        let agent = Actor::Agent {
            agent_id: named("Ada").id,
            company_id: id(&company),
            responsible_user_id: String::new(),
            run_id: None,
            relayed_human_user_id: None,
        };
        let refused = export(&server.state, &agent, &whole, &asked, true).await;
        assert!(matches!(refused, Err(ApiError::Forbidden(_))));
        // One that is gone does not come along.
        sqlx::query("UPDATE agents SET status = 'terminated' WHERE id = ?")
            .bind(named("Bob").id.to_string())
            .execute(store.pool())
            .await
            .unwrap();
        let told = export(&server.state, &agent, &whole, &asked, true)
            .await
            .unwrap();
        assert_eq!(told["manifest"]["agents"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn a_skill_from_elsewhere_says_where_or_what_it_is() {
        let mut skill = json!({
            "key": "o/r/fly", "slug": "fly", "name": "Fly", "sourceType": "github",
            "sourceLocator": "https://github.com/o/r", "markdown": "---\nname: X\n---\nFlap.",
            "metadata": { "owner": "o", "repo": "r", "repoSkillDir": "fly", "ref": OUR_COMMIT },
        });
        let write = |skill: &Value, expands: bool| {
            let mut out = Export::default();
            out.put_skill(skill, "skills/fly", &[], expands).unwrap();
            let text = out.files["skills/fly/SKILL.md"].as_str().unwrap();
            (settings_of(text), text_below(text))
        };
        let (head, body) = write(&skill, false);
        assert_eq!(head["metadata"]["sources"][0]["commit"], OUR_COMMIT);
        assert_eq!(body, "");
        let (head, body) = write(&skill, true);
        assert_eq!(head["metadata"]["sources"][0]["repo"], "o/r");
        assert_eq!((&head["name"], body.as_str()), (&json!("Fly"), "Flap."));
        // Of one that may change nobody can say more than what it is now.
        skill["metadata"]["ref"] = json!("main");
        let (head, body) = write(&skill, false);
        assert!(head["metadata"].get("sources").is_none());
        assert_eq!(body, "Flap.");
    }

    #[test]
    fn no_skill_is_below_another() {
        let company = Uuid::nil();
        let skill = |key: &str| json!({ "key": key, "slug": "fly" });
        let all = [
            skill(&format!("company/{company}/fly")),
            skill("acme/fly"),
            skill("acme/fly/high"),
            skill("acme"),
            skill("acme/../fly"),
            skill(""),
        ];
        let folders = folders_of(&all, company, "ACM");
        assert_eq!(folders[..2], ["skills/company/acm/fly", "skills/acme/fly"]);
        for (at, folder) in folders.iter().enumerate() {
            assert!(folder.starts_with("skills/"), "{folder}");
            for other in folders.iter().skip(at + 1) {
                let is_below =
                    |one: &str, other: &str| format!("{one}/").starts_with(&format!("{other}/"));
                assert!(!is_below(folder, other) && !is_below(other, folder));
            }
        }
    }
}
