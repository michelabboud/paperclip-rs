//! Each run works in a copy of its agent's files, `AGENT_HOME` (P16 step 4).
//! When it ends, what it changed goes back to the files of the agent, if
//! whom it worked for may change them. Mirrors TS
//! `agent-directory-working-copies.ts` for runs on this server.
//!
//! Different from TS: instructions that somebody changed while the run
//! worked are not overwritten. The run's text is kept for a person to settle.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::Duration;

use paperclip_db::Store;
use paperclip_db::agent_file_copies::{CopyEnd, CopyState, FileCopy, FileHashes};
use paperclip_db::agent_file_history::{FileSaved, FileWriter};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::agent_file_edits::own_path;
use super::agent_files::{
    FileError, Folder, Leaving, MAX_TEXT_BYTES, blocking, file_path, require_limits,
};
use super::agent_instructions::{Owner, Place};
use super::authorization::agent_person;
use super::project_checkout::RunHost;
use super::run_skills;
use super::secrets::SecretProvider;
use super::trust_preset::agent_has_standard_trust;
use crate::error::ApiError;
use crate::routes_access::person_may;

const LOOK_EVERY: Duration = Duration::from_secs(5 * 60);
/// How often to try before the changes of a run are given up.
const TRIES: usize = 3;
/// How long a copy stays that could not be saved.
const KEPT_FOR: Duration = Duration::from_secs(7 * 24 * 60 * 60);
/// Whether each file of a copy is on the disk before the next one. Where all
/// can be at once, they are at the end.
const LASTING: bool = !cfg!(target_os = "linux");
const SAVE_FAILED: &str = "AGENT_FILES_SAVE_FAILED";
/// Files with an entry of their own in the feed for one run.
const MOST_NOTED: usize = 200;

/// Whether an agent may change its own files while it works for this person
/// (TS `authorizeInstructionCommit`). Its task can rule it out.
pub(crate) async fn may_save_own(
    store: &Store,
    is_local_trusted: bool,
    (company_id, agent_id): (Uuid, Uuid),
    run_id: Option<Uuid>,
    works_for: &str,
) -> Result<bool, ApiError> {
    if let Some(run) = run_id
        && !store.rules_of_run(run).await?.keeps_agent_files
    {
        return Ok(false);
    }
    let person_can = match agent_person(works_for) {
        Some(person) => person_may(store, company_id, &person, "agents:configure").await?,
        // The one user of an installation without sign-in, also for runs
        // that say nobody. A name that is no user is somebody else.
        None => is_local_trusted && ["", "local-board", "unknown"].contains(&works_for),
    };
    Ok(person_can && agent_has_standard_trust(store, company_id, agent_id, run_id).await?)
}

/// The copies this server knows of, and whether their runs still work in
/// them, though some may be said to have ended, as one that is stopped takes
/// its time.
fn known() -> MutexGuard<'static, HashMap<Uuid, bool>> {
    static KNOWN: OnceLock<Mutex<HashMap<Uuid, bool>>> = OnceLock::new();
    let known = KNOWN.get_or_init(Default::default);
    known.lock().unwrap_or_else(|held| held.into_inner())
}

fn is_working(run_id: Uuid) -> bool {
    known().get(&run_id) == Some(&true)
}

/// Copy the files of an agent for a run. Whoever calls holds the turn.
pub(super) async fn prepare(
    store: &Store,
    owner: &Owner,
    run_id: Uuid,
    entry: &str,
) -> Result<PathBuf, ApiError> {
    let (company, agent) = (owner.company_id, owner.agent_id);
    store.begin_file_copy(run_id, company, agent, entry).await?;
    known().insert(run_id, true);
    let to = owner.copy_of(run_id).join("live");
    let (of, root) = (owner.clone(), to.clone());
    let made = blocking(move || {
        discard(&of, run_id)?;
        let from = of.open(&of.managed_root())?.ok_or(FileError::Path)?;
        let to = of.make(&root)?;
        let mut base = FileHashes::new();
        for file in from.list(Leaving::Nothing)? {
            match from.copy_to(&file.path, &to, LASTING) {
                Ok(Some((hash, _))) => {
                    base.insert(file.path, hash);
                }
                // It has gone, or is no file of its own any more.
                Ok(None) | Err(FileError::Link) => {}
                Err(err) => return Err(err.into()),
            }
        }
        // Else a power loss could leave empty files, which look like changes
        // of the run.
        #[cfg(target_os = "linux")]
        to.settle()?;
        Ok(base)
    });
    let made = match made.await {
        Ok(base) => (store.file_copy_is_made(run_id, &base).await).map_err(ApiError::from),
        Err(err) => Err(err),
    };
    if let Err(err) = made {
        let of = owner.clone();
        match blocking(move || discard(&of, run_id)).await {
            Ok(()) => store.forget_file_copy(run_id).await?,
            // With its row it is seen to later.
            Err(err) => {
                tracing::warn!(%run_id, %err, "a copy of an agent's files that failed is left");
            }
        }
        known().remove(&run_id);
        return Err(err);
    }
    Ok(to)
}

/// Remove the copy of a run, if it is there. The way to it is as little to
/// be trusted as what is in it. It blocks.
fn discard(owner: &Owner, run_id: Uuid) -> Result<(), ApiError> {
    let copy = owner.copy_of(run_id);
    let runs = copy.parent().ok_or(FileError::Path)?;
    if let Some(runs) = owner.open(runs)? {
        runs.remove_all(&run_id.to_string())?;
    }
    Ok(())
}

/// What a run is told of its copy.
pub(super) fn guidance(root: &str, entry: &str, is_kept: bool) -> String {
    let kept = match is_kept {
        true => {
            "When this run ends, what you changed there is saved. Links are not. Should somebody \
             else change your instructions meanwhile, yours are kept for a person to decide."
        }
        false => {
            "What you change there is not saved after this run, as your task or whom you work for \
             does not allow it."
        }
    };
    format!(
        "Your own files are in {root} (AGENT_HOME), and your instructions in {root}/{entry}. \
         Keep there what you need in later tasks; the files of a task belong where you work on \
         it. {kept} A file may have 256 MiB, all of them 2 GiB, and your instructions 1 MiB of \
         text.\n\n"
    )
}

/// What became of the files of a run, for whoever reads of it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Collected {
    pub is_fine: bool,
    pub message: String,
}

/// Save what a run changed, once it has ended. Nothing when it had no copy,
/// or changed nothing.
pub(super) async fn collect(
    store: &Store,
    host: Option<&RunHost>,
    run_id: Uuid,
) -> Option<Collected> {
    let host = host?;
    // The run may have written until the machine stopped.
    let was_left = !known().contains_key(&run_id);
    let ended = try_collect(store, host, run_id, was_left).await;
    if ended.is_ok() || was_left {
        known().remove(&run_id);
    } else {
        known().insert(run_id, false);
    }
    ended.unwrap_or_else(|err| {
        // Its row is still there, so that it is tried again.
        tracing::error!(%run_id, %err, "the files of a run could not be collected");
        Some(Collected {
            is_fine: false,
            message: "What the run changed in the files of the agent is not saved yet.".to_owned(),
        })
    })
}

async fn try_collect(
    store: &Store,
    host: &RunHost,
    run_id: Uuid,
    was_left: bool,
) -> Result<Option<Collected>, ApiError> {
    let Some(home) = host.home() else {
        return Ok(None);
    };
    let Some(copy) = store
        .file_copy(run_id)
        .await?
        .filter(|copy| copy.state.is_open())
    else {
        return Ok(None);
    };
    let owner = Owner::new(home, copy.company_id, copy.agent_id);
    let _turn = owner.turn().await;
    // Somebody else may have seen to it meanwhile.
    let Some(copy) = store
        .file_copy(run_id)
        .await?
        .filter(|copy| copy.state.is_open())
    else {
        return Ok(None);
    };
    if copy.state == CopyState::Preparing {
        blocking(move || discard(&owner, run_id)).await?;
        store.forget_file_copy(run_id).await?;
        return Ok(None);
    }
    let mut tries = 0;
    let end = loop {
        tries += 1;
        match save(store, host, &owner, &copy, was_left).await {
            Err(err) if tries < TRIES => {
                tracing::warn!(%run_id, %err, "the files of a run are not saved yet");
            }
            Ok(end) => break end,
            Err(err) => {
                tracing::error!(%run_id, %err, "the files of a run are not saved");
                break Saved::failed(format!(
                    "What the run changed in the files of the agent was not all saved: {err}. Its \
                     copy stays in {} for seven days.",
                    owner.copy_of(run_id).display()
                ));
            }
        }
    };
    store.end_file_copy(&copy, &end.how).await?;
    if !end.leaves_copy {
        match blocking(move || discard(&owner, run_id)).await {
            Ok(()) => store.file_copy_is_gone(run_id).await?,
            Err(err) => tracing::warn!(%run_id, %err, "the copy of a run's files is left"),
        }
    }
    Ok(end.said)
}

struct Saved {
    how: CopyEnd,
    said: Option<Collected>,
    leaves_copy: bool,
}

impl Saved {
    fn too_much(why: &str, text: Option<(String, String)>) -> Self {
        let message = format!(
            "What the run changed in the files of the agent was not saved. {why}. Runs go on; \
             remove or shrink files in AGENT_HOME."
        );
        Self::refused("AGENT_FILES_LIMIT_EXCEEDED", message, text)
    }

    fn failed(message: String) -> Self {
        Self {
            leaves_copy: true,
            ..Self::refused(SAVE_FAILED, message, None)
        }
    }

    fn refused(code: &'static str, message: String, candidate: Option<(String, String)>) -> Self {
        let state = match candidate {
            Some(_) => CopyState::Conflict,
            None => CopyState::Unavailable,
        };
        Self {
            how: CopyEnd {
                state,
                candidate,
                error: Some((code, message.clone())),
            },
            said: Some(Collected {
                is_fine: false,
                message,
            }),
            leaves_copy: false,
        }
    }
}

/// What a run left in its copy.
#[derive(Debug, Default)]
struct Left {
    /// New and changed files, with their hashes and sizes.
    written: BTreeMap<String, (String, u64)>,
    removed: Vec<String>,
    /// Removed as well, with something else in their place.
    replaced: Vec<String>,
}

/// The folders that a file is in.
fn above(path: &str) -> impl Iterator<Item = &str> {
    path.match_indices('/').map(|(at, _)| &path[..at])
}

/// Compare the copy with what the run began with. It blocks.
fn look(owner: &Owner, copy: &FileCopy) -> Result<Left, FileError> {
    // An agent that removes the whole folder did not mean each file.
    let Some(folder) = owner.open(&owner.copy_of(copy.run_id).join("live"))? else {
        return Ok(Left::default());
    };
    let mut left = Left::default();
    let mut found = HashSet::new();
    for file in folder.list(Leaving::Nothing)? {
        let read = match folder.inspect(&file.path, 0) {
            Ok(Some(read)) => read,
            Ok(None) | Err(FileError::Link) => continue,
            Err(err) => return Err(err),
        };
        found.insert(file.path.clone());
        if copy.base.get(&file.path) != Some(&read.hash) && own_path(&file.path).is_ok() {
            left.written.insert(file.path, (read.hash, read.size));
        }
    }
    let folders: HashSet<&str> = found.iter().flat_map(|path| above(path)).collect();
    for path in copy.base.keys().filter(|path| !found.contains(*path)) {
        // One that is there as something else, or cannot be reached, was not
        // removed, unless a file has the place of its folder, or a folder
        // with files its own.
        let mut above = above(path);
        if folders.contains(path.as_str()) || above.any(|above| found.contains(above)) {
            left.replaced.push(path.clone());
        } else if matches!(folder.open_file(path), Ok(None)) {
            left.removed.push(path.clone());
        }
    }
    Ok(left)
}

/// The run's text of a file with its hash, if it is one. It blocks.
fn text_of(
    owner: &Owner,
    copy: &FileCopy,
    path: &str,
) -> Result<Option<(String, String)>, FileError> {
    let Some(folder) = owner.open(&owner.copy_of(copy.run_id).join("live"))? else {
        return Ok(None);
    };
    let read = folder.inspect(path, MAX_TEXT_BYTES)?;
    Ok(read.and_then(|read| Some((String::from_utf8(read.bytes?).ok()?, read.hash))))
}

/// Save what the run changed, or say why not.
async fn save(
    store: &Store,
    host: &RunHost,
    owner: &Owner,
    copy: &FileCopy,
    was_left: bool,
) -> Result<Saved, ApiError> {
    // A try before this one in the same process is no matter, as nobody else
    // had the turn meanwhile.
    let is_again = copy.state == CopyState::Saving;
    let (of, from) = (owner.clone(), copy.clone());
    let (left, text) = blocking(move || {
        let left = match look(&of, &from) {
            Err(FileError::Limit(why)) => Err(why),
            left => Ok(left?),
        };
        // It is kept should nothing be saved.
        let text = text_of(&of, &from, &from.entry_file).unwrap_or_default();
        let text = text.filter(|(_, hash)| from.base.get(&from.entry_file) != Some(hash));
        Ok((left, text))
    })
    .await?;
    let mut left = match left {
        Ok(left) => left,
        Err(why) => return Ok(Saved::too_much(&why, text)),
    };
    let replaced = std::mem::take(&mut left.replaced);
    if was_left {
        // What a machine that stopped had not written yet is empty or gone.
        left.removed.clear();
        left.written
            .retain(|path, (_, size)| *size > 0 || !copy.base.contains_key(path));
    }
    if left.written.is_empty() && left.removed.is_empty() {
        return Ok(Saved {
            how: CopyEnd {
                state: CopyState::Unchanged,
                candidate: None,
                error: None,
            },
            said: None,
            leaves_copy: false,
        });
    }
    left.removed.extend(replaced);
    let works_for = store.responsible_user_of_run(copy.run_id).await?;
    let works_for = works_for.unwrap_or_default();
    let ids = (copy.company_id, copy.agent_id);
    let run = Some(copy.run_id);
    if !may_save_own(store, host.is_local_trusted(), ids, run, &works_for).await? {
        let message = "What the run changed in the files of the agent was not saved, as its task \
                       or whom it worked for does not allow it.";
        return Ok(Saved::refused(
            "AGENT_FILES_SAVE_REFUSED",
            message.to_owned(),
            text,
        ));
    }
    let agent = store.get_agent(copy.agent_id).await?;
    let (of, config) = (owner.clone(), agent.adapter_config);
    let place = blocking(move || Ok(Place::of(&of, &config).found(&of, &config)?)).await?;
    if place.is_external(owner) {
        let message = "What the run changed in the files of the agent was not saved, as the agent \
                       uses a folder of the host now.";
        return Ok(Saved::refused(
            "AGENT_FILES_MOVED",
            message.to_owned(),
            text,
        ));
    }
    // The instructions have rules of their own, also when another file was
    // made the one that holds them.
    let mut trouble = None;
    let mut entries = vec![place.entry.clone(), copy.entry_file.clone()];
    entries.dedup();
    for entry in &entries {
        if !left.written.contains_key(entry) {
            continue;
        }
        let (of, from, path) = (owner.clone(), copy.clone(), entry.clone());
        let (is_same, text) = blocking(move || {
            let wrote = text_of(&of, &from, &path)?;
            let hash = wrote.as_ref().map(|(_, hash)| hash.as_str());
            Ok((is_as_before(&of, &from, &path, hash)?, wrote))
        })
        .await?;
        if text.is_some() && is_same {
            continue;
        }
        left.written.remove(entry);
        let found = match text {
            None => (
                "INSTRUCTION_CONTENT_INVALID",
                "The run's instructions were not saved, as they are no text, or larger than 1 MiB.",
                None,
            ),
            text => (
                "INSTRUCTION_REVISION_CONFLICT",
                "Instructions changed after this run started. The run's are kept for a person to \
                 decide.",
                text,
            ),
        };
        trouble.get_or_insert(found);
    }
    if left.removed.iter().any(|path| entries.contains(path)) {
        left.removed.retain(|path| !entries.contains(path));
        trouble.get_or_insert((
            "INSTRUCTION_FILE_MISSING",
            "The run removed the instructions of the agent. They were kept.",
            None,
        ));
    }
    let (of, from) = (owner.clone(), copy.clone());
    // Whoever tries again leaves alone what others saved after this.
    store.file_copy_is_saving(copy.run_id).await?;
    let (done, applied) = blocking(move || {
        let mut done = Vec::new();
        let applied = apply(&of, &from, &left, is_again, &mut done);
        Ok((done, applied))
    })
    .await?;
    note(store, copy, &works_for, &done).await;
    let skipped = match applied {
        Ok(skipped) => skipped,
        Err(FileError::Limit(why)) => return Ok(Saved::too_much(&why, text)),
        Err(err) => return Err(err.into()),
    };
    if let Some((code, message, text)) = trouble {
        return Ok(Saved::refused(code, message.to_owned(), text));
    }
    Ok(Saved {
        how: CopyEnd {
            state: CopyState::Saved,
            candidate: None,
            error: None,
        },
        said: Some(match skipped.as_slice() {
            [] => Collected {
                is_fine: true,
                message: "The files of the agent that the run changed are saved.".to_owned(),
            },
            [first, more @ ..] => Collected {
                is_fine: false,
                message: format!(
                    "The files of the agent that the run changed are saved, but for {first} and \
                     {} more, which somebody changed after the server had stopped.",
                    more.len()
                ),
            },
        }),
        leaves_copy: false,
    })
}

/// Whether a file is what the run began with, or what it made of
/// them already. It blocks.
fn is_as_before(
    owner: &Owner,
    copy: &FileCopy,
    path: &str,
    wrote: Option<&str>,
) -> Result<bool, FileError> {
    let now = match owner.open(&owner.managed_root())? {
        Some(folder) => folder.inspect(path, 0)?.map(|read| read.hash),
        None => None,
    };
    Ok(now.as_ref() == copy.base.get(path) || (now.is_some() && now.as_deref() == wrote))
}

/// One file as it was saved.
struct Done {
    path: String,
    hash: Option<String>,
    size: u64,
    created: bool,
}

/// Bring what a run changed to the files of the agent. When it is done
/// again, what is neither from before the run nor its own stays, as somebody
/// may have saved it on top of what the first time brought. Gives the files
/// that stay so. It blocks.
fn apply(
    owner: &Owner,
    copy: &FileCopy,
    left: &Left,
    is_again: bool,
    done: &mut Vec<Done>,
) -> Result<Vec<String>, FileError> {
    let from = owner.open(&owner.copy_of(copy.run_id).join("live"))?;
    let from = from.ok_or(FileError::Path)?;
    let to: Folder = owner.make(&owner.managed_root())?;
    let mut sizes: BTreeMap<String, u64> = (to.list(Leaving::Nothing)?.into_iter())
        .map(|file| (file.path, file.size))
        .collect();
    let mut removed = Vec::new();
    for path in &left.removed {
        // One that somebody else changed meanwhile stays.
        let now = match to.inspect(path, 0) {
            // Something else has its place, maybe from the try before.
            Err(FileError::Link) => None,
            now => now?,
        };
        if now.is_some_and(|now| copy.base.get(path) == Some(&now.hash)) {
            sizes.remove(path);
            removed.push(path);
        }
    }
    sizes.extend((left.written.iter()).map(|(path, (_, size))| (path.clone(), *size)));
    let folders: HashSet<&str> = (sizes.keys()).flat_map(|path| above(path)).collect();
    require_limits(sizes.values().sum(), sizes.len() + folders.len())?;

    for path in removed {
        to.remove(path)?;
        to.remove_empty_above(path)?;
        done.push(Done {
            path: path.clone(),
            hash: None,
            size: 0,
            created: false,
        });
    }
    let mut skipped = Vec::new();
    for (path, (hash, _)) in &left.written {
        file_path(path)?;
        let before = to.inspect(path, 0)?.map(|read| read.hash);
        if is_again && before.as_ref() != copy.base.get(path) && before.as_ref() != Some(hash) {
            skipped.push(path.clone());
            continue;
        }
        // What is saved is what is read now, should it still change.
        let Some((hash, size)) = from.copy_to(path, &to, true)? else {
            continue;
        };
        if before.as_ref() != Some(&hash) {
            done.push(Done {
                path: path.clone(),
                hash: Some(hash),
                size,
                created: before.is_none(),
            });
        }
    }
    Ok(skipped)
}

/// File what was saved. The files are what counts, so that they stay when
/// that fails.
async fn note(store: &Store, copy: &FileCopy, works_for: &str, done: &[Done]) {
    let by = FileWriter {
        agent_id: Some(copy.agent_id),
        user_id: None,
        run_id: Some(copy.run_id),
        responsible_user_id: agent_person(works_for),
        is_server: false,
    };
    let is_entry = |one: &&Done| one.path == copy.entry_file;
    let first = done.iter().filter(is_entry);
    let others = done.iter().filter(|one| !is_entry(one));
    for one in first.chain(others).take(MOST_NOTED) {
        let saved = FileSaved {
            company_id: copy.company_id,
            agent_id: copy.agent_id,
            path: &one.path,
            hash: one.hash.as_deref(),
            size: one.size,
            created: one.created,
            source: "cleanup",
            ..FileSaved::default()
        };
        if let Err(err) = store.note_file_saved(&saved, &by).await {
            tracing::error!(run_id = %copy.run_id, ?err, "a file that a run saved was not filed");
            return;
        }
    }
}

/// See to copies of runs that ended while nobody did, of one agent or of
/// all, as when the server stopped.
pub(super) async fn collect_left(store: &Store, host: &RunHost, agent_id: Option<Uuid>) {
    let left = match store.left_file_copies(agent_id).await {
        Ok(left) => left,
        Err(err) => {
            tracing::error!(?err, "could not look for copies of agents' files");
            return;
        }
    };
    for run_id in left {
        if is_working(run_id) {
            continue;
        }
        if let Some(said) = collect(store, Some(host), run_id).await {
            tracing::info!(%run_id, message = said.message, "the files of an earlier run were seen to");
        }
    }
}

/// Remove copies that are of no use any more: those that could not be
/// removed when their runs ended, and after a while those that could not be
/// saved. What no row knows stays, as it may be another server's.
async fn tidy(store: &Store, host: &RunHost) -> Result<(), ApiError> {
    let Some(home) = host.home() else {
        return Ok(());
    };
    let before = paperclip_domain::now() - KEPT_FOR;
    for copy in store.file_copies_to_remove(SAVE_FAILED, before).await? {
        let run_id = copy.run_id;
        let owner = Owner::new(home, copy.company_id, copy.agent_id);
        match blocking(move || discard(&owner, run_id)).await {
            Ok(()) => store.file_copy_is_gone(run_id).await?,
            Err(err) => {
                tracing::warn!(%run_id, %err, "the copy of a run's files cannot be removed");
            }
        }
    }
    Ok(())
}

/// Look for them from time to time, until the server stops.
pub async fn watch(
    store: Store,
    host: RunHost,
    provider: Option<Arc<dyn SecretProvider>>,
    shutdown: CancellationToken,
) {
    loop {
        collect_left(&store, &host, None).await;
        if let Err(err) = tidy(&store, &host).await {
            tracing::error!(%err, "could not look for old copies of agents' files");
        }
        if let Err(err) = run_skills::tidy(&store, &host, provider.as_ref()).await {
            tracing::error!(%err, "could not look for skills of earlier runs");
        }
        tokio::select! {
            () = tokio::time::sleep(LOOK_EVERY) => {}
            () = shutdown.cancelled() => return,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs::Permissions;
    use std::os::unix::fs::PermissionsExt;

    use paperclip_domain::{AdapterType, AgentRole};
    use serde_json::json;

    use super::*;

    struct World {
        store: Store,
        host: RunHost,
        owner: Owner,
        ann: String,
        home: PathBuf,
    }

    impl Drop for World {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.home);
        }
    }

    impl World {
        async fn new() -> Self {
            let home = std::env::temp_dir()
                .canonicalize()
                .unwrap()
                .join(format!("paperclip-p16-{}", Uuid::new_v4()));
            let store = Store::connect_memory().await.unwrap();
            let company = store.create_company("Company", "COP").await.unwrap().id;
            let ann = store.create_user("Ann", "ann@example.test", None).await;
            let ann = ann.unwrap().id.to_string();
            store
                .ensure_membership(company, "user", &ann, Some("operator"))
                .await
                .unwrap();
            let kind = AdapterType::new("claude_local").unwrap();
            let none = json!({});
            let agent = store
                .create_agent(
                    company,
                    "Ada",
                    AgentRole::General,
                    &kind,
                    &none,
                    None,
                    false,
                )
                .await
                .unwrap();
            let owner = Owner::new(&home, company, agent.id);
            let world = Self {
                host: RunHost::at(&home),
                store,
                owner,
                ann,
                home,
            };
            world.write("AGENTS.md", "One");
            world.write("notes/a.md", "a");
            world.write("notes/b.md", "b");
            world
        }

        fn at(&self, path: &str) -> PathBuf {
            self.owner.managed_root().join(path)
        }

        fn write(&self, path: &str, content: &str) {
            let path = self.at(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, content).unwrap();
        }

        fn has(&self, path: &str) -> String {
            std::fs::read_to_string(self.at(path)).unwrap_or_else(|_| "-".to_owned())
        }

        /// A run for Ann, and the folder it works in.
        async fn run(&self) -> (Uuid, PathBuf) {
            let (company, agent, none) = (self.owner.company_id, self.owner.agent_id, json!({}));
            crate::services::heartbeat::wake(
                &self.store,
                company,
                agent,
                None,
                "test",
                &none,
                None,
                None,
                None,
            )
            .await
            .unwrap();
            let run = self.store.claim_next_run(agent).await.unwrap().unwrap().id;
            sqlx::query("UPDATE heartbeat_runs SET responsible_user_id = ? WHERE id = ?")
                .bind(&self.ann)
                .bind(run.to_string())
                .execute(self.store.pool())
                .await
                .unwrap();
            let copy = prepare(&self.store, &self.owner, run, "AGENTS.md").await;
            (run, copy.unwrap())
        }

        async fn end(&self, run: Uuid) -> (CopyState, Option<Collected>) {
            let said = collect(&self.store, Some(&self.host), run).await;
            assert!(!self.owner.copy_of(run).exists());
            let copy = self.store.file_copy(run).await.unwrap().unwrap();
            sqlx::query("UPDATE heartbeat_runs SET status = 'succeeded'")
                .execute(self.store.pool())
                .await
                .unwrap();
            (copy.state, said)
        }
    }

    #[tokio::test]
    async fn what_a_run_changes_is_saved_when_it_ends() {
        let w = World::new().await;
        let (run, copy) = w.run().await;
        assert_eq!(std::fs::read(copy.join("notes/a.md")).unwrap(), b"a");
        assert_eq!(w.end(run).await, (CopyState::Unchanged, None));

        let (run, copy) = w.run().await;
        std::fs::write(copy.join("AGENTS.md"), "Two").unwrap();
        std::fs::remove_dir_all(copy.join("notes")).unwrap();
        // A file where a folder was.
        std::fs::write(copy.join("notes"), "all").unwrap();
        std::fs::create_dir(copy.join("bin")).unwrap();
        std::fs::write(copy.join("bin/do"), "#!/bin/sh").unwrap();
        let mode = std::fs::Permissions::from_mode(0o755);
        std::fs::set_permissions(copy.join("bin/do"), mode).unwrap();
        std::os::unix::fs::symlink("/etc/passwd", copy.join("link")).unwrap();
        let (state, said) = w.end(run).await;
        assert_eq!(state, CopyState::Saved, "{said:?}");
        assert!(said.unwrap().is_fine);
        assert_eq!(w.has("AGENTS.md"), "Two");
        assert_eq!(w.has("notes"), "all");
        let mode = std::fs::metadata(w.at("bin/do")).unwrap().permissions();
        assert_ne!(mode.mode() & 0o100, 0);
        assert!(w.at("link").symlink_metadata().is_err());

        // The history knows whose it is.
        let (company, agent) = (w.owner.company_id, w.owner.agent_id);
        let versions = w.store.file_versions(company, agent, "AGENTS.md", None, 9);
        let versions = versions.await.unwrap().unwrap();
        assert_eq!(versions[0].shown["sourceRunId"], json!(run));
        assert_eq!(versions[0].shown["responsibleUserId"], json!(w.ann));
    }

    #[tokio::test]
    async fn instructions_that_changed_meanwhile_are_not_overwritten() {
        let w = World::new().await;
        let (run, copy) = w.run().await;
        std::fs::write(copy.join("AGENTS.md"), "The run's").unwrap();
        std::fs::write(copy.join("notes/a.md"), "The run's").unwrap();
        std::fs::remove_file(copy.join("notes/b.md")).unwrap();
        w.write("AGENTS.md", "Ann's");
        w.write("notes/a.md", "Ann's");
        w.write("notes/b.md", "Ann's");
        w.write("notes/c.md", "Ann's");
        let (state, said) = w.end(run).await;
        assert_eq!(state, CopyState::Conflict);
        assert!(!said.unwrap().is_fine);
        let has = ["AGENTS.md", "notes/a.md", "notes/b.md", "notes/c.md"].map(|one| w.has(one));
        assert_eq!(has, ["Ann's", "The run's", "Ann's", "Ann's"]);
        let (company, agent) = (w.owner.company_id, w.owner.agent_id);
        let kept = w.store.unsaved_file_copies(company, agent).await.unwrap();
        assert_eq!(kept[0].candidate.as_deref(), Some("The run's"));

        // Both came to the same.
        let (run, copy) = w.run().await;
        std::fs::write(copy.join("AGENTS.md"), "Same").unwrap();
        w.write("AGENTS.md", "Same");
        assert_eq!(w.end(run).await.0, CopyState::Saved);
    }

    #[tokio::test]
    async fn what_may_not_be_saved_is_told() {
        let w = World::new().await;
        let (run, copy) = w.run().await;
        std::fs::remove_file(copy.join("AGENTS.md")).unwrap();
        std::fs::write(copy.join("new.md"), "new").unwrap();
        let (state, _) = w.end(run).await;
        assert_eq!(state, CopyState::Unavailable);
        assert_eq!(
            (w.has("AGENTS.md"), w.has("new.md")),
            ("One".into(), "new".into())
        );

        let (run, copy) = w.run().await;
        std::fs::write(copy.join("AGENTS.md"), [0xff]).unwrap();
        assert_eq!(w.end(run).await.0, CopyState::Unavailable);
        assert_eq!(w.has("AGENTS.md"), "One");

        // Whom it works for lost the right meanwhile.
        let (run, copy) = w.run().await;
        std::fs::write(copy.join("AGENTS.md"), "Two").unwrap();
        std::fs::write(copy.join("new.md"), "newer").unwrap();
        sqlx::query("UPDATE company_memberships SET membership_role = 'viewer'")
            .execute(w.store.pool())
            .await
            .unwrap();
        assert_eq!(w.end(run).await.0, CopyState::Conflict);
        assert_eq!(
            (w.has("AGENTS.md"), w.has("new.md")),
            ("One".into(), "new".into())
        );
    }

    #[tokio::test]
    async fn another_file_that_became_the_instructions_is_not_overwritten() {
        let w = World::new().await;
        w.write("GUIDE.md", "Guide");
        let (run, copy) = w.run().await;
        std::fs::write(copy.join("GUIDE.md"), "The run's").unwrap();
        w.write("GUIDE.md", "Ann's");
        let config = json!({
            "instructionsBundleMode": "managed",
            "instructionsRootPath": w.owner.managed_root().to_str(),
            "instructionsEntryFile": "GUIDE.md",
        });
        sqlx::query("UPDATE agents SET adapter_config = ?")
            .bind(config.to_string())
            .execute(w.store.pool())
            .await
            .unwrap();
        assert_eq!(w.end(run).await.0, CopyState::Conflict);
        assert_eq!(w.has("GUIDE.md"), "Ann's");
    }

    #[tokio::test]
    async fn saving_again_leaves_what_came_on_top() {
        let w = World::new().await;
        let (run, copy) = w.run().await;
        std::fs::write(copy.join("notes/a.md"), "The run's").unwrap();
        std::fs::write(copy.join("notes/b.md"), "The run's").unwrap();
        // The server stopped after it had saved the first one, and Ann went
        // on from there.
        w.store.file_copy_is_saving(run).await.unwrap();
        w.write("notes/a.md", "Ann's on top");
        assert_eq!(w.end(run).await.0, CopyState::Saved);
        assert_eq!(w.has("notes/a.md"), "Ann's on top");
        assert_eq!(w.has("notes/b.md"), "The run's");
    }

    #[tokio::test]
    async fn what_a_run_leaves_does_not_fill_the_disk() {
        let w = World::new().await;
        let (run, copy) = w.run().await;
        // Large, and nothing on the disk.
        let large = std::fs::File::create(copy.join("large")).unwrap();
        large.set_len(257 * 1024 * 1024).unwrap();
        std::fs::write(copy.join("AGENTS.md"), "Two").unwrap();
        assert_eq!(w.end(run).await.0, CopyState::Conflict);
        assert_eq!(w.has("AGENTS.md"), "One");

        let (run, copy) = w.run().await;
        let locked = copy.join("cache");
        std::fs::create_dir(&locked).unwrap();
        std::fs::write(locked.join("x"), "x").unwrap();
        std::fs::set_permissions(&locked, Permissions::from_mode(0o555)).unwrap();
        assert_eq!(w.end(run).await.0, CopyState::Saved);

        // One of a run that is over, one that is not, and one of nobody.
        let old = w.owner.copy_of(run);
        std::fs::create_dir_all(old.join("live")).unwrap();
        sqlx::query("UPDATE agent_file_copies SET is_on_disk = 1")
            .execute(w.store.pool())
            .await
            .unwrap();
        let (run, _) = w.run().await;
        known().remove(&run);
        let other = w.owner.copy_of(Uuid::new_v4());
        std::fs::create_dir(&other).unwrap();
        tidy(&w.store, &w.host).await.unwrap();
        assert!(!old.exists() && w.owner.copy_of(run).exists() && other.exists());
    }

    #[tokio::test]
    async fn removing_a_copy_removes_nothing_that_a_link_leads_to() {
        let w = World::new().await;
        let (run, copy) = w.run().await;
        let there = w.home.join("there");
        std::fs::create_dir_all(there.join(run.to_string())).unwrap();
        std::fs::write(there.join("file"), "x").unwrap();
        std::fs::set_permissions(&there, Permissions::from_mode(0o750)).unwrap();
        std::os::unix::fs::symlink(&there, copy.join("link")).unwrap();
        assert_eq!(w.end(run).await.0, CopyState::Unchanged);
        let runs = w.owner.copy_of(run).parent().unwrap().to_owned();
        std::fs::remove_dir(&runs).unwrap();
        std::os::unix::fs::symlink(&there, &runs).unwrap();
        assert!(discard(&w.owner, run).is_err());
        assert!(there.join("file").exists() && there.join(run.to_string()).exists());
        let mode = std::fs::metadata(&there).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o750);
    }

    #[tokio::test]
    async fn what_a_machine_that_stopped_had_not_written_is_no_change() {
        let w = World::new().await;
        w.write("notes/c.md", "c");
        let (run, copy) = w.run().await;
        std::fs::write(copy.join("AGENTS.md"), "").unwrap();
        std::fs::remove_file(copy.join("notes/a.md")).unwrap();
        std::fs::write(copy.join("notes/b.md"), "more").unwrap();
        known().remove(&run);
        assert_eq!(w.end(run).await.0, CopyState::Saved);
        let has = ["AGENTS.md", "notes/a.md", "notes/b.md"].map(|one| w.has(one));
        assert_eq!(has, ["One", "a", "more"]);
    }

    #[tokio::test]
    async fn a_folder_takes_the_place_of_a_file() {
        let w = World::new().await;
        w.write("life", "file");
        let (run, copy) = w.run().await;
        std::fs::remove_file(copy.join("life")).unwrap();
        std::fs::create_dir(copy.join("life")).unwrap();
        std::fs::write(copy.join("life/a.md"), "a").unwrap();
        // Also when the server stopped before it saw to it.
        known().remove(&run);
        assert_eq!(w.end(run).await.0, CopyState::Saved);
        assert_eq!(w.has("life/a.md"), "a");
    }

    #[tokio::test]
    async fn copies_that_were_left_are_seen_to_once_their_runs_are_over() {
        let w = World::new().await;
        let (run, copy) = w.run().await;
        std::fs::write(copy.join("notes/a.md"), "late").unwrap();
        let state = || async { w.store.file_copy(run).await.unwrap().unwrap().state };
        // It still runs.
        known().remove(&run);
        collect_left(&w.store, &w.host, None).await;
        assert_eq!(state().await, CopyState::Prepared);
        sqlx::query("UPDATE heartbeat_runs SET status = 'cancelled'")
            .execute(w.store.pool())
            .await
            .unwrap();
        // It is said to be over, and still stops.
        known().insert(run, true);
        collect_left(&w.store, &w.host, None).await;
        assert_eq!(state().await, CopyState::Prepared);
        known().remove(&run);
        collect_left(&w.store, &w.host, Some(w.owner.agent_id)).await;
        assert_eq!(state().await, CopyState::Saved);
        assert_eq!(w.has("notes/a.md"), "late");
    }
}
