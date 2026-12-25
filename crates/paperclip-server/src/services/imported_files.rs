//! Files and pictures of a package: what is attached to its tasks, the pictures
//! in its texts and the logo of its company (P83; TS
//! `services/company-portability.ts`). Their ids are chosen first, so that texts
//! can name them. They are kept just before the import is written, and taken
//! away again when it is not.

use std::collections::HashMap;
use std::sync::{Arc, LazyLock};

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use paperclip_db::StoreError;
use paperclip_db::assets::Asset;
use regex::{Captures, Regex};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::AppState;
use crate::auth::Actor;
use crate::config::Config;
use crate::error::ApiError;
use crate::routes_assets::{LOGO_TYPES, LOGOS, Upload, file_name, stored};
use crate::routes_company_import::hex;
use crate::services::agent_files::blocking;
use crate::services::company_package::{clean_path, embedded_assets, text};
use crate::services::storage::Storage;
use crate::services::{file_types, svg};

/// Files in here have their SHA-256 as their name.
const BLOBS: &str = "blobs/";
/// Of one package.
const MOST_FILES: usize = 20_000;
/// A file may be needed more than once. So much more than there is may come of
/// it, and else a small package would fill the disk.
const SPARE: u64 = 64 * 1024 * 1024;
const TIMES: u64 = 2;

pub(crate) fn bytes_of(entry: &Value) -> Option<Vec<u8>> {
    if let Some(text) = entry.as_str() {
        return Some(text.as_bytes().to_vec());
    }
    let is_known = entry["encoding"] == "base64";
    STANDARD
        .decode(entry["data"].as_str().filter(|_| is_known)?)
        .ok()
}

/// How many bytes that would be.
pub(crate) fn size_of(entry: &Value) -> u64 {
    let size = match (entry.as_str(), entry["data"].as_str()) {
        (Some(text), _) => text.len(),
        (None, Some(data)) => data.trim_end_matches('=').len() * 3 / 4,
        (None, None) => 0,
    };
    u64::try_from(size).unwrap_or(u64::MAX)
}

fn blob(sha256: &str) -> String {
    format!("{BLOBS}{sha256}")
}

/// What is wrong with files that are named after what is in them.
pub(crate) fn wrong_blobs(files: &Map<String, Value>) -> Vec<String> {
    let blobs = files
        .iter()
        .filter_map(|(path, entry)| Some((path, path.strip_prefix(BLOBS)?, entry)));
    let is_wrong = |(_, name, entry): &(&String, &str, &Value)| {
        bytes_of(entry).is_none_or(|bytes| hex(&Sha256::digest(&bytes)) != *name)
    };
    let tell = |(path, ..): (&String, &str, &Value)| {
        format!(
            "File {path} is not what its name says; the package is damaged or somebody changed it."
        )
    };
    blobs.filter(is_wrong).map(tell).collect()
}

/// The kind of a picture that can be a logo.
fn logo_kind(path: &str, entry: &Value) -> Option<String> {
    let said = file_types::essence(entry["contentType"].as_str().unwrap_or_default());
    if LOGO_TYPES.contains(&said.as_str()) {
        return Some(said);
    }
    let (_, ending) = path.rsplit_once('.')?;
    let kind = match ending.to_ascii_lowercase().as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "webp" => "image/webp",
        "gif" => "image/gif",
        "svg" => file_types::SVG,
        _ => return None,
    };
    Some(kind.to_owned())
}

/// Where a text shows a file of the company.
static ADDRESS: LazyLock<Regex> = LazyLock::new(|| {
    let address = r"(?i)/api/assets/([0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12})/content";
    Regex::new(address).expect("it is always the same")
});

/// The files that a text shows.
pub(crate) fn asset_ids(text: &str) -> impl Iterator<Item = Uuid> {
    let all = ADDRESS.captures_iter(text);
    all.filter_map(|found| Uuid::parse_str(&found[1]).ok())
}

/// Give the pictures in a text the ids that they get here.
fn renamed(text: &str, ids: &HashMap<String, Uuid>) -> Option<String> {
    if !ADDRESS.is_match(text) {
        return None;
    }
    let new = ADDRESS.replace_all(text, |found: &Captures<'_>| {
        match ids.get(&found[1].to_lowercase()) {
            Some(id) => format!("/api/assets/{id}/content"),
            None => found[0].to_owned(),
        }
    });
    Some(new.into_owned())
}

/// A file that is going to be kept.
#[derive(Debug)]
struct Wanted {
    id: Uuid,
    path: String,
    /// Instead of what the file has, when that cannot be shown as it is.
    clean: Option<Arc<Vec<u8>>>,
    name: Option<String>,
    kind: String,
    space: String,
}

/// What a file is to be here.
pub(crate) struct Use<'a> {
    pub name: Option<&'a str>,
    pub kind: String,
    pub space: String,
}

/// The files that an import needs.
#[derive(Debug)]
pub(crate) struct ImportedFiles {
    can_keep: bool,
    largest: u64,
    types: Vec<String>,
    room: u64,
    left_out: usize,
    /// SVG files that were cleaned, by their paths, as that takes a while, or why
    /// they are not taken. Only those that are taken stay in memory.
    cleaned: HashMap<String, Result<Arc<Vec<u8>>, Option<String>>>,
    wanted: Vec<Wanted>,
    pictures: HashMap<String, Uuid>,
    pub logo: Option<Uuid>,
}

impl ImportedFiles {
    pub(crate) fn of(files: &Map<String, Value>, config: &Config) -> Self {
        let there = files.values().map(size_of).fold(0, u64::saturating_add);
        Self {
            can_keep: Storage::of(config).is_ok(),
            largest: config.attachment_max_bytes,
            types: config.attachment_types.clone(),
            room: there.saturating_mul(TIMES).saturating_add(SPARE),
            left_out: 0,
            cleaned: HashMap::new(),
            wanted: Vec::new(),
            pictures: HashMap::new(),
            logo: None,
        }
    }

    /// Plan to keep a file. Gives its id and its size, or why not. Without a
    /// reason it was one of too many.
    fn want(
        &mut self,
        (path, entry): (&str, &Value),
        clean: Option<Arc<Vec<u8>>>,
        what: Use<'_>,
    ) -> Result<(Uuid, u64), Option<String>> {
        let why = |why: String| Err(Some(why));
        if !self.can_keep {
            return why("this server cannot keep files".to_owned());
        }
        let size = match &clean {
            Some(clean) => u64::try_from(clean.len()).unwrap_or(u64::MAX),
            None => size_of(entry),
        };
        if size == 0 {
            return why("it is empty".to_owned());
        }
        if size > self.largest {
            let most = file_types::size(self.largest);
            return why(format!("it is larger than the {most} limit"));
        }
        if size > self.room || self.wanted.len() >= MOST_FILES {
            self.left_out += 1;
            return Err(None);
        }
        self.room -= size;
        let id = paperclip_domain::new_id();
        self.wanted.push(Wanted {
            id,
            path: path.to_owned(),
            clean,
            name: what.name.and_then(file_name),
            kind: what.kind,
            space: what.space,
        });
        Ok((id, size))
    }

    /// The same for one that is shown as a picture of the company.
    fn want_picture(&mut self, of: (&str, &Value), what: Use<'_>) -> Result<Uuid, Option<String>> {
        if self.wanted.len() >= MOST_FILES {
            self.left_out += 1;
            return Err(None);
        }
        if what.kind != file_types::SVG {
            return self.want(of, None, what).map(|(id, _)| id);
        }
        let clean = match self.cleaned.get(of.0) {
            Some(Err(None)) => {
                self.left_out += 1;
                Err(None)
            }
            Some(known) => known.clone(),
            None => {
                let made = bytes_of(of.1).and_then(|raw| svg::clean(&raw));
                let made = made.map(|made| Arc::new(made.into_bytes()));
                made.ok_or_else(|| Some("its SVG cannot be shown safely".to_owned()))
            }
        };
        let taken = clean.and_then(|clean| {
            let (id, _) = self.want(of, Some(clean.clone()), what)?;
            Ok((id, clean))
        });
        let (id, known) = match taken {
            Ok((id, clean)) => (Ok(id), Ok(clean)),
            Err(why) => (Err(why.clone()), Err(why)),
        };
        self.cleaned.insert(of.0.to_owned(), known);
        id
    }

    /// The logo of a new company.
    pub(crate) fn take_logo(
        &mut self,
        files: &Map<String, Value>,
        manifest: &Value,
        warnings: &mut Vec<String>,
    ) {
        let company = &manifest["company"];
        let path = text(&company["logoPath"]).or_else(|| text(&company["logo"]));
        // That it is missing was told already.
        let Some(path) = path.map(|path| clean_path(&path)) else {
            return;
        };
        let Some(entry) = files.get(&path) else {
            return;
        };
        let taken = match logo_kind(&path, entry) {
            // It is not a blob, whose bytes were looked at before.
            Some(_) if bytes_of(entry).is_none() => Err(Some("it cannot be read".to_owned())),
            Some(kind) => {
                let (name, space) = (Some(path.as_str()), format!("assets/{LOGOS}"));
                self.want_picture((&path, entry), Use { name, kind, space })
            }
            None => Err(Some("its type is not supported".to_owned())),
        };
        match taken {
            Ok(id) => self.logo = Some(id),
            Err(Some(why)) => {
                warnings.push(format!("Skipped company logo {path} because {why}."));
            }
            Err(None) => {}
        }
    }

    /// The pictures that texts show.
    pub(crate) fn take_pictures(
        &mut self,
        files: &Map<String, Value>,
        manifest: &Value,
        warnings: &mut Vec<String>,
    ) {
        let all = embedded_assets(&manifest["embeddedAssets"]);
        self.left_out += all.len().saturating_sub(MOST_FILES);
        for one in all.into_iter().take(MOST_FILES) {
            let (Some(id), Some(sha256)) = (one["assetId"].as_str(), one["sha256"].as_str()) else {
                continue;
            };
            let kind = file_types::essence(one["contentType"].as_str().unwrap_or_default());
            let is_known = !kind.is_empty()
                && (kind == file_types::SVG || file_types::is_among(&kind, &self.types));
            let path = blob(sha256);
            let name = one["originalFilename"].as_str();
            let taken = match files.get(&path) {
                None => Err(Some(format!(
                    "its blob is missing from the package: {path}"
                ))),
                Some(_) if !is_known => Err(Some(format!("its type {kind} is not supported"))),
                Some(entry) => {
                    let space = "assets/general".to_owned();
                    self.want_picture((&path, entry), Use { name, kind, space })
                }
            };
            match taken {
                Ok(new) => {
                    self.pictures.insert(id.to_owned(), new);
                }
                Err(Some(why)) => warnings.push(format!(
                    "Embedded image asset {} was skipped because {why}; its references were left unchanged.",
                    name.unwrap_or(id)
                )),
                Err(None) => {}
            }
        }
        // They are freed one after another as soon as they are kept.
        self.cleaned.clear();
    }

    /// Have the texts of tasks and all that is text among the files show the
    /// pictures that are here then.
    pub(crate) fn rename_pictures(&self, files: &mut Map<String, Value>, manifest: &mut Value) {
        if self.pictures.is_empty() {
            return;
        }
        let rename = |text: &mut Value| {
            if let Some(new) = text.as_str().and_then(|text| renamed(text, &self.pictures)) {
                *text = Value::String(new);
            }
        };
        // Whatever is kept stays as it is. The others are blobs.
        let logo = self.wanted.iter().find(|one| Some(one.id) == self.logo);
        let logo = logo.map(|logo| logo.path.as_str());
        for (path, content) in files.iter_mut() {
            if content.is_string() && !path.starts_with(BLOBS) && Some(path.as_str()) != logo {
                rename(content);
            }
        }
        for task in manifest["issues"].as_array_mut().into_iter().flatten() {
            if let Some(description) = task.get_mut("description") {
                rename(description);
            }
            let comments = task.get_mut("comments").and_then(Value::as_array_mut);
            for body in comments
                .into_iter()
                .flatten()
                .filter_map(|comment| comment.get_mut("body"))
            {
                rename(body);
            }
        }
    }

    /// A file that is attached to a task.
    pub(crate) fn attach(
        &mut self,
        files: &Map<String, Value>,
        sha256: &str,
        what: Use<'_>,
    ) -> Result<(Uuid, u64), Option<String>> {
        let path = blob(sha256);
        let Some(entry) = files.get(&path) else {
            return Err(Some(format!(
                "its blob is missing from the package: {path}"
            )));
        };
        self.want((&path, entry), None, what)
    }

    /// Say when not all could be kept.
    pub(crate) fn more(&self) -> Option<String> {
        (self.left_out > 0).then(|| {
            format!(
                "{} files were left out, as the package needs too many or too much of them.",
                self.left_out
            )
        })
    }

    /// Keep all of them on the disk. Nothing knows of them yet.
    pub(crate) async fn keep(
        self,
        state: &AppState,
        actor: &Actor,
        company: Uuid,
        files: &Map<String, Value>,
    ) -> Result<Vec<Asset>, ApiError> {
        let mut kept = Vec::with_capacity(self.wanted.len());
        for one in self.wanted {
            let bytes = match (one.clean, files.get(&one.path)) {
                (Some(clean), _) => Some(Arc::unwrap_or_clone(clean)),
                (None, Some(entry)) => {
                    let entry = entry.clone();
                    blocking(move || Ok(bytes_of(&entry))).await.ok().flatten()
                }
                (None, None) => None,
            };
            let file = bytes.map(|bytes| Upload {
                name: one.name,
                kind: one.kind,
                bytes,
                fields: HashMap::new(),
            });
            let made = match file {
                Some(file) => stored(state, actor, company, &one.space, file).await,
                None => Err(ApiError::internal("a file of a package is gone")),
            };
            match made {
                Ok(asset) => kept.push(Asset {
                    id: one.id,
                    ..asset
                }),
                Err(err) => {
                    forget(state, company, &kept).await;
                    return Err(err);
                }
            }
        }
        Ok(kept)
    }
}

async fn forget(state: &AppState, company: Uuid, kept: &[Asset]) {
    let Ok(storage) = Storage::of(&state.config) else {
        return;
    };
    for asset in kept {
        storage.forget(company, &asset.object_key).await;
    }
}

/// Take files away again of an import that failed with this. They are noted all
/// together or not at all.
pub(crate) async fn take_back(state: &AppState, company: Uuid, kept: &[Asset], why: &StoreError) {
    let Some(first) = kept.first() else {
        return;
    };
    // When the database did not answer it may still write all of it.
    if let StoreError::Database(err) = why
        && !matches!(err, sqlx::Error::Database(_))
    {
        tracing::warn!(%company, %err, "files are left that an import may need");
        return;
    }
    match state.store.asset(first.id).await {
        Ok(None) => forget(state, company, kept).await,
        Ok(Some(_)) => {}
        Err(err) => {
            tracing::warn!(%company, %err, "files that nobody may need are left");
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::auth::BoardSource;
    use crate::routes_company_import::tests::files_in;

    const OLD: &str = "0190A000-0000-7000-8000-000000000001";

    fn config() -> Config {
        let set = |key: &str| match key {
            "PAPERCLIP_HOME" => Some("/nowhere".to_owned()),
            "PAPERCLIP_ATTACHMENT_MAX_BYTES" => Some("1000".to_owned()),
            _ => None,
        };
        Config::from_getter(set).unwrap()
    }

    fn of_text(space: &str) -> Use<'_> {
        Use {
            name: Some("../a.txt"),
            kind: "text/plain".to_owned(),
            space: space.to_owned(),
        }
    }

    #[test]
    fn a_blob_is_what_its_name_says() {
        let name = hex(&Sha256::digest("hi"));
        let mut files = Map::new();
        files.insert(blob(&name), json!("hi"));
        files.insert("other".to_owned(), json!("hi"));
        assert!(wrong_blobs(&files).is_empty());
        let good = json!({ "encoding": "base64", "data": "aGk=" });
        assert_eq!((bytes_of(&good).unwrap().len(), size_of(&good)), (2, 2));
        files.insert(blob(&name), good);
        assert!(wrong_blobs(&files).is_empty());
        for wrong in [
            json!("ho"),
            json!({ "encoding": "base64", "data": "?" }),
            json!({ "encoding": "hex", "data": "aGk=" }),
            json!(null),
        ] {
            files.insert(blob(&name), wrong);
            assert_eq!(wrong_blobs(&files).len(), 1);
        }
    }

    #[test]
    fn a_small_package_does_not_become_too_much() {
        let mut files = Map::new();
        files.insert(blob("a"), json!("x".repeat(1000)));
        files.insert(blob("b"), json!("x".repeat(1001)));
        files.insert(blob("c"), json!(""));
        let mut own = ImportedFiles::of(&files, &config());
        assert_eq!(own.attach(&files, "a", of_text("s")).unwrap().1, 1000);
        assert_eq!(own.wanted[0].name.as_deref(), Some("a.txt"));
        for wrong in ["b", "c", "d"] {
            assert!(
                own.attach(&files, wrong, of_text("s"))
                    .unwrap_err()
                    .is_some()
            );
        }
        own.room = 1500;
        assert!(own.attach(&files, "a", of_text("s")).is_ok());
        assert_eq!(own.attach(&files, "a", of_text("s")), Err(None));
        assert!(own.more().unwrap().starts_with("1 files"));
    }

    #[test]
    fn a_picture_that_is_named_often_is_cleaned_once() {
        let good = "<svg xmlns=\"http://www.w3.org/2000/svg\"/>";
        let (good_hash, bad_hash) = ("a".repeat(64), "b".repeat(64));
        let mut files = Map::new();
        files.insert(blob(&good_hash), json!(good));
        files.insert(blob(&bad_hash), json!("<svg><!ENTITY"));
        let picture = |at: usize| {
            let sha256 = if at.is_multiple_of(2) {
                &good_hash
            } else {
                &bad_hash
            };
            json!({
                "assetId": format!("0190a000-0000-7000-8000-{at:012}"),
                "sha256": sha256, "contentType": "image/svg+xml",
            })
        };
        let all: Vec<_> = (0..MOST_FILES + 5).map(picture).collect();
        let manifest = json!({ "embeddedAssets": all });
        let (mut own, mut warnings) = (ImportedFiles::of(&files, &config()), Vec::new());
        own.take_pictures(&files, &manifest, &mut warnings);
        assert_eq!((own.cleaned.len(), own.left_out), (0, 5));
        let clean = |at: usize| own.wanted[at].clean.as_ref().unwrap();
        assert!(Arc::ptr_eq(clean(0), clean(MOST_FILES / 2 - 1)));
        assert_eq!(
            (own.wanted.len(), warnings.len()),
            (MOST_FILES / 2, MOST_FILES / 2)
        );
        own.wanted.extend((0..MOST_FILES).map(|_| Wanted {
            id: Uuid::nil(),
            path: String::new(),
            clean: None,
            name: None,
            kind: String::new(),
            space: String::new(),
        }));
        assert_eq!(own.attach(&files, &good_hash, of_text("s")), Err(None));

        // One for which there is no room does not stay in memory.
        let mut own = ImportedFiles::of(&files, &config());
        own.room = 1;
        for left_out in 1..3 {
            let what = Use {
                name: None,
                kind: file_types::SVG.to_owned(),
                space: "s".to_owned(),
            };
            let path = blob(&good_hash);
            let taken = own.want_picture((&path, &files[&path]), what);
            assert_eq!((taken, own.left_out), (Err(None), left_out));
            assert_eq!(own.cleaned[&path], Err(None));
        }
    }

    #[test]
    fn texts_show_the_pictures_that_are_here() {
        let sha256 = hex(&Sha256::digest("png"));
        let bad = hex(&Sha256::digest("<svg><!ENTITY"));
        let link = |id: &str| format!("![x](/api/assets/{id}/content)");
        let other = "0190a000-0000-7000-8000-000000000002";
        let mut files = json!({
            (blob(&sha256)): "png", (blob(&bad)): "<svg><!ENTITY",
            "plan.md": format!("{} {}", link(OLD), link(other)),
            "logo.svg": "<svg xmlns=\"http://www.w3.org/2000/svg\"><script>x</script></svg>",
        });
        let files = files.as_object_mut().unwrap();
        let mut manifest = json!({
            "company": { "logoPath": "./logo.svg" },
            "embeddedAssets": [
                { "assetId": OLD, "sha256": sha256, "contentType": "image/png" },
                { "assetId": other, "sha256": bad, "contentType": "image/svg+xml" },
            ],
            "issues": [
                { "description": link(OLD), "comments": [{ "body": link(&OLD.to_lowercase()) }, 1] },
                {},
            ],
        });
        let (mut own, mut warnings) = (ImportedFiles::of(files, &config()), Vec::new());
        own.take_logo(files, &manifest, &mut warnings);
        own.take_pictures(files, &manifest, &mut warnings);
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        own.rename_pictures(files, &mut manifest);
        let new = link(&own.pictures[&OLD.to_lowercase()].to_string());
        assert_eq!(files["plan.md"], format!("{new} {}", link(other)));
        assert_eq!(manifest["issues"][0]["description"], new);
        assert_eq!(manifest["issues"][0]["comments"][0]["body"], new);
        let logo = own.wanted.iter().find(|one| Some(one.id) == own.logo);
        let logo = logo.unwrap().clean.clone().unwrap();
        assert!(!String::from_utf8(logo.to_vec()).unwrap().contains("script"));
    }

    #[tokio::test]
    async fn files_of_a_failed_import_go_again() {
        let home = std::env::temp_dir().canonicalize().unwrap();
        let home = home.join(format!("paperclip-p83-{}", Uuid::new_v4()));
        let of = home.to_string_lossy().into_owned();
        let config = Config::from_getter(|key| (key == "PAPERCLIP_HOME").then(|| of.clone()));
        let store = paperclip_db::Store::connect_memory().await.unwrap();
        let state = AppState::new(store, config.unwrap());
        let actor = Actor::Board {
            user_id: Uuid::nil(),
            source: BoardSource::LocalImplicit,
            company_scope: None,
            instance_admin: true,
            memberships: vec![],
            read_only_companies: vec![],
            read_only: false,
            restricted_key: false,
        };
        let mut files = Map::new();
        files.insert(blob("a"), json!("hi"));
        files.insert(blob("b"), json!("ho"));
        let mut own = ImportedFiles::of(&files, &state.config);
        for name in ["a", "b"] {
            own.attach(&files, name, of_text("issues/x")).unwrap();
        }
        let company = state.store.create_company("Moon", "MOO").await.unwrap().id;
        let kept = own.keep(&state, &actor, company, &files).await.unwrap();
        assert_eq!((kept.len(), files_in(&home)), (2, 2));
        let refused = StoreError::Conflict("no".to_owned());
        // It may have been written when nobody answers.
        let unsure = StoreError::Database(sqlx::Error::WorkerCrashed);
        take_back(&state, company, &kept, &unsure).await;
        assert_eq!(files_in(&home), 2);
        take_back(&state, company, &kept, &refused).await;
        assert_eq!(files_in(&home), 0);

        let mut own = ImportedFiles::of(&files, &state.config);
        own.attach(&files, "a", of_text("issues/x")).unwrap();
        let kept = own.keep(&state, &actor, company, &files).await.unwrap();
        let by = crate::routes_assets::doer(&actor);
        state
            .store
            .create_asset(&kept[0], &by, &json!({}))
            .await
            .unwrap();
        take_back(&state, company, &kept, &refused).await;
        assert_eq!(files_in(&home), 1);
        std::fs::remove_dir_all(&home).unwrap();
    }
}
