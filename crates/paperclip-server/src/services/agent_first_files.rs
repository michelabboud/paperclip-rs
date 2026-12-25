//! The instruction files a new agent begins with (P16 step 3). Mirrors TS
//! `materializeDefaultInstructionsBundleForNewAgent` in `routes/agents.ts`,
//! `default-agent-instructions.ts` and `onboarding-first-task-assets.ts`.

use std::collections::{BTreeMap, HashSet};

use paperclip_domain::AgentRole;
use serde::Deserialize;
use serde_json::Value;

use super::agent_file_edits::{own_path, require_text};
use super::agent_files::{FileError, MAX_DEPTH};
use super::agent_instructions::{DEFAULT_ENTRY, Mode, Owner, placed, without_prompt};
use crate::error::ApiError;

const ANY: &str = include_str!("../../assets/agent-files/default.md");
const CEO: &str = include_str!("../../assets/agent-files/ceo.md");
const CHIEF_OF_STAFF: &str = include_str!("../../assets/agent-files/chief-of-staff.md");

/// An agent may have more once it is there. Each one takes a moment here.
const MOST_FILES: usize = 500;

/// Of one that comes with a package. It may have worked for years.
const MOST_BROUGHT: usize = 5000;
/// How many files that stay behind are named.
const MOST_NAMED: usize = 5;

/// What somebody says of them.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Said {
    #[serde(default = "default_entry")]
    entry_file: String,
    files: BTreeMap<String, String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FirstFiles {
    entry_file: String,
    files: BTreeMap<String, Vec<u8>>,
}

fn default_entry() -> String {
    DEFAULT_ENTRY.to_owned()
}

impl FirstFiles {
    fn of(entry: String) -> Self {
        Self {
            entry_file: default_entry(),
            files: BTreeMap::from([(default_entry(), entry.into_bytes())]),
        }
    }

    /// What an agent begins with when nobody says anything about it.
    pub(crate) fn of_role(role: &AgentRole) -> Self {
        let text = match role {
            AgentRole::Ceo => CEO,
            _ => ANY,
        };
        Self::of(text.to_owned())
    }

    /// What the first agent of a company begins with.
    pub(crate) fn of_first_agent(name: &str, company: &str) -> Self {
        let company = match company.trim() {
            "" => "your organization",
            said => said,
        };
        // Not one after the other, as a name may look like a placeholder.
        let mut text = String::new();
        let mut rest = CHIEF_OF_STAFF;
        while let Some((before, after)) = rest.split_once("{{") {
            let (key, after) = after.split_once("}}").unwrap_or((after, ""));
            text.push_str(before);
            text.push_str(match key {
                "agentName" => name.trim(),
                "organizationName" => company,
                _ => "",
            });
            rest = after;
        }
        text.push_str(rest);
        Self::of(text)
    }

    /// The files that somebody gives a new agent.
    pub(crate) fn asked(said: &Value) -> Result<Option<Self>, ApiError> {
        if said.is_null() {
            return Ok(None);
        }
        let mut first: Said = serde_json::from_value(said.clone())
            .map_err(|err| ApiError::validation(format!("field instructionsBundle: {err}")))?;
        if first.files.is_empty() {
            return Err(ApiError::validation(
                "instructionsBundle.files must contain at least one file",
            ));
        }
        if first.files.len() > MOST_FILES {
            return Err(ApiError::validation(format!(
                "instructionsBundle.files has more than {MOST_FILES} files"
            )));
        }
        first.entry_file = own_path(first.entry_file.trim())?.to_owned();
        let mut taken = BTreeMap::new();
        for (path, content) in &first.files {
            own_path(path)?;
            require_text(content)?;
            // Some hosts do not tell `A` from `a`.
            if let Some(other) = taken.insert(path.to_lowercase(), path) {
                return Err(ApiError::validation(format!(
                    "instructionsBundle.files has both {other} and {path}"
                )));
            }
        }
        // An entry file is always there, if only to be written.
        first.files.entry(first.entry_file.clone()).or_default();
        let files = first.files.into_iter();
        Ok(Some(Self {
            entry_file: first.entry_file,
            files: files
                .map(|(path, text)| (path, text.into_bytes()))
                .collect(),
        }))
    }

    /// The files that an agent of a package has, of which the entry file is one.
    /// What cannot be kept here stays behind, and the second part says so, also of
    /// what is `left` already.
    pub(crate) fn brought(
        files: BTreeMap<String, Vec<u8>>,
        mut left: Vec<String>,
    ) -> (Self, Option<String>) {
        let mut kept = BTreeMap::new();
        // In small letters, as some hosts do not tell `A` from `a`.
        let mut taken: HashSet<String> = HashSet::new();
        let mut folders: HashSet<String> = HashSet::new();
        let (entry, others): (Vec<_>, Vec<_>) = files
            .into_iter()
            .partition(|(path, _)| path == DEFAULT_ENTRY);
        for (path, bytes) in entry.into_iter().chain(others) {
            let small = path.to_lowercase();
            let above: Vec<_> = small
                .match_indices('/')
                .map(|(at, _)| &small[..at])
                .collect();
            let is_free = !taken.contains(&small)
                && !folders.contains(&small)
                && !above.iter().any(|above| taken.contains(*above));
            let is_deep = above.len() >= MAX_DEPTH;
            if !is_free || is_deep || own_path(&path).is_err() || kept.len() >= MOST_BROUGHT {
                left.push(path);
                continue;
            }
            folders.extend(above.into_iter().map(str::to_owned));
            taken.insert(small);
            kept.insert(path, bytes);
        }
        let why = (!left.is_empty()).then(|| {
            let named = left.iter().take(MOST_NAMED);
            let named: Vec<_> = named
                .map(|path| path.chars().take(200).collect::<String>())
                .collect();
            format!(
                "{} of its files stay behind, as their names or contents cannot be used here or there \
                 are more than {MOST_BROUGHT}: {}{}",
                left.len(),
                named.join(", "),
                if left.len() > MOST_NAMED { ", …" } else { "" },
            )
        });
        kept.entry(default_entry()).or_default();
        let first = Self {
            entry_file: default_entry(),
            files: kept,
        };
        (first, why)
    }

    /// Write them for an agent that is about to be, and give its settings
    /// with where they are. It blocks.
    pub(crate) fn write(&self, owner: &Owner, config: &Value) -> Result<Value, ApiError> {
        let root = owner.managed_root();
        let folder = owner.make(&root)?;
        let put_all = || -> Result<(), ApiError> {
            // Asking for each one would look at all of them again.
            let size = self.files.values().map(|bytes| bytes.len() as u64).sum();
            let entries = self.files.keys().map(|path| path.split('/').count());
            folder.require_room(size, entries.sum())?;
            // They are on the disk before the agent is there, all at once where a
            // host can do that.
            for (path, content) in &self.files {
                match cfg!(target_os = "linux") {
                    true => folder.write_new(path, content, false)?,
                    false => folder.write(path, content)?,
                }
            }
            #[cfg(target_os = "linux")]
            folder.settle()?;
            Ok(())
        };
        if let Err(err) = put_all() {
            self.take_back(owner)?;
            return Err(err);
        }
        Ok(placed(
            &without_prompt(config),
            Mode::Managed,
            &root,
            &self.entry_file,
        ))
    }

    /// Only which files they are, for taking them back.
    pub(crate) fn names(&self) -> Self {
        let names = self.files.keys().map(|name| (name.clone(), Vec::new()));
        Self {
            entry_file: self.entry_file.clone(),
            files: names.collect(),
        }
    }

    /// Take them away again, as the agent did not come to be. It blocks.
    pub(crate) fn take_back(&self, owner: &Owner) -> Result<(), ApiError> {
        let root = owner.managed_root();
        if let Some(folder) = owner.open(&root)? {
            for path in self.files.keys() {
                // Below another file there is none.
                match folder.remove(path) {
                    Ok(()) => folder.remove_empty_above(path)?,
                    Err(FileError::Link) => {}
                    Err(err) => return Err(err.into()),
                }
            }
        }
        // Those of the agent, when nothing else is in them.
        for folder in root.ancestors().take(2) {
            if std::fs::remove_dir(folder).is_err() {
                break;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use uuid::Uuid;

    use super::*;

    #[test]
    fn a_new_agent_begins_with_what_fits_it() {
        let entry =
            |first: FirstFiles| String::from_utf8(first.files[DEFAULT_ENTRY].clone()).unwrap();
        assert!(entry(FirstFiles::of_role(&AgentRole::Ceo)).contains("CEO"));
        let other = entry(FirstFiles::of_role(&AgentRole::Engineer));
        assert!(other.starts_with("You are an agent"));
        let first = entry(FirstFiles::of_first_agent(" {{organizationName}} ", "Acme"));
        assert!(first.starts_with("You are {{organizationName}}, chief of staff for Acme."));
        let first = entry(FirstFiles::of_first_agent("Ada", " "));
        assert!(first.starts_with("You are Ada, chief of staff for your organization."));
    }

    #[test]
    fn files_that_are_given_are_checked() {
        let asked = |said: Value| FirstFiles::asked(&said);
        assert_eq!(asked(Value::Null).unwrap(), None);
        for bad in [
            json!("x"),
            json!({ "files": {} }),
            json!({ "files": { "a.md": 1 } }),
            json!({ "files": { "../a.md": "x" } }),
            json!({ "files": { "promptTemplate.legacy.md": "x" } }),
            json!({ "files": { "a.md": "x", "A.md": "y" } }),
            json!({ "files": { "a.md": "x" }, "entryFile": "/a.md" }),
            json!({ "files": { "a.md": "x".repeat(1024 * 1024 + 1) } }),
        ] {
            assert!(asked(bad.clone()).is_err(), "{bad:.80}");
        }
        let one = asked(json!({ "files": { "docs/a.md": "x" } })).unwrap();
        let one = one.unwrap();
        assert!(one.files[DEFAULT_ENTRY].is_empty());
    }

    #[test]
    fn what_a_package_brings_stays_behind_only_where_it_must() {
        let files = [
            "AGENTS.md",
            "agents.md",
            "a",
            "a/b",
            "C/d",
            "c",
            "../x",
            "/x",
            ".paperclip-runtime/y",
            "z.bin",
            &format!("{}x", "d/".repeat(MAX_DEPTH)),
        ];
        let files = files.map(|path| (path.to_owned(), vec![0xff]));
        let (first, why) =
            FirstFiles::brought(files.into_iter().collect(), vec!["broken".to_owned()]);
        let kept: Vec<_> = first.files.keys().map(String::as_str).collect();
        assert_eq!(kept, ["AGENTS.md", "C/d", "a", "z.bin"]);
        assert!(why.unwrap().starts_with("8 of its files"));
        let many = (0..=MOST_BROUGHT).map(|at| (format!("{at}"), Vec::new()));
        let (first, why) = FirstFiles::brought(many.collect(), Vec::new());
        // The entry file is there too.
        assert_eq!(first.files.len(), MOST_BROUGHT + 1);
        assert!(why.unwrap().starts_with("1 of its files"));
    }

    #[test]
    fn files_are_written_and_taken_back() {
        let home = std::env::temp_dir()
            .canonicalize()
            .unwrap()
            .join(format!("paperclip-p16-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&home).unwrap();
        let owner = Owner::new(&home, Uuid::new_v4(), Uuid::new_v4());
        let said = json!({ "files": { "G.md": "g", "docs/a.md": "a" }, "entryFile": "G.md" });
        let first = FirstFiles::asked(&said).unwrap().unwrap();
        let config = json!({ "model": "m", "promptTemplate": "old" });
        let config = first.write(&owner, &config).unwrap();
        let file = owner.managed_root().join("G.md");
        assert_eq!(config["instructionsFilePath"], json!(file.to_str()));
        assert_eq!(
            (&config["model"], config.get("promptTemplate")),
            (&json!("m"), None)
        );
        assert_eq!(std::fs::read(&file).unwrap(), b"g");
        first.names().take_back(&owner).unwrap();
        assert!(!owner.managed_root().parent().unwrap().exists());
        // A file cannot be a folder as well.
        let bad = json!({ "files": { "a": "", "a/b": "" } });
        let bad = FirstFiles::asked(&bad).unwrap().unwrap();
        assert!(bad.write(&owner, &json!({})).is_err());
        assert!(!owner.managed_root().join("a").exists());
        std::fs::remove_dir_all(&home).unwrap();
    }
}
