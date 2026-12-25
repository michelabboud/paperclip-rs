//! What the counts in the sidebar are made of (P05; TS
//! `services/sidebar-badges.ts`).

use uuid::Uuid;

use super::resource_visibility::{ReadScope, approval_read_condition, run_read_condition};
use super::{Store, StoreResult};

/// So many of the last runs are looked at for those that failed.
const LAST_RUNS: i64 = 200;

impl Store {
    /// The approvals that wait for somebody, each with when it last changed.
    pub async fn open_approvals(
        &self,
        company: Uuid,
        scope: &ReadScope,
    ) -> StoreResult<Vec<(String, String)>> {
        let readable = approval_read_condition("a", scope);
        let sql = format!(
            "SELECT a.id, a.updated_at FROM approvals a WHERE a.company_id = ? \
             AND a.status IN ('pending', 'revision_requested') AND {}",
            readable.sql
        );
        let mut query = sqlx::query_as(sqlx::AssertSqlSafe(sql)).bind(company.to_string());
        for value in readable.binds {
            query = query.bind(value);
        }
        Ok(query.fetch_all(self.pool()).await?)
    }

    /// The runs for this person that failed and are the last of their agent,
    /// each with when it was made. One for nobody is the local operator's.
    pub async fn last_runs_failed(
        &self,
        company: Uuid,
        person: &str,
        scope: &ReadScope,
    ) -> StoreResult<Vec<(String, String)>> {
        let readable = run_read_condition("hr", scope);
        let sql = format!(
            "WITH recent AS (SELECT r.id, r.agent_id, r.created_at FROM heartbeat_runs r \
               JOIN agents a ON a.id = r.agent_id AND a.company_id = r.company_id \
               WHERE r.company_id = ? AND a.status <> 'terminated' \
               ORDER BY r.created_at DESC, r.id DESC LIMIT ?), \
             ranked AS (SELECT id, ROW_NUMBER() OVER (PARTITION BY agent_id \
               ORDER BY created_at DESC, id DESC) AS place FROM recent) \
             SELECT hr.id, hr.created_at FROM ranked k JOIN heartbeat_runs hr ON hr.id = k.id \
             WHERE k.place = 1 AND hr.status IN ('failed', 'timed_out') \
               AND (hr.responsible_user_id = ? \
                 OR (? = 'local-board' AND COALESCE(hr.responsible_user_id, '') = '')) \
               AND {}",
            readable.sql
        );
        let mut query = sqlx::query_as(sqlx::AssertSqlSafe(sql))
            .bind(company.to_string())
            .bind(LAST_RUNS)
            .bind(person.to_owned())
            .bind(person.to_owned());
        for value in readable.binds {
            query = query.bind(value);
        }
        Ok(query.fetch_all(self.pool()).await?)
    }
}
