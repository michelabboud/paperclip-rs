//! Where uploaded files are kept: below one folder on the disk of the server
//! (TS `storage/`). Each has a key that begins with its company, which is
//! also its path.

use std::io;
use std::path::{Component, Path, PathBuf};

use paperclip_domain::now;
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use uuid::Uuid;

use crate::config::Config;
use crate::error::ApiError;
use crate::services::agent_files::blocking;

pub(crate) const PROVIDER: &str = "local_disk";
const MOST_SEGMENT: usize = 120;
const MOST_ENDING: usize = 16;

pub(crate) struct Storage {
    root: PathBuf,
}

/// A file that was just kept.
pub(crate) struct Kept {
    pub key: String,
    pub sha256: String,
}

/// Letters, digits and `._-`; all else becomes one `_`.
fn segment(text: &str) -> String {
    let mut clean = String::new();
    for c in text.trim().chars() {
        let c = if c.is_ascii_alphanumeric() || ".-".contains(c) {
            c
        } else {
            '_'
        };
        if c != '_' || !clean.ends_with('_') {
            clean.push(c);
        }
    }
    let clean: String = clean.trim_matches('_').chars().take(MOST_SEGMENT).collect();
    if clean.is_empty() || clean.chars().all(|c| c == '.') {
        return "file".to_owned();
    }
    clean
}

/// What it is for, without anything that leads elsewhere.
pub(crate) fn namespace(text: &str) -> String {
    let parts = text.split('/').filter(|part| !part.trim().is_empty());
    let parts: Vec<_> = parts.map(segment).collect();
    parts.join("/")
}

fn key(company: Uuid, namespace: &str, name: Option<&str>) -> String {
    let name = name.unwrap_or_default();
    let (stem, ending) = match name.rsplit_once('.') {
        Some((stem, ending)) if !stem.is_empty() => (stem, ending),
        _ => (name, ""),
    };
    let ending = ending.chars().filter(char::is_ascii_alphanumeric);
    let ending: String = ending.take(MOST_ENDING).collect();
    let dot = if ending.is_empty() { "" } else { "." };
    let day = now().date();
    format!(
        "{company}/{namespace}/{:04}/{:02}/{:02}/{}-{}{dot}{}",
        day.year(),
        u8::from(day.month()),
        day.day(),
        Uuid::new_v4(),
        segment(stem),
        ending.to_ascii_lowercase()
    )
}

fn write(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let folder = path.parent().ok_or(io::ErrorKind::InvalidInput)?;
    std::fs::create_dir_all(folder)?;
    // Under another name first, so that no part of a file is ever read.
    let begun = path.with_extension(format!("begun-{}", Uuid::new_v4()));
    let done = std::fs::write(&begun, bytes).and_then(|()| std::fs::rename(&begun, path));
    if done.is_err() {
        let _ = std::fs::remove_file(&begun);
    }
    done
}

impl Storage {
    pub(crate) fn of(config: &Config) -> Result<Self, ApiError> {
        let root = config.storage_dir.clone();
        let root = root.ok_or_else(|| {
            ApiError::internal("files cannot be kept: this server only stores them on its disk")
        })?;
        Ok(Self { root })
    }

    /// The path of a key of this company.
    fn path(&self, company: Uuid, key: &str) -> Result<PathBuf, ApiError> {
        let path = Path::new(key);
        let is_inside = path
            .components()
            .all(|part| matches!(part, Component::Normal(_)));
        if !is_inside || !key.starts_with(&format!("{company}/")) || key.contains('\\') {
            return Err(ApiError::not_found("Object not found"));
        }
        Ok(self.root.join(path))
    }

    pub(crate) async fn keep(
        &self,
        company: Uuid,
        namespace: &str,
        name: Option<&str>,
        bytes: Vec<u8>,
    ) -> Result<Kept, ApiError> {
        let key = key(company, namespace, name);
        let path = self.path(company, &key)?;
        let sha256 = blocking(move || {
            write(&path, &bytes)
                .map_err(|err| ApiError::internal(format!("a file was not kept: {err}")))?;
            let digest = Sha256::digest(&bytes);
            Ok(digest.iter().map(|byte| format!("{byte:02x}")).collect())
        });
        Ok(Kept {
            sha256: sha256.await?,
            key,
        })
    }

    /// `length` bytes of a file from `begin`.
    pub(crate) async fn read(
        &self,
        company: Uuid,
        key: &str,
        begin: u64,
        length: u64,
    ) -> Result<tokio::io::Take<tokio::fs::File>, ApiError> {
        let failed = |err: io::Error| match err.kind() {
            io::ErrorKind::NotFound | io::ErrorKind::NotADirectory => {
                ApiError::not_found("Object not found")
            }
            _ => ApiError::internal(format!("a file was not read: {err}")),
        };
        let path = self.path(company, key)?;
        let mut file = tokio::fs::File::open(path).await.map_err(failed)?;
        let found = file.metadata().await.map_err(failed)?;
        if !found.is_file() || found.len() < begin.saturating_add(length) {
            return Err(ApiError::not_found("Object not found"));
        }
        file.seek(io::SeekFrom::Start(begin))
            .await
            .map_err(failed)?;
        Ok(file.take(length))
    }

    /// Nothing knows of the file any more, so that it stays is only a pity.
    pub(crate) async fn forget(&self, company: Uuid, key: &str) {
        let Ok(path) = self.path(company, key) else {
            return;
        };
        if let Err(err) = tokio::fs::remove_file(path).await
            && err.kind() != io::ErrorKind::NotFound
        {
            tracing::warn!(%company, %err, "a file that nobody needs was not removed");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_lead_nowhere_else() {
        let company = Uuid::nil();
        for (name, end) in [
            (Some("My  Logo (1).PNG"), "-My_Logo_1.png"),
            (Some("../../etc/passwd"), "-.._..etcpasswd"),
            (Some(".."), "-file"),
            (Some(".env"), "-.env"),
            (Some("a.b.c"), "-a.b.c"),
            (Some("é"), "-file"),
            (None, "-file"),
        ] {
            let key = key(company, &namespace("assets//a b/x"), name);
            assert!(
                key.starts_with(&format!("{company}/assets/a_b/x/")),
                "{key}"
            );
            assert!(key.ends_with(end), "{key}");
            assert_eq!(key.split('/').count(), 8, "{key}");
        }
        let storage = Storage {
            root: PathBuf::from("/data"),
        };
        for key in [
            "/etc/passwd".to_owned(),
            format!("{company}/../x"),
            format!("{company}/./x"),
            format!("{}/x", Uuid::max()),
            format!("{company}/a\\b"),
        ] {
            // `a/./b` is the same as `a/b`, and stays inside.
            let is_inside = key.ends_with("/./x");
            assert_eq!(storage.path(company, &key).is_ok(), is_inside, "{key}");
        }
    }

    #[tokio::test]
    async fn a_file_is_read_in_parts_until_it_is_forgotten() {
        let root = std::env::temp_dir().join(format!("paperclip-files-{}", Uuid::new_v4()));
        let storage = Storage { root: root.clone() };
        let company = Uuid::new_v4();
        let kept = storage.keep(company, "assets/general", Some("a.txt"), b"hello".to_vec());
        let kept = kept.await.unwrap();
        assert!(kept.sha256.starts_with("2cf24dba5fb0a30e"));
        let read = async |begin, length| {
            let mut file = storage.read(company, &kept.key, begin, length).await?;
            let mut text = String::new();
            file.read_to_string(&mut text).await.unwrap();
            Ok::<_, ApiError>(text)
        };
        assert_eq!(read(0, 5).await.unwrap(), "hello");
        assert_eq!(read(1, 3).await.unwrap(), "ell");
        assert!(read(3, 3).await.is_err());
        storage.forget(company, &kept.key).await;
        assert!(read(0, 5).await.is_err());
        let _ = std::fs::remove_dir_all(&root);
    }
}
