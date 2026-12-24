//! What a worktree holds, and taking it away without losing any of it
//! (W2-40 E3; TS `inspectGitCloseReadiness` and
//! `cleanupExecutionWorkspaceArtifacts`).

use std::path::{Path, PathBuf};
use std::time::Instant;

use tokio::sync::Semaphore;

use crate::git_worktree::{
    GitError, Known, LOCAL_TIMEOUT, ask, git, has_index, hash_of, maybe, notes_of, repository_of,
    store_of, top_of, turn_of, worktrees,
};

/// Whoever may read a workspace can have it looked at.
const LOOKING_AT_ONCE: usize = 4;
const NAMES_SHOWN: usize = 3;
/// Where git notes the changes it put aside before a rebase or merge.
const ASIDE: [&str; 3] = [
    "rebase-merge/autostash",
    "rebase-apply/autostash",
    "MERGE_AUTOSTASH",
];

/// Who saved what nobody had committed.
const RESCUER: [(&str, &str); 4] = [
    ("GIT_AUTHOR_NAME", "Paperclip"),
    ("GIT_AUTHOR_EMAIL", "paperclip@localhost"),
    ("GIT_COMMITTER_NAME", "Paperclip"),
    ("GIT_COMMITTER_EMAIL", "paperclip@localhost"),
];

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WorktreeState {
    pub repository: PathBuf,
    /// `None` when it is on no branch.
    pub branch: Option<String>,
    pub head: String,
    /// Files git knows that are not as they were committed.
    pub changed: usize,
    /// Files git does not know, without those it was told to ignore.
    pub unknown: usize,
    /// Commits the base does not have, and the other way around.
    pub ahead: Option<u64>,
    pub behind: Option<u64>,
    /// Folders in it that are repositories of their own.
    pub nested: Vec<String>,
    /// Files and folders git is told to ignore, and the first few of them.
    pub ignored: usize,
    pub ignored_names: Vec<String>,
    /// Somebody wants it to stay.
    pub locked: bool,
}

/// Which worktree is to go.
#[derive(Debug, Clone, Default)]
pub struct ClosePlan {
    /// The folder of the project, which says what the repository is.
    pub project: PathBuf,
    pub folder: PathBuf,
    /// Deleted with it when the base holds all of it. Only for one that was
    /// made with the worktree.
    pub branch: Option<String>,
    pub base: Option<String>,
    /// A new branch for what was not committed.
    pub rescue: String,
    /// What was not committed was saved here before.
    pub saved: Option<String>,
    /// Removing it began before, so that some of it can be gone.
    pub removing: bool,
}

/// Everything in a worktree that git can hold.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Snapshot {
    head: String,
    /// What was staged, as a tree.
    index: String,
    /// The files as they are, as a tree.
    work: String,
    /// What a merge or rebase that was not finished put aside.
    aside: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Saved {
    /// The new branch that has what was not committed.
    pub rescued: Option<String>,
    snapshot: Option<Snapshot>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Removed {
    pub branch_deleted: bool,
    pub warnings: Vec<String>,
}

/// The repository of a worktree, by the folder of its project: what the
/// worktree says itself can be changed by whoever works in it.
async fn repository_for(project: &Path, folder: &Path) -> Result<(PathBuf, Known), GitError> {
    let repository = repository_of(project).await?;
    let known = listed(&repository, folder).await?;
    let known = known.ok_or(GitError::RepositoryElsewhere)?;
    check_own(&repository, folder).await?;
    Ok((repository, known))
}

/// What git knows of a worktree of this repository.
async fn listed(repository: &Path, folder: &Path) -> Result<Option<Known>, GitError> {
    let known = worktrees(repository).await?.into_iter().skip(1);
    Ok(known.into_iter().find(|one| one.folder == folder))
}

async fn check_own(repository: &Path, folder: &Path) -> Result<(), GitError> {
    if top_of(folder).await?.as_deref() != Some(folder)
        || store_of(folder).await? != store_of(repository).await?
    {
        return Err(GitError::RepositoryElsewhere);
    }
    Ok(())
}

/// `None` when the folder is not there.
pub async fn look_at(
    project: &Path,
    folder: &Path,
    base: Option<&str>,
) -> Result<Option<WorktreeState>, GitError> {
    if is_gone(folder).await? {
        return Ok(None);
    }
    static LOOKING: Semaphore = Semaphore::const_new(LOOKING_AT_ONCE);
    let _turn = LOOKING.acquire().await.map_err(std::io::Error::other)?;
    let (repository, known) = repository_for(project, folder).await?;
    if known.unfinished && !has_index(&repository, folder).await? {
        // Nobody worked in it yet.
        return Ok(Some(WorktreeState {
            repository,
            head: known.head.unwrap_or_default(),
            ..WorktreeState::default()
        }));
    }
    let status = [
        "--no-optional-locks",
        "status",
        "--porcelain=v1",
        "--untracked-files=all",
        "--ignored=matching",
        "--ignore-submodules=none",
        "-z",
    ];
    let status = ask(folder, &status).await?;
    let mut state = WorktreeState {
        repository,
        head: hash_of(folder, "HEAD").await?.unwrap_or_default(),
        nested: nested(folder).await?,
        locked: known.locked && !known.unfinished,
        ..WorktreeState::default()
    };
    let mut entries = status.split('\0').filter(|entry| !entry.is_empty());
    while let Some(entry) = entries.next() {
        if entry.starts_with("??") {
            state.unknown += 1;
            continue;
        }
        if let Some(name) = entry.strip_prefix("!! ") {
            state.ignored += 1;
            if state.ignored_names.len() < NAMES_SHOWN {
                state.ignored_names.push(name.to_owned());
            }
            continue;
        }
        state.changed += 1;
        // The name it had before comes as an entry of its own.
        if entry.starts_with(['R', 'C']) {
            entries.next();
        }
    }
    let on = maybe(folder, &["symbolic-ref", "--quiet", "HEAD"]).await?;
    state.branch = on.and_then(|on| on.strip_prefix("refs/heads/").map(str::to_owned));
    if let Some(base) = base
        && let Some(base) = hash_of(&state.repository, base).await?
        && !state.head.is_empty()
    {
        let range = format!("{base}...{}", state.head);
        let args = ["rev-list", "--left-right", "--count", &range];
        let said = ask(folder, &args).await?;
        let mut counts = said.split_whitespace().map(|count| count.parse().ok());
        state.behind = counts.next().flatten();
        state.ahead = counts.next().flatten();
    }
    Ok(Some(state))
}

async fn is_gone(folder: &Path) -> Result<bool, GitError> {
    match tokio::fs::symlink_metadata(folder).await {
        Ok(_) => Ok(false),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(true),
        Err(err) => Err(err.into()),
    }
}

/// Git would only note that there is a repository, and nothing in it. Those
/// it was told to ignore count too, as they go with the folder.
async fn nested(folder: &Path) -> Result<Vec<String>, GitError> {
    let folder = folder.to_owned();
    let until = Instant::now() + LOCAL_TIMEOUT;
    let found = tokio::task::spawn_blocking(move || {
        let mut found = Vec::new();
        let mut left = vec![folder.clone()];
        while let Some(at) = left.pop() {
            if Instant::now() > until {
                return Err(std::io::ErrorKind::TimedOut.into());
            }
            for entry in std::fs::read_dir(&at)? {
                let entry = entry?;
                if entry.file_name() == ".git" {
                    if at != folder {
                        let name = at.strip_prefix(&folder).unwrap_or(&at);
                        found.push(name.to_string_lossy().into_owned());
                    }
                } else if entry.file_type()?.is_dir() {
                    left.push(entry.path());
                }
            }
        }
        found.sort();
        Ok::<_, std::io::Error>(found)
    });
    let found = found.await.map_err(std::io::Error::other)?;
    Ok(found?)
}

/// A folder for one index, for the server's user alone.
struct Scratch(PathBuf);

impl Scratch {
    async fn new() -> std::io::Result<Self> {
        let name = format!("paperclip-index-{}", uuid::Uuid::new_v4());
        let folder = std::env::temp_dir().join(name);
        let mut builder = tokio::fs::DirBuilder::new();
        #[cfg(unix)]
        builder.mode(0o700);
        builder.create(&folder).await?;
        Ok(Self(folder))
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Everything there is to save. `gone` is for a folder somebody removed:
/// the repository still knows what was committed and staged in it.
async fn snapshot(
    repository: &Path,
    known: &Known,
    gone: bool,
) -> Result<(Snapshot, String), GitError> {
    let folder = &known.folder;
    let at = if gone { repository } else { folder };
    let head = if gone {
        known.head.clone()
    } else {
        hash_of(folder, "HEAD").await?
    };
    let head = head.ok_or_else(|| GitError::Failed("the worktree has no commit".to_owned()))?;
    let own = ask(repository, &["rev-parse", &format!("{head}^{{tree}}")]).await?;
    let notes = notes_of(repository, folder).await?;
    let scratch = Scratch::new().await?;
    let run = async |index: &Path, args: &[&str]| {
        let index = index.to_string_lossy();
        git(at, args, LOCAL_TIMEOUT, &[("GIT_INDEX_FILE", &*index)]).await
    };

    // From a copy, so that the index of the worktree stays as it is.
    let staged = scratch.0.join("staged");
    let index = notes.as_ref().map(|notes| notes.join("index"));
    let copied = match index {
        Some(index) => match tokio::fs::copy(index, &staged).await {
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => false,
            copied => copied.map(|_| true)?,
        },
        None => false,
    };
    let index = if copied {
        match run(&staged, &["write-tree"]).await {
            // In a conflict there is no one version; the files have it.
            Err(GitError::Failed(_)) if !gone => {
                run(&staged, &["add", "--update", "--", "."]).await?;
                run(&staged, &["write-tree"]).await?
            }
            Err(GitError::Failed(_)) => own.clone(),
            tree => tree?,
        }
    } else {
        own.clone()
    };

    let work = if gone {
        index.clone()
    } else {
        // Read anew: an index can be told to look away from some files. New
        // and changed ones first, also where a sparse checkout has none;
        // then what is gone, where it has all.
        let files = scratch.0.join("files");
        for args in [
            &["read-tree", &index][..],
            &["add", "--ignore-removal", "--sparse", "--", "."],
            &["add", "--update", "--", "."],
        ] {
            run(&files, args).await?;
        }
        run(&files, &["write-tree"]).await?
    };

    let mut aside = Vec::new();
    for name in ASIDE {
        let Some(notes) = &notes else {
            break;
        };
        let Ok(hash) = tokio::fs::read_to_string(notes.join(name)).await else {
            continue;
        };
        let hash = hash.trim();
        if hash.bytes().all(|byte| byte.is_ascii_hexdigit())
            && let Some(hash) = hash_of(repository, hash).await?
        {
            aside.push(hash);
        }
    }
    let found = Snapshot {
        head,
        index,
        work,
        aside,
    };
    Ok((found, own))
}

/// The worktree of a plan, if git still knows it, and whether its folder is
/// gone. `None` when there is no repository any more either.
async fn found(plan: &ClosePlan) -> Result<Option<(PathBuf, Option<Known>, bool)>, GitError> {
    let gone = is_gone(&plan.folder).await?;
    let repository = match repository_of(&plan.project).await {
        Err(GitError::NoRepository | GitError::Folder(_)) if gone => return Ok(None),
        repository => repository?,
    };
    let known = listed(&repository, &plan.folder).await?;
    if known.is_none() && !gone && !plan.removing {
        return Err(GitError::RepositoryElsewhere);
    }
    Ok(Some((repository, known, gone)))
}

/// Whether removing it went so far that git does not work in it any more.
async fn is_half_gone(plan: &ClosePlan) -> Result<bool, GitError> {
    Ok(plan.removing && is_gone(&plan.folder.join(".git")).await?)
}

async fn is_held(repository: &Path, hash: &str) -> Result<bool, GitError> {
    let held = [
        "for-each-ref",
        "--count=1",
        "--format=%(refname)",
        "--contains",
        hash,
        "refs/heads",
        "refs/remotes",
        "refs/tags",
    ];
    Ok(!ask(repository, &held).await?.is_empty())
}

/// Whether what is there was saved before: on `saved`, or in the commit it
/// is on. Files that are gone since do not count once removing it began.
async fn is_saved(
    repository: &Path,
    plan: &ClosePlan,
    now: &Snapshot,
    own: &str,
) -> Result<bool, GitError> {
    let saved = match &plan.saved {
        Some(saved) => hash_of(repository, &format!("refs/heads/{saved}")).await?,
        None => None,
    };
    if plan.removing {
        let before = saved.as_deref().unwrap_or(own);
        let args = [
            "diff-tree",
            "-r",
            "--name-only",
            "--diff-filter=d",
            before,
            &now.work,
        ];
        let nothing_new = ask(repository, &args).await?.is_empty();
        return Ok(nothing_new && is_held(repository, &now.head).await?);
    }
    let Some(saved) = saved else {
        return Ok(false);
    };
    let tree = ask(repository, &["rev-parse", &format!("{saved}^{{tree}}")]).await?;
    let from = hash_of(repository, &format!("{saved}^1")).await?;
    let from = from.as_ref() == Some(&now.head) || saved == now.head;
    let plain = now.aside.is_empty() && (now.index == own || now.index == now.work);
    Ok(tree == now.work && from && plain)
}

/// Put all that is on no branch on a new one. The worktree stays as it is.
pub async fn save_work(plan: &ClosePlan) -> Result<Saved, GitError> {
    let Some((repository, Some(known), gone)) = found(plan).await? else {
        return Ok(Saved::default());
    };
    if !gone {
        if is_half_gone(plan).await? {
            return Ok(Saved::default());
        }
        check_own(&repository, &plan.folder).await?;
        if known.unfinished && !has_index(&repository, &plan.folder).await? {
            return Ok(Saved::default());
        }
        if let Some(first) = nested(&plan.folder).await?.first() {
            return Err(GitError::Nested(first.clone()));
        }
    }
    if known.locked && !known.unfinished {
        return Err(GitError::Locked);
    }
    let (now, own) = snapshot(&repository, &known, gone).await?;
    let staged = now.index != own && now.index != now.work;
    let changed = now.work != own || staged || !now.aside.is_empty();
    // On no branch, its commits would be forgotten with it.
    let mut rescued = None;
    if (changed || !is_held(&repository, &now.head).await?)
        && !is_saved(&repository, plan, &now, &own).await?
    {
        let commit = async |tree: &str, parents: &[&str], message: &str| {
            let mut args = vec!["commit-tree", tree];
            for parent in parents {
                args.extend(["-p", parent]);
            }
            args.extend(["-m", message]);
            git(&repository, &args, LOCAL_TIMEOUT, &RESCUER).await
        };
        let mut last = now.head.clone();
        if changed {
            let mut parents = vec![now.head.clone()];
            if staged {
                let message = "Staged when the worktree was closed";
                parents.push(commit(&now.index, &[&now.head], message).await?);
            }
            parents.extend(now.aside.iter().cloned());
            let parents: Vec<&str> = parents.iter().map(String::as_str).collect();
            let message = "Saved when the worktree was closed";
            last = commit(&now.work, &parents, message).await?;
        }
        let name = format!("refs/heads/{}", plan.rescue);
        // Only a new one: no branch of somebody else is moved.
        let args = ["update-ref", "--create-reflog", &name, &last, ""];
        ask(&repository, &args).await?;
        rescued = Some(plan.rescue.clone());
    }
    Ok(Saved {
        rescued,
        snapshot: Some(now),
    })
}

/// What git left of a folder it knows no more, or that it cannot remove.
async fn delete_rest(folder: &Path) -> Result<(), GitError> {
    if is_gone(folder).await? {
        return Ok(());
    }
    // Not behind a link, whatever was put there.
    if tokio::fs::canonicalize(folder).await? != folder {
        return Err(GitError::RepositoryElsewhere);
    }
    if let Some(first) = nested(folder).await?.first() {
        return Err(GitError::Nested(first.clone()));
    }
    tokio::fs::remove_dir_all(folder).await?;
    Ok(())
}

/// Remove the worktree after [`save_work`]. When it is not as it was saved,
/// it stays.
pub async fn remove_worktree(plan: &ClosePlan, saved: &Saved) -> Result<Removed, GitError> {
    let mut removed = Removed::default();
    let Some((repository, ..)) = found(plan).await? else {
        let why = "The repository of this workspace is not there any more.";
        removed.warnings.push(why.to_owned());
        return Ok(removed);
    };
    let turn = turn_of(&repository);
    let _turn = turn.lock().await;
    if let Some((_, known, gone)) = found(plan).await? {
        take_away(&repository, plan, saved, known, gone).await?;
    }
    if let Some(branch) = &plan.branch {
        match delete_merged(&repository, branch, plan.base.as_deref()).await {
            Ok(None) => removed.branch_deleted = true,
            Ok(Some(why)) => removed
                .warnings
                .push(format!("Branch \"{branch}\" stays: {why}")),
            Err(err) => removed
                .warnings
                .push(format!("Branch \"{branch}\" stays: {err}")),
        }
    }
    Ok(removed)
}

async fn take_away(
    repository: &Path,
    plan: &ClosePlan,
    saved: &Saved,
    known: Option<Known>,
    gone: bool,
) -> Result<(), GitError> {
    let folder = &plan.folder;
    let Some(known) = known else {
        return delete_rest(folder).await;
    };
    if known.locked && !known.unfinished {
        return Err(GitError::Locked);
    }
    if !gone && is_half_gone(plan).await? {
        delete_rest(folder).await?;
    } else if gone || !known.unfinished || has_index(repository, folder).await? {
        // The same as was saved, a moment before it goes.
        if !gone {
            check_own(repository, folder).await?;
            if let Some(first) = nested(folder).await?.first() {
                return Err(GitError::Nested(first.clone()));
            }
        }
        let (now, _) = snapshot(repository, &known, gone).await?;
        if saved.snapshot.as_ref() != Some(&now) {
            return Err(GitError::StillUsed);
        }
    }
    let place = folder.to_string_lossy();
    // All there is to save is saved, and that is what it would ask about.
    let mut args = vec!["worktree", "remove", "--force"];
    if known.unfinished {
        // Once more, as git locked it when it began to make it.
        args.push("--force");
    }
    args.extend(["--end-of-options", &place]);
    // Never `prune`: it forgets each one whose disk is away as well.
    if let Err(err) = ask(repository, &args).await {
        // Git forgets one also when it cannot remove all its files.
        if listed(repository, folder).await?.is_some() {
            return Err(err);
        }
        delete_rest(folder).await?;
    }
    Ok(())
}

/// Why the branch stays, if it does.
async fn delete_merged(
    repository: &Path,
    branch: &str,
    base: Option<&str>,
) -> Result<Option<&'static str>, GitError> {
    let full = format!("refs/heads/{branch}");
    let Some(hash) = hash_of(repository, &full).await? else {
        return Ok(None);
    };
    let stands = ["symbolic-ref", "--quiet", &full];
    if maybe(repository, &stands).await?.is_some() {
        return Ok(Some("it stands for another one"));
    }
    let known = worktrees(repository).await?;
    if known.iter().any(|one| one.on.as_ref() == Some(&full)) {
        return Ok(Some("it is checked out"));
    }
    let base = match base {
        Some(base) => hash_of(repository, base).await?,
        None => None,
    };
    let Some(base) = base else {
        return Ok(Some("what it started from is not known"));
    };
    let merged = ["merge-base", "--is-ancestor", &hash, &base];
    if maybe(repository, &merged).await?.is_none() {
        return Ok(Some("it holds commits that are not merged"));
    }
    // The base can be a hash, or what is checked out: then nothing else may
    // hold these commits.
    let held = ["for-each-ref", "--format=%(refname)", "--contains", &hash];
    let held = [&held[..], &["refs/heads", "refs/remotes", "refs/tags"]].concat();
    if !ask(repository, &held)
        .await?
        .lines()
        .any(|name| name != full)
    {
        return Ok(Some("no other branch holds its commits"));
    }
    ask(
        repository,
        &["update-ref", "--no-deref", "-d", &full, &hash],
    )
    .await?;
    Ok(None)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::git_worktree::tests::Home;
    use crate::git_worktree::{Worktree, make_worktree};

    async fn made(home: &Home, branch: &str) -> Worktree {
        make_worktree(&home.plan(branch, None)).await.unwrap()
    }

    fn plan(home: &Home, made: &Worktree) -> ClosePlan {
        ClosePlan {
            project: home.0.join("near"),
            folder: made.folder.clone(),
            branch: Some(made.branch.clone()),
            base: Some(made.base.clone()),
            rescue: "paperclip/rescue/one/now".to_owned(),
            ..ClosePlan::default()
        }
    }

    /// The new branch, if one was needed, and how the removal went.
    async fn close(plan: &ClosePlan) -> Result<(Option<String>, Removed), GitError> {
        let saved = save_work(plan).await?;
        let removed = remove_worktree(plan, &saved).await?;
        Ok((saved.rescued, removed))
    }

    async fn state(home: &Home, made: &Worktree) -> Option<WorktreeState> {
        let project = home.0.join("near");
        let found = look_at(&project, &made.folder, Some(&made.base)).await;
        found.unwrap()
    }

    #[tokio::test]
    async fn an_unused_one_goes_with_its_branch() {
        let home = Home::new();
        let one = made(&home, "one").await;
        let found = state(&home, &one).await.unwrap();
        assert_eq!(found.branch.as_deref(), Some("one"));
        assert_eq!((found.changed, found.unknown), (0, 0));
        assert_eq!((found.ahead, found.behind), (Some(0), Some(0)));
        let (rescued, removed) = close(&plan(&home, &one)).await.unwrap();
        assert!(removed.branch_deleted && rescued.is_none());
        assert!(!one.folder.exists());
        assert_eq!(home.git("near", &["branch", "--list", "one"]), "");
        assert_eq!(state(&home, &one).await, None);
        // Once more does no harm.
        let (_, again) = close(&plan(&home, &one)).await.unwrap();
        assert!(again.warnings.is_empty(), "{again:?}");
    }

    #[tokio::test]
    async fn what_nobody_committed_is_kept_on_a_branch() {
        let home = Home::new();
        let one = made(&home, "one").await;
        let folder = one.folder.to_str().unwrap();
        home.commit(folder, "mine");
        std::fs::write(one.folder.join("file"), "changed").unwrap();
        std::fs::write(one.folder.join("new"), "new").unwrap();
        // Also what was staged.
        std::fs::write(one.folder.join("staged"), "staged").unwrap();
        home.git(folder, &["add", "staged"]);
        let found = state(&home, &one).await.unwrap();
        assert_eq!((found.changed, found.unknown), (2, 1));
        assert_eq!(found.ahead, Some(1));

        let (rescued, removed) = close(&plan(&home, &one)).await.unwrap();
        assert!(!one.folder.exists());
        // It holds a commit that is nowhere else.
        assert!(!removed.branch_deleted);
        assert_eq!(removed.warnings.len(), 1);
        let rescue = rescued.unwrap();
        for (file, text) in [("file", "changed"), ("new", "new"), ("staged", "staged")] {
            let named = format!("{rescue}:{file}");
            assert_eq!(home.git("near", &["show", &named]), text);
        }
        let parent = home.git("near", &["rev-parse", &format!("{rescue}^")]);
        assert_eq!(parent, home.git("near", &["rev-parse", "one"]));
    }

    #[tokio::test]
    async fn commits_on_no_branch_are_kept_too() {
        let home = Home::new();
        let one = made(&home, "one").await;
        let folder = one.folder.to_str().unwrap();
        home.git(folder, &["checkout", "-q", "--detach"]);
        let last = home.commit(folder, "loose");
        assert_eq!(state(&home, &one).await.unwrap().branch, None);
        let (rescued, removed) = close(&plan(&home, &one)).await.unwrap();
        assert!(removed.branch_deleted);
        let rescue = rescued.unwrap();
        assert_eq!(home.git("near", &["rev-parse", &rescue]), last);
    }

    #[tokio::test]
    async fn what_cannot_be_saved_stays() {
        let home = Home::new();
        let one = made(&home, "one").await;
        let folder = one.folder.to_str().unwrap();
        home.git(folder, &["init", "-q", "inner"]);
        assert_eq!(state(&home, &one).await.unwrap().nested, ["inner"]);
        let why = close(&plan(&home, &one)).await.unwrap_err();
        assert!(matches!(why, GitError::Nested(_)), "{why}");
        std::fs::remove_dir_all(one.folder.join("inner")).unwrap();

        // A branch of that name is there already.
        std::fs::write(one.folder.join("new"), "new").unwrap();
        home.git("near", &["branch", "paperclip/rescue/one/now"]);
        let why = close(&plan(&home, &one)).await.unwrap_err();
        assert!(matches!(why, GitError::Failed(_)), "{why}");
        assert!(one.folder.join("new").exists());
    }

    #[tokio::test]
    async fn only_a_worktree_of_the_project_is_removed() {
        let home = Home::new();
        let one = made(&home, "one").await;
        for folder in ["near", "far", "."] {
            let mut plan = plan(&home, &one);
            plan.folder = home.0.join(folder).canonicalize().unwrap();
            let why = close(&plan).await.unwrap_err();
            assert!(matches!(why, GitError::RepositoryElsewhere), "{folder}");
        }
        // Nor one that says it belongs to another repository.
        let other = home.0.join("far/.git");
        std::fs::write(
            one.folder.join(".git"),
            format!("gitdir: {}\n", other.display()),
        )
        .unwrap();
        let why = close(&plan(&home, &one)).await.unwrap_err();
        assert!(matches!(why, GitError::RepositoryElsewhere), "{why}");
        assert!(one.folder.join("file").exists());
    }

    /// What git looks away from unless it is asked in the right way.
    #[tokio::test]
    async fn staged_and_hidden_changes_are_saved() {
        let home = Home::new();
        let one = made(&home, "one").await;
        let folder = one.folder.to_str().unwrap();
        std::fs::create_dir_all(one.folder.join("away")).unwrap();
        for name in ["away/file", "quiet"] {
            std::fs::write(one.folder.join(name), "one").unwrap();
        }
        std::fs::write(one.folder.join(".gitignore"), "/dist\n").unwrap();
        home.git(folder, &["add", "."]);
        home.git(folder, &["commit", "-qm", "two"]);
        std::fs::create_dir(one.folder.join("dist")).unwrap();
        for text in ["staged", "changed"] {
            std::fs::write(one.folder.join("dist/kept"), text).unwrap();
            std::fs::write(one.folder.join("deleted"), text).unwrap();
            if text == "staged" {
                home.git(folder, &["add", "-f", "dist/kept", "deleted"]);
            }
        }
        std::fs::remove_file(one.folder.join("deleted")).unwrap();
        std::fs::write(one.folder.join("dist/left"), "left").unwrap();
        home.git(folder, &["update-index", "--assume-unchanged", "quiet"]);
        std::fs::write(one.folder.join("quiet"), "changed").unwrap();
        home.git(folder, &["update-index", "--skip-worktree", "away/file"]);
        std::fs::write(one.folder.join("away/file"), "changed").unwrap();
        let found = state(&home, &one).await.unwrap();
        assert_eq!(
            (found.ignored, &*found.ignored_names),
            (1, &["dist/left".to_owned()][..])
        );

        let (rescued, _) = close(&plan(&home, &one)).await.unwrap();
        let rescue = rescued.unwrap();
        for (at, text) in [
            (":dist/kept", "changed"),
            (":quiet", "changed"),
            (":away/file", "changed"),
            ("^2:dist/kept", "staged"),
            ("^2:deleted", "staged"),
        ] {
            let named = format!("{rescue}{at}");
            assert_eq!(home.git("near", &["show", &named]), text, "{at}");
        }
    }

    #[tokio::test]
    async fn changes_outside_of_a_sparse_checkout_are_saved() {
        let home = Home::new();
        std::fs::create_dir(home.0.join("near/in")).unwrap();
        std::fs::create_dir(home.0.join("near/out")).unwrap();
        for name in ["in/file", "out/file", "out/other"] {
            std::fs::write(home.0.join("near").join(name), "one").unwrap();
        }
        home.git("near", &["add", "."]);
        home.git("near", &["commit", "-qm", "folders"]);
        let mut wanted = home.plan("one", None);
        wanted.base = Some("main".to_owned());
        let one = make_worktree(&wanted).await.unwrap();
        let folder = one.folder.to_str().unwrap();
        home.git(folder, &["sparse-checkout", "set", "--cone", "in"]);
        assert!(!one.folder.join("out").exists());
        std::fs::create_dir(one.folder.join("out")).unwrap();
        std::fs::write(one.folder.join("out/file"), "changed").unwrap();
        let (rescued, _) = close(&plan(&home, &one)).await.unwrap();
        let rescue = rescued.unwrap();
        // The rest is not there, and is not taken for deleted.
        for (file, text) in [
            ("out/file", "changed"),
            ("out/other", "one"),
            ("in/file", "one"),
        ] {
            let named = format!("{rescue}:{file}");
            assert_eq!(home.git("near", &["show", &named]), text, "{file}");
        }
    }

    #[tokio::test]
    async fn what_a_rebase_put_aside_is_saved() {
        let home = Home::new();
        let one = made(&home, "one").await;
        let folder = one.folder.to_str().unwrap();
        std::fs::write(one.folder.join("other"), "one").unwrap();
        home.git(folder, &["add", "other"]);
        home.git(folder, &["commit", "-qm", "other"]);
        home.commit(folder, "mine");
        home.commit("near", "theirs");
        std::fs::write(one.folder.join("other"), "aside").unwrap();
        // It stops at the conflict.
        let mut git = std::process::Command::new("git");
        git.args(["-c", "user.name=T", "-c", "user.email=t@example.test"]);
        git.args(["rebase", "-q", "--autostash", "main"]);
        let done = git.current_dir(&one.folder).output().unwrap();
        assert!(!done.status.success());
        assert_ne!(std::fs::read(one.folder.join("other")).unwrap(), b"aside");
        let (rescued, _) = close(&plan(&home, &one)).await.unwrap();
        let rescue = rescued.unwrap();
        let parents = home.git("near", &["rev-list", "--parents", "-1", &rescue]);
        let parents = parents.split_whitespace().skip(1);
        let aside = |parent: &&str| {
            let named = format!("{parent}:other");
            home.git("near", &["show", &named]) == "aside"
        };
        assert_eq!(parents.filter(aside).count(), 1);
    }

    #[tokio::test]
    async fn one_whose_folder_is_gone_leaves_the_others() {
        let home = Home::new();
        let one = made(&home, "one").await;
        let other = made(&home, "other").await;
        let folder = one.folder.to_str().unwrap();
        home.git(folder, &["checkout", "-q", "--detach"]);
        home.commit(folder, "loose");
        std::fs::write(one.folder.join("new"), "staged").unwrap();
        home.git(folder, &["add", "new"]);
        std::fs::remove_dir_all(&one.folder).unwrap();
        // On a disk that is away for a while.
        let away = home.0.join("away");
        std::fs::rename(&other.folder, &away).unwrap();
        let (rescued, _) = close(&plan(&home, &one)).await.unwrap();
        let rescue = rescued.unwrap();
        for (file, text) in [("file", "loose"), ("new", "staged")] {
            let named = format!("{rescue}:{file}");
            assert_eq!(home.git("near", &["show", &named]), text);
        }
        std::fs::rename(&away, &other.folder).unwrap();
        home.git(other.folder.to_str().unwrap(), &["status"]);
        let all = home.git("near", &["worktree", "list", "--porcelain"]);
        assert!(!all.contains(folder) && all.contains(other.folder.to_str().unwrap()));
        // Also without its repository.
        std::fs::remove_dir_all(home.0.join("near")).unwrap();
        let (_, removed) = close(&plan(&home, &one)).await.unwrap();
        assert_eq!(removed.warnings.len(), 1);
    }

    #[tokio::test]
    async fn a_removal_that_stopped_goes_on() {
        let home = Home::new();
        let one = made(&home, "one").await;
        std::fs::write(one.folder.join("new"), "new").unwrap();
        let mut plan = plan(&home, &one);
        let saved = save_work(&plan).await.unwrap();
        plan.saved.clone_from(&saved.rescued);
        // Said again, it is not saved again.
        assert_eq!(save_work(&plan).await.unwrap().rescued, None);
        // Some is gone, then its `.git`, then git does not know it.
        plan.removing = true;
        std::fs::remove_file(one.folder.join("file")).unwrap();
        assert_eq!(save_work(&plan).await.unwrap().rescued, None);
        std::fs::remove_file(one.folder.join(".git")).unwrap();
        let notes = home.0.join("near/.git/worktrees/one");
        for forgotten in [false, true] {
            if forgotten {
                std::fs::create_dir(&one.folder).unwrap();
                std::fs::write(one.folder.join("rest"), "rest").unwrap();
            }
            assert_eq!(notes.exists(), !forgotten);
            let (rescued, _) = close(&plan).await.unwrap();
            assert_eq!(rescued, None);
            assert!(!one.folder.exists());
        }
        // Only when it began.
        std::fs::create_dir(&one.folder).unwrap();
        plan.removing = false;
        let why = close(&plan).await.unwrap_err();
        assert!(matches!(why, GitError::RepositoryElsewhere), "{why}");
    }

    #[tokio::test]
    async fn a_lock_is_heeded_unless_git_was_stopped() {
        let home = Home::new();
        let one = made(&home, "one").await;
        let folder = one.folder.to_str().unwrap();
        home.git("near", &["worktree", "lock", folder]);
        assert!(state(&home, &one).await.unwrap().locked);
        let why = close(&plan(&home, &one)).await.unwrap_err();
        assert!(matches!(why, GitError::Locked), "{why}");
        // Stopped while it was made.
        let notes = home.0.join("near/.git/worktrees/one");
        std::fs::write(notes.join("locked"), "initializing").unwrap();
        std::fs::remove_file(notes.join("index")).unwrap();
        assert!(!state(&home, &one).await.unwrap().locked);
        let (rescued, removed) = close(&plan(&home, &one)).await.unwrap();
        assert!(rescued.is_none() && removed.branch_deleted);
        assert!(!one.folder.exists());
    }

    #[tokio::test]
    async fn a_branch_that_stands_for_another_one_stays() {
        let home = Home::new();
        let one = made(&home, "one").await;
        let folder = one.folder.to_str().unwrap();
        home.git(folder, &["checkout", "-q", "--detach"]);
        home.git(
            "near",
            &["symbolic-ref", "refs/heads/one", "refs/heads/main"],
        );
        let (_, removed) = close(&plan(&home, &one)).await.unwrap();
        assert!(!removed.branch_deleted);
        assert!(!home.git("near", &["branch", "--list", "main"]).is_empty());
    }
}
