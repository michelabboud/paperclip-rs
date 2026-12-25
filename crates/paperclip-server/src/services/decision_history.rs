//! How settled questions, decisions and approvals are told (W4-17, slice
//! A-3). Mirrors TS `services/decision-history.ts`.

use std::cmp::Ordering;
use std::collections::HashMap;

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use paperclip_db::Store;
use paperclip_db::decision_history::{SETTLED_KINDS, SettledQuery};
use paperclip_db::decision_queues::{Source, SourceKind};
use paperclip_db::resource_visibility::ReadScope;
use serde_json::{Value, json};
use uuid::Uuid;

use super::attention_rules::at;
use crate::error::ApiError;
use crate::routes_access::url_encode_component;

fn sort_name(oldest_first: bool) -> &'static str {
    if oldest_first { "oldest" } else { "newest" }
}

/// The time and the key after which to go on.
pub(crate) fn read_cursor(text: &str, oldest_first: bool) -> Option<(String, String)> {
    let said = URL_SAFE_NO_PAD.decode(text).ok()?;
    let said: Value = serde_json::from_slice(&said).ok()?;
    let (when, key) = (said["at"].as_str()?, said["id"].as_str()?);
    let (kind, id) = key.split_once(':')?;
    let is_ours = said["sort"] == sort_name(oldest_first)
        && at(when).is_some()
        && Uuid::parse_str(id).is_ok()
        && SourceKind::parse(kind).is_some_and(|kind| SETTLED_KINDS.contains(&kind));
    is_ours.then(|| (when.to_owned(), key.to_owned()))
}

/// A part of the history, and where the next one begins.
pub(crate) async fn page(
    store: &Store,
    company: Uuid,
    scope: &ReadScope,
    wanted: &SettledQuery,
) -> Result<Value, ApiError> {
    let prefix = store.get_company(company).await?.issue_prefix;
    // One more of each, to know whether there is more.
    let more = SettledQuery {
        limit: wanted.limit + 1,
        ..wanted.clone()
    };
    let mut items = Vec::new();
    for kind in SETTLED_KINDS {
        let rows = store.settled(company, kind, scope, &more).await?;
        items.extend(rows.iter().map(|row| item(kind, row, &prefix)));
    }
    let word = |item: &Value, key: &str| item[key].as_str().unwrap_or_default().to_owned();
    let order = |left: &Value, right: &Value| -> Ordering {
        let key = |item: &Value| (word(item, "resolvedAt"), word(item, "id"));
        let order = key(left).cmp(&key(right));
        if wanted.oldest_first {
            order
        } else {
            order.reverse()
        }
    };
    items.sort_by(order);
    let has_more = items.len() > wanted.limit;
    items.truncate(wanted.limit);
    let cursor = items.last().filter(|_| has_more).map(|last| {
        let sort = sort_name(wanted.oldest_first);
        let said = json!({ "at": last["resolvedAt"], "id": last["id"], "sort": sort });
        URL_SAFE_NO_PAD.encode(said.to_string())
    });

    let sources: Vec<_> = items
        .iter()
        .filter_map(|item| {
            Some(Source {
                kind: SourceKind::parse(item["sourceKind"].as_str()?)?,
                id: word(item, "sourceId"),
            })
        })
        .collect();
    let mut for_whom = HashMap::new();
    for details in store.settled_for_others(company, &sources).await? {
        let receipt = &details["receipt"];
        // Giving it away was no answer.
        if receipt["outcome"] == "transferred" {
            continue;
        }
        let key = format!(
            "{}:{}",
            word(receipt, "sourceKind"),
            word(receipt, "sourceId")
        );
        for_whom
            .entry(key)
            .or_insert_with(|| details["handledForUserId"].clone());
    }
    for item in &mut items {
        let person = for_whom.remove(&word(item, "id"));
        item["handledForUserId"] = person.unwrap_or(Value::Null);
    }
    Ok(json!({ "items": items, "nextCursor": cursor }))
}

fn parsed(row: &Value, key: &str) -> Value {
    let text = row[key].as_str().unwrap_or_default();
    serde_json::from_str(text).unwrap_or_default()
}

fn said(value: &Value) -> Option<&str> {
    value.as_str().filter(|text| !text.trim().is_empty())
}

/// What a person did, and more about it.
type Deed = Option<(&'static str, Option<String>)>;

/// How it ended, in words.
struct Ending {
    label: String,
    deed: Deed,
    /// `withdrawn`, `skipped` or `issue_closed`.
    special: Option<&'static str>,
    reason: Option<String>,
}

fn item(kind: SourceKind, row: &Value, prefix: &str) -> Value {
    let id = row["source_id"].as_str().unwrap_or_default();
    let by_person = row["by_user"].is_string();
    let status = row["status"].as_str().unwrap_or_default();
    let mut target = Value::Null;
    let ending = match kind {
        SourceKind::Interaction => {
            target = target_of(&parsed(row, "payload"));
            question_ending(&row["kind"], status, &parsed(row, "result"), by_person)
        }
        SourceKind::Decision => {
            let choices = parsed(row, "payload");
            let mut choices = choices.as_array().into_iter().flatten();
            let chosen = choices.find(|choice| choice["id"] == row["chosen"]);
            let chosen = chosen.and_then(|choice| choice["label"].as_str());
            let reason = parsed(row, "result")["cancelReason"].clone();
            decision_ending(status, chosen, by_person, &reason)
        }
        _ => approval_ending(&row["kind"], status, by_person, &row["note"]),
    };
    let href = if kind == SourceKind::Approval {
        format!("/{}/approvals/{id}", url_encode_component(prefix))
    } else {
        href_of(kind, row, prefix, &target)
    };
    let title = said(&row["title"]).or(row["issue_title"].as_str());
    json!({
        "id": format!("{}:{id}", kind.as_str()),
        "sourceKind": kind.as_str(),
        "sourceId": id,
        "issueId": row["issue_id"],
        "issueIdentifier": row["issue_identifier"],
        "issueTitle": row["issue_title"],
        "agentId": row["agent_id"],
        "agentName": row["agent_name"],
        "projectId": row["project_id"],
        "projectName": row["project_name"],
        "title": title,
        "outcome": status,
        "label": ending.label,
        "action": ending.deed.map(|(outcome, detail)| json!({ "outcome": outcome, "detail": detail })),
        "resultOutcome": ending.special,
        "reason": ending.reason,
        "resolvedAt": row["at"],
        "resolvedByUserId": row["by_user"],
        "resolvedByAgentId": row["by_agent"],
        "target": target,
        "href": href,
    })
}

/// How many things of a review were approved, rejected and put off.
fn verdicts(result: &Value) -> Option<String> {
    let items = result["items"].as_array()?;
    if result["outcome"] != "resolved" {
        return None;
    }
    let counts: Vec<_> = [
        ("approve", "approved"),
        ("reject", "rejected"),
        ("defer", "deferred"),
    ]
    .into_iter()
    .filter_map(|(verdict, word)| {
        let count = items.iter().filter(|item| item["verdict"] == verdict);
        let count = count.count();
        (count > 0).then(|| format!("{count} {word}"))
    })
    .collect();
    Some(if counts.is_empty() {
        "Review recorded".to_owned()
    } else {
        counts.join(" · ")
    })
}

fn question_word(outcome: &str) -> Option<&'static str> {
    Some(match outcome {
        "accepted" => "Approved",
        "rejected" => "Changes requested",
        "answered" => "Answers recorded",
        "cancelled" => "Cancelled",
        "expired" => "Expired",
        "failed" => "Failed",
        "stale_target" | "superseded_by_newer_request" => "Superseded",
        "superseded_by_comment" => "Answered in task",
        "withdrawn" => "Withdrawn",
        "withdrawn_by_user" => "Withdrawn by user",
        "skipped" => "Skipped",
        "issue_closed" => "Closed with task",
        _ => return None,
    })
}

const RECORDED: &str = "Decision recorded";

fn question_ending(kind: &Value, status: &str, result: &Value, by_person: bool) -> Ending {
    let is_review = kind == "request_item_verdicts";
    let verdicts = verdicts(result).filter(|_| is_review);
    let outcome = result["outcome"].as_str().unwrap_or(status);
    let special = ["withdrawn", "skipped", "issue_closed"]
        .into_iter()
        .find(|special| result["outcome"] == *special);
    let word = match outcome {
        "withdrawn" if by_person => "withdrawn_by_user",
        other => other,
    };
    let word = question_word(word).or_else(|| question_word(status));
    let deed: Deed = match (special, status) {
        _ if !by_person => None,
        (Some("issue_closed"), _) => None,
        (Some(special), _) => Some((special, None)),
        (None, "accepted") => Some(("approved", None)),
        (None, "rejected") => Some(("changes_requested", None)),
        (None, "answered") => Some(("answered", verdicts.clone())),
        _ => None,
    };
    let reason = said(&result["reason"]).or_else(|| said(&result["cancellationReason"]));
    Ending {
        label: verdicts.unwrap_or_else(|| word.unwrap_or(RECORDED).to_owned()),
        deed,
        special,
        reason: reason.map(str::to_owned),
    }
}

fn decision_ending(status: &str, chosen: Option<&str>, by_person: bool, reason: &Value) -> Ending {
    let is_withdrawn = status == "cancelled" && by_person;
    let label = chosen.unwrap_or(match status {
        "expired" => "Expired",
        "cancelled" if by_person => "Withdrawn by user",
        "cancelled" => "Cancelled",
        _ => RECORDED,
    });
    let deed: Deed = match status {
        "decided" if by_person => Some(("decided", chosen.map(str::to_owned))),
        _ if is_withdrawn => Some(("withdrawn", None)),
        _ => None,
    };
    Ending {
        label: label.to_owned(),
        deed,
        special: is_withdrawn.then_some("withdrawn"),
        reason: said(reason).map(str::to_owned),
    }
}

fn approval_ending(kind: &Value, status: &str, by_person: bool, note: &Value) -> Ending {
    // Approving to go over a budget raises it.
    let is_budget = kind == "budget_override_required";
    let (label, deed) = match status {
        "approved" if is_budget => ("Limit raised", Some("limit_raised")),
        "rejected" if is_budget => ("Kept paused", Some("kept_paused")),
        "approved" => ("Approved", Some("approved")),
        "rejected" => ("Rejected", Some("rejected")),
        "revision_requested" => ("Revision requested", Some("revision_requested")),
        "cancelled" if by_person => ("Withdrawn by user", Some("withdrawn")),
        "cancelled" => ("Cancelled", None),
        _ => (RECORDED, None),
    };
    let is_cancelled = status == "cancelled";
    Ending {
        label: label.to_owned(),
        deed: deed.filter(|_| by_person).map(|deed| (deed, None)),
        special: (is_cancelled && by_person).then_some("withdrawn"),
        reason: said(note).filter(|_| is_cancelled).map(str::to_owned),
    }
}

/// The document or file that was looked at, in the version of that time.
fn target_of(payload: &Value) -> Value {
    let target = &payload["target"];
    let text = |key: &str| target[key].as_str();
    match target["type"].as_str() {
        Some("issue_document") => {
            let (Some(key), Some(revision)) = (text("key"), text("revisionId")) else {
                return Value::Null;
            };
            let mut found = json!({ "kind": "issue_document", "key": key, "revisionId": revision });
            if let Some(task) = said(&target["issueId"]) {
                found["issueId"] = json!(task);
            }
            found
        }
        Some("issue_attachment") => text("attachmentId").map_or(
            Value::Null,
            |id| json!({ "kind": "issue_attachment", "attachmentId": id }),
        ),
        _ => Value::Null,
    }
}

/// Where it can be seen on its task. Addresses that somebody wrote into it are
/// not followed.
fn href_of(kind: SourceKind, row: &Value, prefix: &str, target: &Value) -> String {
    let id = row["source_id"].as_str().unwrap_or_default();
    let task = row["issue_identifier"].as_str();
    let task = task.or(row["issue_id"].as_str()).unwrap_or_default();
    let path = format!(
        "/{}/issues/{}",
        url_encode_component(prefix),
        url_encode_component(task)
    );
    let what = if kind == SourceKind::Interaction {
        "interaction"
    } else {
        "decision"
    };
    let part = |key: &str| target[key].as_str().map(url_encode_component);
    if let (Some(key), Some(revision)) = (part("key"), part("revisionId")) {
        let of_task = part("issueId").map(|task| format!("&documentIssue={task}"));
        let of_task = of_task.unwrap_or_default();
        return format!("{path}#document-{key}&revision={revision}&{what}={id}{of_task}");
    }
    match part("attachmentId") {
        Some(file) => format!("{path}#{what}-{id}&attachment={file}"),
        None => format!("{path}#{what}-{id}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn endings_are_told_in_the_words_of_what_was_done() {
        let ending = |kind: &str, status: &str, result: Value, by_person: bool| {
            let ending = question_ending(&json!(kind), status, &result, by_person);
            (ending.label, ending.deed.map(|(deed, _)| deed))
        };
        let plain = "request_confirmation";
        let owned = |label: &str, deed| (label.to_owned(), deed);
        assert_eq!(
            ending(plain, "accepted", json!({ "outcome": "accepted" }), true),
            owned("Approved", Some("approved"))
        );
        assert_eq!(
            ending(plain, "accepted", Value::Null, false),
            owned("Approved", None)
        );
        let back = json!({ "outcome": "withdrawn" });
        assert_eq!(
            ending(plain, "cancelled", back.clone(), true),
            owned("Withdrawn by user", Some("withdrawn"))
        );
        assert_eq!(
            ending(plain, "cancelled", back, false),
            owned("Withdrawn", None)
        );
        assert_eq!(
            ending(plain, "expired", json!({ "outcome": "issue_closed" }), true),
            owned("Closed with task", None)
        );
        let many = json!({ "outcome": "resolved", "items": [
            { "verdict": "approve" }, { "verdict": "approve" }, { "verdict": "defer" },
        ] });
        assert_eq!(
            ending("request_item_verdicts", "answered", many, true),
            owned("2 approved · 1 deferred", Some("answered"))
        );

        let budget = json!("budget_override_required");
        let kept = approval_ending(&budget, "rejected", true, &json!("Too much"));
        assert_eq!((kept.label.as_str(), kept.reason), ("Kept paused", None));
        let back = approval_ending(&json!("hire"), "cancelled", true, &json!("Too late"));
        assert_eq!(back.special, Some("withdrawn"));
        assert_eq!(back.reason.as_deref(), Some("Too late"));
    }

    #[test]
    fn a_link_leads_to_what_was_looked_at() {
        let row = json!({ "source_id": "q1", "issue_identifier": "SUM-1" });
        let target = target_of(&json!({ "target": {
            "type": "issue_document", "key": "a b", "revisionId": "r&1", "href": "https://x.test",
        } }));
        assert_eq!(
            href_of(SourceKind::Interaction, &row, "SUM", &target),
            "/SUM/issues/SUM-1#document-a%20b&revision=r%261&interaction=q1"
        );
        assert_eq!(
            href_of(SourceKind::Decision, &row, "SUM", &Value::Null),
            "/SUM/issues/SUM-1#decision-q1"
        );
    }

    #[test]
    fn only_our_cursors_are_read() {
        let id = Uuid::now_v7();
        let cursor = |at: &str, id: String, sort: &str| {
            URL_SAFE_NO_PAD.encode(json!({ "at": at, "id": id, "sort": sort }).to_string())
        };
        let when = "2026-01-01T00:00:00.000Z";
        let good = cursor(when, format!("approval:{id}"), "newest");
        assert!(read_cursor(&good, false).is_some());
        assert!(read_cursor(&good, true).is_none());
        for wrong in [
            cursor("then", format!("approval:{id}"), "newest"),
            cursor(when, format!("review:{id}"), "newest"),
            cursor(when, "approval:x".to_owned(), "newest"),
            "x".to_owned(),
        ] {
            assert!(read_cursor(&wrong, false).is_none(), "{wrong}");
        }
    }
}
