//! Holds back a run whose account is used up (P77; TS
//! `heartbeat/provider-limit-wait.ts`).

use paperclip_db::Store;
use paperclip_db::used_up::Limit;
use paperclip_domain::{Agent, HeartbeatRun, now};

use super::project_checkout::RunHost;
use super::run_accounts;
use crate::error::ApiError;

/// The run as it ended, when it has to wait. Without knowing better it goes on,
/// as the provider still says so itself.
pub(super) async fn hold(
    store: &Store,
    (agent, run): (&Agent, &HeartbeatRun),
    person: Option<&str>,
    host: Option<&RunHost>,
) -> Option<HeartbeatRun> {
    match held(store, agent, run, person, host).await {
        Ok(held) => held,
        Err(err) => {
            tracing::warn!(run_id = %run.id, %err, "it is not known whether an account is used up");
            None
        }
    }
}

async fn held(
    store: &Store,
    agent: &Agent,
    run: &HeartbeatRun,
    person: Option<&str>,
    host: Option<&RunHost>,
) -> Result<Option<HeartbeatRun>, ApiError> {
    let at = now();
    if !store.could_be_used_up(run.id, at).await? {
        return Ok(None);
    }
    // Without an account it ends for that, a few steps further on.
    let Ok(chosen) = run_accounts::chosen(store, agent, person, host).await else {
        return Ok(None);
    };
    let account = chosen.as_ref().map(|chosen| {
        let (connection, grant) = chosen.ids();
        (grant, connection)
    });
    let grant = account.map(|(grant, _)| grant);
    let Some(limit) = store.used_up_until(run, grant, at).await? else {
        return Ok(None);
    };
    let held = store.hold_run(run, &limit, account, &words(&limit)).await?;
    tracing::info!(run_id = %run.id, until = %limit.until, "a run waits for its account");
    Ok(Some(held))
}

fn words(limit: &Limit) -> String {
    let until = paperclip_db::fmt_time(limit.until);
    match limit.is_told {
        true => format!(
            "The AI account of this agent is used up until {until}, as its provider said. This \
             run did not begin."
        ),
        false => format!(
            "The AI account of this agent is used up, and its provider did not say until when. \
             This run did not begin. It is tried again after {until}."
        ),
    }
}

#[cfg(test)]
mod tests {
    use axum::extract::{Path, State};
    use paperclip_db::ai_connections::AiActor;
    use paperclip_db::fmt_time;
    use paperclip_domain::{HeartbeatRunStatus, IssueStatus};
    use serde_json::{Value, json};
    use time::format_description::well_known::Rfc3339;
    use time::{Duration, OffsetDateTime};
    use uuid::Uuid;

    use super::*;
    use crate::auth::Actor;
    use crate::routes_ai_connections::tests::post;
    use crate::routes_core::save_settings;
    use crate::routes_issues::board_user_id;
    use crate::routes_summary_slots::tests::World;
    use crate::services::agent_accounts::SETTING;
    use crate::services::run_accounts::tests::{
        TALKS, names, own, runs_next, works_for, works_on, world,
    };

    /// The program says so until there is a file with the name `free`.
    fn used_up(words: &str) -> String {
        format!(
            "if [ ! -e \"$(dirname \"$0\")/free\" ]; then\necho '{{\"type\":\"result\",\
             \"subtype\":\"success\",\"is_error\":true,\"result\":\"{words}\"}}'\nexit 1\nfi\n\
             {TALKS}"
        )
    }

    /// A full hour from two to three hours from now, and how Claude says it.
    fn later() -> (OffsetDateTime, String) {
        let at = now() + Duration::hours(3);
        let at = at.replace_time(time::Time::from_hms(at.hour(), 0, 0).unwrap());
        let (hour, half) = match at.hour() {
            0 => (12, "am"),
            hour @ 1..12 => (hour, "am"),
            12 => (12, "pm"),
            hour => (hour - 12, "pm"),
        };
        let words = format!("Claude usage limit reached, resets {hour}{half} (UTC)");
        (at, words)
    }

    struct Row {
        code: Option<String>,
        result: Value,
        context: Value,
        /// When the run after it begins, and why there is one.
        next: Option<(OffsetDateTime, String)>,
    }

    impl World {
        async fn row(&self, run: &HeartbeatRun) -> Row {
            let (code, result, context): (Option<String>, Option<String>, Option<String>) =
                sqlx::query_as(
                    "SELECT error_code, result_json, context_snapshot FROM heartbeat_runs \
                     WHERE id = ?",
                )
                .bind(run.id.to_string())
                .fetch_one(self.state.store.pool())
                .await
                .unwrap();
            let next: Option<(String, String)> = sqlx::query_as(
                "SELECT scheduled_retry_at, scheduled_retry_reason FROM heartbeat_runs \
                 WHERE retry_of_run_id = ? AND status = 'scheduled_retry'",
            )
            .bind(run.id.to_string())
            .fetch_optional(self.state.store.pool())
            .await
            .unwrap();
            let json = |text: Option<String>| {
                text.map_or(Value::Null, |t| serde_json::from_str(&t).unwrap())
            };
            Row {
                code,
                result: json(result),
                context: json(context),
                next: next.map(|(at, why)| (OffsetDateTime::parse(&at, &Rfc3339).unwrap(), why)),
            }
        }

        async fn waits(&self, run: &HeartbeatRun) -> bool {
            let next = self.row(run).await.next;
            next.expect("a run after it").0 > now()
        }

        /// The limit is over, and the time of all that waits has come.
        async fn is_free(&self) {
            let past = fmt_time(now() - Duration::MINUTE);
            self.run(
                "UPDATE heartbeat_runs SET result_json = json_object('retryNotBefore', ?) \
                 WHERE error_code = 'provider_quota'",
                &[&past],
            )
            .await;
            self.is_due().await;
        }

        async fn is_due(&self) {
            let past = fmt_time(now() - Duration::MINUTE);
            self.run(
                "UPDATE heartbeat_runs SET scheduled_retry_at = ? \
                 WHERE status = 'scheduled_retry'",
                &[&past],
            )
            .await;
        }

        async fn key(&self, person: &Actor, name: &str) -> Value {
            let body = json!({
                "provider": "anthropic", "method": "api_key", "name": name,
                "ownership": "personal", "apiKey": name, "allAgents": true,
            });
            let saved = post(&self.state, person.clone(), self.company, body);
            saved.await.unwrap()
        }
    }

    #[tokio::test]
    async fn work_waits_until_the_account_is_free() {
        let (until, words) = later();
        let (w, given) = world("claude_local", &used_up(&words)).await;
        let first = works_for(&w, &w.ann).await;
        assert_eq!(first.status, HeartbeatRunStatus::Failed);
        let heard = w.row(&first).await;
        assert_eq!(heard.code.as_deref(), Some("provider_quota"));
        assert_eq!(heard.result["retryNotBefore"], fmt_time(until));

        std::fs::remove_file(&given).unwrap();
        let free = given.with_file_name("free");
        std::fs::write(&free, "").unwrap();
        let held = works_for(&w, &w.ann).await;
        // Nothing is started for it, and nothing taken.
        assert!(!given.exists());
        assert_eq!(held.status, HeartbeatRunStatus::Cancelled);
        let why = held.error.clone().unwrap();
        assert!(why.contains("as its provider said"), "{why}");
        let row = w.row(&held).await;
        assert_eq!(row.code.as_deref(), Some("provider_limit_wait"));
        let about = &row.result["providerLimitWait"];
        assert_eq!(about["sourceRunId"], first.id.to_string());
        assert_eq!(about["resetReported"], true);
        assert_eq!(about["resetAt"], fmt_time(until));
        assert_eq!(about["grantId"], Value::Null);
        let (at, why) = row.next.unwrap();
        assert_eq!(at, until + Duration::SECOND);
        assert_eq!(why, "ai_connection_pool_wait");
        let task = held.issue_id.unwrap();
        let task = w.state.store.get_issue(task).await.unwrap();
        assert_eq!(task.status, IssueStatus::Todo);

        // Looked at again too early, it waits again.
        let store = &w.state.store;
        w.is_due().await;
        // The one that heard it, and the one that was held.
        assert_eq!(store.begin_due_retries(now()).await.unwrap(), 2);
        for _ in 0..2 {
            let again = runs_next(&w).await;
            let row = w.row(&again).await;
            assert_eq!(row.code.as_deref(), Some("provider_limit_wait"));
            assert_eq!(row.next.unwrap().0, until + Duration::SECOND);
        }
        assert!(!given.exists());
        // It begins when that is over, and is not held again.
        w.is_free().await;
        assert_eq!(store.begin_due_retries(now()).await.unwrap(), 2);
        for _ in 0..2 {
            let run = runs_next(&w).await;
            assert_eq!(run.status, HeartbeatRunStatus::Succeeded, "{:?}", run.error);
        }
    }

    #[tokio::test]
    async fn what_waited_is_heard_whatever_its_task_is_at() {
        let (_, words) = later();
        let (w, given) = world("claude_local", &used_up(&words)).await;
        let store = &w.state.store;
        works_for(&w, &w.ann).await;
        std::fs::write(given.with_file_name("free"), "").unwrap();
        let other = w.task("First", "todo", &w.ann, false).await.to_string();
        for (status, is_blocked) in [("in_review", false), ("backlog", false), ("todo", true)] {
            let task = w.task("Do it", status, &w.ann, false).await;
            if is_blocked {
                let (id, company, text) = (
                    Uuid::now_v7().to_string(),
                    w.company.to_string(),
                    task.to_string(),
                );
                w.run(
                    "INSERT INTO issue_relations (id, company_id, issue_id, related_issue_id, \
                     type, created_at, updated_at) VALUES (?, ?, ?, ?, 'blocks', \
                     '2026-12-25T00:00:00.000Z', '2026-12-25T00:00:00.000Z')",
                    &[&id, &company, &other, &text],
                )
                .await;
            }
            let why = json!({ "wakeReason": "issue_commented" });
            let held = works_on(&w, task, &w.ann, &why).await;
            let row = w.row(&held).await;
            assert_eq!(row.code.as_deref(), Some("provider_limit_wait"), "{status}");
            assert!(row.next.is_some(), "{status}");
        }
        w.is_free().await;
        assert_eq!(store.begin_due_retries(now()).await.unwrap(), 4);
        for _ in 0..4 {
            let run = runs_next(&w).await;
            assert_eq!(run.status, HeartbeatRunStatus::Succeeded, "{:?}", run.error);
        }
        // It still knows what it was woken for.
        let reasons: Vec<String> = sqlx::query_scalar(
            "SELECT json_extract(context_snapshot, '$.wakeReason') FROM heartbeat_runs \
             WHERE scheduled_retry_reason = 'ai_connection_pool_wait'",
        )
        .fetch_all(store.pool())
        .await
        .unwrap();
        assert_eq!(reasons, ["issue_commented"; 3]);
    }

    #[tokio::test]
    async fn who_does_not_want_to_wait_need_not() {
        let (_, words) = later();
        let (w, given) = world("claude_local", &used_up(&words)).await;
        let store = &w.state.store;
        works_for(&w, &w.ann).await;
        let held = works_for(&w, &w.ann).await;
        std::fs::write(given.with_file_name("free"), "").unwrap();
        let begun = store.begin_retry_now(w.company, held.issue_id.unwrap());
        assert_eq!(begun.await.unwrap().outcome, "promoted");
        let run = runs_next(&w).await;
        assert_eq!(run.status, HeartbeatRunStatus::Succeeded, "{:?}", run.error);
    }

    #[tokio::test]
    async fn an_agent_that_somebody_starts_is_not_held() {
        let (_, words) = later();
        let (w, _) = world("claude_local", &used_up(&words)).await;
        works_for(&w, &w.ann).await;
        let at = Path(w.writer.to_string());
        let state = State(w.state.clone());
        let started = crate::routes_core::agent_wakeup(state, w.ann.clone(), at, None);
        let _ = started.await.unwrap();
        let run = runs_next(&w).await;
        // It is told so itself. What follows that waits like all else.
        assert_eq!(w.row(&run).await.code.as_deref(), Some("provider_quota"));
        w.is_due().await;
        w.state.store.begin_due_retries(now()).await.unwrap();
        for _ in 0..2 {
            let after = runs_next(&w).await;
            let code = w.row(&after).await.code;
            assert_eq!(code.as_deref(), Some("provider_limit_wait"));
        }
    }

    #[tokio::test]
    async fn what_was_begun_does_not_go_on_with_a_task_that_is_set_aside() {
        let (_, words) = later();
        let (w, _) = world("claude_local", &used_up(&words)).await;
        works_for(&w, &w.ann).await;
        let task = w.task("Do it", "todo", &w.ann, false).await;
        let why = json!({ "wakeReason": "server_restart_retry" });
        let held = works_on(&w, task, &w.ann, &why).await;
        assert!(w.waits(&held).await);
        w.run("UPDATE issues SET status = 'backlog'", &[]).await;
        w.is_free().await;
        let begun = w.state.store.begin_due_retries(now()).await.unwrap();
        assert_eq!(begun, 0);
    }

    #[tokio::test]
    async fn another_program_has_another_sign_in_on_the_host() {
        let (_, words) = later();
        let (w, _) = world("claude_local", &used_up(&words)).await;
        works_for(&w, &w.ann).await;
        let held = works_for(&w, &w.ann).await;
        let store = &w.state.store;
        let limit = async || store.used_up_until(&held, None, now()).await.unwrap();
        assert!(limit().await.is_some());
        w.run("UPDATE agents SET adapter_type = 'codex_local'", &[])
            .await;
        assert!(limit().await.is_none());
    }

    #[tokio::test]
    async fn a_timer_comes_again_by_itself() {
        let (w, _) = world("claude_local", &used_up("Usage limit reached")).await;
        works_for(&w, &w.ann).await;
        let none = json!({});
        let store = &w.state.store;
        let (company, agent) = (w.company, w.writer);
        let tick =
            store.enqueue_wakeup(company, agent, None, "timer", None, &none, None, None, None);
        let tick = tick.await.unwrap();
        let held = runs_next(&w).await;
        assert_eq!(held.id, tick.id);
        let row = w.row(&held).await;
        assert_eq!(row.code.as_deref(), Some("provider_limit_wait"));
        assert!(row.next.is_none());
    }

    #[tokio::test]
    async fn it_is_tried_after_an_hour_when_nobody_said_until_when() {
        let (w, _) = world("claude_local", &used_up("Usage limit reached")).await;
        let first = works_for(&w, &w.ann).await;
        let heard = w.row(&first).await;
        assert_eq!(heard.code.as_deref(), Some("provider_quota"));
        assert!(heard.result["retryNotBefore"].is_null());
        assert!(heard.next.is_none());
        let held = works_for(&w, &w.ann).await;
        let row = w.row(&held).await;
        assert_eq!(row.code.as_deref(), Some("provider_limit_wait"));
        assert_eq!(row.result["providerLimitWait"]["resetReported"], false);
        let wait = row.next.unwrap().0 - now();
        assert!(
            wait > Duration::minutes(55) && wait < Duration::minutes(61),
            "{wait}"
        );
        // A run that went well since then says that it is free.
        let (id, stamp) = (held.id.to_string(), fmt_time(now()));
        w.run(
            "UPDATE heartbeat_runs SET status = 'succeeded', error_code = NULL, started_at = ?, \
             finished_at = ? WHERE id = ?",
            &[&stamp, &stamp, &id],
        )
        .await;
        let after = works_for(&w, &w.ann).await;
        assert_eq!(w.row(&after).await.code.as_deref(), Some("provider_quota"));
    }

    #[tokio::test]
    async fn who_waits_for_an_answer_is_not_held() {
        let (w, _) = world("claude_local", &used_up("Usage limit reached")).await;
        let first = works_for(&w, &w.ann).await;
        let held = works_for(&w, &w.ann).await;
        let store = &w.state.store;
        let could = async || store.could_be_used_up(held.id, now()).await.unwrap();
        assert!(could().await);
        // It heard that itself, and nobody else did.
        assert!(!store.could_be_used_up(first.id, now()).await.unwrap());
        let id = held.id.to_string();
        let by = "UPDATE heartbeat_runs SET invocation_source = 'on_demand', trigger_detail = ? \
                  WHERE id = ?";
        w.run(by, &["ping", &id]).await;
        assert!(could().await);
        w.run(by, &["manual", &id]).await;
        assert!(!could().await);
        w.run(by, &["ping", &id]).await;
        let writer = w.writer.to_string();
        w.run("UPDATE issues SET conversation_agent_id = ?", &[&writer])
            .await;
        assert!(!could().await);
        w.run("UPDATE issues SET conversation_agent_id = NULL", &[])
            .await;
        // What was heard long ago does not count.
        let day = now() + Duration::hours(25);
        assert!(!store.could_be_used_up(held.id, day).await.unwrap());
        let limit = store.used_up_until(&held, None, day).await.unwrap();
        assert_eq!(limit, None);
    }

    #[tokio::test]
    async fn only_what_goes_by_the_same_account_waits_and_only_as_long() {
        let (_, words) = later();
        let (w, given) = world("claude_local", &used_up(&words)).await;
        names(&w, own("anthropic")).await;
        let old = w.key(&w.ann, "old").await;
        w.key(&w.ben, "of-ben").await;
        let first = works_for(&w, &w.ann).await;
        assert_eq!(
            w.row(&first).await.context[SETTING]["grantId"],
            old["grantId"]
        );
        std::fs::write(given.with_file_name("free"), "").unwrap();
        let other = works_for(&w, &w.ben).await;
        assert_eq!(
            other.status,
            HeartbeatRunStatus::Succeeded,
            "{:?}",
            other.error
        );
        let held = works_for(&w, &w.ann).await;
        let about = w.row(&held).await.result["providerLimitWait"].clone();
        assert_eq!(about["grantId"], old["grantId"]);
        assert_eq!(about["connectionId"], old["connectionId"]);
        assert!(w.waits(&first).await && w.waits(&held).await);

        // Ann has another one from here on.
        let new = w.key(&w.ann, "new").await;
        let grant = new["grantId"].as_str().unwrap().parse::<Uuid>().unwrap();
        let ann = board_user_id(&w.ann);
        let by = AiActor {
            kind: "user",
            id: &ann,
            agent_id: None,
            run_id: None,
        };
        let store = &w.state.store;
        let chosen = store.choose_ai_provider_default(w.company, &ann, grant, &by);
        chosen.await.unwrap();
        assert!(!w.waits(&first).await && !w.waits(&held).await);
        let filed: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM activity_log \
             WHERE action = 'issue.scheduled_retry_retry_now' AND actor_id = ?",
        )
        .bind(&ann)
        .fetch_one(store.pool())
        .await
        .unwrap();
        assert_eq!(filed, 2);
        let next = works_for(&w, &w.ann).await;
        assert_eq!(
            next.status,
            HeartbeatRunStatus::Succeeded,
            "{:?}",
            next.error
        );
    }

    #[tokio::test]
    async fn work_goes_on_when_its_account_is_taken_away_or_changed() {
        let (_, words) = later();
        let (w, _) = world("claude_local", &used_up(&words)).await;
        names(&w, own("anthropic")).await;
        let account = w.key(&w.ann, "k").await;
        works_for(&w, &w.ann).await;
        let held = works_for(&w, &w.ann).await;
        let store = &w.state.store;
        let later = fmt_time(now() + Duration::HOUR);
        let waits_again = async || {
            w.run(
                "UPDATE heartbeat_runs SET scheduled_retry_at = ? \
                 WHERE status = 'scheduled_retry'",
                &[&later],
            )
            .await;
            assert!(w.waits(&held).await);
        };
        let agent = async || store.get_agent(w.writer).await.unwrap();
        let saves = async |runtime: Value| {
            let body = json!({ "runtimeConfig": runtime });
            let agent = agent().await;
            let saved = save_settings(&w.state, &agent, &body, Default::default());
            saved.await.unwrap();
        };
        // Other settings are no reason.
        let mut runtime = agent().await.runtime_config;
        runtime["heartbeat"] = json!({ "intervalSec": 600 });
        saves(runtime.clone()).await;
        assert!(w.waits(&held).await);
        runtime.as_object_mut().unwrap().remove(SETTING);
        saves(runtime).await;
        assert!(!w.waits(&held).await);

        waits_again().await;
        let one = Uuid::new_v4();
        let stamp = fmt_time(now());
        let revokes = async |connection: Uuid| {
            store
                .revoke_all_connection_grants(w.company, connection, None, None, &stamp)
                .await
                .unwrap()
        };
        revokes(one).await;
        assert!(w.waits(&held).await);
        let connection = account["connectionId"].as_str().unwrap();
        revokes(connection.parse().unwrap()).await;
        assert!(!w.waits(&held).await);
    }
}
