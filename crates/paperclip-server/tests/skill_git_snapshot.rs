//! Phase 40 DL-D GS lane tests (contract section 5):
//! temp local git repos created by the test, zero external
//! network. The opener runs with `allow_file_protocol=true`
//! over `file://` URLs only. If no `git` binary exists, the
//! fixture tests instead assert the E40-12 ENOENT mapping.

use std::path::{Path, PathBuf};
use std::process::Command as StdCommand;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};

use paperclip_server::services::skill_git_snapshot::{
    GitSnapshotOpenOptions, open_git_skill_snapshot, parse_git_download_progress,
};
use paperclip_server::services::skill_scan::{OpenSnapshotInput, ScanError, TreeEntry};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

const MSG_INVALID_REQUEST: &str = "Invalid GitHub snapshot request.";
const MSG_INVALID_FILE: &str = "Invalid snapshot file.";
const MSG_INVALID_BATCH: &str = "Invalid repository file batch.";
const MSG_PACKAGE_LIMIT: &str = "Repository package exceeds the 61 MB runtime limit.";
const MSG_REF_UNAVAILABLE: &str =
    "The repository branch or commit is unavailable. Check the URL and try again.";
const MSG_GIT_REQUIRED: &str =
    "Git is required to import repositories. Install Git on the Paperclip server and try again.";

/// Serializes opener tests: the opener has a module-global
/// download cap of 2 (E40-14) and one test mutates `PATH`.
fn test_lock() -> &'static tokio::sync::Mutex<()> {
    static LOCK: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| tokio::sync::Mutex::new(()))
}

fn git_available() -> bool {
    StdCommand::new("git")
        .arg("--version")
        .output()
        .map(|out| out.status.success())
        .unwrap_or(false)
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = StdCommand::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .expect("spawn git fixture command");
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

struct Fixture {
    root: PathBuf,
    bare_url: String,
    first_sha: String,
    head_sha: String,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn make_fixture() -> Fixture {
    let root = std::env::temp_dir().join(format!("pl-gs-{}", Uuid::now_v7()));
    let work = root.join("work");
    std::fs::create_dir_all(work.join(".agents/deep/scripts")).expect("fixture dirs");
    git(&work, &["init", "-b", "main"]);
    std::fs::write(
        work.join(".agents/deep/SKILL.md"),
        "---\nname: skill\ndescription: Useful\n---\nInstructions",
    )
    .expect("SKILL.md");
    let script_path = work.join(".agents/deep/scripts/run.sh");
    std::fs::write(&script_path, "#!/bin/sh\necho hi\n").expect("run.sh");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&script_path, std::fs::Permissions::from_mode(0o755))
            .expect("chmod run.sh");
        std::os::unix::fs::symlink("/etc/passwd", work.join(".agents/deep/link"))
            .expect("symlink fixture");
    }
    std::fs::write(work.join(".agents/deep/asset.bin"), [0u8, 255, 137, 13, 10])
        .expect("asset.bin");
    git(&work, &["add", "."]);
    git(
        &work,
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.test",
            "commit",
            "-m",
            "Fixture",
        ],
    );
    let first_sha = git(&work, &["rev-parse", "HEAD"]);
    git(
        &work,
        &[
            "update-index",
            "--add",
            "--cacheinfo",
            &format!("160000,{first_sha},external/submodule"),
        ],
    );
    git(
        &work,
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.test",
            "commit",
            "-m",
            "Gitlink",
        ],
    );
    let head_sha = git(&work, &["rev-parse", "HEAD"]);
    let bare = root.join("bare.git");
    git(
        &root,
        &[
            "clone",
            "--bare",
            "--quiet",
            &work.to_string_lossy(),
            &bare.to_string_lossy(),
        ],
    );
    Fixture {
        bare_url: format!("file://{}", bare.display()),
        first_sha,
        head_sha,
        root,
    }
}

fn file_input(url: &str, ref_: &str, commit_sha: Option<String>) -> OpenSnapshotInput {
    OpenSnapshotInput {
        repository_url: url.to_string(),
        ref_: ref_.to_string(),
        commit_sha,
    }
}

fn allow_opts() -> GitSnapshotOpenOptions {
    GitSnapshotOpenOptions {
        cancel: CancellationToken::new(),
        on_download: None,
        before_download: None,
        allow_file_protocol: true,
    }
}

fn err_of<T>(result: Result<T, ScanError>) -> ScanError {
    match result {
        Ok(_) => panic!("expected Err, got Ok"),
        Err(err) => err,
    }
}

fn expect_unprocessable<T>(result: Result<T, ScanError>, message: &str) {
    let err = err_of(result);
    assert!(
        matches!(err, ScanError::Unprocessable(_)),
        "expected Unprocessable({message:?}), got {err:?}"
    );
    assert_eq!(err.to_string(), message);
}

fn find_entry<'a>(entries: &'a [TreeEntry], path: &str) -> &'a TreeEntry {
    entries
        .iter()
        .find(|entry| entry.path == path)
        .unwrap_or_else(|| panic!("entry {path} missing from {entries:?}"))
}

async fn assert_missing_git_enoent() {
    let result = open_git_skill_snapshot(
        file_input("file:///nonexistent/paperclip-gs.git", "main", None),
        None,
        allow_opts(),
    )
    .await;
    expect_unprocessable(result, MSG_GIT_REQUIRED);
}

fn snapshot_temp_dir_count() -> usize {
    std::fs::read_dir(std::env::temp_dir())
        .expect("temp dir readable")
        .filter_map(Result::ok)
        .filter(|entry| {
            entry
                .file_name()
                .to_string_lossy()
                .starts_with("paperclip-skill-git-")
        })
        .count()
}

#[tokio::test]
async fn snapshot_entries_modes_and_blob_reads() {
    let _lock = test_lock().lock().await;
    if !git_available() {
        assert_missing_git_enoent().await;
        return;
    }
    let fixture = make_fixture();
    let snapshot = open_git_skill_snapshot(
        file_input(&fixture.bare_url, "main", None),
        None,
        allow_opts(),
    )
    .await
    .expect("open snapshot");

    assert_eq!(snapshot.commit_sha(), fixture.head_sha);
    let tree_sha = snapshot.tree_sha().expect("tree sha");
    assert_eq!(tree_sha.len(), 40);
    assert!(
        tree_sha
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
        "tree sha not lower hex: {tree_sha}"
    );
    assert!(snapshot.download_bytes().is_some_and(|n| n > 0));
    assert!(snapshot.has_read_blobs());

    let skill = find_entry(snapshot.entries(), ".agents/deep/SKILL.md");
    assert_eq!(skill.mode, "100644");
    assert_eq!(skill.type_, "blob");
    let script = find_entry(snapshot.entries(), ".agents/deep/scripts/run.sh");
    assert_eq!(script.mode, "100755");
    let asset = find_entry(snapshot.entries(), ".agents/deep/asset.bin").clone();
    #[cfg(unix)]
    {
        let link = find_entry(snapshot.entries(), ".agents/deep/link");
        assert_eq!(link.mode, "120000");
        assert_eq!(link.type_, "blob");
    }
    let submodule = find_entry(snapshot.entries(), "external/submodule");
    assert_eq!(submodule.type_, "commit");
    assert_eq!(submodule.mode, "160000");
    assert_eq!(submodule.size, None);

    let cancel = CancellationToken::new();
    let bytes = snapshot
        .read_blob(&asset, &cancel)
        .await
        .expect("read_blob");
    assert_eq!(bytes, vec![0u8, 255, 137, 13, 10]);

    let skill_clone = skill.clone();
    let batch = snapshot
        .read_blobs(&[skill_clone, asset.clone(), asset.clone()], &cancel)
        .await
        .expect("read_blobs");
    assert_eq!(batch.len(), 2);
    assert_eq!(
        batch.get(&asset.sha).expect("asset in batch"),
        &vec![0u8, 255, 137, 13, 10]
    );
    let skill_bytes = batch.get(&skill.sha).expect("skill in batch");
    assert!(String::from_utf8_lossy(skill_bytes).contains("name: skill"));

    snapshot.release().await.expect("release");
}

#[tokio::test]
async fn pinned_commit_excludes_later_gitlink() {
    let _lock = test_lock().lock().await;
    if !git_available() {
        assert_missing_git_enoent().await;
        return;
    }
    let fixture = make_fixture();
    let snapshot = open_git_skill_snapshot(
        file_input(&fixture.bare_url, "main", Some(fixture.first_sha.clone())),
        None,
        allow_opts(),
    )
    .await
    .expect("open pinned snapshot");
    assert_eq!(snapshot.commit_sha(), fixture.first_sha);
    assert!(
        snapshot
            .entries()
            .iter()
            .all(|entry| entry.path != "external/submodule"),
        "pinned first commit must not contain the later gitlink"
    );
    snapshot.release().await.expect("release");
}

#[tokio::test]
async fn read_prechecks_reject_oversize_and_bad_entries() {
    let _lock = test_lock().lock().await;
    if !git_available() {
        assert_missing_git_enoent().await;
        return;
    }
    let fixture = make_fixture();
    let snapshot = open_git_skill_snapshot(
        file_input(&fixture.bare_url, "main", None),
        None,
        allow_opts(),
    )
    .await
    .expect("open snapshot");
    let cancel = CancellationToken::new();
    let asset = find_entry(snapshot.entries(), ".agents/deep/asset.bin").clone();
    let submodule = find_entry(snapshot.entries(), "external/submodule").clone();

    let mut oversize = asset.clone();
    oversize.size = Some(1024 * 1024 + 1);
    expect_unprocessable(
        snapshot.read_blob(&oversize, &cancel).await,
        MSG_INVALID_FILE,
    );
    expect_unprocessable(
        snapshot.read_blobs(&[oversize], &cancel).await,
        MSG_INVALID_BATCH,
    );
    expect_unprocessable(
        snapshot.read_blob(&submodule, &cancel).await,
        MSG_INVALID_FILE,
    );
    expect_unprocessable(
        snapshot.read_blobs(&[submodule], &cancel).await,
        MSG_INVALID_BATCH,
    );
    expect_unprocessable(
        snapshot
            .read_blobs(&vec![asset.clone(); 9_991], &cancel)
            .await,
        MSG_INVALID_BATCH,
    );
    let mut one_mib = asset.clone();
    one_mib.size = Some(1024 * 1024);
    expect_unprocessable(
        snapshot.read_blobs(&vec![one_mib; 62], &cancel).await,
        MSG_PACKAGE_LIMIT,
    );
    snapshot.release().await.expect("release");
}

#[tokio::test]
async fn release_removes_temp_dir_and_blocks_reads() {
    let _lock = test_lock().lock().await;
    if !git_available() {
        assert_missing_git_enoent().await;
        return;
    }
    let fixture = make_fixture();
    let baseline = snapshot_temp_dir_count();
    let snapshot = open_git_skill_snapshot(
        file_input(&fixture.bare_url, "main", None),
        None,
        allow_opts(),
    )
    .await
    .expect("open snapshot");
    assert_eq!(snapshot_temp_dir_count(), baseline + 1);
    let asset = find_entry(snapshot.entries(), ".agents/deep/asset.bin").clone();
    snapshot.release().await.expect("release");
    assert_eq!(snapshot_temp_dir_count(), baseline);
    snapshot
        .release()
        .await
        .expect("second release is idempotent");
    let cancel = CancellationToken::new();
    expect_unprocessable(snapshot.read_blob(&asset, &cancel).await, MSG_INVALID_FILE);
    expect_unprocessable(
        snapshot.read_blobs(&[asset], &cancel).await,
        MSG_INVALID_BATCH,
    );
}

#[tokio::test]
async fn validation_rejects_bad_inputs_without_charging() {
    let _lock = test_lock().lock().await;
    let charges = Arc::new(AtomicUsize::new(0));
    let make_opts = |allow: bool| {
        let charges = charges.clone();
        GitSnapshotOpenOptions {
            cancel: CancellationToken::new(),
            on_download: None,
            before_download: Some(Arc::new(move || {
                charges.fetch_add(1, Ordering::SeqCst);
                Ok(())
            })),
            allow_file_protocol: allow,
        }
    };
    let cases: Vec<(OpenSnapshotInput, bool)> = vec![
        (
            file_input("https://evil.test/acme/skills", "main", None),
            false,
        ),
        (
            file_input("https://token@github.com/acme/skills", "main", None),
            false,
        ),
        (file_input("file:///tmp/repo", "main", None), false),
        (
            file_input("https://github.com/acme/skills/tree/main", "main", None),
            false,
        ),
        (
            file_input("file:///tmp/repo", "main", Some("xyz".to_string())),
            true,
        ),
        (
            file_input(
                "https://github.com/acme/skills",
                "main",
                Some("not-a-sha".to_string()),
            ),
            false,
        ),
    ];
    for (input, allow) in cases {
        let url = input.repository_url.clone();
        expect_unprocessable(
            open_git_skill_snapshot(input, None, make_opts(allow)).await,
            MSG_INVALID_REQUEST,
        );
        assert_eq!(charges.load(Ordering::SeqCst), 0, "charged for {url}");
    }
}

#[tokio::test]
async fn unknown_and_invalid_refs_map_to_messages() {
    let _lock = test_lock().lock().await;
    if !git_available() {
        assert_missing_git_enoent().await;
        return;
    }
    let fixture = make_fixture();
    expect_unprocessable(
        open_git_skill_snapshot(
            file_input(&fixture.bare_url, "no-such-branch", None),
            None,
            allow_opts(),
        )
        .await,
        MSG_REF_UNAVAILABLE,
    );
    expect_unprocessable(
        open_git_skill_snapshot(
            file_input(&fixture.bare_url, "--upload-pack=evil", None),
            None,
            allow_opts(),
        )
        .await,
        "Could not download the GitHub repository. Check your connection and try again.",
    );
}

#[tokio::test]
async fn precancelled_token_returns_cancelled() {
    let _lock = test_lock().lock().await;
    let cancel = CancellationToken::new();
    cancel.cancel();
    let charges = Arc::new(AtomicUsize::new(0));
    let charges_clone = charges.clone();
    let opts = GitSnapshotOpenOptions {
        cancel,
        on_download: None,
        before_download: Some(Arc::new(move || {
            charges_clone.fetch_add(1, Ordering::SeqCst);
            Ok(())
        })),
        allow_file_protocol: true,
    };
    let err = err_of(
        open_git_skill_snapshot(file_input("file:///tmp/repo", "main", None), None, opts).await,
    );
    assert!(
        matches!(err, ScanError::Cancelled),
        "expected Cancelled, got {err:?}"
    );
    assert_eq!(charges.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn missing_git_binary_maps_to_enoent_message() {
    let _lock = test_lock().lock().await;
    if !git_available() {
        assert_missing_git_enoent().await;
        return;
    }
    let empty_dir = std::env::temp_dir().join(format!("pl-gs-no-git-{}", Uuid::now_v7()));
    std::fs::create_dir_all(&empty_dir).expect("empty PATH dir");
    let previous = std::env::var_os("PATH");
    // SAFETY: this test holds the file-wide lock and restores
    // PATH before releasing it; no other test spawns git.
    unsafe {
        std::env::set_var("PATH", &empty_dir);
    }
    let result = open_git_skill_snapshot(
        file_input("file:///nonexistent/paperclip-gs.git", "main", None),
        None,
        allow_opts(),
    )
    .await;
    // SAFETY: same lock discipline as the set above.
    unsafe {
        match &previous {
            Some(value) => std::env::set_var("PATH", value),
            None => std::env::remove_var("PATH"),
        }
    }
    let _ = std::fs::remove_dir_all(&empty_dir);
    expect_unprocessable(result, MSG_GIT_REQUIRED);
}

#[tokio::test]
async fn before_download_charged_once_per_open() {
    let _lock = test_lock().lock().await;
    if !git_available() {
        assert_missing_git_enoent().await;
        return;
    }
    let fixture = make_fixture();
    let charges = Arc::new(AtomicUsize::new(0));
    let make_opts = || {
        let charges = charges.clone();
        GitSnapshotOpenOptions {
            cancel: CancellationToken::new(),
            on_download: None,
            before_download: Some(Arc::new(move || {
                charges.fetch_add(1, Ordering::SeqCst);
                Ok(())
            })),
            allow_file_protocol: true,
        }
    };
    let snapshot = open_git_skill_snapshot(
        file_input(&fixture.bare_url, "main", None),
        None,
        make_opts(),
    )
    .await
    .expect("open snapshot");
    assert_eq!(charges.load(Ordering::SeqCst), 1);
    snapshot.release().await.expect("release");
    let snapshot = open_git_skill_snapshot(
        file_input(&fixture.bare_url, "main", Some(fixture.first_sha.clone())),
        None,
        make_opts(),
    )
    .await
    .expect("open pinned snapshot");
    assert_eq!(charges.load(Ordering::SeqCst), 2);
    snapshot.release().await.expect("release");
}

#[test]
fn parse_progress_reports_only_numeric_progress() {
    let progress =
        parse_git_download_progress("Receiving objects:  64% (64/100), 18.50 MiB | 2.0 MiB/s")
            .expect("receiving progress");
    assert_eq!(progress.stage, "receiving");
    assert_eq!(progress.percent, 64);
    assert_eq!(progress.received_bytes, Some(19_398_656));
    let progress =
        parse_git_download_progress("Resolving deltas:  32% (32/100)").expect("resolving progress");
    assert_eq!(progress.stage, "resolving");
    assert_eq!(progress.percent, 32);
    assert_eq!(progress.received_bytes, None);
    assert!(parse_git_download_progress("fatal: token=secret error").is_none());
}

/// Packages are taken from the first branch, whatever it is called, and may
/// have files that are larger than those of a skill.
#[tokio::test]
async fn the_first_branch_and_a_large_file() {
    let _lock = test_lock().lock().await;
    if !git_available() {
        assert_missing_git_enoent().await;
        return;
    }
    let fixture = make_fixture();
    let work = fixture.root.join("work");
    let size = 2 * 1024 * 1024;
    std::fs::write(work.join("large.txt"), "x".repeat(size)).expect("large file");
    git(&work, &["add", "large.txt"]);
    let (name, email) = ("user.name=Test", "user.email=test@example.test");
    git(&work, &["-c", name, "-c", email, "commit", "-m", "Large"]);
    git(&work, &["branch", "-m", "trunk"]);
    let url = format!("file://{}", work.display());
    let snapshot = open_git_skill_snapshot(file_input(&url, "HEAD", None), None, allow_opts());
    let snapshot = snapshot.await.expect("open the first branch");
    let large = find_entry(snapshot.entries(), "large.txt");
    let cancel = CancellationToken::new();
    assert!(snapshot.read_blob(large, &cancel).await.is_err());
    let bytes = snapshot.read_large(large, &cancel).await;
    assert_eq!(bytes.expect("read the large file").len(), size);
    snapshot.release().await.expect("release");
}
