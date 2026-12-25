//! Laying aside by itself what waited for a person for a long time, and
//! telling the agent that asked (W4-15; TS `services/attention-retention.ts`,
//! `services/decision-archive-delivery.ts`).

use std::collections::{BTreeMap, BTreeSet};

use paperclip_db::Store;
use paperclip_db::decision_queues::ShelfNotice;
use paperclip_db::resource_visibility::ReadScope;
use paperclip_domain::{AgentStatus, CompanyStatus, now};
use serde_json::json;
use time::Duration;
use tokio::time::MissedTickBehavior;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::attention::{Card, Viewer, collect};
use crate::AppState;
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
        if card.activity > until || marks.keep || marks.archived_at.is_some() {
            continue;
        }
        let asked_by = asked_by(store, company, card).await?;
        let is_gone = store.shelve_idle_source(company, &card.source, before, asked_by);
        count += usize::from(is_gone.await?);
    }
    tell(store, company).await?;
    Ok(count)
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
        let first = notices
            .first()
            .map(|one| (&one.source_id, one.archive_version));
        let key = first.map(|(id, version)| format!("attention-shelf:{id}:{version}"));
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
                key.as_deref(),
                Some("system"),
                None,
            )
            .await;
        match woken {
            Ok(_) => store.shelf_told(&notices).await?,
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
}
