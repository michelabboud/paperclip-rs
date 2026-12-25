//! Further repositories in the folder of a task (W2-41 T3; TS
//! `services/managed-repository-checkout.ts` and
//! `services/execution-workspace-repositories.ts`).
//!
//! They are fetched as anybody could, without a login, key or setting of the
//! host. What is there already is never written over or put on another ref.

use std::collections::HashSet;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::git_close::filled_submodules;
use crate::git_login::Login;
use crate::git_worktree::{
    GitError, ask, folder_within, git, store_of, top_of, turn_of, worktrees,
};

/// Below the folder the task is worked on in.
pub const REPOSITORIES: &str = ".paperclip-repositories";
/// In the `.git` of each: for which request it was fetched, and what it was.
const OWNER: &str = "paperclip-workspace-owner.json";
/// The tags that came with it.
const TAGS: &str = "paperclip-fetched-tags";
/// Before the name of one that goes with its worktree. Nothing in it is asked
/// about any more, as it can be deleted in part.
const GOING: &str = ".paperclip-gone-";
/// Before the name of one that is being fetched.
const NEW: &str = ".paperclip-new-";
/// More is no note of ours.
const OWNER_BYTES: u64 = 4096;
const TAGS_BYTES: u64 = 64 << 20;
/// For one that is fetched whole.
const CLONE_TIMEOUT: Duration = Duration::from_secs(600);
/// Refs of its own that are looked at one by one; more count as new work.
const REFS_LOOKED_AT: usize = 200;
/// What git notes while something is not finished, and where the commits of
/// submodules are, which are not fetched with it.
const UNFINISHED: [&str; 9] = [
    "MERGE_HEAD",
    "MERGE_AUTOSTASH",
    "CHERRY_PICK_HEAD",
    "REVERT_HEAD",
    "BISECT_LOG",
    "rebase-merge",
    "rebase-apply",
    "sequencer",
    "modules",
];

/// Which repository is wanted, and where.
#[derive(Debug, Clone)]
pub struct RepositoryPlan {
    /// The folder the task is worked on in.
    pub root: PathBuf,
    /// The name of its own folder in [`REPOSITORIES`].
    pub name: String,
    pub address: String,
    /// A branch, tag or hash. Without one, what the repository usually is on.
    pub reference: Option<String>,
    /// The request it is fetched for.
    pub request: String,
    /// It is known to have been fetched for that before.
    pub known: bool,
    /// For one that not everybody may read.
    pub login: Option<Login>,
}

/// The repository of a project that has no folder of its own on this host.
#[derive(Debug, Clone)]
pub struct CheckoutPlan {
    /// A folder for it alone, which is there.
    pub place: PathBuf,
    pub address: String,
    /// See [`RepositoryPlan::reference`].
    pub reference: Option<String>,
    pub login: Option<Login>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Repository {
    /// It was fetched now, or before and that was not noted.
    Fetched {
        commit: String,
        /// `None` when it is on no branch.
        branch: Option<String>,
    },
    /// It is as whoever works there left it.
    There,
}

#[derive(Debug, thiserror::Error)]
pub enum RepositoryError {
    #[error("It has no branch, tag or commit \"{0}\"")]
    NoRef(String),
    #[error("It has no commits yet")]
    Empty,
    #[error("It does not exist, or not everybody may read it")]
    NotPublic,
    #[error("Something else is in its place, \"{0}\". Move that away.")]
    InTheWay(String),
    #[error(transparent)]
    Git(#[from] GitError),
}

impl From<std::io::Error> for RepositoryError {
    fn from(err: std::io::Error) -> Self {
        Self::Git(err.into())
    }
}

/// Goes with all that is in it, also when nobody waits for it any more.
struct Staging(PathBuf);

impl Drop for Staging {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// `None` when nothing is there.
async fn kind_of(path: &Path) -> std::io::Result<Option<std::fs::FileType>> {
    match tokio::fs::symlink_metadata(path).await {
        Ok(found) => Ok(Some(found.file_type())),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err),
    }
}

/// A note in the `.git` of a repository. `None` for what is no plain file.
async fn note_in(repository: &Path, name: &str, most: u64) -> Option<String> {
    let own = repository.join(".git");
    let note = own.join(name);
    let is_folder = kind_of(&own).await.ok()??.is_dir();
    if !is_folder || !kind_of(&note).await.ok()??.is_file() {
        return None;
    }
    let file = tokio::fs::File::open(note).await.ok()?;
    let mut text = String::new();
    let read = file.take(most + 1).read_to_string(&mut text).await.ok()?;
    (read as u64 <= most).then_some(text)
}

async fn owner_of(repository: &Path) -> Option<Value> {
    let said = note_in(repository, OWNER, OWNER_BYTES).await?;
    serde_json::from_str(&said).ok()
}

async fn write_new(path: &Path, text: &str) -> std::io::Result<()> {
    let mut new = tokio::fs::OpenOptions::new();
    let mut file = new.write(true).create_new(true).open(path).await?;
    file.write_all(text.as_bytes()).await?;
    file.flush().await
}

/// With nothing the host or its user set for git, and with no login but this.
pub(crate) async fn plain_git(
    folder: &Path,
    home: &Path,
    protocol: &str,
    login: Option<&Login>,
    args: &[&str],
) -> Result<String, GitError> {
    let home = home.to_string_lossy();
    let mut with = vec![
        // Logins can be in a file there that git does not say it reads.
        ("HOME", &*home),
        ("XDG_CONFIG_HOME", &*home),
        ("SSH_AUTH_SOCK", ""),
        ("GIT_CONFIG_GLOBAL", "/dev/null"),
        ("GIT_CONFIG_NOSYSTEM", "1"),
        ("GIT_ALLOW_PROTOCOL", protocol),
    ];
    with.extend(login.map(Login::variables).into_iter().flatten());
    git(folder, args, CLONE_TIMEOUT, &with).await
}

/// A repository that was fetched whole and is not in its place yet.
struct Fresh {
    folder: PathBuf,
    home: PathBuf,
    commit: String,
    branch: Option<String>,
}

/// Fetch a repository into `staging`, an empty folder, and check this out.
async fn fetch_whole(
    staging: &Path,
    address: &str,
    reference: Option<&str>,
    protocol: &str,
    login: Option<&Login>,
) -> Result<Fresh, RepositoryError> {
    let home = staging.join("home");
    tokio::fs::create_dir(&home).await?;
    let new = staging.join("repository");
    let args = [
        "clone",
        "--quiet",
        "--no-checkout",
        "--template=",
        "--end-of-options",
        address,
        "repository",
    ];
    let cloned = plain_git(staging, &home, protocol, login, &args).await;
    cloned.map_err(|err| match err {
        GitError::Failed(why)
            if [
                "could not read Username",
                "not found",
                "Authentication failed",
            ]
            .iter()
            .any(|said| why.contains(said)) =>
        {
            RepositoryError::NotPublic
        }
        err => err.into(),
    })?;
    let run = async |args: &[&str]| plain_git(&new, &home, protocol, None, args).await;
    let find = async |name: &str| {
        let commit = format!("{name}^{{commit}}");
        let args = [
            "rev-parse",
            "--verify",
            "--quiet",
            "--end-of-options",
            &commit,
        ];
        match run(&args).await {
            Ok(hash) => Ok(Some(hash)),
            Err(GitError::Failed(_)) => Ok(None),
            Err(err) => Err(err),
        }
    };
    match reference {
        None => {
            find("HEAD").await?.ok_or(RepositoryError::Empty)?;
            run(&["reset", "--hard", "--quiet"]).await?;
        }
        Some(name) => {
            let of_remote = format!("refs/remotes/origin/{name}");
            if find(&of_remote).await?.is_some() {
                let args = ["checkout", "--quiet", "--force", "-B", name, "--track"];
                run(&[&args[..], &[&of_remote, "--"]].concat()).await?;
            } else {
                let hash = find(name).await?;
                let hash = hash.ok_or_else(|| RepositoryError::NoRef(name.to_owned()))?;
                run(&["checkout", "--quiet", "--force", "--detach", &hash, "--"]).await?;
            }
        }
    }
    let commit = find("HEAD").await?.ok_or(RepositoryError::Empty)?;
    let branch = match run(&["symbolic-ref", "--quiet", "--short", "HEAD"]).await {
        Ok(branch) => Some(branch),
        Err(GitError::Failed(_)) => None,
        Err(err) => return Err(err.into()),
    };
    Ok(Fresh {
        folder: new,
        home,
        commit,
        branch,
    })
}

/// Have the repository there.
pub async fn have_repository(plan: &RepositoryPlan) -> Result<Repository, RepositoryError> {
    have(plan, "https").await
}

/// With the way it may be fetched, which is another one in tests.
pub(crate) async fn have(
    plan: &RepositoryPlan,
    protocol: &str,
) -> Result<Repository, RepositoryError> {
    let root = tokio::fs::canonicalize(&plan.root).await?;
    let all = folder_within(&root, &[REPOSITORIES]).await?;
    let shown = format!("{REPOSITORIES}/{}", plan.name);
    let in_the_way = || RepositoryError::InTheWay(shown.clone());
    let turn = turn_of(&all);
    let _turn = turn.lock().await;

    let place = all.join(&plan.name);
    if let Some(found) = kind_of(&place).await? {
        if !found.is_dir() {
            return Err(in_the_way());
        }
        if plan.known {
            return Ok(Repository::There);
        }
        // The server can have ended before it was noted.
        let owner = owner_of(&place).await.unwrap_or_default();
        let commit = owner["pinnedCommit"].as_str().filter(|hash| is_hash(hash));
        return match commit {
            Some(commit) if owner["repositoryId"] == *plan.request => Ok(Repository::Fetched {
                commit: commit.to_owned(),
                branch: owner["branch"].as_str().map(str::to_owned),
            }),
            _ => Err(in_the_way()),
        };
    }

    let staging = all.join(format!("{NEW}{}", plan.name));
    match kind_of(&staging).await? {
        // Left when the server ended meanwhile. Nobody works in it.
        Some(found) if found.is_dir() => tokio::fs::remove_dir_all(&staging).await?,
        Some(_) => return Err(in_the_way()),
        None => {}
    }
    tokio::fs::create_dir(&staging).await?;
    let staging = Staging(staging);
    let reference = plan.reference.as_deref();
    let login = plan.login.as_ref();
    let fresh = fetch_whole(&staging.0, &plan.address, reference, protocol, login).await?;
    let Fresh {
        folder: new,
        home,
        commit,
        branch,
    } = fresh;
    let tags = ["for-each-ref", REF_LINE, "refs/tags"];
    let tags = plain_git(&new, &home, protocol, None, &tags).await?;
    let notes = new.join(".git");
    write_new(&notes.join(TAGS), &tags).await?;
    let owner = json!({ "version": 1, "repositoryId": plan.request, "pinnedCommit": commit,
        "branch": branch });
    write_new(&notes.join(OWNER), &owner.to_string()).await?;
    // Over nothing but an empty folder.
    match tokio::fs::rename(&new, &place).await {
        Ok(()) => Ok(Repository::Fetched { commit, branch }),
        Err(err)
            if matches!(
                err.kind(),
                ErrorKind::DirectoryNotEmpty | ErrorKind::AlreadyExists | ErrorKind::NotADirectory
            ) =>
        {
            Err(in_the_way())
        }
        Err(err) => Err(err.into()),
    }
}

/// Beside a checkout: how it was fetched.
const FETCHED: &str = "fetched.json";
/// What a server that ended left is not older than this while it is written.
const GIVEN_UP: Duration = Duration::from_secs(24 * 60 * 60);

/// Where the checkout is, or will be.
pub fn checkout_in(place: &Path) -> PathBuf {
    place.join("repository")
}

/// How a checkout that is there was fetched.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckedOut {
    /// Not everybody could. Also when that is not known.
    pub took_login: bool,
    /// See [`RepositoryPlan::reference`]. `None` when it is not known.
    pub reference: Option<Option<String>>,
}

/// `None` when it is not there.
pub async fn is_checked_out(place: &Path) -> std::io::Result<Option<CheckedOut>> {
    let own = checkout_in(place).join(".git");
    if !kind_of(&own).await?.is_some_and(|found| found.is_dir()) {
        return Ok(None);
    }
    let note = tokio::fs::read(place.join(FETCHED)).await;
    let note: Value = serde_json::from_slice(&note.unwrap_or_default()).unwrap_or_default();
    Ok(Some(CheckedOut {
        took_login: note["login"] != false,
        reference: note
            .is_object()
            .then(|| note["ref"].as_str().map(str::to_owned)),
    }))
}

/// Have the checkout of a project there. What is in it already stays.
pub async fn have_checkout(plan: &CheckoutPlan) -> Result<PathBuf, RepositoryError> {
    check_out(plan, "https").await
}

async fn check_out(plan: &CheckoutPlan, protocol: &str) -> Result<PathBuf, RepositoryError> {
    let place = tokio::fs::canonicalize(&plan.place).await?;
    let turn = turn_of(&place);
    let _turn = turn.lock().await;
    let folder = checkout_in(&place);
    if is_checked_out(&place).await?.is_some() {
        return Ok(folder);
    }
    let in_the_way = || RepositoryError::InTheWay("repository".to_owned());
    if kind_of(&folder).await?.is_some() {
        return Err(in_the_way());
    }
    clear_given_up(&place).await?;
    // Another server can do the same.
    let staging = place.join(format!("{NEW}{}", uuid::Uuid::new_v4()));
    tokio::fs::create_dir(&staging).await?;
    let staging = Staging(staging);
    let (reference, login) = (plan.reference.as_deref(), plan.login.as_ref());
    let fresh = fetch_whole(&staging.0, &plan.address, reference, protocol, login).await?;
    let note = json!({ "login": login.is_some(), "ref": reference });
    tokio::fs::write(place.join(FETCHED), note.to_string()).await?;
    match tokio::fs::rename(&fresh.folder, &folder).await {
        Ok(()) => Ok(folder),
        Err(_) if is_checked_out(&place).await?.is_some() => Ok(folder),
        Err(_) if kind_of(&folder).await?.is_some() => Err(in_the_way()),
        Err(err) => Err(err.into()),
    }
}

/// Delete what servers that ended were fetching here.
async fn clear_given_up(place: &Path) -> std::io::Result<()> {
    let clear = async |path: &Path| -> std::io::Result<()> {
        let found = tokio::fs::symlink_metadata(path).await?;
        let old = found.modified()?.elapsed().is_ok_and(|age| age > GIVEN_UP);
        if old && found.is_dir() {
            tokio::fs::remove_dir_all(path).await?;
        }
        Ok(())
    };
    let mut entries = tokio::fs::read_dir(place).await?;
    while let Some(entry) = entries.next_entry().await? {
        if entry.file_name().to_string_lossy().starts_with(NEW) {
            match clear(&entry.path()).await {
                // Another server is done with it, or clears it too.
                Err(err) if err.kind() == ErrorKind::NotFound => {}
                done => done?,
            }
        }
    }
    Ok(())
}

/// Bring a branch of `origin` up to date with a login. That is done in a
/// repository of its own, as the settings of this one can be of whoever works
/// in it, and could send the login elsewhere. `repository` is a checkout, and
/// that other one is beside it for as long as this takes.
pub(crate) async fn fetch_with_login(
    repository: &Path,
    login: &Login,
    branch: &str,
    protocol: &str,
) -> Result<(), GitError> {
    let store = store_of(repository).await?;
    let place = repository.parent().unwrap_or(repository);
    clear_given_up(place).await?;
    let staging = place.join(format!("{NEW}{}", uuid::Uuid::new_v4()));
    let mut builder = tokio::fs::DirBuilder::new();
    #[cfg(unix)]
    builder.mode(0o700);
    builder.create(&staging).await?;
    let staging = Staging(staging);
    let (home, bare) = (staging.0.join("home"), staging.0.join("bare"));
    tokio::fs::create_dir(&home).await?;
    let init = ["init", "--bare", "--quiet", "--template=", "bare"];
    plain_git(&staging.0, &home, "file", None, &init).await?;
    // With what is there, so that only the rest is sent.
    let info = bare.join("objects").join("info");
    tokio::fs::create_dir_all(&info).await?;
    let known = format!("{}\n", store.join("objects").display());
    tokio::fs::write(info.join("alternates"), known).await?;
    let fetch = async |protocol: &str, login: Option<&Login>, from: &str, refs: &str| {
        let args = [
            // Else git asks the repository it borrows from for its refs, with
            // the settings of that one.
            "-c",
            "core.alternateRefsCommand=true",
            "fetch",
            "--quiet",
            "--no-tags",
            "--no-recurse-submodules",
            "--upload-pack=git-upload-pack",
            "--end-of-options",
            from,
            refs,
        ];
        plain_git(&bare, &home, protocol, login, &args).await
    };
    let refs = "+refs/remotes/origin/*:refs/known/*";
    fetch("file", None, &store.to_string_lossy(), refs).await?;
    let refs = format!("+refs/heads/{branch}:refs/heads/{branch}");
    fetch(protocol, Some(login), login.address(), &refs).await?;
    let from = bare.to_string_lossy();
    let refs = format!("+refs/heads/{branch}:refs/remotes/origin/{branch}");
    let args = [
        "fetch",
        "--quiet",
        "--no-tags",
        "--no-recurse-submodules",
        "--upload-pack=git-upload-pack",
        "--end-of-options",
        &from,
        &refs,
    ];
    plain_git(repository, &home, "file", None, &args).await?;
    Ok(())
}

const REF_LINE: &str = "--format=%(objectname) %(refname)";

fn is_hash(text: &str) -> bool {
    matches!(text.len(), 40..=64) && text.bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// Whether anything is where a repository would be put.
pub async fn is_repository_there(root: &Path, name: &str) -> std::io::Result<bool> {
    let place = root.join(REPOSITORIES).join(name);
    Ok(kind_of(&place).await?.is_some())
}

/// Whether `name`, a folder in a worktree, is where a repository is put.
pub(crate) fn is_place(name: &str) -> bool {
    let name = name.strip_prefix(REPOSITORIES);
    let name = name.and_then(|name| name.strip_prefix('/'));
    name.is_some_and(|name| !name.is_empty() && !name.contains('/') && !name.starts_with(GOING))
}

/// Whether `name`, a folder in a worktree, is in what [`take_repositories`]
/// did not get to delete. Only so for a worktree whose removal has begun.
pub fn is_left_over(name: &str) -> bool {
    let name = name.strip_prefix(REPOSITORIES);
    let name = name.and_then(|name| name.strip_prefix('/'));
    name.is_some_and(|name| name.starts_with(GOING))
}

/// Delete the repositories in a worktree that goes, `names` of which were
/// found to hold nothing else, and what is left over from before. Each gets
/// another name first: a part of one looks like one with work in it.
pub(crate) async fn take_repositories(folder: &Path, names: &[String]) -> Result<(), GitError> {
    let all = folder.join(REPOSITORIES);
    if !kind_of(&all).await?.is_some_and(|found| found.is_dir()) {
        return Ok(());
    }
    if tokio::fs::canonicalize(&all).await? != all {
        return Err(GitError::ParentOutside);
    }
    clear(&all, GOING).await?;
    for name in names.iter().filter(|name| is_place(name)) {
        let place = folder.join(name);
        if let Some(name) = place.file_name().and_then(|name| name.to_str()) {
            tokio::fs::rename(&place, all.join(format!("{GOING}{name}"))).await?;
        }
    }
    clear(&all, GOING).await
}

/// Delete all with such a name.
async fn clear(all: &Path, prefix: &str) -> Result<(), GitError> {
    let mut entries = tokio::fs::read_dir(all).await?;
    while let Some(entry) = entries.next_entry().await? {
        if !entry.file_name().to_string_lossy().starts_with(prefix) {
            continue;
        }
        if entry.file_type().await?.is_dir() {
            tokio::fs::remove_dir_all(entry.path()).await?;
        } else {
            tokio::fs::remove_file(entry.path()).await?;
        }
    }
    Ok(())
}

/// Delete what was being fetched when a server ended. Nobody works in that,
/// and nobody may want it any more.
pub async fn clear_unfinished(root: &Path) -> Result<(), GitError> {
    let all = tokio::fs::canonicalize(root).await?.join(REPOSITORIES);
    if !kind_of(&all).await?.is_some_and(|found| found.is_dir()) {
        return Ok(());
    }
    let turn = turn_of(&all);
    let _turn = turn.lock().await;
    clear(&all, NEW).await
}

/// Whether a repository that was fetched holds nothing that its remote does
/// not have, as far as it knows. Files git ignores there are not asked about.
pub(crate) async fn is_only_fetched(folder: &Path) -> Result<bool, GitError> {
    match only_fetched(folder).await {
        // Nor when git cannot say.
        Err(GitError::Failed(_)) => Ok(false),
        found => found,
    }
}

async fn only_fetched(folder: &Path) -> Result<bool, GitError> {
    let Some(owner) = owner_of(folder).await else {
        return Ok(false);
    };
    let Some(known_tags) = note_in(folder, TAGS, TAGS_BYTES).await else {
        return Ok(false);
    };
    let own = folder.join(".git");
    if top_of(folder).await?.as_deref() != Some(folder) || store_of(folder).await? != own {
        return Ok(false);
    }
    for name in UNFINISHED {
        if kind_of(&own.join(name)).await?.is_some() {
            return Ok(false);
        }
    }
    // What is in another worktree of it would be left without it.
    if worktrees(folder).await?.len() != 1 {
        return Ok(false);
    }
    // Git was told not to look at some of its files.
    let files = ask(folder, &["ls-files", "-v", "-z"]).await?;
    let mut files = files.split('\0').filter(|file| !file.is_empty());
    if files.any(|file| !file.starts_with("H ")) {
        return Ok(false);
    }
    // Nor does it say what somebody put in the place of a submodule.
    if !filled_submodules(folder).await?.is_empty() {
        return Ok(false);
    }
    let status = [
        "--no-optional-locks",
        "status",
        "--porcelain=v1",
        "--untracked-files=all",
        "--ignore-submodules=none",
        "-z",
    ];
    if !ask(folder, &status).await?.is_empty() {
        return Ok(false);
    }
    let known_tags: HashSet<&str> = known_tags.lines().collect();
    let refs = ask(folder, &["for-each-ref", REF_LINE]).await?;
    let mut new = vec!["HEAD"];
    for line in refs.lines() {
        let Some((hash, name)) = line.split_once(' ') else {
            return Ok(false);
        };
        if !name.starts_with("refs/remotes/origin/") && !known_tags.contains(line) {
            new.push(hash);
        }
    }
    if new.len() > REFS_LOOKED_AT {
        return Ok(false);
    }
    let mut args = vec!["rev-list", "--max-count=1"];
    args.extend(new);
    args.extend(["--not", "--remotes=origin"]);
    // A tag or commit that no branch of the remote has.
    let pin = owner["pinnedCommit"].as_str().filter(|hash| is_hash(hash));
    args.extend(pin);
    Ok(ask(folder, &args).await?.is_empty())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::git_worktree::tests::Home;

    fn plan(home: &Home, reference: Option<&str>) -> RepositoryPlan {
        RepositoryPlan {
            root: home.0.join("near"),
            name: "one".to_owned(),
            address: format!("file://{}", home.0.join("far").display()),
            reference: reference.map(str::to_owned),
            request: "asked".to_owned(),
            known: false,
            login: None,
        }
    }

    async fn fetched(plan: &RepositoryPlan) -> (String, Option<String>) {
        match have(plan, "file").await.unwrap() {
            Repository::Fetched { commit, branch } => (commit, branch),
            Repository::There => panic!("it was there"),
        }
    }

    #[tokio::test]
    async fn a_repository_is_put_beside_the_files_of_the_task() {
        let home = Home::new();
        let first = home.git("far", &["rev-parse", "HEAD"]);
        home.git("far", &["checkout", "-q", "-b", "side/one"]);
        let second = home.commit("far", "two");
        home.git("far", &["tag", "v1"]);
        home.git("far", &["checkout", "-q", "main"]);
        let main = Some("main".to_owned());
        let place = home.0.join("near").join(REPOSITORIES).join("one");
        for (asked, commit, branch) in [
            (None, &first, main.clone()),
            (Some("main"), &first, main.clone()),
            (Some("side/one"), &second, Some("side/one".to_owned())),
            (Some("v1"), &second, None),
            (Some(second.as_str()), &second, None),
        ] {
            let plan = plan(&home, asked);
            assert_eq!(fetched(&plan).await, (commit.clone(), branch), "{asked:?}");
            assert_eq!(
                &home.git("near/.paperclip-repositories/one", &["rev-parse", "HEAD"]),
                commit
            );
            // The repository around it does not see it.
            assert_eq!(home.git("near", &["status", "--porcelain"]), "");
            assert!(is_only_fetched(&place).await.unwrap(), "{asked:?}");
            std::fs::remove_dir_all(&place).unwrap();
        }
        // What a server that ended left goes, and nothing else.
        let near = home.0.join("near");
        clear_unfinished(&near).await.unwrap();
        for name in [".paperclip-new-one/repository", "two"] {
            std::fs::create_dir_all(near.join(REPOSITORIES).join(name)).unwrap();
        }
        clear_unfinished(&near).await.unwrap();
        assert!(!near.join(REPOSITORIES).join(".paperclip-new-one").exists());
        std::fs::remove_dir(near.join(REPOSITORIES).join("two")).unwrap();
        // Nothing else is left behind.
        let left = std::fs::read_dir(place.parent().unwrap()).unwrap();
        let left: Vec<_> = left.map(|one| one.unwrap().file_name()).collect();
        assert_eq!(left, [".gitignore"]);
    }

    #[tokio::test]
    async fn a_project_gets_a_checkout_once() {
        let home = Home::new();
        let place = home.0.join("place");
        std::fs::create_dir(&place).unwrap();
        home.git("far", &["checkout", "-q", "-b", "side"]);
        let side = home.commit("far", "two");
        let mut plan = CheckoutPlan {
            place: place.clone(),
            address: format!("file://{}", home.0.join("far").display()),
            reference: Some("gone".to_owned()),
            login: None,
        };
        let said = check_out(&plan, "file").await.unwrap_err();
        assert!(matches!(said, RepositoryError::NoRef(_)), "{said}");
        assert_eq!(is_checked_out(&place).await.unwrap(), None);
        assert_eq!(std::fs::read_dir(&place).unwrap().count(), 0);
        plan.reference = Some("side".to_owned());
        let (one, two) = tokio::join!(check_out(&plan, "file"), check_out(&plan, "file"));
        let folder = one.unwrap();
        assert_eq!(folder, two.unwrap());
        assert_eq!(home.git("place/repository", &["rev-parse", "HEAD"]), side);
        let mut fetched = CheckedOut {
            took_login: false,
            reference: Some(plan.reference.clone()),
        };
        let found = is_checked_out(&place).await.unwrap();
        assert_eq!(found.as_ref(), Some(&fetched));
        // What somebody did there stays.
        std::fs::write(folder.join("file"), "mine").unwrap();
        check_out(&plan, "file").await.unwrap();
        assert_eq!(
            std::fs::read_to_string(folder.join("file")).unwrap(),
            "mine"
        );
        assert_eq!(std::fs::read_dir(&place).unwrap().count(), 2);
        // One that took a login is known by that, and what a server that
        // ended left beside it goes after a while.
        let other = home.0.join("other");
        let [old, new] = ["old", "new"].map(|name| other.join(format!("{NEW}{name}")));
        for left in [&old, &new] {
            std::fs::create_dir_all(left.join("objects")).unwrap();
        }
        let before = std::time::SystemTime::now() - 2 * GIVEN_UP;
        let handle = std::fs::File::open(&old).unwrap();
        handle.set_modified(before).unwrap();
        plan.place = other.clone();
        plan.login = Some(Login::new(&plan.address, "word"));
        check_out(&plan, "file").await.unwrap();
        assert!(!old.exists() && new.exists());
        fetched.took_login = true;
        assert_eq!(is_checked_out(&other).await.unwrap(), Some(fetched));
        let all = std::fs::read_to_string(other.join(FETCHED)).unwrap();
        assert!(!all.contains("word"), "{all}");
    }

    #[tokio::test]
    async fn a_branch_is_brought_up_to_date_with_a_login() {
        let home = Home::new();
        let near = home.0.join("near");
        let new = home.commit("far", "two");
        // Whoever works there cannot lead it elsewhere.
        for setting in ["http.proxy", "url.file:///nowhere/.insteadOf"] {
            home.git("near", &["config", setting, "file:///"]);
        }
        let far = format!("file://{}", home.0.join("far").display());
        let login = Login::new(&far, "word");
        fetch_with_login(&near, &login, "main", "file")
            .await
            .unwrap();
        assert_eq!(home.git("near", &["rev-parse", "origin/main"]), new);
        let gone = fetch_with_login(&near, &login, "gone", "file").await;
        assert!(matches!(gone, Err(GitError::Failed(_))), "{gone:?}");
    }

    #[tokio::test]
    async fn what_is_there_stays_as_it_is() {
        let home = Home::new();
        let mut plan = plan(&home, None);
        let place = home.0.join("near").join(REPOSITORIES).join("one");
        let first = fetched(&plan).await;
        std::fs::write(place.join("file"), "mine").unwrap();
        home.commit("far", "two");
        // The same request, when it was not noted, and when it was.
        assert_eq!(fetched(&plan).await, first);
        plan.known = true;
        assert_eq!(have(&plan, "file").await.unwrap(), Repository::There);
        assert_eq!(std::fs::read_to_string(place.join("file")).unwrap(), "mine");
        // Another one does not get it.
        plan.known = false;
        plan.request = "other".to_owned();
        let said = have(&plan, "file").await.unwrap_err();
        assert!(matches!(said, RepositoryError::InTheWay(_)), "{said}");
        assert_eq!(std::fs::read_to_string(place.join("file")).unwrap(), "mine");
        assert!(is_repository_there(&plan.root, "one").await.unwrap());
        assert!(!is_repository_there(&plan.root, "two").await.unwrap());
    }

    #[tokio::test]
    async fn a_link_leads_nowhere() {
        let home = Home::new();
        let plan = plan(&home, None);
        let away = home.0.join("away");
        std::fs::create_dir(&away).unwrap();
        let all = home.0.join("near").join(REPOSITORIES);
        std::os::unix::fs::symlink(&away, &all).unwrap();
        assert!(have(&plan, "file").await.is_err());
        std::fs::remove_file(&all).unwrap();
        std::fs::create_dir(&all).unwrap();
        for name in ["one", ".paperclip-new-one"] {
            std::os::unix::fs::symlink(&away, all.join(name)).unwrap();
            let said = have(&plan, "file").await.unwrap_err();
            assert!(matches!(said, RepositoryError::InTheWay(_)), "{said}");
            std::fs::remove_file(all.join(name)).unwrap();
        }
        assert_eq!(std::fs::read_dir(&away).unwrap().count(), 0);
        fetched(&plan).await;
    }

    #[tokio::test]
    async fn what_cannot_be_fetched_leaves_nothing() {
        let home = Home::new();
        let none = plan(&home, Some("gone"));
        let said = have(&none, "file").await.unwrap_err();
        assert!(matches!(said, RepositoryError::NoRef(_)), "{said}");
        home.git(".", &["init", "-q", "empty"]);
        let mut empty = plan(&home, None);
        empty.address = format!("file://{}", home.0.join("empty").display());
        let said = have(&empty, "file").await.unwrap_err();
        assert!(matches!(said, RepositoryError::Empty), "{said}");
        // A file of this host is not fetched for anybody.
        assert!(have_repository(&plan(&home, None)).await.is_err());
        let left = std::fs::read_dir(home.0.join("near").join(REPOSITORIES)).unwrap();
        assert_eq!(left.count(), 1);
    }

    #[tokio::test]
    async fn work_that_is_only_there_is_seen() {
        let home = Home::new();
        home.git("far", &["checkout", "-q", "-b", "side"]);
        home.commit("far", "two");
        home.git("far", &["tag", "v1"]);
        home.git("far", &["checkout", "-q", "main"]);
        home.git("far", &["branch", "-q", "-D", "side"]);
        let at = "near/.paperclip-repositories/one";
        let place = home.0.join(at);
        let begin = async || {
            let _ = std::fs::remove_dir_all(&place);
            fetched(&plan(&home, None)).await;
            // The tag no branch has came with it.
            assert!(is_only_fetched(&place).await.unwrap());
        };
        let changes: [&dyn Fn(); 8] = [
            &|| std::fs::write(place.join("new"), "x").unwrap(),
            &|| std::fs::write(place.join("file"), "x").unwrap(),
            &|| {
                std::fs::write(place.join("file"), "x").unwrap();
                home.git(at, &["update-index", "--assume-unchanged", "file"]);
            },
            &|| {
                home.commit(at, "mine");
            },
            &|| {
                home.git(at, &["checkout", "-q", "-b", "mine"]);
                home.commit(at, "mine");
                home.git(at, &["checkout", "-q", "main"]);
            },
            &|| {
                home.commit(at, "mine");
                home.git(at, &["tag", "mine"]);
                home.git(at, &["reset", "-q", "--hard", "origin/main"]);
            },
            &|| {
                std::fs::write(place.join("file"), "x").unwrap();
                home.git(at, &["stash", "-q"]);
            },
            &|| std::fs::remove_file(place.join(".git").join(OWNER)).unwrap(),
        ];
        for (which, change) in changes.iter().enumerate() {
            begin().await;
            change();
            assert!(!is_only_fetched(&place).await.unwrap(), "{which}");
        }
        // Git does not say a word of what lies in the place of a submodule.
        let head = home.git("far", &["rev-parse", "HEAD"]);
        let link = format!("160000,{head},sub");
        home.git("far", &["update-index", "--add", "--cacheinfo", &link]);
        home.git("far", &["commit", "-q", "-m", "submodule"]);
        begin().await;
        std::fs::write(place.join("sub/mine"), "mine").unwrap();
        assert_eq!(home.git(at, &["status", "--porcelain"]), "");
        assert!(!is_only_fetched(&place).await.unwrap());
        // What the remote got is not only there.
        begin().await;
        home.git(at, &["checkout", "-q", "-b", "sent"]);
        home.commit(at, "mine");
        home.git(at, &["push", "-q", "origin", "sent"]);
        assert!(is_only_fetched(&place).await.unwrap());
        for (name, expected) in [
            (".paperclip-repositories/one", true),
            (".paperclip-repositories/one/deeper", false),
            (".paperclip-repositories/", false),
            (".paperclip-repositories", false),
            (".paperclip-repositories/.paperclip-gone-one", false),
            ("other/one", false),
        ] {
            assert_eq!(is_place(name), expected, "{name}");
            assert_eq!(is_left_over(name), name.contains("gone"), "{name}");
        }
    }
}
