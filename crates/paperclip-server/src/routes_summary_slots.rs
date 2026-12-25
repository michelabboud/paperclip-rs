//! Summaries of projects and workspaces (W4-28 and W4-10). Plan and what
//! differs from TS: `docs/plans/parity/w4-28-summaries.md`. Mirrors TS
//! `routes/summary-slots.ts`.

use axum::Json;
use axum::extract::rejection::QueryRejection;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::routing::{get, post};
use paperclip_db::resource_visibility::ReadScope;
use paperclip_db::summary_slots::{
    HiddenTask, NewSummary, ScopeKind, SummaryPlace, SummarySlot, Told, ToldTask,
};
use paperclip_domain::now;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use time::format_description::well_known::Rfc3339;
use time::{Duration, OffsetDateTime};
use uuid::Uuid;

use crate::AppState;
use crate::auth::Actor;
use crate::error::ApiError;
use crate::routes_access::assert_company_permission;
use crate::routes_core::path_uuid;
use crate::routes_mcp4::fmt_time;
use crate::routes_privacy::note_change;
use crate::services::agent_files::to_the_end;
use crate::services::authorization::{agent_person, issue_creator, require_read_scope};
use crate::services::built_in_agents::status;

const SUMMARIZER: &str = "summarizer";
/// The only place on a page for a summary so far.
const HEADER: &str = "header";
/// How far back the first summary looks for finished tasks.
const FIRST_LOOK_BACK: Duration = Duration::days(7);

const MOST_MARKDOWN: usize = 200_000;
const MOST_TITLE: usize = 200;
const MOST_CHANGE_SUMMARY: usize = 1_000;
const MOST_MODEL: usize = 200;

const ONLY_THE_SUMMARIZER: &str = "Only the Summarizer built-in agent may write summaries";

/// What the task tells the Summarizer to write, word for word as in TS.
const WHAT_TO_WRITE: &str = "Write one short, colloquial Markdown summary that opens with the 1–3 specific, concrete, actionable items the reader should do right now to unblock this work — each saying what to do and why it's the thing holding up progress, with an inline link — followed by a brief plain-prose status of where things stand. Use your judgment: read whatever issues you need to understand the state, then focus on what's most important. Write for a reader who has not memorized issue ids or threads. If genuinely nothing needs the reader, say so plainly in one line and name the next thing worth watching. Never a trailing list of issue links or any link dump. Not a task list.
The current-slot response includes the latest document body and `latestRevisionId`; use those directly.
Follow the skill's streaming protocol: emit the first plain-text `STATUS:` line immediately — named from the first task in the snapshot, before any analysis — keep emitting `STATUS:` lines as you think, and emit the sentinel-wrapped summary draft before the authoritative summary-slot write.
Pass the `generationIssueId` from the payload, the previous revision id when present, and the model actually used to the summary-slot write API.";

type Answer = Result<Json<Value>, ApiError>;
type Begun = Result<(StatusCode, Json<Value>), ApiError>;
type At = Path<(String, String, String)>;
type Asked = Result<Query<ScopeQuery>, QueryRejection>;

pub fn routes() -> axum::Router<AppState> {
    axum::Router::new()
        .route(
            "/api/companies/{cid}/summary-slots/{kind}/{key}",
            get(read).put(write),
        )
        .route(
            "/api/companies/{cid}/summary-slots/{kind}/{key}/revisions",
            get(revisions),
        )
        .route(
            "/api/companies/{cid}/summary-slots/{kind}/{key}/generate",
            post(generate),
        )
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ScopeQuery {
    scope_id: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct GenerateBody {
    scope_id: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct WriteBody {
    /// Also in the address. The task for the Summarizer names both, so they
    /// may come back, as long as they say the same.
    scope_kind: Option<String>,
    slot_key: Option<String>,
    scope_id: Option<String>,
    markdown: String,
    title: Option<String>,
    change_summary: Option<String>,
    base_revision_id: Option<Uuid>,
    generation_issue_id: Option<Uuid>,
    model: Option<String>,
}

fn sent<T: DeserializeOwned>(body: Value) -> Result<T, ApiError> {
    serde_json::from_value(body).map_err(|err| ApiError::validation(err.to_string()))
}

/// The company, when whoever asks belongs to it and there are summaries.
async fn opened(state: &AppState, actor: &Actor, cid: &str) -> Result<Uuid, ApiError> {
    let company = path_uuid(cid)?;
    actor.require_company(company)?;
    state.store.get_company(company).await?;
    let settings = state.store.get_instance_settings().await?;
    if settings["experimental"]["enableSummaries"] != true {
        return Err(ApiError::not_found("Summaries are not enabled"));
    }
    Ok(company)
}

/// The place that was asked for. `named` is what a body says, which goes
/// before the address.
fn place(
    company: Uuid,
    (kind, key): (&str, &str),
    named: Option<String>,
    asked: Asked,
) -> Result<SummaryPlace, ApiError> {
    let invalid = || ApiError::validation("Invalid summary slot selector");
    let Query(asked) = asked.map_err(|_| invalid())?;
    let asked = asked.scope_id.filter(|id| !id.trim().is_empty());
    let scope_id = match named.or(asked) {
        Some(id) => Some(Uuid::parse_str(&id).map_err(|_| invalid())?),
        None => None,
    };
    let kind = ScopeKind::parse(kind).ok_or_else(invalid)?;
    if key != HEADER || (kind == ScopeKind::Overview) == scope_id.is_some() {
        return Err(invalid());
    }
    Ok(SummaryPlace {
        company,
        kind,
        scope_id,
        key: key.to_owned(),
    })
}

/// Somebody who may see the place that a summary is about.
struct Reader {
    state: AppState,
    actor: Actor,
    scope: ReadScope,
    place: SummaryPlace,
}

impl Reader {
    async fn of(state: AppState, actor: Actor, place: SummaryPlace) -> Result<Self, ApiError> {
        let scope = require_read_scope(&actor)?;
        if !state.store.summary_place_readable(&place, &scope).await? {
            return Err(ApiError::not_found("Summary target not found"));
        }
        Ok(Self {
            state,
            actor,
            scope,
            place,
        })
    }

    async fn slot(&self) -> Result<Option<SummarySlot>, ApiError> {
        Ok(self.state.store.summary_slot(&self.place).await?)
    }

    async fn shown(&self) -> Result<Value, ApiError> {
        let Some(slot) = self.slot().await? else {
            return Ok(json!({ "slot": null, "document": null, "generatingIssue": null }));
        };
        let (store, company) = (&self.state.store, self.place.company);
        Ok(store.shown_summary(company, &slot, &self.scope).await?)
    }

    async fn note(&self, action: &str, shown: &Value, mut details: Value) {
        let slot = &shown["slot"];
        let Some(id) = slot["id"].as_str().and_then(|id| id.parse().ok()) else {
            return;
        };
        for key in ["scopeKind", "scopeId", "slotKey"] {
            details[key] = slot[key].clone();
        }
        let (company, on) = (self.place.company, ("summary_slot", id));
        note_change(&self.state, &self.actor, company, action, on, &details).await;
    }
}

async fn read(
    State(state): State<AppState>,
    actor: Actor,
    Path((cid, kind, key)): At,
    asked: Asked,
) -> Answer {
    let company = opened(&state, &actor, &cid).await?;
    let place = place(company, (&kind, &key), None, asked)?;
    let reader = Reader::of(state, actor, place).await?;
    Ok(Json(reader.shown().await?))
}

async fn revisions(
    State(state): State<AppState>,
    actor: Actor,
    Path((cid, kind, key)): At,
    asked: Asked,
) -> Answer {
    let company = opened(&state, &actor, &cid).await?;
    let place = place(company, (&kind, &key), None, asked)?;
    let reader = Reader::of(state, actor, place).await?;
    let Some(slot) = reader.slot().await? else {
        return Ok(Json(json!({ "slot": null, "revisions": [] })));
    };
    let (store, scope) = (&reader.state.store, &reader.scope);
    let shown = store.shown_summary(company, &slot, scope).await?;
    let revisions = store.summary_revisions(company, &slot, scope).await?;
    Ok(Json(
        json!({ "slot": shown["slot"], "revisions": revisions }),
    ))
}

/// The Summarizer, when it can work.
pub(crate) async fn summarizer(state: &AppState, company: Uuid) -> Result<Uuid, ApiError> {
    let found = state.store.built_in_agent(company, SUMMARIZER).await?;
    match (status(found.as_ref()), &found) {
        ("ready", Some(found)) => Ok(found.agent.id),
        (status, _) => Err(ApiError::detailed(
            StatusCode::UNPROCESSABLE_ENTITY,
            "Summarizer built-in agent is not configured",
            "summarizer_not_configured",
            json!({ "status": status }),
        )),
    }
}

async fn generate(
    State(state): State<AppState>,
    actor: Actor,
    Path((cid, kind, key)): At,
    asked: Asked,
    body: Option<Json<Value>>,
) -> Begun {
    let company = opened(&state, &actor, &cid).await?;
    if !matches!(actor, Actor::Board { .. }) {
        return Err(ApiError::forbidden(
            "Only board operators can generate summaries.",
        ));
    }
    assert_company_permission(&state, &actor, company, "tasks:assign").await?;
    let body: GenerateBody = match body {
        Some(Json(body)) => sent(body)?,
        None => GenerateBody::default(),
    };
    let place = place(company, (&kind, &key), body.scope_id, asked)?;
    let reader = Reader::of(state, actor, place).await?;
    to_the_end(async move {
        let began = begin(&reader).await?;
        let mut shown = reader.shown().await?;
        let answer = json!({
            "slot": shown["slot"].take(),
            "generatingIssue": shown["generatingIssue"].take(),
            "alreadyGenerating": !began,
        });
        let details = json!({
            "generatingIssueId": answer["generatingIssue"]["id"],
            "alreadyGenerating": !began,
        });
        let action = "summary_slot.generate_requested";
        reader.note(action, &answer, details).await;
        let status = match began {
            true => StatusCode::ACCEPTED,
            false => StatusCode::OK,
        };
        Ok((status, Json(answer)))
    })
    .await
}

/// Give the Summarizer the task to write a summary. False when it has one
/// already.
async fn begin(reader: &Reader) -> Result<bool, ApiError> {
    let (store, place) = (&reader.state.store, &reader.place);
    let writer = summarizer(&reader.state, place.company).await?;
    let slot = reader.slot().await?;
    if slot.as_ref().is_some_and(|slot| slot.writing.is_some()) {
        return Ok(false);
    }
    let by = issue_creator(&reader.actor);
    // About a place that is open to everybody it is told, and can find out,
    // only what everybody may read. Else it works for whoever asks, and has
    // to see the place too.
    let everybody = ReadScope::User(String::new());
    let reads_open_only = store.summary_place_readable(place, &everybody).await?;
    let works_as = ReadScope::Agent {
        agent_id: writer,
        on_behalf_of: by.user_id.as_deref().and_then(agent_person),
    };
    if !reads_open_only && !store.summary_place_readable(place, &works_as).await? {
        return Err(ApiError::detailed(
            StatusCode::UNPROCESSABLE_ENTITY,
            "The Summarizer cannot see this on your behalf. It and you both need access",
            "summarizer_without_access",
            json!({}),
        ));
    }
    let at = now();
    let last = slot.and_then(|slot| slot.last_generated_at);
    let last = last.and_then(|last| OffsetDateTime::parse(&last, &Rfc3339).ok());
    let since = last.unwrap_or(at - FIRST_LOOK_BACK);
    let project = store.summary_project(place).await?;
    let told = store
        .told_for_summary(place, project, writer, since)
        .await?;
    let id = Uuid::now_v7();
    let minute: String = fmt_time(at).replace('T', " ").chars().take(16).collect();
    let task = HiddenTask {
        id,
        writer,
        project: project.map(|project| project.id),
        title: &format!("Summarize {} on {minute} UTC", label(place.kind)),
        description: &description(place, id, &snapshot(&told, at, since)),
        reads_open_only,
        by: &by,
        reason: "summary_slot_generation_requested",
        mutation: "summary_slot.generate",
    };
    Ok(store.start_summary(place, &task, &told).await?)
}

fn label(kind: ScopeKind) -> &'static str {
    match kind {
        ScopeKind::Project => "project",
        ScopeKind::Overview => "workspaces overview",
        ScopeKind::ProjectWorkspace => "project workspace",
        ScopeKind::ExecutionWorkspace => "execution workspace",
    }
}

fn snapshot(told: &Told, at: OffsetDateTime, since: OffsetDateTime) -> String {
    let line = |task: &ToldTask| {
        let link = match &task.identifier {
            Some(name) => {
                let prefix = name.split('-').next().unwrap_or_default();
                format!("[{name}](/{prefix}/issues/{name})")
            }
            None => "Unnumbered issue".to_owned(),
        };
        let (title, priority, updated) = (&task.title, &task.priority, &task.updated_at);
        format!("- {link} — {title} ({priority}; updated {updated})")
    };
    let group = |heading: &str, tasks: &[ToldTask]| {
        let mut lines: Vec<String> = tasks.iter().map(line).collect();
        if lines.is_empty() {
            lines.push("- None.".to_owned());
        }
        format!("### {heading}\n{}", lines.join("\n"))
    };
    [
        "## Prebuilt scope snapshot".to_owned(),
        format!(
            "Snapshot generated at {}. Recently done means updated since {}.\n\
             Use this bounded, company-scoped snapshot as the issue source of truth for this \
             run. Do not call issue-list endpoints.",
            fmt_time(at),
            fmt_time(since)
        ),
        group("Blocked", &told.blocked),
        group("In review", &told.in_review),
        group("In progress", &told.in_progress),
        group("Recently done", &told.done),
    ]
    .join("\n\n")
}

fn description(place: &SummaryPlace, task: Uuid, snapshot: &str) -> String {
    let (company, kind, key) = (place.company, place.kind.as_str(), &place.key);
    let path = format!("/api/companies/{company}/summary-slots/{kind}/{key}");
    let (target, query) = match place.scope_id {
        Some(id) => (format!("`{id}`"), format!("?scopeId={id}")),
        None => ("the workspaces overview".to_owned(), String::new()),
    };
    let payload = json!({
        "scopeKind": kind,
        "scopeId": place.scope_id,
        "slotKey": key,
        "generationIssueId": task,
    });
    [
        format!("Generate the {} summary for {target}.", label(place.kind)),
        "Call `/summarize-status`. Its API quick reference has the full request shapes; use \
         these resolved routes for this generation:"
            .to_owned(),
        format!(
            "- Read current slot: `GET {path}{query}`\n\
             - Write revision: `PUT {path}`"
        ),
        "Use this write payload:".to_owned(),
        format!("```json\n{payload:#}\n```"),
        WHAT_TO_WRITE.to_owned(),
        snapshot.to_owned(),
        "Close this task with a short comment once the summary revision is written.".to_owned(),
    ]
    .join("\n\n")
}

/// A text without the space around it, that is there and not too long.
pub(crate) fn bounded(text: &str, field: &str, most: usize) -> Result<String, ApiError> {
    let text = text.trim();
    // As TS counts it.
    let long = text.encode_utf16().count();
    if long == 0 || long > most {
        return Err(ApiError::validation(format!(
            "{field} must have 1 to {most} characters"
        )));
    }
    Ok(text.to_owned())
}

async fn write(
    State(state): State<AppState>,
    actor: Actor,
    Path((cid, kind, key)): At,
    asked: Asked,
    Json(body): Json<Value>,
) -> Answer {
    let company = opened(&state, &actor, &cid).await?;
    let Actor::Agent {
        agent_id, run_id, ..
    } = &actor
    else {
        return Err(ApiError::forbidden(ONLY_THE_SUMMARIZER));
    };
    let (agent, run) = (*agent_id, *run_id);
    let found = state.store.built_in_agent(company, SUMMARIZER).await?;
    if found.map(|found| found.agent.id) != Some(agent) {
        return Err(ApiError::forbidden(ONLY_THE_SUMMARIZER));
    }
    let body: WriteBody = sent(body)?;
    let same = |named: &Option<String>, is: &str| named.as_deref().is_none_or(|named| named == is);
    if !same(&body.scope_kind, &kind) || !same(&body.slot_key, &key) {
        return Err(ApiError::validation("Invalid summary slot selector"));
    }
    let text = |text: Option<String>, field, most| {
        text.map(|text| bounded(&text, field, most)).transpose()
    };
    let markdown = bounded(&body.markdown, "markdown", MOST_MARKDOWN)?;
    let title = text(body.title, "title", MOST_TITLE)?;
    let change_summary = text(body.change_summary, "changeSummary", MOST_CHANGE_SUMMARY)?;
    let model = text(body.model, "model", MOST_MODEL)?;
    let place = place(company, (&kind, &key), body.scope_id, asked)?;
    let reader = Reader::of(state, actor, place).await?;

    let refused = |why: &str| Err(ApiError::forbidden(why));
    let Some(task) = body.generation_issue_id else {
        return refused("Summary writes must identify the active generation task");
    };
    let writing = reader.slot().await?.and_then(|slot| slot.writing);
    let Some(writing) = writing.filter(|writing| writing.id == task) else {
        return refused("Summary write does not match the active generation task");
    };
    if writing.agent != Some(agent) {
        return refused("Generation task is not assigned to this agent");
    }
    let works_on_it =
        |run: &Uuid| [writing.checkout_run, writing.execution_run].contains(&Some(*run));
    let Some(run) = run.filter(works_on_it) else {
        return refused("Summary write must run from the linked generation task");
    };
    let new = NewSummary {
        task,
        writer: agent,
        scope: reader.scope.clone(),
        run,
        markdown,
        title,
        change_summary,
        base: body.base_revision_id,
        model,
    };
    to_the_end(async move {
        let store = &reader.state.store;
        let revision = store.save_summary(&reader.place, &new).await?;
        let shown = reader.shown().await?;
        let answer = json!({
            "slot": shown["slot"],
            "document": shown["document"],
            "revision": revision,
        });
        let details = json!({
            "documentId": revision["documentId"],
            "revisionId": revision["id"],
            "revisionNumber": revision["revisionNumber"],
        });
        reader.note("summary_slot.write", &answer, details).await;
        Ok(Json(answer))
    })
    .await
}

#[cfg(test)]
pub(crate) mod tests {
    use paperclip_db::{IssueCreator, NewIssue, Store};
    use paperclip_domain::{AgentRole, IssuePriority};

    use super::*;
    use axum::extract::FromRequestParts;
    use axum::http::Request;

    use crate::auth::BoardSource;
    use crate::services::run_token::{mint_run_token, token_hash};
    use crate::services::skill_access::readable_project_ids;

    const SECRET: &str = "summary-test-secret-0123456789";

    pub(crate) struct World {
        pub state: AppState,
        pub company: Uuid,
        pub ann: Actor,
        /// In the company, and in no private project.
        pub ben: Actor,
        /// The Summarizer.
        pub writer: Uuid,
        pub project: Uuid,
    }

    fn member_of(user_id: Uuid, company: Uuid) -> Actor {
        Actor::Board {
            user_id,
            source: BoardSource::Session,
            company_scope: None,
            instance_admin: false,
            memberships: vec![company],
            read_only_companies: Vec::new(),
            read_only: false,
            restricted_key: false,
        }
    }

    impl World {
        /// Ben, when he may only look.
        pub(crate) fn viewer(&self) -> Actor {
            let mut ben = self.ben.clone();
            if let Actor::Board {
                read_only_companies,
                ..
            } = &mut ben
            {
                read_only_companies.push(self.company);
            }
            ben
        }

        /// Take the trust from all agents.
        pub(crate) async fn distrust(&self) {
            self.run(
                "UPDATE agents SET permissions = '{\"trustPreset\":\"low_trust_review\"}'",
                &[],
            )
            .await;
        }
    }

    pub(crate) fn status_of<T>(answer: Result<T, ApiError>) -> u16 {
        answer.map_or_else(|err| err.status().as_u16(), |_| 200)
    }

    pub(crate) fn id_in(value: &Value) -> Uuid {
        value.as_str().unwrap().parse().unwrap()
    }

    fn asked(scope: Option<Uuid>) -> Asked {
        Ok(Query(ScopeQuery {
            scope_id: scope.map(|id| id.to_string()),
        }))
    }

    impl World {
        pub(crate) async fn new() -> Self {
            Self::with(Store::connect_memory().await.unwrap()).await
        }

        /// One with a file, for what needs a real one.
        pub(crate) async fn with_a_file() -> Self {
            let file = format!("paperclip-w428-{}.db", Uuid::new_v4());
            let file = std::env::temp_dir().join(file);
            let url = format!("sqlite://{}?mode=rwc", file.display());
            Self::with(Store::connect(&url).await.unwrap()).await
        }

        async fn with(store: Store) -> Self {
            let home = std::env::temp_dir().join(format!("paperclip-w428-{}", Uuid::new_v4()));
            let config = crate::config::Config::from_getter(move |key| match key {
                "PAPERCLIP_HOME" => Some(home.to_string_lossy().into_owned()),
                "PAPERCLIP_SIGNING_SECRET" => Some(SECRET.to_owned()),
                _ => None,
            });
            let on = json!({ "enableSummaries": true });
            store.set_instance_experimental(&on).await.unwrap();
            let company = store.create_company("Company", "SUM").await.unwrap().id;
            let mut people = Vec::new();
            for name in ["ann", "ben"] {
                let mail = format!("{name}@example.test");
                let user = store.create_user(name, &mail, None).await.unwrap().id;
                let person = user.to_string();
                store
                    .ensure_membership(company, "user", &person, Some("operator"))
                    .await
                    .unwrap();
                people.push(member_of(user, company));
            }
            let kind = "claude_local".parse().unwrap();
            let config_of = json!({ "model": "small" });
            let role = AgentRole::General;
            let writer = store
                .create_agent(company, "Summarizer", role, &kind, &config_of, None, false)
                .await
                .unwrap()
                .id;
            let project = store.create_project(company, None, "Rocket", None);
            let project = project.await.unwrap().id;
            let ben = people.pop().unwrap();
            let world = Self {
                state: AppState::new(store, config.unwrap()),
                company,
                ann: people.pop().unwrap(),
                ben,
                writer,
                project,
            };
            let marker = json!({ "paperclipBuiltInAgent": { "key": SUMMARIZER } });
            let (marker, id) = (marker.to_string(), writer.to_string());
            world
                .run(
                    "UPDATE agents SET metadata = ? WHERE id = ?",
                    &[&marker, &id],
                )
                .await;
            world
        }

        pub(crate) async fn run(&self, sql: &'static str, binds: &[&str]) {
            let mut query = sqlx::query(sql);
            for bind in binds {
                query = query.bind((*bind).to_owned());
            }
            query.execute(self.state.store.pool()).await.unwrap();
        }

        pub(crate) async fn task(
            &self,
            title: &str,
            status: &str,
            by: &Actor,
            private: bool,
        ) -> Uuid {
            let new = NewIssue {
                project_id: Some(self.project),
                goal_id: None,
                parent_id: None,
                title: title.to_owned(),
                description: None,
                priority: IssuePriority::Medium,
                assignee_agent_id: None,
                assignee_user_id: None,
                blocked_by_issue_ids: vec![],
            };
            let by = IssueCreator {
                private,
                ..issue_creator(by)
            };
            let id = Uuid::now_v7();
            let store = &self.state.store;
            store
                .create_issue_stamped(self.company, id, None, &new, &by)
                .await
                .unwrap();
            let text = id.to_string();
            self.run(
                "UPDATE issues SET status = ? WHERE id = ?",
                &[status, &text],
            )
            .await;
            id
        }

        fn at(&self, kind: &str) -> At {
            let company = self.company.to_string();
            Path((company, kind.to_owned(), HEADER.to_owned()))
        }

        async fn read_as(&self, actor: &Actor) -> Value {
            let (state, at) = (State(self.state.clone()), self.at("project"));
            let shown = read(state, actor.clone(), at, asked(Some(self.project))).await;
            shown.unwrap().0
        }

        async fn revisions_as(&self, actor: &Actor) -> Vec<Value> {
            let (state, at) = (State(self.state.clone()), self.at("project"));
            let shown = revisions(state, actor.clone(), at, asked(Some(self.project))).await;
            shown.unwrap().0["revisions"].as_array().unwrap().clone()
        }

        async fn generate_as(&self, actor: &Actor) -> Begun {
            let (state, at) = (State(self.state.clone()), self.at("project"));
            generate(state, actor.clone(), at, asked(Some(self.project)), None).await
        }

        /// Ask for a summary and start on it, as a run does. Returns the task
        /// and who works on it.
        async fn started_by(&self, actor: &Actor) -> (Uuid, Actor) {
            let (status, answer) = self.generate_as(actor).await.unwrap();
            assert_eq!(status, StatusCode::ACCEPTED);
            let task = id_in(&answer.0["generatingIssue"]["id"]);
            (task, self.on(task).await)
        }

        /// The Summarizer, in its next run, which has to be on this task.
        pub(crate) async fn on(&self, task: Uuid) -> Actor {
            let store = &self.state.store;
            let run = store.claim_next_run(self.writer).await.unwrap().unwrap();
            assert_eq!(run.issue_id, Some(task));
            store
                .checkout_issue(task, self.writer, run.id)
                .await
                .unwrap();
            let (secret, writer) = (SECRET.as_bytes(), self.writer);
            let token = mint_run_token(secret, "default", writer, self.company, run.id, "unknown");
            let until = now() + Duration::hours(1);
            store
                .set_run_token(run.id, &token_hash(&token), until)
                .await
                .unwrap();
            let request = Request::builder()
                .method("PUT")
                .uri("/")
                .header("host", "localhost")
                .header("authorization", format!("Bearer {token}"))
                .body(())
                .unwrap();
            let (mut parts, ()) = request.into_parts();
            let works = Actor::from_request_parts(&mut parts, &self.state).await;
            works.unwrap()
        }

        /// Its run ends.
        pub(crate) async fn end_runs(&self) {
            self.run("UPDATE heartbeat_runs SET status = 'succeeded'", &[])
                .await;
        }

        async fn join(&self, project: Uuid, kind: &str, id: Uuid) {
            let ids = [Uuid::now_v7(), self.company, project, id].map(|id| id.to_string());
            self.run(
                "INSERT INTO project_access_members (id, company_id, project_id, subject_type, \
                 subject_id, created_at) VALUES (?, ?, ?, ?, ?, '2026-12-25T00:00:00.000Z')",
                &[&ids[0], &ids[1], &ids[2], kind, &ids[3]],
            )
            .await;
        }

        async fn write_as(&self, actor: &Actor, task: Uuid, more: Value) -> Answer {
            let mut body = json!({
                "scopeKind": "project", "slotKey": HEADER, "scopeId": self.project,
                "markdown": " Merge it. ", "generationIssueId": task, "model": "small",
            });
            for (key, value) in more.as_object().unwrap() {
                body[key] = value.clone();
            }
            let (state, at) = (State(self.state.clone()), self.at("project"));
            write(state, actor.clone(), at, asked(None), Json(body)).await
        }
    }

    #[tokio::test]
    async fn nothing_is_there_before_the_first_one() {
        let w = World::new().await;
        let empty = json!({ "slot": null, "document": null, "generatingIssue": null });
        assert_eq!(w.read_as(&w.ann).await, empty);
        assert!(w.revisions_as(&w.ann).await.is_empty());
        let (state, at) = (State(w.state.clone()), w.at("workspaces_overview"));
        let overview = read(state, w.ann.clone(), at, asked(None)).await;
        assert_eq!(overview.unwrap().0, empty);
    }

    #[tokio::test]
    async fn a_place_has_to_be_named_well_and_be_there() {
        let w = World::new().await;
        let project = Some(w.project);
        for (kind, scope, status) in [
            ("project", None, 422),
            ("workspaces_overview", project, 422),
            ("planet", project, 422),
            ("project", Some(Uuid::now_v7()), 404),
            ("project_workspace", project, 404),
            ("execution_workspace", project, 404),
        ] {
            let state = State(w.state.clone());
            let answer = read(state, w.ann.clone(), w.at(kind), asked(scope)).await;
            assert_eq!(status_of(answer), status, "{kind}");
            let state = State(w.state.clone());
            let answer = revisions(state, w.ann.clone(), w.at(kind), asked(scope)).await;
            assert_eq!(status_of(answer), status, "{kind}");
        }
        let other = Path((w.company.to_string(), "project".into(), "footer".into()));
        let answer = read(State(w.state.clone()), w.ann.clone(), other, asked(project)).await;
        assert_eq!(status_of(answer), 422);
    }

    #[tokio::test]
    async fn it_is_for_the_company_and_only_when_turned_on() {
        let w = World::new().await;
        let ask = |actor: Actor| {
            let (state, at) = (State(w.state.clone()), w.at("project"));
            read(state, actor, at, asked(Some(w.project)))
        };
        assert_eq!(status_of(ask(Actor::None).await), 401);
        let stranger = member_of(Uuid::now_v7(), Uuid::now_v7());
        assert_ne!(status_of(ask(stranger).await), 200);
        let off = json!({ "enableSummaries": false });
        w.state.store.set_instance_experimental(&off).await.unwrap();
        assert_eq!(status_of(ask(w.ann.clone()).await), 404);
        assert_eq!(status_of(w.generate_as(&w.ann).await), 404);
    }

    #[tokio::test]
    async fn the_summarizer_gets_one_hidden_task_at_a_time() {
        let w = World::new().await;
        w.task("Fix the engine", "blocked", &w.ann, false).await;
        w.task("Ann's secret", "blocked", &w.ann, true).await;
        let (status, first) = w.generate_as(&w.ann).await.unwrap();
        assert_eq!(status, StatusCode::ACCEPTED);
        assert_eq!(first["slot"]["status"], "generating");
        assert_eq!(first["alreadyGenerating"], false);
        let task = id_in(&first["generatingIssue"]["id"]);
        let saved = w.state.store.get_issue(task).await.unwrap();
        assert_eq!(saved.assignee_agent_id, Some(w.writer));
        assert_eq!(saved.project_id, Some(w.project));
        let text = saved.description.unwrap();
        assert!(text.contains("Fix the engine"));
        assert!(!text.contains("secret"));
        assert!(text.contains(&task.to_string()));
        let hidden: Option<String> =
            sqlx::query_scalar("SELECT hidden_at FROM issues WHERE id = ?")
                .bind(task.to_string())
                .fetch_one(w.state.store.pool())
                .await
                .unwrap();
        assert!(hidden.is_some());

        let (status, again) = w.generate_as(&w.ben).await.unwrap();
        assert_eq!(status, StatusCode::OK);
        assert_eq!(again["alreadyGenerating"], true);
        assert_eq!(id_in(&again["generatingIssue"]["id"]), task);

        // It ends without a summary.
        let id = task.to_string();
        w.run(
            "UPDATE issues SET status = 'cancelled' WHERE id = ?",
            &[&id],
        )
        .await;
        let shown = w.read_as(&w.ann).await;
        assert_eq!(shown["slot"]["status"], "failed");
        assert_eq!(shown["generatingIssue"], json!(null));
        let (status, _) = w.generate_as(&w.ann).await.unwrap();
        assert_eq!(status, StatusCode::ACCEPTED);
    }

    #[tokio::test]
    async fn asking_needs_a_person_and_a_summarizer_that_works() {
        let w = World::new().await;
        let agent = Actor::Agent {
            agent_id: w.writer,
            company_id: w.company,
            responsible_user_id: String::new(),
            run_id: None,
            relayed_human_user_id: None,
        };
        assert_eq!(status_of(w.generate_as(&agent).await), 403);
        w.run("UPDATE agents SET status = 'paused'", &[]).await;
        assert_eq!(status_of(w.generate_as(&w.ann).await), 422);
        w.run("UPDATE agents SET status = 'idle', metadata = '{}'", &[])
            .await;
        assert_eq!(status_of(w.generate_as(&w.ann).await), 422);
        assert_eq!(w.read_as(&w.ann).await["slot"], json!(null));
    }

    #[tokio::test]
    async fn a_summary_is_saved_as_a_new_version() {
        let w = World::new().await;
        let (task, works) = w.started_by(&w.ann).await;
        let saved = w.write_as(&works, task, json!({})).await.unwrap().0;
        assert_eq!(saved["document"]["body"], "Merge it.");
        assert_eq!(saved["revision"]["revisionNumber"], 1);
        assert_eq!(saved["slot"]["status"], "idle");
        assert_eq!(saved["slot"]["lastModel"], "small");
        let first = saved["revision"]["id"].clone();
        // The task was for one summary.
        let twice = w.write_as(&works, task, json!({})).await;
        assert_eq!(status_of(twice), 403);
        w.end_runs().await;

        let (task, works) = w.started_by(&w.ben).await;
        let stale = json!({ "baseRevisionId": Uuid::now_v7() });
        assert_eq!(status_of(w.write_as(&works, task, stale).await), 409);
        let next = json!({ "baseRevisionId": first, "markdown": "Test it." });
        let _ = w.write_as(&works, task, next).await.unwrap();
        let shown = w.read_as(&w.ann).await;
        assert_eq!(shown["document"]["body"], "Test it.");
        assert_eq!(shown["document"]["latestRevisionNumber"], 2);
        let all = w.revisions_as(&w.ann).await;
        let bodies: Vec<_> = all.iter().map(|one| &one["body"]).collect();
        assert_eq!(bodies, ["Test it.", "Merge it."]);

        // Nobody gets to it as an ordinary document.
        let document = id_in(&shown["document"]["id"]);
        let scope = require_read_scope(&w.ann).unwrap();
        let store = &w.state.store;
        let readable = store.document_readable(w.company, &scope, document).await;
        assert!(!readable.unwrap());
    }

    #[tokio::test]
    async fn a_project_with_a_summary_can_be_closed_again() {
        let w = World::new().await;
        let (task, works) = w.started_by(&w.ann).await;
        let _ = w.write_as(&works, task, json!({})).await.unwrap();
        w.end_runs().await;
        let by = issue_creator(&w.ann);
        for private in [true, false, true] {
            let store = &w.state.store;
            let set = store.set_project_privacy(w.company, w.project, private, &by);
            set.await.unwrap();
        }
    }

    #[tokio::test]
    async fn members_keep_a_task_below_a_writing_task() {
        let w = World::new().await;
        let (task, _) = w.started_by(&w.ann).await;
        w.end_runs().await;
        let child = w.task("Found on the way", "todo", &w.ann, true).await;
        w.run(
            "UPDATE issues SET privacy_parent_issue_id = ? WHERE id = ?",
            &[&task.to_string(), &child.to_string()],
        )
        .await;
        let (store, by) = (&w.state.store, issue_creator(&w.ann));
        let (company, project) = (w.company, w.project);
        store
            .set_project_privacy(company, project, true, &by)
            .await
            .unwrap();
        let ben = crate::routes_cases::actor_values(&w.ben).1.unwrap();
        store
            .insert_project_access_member(company, project, "user", &ben)
            .await
            .unwrap();
        store
            .set_project_privacy(company, project, false, &by)
            .await
            .unwrap();
        let scope = crate::services::authorization::require_read_scope(&w.ben).unwrap();
        let both = [task, child].into();
        let seen = store.readable_issue_ids(company, &scope, &both).await;
        assert_eq!(seen.unwrap(), [child].into());
    }

    #[tokio::test]
    async fn only_the_run_on_the_task_writes() {
        let w = World::new().await;
        let (task, works) = w.started_by(&w.ann).await;
        let with = |agent: Uuid, run: Option<Uuid>| Actor::Agent {
            agent_id: agent,
            company_id: w.company,
            responsible_user_id: String::new(),
            run_id: run,
            relayed_human_user_id: None,
        };
        let kind = "claude_local".parse().unwrap();
        let (role, config) = (AgentRole::General, json!({}));
        let store = &w.state.store;
        let other = store
            .create_agent(w.company, "Other", role, &kind, &config, None, false)
            .await
            .unwrap();
        for actor in [
            w.ann.clone(),
            with(other.id, works.run_id()),
            with(w.writer, None),
            with(w.writer, Some(Uuid::now_v7())),
        ] {
            assert_eq!(status_of(w.write_as(&actor, task, json!({})).await), 403);
        }
        let elsewhere = w.write_as(&works, Uuid::now_v7(), json!({})).await;
        assert_eq!(status_of(elsewhere), 403);
        for bad in [
            json!({ "markdown": "  " }),
            json!({ "title": "x".repeat(MOST_TITLE + 1) }),
            json!({ "scopeKind": "workspaces_overview" }),
            json!({ "more": 1 }),
        ] {
            assert_eq!(status_of(w.write_as(&works, task, bad).await), 422);
        }
        assert_eq!(w.read_as(&w.ann).await["document"], json!(null));
    }

    #[tokio::test]
    async fn about_an_open_place_the_run_reads_only_what_is_open() {
        let w = World::new().await;
        let secret = w.task("Ann's secret", "blocked", &w.ann, true).await;
        let engine = w.task("Fix the engine", "blocked", &w.ann, false).await;
        let (store, writer) = (&w.state.store, w.writer.to_string());
        let by = issue_creator(&w.ann);
        store
            .grant_issue_access(w.company, secret, ("agent", &writer), &by)
            .await
            .unwrap();
        let (task, works) = w.started_by(&w.ann).await;
        let scope = require_read_scope(&works).unwrap();
        let ids = [secret, engine, task].into();
        let readable = store.readable_issue_ids(w.company, &scope, &ids).await;
        assert_eq!(readable.unwrap(), [engine, task].into());
        // Nor a private project that the agent is a member of, though it
        // works for nobody in particular.
        let hidden = store.create_project(w.company, None, "Hidden", None);
        let hidden = hidden.await.unwrap().id;
        store
            .set_project_privacy(w.company, hidden, true, &by)
            .await
            .unwrap();
        w.join(hidden, "agent", w.writer).await;
        let ids = [w.project, hidden];
        let readable = readable_project_ids(store, &works, w.company, &ids).await;
        assert_eq!(readable.unwrap(), [w.project].into());
        let rules = store.rules_of_run(works.run_id().unwrap()).await.unwrap();
        assert!(rules.reads_open_only && !rules.keeps_agent_files);
        let _ = w.write_as(&works, task, json!({})).await.unwrap();
        assert_eq!(w.read_as(&w.ben).await["document"]["body"], "Merge it.");

        // It was told about a task that is closed later.
        let id = engine.to_string();
        w.run(
            "UPDATE issues SET visibility = 'private', privacy_root_issue_id = id WHERE id = ?",
            &[&id],
        )
        .await;
        assert_eq!(w.read_as(&w.ann).await["document"]["body"], "Merge it.");
        let hidden = w.read_as(&w.ben).await;
        assert_eq!(hidden["document"], json!(null));
        assert_eq!(hidden["slot"]["documentId"], json!(null));
        assert!(w.revisions_as(&w.ben).await.is_empty());
    }

    #[tokio::test]
    async fn a_private_project_is_for_its_members() {
        let w = World::new().await;
        w.task("Fix the engine", "in_progress", &w.ann, false).await;
        let store = &w.state.store;
        let by = issue_creator(&w.ann);
        store
            .set_project_privacy(w.company, w.project, true, &by)
            .await
            .unwrap();
        let (state, at) = (State(w.state.clone()), w.at("project"));
        let outside = read(state, w.ben.clone(), at, asked(Some(w.project))).await;
        assert_eq!(status_of(outside), 404);
        assert_eq!(status_of(w.generate_as(&w.ben).await), 404);
        // The Summarizer is no member yet.
        assert_eq!(status_of(w.generate_as(&w.ann).await), 422);
        w.join(w.project, "agent", w.writer).await;
        let (task, works) = w.started_by(&w.ann).await;
        let saved = store.get_issue(task).await.unwrap();
        assert_eq!(saved.visibility, "private");
        assert!(saved.description.unwrap().contains("Fix the engine"));
        let _ = w.write_as(&works, task, json!({})).await.unwrap();
        w.end_runs().await;
        let Actor::Board { user_id: ben, .. } = w.ben else {
            unreachable!()
        };
        w.join(w.project, "user", ben).await;
        assert_eq!(w.read_as(&w.ben).await["document"]["body"], "Merge it.");

        // For Ann it can also read something that Ben may not.
        let new = NewIssue {
            project_id: None,
            goal_id: None,
            parent_id: None,
            title: "Ann's secret".to_owned(),
            description: None,
            priority: IssuePriority::Medium,
            assignee_agent_id: Some(w.writer),
            assignee_user_id: None,
            blocked_by_issue_ids: vec![],
        };
        let by = IssueCreator {
            private: true,
            ..by
        };
        store
            .create_issue_stamped(w.company, Uuid::now_v7(), None, &new, &by)
            .await
            .unwrap();
        let (task, works) = w.started_by(&w.ann).await;
        let next = json!({ "markdown": "Ask Ann." });
        let _ = w.write_as(&works, task, next).await.unwrap();
        assert_eq!(w.read_as(&w.ann).await["document"]["body"], "Ask Ann.");
        assert_eq!(w.read_as(&w.ben).await["document"], json!(null));
        assert_eq!(w.revisions_as(&w.ben).await.len(), 1);
    }

    #[tokio::test]
    async fn a_task_that_nobody_works_on_makes_room_for_another() {
        let w = World::new().await;
        let (first, works) = w.started_by(&w.ann).await;
        w.end_runs().await;
        let shown = w.read_as(&w.ann).await;
        assert_eq!(shown["slot"]["status"], "failed");
        assert_eq!(shown["slot"]["generatingIssueId"], json!(null));
        let (second, _) = w.started_by(&w.ann).await;
        assert_ne!(first, second);
        let left = w.state.store.get_issue(first).await.unwrap();
        assert_eq!(left.status.as_str(), "cancelled");
        assert_eq!(status_of(w.write_as(&works, first, json!({})).await), 403);

        // Neither is in the lists.
        let scope = require_read_scope(&w.ann).unwrap();
        let store = &w.state.store;
        let listed = store.list_readable_issues(w.company, &scope, None, None, (None, false));
        assert!(listed.await.unwrap().is_empty());
        let counted = store.count_readable_issues(w.company, &scope).await;
        assert!(counted.unwrap().is_empty());
    }
}
