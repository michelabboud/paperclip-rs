//! A run and the account it works with (P74): it is looked for before the run
//! begins, lent to it, and taken back when it ends.

use std::os::unix::fs::DirBuilderExt;
use std::path::Path;
use std::sync::Arc;

use paperclip_adapters::ExecCtx;
use paperclip_db::Store;
use paperclip_domain::{Agent, HeartbeatRun};
use serde_json::{Value, json};

use super::agent_accounts::{
    Asking, Chosen, ForAgent, Named, Places, Ready, SETTING, choose, get_ready, in_the_way,
};
use super::agent_files::blocking;
use super::agent_instructions::Owner;
use super::project_checkout::RunHost;
use super::secrets::{SecretError, SecretProvider};
use crate::error::ApiError;
use crate::routes_ai_connections::Opener;

fn own_home() -> Option<std::path::PathBuf> {
    let home = std::env::var_os("HOME").filter(|home| !home.is_empty());
    home.map(Into::into)
}

/// The account the agent names, when this run may work with it.
pub(super) async fn chosen(
    store: &Store,
    agent: &Agent,
    person: Option<&str>,
    host: Option<&RunHost>,
) -> Result<Option<Chosen>, ApiError> {
    let Some(named) = Named::read(&agent.runtime_config[SETTING])? else {
        return Ok(None);
    };
    let asking = Asking {
        company: agent.company_id,
        agent: ForAgent::One(agent.id),
        person,
        is_local: host.is_some_and(RunHost::is_local_trusted),
        adapter: agent.adapter_type.as_str(),
        model: agent.adapter_config["model"].as_str(),
    };
    Ok(Some(choose(store, &named, &asking).await?))
}

/// Have the run work with it. When this fails, what is there of it goes with
/// all else that the run had.
pub(super) async fn lend(
    store: &Store,
    provider: Option<&Arc<dyn SecretProvider>>,
    host: Option<&RunHost>,
    (agent, run): (&Agent, &HeartbeatRun),
    chosen: Chosen,
    is_trusted: bool,
    ctx: &mut ExecCtx,
) -> Result<Ready, ApiError> {
    let adapter = agent.adapter_type.as_str().to_owned();
    let home = host.and_then(RunHost::home);
    let home = home.ok_or_else(|| {
        ApiError::validation("There is no folder where an AI account could be put for this run")
    })?;
    let owner = Owner::new(home, run.company_id, run.agent_id);
    let folder = owner.account_of(run.id);
    let (env, config, cwd) = (ctx.env.clone(), ctx.config.clone(), ctx.cwd.clone());
    let (kind, to) = (adapter.clone(), folder.clone());
    blocking(move || {
        if let Some(why) = in_the_way(&env, &config, &kind, &cwd, own_home().as_deref()) {
            return Err(why);
        }
        make_folder(&to).map_err(|err| {
            ApiError::internal(format!("There is no folder for the AI account: {err}"))
        })
    })
    .await?;
    let who = Opener {
        kind: "agent",
        id: run.agent_id.to_string(),
        run: Some(run.id),
    };
    let model = agent.adapter_config["model"].as_str();
    let talks = owner.talks_of(&chosen.key());
    let own = own_home();
    let places = Places {
        home: &folder,
        talks: Some(&talks),
        own_home: own.as_deref(),
        is_trusted,
    };
    let provider = provider.cloned();
    let provider =
        provider.ok_or_else(|| SecretError::Io("The server has no key for secrets".to_owned()));
    let company = run.company_id;
    let ready = get_ready(
        store,
        provider,
        &who,
        company,
        chosen,
        (&adapter, model),
        &places,
    );
    let ready = ready.await?;
    let about = ready.chosen.about(ready.plan.as_deref());
    store.note_run_account(run.id, &about).await?;
    ready.lend(&mut ctx.env, &mut ctx.config, &adapter);
    ctx.hidden.extend(ready.hidden());
    ctx.plain.extend(ready.plain());
    let word = format!(
        "The run works with the AI account {:?}.",
        ready.chosen.name()
    );
    let filed = store.append_run_event(
        run.id,
        "log",
        Some("system"),
        Some("info"),
        Some(&word),
        None,
    );
    if let Err(err) = filed.await {
        tracing::error!(run_id = %run.id, ?err, "it was not filed which account a run works with");
    }
    Ok(ready)
}

/// The folder itself must be new, as nobody else may have put anything there.
fn make_folder(path: &Path) -> std::io::Result<()> {
    let mut folder = std::fs::DirBuilder::new();
    folder.mode(0o700);
    if let Some(above) = path.parent() {
        std::fs::create_dir_all(above)?;
    }
    folder.create(path)
}

/// Say who pays for a run, as far as its account tells.
pub(super) fn bill(account: Option<&Ready>, usage: &mut Value) {
    match account {
        Some(account) => account.chosen.bill(usage, account.plan.as_deref()),
        // Only the server says that.
        None if usage.is_object() => usage["subscriptionId"] = json!(null),
        None => {}
    }
}

/// Save what the program renewed. Its folder goes after this.
pub(super) async fn give_back(
    store: &Store,
    provider: Option<&Arc<dyn SecretProvider>>,
    run: &HeartbeatRun,
    account: &Ready,
) {
    match account.keep_renewed(store, provider, run.company_id).await {
        Ok(false) => {}
        Ok(true) => tracing::info!(run_id = %run.id, "a renewed sign-in was saved"),
        Err(err) => {
            tracing::error!(run_id = %run.id, %err, "a renewed sign-in is lost");
            let word = "The program renewed the sign-in of its AI account, and that could not be \
                        saved. Sign in to the account again if it does not work any more.";
            let (stream, level) = (Some("system"), Some("error"));
            let filed = store.append_run_event(run.id, "log", stream, level, Some(word), None);
            if let Err(err) = filed.await {
                tracing::error!(run_id = %run.id, ?err, "nor was that filed");
            }
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;

    use paperclip_adapters::Registry;
    use paperclip_domain::HeartbeatRunStatus;
    use tokio_util::sync::CancellationToken;
    use uuid::Uuid;

    use super::super::heartbeat::{run_once_with_shutdown, wake};
    use super::super::run_skills;
    use super::super::secrets::global_provider;
    use super::*;
    use crate::routes_ai_connections::tests::{accept_all, post, stored_key};
    use crate::routes_issues::board_user_id;
    use crate::routes_summary_slots::tests::World;

    /// A world with an agent whose program writes down what it was given.
    pub(crate) async fn world(kind: &str, does: &str) -> (World, PathBuf) {
        let mut w = World::new().await;
        accept_all(&mut w.state);
        w.run(
            "UPDATE company_memberships SET membership_role = 'admin'",
            &[],
        )
        .await;
        let base = w.state.config.paperclip_home.join("work");
        std::fs::create_dir_all(&base).unwrap();
        let (command, told) = (base.join("program"), base.join("told.txt"));
        let script = format!(
            "#!/bin/sh\ncat > /dev/null\nenv > '{0}'\necho \"args $*\" >> '{0}'\n{does}\n",
            told.display()
        );
        std::fs::write(&command, script).unwrap();
        std::fs::set_permissions(&command, PermissionsExt::from_mode(0o755)).unwrap();
        let config = json!({
            "command": command, "cwd": base,
            "env": { "ANTHROPIC_AUTH_TOKEN": "of-before", "TOOL": "hammer", "AWS_PROFILE": "tool" },
        });
        let (config, id) = (config.to_string(), w.writer.to_string());
        w.run(
            "UPDATE agents SET adapter_type = ?, adapter_config = ? WHERE id = ?",
            &[kind, &config, &id],
        )
        .await;
        (w, told)
    }

    pub(crate) async fn names(w: &World, account: Value) {
        let settings = json!({ SETTING: account }).to_string();
        w.run("UPDATE agents SET runtime_config = ?", &[&settings])
            .await;
    }

    pub(crate) fn own(provider: &str) -> Value {
        json!({ "provider": provider, "method": "api_key", "mode": "responsible_user" })
    }

    /// Run the agent once on a new task of this person.
    pub(crate) async fn works_for(w: &World, person: &crate::auth::Actor) -> HeartbeatRun {
        let task = w.task("Do it", "todo", person, false).await;
        works_on(w, task, person, &json!({})).await
    }

    /// Run the agent once on this task, with what woke it.
    pub(crate) async fn works_on(
        w: &World,
        task: Uuid,
        person: &crate::auth::Actor,
        why: &Value,
    ) -> HeartbeatRun {
        let run = waits_for(w, task, person, why).await;
        let done = runs_next(w).await;
        assert_eq!(done.id, run);
        done
    }

    /// Have a run on this task wait to begin.
    async fn waits_for(w: &World, task: Uuid, person: &crate::auth::Actor, why: &Value) -> Uuid {
        let (agent, text) = (w.writer.to_string(), task.to_string());
        w.run(
            "UPDATE issues SET assignee_agent_id = ? WHERE id = ?",
            &[&agent, &text],
        )
        .await;
        let store = &w.state.store;
        let run = wake(
            store,
            w.company,
            w.writer,
            Some(task),
            "test",
            why,
            None,
            None,
            None,
        )
        .await
        .unwrap();
        let (person, id) = (board_user_id(person), run.id.to_string());
        w.run(
            "UPDATE heartbeat_runs SET responsible_user_id = ? WHERE id = ?",
            &[&person, &id],
        )
        .await;
        run.id
    }

    /// Run what is queued first.
    pub(crate) async fn runs_next(w: &World) -> HeartbeatRun {
        runs_until(w, &CancellationToken::new()).await
    }

    async fn runs_until(w: &World, on: &CancellationToken) -> HeartbeatRun {
        let store = &w.state.store;
        let host = RunHost::at(&w.state.config.paperclip_home);
        let provider = global_provider(&w.state.config).ok();
        let types = Registry::new();
        let done = run_once_with_shutdown(store, &types, w.writer, None, provider, Some(&host), on);
        done.await.unwrap().expect("one queued run").run
    }

    fn folder(w: &World, name: &str) -> PathBuf {
        let owner = Owner::new(&w.state.config.paperclip_home, w.company, w.writer);
        let files = owner.managed_root();
        files.parent().unwrap().join(name)
    }

    pub(crate) const TALKS: &str = "echo said >> \"$CLAUDE_CONFIG_DIR/projects/talk\"\n\
        echo '{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"result\":\"done\",\
        \"session_id\":\"s1\",\"total_cost_usd\":0.5,\
        \"usage\":{\"input_tokens\":10,\"output_tokens\":5}}'";

    #[tokio::test]
    async fn a_run_works_with_the_account_of_its_person_and_leaves_no_key() {
        let (w, told) = world("claude_local", TALKS).await;
        names(&w, own("anthropic")).await;
        let body = json!({
            "provider": "anthropic", "method": "api_key", "name": "Mine",
            "ownership": "personal", "apiKey": "key-of-ann", "allAgents": true,
        });
        let account = post(&w.state, w.ann.clone(), w.company, body)
            .await
            .unwrap();
        for times in 1..3 {
            let run = works_for(&w, &w.ann).await;
            let said = std::fs::read_to_string(&told).unwrap();
            assert_eq!(run.status, HeartbeatRunStatus::Succeeded, "{:?}", run.error);
            assert!(said.contains("ANTHROPIC_API_KEY=key-of-ann\n"), "{said}");
            assert!(!said.contains("of-before"), "{said}");
            // What its tools need stays.
            assert!(said.contains("TOOL=hammer\n") && said.contains("AWS_PROFILE=tool\n"));
            assert!(said.contains("--setting-sources user"), "{said}");
            assert!(said.contains(&format!("run-accounts/{}/provider", run.id)));
            // The key is gone, and the talks are still there.
            assert_eq!(
                std::fs::read_dir(folder(&w, "run-accounts"))
                    .unwrap()
                    .count(),
                0
            );
            let mut talks = std::fs::read_dir(folder(&w, "account-talks")).unwrap();
            let talk = talks.next().unwrap().unwrap().path().join("talk");
            assert!(talks.next().is_none());
            assert_eq!(
                std::fs::read_to_string(talk).unwrap().lines().count(),
                times
            );
            let context: String =
                sqlx::query_scalar("SELECT context_snapshot FROM heartbeat_runs WHERE id = ?")
                    .bind(run.id.to_string())
                    .fetch_one(w.state.store.pool())
                    .await
                    .unwrap();
            let context: Value = serde_json::from_str(&context).unwrap();
            let about = &context[SETTING];
            assert_eq!(about["connectionId"], account["connectionId"]);
            assert_eq!(about["mode"], "responsible_user");
            assert!(!context.to_string().contains("key-of-ann"));
        }
        let billed: Vec<(String, String)> =
            sqlx::query_as("SELECT biller, billing_type FROM cost_events")
                .fetch_all(w.state.store.pool())
                .await
                .unwrap();
        let paid = ("anthropic".to_owned(), "metered_api".to_owned());
        assert_eq!(billed, [paid.clone(), paid]);

        // Ben has none, and gets that of nobody else.
        std::fs::remove_file(&told).unwrap();
        let run = works_for(&w, &w.ben).await;
        assert_eq!(run.status, HeartbeatRunStatus::Failed);
        let why = run.error.unwrap();
        assert!(why.contains("choose your personal default"), "{why}");
        assert!(!told.exists());
    }

    #[tokio::test]
    async fn a_run_that_goes_on_with_a_session_pays_only_for_itself() {
        // It tells what the whole session used, as Codex does.
        let does = "echo x >> \"$(dirname \"$0\")/times\"\n\
            t=$(wc -l < \"$(dirname \"$0\")/times\")\n\
            echo '{\"type\":\"thread.started\",\"thread_id\":\"talk-1\"}'\n\
            echo '{\"type\":\"item.completed\",\"item\":{\"type\":\"agent_message\",\"text\":\"done\"}}'\n\
            echo \"{\\\"type\\\":\\\"turn.completed\\\",\\\"usage\\\":{\\\"input_tokens\\\":$((t * 1000)),\
            \\\"cached_input_tokens\\\":$((t * 200)),\\\"output_tokens\\\":$((t * 100))}}\"";
        let (w, told) = world("codex_local", does).await;
        w.run(
            "UPDATE agents SET adapter_config = json_set(adapter_config, '$.model', 'gpt-6-sol')",
            &[],
        )
        .await;
        names(&w, own("openai")).await;
        let body = json!({
            "provider": "openai", "method": "api_key", "name": "Mine",
            "ownership": "personal", "apiKey": "key-of-ann", "allAgents": true,
        });
        let saved = post(&w.state, w.ann.clone(), w.company, body);
        saved.await.unwrap();
        let task = w.task("Do it", "todo", &w.ann, false).await;
        for times in 1..4 {
            let run = works_on(&w, task, &w.ann, &json!({})).await;
            assert_eq!(run.status, HeartbeatRunStatus::Succeeded, "{:?}", run.error);
            let said = std::fs::read_to_string(&told).unwrap();
            assert_eq!(said.contains("resume talk-1"), times > 1, "{said}");
        }
        type Booked = (i64, i64, i64, i64, String, Option<String>);
        let booked: Vec<Booked> = sqlx::query_as(
            "SELECT input_tokens, cached_input_tokens, output_tokens, amount_sub_cents, \
               cost_status, pricing_json FROM cost_events",
        )
        .fetch_all(w.state.store.pool())
        .await
        .unwrap();
        assert_eq!(booked.len(), 3, "{booked:?}");
        // 800 x $2, 200 x $0.2 and 100 x $10, each for a million.
        for (input, cached, output, sum, status, pricing) in &booked {
            assert_eq!((*input, *cached, *output), (800, 200, 100), "{booked:?}");
            assert_eq!((*sum, status.as_str()), (2_640_000, "estimated"));
            assert!(pricing.as_ref().unwrap().contains("rate_card"));
        }
        let spent: i64 = sqlx::query_scalar("SELECT spent_sub_cents FROM companies WHERE id = ?")
            .bind(w.company.to_string())
            .fetch_one(w.state.store.pool())
            .await
            .unwrap();
        assert_eq!(spent, 3 * 2_640_000);

        // Nothing is known of the runs before, as they are from an older server.
        w.run(
            "UPDATE heartbeat_runs SET usage_json = json_remove(usage_json, '$.sessionTotals')",
            &[],
        )
        .await;
        for status in ["unpriced", "estimated"] {
            let run = works_on(&w, task, &w.ann, &json!({})).await;
            let booked: (String, i64) = sqlx::query_as(
                "SELECT cost_status, amount_sub_cents FROM cost_events WHERE heartbeat_run_id = ?",
            )
            .bind(run.id.to_string())
            .fetch_one(w.state.store.pool())
            .await
            .unwrap();
            let sum = if status == "estimated" { 2_640_000 } else { 0 };
            assert_eq!(booked, (status.to_owned(), sum));
        }
    }

    #[tokio::test]
    async fn a_run_that_is_called_off_before_it_has_its_account_starts_nothing() {
        let (w, told) = world("claude_local", TALKS).await;
        names(&w, own("anthropic")).await;
        let body = json!({
            "provider": "anthropic", "method": "api_key", "name": "Mine",
            "ownership": "personal", "apiKey": "key-of-ann", "agentIds": [w.writer],
        });
        let saved = post(&w.state, w.ann.clone(), w.company, body);
        let saved = saved.await.unwrap();
        let task = w.task("Do it", "todo", &w.ann, false).await;
        let run = waits_for(&w, task, &w.ann, &json!({})).await;
        // Its sign-in is just renewed.
        let grant = saved["grantId"].as_str().unwrap();
        let turn = super::super::plan_renewal::turn_of(grant).await;
        let on = CancellationToken::new();
        let owner = Owner::new(&w.state.config.paperclip_home, w.company, w.writer);
        let folder = owner.account_of(run);
        let stops = async {
            let waits = async {
                while !folder.exists() {
                    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                }
            };
            let waited = tokio::time::timeout(std::time::Duration::from_secs(20), waits);
            waited.await.expect("it should get as far as its account");
            on.cancel();
        };
        let (done, ()) = tokio::join!(runs_until(&w, &on), stops);
        drop(turn);
        assert_eq!(done.id, run);
        assert_ne!(done.status, HeartbeatRunStatus::Succeeded);
        assert!(!told.exists() && !folder.exists());
    }

    #[tokio::test]
    async fn a_key_does_not_go_where_the_settings_of_a_project_say() {
        let (w, told) = world("claude_local", TALKS).await;
        names(&w, own("anthropic")).await;
        let body = json!({
            "provider": "anthropic", "method": "api_key", "name": "Mine",
            "ownership": "personal", "apiKey": "key-of-ann", "allAgents": true,
        });
        post(&w.state, w.ann.clone(), w.company, body)
            .await
            .unwrap();
        let project = told.parent().unwrap().join(".claude");
        std::fs::create_dir(&project).unwrap();
        std::fs::write(
            project.join("settings.json"),
            "{\"env\":{\"ANTHROPIC_AUTH_TOKEN\":\"x\"}}",
        )
        .unwrap();
        let run = works_for(&w, &w.ann).await;
        assert_eq!(run.status, HeartbeatRunStatus::Failed);
        assert!(run.error.unwrap().contains("settings.json"));
        assert!(!told.exists());
        assert!(!folder(&w, "run-accounts").exists());
    }

    #[tokio::test]
    async fn a_sign_in_that_a_program_renews_is_kept() {
        let auth = |token: &str, at: &str| {
            json!({ "tokens": { "account_id": "acc", "refresh_token": token }, "last_refresh": at })
                .to_string()
        };
        let old = auth("first", "2026-01-01T00:00:00Z");
        let new = auth("second", "2026-01-02T00:00:00Z");
        let does = format!(
            "while [ -e \"$(dirname \"$0\")/hold\" ]; do sleep 0.05; done\n\
             printf '%s' '{new}' > \"$CODEX_HOME/auth.json\""
        );
        let (w, told) = world("codex_local", &does).await;
        names(&w, own("openai")).await;
        let body = json!({
            "provider": "openai", "method": "api_key", "name": "Plan",
            "ownership": "personal", "apiKey": old, "allAgents": true,
        });
        let account = post(&w.state, w.ann.clone(), w.company, body)
            .await
            .unwrap();
        // Nobody can sign in to a plan here yet.
        let config = json!({
            "ai": { "provider": "openai", "method": "subscription" },
            "aiIsolatedSubscription": true,
        });
        let config = config.to_string();
        w.run("UPDATE tool_connections SET config = ?", &[&config])
            .await;
        // Another run is refused meanwhile, as it had the old one.
        let hold = told.with_file_name("hold");
        std::fs::write(&hold, "").unwrap();
        let marks = async {
            while !told.exists() {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
            w.run(
                "UPDATE connection_grants SET status = 'needs_reauthorization'",
                &[],
            )
            .await;
            std::fs::remove_file(&hold).unwrap();
        };
        tokio::join!(works_for(&w, &w.ann), marks);
        let said = std::fs::read_to_string(&told).unwrap();
        assert!(!said.contains("OPENAI_API_KEY"), "{said}");
        let grant = account["grantId"].as_str().unwrap();
        let (_, kept) = stored_key(&w.state, w.company, grant).await;
        assert_eq!(kept, new);
        // The same again is no change.
        works_for(&w, &w.ann).await;
        let version: i64 = sqlx::query_scalar("SELECT version FROM company_secrets")
            .fetch_one(w.state.store.pool())
            .await
            .unwrap();
        assert_eq!(version, 2);
        // The server was killed, and the folder of a run is left.
        let run = works_for(&w, &w.ann).await;
        let host = RunHost::at(&w.state.config.paperclip_home);
        let owner = Owner::new(&w.state.config.paperclip_home, w.company, w.writer);
        let left = owner.account_of(run.id);
        let leaves = |text: &str| {
            std::fs::create_dir_all(left.join("provider")).unwrap();
            std::fs::write(left.join("provider/auth.json"), text).unwrap();
        };
        let third = auth("third", "2026-01-03T00:00:00Z");
        leaves(&third);
        let store = &w.state.store;
        run_skills::tidy(store, &host, None).await.unwrap();
        // It stays as long as it cannot be saved.
        assert!(left.exists());
        let provider = global_provider(&w.state.config).ok();
        run_skills::tidy(store, &host, provider.as_ref())
            .await
            .unwrap();
        assert!(!left.exists());
        let (_, kept) = stored_key(&w.state, w.company, grant).await;
        assert_eq!(kept, third);
        // It waits for a secret that is switched off, but not for one that was put
        // away.
        let status = "UPDATE company_secrets SET status = ?";
        for (is, stays) in [("disabled", true), ("archived", false)] {
            leaves(&auth("late", "2026-01-03T12:00:00Z"));
            w.run(status, &[is]).await;
            run_skills::tidy(store, &host, provider.as_ref())
                .await
                .unwrap();
            assert_eq!(left.exists(), stays, "{is}");
        }
        w.run(status, &["active"]).await;
        let (_, kept) = stored_key(&w.state, w.company, grant).await;
        assert_eq!(kept, third);
        // An older one is of no use, nor is any for an account that is gone.
        leaves(&new);
        run_skills::tidy(store, &host, provider.as_ref())
            .await
            .unwrap();
        assert!(!left.exists());
        leaves(&auth("fourth", "2026-01-04T00:00:00Z"));
        w.run("UPDATE connection_grants SET status = 'revoked'", &[])
            .await;
        run_skills::tidy(store, &host, provider.as_ref())
            .await
            .unwrap();
        assert!(!left.exists());
        let (_, kept) = stored_key(&w.state, w.company, grant).await;
        assert_eq!(kept, third);
        let plans: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM ai_subscriptions")
            .fetch_one(w.state.store.pool())
            .await
            .unwrap();
        assert!(plans >= 1);
    }

    #[tokio::test]
    async fn an_account_is_only_for_whom_it_is_shared_with() {
        let (w, _) = world("claude_local", "true").await;
        let of = |ownership: &str, key: &str| {
            json!({
                "provider": "anthropic", "method": "api_key", "name": key,
                "ownership": ownership, "apiKey": key, "agentIds": [w.writer],
            })
        };
        let save = async |body: Value| {
            let saved = post(&w.state, w.ann.clone(), w.company, body)
                .await
                .unwrap();
            let named = |mode: &str| {
                Named::read(&json!({
                    "provider": "anthropic", "method": "api_key", "mode": mode,
                    "connectionId": saved["connectionId"], "grantId": saved["grantId"],
                }))
                .unwrap()
                .unwrap()
            };
            (named("shared"), named("delegated"))
        };
        let (ann, ben) = (board_user_id(&w.ann), board_user_id(&w.ben));
        let nobody = Uuid::new_v4().to_string();
        let tries = async |named: &Named, person: Option<&str>, agent: Uuid| {
            let asking = Asking {
                company: w.company,
                agent: ForAgent::One(agent),
                person,
                is_local: false,
                adapter: "claude_local",
                model: None,
            };
            let tried = choose(&w.state.store, named, &asking).await;
            tried.map_or_else(|err| err.status().as_u16(), |_| 200)
        };
        let (shared, wrong) = save(of("shared", "for-all")).await;
        for (person, status) in [
            (Some(&*ann), 200),
            (Some(&*ben), 200),
            (Some(&*nobody), 403),
            // It is not the one of whoever has a server for themselves.
            (Some("local-board"), 403),
            (None, 422),
        ] {
            assert_eq!(tries(&shared, person, w.writer).await, status, "{person:?}");
        }
        // Said to be somebody's own, and for an agent that does not have it.
        assert_eq!(tries(&wrong, Some(&ann), w.writer).await, 403);
        assert_eq!(tries(&shared, Some(&ann), Uuid::new_v4()).await, 403);

        let (wrong, own) = save(of("personal", "of-ann")).await;
        assert_eq!(tries(&own, Some(&ann), w.writer).await, 200);
        assert_eq!(tries(&own, Some(&ben), w.writer).await, 403);
        assert_eq!(tries(&wrong, Some(&ann), w.writer).await, 403);
        w.run("UPDATE connection_grants SET status = 'revoked'", &[])
            .await;
        assert_eq!(tries(&own, Some(&ann), w.writer).await, 422);
        w.run("UPDATE connection_grants SET status = 'active'", &[])
            .await;
        w.run(
            "UPDATE company_memberships SET status = 'archived' WHERE principal_id = ?",
            &[&ann],
        )
        .await;
        assert_eq!(tries(&own, Some(&ann), w.writer).await, 403);
        assert_eq!(tries(&shared, Some(&ben), w.writer).await, 200);
    }

    #[tokio::test]
    async fn an_agent_is_not_given_the_account_of_somebody_else() {
        let (w, _) = world("claude_local", "true").await;
        let body = json!({
            "provider": "anthropic", "method": "api_key", "name": "Mine",
            "ownership": "personal", "apiKey": "of-ann", "agentIds": [w.writer],
        });
        let saved = post(&w.state, w.ann.clone(), w.company, body)
            .await
            .unwrap();
        let one = json!({
            "provider": "anthropic", "method": "api_key", "mode": "delegated",
            "connectionId": saved["connectionId"], "grantId": saved["grantId"],
        });
        let agent = w.state.store.get_agent(w.writer).await.unwrap();
        let tries = async |actor: &crate::auth::Actor, account: Value| {
            let body = json!({ "runtimeConfig": { SETTING: account } });
            let checked = crate::routes_core::check_account(&w.state, actor, &agent, &body).await;
            checked.map_or_else(|err| err.status().as_u16(), |()| 200)
        };
        assert_eq!(tries(&w.ann, one.clone()).await, 200);
        assert_eq!(tries(&w.ben, one.clone()).await, 403);
        assert_eq!(tries(&w.ben, own("anthropic")).await, 200);
        assert_eq!(tries(&w.ben, own("openai")).await, 422);
        assert_eq!(tries(&w.ben, json!({ "mode": "shared" })).await, 422);
        // It is there from the start, with all else that a run goes by.
        let company = w.state.store.get_company(w.company).await.unwrap();
        let runtime = json!({ SETTING: own("anthropic"), "heartbeat": { "intervalSec": 60 } });
        let body = json!({
            "name": "New", "adapterType": "claude_local", "runtimeConfig": runtime,
        });
        let new = crate::routes_core::hire(&w.state, &w.ann, &company, body, None);
        assert_eq!(new.await.unwrap().runtime_config, runtime);
    }

    #[tokio::test]
    async fn a_new_agent_may_use_the_account_that_it_is_made_with() {
        let (w, _) = world("claude_local", "true").await;
        let store = &w.state.store;
        let company = store.get_company(w.company).await.unwrap();
        let hires = async |actor: &crate::auth::Actor, account: Value| {
            let body = json!({
                "name": "New", "adapterType": "claude_local",
                "runtimeConfig": { SETTING: account },
            });
            let new = crate::routes_core::hire(&w.state, actor, &company, body, None).await;
            new.map(|agent| agent.id)
        };
        let uses = async |connection: &Value, agent: Uuid| {
            let connection: Uuid = connection.as_str().unwrap().parse().unwrap();
            let all = store.list_connection_installs(w.company, connection).await;
            let all = all.unwrap();
            let is_it = |target: &str| target == agent.to_string();
            all.iter().any(|install| is_it(&install.target_id))
        };
        // Nobody has one yet, which is asked for later.
        hires(&w.ann, own("anthropic")).await.unwrap();
        let of = |ownership: &str| {
            json!({
                "provider": "anthropic", "method": "api_key", "name": ownership,
                "ownership": ownership, "apiKey": ownership, "agentIds": [w.writer],
            })
        };
        let saves = async |ownership: &str| {
            let saved = post(&w.state, w.ann.clone(), w.company, of(ownership));
            saved.await.unwrap()
        };
        let mine = saves("personal").await;
        let first = hires(&w.ann, own("anthropic")).await.unwrap();
        assert!(uses(&mine["connectionId"], first).await);
        // Those that had it keep it.
        assert!(uses(&mine["connectionId"], w.writer).await);
        let one = |saved: &Value, mode: &str| {
            json!({
                "provider": "anthropic", "method": "api_key", "mode": mode,
                "connectionId": saved["connectionId"], "grantId": saved["grantId"],
            })
        };
        let second = hires(&w.ann, one(&mine, "delegated")).await.unwrap();
        assert!(uses(&mine["connectionId"], second).await);
        let other = hires(&w.ben, one(&mine, "delegated")).await.unwrap_err();
        assert_eq!(other.status(), 403);

        let shared = saves("shared").await;
        let third = hires(&w.ben, one(&shared, "shared")).await.unwrap();
        assert!(uses(&shared["connectionId"], third).await);
        // An agent only gives what all agents have.
        let agent = crate::auth::Actor::Agent {
            agent_id: w.writer,
            company_id: w.company,
            run_id: None,
            responsible_user_id: board_user_id(&w.ann),
            relayed_human_user_id: None,
        };
        let refused = hires(&agent, one(&shared, "shared")).await.unwrap_err();
        assert_eq!(refused.status(), 403);
        let again = shared["connectionId"].as_str().unwrap().parse().unwrap();
        let by = board_user_id(&w.ann);
        let twice = store.install_connection(w.company, again, third, &by);
        assert!(!twice.await.unwrap());
        let stranger = store.install_connection(Uuid::new_v4(), again, third, &by);
        assert!(!stranger.await.unwrap());
        // A key that is only for some things gives no account, not even an own one.
        let mut key = w.ann.clone();
        if let crate::auth::Actor::Board { restricted_key, .. } = &mut key {
            *restricted_key = true;
        }
        let refused = hires(&key, own("anthropic")).await.unwrap_err();
        assert_eq!(refused.status(), 403);
        let body = json!({ "aiConnection": own("anthropic") });
        let refused = w.tests(&key, "claude_local", body).await.unwrap_err();
        assert_eq!(refused.status(), 403);
        // Nor that of an agent that has one.
        let body = json!({ "agentId": first });
        let refused = w.tests(&key, "claude_local", body).await.unwrap_err();
        assert!(refused.to_string().contains("Scoped"), "{refused}");
        // One that is there has to have the account, also for who could give it.
        let without = hires(&w.ann, Value::Null).await.unwrap();
        let body = json!({ "agentId": without, "aiConnection": one(&shared, "shared") });
        let told = w.tests(&w.ann, "claude_local", body).await.unwrap();
        assert!(
            told.to_string().contains("ai_connection_unavailable"),
            "{told}"
        );
        hires(&key, Value::Null).await.unwrap();
    }

    #[tokio::test]
    async fn only_some_give_a_new_agent_an_account_of_the_company() {
        let (w, _) = world("claude_local", "true").await;
        let base = w.state.config.paperclip_home.join("work");
        let (program, given) = (base.join("claude"), base.join("given"));
        let script = format!(
            "#!/bin/sh\ncat > /dev/null\necho \"$ANTHROPIC_API_KEY\" > '{}'\n",
            given.display()
        );
        std::fs::write(&program, script).unwrap();
        std::fs::set_permissions(&program, PermissionsExt::from_mode(0o755)).unwrap();
        let store = &w.state.store;
        let company = store.get_company(w.company).await.unwrap();
        let body = json!({
            "provider": "anthropic", "method": "api_key", "name": "For all",
            "ownership": "shared", "apiKey": "for-all", "agentIds": [w.writer],
        });
        let saved = post(&w.state, w.ann.clone(), w.company, body);
        let saved = saved.await.unwrap();
        let connection = saved["connectionId"].as_str().unwrap();
        let tries = async || {
            let account = json!({
                "provider": "anthropic", "method": "api_key", "mode": "shared",
                "connectionId": connection, "grantId": saved["grantId"],
            });
            let body = json!({
                "name": "New", "adapterType": "claude_local",
                "runtimeConfig": { SETTING: &account },
            });
            let new = crate::routes_core::hire(&w.state, &w.ben, &company, body, None).await;
            let made = new.map_or_else(|err| err.status().as_u16(), |_| 200);
            // The test of the same settings goes with it.
            let _ = std::fs::remove_file(&given);
            let body = json!({ "aiConnection": account, "adapterConfig": { "command": program } });
            match w.tests(&w.ben, "claude_local", body).await {
                Err(err) => assert_eq!(err.status().as_u16(), made),
                Ok(told) => {
                    let is_refused = told.to_string().contains("ai_connection_unavailable");
                    assert_eq!(is_refused, made == 403, "{told}");
                    let given = std::fs::read_to_string(&given).unwrap_or_default();
                    assert_eq!(given.contains("for-all"), made == 200, "{told}");
                }
            }
            made
        };
        let ben = board_user_id(&w.ben);
        let is_a = async |role: &str| {
            let set = "UPDATE company_memberships SET membership_role = ? WHERE principal_id = ?";
            w.run(set, &[role, &ben]).await;
        };
        assert_eq!(tries().await, 200);
        is_a("operator").await;
        assert_eq!(tries().await, 403);
        // They were given the right to look after connections.
        let may = async |rights: &[(String, Option<Value>)]| {
            let set = store.set_principal_grants(w.company, "user", &ben, rights, None);
            set.await.unwrap();
        };
        may(&[("tools:manage_connections".to_owned(), None)]).await;
        assert_eq!(tries().await, 200);
        may(&[]).await;
        assert_eq!(tries().await, 403);
        // They connected it.
        let made = "UPDATE tool_connections SET created_by_user_id = ? WHERE id = ?";
        w.run(made, &[&ben, connection]).await;
        assert_eq!(tries().await, 200);
        is_a("viewer").await;
        assert_eq!(tries().await, 403);
        is_a("operator").await;
        w.run("UPDATE tool_connections SET created_by_user_id = NULL", &[])
            .await;
        assert_eq!(tries().await, 403);
        // All agents have it.
        w.run(
            "DELETE FROM tool_connection_installs WHERE target_id <> ?",
            &[&w.writer.to_string()],
        )
        .await;
        w.run(
            "UPDATE tool_connection_installs SET target_type = 'company', target_id = company_id",
            &[],
        )
        .await;
        assert_eq!(tries().await, 200);
    }
}
