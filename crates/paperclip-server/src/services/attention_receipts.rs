//! What a person hears when somebody else dealt with a card that was for them
//! (W4-17). It is kept in the entry of the activity log about what was done,
//! as `handledForUserId` and `receipt`; there is no table. Titles are not kept
//! there but read again, for who may read them then. Mirrors TS
//! `services/attention-receipts.ts`.

use std::collections::HashSet;

use paperclip_db::Store;
use paperclip_db::decision_queues::{Source, SourceKind, SourceReader};
use serde_json::{Value, json};
use time::{Duration, OffsetDateTime};
use uuid::Uuid;

use super::attention::{Viewer, approval_title, audience_for, can_answer, question_label};
use super::attention_rules::{Audience, Route, at};
use crate::auth::Actor;
use crate::error::ApiError;
use crate::routes_issues::board_user_id;
use crate::routes_mcp4::fmt_time;

/// For so long it is shown.
const SHOWN_FOR: Duration = Duration::days(7);
const MOST: usize = 20;

/// A card that somebody deals with now.
pub(crate) struct Handled<'a> {
    kind: SourceKind,
    id: Uuid,
    task: Option<String>,
    /// The person and the agent that were asked by name.
    asked: (Option<String>, Option<Uuid>),
    outcome: &'static str,
    reason: Option<&'a str>,
    /// Who has it from now on.
    to: Option<&'a str>,
}

impl<'a> Handled<'a> {
    pub fn question(
        id: Uuid,
        task: String,
        asked: (Option<String>, Option<Uuid>),
        outcome: &'static str,
        reason: Option<&'a str>,
    ) -> Self {
        Self {
            kind: SourceKind::Interaction,
            id,
            task: Some(task),
            asked,
            outcome,
            reason,
            to: None,
        }
    }

    pub fn approval(id: Uuid, outcome: &'static str, reason: Option<&'a str>) -> Self {
        Self {
            kind: SourceKind::Approval,
            id,
            task: None,
            asked: (None, None),
            outcome,
            reason,
            to: None,
        }
    }

    pub fn decision(row: &Value, outcome: &'static str, reason: Option<&'a str>) -> Self {
        let id = row["id"].as_str().and_then(|id| id.parse().ok());
        Self {
            kind: SourceKind::Decision,
            id: id.unwrap_or_default(),
            task: row["originIssueId"].as_str().map(str::to_owned),
            asked: (None, None),
            outcome,
            reason,
            to: None,
        }
    }

    pub fn given_to(mut self, person: &'a str) -> Self {
        self.to = Some(person);
        self
    }

    /// Write in the details of an entry for whom the card was, when a person
    /// dealt with it who is somebody else. What was done is saved already, so
    /// a failure here is only logged.
    pub async fn note_in(self, store: &Store, company: Uuid, actor: &Actor, details: &mut Value) {
        if !matches!(actor, Actor::Board { .. }) {
            return;
        }
        let by = board_user_id(actor);
        let (kind, id) = (self.kind, self.id);
        match self.whom(store, company).await {
            Ok((Some(person), task)) if person != by && self.to != Some(person.as_str()) => {
                details["handledForUserId"] = json!(person);
                details["receipt"] = json!({
                    "outcome": self.outcome,
                    "sourceKind": kind.as_str(),
                    "sourceId": id,
                    "issueId": task,
                    "actorUserId": by,
                    "reason": self.reason,
                    "transferredToUserId": self.to,
                });
            }
            Ok(_) => {}
            Err(err) => {
                tracing::warn!(?err, kind = kind.as_str(), %id, "for whom a card was is not known");
            }
        }
    }

    /// For whom it was, and its task.
    async fn whom(
        &self,
        store: &Store,
        company: Uuid,
    ) -> Result<(Option<String>, Option<String>), ApiError> {
        let mut route = Route {
            addressee: self.asked.0.clone(),
            ..Route::default()
        };
        let mut task = self.task.clone();
        if self.kind == SourceKind::Approval {
            (route.requester, task) = store.origin_of_approval(company, self.id).await?;
        }
        // What an agent was asked, and can answer, was no card for a person.
        if let (None, Some(agent)) = &self.asked
            && can_answer(&store.attention_agents(company).await?, &agent.to_string())
        {
            return Ok((None, task));
        }
        let audience = audience_for(store, company, &route, task.as_deref()).await?;
        let person = match audience {
            Audience::Person(person, _) => Some(person),
            Audience::Nobody | Audience::Company => None,
        };
        Ok((person, task))
    }
}

/// What others did lately with cards that were for the viewer, the newest
/// first, one for each card. Without those that the viewer put away or may no
/// longer read.
pub(crate) async fn list(
    store: &Store,
    company: Uuid,
    viewer: &Viewer,
    now: OffsetDateTime,
) -> Result<Vec<Value>, ApiError> {
    let since = now - SHOWN_FOR;
    let rows = store.handled_for(company, &viewer.user, since).await?;
    if rows.is_empty() {
        return Ok(Vec::new());
    }
    let hidden: HashSet<_> = store
        .list_inbox_dismissals(company, &viewer.user)
        .await?
        .into_iter()
        .map(|row| row.item_key)
        .collect();
    let prefix = store.get_company(company).await?.issue_prefix;
    let mut seen = HashSet::new();
    let mut found = Vec::new();
    for row in &rows {
        if found.len() == MOST {
            break;
        }
        let text = row["details"].as_str().unwrap_or_default();
        let details: Value = serde_json::from_str(text).unwrap_or_default();
        let receipt = &details["receipt"];
        let said = |key: &str| receipt[key].as_str();
        let (Some(id), Some(when)) = (row["id"].as_str(), row["created_at"].as_str()) else {
            continue;
        };
        let (Some(kind), Some(source)) = (
            said("sourceKind").and_then(SourceKind::parse),
            said("sourceId").and_then(|id| id.parse::<Uuid>().ok()),
        ) else {
            continue;
        };
        let is_theirs = details["handledForUserId"].as_str() == Some(viewer.user.as_str());
        if !is_theirs || !seen.insert((kind, source)) {
            continue;
        }
        let key = format!("attention:receipt:{id}");
        if hidden.contains(&key) {
            continue;
        }
        let Some(about) =
            About::read(store, company, viewer, kind, source, said("issueId")).await?
        else {
            continue;
        };
        let task_href = about.task.as_ref().map(|task| {
            let name = task["identifier"].as_str().or(task["id"].as_str());
            format!("/{prefix}/issues/{}", name.unwrap_or_default())
        });
        let href = match kind {
            SourceKind::Approval => Some(format!("/{prefix}/approvals/{source}")),
            SourceKind::Interaction => task_href
                .as_ref()
                .map(|href| format!("{href}#interaction-{source}")),
            _ => task_href.clone(),
        };
        found.push(json!({
            "id": id,
            "dismissalKey": key,
            "outcome": receipt["outcome"],
            "sourceKind": kind.as_str(),
            "sourceId": source,
            "title": about.title,
            "reason": receipt["reason"],
            "actorUserId": receipt["actorUserId"],
            "transferredToUserId": receipt["transferredToUserId"],
            "issue": about.task.as_ref().map(|task| json!({
                "id": task["id"],
                "identifier": task["identifier"],
                "title": task["title"],
                "href": task_href,
            })),
            "href": href,
            "createdAt": when,
            "expiresAt": at(when).map(|when| fmt_time(when + SHOWN_FOR)),
        }));
    }
    Ok(found)
}

/// What a card was about, as far as the viewer may read it now.
struct About {
    title: Option<String>,
    task: Option<Value>,
}

impl About {
    async fn read(
        store: &Store,
        company: Uuid,
        viewer: &Viewer,
        kind: SourceKind,
        id: Uuid,
        task: Option<&str>,
    ) -> Result<Option<Self>, ApiError> {
        let ids: Vec<_> = task.map(str::to_owned).into_iter().collect();
        let mut tasks = store.attention_tasks(company, &viewer.scope, &ids).await?;
        let found = tasks.pop_first().map(|(_, task)| task);
        if task.is_some() && found.is_none() {
            return Ok(None);
        }
        let source = Source {
            kind,
            id: id.to_string(),
        };
        let reader = SourceReader {
            scope: viewer.scope.clone(),
            agent: None,
            sees_joins: viewer.sees_joins,
        };
        if !store.source_readable(company, &source, &reader).await? {
            return Ok(None);
        }
        let title = match (kind, task.and_then(|task| task.parse().ok())) {
            (SourceKind::Interaction, Some(task)) => {
                store.get_interaction(company, task, id).await?.map(|row| {
                    let said = row["title"].as_str().or(row["summary"].as_str());
                    let label = question_label(row["kind"].as_str().unwrap_or_default());
                    said.unwrap_or(label).to_owned()
                })
            }
            (SourceKind::Approval, _) => {
                let approval = store.get_approval(id).await?;
                let kind = approval.approval_type.as_str();
                Some(approval_title(kind, &approval.payload))
            }
            (SourceKind::Decision, _) => {
                let decision = store.get_decision(id).await?;
                decision["title"].as_str().map(str::to_owned)
            }
            _ => None,
        };
        Ok(Some(Self { title, task: found }))
    }
}
