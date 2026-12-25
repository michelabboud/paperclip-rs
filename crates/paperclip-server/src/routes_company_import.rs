//! Bringing in a company that comes as a package, also as a new one (P80).
//! Mirrors `/companies/import`, `/companies/import/preview` and
//! `/companies/import/jobs/:jobId` of TS `routes/companies.ts`.
//!
//! A package comes as JSON with its files, or as one zip file: as the field
//! `package` of a form with `meta` beside it, or as the body with `?meta=`.

use std::sync::Arc;
use std::time::Duration;

use axum::Json;
use axum::body::to_bytes;
use axum::extract::multipart::{Field, Multipart, MultipartError};
use axum::extract::{DefaultBodyLimit, FromRequest, Path, Query, Request, State};
use axum::http::StatusCode;
use axum::http::header::CONTENT_TYPE;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::sync::OwnedSemaphorePermit;
use uuid::Uuid;

use crate::AppState;
use crate::auth::Actor;
use crate::config::{COMPANY_IMPORT_HIDDEN, Config};
use crate::error::ApiError;
use crate::routes_issues::board_user_id;
use crate::routes_portability::{Target, bring_in, preview_of, refused, target_of};
use crate::services::agent_files::{blocking, to_the_end};
use crate::services::import_transfers;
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

/// What somebody sent, with the room it takes.
pub(crate) struct Sent {
    pub body: Value,
    pub signature: String,
    pub room: OwnedSemaphorePermit,
    /// When it came in parts. Whoever has this holds it for the import.
    pub transfer: Option<Uuid>,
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

/// Read a package. The caller was let in before, so that nobody else can have
/// the server read much.
async fn receive(
    state: &AppState,
    meta: Option<String>,
    request: Request,
) -> Result<Sent, ApiError> {
    let room = state.imports.room()?;
    let kind = request.headers().get(CONTENT_TYPE);
    let kind = kind.and_then(|kind| kind.to_str().ok()).unwrap_or_default();
    let kind = kind.to_ascii_lowercase();
    let most = state.config.import_zip_max_bytes;
    let is_zip = ["application/zip", "application/x-zip-compressed"];
    let reads = async {
        if kind.contains("multipart/form-data") {
            let form = Multipart::from_request(request, &()).await;
            let form = form.map_err(|_| ApiError::bad_request("The upload is not a form"))?;
            let (zip, meta) = read_form(form, most).await?;
            return Ok((zip, Some(meta)));
        }
        if is_zip.iter().any(|zip| kind.contains(zip)) {
            let zip = to_bytes(request.into_body(), most).await;
            let zip = zip.map_err(|_| too_large(most))?;
            return Ok((zip.into(), Some(meta)));
        }
        let sent = to_bytes(request.into_body(), LARGEST_JSON).await;
        let sent = sent.map_err(|_| {
            ApiError::PayloadTooLarge(
                "The package is too large to be sent as JSON. Send it as a zip file.".to_owned(),
            )
        })?;
        Ok((sent.into(), None))
    };
    let read = tokio::time::timeout(LONGEST_UPLOAD, reads).await;
    let slow = |_| ApiError::bad_request("The upload took too long");
    let (bytes, meta): (Vec<u8>, _) = read.map_err(slow)??;
    // It takes a while when much is in it.
    let opens = move || {
        let mut signature = Sha256::new();
        signature.update(&bytes);
        let body = match meta {
            None => read_json(&bytes)?,
            Some(meta) => {
                let meta = meta.unwrap_or_default();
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
    while let Some(field) = form.next_field().await.map_err(cut)? {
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
    while let Some(part) = field.chunk().await.map_err(cut)? {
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
) -> Result<Json<Value>, ApiError> {
    require_open(&state.config)?;
    actor.require_board()?;
    let mut sent = receive(&state, asked.meta, request).await?;
    let target = target_of(&state, &actor, &mut sent.body, false).await?;
    let told = preview_of(&state, &actor, &target, &mut sent.body).await?;
    Ok(Json(told))
}

async fn import(
    State(state): State<AppState>,
    actor: Actor,
    Query(asked): Query<Asked>,
    request: Request,
) -> Result<Response, ApiError> {
    require_open(&state.config)?;
    actor.require_board()?;
    let is_later = asked.is_later();
    let mut sent = receive(&state, asked.meta, request).await?;
    let target = target_of(&state, &actor, &mut sent.body, true).await?;
    go_on(state, actor, target, sent, is_later).await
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
        return match to_the_end(bring_in_all(state, actor, target, sent)).await? {
            Ok(told) => Ok(Json(told).into_response()),
            Err(errors) => Ok(refused(&errors).into_response()),
        };
    }
    let begun = state.imports.begin(&board_user_id(&actor), &sent.signature);
    let (id, told) = match begun {
        Ok(begun) => begun,
        Err(told) => {
            if let Some(transfer) = sent.transfer {
                let why = "another import of the same person was running";
                state.store.release_import_transfer(transfer, why).await?;
            }
            return Ok((StatusCode::CONFLICT, Json(told)).into_response());
        }
    };
    let jobs = Arc::clone(&state.imports);
    tokio::spawn(async move {
        let ended = match bring_in_all(state, actor, target, sent).await {
            Ok(Ok(told)) => Ok(told),
            Ok(Err(errors)) => Err(errors.join("; ")),
            Err(err) => Err(told_why(&err)),
        };
        jobs.end(&id, ended);
    });
    Ok((StatusCode::ACCEPTED, Json(told)).into_response())
}

/// Why something did not work, as whoever asked for it may know it.
pub(crate) fn told_why(err: &ApiError) -> String {
    if err.status().is_server_error() {
        tracing::error!(%err, "an import did not work");
        return "Something went wrong on the server".to_owned();
    }
    err.to_string()
}

/// The room is free again when it is done, and so is the upload.
async fn bring_in_all(
    state: AppState,
    actor: Actor,
    target: Target,
    sent: Sent,
) -> Result<Result<Value, Vec<String>>, ApiError> {
    let transfer = sent.transfer;
    let with = state.clone();
    let brings = async move {
        let Sent {
            mut body,
            room: _room,
            ..
        } = sent;
        bring_in(&with, &actor, target, &mut body, transfer).await
    };
    let ended = to_the_end(brings).await;
    if let Some(transfer) = transfer {
        let why = match &ended {
            Ok(Ok(_)) => None,
            Ok(Err(errors)) => Some(errors.join("; ")),
            Err(err) => Some(told_why(err)),
        };
        import_transfers::settle(&state, transfer, why.as_deref()).await;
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
mod tests {
    use std::net::SocketAddr;

    use axum::body::Body;
    use axum::extract::ConnectInfo;
    use axum::http::Request;
    use tower::ServiceExt;

    use super::*;
    use crate::auth::BoardSource;
    use crate::services::package_zip::tests::zip;

    const SETTINGS: &str = "schemaVersion: 7\nagents:\n  ada:\n    adapter:\n      \
                            type: claude_local\n  bob:\n    adapter:\n      type: claude_local\n\
                            company:\n  requireBoardApprovalForNewAgents: true\n";

    struct Server {
        home: std::path::PathBuf,
        state: AppState,
    }

    impl Server {
        async fn new(set: &[(&str, &str)]) -> Self {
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
            let request = Request::builder()
                .method(method)
                .header("host", "localhost");
            let request = request.uri(format!("/api/companies/import{path}"));
            let request = request.header(CONTENT_TYPE, kind).body(body.into());
            let mut request = request.unwrap();
            let peer = SocketAddr::from(([127, 0, 0, 1], 49152));
            request.extensions_mut().insert(ConnectInfo(peer));
            let router = routes().with_state(self.state.clone());
            let answer = router.oneshot(request).await.unwrap();
            let status = answer.status().as_u16();
            let told = to_bytes(answer.into_body(), usize::MAX).await.unwrap();
            (status, serde_json::from_slice(&told).unwrap_or_default())
        }

        async fn sends_json(&self, path: &str, body: &Value) -> (u16, Value) {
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

    fn zipped() -> Vec<u8> {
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
            assert_eq!(agent.pause_reason.as_deref(), Some("import"));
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
        let path = format!("/jobs/{job}");
        let mut told = Value::Null;
        for _ in 0..500 {
            told = server.sends(&path, "", "").await.1;
            if told["job"]["status"] != "running" {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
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
        let zip = zipped();
        let wrong: [&[(&str, &[u8])]; 5] = [
            &[("package", &large)],
            &[("meta", b"{}")],
            &[("package", &zip), ("package", &zip)],
            &[("package", &zip), ("other", b"")],
            &[("package", &zip), ("meta", b"[]")],
        ];
        for parts in wrong {
            let (kind, body) = form(parts);
            let (status, told) = server.sends("", &kind, body).await;
            assert!([400, 422].contains(&status), "{told}");
        }
        // Little in a text may be much in memory.
        let many = format!("[{}0]", r#"{"a":1},"#.repeat(MOST_MEMORY / PER_OBJECT));
        assert_eq!(server.sends("", "application/json", many).await.0, 413);
        assert_eq!(
            memory_of(br#"{"a":"{[,\",{","b":[1,2]}"#),
            PER_OBJECT + 3 * PER_VALUE
        );
        // All that was read made room again.
        assert_eq!(server.sends("", "application/json", "{}").await.0, 422);
    }
}
