//! Further repositories somebody asked for in the place a task is worked on
//! in (W2-41 T3; TS `services/execution-workspace-repositories.ts`). The next
//! run that works there fetches them before it begins.

use serde::Serialize;
use sqlx::{AnyConnection, Row};
use uuid::Uuid;

use super::resource_visibility::private_project;
use super::{Store, StoreError, StoreResult, fmt_time, new_id, now, opt_text, opt_uuid, text};

/// Asked for in one place. Each is fetched whole.
const MOST_IN_ONE: usize = 20;
/// The last ones a request was sent with.
const KEYS_KEPT: usize = 50;
/// What a repository is on by itself.
pub const USUAL_REF: &str = "HEAD";
/// The ref somebody asked for is not in the repository.
pub const REF_NOT_FOUND: &str = "repository_ref_not_found";
/// It could not be fetched for another reason.
pub const PREPARATION_FAILED: &str = "repository_preparation_failed";
const OTHER_REF: &str = "This repository was already asked for with another ref, or this request \
     key for another repository. What is there is not put on another ref.";

const COLUMNS: &str = "id, company_id, execution_workspace_id, task_id, requested_by_issue_id, \
     repository_identity, catalog_repository_id, chosen_by_user_id, repo_url, relative_path, requested_ref, \
     pinned_commit, branch_name, request_keys, state, failure_code, created_at, updated_at";

/// Who chooses on a local installation, which has no users.
pub const LOCAL_BOARD: &str = "local-board";

/// Where they are put.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RepositoryPlace {
    /// In a worktree, also for the other tasks that work there.
    Worktree(Uuid),
    /// In the folder a task has for itself.
    Task(Uuid),
}

impl RepositoryPlace {
    /// The column that names it, and what is in it.
    fn named(self) -> (&'static str, Uuid) {
        match self {
            Self::Worktree(id) => ("execution_workspace_id", id),
            Self::Task(id) => ("task_id", id),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceRepository {
    pub id: Uuid,
    pub company_id: Uuid,
    pub execution_workspace_id: Option<Uuid>,
    /// The task whose own folder it is in.
    pub task_id: Option<Uuid>,
    pub requested_by_issue_id: Option<Uuid>,
    /// Its address, for comparing.
    pub repository_identity: String,
    /// The id GitHub gave it, when somebody chose it from a list.
    pub catalog_repository_id: Option<String>,
    /// That person, or [`LOCAL_BOARD`].
    #[serde(skip)]
    pub chosen_by_user_id: Option<String>,
    pub repo_url: String,
    pub relative_path: String,
    pub requested_ref: String,
    /// What it was when it was fetched.
    pub pinned_commit: Option<String>,
    pub branch_name: Option<String>,
    pub request_keys: Vec<String>,
    /// `pending`, `preparing`, `ready` or `needs_repair`.
    pub state: String,
    pub failure_code: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

/// A person chose it from the list of what they reach at GitHub.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChosenBy {
    pub repository_id: String,
    pub user_id: String,
}

/// What the first run of a task takes over from the one above.
#[derive(Debug, Default)]
pub struct Inherited {
    pub taken: Vec<WorkspaceRepository>,
    /// The addresses of those a person chose for that task alone.
    pub left: Vec<String>,
}

/// What somebody asks for.
#[derive(Debug, Clone)]
pub struct AskedRepository {
    pub company_id: Uuid,
    pub issue_id: Uuid,
    pub place: RepositoryPlace,
    pub identity: String,
    pub url: String,
    pub relative_path: String,
    pub reference: String,
    pub key: String,
    pub chosen: Option<ChosenBy>,
    /// When nothing is in its place on the disk: the `updated_at` of the one
    /// that was asked for before, as it was read before that was looked at.
    pub absent_since: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AnsweredRepository {
    New(WorkspaceRepository),
    /// It was asked for before.
    Known(WorkspaceRepository),
    /// The same, and now it is for this person that it is fetched.
    Chosen(WorkspaceRepository),
    /// In place of a ref that was not there.
    Corrected {
        repository: WorkspaceRepository,
        before: String,
    },
}

impl AnsweredRepository {
    pub fn repository(&self) -> &WorkspaceRepository {
        let (Self::New(repository)
        | Self::Known(repository)
        | Self::Chosen(repository)
        | Self::Corrected { repository, .. }) = self;
        repository
    }
}

fn read(row: &sqlx::any::AnyRow) -> StoreResult<WorkspaceRepository> {
    let id = |column| super::parse_uuid(column, &text(row, column)?);
    let keys = text(row, "request_keys")?;
    Ok(WorkspaceRepository {
        id: id("id")?,
        company_id: id("company_id")?,
        execution_workspace_id: opt_uuid(row, "execution_workspace_id")?,
        task_id: opt_uuid(row, "task_id")?,
        requested_by_issue_id: opt_uuid(row, "requested_by_issue_id")?,
        repository_identity: text(row, "repository_identity")?,
        catalog_repository_id: opt_text(row, "catalog_repository_id")?,
        chosen_by_user_id: opt_text(row, "chosen_by_user_id")?,
        repo_url: text(row, "repo_url")?,
        relative_path: text(row, "relative_path")?,
        requested_ref: text(row, "requested_ref")?,
        pinned_commit: opt_text(row, "pinned_commit")?,
        branch_name: opt_text(row, "branch_name")?,
        request_keys: serde_json::from_str(&keys)
            .map_err(|err| StoreError::InvalidData("request_keys".to_owned(), err.to_string()))?,
        state: text(row, "state")?,
        failure_code: opt_text(row, "failure_code")?,
        created_at: text(row, "created_at")?,
        updated_at: text(row, "updated_at")?,
    })
}

async fn all_in(
    conn: &mut AnyConnection,
    company_id: Uuid,
    place: RepositoryPlace,
) -> StoreResult<Vec<WorkspaceRepository>> {
    let (column, id) = place.named();
    let sql = format!(
        "SELECT {COLUMNS} FROM execution_workspace_repositories \
         WHERE {column} = ? AND company_id = ? ORDER BY created_at, id"
    );
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id.to_string())
        .bind(company_id.to_string())
        .fetch_all(&mut *conn)
        .await?;
    rows.iter().map(read).collect()
}

async fn add(
    conn: &mut AnyConnection,
    asked: &AskedRepository,
    stamp: &str,
) -> StoreResult<WorkspaceRepository> {
    let (worktree, task) = match asked.place {
        RepositoryPlace::Worktree(id) => (Some(id), None),
        RepositoryPlace::Task(id) => (None, Some(id)),
    };
    let new = WorkspaceRepository {
        id: new_id(),
        company_id: asked.company_id,
        execution_workspace_id: worktree,
        task_id: task,
        requested_by_issue_id: Some(asked.issue_id),
        repository_identity: asked.identity.clone(),
        catalog_repository_id: asked.chosen.as_ref().map(|one| one.repository_id.clone()),
        chosen_by_user_id: asked.chosen.as_ref().map(|one| one.user_id.clone()),
        repo_url: asked.url.clone(),
        relative_path: asked.relative_path.clone(),
        requested_ref: asked.reference.clone(),
        pinned_commit: None,
        branch_name: None,
        request_keys: vec![asked.key.clone()],
        state: "pending".to_owned(),
        failure_code: None,
        created_at: stamp.to_owned(),
        updated_at: stamp.to_owned(),
    };
    sqlx::query(
        "INSERT INTO execution_workspace_repositories (id, company_id, execution_workspace_id, \
         task_id, requested_by_issue_id, repository_identity, catalog_repository_id, \
         chosen_by_user_id, repo_url, relative_path, requested_ref, request_keys, state, \
         created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, 'pending', ?, ?)",
    )
    .bind(new.id.to_string())
    .bind(new.company_id.to_string())
    .bind(worktree.map(|id| id.to_string()))
    .bind(task.map(|id| id.to_string()))
    .bind(asked.issue_id.to_string())
    .bind(&new.repository_identity)
    .bind(&new.catalog_repository_id)
    .bind(&new.chosen_by_user_id)
    .bind(&new.repo_url)
    .bind(&new.relative_path)
    .bind(&new.requested_ref)
    .bind(serde_json::json!(new.request_keys).to_string())
    .bind(stamp)
    .bind(stamp)
    .execute(&mut *conn)
    .await?;
    Ok(new)
}

/// Whether the task still works there.
async fn check_place(
    conn: &mut AnyConnection,
    company_id: Uuid,
    issue_id: Uuid,
    place: RepositoryPlace,
) -> StoreResult<()> {
    let there = match place {
        RepositoryPlace::Task(id) => id == issue_id,
        RepositoryPlace::Worktree(id) => {
            let tied: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM issues i JOIN execution_workspaces w \
                   ON w.id = i.execution_workspace_id AND w.company_id = i.company_id \
                 WHERE i.id = ? AND i.company_id = ? AND w.id = ? \
                   AND w.provider_type = 'git_worktree' AND w.closed_at IS NULL \
                   AND w.status IN ('active', 'idle', 'in_review')",
            )
            .bind(issue_id.to_string())
            .bind(company_id.to_string())
            .bind(id.to_string())
            .fetch_one(&mut *conn)
            .await?;
            tied > 0
        }
    };
    if there {
        Ok(())
    } else {
        Err(StoreError::Conflict(
            "The workspace of this task is not open any more. Start the task, then ask for the \
             repository."
                .to_owned(),
        ))
    }
}

/// Whether a run fetches it. One that ended with its server can have left it
/// in that state.
async fn is_fetched_now(
    conn: &mut AnyConnection,
    found: &WorkspaceRepository,
) -> StoreResult<bool> {
    if found.state != "preparing" {
        return Ok(false);
    }
    let working: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM heartbeat_runs h WHERE h.status = 'running' AND (h.issue_id = ? \
           OR h.id = (SELECT working_run_id FROM execution_workspaces WHERE id = ?))",
    )
    .bind(found.task_id.map(|id| id.to_string()))
    .bind(found.execution_workspace_id.map(|id| id.to_string()))
    .fetch_one(&mut *conn)
    .await?;
    Ok(working > 0)
}

impl Store {
    pub async fn repositories_in(
        &self,
        company_id: Uuid,
        place: RepositoryPlace,
    ) -> StoreResult<Vec<WorkspaceRepository>> {
        let mut conn = self.pool().acquire().await?;
        all_in(&mut conn, company_id, place).await
    }

    /// Have the next run there fetch this. The same again is no other request.
    pub async fn ask_for_repository(
        &self,
        asked: &AskedRepository,
    ) -> StoreResult<AnsweredRepository> {
        let mut tx = self.begin_write().await?;
        check_place(&mut tx, asked.company_id, asked.issue_id, asked.place).await?;
        let there = all_in(&mut tx, asked.company_id, asked.place).await?;
        let stamp = fmt_time(now());
        let other_ref = || StoreError::Conflict(OTHER_REF.to_owned());
        let of_key = there
            .iter()
            .find(|one| one.request_keys.contains(&asked.key));
        if of_key.is_some_and(|one| one.repository_identity != asked.identity) {
            return Err(other_ref());
        }
        let same = there
            .iter()
            .find(|one| one.repository_identity == asked.identity);
        let Some(found) = same else {
            if there.len() >= MOST_IN_ONE {
                return Err(StoreError::Conflict(format!(
                    "A task has at most {MOST_IN_ONE} further repositories in one place"
                )));
            }
            let new = add(&mut tx, asked, &stamp).await?;
            tx.commit().await?;
            return Ok(AnsweredRepository::New(new));
        };
        let mut now = found.clone();
        let corrected = found.requested_ref != asked.reference;
        if corrected {
            // Nothing is on another ref when nothing is there.
            let absent = asked.absent_since.as_ref() == Some(&found.updated_at);
            if !absent || found.state == "pending" || is_fetched_now(&mut tx, found).await? {
                return Err(other_ref());
            }
            now.requested_ref.clone_from(&asked.reference);
            "pending".clone_into(&mut now.state);
            now.failure_code = None;
            now.pinned_commit = None;
            now.branch_name = None;
            now.updated_at.clone_from(&stamp);
        }
        // One that is not there yet can be fetched for whoever chose it last.
        let mut chosen_anew = false;
        if let Some(chosen) = &asked.chosen
            && (found.pinned_commit.is_none()
                || asked.absent_since.as_ref() == Some(&found.updated_at))
        {
            now.catalog_repository_id = Some(chosen.repository_id.clone());
            now.chosen_by_user_id = Some(chosen.user_id.clone());
            chosen_anew = now.catalog_repository_id != found.catalog_repository_id
                || now.chosen_by_user_id != found.chosen_by_user_id;
            let again = now.state == "needs_repair";
            if (chosen_anew || again) && is_fetched_now(&mut tx, found).await? {
                return Err(StoreError::Conflict(
                    "A run fetches this repository. Choose it again after that.".to_owned(),
                ));
            }
            if again {
                "pending".clone_into(&mut now.state);
                now.failure_code = None;
            }
            if chosen_anew || again {
                now.updated_at = stamp;
            }
        }
        if !now.request_keys.contains(&asked.key) {
            now.request_keys.push(asked.key.clone());
            let old = now.request_keys.len().saturating_sub(KEYS_KEPT);
            now.request_keys.drain(..old);
        }
        if now != *found {
            sqlx::query(
                "UPDATE execution_workspace_repositories SET requested_ref = ?, state = ?, \
                 failure_code = ?, pinned_commit = ?, branch_name = ?, \
                 catalog_repository_id = ?, chosen_by_user_id = ?, request_keys = ?, \
                 updated_at = ? WHERE id = ?",
            )
            .bind(&now.requested_ref)
            .bind(&now.state)
            .bind(&now.failure_code)
            .bind(&now.pinned_commit)
            .bind(&now.branch_name)
            .bind(&now.catalog_repository_id)
            .bind(&now.chosen_by_user_id)
            .bind(serde_json::json!(now.request_keys).to_string())
            .bind(&now.updated_at)
            .bind(now.id.to_string())
            .execute(&mut *tx)
            .await?;
            tx.commit().await?;
        }
        Ok(if corrected {
            AnsweredRepository::Corrected {
                repository: now,
                before: found.requested_ref.clone(),
            }
        } else if chosen_anew {
            AnsweredRepository::Chosen(now)
        } else {
            AnsweredRepository::Known(now)
        })
    }

    /// Take back a request, as it was read before the disk was looked at.
    /// `absent` is that nothing is in its place there. What was never fetched
    /// can be somebody else's, which stays. `None` when there is no such
    /// request in this place.
    pub async fn withdraw_repository(
        &self,
        company_id: Uuid,
        place: RepositoryPlace,
        seen: &WorkspaceRepository,
        absent: bool,
    ) -> StoreResult<Option<WorkspaceRepository>> {
        let mut tx = self.begin_write().await?;
        let there = all_in(&mut tx, company_id, place).await?;
        let Some(found) = there.into_iter().find(|one| one.id == seen.id) else {
            return Ok(None);
        };
        if found.updated_at != seen.updated_at || is_fetched_now(&mut tx, &found).await? {
            return Err(StoreError::Conflict(
                "A run fetches this repository. Look at it again after that.".to_owned(),
            ));
        }
        if !absent && found.pinned_commit.is_some() {
            return Err(StoreError::Conflict(
                "This repository was fetched and is there".to_owned(),
            ));
        }
        sqlx::query("DELETE FROM execution_workspace_repositories WHERE id = ?")
            .bind(found.id.to_string())
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(Some(found))
    }

    /// Before one is fetched as it was read. `false` when somebody changed it
    /// or took it back meanwhile.
    pub async fn begin_repository(&self, found: &WorkspaceRepository) -> StoreResult<bool> {
        let done = sqlx::query(
            "UPDATE execution_workspace_repositories SET state = 'preparing', \
             failure_code = NULL, updated_at = ? \
             WHERE id = ? AND requested_ref = ? AND updated_at = ?",
        )
        .bind(fmt_time(now()))
        .bind(found.id.to_string())
        .bind(&found.requested_ref)
        .bind(&found.updated_at)
        .execute(self.pool())
        .await?;
        Ok(done.rows_affected() > 0)
    }

    /// It is there. `fetched` is the commit and branch it was put on, for one
    /// that was not there before.
    pub async fn end_repository(
        &self,
        id: Uuid,
        fetched: Option<(&str, Option<&str>)>,
    ) -> StoreResult<()> {
        let is_new = i64::from(fetched.is_some());
        let (commit, branch) = fetched.unzip();
        sqlx::query(
            "UPDATE execution_workspace_repositories SET state = 'ready', failure_code = NULL, \
             pinned_commit = CASE WHEN ? = 1 THEN ? ELSE pinned_commit END, \
             branch_name = CASE WHEN ? = 1 THEN ? ELSE branch_name END, updated_at = ? \
             WHERE id = ?",
        )
        .bind(is_new)
        .bind(commit)
        .bind(is_new)
        .bind(branch.flatten())
        .bind(fmt_time(now()))
        .bind(id.to_string())
        .execute(self.pool())
        .await?;
        Ok(())
    }

    /// It was not fetched: for this reason, or because the run ended before.
    pub async fn leave_repository(&self, id: Uuid, failure: Option<&str>) -> StoreResult<()> {
        let state = failure.map_or("pending", |_| "needs_repair");
        sqlx::query(
            "UPDATE execution_workspace_repositories SET state = ?, failure_code = ?, \
             updated_at = ? WHERE id = ?",
        )
        .bind(state)
        .bind(failure)
        .bind(fmt_time(now()))
        .bind(id.to_string())
        .execute(self.pool())
        .await?;
        Ok(())
    }

    /// A task that is placed under another one begins with the repositories
    /// that one asked for in its own folder, when both are in the same project
    /// and that one is open, as others can read this one than that. Only for
    /// the first run. What a person chose was for that task: an agent can
    /// place others under it.
    pub async fn inherit_repositories(
        &self,
        company_id: Uuid,
        issue_id: Uuid,
        run_id: Uuid,
    ) -> StoreResult<Inherited> {
        let mut tx = self.begin_write().await?;
        let hidden = private_project("p");
        let sql = format!(
            "SELECT p.id FROM issues i JOIN issues p ON p.company_id = i.company_id \
               AND p.id = i.parent_id \
             WHERE i.id = ? AND i.company_id = ? AND p.project_id IS i.project_id \
               AND p.visibility = 'open' AND p.privacy_parent_issue_id IS NULL AND NOT {hidden} \
               AND NOT EXISTS (SELECT 1 FROM heartbeat_runs h \
                 WHERE h.issue_id = i.id AND h.id <> ? AND h.started_at IS NOT NULL)"
        );
        let row = sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(issue_id.to_string())
            .bind(company_id.to_string())
            .bind(run_id.to_string())
            .fetch_optional(&mut *tx)
            .await?;
        let Some(row) = row else {
            return Ok(Inherited::default());
        };
        let place = RepositoryPlace::Task(issue_id);
        if !all_in(&mut tx, company_id, place).await?.is_empty() {
            return Ok(Inherited::default());
        }
        let above = super::parse_uuid("id", &row.try_get::<String, _>("id")?)?;
        let stamp = fmt_time(now());
        let mut inherited = Inherited::default();
        let mut asked_above = all_in(&mut tx, company_id, RepositoryPlace::Task(above)).await?;
        // Not one that is known not to come.
        asked_above.retain(|one| one.state != "needs_repair");
        for one in asked_above {
            if one.chosen_by_user_id.is_some() {
                inherited.left.push(one.repo_url);
                continue;
            }
            let asked = AskedRepository {
                company_id,
                issue_id,
                place,
                identity: one.repository_identity,
                url: one.repo_url,
                relative_path: one.relative_path,
                reference: one.requested_ref,
                key: format!("inherited:{}", one.id),
                chosen: None,
                absent_since: None,
            };
            inherited.taken.push(add(&mut tx, &asked, &stamp).await?);
        }
        tx.commit().await?;
        Ok(inherited)
    }

    /// `standard`, `ask`, `planning` or `skill_test`.
    pub async fn task_work_mode(&self, issue_id: Uuid) -> StoreResult<Option<String>> {
        let found = sqlx::query_scalar("SELECT work_mode FROM issues WHERE id = ?")
            .bind(issue_id.to_string())
            .fetch_optional(self.pool())
            .await?;
        Ok(found)
    }
}
