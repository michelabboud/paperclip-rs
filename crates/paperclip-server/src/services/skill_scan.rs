//! Phase 37 DL-A scan core: trait seams + pure scan port +
//! inspection + scan limiter, against FAKE reader/snapshot/
//! audit only in tests (zero network/git/process). Contract
//! `docs/plans/2026-12-09-phase37-contract.md` section 3;
//! upstream bodies: `github-skill-source.ts` (scan core),
//! `skill-package-inspection.ts`, `skill-snapshot.ts`,
//! `skill-source-git-snapshot.ts:11-25` (trait shapes),
//! `skill-source-scan-limit.ts`, `skill-repository-package.ts`,
//! `skill-repository-dependencies.ts`, `classifyInventoryKind`
//! (`company-skills.ts:759-797`), `portable-path.ts`.
//!
//! Recorded divergences: byte order instead of JS
//! `localeCompare` for root sorting (E37-10 note); frontmatter
//! is the scalar subset only (E37-8); scan does NOT compare
//! snapshot sha vs resolved sha (upstream parity `:91-97`);
//! real HTTP/git/audit delegates are DL-D; the snapshot hash
//! is pinned in Phase 38 (byte order, contract section 4).
//! Publish/create wiring is NOT here (DL-B `skill_publish`).

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use base64::Engine as _;
use serde_json::Value;
use sha2::{Digest, Sha256};
use tokio_util::sync::CancellationToken;

pub const MAX_FILE_BYTES: u64 = 1024 * 1024;
pub const MAX_SCAN_BYTES: u64 = 100 * 1024 * 1024;
pub const MAX_SCAN_PACKAGES: usize = 1_000;
pub const MAX_SCAN_FILES: usize = 10_000;
pub const MAX_REPOSITORY_FILES: usize = 9_990;
pub const MAX_REPOSITORY_BYTES: u64 = 61 * 1024 * 1024;
pub const REPOSITORY_CONTENT_DIR: &str = ".paperclip-repository";
const MAX_INDEX_PATHS: usize = 100_000;
const FALLBACK_WARNING: &str = "Only skill folders were included because the repository and its referenced files exceed the supported package size. Missing references are listed below.";
const SUBSET_WARNING: &str = "Only skill folders and referenced files were included because the repository exceeds the supported package size.";

/// Error taxonomy (E37-5). HTTP mapping is DL-C; DL-A
/// asserts variants + verbatim messages.
#[derive(Debug)]
pub enum ScanError {
    Unprocessable(String),
    /// Display keeps the `Repository package exceeds`
    /// prefix; fallback dispatches on this variant.
    RepositoryPackageExceeds(String),
    TooManyRequests {
        msg: String,
        code: String,
        retry_after_seconds: u64,
    },
    Cancelled,
    /// HTTP 404 from the GitHub API (E39-9): `api_path`
    /// impls return this so callers can distinguish a
    /// missing resource (ref-probe continuation, 422
    /// mapping) from a provider failure (500).
    NotFound(String),
    Provider(String),
    Deferred,
    /// Plain (non-422) upstream `Error('Invalid skill
    /// file path')` from `assertSkillSnapshotPath`.
    InvalidPath(String),
    /// Provider HTTP failure with its status (W3-31 S4,
    /// upstream `details.status`): sanitized message +
    /// stable code + optional retry delay, verbatim table.
    Http {
        status: u16,
        code: String,
        message: String,
        retry_after_ms: Option<i64>,
    },
}

impl std::fmt::Display for ScanError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ScanError::Unprocessable(m)
            | ScanError::RepositoryPackageExceeds(m)
            | ScanError::NotFound(m)
            | ScanError::Provider(m)
            | ScanError::InvalidPath(m) => write!(f, "{m}"),
            ScanError::TooManyRequests { msg, .. } => write!(f, "{msg}"),
            ScanError::Http { message, .. } => write!(f, "{message}"),
            ScanError::Cancelled => write!(f, "The operation was cancelled."),
            ScanError::Deferred => {
                write!(f, "GitHub skill source reading is deferred pending DL-D")
            }
        }
    }
}

impl std::error::Error for ScanError {}

impl ScanError {
    /// Provider HTTP status when carried (W3-31 S4):
    /// `Http` verbatim; legacy variants map their implied
    /// status (404 / 429) for the fallthrough predicates.
    pub fn status(&self) -> Option<u16> {
        match self {
            ScanError::Http { status, .. } => Some(*status),
            ScanError::NotFound(_) => Some(404),
            ScanError::TooManyRequests { .. } => Some(429),
            _ => None,
        }
    }
}

fn unprocessable(msg: &str) -> ScanError {
    ScanError::Unprocessable(msg.to_string())
}

fn repo_exceeds(msg: &str) -> ScanError {
    ScanError::RepositoryPackageExceeds(msg.to_string())
}

pub fn throw_if_cancelled(cancel: &CancellationToken) -> Result<(), ScanError> {
    if cancel.is_cancelled() {
        Err(ScanError::Cancelled)
    } else {
        Ok(())
    }
}

/// Mirrors `GitSkillTreeEntry`
/// (`skill-source-git-snapshot.ts:11`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TreeEntry {
    pub path: String,
    pub type_: String,
    pub mode: String,
    pub sha: String,
    pub size: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DownloadProgress {
    pub stage: String,
    pub percent: u64,
    pub received_bytes: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenSnapshotInput {
    pub repository_url: String,
    pub ref_: String,
    pub commit_sha: Option<String>,
}

pub struct SnapshotOptions {
    pub cancel: CancellationToken,
    pub on_download: Option<Arc<dyn Fn(DownloadProgress) + Send + Sync>>,
}

/// The lists GitHub keeps for whoever signed in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AccountList {
    /// What a personal token reaches.
    Repositories,
    /// Where the app of a sign-in is installed.
    Installations,
    /// What a sign-in reaches of one installation.
    OfInstallation(u64),
}

impl AccountList {
    pub fn path(self) -> String {
        match self {
            Self::Repositories => "/user/repos".to_owned(),
            Self::Installations => "/user/installations".to_owned(),
            Self::OfInstallation(id) => format!("/user/installations/{id}/repositories"),
        }
    }

    /// Where the rows are, when they are not the whole answer.
    pub fn rows(self) -> Option<&'static str> {
        match self {
            Self::Repositories => None,
            Self::Installations => Some("installations"),
            Self::OfInstallation(_) => Some("repositories"),
        }
    }
}

/// `GitHubRead` seam (`github-skill-source.ts:13-19`):
/// a callable apiPath reader plus snapshot opening.
/// `grant_id` is carried, never read by scan.
/// Put external diagnostics in `ScanError::Provider` or `ScanError::NotFound`.
/// Validation and package-limit errors carry messages intended for clients.
#[async_trait]
pub trait GitHubRead: Send + Sync {
    async fn api_path(
        &self,
        api_path: &str,
        cancel: &CancellationToken,
    ) -> Result<Value, ScanError>;
    /// One page of what a sign-in reaches, and whether another follows.
    async fn account_page(
        &self,
        list: AccountList,
        page: u32,
        cancel: &CancellationToken,
    ) -> Result<(Value, bool), ScanError> {
        let path = format!("{}?per_page=100&page={page}", list.path());
        let value = self.api_path(&path, cancel).await?;
        let next = value.as_array().is_some_and(|rows| rows.len() >= 100);
        Ok((value, next))
    }
    async fn open_snapshot(
        &self,
        input: OpenSnapshotInput,
        opts: SnapshotOptions,
    ) -> Result<Arc<dyn GitSkillSnapshot>, ScanError>;
    fn connection_id(&self) -> Option<&str> {
        None
    }
    fn grant_id(&self) -> Option<&str> {
        None
    }
    async fn with_scan(
        &self,
        op: futures::future::BoxFuture<'_, Result<ScannedSkillSource, ScanError>>,
    ) -> Result<ScannedSkillSource, ScanError> {
        op.await
    }
}

/// `GitSkillSnapshot` trait (`skill-source-git-snapshot.ts:12-20`).
/// `has_read_blobs` mirrors the upstream optional `readBlobs`.
#[async_trait]
pub trait GitSkillSnapshot: Send + Sync {
    fn commit_sha(&self) -> &str;
    fn tree_sha(&self) -> Option<&str> {
        None
    }
    fn download_bytes(&self) -> Option<u64> {
        None
    }
    fn entries(&self) -> &[TreeEntry];
    fn has_read_blobs(&self) -> bool {
        true
    }
    async fn read_blob(
        &self,
        e: &TreeEntry,
        cancel: &CancellationToken,
    ) -> Result<Vec<u8>, ScanError>;
    /// A file that is larger than one of a skill may be.
    async fn read_large(
        &self,
        e: &TreeEntry,
        cancel: &CancellationToken,
    ) -> Result<Vec<u8>, ScanError> {
        self.read_blob(e, cancel).await
    }
    async fn read_blobs(
        &self,
        es: &[TreeEntry],
        cancel: &CancellationToken,
    ) -> Result<HashMap<String, Vec<u8>>, ScanError> {
        let mut out = HashMap::new();
        for e in es {
            throw_if_cancelled(cancel)?;
            let bytes = self.read_blob(e, cancel).await?;
            // Declared size may lie: oversize-actual blobs are
            // dropped here so they never enter the scan blob
            // cache (consumers re-read on miss and exclude).
            if bytes.len() as u64 <= MAX_FILE_BYTES {
                out.insert(e.sha.clone(), bytes);
            }
        }
        Ok(out)
    }
    async fn release(&self) -> Result<(), ScanError>;
}

/// Audit seam (E37-9); DL-A ships test fakes only.
#[async_trait]
pub trait SkillAudit: Send + Sync {
    /// Findings may be shown to users. Report repository paths and safe diagnostics.
    async fn audit(&self, files: &[InventoryFile], require_entrypoint: bool) -> Vec<AuditFinding>;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuditSeverity {
    Warning,
    Error,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuditFinding {
    pub code: String,
    pub severity: AuditSeverity,
    pub message: String,
    pub path: Option<String>,
}

/// Reader bundle injected through `AppState` (E39-1):
/// handlers thread `&*state.skill_scan.github` /
/// `&*state.skill_scan.audit` into scan calls. Tests
/// assign fakes by mutating the `AppState` field after
/// `AppState::new`.
pub struct SkillScanReaders {
    pub github: Arc<dyn GitHubRead>,
    pub audit: Arc<dyn SkillAudit>,
}

impl SkillScanReaders {
    /// Production placeholder until DL-D wires real
    /// readers: every scan fails loudly with a deferred error.
    pub fn deferred() -> Self {
        SkillScanReaders {
            github: Arc::new(DeferredGitHubRead),
            audit: Arc::new(DeferredSkillAudit),
        }
    }
}

/// Deferred production reader (E39-1): fails every
/// `api_path`/`open_snapshot` loud; `with_scan` keeps
/// the trait default pass-through. DL-D replaces this
/// slot together with a real audit delegate.
pub struct DeferredGitHubRead;

#[async_trait]
impl GitHubRead for DeferredGitHubRead {
    async fn api_path(
        &self,
        _api_path: &str,
        _cancel: &CancellationToken,
    ) -> Result<Value, ScanError> {
        Err(ScanError::Deferred)
    }

    async fn open_snapshot(
        &self,
        _input: OpenSnapshotInput,
        _opts: SnapshotOptions,
    ) -> Result<Arc<dyn GitSkillSnapshot>, ScanError> {
        Err(ScanError::Deferred)
    }
}

/// Empty-findings audit (E39-1): unreachable in
/// production until DL-D, because the deferred reader
/// fails every scan before audit matters.
pub struct DeferredSkillAudit;

#[async_trait]
impl SkillAudit for DeferredSkillAudit {
    async fn audit(
        &self,
        _files: &[InventoryFile],
        _require_entrypoint: bool,
    ) -> Vec<AuditFinding> {
        Vec::new()
    }
}

/// `CompanySkillVersionFileInventoryEntry` (shared
/// `company-skill.ts:25-34`): `encoding` None = utf8 (the
/// upstream field is omitted for text), `executable` false
/// = omitted upstream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InventoryFile {
    pub path: String,
    pub kind: String,
    pub content: String,
    pub encoding: Option<String>,
    pub executable: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InspectionFile {
    pub path: String,
    pub kind: String,
    pub size_bytes: u64,
    pub encoding: String,
    pub executable: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackageReference {
    pub from_path: String,
    pub target: String,
    pub resolved_path: String,
    pub kind: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkillPackageInspection {
    pub commit_sha: Option<String>,
    pub files: Vec<InspectionFile>,
    pub requirements: Option<String>,
    pub references: Vec<PackageReference>,
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkillCandidate {
    pub path: String,
    pub name: String,
    pub description: Option<String>,
    pub file_count: usize,
    pub error: Option<String>,
    pub warnings: Vec<String>,
    pub inspection: SkillPackageInspection,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredSkill {
    pub path: String,
    pub name: String,
    pub description: Option<String>,
    pub file_count: usize,
    pub error: Option<String>,
    pub warnings: Vec<String>,
    pub inspection: SkillPackageInspection,
    pub files: Vec<InventoryFile>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepositoryPackage {
    pub files: Vec<InspectionFile>,
    pub requirements: Option<String>,
    pub skill_paths: Option<Vec<String>>,
    pub error: Option<String>,
    pub warnings: Vec<String>,
}

/// `ScannedSkillSource` (`github-skill-source.ts:21`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScannedSkillSource {
    pub tree_sha: Option<String>,
    pub download_bytes: Option<u64>,
    pub scan_bytes: u64,
    pub repository_subset: Option<bool>,
    pub package_mode: Option<PackageMode>,
    pub repository_package: Option<RepositoryPackage>,
    pub repository_files: Option<Vec<InventoryFile>>,
    pub connection_id: Option<String>,
    pub repository_id: String,
    pub repository_url: String,
    pub full_name: String,
    pub tracking_ref: String,
    pub commit_sha: String,
    pub default_branch: String,
    pub candidates: Vec<SkillCandidate>,
    pub warnings: Vec<String>,
    pub skills: Vec<DiscoveredSkill>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PackageMode {
    Skills,
    Repository,
}

/// `SkillScanInput` (`github-skill-source.ts:41`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ScanInput {
    pub package_mode: Option<PackageMode>,
    pub repository_url: String,
    pub tracking_ref: Option<String>,
    pub commit_sha: Option<String>,
    pub only_skill_path: Option<String>,
}

/// `SkillScanOptions` (`:33-39`); progress is reported
/// synchronously (`Fn`) in this port.
#[derive(Clone)]
pub struct ScanOptions {
    pub cancel: CancellationToken,
    pub on_progress: Option<Arc<dyn Fn(ScanUpdate) + Send + Sync>>,
    pub retain_files: bool,
    pub repository_subset: bool,
}

impl Default for ScanOptions {
    fn default() -> Self {
        ScanOptions {
            cancel: CancellationToken::new(),
            on_progress: None,
            retain_files: true,
            repository_subset: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScanProgress {
    pub phase: String,
    pub download: Option<DownloadProgress>,
    pub total_skills: Option<usize>,
    pub checked_skills: usize,
    pub current_path: Option<String>,
    pub checked_files: usize,
    pub total_files: Option<usize>,
}

impl Default for ScanProgress {
    fn default() -> Self {
        ScanProgress {
            phase: "connecting".to_string(),
            download: None,
            total_skills: None,
            checked_skills: 0,
            current_path: None,
            checked_files: 0,
            total_files: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CandidateSummary {
    pub path: String,
    pub name: String,
    pub description: Option<String>,
    pub file_count: usize,
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScanUpdate {
    Progress(ScanProgress),
    Candidate(CandidateSummary),
}

// ---- Hand-rolled posix path helpers (no host semantics) ----

pub fn posix_dirname(path: &str) -> String {
    if path.is_empty() {
        return ".".to_string();
    }
    let trimmed = path.trim_end_matches('/');
    if trimmed.is_empty() {
        return "/".to_string();
    }
    match trimmed.rfind('/') {
        None => ".".to_string(),
        Some(0) => "/".to_string(),
        Some(idx) => {
            let dir = trimmed[..idx].trim_end_matches('/');
            if dir.is_empty() {
                "/".to_string()
            } else {
                dir.to_string()
            }
        }
    }
}

pub fn posix_basename(path: &str) -> String {
    let trimmed = path.trim_end_matches('/');
    if trimmed.is_empty() {
        return String::new();
    }
    match trimmed.rfind('/') {
        Some(idx) => trimmed[idx + 1..].to_string(),
        None => trimmed.to_string(),
    }
}

pub fn posix_normalize(path: &str) -> String {
    let is_abs = path.starts_with('/');
    let mut parts: Vec<&str> = Vec::new();
    for seg in path.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                if matches!(parts.last(), Some(&last) if last != "..") {
                    parts.pop();
                } else if !is_abs {
                    parts.push("..");
                }
            }
            other => parts.push(other),
        }
    }
    let mut out = if is_abs {
        "/".to_string()
    } else {
        String::new()
    };
    out.push_str(&parts.join("/"));
    if out.is_empty() { ".".to_string() } else { out }
}

pub fn posix_join(parts: &[&str]) -> String {
    posix_normalize(&parts.join("/"))
}

pub fn posix_relative(from: &str, to: &str) -> String {
    let norm = |p: &str| -> Vec<String> {
        let n = posix_normalize(p);
        if n == "." || n == "/" {
            Vec::new()
        } else {
            n.split('/')
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .collect()
        }
    };
    let from_parts = norm(from);
    let to_parts = norm(to);
    let mut common = 0;
    while common < from_parts.len()
        && common < to_parts.len()
        && from_parts[common] == to_parts[common]
    {
        common += 1;
    }
    let mut out: Vec<String> = vec!["..".to_string(); from_parts.len() - common];
    out.extend(to_parts[common..].iter().cloned());
    out.join("/")
}

fn is_regular_mode(mode: &str) -> bool {
    matches!(mode, "100644" | "100755")
}

fn is_skill_md_path(path: &str) -> bool {
    posix_basename(path).eq_ignore_ascii_case("SKILL.md")
}

fn is_valid_commit_sha(value: &str) -> bool {
    value.len() == 40 && value.chars().all(|c| c.is_ascii_hexdigit())
}

fn dedup_preserve(items: Vec<String>) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for item in items {
        if seen.insert(item.clone()) {
            out.push(item);
        }
    }
    out
}

// ---- Snapshot file helpers (`skill-snapshot.ts:7-28`) ----

/// `assertSkillSnapshotPath`: plain error, not 422.
pub fn assert_skill_snapshot_path(value: &str) -> Result<(), ScanError> {
    let drive = value.len() >= 2
        && value.as_bytes()[0].is_ascii_alphabetic()
        && value.as_bytes()[1] == b':';
    let bad_segment = value
        .split('/')
        .any(|part| part.is_empty() || part == "." || part == "..");
    if value.is_empty()
        || value.starts_with('/')
        || value.contains('\\')
        || value.contains('\0')
        || drive
        || bad_segment
    {
        return Err(ScanError::InvalidPath(
            "Invalid skill file path".to_string(),
        ));
    }
    Ok(())
}

pub fn skill_file_bytes(file: &InventoryFile) -> Vec<u8> {
    if file.encoding.as_deref() == Some("base64") {
        base64::engine::general_purpose::STANDARD
            .decode(file.content.as_bytes())
            .unwrap_or_default()
    } else {
        file.content.as_bytes().to_vec()
    }
}

/// `skillSnapshotHash` (`skill-snapshot.ts:16-23`), byte-order
/// pin (Phase 38 contract section 4, E38-9): files sorted by
/// path in Rust `str` (UTF-8 byte) order via a stable sort,
/// so the result is input-order-insensitive incl. duplicate
/// paths. Per file: the compact JSON
/// `[path, Boolean(executable), byteLen]` (serde_json matches
/// JS `JSON.stringify` incl. quote/unicode escaping, V5/V6)
/// as UTF-8, then the raw `skill_file_bytes`. No separator;
/// `kind` is excluded. The localeCompare divergence from
/// upstream is recorded in the contract section 4 decision.
pub fn skill_snapshot_hash(files: &[InventoryFile]) -> String {
    let mut sorted: Vec<&InventoryFile> = files.iter().collect();
    sorted.sort_by(|a, b| a.path.cmp(&b.path));
    let mut hasher = Sha256::new();
    for file in sorted {
        let bytes = skill_file_bytes(file);
        let header = serde_json::to_string(&(&file.path, file.executable, bytes.len()))
            .expect("string/bool/usize tuple serializes");
        hasher.update(header.as_bytes());
        hasher.update(&bytes);
    }
    let digest = hasher.finalize();
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

/// `snapshotFile`: NUL or non-UTF8-roundtrip => base64.
pub fn snapshot_file(path: &str, kind: &str, bytes: &[u8], executable: bool) -> InventoryFile {
    let binary = bytes.contains(&0) || std::str::from_utf8(bytes).is_err();
    if binary {
        InventoryFile {
            path: path.to_string(),
            kind: kind.to_string(),
            content: base64::engine::general_purpose::STANDARD.encode(bytes),
            encoding: Some("base64".to_string()),
            executable,
        }
    } else {
        InventoryFile {
            path: path.to_string(),
            kind: kind.to_string(),
            // from_utf8 checked above
            content: std::str::from_utf8(bytes).unwrap_or_default().to_string(),
            encoding: None,
            executable,
        }
    }
}

/// `normalizePortablePath` (`portable-path.ts:1-11`).
pub fn normalize_portable_path(input: &str) -> String {
    let replaced = input.replace('\\', "/");
    let stripped = replaced.trim_start_matches("./").trim_start_matches('/');
    let mut parts: Vec<&str> = Vec::new();
    for segment in stripped.split('/') {
        match segment {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            other => parts.push(other),
        }
    }
    parts.join("/")
}

/// `classifyInventoryKind` (`company-skills.ts:759-797`).
pub fn classify_inventory_kind(relative_path: &str) -> String {
    let mut normalized = normalize_portable_path(relative_path).to_lowercase();
    while let Some(rest) = normalized.strip_prefix(&format!("{REPOSITORY_CONTENT_DIR}/")) {
        normalized = rest.to_string();
    }
    if normalized.ends_with("/skill.md") || normalized == "skill.md" {
        return "skill".to_string();
    }
    let file_name = posix_basename(&normalized);
    let font_exts = [".ttf", ".otf", ".woff2", ".woff", ".eot"];
    if font_exts.iter().any(|ext| file_name.ends_with(ext)) {
        return "asset".to_string();
    }
    let script_exts = [".sh", ".js", ".mjs", ".cjs", ".ts", ".py", ".rb", ".bash"];
    if script_exts.iter().any(|ext| file_name.ends_with(ext)) {
        return "script".to_string();
    }
    if normalized.starts_with("scripts/") {
        return "script".to_string();
    }
    if normalized.starts_with("references/") {
        return "reference".to_string();
    }
    if normalized.starts_with("assets/") {
        return "asset".to_string();
    }
    if normalized.ends_with(".md") {
        return "markdown".to_string();
    }
    let asset_exts = [".png", ".jpg", ".jpeg", ".gif", ".svg", ".webp", ".pdf"];
    if asset_exts.iter().any(|ext| file_name.ends_with(ext)) {
        return "asset".to_string();
    }
    "other".to_string()
}

// ---- Frontmatter scalar subset (E37-8) ----

/// A text over several lines, which `>` or `|` announces: the lines `after` it
/// that are indented. None when `raw` is something else.
pub(crate) fn block_scalar<'a>(raw: &str, after: impl Iterator<Item = &'a str>) -> Option<String> {
    let mark = raw.trim();
    let joint = match mark.trim_end_matches(['-', '+']) {
        ">" => " ",
        "|" => "\n",
        _ => return None,
    };
    let lines = after.take_while(|line| line.starts_with([' ', '\t']) || line.trim().is_empty());
    let lines: Vec<_> = lines.map(str::trim).collect();
    Some(lines.join(joint).trim().to_owned())
}

/// Scalar subset only: plain / single-quoted /
/// double-quoted scalars and texts over several lines in the leading `---`
/// block. Nesting diverges (recorded).
pub fn parse_frontmatter(content: &str) -> HashMap<String, String> {
    let mut out: HashMap<String, String> = HashMap::new();
    let mut lines = content.lines();
    match lines.next() {
        Some(first) if first.trim_end() == "---" => {}
        _ => return out,
    }
    let mut closed = false;
    while let Some(line) = lines.next() {
        if line.trim_end() == "---" {
            closed = true;
            break;
        }
        if line.starts_with([' ', '\t']) || line.trim().is_empty() {
            continue;
        }
        let Some(colon) = line.find(':') else {
            continue;
        };
        let key = line[..colon].trim();
        if key.is_empty()
            || !key
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
        {
            continue;
        }
        let raw = line[colon + 1..].trim();
        if let Some(text) = block_scalar(raw, lines.clone()) {
            out.insert(key.to_string(), text);
            continue;
        }
        let quoted = (raw.starts_with('\'') && raw.ends_with('\''))
            || (raw.starts_with('"') && raw.ends_with('"'));
        let value = parse_scalar(raw);
        // Upstream typeof guards reject non-string scalars
        // (numbers/booleans/null/dates parse as such in YAML).
        if !quoted && is_yaml_non_string_plain(&value) {
            continue;
        }
        // Duplicate keys: last wins (YAML/upstream).
        out.insert(key.to_string(), value);
    }
    if closed { out } else { HashMap::new() }
}

fn parse_scalar(raw: &str) -> String {
    if raw.len() >= 2 && raw.starts_with('\'') && raw.ends_with('\'') {
        return raw[1..raw.len() - 1].replace("''", "'");
    }
    if raw.len() >= 2 && raw.starts_with('"') && raw.ends_with('"') {
        let inner = &raw[1..raw.len() - 1];
        let mut out = String::new();
        let mut chars = inner.chars();
        while let Some(c) = chars.next() {
            if c == '\\' {
                match chars.next() {
                    Some('n') => out.push('\n'),
                    Some('t') => out.push('\t'),
                    Some('r') => out.push('\r'),
                    Some(other) => out.push(other),
                    None => out.push('\\'),
                }
            } else {
                out.push(c);
            }
        }
        return out;
    }
    // Plain scalars: a space-led `#` starts a comment.
    match raw.find(" #") {
        Some(idx) => raw[..idx].trim_end().to_string(),
        None => raw.to_string(),
    }
}

/// YAML plain scalars that parse as non-strings upstream
/// (booleans, null, numbers, dates) — the candidate
/// typeof guards then treat the key as absent.
fn is_yaml_non_string_plain(value: &str) -> bool {
    let lower = value.to_ascii_lowercase();
    if matches!(lower.as_str(), "true" | "false" | "null" | "~") {
        return true;
    }
    let bytes = value.as_bytes();
    // ISO date prefix (js-yaml timestamps become Date).
    if bytes.len() >= 10
        && bytes[4] == b'-'
        && bytes[7] == b'-'
        && bytes[..10]
            .iter()
            .enumerate()
            .all(|(i, b)| i == 4 || i == 7 || b.is_ascii_digit())
    {
        return true;
    }
    value.parse::<f64>().is_ok()
        && value
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_digit() || c == '-' || c == '+')
}

/// `encodeURIComponent` set.
pub fn encode_uri_component(value: &str) -> String {
    let mut out = String::new();
    for &b in value.as_bytes() {
        let unreserved = b.is_ascii_alphanumeric()
            || matches!(
                b,
                b'-' | b'_' | b'.' | b'!' | b'~' | b'*' | b'\'' | b'(' | b')'
            );
        if unreserved {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// `decodeURIComponent`: malformed escapes or invalid
/// UTF-8 reject (caller skips the reference).
pub fn decode_uri_component(value: &str) -> Option<String> {
    let bytes = value.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hex = value.get(i + 1..i + 3)?;
            if !hex.bytes().all(|byte| byte.is_ascii_hexdigit()) {
                return None;
            }
            let byte = u8::from_str_radix(hex, 16).ok()?;
            out.push(byte);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

// ---- Package inspection (`skill-package-inspection.ts`) ----

fn strip_fenced_blocks(text: &str) -> String {
    let lines: Vec<&str> = text.split('\n').collect();
    let mut out: Vec<&str> = Vec::new();
    let mut i = 0;
    while i < lines.len() {
        let line = lines[i];
        let trimmed = line.trim_start_matches([' ', '\t']);
        let fence_char = if trimmed.starts_with("```") {
            Some('`')
        } else if trimmed.starts_with("~~~") {
            Some('~')
        } else {
            None
        };
        if let Some(fc) = fence_char {
            let run_len = trimmed.chars().take_while(|c| *c == fc).count();
            let fence = &trimmed[..run_len];
            let mut found = None;
            let mut j = i + 1;
            while j < lines.len() {
                if lines[j].trim_matches([' ', '\t', '\r']) == fence {
                    found = Some(j);
                    break;
                }
                j += 1;
            }
            if let Some(j) = found {
                i = j + 1;
                continue;
            }
        }
        out.push(line);
        i += 1;
    }
    out.join("\n")
}

fn strip_prose_code(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'`' {
            let start = i;
            while i < bytes.len() && bytes[i] == b'`' {
                i += 1;
            }
            let run = &text[start..i];
            match text[i..].find(run) {
                Some(pos) => {
                    i = i + pos + run.len();
                }
                None => out.push_str(run),
            }
        } else {
            let ch = text[i..].chars().next().unwrap_or('\0');
            out.push(ch);
            i += ch.len_utf8().max(1);
        }
    }
    out
}

fn parse_dest(s: &str) -> Option<(String, usize)> {
    if let Some(rest) = s.strip_prefix('<') {
        let end = rest.find(['>', '\n'])?;
        if rest.as_bytes()[end] != b'>' {
            return None;
        }
        Some((rest[..end].to_string(), end + 2))
    } else {
        let end = s
            .find(|c: char| c.is_whitespace() || c == ')')
            .unwrap_or(s.len());
        if end == 0 {
            None
        } else {
            Some((s[..end].to_string(), end))
        }
    }
}

fn at_line_start(text: &str, upto: usize) -> bool {
    let before = &text[..upto];
    let line_begin = before.rfind('\n').map(|p| p + 1).unwrap_or(0);
    before[line_begin..]
        .chars()
        .all(|c| c == ' ' || c == '\t' || c == '\r')
}

fn extract_link_targets(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] != b'[' {
            i += text[i..].chars().next().map_or(1, |c| c.len_utf8());
            continue;
        }
        let inner = &text[i + 1..];
        let close_rel = inner.find([']', '\n']);
        let Some(close_rel) = close_rel.filter(|p| inner.as_bytes()[*p] == b']') else {
            i += 1;
            continue;
        };
        let after = i + 1 + close_rel + 1;
        if text[after..].starts_with('(') {
            if let Some((target, consumed)) = parse_dest(&text[after + 1..]) {
                out.push(target);
                i = after + 1 + consumed;
                continue;
            }
        } else if at_line_start(text, i) && text[after..].starts_with(':') {
            let rest = &text[after + 1..];
            let skipped = rest.len() - rest.trim_start_matches(|c: char| c.is_whitespace()).len();
            if let Some((target, consumed)) = parse_dest(&rest[skipped..]) {
                out.push(target);
                i = after + 1 + skipped + consumed;
                continue;
            }
        }
        i = after;
    }
    out
}

fn is_resource_target(target: &str) -> bool {
    let Some(dot) = target.rfind('.') else {
        return false;
    };
    let (pre, ext) = (&target[..dot], &target[dot + 1..]);
    if ext.is_empty() || ext.chars().count() > 12 {
        return false;
    }
    let mut ext_chars = ext.chars();
    if !ext_chars.next().is_some_and(|c| c.is_ascii_alphabetic()) {
        return false;
    }
    if !ext_chars.all(|c| c.is_ascii_alphanumeric()) {
        return false;
    }
    // Upstream regex carries /i: the named prefixes
    // match case-insensitively (`References/x.md` counts).
    let rest = ["./", "../", "references/", "scripts/", "assets/"]
        .iter()
        .find_map(|p| {
            pre.get(..p.len())
                .filter(|head| head.eq_ignore_ascii_case(p))
                .map(|_| &pre[p.len()..])
        });
    let Some(rest) = rest else {
        return false;
    };
    !rest.is_empty()
        && pre
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-' | '/'))
}

fn extract_code_resources(text: &str) -> Vec<(String, bool)> {
    let mut out = Vec::new();
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] != b'`' {
            i += text[i..].chars().next().map_or(1, |c| c.len_utf8());
            continue;
        }
        let prev_ok = i == 0 || bytes[i - 1] != b'`';
        let next_ok = bytes.get(i + 1).is_some_and(|b| *b != b'`');
        if !prev_ok || !next_ok {
            i += 1;
            continue;
        }
        let rest = &text[i + 1..];
        let close = rest.find(['`', '\n']);
        match close.filter(|p| rest.as_bytes()[*p] == b'`') {
            Some(p) if p > 0 => {
                if bytes.get(i + 1 + p + 1).is_none_or(|b| *b != b'`') {
                    let target = &rest[..p];
                    if is_resource_target(target) {
                        let root_relative = !target.starts_with('.');
                        out.push((target.to_string(), root_relative));
                    }
                }
                i = i + 1 + p + 1;
            }
            _ => {
                i += 1;
            }
        }
    }
    out
}

/// `referencesIn` (`skill-package-inspection.ts:7-23`):
/// fenced blocks stripped, prose code stripped for links,
/// resources read from the fence-stripped text.
fn references_in(markdown: &str) -> Vec<(String, bool)> {
    let text = strip_fenced_blocks(markdown);
    let prose = strip_prose_code(&text);
    let mut out: Vec<(String, bool)> = extract_link_targets(&prose)
        .into_iter()
        .map(|t| (t, false))
        .collect();
    out.extend(extract_code_resources(&text));
    out
}

/// `indexSkillPackagePaths` (`:26-42`); 100k cap -> 422.
pub fn index_skill_package_paths<'a>(
    paths: impl Iterator<Item = &'a str>,
) -> Result<HashSet<String>, ScanError> {
    let mut result: HashSet<String> = HashSet::new();
    let add = |value: &str, result: &mut HashSet<String>| -> Result<(), ScanError> {
        result.insert(value.to_string());
        if result.len() > MAX_INDEX_PATHS {
            return Err(unprocessable(
                "Repository exceeds the 100,000 path scan limit.",
            ));
        }
        Ok(())
    };
    for file in paths {
        add(file, &mut result)?;
        let mut parent = posix_dirname(file);
        while parent != "." && parent != "/" && !result.contains(&parent) {
            add(&parent.clone(), &mut result)?;
            parent = posix_dirname(&parent);
        }
    }
    if !result.is_empty() {
        add(".", &mut result)?;
    }
    Ok(result)
}

fn has_scheme_or_anchor(target: &str) -> bool {
    if target.starts_with('/') || target.starts_with('#') {
        return true;
    }
    let bytes = target.as_bytes();
    if bytes.is_empty() || !bytes[0].is_ascii_alphabetic() {
        return false;
    }
    let mut i = 1;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b':' {
            return true;
        }
        if b.is_ascii_alphanumeric() || matches!(b, b'+' | b'.' | b'-') {
            i += 1;
        } else {
            return false;
        }
    }
    false
}

/// `inspectSkillPackage` (`skill-package-inspection.ts:44-79`).
#[allow(clippy::too_many_arguments)]
pub fn inspect_skill_package(
    skill_path: &str,
    files: &[InventoryFile],
    repository_paths: &HashSet<String>,
    frontmatter: &HashMap<String, String>,
    findings: &[AuditFinding],
    included_paths: Option<&HashSet<String>>,
) -> SkillPackageInspection {
    let root = posix_dirname(skill_path);
    let owned_in_package;
    let in_package: &HashSet<String> = match included_paths {
        Some(p) => p,
        None => {
            let mapped: Vec<String> = files
                .iter()
                .map(|f| {
                    if f.path == "SKILL.md" {
                        skill_path.to_string()
                    } else {
                        posix_join(&[&root, &f.path])
                    }
                })
                .collect();
            owned_in_package =
                index_skill_package_paths(mapped.iter().map(String::as_str)).unwrap_or_default();
            &owned_in_package
        }
    };
    let mut references: Vec<PackageReference> = Vec::new();
    let mut seen_keys: HashSet<String> = HashSet::new();
    for file in files {
        if file.encoding.as_deref() == Some("base64") || !file.path.to_lowercase().ends_with(".md")
        {
            continue;
        }
        for (target, root_relative) in references_in(&file.content) {
            if has_scheme_or_anchor(&target) {
                continue;
            }
            let before_cut = target.split(['?', '#']).next().unwrap_or("");
            let Some(decoded) = decode_uri_component(before_cut) else {
                continue;
            };
            if decoded.is_empty() {
                continue;
            }
            let base = if root_relative {
                String::new()
            } else {
                posix_dirname(&file.path)
            };
            let resolved_raw = posix_normalize(&posix_join(&[&root, &base, &decoded]));
            let mut resolved = resolved_raw.trim_end_matches('/').to_string();
            if !decoded.starts_with('.')
                && !repository_paths.contains(&resolved)
                && repository_paths.contains(&decoded)
            {
                resolved = decoded.clone();
            }
            if !decoded.starts_with('/') && in_package.contains(&resolved) {
                continue;
            }
            let outside_root = decoded.starts_with('/')
                || resolved == ".."
                || resolved.starts_with("../")
                || (root != "." && !resolved.starts_with(&format!("{root}/")) && resolved != root);
            let kind = if outside_root || repository_paths.contains(&resolved) {
                "outside_package"
            } else {
                "missing"
            };
            let key = format!("{}:{}", file.path, resolved);
            if seen_keys.insert(key) {
                references.push(PackageReference {
                    from_path: file.path.clone(),
                    target: target.clone(),
                    resolved_path: resolved.clone(),
                    kind: kind.to_string(),
                });
            }
        }
    }
    let requirements = frontmatter
        .get("compatibility")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let warnings = dedup_preserve(
        findings
            .iter()
            .filter(|f| f.severity == AuditSeverity::Warning && f.code != "broken_internal_link")
            .map(|f| f.message.clone())
            .collect(),
    );
    SkillPackageInspection {
        commit_sha: None,
        files: files
            .iter()
            .map(|f| InspectionFile {
                path: f.path.clone(),
                kind: f.kind.clone(),
                size_bytes: skill_file_bytes(f).len() as u64,
                encoding: f.encoding.clone().unwrap_or_else(|| "utf8".to_string()),
                executable: f.executable,
            })
            .collect(),
        requirements,
        references,
        warnings,
    }
}

fn audit_path_label(path: &str) -> String {
    let escaped = path.escape_debug().to_string();
    if escaped != path || path.contains([':', '—']) {
        format!("\"{escaped}\"")
    } else {
        escaped
    }
}

// ---- Repository package (`skill-repository-package.ts:12-34`) ----

fn inspect_repository_manifest(
    files: &[InventoryFile],
    skill_paths: &[String],
) -> Result<(Option<Vec<String>>, Option<String>), ()> {
    let Some(file) = files.iter().find(|f| f.path == "paperclip.skills.json") else {
        return Ok((None, None));
    };
    let bytes = skill_file_bytes(file);
    let value: Value = serde_json::from_slice(&bytes).map_err(|_| ())?;
    let obj = value.as_object().ok_or(())?;
    if obj
        .keys()
        .any(|k| !matches!(k.as_str(), "version" | "skills" | "requirements"))
    {
        return Err(());
    }
    let version_ok = obj
        .get("version")
        .and_then(Value::as_f64)
        .is_some_and(|v| v == 1.0);
    if !version_ok {
        return Err(());
    }
    let skills = obj.get("skills").and_then(Value::as_array).ok_or(())?;
    if skills.is_empty() || skills.len() > 1000 {
        return Err(());
    }
    let mut raw: Vec<String> = Vec::new();
    for s in skills {
        let s = s.as_str().ok_or(())?;
        if s.is_empty() || s.chars().count() > 4096 {
            return Err(());
        }
        assert_skill_snapshot_path(s).map_err(|_| ())?;
        raw.push(s.to_string());
    }
    let declared = dedup_preserve(raw);
    if declared.iter().any(|v| !skill_paths.contains(v)) {
        return Err(());
    }
    let requirements = match obj.get("requirements") {
        None => None,
        Some(Value::String(s)) => {
            if s.chars().count() > 4000 {
                return Err(());
            }
            Some(s.clone())
        }
        Some(_) => return Err(()),
    };
    Ok((Some(declared), requirements))
}

/// `repositoryPackageInspection` verbatim, incl. invalid
/// manifest -> warning + auto-discovery.
pub fn repository_package_inspection(
    files: &[InventoryFile],
    skill_paths: &[String],
    mut warnings: Vec<String>,
    error: Option<String>,
) -> RepositoryPackage {
    let (manifest_skill_paths, manifest_requirements) =
        match inspect_repository_manifest(files, skill_paths) {
            Ok(pair) => pair,
            Err(()) => {
                warnings.push(
                "paperclip.skills.json — Invalid manifest; skills were discovered automatically."
                    .to_string(),
            );
                (None, None)
            }
        };
    RepositoryPackage {
        files: files
            .iter()
            .map(|f| InspectionFile {
                path: f.path.clone(),
                kind: f.kind.clone(),
                size_bytes: skill_file_bytes(f).len() as u64,
                encoding: f.encoding.clone().unwrap_or_else(|| "utf8".to_string()),
                executable: f.executable,
            })
            .collect(),
        requirements: manifest_requirements,
        skill_paths: manifest_skill_paths,
        error,
        warnings,
    }
}

// ---- Scan limiter pure port (`skill-source-scan-limit.ts`) ----

#[derive(Default)]
struct LimitBucket {
    active: i64,
    scans: Vec<u64>,
    downloads: Vec<u64>,
}

fn prune_bucket(bucket: &mut LimitBucket, current: u64) {
    let threshold = current as i128 - 60_000;
    bucket.scans.retain(|t| *t as i128 > threshold);
    bucket.downloads.retain(|t| *t as i128 > threshold);
}

fn too_many(msg: &str, retry_after_seconds: u64) -> ScanError {
    ScanError::TooManyRequests {
        msg: msg.to_string(),
        code: "skill_source_scan_limited".to_string(),
        retry_after_seconds,
    }
}

/// Process-local limiter (E37-11). Wiring into a provider
/// `withScan` is DL-D; this is the pure port only.
pub struct SkillSourceScanLimiter<F: Fn() -> u64> {
    buckets: Mutex<HashMap<String, LimitBucket>>,
    now: F,
}

pub fn create_skill_source_scan_limiter<F: Fn() -> u64>(now: F) -> SkillSourceScanLimiter<F> {
    SkillSourceScanLimiter {
        buckets: Mutex::new(HashMap::new()),
        now,
    }
}

pub struct ScanPermit<F: Fn() -> u64> {
    limiter: Arc<SkillSourceScanLimiter<F>>,
    caller_key: String,
    company_key: String,
    released: bool,
}

/// Shared owned permit (E40-13): stored on the production
/// reader during `with_scan` so `open_snapshot` can charge
/// the active lease (upstream `scanLease` variable).
pub type SharedScanPermit<F> = Arc<Mutex<ScanPermit<F>>>;

impl<F: Fn() -> u64> ScanPermit<F> {
    /// Checks both buckets before pushing any download.
    pub fn before_download(&self) -> Result<(), ScanError> {
        let mut buckets = self.limiter.buckets.lock().unwrap();
        let limits = [
            (self.caller_key.clone(), 6u64),
            (self.company_key.clone(), 12u64),
        ];
        for (key, cap) in &limits {
            let bucket = buckets.entry(key.clone()).or_default();
            let now = (self.limiter.now)();
            let threshold = now as i128 - 60_000;
            bucket.downloads.retain(|t| *t as i128 > threshold);
            if bucket.downloads.len() as u64 >= *cap {
                return Err(too_many(
                    "Repository download limit reached. Wait a minute and try again.",
                    60,
                ));
            }
        }
        for (key, _) in &limits {
            let now = (self.limiter.now)();
            buckets.entry(key.clone()).or_default().downloads.push(now);
        }
        Ok(())
    }

    /// Idempotent: decrements active only, once.
    pub fn release(&mut self) {
        if self.released {
            return;
        }
        self.released = true;
        let mut buckets = self.limiter.buckets.lock().unwrap();
        for key in [&self.caller_key, &self.company_key] {
            if let Some(bucket) = buckets.get_mut(key) {
                bucket.active -= 1;
            }
        }
    }
}

impl<F: Fn() -> u64> Drop for ScanPermit<F> {
    fn drop(&mut self) {
        self.release();
    }
}

impl<F: Fn() -> u64> SkillSourceScanLimiter<F> {
    /// Mirrors `(companyId, callerId) => permit`. Owned
    /// permit (E40-13): the caller holds the limiter in an
    /// `Arc` so the permit can outlive the acquisition call
    /// site (reader-stored `scanLease`).
    pub fn acquire(
        self: &Arc<Self>,
        company_id: &str,
        caller_id: &str,
    ) -> Result<ScanPermit<F>, ScanError> {
        let current = (self.now)();
        let mut buckets = self.buckets.lock().unwrap();
        buckets.retain(|_, bucket| {
            prune_bucket(bucket, current);
            bucket.active != 0 || !bucket.scans.is_empty() || !bucket.downloads.is_empty()
        });
        let limits = [
            (format!("caller:{caller_id}"), 1i64, 30usize),
            (format!("company:{company_id}"), 2i64, 60usize),
        ];
        for (key, active_cap, scans_cap) in &limits {
            let bucket = buckets.get(key);
            let (active, scans) = match bucket {
                Some(b) => (b.active, b.scans.len()),
                None => (0, 0),
            };
            if active >= *active_cap {
                return Err(too_many(
                    "A skill scan is already running for this account or company. Wait for it to finish and try again.",
                    5,
                ));
            }
            if scans >= *scans_cap {
                return Err(too_many(
                    "Skill scan limit reached. Wait a minute and try again.",
                    60,
                ));
            }
        }
        for (key, _, _) in &limits {
            let bucket = buckets.entry(key.clone()).or_default();
            bucket.active += 1;
            bucket.scans.push(current);
        }
        Ok(ScanPermit {
            limiter: Arc::clone(self),
            caller_key: limits[0].0.clone(),
            company_key: limits[1].0.clone(),
            released: false,
        })
    }
}

// ---- Scan core (`github-skill-source.ts:43-306`) ----

/// `scanGitHubSkills` (`:43-46`): `withScan` wrap.
pub async fn scan_github_skills(
    input: &ScanInput,
    read: &dyn GitHubRead,
    audit: &dyn SkillAudit,
    options: &ScanOptions,
) -> Result<ScannedSkillSource, ScanError> {
    let fut = scan_repository(input, read, audit, options);
    read.with_scan(Box::pin(fut)).await
}

/// `scanGitHubSkillsWithPackageFallback` (`:49-63`):
/// repository mode + `Repository package exceeds` only.
pub async fn scan_github_skills_with_package_fallback(
    input: &ScanInput,
    read: &dyn GitHubRead,
    audit: &dyn SkillAudit,
    options: &ScanOptions,
) -> Result<ScannedSkillSource, ScanError> {
    match scan_github_skills(input, read, audit, options).await {
        Ok(result) => Ok(result),
        Err(err @ ScanError::RepositoryPackageExceeds(_))
            if input.package_mode == Some(PackageMode::Repository) =>
        {
            let _ = err;
            throw_if_cancelled(&options.cancel)?;
            let subset_options = ScanOptions {
                repository_subset: true,
                ..options.clone()
            };
            match scan_github_skills(input, read, audit, &subset_options).await {
                Ok(result) => Ok(result),
                Err(ScanError::RepositoryPackageExceeds(_)) => {
                    let mut skills_input = input.clone();
                    skills_input.package_mode = Some(PackageMode::Skills);
                    let mut scan = scan_github_skills(&skills_input, read, audit, options).await?;
                    scan.warnings.push(FALLBACK_WARNING.to_string());
                    Ok(scan)
                }
                Err(err) => Err(err),
            }
        }
        Err(err) => Err(err),
    }
}

fn report_progress(
    progress: &Arc<Mutex<ScanProgress>>,
    options: &ScanOptions,
) -> Result<(), ScanError> {
    throw_if_cancelled(&options.cancel)?;
    if let Some(cb) = &options.on_progress {
        cb(ScanUpdate::Progress(progress.lock().unwrap().clone()));
    }
    Ok(())
}

async fn api_read(
    read: &dyn GitHubRead,
    api_path: &str,
    cancel: &CancellationToken,
) -> Result<Value, ScanError> {
    throw_if_cancelled(cancel)?;
    let result = read.api_path(api_path, cancel).await?;
    throw_if_cancelled(cancel)?;
    Ok(result)
}

fn parse_skill_repository(
    url: &str,
) -> Result<paperclip_db::ParsedGithubSkillRepository, ScanError> {
    paperclip_db::parse_github_skill_repository_url(url).ok_or_else(|| {
        unprocessable("Enter an HTTPS GitHub repository or branch URL without credentials.")
    })
}

struct RepoInfo {
    id: String,
    full_name: String,
    default_branch: String,
}

fn parse_repo_info(value: &Value) -> Result<RepoInfo, ScanError> {
    let id_number = value.get("id");
    let id = match id_number {
        Some(Value::Number(n)) => {
            if let Some(i) = n.as_i64() {
                if i == 0 { None } else { Some(i.to_string()) }
            } else if let Some(u) = n.as_u64() {
                if u == 0 { None } else { Some(u.to_string()) }
            } else {
                None
            }
        }
        _ => None,
    };
    let full_name = value
        .get("full_name")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    let default_branch = value
        .get("default_branch")
        .and_then(Value::as_str)
        .filter(|s| paperclip_db::is_valid_github_skill_tracking_ref(s));
    match (id, full_name, default_branch) {
        (Some(id), Some(full_name), Some(default_branch)) => Ok(RepoInfo {
            id,
            full_name: full_name.to_string(),
            default_branch: default_branch.to_string(),
        }),
        _ => Err(unprocessable(
            "GitHub returned incomplete repository information.",
        )),
    }
}

struct OpenScan<'a> {
    input: &'a ScanInput,
    audit: &'a dyn SkillAudit,
    options: &'a ScanOptions,
    repo: RepoInfo,
    canonical_url: String,
    tracking_ref: String,
    connection_id: Option<String>,
    progress: Arc<Mutex<ScanProgress>>,
}

fn skill_entrypoint_error(
    markdown: Option<&InventoryFile>,
    multiple_entrypoints: bool,
) -> Option<String> {
    let message = match markdown {
        None => "SKILL.md couldn’t be included.",
        Some(file) if file.encoding.as_deref() == Some("base64") => {
            "SKILL.md must contain UTF-8 text."
        }
        Some(_) if multiple_entrypoints => {
            "Multiple SKILL.md entrypoints share this package directory."
        }
        Some(_) => return None,
    };
    Some(message.to_string())
}

/// `scanRepository` (`:65-306`): ref resolution + snapshot
/// open, then inner scan; `release()` exactly once.
async fn scan_repository(
    input: &ScanInput,
    read: &dyn GitHubRead,
    audit: &dyn SkillAudit,
    options: &ScanOptions,
) -> Result<ScannedSkillSource, ScanError> {
    let progress = Arc::new(Mutex::new(ScanProgress::default()));
    report_progress(&progress, options)?;
    let parsed = parse_skill_repository(&input.repository_url)?;
    let requested_ref = input
        .tracking_ref
        .as_deref()
        .filter(|s| !s.is_empty())
        .or(parsed.tracking_ref.as_deref());
    if requested_ref.is_some_and(|value| !paperclip_db::is_valid_github_skill_tracking_ref(value)) {
        return Err(unprocessable(
            "Enter a valid GitHub branch, tag, or commit.",
        ));
    }
    let repo_value = api_read(
        read,
        &format!("/repos/{}", parsed.full_name),
        &options.cancel,
    )
    .await?;
    let repo = parse_repo_info(&repo_value)?;
    let canonical = parse_skill_repository(&format!("https://github.com/{}", repo.full_name))?;
    if canonical.full_name != repo.full_name {
        return Err(unprocessable(
            "GitHub returned invalid repository information.",
        ));
    }
    let tracking_ref = match requested_ref {
        None | Some("HEAD") => repo.default_branch.clone(),
        Some(reference) => reference.to_owned(),
    };
    let resolved_sha = match input.commit_sha.as_ref().filter(|s| !s.is_empty()) {
        Some(sha) => sha.clone(),
        None => {
            let path = format!(
                "/repos/{}/commits/{}",
                canonical.full_name,
                encode_uri_component(&tracking_ref)
            );
            let value = api_read(read, &path, &options.cancel).await?;
            value
                .get("sha")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string()
        }
    };
    if !is_valid_commit_sha(&resolved_sha) {
        return Err(unprocessable("GitHub did not return an immutable commit."));
    }
    {
        let mut p = progress.lock().unwrap();
        p.phase = "downloading".to_string();
    }
    report_progress(&progress, options)?;
    let progress_for_download = progress.clone();
    let callback_for_download = options.on_progress.clone();
    let on_download: Option<Arc<dyn Fn(DownloadProgress) + Send + Sync>> =
        Some(Arc::new(move |download: DownloadProgress| {
            {
                let mut p = progress_for_download.lock().unwrap();
                p.download = Some(download);
            }
            if let Some(cb) = &callback_for_download {
                cb(ScanUpdate::Progress(
                    progress_for_download.lock().unwrap().clone(),
                ));
            }
        }));
    let snapshot = read
        .open_snapshot(
            OpenSnapshotInput {
                repository_url: canonical.repository_url.clone(),
                ref_: tracking_ref.clone(),
                commit_sha: Some(resolved_sha.clone()),
            },
            SnapshotOptions {
                cancel: options.cancel.clone(),
                on_download,
            },
        )
        .await?;
    let ctx = OpenScan {
        input,
        audit,
        options,
        repo,
        canonical_url: canonical.repository_url.clone(),
        tracking_ref,
        connection_id: read.connection_id().map(str::to_string),
        progress: progress.clone(),
    };
    let inner = scan_with_snapshot(&ctx, snapshot.as_ref(), &resolved_sha).await;
    // finally semantics: a release error replaces the result.
    match snapshot.release().await {
        Ok(()) => inner,
        Err(err) => Err(err),
    }
}

/// Shared `readBlob` (`:184-197`): sha-cached, per-copy bytes
/// counted, >1MiB (declared or actual) => None (warn-exclude).
async fn read_blob_tracked(
    entry: &TreeEntry,
    snapshot: &dyn GitSkillSnapshot,
    blobs: &mut HashMap<String, Vec<u8>>,
    total_bytes: &mut u64,
    cancel: &CancellationToken,
) -> Result<Option<Vec<u8>>, ScanError> {
    if entry.size.unwrap_or(0) > MAX_FILE_BYTES {
        return Ok(None);
    }
    let bytes = match blobs.get(&entry.sha) {
        Some(b) => {
            // Cache-hit must re-check actual size: a batch
            // prefetch may have cached an oversize-actual blob
            // whose declared size passed the filter.
            if b.len() as u64 > MAX_FILE_BYTES {
                return Ok(None);
            }
            b.clone()
        }
        None => {
            throw_if_cancelled(cancel)?;
            let b = snapshot.read_blob(entry, cancel).await?;
            if b.len() as u64 > MAX_FILE_BYTES {
                return Ok(None);
            }
            blobs.insert(entry.sha.clone(), b.clone());
            b
        }
    };
    *total_bytes += bytes.len() as u64;
    if *total_bytes > MAX_SCAN_BYTES {
        return Err(unprocessable(
            "Skill packages exceed the 100 MB scan limit.",
        ));
    }
    Ok(Some(bytes))
}

/// Subset dependency callback (`:160-173`).
async fn read_dependency_blob(
    entry: &TreeEntry,
    snapshot: &dyn GitSkillSnapshot,
    blobs: &mut HashMap<String, Vec<u8>>,
    dependency_bytes: &mut u64,
    cancel: &CancellationToken,
) -> Result<Option<Vec<u8>>, ScanError> {
    if entry.size.unwrap_or(0) > MAX_FILE_BYTES {
        return Ok(None);
    }
    throw_if_cancelled(cancel)?;
    let bytes = match blobs.get(&entry.sha) {
        Some(b) => b.clone(),
        None => snapshot.read_blob(entry, cancel).await?,
    };
    if bytes.len() as u64 > MAX_FILE_BYTES {
        return Ok(None);
    }
    *dependency_bytes += bytes.len() as u64;
    if *dependency_bytes > MAX_REPOSITORY_BYTES {
        return Err(repo_exceeds(
            "Repository package exceeds the 61 MB runtime limit.",
        ));
    }
    blobs.insert(entry.sha.clone(), bytes.clone());
    Ok(Some(bytes))
}

/// `skillRepositoryDependencies`
/// (`skill-repository-dependencies.ts:8-54`).
async fn skill_repository_dependencies(
    entries: &[TreeEntry],
    initial: &[TreeEntry],
    skill_directories: &HashSet<String>,
    snapshot: &dyn GitSkillSnapshot,
    blobs: &mut HashMap<String, Vec<u8>>,
    dependency_bytes: &mut u64,
    cancel: &CancellationToken,
) -> Result<Vec<TreeEntry>, ScanError> {
    let paths = index_skill_package_paths(entries.iter().map(|e| e.path.as_str()))?;
    let by_path: HashMap<&str, &TreeEntry> = entries.iter().map(|e| (e.path.as_str(), e)).collect();
    let mut selected: Vec<TreeEntry> = Vec::new();
    let mut selected_paths: HashSet<String> = HashSet::new();
    let mut pending: Vec<TreeEntry> = Vec::new();
    let mut declared_bytes: u64 = 0;
    macro_rules! add_entry {
        ($entry:expr) => {{
            let entry: TreeEntry = $entry;
            if entry.type_ != "tree" && !selected_paths.contains(&entry.path) {
                selected_paths.insert(entry.path.clone());
                selected.push(entry.clone());
                if selected.len() > MAX_REPOSITORY_FILES {
                    return Err(repo_exceeds(
                        "Repository package exceeds the 9,990 file limit.",
                    ));
                }
                if entry.type_ == "blob"
                    && is_regular_mode(&entry.mode)
                    && entry.size.unwrap_or(0) <= MAX_FILE_BYTES
                {
                    declared_bytes += entry.size.unwrap_or(0);
                }
                if declared_bytes > MAX_REPOSITORY_BYTES {
                    return Err(repo_exceeds(
                        "Repository package exceeds the 61 MB runtime limit.",
                    ));
                }
                if entry.type_ == "blob"
                    && is_regular_mode(&entry.mode)
                    && entry.path.to_lowercase().ends_with(".md")
                {
                    pending.push(entry);
                }
            }
        }};
    }
    for entry in initial {
        add_entry!(entry.clone());
    }
    if let Some(manifest) = by_path.get("paperclip.skills.json") {
        add_entry!((*manifest).clone());
    }
    while !pending.is_empty() {
        let frontier = std::mem::take(&mut pending);
        if snapshot.has_read_blobs() {
            throw_if_cancelled(cancel)?;
            let unread: Vec<TreeEntry> = frontier
                .iter()
                .filter(|e| !blobs.contains_key(&e.sha) && e.size.unwrap_or(0) <= MAX_FILE_BYTES)
                .cloned()
                .collect();
            if !unread.is_empty() {
                let fetched = snapshot.read_blobs(&unread, cancel).await?;
                for (sha, bytes) in fetched {
                    if bytes.len() as u64 <= MAX_FILE_BYTES {
                        blobs.insert(sha, bytes);
                    }
                }
            }
        }
        for entry in &frontier {
            let Some(content) =
                read_dependency_blob(entry, snapshot, blobs, dependency_bytes, cancel).await?
            else {
                continue;
            };
            let mut root = posix_dirname(&entry.path);
            while root != "." && !skill_directories.contains(&root) {
                root = posix_dirname(&root);
            }
            let file = snapshot_file(
                &posix_relative(&root, &entry.path),
                "reference",
                &content,
                false,
            );
            let mut included_single: HashSet<String> = HashSet::new();
            included_single.insert(entry.path.clone());
            let inspection = inspect_skill_package(
                &posix_join(&[&root, "SKILL.md"]),
                &[file],
                &paths,
                &HashMap::new(),
                &[],
                Some(&included_single),
            );
            for reference in &inspection.references {
                let target = &reference.resolved_path;
                if target == ".." || target.starts_with("../") || target.starts_with('/') {
                    continue;
                }
                match by_path.get(target.as_str()) {
                    Some(exact) if exact.type_ != "tree" => {
                        add_entry!((*exact).clone());
                    }
                    _ => {
                        if paths.contains(target) {
                            let prefix = if target == "." {
                                String::new()
                            } else {
                                format!("{target}/")
                            };
                            for child in entries {
                                if child.path.starts_with(&prefix) {
                                    add_entry!(child.clone());
                                }
                            }
                        }
                    }
                }
            }
        }
    }
    Ok(selected)
}

async fn scan_with_snapshot(
    ctx: &OpenScan<'_>,
    snapshot: &dyn GitSkillSnapshot,
    resolved_sha: &str,
) -> Result<ScannedSkillSource, ScanError> {
    let input = ctx.input;
    let options = ctx.options;
    let commit_sha = snapshot.commit_sha();
    if !is_valid_commit_sha(commit_sha) {
        return Err(unprocessable("Git did not return an immutable commit."));
    }
    if !commit_sha.eq_ignore_ascii_case(resolved_sha) {
        return Err(ScanError::Provider(
            "GitHub snapshot did not match the resolved commit.".to_string(),
        ));
    }
    let commit_sha = commit_sha.to_owned();
    {
        let mut p = ctx.progress.lock().unwrap();
        p.phase = "listing".to_string();
        p.download = None;
    }
    report_progress(&ctx.progress, options)?;
    let entries: Vec<TreeEntry> = snapshot.entries().to_vec();
    for entry in &entries {
        assert_skill_snapshot_path(&entry.path)?;
        if entry.path.chars().count() > 4096 || entry.path.split('/').count() > 64 {
            return Err(unprocessable(
                "Repository paths exceed the 4,096 character or 64-level scan limit.",
            ));
        }
    }
    let repository_paths = index_skill_package_paths(entries.iter().map(|e| e.path.as_str()))?;
    let roots: Vec<TreeEntry> = entries
        .iter()
        .filter(|e| e.type_ == "blob" && is_skill_md_path(&e.path) && is_regular_mode(&e.mode))
        .cloned()
        .collect();
    if roots.is_empty() {
        return Ok(ScannedSkillSource {
            tree_sha: snapshot.tree_sha().map(str::to_string),
            download_bytes: snapshot.download_bytes(),
            scan_bytes: 0,
            repository_subset: None,
            package_mode: input.package_mode,
            repository_package: None,
            repository_files: None,
            connection_id: ctx.connection_id.clone(),
            repository_id: ctx.repo.id.clone(),
            repository_url: ctx.canonical_url.clone(),
            full_name: ctx.repo.full_name.clone(),
            tracking_ref: ctx.tracking_ref.clone(),
            commit_sha,
            default_branch: ctx.repo.default_branch.clone(),
            candidates: Vec::new(),
            warnings: Vec::new(),
            skills: Vec::new(),
        });
    }
    let mut roots_by_directory: HashMap<String, Vec<TreeEntry>> = HashMap::new();
    for root in &roots {
        roots_by_directory
            .entry(posix_dirname(&root.path))
            .or_default()
            .push(root.clone());
    }
    let only_path = input.only_skill_path.as_ref().filter(|s| !s.is_empty());
    let mut selected_roots: Vec<TreeEntry> = roots
        .iter()
        .filter(|root| {
            input.package_mode == Some(PackageMode::Repository)
                || only_path.is_none()
                || only_path == Some(&root.path)
        })
        .cloned()
        .collect();
    // Byte order pinned (upstream localeCompare; E37-10).
    selected_roots.sort_by(|a, b| a.path.cmp(&b.path));
    if selected_roots.len() > MAX_SCAN_PACKAGES {
        return Err(unprocessable(
            "Repository exceeds the 1,000 skill package scan limit.",
        ));
    }
    let mut owners: HashMap<String, Option<String>> = roots_by_directory
        .keys()
        .map(|dir| (dir.clone(), Some(dir.clone())))
        .collect();
    let selected_directories: HashSet<String> = selected_roots
        .iter()
        .map(|r| posix_dirname(&r.path))
        .collect();
    let mut inventories: HashMap<String, Vec<TreeEntry>> = HashMap::new();
    let mut inventory_order: Vec<String> = Vec::new();
    for entry in &entries {
        if entry.type_ == "tree" {
            continue;
        }
        let mut dir = posix_dirname(&entry.path);
        let mut ancestors: Vec<String> = Vec::new();
        while !owners.contains_key(&dir) {
            ancestors.push(dir.clone());
            if dir == "." {
                owners.insert(dir.clone(), None);
                break;
            }
            dir = posix_dirname(&dir);
        }
        let owner = owners.get(&dir).cloned().unwrap_or(None);
        for ancestor in ancestors {
            owners.insert(ancestor, owner.clone());
        }
        if let Some(owner) = &owner
            && selected_directories.contains(owner)
        {
            if !inventories.contains_key(owner) {
                inventory_order.push(owner.clone());
            }
            inventories
                .entry(owner.clone())
                .or_default()
                .push(entry.clone());
        }
    }
    let mut expanded_files = 0usize;
    let mut declared_bytes: u64 = 0;
    for root in &selected_roots {
        let dir = posix_dirname(&root.path);
        let inventory = inventories.get(&dir).cloned().unwrap_or_default();
        expanded_files += inventory.len();
        if expanded_files > MAX_SCAN_FILES {
            return Err(unprocessable(
                "Skill packages exceed the 10,000 file scan limit.",
            ));
        }
        for entry in &inventory {
            if entry.type_ == "blob"
                && is_regular_mode(&entry.mode)
                && entry.size.unwrap_or(0) <= MAX_FILE_BYTES
            {
                declared_bytes += entry.size.unwrap_or(0);
            }
        }
        if declared_bytes > MAX_SCAN_BYTES {
            return Err(unprocessable(
                "Skill packages exceed the 100 MB scan limit.",
            ));
        }
    }
    let warnings: Vec<String> = entries
        .iter()
        .filter(|e| e.mode == "120000" || e.type_ == "commit")
        .map(|e| {
            format!(
                "{} — {} couldn’t be included.",
                e.path,
                if e.mode == "120000" {
                    "Symlink"
                } else {
                    "Submodule"
                }
            )
        })
        .collect();
    let is_repository = input.package_mode == Some(PackageMode::Repository);
    let mut dependency_blobs: HashMap<String, Vec<u8>> = HashMap::new();
    let mut dependency_bytes: u64 = 0;
    let repository_inventory: Option<Vec<TreeEntry>> = if !is_repository {
        None
    } else if options.repository_subset {
        let initial: Vec<TreeEntry> = inventory_order
            .iter()
            .flat_map(|dir| {
                inventories
                    .get(dir)
                    .cloned()
                    .unwrap_or_default()
                    .into_iter()
            })
            .collect();
        Some(
            skill_repository_dependencies(
                &entries,
                &initial,
                &selected_directories,
                snapshot,
                &mut dependency_blobs,
                &mut dependency_bytes,
                &options.cancel,
            )
            .await?,
        )
    } else {
        Some(
            entries
                .iter()
                .filter(|e| e.type_ != "tree")
                .cloned()
                .collect(),
        )
    };
    if let Some(inv) = &repository_inventory
        && inv.len() > MAX_REPOSITORY_FILES
    {
        return Err(repo_exceeds(
            "Repository package exceeds the 9,990 file limit.",
        ));
    }
    let readable: Option<Vec<TreeEntry>> = repository_inventory.as_ref().map(|inv| {
        inv.iter()
            .filter(|e| {
                e.type_ == "blob"
                    && is_regular_mode(&e.mode)
                    && e.size.unwrap_or(0) <= MAX_FILE_BYTES
            })
            .cloned()
            .collect()
    });
    if let Some(readable_entries) = &readable {
        let declared: u64 = readable_entries.iter().map(|e| e.size.unwrap_or(0)).sum();
        if declared > MAX_REPOSITORY_BYTES {
            return Err(repo_exceeds(
                "Repository package exceeds the 61 MB runtime limit.",
            ));
        }
    }
    let mut blobs = dependency_blobs;
    if let Some(readable_entries) = &readable
        && snapshot.has_read_blobs()
    {
        let remaining: Vec<TreeEntry> = readable_entries
            .iter()
            .filter(|e| !blobs.contains_key(&e.sha))
            .cloned()
            .collect();
        if !remaining.is_empty() {
            let fetched = snapshot.read_blobs(&remaining, &options.cancel).await?;
            for (sha, bytes) in fetched {
                if bytes.len() as u64 <= MAX_FILE_BYTES {
                    blobs.insert(sha, bytes);
                }
            }
        }
    }
    let mut total_bytes: u64 = 0;
    let mut skills: Vec<DiscoveredSkill> = Vec::new();
    {
        let mut p = ctx.progress.lock().unwrap();
        p.phase = "checking".to_string();
        p.total_skills = Some(selected_roots.len());
        p.current_path = None;
    }
    report_progress(&ctx.progress, options)?;
    for root in &selected_roots {
        let dir = posix_dirname(&root.path);
        let prefix = if dir == "." {
            String::new()
        } else {
            format!("{dir}/")
        };
        let inventory = inventories.get(&dir).cloned().unwrap_or_default();
        {
            let mut p = ctx.progress.lock().unwrap();
            p.current_path = Some(root.path.clone());
            p.checked_files = 0;
            p.total_files = Some(inventory.len());
        }
        report_progress(&ctx.progress, options)?;
        let mut files: Vec<InventoryFile> = Vec::new();
        let mut file_warnings: Vec<String> = Vec::new();
        for entry in &inventory {
            {
                let mut p = ctx.progress.lock().unwrap();
                p.current_path = Some(entry.path.clone());
            }
            report_progress(&ctx.progress, options)?;
            {
                let mut p = ctx.progress.lock().unwrap();
                p.checked_files += 1;
            }
            if !is_regular_mode(&entry.mode) || entry.type_ != "blob" {
                file_warnings.push(format!(
                    "{} — {} couldn’t be included.",
                    entry.path,
                    if entry.mode == "120000" {
                        "Symlink"
                    } else {
                        "Submodule"
                    }
                ));
                continue;
            }
            let Some(bytes) = read_blob_tracked(
                entry,
                snapshot,
                &mut blobs,
                &mut total_bytes,
                &options.cancel,
            )
            .await?
            else {
                file_warnings.push(format!(
                    "{} — Exceeds the 1 MB file limit; not included.",
                    entry.path
                ));
                continue;
            };
            let relative = if entry.path == root.path {
                "SKILL.md".to_string()
            } else {
                entry.path[prefix.len()..].to_string()
            };
            let shebang = bytes.len() >= 2 && bytes[0] == b'#' && bytes[1] == b'!';
            let kind = if relative != "SKILL.md" && (entry.mode == "100755" || shebang) {
                "script".to_string()
            } else {
                classify_inventory_kind(&relative)
            };
            files.push(snapshot_file(
                &relative,
                &kind,
                &bytes,
                entry.mode == "100755",
            ));
        }
        let markdown = files.iter().find(|f| f.path == "SKILL.md");
        let mut error = skill_entrypoint_error(
            markdown,
            roots_by_directory
                .get(&dir)
                .is_some_and(|roots| roots.len() > 1),
        );
        let frontmatter = match markdown {
            Some(m) if m.encoding.as_deref() != Some("base64") => parse_frontmatter(&m.content),
            _ => HashMap::new(),
        };
        let name = frontmatter
            .get("name")
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| {
                let base = posix_basename(&dir);
                if base.is_empty() {
                    ctx.repo.full_name.clone()
                } else {
                    base
                }
            });
        let description = frontmatter.get("description").cloned();
        let findings: Vec<AuditFinding> = if error.is_none() {
            ctx.audit.audit(&files, true).await
        } else {
            Vec::new()
        };
        if error.is_none() {
            let joined = findings
                .iter()
                .filter(|f| f.severity == AuditSeverity::Error)
                .map(|f| {
                    let path = audit_path_label(f.path.as_deref().unwrap_or(&root.path));
                    format!("{path}: {}", f.message)
                })
                .collect::<Vec<_>>()
                .join(" ");
            if !joined.is_empty() {
                error = Some(joined);
            }
        }
        let mut inspection = inspect_skill_package(
            &root.path,
            &files,
            &repository_paths,
            &frontmatter,
            &findings,
            None,
        );
        inspection.commit_sha = Some(commit_sha.clone());
        inspection.warnings.extend(file_warnings.iter().cloned());
        let skill_warnings = inspection.warnings.clone();
        skills.push(DiscoveredSkill {
            path: root.path.clone(),
            name: name.clone(),
            description: description.clone(),
            file_count: inventory.len(),
            error: error.clone(),
            warnings: skill_warnings,
            inspection,
            files: if options.retain_files {
                files.clone()
            } else {
                Vec::new()
            },
        });
        throw_if_cancelled(&options.cancel)?;
        if let Some(cb) = &options.on_progress {
            cb(ScanUpdate::Candidate(CandidateSummary {
                path: root.path.clone(),
                name: name.clone(),
                description: description.clone(),
                file_count: inventory.len(),
                error: error.clone(),
            }));
        }
        {
            let mut p = ctx.progress.lock().unwrap();
            p.checked_skills += 1;
        }
        report_progress(&ctx.progress, options)?;
    }
    let mut repository_files: Option<Vec<InventoryFile>> = None;
    let mut repository_package: Option<RepositoryPackage> = None;
    if is_repository {
        let inventory = repository_inventory.clone().unwrap_or_default();
        let mut repo_files: Vec<InventoryFile> = Vec::new();
        let mut package_warnings: Vec<String> = warnings.clone();
        if options.repository_subset {
            package_warnings.push(SUBSET_WARNING.to_string());
        }
        total_bytes = 0;
        {
            let mut p = ctx.progress.lock().unwrap();
            p.current_path = None;
            p.checked_files = 0;
            p.total_files = Some(inventory.len());
        }
        for entry in &inventory {
            throw_if_cancelled(&options.cancel)?;
            if !is_regular_mode(&entry.mode) || entry.type_ != "blob" {
                continue;
            }
            let Some(bytes) = read_blob_tracked(
                entry,
                snapshot,
                &mut blobs,
                &mut total_bytes,
                &options.cancel,
            )
            .await?
            else {
                package_warnings.push(format!(
                    "{} — Exceeds the 1 MB file limit; not included.",
                    entry.path
                ));
                continue;
            };
            if total_bytes > MAX_REPOSITORY_BYTES {
                return Err(repo_exceeds(
                    "Repository package exceeds the 61 MB runtime limit.",
                ));
            }
            let shebang = bytes.len() >= 2 && bytes[0] == b'#' && bytes[1] == b'!';
            let kind = if entry.mode == "100755" || shebang {
                "script".to_string()
            } else {
                classify_inventory_kind(&entry.path)
            };
            repo_files.push(snapshot_file(
                &entry.path,
                &kind,
                &bytes,
                entry.mode == "100755",
            ));
            {
                let mut p = ctx.progress.lock().unwrap();
                p.current_path = Some(entry.path.clone());
                p.checked_files += 1;
            }
            report_progress(&ctx.progress, options)?;
        }
        let findings = ctx.audit.audit(&repo_files, false).await;
        let unsafe_findings: Vec<&AuditFinding> = findings
            .iter()
            .filter(|f| {
                f.severity == AuditSeverity::Error
                    && matches!(f.code.as_str(), "remote_fetch_exec" | "secret_exfiltration")
            })
            .collect();
        if unsafe_findings.iter().any(|f| f.path.is_none()) {
            return Err(unprocessable(
                "Repository audit could not identify an unsafe file.",
            ));
        }
        let mut omitted: HashMap<String, String> = HashMap::new();
        let mut omitted_order: Vec<String> = Vec::new();
        for f in &unsafe_findings {
            let path = f.path.clone().unwrap_or_default();
            if !omitted.contains_key(&path) {
                omitted_order.push(path.clone());
            }
            omitted.insert(
                path.clone(),
                format!(
                    "{} — {} File not included.",
                    audit_path_label(&path),
                    f.message
                ),
            );
        }
        repo_files.retain(|f| !omitted.contains_key(&f.path));
        let mut all_package_warnings: Vec<String> = package_warnings.clone();
        for path in &omitted_order {
            if let Some(w) = omitted.get(path) {
                all_package_warnings.push(w.clone());
            }
        }
        for f in findings
            .iter()
            .filter(|f| f.severity == AuditSeverity::Error)
        {
            let p = f.path.as_deref().unwrap_or("null");
            if !omitted.contains_key(p) {
                all_package_warnings.push(format!("{}: {}", audit_path_label(p), f.message));
            }
        }
        let all_package_warnings = dedup_preserve(all_package_warnings);
        let root_paths: Vec<String> = roots.iter().map(|r| r.path.clone()).collect();
        repository_package = Some(repository_package_inspection(
            &repo_files,
            &root_paths,
            all_package_warnings,
            None,
        ));
        let included = index_skill_package_paths(repo_files.iter().map(|f| f.path.as_str()))?;
        let by_path: HashMap<String, InventoryFile> = repo_files
            .iter()
            .map(|f| (f.path.clone(), f.clone()))
            .collect();
        for skill in skills.iter_mut() {
            let dir = posix_dirname(&skill.path);
            let repository_path = |relative: &str| -> String {
                if relative == "SKILL.md" {
                    skill.path.clone()
                } else {
                    posix_join(&[&dir, relative])
                }
            };
            let omitted_warnings: Vec<String> = skill
                .inspection
                .files
                .iter()
                .filter_map(|file| omitted.get(&repository_path(&file.path)).cloned())
                .collect();
            if !omitted_warnings.is_empty() {
                let mut supported: Vec<InventoryFile> = Vec::new();
                for file in &skill.inspection.files {
                    if let Some(original) = by_path.get(&repository_path(&file.path)) {
                        let mut copy = original.clone();
                        copy.path = file.path.clone();
                        copy.kind = if file.path == "SKILL.md" {
                            "skill".to_string()
                        } else if original.kind == "script" {
                            "script".to_string()
                        } else {
                            classify_inventory_kind(&file.path)
                        };
                        supported.push(copy);
                    }
                }
                let supported_markdown = supported.iter().find(|f| f.path == "SKILL.md");
                let frontmatter = match supported_markdown {
                    Some(m) if m.encoding.as_deref() != Some("base64") => {
                        parse_frontmatter(&m.content)
                    }
                    _ => HashMap::new(),
                };
                let remaining = ctx.audit.audit(&supported, true).await;
                let entrypoint_error = skill_entrypoint_error(
                    supported_markdown,
                    roots_by_directory
                        .get(&dir)
                        .is_some_and(|roots| roots.len() > 1),
                );
                skill.error = entrypoint_error.or_else(|| {
                    let joined = remaining
                        .iter()
                        .filter(|f| f.severity == AuditSeverity::Error)
                        .map(|f| {
                            let path = audit_path_label(f.path.as_deref().unwrap_or("null"));
                            format!("{path}: {}", f.message)
                        })
                        .collect::<Vec<_>>()
                        .join(" ");
                    (!joined.is_empty()).then_some(joined)
                });
                let retained_warnings: Vec<String> = skill
                    .inspection
                    .warnings
                    .iter()
                    .filter(|w| w.contains("not included") || w.contains("couldn’t be included"))
                    .cloned()
                    .collect();
                let mut new_inspection = inspect_skill_package(
                    &skill.path,
                    &supported,
                    &included,
                    &frontmatter,
                    &remaining,
                    None,
                );
                new_inspection.commit_sha = Some(commit_sha.clone());
                new_inspection.warnings.extend(retained_warnings);
                new_inspection.warnings.extend(omitted_warnings);
                skill.warnings = new_inspection.warnings.clone();
                skill.inspection = new_inspection;
                skill.file_count = supported.len();
                skill.files = if options.retain_files {
                    supported
                } else {
                    Vec::new()
                };
            }
            skill
                .inspection
                .references
                .retain(|r| !included.contains(&r.resolved_path));
        }
        if options.retain_files {
            repository_files = Some(repo_files);
        }
    }
    let scan_bytes: u64 = {
        let mut sum: u64 = 0;
        for entry in &entries {
            if entry.type_ == "blob" {
                sum = sum.saturating_add(entry.size.unwrap_or(MAX_SCAN_BYTES));
                if sum >= MAX_SCAN_BYTES {
                    break;
                }
            }
        }
        sum.min(MAX_SCAN_BYTES)
    };
    let candidates: Vec<SkillCandidate> = skills
        .iter()
        .map(|s| SkillCandidate {
            path: s.path.clone(),
            name: s.name.clone(),
            description: s.description.clone(),
            file_count: s.file_count,
            error: s.error.clone(),
            warnings: s.warnings.clone(),
            inspection: s.inspection.clone(),
        })
        .collect();
    Ok(ScannedSkillSource {
        tree_sha: snapshot.tree_sha().map(str::to_string),
        download_bytes: snapshot.download_bytes(),
        scan_bytes,
        repository_subset: if options.repository_subset {
            Some(true)
        } else {
            None
        },
        package_mode: input.package_mode,
        repository_package,
        repository_files,
        connection_id: ctx.connection_id.clone(),
        repository_id: ctx.repo.id.clone(),
        repository_url: ctx.canonical_url.clone(),
        full_name: ctx.repo.full_name.clone(),
        tracking_ref: ctx.tracking_ref.clone(),
        commit_sha,
        default_branch: ctx.repo.default_branch.clone(),
        candidates,
        warnings,
        skills,
    })
}

/// Shared fake reader/snapshot/audit fixtures for unit
/// and integration tests (E39-2). Zero network/git.
#[cfg(any(test, feature = "test-support"))]
pub mod test_fakes {
    use super::*;
    use async_trait::async_trait;
    use serde_json::json;
    use std::sync::atomic::{AtomicUsize, Ordering};

    pub fn sha40(c: char) -> String {
        std::iter::repeat_n(c, 40).collect()
    }

    pub struct FakeSnapshot {
        pub entries: Vec<TreeEntry>,
        pub blobs: HashMap<String, Vec<u8>>,
        pub commit: String,
        pub release_count: Arc<AtomicUsize>,
        pub batch: bool,
        pub batch_calls: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl GitSkillSnapshot for FakeSnapshot {
        fn commit_sha(&self) -> &str {
            &self.commit
        }
        fn tree_sha(&self) -> Option<&str> {
            Some("tree-sha")
        }
        fn download_bytes(&self) -> Option<u64> {
            Some(42)
        }
        fn entries(&self) -> &[TreeEntry] {
            &self.entries
        }
        fn has_read_blobs(&self) -> bool {
            self.batch
        }
        async fn read_blob(
            &self,
            e: &TreeEntry,
            _cancel: &CancellationToken,
        ) -> Result<Vec<u8>, ScanError> {
            self.blobs
                .get(&e.sha)
                .cloned()
                .ok_or_else(|| ScanError::Provider(format!("fake missing blob for {}", e.path)))
        }
        async fn read_blobs(
            &self,
            es: &[TreeEntry],
            _cancel: &CancellationToken,
        ) -> Result<HashMap<String, Vec<u8>>, ScanError> {
            self.batch_calls.fetch_add(1, Ordering::SeqCst);
            let mut out = HashMap::new();
            for e in es {
                if let Some(b) = self.blobs.get(&e.sha) {
                    out.insert(e.sha.clone(), b.clone());
                }
            }
            Ok(out)
        }
        async fn release(&self) -> Result<(), ScanError> {
            self.release_count.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
    }

    pub struct FakeGitHubRead {
        pub api: HashMap<String, Value>,
        pub connection_id: Option<String>,
        pub grant_id: Option<String>,
        pub snapshot: Arc<FakeSnapshot>,
        pub api_calls: Arc<AtomicUsize>,
        pub opens: Arc<AtomicUsize>,
        pub open_inputs: Arc<Mutex<Vec<OpenSnapshotInput>>>,
        pub cancel_on: Option<String>,
        pub token: Arc<Mutex<Option<CancellationToken>>>,
    }

    #[async_trait]
    impl GitHubRead for FakeGitHubRead {
        async fn api_path(
            &self,
            api_path: &str,
            _cancel: &CancellationToken,
        ) -> Result<Value, ScanError> {
            self.api_calls.fetch_add(1, Ordering::SeqCst);
            if self.cancel_on.as_deref() == Some(api_path)
                && let Some(t) = self.token.lock().unwrap().clone()
            {
                t.cancel();
            }
            self.api
                .get(api_path)
                .cloned()
                .ok_or_else(|| ScanError::NotFound("GitHub resource not found (404)".to_string()))
        }
        async fn open_snapshot(
            &self,
            input: OpenSnapshotInput,
            _opts: SnapshotOptions,
        ) -> Result<Arc<dyn GitSkillSnapshot>, ScanError> {
            self.opens.fetch_add(1, Ordering::SeqCst);
            self.open_inputs.lock().unwrap().push(input);
            Ok(self.snapshot.clone())
        }
        fn connection_id(&self) -> Option<&str> {
            self.connection_id.as_deref()
        }

        fn grant_id(&self) -> Option<&str> {
            self.grant_id.as_deref()
        }
    }

    /// Recorded audit detail: `(paths, require)` per call.
    pub type AuditDetailLog = Vec<(Vec<String>, bool)>;

    pub struct FakeAudit {
        pub findings: Vec<AuditFinding>,
        pub calls: Arc<AtomicUsize>,
        pub detail: Arc<Mutex<AuditDetailLog>>,
    }

    impl FakeAudit {
        pub fn new(findings: Vec<AuditFinding>) -> Self {
            FakeAudit {
                findings,
                calls: Arc::new(AtomicUsize::new(0)),
                detail: Arc::new(Mutex::new(Vec::new())),
            }
        }
        pub fn empty() -> Self {
            Self::new(Vec::new())
        }
    }

    #[async_trait]
    impl SkillAudit for FakeAudit {
        async fn audit(
            &self,
            files: &[InventoryFile],
            require_entrypoint: bool,
        ) -> Vec<AuditFinding> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            let paths: Vec<String> = files.iter().map(|f| f.path.clone()).collect();
            self.detail
                .lock()
                .unwrap()
                .push((paths.clone(), require_entrypoint));
            let path_set: HashSet<&str> = paths.iter().map(String::as_str).collect();
            self.findings
                .iter()
                .filter(|f| {
                    f.path.is_none() || f.path.as_deref().is_some_and(|p| path_set.contains(p))
                })
                .cloned()
                .collect()
        }
    }

    pub struct Rig {
        pub read: FakeGitHubRead,
        pub release_count: Arc<AtomicUsize>,
        pub batch_calls: Arc<AtomicUsize>,
        pub api_calls: Arc<AtomicUsize>,
        pub opens: Arc<AtomicUsize>,
        pub open_inputs: Arc<Mutex<Vec<OpenSnapshotInput>>>,
    }

    pub fn entry(path: &str, sha: &str, mode: &str, type_: &str, size: Option<u64>) -> TreeEntry {
        TreeEntry {
            path: path.to_string(),
            type_: type_.to_string(),
            mode: mode.to_string(),
            sha: sha.to_string(),
            size,
        }
    }

    pub fn blob_entry(
        path: &str,
        content: &[u8],
        blobs: &mut HashMap<String, Vec<u8>>,
    ) -> TreeEntry {
        let sha = format!("blob:{path}");
        blobs.insert(sha.clone(), content.to_vec());
        entry(path, &sha, "100644", "blob", Some(content.len() as u64))
    }

    pub fn skill_md(path: &str, body: &str, blobs: &mut HashMap<String, Vec<u8>>) -> TreeEntry {
        let content = format!("---\nname: Test Skill\ndescription: A test skill.\n---\n\n{body}\n");
        blob_entry(path, content.as_bytes(), blobs)
    }

    pub fn make_rig(entries: Vec<TreeEntry>, blobs: HashMap<String, Vec<u8>>) -> Rig {
        rig_with_commit(entries, blobs, sha40('b'))
    }

    pub fn rig_no_batch(entries: Vec<TreeEntry>, blobs: HashMap<String, Vec<u8>>) -> Rig {
        let mut r = make_rig(entries, blobs);
        // Rebuild snapshot with batch disabled.
        let snapshot = Arc::new(FakeSnapshot {
            entries: r.read.snapshot.entries.clone(),
            blobs: r.read.snapshot.blobs.clone(),
            commit: r.read.snapshot.commit.clone(),
            release_count: r.release_count.clone(),
            batch: false,
            batch_calls: r.batch_calls.clone(),
        });
        r.read.snapshot = snapshot;
        r
    }

    pub fn rig_with_commit(
        entries: Vec<TreeEntry>,
        blobs: HashMap<String, Vec<u8>>,
        commit: String,
    ) -> Rig {
        let release_count = Arc::new(AtomicUsize::new(0));
        let batch_calls = Arc::new(AtomicUsize::new(0));
        let api_calls = Arc::new(AtomicUsize::new(0));
        let opens = Arc::new(AtomicUsize::new(0));
        let open_inputs = Arc::new(Mutex::new(Vec::new()));
        let snapshot = Arc::new(FakeSnapshot {
            entries,
            blobs,
            commit,
            release_count: release_count.clone(),
            batch: true,
            batch_calls: batch_calls.clone(),
        });
        let mut api: HashMap<String, Value> = HashMap::new();
        api.insert(
            "/repos/Owner/Repo".to_string(),
            json!({"id": 7, "full_name": "Owner/Repo", "default_branch": "main"}),
        );
        api.insert(
            "/repos/Owner/Repo/commits/main".to_string(),
            json!({"sha": sha40('b')}),
        );
        Rig {
            read: FakeGitHubRead {
                api,
                connection_id: Some("conn-1".to_string()),
                grant_id: None,
                snapshot,
                api_calls: api_calls.clone(),
                opens: opens.clone(),
                open_inputs: open_inputs.clone(),
                cancel_on: None,
                token: Arc::new(Mutex::new(None)),
            },
            release_count,
            batch_calls,
            api_calls,
            opens,
            open_inputs,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::test_fakes::*;
    use super::*;
    use serde_json::json;
    use std::sync::atomic::Ordering;

    fn default_input() -> ScanInput {
        ScanInput {
            repository_url: "https://github.com/Owner/Repo".to_string(),
            ..Default::default()
        }
    }

    fn finding(
        code: &str,
        severity: AuditSeverity,
        message: &str,
        path: Option<&str>,
    ) -> AuditFinding {
        AuditFinding {
            code: code.to_string(),
            severity,
            message: message.to_string(),
            path: path.map(str::to_string),
        }
    }

    fn expect_unprocessable(err: &ScanError, msg: &str) {
        match err {
            ScanError::Unprocessable(m) => assert_eq!(m, msg),
            other => panic!("expected Unprocessable({msg:?}), got {other:?}"),
        }
    }

    #[tokio::test]
    async fn invalid_url_is_422() {
        let rig = make_rig(vec![], HashMap::new());
        let audit = FakeAudit::empty();
        let mut input = default_input();
        input.repository_url = "http://github.com/Owner/Repo".to_string();
        let err = scan_github_skills(&input, &rig.read, &audit, &ScanOptions::default())
            .await
            .unwrap_err();
        expect_unprocessable(
            &err,
            "Enter an HTTPS GitHub repository or branch URL without credentials.",
        );
        assert_eq!(rig.api_calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn incomplete_repo_is_422() {
        let mut rig = make_rig(vec![], HashMap::new());
        rig.read.api.insert(
            "/repos/Owner/Repo".to_string(),
            json!({"id": 0, "full_name": "Owner/Repo", "default_branch": "main"}),
        );
        let audit = FakeAudit::empty();
        let err = scan_github_skills(&default_input(), &rig.read, &audit, &ScanOptions::default())
            .await
            .unwrap_err();
        expect_unprocessable(&err, "GitHub returned incomplete repository information.");
    }

    #[tokio::test]
    async fn input_commit_sha_bypasses_commits_call_and_matches_snapshot() {
        let mut blobs = HashMap::new();
        let entries = vec![skill_md("a/SKILL.md", "Body", &mut blobs)];
        let rig = make_rig(entries, blobs);
        let audit = FakeAudit::empty();
        let mut input = default_input();
        input.commit_sha = Some(sha40('B'));
        let result = scan_github_skills(&input, &rig.read, &audit, &ScanOptions::default())
            .await
            .unwrap();
        assert_eq!(result.commit_sha, sha40('b'));
        assert_eq!(rig.api_calls.load(Ordering::SeqCst), 1); // repo only
        let opens = rig.open_inputs.lock().unwrap();
        assert_eq!(opens[0].commit_sha.as_deref(), Some(sha40('B').as_str()));
        assert_eq!(opens[0].ref_, "main");
        assert_eq!(rig.release_count.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn provider_commit_mismatch_releases_snapshot_before_audit() {
        let mut blobs = HashMap::new();
        let entries = vec![skill_md("a/SKILL.md", "Body", &mut blobs)];
        let mut rig = make_rig(entries, blobs);
        rig.read.api.insert(
            "/repos/Owner/Repo/commits/main".to_string(),
            json!({"sha": sha40('a')}),
        );
        let audit = FakeAudit::empty();
        let err = scan_github_skills(&default_input(), &rig.read, &audit, &ScanOptions::default())
            .await
            .unwrap_err();
        assert!(matches!(err, ScanError::Provider(_)));
        assert_eq!(rig.release_count.load(Ordering::SeqCst), 1);
        assert_eq!(audit.calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn invalid_provider_repository_or_default_branch_stops_before_next_read() {
        for (full_name, default_branch) in [("Owner/Repo/tree/main", "main"), ("Owner/Repo", "..")]
        {
            let mut rig = make_rig(vec![], HashMap::new());
            rig.read.api.insert(
                "/repos/Owner/Repo".to_string(),
                json!({"id": 7, "full_name": full_name, "default_branch": default_branch}),
            );
            let audit = FakeAudit::empty();
            let err =
                scan_github_skills(&default_input(), &rig.read, &audit, &ScanOptions::default())
                    .await
                    .unwrap_err();
            assert!(matches!(err, ScanError::Unprocessable(_)));
            assert_eq!(rig.api_calls.load(Ordering::SeqCst), 1);
            assert_eq!(rig.opens.load(Ordering::SeqCst), 0);
        }
    }

    #[tokio::test]
    async fn head_and_empty_ref_use_default_branch_input_ref_wins() {
        // HEAD -> default_branch (commits/main in fake map).
        let mut blobs = HashMap::new();
        let entries = vec![skill_md("a/SKILL.md", "Body", &mut blobs)];
        let rig = make_rig(entries, blobs);
        let audit = FakeAudit::empty();
        let mut input = default_input();
        input.tracking_ref = Some("HEAD".to_string());
        let result = scan_github_skills(&input, &rig.read, &audit, &ScanOptions::default())
            .await
            .unwrap();
        assert_eq!(result.tracking_ref, "main");

        // Input trackingRef beats URL /tree/ ref.
        let mut blobs = HashMap::new();
        let entries = vec![skill_md("a/SKILL.md", "Body", &mut blobs)];
        let mut rig = make_rig(entries, blobs);
        rig.read.api.insert(
            "/repos/Owner/Repo/commits/dev".to_string(),
            json!({"sha": sha40('b')}),
        );
        let audit = FakeAudit::empty();
        let mut input = default_input();
        input.repository_url = "https://github.com/Owner/Repo/tree/prod".to_string();
        input.tracking_ref = Some("dev".to_string());
        let result = scan_github_skills(&input, &rig.read, &audit, &ScanOptions::default())
            .await
            .unwrap();
        assert_eq!(result.tracking_ref, "dev");
        assert_eq!(rig.open_inputs.lock().unwrap()[0].ref_, "dev");
    }

    #[tokio::test]
    async fn non_40hex_resolved_and_snapshot_have_distinct_messages() {
        let mut rig = make_rig(vec![], HashMap::new());
        rig.read.api.insert(
            "/repos/Owner/Repo/commits/main".to_string(),
            json!({"sha": "not-a-sha"}),
        );
        let audit = FakeAudit::empty();
        let err = scan_github_skills(&default_input(), &rig.read, &audit, &ScanOptions::default())
            .await
            .unwrap_err();
        expect_unprocessable(&err, "GitHub did not return an immutable commit.");
        assert_eq!(rig.opens.load(Ordering::SeqCst), 0);

        let rig = rig_with_commit(vec![], HashMap::new(), "nope".to_string());
        let audit = FakeAudit::empty();
        let err = scan_github_skills(&default_input(), &rig.read, &audit, &ScanOptions::default())
            .await
            .unwrap_err();
        expect_unprocessable(&err, "Git did not return an immutable commit.");
        assert_eq!(rig.release_count.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn nested_root_steals_subtree_and_unowned_nowhere() {
        let mut blobs = HashMap::new();
        let entries = vec![
            skill_md("a/SKILL.md", "Outer", &mut blobs),
            blob_entry("a/x.txt", b"x", &mut blobs),
            skill_md("a/b/SKILL.md", "Inner", &mut blobs),
            blob_entry("a/b/y.txt", b"y", &mut blobs),
            blob_entry("z-outside.txt", b"z", &mut blobs),
        ];
        let rig = make_rig(entries, blobs);
        let audit = FakeAudit::empty();
        let seen: Arc<Mutex<Vec<ScanUpdate>>> = Arc::new(Mutex::new(Vec::new()));
        let seen2 = seen.clone();
        let options = ScanOptions {
            on_progress: Some(Arc::new(move |u| seen2.lock().unwrap().push(u))),
            ..Default::default()
        };
        let result = scan_github_skills(&default_input(), &rig.read, &audit, &options)
            .await
            .unwrap();
        assert_eq!(result.skills.len(), 2);
        let outer = &result.skills[0];
        assert_eq!(outer.path, "a/SKILL.md");
        let outer_paths: Vec<&str> = outer.files.iter().map(|f| f.path.as_str()).collect();
        assert_eq!(outer_paths, ["SKILL.md", "x.txt"]);
        assert_eq!(outer.file_count, 2);
        let inner = &result.skills[1];
        let inner_paths: Vec<&str> = inner.files.iter().map(|f| f.path.as_str()).collect();
        assert_eq!(inner_paths, ["SKILL.md", "y.txt"]);
        // Candidate progress event emitted per skill.
        let candidates = seen
            .lock()
            .unwrap()
            .iter()
            .filter(|u| matches!(u, ScanUpdate::Candidate(_)))
            .count();
        assert_eq!(candidates, 2);
        assert_eq!(result.candidates.len(), 2);
        assert_eq!(result.connection_id.as_deref(), Some("conn-1"));
        assert_eq!(result.repository_id, "7");
        assert_eq!(result.repository_url, "https://github.com/owner/repo");
    }

    #[tokio::test]
    async fn repo_root_skill_dir_dot() {
        let mut blobs = HashMap::new();
        let entries = vec![
            blob_entry("SKILL.md", b"---\nname: Rooty\n---\n\nBody\n", &mut blobs),
            blob_entry("note.md", b"hi", &mut blobs),
        ];
        let rig = make_rig(entries, blobs);
        let audit = FakeAudit::empty();
        let result =
            scan_github_skills(&default_input(), &rig.read, &audit, &ScanOptions::default())
                .await
                .unwrap();
        assert_eq!(result.skills.len(), 1);
        assert_eq!(result.skills[0].path, "SKILL.md");
        assert_eq!(result.skills[0].name, "Rooty");
        let paths: Vec<&str> = result.skills[0]
            .files
            .iter()
            .map(|f| f.path.as_str())
            .collect();
        assert_eq!(paths, ["SKILL.md", "note.md"]);
    }

    #[tokio::test]
    async fn only_skill_path_exact_filter_and_repository_selects_all() {
        let build = || {
            let mut blobs = HashMap::new();
            let entries = vec![
                skill_md("a/SKILL.md", "A", &mut blobs),
                skill_md("b/SKILL.md", "B", &mut blobs),
            ];
            (entries, blobs)
        };
        let (entries, blobs) = build();
        let rig = make_rig(entries, blobs);
        let audit = FakeAudit::empty();
        let mut input = default_input();
        input.only_skill_path = Some("b/SKILL.md".to_string());
        let result = scan_github_skills(&input, &rig.read, &audit, &ScanOptions::default())
            .await
            .unwrap();
        assert_eq!(result.skills.len(), 1);
        assert_eq!(result.skills[0].path, "b/SKILL.md");

        let (entries, blobs) = build();
        let rig = make_rig(entries, blobs);
        let audit = FakeAudit::empty();
        let mut input = default_input();
        input.only_skill_path = Some("b/SKILL.md".to_string());
        input.package_mode = Some(PackageMode::Repository);
        let result = scan_github_skills(&input, &rig.read, &audit, &ScanOptions::default())
            .await
            .unwrap();
        assert_eq!(result.skills.len(), 2);
    }

    #[tokio::test]
    async fn multiple_skill_md_same_dir_errors_without_audit() {
        let mut blobs = HashMap::new();
        let entries = vec![
            skill_md("a/SKILL.md", "One", &mut blobs),
            blob_entry("a/skill.md", b"---\nname: Two\n---\n\nTwo\n", &mut blobs),
        ];
        let rig = make_rig(entries, blobs);
        let audit = FakeAudit::empty();
        let result =
            scan_github_skills(&default_input(), &rig.read, &audit, &ScanOptions::default())
                .await
                .unwrap();
        // Both roots are selected; each carries the error.
        assert_eq!(result.skills.len(), 2);
        for skill in &result.skills {
            assert_eq!(
                skill.error.as_deref(),
                Some("Multiple SKILL.md entrypoints share this package directory.")
            );
        }
        assert_eq!(audit.calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn zero_roots_early_return_shape() {
        let mut blobs = HashMap::new();
        let entries = vec![blob_entry("readme.txt", b"hi", &mut blobs)];
        let rig = make_rig(entries, blobs);
        let audit = FakeAudit::empty();
        let result =
            scan_github_skills(&default_input(), &rig.read, &audit, &ScanOptions::default())
                .await
                .unwrap();
        assert!(result.candidates.is_empty());
        assert!(result.skills.is_empty());
        assert_eq!(result.scan_bytes, 0);
        assert_eq!(result.commit_sha, sha40('b'));
        assert_eq!(result.tree_sha.as_deref(), Some("tree-sha"));
        assert_eq!(rig.release_count.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn limit_1000_packages() {
        let entries: Vec<TreeEntry> = (0..1001)
            .map(|i| {
                entry(
                    &format!("s{i}/SKILL.md"),
                    &format!("sha-{i}"),
                    "100644",
                    "blob",
                    Some(1),
                )
            })
            .collect();
        let rig = make_rig(entries, HashMap::new());
        let audit = FakeAudit::empty();
        let err = scan_github_skills(&default_input(), &rig.read, &audit, &ScanOptions::default())
            .await
            .unwrap_err();
        expect_unprocessable(
            &err,
            "Repository exceeds the 1,000 skill package scan limit.",
        );
        assert_eq!(rig.release_count.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn limit_10000_files() {
        let mut blobs = HashMap::new();
        let mut entries = vec![skill_md("a/SKILL.md", "Body", &mut blobs)];
        for i in 0..10001 {
            entries.push(entry(
                &format!("a/f{i}.txt"),
                &format!("sha-f{i}"),
                "100644",
                "blob",
                Some(0),
            ));
        }
        let rig = make_rig(entries, blobs);
        let audit = FakeAudit::empty();
        let err = scan_github_skills(&default_input(), &rig.read, &audit, &ScanOptions::default())
            .await
            .unwrap_err();
        expect_unprocessable(&err, "Skill packages exceed the 10,000 file scan limit.");
    }

    #[tokio::test]
    async fn limit_declared_100mb_via_size_fields() {
        let mut blobs = HashMap::new();
        let mut entries = vec![skill_md("a/SKILL.md", "Body", &mut blobs)];
        for i in 0..101 {
            entries.push(entry(
                &format!("a/f{i}.bin"),
                &format!("sha-d{i}"),
                "100644",
                "blob",
                Some(MAX_FILE_BYTES),
            ));
        }
        let rig = make_rig(entries, blobs);
        let audit = FakeAudit::empty();
        let err = scan_github_skills(&default_input(), &rig.read, &audit, &ScanOptions::default())
            .await
            .unwrap_err();
        expect_unprocessable(&err, "Skill packages exceed the 100 MB scan limit.");
    }

    #[tokio::test]
    async fn limit_actual_100mb_via_shared_blob() {
        // One shared 1MiB blob x101 copies: declared sizes are
        // None (0), actual counting is per copy.
        let shared = vec![b'x'; MAX_FILE_BYTES as usize];
        let mut blobs = HashMap::new();
        let mut entries = vec![skill_md("a/SKILL.md", "Body", &mut blobs)];
        blobs.insert("shared-sha".to_string(), shared);
        for i in 0..101 {
            entries.push(entry(
                &format!("a/f{i}.bin"),
                "shared-sha",
                "100644",
                "blob",
                None,
            ));
        }
        let rig = make_rig(entries, blobs);
        let audit = FakeAudit::empty();
        let err = scan_github_skills(&default_input(), &rig.read, &audit, &ScanOptions::default())
            .await
            .unwrap_err();
        expect_unprocessable(&err, "Skill packages exceed the 100 MB scan limit.");
        assert_eq!(rig.release_count.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn path_length_segment_limits_and_invalid_segment() {
        let long_path = format!("a/{}.txt", "x".repeat(4092));
        assert!(long_path.chars().count() > 4096);
        let rig = make_rig(
            vec![entry(&long_path, "s1", "100644", "blob", Some(1))],
            HashMap::new(),
        );
        let audit = FakeAudit::empty();
        let err = scan_github_skills(&default_input(), &rig.read, &audit, &ScanOptions::default())
            .await
            .unwrap_err();
        expect_unprocessable(
            &err,
            "Repository paths exceed the 4,096 character or 64-level scan limit.",
        );

        let deep: Vec<String> = (0..65).map(|i| format!("d{i}")).collect();
        let rig = make_rig(
            vec![entry(&deep.join("/"), "s2", "100644", "blob", Some(1))],
            HashMap::new(),
        );
        let audit = FakeAudit::empty();
        let err = scan_github_skills(&default_input(), &rig.read, &audit, &ScanOptions::default())
            .await
            .unwrap_err();
        expect_unprocessable(
            &err,
            "Repository paths exceed the 4,096 character or 64-level scan limit.",
        );

        let rig = make_rig(
            vec![entry("a/../b.txt", "s3", "100644", "blob", Some(1))],
            HashMap::new(),
        );
        let audit = FakeAudit::empty();
        let err = scan_github_skills(&default_input(), &rig.read, &audit, &ScanOptions::default())
            .await
            .unwrap_err();
        match &err {
            ScanError::InvalidPath(m) => assert_eq!(m, "Invalid skill file path"),
            other => panic!("expected InvalidPath, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn index_100k_path_cap_is_422() {
        let entries: Vec<TreeEntry> = (0..100_001)
            .map(|i| {
                entry(
                    &format!("f{i}.txt"),
                    &format!("sha-i{i}"),
                    "100644",
                    "blob",
                    None,
                )
            })
            .collect();
        let rig = make_rig(entries, HashMap::new());
        let audit = FakeAudit::empty();
        let err = scan_github_skills(&default_input(), &rig.read, &audit, &ScanOptions::default())
            .await
            .unwrap_err();
        expect_unprocessable(&err, "Repository exceeds the 100,000 path scan limit.");
    }

    #[tokio::test]
    async fn per_file_oversize_declared_and_actual_warn_exclude() {
        let mut blobs = HashMap::new();
        let mut entries = vec![skill_md("a/SKILL.md", "Body", &mut blobs)];
        // Declared oversize (size field), tiny content.
        blobs.insert("sha-big-declared".to_string(), b"tiny".to_vec());
        entries.push(entry(
            "a/big-declared.bin",
            "sha-big-declared",
            "100644",
            "blob",
            Some(MAX_FILE_BYTES + 1),
        ));
        // Actual oversize (content), declared small.
        let big = vec![b'y'; (MAX_FILE_BYTES + 1) as usize];
        blobs.insert("sha-big-actual".to_string(), big);
        entries.push(entry(
            "a/big-actual.bin",
            "sha-big-actual",
            "100644",
            "blob",
            Some(4),
        ));
        let rig = make_rig(entries, blobs);
        let audit = FakeAudit::empty();
        let result =
            scan_github_skills(&default_input(), &rig.read, &audit, &ScanOptions::default())
                .await
                .unwrap();
        let skill = &result.skills[0];
        assert!(skill.error.is_none(), "error: {:?}", skill.error);
        let paths: Vec<&str> = skill.files.iter().map(|f| f.path.as_str()).collect();
        assert_eq!(paths, ["SKILL.md"]);
        assert!(
            skill.warnings.iter().any(|w| {
                w == "a/big-declared.bin — Exceeds the 1 MB file limit; not included."
            })
        );
        assert!(
            skill.warnings.iter().any(|w| {
                w == "a/big-actual.bin — Exceeds the 1 MB file limit; not included."
            })
        );
    }

    #[tokio::test]
    async fn repository_batch_prefetch_oversize_actual_excluded() {
        // Declared small, actual >1MiB: the repository-mode
        // batch prefetch must not bypass the per-file
        // actual-size cap via the blob cache.
        let mut blobs = HashMap::new();
        let mut entries = vec![skill_md("a/SKILL.md", "Body", &mut blobs)];
        blobs.insert(
            "sha-big-actual".to_string(),
            vec![b'y'; (MAX_FILE_BYTES + 1) as usize],
        );
        entries.push(entry(
            "a/big-actual.bin",
            "sha-big-actual",
            "100644",
            "blob",
            Some(4),
        ));
        let rig = make_rig(entries, blobs);
        let audit = FakeAudit::empty();
        let mut input = default_input();
        input.package_mode = Some(PackageMode::Repository);
        let result = scan_github_skills(&input, &rig.read, &audit, &ScanOptions::default())
            .await
            .unwrap();
        assert!(
            rig.batch_calls.load(Ordering::SeqCst) > 0,
            "batch path exercised"
        );
        let skill = &result.skills[0];
        let paths: Vec<&str> = skill.files.iter().map(|f| f.path.as_str()).collect();
        assert_eq!(paths, ["SKILL.md"]);
        assert!(
            skill.warnings.iter().any(|w| {
                w == "a/big-actual.bin — Exceeds the 1 MB file limit; not included."
            })
        );
    }

    #[tokio::test]
    async fn repository_subset_batch_oversize_actual_excluded() {
        // Same bypass via the subset-dependency prefetch:
        // the oversize blob enters the shared cache during the
        // dependency walk and must still be excluded.
        let mut blobs = HashMap::new();
        let mut entries = vec![skill_md("a/SKILL.md", "[big](big-actual.bin)", &mut blobs)];
        blobs.insert(
            "sha-big-actual".to_string(),
            vec![b'y'; (MAX_FILE_BYTES + 1) as usize],
        );
        entries.push(entry(
            "a/big-actual.bin",
            "sha-big-actual",
            "100644",
            "blob",
            Some(4),
        ));
        let rig = make_rig(entries, blobs);
        let audit = FakeAudit::empty();
        let mut input = default_input();
        input.package_mode = Some(PackageMode::Repository);
        let options = ScanOptions {
            repository_subset: true,
            ..Default::default()
        };
        let result = scan_github_skills(&input, &rig.read, &audit, &options)
            .await
            .unwrap();
        assert!(
            rig.batch_calls.load(Ordering::SeqCst) > 0,
            "batch path exercised"
        );
        let skill = &result.skills[0];
        let paths: Vec<&str> = skill.files.iter().map(|f| f.path.as_str()).collect();
        assert_eq!(paths, ["SKILL.md"]);
        assert!(
            skill.warnings.iter().any(|w| {
                w == "a/big-actual.bin — Exceeds the 1 MB file limit; not included."
            })
        );
    }

    #[tokio::test]
    async fn read_blob_tracked_cache_hit_oversize_excluded() {
        // A cached oversize blob (however it entered the
        // cache) must be excluded on hit, without counting
        // toward the scan total.
        let big_entry = entry("a/big.bin", "sha-cached-big", "100644", "blob", Some(4));
        let mut snapshot_blobs = HashMap::new();
        snapshot_blobs.insert("sha-cached-big".to_string(), b"tiny".to_vec());
        let rig = make_rig(vec![big_entry.clone()], snapshot_blobs);
        let mut cache: HashMap<String, Vec<u8>> = HashMap::new();
        cache.insert(
            "sha-cached-big".to_string(),
            vec![b'z'; (MAX_FILE_BYTES + 1) as usize],
        );
        let mut total: u64 = 0;
        let got = read_blob_tracked(
            &big_entry,
            rig.read.snapshot.as_ref(),
            &mut cache,
            &mut total,
            &CancellationToken::new(),
        )
        .await
        .unwrap();
        assert!(got.is_none(), "cache-hit oversize must be excluded");
        assert_eq!(total, 0);
    }

    struct DefaultBatchSnapshot {
        entries: Vec<TreeEntry>,
        blobs: HashMap<String, Vec<u8>>,
    }

    #[async_trait]
    impl GitSkillSnapshot for DefaultBatchSnapshot {
        fn commit_sha(&self) -> &str {
            "unused"
        }
        fn entries(&self) -> &[TreeEntry] {
            &self.entries
        }
        async fn read_blob(
            &self,
            e: &TreeEntry,
            _cancel: &CancellationToken,
        ) -> Result<Vec<u8>, ScanError> {
            self.blobs
                .get(&e.sha)
                .cloned()
                .ok_or_else(|| ScanError::Provider("missing".to_string()))
        }
        async fn release(&self) -> Result<(), ScanError> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn trait_default_read_blobs_drops_oversize_actual() {
        let big = entry("a/big.bin", "sha-big", "100644", "blob", Some(4));
        let small = entry("a/small.txt", "sha-small", "100644", "blob", Some(1));
        let mut blobs = HashMap::new();
        blobs.insert(
            "sha-big".to_string(),
            vec![b'y'; (MAX_FILE_BYTES + 1) as usize],
        );
        blobs.insert("sha-small".to_string(), b"x".to_vec());
        let snap = DefaultBatchSnapshot {
            entries: vec![big.clone(), small.clone()],
            blobs,
        };
        let got = snap
            .read_blobs(&[big, small], &CancellationToken::new())
            .await
            .unwrap();
        assert!(!got.contains_key("sha-big"), "oversize actual dropped");
        assert_eq!(got.get("sha-small").map(Vec::len), Some(1));
    }

    #[tokio::test]
    async fn symlink_and_submodule_global_and_per_file_warnings() {
        let mut blobs = HashMap::new();
        let entries = vec![
            skill_md("a/SKILL.md", "Body", &mut blobs),
            entry("a/link.txt", "sha-link", "120000", "blob", Some(3)),
            entry("a/sub", "sha-sub", "160000", "commit", None),
            entry("outside-sub", "sha-outsub", "160000", "commit", None),
        ];
        let rig = make_rig(entries, blobs);
        let audit = FakeAudit::empty();
        let result =
            scan_github_skills(&default_input(), &rig.read, &audit, &ScanOptions::default())
                .await
                .unwrap();
        // Global warnings cover every symlink/submodule entry.
        assert!(
            result
                .warnings
                .iter()
                .any(|w| w == "a/link.txt — Symlink couldn’t be included.")
        );
        assert!(
            result
                .warnings
                .iter()
                .any(|w| w == "a/sub — Submodule couldn’t be included.")
        );
        assert!(
            result
                .warnings
                .iter()
                .any(|w| w == "outside-sub — Submodule couldn’t be included.")
        );
        let skill = &result.skills[0];
        // Excluded from files[] but counted in fileCount.
        assert_eq!(skill.file_count, 3);
        let paths: Vec<&str> = skill.files.iter().map(|f| f.path.as_str()).collect();
        assert_eq!(paths, ["SKILL.md"]);
        assert!(
            skill
                .warnings
                .iter()
                .any(|w| w == "a/link.txt — Symlink couldn’t be included.")
        );
        assert!(
            skill
                .warnings
                .iter()
                .any(|w| w == "a/sub — Submodule couldn’t be included.")
        );
    }

    #[tokio::test]
    async fn binary_skill_md_and_oversize_skill_md_errors() {
        // Binary SKILL.md (NUL) -> base64 -> error.
        let mut blobs = HashMap::new();
        let binary: Vec<u8> = vec![b'-', b'-', b'-', 0, b'x'];
        let entries = vec![blob_entry("a/SKILL.md", &binary, &mut blobs)];
        let rig = make_rig(entries, blobs);
        let audit = FakeAudit::empty();
        let result =
            scan_github_skills(&default_input(), &rig.read, &audit, &ScanOptions::default())
                .await
                .unwrap();
        assert_eq!(
            result.skills[0].error.as_deref(),
            Some("SKILL.md must contain UTF-8 text.")
        );
        assert_eq!(audit.calls.load(Ordering::SeqCst), 0);

        // Oversize SKILL.md (declared) -> excluded -> missing error.
        let mut blobs = HashMap::new();
        blobs.insert("sha-skill".to_string(), b"---\nname: X\n---\n".to_vec());
        let entries = vec![entry(
            "a/SKILL.md",
            "sha-skill",
            "100644",
            "blob",
            Some(MAX_FILE_BYTES + 1),
        )];
        let rig = make_rig(entries, blobs);
        let audit = FakeAudit::empty();
        let result =
            scan_github_skills(&default_input(), &rig.read, &audit, &ScanOptions::default())
                .await
                .unwrap();
        assert_eq!(
            result.skills[0].error.as_deref(),
            Some("SKILL.md couldn’t be included.")
        );
    }

    #[tokio::test]
    async fn script_kind_via_mode_and_shebang() {
        let mut blobs = HashMap::new();
        let mut entries = vec![skill_md("a/SKILL.md", "Body", &mut blobs)];
        entries.push(blob_entry("a/run.sh", b"#!/bin/sh\necho hi\n", &mut blobs));
        let tool = blob_entry("a/tool", b"plain text", &mut blobs);
        let tool = TreeEntry {
            mode: "100755".to_string(),
            ..tool
        };
        entries.push(tool);
        entries.push(blob_entry("a/notes.txt", b"hello", &mut blobs));
        let rig = make_rig(entries, blobs);
        let audit = FakeAudit::empty();
        let result =
            scan_github_skills(&default_input(), &rig.read, &audit, &ScanOptions::default())
                .await
                .unwrap();
        let kinds: HashMap<&str, &str> = result.skills[0]
            .inspection
            .files
            .iter()
            .map(|f| (f.path.as_str(), f.kind.as_str()))
            .collect();
        assert_eq!(kinds.get("SKILL.md"), Some(&"skill"));
        assert_eq!(kinds.get("run.sh"), Some(&"script"));
        assert_eq!(kinds.get("tool"), Some(&"script"));
        assert_eq!(kinds.get("notes.txt"), Some(&"other"));
        let tool_file = result.skills[0]
            .files
            .iter()
            .find(|f| f.path == "tool")
            .unwrap();
        assert!(tool_file.executable);
    }

    #[tokio::test]
    async fn audit_error_findings_join_into_error() {
        let mut blobs = HashMap::new();
        let entries = vec![
            skill_md("a/SKILL.md", "Body", &mut blobs),
            blob_entry("a/x.txt", b"x", &mut blobs),
        ];
        let rig = make_rig(entries, blobs);
        let audit = FakeAudit::new(vec![
            finding("bad_code", AuditSeverity::Error, "bad thing", Some("x.txt")),
            finding("worse", AuditSeverity::Error, "worse thing", None),
        ]);
        let result =
            scan_github_skills(&default_input(), &rig.read, &audit, &ScanOptions::default())
                .await
                .unwrap();
        assert_eq!(
            result.skills[0].error.as_deref(),
            Some("x.txt: bad thing a/SKILL.md: worse thing")
        );
    }

    #[tokio::test]
    async fn audit_error_quotes_untrusted_filename_without_changing_the_path() {
        let path = "a/note\nsecond: finding.sh";
        let mut blobs = HashMap::new();
        let entries = vec![
            skill_md("a/SKILL.md", "Body", &mut blobs),
            blob_entry(path, b"eval echo", &mut blobs),
        ];
        let rig = make_rig(entries, blobs);
        let result = scan_github_skills(
            &default_input(),
            &rig.read,
            &super::super::skill_audit::LocalSkillAudit,
            &ScanOptions::default(),
        )
        .await
        .unwrap();
        assert_eq!(
            result.skills[0].error.as_deref(),
            Some(
                r#""note\nsecond: finding.sh": Remote-fetch or dynamic execution pattern is not allowed."#
            )
        );
        assert!(
            result.skills[0]
                .files
                .iter()
                .any(|file| file.path == path[2..])
        );
    }

    #[tokio::test]
    async fn audit_warning_findings_reach_inspection_except_broken_link() {
        let mut blobs = HashMap::new();
        let entries = vec![skill_md("a/SKILL.md", "Body", &mut blobs)];
        let rig = make_rig(entries, blobs);
        let audit = FakeAudit::new(vec![
            finding("some_warning", AuditSeverity::Warning, "careful now", None),
            finding(
                "broken_internal_link",
                AuditSeverity::Warning,
                "broken link text",
                None,
            ),
        ]);
        let result =
            scan_github_skills(&default_input(), &rig.read, &audit, &ScanOptions::default())
                .await
                .unwrap();
        let warnings = &result.skills[0].inspection.warnings;
        assert!(warnings.iter().any(|w| w == "careful now"));
        assert!(!warnings.iter().any(|w| w == "broken link text"));
    }

    #[tokio::test]
    async fn inspection_references_and_requirements() {
        let body = "\
[guide](references/guide.md) [missing](references/missing.md) [outside](../outside.md) [bad](references/%zz.md)\n\
\n\
```md\n\
[fenced](references/fenced.md)\n\
```\n\
\n\
Prose `[prose](references/prose.md)` end. Inline `scripts/run.sh` and `scripts/gone.sh`.\n\
\n\
[refdef]: assets/diagram.png\n";
        let mut blobs = HashMap::new();
        let content = format!(
            "---\nname: 'Quoted Name'\ndescription: \"Desc here\"\ncompatibility: 'Needs Python 3'\n---\n\n{body}"
        );
        let entries = vec![
            blob_entry("a/SKILL.md", content.as_bytes(), &mut blobs),
            blob_entry("a/references/guide.md", b"guide", &mut blobs),
            blob_entry("a/scripts/run.sh", b"#!/bin/sh\n", &mut blobs),
            blob_entry("outside.md", b"out", &mut blobs),
        ];
        let rig = make_rig(entries, blobs);
        let audit = FakeAudit::empty();
        let result =
            scan_github_skills(&default_input(), &rig.read, &audit, &ScanOptions::default())
                .await
                .unwrap();
        let skill = &result.skills[0];
        assert_eq!(skill.name, "Quoted Name");
        assert_eq!(skill.description.as_deref(), Some("Desc here"));
        assert_eq!(
            skill.inspection.requirements.as_deref(),
            Some("Needs Python 3")
        );
        let refs: Vec<(&str, &str)> = skill
            .inspection
            .references
            .iter()
            .map(|r| (r.resolved_path.as_str(), r.kind.as_str()))
            .collect();
        // Present in-package targets produce no reference.
        assert!(!refs.iter().any(|(p, _)| *p == "a/references/guide.md"));
        assert!(!refs.iter().any(|(p, _)| *p == "a/scripts/run.sh"));
        // Fenced and prose-code links are stripped.
        assert!(!refs.iter().any(|(p, _)| p.contains("fenced")));
        assert!(!refs.iter().any(|(p, _)| p.contains("prose")));
        // Malformed % skipped.
        assert!(!refs.iter().any(|(p, _)| p.contains("%zz")));
        assert!(refs.contains(&("a/references/missing.md", "missing")));
        assert!(refs.contains(&("outside.md", "outside_package")));
        assert!(refs.contains(&("a/assets/diagram.png", "missing")));
        assert!(refs.contains(&("a/scripts/gone.sh", "missing")));
    }

    #[test]
    fn frontmatter_and_inline_prefix_parity() {
        // Duplicate keys: last wins (YAML/upstream).
        // Plain trailing comments are stripped. Non-string
        // plain scalars (number/bool/date) read as absent
        // (upstream typeof guards); quoted forms stay strings.
        let parsed = parse_frontmatter(
            "---\nname: First\nname: Second # chosen\ndescription: 123\ncompatibility: true\nwhen: 2024-01-01\nquoted: \"42\"\nplain: keep#hash\n---\nbody\n",
        );
        assert_eq!(parsed.get("name").map(String::as_str), Some("Second"));
        assert!(!parsed.contains_key("description"));
        assert!(!parsed.contains_key("compatibility"));
        assert!(!parsed.contains_key("when"));
        assert_eq!(parsed.get("quoted").map(String::as_str), Some("42"));
        assert_eq!(parsed.get("plain").map(String::as_str), Some("keep#hash"));
        let parsed = parse_frontmatter(
            "---\ndescription: >\n  One: and\n  two.\nkept: |-\n  a\n  b\nname: x\n---\nbody\n",
        );
        assert_eq!(parsed["description"], "One: and two.");
        assert_eq!(parsed["kept"], "a\nb");
        assert_eq!(parsed["name"], "x");
        // Inline-code named prefixes are case-insensitive
        // upstream (regex /i).
        assert!(is_resource_target("References/guide.md"));
        assert!(is_resource_target("Scripts/run.sh"));
        assert!(is_resource_target("ASSETS/diagram.png"));
        assert!(is_resource_target("references/guide.md"));
    }

    #[test]
    fn classify_and_snapshot_helpers() {
        assert_eq!(classify_inventory_kind("SKILL.md"), "skill");
        assert_eq!(classify_inventory_kind("docs/skill.md"), "skill");
        assert_eq!(classify_inventory_kind("references/x.md"), "reference");
        assert_eq!(classify_inventory_kind("scripts/run.sh"), "script");
        assert_eq!(classify_inventory_kind("assets/f.woff2"), "asset");
        assert_eq!(classify_inventory_kind("assets/pic.png"), "asset");
        assert_eq!(classify_inventory_kind("notes/readme.md"), "markdown");
        assert_eq!(
            classify_inventory_kind(".paperclip-repository/references/x.md"),
            "reference"
        );
        assert_eq!(classify_inventory_kind("data.bin"), "other");
        let binary = snapshot_file("x.bin", "other", &[0u8, 1, 2], false);
        assert_eq!(binary.encoding.as_deref(), Some("base64"));
        assert_eq!(skill_file_bytes(&binary), vec![0u8, 1, 2]);
        let text = snapshot_file("x.md", "markdown", b"hello", true);
        assert_eq!(text.encoding, None);
        assert!(text.executable);
        assert!(assert_skill_snapshot_path("a/b.txt").is_ok());
        assert!(assert_skill_snapshot_path("/abs.txt").is_err());
        assert!(assert_skill_snapshot_path("a//b.txt").is_err());
        assert!(assert_skill_snapshot_path("C:/x.txt").is_err());
        assert_eq!(encode_uri_component("a b/c?d"), "a%20b%2Fc%3Fd");
        assert_eq!(decode_uri_component("%zz"), None);
        assert_eq!(decode_uri_component("a%20b").as_deref(), Some("a b"));
    }

    fn many_root_files(count: usize, blobs: &mut HashMap<String, Vec<u8>>) -> Vec<TreeEntry> {
        (0..count)
            .map(|i| blob_entry(&format!("f{i}.txt"), b"x", blobs))
            .collect()
    }

    #[tokio::test]
    async fn fallback_subset_success_on_9990_limit() {
        let mut blobs = HashMap::new();
        let mut entries = vec![skill_md("a/SKILL.md", "Body", &mut blobs)];
        entries.extend(many_root_files(9990, &mut blobs));
        let rig = make_rig(entries, blobs);
        let audit = FakeAudit::empty();
        let mut input = default_input();
        input.package_mode = Some(PackageMode::Repository);
        let result = scan_github_skills_with_package_fallback(
            &input,
            &rig.read,
            &audit,
            &ScanOptions::default(),
        )
        .await
        .unwrap();
        assert_eq!(result.repository_subset, Some(true));
        assert_eq!(result.skills.len(), 1);
        assert!(result.repository_files.is_some());
        // First attempt + subset retry each opened a snapshot.
        assert_eq!(rig.opens.load(Ordering::SeqCst), 2);
        assert_eq!(rig.release_count.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn fallback_subset_fail_then_skills_mode_with_warning() {
        // SKILL.md references 62 shared 1MiB-declared files: the
        // subset closure exceeds 61MiB declared; root fillers push
        // the non-subset inventory over 9,990 first.
        let mut links = String::new();
        for i in 0..62 {
            links.push_str(&format!("[b{i}](../shared/big{i}.md) "));
        }
        let mut blobs = HashMap::new();
        let mut entries = vec![skill_md("a/SKILL.md", &links, &mut blobs)];
        for i in 0..62 {
            blobs.insert(format!("blob:shared/big{i}.md"), b"x".to_vec());
            entries.push(entry(
                &format!("shared/big{i}.md"),
                &format!("blob:shared/big{i}.md"),
                "100644",
                "blob",
                Some(MAX_FILE_BYTES),
            ));
        }
        entries.extend(many_root_files(9990 - 62, &mut blobs));
        let rig = make_rig(entries, blobs);
        let audit = FakeAudit::empty();
        let mut input = default_input();
        input.package_mode = Some(PackageMode::Repository);
        let result = scan_github_skills_with_package_fallback(
            &input,
            &rig.read,
            &audit,
            &ScanOptions::default(),
        )
        .await
        .unwrap();
        assert_eq!(result.package_mode, Some(PackageMode::Skills));
        assert_eq!(result.repository_subset, None);
        assert!(result.warnings.iter().any(|w| {
            w == "Only skill folders were included because the repository and its referenced files exceed the supported package size. Missing references are listed below."
        }));
    }

    #[tokio::test]
    async fn fallback_never_for_1000_limit_nor_skills_mode() {
        // 1000-package limit in repository mode: no retry.
        let entries: Vec<TreeEntry> = (0..1001)
            .map(|i| {
                entry(
                    &format!("s{i}/SKILL.md"),
                    &format!("sha-{i}"),
                    "100644",
                    "blob",
                    Some(1),
                )
            })
            .collect();
        let rig = make_rig(entries, HashMap::new());
        let audit = FakeAudit::empty();
        let mut input = default_input();
        input.package_mode = Some(PackageMode::Repository);
        let err = scan_github_skills_with_package_fallback(
            &input,
            &rig.read,
            &audit,
            &ScanOptions::default(),
        )
        .await
        .unwrap_err();
        expect_unprocessable(
            &err,
            "Repository exceeds the 1,000 skill package scan limit.",
        );
        assert_eq!(rig.opens.load(Ordering::SeqCst), 1);

        // Skills mode succeeds on first attempt; no subset retry.
        let mut blobs = HashMap::new();
        let mut entries = vec![skill_md("a/SKILL.md", "Body", &mut blobs)];
        entries.extend(many_root_files(9995, &mut blobs));
        let rig = make_rig(entries, blobs);
        let audit = FakeAudit::empty();
        let mut input = default_input();
        input.package_mode = Some(PackageMode::Skills);
        let result = scan_github_skills_with_package_fallback(
            &input,
            &rig.read,
            &audit,
            &ScanOptions::default(),
        )
        .await
        .unwrap();
        assert_eq!(result.repository_subset, None);
        assert_eq!(rig.opens.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn repo_mode_omits_unsafe_and_reinspects_affected_only() {
        let mut blobs = HashMap::new();
        let entries = vec![
            skill_md("a/SKILL.md", "Body", &mut blobs),
            blob_entry("a/evil.sh", b"evil", &mut blobs),
            skill_md("b/SKILL.md", "Body", &mut blobs),
            blob_entry("b/ok.sh", b"ok", &mut blobs),
        ];
        let rig = make_rig(entries, blobs);
        let audit = FakeAudit::new(vec![finding(
            "remote_fetch_exec",
            AuditSeverity::Error,
            "remote fetch detected",
            Some("a/evil.sh"),
        )]);
        let mut input = default_input();
        input.package_mode = Some(PackageMode::Repository);
        let result = scan_github_skills(&input, &rig.read, &audit, &ScanOptions::default())
            .await
            .unwrap();
        let repo_files = result.repository_files.as_ref().unwrap();
        assert!(!repo_files.iter().any(|f| f.path == "a/evil.sh"));
        assert!(repo_files.iter().any(|f| f.path == "b/ok.sh"));
        let skill_a = result
            .skills
            .iter()
            .find(|s| s.path == "a/SKILL.md")
            .unwrap();
        assert_eq!(skill_a.file_count, 1);
        assert!(!skill_a.inspection.files.iter().any(|f| f.path == "evil.sh"));
        assert!(
            skill_a
                .warnings
                .iter()
                .any(|w| { w == "a/evil.sh — remote fetch detected File not included." })
        );
        let skill_b = result
            .skills
            .iter()
            .find(|s| s.path == "b/SKILL.md")
            .unwrap();
        assert_eq!(skill_b.file_count, 2);
        assert!(skill_b.inspection.files.iter().any(|f| f.path == "ok.sh"));
        let package = result.repository_package.as_ref().unwrap();
        assert!(
            package
                .warnings
                .iter()
                .any(|w| w == "a/evil.sh — remote fetch detected File not included.")
        );
    }

    #[tokio::test]
    async fn repo_mode_reinspection_rejects_missing_and_binary_entrypoints() {
        let mut blobs = HashMap::new();
        let entries = vec![
            skill_md("omitted/SKILL.md", "Body", &mut blobs),
            blob_entry("binary/SKILL.md", b"\x00", &mut blobs),
            blob_entry("binary/support.sh", b"fixture", &mut blobs),
            skill_md("good/SKILL.md", "Body", &mut blobs),
        ];
        let rig = make_rig(entries, blobs);
        let audit = FakeAudit::new(
            ["omitted/SKILL.md", "binary/support.sh"]
                .into_iter()
                .map(|path| {
                    finding(
                        "remote_fetch_exec",
                        AuditSeverity::Error,
                        "omitted",
                        Some(path),
                    )
                })
                .collect(),
        );
        let mut input = default_input();
        input.package_mode = Some(PackageMode::Repository);
        let result = scan_github_skills(&input, &rig.read, &audit, &ScanOptions::default())
            .await
            .unwrap();

        assert_eq!(
            result
                .candidates
                .iter()
                .map(|candidate| (candidate.path.as_str(), candidate.error.as_deref()))
                .collect::<Vec<_>>(),
            vec![
                ("binary/SKILL.md", Some("SKILL.md must contain UTF-8 text.")),
                ("good/SKILL.md", None),
                ("omitted/SKILL.md", Some("SKILL.md couldn’t be included.")),
            ],
        );
    }

    #[tokio::test]
    async fn repo_mode_unsafe_without_path_is_422_and_other_errors_warn() {
        let build = || {
            let mut blobs = HashMap::new();
            let entries = vec![
                skill_md("a/SKILL.md", "Body", &mut blobs),
                blob_entry("a/x.txt", b"x", &mut blobs),
            ];
            (entries, blobs)
        };
        let (entries, blobs) = build();
        let rig = make_rig(entries, blobs);
        let audit = FakeAudit::new(vec![finding(
            "secret_exfiltration",
            AuditSeverity::Error,
            "leak",
            None,
        )]);
        let mut input = default_input();
        input.package_mode = Some(PackageMode::Repository);
        let err = scan_github_skills(&input, &rig.read, &audit, &ScanOptions::default())
            .await
            .unwrap_err();
        expect_unprocessable(&err, "Repository audit could not identify an unsafe file.");

        let (entries, blobs) = build();
        let rig = make_rig(entries, blobs);
        let audit = FakeAudit::new(vec![finding(
            "other_code",
            AuditSeverity::Error,
            "oops",
            Some("a/x.txt"),
        )]);
        let mut input = default_input();
        input.package_mode = Some(PackageMode::Repository);
        let result = scan_github_skills(&input, &rig.read, &audit, &ScanOptions::default())
            .await
            .unwrap();
        // Non-unsafe error: file retained, warning recorded. The
        // per-skill audit also sees it (path a/x.txt is not in the
        // relative skill file set, so the skill itself stays clean).
        assert!(
            result
                .repository_files
                .as_ref()
                .unwrap()
                .iter()
                .any(|f| f.path == "a/x.txt")
        );
        assert!(
            result
                .repository_package
                .as_ref()
                .unwrap()
                .warnings
                .iter()
                .any(|w| w == "a/x.txt: oops")
        );
        assert!(result.skills[0].error.is_none());
    }

    #[tokio::test]
    async fn release_exactly_once_on_success_and_mid_scan_error() {
        let mut blobs = HashMap::new();
        let entries = vec![skill_md("a/SKILL.md", "Body", &mut blobs)];
        let rig = make_rig(entries, blobs);
        let _ = scan_github_skills(
            &default_input(),
            &rig.read,
            &FakeAudit::empty(),
            &ScanOptions::default(),
        )
        .await
        .unwrap();
        assert_eq!(rig.release_count.load(Ordering::SeqCst), 1);

        let mut blobs = HashMap::new();
        let mut entries = vec![skill_md("a/SKILL.md", "Body", &mut blobs)];
        for i in 0..10001 {
            entries.push(entry(
                &format!("a/f{i}.txt"),
                &format!("sha-f{i}"),
                "100644",
                "blob",
                Some(0),
            ));
        }
        let rig = make_rig(entries, blobs);
        let _ = scan_github_skills(
            &default_input(),
            &rig.read,
            &FakeAudit::empty(),
            &ScanOptions::default(),
        )
        .await
        .unwrap_err();
        assert_eq!(rig.release_count.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn cancellation_before_repo_and_after_commits() {
        // Pre-cancelled: initial report throws, no api call.
        let rig = make_rig(vec![], HashMap::new());
        let token = CancellationToken::new();
        token.cancel();
        let options = ScanOptions {
            cancel: token,
            ..Default::default()
        };
        let err = scan_github_skills(&default_input(), &rig.read, &FakeAudit::empty(), &options)
            .await
            .unwrap_err();
        assert!(matches!(err, ScanError::Cancelled));
        assert_eq!(rig.api_calls.load(Ordering::SeqCst), 0);
        assert_eq!(rig.opens.load(Ordering::SeqCst), 0);

        // Cancel during commits call: read wrapper throws after,
        // snapshot never opened.
        let mut rig = make_rig(vec![], HashMap::new());
        let token = CancellationToken::new();
        rig.read.cancel_on = Some("/repos/Owner/Repo/commits/main".to_string());
        *rig.read.token.lock().unwrap() = Some(token.clone());
        let options = ScanOptions {
            cancel: token,
            ..Default::default()
        };
        let err = scan_github_skills(&default_input(), &rig.read, &FakeAudit::empty(), &options)
            .await
            .unwrap_err();
        assert!(matches!(err, ScanError::Cancelled));
        assert_eq!(rig.opens.load(Ordering::SeqCst), 0);
        assert_eq!(rig.release_count.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn read_blobs_absent_variant_still_scans_correctly() {
        let mut blobs = HashMap::new();
        let entries = vec![
            skill_md("a/SKILL.md", "Body", &mut blobs),
            blob_entry("a/x.txt", b"x", &mut blobs),
            blob_entry("a/y.txt", b"y", &mut blobs),
        ];
        let rig = rig_no_batch(entries, blobs);
        let audit = FakeAudit::empty();
        let mut input = default_input();
        input.package_mode = Some(PackageMode::Repository);
        let options = ScanOptions {
            repository_subset: true,
            ..Default::default()
        };
        let result = scan_github_skills(&input, &rig.read, &audit, &options)
            .await
            .unwrap();
        assert_eq!(result.repository_subset, Some(true));
        assert_eq!(result.skills[0].files.len(), 3);
        assert_eq!(rig.batch_calls.load(Ordering::SeqCst), 0);
    }

    fn clock_cell(start: u64) -> Arc<Mutex<u64>> {
        Arc::new(Mutex::new(start))
    }

    #[test]
    fn limiter_active_caps_and_idempotent_release() {
        let clock = clock_cell(0);
        let now = clock.clone();
        let limiter = Arc::new(create_skill_source_scan_limiter(move || {
            *now.lock().unwrap()
        }));
        let mut p1 = limiter.acquire("company-1", "caller-1").unwrap();
        // Same caller active -> retry 5.
        match limiter.acquire("company-1", "caller-1") {
            Err(ScanError::TooManyRequests {
                msg,
                code,
                retry_after_seconds,
            }) => {
                assert_eq!(code, "skill_source_scan_limited");
                assert_eq!(retry_after_seconds, 5);
                assert!(msg.contains("already running"));
            }
            Err(other) => panic!("expected TooManyRequests, got {other:?}"),
            Ok(_) => panic!("expected denied"),
        }
        // Different caller, same company: ok (company cap 2).
        let mut p2 = limiter.acquire("company-1", "caller-2").unwrap();
        // Third concurrent in company -> active denied.
        assert!(matches!(
            limiter.acquire("company-1", "caller-3"),
            Err(ScanError::TooManyRequests {
                retry_after_seconds: 5,
                ..
            })
        ));
        // Idempotent release frees the caller slot.
        p1.release();
        p1.release();
        let p3 = limiter.acquire("company-1", "caller-1").unwrap();
        drop(p3);
        p2.release();
    }

    #[test]
    fn limiter_scan_window_denied_not_charged_and_exact_expiry() {
        let clock = clock_cell(0);
        let now = clock.clone();
        let limiter = Arc::new(create_skill_source_scan_limiter(move || {
            *now.lock().unwrap()
        }));
        for _ in 0..30 {
            let mut p = limiter.acquire("company-1", "caller-1").unwrap();
            p.release();
        }
        // 31st scan at t=0 denied (scans cap 30, retry 60).
        match limiter.acquire("company-1", "caller-1") {
            Err(ScanError::TooManyRequests {
                retry_after_seconds: 60,
                msg,
                ..
            }) => assert!(msg.contains("Skill scan limit reached")),
            Err(other) => panic!("expected TooManyRequests, got {other:?}"),
            Ok(_) => panic!("expected denied"),
        }
        // Denied attempts near expiry must not be charged.
        *clock.lock().unwrap() = 59_999;
        for _ in 0..30 {
            assert!(limiter.acquire("company-1", "caller-1").is_err());
        }
        // Exactly 60_000 after t=0 scans: pruned (strict >).
        *clock.lock().unwrap() = 60_000;
        let mut p = limiter.acquire("company-1", "caller-1").unwrap();
        p.release();
    }

    #[test]
    fn limiter_download_caps_and_company_scan_cap() {
        let clock = clock_cell(0);
        let now = clock.clone();
        let limiter = Arc::new(create_skill_source_scan_limiter(move || {
            *now.lock().unwrap()
        }));
        let p = limiter.acquire("company-1", "caller-1").unwrap();
        for _ in 0..6 {
            p.before_download().unwrap();
        }
        match p.before_download() {
            Err(ScanError::TooManyRequests {
                retry_after_seconds: 60,
                msg,
                ..
            }) => assert!(msg.contains("Repository download limit reached")),
            Err(other) => panic!("expected TooManyRequests, got {other:?}"),
            Ok(_) => panic!("expected denied"),
        }
        drop(p);

        // Company scans cap 60 across distinct callers.
        let clock = clock_cell(0);
        let now = clock.clone();
        let limiter = Arc::new(create_skill_source_scan_limiter(move || {
            *now.lock().unwrap()
        }));
        for caller in 0..3 {
            for _ in 0..20 {
                let mut p = limiter
                    .acquire("company-1", &format!("caller-{caller}"))
                    .unwrap();
                p.release();
            }
        }
        match limiter.acquire("company-1", "caller-9") {
            Err(ScanError::TooManyRequests {
                msg,
                retry_after_seconds: 60,
                ..
            }) => assert!(msg.contains("Skill scan limit reached")),
            Err(other) => panic!("expected TooManyRequests, got {other:?}"),
            Ok(_) => panic!("expected denied"),
        }
    }

    // Phase 38 golden vectors (contract section 4, byte
    // column PINNED; locale column is upstream divergence
    // evidence only and is never asserted here).
    fn inv(path: &str, content: &str) -> InventoryFile {
        InventoryFile {
            path: path.to_string(),
            kind: "other".to_string(),
            content: content.to_string(),
            encoding: None,
            executable: false,
        }
    }

    #[test]
    fn snapshot_hash_golden_vectors_v0_to_v10() {
        // V0: empty file list is the sha256 of empty input.
        assert_eq!(
            skill_snapshot_hash(&[]),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        // V1
        assert_eq!(
            skill_snapshot_hash(&[inv("SKILL.md", "hello\n")]),
            "383df325b6e43c83be69a4e3baf45b4f09a6590226d961a617334242a037e643"
        );
        // V2a / V2b: the executable flag is hashed.
        assert_eq!(
            skill_snapshot_hash(&[inv("a.txt", "x")]),
            "17b1fcbb35e80a7050e160b931b0500cc7a0651c370ad9727f3c808ddb4927e4"
        );
        let exec = InventoryFile {
            executable: true,
            ..inv("a.txt", "x")
        };
        assert_eq!(
            skill_snapshot_hash(&[exec]),
            "98417a91d83bec5f1f7153d19fcd94c1cf97a8a8a16b9da34b808fe5cfefd7a3"
        );
        // V3: utf8 content, base64 content, and kind=script
        // all hash identically (`kind` excluded).
        let base64_hello = InventoryFile {
            content: "aGVsbG8=".to_string(),
            encoding: Some("base64".to_string()),
            ..inv("a.txt", "hello")
        };
        let script_kind = InventoryFile {
            kind: "script".to_string(),
            ..inv("a.txt", "hello")
        };
        for files in [
            vec![inv("a.txt", "hello")],
            vec![base64_hello],
            vec![script_kind],
        ] {
            assert_eq!(
                skill_snapshot_hash(&files),
                "0d73467c3395db1f3767a4c43f80bb801ab065c60d9df6b8aaf3ee33aafc37c9"
            );
        }
        // V4
        assert_eq!(
            skill_snapshot_hash(&[inv("a.txt", "")]),
            "5410dc2b79d0b2aae1e9c16dc9fc1fdb8e009a2809914527dd3c49cd14ecc039"
        );
        // V5: quote escaping in the JSON header.
        assert_eq!(
            skill_snapshot_hash(&[inv("we\"ird.md", "q")]),
            "0f68d56f730d47aa425847ffff53233a55906b0813cb739261fd1aa4bb676000"
        );
        // V6: non-ASCII path/content stay raw UTF-8.
        assert_eq!(
            skill_snapshot_hash(&[inv("ünïcode.md", "héllo")]),
            "8cdc1324c9290baafe2b6a759c4d43328b34eeec4f1e00be113e116770cd38eb"
        );
        // V7 (byte order differs from locale order).
        let run = InventoryFile {
            executable: true,
            ..inv("scripts/run.sh", "echo hi\n")
        };
        assert_eq!(
            skill_snapshot_hash(&[inv("SKILL.md", "# A\n"), run.clone()]),
            "d45b70e960ab13b6b2d63d1c46988fb271e04c9ed21939bbe0be1266b3d02b78"
        );
        assert_eq!(
            skill_snapshot_hash(&[run, inv("SKILL.md", "# A\n")]),
            "d45b70e960ab13b6b2d63d1c46988fb271e04c9ed21939bbe0be1266b3d02b78"
        );
        // V9 (byte order differs from locale order).
        assert_eq!(
            skill_snapshot_hash(&[inv("SKILL.md", "s"), inv("a.txt", "t")]),
            "4ceee58a45ee4808d866437f79e3b14a9d83bbda092270ecb43a515004f66568"
        );
        // V10: base64 bytes 00 01 02.
        let bin = InventoryFile {
            content: "AAEC".to_string(),
            encoding: Some("base64".to_string()),
            ..inv("bin.dat", "")
        };
        assert_eq!(
            skill_snapshot_hash(&[bin]),
            "8809efa890c515b016fc2d8e10fed48617334f530bfa63d035b733799912cbc4"
        );
    }

    #[test]
    fn snapshot_hash_v8_any_input_order() {
        let files = [inv("A.md", "A"), inv("Z.md", "Z"), inv("a.md", "a")];
        let expected = "cc5d4fcd4a25aba6d7c7181314227fa23de79cef1fbaa21939ebebc1bf3e6f99";
        assert_eq!(skill_snapshot_hash(&files), expected);
        let mut rotated = files.to_vec();
        rotated.rotate_left(1);
        assert_eq!(skill_snapshot_hash(&rotated), expected);
        let mut reversed = files.to_vec();
        reversed.reverse();
        assert_eq!(skill_snapshot_hash(&reversed), expected);
    }
}
