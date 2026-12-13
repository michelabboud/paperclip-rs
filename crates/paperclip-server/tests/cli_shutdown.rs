//! Real CLI and server shutdown, with durable state in an isolated SQLite file.
#![cfg(target_os = "linux")]

use std::net::TcpListener;
use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;

use nix::sys::signal::{Signal, killpg};
use nix::unistd::Pid;
use paperclip_db::{NewIssue, Store};
use paperclip_domain::{AdapterType, AgentRole, HeartbeatRunStatus, IssuePriority, IssueStatus};
use paperclip_server::services::heartbeat;
use serde_json::json;
use tokio::process::{Child, Command};
use uuid::Uuid;

const LIMIT: Duration = Duration::from_secs(20);
const POLL: Duration = Duration::from_millis(25);

struct TempHome(PathBuf);

impl Drop for TempHome {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct CliGroup {
    child: Child,
    pgid: Pid,
}

impl Drop for CliGroup {
    fn drop(&mut self) {
        if matches!(self.child.try_wait(), Ok(None)) {
            let _ = killpg(self.pgid, Signal::SIGKILL);
        }
    }
}

struct AgentGroup(Pid);

impl AgentGroup {
    fn alive(&self) -> bool {
        std::fs::read_dir("/proc").unwrap().flatten().any(|entry| {
            let Ok(stat) = std::fs::read_to_string(entry.path().join("stat")) else {
                return false;
            };
            let Some((_, fields)) = stat.rsplit_once(')') else {
                return false;
            };
            let mut fields = fields.split_whitespace();
            let state = fields.next();
            let group = fields.nth(1).and_then(|group| group.parse::<i32>().ok());
            group == Some(self.0.as_raw()) && !matches!(state, Some("Z" | "X"))
        })
    }
}

impl Drop for AgentGroup {
    fn drop(&mut self) {
        if self.alive() {
            let _ = killpg(self.0, Signal::SIGKILL);
        }
    }
}

#[tokio::test]
#[ignore = "requires a built paperclipai sibling and a loopback listener"]
async fn one_terminal_sigint_drains_the_real_cli_and_server() {
    let server = PathBuf::from(env!("CARGO_BIN_EXE_paperclip-server"));
    let cli = server.with_file_name("paperclipai");
    assert!(
        cli.is_file(),
        "build the CLI first with cargo build -p paperclip-cli"
    );

    let home =
        TempHome(std::env::temp_dir().join(format!("paperclip-cli-shutdown-{}", Uuid::new_v4())));
    std::fs::create_dir(&home.0).unwrap();
    let database_url = format!("sqlite://{}?mode=rwc", home.0.join("shutdown.db").display());
    let marker = home.0.join("agent.pid");
    let stopped = home.0.join("agent.stopped");
    let store = Store::connect(&database_url).await.unwrap();
    let company = store
        .create_company("Shutdown fixture", "STOP")
        .await
        .unwrap();
    let agent = store
        .create_agent(
            company.id,
            "Slow worker",
            AgentRole::Engineer,
            &AdapterType::new("process").unwrap(),
            &json!({
                "command": "/bin/sh",
                "graceSec": 5,
                "args": [
                    "-c",
                    r#"trap 'sleep 2; printf done > "$2"; exit 0' TERM
                       echo "$$" > "$1"
                       i=0
                       while [ "$i" -lt 160 ]; do sleep 0.25; i=$((i + 1)); done"#,
                    "fixture",
                    marker,
                    stopped,
                ],
            }),
            None,
            false,
        )
        .await
        .unwrap();
    let issue = store
        .create_issue(
            company.id,
            NewIssue {
                project_id: None,
                goal_id: None,
                parent_id: None,
                title: "Drain before releasing checkout".to_owned(),
                description: None,
                priority: IssuePriority::Medium,
                assignee_agent_id: Some(agent.id),
                assignee_user_id: None,
                blocked_by_issue_ids: vec![],
            },
        )
        .await
        .unwrap();
    store
        .set_issue_status(issue.id, IssueStatus::Todo, None)
        .await
        .unwrap();
    let run = heartbeat::wake(
        &store,
        company.id,
        agent.id,
        Some(issue.id),
        "assignment",
        &json!({}),
        None,
        None,
        None,
    )
    .await
    .unwrap();

    let port = TcpListener::bind(("127.0.0.1", 0))
        .expect("reserve a loopback test port")
        .local_addr()
        .unwrap()
        .port();
    let log_path = home.0.join("cli.log");
    let log = std::fs::File::create(&log_path).unwrap();
    let child = Command::new(cli)
        .args(["run", "--force", "--port", &port.to_string()])
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", &home.0)
        .env("PAPERCLIP_HOME", &home.0)
        .env("PAPERCLIP_SERVER_BIN", server)
        .env("DATABASE_URL", &database_url)
        .current_dir(&home.0)
        .process_group(0)
        .stdin(Stdio::null())
        .stdout(log.try_clone().unwrap())
        .stderr(log)
        .kill_on_drop(true)
        .spawn()
        .expect("start CLI in a fresh foreground process group");
    let pgid = Pid::from_raw(i32::try_from(child.id().unwrap()).unwrap());
    let mut cli = CliGroup { child, pgid };
    let agent = tokio::time::timeout(LIMIT, async {
        loop {
            if let Some(exit) = cli.child.try_wait().unwrap() {
                panic!(
                    "CLI exited before the agent started with {exit}\n{}",
                    std::fs::read_to_string(&log_path).unwrap()
                );
            }
            if let Ok(pid) = std::fs::read_to_string(&marker)
                && let Ok(pid) = pid.trim().parse::<i32>()
            {
                break AgentGroup(Pid::from_raw(pid));
            }
            tokio::time::sleep(POLL).await;
        }
    })
    .await
    .expect("agent did not start");
    tokio::time::timeout(LIMIT, async {
        while !store
            .list_run_events(run.id)
            .await
            .unwrap()
            .iter()
            .any(|event| event["eventType"] == "spawn")
        {
            tokio::time::sleep(POLL).await;
        }
    })
    .await
    .expect("agent launch was not recorded");
    assert!(agent.alive());
    assert_eq!(
        store.get_run(run.id).await.unwrap().status,
        HeartbeatRunStatus::Running
    );
    assert_eq!(
        store.get_issue(issue.id).await.unwrap().checkout_run_id,
        Some(run.id)
    );

    killpg(cli.pgid, Signal::SIGINT).unwrap();
    let exit = tokio::time::timeout(LIMIT, cli.child.wait())
        .await
        .expect("CLI did not finish shutdown")
        .unwrap();
    assert_eq!(
        exit.code(),
        Some(0),
        "{}",
        std::fs::read_to_string(log_path).unwrap()
    );
    let run = store.get_run(run.id).await.unwrap();
    assert_eq!(run.status, HeartbeatRunStatus::Cancelled);
    assert_eq!(run.error.as_deref(), Some("interrupted by server shutdown"));
    assert!(!store.get_issue(issue.id).await.unwrap().is_locked());
    assert!(stopped.is_file(), "agent did not finish handling TERM");
    assert!(!agent.alive(), "agent survived a clean stop");
    store.pool().close().await;
}
