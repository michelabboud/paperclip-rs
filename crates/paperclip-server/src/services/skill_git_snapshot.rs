//! Phase 40 DL-D git snapshot subprocess (GS lane):
//! `open_git_skill_snapshot` implementing `GitSkillSnapshot`
//! (`skill_scan.rs:159-195`) over a bare repo fetched by
//! subprocess `git`. Contract
//! `docs/plans/2026-12-09-phase40-contract.md` E40-7..E40-12,
//! E40-14 (GS side); upstream body
//! `skill-source-git-snapshot.ts:11-275` (opened) plus token
//! env channels `git-credentials.ts:144-148`.
//!
//! Recorded divergences (contract-pinned): NO snapshot cache
//! in DL-D v1 — every open fetches into a fresh temp dir and
//! `release()` deletes it (upstream caches keyed
//! `cacheScope:repoUrl:commitSha`, TTL 10min, max 4); token
//! travels only via child env (`PAPERCLIP_GIT_TOKEN` /
//! `GH_TOKEN` / `GITHUB_TOKEN` plus the github.com-scoped
//! extraHeader env-config pair), never argv or URL; stderr
//! is tail-capped and never forwarded — only numeric
//! `Receiving objects` / `Resolving deltas` progress crosses
//! the process boundary. Production construction always
//! passes `allow_file_protocol: false`; the `file://` seam
//! exists for local tests only.

use std::collections::HashMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use base64::Engine as _;
use paperclip_db::parse_github_skill_repository_url;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::process::Command;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::skill_scan::{
    DownloadProgress, GitSkillSnapshot, MAX_FILE_BYTES, MAX_REPOSITORY_BYTES, MAX_REPOSITORY_FILES,
    OpenSnapshotInput, ScanError, TreeEntry, throw_if_cancelled,
};

const MAX_DOWNLOAD_BYTES: u64 = 128 * 1024 * 1024;
const MAX_TREE_BYTES: usize = 32 * 1024 * 1024;
const MAX_TREE_ENTRIES: usize = 100_000;
const GIT_TIMEOUT: Duration = Duration::from_secs(180);
const KILL_GRACE: Duration = Duration::from_secs(1);
const PUMP_JOIN_GRACE: Duration = Duration::from_secs(2);
const DOWNLOAD_POLL_INTERVAL: Duration = Duration::from_millis(250);
const STDERR_TAIL_CHARS: usize = 8192;
const STDERR_LINE_CHARS: usize = 4096;
const MAX_BATCH_OUTPUT: usize = MAX_REPOSITORY_BYTES as usize + MAX_REPOSITORY_FILES * 80;
const MAX_ACTIVE_DOWNLOADS: usize = 2;

const MSG_INVALID_REQUEST: &str = "Invalid GitHub snapshot request.";
const MSG_COMMIT_MISMATCH: &str = "The downloaded commit did not match the requested snapshot.";
const MSG_NO_TREE: &str = "Git did not return an immutable tree.";
const MSG_PATHS_UTF8: &str = "Repository paths must use UTF-8.";
const MSG_INCOMPLETE_TREE: &str = "Git returned an incomplete repository tree.";
const MSG_TOO_MANY_ENTRIES: &str = "Repository exceeds the 100,000 file scan limit.";
const MSG_INVALID_FILE: &str = "Invalid snapshot file.";
const MSG_INVALID_BATCH: &str = "Invalid repository file batch.";
const MSG_BATCH_INCOMPLETE: &str = "Git returned an incomplete repository file batch.";
const MSG_PACKAGE_LIMIT: &str = "Repository package exceeds the 61 MB runtime limit.";
const MSG_DOWNLOAD_EXCEEDS: &str =
    "Repository download exceeds the 128 MB limit. Use a smaller skills repository.";
const MSG_DOWNLOAD_TIMEOUT: &str =
    "Repository download timed out. Try again or use a smaller repository.";
const MSG_CONTENTS_EXCEED: &str =
    "Repository contents exceed the scan limit. Use a smaller skills repository.";
const MSG_DOWNLOAD_INTERRUPTED: &str = "Repository download interrupted. Try again.";
const MSG_READ_DIR_FAILED: &str = "Could not read the downloaded repository. Try again.";
const MSG_READ_FILES_FAILED: &str = "Could not read repository files. Try again.";
const MSG_GIT_REQUIRED: &str =
    "Git is required to import repositories. Install Git on the Paperclip server and try again.";
const MSG_START_FAILED: &str = "Could not start the repository download. Try again.";
const MSG_DENIED: &str =
    "GitHub denied repository access. Reconnect GitHub or choose an authorized connection.";
const MSG_REF_UNAVAILABLE: &str =
    "The repository branch or commit is unavailable. Check the URL and try again.";
const MSG_DOWNLOAD_FAILED: &str =
    "Could not download the GitHub repository. Check your connection and try again.";
const MSG_OTHER_DOWNLOADING: &str =
    "Other repositories are downloading. Try again when they finish.";

fn unprocessable(msg: &str) -> ScanError {
    ScanError::Unprocessable(msg.to_string())
}

/// Opener options (E40-7): mirrors upstream
/// `GitSkillSnapshotOptions` (`:21-25`) plus the E40-8
/// `file://` test seam. `before_download` is the E40-14
/// charge point (invoked once per fetch, after the global
/// concurrency check, before any subprocess).
pub struct GitSnapshotOpenOptions {
    pub cancel: CancellationToken,
    pub on_download: Option<Arc<dyn Fn(DownloadProgress) + Send + Sync>>,
    pub before_download: Option<Arc<dyn Fn() -> Result<(), ScanError> + Send + Sync>>,
    pub allow_file_protocol: bool,
}

fn is_hex40(value: &str) -> bool {
    value.len() == 40 && value.bytes().all(|b| b.is_ascii_hexdigit())
}

fn is_lower_hex40(value: &str) -> bool {
    value.len() == 40
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

#[cfg(unix)]
fn devnull() -> &'static str {
    "/dev/null"
}

#[cfg(not(unix))]
fn devnull() -> &'static str {
    "NUL"
}

/// Structured numeric progress only (upstream
/// `parseGitDownloadProgress`, `:35-41`): matches
/// `(Receiving objects|Resolving deltas): NN%` at line start
/// or after whitespace, plus an optional `, N UNIT` size.
/// Provider text never crosses this boundary.
pub fn parse_git_download_progress(line: &str) -> Option<DownloadProgress> {
    let mut candidates: Vec<(usize, &str, &str)> = Vec::new();
    for (marker, stage) in [
        ("Receiving objects:", "receiving"),
        ("Resolving deltas:", "resolving"),
    ] {
        for (pos, _) in line.match_indices(marker) {
            let preceded = pos == 0
                || line[..pos]
                    .chars()
                    .next_back()
                    .is_some_and(|c| c.is_whitespace());
            if preceded {
                candidates.push((pos, marker, stage));
            }
        }
    }
    candidates.sort_by_key(|(pos, _, _)| *pos);
    for (pos, marker, stage) in candidates {
        let after_colon = &line[pos + marker.len()..];
        if !after_colon.starts_with(|c: char| c.is_whitespace()) {
            continue;
        }
        let rest = after_colon.trim_start();
        let digit_len = rest.bytes().take_while(|b| b.is_ascii_digit()).count();
        if digit_len == 0 || digit_len > 3 {
            continue;
        }
        let Some(tail) = rest[digit_len..].strip_prefix('%') else {
            continue;
        };
        let Ok(percent) = rest[..digit_len].parse::<u64>() else {
            continue;
        };
        return Some(DownloadProgress {
            stage: stage.to_string(),
            percent: percent.min(100),
            received_bytes: parse_received_bytes(tail),
        });
    }
    None
}

fn parse_received_bytes(rest: &str) -> Option<u64> {
    let bytes = rest.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] != b',' {
            i += 1;
            continue;
        }
        let mut j = i + 1;
        while j < bytes.len() && (bytes[j] as char).is_whitespace() {
            j += 1;
        }
        let num_start = j;
        while j < bytes.len() && (bytes[j].is_ascii_digit() || bytes[j] == b'.') {
            j += 1;
        }
        if j == num_start {
            i += 1;
            continue;
        }
        let Ok(value) = rest[num_start..j].parse::<f64>() else {
            i = j;
            continue;
        };
        let ws_start = j;
        while j < bytes.len() && (bytes[j] as char).is_whitespace() {
            j += 1;
        }
        if j == ws_start {
            i = j;
            continue;
        }
        let unit_start = j;
        while j < bytes.len() && bytes[j].is_ascii_alphabetic() {
            j += 1;
        }
        let multiplier = match &rest[unit_start..j] {
            "bytes" => 1.0,
            "KiB" => 1024.0,
            "MiB" => 1024.0_f64.powi(2),
            "GiB" => 1024.0_f64.powi(3),
            _ => {
                i = unit_start;
                continue;
            }
        };
        let boundary = j >= bytes.len()
            || (bytes[j] as char).is_whitespace()
            || bytes[j] == b'|'
            || bytes[j] == b',';
        if !boundary {
            i = unit_start;
            continue;
        }
        if !value.is_finite() {
            return None;
        }
        return Some((value * multiplier).round() as u64);
    }
    None
}

/// `ls-tree -r -l -z` output parse (upstream `parseTree`,
/// `:165-175`): NUL-separated records
/// `<mode6> <blob|commit> <sha40> <size|->\t<path>`.
fn parse_tree(bytes: &[u8]) -> Result<Vec<TreeEntry>, ScanError> {
    let text = std::str::from_utf8(bytes).map_err(|_| unprocessable(MSG_PATHS_UTF8))?;
    let mut entries = Vec::new();
    for record in text.split('\0') {
        if record.is_empty() {
            continue;
        }
        entries.push(parse_tree_record(record)?);
    }
    if entries.len() > MAX_TREE_ENTRIES {
        return Err(unprocessable(MSG_TOO_MANY_ENTRIES));
    }
    Ok(entries)
}

fn parse_tree_record(record: &str) -> Result<TreeEntry, ScanError> {
    let malformed = || unprocessable(MSG_INCOMPLETE_TREE);
    let bytes = record.as_bytes();
    // Mode: exactly six digits, then a space.
    if bytes.len() < 7 || !bytes[..6].iter().all(|b| b.is_ascii_digit()) || bytes[6] != b' ' {
        return Err(malformed());
    }
    let mode = &record[..6];
    let rest = &record[7..];
    let (type_, rest) = if let Some(r) = rest.strip_prefix("blob ") {
        ("blob", r)
    } else if let Some(r) = rest.strip_prefix("commit ") {
        ("commit", r)
    } else {
        return Err(malformed());
    };
    if rest.len() < 40 || !is_lower_hex40(&rest[..40]) {
        return Err(malformed());
    }
    let sha = &rest[..40];
    let rest = &rest[40..];
    let rest = rest.strip_prefix(' ').ok_or_else(malformed)?;
    let rest = rest.trim_start_matches(' ');
    let tab = rest.find('\t').ok_or_else(malformed)?;
    let (size_token, path) = (&rest[..tab], &rest[tab + 1..]);
    if path.is_empty() {
        return Err(malformed());
    }
    let size = if size_token == "-" {
        None
    } else {
        if size_token.is_empty() || !size_token.bytes().all(|b| b.is_ascii_digit() || b == b'-') {
            return Err(malformed());
        }
        Some(size_token.parse::<u64>().map_err(|_| malformed())?)
    };
    Ok(TreeEntry {
        path: path.to_string(),
        type_: type_.to_string(),
        mode: mode.to_string(),
        sha: sha.to_string(),
        size,
    })
}

/// Total regular-file bytes under `directory` (upstream
/// `directoryBytes`, `:64-74`): symlinks contribute nothing,
/// vanished files are skipped.
fn directory_bytes(directory: &Path) -> std::io::Result<u64> {
    let mut total: u64 = 0;
    let mut stack: Vec<PathBuf> = vec![directory.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(&dir)? {
            let entry = entry?;
            let file_type = entry.file_type()?;
            if file_type.is_dir() {
                stack.push(entry.path());
            } else if file_type.is_file() {
                match entry.metadata() {
                    Ok(meta) => total += meta.len(),
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                    Err(err) => return Err(err),
                }
            }
        }
    }
    Ok(total)
}

type FailSender = mpsc::UnboundedSender<String>;
type DownloadCallback = Arc<dyn Fn(DownloadProgress) + Send + Sync>;

fn trim_to_last_chars(text: &mut String, max_chars: usize) {
    let count = text.chars().count();
    if count > max_chars {
        let drop_chars = count - max_chars;
        if let Some((byte_idx, _)) = text.char_indices().nth(drop_chars) {
            text.drain(..byte_idx);
        }
    }
}

async fn pump_stdout<R: AsyncRead + Unpin>(
    mut stdout: R,
    cap: usize,
    fail_tx: FailSender,
) -> Result<Vec<u8>, String> {
    let mut out: Vec<u8> = Vec::new();
    let mut buf = [0u8; 8192];
    loop {
        match stdout.read(&mut buf).await {
            Ok(0) => return Ok(out),
            Ok(n) => {
                if out.len() + n > cap {
                    let _ = fail_tx.send(MSG_CONTENTS_EXCEED.to_string());
                    return Err(MSG_CONTENTS_EXCEED.to_string());
                }
                out.extend_from_slice(&buf[..n]);
            }
            Err(_) => {
                let _ = fail_tx.send(MSG_READ_FILES_FAILED.to_string());
                return Err(MSG_READ_FILES_FAILED.to_string());
            }
        }
    }
}

async fn pump_stderr<R: AsyncRead + Unpin>(
    mut stderr: R,
    on_download: Option<DownloadCallback>,
    fail_tx: FailSender,
) -> Result<String, String> {
    let mut tail = String::new();
    let mut partial = String::new();
    let mut buf = [0u8; 8192];
    loop {
        let n = match stderr.read(&mut buf).await {
            Ok(0) => return Ok(tail),
            Ok(n) => n,
            Err(_) => return Ok(tail),
        };
        let text = String::from_utf8_lossy(&buf[..n]).into_owned();
        tail.push_str(&text);
        trim_to_last_chars(&mut tail, STDERR_TAIL_CHARS);
        let combined = format!("{partial}{text}");
        let mut lines = combined.split(['\r', '\n']);
        let mut completed: Vec<String> = lines.by_ref().map(str::to_string).collect();
        partial = completed.pop().unwrap_or_default();
        trim_to_last_chars(&mut partial, STDERR_LINE_CHARS);
        if let Some(callback) = &on_download {
            for line in &completed {
                let Some(progress) = parse_git_download_progress(line) else {
                    continue;
                };
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    callback(progress);
                }));
                if result.is_err() {
                    let _ = fail_tx.send(MSG_DOWNLOAD_INTERRUPTED.to_string());
                    return Err(MSG_DOWNLOAD_INTERRUPTED.to_string());
                }
            }
        }
    }
}

async fn pump_stdin<W: AsyncWrite + Unpin>(
    mut stdin: W,
    input: Vec<u8>,
    fail_tx: FailSender,
) -> Result<(), String> {
    let result = match stdin.write_all(&input).await {
        Ok(()) => stdin.shutdown().await,
        Err(err) => Err(err),
    };
    match result {
        Ok(()) => Ok(()),
        Err(_) => {
            let _ = fail_tx.send(MSG_READ_FILES_FAILED.to_string());
            Err(MSG_READ_FILES_FAILED.to_string())
        }
    }
}

/// Send SIGTERM/SIGKILL to the child's whole process group
/// (unix, via nix `killpg`), falling back to the child pid
/// alone when the pgid is ours or unresolvable — the
/// adapters/plugin-worker shape. Off-unix, child kill only.
fn signal_group(child: &tokio::process::Child, kill: bool) {
    #[cfg(unix)]
    {
        use nix::sys::signal::{Signal, kill as nix_kill, killpg};
        use nix::unistd::{Pid, getpgid};
        if let Some(pid) = child.id() {
            let sig = if kill {
                Signal::SIGKILL
            } else {
                Signal::SIGTERM
            };
            let child_pid = Pid::from_raw(pid as i32);
            let own_pgid = getpgid(None).ok();
            match getpgid(Some(child_pid)) {
                Ok(pgid) if Some(pgid) != own_pgid => {
                    let _ = killpg(pgid, sig);
                }
                _ => {
                    let _ = nix_kill(child_pid, sig);
                }
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = (child, kill);
    }
}

/// E40-12 stderr classification (upstream `:150-153`
/// regexes as hand-rolled substring checks; no regex crate).
fn map_git_error(stderr_tail: &str) -> ScanError {
    let haystack = stderr_tail.to_lowercase();
    let denied = [
        "authentication failed",
        "could not read username",
        "repository not found",
        "http 401",
        "http 403",
        "returned error: 401",
        "returned error: 403",
    ]
    .iter()
    .any(|needle| haystack.contains(needle));
    if denied {
        return unprocessable(MSG_DENIED);
    }
    let ref_missing = ["couldn't find remote ref", "not our ref", "invalid refspec"]
        .iter()
        .any(|needle| haystack.contains(needle));
    if ref_missing {
        return unprocessable(MSG_REF_UNAVAILABLE);
    }
    unprocessable(MSG_DOWNLOAD_FAILED)
}

fn git_prefix(allow_file_protocol: bool) -> Vec<String> {
    let mut args: Vec<String> = vec![
        "-c".to_string(),
        format!("core.hooksPath={}", devnull()),
        "-c".to_string(),
        "init.templateDir=".to_string(),
        "-c".to_string(),
        "protocol.allow=never".to_string(),
        "-c".to_string(),
        "protocol.https.allow=always".to_string(),
    ];
    if allow_file_protocol {
        args.push("-c".to_string());
        args.push("protocol.file.allow=always".to_string());
    }
    args.extend(
        [
            "-c",
            "http.followRedirects=false",
            "-c",
            "gc.auto=0",
            "-c",
            "maintenance.auto=false",
        ]
        .iter()
        .map(|s| s.to_string()),
    );
    args
}

#[derive(Clone, Copy)]
struct RunGit<'a> {
    cancel: &'a CancellationToken,
    on_download: Option<&'a DownloadCallback>,
    token: Option<&'a str>,
    github_extra_header: bool,
    allow_file_protocol: bool,
    download: bool,
    max_output: usize,
    input: Option<&'a [u8]>,
}

enum RunOutcome {
    Status(std::io::Result<std::process::ExitStatus>),
    Failed(ScanError),
}

/// Bounded pump join (F2): after `child.wait()` succeeds the
/// 180s deadline is no longer raced, so an unbounded await
/// would hang `open` forever if a grandchild inherited the
/// pipe fds and kept them open after the child exited. On
/// grace expiry the pump is aborted and `None` reported,
/// mirroring the failure arm's abort. Normally pumps finish
/// immediately at pipe close, well inside the grace.
async fn join_pump_bounded<T>(task: &mut tokio::task::JoinHandle<T>, grace: Duration) -> Option<T> {
    match tokio::time::timeout(grace, &mut *task).await {
        Ok(Ok(value)) => Some(value),
        Ok(Err(_)) => None,
        Err(_) => {
            task.abort();
            None
        }
    }
}

/// One hardened `git` invocation (E40-9/E40-10; upstream
/// `runGit`, `:76-163`): prefix `-c` config, allowlisted
/// env, 180s budget, cancel races the child, process-group
/// TERM then KILL after 1s grace, stdout cap, stderr tail
/// (progress-parsed, never forwarded), optional download
/// size polling every 250ms.
async fn run_git(
    directory: &Path,
    args: &[String],
    opts: RunGit<'_>,
) -> Result<Vec<u8>, ScanError> {
    throw_if_cancelled(opts.cancel)?;
    let mut cmd = Command::new("git");
    cmd.args(git_prefix(opts.allow_file_protocol))
        .args(args)
        .current_dir(directory)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    if opts.input.is_some() {
        cmd.stdin(std::process::Stdio::piped());
    } else {
        cmd.stdin(std::process::Stdio::null());
    }
    #[cfg(unix)]
    cmd.process_group(0);
    // Environment allowlist (E40-9): nothing inherited except
    // PATH/SystemRoot/TMPDIR from the parent, plus fixed
    // hardening vars and the token channels.
    cmd.env_clear();
    for key in ["PATH", "SystemRoot", "TMPDIR"] {
        if let Some(value) = std::env::var_os(key) {
            cmd.env(key, value);
        }
    }
    let devnull_os: OsString = devnull().into();
    cmd.env("LANG", "C")
        .env("LC_ALL", "C")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_SYSTEM", &devnull_os)
        .env("GIT_CONFIG_GLOBAL", &devnull_os)
        .env("GIT_ASKPASS", "")
        .env("SSH_ASKPASS", "")
        .env("GIT_NO_REPLACE_OBJECTS", "1")
        .env("GIT_TERMINAL_PROMPT", "0");
    if let Some(token) = opts.token.filter(|t| !t.is_empty()) {
        cmd.env("PAPERCLIP_GIT_TOKEN", token)
            .env("GH_TOKEN", token)
            .env("GITHUB_TOKEN", token);
        if opts.github_extra_header {
            let encoded =
                base64::engine::general_purpose::STANDARD.encode(format!("x-access-token:{token}"));
            cmd.env("GIT_CONFIG_COUNT", "1")
                .env("GIT_CONFIG_KEY_0", "http.https://github.com/.extraHeader")
                .env(
                    "GIT_CONFIG_VALUE_0",
                    format!("Authorization: Basic {encoded}"),
                );
        }
    }
    let mut child = cmd.spawn().map_err(|err| {
        if err.kind() == std::io::ErrorKind::NotFound {
            unprocessable(MSG_GIT_REQUIRED)
        } else {
            unprocessable(MSG_START_FAILED)
        }
    })?;
    let (fail_tx, mut fail_rx) = mpsc::unbounded_channel::<String>();
    let stdout_pipe = child.stdout.take().expect("stdout piped");
    let stderr_pipe = child.stderr.take().expect("stderr piped");
    let mut stdout_task = tokio::spawn(pump_stdout(stdout_pipe, opts.max_output, fail_tx.clone()));
    let mut stderr_task = tokio::spawn(pump_stderr(
        stderr_pipe,
        opts.on_download.cloned(),
        fail_tx.clone(),
    ));
    let stdin_task = opts.input.map(|input| {
        let stdin_pipe = child.stdin.take().expect("stdin piped");
        tokio::spawn(pump_stdin(stdin_pipe, input.to_vec(), fail_tx.clone()))
    });
    drop(fail_tx);
    let deadline = tokio::time::sleep(GIT_TIMEOUT);
    tokio::pin!(deadline);
    let mut poll = if opts.download {
        let mut interval = tokio::time::interval(DOWNLOAD_POLL_INTERVAL);
        interval.tick().await;
        Some(interval)
    } else {
        None
    };
    let outcome = loop {
        tokio::select! {
            biased;
            _ = opts.cancel.cancelled() => {
                break RunOutcome::Failed(ScanError::Cancelled);
            }
            _ = &mut deadline => {
                break RunOutcome::Failed(unprocessable(MSG_DOWNLOAD_TIMEOUT));
            }
            Some(message) = fail_rx.recv() => {
                break RunOutcome::Failed(unprocessable(&message));
            }
            _ = async {
                match &mut poll {
                    Some(interval) => { interval.tick().await; }
                    None => std::future::pending::<()>().await,
                }
            }, if opts.download => {
                match directory_bytes(directory) {
                    Ok(size) if size > MAX_DOWNLOAD_BYTES => {
                        break RunOutcome::Failed(unprocessable(MSG_DOWNLOAD_EXCEEDS));
                    }
                    Ok(_) => {}
                    Err(_) => {
                        break RunOutcome::Failed(unprocessable(MSG_READ_DIR_FAILED));
                    }
                }
            }
            status = child.wait() => {
                break RunOutcome::Status(status);
            }
        }
    };
    match outcome {
        RunOutcome::Status(Ok(status)) => {
            // Bounded joins (F2): the child has exited, so a
            // grandchild holding the pipe fds open must not
            // hang the open past the deadline machinery.
            let stdout_result = join_pump_bounded(&mut stdout_task, PUMP_JOIN_GRACE)
                .await
                .unwrap_or_else(|| Err(MSG_DOWNLOAD_INTERRUPTED.to_string()));
            let stderr_result = join_pump_bounded(&mut stderr_task, PUMP_JOIN_GRACE)
                .await
                .unwrap_or_else(|| Err(MSG_DOWNLOAD_INTERRUPTED.to_string()));
            // Stdin timeout/panic is ignored (abort + proceed):
            // the child already exited, so its status — not
            // the feeder pump — governs the outcome.
            if let Some(mut stdin_task) = stdin_task
                && let Some(Err(message)) =
                    join_pump_bounded(&mut stdin_task, PUMP_JOIN_GRACE).await
            {
                return Err(unprocessable(&message));
            }
            let tail = match stderr_result {
                Ok(tail) => tail,
                Err(message) => return Err(unprocessable(&message)),
            };
            let bytes = match stdout_result {
                Ok(bytes) => bytes,
                Err(message) => return Err(unprocessable(&message)),
            };
            if status.success() {
                Ok(bytes)
            } else {
                Err(map_git_error(&tail))
            }
        }
        RunOutcome::Status(Err(_)) => {
            stdout_task.abort();
            stderr_task.abort();
            if let Some(stdin_task) = stdin_task {
                stdin_task.abort();
            }
            Err(unprocessable(MSG_DOWNLOAD_FAILED))
        }
        RunOutcome::Failed(error) => {
            signal_group(&child, false);
            if tokio::time::timeout(KILL_GRACE, child.wait())
                .await
                .is_err()
            {
                signal_group(&child, true);
                let _ = child.wait().await;
            }
            stdout_task.abort();
            stderr_task.abort();
            if let Some(stdin_task) = stdin_task {
                stdin_task.abort();
            }
            Err(error)
        }
    }
}

fn strings(args: &[&str]) -> Vec<String> {
    args.iter().map(|s| s.to_string()).collect()
}

/// RAII temp-dir guard (E40-10): `Drop` removes the tree
/// (best-effort) on success, error, cancellation, and
/// panic-unwind paths alike; disarmed only by `release()`.
struct TempDirGuard {
    path: PathBuf,
    armed: AtomicBool,
}

impl TempDirGuard {
    fn create() -> Result<Self, ScanError> {
        let path = std::env::temp_dir().join(format!("paperclip-skill-git-{}", Uuid::new_v4()));
        // Owner-only from creation (unix): chmod-after-create
        // left a window at the umask default and silently
        // ignored failure, so a failed chmod left the live
        // snapshot tree world-readable in shared /tmp.
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            std::fs::DirBuilder::new()
                .mode(0o700)
                .create(&path)
                .map_err(|_| unprocessable(MSG_START_FAILED))?;
        }
        #[cfg(not(unix))]
        std::fs::create_dir(&path).map_err(|_| unprocessable(MSG_START_FAILED))?;
        Ok(TempDirGuard {
            path,
            armed: AtomicBool::new(true),
        })
    }

    fn path(&self) -> &Path {
        &self.path
    }

    fn remove_tree(&self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }

    fn disarm(&self) {
        self.armed.store(false, Ordering::SeqCst);
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        if self.armed.load(Ordering::SeqCst) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }
}

static ACTIVE_DOWNLOADS: AtomicUsize = AtomicUsize::new(0);

/// Global download slot (E40-14; upstream `activeDownloads`,
/// `:32,247-249`): RAII decrement on drop. Claimed
/// atomically so concurrent opens cannot both pass the cap.
struct DownloadSlot;

impl DownloadSlot {
    fn acquire() -> Result<Self, ScanError> {
        let previous = ACTIVE_DOWNLOADS.fetch_add(1, Ordering::SeqCst);
        if previous >= MAX_ACTIVE_DOWNLOADS {
            ACTIVE_DOWNLOADS.fetch_sub(1, Ordering::SeqCst);
            return Err(unprocessable(MSG_OTHER_DOWNLOADING));
        }
        Ok(DownloadSlot)
    }
}

impl Drop for DownloadSlot {
    fn drop(&mut self) {
        ACTIVE_DOWNLOADS.fetch_sub(1, Ordering::SeqCst);
    }
}

/// E40-8 validation before any argv is built. Returns the
/// fetch URL and whether it is a github.com https remote
/// (extraHeader scoping). The caller's raw URL never reaches
/// argv for https form: the DB parser lowercases it and
/// strips `.git`, then `.git` is re-appended here.
fn validate_input(
    input: &OpenSnapshotInput,
    allow_file_protocol: bool,
) -> Result<(String, bool), ScanError> {
    if let Some(sha) = &input.commit_sha
        && !is_hex40(sha)
    {
        return Err(unprocessable(MSG_INVALID_REQUEST));
    }
    if let Some(parsed) = parse_github_skill_repository_url(&input.repository_url) {
        if parsed.tracking_ref.is_some() {
            return Err(unprocessable(MSG_INVALID_REQUEST));
        }
        return Ok((format!("{}.git", parsed.repository_url), true));
    }
    if allow_file_protocol && input.repository_url.starts_with("file://") {
        return Ok((input.repository_url.clone(), false));
    }
    Err(unprocessable(MSG_INVALID_REQUEST))
}

struct BareRepoSnapshot {
    commit_sha: String,
    tree_sha: String,
    download_bytes: u64,
    entries: Vec<TreeEntry>,
    dir: TempDirGuard,
    allow_file_protocol: bool,
    released: AtomicBool,
}

impl BareRepoSnapshot {
    fn is_released(&self) -> bool {
        self.released.load(Ordering::SeqCst)
    }

    fn opener_run<'a>(&'a self, cancel: &'a CancellationToken) -> RunGit<'a> {
        RunGit {
            cancel,
            on_download: None,
            token: None,
            github_extra_header: false,
            allow_file_protocol: self.allow_file_protocol,
            download: false,
            max_output: MAX_TREE_BYTES,
            input: None,
        }
    }
}

#[async_trait]
impl GitSkillSnapshot for BareRepoSnapshot {
    fn commit_sha(&self) -> &str {
        &self.commit_sha
    }

    fn tree_sha(&self) -> Option<&str> {
        Some(&self.tree_sha)
    }

    fn download_bytes(&self) -> Option<u64> {
        Some(self.download_bytes)
    }

    fn entries(&self) -> &[TreeEntry] {
        &self.entries
    }

    fn has_read_blobs(&self) -> bool {
        true
    }

    async fn read_blob(
        &self,
        entry: &TreeEntry,
        cancel: &CancellationToken,
    ) -> Result<Vec<u8>, ScanError> {
        throw_if_cancelled(cancel)?;
        let declared_ok = entry.size.is_some_and(|size| size <= MAX_FILE_BYTES);
        if self.is_released()
            || !is_lower_hex40(&entry.sha)
            || entry.type_ != "blob"
            || !declared_ok
        {
            return Err(unprocessable(MSG_INVALID_FILE));
        }
        let mut opts = self.opener_run(cancel);
        opts.max_output = MAX_FILE_BYTES as usize;
        run_git(
            self.dir.path(),
            &strings(&["cat-file", "blob", &entry.sha]),
            opts,
        )
        .await
    }

    async fn read_blobs(
        &self,
        entries: &[TreeEntry],
        cancel: &CancellationToken,
    ) -> Result<HashMap<String, Vec<u8>>, ScanError> {
        throw_if_cancelled(cancel)?;
        if self.is_released() || entries.len() > MAX_REPOSITORY_FILES {
            return Err(unprocessable(MSG_INVALID_BATCH));
        }
        let mut declared_total: u64 = 0;
        for entry in entries {
            let ok = is_lower_hex40(&entry.sha)
                && entry.type_ == "blob"
                && matches!(entry.mode.as_str(), "100644" | "100755")
                && entry.size.is_some_and(|size| size <= MAX_FILE_BYTES);
            if !ok {
                return Err(unprocessable(MSG_INVALID_BATCH));
            }
            if let Some(size) = entry.size {
                declared_total += size;
            }
        }
        if declared_total > MAX_REPOSITORY_BYTES {
            return Err(unprocessable(MSG_PACKAGE_LIMIT));
        }
        let mut unique: Vec<&TreeEntry> = Vec::new();
        let mut seen = std::collections::HashSet::new();
        for entry in entries {
            if seen.insert(entry.sha.clone()) {
                unique.push(entry);
            }
        }
        let mut out: HashMap<String, Vec<u8>> = HashMap::new();
        if unique.is_empty() {
            return Ok(out);
        }
        let mut input = String::new();
        for entry in &unique {
            input.push_str(&entry.sha);
            input.push('\n');
        }
        let mut opts = self.opener_run(cancel);
        opts.max_output = MAX_BATCH_OUTPUT;
        opts.input = Some(input.as_bytes());
        let bytes = run_git(self.dir.path(), &strings(&["cat-file", "--batch"]), opts).await?;
        let mut offset = 0usize;
        for entry in &unique {
            let Some(rel_newline) = bytes[offset..].iter().position(|b| *b == b'\n') else {
                return Err(unprocessable(MSG_BATCH_INCOMPLETE));
            };
            let newline = offset + rel_newline;
            if newline - offset > 80 {
                return Err(unprocessable(MSG_BATCH_INCOMPLETE));
            }
            let header = String::from_utf8_lossy(&bytes[offset..newline]).into_owned();
            let expected_size = entry.size.unwrap_or_default();
            if header != format!("{} blob {}", entry.sha, expected_size) {
                return Err(unprocessable(MSG_BATCH_INCOMPLETE));
            }
            let start = newline + 1;
            let end = start + expected_size as usize;
            if end >= bytes.len() || bytes[end] != b'\n' {
                return Err(unprocessable(MSG_BATCH_INCOMPLETE));
            }
            out.insert(entry.sha.clone(), bytes[start..end].to_vec());
            offset = end + 1;
        }
        if offset != bytes.len() {
            return Err(unprocessable(MSG_BATCH_INCOMPLETE));
        }
        Ok(out)
    }

    async fn release(&self) -> Result<(), ScanError> {
        if !self.released.swap(true, Ordering::SeqCst) {
            self.dir.remove_tree();
            self.dir.disarm();
        }
        Ok(())
    }
}

/// Open a git snapshot (E40-7..E40-10, E40-14): validate,
/// claim a download slot, charge `before_download` once,
/// then init/fetch/rev-parse/ls-tree in a fresh bare temp
/// repo. No cache (E40-7): every open fetches; `release()`
/// on the returned snapshot deletes the temp tree.
pub async fn open_git_skill_snapshot(
    input: OpenSnapshotInput,
    token: Option<&str>,
    opts: GitSnapshotOpenOptions,
) -> Result<Arc<dyn GitSkillSnapshot>, ScanError> {
    throw_if_cancelled(&opts.cancel)?;
    let (fetch_url, is_github_https) = validate_input(&input, opts.allow_file_protocol)?;
    let _slot = DownloadSlot::acquire()?;
    if let Some(before_download) = &opts.before_download {
        before_download()?;
    }
    let dir = TempDirGuard::create()?;
    let base = RunGit {
        cancel: &opts.cancel,
        on_download: opts.on_download.as_ref(),
        token: None,
        github_extra_header: false,
        allow_file_protocol: opts.allow_file_protocol,
        download: false,
        max_output: MAX_TREE_BYTES,
        input: None,
    };
    run_git(
        dir.path(),
        &strings(&["init", "--bare", "--quiet", "."]),
        base,
    )
    .await?;
    let pinned_sha = input.commit_sha.clone();
    if pinned_sha.is_none() && !is_hex40(&input.ref_) {
        let run = RunGit {
            token: None,
            github_extra_header: false,
            ..base
        };
        run_git(
            dir.path(),
            &strings(&["check-ref-format", "--branch", &input.ref_]),
            run,
        )
        .await?;
    }
    let fetch_ref = pinned_sha.clone().unwrap_or_else(|| input.ref_.clone());
    let mut fetch_args = strings(&[
        "-c",
        "fetch.unpackLimit=1",
        "fetch",
        "--depth=1",
        "--no-tags",
        "--no-recurse-submodules",
        "--no-auto-maintenance",
        "--progress",
        "--",
    ]);
    fetch_args.push(fetch_url.clone());
    fetch_args.push(fetch_ref);
    let fetch_run = RunGit {
        token,
        github_extra_header: is_github_https,
        download: true,
        ..base
    };
    run_git(dir.path(), &fetch_args, fetch_run).await?;
    let download_bytes =
        directory_bytes(dir.path()).map_err(|_| unprocessable(MSG_READ_DIR_FAILED))?;
    if download_bytes > MAX_DOWNLOAD_BYTES {
        return Err(unprocessable(MSG_DOWNLOAD_EXCEEDS));
    }
    let rev_run = RunGit {
        token: None,
        github_extra_header: false,
        ..base
    };
    let commit_raw = run_git(
        dir.path(),
        &strings(&["rev-parse", "--verify", "FETCH_HEAD^{commit}"]),
        rev_run,
    )
    .await?;
    let commit_sha = String::from_utf8_lossy(&commit_raw).trim().to_string();
    let pinned_ok = match &pinned_sha {
        Some(pinned) => commit_sha == pinned.to_lowercase(),
        None => true,
    };
    if !is_lower_hex40(&commit_sha) || !pinned_ok {
        return Err(unprocessable(MSG_COMMIT_MISMATCH));
    }
    let tree_arg = format!("{commit_sha}^{{tree}}");
    let tree_raw = run_git(
        dir.path(),
        &strings(&["rev-parse", "--verify", &tree_arg]),
        rev_run,
    )
    .await?;
    let tree_sha = String::from_utf8_lossy(&tree_raw).trim().to_string();
    if !is_lower_hex40(&tree_sha) {
        return Err(unprocessable(MSG_NO_TREE));
    }
    let tree_bytes = run_git(
        dir.path(),
        &strings(&["ls-tree", "-r", "-l", "-z", "--full-tree", &commit_sha]),
        rev_run,
    )
    .await?;
    let entries = parse_tree(&tree_bytes)?;
    Ok(Arc::new(BareRepoSnapshot {
        commit_sha,
        tree_sha,
        download_bytes,
        entries,
        dir,
        allow_file_protocol: opts.allow_file_protocol,
        released: AtomicBool::new(false),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn bounded_join_returns_prompt_value() {
        let mut task = tokio::spawn(async { 42u8 });
        assert_eq!(
            join_pump_bounded(&mut task, Duration::from_secs(2)).await,
            Some(42)
        );
    }

    #[tokio::test]
    async fn bounded_join_aborts_hung_pump_within_grace() {
        let mut task = tokio::spawn(async { std::future::pending::<u8>().await });
        let start = std::time::Instant::now();
        let joined = join_pump_bounded(&mut task, Duration::from_millis(50)).await;
        assert_eq!(joined, None);
        assert!(
            start.elapsed() < Duration::from_secs(2),
            "bounded join must return promptly, took {:?}",
            start.elapsed()
        );
        // The hung pump must have been aborted, not leaked:
        // awaiting its handle now resolves promptly as an
        // abort error instead of pending forever.
        match tokio::time::timeout(Duration::from_secs(2), &mut task).await {
            Ok(Ok(_)) => panic!("aborted pump must not produce a value"),
            Ok(Err(_)) => {}
            Err(_) => panic!("aborted pump did not finish"),
        }
    }

    #[cfg(unix)]
    #[test]
    fn temp_dir_created_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let guard = TempDirGuard::create().expect("temp dir creates");
        let mode = std::fs::metadata(guard.path())
            .expect("temp dir metadata")
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o700);
    }
}
