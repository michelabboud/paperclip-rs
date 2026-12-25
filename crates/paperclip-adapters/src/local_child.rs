use std::io;
use std::process::ExitStatus;

use tokio::process::{Child, ChildStderr, ChildStdin, ChildStdout, Command};
use tokio::sync::mpsc;

#[cfg(unix)]
use {
    crate::signal_child_group,
    nix::sys::signal::Signal,
    nix::unistd::Pid,
    std::future::{Future, poll_fn},
    std::sync::atomic::{AtomicBool, Ordering},
    std::sync::{Mutex, MutexGuard, RwLock, TryLockError, TryLockResult},
    std::task::Poll,
    std::time::{Duration, Instant},
};

#[cfg(unix)]
static LIVE_GROUPS: Mutex<Vec<Pid>> = Mutex::new(Vec::new());
#[cfg(unix)]
static LAUNCH_GATE: RwLock<()> = RwLock::new(());
#[cfg(unix)]
static FORCING_EXIT: AtomicBool = AtomicBool::new(false);

/// Owns an adapter subprocess from launch until reap, including panic handover.
/// Only this type can reap its child, so a recorded group ID stays pinned by
/// its unreaped leader while the forced shutdown path signals it.
pub struct LocalChild {
    child: Option<Child>,
    on_unwind: Option<mpsc::UnboundedSender<Self>>,
    #[cfg(unix)]
    group: Option<Pid>,
}

impl LocalChild {
    pub fn spawn(command: Command) -> io::Result<Self> {
        Self::launch(command, false)
    }

    /// The same for a program whose standard input is a terminal, which then
    /// is its own: it ends when nobody is at the other side any more.
    #[cfg(unix)]
    pub(crate) fn spawn_in_terminal(command: Command) -> io::Result<Self> {
        Self::launch(command, true)
    }

    fn launch(mut command: Command, has_terminal: bool) -> io::Result<Self> {
        #[cfg(not(unix))]
        let _ = has_terminal;
        #[cfg(unix)]
        let _launch = {
            if FORCING_EXIT.load(Ordering::Acquire) {
                return Err(launch_closed());
            }
            let guard = LAUNCH_GATE.read().unwrap_or_else(|err| err.into_inner());
            // A private session gives the run a group unrelated commands
            // cannot join. Its group ID is the PID returned by spawn.
            // SAFETY: setsid and ioctl are system calls that use no shared state.
            unsafe {
                command.pre_exec(move || {
                    nix::unistd::setsid().map_err(io::Error::from)?;
                    if has_terminal && nix::libc::ioctl(0, nix::libc::TIOCSCTTY as _, 0) == -1 {
                        return Err(io::Error::last_os_error());
                    }
                    Ok(())
                });
            }
            if FORCING_EXIT.load(Ordering::Acquire) {
                return Err(launch_closed());
            }
            guard
        };
        let child = command.spawn()?;
        #[cfg(unix)]
        let group = child.id().map(|pid| Pid::from_raw(pid as i32));
        let child = Self {
            child: Some(child),
            on_unwind: None,
            #[cfg(unix)]
            group,
        };
        #[cfg(unix)]
        {
            if let Some(group) = group {
                live_groups().push(group);
            }
            // A launch already in progress may finish while forced exit
            // waits for the gate, or after that bounded wait expires.
            if FORCING_EXIT.load(Ordering::Acquire) {
                return Err(launch_closed());
            }
        }
        Ok(child)
    }

    pub fn recover_on_unwind(mut self, sender: mpsc::UnboundedSender<Self>) -> Self {
        self.on_unwind = Some(sender);
        self
    }

    pub fn id(&self) -> Option<u32> {
        #[cfg(unix)]
        return self.group.map(|group| group.as_raw() as u32);
        #[cfg(not(unix))]
        self.child.as_ref().and_then(Child::id)
    }

    fn child_mut(&mut self) -> &mut Child {
        self.child
            .as_mut()
            .expect("local child is present until drop")
    }

    pub(crate) fn take_stdin(&mut self) -> Option<ChildStdin> {
        self.child_mut().stdin.take()
    }

    pub(crate) fn take_stdout(&mut self) -> Option<ChildStdout> {
        self.child_mut().stdout.take()
    }

    pub(crate) fn take_stderr(&mut self) -> Option<ChildStderr> {
        self.child_mut().stderr.take()
    }

    #[cfg(not(unix))]
    pub(crate) fn start_kill(&mut self) -> io::Result<()> {
        self.child_mut().start_kill()
    }

    pub async fn wait(&mut self) -> io::Result<ExitStatus> {
        #[cfg(unix)]
        return poll_fn(|cx| self.poll_reap(|child| std::pin::pin!(child.wait()).poll(cx))).await;
        #[cfg(not(unix))]
        self.child_mut().wait().await
    }

    pub fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        #[cfg(unix)]
        {
            let Poll::Ready(status) = self.poll_reap(|child| Poll::Ready(child.try_wait())) else {
                unreachable!("try_wait returns immediately")
            };
            status
        }
        #[cfg(not(unix))]
        self.child_mut().try_wait()
    }

    #[cfg(unix)]
    fn poll_reap<T>(
        &mut self,
        attempt: impl FnOnce(&mut Child) -> Poll<io::Result<T>>,
    ) -> Poll<io::Result<T>> {
        let Some(group) = self.group else {
            return attempt(self.child_mut());
        };
        // Serialize the nonblocking reap syscall and removal with the kill
        // pass. The lock is released on every Pending poll.
        let mut groups = live_groups();
        let child = self.child_mut();
        let status = attempt(child);
        if child.id().is_none()
            || matches!(&status, Poll::Ready(Err(err))
                if err.raw_os_error() == Some(nix::libc::ECHILD))
        {
            groups.retain(|&pid| pid != group);
            self.group = None;
        }
        status
    }
}

impl Drop for LocalChild {
    fn drop(&mut self) {
        if std::thread::panicking()
            && let Some(sender) = self.on_unwind.take()
        {
            // Keep the group registered while the dispatcher owns the
            // unreaped child. If the receiver is gone, the returned child
            // falls through ordinary drop cleanup.
            let _ = sender.send(Self {
                child: self.child.take(),
                on_unwind: None,
                #[cfg(unix)]
                group: self.group.take(),
            });
            return;
        }
        #[cfg(unix)]
        if self.group.is_some() {
            // After a natural reap, any background helpers belong to the
            // finished command. Otherwise stop the group before Tokio can
            // hand the dropped child's handle to its orphan reaper.
            let _ = self.try_wait();
            if let Some(group) = self.group.take() {
                signal_child_group(group, Signal::SIGKILL);
                live_groups().retain(|&pid| pid != group);
            }
        }
    }
}

#[cfg(unix)]
fn live_groups() -> MutexGuard<'static, Vec<Pid>> {
    LIVE_GROUPS.lock().unwrap_or_else(|err| err.into_inner())
}

#[cfg(unix)]
fn launch_closed() -> io::Error {
    io::Error::other("local process launches are closed for forced shutdown")
}

#[cfg(unix)]
fn try_shutdown_lock<T>(mut try_lock: impl FnMut() -> TryLockResult<T>) -> Option<T> {
    const LOCK_BUDGET: Duration = Duration::from_millis(100);
    const LOCK_RETRY: Duration = Duration::from_millis(1);

    let deadline = Instant::now() + LOCK_BUDGET;
    loop {
        match try_lock() {
            Ok(guard) => return Some(guard),
            Err(TryLockError::Poisoned(err)) => return Some(err.into_inner()),
            Err(TryLockError::WouldBlock) if Instant::now() >= deadline => return None,
            Err(TryLockError::WouldBlock) => std::thread::sleep(LOCK_RETRY),
        }
    }
}

/// Close local launches and kill every group whose leader is still owned.
/// Only the server's forced-exit path should call this.
pub fn kill_local_groups_for_exit() {
    #[cfg(unix)]
    {
        FORCING_EXIT.store(true, Ordering::Release);
        // A stuck spawn cannot hold the group list lock. Wait briefly for
        // in-flight launches to register, then kill the known groups.
        let launches = try_shutdown_lock(|| LAUNCH_GATE.try_write());
        if let Some(groups) = try_shutdown_lock(|| LIVE_GROUPS.try_lock()) {
            for &group in groups.iter() {
                signal_child_group(group, Signal::SIGKILL);
            }
        } else {
            tracing::error!("local process group registry busy during forced shutdown");
        }
        if launches.is_none() {
            tracing::warn!("local process launch still in progress during forced shutdown");
        }
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use std::process::Stdio;
    use tokio::io::{AsyncBufReadExt, BufReader};

    #[tokio::test]
    async fn natural_reap_unregisters_the_group_while_its_helper_is_alive() {
        let mut command = Command::new("/bin/sh");
        command
            .args(["-c", r#"sleep 10 </dev/null >/dev/null 2>&1 & echo "$!""#])
            .stdout(Stdio::piped())
            .kill_on_drop(true);
        let mut child = LocalChild::spawn(command).unwrap();
        let group = child.group.unwrap();
        assert!(live_groups().contains(&group));
        let mut output = BufReader::new(child.take_stdout().unwrap()).lines();
        let helper = tokio::time::timeout(Duration::from_secs(3), output.next_line())
            .await
            .unwrap()
            .unwrap()
            .unwrap()
            .parse()
            .map(Pid::from_raw)
            .unwrap();
        let status = tokio::time::timeout(Duration::from_secs(3), child.wait()).await;
        let helper_alive = std::fs::read_to_string(format!("/proc/{helper}/stat"))
            .ok()
            .is_some_and(|stat| {
                stat.rsplit_once(')')
                    .is_some_and(|(_, fields)| !fields.trim_start().starts_with(['Z', 'X']))
            });
        if helper_alive {
            nix::sys::signal::kill(helper, Signal::SIGKILL).unwrap();
        }
        assert!(status.unwrap().unwrap().success());
        assert!(helper_alive, "the helper did not survive the natural exit");
        assert!(!live_groups().contains(&group));
    }
}
