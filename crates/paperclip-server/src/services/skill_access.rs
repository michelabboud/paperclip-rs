//! Skill-access visibility service (Phase 35 E35-1/E35-4):
//! the Rust shape of upstream `skillAccessService`
//! (`server/src/services/skill-access.ts`, opened whole).
//! Construction is per-call with the explicit actor — no
//! AsyncLocalStorage port (E35-1). Projects-scope sources
//! become visible per bound project through the Phase-34
//! `decide()` substrate via `decide_reads` (E35-3) over
//! the batch loader (E35-2); company-scope sources are
//! always visible to a company-readable actor.
//!
//! Actor carriage pins (E35-1): `None` means NO identity
//! context (internal/trusted callers only — upstream
//! `!actor` branches: bindings unfiltered, source ids
//! unrestricted). HTTP handlers never pass `None`; they
//! pass `Some(&actor)`, and the existing
//! `require_company` gate refuses unauthenticated actors
//! before any helper here runs.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use paperclip_db::Store;
use paperclip_db::resource_visibility::ReadScope;
use serde_json::Value;
use uuid::Uuid;

use crate::AppState;
use crate::auth::{Actor, EVERYBODY};
use crate::config::Config;
use crate::error::ApiError;
use crate::routes_skills::{
    absolute_lexical, derive_repo_name_from_repo_url, managed_project_folder, managed_skills_root,
};
use crate::services::authorization::{
    DecideResource, decide_reads, http_actor, read_scope, require_read_scope,
};

/// Visibility verdict for one company (E35-4): the Rust
/// reduction of upstream `visibleSourceIds`
/// (`null` unrestricted sentinel vs `[]` deny-all).
#[derive(Debug, Clone, PartialEq)]
pub enum SkillVisibility {
    /// No actor: every skill row is visible.
    Unrestricted,
    /// Actor cannot read the company: nothing is visible.
    DenyAll,
    /// Visible `access_source_id`s (company-scope ids are
    /// in the set by construction; projects-scope ids only
    /// via a readable bound project). NULL-source skills
    /// are visible in this arm too (see `skill_visible`).
    VisibleIds(HashSet<Uuid>),
}

/// Company visibility for skill sources, using the same scope and
/// membership check as the HTTP company gate.
pub fn can_read_company(actor: &Actor, company_id: Uuid) -> bool {
    actor.can_access_company(company_id)
}

/// Principal derivation mirroring the adopt handler
/// (E34-17): board ⇒ `("user", user_id, None)`; agent ⇒
/// `("agent", agent_id, trimmed non-empty responsible)`.
/// `Actor::None` yields no principal: callers short-circuit
/// before the loader.
fn principal(actor: &Actor) -> Option<(&'static str, String, Option<String>)> {
    match actor {
        Actor::Board { user_id, .. } => Some(("user", user_id.to_string(), None)),
        Actor::Agent {
            agent_id,
            responsible_user_id,
            ..
        } => {
            let trimmed = responsible_user_id.trim();
            // Run-identity step 1 (D1): `"unknown"` is not a person.
            let nobody = ["", "unknown", EVERYBODY].contains(&trimmed);
            let responsible = (!nobody).then(|| trimmed.to_owned());
            Some(("agent", agent_id.to_string(), responsible))
        }
        Actor::None => None,
    }
}

/// Readable subset of `project_ids` for `actor` (E35-4):
/// dedup (stable order), ONE batch loader call, then
/// `decide_reads`. Denied ids are simply absent from the
/// result (upstream returns filtered bindings,
/// `skill-access.ts:33`); no error carrier.
pub async fn readable_project_ids(
    store: &Store,
    actor: &Actor,
    company_id: Uuid,
    project_ids: &[Uuid],
) -> Result<HashSet<Uuid>, paperclip_db::StoreError> {
    let mut seen: HashSet<Uuid> = HashSet::new();
    let mut distinct: Vec<Uuid> = Vec::with_capacity(project_ids.len());
    for project_id in project_ids {
        if seen.insert(*project_id) {
            distinct.push(*project_id);
        }
    }
    if distinct.is_empty() {
        return Ok(HashSet::new());
    }
    if let Actor::Agent {
        responsible_user_id,
        ..
    } = actor
        && responsible_user_id == EVERYBODY
    {
        let (ids, scope) = (distinct.into_iter().collect(), read_scope(actor));
        let Some(scope) = scope else {
            return Ok(HashSet::new());
        };
        let readable = store.readable_project_ids(company_id, &scope, &ids).await?;
        return Ok(readable.into_iter().collect());
    }
    let Some((principal_type, principal_id, responsible)) = principal(actor) else {
        return Ok(HashSet::new());
    };
    let loaded = store
        .load_authorization_inputs_for_projects(
            company_id,
            principal_type,
            &principal_id,
            responsible.as_deref(),
            &distinct,
        )
        .await?;
    let resources: Vec<DecideResource> = loaded
        .iter()
        .map(|(project_id, _)| DecideResource::Project {
            company_id,
            project_id: Some(*project_id),
        })
        .collect();
    let inputs: Vec<_> = loaded.into_iter().map(|(_, inputs)| inputs).collect();
    let decide_actor = http_actor(actor);
    let decisions = decide_reads(&decide_actor, &resources, &inputs);
    let mut readable = HashSet::new();
    for (resource, decision) in resources.iter().zip(decisions.iter()) {
        if decision.allowed
            && let DecideResource::Project {
                project_id: Some(project_id),
                ..
            } = resource
        {
            readable.insert(*project_id);
        }
    }
    Ok(readable)
}

/// Visible source ids (E35-4): `None` = unrestricted (no
/// actor sentinel); `Some(set)` otherwise —
/// `!can_read_company` ⇒ `Some(empty)` (the upstream `[]`
/// deny-all arm, NOT the unrestricted sentinel); else
/// company-scope source ids UNION source ids bound to a
/// readable project (`projectIds` filter,
/// `skill-access.ts:24-42`). ALL company source rows feed
/// the company arm (no removed filter, upstream `:35-42`).
pub async fn visible_source_ids(
    store: &Store,
    actor: Option<&Actor>,
    company_id: Uuid,
) -> Result<Option<HashSet<Uuid>>, paperclip_db::StoreError> {
    let Some(actor) = actor else {
        return Ok(None);
    };
    if !can_read_company(actor, company_id) {
        return Ok(Some(HashSet::new()));
    }
    let sources = store.list_company_skill_sources(company_id).await?;
    let mut ids: HashSet<Uuid> = sources
        .iter()
        .filter(|source| source.access_scope == "company")
        .map(|source| source.id)
        .collect();
    let bindings = store
        .list_project_skill_bindings_for_access(company_id, None)
        .await?;
    if !bindings.is_empty() {
        let bound_projects: Vec<Uuid> = bindings.iter().map(|row| row.project_id).collect();
        let readable = readable_project_ids(store, actor, company_id, &bound_projects).await?;
        for binding in &bindings {
            if readable.contains(&binding.project_id) {
                ids.insert(binding.source_id);
            }
        }
    }
    Ok(Some(ids))
}

/// Company visibility verdict (E35-4): no actor ⇒
/// `Unrestricted`; `!can_read_company` ⇒ `DenyAll`; else
/// `VisibleIds(visible_source_ids)`.
pub async fn skill_visibility(
    store: &Store,
    actor: Option<&Actor>,
    company_id: Uuid,
) -> Result<SkillVisibility, paperclip_db::StoreError> {
    let Some(actor) = actor else {
        return Ok(SkillVisibility::Unrestricted);
    };
    if !can_read_company(actor, company_id) {
        return Ok(SkillVisibility::DenyAll);
    }
    match visible_source_ids(store, Some(actor), company_id).await? {
        Some(ids) => Ok(SkillVisibility::VisibleIds(ids)),
        // Unreachable: `Some(actor)` never yields the
        // unrestricted sentinel.
        None => Ok(SkillVisibility::Unrestricted),
    }
}

/// One skill row visible under `visibility` (E35-4,
/// upstream `condition` arm `skill-access.ts:43-48`):
/// `Unrestricted` ⇒ visible; `DenyAll` ⇒ hidden (NULL rows
/// included); `VisibleIds` ⇒ row's `accessSourceId` NULL
/// or absent is visible, a parseable id must be in the
/// set, and anything else — including the empty string
/// the Phase-27 gate tests stamp as a restricted-row
/// fake — reads as a never-matching id and is hidden
/// (upstream `isNull` only; `''` is NOT null).
pub fn skill_visible(visibility: &SkillVisibility, skill: &Value) -> bool {
    match visibility {
        SkillVisibility::Unrestricted => true,
        SkillVisibility::DenyAll => false,
        SkillVisibility::VisibleIds(ids) => match skill.get("accessSourceId") {
            None | Some(Value::Null) => true,
            Some(Value::String(text)) => Uuid::parse_str(text).is_ok_and(|id| ids.contains(&id)),
            Some(_) => false,
        },
    }
}

/// Filter skill rows to the visible subset, order kept.
pub fn filter_visible_skills(rows: Vec<Value>, visibility: &SkillVisibility) -> Vec<Value> {
    rows.into_iter()
        .filter(|row| skill_visible(visibility, row))
        .collect()
}

/// What a scanned skill's metadata says about the project it came from.
const PROJECT_SOURCE_KEYS: [&str; 5] = [
    "projectId",
    "projectName",
    "workspaceId",
    "workspaceName",
    "workspaceCwd",
];

/// Where a company's projects lie on this machine, split by whether the
/// caller may read them.
pub struct ProjectFolders {
    readable: Vec<PathBuf>,
    hidden: Vec<PathBuf>,
}

/// A path as written and, when it exists, with its links resolved.
fn path_forms(path: &Path) -> Vec<PathBuf> {
    let written = absolute_lexical(&path.to_string_lossy());
    let resolved = std::fs::canonicalize(&written).ok();
    let mut forms = vec![written];
    forms.extend(resolved.filter(|path| *path != forms[0]));
    forms
}

/// How deep the innermost of `roots` around `path` lies.
fn innermost(roots: &[PathBuf], path: &Path) -> Option<usize> {
    let around = roots.iter().filter(|root| path.starts_with(root));
    around.map(|root| root.components().count()).max()
}

impl ProjectFolders {
    /// The company's own skills folder counts as readable.
    pub async fn load(
        store: &Store,
        config: &Config,
        actor: &Actor,
        company_id: Uuid,
    ) -> Result<Self, ApiError> {
        let workspaces = store.list_project_workspace_roots(company_id).await?;
        let projects = store.list_projects(company_id).await?;
        let scope = require_read_scope(actor)?;
        let may_read = store.all_readable_project_ids(company_id, &scope).await?;
        let mut folders = Self {
            readable: path_forms(&managed_skills_root(config, company_id)),
            hidden: Vec::new(),
        };
        let mut add = |project: Uuid, path: &Path| {
            let roots = if may_read.contains(&project) {
                &mut folders.readable
            } else {
                &mut folders.hidden
            };
            roots.extend(path_forms(path));
        };
        for row in &workspaces {
            if let Some(cwd) = row.cwd.as_deref().filter(|cwd| !cwd.trim().is_empty()) {
                add(row.project_id, Path::new(cwd));
            }
        }
        for project in &projects {
            // Rows arrive ordered primary-first per project
            // (E25-6 SQL), so the first row is the primary
            // workspace (`pickPrimaryWorkspace`, `projects.ts:320-328`).
            let primary = workspaces.iter().find(|row| row.project_id == project.id);
            let repo =
                primary.and_then(|row| derive_repo_name_from_repo_url(row.repo_url.as_deref()));
            let folder = managed_project_folder(config, company_id, project.id, repo.as_deref());
            add(project.id, &folder);
        }
        Ok(folders)
    }

    /// Whether `path` belongs to a project the caller may not read. The
    /// innermost folder decides: a private project may lie inside the
    /// folder of an open one, and two projects may share a folder.
    pub fn hides(&self, path: &Path) -> bool {
        path_forms(path)
            .iter()
            .any(|path| innermost(&self.hidden, path) > innermost(&self.readable, path))
    }

    /// Whether `path` lies in a folder the caller may read.
    pub fn shows(&self, path: &Path) -> bool {
        !self.hides(path)
            && path_forms(path)
                .iter()
                .any(|path| innermost(&self.readable, path).is_some())
    }
}

fn row_uuid(row: &Value, key: &str) -> Option<Uuid> {
    Uuid::parse_str(row.get(key)?.as_str()?).ok()
}

/// Skill folders of projects the caller may not read, and those inside
/// them. A scan names the folder after its project.
pub async fn hidden_project_folders(
    store: &Store,
    actor: &Actor,
    company_id: Uuid,
) -> Result<HashSet<Uuid>, ApiError> {
    let scope = require_read_scope(actor)?;
    // An administrator reads every project, and keeps the folders of
    // those that are gone.
    if matches!(scope, ReadScope::Admin(_)) {
        return Ok(HashSet::new());
    }
    let folders = store.list_folders(company_id, "skill").await?.folders;
    let readable = store.all_readable_project_ids(company_id, &scope).await?;
    let mut hidden: HashSet<Uuid> = folders
        .iter()
        .filter(|item| {
            let key = item.folder.system_key.as_deref();
            key.and_then(|key| key.strip_prefix("project:"))
                .is_some_and(|id| !Uuid::parse_str(id).is_ok_and(|id| readable.contains(&id)))
        })
        .map(|item| item.folder.id)
        .collect();
    loop {
        let before = hidden.len();
        for item in &folders {
            let parent = item.folder.parent_id;
            if parent.is_some_and(|id| hidden.contains(&id)) {
                hidden.insert(item.folder.id);
            }
        }
        if hidden.len() == before {
            return Ok(hidden);
        }
    }
}

/// Skills are the company's, but the project one was scanned or imported
/// from is named only to whoever may read it: not in its metadata, its
/// source path or its folder. An imported path that lies in no known
/// folder any more is left out too. For answers only; the stored row
/// keeps them.
pub async fn hide_private_projects(
    state: &AppState,
    actor: &Actor,
    company_id: Uuid,
    skills: &mut [Value],
) -> Result<(), ApiError> {
    let scope = require_read_scope(actor)?;
    if matches!(scope, ReadScope::Admin(_)) {
        return Ok(());
    }
    let store = &state.store;
    let readable = store.all_readable_project_ids(company_id, &scope).await?;
    let folders = hidden_project_folders(store, actor, company_id).await?;
    let on_disk = ProjectFolders::load(store, &state.config, actor, company_id).await?;
    for skill in skills {
        let hidden = skill["metadata"]["projectId"].is_string()
            && !row_uuid(&skill["metadata"], "projectId").is_some_and(|id| readable.contains(&id));
        if hidden && let Some(metadata) = skill["metadata"].as_object_mut() {
            for key in PROJECT_SOURCE_KEYS {
                metadata.remove(key);
            }
        }
        let local = skill["sourceLocator"]
            .as_str()
            .map(Path::new)
            .filter(|path| path.is_absolute());
        let hidden_path = local.is_some_and(|path| {
            on_disk.hides(path)
                || (skill["metadata"]["sourceKind"] == "local_path" && !on_disk.shows(path))
        });
        if hidden || hidden_path {
            skill["sourceLocator"] = Value::Null;
        }
        if row_uuid(skill, "folderId").is_some_and(|id| folders.contains(&id)) {
            skill["folderId"] = Value::Null;
            skill["folderPath"] = Value::Null;
        }
    }
    Ok(())
}

/// [`hide_private_projects`] for one skill.
pub async fn shown_skill(
    state: &AppState,
    actor: &Actor,
    company_id: Uuid,
    mut skill: Value,
) -> Result<Value, ApiError> {
    if skill.is_object() {
        hide_private_projects(state, actor, company_id, std::slice::from_mut(&mut skill)).await?;
    }
    Ok(skill)
}

/// Upstream `assertSkill` (`skill-access.ts:49-53`): an
/// invisible skill answers the verbatim 404
/// `Skill not found` (no period) — indistinguishable from
/// an absent row.
pub async fn assert_skill_visible(
    store: &Store,
    actor: Option<&Actor>,
    company_id: Uuid,
    skill: &Value,
) -> Result<(), ApiError> {
    let visibility = skill_visibility(store, actor, company_id)
        .await
        .map_err(ApiError::from)?;
    if skill_visible(&visibility, skill) {
        Ok(())
    } else {
        Err(ApiError::not_found("Skill not found"))
    }
}

/// Upstream `assertSource` (`skill-access.ts:54-57`):
/// unrestricted (no actor) ⇒ pass; else the id must be in
/// the visible set (company-scope ids are in by
/// construction), else the verbatim 404
/// `Skill source not found` (no period — distinct from
/// the DB op's period message, E35-6.2).
pub async fn assert_source_visible(
    store: &Store,
    actor: Option<&Actor>,
    company_id: Uuid,
    source_id: Uuid,
) -> Result<(), ApiError> {
    match visible_source_ids(store, actor, company_id)
        .await
        .map_err(ApiError::from)?
    {
        None => Ok(()),
        Some(ids) if ids.contains(&source_id) => Ok(()),
        Some(_) => Err(ApiError::not_found("Skill source not found")),
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::auth::BoardSource;

    fn board(
        source: BoardSource,
        company_scope: Option<Uuid>,
        instance_admin: bool,
        memberships: Vec<Uuid>,
    ) -> Actor {
        Actor::Board {
            user_id: Uuid::new_v4(),
            source,
            company_scope,
            instance_admin,
            memberships,
            read_only_companies: Vec::new(),
            read_only: false,
            restricted_key: false,
        }
    }

    #[test]
    fn can_read_company_matrix() {
        let company = Uuid::new_v4();
        let other = Uuid::new_v4();
        assert!(!can_read_company(&Actor::None, company));
        let agent = Actor::Agent {
            agent_id: Uuid::new_v4(),
            company_id: company,
            responsible_user_id: String::new(),
            run_id: None,
            relayed_human_user_id: None,
        };
        assert!(can_read_company(&agent, company));
        assert!(!can_read_company(&agent, other));
        // Local implicit and instance admin reach any company.
        assert!(can_read_company(
            &board(BoardSource::LocalImplicit, None, true, vec![]),
            other
        ));
        assert!(can_read_company(
            &board(BoardSource::Session, None, true, vec![]),
            other
        ));
        // The key's scope narrows the owner's memberships.
        let scoped = board(BoardSource::BoardKey, Some(company), false, vec![company]);
        assert!(can_read_company(&scoped, company));
        assert!(!can_read_company(&scoped, other));
        let suspended = board(BoardSource::BoardKey, Some(company), false, vec![]);
        assert!(!can_read_company(&suspended, company));
        // Session board: membership list governs.
        let member = board(BoardSource::Session, None, false, vec![company]);
        assert!(can_read_company(&member, company));
        assert!(!can_read_company(&member, other));
        let non_member = board(BoardSource::Session, None, false, vec![other]);
        assert!(!can_read_company(&non_member, company));
        // An unscoped board key follows the owner's memberships.
        let unscoped = board(BoardSource::BoardKey, None, false, vec![company]);
        assert!(can_read_company(&unscoped, company));
        assert!(!can_read_company(&unscoped, other));
        assert!(!can_read_company(
            &board(BoardSource::BoardKey, None, false, vec![]),
            other
        ));
        assert!(!can_read_company(
            &board(BoardSource::Session, None, false, vec![]),
            company
        ));
    }

    #[test]
    fn skill_visible_predicate_matrix() {
        let company_source = Uuid::new_v4();
        let project_source = Uuid::new_v4();
        let ids: HashSet<Uuid> = [company_source].into_iter().collect();
        let visible = SkillVisibility::VisibleIds(ids);
        let row = |value: Value| json!({ "accessSourceId": value });
        // NULL and absent are the unrestricted-null arm.
        assert!(skill_visible(&visible, &row(Value::Null)));
        assert!(skill_visible(&visible, &json!({})));
        // Company id in the set is visible.
        assert!(skill_visible(
            &visible,
            &row(json!(company_source.to_string()))
        ));
        // Projects id without a readable binding is hidden.
        assert!(!skill_visible(
            &visible,
            &row(json!(project_source.to_string()))
        ));
        // Empty string is NOT null upstream: hidden.
        assert!(!skill_visible(&visible, &row(json!(""))));
        // Unparseable and non-string ids are hidden.
        assert!(!skill_visible(&visible, &row(json!("nope"))));
        assert!(!skill_visible(&visible, &row(json!(7))));
        // Unrestricted shows everything; DenyAll hides all,
        // NULL-source rows included.
        assert!(skill_visible(
            &SkillVisibility::Unrestricted,
            &row(json!(""))
        ));
        assert!(!skill_visible(&SkillVisibility::DenyAll, &row(Value::Null)));
        assert!(!skill_visible(
            &SkillVisibility::DenyAll,
            &row(json!(company_source.to_string()))
        ));
    }
}
