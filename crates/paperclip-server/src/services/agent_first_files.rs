//! The instruction files a new agent begins with (P16 step 3). Mirrors TS
//! `materializeDefaultInstructionsBundleForNewAgent` in `routes/agents.ts`,
//! `default-agent-instructions.ts` and `onboarding-first-task-assets.ts`.

use std::collections::BTreeMap;

use paperclip_domain::AgentRole;
use serde::Deserialize;
use serde_json::Value;

use super::agent_file_edits::{Before, own_path, put, require_text};
use super::agent_files::FileError;
use super::agent_instructions::{DEFAULT_ENTRY, Mode, Owner, placed, without_prompt};
use crate::error::ApiError;

const ANY: &str = include_str!("../../assets/agent-files/default.md");
const CEO: &str = include_str!("../../assets/agent-files/ceo.md");
const CHIEF_OF_STAFF: &str = include_str!("../../assets/agent-files/chief-of-staff.md");

/// An agent may have more once it is there. Each one takes a moment here.
const MOST_FILES: usize = 500;

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct FirstFiles {
    #[serde(default = "default_entry")]
    entry_file: String,
    files: BTreeMap<String, String>,
}

fn default_entry() -> String {
    DEFAULT_ENTRY.to_owned()
}

impl FirstFiles {
    fn of(entry: String) -> Self {
        Self {
            entry_file: default_entry(),
            files: BTreeMap::from([(default_entry(), entry)]),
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
        let mut first: Self = serde_json::from_value(said.clone())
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
        Ok(Some(first))
    }

    /// Write them for an agent that is about to be, and give its settings
    /// with where they are. It blocks.
    pub(crate) fn write(&self, owner: &Owner, config: &Value) -> Result<Value, ApiError> {
        let root = owner.managed_root();
        let folder = owner.make(&root)?;
        let put_all = || -> Result<(), ApiError> {
            for (path, content) in &self.files {
                put(&folder, path, content.as_bytes(), &Before::default())?;
            }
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

    /// How many bytes they have.
    pub(crate) fn size(&self) -> usize {
        self.files.values().map(String::len).sum()
    }

    /// Only which files they are, for taking them back.
    pub(crate) fn names(&self) -> Self {
        let names = self.files.keys().map(|name| (name.clone(), String::new()));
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
        let entry = |first: FirstFiles| first.files[DEFAULT_ENTRY].clone();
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
        assert_eq!(one.files[DEFAULT_ENTRY], "");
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
