//! The repositories of GitHub that somebody reaches through the connections
//! of a company (P36; TS `tool-access.ts listGitHubRepositories`,
//! `github-access-discovery.ts`). Nobody sees what only another person's
//! sign-in reaches, administrators included. Nothing of it is saved.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use serde::Serialize;
use serde_json::Value;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::AppState;
use crate::auth::Actor;
use crate::error::ApiError;
use crate::routes_skill_sources::skill_scan_resolved;
use crate::services::secrets::global_provider;
use crate::services::skill_github_auth::{
    Person, SkillScanFallback, is_refreshable, reachable, scan_caller,
};
use crate::services::skill_publish::scan_api_error;
use crate::services::skill_scan::{AccountList, GitHubRead, ScanError};

/// For what one sign-in reaches.
const TIME: Duration = Duration::from_secs(60);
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
    let plain = |byte: u8| byte.is_ascii_alphanumeric() || byte == b'-';
    owner.starts_with(|first: char| first.is_ascii_alphanumeric())
        && owner.bytes().all(plain)
        && !matches!(repo, "" | "." | "..")
        && repo
            .bytes()
            .all(|byte| plain(byte) || matches!(byte, b'_' | b'.'))
}

fn repository_in(row: &Value) -> Result<Repository, ScanError> {
    let invalid = || odd("invalid repository metadata");
    let id = github_id(&row["id"]).ok_or_else(invalid)?;
    let full_name = row["full_name"].as_str().filter(|name| is_full_name(name));
    let full_name = full_name.ok_or_else(invalid)?.to_owned();
    Ok(Repository {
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

async fn rows_of(reader: &dyn GitHubRead, list: AccountList) -> Result<Vec<Value>, ScanError> {
    let cancel = CancellationToken::new();
    let mut all = Vec::new();
    for page in 1..=MAX_PAGES {
        let (mut answer, next) = reader.account_page(list, page, &cancel).await?;
        let rows = match list.rows() {
            Some(key) => answer[key].take(),
            None => answer,
        };
        let Value::Array(rows) = rows else {
            return Err(odd("invalid access metadata"));
        };
        if next && rows.is_empty() {
            return Err(odd("invalid pagination"));
        }
        all.extend(rows);
        if !next {
            return Ok(all);
        }
    }
    Err(odd("more repositories than can be listed"))
}

/// What one credential reaches. The sign-in of an app reaches what is in its
/// installations, of which those that are suspended give nothing.
async fn reached(reader: &dyn GitHubRead, app: bool) -> Result<Vec<Repository>, ScanError> {
    if !app {
        let rows = rows_of(reader, AccountList::Repositories).await?;
        return rows.iter().map(repository_in).collect();
    }
    let mut all = Vec::new();
    for installation in rows_of(reader, AccountList::Installations).await? {
        if !installation["suspended_at"].is_null() {
            continue;
        }
        let id = installation["id"].as_u64();
        let id = id.ok_or_else(|| odd("invalid access metadata"))?;
        let rows = rows_of(reader, AccountList::OfInstallation(id)).await?;
        for row in &rows {
            all.push(repository_in(row)?);
        }
    }
    if all.is_empty() {
        return Err(odd("no repository this app is installed for"));
    }
    Ok(all)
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
        let resolver = provider.as_ref().map(|provider| SkillScanFallback {
            store: &state.store,
            provider,
            shared: &state.skill_scan_shared,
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
                    let list = self.list(resolver.as_ref(), connection.id, grant.as_deref(), app);
                    let list = tokio::time::timeout(TIME, list).await;
                    match list.unwrap_or_else(|_| Err(odd("nothing in time"))) {
                        Ok(rows) => {
                            for row in rows {
                                merge(&mut all, row, connection.id, &connection.name);
                            }
                        }
                        Err(err) => {
                            tracing::warn!(connection = %connection.id, %err, "repositories of a GitHub connection not listed");
                            failed = true;
                        }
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
    ) -> Result<Vec<Repository>, ScanError> {
        let reader = async || -> Result<Arc<dyn GitHubRead>, ScanError> {
            let Some(resolver) = resolver else {
                return Ok(Arc::clone(&self.state.skill_scan.github));
            };
            let found = resolver.reader_for(&self.person, connection_id, grant_id);
            let found = found.await?;
            let none = || ScanError::Unprocessable("Its credential cannot be used".to_owned());
            Ok(found.ok_or_else(none)?.reader)
        };
        let first = reached(reader().await?.as_ref(), app).await;
        match first {
            // It is renewed when it is asked for again.
            Err(err) if grant_id.is_some() && is_refreshable(&err) => {
                reached(reader().await?.as_ref(), app).await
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

    #[test]
    fn only_plain_names_and_ids_are_taken() {
        for (name, fine) in [
            ("acme/widgets", true),
            ("acme/a_b.c-d", true),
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
