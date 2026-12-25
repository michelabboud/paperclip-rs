//! Each run works in a copy of its agent's files, `AGENT_HOME` (P16 step 4).
//! When it ends, what it changed goes back to the files of the agent, if
//! whom it worked for may change them. Mirrors TS
//! `agent-directory-working-copies.ts` for runs on this server.
//!
//! Different from TS: instructions that somebody changed while the run
//! worked are not overwritten. The run's text is kept for a person to settle.

use std::collections::{BTreeMap, HashSet};
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};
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
use super::trust_preset::agent_has_standard_trust;
use crate::error::ApiError;
use crate::routes_access::person_may;

const LOOK_EVERY: Duration = Duration::from_secs(5 * 60);
/// How often to try before the changes of a run are given up.
const TRIES: usize = 3;
/// Files with an entry of their own in the feed for one run.
const MOST_NOTED: usize = 200;

/// Whether an agent may change its own files while it works for this person
/// (TS `authorizeInstructionCommit`).
pub(crate) async fn may_save_own(
    store: &Store,
    is_local_trusted: bool,
    (company_id, agent_id): (Uuid, Uuid),
    run_id: Option<Uuid>,
    works_for: &str,
) -> Result<bool, ApiError> {
    let person_can = match agent_person(works_for) {
        Some(person) => person_may(store, company_id, &person, "agents:configure").await?,
        // The one user of an installation without sign-in.
        None => is_local_trusted,
    };
    Ok(person_can && agent_has_standard_trust(store, company_id, agent_id, run_id).await?)
}

/// Runs that work in their copies now, though some may be said to have
/// ended, as one that is stopped takes its time.
fn working() -> &'static Mutex<HashSet<Uuid>> {
    static WORKING: OnceLock<Mutex<HashSet<Uuid>>> = OnceLock::new();
    WORKING.get_or_init(Default::default)
}

fn set_working(run_id: Uuid, works: bool) {
    let mut all = working().lock().unwrap_or_else(|held| held.into_inner());
    if works {
        all.insert(run_id);
    } else {
        all.remove(&run_id);
    }
}

fn is_working(run_id: Uuid) -> bool {
    let all = working().lock().unwrap_or_else(|held| held.into_inner());
    all.contains(&run_id)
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
    set_working(run_id, true);
    let to = owner.copy_of(run_id).join("live");
    let (of, root) = (owner.clone(), to.clone());
    let made = blocking(move || {
        discard(&of, run_id)?;
        let from = of.open(&of.managed_root())?.ok_or(FileError::Path)?;
        let to = of.make(&root)?;
        let mut base = FileHashes::new();
        for file in from.list(Leaving::Nothing)? {
            match from.copy_to(&file.path, &to) {
                Ok(Some((hash, _))) => {
                    base.insert(file.path, hash);
                }
                // It has gone, or is no file of its own any more.
                Ok(None) | Err(FileError::Link) => {}
                Err(err) => return Err(err.into()),
            }
        }
        Ok(base)
    });
    let made = match made.await {
        Ok(base) => (store.file_copy_is_made(run_id, &base).await).map_err(ApiError::from),
        Err(err) => Err(err),
    };
    if let Err(err) = made {
        let of = owner.clone();
        if let Err(err) = blocking(move || discard(&of, run_id)).await {
            tracing::warn!(%run_id, %err, "a copy of an agent's files that failed is left");
        }
        store.forget_file_copy(run_id).await?;
        set_working(run_id, false);
        return Err(err);
    }
    Ok(to)
}

fn discard(owner: &Owner, run_id: Uuid) -> Result<(), ApiError> {
    match std::fs::remove_dir_all(owner.copy_of(run_id)) {
        Err(err) if err.kind() != std::io::ErrorKind::NotFound => Err(FileError::Io(err).into()),
        _ => Ok(()),
    }
}

/// What a run is told of its copy.
pub(super) fn guidance(root: &str, entry: &str, is_kept: bool) -> String {
    let kept = match is_kept {
        true => {
            "When this run ends, what you changed there is saved. Links are not. Should somebody \
             else change your instructions meanwhile, yours are kept for a person to decide."
        }
        false => {
            "What you change there is not saved after this run, as whom you work for may not \
             change your files."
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
    let ended = try_collect(store, host, run_id).await;
    set_working(run_id, false);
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
        match save(store, host, &owner, &copy).await {
            Err(err) if tries < TRIES => {
                tracing::warn!(%run_id, %err, "the files of a run are not saved yet");
            }
            Ok(end) => break end,
            Err(err) => {
                tracing::error!(%run_id, %err, "the files of a run are not saved");
                break Saved::failed(format!(
                    "What the run changed in the files of the agent was not all saved: {err}. Its \
                     copy is left in {}.",
                    owner.copy_of(run_id).display()
                ));
            }
        }
    };
    store.end_file_copy(&copy, &end.how).await?;
    if !end.leaves_copy
        && let Err(err) = blocking(move || discard(&owner, run_id)).await
    {
        tracing::warn!(%run_id, %err, "the copy of a run's files is left");
    }
    Ok(end.said)
}

struct Saved {
    how: CopyEnd,
    said: Option<Collected>,
    leaves_copy: bool,
}

impl Saved {
    fn failed(message: String) -> Self {
        Self {
            leaves_copy: true,
            ..Self::refused("AGENT_FILES_SAVE_FAILED", message, None)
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
}

/// Compare the copy with what the run began with. It blocks.
fn look(owner: &Owner, copy: &FileCopy) -> Result<Left, ApiError> {
    let folder = owner.open(&owner.copy_of(copy.run_id).join("live"))?;
    // An agent that removes the whole folder did not mean each file.
    let folder = folder.ok_or_else(|| ApiError::not_found("AGENT_HOME is not there any more"))?;
    let mut left = Left::default();
    let mut found = HashSet::new();
    for file in folder.list(Leaving::Nothing)? {
        let read = match folder.inspect(&file.path, 0) {
            Ok(Some(read)) => read,
            Ok(None) | Err(FileError::Link) => continue,
            Err(err) => return Err(err.into()),
        };
        found.insert(file.path.clone());
        if copy.base.get(&file.path) != Some(&read.hash) && own_path(&file.path).is_ok() {
            left.written.insert(file.path, (read.hash, read.size));
        }
    }
    for path in copy.base.keys().filter(|path| !found.contains(*path)) {
        // One that is there as something else, or cannot be reached, was not
        // removed.
        match folder.open_file(path) {
            Ok(None) => left.removed.push(path.clone()),
            Ok(Some(_)) | Err(_) => {}
        }
    }
    Ok(left)
}

/// The run's text of the instructions with its hash, if it is one. It blocks.
fn entry_text(owner: &Owner, copy: &FileCopy) -> Result<Option<(String, String)>, ApiError> {
    let Some(folder) = owner.open(&owner.copy_of(copy.run_id).join("live"))? else {
        return Ok(None);
    };
    let read = folder.inspect(&copy.entry_file, MAX_TEXT_BYTES)?;
    Ok(read.and_then(|read| Some((String::from_utf8(read.bytes?).ok()?, read.hash))))
}

/// Save what the run changed, or say why not.
async fn save(
    store: &Store,
    host: &RunHost,
    owner: &Owner,
    copy: &FileCopy,
) -> Result<Saved, ApiError> {
    let (of, from) = (owner.clone(), copy.clone());
    let (mut left, text) = blocking(move || {
        let left = look(&of, &from)?;
        let text = match left.written.contains_key(&from.entry_file) {
            true => entry_text(&of, &from)?,
            false => None,
        };
        Ok((left, text))
    })
    .await?;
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
    let works_for = store.responsible_user_of_run(copy.run_id).await?;
    let works_for = works_for.unwrap_or_default();
    let ids = (copy.company_id, copy.agent_id);
    let run = Some(copy.run_id);
    if !may_save_own(store, host.is_local_trusted(), ids, run, &works_for).await? {
        let message = "What the run changed in the files of the agent was not saved, as whom it \
                       worked for may not change them.";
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
    // The instructions have rules of their own.
    let mut trouble = None;
    let entry = &copy.entry_file;
    if left.written.contains_key(entry) {
        let (of, from) = (owner.clone(), copy.clone());
        let is_same = place.entry == *entry && blocking(move || is_as_before(&of, &from)).await?;
        if text.is_none() {
            left.written.remove(entry);
            trouble = Some((
                "INSTRUCTION_CONTENT_INVALID",
                "The run's instructions were not saved, as they are no text, or larger than 1 MiB.",
                None,
            ));
        } else if !is_same {
            left.written.remove(entry);
            trouble = Some((
                "INSTRUCTION_REVISION_CONFLICT",
                "Instructions changed after this run started. The run's are kept for a person to \
                 decide.",
                text,
            ));
        }
    }
    let kept = [entry, &place.entry];
    if left.removed.iter().any(|path| kept.contains(&path)) {
        left.removed.retain(|path| !kept.contains(&path));
        trouble.get_or_insert((
            "INSTRUCTION_FILE_MISSING",
            "The run removed the instructions of the agent. They were kept.",
            None,
        ));
    }
    let (of, from) = (owner.clone(), copy.clone());
    let applied = blocking(move || match apply(&of, &from, &left) {
        Ok(done) => Ok(Ok(done)),
        Err(FileError::Limit(why)) => Ok(Err(why)),
        Err(err) => Err(err.into()),
    });
    let done = match applied.await? {
        Ok(done) => done,
        Err(why) => {
            let message = format!(
                "What the run changed in the files of the agent was not saved. {why}. Runs go on; \
                 remove or shrink files in AGENT_HOME."
            );
            let text = trouble.and_then(|(_, _, text)| text);
            return Ok(Saved::refused("AGENT_FILES_LIMIT_EXCEEDED", message, text));
        }
    };
    note(store, copy, &works_for, &done).await;
    if let Some((code, message, text)) = trouble {
        return Ok(Saved::refused(code, message.to_owned(), text));
    }
    Ok(Saved {
        how: CopyEnd {
            state: CopyState::Saved,
            candidate: None,
            error: None,
        },
        said: Some(Collected {
            is_fine: true,
            message: "The files of the agent that the run changed are saved.".to_owned(),
        }),
        leaves_copy: false,
    })
}

/// Whether the instructions are what the run began with, or what it made of
/// them already. It blocks.
fn is_as_before(owner: &Owner, copy: &FileCopy) -> Result<bool, ApiError> {
    let now = match owner.open(&owner.managed_root())? {
        Some(folder) => folder.inspect(&copy.entry_file, 0)?.map(|read| read.hash),
        None => None,
    };
    if now.as_ref() == copy.base.get(&copy.entry_file) {
        return Ok(true);
    }
    let wrote = entry_text(owner, copy)?.map(|(_, hash)| hash);
    Ok(now.is_some() && now == wrote)
}

/// One file as it was saved.
struct Done {
    path: String,
    hash: Option<String>,
    size: u64,
    created: bool,
}

/// Bring what a run changed to the files of the agent. Doing it twice does
/// no harm. It blocks.
fn apply(owner: &Owner, copy: &FileCopy, left: &Left) -> Result<Vec<Done>, FileError> {
    let from = owner.open(&owner.copy_of(copy.run_id).join("live"))?;
    let from = from.ok_or(FileError::Path)?;
    let to: Folder = owner.make(&owner.managed_root())?;
    let mut sizes: BTreeMap<String, u64> = (to.list(Leaving::Nothing)?.into_iter())
        .map(|file| (file.path, file.size))
        .collect();
    let mut removed = Vec::new();
    for path in &left.removed {
        // One that somebody else changed meanwhile stays.
        let now = to.inspect(path, 0)?;
        if now.is_some_and(|now| copy.base.get(path) == Some(&now.hash)) {
            sizes.remove(path);
            removed.push(path);
        }
    }
    sizes.extend((left.written.iter()).map(|(path, (_, size))| (path.clone(), *size)));
    let folders: HashSet<&str> = (sizes.keys())
        .flat_map(|path| path.match_indices('/').map(|(at, _)| &path[..at]))
        .collect();
    require_limits(sizes.values().sum(), sizes.len() + folders.len())?;

    let mut done = Vec::new();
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
    for path in left.written.keys() {
        file_path(path)?;
        let before = to.inspect(path, 0)?.map(|read| read.hash);
        // What is saved is what is read now, should it still change.
        let Some((hash, size)) = from.copy_to(path, &to)? else {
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
    Ok(done)
}

/// File what was saved. The files are what counts, so that they stay when
/// that fails.
async fn note(store: &Store, copy: &FileCopy, works_for: &str, done: &[Done]) {
    let by = FileWriter {
        agent_id: Some(copy.agent_id),
        user_id: None,
        run_id: Some(copy.run_id),
        responsible_user_id: agent_person(works_for),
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

/// Look for them from time to time, until the server stops.
pub async fn watch(store: Store, host: RunHost, shutdown: CancellationToken) {
    loop {
        collect_left(&store, &host, None).await;
        tokio::select! {
            () = tokio::time::sleep(LOOK_EVERY) => {}
            () = shutdown.cancelled() => return,
        }
    }
}

#[cfg(test)]
mod tests {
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
        use std::os::unix::fs::PermissionsExt;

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
    async fn copies_that_were_left_are_seen_to_once_their_runs_are_over() {
        let w = World::new().await;
        let (run, copy) = w.run().await;
        std::fs::write(copy.join("notes/a.md"), "late").unwrap();
        let state = || async { w.store.file_copy(run).await.unwrap().unwrap().state };
        // It still runs.
        set_working(run, false);
        collect_left(&w.store, &w.host, None).await;
        assert_eq!(state().await, CopyState::Prepared);
        sqlx::query("UPDATE heartbeat_runs SET status = 'cancelled'")
            .execute(w.store.pool())
            .await
            .unwrap();
        // It is said to be over, and still stops.
        set_working(run, true);
        collect_left(&w.store, &w.host, None).await;
        assert_eq!(state().await, CopyState::Prepared);
        set_working(run, false);
        collect_left(&w.store, &w.host, Some(w.owner.agent_id)).await;
        assert_eq!(state().await, CopyState::Saved);
        assert_eq!(w.has("notes/a.md"), "late");
    }
}
