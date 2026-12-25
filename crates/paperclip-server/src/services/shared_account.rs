//! A shared connection that the server itself asks models with (W4-23, W4-25):
//! who may use it, its credential, and a cost that is booked in the end.

use std::time::Duration;

use axum::http::StatusCode;
use paperclip_db::model_calls::Receipt;
use paperclip_db::{AiConnectionRow, Store, StoreError};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::AppState;
use crate::auth::Actor;
use crate::error::ApiError;
use crate::routes_ai_connections::{
    LOCAL_BOARD, account_secret, active_role, ai_metadata, can_use, grant_audiences,
    open_credential,
};

/// So often a cost is booked again when that fails.
const TRIES: u32 = 3;
const WAIT: Duration = Duration::from_millis(200);

/// Why it cannot be used.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Unavailable {
    NotConfigured,
    Disabled,
    NoConnection,
    IncompatibleConnection,
    AccessDenied,
    ResponsibleUserMissing,
    BudgetBlocked,
}

impl Unavailable {
    pub(crate) fn code(self) -> &'static str {
        match self {
            Self::NotConfigured => "not_configured",
            Self::Disabled => "disabled",
            Self::NoConnection => "connection_unavailable",
            Self::IncompatibleConnection => "incompatible_connection",
            Self::AccessDenied => "access_denied",
            Self::ResponsibleUserMissing => "responsible_user_missing",
            Self::BudgetBlocked => "budget_blocked",
        }
    }
}

/// Why a connection cannot be chosen, also in words.
pub(crate) type NotUsable = (Unavailable, &'static str);

/// The answer when somebody chooses such a connection.
pub(crate) fn refused((why, words): NotUsable) -> ApiError {
    if why == Unavailable::AccessDenied {
        return ApiError::forbidden(words);
    }
    let details = json!({ "code": why.code() });
    ApiError::detailed(StatusCode::UNPROCESSABLE_ENTITY, words, why.code(), details)
}

/// What a feature makes of a connection, by its provider, method and routing.
/// `None` when it cannot use it, and what to say then.
pub(crate) type Fits<T> = (fn(&str, &str, Option<&Value>) -> Option<T>, &'static str);

/// The account, when this person may ask with it (TS `selectDecision`,
/// `selectFastResponse`).
pub(crate) async fn usable<T>(
    store: &Store,
    (company, person): (Uuid, &str),
    (connection, grant): (Uuid, Uuid),
    (fits, misfit): Fits<T>,
) -> Result<Result<(AiConnectionRow, T), NotUsable>, ApiError> {
    let (connection, grant) = (connection.to_string(), grant.to_string());
    let rows = store.list_ai_connection_rows(company).await?;
    let mut rows = rows.into_iter();
    let row = rows.find(|row| {
        row.connection_id == connection && row.grant_id == grant && row.grant_kind == "organization"
    });
    let gone = Unavailable::NoConnection;
    let Some(row) = row else {
        return Ok(Err((gone, "Shared AI connection unavailable")));
    };
    let fitting = ai_metadata(&row.config_json)
        .and_then(|(provider, method, routing)| fits(&provider, &method, routing.as_ref()));
    let Some(fitting) = fitting else {
        return Ok(Err((Unavailable::IncompatibleConnection, misfit)));
    };
    let is_well = row.enabled && row.status == "active" && row.health_status == "ok";
    if !is_well || row.grant_status != "active" {
        return Ok(Err((gone, "Reconnect or enable this connection")));
    }
    let denied = Unavailable::AccessDenied;
    if person != LOCAL_BOARD && active_role(store, company, person).await?.is_none() {
        return Ok(Err((denied, "Active responsible user required")));
    }
    let audiences = grant_audiences(store, company).await?;
    let audience = audiences.get(&row.grant_id).map_or(&[][..], Vec::as_slice);
    if !can_use(&row.grant_kind, None, person, audience) {
        return Ok(Err((denied, "Connection is not shared with this user")));
    }
    Ok(Ok((row, fitting)))
}

/// The secret with its version, and the credential in it.
pub(crate) type Credential = (Option<(Uuid, i64)>, String);

/// What to ask an account with, which is nothing for a server that wants no
/// credential. `None` when it cannot be opened.
pub(crate) async fn opened(
    state: &AppState,
    actor: &Actor,
    (company, person): (Uuid, &str),
    account: &AiConnectionRow,
) -> Option<Credential> {
    let routing = ai_metadata(&account.config_json).and_then(|found| found.2);
    if routing.is_some_and(|routing| routing["auth"] == "none") {
        return Some((None, String::new()));
    }
    let found = async {
        // The version first: when it changes after this, nothing is sent.
        let secret = account_secret(&state.store, company, account).await?;
        let key = open_credential(state, actor, company, person, account).await?;
        Ok::<_, ApiError>((Some((secret.id, secret.version)), key))
    };
    match found.await {
        Ok(found) => Some(found),
        Err(err) => {
            tracing::warn!(%company, ?err, "a credential for the server cannot be opened");
            None
        }
    }
}

/// Book a cost, again when that fails. When this fails too, the call is found
/// later as a forgotten one.
pub(crate) async fn booked<F>(id: Uuid, book: impl Fn() -> F) -> Result<(), StoreError>
where
    F: Future<Output = Result<(), StoreError>>,
{
    let mut tried = 1;
    loop {
        match book().await {
            Err(err) if tried < TRIES => {
                tracing::warn!(%id, %err, "the cost of a model is not booked yet");
                tokio::time::sleep(WAIT * tried).await;
                tried += 1;
            }
            done => return done,
        }
    }
}

pub(crate) fn usage_json(receipt: &Receipt) -> Value {
    json!({
        "inputTokens": receipt.input_tokens,
        "outputTokens": receipt.output_tokens,
        "costCents": receipt.cents(),
        "costStatus": receipt.status(),
    })
}
