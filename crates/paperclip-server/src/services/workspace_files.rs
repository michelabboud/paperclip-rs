//! Looking at the files of a workspace (W2-10; TS
//! `services/workspace-file-resources.ts`). An agent writes there as the
//! same user, so it can put a link anywhere at any moment: a file is opened
//! part by part without links, along the path that was judged.
//!
//! All of it blocks: call it with `blocking`.

use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};

use axum::http::StatusCode;
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use paperclip_db::fmt_time;
use paperclip_db::workspace_files::FilePlace;
use serde_json::{Value, json};

use crate::error::ApiError;
use crate::services::agent_files::{About, FileError, Folder, MAX_FILE_BYTES};

const MOST_TEXT: u64 = 512 * 1024;
const MOST_MEDIA: u64 = 10 * 1024 * 1024;
const MOST_PATH: usize = 4096;
/// Of a file whose name does not say what it is.
const LOOKED_AT: u64 = 4096;
const MOST_LOOKED_THROUGH: usize = 5000;
const MOST_IN_FOLDER: usize = 100_000;
const MOST_DEPTH: usize = 20;
const PLAIN: &str = "text/plain; charset=utf-8";
const ANY: &str = "application/octet-stream";

/// Folders of tools, which are large and say nothing.
const DENIED: [&str; 15] = [
    ".git",
    ".paperclip",
    "node_modules",
    ".pnpm-store",
    ".yarn",
    ".cache",
    ".turbo",
    ".next",
    ".vite",
    ".vercel",
    "dist",
    "build",
    "coverage",
    "runtime-services",
    ".runtime",
];
const SECRETS: [&str; 6] = [
    "id_rsa",
    "id_ed25519",
    ".npmrc",
    ".pypirc",
    ".netrc",
    "kubeconfig",
];
const TEXTS: [&str; 30] = [
    "c", "cc", "conf", "cpp", "css", "csv", "go", "h", "java", "js", "json", "jsx", "log", "md",
    "mjs", "py", "rb", "rs", "sh", "sql", "toml", "ts", "tsx", "txt", "xml", "yaml", "yml", "html",
    "htm", "svg",
];

pub(crate) fn refused(why: &str, code: &str) -> ApiError {
    let status = StatusCode::UNPROCESSABLE_ENTITY;
    ApiError::detailed(status, why, code, json!({ "code": code }))
}

fn denied(why: &str, code: &str) -> ApiError {
    ApiError::detailed(StatusCode::FORBIDDEN, why, code, json!({ "code": code }))
}

fn outside() -> ApiError {
    denied(
        "Workspace file path is outside the workspace",
        "outside_workspace",
    )
}

/// The path from the top of a workspace, without `.` and `..`.
pub(crate) fn relative(said: &str) -> Result<String, ApiError> {
    let wrong = |why: &str| Err(refused(why, "invalid_path"));
    let said = said.trim();
    let drive = said.as_bytes();
    if said.is_empty() {
        return wrong("Workspace file path is required");
    }
    if said.len() > MOST_PATH {
        return wrong("Workspace file path is too long");
    }
    if said.contains('\0') {
        return wrong("Workspace file path contains an invalid character");
    }
    if said
        .get(..7)
        .is_some_and(|begin| begin.eq_ignore_ascii_case("file://"))
    {
        return wrong("File URLs are not supported");
    }
    if drive[0].is_ascii_alphabetic() && drive.get(1) == Some(&b':') {
        return wrong("Windows drive paths are not supported");
    }
    if said.starts_with('~') {
        return wrong("Home-relative paths are not supported");
    }
    if said.contains('\\') {
        return wrong("Workspace file paths must use forward slashes");
    }
    if said.starts_with('/') {
        return wrong("Workspace file path must be relative");
    }
    let mut parts = Vec::new();
    for part in said.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop().ok_or_else(outside)?;
            }
            part => parts.push(part),
        }
    }
    if parts.is_empty() {
        return Err(outside());
    }
    Ok(parts.join("/"))
}

/// Why nobody sees this path, if so.
pub(crate) fn hidden(path: &str) -> Option<&'static str> {
    let path = path.to_lowercase();
    let parts: Vec<&str> = path.split('/').filter(|part| !part.is_empty()).collect();
    if parts.iter().any(|part| DENIED.contains(part)) {
        return Some("denied_path_segment");
    }
    let name = parts.last().copied().unwrap_or_default();
    let folder = parts.iter().rev().nth(1).copied().unwrap_or_default();
    let is_secret = name == ".env"
        || name.starts_with(".env.")
        || [".pem", ".key", ".p12", ".pfx"]
            .iter()
            .any(|end| name.ends_with(end))
        || SECRETS.contains(&name)
        || parts.iter().any(|part| [".aws", ".ssh"].contains(part))
        || (folder == ".docker" && name == "config.json")
        || (folder == ".kube" && name == "config");
    is_secret.then_some("denied_secret")
}

pub(crate) fn require_shown(path: &str) -> Result<(), ApiError> {
    match hidden(path) {
        Some(code) => Err(denied("Workspace file path is denied by policy", code)),
        None => Ok(()),
    }
}

/// What a name says about a file: its type, and how it can be shown.
fn kind_of(path: &str) -> Option<(&'static str, &'static str)> {
    let ending = Path::new(path).extension()?.to_str()?.to_lowercase();
    Some(match ending.as_str() {
        "gif" => ("image/gif", "image"),
        "jpeg" | "jpg" => ("image/jpeg", "image"),
        "png" => ("image/png", "image"),
        "webp" => ("image/webp", "image"),
        "m4v" | "mp4" => ("video/mp4", "video"),
        "mov" => ("video/quicktime", "video"),
        "webm" => ("video/webm", "video"),
        "pdf" => ("application/pdf", "pdf"),
        "svg" => ("image/svg+xml", "text"),
        "html" | "htm" => ("text/html", "text"),
        ending if TEXTS.contains(&ending) => (PLAIN, "text"),
        _ => return None,
    })
}

fn most_of(preview: &str) -> u64 {
    match preview {
        "image" | "video" | "pdf" => MOST_MEDIA,
        _ => MOST_TEXT,
    }
}

fn is_text(bytes: &[u8]) -> bool {
    let is_control = |byte: &&u8| **byte < 32 && !b"\t\n\r".contains(byte);
    let controls = bytes.iter().filter(is_control).count();
    !bytes.contains(&0) && (bytes.is_empty() || controls * 50 < bytes.len())
}

/// A workspace, and its folder as it is on the disk.
#[derive(Debug, Clone)]
pub(crate) struct Place {
    pub about: FilePlace,
    /// None when it is not on this host.
    pub root: Option<PathBuf>,
    /// It should be on this host, but its folder is not there.
    pub is_gone: bool,
}

impl Place {
    pub(crate) fn find(places: Vec<FilePlace>) -> Vec<Self> {
        let find = |about: FilePlace| {
            let root = about.root.as_ref();
            let root = root.and_then(|root| std::fs::canonicalize(root).ok());
            let is_gone = root.is_none() && about.root.is_some();
            Self {
                about,
                root,
                is_gone,
            }
        };
        places.into_iter().map(find).collect()
    }

    /// Of which workspace something is.
    pub(crate) fn shown(&self) -> Value {
        json!({
            "provider": self.about.provider,
            "workspaceLabel": self.about.label,
            "workspaceKind": self.about.kind,
            "workspaceId": self.about.id,
            "projectId": self.about.project_id,
            "projectName": self.about.project_name,
        })
    }

    fn thing(&self, kind: &str, path: &str) -> Value {
        let mut shown = self.shown();
        let end = if kind == "directory" { "/" } else { "" };
        shown["kind"] = json!(kind);
        shown["title"] = json!(path.rsplit('/').next());
        shown["displayPath"] = match &self.about.project_name {
            Some(name) => json!(format!("{name} / {path}{end}")),
            None => json!(format!("{path}{end}")),
        };
        shown["contentType"] = Value::Null;
        shown["byteSize"] = Value::Null;
        shown["previewKind"] = json!("unsupported");
        shown["capabilities"] = json!({
            "preview": false, "download": false, "listChildren": kind == "directory",
        });
        shown
    }

    /// A file of a workspace that is somewhere else.
    pub(crate) fn elsewhere(&self, path: &str) -> Value {
        let mut shown = self.thing("remote_resource", path);
        shown["denialReason"] = json!("remote_workspace");
        shown
    }

    fn folder(&self, path: &str) -> Value {
        let mut shown = self.thing("directory", path);
        shown["denialReason"] = Value::Null;
        shown
    }

    /// Where a path leads, if it stays inside and may be seen there.
    fn reach(&self, path: &str) -> Result<PathBuf, ApiError> {
        require_shown(path)?;
        let missing = || ApiError::not_found("Workspace file not found");
        let root = self.root.as_ref().ok_or_else(missing)?;
        let real = std::fs::canonicalize(root.join(path)).map_err(|_| missing())?;
        let inside = real.strip_prefix(root).map_err(|_| outside())?;
        require_shown(inside.to_str().ok_or_else(missing)?)?;
        Ok(real)
    }

    pub(crate) fn look_at_folder(&self, path: &str) -> Result<FoundFolder, ApiError> {
        let real = self.reach(path)?;
        if !real.is_dir() {
            return Err(refused(
                "Workspace path is not a directory",
                "not_directory",
            ));
        }
        Ok(FoundFolder {
            shown: self.folder(path),
            real,
        })
    }

    pub(crate) fn look_at_file(&self, path: &str) -> Result<FoundFile, ApiError> {
        let real = self.reach(path)?;
        let no_file = || refused("Workspace file is not a regular file", "not_regular_file");
        if !real.is_file() {
            return Err(no_file());
        }
        let (folder, name) = real.parent().zip(real.file_name()).ok_or_else(no_file)?;
        let name = name.to_str().ok_or_else(no_file)?;
        let failed = |err: FileError| match err {
            FileError::Path | FileError::Link => no_file(),
            FileError::Limit(_) => refused("Workspace file is too large", "too_large"),
            FileError::Io(err) => unread(&err),
        };
        let missing = || ApiError::not_found("Workspace file not found");
        let folder = Folder::open(Path::new("/"), folder).map_err(failed)?;
        let file = folder.ok_or_else(missing)?.open_file(name);
        let mut file = file.map_err(failed)?.ok_or_else(missing)?;
        let about = file.metadata().map_err(|err| unread(&err))?;
        let mut kind = kind_of(path);
        if kind.is_none() {
            let begin = read_part(&mut file, LOOKED_AT)?;
            kind = is_text(&begin).then_some((PLAIN, "text"));
        }
        let (content_type, preview) = kind.unwrap_or((ANY, "unsupported"));
        let denial = if about.len() > most_of(preview) {
            Some("too_large")
        } else if preview == "unsupported" {
            Some("unsupported_content")
        } else {
            None
        };
        let mut shown = self.thing("file", path);
        shown["contentType"] = json!(content_type);
        shown["byteSize"] = json!(about.len());
        shown["previewKind"] = json!(preview);
        shown["denialReason"] = json!(denial);
        shown["capabilities"] = json!({
            "preview": denial.is_none(), "download": true, "listChildren": false,
        });
        Ok(FoundFile {
            shown,
            file,
            size: about.len(),
            content_type,
            preview,
            denial,
        })
    }

    fn listed_file(&self, path: &str, about: &About) -> Value {
        let (content_type, preview) = kind_of(path).unwrap_or((ANY, "unsupported"));
        // One with a second name, or that is larger, is not opened.
        let can_open = about.names == 1 && about.size <= MAX_FILE_BYTES;
        let is_shown = can_open && preview != "unsupported" && about.size <= most_of(preview);
        let mut shown = self.thing("file", path);
        shown["relativePath"] = json!(path);
        shown["contentType"] = json!(content_type);
        shown["byteSize"] = json!(about.size);
        shown["modifiedAt"] = json!(about.modified.map(fmt_time));
        shown["previewKind"] = json!(preview);
        shown["capabilities"] = json!({
            "preview": is_shown, "download": can_open, "listChildren": false,
        });
        shown
    }

    fn listed_folder(&self, path: &str, about: &About) -> Value {
        let mut shown = self.thing("directory", path);
        shown["relativePath"] = json!(path);
        shown["modifiedAt"] = json!(about.modified.map(fmt_time));
        shown
    }

    /// Files by their path, as those that git names. Links are left out.
    pub(crate) fn list_named(&self, paths: Vec<String>, page: &Page) -> List {
        let mut list = List {
            looked_through: paths.len().min(MOST_LOOKED_THROUGH),
            truncated: paths.len() > MOST_LOOKED_THROUGH,
            items: Vec::new(),
        };
        let Some(root) = &self.root else {
            return list;
        };
        let mut found = Vec::new();
        for path in paths.into_iter().take(MOST_LOOKED_THROUGH) {
            if hidden(&path).is_some() || !page.has(&path) || relative(&path).is_err() {
                continue;
            }
            let (folder, name) = path.rsplit_once('/').unwrap_or(("", &path));
            let folder = Folder::open(Path::new("/"), &root.join(folder));
            let about = folder.ok().flatten().map(|folder| folder.about(name));
            if let Some(Ok(Some(about))) = about
                && !about.is_folder
            {
                found.push(self.listed_file(&path, &about));
            }
        }
        found.sort_by_key(|item| by_name(item["relativePath"].as_str().unwrap_or_default()));
        list.truncated |= found.len() > page.offset + page.limit;
        let items = found.into_iter().skip(page.offset).take(page.limit);
        list.items = items.collect();
        list
    }

    /// The files and folders in a folder that may be seen: neither the path
    /// they are asked for by nor the one on the disk is hidden. And how many
    /// others there are.
    fn entries(&self, real: &Path, path: &str) -> (Vec<(String, String, About)>, usize) {
        let inside = self
            .root
            .as_ref()
            .and_then(|root| real.strip_prefix(root).ok());
        let Some(inside) = inside.and_then(Path::to_str) else {
            return (Vec::new(), 0);
        };
        // Opened without links: it may have been put in the place of another
        // since it was judged.
        let entries = Folder::open(Path::new("/"), real).and_then(|folder| {
            let entries = folder.map(|folder| folder.entries(MOST_IN_FOLDER));
            entries.transpose()
        });
        let entries = entries.unwrap_or_else(|err| {
            tracing::debug!(%err, "a folder of a workspace is not listed");
            None
        });
        let entries = entries.unwrap_or_default();
        let all = entries.len();
        let seen = entries.into_iter().filter_map(|(name, about)| {
            let about = about?;
            let path = below(path, &name);
            let is_seen = !name.contains('\\')
                && hidden(&path).is_none()
                && hidden(&below(inside, &name)).is_none();
            is_seen.then_some((name, path, about))
        });
        let seen: Vec<_> = seen.collect();
        let others = all - seen.len();
        (seen, others)
    }

    /// What is directly in a folder, its folders first.
    pub(crate) fn list_folder(&self, top: &Path, path: &str, page: &Page) -> List {
        let (mut entries, others) = self.entries(top, path);
        entries.sort_by_key(|(name, _, about)| (!about.is_folder, by_name(name)));
        let mut list = List::default();
        let mut found = 0;
        for (_, path, about) in entries {
            list.looked_through += 1;
            if list.looked_through > MOST_LOOKED_THROUGH {
                list.truncated = true;
                break;
            }
            if !page.has(&path) {
                continue;
            }
            found += 1;
            if found <= page.offset {
                continue;
            }
            if list.items.len() >= page.limit {
                list.truncated = true;
                break;
            }
            list.items.push(match about.is_folder {
                true => self.listed_folder(&path, &about),
                false => self.listed_file(&path, &about),
            });
        }
        list.looked_through += others;
        list
    }

    /// The files in a folder and all below it. With `newest` the one that was
    /// changed last comes first.
    pub(crate) fn list_all(&self, top: &Path, path: &str, newest: bool, page: &Page) -> List {
        let mut list = List::default();
        let mut found = Vec::new();
        let mut folders = std::collections::VecDeque::new();
        folders.push_back((top.to_owned(), path.to_owned(), 0));
        'all: while let Some((real, path, depth)) = folders.pop_front() {
            let (mut entries, others) = self.entries(&real, &path);
            // A folder may hold nothing but links, and there may be many.
            list.looked_through += others;
            if list.looked_through > MOST_LOOKED_THROUGH {
                list.truncated = true;
                break;
            }
            entries.sort_by_key(|(name, _, _)| by_name(name));
            for (name, path, about) in entries {
                list.looked_through += 1;
                if list.looked_through > MOST_LOOKED_THROUGH {
                    list.truncated = true;
                    break 'all;
                }
                if about.is_folder {
                    match depth < MOST_DEPTH {
                        true => folders.push_back((real.join(&name), path, depth + 1)),
                        false => list.truncated = true,
                    }
                } else if page.has(&path) {
                    found.push((path, about));
                    if !newest && found.len() > page.offset + page.limit {
                        break 'all;
                    }
                }
            }
        }
        if newest {
            found.sort_by(|(a, one), (b, other)| {
                other.modified.cmp(&one.modified).then_with(|| a.cmp(b))
            });
        }
        list.truncated |= found.len() > page.offset + page.limit;
        let items = found.iter().skip(page.offset).take(page.limit);
        list.items = items
            .map(|(path, about)| self.listed_file(path, about))
            .collect();
        list
    }
}

fn by_name(name: &str) -> (String, String) {
    (name.to_lowercase(), name.to_owned())
}

fn below(folder: &str, name: &str) -> String {
    match folder {
        "" => name.to_owned(),
        folder => format!("{folder}/{name}"),
    }
}

fn unread(err: &std::io::Error) -> ApiError {
    if err.kind() == std::io::ErrorKind::PermissionDenied {
        return refused("Workspace file cannot be read", "unreadable");
    }
    ApiError::internal(format!("a workspace file was not read: {err}"))
}

fn read_part(file: &mut File, most: u64) -> Result<Vec<u8>, ApiError> {
    use std::io::Seek;
    let mut bytes = Vec::new();
    let read = file.by_ref().take(most).read_to_end(&mut bytes);
    read.map_err(|err| unread(&err))?;
    file.rewind().map_err(|err| unread(&err))?;
    Ok(bytes)
}

pub(crate) struct FoundFolder {
    pub shown: Value,
    pub real: PathBuf,
}

/// An open file. It stays this one, whatever takes its place.
pub(crate) struct FoundFile {
    pub shown: Value,
    pub file: File,
    pub size: u64,
    pub content_type: &'static str,
    preview: &'static str,
    denial: Option<&'static str>,
}

impl FoundFile {
    /// What a page shows of it.
    pub(crate) fn content(mut self) -> Result<Value, ApiError> {
        if let Some(code) = self.denial {
            return Err(refused("Workspace file cannot be previewed", code));
        }
        let changed = || refused("Workspace file changed while being read", "file_changed");
        let before = self.file.metadata().and_then(|about| about.modified());
        let bytes = read_part(&mut self.file, self.size + 1)?;
        let after = self.file.metadata().and_then(|about| about.modified());
        if bytes.len() as u64 != self.size || before.ok() != after.ok() {
            return Err(changed());
        }
        if self.preview != "text" {
            let content = json!({ "encoding": "base64", "data": STANDARD.encode(&bytes) });
            return Ok(json!({ "resource": self.shown, "content": content }));
        }
        let begin = bytes.len().min(LOOKED_AT as usize);
        if !is_text(&bytes[..begin]) {
            return Err(refused(
                "Workspace file is not a text file",
                "binary_content",
            ));
        }
        let content = json!({ "encoding": "utf8", "data": String::from_utf8_lossy(&bytes) });
        Ok(json!({ "resource": self.shown, "content": content }))
    }
}

/// Which part of a list is wanted.
#[derive(Debug, Clone)]
pub(crate) struct Page {
    /// In lower case.
    pub words: Option<String>,
    pub limit: usize,
    pub offset: usize,
}

impl Page {
    fn has(&self, path: &str) -> bool {
        let words = self.words.as_ref();
        words.is_none_or(|words| path.to_lowercase().contains(words.as_str()))
    }
}

#[derive(Debug, Default)]
pub(crate) struct List {
    pub items: Vec<Value>,
    pub looked_through: usize,
    pub truncated: bool,
}

/// Where something was found.
pub(crate) enum Search<T> {
    Found(Place, T),
    /// The workspace that was asked for is not on this host.
    Elsewhere(Place),
    /// The task has none.
    NoPlace,
    /// None of them is on this host. The first of them.
    NoneHere(Place),
    /// It is in none of them. The first that is not on this host.
    Missing(ApiError, Option<Place>),
}

/// Look for something in each place. In `any` of them the first that has it
/// is taken; else what the only one says counts.
pub(crate) fn search<T>(
    places: Vec<Place>,
    any: bool,
    look: impl Fn(&Place) -> Result<T, ApiError>,
) -> Result<Search<T>, ApiError> {
    if places.is_empty() {
        return Ok(Search::NoPlace);
    }
    let mut elsewhere = None;
    let mut missing = ApiError::not_found("Workspace file not found");
    let mut is_none_here = true;
    for place in places {
        if place.root.is_none() && !place.is_gone {
            if !any {
                return Ok(Search::Elsewhere(place));
            }
            elsewhere.get_or_insert(place);
            continue;
        }
        is_none_here = false;
        match look(&place) {
            Ok(found) => return Ok(Search::Found(place, found)),
            Err(err @ ApiError::NotFound(_)) if any => missing = err,
            Err(err) => return Err(err),
        }
    }
    Ok(match elsewhere {
        Some(place) if is_none_here => Search::NoneHere(place),
        elsewhere => Search::Missing(missing, elsewhere),
    })
}

/// Look for it in the workspaces of other projects. Only one may have it.
pub(crate) fn search_others<T>(
    places: Vec<Place>,
    look: impl Fn(&Place) -> Result<T, ApiError>,
) -> Result<Option<(Place, T)>, ApiError> {
    let mut found = None;
    for place in places.into_iter().filter(|place| place.root.is_some()) {
        let one = match look(&place) {
            Ok(one) => one,
            Err(ApiError::NotFound(_)) => continue,
            Err(err) => return Err(err),
        };
        if found.replace((place, one)).is_some() {
            let code = "ambiguous_workspace_path";
            return Err(ApiError::detailed(
                StatusCode::CONFLICT,
                "Workspace path matched multiple project workspaces",
                code,
                json!({ "code": code, "matchCount": 2 }),
            ));
        }
    }
    Ok(found)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;
    use uuid::Uuid;

    struct Folders(PathBuf);

    impl Drop for Folders {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    impl Folders {
        fn new() -> Self {
            let top = std::env::temp_dir().join(format!("workspace-files-{}", Uuid::new_v4()));
            std::fs::create_dir_all(top.join("work")).unwrap();
            Self(top.canonicalize().unwrap())
        }

        fn write(&self, path: &str, bytes: &[u8]) {
            let path = self.0.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, bytes).unwrap();
        }

        fn place(&self, name: &str) -> Place {
            let root = self.0.join(name);
            let about = FilePlace {
                kind: paperclip_db::workspace_files::OF_PROJECT,
                id: Uuid::new_v4(),
                project_id: None,
                project_name: None,
                provider: "local_fs".to_owned(),
                label: "Main".to_owned(),
                root: Some(root.to_string_lossy().into_owned()),
                is_for_all: false,
            };
            Place {
                about,
                root: Some(root),
                is_gone: false,
            }
        }
    }

    fn why<T>(answer: Result<T, ApiError>) -> String {
        match answer {
            Ok(_) => "ok".to_owned(),
            Err(ApiError::Detailed { code, .. }) => code,
            Err(ApiError::NotFound(_)) => "not_found".to_owned(),
            Err(err) => err.to_string(),
        }
    }

    fn page(words: Option<&str>, limit: usize, offset: usize) -> Page {
        let words = words.map(str::to_owned);
        Page {
            words,
            limit,
            offset,
        }
    }

    fn paths(list: &List) -> Vec<&str> {
        let items = list.items.iter();
        items
            .map(|item| item["relativePath"].as_str().unwrap())
            .collect()
    }

    #[test]
    fn a_path_stays_below_the_top() {
        for (said, is) in [("a/./b//c", "a/b/c"), (" a/../b/ ", "b"), ("...", "...")] {
            assert_eq!(relative(said).unwrap(), is);
        }
        let long = "a".repeat(MOST_PATH + 1);
        for said in [
            "",
            " ",
            "/etc/passwd",
            "~/a",
            "C:/a",
            "c:a",
            "a\\b",
            "File:///a",
            "a\0b",
            &long,
        ] {
            assert_eq!(why(relative(said)), "invalid_path", "{said:?}");
        }
        for said in ["..", "a/../../b", ".", "a/.."] {
            assert_eq!(why(relative(said)), "outside_workspace", "{said:?}");
        }
    }

    #[test]
    fn secrets_and_tools_are_hidden() {
        for path in [
            ".env",
            "a/.ENV.local",
            "a/server.pem",
            ".ssh/config",
            "id_rsa",
            ".docker/config.json",
            "a/.kube/config",
            "x/.aws/a",
        ] {
            assert_eq!(hidden(path), Some("denied_secret"), "{path}");
        }
        for path in [".git/config", "a/node_modules/b", "Dist/a"] {
            assert_eq!(hidden(path), Some("denied_path_segment"), "{path}");
        }
        for path in [
            "env",
            ".environment",
            "a/config.json",
            "distant/a",
            "keys.md",
        ] {
            assert_eq!(hidden(path), None, "{path}");
        }
    }

    #[test]
    fn a_link_leads_nowhere_else() {
        let on = Folders::new();
        on.write("outside/a.md", b"Secret");
        on.write("work/.env", b"KEY=1");
        on.write("work/docs/a.md", b"Hello");
        let work = on.0.join("work");
        symlink(on.0.join("outside"), work.join("out")).unwrap();
        symlink(on.0.join("outside/a.md"), work.join("out.md")).unwrap();
        symlink(".env", work.join("harmless.md")).unwrap();
        symlink("docs", work.join("in")).unwrap();
        std::fs::hard_link(on.0.join("outside/a.md"), work.join("hard.md")).unwrap();
        let place = on.place("work");
        for (path, is) in [
            ("out/a.md", "outside_workspace"),
            ("out.md", "outside_workspace"),
            ("harmless.md", "denied_secret"),
            ("hard.md", "not_regular_file"),
            ("docs", "not_regular_file"),
            ("none.md", "not_found"),
            ("in/a.md", "ok"),
        ] {
            assert_eq!(why(place.look_at_file(path)), is, "{path}");
        }
        assert_eq!(why(place.look_at_folder("out")), "outside_workspace");
        assert_eq!(why(place.look_at_folder("docs/a.md")), "not_directory");
        assert_eq!(why(place.look_at_folder("in")), "ok");
        // A folder that was changed for a link since it was judged.
        let list = place.list_folder(&work.join("out"), "docs", &page(None, 9, 0));
        assert!(list.items.is_empty());
        // Hidden by where it is, whatever it is called.
        on.write("work/.docker/config.json", b"{}");
        symlink(".docker", work.join("tools")).unwrap();
        let tools = place.look_at_folder("tools").unwrap();
        for list in [
            place.list_folder(&tools.real, "tools", &page(None, 9, 0)),
            place.list_all(&tools.real, "tools", false, &page(None, 9, 0)),
        ] {
            assert!(list.items.is_empty());
        }
        // Links are in no list.
        let all = place.list_all(&work, "", false, &page(None, 100, 0));
        assert_eq!(paths(&all), ["hard.md", "docs/a.md"]);
        assert_eq!(all.items[0]["capabilities"]["download"], false);
        assert_eq!(all.items[1]["capabilities"]["download"], true);
        let named = ["out.md", "out/a.md", "in/a.md", "docs/a.md", "../a", ".env"];
        let named = named.map(str::to_owned).to_vec();
        let named = place.list_named(named, &page(None, 100, 0));
        assert_eq!(paths(&named), ["docs/a.md"]);
    }

    #[test]
    fn a_file_is_shown_as_what_it_is() {
        let on = Folders::new();
        on.write("work/a.png", b"\x89PNG");
        on.write("work/notes", "Grüße".as_bytes());
        on.write("work/binary", b"a\0b");
        on.write("work/wrong.txt", b"a\0b");
        on.write("work/empty.md", b"");
        on.write("work/big.txt", &vec![b'a'; MOST_TEXT as usize + 1]);
        on.write("work/full.txt", &vec![b'a'; MOST_TEXT as usize]);
        let place = on.place("work");
        let look = |path: &str| place.look_at_file(path).unwrap();
        let png = look("a.png").content().unwrap();
        assert_eq!(png["content"]["encoding"], "base64");
        assert_eq!(png["content"]["data"], STANDARD.encode(b"\x89PNG"));
        assert_eq!(png["resource"]["previewKind"], "image");
        let notes = look("notes").content().unwrap();
        assert_eq!(notes["content"]["data"], "Grüße");
        assert_eq!(look("empty.md").content().unwrap()["content"]["data"], "");
        assert!(look("full.txt").content().is_ok());
        for (path, is) in [
            ("binary", "unsupported_content"),
            ("wrong.txt", "binary_content"),
            ("big.txt", "too_large"),
        ] {
            assert_eq!(look(path).shown["capabilities"]["download"], true);
            assert_eq!(why(look(path).content()), is, "{path}");
        }
        let grows = look("notes");
        on.write("work/notes", b"It is longer than it was before");
        assert_eq!(why(grows.content()), "file_changed");
    }

    #[test]
    fn lists_come_in_pages() {
        let on = Folders::new();
        for path in ["B.md", "a.md", "c/d.md", "c/e/f.md", "node_modules/x.js"] {
            on.write(&format!("work/{path}"), b"1");
        }
        let (place, top) = (on.place("work"), on.0.join("work"));
        let first = place.list_folder(&top, "", &page(None, 2, 0));
        assert_eq!((paths(&first), first.truncated), (vec!["c", "a.md"], true));
        let rest = place.list_folder(&top, "", &page(None, 2, 2));
        assert_eq!((paths(&rest), rest.truncated), (vec!["B.md"], false));
        let below = place.list_folder(&top.join("c"), "c", &page(None, 9, 0));
        assert_eq!(paths(&below), ["c/e", "c/d.md"]);

        let all = place.list_all(&top, "", false, &page(None, 3, 0));
        assert_eq!(
            (paths(&all), all.truncated),
            (vec!["a.md", "B.md", "c/d.md"], true)
        );
        let some = place.list_all(&top, "", false, &page(Some("c/"), 9, 1));
        assert_eq!((paths(&some), some.truncated), (vec!["c/e/f.md"], false));

        let file = File::options().write(true).open(top.join("c/d.md"));
        let later = std::time::SystemTime::now() + std::time::Duration::from_secs(60);
        file.unwrap().set_modified(later).unwrap();
        let newest = place.list_all(&top, "", true, &page(None, 1, 0));
        assert_eq!(paths(&newest), ["c/d.md"]);
    }

    #[test]
    fn links_count_as_looked_at() {
        let on = Folders::new();
        on.write("work/z.md", b"1");
        for folder in ["a", "b"] {
            on.write(&format!("work/{folder}/a.md"), b"1");
            for link in 0..=MOST_LOOKED_THROUGH / 2 {
                let link = on.0.join(format!("work/{folder}/{link}"));
                symlink("none", link).unwrap();
            }
        }
        let (place, top) = (on.place("work"), on.0.join("work"));
        let all = place.list_all(&top, "", true, &page(None, 9, 0));
        assert!(all.truncated);
        assert_eq!(all.items.len(), 2);
        let one = place.list_folder(&top.join("a"), "a", &page(None, 9, 0));
        assert_eq!((paths(&one), one.truncated), (vec!["a/a.md"], false));
    }

    #[test]
    fn only_one_other_project_may_have_it() {
        let on = Folders::new();
        on.write("one/a.md", b"1");
        on.write("one/b.md", b"1");
        on.write("two/b.md", b"1");
        let places = || vec![on.place("one"), on.place("two")];
        let look = |path: &'static str| move |place: &Place| place.look_at_file(path);
        let found = search_others(places(), look("a.md")).unwrap();
        assert!(found.unwrap().0.root.unwrap().ends_with("one"));
        assert!(search_others(places(), look("c.md")).unwrap().is_none());
        assert_eq!(
            why(search_others(places(), look("b.md"))),
            "ambiguous_workspace_path"
        );
        // Of its own the first one counts.
        let own = search(places(), true, look("b.md")).unwrap();
        assert!(
            matches!(own, Search::Found(place, _) if place.about.root.as_ref().is_some_and(|root| root.ends_with("/one")))
        );
        let mut remote = on.place("one");
        remote.root = None;
        let own = search(vec![remote.clone()], true, look("b.md")).unwrap();
        assert!(matches!(own, Search::NoneHere(_)));
        let both = vec![remote.clone(), on.place("one")];
        let own = search(both, true, look("c.md")).unwrap();
        assert!(matches!(own, Search::Missing(_, Some(_))));
        let mut gone = remote.clone();
        gone.is_gone = true;
        let own = search(vec![gone.clone()], true, look("b.md")).unwrap();
        assert!(matches!(own, Search::Missing(_, None)));
        assert_eq!(why(search(vec![gone], false, look("b.md"))), "not_found");
        let own = search(vec![remote], false, look("b.md")).unwrap();
        assert!(matches!(own, Search::Elsewhere(_)));
    }
}
