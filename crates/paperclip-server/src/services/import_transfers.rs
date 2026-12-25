//! The parts of packages that come in parts (P81; TS
//! `services/company-import-transfers.ts`). Each part is a file in
//! `import-transfers/<upload>/part-<n>` below the home of the server, until all
//! of them are brought in or nobody goes on with them.

use std::fs;
use std::io::{ErrorKind, Read};
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use axum::body::Body;
use axum::http::StatusCode;
use futures::StreamExt;
use paperclip_db::import_transfers::{ImportTransfer, TransferPart};
use serde_json::json;
use sha2::{Digest, Sha256};
use time::OffsetDateTime;
use tokio::io::AsyncWriteExt;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::AppState;
use crate::error::ApiError;
use crate::routes_company_import::{hex, next};
use crate::services::agent_files::blocking;

const FOLDER: &str = "import-transfers";
/// So long somebody may leave an upload before it goes.
const KEPT_FOR: time::Duration = time::Duration::DAY;
const LOOK_INTERVAL: Duration = Duration::from_secs(60 * 60);

fn folder(home: &Path, id: Uuid) -> PathBuf {
    home.join(FOLDER).join(id.to_string())
}

fn part_name(position: usize) -> String {
    format!("part-{position}")
}

fn trouble(err: &std::io::Error) -> ApiError {
    ApiError::internal(format!("the parts of an upload: {err}"))
}

/// The answer when an upload was ended meanwhile.
pub(crate) fn expired() -> ApiError {
    let message = "Import transfer expired — re-create it";
    ApiError::detailed(
        StatusCode::GONE,
        message,
        "import_transfer_expired",
        json!({}),
    )
}

/// Which parts are still needed: those that did not come, and those whose file
/// is not there any more as it was.
pub(crate) async fn missing(
    home: &Path,
    transfer: &ImportTransfer,
) -> Result<Vec<usize>, ApiError> {
    let (folder, parts) = (folder(home, transfer.id), transfer.parts.clone());
    let looks = move || {
        let is_missing = |(position, part): &(usize, &TransferPart)| {
            let there = fs::symlink_metadata(folder.join(part_name(*position)));
            let size = there
                .ok()
                .filter(fs::Metadata::is_file)
                .map(|file| file.len());
            !part.is_here || size.and_then(|size| i64::try_from(size).ok()) != Some(part.bytes)
        };
        let parts = parts.iter().enumerate();
        Ok(parts
            .filter(is_missing)
            .map(|(position, _)| position)
            .collect())
    };
    blocking(looks).await
}

/// A file that goes away again unless it gets its name.
struct Draft(PathBuf);

impl Drop for Draft {
    fn drop(&mut self) {
        // It is not there when it was moved.
        if let Err(err) = fs::remove_file(&self.0)
            && err.kind() != ErrorKind::NotFound
        {
            tracing::warn!(%err, "a part of an upload is left");
        }
    }
}

/// Write one part while it comes. It is only taken when it is as it was said to
/// be.
pub(crate) async fn write_part(
    home: &Path,
    id: Uuid,
    (position, part): (usize, &TransferPart),
    body: Body,
) -> Result<(), ApiError> {
    let folder = folder(home, id);
    let makes = folder.clone();
    let made = tokio::task::spawn_blocking(move || {
        let mut builder = fs::DirBuilder::new();
        builder.recursive(true).mode(0o700).create(makes)
    });
    let made = made
        .await
        .map_err(|err| ApiError::internal(err.to_string()))?;
    made.map_err(|err| trouble(&err))?;
    let draft = Draft(folder.join(format!("{}.{}", part_name(position), Uuid::new_v4())));
    let file = tokio::fs::File::create_new(&draft.0).await;
    let mut file = file.map_err(|err| trouble(&err))?;
    let most = usize::try_from(part.bytes).unwrap_or_default();
    let (mut size, mut hash) = (0, Sha256::new());
    let mut comes = body.into_data_stream();
    while let Some(some) = next(comes.next()).await? {
        let some = some.map_err(|_| ApiError::bad_request("The upload is not complete"))?;
        size += some.len();
        if size > most {
            break;
        }
        hash.update(&some);
        file.write_all(&some).await.map_err(|err| trouble(&err))?;
    }
    if size != most {
        return Err(ApiError::validation(format!(
            "Part {position} is not {most} bytes long, as it was declared"
        )));
    }
    if hex(&hash.finalize()) != part.sha256 {
        return Err(ApiError::validation(format!(
            "Part {position} content does not match its declared sha256"
        )));
    }
    file.flush().await.map_err(|err| trouble(&err))?;
    drop(file);
    let named = tokio::fs::rename(&draft.0, folder.join(part_name(position))).await;
    named.map_err(|err| trouble(&err))
}

/// Forget a part that nobody takes any more.
pub(crate) async fn remove_part(home: &Path, id: Uuid, position: usize) {
    drop(Draft(folder(home, id).join(part_name(position))));
}

/// All parts as the zip file that they were. `None` when together they are
/// something else.
pub(crate) async fn whole(
    home: &Path,
    transfer: &ImportTransfer,
) -> Result<Option<Vec<u8>>, ApiError> {
    let folder = folder(home, transfer.id);
    let (count, hash) = (transfer.parts.len(), transfer.zip_sha256.clone());
    let size = usize::try_from(transfer.total_bytes).unwrap_or_default();
    let reads = move || {
        let mut all = Vec::with_capacity(size);
        for position in 0..count {
            let file = fs::File::open(folder.join(part_name(position)));
            let read = file.and_then(|file| {
                // Never more than was declared.
                let left = u64::try_from(size - all.len()).unwrap_or_default();
                file.take(left + 1).read_to_end(&mut all)
            });
            match read {
                Ok(_) if all.len() <= size => {}
                Ok(_) => return Ok(None),
                Err(err) if err.kind() == ErrorKind::NotFound => {
                    return Err(ApiError::conflict(
                        "The upload changed meanwhile. See how it stands and try again.",
                    ));
                }
                Err(err) => return Err(trouble(&err)),
            }
        }
        let is_whole = all.len() == size && hex(&Sha256::digest(&all)) == hash;
        Ok(is_whole.then_some(all))
    };
    blocking(reads).await
}

/// Take all parts of one away. What cannot be removed now is found later.
pub(crate) async fn remove(home: &Path, id: Uuid) {
    let folder = folder(home, id);
    let removed = tokio::fs::remove_dir_all(&folder).await;
    if let Err(err) = removed
        && err.kind() != ErrorKind::NotFound
    {
        tracing::warn!(%id, %err, "the parts of an upload are left");
    }
}

/// Finish with an upload after its import: without a reason it was brought in,
/// and else it can be tried again.
pub(crate) async fn settle(state: &AppState, id: Uuid, why_not: Option<&str>) {
    let Some(why) = why_not else {
        return remove(&state.config.paperclip_home, id).await;
    };
    if let Err(err) = state.store.release_import_transfer(id, why).await {
        tracing::error!(%id, %err, "an upload is held until the server starts again");
    }
}

/// End uploads that nobody went on with, and take away the parts of all that are
/// over.
async fn sweep(state: &AppState) -> Result<(), ApiError> {
    let since = OffsetDateTime::now_utc() - KEPT_FOR;
    state.store.cancel_idle_import_transfers(since).await?;
    let home = &state.config.paperclip_home;
    let root = home.join(FOLDER);
    // Looked at first, as an upload that begins meanwhile is not over.
    let there = blocking(move || {
        let folders = match fs::read_dir(root) {
            Ok(folders) => folders,
            Err(err) if err.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
            Err(err) => return Err(trouble(&err)),
        };
        let names = folders.filter_map(|one| one.ok()?.file_name().into_string().ok());
        // Something else there is not ours.
        Ok(names
            .filter_map(|name| Uuid::parse_str(&name).ok())
            .collect())
    });
    let there: Vec<Uuid> = there.await?;
    let open = state.store.open_import_transfers().await?;
    for id in there.into_iter().filter(|id| !open.contains(id)) {
        remove(home, id).await;
    }
    Ok(())
}

/// See to uploads that nobody goes on with, until the server ends.
pub async fn watch(state: AppState, shutdown: CancellationToken) {
    match state.store.release_import_transfers().await {
        Ok(0) => {}
        Ok(count) => tracing::warn!(count, "imports ended with the server before they were done"),
        Err(err) => tracing::error!(%err, "uploads may be held by imports that are gone"),
    }
    loop {
        if let Err(err) = sweep(&state).await {
            tracing::warn!(%err, "uploads that nobody goes on with are left");
        }
        tokio::select! {
            () = tokio::time::sleep(LOOK_INTERVAL) => {}
            () = shutdown.cancelled() => return,
        }
    }
}

#[cfg(test)]
mod tests {
    use paperclip_db::import_transfers::Declared;

    use super::*;
    use crate::config::Config;

    #[tokio::test]
    async fn only_what_somebody_may_go_on_with_is_kept() {
        let home = std::env::temp_dir().canonicalize().unwrap();
        let home = home.join(format!("paperclip-p81-{}", Uuid::new_v4()));
        let of = home.to_string_lossy().into_owned();
        let config = Config::from_getter(|key| (key == "PAPERCLIP_HOME").then(|| of.clone()));
        let store = paperclip_db::Store::connect_memory().await.unwrap();
        let state = AppState::new(store.clone(), config.unwrap());
        // There is no folder yet.
        sweep(&state).await.unwrap();
        let part = TransferPart {
            bytes: 2,
            sha256: hex(&Sha256::digest("hi")),
            is_here: false,
        };
        let declared = Declared {
            person: "ann",
            content_key: "k",
            zip_sha256: &part.sha256,
            total_bytes: 2,
            parts: std::slice::from_ref(&part),
        };
        let (id, _) = store.declare_import_transfer(&declared, 3).await.unwrap();
        for wrong in ["h", "ho", "hi!"] {
            let written = write_part(&home, id, (0, &part), Body::from(wrong)).await;
            assert_eq!(written.unwrap_err().status().as_u16(), 422);
        }
        assert_eq!(fs::read_dir(folder(&home, id)).unwrap().count(), 0);
        write_part(&home, id, (0, &part), Body::from("hi"))
            .await
            .unwrap();
        let found = async || store.import_transfer("ann", id).await.unwrap().unwrap();
        assert_eq!(missing(&home, &found().await).await.unwrap(), [0]);
        store.part_of_import_came(id, 0).await.unwrap();
        assert!(missing(&home, &found().await).await.unwrap().is_empty());
        let all = whole(&home, &found().await).await.unwrap();
        assert_eq!(all.as_deref(), Some(&b"hi"[..]));
        fs::write(folder(&home, id).join("part-0"), "ho").unwrap();
        assert_eq!(whole(&home, &found().await).await.unwrap(), None);
        fs::write(folder(&home, id).join("part-0"), "more").unwrap();
        assert_eq!(whole(&home, &found().await).await.unwrap(), None);
        assert_eq!(missing(&home, &found().await).await.unwrap(), [0]);

        let other = folder(&home, Uuid::new_v4());
        fs::create_dir(&other).unwrap();
        let mine = home.join(FOLDER).join("notes");
        fs::create_dir(&mine).unwrap();
        sweep(&state).await.unwrap();
        assert!(!other.exists() && mine.exists() && folder(&home, id).exists());
        let later = OffsetDateTime::now_utc() + KEPT_FOR;
        store.cancel_idle_import_transfers(later).await.unwrap();
        sweep(&state).await.unwrap();
        assert!(!folder(&home, id).exists());
        fs::remove_dir_all(&home).unwrap();
    }
}
