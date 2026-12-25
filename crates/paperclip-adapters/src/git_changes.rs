//! Which files of a folder were changed since the last commit (W2-10; TS
//! `listChangedWorkspaceFiles`).

use std::path::Path;
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use tokio::sync::Semaphore;

use crate::git_worktree::{GitError, git, git_up_to};

/// Somebody waits for it in front of a page.
const TIMEOUT: Duration = Duration::from_secs(30);
const AT_ONCE: usize = 2;
/// Of the names of changed files.
const MOST_BYTES: u64 = 1024 * 1024;

/// The changed and new files below `folder`, from there. It may be a part of
/// a repository.
pub async fn changed_files(folder: &Path) -> Result<Vec<String>, GitError> {
    static TURNS: LazyLock<Arc<Semaphore>> = LazyLock::new(|| Arc::new(Semaphore::new(AT_ONCE)));
    let turn = tokio::time::timeout(TIMEOUT, TURNS.acquire()).await;
    let turn = turn.map_err(|_| GitError::Timeout)?;
    let _turn = turn.map_err(std::io::Error::other)?;
    let above = git(folder, &["rev-parse", "--show-prefix"], TIMEOUT, &[]).await?;
    let status = [
        "--no-optional-locks",
        "status",
        "--porcelain=v1",
        "--untracked-files=all",
        // One would be looked at by its own settings, which may name a program.
        "--ignore-submodules=all",
        "-z",
        "--",
        ".",
    ];
    let status = git_up_to(MOST_BYTES, folder, &status, TIMEOUT, &[]).await?;
    Ok(files_in(&status, above.trim_end_matches('\n')))
}

fn files_in(status: &str, above: &str) -> Vec<String> {
    let mut files = Vec::new();
    let mut entries = status.split('\0').filter(|entry| !entry.is_empty());
    while let Some(entry) = entries.next() {
        // The name it had before comes as an entry of its own.
        if entry.get(..2).is_some_and(|kind| kind.contains(['R', 'C'])) {
            entries.next();
        }
        let file = entry.get(3..).and_then(|file| file.strip_prefix(above));
        files.extend(file.map(str::to_owned));
    }
    files
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::git_worktree::tests::Home;

    #[test]
    fn renamed_files_have_one_entry() {
        let status = "R  a/new\0a/old\0?? a/b c\0 M a/d\0 M other\0";
        assert_eq!(files_in(status, "a/"), ["new", "b c", "d"]);
        assert_eq!(files_in("", ""), Vec::<String>::new());
    }

    #[tokio::test]
    async fn changes_are_named_from_the_folder() {
        let home = Home::new();
        let near = home.0.join("near");
        std::fs::create_dir_all(near.join("sub/deep")).unwrap();
        std::fs::write(near.join("sub/deep/ü new"), "1").unwrap();
        std::fs::write(near.join("file"), "changed").unwrap();
        let mut all = changed_files(&near).await.unwrap();
        all.sort();
        assert_eq!(all, ["file", "sub/deep/ü new"]);
        let sub = changed_files(&near.join("sub")).await.unwrap();
        assert_eq!(sub, ["deep/ü new"]);
        assert!(changed_files(Path::new("/")).await.is_err());
        let short = git_up_to(5, &near, &["status", "--porcelain"], TIMEOUT, &[]);
        assert!(matches!(short.await, Err(GitError::Failed(_))));
    }
}
