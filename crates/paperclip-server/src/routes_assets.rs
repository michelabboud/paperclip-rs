//! Uploaded files, and how a company shows itself: its name and its logo
//! (W2-06, P27; TS `routes/assets.ts`, `services/asset-content-access.ts`,
//! `routes/companies.ts`). Plan: `docs/plans/parity/w2-06-assets-and-logos.md`.

use std::collections::{BTreeSet, HashMap};

use axum::Json;
use axum::body::Body;
use axum::extract::multipart::{Multipart, MultipartError, MultipartRejection};
use axum::extract::{DefaultBodyLimit, Path, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, patch, post};
use paperclip_db::assets::{Asset, Branding, Doer, NO_LOGO};
use paperclip_db::fmt_time;
use paperclip_domain::{AgentRole, Company, new_id, now};
use serde_json::{Value, json};
use tokio_util::io::ReaderStream;
use uuid::Uuid;

use crate::AppState;
use crate::auth::{Actor, BoardSource};
use crate::error::ApiError;
use crate::routes_attachments::is_for_reader;
use crate::routes_cases::{assert_case_read_trusted_for_loaded, load_case};
use crate::routes_core::path_uuid;
use crate::routes_issues::board_user_id;
use crate::services::agent_files::{blocking, to_the_end};
use crate::services::authorization::{issue_creator, require_read_scope};
use crate::services::storage::{PROVIDER, Storage, namespace};
use crate::services::{file_types, svg};

/// What a form has besides its file.
const FORM: usize = 1024 * 1024;
const MOST_NAMESPACE: usize = 120;
const MOST_NAME: usize = 255;
/// Below `assets`, as the database knows it.
pub(crate) const LOGOS: &str = "companies";
const NO_SVG: &str = "SVG could not be sanitized: it is no SVG, or has more than 1 MB";
pub(crate) const LOGO_TYPES: [&str; 6] = [
    "image/png",
    "image/jpeg",
    "image/jpg",
    "image/webp",
    "image/gif",
    file_types::SVG,
];
const NAMESPACE_RULE: &str = "Invalid image metadata: \"namespace\" must be 1-120 characters of \
                              letters, numbers, or / _ - . : @ |, and cannot contain \".\" or \
                              \"..\" path segments";

type Answer = Result<Json<Value>, ApiError>;

/// `most` is how large a file may be.
pub fn routes(most: u64) -> axum::Router<AppState> {
    axum::Router::new()
        .route("/api/companies/{cid}/assets/images", post(upload_file))
        .route("/api/companies/{cid}/logo", post(upload_logo))
        .layer(DefaultBodyLimit::max(upload_limit(most)))
        .route("/api/companies/{cid}/branding", patch(rebrand))
        .route("/api/assets/{id}/content", get(content))
}

/// Of a request with a file of at most `most` bytes.
pub(crate) fn upload_limit(most: u64) -> usize {
    let most = usize::try_from(most).unwrap_or(usize::MAX);
    most.saturating_add(FORM)
}

/// A file, and what else was in its form.
pub(crate) struct Upload {
    pub name: Option<String>,
    pub kind: String,
    pub bytes: Vec<u8>,
    pub fields: HashMap<String, String>,
}

/// The name without the folders it was in.
pub(crate) fn file_name(name: &str) -> Option<String> {
    let name = name.rsplit(['/', '\\']).next().unwrap_or_default().trim();
    let name = name.chars().filter(|c| !c.is_control()).take(MOST_NAME);
    Some(name.collect::<String>()).filter(|name| !name.is_empty())
}

/// Read the field `file` of a form, and the others. The caller was let in
/// before, so that nobody else can have the server read much.
pub(crate) async fn read_form(
    form: Result<Multipart, MultipartRejection>,
    most: u64,
    what: &str,
) -> Result<Upload, ApiError> {
    let too_large = || {
        let most = file_types::size(most);
        ApiError::validation(format!("{what} is larger than the {most} limit"))
    };
    let failed = |err: MultipartError| match err.status() {
        StatusCode::PAYLOAD_TOO_LARGE => too_large(),
        _ => ApiError::bad_request("The upload is not a complete form"),
    };
    let missing = || ApiError::bad_request("Missing file field 'file'");
    let mut form = form.map_err(|_| missing())?;
    let (mut file, mut fields) = (None, HashMap::new());
    while let Some(mut field) = form.next_field().await.map_err(failed)? {
        let is_file = field.file_name().is_some();
        match field.name() {
            Some("file") if is_file && file.is_none() => {}
            Some(name) if !is_file => {
                let name = name.to_owned();
                fields.insert(name, field.text().await.map_err(failed)?);
                continue;
            }
            _ if is_file => return Err(ApiError::bad_request("Unexpected field")),
            _ => continue,
        }
        let name = field.file_name().and_then(file_name);
        let kind = file_types::essence(field.content_type().unwrap_or_default());
        let mut bytes = Vec::new();
        while let Some(part) = field.chunk().await.map_err(failed)? {
            bytes.extend_from_slice(&part);
            if bytes.len() as u64 > most {
                return Err(too_large());
            }
        }
        file = Some((name, kind, bytes));
    }
    let (name, kind, bytes) = file.ok_or_else(missing)?;
    Ok(Upload {
        name,
        kind,
        bytes,
        fields,
    })
}

/// Also the ids of people are among it, and those hold about everything.
fn is_namespace(text: &str) -> bool {
    let is_known = |c: char| c.is_ascii_alphanumeric() || "/_.:@|-".contains(c);
    (1..=MOST_NAMESPACE).contains(&text.len())
        && text.chars().all(is_known)
        && !text.split('/').any(|part| matches!(part, "." | ".."))
}

pub(crate) fn doer(actor: &Actor) -> Doer {
    match actor {
        Actor::Agent {
            agent_id, run_id, ..
        } => Doer {
            kind: "agent",
            id: agent_id.to_string(),
            agent: Some(*agent_id),
            run: *run_id,
        },
        _ => Doer {
            kind: "user",
            id: board_user_id(actor),
            agent: None,
            run: None,
        },
    }
}

/// Keep a file for `space`. Nothing knows of it yet.
pub(crate) async fn stored(
    state: &AppState,
    actor: &Actor,
    company: Uuid,
    space: &str,
    file: Upload,
) -> Result<Asset, ApiError> {
    let by = doer(actor);
    let storage = Storage::of(&state.config)?;
    let size = file.bytes.len();
    let kept = storage.keep(company, space, file.name.as_deref(), file.bytes);
    let kept = kept.await?;
    let stamp = fmt_time(now());
    Ok(Asset {
        id: new_id(),
        company_id: company,
        provider: PROVIDER.to_owned(),
        object_key: kept.key,
        content_type: file.kind,
        byte_size: i64::try_from(size).unwrap_or(i64::MAX),
        sha256: kept.sha256,
        original_filename: file.name,
        created_by_agent_id: by.agent.map(|agent| agent.to_string()),
        created_by_user_id: by.agent.is_none().then_some(by.id),
        created_at: stamp.clone(),
        updated_at: stamp,
    })
}

/// Keep a file and note it.
async fn keep(
    state: &AppState,
    actor: &Actor,
    company: Uuid,
    space: &str,
    mut file: Upload,
) -> Result<Response, ApiError> {
    if file.kind == file_types::SVG {
        let raw = std::mem::take(&mut file.bytes);
        let clean = blocking(move || Ok(svg::clean(&raw))).await?;
        let clean = clean.ok_or_else(|| ApiError::validation(NO_SVG))?;
        file.bytes = clean.into_bytes();
    }
    if file.bytes.is_empty() {
        return Err(ApiError::validation("Image is empty"));
    }
    let by = doer(actor);
    let space = format!("assets/{space}");
    let mut asset = stored(state, actor, company, &space, file).await?;
    // An agent works for somebody, whose file it is too.
    if matches!(actor, Actor::Agent { .. }) {
        asset.created_by_user_id = issue_creator(actor).responsible_user_id;
    }
    let mut details = json!({
        "contentType": asset.content_type,
        "byteSize": asset.byte_size,
    });
    // All of the company may read this, but not every task or case.
    if !["assets/issues/", "assets/cases/"]
        .iter()
        .any(|begin| space.starts_with(begin))
    {
        details["originalFilename"] = json!(asset.original_filename);
    }
    if let Err(err) = state.store.create_asset(&asset, &by, &details).await {
        Storage::of(&state.config)?
            .forget(company, &asset.object_key)
            .await;
        return Err(err.into());
    }
    let mut shown =
        serde_json::to_value(&asset).map_err(|err| ApiError::internal(err.to_string()))?;
    shown["contentPath"] = json!(content_path(asset.id));
    Ok((StatusCode::CREATED, Json(shown)).into_response())
}

fn content_path(asset: Uuid) -> String {
    format!("/api/assets/{asset}/content")
}

async fn upload_file(
    State(state): State<AppState>,
    actor: Actor,
    Path(company): Path<String>,
    form: Result<Multipart, MultipartRejection>,
) -> Result<Response, ApiError> {
    let company = path_uuid(&company)?;
    actor.require_company(company)?;
    let config = &state.config;
    Storage::of(config)?;
    let file = read_form(form, config.attachment_max_bytes, "File").await?;
    let space = file.fields.get("namespace");
    let space = space.map_or("general", |space| space.trim());
    if !is_namespace(space) {
        return Err(ApiError::bad_request(NAMESPACE_RULE));
    }
    let space = namespace(space);
    let kind = &file.kind;
    if kind != file_types::SVG && !file_types::is_among(kind, &config.attachment_types) {
        let kind = if kind.is_empty() { "unknown" } else { kind };
        return Err(ApiError::validation(format!(
            "Unsupported file type: {kind}"
        )));
    }
    to_the_end(async move { keep(&state, &actor, company, &space, file).await }).await
}

async fn upload_logo(
    State(state): State<AppState>,
    actor: Actor,
    Path(company): Path<String>,
    form: Result<Multipart, MultipartRejection>,
) -> Result<Response, ApiError> {
    let company = path_uuid(&company)?;
    actor.require_company(company)?;
    Storage::of(&state.config)?;
    let file = read_form(form, state.config.attachment_max_bytes, "Image").await?;
    let kind = &file.kind;
    if !LOGO_TYPES.contains(&kind.as_str()) {
        let kind = if kind.is_empty() { "unknown" } else { kind };
        return Err(ApiError::validation(format!(
            "Unsupported image type: {kind}"
        )));
    }
    to_the_end(async move { keep(&state, &actor, company, LOGOS, file).await }).await
}

/// Whether a caller of its company may read a file: that of a task or case
/// only who may read that, and one that is not sent yet only who uploaded it.
async fn is_readable(state: &AppState, actor: &Actor, asset: &Asset) -> Result<bool, ApiError> {
    let (store, company) = (&state.store, asset.company_id);
    let scope = require_read_scope(actor)?;
    let mut parts = asset.object_key.split('/').skip(1).peekable();
    parts.next_if_eq(&"assets");
    let (space, about) = (parts.next(), parts.next().unwrap_or_default());
    let attached = store.attachments_with_asset(asset).await?;
    let mut tasks: BTreeSet<Uuid> = attached.iter().map(|file| file.issue).collect();
    let mut cases = store.cases_with_asset(asset).await?;
    match (space, about) {
        (Some("issues"), "drafts") => {
            let is_own = match actor {
                Actor::Board {
                    source,
                    instance_admin,
                    ..
                } => {
                    *source == BoardSource::LocalImplicit
                        || *instance_admin
                        || asset.created_by_user_id == Some(board_user_id(actor))
                }
                Actor::Agent {
                    agent_id,
                    responsible_user_id,
                    ..
                } => {
                    asset.created_by_agent_id == Some(agent_id.to_string())
                        && asset
                            .created_by_user_id
                            .as_ref()
                            .is_none_or(|user| user == responsible_user_id)
                }
                Actor::None => false,
            };
            if tasks.is_empty() && !is_own {
                return Ok(false);
            }
        }
        (Some("issues"), task) => match Uuid::parse_str(task) {
            Ok(task) => {
                tasks.insert(task);
            }
            Err(_) => return Ok(false),
        },
        (Some("cases"), case) => {
            let Ok(case) = Uuid::parse_str(case) else {
                return Ok(false);
            };
            cases.insert(case);
        }
        // Answers of this server to a run, which it keeps for that run alone.
        (Some("runner-api") | None, _) => return Ok(false),
        _ => {}
    }
    let readable = store.readable_issue_ids(company, &scope, &tasks).await?;
    if readable.len() != tasks.len() {
        return Ok(false);
    }
    for file in &attached {
        let task = store.get_issue(file.issue).await?;
        if !is_for_reader(state, actor, &task, file).await? {
            return Ok(false);
        }
    }
    let readable = store.readable_case_ids(company, &scope, &cases).await?;
    if readable.len() != cases.len() {
        return Ok(false);
    }
    // An agent of whom nothing is to be trusted is not let into cases either.
    if matches!(actor, Actor::Agent { .. }) {
        for case in &cases {
            let case = load_case(state, actor, &case.to_string()).await?;
            match assert_case_read_trusted_for_loaded(state, actor, &case).await {
                Ok(()) => {}
                Err(ApiError::Forbidden(_)) => return Ok(false),
                Err(err) => return Err(err),
            }
        }
    }
    Ok(true)
}

pub(crate) async fn readable_asset(
    state: &AppState,
    actor: &Actor,
    id: Uuid,
) -> Result<Asset, ApiError> {
    if matches!(actor, Actor::None) {
        return Err(ApiError::unauthorized("authentication required"));
    }
    let missing = || ApiError::not_found("Asset not found");
    let asset = state.store.asset(id).await?.ok_or_else(missing)?;
    if !actor.can_access_company(asset.company_id) || !is_readable(state, actor, &asset).await? {
        return Err(missing());
    }
    Ok(asset)
}

/// What a caller asks for of a file of `size` bytes: where it begins and how
/// long it is. None if there is no such part, or more than one.
fn part(said: &str, size: u64) -> Option<(u64, u64)> {
    let begin = said.get(..6)?;
    let (from, to) = said[6..].split_once('-')?;
    let is_number = |text: &str| text.bytes().all(|byte| byte.is_ascii_digit());
    if !begin.eq_ignore_ascii_case("bytes=") || !is_number(from) || !is_number(to) {
        return None;
    }
    let last = size.checked_sub(1)?;
    if from.is_empty() {
        let length = to.parse::<u64>().ok()?.min(size);
        return (length > 0).then_some((size - length, length));
    }
    let from: u64 = from.parse().ok()?;
    let to = if to.is_empty() {
        last
    } else {
        to.parse::<u64>().unwrap_or(last).min(last)
    };
    (from <= to).then(|| (from, to - from + 1))
}

pub(crate) fn disposition(how: &str, name: &str) -> Option<HeaderValue> {
    let plain = |c: char| match c {
        '"' | '\\' | '%' => '_',
        c if c.is_ascii_graphic() || c == ' ' => c,
        _ => '_',
    };
    let mut said = format!(
        "{how}; filename=\"{}\"",
        name.chars().map(plain).collect::<String>()
    );
    if !name.is_ascii() {
        said.push_str("; filename*=UTF-8''");
        for byte in name.bytes() {
            if byte.is_ascii_alphanumeric() || b"-._~".contains(&byte) {
                said.push(char::from(byte));
            } else {
                said.push_str(&format!("%{byte:02X}"));
            }
        }
    }
    HeaderValue::from_str(&said).ok()
}

fn value(text: &str) -> Result<HeaderValue, ApiError> {
    HeaderValue::from_str(text).map_err(|err| ApiError::internal(err.to_string()))
}

async fn content(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let id = Uuid::parse_str(&id).map_err(|_| ApiError::not_found("Asset not found"));
    let asset = match &actor {
        Actor::None => return Err(ApiError::unauthorized("authentication required")),
        _ => readable_asset(&state, &actor, id?).await?,
    };
    let how = Serve {
        cache: "private, no-store",
        is_download: false,
    };
    serve(&state, &asset, &headers, &how).await
}

pub(crate) struct Serve {
    pub cache: &'static str,
    /// The caller wants to keep it, not to see it.
    pub is_download: bool,
}

/// Give a file, or the part of it that the request asks for. The caller may
/// read it.
pub(crate) async fn serve(
    state: &AppState,
    asset: &Asset,
    headers: &HeaderMap,
    how: &Serve,
) -> Result<Response, ApiError> {
    let size = u64::try_from(asset.byte_size).unwrap_or(0);
    let mut answer = HeaderMap::new();
    answer.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    if asset.sha256.len() == 64 {
        answer.insert(header::ETAG, value(&format!("\"{}\"", asset.sha256))?);
    }
    let said = headers.get(header::RANGE);
    let part = said.map(|said| said.to_str().ok().and_then(|said| part(said, size)));
    let (status, begin, length) = match part {
        None => (StatusCode::OK, 0, size),
        Some(Some((begin, length))) => {
            let shown = format!("bytes {begin}-{}/{size}", begin + length - 1);
            answer.insert(header::CONTENT_RANGE, value(&shown)?);
            (StatusCode::PARTIAL_CONTENT, begin, length)
        }
        Some(None) => {
            answer.insert(header::CONTENT_RANGE, value(&format!("bytes */{size}"))?);
            return Ok((StatusCode::RANGE_NOT_SATISFIABLE, answer).into_response());
        }
    };
    let storage = Storage::of(&state.config)?;
    let file = storage.read(asset.company_id, &asset.object_key, begin, length);
    let file = file.await?;
    show(asset, how.is_download, &mut answer);
    answer.insert(header::CACHE_CONTROL, HeaderValue::from_static(how.cache));
    answer.insert(header::CONTENT_LENGTH, HeaderValue::from(length));
    let body = Body::from_stream(ReaderStream::new(file));
    Ok((status, answer, body).into_response())
}

/// How a browser may take the file. What could run there is only downloaded.
fn show(asset: &Asset, is_download: bool, answer: &mut HeaderMap) {
    let kind = file_types::essence(&asset.content_type);
    let is_shown = file_types::is_shown(&kind);
    let how = match is_shown && !is_download {
        true => "inline",
        false => "attachment",
    };
    let name = asset.original_filename.as_deref().unwrap_or("asset");
    if let Some(said) = disposition(how, name) {
        answer.insert(header::CONTENT_DISPOSITION, said);
    }
    let unknown = HeaderValue::from_static("application/octet-stream");
    // What is no type is not said to be one, as browsers guess what it means.
    let said = HeaderValue::from_str(&asset.content_type).ok();
    let kind = said.filter(|_| !kind.is_empty()).unwrap_or(unknown);
    answer.insert(header::CONTENT_TYPE, kind);
    answer.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    if !is_shown {
        answer.insert(
            header::CONTENT_SECURITY_POLICY,
            HeaderValue::from_static("sandbox; default-src 'none'"),
        );
    }
}

/// The logo of a company, for who has an invite to it.
pub(crate) async fn logo_for_invite(state: &AppState, company: Uuid) -> Result<Response, ApiError> {
    let missing = || ApiError::not_found("Invite logo not found");
    let asset = state.store.company_logo(company).await?;
    let asset = asset.ok_or_else(missing)?;
    let size = u64::try_from(asset.byte_size).unwrap_or(0);
    let storage = Storage::of(&state.config)?;
    let file = storage.read(company, &asset.object_key, 0, size).await;
    let file = file.map_err(|err| match err {
        ApiError::NotFound(_) => missing(),
        err => err,
    })?;
    let mut answer = HeaderMap::new();
    show(&asset, false, &mut answer);
    answer.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, max-age=60"),
    );
    answer.insert(header::CONTENT_LENGTH, HeaderValue::from(size));
    let body = Body::from_stream(ReaderStream::new(file));
    Ok((answer, body).into_response())
}

/// A company with the address of its logo.
pub(crate) fn with_logo(company: &Company, logo: Option<Uuid>) -> Result<Value, ApiError> {
    let shown = serde_json::to_value(company);
    let mut shown = shown.map_err(|err| ApiError::internal(err.to_string()))?;
    shown["logoAssetId"] = json!(logo);
    shown["logoUrl"] = json!(logo.map(content_path));
    Ok(shown)
}

pub(crate) async fn company_with_logo(
    state: &AppState,
    company: &Company,
) -> Result<Value, ApiError> {
    let logo = state.store.company_logo(company.id).await?;
    with_logo(company, logo.map(|logo| logo.id))
}

fn branding(body: &Value) -> Result<Branding, ApiError> {
    let wrong = |what: &str| ApiError::validation(format!("invalid branding: {what}"));
    let fields = body.as_object().ok_or_else(|| wrong("not an object"))?;
    let mut change = Branding::default();
    for (key, value) in fields {
        match (key.as_str(), value) {
            ("name", Value::String(name)) if !name.is_empty() => change.name = Some(name.clone()),
            ("description", Value::Null) => change.description = Some(None),
            ("description", Value::String(text)) => {
                change.description = Some(Some(text.clone()));
            }
            ("logoAssetId", value) => change.logo = Some(logo_id(value)?),
            _ => return Err(wrong(key)),
        }
    }
    if fields.is_empty() {
        return Err(ApiError::validation(
            "At least one branding field must be provided",
        ));
    }
    Ok(change)
}

/// The id of a logo that a caller names, or null for none.
pub(crate) fn logo_id(value: &Value) -> Result<Option<Uuid>, ApiError> {
    let id = value.as_str().and_then(|id| Uuid::parse_str(id).ok());
    if id.is_none() && !value.is_null() {
        return Err(ApiError::validation("logoAssetId must be an id or null"));
    }
    Ok(id)
}

/// Whether the caller may make this file the logo of a company.
pub(crate) async fn require_logo(
    state: &AppState,
    actor: &Actor,
    company: Uuid,
    logo: Uuid,
) -> Result<(), ApiError> {
    let missing = || ApiError::not_found("Logo asset not found");
    let asset = readable_asset(state, actor, logo).await;
    let asset = asset.map_err(|err| match err {
        ApiError::NotFound(_) => missing(),
        err => err,
    })?;
    if asset.company_id != company {
        return Err(missing());
    }
    match asset.is_logo() {
        true => Ok(()),
        false => Err(ApiError::validation(NO_LOGO)),
    }
}

/// Change the name, the words on it or the logo of a company, and give it as
/// it is then. The caller was let in before.
pub(crate) async fn change_branding(
    state: &AppState,
    actor: &Actor,
    company: Uuid,
    change: &Branding,
    details: &Value,
) -> Answer {
    if let Some(Some(logo)) = change.logo {
        require_logo(state, actor, company, logo).await?;
    }
    let (at, by) = (state.clone(), doer(actor));
    let (change, details) = (change.clone(), details.clone());
    to_the_end(async move {
        let gone = at.store.rebrand_company(company, &change, &by, &details);
        let gone = gone.await.map_err(|err| match err {
            paperclip_db::StoreError::Conflict(why) => ApiError::validation(why),
            err => err.into(),
        })?;
        // The change is made, whether or not the old file can go.
        if let Some(gone) = gone
            && let Ok(storage) = Storage::of(&at.config)
        {
            storage.forget(company, &gone.object_key).await;
        }
        Ok(())
    })
    .await?;
    let company = state.store.get_company(company).await?;
    Ok(Json(company_with_logo(state, &company).await?))
}

async fn rebrand(
    State(state): State<AppState>,
    actor: Actor,
    Path(company): Path<String>,
    Json(body): Json<Value>,
) -> Answer {
    let company = path_uuid(&company)?;
    actor.require_company(company)?;
    if let Actor::Agent { agent_id, .. } = &actor {
        let agent = state.store.get_agent(*agent_id).await?;
        if agent.role != AgentRole::Ceo {
            return Err(ApiError::forbidden(
                "Only CEO agents can manage company branding",
            ));
        }
    }
    let change = branding(&body)?;
    change_branding(&state, &actor, company, &change, &body).await
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::routes_summary_slots::tests::{World, status_of};
    use axum::extract::FromRequest;

    pub(crate) const PNG: &[u8] = b"\x89PNG\r\n\x1a\n and more";

    /// A form with a file and other fields.
    pub(crate) async fn form(
        name: &str,
        kind: &str,
        bytes: &[u8],
        more: &[(&str, &str)],
    ) -> Result<Multipart, MultipartRejection> {
        let request = axum::http::Request::post("/")
            .header("content-type", "multipart/form-data; boundary=x")
            .body(Body::from(form_bytes(name, kind, bytes, more)))
            .unwrap();
        Multipart::from_request(request, &()).await
    }

    pub(crate) fn form_bytes(
        name: &str,
        kind: &str,
        bytes: &[u8],
        more: &[(&str, &str)],
    ) -> Vec<u8> {
        let mut body = Vec::new();
        for (key, value) in more {
            let field = "--x\r\ncontent-disposition: form-data; name=";
            body.extend(format!("{field}\"{key}\"\r\n\r\n{value}\r\n").into_bytes());
        }
        let field = "--x\r\ncontent-disposition: form-data; name=\"file\"; filename=";
        body.extend(format!("{field}\"{name}\"\r\ncontent-type: {kind}\r\n\r\n").into_bytes());
        body.extend(bytes);
        body.extend(b"\r\n--x--\r\n");
        body
    }

    pub(crate) async fn told(answer: Response) -> (u16, HeaderMap, Vec<u8>) {
        let (parts, body) = answer.into_parts();
        let body = axum::body::to_bytes(body, 1 << 24).await.unwrap();
        (parts.status.as_u16(), parts.headers, body.to_vec())
    }

    impl World {
        /// Upload a file, for something or as a logo, and give its id.
        pub(crate) async fn puts(
            &self,
            by: &Actor,
            space: Option<&str>,
            (name, kind, bytes): (&str, &str, &[u8]),
        ) -> Result<Value, ApiError> {
            let (state, at) = (State(self.state.clone()), Path(self.company.to_string()));
            let answer = match space {
                Some(space) => {
                    let form = form(name, kind, bytes, &[("namespace", space)]).await;
                    upload_file(state, by.clone(), at, form).await?
                }
                None => {
                    let form = form(name, kind, bytes, &[]).await;
                    upload_logo(state, by.clone(), at, form).await?
                }
            };
            let (status, _, body) = told(answer).await;
            assert_eq!(status, 201);
            Ok(serde_json::from_slice(&body).unwrap())
        }

        pub(crate) async fn fetches(
            &self,
            by: &Actor,
            asset: &Value,
            range: Option<&str>,
        ) -> Result<(u16, HeaderMap, Vec<u8>), ApiError> {
            let mut headers = HeaderMap::new();
            if let Some(range) = range {
                headers.insert(header::RANGE, range.parse().unwrap());
            }
            let at = Path(asset["assetId"].as_str().unwrap().to_owned());
            let state = State(self.state.clone());
            Ok(told(content(state, by.clone(), at, headers).await?).await)
        }

        async fn brands(&self, by: &Actor, body: Value) -> Answer {
            let at = Path(self.company.to_string());
            rebrand(State(self.state.clone()), by.clone(), at, Json(body)).await
        }

        async fn no_files(self) {
            let _ = std::fs::remove_dir_all(&self.state.config.paperclip_home);
        }
    }

    #[tokio::test]
    async fn a_file_comes_back_as_it_was() {
        let w = World::new().await;
        let named = ("a/Bild ü.PNG", "Image/PNG; x=y", PNG);
        let asset = w.puts(&w.ann, Some("general"), named).await.unwrap();
        assert_eq!(asset["originalFilename"], "Bild ü.PNG");
        assert_eq!(asset["contentType"], "image/png");
        assert_eq!(asset["createdByUserId"], board_user_id(&w.ann));
        let id = asset["assetId"].as_str().unwrap();
        assert_eq!(asset["contentPath"], format!("/api/assets/{id}/content"));
        let (status, headers, bytes) = w.fetches(&w.ben, &asset, None).await.unwrap();
        assert_eq!((status, bytes.as_slice()), (200, PNG));
        for (name, value) in [
            ("content-type", "image/png"),
            (
                "content-disposition",
                "inline; filename=\"Bild _.PNG\"; filename*=UTF-8''Bild%20%C3%BC.PNG",
            ),
            ("cache-control", "private, no-store"),
            ("x-content-type-options", "nosniff"),
            ("content-length", "17"),
        ] {
            assert_eq!(headers[name], value, "{name}");
        }
        for (range, status, begin, end) in [
            ("bytes=1-3", 206, 1, 4),
            ("Bytes=1-", 206, 1, 17),
            ("bytes=-4", 206, 13, 17),
            ("bytes=-99", 206, 0, 17),
            ("bytes=16-99", 206, 16, 17),
            ("bytes=17-", 416, 0, 0),
            ("bytes=3-1", 416, 0, 0),
            ("bytes=0-1,3-4", 416, 0, 0),
            ("bytes=-", 416, 0, 0),
            ("bytes=-0", 416, 0, 0),
            ("lines=1-2", 416, 0, 0),
        ] {
            let (got, headers, bytes) = w.fetches(&w.ann, &asset, Some(range)).await.unwrap();
            assert_eq!(
                (got, bytes.as_slice()),
                (status, &PNG[begin..end]),
                "{range}"
            );
            let shown = match status {
                206 => format!("bytes {begin}-{}/17", end - 1),
                _ => "bytes */17".to_owned(),
            };
            assert_eq!(headers["content-range"], shown);
        }
        // What could run is downloaded, and alone there.
        for kind in ["text/html", "image/svg+xml"] {
            let page = ("x.html", kind, b"<svg><script>1</script></svg>".as_slice());
            let page = w.puts(&w.ann, Some("general"), page).await.unwrap();
            let (_, headers, bytes) = w.fetches(&w.ann, &page, None).await.unwrap();
            let shown = headers["content-disposition"].to_str().unwrap();
            assert!(shown.starts_with("attachment;"), "{shown}");
            assert!(
                headers["content-security-policy"]
                    .to_str()
                    .unwrap()
                    .contains("sandbox")
            );
            let runs = String::from_utf8(bytes).unwrap().contains("script");
            assert_eq!(runs, kind == "text/html");
        }
        w.no_files().await;
    }

    #[tokio::test]
    async fn what_is_no_such_file_is_refused() {
        let w = World::new().await;
        let long = "a".repeat(MOST_NAMESPACE + 1);
        for space in ["", "a/../b", ".", "a b", "a\\b", &long] {
            let answer = w
                .puts(&w.ann, Some(space), ("a.png", "image/png", PNG))
                .await;
            assert_eq!(status_of(answer), 400, "{space}");
        }
        w.puts(
            &w.ann,
            Some("u/auth0|a:b@c.test"),
            ("a.png", "image/png", PNG),
        )
        .await
        .unwrap();
        for (space, kind, bytes) in [
            (Some("general"), "application/x-sh", PNG),
            (Some("general"), "image/svg+xml", b"no picture".as_slice()),
            (Some("general"), "image/png", b"".as_slice()),
            (None, "text/plain", PNG),
            (None, "image/svg+xml", b"<html/>".as_slice()),
        ] {
            let answer = w.puts(&w.ann, space, ("a", kind, bytes)).await;
            assert_eq!(status_of(answer), 422, "{kind}");
        }
        let large = vec![1; w.state.config.attachment_max_bytes as usize + 1];
        let answer = w.puts(&w.ann, None, ("a.png", "image/png", &large)).await;
        let Err(ApiError::Validation(why)) = answer else {
            panic!("a large file was taken");
        };
        assert_eq!(why, "Image is larger than the 10 MB limit");
        for (by, status) in [(&w.viewer(), 403), (&Actor::None, 401)] {
            let answer = w.puts(by, None, ("a.png", "image/png", PNG)).await;
            assert_eq!(status_of(answer), status);
        }
        let request = axum::http::Request::post("/").body(Body::empty()).unwrap();
        let none = Multipart::from_request(request, &()).await;
        let at = Path(w.company.to_string());
        let answer = upload_logo(State(w.state.clone()), w.ann.clone(), at, none).await;
        assert_eq!(status_of(answer), 400);
        w.no_files().await;
    }

    #[tokio::test]
    async fn a_file_is_read_by_who_may_read_what_it_is_for() {
        let w = World::new().await;
        let png = ("secret.png", "image/png", PNG);
        let closed = w.task("Closed", "todo", &w.ann, true).await;
        let status = async |by: &Actor, asset: &Value| match w.fetches(by, asset, None).await {
            Ok((status, ..)) => status,
            Err(err) => status_of(Err::<(), _>(err)),
        };
        let of_task = w.puts(&w.ann, Some(&format!("issues/{closed}")), png).await;
        let of_task = of_task.unwrap();
        assert_eq!(status(&w.ann, &of_task).await, 200);
        assert_eq!(status(&w.ben, &of_task).await, 404);
        assert_eq!(status(&Actor::None, &of_task).await, 401);
        // The name of the file is not for all who read the activity log.
        let told: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM activity_log WHERE action = 'asset.created' \
             AND details LIKE '%secret%'",
        )
        .fetch_one(w.state.store.pool())
        .await
        .unwrap();
        assert_eq!(told, 0);
        for space in ["issues/none", "cases/none", "runner-api/x"] {
            let lost = w.puts(&w.ann, Some(space), png).await.unwrap();
            assert_eq!(status(&w.ann, &lost).await, 404, "{space}");
        }
        // One that is not sent yet is for who uploaded it, and then for the
        // readers of its task.
        let draft = w.puts(&w.ben, Some("issues/drafts"), png).await.unwrap();
        assert_eq!(status(&w.ben, &draft).await, 200);
        assert_eq!(status(&w.ann, &draft).await, 404);
        w.run(
            "INSERT INTO issue_attachments (id, company_id, issue_id, asset_id, created_at, \
             updated_at) VALUES (?, ?, ?, ?, 'x', 'x')",
            &[
                &Uuid::new_v4().to_string(),
                &w.company.to_string(),
                &closed.to_string(),
                draft["assetId"].as_str().unwrap(),
            ],
        )
        .await;
        assert_eq!(status(&w.ann, &draft).await, 200);
        assert_eq!(status(&w.ben, &draft).await, 404);
        // Nor can it become a logo, which all may see.
        let logo = json!({ "logoAssetId": draft["assetId"] });
        assert_eq!(status_of(w.brands(&w.ben, logo.clone()).await), 404);
        assert_eq!(status_of(w.brands(&w.ann, logo).await), 422);
        w.no_files().await;
    }

    #[tokio::test]
    async fn only_what_was_uploaded_as_a_logo_becomes_one() {
        let w = World::new().await;
        let png = ("a.png", "image/png", PNG);
        let closed = w.task("Closed", "todo", &w.ann, true).await;
        let folder = w.state.config.storage_dir.clone().unwrap();
        for space in [
            format!("issues/{closed}").as_str(),
            "issues/drafts",
            "profiles/ann",
            "general",
            "companiesx",
        ] {
            let file = w.puts(&w.ann, Some(space), png).await.unwrap();
            let logo = json!({ "logoAssetId": file["assetId"] });
            assert_eq!(status_of(w.brands(&w.ann, logo).await), 422, "{space}");
            // One from before this rule stays when another takes its place.
            w.run(
                "INSERT INTO company_logos (id, company_id, asset_id, created_at, updated_at) \
                 VALUES ('l', ?, ?, 'x', 'x')",
                &[&w.company.to_string(), file["assetId"].as_str().unwrap()],
            )
            .await;
            let none = json!({ "logoAssetId": null });
            let shown = w.brands(&w.ann, none).await.unwrap().0;
            assert_eq!(shown["logoAssetId"], Value::Null);
            assert!(folder.join(file["objectKey"].as_str().unwrap()).exists());
            assert!(w.fetches(&w.ann, &file, None).await.is_ok(), "{space}");
        }
        w.no_files().await;
    }

    #[tokio::test]
    async fn an_agent_reads_the_drafts_of_whom_it_works_for() {
        let w = World::new().await;
        let agent = |person: &Actor| Actor::Agent {
            agent_id: w.writer,
            company_id: w.company,
            responsible_user_id: board_user_id(person),
            run_id: None,
            relayed_human_user_id: None,
        };
        let png = ("a.png", "image/png", PNG);
        let (for_ann, for_ben) = (agent(&w.ann), agent(&w.ben));
        let draft = w.puts(&for_ann, Some("issues/drafts"), png).await.unwrap();
        assert_eq!(draft["createdByAgentId"], json!(w.writer));
        assert!(w.fetches(&for_ann, &draft, None).await.is_ok());
        assert!(w.fetches(&w.ann, &draft, None).await.is_ok());
        for other in [&for_ben, &w.ben] {
            assert_eq!(status_of(w.fetches(other, &draft, None).await), 404);
        }
        // Another company has nothing of this one.
        let company = w.state.store.create_company("Other", "OTH").await;
        let stranger = Actor::Agent {
            agent_id: w.writer,
            company_id: company.unwrap().id,
            responsible_user_id: board_user_id(&w.ann),
            run_id: None,
            relayed_human_user_id: None,
        };
        let open = w.puts(&w.ann, Some("general"), png).await.unwrap();
        assert_eq!(status_of(w.fetches(&stranger, &open, None).await), 404);
        w.no_files().await;
    }

    /// The answer of the server itself, to who sits at it.
    pub(crate) async fn asked(
        app: axum::Router,
        method: &str,
        path: &str,
        body: Vec<u8>,
    ) -> Response {
        use tower::ServiceExt;
        let kind = match body.starts_with(b"--x") {
            true => "multipart/form-data; boundary=x",
            false => "application/json",
        };
        let mut request = axum::http::Request::builder()
            .method(method)
            .uri(path)
            .header("host", "localhost")
            .header("content-type", kind)
            .body(Body::from(body))
            .unwrap();
        let peer = std::net::SocketAddr::from(([127, 0, 0, 77], 4152));
        request
            .extensions_mut()
            .insert(axum::extract::ConnectInfo(peer));
        app.oneshot(request).await.unwrap()
    }

    #[tokio::test]
    async fn a_file_may_be_as_large_as_the_setting_says() {
        const MOST: usize = 3 * 1024 * 1024;
        let mut w = World::new().await;
        w.state.config.attachment_max_bytes = MOST as u64;
        let path = format!("/api/companies/{}/logo", w.company);
        for (size, status) in [(MOST, 201), (MOST + 1, 422), (MOST + 2 * FORM, 422)] {
            let app = routes(MOST as u64).with_state(w.state.clone());
            let png = ("a.png", "image/png", vec![1; size]);
            let body = form_bytes(png.0, png.1, &png.2, &[]);
            let answer = asked(app, "POST", &path, body).await;
            assert_eq!(answer.status().as_u16(), status, "{size}");
        }
        w.no_files().await;
    }

    #[tokio::test]
    async fn a_logo_comes_with_other_changes_of_a_company() {
        let w = World::new().await;
        let png = ("a.png", "image/png", PNG);
        let logo = w.puts(&w.ann, None, png).await.unwrap();
        let other = w.puts(&w.ann, Some("general"), png).await.unwrap();
        let path = format!("/api/companies/{}", w.company);
        let change = async |body: Value| {
            let app = crate::routes_core::routes().with_state(w.state.clone());
            let body = body.to_string().into_bytes();
            let (status, _, body) = told(asked(app, "PATCH", &path, body).await).await;
            (status, serde_json::from_slice::<Value>(&body).unwrap())
        };
        let body = json!({ "name": "New", "logoAssetId": logo["assetId"] });
        let (status, shown) = change(body).await;
        assert_eq!((status, &shown["name"]), (200, &json!("New")));
        assert_eq!(shown["logoAssetId"], logo["assetId"]);
        // Nothing changes when the logo cannot be one.
        let body = json!({ "name": "Newer", "logoAssetId": other["assetId"] });
        assert_eq!(change(body).await.0, 422);
        let (_, shown) = change(json!({ "logoAssetId": null })).await;
        assert_eq!(
            (&shown["name"], &shown["logoAssetId"]),
            (&json!("New"), &Value::Null)
        );
        w.no_files().await;
    }

    #[tokio::test]
    async fn an_invite_shows_the_logo_while_it_is_open() {
        use sha2::{Digest, Sha256};
        let w = World::new().await;
        let hash = Sha256::digest(b"token");
        let hash = hash.iter().map(|byte| format!("{byte:02x}"));
        let hash = hash.collect::<String>();
        let until = now() + time::Duration::hours(1);
        let store = &w.state.store;
        let company = Some(w.company);
        let invite = store.create_invite(company, "company_join", &hash, "both", None, until, None);
        invite.await.unwrap();
        let status = async |token: &str| {
            let app = crate::routes_access::routes().with_state(w.state.clone());
            let path = format!("/api/invites/{token}/logo");
            told(asked(app, "GET", &path, Vec::new()).await).await
        };
        assert_eq!(status("token").await.0, 404);
        let logo = w.puts(&w.ann, None, ("a.png", "image/png", PNG)).await;
        let logo = json!({ "logoAssetId": logo.unwrap()["assetId"] });
        assert!(w.brands(&w.ann, logo).await.is_ok());
        let (code, headers, bytes) = status("token").await;
        assert_eq!((code, bytes.as_slice()), (200, PNG));
        assert_eq!(headers["content-type"], "image/png");
        assert_eq!(status("other").await.0, 404);
        for (close, open) in [
            (
                "UPDATE invites SET revoked_at = '2026-01-01T00:00:00.000Z'",
                "UPDATE invites SET revoked_at = NULL",
            ),
            (
                "UPDATE invites SET accepted_at = '2026-01-01T00:00:00.000Z'",
                "UPDATE invites SET accepted_at = NULL",
            ),
            (
                "UPDATE invites SET expires_at = '2026-01-01T00:00:00.000Z'",
                "UPDATE invites SET expires_at = '2999-01-01T00:00:00.000Z'",
            ),
        ] {
            w.run(close, &[]).await;
            assert_eq!(status("token").await.0, 404, "{close}");
            w.run(open, &[]).await;
            assert_eq!(status("token").await.0, 200, "{open}");
        }
        w.no_files().await;
    }

    #[tokio::test]
    async fn a_company_shows_its_name_and_logo() {
        let w = World::new().await;
        let png = ("logo.png", "image/png", PNG);
        let first = w.puts(&w.ann, None, png).await.unwrap();
        let second = w.puts(&w.ann, None, png).await.unwrap();
        let change =
            json!({ "name": "New", "description": "Words", "logoAssetId": first["assetId"] });
        let shown = w.brands(&w.ann, change).await.unwrap().0;
        assert_eq!(
            (&shown["name"], &shown["description"]),
            (&json!("New"), &json!("Words"))
        );
        assert_eq!(shown["logoUrl"], first["contentPath"]);
        let again = json!({ "logoAssetId": first["assetId"], "description": null });
        let shown = w.brands(&w.ann, again).await.unwrap().0;
        assert_eq!(shown["logoAssetId"], first["assetId"]);
        assert_eq!(
            (&shown["name"], shown.get("description")),
            (&json!("New"), None)
        );
        // The one before goes with its file.
        let next = json!({ "logoAssetId": second["assetId"] });
        assert!(w.brands(&w.ann, next).await.is_ok());
        assert_eq!(status_of(w.fetches(&w.ann, &first, None).await), 404);
        let folder = w.state.config.storage_dir.clone().unwrap();
        assert!(!folder.join(first["objectKey"].as_str().unwrap()).exists());
        assert!(folder.join(second["objectKey"].as_str().unwrap()).exists());
        let shown = w.brands(&w.ann, json!({ "logoAssetId": null })).await;
        assert_eq!(shown.unwrap().0["logoUrl"], Value::Null);

        for body in [
            json!({}),
            json!([]),
            json!({ "name": "" }),
            json!({ "name": "a", "status": "paused" }),
            json!({ "logoAssetId": "x" }),
        ] {
            assert_eq!(
                status_of(w.brands(&w.ann, body.clone()).await),
                422,
                "{body}"
            );
        }
        let unknown = json!({ "logoAssetId": Uuid::new_v4() });
        assert_eq!(status_of(w.brands(&w.ann, unknown).await), 404);
        let name = json!({ "name": "Other" });
        assert_eq!(status_of(w.brands(&w.viewer(), name.clone()).await), 403);
        let agent = Actor::Agent {
            agent_id: w.writer,
            company_id: w.company,
            responsible_user_id: board_user_id(&w.ann),
            run_id: None,
            relayed_human_user_id: None,
        };
        assert_eq!(status_of(w.brands(&agent, name.clone()).await), 403);
        w.run("UPDATE agents SET role = 'ceo'", &[]).await;
        assert_eq!(w.brands(&agent, name).await.unwrap().0["name"], "Other");
        w.no_files().await;
    }
}
