//! Having a task wait for others: who may ask for that, and for which.

use std::collections::BTreeSet;

use paperclip_db::StoreError;
use paperclip_domain::Issue;
use serde_json::{Value, json};
use uuid::Uuid;

use super::authorization::{issue_creator, read_scope};
use crate::AppState;
use crate::auth::Actor;
use crate::error::ApiError;
use crate::routes_privacy::note_change;

/// As many as a decision may name.
const MOST: usize = 100;

/// The lists of tasks in a feed entry about this.
const LISTS: [&str; 3] = [
    "blockedByIssueIds",
    "addedBlockedByIssueIds",
    "removedBlockedByIssueIds",
];

/// Those in entries about the tasks of a plan.
const MADE: [&str; 2] = ["childIssueIds", "newlyCreatedChildIssueIds"];

/// What a task is to wait for from now on.
#[derive(Debug, Default)]
pub(crate) struct Blockers {
    /// As somebody said it.
    pub named: Vec<Uuid>,
    added: Vec<Uuid>,
    removed: Vec<Uuid>,
    /// One of all it waits for then is not done, be it one they cannot see.
    pub is_waiting: bool,
}

/// What somebody wants a task to wait for, or a new one, each of which they
/// may read. One they may not is refused as one that is not there. What it
/// waits for that they may not read stays, as they cannot know that they would
/// remove it.
pub(crate) async fn wanted(
    state: &AppState,
    actor: &Actor,
    company: Uuid,
    task: Option<Uuid>,
    names: &[String],
) -> Result<Blockers, ApiError> {
    if names.len() > MOST {
        return Err(ApiError::validation(format!(
            "blockedByIssueIds must have at most {MOST} entries"
        )));
    }
    let mut named = Vec::new();
    for name in names {
        let id = Uuid::parse_str(name.trim())
            .map_err(|_| ApiError::validation("blockedByIssueIds must be valid uuids"))?;
        if !named.contains(&id) {
            named.push(id);
        }
    }
    let store = &state.store;
    let before = match task {
        Some(task) => store.blockers_of(company, task).await?,
        None => Vec::new(),
    };
    let all: BTreeSet<Uuid> = named.iter().chain(&before).copied().collect();
    let known = readable(state, actor, company, &all).await?;
    if named.iter().any(|id| !known.contains(id)) {
        return Err(ApiError::validation(
            "Blocked-by issues must belong to the same company",
        ));
    }
    let (gone, hidden): (Vec<Uuid>, Vec<Uuid>) = before
        .iter()
        .filter(|id| !named.contains(id))
        .partition(|id| known.contains(*id));
    let added: Vec<Uuid> = named
        .iter()
        .copied()
        .filter(|id| !before.contains(id))
        .collect();
    if let Some(task) = task {
        let could = store.check_blockers(company, task, &added).await;
        could.map_err(refused)?;
    }
    let after = [named.as_slice(), &hidden].concat();
    Ok(Blockers {
        is_waiting: store.is_any_open(company, &after).await?,
        named,
        added,
        removed: gone,
    })
}

fn refused(err: StoreError) -> ApiError {
    match err {
        StoreError::Conflict(why) => ApiError::validation(why),
        err => err.into(),
    }
}

async fn readable(
    state: &AppState,
    actor: &Actor,
    company: Uuid,
    tasks: &BTreeSet<Uuid>,
) -> Result<BTreeSet<Uuid>, ApiError> {
    let scope = read_scope(actor);
    let scope = scope.ok_or_else(|| ApiError::unauthorized("authentication required"))?;
    let found = state.store.readable_issue_ids(company, &scope, tasks);
    Ok(found.await?)
}

impl Blockers {
    /// Wait for these too, which are made together with it.
    pub(crate) fn wait_for(&mut self, tasks: &[Uuid]) {
        self.named.extend(tasks);
        self.added.extend(tasks);
        self.is_waiting |= !tasks.is_empty();
    }

    /// What it waits for besides, and what no longer.
    pub(crate) fn change(&self) -> (Vec<Uuid>, Vec<Uuid>) {
        (self.added.clone(), self.removed.clone())
    }

    pub(crate) fn is_change(&self) -> bool {
        !(self.added.is_empty() && self.removed.is_empty())
    }
}

/// Save that, for a task that is there already.
pub(crate) async fn save(
    state: &AppState,
    actor: &Actor,
    task: &Issue,
    blockers: &Blockers,
) -> Result<(), ApiError> {
    if !blockers.is_change() {
        return Ok(());
    }
    let by = issue_creator(actor);
    let by = (by.agent_id, by.user_id.as_deref());
    let change = (blockers.added.as_slice(), blockers.removed.as_slice());
    let saved = state
        .store
        .change_blockers(task.company_id, task.id, change, by);
    saved.await.map_err(refused)?;
    file(state, actor, task, blockers).await;
    Ok(())
}

/// An entry of its own in the feed.
pub(crate) async fn file(state: &AppState, actor: &Actor, task: &Issue, blockers: &Blockers) {
    let mut details = json!({ "identifier": task.identifier });
    let lists = [&blockers.named, &blockers.added, &blockers.removed];
    for (name, list) in LISTS.into_iter().zip(lists) {
        details[name] = json!(list);
    }
    let (entity, action) = (("issue", task.id), "issue.blockers_updated");
    note_change(state, actor, task.company_id, action, entity, &details).await;
}

/// The same for one task more, which was saved together with something else.
pub(crate) async fn file_one_more(
    state: &AppState,
    actor: &Actor,
    (company, task): (Uuid, Uuid),
    added: Uuid,
) {
    let found = async {
        let task = state.store.get_issue(task).await?;
        let named = state.store.blockers_of(company, task.id).await?;
        Ok::<_, StoreError>((task, named))
    };
    match found.await {
        Ok((task, named)) => {
            let blockers = Blockers {
                named,
                added: vec![added],
                ..Blockers::default()
            };
            file(state, actor, &task, &blockers).await;
        }
        Err(err) => tracing::error!(%err, issue = %task, "what a task waits for is not filed"),
    }
}

/// Leave out of the details of feed entries the tasks the caller may not see.
pub(crate) async fn drop_hidden(
    state: &AppState,
    actor: &Actor,
    company: Uuid,
    details: &mut [Value],
) -> Result<(), ApiError> {
    let id = |value: &Value| Uuid::parse_str(value.as_str()?).ok();
    let mut named = BTreeSet::new();
    for details in details.iter() {
        for list in LISTS.into_iter().chain(MADE) {
            let list = details.get(list).and_then(Value::as_array);
            named.extend(list.into_iter().flatten().filter_map(id));
        }
    }
    if named.is_empty() {
        return Ok(());
    }
    let known = readable(state, actor, company, &named).await?;
    for details in details {
        for list in LISTS.into_iter().chain(MADE) {
            if let Some(list) = details.get_mut(list).and_then(Value::as_array_mut) {
                list.retain(|one| id(one).is_some_and(|id| known.contains(&id)));
            }
        }
    }
    Ok(())
}

/// Whether work on a task can begin.
pub(crate) fn may_begin(is_waiting: bool, has_assignee: bool) -> Result<(), ApiError> {
    if !has_assignee {
        return Err(ApiError::validation(
            "in_progress issues require an assignee",
        ));
    }
    if is_waiting {
        return Err(ApiError::validation(
            "Issue is blocked by unresolved blockers",
        ));
    }
    Ok(())
}
