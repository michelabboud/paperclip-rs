//! What of the cards is shown to somebody: the views with their numbers, the
//! order, the pages, and what stands beside the cards of a page (W4-17,
//! W4-13).

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet, HashMap};

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use paperclip_db::Store;
use paperclip_db::decision_queues::SourceKind;
use serde_json::{Value, json};
use time::{Duration, OffsetDateTime};
use uuid::Uuid;

use super::attention::{Card, Viewer, by_activity, collect};
use super::attention_rules::{Audience, at, decide_order, excerpt};
use crate::error::ApiError;
use crate::routes_execution_workspaces::project_url_key;
use crate::routes_mcp4::fmt_time;

const PAGE: usize = 50;
const MOST_ON_PAGE: usize = 100;
/// How many pictures stand on a card.
const PICTURES: usize = 4;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum View {
    /// What comes back by itself.
    Waiting,
    Mine,
    Unassigned,
    Company,
    /// What the viewer hid.
    Archived,
    #[default]
    All,
}

impl View {
    pub fn parse(word: &str) -> Option<Self> {
        Some(match word {
            "waiting" => Self::Waiting,
            "mine" => Self::Mine,
            "unassigned" => Self::Unassigned,
            "company" => Self::Company,
            "archived" => Self::Archived,
            "all" => Self::All,
            _ => return None,
        })
    }

    fn holds(self, audience: &Audience, user: &str) -> bool {
        match self {
            Self::Mine => audience.is(user),
            Self::Unassigned => *audience == Audience::Nobody,
            Self::Company => *audience == Audience::Company,
            Self::Waiting | Self::Archived | Self::All => true,
        }
    }
}

/// Which cards are wanted.
#[derive(Debug, Clone, Default)]
pub(crate) struct Wanted {
    pub view: View,
    /// With those that the viewer hid or put off.
    pub with_hidden: bool,
    /// Those laid aside, and no others.
    pub is_shelf: bool,
    /// All at once, without pages.
    pub is_whole: bool,
    pub since: Option<OffsetDateTime>,
    pub until: Option<OffsetDateTime>,
    pub queue: Option<String>,
    pub by_decision: bool,
    pub cursor: Option<String>,
    pub limit: Option<usize>,
}

/// The cards of a company as one viewer has them.
pub(crate) struct Feed<'a> {
    store: &'a Store,
    company: Uuid,
    viewer: &'a Viewer,
    now: OffsetDateTime,
    cards: Vec<Card>,
}

impl<'a> Feed<'a> {
    pub async fn read(
        store: &'a Store,
        company: Uuid,
        viewer: &'a Viewer,
        now: OffsetDateTime,
    ) -> Result<Self, ApiError> {
        Ok(Self {
            store,
            company,
            viewer,
            now,
            cards: collect(store, company, viewer, now).await?,
        })
    }

    pub fn cards(&self) -> &[Card] {
        &self.cards
    }

    /// Whether it waited so long that it is on the shelf.
    pub fn is_on_shelf(&self, card: &Card) -> bool {
        let shelf_from = self.now - Duration::days(card.marks.shelf_days);
        at(&card.activity).is_some_and(|activity| activity <= shelf_from)
    }

    /// Whether somebody put this off for everybody.
    fn is_put_off(&self, card: &Card) -> bool {
        let until = card.marks.snoozed_until.as_deref().and_then(at);
        until.is_some_and(|until| until > self.now)
    }

    fn comes_back(card: &Card) -> bool {
        let hidden = card.hidden.as_ref();
        hidden.is_some_and(|hidden| hidden.is_active && hidden.kind == "snooze")
    }

    /// The cards that are wanted. A card that follows another one is there
    /// when that one is.
    fn select(&self, wanted: &Wanted) -> Vec<&Card> {
        let by_id: HashMap<_, _> = self.cards.iter().map(|card| (card.id(), card)).collect();
        let is_wanted = |member: &&Card| {
            let lead = member.follows().and_then(|id| by_id.get(id).copied());
            let card = lead.unwrap_or(member);
            let is_in_view = match wanted.view {
                View::Waiting => Self::comes_back(card),
                View::Archived => card.is_hidden(),
                view => {
                    view.holds(&card.audience, &self.viewer.user)
                        && (wanted.with_hidden || !card.is_hidden())
                }
            };
            let activity = at(&card.activity).unwrap_or(OffsetDateTime::UNIX_EPOCH);
            is_in_view
                && card.marks.archived_at.is_some() == wanted.is_shelf
                && (wanted.with_hidden || !self.is_put_off(card))
                && wanted.since.is_none_or(|since| activity >= since)
                && wanted.until.is_none_or(|until| activity <= until)
                && wanted.queue.as_ref().is_none_or(|key| {
                    let mut queues = card.marks.queues.iter();
                    queues.any(|queue| queue["key"] == json!(key))
                })
        };
        self.cards.iter().filter(is_wanted).collect()
    }

    /// The numbers of all views, whatever is wanted. Cards for the same thing
    /// count as one.
    fn counts(&self, shown: &[&Card]) -> Value {
        let user = &self.viewer.user;
        let [
            mut mine,
            mut unassigned,
            mut company,
            mut hidden,
            mut all,
            mut waiting,
        ] = [0; 6];
        let mut next: Option<&str> = None;
        for card in &self.cards {
            let is_away = card.marks.archived_at.is_some() || self.is_put_off(card);
            if card.follows().is_some() || is_away {
                continue;
            }
            if Self::comes_back(card) {
                waiting += 1;
            }
            if card.is_hidden() {
                hidden += 1;
                let until = card.hidden.as_ref().and_then(|one| one.until.as_deref());
                next = match (next, until) {
                    (Some(next), Some(until)) => Some(next.min(until)),
                    (next, until) => next.or(until),
                };
                continue;
            }
            all += 1;
            mine += i32::from(View::Mine.holds(&card.audience, user));
            unassigned += i32::from(View::Unassigned.holds(&card.audience, user));
            company += i32::from(View::Company.holds(&card.audience, user));
        }
        let mut kinds: BTreeMap<_, i32> = SourceKind::ALL
            .into_iter()
            .map(|kind| (kind.as_str(), 0))
            .collect();
        for card in shown {
            *kinds.entry(card.source.kind.as_str()).or_default() += 1;
        }
        let mut counts = json!({
            "companyId": self.company,
            "generatedAt": fmt_time(self.now),
            "totalCount": shown.len(),
            "deskBadgeCount": mine,
            "viewCounts": {
                "mine": mine,
                "unassigned": unassigned,
                "company": company,
                "archived": hidden,
                "all": all,
            },
            "countsBySourceKind": kinds,
        });
        if waiting > 0 {
            counts["waitingCount"] = json!(waiting);
        }
        if let Some(next) = next {
            counts["nextSnoozeAt"] = json!(next);
        }
        counts
    }

    pub fn summary(&self) -> Value {
        self.counts(&self.select(&Wanted::default()))
    }

    /// The numbers, and the tasks that wait for a person.
    pub fn tasks(&self) -> Value {
        let shown = self.select(&Wanted::default());
        let mut seen = BTreeSet::new();
        let ids: Vec<_> = shown
            .iter()
            .filter_map(|card| {
                let subject = &card.body["subject"];
                let own = (subject["kind"] == "issue").then(|| subject["id"].as_str());
                card.body["relatedIssue"]["id"].as_str().or(own.flatten())
            })
            .filter(|id| seen.insert(*id))
            .collect();
        let mut tasks = self.counts(&shown);
        tasks["taskIds"] = json!(ids);
        tasks
    }

    pub async fn page(&self, wanted: &Wanted) -> Result<Value, ApiError> {
        let shown = self.select(wanted);
        let counts = self.counts(&shown);
        let held_up = self.held_up(&shown).await?;
        let ranked = self.ranked(shown, wanted.by_decision, &held_up);
        let (from, to) = bounds(&ranked, wanted)?;
        let mut page = Vec::new();
        for (index, card) in ranked.iter().enumerate().take(to).skip(from) {
            let held_up = held_up
                .get(&card.source.id)
                .filter(|_| card.source.kind == SourceKind::BlockerAttention);
            page.push(self.card_json(card, index + 1, held_up));
        }
        self.dress(&ranked[from..to], &mut page).await?;
        let mut feed = counts;
        let is_last = to == ranked.len();
        feed["nextCursor"] = match ranked[from..to].last() {
            Some(last) if !is_last => json!(cursor_after(last, wanted.by_decision)),
            _ => Value::Null,
        };
        feed["items"] = Value::Array(page);
        Ok(feed)
    }

    /// How much open work hangs on each blocked task that is shown, as far as
    /// the viewer may know of it.
    async fn held_up(&self, shown: &[&Card]) -> Result<HashMap<String, usize>, ApiError> {
        let blockers: Vec<_> = shown
            .iter()
            .filter(|card| card.source.kind == SourceKind::BlockerAttention)
            .map(|card| card.source.id.clone())
            .collect();
        let pairs = self.store.work_held_up(self.company, &blockers).await?;
        let ids: BTreeSet<Uuid> = pairs.iter().filter_map(|(_, id)| id.parse().ok()).collect();
        let readable = self
            .store
            .readable_issue_ids(self.company, &self.viewer.scope, &ids)
            .await?;
        let mut counts: HashMap<_, _> = blockers.into_iter().map(|id| (id, 0)).collect();
        for (blocker, id) in pairs {
            if id.parse().is_ok_and(|id| readable.contains(&id)) {
                *counts.entry(blocker).or_default() += 1;
            }
        }
        Ok(counts)
    }

    /// In the wanted order. Blocked tasks keep their places among the others,
    /// but the one that holds up most comes first of them, and a card that
    /// follows another one comes right after it.
    fn ranked<'c>(
        &self,
        mut cards: Vec<&'c Card>,
        by_decision: bool,
        held_up: &HashMap<String, usize>,
    ) -> Vec<&'c Card> {
        let order = |left: &&Card, right: &&Card| {
            if by_decision {
                self.by_decision(left, right)
            } else {
                by_activity(left, right)
            }
        };
        cards.sort_by(order);
        let is_blocker = |card: &&Card| card.source.kind == SourceKind::BlockerAttention;
        let mut blockers: Vec<_> = cards.iter().copied().filter(is_blocker).collect();
        let weight = |card: &&Card| held_up.get(&card.source.id).copied().unwrap_or(0);
        blockers.sort_by_key(|card| std::cmp::Reverse(weight(card)));
        let mut blockers = blockers.into_iter();
        for card in &mut cards {
            if is_blocker(card)
                && let Some(next) = blockers.next()
            {
                *card = next;
            }
        }
        let ids: BTreeSet<_> = cards.iter().map(|card| card.id()).collect();
        let mut followers: HashMap<&str, Vec<&Card>> = HashMap::new();
        for card in cards.iter().copied() {
            if let Some(lead) = card.follows().filter(|lead| ids.contains(*lead)) {
                followers.entry(lead).or_default().push(card);
            }
        }
        let mut ranked = Vec::with_capacity(cards.len());
        for card in cards.iter().copied() {
            if card.follows().is_none_or(|lead| !ids.contains(lead)) {
                ranked.push(card);
                let after = followers.remove(card.id().as_str());
                ranked.extend(after.unwrap_or_default());
            }
        }
        ranked
    }

    fn by_decision(&self, left: &Card, right: &Card) -> Ordering {
        let day = |card: &Card| decide_order(card.marks.decide_by.as_deref(), self.now);
        // One that does not run out comes last.
        let end = |card: &Card| {
            let end = card.body["expiresAt"].as_str().map(str::to_owned);
            (end.is_none(), end)
        };
        day(left)
            .cmp(&day(right))
            .then_with(|| end(left).cmp(&end(right)))
            .then_with(|| left.severity.cmp(&right.severity))
            .then_with(|| by_activity(left, right))
    }

    fn card_json(&self, card: &Card, rank: usize, held_up: Option<&usize>) -> Value {
        let (marks, mut body) = (&card.marks, card.body.clone());
        if let Some(count) = held_up {
            let noun = if *count == 1 { "task" } else { "tasks" };
            let is_stalled = card.body["entryRule"]
                .as_str()
                .is_some_and(|rule| rule.contains("'stalled'"));
            let why = if is_stalled {
                format!("Blocks {count} {noun}; choose the next owner or action.")
            } else {
                format!("Blocks {count} {noun} and needs human attention.")
            };
            // Whoever is named was told already what to do.
            body.entry("whyNow").or_insert(json!(why));
            body["detail"]["blockedTaskCount"] = json!(count);
        }
        let queues: Vec<_> = marks
            .queues
            .iter()
            .map(|queue| json!({ "key": queue["key"], "title": queue["title"] }))
            .collect();
        let hidden = card.hidden.as_ref().map(|hidden| {
            json!({
                "kind": hidden.kind,
                "dismissedAt": hidden.at,
                "snoozedUntil": hidden.until,
                "isActive": hidden.is_active,
            })
        });
        let joined = card.joined.as_ref();
        let more = json!({
            "id": card.id(),
            "companyId": self.company,
            "sourceKind": card.source.kind.as_str(),
            "dedupKey": card.key,
            "dismissalKey": card.hidden_key(),
            "severity": card.severity.as_str(),
            "activityAt": card.activity,
            "createdAt": card.created,
            "updatedAt": card.updated,
            "rank": rank,
            "audience": card.audience.to_json(),
            "stale": card.old_because.map(|reason| json!({ "reason": reason })),
            "required": card.is_required,
            "changeFingerprint": card.fingerprint,
            "closeModes": card.close_modes(),
            "dismissal": hidden,
            "obligationKey": joined.map(|(about, _)| about),
            "obligationLeadId": joined.map(|(_, lead)| lead),
            "queues": queues,
            "shelf": self.is_on_shelf(card),
            "retentionDays": marks.shelf_days,
            "keep": marks.keep,
            "archivedAt": marks.archived_at,
            "retentionVersion": marks.version,
            "decideBy": marks.decide_by,
            "decideByAttribution": marks.decided_by,
            "snoozedUntil": marks.snoozed_until,
            "project": null,
            "workspace": null,
            "originAgentName": null,
            "requester": null,
            "trainingExampleId": null,
        });
        if let Value::Object(more) = more {
            body.extend(more);
        }
        Value::Object(body)
    }

    /// Add what stands beside the cards of a page.
    async fn dress(&self, cards: &[&Card], page: &mut [Value]) -> Result<(), ApiError> {
        if cards.is_empty() {
            return Ok(());
        }
        let ids: BTreeSet<_> = cards.iter().filter_map(|card| card.task.clone()).collect();
        let ids: Vec<_> = ids.into_iter().collect();
        let (store, company) = (self.store, self.company);
        let context = store
            .card_context(company, &self.viewer.scope, &ids)
            .await?;
        let agents = store.attention_agents(company).await?;
        let given = store.questions_given(company, &ids).await?;
        let trainable = [SourceKind::Interaction, SourceKind::Approval];
        let sources: Vec<_> = cards
            .iter()
            .filter(|card| trainable.contains(&card.source.kind))
            .map(|card| card.source.id.clone())
            .collect();
        let trained = store.trained_by(company, &self.viewer.user, &sources);
        let trained = trained.await?;
        let mut givers = HashMap::new();
        for row in &given {
            let text = row["details"].as_str().unwrap_or_default();
            let details: Value = serde_json::from_str(text).unwrap_or_default();
            let word = |key: &str| details[key].as_str().map(str::to_owned);
            givers.insert(
                word("sourceId"),
                (word("transferredToUserId"), word("transferredByUserId")),
            );
        }
        for (card, shown) in cards.iter().zip(page) {
            shown["trainingExampleId"] = json!(trained.get(&card.source.id));
            if let Audience::Person(person, "addressee") = &card.audience
                && let Some((to, by)) = givers.get(&Some(card.source.id.clone()))
                && to.as_ref() == Some(person)
                && by != to
            {
                shown["audience"]["transferredByUserId"] = json!(by);
            }
            let metadata = &card.body["subject"]["metadata"];
            let named = |keys: &[&str]| {
                let mut found = keys.iter().filter_map(|key| metadata[*key].as_str());
                found.next().map(str::to_owned)
            };
            let own =
                (card.source.kind == SourceKind::AgentErrorAlert).then(|| card.source.id.clone());
            let agent = named(&[
                "originAgentId",
                "createdByAgentId",
                "requestedByAgentId",
                "agentId",
            ])
            .or(own);
            let name = agent
                .as_ref()
                .and_then(|id| agents.get(id)?["name"].as_str());
            let person = named(&["requestedByUserId", "createdByUserId"]);
            shown["originAgentName"] = json!(name);
            shown["requester"] = match (agent, name, person) {
                (Some(id), Some(name), _) => json!({ "kind": "agent", "id": id, "name": name }),
                (_, _, Some(id)) => json!({ "kind": "user", "id": id, "name": null }),
                _ => Value::Null,
            };
            let Some(task) = &card.task else { continue };
            let is_its = |row: &&Value| row["issue_id"] == json!(task);
            if let Some(place) = context.places.iter().find(is_its) {
                let text = |key: &str| place[key].as_str();
                if let (Some(id), Some(name)) = (text("project_id"), text("project_name")) {
                    shown["project"] = json!({
                        "id": id,
                        "name": name,
                        "urlKey": project_url_key(name, id),
                        "color": place["color"],
                        "icon": place["icon"],
                    });
                }
                if let (Some(id), Some(name)) = (text("workspace_id"), text("workspace_name")) {
                    shown["workspace"] = json!({ "id": id, "name": name });
                }
            }
            let has_pictures = [
                SourceKind::Interaction,
                SourceKind::RecoveryAction,
                SourceKind::BlockerAttention,
                SourceKind::Review,
                SourceKind::FailedRun,
            ];
            if has_pictures.contains(&card.source.kind) {
                let pictures = context.pictures.iter().filter(is_its).take(PICTURES);
                shown["detail"]["images"] = pictures
                    .map(|row| json!({ "assetId": row["asset_id"], "alt": row["original_filename"] }))
                    .collect();
            }
            if shown["detail"]["kind"] == "plan_approval"
                && let Some(plan) = context.plans.iter().find(is_its)
            {
                if plan["title"].is_string() {
                    shown["detail"]["planTitle"] = plan["title"].clone();
                }
                let body = plan["latest_body"].as_str().and_then(excerpt);
                shown["detail"]["summaryExcerpt"] = json!(body);
            }
        }
        Ok(())
    }
}

/// From where to where the page goes.
fn bounds(ranked: &[&Card], wanted: &Wanted) -> Result<(usize, usize), ApiError> {
    if wanted.is_whole {
        return match wanted.cursor.is_some() || wanted.limit.is_some() {
            true => Err(ApiError::bad_request(
                "all cannot be combined with cursor or limit",
            )),
            false => Ok((0, ranked.len())),
        };
    }
    let limit = wanted.limit.unwrap_or(PAGE);
    if !(1..=MOST_ON_PAGE).contains(&limit) {
        return Err(ApiError::bad_request(format!(
            "limit must be an integer between 1 and {MOST_ON_PAGE}"
        )));
    }
    let from = match &wanted.cursor {
        None => 0,
        Some(cursor) => {
            let id = card_before(cursor, wanted.by_decision)
                .ok_or_else(|| ApiError::bad_request("Invalid attention cursor"))?;
            let place = ranked.iter().position(|card| card.id() == id);
            let gone = "Attention cursor no longer matches the filtered feed";
            place.ok_or_else(|| ApiError::bad_request(gone))? + 1
        }
    };
    Ok((from, ranked.len().min(from + limit)))
}

fn sort_name(by_decision: bool) -> &'static str {
    if by_decision { "decide" } else { "activity" }
}

fn cursor_after(card: &Card, by_decision: bool) -> String {
    let said = json!({ "v": 1, "sort": sort_name(by_decision), "id": card.id() });
    URL_SAFE_NO_PAD.encode(said.to_string())
}

fn card_before(cursor: &str, by_decision: bool) -> Option<String> {
    let said = URL_SAFE_NO_PAD.decode(cursor).ok()?;
    let said: Value = serde_json::from_slice(&said).ok()?;
    let is_ours = said["v"] == 1 && said["sort"] == sort_name(by_decision);
    said["id"].as_str().filter(|_| is_ours).map(str::to_owned)
}
