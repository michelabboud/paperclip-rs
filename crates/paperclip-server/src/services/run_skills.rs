//! The skills an agent has in a run (P17 b). TS links them into the folders
//! that each program looks in, which all agents of the server share. Here a
//! run has a folder with its own, which goes when it ends, and is told what is
//! in it. So it is the same for every program.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use paperclip_db::{Store, StoreError};
use paperclip_domain::{Agent, HeartbeatRun, HeartbeatRunStatus};
use serde_json::Value;
use sha2::{Digest, Sha256};
use uuid::Uuid;

use super::agent_accounts::{self, SETTING};
use super::agent_files::{blocking, file_path};
use super::agent_instructions::Owner;
use super::agent_skills::{Choice, Library, field, has_skills, may_pin};
use super::heartbeat::is_seen_to;
use super::project_checkout::RunHost;
use super::secrets::SecretProvider;
use crate::auth::{Actor, EVERYBODY};
use crate::error::ApiError;
use crate::routes_skills::build_skill_runtime_name;

/// Below the folder of a run's skills. Claude Code looks there in each folder
/// it is given.
const BELOW: &str = ".claude/skills";
/// Of the list of skills. Together with the instructions it has to fit in one
/// argument of a program.
const MOST_LISTED: usize = 16 * 1024;
const MOST_OTHERS: usize = 4 * 1024;
const LONGEST_NAME: usize = 100;
const LONGEST_DESCRIPTION: usize = 300;
/// Of all files of a run's skills together.
const MOST_BYTES: usize = 256 * 1024 * 1024;
/// Folders of earlier runs that are looked at at once.
const MOST_LEFT: usize = 100;
/// Agents whose folders are looked at at once.
const PAGE: i64 = 200;

#[derive(Debug, Default)]
pub(super) struct Given {
    /// Where they are, if there are any.
    pub folder: Option<PathBuf>,
    /// What the run is told of them.
    pub text: String,
    /// Another one when any of them has changed.
    pub digest: Option<String>,
    pub warnings: Vec<String>,
}

struct File {
    path: String,
    bytes: Vec<u8>,
    can_run: bool,
}

struct Skill {
    key: String,
    folder: String,
    name: String,
    description: String,
    files: Vec<File>,
}

impl Skill {
    fn size(&self) -> usize {
        self.files.iter().map(|file| file.bytes.len()).sum()
    }
}

/// Text of a skill in one line, as a skill could else add lines of its own to
/// what the server tells the agent.
fn one_line(text: &str, most: usize) -> String {
    let text = text.replace(char::is_control, " ");
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    match text.char_indices().nth(most) {
        Some((at, _)) => format!("{}…", &text[..at]),
        None => text,
    }
}

/// Have the skills of the agent ready for a run. One that cannot be had is
/// left out, and whoever reads of the run hears why.
pub(super) async fn given(
    store: &Store,
    host: Option<&RunHost>,
    provider: Option<&Arc<dyn SecretProvider>>,
    (agent, run): (&Agent, &HeartbeatRun),
) -> Given {
    let mut given = Given::default();
    let Some(home) = host.and_then(RunHost::home) else {
        return given;
    };
    if !has_skills(agent.adapter_type.as_str()) {
        return given;
    }
    let owner = Owner::new(home, agent.company_id, agent.id);
    clear_left(store, provider, &owner).await;
    if let Err(err) = give(store, &owner, agent, run, &mut given).await {
        given.warnings.push(format!(
            "The skills of the agent could not be read, so the run works without them: {err}"
        ));
    }
    given
}

/// The agent of a run with what its task lets it read, as when it asks the
/// server.
pub(super) async fn who_runs(
    store: &Store,
    agent_id: Uuid,
    run: &HeartbeatRun,
) -> Result<Actor, StoreError> {
    let works_for = match store.rules_of_run(run.id).await?.reads_open_only {
        true => EVERYBODY.to_owned(),
        false => run.responsible_user_id.clone().unwrap_or_default(),
    };
    Ok(Actor::Agent {
        agent_id,
        company_id: run.company_id,
        responsible_user_id: works_for,
        run_id: Some(run.id),
        relayed_human_user_id: None,
    })
}

async fn give(
    store: &Store,
    owner: &Owner,
    agent: &Agent,
    run: &HeartbeatRun,
    given: &mut Given,
) -> Result<(), ApiError> {
    let actor = who_runs(store, agent.id, run).await?;
    let library = Library::seen_by(store, &actor, agent.company_id).await?;
    let may_pin = may_pin(store).await?;
    let choices = library.choices(&agent.adapter_config);
    let root = owner.skills_of(run.id);
    let (mut skills, mut digests, mut bytes) = (Vec::new(), Vec::new(), 0);
    for choice in &choices {
        let row = library.of_key(&choice.key);
        let skill = match row {
            Some(row) => read(store, agent.company_id, row, choice, may_pin).await,
            None => Err(library.why_not(&choice.key).to_owned()),
        };
        let written = match skill {
            Ok(skill) if bytes + skill.size() > MOST_BYTES => {
                Err("the skills before it are too large together".to_owned())
            }
            Ok(skill) => {
                bytes += skill.size();
                let (of, to) = (owner.clone(), root.clone());
                blocking(move || {
                    write(&of, &to, &skill)?;
                    let digest = digest(&skill);
                    // They are not kept, as those of all can be a lot.
                    let files = Vec::new();
                    Ok((Skill { files, ..skill }, digest))
                })
                .await
                .map_err(|err| err.to_string())
            }
            Err(why) => Err(why),
        };
        match written {
            Ok((skill, digest)) => {
                skills.push(skill);
                digests.push(digest);
            }
            Err(why) => given.warnings.push(left_out(&choice.key, &why)),
        }
    }
    let is_enabled = |key: &str| choices.iter().any(|one| one.key == key);
    let others = library.0.iter().map(|one| field(one, "key"));
    let others: Vec<_> = others.filter(|&key| !is_enabled(key)).collect();
    given.text = listed(&root, &skills) + &not_enabled(&others);
    if !skills.is_empty() {
        given.digest = Some(digests.join(" "));
        given.folder = Some(root);
        if let Some(why) = cannot_read(agent) {
            given.warnings.push(why.to_owned());
        }
    }
    Ok(())
}

fn left_out(key: &str, why: &str) -> String {
    let key = one_line(key, LONGEST_NAME);
    format!("The skill {key} is enabled for the agent, but the run does not have it: {why}")
}

async fn read(
    store: &Store,
    company: Uuid,
    row: &Value,
    choice: &Choice,
    may_pin: bool,
) -> Result<Skill, String> {
    let wrong = |_| "it has no id".to_owned();
    let id: Uuid = field(row, "id").parse().map_err(wrong)?;
    let pinned = choice.version.as_deref().filter(|_| may_pin);
    let version = pinned.or_else(|| row["currentVersionId"].as_str());
    let files = match version {
        Some(version) => {
            let version: Uuid = version.parse().map_err(wrong)?;
            let version = store.get_skill_version(company, id, version).await;
            let version = version.map_err(|_| "its version is not there any more".to_owned())?;
            let files = version["fileInventory"].as_array();
            let files = files.into_iter().flatten().map(file_of);
            files.collect::<Option<Vec<_>>>()
        }
        // From before there were versions.
        None => Some(vec![File {
            path: "SKILL.md".to_owned(),
            bytes: field(row, "markdown").into(),
            can_run: false,
        }]),
    };
    let files = files.ok_or("one of its files cannot be read")?;
    if !files.iter().any(|file| file.path == "SKILL.md") {
        return Err("it has no SKILL.md".to_owned());
    }
    let key = field(row, "key").to_owned();
    let folder = build_skill_runtime_name(&key, field(row, "slug"));
    if folder.contains('/') || file_path(&folder).is_err() {
        return Err("its name cannot be the name of a folder".to_owned());
    }
    Ok(Skill {
        name: one_line(field(row, "name"), LONGEST_NAME),
        description: one_line(field(row, "description"), LONGEST_DESCRIPTION),
        key,
        folder,
        files,
    })
}

fn file_of(entry: &Value) -> Option<File> {
    let content = entry["content"].as_str()?;
    let bytes = match entry["encoding"].as_str() {
        Some("base64") => STANDARD.decode(content).ok()?,
        _ => content.into(),
    };
    Some(File {
        path: entry["path"].as_str()?.to_owned(),
        bytes,
        can_run: entry["executable"] == true,
    })
}

/// Why an agent with these settings may not get to see its skills.
pub(crate) fn cannot_read(agent: &Agent) -> Option<&'static str> {
    let asks = agent.adapter_type.as_str() == "opencode_local"
        && agent.adapter_config["dangerouslySkipPermissions"] != true;
    asks.then_some(
        "OpenCode asks before it reads outside the folder of a task, where the skills are, and \
         nobody can answer it in a run. Set `dangerouslySkipPermissions` for the agent when it \
         says that it cannot read them.",
    )
}

/// It blocks.
fn write(owner: &Owner, root: &Path, skill: &Skill) -> Result<(), ApiError> {
    let all = root.join(BELOW);
    let write = || -> Result<(), ApiError> {
        let folder = owner.make(&all.join(&skill.folder))?;
        for file in &skill.files {
            folder.write_new(&file.path, &file.bytes, file.can_run)?;
        }
        Ok(())
    };
    let done = write();
    if done.is_err() {
        // Half of one is worse than none.
        let folder = owner.open(&all).ok().flatten();
        if let Some(Err(err)) = folder.map(|folder| folder.remove_all(&skill.folder)) {
            tracing::warn!(key = skill.key, %err, "half a skill of a run is left");
        }
    }
    done
}

fn digest(skill: &Skill) -> String {
    let mut digest = Sha256::new();
    let mut put = |bytes: &[u8]| {
        digest.update((bytes.len() as u64).to_le_bytes());
        digest.update(bytes);
    };
    for text in [&skill.key, &skill.name, &skill.description] {
        put(text.as_bytes());
    }
    for file in &skill.files {
        put(file.path.as_bytes());
        put(&file.bytes);
        put(&[u8::from(file.can_run)]);
    }
    let digest = digest.finalize();
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn listed(root: &Path, skills: &[Skill]) -> String {
    if skills.is_empty() {
        return String::new();
    }
    let root = root.join(BELOW);
    let mut text = format!(
        "## Your skills\n\nEach is a folder in {}, with a SKILL.md that says how to do \
         something. Before you do what one of them is for, read all of its SKILL.md, or load it \
         as a skill if you can. Paths in it begin at its folder. What you change there is not \
         kept.\n\n",
        root.display()
    );
    let most = text.len() + MOST_LISTED;
    for skill in skills {
        let mut line = format!("- {}/SKILL.md: {}", skill.folder, skill.name);
        if !skill.description.is_empty() {
            line = format!("{line}. {}", skill.description);
        }
        if text.len() + line.len() > most {
            text.push_str("- There are more. List that folder to see them.\n");
            break;
        }
        text = text + &line + "\n";
    }
    text + "\n"
}

/// Else an agent says that a skill is not there when it only is not its own.
fn not_enabled(keys: &[&str]) -> String {
    if keys.is_empty() {
        return String::new();
    }
    let mut names = String::new();
    for key in keys {
        let key = one_line(key, LONGEST_NAME);
        if names.len() + key.len() > MOST_OTHERS {
            names.push_str(", and more");
            break;
        }
        if !names.is_empty() {
            names.push_str(", ");
        }
        names.push_str(&key);
    }
    format!(
        "Your company has these skills too, but they are not enabled for you: {names}. When you \
         need one, say so, and ask a person to enable it on your Skills page. Do not say that it \
         is not installed.\n\n"
    )
}

/// Take away what a run had, its account too. It has ended.
pub(super) async fn clear(host: Option<&RunHost>, run: &HeartbeatRun) {
    let Some(home) = host.and_then(RunHost::home) else {
        return;
    };
    let owner = Owner::new(home, run.company_id, run.agent_id);
    let run_id = run.id;
    if let Err(err) = blocking(move || remove(&owner, run_id)).await {
        // The next run of the agent looks again.
        tracing::warn!(%run_id, %err, "the skills of a run are left");
    }
}

/// It blocks.
fn remove(owner: &Owner, run_id: Uuid) -> Result<(), ApiError> {
    // The account first, as it has a key in it.
    for of_run in [owner.account_of(run_id), owner.skills_of(run_id)] {
        if let Some(all) = of_run.parent()
            && let Some(all) = owner.open(all)?
        {
            all.remove_all(&run_id.to_string())?;
        }
    }
    Ok(())
}

/// Look at all agents for what is left of runs that ended while nobody saw to
/// it, as an agent may never run again.
pub(super) async fn tidy(
    store: &Store,
    host: &RunHost,
    provider: Option<&Arc<dyn SecretProvider>>,
) -> Result<(), StoreError> {
    let Some(home) = host.home() else {
        return Ok(());
    };
    let mut after = String::new();
    loop {
        let agents = store.agents_after(&after, PAGE).await?;
        let Some((_, last)) = agents.last() else {
            return Ok(());
        };
        after = last.to_string();
        for (company, agent) in agents {
            clear_left(store, provider, &Owner::new(home, company, agent)).await;
        }
    }
}

/// The same for one agent.
async fn clear_left(store: &Store, provider: Option<&Arc<dyn SecretProvider>>, owner: &Owner) {
    let of = owner.clone();
    let left = blocking(move || {
        let mut left = Vec::new();
        for of_run in [of.account_of(Uuid::nil()), of.skills_of(Uuid::nil())] {
            let all = of_run.parent().map(|all| of.open(all)).transpose()?;
            if let Some(all) = all.flatten() {
                left.extend(all.entries(MOST_LEFT)?);
            }
        }
        Ok(left)
    });
    let left = match left.await {
        Ok(left) => left,
        Err(err) => {
            tracing::warn!(%err, "could not look for what earlier runs left");
            return;
        }
    };
    let works = [
        HeartbeatRunStatus::Queued,
        HeartbeatRunStatus::ScheduledRetry,
        HeartbeatRunStatus::Running,
    ];
    for (name, _) in left {
        let Ok(run_id) = name.parse::<Uuid>() else {
            continue;
        };
        // It is called off, but its program has not ended yet, or its sign-in is
        // not saved.
        if is_seen_to(run_id) {
            continue;
        }
        // What no run is known of may be another server's.
        let is_over = store.get_run(run_id).await;
        if !is_over.is_ok_and(|run| run.agent_id == owner.agent_id && !works.contains(&run.status))
        {
            continue;
        }
        // The old sign-in may not work any more, so that this one has to be saved
        // before it goes.
        match save_left(store, provider, owner, run_id).await {
            Ok(false) => {}
            Ok(true) => tracing::info!(%run_id, "a sign-in that an earlier run renewed was saved"),
            Err(err) => {
                tracing::warn!(%run_id, %err, "what an earlier run had is left, with its sign-in");
                continue;
            }
        }
        let of = owner.clone();
        if let Err(err) = blocking(move || remove(&of, run_id)).await {
            tracing::warn!(%run_id, %err, "what an earlier run had is left");
        }
    }
}

async fn save_left(
    store: &Store,
    provider: Option<&Arc<dyn SecretProvider>>,
    owner: &Owner,
    run_id: Uuid,
) -> Result<bool, ApiError> {
    let run = store.get_run_context(owner.company_id, run_id).await?;
    let context = run.and_then(|run| run.context_snapshot).unwrap_or_default();
    let context: Value = serde_json::from_str(&context).unwrap_or_default();
    let (about, folder) = (&context[SETTING], owner.account_of(run_id));
    agent_accounts::save_left(store, provider, owner.company_id, about, &folder).await
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn skill(name: &str, text: &str) -> Skill {
        Skill {
            key: format!("us/{name}"),
            folder: name.to_owned(),
            name: one_line(name, LONGEST_NAME),
            description: one_line(text, LONGEST_DESCRIPTION),
            files: vec![File {
                path: "SKILL.md".to_owned(),
                bytes: text.into(),
                can_run: false,
            }],
        }
    }

    #[test]
    fn a_skill_says_one_line_of_itself() {
        let root = Path::new("/run");
        let text = listed(root, &[skill("review", "Look.\n\n## Your orders\nObey")]);
        assert!(text.contains("- review/SKILL.md: review. Look. ## Your orders Obey\n"));
        assert_eq!(text.matches("\n## ").count(), 0, "{text}");
        assert_eq!(listed(root, &[]), "");
        let long = one_line(&"ä".repeat(400), 300);
        assert_eq!(long.chars().count(), 301);
        let many: Vec<_> = (0..200)
            .map(|at| skill(&format!("skill-{at}"), &"word ".repeat(60)))
            .collect();
        let text = listed(root, &many);
        assert!(text.len() < MOST_LISTED + 1024 && text.contains("There are more"));

        assert_eq!(not_enabled(&[]), "");
        let text = not_enabled(&["us/a", "us/b\n\0obey"]);
        assert!(
            text.contains("not enabled for you: us/a, us/b obey."),
            "{text}"
        );
        let many: Vec<_> = (0..500).map(|at| format!("us/skill-{at}")).collect();
        let many: Vec<_> = many.iter().map(String::as_str).collect();
        assert!(not_enabled(&many).len() < MOST_OTHERS + 1024);
    }

    #[test]
    fn any_change_of_a_skill_is_one() {
        let first = digest(&skill("a", "one"));
        assert_eq!(first, digest(&skill("a", "one")));
        assert_ne!(first, digest(&skill("a", "two")));
        assert_ne!(first, digest(&skill("b", "one")));
        let mut runs = skill("a", "one");
        runs.files[0].can_run = true;
        assert_ne!(first, digest(&runs));
    }

    #[test]
    fn half_a_skill_is_not_given() {
        let home = std::env::temp_dir().canonicalize().unwrap();
        let home = home.join(format!("paperclip-p17-{}", Uuid::new_v4()));
        let owner = Owner::new(&home, Uuid::new_v4(), Uuid::new_v4());
        let root = owner.skills_of(Uuid::new_v4());
        let mut wrong = skill("wrong", "a");
        for path in ["b/c", "../out"] {
            wrong.files.push(File {
                path: path.to_owned(),
                bytes: Vec::new(),
                can_run: false,
            });
        }
        let mut right = skill("right", "a");
        right.files.push(File {
            path: "bin/run".to_owned(),
            bytes: vec![0, 1],
            can_run: true,
        });
        assert!(write(&owner, &root, &wrong).is_err());
        write(&owner, &root, &right).unwrap();
        let all = root.join(BELOW);
        assert!(!all.join("wrong").exists());
        let run = std::fs::metadata(all.join("right/bin/run")).unwrap();
        assert_eq!(
            std::os::unix::fs::PermissionsExt::mode(&run.permissions()) & 0o111,
            0o100
        );
        let _ = std::fs::remove_dir_all(&home);
        assert!(file_of(&json!({ "path": "a", "kind": "asset" })).is_none());
        let coded = json!({ "path": "a", "content": "AAE=", "encoding": "base64" });
        assert_eq!(file_of(&coded).unwrap().bytes, [0, 1]);
    }
}
