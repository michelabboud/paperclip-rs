//! Lists of the working copies of tasks (W2-40 E1; TS
//! `routes/execution-workspaces.ts:134-190`).

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::routing::get;
use paperclip_db::execution_workspaces::{Page, WorkspaceFilter, WorkspaceOverviewRow};
use paperclip_db::resource_visibility::{ReadScope, WORKSPACE_TASKS};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::AppState;
use crate::auth::Actor;
use crate::error::ApiError;
use crate::routes_project_workspaces::{mask_services, shown_address};
use crate::services::agent_config::masked;
use crate::services::authorization::read_scope;
use crate::services::skill_publish::normalize_agent_url_key;
use crate::services::trust_preset::agent_has_standard_trust;
use crate::services::workspace_commands::{CommandKind, commands};

const STATUSES: [&str; 5] = ["active", "idle", "in_review", "archived", "cleanup_failed"];
/// What a service is wanted to be.
const STATES: [&str; 3] = ["running", "stopped", "manual"];
const IDS_MAX: usize = 100;
const SUMMARY_PAGE: i64 = 51;
const SUMMARY_PAGE_MAX: i64 = 101;
const OVERVIEW_PAGE: i64 = 50;
const OVERVIEW_PAGE_MAX: i64 = 100;
/// What the settings of a workspace may say.
const CONFIG: [&str; 8] = [
    "environmentId",
    "provisionCommand",
    "runtimeProvisionCommand",
    "teardownCommand",
    "cleanupCommand",
    "workspaceRuntime",
    "desiredState",
    "serviceStates",
];

pub fn routes() -> axum::Router<AppState> {
    axum::Router::new()
        .route("/api/companies/{cid}/execution-workspaces", get(list))
        .route("/api/companies/{cid}/workspace-overview", get(overview))
}

fn is_state(value: &Value) -> bool {
    value.as_str().is_some_and(|value| STATES.contains(&value))
}

/// The services that are set up in `runtime`, in its order. One that was
/// taken out of the settings is no longer shown (TS
/// `selectConfiguredRuntimeServiceRows`).
fn set_up(runtime: &Value, mut services: Vec<Value>) -> Vec<Value> {
    let all = commands(runtime).into_iter();
    let all = all.filter(|command| command.kind == CommandKind::Service);
    let mut chosen = Vec::new();
    for (at, command) in all.enumerate() {
        let of_it = |service: &Value| match service["commandId"].as_str() {
            Some(id) => id == command.id,
            None => service["serviceName"] == command.name.as_str(),
        };
        if let Some(place) = services.iter().position(of_it) {
            let mut service = services.remove(place);
            service["configIndex"] = json!(at);
            chosen.push(service);
        }
    }
    chosen
}

/// The services that count for a workspace as the store gives it: of those
/// that are set up, its own and the ones of the folder it shares.
fn choose_services(workspace: &mut Value) {
    let taken = |value: &mut Value| match value.take() {
        Value::Array(services) => services,
        _ => Vec::new(),
    };
    let mut own = taken(&mut workspace["runtimeServices"]);
    let folder = workspace
        .as_object_mut()
        .and_then(|fields| fields.remove("folder"));
    let mut services = if let Some(mut folder) = folder {
        own.retain(|service| service["scopeType"] != "project_workspace");
        let mut all = taken(&mut folder["services"]);
        all.extend(own);
        set_up(&folder["workspaceRuntime"], all)
    } else {
        let config = config_of(&workspace["metadata"]);
        let runtime = &config["workspaceRuntime"];
        if runtime.is_null() {
            own
        } else {
            set_up(runtime, own)
        }
    };
    for service in &mut services {
        if let Some(service) = service.as_object_mut() {
            service.remove("commandId");
        }
    }
    workspace["runtimeServices"] = json!(services);
}

/// The settings in their full form, or none (TS
/// `readExecutionWorkspaceConfig`).
pub(crate) fn config_of(metadata: &Value) -> Value {
    let raw = &metadata["config"];
    let mut config = json!({});
    for key in CONFIG {
        let mut value = raw[key].clone();
        if key == "serviceStates"
            && let Some(states) = value.as_object_mut()
        {
            states.retain(|_, state| is_state(state));
        }
        let known = match key {
            "workspaceRuntime" | "serviceStates" => {
                value.as_object().is_some_and(|value| !value.is_empty())
            }
            "desiredState" => is_state(&value),
            _ => value.as_str().is_some_and(|value| !value.trim().is_empty()),
        };
        config[key] = if known { value } else { Value::Null };
    }
    let mut values = config.as_object().into_iter().flatten();
    if values.all(|(_, value)| value.is_null()) {
        return Value::Null;
    }
    config
}

/// A workspace as people see it: what can be a secret in its commands,
/// address and metadata is masked, as for the workspaces of a project.
pub(crate) fn shown(mut workspace: Value) -> Value {
    choose_services(&mut workspace);
    let mut config = config_of(&workspace["metadata"]);
    // Not the states: they go by the names of services.
    if let Some(config) = config.as_object_mut() {
        for (key, value) in config {
            if !["environmentId", "desiredState", "serviceStates"].contains(&key.as_str()) {
                *value = masked(value);
            }
        }
    }
    if let Some(metadata) = workspace["metadata"].as_object_mut() {
        for key in ["config", "ownConfig", "reopening", "correctingBranch"] {
            metadata.remove(key);
        }
        metadata.remove("workspaceProviderPreparationPlacement");
        metadata.remove(WORKSPACE_TASKS);
    }
    workspace["config"] = config;
    for key in ["metadata", "cleanupReason"] {
        workspace[key] = masked(&workspace[key]);
    }
    if let Some(address) = workspace["repoUrl"].as_str() {
        workspace["repoUrl"] = json!(shown_address(address));
    }
    // Whether it was merged is only looked up for a single one.
    workspace["deliveryState"] = json!("unknown");
    mask_services(&mut workspace["runtimeServices"]);
    workspace
}

/// What a run is told of the workspace of its task (TS
/// `compactIssueExecutionWorkspace`).
pub(crate) fn shown_to_run(workspace: Value) -> Value {
    let mut workspace = shown(workspace);
    workspace["metadata"] = Value::Null;
    if let Some(services) = workspace["runtimeServices"].as_array_mut() {
        let live = ["provisioning", "starting", "running"];
        services.retain(|service| live.iter().any(|state| service["status"] == *state));
    }
    workspace
}

fn summary(workspace: &Value) -> Value {
    let mut short = json!({});
    for key in [
        "id",
        "name",
        "mode",
        "status",
        "cwd",
        "branchName",
        "projectWorkspaceId",
        "lastUsedAt",
    ] {
        short[key] = workspace[key].clone();
    }
    short
}

fn denied() -> ApiError {
    ApiError::forbidden("Execution workspaces are outside this actor's authorization boundary")
}

/// Not for an agent whose work is not trusted.
pub(crate) async fn require_trust(
    state: &AppState,
    actor: &Actor,
    company_id: Uuid,
) -> Result<(), ApiError> {
    if let Actor::Agent {
        agent_id, run_id, ..
    } = *actor
        && !agent_has_standard_trust(&state.store, company_id, agent_id, run_id).await?
    {
        return Err(denied());
    }
    Ok(())
}

/// Members, and agents whose work is trusted.
async fn reader(state: &AppState, actor: &Actor, raw: &str) -> Result<(Uuid, ReadScope), ApiError> {
    let company_id = Uuid::parse_str(raw).map_err(|_| ApiError::not_found("resource not found"))?;
    actor.require_company(company_id)?;
    require_trust(state, actor, company_id).await?;
    Ok((company_id, read_scope(actor).ok_or_else(denied)?))
}

type Asked = Vec<(String, String)>;

/// The last value given for a key.
fn asked<'a>(query: &'a Asked, key: &str) -> Option<&'a str> {
    let found = query.iter().rev().find(|(name, _)| name == key);
    found.map(|(_, value)| value.as_str())
}

/// All parts of a list with commas, of every time the key is given.
fn parts(query: &Asked, key: &str) -> Vec<String> {
    let values = query.iter().filter(|(name, _)| name == key);
    let parts = values.flat_map(|(_, value)| value.split(','));
    let parts = parts.map(str::trim).filter(|part| !part.is_empty());
    parts.map(str::to_owned).collect()
}

fn number(
    query: &Asked,
    key: &str,
    usual: i64,
    from: i64,
    to: i64,
    wrong: &str,
) -> Result<i64, ApiError> {
    let Some(value) = asked(query, key) else {
        return Ok(usual);
    };
    let value = value.trim().parse::<i64>().ok();
    let value = value.filter(|value| (from..=to).contains(value));
    value.ok_or_else(|| ApiError::validation(wrong))
}

async fn list(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid): Path<String>,
    Query(query): Query<Asked>,
) -> Result<Json<Value>, ApiError> {
    let (company_id, scope) = reader(&state, &actor, &cid).await?;
    let ids = match asked(&query, "ids") {
        None => None,
        Some(_) => {
            let wrong = || ApiError::validation("Invalid workspace ids");
            let ids = parts(&query, "ids");
            if ids.is_empty() || ids.len() > IDS_MAX {
                return Err(wrong());
            }
            let ids = ids.iter().map(|id| Uuid::parse_str(id));
            Some(ids.collect::<Result<Vec<_>, _>>().map_err(|_| wrong())?)
        }
    };
    let text = |key: &str| asked(&query, key).map(str::to_owned);
    let yes = |key: &str| asked(&query, key) == Some("true");
    let filter = WorkspaceFilter {
        ids,
        project_id: text("projectId"),
        project_workspace_id: text("projectWorkspaceId"),
        issue_id: text("issueId"),
        statuses: parts(&query, "status"),
        not_archived: false,
        reuse_eligible: yes("reuseEligible"),
        selectable_for_task: yes("selectableForTask"),
    };
    let store = &state.store;
    if yes("summary") && (text("limit").is_some() || text("cursor").is_some()) {
        let wrong = "Invalid workspace summary pagination";
        let limit = number(&query, "limit", SUMMARY_PAGE, 1, SUMMARY_PAGE_MAX, wrong)?;
        let after = asked(&query, "cursor").map(Uuid::parse_str).transpose();
        let after = after.map_err(|_| ApiError::validation(wrong))?;
        let rows = store
            .execution_workspace_page(company_id, &scope, &filter, after, limit)
            .await?;
        return Ok(Json(rows.iter().map(summary).collect()));
    }
    let short = yes("summary");
    let rows = store
        .execution_workspaces(company_id, &scope, &filter, !short)
        .await?;
    Ok(Json(if short {
        rows.iter().map(summary).collect()
    } else {
        rows.into_iter().map(shown).collect()
    }))
}

/// The name of a project in addresses (TS `deriveProjectUrlKey`).
pub(crate) fn project_url_key(name: &str, id: &str) -> String {
    let base = normalize_agent_url_key(name);
    let short: String = id.chars().filter(|c| *c != '-').take(8).collect();
    match base {
        Some(base) if name.is_ascii() => base,
        Some(base) => format!("{base}-{short}"),
        None => short,
    }
}

fn overview_entry(row: WorkspaceOverviewRow) -> Value {
    let folder_runs = row.workspace["folder"]["workspaceRuntime"].is_object();
    let workspace = shown(row.workspace);
    let services = workspace["runtimeServices"].as_array();
    let services = services.map_or(&[][..], Vec::as_slice);
    let running = |service: &&Value| service["status"] == "running";
    let has_url = |service: &&Value| service["url"].is_string();
    let first = services
        .iter()
        .find(|service| running(service) && has_url(service))
        .or_else(|| services.iter().find(has_url))
        .or_else(|| services.iter().find(running))
        .or_else(|| services.first());
    let first = first.map(|service| {
        let mut short = json!({});
        for key in [
            "id",
            "serviceName",
            "status",
            "url",
            "port",
            "healthStatus",
            "exposure",
            "updatedAt",
        ] {
            short[key] = service[key].clone();
        }
        short
    });
    let own_runs = !workspace["config"]["workspaceRuntime"].is_null();
    // Saved in one form, so the greatest text is the latest time.
    let latest = [
        workspace["lastUsedAt"].as_str(),
        workspace["updatedAt"].as_str(),
        row.tasks
            .first()
            .and_then(|task| task["updatedAt"].as_str()),
        first.as_ref().and_then(|first| first["updatedAt"].as_str()),
    ];
    let latest = latest.into_iter().flatten().max();
    let id = &workspace["id"];
    let project_key = workspace["projectId"]
        .as_str()
        .zip(row.project_name.as_deref())
        .map(|(id, name)| project_url_key(name, id));
    let branch = Some(&workspace["branchName"]).filter(|name| !name.is_null());
    json!({
        "key": format!("execution:{}", id.as_str().unwrap_or_default()),
        "kind": "execution_workspace",
        "workspaceId": id,
        "workspaceName": workspace["name"],
        "projectId": workspace["projectId"],
        "projectUrlKey": project_key,
        "projectName": row.project_name,
        "mode": workspace["mode"],
        "strategyType": workspace["strategyType"],
        "cwd": workspace["cwd"],
        "branchName": branch.unwrap_or(&workspace["baseRef"]),
        "lastUpdatedAt": latest,
        "projectWorkspaceId": workspace["projectWorkspaceId"],
        "executionWorkspaceId": id,
        "executionWorkspaceStatus": workspace["status"],
        "serviceCount": services.len(),
        "runningServiceCount": services.iter().filter(running).count(),
        "primaryServiceUrl": first.as_ref().map(|first| &first["url"]),
        "primaryServiceUrlRunning": first.as_ref().is_some_and(|first| first["status"] == "running"),
        "primaryService": first,
        "hasRuntimeConfig": own_runs || folder_runs,
        "linkedIssueCount": row.task_count,
        "linkedIssues": row.tasks,
    })
}

async fn overview(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid): Path<String>,
    Query(query): Query<Asked>,
) -> Result<Json<Value>, ApiError> {
    let (company_id, scope) = reader(&state, &actor, &cid).await?;
    let wrong = "Invalid workspace overview query";
    let known = |key: &str| ["projectId", "status", "limit", "offset"].contains(&key);
    let project = asked(&query, "projectId").map(Uuid::parse_str).transpose();
    let statuses = parts(&query, "status");
    let fine = query.iter().all(|(key, _)| known(key))
        && statuses
            .iter()
            .all(|status| STATUSES.contains(&status.as_str()));
    let (true, Ok(project)) = (fine, project) else {
        return Err(ApiError::validation(wrong));
    };
    let page = Page {
        limit: number(&query, "limit", OVERVIEW_PAGE, 1, OVERVIEW_PAGE_MAX, wrong)?,
        offset: number(&query, "offset", 0, 0, i64::MAX, wrong)?,
    };
    let filter = WorkspaceFilter {
        project_id: project.map(|id| id.to_string()),
        not_archived: statuses.is_empty(),
        statuses,
        ..WorkspaceFilter::default()
    };
    let (total, rows) = state
        .store
        .execution_workspace_overview(company_id, &scope, &filter, page)
        .await?;
    let count = i64::try_from(rows.len()).unwrap_or(i64::MAX);
    let next = page.offset.saturating_add(count);
    let more = count > 0 && next < total;
    Ok(Json(json!({
        "items": rows.into_iter().map(overview_entry).collect::<Vec<_>>(),
        "total": total,
        "limit": page.limit,
        "offset": page.offset,
        "hasMore": more,
        "nextOffset": more.then_some(next),
    })))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secrets_in_what_is_saved_are_not_shown() {
        let workspace = shown(json!({
            "repoUrl": "https://me:word@host.test/a",
            "metadata": {
                "config": {
                    "provisionCommand": "API_KEY=hidden-word make",
                    "workspaceRuntime": { "services": [{ "env": { "TOKEN": "hidden-word" } }] },
                    "desiredState": "odd",
                    "serviceStates": { "0": "running", "1": "hidden-word" },
                },
                "apiKey": "hidden-word",
                "note": "seen",
            },
            "runtimeServices": [{ "command": "TOKEN=hidden-word serve", "url": null }],
        }));
        let text = workspace.to_string();
        assert!(
            !text.contains("hidden-word") && !text.contains("me:word"),
            "{text}"
        );
        assert_eq!(workspace["metadata"]["note"], "seen");
        assert!(workspace["metadata"]["config"].is_null());
        assert_eq!(workspace["config"]["desiredState"], Value::Null);
        assert!(workspace["config"]["workspaceRuntime"].is_object());
        assert_eq!(
            workspace["config"]["serviceStates"],
            json!({ "0": "running" })
        );
        assert_eq!(shown(json!({ "metadata": {} }))["config"], Value::Null);
    }

    #[test]
    fn a_project_is_named_in_addresses_as_in_the_original() {
        let id = "0192aaaa-bbbb-7ccc-8ddd-eeeeeeeeeeee";
        assert_eq!(project_url_key("My Site", id), "my-site");
        assert_eq!(project_url_key("Café", id), "caf-0192aaaa");
        assert_eq!(project_url_key("東京", id), "0192aaaa");
    }
}
