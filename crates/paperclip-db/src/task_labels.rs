//! Labels of the company on tasks (P109; TS `syncIssueLabels`,
//! `labelMapForIssues` in `services/issues.ts`). Those with values are in
//! `issues.kv_labels`.

use std::collections::{BTreeMap, BTreeSet};

use paperclip_domain::now;
use serde_json::Value;
use sqlx::AnyConnection;
use uuid::Uuid;

use super::resource_visibility::ID_CHUNK;
use super::{Store, StoreError, StoreResult, fmt_time, label_from, parse_uuid, text};

/// Have a task with these labels and no others.
pub(crate) async fn save_labels_on(
    conn: &mut AnyConnection,
    (company, task): (Uuid, Uuid),
    labels: &BTreeSet<Uuid>,
) -> StoreResult<()> {
    sqlx::query("DELETE FROM issue_labels WHERE issue_id = ? AND company_id = ?")
        .bind(task.to_string())
        .bind(company.to_string())
        .execute(&mut *conn)
        .await?;
    let stamp = fmt_time(now());
    for label in labels {
        let done = sqlx::query(
            "INSERT INTO issue_labels (issue_id, label_id, company_id, created_at) \
             SELECT ?, id, company_id, ? FROM labels WHERE company_id = ? AND id = ?",
        )
        .bind(task.to_string())
        .bind(stamp.clone())
        .bind(company.to_string())
        .bind(label.to_string())
        .execute(&mut *conn)
        .await?;
        if done.rows_affected() == 0 {
            // They were looked at before.
            return Err(StoreError::Conflict(
                "One of the labels is not there any more".to_owned(),
            ));
        }
    }
    Ok(())
}

impl Store {
    /// Whether the company has all of these labels.
    pub async fn has_labels(&self, company: Uuid, labels: &BTreeSet<Uuid>) -> StoreResult<bool> {
        let labels: Vec<String> = labels.iter().map(Uuid::to_string).collect();
        for some in labels.chunks(ID_CHUNK) {
            let marks = vec!["?"; some.len()].join(", ");
            let sql =
                format!("SELECT COUNT(*) FROM labels WHERE company_id = ? AND id IN ({marks})");
            let mut query =
                sqlx::query_scalar::<_, i64>(sqlx::AssertSqlSafe(sql)).bind(company.to_string());
            for label in some {
                query = query.bind(label.clone());
            }
            let there = query.fetch_one(self.pool()).await?;
            if usize::try_from(there) != Ok(some.len()) {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// The labels of these tasks by their names. One without any is not there.
    pub async fn labels_of_tasks(&self, tasks: &[Uuid]) -> StoreResult<BTreeMap<Uuid, Vec<Value>>> {
        let tasks: Vec<String> = tasks.iter().map(Uuid::to_string).collect();
        let mut all: BTreeMap<Uuid, Vec<Value>> = BTreeMap::new();
        for some in tasks.chunks(ID_CHUNK) {
            let marks = vec!["?"; some.len()].join(", ");
            let sql = format!(
                "SELECT t.issue_id, l.id, l.company_id, l.name, l.color, l.created_at, \
                   l.updated_at \
                 FROM issue_labels t JOIN labels l ON l.id = t.label_id \
                 WHERE t.issue_id IN ({marks}) ORDER BY l.name, l.id"
            );
            let mut query = sqlx::query(sqlx::AssertSqlSafe(sql));
            for task in some {
                query = query.bind(task.clone());
            }
            for row in query.fetch_all(self.pool()).await? {
                let task = parse_uuid("issue_id", &text(&row, "issue_id")?)?;
                all.entry(task).or_default().push(label_from(&row)?);
            }
        }
        Ok(all)
    }

    /// Which tasks have this label. Who may read them is asked elsewhere.
    pub async fn tasks_labelled(&self, company: Uuid, label: Uuid) -> StoreResult<BTreeSet<Uuid>> {
        let ids: Vec<String> = sqlx::query_scalar(
            "SELECT issue_id FROM issue_labels WHERE company_id = ? AND label_id = ?",
        )
        .bind(company.to_string())
        .bind(label.to_string())
        .fetch_all(self.pool())
        .await?;
        ids.iter().map(|id| parse_uuid("issue_id", id)).collect()
    }
}
