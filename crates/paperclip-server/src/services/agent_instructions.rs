//! Where the instructions of an agent are, as its settings say it, and what
//! is there (P16). Mirrors TS `agent-instructions.ts`. The plan and what
//! differs: `docs/plans/parity/p16-agent-instructions.md`.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, Weak};

use serde_json::{Map, Value, json};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;
use uuid::Uuid;

use super::agent_files::{
    FileError, Folder, Inspected, LEGACY_PROMPT, Leaving, Listed, MAX_TEXT_BYTES, cleaned,
    file_path,
};
use crate::error::ApiError;

const MODE: &str = "instructionsBundleMode";
const ROOT: &str = "instructionsRootPath";
const ENTRY: &str = "instructionsEntryFile";
const FILE: &str = "instructionsFilePath";
pub(crate) const PROMPT: &str = "promptTemplate";
const FIRST_PROMPT: &str = "bootstrapPromptTemplate";
pub(crate) const DEFAULT_ENTRY: &str = "AGENTS.md";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Mode {
    /// In the folder that the server keeps for the agent.
    Managed,
    /// In a folder of the host.
    External,
}

impl Mode {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Managed => "managed",
            Self::External => "external",
        }
    }

    fn of(said: &Value) -> Option<Self> {
        match said.as_str() {
            Some("managed") => Some(Self::Managed),
            Some("external") => Some(Self::External),
            _ => None,
        }
    }
}

/// Whose instructions, and where the server keeps its files.
#[derive(Debug, Clone)]
pub(crate) struct Owner {
    home: PathBuf,
    pub company_id: Uuid,
    pub agent_id: Uuid,
}

impl Owner {
    pub(crate) fn new(home: &Path, company_id: Uuid, agent_id: Uuid) -> Self {
        let home = std::path::absolute(home).unwrap_or_else(|_| home.to_owned());
        Self {
            home: cleaned(&home),
            company_id,
            agent_id,
        }
    }

    fn below_home(&self) -> PathBuf {
        ["companies", &self.company_id.to_string(), "agents"]
            .iter()
            .collect::<PathBuf>()
            .join(self.agent_id.to_string())
            .join("instructions")
    }

    /// The folder the server keeps for this agent.
    pub(crate) fn managed_root(&self) -> PathBuf {
        self.home.join(self.below_home())
    }

    /// The folder of a run's copy of the agent's files. The files are in
    /// `live` there, as in TS.
    pub(crate) fn copy_of(&self, run_id: Uuid) -> PathBuf {
        let files = self.managed_root();
        let agent = files.parent().unwrap_or(&self.home);
        agent.join("file-sync/runs").join(run_id.to_string())
    }

    /// The folder of the skills a run has.
    pub(crate) fn skills_of(&self, run_id: Uuid) -> PathBuf {
        let files = self.managed_root();
        let agent = files.parent().unwrap_or(&self.home);
        agent.join("run-skills").join(run_id.to_string())
    }

    /// The folder with the account of a run.
    pub(crate) fn account_of(&self, run_id: Uuid) -> PathBuf {
        let files = self.managed_root();
        let agent = files.parent().unwrap_or(&self.home);
        agent.join("run-accounts").join(run_id.to_string())
    }

    /// The folder where the talks stay that the agent had with an account.
    pub(crate) fn talks_of(&self, account: &str) -> PathBuf {
        let files = self.managed_root();
        let agent = files.parent().unwrap_or(&self.home);
        agent.join("account-talks").join(account)
    }

    /// What may be reached through links: the way to the server's own files,
    /// and nothing of a folder of the host.
    fn base_of(&self, root: &Path) -> &Path {
        if root.starts_with(&self.home) {
            &self.home
        } else {
            Path::new("/")
        }
    }

    pub(crate) fn open(&self, root: &Path) -> Result<Option<Folder>, FileError> {
        Folder::open(self.base_of(root), root)
    }

    pub(crate) fn make(&self, root: &Path) -> Result<Folder, FileError> {
        Folder::make(self.base_of(root), root)
    }

    /// Wait until nobody else changes the files of this agent.
    pub(crate) async fn turn(&self) -> tokio::sync::OwnedMutexGuard<()> {
        type Turns = HashMap<Uuid, Weak<tokio::sync::Mutex<()>>>;
        static TURNS: OnceLock<Mutex<Turns>> = OnceLock::new();
        let turn = {
            let turns = TURNS.get_or_init(Default::default);
            let mut turns = turns.lock().unwrap_or_else(|held| held.into_inner());
            match turns.get(&self.agent_id).and_then(Weak::upgrade) {
                Some(turn) => turn,
                None => {
                    turns.retain(|_, turn| turn.strong_count() > 0);
                    let turn = Arc::new(tokio::sync::Mutex::new(()));
                    turns.insert(self.agent_id, Arc::downgrade(&turn));
                    turn
                }
            }
        };
        turn.lock_owned().await
    }
}

pub(crate) fn text<'v>(config: &'v Value, key: &str) -> Option<&'v str> {
    let said = config[key].as_str()?.trim();
    (!said.is_empty()).then_some(said)
}

/// A folder as somebody wrote it: `~` is the home of the server's user.
fn host_path(said: &str) -> PathBuf {
    let own = std::env::var_os("HOME").map(PathBuf::from);
    let path = match (said.strip_prefix('~'), own) {
        (Some(""), Some(own)) => own,
        (Some(rest), Some(own)) if rest.starts_with('/') => own.join(rest.trim_start_matches('/')),
        _ => PathBuf::from(said),
    };
    cleaned(&std::path::absolute(&path).unwrap_or(path))
}

/// The entry file a setting names, however it was written once.
fn stored_entry(said: &str) -> Result<String, FileError> {
    let slashes = said.replace('\\', "/");
    let clean = cleaned(Path::new(slashes.trim_start_matches('/')));
    let clean = clean.to_str().ok_or(FileError::Path)?;
    file_path(clean).map(str::to_owned)
}

/// What a file path in the settings means, which may be relative to the
/// folder the agent works in.
fn written_path(said: &str, config: &Value) -> Result<PathBuf, ApiError> {
    if Path::new(said).is_absolute() {
        return Ok(cleaned(Path::new(said)));
    }
    match text(config, "cwd").map(Path::new) {
        Some(cwd) if cwd.is_absolute() => Ok(cleaned(&cwd.join(said))),
        Some(_) => Err(ApiError::validation(
            "adapterConfig.cwd must be an absolute path to resolve relative instructions path",
        )),
        None => Err(ApiError::validation(
            "Relative instructions path requires adapterConfig.cwd to be set to an absolute path",
        )),
    }
}

/// Where instructions are.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Place {
    pub mode: Option<Mode>,
    pub root: Option<PathBuf>,
    pub entry: String,
    pub warnings: Vec<String>,
}

/// The folder and the file in it that a path means, and whose it is.
fn split(owner: &Owner, path: &Path) -> Result<(Mode, PathBuf, String), FileError> {
    let managed = owner.managed_root();
    let (mode, root, entry) = match path.strip_prefix(&managed) {
        Ok(entry) => (Mode::Managed, managed, entry.to_str()),
        Err(_) => {
            let root = path.parent().ok_or(FileError::Path)?.to_owned();
            let name = path.file_name().and_then(|name| name.to_str());
            (Mode::External, root, name)
        }
    };
    let entry = file_path(entry.ok_or(FileError::Path)?)?.to_owned();
    Ok((mode, root, entry))
}

impl Place {
    /// What the settings say (TS `deriveBundleState`).
    pub(crate) fn of(owner: &Owner, config: &Value) -> Self {
        let mut place = Self {
            mode: Mode::of(&config[MODE]),
            root: None,
            entry: DEFAULT_ENTRY.to_owned(),
            warnings: Vec::new(),
        };
        if let Some(said) = text(config, ROOT) {
            let root = host_path(said);
            // A folder the server kept for the agent somewhere else is the
            // one it keeps here now.
            let moved = place.mode == Some(Mode::Managed) && root.ends_with(owner.below_home());
            place.root = Some(if moved { owner.managed_root() } else { root });
        }
        if let Some(said) = text(config, ENTRY) {
            match stored_entry(said) {
                Ok(entry) => place.entry = entry,
                Err(err) => place.warnings.push(err.to_string()),
            }
        }
        let Some(said) = text(config, FILE).filter(|_| place.root.is_none()) else {
            return place;
        };
        let found = written_path(said, config)
            .map_err(|err| err.to_string())
            .and_then(|path| split(owner, &path).map_err(|err| err.to_string()));
        match found {
            Ok((mode, root, entry)) => {
                place.mode = Some(mode);
                place.root = Some(root);
                place.entry = entry;
                if !Path::new(said).is_absolute() {
                    place.warnings.push(
                        "Using legacy relative instructionsFilePath; migrate this agent to a \
                         managed or absolute external bundle."
                            .to_owned(),
                    );
                }
            }
            Err(why) => place.warnings.push(why),
        }
        place
    }

    /// Whether files of the host are read, which is for administrators.
    pub(crate) fn is_external(&self, owner: &Owner) -> bool {
        let elsewhere = |root: &PathBuf| *root != owner.managed_root();
        self.mode == Some(Mode::External) || self.root.as_ref().is_some_and(elsewhere)
    }

    /// The same, with files that are there although the settings do not say
    /// so (TS `recoverManagedBundleState`). It blocks.
    pub(crate) fn found(mut self, owner: &Owner, config: &Value) -> Result<Self, FileError> {
        if self.is_external(owner) {
            return Ok(self);
        }
        let root = owner.managed_root();
        let files = match owner.open(&root)? {
            Some(folder) => folder.list(Leaving::Nothing)?,
            None => return Ok(self),
        };
        let has = |name: &str| files.iter().any(|file| file.path == name);
        if files.is_empty() {
            return Ok(self);
        }
        if text(config, ENTRY).is_none() && !has(&self.entry) {
            let entry = match has(DEFAULT_ENTRY) {
                true => DEFAULT_ENTRY.to_owned(),
                false => files[0].path.clone(),
            };
            if self.root.is_some() {
                self.warnings.push(format!(
                    "Recovered managed instructions entry file from disk as {entry}; previous \
                     entry {} was missing.",
                    self.entry
                ));
            }
            self.entry = entry;
        }
        self.mode = Some(Mode::Managed);
        self.root = Some(root);
        Ok(self)
    }

    fn entry_path(&self) -> Option<PathBuf> {
        self.root.as_ref().map(|root| root.join(&self.entry))
    }
}

/// Whether the settings name the place, not only the disk.
pub(crate) fn is_said(config: &Value) -> bool {
    text(config, ROOT).is_some() && Mode::of(&config[MODE]).is_some()
}

/// Whether the settings of a new agent say something of where instructions
/// are.
pub(crate) fn is_named(config: &Value) -> bool {
    [MODE, ROOT, ENTRY, FILE, "agentsMdPath"]
        .iter()
        .any(|key| text(config, key).is_some())
}

/// New settings that say where instructions are as the saved ones do, when
/// they say nothing of it themselves.
pub(crate) fn with_place_of(saved: &Value, next: &Value) -> Value {
    let mut all = object(next);
    if !is_named(next) {
        for key in [MODE, ROOT, ENTRY, FILE] {
            if let Some(said) = saved.get(key) {
                all.insert(key.to_owned(), said.clone());
            }
        }
    }
    Value::Object(all)
}

/// Whether these settings read files of the host.
pub(crate) fn reads_host(owner: &Owner, config: &Value) -> bool {
    Place::of(owner, config).is_external(owner)
}

/// Settings that say where instructions are now.
pub(crate) fn placed(config: &Value, mode: Mode, root: &Path, entry: &str) -> Value {
    let mut next = object(config);
    let shown = |path: &Path| json!(path.to_string_lossy());
    next.insert(MODE.to_owned(), json!(mode.as_str()));
    next.insert(ROOT.to_owned(), shown(root));
    next.insert(ENTRY.to_owned(), json!(entry));
    next.insert(FILE.to_owned(), shown(&root.join(entry)));
    Value::Object(next)
}

/// Settings without the text that instructions were before they were files.
pub(crate) fn without_prompt(config: &Value) -> Value {
    let mut next = object(config);
    next.remove(PROMPT);
    next.remove(FIRST_PROMPT);
    Value::Object(next)
}

fn object(config: &Value) -> Map<String, Value> {
    config.as_object().cloned().unwrap_or_default()
}

/// New settings in which everything about instructions follows from the path
/// of the file, so that nothing else in them can name another folder (TS
/// `syncInstructionsBundleConfigFromFilePath`).
pub(crate) fn synced(owner: &Owner, saved: &Value, next: &Value) -> Result<Value, ApiError> {
    let Some(said) = text(next, FILE) else {
        let mut next = object(next);
        for key in [MODE, ROOT, ENTRY] {
            next.remove(key);
        }
        return Ok(Value::Object(next));
    };
    let was = Place::of(owner, saved);
    if was.mode == Some(Mode::Managed)
        && !was.is_external(owner)
        && text(saved, FILE) == Some(said)
        && let Some(root) = &was.root
    {
        return Ok(placed(next, Mode::Managed, root, &was.entry));
    }
    let (mode, root, entry) = split(owner, &written_path(said, next)?)?;
    Ok(placed(next, mode, &root, &entry))
}

/// The settings with the path of the instructions set to what somebody
/// wrote, or taken away.
pub(crate) fn with_path(
    owner: &Owner,
    saved: &Value,
    key: &str,
    path: Option<&str>,
) -> Result<Value, ApiError> {
    let mut next = object(saved);
    match path {
        None => {
            next.remove(key);
        }
        Some(path) => {
            let path = written_path(path.trim(), saved)?;
            next.insert(key.to_owned(), json!(path.to_string_lossy()));
        }
    }
    synced(owner, saved, &Value::Object(next))
}

fn language(path: &str) -> &'static str {
    let lower = path.to_lowercase();
    match lower.rsplit_once('.').map(|(_, end)| end) {
        Some("md") => "markdown",
        Some("json") => "json",
        Some("yaml" | "yml") => "yaml",
        Some("ts" | "tsx") => "typescript",
        Some("js" | "jsx" | "mjs" | "cjs") => "javascript",
        Some("sh") => "bash",
        Some("py") => "python",
        Some("toml") => "toml",
        _ => "text",
    }
}

fn stamp(at: Option<std::time::SystemTime>) -> Value {
    let at = at.and_then(|at| {
        let at = OffsetDateTime::from(at);
        at.replace_millisecond(at.millisecond()).ok()
    });
    json!(at.and_then(|at| at.format(&Rfc3339).ok()))
}

/// A file as the list and the page show it.
fn summary(path: &str, entry: &str, size: u64, read: Option<&Inspected>) -> Value {
    let bytes = read.and_then(|read| read.bytes.as_deref());
    let is_text = bytes.is_some_and(|bytes| !bytes.contains(&0) && str::from_utf8(bytes).is_ok());
    let mut shown = json!({
        "path": path,
        "size": size,
        "language": language(path),
        "markdown": language(path) == "markdown",
        "isEntryFile": path == entry,
        "editable": is_text,
        "binary": !is_text,
        "deprecated": false,
        "virtual": false,
    });
    if let Some(read) = read {
        shown["contentHash"] = json!(read.hash);
        shown["updatedAt"] = stamp(read.modified);
    }
    shown
}

fn legacy_prompt(text: &str) -> Value {
    json!({
        "path": LEGACY_PROMPT,
        "size": text.len(),
        "language": "markdown",
        "markdown": true,
        "isEntryFile": false,
        "editable": true,
        "deprecated": true,
        "virtual": true,
    })
}

/// The instructions of an agent with a list of their files. It blocks.
pub(crate) fn bundle(owner: &Owner, config: &Value) -> Result<Value, ApiError> {
    let mut place = Place::of(owner, config).found(owner, config)?;
    let is_external = place.is_external(owner);
    let folder = match &place.root {
        Some(root) => owner.open(root)?,
        None => None,
    };
    let mut files = Vec::new();
    match (&folder, &place.root) {
        (Some(folder), _) => {
            let leaving = match is_external {
                true => Leaving::Clutter,
                false => Leaving::Nothing,
            };
            for Listed { path, size } in folder.list(leaving)? {
                // A large one is not read only to be listed.
                let read = match size > MAX_TEXT_BYTES {
                    true => None,
                    false => match folder.inspect(&path, MAX_TEXT_BYTES) {
                        // Something else has taken its place, or a second
                        // name of another file.
                        Err(FileError::Link) => None,
                        read => read?,
                    },
                };
                files.push(summary(&path, &place.entry, size, read.as_ref()));
            }
        }
        (None, Some(root)) => place.warnings.push(format!(
            "Instructions root does not exist: {}",
            root.display()
        )),
        (None, None) => {}
    }
    if let Some(prompt) = text(config, PROMPT)
        && !files.iter().any(|file| file["path"] == LEGACY_PROMPT)
    {
        files.push(legacy_prompt(prompt));
    }
    let shown = |path: PathBuf| path.to_string_lossy().into_owned();
    let mut all = json!({
        "agentId": owner.agent_id,
        "companyId": owner.company_id,
        "mode": place.mode.map(Mode::as_str),
        "rootPath": place.root.clone().map(shown),
        "managedRootPath": shown(owner.managed_root()),
        "entryFile": place.entry,
        "resolvedEntryPath": place.entry_path().map(shown),
        "editable": place.root.is_some(),
        "warnings": place.warnings,
        "legacyPromptTemplateActive": text(config, PROMPT).is_some(),
        "legacyBootstrapPromptTemplateActive": text(config, FIRST_PROMPT).is_some(),
        "files": files,
    });
    if place.mode == Some(Mode::Managed) {
        all["persistence"] = json!("agent_files");
    }
    Ok(all)
}

/// The folder of the files, and what the settings say about it. It blocks.
pub(crate) fn opened(owner: &Owner, config: &Value) -> Result<(Place, Folder), ApiError> {
    let place = Place::of(owner, config).found(owner, config)?;
    let folder = match &place.root {
        Some(root) => owner.open(root)?,
        None => {
            return Err(ApiError::not_found(
                "Agent instructions bundle is not configured",
            ));
        }
    };
    let folder = folder.ok_or_else(|| ApiError::not_found("Instructions file not found"))?;
    Ok((place, folder))
}

/// One file with its content. It blocks.
pub(crate) fn file(owner: &Owner, config: &Value, path: &str) -> Result<Value, ApiError> {
    let none = || ApiError::not_found("Instructions file not found");
    if path == LEGACY_PROMPT {
        let prompt = text(config, PROMPT).ok_or_else(none)?;
        let mut shown = legacy_prompt(prompt);
        shown["content"] = json!(prompt);
        return Ok(shown);
    }
    let (place, folder) = opened(owner, config)?;
    let read = folder.inspect(path, MAX_TEXT_BYTES)?.ok_or_else(none)?;
    let mut shown = summary(path, &place.entry, read.size, Some(&read));
    let content = match (&shown["binary"], read.bytes) {
        (Value::Bool(false), Some(bytes)) => String::from_utf8(bytes).unwrap_or_default(),
        _ => String::new(),
    };
    shown["content"] = json!(content);
    Ok(shown)
}

/// What somebody asks for with `PATCH …/instructions-bundle`.
#[derive(Debug, Clone, Default)]
pub(crate) struct Move {
    pub mode: Option<Mode>,
    pub root: Option<String>,
    pub entry: Option<String>,
    pub clear_prompt: bool,
    /// Take the files as they are there, or not at all.
    pub existing: bool,
}

/// The text instructions were before they were files.
fn legacy_text(config: &Value) -> Vec<u8> {
    text(config, PROMPT).unwrap_or_default().into()
}

/// Let the agent have its instructions somewhere else. A place without
/// files gets those it had. Returns the settings that say so. It blocks.
pub(crate) fn moved(owner: &Owner, config: &Value, to: &Move) -> Result<Value, ApiError> {
    let place = Place::of(owner, config).found(owner, config)?;
    let mode = to.mode.or(place.mode).unwrap_or(Mode::Managed);
    let entry = match &to.entry {
        Some(entry) => file_path(entry)?.to_owned(),
        None => place.entry.clone(),
    };
    let root = match (mode, to.root.as_deref().map(str::trim)) {
        (Mode::Managed, _) => owner.managed_root(),
        (Mode::External, Some(said)) if !said.is_empty() => {
            if !said.starts_with(['/', '~']) {
                return Err(needs_root());
            }
            host_path(said)
        }
        // It stays where it is, unless that is the agent's own folder.
        (Mode::External, _) if place.is_external(owner) => {
            place.root.clone().ok_or_else(needs_root)?
        }
        (Mode::External, _) => return Err(needs_root()),
    };
    if root.parent().is_none() {
        return Err(needs_root());
    }
    if mode == Mode::External && to.existing {
        let there = owner.open(&root)?;
        let there = there.ok_or_else(|| {
            ApiError::validation(format!("No directory exists at {}", root.display()))
        })?;
        if there.inspect(&entry, 0)?.is_none() {
            return Err(ApiError::validation(format!(
                "{entry} was not found in {}",
                root.display()
            )));
        }
    }
    let before = match &place.root {
        Some(root) => owner.open(root)?,
        None => None,
    };
    let folder = owner.make(&root)?;
    if folder.list(Leaving::Nothing)?.is_empty()
        && let Some(before) = &before
    {
        for file in before.list(Leaving::Clutter)? {
            let read = before.inspect(&file.path, u64::MAX)?;
            if let Some(bytes) = read.and_then(|read| read.bytes) {
                folder.write(&file.path, &bytes)?;
            }
        }
    }
    if folder.inspect(&entry, 0)?.is_none() {
        let was = match &before {
            Some(before) => before.inspect(&place.entry, MAX_TEXT_BYTES)?,
            None => None,
        };
        let bytes = was.and_then(|was| was.bytes);
        folder.write(&entry, &bytes.unwrap_or_else(|| legacy_text(config)))?;
    }
    let next = placed(config, mode, &root, &entry);
    Ok(match to.clear_prompt {
        true => without_prompt(&next),
        false => next,
    })
}

fn needs_root() -> ApiError {
    ApiError::validation("External instructions bundles require an absolute rootPath")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn owner() -> Owner {
        let home = std::env::temp_dir()
            .canonicalize()
            .unwrap()
            .join(format!("paperclip-p16-{}", Uuid::new_v4()));
        Owner::new(&home, Uuid::new_v4(), Uuid::new_v4())
    }

    #[test]
    fn settings_say_where_the_files_are() {
        let owner = owner();
        let own = owner.managed_root();
        let own_file = own.join("sub/A.md");
        let own_file = own_file.to_str().unwrap();
        let old = format!("/old/{}", owner.below_home().display());
        for (config, mode, root, entry, host) in [
            (json!({}), None, None, "AGENTS.md", false),
            (
                json!({ FILE: "/work/docs/A.md" }),
                Some(Mode::External),
                Some(PathBuf::from("/work/docs")),
                "A.md",
                true,
            ),
            (
                json!({ FILE: "docs/A.md", "cwd": "/work" }),
                Some(Mode::External),
                Some(PathBuf::from("/work/docs")),
                "A.md",
                true,
            ),
            (json!({ FILE: "docs/A.md" }), None, None, "AGENTS.md", false),
            (
                json!({ FILE: own_file }),
                Some(Mode::Managed),
                Some(own.clone()),
                "sub/A.md",
                false,
            ),
            // Kept by the server at another place before.
            (
                json!({ MODE: "managed", ROOT: old }),
                Some(Mode::Managed),
                Some(own.clone()),
                "AGENTS.md",
                false,
            ),
            // Called its own, it is still a folder of the host.
            (
                json!({ MODE: "managed", ROOT: "/etc", ENTRY: "/passwd" }),
                Some(Mode::Managed),
                Some(PathBuf::from("/etc")),
                "passwd",
                true,
            ),
            (
                json!({ MODE: "external" }),
                Some(Mode::External),
                None,
                "AGENTS.md",
                true,
            ),
        ] {
            let place = Place::of(&owner, &config);
            assert_eq!((place.mode, &place.root), (mode, &root), "{config}");
            assert_eq!(place.entry, entry, "{config}");
            assert_eq!(place.is_external(&owner), host, "{config}");
        }
    }

    #[test]
    fn new_settings_cannot_name_a_folder_beside_the_file() {
        let owner = owner();
        let own = owner.managed_root();
        let saved = placed(&json!({ "model": "m" }), Mode::Managed, &own, "AGENTS.md");
        // As they were.
        assert_eq!(synced(&owner, &saved, &saved).unwrap(), saved);
        // Without a file they name nothing.
        let next = json!({ MODE: "managed", ROOT: "/etc", ENTRY: "passwd", "model": "n" });
        assert_eq!(
            synced(&owner, &saved, &next).unwrap(),
            json!({ "model": "n" })
        );
        // The file decides, whatever the rest says.
        let mut next = saved.clone();
        next[FILE] = json!("/etc/passwd");
        let next = synced(&owner, &saved, &next).unwrap();
        assert_eq!(
            (&next[MODE], &next[ROOT]),
            (&json!("external"), &json!("/etc"))
        );
        assert!(reads_host(&owner, &next));
        // A way out of the own folder is one to the host.
        let out = format!("{}/../../key", own.display());
        let next = synced(&owner, &saved, &json!({ FILE: out })).unwrap();
        assert_eq!(next[MODE], "external");
        // The folder of another agent is one of the host as well.
        let other = Owner::new(&owner.home, owner.company_id, Uuid::new_v4());
        let theirs = other.managed_root().join("AGENTS.md");
        let next = json!({ FILE: theirs.to_str() });
        assert!(reads_host(&owner, &synced(&owner, &saved, &next).unwrap()));
        assert!(synced(&owner, &saved, &json!({ FILE: "a.md" })).is_err());
    }

    #[test]
    fn a_new_place_gets_the_files_there_were() {
        let owner = owner();
        let work = owner.home.join("work");
        let config = json!({ PROMPT: "Be kind.", "model": "m" });
        let to = Move {
            clear_prompt: true,
            ..Move::default()
        };
        let config = moved(&owner, &config, &to).unwrap();
        assert_eq!(config[MODE], "managed");
        assert_eq!(config.get(PROMPT), None);
        let read = file(&owner, &config, "AGENTS.md").unwrap();
        assert_eq!(
            (&read["content"], &read["isEntryFile"]),
            (&json!("Be kind."), &json!(true))
        );
        let own = owner.make(&owner.managed_root()).unwrap();
        own.write("sub/b.bin", &[0, 1]).unwrap();

        let mut to = Move {
            mode: Some(Mode::External),
            root: Some(work.to_string_lossy().into_owned()),
            existing: true,
            ..Move::default()
        };
        assert!(moved(&owner, &config, &to).is_err());
        to.existing = false;
        let there = moved(&owner, &config, &to).unwrap();
        let all = bundle(&owner, &there).unwrap();
        let names: Vec<_> = all["files"].as_array().unwrap().iter().collect();
        assert_eq!(names.len(), 2);
        assert_eq!(names[1]["path"], "sub/b.bin");
        assert_eq!(
            (&names[1]["binary"], &names[1]["editable"]),
            (&json!(true), &json!(false))
        );
        assert_eq!(all["mode"], "external");
        // What is there already stays.
        std::fs::write(work.join("AGENTS.md"), "Host").unwrap();
        let again = moved(&owner, &there, &Move::default()).unwrap();
        assert_eq!(
            file(&owner, &again, "AGENTS.md").unwrap()["content"],
            "Host"
        );
        for root in ["work", "/", ""] {
            to.root = Some(root.to_owned());
            let refused = moved(&owner, &json!({}), &to);
            assert!(refused.is_err(), "{root:?}");
        }
        std::fs::remove_dir_all(&owner.home).unwrap();
    }

    #[test]
    fn files_that_are_there_are_found_without_a_setting() {
        let owner = owner();
        assert_eq!(bundle(&owner, &json!({})).unwrap()["rootPath"], Value::Null);
        assert!(file(&owner, &json!({}), "AGENTS.md").is_err());
        owner
            .make(&owner.managed_root())
            .unwrap()
            .write("ONLY.md", b"x")
            .unwrap();
        let all = bundle(&owner, &json!({})).unwrap();
        assert_eq!(
            (&all["mode"], &all["entryFile"]),
            (&json!("managed"), &json!("ONLY.md"))
        );
        std::fs::remove_dir_all(&owner.home).unwrap();
    }
}
