//! Worktrees of a repository on this host (W2-40 E2c; TS
//! `realizeExecutionWorkspace` in `services/workspace-runtime.ts`).
//!
//! Git runs without the hooks of the repository and without the keys and
//! settings of the server. Names are handed to it as full refs or hashes.

use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, LazyLock, Mutex, PoisonError};
use std::time::Duration;

use tokio::process::Command;

/// For what only looks at the repository or adds a worktree of it. A big
/// one takes its time to be written out.
const LOCAL_TIMEOUT: Duration = Duration::from_secs(600);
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
const WITHOUT: [&str; 4] = [
    "core.hooksPath=/dev/null",
    "core.fsmonitor=false",
    "protocol.ext.allow=never",
    "submodule.recurse=false",
];

#[derive(Debug, thiserror::Error)]
pub enum GitError {
    #[error("git cannot be started: {0}")]
    NoGit(String),
    #[error("The folder of the project is not in a git repository")]
    NoRepository,
    #[error("\"{0}\" is not a valid name of a branch")]
    BranchName(String),
    #[error("The base \"{base}\" was not found{}", because(.why))]
    NoBase { base: String, why: Option<String> },
    /// `folder` is for whoever runs the host.
    #[error("The branch \"{branch}\" is checked out elsewhere")]
    BranchInUse { branch: String, folder: PathBuf },
    #[error("The folder for the worktree of \"{branch}\" is there and is no worktree of it")]
    FolderInUse { branch: String, folder: PathBuf },
    #[error("The folder for worktrees leads out of the repository")]
    ParentOutside,
    #[error("git took too long")]
    Timeout,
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
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Worktree {
    pub repository: PathBuf,
    pub folder: PathBuf,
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
    let name: String = name.trim_matches(ends).chars().take(BRANCH_CHARS).collect();
    let name = name.trim_matches(ends);
    if name.is_empty() {
        USUAL_BRANCH.to_owned()
    } else {
        name.to_owned()
    }
}

/// Addresses in a message without their login and query.
fn without_logins(text: &str) -> String {
    let words = text.split_inclusive(char::is_whitespace);
    let clean = words.map(|word| {
        let Some((scheme, rest)) = word.split_once("://") else {
            return word.to_owned();
        };
        let end = rest.find(['/', '\'', '"']).unwrap_or(rest.len());
        let (host, path) = rest.split_at(end);
        let host = host.rsplit('@').next().unwrap_or(host);
        let path = path.split_once('?').map_or(path.to_owned(), |(path, _)| {
            let space = word.ends_with(char::is_whitespace);
            format!("{path}?***{}", if space { " " } else { "" })
        });
        format!("{scheme}://{host}{path}")
    });
    clean.collect()
}

/// Run git in `folder`. What it writes, or why not.
async fn git(folder: &Path, args: &[&str], timeout: Duration) -> Result<String, GitError> {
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
        .env("GIT_SSH_COMMAND", "ssh -o BatchMode=yes");
    for setting in WITHOUT {
        command.args(["-c", setting]);
    }
    command
        .args(args)
        .current_dir(folder)
        .stdin(Stdio::null())
        .kill_on_drop(true);
    let done = tokio::time::timeout(timeout, command.output()).await;
    let done = done
        .map_err(|_| GitError::Timeout)?
        .map_err(|err| GitError::NoGit(err.to_string()))?;
    if done.status.success() {
        let said = String::from_utf8_lossy(&done.stdout);
        return Ok(said.trim_end_matches(['\n', '\r']).to_owned());
    }
    let said = without_logins(String::from_utf8_lossy(&done.stderr).trim());
    let skip = said.chars().count().saturating_sub(SAID_CHARS);
    Err(GitError::Failed(said.chars().skip(skip).collect()))
}

async fn ask(folder: &Path, args: &[&str]) -> Result<String, GitError> {
    git(folder, args, LOCAL_TIMEOUT).await
}

/// `None` when git says no, as for a ref that is not there.
async fn maybe(folder: &Path, args: &[&str]) -> Result<Option<String>, GitError> {
    match ask(folder, args).await {
        Ok(said) => Ok(Some(said)),
        Err(GitError::Failed(_)) => Ok(None),
        Err(err) => Err(err),
    }
}

/// The hash of the commit a name stands for.
async fn hash_of(repository: &Path, name: &str) -> Result<Option<String>, GitError> {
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

/// The repository a folder belongs to: for a worktree the one it is of.
async fn repository_of(folder: &Path) -> Result<PathBuf, GitError> {
    let top = ["rev-parse", "--show-toplevel"];
    let own = maybe(folder, &top).await?;
    let own = own.filter(|own| !own.is_empty());
    let own = tokio::fs::canonicalize(own.ok_or(GitError::NoRepository)?).await?;
    let common = ["rev-parse", "--path-format=absolute", "--git-common-dir"];
    let common = tokio::fs::canonicalize(ask(&own, &common).await?).await?;
    // Not so for a bare one, or one whose `.git` is kept elsewhere.
    if let Some(first) = common.parent()
        && first != own
        && let Some(found) = maybe(first, &top).await?
        && tokio::fs::canonicalize(found).await? == first
    {
        return Ok(first.to_owned());
    }
    Ok(own)
}

/// One worktree at a time per repository, as they change the same files.
fn turn_of(repository: &Path) -> Arc<tokio::sync::Mutex<()>> {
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
        "--end-of-options",
        remote,
        &refs,
    ];
    git(repository, &args, FETCH_TIMEOUT).await.map(|_| ())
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
    warnings: &mut Vec<String>,
) -> Result<Base, GitError> {
    let remotes = ask(repository, &["remote"]).await?;
    let remotes: Vec<&str> = remotes.lines().map(str::trim).collect();
    let mut why = None;
    let mut of_remote = async |remote: &str, branch: &str| -> Result<Option<Base>, GitError> {
        let fetched = fetch(repository, remote, branch).await;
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
    if name.is_empty() || name.starts_with('-') || name.contains('\0') {
        return Ok(false);
    }
    let full = format!("refs/heads/{name}");
    let args = ["check-ref-format", &full];
    Ok(maybe(repository, &args).await?.is_some())
}

/// The worktrees git knows of, the repository's own folder first, with the
/// full name of the branch each is on.
async fn worktrees(repository: &Path) -> Result<Vec<(PathBuf, Option<String>)>, GitError> {
    let said = ask(repository, &["worktree", "list", "--porcelain"]).await?;
    let mut found: Vec<(PathBuf, Option<String>)> = Vec::new();
    for line in said.lines() {
        if let Some(folder) = line.strip_prefix("worktree ") {
            found.push((PathBuf::from(folder), None));
        } else if let (Some(branch), Some(last)) = (line.strip_prefix("branch "), found.last_mut())
        {
            last.1 = Some(branch.to_owned());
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
    let mut parent = repository.to_owned();
    // One after the other, so that nothing is made behind a link.
    for part in USUAL_PARENT {
        parent.push(part);
        match tokio::fs::create_dir(&parent).await {
            Err(err) if err.kind() != std::io::ErrorKind::AlreadyExists => return Err(err.into()),
            _ => {}
        }
        if tokio::fs::canonicalize(&parent).await? != parent {
            return Err(GitError::ParentOutside);
        }
    }
    // They are not files of the repository around them.
    let ignore = parent.join(".gitignore");
    if tokio::fs::symlink_metadata(&ignore).await.is_err() {
        tokio::fs::write(&ignore, "*\n").await?;
    }
    Ok(parent)
}

/// Make the worktree, or find it again.
pub async fn make_worktree(plan: &WorktreePlan) -> Result<Worktree, GitError> {
    let repository = repository_of(&plan.folder).await?;
    let branch = plan.branch.clone();
    if !is_branch(&repository, &branch).await? {
        return Err(GitError::BranchName(branch));
    }
    let turn = turn_of(&repository);
    let _turn = turn.lock().await;

    let mut warnings = Vec::new();
    let base = base_of(&repository, plan.base.as_deref(), &mut warnings).await;
    let parent = parent_of(&repository, plan.parent.as_deref()).await?;
    // One folder per branch, with nothing between it and its parent. No name
    // of a branch made here holds a `+`.
    let folder = parent.join(branch.replace('/', "+"));
    let full = format!("refs/heads/{branch}");
    let known = worktrees(&repository).await?;
    let on_branch = known.iter().enumerate();
    let on_branch = on_branch.filter(|(_, (_, on))| on.as_ref() == Some(&full));
    let there = tokio::fs::symlink_metadata(&folder).await.ok();
    for (at, (used, _)) in on_branch {
        // The first is the repository itself, which is no worktree of ours.
        if at > 0 && *used == folder && there.as_ref().is_some_and(|there| there.is_dir()) {
            let own = hash_of(&repository, &full).await?.unwrap_or_default();
            let base = match base {
                Ok(base) => base,
                // Known no more, and not needed any more.
                Err(GitError::NoBase { base, .. }) => Base {
                    name: base,
                    hash: own,
                },
                Err(err) => return Err(err),
            };
            return Ok(Worktree {
                repository,
                folder,
                branch,
                base: base.name,
                base_hash: base.hash,
                created: false,
                branch_created: false,
                warnings,
            });
        }
        if *used != folder || there.is_some() {
            return Err(GitError::BranchInUse {
                branch,
                folder: used.clone(),
            });
        }
        // Git remembers one that somebody removed by hand; see below.
    }
    if there.is_some() {
        return Err(GitError::FolderInUse { branch, folder });
    }
    let base = base?;
    let place = folder
        .to_str()
        .ok_or_else(|| GitError::Failed("the folder has a name git cannot be told".to_owned()))?;
    let exists = hash_of(&repository, &full).await?.is_some();
    // Twice `--force` would take a locked one; once only one that is gone.
    let mut args = vec!["worktree", "add", "--force"];
    if exists {
        args.extend(["--end-of-options", place, &branch]);
        warnings.push(format!(
            "The branch \"{branch}\" was there already and is used as it is"
        ));
    } else {
        args.extend(["--no-track", "-b", &branch]);
        args.extend(["--end-of-options", place, &base.hash]);
    }
    ask(&repository, &args).await?;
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
mod tests {
    use std::os::unix::fs::{PermissionsExt, symlink};

    use super::*;

    struct Home(PathBuf);

    impl Drop for Home {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    impl Home {
        /// `far` with a commit on `main`, and `near`, a clone of it.
        fn new() -> Self {
            let home = std::env::temp_dir().join(format!("worktree-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir(&home).unwrap();
            let home = Self(home.canonicalize().unwrap());
            home.git(".", &["init", "-q", "-b", "main", "far"]);
            home.commit("far", "one");
            home.git(".", &["clone", "-q", "far", "near"]);
            home
        }

        fn git(&self, folder: &str, args: &[&str]) -> String {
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

        fn commit(&self, folder: &str, text: &str) -> String {
            std::fs::write(self.0.join(folder).join("file"), text).unwrap();
            self.git(folder, &["add", "file"]);
            self.git(folder, &["commit", "-qm", text]);
            self.git(folder, &["rev-parse", "HEAD"])
        }

        fn plan(&self, branch: &str, base: Option<&str>) -> WorktreePlan {
            WorktreePlan {
                folder: self.0.join("near"),
                branch: branch.to_owned(),
                base: base.map(str::to_owned),
                parent: None,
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
        assert!(!why.to_string().contains("out"), "{why}");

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
            ..home.plan("one", None)
        };
        let made = make_worktree(&plan).await.unwrap();
        assert_eq!(made.folder, outside.join("trees/one"));
        let plan = WorktreePlan {
            folder: outside,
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
