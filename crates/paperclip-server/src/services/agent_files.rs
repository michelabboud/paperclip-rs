//! Files of a folder that agents write to as well (P16). An agent runs as
//! the same user, so it can put a link anywhere below at any moment. Each
//! part of a path is opened from the one before it, and links are refused
//! there, so that nothing changes between looking and opening. Mirrors TS
//! `agent-instruction-files.ts` and the reading half of `agent-file-store.ts`.
//!
//! All of it blocks: call it with [`blocking`].

use std::ffi::{CStr, CString};
use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::fs::PermissionsExt;
use std::path::{Component, Path, PathBuf};
use std::time::SystemTime;

use nix::dir::Dir;
use nix::errno::Errno;
use nix::fcntl::{OFlag, openat, renameat};
use nix::sys::stat::{FchmodatFlags, Mode, SFlag, fchmodat, mkdirat};
use nix::unistd::{UnlinkatFlags, unlinkat};
use serde_json::json;
use sha2::{Digest, Sha256};
use time::OffsetDateTime;
use uuid::Uuid;

use crate::error::ApiError;

/// What is edited as text, and what a run is told, is no larger.
pub(crate) const MAX_TEXT_BYTES: u64 = 1024 * 1024;
pub(crate) const MAX_FILE_BYTES: u64 = 256 * 1024 * 1024;
const MAX_FOLDER_BYTES: u64 = 2 * 1024 * 1024 * 1024;
const MAX_ENTRIES: usize = 100_000;
/// Folders in folders. Each one is a file held open while it is read.
pub(crate) const MAX_DEPTH: usize = 64;
/// The same for what is removed, which may be deeper than what is kept.
const MAX_REMOVED_DEPTH: usize = 256;
const MAX_PATH_LENGTH: usize = 512;

/// What a settings page has always shown for text kept in the settings.
pub(crate) const LEGACY_PROMPT: &str = "promptTemplate.legacy.md";

#[derive(Debug, thiserror::Error)]
pub(crate) enum FileError {
    #[error("Use a relative instructions path without traversal")]
    Path,
    #[error("Instructions require regular files and directories without links")]
    Link,
    #[error("{0}")]
    Limit(String),
    #[error("the files of the agent cannot be reached: {0}")]
    Io(#[from] std::io::Error),
}

impl From<Errno> for FileError {
    fn from(err: Errno) -> Self {
        match err {
            // What a link, or a file in the place of a folder, answers.
            Errno::ELOOP | Errno::ENOTDIR | Errno::EMLINK | Errno::ENXIO => Self::Link,
            other => Self::Io(other.into()),
        }
    }
}

impl From<FileError> for ApiError {
    fn from(err: FileError) -> Self {
        let code = match &err {
            FileError::Path | FileError::Link => "INSTRUCTION_PATH_INVALID",
            FileError::Limit(_) => "AGENT_FILES_LIMIT_EXCEEDED",
            FileError::Io(cause) => {
                tracing::warn!(%cause, "the files of an agent cannot be reached");
                return ApiError::internal("The files of the agent cannot be reached");
            }
        };
        let status = axum::http::StatusCode::UNPROCESSABLE_ENTITY;
        ApiError::detailed(status, err.to_string(), code, json!({}))
    }
}

type FileResult<T> = Result<T, FileError>;

/// Do a change to its end, also when whoever asked for it has gone. Else it
/// would stop between its files and its settings.
pub(crate) async fn to_the_end<T: Send + 'static>(
    work: impl Future<Output = Result<T, ApiError>> + Send + 'static,
) -> Result<T, ApiError> {
    let done = tokio::spawn(work).await;
    done.map_err(|_| ApiError::internal("The change could not be finished"))?
}

/// Do what blocks, away from the work of others.
pub(crate) async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, ApiError> + Send + 'static,
) -> Result<T, ApiError> {
    let done = tokio::task::spawn_blocking(work).await;
    done.map_err(|_| ApiError::internal("The files of the agent cannot be reached"))?
}

/// A path below the folder, as TS `instructionPath` allows it.
pub(crate) fn file_path(raw: &str) -> FileResult<&str> {
    let drive = raw.as_bytes().get(1) == Some(&b':') && raw.as_bytes()[0].is_ascii_alphabetic();
    let bad = raw.is_empty()
        || raw.len() > MAX_PATH_LENGTH
        || raw.contains(['\0', '\\'])
        || drive
        || raw.split('/').any(|part| matches!(part, "" | "." | ".."));
    if bad { Err(FileError::Path) } else { Ok(raw) }
}

/// A path without `.` and `..`, which nothing on disk is asked for.
pub(crate) fn cleaned(path: &Path) -> PathBuf {
    let mut whole = PathBuf::new();
    for part in path.components() {
        match part {
            Component::ParentDir => {
                whole.pop();
            }
            Component::CurDir => {}
            other => whole.push(other),
        }
    }
    whole
}

/// How a folder on the way is opened: to go through it, which does not take
/// the right to list it.
fn through() -> OFlag {
    #[cfg(target_os = "linux")]
    let how = OFlag::O_PATH;
    #[cfg(not(target_os = "linux"))]
    let how = OFlag::O_RDONLY;
    how | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC
}

fn below(folder: &OwnedFd, name: &str, make: bool) -> FileResult<Option<OwnedFd>> {
    if make {
        match mkdirat(folder, name, Mode::S_IRWXU) {
            Ok(()) | Err(Errno::EEXIST) => {}
            Err(err) => return Err(err.into()),
        }
    }
    match openat(folder, name, through(), Mode::empty()) {
        Ok(found) => Ok(Some(found)),
        Err(Errno::ENOENT) => Ok(None),
        Err(err) => Err(err.into()),
    }
}

/// A file as it is now.
#[derive(Debug, Clone)]
pub(crate) struct Inspected {
    pub size: u64,
    pub hash: String,
    /// Its content, unless it is larger than what was asked for.
    pub bytes: Option<Vec<u8>>,
    pub modified: Option<SystemTime>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Listed {
    pub path: String,
    pub size: u64,
}

/// What a name in a folder stands for: a file or a folder, and no link.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct About {
    pub is_folder: bool,
    pub size: u64,
    /// None for a time that cannot be written.
    pub modified: Option<OffsetDateTime>,
    /// How many names the file has.
    pub names: u64,
}

impl About {
    fn of(about: &nix::sys::stat::FileStat) -> Option<Self> {
        let kind = SFlag::from_bits_truncate(about.st_mode) & SFlag::S_IFMT;
        let is_folder = kind == SFlag::S_IFDIR;
        (is_folder || kind == SFlag::S_IFREG).then(|| Self {
            is_folder,
            size: u64::try_from(about.st_size).unwrap_or_default(),
            modified: time_at(about.st_mtime, about.st_mtime_nsec),
            // Its type is another one on other systems.
            #[allow(clippy::unnecessary_cast)]
            names: about.st_nlink as u64,
        })
    }
}

fn time_at(seconds: i64, nanos: i64) -> Option<OffsetDateTime> {
    let at = OffsetDateTime::from_unix_timestamp(seconds).ok()?;
    let at = at.replace_nanosecond(u32::try_from(nanos).ok()?).ok()?;
    (at.year() >= 0).then_some(at)
}

/// Which files a list leaves out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Leaving {
    Nothing,
    /// What tools leave behind in a folder of the host.
    Clutter,
}

/// What is left when the server stops while it writes.
fn is_half_written(name: &str) -> bool {
    let id = name.strip_prefix(".instruction-");
    let id = id.and_then(|rest| rest.strip_suffix(".tmp"));
    id.is_some_and(|id| Uuid::parse_str(id).is_ok())
}

fn is_clutter(name: &str, is_folder: bool) -> bool {
    const FOLDERS: [&str; 9] = [
        ".git",
        ".nox",
        ".pytest_cache",
        ".ruff_cache",
        ".tox",
        ".venv",
        "__pycache__",
        "node_modules",
        "venv",
    ];
    const FILES: [&str; 3] = [".DS_Store", "Thumbs.db", "Desktop.ini"];
    if is_folder {
        FOLDERS.contains(&name)
    } else {
        FILES.contains(&name)
            || name.starts_with("._")
            || name.ends_with(".pyc")
            || name.ends_with(".pyo")
    }
}

/// An open folder. It stays this one, whatever takes its place on disk.
#[derive(Debug)]
pub(crate) struct Folder {
    top: OwnedFd,
}

impl Folder {
    /// Open a folder, or say that there is none. `path` is absolute; `base`
    /// is the start of it that whoever runs the server chose, and may be
    /// reached through links.
    pub(crate) fn open(base: &Path, path: &Path) -> FileResult<Option<Self>> {
        Self::reach(base, path, false)
    }

    /// Open a folder, and make what is missing of it below `base`.
    pub(crate) fn make(base: &Path, path: &Path) -> FileResult<Self> {
        Self::reach(base, path, true)?.ok_or(FileError::Path)
    }

    fn reach(base: &Path, path: &Path, make: bool) -> FileResult<Option<Self>> {
        let rest = path.strip_prefix(base).map_err(|_| FileError::Path)?;
        if make {
            std::fs::create_dir_all(base)?;
        }
        let flags = through() & !OFlag::O_NOFOLLOW;
        let mut top = match nix::fcntl::open(base, flags, Mode::empty()) {
            Ok(top) => top,
            Err(Errno::ENOENT) => return Ok(None),
            Err(err) => return Err(err.into()),
        };
        for part in rest.components() {
            let Component::Normal(name) = part else {
                return Err(FileError::Path);
            };
            let name = name.to_str().ok_or(FileError::Path)?;
            match below(&top, name, make)? {
                Some(next) => top = next,
                None => return Ok(None),
            }
        }
        Ok(Some(Self { top }))
    }

    /// The folder a file is in, and its name there.
    fn parent<'p>(&self, path: &'p str, make: bool) -> FileResult<Option<(OwnedFd, &'p str)>> {
        let path = file_path(path)?;
        let (folders, name) = match path.rsplit_once('/') {
            Some((folders, name)) => (Some(folders), name),
            None => (None, path),
        };
        let mut at = self.top.try_clone()?;
        for part in folders.into_iter().flat_map(|all| all.split('/')) {
            match below(&at, part, make)? {
                Some(next) => at = next,
                None => return Ok(None),
            }
        }
        Ok(Some((at, name)))
    }

    /// Open a file to read it. A second name for another file counts as a
    /// link, and what is no file is not waited for.
    pub(crate) fn open_file(&self, path: &str) -> FileResult<Option<File>> {
        let Some((folder, name)) = self.parent(path, false)? else {
            return Ok(None);
        };
        let flags = OFlag::O_RDONLY | OFlag::O_NOFOLLOW | OFlag::O_NONBLOCK | OFlag::O_CLOEXEC;
        let file = match openat(&folder, name, flags, Mode::empty()) {
            Ok(file) => File::from(file),
            Err(Errno::ENOENT) => return Ok(None),
            Err(err) => return Err(err.into()),
        };
        let about = nix::sys::stat::fstat(&file)?;
        let kind = SFlag::from_bits_truncate(about.st_mode) & SFlag::S_IFMT;
        if kind != SFlag::S_IFREG || about.st_nlink != 1 {
            return Err(FileError::Link);
        }
        if u64::try_from(about.st_size).unwrap_or(u64::MAX) > MAX_FILE_BYTES {
            return Err(too_large(path));
        }
        Ok(Some(file))
    }

    /// What is directly in the folder under this name, if it is no link.
    pub(crate) fn about(&self, name: &str) -> FileResult<Option<About>> {
        let nofollow = nix::fcntl::AtFlags::AT_SYMLINK_NOFOLLOW;
        match nix::sys::stat::fstatat(&self.top, name, nofollow) {
            Ok(about) => Ok(About::of(&about)),
            Err(Errno::ENOENT) => Ok(None),
            Err(err) => Err(err.into()),
        }
    }

    /// What is directly in it, of the first `most` names. None for what is
    /// neither a file nor a folder, as a link.
    pub(crate) fn entries(&self, most: usize) -> FileResult<Vec<(String, Option<About>)>> {
        let flags = OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_CLOEXEC;
        let mut all = Dir::openat(self.top.as_fd(), ".", flags, Mode::empty())?;
        let mut found = Vec::new();
        for entry in all.iter().take(most) {
            let entry = entry?;
            // A name that is no text cannot be asked for either.
            let Ok(name) = entry.file_name().to_str() else {
                continue;
            };
            if !matches!(name, "." | "..") {
                found.push((name.to_owned(), self.about(name)?));
            }
        }
        Ok(found)
    }

    /// Read a file, and keep its content when it has `keep` bytes or less.
    pub(crate) fn inspect(&self, path: &str, keep: u64) -> FileResult<Option<Inspected>> {
        let Some(file) = self.open_file(path)? else {
            return Ok(None);
        };
        let about = file.metadata()?;
        // It may grow while it is read.
        let mut file = file.take(MAX_FILE_BYTES + 1);
        let (mut digest, mut size) = (Sha256::new(), 0);
        let mut bytes = (about.len() <= keep).then(Vec::new);
        let mut buffer = vec![0; 64 * 1024];
        loop {
            let read = file.read(&mut buffer)?;
            if read == 0 {
                break;
            }
            size += read as u64;
            digest.update(&buffer[..read]);
            if size > keep {
                bytes = None;
            }
            if let Some(bytes) = &mut bytes {
                bytes.extend_from_slice(&buffer[..read]);
            }
        }
        if size > MAX_FILE_BYTES {
            return Err(too_large(path));
        }
        Ok(Some(Inspected {
            size,
            hash: hex(digest),
            bytes,
            modified: about.modified().ok(),
        }))
    }

    /// Every file below, by name. Links and what is no file are left out.
    pub(crate) fn list(&self, leaving: Leaving) -> FileResult<Vec<Listed>> {
        let mut found = Vec::new();
        let mut entries = 0;
        walk(&self.top, "", 0, leaving, &mut entries, &mut found)?;
        found.sort_by_key(|one| (one.path.to_lowercase(), one.path.clone()));
        Ok(found)
    }

    /// Put a file in its place at once: whoever reads it sees the one before
    /// or this one, and a link in its place is replaced, not followed.
    pub(crate) fn write(&self, path: &str, bytes: &[u8]) -> FileResult<()> {
        self.place(path, (false, true), |file| Ok(file.write_all(bytes)?))
    }

    /// The same for a file that somebody may have to run, and that is gone
    /// after a power loss.
    pub(crate) fn write_new(&self, path: &str, bytes: &[u8], can_run: bool) -> FileResult<()> {
        self.place(path, (can_run, false), |file| Ok(file.write_all(bytes)?))
    }

    /// Put a file of this folder at the same place in another one. Gives its
    /// hash and size, or nothing when there is none.
    ///
    /// `lasting` ones are on the disk before the next step.
    pub(crate) fn copy_to(
        &self,
        path: &str,
        to: &Self,
        lasting: bool,
    ) -> FileResult<Option<(String, u64)>> {
        let Some(mut from) = self.open_file(path)? else {
            return Ok(None);
        };
        let can_run = from.metadata()?.permissions().mode() & 0o100 != 0;
        let (mut digest, mut size) = (Sha256::new(), 0);
        to.place(path, (can_run, lasting), |file| {
            let mut buffer = vec![0; 64 * 1024];
            loop {
                let read = from.read(&mut buffer)?;
                if read == 0 {
                    return Ok(());
                }
                size += read as u64;
                if size > MAX_FILE_BYTES {
                    return Err(too_large(path));
                }
                digest.update(&buffer[..read]);
                file.write_all(&buffer[..read])?;
            }
        })?;
        Ok(Some((hex(digest), size)))
    }

    fn place(
        &self,
        path: &str,
        (can_run, lasting): (bool, bool),
        fill: impl FnOnce(&mut File) -> FileResult<()>,
    ) -> FileResult<()> {
        let (folder, name) = self.parent(path, true)?.ok_or(FileError::Path)?;
        // What is there may be a file, and nothing else.
        self.open_file(path)?;
        let new = format!(".instruction-{}.tmp", Uuid::new_v4());
        let flags =
            OFlag::O_WRONLY | OFlag::O_CREAT | OFlag::O_EXCL | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC;
        let mut mode = Mode::S_IRUSR | Mode::S_IWUSR;
        mode.set(Mode::S_IXUSR, can_run);
        let mut file = File::from(openat(&folder, new.as_str(), flags, mode)?);
        let written = fill(&mut file)
            .and_then(|()| match lasting {
                true => Ok(file.sync_all()?),
                false => Ok(()),
            })
            .and_then(|()| Ok(renameat(&folder, new.as_str(), &folder, name)?));
        if written.is_err() {
            let _ = unlinkat(&folder, new.as_str(), UnlinkatFlags::NoRemoveDir);
        }
        written
    }

    pub(crate) fn remove(&self, path: &str) -> FileResult<()> {
        let Some((folder, name)) = self.parent(path, false)? else {
            return Ok(());
        };
        match unlinkat(&folder, name, UnlinkatFlags::NoRemoveDir) {
            Ok(()) | Err(Errno::ENOENT) => Ok(()),
            // A folder of that name.
            Err(Errno::EISDIR | Errno::EPERM) => Err(FileError::Link),
            Err(err) => Err(err.into()),
        }
    }

    /// Remove what has this name here, with all that is in it. A link goes,
    /// and what it leads to stays.
    pub(crate) fn remove_all(&self, name: &str) -> FileResult<()> {
        let name = CString::new(name).map_err(|_| FileError::Path)?;
        remove_tree(&self.top, &name, 0)
    }

    /// Have all that was written here on the disk before what comes next.
    #[cfg(target_os = "linux")]
    pub(crate) fn settle(&self) -> FileResult<()> {
        // Not a handle that only names it.
        let flags = OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_CLOEXEC;
        let top = openat(&self.top, ".", flags, Mode::empty())?;
        Ok(nix::unistd::syncfs(&top)?)
    }

    /// Remove the folders above a file that was removed, up to the first one
    /// that something is in.
    pub(crate) fn remove_empty_above(&self, path: &str) -> FileResult<()> {
        let mut path = file_path(path)?;
        while let Some((above, _)) = path.rsplit_once('/') {
            if let Some((folder, name)) = self.parent(above, false)? {
                match unlinkat(&folder, name, UnlinkatFlags::RemoveDir) {
                    Ok(()) | Err(Errno::ENOENT) => {}
                    // POSIX lets a folder that is not empty say either.
                    Err(Errno::ENOTEMPTY | Errno::EEXIST) => return Ok(()),
                    Err(err) => return Err(err.into()),
                }
            }
            path = above;
        }
        Ok(())
    }

    /// The bytes and entries there are, with the limits held to what would
    /// be there with `more` bytes and entries.
    pub(crate) fn require_room(&self, more: u64, entries: usize) -> FileResult<()> {
        let files = self.list(Leaving::Nothing)?;
        let size: u64 = files.iter().map(|file| file.size).sum();
        require_limits(size + more, files.len() + entries)
    }
}

fn remove_tree(folder: &OwnedFd, name: &CStr, depth: usize) -> FileResult<()> {
    match unlinkat(folder, name, UnlinkatFlags::NoRemoveDir) {
        Ok(()) | Err(Errno::ENOENT) => return Ok(()),
        // It is a folder. POSIX lets a system say either.
        Err(Errno::EISDIR | Errno::EPERM) => {}
        Err(err) => return Err(err.into()),
    }
    if depth > MAX_REMOVED_DEPTH {
        return Err(FileError::Limit(
            "Agent directory has too many folders in folders".to_owned(),
        ));
    }
    // Some tools leave folders that nothing can be removed from. Should this
    // fail, so does what follows.
    let _ = fchmodat(folder, name, Mode::S_IRWXU, FchmodatFlags::NoFollowSymlink);
    let flags = OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC;
    let inner = match openat(folder, name, flags, Mode::empty()) {
        Ok(inner) => inner,
        Err(Errno::ENOENT) => return Ok(()),
        Err(err) => return Err(err.into()),
    };
    let mut names = Vec::new();
    for entry in Dir::openat(&inner, ".", flags, Mode::empty())?.iter() {
        let entry = entry?;
        let name = entry.file_name();
        if !matches!(name.to_bytes(), b"." | b"..") {
            names.push(name.to_owned());
        }
    }
    // One that cannot be removed does not keep the others.
    let mut failed = None;
    for name in names {
        if let Err(err) = remove_tree(&inner, &name, depth + 1) {
            failed.get_or_insert(err);
        }
    }
    if let Some(err) = failed {
        return Err(err);
    }
    match unlinkat(folder, name, UnlinkatFlags::RemoveDir) {
        Ok(()) | Err(Errno::ENOENT) => Ok(()),
        Err(err) => Err(err.into()),
    }
}

/// The limits of a folder.
pub(crate) fn require_limits(size: u64, entries: usize) -> FileResult<()> {
    if size > MAX_FOLDER_BYTES {
        return Err(FileError::Limit(
            "Agent directory exceeds the 2 GiB total storage limit".to_owned(),
        ));
    }
    if entries > MAX_ENTRIES {
        return Err(too_many());
    }
    Ok(())
}

fn hex(digest: Sha256) -> String {
    let digest = digest.finalize();
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn too_large(path: &str) -> FileError {
    FileError::Limit(format!(
        "Agent file \"{path}\" exceeds the 256 MiB per-file limit"
    ))
}

fn too_many() -> FileError {
    FileError::Limit(
        "Agent directory exceeds the 100,000-entry limit (files and folders)".to_owned(),
    )
}

fn walk(
    folder: &OwnedFd,
    prefix: &str,
    depth: usize,
    leaving: Leaving,
    entries: &mut usize,
    found: &mut Vec<Listed>,
) -> FileResult<()> {
    if depth > MAX_DEPTH {
        return Err(FileError::Limit(
            "Agent directory has too many folders in folders".to_owned(),
        ));
    }
    let flags = OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_CLOEXEC;
    let mut all = match Dir::openat(folder.as_fd(), ".", flags, Mode::empty()) {
        // One the server may not list does not hide the others.
        Err(Errno::EACCES) if depth > 0 => return Ok(()),
        all => all?,
    };
    for entry in all.iter() {
        let entry = entry?;
        // A name that is no text cannot be asked for either.
        let Ok(name) = entry.file_name().to_str() else {
            continue;
        };
        if matches!(name, "." | "..") || is_half_written(name) {
            continue;
        }
        *entries += 1;
        if *entries > MAX_ENTRIES {
            return Err(too_many());
        }
        let nofollow = nix::fcntl::AtFlags::AT_SYMLINK_NOFOLLOW;
        let about = match nix::sys::stat::fstatat(folder, name, nofollow) {
            Ok(about) => about,
            // It has gone meanwhile.
            Err(Errno::ENOENT) => continue,
            Err(err) => return Err(err.into()),
        };
        let kind = SFlag::from_bits_truncate(about.st_mode) & SFlag::S_IFMT;
        let is_folder = kind == SFlag::S_IFDIR;
        if leaving == Leaving::Clutter && is_clutter(name, is_folder) {
            continue;
        }
        let path = match prefix {
            "" => name.to_owned(),
            above => format!("{above}/{name}"),
        };
        if file_path(&path).is_err() {
            continue;
        }
        if is_folder {
            if let Some(next) = below(folder, name, false)? {
                walk(&next, &path, depth + 1, leaving, entries, found)?;
            }
        } else if kind == SFlag::S_IFREG {
            let size = u64::try_from(about.st_size).unwrap_or_default();
            found.push(Listed { path, size });
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::symlink;

    use super::*;

    fn place() -> PathBuf {
        let place = std::env::temp_dir().join(format!("paperclip-p16-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&place).unwrap();
        place.canonicalize().unwrap()
    }

    #[test]
    fn a_time_that_cannot_be_written_is_none() {
        assert_eq!(time_at(0, 5).unwrap().nanosecond(), 5);
        for seconds in [i64::MAX, i64::MIN, 400_000_000_000, -100_000_000_000] {
            assert_eq!(time_at(seconds, 0), None, "{seconds}");
        }
    }

    #[test]
    fn a_path_stays_below_its_folder() {
        for good in ["AGENTS.md", "a/b.md", ".hidden", "a b/c", "..a"] {
            assert!(file_path(good).is_ok(), "{good}");
        }
        let long = "a".repeat(513);
        for bad in [
            "", "/a", "a/", "a//b", "../a", "a/../b", "./a", "a\\b", "c:x", "a\0", &long,
        ] {
            assert!(file_path(bad).is_err(), "{bad}");
        }
        assert_eq!(cleaned(Path::new("/a/./b/../c")), Path::new("/a/c"));
        assert_eq!(cleaned(Path::new("/../..")), Path::new("/"));
    }

    #[test]
    fn a_file_is_written_whole_and_read_back() {
        let at = place();
        assert!(Folder::open(&at, &at.join("x/y")).unwrap().is_none());
        let folder = Folder::make(&at, &at.join("x/y")).unwrap();
        folder.write("AGENTS.md", b"one").unwrap();
        folder.write("deep/er/b.md", b"two").unwrap();
        folder.write("AGENTS.md", b"three").unwrap();
        let read = folder.inspect("AGENTS.md", 5).unwrap().unwrap();
        assert_eq!((read.size, read.bytes.as_deref()), (5, Some(&b"three"[..])));
        let hash: String = Sha256::digest(b"three")
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        assert_eq!(read.hash, hash);
        assert!(
            folder
                .inspect("AGENTS.md", 4)
                .unwrap()
                .unwrap()
                .bytes
                .is_none()
        );
        assert!(folder.inspect("none/a.md", 4).unwrap().is_none());
        let all: Vec<String> = (folder.list(Leaving::Nothing).unwrap().into_iter())
            .map(|one| one.path)
            .collect();
        assert_eq!(all, ["AGENTS.md", "deep/er/b.md"]);
        assert!(folder.remove("deep").is_err());
        folder.remove("deep/er/b.md").unwrap();
        folder.remove("deep/er/b.md").unwrap();
        assert_eq!(folder.list(Leaving::Nothing).unwrap().len(), 1);
        assert!(folder.require_room(MAX_FOLDER_BYTES, 1).is_err());
        assert!(folder.require_room(8, MAX_ENTRIES).is_err());
        folder.require_room(8, 1).unwrap();
        std::fs::remove_dir_all(at).unwrap();
    }

    #[test]
    fn no_link_leads_out_of_the_folder() {
        let at = place();
        std::fs::create_dir_all(at.join("outside")).unwrap();
        std::fs::write(at.join("outside/key"), "secret").unwrap();
        let folder = Folder::make(&at, &at.join("in")).unwrap();
        let inside = at.join("in");
        symlink(at.join("outside/key"), inside.join("file.md")).unwrap();
        symlink(at.join("outside"), inside.join("dir")).unwrap();
        std::fs::hard_link(at.join("outside/key"), inside.join("twin.md")).unwrap();
        for path in ["file.md", "dir/key", "twin.md"] {
            let read = folder.inspect(path, 100);
            assert!(matches!(read, Err(FileError::Link)), "{path}: {read:?}");
            let written = folder.write(path, b"mine");
            assert!(matches!(written, Err(FileError::Link)), "{path}");
        }
        let kept = std::fs::read_to_string(at.join("outside/key")).unwrap();
        assert_eq!(kept, "secret");
        let listed = folder.list(Leaving::Nothing).unwrap();
        assert_eq!(
            listed.len(),
            1,
            "a twin is a file, and not read: {listed:?}"
        );
        // Nor does one on the way to the folder.
        symlink(at.join("in"), at.join("alias")).unwrap();
        let through_link = Folder::open(&at, &at.join("alias"));
        assert!(matches!(through_link, Err(FileError::Link)));
        assert!(matches!(
            Folder::make(&at, &at.join("alias/new")),
            Err(FileError::Link)
        ));
        // The open folder stays the one it was.
        std::fs::rename(&inside, at.join("moved")).unwrap();
        symlink(at.join("outside"), &inside).unwrap();
        assert!(folder.inspect("key", 100).unwrap().is_none());
        std::fs::remove_dir_all(at).unwrap();
    }

    #[test]
    fn what_tools_leave_behind_is_not_listed() {
        let at = place();
        let folder = Folder::make(&at, &at).unwrap();
        for path in [
            ".git/config",
            "node_modules/a.js",
            "b.pyc",
            "._x",
            "AGENTS.md",
        ] {
            folder.write(path, b"x").unwrap();
        }
        assert_eq!(folder.list(Leaving::Nothing).unwrap().len(), 5);
        let shown = folder.list(Leaving::Clutter).unwrap();
        assert_eq!(shown.len(), 1);
        std::fs::remove_dir_all(at).unwrap();
    }
}
