//! The files of cases (W2-09; TS `routes/cases.ts`, the attachment part).
//! They are read as any uploaded file, by `GET /api/assets/{id}/content`.
//! Plan: `docs/plans/parity/w2-09-case-attachments.md`.

use axum::Json;
use axum::extract::multipart::{Multipart, MultipartRejection};
use axum::extract::{DefaultBodyLimit, Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use paperclip_db::StoreError;
use serde_json::json;

use crate::AppState;
use crate::auth::Actor;
use crate::error::ApiError;
use crate::routes_assets::{doer, read_form, stored, upload_limit};
use crate::routes_cases::{LoadedCase, assert_case_write_trusted, assert_enabled, load_case};
use crate::services::agent_files::to_the_end;
use crate::services::storage::Storage;

/// `most` is how large a file may be.
pub fn routes(most: u64) -> axum::Router<AppState> {
    axum::Router::new()
        .route("/api/cases/{id}/attachments", post(attach))
        .layer(DefaultBodyLimit::max(upload_limit(most)))
}

/// A case that the caller may change.
async fn writable(state: &AppState, actor: &Actor, case: &str) -> Result<LoadedCase, ApiError> {
    let case = load_case(state, actor, case).await?;
    assert_case_write_trusted(state, actor, &case).await?;
    Ok(case)
}

async fn attach(
    State(state): State<AppState>,
    actor: Actor,
    Path(case): Path<String>,
    form: Result<Multipart, MultipartRejection>,
) -> Result<Response, ApiError> {
    assert_enabled(&state).await?;
    let id = writable(&state, &actor, &case).await?.case_id;
    Storage::of(&state.config)?;
    let mut upload = read_form(form, state.config.attachment_max_bytes, "Attachment").await?;
    if upload.kind.is_empty() {
        upload.kind = "application/octet-stream".to_owned();
    }
    if upload.bytes.is_empty() {
        return Err(ApiError::validation("Attachment is empty"));
    }
    // An upload takes its time, in which the caller may have lost the case.
    let company = writable(&state, &actor, &id.to_string()).await?.company_id;
    let made = to_the_end(async move {
        let space = format!("cases/{id}");
        let file = stored(&state, &actor, company, &space, upload).await?;
        let made = state.store.attach_case_file(id, &file, &doer(&actor)).await;
        // After an error of the database it may be noted all the same.
        if let Err(err) = &made
            && !matches!(err, StoreError::Database(_))
        {
            let storage = Storage::of(&state.config)?;
            storage.forget(company, &file.object_key).await;
        }
        Ok(made?)
    });
    let made = made.await?;
    let mut shown = made.shown()?;
    shown["companyId"] = json!(company);
    shown["caseId"] = json!(id);
    shown["assetId"] = json!(made.file.id);
    Ok((StatusCode::CREATED, Json(shown)).into_response())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::routes_assets::tests::{PNG, asked, form, told};
    use crate::routes_issues::board_user_id;
    use crate::routes_summary_slots::tests::{World, id_in, status_of};
    use serde_json::Value;
    use uuid::Uuid;

    const NAMED: (&str, &str, &[u8]) = ("a.png", "image/png", PNG);

    impl World {
        async fn new_case(&self, name: &str) -> Uuid {
            let on = json!({ "enableCases": true });
            let store = &self.state.store;
            store.set_instance_experimental(&on).await.unwrap();
            let id = Uuid::now_v7();
            self.run(
                "INSERT INTO cases (id, company_id, case_number, identifier, case_type, key, \
                   title, created_at, updated_at) \
                 VALUES (?, ?, (SELECT COUNT(*) + 1 FROM cases), ?, 'lead', ?, 'Case', \
                   '2026-12-25T00:00:00.000Z', '2026-12-25T00:00:00.000Z')",
                &[&id.to_string(), &self.company.to_string(), name, name],
            )
            .await;
            id
        }

        async fn pins(
            &self,
            by: &Actor,
            case: &str,
            (name, kind, bytes): (&str, &str, &[u8]),
        ) -> Result<Value, ApiError> {
            let form = form(name, kind, bytes, &[]).await;
            let at = Path(case.to_owned());
            let answer = attach(State(self.state.clone()), by.clone(), at, form).await?;
            let (status, _, body) = told(answer).await;
            assert_eq!(status, 201);
            Ok(serde_json::from_slice(&body).unwrap())
        }

        /// What the file answers to `by`.
        async fn file_answers(&self, by: &Actor, file: &Value) -> u16 {
            match self.fetches(by, file, None).await {
                Ok((status, _, _)) => status,
                Err(err) => status_of::<()>(Err(err)),
            }
        }

        pub(crate) async fn runs_on(&self, task: Uuid) -> Actor {
            let run = self.failed_run(self.writer, Some(task)).await;
            self.run(
                "UPDATE issues SET assignee_agent_id = ? WHERE id = ?",
                &[&self.writer.to_string(), &task.to_string()],
            )
            .await;
            self.run(
                "UPDATE heartbeat_runs SET status = 'running', finished_at = NULL",
                &[],
            )
            .await;
            self.agent_in(Some(run.parse().unwrap()))
        }
    }

    #[tokio::test]
    async fn a_case_has_files() {
        let w = World::new().await;
        let case = w.new_case("SUM-C1").await;
        // By its name too, and the answer is about the case itself.
        let file = w.pins(&w.ann, "sum-c1", NAMED).await.unwrap();
        assert_eq!(id_in(&file["caseId"]), case);
        assert_eq!(file["asset"]["id"], file["assetId"]);
        assert_eq!(file["asset"]["createdByUserId"], board_user_id(&w.ann));
        let key = file["asset"]["objectKey"].as_str().unwrap();
        assert!(key.starts_with(&format!("{}/cases/{case}/", w.company)));
        let store = &w.state.store;
        let path = format!("/api/cases/{case}");
        let app = crate::routes_cases::routes().with_state(w.state.clone());
        let (status, _, shown) = told(asked(app, "GET", &path, Vec::new()).await).await;
        assert_eq!(status, 200);
        let shown: Value = serde_json::from_slice(&shown).unwrap();
        let files = shown["attachments"].as_array().unwrap();
        assert_eq!(files.len(), 1);
        assert_eq!(files[0]["id"], file["id"]);
        assert_eq!(files[0]["asset"], file["asset"]);
        let events = store.list_case_events(case, 10).await.unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0]["kind"], "attachment_added");
        assert_eq!(events[0]["payload"]["attachmentId"], file["id"]);
        assert_eq!(events[0]["payload"]["originalFilename"], "a.png");
        assert_eq!(w.file_answers(&w.ben, &file).await, 200);

        let empty = ("a.png", "image/png", b"".as_slice());
        assert_eq!(status_of(w.pins(&w.ann, "SUM-C1", empty).await), 422);
        assert_eq!(status_of(w.pins(&w.ann, "SUM-C2", NAMED).await), 404);
        assert_eq!(status_of(w.pins(&w.viewer(), "SUM-C1", NAMED).await), 403);
        w.clean_disk().await;
    }

    #[tokio::test]
    async fn the_task_of_a_run_becomes_one_of_the_case() {
        let w = World::new().await;
        let case = w.new_case("SUM-C1").await;
        let task = w.task("Closed", "in_progress", &w.ann, true).await;
        let agent = w.runs_on(task).await;
        let file = w.pins(&agent, "SUM-C1", NAMED).await.unwrap();
        w.pins(&agent, "SUM-C1", NAMED).await.unwrap();
        assert_eq!(id_in(&file["asset"]["createdByAgentId"]), w.writer);
        let events = w.state.store.list_case_events(case, 10).await.unwrap();
        let linked = events
            .iter()
            .filter(|event| event["kind"] == "issue_linked");
        let linked = linked.collect::<Vec<_>>();
        assert_eq!(linked.len(), 1);
        assert_eq!(id_in(&linked[0]["payload"]["issueId"]), task);
        assert_eq!(linked[0]["payload"]["autoLinked"], true);

        // With a task of Ann alone the case is hers, and so are its files.
        assert_eq!(w.file_answers(&w.ann, &file).await, 200);
        assert_eq!(w.file_answers(&w.ben, &file).await, 404);
        assert_eq!(status_of(w.pins(&w.ben, "SUM-C1", NAMED).await), 404);
        w.clean_disk().await;
    }

    #[tokio::test]
    async fn a_file_stays_as_private_as_its_case() {
        let w = World::new().await;
        w.new_case("SUM-C1").await;
        let file = w.pins(&w.ann, "SUM-C1", NAMED).await.unwrap();
        // The case takes it no more, but its key still says whose it was.
        w.run("DELETE FROM case_attachments", &[]).await;
        assert_eq!(w.file_answers(&w.ben, &file).await, 200);
        w.run("DELETE FROM cases", &[]).await;
        assert_eq!(w.file_answers(&w.ben, &file).await, 404);
        w.clean_disk().await;
    }

    #[tokio::test]
    async fn without_cases_there_is_nothing_to_attach_to() {
        let w = World::new().await;
        w.new_case("SUM-C1").await;
        let off = json!({ "enableCases": false });
        let store = &w.state.store;
        store.set_instance_experimental(&off).await.unwrap();
        assert_eq!(status_of(w.pins(&w.ann, "SUM-C1", NAMED).await), 404);
    }

    /// How many files are kept below a folder.
    fn kept_in(folder: &std::path::Path) -> usize {
        let Ok(entries) = std::fs::read_dir(folder) else {
            return 0;
        };
        let count = |entry: std::io::Result<std::fs::DirEntry>| {
            let path = entry.unwrap().path();
            if path.is_dir() { kept_in(&path) } else { 1 }
        };
        entries.map(count).sum()
    }

    #[tokio::test]
    async fn who_may_not_write_leaves_no_file() {
        let w = World::new().await;
        let case = w.new_case("SUM-C1").await;
        let task = w.task("Work", "in_progress", &w.ann, false).await;
        let agent = w.runs_on(task).await;
        let folder = w.state.config.storage_dir.clone().unwrap();
        // It was cancelled while it sent the file.
        w.run("UPDATE heartbeat_runs SET status = 'cancelled'", &[])
            .await;
        assert_eq!(status_of(w.pins(&agent, "SUM-C1", NAMED).await), 409);
        assert_eq!(kept_in(&folder), 0);
        w.run("UPDATE heartbeat_runs SET status = 'running'", &[])
            .await;
        let file = w.pins(&agent, "SUM-C1", NAMED).await.unwrap();
        assert_eq!(kept_in(&folder), 1);
        assert_eq!(w.file_answers(&agent, &file).await, 200);
        w.distrust().await;
        assert_eq!(status_of(w.pins(&agent, "SUM-C1", NAMED).await), 403);
        assert_eq!(w.file_answers(&agent, &file).await, 404);
        let store = &w.state.store;
        assert_eq!(store.case_files(w.company, case).await.unwrap().len(), 1);
        w.clean_disk().await;
    }

    #[tokio::test]
    async fn a_file_is_for_the_readers_of_all_its_cases() {
        let w = World::new().await;
        let case = w.new_case("SUM-C1").await;
        // Its key does not say that it is of a case.
        let logo = w.puts(&w.ann, None, NAMED).await.unwrap();
        w.run(
            "INSERT INTO case_attachments (id, company_id, case_id, asset_id, created_at, \
             updated_at) VALUES ('t', ?, ?, ?, 'x', 'x')",
            &[
                &w.company.to_string(),
                &case.to_string(),
                logo["assetId"].as_str().unwrap(),
            ],
        )
        .await;
        assert_eq!(w.file_answers(&w.ben, &logo).await, 200);
        let change = paperclip_db::assets::Branding {
            logo: Some(Some(id_in(&logo["assetId"]))),
            ..Default::default()
        };
        let by = doer(&w.ann);
        let store = &w.state.store;
        let details = json!({});
        let changed = store.rebrand_company(w.company, &change, &by, &details);
        assert!(matches!(changed.await, Err(StoreError::Conflict(_))));
        let closed = w.task("Closed", "todo", &w.ann, true).await;
        w.run(
            "INSERT INTO case_access_sources (id, company_id, case_id, source_kind, source_id, \
             created_at) VALUES ('s', ?, ?, 'issue', ?, 'x')",
            &[
                &w.company.to_string(),
                &case.to_string(),
                &closed.to_string(),
            ],
        )
        .await;
        assert_eq!(w.file_answers(&w.ann, &logo).await, 200);
        assert_eq!(w.file_answers(&w.ben, &logo).await, 404);
        w.clean_disk().await;
    }
}
