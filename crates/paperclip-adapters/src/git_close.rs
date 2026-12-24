//! What a worktree holds, and taking it away without losing any of it
//! (W2-40 E3; TS `inspectGitCloseReadiness` and
//! `cleanupExecutionWorkspaceArtifacts`).

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};
use std::time::Instant;

use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use crate::git_repositories::{is_left_over, is_only_fetched, is_place, take_repositories};
use crate::git_worktree::{
    GitError, Known, LOCAL_TIMEOUT, ask, git, has_index, hash_of, maybe, notes_of, repository_of,
    store_of, top_of, turn_of, worktrees,
};

/// Whoever may read a workspace can have it looked at.
const LOOKING_AT_ONCE: usize = 4;
const NAMES_SHOWN: usize = 3;
/// As many as fit on one command line.
const NAMES_AT_ONCE: usize = 200;
/// The files that say what git ignores.
const RULES: &str = ":(glob)**/.gitignore";
/// Where git notes the changes it put aside before a rebase or merge, and
/// what is being merged.
const ASIDE: [&str; 4] = [
    "MERGE_HEAD",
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
    /// The commit that had everything when it was saved before.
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
    /// Another one, for what was saved before and that no branch had any more.
    pub before: Option<String>,
    /// The commit that has everything, on that branch or one that was there.
    pub commit: Option<String>,
    pub warnings: Vec<String>,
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
    static LOOKING: LazyLock<Arc<Semaphore>> =
        LazyLock::new(|| Arc::new(Semaphore::new(LOOKING_AT_ONCE)));
    let turn = LOOKING.clone().acquire_owned().await;
    let turn = turn.map_err(std::io::Error::other)?;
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
        nested: not_saved(folder, Some(turn), false).await?.unsaved,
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
async fn nested(
    folder: &Path,
    turn: Option<OwnedSemaphorePermit>,
) -> Result<Vec<String>, GitError> {
    let folder = folder.to_owned();
    let until = Instant::now() + LOCAL_TIMEOUT;
    let found = tokio::task::spawn_blocking(move || {
        // Given back when it is done, also when nobody waits any more.
        let _turn = turn;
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

/// The repositories in a worktree, by whether they can go with it.
#[derive(Debug, Default)]
struct Inner {
    /// Fetched for the task and holding nothing else, so that they can be
    /// fetched again.
    fetched: Vec<String>,
    /// They would be lost.
    unsaved: Vec<String>,
}

/// `removing` is that the removal began, so that what it left is no work.
async fn inner_repositories(
    folder: &Path,
    turn: Option<OwnedSemaphorePermit>,
    removing: bool,
) -> Result<Inner, GitError> {
    let mut found = Inner::default();
    for name in nested(folder, turn).await? {
        if removing && is_left_over(&name) {
            continue;
        }
        if is_place(&name) && is_only_fetched(&folder.join(&name)).await? {
            found.fetched.push(name);
        } else {
            found.unsaved.push(name);
        }
    }
    Ok(found)
}

/// What git cannot save: repositories, and what lies in the place of a
/// submodule that was never filled. Git does not say a word of that.
async fn not_saved(
    folder: &Path,
    turn: Option<OwnedSemaphorePermit>,
    removing: bool,
) -> Result<Inner, GitError> {
    let mut found = inner_repositories(folder, turn, removing).await?;
    for name in filled_submodules(folder).await? {
        if !found.unsaved.contains(&name) {
            found.unsaved.push(name);
        }
    }
    found.unsaved.sort();
    Ok(found)
}

/// The places of submodules with something in them.
pub(crate) async fn filled_submodules(folder: &Path) -> Result<Vec<String>, GitError> {
    let known = ask(folder, &["ls-files", "--stage", "-z"]).await?;
    let mut found = Vec::new();
    for entry in known.split('\0').filter(|one| one.starts_with("160000 ")) {
        let Some((_, name)) = entry.split_once('\t') else {
            continue;
        };
        let place = folder.join(name);
        // In the place of a link git sees that something changed.
        let there = tokio::fs::symlink_metadata(&place).await;
        if there.is_ok_and(|there| there.is_dir())
            && tokio::fs::read_dir(&place)
                .await?
                .next_entry()
                .await?
                .is_some()
        {
            found.push(name.to_owned());
        }
    }
    Ok(found)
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

/// Have git read rules that are not on disk from the index that `with`
/// names: all it has, or those of `only`. Else what they hide counts as new.
async fn heed_missing_rules(
    folder: &Path,
    with: &[(&str, &str)],
    only: Option<&HashSet<String>>,
) -> Result<(), GitError> {
    let missing = ["ls-files", "--deleted", "-z", "--", RULES];
    let missing = git(folder, &missing, LOCAL_TIMEOUT, with).await?;
    let missing = missing.split('\0').filter(|one| !one.is_empty());
    let missing = missing.filter(|one| only.is_none_or(|only| only.contains(*one)));
    let missing: Vec<&str> = missing.collect();
    for some in missing.chunks(NAMES_AT_ONCE) {
        let args = [&["update-index", "--skip-worktree", "--"][..], some].concat();
        git(folder, &args, LOCAL_TIMEOUT, with).await?;
    }
    Ok(())
}

/// A removal that stopped can have taken `.gitignore` before what it hides.
/// Put those of `began` that are gone in the index that `with` names, as
/// they were, and nothing else.
async fn put_back_rules(
    folder: &Path,
    scratch: &Path,
    with: &[(&str, &str)],
    began: &str,
) -> Result<(), GitError> {
    let index = scratch.join("rules");
    let index = index.to_string_lossy();
    let of_rules = [("GIT_INDEX_FILE", &*index)];
    git(folder, &["read-tree", began], LOCAL_TIMEOUT, &of_rules).await?;
    let all = ["ls-files", "--stage", "-z", "--", RULES];
    let all = git(folder, &all, LOCAL_TIMEOUT, &of_rules).await?;
    let mut gone = Vec::new();
    for entry in all.split('\0') {
        let Some((what, name)) = entry.split_once('\t') else {
            continue;
        };
        let place = folder.join(name);
        // They hide nothing where their folder is gone, or is a link now.
        let Some(parent) = place.parent() else {
            continue;
        };
        let real = tokio::fs::canonicalize(parent).await;
        if !real.is_ok_and(|real| real == parent && real.is_dir()) || !is_gone(&place).await? {
            continue;
        }
        let mut what = what.split(' ');
        if let (Some(mode), Some(hash)) = (what.next(), what.next()) {
            gone.push((name, format!("{mode},{hash},{name}")));
        }
    }
    for some in gone.chunks(NAMES_AT_ONCE) {
        let mut args = vec!["update-index", "--add", "--replace"];
        for (_, entry) in some {
            args.extend(["--cacheinfo", entry]);
        }
        git(folder, &args, LOCAL_TIMEOUT, with).await?;
        let mut args = vec!["update-index", "--skip-worktree", "--"];
        args.extend(some.iter().map(|(name, _)| *name));
        git(folder, &args, LOCAL_TIMEOUT, with).await?;
    }
    Ok(())
}

/// What git would call new, and is not saved because rules hid it that are
/// gone by now. One made since cannot be told from one that was there.
fn left_out(new: &str, saved: &str) -> Option<String> {
    let saved: HashSet<&str> = saved.split('\0').collect();
    let names = new.split('\0').filter(|name| !name.is_empty());
    let names: Vec<&str> = names.filter(|name| !saved.contains(name)).collect();
    let first = names.iter().take(NAMES_SHOWN).copied();
    let first = first.collect::<Vec<_>>().join("\", \"");
    let more = if names.len() > NAMES_SHOWN {
        " and more"
    } else {
        ""
    };
    (!names.is_empty()).then(|| {
        format!(
            "Files that git was told to ignore before the removal began are not saved, also when \
             they are newer: \"{first}\"{more}."
        )
    })
}

/// Everything there is to save. `gone` is for a folder somebody removed:
/// the repository still knows what was committed and staged in it. `began`
/// is the commit with all of it when removing it began.
async fn snapshot(
    repository: &Path,
    known: &Known,
    gone: bool,
    began: Option<&str>,
) -> Result<(Snapshot, String, Vec<String>), GitError> {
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
    let mut warnings = Vec::new();
    // An index can be in parts, which lie with the notes.
    let notes_folder = notes.as_ref().filter(|_| gone);
    let notes_folder = notes_folder.map(|notes| notes.to_string_lossy().into_owned());
    let run = async |index: &Path, args: &[&str]| {
        let index = index.to_string_lossy();
        let mut with = vec![("GIT_INDEX_FILE", &*index)];
        with.extend(notes_folder.as_deref().map(|notes| ("GIT_DIR", notes)));
        git(at, args, LOCAL_TIMEOUT, &with).await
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
    // Which files a sparse checkout does not have; they are not deleted.
    let mut absent = HashSet::new();
    if copied && !gone {
        let all = run(&staged, &["ls-files", "-t", "-z"]).await?;
        let all = all.split('\0').filter_map(|one| one.strip_prefix("S "));
        absent.extend(all.map(str::to_owned));
    }
    let index = if copied {
        match run(&staged, &["write-tree"]).await {
            // In a conflict there is no one version; the files have it.
            Err(GitError::Failed(_)) if !gone => {
                run(&staged, &["add", "--update", "--", "."]).await?;
                run(&staged, &["write-tree"]).await?
            }
            Err(GitError::Failed(why)) => {
                warnings.push(format!(
                    "Its folder is gone, and what was staged could not be saved: {why}"
                ));
                own.clone()
            }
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
        // then what is gone.
        let files = scratch.0.join("files");
        run(&files, &["read-tree", &index]).await?;
        {
            let index = files.to_string_lossy();
            let with = [("GIT_INDEX_FILE", &*index)];
            heed_missing_rules(folder, &with, Some(&absent)).await?;
            if let Some(began) = began {
                put_back_rules(folder, &scratch.0, &with, began).await?;
            }
        }
        run(&files, &["add", "--ignore-removal", "--sparse", "--", "."]).await?;
        if began.is_some() {
            let new = ["ls-files", "--others", "--exclude-standard", "-z"];
            let new = ask(folder, &new).await?;
            let saved = run(&files, &["ls-files", "-z"]).await?;
            warnings.extend(left_out(&new, &saved));
        }
        // Also one that a folder took the place of, or that is now behind a
        // link: `ls-files --deleted` does not name those.
        let missing = ["diff-files", "--name-only", "--diff-filter=D", "-z"];
        let deleted = run(&files, &missing).await?;
        let deleted = deleted.split('\0').filter(|one| !one.is_empty());
        let deleted: Vec<&str> = deleted.filter(|one| !absent.contains(*one)).collect();
        if !deleted.is_empty() {
            let list = scratch.0.join("deleted");
            tokio::fs::write(&list, deleted.join("\0")).await?;
            let list = format!("--pathspec-from-file={}", list.to_string_lossy());
            let args = [
                "--literal-pathspecs",
                "rm",
                "--cached",
                "--quiet",
                "--sparse",
                "--force",
                "--ignore-unmatch",
                &list,
                "--pathspec-file-nul",
            ];
            run(&files, &args).await?;
        }
        run(&files, &["write-tree"]).await?
    };

    let mut aside = Vec::new();
    for name in ASIDE {
        let Some(notes) = &notes else {
            break;
        };
        let hash = match tokio::fs::read_to_string(notes.join(name)).await {
            Ok(hash) => hash,
            // Not a file where git keeps such names in another way.
            Err(_) if !gone && !name.contains('/') => {
                hash_of(folder, name).await?.unwrap_or_default()
            }
            Err(_) => continue,
        };
        for hash in hash.split_whitespace() {
            if hash.bytes().all(|byte| byte.is_ascii_hexdigit())
                && let Some(hash) = hash_of(repository, hash).await?
                && !aside.contains(&hash)
            {
                aside.push(hash);
            }
        }
    }
    let found = Snapshot {
        head,
        index,
        work,
        aside,
    };
    Ok((found, own, warnings))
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

/// The commit that had everything when removing it began, if it did.
async fn began_with(repository: &Path, plan: &ClosePlan) -> Result<Option<String>, GitError> {
    match &plan.saved {
        Some(saved) if plan.removing => hash_of(repository, saved).await,
        _ => Ok(None),
    }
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

/// The commit that has all of this from before, if there is one. Files that
/// are gone since do not count once removing it began.
async fn saved_before(
    repository: &Path,
    plan: &ClosePlan,
    now: &Snapshot,
    own: &str,
) -> Result<Option<String>, GitError> {
    let Some(saved) = &plan.saved else {
        return Ok(None);
    };
    let Some(saved) = hash_of(repository, saved).await? else {
        return Ok(None);
    };
    if !is_held(repository, &saved).await? || !is_held(repository, &now.head).await? {
        return Ok(None);
    }
    // Not `show`: what that writes, the settings of a person can change.
    let tree = ask(repository, &["rev-parse", &format!("{saved}^{{tree}}")]).await?;
    let parents = ask(repository, &["rev-parse", &format!("{saved}^@")]).await?;
    let parents: Vec<String> = parents.split_whitespace().map(str::to_owned).collect();
    let mut trees = vec![own.to_owned(), now.work.clone(), tree.clone()];
    for parent in &parents {
        trees.push(ask(repository, &["rev-parse", &format!("{parent}^{{tree}}")]).await?);
    }
    let files = if plan.removing {
        added(repository, &saved, &now.work).await?.is_empty()
    } else {
        tree == now.work && (saved == now.head || parents.first() == Some(&now.head))
    };
    let all =
        files && trees.contains(&now.index) && now.aside.iter().all(|one| parents.contains(one));
    Ok(all.then_some(saved))
}

/// The files of a tree that a commit has not, or not like this.
async fn added(repository: &Path, commit: &str, tree: &str) -> Result<Vec<String>, GitError> {
    let args = [
        "diff-tree",
        "-r",
        "-z",
        "--name-only",
        "--diff-filter=d",
        commit,
        tree,
    ];
    let said = ask(repository, &args).await?;
    let names = said.split('\0').filter(|name| !name.is_empty());
    Ok(names.map(str::to_owned).collect())
}

/// What is left in a folder that git does not work in any more, as a tree,
/// when some of it is not in `saved`; and what people should know of it.
async fn new_in_rest(
    repository: &Path,
    folder: &Path,
    saved: &str,
) -> Result<(Option<String>, Option<String>), GitError> {
    let scratch = Scratch::new().await?;
    let (index, store) = (scratch.0.join("rest"), store_of(repository).await?);
    let (index, store) = (index.to_string_lossy(), store.to_string_lossy());
    let place = folder.to_string_lossy();
    let with = [
        ("GIT_INDEX_FILE", &*index),
        ("GIT_DIR", &*store),
        ("GIT_WORK_TREE", &*place),
    ];
    let run = async |args: &[&str]| git(folder, args, LOCAL_TIMEOUT, &with).await;
    run(&["read-tree", saved]).await?;
    let new = run(&["ls-files", "--others", "--exclude-standard", "-z"]).await?;
    heed_missing_rules(folder, &with, None).await?;
    run(&["add", "--ignore-removal", "--sparse", "--", "."]).await?;
    let left_out = left_out(&new, &run(&["ls-files", "-z"]).await?);
    let tree = run(&["write-tree"]).await?;
    let new = !added(repository, saved, &tree).await?.is_empty();
    Ok((new.then_some(tree), left_out))
}

/// Whether the folder has a repository of its own, or belongs to another
/// one: what git leaves of a worktree has no `.git`, or the file that names
/// its notes.
async fn is_another(repository: &Path, folder: &Path) -> Result<bool, GitError> {
    let own = folder.join(".git");
    match tokio::fs::symlink_metadata(&own).await {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(err) => return Err(err.into()),
        Ok(found) if !found.is_file() => return Ok(true),
        Ok(_) => {}
    }
    let said = tokio::fs::read_to_string(&own).await?;
    let named = said.strip_prefix("gitdir:").map(str::trim);
    let named = named.map(|named| folder.join(named));
    let notes = store_of(repository).await?.join("worktrees");
    let real = async |path: &Path| match path.parent() {
        Some(parent) => tokio::fs::canonicalize(parent).await.ok(),
        None => None,
    };
    Ok(match named {
        // Its own notes are gone, those of all worktrees may be as well.
        Some(named) => named.parent() != Some(&notes) && real(&named).await != Some(notes),
        None => true,
    })
}

/// Put all that is on no branch on a new one. The worktree stays as it is.
pub async fn save_work(plan: &ClosePlan) -> Result<Saved, GitError> {
    let before = keep_before(plan).await?;
    let saved = save_now(plan).await?;
    Ok(Saved { before, ..saved })
}

/// What was saved before was on a branch then. It can have been moved since,
/// as by a command that tears the worktree down.
async fn keep_before(plan: &ClosePlan) -> Result<Option<String>, GitError> {
    let (Some(saved), Some((repository, ..))) = (&plan.saved, found(plan).await?) else {
        return Ok(None);
    };
    let Some(saved) = hash_of(&repository, saved).await? else {
        return Ok(None);
    };
    if is_held(&repository, &saved).await? {
        return Ok(None);
    }
    let name = format!("{}-before", plan.rescue);
    let full = format!("refs/heads/{name}");
    let args = ["update-ref", "--create-reflog", &full, &saved, ""];
    ask(&repository, &args).await?;
    Ok(Some(name))
}

/// Hold what is saved while commands run that can move or delete the branch
/// it is on, also when the server stops meanwhile. `name` is told to
/// [`let_go`].
pub async fn hold_work(plan: &ClosePlan, saved: &Saved, name: &str) -> Result<(), GitError> {
    if let (Some(commit), Some((repository, ..))) = (&saved.commit, found(plan).await?) {
        ask(
            &repository,
            &["update-ref", "--no-deref", &held_as(name), commit],
        )
        .await?;
    }
    Ok(())
}

pub async fn let_go(plan: &ClosePlan, name: &str) -> Result<(), GitError> {
    if let Some((repository, ..)) = found(plan).await? {
        ask(
            &repository,
            &["update-ref", "--no-deref", "-d", &held_as(name)],
        )
        .await?;
    }
    Ok(())
}

/// Not among the branches people see.
fn held_as(name: &str) -> String {
    format!("refs/paperclip/{name}")
}

async fn save_now(plan: &ClosePlan) -> Result<Saved, GitError> {
    let Some((repository, known, gone)) = found(plan).await? else {
        return Ok(Saved::default());
    };
    let commit = async |tree: &str, parents: &[&str], message: &str| {
        let mut args = vec!["commit-tree", tree];
        for parent in parents {
            args.extend(["-p", parent]);
        }
        args.extend(["-m", message]);
        git(&repository, &args, LOCAL_TIMEOUT, &RESCUER).await
    };
    // Only a new branch: none of somebody else is moved.
    let name = format!("refs/heads/{}", plan.rescue);
    let keep = async |hash: &str| {
        let args = ["update-ref", "--create-reflog", &name, hash, ""];
        ask(&repository, &args).await
    };
    let message = "What was not committed in the worktree";
    if !gone && (known.is_none() || is_half_gone(plan).await?) {
        // What was there is saved; somebody can have put more there since.
        let mut saved = Saved {
            commit: plan.saved.clone(),
            ..Saved::default()
        };
        check_rest(&repository, &plan.folder).await?;
        if let Some(before) = &plan.saved {
            let (new, left_out) = new_in_rest(&repository, &plan.folder, before).await?;
            saved.warnings.extend(left_out);
            if let Some(tree) = new {
                let last = commit(&tree, &[before], message).await?;
                keep(&last).await?;
                saved.rescued = Some(plan.rescue.clone());
                saved.commit = Some(last);
            }
        }
        return Ok(saved);
    }
    let Some(known) = known else {
        return Ok(Saved {
            commit: plan.saved.clone(),
            ..Saved::default()
        });
    };
    if !gone {
        check_own(&repository, &plan.folder).await?;
        if known.unfinished && !has_index(&repository, &plan.folder).await? {
            return Ok(Saved {
                commit: known.head,
                ..Saved::default()
            });
        }
        let inner = not_saved(&plan.folder, None, plan.removing).await?;
        if let Some(first) = inner.unsaved.first() {
            return Err(GitError::Nested(first.clone()));
        }
    }
    if known.locked && !known.unfinished {
        return Err(GitError::Locked);
    }
    let began = began_with(&repository, plan).await?;
    let (now, own, warnings) = snapshot(&repository, &known, gone, began.as_deref()).await?;
    let staged = now.index != own && now.index != now.work;
    let changed = now.work != own || staged || !now.aside.is_empty();
    let mut rescued = None;
    // On no branch, its commits would be forgotten with it.
    let all = if !changed && is_held(&repository, &now.head).await? {
        now.head.clone()
    } else if let Some(before) = saved_before(&repository, plan, &now, &own).await? {
        before
    } else {
        let mut last = now.head.clone();
        if changed {
            let mut parents = vec![now.head.clone()];
            if staged {
                let message = "What was staged in the worktree";
                parents.push(commit(&now.index, &[&now.head], message).await?);
            }
            parents.extend(now.aside.iter().cloned());
            let parents: Vec<&str> = parents.iter().map(String::as_str).collect();
            last = commit(&now.work, &parents, message).await?;
        }
        keep(&last).await?;
        rescued = Some(plan.rescue.clone());
        last
    };
    Ok(Saved {
        rescued,
        before: None,
        commit: Some(all),
        warnings,
        snapshot: Some(now),
    })
}

/// Refuse a folder that is a link, or that holds a repository.
async fn check_rest(repository: &Path, folder: &Path) -> Result<(), GitError> {
    if tokio::fs::canonicalize(folder).await? != folder {
        return Err(GitError::RepositoryElsewhere);
    }
    if is_another(repository, folder).await? {
        return Err(GitError::Nested(".".to_owned()));
    }
    let inner = inner_repositories(folder, None, true).await?;
    if let Some(first) = inner.unsaved.first() {
        return Err(GitError::Nested(first.clone()));
    }
    Ok(())
}

/// Remove what git left of a folder, when all of it is in `saved`.
async fn delete_rest(
    repository: &Path,
    folder: &Path,
    saved: Option<&str>,
) -> Result<(), GitError> {
    if is_gone(folder).await? {
        return Ok(());
    }
    // Not known what belongs there, nothing goes.
    let saved = saved.ok_or(GitError::RepositoryElsewhere)?;
    check_rest(repository, folder).await?;
    if new_in_rest(repository, folder, saved).await?.0.is_some() {
        return Err(GitError::StillUsed);
    }
    tokio::fs::remove_dir_all(folder).await?;
    Ok(())
}

/// Remove the worktree after [`save_work`]. When it is not as it was saved,
/// it stays. `begin` is awaited right before anything goes, and can keep it
/// from that.
pub async fn remove_worktree(
    plan: &ClosePlan,
    saved: &Saved,
    begin: impl Future<Output = Result<(), String>>,
) -> Result<Removed, GitError> {
    let mut removed = Removed::default();
    let Some((repository, ..)) = found(plan).await? else {
        let why = "The repository of this workspace is not there any more.";
        removed.warnings.push(why.to_owned());
        return Ok(removed);
    };
    let turn = turn_of(&repository);
    let _turn = turn.lock().await;
    if let Some((_, known, gone)) = found(plan).await? {
        take_away(&repository, plan, saved, known, gone, begin).await?;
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
    begin: impl Future<Output = Result<(), String>>,
) -> Result<(), GitError> {
    let folder = &plan.folder;
    let commit = saved.commit.as_deref();
    let Some(known) = known else {
        // It began before.
        return delete_rest(repository, folder, commit).await;
    };
    if known.locked && !known.unfinished {
        return Err(GitError::Locked);
    }
    let mut fetched = Vec::new();
    if !gone && is_half_gone(plan).await? {
        delete_rest(repository, folder, commit).await?;
    } else if gone || !known.unfinished || has_index(repository, folder).await? {
        // The same as was saved, a moment before it goes.
        if !gone {
            check_own(repository, folder).await?;
            let inner = not_saved(folder, None, plan.removing).await?;
            if let Some(first) = inner.unsaved.first() {
                return Err(GitError::Nested(first.clone()));
            }
            fetched = inner.fetched;
        }
        let began = began_with(repository, plan).await?;
        let (now, ..) = snapshot(repository, &known, gone, began.as_deref()).await?;
        if saved.snapshot.as_ref() != Some(&now) {
            return Err(GitError::StillUsed);
        }
    }
    begin.await.map_err(GitError::Kept)?;
    if !gone {
        // Before git begins, which can be stopped in the middle of one.
        take_repositories(folder, &fetched).await?;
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
        delete_rest(repository, folder, commit).await?;
    }
    Ok(())
}

/// The commit of a branch, and whether `head` has all of it.
pub async fn branch_against(
    repository: &Path,
    branch: &str,
    head: &str,
) -> Result<(Option<String>, Option<bool>), GitError> {
    let Some(hash) = hash_of(repository, &format!("refs/heads/{branch}")).await? else {
        return Ok((None, None));
    };
    let holds = ["merge-base", "--is-ancestor", &hash, head];
    let holds = maybe(repository, &holds).await?.is_some();
    Ok((Some(hash), Some(holds)))
}

/// Something in the folder that is not in `work`, which has all that was
/// saved, and that would go when git writes one of these trees there.
async fn in_the_way(
    repository: &Path,
    folder: &Path,
    work: &str,
    trees: &[&str],
) -> Result<Option<String>, GitError> {
    let scratch = Scratch::new().await?;
    let index = scratch.0.join("saved");
    let index = index.to_string_lossy();
    let with = [("GIT_INDEX_FILE", &*index)];
    let run = async |args: &[&str]| git(folder, args, LOCAL_TIMEOUT, &with).await;
    run(&["read-tree", work]).await?;
    let names = |said: String| -> Vec<String> {
        let names = said.split('\0').filter(|name| !name.is_empty());
        names.map(str::to_owned).collect()
    };
    // What git knows and was not saved, as one that is to be added, but was
    // not: git forgets it with the index.
    let held: HashSet<String> = names(run(&["ls-files", "-z"]).await?).into_iter().collect();
    let mut asked = names(ask(folder, &["ls-files", "-z"]).await?);
    asked.retain(|name| !held.contains(name));
    // And where files come that are not there now.
    for tree in trees {
        let args = [
            "diff-tree",
            "-r",
            "-z",
            "--name-only",
            "--no-renames",
            "--diff-filter=D",
            tree,
            work,
        ];
        asked.extend(names(ask(repository, &args).await?));
    }
    // What is in that place, below it, or instead of a folder above it.
    let mut places = std::collections::BTreeSet::new();
    for name in asked {
        if name.contains(char::REPLACEMENT_CHARACTER) {
            // Not to be asked about by this name.
            return Ok(Some(name));
        }
        let above = Path::new(&name).ancestors().skip(1);
        for above in above.filter(|above| !above.as_os_str().is_empty()) {
            let found = tokio::fs::symlink_metadata(folder.join(above)).await;
            if found.is_ok_and(|found| !found.is_dir()) {
                places.insert(above.to_string_lossy().into_owned());
            }
        }
        places.insert(name);
    }
    let places: Vec<&str> = places.iter().map(String::as_str).collect();
    for some in places.chunks(NAMES_AT_ONCE) {
        let args = ["--literal-pathspecs", "ls-files", "--others", "-z", "--"];
        let found = names(run(&[&args[..], some].concat()).await?);
        if let Some(first) = found.into_iter().next() {
            return Ok(Some(first));
        }
    }
    Ok(None)
}

/// Put the worktree on another branch after [`save_work`], without what was
/// not committed. Nothing changes when it is not as it was saved, or when a
/// file git ignores is in the way. Else those stay.
pub async fn back_to_branch(plan: &ClosePlan, saved: &Saved, branch: &str) -> Result<(), GitError> {
    let folder = &plan.folder;
    let Some((repository, Some(known), false)) = found(plan).await? else {
        return Err(GitError::RepositoryElsewhere);
    };
    let turn = turn_of(&repository);
    let _turn = turn.lock().await;
    let full = format!("refs/heads/{branch}");
    let all = worktrees(&repository).await?;
    if let Some(used) = all.iter().find(|one| one.on.as_ref() == Some(&full)) {
        return Err(GitError::BranchInUse {
            branch: branch.to_owned(),
            folder: used.folder.clone(),
        });
    }
    if hash_of(&repository, &full).await?.is_none() {
        return Err(GitError::Failed(format!("there is no branch \"{branch}\"")));
    }
    check_own(&repository, folder).await?;
    let inner = not_saved(folder, None, false).await?;
    if let Some(first) = inner.unsaved.first() {
        return Err(GitError::Nested(first.clone()));
    }
    let (now, ..) = snapshot(&repository, &known, false, None).await?;
    if saved.snapshot.as_ref() != Some(&now) {
        return Err(GitError::StillUsed);
    }
    // What goes is what is saved: by the rules for ignored files as they are
    // now, so before those of the commit are there again.
    let new = ["ls-files", "--others", "--exclude-standard", "-z"];
    let new = ask(folder, &new).await?;
    let held = [
        "ls-tree",
        "-r",
        "--name-only",
        "-z",
        "--full-tree",
        &now.work,
    ];
    let held = ask(&repository, &held).await?;
    let held: HashSet<&str> = held.split('\0').collect();
    let mut new = new.split('\0').filter(|name| !name.is_empty());
    if new.any(|name| !held.contains(name)) {
        return Err(GitError::StillUsed);
    }
    let trees = [now.head.as_str(), full.as_str()];
    if let Some(first) = in_the_way(&repository, folder, &now.work, &trees).await? {
        return Err(GitError::InTheWay(first));
    }
    ask(folder, &["clean", "--quiet", "--force", "-d"]).await?;
    ask(folder, &["reset", "--quiet", "--hard", "HEAD"]).await?;
    let args = ["checkout", "--quiet", "--no-guess", "--no-overwrite-ignore"];
    ask(folder, &[&args[..], &[branch, "--"]].concat()).await?;
    let on = maybe(folder, &["symbolic-ref", "--quiet", "HEAD"]).await?;
    if on != Some(full) {
        return Err(GitError::Failed(format!(
            "it is not on \"{branch}\" after that"
        )));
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
        let removed = remove_worktree(plan, &saved, async { Ok(()) }).await?;
        Ok((saved.rescued, removed))
    }

    async fn state(home: &Home, made: &Worktree) -> Option<WorktreeState> {
        let project = home.0.join("near");
        let found = look_at(&project, &made.folder, Some(&made.base)).await;
        found.unwrap()
    }

    #[tokio::test]
    async fn work_on_a_wrong_branch_is_saved_and_the_right_one_is_back() {
        let home = Home::new();
        let one = made(&home, "one").await;
        let at = one.folder.to_string_lossy().into_owned();
        let here = |name: &str| one.folder.join(name);
        std::fs::write(here(".gitignore"), "secret\n").unwrap();
        std::fs::write(here("kept"), "one").unwrap();
        home.git(&at, &["add", "."]);
        home.git(&at, &["commit", "-q", "-m", "rules"]);
        let first = home.git(&at, &["rev-parse", "HEAD"]);
        home.git(&at, &["checkout", "-q", "-b", "other"]);
        home.commit(&at, "elsewhere");
        let head = home.git(&at, &["rev-parse", "HEAD"]);
        let repository = &one.repository;
        let against = branch_against(repository, "one", &head).await.unwrap();
        assert_eq!(against, (Some(first.clone()), Some(true)));
        let against = branch_against(repository, "other", &first).await.unwrap();
        assert_eq!(against.1, Some(false));
        let against = branch_against(repository, "none", &head).await.unwrap();
        assert_eq!(against, (None, None));

        // Hidden by rules nobody committed: neither saved nor taken away.
        std::fs::write(here(".gitignore"), "secret\nhidden\n").unwrap();
        for name in ["secret", "hidden", "new"] {
            std::fs::write(here(name), name).unwrap();
        }
        std::fs::write(here("kept"), "two").unwrap();
        std::fs::write(here("staged"), "staged").unwrap();
        home.git(&at, &["add", "staged"]);
        let plan = plan(&home, &one);
        let saved = save_work(&plan).await.unwrap();
        // Not when more was done since.
        std::fs::write(here("late"), "late").unwrap();
        let refused = back_to_branch(&plan, &saved, "one").await;
        assert!(matches!(refused, Err(GitError::StillUsed)), "{refused:?}");
        assert!(here("new").exists());
        std::fs::remove_file(here("late")).unwrap();
        // Nor to one that is checked out elsewhere, or not there.
        for branch in ["main", "none"] {
            assert!(back_to_branch(&plan, &saved, branch).await.is_err());
            assert!(here("new").exists());
        }
        back_to_branch(&plan, &saved, "one").await.unwrap();
        assert_eq!(home.git(&at, &["symbolic-ref", "--short", "HEAD"]), "one");
        assert_eq!(home.git(&at, &["rev-parse", "HEAD"]), first);
        assert_eq!(std::fs::read_to_string(here("kept")).unwrap(), "one");
        assert!(!here("new").exists() && !here("staged").exists());
        assert!(here("secret").exists() && here("hidden").exists());
        let rescue = saved.rescued.unwrap();
        for (name, text) in [("kept", "two"), ("new", "new"), ("staged", "staged")] {
            assert_eq!(home.git(&at, &["show", &format!("{rescue}:{name}")]), text);
        }

        // An ignored file is not written over.
        home.git(&at, &["checkout", "-q", "-b", "tracks"]);
        home.git(&at, &["add", "--force", "secret"]);
        home.git(&at, &["commit", "-q", "-m", "tracked"]);
        home.git(&at, &["checkout", "-q", "one"]);
        std::fs::write(here("secret"), "mine").unwrap();
        std::fs::write(here("more"), "more").unwrap();
        let plan = ClosePlan {
            rescue: "paperclip/rescue/one/later".to_owned(),
            ..plan
        };
        let saved = save_work(&plan).await.unwrap();
        let refused = back_to_branch(&plan, &saved, "tracks").await;
        assert!(matches!(&refused, Err(GitError::InTheWay(name)) if name == "secret"));
        assert_eq!(std::fs::read_to_string(here("secret")).unwrap(), "mine");
        assert!(here("more").exists());
    }

    #[tokio::test]
    async fn what_git_ignores_now_and_once_knew_is_not_written_over() {
        // Each on a branch of its own that has `.env`, `data` and `a/b`.
        type Change = fn(&Path);
        let cases: [(&str, &str, Change); 4] = [
            (".env", ".env", |at| {
                std::fs::write(at.join(".env"), "real").unwrap();
            }),
            ("data", "data/x", |at| {
                std::fs::remove_file(at.join("data")).unwrap();
                std::fs::create_dir(at.join("data")).unwrap();
                std::fs::write(at.join("data/x"), "real").unwrap();
            }),
            ("a/b", "a", |at| {
                std::fs::remove_dir_all(at.join("a")).unwrap();
                std::fs::write(at.join("a"), "real").unwrap();
            }),
            ("", "secret", |at| {
                std::fs::write(at.join("secret"), "real").unwrap();
            }),
        ];
        let home = Home::new();
        for (turn, (untracked, in_the_way, change)) in cases.into_iter().enumerate() {
            let one = made(&home, &format!("one-{turn}")).await;
            let at = one.folder.to_string_lossy().into_owned();
            for name in [".env", "data", "a/b"] {
                let path = one.folder.join(name);
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                std::fs::write(path, "committed").unwrap();
            }
            home.git(&at, &["add", "."]);
            home.git(&at, &["commit", "-q", "-m", "all"]);
            home.git(&at, &["checkout", "-q", "-b", &format!("other-{turn}")]);
            if !untracked.is_empty() {
                home.git(&at, &["rm", "-q", "--cached", untracked]);
            }
            std::fs::write(one.folder.join(".gitignore"), format!("/{in_the_way}\n")).unwrap();
            change(&one.folder);
            if untracked.is_empty() {
                home.git(&at, &["add", "--force", "--intent-to-add", in_the_way]);
            }
            let plan = ClosePlan {
                rescue: format!("rescue-{turn}"),
                ..plan(&home, &one)
            };
            let saved = save_work(&plan).await.unwrap();
            let refused = back_to_branch(&plan, &saved, &one.branch).await;
            let named = matches!(&refused, Err(GitError::InTheWay(name)) if name == in_the_way);
            assert!(named, "{in_the_way} {refused:?}");
            let left = std::fs::read_to_string(one.folder.join(in_the_way)).unwrap();
            assert_eq!(left, "real");
            assert!(one.folder.join(".gitignore").exists());
        }
    }

    #[tokio::test]
    async fn what_took_the_place_of_a_file_is_saved_or_stays() {
        // Each on a branch that still has `data` and `a/b`. What git ignores,
        // what is in the way of going back, and what is saved else.
        type Change = fn(&Path);
        let cases: [(&str, Option<&str>, &str, Change); 6] = [
            ("*.log", Some("data/x.log"), "", |at| {
                std::fs::remove_file(at.join("data")).unwrap();
                std::fs::create_dir(at.join("data")).unwrap();
                std::fs::write(at.join("data/x.log"), "real").unwrap();
            }),
            ("/a", Some("a"), "", |at| {
                std::fs::create_dir(at.join("near")).unwrap();
                std::fs::write(at.join("near/b"), "real").unwrap();
                std::fs::remove_dir_all(at.join("a")).unwrap();
                std::os::unix::fs::symlink("near", at.join("a")).unwrap();
            }),
            ("*.log", None, "a", |at| {
                std::fs::remove_dir_all(at.join("a")).unwrap();
                std::fs::write(at.join("a"), "real").unwrap();
            }),
            ("*.log", None, "data/x", |at| {
                std::fs::remove_file(at.join("data")).unwrap();
                std::fs::create_dir(at.join("data")).unwrap();
                std::fs::write(at.join("data/x"), "real").unwrap();
            }),
            ("*.log", None, "a", |at| {
                std::fs::create_dir(at.join("near")).unwrap();
                std::fs::write(at.join("near/b"), "real").unwrap();
                std::fs::remove_dir_all(at.join("a")).unwrap();
                std::os::unix::fs::symlink("near", at.join("a")).unwrap();
            }),
            ("*.log", None, ".gitignore", |at| {
                std::fs::remove_file(at.join("data")).unwrap();
                std::fs::create_dir(at.join("data")).unwrap();
            }),
        ];
        let home = Home::new();
        for (turn, (rule, in_the_way, new, change)) in cases.into_iter().enumerate() {
            let one = made(&home, &format!("one-{turn}")).await;
            let at = one.folder.to_string_lossy().into_owned();
            std::fs::create_dir(one.folder.join("a")).unwrap();
            for name in ["data", "a/b"] {
                std::fs::write(one.folder.join(name), "committed").unwrap();
            }
            home.git(&at, &["add", "."]);
            home.git(&at, &["commit", "-q", "-m", "all"]);
            home.git(&at, &["checkout", "-q", "-b", &format!("other-{turn}")]);
            std::fs::write(one.folder.join(".gitignore"), format!("{rule}\n")).unwrap();
            change(&one.folder);
            let plan = ClosePlan {
                rescue: format!("rescue-{turn}"),
                ..plan(&home, &one)
            };
            let saved = save_work(&plan).await.unwrap();
            let rescue = saved.rescued.clone().unwrap();
            let kept = home.git(&at, &["ls-tree", "-r", "--name-only", &rescue]);
            let kept: Vec<&str> = kept.lines().collect();
            // It does not claim to have what is not there any more.
            assert!(
                !(kept.contains(&"data") && kept.contains(&"a/b")),
                "{kept:?}"
            );
            let back = back_to_branch(&plan, &saved, &one.branch).await;
            if let Some(in_the_way) = in_the_way {
                let named = matches!(&back, Err(GitError::InTheWay(name)) if name == in_the_way);
                assert!(named, "{turn} {back:?}");
                assert!(one.folder.join(in_the_way).symlink_metadata().is_ok());
                assert!(!kept.contains(&in_the_way), "{kept:?}");
                continue;
            }
            assert!(back.is_ok(), "{turn} {back:?}");
            assert!(kept.contains(&new), "{turn} {kept:?}");
            for name in ["data", "a/b"] {
                let text = std::fs::read_to_string(one.folder.join(name)).unwrap();
                assert_eq!(text, "committed", "{turn}");
            }
        }
    }

    #[tokio::test]
    async fn what_was_being_merged_is_saved_as_well() {
        let home = Home::new();
        let one = made(&home, "one").await;
        let at = one.folder.to_string_lossy().into_owned();
        home.git(&at, &["checkout", "-q", "-b", "gone"]);
        let theirs = home.commit(&at, "theirs");
        home.git(&at, &["checkout", "-q", "one"]);
        home.git(&at, &["merge", "-q", "--no-commit", "--no-ff", "gone"]);
        home.git(&at, &["branch", "-q", "-D", "gone"]);
        let saved = save_work(&plan(&home, &one)).await.unwrap();
        let rescue = saved.rescued.unwrap();
        let holds = ["merge-base", "--is-ancestor", &theirs, &rescue];
        home.git(&at, &holds);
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
    async fn what_was_fetched_beside_it_goes_when_nothing_is_only_there() {
        use crate::git_repositories::{RepositoryPlan, have};
        let home = Home::new();
        let one = made(&home, "one").await;
        let mut wanted = RepositoryPlan {
            root: one.folder.clone(),
            name: "other".to_owned(),
            address: format!("file://{}", home.0.join("far").display()),
            reference: None,
            request: "asked".to_owned(),
            known: false,
            login: None,
        };
        have(&wanted, "file").await.unwrap();
        let inner = one.folder.join(".paperclip-repositories/other");
        let state_now = state(&home, &one).await.unwrap();
        assert!(state_now.nested.is_empty(), "{state_now:?}");
        assert_eq!((state_now.changed, state_now.unknown), (0, 0));
        std::fs::write(inner.join("mine"), "mine").unwrap();
        let state_now = state(&home, &one).await.unwrap();
        assert_eq!(state_now.nested, [".paperclip-repositories/other"]);
        let why = close(&plan(&home, &one)).await.unwrap_err();
        assert!(matches!(why, GitError::Nested(_)), "{why}");
        assert!(inner.join("mine").exists());
        std::fs::remove_file(inner.join("mine")).unwrap();
        // Another one in it was not fetched for the task.
        home.git(inner.to_str().unwrap(), &["init", "-q", "deeper"]);
        let why = close(&plan(&home, &one)).await.unwrap_err();
        assert!(matches!(why, GitError::Nested(_)), "{why}");
        std::fs::remove_dir_all(inner.join("deeper")).unwrap();
        wanted.known = true;
        have(&wanted, "file").await.unwrap();
        // The removal was stopped when a part of one was gone.
        let left = one
            .folder
            .join(".paperclip-repositories/.paperclip-gone-before");
        home.git(".", &["clone", "-q", "far", left.to_str().unwrap()]);
        std::fs::remove_file(left.join("file")).unwrap();
        let why = close(&plan(&home, &one)).await.unwrap_err();
        assert!(matches!(why, GitError::Nested(_)), "{why}");
        let mut again = plan(&home, &one);
        again.removing = true;
        let (rescued, _) = close(&again).await.unwrap();
        assert_eq!(rescued, None);
        assert!(!one.folder.exists());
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

        // Nor what lies in the place of a submodule that is not there.
        let head = home.git(folder, &["rev-parse", "HEAD"]);
        let link = format!("160000,{head},sub");
        home.git(folder, &["update-index", "--add", "--cacheinfo", &link]);
        home.git(folder, &["commit", "-q", "-m", "submodule"]);
        std::fs::create_dir(one.folder.join("sub")).unwrap();
        assert!(state(&home, &one).await.unwrap().nested.is_empty());
        std::fs::write(one.folder.join("sub/mine"), "mine").unwrap();
        assert_eq!(state(&home, &one).await.unwrap().nested, ["sub"]);
        let why = close(&plan(&home, &one)).await.unwrap_err();
        assert!(matches!(why, GitError::Nested(_)), "{why}");
        std::fs::remove_file(one.folder.join("sub/mine")).unwrap();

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
        std::fs::write(home.0.join("near/out/.gitignore"), "secret\n").unwrap();
        home.git("near", &["add", "."]);
        home.git("near", &["commit", "-qm", "folders"]);
        let mut wanted = home.plan("one", None);
        // Not `main`: that is the one of the remote, without the folders.
        wanted.base = Some(home.git("near", &["rev-parse", "HEAD"]));
        let one = make_worktree(&wanted).await.unwrap();
        let folder = one.folder.to_str().unwrap();
        home.git(folder, &["sparse-checkout", "set", "--cone", "in"]);
        assert!(!one.folder.join("out").exists());
        std::fs::create_dir(one.folder.join("out")).unwrap();
        std::fs::write(one.folder.join("out/file"), "changed").unwrap();
        // Hidden by rules that are not there either.
        std::fs::write(one.folder.join("out/secret"), "hidden").unwrap();
        let (rescued, _) = close(&plan(&home, &one)).await.unwrap();
        let rescue = rescued.unwrap();
        let names = home.git("near", &["ls-tree", "-r", "--name-only", &rescue]);
        assert!(!names.contains("secret"), "{names}");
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
        plan.saved.clone_from(&saved.commit);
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
                std::fs::write(one.folder.join("new"), "new").unwrap();
            }
            assert_eq!(notes.exists(), !forgotten);
            let (rescued, _) = close(&plan).await.unwrap();
            assert_eq!(rescued, None);
            assert!(!one.folder.exists());
        }
        // What somebody put there since is saved as well, and a repository
        // stays.
        std::fs::create_dir(&one.folder).unwrap();
        std::fs::write(one.folder.join("later"), "later").unwrap();
        plan.rescue = "paperclip/rescue/one/later".to_owned();
        let (rescued, _) = close(&plan).await.unwrap();
        let named = format!("{}:later", rescued.unwrap());
        assert_eq!(home.git("near", &["show", &named]), "later");
        assert!(!one.folder.exists());
        home.git("near", &["init", "-q", one.folder.to_str().unwrap()]);
        let why = close(&plan).await.unwrap_err();
        assert!(matches!(why, GitError::Nested(_)), "{why}");
        assert!(one.folder.exists());
        std::fs::remove_dir_all(&one.folder).unwrap();
        // Only when it began.
        std::fs::create_dir(&one.folder).unwrap();
        plan.removing = false;
        let why = close(&plan).await.unwrap_err();
        assert!(matches!(why, GitError::RepositoryElsewhere), "{why}");
    }

    /// What people were told is not saved does not get on a branch because
    /// the file that says so went first.
    #[tokio::test]
    async fn ignored_files_stay_ignored_when_a_removal_stopped() {
        let home = Home::new();
        let one = made(&home, "one").await;
        let folder = one.folder.to_str().unwrap();
        std::fs::create_dir(one.folder.join("in")).unwrap();
        std::fs::write(one.folder.join("in/.gitignore"), "built\n").unwrap();
        std::fs::write(one.folder.join(".gitignore"), "none\n").unwrap();
        home.git(folder, &["add", "."]);
        home.git(folder, &["commit", "-qm", "rules"]);
        // This one is not committed.
        std::fs::write(one.folder.join(".gitignore"), ".env\n").unwrap();
        for name in [".env", "in/built"] {
            std::fs::write(one.folder.join(name), "hidden").unwrap();
        }
        let mut plan = plan(&home, &one);
        let saved = save_work(&plan).await.unwrap();
        plan.saved = saved.commit;
        plan.removing = true;
        plan.rescue = "paperclip/rescue/one/later".to_owned();
        for name in [".gitignore", "in/.gitignore"] {
            std::fs::remove_file(one.folder.join(name)).unwrap();
        }
        let saved = save_work(&plan).await.unwrap();
        assert_eq!(saved.rescued, None);
        let told = saved.warnings.concat();
        assert!(told.contains(".env") && told.contains("in/built"), "{told}");
        // Somebody works on: what git tracks by now is saved, whatever the
        // rules said.
        std::fs::write(one.folder.join("in/built"), "tracked").unwrap();
        home.git(folder, &["add", "-f", "in/built"]);
        home.git(folder, &["commit", "-qm", "built"]);
        std::fs::write(one.folder.join("in/built"), "changed").unwrap();
        let saved = save_work(&plan).await.unwrap();
        let rescue = saved.rescued.unwrap();
        let named = format!("{rescue}:in/built");
        assert_eq!(home.git("near", &["show", &named]), "changed");
        let names = home.git("near", &["ls-tree", "-r", "--name-only", &rescue]);
        assert!(!names.contains(".env"), "{names}");
        plan.saved = saved.commit;
        plan.rescue = "paperclip/rescue/one/last".to_owned();
        // Also when git does not work in it any more. What is new is saved.
        std::fs::remove_file(one.folder.join(".git")).unwrap();
        assert_eq!(save_work(&plan).await.unwrap().rescued, None);
        std::fs::write(one.folder.join("later"), "later").unwrap();
        let (rescued, _) = close(&plan).await.unwrap();
        let rescue = rescued.unwrap();
        let names = home.git("near", &["ls-tree", "-r", "--name-only", &rescue]);
        assert!(names.contains("later"), "{names}");
        assert!(!names.contains(".env"), "{names}");
        assert!(!one.folder.exists());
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

    /// It is not saved as being removed before that is so.
    #[tokio::test]
    async fn what_changed_since_keeps_it() {
        let home = Home::new();
        let one = made(&home, "one").await;
        let folder = one.folder.to_str().unwrap();
        let mut plan = plan(&home, &one);
        std::fs::write(one.folder.join("new"), "new").unwrap();
        let saved = save_work(&plan).await.unwrap();
        std::fs::write(one.folder.join("new"), "newer").unwrap();
        // Not that something begins to go, either.
        let begin = async { Err("asked".to_owned()) };
        let why = remove_worktree(&plan, &saved, begin).await.unwrap_err();
        assert!(matches!(why, GitError::StillUsed), "{why}");
        // Nor when that cannot be noted.
        let saved = Saved {
            snapshot: save_work(&ClosePlan {
                rescue: "paperclip/rescue/one/2".to_owned(),
                ..plan.clone()
            })
            .await
            .unwrap()
            .snapshot,
            ..saved
        };
        let begin = async { Err("no".to_owned()) };
        let why = remove_worktree(&plan, &saved, begin).await.unwrap_err();
        assert!(matches!(why, GitError::Kept(_)), "{why}");
        assert!(one.folder.join("new").exists());

        // What is staged counts also when removing it began.
        plan.saved.clone_from(&saved.commit);
        plan.removing = true;
        plan.rescue = "paperclip/rescue/one/3".to_owned();
        std::fs::write(one.folder.join("new"), "new").unwrap();
        std::fs::write(one.folder.join("staged"), "staged").unwrap();
        home.git(folder, &["add", "staged"]);
        std::fs::remove_file(one.folder.join("staged")).unwrap();
        let rescued = save_work(&plan).await.unwrap().rescued.unwrap();
        let named = format!("{rescued}^2:staged");
        assert_eq!(home.git("near", &["show", &named]), "staged");
    }

    #[tokio::test]
    async fn commits_a_command_took_away_are_kept() {
        let home = Home::new();
        let one = made(&home, "one").await;
        let folder = one.folder.to_str().unwrap();
        let mine = home.commit(folder, "mine");
        let mut plan = plan(&home, &one);
        let saved = save_work(&plan).await.unwrap();
        assert_eq!(
            (&saved.rescued, &saved.commit),
            (&None, &Some(mine.clone()))
        );
        hold_work(&plan, &saved, "closing/1").await.unwrap();
        home.git(folder, &["reset", "-q", "--hard", "main"]);
        let held = home.git("near", &["rev-parse", "refs/paperclip/closing/1"]);
        assert_eq!(held, mine);
        plan.saved = saved.commit;
        let saved = save_work(&plan).await.unwrap();
        let begin = async { Ok(()) };
        let removed = remove_worktree(&plan, &saved, begin).await.unwrap();
        assert!(removed.branch_deleted);
        let_go(&plan, "closing/1").await.unwrap();
        let refs = home.git("near", &["for-each-ref", "refs/paperclip"]);
        assert_eq!(refs, "");
        let kept = saved.before.unwrap();
        assert_eq!(home.git("near", &["rev-parse", &kept]), mine);
    }

    #[tokio::test]
    async fn an_index_in_parts_is_read_without_its_folder() {
        let home = Home::new();
        let one = made(&home, "one").await;
        let folder = one.folder.to_str().unwrap();
        home.git(folder, &["update-index", "--split-index"]);
        std::fs::write(one.folder.join("new"), "staged").unwrap();
        home.git(folder, &["add", "new"]);
        std::fs::remove_dir_all(&one.folder).unwrap();
        let (rescued, _) = close(&plan(&home, &one)).await.unwrap();
        let named = format!("{}:new", rescued.unwrap());
        assert_eq!(home.git("near", &["show", &named]), "staged");
    }
}
