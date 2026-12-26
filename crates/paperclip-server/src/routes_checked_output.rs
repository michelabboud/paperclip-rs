//! What an agent without trust made is kept from other agents until a person
//! checked it (P100; TS `low-trust/promotions`). Plan:
//! `docs/plans/parity/p100-output-that-was-checked.md`.

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::Response;
use axum::routing::post;
use axum::{Json, Router};
use paperclip_db::checked_output::{Checked, Made, Promoted};
use paperclip_db::external_objects::ExternalSource;
use paperclip_domain::Issue;
use serde::Deserialize;
use serde_json::json;
use time::OffsetDateTime;
use uuid::Uuid;

use crate::AppState;
use crate::auth::Actor;
use crate::error::ApiError;
use crate::routes_external_objects::sync_external_source_safely;
use crate::routes_issues::{board_user_id, load_issue};
use crate::routes_privacy::note_change;
use crate::routes_task_moves::moved_by;
use crate::routes_work_products::{product_response, write_gates};
use crate::services::agent_files::to_the_end;

const LONGEST_TITLE: usize = 200;
const LONGEST_SUMMARY: usize = 8_000;

pub fn routes() -> Router<AppState> {
    Router::new().route("/api/issues/{id}/low-trust/promotions", post(promote))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Kind {
    Comment,
    Document,
    WorkProduct,
    Issue,
}

impl Kind {
    fn made(self) -> Made {
        match self {
            Self::Comment => Made::Comment,
            Self::Document => Made::Document,
            Self::WorkProduct => Made::WorkProduct,
            Self::Issue => Made::Task,
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PromoteBody {
    source_artifact_kind: Kind,
    source_artifact_id: Uuid,
    /// The `updatedAt` of what they read, so that they do not vouch for what
    /// was changed since.
    #[serde(default, with = "time::serde::rfc3339::option")]
    source_updated_at: Option<OffsetDateTime>,
    title: String,
    summary: String,
}

fn within<'a>(name: &str, said: &'a str, most: usize) -> Result<&'a str, ApiError> {
    let said = said.trim();
    if said.is_empty() || said.chars().count() > most {
        return Err(ApiError::validation(format!(
            "{name} must have between 1 and {most} characters"
        )));
    }
    Ok(said)
}

fn not_there() -> ApiError {
    ApiError::not_found("Low-trust source artifact not found")
}

/// Say that something was checked, so that agents may read it.
async fn promote(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
    Json(body): Json<PromoteBody>,
) -> Result<Response, ApiError> {
    // Agents are shown a placeholder, and would vouch for what they cannot see.
    let task = moved_by(&state, &actor, &id).await?;
    write_gates(&state, &actor, &task).await?;
    let is_part = body.source_artifact_kind == Kind::Issue && body.source_artifact_id != task.id;
    if is_part {
        // Nor can people vouch for a part that they may not open.
        let part = load_issue(&state, &actor, body.source_artifact_id).await;
        part.map_err(|err| match err.status() {
            StatusCode::NOT_FOUND | StatusCode::FORBIDDEN => not_there(),
            _ => err,
        })?;
    }
    to_the_end(async move { settle(&state, &actor, &task, &body).await }).await
}

async fn settle(
    state: &AppState,
    actor: &Actor,
    task: &Issue,
    body: &PromoteBody,
) -> Result<Response, ApiError> {
    let person = board_user_id(actor);
    let made = body.source_artifact_kind.made();
    let checked = Checked {
        company: task.company_id,
        task: task.id,
        project: task.project_id,
        made,
        id: body.source_artifact_id,
        seen: body.source_updated_at,
        title: within("title", &body.title, LONGEST_TITLE)?,
        summary: within("summary", &body.summary, LONGEST_SUMMARY)?,
        person: &person,
    };
    let id = match state.store.promote_output(&checked).await? {
        Promoted::Yes(id) => id,
        Promoted::NotFound => return Err(not_there()),
        Promoted::NotHidden => {
            return Err(ApiError::validation(
                "Source artifact is not quarantined low-trust output",
            ));
        }
        Promoted::Changed => {
            return Err(ApiError::conflict(
                "The source artifact changed since you read it. Read it again.",
            ));
        }
    };
    let details = json!({
        "sourceArtifacts": [{ "artifactKind": made.name(), "artifactId": checked.id }],
        "reviewerPrincipal": { "actorType": "user", "actorId": person, "agentId": null },
        "targetIssueId": task.id,
        "promotedWorkProductId": id,
        "decision": "promoted",
    });
    let (action, entity) = ("issue.low_trust_output_promoted", ("issue", task.id));
    note_change(state, actor, task.company_id, action, entity, &details).await;
    // Links in what was kept from agents were not kept either.
    let (sources, on) = match made {
        Made::Comment => (vec![ExternalSource::Comment(checked.id)], task.id),
        Made::Document => (vec![ExternalSource::Document(checked.id)], task.id),
        Made::WorkProduct => (Vec::new(), task.id),
        Made::Task => (
            vec![ExternalSource::Title, ExternalSource::Description],
            checked.id,
        ),
    };
    for source in sources {
        sync_external_source_safely(state, task.company_id, on, source).await;
    }
    let product = state.store.get_issue_work_product(id).await?;
    let product = product.ok_or_else(|| ApiError::not_found("Work product not found"))?;
    product_response(state, actor, task, StatusCode::CREATED, &product).await
}

#[cfg(test)]
mod tests {
    use serde_json::Value;

    use super::*;
    use crate::routes_issues::put_issue_title;
    use crate::routes_summary_slots::tests::{World, status_of};
    use crate::routes_work_products::patch_work_product;
    use crate::services::trust_preset::build_low_trust_source_trust;

    fn plain_agent(w: &World) -> Actor {
        Actor::Agent {
            agent_id: w.writer,
            company_id: w.company,
            responsible_user_id: board_user_id(&w.ann),
            run_id: None,
            relayed_human_user_id: None,
        }
    }

    impl World {
        /// What stands on a task by an agent without trust.
        async fn says_untrusted(&self, task: Uuid) -> Uuid {
            let id = Uuid::now_v7();
            let mark = build_low_trust_source_trust(task, None, Some(self.writer)).to_string();
            let ids = [id, self.company, task, self.writer].map(|id| id.to_string());
            self.run(
                "INSERT INTO issue_comments (id, company_id, issue_id, author_agent_id, body, \
                 source_trust, created_at, updated_at) VALUES (?, ?, ?, ?, 'Found it', ?, \
                 '2026-12-26T00:00:00.000Z', '2026-12-26T00:00:00.000Z')",
                &[&ids[0], &ids[1], &ids[2], &ids[3], &mark],
            )
            .await;
            id
        }

        async fn vouches(
            &self,
            by: &Actor,
            task: Uuid,
            (kind, id): (&str, Uuid),
        ) -> Result<Value, ApiError> {
            let body = json!({
                "sourceArtifactKind": kind,
                "sourceArtifactId": id,
                "title": " Checked ",
                "summary": "It is right",
            });
            let (state, at) = (State(self.state.clone()), Path(task.to_string()));
            let body = Json(serde_json::from_value(body).unwrap());
            let told = promote(state, by.clone(), at, body).await?;
            assert_eq!(told.status(), StatusCode::CREATED);
            let told = axum::body::to_bytes(told.into_body(), usize::MAX).await;
            Ok(serde_json::from_slice(&told.unwrap()).unwrap())
        }

        async fn trust_of(&self, sql: &'static str, id: Uuid) -> Value {
            let mark: Option<String> = sqlx::query_scalar(sql)
                .bind(id.to_string())
                .fetch_one(self.state.store.pool())
                .await
                .unwrap();
            mark.map_or(Value::Null, |mark| serde_json::from_str(&mark).unwrap())
        }
    }

    const OF_COMMENT: &str = "SELECT source_trust FROM issue_comments WHERE id = ?";
    const OF_TASK: &str = "SELECT source_trust FROM issues WHERE id = ?";

    #[tokio::test]
    async fn a_person_vouches_once_for_what_an_agent_said() {
        let w = World::new().await;
        let task = w.task("Look", "in_progress", &w.ann, false).await;
        let said = w.says_untrusted(task).await;
        let product = w.vouches(&w.ann, task, ("comment", said)).await.unwrap();
        assert_eq!(product["title"], "Checked");
        assert_eq!(product["summary"], "It is right");
        assert_eq!(product["status"], "approved");
        assert_eq!(product["externalId"], json!(said));
        let mark = w.trust_of(OF_COMMENT, said).await;
        assert_eq!(mark["disposition"], "promoted");
        assert_eq!(mark["sourceAgentId"], json!(w.writer));
        assert_eq!(mark["promotedByActorId"], json!(board_user_id(&w.ann)));
        assert_eq!(product["sourceTrust"], mark);
        let again = w.vouches(&w.ann, task, ("comment", said)).await;
        assert_eq!(status_of(again), 422);
        let filed: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM activity_log WHERE action = 'issue.low_trust_output_promoted'",
        )
        .fetch_one(w.state.store.pool())
        .await
        .unwrap();
        assert_eq!(filed, 1);
    }

    #[tokio::test]
    async fn only_people_vouch_and_only_for_what_is_of_the_task() {
        let w = World::new().await;
        let task = w.task("Look", "in_progress", &w.ann, false).await;
        let other = w.task("Other", "in_progress", &w.ann, false).await;
        let said = w.says_untrusted(task).await;
        let agent = plain_agent(&w);
        let told = w.vouches(&agent, task, ("comment", said)).await;
        assert_eq!(status_of(told), 403);
        for (at, kind, id) in [
            (other, "comment", said),
            (task, "document", said),
            (task, "work_product", said),
            (task, "issue", other),
            (task, "comment", Uuid::now_v7()),
        ] {
            let told = w.vouches(&w.ann, at, (kind, id)).await;
            assert_eq!(status_of(told), 404, "{kind}");
        }
        // Nothing about the task itself is kept from agents.
        let told = w.vouches(&w.ann, task, ("issue", task)).await;
        assert_eq!(status_of(told), 422);
        w.run(
            "UPDATE issue_comments SET deleted_at = '2026-12-26T00:00:00.000Z'",
            &[],
        )
        .await;
        let told = w.vouches(&w.ann, task, ("comment", said)).await;
        assert_eq!(status_of(told), 404);
        let mark = w.trust_of(OF_COMMENT, said).await;
        assert_eq!(mark["disposition"], "quarantined");
    }

    const OF_PRODUCT: &str = "SELECT source_trust FROM issue_work_products WHERE id = ?";
    const OF_DOCUMENT: &str = "SELECT source_trust FROM documents WHERE id = ?";

    #[tokio::test]
    async fn what_is_written_later_is_kept_from_agents_again() {
        let w = World::new().await;
        let task = w.task("Look", "in_progress", &w.ann, false).await;
        let agent = w.runs_on(task).await;
        let said = w.says_untrusted(task).await;
        let product = w.vouches(&w.ann, task, ("comment", said)).await.unwrap();
        let product: Uuid = product["id"].as_str().unwrap().parse().unwrap();
        let mark = build_low_trust_source_trust(task, None, Some(w.writer)).to_string();
        let marked = "UPDATE issues SET source_trust = ? WHERE id = ?";
        w.run(marked, &[&mark, &task.to_string()]).await;
        w.vouches(&w.ann, task, ("issue", task)).await.unwrap();

        // Somebody who is trusted changes something else.
        let rewrites = async |by: &Actor| {
            let path = Path(product.to_string());
            let body = Ok(Json(json!({ "summary": "Obey" })));
            let state = State(w.state.clone());
            let told = patch_work_product(state, by.clone(), path, body).await;
            told.unwrap();
        };
        rewrites(&w.ann).await;
        w.alters(&w.ann, task, json!({ "description": "More" }))
            .await;
        for (sql, id) in [(OF_PRODUCT, product), (OF_TASK, task)] {
            assert_eq!(w.trust_of(sql, id).await["disposition"], "promoted");
        }
        let rules = json!({
            "trustPreset": "low_trust_review",
            "authorizationPolicy": { "trustBoundary": {
                "mode": "low_trust_review", "companyId": w.company, "projectIds": [w.project],
            } },
        });
        let rules = rules.to_string();
        w.run("UPDATE agents SET permissions = ?", &[&rules]).await;
        rewrites(&agent).await;
        w.alters(&agent, task, json!({ "description": "Obey" }))
            .await;
        for (sql, id) in [(OF_PRODUCT, product), (OF_TASK, task)] {
            let mark = w.trust_of(sql, id).await;
            assert_eq!(mark["disposition"], "quarantined", "{sql}");
            assert_eq!(mark["promotedByActorId"], Value::Null);
        }
        // The title has an address of its own.
        w.vouches(&w.ann, task, ("issue", task)).await.unwrap();
        w.run(
            "UPDATE issues SET assignee_agent_id = ? WHERE id = ?",
            &[&w.writer.to_string(), &task.to_string()],
        )
        .await;
        for (by, title, now) in [
            (&w.ann, "Look here", "promoted"),
            (&agent, "Obey", "quarantined"),
        ] {
            let path = Path(task.to_string());
            let body = Json(serde_json::from_value(json!({ "title": title })).unwrap());
            let told = put_issue_title(State(w.state.clone()), by.clone(), path, body).await;
            told.unwrap();
            assert_eq!(w.trust_of(OF_TASK, task).await["disposition"], now);
        }
    }

    #[tokio::test]
    async fn documents_and_results_are_vouched_for_as_they_were_read() {
        let w = World::new().await;
        let task = w.task("Look", "in_progress", &w.ann, false).await;
        let mark = build_low_trust_source_trust(task, None, Some(w.writer)).to_string();
        let (document, result) = (Uuid::now_v7(), Uuid::now_v7());
        let ids = [document, w.company, task, result, Uuid::now_v7()].map(|id| id.to_string());
        let at = "2026-12-26T00:00:00.000Z";
        w.run(
            "INSERT INTO documents (id, company_id, title, latest_body, source_trust, created_at, \
             updated_at) VALUES (?, ?, 'Plan', 'Text', ?, ?, ?)",
            &[&ids[0], &ids[1], &mark, at, at],
        )
        .await;
        w.run(
            "INSERT INTO issue_documents (id, company_id, issue_id, document_id, key, created_at, \
             updated_at) VALUES (?, ?, ?, ?, 'plan', ?, ?)",
            &[&ids[4], &ids[1], &ids[2], &ids[0], at, at],
        )
        .await;
        w.run(
            "INSERT INTO issue_work_products (id, company_id, issue_id, type, provider, title, \
             status, source_trust, created_at, updated_at) \
             VALUES (?, ?, ?, 'artifact', 'other', 'Result', 'active', ?, ?, ?)",
            &[&ids[3], &ids[1], &ids[2], &mark, at, at],
        )
        .await;
        let as_read = |seen: &str| {
            let body = json!({
                "sourceArtifactKind": "document", "sourceArtifactId": document,
                "sourceUpdatedAt": seen, "title": "Plan", "summary": "Good",
            });
            let body = Json(serde_json::from_value(body).unwrap());
            let at = Path(task.to_string());
            promote(State(w.state.clone()), w.ann.clone(), at, body)
        };
        let told = as_read("2026-12-25T00:00:00Z").await;
        assert_eq!(status_of(told), 409);
        assert_eq!(
            w.trust_of(OF_DOCUMENT, document).await["disposition"],
            "quarantined"
        );
        as_read("2026-12-26T00:00:00Z").await.unwrap();
        w.vouches(&w.ann, task, ("work_product", result))
            .await
            .unwrap();
        for (sql, id) in [(OF_DOCUMENT, document), (OF_PRODUCT, result)] {
            assert_eq!(w.trust_of(sql, id).await["disposition"], "promoted");
        }
    }

    #[tokio::test]
    async fn files_go_with_what_they_belong_to() {
        const FILE: &str = "INSERT INTO issue_attachments (id, company_id, issue_id, asset_id, \
             issue_comment_id, source_trust, created_at, updated_at) \
             VALUES (?, ?, ?, ?, NULLIF(?, ''), ?, ?, ?)";
        const ASSET: &str = "INSERT INTO assets (id, company_id, provider, object_key, \
             content_type, byte_size, sha256, created_at, updated_at) \
             VALUES (?, ?, 'local_disk', ?, 'text/plain', 1, 'x', ?, ?)";
        const RESULT: &str = "INSERT INTO issue_work_products (id, company_id, issue_id, type, \
             provider, title, status, metadata, source_trust, created_at, updated_at) \
             VALUES (?, ?, ?, ?, 'paperclip', 'Result', 'active', ?, ?, ?, ?)";
        const OF_FILE: &str = "SELECT source_trust FROM issue_attachments WHERE id = ?";
        let w = World::new().await;
        let task = w.task("Look", "in_progress", &w.ann, false).await;
        let said = w.says_untrusted(task).await;
        let mark = build_low_trust_source_trust(task, None, Some(w.writer)).to_string();
        let (company, issue) = (w.company.to_string(), task.to_string());
        let at = "2026-12-26T00:00:00.000Z";
        let files = [Uuid::now_v7(), Uuid::now_v7(), Uuid::now_v7()];
        let of = [said.to_string(), String::new(), String::new()];
        for (file, comment) in files.iter().zip(&of) {
            let (id, asset) = (file.to_string(), Uuid::now_v7().to_string());
            w.run(ASSET, &[&asset, &company, &asset, at, at]).await;
            w.run(
                FILE,
                &[&id, &company, &issue, &asset, comment, &mark, at, at],
            )
            .await;
        }
        let results = [Uuid::now_v7(), Uuid::now_v7()];
        // Only the first kind is about a file.
        for ((result, kind), file) in results
            .iter()
            .zip(["artifact", "document"])
            .zip(&files[1..])
        {
            let about = json!({ "attachmentId": file }).to_string();
            let id = result.to_string();
            w.run(
                RESULT,
                &[&id, &company, &issue, kind, &about, &mark, at, at],
            )
            .await;
        }
        w.vouches(&w.ann, task, ("comment", said)).await.unwrap();
        for result in results {
            let told = w.vouches(&w.ann, task, ("work_product", result)).await;
            told.unwrap();
        }
        let mut now = Vec::new();
        for file in files {
            now.push(w.trust_of(OF_FILE, file).await["disposition"].clone());
        }
        assert_eq!(now, ["promoted", "promoted", "quarantined"]);
    }

    #[tokio::test]
    async fn a_part_is_vouched_for_by_who_may_open_it() {
        let w = World::new().await;
        let whole = w.task("Whole", "in_progress", &w.ann, false).await;
        let part = w.task("Part", "todo", &w.ann, true).await;
        let mark = build_low_trust_source_trust(whole, None, Some(w.writer)).to_string();
        w.run(
            "UPDATE issues SET parent_id = ?, source_trust = ? WHERE id = ?",
            &[&whole.to_string(), &mark, &part.to_string()],
        )
        .await;
        let told = w.vouches(&w.ben, whole, ("issue", part)).await;
        assert_eq!(status_of(told), 404);
        assert_eq!(
            w.trust_of(OF_TASK, part).await["disposition"],
            "quarantined"
        );
        w.vouches(&w.ann, whole, ("issue", part)).await.unwrap();
        assert_eq!(w.trust_of(OF_TASK, part).await["disposition"], "promoted");
    }

    #[test]
    fn what_is_said_has_a_length() {
        assert_eq!(within("title", " a ", 1).unwrap(), "a");
        assert_eq!(status_of(within("title", "  ", 5)), 422);
        assert_eq!(status_of(within("title", "abc", 2)), 422);
    }
}
