//! What programs change of a task besides what the board changes (P65), and
//! the board as well by now (P66). It is saved together with that.

use std::collections::BTreeSet;

use serde_json::{Value, json};
use sqlx::AnyConnection;
use uuid::Uuid;

use super::board_events::{EventActor, LabelChange, LabelsDone, change_labels_on};
use super::channels::ChannelUser;
use super::task_claims::{NewDemand, move_on, save_demand_on};
use super::task_labels::save_labels_on;
use super::{StoreError, StoreResult, json_text};

/// A task can have so many.
const MOST_BLOCKS: usize = 32;

/// The data of a task from here on.
#[derive(Debug, Clone)]
pub enum BlocksChange {
    /// Only these.
    All(Vec<Value>),
    /// What is written in its description by now, instead of what was. Other
    /// data stays.
    Words { gone: Vec<Value>, new: Vec<Value> },
}

impl BlocksChange {
    /// What it brings.
    pub fn brought(&self) -> &[Value] {
        match self {
            Self::All(new) | Self::Words { new, .. } => new,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct ProgramChange {
    pub by: EventActor,
    pub labels: Option<LabelChange>,
    pub demand: Option<NewDemand>,
    /// Shown among all tasks of the company, or only in its channel.
    pub on_board: Option<bool>,
    pub project: Option<Option<Uuid>>,
    pub blocks: Option<BlocksChange>,
    /// Into a channel with this name, which is made when it is not there, or
    /// into none.
    pub channel: Option<Option<(ChannelUser, String)>>,
    /// The labels of the company that it has, by their ids, and no others.
    pub tags: Option<BTreeSet<Uuid>>,
}

impl ProgramChange {
    /// What it changes, for the feed.
    pub fn fields(&self) -> Vec<&'static str> {
        [
            ("kvLabels", self.labels.is_some()),
            ("resultSchemaRef", self.demand.is_some()),
            ("scope", self.on_board.is_some()),
            ("projectId", self.project.is_some()),
            ("schemaBlocks", self.blocks.is_some()),
            ("channelId", self.channel.is_some()),
            ("labelIds", self.tags.is_some()),
        ]
        .into_iter()
        .filter_map(|(name, is)| is.then_some(name))
        .collect()
    }
}

fn refused(why: &str) -> StoreError {
    StoreError::Conflict(why.to_owned())
}

/// Tasks move only between open channels: who reads them would change.
async fn save_channel_on(
    conn: &mut AnyConnection,
    (company, task): (Uuid, Uuid),
    to: Option<&(ChannelUser, String)>,
) -> StoreResult<()> {
    let is_done = match to {
        Some(to) => move_on(conn, (company, task), to).await?.is_ok(),
        None => {
            let done = sqlx::query(
                "UPDATE issues SET channel_id = NULL WHERE id = ? AND company_id = ? \
                 AND NOT EXISTS (SELECT 1 FROM channels c WHERE c.id = issues.channel_id \
                   AND c.visibility <> 'open')",
            )
            .bind(task.to_string())
            .bind(company.to_string())
            .execute(&mut *conn)
            .await?;
            done.rows_affected() > 0
        }
    };
    if is_done {
        return Ok(());
    }
    Err(refused(
        "A task moves only between channels that are there and that everybody reads",
    ))
}

async fn save_blocks_on(
    conn: &mut AnyConnection,
    task: Uuid,
    change: &BlocksChange,
) -> StoreResult<()> {
    let blocks = match change {
        BlocksChange::All(blocks) => blocks.clone(),
        BlocksChange::Words { gone, new } => {
            let row = sqlx::query("SELECT schema_blocks FROM issues WHERE id = ?")
                .bind(task.to_string())
                .fetch_one(&mut *conn)
                .await?;
            let mut blocks: Vec<Value> = serde_json::from_value(json_text(&row, "schema_blocks")?)
                .map_err(|err| {
                    StoreError::InvalidData("schema_blocks".to_owned(), err.to_string())
                })?;
            blocks.retain(|block| !gone.contains(block));
            for block in new {
                if !blocks.contains(block) {
                    blocks.push(block.clone());
                }
            }
            blocks
        }
    };
    if blocks.len() > MOST_BLOCKS {
        return Err(refused("The task would have too much data"));
    }
    sqlx::query("UPDATE issues SET schema_blocks = ? WHERE id = ?")
        .bind(json!(blocks).to_string())
        .bind(task.to_string())
        .execute(conn)
        .await?;
    Ok(())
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
    if let Some(blocks) = &change.blocks {
        save_blocks_on(conn, task, blocks).await?;
    }
    if let Some(channel) = &change.channel {
        save_channel_on(conn, (company, task), channel.as_ref()).await?;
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
    if let Some(tags) = &change.tags {
        save_labels_on(conn, (company, task), tags).await?;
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
