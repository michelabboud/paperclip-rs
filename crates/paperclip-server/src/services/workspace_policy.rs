//! What a project and a task say about where work happens (W2-40 E2b; TS
//! `services/execution-workspace-policy.ts`, `validators/project.ts` and
//! `routes/workspace-command-authz.ts`).

use paperclip_db::task_workspace::{TaskWorkspace, TaskWorkspaceChange, inherited, named_refs};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::AppState;
use crate::auth::Actor;
use crate::error::ApiError;
use crate::routes_access::assert_company_permission;
use crate::routes_project_workspaces::{check_folder, check_ref};
use crate::services::agent_config::{masked, unmasked};
use crate::services::authorization::read_scope;
use crate::services::trust_preset::agent_has_standard_trust;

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
pub(crate) const COMMANDS: [&str; 3] = [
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

pub(crate) fn text(value: &Value, field: &str) -> Checked {
    match value {
        Value::Null => Ok(()),
        Value::String(text) if text.len() <= MAX_TEXT && !text.contains('\0') => Ok(()),
        _ => Err(format!("{field} is not a text, or too long")),
    }
}

/// A template without what stands for something else.
fn fixed_text(template: &str) -> String {
    let mut left = template;
    let mut fixed = String::new();
    while let Some((before, rest)) = left.split_once("{{") {
        let Some((_, after)) = rest.split_once("}}") else {
            break;
        };
        fixed.push_str(before);
        fixed.push('x');
        left = after;
    }
    fixed + left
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
        let name = fixed_text(value[key].as_str().unwrap_or_default());
        check_ref(&name).map_err(|_| format!("{field}.{key} is not a valid name"))?;
    }
    if let Some(folder) = filled(&value["worktreeParentDir"]) {
        let wrong = || format!("{field}.worktreeParentDir must be an absolute path without ..");
        check_folder(folder).map_err(|_| wrong())?;
    }
    Ok(())
}

pub(crate) fn filled(value: &Value) -> Option<&str> {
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

pub(crate) fn check_size(value: &Value) -> Checked {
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
/// stays as it was needs no right. A command that is there runs in what the
/// branch holds, so naming another one steers it.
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
    let steered = ["baseRef", "branchTemplate"].into_iter().any(changed)
        || new["defaultProjectWorkspaceId"] != saved["defaultProjectWorkspaceId"];
    let steered = steered && has_commands(new);
    if commands || steered {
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

pub(crate) fn has_commands(settings: &Value) -> bool {
    let strategy = &settings["workspaceStrategy"];
    let services = settings["workspaceRuntime"].as_object();
    let mut commands = COMMANDS.into_iter();
    commands.any(|key| filled(&strategy[key]).is_some())
        || services.is_some_and(|parts| !parts.is_empty())
}

/// The policy of a project as it is to be saved, from what somebody sent, and
/// whether its refs are agreed to from now on, if that changes.
pub async fn new_project_policy(
    state: &AppState,
    actor: &Actor,
    company_id: Uuid,
    sent: &Value,
    saved: &Value,
) -> Result<(Value, Option<bool>), ApiError> {
    let new = unmasked(sent, saved)?;
    if !new.is_null() {
        check_project_policy(&new).map_err(|why| {
            ApiError::validation(format!("invalid executionWorkspacePolicy: {why}"))
        })?;
    }
    check_rights(state, actor, company_id, &new, saved).await?;
    let may = assert_company_permission(state, actor, company_id, "agents:configure");
    let may = !matches!(actor, Actor::Agent { .. }) && may.await.is_ok();
    let changed = named_refs(Some(&new)) != named_refs(Some(saved));
    Ok((new, (may || changed).then_some(may)))
}

/// What somebody sent about the workspace of a task. The outer `None` is
/// for what they did not name.
#[derive(Debug, Default)]
pub struct SentWorkspace {
    pub project_workspace_id: Option<Option<Value>>,
    pub preference: Option<Option<Value>>,
    pub settings: Option<Option<Value>>,
}

impl SentWorkspace {
    fn is_empty(&self) -> bool {
        self.project_workspace_id.is_none() && self.preference.is_none() && self.settings.is_none()
    }
}

/// Choices of the original that have no effect here yet.
pub fn refuse_later(fields: [(&str, &Option<Value>); 3]) -> Result<(), ApiError> {
    match fields.iter().find(|(_, value)| value.is_some()) {
        Some((name, _)) => Err(ApiError::validation(format!("{name} is not supported yet"))),
        None => Ok(()),
    }
}

/// A task says where its next run works, so an agent whose work is not
/// trusted does not say it, nor does who may not see the project.
pub(crate) async fn check_place(
    state: &AppState,
    actor: &Actor,
    company_id: Uuid,
    project_id: Option<Uuid>,
) -> Result<(), ApiError> {
    if let Actor::Agent {
        agent_id, run_id, ..
    } = *actor
        && !agent_has_standard_trust(&state.store, company_id, agent_id, run_id).await?
    {
        return Err(ApiError::forbidden(
            "Low-trust agents cannot choose where a task is worked on",
        ));
    }
    if let Some(project) = project_id {
        let denied = || ApiError::forbidden("You may not choose where this task is worked on");
        let scope = read_scope(actor).ok_or_else(denied)?;
        let store = &state.store;
        if !store.project_readable(company_id, &scope, project).await? {
            return Err(denied());
        }
    }
    Ok(())
}

/// What a new task gets: what somebody sent over what it takes over from
/// `parent`, which is in the same project.
pub async fn new_task_workspace(
    state: &AppState,
    actor: &Actor,
    company_id: Uuid,
    project_id: Option<Uuid>,
    sent: SentWorkspace,
    parent: Option<&TaskWorkspace>,
) -> Result<TaskWorkspaceChange, ApiError> {
    // What is taken over needs no right; what somebody names does.
    let mut taken = parent.map(inherited).unwrap_or_default();
    let before = TaskWorkspace {
        project_workspace_id: taken.project_workspace_id,
        ..TaskWorkspace::default()
    };
    let own = task_workspace_change(state, actor, company_id, project_id, sent, &before).await?;
    // Another folder is another start; what was meant for the one of the
    // parent does not go along.
    let elsewhere = own
        .project_workspace_id
        .is_some_and(|id| id != taken.project_workspace_id);
    if elsewhere {
        taken = TaskWorkspace::default();
    }
    let said = own.settings.clone().flatten();
    let settings = match own.settings {
        None => taken.settings,
        // Nothing, and not what the parent has.
        Some(None) => None,
        Some(own) => {
            let before = taken.settings.clone().unwrap_or_default();
            let settings = merged(taken.settings, own);
            let new = settings.clone().unwrap_or_default();
            if has_commands(&new) {
                check_rights(state, actor, company_id, &new, &before).await?;
            }
            settings
        }
    };
    // What the parent has, whoever says the rest did not agree to.
    let from_parent = named_refs(settings.as_ref()) != named_refs(said.as_ref());
    let unconfirmed = own.refs_unconfirmed == Some(true) || (taken.refs_unconfirmed && from_parent);
    Ok(TaskWorkspaceChange {
        refs_unconfirmed: unconfirmed.then_some(true),
        project_workspace_id: Some(
            own.project_workspace_id
                .unwrap_or(taken.project_workspace_id),
        ),
        preference: own.preference,
        settings: Some(settings),
    })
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
    if sent.is_empty() {
        return Ok(change);
    }
    check_place(state, actor, company_id, project_id).await?;
    if let Some(workspace) = sent.project_workspace_id {
        let wrong = || ApiError::validation("projectWorkspaceId must be a valid uuid");
        let workspace = workspace.map(|id| {
            let id = id.as_str().and_then(|id| Uuid::parse_str(id.trim()).ok());
            id.ok_or_else(wrong)
        });
        let workspace = workspace.transpose()?;
        // The one it has can be of another project, by a choice.
        let same = saved.elsewhere && workspace == saved.project_workspace_id;
        if let Some(id) = workspace.filter(|_| !same) {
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
        change.project_workspace_id = (!same).then_some(workspace);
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
        let may = assert_company_permission(state, actor, company_id, "agents:configure");
        if !matches!(actor, Actor::Agent { .. }) && may.await.is_ok() {
            change.refs_unconfirmed = Some(false);
        } else if named_refs(settings.as_ref()) != named_refs(saved.settings.as_ref()) {
            // Also when it is taken back: the work began there.
            change.refs_unconfirmed = Some(true);
        }
        change.settings = Some(settings);
    }
    let settings = change.settings.clone().unwrap_or(saved.settings.clone());
    let moved = change
        .project_workspace_id
        .is_some_and(|id| id != saved.project_workspace_id);
    // The commands of the task would run in another repository, or those of
    // its project on another branch.
    let steered = moved && has_commands(&settings.clone().unwrap_or_default());
    let steered = steered || {
        let of_project = match project_id {
            Some(id) => state.store.get_project_execution_policy(id).await?,
            None => None,
        };
        let named =
            |settings: &Option<Value>| named_refs(settings.as_ref()).map(|named| named.cloned());
        of_project.is_some_and(|policy| has_commands(&policy))
            && (moved || named(&settings) != named(&saved.settings))
    };
    if steered {
        if matches!(actor, Actor::Agent { .. }) {
            return Err(ApiError::forbidden(
                "Agent keys cannot choose what host-executed workspace commands run on",
            ));
        }
        assert_company_permission(state, actor, company_id, "agents:configure").await?;
    }
    Ok(change)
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
    task["workspaceBindingRevision"] = json!(workspace.revision);
    task["workspaceSelection"] = json!(workspace.selection);
    task["workspacePendingSelection"] = json!(workspace.pending);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_policy_that_is_not_known_is_refused() {
        for fine in [
            json!({}),
            json!({ "enabled": true, "defaultMode": "isolated_workspace", "workspaceStrategy": {
                "type": "git_worktree", "baseRef": "origin/main", "branchTemplate": "{{ issue.identifier }}-{{slug}}",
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
                json!({ "workspaceStrategy": { "branchTemplate": "{{slug}} x" } }),
                "branchTemplate is not a valid name",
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
            refs_unconfirmed: true,
            ..TaskWorkspace::default()
        };
        let parent = of(json!({ "mode": "operator_branch",
            "workspaceStrategy": { "type": "git_worktree", "baseRef": "main" } }));
        let taken = inherited(&parent);
        assert_eq!(taken.project_workspace_id, Some(id));
        // The branch goes along, and so does that nobody agreed to it.
        assert!(taken.refs_unconfirmed);
        assert!(!inherited(&of(json!({ "mode": "isolated_workspace" }))).refs_unconfirmed);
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
