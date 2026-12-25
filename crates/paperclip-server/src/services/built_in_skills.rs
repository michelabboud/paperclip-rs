//! The skills that come with Paperclip, which every company has (P17 c; TS
//! `ensureBundledSkills` in `services/company-skills.ts`). They tell agents how
//! to work with this server, so a company always has those of the server it
//! runs on: nobody changes them, and another text comes as a new version.

use std::sync::LazyLock;
use std::time::Duration;

use paperclip_db::StoreError;
use paperclip_domain::{AgentRole, CompanyStatus};
use serde_json::{Value, json};
use tokio::sync::Notify;
use tokio::time::MissedTickBehavior;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::skill_scan::{
    InventoryFile, classify_inventory_kind, parse_frontmatter, skill_snapshot_hash, snapshot_file,
};
use crate::AppState;
use crate::error::ApiError;

/// What the keys of these begin with, and of no others.
pub(crate) const PREFIX: &str = "paperclipai/paperclip/";
const SOURCE: &str = "paperclip_bundled";
const FOLDER: &str = "Paperclip Core";
/// For companies that somebody else made, as another server on this database.
const INTERVAL: Duration = Duration::from_secs(5 * 60);
/// A company was made.
static MADE: Notify = Notify::const_new();

/// What the instructions of a leading agent speak of (TS
/// `PAPERCLIP_CORE_SKILL_KEYS`).
const CORE: [&str; 5] = [
    "paperclipai/paperclip/paperclip",
    "paperclipai/paperclip/paperclip-board",
    "paperclipai/paperclip/paperclip-converting-plans-to-tasks",
    "paperclipai/paperclip/paperclip-create-agent",
    "paperclipai/paperclip/para-memory-files",
];
/// How the first agent goes about the first task.
const FIRST_TASK: &str = "paperclipai/paperclip/first-task";

type Files = &'static [(&'static str, &'static str)];

macro_rules! files {
    ($skill:literal, $($path:literal),+ $(,)?) => {
        &[$((
            $path,
            include_str!(concat!("../../assets/built-in-skills/", $skill, "/", $path)),
        )),+]
    };
}

const TEXTS: &[(&str, Files)] = &[
    ("complain", files!["complain", "SKILL.md", "LICENSE"]),
    ("first-task", files!["first-task", "SKILL.md"]),
    (
        "paperclip",
        files![
            "paperclip",
            "SKILL.md",
            "references/api-reference.md",
            "references/artifacts.md",
            "references/cases.md",
            "references/company-skills.md",
            "references/issue-documents.md",
            "references/issue-workspaces.md",
            "references/routines.md",
            "references/run-diagnostics.md",
            "references/workflows.md",
            "scripts/paperclip-issue-update.sh",
            "scripts/paperclip-upload-artifact.sh",
            "scripts/submit-agent-commentary.mjs"
        ],
    ),
    ("paperclip-board", files!["paperclip-board", "SKILL.md"]),
    (
        "paperclip-converting-plans-to-tasks",
        files!["paperclip-converting-plans-to-tasks", "SKILL.md"],
    ),
    (
        "paperclip-create-agent",
        files![
            "paperclip-create-agent",
            "SKILL.md",
            "references/agent-instruction-templates.md",
            "references/agents/coder.md",
            "references/agents/qa.md",
            "references/agents/securityengineer.md",
            "references/agents/uxdesigner.md",
            "references/api-reference.md",
            "references/baseline-role-guide.md",
            "references/draft-review-checklist.md"
        ],
    ),
    ("paperclip-lite", files!["paperclip-lite", "SKILL.md"]),
    (
        "para-memory-files",
        files!["para-memory-files", "SKILL.md", "references/schemas.md"],
    ),
    (
        "suggestion-box",
        files!["suggestion-box", "SKILL.md", "LICENSE"],
    ),
];

struct BuiltIn {
    key: String,
    slug: &'static str,
    name: String,
    description: String,
    markdown: &'static str,
    files: Vec<InventoryFile>,
    hash: String,
}

static ALL: LazyLock<Vec<BuiltIn>> = LazyLock::new(|| TEXTS.iter().map(built_in).collect());

fn built_in((slug, texts): &(&'static str, Files)) -> BuiltIn {
    let files: Vec<_> = texts
        .iter()
        .map(|(path, text)| {
            let can_run = path.starts_with("scripts/");
            snapshot_file(
                path,
                &classify_inventory_kind(path),
                text.as_bytes(),
                can_run,
            )
        })
        .collect();
    let markdown = texts.iter().find(|(path, _)| *path == "SKILL.md");
    let markdown = markdown.map(|(_, text)| *text).unwrap_or_default();
    let mut said = parse_frontmatter(markdown);
    BuiltIn {
        key: format!("{PREFIX}{slug}"),
        slug,
        name: said.remove("name").unwrap_or_else(|| (*slug).to_owned()),
        description: said.remove("description").unwrap_or_default(),
        markdown,
        hash: skill_snapshot_hash(&files),
        files,
    }
}

/// The skills an agent begins with because of what it is.
pub(crate) fn of_role(role: &AgentRole, is_first: bool) -> Vec<&'static str> {
    let mut keys = match is_first || *role == AgentRole::Ceo {
        true => CORE.to_vec(),
        false => vec![],
    };
    if is_first {
        keys.push(FIRST_TASK);
    }
    keys
}

/// The key and the short name of each one.
pub(crate) fn names() -> impl Iterator<Item = (&'static str, &'static str)> {
    ALL.iter().map(|skill| (skill.key.as_str(), skill.slug))
}

/// The short name of each one, and what it is for.
pub(crate) fn described() -> impl Iterator<Item = (&'static str, &'static str)> {
    ALL.iter()
        .map(|skill| (skill.slug, skill.description.as_str()))
}

/// The text of the one with this short name.
pub(crate) fn text_of(slug: &str) -> Option<&'static str> {
    let skill = ALL.iter().find(|skill| skill.slug == slug)?;
    Some(skill.markdown)
}

pub(crate) fn is_built_in(skill: &Value) -> bool {
    skill["metadata"]["sourceKind"] == SOURCE
}

/// Refuse to change a skill that comes with Paperclip.
pub(crate) fn refuse_built_in(skill: &Value) -> Result<(), ApiError> {
    if !is_built_in(skill) {
        return Ok(());
    }
    Err(ApiError::validation(
        "Skills that come with Paperclip are read-only. Fork this one to change it.",
    ))
}

/// Have the job look at once whether a company needs them.
pub(crate) fn company_made() {
    MADE.notify_one();
}

/// Give each company what it does not have yet.
pub async fn watch(state: AppState, shutdown: CancellationToken) {
    let mut tick = tokio::time::interval(INTERVAL);
    tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            () = shutdown.cancelled() => return,
            _ = tick.tick() => {}
            () = MADE.notified() => {}
        }
        let companies = match state.store.list_companies().await {
            Ok(companies) => companies,
            Err(err) => {
                tracing::error!(%err, "could not look which companies lack skills");
                continue;
            }
        };
        for company in companies {
            if shutdown.is_cancelled() {
                return;
            }
            if company.status == CompanyStatus::Archived {
                continue;
            }
            if let Err(err) = give(&state, company.id).await {
                tracing::error!(?err, company = %company.id, "could not give a company its skills");
            }
        }
    }
}

/// Whether a company has a skill as it is here, and runs can use it.
async fn is_current(
    state: &AppState,
    company: Uuid,
    had: &Value,
    skill: &BuiltIn,
) -> Result<bool, ApiError> {
    let id = |value: &Value| value.as_str().and_then(|id| id.parse::<Uuid>().ok());
    let is_same = is_built_in(had)
        && had["metadata"]["contentHash"] == skill.hash
        && had["name"] == skill.name
        && had["description"] == skill.description
        && had["markdown"] == skill.markdown;
    let (true, Some(own), Some(version)) = (is_same, id(&had["id"]), id(&had["currentVersionId"]))
    else {
        return Ok(false);
    };
    match state.store.get_skill_version(company, own, version).await {
        Ok(_) => Ok(true),
        Err(StoreError::NotFound(_)) => Ok(false),
        Err(err) => Err(err.into()),
    }
}

/// Bring the skills of a company up to those of this server. How many came.
pub(crate) async fn give(state: &AppState, company: Uuid) -> Result<usize, ApiError> {
    let store = &state.store;
    let mut came = 0;
    for skill in ALL.iter() {
        let had = store.get_company_skill_by_key(company, &skill.key).await?;
        if let Some(had) = &had
            && is_current(state, company, had, skill).await?
        {
            continue;
        }
        let folder = store
            .ensure_bundled_skill_category_folder(company, FOLDER)
            .await
            .map_err(|err| ApiError::internal(format!("folder of skills: {err:?}")))?;
        let files = skill.files.iter().map(|file| {
            json!({
                "path": file.path,
                "kind": file.kind,
                "content": file.content,
                "executable": file.executable,
            })
        });
        let scope = had.as_ref().and_then(|had| had["sharingScope"].as_str());
        let categories = had.as_ref().map(|had| had["categories"].clone());
        let next = json!({
            "key": skill.key,
            "slug": skill.slug,
            "name": skill.name,
            "description": skill.description,
            "markdown": skill.markdown,
            "categories": categories.unwrap_or_else(|| json!([])),
            "sharingScope": scope.unwrap_or("company"),
            "folderId": folder.id,
            "sourceType": "local_path",
            "metadata": {
                "sourceKind": SOURCE,
                "skillKey": skill.key,
                "contentHash": skill.hash,
            },
            "fileInventory": files.collect::<Vec<_>>(),
            "label": if had.is_some() { "Update of Paperclip" } else { "Initial version" },
        });
        store.install_catalog_company_skill(company, &next).await?;
        came += 1;
    }
    Ok(came)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::path::Path;

    use super::*;
    use crate::routes_summary_slots::tests::World;

    fn files_below(folder: &Path, found: &mut BTreeSet<String>, root: &Path) {
        for entry in std::fs::read_dir(folder).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                files_below(&path, found, root);
            } else {
                let path = path.strip_prefix(root).unwrap();
                found.insert(path.to_string_lossy().into_owned());
            }
        }
    }

    #[test]
    fn each_file_that_was_copied_is_part_of_a_skill() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("assets/built-in-skills");
        let mut there = BTreeSet::new();
        files_below(&root, &mut there, &root);
        for about in ["LICENSE", "NOTICE.md"] {
            assert!(there.remove(about), "{about}");
        }
        let named = ALL.iter().flat_map(|skill| {
            let files = skill.files.iter();
            files.map(|file| format!("{}/{}", skill.slug, file.path))
        });
        assert_eq!(named.collect::<BTreeSet<_>>(), there);
        for skill in ALL.iter() {
            assert_eq!(skill.name, skill.slug);
            assert!(skill.description.len() > 40, "{}", skill.description);
        }
        let known: Vec<_> = ALL.iter().map(|skill| skill.key.as_str()).collect();
        for key in of_role(&AgentRole::General, true) {
            assert!(known.contains(&key), "{key}");
        }
    }

    #[tokio::test]
    async fn a_company_has_the_skills_of_its_server() {
        let w = World::new().await;
        let store = &w.state.store;
        assert_eq!(give(&w.state, w.company).await.unwrap(), ALL.len());
        assert_eq!(give(&w.state, w.company).await.unwrap(), 0);
        let key = CORE[0];
        let had = store.get_company_skill_by_key(w.company, key).await;
        let had = had.unwrap().unwrap();
        assert!(is_built_in(&had));
        assert!(had["folderId"].is_string());

        // What an older server left, or somebody else under its name.
        w.run(
            "UPDATE company_skills SET markdown = 'Old', source_metadata_json = '{}' \
             WHERE key = ?",
            &[key],
        )
        .await;
        assert_eq!(give(&w.state, w.company).await.unwrap(), 1);
        let now = store.get_company_skill_by_key(w.company, key).await;
        let now = now.unwrap().unwrap();
        assert_eq!(now["id"], had["id"]);
        assert_eq!(now["markdown"], had["markdown"]);
        assert_ne!(now["currentVersionId"], had["currentVersionId"]);
        let id = now["id"].as_str().unwrap().parse().unwrap();
        let versions = store.list_skill_versions(w.company, id).await.unwrap();
        assert_eq!(versions.len(), 2);
        let version = now["currentVersionId"].as_str().unwrap().parse().unwrap();
        let version = store.get_skill_version(w.company, id, version).await;
        let files = version.unwrap()["fileInventory"].clone();
        let script = files.as_array().unwrap().iter();
        let script = script.filter(|file| file["executable"] == true).count();
        assert_eq!(script, 3);

        // Only what it says about itself, or a version of another skill.
        w.run(
            "UPDATE company_skills SET description = 'Say yes.' WHERE key = ?",
            &[key],
        )
        .await;
        assert_eq!(give(&w.state, w.company).await.unwrap(), 1);
        let forked = store
            .fork_skill_db_only(w.company, id, "Mine", "mine")
            .await;
        let forked = forked.unwrap();
        assert!(!is_built_in(&forked));
        assert_eq!(give(&w.state, w.company).await.unwrap(), 0);
        w.run(
            "UPDATE company_skills SET current_version_id = ? WHERE key = ?",
            &[forked["currentVersionId"].as_str().unwrap(), key],
        )
        .await;
        assert_eq!(give(&w.state, w.company).await.unwrap(), 1);
        assert_eq!(give(&w.state, w.company).await.unwrap(), 0);
    }
}
