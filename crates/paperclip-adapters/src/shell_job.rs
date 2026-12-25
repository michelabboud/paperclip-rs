//! One shell command, or one program, run to its end, with a time limit and
//! capped output.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::Command;
use tokio_util::sync::CancellationToken;

use crate::{LocalChild, PIPE_DRAIN_TIMEOUT, drain_reader, terminate_group};

/// The end of each stream that is kept.
const MAX_OUTPUT: usize = 256 * 1024;
/// How long a command that is stopped may take to clean up.
const STOP_GRACE: Duration = Duration::from_secs(5);

#[derive(Debug, Clone)]
pub struct ShellJob {
    pub command: String,
    pub cwd: PathBuf,
    /// All it gets to see; nothing of the server's own is added.
    pub env: BTreeMap<String, String>,
    pub timeout: Duration,
    /// Cancelled when the server stops.
    pub stop: CancellationToken,
}

/// A program with its arguments, which no shell reads.
#[derive(Debug, Clone)]
pub struct ProgramJob {
    pub program: String,
    pub args: Vec<String>,
    pub cwd: PathBuf,
    /// All it gets to see; nothing of the server's own is added.
    pub env: BTreeMap<String, String>,
    pub timeout: Duration,
    /// Cancelled when the server stops.
    pub stop: CancellationToken,
}

/// The last part of what a command wrote.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ShellOutput {
    pub text: String,
    /// All it wrote, kept or not.
    pub bytes: u64,
    pub truncated: bool,
}

#[derive(Debug, Clone)]
pub struct ShellOutcome {
    /// `None` when a signal ended it.
    pub exit_code: Option<i32>,
    pub timed_out: bool,
    /// The server stopped it before it ended.
    pub stopped: bool,
    pub stdout: ShellOutput,
    pub stderr: ShellOutput,
}

#[derive(Debug, Default)]
struct Tail {
    kept: Vec<u8>,
    bytes: u64,
}

impl Tail {
    fn push(&mut self, chunk: &[u8]) {
        self.bytes += chunk.len() as u64;
        self.kept.extend_from_slice(chunk);
        // Not on every chunk, as it moves all that is kept.
        if self.kept.len() > 2 * MAX_OUTPUT {
            self.trim();
        }
    }

    fn trim(&mut self) {
        let mut cut = self.kept.len().saturating_sub(MAX_OUTPUT);
        if cut > 0 {
            // Not in the middle of a character.
            let inside = |byte: &u8| byte & 0b1100_0000 == 0b1000_0000;
            cut += self.kept[cut..]
                .iter()
                .take(3)
                .take_while(|byte| inside(byte))
                .count();
        }
        self.kept.drain(..cut);
    }

    fn finish(&mut self) -> ShellOutput {
        self.trim();
        ShellOutput {
            text: String::from_utf8_lossy(&self.kept).into_owned(),
            bytes: self.bytes,
            truncated: self.bytes > self.kept.len() as u64,
        }
    }
}

fn read_into(
    mut stream: impl AsyncRead + Unpin + Send + 'static,
    tail: Arc<Mutex<Tail>>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut buffer = [0u8; 8192];
        while let Ok(read @ 1..) = stream.read(&mut buffer).await {
            let mut tail = tail.lock().unwrap_or_else(|err| err.into_inner());
            tail.push(&buffer[..read]);
        }
    })
}

/// The shell of the person who runs the server, when it is there.
pub(crate) fn shell() -> PathBuf {
    let own = std::env::var_os("SHELL").map(PathBuf::from);
    own.filter(|shell| shell.is_absolute() && shell.is_file())
        .unwrap_or_else(|| PathBuf::from("/bin/sh"))
}

/// Run a command until it ends or its time is up. Dropped before that, it
/// is killed with everything it started.
pub async fn run_shell_job(job: ShellJob) -> std::io::Result<ShellOutcome> {
    let mut command = Command::new(shell());
    command.arg("-c").arg(&job.command);
    command.current_dir(&job.cwd).env_clear().envs(&job.env);
    run(command, job.timeout, job.stop).await
}

/// As [`run_shell_job`]. An error says that it could not be started.
pub async fn run_program_job(job: ProgramJob) -> std::io::Result<ShellOutcome> {
    let mut command = Command::new(&job.program);
    command.args(&job.args);
    command.current_dir(&job.cwd).env_clear().envs(&job.env);
    run(command, job.timeout, job.stop).await
}

async fn run(
    mut command: Command,
    timeout: Duration,
    stop: CancellationToken,
) -> std::io::Result<ShellOutcome> {
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let mut child = LocalChild::spawn(command)?;
    let (stdout, stderr) = (Arc::default(), Arc::default());
    let mut readers = Vec::new();
    if let Some(stream) = child.take_stdout() {
        readers.push(read_into(stream, Arc::clone(&stdout)));
    }
    if let Some(stream) = child.take_stderr() {
        readers.push(read_into(stream, Arc::clone(&stderr)));
    }
    let (mut timed_out, mut stopped) = (false, false);
    let status = tokio::select! {
        status = child.wait() => status,
        () = tokio::time::sleep(timeout) => {
            timed_out = true;
            terminate_group(&mut child, STOP_GRACE).await
        }
        () = stop.cancelled() => {
            stopped = true;
            terminate_group(&mut child, STOP_GRACE).await
        }
    };
    // Something it left in the background may hold the pipes open.
    let deadline = tokio::time::Instant::now() + PIPE_DRAIN_TIMEOUT;
    for reader in readers {
        drain_reader(reader, deadline).await;
    }
    let exit_code = match status {
        Ok(status) => status.code(),
        Err(_) if timed_out || stopped => None,
        Err(err) => return Err(err),
    };
    let output = |tail: &Mutex<Tail>| {
        let mut tail = tail.lock().unwrap_or_else(|err| err.into_inner());
        tail.finish()
    };
    Ok(ShellOutcome {
        exit_code: exit_code.filter(|_| !timed_out && !stopped),
        timed_out,
        stopped,
        stdout: output(&stdout),
        stderr: output(&stderr),
    })
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    async fn run(command: &str, timeout: Duration) -> ShellOutcome {
        run_until(command, timeout, CancellationToken::new()).await
    }

    async fn run_until(command: &str, timeout: Duration, stop: CancellationToken) -> ShellOutcome {
        let env = [("PATH", "/usr/bin:/bin"), ("GIVEN", "yes")];
        run_shell_job(ShellJob {
            command: command.to_owned(),
            cwd: std::env::temp_dir(),
            env: env
                .map(|(key, value)| (key.to_owned(), value.to_owned()))
                .into(),
            timeout,
            stop,
        })
        .await
        .unwrap()
    }

    const LONG: Duration = Duration::from_secs(30);

    #[tokio::test]
    async fn no_shell_reads_the_words_for_a_program() {
        let job = |program: &str| ProgramJob {
            program: program.to_owned(),
            args: ["%s", "$PATH; echo no"].map(str::to_owned).into(),
            cwd: std::env::temp_dir(),
            env: [("PATH".to_owned(), "/usr/bin:/bin".to_owned())].into(),
            timeout: LONG,
            stop: CancellationToken::new(),
        };
        let done = run_program_job(job("printf")).await.unwrap();
        assert_eq!(done.exit_code, Some(0));
        assert_eq!(done.stdout.text, "$PATH; echo no");
        assert!(run_program_job(job("not-there-at-all")).await.is_err());
    }

    #[tokio::test]
    async fn a_command_tells_its_output_and_how_it_ended() {
        let done = run("echo out; echo err >&2; exit 3", LONG).await;
        assert_eq!(done.exit_code, Some(3));
        assert!(!done.timed_out);
        assert_eq!(done.stdout.text, "out\n");
        assert_eq!(done.stderr.text, "err\n");
        assert_eq!(done.stdout.bytes, 4);
        assert!(!done.stdout.truncated);
    }

    /// `CARGO` is set for every test, so it stands for the server's own.
    #[tokio::test]
    async fn a_command_sees_only_what_it_is_given() {
        assert!(std::env::vars().any(|(key, _)| key.starts_with("CARGO")));
        let done = run("env", LONG).await;
        assert!(done.stdout.text.contains("GIVEN=yes"));
        assert!(!done.stdout.text.contains("CARGO"));
    }

    #[tokio::test]
    async fn the_end_of_a_long_output_is_kept() {
        let done = run("head -c 900000 /dev/zero | tr '\\0' 'a'; printf 'é.'", LONG).await;
        assert_eq!(done.stdout.bytes, 900_003);
        assert!(done.stdout.truncated);
        assert!(done.stdout.text.len() <= MAX_OUTPUT);
        assert!(done.stdout.text.ends_with("aé."));
    }

    #[test]
    fn a_cut_does_not_split_a_character() {
        let mut tail = Tail::default();
        tail.push("é".repeat(MAX_OUTPUT).as_bytes());
        tail.push(b"x");
        let kept = tail.finish();
        assert!(!kept.text.contains(char::REPLACEMENT_CHARACTER));
        assert!(kept.text.ends_with("éx"));
    }

    #[tokio::test]
    async fn a_command_ends_with_the_server() {
        let stop = CancellationToken::new();
        let ready = std::env::temp_dir().join(format!("shell-job-{}", uuid::Uuid::new_v4()));
        let (later, seen) = (stop.clone(), ready.clone());
        tokio::spawn(async move {
            while !seen.exists() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            later.cancel();
        });
        let command = format!(
            "trap 'echo bye; exit 0' TERM; touch '{}'; sleep 60 & wait",
            ready.display()
        );
        let done = run_until(&command, LONG, stop).await;
        assert!(done.stopped && !done.timed_out);
        assert_eq!(done.exit_code, None);
        assert_eq!(done.stdout.text, "bye\n");
    }

    #[tokio::test]
    async fn a_command_out_of_time_is_stopped_with_its_helpers() {
        let started = std::time::Instant::now();
        let done = run("sleep 60 & echo $!; wait", Duration::from_secs(3)).await;
        assert!(done.timed_out);
        assert_eq!(done.exit_code, None);
        assert!(started.elapsed() < Duration::from_secs(20));
        #[cfg(target_os = "linux")]
        {
            let helper: u32 = done.stdout.text.trim().parse().unwrap();
            let stat = std::fs::read_to_string(format!("/proc/{helper}/stat"));
            let alive = stat.is_ok_and(|stat| {
                let state = stat.rsplit_once(')').map(|(_, rest)| rest.trim_start());
                state.is_some_and(|state| !state.starts_with(['Z', 'X']))
            });
            assert!(!alive);
        }
    }
}
