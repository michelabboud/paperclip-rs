//! Keeping the sign-in of a grant usable: one of GitHub (contract
//! `docs/plans/2026-12-14-github-sign-in-contract.md`, slice 3), or of an app that
//! somebody signed in to on its page (P129).
//!
//! GitHub takes a refresh token one time. So once it was sent and no answer
//! can be read, nobody knows whether it still works: the person signs in
//! again, and it is not sent a second time. Most other apps take one more often,
//! so there it is tried again; one that was spent is refused.

use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex, PoisonError};
use std::time::Duration;

use paperclip_db::grant_renewal::{Ending, GrantToRenew, RenewedTokens};
use paperclip_db::{CompleteGithubSigninSecret, Store, StoreError};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;
use tokio_util::task::TaskTracker;
use uuid::Uuid;

use crate::auth::sha256_hex;
use crate::routes_cimd::CLIENT_METADATA_PATH;
use crate::routes_github_oauth::{
    GitHubHttpError, GithubTokens, client_secret_name, renew_github_tokens, revoke_github_token,
    validate_github_base,
};
use crate::services::app_sign_in::{
    client_of, ends_in, forget_client, has_lost_client, is_from_page, sealed,
};
use crate::services::oauth_servers::{Client, granted, words};
use crate::services::secrets::SecretProvider;

/// Before it ends, so that nothing begins with one that ends meanwhile.
const EARLY: time::Duration = time::Duration::minutes(5);
/// The same for other apps. Some give tokens that last a few minutes.
const EARLY_ELSEWHERE: time::Duration = time::Duration::minutes(1);
/// Well above what one request to GitHub takes.
const LEASE: time::Duration = time::Duration::seconds(120);
/// One that GitHub refuses right after it was renewed is not renewed again.
const SETTLED: time::Duration = time::Duration::minutes(1);
/// How long somebody waits for whoever renews.
const WAIT: Duration = Duration::from_secs(30);
const LOOK_AGAIN: Duration = Duration::from_millis(500);
/// For the renewals that go on when the server is told to stop. One of ChatGPT
/// may take a minute, and is saved then.
const DRAIN: Duration = Duration::from_secs(75);

/// Those that go on, whoever waits for them.
static RENEWING: LazyLock<TaskTracker> = LazyLock::new(TaskTracker::new);

/// Do this also when nobody waits for it any more. The server ends after it.
pub(crate) fn on_its_own<T: Send + 'static>(
    work: impl Future<Output = T> + Send + 'static,
) -> tokio::task::JoinHandle<T> {
    RENEWING.spawn(work)
}

/// Sign-ins GitHub refused, by grant, with when they were last renewed. They
/// are renewed before their time.
#[derive(Debug, Clone, Default)]
pub struct Refused(Arc<Mutex<HashMap<String, Option<String>>>>);

impl Refused {
    pub fn note(&self, grant_id: &str, refreshed_at: Option<&str>) {
        let mut all = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        all.insert(grant_id.to_owned(), refreshed_at.map(str::to_owned));
    }

    fn is_noted(&self, found: &GrantToRenew) -> bool {
        let all = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        all.get(&found.id) == Some(&found.refreshed_at)
    }

    fn forget(&self, grant_id: &str) {
        let mut all = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        all.remove(grant_id);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SignIn {
    /// Its token can be used, as it is saved now.
    Usable,
    /// Somebody has to sign in again.
    Ended,
    /// Not now, for this reason. It can be another time.
    Later(&'static str),
}

const BUSY: &str = "This GitHub sign-in is being renewed. Try again shortly.";
const NOT_REACHED: &str = "GitHub could not be reached to renew this sign-in. Try again shortly.";
const WRONG_APP: &str = "GitHub refused the client id or secret of this connection. An \
     administrator has to correct them.";
const NOT_SET_UP: &str = "This GitHub sign-in cannot be renewed, as the connection has no client \
     id or secret, or the server has no web address of GitHub. An administrator has to set them.";
const REFUSED: &str = "GitHub did not renew this sign-in. Try again later.";

/// What is told when a sign-in cannot be renewed now.
struct Told {
    busy: &'static str,
    not_reached: &'static str,
    wrong_app: &'static str,
    not_set_up: &'static str,
    refused: &'static str,
}

const OF_GITHUB: Told = Told {
    busy: BUSY,
    not_reached: NOT_REACHED,
    wrong_app: WRONG_APP,
    not_set_up: NOT_SET_UP,
    refused: REFUSED,
};

const OF_AN_APP: Told = Told {
    busy: "This sign-in is being renewed. Try again shortly.",
    not_reached: "The app could not be reached to renew this sign-in. Try again shortly.",
    wrong_app: "The app does not know the client id or secret of this connection any more. \
         Somebody has to sign in again.",
    not_set_up: "This sign-in cannot be renewed, as the client of its connection is another \
         one by now. Somebody has to sign in again.",
    refused: "The app did not renew this sign-in. Try again later.",
};

/// What renewing needs.
#[derive(Clone)]
pub struct Renewal {
    pub store: Store,
    pub provider: Arc<dyn SecretProvider>,
    pub client: reqwest::Client,
    /// Where tokens are given, and where they are ended.
    pub web_base: Option<String>,
    pub api_base: String,
    pub refused: Refused,
    /// Servers may be in our own network.
    pub may_be_private: bool,
}

/// Who gives a new token.
enum Giver {
    GitHub { web_base: String, app: App },
    App(Client),
}

/// The app somebody signed in with.
struct App {
    id: String,
    secret: String,
}

fn time_of(text: Option<&String>) -> Option<OffsetDateTime> {
    OffsetDateTime::parse(text?, &Rfc3339).ok()
}

impl Renewal {
    /// Have the token of this grant usable for a while: renew it when it ends
    /// soon, or when GitHub refused it.
    pub async fn keep_usable(
        &self,
        company_id: Uuid,
        grant_id: &str,
    ) -> Result<SignIn, StoreError> {
        let until = tokio::time::Instant::now() + WAIT;
        loop {
            let found = self.store.grant_to_renew(company_id, grant_id).await?;
            let Some(found) = found.filter(|found| found.status == "active") else {
                return Ok(SignIn::Ended);
            };
            let now = OffsetDateTime::now_utc();
            let tenant = serde_json::from_str(&found.provider_tenant).unwrap_or_default();
            let is_of_page = is_from_page(&tenant);
            let (told, early) = match is_of_page {
                true => (&OF_AN_APP, EARLY_ELSEWHERE),
                false => (&OF_GITHUB, EARLY),
            };
            let fresh = time_of(found.refreshed_at.as_ref()).is_some_and(|at| now - at < SETTLED);
            let refused = !fresh && self.refused.is_noted(&found);
            let ends = match time_of(found.access_expires_at.as_ref()) {
                Some(ends) => ends,
                // Not every app says when a sign-in ends.
                None if is_of_page && refused && found.refresh_ciphertext.is_some() => now,
                None => return Ok(SignIn::Usable),
            };
            if ends - now > early && !refused {
                return Ok(SignIn::Usable);
            }
            let lasts = ends > now && !refused;
            // With what it still has, when it cannot be renewed now.
            let later = |why| {
                if lasts {
                    SignIn::Usable
                } else {
                    SignIn::Later(why)
                }
            };
            if let Some(lease) = &found.lease_id {
                if time_of(found.lease_expires_at.as_ref()).is_some_and(|ends| ends > now) {
                    if lasts || tokio::time::Instant::now() >= until {
                        return Ok(later(told.busy));
                    }
                    tokio::time::sleep(LOOK_AGAIN).await;
                    continue;
                }
                // Whoever renewed it is gone, and may have sent the token.
                let store = &self.store;
                if is_of_page {
                    store
                        .drop_renewal_lease(company_id, grant_id, lease)
                        .await?;
                    continue;
                }
                store
                    .end_grant_sign_in(company_id, grant_id, Ending::Holder(lease), false)
                    .await?;
                continue;
            }
            let spent = time_of(found.refresh_expires_at.as_ref()).is_some_and(|ends| ends <= now);
            let Some(sealed) = found.refresh_ciphertext.as_ref().filter(|_| !spent) else {
                if lasts {
                    return Ok(SignIn::Usable);
                }
                let store = &self.store;
                let read = Ending::AsRead(found.refreshed_at.as_deref());
                store
                    .end_grant_sign_in(company_id, grant_id, read, false)
                    .await?;
                continue;
            };
            let Some(giver) = self.giver_of(company_id, &found, &tenant).await? else {
                if !lasts && has_lost_client(&found.config, &tenant) {
                    let read = Ending::AsRead(found.refreshed_at.as_deref());
                    self.store
                        .end_grant_sign_in(company_id, grant_id, read, false)
                        .await?;
                    continue;
                }
                return Ok(later(told.not_set_up));
            };
            let refresh = self.provider.decrypt(&company_id.to_string(), sealed);
            let Ok(refresh) = refresh else {
                return Ok(later(told.not_set_up));
            };
            let asked = words(&tenant["oauth"]["requestedScopes"]);
            let lease = Uuid::new_v4().to_string();
            let lease_ends = (now + LEASE).format(&Rfc3339).unwrap_or_default();
            let this = self.clone();
            // On its own from the lease on, so that it ends also when nobody
            // waits any more.
            let done = RENEWING.spawn(async move {
                let taken = this
                    .store
                    .take_renewal_lease(company_id, &found, &lease, &lease_ends)
                    .await?;
                if !taken {
                    return Ok(None);
                }
                let id = &found.id;
                let done = match &giver {
                    Giver::GitHub { web_base, app } => {
                        this.renew(company_id, id, &lease, web_base, app, &refresh)
                            .await
                    }
                    Giver::App(client) => {
                        this.renew_elsewhere(company_id, &found, &lease, client, &refresh, &asked)
                            .await
                    }
                };
                done.map(Some)
            });
            return Ok(match done.await {
                Ok(Ok(None)) => continue,
                Ok(Ok(Some(SignIn::Later(why)))) => later(why),
                Ok(Ok(Some(done))) => done,
                Ok(Err(err)) => return Err(err),
                Err(err) => {
                    tracing::error!(?err, grant_id, "renewing a sign-in broke off");
                    later(told.refused)
                }
            });
        }
    }

    async fn giver_of(
        &self,
        company: Uuid,
        found: &GrantToRenew,
        tenant: &serde_json::Value,
    ) -> Result<Option<Giver>, StoreError> {
        if is_from_page(tenant) {
            let (config, refs) = (found.config.as_str(), found.connection_refs.as_str());
            let of = (config, refs, tenant);
            let (vault, private) = (&*self.provider, self.may_be_private);
            let client = client_of(&self.store, vault, company, of, private).await?;
            return Ok(client.map(Giver::App));
        }
        let Some(web_base) = self.web_base.clone() else {
            return Ok(None);
        };
        let app = self.app_of(company, found).await?;
        Ok(app.map(|app| Giver::GitHub { web_base, app }))
    }

    /// The same for an app that is not GitHub.
    async fn renew_elsewhere(
        &self,
        company_id: Uuid,
        found: &GrantToRenew,
        lease: &str,
        client: &Client,
        refresh: &str,
        asked: &[String],
    ) -> Result<SignIn, StoreError> {
        let (store, grant_id) = (&self.store, found.id.as_str());
        let tokens = match client.renew(refresh).await {
            Ok(tokens) => tokens,
            Err(why) if why.code == Some("invalid_grant") => {
                store
                    .end_grant_sign_in(company_id, grant_id, Ending::Holder(lease), true)
                    .await?;
                return Ok(SignIn::Ended);
            }
            Err(why) => {
                tracing::warn!(grant_id, code = why.code, "a sign-in was not renewed");
                if why.code == Some("invalid_client") {
                    let config = serde_json::from_str(&found.config).unwrap_or_default();
                    let of = (&config, client.id.as_str());
                    forget_client(store, company_id, found.connection_id, of).await;
                    // Nobody can set one right that has no secret. Ours is read by the
                    // server at our address, which can fail for a while.
                    if client.auth == "none" && !client.id.ends_with(CLIENT_METADATA_PATH) {
                        store
                            .end_grant_sign_in(company_id, grant_id, Ending::Holder(lease), true)
                            .await?;
                        return Ok(SignIn::Ended);
                    }
                }
                store
                    .drop_renewal_lease(company_id, grant_id, lease)
                    .await?;
                return Ok(SignIn::Later(match why.code {
                    Some("invalid_client" | "unauthorized_client") => OF_AN_APP.wrong_app,
                    _ if why.is_not_begun => OF_AN_APP.not_reached,
                    _ => OF_AN_APP.refused,
                }));
            }
        };
        let vault = &*self.provider;
        let seal = |plain: &str| sealed(vault, company_id, plain);
        let refresh = tokens.refresh.as_deref().map(seal);
        let saved = match (seal(&tokens.access), refresh) {
            (Some(access), refresh @ (None | Some(Some(_)))) => {
                let renewed = RenewedTokens {
                    access,
                    refresh: refresh.flatten(),
                    access_expires_at: tokens.lasts.map(ends_in),
                    refresh_expires_at: None,
                    keeps_refresh: true,
                    // One that says nothing took nothing away.
                    about: (tokens.scope.as_deref()).map(|scope| granted(Some(scope), asked)),
                };
                store
                    .save_renewed_grant(company_id, grant_id, lease, &renewed)
                    .await
            }
            _ => Ok(false),
        };
        if let Ok(true) = saved {
            self.refused.forget(grant_id);
            return Ok(SignIn::Usable);
        }
        if let Err(err) = &saved {
            tracing::error!(?err, grant_id, "a renewed sign-in was not saved");
        }
        // The old one may be spent. If it is, the app says so the next time.
        store
            .drop_renewal_lease(company_id, grant_id, lease)
            .await?;
        Ok(SignIn::Later(OF_AN_APP.refused))
    }

    async fn app_of(&self, company: Uuid, found: &GrantToRenew) -> Result<Option<App>, StoreError> {
        let config: serde_json::Value = serde_json::from_str(&found.config).unwrap_or_default();
        let id = config["oauth"]["clientId"].as_str().unwrap_or_default();
        let name = client_secret_name(found.connection_id);
        let secret = self.store.get_secret_by_name(company, &name, "company");
        let Some(secret) = secret.await?.filter(|_| !id.is_empty()) else {
            return Ok(None);
        };
        let secret = self
            .provider
            .decrypt(&company.to_string(), &secret.ciphertext);
        Ok(secret.ok().map(|secret| App {
            id: id.to_owned(),
            secret,
        }))
    }

    /// With the lease. From here on the refresh token may be spent.
    async fn renew(
        &self,
        company_id: Uuid,
        grant_id: &str,
        lease: &str,
        web_base: &str,
        app: &App,
        refresh: &str,
    ) -> Result<SignIn, StoreError> {
        let store = &self.store;
        let answer =
            renew_github_tokens(&self.client, web_base, &app.id, &app.secret, refresh).await;
        let code = match &answer {
            Err(GitHubHttpError::Provider { code, .. }) => code.as_deref(),
            _ => None,
        };
        let why = match (&answer, code) {
            (Ok(tokens), _) => {
                return self.save(company_id, grant_id, lease, app, tokens).await;
            }
            (Err(GitHubHttpError::NotOpened), _) => NOT_REACHED,
            (_, Some("bad_refresh_token")) => {
                store
                    .end_grant_sign_in(company_id, grant_id, Ending::Holder(lease), true)
                    .await?;
                return Ok(SignIn::Ended);
            }
            (_, Some("incorrect_client_credentials")) => WRONG_APP,
            // GitHub said that it did not do it, or not so many at once.
            (_, Some(_)) | (Err(GitHubHttpError::Provider { status: 429, .. }), _) => REFUSED,
            (Err(err), None) => {
                tracing::warn!(
                    ?err,
                    grant_id,
                    "no answer to the renewal of a GitHub sign-in"
                );
                store
                    .end_grant_sign_in(company_id, grant_id, Ending::Holder(lease), false)
                    .await?;
                return Ok(SignIn::Ended);
            }
        };
        tracing::warn!(grant_id, why, "a GitHub sign-in was not renewed");
        store
            .drop_renewal_lease(company_id, grant_id, lease)
            .await?;
        Ok(SignIn::Later(why))
    }

    async fn save(
        &self,
        company_id: Uuid,
        grant_id: &str,
        lease: &str,
        app: &App,
        tokens: &GithubTokens,
    ) -> Result<SignIn, StoreError> {
        let seal = |plain: &str| {
            let sealed = self.provider.encrypt(&company_id.to_string(), plain);
            sealed.ok().map(|ciphertext| CompleteGithubSigninSecret {
                value_sha256: sha256_hex(plain),
                fingerprint_sha256: sha256_hex(&ciphertext),
                ciphertext,
            })
        };
        let access = seal(&tokens.access_token);
        let refresh = tokens.refresh_token.as_deref().map(seal);
        let saved = match (access, refresh) {
            (Some(access), refresh @ (None | Some(Some(_)))) => {
                let renewed = RenewedTokens {
                    access,
                    refresh: refresh.flatten(),
                    access_expires_at: tokens.access_expires_at.clone(),
                    refresh_expires_at: tokens.refresh_expires_at.clone(),
                    keeps_refresh: false,
                    about: None,
                };
                let store = &self.store;
                store
                    .save_renewed_grant(company_id, grant_id, lease, &renewed)
                    .await
            }
            _ => Ok(false),
        };
        if let Ok(true) = saved {
            self.refused.forget(grant_id);
            return Ok(SignIn::Usable);
        }
        // Nobody has the new one. The old one is spent.
        if let Err(err) = &saved {
            tracing::error!(?err, grant_id, "a renewed GitHub sign-in was not saved");
        }
        if let Some(base) = validate_github_base(&self.api_base) {
            let (id, secret) = (&app.id, &app.secret);
            revoke_github_token(&self.client, &base, id, secret, &tokens.access_token).await;
        }
        // When this fails too, the lease ends and says the same.
        self.store
            .end_grant_sign_in(company_id, grant_id, Ending::Holder(lease), false)
            .await?;
        Ok(SignIn::Ended)
    }
}

/// Let the renewals that have begun save what they get, before the server
/// ends.
pub async fn finish() {
    RENEWING.close();
    if tokio::time::timeout(DRAIN, RENEWING.wait()).await.is_err() {
        tracing::error!(
            remaining = RENEWING.len(),
            "sign-ins were not renewed in time. Those have to sign in again"
        );
    }
}
