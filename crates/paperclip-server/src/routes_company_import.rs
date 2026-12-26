//! Bringing in a company that comes as a package, also as a new one (P80).
//! Mirrors `/companies/import`, `/companies/import/preview` and
//! `/companies/import/jobs/:jobId` of TS `routes/companies.ts`.
//!
//! A package comes as JSON with its files, or as one zip file: as the field
//! `package` of a form with `meta` beside it, or as the body with `?meta=`.

use std::convert::Infallible;
use std::io::Write;
use std::sync::Arc;
use std::time::Duration;

use axum::Json;
use axum::body::{Body, Bytes};
use axum::extract::multipart::{Field, Multipart, MultipartError};
use axum::extract::{DefaultBodyLimit, FromRequest, Path, Query, Request, State};
use axum::http::StatusCode;
use axum::http::header::{CONTENT_LENGTH, CONTENT_TYPE};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use futures::StreamExt;
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::sync::OwnedSemaphorePermit;

use crate::AppState;
use crate::auth::Actor;
use crate::config::{COMPANY_IMPORT_HIDDEN, Config};
use crate::error::ApiError;
use crate::routes_issues::board_user_id;
use crate::routes_portability::{Target, bring_in, preview_of, refused, target_of};
use crate::services::agent_files::{blocking, to_the_end};
use crate::services::import_transfers::{self, Applying};
use crate::services::package_zip::{Limits, unpack};

/// Of a package that is sent as JSON, as in TS.
const LARGEST_JSON: usize = 64 * 1024 * 1024;
/// Of what is said beside a zip file.
pub(crate) const LARGEST_META: usize = 10 * 1024 * 1024;
/// Of one file in a zip file.
const LARGEST_FILE: usize = 512 * 1024 * 1024;
/// How many times as much may come out of a zip file as may be sent.
const GROWS: usize = 4;
/// Somebody who sends nothing any more must not keep others from it.
pub(crate) const LONGEST_UPLOAD: Duration = Duration::from_secs(15 * 60);
const LONGEST_PAUSE: Duration = Duration::from_secs(30);
/// How much of an answer goes out at a time.
const AT_A_TIME: usize = 256 * 1024;
/// Of an answer that shows a package.
const LARGEST_ANSWER: usize = 64 * 1024 * 1024;
/// How much of a text such an answer shows when all of them are too much.
const LONGEST_SHOWN: usize = 2000;

pub fn routes() -> axum::Router<AppState> {
    axum::Router::new()
        .route("/api/companies/import", post(import))
        .route("/api/companies/import/preview", post(preview))
        .route("/api/companies/import/jobs/{jobId}", get(job))
        // Each way to send a package has a limit of its own here.
        .layer(DefaultBodyLimit::disable())
}

/// Whether anything is brought in here at all.
pub(crate) fn require_open(config: &Config) -> Result<(), ApiError> {
    let closed = |message: &str, code: &'static str| {
        ApiError::detailed(StatusCode::FORBIDDEN, message, code, json!({}))
    };
    if config.cloud_managed {
        let message = "Company import is disabled on cloud-managed instances";
        return Err(closed(message, "cloud_managed"));
    }
    if config.general_hidden_fields.contains(COMPANY_IMPORT_HIDDEN) {
        let message = "Company import is hidden by the hosting operator";
        return Err(closed(message, "settings_operator_managed"));
    }
    Ok(())
}

/// See that there is something that somebody could bring a package into, before
/// it is read.
pub(crate) fn may_import(state: &AppState, actor: &Actor) -> Result<(), ApiError> {
    require_open(&state.config)?;
    actor.require_board()?;
    let can_write = match actor {
        Actor::Board {
            memberships,
            read_only_companies,
            ..
        } => memberships
            .iter()
            .any(|company| !read_only_companies.contains(company)),
        _ => false,
    };
    if can_write {
        return Ok(());
    }
    actor.require_instance_admin()
}

/// What somebody sent, with the room it takes.
pub(crate) struct Sent {
    pub body: Value,
    pub signature: String,
    pub room: OwnedSemaphorePermit,
    /// When it came in parts. Whoever has this holds it for the import.
    pub transfer: Option<Applying>,
}

pub(crate) fn hex(digest: &[u8]) -> String {
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

#[derive(Deserialize)]
pub(crate) struct Asked {
    #[serde(rename = "async")]
    later: Option<String>,
    meta: Option<String>,
}

impl Asked {
    /// Whether the request is answered before the work is done.
    pub(crate) fn is_later(&self) -> bool {
        self.later.as_deref() == Some("1")
    }
}

/// How much memory a JSON text may take. Small things take far more there than
/// in the text.
const MOST_MEMORY: usize = 512 * 1024 * 1024;
/// What an object takes at least, and what one more thing in it or in a list.
const PER_OBJECT: usize = 640;
const PER_VALUE: usize = 64;

/// About what a JSON text takes in memory.
fn memory_of(json: &[u8]) -> usize {
    let (mut all, mut in_text, mut is_escaped) = (0, false, false);
    for sign in json {
        match sign {
            _ if is_escaped => is_escaped = false,
            b'\\' if in_text => is_escaped = true,
            b'"' => in_text = !in_text,
            b'{' if !in_text => all += PER_OBJECT,
            b'[' | b',' if !in_text => all += PER_VALUE,
            _ => {}
        }
    }
    all
}

/// Read what was sent as JSON. It takes a while when it is much.
pub(crate) fn read_json(sent: &[u8]) -> Result<Value, ApiError> {
    if memory_of(sent) > MOST_MEMORY {
        return Err(ApiError::PayloadTooLarge(
            "The import has too many parts to be read".to_owned(),
        ));
    }
    let read = serde_json::from_slice(sent);
    read.map_err(|_| ApiError::bad_request("The request is not valid JSON"))
}

/// Wait for what comes next, but not forever.
pub(crate) async fn next<T>(comes: impl Future<Output = T>) -> Result<T, ApiError> {
    let came = tokio::time::timeout(LONGEST_PAUSE, comes).await;
    came.map_err(|_| ApiError::bad_request("The upload stopped"))
}

/// All that is sent, unless it is too much.
pub(crate) async fn read_body(body: Body, most: usize) -> Result<Option<Vec<u8>>, ApiError> {
    let (mut all, mut comes) = (Vec::new(), body.into_data_stream());
    while let Some(some) = next(comes.next()).await? {
        let some = some.map_err(|_| ApiError::bad_request("The upload is not complete"))?;
        if some.len() > most - all.len() {
            return Ok(None);
        }
        all.extend_from_slice(&some);
    }
    Ok(Some(all))
}

/// The bytes of a request, and what is said beside them when they are a zip file.
async fn read_request(
    meta: Option<String>,
    request: Request,
    most: usize,
) -> Result<(Vec<u8>, Option<String>), ApiError> {
    let kind = request.headers().get(CONTENT_TYPE);
    let kind = kind.and_then(|kind| kind.to_str().ok()).unwrap_or_default();
    let kind = kind.to_ascii_lowercase();
    let is_zip = ["application/zip", "application/x-zip-compressed"];
    if kind.contains("multipart/form-data") {
        let form = Multipart::from_request(request, &()).await;
        let form = form.map_err(|_| ApiError::bad_request("The upload is not a form"))?;
        let (zip, meta) = read_form(form, most).await?;
        return Ok((zip, Some(meta.unwrap_or_default())));
    }
    if is_zip.iter().any(|zip| kind.contains(zip)) {
        let zip = read_body(request.into_body(), most).await?;
        let zip = zip.ok_or_else(|| too_large(most))?;
        return Ok((zip, Some(meta.unwrap_or_default())));
    }
    let sent = read_body(request.into_body(), LARGEST_JSON).await?;
    let sent = sent.ok_or_else(|| {
        ApiError::PayloadTooLarge(
            "The package is too large to be sent as JSON. Send it as a zip file.".to_owned(),
        )
    })?;
    Ok((sent, None))
}

/// Read a package. Whoever calls this goes on with it when the request is given
/// up, as the room has to stay taken for as long as something is done with it.
async fn receive(
    state: &AppState,
    meta: Option<String>,
    request: Request,
) -> Result<Sent, ApiError> {
    let room = state.imports.room()?;
    let most = state.config.import_zip_max_bytes;
    let read = tokio::time::timeout(LONGEST_UPLOAD, read_request(meta, request, most)).await;
    let (bytes, meta) = read.map_err(|_| ApiError::bad_request("The upload took too long"))??;
    // It takes a while when much is in it.
    let opens = move || {
        let mut signature = Sha256::new();
        signature.update(&bytes);
        let body = match meta {
            None => read_json(&bytes)?,
            Some(meta) => {
                signature.update([0]);
                signature.update(&meta);
                with_zip(said_beside(&meta)?, &bytes, most)?
            }
        };
        Ok((body, hex(&signature.finalize())))
    };
    let (body, signature) = blocking(opens).await?;
    Ok(Sent {
        body,
        signature,
        room,
        transfer: None,
    })
}

pub(crate) fn too_large(most: usize) -> ApiError {
    let most = most / (1024 * 1024);
    ApiError::validation(format!("Import package exceeds the {most} MB upload limit"))
}

async fn read_form(
    mut form: Multipart,
    most: usize,
) -> Result<(Vec<u8>, Option<String>), ApiError> {
    let cut = |_: MultipartError| ApiError::bad_request("The upload is not a complete form");
    let (mut zip, mut meta) = (None, None);
    while let Some(field) = next(form.next_field()).await?.map_err(cut)? {
        match field.name() {
            Some("package") if zip.is_none() => {
                zip = Some(read_field(field, most).await?);
            }
            Some("meta") if meta.is_none() => {
                let read = read_field(field, LARGEST_META).await?;
                let read = String::from_utf8(read);
                let read = read.map_err(|_| ApiError::bad_request("meta is not text"))?;
                meta = Some(read);
            }
            _ => return Err(ApiError::bad_request("Unexpected field")),
        }
    }
    let empty = || ApiError::bad_request("Import package upload was empty.");
    Ok((zip.ok_or_else(empty)?, meta))
}

async fn read_field(mut field: Field<'_>, most: usize) -> Result<Vec<u8>, ApiError> {
    let cut = |_: MultipartError| ApiError::bad_request("The upload is not a complete form");
    let mut all = Vec::new();
    while let Some(part) = next(field.chunk()).await?.map_err(cut)? {
        if part.len() > most - all.len() {
            return Err(too_large(most));
        }
        all.extend_from_slice(&part);
    }
    Ok(all)
}

/// All that is asked for beside the package itself.
pub(crate) fn said_beside(meta: &str) -> Result<Value, ApiError> {
    if meta.trim().is_empty() {
        return Ok(json!({}));
    }
    let meta = read_json(meta.as_bytes())?;
    if !meta.is_object() {
        return Err(ApiError::bad_request(
            "Import package metadata must be a JSON object.",
        ));
    }
    Ok(meta)
}

pub(crate) fn with_zip(mut body: Value, zip: &[u8], most: usize) -> Result<Value, ApiError> {
    if zip.is_empty() {
        return Err(ApiError::bad_request("Import package upload was empty."));
    }
    let total = most.saturating_mul(GROWS);
    let limits = Limits {
        entry: LARGEST_FILE.min(total),
        total,
    };
    let unpacked = unpack(zip, limits)
        .map_err(|why| ApiError::bad_request(format!("Import package could not be read: {why}")))?;
    if unpacked.files.is_empty() {
        return Err(ApiError::bad_request("Import package contained no files."));
    }
    body["source"] = json!({ "type": "inline" });
    if let Some(root) = unpacked.root {
        body["source"]["rootPath"] = json!(root);
    }
    body["source"]["files"] = Value::Object(unpacked.files);
    Ok(body)
}

async fn preview(
    State(state): State<AppState>,
    actor: Actor,
    Query(asked): Query<Asked>,
    request: Request,
) -> Result<Response, ApiError> {
    may_import(&state, &actor)?;
    let shows = async move {
        let mut sent = receive(&state, asked.meta, request).await?;
        let target = target_of(&state, &actor, &mut sent.body, false).await?;
        show(&state, &actor, &target, sent.body, sent.room).await
    };
    to_the_end(shows).await
}

/// Answer with what would come of an import. The answer is large, and in memory
/// until somebody read it.
pub(crate) async fn show(
    state: &AppState,
    actor: &Actor,
    target: &Target,
    mut body: Value,
    room: OwnedSemaphorePermit,
) -> Result<Response, ApiError> {
    let shown = state.imports.room_to_show()?;
    let told = preview_of(state, actor, target, &mut body).await?;
    drop(body);
    let text = blocking(move || written(told)).await?;
    drop(room);
    Ok(answered(text, shown))
}

/// Sends a large answer. It is in memory until somebody read it, and the room
/// for it is taken until then.
pub(crate) fn answered(text: Vec<u8>, shown: OwnedSemaphorePermit) -> Response {
    let length = text.len();
    // Somebody who does not read it must not keep it in memory.
    let (sends, comes) = tokio::sync::mpsc::channel(1);
    let sends_all = async move {
        for part in text.chunks(AT_A_TIME) {
            // A copy, as a connection may hold a part for long after this, and
            // a piece of the whole would keep all of it.
            let part = Bytes::copy_from_slice(part);
            if sends.send_timeout(part, LONGEST_PAUSE).await.is_err() {
                return;
            }
        }
    };
    tokio::spawn(async move {
        let _shown = shown;
        // Also not by reading it as slowly as they can.
        let _ = tokio::time::timeout(LONGEST_UPLOAD, sends_all).await;
    });
    let parts = futures::stream::unfold(comes, |mut comes| async move {
        let part = comes.recv().await?;
        Some((Ok::<_, Infallible>(part), comes))
    });
    // With its length nobody takes a part of it for the whole.
    let head = [
        (CONTENT_TYPE, "application/json".to_owned()),
        (CONTENT_LENGTH, length.to_string()),
    ];
    (head, Body::from_stream(parts)).into_response()
}

/// A text that does not get longer than it may.
struct Short {
    text: Vec<u8>,
    most: usize,
}

impl Write for Short {
    fn write(&mut self, some: &[u8]) -> std::io::Result<usize> {
        if some.len() > self.most - self.text.len() {
            return Err(std::io::ErrorKind::FileTooLarge.into());
        }
        self.text.extend_from_slice(some);
        Ok(some.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Write what a package would bring in. Where that is too long, long texts are
/// cut: a package can have a book in each of its tasks.
pub(crate) fn written(told: Value) -> Result<Vec<u8>, ApiError> {
    shortened(told, LARGEST_ANSWER)
}

/// Write an answer as it is, or say that it is too large.
pub(crate) fn whole(told: &Value, most: usize) -> Result<Vec<u8>, ApiError> {
    let text = Vec::new();
    let mut short = Short { text, most };
    match serde_json::to_writer(&mut short, told) {
        Ok(()) => Ok(short.text),
        Err(err) if err.is_io() => Err(ApiError::PayloadTooLarge(
            "The package is too large. Choose less of the company.".to_owned(),
        )),
        Err(err) => Err(ApiError::internal(err.to_string())),
    }
}

fn shortened(mut told: Value, most: usize) -> Result<Vec<u8>, ApiError> {
    for is_cut in [false, true] {
        if is_cut {
            cut_texts(&mut told["manifest"]);
            // Their names stay, as somebody may choose some of them.
            let files = told["files"].as_object_mut();
            let files = files.into_iter().flat_map(|files| files.values_mut());
            files.for_each(|content| *content = json!(""));
            if let Some(warnings) = told["warnings"].as_array_mut() {
                warnings.push(json!(
                    "The package is too large to be shown. Its files look empty here, and long \
                     texts are cut. They come along as they are."
                ));
            }
        }
        let text = Vec::new();
        let mut short = Short { text, most };
        match serde_json::to_writer(&mut short, &told) {
            Ok(()) => return Ok(short.text),
            Err(err) if err.is_io() => {}
            Err(err) => return Err(ApiError::internal(err.to_string())),
        }
    }
    Err(ApiError::PayloadTooLarge(
        "The package has too much in it to be shown".to_owned(),
    ))
}

fn cut_texts(value: &mut Value) {
    match value {
        Value::String(text) if text.len() > LONGEST_SHOWN => {
            text.truncate(text.floor_char_boundary(LONGEST_SHOWN));
            text.shrink_to_fit();
            text.push('…');
        }
        Value::Array(all) => all.iter_mut().for_each(cut_texts),
        Value::Object(all) => all.values_mut().for_each(cut_texts),
        _ => {}
    }
}

async fn import(
    State(state): State<AppState>,
    actor: Actor,
    Query(asked): Query<Asked>,
    request: Request,
) -> Result<Response, ApiError> {
    may_import(&state, &actor)?;
    let is_later = asked.is_later();
    let begins = async move {
        let mut sent = receive(&state, asked.meta, request).await?;
        let target = target_of(&state, &actor, &mut sent.body, true).await?;
        go_on(state, actor, target, sent, is_later).await
    };
    to_the_end(begins).await
}

/// Bring in what was sent, now or after the request was answered.
pub(crate) async fn go_on(
    state: AppState,
    actor: Actor,
    target: Target,
    sent: Sent,
    is_later: bool,
) -> Result<Response, ApiError> {
    if !is_later {
        return Ok(match bring_in_all(state, actor, target, sent).await? {
            Ok(told) => Json(told).into_response(),
            Err(errors) => refused(&errors).into_response(),
        });
    }
    let begun = state.imports.begin(&board_user_id(&actor), &sent.signature);
    let (id, told) = match begun {
        Ok(begun) => begun,
        Err(told) => {
            if let Some(transfer) = sent.transfer {
                let why = "another import of the same person was running";
                import_transfers::settle(&state, transfer.id, Some(why)).await;
            }
            return Ok((StatusCode::CONFLICT, Json(told)).into_response());
        }
    };
    let jobs = Arc::clone(&state.imports);
    tokio::spawn(async move {
        let ended = match bring_in_all(state, actor, target, sent).await {
            Ok(Ok(told)) => Ok(told),
            Ok(Err(errors)) => Err(errors.join("; ")),
            Err(err) => Err(err.told()),
        };
        jobs.end(&id, ended);
    });
    Ok((StatusCode::ACCEPTED, Json(told)).into_response())
}

/// The room is free again when it is done, and so is the upload.
async fn bring_in_all(
    state: AppState,
    actor: Actor,
    target: Target,
    sent: Sent,
) -> Result<Result<Value, Vec<String>>, ApiError> {
    let mut sent = sent;
    let transfer = sent.transfer.take();
    let id = transfer.as_ref().map(|transfer| transfer.id);
    let with = state.clone();
    let brings = async move {
        let Sent {
            mut body,
            room: _room,
            ..
        } = sent;
        bring_in(&with, &actor, target, &mut body, id).await
    };
    let ended = to_the_end(brings).await;
    if let Some(transfer) = transfer {
        let why = match &ended {
            Ok(Ok(_)) => None,
            Ok(Err(errors)) => Some(errors.join("; ")),
            Err(err) => Some(err.told()),
        };
        import_transfers::settle(&state, transfer.id, why.as_deref()).await;
    }
    ended
}

async fn job(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    require_open(&state.config)?;
    actor.require_board()?;
    let told = state.imports.told(&id, &board_user_id(&actor));
    told.map(Json)
        .ok_or_else(|| ApiError::not_found("Import job not found"))
}

#[cfg(test)]
pub(crate) mod tests {
    use std::net::SocketAddr;

    use axum::body::to_bytes;
    use axum::extract::ConnectInfo;
    use axum::http::Request;
    use paperclip_domain::AgentStatus;
    use tower::ServiceExt;
    use uuid::Uuid;

    use super::*;
    use crate::auth::BoardSource;
    use crate::services::package_zip::tests::zip;

    const SETTINGS: &str = "schemaVersion: 7\nagents:\n  ada:\n    adapter:\n      \
                            type: claude_local\n  bob:\n    adapter:\n      type: claude_local\n\
                            company:\n  requireBoardApprovalForNewAgents: true\n";

    pub(crate) struct Server {
        pub home: std::path::PathBuf,
        pub state: AppState,
    }

    impl Server {
        pub(crate) async fn new(set: &[(&str, &str)]) -> Self {
            let store = paperclip_db::Store::connect_memory().await.unwrap();
            let home = std::env::temp_dir().canonicalize().unwrap();
            let home = home.join(format!("paperclip-p80-{}", Uuid::new_v4()));
            std::fs::create_dir(&home).unwrap();
            let of = home.to_string_lossy().into_owned();
            let own = [("PAPERCLIP_HOME", of.as_str())];
            let set: Vec<(&str, &str)> = set.iter().copied().chain(own).collect();
            let config = Config::from_getter(|key| {
                let one = set.iter().find(|(name, _)| *name == key);
                one.map(|(_, value)| (*value).to_owned())
            });
            let state = AppState::new(store, config.unwrap());
            Self { home, state }
        }

        async fn sends(&self, path: &str, kind: &str, body: impl Into<Body>) -> (u16, Value) {
            let method = if kind.is_empty() { "GET" } else { "POST" };
            self.asks(method, path, kind, body).await
        }

        pub(crate) async fn asks(
            &self,
            method: &str,
            path: &str,
            kind: &str,
            body: impl Into<Body>,
        ) -> (u16, Value) {
            let request = Request::builder()
                .method(method)
                .header("host", "localhost");
            let request = request.uri(format!("/api/companies/import{path}"));
            let request = request.header(CONTENT_TYPE, kind).body(body.into());
            let mut request = request.unwrap();
            let peer = SocketAddr::from(([127, 0, 0, 1], 49152));
            request.extensions_mut().insert(ConnectInfo(peer));
            let router = routes().merge(crate::routes_import_transfers::routes());
            let router = router.with_state(self.state.clone());
            let answer = router.oneshot(request).await.unwrap();
            let status = answer.status().as_u16();
            let told = to_bytes(answer.into_body(), usize::MAX).await.unwrap();
            (status, serde_json::from_slice(&told).unwrap_or_default())
        }

        /// What became of a job.
        pub(crate) async fn ended(&self, path: &str) -> Value {
            for _ in 0..500 {
                let told = self.sends(path, "", "").await.1;
                if told["job"]["status"] != "running" {
                    return told;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            panic!("{path} does not end")
        }

        pub(crate) async fn sends_json(&self, path: &str, body: &Value) -> (u16, Value) {
            self.sends(path, "application/json", body.to_string()).await
        }
    }

    impl Drop for Server {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.home);
        }
    }

    fn files() -> Value {
        json!({
            "COMPANY.md": "---\nname: Moon\ndescription: Up\n---\n",
            ".paperclip.yaml": SETTINGS,
            "agents/ada/AGENTS.md": "---\nname: Ada\n---\nBe kind.",
            "agents/bob/AGENTS.md": "---\nname: Bob\nreportsTo: ada\n---\nHelp.",
        })
    }

    pub(crate) fn files_in(folder: &std::path::Path) -> usize {
        let Ok(all) = std::fs::read_dir(folder) else {
            return 0;
        };
        let all = all.map(Result::unwrap);
        all.map(|one| match one.file_type().unwrap().is_dir() {
            true => files_in(&one.path()),
            false => 1,
        })
        .sum()
    }

    pub(crate) fn zipped() -> Vec<u8> {
        let files = files();
        let files = files.as_object().unwrap();
        let named: Vec<_> = files
            .iter()
            .map(|(path, text)| (format!("moon/{path}"), text.as_str().unwrap()))
            .collect();
        let named = named
            .iter()
            .map(|(path, text)| (path.as_str(), text.as_bytes()));
        zip(&named.collect::<Vec<_>>())
    }

    fn form(parts: &[(&str, &[u8])]) -> (String, Vec<u8>) {
        let mut all = Vec::new();
        for (name, content) in parts {
            let head = format!("--sep\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n");
            all.extend_from_slice(head.as_bytes());
            all.extend_from_slice(content);
            all.extend_from_slice(b"\r\n");
        }
        all.extend_from_slice(b"--sep--\r\n");
        ("multipart/form-data; boundary=sep".to_owned(), all)
    }

    const TASKS: &str = "
labels:
  - name: bug
    color: \"#ff0000\"
tasks:
  launch:
    labels: [\"bug\", \"later\"]
    documents:
      - key: plan
        title: The plan
        path: tasks/launch/plan.md
    workProducts:
      - type: pull_request
        provider: github
        title: A change
        url: https://example.com/pull/1
    monitor:
      notes: Is it built
      scheduledBy: assignee
      hadSchedule: true
  after:
    blockedBy: [\"launch\", \"daily\"]
routines:
  daily:
    catchUpPolicy: skip_missed
    triggers:
      - kind: schedule
        cronExpression: \"0 9 * * *\"
        timezone: Europe/Berlin
      - kind: schedule
        cronExpression: \"0 17 */2 * *\"
        timezone: UTC
";

    /// A package whose tasks have all that comes along.
    fn with_tasks() -> Value {
        let mut files = files();
        files[".paperclip.yaml"] = json!(format!("{SETTINGS}{TASKS}"));
        let task = |head: &str| json!(format!("---\n{head}\n---\nDo it."));
        files["tasks/launch/TASK.md"] = task("name: Launch\nassignee: ada");
        files["tasks/launch/plan.md"] = json!("First\r\nthen");
        files["tasks/after/TASK.md"] = task("name: After");
        files["tasks/daily/TASK.md"] = task("name: Daily\nassignee: ada");
        files["tasks/weekly/TASK.md"] = task(
            "name: Weekly\nschedule:\n  recurrence:\n    frequency: weekly\n  startsAt: 2026-01-01T08:30:00Z",
        );
        files
    }

    #[tokio::test]
    async fn tasks_come_with_all_they_have() {
        let server = Server::new(&[]).await;
        let sent = |target: Value| {
            json!({
                "source": { "type": "inline", "files": with_tasks() },
                "include": { "issues": true }, "target": target,
            })
        };
        let new = sent(json!({ "mode": "new_company" }));
        let (status, told) = server.sends_json("/preview", &new).await;
        assert_eq!((status, &told["errors"]), (200, &json!([])), "{told}");
        let (status, told) = server.sends_json("", &new).await;
        assert_eq!(status, 200, "{told}");
        assert_eq!(told["issues"].as_array().unwrap().len(), 2, "{told}");
        let routines = told["routines"].as_array().unwrap();
        let [daily, weekly] = &routines[..] else {
            panic!("{told}")
        };
        assert_eq!(
            (&daily["slug"], &daily["status"], &weekly["status"]),
            (&json!("daily"), &json!("active"), &json!("paused"))
        );
        let warnings = told["warnings"].to_string();
        for part in [
            "blocker daily was skipped",
            "for 1 tasks that were waiting",
            "weekly has no assignee",
        ] {
            assert!(warnings.contains(part), "{part}: {warnings}");
        }

        let store = &server.state.store;
        let company = Uuid::parse_str(told["companyId"].as_str().unwrap()).unwrap();
        let id = |of: &Value| Uuid::parse_str(of["id"].as_str().unwrap()).unwrap();
        let named = |slug: &str| {
            let all = told["issues"].as_array().unwrap();
            id(all.iter().find(|one| one["slug"] == slug).unwrap())
        };
        let launch = named("launch");
        let labels = store.list_labels(company).await.unwrap();
        let labels: Vec<_> = labels
            .iter()
            .map(|label| (label["name"].as_str(), label["color"].as_str()))
            .collect();
        assert_eq!(
            labels,
            [
                (Some("bug"), Some("#ff0000")),
                (Some("later"), Some("#6366f1"))
            ]
        );
        let plan = store.get_issue_document_by_key(launch, "plan").await;
        let plan = plan.unwrap().unwrap();
        assert_eq!(
            (&plan["title"], &plan["body"]),
            (&json!("The plan"), &json!("First\nthen"))
        );
        let monitor = store.task_monitor(launch).await.unwrap().unwrap();
        assert!(!monitor.is_scheduled && monitor.next_check_at.is_none());
        assert_eq!(monitor.what.notes.as_deref(), Some("Is it built"));
        let count = async |table: &str, of: Uuid| -> i64 {
            let sql = format!("SELECT COUNT(*) FROM {table} WHERE issue_id = ?");
            let count = sqlx::query_scalar(sqlx::AssertSqlSafe(sql)).bind(of.to_string());
            count.fetch_one(store.pool()).await.unwrap()
        };
        assert_eq!(count("issue_labels", launch).await, 2);
        assert_eq!(count("issue_work_products", launch).await, 1);
        // Nothing of it is news to whoever brought it in.
        assert_eq!(count("issue_inbox_archives", launch).await, 1);
        assert_eq!(count("issue_inbox_archives", named("after")).await, 1);
        let triggers = store.list_routine_triggers(id(daily)).await.unwrap();
        assert_eq!(triggers.len(), 2);
        for cron in ["0 9 * * *", "0 17 */2 * *"] {
            let trigger = triggers.iter().find(|one| one["cronExpression"] == cron);
            assert!(trigger.unwrap()["nextRunAt"].is_string(), "{triggers:?}");
        }
        let triggers = json!(store.list_routine_triggers(id(weekly)).await.unwrap());
        assert_eq!(triggers[0]["cronExpression"], "30 8 * * 4");

        // However many schedules there are, a version holds the whole of it.
        let revisions = store.list_routine_revisions(company, id(daily)).await;
        assert_eq!(revisions.unwrap().len(), 2);

        // Once more into the same company, whose labels stay as they are.
        sqlx::query("UPDATE labels SET color = '#00ff00' WHERE name = 'bug'")
            .execute(store.pool())
            .await
            .unwrap();
        let mut again = sent(json!({ "mode": "existing_company", "companyId": company }));
        again["pauseAutomations"] = json!(true);
        let (status, told) = server.sends_json("", &again).await;
        assert_eq!(status, 200, "{told}");
        assert_eq!(store.list_labels(company).await.unwrap().len(), 2);
        assert_eq!(told["routines"][0]["status"], "paused");
        let warnings = told["warnings"].to_string();
        assert!(
            warnings.contains("the color that they have here: bug"),
            "{warnings}"
        );

        // With rules that cannot be kept, nothing is written.
        let mut wrong = new.clone();
        let settings = wrong.pointer_mut("/source/files/.paperclip.yaml").unwrap();
        *settings = json!(
            settings
                .as_str()
                .unwrap()
                .replace("0 9 * * *", "0 9 31 2 *")
        );
        assert_eq!(server.sends_json("", &wrong).await.0, 422);
        assert_eq!(store.list_companies().await.unwrap().len(), 1);
    }

    const FILES: &str = "
  logoPath: images/logo.png
embeddedAssets:
  - assetId: 0190a000-0000-7000-8000-000000000001
    sha256: PICTURE
    contentType: image/png
tasks:
  launch:
    comments:
      - body: See this
    attachments:
      - sha256: NOTES
        contentType: text/plain
        originalFilename: notes.txt
        commentIndex: 0
      - sha256: NOTES
        contentType: text/plain
        originalFilename: again.txt
      - sha256: PAGE
        contentType: \"image/x,text/html\"
        originalFilename: shot.png
    workProducts:
      - type: artifact
        provider: paperclip
        title: Notes
        metadata: {\"originalFilename\": \"again.txt\", \"byteSize\": 5}
";

    #[tokio::test]
    async fn files_and_pictures_come_along() {
        let server = Server::new(&[]).await;
        let hash = |bytes: &str| hex(&Sha256::digest(bytes));
        let (picture, notes, page) = (hash("picture"), hash("notes"), hash("<script>"));
        let more = FILES.replace("PICTURE", &picture).replace("NOTES", &notes);
        let more = more.replace("PAGE", &page);
        let old = "/api/assets/0190a000-0000-7000-8000-000000000001/content";
        let mut files = files();
        // What stands last there is the company.
        files[".paperclip.yaml"] = json!(format!("{}{more}", SETTINGS.trim_end()));
        files["images/logo.png"] =
            json!({ "encoding": "base64", "data": "bG9nbw==", "contentType": "image/png" });
        files[format!("blobs/{picture}")] = json!("picture");
        files[format!("blobs/{notes}")] = json!("notes");
        files[format!("blobs/{page}")] = json!("<script>");
        files["tasks/launch/TASK.md"] = json!(format!("---\nname: Launch\n---\n![x]({old})"));
        let mut sent = json!({
            "source": { "type": "inline", "files": files },
            "include": { "issues": true }, "target": { "mode": "new_company" },
        });
        let (status, told) = server.sends_json("", &sent).await;
        assert_eq!(status, 200, "{told}");
        let store = &server.state.store;
        let id = |of: &Value| Uuid::parse_str(of.as_str().unwrap()).unwrap();
        let company = id(&told["companyId"]);
        let logo = store.company_logo(company).await.unwrap().unwrap();
        assert!(logo.is_logo());
        let task = id(&told["issues"][0]["id"]);
        let words = store.get_issue(task).await.unwrap().description.unwrap();
        let begin = "![x](/api/assets/";
        assert!(words.starts_with(begin) && !words.contains(old), "{words}");
        let shown = Uuid::parse_str(&words[begin.len()..][..36]).unwrap();
        let shown = store.asset(shown).await.unwrap().unwrap();
        assert_eq!(shown.sha256, picture);
        let attached = store.task_files(task).await.unwrap();
        assert_eq!(attached.len(), 3);
        let named = |name: &str| {
            let mut all = attached.iter();
            all.find(|one| one.file.original_filename.as_deref() == Some(name))
                .unwrap()
        };
        let comments = store.list_comments(task).await.unwrap();
        assert_eq!(
            named("notes.txt").comment.as_deref(),
            comments[0]["id"].as_str()
        );
        assert_eq!(named("again.txt").comment, None);
        // What is no type of a file is none here, or a browser would run it.
        let page = &named("shot.png").file.content_type;
        assert_eq!(page, "application/octet-stream");
        let product: String =
            sqlx::query_scalar("SELECT external_id FROM issue_work_products WHERE issue_id = ?")
                .bind(task.to_string())
                .fetch_one(store.pool())
                .await
                .unwrap();
        assert_eq!(product, named("again.txt").id.to_string());

        // A company that is there keeps its logo.
        let new = sent["target"].take();
        sent["target"] = json!({ "mode": "existing_company", "companyId": company });
        let (status, told) = server.sends_json("", &sent).await;
        assert_eq!(status, 200, "{told}");
        let still = store.company_logo(company).await.unwrap().unwrap();
        assert_eq!(still.id, logo.id);
        sent["target"] = new;

        // One that is not what its name says stops all of it.
        sent["source"]["files"][format!("blobs/{notes}")] = json!("nodes");
        let (status, told) = server.sends_json("", &sent).await;
        assert_eq!(status, 422, "{told}");
        assert_eq!(store.list_companies().await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn agents_come_with_their_skills() {
        let server = Server::new(&[]).await;
        let mut files = files();
        files["agents/ada/AGENTS.md"] = json!(
            "---\nname: Ada\nskills:\n  - fly\n  - paperclipai/paperclip/paperclip\n  - gone\n---\nBe kind."
        );
        files["skills/fly/SKILL.md"] =
            json!("---\nname: Fly\ndescription: How to fly\ncategories:\n  - Air\n---\nFlap.");
        files["skills/fly/scripts/flap.sh"] = json!("flap");
        let sent = |target: Value, how: &str| {
            json!({
                "source": { "type": "inline", "files": files }, "target": target,
                "collisionStrategy": how,
            })
        };
        let new = sent(json!({ "mode": "new_company" }), "rename");
        let (status, told) = server.sends_json("/preview", &new).await;
        assert_eq!((status, &told["errors"]), (200, &json!([])), "{told}");
        let missing = "references skill gone, but";
        assert_eq!(
            told["warnings"].to_string().matches("references").count(),
            1
        );
        assert!(told["warnings"].to_string().contains(missing), "{told}");
        let (status, told) = server.sends_json("", &new).await;
        assert_eq!(status, 200, "{told}");
        let store = &server.state.store;
        let company = Uuid::parse_str(told["companyId"].as_str().unwrap()).unwrap();
        let key = format!("company/{company}/fly");
        assert_eq!(
            (&told["skills"][0]["action"], &told["skills"][0]["key"]),
            (&json!("created"), &json!(key))
        );
        let agents = store.list_agents(company).await.unwrap();
        let ada = agents.iter().find(|agent| agent.name == "Ada").unwrap();
        assert_eq!(
            ada.adapter_config["paperclipSkillSync"]["desiredSkills"],
            json!([key, "paperclipai/paperclip/paperclip", "gone"])
        );
        let skill = store.get_company_skill_by_key(company, &key).await;
        let skill = skill.unwrap().unwrap();
        assert_eq!(
            (&skill["name"], &skill["categories"], &skill["sourceType"]),
            (&json!("Fly"), &json!(["Air"]), &json!("managed"))
        );
        let id = |of: &Value| Uuid::parse_str(of.as_str().unwrap()).unwrap();
        let version = store
            .get_skill_version(company, id(&skill["id"]), id(&skill["currentVersionId"]))
            .await
            .unwrap();
        assert_eq!(
            version["fileInventory"][1],
            json!({ "path": "scripts/flap.sh", "kind": "script", "content": "flap" })
        );

        // The company has it now.
        let there = json!({ "mode": "existing_company", "companyId": company });
        for (how, action, slug) in [("skip", "skipped", "fly"), ("rename", "renamed", "fly-2")] {
            let (status, told) = server.sends_json("", &sent(there.clone(), how)).await;
            assert_eq!(status, 200, "{told}");
            assert_eq!(
                (&told["skills"][0]["action"], &told["skills"][0]["slug"]),
                (&json!(action), &json!(slug))
            );
        }
        // Its rules count here as well.
        let rules = json!({ "defaultEffect": "deny", "schemaVersion": 1, "rules": [] });
        store
            .replace_skill_policy(company, 0, &rules)
            .await
            .unwrap();
        let (status, told) = server.sends_json("", &sent(there, "rename")).await;
        assert_eq!((status, &told["skills"]), (200, &json!([])), "{told}");
        assert!(
            told["warnings"]
                .to_string()
                .contains("rules of the company do not let you")
        );
        // Two of the package, besides those of Paperclip.
        let all = store
            .list_company_skills(company, Some("fly"))
            .await
            .unwrap();
        assert_eq!(all.len(), 2);
    }

    #[tokio::test]
    async fn a_zip_file_becomes_a_company() {
        let server = Server::new(&[]).await;
        let meta = br#"{"target":{"mode":"new_company"},"pauseAutomations":true}"#;
        let zip = zipped();
        let (kind, body) = form(&[("package", &zip), ("meta", meta)]);
        let (status, told) = server.sends("/preview", &kind, body.clone()).await;
        assert_eq!(status, 200, "{told}");
        assert_eq!(told["errors"], json!([]));
        assert_eq!(told["plan"]["companyAction"], "create");
        assert_eq!(
            (&told["targetCompanyId"], &told["targetCompanyName"]),
            (&json!(null), &json!("Moon"))
        );
        let store = &server.state.store;
        assert!(store.list_companies().await.unwrap().is_empty());

        let (status, told) = server.sends("", &kind, body.clone()).await;
        assert_eq!(status, 200, "{told}");
        let made = &told["company"];
        assert_eq!(
            (&made["name"], &made["action"]),
            (&json!("Moon"), &json!("created"))
        );
        assert_eq!(told["agents"][0]["slug"], "ada");
        let company = Uuid::parse_str(made["id"].as_str().unwrap()).unwrap();
        let found = store.get_company(company).await.unwrap();
        assert_eq!(found.description.as_deref(), Some("Up"));
        assert!(found.require_board_approval_for_new_agents);
        let agents = store.list_agents(company).await.unwrap();
        assert_eq!(agents.len(), 2);
        for agent in &agents {
            // Whoever makes the company lets them in, but they do nothing yet.
            assert_eq!(agent.status, AgentStatus::Paused);
            let entry = agent.adapter_config["instructionsFilePath"]
                .as_str()
                .unwrap();
            assert!(std::path::Path::new(entry).starts_with(&server.home));
            assert!(std::path::Path::new(entry).is_file());
        }

        // Another one gets a number, and a request does not have to wait.
        let query = "?async=1&meta=%7B%22target%22%3A%7B%22mode%22%3A%22new_company%22%7D%7D";
        let (status, told) = server.sends(query, "application/zip", zip).await;
        assert_eq!(status, 202, "{told}");
        let job = told["job"]["id"].as_str().unwrap().to_owned();
        let told = server.ended(&format!("/jobs/{job}")).await;
        assert_eq!(told["job"]["status"], "succeeded", "{told}");
        assert_eq!(told["job"]["importResult"]["company"]["name"], "Moon (2)");
        assert_eq!(server.sends("/jobs/other", "", "").await.0, 404);
    }

    #[tokio::test]
    async fn only_what_was_chosen_comes_into_a_company() {
        let server = Server::new(&[]).await;
        let store = &server.state.store;
        let company = store.create_company("Acme", "ACM").await.unwrap();
        let mut body = json!({
            "source": { "type": "inline", "files": files() },
            "target": { "mode": "existing_company", "companyId": company.id },
            "selectedFiles": [".paperclip.yaml", "agents/ada/AGENTS.md"],
        });
        let (status, told) = server.sends_json("", &body).await;
        assert_eq!(status, 200, "{told}");
        assert_eq!(told["company"]["action"], "unchanged");
        let agents = store.list_agents(company.id).await.unwrap();
        assert_eq!(agents.len(), 1);
        assert_eq!(store.get_company(company.id).await.unwrap().name, "Acme");
        body["collisionStrategy"] = json!("replace");
        assert_eq!(server.sends_json("", &body).await.0, 422);
        body["target"] = json!({ "mode": "new_company", "newCompanyName": "Acme" });
        let (status, told) = server.sends_json("", &body).await;
        assert_eq!(
            (status, &told["company"]["name"]),
            (200, &json!("Acme")),
            "{told}"
        );
        // An import that is wrong leaves no company.
        body["adapterOverrides"] = json!({ "ada": { "adapterType": "process" } });
        let (status, told) = server.sends_json("", &body).await;
        assert_eq!(status, 422);
        assert_eq!(told["errors"].as_array().unwrap().len(), 1, "{told}");
        assert_eq!(store.list_companies().await.unwrap().len(), 2);
    }

    #[tokio::test]
    async fn not_everybody_may_do_it() {
        let server = Server::new(&[]).await;
        let company = server
            .state
            .store
            .create_company("Acme", "ACM")
            .await
            .unwrap();
        let someone = Actor::Board {
            user_id: Uuid::new_v4(),
            source: BoardSource::Session,
            company_scope: None,
            instance_admin: false,
            memberships: vec![],
            read_only_companies: vec![],
            read_only: false,
            restricted_key: false,
        };
        for target in [
            json!({ "mode": "new_company" }),
            json!({ "mode": "existing_company", "companyId": company.id }),
        ] {
            let mut body = json!({ "target": target });
            for applies in [false, true] {
                let asked = target_of(&server.state, &someone, &mut body, applies).await;
                assert!(matches!(asked.err().unwrap().status().as_u16(), 403 | 404));
            }
        }
        let closed = Server::new(&[("PAPERCLIP_CLOUD_TENANT_SERVER_TOKEN", "x")]).await;
        let (status, told) = closed.sends_json("/preview", &json!({})).await;
        assert_eq!((status, &told["code"]), (403, &json!("cloud_managed")));
    }

    #[tokio::test]
    async fn who_only_reads_uploads_nothing() {
        let server = Server::new(&[]).await;
        let store = &server.state.store;
        let company = store.create_company("Acme", "ACM").await.unwrap().id;
        let other = store.create_company("Other", "OTH").await.unwrap().id;
        let person = |of: &[Uuid], reads: &[Uuid], scope: Option<Uuid>| Actor::Board {
            user_id: Uuid::new_v4(),
            source: BoardSource::Session,
            company_scope: scope,
            instance_admin: false,
            memberships: of.to_vec(),
            read_only_companies: reads.to_vec(),
            read_only: false,
            restricted_key: false,
        };
        let agent = Actor::Agent {
            agent_id: Uuid::new_v4(),
            company_id: company,
            responsible_user_id: String::new(),
            run_id: None,
            relayed_human_user_id: None,
        };
        let outsider = person(&[], &[], None);
        let viewer = person(&[company], &[company], None);
        for actor in [&outsider, &viewer, &agent, &Actor::None] {
            assert!(may_import(&server.state, actor).is_err());
        }
        let member = person(&[company], &[], None);
        may_import(&server.state, &member).unwrap();
        let into = async |actor: &Actor, company: Uuid, applies: bool| {
            let target = json!({ "mode": "existing_company", "companyId": company });
            let mut body = json!({ "target": target });
            let target = target_of(&server.state, actor, &mut body, applies).await;
            target.map_or_else(|err| err.status().as_u16(), |_| 200)
        };
        // Somebody who may not make agents can only look.
        assert_eq!(into(&member, company, false).await, 200);
        assert_eq!(into(&member, company, true).await, 403);
        assert_ne!(into(&member, other, false).await, 200);
        let narrow = person(&[company, other], &[], Some(company));
        assert_ne!(into(&narrow, other, false).await, 200);
        assert_eq!(into(&agent, company, false).await, 403);
    }

    #[tokio::test]
    async fn all_of_a_company_comes_or_nothing() {
        let server = Server::new(&[]).await;
        let store = &server.state.store;
        let mut files = files();
        files["projects/base/PROJECT.md"] = json!("---\nname: Base\n---\nBuild it.");
        files["tasks/fly/TASK.md"] =
            json!("---\nname: Fly\nassignee: ada\nproject: base\n---\nGo.");
        let key = "    inputs:\n      env:\n        API_KEY:\n          kind: secret\n          \
                   requirement: required\n";
        files[".paperclip.yaml"] = json!(SETTINGS.replace("  bob:\n", &format!("{key}  bob:\n")));
        let mut body = json!({
            "source": { "type": "inline", "files": files },
            "target": { "mode": "new_company" },
            "include": { "company": true, "agents": true, "projects": true, "issues": true },
        });
        let (status, told) = server.sends_json("", &body).await;
        assert_eq!(status, 422, "{told}");
        assert!(store.list_companies().await.unwrap().is_empty());
        body["secretValues"] = json!({ "agent:ada:API_KEY": "hush" });
        // The database does not take it.
        let renames = async |from: &str, to: &str| {
            let sql = format!("ALTER TABLE {from} RENAME TO {to}");
            let done = sqlx::query(sqlx::AssertSqlSafe(sql))
                .execute(store.pool())
                .await;
            done.unwrap();
        };
        renames("principal_permission_grants", "gone").await;
        let (status, told) = server.sends_json("", &body).await;
        assert_eq!(
            (status, &told["error"]),
            (500, &json!("internal server error"))
        );
        let (_, told) = server.sends_json("?async=1", &body).await;
        let path = format!("/jobs/{}", told["job"]["id"].as_str().unwrap());
        let told = server.ended(&path).await;
        assert_eq!(told["error"], "internal server error");
        assert!(store.list_companies().await.unwrap().is_empty());
        assert_eq!(files_in(&server.home.join("companies")), 0);
        renames("gone", "principal_permission_grants").await;
        let (status, told) = server.sends_json("", &body).await;
        assert_eq!(status, 200, "{told}");
        let company = Uuid::parse_str(told["companyId"].as_str().unwrap()).unwrap();
        let tasks = store.list_issues(company, None, None).await.unwrap();
        assert_eq!(tasks.len(), 1);
        assert!(tasks[0].project_id.is_some() && tasks[0].assignee_agent_id.is_some());
    }

    #[test]
    fn an_answer_has_an_end() {
        let told = |description: String, files: &str| {
            json!({
                "manifest": { "issues": [{ "slug": "a", "description": description }] },
                "files": { "a": files },
                "warnings": [],
            })
        };
        let reads = |told: Value, most: usize| -> Value {
            serde_json::from_slice(&shortened(told, most).unwrap()).unwrap()
        };
        let small = told("x".to_owned(), "y");
        assert_eq!(reads(small.clone(), 10_000), small);
        let long = "é".repeat(LONGEST_SHOWN);
        for large in [
            told(long.clone(), "y"),
            // Such signs are six times as long in JSON.
            told("x".to_owned(), &"\u{1}".repeat(1000)),
        ] {
            let shown = reads(large, 3500);
            assert_eq!(shown["files"], json!({ "a": "" }));
            assert_eq!(shown["warnings"].as_array().unwrap().len(), 1);
            let text = shown["manifest"]["issues"][0]["description"].as_str();
            assert!(text.unwrap().len() <= LONGEST_SHOWN + '…'.len_utf8());
        }
        let many = vec![json!("x".repeat(LONGEST_SHOWN)); 3];
        let many = json!({ "manifest": many, "files": {}, "warnings": [] });
        assert_eq!(shortened(many, 3500).unwrap_err().status().as_u16(), 413);
    }

    #[tokio::test]
    async fn an_answer_takes_room_until_it_is_read() {
        let server = Server::new(&[]).await;
        // It takes more than one part.
        let mut files = files();
        files["notes.md"] = json!("x".repeat(4 * AT_A_TIME));
        let body = json!({
            "source": { "type": "inline", "files": files },
            "target": { "mode": "new_company" },
        });
        let actor = Actor::Board {
            user_id: Uuid::nil(),
            source: BoardSource::LocalImplicit,
            company_scope: None,
            instance_admin: true,
            memberships: vec![],
            read_only_companies: vec![],
            read_only: false,
            restricted_key: false,
        };
        let imports = &server.state.imports;
        let target = Target::New {
            id: Uuid::new_v4(),
            name: None,
        };
        let shows = async || {
            let room = imports.room().unwrap();
            show(&server.state, &actor, &target, body.clone(), room).await
        };
        let mut open = Vec::new();
        while let Ok(answer) = shows().await {
            open.push(answer);
        }
        assert_eq!(open.len(), 8);
        let last = open.pop().unwrap();
        let told = to_bytes(last.into_body(), usize::MAX).await.unwrap();
        let told: Value = serde_json::from_slice(&told).unwrap();
        assert_eq!(told["targetCompanyName"], "Moon");
        // It is given back a moment after the last part was read.
        for _ in 0..500 {
            if shows().await.is_ok() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("the room does not come back");
    }

    #[tokio::test]
    async fn what_cannot_be_read_is_refused() {
        let server = Server::new(&[("PAPERCLIP_IMPORT_ZIP_MAX_BYTES", "2000")]).await;
        for kind in ["application/json", "application/zip"] {
            assert_eq!(server.sends("", kind, "").await.0, 400);
            assert_eq!(server.sends("", kind, "{").await.0, 400);
        }
        let large = vec![b'x'; 3000];
        assert_eq!(
            server.sends("", "application/zip", large.clone()).await.0,
            422
        );
        let whole = zipped();
        let wrong: [&[(&str, &[u8])]; 5] = [
            &[("package", &large)],
            &[("meta", b"{}")],
            &[("package", &whole), ("package", &whole)],
            &[("package", &whole), ("other", b"")],
            &[("package", &whole), ("meta", b"[]")],
        ];
        for parts in wrong {
            let (kind, body) = form(parts);
            let (status, told) = server.sends("", &kind, body).await;
            assert!([400, 422].contains(&status), "{told}");
        }
        // Little in a text may be much in memory.
        let many = format!("[{}0]", r#"{"a":1},"#.repeat(MOST_MEMORY / PER_OBJECT));
        assert_eq!(
            server.sends("", "application/json", many.clone()).await.0,
            413
        );
        // Also in a file of the package, where it is one text at first.
        let wide = Server::new(&[]).await;
        let bomb = zip(&[("manifest.json", many.as_bytes())]);
        let query = "/preview?meta=%7B%22target%22%3A%7B%22mode%22%3A%22new_company%22%7D%7D";
        assert_eq!(wide.sends(query, "application/zip", bomb).await.0, 413);
        let body = json!({
            "source": { "type": "inline", "files": { "manifest.json": many } },
            "target": { "mode": "new_company" },
        });
        assert_eq!(wide.sends_json("/preview", &body).await.0, 413);
        assert_eq!(
            memory_of(br#"{"a":"{[,\",{","b":[1,2]}"#),
            PER_OBJECT + 3 * PER_VALUE
        );
        // All that was read made room again.
        assert_eq!(server.sends("", "application/json", "{}").await.0, 422);
    }

    #[tokio::test]
    async fn no_agent_comes_with_an_adapter_that_is_switched_off() {
        let server = Server::new(&[]).await;
        let store = &server.state.store;
        store
            .switch_adapter("claude_local", true, "admin")
            .await
            .unwrap();
        let mut sent = json!({
            "source": { "type": "inline", "files": files() },
            "target": { "mode": "new_company" },
        });
        let (_, told) = server.sends_json("/preview", &sent).await;
        let errors = told["errors"].as_array().unwrap();
        assert_eq!(errors.len(), 2, "{told}");
        let (status, told) = server.sends_json("", &sent).await;
        assert_ne!(status, 200, "{told}");
        // With another one they can come.
        let other = json!({ "adapterType": "codex_local" });
        sent["adapterOverrides"] = json!({ "ada": other, "bob": other });
        let (status, told) = server.sends_json("/preview", &sent).await;
        assert_eq!((status, &told["errors"]), (200, &json!([])), "{told}");
    }
}
