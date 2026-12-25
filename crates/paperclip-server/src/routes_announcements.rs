//! The card with news on the board (P28; TS `routes/announcements.ts`).
//! Plan: `docs/plans/parity/p28-announcements.md`.

use axum::Json;
use axum::extract::{Path, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::middleware::map_response;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::AppState;
use crate::auth::Actor;
use crate::error::ApiError;
use crate::routes_issues::board_user_id;
use crate::services::announcement_feed::{Asset, is_id};

/// Of an animation: it may have styles in it, and do nothing.
const STILL: &str = "sandbox; default-src 'none'; style-src 'unsafe-inline'; \
                     form-action 'none'; base-uri 'none'";

pub fn routes() -> axum::Router<AppState> {
    axum::Router::new()
        .route("/api/announcements/current", get(current))
        .route("/api/announcements/{id}/image", get(image))
        .route("/api/announcements/{id}/animation", get(animation))
        .route("/api/announcements/{id}/dismiss", post(dismiss))
        .route_layer(map_response(unkept))
}

/// Nothing of it is kept on the way, refusals included.
async fn unkept(mut answer: Response) -> Response {
    let value = HeaderValue::from_static("private, no-store");
    answer.headers_mut().insert(header::CACHE_CONTROL, value);
    answer
}

fn known_id(id: &str) -> Result<&str, ApiError> {
    let wrong = || ApiError::bad_request("Invalid announcement ID");
    is_id(id).then_some(id).ok_or_else(wrong)
}

async fn current(State(state): State<AppState>, actor: Actor) -> Result<Json<Value>, ApiError> {
    actor.require_board()?;
    let mut shown = state.announcements.current().await;
    if let Some(card) = &shown {
        state.store.note_announcement(&card.id).await?;
        let user = board_user_id(&actor);
        if state.store.closed_announcement(&user, &card.id).await? {
            shown = None;
        }
    }
    Ok(Json(json!(shown)))
}

fn sent(asset: Option<Asset>, what: &str) -> Result<Response, ApiError> {
    let none = || ApiError::not_found(format!("Announcement {what} unavailable"));
    let asset = asset.ok_or_else(none)?;
    let headers = [
        (header::CONTENT_TYPE, asset.kind),
        (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
    ];
    Ok((headers, asset.bytes).into_response())
}

async fn image(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
) -> Result<Response, ApiError> {
    actor.require_board()?;
    sent(state.announcements.image(known_id(&id)?).await, "image")
}

async fn animation(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
) -> Result<Response, ApiError> {
    actor.require_board()?;
    let asset = state.announcements.animation(known_id(&id)?).await;
    let mut answer = sent(asset, "animation")?;
    for (name, value) in [
        (header::CONTENT_TYPE, "text/html; charset=utf-8"),
        (header::CONTENT_SECURITY_POLICY, STILL),
        (header::REFERRER_POLICY, "no-referrer"),
    ] {
        let value = HeaderValue::from_static(value);
        answer.headers_mut().insert(name, value);
    }
    Ok(answer)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Dismissal {
    company_id: Uuid,
}

/// What somebody closed for themselves. So a viewer may too: the company only
/// says where it is noted.
async fn dismiss(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Result<StatusCode, ApiError> {
    actor.require_board()?;
    let id = known_id(&id)?;
    let body = serde_json::from_value(body);
    let Dismissal { company_id } =
        body.map_err(|_| ApiError::validation("companyId is required, and nothing else"))?;
    if !actor.can_access_company(company_id) {
        return Err(ApiError::not_found("Company not found"));
    }
    state.store.get_company(company_id).await?;
    let user = board_user_id(&actor);
    let closed = state.store.close_announcement(&user, id, company_id);
    match closed.await? {
        true => Ok(StatusCode::NO_CONTENT),
        false => Err(ApiError::not_found("Announcement not found")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::routes_assets::tests::{asked, told};
    use crate::routes_summary_slots::tests::{World, status_of};
    use crate::services::announcement_feed::tests::Shelf;

    impl World {
        async fn news(&self, by: &Actor) -> Value {
            let answer = current(State(self.state.clone()), by.clone()).await;
            answer.unwrap().0
        }

        async fn closes_news(&self, by: &Actor, id: &str, company: Uuid) -> Result<(), ApiError> {
            let body = Json(json!({ "companyId": company }));
            let state = State(self.state.clone());
            let done = dismiss(state, by.clone(), Path(id.to_owned()), body).await;
            done.map(|status| assert_eq!(status, 204))
        }
    }

    #[tokio::test]
    async fn each_person_closes_a_card_for_themselves() {
        let mut w = World::new().await;
        let shelf = Shelf::default();
        shelf.announce("teams");
        w.state.announcements = shelf.feed().into();
        let missing = w.closes_news(&w.ann, "teams", w.company).await;
        assert_eq!(status_of(missing), 404);
        assert_eq!(w.news(&w.ann).await["id"], "teams");
        let other = w.closes_news(&w.ann, "teams", Uuid::new_v4()).await;
        assert_eq!(status_of(other), 404);
        for _ in 0..2 {
            let closed = w.closes_news(&w.viewer(), "teams", w.company).await;
            assert!(closed.is_ok());
        }
        assert_eq!(w.news(&w.ben).await, Value::Null);
        assert_eq!(w.news(&w.ann).await["id"], "teams");
        let noted: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM activity_log WHERE action = 'announcement.dismissed' \
             AND entity_id = 'teams'",
        )
        .fetch_one(w.state.store.pool())
        .await
        .unwrap();
        assert_eq!(noted, 1);
    }

    #[tokio::test]
    async fn an_animation_can_do_nothing_where_it_is_shown() {
        let mut w = World::new().await;
        let shelf = Shelf::default();
        shelf.announce("teams");
        w.state.announcements = shelf.feed().into();
        let at = |id: &str| Path(id.to_owned());
        let state = || State(w.state.clone());
        let shown = animation(state(), w.ann.clone(), at("teams")).await;
        let (_, headers, body) = told(shown.unwrap()).await;
        assert!(body.starts_with(b"<!doctype html>"));
        let policy = headers["content-security-policy"].to_str().unwrap();
        assert!(
            policy.starts_with("sandbox; default-src 'none'"),
            "{policy}"
        );
        assert_eq!(headers["content-type"], "text/html; charset=utf-8");
        let shown = image(state(), w.ann.clone(), at("teams")).await;
        let (_, headers, body) = told(shown.unwrap()).await;
        assert_eq!(body, b"picture");
        assert_eq!(headers["content-type"], "image/png");
        assert_eq!(headers["x-content-type-options"], "nosniff");

        let agent = w.agent_in(None);
        for (by, id, status) in [
            (&w.ann, "other", 404),
            (&w.ann, "Teams", 400),
            (&agent, "teams", 403),
            (&Actor::None, "teams", 401),
        ] {
            let shown = image(state(), by.clone(), at(id)).await;
            assert_eq!(status_of(shown), status, "{id}");
            let shown = animation(state(), by.clone(), at(id)).await;
            assert_eq!(status_of(shown), status, "{id}");
        }
        assert_eq!(status_of(current(state(), agent).await), 403);
    }

    #[tokio::test]
    async fn nothing_of_it_is_kept_on_the_way() {
        let mut w = World::new().await;
        let shelf = Shelf::default();
        shelf.announce("teams");
        w.state.announcements = shelf.feed().into();
        for (path, status) in [("current", 200), ("teams/image", 200), ("other/image", 404)] {
            let app = routes().with_state(w.state.clone());
            let path = format!("/api/announcements/{path}");
            let answer = asked(app, "GET", &path, Vec::new()).await;
            assert_eq!(answer.status(), status, "{path}");
            assert_eq!(answer.headers()["cache-control"], "private, no-store");
        }
    }
}
