//! What a run is told of the instructions of its agent (P16 step 3). TS has
//! each adapter read the file. Here the server does, once for all of them.

use paperclip_db::Store;
use paperclip_domain::Agent;
use paperclip_domain::HeartbeatRun;
use serde_json::{Value, json};

use super::agent_files::{MAX_TEXT_BYTES, blocking};
use super::agent_instructions::{Owner, PROMPT, Place, opened, text};
use super::project_checkout::RunHost;
use crate::error::ApiError;
use crate::routes_agent_instructions::reads_instructions;

/// Some commands get the prompt as an argument, which a host takes up to 128
/// KiB. Longer instructions are left to the agent to read.
const MOST_TOLD: usize = 96 * 1024;

#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct Told {
    /// What comes before the prompt.
    pub text: String,
    /// For whoever reads of the run.
    pub warning: Option<String>,
}

/// Whether an adapter runs an agent that can be told something. What
/// `process` and `http` start gets the task alone, as in TS.
fn is_told(adapter_type: &str) -> bool {
    const MORE: [&str; 4] = ["acpx_local", "cursor_cloud", "grok_local", "hermes_local"];
    reads_instructions(adapter_type) || MORE.contains(&adapter_type)
}

pub(super) async fn told(
    store: &Store,
    host: Option<&RunHost>,
    agent: &Agent,
    run: &HeartbeatRun,
) -> Told {
    let Some(home) = host.and_then(RunHost::home) else {
        return Told::default();
    };
    if !is_told(agent.adapter_type.as_str()) {
        return Told::default();
    }
    let owner = Owner::new(home, agent.company_id, agent.id);
    let read = async {
        // Not between a file and the settings that say where it is.
        let _turn = owner.turn().await;
        let agent = store.get_agent(agent.id).await?;
        let of = owner.clone();
        let config = agent.adapter_config.clone();
        let read = blocking(move || read(&of, &config)).await?;
        Ok::<_, ApiError>(match read {
            Some(text) => text,
            None => text(&agent.adapter_config, PROMPT)
                .map(|prompt| filled(prompt, &agent, run) + "\n\n")
                .unwrap_or_default(),
        })
    };
    match read.await {
        Ok(text) => Told {
            text,
            warning: None,
        },
        Err(err) => Told {
            text: String::new(),
            warning: Some(format!(
                "The instructions of the agent could not be read, so the run works without them: {}",
                err
            )),
        },
    }
}

/// The instructions with where they are, unless the agent has none. It
/// blocks.
fn read(owner: &Owner, config: &Value) -> Result<Option<String>, ApiError> {
    let place = Place::of(owner, config).found(owner, config)?;
    let Some(root) = place.root else {
        return Ok(None);
    };
    let (place, folder) = opened(owner, config).map(|(place, folder)| (place.entry, folder))?;
    let path = root.join(&place);
    let shown = path.display();
    let found = folder.inspect(&place, MAX_TEXT_BYTES)?;
    let found = found.ok_or_else(|| ApiError::not_found(format!("{shown} is not there")))?;
    let text = found.bytes.and_then(|bytes| String::from_utf8(bytes).ok());
    let text = text
        .ok_or_else(|| ApiError::validation(format!("{shown} is no text, or larger than 1 MiB")))?;
    let from = path.parent().unwrap_or(&root).display();
    if text.trim().is_empty() {
        return Ok(Some(String::new()));
    }
    Ok(Some(match text.len() > MOST_TOLD {
        true => format!(
            "Your agent instructions are in {shown}. Read all of that file before you do \
             anything else. Resolve any relative file references in it from {from}/.\n\n"
        ),
        false => format!(
            "{text}\n\nThe above agent instructions were loaded from {shown}. Resolve any \
             relative file references from {from}/.\n\n"
        ),
    }))
}

/// A text of before there were files, with what it asks for in `{{…}}` (TS
/// `renderTemplate`).
fn filled(template: &str, agent: &Agent, run: &HeartbeatRun) -> String {
    let known = json!({
        "agentId": agent.id,
        "companyId": agent.company_id,
        "runId": run.id,
        "company": { "id": agent.company_id },
        "agent": {
            "id": agent.id,
            "companyId": agent.company_id,
            "name": agent.name,
            "role": agent.role,
            "title": agent.title,
        },
        "run": { "id": run.id },
    });
    let is_key = |c: char| c.is_ascii_alphanumeric() || "_.-".contains(c);
    let mut text = String::new();
    let mut rest = template;
    while let Some((before, after)) = rest.split_once("{{") {
        text.push_str(before);
        match after.split_once("}}") {
            Some((key, after)) if !key.trim().is_empty() && key.trim().chars().all(is_key) => {
                let said = (key.trim().split('.')).fold(&known, |value, part| &value[part]);
                text.push_str(said.as_str().unwrap_or_default());
                rest = after;
            }
            // Something else that looks like it.
            _ => {
                text.push_str("{{");
                rest = after;
            }
        }
    }
    text + rest
}

#[cfg(test)]
mod tests {
    use paperclip_domain::{AdapterType, AgentRole};
    use uuid::Uuid;

    use super::*;

    struct World {
        store: Store,
        host: RunHost,
        agent: Agent,
        owner: Owner,
        run: HeartbeatRun,
        home: std::path::PathBuf,
    }

    impl Drop for World {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.home);
        }
    }

    impl World {
        async fn new(adapter: &str, config: Value) -> Self {
            let home = std::env::temp_dir()
                .canonicalize()
                .unwrap()
                .join(format!("paperclip-p16-{}", Uuid::new_v4()));
            let store = Store::connect_memory().await.unwrap();
            let company = store.create_company("Company", "TOL").await.unwrap().id;
            let kind = AdapterType::new(adapter).unwrap();
            let role = AgentRole::General;
            let agent = store
                .create_agent(company, "Ada", role, &kind, &config, None, false)
                .await
                .unwrap();
            let none = json!({});
            crate::services::heartbeat::wake(
                &store, company, agent.id, None, "test", &none, None, None, None,
            )
            .await
            .unwrap();
            let run = store.claim_next_run(agent.id).await.unwrap().unwrap();
            let owner = Owner::new(&home, company, agent.id);
            Self {
                host: RunHost::at(&home),
                store,
                agent,
                owner,
                run,
                home,
            }
        }

        fn write(&self, name: &str, content: impl AsRef<[u8]>) -> String {
            let root = self.owner.managed_root();
            std::fs::create_dir_all(&root).unwrap();
            std::fs::write(root.join(name), content).unwrap();
            root.to_str().unwrap().to_owned()
        }

        async fn told(&self) -> Told {
            told(&self.store, Some(&self.host), &self.agent, &self.run).await
        }
    }

    #[tokio::test]
    async fn a_run_is_told_the_entry_file_and_where_it_is() {
        let w = World::new("codex_local", json!({ "promptTemplate": "Old." })).await;
        let root = w.write("AGENTS.md", "Be kind.");
        w.write("other.md", "Other");
        let told = w.told().await;
        assert_eq!(told.warning, None);
        let expected = format!(
            "Be kind.\n\nThe above agent instructions were loaded from {root}/AGENTS.md. Resolve \
             any relative file references from {root}/.\n\n"
        );
        assert_eq!(told.text, expected);
        // A long one is named, and an empty one says nothing.
        w.write("AGENTS.md", "x".repeat(MOST_TOLD + 1));
        let long = w.told().await.text;
        assert!(long.starts_with("Your agent instructions are in") && long.len() < 1000);
        w.write("AGENTS.md", " \n");
        assert_eq!(w.told().await, Told::default());
    }

    #[tokio::test]
    async fn a_run_goes_on_without_what_cannot_be_read() {
        let w = World::new("claude_local", json!({})).await;
        assert_eq!(w.told().await, Told::default());
        w.write("AGENTS.md", [0xff, 0xfe]);
        assert!(w.told().await.warning.unwrap().contains("is no text"));
        // An agent may leave a link to something it should not have told.
        let file = w.owner.managed_root().join("AGENTS.md");
        std::fs::remove_file(&file).unwrap();
        let key = w.home.join("key");
        std::fs::write(&key, "secret").unwrap();
        w.write("other.md", "Other");
        let config = json!({
            "instructionsBundleMode": "managed",
            "instructionsRootPath": w.owner.managed_root().to_str(),
            "instructionsEntryFile": "AGENTS.md",
        });
        sqlx::query("UPDATE agents SET adapter_config = ?")
            .bind(config.to_string())
            .execute(w.store.pool())
            .await
            .unwrap();
        assert!(w.told().await.warning.unwrap().contains("is not there"));
        std::os::unix::fs::symlink(&key, &file).unwrap();
        let told = w.told().await;
        assert!(told.warning.is_some() && !format!("{told:?}").contains("secret"));
    }

    #[tokio::test]
    async fn a_text_of_before_is_told_with_its_placeholders() {
        let prompt = "I am {{ agent.name }} ({{agent.id}}). {{nothing}}{{ not this }} {{";
        let w = World::new("grok_local", json!({ "promptTemplate": prompt })).await;
        let expected = format!("I am Ada ({}). {{{{ not this }}}} {{{{\n\n", w.agent.id);
        assert_eq!(w.told().await.text, expected);
        let w = World::new("process", json!({ "promptTemplate": prompt })).await;
        w.write("AGENTS.md", "Be kind.");
        assert_eq!(w.told().await, Told::default());
    }
}
