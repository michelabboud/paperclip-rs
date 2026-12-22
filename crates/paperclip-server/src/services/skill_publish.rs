//! Phase 38 DL-B publish service glue (contract
//! `docs/plans/2026-12-09-phase38-contract.md` sections 3-5):
//! maps a completed scan (`ScannedSkillSource`) plus prev
//! entries (pre-read via `list_skill_source_entries`) to the
//! db-native `PublishSkillSourceScanInput` — selections,
//! hashes, keys/slugs, metadata overlays, trust, markdown,
//! serialized inventory/inspection, warnings — and calls the
//! ONE tx db op `publish_skill_source_scan`. No policy lives
//! in the db op; no SQL lives here. Storage-disabled inline
//! scope only (contract section 8): callers are DL-C.

use std::collections::{HashMap, HashSet};

use axum::http::StatusCode;
use paperclip_db::{
    PublishActor, PublishCandidateInput, PublishSkillSourceScanInput, PublishSourceStamp,
    PublishSourceTarget, SKILL_SOURCE_BINDING_CHANGED, Store, StoreError,
};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::auth::{Actor, sha256_hex};
use crate::error::ApiError;
use crate::services::skill_scan::{
    InspectionFile, InventoryFile, PackageMode, RepositoryPackage, ScanError, ScannedSkillSource,
    SkillPackageInspection, posix_dirname, skill_snapshot_hash,
};

/// Error taxonomy (contract section 3): db `InvalidData`
/// on `selectedPaths`/`repositoryPackage` maps to
/// `Unprocessable`; `Conflict`/`NotFound` pass through;
/// every other `StoreError` becomes `Store(String)`
/// (DL-C maps these to HTTP).
#[derive(Debug)]
pub enum PublishServiceError {
    Unprocessable(String),
    Conflict(String),
    BindingClaimLost,
    NotFound(String),
    Store(String),
}

impl std::fmt::Display for PublishServiceError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PublishServiceError::Unprocessable(m)
            | PublishServiceError::Conflict(m)
            | PublishServiceError::NotFound(m)
            | PublishServiceError::Store(m) => write!(f, "{m}"),
            PublishServiceError::BindingClaimLost => f.write_str(SKILL_SOURCE_BINDING_CHANGED),
        }
    }
}

impl std::error::Error for PublishServiceError {}

fn map_store_error(error: StoreError) -> PublishServiceError {
    match error {
        // E39-4 (DL-B must-fix): the db caps on candidates/
        // markdown/fileInventory (and the pre-existing
        // selectedPaths/repositoryPackage/candidate arms)
        // answer 422, not the generic 500 `ApiError` gives
        // every other `InvalidData`.
        StoreError::InvalidData(what, msg)
            if matches!(
                what.as_str(),
                "selectedPaths"
                    | "repositoryPackage"
                    | "candidates"
                    | "markdown"
                    | "fileInventory"
                    | "candidate"
            ) =>
        {
            PublishServiceError::Unprocessable(msg)
        }
        StoreError::Conflict(msg) if msg == SKILL_SOURCE_BINDING_CHANGED => {
            PublishServiceError::BindingClaimLost
        }
        StoreError::Conflict(msg) => PublishServiceError::Conflict(msg),
        StoreError::NotFound(msg) => PublishServiceError::NotFound(msg),
        other => PublishServiceError::Store(other.to_string()),
    }
}

/// HTTP mapping (E39-3): `Store` answers the generic 500
/// body (`error.rs` keeps the detail in logs only).
impl From<PublishServiceError> for ApiError {
    fn from(err: PublishServiceError) -> Self {
        match err {
            PublishServiceError::Unprocessable(msg) => ApiError::validation(msg),
            PublishServiceError::Conflict(msg) => ApiError::conflict(msg),
            PublishServiceError::BindingClaimLost => {
                ApiError::conflict(SKILL_SOURCE_BINDING_CHANGED)
            }
            PublishServiceError::NotFound(msg) => ApiError::not_found(msg),
            PublishServiceError::Store(msg) => ApiError::internal(msg),
        }
    }
}

/// HTTP mapping for scan failures shared by the create and import routes.
/// Keep reader diagnostics out of both client responses and internal logs.
pub fn scan_api_error(err: ScanError) -> ApiError {
    match err {
        ScanError::Unprocessable(msg) => ApiError::validation(msg),
        ScanError::RepositoryPackageExceeds(msg) => ApiError::validation(msg),
        ScanError::TooManyRequests {
            msg,
            code,
            retry_after_seconds,
        } => ApiError::Detailed {
            status: StatusCode::TOO_MANY_REQUESTS,
            message: msg,
            code,
            details: json!({"retryAfterSeconds": retry_after_seconds}),
        },
        ScanError::Http {
            status,
            code,
            message,
            retry_after_ms,
        } => {
            let mut details = json!({"status": status});
            if let Some(ms) = retry_after_ms {
                details["retryAfterMs"] = json!(ms);
            }
            ApiError::Detailed {
                status: StatusCode::UNPROCESSABLE_ENTITY,
                message,
                code,
                details,
            }
        }
        ScanError::NotFound(_) => ApiError::validation("GitHub resource not found (404)"),
        ScanError::Provider(_) => ApiError::internal("GitHub skill source reading failed."),
        ScanError::InvalidPath(_) => ApiError::internal("Invalid skill file path"),
        err @ ScanError::Deferred => ApiError::internal(err.to_string()),
        ScanError::Cancelled => ApiError::internal("The operation was cancelled."),
    }
}

/// `PublishActor` derivation from the authenticated actor
/// (E39-6, DL-B must-fix): NEVER from wire input — the
/// snapshot hash likewise is always service-computed, and
/// `PublishServiceInput` carries no hash field. Returns
/// `(actor, audit_type, audit_id)`; the agent cross-company
/// arm 404-masks (`auth.rs` parity) as defense-in-depth
/// behind the route's company gate.
pub fn publish_actor(
    actor: &Actor,
    company_id: Uuid,
) -> Result<(PublishActor, String, String), ApiError> {
    match actor {
        Actor::Board { user_id, .. } if !user_id.is_nil() => {
            let id = user_id.to_string();
            Ok((PublishActor::User(id.clone()), "user".to_string(), id))
        }
        Actor::Board { .. } => Ok((
            PublishActor::User("local-board".to_string()),
            "user".to_string(),
            "local-board".to_string(),
        )),
        Actor::Agent {
            agent_id,
            company_id: own,
            ..
        } if *own == company_id => Ok((
            PublishActor::Agent(*agent_id),
            "agent".to_string(),
            agent_id.to_string(),
        )),
        Actor::Agent { .. } => Err(ApiError::resource_not_found()),
        Actor::None => Err(ApiError::unauthorized("authentication required")),
    }
}

/// Service input (contract section 3, server lane): the
/// completed scan, the caller's selection state, and the
/// DB publish target verbatim. `selection_reviewed` is true
/// on create and `selection.is_some()` on refresh (E38-6;
/// DL-C callers pass it).
pub struct PublishServiceInput {
    pub company_id: Uuid,
    pub target: PublishSourceTarget,
    pub scan: ScannedSkillSource,
    pub selected_paths: Vec<String>,
    pub excluded_folders: Vec<String>,
    pub selection_reviewed: bool,
    pub actor: PublishActor,
    pub audit_actor_type: String,
    pub audit_actor_id: String,
    /// GAP-FIX C-F6: the fallback-chosen grant id,
    /// stamped on the Existing arm when the stored
    /// grant is still NULL (upstream `:340`). Always
    /// `None` while B1 is deferred.
    pub chosen_grant_id: Option<String>,
}

/// Service outcome (E38-24): db ids/counts per candidate in
/// scan order, plus dedup-preserve-first warnings (E38-19).
#[derive(Debug)]
pub struct PublishServiceOutcome {
    pub imported: Vec<Uuid>,
    pub updated: Vec<Uuid>,
    pub unchanged: usize,
    pub per_candidate: Vec<paperclip_db::PublishCandidateOutcome>,
    pub warnings: Vec<String>,
}

/// `normalizeAgentUrlKey` port (`agent-url-key.ts:10-18`):
/// trim, lowercase, runs of non-`[a-z0-9]` collapse to one
/// `-`, leading/trailing `-` trimmed, empty -> `None`.
pub fn normalize_agent_url_key(value: &str) -> Option<String> {
    let mut out = String::new();
    let mut in_delim = false;
    for ch in value.trim().to_lowercase().chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch);
            in_delim = false;
        } else if !in_delim {
            out.push('-');
            in_delim = true;
        }
    }
    let trimmed = out.trim_matches('-');
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

/// `newSkillKey` port (`skill-sources.ts:121-125`, E38-8):
/// identity = sha256hex(`{repositoryId}:{sourceId}` +
/// (`:{revision}` iff revision != 0) + `:{path}`)[..16];
/// key = `github/{repositoryId}/{identity}/{slug}`.
pub fn new_skill_key(
    repository_id: &str,
    source_id: Uuid,
    revision: i64,
    skill_path: &str,
    name: &str,
) -> String {
    let identity_src = if revision != 0 {
        format!("{repository_id}:{source_id}:{revision}:{skill_path}")
    } else {
        format!("{repository_id}:{source_id}:{skill_path}")
    };
    let identity = sha256_hex(&identity_src);
    let slug = normalize_agent_url_key(name).unwrap_or_else(|| "skill".to_string());
    format!("github/{repository_id}/{}/{slug}", &identity[..16])
}

/// Selection derivation (E38-6, upstream `:156-157`):
/// selected iff in `selectedPaths`; else excluded iff
/// `(selectionReviewed && (prev exists || source_revision
/// == 0)) || prev.selection == 'excluded' || excludedFolders
/// matches (empty folder matches all)`; else `new`.
pub fn derive_selection(
    path: &str,
    is_selected: bool,
    selection_reviewed: bool,
    prev_exists: bool,
    prev_selection: Option<&str>,
    source_revision: i64,
    excluded_folders: &[String],
) -> &'static str {
    if is_selected {
        return "selected";
    }
    let folder_excluded = excluded_folders
        .iter()
        .any(|folder| folder.is_empty() || path.starts_with(&format!("{folder}/")));
    if (selection_reviewed && (prev_exists || source_revision == 0))
        || prev_selection == Some("excluded")
        || folder_excluded
    {
        "excluded"
    } else {
        "new"
    }
}

/// Trust derivation (upstream `:174`): any script-kind or
/// executable file -> `scripts_executables`; else any
/// asset/other -> `assets`; else `markdown_only`.
pub fn trust_level_for(files: &[InventoryFile]) -> &'static str {
    if files.iter().any(|f| f.kind == "script" || f.executable) {
        "scripts_executables"
    } else if files.iter().any(|f| f.kind == "asset" || f.kind == "other") {
        "assets"
    } else {
        "markdown_only"
    }
}

fn package_mode_str(mode: Option<PackageMode>) -> &'static str {
    match mode {
        Some(PackageMode::Repository) => "repository",
        _ => "skills",
    }
}

fn dedup_preserve_first(items: Vec<String>) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for item in items {
        if seen.insert(item.clone()) {
            out.push(item);
        }
    }
    out
}

fn inspection_file_json(file: &InspectionFile) -> Value {
    json!({
        "path": file.path,
        "kind": file.kind,
        "sizeBytes": file.size_bytes,
        "encoding": file.encoding,
        "executable": file.executable,
    })
}

/// `inspection_json` serialization (contract section 3):
/// upstream keys `{commitSha?(omit None), files[{path,kind,
/// sizeBytes,encoding,executable}], requirements|null,
/// references[{fromPath,target,resolvedPath,kind}],
/// warnings}` (`types/skill-source.ts:14-34`).
fn inspection_json(inspection: &SkillPackageInspection) -> String {
    let mut object = Map::new();
    if let Some(commit) = &inspection.commit_sha {
        object.insert("commitSha".to_string(), Value::String(commit.clone()));
    }
    object.insert(
        "files".to_string(),
        Value::Array(inspection.files.iter().map(inspection_file_json).collect()),
    );
    object.insert(
        "requirements".to_string(),
        match &inspection.requirements {
            Some(text) => Value::String(text.clone()),
            None => Value::Null,
        },
    );
    object.insert(
        "references".to_string(),
        Value::Array(
            inspection
                .references
                .iter()
                .map(|reference| {
                    json!({
                        "fromPath": reference.from_path,
                        "target": reference.target,
                        "resolvedPath": reference.resolved_path,
                        "kind": reference.kind,
                    })
                })
                .collect(),
        ),
    );
    object.insert("warnings".to_string(), json!(inspection.warnings));
    Value::Object(object).to_string()
}

/// `repository_package_json` serialization (contract
/// section 3 stamp): `{files[], requirements|null,
/// skillPaths?(omit None), error|null, warnings}`
/// (`types/skill-source.ts:4-11`).
fn repository_package_json(package: &RepositoryPackage) -> String {
    let mut object = Map::new();
    object.insert(
        "files".to_string(),
        Value::Array(package.files.iter().map(inspection_file_json).collect()),
    );
    object.insert(
        "requirements".to_string(),
        match &package.requirements {
            Some(text) => Value::String(text.clone()),
            None => Value::Null,
        },
    );
    if let Some(paths) = &package.skill_paths {
        object.insert("skillPaths".to_string(), json!(paths));
    }
    object.insert(
        "error".to_string(),
        match &package.error {
            Some(text) => Value::String(text.clone()),
            None => Value::Null,
        },
    );
    object.insert("warnings".to_string(), json!(package.warnings));
    Value::Object(object).to_string()
}

/// `file_inventory` serialization (E38-11 omit rules):
/// `[{path,kind,content,encoding?(iff Some),
/// executable?(iff true)}]` in candidate order.
fn file_inventory_value(files: &[InventoryFile]) -> Value {
    Value::Array(
        files
            .iter()
            .map(|file| {
                let mut object = Map::new();
                object.insert("path".to_string(), Value::String(file.path.clone()));
                object.insert("kind".to_string(), Value::String(file.kind.clone()));
                object.insert("content".to_string(), Value::String(file.content.clone()));
                if let Some(encoding) = &file.encoding {
                    object.insert("encoding".to_string(), Value::String(encoding.clone()));
                }
                if file.executable {
                    object.insert("executable".to_string(), Value::Bool(true));
                }
                Value::Object(object)
            })
            .collect(),
    )
}

/// Publish one completed scan (contract section 3 server
/// lane): pre-reads prev entries (and, on the refresh arm,
/// the stored source row for revision/access), derives
/// selections/hashes/keys/overlays/trust/warnings, then
/// calls the ONE tx db op. A missing `SKILL.md` on a
/// selected non-error candidate fails loud pre-tx (E38-14).
pub async fn publish_skill_source_scan(
    store: &Store,
    input: PublishServiceInput,
) -> Result<PublishServiceOutcome, PublishServiceError> {
    let PublishServiceInput {
        company_id,
        target,
        scan,
        selected_paths,
        excluded_folders,
        selection_reviewed,
        actor,
        audit_actor_type,
        audit_actor_id,
        chosen_grant_id,
    } = input;
    // Source identity + revision + access (E38-6/E38-8/
    // E38-15). Insert: revision 0 (upstream inserted-row
    // revision) and the new row's access_scope. Existing:
    // stored revision/access from the pre-read row; the db
    // guard re-checks revision/lease in-tx (E38-3), so a
    // stale pre-read can never persist writes.
    let (source_id, source_revision, access_from_source) = match &target {
        PublishSourceTarget::Insert(new)
        | PublishSourceTarget::InsertForBinding { source: new, .. } => {
            (new.id, 0_i64, new.access_scope == "projects")
        }
        PublishSourceTarget::Existing { source_id, .. } => {
            let row = store
                .get_company_skill_source_any_scope(company_id, *source_id)
                .await
                .map_err(map_store_error)?;
            match row {
                Some(row) => (row.id, row.revision, row.access_scope == "projects"),
                None => {
                    return Err(PublishServiceError::NotFound(
                        "Skill source not found.".to_string(),
                    ));
                }
            }
        }
    };
    let prev_entries = store
        .list_skill_source_entries(company_id, source_id)
        .await
        .map_err(map_store_error)?;
    let mut prev_selection_by_path: HashMap<String, Option<String>> = HashMap::new();
    for entry in &prev_entries {
        if let Some(path) = entry.get("path").and_then(Value::as_str) {
            let selection = entry
                .get("selection")
                .and_then(Value::as_str)
                .map(str::to_owned);
            prev_selection_by_path.insert(path.to_string(), selection);
        }
    }
    let mode = package_mode_str(scan.package_mode);
    let is_repository = mode == "repository";
    // E38-5: server encodes the skills>0 condition.
    let repository_package_invalid = if is_repository && !scan.skills.is_empty() {
        // JS truthiness: an empty-string error falls
        // through to the files arm / default message.
        let package_error = scan
            .repository_package
            .as_ref()
            .and_then(|package| package.error.clone())
            .filter(|error| !error.is_empty());
        let files_empty = scan
            .repository_files
            .as_ref()
            .is_none_or(|files| files.is_empty());
        if package_error.is_some() || files_empty {
            Some(package_error.unwrap_or_else(|| {
                "Repository package has no files. Scan it again before importing.".to_string()
            }))
        } else {
            None
        }
    } else {
        None
    };
    let selected_set: HashSet<&str> = selected_paths.iter().map(String::as_str).collect();
    let has_selected_non_error = scan
        .skills
        .iter()
        .any(|skill| selected_set.contains(skill.path.as_str()) && skill.error.is_none());
    // E38-9 repository second level (V11), computed only
    // when a selected non-error candidate exists (upstream
    // `:134-135`); compat-writer skipped (E38-22).
    let repository_hash: Option<String> = if is_repository && has_selected_non_error {
        Some(skill_snapshot_hash(
            scan.repository_files.as_deref().unwrap_or(&[]),
        ))
    } else {
        None
    };
    // E38-19 warnings seed: dedup(scan + repoPackage).
    let mut seed: Vec<String> = scan.warnings.clone();
    if let Some(package) = &scan.repository_package {
        seed.extend(package.warnings.iter().cloned());
    }
    let mut warnings = dedup_preserve_first(seed);
    let owner_repo: Vec<&str> = scan.full_name.split('/').collect();
    let owner = owner_repo.first().copied().unwrap_or("");
    let repo = owner_repo.get(1).copied();
    let mut candidates: Vec<PublishCandidateInput> = Vec::new();
    for skill in &scan.skills {
        let prev_selection = prev_selection_by_path
            .get(&skill.path)
            .and_then(|selection| selection.as_deref());
        let selection = derive_selection(
            &skill.path,
            selected_set.contains(skill.path.as_str()),
            selection_reviewed,
            prev_selection_by_path.contains_key(&skill.path),
            prev_selection,
            source_revision,
            &excluded_folders,
        );
        // E38-19 per-candidate pushes, in scan order.
        if skill.error.is_some() && selection == "selected" {
            warnings.push(format!(
                "{}: {}",
                skill.path,
                skill.error.as_deref().unwrap_or("")
            ));
        }
        if selection == "selected" {
            for warning in &skill.inspection.warnings {
                if warning.contains("not included") || warning.contains("couldn’t be included") {
                    warnings.push(warning.clone());
                }
            }
            for reference in &skill.inspection.references {
                warnings.push(format!(
                    "{} — Referenced by {}; not included.",
                    reference.resolved_path, skill.path
                ));
            }
        }
        let selected_non_error = selection == "selected" && skill.error.is_none();
        let (hash, minted_key, slug, markdown, file_inventory, metadata_overlay, trust_level) =
            if selected_non_error {
                let hash = match &repository_hash {
                    Some(repo_hash) => sha256_hex(&format!("{repo_hash}:{}", skill.path)),
                    None => skill_snapshot_hash(&skill.files),
                };
                let markdown = skill
                    .files
                    .iter()
                    .find(|file| file.path == "SKILL.md")
                    .map(|file| file.content.clone())
                    .ok_or_else(|| {
                        PublishServiceError::Unprocessable(format!(
                            "Selected skill {} has no SKILL.md.",
                            skill.path
                        ))
                    })?;
                let trust_files: &[InventoryFile] = if is_repository {
                    scan.repository_files.as_deref().unwrap_or(&[])
                } else {
                    &skill.files
                };
                let trust = trust_level_for(trust_files);
                let dirname = posix_dirname(&skill.path);
                let overlay = json!({
                    "sourceKind": "github",
                    "hostname": "github.com",
                    "owner": owner,
                    "repo": repo,
                    "trackingRef": scan.tracking_ref,
                    "repoSkillDir": if dirname == "." { "" } else { &dirname },
                    "skillSourceId": source_id.to_string(),
                    "skillSourcePath": skill.path,
                    "skillSourceState": "synced",
                    "snapshotHash": hash,
                    "packageMode": mode,
                    "trustLevel": trust,
                });
                (
                    Some(hash),
                    Some(new_skill_key(
                        &scan.repository_id,
                        source_id,
                        source_revision,
                        &skill.path,
                        &skill.name,
                    )),
                    Some(
                        normalize_agent_url_key(&skill.name).unwrap_or_else(|| "skill".to_string()),
                    ),
                    Some(markdown),
                    Some(file_inventory_value(&skill.files)),
                    Some(overlay),
                    Some(trust.to_string()),
                )
            } else {
                (None, None, None, None, None, None, None)
            };
        candidates.push(PublishCandidateInput {
            path: skill.path.clone(),
            name: skill.name.clone(),
            description: skill.description.clone(),
            error: skill.error.clone(),
            selection: selection.to_string(),
            inspection_json: Some(inspection_json(&skill.inspection)),
            hash,
            new_skill_key: minted_key,
            slug,
            markdown,
            file_inventory,
            metadata_overlay,
            trust_level,
            access_from_source,
        });
    }
    let stamp = PublishSourceStamp {
        repository_id: scan.repository_id.clone(),
        repository_url: scan.repository_url.clone(),
        full_name: scan.full_name.clone(),
        package_mode: mode.to_string(),
        repository_package_json: scan
            .repository_package
            .as_ref()
            .map(repository_package_json),
        tracking_ref: scan.tracking_ref.clone(),
        excluded_folders_json: json!(excluded_folders).to_string(),
        commit_sha: scan.commit_sha.clone(),
        tree_sha: scan.tree_sha.clone(),
        repository_package_invalid,
        // GAP-FIX C-F6: the scan carries its chosen
        // connection (`reader.connection_id()`); the
        // grant rides the service input (no scan field).
        connection_id: scan.connection_id.clone(),
        refresh_grant_id: chosen_grant_id,
    };
    // E38-19: audit count is the pre-final-dedup length;
    // the service return below dedups preserve-first.
    let warning_count_pre_dedup = warnings.len();
    let outcome = store
        .publish_skill_source_scan(
            company_id,
            PublishSkillSourceScanInput {
                target,
                stamp,
                candidates,
                selected_paths,
                actor,
                audit_actor_type,
                audit_actor_id,
                warning_count_pre_dedup,
            },
        )
        .await
        .map_err(map_store_error)?;
    Ok(PublishServiceOutcome {
        imported: outcome.imported,
        updated: outcome.updated,
        unchanged: outcome.unchanged,
        per_candidate: outcome.per_candidate,
        warnings: dedup_preserve_first(warnings),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use paperclip_db::{NewSkillSourceForPublish, PublishCandidateKind};

    use crate::auth::BoardSource;

    use crate::services::skill_scan::{DiscoveredSkill, PackageReference};

    const COMMIT: &str = "0123456789abcdef0123456789abcdef01234567";

    fn source_id() -> Uuid {
        Uuid::parse_str("11111111-1111-4111-8111-111111111111").expect("uuid")
    }

    fn inv(path: &str, kind: &str, content: &str) -> InventoryFile {
        InventoryFile {
            path: path.to_string(),
            kind: kind.to_string(),
            content: content.to_string(),
            encoding: None,
            executable: false,
        }
    }

    fn insp_file(path: &str, kind: &str) -> InspectionFile {
        InspectionFile {
            path: path.to_string(),
            kind: kind.to_string(),
            size_bytes: 3,
            encoding: "utf8".to_string(),
            executable: false,
        }
    }

    fn discovered(path: &str, name: &str, files: Vec<InventoryFile>) -> DiscoveredSkill {
        let inspection_files = files
            .iter()
            .map(|file| insp_file(&file.path, &file.kind))
            .collect();
        DiscoveredSkill {
            path: path.to_string(),
            name: name.to_string(),
            description: Some(format!("{name} description")),
            file_count: files.len(),
            error: None,
            warnings: Vec::new(),
            inspection: SkillPackageInspection {
                commit_sha: Some(COMMIT.to_string()),
                files: inspection_files,
                requirements: None,
                references: Vec::new(),
                warnings: Vec::new(),
            },
            files,
        }
    }

    fn scan_with(skills: Vec<DiscoveredSkill>) -> ScannedSkillSource {
        ScannedSkillSource {
            tree_sha: Some("tree-sha-1".to_string()),
            download_bytes: None,
            scan_bytes: 0,
            repository_subset: None,
            package_mode: None,
            repository_package: None,
            repository_files: None,
            connection_id: None,
            repository_id: "987654321".to_string(),
            repository_url: "https://github.com/owner/repo".to_string(),
            full_name: "owner/repo".to_string(),
            tracking_ref: "main".to_string(),
            commit_sha: COMMIT.to_string(),
            default_branch: "main".to_string(),
            candidates: Vec::new(),
            warnings: Vec::new(),
            skills,
        }
    }

    fn insert_target(id: Uuid) -> PublishSourceTarget {
        PublishSourceTarget::Insert(NewSkillSourceForPublish {
            id,
            repository_id: Some("987654321".to_string()),
            repository_url: "https://github.com/owner/repo".to_string(),
            full_name: "owner/repo".to_string(),
            package_mode: "skills".to_string(),
            tracking_ref: "main".to_string(),
            connection_id: None,
            access_scope: "company".to_string(),
            import_new_skills: false,
            refresh_user_id: None,
            refresh_agent_id: None,
            refresh_local_trusted: false,
            refresh_grant_id: None,
        })
    }

    fn service_input(
        company_id: Uuid,
        target: PublishSourceTarget,
        scan: ScannedSkillSource,
        selected_paths: Vec<String>,
    ) -> PublishServiceInput {
        PublishServiceInput {
            company_id,
            target,
            scan,
            selected_paths,
            excluded_folders: Vec::new(),
            selection_reviewed: true,
            actor: PublishActor::System,
            audit_actor_type: "user".to_string(),
            audit_actor_id: "user-1".to_string(),
            chosen_grant_id: None,
        }
    }

    async fn make_company(store: &Store) -> Uuid {
        store
            .create_company("Company P38S", "P38S")
            .await
            .expect("create company")
            .id
    }

    #[test]
    fn selection_matrix_e38_6() {
        // Selected arm wins over every other signal.
        assert_eq!(
            derive_selection("a/SKILL.md", true, false, false, None, 5, &[]),
            "selected"
        );
        // Reviewed + prev exists -> excluded.
        assert_eq!(
            derive_selection("a/SKILL.md", false, true, true, Some("selected"), 5, &[]),
            "excluded"
        );
        // Reviewed + no prev + revision 0 (create) -> excluded.
        assert_eq!(
            derive_selection("a/SKILL.md", false, true, false, None, 0, &[]),
            "excluded"
        );
        // Unreviewed refresh, no prev, revision > 0 -> new.
        assert_eq!(
            derive_selection("a/SKILL.md", false, false, false, None, 5, &[]),
            "new"
        );
        // Prev-excluded is sticky even unreviewed.
        assert_eq!(
            derive_selection("a/SKILL.md", false, false, true, Some("excluded"), 5, &[]),
            "excluded"
        );
        // Folder match; empty folder matches all.
        assert_eq!(
            derive_selection(
                "vendor/x/SKILL.md",
                false,
                false,
                false,
                None,
                5,
                &["vendor".to_string()]
            ),
            "excluded"
        );
        assert_eq!(
            derive_selection(
                "a/SKILL.md",
                false,
                false,
                false,
                None,
                5,
                &["".to_string()]
            ),
            "excluded"
        );
        // Folder prefix must end at a slash boundary.
        assert_eq!(
            derive_selection(
                "vendorx/SKILL.md",
                false,
                false,
                false,
                None,
                5,
                &["vendor".to_string()]
            ),
            "new"
        );
    }

    #[test]
    fn new_skill_key_vectors_and_normalize_e38_8() {
        assert_eq!(
            normalize_agent_url_key("My Skill!"),
            Some("my-skill".to_string())
        );
        assert_eq!(normalize_agent_url_key("!!!"), None);
        assert_eq!(
            normalize_agent_url_key("  Hello__World  "),
            Some("hello-world".to_string())
        );
        assert_eq!(
            normalize_agent_url_key("Café Menu"),
            Some("caf-menu".to_string())
        );
        // Revision 0: no `:revision` identity segment.
        assert_eq!(
            new_skill_key(
                "987654321",
                source_id(),
                0,
                "skills/a/SKILL.md",
                "My Skill!"
            ),
            "github/987654321/073efa0046952c55/my-skill"
        );
        // Revision > 0 segment present.
        assert_eq!(
            new_skill_key(
                "987654321",
                source_id(),
                3,
                "skills/a/SKILL.md",
                "My Skill!"
            ),
            "github/987654321/c096f981258cc942/my-skill"
        );
        // Slug fallback 'skill' when normalize is empty.
        assert_eq!(
            new_skill_key("987654321", source_id(), 0, "alpha/SKILL.md", "!!!"),
            "github/987654321/c7810a8b606a2a0c/skill"
        );
    }

    #[test]
    fn trust_arms() {
        assert_eq!(
            trust_level_for(&[inv("run.sh", "script", "echo")]),
            "scripts_executables"
        );
        let exec = InventoryFile {
            executable: true,
            ..inv("data.bin", "other", "x")
        };
        assert_eq!(trust_level_for(&[exec]), "scripts_executables");
        assert_eq!(
            trust_level_for(&[inv("img.png", "asset", "x"), inv("a.md", "markdown", "x")]),
            "assets"
        );
        assert_eq!(trust_level_for(&[inv("a.txt", "other", "x")]), "assets");
        assert_eq!(
            trust_level_for(&[
                inv("SKILL.md", "skill", "x"),
                inv("ref.md", "reference", "x"),
            ]),
            "markdown_only"
        );
        // Script arm beats asset arm regardless of order.
        assert_eq!(
            trust_level_for(&[inv("img.png", "asset", "x"), inv("run.sh", "script", "x")]),
            "scripts_executables"
        );
    }

    #[test]
    fn inspection_and_inventory_serialization() {
        let mut inspection = SkillPackageInspection {
            commit_sha: None,
            files: vec![insp_file("SKILL.md", "skill")],
            requirements: None,
            references: vec![PackageReference {
                from_path: "SKILL.md".to_string(),
                target: "../shared.md".to_string(),
                resolved_path: "shared.md".to_string(),
                kind: "outside_package".to_string(),
            }],
            warnings: vec!["w".to_string()],
        };
        let parsed: Value = serde_json::from_str(&inspection_json(&inspection)).expect("json");
        assert!(parsed.get("commitSha").is_none(), "None commitSha omitted");
        assert_eq!(parsed["files"][0]["sizeBytes"], json!(3));
        assert_eq!(parsed["files"][0]["encoding"], json!("utf8"));
        assert!(parsed["requirements"].is_null());
        assert_eq!(parsed["references"][0]["resolvedPath"], json!("shared.md"));
        assert_eq!(parsed["references"][0]["fromPath"], json!("SKILL.md"));
        inspection.commit_sha = Some(COMMIT.to_string());
        let parsed: Value = serde_json::from_str(&inspection_json(&inspection)).expect("json");
        assert_eq!(parsed["commitSha"], json!(COMMIT));

        let bin = InventoryFile {
            content: "AAEC".to_string(),
            encoding: Some("base64".to_string()),
            executable: true,
            ..inv("bin.dat", "other", "x")
        };
        let inventory = file_inventory_value(&[inv("SKILL.md", "skill", "# A\n"), bin]);
        assert_eq!(inventory[0]["path"], json!("SKILL.md"));
        assert!(
            inventory[0].get("encoding").is_none(),
            "None encoding omitted"
        );
        assert!(
            inventory[0].get("executable").is_none(),
            "false executable omitted"
        );
        assert_eq!(inventory[1]["encoding"], json!("base64"));
        assert_eq!(inventory[1]["executable"], json!(true));
    }

    #[tokio::test]
    async fn markdown_missing_on_selected_is_unprocessable_pre_tx() {
        let store = Store::connect_memory().await.expect("memory store");
        let company_id = make_company(&store).await;
        let scan = scan_with(vec![discovered(
            "alpha/SKILL.md",
            "Alpha",
            vec![inv("README.md", "markdown", "# hi\n")],
        )]);
        let result = publish_skill_source_scan(
            &store,
            service_input(
                company_id,
                insert_target(source_id()),
                scan,
                vec!["alpha/SKILL.md".to_string()],
            ),
        )
        .await;
        match result {
            Err(PublishServiceError::Unprocessable(msg)) => {
                assert!(msg.contains("SKILL.md"), "msg: {msg}");
            }
            Err(other) => panic!("expected Unprocessable, got {other:?}"),
            Ok(_) => panic!("expected Unprocessable, got Ok"),
        }
        // Pre-tx failure: no source row was written.
        let row = store
            .get_company_skill_source_any_scope(company_id, source_id())
            .await
            .expect("source read");
        assert!(row.is_none());
    }

    #[tokio::test]
    async fn warnings_e38_19_and_audit_pre_dedup_count() {
        let store = Store::connect_memory().await.expect("memory store");
        let company_id = make_company(&store).await;
        let mut err_skill = discovered(
            "err/SKILL.md",
            "Err",
            vec![inv("SKILL.md", "skill", "# Err\n")],
        );
        err_skill.error = Some("boom".to_string());
        err_skill.inspection.warnings = vec![
            "x.md not included in package".to_string(),
            "plain warning".to_string(),
            "y couldn’t be included here".to_string(),
        ];
        err_skill.inspection.references = vec![PackageReference {
            from_path: "err/SKILL.md".to_string(),
            target: "../shared.md".to_string(),
            resolved_path: "shared.md".to_string(),
            kind: "outside_package".to_string(),
        }];
        let mut ok_skill = discovered(
            "ok/SKILL.md",
            "Ok",
            vec![inv("SKILL.md", "skill", "# Ok\n")],
        );
        // Duplicate of the err candidate push: counted
        // pre-dedup, removed in the service return.
        ok_skill.inspection.warnings = vec!["x.md not included in package".to_string()];
        let mut scan = scan_with(vec![err_skill, ok_skill]);
        scan.warnings = vec!["seed-warn".to_string(), "seed-warn".to_string()];
        let outcome = publish_skill_source_scan(
            &store,
            service_input(
                company_id,
                insert_target(source_id()),
                scan,
                vec!["err/SKILL.md".to_string(), "ok/SKILL.md".to_string()],
            ),
        )
        .await
        .expect("publish");
        assert_eq!(
            outcome.warnings,
            vec![
                "seed-warn".to_string(),
                "err/SKILL.md: boom".to_string(),
                "x.md not included in package".to_string(),
                "y couldn’t be included here".to_string(),
                "shared.md — Referenced by err/SKILL.md; not included.".to_string(),
            ]
        );
        // Pre-dedup count: seed(1) + error(1) + x(1) + y(1)
        // + reference(1) + ok duplicate(1) = 6.
        let details_text: String =
            sqlx::query_scalar("SELECT details FROM activity_log WHERE company_id = ?")
                .bind(company_id.to_string())
                .fetch_one(store.pool())
                .await
                .expect("activity details");
        let details: Value = serde_json::from_str(&details_text).expect("details json");
        assert_eq!(details["warningCount"], json!(6));
        assert_eq!(details["importedCount"], json!(1));
        assert_eq!(
            outcome.per_candidate[0].outcome,
            PublishCandidateKind::NoSkill
        );
        assert_eq!(
            outcome.per_candidate[1].outcome,
            PublishCandidateKind::Imported
        );
    }

    fn existing_target(revision: i64) -> PublishSourceTarget {
        PublishSourceTarget::Existing {
            source_id: source_id(),
            expected_revision: revision,
            expected_lease_token: None,
        }
    }

    #[tokio::test]
    async fn end_to_end_create_replay_changed_removal() {
        let store = Store::connect_memory().await.expect("memory store");
        let company_id = make_company(&store).await;
        let alpha = |content: &str| {
            discovered(
                "alpha/SKILL.md",
                "Alpha",
                vec![inv("SKILL.md", "skill", content)],
            )
        };
        let beta = || {
            discovered(
                "beta/SKILL.md",
                "Beta",
                vec![inv("SKILL.md", "skill", "# Beta\n")],
            )
        };
        let both = vec!["alpha/SKILL.md".to_string(), "beta/SKILL.md".to_string()];

        // Create (Insert): two skills + versions + entries.
        let created = publish_skill_source_scan(
            &store,
            service_input(
                company_id,
                insert_target(source_id()),
                scan_with(vec![alpha("# Alpha\n"), beta()]),
                both.clone(),
            ),
        )
        .await
        .expect("create publish");
        assert_eq!(created.imported.len(), 2);
        assert!(created.updated.is_empty());
        assert_eq!(created.unchanged, 0);
        let (alpha_id, beta_id) = (created.imported[0], created.imported[1]);
        let alpha_skill = store
            .get_company_skill(company_id, alpha_id)
            .await
            .expect("alpha skill");
        assert_eq!(
            alpha_skill["key"],
            json!(new_skill_key(
                "987654321",
                source_id(),
                0,
                "alpha/SKILL.md",
                "Alpha"
            ))
        );
        assert_eq!(
            alpha_skill["metadata"]["snapshotHash"],
            json!(skill_snapshot_hash(&[inv(
                "SKILL.md",
                "skill",
                "# Alpha\n"
            )]))
        );
        assert_eq!(alpha_skill["metadata"]["owner"], json!("owner"));
        assert_eq!(alpha_skill["metadata"]["repo"], json!("repo"));
        assert_eq!(alpha_skill["metadata"]["repoSkillDir"], json!("alpha"));
        assert_eq!(
            alpha_skill["metadata"]["trustLevel"],
            json!("markdown_only")
        );
        let versions = store
            .list_skill_versions(company_id, alpha_id)
            .await
            .expect("alpha versions");
        assert_eq!(versions.len(), 1);
        assert_eq!(versions[0]["label"], json!("GitHub 01234567"));
        assert!(versions[0]["repositorySnapshotId"].is_null());
        assert!(versions[0]["packageSnapshotId"].is_null());
        let entries = store
            .list_skill_source_entries(company_id, source_id())
            .await
            .expect("entries");
        assert_eq!(entries.len(), 2);
        assert!(entries.iter().all(|entry| entry["present"] == json!(true)));

        // Replay (Existing rev 1): unchanged, no new versions.
        let mut replay_input = service_input(
            company_id,
            existing_target(1),
            scan_with(vec![alpha("# Alpha\n"), beta()]),
            both.clone(),
        );
        replay_input.selection_reviewed = false;
        let replayed = publish_skill_source_scan(&store, replay_input)
            .await
            .expect("replay publish");
        assert_eq!(replayed.unchanged, 2);
        assert!(replayed.imported.is_empty() && replayed.updated.is_empty());
        assert_eq!(
            store
                .list_skill_versions(company_id, alpha_id)
                .await
                .expect("alpha versions")
                .len(),
            1
        );

        // Changed alpha (Existing rev 2): rev2 minted.
        let mut changed_input = service_input(
            company_id,
            existing_target(2),
            scan_with(vec![alpha("# Alpha v2\n"), beta()]),
            both.clone(),
        );
        changed_input.selection_reviewed = false;
        let changed = publish_skill_source_scan(&store, changed_input)
            .await
            .expect("changed publish");
        assert_eq!(changed.updated, vec![alpha_id]);
        assert_eq!(changed.unchanged, 1);
        let versions = store
            .list_skill_versions(company_id, alpha_id)
            .await
            .expect("alpha versions");
        assert_eq!(versions.len(), 2);
        // list_skill_versions is revision_number DESC.
        assert_eq!(versions[0]["revisionNumber"], json!(2));
        assert_eq!(versions[1]["revisionNumber"], json!(1));

        // Removal (Existing rev 3): beta dropped from scan.
        let mut removal_input = service_input(
            company_id,
            existing_target(3),
            scan_with(vec![alpha("# Alpha v2\n")]),
            vec!["alpha/SKILL.md".to_string()],
        );
        removal_input.selection_reviewed = false;
        let removed = publish_skill_source_scan(&store, removal_input)
            .await
            .expect("removal publish");
        assert_eq!(removed.unchanged, 1);
        let entries = store
            .list_skill_source_entries(company_id, source_id())
            .await
            .expect("entries");
        let beta_entry = entries
            .iter()
            .find(|entry| entry["path"] == json!("beta/SKILL.md"))
            .expect("beta entry retained");
        assert_eq!(beta_entry["present"], json!(false));
        assert_eq!(beta_entry["selection"], json!("excluded"));
        assert!(beta_entry["error"].is_null());
        let beta_skill = store
            .get_company_skill(company_id, beta_id)
            .await
            .expect("beta skill");
        assert_eq!(beta_skill["metadata"]["skillSourceState"], json!("removed"));
        let row = store
            .get_company_skill_source_any_scope(company_id, source_id())
            .await
            .expect("source row")
            .expect("source exists");
        assert_eq!(row.revision, 4);
    }

    fn repository_scan() -> ScannedSkillSource {
        let mut scan = scan_with(vec![discovered(
            "skills/a/SKILL.md",
            "A",
            vec![inv("SKILL.md", "skill", "s")],
        )]);
        scan.package_mode = Some(PackageMode::Repository);
        // V9 files as the repository file set (byte-order
        // repoHash pinned in contract section 4, V11).
        scan.repository_files = Some(vec![
            inv("SKILL.md", "skill", "s"),
            inv("a.txt", "other", "t"),
        ]);
        scan.repository_package = Some(RepositoryPackage {
            files: vec![insp_file("SKILL.md", "skill"), insp_file("a.txt", "other")],
            requirements: None,
            skill_paths: None,
            error: None,
            warnings: Vec::new(),
        });
        scan
    }

    #[tokio::test]
    async fn repository_mode_v11_hash_and_null_snapshot_cols() {
        let store = Store::connect_memory().await.expect("memory store");
        let company_id = make_company(&store).await;
        let outcome = publish_skill_source_scan(
            &store,
            service_input(
                company_id,
                insert_target(source_id()),
                repository_scan(),
                vec!["skills/a/SKILL.md".to_string()],
            ),
        )
        .await
        .expect("repo publish");
        assert_eq!(outcome.imported.len(), 1);
        let skill_id = outcome.imported[0];
        let skill = store
            .get_company_skill(company_id, skill_id)
            .await
            .expect("skill");
        // V11: sha256hex(repoHash(V9) + ":skills/a/SKILL.md").
        assert_eq!(
            skill["metadata"]["snapshotHash"],
            json!("7488ab3023203475ae3d9dabc1b84b62c065c8a3a04181fe116f1d08eaeb696d")
        );
        assert_eq!(skill["metadata"]["packageMode"], json!("repository"));
        // Trust comes from repository files (a.txt kind=other).
        assert_eq!(skill["metadata"]["trustLevel"], json!("assets"));
        let versions = store
            .list_skill_versions(company_id, skill_id)
            .await
            .expect("versions");
        assert_eq!(versions.len(), 1);
        assert!(versions[0]["repositorySnapshotId"].is_null());
        assert!(versions[0]["repositorySkillPath"].is_null());
        assert!(versions[0]["packageSnapshotId"].is_null());
        assert!(versions[0]["packageFileMap"].is_null());
        // Stamp persisted the serialized repository package
        // (skillPaths omitted when None).
        let row = store
            .get_company_skill_source_any_scope(company_id, source_id())
            .await
            .expect("source row")
            .expect("source exists");
        let package: Value =
            serde_json::from_str(row.repository_package.as_deref().expect("package json"))
                .expect("package parses");
        assert_eq!(package["files"].as_array().expect("files").len(), 2);
        assert!(package.get("skillPaths").is_none());
        assert!(package["error"].is_null());
    }

    #[tokio::test]
    async fn repository_empty_maps_to_unprocessable_verbatim() {
        let store = Store::connect_memory().await.expect("memory store");
        let company_id = make_company(&store).await;
        // Default message arm: no package error, no repo files.
        let mut scan = repository_scan();
        scan.repository_files = None;
        let result = publish_skill_source_scan(
            &store,
            service_input(
                company_id,
                insert_target(source_id()),
                scan,
                vec!["skills/a/SKILL.md".to_string()],
            ),
        )
        .await;
        match result {
            Err(PublishServiceError::Unprocessable(msg)) => {
                assert_eq!(
                    msg,
                    "Repository package has no files. Scan it again before importing."
                );
            }
            Err(other) => panic!("expected Unprocessable, got {other:?}"),
            Ok(_) => panic!("expected Unprocessable, got Ok"),
        }
        // Package-error arm: message passes through verbatim.
        let other_source = Uuid::parse_str("22222222-2222-4222-8222-222222222222").expect("uuid");
        let mut scan = repository_scan();
        scan.repository_files = None;
        if let Some(package) = &mut scan.repository_package {
            package.error = Some("pkg exploded".to_string());
        }
        let result = publish_skill_source_scan(
            &store,
            service_input(
                company_id,
                insert_target(other_source),
                scan,
                vec!["skills/a/SKILL.md".to_string()],
            ),
        )
        .await;
        match result {
            Err(PublishServiceError::Unprocessable(msg)) => {
                assert_eq!(msg, "pkg exploded");
            }
            Err(other) => panic!("expected Unprocessable, got {other:?}"),
            Ok(_) => panic!("expected Unprocessable, got Ok"),
        }
    }

    #[test]
    fn caps_map_to_unprocessable_e39_4() {
        for what in [
            "selectedPaths",
            "repositoryPackage",
            "candidates",
            "markdown",
            "fileInventory",
            "candidate",
        ] {
            match map_store_error(StoreError::InvalidData(what.to_string(), "cap".to_string())) {
                PublishServiceError::Unprocessable(msg) => assert_eq!(msg, "cap"),
                other => panic!("{what} expected Unprocessable, got {other:?}"),
            }
        }
        match map_store_error(StoreError::InvalidData(
            "bogus".to_string(),
            "x".to_string(),
        )) {
            PublishServiceError::Store(_) => {}
            other => panic!("unknown InvalidData expected Store, got {other:?}"),
        }
    }

    #[test]
    fn publish_error_http_mapping_e39_3() {
        use axum::http::StatusCode;
        let api = ApiError::from(PublishServiceError::Unprocessable("m".to_string()));
        assert_eq!(api.status(), StatusCode::UNPROCESSABLE_ENTITY);
        let api = ApiError::from(PublishServiceError::Conflict("m".to_string()));
        assert_eq!(api.status(), StatusCode::CONFLICT);
        let api = ApiError::from(PublishServiceError::NotFound("m".to_string()));
        assert_eq!(api.status(), StatusCode::NOT_FOUND);
        let api = ApiError::from(PublishServiceError::Store("secret detail".to_string()));
        assert_eq!(api.status(), StatusCode::INTERNAL_SERVER_ERROR);
    }

    #[test]
    fn scan_error_http_mapping_e39_5() {
        use axum::http::StatusCode;
        let cases = [
            (
                ScanError::Unprocessable("bad repo".to_string()),
                StatusCode::UNPROCESSABLE_ENTITY,
            ),
            (
                ScanError::RepositoryPackageExceeds("too big".to_string()),
                StatusCode::UNPROCESSABLE_ENTITY,
            ),
            (
                ScanError::TooManyRequests {
                    msg: "slow down".to_string(),
                    code: "rate".to_string(),
                    retry_after_seconds: 3,
                },
                StatusCode::TOO_MANY_REQUESTS,
            ),
            (
                ScanError::NotFound("GitHub resource not found (404)".to_string()),
                StatusCode::UNPROCESSABLE_ENTITY,
            ),
            (
                ScanError::Provider("deferred".to_string()),
                StatusCode::INTERNAL_SERVER_ERROR,
            ),
            (
                ScanError::InvalidPath("Invalid skill file path".to_string()),
                StatusCode::INTERNAL_SERVER_ERROR,
            ),
            (ScanError::Cancelled, StatusCode::INTERNAL_SERVER_ERROR),
        ];
        for (err, want) in cases {
            assert_eq!(scan_api_error(err).status(), want);
        }
        // Verbatim messages pass through on the 422 arms.
        match scan_api_error(ScanError::Unprocessable("bad repo".to_string())) {
            ApiError::Validation(msg) => assert_eq!(msg, "bad repo"),
            other => panic!("expected Validation, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn scan_error_never_exposes_reader_details() {
        use axum::body::to_bytes;
        use axum::response::IntoResponse;

        let private = "fake provider detail /private/snapshot Bearer test-marker";
        for err in [
            ScanError::NotFound(private.to_owned()),
            ScanError::Provider(private.to_owned()),
            ScanError::InvalidPath(private.to_owned()),
        ] {
            let mapped = scan_api_error(err);
            // Internal ApiError messages are logged by IntoResponse.
            assert!(!mapped.to_string().contains(private));
            let bytes = to_bytes(mapped.into_response().into_body(), 1024)
                .await
                .expect("error body");
            assert!(!String::from_utf8_lossy(&bytes).contains(private));
        }
    }

    #[test]
    fn scan_error_http_and_limited_detailed_matrix_w3_31_s4() {
        use crate::services::skill_github_auth::{is_fallthrough, is_refreshable};

        let http = |status: u16| ScanError::Http {
            status,
            code: "skill_source_github_read_failed".to_owned(),
            message: "msg".to_owned(),
            retry_after_ms: None,
        };
        // Post-start fallthrough: 401/403/404 only.
        assert!(is_fallthrough(&http(401)));
        assert!(is_fallthrough(&http(403)));
        assert!(is_fallthrough(&http(404)));
        assert!(!is_fallthrough(&http(422)));
        assert!(!is_fallthrough(&http(429)));
        assert!(!is_fallthrough(&http(500)));
        // Forced refresh: 401 only.
        assert!(is_refreshable(&http(401)));
        assert!(!is_refreshable(&http(403)));
        assert!(!is_refreshable(&http(404)));

        match scan_api_error(ScanError::Http {
            status: 429,
            code: "skill_source_github_rate_limited".to_owned(),
            message: "limited".to_owned(),
            retry_after_ms: Some(30_000),
        }) {
            ApiError::Detailed {
                status,
                message,
                code,
                details,
            } => {
                assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
                assert_eq!(message, "limited");
                assert_eq!(code, "skill_source_github_rate_limited");
                assert_eq!(details["status"], json!(429));
                assert_eq!(details["retryAfterMs"], json!(30_000));
            }
            other => panic!("expected Detailed, got {other:?}"),
        }
        match scan_api_error(ScanError::TooManyRequests {
            msg: "scan limited".to_owned(),
            code: "skill_source_scan_limited".to_owned(),
            retry_after_seconds: 60,
        }) {
            ApiError::Detailed {
                status,
                message,
                code,
                details,
            } => {
                assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
                assert_eq!(message, "scan limited");
                assert_eq!(code, "skill_source_scan_limited");
                assert_eq!(details["retryAfterSeconds"], json!(60));
            }
            other => panic!("expected Detailed, got {other:?}"),
        }
    }

    fn board_actor(user_id: Uuid) -> Actor {
        Actor::Board {
            user_id,
            source: BoardSource::Session,
            company_scope: None,
            instance_admin: false,
            memberships: Vec::new(),
            read_only_companies: Vec::new(),
            read_only: false,
            restricted_key: false,
        }
    }

    #[test]
    fn publish_actor_table_e39_6() {
        let company = Uuid::parse_str("11111111-1111-4111-8111-111111111111").expect("uuid");
        let other_company = Uuid::parse_str("22222222-2222-4222-8222-222222222222").expect("uuid");
        let user = Uuid::parse_str("33333333-3333-4333-8333-333333333333").expect("uuid");
        // Board non-nil.
        let (actor, audit_type, audit_id) = publish_actor(&board_actor(user), company).expect("ok");
        assert!(matches!(actor, PublishActor::User(ref id) if id == &user.to_string()));
        assert_eq!(
            (audit_type.as_str(), audit_id.as_str()),
            ("user", user.to_string().as_str())
        );
        // Board nil-UUID -> local-board.
        let (actor, audit_type, audit_id) =
            publish_actor(&board_actor(Uuid::nil()), company).expect("ok");
        assert!(matches!(actor, PublishActor::User(ref id) if id == "local-board"));
        assert_eq!(
            (audit_type.as_str(), audit_id.as_str()),
            ("user", "local-board")
        );
        // Agent same-company.
        let agent_id = Uuid::parse_str("44444444-4444-4444-8444-444444444444").expect("uuid");
        let agent = Actor::Agent {
            agent_id,
            company_id: company,
            responsible_user_id: "user-1".to_string(),
            run_id: None,
            relayed_human_user_id: None,
        };
        let (actor, audit_type, audit_id) = publish_actor(&agent, company).expect("ok");
        assert!(matches!(actor, PublishActor::Agent(id) if id == agent_id));
        assert_eq!(audit_type, "agent");
        assert_eq!(audit_id, agent_id.to_string());
        // Agent cross-company -> 404 mask.
        match publish_actor(&agent, other_company) {
            Err(ApiError::NotFound(msg)) => {
                assert_eq!(msg, "resource not found");
            }
            Err(other) => panic!("expected NotFound, got {other:?}"),
            Ok(_) => panic!("expected NotFound, got Ok"),
        }
        // None -> unauthorized.
        match publish_actor(&Actor::None, company) {
            Err(ApiError::Unauthorized(_)) => {}
            Err(other) => panic!("expected Unauthorized, got {other:?}"),
            Ok(_) => panic!("expected Unauthorized, got Ok"),
        }
    }
}
