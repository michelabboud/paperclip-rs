//! Laying aside by itself what waited for a person for a long time, and
//! telling the agent that asked (W4-15; TS `services/attention-retention.ts`,
//! `services/decision-archive-delivery.ts`).

use std::collections::{BTreeMap, BTreeSet};

use paperclip_db::decision_queues::ShelfNotice;
use paperclip_db::resource_visibility::ReadScope;
use paperclip_db::{Store, StoreError};
use paperclip_domain::{AgentStatus, CompanyStatus, now};
use serde_json::json;
use time::{Duration, OffsetDateTime};
use tokio::time::MissedTickBehavior;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::attention::{Card, Viewer, collect};
use crate::AppState;
use crate::auth::sha256_hex;
use crate::error::ApiError;

const INTERVAL: std::time::Duration = std::time::Duration::from_secs(60 * 60);
/// Nothing happened for so long.
const IDLE: Duration = Duration::days(90);

/// Look every hour until the server stops.
pub async fn watch(state: AppState, shutdown: CancellationToken) {
    let mut tick = tokio::time::interval(INTERVAL);
    tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            () = shutdown.cancelled() => return,
            _ = tick.tick() => {}
        }
        let Some(_under_way) = state.drain.planned() else {
            continue;
        };
        let companies = match state.store.list_companies().await {
            Ok(companies) => companies,
            Err(err) => {
                tracing::error!(%err, "could not look what waited too long");
                continue;
            }
        };
        for company in companies {
            if shutdown.is_cancelled() {
                return;
            }
            if company.status != CompanyStatus::Active {
                continue;
            }
            match tidy(&state.store, company.id).await {
                Ok(0) => {}
                Ok(count) => tracing::info!(company = %company.id, count, "laid aside"),
                Err(err) => {
                    tracing::error!(company = %company.id, %err, "could not lay aside what waited");
                }
            }
        }
    }
}

/// Lay aside what waited too long in one company, and tell the agents. How
/// many things that were.
async fn tidy(store: &Store, company: Uuid) -> Result<usize, ApiError> {
    let count = lay_all_aside(store, company).await;
    // Of what was laid aside before, whatever went wrong now.
    tell(store, company).await?;
    count
}

async fn lay_all_aside(store: &Store, company: Uuid) -> Result<usize, ApiError> {
    let everything = Viewer {
        user: String::new(),
        scope: ReadScope::System,
        sees_joins: true,
    };
    let before = now() - IDLE;
    let until = crate::routes_mcp4::fmt_time(before);
    let mut count = 0;
    for card in &collect(store, company, &everything, now()).await? {
        let marks = &card.marks;
        // What somebody was asked by name stays with them.
        let is_kept = marks.keep || card.is_addressed();
        if card.activity > until || is_kept || marks.archived_at.is_some() {
            continue;
        }
        match lay_aside(store, company, card, before).await {
            Ok(is_gone) => count += usize::from(is_gone),
            // The others are not kept waiting by it.
            Err(err) => {
                tracing::error!(%company, card = card.id(), %err, "could not lay a card aside");
            }
        }
    }
    Ok(count)
}

async fn lay_aside(
    store: &Store,
    company: Uuid,
    card: &Card,
    before: OffsetDateTime,
) -> Result<bool, ApiError> {
    let asked_by = asked_by(store, company, card).await?;
    let is_gone = store.shelve_idle_source(company, &card.source, before, asked_by);
    Ok(is_gone.await?)
}

/// The agent that asked, when it can still be told, and the task.
async fn asked_by(
    store: &Store,
    company: Uuid,
    card: &Card,
) -> Result<Option<(Uuid, Uuid)>, ApiError> {
    let Some(task) = card.task.as_ref().and_then(|id| id.parse::<Uuid>().ok()) else {
        return Ok(None);
    };
    let metadata = &card.body["subject"]["metadata"];
    let named = [
        "originAgentId",
        "createdByAgentId",
        "requestedByAgentId",
        "agentId",
    ]
    .iter()
    .find_map(|key| metadata[*key].as_str()?.parse().ok());
    let agent = match named {
        Some(agent) => Some(agent),
        // A question of a person is nothing for an agent.
        None if metadata["createdByUserId"].is_string() => None,
        None => {
            let ids = [task.to_string()];
            let tasks = store.attention_tasks(company, &ReadScope::System, &ids);
            let found = tasks.await?.pop_first();
            found.and_then(|(_, task)| task["created_by_agent_id"].as_str()?.parse().ok())
        }
    };
    let Some(agent) = agent else {
        return Ok(None);
    };
    let agent = store.get_agent(agent).await?;
    let works = [AgentStatus::Active, AgentStatus::Idle, AgentStatus::Running];
    let can_be_told = agent.company_id == company && works.contains(&agent.status);
    Ok(can_be_told.then_some((agent.id, task)))
}

/// Wake each agent once for all of its things. One that cannot be woken is
/// tried again the next time.
async fn tell(store: &Store, company: Uuid) -> Result<(), ApiError> {
    let mut by_agent: BTreeMap<Uuid, Vec<ShelfNotice>> = BTreeMap::new();
    for notice in store.shelf_notices(company).await? {
        by_agent.entry(notice.agent).or_default().push(notice);
    }
    for (agent, notices) in by_agent {
        let issues: BTreeSet<_> = notices.iter().filter_map(|notice| notice.issue).collect();
        let archives: Vec<_> = notices
            .iter()
            .map(|notice| {
                json!({
                    "sourceKind": notice.source_kind,
                    "sourceId": notice.source_id,
                    "archiveVersion": notice.archive_version,
                })
            })
            .collect();
        // The same things wake it once, when saving that it knows fails.
        let named = |one: &ShelfNotice| {
            let ShelfNotice {
                source_kind,
                source_id,
                archive_version,
                ..
            } = one;
            format!("{source_kind}:{source_id}:{archive_version}")
        };
        let all: Vec<_> = notices.iter().map(named).collect();
        let key = format!("attention-shelf:{}", sha256_hex(&all.join(",")));
        let payload = json!({
            "reason": "attention_auto_archived",
            "issueIds": issues,
            "archives": archives,
        });
        let woken = store
            .enqueue_wakeup(
                company,
                agent,
                None,
                "automation",
                Some("system"),
                &payload,
                Some(&key),
                Some("system"),
                None,
            )
            .await;
        match woken {
            Ok(_) | Err(StoreError::NotStartedByOthers) => store.shelf_told(&notices).await?,
            Err(err) => tracing::warn!(%agent, %err, "could not tell an agent what was laid aside"),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use paperclip_db::decision_queues::{Shelf, Source, SourceKind, SourceWriter};
    use sqlx::Row;

    use super::*;
    use crate::routes_issues::board_user_id;
    use crate::routes_mcp4::fmt_time;
    use crate::routes_summary_slots::tests::World;

    #[tokio::test]
    async fn what_nobody_answered_is_laid_aside_and_its_agent_told() {
        let w = World::new().await;
        let store = &w.state.store;
        let mut tasks = Vec::new();
        for (title, days) in [("Old", 91), ("Kept", 91), ("New", 89)] {
            let task = w.task(title, "in_review", &w.ann, true).await.to_string();
            let at = fmt_time(now() - Duration::days(days));
            w.run(
                "UPDATE issues SET updated_at = ?, created_by_agent_id = ?, \
                 created_by_user_id = NULL WHERE id = ?",
                &[&at, &w.writer.to_string(), &task],
            )
            .await;
            tasks.push(Source {
                kind: SourceKind::Review,
                id: task,
            });
        }
        let by = SourceWriter::default();
        let kept = store.shelve_source(w.company, &tasks[1], Shelf::Keep(true), &by);
        kept.await.unwrap();
        assert_eq!(tidy(store, w.company).await.unwrap(), 1);
        assert_eq!(tidy(store, w.company).await.unwrap(), 0);
        let row = sqlx::query(
            "SELECT source_id, archived_reason, archived_by_type FROM decision_retention \
             WHERE archived_at IS NOT NULL",
        );
        let row = row.fetch_one(store.pool()).await.unwrap();
        let value = |key: &str| row.get::<String, _>(key);
        assert_eq!(value("source_id"), tasks[0].id);
        assert_eq!(value("archived_reason"), "idle_ttl");
        assert_eq!(value("archived_by_type"), "system");
        let told: Vec<String> = sqlx::query_scalar(
            "SELECT payload FROM agent_wakeup_requests WHERE payload LIKE '%auto_archived%'",
        )
        .fetch_all(store.pool())
        .await
        .unwrap();
        assert_eq!(told.len(), 1);
        assert!(told[0].contains(&tasks[0].id) && !told[0].contains(&tasks[2].id));
        assert!(store.shelf_notices(w.company).await.unwrap().is_empty());

        // Somebody takes it back, and it stays, as old as it is.
        let back = store.shelve_source(w.company, &tasks[0], Shelf::Revive, &by);
        back.await.unwrap();
        assert_eq!(tidy(store, w.company).await.unwrap(), 0);
        let long_ago = fmt_time(now() - Duration::days(90));
        w.run("UPDATE decision_retention SET revived_at = ?", &[&long_ago])
            .await;
        assert_eq!(tidy(store, w.company).await.unwrap(), 1);
    }

    #[tokio::test]
    async fn blocked_work_is_laid_aside_where_it_hangs() {
        let w = World::new().await;
        let end = w.task("End", "todo", &w.ann, false).await;
        let stuck = w.task("Stuck", "blocked", &w.ann, false).await;
        w.block(end, stuck).await;
        let other = w.task("Other", "todo", &w.ann, false).await;
        let long_ago = fmt_time(now() - Duration::days(91));
        w.run("UPDATE issues SET updated_at = ?", &[&long_ago])
            .await;
        // What Ann was asked stays hers, however long she takes.
        let (id, user) = (Uuid::now_v7().to_string(), board_user_id(&w.ann));
        let company = w.company.to_string();
        w.run(
            "INSERT INTO issue_thread_interactions (id, company_id, issue_id, kind, status, \
             continuation_policy, requested_resolver_policy, effective_resolver_policy, \
             effective_resolver_policy_source, payload, addressee_user_id, created_at, updated_at) \
             VALUES (?, ?, ?, 'suggest_tasks', 'pending', 'none', 'anyone', 'anyone', 'requested', \
             '{}', ?, ?, ?)",
            &[
                &id,
                &company,
                &other.to_string(),
                &user,
                &long_ago,
                &long_ago,
            ],
        )
        .await;
        let store = &w.state.store;
        assert_eq!(tidy(store, w.company).await.unwrap(), 1);
        let gone: Vec<String> = sqlx::query_scalar(
            "SELECT source_id FROM decision_retention WHERE archived_at IS NOT NULL",
        )
        .fetch_all(store.pool())
        .await
        .unwrap();
        assert_eq!(gone, [end.to_string()]);
    }
}
