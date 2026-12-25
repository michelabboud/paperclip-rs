//! Writes projects, tasks and routines of a company into its package (P86; TS
//! `exportBundle` in `services/company-portability.ts`), as far as whoever
//! exports may open them.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use paperclip_db::exported_tasks::{ExportedLinks, ExportedParts};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use super::agent_config::masked;
use super::agent_files::blocking;
use super::authorization::require_read_scope;
use super::company_export::{
    Asked, Export, LONGEST_DESCRIPTION, LONGEST_NAME, LONGEST_TITLE, bytes_of, cut, plural, unique,
};
use super::company_package::{
    LARGEST_HEAD, LARGEST_SETTINGS, MOST_TASKS, comment_metadata, presentation, text,
};
use super::imported_files::asset_ids;
use super::imported_tasks::{MOST_OF_ONE, MOST_SCHEDULES, Rules, schedule};
use super::package_yaml::{file, markdown, without_empty};
use super::skill_publish::normalize_agent_url_key as url_key;
use super::trust_preset::{PRESET_LOW, is_low_trust_quarantined};
use crate::AppState;
use crate::auth::Actor;
use crate::error::ApiError;
use crate::routes_portability::{
    extract_env_inputs, find_secret_binding_type, is_absolute_command, scrub_value,
};
use crate::routes_project_workspaces::shown_address;
use crate::routes_routines::shown as shown_routines;

/// Tasks whose texts are read at once.
const AT_ONCE: usize = 200;

/// Something of the company with the name that it has in the package.
type Named = (Value, String);

/// What is exported.
#[derive(Default)]
pub(super) struct Planned {
    pub projects: Vec<Named>,
    tasks: Vec<Named>,
    routines: Vec<Named>,
}

/// What the settings of the package say of all that.
#[derive(Default)]
pub(super) struct Said {
    pub projects: Map<String, Value>,
    pub tasks: Map<String, Value>,
    pub routines: Map<String, Value>,
    pub labels: Vec<Value>,
    /// Files that comments show.
    pub shown: BTreeSet<Uuid>,
}

fn folder_name(name: &str, usual: &str, taken: &mut HashSet<String>) -> String {
    let name = url_key(name).unwrap_or_default();
    let name = cut(&name, LONGEST_NAME).trim_end_matches('-');
    unique(if name.is_empty() { usual } else { name }, taken)
}

fn said<'v>(one: &'v Value, key: &str) -> &'v str {
    one[key].as_str().unwrap_or_default()
}

/// Whether somebody means this one.
fn is_it(one: &Value, want: &str) -> bool {
    let want = want.trim();
    let wanted = url_key(want);
    let is_named = |key: &str| {
        let name = said(one, key);
        !name.is_empty() && (name == want || (wanted.is_some() && url_key(name) == wanted))
    };
    said(one, "id") == want || is_named("identifier") || is_named("name")
}

pub(super) fn task_file(slug: &str) -> String {
    format!("tasks/{slug}/TASK.md")
}

pub(super) fn project_file(slug: &str) -> String {
    format!("projects/{slug}/PROJECT.md")
}

/// Which projects, tasks and routines are wanted. A task brings its project.
pub(super) async fn plan(
    state: &AppState,
    actor: &Actor,
    company: Uuid,
    asked: &Asked,
    out: &mut Export,
) -> Result<Planned, ApiError> {
    if !asked.projects && !asked.issues {
        return Ok(Planned::default());
    }
    let scope = require_read_scope(actor)?;
    let mut projects = state.store.projects_to_export(company, &scope).await?;
    let (mut tasks, mut routines) = (Vec::new(), Vec::new());
    if asked.issues {
        tasks = state.store.tasks_to_export(company, &scope).await?;
        let built_in = state.store.built_in_routine_ids(company).await?;
        let mut all = state.store.list_routines(company).await?;
        let count = all.len();
        all.retain(|one| !built_in.contains(said(one, "id")));
        let own = count - all.len();
        if own > 0 {
            out.warn(format!(
                "Skipped {own} built-in managed routine{} from export.",
                plural(own)
            ));
        }
        routines = shown_routines(state, actor, company, all).await?;
    }

    // Somebody who names some of them wants only those.
    let names_projects = !asked.those_projects.is_empty() || !asked.tasks_of.is_empty();
    let names_tasks = !asked.those_issues.is_empty() || !asked.tasks_of.is_empty();
    let mut miss = |kind: &str, want: &str| {
        out.warn(format!(
            "{kind} selector \"{want}\" was not found and was skipped."
        ));
    };
    let mut wanted: HashSet<String> = HashSet::new();
    let mut with_tasks: HashSet<String> = HashSet::new();
    for (all, kind, is_whole) in [
        (&asked.those_projects, "Project", false),
        (&asked.tasks_of, "Project-issues", true),
    ] {
        for want in all {
            match projects.iter().find(|one| is_it(one, want)) {
                Some(found) => {
                    wanted.insert(said(found, "id").to_owned());
                    if is_whole {
                        with_tasks.insert(said(found, "id").to_owned());
                    }
                }
                None => miss(kind, want),
            }
        }
    }
    if names_tasks {
        for want in &asked.those_issues {
            let mut all = tasks.iter().chain(&routines);
            if !all.any(|one| is_it(one, want)) {
                miss("Issue", want);
            }
        }
        let is_wanted = |one: &Value| {
            with_tasks.contains(said(one, "projectId"))
                || asked.those_issues.iter().any(|want| is_it(one, want))
        };
        tasks.retain(is_wanted);
        routines.retain(is_wanted);
    }
    if tasks.len() + routines.len() > MOST_TASKS {
        return Err(ApiError::validation(format!(
            "The company has more than {MOST_TASKS} tasks and routines, which is what one import \
             takes. Choose some of its projects."
        )));
    }
    let of_tasks = tasks.iter().chain(&routines);
    wanted.extend(of_tasks.map(|one| said(one, "projectId").to_owned()));
    let wants_all = asked.projects && !names_projects && !names_tasks;
    projects.retain(|one| wants_all || wanted.contains(said(one, "id")));

    let mut taken = HashSet::new();
    let named = |all: Vec<Value>, key: &str, usual: &str, taken: &mut HashSet<String>| {
        let all = all.into_iter().map(|one| {
            let name = match said(&one, key) {
                "" => said(&one, "title"),
                name => name,
            };
            let slug = folder_name(name, usual, taken);
            (one, slug)
        });
        all.collect::<Vec<Named>>()
    };
    let mut planned = Planned {
        projects: named(projects, "name", "project", &mut HashSet::new()),
        tasks: named(tasks, "identifier", "task", &mut taken),
        routines: named(routines, "title", "task", &mut taken),
    };
    // What is not chosen is not there for the others either.
    planned
        .projects
        .retain(|(_, slug)| out.wants(&project_file(slug)));
    planned
        .tasks
        .retain(|(_, slug)| out.wants(&task_file(slug)));
    planned
        .routines
        .retain(|(_, slug)| out.wants(&task_file(slug)));
    Ok(planned)
}

/// Whether a command, or anything in settings, names a place on this host.
fn names_place(value: &Value) -> bool {
    match value {
        Value::String(text) => {
            let between = |sign: char| sign.is_whitespace() || "\"'=;(<>|&,`{}".contains(sign);
            let mut parts = text.split(between);
            // `PATH=$PATH:/opt/bin`, but not `https://`.
            parts.any(|part| {
                let mut each = part.split(':');
                // `-I/usr/include`
                let option = part.strip_prefix('-').unwrap_or_default();
                let option = option.trim_start_matches(|sign: char| sign.is_ascii_alphabetic());
                is_absolute_command(part)
                    || option.starts_with('/')
                    || each.any(|one| is_absolute_command(one) && !one.starts_with("//"))
            })
        }
        Value::Array(all) => all.iter().any(names_place),
        Value::Object(all) => all.values().any(names_place),
        _ => false,
    }
}

/// Whether something means the same elsewhere and tells no secret: nothing of it
/// would be masked for those who may read it here.
fn is_portable(value: &Value) -> bool {
    !names_place(value) && masked(value) == *value && find_secret_binding_type(value).is_none()
}

/// What a project says of where its tasks are worked on, as far as it means
/// something elsewhere. Commands and services stay here, as an import would drop
/// them. How far its work is trusted has to come along.
fn policy_of(
    policy: &Value,
    places: &HashMap<String, String>,
    slug: &str,
    warnings: &mut Vec<String>,
) -> Value {
    const KEPT: [&str; 10] = [
        "enabled",
        "allowIssueOverride",
        "defaultMode",
        "sharedWorkspaceConcurrency",
        "trustPreset",
        "reviewPreset",
        "branchPolicy",
        "pullRequestPolicy",
        "runtimePolicy",
        "cleanupPolicy",
    ];
    let Some(all) = policy.as_object() else {
        return Value::Null;
    };
    let (mut kept, mut left) = (Map::new(), Vec::new());
    for (key, value) in all.iter().filter(|(_, value)| !value.is_null()) {
        let some = |known: &[&str]| {
            let of = value.as_object().into_iter().flatten();
            let of = of.filter(|(key, one)| known.contains(&key.as_str()) && is_portable(one));
            of.map(|(key, one)| (key.clone(), one.clone()))
                .collect::<Map<_, _>>()
        };
        let own = match key.as_str() {
            "defaultProjectWorkspaceId" => {
                match value.as_str().and_then(|id| places.get(id)) {
                    Some(place) => {
                        kept.insert("defaultProjectWorkspaceKey".to_owned(), json!(place));
                    }
                    None => left.push(key.as_str()),
                }
                continue;
            }
            "workspaceStrategy" => Value::Object(some(&["type", "baseRef", "branchTemplate"])),
            "authorizationPolicy" => {
                let mut own = some(&["trustPreset", "reviewPreset"]);
                // Its limits are of this company. Without them it stays as
                // little trusted.
                if !value["trustBoundary"].is_null() {
                    own.insert("trustPreset".to_owned(), json!(PRESET_LOW));
                }
                Value::Object(own)
            }
            name if KEPT.contains(&name) && is_portable(value) => value.clone(),
            _ => Value::Null,
        };
        if own != *value {
            left.push(key);
        }
        kept.insert(key.clone(), own);
    }
    if !left.is_empty() {
        warnings.push(format!(
            "Parts of the workspace settings of project {slug} were omitted from export, as they only mean something here or may tell a secret: {}.",
            left.join(", ")
        ));
    }
    Value::Object(kept)
}

/// Where the work of a project is, by a name for each. Also those names by the
/// ids that they have here.
fn places_of(
    project: &Value,
    slug: &str,
    keys: &mut HashMap<String, String>,
    warnings: &mut Vec<String>,
) -> Value {
    let (mut all, mut taken) = (Map::new(), HashSet::new());
    for place in project["workspaces"].as_array().into_iter().flatten() {
        let name = said(place, "name");
        let Some(address) = text(&place["repoUrl"]) else {
            warnings.push(format!(
                "Project {slug} workspace {name} was omitted from export because it does not have a portable repoUrl."
            ));
            continue;
        };
        let key = folder_name(name, "workspace", &mut taken);
        keys.insert(said(place, "id").to_owned(), key.clone());
        let mut kept = place.clone();
        kept["id"] = Value::Null;
        kept["repoUrl"] = json!(shown_address(&address));
        kept["isPrimary"] = json!((place["isPrimary"] == true).then_some(true));
        // How its services run stays here.
        let metadata = kept["metadata"].as_object_mut();
        let services = metadata.and_then(|metadata| metadata.remove("runtimeConfig"));
        if services.is_some_and(|services| !services.is_null()) {
            warnings.push(format!(
                "How the services of project {slug} workspace {key} run was omitted from export."
            ));
        }
        for part in ["setupCommand", "cleanupCommand", "metadata"] {
            if !is_portable(&kept[part]) {
                kept[part] = Value::Null;
                warnings.push(format!(
                    "Project {slug} workspace {key} {part} was omitted from export because it is system-dependent or may tell a secret."
                ));
            }
        }
        let kept = scrub_value(&kept, &format!("Project {slug} workspace {key}"), warnings);
        all.insert(key, kept);
    }
    Value::Object(all)
}

/// Whom and what tasks name, as the package calls them.
pub(super) struct Names<'a> {
    pub agents: &'a HashMap<String, &'a String>,
    projects: HashMap<String, String>,
    tasks: HashMap<String, String>,
    places: HashMap<String, String>,
}

impl Names<'_> {
    fn agent(&self, id: &Value) -> Option<&str> {
        self.agents.get(id.as_str()?).map(|slug| slug.as_str())
    }

    fn project(&self, of: &Value) -> Option<&String> {
        self.projects.get(said(of, "projectId"))
    }
}

/// A name, which may be shorter than it is here.
fn title_of<'v>(one: &'v Value, key: &str, slug: &str, out: &mut Export) -> &'v str {
    let title = said(one, key);
    if title.len() > LONGEST_TITLE {
        out.warn(format!("The name of {slug} is too long and was cut."));
    }
    cut(title, LONGEST_TITLE)
}

fn put_projects(
    planned: &[Named],
    names: &mut Names<'_>,
    out: &mut Export,
    inputs: &mut Vec<Value>,
) -> Result<Map<String, Value>, ApiError> {
    let mut all = Map::new();
    for (project, slug) in planned {
        let own = extract_env_inputs(Some(&project["env"]), ("Project", slug), &mut out.warnings);
        let places = places_of(project, slug, &mut names.places, &mut out.warnings);
        let policy = policy_of(&project["policy"], &names.places, slug, &mut out.warnings);
        let words = said(project, "description");
        if words.len() > LONGEST_DESCRIPTION {
            out.warn(format!(
                "The description of project {slug} is too long and was cut."
            ));
        }
        let words = cut(words, LONGEST_DESCRIPTION);
        let lead = names.agent(&project["leadAgentId"]);
        let mut head = json!({
            "name": title_of(project, "name", slug, out), "slug": slug,
            "description": words, "owner": lead,
        });
        // Signs that cannot be seen take more room when they are written.
        if file(&head).len() > LARGEST_HEAD {
            head["description"] = Value::Null;
            out.warn(format!(
                "The description of project {slug} was left out, as it is too long when written."
            ));
        }
        out.put(project_file(slug), Value::String(markdown(&head, words)))?;
        let mut more = json!({
            "leadAgentSlug": lead,
            "targetDate": project["targetDate"],
            "color": project["color"],
            "icon": project["icon"],
            "status": project["status"],
            "executionWorkspacePolicy": policy,
            "workspaces": places,
        });
        if !own.is_empty() {
            more["inputs"] = json!({ "env": super::company_export::inputs_of(&own) });
        }
        inputs.extend(own);
        all.insert(slug.clone(), without_empty(more).unwrap_or_default());
    }
    Ok(all)
}

/// What tasks lost on their way, to be told once for all.
#[derive(Default)]
struct Lost {
    blockers: usize,
    parents: usize,
    files: usize,
    settings: usize,
    places: usize,
    projects: usize,
    details: usize,
    untrusted: usize,
}

impl Lost {
    fn tell(&self, out: &mut Export) {
        for (count, what) in [
            (
                self.blockers,
                "blocker relation{} to tasks outside this export",
            ),
            (
                self.parents,
                "parent relation{} to tasks outside this export",
            ),
            (
                self.files,
                "attachment{} that are too large or could not be read",
            ),
            (
                self.settings,
                "workspace setting{} of tasks, as no import takes them",
            ),
            (
                self.places,
                "workspace reference{} of tasks to places without a repository",
            ),
            (
                self.projects,
                "project relation{} of tasks to projects outside this export",
            ),
            (
                self.details,
                "part{} of how comments are shown, as no import takes them",
            ),
            (
                self.untrusted,
                "comment{}, documents, results or files of agents without trust, as a package cannot say so",
            ),
        ] {
            if count > 0 {
                let what = what.replace("{}", plural(count));
                out.warn(format!("Skipped {count} {what}."));
            }
        }
    }
}

/// Whether an agent without trust made this (`services::trust_preset`).
fn is_quarantined(one: &Value) -> bool {
    is_low_trust_quarantined(one.get("sourceTrust"))
}

struct Tasks<'a> {
    state: &'a AppState,
    names: &'a Names<'a>,
    links: ExportedLinks,
    lost: Lost,
    /// Colors of labels by their names.
    labels: BTreeMap<String, Value>,
    shown: BTreeSet<Uuid>,
    /// How much the settings of the package say.
    size: usize,
}

impl Tasks<'_> {
    /// The comments that a package can have, and where each one is among them.
    fn comments(&mut self, all: Vec<Value>) -> (Vec<Value>, HashMap<String, usize>) {
        let (mut kept, mut places) = (Vec::new(), HashMap::new());
        for one in all {
            if is_quarantined(&one) {
                self.lost.untrusted += 1;
                continue;
            }
            let words = said(&one, "body");
            // Whoever reads the package passes over one without words.
            if words.trim().is_empty() {
                continue;
            }
            self.shown.extend(asset_ids(words));
            self.size += words.len();
            let agent = &one["authorAgentId"];
            let kind = one["authorType"].as_str();
            let kind = kind.unwrap_or(if agent.is_null() { "user" } else { "agent" });
            let mut kept_if = |is_fine: bool, raw: &Value| {
                let is_kept = is_fine && find_secret_binding_type(raw).is_none();
                self.lost.details += usize::from(!raw.is_null() && !is_kept);
                is_kept.then(|| raw.clone())
            };
            let (shown, more) = (&one["presentation"], &one["metadata"]);
            let shown = kept_if(presentation(shown).is_some(), shown);
            let more = kept_if(comment_metadata(more).is_some(), more);
            places.insert(said(&one, "id").to_owned(), kept.len());
            kept.push(json!({
                "body": words, "authorType": kind, "authorAgentSlug": self.names.agent(agent),
                "presentation": shown, "metadata": more, "createdAt": one["createdAt"],
            }));
        }
        (kept, places)
    }

    async fn files(
        &mut self,
        id: &str,
        comments: &HashMap<String, usize>,
        out: &mut Export,
    ) -> Result<Vec<Value>, ApiError> {
        let mut all = Vec::new();
        if !self.links.with_files.contains(id) {
            return Ok(all);
        }
        let task = Uuid::parse_str(id).unwrap_or_default();
        // The first one first.
        for file in self.state.store.task_files(task).await?.iter().rev() {
            if is_low_trust_quarantined(file.source_trust.as_ref()) {
                self.lost.untrusted += 1;
                continue;
            }
            let Some(bytes) = bytes_of(self.state, &file.file, out).await else {
                self.lost.files += 1;
                continue;
            };
            let at = file
                .comment
                .as_ref()
                .and_then(|comment| comments.get(comment));
            all.push(json!({
                "sha256": out.add_blob(&bytes)?,
                "contentType": file.file.content_type,
                "originalFilename": file.file.original_filename,
                "byteSize": bytes.len(),
                "commentIndex": at,
            }));
        }
        Ok(all)
    }

    async fn put(
        &mut self,
        (task, slug): &Named,
        parts: &mut ExportedParts,
        out: &mut Export,
    ) -> Result<Value, ApiError> {
        let (id, names) = (said(task, "id"), self.names);
        let folder = format!("tasks/{slug}");
        let (comments, places) = self.comments(parts.comments.remove(id).unwrap_or_default());
        let mut documents = Vec::new();
        for one in parts.documents.remove(id).unwrap_or_default() {
            if is_quarantined(&one) {
                self.lost.untrusted += 1;
                continue;
            }
            let name = format!("documents/{}.md", said(&one, "key"));
            let path = format!("{folder}/{name}");
            out.put_below(&folder, &name, one["body"].clone())?;
            if out.files.contains_key(&path) {
                documents.push(json!({
                    "key": one["key"], "title": one["title"], "format": one["format"],
                    "path": path,
                }));
            }
        }
        let files = self.files(id, &places, out).await?;
        let mut products = parts.products.remove(id).unwrap_or_default();
        let count = products.len();
        products.retain(|one| !is_quarantined(one));
        self.lost.untrusted += count - products.len();
        for one in &mut products {
            let of = format!("Task {slug} result");
            one["metadata"] = scrub_value(&one["metadata"], &of, &mut out.warnings);
            one["sourceTrust"] = Value::Null;
            // An import would refuse the whole package.
            if find_secret_binding_type(&one["metadata"]).is_some() {
                one["metadata"] = Value::Null;
                out.warn(format!(
                    "{of} names a secret, so its details are not exported."
                ));
            }
        }
        let waits = self.links.blockers.remove(id).unwrap_or_default();
        let known = waits.iter().filter_map(|id| names.tasks.get(id));
        let blocked: BTreeSet<_> = known.collect();
        self.lost.blockers += waits.len() - blocked.len().min(waits.len());
        let parent = task["parentId"].as_str();
        let above = parent.and_then(|id| names.tasks.get(id));
        self.lost.parents += usize::from(parent.is_some() && above.is_none());
        let project = names.project(task);
        self.lost.projects += usize::from(project.is_none() && task["projectId"].is_string());
        let place = task["workspaceId"].as_str();
        let at = place.and_then(|id| names.places.get(id));
        self.lost.places += usize::from(place.is_some() && at.is_none());
        self.lost.settings += usize::from(task["hasSettings"] == true);
        let labels = self.links.labels.remove(id).unwrap_or_default();
        for label in &labels {
            let name = said(label, "name").to_owned();
            self.labels.insert(name, label["color"].clone());
        }
        let labels: Vec<_> = labels.iter().map(|label| &label["name"]).collect();

        let head = json!({
            "name": title_of(task, "title", slug, out),
            "project": project,
            "assignee": names.agent(&task["assigneeAgentId"]),
        });
        let words = parts.descriptions.remove(id).unwrap_or_default();
        out.put(task_file(slug), Value::String(markdown(&head, &words)))?;
        let more = json!({
            "identifier": task["identifier"], "status": task["status"],
            "priority": task["priority"], "parent": above, "createdAt": task["createdAt"],
            "updatedAt": task["updatedAt"], "startedAt": task["startedAt"],
            "completedAt": task["completedAt"], "cancelledAt": task["cancelledAt"],
            "labels": labels, "billingCode": task["billingCode"], "projectWorkspaceKey": at,
            "comments": comments, "blockedBy": blocked, "documents": documents,
            "workProducts": products, "attachments": files,
            "monitor": self.links.monitors.remove(id),
        });
        Ok(without_empty(more).unwrap_or_default())
    }
}

/// The rules of a routine as an import takes them, or why none would. It blocks
/// for a while, as it looks for when each schedule is due.
fn rules_of(
    mut more: Value,
    (title, words, slug): (&str, &str, &str),
    left: usize,
    warnings: &mut Vec<String>,
) -> Result<Value, String> {
    let all = more["triggers"].take();
    let all = all.as_array().map_or(&[][..], Vec::as_slice);
    // The address and secret of the others only mean something here.
    let fine = all.iter();
    let fine = fine.filter(|one| one["kind"] == "schedule" && schedule(one).is_ok());
    let fine = fine.map(|one| {
        json!({
            "kind": "schedule", "label": one["label"], "enabled": one["enabled"],
            "cronExpression": one["cronExpression"], "timezone": one["timezone"],
        })
    });
    let mut fine: Vec<_> = fine.collect();
    let count = fine.len();
    fine.truncate(left.min(MOST_OF_ONE));
    for (lost, why) in [
        (all.len() - count, "that no import takes, such as webhooks"),
        (
            count - fine.len(),
            "as there are more than one import takes",
        ),
    ] {
        if lost > 0 {
            warnings.push(format!(
                "Routine {slug} lost {lost} trigger{} {why}.",
                plural(lost)
            ));
        }
    }
    let wrong = |fine: &[Value]| {
        let mut more = more.clone();
        more["triggers"] = json!(fine);
        let entry = json!({ "routine": more, "assigneeAgentSlug": slug, "description": words });
        let mut rules = Rules::default();
        rules.read(&entry, slug, title);
        rules.errors.into_iter().next()
    };
    if wrong(&fine).is_some() {
        // Those that are on need a value for each variable.
        for one in &mut fine {
            one["enabled"] = json!(false);
        }
        if let Some(why) = wrong(&fine) {
            return Err(why);
        }
        warnings.push(format!(
            "The schedules of routine {slug} are off in the export, as some of its variables have no value."
        ));
    }
    more["triggers"] = json!(fine);
    Ok(more)
}

/// Write a routine, unless no import would take it. There is room for so many
/// more schedules.
async fn put_routine(
    state: &AppState,
    (routine, slug): &Named,
    names: &Names<'_>,
    left: &mut usize,
    out: &mut Export,
) -> Result<Option<Value>, ApiError> {
    let title = title_of(routine, "title", slug, out);
    let words = said(routine, "description");
    let id = Uuid::parse_str(said(routine, "id")).unwrap_or_default();
    let more = json!({
        "status": routine["status"], "priority": routine["priority"],
        "concurrencyPolicy": routine["concurrencyPolicy"],
        "catchUpPolicy": routine["catchUpPolicy"],
        "variables": routine["variables"],
        "triggers": state.store.list_routine_triggers(id).await?,
    });
    let own = (title.to_owned(), words.to_owned(), slug.clone());
    let room = *left;
    let reads = move || {
        let mut warnings = Vec::new();
        let rules = rules_of(more, (&own.0, &own.1, &own.2), room, &mut warnings);
        Ok::<_, ApiError>((rules, warnings))
    };
    let (rules, warnings) = blocking(reads).await?;
    let more = match rules {
        Ok(more) => more,
        Err(why) => {
            out.warn(format!(
                "Routine {slug} was left out, as no import would take it: {why}"
            ));
            return Ok(None);
        }
    };
    out.warnings.extend(warnings);
    *left -= more["triggers"].as_array().map_or(0, Vec::len);
    let head = json!({
        "name": title,
        "project": names.project(routine),
        "assignee": names.agent(&routine["assigneeAgentId"]),
        "recurring": true,
    });
    out.put(task_file(slug), Value::String(markdown(&head, words)))?;
    if routine["env"]
        .as_object()
        .is_some_and(|env| !env.is_empty())
    {
        out.warn(format!("The variables of routine {slug} are not exported."));
    }
    if routine["activityGatePolicy"]
        .as_str()
        .is_some_and(|gate| gate != "always")
    {
        out.warn(format!(
            "Routine {slug} only runs after something happened. That is not exported."
        ));
    }
    Ok(Some(without_empty(more).unwrap_or_default()))
}

/// Write all of it. Agents have the names that are given.
pub(super) async fn put(
    state: &AppState,
    company: Uuid,
    planned: &Planned,
    agents: &HashMap<String, &String>,
    out: &mut Export,
    inputs: &mut Vec<Value>,
) -> Result<Said, ApiError> {
    let by_id = |all: &[Named]| -> HashMap<String, String> {
        let all = all
            .iter()
            .map(|(one, slug)| (said(one, "id").to_owned(), slug.clone()));
        all.collect()
    };
    let mut names = Names {
        agents,
        projects: by_id(&planned.projects),
        tasks: by_id(&planned.tasks),
        places: HashMap::new(),
    };
    let mut told = Said {
        projects: put_projects(&planned.projects, &mut names, out, inputs)?,
        ..Said::default()
    };
    if !planned.tasks.is_empty() {
        let mut tasks = Tasks {
            state,
            names: &names,
            links: state.store.links_to_export(company).await?,
            lost: Lost::default(),
            labels: BTreeMap::new(),
            shown: BTreeSet::new(),
            size: 0,
        };
        for some in planned.tasks.chunks(AT_ONCE) {
            let ids: Vec<_> = some
                .iter()
                .map(|(one, _)| said(one, "id").to_owned())
                .collect();
            let mut parts = state.store.parts_to_export(company, &ids).await?;
            for one in some {
                let more = tasks.put(one, &mut parts, out).await?;
                told.tasks.insert(one.1.clone(), more);
            }
            if tasks.size > LARGEST_SETTINGS {
                return Err(ApiError::payload_too_large(
                    "The comments of these tasks are too long for one package. Choose fewer tasks."
                        .to_owned(),
                ));
            }
        }
        tasks.lost.tell(out);
        let labels = tasks.labels.iter();
        told.labels = labels
            .map(|(name, color)| json!({ "name": name, "color": color }))
            .collect();
        told.shown = tasks.shown;
    }
    let mut left = MOST_SCHEDULES;
    for one in &planned.routines {
        if let Some(more) = put_routine(state, one, &names, &mut left, out).await? {
            told.routines.insert(one.1.clone(), more);
        }
    }
    Ok(told)
}

#[cfg(test)]
mod tests {
    use sha2::{Digest, Sha256};

    use super::*;
    use crate::routes_company_import::hex;
    use crate::routes_company_import::tests::Server;
    use crate::services::company_export::export;
    use crate::services::company_export::tests::{exported, imported};

    #[test]
    fn places_of_this_host_are_seen() {
        for (value, is_place) in [
            (json!("npm install"), false),
            (json!("cd docs/a && make"), false),
            (json!("PATH=/opt/x make"), true),
            (json!("PATH=$PATH:/opt/x make"), true),
            (json!("PATH=$PATH:~/bin make"), true),
            (json!("cc -I/usr/x a.c"), true),
            (json!("make >/srv/log"), true),
            (json!("npm run a-b/c"), false),
            (json!("curl https://example.com/x"), false),
            (json!({ "a": ["~/work"] }), true),
            (json!("C:\\work\\run"), true),
            (Value::Null, false),
        ] {
            assert_eq!(names_place(&value), is_place, "{value}");
        }
    }

    const PICTURE: &str = "0190a000-0000-7000-8000-000000000001";

    /// A company at work.
    fn package() -> Value {
        let file = hex(&Sha256::digest("file"));
        let picture = hex(&Sha256::digest("picture"));
        let more = format!(
            "schema: paperclip/v1
agents:
  ada:
    adapter:
      type: claude_local
labels:
  - name: bug
    color: \"#ff0000\"
projects:
  rocket:
    leadAgentSlug: ada
    color: \"#00ff00\"
    workspaces:
      main:
        name: Main
        sourceType: git_repo
        repoUrl: https://github.com/o/r
        isPrimary: true
tasks:
  fuel:
    status: done
    priority: high
    labels: [\"bug\"]
    completedAt: 2026-01-02T03:04:05Z
    comments:
      - body: It is full
        authorType: agent
        authorAgentSlug: ada
      - body: \"See ![x](/api/assets/{PICTURE}/content)\"
        authorType: user
    documents:
      - key: plan
        title: The plan
        path: tasks/fuel/plan.md
    workProducts:
      - type: pull_request
        provider: github
        title: A change
        url: https://example.com/pull/1
    attachments:
      - sha256: {file}
        contentType: text/plain
        originalFilename: note.txt
        byteSize: 4
        commentIndex: 1
  launch:
    status: todo
    parent: fuel
    blockedBy: [\"fuel\"]
routines:
  daily:
    status: active
    triggers:
      - kind: schedule
        cronExpression: \"0 9 * * *\"
        timezone: Europe/Berlin
embeddedAssets:
  - assetId: {PICTURE}
    sha256: {picture}
    contentType: image/png
"
        );
        let task = |head: &str| json!(format!("---\n{head}\n---\nDo it."));
        let mut files = json!({
            "COMPANY.md": "---\nname: Moon\n---\n",
            ".paperclip.yaml": more,
            "agents/ada/AGENTS.md": "---\nname: Ada\n---\nBe kind.",
            "projects/rocket/PROJECT.md": "---\nname: Rocket\ndescription: Goes up\n---\n",
            "tasks/fuel/TASK.md": task("name: Fuel\nproject: rocket\nassignee: ada"),
            "tasks/fuel/plan.md": "First\nthen",
            "tasks/launch/TASK.md": task("name: Launch"),
            "tasks/daily/TASK.md":
                task("name: Daily\nproject: rocket\nassignee: ada\nrecurring: true"),
        });
        files[format!("blobs/{file}")] = json!("file");
        files[format!("blobs/{picture}")] = json!("picture");
        files
    }

    fn titled<'v>(told: &'v Value, title: &str) -> &'v Value {
        let all = told["manifest"]["issues"].as_array().unwrap();
        all.iter().find(|one| one["title"] == title).unwrap()
    }

    #[tokio::test]
    async fn work_comes_back_as_it_was() {
        let server = Server::new(&[]).await;
        let first = imported(&server, &package()).await;
        let all = || json!({ "include": { "projects": true, "issues": true } });
        let told = exported(&server, &first, "export", all()).await;
        assert_eq!(told["warnings"], json!([]), "{told}");
        let second = imported(&server, &told["files"]).await;
        let again = exported(&server, &second, "export", all()).await;
        for told in [&told, &again] {
            let project = &told["manifest"]["projects"][0];
            assert_eq!(project["slug"], "rocket");
            assert_eq!(project["description"], "Goes up");
            assert_eq!(project["leadAgentSlug"], "ada");
            assert_eq!(
                project["workspaces"][0]["repoUrl"],
                "https://github.com/o/r"
            );
            assert_eq!(told["manifest"]["sidebar"]["projects"], json!(["rocket"]));

            let fuel = titled(told, "Fuel");
            assert_eq!(fuel["projectSlug"], "rocket", "{fuel}");
            assert_eq!(fuel["assigneeAgentSlug"], "ada");
            assert_eq!(
                (&fuel["status"], &fuel["priority"]),
                (&json!("done"), &json!("high"))
            );
            assert_eq!(fuel["labelNames"], json!(["bug"]));
            assert_eq!(fuel["description"], "Do it.");
            let comments = fuel["comments"].as_array().unwrap();
            assert_eq!(comments.len(), 2);
            assert_eq!(comments[0]["authorAgentSlug"], "ada");
            assert_eq!(comments[1]["authorType"], "user");
            assert_eq!(fuel["workProducts"][0]["title"], "A change");
            let file = &fuel["attachments"][0];
            assert_eq!(
                (&file["originalFilename"], &file["commentIndex"]),
                (&json!("note.txt"), &json!(1))
            );
            let path = format!("blobs/{}", file["sha256"].as_str().unwrap());
            assert_eq!(told["files"][path]["data"], "ZmlsZQ==");
            let plan = fuel["documents"][0]["path"].as_str().unwrap();
            assert_eq!(told["files"][plan], "First\nthen");
            // The picture is only in a comment.
            let picture = &told["manifest"]["embeddedAssets"][0];
            assert_eq!(picture["ownedBy"], json!(["tasks"]), "{picture}");
            let shown = comments[1]["body"].as_str().unwrap();
            assert!(shown.contains(picture["assetId"].as_str().unwrap()));

            let launch = titled(told, "Launch");
            assert_eq!(launch["parentSlug"], fuel["slug"]);
            assert_eq!(launch["blockedBy"], json!([fuel["slug"]]));
            let daily = titled(told, "Daily");
            assert_eq!(daily["recurring"], true);
            assert_eq!(
                daily["routine"]["triggers"][0]["cronExpression"],
                "0 9 * * *"
            );
            let readme = told["files"]["README.md"].as_str().unwrap();
            assert!(readme.contains("- **Rocket** — Goes up"), "{readme}");
        }
        assert_eq!(told["manifest"]["labels"], again["manifest"]["labels"]);
    }

    #[tokio::test]
    async fn only_what_somebody_may_open_is_exported() {
        let server = Server::new(&[]).await;
        let company = imported(&server, &package()).await;
        let id = Uuid::parse_str(company.as_str().unwrap()).unwrap();
        let store = &server.state.store;
        for sql in [
            "UPDATE issues SET visibility = 'private', privacy_root_issue_id = id, \
             created_by_user_id = 'somebody', assignee_agent_id = NULL WHERE title = 'Fuel'",
            "UPDATE projects SET env = '{\"API_TOKEN\":{\"type\":\"plain\",\"value\":\"hush-hush\"}}'",
            "UPDATE project_workspaces SET repo_url = 'https://me:hush-hush@github.com/o/r'",
        ] {
            sqlx::query(sql).execute(store.pool()).await.unwrap();
        }
        let whole = store.get_company(id).await.unwrap();
        let ada = store.list_agents(id).await.unwrap()[0].id;
        let agent = Actor::Agent {
            agent_id: ada,
            company_id: id,
            responsible_user_id: String::new(),
            run_id: None,
            relayed_human_user_id: None,
        };
        let asked = Asked {
            projects: true,
            issues: true,
            ..Asked::default()
        };
        // What is below a private task is as private.
        let told = export(&server.state, &agent, &whole, &asked, true).await;
        assert!(!told.unwrap().to_string().contains("Launch"));
        let apart = "UPDATE issues SET privacy_parent_issue_id = NULL WHERE title = 'Launch'";
        sqlx::query(apart).execute(store.pool()).await.unwrap();
        let told = export(&server.state, &agent, &whole, &asked, true).await;
        let told = told.unwrap();
        let text = told.to_string();
        for hidden in ["Fuel", "It is full", "hush-hush", "note.txt"] {
            assert!(!text.contains(hidden), "{hidden}: {text}");
        }
        let launch = titled(&told, "Launch");
        assert_eq!(
            (&launch["parentSlug"], &launch["blockedBy"]),
            (&Value::Null, &json!([]))
        );
        assert!(text.contains("Skipped 1 blocker relation to tasks outside"));
        let input = &told["manifest"]["envInputs"][0];
        assert_eq!(
            (&input["key"], &input["projectSlug"]),
            (&json!("API_TOKEN"), &json!("rocket"))
        );
    }

    #[tokio::test]
    async fn some_of_the_work_can_be_chosen() {
        let server = Server::new(&[]).await;
        let company = imported(&server, &package()).await;
        let titles = |told: &Value| {
            let all = told["manifest"]["issues"].as_array().unwrap().iter();
            let mut all: Vec<_> = all
                .map(|one| one["title"].as_str().unwrap().to_owned())
                .collect();
            all.sort();
            all
        };
        let count = |told: &Value| told["manifest"]["projects"].as_array().unwrap().len();
        let told = exported(
            &server,
            &company,
            "export",
            json!({ "projectIssues": ["rocket"] }),
        );
        let told = told.await;
        assert_eq!(
            (titles(&told), count(&told)),
            (vec!["Daily".to_owned(), "Fuel".to_owned()], 1)
        );
        let told = exported(
            &server,
            &company,
            "export",
            json!({ "projects": ["Rocket", "sea"] }),
        );
        let told = told.await;
        assert_eq!((titles(&told), count(&told)), (vec![], 1));
        let warnings = told["warnings"].to_string();
        assert!(warnings.contains("\\\"sea\\\" was not found"), "{warnings}");

        // One by its identifier, and then one file of it.
        let all = json!({ "include": { "issues": true } });
        let told = exported(&server, &company, "export", all).await;
        let fuel = titled(&told, "Fuel");
        let (name, path) = (fuel["identifier"].clone(), fuel["path"].clone());
        let told = exported(&server, &company, "export", json!({ "issues": [name] })).await;
        assert_eq!((titles(&told), count(&told)), (vec!["Fuel".to_owned()], 1));
        let asked = json!({
            "include": { "issues": true }, "selectedFiles": [".paperclip.yaml", path],
        });
        let told = exported(&server, &company, "export", asked).await;
        assert_eq!((titles(&told), count(&told)), (vec!["Fuel".to_owned()], 0));
        assert_eq!(titled(&told, "Fuel")["projectSlug"], Value::Null);
    }

    #[test]
    fn names_without_letters_are_not_all_the_same() {
        let one = json!({ "id": "1", "name": "月" });
        assert!(is_it(&one, "月") && !is_it(&one, "火") && is_it(&one, "1"));
    }

    #[test]
    fn a_policy_only_says_what_means_something_elsewhere() {
        let places = HashMap::from([("one".to_owned(), "main".to_owned())]);
        let policy = json!({
            "enabled": true, "defaultProjectWorkspaceId": "one",
            "workspaceStrategy": {
                "type": "git_worktree", "baseRef": "main", "worktreeParentDir": "/srv/trees",
                "provisionCommand": "make",
            },
            "workspaceRuntime": { "services": [{ "env": { "DB": "postgres://a:hush@db/x" } }] },
            "branchPolicy": { "of": { "type": "secret_ref", "secretId": "x" } },
            "cleanupPolicy": { "after": 3 },
            "authorizationPolicy": { "trustBoundary": { "mode": "root" } },
        });
        let mut warnings = Vec::new();
        let kept = without_empty(policy_of(&policy, &places, "rocket", &mut warnings));
        assert_eq!(
            kept.unwrap(),
            json!({
                "enabled": true, "defaultProjectWorkspaceKey": "main",
                "workspaceStrategy": { "type": "git_worktree", "baseRef": "main" },
                "cleanupPolicy": { "after": 3 },
                "authorizationPolicy": { "trustPreset": PRESET_LOW },
            })
        );
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].contains("workspaceRuntime"), "{warnings:?}");
    }

    #[test]
    fn a_routine_keeps_what_an_import_takes() {
        let on = |cron: &str| json!({ "kind": "schedule", "enabled": true, "cronExpression": cron, "timezone": "UTC" });
        let of = |triggers: Vec<Value>, variables: Value| json!({ "triggers": triggers, "variables": variables });
        let own = ("Daily", "Do {{what}}", "daily");
        let mut all = vec![on("0 9 * * *"); MOST_OF_ONE + 1];
        all.push(json!({ "kind": "webhook" }));
        let mut warnings = Vec::new();
        let more = rules_of(
            of(all, json!([])),
            ("Daily", "Do", "daily"),
            1000,
            &mut warnings,
        );
        let count = |more: &Value| more["triggers"].as_array().unwrap().len();
        assert_eq!(count(&more.unwrap()), MOST_OF_ONE);
        assert_eq!(warnings.len(), 2, "{warnings:?}");
        // There is no room for more in the package.
        let more = of(vec![on("0 9 * * *"); 2], json!([]));
        let more = rules_of(more, ("Daily", "Do", "daily"), 1, &mut warnings);
        assert_eq!(count(&more.unwrap()), 1);
        // Nobody would say what to do.
        let variables = json!([{ "name": "what", "type": "text", "required": true }]);
        let more = rules_of(
            of(vec![on("0 9 * * *")], variables),
            own,
            1000,
            &mut warnings,
        );
        assert_eq!(more.unwrap()["triggers"][0]["enabled"], false);
        let long = "x".repeat(100_000);
        let more = rules_of(
            of(Vec::new(), json!([])),
            (&long, "", "daily"),
            1,
            &mut warnings,
        );
        assert!(more.is_err());
    }

    #[tokio::test]
    async fn what_was_not_trusted_does_not_become_so() {
        let server = Server::new(&[]).await;
        let company = imported(&server, &package()).await;
        let store = &server.state.store;
        let low = format!("'{{\"preset\":\"{PRESET_LOW}\",\"disposition\":\"quarantined\"}}'");
        for table in [
            "issue_comments",
            "documents",
            "issue_work_products",
            "issue_attachments",
        ] {
            let sql = format!("UPDATE {table} SET source_trust = {low}");
            let sql = sqlx::query(sqlx::AssertSqlSafe(sql));
            sql.execute(store.pool()).await.unwrap();
        }
        // Two projects of one name, one of which is trusted less.
        let policy = json!({ "authorizationPolicy": { "trustPreset": PRESET_LOW } });
        sqlx::query(
            "UPDATE projects SET execution_workspace_policy = ?, target_date = '2027-01-01'",
        )
        .bind(policy.to_string())
        .execute(store.pool())
        .await
        .unwrap();
        let id = Uuid::parse_str(company.as_str().unwrap()).unwrap();
        // One of the others has the name in the package that this one has here.
        for name in ["Rocket!", "月", "Project"] {
            store.create_project(id, None, name, None).await.unwrap();
        }
        let services = json!({ "runtimeConfig": { "workspaceRuntime": { "services": [] } } });
        sqlx::query("UPDATE project_workspaces SET metadata = ?")
            .bind(services.to_string())
            .execute(store.pool())
            .await
            .unwrap();
        let all = || json!({ "include": { "projects": true, "issues": true } });
        let told = exported(&server, &company, "export", all()).await;
        let fuel = titled(&told, "Fuel");
        for part in ["comments", "documents", "workProducts", "attachments"] {
            assert_eq!(fuel[part], json!([]), "{part}");
        }
        let warnings = told["warnings"].to_string();
        assert!(
            warnings.contains("Skipped 5 comments, documents"),
            "{warnings}"
        );
        assert!(!told.to_string().contains("It is full"));

        let second = imported(&server, &told["files"]).await;
        let again = exported(&server, &second, "export", all()).await;
        let projects = again["manifest"]["projects"].as_array().unwrap();
        let names: BTreeSet<_> = projects
            .iter()
            .map(|one| one["name"].as_str().unwrap())
            .collect();
        assert_eq!(names.len(), 4, "{names:?}");
        assert!(warnings.contains("How the services of project rocket"));
        let first = projects
            .iter()
            .find(|one| one["targetDate"] == "2027-01-01")
            .unwrap();
        assert_eq!(first["executionWorkspacePolicy"], policy);
    }
}
