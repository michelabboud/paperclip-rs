//! The parts of packages that come in parts (P81; TS
//! `services/company-import-transfers.ts`). Each part is a file in
//! `import-transfers/<upload>/part-<n>` below the home of the server, until all
//! of them are brought in or nobody goes on with them.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{ErrorKind, Read};
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use axum::body::Body;
use axum::http::StatusCode;
use futures::StreamExt;
use paperclip_db::import_transfers::{CANCELLED, ImportTransfer, TransferPart};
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
/// When the database was busy.
const LOOK_AGAIN: Duration = Duration::from_secs(60);
/// An ended one is remembered for so long.
const REMEMBERED_FOR: time::Duration = time::Duration::days(30);
/// Nobody writes a part for so long.
const DRAFT_IS_LEFT: Duration = Duration::from_secs(60 * 60);
/// Parts that one person sends at the same time.
const MOST_WRITERS: usize = 8;
/// How long to wait before an upload is given back once more, when the database
/// is busy.
const WAITS: [Duration; 5] = [
    Duration::from_secs(1),
    Duration::from_secs(2),
    Duration::from_secs(4),
    Duration::from_secs(8),
    Duration::from_secs(16),
];

#[derive(Debug)]
struct Writer {
    person: String,
    number: u64,
    stop: CancellationToken,
}

#[derive(Debug, Default)]
struct Writers {
    began: u64,
    now: HashMap<(Uuid, usize), Writer>,
}

/// What this server does with uploads just now.
#[derive(Debug, Default)]
pub(crate) struct Uploads {
    writers: Mutex<Writers>,
    applying: Mutex<HashSet<Uuid>>,
}

fn locked<T>(of: &Mutex<T>) -> MutexGuard<'_, T> {
    of.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The one that may write a part, until it is dropped.
pub(crate) struct Writing {
    uploads: Arc<Uploads>,
    of: (Uuid, usize),
    number: u64,
    stop: CancellationToken,
}

impl Writing {
    /// Until somebody else sends the same part.
    pub(crate) async fn stopped(&self) {
        self.stop.cancelled().await;
    }
}

impl Drop for Writing {
    fn drop(&mut self) {
        let mut writers = locked(&self.uploads.writers);
        let writer = writers.now.get(&self.of);
        if writer.is_some_and(|writer| writer.number == self.number) {
            writers.now.remove(&self.of);
        }
    }
}

/// An upload that is brought in, until this is dropped.
pub(crate) struct Applying {
    uploads: Arc<Uploads>,
    pub id: Uuid,
}

impl Drop for Applying {
    fn drop(&mut self) {
        locked(&self.uploads.applying).remove(&self.id);
    }
}

impl Uploads {
    /// Begin to write a part. Whoever sends it again stops the one that sent it
    /// before, as that connection may be broken without anybody noticing. So
    /// each part is only written once at a time, and a person writes few.
    pub(crate) fn write(
        self: &Arc<Self>,
        person: &str,
        of: (Uuid, usize),
    ) -> Result<Writing, ApiError> {
        let mut writers = locked(&self.writers);
        let others = writers.now.iter().filter(|(part, _)| **part != of);
        let others = others.filter(|(_, writer)| writer.person == person);
        if others.count() >= MOST_WRITERS {
            return Err(ApiError::TooManyRequests(
                "Too many parts are being sent. Try again in a moment.".to_owned(),
            ));
        }
        writers.began += 1;
        let (number, stop) = (writers.began, CancellationToken::new());
        let writer = Writer {
            person: person.to_owned(),
            number,
            stop: stop.clone(),
        };
        if let Some(before) = writers.now.insert(of, writer) {
            before.stop.cancel();
        }
        Ok(Writing {
            uploads: Arc::clone(self),
            of,
            number,
            stop,
        })
    }

    /// Say that one is brought in. None when it is already.
    pub(crate) fn apply(self: &Arc<Self>, id: Uuid) -> Option<Applying> {
        locked(&self.applying).insert(id).then(|| Applying {
            uploads: Arc::clone(self),
            id,
        })
    }

    fn is_applying(&self, id: Uuid) -> bool {
        locked(&self.applying).contains(&id)
    }
}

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
    if transfer.status == CANCELLED {
        return Ok((0..usize::try_from(transfer.part_count).unwrap_or_default()).collect());
    }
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

/// Read a part that is there already, so that whoever sends it hears the answer.
pub(crate) async fn pass_over(part: &TransferPart, body: Body) -> Result<(), ApiError> {
    let mut left = usize::try_from(part.bytes).unwrap_or_default();
    let mut comes = body.into_data_stream();
    while let Some(Ok(some)) = next(comes.next()).await? {
        let Some(less) = left.checked_sub(some.len()) else {
            break;
        };
        left = less;
    }
    Ok(())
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
    for wait in WAITS {
        let Err(err) = state.store.release_import_transfer(id, why).await else {
            return;
        };
        tracing::warn!(%id, %err, "an upload is not given back yet");
        tokio::time::sleep(wait).await;
    }
    if let Err(err) = state.store.release_import_transfer(id, why).await {
        // `sweep` finds it.
        tracing::error!(%id, %err, "an upload is held for up to an hour");
    }
}

/// Whether a file is a part that somebody stopped writing, such as a server that
/// was killed.
fn is_left(file: &fs::DirEntry) -> bool {
    let name = file.file_name();
    let is_draft = name.to_str().and_then(|name| name.split_once('.'));
    let is_draft = is_draft.is_some_and(|(_, id)| Uuid::parse_str(id).is_ok());
    let changed = file.metadata().and_then(|file| file.modified());
    let age = changed.ok().and_then(|at| at.elapsed().ok());
    is_draft && age.is_some_and(|age| age > DRAFT_IS_LEFT)
}

/// Give back what no import holds any more. It brought nothing in, or it would
/// be completed.
async fn give_back(state: &AppState) -> Result<(), ApiError> {
    for (id, since) in state.store.applying_import_transfers().await? {
        if !state.imports.uploads.is_applying(id)
            && state.store.release_left_import_transfer(id, &since).await?
        {
            tracing::warn!(%id, "an import ended before it was done");
        }
    }
    Ok(())
}

/// End uploads that nobody went on with, and take away the parts of all that are
/// over.
async fn sweep(state: &AppState) -> Result<(), ApiError> {
    // What cannot be given back now does not keep the rest from being tidied up.
    let given = give_back(state).await;
    let now = OffsetDateTime::now_utc();
    let store = &state.store;
    store.cancel_idle_import_transfers(now - KEPT_FOR).await?;
    store.forget_import_transfers(now - REMEMBERED_FOR).await?;
    let home = &state.config.paperclip_home;
    let root = home.join(FOLDER);
    // Looked at first, as an upload that begins meanwhile is not over.
    let there = blocking(move || {
        let folders = match fs::read_dir(&root) {
            Ok(folders) => folders,
            Err(err) if err.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
            Err(err) => return Err(trouble(&err)),
        };
        let names = folders.filter_map(|one| one.ok()?.file_name().into_string().ok());
        // Something else there is not ours.
        let ids: Vec<Uuid> = names
            .filter_map(|name| Uuid::parse_str(&name).ok())
            .collect();
        for id in &ids {
            // One that goes meanwhile has nothing left.
            let files = fs::read_dir(root.join(id.to_string()))
                .into_iter()
                .flatten();
            for file in files.flatten().filter(is_left) {
                drop(Draft(file.path()));
            }
        }
        Ok(ids)
    });
    let there: Vec<Uuid> = there.await?;
    let open = state.store.open_import_transfers().await?;
    for id in there.into_iter().filter(|id| !open.contains(id)) {
        remove(home, id).await;
    }
    given
}

/// See to uploads that nobody goes on with, until the server ends.
pub async fn watch(state: AppState, shutdown: CancellationToken) {
    loop {
        let mut next = LOOK_INTERVAL;
        if let Err(err) = sweep(&state).await {
            tracing::warn!(%err, "uploads that nobody goes on with are left");
            next = LOOK_AGAIN;
        }
        tokio::select! {
            () = tokio::time::sleep(next) => {}
            () = shutdown.cancelled() => return,
        }
    }
}

#[cfg(test)]
mod tests {
    use paperclip_db::import_transfers::Declared;

    use super::*;
    use crate::config::Config;

    #[test]
    fn a_part_is_only_written_once_at_a_time() {
        let uploads = Arc::new(Uploads::default());
        let of = (Uuid::new_v4(), 0);
        let first = uploads.write("ann", of).unwrap();
        let second = uploads.write("ann", of).unwrap();
        assert!(first.stop.is_cancelled() && !second.stop.is_cancelled());
        // The one that was stopped does not end the other.
        drop(first);
        let more = (1..MOST_WRITERS).map(|position| uploads.write("ann", (of.0, position)));
        let more: Vec<_> = more.collect::<Result<_, _>>().unwrap();
        let too_many = uploads.write("ann", (Uuid::new_v4(), 0));
        assert_eq!(too_many.err().unwrap().status().as_u16(), 429);
        assert!(uploads.write("ben", (Uuid::new_v4(), 0)).is_ok());
        drop(uploads.write("ann", of).unwrap());
        assert!(second.stop.is_cancelled());
        drop((second, more));
        assert!(locked(&uploads.writers).now.is_empty());
    }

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

        // A server was killed while it wrote one, and another is written now.
        let [left, new] = [(); 2].map(|()| {
            let name = format!("part-0.{}", Uuid::new_v4());
            folder(&home, id).join(name)
        });
        for draft in [&left, &new] {
            fs::write(draft, "h").unwrap();
        }
        let old = std::time::SystemTime::now() - DRAFT_IS_LEFT - Duration::from_secs(1);
        let file = fs::File::options().write(true).open(&left).unwrap();
        file.set_modified(old).unwrap();
        sweep(&state).await.unwrap();
        assert!(!left.exists() && new.exists());
        // Only an import that still runs keeps it.
        assert!(store.claim_import_transfer(id).await.unwrap());
        let applying = state.imports.uploads.apply(id).unwrap();
        assert!(state.imports.uploads.apply(id).is_none());
        sweep(&state).await.unwrap();
        assert_eq!(found().await.status, "applying");
        drop(applying);
        sweep(&state).await.unwrap();
        assert_eq!(found().await.status, "failed");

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
