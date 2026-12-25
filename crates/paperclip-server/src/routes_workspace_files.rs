//! The files a task is worked on with, for people to look at (W2-10; TS
//! `routes/file-resources.ts`). Each look is in the activity log, also one
//! that was refused. Plan: `docs/plans/parity/w2-10-workspace-files.md`.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{LazyLock, Mutex, PoisonError};
use std::time::{Duration, Instant};

use axum::Json;
use axum::body::Body;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use futures::StreamExt;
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
use crate::routes_issues::board_user_id;
use crate::routes_privacy::note_change;
use crate::services::agent_files::blocking;
use crate::services::authorization::{issue_readable, require_read_scope};
use crate::services::workspace_files::{
    FoundFile, List, Page, Place, Search, hidden, refused, relative, require_shown, search,
    search_others,
};

const MOST_QUERIES: usize = 100;
const MOST_WORDS: usize = 128;
const USUAL_LIMIT: usize = 25;
const MOST_LIMIT: usize = 100;
const MOST_OFFSET: usize = 10_000;
/// Letters of a path in the log.
const MOST_LOGGED: usize = 4096;
/// Why nothing is shown of a workspace on another host.
const ELSEWHERE: &str = "remote_workspace";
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

/// What was found, for whoever asked, and whether everybody who reads the
/// task could see it: they all read what is noted of it.
struct Seen {
    shown: Value,
    is_for_all: bool,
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
    let found = blocking(move || search(Place::find(places), any, look)).await?;
    if !any || !matches!(found, Search::Missing(..)) {
        return Ok(found);
    }
    let scope = require_read_scope(actor)?;
    let others = state
        .store
        .project_file_places(task.company_id, &scope, None);
    let mut others = others.await?;
    others.retain(|place| !known.contains(&place.id));
    let other = blocking(move || search_others(Place::find(others), again)).await?;
    Ok(other.map_or(found, |(place, one)| Search::Found(place, one)))
}

/// What a file or folder is, by its path. A folder ends with a slash.
async fn about(
    who: (&AppState, &Actor, &Issue),
    place: &Where,
    said: &str,
) -> Result<Seen, ApiError> {
    let is_folder = said.trim_end().ends_with('/');
    let path = relative(said)?;
    require_shown(&path)?;
    let asked = path.clone();
    let look = move |place: &Place| match is_folder {
        true => place.look_at_folder(&asked).map(|found| found.shown),
        false => place.look_at_file(&asked).map(|found| found.shown),
    };
    match find(who, place, look).await? {
        Search::Found(place, shown) => Ok(Seen {
            shown,
            is_for_all: place.about.is_for_all,
        }),
        Search::Elsewhere(place) => Ok(Seen {
            shown: place.elsewhere(&path),
            is_for_all: place.about.is_for_all,
        }),
        Search::NoPlace => no_place(),
        Search::NoneHere(_) => none_here(),
        Search::Missing(err, _) => Err(err),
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

/// The task, for people alone, also for those who may only look: nothing is
/// changed, whatever the method. That an agent asked is noted.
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
    let task = state.store.get_issue_by_ref(task).await?;
    let is_member = actor.can_access_company(task.company_id);
    if !is_member || !issue_readable(&state.store, actor, &task).await? {
        return Err(ApiError::resource_not_found());
    }
    Ok(task)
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

    /// Which workspace was asked for. Of the path only one that is refused by
    /// itself is told, as `../a`: another could name a file that not everybody
    /// who reads the task may know of. None of a workspace that was named.
    fn path(mut self, said: &Said) -> Self {
        let path = said.get("path").filter(|path| {
            let is_refused = relative(path).map_or(true, |path| hidden(&path).is_some());
            let is_named = said.contains_key("workspaceId") || said.contains_key("projectId");
            is_refused
                && !is_named
                && !path.is_empty()
                && !has_control(path)
                && path.len() <= MOST_LOGGED
        });
        self.about.insert("displayPath".to_owned(), json!(path));
        for name in ["projectId", "workspaceId"] {
            let id = said.get(name).and_then(|id| Uuid::parse_str(id).ok());
            if let Some(id) = id {
                self.about.insert(name.to_owned(), json!(id));
            }
        }
        self
    }

    /// Which list, also when it is refused. The words are in no log.
    fn list(mut self, said: &Said) -> Self {
        for (name, asked, usual) in [
            ("workspaceSelector", "workspace", "auto"),
            ("mode", "mode", "all"),
        ] {
            let known = ["auto", "execution", "project", "all", "recent", "changed"];
            let one = said.get(asked).map_or(usual, String::as_str);
            if known.contains(&one) {
                self.about.insert(name.to_owned(), json!(one));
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

/// Of a file or folder, for the log. Whoever reads the task reads that too.
fn told(file: &Value, is_for_all: bool) -> Value {
    let ids = ["workspaceKind", "workspaceId", "projectId", "denialReason"];
    let more = ["displayPath", "byteSize", "contentType"];
    let more = more.into_iter().filter(|_| is_for_all);
    let told = ids.into_iter().chain(more);
    let told = told.map(|name| (name.to_owned(), file[name].clone()));
    Value::Object(told.collect())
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
    let told = |seen: &Seen| told(&seen.shown, seen.is_for_all);
    let found = log.end(who, found.await, told).await?;
    Ok(Json(found.shown))
}

/// An open file of a workspace, and whether its name is for all.
async fn open(
    who: (&AppState, &Actor, &Issue),
    place: &Where,
    said: &str,
) -> Result<(FoundFile, bool), ApiError> {
    let path = relative(said)?;
    require_shown(&path)?;
    let look = move |place: &Place| place.look_at_file(&path);
    match find(who, place, look).await? {
        Search::Found(place, file) => Ok((file, place.about.is_for_all)),
        Search::Elsewhere(_) => Err(refused(
            "Remote workspaces cannot be read by the server",
            "remote_workspace",
        )),
        Search::NoPlace => no_place(),
        Search::NoneHere(_) => none_here(),
        Search::Missing(err, _) => Err(err),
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
        let (file, is_for_all) = open(who, &place, said_path(&said)?).await?;
        Ok((file, is_for_all, turn))
    };
    let opened: Result<_, ApiError> = place.await;
    if is_download {
        let told = |(file, is_for_all, _): &(FoundFile, bool, Turn)| told(&file.shown, *is_for_all);
        let (file, _, turn) = log.end(who, opened, told).await?;
        return Ok(download_of(file, turn));
    }
    let read = match opened {
        Ok((file, is_for_all, turn)) => {
            let read = blocking(move || {
                let read = file.content();
                drop(turn);
                read
            });
            read.await.map(|shown| Seen { shown, is_for_all })
        }
        Err(err) => Err(err),
    };
    let told = |read: &Seen| told(&read.shown["resource"], read.is_for_all);
    let read = log.end(who, read, told).await?;
    let safe = [(header::X_CONTENT_TYPE_OPTIONS, "nosniff")];
    Ok((safe, Json(read.shown)).into_response())
}

fn download_of(found: FoundFile, turn: Turn) -> Response {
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
    // The turn lasts until all is sent, or nobody takes it any more.
    let parts = ReaderStream::new(file).inspect(move |_| {
        let _turn = &turn;
    });
    (headers, Body::from_stream(parts)).into_response()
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
        let Some(path) = self.path.clone() else {
            return self.first_there(who).await;
        };
        require_shown(&path)?;
        let look = move |place: &Place| place.look_at_folder(&path).map(|found| found.real);
        match find(who, &self.place, look).await? {
            Search::Found(place, top) => self.below(place, top).await,
            Search::Elsewhere(place) | Search::NoneHere(place) => {
                Ok(self.answer(Some(&place), Err(ELSEWHERE)))
            }
            Search::NoPlace => Ok(self.answer(None, Err("no_workspace"))),
            // One was named, and it is not there.
            Search::Missing(err, _) if !self.place.is_any() => Err(err),
            Search::Missing(_, Some(place)) => Ok(self.answer(Some(&place), Err(ELSEWHERE))),
            Search::Missing(_, None) => Ok(self.answer(None, Err("no_local_workspace"))),
        }
    }

    /// What is in the folder `top` of a workspace.
    async fn below(&self, place: Place, top: PathBuf) -> Result<Value, ApiError> {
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

    /// What is in the first workspace that can be looked into. If one was
    /// named, only that counts.
    async fn first_there(
        &self,
        (state, actor, task): (&AppState, &Actor, &Issue),
    ) -> Result<Value, ApiError> {
        let places = self.place.places(state, actor, task).await?;
        let places = blocking(move || Ok(Place::find(places))).await?;
        let mut first = None;
        for place in places {
            let why = match &place.root {
                None if place.is_gone => "workspace_unavailable",
                None => ELSEWHERE,
                Some(root) if self.mode == Mode::Changed => match changed_files(root).await {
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
                Some(root) => {
                    let top = root.clone();
                    return self.below(place, top).await;
                }
            };
            first.get_or_insert((place, why));
            if !self.place.is_any() {
                break;
            }
        }
        Ok(match &first {
            Some((place, why)) => self.answer(Some(place), Err(why)),
            None => self.answer(None, Err("no_workspace")),
        })
    }
}

async fn list(
    State(state): State<AppState>,
    actor: Actor,
    Path(task): Path<String>,
    Query(said): Query<Said>,
) -> Result<Json<Value>, ApiError> {
    let log = Log::new(
        "issue.file_resource_list",
        "issue.file_resource_list_denied",
    );
    let log = log.path(&said).list(&said);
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
            Ok(found) => (found.shown, None),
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
            answer["unavailableReason"] =
                json!(why.unwrap_or_else(|| "unsupported_resource".into()));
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
            let path =
                relative(&one.path).map_or_else(|_| one.path.trim().to_owned(), |_| one.shown());
            if seen.insert((path, one.place.clone())) {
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

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::routes_assets::tests::told as read_answer;
    use crate::routes_summary_slots::tests::World;

    type Got = Result<Value, (u16, String)>;

    fn said(pairs: &[(&str, &str)]) -> Said {
        let pairs = pairs.iter();
        let pairs = pairs.map(|(name, value)| ((*name).to_owned(), (*value).to_owned()));
        pairs.collect()
    }

    fn no(status: u16, code: &str) -> Got {
        Err((status, code.to_owned()))
    }

    fn paths(list: &Value) -> Vec<&str> {
        let items = list["items"].as_array().unwrap().iter();
        items
            .map(|item| item["relativePath"].as_str().unwrap())
            .collect()
    }

    impl World {
        /// A folder on the disk with these files.
        fn folder_with(&self, name: &str, files: &[(&str, &str)]) -> PathBuf {
            let folder = self
                .state
                .config
                .paperclip_home
                .join("looked-at")
                .join(name);
            std::fs::create_dir_all(&folder).unwrap();
            for (path, text) in files {
                let path = folder.join(path);
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                std::fs::write(path, text).unwrap();
            }
            folder
        }

        async fn project_folder(&self, project: Uuid, folder: &std::path::Path) -> Uuid {
            let id = Uuid::now_v7();
            self.run(
                "INSERT INTO project_workspaces (id, company_id, project_id, name, cwd, \
                   is_primary, created_at, updated_at) \
                 VALUES (?, ?, ?, 'Main', ?, 1, '2026-12-25T00:00:00.000Z', \
                   '2026-12-25T00:00:00.000Z')",
                &[
                    &id.to_string(),
                    &self.company.to_string(),
                    &project.to_string(),
                    folder.to_str().unwrap(),
                ],
            )
            .await;
            id
        }

        async fn task_folder(&self, task: Uuid, folder: &std::path::Path) {
            self.run(
                "INSERT INTO execution_workspaces (id, company_id, source_issue_id, name, cwd, \
                   created_at, updated_at) \
                 VALUES (?, ?, ?, 'secret-name', ?, '2026-12-25T00:00:00.000Z', \
                   '2026-12-25T00:00:00.000Z')",
                &[
                    &Uuid::now_v7().to_string(),
                    &self.company.to_string(),
                    &task.to_string(),
                    folder.to_str().unwrap(),
                ],
            )
            .await;
        }

        async fn vault(&self) -> Uuid {
            let store = &self.state.store;
            let vault = store.create_project(self.company, None, "Vault", None);
            let vault = vault.await.unwrap().id;
            self.run(
                "UPDATE projects SET visibility = 'private' WHERE id = ?",
                &[&vault.to_string()],
            )
            .await;
            vault
        }

        async fn looks_at(&self, by: &Actor, what: &str, task: Uuid, q: &[(&str, &str)]) -> Got {
            let (state, at) = (State(self.state.clone()), Path(task.to_string()));
            let (by, q) = (by.clone(), Query(said(q)));
            let answer = match what {
                "list" => list(state, by, at, q).await.map(|answer| answer.0),
                "resolve" => resolve(state, by, at, q).await.map(|answer| answer.0),
                _ => match content(state, by, at, q).await {
                    Ok(answer) => {
                        let (_, _, body) = read_answer(answer).await;
                        Ok(serde_json::from_slice(&body).unwrap())
                    }
                    Err(err) => Err(err),
                },
            };
            answer.map_err(|err| (err.status().as_u16(), code_of(&err)))
        }

        async fn looks_noted(&self, action: &str) -> Vec<Value> {
            let sql = "SELECT details FROM activity_log WHERE action = ? ORDER BY created_at, id";
            let rows = sqlx::query_scalar::<_, String>(sql).bind(action.to_owned());
            let rows = rows.fetch_all(self.state.store.pool()).await.unwrap();
            let rows = rows.iter();
            rows.map(|row| serde_json::from_str(row).unwrap()).collect()
        }
    }

    #[tokio::test]
    async fn the_files_are_for_people_who_may_read_the_task() {
        let w = World::new().await;
        let folder = w.folder_with("a", &[("docs/a.md", "Hello"), (".env", "KEY=1")]);
        w.project_folder(w.project, &folder).await;
        let open = w.task("Open", "todo", &w.ann, false).await;
        let closed = w.task("Closed", "todo", &w.ann, true).await;
        let file = [("path", "./docs//a.md")];

        let shown = w.looks_at(&w.ann, "resolve", closed, &file).await.unwrap();
        assert_eq!(shown["kind"], "file");
        assert_eq!(shown["displayPath"], "docs/a.md");
        assert_eq!(shown["previewKind"], "text");
        assert_eq!(shown["byteSize"], 5);
        assert_eq!(shown["workspaceLabel"], "Main");
        let read = w.looks_at(&w.ann, "content", closed, &file).await.unwrap();
        assert_eq!(
            read["content"],
            json!({ "encoding": "utf8", "data": "Hello" })
        );
        assert!(
            w.looks_at(&w.viewer(), "content", open, &file)
                .await
                .is_ok()
        );

        for what in ["list", "resolve", "content"] {
            let got = w.looks_at(&w.ben, what, closed, &file).await;
            assert_eq!(got, no(404, "not_found"), "{what}");
            let got = w.looks_at(&w.agent_in(None), what, open, &file).await;
            assert_eq!(got, no(403, "forbidden"), "{what}");
        }
        let secret = [("path", "docs/../.env")];
        let got = w.looks_at(&w.ann, "content", open, &secret).await;
        assert_eq!(got, no(403, "denied_secret"));
        // Nor is it in a list.
        let all = w.looks_at(&w.ann, "list", open, &[]).await.unwrap();
        assert_eq!(paths(&all), ["docs"]);

        let noted = w.looks_noted("issue.file_resource_content_read").await;
        assert_eq!(noted.len(), 2);
        assert_eq!(noted[0]["outcome"], "success");
        // Not everybody who reads the task has to see the project.
        assert!(noted[0].get("displayPath").is_none(), "{}", noted[0]);
        let noted = w.looks_noted("issue.file_resource_content_denied").await;
        let why: Vec<&Value> = noted.iter().map(|one| &one["denialReason"]).collect();
        assert_eq!(why, ["forbidden", "denied_secret"]);
        assert_eq!(noted[1]["displayPath"], "docs/../.env");
        assert!(!json!(noted).to_string().contains("KEY"));
        w.clean_disk().await;
    }

    #[tokio::test]
    async fn a_download_is_never_shown_as_a_page() {
        let w = World::new().await;
        let folder = w.folder_with("a", &[("a.html", "<script>1</script>")]);
        w.project_folder(w.project, &folder).await;
        let task = w.task("Open", "todo", &w.ann, false).await;
        let (state, at) = (State(w.state.clone()), Path(task.to_string()));
        let query = Query(said(&[("path", "a.html"), ("download", "true")]));
        let answer = content(state, w.ben.clone(), at, query).await.unwrap();
        let headers = answer.headers().clone();
        // It takes a turn until it is read.
        let key = (FILES.name, task, board_user_id(&w.ben));
        let now = || LOOKS.lock().unwrap()[&key].now;
        assert_eq!(now(), 1);
        let (_, _, body) = read_answer(answer).await;
        assert_eq!(&body[..], b"<script>1</script>");
        assert_eq!(now(), 0);
        assert_eq!(headers["content-length"], "18");
        assert_eq!(headers["x-content-type-options"], "nosniff");
        let policy = headers["content-security-policy"].to_str().unwrap();
        assert!(policy.starts_with("sandbox"));
        let kept = headers["content-disposition"].to_str().unwrap();
        assert!(kept.starts_with("attachment"), "{kept}");
        let noted = w.looks_noted("issue.file_resource_download").await;
        assert_eq!(noted.len(), 1);
        w.clean_disk().await;
    }

    #[tokio::test]
    async fn a_hidden_project_is_as_none() {
        let w = World::new().await;
        let task = w.task("Open", "todo", &w.ann, false).await;
        let empty = w.folder_with("empty", &[]);
        w.project_folder(w.project, &empty).await;
        let vault = w.vault().await;
        let folder = w.folder_with("vault", &[("only-here.md", "Secret"), ("b.bin", "a\0b")]);
        let place = w.project_folder(vault, &folder).await;
        let (project, place) = (vault.to_string(), place.to_string());
        let file = ("path", "only-here.md");
        let named = [
            file,
            ("projectId", project.as_str()),
            ("workspaceId", place.as_str()),
        ];
        for what in ["resolve", "content", "list"] {
            let got = w.looks_at(&w.ben, what, task, &named).await;
            assert_eq!(got, no(404, "not_found"), "{what}");
        }
        // Without a name it is not found there either.
        let got = w.looks_at(&w.ben, "resolve", task, &[file]).await;
        assert_eq!(got, no(404, "not_found"));

        // Ann sees it, and Ben what was noted of the task.
        let ann = board_user_id(&w.ann);
        w.run(
            "INSERT INTO project_access_members (id, company_id, project_id, subject_type, \
               subject_id, created_at) VALUES (?, ?, ?, 'user', ?, '2026-12-25T00:00:00.000Z')",
            &[
                &Uuid::now_v7().to_string(),
                &w.company.to_string(),
                &project,
                &ann,
            ],
        )
        .await;
        for what in ["resolve", "content"] {
            assert!(w.looks_at(&w.ann, what, task, &named).await.is_ok());
            assert!(w.looks_at(&w.ann, what, task, &[file]).await.is_ok());
        }
        assert!(w.looks_at(&w.ann, "list", task, &named[1..]).await.is_ok());
        let binary = [("path", "b.bin")];
        let got = w.looks_at(&w.ann, "content", task, &binary).await;
        assert_eq!(got, no(422, "unsupported_content"));
        let sql = "SELECT details FROM activity_log WHERE action LIKE 'issue.file_resource%'";
        let noted = sqlx::query_scalar::<_, String>(sql);
        let noted = noted.fetch_all(w.state.store.pool()).await.unwrap();
        assert!(noted.len() >= 10);
        for word in ["Vault", "only-here", "b.bin"] {
            assert!(!noted.concat().contains(word), "{word}: {noted:?}");
        }

        w.run("UPDATE projects SET visibility = 'open'", &[]).await;
        let shown = w.looks_at(&w.ben, "resolve", task, &named).await.unwrap();
        assert_eq!(shown["displayPath"], "Vault / only-here.md");
        let found = w.looks_at(&w.ben, "resolve", task, &[file]).await;
        assert_eq!(found.unwrap(), shown);
        let other = w.project.to_string();
        let wrong = [
            file,
            ("projectId", other.as_str()),
            ("workspaceId", place.as_str()),
        ];
        let got = w.looks_at(&w.ben, "resolve", task, &wrong).await;
        assert_eq!(got, no(422, "workspace_project_mismatch"));
        let half = [file, ("projectId", project.as_str())];
        let got = w.looks_at(&w.ben, "resolve", task, &half).await;
        assert_eq!(got, no(422, "invalid_target"));
        w.clean_disk().await;
    }

    #[tokio::test]
    async fn the_folder_of_a_private_parent_stays_private() {
        let w = World::new().await;
        let parent = w.task("Closed", "todo", &w.ann, true).await;
        let child = w.task("Open", "todo", &w.ann, false).await;
        w.run(
            "UPDATE issues SET parent_id = ? WHERE id = ?",
            &[&parent.to_string(), &child.to_string()],
        )
        .await;
        let folder = w.folder_with("parent", &[("a.md", "Secret")]);
        w.task_folder(parent, &folder).await;
        let file = [("path", "a.md"), ("workspace", "execution")];
        let shown = w.looks_at(&w.ann, "resolve", child, &file).await.unwrap();
        assert_eq!(shown["workspaceKind"], "execution_workspace");
        assert_eq!(shown["workspaceLabel"], "Task workspace");
        let got = w.looks_at(&w.ben, "resolve", child, &file).await;
        assert_eq!(got, no(422, "no_workspace"));
        let noted = w.looks_noted("issue.file_resource_resolve").await;
        assert!(noted[0].get("displayPath").is_none(), "{}", noted[0]);
        // Of its own folder all of its readers may know.
        w.task_folder(child, &folder).await;
        assert!(w.looks_at(&w.ben, "resolve", child, &file).await.is_ok());
        let noted = w.looks_noted("issue.file_resource_resolve").await;
        assert_eq!(noted[1]["displayPath"], "a.md");
        w.clean_disk().await;
    }

    #[tokio::test]
    async fn changed_files_are_those_git_names() {
        let w = World::new().await;
        let folder = w.folder_with("a", &[("a.md", "1"), ("sub/b.md", "2")]);
        w.project_folder(w.project, &folder).await;
        let task = w.task("Open", "todo", &w.ann, false).await;
        let changed = [("mode", "changed")];
        // The folder may lie below another repository, but not here.
        let list = w.looks_at(&w.ann, "list", task, &changed).await.unwrap();
        assert_eq!(list["state"], "unavailable");
        assert_eq!(list["unavailableReason"], "changed_unavailable");
        let noted = w.looks_noted("issue.file_resource_list").await;
        assert_eq!(noted[0]["outcome"], "unavailable");

        let git = std::process::Command::new("git")
            .args(["init", "-q"])
            .current_dir(&folder)
            .status();
        assert!(git.unwrap().success());
        let list = w.looks_at(&w.ann, "list", task, &changed).await.unwrap();
        assert_eq!(list["state"], "available");
        assert_eq!(paths(&list), ["a.md", "sub/b.md"]);
        let words = [("q", "B.MD"), ("limit", "1")];
        let list = w.looks_at(&w.ann, "list", task, &words).await.unwrap();
        assert_eq!(paths(&list), ["sub/b.md"]);
        assert_eq!(list["query"]["q"], "B.MD");

        // The folder is there no more.
        let folder_gone = [("path", "none")];
        let list = w.looks_at(&w.ann, "list", task, &folder_gone).await;
        assert_eq!(list.unwrap()["unavailableReason"], "no_local_workspace");
        let named = [("path", "none"), ("workspace", "project")];
        let got = w.looks_at(&w.ann, "list", task, &named).await;
        assert_eq!(got, no(404, "not_found"));
        std::fs::rename(&folder, folder.with_extension("moved")).unwrap();
        let list = w.looks_at(&w.ann, "list", task, &[]).await.unwrap();
        assert_eq!(list["unavailableReason"], "workspace_unavailable");
        w.clean_disk().await;
    }

    #[tokio::test]
    async fn a_list_says_why_it_is_empty() {
        let w = World::new().await;
        let task = w.task("Open", "todo", &w.ann, false).await;
        let list = w.looks_at(&w.ann, "list", task, &[]).await.unwrap();
        assert_eq!(list["unavailableReason"], "no_workspace");
        for wrong in [
            ("mode", "new"),
            ("limit", "0"),
            ("limit", "101"),
            ("offset", "-1"),
            ("q", "a\u{7}"),
            ("workspace", "mine"),
        ] {
            let got = w.looks_at(&w.ann, "list", task, &[wrong]).await;
            assert_eq!(got, no(422, "invalid_query"), "{wrong:?}");
        }
        let words = [("q", "é".repeat(65))];
        let words = words
            .each_ref()
            .map(|(name, words)| (*name, words.as_str()));
        let got = w.looks_at(&w.ann, "list", task, &words).await;
        assert_eq!(got, no(422, "invalid_query"));
        let noted = w.looks_noted("issue.file_resource_list_denied").await;
        let last = noted.last().unwrap();
        assert_eq!(last["workspaceSelector"], "auto");
        assert_eq!(last["mode"], "all");
        assert!(!last.to_string().contains('é'));
        w.clean_disk().await;
    }

    #[tokio::test]
    async fn many_files_are_asked_for_at_once() {
        let w = World::new().await;
        let folder = w.folder_with("a", &[("docs/a.md", "1")]);
        w.project_folder(w.project, &folder).await;
        let task = w.task("Open", "todo", &w.ann, false).await;
        let ask = |queries: Value| {
            let (state, at) = (State(w.state.clone()), Path(task.to_string()));
            let body = Json(json!({ "queries": queries }));
            // Also who may only look, though it is a POST.
            availability(state, w.viewer(), at, body)
        };
        let answer = ask(json!([
            { "path": "docs/a.md" },
            { "path": "./docs/a.md" },
            { "path": "docs/" },
            { "path": "none.md" },
            { "path": "/home/someone/a.md" },
            { "path": "a.md" },
        ]));
        let answer = answer.await.unwrap().0;
        let results = answer["results"].as_array().unwrap();
        let brief = |one: &Value| {
            let path = one["query"]["path"].as_str().unwrap().to_owned();
            let why = one["unavailableReason"].as_str().unwrap_or_default();
            (path, one["openable"] == true, why.to_owned())
        };
        let brief: Vec<_> = results.iter().map(brief).collect();
        let is = |path: &str, open: bool, why: &str| (path.to_owned(), open, why.to_owned());
        assert_eq!(
            brief,
            [
                is("docs/a.md", true, ""),
                is("docs/", true, ""),
                is("none.md", false, "not_found"),
                is("a.md", false, "invalid_path"),
                is("a.md", false, "not_found"),
            ]
        );
        let noted = w.looks_noted("issue.file_resource_availability").await;
        assert_eq!(noted[0]["requestedCount"], 6);
        assert_eq!(noted[0]["openableCount"], 2);
        let many = json!(vec![json!({ "path": "a" }); MOST_QUERIES + 1]);
        for wrong in [many, json!([{}]), json!("a")] {
            let err = ask(wrong).await.unwrap_err();
            assert_eq!(code_of(&err), "invalid_availability_request");
        }
        w.clean_disk().await;
    }

    #[test]
    fn who_looks_too_often_waits() {
        let person = |user_id| Actor::Board {
            user_id,
            source: crate::auth::BoardSource::Session,
            company_scope: None,
            instance_admin: false,
            memberships: Vec::new(),
            read_only_companies: Vec::new(),
            read_only: false,
            restricted_key: false,
        };
        let (ann, ben) = (person(Uuid::new_v4()), person(Uuid::new_v4()));
        let limit = Limit {
            name: "test",
            a_minute: 4,
            at_once: 2,
        };
        let task = Uuid::new_v4();
        let first = limit.take(&ann, task).unwrap();
        let _second = limit.take(&ann, task).unwrap();
        let err = limit.take(&ann, task).unwrap_err();
        assert_eq!(code_of(&err), "concurrency_limited");
        assert!(limit.take(&ben, task).is_ok());
        assert!(limit.take(&ann, Uuid::new_v4()).is_ok());
        drop(first);
        drop(limit.take(&ann, task).unwrap());
        let err = limit.take(&ann, task).unwrap_err();
        assert_eq!(code_of(&err), "rate_limited");
    }
}
