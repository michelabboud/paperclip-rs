//! What happens in channels, for programs that wait for it (P56; TS
//! `GET /events/wait` and `/events/stream` in `routes/headless-queues-events.ts`).

use std::collections::{BTreeMap, VecDeque};
use std::convert::Infallible;
use std::time::Duration;

use axum::extract::{Path, Query, Request, State};
use axum::http::StatusCode;
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use futures::stream;
use paperclip_db::board_events::{BoardEvent, event_cursor};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::AppState;
use crate::error::ApiError;
use crate::routes_core::path_uuid;
use crate::routes_program_posts::{asked, wrong};
use crate::services::program_followers::{Follower, event_view};

const USUAL_WAIT: Duration = Duration::from_secs(30);
pub(crate) const LONGEST_WAIT: Duration = Duration::from_secs(120);
/// So that nothing on the way takes a quiet stream for a dead one.
const SIGN_OF_LIFE: Duration = Duration::from_secs(25);

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/companies/{companyId}/events/wait", get(wait))
        .route("/api/companies/{companyId}/events/stream", get(follow))
}

/// A time as people write it: `30s`, `1.5m` (TS `parseDurationMs`).
pub(crate) fn duration(said: &str) -> Option<f64> {
    let said = said.trim().to_ascii_lowercase();
    let end = said.find(|c: char| c.is_ascii_alphabetic())?;
    let (count, unit) = (said[..end].trim_end(), &said[end..]);
    let one = match unit {
        "ms" => 1.0,
        "s" => 1e3,
        "m" => 60e3,
        "h" => 3_600e3,
        "d" => 86_400e3,
        _ => return None,
    };
    let is_plain = |part: &str| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit());
    let is_number = match count.split_once('.') {
        Some((whole, part)) => is_plain(whole) && is_plain(part),
        None => is_plain(count),
    };
    is_number
        .then(|| count.parse::<f64>().ok())
        .flatten()
        .map(|count| count * one)
}

fn how_long(asked: &BTreeMap<String, Vec<String>>) -> Result<Duration, ApiError> {
    let one = |name: &str| {
        let said = asked.get(name).and_then(|all| all.first());
        said.filter(|text| !text.trim().is_empty())
    };
    let millis = match (one("timeoutMs"), one("timeout")) {
        (Some(said), _) => said.trim().parse::<f64>().ok(),
        (None, Some(said)) => duration(said),
        (None, None) => return Ok(USUAL_WAIT),
    };
    let millis = millis
        .filter(|millis| millis.is_finite() && *millis >= 0.0)
        .ok_or_else(|| wrong("The timeout is a number of timeoutMs, or a timeout such as 30s"))?;
    let most = LONGEST_WAIT.as_secs_f64();
    Ok(Duration::from_secs_f64((millis / 1e3).min(most)))
}

async fn wait(
    State(state): State<AppState>,
    Path(company): Path<String>,
    Query(query): Query<Vec<(String, String)>>,
    request: Request,
) -> Result<Response, ApiError> {
    let company = path_uuid(&company)?;
    let query = asked(query);
    let (parts, _) = request.into_parts();
    let ends = state.shutdown.clone();
    let mut follower = Follower::new(state, parts, company, &query).await?;
    let until = Instant::now() + how_long(&query)?;
    loop {
        let page = follower.look().await?;
        if let Some(first) = page.events.first() {
            return Ok(Json(event_view(company, first)).into_response());
        }
        let is_over = tokio::select! {
            biased;
            () = ends.cancelled() => true,
            () = tokio::time::sleep_until(until) => true,
            () = std::future::ready(()), if !page.is_end => false,
            () = follower.rung() => false,
        };
        if is_over {
            // From there on they can go on waiting.
            let place = [("x-paperclip-cursor", event_cursor(follower.seen))];
            return Ok((StatusCode::NO_CONTENT, place).into_response());
        }
    }
}

/// A stream of events, and what it has read but not sent.
struct Streamed {
    follower: Follower,
    ready: VecDeque<BoardEvent>,
    has_begun: bool,
    ends: CancellationToken,
}

impl Streamed {
    /// None when the server ends, or they may not follow any more. A program
    /// comes again then, with the last thing it got.
    async fn next(&mut self) -> Option<Event> {
        if !self.has_begun {
            self.has_begun = true;
            // With their place, for when they come again before anything came.
            let place = event_cursor(self.follower.seen);
            return Some(Event::default().id(place).comment("connected"));
        }
        loop {
            if self.ends.is_cancelled() {
                return None;
            }
            if let Some(event) = self.ready.pop_front() {
                let view = event_view(self.follower.company, &event);
                let sent = Event::default().id(event_cursor(event.seq));
                return Some(sent.event(event.kind).data(view.to_string()));
            }
            let page = match self.follower.look().await {
                Ok(page) => page,
                Err(err) => {
                    tracing::debug!(status = %err.status(), "a stream of events ends");
                    return None;
                }
            };
            self.ready = page.events.into();
            if self.ready.is_empty() && page.is_end {
                tokio::select! {
                    () = self.ends.cancelled() => return None,
                    () = self.follower.rung() => {}
                }
            }
        }
    }
}

async fn follow(
    State(state): State<AppState>,
    Path(company): Path<String>,
    Query(query): Query<Vec<(String, String)>>,
    request: Request,
) -> Result<Response, ApiError> {
    let company = path_uuid(&company)?;
    let mut query = asked(query);
    let (parts, _) = request.into_parts();
    // Who comes again asks at the same address, but is further by now.
    if let Some(last) = parts.headers.get("last-event-id") {
        let last = last
            .to_str()
            .map_err(|_| wrong("Last-Event-ID is not text"))?;
        if !last.trim().is_empty() {
            query.insert("after".to_owned(), vec![last.to_owned()]);
        }
    }
    let ends = state.shutdown.clone();
    let streamed = Streamed {
        follower: Follower::new(state, parts, company, &query).await?,
        ready: VecDeque::new(),
        has_begun: false,
        ends,
    };
    let events = stream::unfold(streamed, |mut streamed| async move {
        let event = streamed.next().await?;
        Some((Ok::<_, Infallible>(event), streamed))
    });
    let alive = KeepAlive::new().interval(SIGN_OF_LIFE).text("keepalive");
    let headers = [
        ("cache-control", "no-cache, no-transform"),
        // Else some servers in between hold it back.
        ("x-accel-buffering", "no"),
    ];
    Ok((headers, Sse::new(events).keep_alive(alive)).into_response())
}

#[cfg(test)]
mod tests {
    use axum::body::{Body, BodyDataStream};
    use futures::StreamExt;
    use serde_json::{Value, json};
    use uuid::Uuid;

    use super::*;
    use crate::auth::sha256_hex;
    use crate::routes_issues::board_user_id;
    use crate::routes_program_identity::tests::asks;
    use crate::routes_summary_slots::tests::World;

    /// A company with keys of Ann and Ben.
    struct Place {
        w: World,
        ann: String,
        ben: String,
    }

    impl Place {
        async fn new() -> Self {
            let w = World::new().await;
            let ann = w.limited_key(None, None).await;
            let ben = w.limited_key(None, None).await;
            let (who, hash) = (board_user_id(&w.ben), sha256_hex(&ben));
            let sql = "UPDATE board_api_keys SET user_id = ? WHERE key_hash = ?";
            w.run(sql, &[&who, &hash]).await;
            Self { w, ann, ben }
        }

        async fn posts(&self, body: Value) {
            let at = format!("/api/companies/{}/channels/posts", self.w.company);
            let filed = asks(&self.w, Some(&self.ann), ("POST", &at), body).await;
            assert_eq!(filed.0, 201, "{}", filed.1);
        }

        async fn waits(&self, key: &str, query: &str) -> (u16, Value) {
            let at = format!("/api/companies/{}/events/wait?{query}", self.w.company);
            asks(&self.w, Some(key), ("GET", &at), json!({})).await
        }

        /// The place in the log of what they get at once, 0 for nothing.
        async fn first(&self, key: &str, query: &str) -> i64 {
            let query = format!("timeoutMs=0&{query}");
            let (status, told) = self.waits(key, &query).await;
            assert!([200, 204].contains(&status), "{query} {told}");
            told["seq"].as_i64().unwrap_or_default()
        }

        async fn stream(&self, key: &str, query: &str, last: &str) -> BodyDataStream {
            let at = format!("/api/companies/{}/events/stream?{query}", self.w.company);
            let request = Request::builder()
                .uri(at)
                .header("host", "localhost")
                .header("last-event-id", last)
                .header("authorization", format!("Bearer {key}"))
                .body(Body::empty())
                .unwrap();
            let app = crate::app(self.w.state.clone());
            let answer = tower::ServiceExt::oneshot(app, request).await.unwrap();
            assert_eq!(answer.status(), StatusCode::OK);
            assert_eq!(answer.headers()["content-type"], "text/event-stream");
            let mut stream = answer.into_body().into_data_stream();
            let begin = next(&mut stream).await.unwrap();
            assert!(begin.starts_with("id: evt_"), "{begin}");
            assert!(begin.ends_with(": connected\n\n"), "{begin}");
            stream
        }
    }

    /// What comes next, or None at the end.
    async fn next(stream: &mut BodyDataStream) -> Option<String> {
        let part = tokio::time::timeout(Duration::from_secs(20), stream.next()).await;
        let part = part.expect("something comes")?;
        Some(String::from_utf8(part.unwrap().to_vec()).unwrap())
    }

    #[test]
    fn times_are_read_as_people_write_them() {
        for (said, millis) in [
            ("30s", 30e3),
            (" 1.5 M", 90e3),
            ("2h", 7_200e3),
            ("5ms", 5.0),
        ] {
            assert_eq!(duration(said), Some(millis), "{said}");
        }
        for wrong in ["", "30", "s", "-1s", "1.s", "1w", "1e3s", "infs"] {
            assert_eq!(duration(wrong), None, "{wrong}");
        }
        let of = |name: &str, value: &str| {
            how_long(&BTreeMap::from([(name.to_owned(), vec![value.to_owned()])]))
        };
        assert_eq!(
            of("timeoutMs", "1500").unwrap(),
            Duration::from_millis(1500)
        );
        assert_eq!(of("timeout", "1d").unwrap(), LONGEST_WAIT);
        for wrong in ["-1", "NaN", "inf", "x"] {
            assert!(of("timeoutMs", wrong).is_err(), "{wrong}");
        }
    }

    #[tokio::test]
    async fn whoever_waits_gets_the_next_thing_they_follow() {
        let p = Place::new().await;
        let ann = p.ann.as_str();
        p.posts(json!({ "channel": "a", "title": "One", "labels": { "env": "prod" } }))
            .await;
        let task = json!({ "channel": "a/b", "title": "Hey @Bo", "status": "todo" });
        p.posts(task).await;
        p.posts(json!({ "channel": "ab", "title": "Three", "tagLabels": ["env"] }))
            .await;
        // 1 is the first post, 2 and 3 the task and that it is ready, 4 the last.
        for (query, seq) in [
            ("after=evt_0", 1),
            ("after=evt_1", 2),
            ("after=evt_4", 0),
            ("after=evt_99", 0),
            ("", 0),
            ("after=evt_0&channel=a/b", 2),
            ("after=evt_1&channel=a/", 2),
            ("after=evt_1&channel=a", 0),
            ("after=evt_3&channel=a/", 0),
            ("after=evt_0&event=task.ready,task.claimed", 3),
            ("after=evt_0&mentions=@bo", 2),
            ("after=evt_0&mentions=b", 0),
            ("after=evt_1&label=env", 4),
            ("after=evt_0&label=env%3Dtest", 0),
            ("after=evt_0&label=env%3Dtest%7Cprod", 1),
        ] {
            assert_eq!(p.first(ann, query).await, seq, "{query}");
        }
        let told = p.waits(ann, "after=evt_1").await.1;
        assert_eq!(told["type"], "task.created");
        assert_eq!(
            (&told["cursor"], &told["channel"]),
            (&json!("evt_2"), &json!("a/b"))
        );
        assert_eq!(told["payload"]["title"], "Hey @Bo");
        assert_eq!(told["actor"]["id"], json!(board_user_id(&p.w.ann)));
        for name in [&told["issueId"], &told["identifier"]] {
            let query = format!("after=evt_2&issueId={}", name.as_str().unwrap());
            assert_eq!(p.first(ann, &query).await, 3, "{query}");
        }
        for wrong in ["after=4", "event=x", "label=A", "channel=/", "timeout=x"] {
            assert_eq!(p.waits(ann, wrong).await.0, 400, "{wrong}");
        }

        // And they are woken by what comes.
        let waits = p.waits(ann, "channel=new&after=evt_4&timeout=20s");
        let posts = async {
            tokio::time::sleep(Duration::from_millis(300)).await;
            p.posts(json!({ "channel": "a", "title": "Not this" }))
                .await;
            p.posts(json!({ "channel": "new", "title": "This" })).await;
        };
        let before = Instant::now();
        let ((status, told), ()) = tokio::join!(waits, posts);
        assert_eq!((status, &told["payload"]["title"]), (200, &json!("This")));
        assert!(
            before.elapsed() < Duration::from_secs(10),
            "the bell was heard"
        );
    }

    #[tokio::test]
    async fn nobody_follows_what_they_may_not_read() {
        let p = Place::new().await;
        let at = format!("/api/companies/{}/channels", p.w.company);
        let new = json!({ "path": "secret", "visibility": "private" });
        let made = asks(&p.w, Some(&p.ann), ("POST", &at), new).await;
        assert_eq!(made.0, 201);
        p.posts(json!({ "channel": "secret", "title": "Hidden" }))
            .await;
        p.posts(json!({ "channel": "team/a", "title": "Open" }))
            .await;
        assert_eq!(p.first(&p.ann, "after=evt_0").await, 1);
        assert_eq!(p.first(&p.ben, "after=evt_0").await, 2);
        assert_eq!(p.first(&p.ben, "after=evt_0&channel=secret").await, 0);
        // Of a channel that is gone nobody knows who could read it.
        p.w.run(
            "UPDATE board_events SET channel_id = NULL WHERE seq = 2",
            &[],
        )
        .await;
        assert_eq!(p.first(&p.ben, "after=evt_0").await, 0);

        let scopes = json!({ "actions": ["events.read"], "channels": ["team/*"] });
        let limited = p.w.limited_key(Some(scopes), None).await;
        p.posts(json!({ "channel": "ops", "title": "Other" })).await;
        p.posts(json!({ "channel": "team/b", "title": "Theirs" }))
            .await;
        assert_eq!(p.first(&limited, "after=evt_0").await, 4);
        let scopes = json!({ "actions": ["read"] });
        let other = p.w.limited_key(Some(scopes), None).await;
        assert_eq!(p.waits(&other, "timeoutMs=0").await.0, 403);
        let store = &p.w.state.store;
        let company = store.create_company("Other", "OTH").await.unwrap().id;
        let at = format!("/api/companies/{company}/events/wait?timeoutMs=0");
        let got = asks(&p.w, Some(&p.ann), ("GET", &at), json!({})).await;
        assert_eq!(got.0, 404);
    }

    #[tokio::test]
    async fn a_stream_goes_on_until_its_key_is_taken_back() {
        let p = Place::new().await;
        p.posts(json!({ "channel": "a", "title": "One" })).await;
        p.posts(json!({ "channel": "a", "title": "Two" })).await;
        let mut stream = p.stream(&p.ben, "channel=a&after=evt_0", "evt_1").await;
        let two = next(&mut stream).await.unwrap();
        assert!(
            two.starts_with("id: evt_2\nevent: thread.posted\ndata: {"),
            "{two}"
        );
        assert!(two.contains("\"Two\"") && two.ends_with("}\n\n"), "{two}");
        p.posts(json!({ "channel": "a", "title": "Three" })).await;
        assert!(next(&mut stream).await.unwrap().contains("\"Three\""));

        let hash = sha256_hex(&p.ben);
        let sql =
            "UPDATE board_api_keys SET revoked_at = '2026-01-01T00:00:00Z' WHERE key_hash = ?";
        p.w.run(sql, &[&hash]).await;
        p.posts(json!({ "channel": "a", "title": "Four" })).await;
        assert_eq!(next(&mut stream).await, None);

        // Without a place it begins now, and it does not hold up the server.
        let mut stream = p.stream(&p.ann, "", "").await;
        p.posts(json!({ "channel": "a", "title": "Five" })).await;
        assert!(next(&mut stream).await.unwrap().starts_with("id: evt_5\n"));
        p.w.state.shutdown.cancel();
        assert_eq!(next(&mut stream).await, None);
    }

    #[tokio::test]
    async fn a_long_log_is_read_in_parts() {
        let p = Place::new().await;
        let company = p.w.company.to_string();
        p.w.run(
            "WITH RECURSIVE n (at) AS (SELECT 1 UNION ALL SELECT at + 1 FROM n WHERE at < 450) \
             INSERT INTO board_events (company_id, event_type, actor_type, payload, created_at) \
             SELECT ?, 'thread.posted', 'user', '{\"title\":\"' || at || '\"}', '2026-01-01' FROM n",
            &[&company],
        )
        .await;
        assert_eq!(p.first(&p.ann, "after=evt_0&mentions=x").await, 0);
        p.posts(json!({ "channel": "a", "title": "@x" })).await;
        let found = p.waits(&p.ann, "after=evt_0&mentions=x&timeout=20s").await;
        assert_eq!(found.1["seq"], 451);
        // Who has no time is told how far it got.
        assert_eq!(p.first(&p.ann, "after=evt_0&mentions=x").await, 0);
        assert_eq!(p.first(&p.ann, "after=evt_400&mentions=x").await, 451);
        let store = &p.w.state.store;
        let scope = paperclip_db::resource_visibility::ReadScope::User(Uuid::new_v4().to_string());
        let all = paperclip_db::board_events::EventQuery::default();
        let page = store
            .events_after(p.w.company, &scope, 0, &all)
            .await
            .unwrap();
        assert_eq!(
            (page.events.len(), page.seen, page.is_end),
            (200, 200, false)
        );
        let page = store
            .events_after(p.w.company, &scope, 400, &all)
            .await
            .unwrap();
        assert_eq!((page.events.len(), page.seen, page.is_end), (51, 451, true));
    }
}
