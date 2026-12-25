//! Gets a package that is in a repository on GitHub (P87; TS `resolveSource` in
//! `services/company-portability.ts`). It is asked for without a sign-in, as
//! whoever imports may not see what the server could.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, OnceLock};

use reqwest::Url;
use serde_json::{Map, Value};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::agent_files::blocking;
use super::company_package::{COMPANY, clean_path, settings_in, text};
use super::package_zip::entry;
use super::skill_git_snapshot::MSG_REF_UNAVAILABLE;
use super::skill_github_auth::scan_caller;
use super::skill_github_http::{HttpGitHubRead, LimiterClock, SharedGitHubDeps};
use super::skill_publish::scan_api_error;
use super::skill_scan::{
    GitHubRead, GitSkillSnapshot, MAX_FILE_BYTES, MAX_REPOSITORY_BYTES, MAX_REPOSITORY_FILES,
    OpenSnapshotInput, ScanError, SkillSourceScanLimiter, SnapshotOptions, TreeEntry,
    decode_uri_component,
};
use crate::AppState;
use crate::auth::Actor;
use crate::error::ApiError;

const USUAL_REF: &str = "main";
/// The branch that a repository shows first.
const FIRST_BRANCH: &str = "HEAD";
/// Of all files of a package together, as they are kept in memory.
const LARGEST: u64 = 256 * 1024 * 1024;
const LONGEST_REF: usize = 255;
/// Folders of which all files belong to the package.
const FOLDERS: [&str; 6] = ["agents", "skills", "projects", "tasks", "blobs", "images"];
const SETTINGS: [&str; 2] = [".paperclip.yaml", ".paperclip.yml"];
/// Of files that are left out.
const MOST_NAMED: usize = 20;
/// Who fetches packages now. Skills have limits of their own.
static LIMITER: OnceLock<Arc<SkillSourceScanLimiter<LimiterClock>>> = OnceLock::new();

/// Where a package is.
#[derive(Debug, PartialEq)]
struct Place {
    repository: String,
    /// A branch, a tag or a commit.
    at: String,
    /// The folder that the package is in, if not the whole repository.
    folder: String,
    /// The file that describes the company, within the repository.
    company: String,
}

fn invalid(message: &str) -> ApiError {
    ApiError::validation(message)
}

fn join(folder: &str, name: &str) -> String {
    match folder {
        "" => name.to_owned(),
        folder => format!("{folder}/{name}"),
    }
}

/// Read the address of a package, as the original does: that of a repository,
/// one with `/tree/` or `/blob/`, or one with `?ref=`, `?path=`, `?companyPath=`.
fn place_of(address: &str) -> Result<Place, ApiError> {
    let url = Url::parse(address.trim()).map_err(|_| invalid("Invalid GitHub URL"))?;
    if url.scheme() != "https" {
        return Err(invalid("GitHub source URL must use HTTPS"));
    }
    let is_known = matches!(url.host_str(), Some("github.com" | "www.github.com"));
    if !is_known || url.port().is_some() || !url.username().is_empty() || url.password().is_some() {
        return Err(invalid(
            "Only packages on github.com can be brought in, by an address without a sign-in",
        ));
    }
    let parts = url.path().split('/').filter(|part| !part.is_empty());
    let parts: Option<Vec<String>> = parts.map(decode_uri_component).collect();
    let parts = parts.ok_or_else(|| invalid("Invalid GitHub URL"))?;
    let [owner, name, more @ ..] = &parts[..] else {
        return Err(invalid("Invalid GitHub URL"));
    };
    let end = name.len().saturating_sub(4);
    let is_git = name
        .get(end..)
        .is_some_and(|end| end.eq_ignore_ascii_case(".git"));
    let name = if is_git { &name[..end] } else { name };
    let repository = format!("https://github.com/{owner}/{name}");
    let repository = paperclip_db::parse_github_skill_repository_url(&repository);
    let repository = repository.ok_or_else(|| invalid("Invalid GitHub URL"))?;
    let repository = repository.repository_url;

    let asked = |key: &str| {
        let mut all = url.query_pairs().filter(|(name, _)| name == key);
        let value = all.next().map(|(_, value)| value.trim().replace('\\', "/"));
        value.filter(|value| !value.is_empty())
    };
    let path = |key: &str| asked(key).map(|path| path.trim_matches('/').to_owned());
    let path = |key: &str| path(key).filter(|path| !path.is_empty());
    let (at, folder, file) = (asked("ref"), path("path"), path("companyPath"));
    let is_asked = at.is_some() || folder.is_some() || file.is_some();
    let (at, folder, file) = match more {
        _ if is_asked => (at, folder, file),
        [kind, at, rest @ ..] if kind == "tree" => (Some(at.clone()), Some(rest.join("/")), None),
        [kind, at, rest @ ..] if kind == "blob" => {
            if rest.is_empty() {
                return Err(invalid("Invalid GitHub blob URL"));
            }
            (Some(at.clone()), None, Some(rest.join("/")))
        }
        _ => (None, None, None),
    };
    let above = |file: &String| file.rsplit_once('/').map(|(folder, _)| folder.to_owned());
    let folder = folder.or_else(|| file.as_ref().and_then(above));
    let file = file.filter(|file| file != COMPANY);
    let folder = folder.unwrap_or_default();
    let at = at.unwrap_or_else(|| USUAL_REF.to_owned());
    if at.len() > LONGEST_REF || at.starts_with('-') || at.contains(char::is_control) {
        return Err(invalid("The branch in the GitHub URL is not valid"));
    }
    Ok(Place {
        repository,
        at,
        company: file.unwrap_or_else(|| join(&folder, COMPANY)),
        folder,
    })
}

/// What went wrong, in words that fit a package. The others are of skills.
fn told(err: ScanError, at: &str) -> ApiError {
    match err {
        ScanError::Unprocessable(why) if why.starts_with("GitHub denied") => {
            invalid("The repository is not there, or not open to everybody")
        }
        ScanError::Unprocessable(why)
            if why == MSG_REF_UNAVAILABLE && at.bytes().all(|sign| sign.is_ascii_hexdigit()) =>
        {
            invalid("The branch is not there. Of a commit, give all 40 letters and digits.")
        }
        ScanError::Unprocessable(why) => invalid(&why.replace("skills repository", "repository")),
        ScanError::TooManyRequests {
            code,
            retry_after_seconds,
            ..
        } => scan_api_error(ScanError::TooManyRequests {
            msg: "Packages are being fetched from GitHub already, or too often. Try again shortly."
                .to_owned(),
            code,
            retry_after_seconds,
        }),
        ScanError::Provider(_) => ApiError::internal("GitHub could not be read."),
        err => scan_api_error(err),
    }
}

/// Whether a file, by its path in the package, may be part of it. There may be
/// much else in the repository.
fn belongs(path: &str) -> bool {
    let first = path.split_once('/').map(|(first, _)| first);
    first.is_some_and(|first| FOLDERS.contains(&first))
        || path.ends_with(".md")
        || SETTINGS.contains(&path)
}

/// Files by their paths in the package.
type InPackage<'e> = Vec<(String, &'e TreeEntry)>;

struct Opened {
    snapshot: Arc<dyn GitSkillSnapshot>,
    cancel: CancellationToken,
}

impl Opened {
    /// What these files have in them, by their hashes.
    async fn read(&self, files: &[&TreeEntry]) -> Result<HashMap<String, Vec<u8>>, ScanError> {
        let mut all = HashMap::new();
        let (mut some, mut size) = (Vec::new(), 0);
        let mut seen = HashSet::new();
        for file in files.iter().filter(|file| seen.insert(&file.sha)) {
            let own = file.size.unwrap_or_default();
            if own > MAX_FILE_BYTES {
                let bytes = self.snapshot.read_large(file, &self.cancel).await?;
                all.insert(file.sha.clone(), bytes);
                continue;
            }
            if size + own > MAX_REPOSITORY_BYTES || some.len() >= MAX_REPOSITORY_FILES {
                all.extend(self.snapshot.read_blobs(&some, &self.cancel).await?);
                (some, size) = (Vec::new(), 0);
            }
            size += own;
            some.push((*file).clone());
        }
        all.extend(self.snapshot.read_blobs(&some, &self.cancel).await?);
        Ok(all)
    }

    /// These files as a package has them, by their paths in it.
    async fn files(&self, some: &[(String, &TreeEntry)]) -> Result<Map<String, Value>, ApiError> {
        let ones: Vec<_> = some.iter().map(|(_, one)| *one).collect();
        let contents = self.read(&ones).await.map_err(|err| told(err, ""))?;
        let some = some
            .iter()
            .map(|(path, one)| (path.clone(), one.sha.clone()));
        let some: Vec<_> = some.collect();
        // It takes a while when it is much.
        blocking(move || {
            let mut files = Map::new();
            for (path, hash) in some {
                let bytes = contents
                    .get(&hash)
                    .ok_or_else(|| invalid(&format!("{path} could not be read from GitHub")))?;
                let content = entry(&path, bytes.clone());
                files.insert(path, content);
            }
            Ok(files)
        })
        .await
    }
}

async fn open(
    reader: &dyn GitHubRead,
    place: &Place,
    warnings: &mut Vec<String>,
) -> Result<Opened, ScanError> {
    let cancel = CancellationToken::new();
    let opens = |at: &str| {
        let input = OpenSnapshotInput {
            repository_url: place.repository.clone(),
            ref_: at.to_owned(),
            commit_sha: None,
        };
        let options = SnapshotOptions {
            cancel: cancel.clone(),
            on_download: None,
        };
        reader.open_snapshot(input, options)
    };
    let snapshot = match opens(&place.at).await {
        Err(ScanError::Unprocessable(why))
            if why == MSG_REF_UNAVAILABLE && place.at == USUAL_REF =>
        {
            warnings
                .push("GitHub ref main not found; falling back to the default branch.".to_owned());
            opens(FIRST_BRANCH).await?
        }
        opened => opened?,
    };
    Ok(Opened { snapshot, cancel })
}

/// Those that belong to the package and are not too large, by their paths in it,
/// and how much room is left.
fn wanted<'e>(
    all: &HashMap<&str, &'e TreeEntry>,
    warnings: &mut Vec<String>,
) -> Result<(InPackage<'e>, u64), ApiError> {
    let (mut wanted, mut left) = (Vec::new(), LARGEST);
    let mut too_large: Vec<&str> = Vec::new();
    for (path, one) in all.iter().filter(|(path, _)| belongs(path)) {
        let size = one.size.unwrap_or(u64::MAX);
        if size > MAX_REPOSITORY_BYTES {
            too_large.push(path);
            continue;
        }
        left = left.checked_sub(size).ok_or_else(|| {
            ApiError::payload_too_large(format!(
                "The package on GitHub is larger than {} MB",
                LARGEST / 1024 / 1024
            ))
        })?;
        wanted.push(((*path).to_owned(), *one));
    }
    too_large.sort_unstable();
    let named = too_large.iter().take(MOST_NAMED);
    warnings
        .extend(named.map(|path| format!("Skipped {path} of the repository, as it is too large.")));
    if let Some(more @ 1..) = too_large.len().checked_sub(MOST_NAMED) {
        warnings.push(format!("Skipped {more} more files that are too large."));
    }
    Ok((wanted, left))
}

/// The files of the package, by their paths in it.
async fn files_of(
    opened: &Opened,
    place: &Place,
    warnings: &mut Vec<String>,
) -> Result<Map<String, Value>, ApiError> {
    let prefix = match place.folder.as_str() {
        "" => String::new(),
        folder => format!("{folder}/"),
    };
    let entries = opened.snapshot.entries().iter();
    // Neither links nor other repositories.
    let entries = entries
        .filter(|one| one.type_ == "blob" && matches!(one.mode.as_str(), "100644" | "100755"));
    let (mut all, mut company) = (HashMap::new(), None);
    for one in entries {
        if one.path == place.company {
            company = Some(one);
        }
        if let Some(path) = one.path.strip_prefix(&prefix) {
            all.insert(path, one);
        }
    }
    let company = company.ok_or_else(|| invalid("GitHub company package is missing COMPANY.md"))?;
    // It may be somewhere else than all the rest.
    let own = company.path.strip_prefix(&prefix);
    all.insert(own.unwrap_or(&company.path), company);
    let (some, left) = wanted(&all, warnings)?;
    let mut files = opened.files(&some).await?;

    // The logo may be anywhere.
    let more = SETTINGS.iter().find_map(|name| files.get(*name)?.as_str());
    let more = more.unwrap_or_default().to_owned();
    let more = blocking(move || Ok(settings_in(&more))).await?;
    let logo = text(&more["company"]["logoPath"]).or_else(|| text(&more["company"]["logo"]));
    let logo = logo.map(|path| clean_path(&path));
    let logo = logo.filter(|path| !files.contains_key(path));
    let logo = logo.and_then(|path| {
        let one = all.get(path.as_str()).copied()?;
        Some((path, one))
    });
    let Some((path, one)) = logo else {
        return Ok(files);
    };
    if one
        .size
        .is_some_and(|size| size <= MAX_FILE_BYTES.min(left))
    {
        files.extend(opened.files(&[(path, one)]).await?);
    } else {
        warnings.push(format!(
            "Skipped the logo {path} of the repository, as it is too large."
        ));
    }
    Ok(files)
}

/// Get the package that an address names.
pub(crate) async fn fetch(
    state: &AppState,
    actor: &Actor,
    company: Uuid,
    source: &Value,
    warnings: &mut Vec<String>,
) -> Result<Map<String, Value>, ApiError> {
    let address = source["url"].as_str();
    let place = place_of(address.ok_or_else(|| invalid("Import source url is required"))?)?;
    let shared = state.skill_scan_shared.clone();
    let shared = SharedGitHubDeps {
        limiter: LIMITER.get_or_init(|| shared.apart().limiter).clone(),
        ..shared
    };
    let reader: Arc<dyn GitHubRead> =
        match Arc::ptr_eq(&state.skill_scan, &state.production_skill_scan) {
            true => Arc::new(HttpGitHubRead::new_with_shared(
                state.config.github_api_base_url.clone(),
                None,
                None,
                None,
                company.to_string(),
                scan_caller(actor, company).caller_id,
                shared,
            )),
            // Tests bring their own.
            false => Arc::clone(&state.skill_scan.github),
        };
    let opened = open(reader.as_ref(), &place, warnings).await;
    let opened = opened.map_err(|err| told(err, &place.at))?;
    let files = files_of(&opened, &place, warnings).await;
    if let Err(err) = opened.snapshot.release().await {
        tracing::warn!("the download of a package could not be removed: {err}");
    }
    files
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::routes_company_import::tests::Server;
    use crate::services::skill_scan::SkillScanReaders;
    use crate::services::skill_scan::test_fakes::{FakeAudit, Rig, blob_entry, make_rig};

    #[test]
    fn addresses_are_read_as_in_the_original() {
        let repository = "https://github.com/acme/moon";
        for (address, at, folder, company) in [
            ("https://github.com/acme/moon", "main", "", "COMPANY.md"),
            (
                "https://www.github.com/acme/moon.git/",
                "main",
                "",
                "COMPANY.md",
            ),
            (
                "https://github.com/acme/moon.GIT?path=x&companyPath=COMPANY.md",
                "main",
                "x",
                "x/COMPANY.md",
            ),
            (
                "https://github.com/acme/moon/tree/v1/a%20b/c",
                "v1",
                "a b/c",
                "a b/c/COMPANY.md",
            ),
            (
                "https://github.com/acme/moon/blob/dev/x/COMPANY.md",
                "dev",
                "x",
                "x/COMPANY.md",
            ),
            (
                "https://github.com/acme/moon/blob/dev/COMPANY.md",
                "dev",
                "",
                "COMPANY.md",
            ),
            (
                "https://github.com/acme/moon?ref=a/b&path=/x/",
                "a/b",
                "x",
                "x/COMPANY.md",
            ),
            (
                "https://github.com/acme/moon?companyPath=x/COMPANY.md",
                "main",
                "x",
                "x/COMPANY.md",
            ),
        ] {
            let place = place_of(address).unwrap();
            assert_eq!(place.repository, repository, "{address}");
            let found = (
                place.at.as_str(),
                place.folder.as_str(),
                place.company.as_str(),
            );
            assert_eq!(found, (at, folder, company), "{address}");
        }
        for address in [
            "http://github.com/acme/moon",
            "https://github.com/acme",
            "https://github.com/acme/moon/blob/main",
            "https://me:secret@github.com/acme/moon",
            "https://github.com:8443/acme/moon",
            "https://github.com.example.com/acme/moon",
            "https://127.0.0.1/acme/moon",
            "https://github.com/acme/..%2f..%2fmoon",
            "https://github.com/acme/moon?ref=--upload-pack=x",
            "moon",
        ] {
            assert!(place_of(address).is_err(), "{address}");
        }
    }

    fn rig() -> Rig {
        let mut blobs = HashMap::new();
        let more = "schema: paperclip/v1\ncompany:\n  logoPath: ./brand/logo.png\nagents:\n  ada:\n    \
                    adapter:\n      type: claude_local\n";
        let mut entries = Vec::new();
        for (path, content) in [
            ("README.md", "Not of it"),
            ("src/agents/x.txt", "Not of it"),
            ("moon/COMPANY.md", "---\nname: Moon\n---\n"),
            ("moon/.paperclip.yaml", more),
            ("moon/agents/ada/AGENTS.md", "---\nname: Ada\n---\nBe kind."),
            ("moon/agents/ada/how.txt", "Slowly."),
            ("moon/brand/logo.png", "logo"),
            ("moon/brand/other.png", "Not of it"),
            ("moon/build.rs", "Not of it"),
        ] {
            entries.push(blob_entry(path, content.as_bytes(), &mut blobs));
        }
        // It leads out of the repository.
        let mut link = blob_entry("moon/agents/ada/link.md", b"/etc/passwd", &mut blobs);
        link.mode = "120000".to_owned();
        entries.push(link);
        make_rig(entries, blobs)
    }

    #[tokio::test]
    async fn a_package_comes_from_a_folder_of_a_repository() {
        let mut server = Server::new(&[]).await;
        let rig = rig();
        let (inputs, released) = (rig.open_inputs.clone(), rig.release_count.clone());
        server.state.skill_scan = Arc::new(SkillScanReaders {
            github: Arc::new(rig.read),
            audit: Arc::new(FakeAudit::empty()),
        });
        let source = |url: &str| json!({ "type": "github", "url": url });
        let mut warnings = Vec::new();
        let address = source("https://github.com/acme/moon/tree/dev/moon");
        let nobody = Actor::None;
        let files = fetch(&server.state, &nobody, Uuid::nil(), &address, &mut warnings);
        let files = files.await.unwrap();
        let paths: Vec<_> = files.keys().collect();
        assert_eq!(
            paths,
            [
                ".paperclip.yaml",
                "COMPANY.md",
                "agents/ada/AGENTS.md",
                "agents/ada/how.txt",
                "brand/logo.png",
            ]
        );
        assert_eq!(files["brand/logo.png"]["contentType"], "image/png");
        assert_eq!(warnings, Vec::<String>::new());
        assert_eq!(inputs.lock().unwrap()[0].ref_, "dev");

        let sent = json!({ "source": address, "target": { "mode": "new_company" } });
        let (status, told) = server.sends_json("/preview", &sent).await;
        assert_eq!((status, &told["errors"]), (200, &json!([])), "{told}");
        let (status, told) = server.sends_json("", &sent).await;
        assert_eq!(status, 200, "{told}");
        let id = Uuid::parse_str(told["companyId"].as_str().unwrap()).unwrap();
        let store = &server.state.store;
        assert_eq!(store.get_company(id).await.unwrap().name, "Moon");
        assert_eq!(store.list_agents(id).await.unwrap()[0].name, "Ada");
        assert!(store.company_logo(id).await.unwrap().is_some());

        // At the top there is no package.
        let sent = json!({
            "source": source("https://github.com/acme/moon"), "target": { "mode": "new_company" },
        });
        let (status, told) = server.sends_json("/preview", &sent).await;
        assert_eq!(status, 422, "{told}");
        assert!(told.to_string().contains("missing COMPANY.md"));
        let released = released.load(std::sync::atomic::Ordering::SeqCst);
        assert_eq!(released, inputs.lock().unwrap().len());
    }

    /// GitHub, where nothing is called main.
    struct WithoutMain(Rig);

    #[async_trait::async_trait]
    impl GitHubRead for WithoutMain {
        async fn api_path(&self, _: &str, _: &CancellationToken) -> Result<Value, ScanError> {
            panic!("asking it is limited to a few times an hour")
        }

        async fn open_snapshot(
            &self,
            input: OpenSnapshotInput,
            options: SnapshotOptions,
        ) -> Result<Arc<dyn GitSkillSnapshot>, ScanError> {
            match input.ref_.as_str() {
                FIRST_BRANCH => self.0.read.open_snapshot(input, options).await,
                _ => Err(ScanError::Unprocessable(MSG_REF_UNAVAILABLE.to_owned())),
            }
        }
    }

    #[tokio::test]
    async fn the_first_branch_is_taken_when_none_is_called_main() {
        let reader = WithoutMain(rig());
        let mut place = place_of("https://github.com/acme/moon").unwrap();
        let mut warnings = Vec::new();
        assert!(open(&reader, &place, &mut warnings).await.is_ok());
        assert_eq!(warnings.len(), 1);
        // Somebody who names one wants that one.
        place.at = "dev".to_owned();
        assert!(open(&reader, &place, &mut warnings).await.is_err());
        assert_eq!(warnings.len(), 1);
    }
}
