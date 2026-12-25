//! What happens when the account of a run does not work (P76): it is marked,
//! and whoever the run works for is asked for one that does (TS
//! `markAuthenticationFailed`, `requestForRunAuthFailure`).

use paperclip_db::ai_connections::AiActor;
use paperclip_db::{RunSettlement, Store, StoreResult};
use paperclip_domain::{Agent, HeartbeatRun, HeartbeatRunStatus};
use serde_json::{Value, json};
use uuid::Uuid;

use super::agent_accounts::{Asking, Chosen, ForAgent, Named, Ready, SETTING, choose, usual};
use super::signed_out::{NO_ACCOUNT, REUSED, is_repairable};
use crate::error::ApiError;
use crate::routes_ai_connections::catalog_entry;
use crate::routes_connection_intents::{create_intent_card, resolve_service, task_of_run};

/// The provider does not take the sign-in of this account any more. False when
/// it has another one by now, or may have once another run has ended. `code` is
/// why it was refused.
pub(crate) async fn mark(
    store: &Store,
    (account, code): (&Ready, &str),
    company: Uuid,
    run: Option<&HeartbeatRun>,
) -> Result<bool, ApiError> {
    let Some(seen) = account.secret() else {
        return Ok(false);
    };
    let by = AiActor {
        kind: "system",
        id: if run.is_some() {
            "heartbeat"
        } else {
            "adapter_test"
        },
        agent_id: run.map(|run| run.agent_id),
        run_id: run.map(|run| run.id),
    };
    let of = account.chosen.ids();
    let marked = store.refuse_ai_sign_in(company, of, seen, code == REUSED, &by);
    Ok(marked.await?)
}

/// An agent and the account it works with.
pub(crate) struct Managed {
    pub agent: Agent,
    pub named: Named,
    /// The same as its settings have it.
    pub binding: Value,
    /// It works with none yet, and this is one that would fit.
    pub is_new: bool,
}

/// What an agent works with, or could when `run` failed for want of a sign-in
/// (TS `managedAgent`). None when that is not of this service any more.
pub(crate) async fn managed(
    store: &Store,
    (company, agent, run): (Uuid, Uuid, Option<Uuid>),
    service: Option<&str>,
) -> Result<Option<Managed>, ApiError> {
    let agent = store.get_agent(agent).await?;
    if agent.company_id != company {
        return Ok(None);
    }
    let mut binding = agent.runtime_config[SETTING].clone();
    let is_new = binding.is_null();
    if is_new {
        let run = match run {
            Some(run) => store.get_run_context(company, run).await?,
            None => None,
        };
        let is_for_want = run.is_some_and(|run| {
            let context = run.context_snapshot.as_deref().unwrap_or("{}");
            let context: Value = serde_json::from_str(context).unwrap_or_default();
            run.agent_id == agent.id
                && run.status == HeartbeatRunStatus::Failed.as_str()
                && run.error_code.as_deref().is_some_and(is_repairable)
                && context[SETTING].is_null()
        });
        let model = agent.adapter_config["model"].as_str();
        let fits = usual(agent.adapter_type.as_str(), model).filter(|_| is_for_want);
        let Some(fits) = fits else {
            return Ok(None);
        };
        binding = fits;
    }
    // One that cannot be read cannot be repaired either.
    let Ok(Some(named)) = Named::read(&binding) else {
        return Ok(None);
    };
    let is_of_service = service.is_none_or(|service| {
        service == named.provider() || service == catalog_entry(named.provider(), None).0
    });
    Ok(is_of_service.then_some(Managed {
        agent,
        named,
        binding,
        is_new,
    }))
}

impl Managed {
    /// The account that a run for this person would work with. None when there
    /// is none. `is_trial` is before the agent may use it.
    pub(crate) async fn usable(
        &self,
        store: &Store,
        (person, is_local): (&str, bool),
        is_trial: bool,
    ) -> Result<Option<Chosen>, ApiError> {
        let asking = Asking {
            company: self.agent.company_id,
            agent: match is_trial {
                true => ForAgent::New,
                false => ForAgent::One(self.agent.id),
            },
            person: Some(person),
            is_local,
            adapter: self.agent.adapter_type.as_str(),
            model: self.agent.adapter_config["model"].as_str(),
        };
        match choose(store, &self.named, &asking).await {
            Ok(chosen) => Ok(Some(chosen)),
            Err(err) if err.status().is_server_error() => Err(err),
            Err(_) => Ok(None),
        }
    }
}

/// End a run that got no account, and ask for one. Not every error is about the
/// account: others only end the run.
pub(super) async fn not_lent(
    store: &Store,
    run: &HeartbeatRun,
    is_local: bool,
    why: &ApiError,
) -> StoreResult<HeartbeatRun> {
    let error = why.to_string();
    let missing = why.code().filter(|code| {
        [
            "ai_connection_credential_missing",
            "ai_connection_default_missing",
            "ai_connection_denied",
            "ai_connection_missing",
            "ai_connection_responsible_user_missing",
            "ai_connection_unavailable",
            "binding_missing",
        ]
        .contains(code)
    });
    let told = missing.map(|code| {
        json!({ "configurationIncomplete": {
            "reason": "ai_connection_unavailable",
            "selectionFailure": code,
            "companyId": run.company_id,
            "agentId": run.agent_id,
            "actionUrl": format!("/agents/{}/runtime", run.agent_id),
        } })
    });
    let end = RunSettlement {
        error: Some(&error),
        code: missing.map(|_| NO_ACCOUNT),
        result: told.as_ref(),
        ..RunSettlement::default()
    };
    let settled = store.settle_run_with(run.id, HeartbeatRunStatus::Failed, &end);
    let settled = settled.await?;
    if missing.is_some() {
        ask(store, run, is_local).await;
    }
    Ok(settled)
}

/// Ask whoever a failed run works for to sign in. The failure stays as it is
/// when that is not possible.
pub(super) async fn ask(store: &Store, run: &HeartbeatRun, is_local: bool) {
    match card_for(store, run, is_local).await {
        Ok(Some(card)) => tracing::info!(run_id = %run.id, %card, "somebody is asked to sign in"),
        Ok(None) => {}
        Err(err) if err.status().is_server_error() => {
            tracing::error!(run_id = %run.id, %err, "nobody is asked to sign in");
        }
        // Its task went on without it, or nobody is there to ask.
        Err(err) => tracing::info!(run_id = %run.id, %err, "nobody is asked to sign in"),
    }
}

async fn card_for(
    store: &Store,
    run: &HeartbeatRun,
    is_local: bool,
) -> Result<Option<Uuid>, ApiError> {
    let row = store.get_run_context(run.company_id, run.id).await?;
    let Some((row, person)) = row.and_then(|row| {
        let person = row.responsible_user_id.clone()?;
        (row.status == HeartbeatRunStatus::Failed.as_str() && person != "unknown")
            .then_some((row, person))
    }) else {
        return Ok(None);
    };
    let context = row.context_snapshot.as_deref().unwrap_or("{}");
    let context: Value = serde_json::from_str(context).unwrap_or_default();
    let of = task_of_run(store, run.id, &row, person, is_local).await?;
    if store.latest_run_of_task(of.company_id, of.issue.id).await? != Some(run.id) {
        return Ok(None);
    }
    let which = (of.company_id, of.agent_id, Some(run.id));
    let Some(managed) = managed(store, which, None).await? else {
        return Ok(None);
    };
    // Somebody can have signed in meanwhile.
    let person = (of.responsible_user_id.as_str(), is_local);
    if !managed.is_new && managed.usable(store, person, false).await?.is_some() {
        return Ok(None);
    }
    let service = catalog_entry(managed.named.provider(), None).0;
    if let Some(answer) = context["interactionId"].as_str()
        && let Ok(answer) = answer.parse()
        && let Some(answer) = store
            .get_interaction(of.company_id, of.issue.id, answer)
            .await?
    {
        let asked = &answer["payload"];
        let is_same = asked["purpose"] == "ai" && asked["serviceSlug"] == service;
        if is_same && answer["status"] == "rejected" {
            return Ok(None);
        }
    }
    let app = resolve_service(
        store,
        service,
        of.company_id,
        &of.responsible_user_id,
        of.agent_id,
        Some("ai"),
        None,
    )
    .await?;
    let key = format!(
        "connection-intent:{}:{}:{service}:ai",
        run.id, of.responsible_user_id
    );
    let card = create_intent_card(store, &of, &app, Some("ai"), None, &key).await?;
    if card["status"] != "pending" {
        return Ok(None);
    }
    let id = card["id"].as_str().and_then(|id| id.parse::<Uuid>().ok());
    let id = id.ok_or_else(|| ApiError::internal("a request to connect has no id"))?;
    if card["sourceRunId"] != run.id.to_string() {
        // It was asked for by an earlier run, and is on file already.
        return Ok(Some(id));
    }
    let details = json!({
        "interactionId": id, "interactionKind": "connection_intent", "purpose": "ai",
    });
    store
        .log_activity(
            of.company_id,
            "agent",
            &of.agent_id.to_string(),
            "issue.thread_interaction_created",
            "issue",
            &of.issue.id.to_string(),
            Some(of.agent_id),
            Some(run.id),
            &details,
        )
        .await?;
    Ok(Some(id))
}

#[cfg(test)]
mod tests {
    use axum::extract::{Path, State};
    use axum::{Json, response::Response};
    use paperclip_db::ai_connections::AiCredentialMaterial;
    use paperclip_domain::HeartbeatRun;

    use super::*;
    use crate::auth::Actor;
    use crate::routes_ai_connections::tests::post;
    use crate::routes_connection_intents::{
        adopt_handler, complete_handler, decline_handler, setup_options_handler,
    };
    use crate::routes_issues::board_user_id;
    use crate::routes_summary_slots::tests::World;
    use crate::services::run_accounts::tests::{TALKS, names, own, works_for, works_on, world};

    async fn told(answer: Result<Response, ApiError>) -> Result<Value, ApiError> {
        let body = axum::body::to_bytes(answer?.into_body(), usize::MAX).await;
        Ok(serde_json::from_slice(&body.unwrap()).unwrap())
    }

    impl World {
        /// The requests of all tasks, the latest last.
        async fn cards(&self) -> Vec<(String, Value)> {
            let rows: Vec<(String, String, String, String, String)> = sqlx::query_as(
                "SELECT id, status, addressee_user_id, source_run_id, payload \
                 FROM issue_thread_interactions WHERE kind = 'connection_intent' \
                 ORDER BY created_at, id",
            )
            .fetch_all(self.state.store.pool())
            .await
            .unwrap();
            let card = |(id, status, person, run, payload): (_, String, String, String, String)| {
                let payload: Value = serde_json::from_str(&payload).unwrap();
                let card = json!({
                    "status": status, "person": person, "run": run, "payload": payload,
                });
                (id, card)
            };
            rows.into_iter().map(card).collect()
        }

        async fn options(&self, by: &Actor, card: &str) -> Result<Value, ApiError> {
            let at = Path(card.to_owned());
            told(setup_options_handler(State(self.state.clone()), by.clone(), at).await).await
        }

        async fn completes(&self, card: &str, connection: &Value) -> Result<Value, ApiError> {
            let (state, at) = (State(self.state.clone()), Path(card.to_owned()));
            let body = Some(Json(json!({ "connectionId": connection })));
            told(complete_handler(state, self.ann.clone(), at, body).await).await
        }

        async fn adopts(&self, by: &Actor, card: &str, with: &Value) -> Result<Value, ApiError> {
            let at = Path((self.writer.to_string(), card.to_owned()));
            let body = Json(json!({ "connectionId": with }));
            told(adopt_handler(State(self.state.clone()), by.clone(), at, body).await).await
        }

        async fn code_of(&self, run: &HeartbeatRun) -> Option<String> {
            let run = self.state.store.get_run_context(self.company, run.id).await;
            run.unwrap().unwrap().error_code
        }

        async fn how_it_is(&self) -> (String, String) {
            sqlx::query_as(
                "SELECT g.status, c.health_status FROM connection_grants g \
                 JOIN tool_connections c ON c.id = g.connection_id",
            )
            .fetch_one(self.state.store.pool())
            .await
            .unwrap()
        }
    }

    fn mine(key: &str) -> Value {
        json!({
            "provider": "anthropic", "method": "api_key", "name": "Mine",
            "ownership": "personal", "apiKey": key,
        })
    }

    /// It is signed in only with this key.
    fn takes(key: &str) -> String {
        format!(
            "[ \"$ANTHROPIC_API_KEY\" = {key} ] || {{ echo 'Not logged in' >&2; exit 1; }}\n{TALKS}"
        )
    }

    #[tokio::test]
    async fn an_account_that_does_not_work_is_marked_and_asked_for() {
        let (w, _) = world("claude_local", &takes("new")).await;
        names(&w, own("anthropic")).await;
        let mut body = mine("old");
        body["agentIds"] = json!([w.writer]);
        let account = post(&w.state, w.ann.clone(), w.company, body.clone());
        let account = account.await.unwrap();
        let run = works_for(&w, &w.ann).await;
        assert_eq!(run.status, HeartbeatRunStatus::Failed);
        assert_eq!(
            w.code_of(&run).await.as_deref(),
            Some("claude_auth_required")
        );
        let broken = ("needs_reauthorization".to_owned(), "error".to_owned());
        assert_eq!(w.how_it_is().await, broken);
        let filed: String = sqlx::query_scalar(
            "SELECT details FROM activity_log WHERE action = 'ai_connection.authentication_failed'",
        )
        .fetch_one(w.state.store.pool())
        .await
        .unwrap();
        assert!(filed.contains("anthropic") && !filed.contains("old"));
        let cards = w.cards().await;
        let [(card, asked)] = &cards[..] else {
            panic!("{cards:?}");
        };
        assert_eq!(asked["status"], "pending");
        assert_eq!(asked["person"], board_user_id(&w.ann));
        assert_eq!(asked["run"], run.id.to_string());
        assert_eq!(asked["payload"]["purpose"], "ai");
        assert_eq!(asked["payload"]["serviceSlug"], "anthropic");

        assert_eq!(w.options(&w.ben, card).await.unwrap_err().status(), 403);
        let options = w.options(&w.ann, card).await.unwrap();
        assert_eq!(options["aiConnection"], own("anthropic"));
        assert_eq!(options["existingConnections"], json!([]));
        assert_eq!(options["aiRepair"]["canReconnect"], true);
        assert_eq!(
            options["aiRepair"]["connection"]["id"],
            account["connectionId"]
        );
        let early = w.completes(card, &account["connectionId"]).await;
        assert_eq!(early.unwrap_err().status(), 409);

        // Nothing is started with it now, and Ann is asked on that task too.
        let next = works_for(&w, &w.ann).await;
        assert_eq!(w.code_of(&next).await.as_deref(), Some(NO_ACCOUNT));
        assert_eq!(w.cards().await.len(), 2);

        body["apiKey"] = json!("new");
        body["connectionId"] = account["connectionId"].clone();
        post(&w.state, w.ann.clone(), w.company, body)
            .await
            .unwrap();
        w.run("UPDATE issues SET status = 'in_progress'", &[]).await;
        let done = w.completes(card, &account["connectionId"]).await.unwrap();
        assert_eq!(done["status"], "accepted");
        let wake: String = sqlx::query_scalar(
            "SELECT payload FROM agent_wakeup_requests WHERE idempotency_key = ?",
        )
        .bind(format!("connection-intent:{card}:accepted"))
        .fetch_one(w.state.store.pool())
        .await
        .unwrap();
        assert!(wake.contains("\"forceFreshSession\":true"), "{wake}");
    }

    #[tokio::test]
    async fn an_account_with_another_sign_in_by_now_is_not_marked() {
        let (w, _) = world("claude_local", "true").await;
        let account = post(&w.state, w.ann.clone(), w.company, mine("k"));
        let account = account.await.unwrap();
        let (secret, version): (String, i64) =
            sqlx::query_as("SELECT id, version FROM company_secrets")
                .fetch_one(w.state.store.pool())
                .await
                .unwrap();
        let secret: Uuid = secret.parse().unwrap();
        let of = (
            account["connectionId"].as_str().unwrap(),
            account["grantId"].as_str().unwrap(),
        );
        let by = AiActor {
            kind: "system",
            id: "heartbeat",
            agent_id: None,
            run_id: None,
        };
        let marks = async |company: Uuid, seen: (Uuid, i64)| {
            let store = &w.state.store;
            store
                .refuse_ai_sign_in(company, of, seen, false, &by)
                .await
                .unwrap()
        };
        assert!(!marks(w.company, (secret, version + 1)).await);
        assert!(!marks(w.company, (Uuid::new_v4(), version)).await);
        assert!(!marks(Uuid::new_v4(), (secret, version)).await);
        assert_eq!(w.how_it_is().await, ("active".to_owned(), "ok".to_owned()));
        assert!(marks(w.company, (secret, version)).await);
        // It does not work already.
        assert!(!marks(w.company, (secret, version)).await);
    }

    #[tokio::test]
    async fn a_sign_in_that_is_renewed_undoes_the_mark() {
        let (w, _) = world("claude_local", TALKS).await;
        names(&w, own("anthropic")).await;
        let mut body = mine("k");
        body["allAgents"] = json!(true);
        let account = post(&w.state, w.ann.clone(), w.company, body);
        let account = account.await.unwrap();
        let run = works_for(&w, &w.ann).await;
        assert_eq!(run.status, HeartbeatRunStatus::Succeeded, "{:?}", run.error);
        let (secret, version): (String, i64) =
            sqlx::query_as("SELECT id, version FROM company_secrets")
                .fetch_one(w.state.store.pool())
                .await
                .unwrap();
        let seen = (secret.parse::<Uuid>().unwrap(), version);
        let grant = account["grantId"].as_str().unwrap();
        let of = (account["connectionId"].as_str().unwrap(), grant);
        let marks = async |unless_lent: bool, by_run: Option<Uuid>| {
            let by = AiActor {
                kind: "system",
                id: "heartbeat",
                agent_id: None,
                run_id: by_run,
            };
            let store = &w.state.store;
            let marked = store.refuse_ai_sign_in(w.company, of, seen, unless_lent, &by);
            marked.await.unwrap()
        };
        let renews = async |seen: (Uuid, i64)| {
            let material = AiCredentialMaterial {
                ciphertext: "c".to_owned(),
                value_sha256: "v".to_owned(),
                fingerprint_sha256: "f".to_owned(),
            };
            let store = &w.state.store;
            let renewed = store.renew_ai_credential(w.company, grant, seen, &material);
            renewed.await.unwrap()
        };
        w.run("UPDATE heartbeat_runs SET status = 'running'", &[])
            .await;
        // The other one may have renewed it.
        assert!(!marks(true, None).await);
        assert_eq!(w.how_it_is().await, ("active".to_owned(), "ok".to_owned()));
        // It is not another one for itself.
        assert!(marks(true, Some(run.id)).await);
        assert_eq!(w.how_it_is().await.0, "needs_reauthorization");
        assert!(!renews((seen.0, version + 1)).await);
        assert!(renews(seen).await);
        assert_eq!(w.how_it_is().await, ("active".to_owned(), "ok".to_owned()));
        // One that was taken away stays so.
        w.run("UPDATE connection_grants SET status = 'revoked'", &[])
            .await;
        assert!(!renews((seen.0, version + 1)).await);
        assert_eq!(w.how_it_is().await.0, "revoked");
    }

    #[tokio::test]
    async fn nobody_is_asked_twice_nor_after_saying_no() {
        let (w, _) = world("claude_local", &takes("new")).await;
        let task = w.task("Do it", "todo", &w.ann, false).await;
        for _ in 0..2 {
            let run = works_on(&w, task, &w.ann, &json!({})).await;
            assert_eq!(run.status, HeartbeatRunStatus::Failed);
            w.end_runs().await;
        }
        let cards = w.cards().await;
        assert_eq!(cards.len(), 1, "{cards:?}");
        let sql = "SELECT COUNT(*) FROM activity_log \
                   WHERE action = 'issue.thread_interaction_created'";
        let filed: i64 = sqlx::query_scalar(sql)
            .fetch_one(w.state.store.pool())
            .await
            .unwrap();
        assert_eq!(filed, 1);
        let card = &cards[0].0;
        let at = Path(card.clone());
        let no = decline_handler(State(w.state.clone()), w.ann.clone(), at, None).await;
        assert_eq!(told(no).await.unwrap()["status"], "rejected");
        w.end_runs().await;
        let run = works_on(&w, task, &w.ann, &json!({ "interactionId": card })).await;
        assert_eq!(run.status, HeartbeatRunStatus::Failed);
        assert_eq!(w.cards().await.len(), 1);
    }

    #[tokio::test]
    async fn a_shared_account_is_signed_in_to_by_whoever_made_it() {
        let (w, _) = world("claude_local", &takes("new")).await;
        let mut body = mine("old");
        body["ownership"] = json!("shared");
        body["agentIds"] = json!([w.writer]);
        let account = post(&w.state, w.ann.clone(), w.company, body.clone());
        let account = account.await.unwrap();
        names(
            &w,
            json!({
                "provider": "anthropic", "method": "api_key", "mode": "shared",
                "connectionId": account["connectionId"], "grantId": account["grantId"],
            }),
        )
        .await;
        works_for(&w, &w.ben).await;
        let (card, asked) = w.cards().await.remove(0);
        assert_eq!(asked["person"], board_user_id(&w.ben));
        let options = w.options(&w.ben, &card).await.unwrap();
        assert_eq!(options["aiRepair"]["canReconnect"], false);
        body["apiKey"] = json!("new");
        body["connectionId"] = account["connectionId"].clone();
        post(&w.state, w.ann.clone(), w.company, body)
            .await
            .unwrap();
        let options = w.options(&w.ben, &card).await.unwrap();
        assert_eq!(
            options["existingConnections"][0]["id"],
            account["connectionId"]
        );
    }

    #[tokio::test]
    async fn an_agent_only_takes_an_account_it_says_hello_with() {
        let does = takes("new").replace("\"done\"", "\"Hello\"");
        let does = format!("while [ -e \"$(dirname \"$0\")/hold\" ]; do sleep 0.05; done\n{does}");
        let (w, given) = world("claude_local", &does).await;
        // Only the usual program is asked.
        let base = given.parent().unwrap();
        std::fs::rename(base.join("program"), base.join("claude")).unwrap();
        w.run(
            "UPDATE agents SET adapter_config = replace(adapter_config, '/program\"', '/claude\"')",
            &[],
        )
        .await;
        let run = works_for(&w, &w.ann).await;
        assert_eq!(
            w.code_of(&run).await.as_deref(),
            Some("claude_auth_required")
        );
        let (card, _) = w.cards().await.remove(0);
        let mut body = mine("old");
        let account = post(&w.state, w.ann.clone(), w.company, body.clone());
        let account = account.await.unwrap();
        let connection = account["connectionId"].clone();
        let refused = w.adopts(&w.ann, &card, &connection).await.unwrap_err();
        assert_eq!(refused.status(), 422, "{refused}");
        // The test marks it as a run would.
        assert_eq!(w.how_it_is().await.0, "needs_reauthorization");
        let agent = w.state.store.get_agent(w.writer).await.unwrap();
        assert!(agent.runtime_config[SETTING].is_null());

        body["apiKey"] = json!("new");
        body["connectionId"] = connection.clone();
        post(&w.state, w.ann.clone(), w.company, body)
            .await
            .unwrap();
        // That needs the right to change the agent.
        let role = "UPDATE company_memberships SET membership_role = ?";
        w.run(role, &["viewer"]).await;
        let may_not = w.adopts(&w.ann, &card, &connection).await.unwrap_err();
        assert_eq!(may_not.status(), 403);
        assert!(!may_not.to_string().contains("company write access"));
        w.run(role, &["admin"]).await;
        w.run("UPDATE issues SET assignee_agent_id = NULL", &[])
            .await;
        let gone = w.adopts(&w.ann, &card, &connection).await.unwrap_err();
        assert_eq!(gone.status(), 409);
        let writer = w.writer.to_string();
        w.run("UPDATE issues SET assignee_agent_id = ?", &[&writer])
            .await;
        // It can also be given away while the program says hello.
        std::fs::remove_file(&given).unwrap();
        std::fs::write(base.join("hold"), "").unwrap();
        let gives_away = async {
            while !given.exists() {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
            w.run("UPDATE issues SET assignee_agent_id = NULL", &[])
                .await;
            std::fs::remove_file(base.join("hold")).unwrap();
        };
        let (gone, ()) = tokio::join!(w.adopts(&w.ann, &card, &connection), gives_away);
        assert_eq!(gone.unwrap_err().status(), 409);
        let agent = w.state.store.get_agent(w.writer).await.unwrap();
        assert!(agent.runtime_config[SETTING].is_null());
        w.run("UPDATE issues SET assignee_agent_id = ?", &[&writer])
            .await;
        let done = w.adopts(&w.ann, &card, &connection).await.unwrap();
        assert_eq!(done["status"], "accepted");
    }

    #[tokio::test]
    async fn a_sign_in_that_another_run_may_have_renewed_is_not_marked() {
        let does = "echo '{\"type\":\"turn.failed\",\"error\":{\"message\":\
                    \"Your refresh token was already used\"}}'\nexit 1";
        let (w, _) = world("codex_local", does).await;
        names(&w, own("openai")).await;
        let body = json!({
            "provider": "openai", "method": "api_key", "name": "Mine",
            "ownership": "personal", "apiKey": "k", "allAgents": true,
        });
        let account = post(&w.state, w.ann.clone(), w.company, body);
        let account = account.await.unwrap();
        // One of another agent goes on with the same account.
        let company = w.state.store.get_company(w.company).await.unwrap();
        let body = json!({ "name": "Other", "adapterType": "codex_local" });
        let other = crate::routes_core::hire(&w.state, &w.ann, &company, body, None);
        let other = other.await.unwrap().id.to_string();
        let task = w.task("Other", "todo", &w.ben, false).await.to_string();
        let about = json!({ "aiConnection": { "grantId": account["grantId"] } }).to_string();
        let (id, company) = (Uuid::now_v7().to_string(), w.company.to_string());
        w.run(
            "INSERT INTO heartbeat_runs (id, company_id, agent_id, scope_kind, issue_id, status, \
             context_snapshot, created_at, updated_at) VALUES (?, ?, ?, 'issue', ?, 'running', ?, \
             '2026-12-25T00:00:00.000Z', '2026-12-25T00:00:00.000Z')",
            &[&id, &company, &other, &task, &about],
        )
        .await;
        let run = works_for(&w, &w.ann).await;
        assert_eq!(w.code_of(&run).await.as_deref(), Some(REUSED));
        assert_eq!(w.how_it_is().await.0, "active");
        assert!(w.cards().await.is_empty());
        w.run(
            "UPDATE heartbeat_runs SET status = 'failed' WHERE id = ?",
            &[&id],
        )
        .await;
        works_for(&w, &w.ann).await;
        assert_eq!(w.how_it_is().await.0, "needs_reauthorization");
        assert_eq!(w.cards().await.len(), 1);
    }

    #[tokio::test]
    async fn an_agent_goes_from_the_sign_in_of_the_host_to_an_account() {
        let (w, _) = world("claude_local", &takes("new")).await;
        let run = works_for(&w, &w.ann).await;
        assert_eq!(
            w.code_of(&run).await.as_deref(),
            Some("claude_auth_required")
        );
        let (card, asked) = w.cards().await.remove(0);
        assert_eq!(asked["payload"]["serviceSlug"], "anthropic");
        let options = w.options(&w.ann, &card).await.unwrap();
        assert_eq!(options["aiConnectionRequiresAdoption"], true);
        assert!(options.get("aiRepair").is_none());

        let account = post(&w.state, w.ann.clone(), w.company, mine("new"));
        let connection = account.await.unwrap()["connectionId"].clone();
        let options = w.options(&w.ann, &card).await.unwrap();
        assert_eq!(options["existingConnections"][0]["id"], connection);
        // Its settings have to change for that.
        let only = w.completes(&card, &connection).await.unwrap_err();
        assert_eq!(only.status(), 409);
        let other = w.adopts(&w.ben, &card, &connection).await.unwrap_err();
        assert_eq!(other.status(), 403);
        let wrong = json!(Uuid::new_v4());
        assert_eq!(
            w.adopts(&w.ann, &card, &wrong).await.unwrap_err().status(),
            409
        );
        let done = w.adopts(&w.ann, &card, &connection).await.unwrap();
        assert_eq!(done["status"], "accepted");
        let agent = w.state.store.get_agent(w.writer).await.unwrap();
        assert_eq!(agent.runtime_config[SETTING]["mode"], "responsible_user");
        let again = w.adopts(&w.ann, &card, &connection).await.unwrap();
        assert_eq!(again["status"], "accepted");
        w.end_runs().await;
        let run = works_for(&w, &w.ann).await;
        assert_eq!(run.status, HeartbeatRunStatus::Succeeded, "{:?}", run.error);
    }

    #[tokio::test]
    async fn nobody_is_asked_about_what_an_account_does_not_help() {
        let (w, _) = world("claude_local", "echo 'model not found' >&2; exit 1").await;
        let run = works_for(&w, &w.ann).await;
        assert_eq!(run.status, HeartbeatRunStatus::Failed);
        assert_eq!(w.code_of(&run).await, None);
        // Settings that do not go together are for whoever has the agent.
        names(&w, own("openai")).await;
        let run = works_for(&w, &w.ann).await;
        assert_eq!(run.status, HeartbeatRunStatus::Failed);
        assert_eq!(w.code_of(&run).await, None);
        assert!(w.cards().await.is_empty());
    }
}
