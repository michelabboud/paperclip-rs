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

use crate::AppState;
use crate::auth::Actor;
use crate::config::{COMPANY_IMPORT_HIDDEN, Config};
use crate::error::ApiError;
use crate::routes_issues::board_user_id;
use crate::routes_portability::{Target, bring_in, preview_of, refused, target_of};
use crate::services::agent_files::{blocking, to_the_end};
use crate::services::package_zip::{Limits, unpack};

/// Of a package that is sent as JSON, as in TS.
const LARGEST_JSON: usize = 64 * 1024 * 1024;
/// Of what is said beside a zip file.
const LARGEST_META: usize = 10 * 1024 * 1024;
/// Of one file in a zip file.
const LARGEST_FILE: usize = 512 * 1024 * 1024;
/// How many times as much may come out of a zip file as may be sent.
const GROWS: usize = 4;
/// Somebody who sends nothing any more must not keep others from it.
const LONGEST_UPLOAD: Duration = Duration::from_secs(15 * 60);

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
struct Sent {
    body: Value,
    signature: String,
    room: OwnedSemaphorePermit,
}

fn hex(digest: &[u8]) -> String {
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

#[derive(Deserialize)]
struct Asked {
    #[serde(rename = "async")]
    later: Option<String>,
    meta: Option<String>,
}

/// Read a package. The caller was let in before, so that nobody else can have
/// the server read much.
async fn receive(state: &AppState, meta: Option<String>, request: Request) -> Result<Sent, ApiError> {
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
            None => serde_json::from_slice(&bytes)
                .map_err(|_| ApiError::bad_request("The request is not valid JSON"))?,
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
    })
}

fn too_large(most: usize) -> ApiError {
    let most = most / (1024 * 1024);
    ApiError::validation(format!(
        "Import package exceeds the {most} MB upload limit"
    ))
}

async fn read_form(mut form: Multipart, most: usize) -> Result<(Vec<u8>, Option<String>), ApiError> {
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
fn said_beside(meta: &str) -> Result<Value, ApiError> {
    if meta.trim().is_empty() {
        return Ok(json!({}));
    }
    let meta: Value = serde_json::from_str(meta)
        .map_err(|_| ApiError::bad_request("Import package metadata was not valid JSON."))?;
    if !meta.is_object() {
        return Err(ApiError::bad_request(
            "Import package metadata must be a JSON object.",
        ));
    }
    Ok(meta)
}

fn with_zip(mut body: Value, zip: &[u8], most: usize) -> Result<Value, ApiError> {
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
    let told = preview_of(&state, &actor, &target, &sent.body).await?;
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
    let mut sent = receive(&state, asked.meta, request).await?;
    let target = target_of(&state, &actor, &mut sent.body, true).await?;
    if asked.later.as_deref() != Some("1") {
        return to_the_end(bring_in_all(state, actor, target, sent))
            .await?
            .map_or_else(
                |errors| Ok(refused(&errors).into_response()),
                |told| Ok(Json(told).into_response()),
            );
    }
    let begun = state
        .imports
        .begin(&board_user_id(&actor), &sent.signature);
    let (id, told) = match begun {
        Ok(begun) => begun,
        Err(told) => return Ok((StatusCode::CONFLICT, Json(told)).into_response()),
    };
    let jobs = Arc::clone(&state.imports);
    tokio::spawn(async move {
        let ended = match to_the_end(bring_in_all(state, actor, target, sent)).await {
            Ok(Ok(told)) => Ok(told),
            Ok(Err(errors)) => Err(errors.join("; ")),
            Err(err) => Err(err.to_string()),
        };
        jobs.end(&id, ended);
    });
    Ok((StatusCode::ACCEPTED, Json(told)).into_response())
}

/// The room is free again when it is done.
async fn bring_in_all(
    state: AppState,
    actor: Actor,
    target: Target,
    sent: Sent,
) -> Result<Result<Value, Vec<String>>, ApiError> {
    let Sent {
        body, room: _room, ..
    } = sent;
    bring_in(&state, &actor, target, &body).await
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
