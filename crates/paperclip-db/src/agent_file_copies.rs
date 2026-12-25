//! The copies of an agent's files that its runs work in (P16 step 4). A row
//! is there before the copy is, so that none is forgotten when the server
//! stops. TS `agent_instruction_working_copies`.

use std::collections::BTreeMap;

use sqlx::any::AnyRow;
use time::OffsetDateTime;
use uuid::Uuid;

use super::{Store, StoreError, StoreResult, fmt_time, now, opt_text, parse_uuid, text};

/// What each file had when the run began: its path and hash.
pub type FileHashes = BTreeMap<String, String>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CopyState {
    /// Being made. No run works in it yet.
    Preparing,
    /// A run works in it, or did.
    Prepared,
    /// Its changes are being saved, or some were when the server stopped.
    Saving,
    Saved,
    Unchanged,
    /// The run's text of the instructions is kept for a person to settle.
    Conflict,
    /// What the run changed was not saved.
    Unavailable,
    /// A person settled it.
    Resolved,
}

impl CopyState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Preparing => "preparing",
            Self::Prepared => "prepared",
            Self::Saving => "saving",
            Self::Saved => "saved",
            Self::Unchanged => "unchanged",
            Self::Conflict => "conflict",
            Self::Unavailable => "unavailable",
            Self::Resolved => "resolved",
        }
    }

    fn parse(said: &str) -> StoreResult<Self> {
        const ALL: [CopyState; 8] = [
            CopyState::Preparing,
            CopyState::Prepared,
            CopyState::Saving,
            CopyState::Saved,
            CopyState::Unchanged,
            CopyState::Conflict,
            CopyState::Unavailable,
            CopyState::Resolved,
        ];
        let found = ALL.into_iter().find(|state| state.as_str() == said);
        found.ok_or_else(|| StoreError::InvalidData("agent_file_copies.state".into(), said.into()))
    }

    /// Whether its files may still have to be saved.
    pub fn is_open(self) -> bool {
        matches!(self, Self::Preparing | Self::Prepared | Self::Saving)
    }
}

/// How a copy ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CopyEnd {
    pub state: CopyState,
    /// The run's text of the instructions, with its hash.
    pub candidate: Option<(String, String)>,
    /// A code and what it means.
    pub error: Option<(&'static str, String)>,
}

#[derive(Debug, Clone)]
pub struct FileCopy {
    pub run_id: Uuid,
    pub company_id: Uuid,
    pub agent_id: Uuid,
    pub entry_file: String,
    pub entry_hash: Option<String>,
    pub base: FileHashes,
    pub state: CopyState,
    pub candidate: Option<String>,
    pub candidate_hash: Option<String>,
    pub error_code: Option<String>,
    pub error_message: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

fn copy_from(row: &AnyRow) -> StoreResult<FileCopy> {
    let id = |column| parse_uuid(column, &text(row, column)?);
    let base = opt_text(row, "base")?;
    let base = base.map(|base| serde_json::from_str(&base)).transpose();
    Ok(FileCopy {
        run_id: id("run_id")?,
        company_id: id("company_id")?,
        agent_id: id("agent_id")?,
        entry_file: text(row, "entry_file")?,
        entry_hash: opt_text(row, "entry_hash")?,
        base: base
            .map_err(|err| {
                StoreError::InvalidData("agent_file_copies.base".into(), err.to_string())
            })?
            .unwrap_or_default(),
        state: CopyState::parse(&text(row, "state")?)?,
        candidate: opt_text(row, "candidate")?,
        candidate_hash: opt_text(row, "candidate_hash")?,
        error_code: opt_text(row, "error_code")?,
        error_message: opt_text(row, "error_message")?,
        created_at: text(row, "created_at")?,
        updated_at: text(row, "updated_at")?,
    })
}

impl Store {
    /// Say that a copy is about to be made for a run.
    pub async fn begin_file_copy(
        &self,
        run_id: Uuid,
        company_id: Uuid,
        agent_id: Uuid,
        entry_file: &str,
    ) -> StoreResult<()> {
        let at = fmt_time(now());
        sqlx::query(
            "INSERT INTO agent_file_copies (run_id, company_id, agent_id, entry_file, state, \
             created_at, updated_at) VALUES (?, ?, ?, ?, 'preparing', ?, ?) \
             ON CONFLICT (run_id) DO UPDATE SET entry_file = excluded.entry_file, \
             entry_hash = NULL, base = NULL, state = 'preparing', candidate = NULL, \
             is_on_disk = 1, \
             candidate_hash = NULL, error_code = NULL, error_message = NULL, \
             updated_at = excluded.updated_at",
        )
        .bind(run_id.to_string())
        .bind(company_id.to_string())
        .bind(agent_id.to_string())
        .bind(entry_file)
        .bind(&at)
        .bind(&at)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// The copy is there, with these files.
    pub async fn file_copy_is_made(&self, run_id: Uuid, base: &FileHashes) -> StoreResult<()> {
        let files = serde_json::to_string(base).map_err(|err| {
            StoreError::InvalidData("agent_file_copies.base".into(), err.to_string())
        })?;
        let done = sqlx::query(
            "UPDATE agent_file_copies SET state = 'prepared', base = ?, updated_at = ? \
             WHERE run_id = ? AND state = 'preparing'",
        )
        .bind(files)
        .bind(fmt_time(now()))
        .bind(run_id.to_string())
        .execute(&self.pool)
        .await?;
        match done.rows_affected() {
            0 => Err(StoreError::NotFound(format!("file copy of run {run_id}"))),
            _ => Ok(()),
        }
    }

    /// Say that its changes are about to be saved, before the first is.
    pub async fn file_copy_is_saving(&self, run_id: Uuid) -> StoreResult<()> {
        sqlx::query(
            "UPDATE agent_file_copies SET state = 'saving', updated_at = ? \
             WHERE run_id = ? AND state = 'prepared'",
        )
        .bind(fmt_time(now()))
        .bind(run_id.to_string())
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Forget a copy that no run has worked in.
    pub async fn forget_file_copy(&self, run_id: Uuid) -> StoreResult<()> {
        sqlx::query("DELETE FROM agent_file_copies WHERE run_id = ? AND state = 'preparing'")
            .bind(run_id.to_string())
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// Say what became of it. False when that was said before.
    pub async fn end_file_copy(&self, copy: &FileCopy, end: &CopyEnd) -> StoreResult<bool> {
        let (candidate, hash) = end.candidate.clone().unzip();
        let (code, message) = end.error.clone().unzip();
        let entry = copy.base.get(&copy.entry_file).or(copy.entry_hash.as_ref());
        let done = sqlx::query(
            "UPDATE agent_file_copies SET state = ?, base = NULL, entry_hash = ?, \
             candidate = ?, candidate_hash = ?, error_code = ?, error_message = ?, \
             updated_at = ? WHERE run_id = ? \
             AND (state = ? OR (state = 'saving' AND ? = 'prepared'))",
        )
        .bind(end.state.as_str())
        .bind(entry.cloned())
        .bind(candidate)
        .bind(hash)
        .bind(code)
        .bind(message)
        .bind(fmt_time(now()))
        .bind(copy.run_id.to_string())
        .bind(copy.state.as_str())
        .bind(copy.state.as_str())
        .execute(&self.pool)
        .await?;
        Ok(done.rows_affected() == 1)
    }

    pub async fn file_copy(&self, run_id: Uuid) -> StoreResult<Option<FileCopy>> {
        let row = sqlx::query("SELECT * FROM agent_file_copies WHERE run_id = ?")
            .bind(run_id.to_string())
            .fetch_optional(&self.pool)
            .await?;
        row.as_ref().map(copy_from).transpose()
    }

    /// Runs that ended while nobody saw to their copies, of one agent or of
    /// all. The oldest come first, as the last one to save wins.
    pub async fn left_file_copies(&self, agent_id: Option<Uuid>) -> StoreResult<Vec<Uuid>> {
        let of = match agent_id {
            Some(_) => "AND copy.agent_id = ?",
            None => "",
        };
        let sql = format!(
            "SELECT copy.run_id FROM agent_file_copies copy \
             JOIN heartbeat_runs run ON run.id = copy.run_id \
             WHERE copy.state IN ('preparing', 'prepared', 'saving') \
             AND run.status NOT IN ('queued', 'scheduled_retry', 'running') {of} \
             ORDER BY copy.created_at, copy.run_id"
        );
        let mut query = sqlx::query(sqlx::AssertSqlSafe(sql));
        if let Some(agent) = agent_id {
            query = query.bind(agent.to_string());
        }
        let rows = query.fetch_all(&self.pool).await?;
        rows.iter()
            .map(|row| parse_uuid("run_id", &text(row, "run_id")?))
            .collect()
    }

    /// Its folder is removed.
    pub async fn file_copy_is_gone(&self, run_id: Uuid) -> StoreResult<()> {
        sqlx::query("UPDATE agent_file_copies SET is_on_disk = 0 WHERE run_id = ?")
            .bind(run_id.to_string())
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// Copies that ended and are still on the disk, though they should not
    /// be. Those that ended with `failure` may stay until `failed_before`.
    pub async fn file_copies_to_remove(
        &self,
        failure: &str,
        failed_before: OffsetDateTime,
    ) -> StoreResult<Vec<FileCopy>> {
        let rows = sqlx::query(
            "SELECT * FROM agent_file_copies WHERE is_on_disk = 1 \
             AND state NOT IN ('preparing', 'prepared', 'saving') \
             AND (COALESCE(error_code, '') <> ? OR updated_at < ?) \
             ORDER BY updated_at, run_id LIMIT 200",
        )
        .bind(failure)
        .bind(fmt_time(failed_before))
        .fetch_all(&self.pool)
        .await?;
        rows.iter().map(copy_from).collect()
    }

    /// Agents of all companies, each with its company, after this one.
    pub async fn agents_after(&self, after: &str, most: i64) -> StoreResult<Vec<(Uuid, Uuid)>> {
        let rows: Vec<(String, String)> =
            sqlx::query_as("SELECT company_id, id FROM agents WHERE id > ? ORDER BY id LIMIT ?")
                .bind(after)
                .bind(most)
                .fetch_all(&self.pool)
                .await?;
        let read = |(company, id): &(String, String)| {
            Ok((parse_uuid("company_id", company)?, parse_uuid("id", id)?))
        };
        rows.iter().map(read).collect()
    }

    /// Whom a run works for, as its row says.
    pub async fn responsible_user_of_run(&self, run_id: Uuid) -> StoreResult<Option<String>> {
        let row = sqlx::query("SELECT responsible_user_id FROM heartbeat_runs WHERE id = ?")
            .bind(run_id.to_string())
            .fetch_optional(&self.pool)
            .await?;
        let said = row.map(|row| opt_text(&row, "responsible_user_id"));
        Ok(said.transpose()?.flatten())
    }

    /// Copies whose changes were not saved: first those that a person can
    /// settle, the newest first.
    pub async fn unsaved_file_copies(
        &self,
        company_id: Uuid,
        agent_id: Uuid,
    ) -> StoreResult<Vec<FileCopy>> {
        let rows = sqlx::query(
            "SELECT * FROM agent_file_copies WHERE company_id = ? AND agent_id = ? \
             AND state IN ('conflict', 'unavailable') \
             ORDER BY CASE state WHEN 'conflict' THEN 0 ELSE 1 END, \
             created_at DESC, run_id DESC LIMIT 50",
        )
        .bind(company_id.to_string())
        .bind(agent_id.to_string())
        .fetch_all(&self.pool)
        .await?;
        rows.iter().map(copy_from).collect()
    }
}
