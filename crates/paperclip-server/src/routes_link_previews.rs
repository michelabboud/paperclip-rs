//! Previews of the links in a text (P30; TS `routes/link-previews.ts`).
//! Plan: `docs/plans/parity/p30-link-previews.md`.

use std::collections::{HashMap, VecDeque};
use std::sync::{LazyLock, Mutex, PoisonError};
use std::time::{Duration, Instant};

use axum::Json;
use axum::extract::{Path, RawQuery, State};
use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::AppState;
use crate::auth::Actor;
use crate::error::ApiError;
use crate::routes_core::path_uuid;
use crate::routes_issues::board_user_id;
use crate::services::external_object_refresh::transport_of;
use crate::services::link_previews::{LONGEST_LINK, known, preview};

const MOST_LINKS: usize = 50;
/// Of one person in one company.
const MOST_ASKED: usize = 600;
const WINDOW: Duration = Duration::from_secs(60);

static ASKED: LazyLock<Mutex<Asked>> = LazyLock::new(Mutex::default);

pub fn routes() -> axum::Router<AppState> {
    axum::Router::new()
        .route("/api/companies/{cid}/link-preview", get(one))
        .route("/api/companies/{cid}/link-previews/cached", get(many))
}

/// When each person asked lately.
#[derive(Default)]
struct Asked(HashMap<(Uuid, String), VecDeque<Instant>>);

impl Asked {
    /// How often they may ask yet, or in how many seconds they may again.
    fn once_more(&mut self, who: (Uuid, String), now: Instant) -> Result<usize, u64> {
        let is_past = |at: &Instant| now.duration_since(*at) >= WINDOW;
        self.0.retain(|_, all| {
            while all.pop_front_if(|at| is_past(at)).is_some() {}
            !all.is_empty()
        });
        let all = self.0.entry(who).or_default();
        if let Some(first) = all.front().filter(|_| all.len() >= MOST_ASKED) {
            let left = WINDOW.saturating_sub(now.duration_since(*first));
            return Err(left.as_secs() + 1);
        }
        all.push_back(now);
        Ok(MOST_ASKED - all.len())
    }
}

/// The company, for a person who may read it.
async fn company_of(state: &AppState, actor: &Actor, cid: &str) -> Result<Uuid, ApiError> {
    let company = path_uuid(cid)?;
    actor.require_company(company)?;
    actor.require_board()?;
    state.store.get_company(company).await?;
    Ok(company)
}

fn links_in(query: Option<&str>) -> Vec<String> {
    let mut address = reqwest::Url::parse("http://localhost").expect("a plain address");
    address.set_query(query);
    let links = address.query_pairs().filter(|(key, _)| key == "url");
    links.map(|(_, link)| link.into_owned()).collect()
}

/// It can tell of private repositories, so no one else keeps it.
fn private(body: Value) -> Response {
    let uncached = [(header::CACHE_CONTROL, "private, no-store")];
    (uncached, Json(body)).into_response()
}

async fn one(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid): Path<String>,
    RawQuery(query): RawQuery,
) -> Result<Response, ApiError> {
    let company = company_of(&state, &actor, &cid).await?;
    let links = links_in(query.as_deref());
    let [link] = links.as_slice() else {
        return Err(ApiError::bad_request("A link URL is required"));
    };
    if link.len() > LONGEST_LINK {
        return Err(ApiError::bad_request("A link URL is required"));
    }
    let who = (company, board_user_id(&actor));
    let left = {
        let mut asked = ASKED.lock().unwrap_or_else(PoisonError::into_inner);
        asked.once_more(who, Instant::now())
    };
    let mut answer = match left {
        Ok(_) => private(preview(&state, &actor, company, link, &transport_of(&state)).await?),
        Err(_) => {
            let why = json!({ "error": "Link preview rate limit exceeded" });
            (StatusCode::TOO_MANY_REQUESTS, private(why)).into_response()
        }
    };
    tell_limit(answer.headers_mut(), left);
    Ok(answer)
}

fn tell_limit(headers: &mut HeaderMap, left: Result<usize, u64>) {
    let limit = HeaderName::from_static("x-ratelimit-limit");
    headers.insert(limit, HeaderValue::from(MOST_ASKED));
    let remaining = HeaderName::from_static("x-ratelimit-remaining");
    headers.insert(remaining, HeaderValue::from(left.unwrap_or_default()));
    if let Err(seconds) = left {
        headers.insert(header::RETRY_AFTER, HeaderValue::from(seconds));
    }
}

/// Those of a page at once. Nobody is asked for them, so it does not wait.
async fn many(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid): Path<String>,
    RawQuery(query): RawQuery,
) -> Result<Response, ApiError> {
    let company = company_of(&state, &actor, &cid).await?;
    let links = links_in(query.as_deref());
    let is_right = (1..=MOST_LINKS).contains(&links.len());
    if !is_right || links.iter().any(|link| link.len() > LONGEST_LINK) {
        let why = "A bounded list of link URLs is required";
        return Err(ApiError::bad_request(why));
    }
    Ok(private(known(&state, &actor, company, &links).await?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::routes_summary_slots::tests::{World, status_of};
    use crate::services::external_object_refresh::{
        ExternalTransport, TransportFuture, TransportResponse,
    };

    const LINK: &str = "https://github.com/Acme/App/pull/7";
    const URL: &str = "https://github.com/acme/app/pull/7";
    const TOKEN: &str = "company-token-for-github";

    /// A GitHub that shows its one pull request to those with the token.
    #[derive(Default)]
    struct GitHub {
        /// What it was asked, and whether with the token.
        asked: Mutex<Vec<(String, bool)>>,
        is_open: bool,
        is_slow: bool,
    }

    impl GitHub {
        fn asked(&self) -> Vec<(String, bool)> {
            std::mem::take(&mut self.asked.lock().unwrap())
        }
    }

    impl ExternalTransport for GitHub {
        fn get<'a>(
            &'a self,
            url: &'a reqwest::Url,
            headers: &'a [(String, String)],
            _: Duration,
        ) -> TransportFuture<'a> {
            Box::pin(async move {
                let login = headers.iter().find(|(name, _)| name == "authorization");
                let has_token = login.is_some_and(|(_, login)| login.ends_with(TOKEN));
                assert_eq!(login.is_some(), has_token);
                self.asked
                    .lock()
                    .unwrap()
                    .push((url.to_string(), has_token));
                if self.is_slow {
                    std::future::pending::<()>().await;
                }
                let is_there = has_token || self.is_open;
                let found = json!({
                    "title": "Fix it", "state": "open", "user": { "login": "ann" },
                    "updated_at": "2026-12-25T00:00:00Z", "mergeable": true,
                });
                Ok(TransportResponse {
                    status: if is_there { 200 } else { 404 },
                    headers: Vec::new(),
                    body: Ok(found.to_string().into_bytes()),
                })
            })
        }
    }

    impl World {
        async fn follows(&self, by: &Actor, github: &GitHub) -> Value {
            let seen = preview(&self.state, by, self.company, LINK, github).await;
            seen.unwrap()
        }

        async fn followed(&self, by: &Actor) -> Value {
            let links = [LINK.to_owned(), "https://x.test".to_owned()];
            let all = known(&self.state, by, self.company, &links).await;
            all.unwrap()["results"].clone()
        }

        async fn outdate_links(&self) {
            self.run(
                "UPDATE link_previews SET expires_at = 1, checked_at = 1",
                &[],
            )
            .await;
        }

        /// A connection to GitHub where only Ben signed in.
        async fn connects_github(&self) {
            use crate::services::skill_github_auth::tests::seed_github_connection;
            let id = seed_github_connection(&self.state.store, self.company).await;
            self.run(
                "INSERT INTO connection_grants (id, company_id, connection_id, kind, \
                 subject_user_id, status, created_at, updated_at) \
                 VALUES ('grant-1', ?, ?, 'user', ?, 'active', \
                 '2026-12-25T00:00:00Z', '2026-12-25T00:00:00Z')",
                &[
                    &self.company.to_string(),
                    &id.to_string(),
                    &board_user_id(&self.ben),
                ],
            )
            .await;
        }

        /// A token of the company, and Ann who may use such.
        async fn with_token() -> Self {
            let w = Self::new().await;
            let provider = crate::services::secrets::global_provider(&w.state.config).unwrap();
            let kept = provider.encrypt(&w.company.to_string(), TOKEN).unwrap();
            let store = &w.state.store;
            let secret = store.create_secret(w.company, "GITHUB_TOKEN", "company", &kept, None);
            secret.await.unwrap();
            for (person, role) in [(&w.ann, "admin"), (&w.ben, "viewer")] {
                let id = board_user_id(person);
                let joined = store.ensure_membership(w.company, "user", &id, Some(role));
                joined.await.unwrap();
            }
            w
        }
    }

    #[tokio::test]
    async fn a_link_is_looked_up_once_for_each_person() {
        let w = World::with_token().await;
        let github = GitHub::default();
        let seen = w.follows(&w.ann, &github).await;
        let api = "https://api.github.com/repos/Acme/App/pulls/7".to_owned();
        assert_eq!(github.asked(), [(api, true)]);
        let preview = &seen["preview"];
        assert_eq!(
            (&preview["title"], &preview["state"]),
            (&json!("Fix it"), &json!("open"))
        );
        assert_eq!(preview["author"], "ann");
        assert_eq!(preview["target"]["canonicalUrl"], URL);
        assert_eq!(preview["target"]["label"], "Acme/App#7");
        let lasts = seen["maxAgeMs"].as_i64().unwrap();
        assert!((1..=60_000).contains(&lasts), "{lasts}");
        assert_eq!(w.follows(&w.ann, &github).await["preview"], *preview);
        let known = w.followed(&w.ann).await;
        assert_eq!(known.as_object().unwrap().len(), 1);
        assert_eq!(known[URL]["preview"], *preview);
        assert!(github.asked().is_empty());

        // Ben may use no token, and is told nothing of what Ann saw.
        assert_eq!(w.followed(&w.ben).await, json!({}));
        assert_eq!(w.follows(&w.ben, &github).await["preview"], Value::Null);
        assert!(github.asked().iter().all(|(_, has_token)| !has_token));
        w.outdate_links().await;
        let open = GitHub {
            is_open: true,
            ..GitHub::default()
        };
        assert_eq!(w.follows(&w.ben, &open).await["preview"], *preview);
    }

    #[tokio::test]
    async fn two_who_ask_the_same_ask_github_once() {
        let w = World::with_token().await;
        let github = GitHub::default();
        let both = tokio::join!(w.follows(&w.ann, &github), w.follows(&w.ann, &github));
        assert_eq!(both.0["preview"], both.1["preview"]);
        assert_eq!(both.0["preview"]["title"], "Fix it");
        assert_eq!(github.asked().len(), 1);
    }

    #[tokio::test]
    async fn the_token_of_the_company_is_not_for_where_people_sign_in() {
        let w = World::with_token().await;
        let github = GitHub::default();
        assert_ne!(w.follows(&w.ann, &github).await["preview"], Value::Null);
        github.asked();
        w.outdate_links().await;
        // GitHub is connected, but Ann has no sign-in there.
        w.connects_github().await;
        assert_eq!(w.follows(&w.ann, &github).await["preview"], Value::Null);
        assert!(github.asked().iter().all(|(_, has_token)| !has_token));
        // Nor does what she saw before stay.
        assert_eq!(w.followed(&w.ann).await[URL]["preview"], Value::Null);
    }

    #[tokio::test]
    async fn what_was_known_stays_while_github_is_away() {
        let w = World::with_token().await;
        let before = w.follows(&w.ann, &GitHub::default()).await;
        w.outdate_links().await;
        assert_eq!(w.followed(&w.ann).await[URL]["maxAgeMs"], 0);
        let away = GitHub {
            is_slow: true,
            ..GitHub::default()
        };
        let seen = w.follows(&w.ann, &away).await;
        assert_eq!(seen["preview"], before["preview"]);
        assert_eq!(away.asked().len(), 1);
        // It is not asked again at once.
        let seen = w.follows(&w.ann, &away).await;
        assert_eq!(seen["preview"], before["preview"]);
        assert!(away.asked().is_empty());
    }

    #[tokio::test]
    async fn only_people_of_the_company_ask_and_only_for_some_links() {
        let w = World::new().await;
        let asks = async |by: &Actor, query: &str| {
            let at = || Path(w.company.to_string());
            let query = || RawQuery(Some(query.to_owned()));
            let state = || State(w.state.clone());
            let first = one(state(), by.clone(), at(), query()).await;
            let second = many(state(), by.clone(), at(), query()).await;
            (first, second)
        };
        let agent = w.agent_in(None);
        for (by, status) in [(&agent, 403), (&Actor::None, 401)] {
            let (first, second) = asks(by, "url=a").await;
            assert_eq!((status_of(first), status_of(second)), (status, status));
        }
        let long = format!("url={}", "a".repeat(LONGEST_LINK + 1));
        for wrong in ["", "link=a", &long] {
            let (first, second) = asks(&w.ann, wrong).await;
            assert_eq!((status_of(first), status_of(second)), (400, 400), "{wrong}");
        }
        let (first, second) = asks(&w.ann, &["url=a"; 51].join("&")).await;
        assert_eq!((status_of(first), status_of(second)), (400, 400));
        let (first, second) = asks(&w.ann, "url=https%3A%2F%2Fx.test%2Fa%3Fb").await;
        let first = first.unwrap();
        assert_eq!(first.headers()["x-ratelimit-limit"], "600");
        for answer in [first, second.unwrap()] {
            assert_eq!(answer.headers()["cache-control"], "private, no-store");
        }
        assert_eq!(links_in(Some("url=a%26b&x=1&url=c")), ["a&b", "c"]);
    }

    #[test]
    fn one_asks_so_often_in_a_minute() {
        let mut asked = Asked::default();
        let (ann, ben) = (
            (Uuid::nil(), "ann".to_owned()),
            (Uuid::nil(), "ben".to_owned()),
        );
        let now = Instant::now();
        for left in (0..MOST_ASKED).rev() {
            assert_eq!(asked.once_more(ann.clone(), now), Ok(left));
        }
        let later = now + Duration::from_secs(20);
        assert_eq!(asked.once_more(ann.clone(), later), Err(41));
        assert_eq!(asked.once_more(ben, later), Ok(MOST_ASKED - 1));
        assert_eq!(asked.once_more(ann, now + WINDOW), Ok(MOST_ASKED - 1));
        assert_eq!(asked.0.len(), 2);
    }
}
