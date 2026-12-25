//! Further repositories for a task (W2-41 T3; TS
//! `services/execution-workspace-repositories.ts`): which ones may be asked
//! for, where they go, and fetching them before a run begins.

use std::collections::BTreeSet;
use std::path::Path;

use paperclip_adapters::git_login::Login;
use paperclip_adapters::git_repositories::{
    REPOSITORIES, Repository, RepositoryError, RepositoryPlan, clear_unfinished, have_repository,
    is_repository_there,
};
use paperclip_db::resource_visibility::ReadScope;
use paperclip_db::task_workspace::TaskWorkspace;
use paperclip_db::workspace_choice::Selection;
use paperclip_db::workspace_repositories::{
    Inherited, LOCAL_BOARD, PREPARATION_FAILED, REF_NOT_FOUND, RepositoryPlace, USUAL_REF,
    WorkspaceRepository,
};
use paperclip_db::{Store, StoreError};
use paperclip_domain::{Agent, HeartbeatRun, Issue};
use serde_json::json;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::auth::sha256_hex;
use crate::error::ApiError;
use crate::services::project_checkout::{Lender, RunHost};
use crate::services::run_folder::{RunFolder, RunFolderError, TOO_LONG, limit};
use crate::services::skill_github_auth::{Person, reachable};
use crate::services::trust_preset::agent_has_standard_trust;
use crate::services::workspace_choice::is_trusted_with;

const MAX_ADDRESS: usize = 2048;
const MAX_REF: usize = 255;
const HOST: &str = "github.com";
/// Of the hash of its address, in the name of its folder.
const NAME_LETTERS: usize = 24;
pub(crate) const NOT_TRUSTED: &str = "Further repositories are fetched only for tasks whose work is trusted. Those that are there \
     already stay.";

/// The address of a public repository, as it is fetched.
pub fn checked_address(address: &str) -> Result<String, ApiError> {
    let wrong = || {
        ApiError::validation(
            "repository.url must be https://github.com/<owner>/<repository>, without a login, \
             query or fragment",
        )
    };
    if address.len() > MAX_ADDRESS {
        return Err(wrong());
    }
    let url = reqwest::Url::parse(address).map_err(|_| wrong())?;
    let plain = url.scheme() == "https"
        && url.host_str() == Some(HOST)
        && url.port().is_none()
        && url.username().is_empty()
        && url.password().is_none()
        && url.query().is_none()
        && url.fragment().is_none();
    let path = url.path();
    let path = path.strip_suffix('/').unwrap_or(path);
    let path = path.strip_suffix(".git").unwrap_or(path);
    let allowed = |c: char| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-');
    let is_name = |part: &str| !matches!(part, "" | "." | "..") && part.chars().all(allowed);
    let mut parts = path.strip_prefix('/').unwrap_or_default().split('/');
    let named = parts.next().is_some_and(is_name) && parts.next().is_some_and(is_name);
    if !plain || !named || parts.next().is_some() {
        return Err(wrong());
    }
    Ok(format!("https://{HOST}{path}"))
}

/// A branch, tag or hash that is no option and no expression for git.
pub fn checked_ref(name: Option<&str>) -> Result<String, ApiError> {
    let name = name.unwrap_or(USUAL_REF);
    let allowed = |c: char| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '/' | '-');
    let fine = name.len() <= MAX_REF
        && name.starts_with(|c: char| c.is_ascii_alphanumeric())
        && name.chars().all(allowed)
        && !name.contains("..")
        && !name.contains("//");
    if !fine {
        return Err(ApiError::validation("ref is not a name for git"));
    }
    Ok(name.to_owned())
}

/// The name of its folder, by its address without regard to capitals.
fn name_of(identity: &str) -> String {
    let hash = sha256_hex(identity);
    format!("task-repo-{}", &hash[..NAME_LETTERS])
}

/// Its folder, from the one the task is worked on in.
pub fn path_of(identity: &str) -> String {
    format!("{REPOSITORIES}/{}", name_of(identity))
}

/// Where the repositories of a task go, or why there is no such place yet.
/// `settled` is whether its agent has a folder of its own set.
pub fn place_of_task(
    issue: &Issue,
    task: &TaskWorkspace,
    settled: bool,
) -> Result<RepositoryPlace, ApiError> {
    let own = RepositoryPlace::Task(issue.id);
    match task.waiting()? {
        Some(Selection::TaskDirectory {}) => return Ok(own),
        Some(_) => {
            return Err(ApiError::conflict(
                "The next run of this task takes over another workspace. Ask for the repository \
                 after that.",
            ));
        }
        None => {}
    }
    if task.chosen()? == Some(Selection::TaskDirectory {}) {
        return Ok(own);
    }
    if let Some(id) = task.bound {
        return Ok(RepositoryPlace::Worktree(id));
    }
    if issue.project_id.is_none() && task.project_workspace_id.is_none() && !settled {
        return Ok(own);
    }
    Err(ApiError::conflict(
        "This task has no working copy of its own yet. Start it once, or choose a folder of its \
         own for it, then ask for the repository.",
    ))
}

/// Whether nothing is where the repository would be. When that cannot be said,
/// something is.
pub(crate) async fn is_absent(root: Option<&Path>, relative: &str) -> bool {
    let name = relative.rsplit('/').next().unwrap_or(relative);
    match root {
        Some(root) => matches!(is_repository_there(root, name).await, Ok(false)),
        None => false,
    }
}

/// An error without the folders of the host, which are for whoever runs it.
pub(super) fn shown_error(err: &dyn std::error::Error, root: &Path) -> String {
    let mut said = err.to_string();
    let real = std::fs::canonicalize(root);
    for folder in [real.as_deref().ok(), Some(root)].into_iter().flatten() {
        said = said.replace(&*folder.to_string_lossy(), "<task folder>");
    }
    said
}

/// A run that is about to begin, and what it may take.
pub(crate) struct Fetching<'a> {
    pub store: &'a Store,
    pub agent: &'a Agent,
    pub run: &'a HeartbeatRun,
    pub issue: &'a Issue,
    pub until: Instant,
    pub cancelled: &'a CancellationToken,
    pub host: &'a RunHost,
}

impl Fetching<'_> {
    /// Have the repositories there that were asked for. What to say of them.
    pub async fn fetch_all(&self, folder: &RunFolder) -> Result<Vec<String>, RunFolderError> {
        let Self {
            store, run, issue, ..
        } = *self;
        let own = RepositoryPlace::Task(issue.id);
        let place = match folder.worktree_id {
            Some(id) => RepositoryPlace::Worktree(id),
            None if folder.own => own,
            None => {
                let mut places = vec![own];
                let task = store.task_workspace(issue.id).await?;
                places.extend(task.bound.map(RepositoryPlace::Worktree));
                let mut asked = false;
                for place in places {
                    let there = store.repositories_in(run.company_id, place).await?;
                    asked = asked || !there.is_empty();
                }
                let said = "Further repositories were asked for in the folder or worktree of this \
                     task, and this run works elsewhere, so they are not there.";
                return Ok(asked.then(|| said.to_owned()).into_iter().collect());
            }
        };
        clear_unfinished(&folder.cwd)
            .await
            .map_err(|err| RunFolderError::Refused(shown_error(&err, &folder.cwd)))?;
        let mut wanted = store.repositories_in(run.company_id, place).await?;
        let mut said = Vec::new();
        if wanted.is_empty() && place == own {
            let inherited = self.inherit().await?;
            wanted = inherited.taken;
            said.extend(inherited.left.iter().map(|url| {
                format!(
                    "The repository {url} was chosen for the task above this one alone. Somebody \
                     who reaches it can choose it for this task too."
                )
            }));
        }
        for one in &wanted {
            self.fetch(&folder.cwd, one).await?;
        }
        Ok(said)
    }

    /// Those of the task above, for the first run of one that is new.
    async fn inherit(&self) -> Result<Inherited, RunFolderError> {
        let (store, issue) = (self.store, self.issue);
        let company_id = self.run.company_id;
        if issue.parent_id.is_none() {
            return Ok(Inherited::default());
        }
        let inherited = store.inherit_repositories(company_id, issue.id, self.run.id);
        let inherited = inherited.await?;
        let taken = &inherited.taken;
        if !taken.is_empty() {
            let ids: Vec<_> = taken.iter().map(|one| one.id).collect();
            let details = json!({ "issueId": issue.id, "projectId": issue.project_id,
                "repositoryIds": ids, "applies": "current_admission" });
            let (by, action) = ("workspace-preparation", "workspace.repository.requested");
            let run = Some(self.run.id);
            let id = issue.id.to_string();
            let filed = store.log_activity(
                company_id, "system", by, action, "issue", &id, None, run, &details,
            );
            if let Err(err) = filed.await {
                tracing::error!(?err, %id, action, "not filed in the activity feed");
            }
        }
        Ok(inherited)
    }

    /// With a sign-in of whoever chose it, if they still reach this very
    /// repository, and still see the task.
    pub(crate) async fn login(
        &self,
        wanted: &WorkspaceRepository,
    ) -> Result<Login, RunFolderError> {
        let private = |why: &str| {
            RunFolderError::Refused(format!(
                "It does not exist, or not everybody may read it. {why}"
            ))
        };
        let (Some(chosen), Some(by)) = (&wanted.catalog_repository_id, &wanted.chosen_by_user_id)
        else {
            return Err(private(
                "Somebody who reaches it can choose it from the list of GitHub repositories.",
            ));
        };
        let Some(github) = &self.host.github else {
            return Err(private("This server cannot use sign-ins of github.com."));
        };
        if !self.is_trusted().await? {
            return Err(private(NOT_TRUSTED));
        }
        let gone = "Whoever chose it cannot use it here any more. Choose it again.";
        let (store, company_id) = (self.store, self.run.company_id);
        let trusted = by == LOCAL_BOARD;
        if trusted {
            if !github.local {
                return Err(private(gone));
            }
        } else {
            let ids = BTreeSet::from([self.issue.id]);
            let scope = ReadScope::User(by.clone());
            let seen = store.readable_issue_ids(company_id, &scope, &ids).await?;
            if seen.is_empty() {
                return Err(private(gone));
            }
        }
        let person = Person {
            user: (!trusted).then(|| by.clone()),
            trusted,
            by_agent: false,
        };
        let found = reachable(store, company_id, &person).await;
        let found = found.map_err(|err| private(&err.to_string()))?;
        let sign_ins = found.into_iter().flat_map(|one| {
            let id = one.connection.id;
            one.grants.into_iter().map(move |grant| (id, grant))
        });
        let lender = Lender {
            person,
            sign_ins: sign_ins.collect(),
        };
        let address = &wanted.repo_url;
        let login = github.login(store, self.run, &lender, address, chosen, self.cancelled);
        login.await.map_err(|why| private(&why))
    }

    /// As anybody could, or else for whoever chose it.
    async fn have(
        &self,
        mut plan: RepositoryPlan,
        wanted: &WorkspaceRepository,
    ) -> Result<Result<Repository, RepositoryError>, RunFolderError> {
        let found = have_repository(&plan).await;
        if !matches!(found, Err(RepositoryError::NotPublic)) {
            return Ok(found);
        }
        plan.login = Some(self.login(wanted).await?);
        Ok(have_repository(&plan).await)
    }

    async fn fetch(&self, root: &Path, wanted: &WorkspaceRepository) -> Result<(), RunFolderError> {
        let store = self.store;
        let name = name_of(&wanted.repository_identity);
        let shown = &wanted.repo_url;
        let refused = |why: &str| {
            let said = format!("The repository {shown} is not ready for this task: {why}");
            RunFolderError::Refused(said)
        };
        if !is_repository_there(root, &name).await? {
            if !self.is_trusted().await? {
                return Err(refused(NOT_TRUSTED));
            }
        } else if wanted.state == "ready" {
            // It is as whoever works there left it.
            return Ok(());
        }
        if !store.begin_repository(wanted).await? {
            return Err(refused("somebody changed the request for it. Try again."));
        }
        let plan = RepositoryPlan {
            root: root.to_owned(),
            name,
            address: wanted.repo_url.clone(),
            reference: Some(wanted.requested_ref.clone()).filter(|name| name != USUAL_REF),
            request: wanted.id.to_string(),
            known: wanted.pinned_commit.is_some(),
            login: None,
        };
        let found = tokio::select! {
            found = tokio::time::timeout_at(limit(self.until), self.have(plan, wanted)) => found,
            () = self.cancelled.cancelled() => {
                // Nothing is wrong with it.
                store.leave_repository(wanted.id, None).await?;
                return Err(RunFolderError::Cancelled);
            }
        };
        let why = match found {
            Ok(Ok(Ok(Repository::There))) => {
                return Ok(store.end_repository(wanted.id, None).await?);
            }
            Ok(Ok(Ok(Repository::Fetched { commit, branch }))) => {
                let fetched = Some((commit.as_str(), branch.as_deref()));
                return Ok(store.end_repository(wanted.id, fetched).await?);
            }
            Ok(Err(err)) => {
                store
                    .leave_repository(wanted.id, Some(PREPARATION_FAILED))
                    .await?;
                match err {
                    RunFolderError::Refused(why) => why,
                    err => return Err(err),
                }
            }
            Ok(Ok(Err(err))) => {
                let failure = match err {
                    RepositoryError::NoRef(_) => REF_NOT_FOUND,
                    _ => PREPARATION_FAILED,
                };
                store.leave_repository(wanted.id, Some(failure)).await?;
                shown_error(&err, root)
            }
            Err(_) => {
                let failure = Some(PREPARATION_FAILED);
                store.leave_repository(wanted.id, failure).await?;
                TOO_LONG.to_owned()
            }
        };
        Err(refused(&why))
    }

    async fn is_trusted(&self) -> Result<bool, StoreError> {
        let (store, issue, agent) = (self.store, self.issue, self.agent.id);
        let company_id = self.run.company_id;
        Ok(
            agent_has_standard_trust(store, company_id, agent, Some(self.run.id)).await?
                && is_trusted_with(store, issue, agent).await?,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_public_repository_is_an_address() {
        for (address, expected) in [
            (
                "https://github.com/Acme/site",
                Some("https://github.com/Acme/site"),
            ),
            (
                "https://github.com/acme/site.git",
                Some("https://github.com/acme/site"),
            ),
            (
                "https://GitHub.com/acme/site/",
                Some("https://github.com/acme/site"),
            ),
            (
                "https://github.com:443/acme/site",
                Some("https://github.com/acme/site"),
            ),
            ("http://github.com/acme/site", None),
            ("ssh://git@github.com/acme/site", None),
            ("git@github.com:acme/site", None),
            ("file:///etc", None),
            ("https://github.com.example.test/acme/site", None),
            ("https://127.0.0.1/acme/site", None),
            ("https://me@github.com/acme/site", None),
            ("https://me:word@github.com/acme/site", None),
            ("https://github.com:8443/acme/site", None),
            ("https://github.com/acme/site?x=1", None),
            ("https://github.com/acme/site#x", None),
            ("https://github.com/acme", None),
            ("https://github.com/acme/site/tree/main", None),
            ("https://github.com/acme/%2e%2e", None),
            ("https://github.com/acme//site", None),
            ("https://github.com/acme/si te", None),
            ("--upload-pack=x", None),
        ] {
            let found = checked_address(address).ok();
            assert_eq!(found.as_deref(), expected, "{address}");
        }
    }

    #[test]
    fn a_ref_is_a_name_and_nothing_more() {
        for name in ["main", "side/one", "v1.2", "0a1b2c", "HEAD"] {
            assert_eq!(checked_ref(Some(name)).unwrap(), name);
        }
        assert_eq!(checked_ref(None).unwrap(), "HEAD");
        let long = "a".repeat(256);
        for name in [
            "", "-b", "a..b", "a//b", "a~1", "a^{}", "a:b", "@{u}", "a b", &long,
        ] {
            assert!(checked_ref(Some(name)).is_err(), "{name}");
        }
    }

    #[test]
    fn the_folder_is_named_as_in_the_original() {
        let path = path_of("https://github.com/acme/site");
        let name = path.strip_prefix(".paperclip-repositories/task-repo-");
        assert_eq!(name.map(str::len), Some(24), "{path}");
        assert_ne!(path, path_of("https://github.com/acme/sites"));
    }
}
