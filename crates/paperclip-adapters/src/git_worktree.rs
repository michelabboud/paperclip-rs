//! Worktrees of a repository on this host (W2-40 E2c; TS
//! `realizeExecutionWorkspace` in `services/workspace-runtime.ts`).
//!
//! Git runs without the hooks of the repository and without the keys and
//! settings of the server. Names are handed to it as full refs or hashes.
//! Whoever can write the settings of a repository can still have it run a
//! program as the server's user: a filter, or a helper for logins.

use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, LazyLock, Mutex, PoisonError};
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;

use crate::LocalChild;
use crate::git_login::Login;
use crate::git_repositories::fetch_with_login;

/// For what only looks at the repository or adds a worktree of it. A big
/// one takes its time to be written out.
pub(crate) const LOCAL_TIMEOUT: Duration = Duration::from_secs(600);
const FETCH_TIMEOUT: Duration = Duration::from_secs(120);
/// Of what git says when it fails.
const SAID_CHARS: usize = 2000;
/// Letters of a branch that is named by a template (TS
/// `sanitizeBranchName`).
const BRANCH_CHARS: usize = 120;
const USUAL_BRANCH: &str = "paperclip-work";
/// Below the repository, as in the original.
const USUAL_PARENT: [&str; 2] = [".paperclip", "worktrees"];
/// What git needs to work and to reach a remote as the user of the host.
const PASSED_ON: [&str; 9] = [
    "PATH",
    "HOME",
    "USER",
    "LOGNAME",
    "TMPDIR",
    "XDG_CONFIG_HOME",
    "SSH_AUTH_SOCK",
    "SSL_CERT_FILE",
    "SSL_CERT_DIR",
];
/// Commands that the repository or an address could name.
const WITHOUT: [&str; 5] = [
    "core.hooksPath=/dev/null",
    "core.fsmonitor=false",
    "protocol.ext.allow=never",
    "submodule.recurse=false",
    // Nothing that goes on after git is done.
    "maintenance.auto=false",
];
const USUAL_SSH: &str = "ssh -o BatchMode=yes";

#[derive(Debug, thiserror::Error)]
pub enum GitError {
    #[error("git cannot be started: {0}")]
    NoGit(String),
    #[error("The folder of the project is not in a git repository")]
    NoRepository,
    /// As when its `.git` names the one of another project.
    #[error("The folder of the project belongs to a git repository that is somewhere else")]
    RepositoryElsewhere,
    #[error("\"{0}\" is not a valid name of a branch")]
    BranchName(String),
    #[error("The base \"{base}\" was not found{}", because(.why))]
    NoBase { base: String, why: Option<String> },
    /// `folder` is for whoever runs the host.
    #[error("The branch \"{branch}\" is checked out elsewhere")]
    BranchInUse { branch: String, folder: PathBuf },
    #[error("The folder for the worktree of \"{branch}\" is there and is no worktree of it")]
    FolderInUse { branch: String, folder: PathBuf },
    #[error("A folder in the repository or workspace leads out of it")]
    ParentOutside,
    #[error(
        "The worktree holds a repository of its own in \"{0}\", or files in the place of one, which \
         cannot be saved. Move them away."
    )]
    Nested(String),
    #[error("Files changed meanwhile. Try again.")]
    StillUsed,
    #[error(
        "Git was told to leave out \"{0}\", so it is not saved, and it is in the way. Move it away."
    )]
    InTheWay(String),
    #[error("Somebody locked the worktree with git. Unlock it first.")]
    Locked,
    /// Whoever wants it removed could not go on.
    #[error("{0}")]
    Kept(String),
    /// As when the folder of the project got another name.
    #[error(
        "The folder this worktree was kept in is not there any more. Bring it back, or close the \
         workspace of the task."
    )]
    PlaceGone,
    #[error("git took too long")]
    Timeout,
    /// By somebody else; it could not clean up.
    #[error("git was stopped before it was done")]
    Stopped,
    #[error("git failed: {0}")]
    Failed(String),
    #[error("The folder for worktrees could not be made: {0}")]
    Folder(#[from] std::io::Error),
}

fn because(why: &Option<String>) -> String {
    why.as_ref()
        .map_or_else(String::new, |why| format!(": {why}"))
}

/// Which worktree is wanted.
#[derive(Debug, Clone, Default)]
pub struct WorktreePlan {
    /// The folder of the project, somewhere in the repository.
    pub folder: PathBuf,
    /// Made unless it is there.
    pub branch: String,
    /// What a new branch starts from: a branch, one of a remote, a tag or a
    /// hash. Without one, the usual branch of the repository.
    pub base: Option<String>,
    /// Where worktrees are kept, when not in the repository.
    pub parent: Option<PathBuf>,
    /// The folder itself, for one that was made before.
    pub place: Option<PathBuf>,
    /// The folder is known to be of the same work, so it is used again also
    /// when that went on on another branch.
    pub same_work: bool,
    /// For an `origin` that not everybody may read.
    pub login: Option<Login>,
}

/// Where a worktree belongs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorktreePlace {
    pub repository: PathBuf,
    pub folder: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Worktree {
    pub repository: PathBuf,
    pub folder: PathBuf,
    /// The one it is on; `HEAD` when on none.
    pub branch: String,
    pub base: String,
    pub base_hash: String,
    /// It was not there before.
    pub created: bool,
    /// Nor was its branch, so it may go again with the worktree.
    pub branch_created: bool,
    pub warnings: Vec<String>,
}

/// A name for a branch from any text.
pub fn branch_name(text: &str) -> String {
    let mut name = String::new();
    for c in text.trim().chars() {
        let kept = c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '/' | '-');
        let c = if kept { c } else { '-' };
        if !(c == '-' && name.ends_with('-')) {
            name.push(c);
        }
    }
    let ends = |c: char| matches!(c, '-' | '/' | '.');
    let mut name: String = name.trim_matches(ends).chars().take(BRANCH_CHARS).collect();
    loop {
        // Taking one thing off can lay another bare.
        let shorter = allowed(&name);
        let shorter = shorter.trim_matches(ends);
        if shorter == name {
            break;
        }
        name = shorter.to_owned();
    }
    if matches!(name.as_str(), "" | "HEAD") {
        return USUAL_BRANCH.to_owned();
    }
    name
}

/// Without what git allows in no part of a name.
fn allowed(name: &str) -> String {
    let parts = name.split('/').map(|part| {
        let mut part = part.to_owned();
        while part.contains("..") {
            part = part.replace("..", ".");
        }
        let mut part = part.trim_matches('.');
        while let Some(shorter) = part.strip_suffix(".lock") {
            part = shorter.trim_end_matches('.');
        }
        part.to_owned()
    });
    let parts: Vec<String> = parts.filter(|part| !part.is_empty()).collect();
    parts.join("/")
}

/// Addresses in a message without their login and query.
fn without_logins(text: &str) -> String {
    let mut parts = text.split("://");
    let mut clean = parts.next().unwrap_or_default().to_owned();
    for part in parts {
        let ends = |c: char| c.is_whitespace() || matches!(c, '\'' | '"' | '<' | '>');
        let (address, rest) = part.split_at(part.find(ends).unwrap_or(part.len()));
        let (address, query) = match address.split_once('?') {
            Some((address, _)) => (address, "?***"),
            None => (address, ""),
        };
        let address = address.rsplit('@').next().unwrap_or(address);
        clean.push_str("://");
        for text in [address, query, rest] {
            clean.push_str(text);
        }
    }
    clean
}

async fn read_all(
    from: Option<&mut (impl AsyncRead + Unpin)>,
    to: &mut Vec<u8>,
    most: u64,
) -> std::io::Result<()> {
    if let Some(from) = from {
        from.take(most.saturating_add(1)).read_to_end(to).await?;
    }
    if to.len() as u64 > most {
        return Err(std::io::ErrorKind::FileTooLarge.into());
    }
    Ok(())
}

/// Run git in `folder`, with `more` in its environment. What it writes, or
/// why not.
pub(crate) async fn git(
    folder: &Path,
    args: &[&str],
    timeout: Duration,
    more: &[(&str, &str)],
) -> Result<String, GitError> {
    git_up_to(u64::MAX, folder, args, timeout, more).await
}

/// The same, but git is stopped when it writes more than `most` bytes.
pub(crate) async fn git_up_to(
    most: u64,
    folder: &Path,
    args: &[&str],
    timeout: Duration,
    more: &[(&str, &str)],
) -> Result<String, GitError> {
    let mut command = Command::new("git");
    command.env_clear();
    for key in PASSED_ON {
        if let Some(value) = std::env::var_os(key) {
            command.env(key, value);
        }
    }
    command
        .env("LC_ALL", "C")
        .env("GIT_TERMINAL_PROMPT", "0")
        // Empty, they go before what the repository names.
        .env("GIT_ASKPASS", "")
        .env("GIT_PROXY_COMMAND", "")
        .env("GIT_SSH_COMMAND", USUAL_SSH)
        .envs(more.iter().copied());
    for setting in WITHOUT {
        command.args(["-c", setting]);
    }
    command
        .args(args)
        .current_dir(folder)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let no_git = |err: std::io::Error| match err.kind() {
        std::io::ErrorKind::FileTooLarge => GitError::Failed("it wrote too much".to_owned()),
        _ => GitError::NoGit(err.to_string()),
    };
    // Ends with all it started when nobody waits any more, or the server is
    // made to stop: one that is left would go on writing.
    let mut child = LocalChild::spawn(command).map_err(no_git)?;
    let (mut stdout, mut stderr) = (child.take_stdout(), child.take_stderr());
    let done = async {
        let (mut said, mut why) = (Vec::new(), Vec::new());
        tokio::try_join!(
            read_all(stdout.as_mut(), &mut said, most),
            read_all(stderr.as_mut(), &mut why, most),
        )?;
        let status = child.wait().await?;
        Ok::<_, std::io::Error>((status, said, why))
    };
    let done = tokio::time::timeout(timeout, done).await;
    let (status, said, why) = done.map_err(|_| GitError::Timeout)?.map_err(no_git)?;
    if status.success() {
        let said = String::from_utf8_lossy(&said);
        return Ok(said.trim_end_matches(['\n', '\r']).to_owned());
    }
    let said = without_logins(String::from_utf8_lossy(&why).trim());
    if status.code().is_none() {
        return Err(GitError::Stopped);
    }
    let skip = said.chars().count().saturating_sub(SAID_CHARS);
    Err(GitError::Failed(said.chars().skip(skip).collect()))
}

pub(crate) async fn ask(folder: &Path, args: &[&str]) -> Result<String, GitError> {
    git(folder, args, LOCAL_TIMEOUT, &[]).await
}

/// `None` when git says no, as for a ref that is not there.
pub(crate) async fn maybe(folder: &Path, args: &[&str]) -> Result<Option<String>, GitError> {
    match ask(folder, args).await {
        Ok(said) => Ok(Some(said)),
        Err(GitError::Failed(_)) => Ok(None),
        Err(err) => Err(err),
    }
}

/// The hash of the commit a name stands for.
pub(crate) async fn hash_of(repository: &Path, name: &str) -> Result<Option<String>, GitError> {
    let commit = format!("{name}^{{commit}}");
    let args = [
        "rev-parse",
        "--verify",
        "--quiet",
        "--end-of-options",
        &commit,
    ];
    maybe(repository, &args).await
}

/// The folder git works in, for one that is in a repository.
pub(crate) async fn top_of(folder: &Path) -> Result<Option<PathBuf>, GitError> {
    let top = maybe(folder, &["rev-parse", "--show-toplevel"]).await?;
    match top.filter(|top| !top.is_empty()) {
        Some(top) => Ok(Some(tokio::fs::canonicalize(top).await?)),
        None => Ok(None),
    }
}

/// Where the commits and branches of a repository are.
pub(crate) async fn store_of(top: &Path) -> Result<PathBuf, GitError> {
    let args = ["rev-parse", "--path-format=absolute", "--git-common-dir"];
    Ok(tokio::fs::canonicalize(ask(top, &args).await?).await?)
}

/// The repository a folder belongs to: for a worktree the one it is of. Its
/// files and settings can name another one, so that has to know the folder.
pub(crate) async fn repository_of(folder: &Path) -> Result<PathBuf, GitError> {
    let folder = tokio::fs::canonicalize(folder).await?;
    let own = top_of(&folder).await?.ok_or(GitError::NoRepository)?;
    let known = worktrees(&own).await?;
    if !folder.starts_with(&own) || !known.iter().any(|one| one.folder == own) {
        return Err(GitError::RepositoryElsewhere);
    }
    // Not so for a bare one, or one whose `.git` is kept elsewhere.
    if let Some(first) = known.first().map(|one| &one.folder)
        && *first != own
        && first.is_dir()
        && top_of(first).await?.as_ref() == Some(first)
        && store_of(first).await? == store_of(&own).await?
    {
        return Ok(first.clone());
    }
    Ok(own)
}

/// One worktree at a time per repository, as they change the same files.
pub(crate) fn turn_of(repository: &Path) -> Arc<tokio::sync::Mutex<()>> {
    type Turns = Mutex<HashMap<PathBuf, Arc<tokio::sync::Mutex<()>>>>;
    static TURNS: LazyLock<Turns> = LazyLock::new(Default::default);
    let mut turns = TURNS.lock().unwrap_or_else(PoisonError::into_inner);
    turns.entry(repository.to_owned()).or_default().clone()
}

/// Whether the branch may have changed on the remote: bring it up to date,
/// or say why not.
async fn fetch(repository: &Path, remote: &str, branch: &str) -> Result<(), GitError> {
    let refs = format!("+refs/heads/{branch}:refs/remotes/{remote}/{branch}");
    let args = [
        "fetch",
        "--quiet",
        "--no-tags",
        "--no-recurse-submodules",
        "--upload-pack=git-upload-pack",
        "--end-of-options",
        remote,
        &refs,
    ];
    // As the user of the host set it for all repositories.
    let own = [
        "config",
        "--global",
        "--includes",
        "--get",
        "core.sshCommand",
    ];
    let own = maybe(repository, &own).await?;
    let ssh = own.filter(|own| !own.trim().is_empty());
    let ssh = ssh.map(|own| format!("{own} -o BatchMode=yes"));
    let ssh = ssh.as_deref().unwrap_or(USUAL_SSH);
    let with = [("GIT_SSH_COMMAND", ssh)];
    git(repository, &args, FETCH_TIMEOUT, &with).await?;
    Ok(())
}

struct Base {
    name: String,
    hash: String,
}

/// The base of a branch, as new as the remote has it. A remote that cannot be
/// reached is a warning while the base is known.
async fn base_of(
    repository: &Path,
    wanted: Option<&str>,
    login: Option<&Login>,
    warnings: &mut Vec<String>,
) -> Result<Base, GitError> {
    let remotes = ask(repository, &["remote"]).await?;
    let remotes: Vec<&str> = remotes.lines().map(str::trim).collect();
    let mut why = None;
    let mut of_remote = async |remote: &str, branch: &str| -> Result<Option<Base>, GitError> {
        let fetched = match login.filter(|_| remote == "origin") {
            Some(login) => fetch_with_login(repository, login, branch, "https").await,
            None => fetch(repository, remote, branch).await,
        };
        let hash = hash_of(repository, &format!("refs/remotes/{remote}/{branch}")).await?;
        if let Err(err) = fetched {
            if hash.is_some() {
                warnings.push(format!(
                    "Could not bring {remote}/{branch} up to date: {err}"
                ));
            } else {
                why.get_or_insert(err.to_string());
            }
        }
        let name = format!("{remote}/{branch}");
        Ok(hash.map(|hash| Base { name, hash }))
    };
    let origin = remotes.contains(&"origin");
    let wanted = wanted.map(str::trim).filter(|name| !name.is_empty());
    let Some(wanted) = wanted.filter(|name| *name != "HEAD") else {
        // What the remote calls its usual branch, then the usual names.
        let mut names = Vec::new();
        if origin {
            let args = ["symbolic-ref", "--quiet", "refs/remotes/origin/HEAD"];
            let head = maybe(repository, &args).await?;
            let head = head.as_deref();
            names.extend(
                head.and_then(|head| head.strip_prefix("refs/remotes/origin/"))
                    .map(str::to_owned),
            );
            names.extend(["master", "main"].map(str::to_owned));
        }
        for name in names {
            if let Some(base) = of_remote("origin", &name).await? {
                return Ok(base);
            }
        }
        let hash = hash_of(repository, "HEAD").await?;
        let name = "HEAD".to_owned();
        return hash
            .map(|hash| Base {
                name: name.clone(),
                hash,
            })
            .ok_or(GitError::NoBase {
                base: name,
                why: None,
            });
    };
    let short = wanted.strip_prefix("refs/remotes/").unwrap_or(wanted);
    if let Some((remote, branch)) = short.split_once('/')
        && remotes.contains(&remote)
        && is_branch(repository, branch).await?
    {
        let found = of_remote(remote, branch).await?;
        return found.ok_or_else(|| GitError::NoBase {
            base: wanted.to_owned(),
            why,
        });
    }
    let short = wanted.strip_prefix("refs/heads/").unwrap_or(wanted);
    let is_name = is_branch(repository, short).await?;
    if is_name {
        let local = hash_of(repository, &format!("refs/heads/{short}")).await?;
        if let Some(hash) = local {
            if origin {
                if let Some(base) = of_remote("origin", short).await? {
                    return Ok(base);
                }
                warnings.push(format!(
                    "\"{short}\" is not on origin, so work starts from the local branch, which \
                     may hold commits that were not pushed"
                ));
            }
            let name = short.to_owned();
            return Ok(Base { name, hash });
        }
    }
    // A tag or a hash; else a branch that only the remote has.
    if let Some(hash) = hash_of(repository, wanted).await? {
        let name = wanted.to_owned();
        return Ok(Base { name, hash });
    }
    if origin
        && is_name
        && let Some(base) = of_remote("origin", short).await?
    {
        return Ok(base);
    }
    Err(GitError::NoBase {
        base: wanted.to_owned(),
        why,
    })
}

async fn is_branch(repository: &Path, name: &str) -> Result<bool, GitError> {
    if matches!(name, "" | "HEAD") || name.starts_with('-') || name.contains('\0') {
        return Ok(false);
    }
    let full = format!("refs/heads/{name}");
    let args = ["check-ref-format", &full];
    Ok(maybe(repository, &args).await?.is_some())
}

/// A worktree git knows of.
pub(crate) struct Known {
    pub(crate) folder: PathBuf,
    /// The full name of its branch.
    pub(crate) on: Option<String>,
    /// The commit it is on.
    pub(crate) head: Option<String>,
    /// Git was stopped while it wrote the files.
    pub(crate) unfinished: bool,
    /// Somebody wants it to stay.
    pub(crate) locked: bool,
}

/// All of them, the repository's own folder first.
pub(crate) async fn worktrees(repository: &Path) -> Result<Vec<Known>, GitError> {
    let said = ask(repository, &["worktree", "list", "--porcelain"]).await?;
    let mut found: Vec<Known> = Vec::new();
    for line in said.lines() {
        if let Some(folder) = line.strip_prefix("worktree ") {
            // As it was when it was made; the way there can have changed.
            let folder = PathBuf::from(folder);
            let real = tokio::fs::canonicalize(&folder).await;
            found.push(Known {
                folder: real.unwrap_or(folder),
                on: None,
                head: None,
                unfinished: false,
                locked: false,
            });
        } else if let Some(last) = found.last_mut() {
            if let Some(branch) = line.strip_prefix("branch ") {
                last.on = Some(branch.to_owned());
            }
            if let Some(head) = line.strip_prefix("HEAD ") {
                let none = head.bytes().all(|byte| byte == b'0');
                last.head = (!none).then(|| head.to_owned());
            }
            last.unfinished |= line == "locked initializing";
            last.locked |= line == "locked" || line.starts_with("locked ");
        }
    }
    Ok(found)
}

/// The folder worktrees are kept in, through all links. The usual one stays
/// inside of the repository.
async fn parent_of(repository: &Path, own: Option<&Path>) -> Result<PathBuf, GitError> {
    if let Some(own) = own {
        let up = |part| matches!(part, Component::ParentDir);
        if !own.is_absolute() || own.components().any(up) {
            return Err(GitError::ParentOutside);
        }
        tokio::fs::create_dir_all(own).await?;
        return Ok(tokio::fs::canonicalize(own).await?);
    }
    folder_within(repository, &USUAL_PARENT).await
}

/// A folder in another one, `root`, that git leaves out there. `root` is
/// without links.
pub(crate) async fn folder_within(root: &Path, parts: &[&str]) -> Result<PathBuf, GitError> {
    let mut parent = root.to_owned();
    // One after the other, so that nothing is made behind a link.
    for part in parts {
        parent.push(part);
        match tokio::fs::create_dir(&parent).await {
            Err(err) if err.kind() != std::io::ErrorKind::AlreadyExists => return Err(err.into()),
            _ => {}
        }
        if tokio::fs::canonicalize(&parent).await? != parent {
            return Err(GitError::ParentOutside);
        }
    }
    // They are not files of the repository around them. One that is there
    // stays, and a link is not followed.
    let mut ignore = tokio::fs::OpenOptions::new();
    let ignore = ignore.write(true).create_new(true);
    match ignore.open(parent.join(".gitignore")).await {
        Ok(mut file) => {
            file.write_all(b"*\n").await?;
            file.flush().await?;
        }
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(err) => return Err(err.into()),
    }
    Ok(parent)
}

/// One folder per branch, with nothing between it and its parent. No name of
/// a branch made here holds a `+`.
fn folder_in(parent: &Path, branch: &str) -> PathBuf {
    parent.join(branch.replace('/', "+"))
}

/// Where the worktree of a plan is, or would be.
pub async fn place_of(plan: &WorktreePlan) -> Result<WorktreePlace, GitError> {
    let repository = repository_of(&plan.folder).await?;
    if !is_branch(&repository, &plan.branch).await? {
        return Err(GitError::BranchName(plan.branch.clone()));
    }
    let place = plan.place.as_deref();
    let place = place.and_then(|place| Some((place.parent()?, place.file_name()?)));
    let folder = match place {
        Some((parent, name)) => {
            let usual = repository.join(USUAL_PARENT[0]).join(USUAL_PARENT[1]);
            let parent = (parent != usual).then_some(parent);
            // Made again, it would be a new one far from the work.
            if let Some(parent) = parent
                && plan.parent.as_deref() != Some(parent)
                && !tokio::fs::try_exists(parent).await?
            {
                return Err(GitError::PlaceGone);
            }
            parent_of(&repository, parent).await?.join(name)
        }
        None => {
            let parent = parent_of(&repository, plan.parent.as_deref()).await?;
            folder_in(&parent, &plan.branch)
        }
    };
    Ok(WorktreePlace { repository, folder })
}

/// Where the repository notes what it knows of a worktree.
pub(crate) async fn notes_of(
    repository: &Path,
    folder: &Path,
) -> Result<Option<PathBuf>, GitError> {
    let all = store_of(repository).await?.join("worktrees");
    let own = folder.join(".git");
    let mut all = match tokio::fs::read_dir(all).await {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        all => all?,
    };
    while let Some(one) = all.next_entry().await? {
        let named = tokio::fs::read_to_string(one.path().join("gitdir")).await;
        let Ok(named) = named else {
            continue;
        };
        // Newer versions of git can write it relative to where it is.
        let named = one.path().join(named.trim_end());
        let real = match named.parent() {
            Some(named) => tokio::fs::canonicalize(named).await.ok(),
            None => None,
        };
        if named == own || real.as_deref() == Some(folder) {
            return Ok(Some(one.path()));
        }
    }
    Ok(None)
}

/// Whether git wrote the files of a worktree to the end: it writes the index
/// after them.
pub(crate) async fn has_index(repository: &Path, folder: &Path) -> Result<bool, GitError> {
    match notes_of(repository, folder).await? {
        Some(notes) => Ok(tokio::fs::try_exists(notes.join("index")).await?),
        // Not known where: nothing is taken away.
        None => Ok(true),
    }
}

/// Whether the repository has a branch of this name.
pub async fn has_branch(repository: &Path, branch: &str) -> Result<bool, GitError> {
    let full = format!("refs/heads/{branch}");
    Ok(hash_of(repository, &full).await?.is_some())
}

/// Make the worktree, or find it again.
pub async fn make_worktree(plan: &WorktreePlan) -> Result<Worktree, GitError> {
    let WorktreePlace { repository, folder } = place_of(plan).await?;
    let branch = plan.branch.clone();
    let turn = turn_of(&repository);
    let _turn = turn.lock().await;

    let mut warnings = Vec::new();
    let (wanted, login) = (plan.base.as_deref(), plan.login.as_ref());
    let base = base_of(&repository, wanted, login, &mut warnings).await;
    let place = folder
        .to_str()
        .ok_or_else(|| GitError::Failed("the folder has a name git cannot be told".to_owned()))?;
    let full = format!("refs/heads/{branch}");
    let mut known = worktrees(&repository).await?;
    // The first is the repository itself, which is no worktree of ours.
    let ours = |known: &[Known]| known.iter().skip(1).position(|one| one.folder == folder);
    if ours(&known).is_some_and(|at| known[at + 1].unfinished) {
        // The word alone does not say it: anybody can write it there.
        let args: &[&str] = if has_index(&repository, &folder).await? {
            &["worktree", "unlock"]
        } else {
            // Nobody worked in it yet. Twice, as git keeps it locked.
            &["worktree", "remove", "--force", "--force"]
        };
        let args = [args, &["--end-of-options", place]].concat();
        ask(&repository, &args).await?;
        known = worktrees(&repository).await?;
    }
    let listed = ours(&known).map(|at| &known[at + 1]);
    let there = tokio::fs::symlink_metadata(&folder).await.ok();
    if let Some(listed) = listed
        && there.as_ref().is_some_and(|there| there.is_dir())
        && (listed.on.as_ref() == Some(&full) || plan.same_work)
    {
        // Without its `.git`, or with another one, git would work elsewhere.
        let on = maybe(&folder, &["symbolic-ref", "--quiet", "HEAD"]).await?;
        if on != listed.on
            || top_of(&folder).await?.as_ref() != Some(&folder)
            || store_of(&folder).await? != store_of(&repository).await?
        {
            return Err(GitError::FolderInUse { branch, folder });
        }
        let on = listed.on.as_deref().unwrap_or("HEAD");
        let on = on.strip_prefix("refs/heads/").unwrap_or(on).to_owned();
        if on != branch {
            warnings.push(format!(
                "Work in this folder went on on \"{on}\" and not on \"{branch}\""
            ));
        }
        let base = match base {
            Ok(base) => base,
            // Known no more, and not needed any more.
            Err(GitError::NoBase { base, .. }) => Base {
                name: base,
                hash: hash_of(&folder, "HEAD").await?.unwrap_or_default(),
            },
            Err(err) => return Err(err),
        };
        return Ok(Worktree {
            repository,
            folder,
            branch: on,
            base: base.name,
            base_hash: base.hash,
            created: false,
            branch_created: false,
            warnings,
        });
    }
    // Git remembers one that somebody removed by hand; that is made again.
    let gone = listed.is_some() && there.is_none();
    let used = known.iter().find(|one| one.on.as_ref() == Some(&full));
    if let Some(used) = used
        && !(gone && used.folder == folder)
    {
        return Err(GitError::BranchInUse {
            branch,
            folder: used.folder.clone(),
        });
    }
    if there.is_some() {
        return Err(GitError::FolderInUse { branch, folder });
    }
    let base = base?;
    let exists = hash_of(&repository, &full).await?.is_some();
    let mut args = vec!["worktree", "add"];
    if gone {
        args.push("--force");
    }
    if exists {
        args.extend(["--end-of-options", place, &branch]);
        warnings.push(format!(
            "The branch \"{branch}\" was there already and is used as it is"
        ));
    } else {
        args.extend(["--no-track", "-b", &branch]);
        args.extend(["--end-of-options", place, &base.hash]);
    }
    if let Err(err) = ask(&repository, &args).await {
        // Else it would be taken for somebody else's the next time. Git does
        // so only while nothing was added to it.
        if exists || !matches!(err, GitError::Failed(_)) {
            return Err(err);
        }
        let known = worktrees(&repository).await?;
        if !known.iter().any(|one| one.on.as_ref() == Some(&full)) {
            let args = ["update-ref", "--no-deref", "-d", &full, &base.hash];
            maybe(&repository, &args).await?;
        }
        return Err(err);
    }
    // Somebody could have put a link on the way meanwhile.
    if tokio::fs::canonicalize(&folder).await? != folder {
        return Err(GitError::ParentOutside);
    }
    Ok(Worktree {
        repository,
        folder,
        branch,
        base: base.name,
        base_hash: base.hash,
        created: true,
        branch_created: !exists,
        warnings,
    })
}

#[cfg(all(test, unix))]
pub(crate) mod tests {
    use std::os::unix::fs::{PermissionsExt, symlink};

    use super::*;

    pub(crate) struct Home(pub(crate) PathBuf);

    impl Drop for Home {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    impl Home {
        /// `far` with a commit on `main`, and `near`, a clone of it.
        pub(crate) fn new() -> Self {
            let home = std::env::temp_dir().join(format!("worktree-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir(&home).unwrap();
            let home = Self(home.canonicalize().unwrap());
            home.git(".", &["init", "-q", "-b", "main", "far"]);
            home.commit("far", "one");
            home.git(".", &["clone", "-q", "far", "near"]);
            home
        }

        pub(crate) fn git(&self, folder: &str, args: &[&str]) -> String {
            let done = std::process::Command::new("git")
                .args(["-c", "user.name=T", "-c", "user.email=t@example.test"])
                .args(args)
                .current_dir(self.0.join(folder))
                .output()
                .unwrap();
            let why = String::from_utf8_lossy(&done.stderr);
            assert!(done.status.success(), "{args:?} {why}");
            String::from_utf8_lossy(&done.stdout).trim().to_owned()
        }

        pub(crate) fn commit(&self, folder: &str, text: &str) -> String {
            std::fs::write(self.0.join(folder).join("file"), text).unwrap();
            self.git(folder, &["add", "file"]);
            self.git(folder, &["commit", "-qm", text]);
            self.git(folder, &["rev-parse", "HEAD"])
        }

        pub(crate) fn plan(&self, branch: &str, base: Option<&str>) -> WorktreePlan {
            WorktreePlan {
                folder: self.0.join("near"),
                branch: branch.to_owned(),
                base: base.map(str::to_owned),
                parent: None,
                place: None,
                same_work: false,
                login: None,
            }
        }

        async fn made(&self, branch: &str, base: Option<&str>) -> Worktree {
            make_worktree(&self.plan(branch, base)).await.unwrap()
        }

        async fn refused(&self, branch: &str, base: Option<&str>) -> GitError {
            make_worktree(&self.plan(branch, base)).await.unwrap_err()
        }
    }

    #[test]
    fn any_text_becomes_the_name_of_a_branch() {
        for (text, name) in [
            ("PAP-1-Fix the  login!", "PAP-1-Fix-the-login"),
            ("--force", "force"),
            ("feature/x.", "feature/x"),
            ("Ünïcode", "n-code"),
            ("update-Cargo.lock", "update-Cargo"),
            ("Bump Cargo.lock (.lock)", "Bump-Cargo"),
            ("HEAD", "paperclip-work"),
            ("v1..v2//.env", "v1.v2/env"),
            ("a/.lock.lock./b", "a/lock/b"),
            ("  ../ ", "paperclip-work"),
        ] {
            assert_eq!(branch_name(text), name, "{text}");
        }
        assert_eq!(branch_name(&"a".repeat(500)).len(), BRANCH_CHARS);
    }

    #[test]
    fn what_git_says_holds_no_login() {
        let said = "fatal: unable to access 'https://me:word@host.test/a.git/?key=word': no";
        let clean = without_logins(said);
        assert!(!clean.contains("word"), "{clean}");
        assert!(clean.contains("host.test/a.git/"), "{clean}");
        assert_eq!(without_logins("no address, a@b"), "no address, a@b");
        let two = "'https://a:word@one.test' https://two.test?key=word,ssh://b:word@three.test";
        assert!(!without_logins(two).contains("word"));
    }

    #[tokio::test]
    async fn a_worktree_starts_from_the_newest_base_and_is_found_again() {
        let home = Home::new();
        let newest = home.commit("far", "two");
        let made = home.made("feature/one", None).await;
        assert!(made.created && made.branch_created, "{made:?}");
        assert_eq!(made.base, "origin/main");
        assert_eq!(made.base_hash, newest);
        assert_eq!(
            made.folder,
            home.0.join("near/.paperclip/worktrees/feature+one")
        );
        assert_eq!(std::fs::read(made.folder.join("file")).unwrap(), b"two");
        // The repository around it does not see it.
        assert_eq!(home.git("near", &["status", "--porcelain"]), "");

        // Work in it stays when it is asked for again, also from inside.
        std::fs::write(made.folder.join("new"), "work").unwrap();
        let mut plan = home.plan("feature/one", Some("main"));
        for folder in [home.0.join("near"), made.folder.clone()] {
            plan.folder = folder;
            let again = make_worktree(&plan).await.unwrap();
            assert!(!again.created && !again.branch_created);
            assert_eq!(again.folder, made.folder);
            assert_eq!(again.repository, made.repository);
        }
        assert!(made.folder.join("new").exists());

        // One removed by hand is made anew, on the branch it had.
        std::fs::remove_dir_all(&made.folder).unwrap();
        let again = home.made("feature/one", None).await;
        assert!(again.created && !again.branch_created, "{again:?}");
    }

    #[tokio::test]
    async fn a_base_is_a_branch_a_tag_or_a_hash() {
        let home = Home::new();
        let first = home.git("far", &["rev-parse", "HEAD"]);
        home.git("far", &["tag", "v1"]);
        home.git("near", &["fetch", "-q", "--tags"]);
        home.git("far", &["checkout", "-qb", "side/far"]);
        let side = home.commit("far", "side");
        home.git("near", &["checkout", "-qb", "mine"]);
        let mine = home.commit("near", "mine");
        for (at, (base, name, hash)) in [
            ("v1", "v1", &first),
            (first.as_str(), first.as_str(), &first),
            // Only the remote has it, and it was not fetched before.
            ("side/far", "origin/side/far", &side),
            ("origin/side/far", "origin/side/far", &side),
            ("refs/remotes/origin/main", "origin/main", &first),
            ("mine", "mine", &mine),
        ]
        .into_iter()
        .enumerate()
        {
            let made = home.made(&format!("task-{at}"), Some(base)).await;
            assert_eq!((made.base.as_str(), &made.base_hash), (name, hash));
            assert_eq!(made.warnings.len(), usize::from(base == "mine"));
        }
        for base in ["none", "origin/none", "--output=x", "a..b"] {
            let why = home.refused("late", Some(base)).await;
            assert!(matches!(why, GitError::NoBase { .. }), "{base} {why}");
        }
        assert!(!home.0.join("near/.paperclip/worktrees/late").exists());
        // Without its remote the base that is known counts, with a warning.
        std::fs::rename(home.0.join("far"), home.0.join("away")).unwrap();
        let made = home.made("offline", Some("main")).await;
        assert_eq!(made.base, "origin/main");
        assert_eq!(made.warnings.len(), 1, "{made:?}");
    }

    #[tokio::test]
    async fn a_branch_or_folder_of_somebody_else_is_left_alone() {
        let home = Home::new();
        let why = home.refused("main", None).await;
        assert!(matches!(why, GitError::BranchInUse { .. }), "{why}");
        home.git("near", &["worktree", "add", "-q", "-b", "theirs", "../out"]);
        let why = home.refused("theirs", None).await;
        assert!(matches!(why, GitError::BranchInUse { .. }), "{why}");
        // Told without the folder.
        let out = home.0.join("out");
        assert!(!why.to_string().contains(&*out.to_string_lossy()), "{why}");

        let parent = home.0.join("near/.paperclip/worktrees");
        std::fs::create_dir_all(parent.join("taken")).unwrap();
        symlink(home.0.join("out"), parent.join("linked")).unwrap();
        for branch in ["taken", "linked"] {
            let why = home.refused(branch, None).await;
            assert!(matches!(why, GitError::FolderInUse { .. }), "{why}");
        }
        home.git("near", &["branch", "old"]);
        let made = home.made("old", None).await;
        assert!(made.created && !made.branch_created);
        assert_eq!(made.warnings.len(), 1);
        for name in ["", "-x", "a..b", "a b", "x.lock"] {
            let why = home.refused(name, None).await;
            assert!(matches!(why, GitError::BranchName(_)), "{name} {why}");
        }
    }

    /// What it left behind is not somebody else's.
    #[tokio::test]
    async fn being_stopped_is_not_a_no() {
        let home = Home::new();
        let args = ["-c", "alias.stop=!kill -9 $PPID", "stop"];
        let why = ask(&home.0.join("near"), &args).await.unwrap_err();
        assert!(matches!(why, GitError::Stopped), "{why}");
        let why = maybe(&home.0.join("near"), &args).await.unwrap_err();
        assert!(matches!(why, GitError::Stopped), "{why}");
    }

    /// The server can be stopped while git writes the files.
    #[tokio::test]
    async fn one_that_was_not_finished_is_made_again() {
        let home = Home::new();
        let made = home.made("one", None).await;
        let notes = home.0.join("near/.git/worktrees/one");
        std::fs::write(notes.join("locked"), "initializing").unwrap();
        // The word alone takes no work away.
        std::fs::write(made.folder.join("new"), "work").unwrap();
        let again = home.made("one", None).await;
        assert!(!again.created && again.folder.join("new").exists());
        assert!(!notes.join("locked").exists());

        std::fs::write(notes.join("locked"), "initializing").unwrap();
        std::fs::remove_file(notes.join("index")).unwrap();
        std::fs::remove_file(made.folder.join("file")).unwrap();
        let again = home.made("one", None).await;
        assert!(again.created, "{again:?}");
        assert!(again.folder.join("file").exists());

        // Newer versions of git can name the folder from where they note it.
        let (near, folder) = (home.0.join("near"), &again.folder);
        assert!(has_index(&near, folder).await.unwrap());
        let inside = folder.strip_prefix(&near).unwrap().join(".git");
        let named = format!("../../../{}\n", inside.display());
        std::fs::write(notes.join("gitdir"), named).unwrap();
        std::fs::remove_file(notes.join("index")).unwrap();
        assert!(!has_index(&near, folder).await.unwrap());
        home.git(folder.to_str().unwrap(), &["reset", "-q", "--hard"]);
        let own = format!("{}\n", folder.join(".git").display());
        std::fs::write(notes.join("gitdir"), own).unwrap();

        // With the `.git` of another one it would work on that one's branch.
        let other = home.made("two", None).await;
        let own = std::fs::read(folder.join(".git")).unwrap();
        std::fs::copy(other.folder.join(".git"), folder.join(".git")).unwrap();
        let mut plan = home.plan("one", None);
        plan.same_work = true;
        let why = make_worktree(&plan).await.unwrap_err();
        assert!(matches!(why, GitError::FolderInUse { .. }), "{why}");
        std::fs::write(folder.join(".git"), own).unwrap();

        // Without its `.git` it would be the repository around it.
        std::fs::remove_file(again.folder.join(".git")).unwrap();
        let mut plan = home.plan("one", None);
        plan.same_work = true;
        let why = make_worktree(&plan).await.unwrap_err();
        assert!(matches!(why, GitError::FolderInUse { .. }), "{why}");
    }

    #[tokio::test]
    async fn the_same_work_goes_on_on_another_branch() {
        let home = Home::new();
        let made = home.made("one", None).await;
        let folder = made.folder.to_str().unwrap();
        home.git(folder, &["checkout", "-qb", "other"]);
        let why = home.refused("one", None).await;
        assert!(matches!(why, GitError::FolderInUse { .. }), "{why}");
        let mut plan = home.plan("one", None);
        plan.same_work = true;
        let again = make_worktree(&plan).await.unwrap();
        assert!(!again.created);
        assert_eq!((again.branch.as_str(), again.warnings.len()), ("other", 1));
        // Also when the folder is gone.
        std::fs::remove_dir_all(&made.folder).unwrap();
        plan.branch = "other".to_owned();
        plan.place = Some(made.folder.clone());
        let again = make_worktree(&plan).await.unwrap();
        assert!(again.created && !again.branch_created);
        assert_eq!(
            (again.folder, again.branch.as_str()),
            (made.folder, "other")
        );
    }

    /// The project got another name; the worktree is still in the old one.
    #[tokio::test]
    async fn a_worktree_is_not_made_again_away_from_its_work() {
        let home = Home::new();
        let made = home.made("one", None).await;
        std::fs::rename(home.0.join("near"), home.0.join("moved")).unwrap();
        let mut plan = home.plan("one", None);
        plan.folder = home.0.join("moved");
        plan.place = Some(made.folder);
        plan.same_work = true;
        let why = make_worktree(&plan).await.unwrap_err();
        assert!(matches!(why, GitError::PlaceGone), "{why}");
        assert!(!home.0.join("near").exists());
    }

    #[tokio::test]
    async fn a_folder_cannot_name_the_repository_of_another_project() {
        let home = Home::new();
        let other = home.0.join("far/.git");
        let mine = home.0.join("mine");
        std::fs::create_dir(&mine).unwrap();
        std::fs::write(mine.join(".git"), format!("gitdir: {}\n", other.display())).unwrap();
        let far = home.0.join("far");
        let named = ["config", "core.worktree", far.to_str().unwrap()];
        home.git("near", &named);
        for folder in ["mine", "near"] {
            let mut plan = home.plan("one", None);
            plan.folder = home.0.join(folder);
            let why = make_worktree(&plan).await.unwrap_err();
            assert!(
                matches!(why, GitError::RepositoryElsewhere),
                "{folder} {why}"
            );
        }
        assert_eq!(home.git("far", &["branch", "--list", "one"]), "");
    }

    #[tokio::test]
    async fn worktrees_are_not_made_behind_a_link() {
        let home = Home::new();
        let outside = home.0.join("outside");
        std::fs::create_dir(&outside).unwrap();
        symlink(&outside, home.0.join("near/.paperclip")).unwrap();
        let why = home.refused("one", None).await;
        assert!(matches!(why, GitError::ParentOutside), "{why}");
        assert_eq!(std::fs::read_dir(&outside).unwrap().count(), 0);
        // Another folder that somebody named is fine.
        let plan = WorktreePlan {
            parent: Some(outside.join("trees")),
            login: None,
            ..home.plan("one", None)
        };
        let made = make_worktree(&plan).await.unwrap();
        assert_eq!(made.folder, outside.join("trees/one"));
        let plan = WorktreePlan {
            folder: outside,
            login: None,
            ..home.plan("two", None)
        };
        let why = make_worktree(&plan).await.unwrap_err();
        assert!(matches!(why, GitError::NoRepository), "{why}");
    }

    #[tokio::test]
    async fn hooks_do_not_run() {
        let home = Home::new();
        let hook = home.0.join("near/.git/hooks/post-checkout");
        let mark = home.0.join("ran");
        let script = format!("#!/bin/sh\ntouch '{}'\n", mark.display());
        std::fs::create_dir_all(hook.parent().unwrap()).unwrap();
        std::fs::write(&hook, script).unwrap();
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
        home.made("one", None).await;
        assert!(!mark.exists());
        // It would have.
        home.git("near", &["worktree", "add", "-q", "-b", "two", "../two"]);
        assert!(mark.exists());
    }

    #[tokio::test]
    async fn two_at_once_get_one_each() {
        let home = Home::new();
        let plans = ["a", "b", "a"].map(|branch| home.plan(branch, None));
        let (a, b, again) = tokio::join!(
            make_worktree(&plans[0]),
            make_worktree(&plans[1]),
            make_worktree(&plans[2]),
        );
        let (a, b, again) = (a.unwrap(), b.unwrap(), again.unwrap());
        assert!(b.created && a.created != again.created);
        assert_eq!(a.folder, again.folder);
    }
}
