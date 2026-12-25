//! Which files of an agent were saved, by whom (P16). The feed is their
//! history: each save has an entry with the path and the hash of what was
//! saved. Mirrors the reading half of TS `agent-instruction-revisions.ts`.

use paperclip_domain::redaction::redact_text;
use serde_json::{Value, json};
use sqlx::any::AnyRow;
use uuid::Uuid;

use super::{Store, StoreResult, fmt_time, json_text, new_id, now, opt_text, text};

const SAVED: &str = "agent.files_updated";

/// A file that was saved, or removed when it has no hash.
#[derive(Debug, Clone, Default)]
pub struct FileSaved<'a> {
    pub company_id: Uuid,
    pub agent_id: Uuid,
    pub path: &'a str,
    pub hash: Option<&'a str>,
    pub size: u64,
    /// It was not there before.
    pub created: bool,
    /// `board`, `api`, `cleanup` or `restore`.
    pub source: &'a str,
    pub renamed_to: Option<&'a str>,
    pub renamed_from: Option<&'a str>,
}

/// Who saved it.
#[derive(Debug, Clone, Default)]
pub struct FileWriter {
    /// The agent, or else a person.
    pub agent_id: Option<Uuid>,
    pub user_id: Option<String>,
    pub run_id: Option<Uuid>,
    /// Whom the agent worked for.
    pub responsible_user_id: Option<String>,
    /// The server by itself.
    pub is_server: bool,
}

/// A saved version, as it is shown.
#[derive(Debug, Clone, PartialEq)]
pub struct FileVersion {
    pub id: String,
    pub hash: String,
    pub created: bool,
    pub shown: Value,
}

fn version_from(row: &AnyRow, path: &str) -> StoreResult<FileVersion> {
    let details = json_text(row, "details")?;
    let id = text(row, "id")?;
    let hash = details["contentHash"].as_str().unwrap_or_default();
    let by = |kind: &str| -> StoreResult<Option<String>> {
        let is = text(row, "actor_type")? == kind;
        Ok(if is { opt_text(row, "actor_id")? } else { None })
    };
    Ok(FileVersion {
        hash: hash.to_owned(),
        created: details["created"] == true,
        shown: json!({
            "id": id,
            "companyId": text(row, "company_id")?,
            "agentId": text(row, "entity_id")?,
            "entryFile": path,
            "contentHash": hash,
            "byteLength": details["byteLength"].as_u64().unwrap_or_default(),
            "parentRevisionId": null,
            "baseRevisionId": null,
            "restoredFromRevisionId": null,
            "source": details["source"].as_str().unwrap_or("api"),
            "actorAgentId": by("agent")?,
            "actorUserId": by("user")?,
            "responsibleUserId": opt_text(row, "responsible_user_id")?,
            "sourceRunId": opt_text(row, "run_id")?,
            "createdAt": text(row, "created_at")?,
        }),
        id,
    })
}

/// The entries about one file that say what was saved. Three binds: the
/// company, the agent and the path as the feed has it.
const OF_FILE: &str = "SELECT id, company_id, entity_id, actor_type, actor_id, \
     responsible_user_id, run_id, details, created_at FROM activity_log \
     WHERE company_id = ? AND entity_type = 'agent' AND entity_id = ? \
     AND action = 'agent.files_updated' AND json_valid(details) \
     AND json_extract(details, '$.path') = ? \
     AND json_extract(details, '$.contentHash') IS NOT NULL";

impl Store {
    pub async fn note_file_saved(&self, saved: &FileSaved<'_>, by: &FileWriter) -> StoreResult<()> {
        let mut details = json!({
            "path": redact_text(saved.path),
            "contentHash": saved.hash,
            "created": saved.created,
            "source": saved.source,
        });
        if saved.hash.is_some() {
            details["byteLength"] = json!(saved.size);
        }
        for (key, path) in [
            ("renamedTo", saved.renamed_to),
            ("renamedFrom", saved.renamed_from),
        ] {
            if let Some(path) = path {
                details[key] = json!(redact_text(path));
            }
        }
        let (kind, actor) = match (&by.agent_id, &by.user_id) {
            _ if by.is_server => ("system", "built-in-agents".to_owned()),
            (Some(agent), _) => ("agent", agent.to_string()),
            (None, Some(user)) => ("user", user.clone()),
            (None, None) => ("user", "local-board".to_owned()),
        };
        sqlx::query(
            "INSERT INTO activity_log (id, company_id, actor_type, actor_id, action, \
             entity_type, entity_id, agent_id, run_id, responsible_user_id, details, created_at) \
             VALUES (?, ?, ?, ?, ?, 'agent', ?, ?, ?, ?, ?, ?)",
        )
        .bind(new_id().to_string())
        .bind(saved.company_id.to_string())
        .bind(kind)
        .bind(actor)
        .bind(SAVED)
        .bind(saved.agent_id.to_string())
        .bind(by.agent_id.map(|id| id.to_string()))
        .bind(by.run_id.map(|id| id.to_string()))
        .bind(by.responsible_user_id.as_deref())
        .bind(details.to_string())
        .bind(fmt_time(now()))
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// The versions of a file, the newest first, from before `cursor` on.
    /// `None` when there is no such cursor.
    pub async fn file_versions(
        &self,
        company_id: Uuid,
        agent_id: Uuid,
        path: &str,
        cursor: Option<&str>,
        limit: i64,
    ) -> StoreResult<Option<Vec<FileVersion>>> {
        let from = match cursor {
            None => None,
            Some(id) => match self.file_version(company_id, agent_id, path, id).await? {
                Some(at) => Some((
                    at.shown["createdAt"]
                        .as_str()
                        .unwrap_or_default()
                        .to_owned(),
                    id,
                )),
                None => return Ok(None),
            },
        };
        let before = match from {
            Some(_) => "AND (created_at, id) < (?, ?)",
            None => "",
        };
        let sql = format!("{OF_FILE} {before} ORDER BY created_at DESC, id DESC LIMIT ?");
        let mut query = sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(company_id.to_string())
            .bind(agent_id.to_string())
            .bind(redact_text(path));
        if let Some((at, id)) = from {
            query = query.bind(at).bind(id.to_owned());
        }
        let rows = query.bind(limit).fetch_all(&self.pool).await?;
        let all = rows.iter().map(|row| version_from(row, path));
        all.collect::<StoreResult<_>>().map(Some)
    }

    pub async fn file_version(
        &self,
        company_id: Uuid,
        agent_id: Uuid,
        path: &str,
        id: &str,
    ) -> StoreResult<Option<FileVersion>> {
        let sql = format!("{OF_FILE} AND id = ?");
        self.one_version(sql, company_id, agent_id, path, id).await
    }

    /// The last time that a file was saved with this content.
    pub async fn last_save_of(
        &self,
        company_id: Uuid,
        agent_id: Uuid,
        path: &str,
        hash: &str,
    ) -> StoreResult<Option<FileVersion>> {
        let sql = format!(
            "{OF_FILE} AND json_extract(details, '$.contentHash') = ? \
             ORDER BY created_at DESC, id DESC LIMIT 1"
        );
        self.one_version(sql, company_id, agent_id, path, hash)
            .await
    }

    async fn one_version(
        &self,
        sql: String,
        company_id: Uuid,
        agent_id: Uuid,
        path: &str,
        last: &str,
    ) -> StoreResult<Option<FileVersion>> {
        let row = sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(company_id.to_string())
            .bind(agent_id.to_string())
            .bind(redact_text(path))
            .bind(last.to_owned())
            .fetch_optional(&self.pool)
            .await?;
        row.as_ref().map(|row| version_from(row, path)).transpose()
    }
}
