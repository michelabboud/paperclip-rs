//! Packages that come in parts, so that an upload goes on where a broken
//! connection stopped it (P81). Mirrors `/companies/import/transfers` of TS
//! `routes/companies.ts`.

use axum::Json;
use axum::body::{Body, Bytes};
use axum::extract::{DefaultBodyLimit, Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post, put};
use paperclip_db::import_transfers::{
    APPLYING, CANCELLED, COMPLETED, Declared, FAILED, ImportTransfer, TransferPart,
};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::sync::OwnedSemaphorePermit;
use uuid::Uuid;

use crate::AppState;
use crate::auth::Actor;
use crate::error::ApiError;
use crate::routes_company_import::{
    Asked, LARGEST_META, LONGEST_UPLOAD, Sent, go_on, hex, require_open, said_beside, told_why,
    too_large, with_zip,
};
use crate::routes_issues::board_user_id;
use crate::routes_portability::{Target, preview_of, target_of};
use crate::services::agent_files::{blocking, to_the_end};
use crate::services::import_transfers::{expired, missing, remove, remove_part, whole, write_part};

const MOST_PARTS: usize = 4096;
const LARGEST_PART: i64 = 64 * 1024 * 1024;
/// How large the list of so many parts gets.
const LARGEST_DECLARATION: usize = 2 * 1024 * 1024;
/// Of one person. Somebody who begins another one gives up the oldest.
const MOST_OPEN: usize = 3;

pub fn routes() -> axum::Router<AppState> {
    axum::Router::new()
        .route("/api/companies/import/transfers", post(declare))
        .layer(DefaultBodyLimit::max(LARGEST_DECLARATION))
        .merge(
            axum::Router::new()
                .route("/api/companies/import/transfers/{id}", get(look))
                .route(
                    "/api/companies/import/transfers/{id}/parts/{position}",
                    put(take_part),
                )
                .route(
                    "/api/companies/import/transfers/{id}/preview",
                    post(preview),
                )
                .route("/api/companies/import/transfers/{id}/apply", post(apply))
                .layer(DefaultBodyLimit::max(LARGEST_META)),
        )
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Declaration {
    total_bytes: i64,
    zip_sha256: String,
    part_size_bytes: i64,
    parts: Vec<Part>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Part {
    index: usize,
    byte_size: i64,
    sha256: String,
}

fn is_hash(text: &str) -> bool {
    let is_sign = |sign: u8| matches!(sign, b'0'..=b'9' | b'a'..=b'f');
    text.len() == 64 && text.bytes().all(is_sign)
}

impl Declaration {
    /// See that it is one that can be, and small enough.
    fn check(&self, most: usize) -> Result<(), ApiError> {
        let wrong = |why: &str| Err(ApiError::validation(why));
        if usize::try_from(self.total_bytes).map_or(true, |total| total > most) {
            return Err(too_large(most));
        }
        if self.parts.is_empty() || self.parts.len() > MOST_PARTS {
            return wrong("An import transfer has 1 to 4096 parts");
        }
        if !(1..=LARGEST_PART).contains(&self.part_size_bytes) {
            return wrong("Import transfer parts may be at most 64 MB");
        }
        let mut total = 0;
        for (position, part) in self.parts.iter().enumerate() {
            if part.index != position {
                return wrong("Import transfer parts must be contiguous, ordered 0..n-1");
            }
            if !(1..=self.part_size_bytes).contains(&part.byte_size) {
                return wrong("A part is empty or larger than the declared partSizeBytes");
            }
            // Cannot be too much, as there are few parts and none is large.
            total += part.byte_size;
        }
        if total != self.total_bytes {
            return wrong("Sum of part byte sizes must equal totalBytes");
        }
        let mut hashes = self.parts.iter().map(|part| &part.sha256);
        if !is_hash(&self.zip_sha256) || !hashes.all(|hash| is_hash(hash)) {
            return wrong("sha256 must be 64 lowercase hex characters");
        }
        Ok(())
    }

    /// The same for the same package only.
    fn key(&self) -> String {
        let mut key = Sha256::new();
        key.update(&self.zip_sha256);
        for part in &self.parts {
            key.update(&part.sha256);
        }
        hex(&key.finalize())
    }
}

fn may(state: &AppState, actor: &Actor) -> Result<(), ApiError> {
    require_open(&state.config)?;
    actor.require_board()
}

/// The upload, which only whoever began it finds.
async fn own(state: &AppState, actor: &Actor, id: &str) -> Result<ImportTransfer, ApiError> {
    let unknown = || ApiError::not_found("Import transfer not found");
    let id = Uuid::parse_str(id).map_err(|_| unknown())?;
    let person = board_user_id(actor);
    let found = state.store.import_transfer(&person, id).await?;
    found.ok_or_else(unknown)
}

/// See that its parts may be read or written now.
fn require_open_transfer(transfer: &ImportTransfer) -> Result<(), ApiError> {
    match transfer.status.as_str() {
        COMPLETED => Err(ApiError::conflict(
            "Import transfer has already been applied",
        )),
        APPLYING => Err(ApiError::conflict(
            "Import transfer apply is in progress; retry after it settles",
        )),
        CANCELLED => Err(expired()),
        _ => Ok(()),
    }
}

async fn declare(
    State(state): State<AppState>,
    actor: Actor,
    Json(said): Json<Declaration>,
) -> Result<Json<Value>, ApiError> {
    may(&state, &actor)?;
    said.check(state.config.import_zip_max_bytes)?;
    let person = board_user_id(&actor);
    let parts = said.parts.iter().map(|part| TransferPart {
        bytes: part.byte_size,
        sha256: part.sha256.clone(),
        is_here: false,
    });
    let parts: Vec<_> = parts.collect();
    let declared = Declared {
        person: &person,
        content_key: &said.key(),
        zip_sha256: &said.zip_sha256,
        total_bytes: said.total_bytes,
        parts: &parts,
    };
    let (id, gone) = state
        .store
        .declare_import_transfer(&declared, MOST_OPEN)
        .await?;
    let home = &state.config.paperclip_home;
    for id in gone {
        remove(home, id).await;
    }
    let transfer = own(&state, &actor, &id.to_string()).await?;
    let is_done = transfer.status == COMPLETED;
    let mut told = json!({
        "transferId": id,
        "status": transfer.status,
        "alreadyCompleted": is_done,
        "totalParts": transfer.part_count,
        "missingParts": missing(home, &transfer).await?,
    });
    if is_done {
        // Whoever brought it in may not see it any more.
        let company = transfer.company.filter(|id| actor.can_access_company(*id));
        told["company"] = match company {
            None => Value::Null,
            Some(company) => {
                let company = state.store.get_company(company).await?;
                json!({
                    "id": company.id,
                    "name": company.name,
                    "issuePrefix": company.issue_prefix,
                })
            }
        };
    }
    Ok(Json(told))
}

async fn look(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    may(&state, &actor)?;
    let transfer = own(&state, &actor, &id).await?;
    let missing = missing(&state.config.paperclip_home, &transfer).await?;
    let has = match transfer.status.as_str() {
        CANCELLED => 0,
        COMPLETED => transfer.part_count,
        _ => transfer.part_count - i64::try_from(missing.len()).unwrap_or_default(),
    };
    Ok(Json(json!({
        "transferId": transfer.id,
        "status": transfer.status,
        "totalParts": transfer.part_count,
        "completedParts": has,
        "missingParts": missing,
    })))
}

async fn take_part(
    State(state): State<AppState>,
    actor: Actor,
    Path((id, position)): Path<(String, String)>,
    body: Body,
) -> Result<Json<Value>, ApiError> {
    may(&state, &actor)?;
    let transfer = own(&state, &actor, &id).await?;
    require_open_transfer(&transfer)?;
    let part = position.parse::<usize>().ok().and_then(|position| {
        let part = transfer.parts.get(position)?;
        Some((position, part))
    });
    let (position, part) =
        part.ok_or_else(|| ApiError::not_found("Import transfer part not found"))?;
    let taken = |is_known: bool| {
        Json(json!({ "ok": true, "index": position, "alreadyCompleted": is_known }))
    };
    let home = &state.config.paperclip_home;
    if !missing(home, &transfer).await?.contains(&position) {
        return Ok(taken(true));
    }
    // One that failed takes parts again once it is declared again.
    if transfer.status == FAILED || !state.store.touch_import_transfer(transfer.id).await? {
        return Err(expired());
    }
    let writes = write_part(home, transfer.id, (position, part), body);
    let written = tokio::time::timeout(LONGEST_UPLOAD, writes).await;
    written.map_err(|_| ApiError::bad_request("The upload took too long"))??;
    let number = i64::try_from(position).unwrap_or(i64::MAX);
    if !state.store.part_of_import_came(transfer.id, number).await? {
        let now = own(&state, &actor, &id).await?;
        // An import reads the same bytes when it is there.
        if now.status == CANCELLED || now.status == COMPLETED {
            remove_part(home, transfer.id, position).await;
        }
        require_open_transfer(&now)?;
        return Err(expired());
    }
    Ok(taken(false))
}

/// The answer when not all parts are there.
fn lacks(missing: &[usize]) -> Response {
    let told = json!({ "error": "Import transfer is missing parts", "missingParts": missing });
    (StatusCode::CONFLICT, Json(told)).into_response()
}

/// What was uploaded, as if it had been sent at once.
async fn open(
    state: &AppState,
    transfer: &ImportTransfer,
    said: Bytes,
    room: OwnedSemaphorePermit,
) -> Result<Sent, ApiError> {
    let home = &state.config.paperclip_home;
    let Some(zip) = whole(home, transfer).await? else {
        state.store.empty_import_transfer(transfer.id).await?;
        remove(home, transfer.id).await;
        return Err(ApiError::validation(
            "Assembled import package failed verification; upload the transfer again",
        ));
    };
    let most = state.config.import_zip_max_bytes;
    let mut signature = Sha256::new();
    signature.update(&transfer.zip_sha256);
    signature.update(&said);
    let opens = move || {
        let said = std::str::from_utf8(&said);
        let said = said.map_err(|_| ApiError::bad_request("The request is not text"))?;
        with_zip(said_beside(said)?, &zip, most)
    };
    Ok(Sent {
        body: blocking(opens).await?,
        signature: hex(&signature.finalize()),
        room,
        transfer: None,
    })
}

async fn preview(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
    said: Bytes,
) -> Result<Response, ApiError> {
    may(&state, &actor)?;
    let transfer = own(&state, &actor, &id).await?;
    require_open_transfer(&transfer)?;
    let missing = missing(&state.config.paperclip_home, &transfer).await?;
    if !missing.is_empty() {
        return Ok(lacks(&missing));
    }
    let room = state.imports.room()?;
    let mut sent = open(&state, &transfer, said, room).await?;
    let target = target_of(&state, &actor, &mut sent.body, false).await?;
    let told = preview_of(&state, &actor, &target, &mut sent.body).await?;
    Ok(Json(told).into_response())
}

async fn apply(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
    Query(asked): Query<Asked>,
    said: Bytes,
) -> Result<Response, ApiError> {
    may(&state, &actor)?;
    let transfer = own(&state, &actor, &id).await?;
    require_open_transfer(&transfer)?;
    let missing = missing(&state.config.paperclip_home, &transfer).await?;
    if !missing.is_empty() {
        return Ok(lacks(&missing));
    }
    let room = state.imports.room()?;
    // Whoever asked may go away, and it is still given back.
    let works = async move {
        if !state.store.claim_import_transfer(transfer.id).await? {
            return Err(ApiError::conflict(
                "Import transfer apply is already in progress",
            ));
        }
        let (target, sent) = match prepare(&state, &actor, &transfer, said, room).await {
            Ok(prepared) => prepared,
            Err(err) => {
                let why = told_why(&err);
                state
                    .store
                    .release_import_transfer(transfer.id, &why)
                    .await?;
                return Err(err);
            }
        };
        go_on(state, actor, target, sent, asked.is_later()).await
    };
    to_the_end(works).await
}

/// All that has to be there before an import of an upload can begin.
async fn prepare(
    state: &AppState,
    actor: &Actor,
    transfer: &ImportTransfer,
    said: Bytes,
    room: OwnedSemaphorePermit,
) -> Result<(Target, Sent), ApiError> {
    let mut sent = open(state, transfer, said, room).await?;
    let target = target_of(state, actor, &mut sent.body, true).await?;
    sent.transfer = Some(transfer.id);
    Ok((target, sent))
}
