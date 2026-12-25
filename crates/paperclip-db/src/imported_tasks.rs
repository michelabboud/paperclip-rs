//! What tasks of a package have besides their texts, and those that repeat (P82;
//! TS `services/company-portability.ts`). All of it is written in the same
//! change as the tasks.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::str::FromStr;

use paperclip_domain::{IssuePriority, new_id};
use serde_json::{Map, Value, json};
use sqlx::AnyConnection;
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;
use uuid::Uuid;

use super::assets::{Asset, insert_asset_on};
use super::routine_changes::{NewRoutine, default_person_on, insert_routine_on};
use super::routine_revisions::{NewRoutineTrigger, append_on, insert_trigger_on};
use super::{IssueCreator, StoreError, StoreResult, text};

const LABEL_COLOR: &str = "#6366f1";

/// What goes with the tasks of a package.
#[derive(Debug, Clone, Copy)]
pub struct TaskParts<'a> {
    /// The colors of labels by their names, if the package says any.
    pub colors: &'a BTreeMap<String, String>,
    /// The files that documents are read from.
    pub files: &'a Map<String, Value>,
    pub by: &'a IssueCreator,
    /// In whose inbox the tasks are not new.
    pub reader: &'a str,
    /// Files that were kept for the import.
    pub assets: &'a [Asset],
    /// Which of those is the logo of the company.
    pub logo: Option<Uuid>,
}

/// Note the files, before anything names them.
pub(crate) async fn put_files_on(
    conn: &mut AnyConnection,
    company: Uuid,
    parts: &TaskParts<'_>,
    stamp: &str,
) -> StoreResult<()> {
    for asset in parts.assets {
        insert_asset_on(conn, asset).await?;
    }
    if let Some(logo) = parts.logo {
        sqlx::query(
            "INSERT INTO company_logos (id, company_id, asset_id, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?)",
        )
        .bind(new_id().to_string())
        .bind(company.to_string())
        .bind(logo.to_string())
        .bind(stamp.to_owned())
        .bind(stamp.to_owned())
        .execute(&mut *conn)
        .await?;
    }
    Ok(())
}

/// Writes them for one task after another.
pub(crate) struct Contents<'a> {
    parts: TaskParts<'a>,
    company: Uuid,
    stamp: String,
    /// The labels of the company by name, with their ids and colors.
    labels: HashMap<String, (String, String)>,
    label_ids: HashSet<String>,
    /// Those that look different here.
    kept: BTreeSet<String>,
    monitors: usize,
    warnings: Vec<String>,
}

fn items<'v>(input: &'v Value, key: &str) -> impl Iterator<Item = &'v Value> {
    input[key].as_array().into_iter().flatten()
}

fn said(input: &Value, key: &str) -> Option<String> {
    input[key].as_str().map(str::to_owned)
}

impl<'a> Contents<'a> {
    pub(crate) async fn of(
        conn: &mut AnyConnection,
        company: Uuid,
        parts: TaskParts<'a>,
        stamp: &str,
    ) -> StoreResult<Self> {
        let rows = sqlx::query("SELECT id, name, color FROM labels WHERE company_id = ?")
            .bind(company.to_string())
            .fetch_all(&mut *conn)
            .await?;
        let (mut labels, mut label_ids) = (HashMap::new(), HashSet::new());
        for row in &rows {
            let id = text(row, "id")?;
            label_ids.insert(id.clone());
            labels.insert(text(row, "name")?, (id, text(row, "color")?));
        }
        Ok(Self {
            parts,
            company,
            stamp: stamp.to_owned(),
            labels,
            label_ids,
            kept: BTreeSet::new(),
            monitors: 0,
            warnings: Vec::new(),
        })
    }

    /// The label of this name: the one that is there, or a new one.
    async fn label(&mut self, conn: &mut AnyConnection, name: &str) -> StoreResult<String> {
        let color = self.parts.colors.get(name);
        if let Some((id, has)) = self.labels.get(name) {
            if color.is_some_and(|color| !color.eq_ignore_ascii_case(has)) {
                self.kept.insert(name.to_owned());
            }
            return Ok(id.clone());
        }
        let color = color.map_or(LABEL_COLOR, String::as_str).to_owned();
        let id = new_id().to_string();
        sqlx::query(
            "INSERT INTO labels (id, company_id, name, color, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, ?)",
        )
        .bind(id.clone())
        .bind(self.company.to_string())
        .bind(name.to_owned())
        .bind(color.clone())
        .bind(self.stamp.clone())
        .bind(self.stamp.clone())
        .execute(&mut *conn)
        .await?;
        self.labels.insert(name.to_owned(), (id.clone(), color));
        Ok(id)
    }

    async fn put_labels(
        &mut self,
        conn: &mut AnyConnection,
        task: &str,
        input: &Value,
    ) -> StoreResult<()> {
        let mut ids = BTreeSet::new();
        for name in items(input, "label_names").filter_map(Value::as_str) {
            ids.insert(self.label(conn, name).await?);
        }
        // Older packages have ids instead, which only mean something at home.
        let mut unknown = 0;
        for id in items(input, "label_ids").filter_map(Value::as_str) {
            if self.label_ids.contains(id) {
                ids.insert(id.to_owned());
            } else {
                unknown += 1;
            }
        }
        if unknown > 0 {
            let slug = input["slug"].as_str().unwrap_or_default();
            self.warnings.push(format!(
                "Task {slug} lost {unknown} of its labels, as the package only has ids of them that are unknown here."
            ));
        }
        for id in ids {
            sqlx::query(
                "INSERT INTO issue_labels (issue_id, label_id, company_id, created_at) \
                 VALUES (?, ?, ?, ?)",
            )
            .bind(task.to_owned())
            .bind(id)
            .bind(self.company.to_string())
            .bind(self.stamp.clone())
            .execute(&mut *conn)
            .await?;
        }
        Ok(())
    }

    async fn put_document(
        &self,
        conn: &mut AnyConnection,
        task: &str,
        said_of: &Value,
    ) -> StoreResult<()> {
        let path = said_of["path"].as_str().unwrap_or_default();
        let body = self.parts.files.get(path).and_then(Value::as_str);
        let body = body.ok_or_else(|| {
            StoreError::InvalidData("document".to_owned(), format!("there is no file {path}"))
        })?;
        let body = body.replace("\r\n", "\n");
        let title = said(said_of, "title");
        let (document, revision) = (new_id().to_string(), new_id().to_string());
        let company = self.company.to_string();
        let person = self.parts.by.user_id.clone();
        sqlx::query(
            "INSERT INTO documents (id, company_id, title, format, latest_body, \
             latest_revision_id, latest_revision_number, created_by_user_id, \
             updated_by_user_id, created_at, updated_at) \
             VALUES (?, ?, ?, 'markdown', ?, ?, 1, ?, ?, ?, ?)",
        )
        .bind(document.clone())
        .bind(company.clone())
        .bind(title.clone())
        .bind(body.clone())
        .bind(revision.clone())
        .bind(person.clone())
        .bind(person.clone())
        .bind(self.stamp.clone())
        .bind(self.stamp.clone())
        .execute(&mut *conn)
        .await?;
        sqlx::query(
            "INSERT INTO document_revisions (id, company_id, document_id, revision_number, \
             title, format, body, created_by_user_id, created_at) \
             VALUES (?, ?, ?, 1, ?, 'markdown', ?, ?, ?)",
        )
        .bind(revision)
        .bind(company.clone())
        .bind(document.clone())
        .bind(title)
        .bind(body)
        .bind(person)
        .bind(self.stamp.clone())
        .execute(&mut *conn)
        .await?;
        sqlx::query(
            "INSERT INTO issue_documents (id, company_id, issue_id, document_id, key, \
             created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(new_id().to_string())
        .bind(company)
        .bind(task.to_owned())
        .bind(document)
        .bind(said(said_of, "key"))
        .bind(self.stamp.clone())
        .bind(self.stamp.clone())
        .execute(&mut *conn)
        .await?;
        Ok(())
    }

    async fn put_attachment(
        &self,
        conn: &mut AnyConnection,
        task: &str,
        file: &Value,
    ) -> StoreResult<()> {
        let comment = said(file, "comment_id");
        let is_of_task = i64::from(comment.is_none());
        sqlx::query(
            "INSERT INTO issue_attachments (id, company_id, issue_id, asset_id, \
             issue_comment_id, issue_level, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(said(file, "id"))
        .bind(self.company.to_string())
        .bind(task.to_owned())
        .bind(said(file, "asset_id"))
        .bind(comment)
        .bind(is_of_task)
        .bind(self.stamp.clone())
        .bind(self.stamp.clone())
        .execute(&mut *conn)
        .await?;
        Ok(())
    }

    /// Its fields were checked as those that somebody sends.
    async fn put_product(
        &self,
        conn: &mut AnyConnection,
        task: &str,
        product: &Value,
    ) -> StoreResult<()> {
        let metadata = &product["metadata"];
        sqlx::query(
            "INSERT INTO issue_work_products (id, company_id, issue_id, project_id, type, \
             provider, external_id, title, url, status, review_state, is_primary, \
             health_status, summary, metadata, created_at, updated_at) \
             VALUES (?, ?, ?, (SELECT project_id FROM issues WHERE id = ?), \
               ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(new_id().to_string())
        .bind(self.company.to_string())
        .bind(task.to_owned())
        .bind(task.to_owned())
        .bind(said(product, "type"))
        .bind(said(product, "provider"))
        .bind(said(product, "externalId"))
        .bind(said(product, "title"))
        .bind(said(product, "url"))
        .bind(said(product, "status"))
        .bind(said(product, "reviewState"))
        .bind(i64::from(product["isPrimary"] == true))
        .bind(said(product, "healthStatus"))
        .bind(said(product, "summary"))
        .bind(metadata.is_object().then(|| metadata.to_string()))
        .bind(self.stamp.clone())
        .bind(self.stamp.clone())
        .execute(&mut *conn)
        .await?;
        Ok(())
    }

    /// Write what a new task has.
    pub(crate) async fn put(
        &mut self,
        conn: &mut AnyConnection,
        task: Uuid,
        input: &Value,
    ) -> StoreResult<()> {
        let task = task.to_string();
        self.put_labels(conn, &task, input).await?;
        for document in items(input, "documents") {
            self.put_document(conn, &task, document).await?;
        }
        for file in items(input, "attachments") {
            self.put_attachment(conn, &task, file).await?;
        }
        for product in items(input, "work_products") {
            self.put_product(conn, &task, product).await?;
        }
        let monitor = &input["monitor"];
        if monitor.is_object() {
            // Nobody looks before somebody here wants it.
            sqlx::query(
                "INSERT INTO task_monitors (issue_id, company_id, status, notes, scheduled_by, \
                 cleared_at, clear_reason) VALUES (?, ?, 'cleared', ?, ?, ?, 'imported')",
            )
            .bind(task.clone())
            .bind(self.company.to_string())
            .bind(said(monitor, "notes"))
            .bind(said(monitor, "scheduled_by"))
            .bind(self.stamp.clone())
            .execute(&mut *conn)
            .await?;
            self.monitors += 1;
        }
        // What was done elsewhere is no news. It comes back with what happens next.
        sqlx::query(
            "INSERT INTO issue_inbox_archives (id, company_id, issue_id, user_id, \
             archived_by_actor_type, archived_at, created_at, updated_at) \
             VALUES (?, ?, ?, ?, 'user', ?, ?, ?)",
        )
        .bind(new_id().to_string())
        .bind(self.company.to_string())
        .bind(task)
        .bind(self.parts.reader.to_owned())
        .bind(self.stamp.clone())
        .bind(self.stamp.clone())
        .bind(self.stamp.clone())
        .execute(&mut *conn)
        .await?;
        Ok(())
    }

    /// Make a routine of a task that repeats. Its rules and times were checked
    /// before. Without somebody to do it, it waits.
    pub(crate) async fn put_routine(
        &mut self,
        conn: &mut AnyConnection,
        input: &Value,
        (project, assignee): (Option<Uuid>, Option<Uuid>),
    ) -> StoreResult<Value> {
        let (routine, slug) = (&input["routine"], &input["slug"]);
        let title = input["title"].as_str().unwrap_or_default();
        if let (Some(wanted), None) = (input["project_manifest_slug"].as_str(), project) {
            let slug = slug.as_str().unwrap_or_default();
            self.warnings.push(format!(
                "Recurring task {slug} references project {wanted}, which was not imported; the routine was created without a project."
            ));
        }
        let status = match routine["status"].as_str() {
            Some("active") | None if assignee.is_none() => "paused",
            Some(status) => status,
            None => "active",
        };
        let priority = input["priority"].as_str();
        let priority = priority.and_then(|priority| IssuePriority::from_str(priority).ok());
        let variables: Vec<Value> = items(routine, "variables").cloned().collect();
        let of = |key: &str| routine[key].as_str().unwrap_or_default();
        let new = NewRoutine {
            company_id: self.company,
            title,
            description: input["description"].as_str(),
            project_id: project,
            goal_id: None,
            parent_issue_id: None,
            assignee_agent_id: assignee,
            priority: priority.unwrap_or(IssuePriority::Medium),
            status,
            folder_id: None,
            concurrency_policy: of("concurrency_policy"),
            catch_up_policy: of("catch_up_policy"),
            activity_gate_policy: "always",
            activity_gate_scope: "company",
            variables: &variables,
            env: None,
        };
        let by = self.parts.by;
        let person = default_person_on(conn, self.company, None, by).await?;
        let id = insert_routine_on(conn, &new, person, by).await?;
        for trigger in items(routine, "triggers") {
            let next = trigger["next_run_at"].as_str().unwrap_or_default();
            let next = OffsetDateTime::parse(next, &Rfc3339).map_err(|err| {
                StoreError::InvalidData("next_run_at".to_owned(), err.to_string())
            })?;
            let new = NewRoutineTrigger {
                kind: "schedule",
                label: trigger["label"].as_str(),
                disabled: trigger["enabled"] == false,
                cron_expression: trigger["cron_expression"].as_str(),
                timezone: trigger["timezone"].as_str(),
                next_run_at: Some(next),
                ..NewRoutineTrigger::default()
            };
            insert_trigger_on(conn, self.company, id, &new, by).await?;
        }
        if items(routine, "triggers").next().is_some() {
            append_on(conn, id, by, "Created schedule triggers").await?;
        }
        Ok(json!({
            "slug": slug, "id": id, "action": "created", "title": title, "status": status,
        }))
    }

    /// What whoever brought it in should know.
    pub(crate) fn warnings(mut self) -> Vec<String> {
        if !self.kept.is_empty() {
            let names: Vec<String> = self.kept.into_iter().collect();
            self.warnings.push(format!(
                "These labels keep the color that they have here: {}.",
                names.join(", ")
            ));
        }
        if self.monitors > 0 {
            self.warnings.push(format!(
                "Nobody looks for {} tasks that were waiting for something outside. Turn that on again where it is needed.",
                self.monitors
            ));
        }
        self.warnings
    }
}
