//! What can keep a routine from starting (P10 S5c): a webhook that is being
//! tested, and a schedule that waits for something to happen. Mirrors TS
//! `firePublicTrigger` and `evaluateActivityGate`.

use serde_json::{Value, json};
use sqlx::Row;
use time::OffsetDateTime;
use uuid::Uuid;

use super::{Store, StoreError, StoreResult, fmt_time, now, p10_sha256_hex};

impl Store {
    /// File what became of a webhook delivery on its trigger. Returns
    /// whether it was a test: one that came while the webhook was being
    /// tested, or the same one again (by its key). A test starts nothing,
    /// and remembers the last real delivery.
    pub async fn receive_webhook_delivery(
        &self,
        trigger_id: Uuid,
        accepted: bool,
        key: Option<&str>,
    ) -> StoreResult<bool> {
        let mut tx = self.begin_write().await?;
        let row = sqlx::query(
            "SELECT company_id, setup_pending, last_webhook_delivery FROM routine_triggers \
             WHERE id = ?",
        )
        .bind(trigger_id.to_string())
        .fetch_optional(&mut *tx)
        .await?
        .ok_or_else(|| StoreError::NotFound(format!("routine trigger {trigger_id}")))?;
        let testing = row.try_get::<i64, _>("setup_pending")? != 0;
        let last: Value = row
            .try_get::<Option<String>, _>("last_webhook_delivery")?
            .and_then(|raw| serde_json::from_str(&raw).ok())
            .unwrap_or_default();
        let stamp = fmt_time(now());
        let hash = key.filter(|_| accepted).map(p10_sha256_hex);
        let mut test = testing;
        if let Some(hash) = &hash {
            if testing {
                sqlx::query(
                    "INSERT INTO routine_webhook_test_receipts \
                     (trigger_id, delivery_key_hash, company_id, created_at) \
                     VALUES (?, ?, ?, ?) ON CONFLICT DO NOTHING",
                )
                .bind(trigger_id.to_string())
                .bind(hash.clone())
                .bind(row.try_get::<String, _>("company_id")?)
                .bind(&stamp)
                .execute(&mut *tx)
                .await?;
            } else {
                let earlier: Option<String> = sqlx::query_scalar(
                    "SELECT trigger_id FROM routine_webhook_test_receipts \
                     WHERE trigger_id = ? AND delivery_key_hash = ?",
                )
                .bind(trigger_id.to_string())
                .bind(hash.clone())
                .fetch_optional(&mut *tx)
                .await?;
                test = earlier.is_some();
            }
        }
        // A test sent again after testing changes nothing.
        if test && !testing {
            return Ok(true);
        }
        let status = if accepted { "received" } else { "rejected" };
        let mut delivery = json!({ "status": status, "receivedAt": stamp, "test": testing });
        if testing {
            delivery["previous"] = match last["test"] == true {
                true => last["previous"].clone(),
                false => last,
            };
        }
        sqlx::query(
            "UPDATE routine_triggers SET last_webhook_delivery = ?, updated_at = ? WHERE id = ?",
        )
        .bind(delivery.to_string())
        .bind(&stamp)
        .bind(trigger_id.to_string())
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(test)
    }

    /// Since when a routine that waits for something to happen has seen
    /// nothing. `None` when something has, or when it never ran. What the
    /// routine does itself, or its own tasks, does not count; nor does
    /// reading, or that another routine found nothing to do.
    pub async fn routine_quiet_since(
        &self,
        company_id: Uuid,
        routine_id: Uuid,
        until: OffsetDateTime,
    ) -> StoreResult<Option<String>> {
        let last: Option<String> = sqlx::query_scalar(
            "SELECT triggered_at FROM routine_runs WHERE company_id = ? AND routine_id = ? \
             AND status NOT IN ('skipped', 'coalesced') AND source <> 'heartbeat' \
             ORDER BY triggered_at DESC, id DESC LIMIT 1",
        )
        .bind(company_id.to_string())
        .bind(routine_id.to_string())
        .fetch_optional(self.pool())
        .await?;
        let Some(last) = last else {
            return Ok(None);
        };
        let found: Option<String> = sqlx::query_scalar(
            "WITH rt AS (SELECT id, project_id, activity_gate_scope AS scope FROM routines \
               WHERE id = ? AND company_id = ?), \
             seen AS (SELECT a.*, (SELECT COALESCE(h.issue_id, json_extract(h.context_snapshot, \
                 '$.issueId')) FROM heartbeat_runs h WHERE h.id = a.run_id \
                 AND h.company_id = a.company_id) AS on_issue \
               FROM activity_log a WHERE a.company_id = ? AND a.created_at > ? \
                 AND a.created_at <= ? AND a.action NOT IN ('issue.read_marked', \
                 'issue.read_unmarked', 'issue.inbox_archived', 'issue.inbox_unarchived', \
                 'issue.inbox_touched', 'routine.run_skipped')) \
             SELECT a.id FROM seen a CROSS JOIN rt \
             WHERE NOT (a.actor_id = 'routine-scheduler' AND (\
                 COALESCE(json_extract(a.details, '$.routineId'), '') = rt.id \
                 OR (a.entity_type = 'routine' AND a.entity_id = rt.id))) \
               AND NOT (a.action = 'routine.standing_check_reported' AND (a.entity_id = rt.id \
                 OR json_extract(a.details, '$.outcome') = 'nothing_needed')) \
               AND NOT EXISTS (SELECT 1 FROM issues i WHERE i.company_id = a.company_id \
                 AND i.origin_kind = 'routine_execution' AND i.origin_id = rt.id \
                 AND (i.id = a.on_issue OR (a.actor_type = 'system' \
                   AND i.id = json_extract(a.details, '$.sourceIssueId')))) \
               AND (rt.scope <> 'project' OR (rt.project_id IS NOT NULL AND (\
                 (a.entity_type = 'project' AND a.entity_id = rt.project_id) \
                 OR COALESCE(json_extract(a.details, '$.projectId'), '') = rt.project_id \
                 OR EXISTS (SELECT 1 FROM issues i WHERE i.company_id = a.company_id \
                   AND i.project_id = rt.project_id \
                   AND (i.id = a.on_issue OR (a.entity_type = 'issue' AND i.id = a.entity_id))) \
                 OR EXISTS (SELECT 1 FROM routines o WHERE o.company_id = a.company_id \
                   AND o.project_id = rt.project_id AND a.entity_type = 'routine' \
                   AND o.id = a.entity_id) \
                 OR EXISTS (SELECT 1 FROM routine_runs s JOIN routines o ON o.id = s.routine_id \
                   WHERE s.company_id = a.company_id AND o.project_id = rt.project_id \
                   AND a.entity_type = 'routine_run' AND s.id = a.entity_id)))) \
             LIMIT 1",
        )
        .bind(routine_id.to_string())
        .bind(company_id.to_string())
        .bind(company_id.to_string())
        .bind(last.clone())
        .bind(fmt_time(until))
        .fetch_optional(self.pool())
        .await?;
        Ok(found.is_none().then_some(last))
    }
}
