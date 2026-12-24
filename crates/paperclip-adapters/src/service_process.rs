//! Programs that keep running after the server that started them stopped,
//! and proof that one found later is the same (W2-40 S3a).

use std::collections::{BTreeMap, HashSet};
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::shell_job::shell;

/// Set for a service and so for all it starts. Its value differs for every
/// start.
const MARK: &str = "PAPERCLIP_SERVICE_RUN";
/// A log longer than this is put aside when the service starts again.
const LOG_LIMIT: u64 = 10 * 1024 * 1024;
/// How long a service may take to clean up.
const STOP_GRACE: Duration = Duration::from_secs(10);
/// How long the host may take to end what was killed.
const KILL_GRACE: Duration = Duration::from_secs(5);
const STOP_POLL: Duration = Duration::from_millis(100);

/// Which process it is, on which boot of the host.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ServiceIdentity {
    /// Also the id of its process group.
    pub pid: i32,
    /// Clock ticks from the boot to its start.
    pub started: u64,
    pub boot: String,
    pub mark: Uuid,
}

#[derive(Debug, Clone)]
pub struct ServiceStart {
    pub command: String,
    pub cwd: PathBuf,
    /// All it gets to see but its mark.
    pub env: BTreeMap<String, String>,
    pub log: PathBuf,
}

/// A service this process has started.
#[derive(Debug)]
pub struct StartedService {
    pub identity: ServiceIdentity,
    /// Where in the log its output begins.
    pub log_from: u64,
    /// To be waited for. Dropped, the service runs on.
    pub child: tokio::process::Child,
}

/// One process of the host.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Seen {
    pid: i32,
    group: i32,
    started: u64,
    ended: bool,
}

/// `pid (name) state parent group ...`; the name may hold anything.
fn parse_stat(stat: &str) -> Option<Seen> {
    let (pid, _) = stat.split_once(' ')?;
    let (_, rest) = stat.rsplit_once(')')?;
    let fields: Vec<&str> = rest.split_whitespace().collect();
    Some(Seen {
        pid: pid.parse().ok()?,
        ended: matches!(*fields.first()?, "Z" | "X" | "x"),
        group: fields.get(2)?.parse().ok()?,
        started: fields.get(19)?.parse().ok()?,
    })
}

fn seen(pid: i32) -> Option<Seen> {
    parse_stat(&std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?)
}

fn boot() -> io::Result<String> {
    let boot = std::fs::read_to_string("/proc/sys/kernel/random/boot_id")?;
    Ok(boot.trim().to_owned())
}

/// The live processes of a group.
fn members(group: i32) -> io::Result<Vec<Seen>> {
    let mut found = Vec::new();
    for entry in std::fs::read_dir("/proc")? {
        let name = entry?.file_name();
        let pid = name.to_str().and_then(|name| name.parse().ok());
        // One that ends meanwhile is not there.
        if let Some(process) = pid.and_then(seen)
            && process.group == group
            && !process.ended
        {
            found.push(process);
        }
    }
    Ok(found)
}

impl ServiceIdentity {
    /// The live processes of the service, when the group is still its own.
    /// `known` were found to be before: no other group gets the same id
    /// while one of them is there.
    fn own_members(&self, known: &HashSet<(i32, u64)>) -> io::Result<Vec<Seen>> {
        // Ids 0 and below mean other things than one group.
        if self.pid <= 1 || boot()? != self.boot {
            return Ok(Vec::new());
        }
        let found = members(self.pid)?;
        let mark = format!("{MARK}={}", self.mark);
        let own = found.iter().any(|process| {
            let leader = (process.pid, process.started) == (self.pid, self.started);
            leader || known.contains(&(process.pid, process.started)) || {
                let env = std::fs::read(format!("/proc/{}/environ", process.pid));
                env.is_ok_and(|env| {
                    env.split(|byte| *byte == 0)
                        .any(|part| part == mark.as_bytes())
                })
            }
        });
        Ok(if own { found } else { Vec::new() })
    }

    /// Whether anything of the service still runs.
    pub fn is_alive(&self) -> io::Result<bool> {
        Ok(!self.own_members(&HashSet::new())?.is_empty())
    }

    /// Whether this process is one of the service.
    pub fn has_member(&self, pid: i32) -> io::Result<bool> {
        let own = self.own_members(&HashSet::new())?;
        Ok(own.iter().any(|process| process.pid == pid))
    }

    /// End the service and what it started. An error when it is still there
    /// after that; one that is gone already is fine.
    pub async fn stop(&self) -> io::Result<()> {
        self.stop_within(STOP_GRACE).await
    }

    #[cfg(unix)]
    async fn stop_within(&self, grace: Duration) -> io::Result<()> {
        use nix::sys::signal::{Signal, killpg};
        let mut known = HashSet::new();
        for (signal, grace) in [(Signal::SIGTERM, grace), (Signal::SIGKILL, KILL_GRACE)] {
            let until = tokio::time::Instant::now() + grace;
            let mut sent = false;
            loop {
                let own = self.own_members(&known)?;
                if own.is_empty() {
                    return Ok(());
                }
                known.extend(own.iter().map(|process| (process.pid, process.started)));
                if !sent {
                    match killpg(nix::unistd::Pid::from_raw(self.pid), signal) {
                        Ok(()) | Err(nix::errno::Errno::ESRCH) => sent = true,
                        Err(err) => return Err(err.into()),
                    }
                }
                if tokio::time::Instant::now() >= until {
                    break;
                }
                tokio::time::sleep(STOP_POLL).await;
            }
        }
        Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "the service did not end when it was killed",
        ))
    }

    #[cfg(not(unix))]
    async fn stop_within(&self, _grace: Duration) -> io::Result<()> {
        Err(unsupported())
    }
}

fn unsupported() -> io::Error {
    io::Error::new(
        io::ErrorKind::Unsupported,
        "services can only be run on Linux",
    )
}

/// The log to add to, and how long it is.
fn open_log(path: &Path) -> io::Result<(std::fs::File, u64)> {
    if std::fs::metadata(path).is_ok_and(|log| log.len() > LOG_LIMIT) {
        let mut aside = path.as_os_str().to_owned();
        aside.push(".1");
        std::fs::rename(path, aside)?;
    }
    let mut options = std::fs::OpenOptions::new();
    options.append(true).create(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let log = options.open(path)?;
    let length = log.metadata()?.len();
    Ok((log, length))
}

/// Start a program in a process group of its own. It has started, which
/// does not say that it is ready.
pub fn start_service(start: &ServiceStart) -> io::Result<StartedService> {
    if !cfg!(target_os = "linux") {
        return Err(unsupported());
    }
    let boot = boot()?;
    let mark = Uuid::new_v4();
    let (log, log_from) = open_log(&start.log)?;
    let mut command = tokio::process::Command::new(shell());
    command
        .arg("-c")
        .arg(&start.command)
        .current_dir(&start.cwd)
        .env_clear()
        .envs(&start.env)
        .env(MARK, mark.to_string())
        .stdin(std::process::Stdio::null())
        .stdout(log.try_clone()?)
        .stderr(log);
    #[cfg(unix)]
    command.process_group(0);
    let child = command.spawn()?;
    // Not waited for yet, so its id is its own even when it has ended.
    let process = child
        .id()
        .and_then(|pid| i32::try_from(pid).ok())
        .and_then(seen)
        .ok_or_else(|| io::Error::other("the service that was started cannot be found"))?;
    Ok(StartedService {
        identity: ServiceIdentity {
            pid: process.pid,
            started: process.started,
            boot,
            mark,
        },
        log_from,
        child,
    })
}

/// The last `limit` bytes of a log, from `from` on.
pub fn log_tail(path: &Path, from: u64, limit: u64) -> io::Result<String> {
    let mut log = std::fs::File::open(path)?;
    let end = log.metadata()?.len();
    log.seek(SeekFrom::Start(
        from.max(end.saturating_sub(limit)).min(end),
    ))?;
    let mut found = Vec::new();
    log.take(limit).read_to_end(&mut found)?;
    Ok(String::from_utf8_lossy(&found).into_owned())
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    struct Home(PathBuf);

    impl Home {
        fn new() -> Self {
            let home = std::env::temp_dir().join(format!("service-{}", Uuid::new_v4()));
            std::fs::create_dir(&home).unwrap();
            Self(home)
        }

        fn start(&self, command: &str) -> StartedService {
            start_service(&ServiceStart {
                command: command.to_owned(),
                cwd: self.0.clone(),
                env: [("PATH".to_owned(), "/usr/bin:/bin".to_owned())].into(),
                log: self.0.join("log"),
            })
            .unwrap()
        }

        async fn says(&self, text: &str) {
            for _ in 0..200 {
                if log_tail(&self.0.join("log"), 0, 1 << 20).is_ok_and(|log| log.contains(text)) {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            panic!("the service did not say {text}");
        }
    }

    impl Drop for Home {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn a_name_does_not_confuse_what_is_read_of_a_process() {
        let after = "S 1 77 77 0 -1 0 0 0 0 0 0 0 0 0 20 0 1 0 4242 0";
        let found = parse_stat(&format!("42 (a) Z 9 (b) {after}")).unwrap();
        let expected = Seen {
            pid: 42,
            group: 77,
            started: 4242,
            ended: false,
        };
        assert_eq!(found, expected);
        assert_eq!(parse_stat("42 (a) S 1"), None);
    }

    #[tokio::test]
    async fn a_service_runs_on_and_is_stopped_with_its_helpers() {
        let home = Home::new();
        let started = home.start("echo \"$CARGO.\"; sleep 300 & echo ready; wait");
        home.says("ready").await;
        assert!(
            log_tail(&home.0.join("log"), 0, 100)
                .unwrap()
                .starts_with(".\n")
        );
        let identity = started.identity.clone();
        // Nobody holds on to it any more, as after a restart.
        drop(started);
        let saved = serde_json::to_string(&identity).unwrap();
        let found: ServiceIdentity = serde_json::from_str(&saved).unwrap();
        assert!(found.is_alive().unwrap());
        found.stop().await.unwrap();
        assert!(!found.is_alive().unwrap());
        assert!(members(identity.pid).unwrap().is_empty());
        // Again is fine.
        found.stop().await.unwrap();
    }

    #[tokio::test]
    async fn another_process_under_the_same_id_is_left_alone() {
        let home = Home::new();
        let mut started = home.start("echo ready; exec sleep 300");
        home.says("ready").await;
        let own = started.identity.clone();
        let mark = Uuid::new_v4();
        let earlier = ServiceIdentity {
            started: own.started - 1,
            mark,
            ..own.clone()
        };
        let rebooted = ServiceIdentity {
            boot: "another".to_owned(),
            ..own.clone()
        };
        for other in [
            earlier,
            rebooted,
            ServiceIdentity {
                pid: 0,
                ..own.clone()
            },
            ServiceIdentity {
                pid: -1,
                ..own.clone()
            },
            ServiceIdentity {
                pid: 1,
                ..own.clone()
            },
        ] {
            assert!(!other.is_alive().unwrap(), "{other:?}");
            other.stop().await.unwrap();
        }
        assert!(started.child.try_wait().unwrap().is_none());
        assert!(own.has_member(own.pid).unwrap());
        assert!(!own.has_member(1).unwrap());
        own.stop().await.unwrap();
    }

    /// The shell is gone, what it started is not.
    #[tokio::test]
    async fn what_a_service_leaves_behind_is_still_its_own() {
        let home = Home::new();
        let mut started = home.start("sleep 300 & echo ready");
        home.says("ready").await;
        started.child.wait().await.unwrap();
        let own = started.identity;
        assert!(own.is_alive().unwrap());
        let unmarked = ServiceIdentity {
            mark: Uuid::new_v4(),
            ..own.clone()
        };
        assert!(!unmarked.is_alive().unwrap());
        own.stop().await.unwrap();
        assert!(members(own.pid).unwrap().is_empty());
    }

    #[tokio::test]
    async fn one_that_does_not_listen_is_killed() {
        let home = Home::new();
        let started = home.start("trap '' TERM; echo ready; while :; do sleep 1; done");
        home.says("ready").await;
        let own = started.identity.clone();
        own.stop_within(Duration::from_millis(300)).await.unwrap();
        assert!(!own.is_alive().unwrap());
    }

    #[tokio::test]
    async fn a_long_log_is_put_aside() {
        use std::os::unix::fs::PermissionsExt;
        let home = Home::new();
        let log = home.0.join("log");
        let mut first = home.start("echo one");
        first.child.wait().await.unwrap();
        let mode = std::fs::metadata(&log).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        let mut second = home.start("echo two");
        second.child.wait().await.unwrap();
        assert_eq!(second.log_from, 4);
        assert_eq!(log_tail(&log, second.log_from, 100).unwrap(), "two\n");
        assert_eq!(log_tail(&log, 0, 4).unwrap(), "two\n");
        let file = std::fs::OpenOptions::new().write(true).open(&log).unwrap();
        file.set_len(LOG_LIMIT + 1).unwrap();
        let mut third = home.start("echo three");
        third.child.wait().await.unwrap();
        assert_eq!(third.log_from, 0);
        assert_eq!(std::fs::read_to_string(&log).unwrap(), "three\n");
        assert!(home.0.join("log.1").exists());
    }
}
