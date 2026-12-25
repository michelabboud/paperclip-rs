//! A program that only talks to somebody at a terminal, and what is on it.

use std::collections::BTreeMap;
use std::io;
use std::os::fd::OwnedFd;
use std::path::PathBuf;
use std::process::{ExitStatus, Stdio};
use std::time::Duration;

use nix::fcntl::{FcntlArg, OFlag, fcntl};
use nix::libc;
use nix::pty::{PtyMaster, grantpt, posix_openpt, unlockpt};
use nix::sys::stat::Mode;
use tokio::io::Interest;
use tokio::io::unix::AsyncFd;
use tokio::process::Command;

use crate::{LocalChild, terminate_group};

/// What programs take a terminal for that does not say how large it is.
const ROWS: u16 = 24;
const COLUMNS: u16 = 80;

/// A program with its arguments, which no shell reads.
#[derive(Debug, Clone)]
pub struct TerminalJob {
    pub program: PathBuf,
    pub args: Vec<String>,
    pub cwd: PathBuf,
    /// All it gets to see; nothing of the server's own is added.
    pub env: BTreeMap<String, String>,
}

/// A program at work. Dropped, it is killed with everything it started.
pub struct Terminal {
    child: LocalChild,
    side: AsyncFd<OwnedFd>,
}

#[cfg(target_os = "linux")]
fn name_of(side: &PtyMaster) -> io::Result<String> {
    Ok(nix::pty::ptsname_r(side)?)
}

#[cfg(not(target_os = "linux"))]
fn name_of(side: &PtyMaster) -> io::Result<String> {
    static ONE_AT_A_TIME: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _turn = ONE_AT_A_TIME.lock().unwrap_or_else(|err| err.into_inner());
    // SAFETY: nothing else here asks for a name, which is in a shared place.
    Ok(unsafe { nix::pty::ptsname(side) }?)
}

/// Our side of a new terminal, and that of the program.
fn open() -> io::Result<(OwnedFd, OwnedFd)> {
    // Other programs that start meanwhile get neither.
    let kind = OFlag::O_RDWR | OFlag::O_NOCTTY | OFlag::O_CLOEXEC;
    let ours = posix_openpt(kind)?;
    grantpt(&ours)?;
    unlockpt(&ours)?;
    let theirs = nix::fcntl::open(name_of(&ours)?.as_str(), kind, Mode::empty())?;
    let ours = OwnedFd::from(ours);
    let size = libc::winsize {
        ws_row: ROWS,
        ws_col: COLUMNS,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    // SAFETY: the descriptor is open, and the size is only read.
    let sized = unsafe {
        use std::os::fd::AsRawFd;
        libc::ioctl(ours.as_raw_fd(), libc::TIOCSWINSZ as _, &raw const size)
    };
    if sized == -1 {
        return Err(io::Error::last_os_error());
    }
    fcntl(&ours, FcntlArg::F_SETFL(OFlag::O_NONBLOCK))?;
    Ok((ours, theirs))
}

impl Terminal {
    /// An error says that it could not be started.
    pub fn start(job: &TerminalJob) -> io::Result<Self> {
        let (ours, theirs) = open()?;
        let mut command = Command::new(&job.program);
        command
            .args(&job.args)
            .current_dir(&job.cwd)
            .env_clear()
            .envs(&job.env)
            .stdin(Stdio::from(theirs.try_clone()?))
            .stdout(Stdio::from(theirs.try_clone()?))
            .stderr(Stdio::from(theirs))
            .kill_on_drop(true);
        let both = Interest::READABLE | Interest::WRITABLE;
        // SAFETY: the descriptor is ours alone and stays open, and the same,
        // until what is made of it here is dropped.
        let side = unsafe { AsyncFd::register_with_interest(ours, both) }?;
        // The command goes with this, and with it our hold of the other side.
        let child = LocalChild::spawn_in_terminal(command)?;
        Ok(Self { child, side })
    }

    /// What it writes next. Nothing means that it has gone.
    pub async fn read(&self) -> io::Result<Vec<u8>> {
        let mut buffer = vec![0u8; 4096];
        loop {
            let mut ready = self.side.readable().await?;
            let read = ready
                .try_io(|side| nix::unistd::read(side.get_ref(), &mut buffer).map_err(Into::into));
            match read {
                Ok(Ok(count)) => {
                    buffer.truncate(count);
                    return Ok(buffer);
                }
                // Linux says so when nobody is at the other side any more.
                Ok(Err(err)) if err.raw_os_error() == Some(libc::EIO) => return Ok(Vec::new()),
                Ok(Err(err)) if err.kind() == io::ErrorKind::Interrupted => {}
                Ok(Err(err)) => return Err(err),
                Err(_not_ready) => {}
            }
        }
    }

    /// Type something.
    pub async fn write(&self, mut text: &[u8]) -> io::Result<()> {
        while !text.is_empty() {
            let mut ready = self.side.writable().await?;
            let written =
                ready.try_io(|side| nix::unistd::write(side.get_ref(), text).map_err(Into::into));
            match written {
                Ok(Ok(count)) => text = &text[count..],
                Ok(Err(err)) if err.kind() == io::ErrorKind::Interrupted => {}
                Ok(Err(err)) => return Err(err),
                Err(_not_ready) => {}
            }
        }
        Ok(())
    }

    /// Wait for its end, at most for so long, and see to it then.
    pub async fn end(mut self, within: Duration) -> io::Result<ExitStatus> {
        match tokio::time::timeout(within, self.child.wait()).await {
            Ok(ended) => ended,
            Err(_) => terminate_group(&mut self.child, Duration::ZERO).await,
        }
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    const LONG: Duration = Duration::from_secs(20);

    fn shell(does: &str) -> Terminal {
        Terminal::start(&TerminalJob {
            program: "/bin/sh".into(),
            args: vec!["-c".to_owned(), does.to_owned()],
            cwd: std::env::temp_dir(),
            env: [("PATH".to_owned(), "/usr/bin:/bin".to_owned())].into(),
        })
        .unwrap()
    }

    /// All it writes until this is there, or until it ends.
    async fn said(terminal: &Terminal, until: &str) -> String {
        let mut all = Vec::new();
        let reads = async {
            loop {
                let more = terminal.read().await.unwrap();
                all.extend_from_slice(&more);
                let text = String::from_utf8_lossy(&all);
                if more.is_empty() || (!until.is_empty() && text.contains(until)) {
                    return text.into_owned();
                }
            }
        };
        tokio::time::timeout(LONG, reads).await.unwrap()
    }

    #[tokio::test]
    async fn a_program_talks_at_its_terminal() {
        let terminal = shell(
            "test -t 0 && test -t 1 && stty size </dev/tty; printf 'name? '; read name; \
             echo \"hello $name\"; exit 3",
        );
        let asked = said(&terminal, "name? ").await;
        assert!(asked.contains("24 80"), "{asked}");
        terminal.write(b"Ann\r").await.unwrap();
        let told = said(&terminal, "").await;
        assert!(told.contains("hello Ann"), "{told}");
        assert_eq!(terminal.end(LONG).await.unwrap().code(), Some(3));
    }

    #[tokio::test]
    async fn a_program_that_waits_is_stopped() {
        let terminal = shell("echo ready; sleep 60 & wait");
        said(&terminal, "ready").await;
        let status = terminal.end(Duration::from_millis(50)).await.unwrap();
        assert_eq!(status.code(), None);
    }

    #[tokio::test]
    async fn a_program_that_is_not_there_is_an_error() {
        let job = TerminalJob {
            program: "/not/there".into(),
            args: Vec::new(),
            cwd: std::env::temp_dir(),
            env: BTreeMap::new(),
        };
        assert!(Terminal::start(&job).is_err());
    }
}
