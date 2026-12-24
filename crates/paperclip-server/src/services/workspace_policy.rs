//! What a project and a task say about where work happens (W2-40 E2b; TS
//! `services/execution-workspace-policy.ts`, `validators/project.ts` and
//! `routes/workspace-command-authz.ts`).

use paperclip_db::task_workspace::{TaskWorkspace, TaskWorkspaceChange};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::AppState;
use crate::auth::Actor;
use crate::error::ApiError;
use crate::routes_access::assert_company_permission;
use crate::routes_project_workspaces::{check_folder, check_ref};
use crate::services::agent_config::{masked, unmasked};

const MAX_TEXT: usize = 4096;
const MAX_SETTINGS: usize = 64 * 1024;
const CONCURRENCY: [&str; 3] = ["auto", "serialize", "allow"];
const PROJECT_MODES: [&str; 4] = [
    "shared_workspace",
    "isolated_workspace",
    "operator_branch",
    "adapter_default",
];
const TASK_MODES: [&str; 5] = [
    "inherit",
    "shared_workspace",
    "isolated_workspace",
    "operator_branch",
    "agent_default",
];
/// Of the original, for what is not here yet. A choice that would be left
/// out in silence is refused when it is made.
const REUSE: &str = "reuse_existing";
const STRATEGIES: [&str; 4] = [
    "project_primary",
    "git_worktree",
    "adapter_managed",
    "cloud_sandbox",
];
const STRATEGIES_HERE: [&str; 2] = ["project_primary", "git_worktree"];
const COMMANDS: [&str; 3] = [
    "provisionCommand",
    "runtimeProvisionCommand",
    "teardownCommand",
];

type Checked = Result<(), String>;

fn known_keys(value: &Map<String, Value>, field: &str, known: &[&str]) -> Checked {
    match value.keys().find(|key| !known.contains(&key.as_str())) {
        Some(key) => Err(format!("{field}.{key} is not known")),
        None => Ok(()),
    }
}

fn one_of(value: &Value, field: &str, known: &[&str]) -> Checked {
    if value.is_null() || value.as_str().is_some_and(|value| known.contains(&value)) {
        return Ok(());
    }
    Err(format!("{field} is not one of {}", known.join(", ")))
}

fn text(value: &Value, field: &str) -> Checked {
    match value {
        Value::Null => Ok(()),
        Value::String(text) if text.len() <= MAX_TEXT && !text.contains('\0') => Ok(()),
        _ => Err(format!("{field} is not a text, or too long")),
    }
}

fn strategy(value: &Value, field: &str, kinds: &[&str]) -> Checked {
    let Some(parts) = value.as_object() else {
        return if value.is_null() {
            Ok(())
        } else {
            Err(format!("{field} is not an object"))
        };
    };
    let mut known = vec!["type", "baseRef", "branchTemplate", "worktreeParentDir"];
    known.extend(COMMANDS);
    known_keys(parts, field, &known)?;
    one_of(&value["type"], &format!("{field}.type"), kinds)?;
    for key in &known[1..] {
        text(&value[*key], &format!("{field}.{key}"))?;
    }
    for key in ["baseRef", "branchTemplate"] {
        let name = value[key].as_str().unwrap_or_default();
        check_ref(name).map_err(|_| format!("{field}.{key} is not a valid name"))?;
    }
    if let Some(folder) = filled(&value["worktreeParentDir"]) {
        let wrong = || format!("{field}.worktreeParentDir must be an absolute path without ..");
        check_folder(folder).map_err(|_| wrong())?;
    }
    Ok(())
}

fn filled(value: &Value) -> Option<&str> {
    let value = value.as_str().map(str::trim);
    value.filter(|value| !value.is_empty())
}

/// The shape of a project's policy. What it says of trust is looked at by
/// `trust_preset::validate_trust_policy`.
pub fn check_project_policy(policy: &Value) -> Checked {
    let Some(parts) = policy.as_object() else {
        return Err("it is not an object".to_owned());
    };
    let objects = [
        "workspaceRuntime",
        "branchPolicy",
        "pullRequestPolicy",
        "runtimePolicy",
        "cleanupPolicy",
    ];
    let ids = [
        "defaultProjectWorkspaceId",
        "environmentId",
        "storageProviderPluginId",
    ];
    let flags = ["enabled", "allowIssueOverride"];
    let mut known = vec![
        "sharedWorkspaceConcurrency",
        "defaultMode",
        "workspaceStrategy",
        "authorizationPolicy",
        "trustPreset",
        "reviewPreset",
    ];
    known.extend(objects);
    known.extend(ids);
    known.extend(flags);
    known_keys(parts, "executionWorkspacePolicy", &known)?;
    for (key, value) in parts {
        let key = key.as_str();
        let fine = value.is_null()
            || match key {
                _ if objects.contains(&key) => value.is_object(),
                _ if flags.contains(&key) => value.is_boolean(),
                _ if ids.contains(&key) => value.as_str().is_some_and(is_id),
                _ => true,
            };
        if !fine {
            return Err(format!("{key} is invalid"));
        }
    }
    one_of(
        &policy["sharedWorkspaceConcurrency"],
        "sharedWorkspaceConcurrency",
        &CONCURRENCY,
    )?;
    one_of(&policy["defaultMode"], "defaultMode", &PROJECT_MODES)?;
    strategy(
        &policy["workspaceStrategy"],
        "workspaceStrategy",
        &STRATEGIES,
    )?;
    check_size(policy)
}

fn is_id(value: &str) -> bool {
    Uuid::parse_str(value).is_ok()
}

fn check_size(value: &Value) -> Checked {
    if value.to_string().len() > MAX_SETTINGS {
        return Err("it is too long".to_owned());
    }
    Ok(())
}

/// The shape of what a task says.
pub fn check_task_settings(settings: &Value) -> Checked {
    let Some(parts) = settings.as_object() else {
        return Err("executionWorkspaceSettings is not an object".to_owned());
    };
    for key in ["environmentId", "networkEgress", "workspaceRuntime"] {
        if !settings[key].is_null() {
            return Err(format!(
                "executionWorkspaceSettings.{key} is not supported yet"
            ));
        }
    }
    let known = [
        "mode",
        "sharedWorkspaceConcurrency",
        "workspaceStrategy",
        "environmentId",
        "networkEgress",
        "workspaceRuntime",
    ];
    known_keys(parts, "executionWorkspaceSettings", &known)?;
    check_mode(&settings["mode"], "executionWorkspaceSettings.mode")?;
    one_of(
        &settings["sharedWorkspaceConcurrency"],
        "executionWorkspaceSettings.sharedWorkspaceConcurrency",
        &CONCURRENCY,
    )?;
    let field = "executionWorkspaceSettings.workspaceStrategy";
    strategy(&settings["workspaceStrategy"], field, &STRATEGIES_HERE)?;
    check_size(settings)
}

fn check_mode(value: &Value, field: &str) -> Checked {
    if value == REUSE {
        return Err(format!("{field} \"{REUSE}\" is not supported yet"));
    }
    one_of(value, field, &TASK_MODES)
}

/// Commands run as the server's own user, so whoever names one needs the
/// right that it takes to name the command of an agent; and only who runs
/// the installation says where else on the host something is made. What
/// stays as it was needs no right.
async fn check_rights(
    state: &AppState,
    actor: &Actor,
    company_id: Uuid,
    new: &Value,
    saved: &Value,
) -> Result<(), ApiError> {
    let strategy = |of: &Value, key: &str| of["workspaceStrategy"][key].clone();
    let changed = |key: &str| strategy(new, key) != strategy(saved, key);
    let commands =
        COMMANDS.into_iter().any(changed) || new["workspaceRuntime"] != saved["workspaceRuntime"];
    if commands {
        if matches!(actor, Actor::Agent { .. }) {
            return Err(ApiError::forbidden(
                "Agent keys cannot modify host-executed workspace commands",
            ));
        }
        assert_company_permission(state, actor, company_id, "agents:configure").await?;
    }
    if changed("worktreeParentDir") && filled(&strategy(new, "worktreeParentDir")).is_some() {
        actor.require_instance_admin()?;
    }
    Ok(())
}

/// The policy of a project as it is to be saved, from what somebody sent.
pub async fn new_project_policy(
    state: &AppState,
    actor: &Actor,
    company_id: Uuid,
    sent: &Value,
    saved: &Value,
) -> Result<Value, ApiError> {
    let new = unmasked(sent, saved)?;
    if new.is_null() {
        return Ok(new);
    }
    check_project_policy(&new)
        .map_err(|why| ApiError::validation(format!("invalid executionWorkspacePolicy: {why}")))?;
    check_rights(state, actor, company_id, &new, saved).await?;
    Ok(new)
}

/// What somebody sent about the workspace of a task. The outer `None` is
/// for what they did not name.
#[derive(Debug, Default)]
pub struct SentWorkspace {
    pub project_workspace_id: Option<Option<Value>>,
    pub preference: Option<Option<Value>>,
    pub settings: Option<Option<Value>>,
}

/// The change to a task of `project_id`, looked at in all ways.
pub async fn task_workspace_change(
    state: &AppState,
    actor: &Actor,
    company_id: Uuid,
    project_id: Option<Uuid>,
    sent: SentWorkspace,
    saved: &TaskWorkspace,
) -> Result<TaskWorkspaceChange, ApiError> {
    let mut change = TaskWorkspaceChange::default();
    if let Some(workspace) = sent.project_workspace_id {
        let wrong = || ApiError::validation("projectWorkspaceId must be a valid uuid");
        let workspace = workspace.map(|id| {
            let id = id.as_str().and_then(|id| Uuid::parse_str(id.trim()).ok());
            id.ok_or_else(wrong)
        });
        let workspace = workspace.transpose()?;
        if let Some(id) = workspace {
            let found = match project_id {
                Some(project) => {
                    let store = &state.store;
                    store.project_has_workspace(company_id, project, id).await?
                }
                None => false,
            };
            if !found {
                return Err(ApiError::validation(
                    "Project workspace must belong to the selected project",
                ));
            }
        }
        change.project_workspace_id = Some(workspace);
    }
    if let Some(preference) = sent.preference {
        let value = json!(preference);
        check_mode(&value, "executionWorkspacePreference").map_err(ApiError::validation)?;
        change.preference = Some(value.as_str().map(str::to_owned));
    }
    if let Some(settings) = sent.settings {
        let before = saved.settings.clone().unwrap_or_default();
        let settings = settings
            .map(|settings| unmasked(&settings, &before))
            .transpose()?;
        if let Some(settings) = &settings {
            check_task_settings(settings).map_err(ApiError::validation)?;
        }
        let new = settings.clone().unwrap_or_default();
        check_rights(state, actor, company_id, &new, &before).await?;
        change.settings = Some(settings);
    }
    Ok(change)
}

/// What a new task takes over from the one it is placed under, in the same
/// project: how work is set up, never where (TS
/// `buildIndependentTaskWorkspaceSettings`). A branch somebody named is the
/// other task's own.
pub fn inherited(parent: &TaskWorkspace) -> TaskWorkspace {
    if parent.project_workspace_id.is_none() {
        return TaskWorkspace::default();
    }
    let mut settings = parent.settings.clone().unwrap_or_default();
    if let Some(settings) = settings.as_object_mut() {
        let mode = settings.get("mode").and_then(Value::as_str);
        if matches!(mode, Some("inherit" | "operator_branch" | REUSE)) {
            settings.remove("mode");
        }
        settings.retain(|_, value| !value.is_null());
    }
    let some = settings.as_object().is_some_and(|parts| !parts.is_empty());
    TaskWorkspace {
        project_workspace_id: parent.project_workspace_id,
        preference: None,
        settings: some.then_some(settings),
    }
}

/// What a task says itself over what it takes over (TS
/// `mergeExplicitWorkspaceSettings`): one that only names the same mode keeps
/// the rest; another mode is another strategy.
pub fn merged(inherited: Option<Value>, own: Option<Value>) -> Option<Value> {
    let (Some(inherited), Some(own)) = (&inherited, &own) else {
        return own.or(inherited);
    };
    let (theirs, mine) = (filled(&inherited["mode"]), filled(&own["mode"]));
    if mine.is_some() && theirs.is_some() && mine != theirs {
        return Some(own.clone());
    }
    let over = |under: &Value, over: &Value| -> Value {
        let mut all = under.as_object().cloned().unwrap_or_default();
        all.extend(over.as_object().cloned().unwrap_or_default());
        Value::Object(all)
    };
    let mut all = over(inherited, own);
    let strategies = (&inherited["workspaceStrategy"], &own["workspaceStrategy"]);
    if strategies.0.is_object() && strategies.1.is_object() {
        all["workspaceStrategy"] = over(strategies.0, strategies.1);
    }
    Some(all)
}

/// What is shown of a policy or of settings.
pub fn shown(value: Option<&Value>) -> Value {
    value.map_or(Value::Null, masked)
}

/// Put what a task says of its workspace beside its other fields.
pub fn show_on(task: &mut Value, workspace: &TaskWorkspace) {
    task["projectWorkspaceId"] = json!(workspace.project_workspace_id);
    task["executionWorkspacePreference"] = json!(workspace.preference);
    task["executionWorkspaceSettings"] = shown(workspace.settings.as_ref());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_policy_that_is_not_known_is_refused() {
        for fine in [
            json!({}),
            json!({ "enabled": true, "defaultMode": "isolated_workspace", "workspaceStrategy": {
                "type": "git_worktree", "baseRef": "origin/main", "branchTemplate": "{{issue.identifier}}-{{slug}}",
                "worktreeParentDir": "/srv/trees", "provisionCommand": "make", "teardownCommand": null,
            } }),
            json!({ "authorizationPolicy": { "trustPreset": "standard" }, "environmentId": null }),
        ] {
            assert_eq!(check_project_policy(&fine), Ok(()), "{fine}");
        }
        for (odd, why) in [
            (json!({ "enable": true }), "enable is not known"),
            (json!({ "enabled": "yes" }), "enabled is invalid"),
            (
                json!({ "defaultMode": "agent_default" }),
                "defaultMode is not one",
            ),
            (
                json!({ "defaultProjectWorkspaceId": "x" }),
                "defaultProjectWorkspaceId",
            ),
            (
                json!({ "workspaceStrategy": { "type": "svn" } }),
                "type is not one",
            ),
            (
                json!({ "workspaceStrategy": { "baseRef": "--upload-pack=x" } }),
                "baseRef is not a valid name",
            ),
            (
                json!({ "workspaceStrategy": { "worktreeParentDir": "../x" } }),
                "absolute path",
            ),
            (
                json!({ "workspaceStrategy": { "gitDir": "x" } }),
                "gitDir is not known",
            ),
            (json!({ "workspaceRuntime": [] }), "workspaceRuntime"),
        ] {
            let said = check_project_policy(&odd).unwrap_err();
            assert!(said.contains(why), "{odd} {said}");
        }
    }

    #[test]
    fn a_choice_that_has_no_effect_yet_is_refused() {
        for (odd, why) in [
            (
                json!({ "mode": "reuse_existing" }),
                "\"reuse_existing\" is not supported yet",
            ),
            (
                json!({ "networkEgress": { "allowFqdns": [] } }),
                "networkEgress is not supported yet",
            ),
            (
                json!({ "workspaceStrategy": { "type": "cloud_sandbox" } }),
                "type is not one",
            ),
            (json!({ "cwd": "/" }), "cwd is not known"),
        ] {
            let said = check_task_settings(&odd).unwrap_err();
            assert!(said.contains(why), "{odd} {said}");
        }
        let fine = json!({ "mode": "isolated_workspace", "networkEgress": null });
        assert_eq!(check_task_settings(&fine), Ok(()));
    }

    #[test]
    fn a_task_takes_over_how_and_not_where() {
        let id = Uuid::nil();
        let of = |settings: Value| TaskWorkspace {
            project_workspace_id: Some(id),
            preference: Some("operator_branch".to_owned()),
            settings: Some(settings),
        };
        let parent = of(json!({ "mode": "operator_branch",
            "workspaceStrategy": { "type": "git_worktree", "baseRef": "main" } }));
        let taken = inherited(&parent);
        assert_eq!(taken.project_workspace_id, Some(id));
        assert_eq!(taken.preference, None);
        assert_eq!(
            taken.settings,
            Some(json!({ "workspaceStrategy": { "type": "git_worktree", "baseRef": "main" } }))
        );
        assert_eq!(inherited(&of(json!({ "mode": "inherit" }))).settings, None);
        let nowhere = TaskWorkspace {
            project_workspace_id: None,
            ..parent
        };
        assert_eq!(inherited(&nowhere), TaskWorkspace::default());

        let under = json!({ "mode": "isolated_workspace", "workspaceStrategy": { "baseRef": "a", "branchTemplate": "b" } });
        let same = json!({ "mode": "isolated_workspace", "workspaceStrategy": { "baseRef": "c" } });
        assert_eq!(
            merged(Some(under.clone()), Some(same)),
            Some(
                json!({ "mode": "isolated_workspace", "workspaceStrategy": { "baseRef": "c", "branchTemplate": "b" } })
            )
        );
        let other = json!({ "mode": "shared_workspace" });
        assert_eq!(
            merged(Some(under.clone()), Some(other.clone())),
            Some(other)
        );
        assert_eq!(merged(Some(under.clone()), None), Some(under));
    }
}
