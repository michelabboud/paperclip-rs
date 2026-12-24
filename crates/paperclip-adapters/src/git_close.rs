//! What a worktree holds, and taking it away without losing any of it
//! (W2-40 E3; TS `inspectGitCloseReadiness` and
//! `cleanupExecutionWorkspaceArtifacts`).

use std::path::{Path, PathBuf};

use crate::git_worktree::{
    GitError, LOCAL_TIMEOUT, ask, git, hash_of, maybe, repository_of, store_of, top_of, turn_of,
    worktrees,
};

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
}

/// Which worktree is to go.
#[derive(Debug, Clone)]
pub struct ClosePlan {
    /// The folder of the project, which says what the repository is.
    pub project: PathBuf,
    pub folder: PathBuf,
    /// Deleted with it when the base holds all of it. Only for one that was
    /// made with the worktree.
    pub branch: Option<String>,
    pub base: Option<String>,
    /// The branch for what was not committed.
    pub rescue: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Closed {
    /// The branch that now has what was not committed.
    pub rescued: Option<String>,
    pub branch_deleted: bool,
    pub warnings: Vec<String>,
}

/// The repository of a worktree, by the folder of its project: what the
/// worktree says itself can be changed by whoever works in it.
async fn repository_for(project: &Path, folder: &Path) -> Result<PathBuf, GitError> {
    let repository = repository_of(project).await?;
    let known = worktrees(&repository).await?;
    let listed = known.iter().skip(1).any(|one| one.folder == folder);
    if !listed
        || top_of(folder).await?.as_deref() != Some(folder)
        || store_of(folder).await? != store_of(&repository).await?
    {
        return Err(GitError::RepositoryElsewhere);
    }
    Ok(repository)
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
    let repository = repository_for(project, folder).await?;
    let status = [
        "--no-optional-locks",
        "status",
        "--porcelain=v1",
        "--untracked-files=all",
        "--ignore-submodules=none",
        "-z",
    ];
    let status = ask(folder, &status).await?;
    let mut state = WorktreeState {
        repository,
        head: hash_of(folder, "HEAD").await?.unwrap_or_default(),
        nested: nested(folder).await?,
        ..WorktreeState::default()
    };
    let mut entries = status.split('\0').filter(|entry| !entry.is_empty());
    while let Some(entry) = entries.next() {
        if entry.starts_with("??") {
            state.unknown += 1;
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
    let found = tokio::task::spawn_blocking(move || {
        let mut found = Vec::new();
        let mut left = vec![folder.clone()];
        while let Some(at) = left.pop() {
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

/// Everything in the worktree that git does not ignore, as a tree. The index
/// of the worktree stays as it is.
async fn tree_of(folder: &Path, index: &Path) -> Result<String, GitError> {
    let index = index.to_string_lossy();
    let with = [("GIT_INDEX_FILE", &*index)];
    for args in [&["read-tree", "HEAD"][..], &["add", "--all", "--", "."]] {
        git(folder, args, LOCAL_TIMEOUT, &with).await?;
    }
    git(folder, &["write-tree"], LOCAL_TIMEOUT, &with).await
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

/// Save what is not on any branch, then remove the worktree. When the first
/// fails, or files change meanwhile, it stays as it is.
pub async fn close_worktree(plan: &ClosePlan) -> Result<Closed, GitError> {
    let mut closed = Closed::default();
    let repository = repository_of(&plan.project).await?;
    let turn = turn_of(&repository);
    let _turn = turn.lock().await;
    if is_gone(&plan.folder).await? {
        // Somebody removed it by hand; git is to forget it as well.
        ask(&repository, &["worktree", "prune"]).await?;
    } else {
        repository_for(&plan.project, &plan.folder).await?;
        closed.rescued = rescue_and_remove(&repository, plan).await?;
    }
    if let Some(branch) = &plan.branch {
        match delete_merged(&repository, branch, plan.base.as_deref()).await {
            Ok(None) => closed.branch_deleted = true,
            Ok(Some(why)) => closed
                .warnings
                .push(format!("Branch \"{branch}\" stays: {why}")),
            Err(err) => closed
                .warnings
                .push(format!("Branch \"{branch}\" stays: {err}")),
        }
    }
    Ok(closed)
}

async fn rescue_and_remove(
    repository: &Path,
    plan: &ClosePlan,
) -> Result<Option<String>, GitError> {
    let folder = &plan.folder;
    let nested = nested(folder).await?;
    if let Some(first) = nested.first() {
        return Err(GitError::Nested(first.clone()));
    }
    let head = hash_of(folder, "HEAD").await?;
    let head = head.ok_or_else(|| GitError::Failed("the worktree has no commit".to_owned()))?;
    let scratch = Scratch::new().await?;
    let index = scratch.0.join("index");
    let tree = tree_of(folder, &index).await?;
    let own = ask(folder, &["rev-parse", "HEAD^{tree}"]).await?;
    // On no branch, its commits would be forgotten with it.
    let held = [
        "for-each-ref",
        "--count=1",
        "--format=%(refname)",
        "--contains",
        &head,
        "refs/heads",
        "refs/remotes",
        "refs/tags",
    ];
    let held = !ask(repository, &held).await?.is_empty();
    let mut rescued = None;
    if tree != own || !held {
        let mut last = head.clone();
        if tree != own {
            let message = "Saved when the worktree was closed";
            let args = ["commit-tree", &tree, "-p", &head, "-m", message];
            last = git(folder, &args, LOCAL_TIMEOUT, &RESCUER).await?;
        }
        let name = format!("refs/heads/{}", plan.rescue);
        // Only a new one: no branch of somebody else is moved.
        let args = ["update-ref", "--create-reflog", &name, &last, ""];
        ask(repository, &args).await?;
        rescued = Some(plan.rescue.clone());
    }
    let again = scratch.0.join("again");
    if tree_of(folder, &again).await? != tree || hash_of(folder, "HEAD").await? != Some(head) {
        return Err(GitError::StillUsed);
    }
    let place = folder.to_string_lossy();
    // All there is to save is saved, and that is what it would ask about.
    let args = ["worktree", "remove", "--force", "--end-of-options", &place];
    ask(repository, &args).await?;
    Ok(rescued)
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
    ask(repository, &["update-ref", "-d", &full, &hash]).await?;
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
        }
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
        let closed = close_worktree(&plan(&home, &one)).await.unwrap();
        assert!(closed.branch_deleted && closed.rescued.is_none());
        assert!(!one.folder.exists());
        assert_eq!(home.git("near", &["branch", "--list", "one"]), "");
        assert_eq!(state(&home, &one).await, None);
        // Once more does no harm.
        let again = close_worktree(&plan(&home, &one)).await.unwrap();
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

        let closed = close_worktree(&plan(&home, &one)).await.unwrap();
        assert!(!one.folder.exists());
        // It holds a commit that is nowhere else.
        assert!(!closed.branch_deleted);
        assert_eq!(closed.warnings.len(), 1);
        let rescue = closed.rescued.unwrap();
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
        let closed = close_worktree(&plan(&home, &one)).await.unwrap();
        assert!(closed.branch_deleted);
        let rescue = closed.rescued.unwrap();
        assert_eq!(home.git("near", &["rev-parse", &rescue]), last);
    }

    #[tokio::test]
    async fn what_cannot_be_saved_stays() {
        let home = Home::new();
        let one = made(&home, "one").await;
        let folder = one.folder.to_str().unwrap();
        home.git(folder, &["init", "-q", "inner"]);
        assert_eq!(state(&home, &one).await.unwrap().nested, ["inner"]);
        let why = close_worktree(&plan(&home, &one)).await.unwrap_err();
        assert!(matches!(why, GitError::Nested(_)), "{why}");
        std::fs::remove_dir_all(one.folder.join("inner")).unwrap();

        // A branch of that name is there already.
        std::fs::write(one.folder.join("new"), "new").unwrap();
        home.git("near", &["branch", "paperclip/rescue/one/now"]);
        let why = close_worktree(&plan(&home, &one)).await.unwrap_err();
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
            let why = close_worktree(&plan).await.unwrap_err();
            assert!(matches!(why, GitError::RepositoryElsewhere), "{folder}");
        }
        // Nor one that says it belongs to another repository.
        let other = home.0.join("far/.git");
        std::fs::write(
            one.folder.join(".git"),
            format!("gitdir: {}\n", other.display()),
        )
        .unwrap();
        let why = close_worktree(&plan(&home, &one)).await.unwrap_err();
        assert!(matches!(why, GitError::RepositoryElsewhere), "{why}");
        assert!(one.folder.join("file").exists());
    }
}
