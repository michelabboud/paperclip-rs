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
    Person, SkillScanFallback, has_github, may_use_credentials, reachable, scan_caller,
};
use crate::services::skill_publish::scan_api_error;

pub(crate) const LONGEST_LINK: usize = 2048;
/// To wait for one who asks the same, and to ask.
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
    let viewer = viewer(actor);
    let saved = state.store.link_previews(company, &viewer, &urls).await?;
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
    let before = saved().await?;
    if let Some(seen) = before.as_ref().filter(|seen| seen.expires_at > now_ms()) {
        return Ok(link.shown(seen, now_ms()));
    }
    let as_before = |before: Option<SavedPreview>| {
        let now = now_ms();
        let seen = SavedPreview {
            preview: before.and_then(|before| before.preview),
            checked_at: now,
            expires_at: now + FRESH_MS,
        };
        link.shown(&seen, now)
    };
    // One asks, and the others have the answer. So it is kept until that is
    // saved.
    let turn = turn_named(format!("{company}:{viewer}:{}", urls[0]));
    let Ok(_turn) = tokio::time::timeout(TIME, turn.lock()).await else {
        return Ok(as_before(before));
    };
    let before = saved().await?;
    if let Some(seen) = before.as_ref().filter(|seen| seen.expires_at > now_ms()) {
        return Ok(link.shown(seen, now_ms()));
    }
    let Ok(_place) = ASKING.try_acquire() else {
        return Ok(as_before(before));
    };
    let checked_at = now_ms();
    let answer = tokio::time::timeout(TIME, asked(state, actor, company, &link, github)).await;
    let answer = answer.unwrap_or(Ok(Answer::Nothing(FRESH_MS)));
    let answer = answer.unwrap_or_else(|err| {
        tracing::warn!(%err, "nothing to ask GitHub with for a link preview");
        Answer::Nothing(FRESH_MS)
    });
    let (preview, lasts) = match answer {
        Answer::Found(preview) => (Some(preview), FRESH_MS),
        Answer::Refused(lasts) => (None, lasts),
        // What was known is better than nothing.
        Answer::Nothing(lasts) => (before.and_then(|before| before.preview), lasts),
    };
    let seen = SavedPreview {
        preview,
        checked_at,
        expires_at: now_ms() + lasts.clamp(FRESH_MS, LONGEST_FRESH_MS),
    };
    let kept = state
        .store
        .save_link_preview(company, &viewer, &urls[0], &seen);
    if let Err(err) = kept.await {
        tracing::warn!(%err, "a link preview was not kept");
    }
    Ok(link.shown(&seen, now_ms()))
}

/// What GitHub said, and for how many milliseconds not to ask it again.
enum Answer {
    Found(Value),
    /// This person may not see it, or not any more.
    Refused(i64),
    /// It could not be asked, or knows nothing to show.
    Nothing(i64),
}

async fn asked(
    state: &AppState,
    actor: &Actor,
    company: Uuid,
    link: &PullRequest,
    github: &dyn ExternalTransport,
) -> Result<Answer, ApiError> {
    let id = format!("{}/{}#pull/{}", link.owner, link.repo, link.number);
    let ask = async |login: Login| {
        let outcome = resolve_pull_request(state, company, &id, login, github).await;
        match outcome {
            ExternalRefreshOutcome::Resolved(found) => {
                preview_of(&found).map_or(Answer::Nothing(FRESH_MS), Answer::Found)
            }
            ExternalRefreshOutcome::Failed {
                liveness,
                retry_after_secs,
                ..
            } => {
                let lasts = i64::from(retry_after_secs) * 1000;
                match liveness {
                    "auth_required" => Answer::Refused(lasts),
                    _ => Answer::Nothing(lasts),
                }
            }
            ExternalRefreshOutcome::NoResolver => Answer::Nothing(FRESH_MS),
        }
    };
    let store = &state.store;
    let person = Person::behind(store, actor, company).await?;
    let may = may_use_credentials(store, company, &person).await;
    // Who may use no credentials, as a viewer, sees what all see.
    if !may.map_err(scan_api_error)? {
        return Ok(ask(Login::None).await);
    }
    // Where people have sign-ins of their own, these decide who sees what.
    // The token of the company would show all of them the same.
    if !has_github(store, company).await.map_err(scan_api_error)? {
        return Ok(ask(Login::OfCompany).await);
    }
    let found = reachable(store, company, &person).await;
    let found = found.map_err(scan_api_error)?;
    // Sign-ins of another GitHub are not sent to this one.
    let Some(access) = GitHubAccess::of(state).filter(|_| !found.is_empty()) else {
        return Ok(ask(Login::None).await);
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
    let grants = found.iter().flat_map(|one| {
        let id = one.connection.id;
        one.grants.iter().map(move |grant| (id, grant.as_deref()))
    });
    let grants: Vec<_> = grants.take(MOST_SIGN_INS).collect();
    let mut answer = Answer::Nothing(FRESH_MS);
    // Until one sees it.
    for (id, grant) in grants {
        let place = sign_ins.admit().map_err(scan_api_error)?;
        let reader = match place.run(sign_ins.reader_for(&person, id, grant)).await {
            Ok(reader) => reader,
            Err(err) => {
                tracing::warn!(connection = %id, %err, "no sign-in for a link preview");
                None
            }
        };
        let token = reader.as_ref().and_then(|reader| reader.token());
        let Some(token) = token.map(str::to_owned) else {
            continue;
        };
        answer = ask(Login::Token(token)).await;
        if !matches!(answer, Answer::Refused(_)) {
            break;
        }
    }
    Ok(answer)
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
