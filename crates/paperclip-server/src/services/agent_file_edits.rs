//! Changing the instruction files of an agent (P16 step 2). Whoever changes
//! one names what they read before, so that nobody overwrites what they have
//! not seen. Mirrors TS `agent-instruction-revisions.ts` and the writing
//! half of `agent-file-store.ts`.

use axum::http::StatusCode;
use serde_json::{Value, json};

use super::agent_files::{Folder, LEGACY_PROMPT, Leaving, MAX_TEXT_BYTES, file_path};
use crate::error::ApiError;

/// The mark of a content for clients that expect the id of a revision (TS
/// `agentFileTokenFromHash`).
pub(crate) fn token(hash: &str) -> String {
    let part = |from: usize, to: usize| hash.get(from..to).unwrap_or_default();
    format!(
        "{}-{}-8{}-a{}-{}",
        part(0, 8),
        part(8, 12),
        part(13, 16),
        part(17, 20),
        part(20, 32)
    )
}

pub(crate) fn told(status: StatusCode, message: &str, code: &str, details: Value) -> ApiError {
    ApiError::detailed(status, message, code, details)
}

/// A file that belongs to the agent, and is not one of the server's own.
pub(crate) fn own_path(path: &str) -> Result<&str, ApiError> {
    let path = file_path(path)?;
    if path == LEGACY_PROMPT || path.split('/').any(|part| part == ".paperclip-runtime") {
        return Err(ApiError::validation(format!(
            "{path} is reserved and cannot be used for agent files"
        )));
    }
    Ok(path)
}

pub(crate) fn require_text(content: &str) -> Result<(), ApiError> {
    if content.len() as u64 <= MAX_TEXT_BYTES {
        return Ok(());
    }
    Err(told(
        StatusCode::UNPROCESSABLE_ENTITY,
        "Instructions exceed the 1 MiB limit",
        "INSTRUCTION_CONTENT_INVALID",
        json!({}),
    ))
}

/// A file as it was when a change to it began.
#[derive(Debug, Clone, Default)]
pub(crate) struct Before {
    pub hash: Option<String>,
    /// Kept to put it back. Not for a file too large to be edited here.
    pub bytes: Option<Vec<u8>>,
    pub size: u64,
}

impl Before {
    pub(crate) fn read(folder: &Folder, path: &str) -> Result<Self, ApiError> {
        let read = folder.inspect(path, u64::MAX)?;
        Ok(read.map_or_else(Self::default, |read| Self {
            hash: Some(read.hash),
            bytes: read.bytes,
            size: read.size,
        }))
    }

    /// Undo a change that could not be finished.
    pub(crate) fn put_back(&self, folder: &Folder, path: &str) -> Result<(), ApiError> {
        match (&self.hash, &self.bytes) {
            (Some(_), Some(bytes)) => Ok(folder.write(path, bytes)?),
            (None, _) => Ok(folder.remove(path)?),
            (Some(_), None) => Ok(()),
        }
    }
}

/// Put a content in its place, if there is room for it.
pub(crate) fn put(
    folder: &Folder,
    path: &str,
    content: &[u8],
    before: &Before,
) -> Result<(), ApiError> {
    let more = (content.len() as u64).saturating_sub(before.size);
    let entries = match before.hash {
        Some(_) => 0,
        None => path.split('/').count(),
    };
    folder.require_room(more, entries)?;
    Ok(folder.write(path, content)?)
}

/// Whether another file has this name, for a host that does not tell `A`
/// from `a`.
pub(crate) fn is_taken(folder: &Folder, path: &str) -> Result<bool, ApiError> {
    let wanted = path.to_lowercase();
    let below = format!("{wanted}/");
    let files = folder.list(Leaving::Nothing)?;
    Ok(files.iter().any(|file| {
        let has = file.path.to_lowercase();
        has == wanted || has.starts_with(&below)
    }))
}

/// What two contents have in common, and what one has in the place of the
/// other.
pub(crate) fn difference(from: &str, to: &str) -> Value {
    let (a, b): (Vec<char>, Vec<char>) = (from.chars().collect(), to.chars().collect());
    let start = a.iter().zip(&b).take_while(|(a, b)| a == b).count();
    let end = (a[start..].iter().rev())
        .zip(b[start..].iter().rev())
        .take_while(|(a, b)| a == b)
        .count();
    let text = |chars: &[char]| chars.iter().collect::<String>();
    json!({
        "prefix": text(&a[..start]),
        "removed": text(&a[start..a.len() - end]),
        "added": text(&b[start..b.len() - end]),
        "suffix": text(&a[a.len() - end..]),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_content_has_the_mark_that_the_original_gives_it() {
        let hash = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        assert_eq!(token(hash), "01234567-89ab-8def-a123-456789abcdef");
        assert!(uuid::Uuid::parse_str(&token(hash)).is_ok());
    }

    #[test]
    fn a_difference_is_what_changed_in_the_middle() {
        for (from, to, parts) in [
            ("a b c", "a x c", ["a ", "b", "x", " c"]),
            ("", "new", ["", "", "new", ""]),
            ("same", "same", ["same", "", "", ""]),
            ("aa", "aaa", ["aa", "", "a", ""]),
            ("é😀z", "é😁z", ["é", "😀", "😁", "z"]),
        ] {
            let found = difference(from, to);
            let found = ["prefix", "removed", "added", "suffix"].map(|key| found[key].clone());
            assert_eq!(found, parts.map(Value::from), "{from} {to}");
        }
    }

    #[test]
    fn the_names_of_the_server_are_not_for_agents() {
        for bad in ["promptTemplate.legacy.md", "a/.paperclip-runtime/b", "../a"] {
            assert!(own_path(bad).is_err(), "{bad}");
        }
        assert!(own_path("a/promptTemplate.legacy.md").is_ok());
    }
}
