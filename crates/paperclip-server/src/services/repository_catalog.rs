//! The repositories of GitHub that somebody reaches through the connections
//! of a company (P36; TS `tool-access.ts listGitHubRepositories`,
//! `github-access-discovery.ts`). Nobody sees what only another person's
//! sign-in reaches, administrators included. Nothing of it is saved.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, PoisonError, Weak};
use std::time::Duration;

use serde::Serialize;
use serde_json::Value;
use tokio::sync::{Mutex as AsyncMutex, Semaphore};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::AppState;
use crate::auth::Actor;
use crate::error::ApiError;
use crate::routes_skill_sources::skill_scan_resolved;
use crate::services::secrets::global_provider;
use crate::services::skill_github_auth::{
    Person, SkillScanCaller, SkillScanFallback, is_refreshable, reachable, scan_caller,
};
use crate::services::skill_publish::scan_api_error;
use crate::services::skill_scan::{AccountList, GitHubRead, ScanError};

/// For the whole list. What is not read by then is missing in it.
const TIME: Duration = Duration::from_secs(60);
/// Lists that are read at once.
static READING: Semaphore = Semaphore::const_new(8);
/// Who reads or waits. One after the other, so that nobody takes all places.
static TURNS: Mutex<BTreeMap<String, Weak<AsyncMutex<()>>>> = Mutex::new(BTreeMap::new());
/// Of one hundred each. Whoever reaches more names the address instead.
const MAX_PAGES: u32 = 100;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Repository {
    /// GitHub's own, which stays when it is renamed.
    pub id: String,
    pub full_name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub owner_type: Option<&'static str>,
    pub url: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub private: Option<bool>,
    pub connections: Vec<String>,
    pub connection_ids: Vec<Uuid>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Offer {
    pub id: Uuid,
    pub name: String,
}

#[derive(Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Catalog {
    pub repositories: Vec<Repository>,
    pub connections: Vec<Offer>,
    pub connection_count: usize,
    /// Of these something is missing. Why is not said, as it can tell of a
    /// credential.
    pub failed_connection_count: usize,
}

fn odd(what: &str) -> ScanError {
    ScanError::Unprocessable(format!("GitHub returned {what}"))
}

/// An id of GitHub, as a number or a text.
fn github_id(value: &Value) -> Option<String> {
    match value {
        Value::Number(number) => number
            .as_i64()
            .filter(|id| *id > 0)
            .map(|id| id.to_string()),
        Value::String(text) => {
            let plain = text.len() <= 31 && text.bytes().all(|byte| byte.is_ascii_digit());
            (plain && !text.is_empty() && !text.starts_with('0')).then(|| text.clone())
        }
        _ => None,
    }
}

fn is_full_name(name: &str) -> bool {
    let Some((owner, repo)) = name.split_once('/') else {
        return false;
    };
    // Those of a business have an underscore.
    let plain = |byte: u8| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_');
    owner.starts_with(|first: char| first.is_ascii_alphanumeric())
        && owner.bytes().all(plain)
        && !matches!(repo, "" | "." | "..")
        && repo.bytes().all(|byte| plain(byte) || byte == b'.')
}

fn repository_in(row: &Value) -> Option<Repository> {
    let id = github_id(&row["id"])?;
    let full_name = row["full_name"].as_str().filter(|name| is_full_name(name));
    let full_name = full_name?.to_owned();
    Some(Repository {
        id,
        url: format!("https://github.com/{full_name}"),
        full_name,
        owner_type: match row["owner"]["type"].as_str() {
            Some("Organization") => Some("organization"),
            Some("User") => Some("personal"),
            _ => None,
        },
        private: row["private"].as_bool(),
        connections: Vec::new(),
        connection_ids: Vec::new(),
    })
}

/// Have `each` take the rows of every page.
async fn pages_of(
    reader: &dyn GitHubRead,
    list: AccountList,
    mut each: impl FnMut(&Value) -> Result<(), ScanError>,
) -> Result<(), ScanError> {
    let cancel = CancellationToken::new();
    for page in 1..=MAX_PAGES {
        let (answer, next) = reader.account_page(list, page, &cancel).await?;
        let rows = list.rows().map_or(&answer, |key| &answer[key]);
        let rows = rows.as_array();
        let rows = rows.ok_or_else(|| odd("invalid access metadata"))?;
        if next && rows.is_empty() {
            return Err(odd("invalid pagination"));
        }
        rows.iter().try_for_each(&mut each)?;
        if !next {
            return Ok(());
        }
    }
    Err(odd("more repositories than can be listed"))
}

fn turn_of(caller: &SkillScanCaller) -> Arc<AsyncMutex<()>> {
    turn_named(format!("{}:{}", caller.company_id, caller.caller_id))
}

/// To do one after the other what has the same name.
pub(crate) fn turn_named(name: String) -> Arc<AsyncMutex<()>> {
    let mut all = TURNS.lock().unwrap_or_else(PoisonError::into_inner);
    all.retain(|_, turn| turn.strong_count() > 0);
    if let Some(turn) = all.get(&name).and_then(Weak::upgrade) {
        return turn;
    }
    let turn = Arc::default();
    all.insert(name, Arc::downgrade(&turn));
    turn
}

async fn repositories_of(
    reader: &dyn GitHubRead,
    list: AccountList,
    all: &mut Vec<Repository>,
) -> Result<(), ScanError> {
    let mut left_out = 0;
    let done = pages_of(reader, list, |row| {
        match repository_in(row) {
            Some(repository) => all.push(repository),
            None => left_out += 1,
        }
        Ok(())
    });
    let done = done.await;
    if left_out > 0 {
        tracing::warn!(
            left_out,
            "GitHub named repositories in a way that is not known"
        );
    }
    done
}

/// What one credential reaches, added to `all` as it is read. The sign-in of
/// an app reaches what is in its installations, of which those that are
/// suspended give nothing.
async fn reached(
    reader: &dyn GitHubRead,
    app: bool,
    all: &mut Vec<Repository>,
) -> Result<(), ScanError> {
    if !app {
        return repositories_of(reader, AccountList::Repositories, all).await;
    }
    let mut installations = Vec::new();
    pages_of(reader, AccountList::Installations, |row| {
        if row["suspended_at"].is_null() {
            let id = row["id"].as_u64();
            installations.push(id.ok_or_else(|| odd("invalid access metadata"))?);
        }
        Ok(())
    })
    .await?;
    for id in installations {
        repositories_of(reader, AccountList::OfInstallation(id), all).await?;
    }
    if all.is_empty() {
        return Err(odd("no repository this app is installed for"));
    }
    Ok(())
}

/// Whether a connection signs in with an app, and not with a token somebody
/// made.
fn is_app(auth_kind: &str) -> bool {
    auth_kind == "oauth"
}

struct Loading<'a> {
    state: &'a AppState,
    actor: &'a Actor,
    company_id: Uuid,
    person: Person,
}

impl Loading<'_> {
    async fn catalog(&self) -> Result<Catalog, ApiError> {
        let state = self.state;
        let found = reachable(&state.store, self.company_id, &self.person).await;
        let found = found.map_err(scan_api_error)?;
        if found.is_empty() {
            return Ok(Catalog::default());
        }
        // Tests put a reader of their own in its place.
        let provider = if skill_scan_resolved(state) {
            Some(global_provider(&state.config).map_err(|err| {
                tracing::error!(error = %err, "secret provider unavailable");
                ApiError::internal("secret provider unavailable")
            })?)
        } else {
            None
        };
        let caller = scan_caller(self.actor, self.company_id);
        let own = turn_of(&caller);
        let turn = async {
            let own = own.lock().await;
            (own, READING.acquire().await)
        };
        let Ok((_own, Ok(_place))) = tokio::time::timeout(TIME, turn).await else {
            return Err(ApiError::conflict(
                "Many lists of repositories are being read. Try again shortly.",
            ));
        };
        let until = Instant::now() + TIME;
        let shared = state.skill_scan_shared.apart();
        let resolver = provider.as_ref().map(|provider| SkillScanFallback {
            store: &state.store,
            provider,
            shared: &shared,
            base_url: &state.config.github_api_base_url,
            caller: &caller,
            actor: self.actor,
        });
        let mut all = BTreeMap::new();
        let mut catalog = Catalog::default();
        let work = async {
            for one in &found {
                let connection = &one.connection;
                let mut failed = false;
                for grant in &one.grants {
                    let app = is_app(&connection.auth_kind);
                    let grant = grant.as_deref();
                    let mut rows = Vec::new();
                    let list = self.list(resolver.as_ref(), connection.id, grant, app, &mut rows);
                    let list = tokio::time::timeout_at(until, list).await;
                    if let Err(err) = list.unwrap_or_else(|_| Err(odd("not all of it in time"))) {
                        tracing::warn!(connection = %connection.id, %err, "repositories of a GitHub connection not listed");
                        failed = true;
                    }
                    // Also of one that was not read to its end.
                    for row in rows {
                        merge(&mut all, row, connection.id, &connection.name);
                    }
                }
                catalog.connection_count += 1;
                catalog.failed_connection_count += usize::from(failed);
                catalog.connections.push(Offer {
                    id: connection.id,
                    name: connection.name.clone(),
                });
            }
        };
        match &resolver {
            Some(resolver) => resolver.admit().map_err(scan_api_error)?.run(work).await,
            None => work.await,
        }
        catalog.repositories = all.into_values().collect();
        catalog.repositories.sort_by_cached_key(|one: &Repository| {
            (one.full_name.to_ascii_lowercase(), one.full_name.clone())
        });
        Ok(catalog)
    }

    async fn list(
        &self,
        resolver: Option<&SkillScanFallback<'_>>,
        connection_id: Uuid,
        grant_id: Option<&str>,
        app: bool,
        all: &mut Vec<Repository>,
    ) -> Result<(), ScanError> {
        let reader = async || -> Result<Arc<dyn GitHubRead>, ScanError> {
            let Some(resolver) = resolver else {
                return Ok(Arc::clone(&self.state.skill_scan.github));
            };
            let found = resolver.reader_for(&self.person, connection_id, grant_id);
            let found = found.await?;
            let none = || ScanError::Unprocessable("Its credential cannot be used".to_owned());
            Ok(found.ok_or_else(none)?.reader)
        };
        match reached(reader().await?.as_ref(), app, all).await {
            // It is renewed when it is asked for again.
            Err(err) if grant_id.is_some() && is_refreshable(&err) => {
                all.clear();
                reached(reader().await?.as_ref(), app, all).await
            }
            done => done,
        }
    }
}

/// What several connections reach is there once, as it was read last.
fn merge(all: &mut BTreeMap<String, Repository>, mut row: Repository, id: Uuid, name: &str) {
    if let Some(known) = all.remove(&row.id) {
        row.connections = known.connections;
        row.connection_ids = known.connection_ids;
    }
    if !row.connections.iter().any(|known| known == name) {
        row.connections.push(name.to_owned());
    }
    if !row.connection_ids.contains(&id) {
        row.connection_ids.push(id);
    }
    all.insert(row.id.clone(), row);
}

pub async fn load(state: &AppState, actor: &Actor, company_id: Uuid) -> Result<Catalog, ApiError> {
    let person = Person::behind(&state.store, actor, company_id).await?;
    let loading = Loading {
        state,
        actor,
        company_id,
        person,
    };
    loading.catalog().await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::skill_scan::{GitSkillSnapshot, OpenSnapshotInput, SnapshotOptions};

    /// A whole first page, one row of which is odd, and no second one.
    struct Broken;

    #[async_trait::async_trait]
    impl GitHubRead for Broken {
        async fn api_path(&self, path: &str, _: &CancellationToken) -> Result<Value, ScanError> {
            if !path.ends_with("&page=1") {
                return Err(odd("gone"));
            }
            let row = |id| serde_json::json!({ "id": id, "full_name": format!("acme/r{id}") });
            Ok((0..100).map(row).collect())
        }

        async fn open_snapshot(
            &self,
            _: OpenSnapshotInput,
            _: SnapshotOptions,
        ) -> Result<Arc<dyn GitSkillSnapshot>, ScanError> {
            Err(odd("none"))
        }
    }

    #[tokio::test]
    async fn what_was_read_stays_when_a_page_fails() {
        let mut all = Vec::new();
        assert!(reached(&Broken, false, &mut all).await.is_err());
        // The id of the first one is none.
        assert_eq!(all.len(), 99);
        assert_eq!(all[0].full_name, "acme/r1");
    }

    #[tokio::test]
    async fn one_caller_reads_one_list_at_a_time() {
        let caller = |name: &str| SkillScanCaller {
            company_id: Uuid::nil(),
            caller_id: name.to_owned(),
        };
        let (first, again) = (turn_of(&caller("ann")), turn_of(&caller("ann")));
        let _reading = first.lock().await;
        assert!(again.try_lock().is_err());
        assert!(turn_of(&caller("ben")).try_lock().is_ok());
    }

    #[test]
    fn only_plain_names_and_ids_are_taken() {
        for (name, fine) in [
            ("acme/widgets", true),
            ("acme/a_b.c-d", true),
            ("ann_acme/a", true),
            ("acme/..", false),
            ("-acme/a", false),
            ("acme", false),
            ("acme/a/b", false),
            ("acme/a b", false),
            ("/a", false),
        ] {
            assert_eq!(is_full_name(name), fine, "{name}");
        }
        for (id, known) in [
            (serde_json::json!(7), Some("7")),
            (serde_json::json!("12"), Some("12")),
            (serde_json::json!("012"), None),
            (serde_json::json!(0), None),
            (serde_json::json!("7/x"), None),
            (Value::Null, None),
        ] {
            assert_eq!(github_id(&id).as_deref(), known);
        }
    }
}
