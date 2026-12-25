//! The document of one key on many tasks at once (P32; TS
//! `routes/issue-document-batch.ts`).

use std::collections::HashSet;

use uuid::Uuid;

use super::automation::ask;
use super::resource_visibility::{ReadScope, issue_read_condition};
use super::{Store, StoreResult};

impl Store {
    /// Those of these tasks that are shown and that `scope` may read.
    pub async fn shown_task_ids(
        &self,
        company: Uuid,
        scope: &ReadScope,
        ids: &[Uuid],
    ) -> StoreResult<HashSet<Uuid>> {
        let readable = issue_read_condition("i", scope);
        let sql = format!(
            "SELECT i.id FROM issues i WHERE i.company_id = ? AND i.hidden_at IS NULL \
             AND i.id IN ({}) AND {}",
            vec!["?"; ids.len()].join(", "),
            readable.sql
        );
        let values = std::iter::once(company).chain(ids.iter().copied());
        let values = values.map(|id| id.to_string()).chain(readable.binds);
        let rows = ask!(sql, values).fetch_all(self.pool()).await?;
        let mut found = HashSet::new();
        for row in &rows {
            found.insert(super::parse_uuid("id", &super::text(row, "id")?)?);
        }
        Ok(found)
    }

    /// How many bytes the bodies of these documents have together.
    pub async fn documents_size(&self, company: Uuid, ids: &[Uuid], key: &str) -> StoreResult<i64> {
        let sql = format!(
            "SELECT CAST(COALESCE(SUM(OCTET_LENGTH(d.latest_body)), 0) AS BIGINT) \
             FROM issue_documents x JOIN documents d ON d.id = x.document_id \
             WHERE x.company_id = ? AND x.key = ? AND x.issue_id IN ({})",
            vec!["?"; ids.len()].join(", ")
        );
        let mut query = sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
            .bind(company.to_string())
            .bind(key.to_owned());
        for id in ids {
            query = query.bind(id.to_string());
        }
        Ok(query.fetch_one(self.pool()).await?)
    }
}
