//! The repository of a project that has no folder on this host (P36; TS
//! `ensureManagedProjectWorkspace` and `project-git-authorization.ts`): it is
//! fetched below the folder of this server, as anybody could, or else with
//! the sign-in somebody gave the project.

use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use paperclip_adapters::git_login::Login;
use paperclip_adapters::git_repositories::{
    CheckoutPlan, RepositoryError, checkout_in, have_checkout, is_checked_out,
};
use paperclip_db::project_workspaces::TaskFolder;
use paperclip_db::resource_visibility::ReadScope;
use paperclip_db::workspace_repositories::LOCAL_BOARD;
use paperclip_db::{Store, StoreError};
use paperclip_domain::{Agent, HeartbeatRun, Issue};
use serde_json::Value;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::AppState;
use crate::auth::{Actor, sha256_hex};
use crate::config::DeploymentMode;
use crate::services::run_folder::{RunFolderError, limit, make_private};
use crate::services::secrets::{SecretProvider, global_provider};
use crate::services::skill_github_auth::{
    Person, SkillScanCaller, SkillScanFallback, is_refreshable,
};
use crate::services::skill_github_http::SharedGitHubDeps;
use crate::services::trust_preset::agent_has_standard_trust;
use crate::services::workspace_choice::is_trusted_with;
use crate::services::workspace_repositories::{checked_address, checked_ref, shown_error};

/// Below the folder of this server.
const CHECKOUTS: &str = "project-repositories";
/// Of the hash of the address, in the name of a folder.
const ADDRESS_LETTERS: usize = 16;
const WEB: &str = "https://github.com";
const API: &str = "https://api.github.com";
const TOO_LONG: &str = "The repository of this task's project was not there in time. Try again.";

/// What it takes to use the sign-ins people have at github.com.
#[derive(Clone)]
pub struct GitHubAccess {
    pub(crate) shared: SharedGitHubDeps,
    pub(crate) api_base: String,
    pub(crate) provider: Arc<dyn SecretProvider>,
    /// Whoever is at this host is the board of the installation.
    pub(crate) local: bool,
}

/// Whose sign-ins are used, and which of them.
pub(crate) struct Lender {
    pub person: Person,
    /// Connections, each with a grant, or with the credential that all share.
    pub sign_ins: Vec<(Uuid, Option<String>)>,
}

impl GitHubAccess {
    /// `None` when people sign in at another GitHub: what they get there is
    /// never sent to this one.
    pub fn of(state: &AppState) -> Option<Self> {
        let is = |base: &str, usual: &str| base.trim_end_matches('/') == usual;
        let shared = &state.skill_scan_shared;
        let api_base = &state.config.github_api_base_url;
        let elsewhere = shared.web_base.as_ref().is_some_and(|base| !is(base, WEB));
        if elsewhere || !is(api_base, API) {
            return None;
        }
        Some(Self {
            shared: shared.clone(),
            api_base: api_base.clone(),
            provider: global_provider(&state.config).ok()?,
            local: state.config.deployment_mode == DeploymentMode::LocalTrusted,
        })
    }

    /// What git needs for the repository of this address and id, from the
    /// first of these sign-ins that reaches it now; else why there is none.
    pub(super) async fn login(
        &self,
        store: &Store,
        run: &HeartbeatRun,
        lender: &Lender,
        address: &str,
        chosen: &str,
        cancelled: &CancellationToken,
    ) -> Result<Login, String> {
        let shared = self.shared.apart();
        let caller = SkillScanCaller {
            company_id: run.company_id,
            caller_id: format!("run:{}", run.id),
        };
        let person = &lender.person;
        // For the record of who used the secret.
        let actor = Actor::Agent {
            agent_id: run.agent_id,
            company_id: run.company_id,
            responsible_user_id: person
                .user
                .clone()
                .unwrap_or_else(|| LOCAL_BOARD.to_owned()),
            run_id: Some(run.id),
            relayed_human_user_id: None,
        };
        let sign_ins = SkillScanFallback {
            store,
            provider: &self.provider,
            shared: &shared,
            base_url: &self.api_base,
            caller: &caller,
            actor: &actor,
        };
        let name = address.strip_prefix(WEB).unwrap_or_default();
        let path = format!("/repos{name}");
        let mut why = "No GitHub sign-in reaches it any more.".to_owned();
        for (connection_id, grant_id) in &lender.sign_ins {
            // One that is refused is renewed when it is asked for again.
            for again in [true, false] {
                let reader = sign_ins.reader_for(person, *connection_id, grant_id.as_deref());
                let reader = match reader.await {
                    Ok(Some(reader)) => reader,
                    Ok(None) => break,
                    Err(err) => {
                        why = err.to_string();
                        break;
                    }
                };
                match reader.reader.api_path(&path, cancelled).await {
                    Ok(found) if is_meant(&found, name, chosen) => {
                        if let Some(token) = reader.token() {
                            return Ok(Login::new(address, token));
                        }
                        break;
                    }
                    Ok(_) => {
                        why = "GitHub has another repository there than the one that was chosen."
                            .to_owned();
                        break;
                    }
                    Err(err) if again && is_refreshable(&err) => {}
                    Err(err) => {
                        why = format!("The sign-in that may be used does not reach it: {err}");
                        break;
                    }
                }
            }
        }
        Err(why)
    }
}

/// What the host of this server has for runs.
#[derive(Clone, Default)]
pub struct RunHost {
    home: Option<PathBuf>,
    is_local_trusted: bool,
    pub(super) github: Option<GitHubAccess>,
}

impl RunHost {
    /// `home` holds the folders of runs that have no other.
    pub fn at(home: &Path) -> Self {
        Self {
            home: Some(home.to_owned()),
            is_local_trusted: false,
            github: None,
        }
    }

    pub fn with_github(mut self, github: Option<GitHubAccess>) -> Self {
        self.github = github;
        self
    }

    /// Say that the installation has one user, who does not sign in.
    pub fn trusting_all(mut self, is_local_trusted: bool) -> Self {
        self.is_local_trusted = is_local_trusted;
        self
    }

    pub(super) fn is_local_trusted(&self) -> bool {
        self.is_local_trusted
    }

    pub fn home(&self) -> Option<&Path> {
        self.home.as_deref()
    }

    /// The address of a workspace that has no folder, when its repository can
    /// be fetched here.
    pub(crate) fn address_of(&self, workspace: &TaskFolder) -> Option<String> {
        if self.home.is_none() || workspace.cwd.is_some() {
            return None;
        }
        checked_address(workspace.repo_url.as_deref()?).ok()
    }
}

/// Where work on a project without a folder begins.
pub(crate) struct Checkout {
    pub folder: PathBuf,
    /// What a worktree of it needs to begin at the newest base.
    pub login: Option<Login>,
    /// For whoever reads of the run.
    pub warning: Option<String>,
}

/// A run that needs a checkout.
pub(crate) struct Checkouts<'a> {
    pub store: &'a Store,
    pub host: &'a RunHost,
    pub agent: &'a Agent,
    pub run: &'a HeartbeatRun,
    pub issue: &'a Issue,
    pub until: Instant,
    pub cancelled: &'a CancellationToken,
}

fn refused(why: String) -> RunFolderError {
    RunFolderError::Refused(why)
}

impl Checkouts<'_> {
    /// Have the checkout of this workspace there. What is in it already
    /// stays.
    pub async fn have(
        &self,
        workspace: &TaskFolder,
        address: &str,
        for_worktree: bool,
    ) -> Result<Checkout, RunFolderError> {
        let home = self.host.home().ok_or(RunFolderError::NoFolder)?;
        let all = std::path::absolute(home.join(CHECKOUTS))?;
        let hash = sha256_hex(&address.to_ascii_lowercase());
        let place = all.join(workspace.workspace_id.to_string());
        let place = place.join(&hash[..ADDRESS_LETTERS]);
        let folder = checkout_in(&place);
        if let Some(fetched) = is_checked_out(&place).await? {
            let mut there = Checkout {
                folder,
                login: None,
                warning: None,
            };
            if !for_worktree {
                let other = fetched.reference.filter(|was| *was != workspace.repo_ref);
                there.warning = other.map(|_| {
                    "The ref of the project's workspace was changed after its repository was \
                     fetched. The checkout stays as it is, and may be on another one."
                        .to_owned()
                });
            } else if fetched.took_login {
                // Without one, work goes on from what is there, and says so.
                match self.wait(self.login(workspace, address)).await? {
                    Ok(login) => there.login = Some(login),
                    Err(RunFolderError::Refused(why)) => {
                        tracing::warn!(run_id = %self.run.id, why, "no login for a checkout");
                    }
                    Err(err) => return Err(err),
                }
            }
            return Ok(there);
        }
        if !self.is_trusted().await? {
            return Err(refused(format!(
                "The repository {address} of this task's project is not here yet, and is fetched \
                 only for tasks whose work is trusted."
            )));
        }
        let reference = workspace.repo_ref.as_deref();
        let reference = reference.map(|name| checked_ref(Some(name))).transpose();
        let reference = reference.map_err(|_| {
            let why = "The ref of the project's workspace is not a name for git. Correct it.";
            refused(why.to_owned())
        })?;
        make_private(&all, &place).await?;
        let mut plan = CheckoutPlan {
            place,
            address: address.to_owned(),
            reference,
            login: None,
        };
        let mut found = self.wait(have_checkout(&plan)).await?;
        if matches!(found, Err(RepositoryError::NotPublic)) {
            plan.login = Some(self.wait(self.login(workspace, address)).await??);
            found = self.wait(have_checkout(&plan)).await?;
        }
        found.map_err(|err| {
            let why = shown_error(&err, &plan.place);
            refused(format!(
                "The repository {address} of this task's project could not be fetched: {why}"
            ))
        })?;
        Ok(Checkout {
            folder,
            login: plan.login.filter(|_| for_worktree),
            warning: None,
        })
    }

    async fn wait<T>(&self, work: impl Future<Output = T>) -> Result<T, RunFolderError> {
        tokio::select! {
            done = tokio::time::timeout_at(limit(self.until), work) => {
                done.map_err(|_| refused(TOO_LONG.to_owned()))
            }
            () = self.cancelled.cancelled() => Err(RunFolderError::Cancelled),
        }
    }

    /// The sign-in somebody gave the project, if all that it was given for
    /// still holds, and GitHub says that it reaches this very repository.
    pub(crate) async fn login(
        &self,
        workspace: &TaskFolder,
        address: &str,
    ) -> Result<Login, RunFolderError> {
        let private = |why: &str| {
            refused(format!(
                "The repository {address} of this task's project does not exist, or not everybody \
                 may read it. {why}"
            ))
        };
        let Some(github) = &self.host.github else {
            return Err(private("This server cannot use sign-ins of github.com."));
        };
        if !self.is_trusted().await? {
            return Err(private(
                "A sign-in is used only for tasks whose work is trusted.",
            ));
        }
        // Anybody who may change the project can write an address, agents too.
        // Who gave the sign-in did not mean those.
        let Some(chosen) = &workspace.repository_id else {
            return Err(private(
                "A sign-in is used only for repositories chosen from the list of the project. \
                 Choose it there, then try again.",
            ));
        };
        let (store, company_id) = (self.store, self.run.company_id);
        let project_id = workspace.project_id;
        let none = "Let the project use a GitHub sign-in that reaches it, then try again.";
        let given = store.project_git_authorization(company_id, project_id);
        let given = given.await?.ok_or_else(|| private(none))?;
        let giver = ReadScope::User(given.user_id.clone());
        if !store
            .project_readable(company_id, &giver, project_id)
            .await?
        {
            return Err(private(none));
        }
        // They gave it themselves, so it is not the agent that asks.
        let lender = Lender {
            person: Person {
                user: Some(given.user_id),
                trusted: false,
                by_agent: false,
            },
            sign_ins: vec![(given.connection_id, Some(given.grant_id))],
        };
        let login = github.login(store, self.run, &lender, address, chosen, self.cancelled);
        login.await.map_err(|why| private(&why))
    }

    async fn is_trusted(&self) -> Result<bool, StoreError> {
        let (store, issue, agent) = (self.store, self.issue, self.agent.id);
        let run = Some(self.run.id);
        Ok(
            agent_has_standard_trust(store, self.run.company_id, agent, run).await?
                && is_trusted_with(store, issue, agent).await?,
        )
    }
}

/// Whether GitHub speaks of the repository of this name, and of the one that
/// was chosen.
fn is_meant(found: &Value, name: &str, chosen: &str) -> bool {
    let named = found["full_name"].as_str().unwrap_or_default();
    let id = found["id"].as_u64().map(|id| id.to_string());
    id.as_deref() == Some(chosen) && named.eq_ignore_ascii_case(name.trim_start_matches('/'))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn sign_ins_are_for_the_github_they_are_from() {
        for (web, api, used) in [
            (WEB, API, true),
            ("https://github.com/", "https://api.github.com/", true),
            ("https://git.example.test", API, false),
            (WEB, "https://git.example.test/api/v3", false),
        ] {
            let home = std::env::temp_dir().join(format!("paperclip-p36-{}", Uuid::new_v4()));
            let config = crate::config::Config::from_getter(move |key| match key {
                "PAPERCLIP_HOME" => Some(home.to_string_lossy().into_owned()),
                _ => None,
            });
            let store = Store::connect_memory().await.unwrap();
            let mut state = AppState::new(store, config.unwrap());
            state.skill_scan_shared.web_base = Some(web.to_owned());
            state.config.github_api_base_url = api.to_owned();
            assert_eq!(GitHubAccess::of(&state).is_some(), used, "{web} {api}");
        }
    }
}
