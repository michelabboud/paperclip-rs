//! The counts in the sidebar (P05; TS `routes/sidebar-badges.ts`). Plan:
//! `docs/plans/parity/p05-p06-sidebar-counts-live-runs.md`.

use std::collections::{HashMap, HashSet};

use axum::Json;
use axum::extract::{Path, State};
use axum::routing::get;
use paperclip_db::InboxDismissalRow;
use serde_json::{Value, json};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;
use uuid::Uuid;

use crate::AppState;
use crate::auth::Actor;
use crate::error::ApiError;
use crate::routes_attention::sees_joins;
use crate::routes_inbox_mine::unread_ids;
use crate::routes_issues::board_user_id;
use crate::services::authorization::require_read_scope;

/// More are not read at once.
const MOST_JOINS: i64 = 10_000;

pub fn routes() -> axum::Router<AppState> {
    axum::Router::new().route("/api/companies/{cid}/sidebar-badges", get(badges))
}

fn moment(text: &str) -> Option<OffsetDateTime> {
    OffsetDateTime::parse(text, &Rfc3339).ok()
}

/// Until when what a person put away stays away, by its key.
struct PutAway(HashMap<String, OffsetDateTime>);

impl PutAway {
    fn from(rows: Vec<InboxDismissalRow>, now: OffsetDateTime) -> Self {
        let until = |row: &InboxDismissalRow| {
            if row.kind == "snooze" {
                // Until then it stays away, whatever happens to it.
                let end = row.snoozed_until.as_deref().and_then(moment);
                return end
                    .filter(|end| *end > now)
                    .map(|_| OffsetDateTime::new_utc(time::Date::MAX, time::Time::MIDNIGHT));
            }
            moment(&row.dismissed_at)
        };
        let kept = rows
            .into_iter()
            .filter_map(|row| Some((until(&row)?, row.item_key)));
        Self(kept.map(|(until, key)| (key, until)).collect())
    }

    /// How many are left of these, each with when something last happened.
    fn left(&self, kind: &str, items: &[(String, String)]) -> usize {
        let is_left = |(id, at): &&(String, String)| {
            let until = self.0.get(&format!("{kind}:{id}"));
            until.is_none_or(|until| moment(at).is_some_and(|at| *until < at))
        };
        items.iter().filter(is_left).count()
    }
}

/// Who asked several times to join counts once.
fn who_asks(request: &Value) -> Option<String> {
    let said = |key: &str| {
        let text = request[key].as_str()?.trim();
        (!text.is_empty()).then(|| text.to_owned())
    };
    if request["requestType"] != "human" {
        return None;
    }
    let person = said("requestingUserId").map(|person| format!("user:{person}"));
    person.or_else(|| {
        Some(format!(
            "email:{}",
            said("requestEmailSnapshot")?.to_lowercase()
        ))
    })
}

async fn joins(state: &AppState, company: Uuid) -> Result<Vec<(String, String)>, ApiError> {
    let store = &state.store;
    let rows = store.list_join_requests(company, Some("pending_approval"), None, MOST_JOINS, 0);
    let mut seen = HashSet::new();
    let mut found = Vec::new();
    for row in rows.await? {
        if who_asks(&row).is_none_or(|who| seen.insert(who)) {
            let said = |key: &str| row[key].as_str().unwrap_or_default().to_owned();
            found.push((said("id"), said("updatedAt")));
        }
    }
    Ok(found)
}

async fn badges(
    State(state): State<AppState>,
    actor: Actor,
    Path(company): Path<String>,
) -> Result<Json<Value>, ApiError> {
    if matches!(actor, Actor::None) {
        return Err(ApiError::unauthorized("authentication required"));
    }
    let company = Uuid::parse_str(&company).map_err(|_| ApiError::resource_not_found())?;
    actor.require_company(company)?;
    let store = &state.store;
    let scope = require_read_scope(&actor)?;
    // An agent counts the runs for its person, but neither what they put
    // away nor their tasks are its own.
    let (person, unread, put_away) = match &actor {
        Actor::Agent {
            responsible_user_id,
            ..
        } => (responsible_user_id.clone(), Vec::new(), Vec::new()),
        _ => {
            let person = board_user_id(&actor);
            let unread = unread_ids(&state, &actor, company, &person).await?;
            let put_away = store.list_inbox_dismissals(company, &person).await?;
            (person, unread, put_away)
        }
    };
    let put_away = PutAway::from(put_away, paperclip_domain::now());
    let approvals = store.open_approvals(company, &scope).await?;
    let runs = store.last_runs_failed(company, &person, &scope).await?;
    let joins = if sees_joins(&state, &actor, company).await? {
        joins(&state, company).await?
    } else {
        Vec::new()
    };
    let approvals = put_away.left("approval", &approvals);
    let runs = put_away.left("run", &runs);
    let joins = put_away.left("join", &joins);
    Ok(Json(json!({
        "inbox": approvals + runs + joins + unread.len(),
        "approvals": approvals,
        "failedRuns": runs,
        "joinRequests": joins,
        "unreadIssueIds": unread,
    })))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::routes_summary_slots::tests::{World, status_of};
    use time::Duration;

    impl World {
        async fn counts(&self, by: &Actor) -> Value {
            let state = State(self.state.clone());
            let shown = badges(state, by.clone(), Path(self.company.to_string())).await;
            shown.unwrap().0
        }

        async fn dismisses(&self, by: &Actor, key: &str, until: Option<OffsetDateTime>) {
            let store = &self.state.store;
            store
                .set_inbox_dismissal(self.company, &board_user_id(by), key, until, None)
                .await
                .unwrap();
        }
    }

    fn of(counts: &Value) -> [i64; 5] {
        let number = |key: &str| counts[key].as_i64().unwrap();
        let unread = counts["unreadIssueIds"].as_array().unwrap().len();
        [
            number("inbox"),
            number("approvals"),
            number("failedRuns"),
            number("joinRequests"),
            unread as i64,
        ]
    }

    #[tokio::test]
    async fn what_waits_is_counted_until_it_is_put_away() {
        let w = World::new().await;
        let (ann, ben) = (board_user_id(&w.ann), board_user_id(&w.ben));
        let open = w.task("Open", "todo", &w.ann, false).await;
        let own = w.task("Own", "todo", &w.ann, true).await;
        assert_eq!(of(&w.counts(&w.ann).await), [0; 5]);

        let approval = w.approval(Some(open)).await;
        w.approval(Some(own)).await;
        // Only the last run of an agent counts, and for its person.
        let older = w.failed_run(w.writer, Some(open)).await;
        let run = w.failed_run(w.writer, Some(own)).await;
        w.run("UPDATE heartbeat_runs SET responsible_user_id = ?", &[&ann])
            .await;
        w.run(
            "UPDATE heartbeat_runs SET created_at = '2025-12-31T00:00:00.000Z' WHERE id = ?",
            &[&older],
        )
        .await;
        // Ben wrote on it, so ann has something to read.
        let at = "2030-01-01T00:00:00.000Z";
        w.run(
            "INSERT INTO issue_comments (id, company_id, issue_id, author_user_id, body, \
             created_at, updated_at) VALUES (?, ?, ?, ?, 'Look', ?, ?)",
            &[
                &Uuid::now_v7().to_string(),
                &w.company.to_string(),
                &open.to_string(),
                &ben,
                at,
                at,
            ],
        )
        .await;
        let shown = w.counts(&w.ann).await;
        assert_eq!(of(&shown), [4, 2, 1, 0, 1]);
        assert_eq!(shown["unreadIssueIds"], json!([open]));
        assert_eq!(of(&w.counts(&w.ben).await), [1, 1, 0, 0, 0]);

        w.dismisses(&w.ann, &format!("approval:{approval}"), None)
            .await;
        let later = paperclip_domain::now() + Duration::days(1);
        w.dismisses(&w.ann, &format!("run:{run}"), Some(later))
            .await;
        assert_eq!(of(&w.counts(&w.ann).await), [2, 1, 0, 0, 1]);
        // It comes back when something happens to it, or when its time is up.
        w.run("UPDATE approvals SET updated_at = ?", &[at]).await;
        w.run(
            "UPDATE inbox_dismissals SET snoozed_until = '2026-01-01T00:00:00.000Z' \
             WHERE kind = 'snooze'",
            &[],
        )
        .await;
        assert_eq!(of(&w.counts(&w.ann).await), [4, 2, 1, 0, 1]);
        assert_eq!(of(&w.counts(&w.ben).await), [1, 1, 0, 0, 0]);

        // Her agent counts her runs that it may read, but not her tasks.
        let agent = Actor::Agent {
            agent_id: w.writer,
            company_id: w.company,
            responsible_user_id: ann,
            run_id: None,
            relayed_human_user_id: None,
        };
        let shown = of(&w.counts(&agent).await);
        assert_eq!((shown[3], shown[4]), (0, 0));
        w.run("UPDATE agents SET status = 'terminated'", &[]).await;
        assert_eq!(w.counts(&w.ann).await["failedRuns"], 0);
        let (state, at) = (State(w.state.clone()), Path(w.company.to_string()));
        assert_eq!(status_of(badges(state, Actor::None, at).await), 401);
    }

    #[tokio::test]
    async fn who_asks_twice_to_join_counts_once() {
        let w = World::new().await;
        let (company, at) = (w.company.to_string(), "2026-12-01T00:00:00.000Z");
        for mail in ["new@example.com", " NEW@example.com", "other@example.com"] {
            // An invite is answered once.
            let invite = Uuid::now_v7().to_string();
            w.run(
                "INSERT INTO invites (id, company_id, invite_type, token_hash, \
                 allowed_join_types, expires_at, created_at, updated_at) \
                 VALUES (?, ?, 'company_join', ?, 'both', ?, ?, ?)",
                &[&invite, &company, &invite, at, at, at],
            )
            .await;
            w.run(
                "INSERT INTO join_requests (id, invite_id, company_id, request_type, status, \
                 request_ip, request_email_snapshot, created_at, updated_at) \
                 VALUES (?, ?, ?, 'human', 'pending_approval', '', ?, ?, ?)",
                &[&Uuid::now_v7().to_string(), &invite, &company, mail, at, at],
            )
            .await;
        }
        assert_eq!(w.counts(&w.ann).await["joinRequests"], 0);
        w.run(
            "UPDATE company_memberships SET membership_role = 'owner' WHERE principal_id = ?",
            &[&board_user_id(&w.ann)],
        )
        .await;
        assert_eq!(of(&w.counts(&w.ann).await), [2, 0, 0, 2, 0]);
        assert_eq!(w.counts(&w.ben).await["joinRequests"], 0);
    }
}
