//! Having a task wait for others: who may ask for that, and for which.

use std::collections::BTreeSet;

use paperclip_db::StoreError;
use paperclip_domain::Issue;
use serde_json::json;
use uuid::Uuid;

use super::authorization::{issue_creator, read_scope};
use crate::AppState;
use crate::auth::Actor;
use crate::error::ApiError;
use crate::routes_privacy::note_change;

/// As many as a decision may name.
const MOST: usize = 100;

/// The tasks somebody names, each of which they may read. One they may not
/// is refused as one that is not there.
pub(crate) async fn named(
    state: &AppState,
    actor: &Actor,
    company: Uuid,
    names: &[String],
) -> Result<Vec<Uuid>, ApiError> {
    if names.len() > MOST {
        return Err(ApiError::validation(format!(
            "blockedByIssueIds must have at most {MOST} entries"
        )));
    }
    let mut found = Vec::new();
    for name in names {
        let id = Uuid::parse_str(name.trim())
            .map_err(|_| ApiError::validation("blockedByIssueIds must be valid uuids"))?;
        if !found.contains(&id) {
            found.push(id);
        }
    }
    let readable = readable(state, actor, company, &found).await?;
    if found.iter().any(|id| !readable.contains(id)) {
        return Err(ApiError::validation(
            "Blocked-by issues must belong to the same company",
        ));
    }
    Ok(found)
}

async fn readable(
    state: &AppState,
    actor: &Actor,
    company: Uuid,
    tasks: &[Uuid],
) -> Result<BTreeSet<Uuid>, ApiError> {
    let scope = read_scope(actor);
    let scope = scope.ok_or_else(|| ApiError::unauthorized("authentication required"))?;
    let tasks: BTreeSet<Uuid> = tasks.iter().copied().collect();
    let found = state.store.readable_issue_ids(company, &scope, &tasks);
    Ok(found.await?)
}

/// Have a task wait for `named` from now on. What it waits for that they may
/// not read stays, as they cannot know that they would remove it.
pub(crate) async fn set(
    state: &AppState,
    actor: &Actor,
    task: &Issue,
    named: &[Uuid],
) -> Result<(), ApiError> {
    let (store, company) = (&state.store, task.company_id);
    let before = store.blockers_of(company, task.id).await?;
    let known = readable(state, actor, company, &before).await?;
    let hidden = before.iter().filter(|id| !known.contains(*id));
    let mut now = named.to_vec();
    now.extend(hidden.filter(|id| !named.contains(id)));
    let removed: Vec<_> = before.iter().filter(|id| !now.contains(id)).collect();
    let added: Vec<_> = now.iter().filter(|id| !before.contains(id)).collect();
    if removed.is_empty() && added.is_empty() {
        return Ok(());
    }
    let by = issue_creator(actor);
    let by = (by.agent_id, by.user_id.as_deref());
    let saved = store.set_blockers(company, task.id, &now, by).await;
    saved.map_err(|err| match err {
        StoreError::Conflict(why) => ApiError::validation(why),
        err => err.into(),
    })?;
    file(state, actor, task, named, [&added, &removed]).await;
    Ok(())
}

/// Not among other details, as those are hidden from whoever may not see one
/// of these tasks.
pub(crate) async fn file(
    state: &AppState,
    actor: &Actor,
    task: &Issue,
    named: &[Uuid],
    [added, removed]: [&[&Uuid]; 2],
) {
    let details = json!({
        "identifier": task.identifier,
        "blockedByIssueIds": named,
        "addedBlockedByIssueIds": added,
        "removedBlockedByIssueIds": removed,
    });
    let (entity, action) = (("issue", task.id), "issue.blockers_updated");
    note_change(state, actor, task.company_id, action, entity, &details).await;
}

/// Whether work on a task can begin that has an assignee or not, and that
/// waits for `named` from now on, or as before.
pub(crate) async fn may_begin(
    state: &AppState,
    company: Uuid,
    task: Option<Uuid>,
    named: Option<&[Uuid]>,
    has_assignee: bool,
) -> Result<(), ApiError> {
    if !has_assignee {
        return Err(ApiError::validation(
            "in_progress issues require an assignee",
        ));
    }
    let store = &state.store;
    let waits = match (named, task) {
        (Some(named), _) => {
            let mut waits = false;
            for id in named {
                waits |= store.get_issue(*id).await?.status != paperclip_domain::IssueStatus::Done;
            }
            waits
        }
        (None, Some(task)) => store.waits_for_tasks(company, task).await?,
        (None, None) => false,
    };
    if waits {
        return Err(ApiError::validation(
            "Issue is blocked by unresolved blockers",
        ));
    }
    Ok(())
}
