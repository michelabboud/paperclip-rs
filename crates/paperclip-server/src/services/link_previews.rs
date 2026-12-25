//! What a link in a text leads to: the title and the state of a pull request
//! at GitHub (P30; TS `services/link-previews.ts`, `github-link-preview.ts`).
//!
//! Only `api.github.com` is ever asked, for a repository and a number that
//! were taken from the link. It is asked with what the reader may use there,
//! and the answer is kept for that reader alone.

use std::time::Duration;

use paperclip_db::external_objects::ExternalRefreshOutcome;
use paperclip_db::link_previews::SavedPreview;
use serde_json::{Map, Value, json};
use tokio::sync::Semaphore;
use uuid::Uuid;

use crate::AppState;
use crate::auth::Actor;
use crate::error::ApiError;
use crate::services::external_object_refresh::{ExternalTransport, Login, resolve_pull_request};
use crate::services::project_checkout::GitHubAccess;
use crate::services::repository_catalog::turn_named;
use crate::services::skill_github_auth::{
    Person, SkillScanFallback, may_use_credentials, reachable, scan_caller,
};
use crate::services::skill_publish::scan_api_error;

pub(crate) const LONGEST_LINK: usize = 2048;
/// For one preview, waiting for others included.
const TIME: Duration = Duration::from_secs(if cfg!(test) { 2 } else { 5 });
const AT_ONCE: usize = 32;
/// Sign-ins that are tried for one pull request.
const MOST_SIGN_INS: usize = 3;
const FRESH_MS: i64 = 60_000;
const LONGEST_FRESH_MS: i64 = 60 * 60 * 1000;
/// The largest number that JSON readers keep exactly.
const LARGEST_NUMBER: u64 = 9_007_199_254_740_991;

static ASKING: Semaphore = Semaphore::const_new(AT_ONCE);

/// A pull request that a link leads to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PullRequest {
    owner: String,
    repo: String,
    number: u64,
}

impl PullRequest {
    /// None if it leads somewhere else. Nothing is asked for that.
    pub fn linked(href: &str) -> Option<Self> {
        if href.len() > LONGEST_LINK {
            return None;
        }
        let url = reqwest::Url::parse(href).ok()?;
        let is_github = matches!(url.host_str(), Some("github.com" | "www.github.com"));
        let has_login = !url.username().is_empty() || url.password().is_some();
        if url.scheme() != "https" || !is_github || has_login || url.port().is_some() {
            return None;
        }
        let mut parts = url.path_segments()?;
        let (owner, repo) = (parts.next()?, parts.next()?);
        if parts.next()? != "pull" {
            return None;
        }
        let number = parts.next()?;
        let is_plain = |byte: u8| byte.is_ascii_alphanumeric() || byte == b'-';
        let is_owner = !owner.is_empty()
            && owner.bytes().all(is_plain)
            && !owner.starts_with('-')
            && !owner.ends_with('-');
        let is_repo = !matches!(repo, "" | "." | "..")
            && (repo.bytes()).all(|byte| is_plain(byte) || matches!(byte, b'_' | b'.'));
        let is_number = !number.starts_with('0') && number.bytes().all(|it| it.is_ascii_digit());
        if !is_owner || !is_repo || !is_number {
            return None;
        }
        let number = number.parse().ok()?;
        (number <= LARGEST_NUMBER).then(|| Self {
            owner: owner.to_owned(),
            repo: repo.to_owned(),
            number,
        })
    }

    /// The same for each way to write it.
    pub fn url(&self) -> String {
        let Self {
            owner,
            repo,
            number,
        } = self;
        let name = format!("{owner}/{repo}").to_ascii_lowercase();
        format!("https://github.com/{name}/pull/{number}")
    }

    fn shown(&self, seen: &SavedPreview, now: i64) -> Value {
        let Self {
            owner,
            repo,
            number,
        } = self;
        let mut preview = seen.preview.clone().unwrap_or_default();
        if preview.is_object() {
            preview["target"] = json!({
                "provider": "github",
                "kind": "pull_request",
                "canonicalUrl": self.url(),
                "label": format!("{owner}/{repo}#{number}"),
            });
        }
        json!({ "preview": preview, "maxAgeMs": (seen.expires_at - now).max(0) })
    }
}

fn now_ms() -> i64 {
    let now = time::OffsetDateTime::now_utc();
    now.unix_timestamp() * 1000 + i64::from(now.millisecond())
}

/// Under which name the previews of somebody are kept.
fn viewer(actor: &Actor) -> String {
    match actor {
        Actor::Board { user_id, .. } if !user_id.is_nil() => user_id.to_string(),
        _ => String::new(),
    }
}

/// What this person saw of these links, without asking anybody.
pub(crate) async fn known(
    state: &AppState,
    actor: &Actor,
    company: Uuid,
    hrefs: &[String],
) -> Result<Value, ApiError> {
    let links: Vec<PullRequest> = hrefs
        .iter()
        .filter_map(|it| PullRequest::linked(it))
        .collect();
    let urls: Vec<String> = links.iter().map(PullRequest::url).collect();
    let saved = state.store.link_previews(company, &viewer(actor), &urls);
    let saved = saved.await?;
    let now = now_ms();
    let mut results = Map::new();
    for (link, url) in links.iter().zip(urls) {
        if let Some(seen) = saved.get(&url) {
            results.insert(url, link.shown(seen, now));
        }
    }
    Ok(json!({ "results": results }))
}

/// What this link leads to, asked for if it is not known or not known lately.
pub(crate) async fn preview(
    state: &AppState,
    actor: &Actor,
    company: Uuid,
    href: &str,
    github: &dyn ExternalTransport,
) -> Result<Value, ApiError> {
    let Some(link) = PullRequest::linked(href) else {
        return Ok(json!({ "preview": null, "maxAgeMs": FRESH_MS }));
    };
    let (viewer, urls) = (viewer(actor), [link.url()]);
    let saved = async || {
        let saved = state.store.link_previews(company, &viewer, &urls).await;
        saved.map(|mut saved| saved.remove(&urls[0]))
    };
    let mut before = saved().await?;
    let checked_at = now_ms();
    let is_fresh = |seen: &SavedPreview| seen.expires_at > checked_at;
    let mut is_mine = false;
    if !before.as_ref().is_some_and(is_fresh) {
        let ask = async {
            let turn = turn_named(format!("{company}:{viewer}:{}", urls[0]));
            let _turn = turn.lock().await;
            // Somebody may have asked the same meanwhile.
            if let Some(seen) = saved().await? {
                let fresh = is_fresh(&seen);
                before = Some(seen);
                if fresh {
                    return Ok(None);
                }
            }
            let Ok(_place) = ASKING.try_acquire() else {
                return Ok(None);
            };
            is_mine = true;
            asked(state, actor, company, &link, github).await.map(Some)
        };
        let answer = match tokio::time::timeout(TIME, ask).await {
            Ok(answer) => answer?,
            Err(_) => is_mine.then_some((None, FRESH_MS)),
        };
        let Some((preview, lasts)) = answer else {
            // Of this one another request takes care.
            let expires_at = match before.as_ref().filter(|seen| is_fresh(seen)) {
                Some(seen) => seen.expires_at,
                None => checked_at + FRESH_MS,
            };
            let shown = SavedPreview {
                preview: before.and_then(|before| before.preview),
                checked_at,
                expires_at,
            };
            return Ok(link.shown(&shown, checked_at));
        };
        // What was known is better than nothing.
        let preview = preview.or_else(|| before.and_then(|before| before.preview));
        let seen = SavedPreview {
            preview,
            checked_at,
            expires_at: now_ms() + lasts.clamp(FRESH_MS, LONGEST_FRESH_MS),
        };
        let kept = state
            .store
            .save_link_preview(company, &viewer, &urls[0], &seen);
        kept.await?;
        before = Some(seen);
    }
    let seen = before.ok_or_else(|| ApiError::internal("a link preview was lost"))?;
    Ok(link.shown(&seen, now_ms()))
}

/// The preview, and how many milliseconds it lasts.
async fn asked(
    state: &AppState,
    actor: &Actor,
    company: Uuid,
    link: &PullRequest,
    github: &dyn ExternalTransport,
) -> Result<(Option<Value>, i64), ApiError> {
    let PullRequest {
        owner,
        repo,
        number,
    } = link;
    let id = format!("{owner}/{repo}#pull/{number}");
    let mut answer = None;
    for login in logins(state, actor, company).await? {
        let outcome = resolve_pull_request(state, company, &id, login, github).await;
        let is_closed = matches!(
            outcome,
            ExternalRefreshOutcome::Failed {
                liveness: "auth_required",
                ..
            }
        );
        answer = Some(outcome);
        if !is_closed {
            break;
        }
    }
    Ok(match answer {
        Some(ExternalRefreshOutcome::Resolved(found)) => (preview_of(&found), FRESH_MS),
        Some(ExternalRefreshOutcome::Failed {
            retry_after_secs, ..
        }) => (None, i64::from(retry_after_secs) * 1000),
        Some(ExternalRefreshOutcome::NoResolver) | None => (None, FRESH_MS),
    })
}

fn preview_of(found: &Value) -> Option<Value> {
    let data = &found["data"];
    let title = data["title"]
        .as_str()
        .filter(|title| !title.trim().is_empty())?;
    let state = match (data["state"].as_str(), data["mergeable"].as_bool()) {
        _ if data["merged"] == true => "merged",
        (Some("closed"), _) => "closed",
        (Some("open"), _) if data["draft"] == true => "draft",
        (Some("open"), Some(false)) => "conflicts",
        (Some("open"), _) => "open",
        _ => "unknown",
    };
    Some(json!({
        "title": title,
        "state": state,
        "author": data["authorLogin"],
        "updatedAt": found["remoteVersion"],
    }))
}

/// With what to ask for somebody, best first: the GitHub sign-ins that they
/// may use, or else the token of the company. Who may use no credentials, as
/// a viewer, sees what all see.
async fn logins(state: &AppState, actor: &Actor, company: Uuid) -> Result<Vec<Login>, ApiError> {
    let store = &state.store;
    let person = Person::behind(store, actor, company).await?;
    let may = may_use_credentials(store, company, &person).await;
    if !may.map_err(scan_api_error)? {
        return Ok(vec![Login::None]);
    }
    let found = reachable(store, company, &person).await;
    let found = found.map_err(scan_api_error)?;
    // Sign-ins of another GitHub are not sent to this one.
    let access = GitHubAccess::of(state);
    let Some(access) = access.filter(|_| !found.is_empty()) else {
        return Ok(vec![Login::OfCompany]);
    };
    let caller = scan_caller(actor, company);
    let shared = access.shared.apart();
    let sign_ins = SkillScanFallback {
        store,
        provider: &access.provider,
        shared: &shared,
        base_url: &access.api_base,
        caller: &caller,
        actor,
    };
    let mut logins = Vec::new();
    let work = async {
        for one in &found {
            for grant in &one.grants {
                if logins.len() == MOST_SIGN_INS {
                    return;
                }
                let id = one.connection.id;
                match sign_ins.reader_for(&person, id, grant.as_deref()).await {
                    Ok(Some(reader)) => {
                        let token = reader.token().map(str::to_owned);
                        logins.extend(token.map(Login::Token));
                    }
                    Ok(None) => {}
                    Err(err) => {
                        tracing::warn!(connection = %id, %err, "no sign-in for a link preview");
                    }
                }
            }
        }
    };
    sign_ins.admit().map_err(scan_api_error)?.run(work).await;
    Ok(logins)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_pull_requests_at_github_are_known() {
        let link = PullRequest::linked("https://WWW.github.com/Own-er/Re.po_1/pull/12/files?a#b");
        let link = link.unwrap();
        assert_eq!(link.url(), "https://github.com/own-er/re.po_1/pull/12");
        let seen = SavedPreview {
            preview: Some(json!({ "title": "A" })),
            checked_at: 0,
            expires_at: 5,
        };
        let shown = link.shown(&seen, 10);
        assert_eq!(shown["preview"]["target"]["label"], "Own-er/Re.po_1#12");
        assert_eq!(shown["maxAgeMs"], 0);
        for other in [
            "",
            "github.com/a/b/pull/1",
            "http://github.com/a/b/pull/1",
            "https://github.com.x.test/a/b/pull/1",
            "https://user@github.com/a/b/pull/1",
            "https://github.com:8443/a/b/pull/1",
            "https://github.com/a/b/pull/0",
            "https://github.com/a/b/pull/01",
            "https://github.com/a/b/pull/1x",
            "https://github.com/a/b/pull/",
            "https://github.com/a/b/pull/9007199254740992",
            "https://github.com/a/b/issues/1",
            "https://github.com/a/../pull/1",
            "https://github.com/a/%2e%2e/pull/1",
            "https://github.com/-a/b/pull/1",
            "https://github.com/a/b%2Fc/pull/1",
            "https://github.com//b/pull/1",
        ] {
            assert_eq!(PullRequest::linked(other), None, "{other}");
        }
        let long = format!("https://github.com/a/b/pull/1?{}", "x".repeat(LONGEST_LINK));
        assert_eq!(PullRequest::linked(&long), None);
    }

    #[test]
    fn a_pull_request_has_one_state() {
        let state = |data: Value| {
            let mut data = data;
            data["title"] = json!("A");
            preview_of(&json!({ "data": data })).unwrap()["state"].clone()
        };
        for (data, told) in [
            (json!({ "state": "closed", "merged": true }), "merged"),
            (json!({ "state": "closed" }), "closed"),
            (
                json!({ "state": "open", "draft": true, "mergeable": false }),
                "draft",
            ),
            (json!({ "state": "open", "mergeable": false }), "conflicts"),
            (json!({ "state": "open", "mergeable": null }), "open"),
            (json!({ "state": "other" }), "unknown"),
        ] {
            assert_eq!(state(data), told);
        }
        assert_eq!(preview_of(&json!({ "data": { "title": " " } })), None);
        assert_eq!(preview_of(&json!({ "data": { "notFound": true } })), None);
    }
}
