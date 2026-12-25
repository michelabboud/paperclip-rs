//! Which repositories of GitHub a project works on (P36; TS
//! `projectService.replaceRepositories`). Each is a workspace that notes the
//! id GitHub gave it, so that it is known again after it was renamed.

use super::project_workspaces::{
    WorkspaceChange, WorkspaceError, WorkspacePlace, all_on, create_on, delete_on, update_on,
};
use super::{Store, parse_uuid};
use serde_json::{Map, Value, json};

pub(super) const ID: &str = "githubRepositoryId";
const URL: &str = "githubRepositoryUrl";
const PRIVATE: &str = "githubRepositoryPrivate";
/// Only the server notes these: a sign-in may be used for what they name.
pub(super) const CHOSEN: [&str; 3] = [ID, URL, PRIVATE];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChosenRepository {
    pub id: String,
    pub full_name: String,
    pub url: String,
    /// `None` when nobody knows.
    pub private: Option<bool>,
}

impl ChosenRepository {
    /// The one a workspace has, also when nobody reaches it any more.
    pub fn of_workspace(workspace: &Value) -> Option<Self> {
        let metadata = &workspace["metadata"];
        Some(Self {
            id: metadata[ID].as_str()?.to_owned(),
            full_name: workspace["name"].as_str()?.to_owned(),
            url: workspace["repoUrl"].as_str()?.to_owned(),
            private: metadata[PRIVATE].as_bool(),
        })
    }

    fn noted_in(&self, metadata: &Value) -> Map<String, Value> {
        let mut metadata = without(metadata);
        metadata.insert(ID.to_owned(), json!(self.id));
        metadata.insert(URL.to_owned(), json!(self.url));
        if let Some(private) = self.private {
            metadata.insert(PRIVATE.to_owned(), json!(private));
        }
        metadata
    }
}

fn without(metadata: &Value) -> Map<String, Value> {
    let mut metadata = metadata.as_object().cloned().unwrap_or_default();
    for key in CHOSEN {
        metadata.remove(key);
    }
    metadata
}

/// One address, however it is written.
pub(super) fn plain(address: &str) -> String {
    let address = address.trim().trim_end_matches('/');
    let address = address.strip_suffix(".git").unwrap_or(address);
    address.to_ascii_lowercase()
}

#[derive(Debug)]
enum Step {
    Add(WorkspaceChange),
    Change(String, WorkspaceChange),
    Remove(String),
}

/// What there is to do, and whether work would start from something else.
fn steps(saved: &[Value], chosen: &[ChosenRepository]) -> (Vec<Step>, bool) {
    let mut steps = Vec::new();
    let mut moves = false;
    let id_of = |workspace: &Value| workspace["id"].as_str().unwrap_or_default().to_owned();
    for workspace in saved {
        let Some(known) = workspace["metadata"][ID].as_str() else {
            continue;
        };
        if chosen.iter().any(|repository| repository.id == known) {
            continue;
        }
        moves = true;
        // What was set up besides the repository stays.
        if workspace["cwd"].is_null() && workspace["remoteWorkspaceRef"].is_null() {
            steps.push(Step::Remove(id_of(workspace)));
        } else {
            let name = workspace["name"].as_str().map(str::to_owned);
            let change = WorkspaceChange {
                name,
                repo_url: Some(None),
                metadata: Some(Some(without(&workspace["metadata"]))),
                chosen: true,
                ..WorkspaceChange::default()
            };
            steps.push(Step::Change(id_of(workspace), change));
        }
    }
    for repository in chosen {
        let known = |workspace: &&Value| workspace["metadata"][ID] == json!(repository.id);
        let same_address = |workspace: &&Value| {
            let address = workspace["repoUrl"].as_str();
            workspace["metadata"][ID].is_null()
                && address.is_some_and(|address| plain(address) == plain(&repository.url))
        };
        if let Some(workspace) = saved.iter().find(known) {
            let address = workspace["repoUrl"].as_str().unwrap_or_default();
            let moved = plain(address) != plain(&repository.url);
            let metadata = &workspace["metadata"];
            let same = !moved
                && workspace["name"] == json!(repository.full_name)
                && metadata[URL] == json!(repository.url)
                && metadata[PRIVATE] == json!(repository.private);
            if !same {
                moves |= moved;
                let change = WorkspaceChange {
                    name: Some(repository.full_name.clone()),
                    repo_url: moved.then(|| Some(repository.url.clone())),
                    metadata: Some(Some(repository.noted_in(metadata))),
                    chosen: true,
                    ..WorkspaceChange::default()
                };
                steps.push(Step::Change(id_of(workspace), change));
            }
        } else if let Some(workspace) = saved.iter().find(same_address) {
            let metadata = repository.noted_in(&workspace["metadata"]);
            let change = WorkspaceChange {
                metadata: Some(Some(metadata)),
                chosen: true,
                ..WorkspaceChange::default()
            };
            steps.push(Step::Change(id_of(workspace), change));
        } else {
            moves = true;
            steps.push(Step::Add(WorkspaceChange {
                name: Some(repository.full_name.clone()),
                repo_url: Some(Some(repository.url.clone())),
                metadata: Some(Some(repository.noted_in(&Value::Null))),
                chosen: true,
                ..WorkspaceChange::default()
            }));
        }
    }
    (steps, moves)
}

/// Whether a workspace sets commands up, which work with what it holds.
fn has_commands(workspace: &Value) -> bool {
    !workspace["setupCommand"].is_null()
        || !workspace["cleanupCommand"].is_null()
        || !workspace["runtimeConfig"]["workspaceRuntime"].is_null()
}

impl Store {
    /// What a new project begins with: these chosen ones, and the addresses
    /// somebody wrote. All of them, or none.
    pub async fn add_first_repositories(
        &self,
        place: WorkspacePlace,
        chosen: &[ChosenRepository],
        written: &[String],
    ) -> Result<Vec<Value>, WorkspaceError> {
        let mut tx = self.begin_write().await?;
        let (steps, _) = steps(&all_on(&mut tx, place).await?, chosen);
        for step in steps {
            if let Step::Add(new) = step {
                create_on(&mut tx, place, &new).await?;
            }
        }
        for address in written {
            let name = address.strip_prefix("https://github.com/");
            let new = WorkspaceChange {
                name: name.map(str::to_owned),
                repo_url: Some(Some(address.clone())),
                ..WorkspaceChange::default()
            };
            create_on(&mut tx, place, &new).await?;
        }
        let now = all_on(&mut tx, place).await?;
        tx.commit().await?;
        Ok(now)
    }

    /// Have the project work on these repositories, and on no other one that
    /// was chosen like this. Workspaces of another kind stay. Whoever changes
    /// what commands run on needs the right to name one: `may_steer`.
    pub async fn replace_project_repositories(
        &self,
        place: WorkspacePlace,
        chosen: &[ChosenRepository],
        policy_has_commands: bool,
        may_steer: bool,
    ) -> Result<Vec<Value>, WorkspaceError> {
        let mut tx = self.begin_write().await?;
        let saved = all_on(&mut tx, place).await?;
        let (steps, moves) = steps(&saved, chosen);
        let commands = policy_has_commands || saved.iter().any(has_commands);
        if moves && commands && !may_steer {
            return Err(WorkspaceError::Steers);
        }
        for step in steps {
            match step {
                Step::Add(new) => {
                    create_on(&mut tx, place, &new).await?;
                }
                Step::Change(id, change) => {
                    update_on(&mut tx, place, parse_uuid("id", &id)?, &change).await?;
                }
                Step::Remove(id) => {
                    delete_on(&mut tx, place, parse_uuid("id", &id)?).await?;
                }
            }
        }
        let now = all_on(&mut tx, place).await?;
        tx.commit().await?;
        Ok(now)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::StoreError;
    use crate::workspace_operations::{NewWorkspaceJob, WorkspaceJobEnd};
    use uuid::Uuid;

    fn chosen(id: &str, name: &str) -> ChosenRepository {
        ChosenRepository {
            id: id.to_owned(),
            full_name: name.to_owned(),
            url: format!("https://github.com/{name}"),
            private: Some(true),
        }
    }

    #[test]
    fn a_project_follows_what_is_chosen_for_it() {
        sqlx::test_block_on(follows());
    }

    async fn follows() {
        let store = Store::connect_memory().await.unwrap();
        let company = store.create_company("Company", "PREP").await.unwrap().id;
        let project = Uuid::new_v4();
        sqlx::query(
            "INSERT INTO projects (id, company_id, name, status, created_at, updated_at) \
             VALUES (?, ?, 'P', 'backlog', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
        )
        .bind(project.to_string())
        .bind(company.to_string())
        .execute(store.pool())
        .await
        .unwrap();
        let place = WorkspacePlace {
            company_id: company,
            project_id: project,
            may_name_folder: true,
        };
        let set = async |all: &[ChosenRepository], commands: bool, may: bool| {
            let store = &store;
            store
                .replace_project_repositories(place, all, commands, may)
                .await
        };
        // One by its address, and one with a folder besides.
        let by_hand = WorkspaceChange {
            repo_url: Some(Some("https://github.com/Acme/Old.git".to_owned())),
            repo_ref: Some(Some("main".to_owned())),
            ..WorkspaceChange::default()
        };
        let by_hand = store.create_project_workspace(place, &by_hand).await;
        let by_hand = by_hand.unwrap();
        let both = [chosen("1", "acme/old"), chosen("2", "acme/two")];
        let now = set(&both, false, false);
        let now = now.await.unwrap();
        assert_eq!(now.len(), 2);
        let first = &now[0];
        assert_eq!(
            (&first["id"], &first["repoRef"]),
            (&by_hand["id"], &json!("main"))
        );
        assert_eq!(first["repoUrl"], "https://github.com/Acme/Old.git");
        assert_eq!(first["metadata"][ID], "1");
        assert_eq!(now[1]["sourceType"], "git_repo");
        // The second is renamed at GitHub, and has a folder by now.
        let two = parse_uuid("id", now[1]["id"].as_str().unwrap()).unwrap();
        let folder = WorkspaceChange {
            cwd: Some(Some("/srv/two".to_owned())),
            ..WorkspaceChange::default()
        };
        store
            .update_project_workspace(place, two, &folder)
            .await
            .unwrap();
        let renamed = [chosen("2", "acme/new")];
        assert!(matches!(
            set(&renamed, true, false).await,
            Err(WorkspaceError::Steers)
        ));
        assert_eq!(store.project_workspaces(place).await.unwrap().len(), 2);
        let now = set(&renamed, true, true).await.unwrap();
        assert_eq!(now.len(), 1);
        assert_eq!(now[0]["id"], json!(two));
        assert_eq!(now[0]["name"], "acme/new");
        assert_eq!(now[0]["repoUrl"], "https://github.com/acme/new");
        assert_eq!(now[0]["isPrimary"], true);
        // Said again, it needs no right.
        let again = set(&renamed, true, false).await.unwrap();
        assert_eq!(again, now);
        // While something runs in one of them, none is changed.
        let more = [chosen("2", "acme/new"), chosen("3", "acme/three")];
        let now = set(&more, false, false).await.unwrap();
        let three = parse_uuid("id", now[1]["id"].as_str().unwrap()).unwrap();
        let job = NewWorkspaceJob {
            company_id: company,
            project_id: project,
            workspace_id: three,
            phase: "workspace_provision",
            command: "true".to_owned(),
            cwd: "/".to_owned(),
            metadata: json!({}),
        };
        let job = store.start_workspace_job(&job).await.unwrap().unwrap();
        assert!(matches!(
            set(&[], false, false).await,
            Err(WorkspaceError::Store(StoreError::Conflict(_)))
        ));
        assert_eq!(store.project_workspaces(place).await.unwrap(), now);
        let end = WorkspaceJobEnd::default();
        store.finish_workspace_job(job.id(), &end).await.unwrap();
        drop(job);
        // Nobody else says what was chosen, and another address is not it.
        let said = |metadata: Value, address: Option<&str>| WorkspaceChange {
            metadata: Some(metadata.as_object().cloned()),
            repo_url: address.map(|address| Some(address.to_owned())),
            ..WorkspaceChange::default()
        };
        let forged = said(json!({ ID: "9", "note": "x" }), None);
        let now = store.update_project_workspace(place, two, &forged).await;
        let now = now.unwrap().unwrap();
        assert_eq!(
            (&now["metadata"][ID], &now["metadata"]["note"]),
            (&json!("2"), &json!("x"))
        );
        let new = said(json!({ ID: "9" }), Some("https://github.com/acme/else"));
        let new = store.create_project_workspace(place, &new).await.unwrap();
        assert!(new["metadata"][ID].is_null());
        let new = parse_uuid("id", new["id"].as_str().unwrap()).unwrap();
        store.delete_project_workspace(place, new).await.unwrap();
        let moved = said(json!({ ID: "2" }), Some("https://github.com/acme/else"));
        let now = store.update_project_workspace(place, two, &moved).await;
        assert!(now.unwrap().unwrap()["metadata"][ID].is_null());
        let mut back = said(json!({}), Some("https://github.com/acme/new"));
        back.name = Some("acme/new".to_owned());
        store
            .update_project_workspace(place, two, &back)
            .await
            .unwrap();
        set(&renamed, false, false).await.unwrap();
        // The folder stays without its repository.
        let now = set(&[], false, false).await.unwrap();
        assert_eq!(now.len(), 1);
        assert_eq!(
            (&now[0]["repoUrl"], &now[0]["metadata"]),
            (&Value::Null, &Value::Null)
        );
        assert_eq!(
            (&now[0]["cwd"], &now[0]["name"]),
            (&json!("/srv/two"), &json!("acme/new"))
        );
    }
}
