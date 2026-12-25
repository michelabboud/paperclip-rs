//! Asks the model that a company chose for small questions, and books what
//! that costs (W4-25; TS `services/decision-models.ts`). Plan:
//! `docs/plans/parity/w4-25-decision-model.md`.

use std::time::Duration;

use paperclip_db::decision_model::{Admitted, DecisionAsked, DecisionSettings};
use paperclip_db::model_calls::{INTERRUPTED, Opened, Receipt, Settled};
use paperclip_db::{AiConnectionRow, Store, StoreError};
use serde_json::{Value, json};
use tokio::time::MissedTickBehavior;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::decision_provider::{Ask, DecisionProvider, DecisionRequest, Outcome, Question, ask};
use super::shared_account::{self, Fits, NotUsable, Unavailable, booked, opened, usage_json};
use crate::AppState;
use crate::auth::Actor;
use crate::error::ApiError;
use crate::routes_ai_connections::LOCAL_BOARD;

/// How often to look for questions that nobody waits for any more.
const LOOK: Duration = Duration::from_secs(60);
/// Longer than a provider may take.
const FORGOTTEN: time::Duration = time::Duration::seconds(120);

/// What the test in the settings asks, and what its cost is booked for.
pub const TEST_FEATURE: &str = "settings.test";
pub static TEST_REQUEST: DecisionRequest = DecisionRequest {
    state: "A customer reports being charged twice for an order. The product still works.",
    questions: &[
        Question {
            id: "billing",
            instructions: "Is this a billing problem?",
            ask: Ask::Boolean,
        },
        Question {
            id: "team",
            instructions: "Which team should handle the request?",
            ask: Ask::Choice(&[
                ("billing", "Charges and payments"),
                ("technical", "Product failures"),
            ]),
        },
        Question {
            id: "severity",
            instructions: "How severe is the product disruption?",
            ask: Ask::Score(&[
                "Product works",
                "Some functionality is unavailable",
                "Product cannot be used",
            ]),
        },
    ],
};

const FITS: Fits<DecisionProvider> = (
    DecisionProvider::of,
    "Connection does not support decisions",
);

/// The account, when this person may ask with it.
pub(crate) async fn usable(
    store: &Store,
    whose: (Uuid, &str),
    account: (Uuid, Uuid),
) -> Result<Result<(AiConnectionRow, DecisionProvider), NotUsable>, ApiError> {
    shared_account::usable(store, whose, account, FITS).await
}

struct Chosen {
    settings: DecisionSettings,
    account: AiConnectionRow,
    provider: DecisionProvider,
}

async fn chosen(
    store: &Store,
    company: Uuid,
    person: &str,
) -> Result<Result<Chosen, Unavailable>, ApiError> {
    let settings = store.decision_settings(company).await?;
    let Some((settings, pair)) = settings.and_then(|all| all.account.map(|pair| (all, pair)))
    else {
        return Ok(Err(Unavailable::NotConfigured));
    };
    if !settings.enabled {
        return Ok(Err(Unavailable::Disabled));
    }
    let (account, provider) = match usable(store, (company, person), pair).await? {
        Ok(found) => found,
        Err((why, _)) => return Ok(Err(why)),
    };
    let is_same = settings.provider.as_deref() == Some(provider.id())
        && settings.model.as_deref() == Some(provider.model());
    if !is_same {
        return Ok(Err(Unavailable::IncompatibleConnection));
    }
    Ok(Ok(Chosen {
        settings,
        account,
        provider,
    }))
}

/// Whether this person can ask. Nothing is sent, so it costs nothing.
pub(crate) async fn availability(
    store: &Store,
    company: Uuid,
    person: &str,
) -> Result<Option<Unavailable>, ApiError> {
    Ok(chosen(store, company, person).await?.err())
}

/// Ask for a person. What it costs is booked also when nobody waits for the
/// answer any more.
pub(crate) async fn decide(
    state: &AppState,
    actor: &Actor,
    (company, person): (Uuid, &str),
    feature: &'static str,
    request: &'static DecisionRequest,
) -> Result<Value, ApiError> {
    let unavailable = |why: Unavailable| json!({ "status": "unavailable", "reason": why.code() });
    let store = &state.store;
    let chosen = match chosen(store, company, person).await? {
        Ok(chosen) => chosen,
        Err(why) => return Ok(unavailable(why)),
    };
    let account = &chosen.account;
    let gone = Unavailable::NoConnection;
    let Some((secret, key)) = opened(state, actor, (company, person), account).await else {
        return Ok(unavailable(gone));
    };
    let kinds: Vec<_> = request.questions.iter().map(|one| one.ask.kind()).collect();
    let asked = DecisionAsked {
        company,
        feature,
        settings: &chosen.settings,
        opened: Opened {
            chosen_at: &chosen.settings.updated_at,
            account,
            secret,
            person,
            is_operator: person == LOCAL_BOARD,
        },
        question_types: &kinds,
    };
    let invocation = match store.admit_decision(&asked).await? {
        Admitted::Started(invocation) => invocation,
        Admitted::Changed => return Ok(unavailable(gone)),
        Admitted::Blocked => return Ok(unavailable(Unavailable::BudgetBlocked)),
    };
    let (store, http, provider) = (store.clone(), state.model_http.clone(), chosen.provider);
    // It goes on when the caller hangs up.
    let job = state.workspace_jobs.spawn(async move {
        let outcome = ask(http, provider, key, request).await;
        let end = Settled {
            is_answered: outcome.answers.is_some(),
            error: outcome.error,
            is_free: outcome.is_free,
            receipt: &outcome.receipt,
        };
        booked(invocation.id, || store.settle_decision(&invocation, &end)).await?;
        Ok::<_, StoreError>(result_json(invocation.id, outcome))
    });
    let done = job.await;
    Ok(done.map_err(|err| ApiError::internal(err.to_string()))??)
}

fn result_json(id: Uuid, outcome: Outcome) -> Value {
    let mut found = json!({ "invocationId": id, "usage": usage_json(&outcome.receipt) });
    match outcome.answers {
        Some(answers) => {
            found["status"] = json!("succeeded");
            found["answers"] = Value::Object(answers);
        }
        None => {
            found["status"] = json!("failed");
            found["errorCode"] = json!(outcome.error);
        }
    }
    found
}

/// Close the questions that the server forgot when it stopped. Nobody knows
/// what they cost, and they are not asked again.
pub(crate) async fn close_forgotten(
    store: &Store,
    older: time::Duration,
) -> Result<usize, StoreError> {
    let forgotten = store.forgotten_decisions(older).await?;
    let receipt = Receipt::default();
    let mut closed = 0;
    for invocation in &forgotten {
        let end = Settled {
            is_answered: false,
            error: Some(INTERRUPTED),
            is_free: false,
            receipt: &receipt,
        };
        match store.settle_decision(invocation, &end).await {
            Ok(()) => closed += 1,
            // The others are not to wait for this one.
            Err(err) => tracing::error!(id = %invocation.id, %err, "a decision is not closed"),
        }
    }
    Ok(closed)
}

pub async fn watch(store: Store, shutdown: CancellationToken) {
    let mut tick = tokio::time::interval(LOOK);
    tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            () = shutdown.cancelled() => return,
            _ = tick.tick() => {}
        }
        match close_forgotten(&store, FORGOTTEN).await {
            Ok(0) => {}
            Ok(count) => tracing::warn!(count, "decisions were cut off, their cost is unknown"),
            Err(err) => tracing::error!(%err, "could not look for decisions that were cut off"),
        }
    }
}
