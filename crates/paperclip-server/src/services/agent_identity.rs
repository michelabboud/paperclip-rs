//! Each agent has a key pair of its own, with which its program can sign that
//! it is that agent (P102; TS `services/agent-identity.ts`). Plan:
//! `docs/plans/parity/p102-keys-of-agents.md`.

use std::sync::Arc;

use paperclip_adapters::ExecCtx;
use paperclip_adapters::agent_key::AgentKey;
use paperclip_db::Store;
use paperclip_db::agent_identity::NewIdentity;
use paperclip_domain::Agent;

use super::secrets::SecretProvider;

const KEY_ID: &str = "PAPERCLIP_AGENT_KEY_ID";
const PUBLIC_KEY: &str = "PAPERCLIP_AGENT_PUBLIC_KEY";
const PRIVATE_KEY: &str = "PAPERCLIP_AGENT_PRIVATE_KEY";

const NOT_OPENED: &str =
    "The key of the agent cannot be opened. Is the master key for secrets the right one?";

/// The programs that are started with variables of ours. Cursor in the cloud gets
/// only what its settings say.
const WITH_VARIABLES: [&str; 11] = [
    "acpx_local",
    "claude_local",
    "codex_local",
    "cursor",
    "gemini_local",
    "grok_local",
    "hermes_local",
    "kimi_local",
    "opencode_local",
    "pi_local",
    "process",
];

type Provider = Arc<dyn SecretProvider>;

/// The key of the agent. It gets one now when it has none.
pub(crate) async fn ensure(
    store: &Store,
    provider: &Provider,
    agent: &Agent,
) -> Result<AgentKey, String> {
    if let Some(key) = saved(store, provider, agent).await? {
        return Ok(key);
    }
    let mut seed = [0; 32];
    getrandom::fill(&mut seed).map_err(|err| format!("No key could be made: {err}"))?;
    let key = AgentKey::from_seed(&seed).ok_or("No key could be made")?;
    let sealed = provider.encrypt(&agent.company_id.to_string(), &key.private_pem);
    let sealed = sealed.map_err(|err| format!("The key of the agent was not sealed: {err}"))?;
    let new = NewIdentity {
        agent: agent.id,
        company: agent.company_id,
        key_id: &key.key_id,
        public_key_pem: &key.public_pem,
        private_key: &sealed,
    };
    let added = store.add_agent_identity(&new).await;
    added.map_err(|err| format!("The key of the agent was not kept: {err}"))?;
    // Another run may have been first.
    let kept = saved(store, provider, agent).await?;
    kept.ok_or_else(|| "The agent is gone".to_owned())
}

async fn saved(
    store: &Store,
    provider: &Provider,
    agent: &Agent,
) -> Result<Option<AgentKey>, String> {
    let saved = store.agent_identity(agent.id).await;
    let saved = saved.map_err(|err| format!("The key of the agent cannot be read: {err}"))?;
    let Some(saved) = saved else {
        return Ok(None);
    };
    let opened = provider.decrypt(&agent.company_id.to_string(), &saved.private_key);
    let key = opened.ok().and_then(|pem| AgentKey::from_pem(&pem));
    let shown = &saved.identity;
    // Never one that others do not know it by, and never a new one instead.
    if key.is_none() {
        tracing::error!(agent_id = %agent.id, "the key of an agent cannot be opened");
    }
    key.filter(|key| key.key_id == shown.key_id && key.public_pem == shown.public_key_pem)
        .map(Some)
        .ok_or_else(|| NOT_OPENED.to_owned())
}

/// Hand it to the program of a run. Nothing that the settings say under these
/// names stays.
pub(crate) async fn give(
    store: &Store,
    provider: Option<&Provider>,
    agent: &Agent,
    ctx: &mut ExecCtx,
) -> Result<(), String> {
    for name in [KEY_ID, PUBLIC_KEY, PRIVATE_KEY] {
        ctx.env.remove(name);
    }
    if !WITH_VARIABLES.contains(&agent.adapter_type.as_str()) {
        return Ok(());
    }
    let Some(provider) = provider else {
        // A server that keeps no secrets makes no keys either.
        let saved = store.agent_identity(agent.id).await;
        let saved = saved.map_err(|err| format!("The key of the agent cannot be read: {err}"))?;
        if saved.is_some() {
            return Err(NOT_OPENED.to_owned());
        }
        tracing::warn!(agent_id = %agent.id, "an agent works without a key of its own");
        return Ok(());
    };
    let key = ensure(store, provider, agent).await?;
    ctx.hidden.extend(key.secrets());
    ctx.plain.extend([KEY_ID, PUBLIC_KEY].map(str::to_owned));
    let values = [
        (KEY_ID, key.key_id),
        (PUBLIC_KEY, key.public_pem),
        (PRIVATE_KEY, key.private_pem),
    ];
    let values = values.map(|(name, value)| (name.to_owned(), value));
    ctx.env.extend(values);
    Ok(())
}

#[cfg(test)]
mod tests {
    use paperclip_domain::HeartbeatRunStatus;
    use serde_json::{Value, json};

    use super::*;
    use crate::routes_ai_connections::tests::post as save_account;
    use crate::routes_summary_slots::tests::World;
    use crate::services::run_accounts::tests::{TALKS, names, own, works_for, world};
    use crate::services::secrets::global_provider;

    impl World {
        async fn key_given(&self, provider: Option<&Provider>) -> Result<ExecCtx, String> {
            let store = &self.state.store;
            let agent = store.get_agent(self.writer).await.unwrap();
            let (id, folder) = (agent.id, std::env::temp_dir());
            let mut ctx = ExecCtx::new(id, id, self.company, json!({}), folder);
            for name in [PRIVATE_KEY, "MINE"] {
                ctx.env
                    .insert(name.to_owned(), "of-the-settings".to_owned());
            }
            give(store, provider, &agent, &mut ctx).await?;
            assert_eq!(ctx.env["MINE"], "of-the-settings");
            Ok(ctx)
        }

        async fn identity_shown(&self, id: uuid::Uuid) -> Value {
            let (state, by) = (self.state.clone(), self.agent_in(None));
            let at = axum::extract::Path(id.to_string());
            let shown = crate::routes_core::agent_identity(axum::extract::State(state), by, at);
            shown.await.unwrap().1.0
        }
    }

    #[tokio::test]
    async fn an_agent_keeps_its_key_and_shows_only_half_of_it() {
        let w = World::new().await;
        let kind = "UPDATE agents SET adapter_type = ?";
        w.run(kind, &["claude_local"]).await;
        assert_eq!(w.identity_shown(w.writer).await, Value::Null);
        // Reading it makes none.
        assert_eq!(w.identity_shown(w.writer).await, Value::Null);

        let provider = global_provider(&w.state.config).unwrap();
        let first = w.key_given(Some(&provider)).await.unwrap();
        let again = w.key_given(Some(&provider)).await.unwrap();
        assert_eq!(first.env, again.env);
        let private = &first.env[PRIVATE_KEY];
        let key = AgentKey::from_pem(private).unwrap();
        assert_eq!(first.env[KEY_ID], key.key_id);
        assert_eq!(first.env[PUBLIC_KEY], key.public_pem);
        let secrets = first.secret_values();
        for secret in key.secrets() {
            assert!(secrets.contains(&secret));
        }
        assert!(!secrets.contains(&key.key_id) && !secrets.contains(&key.public_pem));

        let shown = w.identity_shown(w.writer).await;
        assert_eq!(shown["algorithm"], "Ed25519");
        assert_eq!(shown["keyId"], key.key_id);
        assert_eq!(shown["publicKeyPem"], key.public_pem);
        assert_eq!(shown.as_object().unwrap().len(), 4);
        let made = "SELECT COUNT(*) FROM activity_log WHERE action = 'agent.identity.created'";
        let made: i64 = sqlx::query_scalar(made)
            .fetch_one(w.state.store.pool())
            .await
            .unwrap();
        assert_eq!(made, 1);

        // One that cannot be opened is not replaced.
        w.run("UPDATE agent_identity_keys SET private_key = ?", &["x"])
            .await;
        assert!(w.key_given(Some(&provider)).await.is_err());
        assert_eq!(w.identity_shown(w.writer).await, shown);
        // Where nothing starts with variables, there is no key.
        w.run(kind, &["http"]).await;
        let ctx = w.key_given(Some(&provider)).await.unwrap();
        assert!(!ctx.env.contains_key(PRIVATE_KEY));
        w.run(kind, &["process"]).await;
        let ctx = w.key_given(None).await;
        assert!(ctx.is_err(), "it has one that cannot be opened");
        w.run("DELETE FROM agent_identity_keys", &[]).await;
        let ctx = w.key_given(None).await.unwrap();
        assert!(!ctx.env.contains_key(PRIVATE_KEY));
    }

    #[tokio::test]
    async fn a_new_agent_has_a_key_from_the_start() {
        let w = World::new().await;
        let ann = crate::routes_issues::board_user_id(&w.ann);
        let store = &w.state.store;
        let joined = store.ensure_membership(w.company, "user", &ann, Some("owner"));
        joined.await.unwrap();
        let state = axum::extract::State(w.state.clone());
        let company = axum::extract::Path(w.company.to_string());
        let body = axum::Json(json!({ "name": "Nora", "adapterType": "process" }));
        let made = crate::routes_core::create_agent(state, w.ann.clone(), company, body).await;
        let made = made.unwrap().1.0;
        let id = made["id"].as_str().unwrap().parse().unwrap();
        let shown = w.identity_shown(id).await;
        assert_eq!(shown["algorithm"], "Ed25519");
    }

    #[tokio::test]
    async fn a_run_signs_with_the_key_and_does_not_show_it() {
        // As a whole, line by line, and as one line of JSON.
        let does = format!(
            "echo \"$PAPERCLIP_AGENT_PRIVATE_KEY\"\n\
             echo \"$PAPERCLIP_AGENT_PRIVATE_KEY\" | while read -r l; do echo \"> $l\"; done\n\
             echo \"$PAPERCLIP_AGENT_PRIVATE_KEY\" | awk '{{printf \"%s\\\\n\", $0}}'\n\
             echo \"id $PAPERCLIP_AGENT_KEY_ID\"\n{TALKS}"
        );
        let (w, told) = world("claude_local", &does).await;
        let config = "UPDATE agents SET adapter_config = \
             json_set(adapter_config, '$.env.PAPERCLIP_AGENT_PRIVATE_KEY', 'mine')";
        w.run(config, &[]).await;
        names(&w, own("anthropic")).await;
        let body = json!({
            "provider": "anthropic", "method": "api_key", "name": "Mine",
            "ownership": "personal", "apiKey": "key-of-ann", "allAgents": true,
        });
        let saved = save_account(&w.state, w.ann.clone(), w.company, body);
        saved.await.unwrap();
        let run = works_for(&w, &w.ann).await;
        assert_eq!(run.status, HeartbeatRunStatus::Succeeded, "{:?}", run.error);

        let said = std::fs::read_to_string(&told).unwrap();
        let (_, private) = said.split_once("PAPERCLIP_AGENT_PRIVATE_KEY=").unwrap();
        let end = "-----END PRIVATE KEY-----\n";
        let private = &private[..private.find(end).unwrap() + end.len()];
        let key = AgentKey::from_pem(private).unwrap();
        let shown = w.identity_shown(w.writer).await;
        assert_eq!(shown["publicKeyPem"], key.public_pem);

        let pool = w.state.store.pool();
        let events: Vec<String> = sqlx::query_scalar(
            "SELECT COALESCE(message, '') || COALESCE(payload, '') FROM heartbeat_run_events \
             ORDER BY created_at, id",
        )
        .fetch_all(pool)
        .await
        .unwrap();
        let events = events.concat();
        let secret = private.lines().nth(1).unwrap();
        // Which key it has is no secret.
        assert!(events.contains(&key.key_id), "{events}");
        assert!(!events.contains(secret), "{events}");
        let kept = store_kept(&w, w.writer).await;
        assert!(!kept.contains(secret) && !kept.contains("PRIVATE"));
        let run = serde_json::to_string(&run).unwrap();
        assert!(!run.contains(secret));
    }

    async fn store_kept(w: &World, agent: uuid::Uuid) -> String {
        let saved = w.state.store.agent_identity(agent).await.unwrap();
        saved.unwrap().private_key
    }
}
