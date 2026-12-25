//! What a run is told of the instructions of its agent (P16 step 3). TS has
//! each adapter read the file. Here the server does, once for all of them.

use std::path::{Path, PathBuf};

use paperclip_db::Store;
use paperclip_domain::Agent;
use paperclip_domain::HeartbeatRun;
use serde_json::json;

use super::agent_file_copies::{self, guidance, may_save_own};
use super::agent_files::{MAX_TEXT_BYTES, blocking};
use super::agent_instructions::{Owner, PROMPT, Place, text};
use super::project_checkout::RunHost;
use crate::error::ApiError;
use crate::routes_agent_instructions::reads_instructions;

/// Some commands get the prompt as an argument, which a host takes up to 128
/// KiB. Longer instructions are left to the agent to read.
const MOST_TOLD: usize = 76 * 1024;

#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct Told {
    /// What comes before the prompt.
    pub text: String,
    /// The copy of the agent's files that the run works in.
    pub home: Option<PathBuf>,
    /// For whoever reads of the run.
    pub warnings: Vec<String>,
}

impl Told {
    fn warn(&mut self, warning: String) {
        self.warnings.push(warning);
    }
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
    let Some((host, home)) = host.and_then(|host| Some((host, host.home()?))) else {
        return Told::default();
    };
    if !is_told(agent.adapter_type.as_str()) {
        return Told::default();
    }
    // What an earlier run saved late belongs in this one's copy.
    agent_file_copies::collect_left(store, host, Some(agent.id)).await;
    let owner = Owner::new(home, agent.company_id, agent.id);
    let mut told = Told::default();
    if let Err(err) = tell(store, host, &owner, run, &mut told).await {
        told.warn(format!(
            "The instructions of the agent could not be read, so the run works without them: {err}"
        ));
    }
    told
}

async fn tell(
    store: &Store,
    host: &RunHost,
    owner: &Owner,
    run: &HeartbeatRun,
    told: &mut Told,
) -> Result<(), ApiError> {
    // Not between a file and the settings that say where it is.
    let _turn = owner.turn().await;
    let agent = store.get_agent(owner.agent_id).await?;
    let (of, config) = (owner.clone(), agent.adapter_config.clone());
    let place = blocking(move || Ok(Place::of(&of, &config).found(&of, &config)?)).await?;
    let Some(root) = place.root.clone() else {
        if let Some(prompt) = text(&agent.adapter_config, PROMPT) {
            told.text = filled(prompt, &agent, run) + "\n\n";
        }
        return Ok(());
    };
    let is_own = !place.is_external(owner);
    if is_own {
        match agent_file_copies::prepare(store, owner, run.id, &place.entry).await {
            Ok(copy) => told.home = Some(copy),
            Err(err) => told.warn(format!(
                "The run has no copy of the agent's files, and cannot change them: {err}"
            )),
        }
    }
    let at = told.home.clone().unwrap_or(root);
    let (of, from, entry) = (owner.clone(), at.clone(), place.entry.clone());
    let read = blocking(move || read(&of, &from, &entry)).await;
    // Of its files it hears also when its instructions cannot be read.
    let guidance = match (&told.home, is_own) {
        (Some(home), _) => {
            let works_for = run.responsible_user_id.as_deref().unwrap_or_default();
            let ids = (agent.company_id, agent.id);
            let is_local = host.is_local_trusted();
            let is_kept = may_save_own(store, is_local, ids, Some(run.id), works_for).await?;
            guidance(&home.to_string_lossy(), &place.entry, is_kept)
        }
        (None, true) => {
            "Do not change the files there. This run has no copy of its own.\n\n".to_owned()
        }
        (None, false) => String::new(),
    };
    match read {
        Ok(text) => told.text = text + &guidance,
        Err(err) => {
            told.text = guidance;
            return Err(err);
        }
    }
    Ok(())
}

/// The instructions with where they are. It blocks.
fn read(owner: &Owner, root: &Path, entry: &str) -> Result<String, ApiError> {
    let path = root.join(entry);
    let shown = path.display();
    let missing = || ApiError::not_found(format!("{shown} is not there"));
    let folder = owner.open(root)?.ok_or_else(missing)?;
    let found = folder.inspect(entry, MAX_TEXT_BYTES)?.ok_or_else(missing)?;
    let text = found.bytes.and_then(|bytes| String::from_utf8(bytes).ok());
    let text = text
        .ok_or_else(|| ApiError::validation(format!("{shown} is no text, or larger than 1 MiB")))?;
    if text.trim().is_empty() {
        return Ok(String::new());
    }
    let from = path.parent().unwrap_or(root).display();
    Ok(match text.len() > MOST_TOLD {
        true => format!(
            "Your agent instructions are in {shown}. Read all of that file before you do \
             anything else. Resolve any relative file references in it from {from}/.\n\n"
        ),
        false => format!(
            "{text}\n\nThe above agent instructions were loaded from {shown}. Resolve any \
             relative file references from {from}/.\n\n"
        ),
    })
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
    use serde_json::Value;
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
        w.write("AGENTS.md", "Be kind.");
        w.write("other.md", "Other");
        let told = w.told().await;
        assert!(told.warnings.is_empty(), "{told:?}");
        let home = told.home.unwrap();
        assert!(home.starts_with(w.owner.copy_of(w.run.id)));
        assert_eq!(std::fs::read(home.join("other.md")).unwrap(), b"Other");
        let root = home.display();
        let expected = format!(
            "Be kind.\n\nThe above agent instructions were loaded from {root}/AGENTS.md. Resolve \
             any relative file references from {root}/.\n\nYour own files are in {root} "
        );
        assert!(told.text.starts_with(&expected), "{}", told.text);
        // The run works for nobody.
        assert!(told.text.contains("is not saved after this run"));
        // A long one is named, and an empty one says nothing.
        w.write("AGENTS.md", "x".repeat(MOST_TOLD + 1));
        let long = w.told().await.text;
        assert!(long.starts_with("Your agent instructions are in") && long.len() < 3000);
        w.write("AGENTS.md", " \n");
        assert!(w.told().await.text.starts_with("Your own files"));
    }

    #[tokio::test]
    async fn a_run_goes_on_without_what_cannot_be_read() {
        let w = World::new("claude_local", json!({})).await;
        assert_eq!(w.told().await, Told::default());
        w.write("AGENTS.md", [0xff, 0xfe]);
        assert!(w.told().await.warnings[0].contains("is no text"));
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
        assert!(w.told().await.warnings[0].contains("is not there"));
        std::os::unix::fs::symlink(&key, &file).unwrap();
        let told = w.told().await;
        assert!(!told.warnings.is_empty() && !format!("{told:?}").contains("secret"));
        assert!(!told.home.unwrap().join("AGENTS.md").exists());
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
