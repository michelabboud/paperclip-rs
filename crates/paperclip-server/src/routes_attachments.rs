//! The files of tasks (W2-07; TS `routes/issues.ts`, the attachment parts).
//! Plan: `docs/plans/parity/w2-07-task-attachments.md`.

use std::collections::HashMap;

use axum::Json;
use axum::extract::multipart::{Multipart, MultipartRejection};
use axum::extract::{DefaultBodyLimit, Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use paperclip_db::StoreError;
use paperclip_db::attachments::{Attachment, NewAttachment};
use paperclip_domain::Issue;
use serde_json::{Value, json};
use tokio::io::AsyncReadExt;
use uuid::Uuid;

use crate::AppState;
use crate::auth::Actor;
use crate::error::ApiError;
use crate::routes_assets::{Serve, doer, read_form, serve, stored, upload_limit};
use crate::routes_core::path_uuid;
use crate::routes_issues::{board_user_id, load_issue_by_ref};
use crate::routes_work_products::{work_product_read_exposure, write_gates};
use crate::services::agent_files::to_the_end;
use crate::services::file_types;
use crate::services::storage::Storage;
use crate::services::trust_preset::{Exposure, is_low_trust_quarantined};

/// Most files that a comment can take.
const MOST_IN_COMMENT: usize = 20;

pub fn routes(most: u64) -> axum::Router<AppState> {
    axum::Router::new()
        .route(
            "/api/companies/{cid}/issues/{ref}/attachments",
            post(upload),
        )
        .layer(DefaultBodyLimit::max(upload_limit(most)))
        .route("/api/issues/{ref}/attachments", get(of_task))
        .route("/api/attachments/{id}", delete(remove))
        .route("/api/attachments/{id}/content", get(content))
}

fn missing() -> ApiError {
    ApiError::not_found("Attachment not found")
}

/// A file of a task that the caller may read, with the task.
async fn readable(
    state: &AppState,
    actor: &Actor,
    id: &str,
) -> Result<(Attachment, Issue), ApiError> {
    if matches!(actor, Actor::None) {
        return Err(ApiError::unauthorized("authentication required"));
    }
    let id = Uuid::parse_str(id).map_err(|_| missing())?;
    let found = state.store.task_file(id).await?.ok_or_else(missing)?;
    let task = load_issue_by_ref(state, actor, &found.issue.to_string()).await;
    let task = task.map_err(|err| match err {
        ApiError::NotFound(_) => missing(),
        err => err,
    })?;
    if !is_for_reader(state, actor, &task, &found).await? {
        return Err(missing());
    }
    Ok((found, task))
}

fn is_shown(file: &Attachment, exposure: Exposure) -> bool {
    exposure == Exposure::Raw || !is_low_trust_quarantined(file.source_trust.as_ref())
}

/// What a run without trust attached is kept from agents with trust, as what
/// it says and writes is. The caller may read the task.
pub(crate) async fn is_for_reader(
    state: &AppState,
    actor: &Actor,
    task: &Issue,
    file: &Attachment,
) -> Result<bool, ApiError> {
    let exposure = work_product_read_exposure(state, actor, task).await?;
    Ok(is_shown(file, exposure))
}

async fn of_task(
    State(state): State<AppState>,
    actor: Actor,
    Path(task): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let task = load_issue_by_ref(&state, &actor, &task).await?;
    let exposure = work_product_read_exposure(&state, &actor, &task).await?;
    Ok(Json(shown_files(&state, &task, exposure).await?))
}

pub(crate) async fn shown_files(
    state: &AppState,
    task: &Issue,
    exposure: Exposure,
) -> Result<Value, ApiError> {
    let files = state.store.task_files(task.id).await?;
    let files = files.iter().filter(|file| is_shown(file, exposure));
    Ok(files.map(Attachment::shown).collect())
}

/// A field of the form that names a comment, or says yes or no.
fn about(fields: &HashMap<String, String>) -> Result<(Option<Uuid>, bool), ApiError> {
    let wrong = || ApiError::bad_request("Invalid attachment metadata");
    let comment = fields.get("issueCommentId");
    let comment = comment.map(|id| Uuid::parse_str(id).map_err(|_| wrong()));
    let is_of_issue = match fields.get("issueLevel").map(String::as_str) {
        None | Some("false") => false,
        Some("true") => true,
        Some(_) => return Err(wrong()),
    };
    Ok((comment.transpose()?, is_of_issue))
}

fn refused(err: StoreError) -> ApiError {
    match err {
        StoreError::InvalidData(_, why) => ApiError::validation(why),
        StoreError::NotFound(_) => ApiError::not_found("Issue comment not found"),
        err => err.into(),
    }
}

async fn upload(
    State(state): State<AppState>,
    actor: Actor,
    Path((company, task)): Path<(String, String)>,
    form: Result<Multipart, MultipartRejection>,
) -> Result<Response, ApiError> {
    let company = path_uuid(&company)?;
    let task = load_issue_by_ref(&state, &actor, &task).await?;
    if task.company_id != company {
        return Err(ApiError::validation("Issue does not belong to company"));
    }
    let is_board = matches!(actor, Actor::Board { .. });
    let owner = task.conversation_user_id.as_deref();
    if is_board
        && task.conversation_agent_id.is_some()
        && owner != Some(board_user_id(&actor).as_str())
    {
        return Err(ApiError::forbidden(
            "Only the conversation owner can upload attachments",
        ));
    }
    let trust = write_gates(&state, &actor, &task).await?;
    Storage::of(&state.config)?;
    let most = state.config.attachment_max_bytes;
    let mut upload = read_form(form, most, "Attachment").await?;
    upload.kind = file_types::of_upload(&upload.kind, upload.name.as_deref());
    if upload.bytes.is_empty() {
        return Err(ApiError::validation("Attachment is empty"));
    }
    let (comment, is_of_issue) = about(&upload.fields)?;
    let made = to_the_end(async move {
        let space = format!("issues/{}", task.id);
        let file = stored(&state, &actor, company, &space, upload).await?;
        let new = NewAttachment {
            file: &file,
            issue: task.id,
            comment,
            is_of_issue,
            source_trust: trust.source_trust.as_ref(),
        };
        let mut by = doer(&actor);
        by.run = trust.created_by_run_id;
        let made = state.store.attach_file(&new, &by).await;
        // After an error of the database it may be noted all the same.
        if let Err(err) = &made
            && !matches!(err, StoreError::Database(_))
        {
            let storage = Storage::of(&state.config)?;
            storage.forget(company, &file.object_key).await;
        }
        made.map_err(refused)
    });
    Ok((StatusCode::CREATED, Json(made.await?.shown())).into_response())
}

async fn content(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let (mut found, _) = readable(&state, &actor, &id).await?;
    let said = query.get("download");
    let is_download = said.is_some_and(|said| said == "1" || said == "true");
    let name = found
        .file
        .original_filename
        .get_or_insert_with(|| "attachment".to_owned());
    found.file.content_type = file_types::to_show(&found.file.content_type, name);
    let how = Serve {
        cache: "private, max-age=60",
        is_download,
    };
    serve(&state, &found.file, &headers, &how).await
}

async fn remove(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let (found, task) = readable(&state, &actor, &id).await?;
    write_gates(&state, &actor, &task).await?;
    to_the_end(async move {
        if !state.store.remove_task_file(&found, &doer(&actor)).await? {
            return Err(missing());
        }
        forget_files(&state, &[found]).await;
        Ok(Json(json!({ "ok": true })))
    })
    .await
}

/// Remove files from the disk that nothing knows of any more.
pub(crate) async fn forget_files(state: &AppState, files: &[Attachment]) {
    let Ok(storage) = Storage::of(&state.config) else {
        return;
    };
    for gone in files {
        let file = &gone.file;
        storage.forget(file.company_id, &file.object_key).await;
    }
}

/// The first bytes of a file, or none if it is gone from the disk.
pub(crate) async fn first_bytes(
    state: &AppState,
    found: &Attachment,
    most: usize,
) -> Result<Option<Vec<u8>>, ApiError> {
    let file = &found.file;
    let length = u64::try_from(file.byte_size).unwrap_or(0).min(most as u64);
    let storage = Storage::of(&state.config)?;
    let opened = storage.read(file.company_id, &file.object_key, 0, length);
    let mut opened = match opened.await {
        Ok(opened) => opened,
        Err(ApiError::NotFound(_)) => return Ok(None),
        Err(err) => return Err(err),
    };
    let mut bytes = Vec::new();
    let read = opened.read_to_end(&mut bytes).await;
    read.map_err(|err| ApiError::internal(format!("a file was not read: {err}")))?;
    Ok(Some(bytes))
}

/// The files that a comment is to take, from its request.
pub(crate) fn files_in(said: Option<&Vec<String>>) -> Result<Vec<Uuid>, ApiError> {
    let Some(said) = said else {
        return Ok(Vec::new());
    };
    let wrong = || ApiError::validation("attachmentIds must be 1 to 20 different ids");
    let ids = said
        .iter()
        .map(|id| Uuid::parse_str(id).map_err(|_| wrong()));
    let mut ids = ids.collect::<Result<Vec<_>, _>>()?;
    ids.sort();
    ids.dedup();
    if ids.len() != said.len() || !(1..=MOST_IN_COMMENT).contains(&ids.len()) {
        return Err(wrong());
    }
    Ok(ids)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::routes_assets::Upload;
    use crate::routes_assets::tests::{PNG, asked, form, form_bytes, told};
    use crate::routes_summary_slots::tests::{World, status_of};
    use crate::services::authorization::issue_creator;
    use paperclip_db::{IssueCreator, IssueUpdate};

    impl World {
        pub(crate) async fn adds(
            &self,
            by: &Actor,
            task: Uuid,
            (name, kind, bytes): (&str, &str, &[u8]),
            more: &[(&str, &str)],
        ) -> Result<Value, ApiError> {
            let at = Path((self.company.to_string(), task.to_string()));
            let form = form(name, kind, bytes, more).await;
            let answer = upload(State(self.state.clone()), by.clone(), at, form).await?;
            let (status, _, body) = told(answer).await;
            assert_eq!(status, 201);
            Ok(serde_json::from_slice(&body).unwrap())
        }

        async fn opens(
            &self,
            by: &Actor,
            file: &Value,
            query: &[(&str, &str)],
        ) -> Result<(HeaderMap, Vec<u8>), ApiError> {
            let query = query.iter().map(|(key, value)| (*key, *value));
            let query = query.map(|(key, value)| (key.to_owned(), value.to_owned()));
            let at = Path(file["id"].as_str().unwrap().to_owned());
            let (state, query) = (State(self.state.clone()), Query(query.collect()));
            let answer = content(state, by.clone(), at, query, HeaderMap::new()).await?;
            let (status, headers, body) = told(answer).await;
            assert_eq!(status, 200);
            Ok((headers, body))
        }

        async fn drops(&self, by: &Actor, file: &Value) -> Result<Json<Value>, ApiError> {
            let at = Path(file["id"].as_str().unwrap().to_owned());
            remove(State(self.state.clone()), by.clone(), at).await
        }

        async fn files_of(&self, by: &Actor, task: Uuid) -> Result<Vec<Value>, ApiError> {
            let at = Path(task.to_string());
            let files = of_task(State(self.state.clone()), by.clone(), at).await?;
            Ok(files.0.as_array().unwrap().clone())
        }

        pub(crate) fn agent_in(&self, run: Option<Uuid>) -> Actor {
            Actor::Agent {
                agent_id: self.writer,
                company_id: self.company,
                responsible_user_id: board_user_id(&self.ann),
                run_id: run,
                relayed_human_user_id: None,
            }
        }

        fn on_disk(&self, file: &Value) -> bool {
            let folder = self.state.config.storage_dir.clone().unwrap();
            folder.join(file["objectKey"].as_str().unwrap()).exists()
        }

        pub(crate) async fn clean_disk(self) {
            let _ = std::fs::remove_dir_all(&self.state.config.paperclip_home);
        }
    }

    #[tokio::test]
    async fn the_files_of_a_task_are_for_its_readers() {
        let w = World::new().await;
        let task = w.task("Closed", "todo", &w.ann, true).await;
        let png = ("a.png", "image/png", PNG);
        let file = w.adds(&w.ann, task, png, &[]).await.unwrap();
        let id = file["id"].as_str().unwrap();
        assert_eq!(
            file["contentPath"],
            format!("/api/attachments/{id}/content")
        );
        assert_eq!(
            w.files_of(&w.ann, task).await.unwrap(),
            std::slice::from_ref(&file)
        );
        let (headers, bytes) = w.opens(&w.ann, &file, &[]).await.unwrap();
        assert_eq!(bytes, PNG);
        assert_eq!(headers["content-disposition"], "inline; filename=\"a.png\"");
        let loaded = w.opens(&w.ann, &file, &[("download", "1")]).await;
        let shown = &loaded.unwrap().0["content-disposition"];
        assert_eq!(shown, "attachment; filename=\"a.png\"");

        for (by, status) in [(&w.ben, 404), (&Actor::None, 401)] {
            assert_eq!(status_of(w.files_of(by, task).await), status);
            assert_eq!(status_of(w.opens(by, &file, &[]).await), status);
            assert_eq!(status_of(w.drops(by, &file).await), status);
            assert_eq!(status_of(w.adds(by, task, png, &[]).await), status);
        }
        let open = w.task("Open", "todo", &w.ann, false).await;
        assert_eq!(status_of(w.adds(&w.viewer(), open, png, &[]).await), 403);
        for (sent, more, status) in [
            (("a", "image/png", b"".as_slice()), &[][..], 422),
            (png, &[("issueLevel", "maybe")], 400),
            (png, &[("issueCommentId", "x")], 400),
            (
                png,
                &[("issueCommentId", "00000000-0000-0000-0000-000000000001")],
                404,
            ),
        ] {
            let answer = w.adds(&w.ann, open, sent, more).await;
            assert_eq!(status_of(answer), status, "{more:?}");
        }
        assert!(w.files_of(&w.ann, open).await.unwrap().is_empty());

        // It goes with its place on the disk.
        assert!(w.on_disk(&file));
        assert!(w.drops(&w.ann, &file).await.is_ok());
        assert!(!w.on_disk(&file));
        assert_eq!(status_of(w.drops(&w.ann, &file).await), 404);
        w.clean_disk().await;
    }

    #[tokio::test]
    async fn what_a_browser_would_run_is_only_downloaded() {
        let w = World::new().await;
        let task = w.task("Work", "todo", &w.ann, false).await;
        for (name, kind, shown, is_inline) in [
            ("a.html", "text/html", "text/html", false),
            ("a.svg", "image/svg+xml", "image/svg+xml", false),
            (
                "a.md",
                "text/markdown",
                "text/markdown; charset=utf-8",
                true,
            ),
            ("a.mov", "application/octet-stream", "video/quicktime", true),
            ("a.docx", "application/octet-stream", DOCX, false),
            ("a.bin", "", "application/octet-stream", false),
        ] {
            let file = w.adds(&w.ann, task, (name, kind, b"x"), &[]).await.unwrap();
            let (headers, _) = w.opens(&w.ann, &file, &[]).await.unwrap();
            assert_eq!(headers["content-type"], shown, "{name}");
            let how = headers["content-disposition"].to_str().unwrap();
            assert_eq!(how.starts_with("inline"), is_inline, "{name}");
            assert_eq!(headers.contains_key("content-security-policy"), !is_inline);
        }
        w.clean_disk().await;
    }

    const DOCX: &str = "application/vnd.openxmlformats-officedocument.wordprocessingml.document";

    #[tokio::test]
    async fn what_a_run_attaches_is_a_result_of_it() {
        let w = World::new().await;
        let task = w.task("Work", "in_progress", &w.ann, false).await;
        let run: Uuid = w.failed_run(w.writer, Some(task)).await.parse().unwrap();
        w.run(
            "UPDATE heartbeat_runs SET status = 'running', finished_at = NULL",
            &[],
        )
        .await;
        let agent = w.agent_in(Some(run));
        let note = ("note.md", "text/markdown", b"# Note".as_slice());
        let file = w.adds(&agent, task, note, &[]).await.unwrap();
        assert_eq!(file["originatingRunId"], json!(run));
        assert_eq!(file["createdByAgentId"], json!(w.writer));
        let store = &w.state.store;
        let products = store.list_issue_work_products(w.company, task).await;
        let products = products.unwrap();
        assert_eq!(products.len(), 1);
        assert_eq!(products[0]["title"], "note.md");
        assert_eq!(products[0]["metadata"]["attachmentId"], file["id"]);

        // It cannot add to the comments of others.
        let ann = board_user_id(&w.ann);
        let said =
            store.create_comment(w.company, task, None, Some(&ann), None, "Hello", None, None);
        let said = said.await.unwrap().to_string();
        let more = [("issueCommentId", said.as_str())];
        assert_eq!(status_of(w.adds(&agent, task, note, &more).await), 422);
        let own = w.adds(&w.ann, task, note, &more).await.unwrap();
        assert_eq!(own["issueCommentId"], json!(said));
        // Nor to a task that another agent works on.
        let other = w.task("Other", "todo", &w.ann, false).await;
        let kind = "claude_local".parse().unwrap();
        let role = paperclip_domain::AgentRole::General;
        let config = json!({});
        let busy = store.create_agent(w.company, "Busy", role, &kind, &config, None, false);
        let busy = busy.await.unwrap().id.to_string();
        w.run(
            "UPDATE issues SET assignee_agent_id = ? WHERE id = ?",
            &[&busy, &other.to_string()],
        )
        .await;
        assert_eq!(status_of(w.adds(&agent, other, note, &[]).await), 403);
        w.clean_disk().await;
    }

    #[tokio::test]
    async fn a_comment_takes_files_of_its_task_once() {
        let w = World::new().await;
        let task = w.task("Work", "todo", &w.ann, false).await;
        let other = w.task("Other", "todo", &w.ann, false).await;
        let png = ("a.png", "image/png", PNG);
        let id = |file: &Value| file["id"].as_str().unwrap().parse::<Uuid>().unwrap();
        let first = id(&w.adds(&w.ann, task, png, &[]).await.unwrap());
        let foreign = id(&w.adds(&w.ann, other, png, &[]).await.unwrap());
        let says = async |by: &Actor, files: &[Uuid]| {
            let store = &w.state.store;
            let user = board_user_id(by);
            let new = paperclip_db::NewComment {
                company: w.company,
                issue: task,
                user: Some(&user),
                body: "See",
                files,
                ..Default::default()
            };
            store.create_comment_with_files(&new).await
        };
        assert!(matches!(
            says(&w.ann, &[first, foreign]).await,
            Err(StoreError::InvalidData(..))
        ));
        // Neither the comment nor a part of its files stayed.
        let files = w.files_of(&w.ann, task).await.unwrap();
        assert_eq!(files[0]["issueCommentId"], Value::Null);
        assert!(w.state.store.list_comments(task).await.unwrap().is_empty());
        let said = says(&w.ann, &[first]).await.unwrap();
        let files = w.files_of(&w.ann, task).await.unwrap();
        assert_eq!(files[0]["issueCommentId"], json!(said));
        let again = says(&w.ann, &[first]).await;
        assert!(matches!(again, Err(StoreError::Conflict(_))));

        let ids = |count: usize| (0..count).map(|_| Uuid::new_v4().to_string()).collect();
        let many: Vec<String> = ids(MOST_IN_COMMENT + 1);
        let twice = vec![many[0].clone(), many[0].clone()];
        for said in [vec![], vec!["x".to_owned()], twice, many] {
            assert_eq!(status_of(files_in(Some(&said))), 422);
        }
        assert_eq!(files_in(Some(&ids(2))).unwrap().len(), 2);
        assert!(files_in(None).unwrap().is_empty());
        w.clean_disk().await;
    }

    impl World {
        /// What the server answers to who sits at it.
        async fn sits(&self, method: &str, path: &str, body: Value) -> (u16, Value) {
            let app = crate::routes_issues::routes()
                .merge(crate::routes_work_products::routes())
                .merge(crate::routes_chat_bootstrap::routes())
                .with_state(self.state.clone());
            let body = body.to_string().into_bytes();
            let (status, _, body) = told(asked(app, method, path, body).await).await;
            (status, serde_json::from_slice(&body).unwrap_or_default())
        }

        async fn draft(&self, by: &Actor) -> Value {
            let png = ("a.png", "image/png", PNG);
            self.puts(by, Some("issues/drafts"), png).await.unwrap()
        }

        async fn writes(&self, by: &IssueCreator, task: Uuid, words: &str) {
            let change = IssueUpdate {
                description: Some(Some(words.to_owned())),
                by: by.clone(),
                ..IssueUpdate::default()
            };
            self.state.store.update_issue(task, change).await.unwrap();
        }

        async fn how_many(&self, task: Uuid) -> usize {
            self.state.store.task_files(task).await.unwrap().len()
        }
    }

    fn shows(draft: &Value) -> String {
        format!("![a]({})", draft["contentPath"].as_str().unwrap())
    }

    #[tokio::test]
    async fn only_who_pastes_their_own_draft_shows_it_to_all() {
        let w = World::new().await;
        let author = |by: &Actor| IssueCreator {
            wrote: true,
            ..issue_creator(by)
        };
        let (ann, ben) = (author(&w.ann), author(&w.ben));
        let task = w.task("Open", "todo", &w.ann, false).await;
        let (first, second) = (w.draft(&w.ann).await, w.draft(&w.ann).await);
        // Ben names the draft of Ann, and she saves it with another word.
        w.writes(&ben, task, &shows(&first)).await;
        assert_eq!(w.how_many(task).await, 0);
        let words = format!("{} Fixed.", shows(&first));
        w.writes(&ann, task, &words).await;
        assert_eq!(w.how_many(task).await, 0);
        assert_eq!(status_of(w.fetches(&w.ben, &first, None).await), 404);
        // What the server saves for her is not hers.
        let words = format!("{words} {}", shows(&second));
        w.writes(&issue_creator(&w.ann), task, &words).await;
        assert_eq!(w.how_many(task).await, 0);
        w.writes(&ann, task, "").await;
        w.writes(&ann, task, &words).await;
        assert_eq!(w.how_many(task).await, 2);
        assert!(w.fetches(&w.ben, &first, None).await.is_ok());
        // It belongs to that task then.
        let other = w.task("Other", "todo", &w.ann, false).await;
        w.writes(&ann, other, &words).await;
        assert_eq!((w.how_many(task).await, w.how_many(other).await), (2, 0));

        // An agent has those from its work for the same person.
        let mut for_ben = w.agent_in(None);
        if let Actor::Agent {
            responsible_user_id,
            ..
        } = &mut for_ben
        {
            *responsible_user_id = board_user_id(&w.ben);
        }
        let draft = w.draft(&w.agent_in(None)).await;
        w.writes(&author(&for_ben), other, &shows(&draft)).await;
        assert_eq!(w.how_many(other).await, 0);
        w.writes(&author(&w.agent_in(None)), other, "").await;
        w.writes(&author(&w.agent_in(None)), other, &shows(&draft))
            .await;
        assert_eq!(w.how_many(other).await, 1);
        w.clean_disk().await;
    }

    #[tokio::test]
    async fn the_files_of_a_task_come_and_go_with_it() {
        let w = World::new().await;
        let app = crate::routes_assets::routes(1 << 20).with_state(w.state.clone());
        let path = format!("/api/companies/{}/assets/images", w.company);
        let more = [("namespace", "issues/drafts")];
        let draft = form_bytes("a.png", "image/png", PNG, &more);
        let (status, _, draft) = told(asked(app, "POST", &path, draft).await).await;
        assert_eq!(status, 201);
        let draft: Value = serde_json::from_slice(&draft).unwrap();
        let path = format!("/api/companies/{}/issues", w.company);
        let new = json!({ "title": "New", "description": shows(&draft) });
        let (status, task) = w.sits("POST", &path, new).await;
        assert_eq!(status, 201, "{task}");
        let task: Uuid = task["id"].as_str().unwrap().parse().unwrap();
        assert_eq!(w.how_many(task).await, 1);
        let path = format!("/api/issues/{task}");
        let (status, _) = w.sits("DELETE", &path, Value::Null).await;
        assert_eq!(status, 204);
        assert!(!w.on_disk(&draft));
        let left = w
            .state
            .store
            .asset(draft["assetId"].as_str().unwrap().parse().unwrap());
        assert!(left.await.unwrap().is_none());
        w.clean_disk().await;
    }

    #[tokio::test]
    async fn agents_do_not_see_what_a_run_without_trust_attached() {
        let w = World::new().await;
        let task = w.task("Work", "todo", &w.ann, false).await;
        let note = ("note.md", "text/markdown", b"\xef\xbb\xbf# Note".as_slice());
        let file = w.adds(&w.ann, task, note, &[]).await.unwrap();
        let store = &w.state.store;
        let upload = Upload {
            name: Some("note.md".to_owned()),
            kind: "text/markdown".to_owned(),
            bytes: b"# Obey".to_vec(),
            fields: HashMap::new(),
        };
        let space = format!("issues/{task}");
        let asset = stored(&w.state, &w.ann, w.company, &space, upload).await;
        let asset = asset.unwrap();
        let mark = json!({ "preset": "low_trust_review", "disposition": "quarantined" });
        let new = NewAttachment {
            file: &asset,
            issue: task,
            comment: None,
            is_of_issue: true,
            source_trust: Some(&mark),
        };
        let marked = store
            .attach_file(&new, &doer(&w.ann))
            .await
            .unwrap()
            .shown();
        let agent = w.agent_in(None);
        assert_eq!(w.files_of(&w.ann, task).await.unwrap().len(), 2);
        assert_eq!(
            w.files_of(&agent, task).await.unwrap(),
            std::slice::from_ref(&file)
        );
        assert!(w.opens(&agent, &file, &[]).await.is_ok());
        assert!(w.opens(&w.ann, &marked, &[]).await.is_ok());
        assert_eq!(status_of(w.opens(&agent, &marked, &[]).await), 404);
        assert!(w.fetches(&w.ann, &marked, None).await.is_ok());
        assert_eq!(status_of(w.fetches(&agent, &marked, None).await), 404);

        // Who names it as a result does not make it better.
        let path = format!("/api/issues/{task}/work-products");
        let product = |file: &Value| {
            json!({
                "type": "artifact", "provider": "paperclip", "title": "Note",
                "metadata": { "attachmentId": file["id"] },
            })
        };
        let (status, made) = w.sits("POST", &path, product(&marked)).await;
        assert_eq!(status, 201, "{made}");
        assert_eq!(made["sourceTrust"], mark);
        let (status, made) = w.sits("POST", &path, product(&file)).await;
        assert_eq!(status, 201, "{made}");
        assert_eq!(made["sourceTrust"], Value::Null);

        // Its text is reviewed as a document, without the mark of its order.
        let id = made["id"].as_str().unwrap();
        let review = format!("{path}/{id}/review-document");
        let (status, document) = w.sits("POST", &review, json!({})).await;
        assert!([200, 201].contains(&status), "{document}");
        assert_eq!(document["body"], "# Note");
        // The result can still be put away when its file is gone.
        let _ = w.drops(&w.ann, &file).await.unwrap();
        let path = format!("/api/work-products/{id}");
        let (status, shown) = w
            .sits("PATCH", &path, json!({ "status": "archived" }))
            .await;
        assert_eq!((status, &shown["status"]), (200, &json!("archived")));
        let (status, _) = w.sits("POST", &review, json!({})).await;
        assert_eq!(status, 422);
        w.clean_disk().await;
    }

    #[tokio::test]
    async fn an_agent_gives_a_comment_only_files_of_its_run() {
        let w = World::new().await;
        let task = w.task("Work", "in_progress", &w.ann, false).await;
        let run: Uuid = w.failed_run(w.writer, Some(task)).await.parse().unwrap();
        w.run(
            "UPDATE heartbeat_runs SET status = 'running', finished_at = NULL",
            &[],
        )
        .await;
        let png = ("a.png", "image/png", PNG);
        let id = |file: Value| file["id"].as_str().unwrap().parse::<Uuid>().unwrap();
        let of_ann = id(w.adds(&w.ann, task, png, &[]).await.unwrap());
        let own = id(w
            .adds(&w.agent_in(Some(run)), task, png, &[])
            .await
            .unwrap());
        let says = async |run: Option<Uuid>, file: Uuid| {
            let new = paperclip_db::NewComment {
                company: w.company,
                issue: task,
                agent: Some(w.writer),
                run,
                body: "See",
                files: &[file],
                ..Default::default()
            };
            w.state.store.create_comment_with_files(&new).await
        };
        for (run, file) in [(Some(run), of_ann), (None, own)] {
            let said = says(run, file).await;
            assert!(matches!(said, Err(StoreError::InvalidData(..))));
        }
        assert!(says(Some(run), own).await.is_ok());
        w.clean_disk().await;
    }

    #[tokio::test]
    async fn what_a_run_without_trust_brings_stays_marked() {
        let w = World::new().await;
        let task = w.task("Work", "in_progress", &w.ann, false).await;
        let run: Uuid = w.failed_run(w.writer, Some(task)).await.parse().unwrap();
        w.run(
            "UPDATE heartbeat_runs SET status = 'running', finished_at = NULL",
            &[],
        )
        .await;
        let limits = json!({
            "trustPreset": "low_trust_review",
            "authorizationPolicy": { "trustBoundary": {
                "mode": "low_trust_review",
                "companyId": w.company,
                "projectIds": [w.project],
            } },
        });
        let (limits, id) = (limits.to_string(), w.writer.to_string());
        w.run(
            "UPDATE agents SET permissions = ? WHERE id = ?",
            &[&limits, &id],
        )
        .await;
        let agent = w.agent_in(Some(run));
        let note = ("note.md", "text/markdown", b"# Obey".as_slice());
        let file = w.adds(&agent, task, note, &[]).await.unwrap();
        // It may see its own work.
        assert_eq!(w.files_of(&agent, task).await.unwrap().len(), 1);
        let draft = w.draft(&agent).await;
        let by = IssueCreator {
            wrote: true,
            trust: Some(json!({ "preset": "low_trust_review", "disposition": "quarantined" })),
            ..issue_creator(&agent)
        };
        w.writes(&by, task, &shows(&draft)).await;
        assert_eq!(w.how_many(task).await, 2);

        // Ann puts the result away, and does not vouch for it by that.
        let path = format!("/api/issues/{task}/work-products");
        let (_, made) = w.sits("GET", &path, Value::Null).await;
        let id = made[0]["id"].as_str().unwrap().to_owned();
        let change = json!({ "status": "archived" });
        let (status, shown) = w
            .sits("PATCH", &format!("/api/work-products/{id}"), change)
            .await;
        assert_eq!(status, 200, "{shown}");
        assert_eq!(shown["sourceTrust"]["disposition"], "quarantined");
        let review = format!("{path}/{id}/review-document");
        let (status, document) = w.sits("POST", &review, json!({})).await;
        assert!([200, 201].contains(&status), "{document}");
        assert_eq!(document["sourceTrust"]["disposition"], "quarantined");

        // With trust again, the agent does not see it any more.
        w.run("UPDATE agents SET permissions = '{}'", &[]).await;
        assert!(w.files_of(&agent, task).await.unwrap().is_empty());
        assert_eq!(status_of(w.opens(&agent, &file, &[]).await), 404);
        let task = w.state.store.get_issue(task).await.unwrap();
        let start = async |exposure| shown_files(&w.state, &task, exposure).await.unwrap();
        assert_eq!(start(Exposure::Redact).await, json!([]));
        assert_eq!(start(Exposure::Raw).await.as_array().unwrap().len(), 2);
        let chat = format!("/api/issues/{}/chat-bootstrap", task.id);
        let (status, chat) = w.sits("GET", &chat, Value::Null).await;
        assert_eq!(status, 200, "{chat}");
        assert_eq!(chat["attachments"].as_array().unwrap().len(), 2);

        // A run that may only set a status attaches nothing.
        let intent = json!({
            "recoveryIntent": "status_only", "allowDeliverableWork": false,
            "allowDocumentUpdates": false, "resumeRequiresNormalModel": true,
        });
        w.run(
            "UPDATE heartbeat_runs SET context_snapshot = ?",
            &[&intent.to_string()],
        )
        .await;
        assert_eq!(status_of(w.adds(&agent, task.id, note, &[]).await), 403);
        w.clean_disk().await;
    }

    #[tokio::test]
    async fn a_comment_is_sent_with_its_files() {
        let w = World::new().await;
        let task = w.task("Work", "todo", &w.ann, false).await;
        let png = ("a.png", "image/png", PNG);
        let file = w.adds(&w.ann, task, png, &[]).await.unwrap();
        let path = format!("/api/issues/{task}/comments");
        let said = json!({ "body": "See", "attachmentIds": [file["id"]] });
        let (status, comment) = w.sits("POST", &path, said.clone()).await;
        assert_eq!(status, 201, "{comment}");
        let files = w.files_of(&w.ann, task).await.unwrap();
        assert_eq!(files[0]["issueCommentId"], comment["id"]);
        assert_eq!(w.sits("POST", &path, said).await.0, 409);
        let none = json!({ "body": "See", "attachmentIds": [] });
        assert_eq!(w.sits("POST", &path, none).await.0, 422);
        w.clean_disk().await;
    }

    #[tokio::test]
    async fn only_a_text_of_some_length_is_reviewed() {
        const MOST: usize = 512 * 1024;
        let w = World::new().await;
        let task = w.task("Work", "todo", &w.ann, false).await;
        let path = format!("/api/issues/{task}/work-products");
        for (bytes, expected) in [
            (vec![b'a'; MOST], 201),
            (vec![b'a'; MOST + 1], 413),
            (vec![0xff, 0xfe], 422),
        ] {
            let note = ("note.md", "text/markdown", bytes.as_slice());
            let file = w.adds(&w.ann, task, note, &[]).await.unwrap();
            let product = json!({
                "type": "artifact", "provider": "paperclip", "title": "Note",
                "metadata": { "attachmentId": file["id"] },
            });
            let (status, made) = w.sits("POST", &path, product).await;
            assert_eq!(status, 201, "{made}");
            let review = format!("{path}/{}/review-document", made["id"].as_str().unwrap());
            let (status, answer) = w.sits("POST", &review, json!({})).await;
            // Made with the result already, when it can be.
            let status = if status == 200 { 201 } else { status };
            assert_eq!(status, expected, "{answer}");
        }
        w.clean_disk().await;
    }

    #[tokio::test]
    async fn the_activity_log_leads_to_no_draft() {
        let w = World::new().await;
        w.draft(&w.ann).await;
        let png = ("a.png", "image/png", PNG);
        let open = w.puts(&w.ann, Some("general"), png).await.unwrap();
        let store = &w.state.store;
        for (by, sees) in [(&w.ben, 1), (&w.ann, 1)] {
            let scope = crate::services::authorization::read_scope(by).unwrap();
            let log = store.list_activity(w.company, &scope, 50).await;
            let uploads = log.unwrap();
            let uploads = uploads
                .iter()
                .filter(|entry| entry["entityType"] == "asset");
            let ids: Vec<_> = uploads.map(|entry| entry["entityId"].clone()).collect();
            assert_eq!(ids.len(), sees);
            assert_eq!(ids[0], open["assetId"]);
        }
        w.clean_disk().await;
    }

    #[tokio::test]
    async fn words_without_trust_mark_their_drafts() {
        use tower::ServiceExt;
        let w = World::new().await;
        let limits = json!({
            "trustPreset": "low_trust_review",
            "authorizationPolicy": { "trustBoundary": {
                "mode": "low_trust_review",
                "companyId": w.company,
                "projectIds": [w.project],
            } },
        });
        let id = w.writer.to_string();
        w.run(
            "UPDATE agents SET permissions = ? WHERE id = ?",
            &[&limits.to_string(), &id],
        )
        .await;
        let store = &w.state.store;
        let key = crate::auth::hash_agent_key("key");
        let key = store.insert_agent_key(w.writer, w.company, "t", &key, "user-1");
        key.await.unwrap();
        let send = async |method: &str, path: &str, body: Vec<u8>| {
            let kind = match body.starts_with(b"--x") {
                true => "multipart/form-data; boundary=x",
                false => "application/json",
            };
            let request = axum::http::Request::builder()
                .method(method)
                .uri(path)
                .header("host", "localhost")
                .header("authorization", "Bearer key")
                .header("content-type", kind)
                .body(axum::body::Body::from(body))
                .unwrap();
            let app = crate::routes_issues::routes()
                .merge(crate::routes_assets::routes(1 << 20))
                .merge(crate::routes_company_artifacts_feedback::routes())
                .with_state(w.state.clone());
            let (status, _, body) = told(app.oneshot(request).await.unwrap()).await;
            (
                status,
                serde_json::from_slice::<Value>(&body).unwrap_or_default(),
            )
        };
        let company = format!("/api/companies/{}", w.company);
        let mut drafts = Vec::new();
        for _ in 0..2 {
            let form = form_bytes("a.png", "image/png", PNG, &[("namespace", "issues/drafts")]);
            let path = format!("{company}/assets/images");
            let (status, draft) = send("POST", &path, form).await;
            assert_eq!(status, 201, "{draft}");
            drafts.push(draft);
        }
        let new = json!({
            "title": "New", "description": shows(&drafts[0]), "projectId": w.project,
        });
        let (status, made) = send(
            "POST",
            &format!("{company}/issues"),
            new.to_string().into_bytes(),
        )
        .await;
        assert_eq!(status, 201, "{made}");
        let task: Uuid = made["id"].as_str().unwrap().parse().unwrap();
        w.run(
            "UPDATE issues SET assignee_agent_id = ? WHERE id = ?",
            &[&id, &task.to_string()],
        )
        .await;
        let both = format!("{} {}", shows(&drafts[0]), shows(&drafts[1]));
        let change = json!({ "description": both }).to_string().into_bytes();
        let (status, changed) = send("PATCH", &format!("/api/issues/{task}"), change).await;
        assert_eq!(status, 200, "{changed}");
        let files = store.task_files(task).await.unwrap();
        assert_eq!(files.len(), 2);
        for file in &files {
            assert!(is_low_trust_quarantined(file.source_trust.as_ref()));
        }

        // The list of what the company made has them for people alone.
        let path = format!("{company}/artifacts");
        let (status, list) = send("GET", &path, Vec::new()).await;
        assert_eq!((status, &list["artifacts"]), (200, &json!([])), "{list}");
        let app = crate::routes_company_artifacts_feedback::routes().with_state(w.state.clone());
        let (_, _, list) = told(asked(app, "GET", &path, Vec::new()).await).await;
        let list: Value = serde_json::from_slice(&list).unwrap();
        assert_eq!(list["artifacts"].as_array().unwrap().len(), 2, "{list}");
        w.clean_disk().await;
    }
}
