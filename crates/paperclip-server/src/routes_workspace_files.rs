//! The files a task is worked on with, for people to look at (W2-10; TS
//! `routes/file-resources.ts`). Each look is in the activity log, also one
//! that was refused. Plan: `docs/plans/parity/w2-10-workspace-files.md`.

use std::collections::{HashMap, HashSet};
use std::sync::{LazyLock, Mutex, PoisonError};
use std::time::{Duration, Instant};

use axum::Json;
use axum::body::Body;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use paperclip_adapters::git_changes::changed_files;
use paperclip_db::workspace_files::{FilePlace, Wanted};
use paperclip_domain::Issue;
use serde_json::{Map, Value, json};
use tokio::io::AsyncReadExt;
use tokio_util::io::ReaderStream;
use uuid::Uuid;

use crate::AppState;
use crate::auth::Actor;
use crate::error::ApiError;
use crate::routes_assets::disposition;
use crate::routes_issues::{board_user_id, load_issue_by_ref};
use crate::routes_privacy::note_change;
use crate::services::agent_files::blocking;
use crate::services::authorization::require_read_scope;
use crate::services::workspace_files::{
    FoundFile, List, Page, Place, Search, refused, relative, require_shown, search, search_others,
};

const MOST_QUERIES: usize = 100;
const MOST_WORDS: usize = 128;
const USUAL_LIMIT: usize = 25;
const MOST_LIMIT: usize = 100;
const MOST_OFFSET: usize = 10_000;
const MINUTE: Duration = Duration::from_secs(60);

type Said = HashMap<String, String>;

pub fn routes() -> axum::Router<AppState> {
    axum::Router::new()
        .route("/api/issues/{ref}/file-resources/list", get(list))
        .route("/api/issues/{ref}/file-resources/resolve", get(resolve))
        .route("/api/issues/{ref}/file-resources/content", get(content))
        .route(
            "/api/issues/{ref}/file-resources/availability",
            post(availability),
        )
}

/// How often somebody may look at the files of one task.
struct Limit {
    name: &'static str,
    a_minute: u32,
    at_once: u32,
}

const LISTS: Limit = Limit {
    name: "workspace file list",
    a_minute: 30,
    at_once: 2,
};
const FILES: Limit = Limit {
    name: "file preview",
    a_minute: 120,
    at_once: 6,
};
const MANY: Limit = Limit {
    name: "workspace file availability",
    a_minute: 60,
    at_once: 2,
};

type Key = (&'static str, Uuid, String);

struct Looks {
    since: Instant,
    count: u32,
    now: u32,
}

static LOOKS: LazyLock<Mutex<HashMap<Key, Looks>>> = LazyLock::new(Mutex::default);

/// One look at the files of a task, until it is dropped.
#[derive(Debug)]
struct Turn(Key);

impl Drop for Turn {
    fn drop(&mut self) {
        let mut looks = LOOKS.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(looks) = looks.get_mut(&self.0) {
            looks.now -= 1;
        }
    }
}

impl Limit {
    fn take(&self, actor: &Actor, task: Uuid) -> Result<Turn, ApiError> {
        let too_many = |why: String, code: &str| {
            let status = StatusCode::TOO_MANY_REQUESTS;
            Err(ApiError::detailed(
                status,
                why,
                code,
                json!({ "code": code }),
            ))
        };
        let now = Instant::now();
        let key = (self.name, task, board_user_id(actor));
        let mut all = LOOKS.lock().unwrap_or_else(PoisonError::into_inner);
        all.retain(|_, looks| looks.now > 0 || now.duration_since(looks.since) < MINUTE);
        let looks = all.entry(key.clone()).or_insert(Looks {
            since: now,
            count: 0,
            now: 0,
        });
        if now.duration_since(looks.since) >= MINUTE {
            (looks.since, looks.count) = (now, 0);
        }
        looks.count += 1;
        if looks.count > self.a_minute {
            return too_many(format!("Too many {} requests", self.name), "rate_limited");
        }
        if looks.now >= self.at_once {
            let why = format!("Too many concurrent {} requests", self.name);
            return too_many(why, "concurrency_limited");
        }
        looks.now += 1;
        Ok(Turn(key))
    }
}

/// Which workspaces are asked about.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct Where {
    wanted: Wanted,
    /// A project, and one of its workspaces.
    target: Option<(Uuid, Uuid)>,
}

impl Where {
    fn said(said: &Said) -> Result<Self, ApiError> {
        let wanted = match said.get("workspace").map(String::as_str) {
            None | Some("auto") => Wanted::Any,
            Some("execution") => Wanted::Task,
            Some("project") => Wanted::Project,
            Some(_) => {
                return Err(refused(
                    "workspace must be auto, execution or project",
                    "invalid_query",
                ));
            }
        };
        let id = |name: &str| {
            let id = said.get(name).map(|id| Uuid::parse_str(id));
            id.transpose()
                .map_err(|_| refused(&format!("{name} must be an id"), "invalid_query"))
        };
        let target = match (id("projectId")?, id("workspaceId")?) {
            (None, None) => None,
            (Some(project), Some(workspace)) => Some((project, workspace)),
            _ => {
                return Err(refused(
                    "Workspace file target requires both projectId and workspaceId",
                    "invalid_target",
                ));
            }
        };
        Ok(Self { wanted, target })
    }

    /// The first workspace that has it will do.
    fn is_any(&self) -> bool {
        self.wanted == Wanted::Any && self.target.is_none()
    }

    fn name(&self) -> &'static str {
        match self.wanted {
            Wanted::Any => "auto",
            Wanted::Task => "execution",
            Wanted::Project => "project",
        }
    }

    async fn places(
        &self,
        state: &AppState,
        actor: &Actor,
        task: &Issue,
    ) -> Result<Vec<FilePlace>, ApiError> {
        let (store, scope) = (&state.store, require_read_scope(actor)?);
        let Some((project, workspace)) = self.target else {
            return Ok(store.task_file_places(task, &scope, self.wanted).await?);
        };
        let found = store.project_file_places(task.company_id, &scope, Some(workspace));
        let found = found.await?;
        match found.first() {
            None => Err(ApiError::not_found("Project workspace not found")),
            Some(place) if place.project_id != Some(project) => Err(refused(
                "Workspace does not belong to the selected project",
                "workspace_project_mismatch",
            )),
            Some(_) => Ok(found),
        }
    }
}

fn has_control(text: &str) -> bool {
    text.chars().any(|c| c < ' ' || c == '\u{7f}')
}

/// The path that is asked for, as it was sent.
fn said_path(said: &Said) -> Result<&str, ApiError> {
    let path = said.get("path").map(String::as_str).unwrap_or_default();
    match has_control(path) {
        true => Err(refused(
            "Workspace file path contains an invalid character",
            "invalid_path",
        )),
        false => Ok(path),
    }
}

fn no_place<T>() -> Result<T, ApiError> {
    Err(refused(
        "No workspace is available for this issue",
        "no_workspace",
    ))
}

fn none_here<T>() -> Result<T, ApiError> {
    Err(refused(
        "No local-readable workspace is available for this issue",
        "no_local_workspace",
    ))
}

/// Look for something in the workspaces of a task, then in those of all
/// projects.
async fn find<T: Send + 'static>(
    (state, actor, task): (&AppState, &Actor, &Issue),
    place: &Where,
    look: impl Fn(&Place) -> Result<T, ApiError> + Clone + Send + 'static,
) -> Result<Search<T>, ApiError> {
    let any = place.is_any();
    let places = place.places(state, actor, task).await?;
    let known: HashSet<Uuid> = places.iter().map(|place| place.id).collect();
    let again = look.clone();
    let found = blocking(move || search(Place::find(places, any)?, any, look)).await?;
    if !any || !matches!(found, Search::Missing(_)) {
        return Ok(found);
    }
    let scope = require_read_scope(actor)?;
    let others = state
        .store
        .project_file_places(task.company_id, &scope, None);
    let mut others = others.await?;
    others.retain(|place| !known.contains(&place.id));
    let other = blocking(move || search_others(Place::find(others, true)?, again)).await?;
    Ok(other.map_or(found, |(place, one)| Search::Found(place, one)))
}

/// What a file or folder is, by its path. A folder ends with a slash.
async fn about(
    who: (&AppState, &Actor, &Issue),
    place: &Where,
    said: &str,
) -> Result<Value, ApiError> {
    let is_folder = said.trim_end().ends_with('/');
    let path = relative(said)?;
    require_shown(&path)?;
    let asked = path.clone();
    let look = move |place: &Place| match is_folder {
        true => place.look_at_folder(&asked).map(|found| found.shown),
        false => place.look_at_file(&asked).map(|found| found.shown),
    };
    match find(who, place, look).await? {
        Search::Found(_, shown) => Ok(shown),
        Search::Elsewhere(place) => Ok(place.elsewhere(&path)),
        Search::NoPlace => no_place(),
        Search::NoneHere(_) => none_here(),
        Search::Missing(err) => Err(err),
    }
}

fn code_of(err: &ApiError) -> String {
    match err {
        ApiError::Detailed { code, .. } => code.clone(),
        ApiError::NotFound(_) => "not_found".to_owned(),
        ApiError::Forbidden(_) => "forbidden".to_owned(),
        ApiError::Conflict(_) => "conflict".to_owned(),
        ApiError::Validation(_) => "unprocessable".to_owned(),
        _ => "unknown".to_owned(),
    }
}

/// The task, for people alone. That an agent asked is noted.
async fn task_of(
    state: &AppState,
    actor: &Actor,
    task: &str,
    log: &Log,
) -> Result<Issue, ApiError> {
    if let Err(err) = actor.require_board() {
        if let (Actor::Agent { company_id, .. }, Ok(task)) = (actor, Uuid::parse_str(task)) {
            log.refused(state, actor, (*company_id, task), &err).await;
        }
        return Err(err);
    }
    load_issue_by_ref(state, actor, task).await
}

/// What is noted of a look.
struct Log {
    done: &'static str,
    refused: &'static str,
    about: Map<String, Value>,
}

impl Log {
    fn new(done: &'static str, refused: &'static str) -> Self {
        Self {
            done,
            refused,
            about: Map::new(),
        }
    }

    /// Which path, as far as it can be repeated.
    fn path(mut self, said: &Said) -> Self {
        let path = said.get("path").filter(|path| !has_control(path));
        self.about.insert("displayPath".to_owned(), json!(path));
        for name in ["projectId", "workspaceId"] {
            let id = said.get(name).and_then(|id| Uuid::parse_str(id).ok());
            if let Some(id) = id {
                self.about.insert(name.to_owned(), json!(id));
            }
        }
        self
    }

    async fn note(
        &self,
        state: &AppState,
        actor: &Actor,
        (company, task): (Uuid, Uuid),
        (action, outcome): (&str, &str),
        more: Value,
    ) {
        let mut details = self.about.clone();
        details.insert("outcome".to_owned(), json!(outcome));
        if let Value::Object(more) = more {
            details.extend(more);
        }
        details.retain(|_, value| !value.is_null());
        let details = Value::Object(details);
        let entity = ("issue", task);
        note_change(state, actor, company, action, entity, &details).await;
    }

    async fn refused(&self, state: &AppState, actor: &Actor, at: (Uuid, Uuid), err: &ApiError) {
        let more = json!({ "denialReason": code_of(err) });
        let what = (self.refused, "denied");
        self.note(state, actor, at, what, more).await;
    }

    /// Note how it went.
    async fn end<T>(
        &self,
        (state, actor, task): (&AppState, &Actor, &Issue),
        done: Result<T, ApiError>,
        more: impl Fn(&T) -> Value,
    ) -> Result<T, ApiError> {
        let at = (task.company_id, task.id);
        match &done {
            Ok(one) => {
                let what = (self.done, "success");
                self.note(state, actor, at, what, more(one)).await;
            }
            Err(err) => self.refused(state, actor, at, err).await,
        }
        done
    }
}

/// Of a file, for the log.
fn told(file: &Value) -> Value {
    let names = [
        "workspaceKind",
        "workspaceId",
        "projectId",
        "projectName",
        "displayPath",
        "byteSize",
        "contentType",
        "denialReason",
    ];
    let told = names.map(|name| (name.to_owned(), file[name].clone()));
    Value::Object(told.into_iter().collect())
}

async fn resolve(
    State(state): State<AppState>,
    actor: Actor,
    Path(task): Path<String>,
    Query(said): Query<Said>,
) -> Result<Json<Value>, ApiError> {
    let log = Log::new(
        "issue.file_resource_resolve",
        "issue.file_resource_resolve_denied",
    );
    let log = log.path(&said);
    let task = task_of(&state, &actor, &task, &log).await?;
    let who = (&state, &actor, &task);
    let found = async {
        let place = Where::said(&said)?;
        let path = said_path(&said)?;
        let _turn = FILES.take(&actor, task.id)?;
        about(who, &place, path).await
    };
    let found = log.end(who, found.await, told).await?;
    Ok(Json(found))
}

/// An open file of a workspace.
async fn open(
    who: (&AppState, &Actor, &Issue),
    place: &Where,
    said: &str,
) -> Result<FoundFile, ApiError> {
    let path = relative(said)?;
    require_shown(&path)?;
    let look = move |place: &Place| place.look_at_file(&path);
    match find(who, place, look).await? {
        Search::Found(_, file) => Ok(file),
        Search::Elsewhere(_) => Err(refused(
            "Remote workspaces cannot be read by the server",
            "remote_workspace",
        )),
        Search::NoPlace => no_place(),
        Search::NoneHere(_) => none_here(),
        Search::Missing(err) => Err(err),
    }
}

async fn content(
    State(state): State<AppState>,
    actor: Actor,
    Path(task): Path<String>,
    Query(said): Query<Said>,
) -> Result<Response, ApiError> {
    let download = said.get("download").map(String::as_str);
    let is_download = matches!(download, Some("true" | "1"));
    let log = match is_download {
        true => Log::new(
            "issue.file_resource_download",
            "issue.file_resource_download_denied",
        ),
        false => Log::new(
            "issue.file_resource_content_read",
            "issue.file_resource_content_denied",
        ),
    };
    let log = log.path(&said);
    let task = task_of(&state, &actor, &task, &log).await?;
    let who = (&state, &actor, &task);
    let place = async {
        let place = Where::said(&said)?;
        let turn = FILES.take(&actor, task.id)?;
        let file = open(who, &place, said_path(&said)?).await?;
        Ok((file, turn))
    };
    let opened: Result<_, ApiError> = place.await;
    if is_download {
        let (file, _turn) = log.end(who, opened, |(file, _)| told(&file.shown)).await?;
        return Ok(download_of(file));
    }
    let read = match opened {
        Ok((file, turn)) => {
            let read = blocking(move || file.content()).await;
            drop(turn);
            read
        }
        Err(err) => Err(err),
    };
    let read = log.end(who, read, |read| told(&read["resource"])).await?;
    let safe = [(header::X_CONTENT_TYPE_OPTIONS, "nosniff")];
    Ok((safe, Json(read)).into_response())
}

fn download_of(found: FoundFile) -> Response {
    let mut headers = HeaderMap::new();
    let name = found.shown["title"].as_str().unwrap_or("workspace-file");
    for (key, value) in [
        (header::CONTENT_TYPE, found.content_type),
        (header::CACHE_CONTROL, "private, max-age=60"),
        (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        (
            header::CONTENT_SECURITY_POLICY,
            "sandbox; default-src 'none'",
        ),
    ] {
        headers.insert(key, HeaderValue::from_static(value));
    }
    headers.insert(header::CONTENT_LENGTH, HeaderValue::from(found.size));
    if let Some(said) = disposition("attachment", name) {
        headers.insert(header::CONTENT_DISPOSITION, said);
    }
    // It may grow while it is sent.
    let file = tokio::fs::File::from_std(found.file).take(found.size);
    (headers, Body::from_stream(ReaderStream::new(file))).into_response()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    All,
    Recent,
    Changed,
}

/// Which files are wanted in a list.
struct ListQuery {
    place: Where,
    path: Option<String>,
    mode: Mode,
    words: Option<String>,
    page: Page,
}

impl ListQuery {
    fn said(said: &Said) -> Result<Self, ApiError> {
        let wrong = |why: &str| refused(why, "invalid_query");
        let place = Where::said(said)?;
        let path = Some(said_path(said)?.trim()).filter(|path| !path.is_empty());
        let path = path.map(relative).transpose()?;
        let mode = match said.get("mode").map(String::as_str) {
            // In a folder all is shown.
            _ if path.is_some() => Mode::All,
            None | Some("all") => Mode::All,
            Some("recent") => Mode::Recent,
            Some("changed") => Mode::Changed,
            Some(_) => return Err(wrong("mode must be all, recent or changed")),
        };
        let words = said.get("q").map(|words| words.trim());
        let words = words.filter(|words| !words.is_empty());
        if words.is_some_and(|words| has_control(words) || words.len() > MOST_WORDS) {
            return Err(wrong("Workspace file search is too long or invalid"));
        }
        let number = |name: &str, usual: usize, least: usize, most: usize| {
            let Some(said) = said.get(name) else {
                return Ok(usual);
            };
            let number = said.trim().parse::<usize>().ok();
            let number = number.filter(|number| (least..=most).contains(number));
            number.ok_or_else(|| wrong(&format!("{name} must be {least} to {most}")))
        };
        Ok(Self {
            place,
            path,
            mode,
            words: words.map(str::to_owned),
            page: Page {
                words: words.map(str::to_lowercase),
                limit: number("limit", USUAL_LIMIT, 1, MOST_LIMIT)?,
                offset: number("offset", 0, 0, MOST_OFFSET)?,
            },
        })
    }

    fn mode_name(&self) -> &'static str {
        match self.mode {
            Mode::All => "all",
            Mode::Recent => "recent",
            Mode::Changed => "changed",
        }
    }

    fn answer(&self, place: Option<&Place>, found: Result<List, &str>) -> Value {
        let (state, why, list) = match found {
            Ok(list) => ("available", None, list),
            Err(why) => ("unavailable", Some(why), List::default()),
        };
        let mut answer = json!({
            "kind": "workspace_file_list",
            "state": state,
            "workspace": place.map(Place::shown),
            "query": {
                "workspace": self.place.name(),
                "mode": self.mode_name(),
                "path": self.path,
                "q": self.words,
                "limit": self.page.limit,
                "offset": self.page.offset,
            },
            "items": list.items,
            "scannedCount": list.looked_through,
            "truncated": list.truncated,
        });
        if let Some(why) = why {
            answer["unavailableReason"] = json!(why);
        }
        answer
    }

    async fn run(&self, who: (&AppState, &Actor, &Issue)) -> Result<Value, ApiError> {
        if self.mode == Mode::Changed {
            return self.changed(who).await;
        }
        if let Some(path) = &self.path {
            require_shown(path)?;
        }
        let path = self.path.clone();
        let look = move |place: &Place| match (&path, &place.root) {
            (Some(path), _) => place.look_at_folder(path).map(|found| found.real),
            (None, Some(root)) => Ok(root.clone()),
            (None, None) => Err(ApiError::not_found("Workspace folder not found")),
        };
        let (place, top) = match find(who, &self.place, look).await? {
            Search::Found(place, top) => (place, top),
            Search::Elsewhere(place) => {
                return Ok(self.answer(Some(&place), Err("remote_workspace")));
            }
            Search::NoPlace => return Ok(self.answer(None, Err("no_workspace"))),
            Search::NoneHere(None) => return Ok(self.answer(None, Err("no_local_workspace"))),
            Search::NoneHere(Some(place)) => {
                return Ok(self.answer(Some(&place), Err("remote_workspace")));
            }
            Search::Missing(err) => return Err(err),
        };
        let (path, page) = (self.path.clone().unwrap_or_default(), self.page.clone());
        let mode = self.mode;
        let (place, list) = blocking(move || {
            let list = match mode {
                Mode::All if page.words.is_none() => place.list_folder(&top, &path, &page),
                mode => place.list_all(&top, &path, mode == Mode::Recent, &page),
            };
            Ok((place, list))
        })
        .await?;
        Ok(self.answer(Some(&place), Ok(list)))
    }

    /// The files that git says were changed.
    async fn changed(
        &self,
        (state, actor, task): (&AppState, &Actor, &Issue),
    ) -> Result<Value, ApiError> {
        let any = self.place.is_any();
        let places = self.place.places(state, actor, task).await?;
        let places = blocking(move || Place::find(places, any)).await?;
        if places.is_empty() {
            return Ok(self.answer(None, Err("no_workspace")));
        }
        let mut first = None;
        for place in places {
            let why = match &place.root {
                None => "remote_workspace",
                Some(root) => match changed_files(root).await {
                    Ok(paths) => {
                        let page = self.page.clone();
                        let (place, list) = blocking(move || {
                            let list = place.list_named(paths, &page);
                            Ok((place, list))
                        })
                        .await?;
                        return Ok(self.answer(Some(&place), Ok(list)));
                    }
                    Err(err) => {
                        tracing::info!(%err, workspace = %place.about.id, "no changes to show");
                        "changed_unavailable"
                    }
                },
            };
            first.get_or_insert((place, why));
        }
        Ok(match &first {
            Some((place, why)) => self.answer(Some(place), Err(why)),
            None => self.answer(None, Err("no_local_workspace")),
        })
    }
}

async fn list(
    State(state): State<AppState>,
    actor: Actor,
    Path(task): Path<String>,
    Query(said): Query<Said>,
) -> Result<Json<Value>, ApiError> {
    let log = Log::new("issue.file_resource_list", "issue.file_resource_list_denied");
    let log = log.path(&said);
    let task = task_of(&state, &actor, &task, &log).await?;
    let who = (&state, &actor, &task);
    let found = async {
        let query = ListQuery::said(&said)?;
        let _turn = LISTS.take(&actor, task.id)?;
        query.run(who).await
    };
    let told = |found: &Value| {
        let place = &found["workspace"];
        let is_there = found["state"] == "available";
        json!({
            "outcome": if is_there { "success" } else { "unavailable" },
            "workspaceSelector": found["query"]["workspace"],
            "mode": found["query"]["mode"],
            "workspaceKind": place["workspaceKind"],
            "workspaceId": place["workspaceId"],
            "projectId": place["projectId"],
            "projectName": place["projectName"],
            "resultCount": found["items"].as_array().map(Vec::len),
            "scannedCount": found["scannedCount"],
            "truncated": found["truncated"],
            "denialReason": found["unavailableReason"],
        })
    };
    let found = log.end(who, found.await, told).await?;
    Ok(Json(found))
}

/// One of many paths that a text names.
struct Named {
    path: String,
    place: Where,
}

fn named(body: &Value) -> Option<Vec<Named>> {
    let queries = body.get("queries")?.as_array()?;
    if queries.len() > MOST_QUERIES {
        return None;
    }
    let one = |query: &Value| {
        let mut said = Said::new();
        for (key, value) in query.as_object()? {
            said.insert(key.clone(), value.as_str()?.to_owned());
        }
        let path = said_path(&said).ok().filter(|path| !path.is_empty())?;
        let path = path.to_owned();
        let place = Where::said(&said).ok()?;
        Some(Named { path, place })
    };
    queries.iter().map(one).collect()
}

impl Named {
    /// The path as it is given back: as usual, or without where it was if it
    /// leads out of the workspace.
    fn shown(&self) -> String {
        let said = self.path.trim();
        let end = if said.ends_with('/') { "/" } else { "" };
        if let Ok(path) = relative(said) {
            return format!("{path}{end}");
        }
        let is_whole = said.starts_with(['/', '\\'])
            || said.get(1..2) == Some(":")
            || said.to_ascii_lowercase().starts_with("file://");
        if !is_whole {
            return said.to_owned();
        }
        let mut parts = said.split(['/', '\\']).rev();
        let name = parts.find(|part| !part.is_empty());
        name.unwrap_or("[invalid path]").to_owned()
    }

    async fn look(&self, who: (&AppState, &Actor, &Issue)) -> Result<Value, ApiError> {
        let (found, why) = match about(who, &self.place, &self.path).await {
            Ok(found) => (found, None),
            Err(ApiError::Internal(why)) => return Err(ApiError::Internal(why)),
            Err(err) => (Value::Null, Some(code_of(&err))),
        };
        let can = &found["capabilities"];
        let is_open = can["preview"] == true || can["listChildren"] == true;
        let mut answer = json!({
            "query": {
                "path": self.shown(),
                "workspace": self.place.name(),
                "projectId": self.place.target.map(|(project, _)| project),
                "workspaceId": self.place.target.map(|(_, workspace)| workspace),
            },
            "openable": is_open,
            "resource": found,
        });
        if !is_open {
            let why = why.or_else(|| found["denialReason"].as_str().map(str::to_owned));
            answer["unavailableReason"] = json!(why.unwrap_or_else(|| "unsupported_resource".into()));
        }
        Ok(answer)
    }
}

async fn availability(
    State(state): State<AppState>,
    actor: Actor,
    Path(task): Path<String>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, ApiError> {
    let mut log = Log::new(
        "issue.file_resource_availability",
        "issue.file_resource_availability_denied",
    );
    let count = body["queries"].as_array().map_or(0, Vec::len);
    log.about.insert("requestedCount".to_owned(), json!(count));
    let task = task_of(&state, &actor, &task, &log).await?;
    let who = (&state, &actor, &task);
    let found = async {
        let named = named(&body).ok_or_else(|| {
            let code = "invalid_availability_request";
            let why = "Workspace file availability request is invalid";
            ApiError::detailed(StatusCode::BAD_REQUEST, why, code, json!({ "code": code }))
        })?;
        let _turn = MANY.take(&actor, task.id)?;
        let mut seen = HashSet::new();
        let mut results = Vec::new();
        for one in named {
            if seen.insert((one.shown(), one.place.clone())) {
                results.push(one.look(who).await?);
            }
        }
        Ok(results)
    };
    let told = |results: &Vec<Value>| {
        let open = results.iter().filter(|one| one["openable"] == true).count();
        json!({
            "uniqueCount": results.len(),
            "openableCount": open,
            "unavailableCount": results.len() - open,
        })
    };
    let results = log.end(who, found.await, told).await?;
    Ok(Json(json!({
        "kind": "workspace_file_availability",
        "results": results,
    })))
}
