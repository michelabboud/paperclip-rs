//! What agents, people and the server did, to look through and to export
//! (P29; TS `routes/activity.ts`, `services/agent-action-audit.ts`). Plan:
//! `docs/plans/parity/p29-p32-audit-and-task-documents.md`.

use std::collections::{BTreeSet, HashMap};

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use paperclip_db::action_audit::AuditFilter;
use paperclip_db::fmt_time;
use serde_json::{Value, json};
use time::format_description::well_known::Rfc3339;
use time::macros::format_description;
use time::{Date, OffsetDateTime, UtcOffset};
use uuid::Uuid;

use crate::AppState;
use crate::auth::Actor;
use crate::error::ApiError;
use crate::routes_access::assert_company_permission;
use crate::routes_issues::{board_user_id, keep_visible_skills, redact_entry_places};
use crate::services::authorization::require_read_scope;
use crate::services::trust_preset::agent_has_standard_trust;

const RIGHT: &str = "audit:view_agent_actions";
const USUAL_PAGE: usize = 50;
const MOST_PAGE: usize = 200;
/// An export has no more rows than this.
const MOST_ROWS: usize = 10_000;

const COLUMNS: [&str; 13] = [
    "createdAt",
    "action",
    "actorType",
    "actorId",
    "agentId",
    "runId",
    "responsibleUserId",
    "entityType",
    "entityId",
    "issueIdentifier",
    "issueTitle",
    "commentExcerpt",
    "documentKey",
];

type Said = HashMap<String, String>;

pub fn routes() -> axum::Router<AppState> {
    axum::Router::new()
        .route("/api/companies/{cid}/audit/agent-actions", get(list))
        .route("/api/companies/{cid}/audit/agent-actions.csv", get(export))
}

fn invalid(what: &str) -> ApiError {
    ApiError::bad_request(format!("Invalid agent action audit query: {what}"))
}

/// A moment, or the begin of a day, as it is stored.
fn moment(text: &str) -> Option<String> {
    let day = format_description!("[year]-[month]-[day]");
    let at = OffsetDateTime::parse(text, &Rfc3339).ok();
    let at = at.or_else(|| Some(Date::parse(text, &day).ok()?.midnight().assume_utc()))?;
    // Close to the last year there may be none.
    let at = at.checked_to_offset(UtcOffset::UTC)?;
    (0..=9999).contains(&at.year()).then(|| fmt_time(at))
}

fn cursor(entry: &Value) -> String {
    let place = json!({ "createdAt": entry["createdAt"], "id": entry["id"] });
    URL_SAFE_NO_PAD.encode(place.to_string())
}

/// The place that a cursor names, as it is stored.
fn place(cursor: &str) -> Option<(String, String)> {
    let bytes = URL_SAFE_NO_PAD.decode(cursor).ok()?;
    let place: Value = serde_json::from_slice(&bytes).ok()?;
    let id = Uuid::parse_str(place["id"].as_str()?).ok()?;
    Some((moment(place["createdAt"].as_str()?)?, id.to_string()))
}

/// Which entries are wanted, and how many at once.
fn wanted(query: &Said) -> Result<(AuditFilter, usize), ApiError> {
    let said = |key: &str| match query.get(key).map(String::as_str) {
        Some("") => Err(invalid(key)),
        said => Ok(said.map(str::to_owned)),
    };
    let id = |key: &str| {
        let id = said(key)?.map(|id| Uuid::parse_str(&id));
        id.transpose().map_err(|_| invalid(key))
    };
    let at = |key: &str| {
        let at = said(key)?.map(|at| moment(&at).ok_or_else(|| invalid(key)));
        at.transpose()
    };
    let actor_type = said("actorType")?;
    let kinds = ["agent", "user", "system", "plugin"];
    if actor_type.as_deref().is_some_and(|it| !kinds.contains(&it)) {
        return Err(invalid("actorType"));
    }
    let before = match said("cursor")? {
        None => None,
        Some(cursor) => {
            let at = place(&cursor);
            Some(at.ok_or_else(|| ApiError::bad_request("Invalid audit cursor"))?)
        }
    };
    let limit = match said("limit")? {
        None => USUAL_PAGE,
        Some(limit) => {
            let limit = limit.trim().parse().ok();
            limit
                .filter(|limit| (1..=MOST_PAGE).contains(limit))
                .ok_or_else(|| invalid("limit"))?
        }
    };
    let filter = AuditFilter {
        is_everybody: wants_everybody(query)?,
        agent: id("agentId")?,
        person: said("responsibleUserId")?,
        run: id("runId")?,
        entity_type: said("entityType")?,
        entity: said("entityId")?.map(|id| id.trim().to_owned()),
        action: said("action")?,
        actor_type,
        from: at("from")?,
        to: at("to")?,
        before,
    };
    Ok((filter, limit))
}

fn wants_everybody(query: &Said) -> Result<bool, ApiError> {
    match query.get("actorScope").map(String::as_str) {
        None | Some("agents") => Ok(false),
        Some("all") => Ok(true),
        Some(_) => Err(invalid("actorScope")),
    }
}

/// Whether a filter asks what only the right to the audit shows. What
/// happened to cases is open to their readers.
fn asks_for_more(filter: &AuditFilter) -> bool {
    let is_case = filter.entity_type.as_deref() == Some("case");
    let of_cases = is_case
        || filter
            .action
            .as_ref()
            .is_some_and(|it| it.starts_with("case."));
    filter.agent.is_some()
        || filter.person.is_some()
        || filter.run.is_some()
        || (!of_cases
            && (filter.entity_type.is_some()
                || filter.entity.is_some()
                || filter.action.is_some()
                || filter.actor_type.is_some()
                || filter.from.is_some()
                || filter.to.is_some()))
}

async fn may_audit(state: &AppState, actor: &Actor, company: Uuid) -> Result<bool, ApiError> {
    if !matches!(actor, Actor::Board { .. }) {
        return Ok(false);
    }
    match assert_company_permission(state, actor, company, RIGHT).await {
        Ok(()) => Ok(true),
        Err(err) if err.status() == StatusCode::FORBIDDEN => Ok(false),
        Err(err) => Err(err),
    }
}

async fn require_right(state: &AppState, actor: &Actor, company: Uuid) -> Result<(), ApiError> {
    actor.require_board()?;
    actor.require_company(company)?;
    if may_audit(state, actor, company).await? {
        return Ok(());
    }
    Err(ApiError::forbidden(format!("Missing permission: {RIGHT}")))
}

/// The ids and the numbers of tasks and cases in a text, as they are stored.
fn names_in(text: &str, found: &mut BTreeSet<String>) {
    for word in text.split(|c: char| !c.is_ascii_alphanumeric() && c != '-') {
        // They also stand in longer words, as `PAP-7-fix-it`.
        let parts: Vec<&str> = word.split('-').collect();
        for id in parts.windows(5) {
            if let Ok(id) = Uuid::parse_str(&id.join("-")) {
                found.insert(id.to_string());
            }
        }
        // An id may also be written without its dashes.
        let whole = parts.iter().filter(|part| part.len() == 32);
        found.extend(whole.filter_map(|id| Uuid::parse_str(id).ok().map(|id| id.to_string())));
        for pair in parts.windows(2) {
            let is_number =
                !pair[1].is_empty() && pair[1].bytes().all(|byte| byte.is_ascii_digit());
            if is_number && !pair[0].is_empty() {
                found.insert(pair.join("-").to_uppercase());
            }
        }
    }
}

fn names_of(details: &Value, found: &mut BTreeSet<String>) {
    match details {
        Value::String(text) => names_in(text, found),
        Value::Array(all) => all.iter().for_each(|one| names_of(one, found)),
        Value::Object(all) => {
            for (key, value) in all {
                names_in(key, found);
                names_of(value, found);
            }
        }
        _ => {}
    }
}

/// Leave out the details that name, wherever, what the caller may not see.
async fn drop_hidden_details(
    state: &AppState,
    actor: &Actor,
    company: Uuid,
    entries: &mut [Value],
) -> Result<(), ApiError> {
    let named = |entry: &Value| {
        let mut found = BTreeSet::new();
        names_of(&entry["details"], &mut found);
        found
    };
    let names: BTreeSet<String> = entries.iter().flat_map(named).collect();
    let scope = require_read_scope(actor)?;
    let hidden = state.store.hidden_names(company, &scope, &names).await?;
    for entry in entries.iter_mut() {
        if named(entry).iter().any(|name| hidden.contains(name)) {
            entry["details"] = Value::Null;
        }
    }
    redact_entry_places(state, actor, company, entries).await
}

/// One page of entries with what they are about, and where the next begins.
async fn page(
    state: &AppState,
    actor: &Actor,
    company: Uuid,
    filter: &AuditFilter,
    most: usize,
) -> Result<(Vec<Value>, Option<String>), ApiError> {
    let store = &state.store;
    let scope = require_read_scope(actor)?;
    let mut entries = Vec::new();
    let mut filter = filter.clone();
    // Of skills that are hidden from the caller neither the length of a page
    // nor its cursor may tell.
    loop {
        let read = store.audit_entries(company, &filter, &scope, most + 1);
        let read = read.await?;
        let is_last = read.len() <= most;
        filter.before = read.last().and_then(|entry| place(&cursor(entry)));
        entries.extend(keep_visible_skills(state, actor, company, read).await?);
        if is_last || entries.len() > most {
            break;
        }
        if filter.before.is_none() {
            return Err(ApiError::internal("an entry of the audit has no place"));
        }
    }
    let is_more = entries.len() > most;
    entries.truncate(most);
    let next = entries.last().filter(|_| is_more).map(cursor);
    drop_hidden_details(state, actor, company, &mut entries).await?;
    let entities = store.audit_entities(company, &entries).await?;
    for entry in &mut entries {
        let said = |key: &str| entry[key].as_str().unwrap_or_default().to_owned();
        let key = (said("entityType"), said("entityId"));
        let mut entity = json!({ "issue": null, "comment": null, "document": null });
        if key.0 == "case" {
            entity["case"] = Value::Null;
        }
        let known = entities.get(&key).and_then(Value::as_object);
        for (name, value) in known.into_iter().flatten() {
            entity[name] = value.clone();
        }
        entry["entity"] = entity;
    }
    Ok((entries, next))
}

/// Without `actorScope=all` this is the audit of agents, for who has the
/// right to it. With it everybody sees what they may read, but only who has
/// the right sees who did it for whom.
async fn list(
    State(state): State<AppState>,
    actor: Actor,
    Path(company): Path<String>,
    Query(query): Query<Said>,
) -> Result<Json<Value>, ApiError> {
    if matches!(actor, Actor::None) {
        return Err(ApiError::unauthorized("authentication required"));
    }
    let company = Uuid::parse_str(&company).map_err(|_| ApiError::resource_not_found())?;
    let is_everybody = wants_everybody(&query)?;
    if is_everybody {
        actor.require_company(company)?;
        if let Actor::Agent {
            agent_id, run_id, ..
        } = &actor
            && !agent_has_standard_trust(&state.store, company, *agent_id, *run_id).await?
        {
            return Err(ApiError::forbidden(
                "Activity is outside this actor's authorization boundary",
            ));
        }
    } else {
        require_right(&state, &actor, company).await?;
    }
    let (filter, limit) = wanted(&query)?;
    let is_full = !is_everybody || may_audit(&state, &actor, company).await?;
    if !is_full && asks_for_more(&filter) {
        return Err(ApiError::forbidden(format!(
            "Audit filters require permission: {RIGHT}"
        )));
    }
    let (mut items, next) = page(&state, &actor, company, &filter, limit).await?;
    if !is_full {
        for item in &mut items {
            for key in ["agentId", "runId", "responsibleUserId", "details"] {
                item[key] = Value::Null;
            }
        }
    }
    if !matches!(actor, Actor::Board { .. }) {
        // What was written there may not be for agents.
        for item in &mut items {
            item["entity"]["comment"] = Value::Null;
        }
    }
    Ok(Json(json!({
        "items": items,
        "nextCursor": next,
        "accessTier": if is_full { "full" } else { "basic" },
    })))
}

/// A cell that no program takes for a formula.
fn cell(value: &Value) -> String {
    let text = value.as_str().unwrap_or_default();
    let is_formula = text.starts_with(['=', '+', '-', '@', '\t', '\r']);
    let text = format!("{}{text}", if is_formula { "'" } else { "" });
    if text.contains(['"', ',', '\r', '\n']) {
        return format!("\"{}\"", text.replace('"', "\"\""));
    }
    text
}

fn line(entry: &Value) -> String {
    let (issue, rest) = (&entry["entity"]["issue"], &entry["entity"]);
    let own = COLUMNS[..9].iter().map(|key| cell(&entry[key]));
    let about = [
        &issue["identifier"],
        &issue["title"],
        &rest["comment"]["excerpt"],
        &rest["document"]["key"],
    ];
    let cells: Vec<String> = own.chain(about.into_iter().map(cell)).collect();
    cells.join(",")
}

/// All of them in one file. That it was made is itself in the log.
async fn export(
    State(state): State<AppState>,
    actor: Actor,
    Path(company): Path<String>,
    Query(mut query): Query<Said>,
) -> Result<Response, ApiError> {
    let company = Uuid::parse_str(&company).map_err(|_| ApiError::resource_not_found())?;
    require_right(&state, &actor, company).await?;
    // It begins at the start and has no pages, whatever was said.
    query.remove("cursor");
    query.remove("limit");
    let (mut filter, _) = wanted(&query)?;
    let mut text = COLUMNS.join(",") + "\r\n";
    let mut count = 0;
    let is_cut = loop {
        let most = MOST_PAGE.min(MOST_ROWS - count);
        let (entries, next) = page(&state, &actor, company, &filter, most).await?;
        count += entries.len();
        for entry in &entries {
            text.push_str(&line(entry));
            text.push_str("\r\n");
        }
        let Some(next) = next else { break false };
        if count >= MOST_ROWS {
            break true;
        }
        let before = place(&next);
        // Or it would begin again.
        let before = before.ok_or_else(|| ApiError::internal("an entry of the audit has no place"));
        filter.before = Some(before?);
    };
    let said = |key: &str| query.get(key);
    let details = json!({
        "format": "csv",
        "rowCount": count,
        "truncated": is_cut,
        "filters": {
            "actorScope": if filter.is_everybody { "all" } else { "agents" },
            "agentId": filter.agent,
            "responsibleUserId": filter.person,
            "runId": filter.run,
            "entityType": filter.entity_type,
            "entityId": filter.entity,
            "action": filter.action,
            "actorType": filter.actor_type,
            "from": said("from"),
            "to": said("to"),
        },
    });
    let (person, about) = (board_user_id(&actor), company.to_string());
    let store = &state.store;
    let logged = store.log_activity(
        company,
        "user",
        &person,
        "audit.exported",
        "company",
        &about,
        None,
        None,
        &details,
    );
    logged.await?;
    let file = format!("attachment; filename=\"agent-audit-{company}.csv\"");
    let headers = [
        (header::CONTENT_TYPE, "text/csv; charset=utf-8".to_owned()),
        (header::CONTENT_DISPOSITION, file),
    ];
    Ok((headers, text).into_response())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::routes_summary_slots::tests::{World, status_of};

    #[test]
    fn ids_are_found_however_they_are_written() {
        let id = "0f8fad5b-d9cb-469f-a165-70867728950e";
        for text in [format!("at {id}."), format!("x-{}", id.replace('-', ""))] {
            let mut found = BTreeSet::new();
            names_in(&text, &mut found);
            assert!(found.contains(id), "{text}");
        }
    }

    impl World {
        async fn noted(&self, action: &str, about: (&str, &str), run: Option<Uuid>, more: Value) {
            let store = &self.state.store;
            let (kind, id) = about;
            let by = self.writer.to_string();
            let agent = Some(self.writer);
            store
                .log_activity(
                    self.company,
                    "agent",
                    &by,
                    action,
                    kind,
                    id,
                    agent,
                    run,
                    &more,
                )
                .await
                .unwrap();
        }

        async fn audited(&self, by: &Actor, said: &[(&str, &str)]) -> Result<Value, ApiError> {
            let company = Path(self.company.to_string());
            let shown = list(State(self.state.clone()), by.clone(), company, saying(said));
            Ok(shown.await?.0)
        }

        async fn exported(&self, by: &Actor, said: &[(&str, &str)]) -> Result<String, ApiError> {
            let company = Path(self.company.to_string());
            let file = export(State(self.state.clone()), by.clone(), company, saying(said));
            let body = axum::body::to_bytes(file.await?.into_body(), 1 << 20);
            Ok(String::from_utf8(body.await.unwrap().to_vec()).unwrap())
        }
    }

    fn saying(said: &[(&str, &str)]) -> Query<Said> {
        let said = said.iter().map(|(key, value)| (*key, *value));
        let said = said.map(|(key, value)| (key.to_owned(), value.to_owned()));
        Query(said.collect())
    }

    fn actions(shown: &Value) -> Vec<&str> {
        let items = shown["items"].as_array().unwrap().iter();
        items.map(|item| item["action"].as_str().unwrap()).collect()
    }

    #[tokio::test]
    async fn the_audit_shows_what_its_reader_may_read() {
        let w = World::new().await;
        let open = w.task("Open", "todo", &w.ann, false).await;
        let own = w.task("Own", "todo", &w.ann, true).await;
        w.run("DELETE FROM activity_log", &[]).await;
        let run = w.failed_run(w.writer, Some(own)).await;
        let ann = board_user_id(&w.ann);
        w.run("UPDATE heartbeat_runs SET responsible_user_id = ?", &[&ann])
            .await;
        let run = run.parse().unwrap();
        let (open, own) = (open.to_string(), own.to_string());
        let named = json!({ "issueId": own, "title": "Own" });
        w.noted(
            "issue.one",
            ("issue", &open),
            Some(run),
            json!({ "a": "b" }),
        )
        .await;
        w.noted("issue.two", ("issue", &own), Some(run), json!({}))
            .await;
        w.noted("tool.three", ("tool_connection", "x"), None, named)
            .await;

        let seen = w.audited(&w.ann, &[]).await.unwrap();
        assert_eq!(actions(&seen), ["tool.three", "issue.two", "issue.one"]);
        assert_eq!(seen["accessTier"], "full");
        assert_eq!(seen["items"][1]["entity"]["issue"]["title"], "Own");
        assert_eq!(seen["items"][1]["responsibleUserId"], json!(ann));
        assert_eq!(seen["items"][0]["details"]["title"], "Own");
        // Ben may audit too, but learns nothing of a task that is not his.
        let seen = w.audited(&w.ben, &[]).await.unwrap();
        assert_eq!(actions(&seen), ["tool.three", "issue.one"]);
        assert_eq!(seen["items"][0]["details"], Value::Null);
        assert_eq!(seen["items"][1]["details"], json!({ "a": "b" }));
        assert_eq!(seen["items"][1]["runId"], Value::Null);
        assert_eq!(seen["items"][1]["responsibleUserId"], Value::Null);
        // Nor can he find it by asking for it.
        let run = run.to_string();
        for said in [("runId", run.as_str()), ("responsibleUserId", ann.as_str())] {
            let seen = w.audited(&w.ben, &[said]).await.unwrap();
            assert!(actions(&seen).is_empty(), "{said:?}");
            let seen = w.audited(&w.ann, &[said]).await.unwrap();
            assert_eq!(actions(&seen), ["issue.two", "issue.one"], "{said:?}");
        }
        assert!(!w.exported(&w.ben, &[]).await.unwrap().contains("Own"));

        // Without the right one sees what happened, but not for whom. An
        // administrator does not have it by the role.
        w.run(
            "UPDATE company_memberships SET membership_role = 'admin' WHERE principal_id = ?",
            &[&board_user_id(&w.ben)],
        )
        .await;
        assert_eq!(status_of(w.audited(&w.ben, &[]).await), 403);
        assert_eq!(status_of(w.exported(&w.ben, &[]).await), 403);
        let all = ("actorScope", "all");
        let seen = w.audited(&w.ben, &[all]).await.unwrap();
        assert_eq!(seen["accessTier"], "basic");
        for item in seen["items"].as_array().unwrap() {
            for key in ["agentId", "runId", "responsibleUserId", "details"] {
                assert_eq!(item[key], Value::Null, "{key}");
            }
        }
        let asks = [all, ("entityType", "issue")];
        assert_eq!(status_of(w.audited(&w.ben, &asks).await), 403);
        let asks = [all, ("entityType", "case")];
        assert_eq!(status_of(w.audited(&w.ben, &asks).await), 200);
        assert_eq!(status_of(w.audited(&w.viewer(), &[all]).await), 403);
        assert_eq!(status_of(w.audited(&Actor::None, &[all]).await), 401);
    }

    #[tokio::test]
    async fn nothing_in_an_entry_names_what_is_hidden() {
        let w = World::new().await;
        let open = w.task("Open", "todo", &w.ann, false).await.to_string();
        let own = w.task("Own", "todo", &w.ann, true).await;
        let run = w.failed_run(w.writer, Some(own)).await;
        let own = own.to_string();
        w.run(
            "UPDATE issues SET identifier = 'ACM-77' WHERE id = ?",
            &[&own],
        )
        .await;
        w.run("DELETE FROM activity_log", &[]).await;
        let run_id: Uuid = run.parse().unwrap();
        for (action, details) in [
            ("tree.list", json!({ "cancelledIssueIds": [open, own] })),
            ("tree.deep", json!({ "a": [{ "b": own }] })),
            ("tree.key", json!({ (own.as_str()): 1 })),
            ("tree.text", json!({ "note": "On acm-77-fix-it." })),
            ("tree.word", json!({ "branch": format!("run-{own}") })),
            ("tree.run", json!({ "runId": run })),
            ("tree.open", json!({ "ids": [open], "note": "ACM-78" })),
        ] {
            w.noted(action, ("issue", &open), None, details).await;
        }
        let seen = w.audited(&w.ben, &[]).await.unwrap();
        assert_eq!(actions(&seen).len(), 7);
        for item in seen["items"].as_array().unwrap() {
            let is_open = item["action"] == "tree.open";
            assert_eq!(item["details"].is_object(), is_open, "{item}");
        }
        let seen = w.audited(&w.ann, &[]).await.unwrap();
        let items = seen["items"].as_array().unwrap();
        assert!(items.iter().all(|item| item["details"].is_object()));

        // For whom a run was is told by some entries themselves.
        let ann = board_user_id(&w.ann);
        w.noted("file.saved", ("agent", "x"), Some(run_id), json!({}))
            .await;
        w.run(
            "UPDATE activity_log SET responsible_user_id = ? WHERE action = 'file.saved'",
            &[&ann],
        )
        .await;
        let saved = ("action", "file.");
        let seen = w.audited(&w.ben, &[saved]).await.unwrap();
        assert_eq!(seen["items"][0]["responsibleUserId"], Value::Null);
        let asks = [saved, ("responsibleUserId", ann.as_str())];
        assert!(actions(&w.audited(&w.ben, &asks).await.unwrap()).is_empty());
        let seen = w.audited(&w.ann, &asks).await.unwrap();
        assert_eq!(seen["items"][0]["responsibleUserId"], json!(ann));
        assert!(!w.exported(&w.ben, &[]).await.unwrap().contains(&ann));
    }

    #[tokio::test]
    async fn deleted_words_and_hidden_skills_leave_no_trace() {
        let w = World::new().await;
        let task = w.task("Open", "todo", &w.ann, false).await.to_string();
        let comment = Uuid::now_v7().to_string();
        w.run("DELETE FROM activity_log", &[]).await;
        w.run(
            "INSERT INTO issue_comments (id, company_id, issue_id, author_type, body, \
             created_at, updated_at) VALUES (?, ?, ?, 'user', 'Secret', 'x', 'x')",
            &[&comment, &w.company.to_string(), &task],
        )
        .await;
        w.noted("issue.one", ("issue", &task), None, json!({}))
            .await;
        // Of a skill that is not there nobody is told.
        for _ in 0..3 {
            let skill = Uuid::now_v7().to_string();
            w.noted("skill.x", ("company_skill", &skill), None, json!({}))
                .await;
        }
        w.noted("issue.two", ("issue_comment", &comment), None, json!({}))
            .await;
        let one = [("limit", "1")];
        let first = w.audited(&w.ann, &one).await.unwrap();
        assert_eq!(first["items"][0]["entity"]["comment"]["excerpt"], "Secret");
        let next = first["nextCursor"].as_str().unwrap();
        let rest = [one[0], ("cursor", next)];
        let rest = w.audited(&w.ann, &rest).await.unwrap();
        assert_eq!(actions(&rest), ["issue.one"]);
        assert_eq!(rest["nextCursor"], Value::Null);
        let skills = [one[0], ("entityType", "company_skill")];
        let seen = w.audited(&w.ann, &skills).await.unwrap();
        assert_eq!(
            (actions(&seen).len(), &seen["nextCursor"]),
            (0, &Value::Null)
        );
        w.run("UPDATE issue_comments SET deleted_at = 'x'", &[])
            .await;
        let seen = w.audited(&w.ann, &one).await.unwrap();
        assert_eq!(seen["items"][0]["entity"]["comment"], Value::Null);
        assert!(!w.exported(&w.ann, &[]).await.unwrap().contains("Secret"));
    }

    #[tokio::test]
    async fn entries_are_found_and_exported() {
        let w = World::new().await;
        let task = w.task("=1+1, \"all\"", "todo", &w.ann, false).await;
        let id = task.to_string();
        w.run("DELETE FROM activity_log", &[]).await;
        for action in ["issue.a", "issue.b", "plan.c"] {
            w.noted(action, ("issue", &id), None, json!({})).await;
        }
        let two = [("limit", "2")];
        let first = w.audited(&w.ann, &two).await.unwrap();
        assert_eq!(actions(&first), ["plan.c", "issue.b"]);
        let next = first["nextCursor"].as_str().unwrap();
        let rest = [("limit", "2"), ("cursor", next)];
        let rest = w.audited(&w.ann, &rest).await.unwrap();
        assert_eq!(actions(&rest), ["issue.a"]);
        assert_eq!(rest["nextCursor"], Value::Null);
        for (said, count) in [
            (("action", "issue."), 2),
            (("entityId", id.as_str()), 3),
            (("entityType", "case"), 0),
            (("actorType", "user"), 0),
            (("from", "2099-01-01"), 0),
            (("to", "2099-01-01T00:00:00Z"), 3),
        ] {
            let seen = w.audited(&w.ann, &[said]).await.unwrap();
            assert_eq!(actions(&seen).len(), count, "{said:?}");
        }
        for said in [
            ("limit", "0"),
            ("limit", "201"),
            ("cursor", "x"),
            ("agentId", "x"),
            ("actorType", "x"),
            ("actorScope", "x"),
            ("from", "soon"),
            ("to", "9999-12-31T23:59:59-14:00"),
            ("from", "0000-01-01T00:00:00+14:00"),
            ("action", ""),
        ] {
            let status = status_of(w.audited(&w.ann, &[said]).await);
            assert_eq!(status, 400, "{said:?}");
        }

        let file = w.exported(&w.ann, &[("limit", "1")]).await.unwrap();
        let lines: Vec<_> = file.split("\r\n").collect();
        assert_eq!(lines.len(), 5);
        assert!(lines[0].starts_with("createdAt,action,"));
        assert!(lines[1].contains(",plan.c,agent,"));
        assert!(
            lines[1].contains(",\"'=1+1, \"\"all\"\"\",,"),
            "{}",
            lines[1]
        );
        let all = [("actorScope", "all"), ("action", "audit.")];
        let seen = w.audited(&w.ann, &all).await.unwrap();
        assert_eq!(actions(&seen), ["audit.exported"]);
        assert_eq!(seen["items"][0]["details"]["rowCount"], 3);
    }
}
