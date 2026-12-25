//! The files of cases (W2-09; TS `routes/cases.ts`, the attachment part).

use std::collections::BTreeSet;

use paperclip_domain::new_id;
use serde_json::{Value, json};
use sqlx::AnyConnection;
use sqlx::any::AnyRow;
use uuid::Uuid;

use super::assets::{Asset, Doer, asset_from, insert_asset_on, require_open_run_on};
use super::resource_visibility::{retain_case_sources_on, run_source_issue_on};
use super::{Store, StoreError, StoreResult, parse_uuid, text};

#[derive(Debug, Clone)]
pub struct CaseAttachment {
    pub id: Uuid,
    pub case: Uuid,
    pub attached_at: String,
    pub changed_at: String,
    pub file: Asset,
}

impl CaseAttachment {
    /// As the list of a case has it.
    pub fn shown(&self) -> StoreResult<Value> {
        let mut file = serde_json::to_value(&self.file)
            .map_err(|err| StoreError::InvalidData("asset".to_owned(), err.to_string()))?;
        if let Some(file) = file.as_object_mut() {
            file.remove("assetId");
            file.insert("id".to_owned(), json!(self.file.id));
        }
        Ok(json!({
            "id": self.id,
            "asset": file,
            "createdAt": self.attached_at,
            "updatedAt": self.changed_at,
        }))
    }
}

fn case_attachment_from(row: &AnyRow) -> StoreResult<CaseAttachment> {
    Ok(CaseAttachment {
        id: parse_uuid("attachment_id", &text(row, "attachment_id")?)?,
        case: parse_uuid("case_id", &text(row, "case_id")?)?,
        attached_at: text(row, "attached_at")?,
        changed_at: text(row, "changed_at")?,
        file: asset_from(row)?,
    })
}

/// What happened to a case, and when.
struct Happening<'a> {
    company: Uuid,
    case: Uuid,
    kind: &'a str,
    about: Value,
    at: &'a str,
}

async fn note_on(conn: &mut AnyConnection, what: &Happening<'_>, by: &Doer) -> StoreResult<()> {
    sqlx::query(
        "INSERT INTO case_events (id, company_id, case_id, kind, actor_type, actor_user_id, \
           actor_agent_id, run_id, payload_json, created_at, updated_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(new_id().to_string())
    .bind(what.company.to_string())
    .bind(what.case.to_string())
    .bind(what.kind.to_owned())
    .bind(by.kind)
    .bind(by.agent.is_none().then(|| by.id.clone()))
    .bind(by.agent.map(|agent| agent.to_string()))
    .bind(by.run.map(|run| run.to_string()))
    .bind(what.about.to_string())
    .bind(what.at.to_owned())
    .bind(what.at.to_owned())
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// The task a run works on belongs to the cases it changes.
async fn link_task_of_run_on(
    conn: &mut AnyConnection,
    (company, case, run): (Uuid, Uuid, Uuid),
    by: &Doer,
    at: &str,
) -> StoreResult<()> {
    let Some(task) = run_source_issue_on(conn, company, run).await? else {
        return Ok(());
    };
    retain_case_sources_on(conn, company, case, Some(run), None, &[]).await?;
    let linked = sqlx::query(
        "INSERT INTO case_issue_links (id, company_id, case_id, issue_id, role, \
           created_by_run_id, created_at, updated_at) VALUES (?, ?, ?, ?, 'work', ?, ?, ?) \
         ON CONFLICT (case_id, issue_id) DO NOTHING",
    )
    .bind(new_id().to_string())
    .bind(company.to_string())
    .bind(case.to_string())
    .bind(task.to_string())
    .bind(run.to_string())
    .bind(at.to_owned())
    .bind(at.to_owned())
    .execute(&mut *conn)
    .await?;
    if linked.rows_affected() == 0 {
        return Ok(());
    }
    let what = Happening {
        company,
        case,
        kind: "issue_linked",
        about: json!({ "issueId": task, "role": "work", "autoLinked": true }),
        at,
    };
    note_on(conn, &what, by).await
}

impl Store {
    /// The files of a case, the first one first.
    pub async fn case_files(&self, company: Uuid, case: Uuid) -> StoreResult<Vec<CaseAttachment>> {
        let rows = sqlx::query(
            "SELECT a.*, t.id AS attachment_id, t.case_id, t.created_at AS attached_at, \
               t.updated_at AS changed_at \
             FROM case_attachments t JOIN assets a \
               ON a.id = t.asset_id AND a.company_id = t.company_id \
             WHERE t.company_id = ? AND t.case_id = ? ORDER BY t.created_at, t.id",
        )
        .bind(company.to_string())
        .bind(case.to_string())
        .fetch_all(self.pool())
        .await?;
        rows.iter().map(case_attachment_from).collect()
    }

    /// The cases a file is attached to.
    pub async fn cases_with_asset(&self, asset: &Asset) -> StoreResult<BTreeSet<Uuid>> {
        let cases: Vec<String> = sqlx::query_scalar(
            "SELECT case_id FROM case_attachments WHERE asset_id = ? AND company_id = ?",
        )
        .bind(asset.id.to_string())
        .bind(asset.company_id.to_string())
        .fetch_all(self.pool())
        .await?;
        cases.iter().map(|id| parse_uuid("case_id", id)).collect()
    }

    /// Attach a file that was kept for a case. A task that `by` works on is
    /// one of the case from then on.
    pub async fn attach_case_file(
        &self,
        case: Uuid,
        file: &Asset,
        by: &Doer,
    ) -> StoreResult<CaseAttachment> {
        let company = file.company_id;
        let at = &file.created_at;
        let mut tx = self.begin_write().await?;
        require_open_run_on(&mut tx, company, by, self.sqlite).await?;
        let found = sqlx::query("SELECT id FROM cases WHERE id = ? AND company_id = ?")
            .bind(case.to_string())
            .bind(company.to_string())
            .fetch_optional(&mut *tx)
            .await?;
        if found.is_none() {
            return Err(StoreError::NotFound(format!("case {case}")));
        }
        insert_asset_on(&mut tx, file).await?;
        let made = CaseAttachment {
            id: new_id(),
            case,
            attached_at: at.clone(),
            changed_at: at.clone(),
            file: file.clone(),
        };
        sqlx::query(
            "INSERT INTO case_attachments (id, company_id, case_id, asset_id, created_at, \
               updated_at) VALUES (?, ?, ?, ?, ?, ?)",
        )
        .bind(made.id.to_string())
        .bind(company.to_string())
        .bind(case.to_string())
        .bind(file.id.to_string())
        .bind(at.clone())
        .bind(at.clone())
        .execute(&mut *tx)
        .await?;
        let what = Happening {
            company,
            case,
            kind: "attachment_added",
            about: json!({
                "attachmentId": made.id,
                "assetId": file.id,
                "originalFilename": file.original_filename,
            }),
            at,
        };
        note_on(&mut tx, &what, by).await?;
        if let Some(run) = by.run {
            link_task_of_run_on(&mut tx, (company, case, run), by, at).await?;
        }
        tx.commit().await?;
        Ok(made)
    }
}
