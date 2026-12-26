//! The cards of what waits for a person (W4-17): collects them, says whom
//! each is for, and joins those that ask for the same thing. Mirrors TS
//! `services/attention.ts`. Plan: `docs/plans/parity/w4-17-attention.md`.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use paperclip_db::Store;
use paperclip_db::decision_queues::{Source, SourceKind};
use paperclip_db::resource_visibility::ReadScope;
use paperclip_db::task_unblocking::WaitsForSomebody;
use paperclip_domain::redaction::redact_text;
use serde_json::{Map, Value, json};
use time::OffsetDateTime;
use uuid::Uuid;

use super::attention_rules::{
    Audience, Route, Severity, TaskPeople, Times, at, audience_later, audience_of, excerpt,
    fingerprint, is_the_hidden_one, later_first, old_because, rank_of,
};
use crate::error::ApiError;
use crate::routes_issue_summaries::stuck_tasks;

/// From here on a budget that is not used up yet is shown.
const BUDGET_WARNING_PERCENT: f64 = 85.0;
/// After so many days a card is on the shelf, when its queues say nothing.
const SHELF_DAYS: i64 = 30;
/// What makes a question a request for a right.
const GOVERNED: [&str; 3] = ["toolAction", "secretProposal", "connectionAuthorization"];
const DEFERRABLE: [&str; 5] = [
    "ask_user_questions",
    "request_confirmation",
    "request_checkbox_confirmation",
    "request_item_verdicts",
    "suggest_tasks",
];

/// Who looks at the feed.
#[derive(Debug, Clone)]
pub(crate) struct Viewer {
    /// Empty for the server itself.
    pub user: String,
    pub scope: ReadScope,
    /// Whether they may let others join, and so see who wants to.
    pub sees_joins: bool,
}

/// A card that somebody hid from themselves.
#[derive(Debug, Clone)]
pub(crate) struct Hidden {
    /// `dismiss` or `snooze`.
    pub kind: String,
    pub at: String,
    pub until: Option<String>,
    /// It is still the same card, and its time is not over.
    pub is_active: bool,
}

/// The beginning of the key of a card for who is named to unblock a task.
const BLOCKED_OWNER: &str = "blocked-owner:";

/// Queues, urgency and shelf of a card.
#[derive(Debug, Clone)]
pub(crate) struct Marks {
    pub queues: Vec<Value>,
    pub shelf_days: i64,
    pub keep: bool,
    pub archived_at: Option<String>,
    pub version: i64,
    pub decide_by: Option<String>,
    pub decided_by: Value,
    pub snoozed_until: Option<String>,
}

impl Default for Marks {
    fn default() -> Self {
        Self {
            queues: Vec::new(),
            shelf_days: SHELF_DAYS,
            keep: false,
            archived_at: None,
            version: 0,
            decide_by: None,
            decided_by: Value::Null,
            snoozed_until: None,
        }
    }
}

/// Something that waits for a person.
#[derive(Debug, Clone)]
pub(crate) struct Card {
    pub source: Source,
    /// Cards with the same key are the same card.
    pub key: String,
    /// The fields that are the same for everybody.
    pub body: Map<String, Value>,
    pub severity: Severity,
    pub activity: String,
    pub created: String,
    pub updated: String,
    /// The task it hangs on.
    pub task: Option<String>,
    route: Route,
    /// What it asks. It is another card when this changes.
    content: Value,
    since: String,
    pub is_required: bool,
    /// What it is about, for joining cards, and whether it stands for that by
    /// itself.
    about: Option<(String, bool)>,
    pub audience: Audience,
    pub old_because: Option<&'static str>,
    pub fingerprint: String,
    pub hidden: Option<Hidden>,
    /// What it is about and the id of the card that leads, when there are more.
    pub joined: Option<(String, String)>,
    pub marks: Marks,
}

impl Card {
    pub fn id(&self) -> String {
        format!("{}:{}", self.source.kind.as_str(), self.key)
    }

    pub fn hidden_key(&self) -> String {
        format!("attention:{}", self.key)
    }

    pub fn is_hidden(&self) -> bool {
        self.hidden.as_ref().is_some_and(|hidden| hidden.is_active)
    }

    /// Somebody was asked by name.
    pub fn is_addressed(&self) -> bool {
        let has_to_unblock = self.key.starts_with(BLOCKED_OWNER) && self.route.owner.is_some();
        self.route.addressee.is_some() || has_to_unblock
    }

    /// It is shown with another card, which leads.
    pub fn follows(&self) -> Option<&str> {
        let (_, lead) = self.joined.as_ref()?;
        (*lead != self.id()).then_some(lead.as_str())
    }

    fn metadata(&self) -> &Value {
        &self.body["subject"]["metadata"]
    }

    /// The task that says which work it belongs to.
    pub fn work(&self) -> Option<&str> {
        let related = self.body["relatedIssue"]["id"].as_str();
        related
            .or_else(|| self.metadata()["issueId"].as_str())
            .or_else(|| {
                let subject = &self.body["subject"];
                (subject["kind"] == "issue").then(|| subject["id"].as_str())?
            })
    }

    /// In what way the person can put it away.
    pub fn close_modes(&self) -> &'static [&'static str] {
        let can_withdraw = match self.source.kind {
            SourceKind::Interaction | SourceKind::Decision => true,
            // Somebody has to decide on a new agent.
            SourceKind::Approval => self.metadata()["type"] != "hire_agent",
            _ => false,
        };
        if can_withdraw {
            &["withdraw", "archive", "snooze"]
        } else {
            &["archive", "snooze"]
        }
    }
}

/// The newest first, then the graver one.
pub(crate) fn by_activity(left: &Card, right: &Card) -> std::cmp::Ordering {
    later_first(&left.activity, &right.activity)
        .then_with(|| left.severity.cmp(&right.severity))
        .then_with(|| rank_of(left.source.kind).cmp(&rank_of(right.source.kind)))
        .then_with(|| left.key.cmp(&right.key))
}

fn word<'a>(row: &'a Value, key: &str) -> &'a str {
    row[key].as_str().unwrap_or_default()
}

fn maybe(row: &Value, key: &str) -> Option<String> {
    let said = row[key].as_str().map(str::trim)?;
    (!said.is_empty()).then(|| said.to_owned())
}

fn parsed(row: &Value, key: &str) -> Value {
    row[key]
        .as_str()
        .and_then(|text| serde_json::from_str(text).ok())
        .unwrap_or(Value::Null)
}

fn verbs(all: &[(&str, &str, &str)]) -> Value {
    all.iter()
        .map(|(id, label, what)| json!({ "id": id, "label": label, "description": what }))
        .collect()
}

fn details_of(text: Option<&str>) -> Value {
    json!({ "kind": "generic", "summaryExcerpt": text.and_then(excerpt), "images": [] })
}

fn uuids(ids: &[String]) -> Vec<Uuid> {
    ids.iter().filter_map(|id| id.parse().ok()).collect()
}

/// A card before it is put on the desk.
struct Draft<'a> {
    kind: SourceKind,
    key: String,
    row: &'a Value,
    task: Option<String>,
    route: Route,
    severity: Severity,
    content: Value,
    since: &'a str,
    is_required: bool,
    about: Option<(String, bool)>,
    /// `subject`, `whyNow`, `decisionVerbs`, `inlineResolvable`, `entryRule`,
    /// `exitRule`, and what else the card has.
    body: Value,
}

/// Where the cards of one company are collected for one viewer.
struct Desk<'a> {
    store: &'a Store,
    company: Uuid,
    viewer: &'a Viewer,
    prefix: String,
    /// The tasks that are named and may be read.
    tasks: BTreeMap<String, Value>,
    agents: BTreeMap<String, Value>,
    cards: Vec<Card>,
}

impl Desk<'_> {
    fn put(&mut self, draft: Draft<'_>) {
        let row = draft.row;
        let mut body = match draft.body {
            Value::Object(body) => body,
            _ => Map::new(),
        };
        for (key, value) in [
            ("relatedIssue", Value::Null),
            ("detail", Value::Null),
            ("resolverAudience", Value::Null),
            ("expiresAt", Value::Null),
            ("ruleKey", Value::Null),
        ] {
            body.entry(key).or_insert(value);
        }
        self.cards.push(Card {
            source: Source {
                kind: draft.kind,
                id: word(row, "id").to_owned(),
            },
            key: draft.key,
            body,
            severity: draft.severity,
            activity: word(row, "updated_at").to_owned(),
            created: word(row, "created_at").to_owned(),
            updated: word(row, "updated_at").to_owned(),
            task: draft.task,
            route: draft.route,
            content: draft.content,
            since: draft.since.to_owned(),
            is_required: draft.is_required,
            about: draft.about,
            audience: Audience::Nobody,
            old_because: None,
            fingerprint: String::new(),
            hidden: None,
            joined: None,
            marks: Marks::default(),
        });
    }

    async fn know(&mut self, ids: Vec<String>) -> Result<(), ApiError> {
        let new: BTreeSet<_> = ids
            .into_iter()
            .filter(|id| !self.tasks.contains_key(id))
            .collect();
        let new: Vec<_> = new.into_iter().collect();
        let store = self.store;
        let found = store
            .attention_tasks(self.company, &self.viewer.scope, &new)
            .await?;
        self.tasks.extend(found);
        Ok(())
    }

    /// A task that is worked on, and no chat.
    fn work(&self, id: Option<&str>) -> Option<&Value> {
        let task = self.tasks.get(id?)?;
        task["conversation_agent_id"].is_null().then_some(task)
    }

    fn task_href(&self, task: &Value) -> String {
        let name = task["identifier"].as_str().unwrap_or(word(task, "id"));
        format!("/{}/issues/{name}", self.prefix)
    }

    fn task_subject(&self, task: &Value) -> Value {
        json!({
            "kind": "issue",
            "id": task["id"],
            "companyId": self.company,
            "title": task["title"],
            "identifier": task["identifier"],
            "status": task["status"],
            "href": self.task_href(task),
            "metadata": {
                "priority": task["priority"],
                "assigneeAgentId": task["assignee_agent_id"],
                "assigneeUserId": task["assignee_user_id"],
            },
        })
    }

    fn subject(&self, kind: &str, row: &Value, title: &str, href: Value, metadata: Value) -> Value {
        json!({
            "kind": kind,
            "id": row["id"],
            "companyId": self.company,
            "title": title,
            "identifier": null,
            "status": row["status"],
            "href": href,
            "metadata": metadata,
        })
    }

    async fn approvals(&mut self) -> Result<(), ApiError> {
        let store = self.store;
        let rows = store
            .waiting_approvals(self.company, &self.viewer.scope)
            .await?;
        self.know(
            rows.iter()
                .filter_map(|row| maybe(row, "issue_id"))
                .collect(),
        )
        .await?;
        for row in &rows {
            let task = maybe(row, "issue_id");
            if task.is_some() && self.work(task.as_deref()).is_none() {
                continue;
            }
            let payload = parsed(row, "payload");
            let title = approval_title(word(row, "type"), &payload);
            let what = ["summary", "title", "recommendedAction"]
                .iter()
                .find_map(|key| payload[*key].as_str());
            let key = format!("approval:{}", word(row, "id"));
            let href = json!(format!("/{}/approvals/{}", self.prefix, word(row, "id")));
            let metadata = json!({
                "type": row["type"],
                "requestedByAgentId": row["requested_by_agent_id"],
                "requestedByUserId": row["requested_by_user_id"],
                "issueId": row["issue_id"],
            });
            self.put(Draft {
                kind: SourceKind::Approval,
                key: key.clone(),
                row,
                route: Route {
                    requester: maybe(row, "requested_by_user_id"),
                    ..Route::default()
                },
                task,
                severity: Severity::Medium,
                content: json!({ "type": row["type"], "payload": payload }),
                since: word(row, "updated_at"),
                is_required: true,
                about: Some((key, true)),
                body: json!({
                    "subject": self.subject("approval", row, &title, href, metadata),
                    "whyNow": "Approval is pending a board decision.",
                    "decisionVerbs": verbs(&[
                        ("approve", "Approve", "Approve the request."),
                        ("reject", "Reject", "Reject the request."),
                        ("request_revision", "Request revision", "Send the request back for changes."),
                    ]),
                    "inlineResolvable": true,
                    "entryRule": "approvals.status = 'pending'",
                    "exitRule": "Approval leaves pending status.",
                    "detail": {
                        "kind": "approval",
                        "approvalType": row["type"],
                        "summaryExcerpt": what.and_then(excerpt),
                        "images": [],
                    },
                }),
            });
        }
        Ok(())
    }

    async fn interactions(&mut self) -> Result<(), ApiError> {
        let store = self.store;
        let rows = store
            .waiting_interactions(self.company, &self.viewer.scope)
            .await?;
        let settled = store.settled_confirmations(self.company).await?;
        self.know(
            rows.iter()
                .map(|row| word(row, "issue_id").to_owned())
                .collect(),
        )
        .await?;
        let rows: Vec<_> = rows
            .into_iter()
            .map(|mut row| {
                row["payload"] = parsed(&row, "payload");
                row
            })
            .filter(|row| {
                let agent = row["addressee_agent_id"].as_str();
                agent.is_none_or(|agent| !can_answer(&self.agents, agent))
            })
            .collect();
        let newest = newest_confirmations(&rows, &settled);
        for row in &rows {
            let is_replaced = asks_plainly(row)
                && newest
                    .get(&asked(row))
                    .is_some_and(|(_, id)| *id != word(row, "id"));
            if !is_replaced && !is_past(row) {
                self.put_interaction(row);
            }
        }
        Ok(())
    }

    fn put_interaction(&mut self, row: &Value) {
        let Some(task) = self.tasks.get(word(row, "issue_id")) else {
            return;
        };
        let (kind, payload) = (word(row, "kind"), &row["payload"]);
        let is_plan = kind == "request_confirmation" && is_plan(payload);
        let label = question_label(kind);
        let title = if is_plan {
            format!("Plan approval - {}", word(task, "title"))
        } else {
            let own = maybe(row, "title").or_else(|| maybe(row, "summary"));
            own.unwrap_or_else(|| label.to_owned())
        };
        let id = word(row, "id");
        let href = json!(format!("{}#interaction-{id}", self.task_href(task)));
        let metadata = json!({
            "kind": kind,
            "issueId": row["issue_id"],
            "createdByAgentId": row["created_by_agent_id"],
            "createdByUserId": row["created_by_user_id"],
            "isPlanTarget": is_plan,
            "targetDocumentKey": is_plan.then_some("plan"),
            "requestKind": request_kind(kind, payload),
        });
        let name = |key: &str| {
            let agent = self.agents.get(row[key].as_str()?)?;
            agent["name"].as_str()
        };
        let body = json!({
            "subject": self.subject("interaction", row, &title, href, metadata),
            "whyNow": format!("{label} on an issue thread."),
            "decisionVerbs": interaction_verbs(kind, payload),
            "inlineResolvable": true,
            "entryRule": "issue_thread_interactions.status = 'pending'",
            "exitRule": "Interaction resolves, expires, fails, or is cancelled.",
            "relatedIssue": self.task_subject(task),
            "detail": interaction_detail(kind, payload, is_plan, word(task, "title")),
            "resolverAudience": {
                "requestedResolverPolicy": row["requested_resolver_policy"],
                "effectiveResolverPolicy": row["effective_resolver_policy"],
                "effectiveResolverPolicySource": row["effective_resolver_policy_source"],
                "resolverPolicyProvenance": row["resolver_policy_provenance"],
                "addresseeAgentId": row["addressee_agent_id"],
                "addresseeUserId": row["addressee_user_id"],
                "addresseeName": name("addressee_agent_id"),
                "createdByAgentId": row["created_by_agent_id"],
                "createdByAgentName": name("created_by_agent_id"),
            },
        });
        self.put(Draft {
            kind: SourceKind::Interaction,
            key: format!("interaction:{id}"),
            row,
            task: maybe(row, "issue_id"),
            route: Route {
                addressee: maybe(row, "addressee_user_id"),
                ..Route::default()
            },
            severity: Severity::Medium,
            content: json!({ "kind": kind, "payload": payload }),
            since: word(row, "created_at"),
            is_required: !is_deferrable(row),
            about: None,
            body,
        });
    }

    async fn decisions(&mut self) -> Result<(), ApiError> {
        let store = self.store;
        let rows = store
            .open_decisions(self.company, &self.viewer.scope)
            .await?;
        self.know(
            rows.iter()
                .filter_map(|row| maybe(row, "origin_issue_id"))
                .collect(),
        )
        .await?;
        for row in &rows {
            let task = maybe(row, "origin_issue_id");
            let related = self.work(task.as_deref());
            if task.is_some() && related.is_none() {
                continue;
            }
            let id = word(row, "id");
            let href = json!(format!("/{}/decisions?decisionId={id}", self.prefix));
            let metadata = json!({
                "originIssueId": row["origin_issue_id"],
                "originAgentId": row["origin_agent_id"],
                "bundleId": row["bundle_id"],
                "bundleTitle": row["bundle_title"],
            });
            let body = json!({
                "subject": self.subject("decision", row, word(row, "title"), href, metadata),
                "whyNow": "An agent decision is waiting for a board response.",
                "decisionVerbs": verbs(&[("decide", "Review", "Review and choose an option.")]),
                "inlineResolvable": true,
                "entryRule": "decisions.status = 'open'",
                "exitRule": "Decision is decided, expired, or cancelled.",
                "expiresAt": row["expires_at"],
                "ruleKey": row["rule_key"],
                "relatedIssue": related.map(|task| self.task_subject(task)),
                "detail": details_of(row["body"].as_str()),
            });
            self.put(Draft {
                kind: SourceKind::Decision,
                key: format!("decision:{id}"),
                row,
                task,
                route: Route::default(),
                severity: Severity::Medium,
                content: json!([row["title"], row["body"], row["options_json"]]),
                since: word(row, "created_at"),
                is_required: false,
                about: None,
                body,
            });
        }
        Ok(())
    }

    async fn joins(&mut self) -> Result<(), ApiError> {
        if !self.viewer.sees_joins {
            return Ok(());
        }
        for row in &self.store.waiting_joins(self.company).await? {
            let label = if row["request_type"] == "agent" {
                maybe(row, "agent_name").unwrap_or_else(|| "Agent join request".to_owned())
            } else {
                maybe(row, "request_email_snapshot")
                    .or_else(|| maybe(row, "requesting_user_id"))
                    .unwrap_or_else(|| "Human join request".to_owned())
            };
            let href = json!(format!("/{}/settings/access", self.prefix));
            let metadata = json!({
                "requestType": row["request_type"],
                "requestingUserId": row["requesting_user_id"],
                "adapterType": row["adapter_type"],
            });
            self.put(Draft {
                kind: SourceKind::JoinRequest,
                key: format!("join:{}", word(row, "id")),
                row,
                task: None,
                route: company_wide(),
                severity: Severity::Medium,
                content: json!({ "requestType": row["request_type"] }),
                since: word(row, "created_at"),
                is_required: false,
                about: None,
                body: json!({
                    "subject": self.subject("join_request", row, &label, href, metadata),
                    "whyNow": "Join request is pending approval.",
                    "decisionVerbs": verbs(&[
                        ("approve", "Approve", "Approve this join request."),
                        ("reject", "Reject", "Reject this join request."),
                    ]),
                    "inlineResolvable": true,
                    "entryRule": "join_requests.status = 'pending_approval'",
                    "exitRule": "Join request is approved or rejected.",
                    "detail": details_of(Some(&label)),
                }),
            });
        }
        Ok(())
    }

    async fn recoveries(&mut self) -> Result<(), ApiError> {
        let rows = self.store.waiting_recoveries(self.company).await?;
        let named = |row: &Value| {
            [
                maybe(row, "source_issue_id"),
                maybe(row, "recovery_issue_id"),
            ]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>()
        };
        self.know(rows.iter().flat_map(named).collect()).await?;
        for row in &rows {
            let source = maybe(row, "source_issue_id");
            let Some(task) = self.work(source.as_deref()) else {
                continue;
            };
            let mended_in = self.work(row["recovery_issue_id"].as_str());
            let href = json!(self.task_href(mended_in.unwrap_or(task)));
            let is_escalated = row["status"] == "escalated";
            let next = word(row, "next_action");
            let metadata = json!({
                "kind": row["kind"],
                "cause": row["cause"],
                "ownerType": row["owner_type"],
                "ownerUserId": row["owner_user_id"],
                "sourceIssueId": row["source_issue_id"],
                "recoveryIssueId": row["recovery_issue_id"],
            });
            let body = json!({
                "subject": self.subject("recovery_action", row, next, href, metadata),
                "whyNow": if is_escalated {
                    "Recovery action escalated to a human owner."
                } else {
                    "Recovery action is assigned to a human owner."
                },
                "decisionVerbs": verbs(&[(
                    "open_recovery",
                    "Open recovery",
                    "Resolve, reassign or cancel this recovery on its task.",
                )]),
                "inlineResolvable": false,
                "entryRule": "issue_recovery_actions.status in ('active','escalated') and owner_type in ('user','board')",
                "exitRule": "Recovery action resolves, is cancelled, or moves back to an agent/system owner.",
                "relatedIssue": self.task_subject(task),
                "detail": details_of(Some(next)),
            });
            let is_boards = row["owner_type"] == "board";
            self.put(Draft {
                kind: SourceKind::RecoveryAction,
                key: format!(
                    "recovery:{}:{}:{}:{}",
                    word(row, "kind"),
                    word(row, "source_issue_id"),
                    word(row, "cause"),
                    word(row, "fingerprint")
                ),
                row,
                task: source,
                route: Route {
                    company: is_boards,
                    owner: maybe(row, "owner_user_id").filter(|_| !is_boards),
                    ..Route::default()
                },
                severity: if is_escalated {
                    Severity::High
                } else {
                    Severity::Medium
                },
                content: json!({ "status": row["status"], "nextAction": next }),
                since: word(row, "created_at"),
                is_required: false,
                about: None,
                body,
            });
        }
        Ok(())
    }

    /// Blocked tasks that nothing moves. There is one card for the task where
    /// they hang, however many hang there.
    async fn blockers(&mut self) -> Result<(), ApiError> {
        let named = self.store.tasks_waiting_for_somebody(self.company).await?;
        let named: Vec<_> = named
            .into_iter()
            .filter(|one| {
                let owner = &one.unblock["owner"];
                *owner == "board" || owner["userId"].as_str() == Some(self.viewer.user.as_str())
            })
            .collect();
        let (store, scope) = (self.store, &self.viewer.scope);
        let blocked = store
            .tasks_waiting_as(self.company, scope, "blocked")
            .await?;
        let ids: Vec<_> = blocked
            .iter()
            .map(|task| word(task, "id").to_owned())
            .collect();
        let stuck = stuck_tasks(store, self.company, scope, &uuids(&ids)).await?;
        self.tasks
            .extend(ids.into_iter().zip(blocked.iter().cloned()));
        self.know(stuck.iter().map(|one| one.ends_at.to_string()).collect())
            .await?;
        for one in &named {
            let known = blocked.iter().find(|task| word(task, "id") == one.task);
            if let Some(task) = known {
                self.unblocks(task, one);
            }
        }
        // They come with the newest first, which is named on the card.
        let mut ends = BTreeMap::new();
        let states: HashMap<_, _> = stuck
            .iter()
            .map(|one| (one.root.to_string(), one))
            .collect();
        for task in &blocked {
            if let Some(one) = states.get(word(task, "id")) {
                ends.entry(one.ends_at.to_string())
                    .or_insert((task, one.state));
            }
        }
        for (id, (root, state)) in ends {
            // Its card says more already.
            if named.iter().any(|one| one.task == id) {
                continue;
            }
            let Some(end) = self.work(Some(&id)).cloned() else {
                continue;
            };
            let body = json!({
                "subject": self.task_subject(&end),
                "decisionVerbs": verbs(&[
                    ("unblock", "Unblock", "Repair or replace the stalled blocker path."),
                    ("reassign", "Reassign", "Assign the stalled blocker to a live owner."),
                    ("nudge", "Nudge", "Wake or prompt the current owner."),
                ]),
                "inlineResolvable": false,
                "entryRule": format!("terminal blocker has a non-live blockerAttention.state = '{state}'"),
                "exitRule": "The blocking tree becomes live or no open work remains blocked.",
                "relatedIssue": self.task_subject(root),
                "detail": { "kind": "blocker", "blockingIssue": null, "blockedTaskCount": 0, "images": [] },
            });
            self.put(Draft {
                kind: SourceKind::BlockerAttention,
                key: format!("blocker:{id}"),
                row: &end,
                task: Some(id.clone()),
                route: Route::default(),
                severity: Severity::High,
                content: json!({ "state": state }),
                since: word(&end, "updated_at"),
                is_required: false,
                about: Some((format!("blocked:{id}"), true)),
                body,
            });
        }
        Ok(())
    }

    /// The card for who is named to unblock a task.
    fn unblocks(&mut self, task: &Value, one: &WaitsForSomebody) {
        let action = redact_text(word(&one.unblock, "action"));
        let body = json!({
            "subject": self.task_subject(task),
            "whyNow": action,
            "decisionVerbs": verbs(&[
                ("unblock", "Unblock", &action),
                ("reassign", "Reassign", "Route this blocked issue to another owner."),
            ]),
            "inlineResolvable": false,
            "entryRule": "blocked issue has a human-owned unblockDescriptor",
            "exitRule": "Issue leaves blocked status.",
            "detail": { "kind": "blocker", "blockingIssue": null, "blockedTaskCount": 0, "images": [] },
        });
        self.put(Draft {
            kind: SourceKind::BlockerAttention,
            key: format!("{BLOCKED_OWNER}{}:{}", one.task, one.since),
            row: task,
            task: Some(one.task.clone()),
            route: Route {
                owner: maybe(&one.unblock["owner"], "userId"),
                ..Route::default()
            },
            severity: Severity::High,
            content: json!({ "action": action }),
            since: &one.since,
            is_required: false,
            about: Some((format!("blocked:{}", one.task), true)),
            body,
        });
    }

    async fn reviews(&mut self) -> Result<(), ApiError> {
        let store = self.store;
        let rows = store
            .tasks_waiting_as(self.company, &self.viewer.scope, "in_review")
            .await?;
        let mut approvals = HashMap::new();
        for (task, approval) in store.approvals_of_reviews(self.company).await? {
            approvals.entry(task).or_insert(approval);
        }
        let stalled: HashSet<_> = store
            .stalled_reviews(self.company)
            .await?
            .into_iter()
            .collect();
        for row in &rows {
            let id = word(row, "id");
            let approval = approvals.get(id);
            let is_assigned = row["assignee_user_id"].is_string();
            let is_stalled = stalled.contains(id);
            if !is_stalled && !is_assigned && approval.is_none() {
                continue;
            }
            let mut subject = self.task_subject(row);
            if is_stalled {
                subject["metadata"]["reviewAttentionState"] = json!("stalled");
            }
            let request = (
                "request_changes",
                "Request changes",
                "Return the issue to the assignee with changes requested.",
            );
            let (why, entry, verbs) = if is_stalled {
                (
                    "Issue is in review without a maintained reviewer, interaction, approval, monitor, run, wake, or recovery path.",
                    "issues.status = 'in_review' and reviewAttention.state = 'stalled'.",
                    verbs(&[
                        (
                            "choose_review_path",
                            "Choose review path",
                            "Add a reviewer or waiting path, return the issue to work, or accept it.",
                        ),
                        request,
                    ]),
                )
            } else {
                (
                    match approval {
                        Some(_) => "Issue is in review with a linked pending approval.",
                        None => "Issue is in review and assigned to a user.",
                    },
                    "issues.status = 'in_review' and human reviewer, user assignee, or linked pending approval exists.",
                    verbs(&[
                        (
                            "approve",
                            "Approve",
                            "Approve the review and advance the issue.",
                        ),
                        request,
                    ]),
                )
            };
            let body = json!({
                "subject": subject,
                "whyNow": why,
                "decisionVerbs": verbs,
                "inlineResolvable": is_stalled,
                "entryRule": entry,
                "exitRule": "Issue leaves in_review or the human review path resolves.",
                "detail": details_of(row["title"].as_str()),
            });
            self.put(Draft {
                kind: SourceKind::Review,
                key: format!("review:{id}"),
                row,
                task: Some(id.to_owned()),
                route: Route::default(),
                severity: if is_stalled {
                    Severity::High
                } else {
                    Severity::Medium
                },
                content: json!({ "stalled": is_stalled, "pendingApprovalId": approval }),
                since: word(row, "updated_at"),
                is_required: false,
                // It waits for the approval, which has a card of its own.
                about: approval.map(|approval| (format!("approval:{approval}"), false)),
                body,
            });
        }
        let ids: Vec<_> = rows.iter().map(|row| word(row, "id").to_owned()).collect();
        self.tasks.extend(ids.into_iter().zip(rows));
        Ok(())
    }

    async fn failed_runs(&mut self) -> Result<(), ApiError> {
        let store = self.store;
        let mut rows = store.failed_runs(self.company, &self.viewer.scope).await?;
        self.know(
            rows.iter()
                .filter_map(|row| maybe(row, "issue_id"))
                .collect(),
        )
        .await?;
        for row in &mut rows {
            let task = maybe(row, "issue_id");
            let related = self.work(task.as_deref());
            let is_closed = |task: &Value| ["done", "cancelled"].contains(&word(task, "status"));
            if task.is_some() && related.is_none_or(is_closed) {
                continue;
            }
            // It is as old as its end.
            let end =
                maybe(row, "finished_at").unwrap_or_else(|| word(row, "updated_at").to_owned());
            let (id, agent) = (word(row, "id"), word(row, "agent_id"));
            let name = word(row, "agent_name");
            let title = format!("{name} run {}", word(row, "status"));
            let href = json!(format!("/{}/agents/{agent}/runs/{id}", self.prefix));
            let metadata = json!({
                "agentId": agent,
                "agentName": name,
                "issueId": row["issue_id"],
                "errorCode": row["error_code"],
                "error": row["error"],
                "retryExhaustedReason": null,
            });
            let look = (
                "inspect",
                "Open run",
                "Open the run log to see why it failed.",
            );
            let reason = row["error"].as_str().or(row["error_code"].as_str());
            let body = json!({
                "subject": self.subject("run", row, &title, href, metadata),
                "whyNow": "Run failed, and none came after it.",
                "decisionVerbs": match &task {
                    Some(_) => verbs(&[("retry", "Retry", "Retry the task's failed run."), look]),
                    None => verbs(&[look]),
                },
                "inlineResolvable": task.is_some(),
                "entryRule": "latest run of an agent on a task, or without one, is failed or timed_out.",
                "exitRule": "A newer run exists for the same issue/agent pair or the row is dismissed.",
                "relatedIssue": related.map(|task| self.task_subject(task)),
                "detail": {
                    "kind": "failed_run",
                    "agentName": name,
                    "failureReasonExcerpt": reason.and_then(excerpt),
                    "images": [],
                },
            });
            let key = format!("run:{id}");
            row["updated_at"] = json!(end);
            self.put(Draft {
                kind: SourceKind::FailedRun,
                key,
                row,
                route: company_wide(),
                severity: Severity::High,
                content: Value::Null,
                since: &end,
                is_required: false,
                about: task.as_ref().map(|task| (format!("blocked:{task}"), false)),
                task,
                body,
            });
        }
        Ok(())
    }

    async fn budgets(&mut self) -> Result<(), ApiError> {
        let store = self.store;
        let open = store.list_open_budget_incidents(self.company).await?;
        if open.is_empty() {
            return Ok(());
        }
        let projects = store
            .project_names(self.company, &self.viewer.scope)
            .await?;
        for incident in &open {
            let is_hard = incident["thresholdType"] == "hard";
            let limit = incident["amountLimitCents"].as_i64().unwrap_or(0);
            let observed = incident["amountObservedSubCents"].as_i64().unwrap_or(0)
                / paperclip_domain::SUB_CENTS_PER_CENT;
            let percent = if limit > 0 {
                (observed as f64 / limit as f64 * 10_000.0).round() / 100.0
            } else {
                0.0
            };
            if !is_hard && percent < BUDGET_WARNING_PERCENT {
                continue;
            }
            let scope = word(incident, "scopeId");
            // Of a project that the viewer may not read.
            if incident["scopeType"] == "project" && !projects.contains_key(scope) {
                continue;
            }
            let name = match word(incident, "scopeType") {
                "agent" => self.agents.get(scope).map(|agent| word(agent, "name")),
                "project" => projects.get(scope).map(String::as_str),
                _ => None,
            };
            let title = format!(
                "{} budget {}",
                name.unwrap_or("Company"),
                if is_hard { "hard stop" } else { "warning" }
            );
            let metadata = json!({
                "policyId": incident["policyId"],
                "scopeType": incident["scopeType"],
                "scopeId": incident["scopeId"],
                "thresholdType": incident["thresholdType"],
                "amountObserved": observed,
                "amountLimit": limit,
                "observedPercent": percent,
                "approvalId": incident["approvalId"],
                "approvalStatus": incident["approvalStatus"],
            });
            let href = json!(format!("/{}/costs", self.prefix));
            let body = json!({
                "subject": self.subject("budget_incident", incident, &title, href, metadata),
                "whyNow": if is_hard {
                    "Budget hard stop was reached."
                } else {
                    "Budget crossed the 85% warning threshold."
                },
                "decisionVerbs": verbs(&[
                    ("raise_budget_and_resume", "Raise limit", "Raise the budget limit and resume paused work."),
                    ("keep_paused", "Keep paused", "Dismiss or keep the budget stop in place."),
                ]),
                "inlineResolvable": true,
                "entryRule": "open budget incident is hard, or soft with observed spend >= 85% of limit.",
                "exitRule": "Budget incident is resolved or dismissed.",
                "detail": {
                    "kind": "budget",
                    "observedPercent": percent,
                    "amountObserved": observed,
                    "amountLimit": limit,
                    "images": [],
                },
            });
            let row = json!({
                "id": incident["id"],
                "created_at": incident["createdAt"],
                "updated_at": incident["updatedAt"],
            });
            let approval = maybe(incident, "approvalId").filter(|_| is_hard);
            self.put(Draft {
                kind: SourceKind::BudgetAlert,
                key: format!(
                    "budget:{}:{}:{}",
                    word(incident, "policyId"),
                    word(incident, "windowStart"),
                    word(incident, "thresholdType")
                ),
                row: &row,
                task: None,
                route: company_wide(),
                severity: if is_hard {
                    Severity::High
                } else {
                    Severity::Medium
                },
                content: json!({ "status": incident["status"] }),
                since: word(incident, "createdAt"),
                is_required: false,
                about: approval.map(|id| (format!("approval:{id}"), true)),
                body,
            });
        }
        Ok(())
    }

    fn agents_in_error(&mut self) {
        let in_error: Vec<_> = self
            .agents
            .values()
            .filter(|agent| agent["status"] == "error")
            .cloned()
            .collect();
        for agent in &in_error {
            let (id, name) = (word(agent, "id"), word(agent, "name"));
            let metadata = json!({ "role": agent["role"], "errorReason": agent["error_reason"] });
            let href = json!(format!("/{}/agents/{id}", self.prefix));
            self.put(Draft {
                kind: SourceKind::AgentErrorAlert,
                key: format!("agent_error:{id}"),
                row: agent,
                task: None,
                route: company_wide(),
                severity: Severity::High,
                content: json!({ "errorReason": agent["error_reason"] }),
                since: word(agent, "updated_at"),
                is_required: false,
                about: None,
                body: json!({
                    "subject": self.subject("agent", agent, name, href, metadata),
                    "whyNow": "Agent is in error status and needs operator action or dismissal.",
                    "decisionVerbs": verbs(&[("inspect", "Inspect", "Inspect the agent error.")]),
                    "inlineResolvable": false,
                    "entryRule": "agents.status = 'error'",
                    "exitRule": "Agent leaves error status or the row is dismissed.",
                    "detail": {
                        "kind": "agent_error",
                        "agentName": name,
                        "failureReasonExcerpt": agent["error_reason"].as_str().and_then(excerpt),
                        "images": [],
                    },
                }),
            });
        }
    }

    /// Say whom each card is for, and take away those for others by name.
    async fn address(&mut self, now: OffsetDateTime) -> Result<(), ApiError> {
        let ids: BTreeSet<_> = self
            .cards
            .iter()
            .filter_map(|card| card.task.clone())
            .collect();
        let ids: Vec<_> = ids.into_iter().collect();
        let begun = self.store.work_beginners(self.company, &ids).await?;
        let (tasks, viewer) = (&self.tasks, self.viewer);
        self.cards.retain_mut(|card| {
            let task = card.task.as_ref().and_then(|id| tasks.get(id));
            let people = people_of(task, &begun);
            let times = Times {
                now,
                since: &card.since,
                created: &card.created,
                expires: card.body["expiresAt"].as_str(),
            };
            let audience = audience_of(&card.route, &people);
            let status = task.and_then(|task| task["status"].as_str());
            card.old_because = old_because(&times, status, &audience);
            card.audience = audience_later(audience, times.age(), card.is_required);
            // What one person was asked stays with that person, until it
            // waited so long that the company takes care of it.
            let is_for_other = card
                .route
                .addressee
                .as_ref()
                .is_some_and(|person| *person != viewer.user);
            let is_still_theirs = matches!(card.audience, Audience::Person(..));
            !(is_for_other && is_still_theirs)
        });
        Ok(())
    }

    /// Join the cards that ask for the same thing. They are for the same
    /// people, and count as one.
    fn join(&mut self) {
        let mut groups: BTreeMap<String, Vec<usize>> = BTreeMap::new();
        for (index, card) in self.cards.iter().enumerate() {
            if let Some((about, _)) = &card.about {
                groups.entry(about.clone()).or_default().push(index);
            }
        }
        for (about, mut members) in groups {
            let cards = &self.cards;
            let stands = |index: &usize| {
                let about = cards[*index].about.as_ref();
                about.is_some_and(|(_, by_itself)| *by_itself)
            };
            if members.len() < 2 || !members.iter().any(stands) {
                continue;
            }
            members.sort_by(|left, right| {
                let (left, right) = (&cards[*left], &cards[*right]);
                lead_rank(left)
                    .cmp(&lead_rank(right))
                    .then_with(|| by_activity(left, right))
            });
            let lead = &cards[members[0]];
            // A failed run goes with the work that it stopped.
            let is_run = lead.source.kind == SourceKind::FailedRun;
            let person = members[1..]
                .iter()
                .map(|index| &cards[*index].audience)
                .find(|audience| is_run && matches!(audience, Audience::Person(..)));
            let audience = person.unwrap_or(&lead.audience).clone();
            let id = lead.id();
            for index in members {
                let card = &mut self.cards[index];
                card.joined = Some((about.clone(), id.clone()));
                card.audience = audience.clone();
            }
        }
    }

    /// What the viewer hid.
    async fn hide(&mut self, now: OffsetDateTime) -> Result<(), ApiError> {
        let viewer = self.viewer;
        let hidden: HashMap<_, _> = if viewer.user.is_empty() {
            HashMap::new()
        } else {
            let store = self.store;
            let rows = store
                .list_inbox_dismissals(self.company, &viewer.user)
                .await?;
            rows.into_iter()
                .map(|row| (row.item_key.clone(), row))
                .collect()
        };
        for card in &mut self.cards {
            let for_viewer = card.audience.is(&viewer.user);
            card.fingerprint = fingerprint(card.source.kind, &card.content, for_viewer);
            let Some(row) = hidden.get(&card.hidden_key()) else {
                continue;
            };
            let is_same = is_the_hidden_one(row.fingerprint.as_deref(), &card.fingerprint);
            let is_active = if row.kind == "snooze" {
                let until = row.snoozed_until.as_deref().and_then(at);
                until.is_some_and(|until| until > now) && is_same != Some(false)
            } else {
                is_same.unwrap_or_else(|| row.dismissed_at >= card.activity)
            };
            card.hidden = Some(Hidden {
                kind: row.kind.clone(),
                at: row.dismissed_at.clone(),
                until: row.snoozed_until.clone(),
                is_active,
            });
        }
        Ok(())
    }

    async fn mark(&mut self) -> Result<(), ApiError> {
        let sources: Vec<_> = self.cards.iter().map(|card| card.source.clone()).collect();
        let marks = self.store.source_marks(self.company, &sources).await?;
        let mut by_source: HashMap<Source, Marks> = HashMap::new();
        let source = |row: &Value| {
            Some(Source {
                kind: SourceKind::parse(word(row, "source_kind"))?,
                id: word(row, "source_id").to_owned(),
            })
        };
        for row in &marks.queues {
            let Some(source) = source(row) else { continue };
            let marks = by_source.entry(source).or_default();
            let days = row["retention_days"]
                .as_str()
                .and_then(|days| days.parse().ok());
            if let Some(days) = days {
                // The shortest of its queues, and not of the usual time.
                let has_own = marks.queues.iter().any(|queue| queue["days"].is_i64());
                marks.shelf_days = if has_own {
                    marks.shelf_days.min(days)
                } else {
                    days
                };
            }
            let queue = json!({ "key": row["key"], "title": row["title"], "days": days });
            marks.queues.push(queue);
        }
        for row in &marks.triage {
            let Some(source) = source(row) else { continue };
            let marks = by_source.entry(source).or_default();
            marks.decide_by = maybe(row, "decide_by");
            marks.snoozed_until = maybe(row, "snoozed_until");
            let agent = row["set_by_agent_id"].as_str();
            let name = agent.and_then(|id| self.agents.get(id)?["name"].as_str());
            marks.decided_by = json!({
                "type": row["set_by_type"],
                "agentId": agent,
                "agentName": name,
                "userId": row["set_by_user_id"],
                "runId": row["set_by_run_id"],
                "responsibleUserId": row["responsible_user_id"],
                "updatedAt": row["updated_at"],
            });
        }
        for row in &marks.retention {
            let Some(source) = source(row) else { continue };
            let marks = by_source.entry(source).or_default();
            marks.keep = row["keep"].is_string();
            marks.archived_at = maybe(row, "archived_at");
            marks.version = word(row, "version").parse().unwrap_or(0);
        }
        for card in &mut self.cards {
            if let Some(marks) = by_source.remove(&card.source) {
                card.marks = marks;
            }
        }
        Ok(())
    }
}

/// All cards of a company that the viewer may see, the hidden ones and those
/// laid aside too, the newest first.
pub(crate) async fn collect(
    store: &Store,
    company: Uuid,
    viewer: &Viewer,
    now: OffsetDateTime,
) -> Result<Vec<Card>, ApiError> {
    let prefix = store.get_company(company).await?.issue_prefix;
    let mut desk = Desk {
        store,
        company,
        viewer,
        prefix,
        tasks: BTreeMap::new(),
        agents: store.attention_agents(company).await?,
        cards: Vec::new(),
    };
    desk.approvals().await?;
    desk.interactions().await?;
    desk.decisions().await?;
    desk.joins().await?;
    desk.recoveries().await?;
    desk.blockers().await?;
    desk.reviews().await?;
    desk.failed_runs().await?;
    desk.budgets().await?;
    desk.agents_in_error();
    // Two sources can stand for the same card. The first one in the order of
    // the feed stays.
    desk.cards.sort_by(by_activity);
    let mut keys = HashSet::new();
    desk.cards.retain(|card| keys.insert(card.key.clone()));
    desk.address(now).await?;
    desk.join();
    desk.hide(now).await?;
    desk.mark().await?;
    Ok(desk.cards)
}

/// Whether an agent can still answer: it works, and so do all above it.
pub(crate) fn can_answer(agents: &BTreeMap<String, Value>, agent: &str) -> bool {
    let mut seen = HashSet::new();
    let mut next = Some(agent.to_owned());
    while let Some(id) = next {
        let Some(row) = agents.get(&id) else {
            return false;
        };
        let status = word(row, "status");
        let is_first = seen.is_empty();
        if status == "terminated"
            || (is_first && ["paused", "pending_approval"].contains(&status))
            || !seen.insert(id)
        {
            return false;
        }
        next = maybe(row, "reports_to");
    }
    true
}

pub(crate) fn question_label(kind: &str) -> &'static str {
    match kind {
        "request_confirmation" => "Confirmation requested",
        "request_checkbox_confirmation" => "Selection confirmation requested",
        "ask_user_questions" => "Questions need answers",
        "suggest_tasks" => "Suggested tasks need a decision",
        "request_item_verdicts" => "Item verdicts need a decision",
        _ => "Interaction needs a decision",
    }
}

pub(crate) fn approval_title(kind: &str, payload: &Value) -> String {
    maybe(payload, "title")
        .or_else(|| maybe(payload, "summary"))
        .unwrap_or_else(|| kind.replace('_', " "))
}

fn people_of(task: Option<&Value>, begun: &BTreeMap<String, String>) -> TaskPeople {
    task.map_or_else(TaskPeople::default, |task| TaskPeople {
        talks: maybe(task, "conversation_user_id"),
        assignee: maybe(task, "assignee_user_id"),
        beginner: begun.get(word(task, "id")).cloned(),
    })
}

/// Whom something on this task is for, whoever asks and however long it
/// waited.
pub(crate) async fn audience_for(
    store: &Store,
    company: Uuid,
    route: &Route,
    task: Option<&str>,
) -> Result<Audience, ApiError> {
    let ids: Vec<_> = task.map(str::to_owned).into_iter().collect();
    let tasks = store
        .attention_tasks(company, &ReadScope::System, &ids)
        .await?;
    let begun = store.work_beginners(company, &ids).await?;
    let people = people_of(tasks.values().next(), &begun);
    Ok(audience_of(route, &people))
}

fn company_wide() -> Route {
    Route {
        company: true,
        ..Route::default()
    }
}

/// The card with the one thing to do leads the others.
fn lead_rank(card: &Card) -> u8 {
    match card.source.kind {
        SourceKind::BudgetAlert => 0,
        SourceKind::Approval => 1,
        SourceKind::FailedRun => 2,
        SourceKind::BlockerAttention => 3,
        _ => 4,
    }
}

pub(crate) fn is_set(payload: &Value, key: &str) -> bool {
    !matches!(
        payload.get(key),
        None | Some(Value::Null | Value::Bool(false))
    )
}

pub(crate) fn is_governed(payload: &Value) -> bool {
    GOVERNED.iter().any(|key| is_set(payload, key))
}

fn is_plan(payload: &Value) -> bool {
    let target = &payload["target"];
    target["type"] == "issue_document" && target["key"] == "plan"
}

/// A question that a person may leave unanswered. All others keep a gate shut
/// until somebody answers.
fn is_deferrable(row: &Value) -> bool {
    DEFERRABLE.contains(&word(row, "kind"))
        && row["effective_resolver_policy_source"] == "requested"
        && !is_governed(&row["payload"])
        && row["payload"]["target"]["type"] != "issue_document"
}

/// A question that was put off, or after which a person wrote something else.
fn is_past(row: &Value) -> bool {
    let is_put_off = row["dismissed_at"].is_string() && is_deferrable(row);
    let is_question = word(row, "kind") == "ask_user_questions" && !is_governed(&row["payload"]);
    is_put_off || (is_question && row["answered"] == true)
}

/// A confirmation that a newer one replaces.
fn asks_plainly(row: &Value) -> bool {
    row["kind"] == "request_confirmation" && replaces_others(&row["payload"])
}

fn replaces_others(payload: &Value) -> bool {
    !is_set(payload, "qualityReview") && !is_governed(payload)
}

/// Who was asked, and on which task.
fn asked(row: &Value) -> [String; 3] {
    ["issue_id", "addressee_user_id", "addressee_agent_id"].map(|key| word(row, key).to_owned())
}

/// The newest plain confirmation for each who was asked, by its time and id.
/// One that was answered has no id, so that the older ones do not come back.
fn newest_confirmations(
    open: &[Value],
    settled: &[Value],
) -> HashMap<[String; 3], (String, String)> {
    let mut newest: HashMap<[String; 3], (String, String)> = HashMap::new();
    let mut see = |who: [String; 3], when: &str, id: &str| {
        let this = (when.to_owned(), id.to_owned());
        let known = newest.entry(who).or_insert_with(|| this.clone());
        if this > *known {
            *known = this;
        }
    };
    for row in settled {
        if replaces_others(&parsed(row, "payload")) {
            see(asked(row), word(row, "created_at"), "");
        }
    }
    for row in open.iter().filter(|row| asks_plainly(row)) {
        see(asked(row), word(row, "created_at"), word(row, "id"));
    }
    newest
}

/// What a confirmation is about, for choosing how it looks.
fn request_kind(kind: &str, payload: &Value) -> Option<&'static str> {
    let has = |key: &str| {
        payload[key]
            .as_object()
            .is_some_and(|some| !some.is_empty())
    };
    let target = &payload["target"];
    match kind {
        "connection_intent" if has("accessRequest") => Some("access"),
        "connection_intent" => Some("connection"),
        "request_confirmation" if has("toolAction") => Some("tool_action"),
        "request_confirmation" if has("secretProposal") => Some("secret"),
        "request_confirmation" if has("connectionAuthorization") => Some("connection"),
        "request_confirmation"
            if target["type"] == "issue_attachment"
                || (target["type"] == "issue_document" && target["key"] != "plan") =>
        {
            Some("deliverable")
        }
        _ => None,
    }
}

fn interaction_verbs(kind: &str, payload: &Value) -> Value {
    let label = |key: &str, usual: &str| maybe(payload, key).unwrap_or_else(|| usual.to_owned());
    let accept = label("acceptLabel", "Confirm");
    let reject = label("rejectLabel", "Decline");
    match kind {
        "ask_user_questions" => verbs(&[(
            "respond",
            "Respond",
            "Submit answers to the pending questions.",
        )]),
        "request_confirmation" => verbs(&[
            (
                "accept",
                accept.as_str(),
                "Accept the pending confirmation.",
            ),
            (
                "reject",
                reject.as_str(),
                "Decline the pending confirmation.",
            ),
        ]),
        _ => verbs(&[
            ("accept", "Accept", "Accept the pending interaction."),
            (
                "reject",
                "Reject",
                "Reject the pending interaction and provide a reason when required.",
            ),
        ]),
    }
}

fn interaction_detail(kind: &str, payload: &Value, is_plan: bool, task: &str) -> Value {
    let prompt = payload["prompt"].as_str();
    let more = payload["detailsMarkdown"].as_str();
    let many = |key: &str| payload[key].as_array().map_or(0, Vec::len);
    let first = |key: &str, field: &str| maybe(&payload[key][0], field);
    match kind {
        // The text of the plan is added for the cards that are shown.
        "request_confirmation" if is_plan => json!({
            "kind": "plan_approval",
            "issueTitle": task,
            "planTitle": "Plan",
            "summaryExcerpt": more.or(prompt).and_then(excerpt),
            "images": [],
        }),
        "ask_user_questions" => json!({
            "kind": "questions",
            "questionCount": many("questions"),
            "firstQuestionText": first("questions", "prompt"),
            "images": [],
        }),
        "suggest_tasks" => json!({
            "kind": "suggested_tasks",
            "taskCount": many("tasks"),
            "firstTaskTitle": first("tasks", "title"),
            "images": [],
        }),
        "request_checkbox_confirmation" => json!({
            "kind": "checkbox_confirmation",
            "optionCount": many("options"),
            "promptExcerpt": prompt.and_then(excerpt),
            "images": [],
        }),
        "request_item_verdicts" => json!({
            "kind": "item_verdicts",
            "itemCount": many("items"),
            "promptExcerpt": prompt.and_then(excerpt),
            "images": [],
        }),
        _ => json!({
            "kind": "confirmation",
            "promptExcerpt": prompt.or(more).and_then(excerpt),
            "isPlanTarget": false,
            "images": [],
        }),
    }
}
