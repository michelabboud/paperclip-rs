//! An agent asks a person whether decisions that waited for long can be laid
//! aside (P105; TS `routes/decisions.ts`, `services/decision-retention.ts`).
//! It is a decision itself. What it is about is signed with it, as it was, so
//! that a person agrees to nothing else. Plan:
//! `docs/plans/parity/p105-proposals-to-archive.md`.

use std::collections::{BTreeMap, HashMap};

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::Response;
use axum::routing::post;
use paperclip_db::StoreError;
use paperclip_db::decision_queues::{Reviewed, Source};
use paperclip_db::resource_visibility::ReadScope;
use paperclip_domain::now;
use serde_json::{Map, Value, json};
use time::format_description::well_known::Rfc3339;
use time::{Duration, OffsetDateTime};
use uuid::Uuid;

use crate::AppState;
use crate::auth::{Actor, sha256_hex};
use crate::error::ApiError;
use crate::routes_decision_queues::{Visit, fields, source_in, word};
use crate::routes_decisions::{agent_context, create_one, json_response, parse_create_decision};
use crate::services::attention::Viewer;
use crate::services::attention_feed::Feed;
use crate::services::decision_signing::canonical_json;

/// The answer that lays them aside.
pub(crate) const ARCHIVE: &str = "archive";
const KIND: &str = "attention_archive_proposal";
/// What such a snapshot is called, before the kind and id of what waits.
const PREFIX: &str = "attention:";
const MOST_ITEMS: usize = 50;
const MOST_REASON: usize = 2_000;
const MOST_KEY: usize = 500;

pub fn routes() -> axum::Router<AppState> {
    axum::Router::new().route(
        "/api/companies/{cid}/decision-archive-proposals",
        post(propose),
    )
}

pub(crate) fn key_of(source: &Source) -> String {
    format!("{PREFIX}{}:{}", source.kind.as_str(), source.id)
}

/// What is to be laid aside, and why, by its name.
type Items = BTreeMap<String, (Source, String)>;

fn items_in(body: &Map<String, Value>) -> Result<Items, ApiError> {
    let listed = body.get("items").and_then(Value::as_array);
    let listed = listed.filter(|items| (1..=MOST_ITEMS).contains(&items.len()));
    let listed = listed.ok_or_else(|| {
        ApiError::validation(format!("items must be a list of 1 to {MOST_ITEMS}"))
    })?;
    let mut items = Items::new();
    for item in listed {
        let item = fields(item, &["sourceKind", "sourceId", "reason"])?;
        let said = |name: &str| item.get(name).and_then(Value::as_str).unwrap_or_default();
        let source = source_in(said("sourceKind"), said("sourceId"))
            .ok_or_else(|| ApiError::validation("Invalid attention source identity"))?;
        let reason = word(
            item.get("reason").unwrap_or(&Value::Null),
            "reason",
            1,
            MOST_REASON,
        )?;
        let key = key_of(&source);
        if items.insert(key, (source, reason)).is_some() {
            return Err(ApiError::validation(
                "Archive proposal items must be unique",
            ));
        }
    }
    Ok(items)
}

fn hash_of(entries: &[&Value]) -> String {
    sha256_hex(&canonical_json(&json!(entries)))
}

async fn propose(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid): Path<String>,
    Json(body): Json<Value>,
) -> Result<Response, ApiError> {
    let visit = Visit::to_change(state.clone(), &actor, &cid).await?;
    let (agent, run) = agent_context(&actor)?;
    let company = visit.company;
    let body = fields(&body, &["items", "idempotencyKey"])?;
    let items = items_in(body)?;
    let own_key = body.get("idempotencyKey");
    let own_key = own_key
        .map(|key| word(key, "idempotencyKey", 1, MOST_KEY))
        .transpose()?;

    let sources: Vec<Source> = items.values().map(|(source, _)| source.clone()).collect();
    let waiting = require_on_shelf(&visit, &state, &sources).await?;
    let states = state.store.shelf_states(company, &sources).await?;
    let mut snapshots = Map::new();
    let waiting = waiting.into_iter().zip(states);
    for ((key, (source, reason)), (waits, stands)) in items.iter().zip(waiting) {
        // Something may have happened to it just now.
        let stands = stands.filter(|stands| waits.is_still(stands));
        let stands = stands.ok_or_else(not_on_shelf)?;
        let entry = json!({
            "companyId": company,
            "sourceKind": source.kind.as_str(),
            "sourceId": source.id,
            "expectedVersion": stands["version"],
            "activityAt": stands["sourceActivityAt"],
            "reason": reason,
        });
        let snapshot = json!({
            "status": "attention",
            "assigneeAgentId": null,
            "assigneeUserId": null,
            "updatedAt": stands["sourceActivityAt"],
            "attentionArchive": entry,
            // Whoever may not read this task may not read the proposal.
            "descendantIds": waits.task.iter().collect::<Vec<_>>(),
        });
        snapshots.insert(key.clone(), snapshot);
    }
    let hash = hash_of(&entries_in(&snapshots));
    let lines: Vec<String> = items
        .values()
        .map(|(source, reason)| format!("- **{}:{}** — {reason}", source.kind.as_str(), source.id))
        .collect();
    let plural = if items.len() == 1 { "" } else { "s" };
    let mut asked = parse_create_decision(&json!({
        "title": format!("Archive {} aging decision{plural}?", items.len()),
        "body": "",
        "ruleKey": "attention.bulk_archive",
        "idempotencyKey": own_key.unwrap_or_else(|| format!("attention-archive:{hash}:{run}")),
        "continuationPolicy": "wake_origin_agent",
        "options": [
            { "id": ARCHIVE, "label": "Archive reviewed items", "style": "destructive", "effects": [] },
            { "id": "keep", "label": "Keep items", "effects": [] },
        ],
        "metadata": { "kind": KIND, "manifestHash": hash },
    }))?;
    // With many reasons it is longer than what an agent may send itself.
    asked.body_text = lines.join("\n");
    asked.more_snapshots = snapshots;
    let created = create_one(&state, company, agent, run, None, &asked).await?;
    json_response(StatusCode::CREATED, created)
}

fn not_on_shelf() -> ApiError {
    ApiError::validation("Every archive proposal item must be on the current aging shelf")
}

/// Something that is on the shelf.
struct OnShelf {
    /// The task it hangs on.
    task: Option<String>,
    /// It is there when nothing happened to it since.
    from: OffsetDateTime,
}

impl OnShelf {
    fn is_still(&self, stands: &Value) -> bool {
        let last = stands["sourceActivityAt"].as_str();
        let last = last.and_then(|at| OffsetDateTime::parse(at, &Rfc3339).ok());
        stands["archivedAt"].is_null() && last.is_some_and(|last| last <= self.from)
    }
}

/// See that all of these wait for a person, for so long that they are on the
/// shelf, and that whoever asks may read them. It is not said which is not.
async fn require_on_shelf(
    visit: &Visit,
    state: &AppState,
    sources: &[Source],
) -> Result<Vec<OnShelf>, ApiError> {
    let now = now();
    let everything = Viewer {
        user: String::new(),
        scope: ReadScope::System,
        sees_joins: true,
    };
    let feed = Feed::read(&state.store, visit.company, &everything, now).await?;
    let waits: HashMap<&Source, _> = feed
        .cards()
        .iter()
        .map(|card| (&card.source, card))
        .collect();
    let mut found = Vec::with_capacity(sources.len());
    for source in sources {
        let card = waits
            .get(source)
            .filter(|card| feed.is_on_shelf(card) && card.marks.archived_at.is_none());
        let Some(card) = card else {
            return Err(not_on_shelf());
        };
        if !visit.can_read(source).await? {
            return Err(not_on_shelf());
        }
        found.push(OnShelf {
            task: card.task.clone(),
            from: now - Duration::days(card.marks.shelf_days),
        });
    }
    Ok(found)
}

fn entries_in(snapshots: &Map<String, Value>) -> Vec<&Value> {
    let ours = snapshots.iter().filter(|(key, _)| key.starts_with(PREFIX));
    ours.map(|(_, snapshot)| &snapshot["attentionArchive"])
        .collect()
}

/// What a decision would lay aside. None when it is no such proposal. Only the
/// server puts these snapshots into a decision, so that nobody can make one
/// look like it.
pub(crate) fn proposed(decision: &Value) -> Option<Vec<Reviewed>> {
    let snapshots = decision["targetSnapshots"].as_object()?;
    let entries = entries_in(snapshots);
    let read = |entry: &&Value| {
        let source = source_in(entry["sourceKind"].as_str()?, entry["sourceId"].as_str()?)?;
        Some(Reviewed {
            source,
            version: entry["expectedVersion"].as_i64()?,
            activity: entry["activityAt"].as_str()?.to_owned(),
        })
    };
    (!entries.is_empty()).then(|| entries.iter().filter_map(read).collect())
}

/// Do what a person chose. An error says why nothing was laid aside, and is
/// kept with the decision.
pub(crate) async fn carry_out(
    state: &AppState,
    decision: &Value,
    proposal: &[Reviewed],
    person: &str,
    decider: &Actor,
) -> Result<(), String> {
    if decision["chosenOptionId"] != ARCHIVE {
        return Ok(());
    }
    let entries = decision["targetSnapshots"].as_object().map(entries_in);
    let entries = entries.unwrap_or_default();
    let is_whole = entries.len() == proposal.len();
    if !is_whole || decision["metadata"]["manifestHash"] != hash_of(&entries) {
        return Err("manifest_mismatch".to_owned());
    }
    match lay_aside(state, decision, proposal, person, decider).await {
        Ok(()) => Ok(()),
        Err(ApiError::Conflict(why)) => Err(why),
        Err(err) => {
            tracing::error!(%err, decision = %decision["id"], "could not lay aside what a person agreed to");
            Err("archive_proposal_failed".to_owned())
        }
    }
}

async fn lay_aside(
    state: &AppState,
    decision: &Value,
    proposal: &[Reviewed],
    person: &str,
    decider: &Actor,
) -> Result<(), ApiError> {
    let id = |name: &str| {
        let id = decision[name]
            .as_str()
            .and_then(|id| id.parse::<Uuid>().ok());
        id.ok_or_else(|| ApiError::internal(format!("decision without {name}")))
    };
    let (company, agent, run) = (id("companyId")?, id("originAgentId")?, id("originRunId")?);
    let asked_in = state.store.get_run_provenance(run, company, agent).await?;
    let asker = Actor::Agent {
        agent_id: agent,
        company_id: company,
        responsible_user_id: asked_in
            .and_then(|(_, person)| person)
            .unwrap_or_else(|| "unknown".to_owned()),
        run_id: Some(run),
        relayed_human_user_id: None,
    };
    // Both may still do it, and read all of it.
    let changed = || ApiError::conflict("archive_proposal_authority_changed");
    for who in [&asker, decider] {
        let visit = Visit::to_change(state.clone(), who, &company.to_string()).await;
        let visit = visit.map_err(|err| match err {
            ApiError::Forbidden(_) => changed(),
            err => err,
        })?;
        for one in proposal {
            if !visit.can_read(&one.source).await? {
                return Err(changed());
            }
        }
    }
    let shelved = state.store.shelve_reviewed(company, proposal, person).await;
    shelved.map_err(|err| match err {
        StoreError::Conflict(why) => ApiError::Conflict(why),
        err => err.into(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::routes_decisions::{
        decide_decision, dismiss_decision, get_decision, list_decisions,
    };
    use crate::routes_summary_slots::tests::{World, id_in, status_of};
    use axum::extract::Query;

    async fn told(answer: Result<Response, ApiError>) -> Result<Value, ApiError> {
        let body = answer?.into_body();
        let body = axum::body::to_bytes(body, usize::MAX).await.unwrap();
        Ok(serde_json::from_slice(&body).unwrap())
    }

    /// Two tasks that wait for a review since long, and the agent in a run.
    struct Shelf {
        w: World,
        old: [String; 2],
        agent: Actor,
    }

    const LONG_AGO: &str = "2026-01-02T00:00:00.000Z";

    impl Shelf {
        async fn new() -> Self {
            let w = World::new().await;
            let mut old = Vec::new();
            for title in ["One", "Two"] {
                let id = w.task(title, "in_review", &w.ann, false).await.to_string();
                w.run(
                    "UPDATE issues SET updated_at = ?, assignee_user_id = ? WHERE id = ?",
                    &[LONG_AGO, &crate::routes_issues::board_user_id(&w.ann), &id],
                )
                .await;
                old.push(id);
            }
            let from = w.task("Tidy up", "in_progress", &w.ann, false).await;
            let run: Uuid = w.failed_run(w.writer, Some(from)).await.parse().unwrap();
            w.run(
                "UPDATE heartbeat_runs SET status = 'running', responsible_user_id = ? WHERE id = ?",
                &[
                    &crate::routes_issues::board_user_id(&w.ann),
                    &run.to_string(),
                ],
            )
            .await;
            let agent = w.agent_in(Some(run));
            let old = old.try_into().unwrap();
            Self { w, old, agent }
        }

        async fn asks(&self, by: &Actor, ids: &[&String]) -> Result<Value, ApiError> {
            let items: Vec<_> = ids
                .iter()
                .map(|id| json!({ "sourceKind": "review", "sourceId": id, "reason": " Old. " }))
                .collect();
            let at = Path(self.w.company.to_string());
            let state = State(self.w.state.clone());
            told(propose(state, by.clone(), at, Json(json!({ "items": items }))).await).await
        }

        async fn answers(&self, by: &Actor, decision: &Value, option: &str) -> Value {
            let at = Path(id_in(&decision["id"]).to_string());
            let body = Json(json!({ "optionId": option }));
            let state = State(self.w.state.clone());
            told(decide_decision(state, by.clone(), at, body).await)
                .await
                .unwrap()
        }

        /// Which of the two are laid aside, and why.
        async fn aside(&self) -> Vec<Option<String>> {
            let store = &self.w.state.store;
            let sources = self
                .old
                .each_ref()
                .map(|id| source_in("review", id).unwrap());
            let states = store.shelf_states(self.w.company, &sources).await.unwrap();
            let why = |state: Option<Value>| Some(state?["archivedReason"].as_str()?.to_owned());
            states.into_iter().map(why).collect()
        }

        async fn is_changed(&self, decision: &Value) -> Value {
            let at = Path(self.w.company.to_string());
            let query = Query(HashMap::from([("status".to_owned(), "open".to_owned())]));
            let state = State(self.w.state.clone());
            let all = told(list_decisions(state, self.w.ann.clone(), at, query).await).await;
            let all = all.unwrap();
            let all = all.as_array().unwrap();
            let found = all.iter().find(|one| one["id"] == decision["id"]).unwrap();
            found["targetChanged"].clone()
        }
    }

    #[tokio::test]
    async fn a_person_agrees_to_lay_old_ones_aside() {
        let s = Shelf::new().await;
        let [one, two] = &s.old;
        let asked = s.asks(&s.agent, &[two, one]).await.unwrap();
        assert_eq!(asked["title"], "Archive 2 aging decisions?");
        assert_eq!(asked["metadata"]["kind"], KIND);
        assert!(asked["body"].as_str().unwrap().contains("** — Old."));
        // Asked again in the same run, it is the same question.
        let again = s.asks(&s.agent, &[one, two]).await.unwrap();
        assert_eq!(again["id"], asked["id"]);
        let same = json!({
            format!("attention:review:{one}"): false, format!("attention:review:{two}"): false,
        });
        assert_eq!(s.is_changed(&asked).await, same);
        assert_eq!(s.aside().await, [None, None]);

        let done = s.answers(&s.w.ann, &asked, ARCHIVE).await;
        assert_eq!(done["executionStatus"], "succeeded", "{done}");
        let agreed = Some("accepted_proposal".to_owned());
        assert_eq!(s.aside().await, [agreed.clone(), agreed]);
        // They are not on the shelf any more.
        assert_eq!(status_of(s.asks(&s.agent, &[one]).await), 422);
    }

    #[tokio::test]
    async fn nothing_is_laid_aside_without_that_answer() {
        let s = Shelf::new().await;
        let [one, two] = &s.old;
        let asked = s.asks(&s.agent, &[one]).await.unwrap();
        let done = s.answers(&s.w.ann, &asked, "keep").await;
        assert_eq!(done["executionStatus"], "succeeded");
        let asked = s.asks(&s.agent, &[two]).await.unwrap();
        let at = Path(id_in(&asked["id"]).to_string());
        let state = State(s.w.state.clone());
        let gone = dismiss_decision(state, s.w.ann.clone(), at, Json(json!({}))).await;
        assert_eq!(told(gone).await.unwrap()["chosenOptionId"], "keep");
        assert_eq!(s.aside().await, [None, None]);
    }

    #[tokio::test]
    async fn all_stay_when_something_happened_to_one() {
        let s = Shelf::new().await;
        let [one, two] = &s.old;
        let asked = s.asks(&s.agent, &[one, two]).await.unwrap();
        s.w.run(
            "UPDATE issues SET updated_at = '2026-01-03T00:00:00.000Z' WHERE id = ?",
            &[two],
        )
        .await;
        let changed = s.is_changed(&asked).await;
        assert_eq!(changed[format!("attention:review:{one}")], false);
        assert_eq!(changed[format!("attention:review:{two}")], true);
        let done = s.answers(&s.w.ann, &asked, ARCHIVE).await;
        assert_eq!(done["executionStatus"], "failed");
        assert_eq!(
            done["metadata"]["archiveProposalError"],
            "archive_proposal_stale"
        );
        assert_eq!(s.aside().await, [None, None]);
    }

    #[tokio::test]
    async fn who_may_not_read_one_of_them_does_not_see_the_question() {
        let s = Shelf::new().await;
        let [one, two] = &s.old;
        let asked = s.asks(&s.agent, &[one, two]).await.unwrap();
        let sees = |by: &Actor| {
            let at = Path(id_in(&asked["id"]).to_string());
            get_decision(State(s.w.state.clone()), by.clone(), at)
        };
        assert_eq!(status_of(sees(&s.w.ben).await), 200);
        s.w.run(
            "UPDATE issues SET visibility = 'private', privacy_root_issue_id = id WHERE id = ?",
            &[two],
        )
        .await;
        assert_eq!(status_of(sees(&s.w.ben).await), 404);
        assert_eq!(status_of(sees(&s.w.ann).await), 200);
    }

    #[test]
    fn what_changed_just_now_is_not_on_the_shelf() {
        let from = OffsetDateTime::parse("2026-02-01T00:00:00Z", &Rfc3339).unwrap();
        let waits = OnShelf { task: None, from };
        let stands = |at: &str, archived: Value| {
            waits.is_still(&json!({ "sourceActivityAt": at, "archivedAt": archived }))
        };
        assert!(stands(LONG_AGO, Value::Null));
        assert!(!stands("2026-02-01T00:00:01.000Z", Value::Null));
        assert!(!stands(LONG_AGO, json!(LONG_AGO)));
    }

    #[tokio::test]
    async fn an_agent_that_is_not_trusted_any_more_has_nothing_laid_aside() {
        let s = Shelf::new().await;
        let asked = s.asks(&s.agent, &[&s.old[0]]).await.unwrap();
        s.w.distrust().await;
        let done = s.answers(&s.w.ann, &asked, ARCHIVE).await;
        assert_eq!(
            done["metadata"]["archiveProposalError"],
            "archive_proposal_authority_changed"
        );
        assert_eq!(s.aside().await, [None, None]);
        assert_eq!(status_of(s.asks(&s.agent, &[&s.old[0]]).await), 403);
    }

    #[tokio::test]
    async fn only_what_waits_since_long_can_be_proposed_by_an_agent_in_a_run() {
        let s = Shelf::new().await;
        let one = &s.old[0];
        let fresh = s.w.task("New", "in_review", &s.w.ann, false).await;
        for (ids, status) in [
            (vec![one, &fresh.to_string()], 422),
            (vec![one, one], 422),
            (vec![], 422),
        ] {
            assert_eq!(status_of(s.asks(&s.agent, &ids).await), status, "{ids:?}");
        }
        assert_eq!(status_of(s.asks(&s.w.ann, &[one]).await), 403);
        assert_eq!(status_of(s.asks(&s.w.agent_in(None), &[one]).await), 403);
        // A decision of an agent that only says it was one is none.
        let forged = json!({ "metadata": { "kind": KIND }, "targetSnapshots": {} });
        assert_eq!(proposed(&forged), None);
    }

    #[tokio::test]
    async fn no_agent_is_stuck_in_its_setup() {
        let w = World::new().await;
        let retries = |by: Actor| {
            let at = Path(w.writer.to_string());
            crate::routes_core::retry_lifecycle(State(w.state.clone()), by, at)
        };
        let refused = retries(w.ann.clone()).await.unwrap_err();
        assert_eq!(refused.told(), "Cannot retry an agent in state ready");
        assert_eq!(status_of(retries(w.ann.clone()).await), 409);
        assert_eq!(status_of(retries(w.agent_in(None)).await), 403);
    }
}
