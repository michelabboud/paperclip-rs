//! What programs change of a task besides what the board changes (P65). It is
//! saved together with that.

use sqlx::AnyConnection;
use uuid::Uuid;

use super::board_events::{EventActor, LabelChange, LabelsDone, change_labels_on};
use super::task_claims::{NewDemand, save_demand_on};
use super::{StoreError, StoreResult};

#[derive(Debug, Clone, Default)]
pub struct ProgramChange {
    pub by: EventActor,
    pub labels: Option<LabelChange>,
    pub demand: Option<NewDemand>,
    /// Shown among all tasks of the company, or only in its channel.
    pub on_board: Option<bool>,
    pub project: Option<Option<Uuid>>,
}

impl ProgramChange {
    /// What it changes, for the feed.
    pub fn fields(&self) -> Vec<&'static str> {
        [
            ("kvLabels", self.labels.is_some()),
            ("resultSchemaRef", self.demand.is_some()),
            ("scope", self.on_board.is_some()),
            ("projectId", self.project.is_some()),
        ]
        .into_iter()
        .filter_map(|(name, is)| is.then_some(name))
        .collect()
    }
}

fn refused(why: &str) -> StoreError {
    StoreError::Conflict(why.to_owned())
}

pub(crate) async fn save_program_change_on(
    conn: &mut AnyConnection,
    (company, task): (Uuid, Uuid),
    change: &ProgramChange,
) -> StoreResult<()> {
    if let Some(project) = change.project {
        // Who may read it would change with a private one, and where it is
        // worked on with any.
        let project = project.map(|id| id.to_string());
        let done = sqlx::query(
            "UPDATE issues SET project_id = ? WHERE id = ? AND company_id = ? \
             AND visibility = 'open' AND execution_run_id IS NULL AND checkout_run_id IS NULL \
             AND tree_released_execution_run_id IS NULL AND claim_token_hash IS NULL \
             AND execution_workspace_id IS NULL AND project_workspace_id IS NULL \
             AND (? = '' OR EXISTS (SELECT 1 FROM projects p WHERE p.id = ? \
               AND p.company_id = issues.company_id AND p.visibility = 'open' \
               AND p.archived_at IS NULL))",
        )
        .bind(project.clone())
        .bind(task.to_string())
        .bind(company.to_string())
        .bind(project.clone().unwrap_or_default())
        .bind(project.unwrap_or_default())
        .execute(&mut *conn)
        .await?;
        if done.rows_affected() == 0 {
            return Err(refused(
                "A task moves only between projects that everybody reads, while nobody works on \
                 it and it has no workspace",
            ));
        }
    }
    if let Some(demand) = &change.demand
        && !save_demand_on(conn, task, demand).await?
    {
        return Err(refused(
            "Something else was asked of the result of this task meanwhile",
        ));
    }
    if let Some(on_board) = change.on_board {
        let done = sqlx::query(
            "UPDATE issues SET scope = ? WHERE id = ? AND scope <> 'chat' \
             AND (? = 1 OR channel_id IS NOT NULL)",
        )
        .bind(if on_board { "board" } else { "channel" })
        .bind(task.to_string())
        .bind(i64::from(on_board))
        .execute(&mut *conn)
        .await?;
        if done.rows_affected() == 0 {
            return Err(refused(
                "This task is in no channel, or it is a conversation",
            ));
        }
    }
    if let Some(labels) = &change.labels {
        match change_labels_on(conn, (company, task), &change.by, labels).await? {
            LabelsDone::Changed { .. } | LabelsDone::Same(_) => {}
            LabelsDone::Conflict { .. } => return Err(refused("The labels are others by now")),
            LabelsDone::TooMany => {
                return Err(refused("The task would have too many labels with values"));
            }
        }
    }
    Ok(())
}
