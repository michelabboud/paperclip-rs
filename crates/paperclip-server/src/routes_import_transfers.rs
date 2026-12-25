//! Packages that come in parts, so that an upload goes on where a broken
//! connection stopped it (P81). Mirrors `/companies/import/transfers` of TS
//! `routes/companies.ts`.

use std::time::Duration;

use axum::Json;
use axum::body::Body;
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
    Asked, LARGEST_META, LONGEST_UPLOAD, Sent, go_on, hex, may_import, read_body, said_beside,
    show, too_large, with_zip,
};
use crate::routes_issues::board_user_id;
use crate::routes_portability::{Target, target_of};
use crate::services::agent_files::{blocking, to_the_end};
use crate::services::import_transfers::{
    expired, missing, pass_over, remove, remove_part, settle, whole, write_part,
};

const MOST_PARTS: usize = 4096;
const LARGEST_PART: i64 = 64 * 1024 * 1024;
/// How large the list of so many parts gets.
const LARGEST_DECLARATION: usize = 2 * 1024 * 1024;
/// What is said beside an upload is short, and holds room for a package.
const LONGEST_SAYING: Duration = Duration::from_secs(60);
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
    may_import(&state, &actor)?;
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
    may_import(&state, &actor)?;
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
    may_import(&state, &actor)?;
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
        let reads = tokio::time::timeout(LONGEST_UPLOAD, pass_over(part, body)).await;
        reads.map_err(|_| ApiError::bad_request("The upload took too long"))??;
        return Ok(taken(true));
    }
    // One that failed takes parts again once it is declared again.
    if transfer.status == FAILED || !state.store.touch_import_transfer(transfer.id).await? {
        return Err(expired());
    }
    let person = board_user_id(&actor);
    let uploads = &state.imports.uploads;
    let writing = uploads.write(&person, (transfer.id, position))?;
    let writes = write_part(home, transfer.id, (position, part), body);
    let written = tokio::select! {
        written = tokio::time::timeout(LONGEST_UPLOAD, writes) => written,
        () = writing.stopped() => {
            return Err(ApiError::conflict("The same part is being sent once more"));
        }
    };
    let written = written.map_err(|_| ApiError::bad_request("The upload took too long"));
    if let Err(err) = written.flatten() {
        // The files go when an upload ends.
        require_open_transfer(&own(&state, &actor, &id).await?)?;
        return Err(err);
    }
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

/// What is said beside an upload. It is only read once there is room for it.
async fn said_in(body: Body) -> Result<Vec<u8>, ApiError> {
    let read = tokio::time::timeout(LONGEST_SAYING, read_body(body, LARGEST_META)).await;
    let read = read.map_err(|_| ApiError::bad_request("The request took too long"))??;
    read.ok_or_else(|| ApiError::PayloadTooLarge("The request is too large".to_owned()))
}

/// What was uploaded, as if it had been sent at once.
async fn open(
    state: &AppState,
    transfer: &ImportTransfer,
    said: Vec<u8>,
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
    body: Body,
) -> Result<Response, ApiError> {
    may_import(&state, &actor)?;
    let transfer = own(&state, &actor, &id).await?;
    require_open_transfer(&transfer)?;
    let missing = missing(&state.config.paperclip_home, &transfer).await?;
    if !missing.is_empty() {
        return Ok(lacks(&missing));
    }
    let room = state.imports.room()?;
    let said = said_in(body).await?;
    // The room stays taken for as long as something is done, also when whoever
    // asked is gone.
    let shows = async move {
        let mut sent = match open(&state, &transfer, said, room).await {
            Ok(sent) => sent,
            Err(err) => {
                // The files go when an upload ends.
                require_open_transfer(&own(&state, &actor, &id).await?)?;
                return Err(err);
            }
        };
        let target = target_of(&state, &actor, &mut sent.body, false).await?;
        show(&state, &actor, &target, sent.body, sent.room).await
    };
    to_the_end(shows).await
}

async fn apply(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
    Query(asked): Query<Asked>,
    body: Body,
) -> Result<Response, ApiError> {
    may_import(&state, &actor)?;
    let transfer = own(&state, &actor, &id).await?;
    require_open_transfer(&transfer)?;
    let missing = missing(&state.config.paperclip_home, &transfer).await?;
    if !missing.is_empty() {
        return Ok(lacks(&missing));
    }
    let room = state.imports.room()?;
    let said = said_in(body).await?;
    // Whoever asked may go away, and it is still given back.
    let works = async move {
        let held = || ApiError::conflict("Import transfer apply is already in progress");
        let applying = state.imports.uploads.apply(transfer.id).ok_or_else(held)?;
        if !state.store.claim_import_transfer(transfer.id).await? {
            return Err(held());
        }
        let prepared = prepare(&state, &actor, &transfer, said, room).await;
        let (target, mut sent) = match prepared {
            Ok(prepared) => prepared,
            Err(err) => {
                settle(&state, transfer.id, Some(&err.told())).await;
                return Err(err);
            }
        };
        sent.transfer = Some(applying);
        go_on(state, actor, target, sent, asked.is_later()).await
    };
    to_the_end(works).await
}

/// All that has to be there before an import of an upload can begin.
async fn prepare(
    state: &AppState,
    actor: &Actor,
    transfer: &ImportTransfer,
    said: Vec<u8>,
    room: OwnedSemaphorePermit,
) -> Result<(Target, Sent), ApiError> {
    let mut sent = open(state, transfer, said, room).await?;
    let target = target_of(state, actor, &mut sent.body, true).await?;
    Ok((target, sent))
}

#[cfg(test)]
mod tests {
    use futures::StreamExt;

    use super::*;
    use crate::auth::BoardSource;
    use crate::routes_company_import::tests::{Server, files_in, zipped};

    const SIZE: usize = 200;

    fn hash(bytes: &[u8]) -> String {
        hex(&Sha256::digest(bytes))
    }

    fn declaration(zip: &[u8]) -> Value {
        let part = |(index, part): (usize, &[u8])| json!({ "index": index, "byteSize": part.len(), "sha256": hash(part) });
        let parts: Vec<_> = zip.chunks(SIZE).enumerate().map(part).collect();
        json!({
            "totalBytes": zip.len(), "zipSha256": hash(zip), "partSizeBytes": SIZE, "parts": parts,
        })
    }

    async fn puts(server: &Server, id: &str, position: usize, part: &[u8]) -> (u16, Value) {
        let path = format!("/transfers/{id}/parts/{position}");
        let kind = "application/octet-stream";
        server.asks("PUT", &path, kind, part.to_vec()).await
    }

    async fn uploads(server: &Server, zip: &[u8]) -> String {
        let (status, told) = server.sends_json("/transfers", &declaration(zip)).await;
        assert_eq!(status, 200, "{told}");
        let id = told["transferId"].as_str().unwrap().to_owned();
        for (position, part) in zip.chunks(SIZE).enumerate() {
            let (status, told) = puts(server, &id, position, part).await;
            assert_eq!(status, 200, "{told}");
        }
        id
    }

    #[tokio::test]
    async fn an_upload_goes_on_and_is_brought_in_once() {
        let server = Server::new(&[]).await;
        let zip = zipped();
        let count = zip.chunks(SIZE).count();
        assert!(count > 2);
        let (_, told) = server.sends_json("/transfers", &declaration(&zip)).await;
        assert_eq!(told["status"], "running");
        assert_eq!(told["missingParts"].as_array().unwrap().len(), count);
        let id = told["transferId"].as_str().unwrap();
        let (status, told) = puts(&server, id, 0, &zip[..SIZE]).await;
        assert_eq!((status, &told["alreadyCompleted"]), (200, &json!(false)));
        assert_eq!(puts(&server, id, 0, b"").await.1["alreadyCompleted"], true);
        assert_eq!(puts(&server, id, 1, &zip[..SIZE]).await.0, 422);
        assert_eq!(puts(&server, id, count, b"x").await.0, 404);
        // The connection breaks, and somebody begins again.
        let (_, told) = server.sends_json("/transfers", &declaration(&zip)).await;
        assert_eq!(told["transferId"], id);
        assert_eq!(told["missingParts"][0], 1);
        let target = json!({ "target": { "mode": "new_company" } });
        let (preview, apply) = (
            format!("/transfers/{id}/preview"),
            format!("/transfers/{id}/apply"),
        );
        for path in [&preview, &apply] {
            let (status, told) = server.sends_json(path, &target).await;
            assert_eq!((status, &told["missingParts"][0]), (409, &json!(1)));
        }
        assert_eq!(uploads(&server, &zip).await, id);
        let look = format!("/transfers/{id}");
        let told = server.asks("GET", &look, "", "").await.1;
        assert_eq!(
            (&told["completedParts"], &told["missingParts"]),
            (&json!(count), &json!([]))
        );

        let (status, told) = server.sends_json(&preview, &target).await;
        assert_eq!(
            (status, &told["targetCompanyName"]),
            (200, &json!("Moon")),
            "{told}"
        );
        // What is wrong with an import does not take the parts away.
        let wrong = json!({ "target": { "mode": "new_company" }, "include": { "agents": 1 } });
        assert_eq!(server.sends_json(&apply, &wrong).await.0, 422);
        assert_eq!(server.sends_json(&apply, &json!({})).await.0, 422);
        let store = &server.state.store;
        assert!(store.list_companies().await.unwrap().is_empty());
        let (status, told) = server.sends_json(&apply, &target).await;
        assert_eq!(status, 200, "{told}");
        assert!(!server.home.join("import-transfers").join(id).exists());
        assert_eq!(server.sends_json(&apply, &target).await.0, 409);
        assert_eq!(puts(&server, id, 0, &zip[..SIZE]).await.0, 409);
        let (_, told) = server.sends_json("/transfers", &declaration(&zip)).await;
        assert_eq!(
            (&told["alreadyCompleted"], &told["company"]["name"]),
            (&json!(true), &json!("Moon"))
        );
        assert_eq!(store.list_companies().await.unwrap().len(), 1);
    }

    fn person(user_id: Uuid) -> Actor {
        Actor::Board {
            user_id,
            source: BoardSource::Session,
            company_scope: None,
            instance_admin: true,
            memberships: vec![],
            read_only_companies: vec![],
            read_only: false,
            restricted_key: false,
        }
    }

    #[tokio::test]
    async fn who_sends_a_part_again_stops_the_first() {
        let server = Server::new(&[]).await;
        let zip = zipped();
        let (_, told) = server.sends_json("/transfers", &declaration(&zip)).await;
        let id = told["transferId"].as_str().unwrap();
        let begins = futures::stream::iter([Ok::<_, std::io::Error>(zip[..9].to_vec())]);
        let body = Body::from_stream(begins.chain(futures::stream::pending()));
        let at = Path((id.to_owned(), "0".to_owned()));
        let first = take_part(State(server.state.clone()), person(Uuid::nil()), at, body);
        let first = tokio::spawn(first);
        let folder = server.home.join("import-transfers").join(id);
        while !folder.exists() || files_in(&folder) == 0 {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        assert_eq!(puts(&server, id, 0, &zip[..SIZE]).await.0, 200);
        let stopped = first.await.unwrap();
        assert_eq!(stopped.unwrap_err().status().as_u16(), 409);
        assert_eq!(files_in(&folder), 1);
    }

    #[tokio::test]
    async fn a_large_part_comes_and_an_ended_upload_says_so() {
        let server = Server::new(&[]).await;
        // More than a request may have elsewhere here.
        let large = vec![7; LARGEST_META + 1];
        let mut ids = Vec::new();
        for less in 0..=MOST_OPEN {
            let part = &large[less..];
            let said = json!({
                "totalBytes": part.len(), "zipSha256": hash(part), "partSizeBytes": LARGEST_PART,
                "parts": [{ "index": 0, "byteSize": part.len(), "sha256": hash(part) }],
            });
            let (status, told) = server.sends_json("/transfers", &said).await;
            assert_eq!(status, 200, "{told}");
            ids.push(told["transferId"].as_str().unwrap().to_owned());
            // So that the first is the oldest.
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        assert_eq!(puts(&server, &ids[1], 0, &large[1..]).await.0, 200);
        assert_eq!(puts(&server, &ids[0], 0, &large).await.0, 410);
        let look = format!("/transfers/{}", ids[0]);
        let told = server.asks("GET", &look, "", "").await.1;
        assert_eq!(told["status"], "cancelled");
        assert_eq!(told["missingParts"], json!([0]));
    }

    #[tokio::test]
    async fn it_can_go_on_after_the_request() {
        let server = Server::new(&[]).await;
        let id = uploads(&server, &zipped()).await;
        let target = json!({ "target": { "mode": "new_company" } });
        let path = format!("/transfers/{id}/apply?async=1");
        let (status, told) = server.sends_json(&path, &target).await;
        assert_eq!(status, 202, "{told}");
        let job = format!("/jobs/{}", told["job"]["id"].as_str().unwrap());
        assert_eq!(server.ended(&job).await["job"]["status"], "succeeded");
        let told = server
            .asks("GET", &format!("/transfers/{id}"), "", "")
            .await
            .1;
        assert_eq!(told["status"], "completed");
        // Its agents have theirs, and nothing else is left.
        assert_eq!(files_in(&server.home.join("import-transfers")), 0);
    }

    #[tokio::test]
    async fn only_whoever_began_it_finds_it() {
        let server = Server::new(&[]).await;
        let id = uploads(&server, &zipped()).await;
        assert!(own(&server.state, &person(Uuid::nil()), &id).await.is_ok());
        let other = own(&server.state, &person(Uuid::new_v4()), &id).await;
        assert_eq!(other.unwrap_err().status().as_u16(), 404);
        for path in ["/transfers/x", "/transfers/..%2f..%2fx"] {
            assert_eq!(server.asks("GET", path, "", "").await.0, 404);
        }
    }

    #[tokio::test]
    async fn what_was_declared_wrongly_is_refused() {
        let server = Server::new(&[("PAPERCLIP_IMPORT_ZIP_MAX_BYTES", "2000")]).await;
        let good = declaration(&[7; 500]);
        let changes: [(&str, Value); 8] = [
            ("/totalBytes", json!(501)),
            ("/totalBytes", json!(-1)),
            ("/totalBytes", json!(2001)),
            ("/partSizeBytes", json!(LARGEST_PART + 1)),
            ("/partSizeBytes", json!(100)),
            ("/zipSha256", json!("../../../../etc/passwd")),
            ("/parts/1/index", json!(2)),
            ("/parts", json!([])),
        ];
        for (at, wrong) in changes {
            let mut said = good.clone();
            *said.pointer_mut(at).unwrap() = wrong;
            assert_eq!(server.sends_json("/transfers", &said).await.0, 422, "{at}");
        }
        // Each part is right, but not what they are together.
        let mut said = good.clone();
        said["zipSha256"] = json!(hash(b"other"));
        let (_, told) = server.sends_json("/transfers", &said).await;
        let id = told["transferId"].as_str().unwrap();
        for (position, part) in [7; 500].chunks(SIZE).enumerate() {
            assert_eq!(puts(&server, id, position, part).await.0, 200);
        }
        let path = format!("/transfers/{id}/apply");
        assert_eq!(server.sends_json(&path, &json!({})).await.0, 422);
        let (status, told) = server.sends_json(&path, &json!({})).await;
        assert_eq!(
            (status, told["missingParts"].as_array().unwrap().len()),
            (409, 3)
        );
    }
}
