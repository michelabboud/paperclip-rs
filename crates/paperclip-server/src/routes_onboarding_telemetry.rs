//! What the first steps of a new person tell (P113; TS
//! `routes/onboarding-telemetry.ts`, `packages/shared/src/onboarding-telemetry.ts`).
//!
//! The original hands these events to PostHog in Paperclip Cloud only. This
//! server hands them to nobody and says so in a header, by which the browser
//! knows that it has to tell them itself. Plan:
//! `docs/plans/parity/p113-onboarding-events.md`.

use std::collections::HashMap;
use std::sync::{LazyLock, Mutex, PoisonError};
use std::time::{Duration, Instant};

use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use serde_json::{Value, json};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;
use uuid::Uuid;

use crate::AppState;
use crate::auth::Actor;
use crate::error::ApiError;
use crate::routes_issues::board_user_id;

const DELIVERED: &str = "x-paperclip-telemetry-delivered";
const WINDOW: Duration = Duration::from_secs(60);
/// Of one person in one window.
const MOST_EVENTS: u32 = 120;
const MOST_PEOPLE: usize = 2_000;
const LONGEST_SLUG: usize = 48;
const MOST_SAVED_KEYS: f64 = 1_000.0;

static TOLD: LazyLock<Mutex<Told>> = LazyLock::new(Mutex::default);

pub fn routes() -> axum::Router<AppState> {
    axum::Router::new().route("/api/onboarding/telemetry", post(tell))
}

/// Since when each person told how much.
#[derive(Default)]
struct Told(HashMap<String, (Instant, u32)>);

impl Told {
    fn has_room_for(&mut self, who: &str, now: Instant) -> bool {
        let is_past = |since: Instant| now.duration_since(since) >= WINDOW;
        if let Some((since, count)) = self.0.get_mut(who)
            && !is_past(*since)
        {
            let has_room = *count < MOST_EVENTS;
            *count += u32::from(has_room);
            return has_room;
        }
        if self.0.len() >= MOST_PEOPLE {
            self.0.retain(|_, (since, _)| !is_past(*since));
        }
        if self.0.len() >= MOST_PEOPLE {
            let oldest = self.0.iter().min_by_key(|(_, (since, _))| *since);
            if let Some(oldest) = oldest.map(|(who, _)| who.clone()) {
                self.0.remove(&oldest);
            }
        }
        self.0.insert(who.to_owned(), (now, 1));
        true
    }
}

/// What a field of an event may hold. Never free text, so that no secret and
/// nothing about a person gets in.
#[derive(Clone, Copy)]
enum Kind {
    Flag,
    Count,
    Slug,
    Id,
    Time,
    OneOf(&'static [&'static str]),
}

use Kind::{Count, Flag, Id, OneOf, Slug, Time};

impl Kind {
    fn takes(self, value: &Value) -> bool {
        let text = value.as_str();
        match self {
            Flag => value.is_boolean(),
            Count => value.as_f64().is_some_and(|count| {
                count.fract() == 0.0 && (0.0..=MOST_SAVED_KEYS).contains(&count)
            }),
            Slug => text.is_some_and(|text| {
                let is_plain = |b: u8| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'_' | b'-');
                (1..=LONGEST_SLUG).contains(&text.len()) && text.bytes().all(is_plain)
            }),
            // Without the shorter and longer ways to write one.
            Id => text.is_some_and(|text| text.len() == 36 && Uuid::parse_str(text).is_ok()),
            Time => text.is_some_and(|text| OffsetDateTime::parse(text, &Rfc3339).is_ok()),
            OneOf(all) => text.is_some_and(|text| all.contains(&text)),
        }
    }
}

const STEP: Kind = OneOf(&[
    "name_org",
    "create_agent",
    "connect_model",
    "review",
    "launch",
]);
const OUTCOME: Kind = OneOf(&[
    "subscription",
    "api_key",
    "cloud_trial",
    "succeeded",
    "failed",
]);
const FAILURE: Kind = OneOf(&[
    "company_create_failed",
    "api_key_save_failed",
    "api_key_rejected",
    "subscription_login_failed",
    "environment_test_failed",
    "agent_create_failed",
    "cloud_trial_failed",
    "launch_failed",
    "greeting_failed",
]);
const CREDENTIAL: Kind = OneOf(&["subscription", "api_key"]);

/// A field, what it holds and whether it has to be there.
type Field = (&'static str, Kind, bool);

/// Of every event.
const COMMON: &[Field] = &[("companyId", Id, false), ("occurredAt", Time, false)];

fn fields_of(event: &str) -> Option<&'static [Field]> {
    Some(match event {
        "onboarding_workspace_loaded" => &[
            ("hasCompany", Flag, true),
            ("hasAgent", Flag, true),
            ("willAutoOpen", Flag, true),
            (
                "skipReason",
                OneOf(&[
                    "has_agent",
                    "not_home_route",
                    "already_offered",
                    "no_company",
                ]),
                false,
            ),
            ("isMobile", Flag, false),
        ],
        "onboarding_opened" => &[
            ("step", STEP, false),
            (
                "source",
                OneOf(&["auto_open", "route", "manual", "resume_draft"]),
                false,
            ),
            ("isMobile", Flag, false),
            ("resumedDraft", Flag, false),
            ("hasExistingCompany", Flag, false),
        ],
        "onboarding_step_viewed" => &[
            ("step", STEP, true),
            ("cloudTrialAvailable", Flag, false),
            ("mobileHandoffShown", Flag, false),
            ("savedKeysCount", Count, false),
            ("hasExistingSubscription", Flag, false),
        ],
        "onboarding_step_submitted" => &[
            ("step", STEP, true),
            ("via", OneOf(&["button", "enter"]), false),
        ],
        "onboarding_step_completed" => &[
            ("step", STEP, true),
            ("outcome", OUTCOME, false),
            ("provider", Slug, false),
            ("adapterType", Slug, false),
            ("role", Slug, false),
        ],
        "onboarding_step_failed" => &[
            ("step", STEP, true),
            ("reason", FAILURE, true),
            ("provider", Slug, false),
            ("adapterType", Slug, false),
            ("method", CREDENTIAL, false),
        ],
        "onboarding_step_navigated" => &[
            ("fromStep", STEP, true),
            ("toStep", STEP, true),
            ("direction", OneOf(&["back", "jump"]), true),
            ("via", OneOf(&["back_button", "step_indicator"]), true),
        ],
        "onboarding_dismissed" => &[
            ("step", STEP, false),
            ("connectPhase", Slug, false),
            ("hadError", Flag, false),
            (
                "method",
                OneOf(&["close_button", "escape", "backdrop", "unmount"]),
                false,
            ),
        ],
        "onboarding_mobile_handoff_action" => &[(
            "action",
            OneOf(&[
                "shown",
                "expanded",
                "copy_link",
                "copy_link_manual",
                "dismissed",
            ]),
            true,
        )],
        "onboarding_trial_cta_clicked" => &[("surface", OneOf(&["onboarding_wizard"]), false)],
        "onboarding_model_source_selected" => &[
            ("adapterType", Slug, true),
            ("provider", Slug, false),
            ("credentialMode", CREDENTIAL, true),
        ],
        "onboarding_credential_mode_switched" => &[
            ("fromMode", CREDENTIAL, true),
            ("toMode", CREDENTIAL, true),
            ("adapterType", Slug, false),
        ],
        "onboarding_oauth_progress" => &[
            (
                "stage",
                OneOf(&[
                    "started",
                    "auth_link_opened",
                    "code_submitted",
                    "connected",
                    "retried",
                    "abandoned",
                ]),
                true,
            ),
            ("provider", Slug, false),
            ("adapterType", Slug, false),
            ("phase", Slug, false),
        ],
        "onboarding_api_key_submitted" => &[
            ("provider", Slug, false),
            ("adapterType", Slug, false),
            ("usedSavedKey", Flag, true),
        ],
        "onboarding_advanced_toggled" => &[("adapterType", Slug, false), ("open", Flag, true)],
        "onboarding_launch_clicked" => &[
            ("adapterType", Slug, false),
            ("provider", Slug, false),
            ("outcome", OUTCOME, false),
        ],
        "agent_chat_message_sent" => &[
            ("surface", OneOf(&["onboarding_chat", "agent_chat"]), true),
            ("chatId", Id, false),
            ("messageId", Id, false),
        ],
        _ => return None,
    })
}

/// The company that a proper event is about, if it names one.
fn company_in(body: &Value) -> Result<Option<Uuid>, ApiError> {
    let wrong = || ApiError::bad_request("Validation error");
    let told = body.as_object().ok_or_else(wrong)?;
    let event = told.get("event").and_then(Value::as_str);
    let own = event.and_then(fields_of).ok_or_else(wrong)?;
    let fields = || COMMON.iter().chain(own);
    let is_known = |name: &str| name == "event" || fields().any(|field| field.0 == name);
    let is_proper = fields().all(|(name, kind, is_needed)| match told.get(*name) {
        Some(value) => kind.takes(value),
        None => !is_needed,
    });
    if !is_proper || !told.keys().all(|name| is_known(name)) {
        return Err(wrong());
    }
    let company = told.get("companyId").and_then(Value::as_str);
    Ok(company.and_then(|id| Uuid::parse_str(id).ok()))
}

async fn tell(actor: Actor, Json(body): Json<Value>) -> Result<Response, ApiError> {
    actor.require_board()?;
    if let Some(company) = company_in(&body)? {
        actor.require_company(company)?;
    }
    let has_room = {
        let mut told = TOLD.lock().unwrap_or_else(PoisonError::into_inner);
        told.has_room_for(&board_user_id(&actor), Instant::now())
    };
    if !has_room {
        let why = json!({ "error": "Too many onboarding telemetry events" });
        return Ok((StatusCode::TOO_MANY_REQUESTS, Json(why)).into_response());
    }
    Ok((StatusCode::NO_CONTENT, [(DELIVERED, "0")]).into_response())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::routes_summary_slots::tests::World;

    async fn status_for(actor: &Actor, body: Value) -> StatusCode {
        match tell(actor.clone(), Json(body)).await {
            Ok(answer) => answer.status(),
            Err(err) => err.into_response().status(),
        }
    }

    #[tokio::test]
    async fn an_event_is_taken_and_said_to_go_nowhere() {
        let w = World::new().await;
        let body = json!({
            "event": "onboarding_step_completed", "companyId": w.company,
            "occurredAt": "2026-12-08T11:59:59.500+02:00", "step": "connect_model",
            "outcome": "subscription", "provider": "anthropic", "adapterType": "claude_local",
        });
        let answer = tell(w.ann.clone(), Json(body)).await.unwrap();
        assert_eq!(answer.status(), StatusCode::NO_CONTENT);
        assert_eq!(answer.headers()[DELIVERED], "0");
        let before_a_company = json!({ "event": "onboarding_opened", "step": "name_org" });
        let status = status_for(&w.ann, before_a_company).await;
        assert_eq!(status, StatusCode::NO_CONTENT);
    }

    #[tokio::test]
    async fn only_people_tell_and_only_of_their_companies() {
        let w = World::new().await;
        let opened = json!({ "event": "onboarding_opened" });
        let agent = w.agent_in(None);
        let status = status_for(&agent, opened.clone()).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let status = status_for(&Actor::None, opened).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        let elsewhere = json!({ "event": "onboarding_opened", "companyId": Uuid::now_v7() });
        let status = status_for(&w.ben, elsewhere).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[test]
    fn nothing_but_the_known_fields_gets_in() {
        let failed = |provider: &str| {
            json!({
                "event": "onboarding_step_failed", "step": "connect_model",
                "reason": "api_key_save_failed", "provider": provider,
            })
        };
        assert!(company_in(&failed("anthropic")).is_ok());
        let viewed = |count: Value| json!({ "event": "onboarding_step_viewed", "step": "launch", "savedKeysCount": count });
        assert!(company_in(&viewed(json!(1000))).is_ok());
        let wrong = [
            json!([]),
            json!({}),
            json!({ "event": "arbitrary_event" }),
            json!({ "event": "onboarding_step_viewed" }),
            json!({ "event": "onboarding_opened", "email": "a@x.test" }),
            json!({ "event": "onboarding_opened", "step": null }),
            json!({ "event": "onboarding_opened", "occurredAt": "yesterday" }),
            json!({ "event": "onboarding_opened", "companyId": "acme" }),
            failed("a key with spaces"),
            failed(&"a".repeat(LONGEST_SLUG + 1)),
            failed(""),
            viewed(json!(1001)),
            viewed(json!(-1)),
            viewed(json!(1.5)),
        ];
        for body in wrong {
            assert!(company_in(&body).is_err(), "{body}");
        }
    }

    #[test]
    fn one_person_tells_only_so_much_in_a_minute() {
        let mut told = Told::default();
        let start = Instant::now();
        for _ in 0..MOST_EVENTS {
            assert!(told.has_room_for("ann", start));
        }
        assert!(!told.has_room_for("ann", start));
        assert!(told.has_room_for("ben", start));
        assert!(told.has_room_for("ann", start + WINDOW));
        for i in 0..MOST_PEOPLE {
            assert!(told.has_room_for(&format!("person {i}"), start + WINDOW));
        }
        assert_eq!(told.0.len(), MOST_PEOPLE);
    }
}
