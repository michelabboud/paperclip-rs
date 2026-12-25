//! Renews a sign-in to ChatGPT that ran out while no agent worked with it (P88;
//! TS `refreshQuotaCredential` in `services/ai-connections.ts`). What it is
//! renewed with works once, so that whatever comes back has to be saved.

use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex, PoisonError};
use std::time::Duration;

use paperclip_db::AiConnectionRow;
use paperclip_db::ai_connections::AiCredentialMaterial;
use paperclip_domain::now;
use serde_json::{Value, json};
use time::format_description::well_known::Rfc3339;
use tokio::sync::OwnedMutexGuard;
use uuid::Uuid;

use crate::AppState;
use crate::auth::{Actor, sha256_hex};
use crate::routes_ai_connections::{Opener, open_for, opener_of, plan_accounts};
use crate::services::ai_account_probe::ProbeFailure;
use crate::services::github_renewal::on_its_own;
use crate::services::secrets::global_provider;

/// So often it is saved, when that fails.
const TRIES: u32 = 3;
const WAIT: Duration = Duration::from_millis(200);

/// So long after a run broke off, its sign-in may still have to be saved: they
/// are looked for every five minutes.
const LEFT_FOR: Duration = Duration::from_secs(10 * 60);

type Turns = Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>;
static TURNS: LazyLock<Turns> = LazyLock::new(Turns::default);

/// Wait until nobody else renews the sign-in of this account, or lends it.
pub(super) async fn turn_of(grant: &str) -> OwnedMutexGuard<()> {
    let turn = {
        let mut turns = TURNS.lock().unwrap_or_else(PoisonError::into_inner);
        turns.retain(|_, turn| Arc::strong_count(turn) > 1);
        turns.entry(grant.to_owned()).or_default().clone()
    };
    turn.lock_owned().await
}

/// How often each account is lent now, also to a run that was called off and has
/// not ended, or to a test of settings.
static LENT: LazyLock<Mutex<HashMap<String, usize>>> = LazyLock::new(Mutex::default);

/// An account is lent until this is dropped. It is taken in its turn.
#[derive(Debug)]
pub(crate) struct Lent(String);

impl Lent {
    pub(crate) fn of(grant: &str) -> Self {
        let mut lent = LENT.lock().unwrap_or_else(PoisonError::into_inner);
        *lent.entry(grant.to_owned()).or_default() += 1;
        Self(grant.to_owned())
    }

    fn is_out(grant: &str) -> bool {
        let lent = LENT.lock().unwrap_or_else(PoisonError::into_inner);
        lent.contains_key(grant)
    }
}

impl Drop for Lent {
    fn drop(&mut self) {
        let mut lent = LENT.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(times) = lent.get_mut(&self.0) {
            *times -= 1;
            if *times == 0 {
                lent.remove(&self.0);
            }
        }
    }
}

/// A sign-in, with its secret and version.
pub(super) type SignIn = (String, (Uuid, i64));

fn text(value: &Value) -> Option<&str> {
    value.as_str().filter(|text| !text.is_empty())
}

/// The sign-in with what the provider gave for it.
fn renewed(old: &Value, given: &Value) -> Option<String> {
    text(&given["access_token"])?;
    let mut new = old.clone();
    for key in ["access_token", "refresh_token", "id_token"] {
        if let Some(token) = text(&given[key]) {
            new["tokens"][key] = json!(token);
        }
    }
    new["last_refresh"] = json!(now().format(&Rfc3339).ok()?);
    Some(new.to_string())
}

struct Renewal {
    state: AppState,
    who: Opener,
    company: Uuid,
    person: String,
    row: AiConnectionRow,
    /// What the provider did not take.
    refused: String,
}

impl Renewal {
    /// The account as it is now, if this person may still work with it.
    async fn current(&self) -> Result<(AiConnectionRow, String, (Uuid, i64)), ProbeFailure> {
        let gone = ProbeFailure::ProviderUnavailable;
        let store = &self.state.store;
        let accounts = plan_accounts(store, self.company, &self.person).await;
        let mut accounts = accounts.map_err(|_| gone)?.into_iter();
        let account = accounts.find(|account| {
            account.row.connection_id == self.row.connection_id
                && account.row.grant_id == self.row.grant_id
        });
        let account = account.filter(|account| account.is_connected).ok_or(gone)?;
        let provider = global_provider(&self.state.config);
        let (who, person) = (&self.who, &self.person);
        let opened = open_for(store, provider, who, self.company, person, &account.row).await;
        let (value, seen) = opened.map_err(|_| gone)?;
        Ok((account.row, value, seen))
    }

    async fn run(self) -> Result<SignIn, ProbeFailure> {
        let later = ProbeFailure::ProviderUnavailable;
        let _turn = turn_of(&self.row.grant_id).await;
        let (row, current, seen) = self.current().await?;
        if current != self.refused {
            // Somebody else renewed it, or signed in again.
            return Ok((current, seen));
        }
        let store = &self.state.store;
        // A program renews its sign-in itself, and saves it when it ends.
        let is_lent = store
            .may_be_lent(self.company, &row.grant_id, now() - LEFT_FOR)
            .await;
        if Lent::is_out(&row.grant_id) || is_lent.map_err(|_| later)? {
            return Err(later);
        }
        let refused = ProbeFailure::AuthenticationRequired;
        let old: Value = serde_json::from_str(&current).map_err(|_| refused)?;
        let token = text(&old["tokens"]["refresh_token"]).ok_or(refused)?;
        // Nor is it begun when all is to rest.
        let _under_way = self.state.drain.planned().ok_or(later)?;
        let reader = self.state.ai_account_reader.clone();
        let given = reader.renew(token.to_owned()).await?;
        let new = renewed(&old, &Value::Object(given)).ok_or(ProbeFailure::InvalidResponse)?;
        self.save(&row, seen, new).await
    }

    /// Save it, unless the account has another one by now. That one is given then.
    async fn save(
        &self,
        row: &AiConnectionRow,
        seen: (Uuid, i64),
        new: String,
    ) -> Result<SignIn, ProbeFailure> {
        let (store, company) = (&self.state.store, self.company);
        for tried in 1..=TRIES {
            let saves = async {
                let provider =
                    global_provider(&self.state.config).map_err(|err| err.to_string())?;
                let ciphertext = provider.encrypt(&company.to_string(), &new);
                let ciphertext = ciphertext.map_err(|err| err.to_string())?;
                let material = AiCredentialMaterial {
                    value_sha256: sha256_hex(&new),
                    fingerprint_sha256: sha256_hex(&ciphertext),
                    ciphertext,
                };
                let saved = store.renew_ai_credential(company, &row.grant_id, seen, &material);
                saved.await.map_err(|err| err.to_string())
            };
            match saves.await {
                // When not, it was saved the last time, though that seemed to
                // fail, or somebody signed in again.
                Ok(is_saved) => {
                    if is_saved {
                        self.tell(row).await;
                    }
                    let current = self.current().await;
                    return current.map(|(_, current, seen)| (current, seen));
                }
                Err(err) => {
                    tracing::warn!(%company, grant = row.grant_id, err, "a renewed sign-in is not saved yet");
                    tokio::time::sleep(WAIT * tried).await;
                }
            }
        }
        tracing::error!(%company, grant = row.grant_id, "a renewed sign-in is lost, somebody has to sign in again");
        Err(ProbeFailure::ProviderUnavailable)
    }

    async fn tell(&self, row: &AiConnectionRow) {
        let details = json!({ "provider": "openai", "grantId": row.grant_id });
        let told = self.state.store.log_activity(
            self.company,
            "system",
            "quota",
            "ai_connection.credential_refreshed",
            "tool_connection",
            &row.connection_id,
            None,
            None,
            &details,
        );
        if let Err(err) = told.await {
            tracing::error!(%err, "it was not filed that a sign-in was renewed");
        }
    }
}

/// Renew the sign-in that was `refused`, and give what the account has then. It
/// goes on when nobody waits for it any more, and the server ends after it.
pub(super) async fn renew(
    state: &AppState,
    actor: &Actor,
    (company, person): (Uuid, &str),
    row: &AiConnectionRow,
    refused: String,
) -> Result<SignIn, ProbeFailure> {
    let renewal = Renewal {
        state: state.clone(),
        who: opener_of(actor, person),
        company,
        person: person.to_owned(),
        row: row.clone(),
        refused,
    };
    let done = on_its_own(renewal.run()).await;
    done.unwrap_or(Err(ProbeFailure::ProviderUnavailable))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_renewed_sign_in_keeps_the_rest() {
        let old = json!({
            "auth_mode": "chatgpt",
            "tokens": { "access_token": "a", "refresh_token": "r", "account_id": "x" },
        });
        let new = renewed(&old, &json!({ "access_token": "b", "refresh_token": "" })).unwrap();
        let new: Value = serde_json::from_str(&new).unwrap();
        assert_eq!(
            new["tokens"],
            json!({ "access_token": "b", "refresh_token": "r", "account_id": "x" })
        );
        assert_eq!(new["auth_mode"], "chatgpt");
        assert!(new["last_refresh"].is_string());
        assert!(renewed(&old, &json!({ "refresh_token": "s" })).is_none());
    }

    #[test]
    fn an_account_is_out_until_all_gave_it_back() {
        let (first, second) = (Lent::of("lent"), Lent::of("lent"));
        drop(first);
        assert!(Lent::is_out("lent") && !Lent::is_out("not lent"));
        drop(second);
        assert!(!Lent::is_out("lent"));
    }

    #[tokio::test]
    async fn one_after_another_has_its_turn() {
        let first = turn_of("one").await;
        let _other = turn_of("two").await;
        let second = tokio::spawn(turn_of("one"));
        tokio::task::yield_now().await;
        assert!(!second.is_finished());
        drop(first);
        second.await.unwrap();
    }
}
