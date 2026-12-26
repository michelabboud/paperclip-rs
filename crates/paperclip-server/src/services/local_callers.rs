//! Where nobody has to sign in, whoever is at the computer may do everything.
//! The programs of agents are on the same computer, but they are not that
//! person: they have a token, and without it they are nobody. So the process
//! behind a connection is looked up, once for each (P103; TS
//! `middleware/local-agent-process-boundary.ts`). Plan:
//! `docs/plans/parity/p103-who-is-at-the-computer.md`.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::os::unix::fs::MetadataExt;
use std::process::Stdio;
use std::sync::{Arc, LazyLock, Once};
use std::time::Duration;

use axum::Router;
use axum::extract::connect_info::{Connected, IntoMakeServiceWithConnectInfo};
use axum::extract::{ConnectInfo, Request};
use axum::middleware::map_request;
use axum::serve::IncomingStream;
use tokio::net::TcpListener;
use tokio::sync::{OnceCell, Semaphore};

/// What each run has in its environment, and so has all that it starts.
/// Services of a workspace outlive the server, and have a mark of their own.
const MARKS: [&str; 5] = [
    "PAPERCLIP_RUN_ID",
    "PAPERCLIP_AGENT_ID",
    "PAPERCLIP_AGENT_KEY_ID",
    "PAPERCLIP_RUNNER_INSTANCE_ID",
    "PAPERCLIP_SERVICE_RUN",
];
/// What it starts are runs, and itself it is none.
const RUNNER: &str = "paperclip-runnerd";
const MOST_PARENTS: usize = 64;
const ANSWERS_WITHIN: Duration = Duration::from_secs(5);
/// Going through all processes takes a while, and others need the threads too.
static AT_ONCE: Semaphore = Semaphore::const_new(4);

/// A connection, and whether the person at the computer has made it.
#[derive(Debug, Clone)]
pub struct Connection {
    peer: SocketAddr,
    server: Option<SocketAddr>,
    is_operator: Arc<OnceCell<bool>>,
}

impl Connected<IncomingStream<'_, TcpListener>> for Connection {
    fn connect_info(stream: IncomingStream<'_, TcpListener>) -> Self {
        Self {
            peer: *stream.remote_addr(),
            server: stream.io().local_addr().ok(),
            is_operator: Arc::default(),
        }
    }
}

/// Serve this so that each request knows its connection.
pub fn with_connections(app: Router) -> IntoMakeServiceWithConnectInfo<Router, Connection> {
    let app = app.layer(map_request(|mut request: Request| async move {
        let connection = request.extensions().get::<ConnectInfo<Connection>>();
        if let Some(peer) = connection.map(|ConnectInfo(connection)| connection.peer) {
            request.extensions_mut().insert(ConnectInfo(peer));
        }
        request
    }));
    app.into_make_service_with_connect_info::<Connection>()
}

/// Whether the person at the computer sent this request, as far as that can be
/// known. Requests that did not come over a connection are not asked.
pub(crate) async fn is_operator(extensions: &axum::http::Extensions) -> bool {
    let Some(ConnectInfo(connection)) = extensions.get::<ConnectInfo<Connection>>() else {
        return true;
    };
    let Some(server) = connection.server else {
        return false;
    };
    let asked = connection.is_operator.get_or_try_init(|| async {
        let is_operator = OUR_HOST.sent_by_operator(connection.peer, server).await?;
        if !is_operator {
            tracing::warn!(
                peer = %connection.peer,
                "a request without a token came from a program of an agent, or from one that this \
                 server cannot see. If it was yours, use a key, or let people sign in \
                 (PAPERCLIP_DEPLOYMENT_MODE=authenticated)"
            );
        }
        Ok::<_, io::Error>(is_operator)
    });
    match asked.await {
        Ok(is_operator) => *is_operator,
        // The next request asks again.
        Err(err) => {
            tracing::warn!(%err, "it is not known which program sent a request");
            false
        }
    }
}

/// This server among the processes of its host.
#[derive(Debug, Clone)]
struct Host {
    system: &'static str,
    server: u32,
    /// The marks that this server has itself, when a run started it.
    own: BTreeMap<String, String>,
}

static OUR_HOST: LazyLock<Host> = LazyLock::new(|| Host {
    system: std::env::consts::OS,
    server: std::process::id(),
    own: std::env::vars_os()
        .filter_map(|(name, value)| Some((name.into_string().ok()?, value.into_string().ok()?)))
        .filter(|(name, _)| MARKS.contains(&name.as_str()))
        .collect(),
});

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Process {
    parent: u32,
    /// The file it was started from.
    program: String,
    env: BTreeMap<String, String>,
}

/// Who is at the other end.
#[derive(Debug, PartialEq, Eq)]
enum Owner {
    Process(u32),
    /// One of these. What they have open cannot be read.
    OneOf(Vec<u32>),
    /// Nobody of this host, or somebody else's.
    Nobody,
    /// The part of Windows that Linux runs in.
    Windows,
}

/// Where it cannot be known, all stays as it was before anybody asked.
fn cannot_tell() -> bool {
    static SAID: Once = Once::new();
    SAID.call_once(|| {
        tracing::warn!(
            "this system does not tell which program sent a request, so that programs of agents \
             without a token count as the person at the computer"
        );
    });
    true
}

impl Host {
    async fn sent_by_operator(&self, peer: SocketAddr, server: SocketAddr) -> io::Result<bool> {
        let turn = AT_ONCE.acquire().await.map_err(io::Error::other)?;
        match self.system {
            "linux" => {
                let host = self.clone();
                let asked = move || {
                    // It goes on when nobody waits for the answer any more.
                    let _turn = turn;
                    host.linux_operator(peer, server)
                };
                tokio::task::spawn_blocking(asked).await?
            }
            "macos" => self.mac_operator(peer, server).await,
            _ => Ok(cannot_tell()),
        }
    }

    /// Whether all these are of the person at the computer: from the one that
    /// sent something to its parents, up to those that started this server.
    fn is_persons(&self, chain: &[Process]) -> bool {
        !chain.iter().enumerate().any(|(at, process)| {
            let name = process.program.rsplit('/').next().unwrap_or_default();
            if name == RUNNER {
                return at > 0;
            }
            MARKS.iter().any(|mark| {
                let value = process.env.get(*mark).filter(|value| !value.is_empty());
                value.is_some() && value != self.own.get(*mark)
            })
        })
    }

    /// Whether this process is of the person at the computer. `above` are the
    /// parents of this server, and `look` says what is known of a process.
    fn is_operator(
        &self,
        pid: u32,
        above: &BTreeSet<u32>,
        look: &impl Fn(u32) -> Option<Process>,
    ) -> bool {
        // When a parent ends meanwhile, its programs get another one.
        self.is_operator_now(pid, above, look)
            .or_else(|| self.is_operator_now(pid, above, look))
            // Some systems show no processes of others.
            .unwrap_or_else(|| {
                let (chain, at) = self.chain(pid, above, look);
                let is_whole = !chain.is_empty() && chain.len() < MOST_PARENTS;
                is_whole && at != self.server && self.is_persons(&chain)
            })
    }

    /// Nothing when a parent cannot be seen.
    fn is_operator_now(
        &self,
        pid: u32,
        above: &BTreeSet<u32>,
        look: &impl Fn(u32) -> Option<Process>,
    ) -> Option<bool> {
        if pid == self.server || above.contains(&pid) {
            return Some(true);
        }
        let (chain, at) = self.chain(pid, above, look);
        // What this server starts works for agents or for itself.
        if at == self.server || !self.is_persons(&chain) || chain.len() == MOST_PARENTS {
            return Some(false);
        }
        (!chain.is_empty() && (at <= 1 || above.contains(&at))).then_some(true)
    }

    /// This process and its parents, and which one comes next.
    fn chain(
        &self,
        pid: u32,
        above: &BTreeSet<u32>,
        look: &impl Fn(u32) -> Option<Process>,
    ) -> (Vec<Process>, u32) {
        let (mut chain, mut at) = (Vec::new(), pid);
        while at > 1 && at != self.server && !above.contains(&at) && chain.len() < MOST_PARENTS {
            let Some(process) = look(at) else {
                break;
            };
            at = process.parent;
            chain.push(process);
        }
        (chain, at)
    }

    /// Whether one of these that hide is the person's. All that can be told of
    /// one is who its parents are, so that all with parents have to be.
    fn hides_from_nobody(
        &self,
        pids: &[u32],
        above: &BTreeSet<u32>,
        look: &impl Fn(u32) -> Option<Process>,
    ) -> bool {
        // Keepers of keys and the like have no parents. As they are always
        // there, nobody could come in by `ssh` if they counted.
        let has_parents = |pid: &&u32| look(**pid).is_some_and(|process| process.parent > 1);
        let with_parents: Vec<_> = pids.iter().filter(has_parents).collect();
        let is_operator = |pid: &&u32| self.is_operator(**pid, above, look);
        !with_parents.is_empty() && with_parents.iter().all(is_operator)
    }

    fn above(&self, look: &impl Fn(u32) -> Option<Process>) -> BTreeSet<u32> {
        let mut above = BTreeSet::new();
        let mut at = look(self.server).map_or(0, |process| process.parent);
        while at > 1 && above.len() < MOST_PARENTS && above.insert(at) {
            at = look(at).map_or(0, |process| process.parent);
        }
        above
    }

    fn linux_operator(&self, peer: SocketAddr, server: SocketAddr) -> io::Result<bool> {
        let above = self.above(&linux_process);
        let sees_all = is_of(self.server, 0);
        let may_be = match linux_owner(peer, server)? {
            Owner::Process(pid) => return Ok(self.is_operator(pid, &above, &linux_process)),
            Owner::Nobody => return Ok(false),
            Owner::OneOf(pids) => self.hides_from_nobody(&pids, &above, &linux_process),
            // While an agent has a program of Windows run, or one of the
            // system's administrator, it may be that one.
            Owner::Windows => all_processes()?
                .into_iter()
                .filter(|pid| *pid > 1 && may_be_windows(*pid, sees_all))
                .all(|pid| {
                    linux_process(pid).is_none() || self.is_operator(pid, &above, &linux_process)
                }),
        };
        // A guess about this moment is no answer for the whole connection.
        match may_be {
            true => Ok(true),
            false => Err(io::Error::other(
                "a program of an agent runs now that may have sent this without a token",
            )),
        }
    }

    async fn mac_operator(&self, peer: SocketAddr, server: SocketAddr) -> io::Result<bool> {
        let sockets = match said("netstat", &["-anv", "-p", "tcp"]).await {
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(cannot_tell()),
            sockets => sockets?,
        };
        let pid = match mac_owner(&sockets, peer, server) {
            Err(NotTold) => return Ok(cannot_tell()),
            Ok(None) => return Ok(false),
            Ok(Some(pid)) => pid,
        };
        let parents = said("ps", &["-axo", "pid=,ppid="]).await?;
        let parents: BTreeMap<u32, u32> = parents.lines().filter_map(two_numbers).collect();
        let mut pids = Vec::new();
        let mut at = pid;
        while at > 1 && at != self.server && pids.len() < MOST_PARENTS {
            pids.push(at.to_string());
            at = parents.get(&at).copied().unwrap_or(0);
        }
        let list = pids.join(",");
        let told = match pids.is_empty() {
            true => String::new(),
            false => said("ps", &["-E", "-ww", "-o", "pid=,command=", "-p", &list]).await?,
        };
        let told: BTreeMap<u32, Started> = told.lines().filter_map(mac_process).collect();
        let look = |pid: u32| {
            let parent = *parents.get(&pid)?;
            let (program, env) = told.get(&pid).cloned().unwrap_or_default();
            Some(Process {
                parent,
                program,
                env,
            })
        };
        Ok(self.is_operator(pid, &self.above(&look), &look))
    }
}

/// `7F000001:0050` as the kernel writes it, in the order of this machine.
fn kernel_address(text: &str) -> Option<SocketAddr> {
    let (ip, port) = text.split_once(':')?;
    let words: Option<Vec<u32>> = (0..ip.len())
        .step_by(8)
        .map(|at| u32::from_str_radix(ip.get(at..at + 8)?, 16).ok())
        .collect();
    let bytes: Vec<u8> = words?.into_iter().flat_map(u32::to_ne_bytes).collect();
    let ip = match <[u8; 4]>::try_from(bytes.as_slice()) {
        Ok(four) => IpAddr::V4(Ipv4Addr::from(four)),
        Err(_) => IpAddr::V6(Ipv6Addr::from(<[u8; 16]>::try_from(bytes).ok()?)),
    };
    Some(SocketAddr::new(ip, u16::from_str_radix(port, 16).ok()?))
}

fn is_same(one: SocketAddr, other: SocketAddr) -> bool {
    one.port() == other.port() && one.ip().to_canonical() == other.ip().to_canonical()
}

/// The other end of the connection, with its number and its user.
fn linux_socket(table: &str, peer: SocketAddr, server: SocketAddr) -> Option<(String, u32)> {
    table.lines().skip(1).find_map(|line| {
        let fields: Vec<&str> = line.split_whitespace().collect();
        let here = kernel_address(fields.get(1)?)?;
        let there = kernel_address(fields.get(2)?)?;
        let (user, socket) = (fields.get(7)?.parse().ok()?, *fields.get(9)?);
        let is_it = is_same(here, peer) && is_same(there, server) && socket != "0";
        is_it.then(|| (socket.to_owned(), user))
    })
}

fn find_linux_socket(peer: SocketAddr, server: SocketAddr) -> io::Result<Option<(String, u32)>> {
    let v4 = fs::read_to_string("/proc/net/tcp");
    // Not there where the system has no IPv6.
    let v6 = fs::read_to_string("/proc/net/tcp6").unwrap_or_default();
    let v4 = match v4 {
        Err(err) if v6.is_empty() => return Err(err),
        v4 => v4.unwrap_or_default(),
    };
    Ok([v4, v6]
        .iter()
        .find_map(|table| linux_socket(table, peer, server)))
}

fn linux_owner(peer: SocketAddr, server: SocketAddr) -> io::Result<Owner> {
    let Some((socket, user)) = find_linux_socket(peer, server)? else {
        return Ok(Owner::Nobody);
    };
    let us = fs::metadata("/proc/self")?.uid();
    let name = format!("socket:[{socket}]");
    let mut hidden = Vec::new();
    for pid in all_processes()? {
        match fs::read_dir(format!("/proc/{pid}/fd")) {
            Ok(open) => {
                let mut files = open
                    .flatten()
                    .filter_map(|file| fs::read_link(file.path()).ok());
                if files.any(|file| file.as_os_str() == name.as_str()) {
                    return Ok(Owner::Process(pid));
                }
            }
            Err(err) if err.kind() == io::ErrorKind::PermissionDenied && is_of(pid, us) => {
                hidden.push(pid);
            }
            // Of somebody else, or gone.
            Err(_) => {}
        }
    }
    // It may have been closed meanwhile, or handed on.
    if find_linux_socket(peer, server)? != Some((socket, user)) {
        return Ok(Owner::Nobody);
    }
    Ok(if user == 0 && is_in_windows() {
        // Programs of Windows come through a process of the system that is in
        // no list here.
        Owner::Windows
    } else if user == us {
        Owner::OneOf(hidden)
    } else {
        Owner::Nobody
    })
}

fn all_processes() -> io::Result<Vec<u32>> {
    let mut all = Vec::new();
    for entry in fs::read_dir("/proc")? {
        all.extend(
            entry?
                .file_name()
                .to_str()
                .and_then(|name| name.parse::<u32>().ok()),
        );
    }
    Ok(all)
}

/// Whether this stands for a program of Windows that was started in Linux, or
/// belongs to the system's administrator, whose files cannot be read unless
/// this server `sees_all`.
fn may_be_windows(pid: u32, sees_all: bool) -> bool {
    (!sees_all && is_of(pid, 0))
        || linux_process(pid).is_some_and(|process| process.program == "/init")
}

/// Whether Linux runs inside of Windows (WSL).
fn is_in_windows() -> bool {
    fs::read_to_string("/proc/sys/kernel/osrelease")
        .is_ok_and(|name| name.to_lowercase().contains("microsoft"))
}

/// The files of one that hides belong to the administrator, but this tells whose
/// it is.
fn is_of(pid: u32, user: u32) -> bool {
    let status = fs::read_to_string(format!("/proc/{pid}/status")).unwrap_or_default();
    let users = status.lines().find_map(|line| line.strip_prefix("Uid:"));
    let real = users.and_then(|users| users.split_whitespace().next());
    real.is_some_and(|real| real == user.to_string())
}

fn linux_process(pid: u32) -> Option<Process> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let (_, rest) = stat.rsplit_once(')')?;
    let parent = rest.split_whitespace().nth(1)?.parse().ok()?;
    let parts = |file: &str| {
        let read = fs::read(format!("/proc/{pid}/{file}")).unwrap_or_default();
        let read = String::from_utf8_lossy(&read).into_owned();
        read.split('\0').map(str::to_owned).collect::<Vec<_>>()
    };
    let env = parts("environ");
    Some(Process {
        parent,
        program: parts("cmdline").swap_remove(0),
        env: env.iter().filter_map(|one| marked(one)).collect(),
    })
}

/// A variable, if it is a mark of a run.
fn marked(variable: &str) -> Option<(String, String)> {
    let (name, value) = variable.split_once('=')?;
    MARKS
        .contains(&name)
        .then(|| (name.to_owned(), value.to_owned()))
}

/// This system does not say which process has a connection.
#[derive(Debug, PartialEq, Eq)]
struct NotTold;

fn mac_owner(told: &str, peer: SocketAddr, server: SocketAddr) -> Result<Option<u32>, NotTold> {
    let head = told.lines().find(|line| line.contains("Local Address"));
    let names: Vec<&str> = head.unwrap_or_default().split_whitespace().collect();
    // Older systems have a column of its own for it. Both addresses have two
    // words in the head and one below.
    let column = names.iter().position(|name| *name == "pid");
    let column = column.and_then(|at| at.checked_sub(2));
    if column.is_none() && !names.contains(&"process:pid") {
        return Err(NotTold);
    }
    let is = |text: &str, address: SocketAddr| {
        let parts = text.rsplit_once('.');
        parts.is_some_and(|(ip, port)| {
            let ip = ip.parse::<IpAddr>().map(|ip| ip.to_canonical());
            ip == Ok(address.ip().to_canonical()) && port == address.port().to_string()
        })
    };
    Ok(told.lines().find_map(|line| {
        let fields: Vec<&str> = line.split_whitespace().collect();
        let is_it = fields.len() > 6
            && fields[0].starts_with("tcp")
            && is(fields[3], peer)
            && is(fields[4], server);
        let mut rest = fields.get(6..)?.iter();
        let pid = match column {
            Some(column) => fields.get(column)?.parse().ok(),
            None => rest.find_map(|field| field.rsplit_once(':')?.1.parse().ok()),
        };
        pid.filter(|_| is_it)
    }))
}

fn two_numbers(line: &str) -> Option<(u32, u32)> {
    let (one, other) = line.trim().split_once(char::is_whitespace)?;
    Some((one.parse().ok()?, other.trim().parse().ok()?))
}

/// The program, and what marks its variables have.
type Started = (String, BTreeMap<String, String>);

/// `pid program arguments and variables`.
fn mac_process(line: &str) -> Option<(u32, Started)> {
    let mut words = line.split_whitespace();
    let pid = words.next()?.parse().ok()?;
    let program = words.next().unwrap_or_default().to_owned();
    Some((pid, (program, words.filter_map(marked).collect())))
}

async fn said(program: &str, args: &[&str]) -> io::Result<String> {
    let mut command = tokio::process::Command::new(program);
    command.args(args).stdin(Stdio::null()).kill_on_drop(true);
    let told = tokio::time::timeout(ANSWERS_WITHIN, command.output()).await;
    let told = told??;
    match told.status.success() {
        true => Ok(String::from_utf8_lossy(&told.stdout).into_owned()),
        false => Err(io::Error::other(format!("{program} failed"))),
    }
}

#[cfg(test)]
mod tests {
    #[cfg(target_os = "linux")]
    use std::process::{Child, Command};

    #[cfg(target_os = "linux")]
    use axum::routing::get;
    #[cfg(target_os = "linux")]
    use tokio::io::AsyncReadExt;

    use super::*;
    #[cfg(target_os = "linux")]
    use crate::routes_summary_slots::tests::World;

    fn at(address: &str) -> SocketAddr {
        address.parse().unwrap()
    }

    #[test]
    #[cfg(target_endian = "little")]
    fn a_connection_is_found_in_what_the_kernel_lists() {
        let table = "  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode\n\
            0: 0100007F:0C1C 00000000:0000 0A 00000000:00000000 00:00000000 00000000  1000 0 11 1\n\
            1: 0100007F:0C1C 0100007F:D431 01 00000000:00000000 00:00000000 00000000  1000 0 12 1\n\
            2: 0100007F:D431 0100007F:0C1C 01 00000000:00000000 00:00000000 00000000  1001 0 13 1\n\
            3: 00000000000000000000000001000000:D432 00000000000000000000000001000000:0C1C 01 0:0 0:0 0 1000 0 14 1\n\
            4: 0000000000000000FFFF00000100007F:D433 0000000000000000FFFF00000100007F:0C1C 01 0:0 0:0 0 1000 0 15 1\n";
        let found = |peer: &str, server: &str| linux_socket(table, at(peer), at(server));
        let one = |socket: &str, user| Some((socket.to_owned(), user));
        assert_eq!(found("127.0.0.1:54321", "127.0.0.1:3100"), one("13", 1001));
        assert_eq!(found("[::1]:54322", "[::1]:3100"), one("14", 1000));
        assert_eq!(found("127.0.0.1:54323", "127.0.0.1:3100"), one("15", 1000));
        assert_eq!(found("127.0.0.1:54321", "127.0.0.1:3101"), None);
    }

    #[test]
    fn a_connection_is_found_in_what_netstat_lists() {
        let table = "Active Internet connections\n\
            Proto Recv-Q Send-Q  Local Address  Foreign Address  (state)  rxbytes txbytes process:pid\n\
            tcp4  0  0  127.0.0.1.3100   127.0.0.1.54321  ESTABLISHED  1 2 paperclip:77 00102\n\
            tcp4  0  0  127.0.0.1.54321  127.0.0.1.3100   ESTABLISHED  1 2 curl:4242 00102\n\
            tcp6  0  0  ::1.54322        ::1.3100         ESTABLISHED  1 2 node:43 00102\n";
        let found = |peer: &str, server: &str| mac_owner(table, at(peer), at(server));
        assert_eq!(found("127.0.0.1:54321", "127.0.0.1:3100"), Ok(Some(4242)));
        assert_eq!(found("[::1]:54322", "[::1]:3100"), Ok(Some(43)));
        assert_eq!(found("127.0.0.1:9", "127.0.0.1:3100"), Ok(None));
        let old = "Proto Recv-Q Send-Q  Local Address  Foreign Address  (state)  rhiwat shiwat pid epid state options\n\
            tcp4  0  0  127.0.0.1.54321  127.0.0.1.3100  ESTABLISHED  408300 146988 4242 0 0x0102 0x00000020\n";
        let told = mac_owner(old, at("127.0.0.1:54321"), at("127.0.0.1:3100"));
        assert_eq!(told, Ok(Some(4242)));
        let other = table.replace("process:pid", "options");
        let told = mac_owner(&other, at("127.0.0.1:9"), at("127.0.0.1:3100"));
        assert_eq!(told, Err(NotTold));
        let (pid, (program, env)) =
            mac_process("  43 /bin/node a.js HOME=/x PAPERCLIP_RUN_ID=r1 A=b").unwrap();
        assert_eq!((pid, program.as_str()), (43, "/bin/node"));
        assert_eq!(
            env.into_iter().collect::<Vec<_>>(),
            [("PAPERCLIP_RUN_ID".into(), "r1".into())]
        );
    }

    /// The server is 50, started from a terminal 40 below 30.
    #[test]
    fn whose_a_program_is_follows_from_its_parents() {
        let mark =
            |value: &str| BTreeMap::from([("PAPERCLIP_RUN_ID".to_owned(), value.to_owned())]);
        let look = |pid: u32| {
            let (parent, program, env) = match pid {
                30 => (1, "/bin/login", BTreeMap::new()),
                40 => (30, "/bin/sh", BTreeMap::new()),
                50 => (40, "/bin/paperclip-server", BTreeMap::new()),
                // A browser, and what a person starts beside the server.
                60 => (1, "/bin/browser", BTreeMap::new()),
                61 => (40, "/bin/curl", BTreeMap::new()),
                // A run that outlived the server that started it, and its tool
                // without variables.
                70 => (1, "/bin/claude", mark("r1")),
                71 => (70, "/bin/curl", BTreeMap::new()),
                // What this server started, whatever it is.
                80 => (50, "/bin/sh", BTreeMap::new()),
                81 => (80, "/bin/curl", BTreeMap::new()),
                90 => (1, "/opt/paperclip-runnerd", mark("r2")),
                91 => (90, "/bin/curl", BTreeMap::new()),
                // The service of a workspace, which outlived its server too.
                95 => (
                    1,
                    "/bin/node",
                    BTreeMap::from([("PAPERCLIP_SERVICE_RUN".to_owned(), "s1".to_owned())]),
                ),
                // Its parent cannot be seen.
                96 => (97, "/usr/sbin/sshd", BTreeMap::new()),
                // Each has the next one as its parent.
                200.. => (pid + 1, "/bin/sh", BTreeMap::new()),
                _ => return None,
            };
            let program = program.to_owned();
            Some(Process {
                parent,
                program,
                env,
            })
        };
        let mut host = Host {
            system: "linux",
            server: 50,
            own: BTreeMap::new(),
        };
        let above = host.above(&look);
        assert_eq!(above, BTreeSet::from([30, 40]));
        let all = [30, 40, 50, 60, 61, 70, 71, 80, 81, 90, 91, 95, 96, 99, 200];
        let is = |pid: &u32| host.is_operator(*pid, &above, &look);
        let of_person: Vec<u32> = all.into_iter().filter(is).collect();
        assert_eq!(of_person, [30, 40, 50, 60, 61, 90, 96]);
        // Of those that hide, the ones without parents say nothing.
        let hides = |pids: &[u32]| host.hides_from_nobody(pids, &above, &look);
        assert!(hides(&[61]) && hides(&[60, 61, 96]));
        assert!(!hides(&[]) && !hides(&[60]) && !hides(&[60, 61, 71]) && !hides(&[61, 81]));
        // A server that this run started itself.
        host.own = mark("r1");
        assert!(host.is_operator(71, &above, &look));
    }

    #[test]
    fn a_parent_that_ends_meanwhile_is_no_way_out() {
        let host = Host {
            system: "linux",
            server: 50,
            own: BTreeMap::new(),
        };
        let asked = std::cell::Cell::new(0);
        let look = |pid: u32| {
            asked.set(asked.get() + 1);
            // The parent of 81 ends after the first look at it, and 81 goes to
            // the server.
            let parent = match (pid, asked.get()) {
                (81, 1) => 80,
                (81, _) => 50,
                _ => return None,
            };
            Some(Process {
                parent,
                ..Process::default()
            })
        };
        assert!(!host.is_operator(81, &BTreeSet::new(), &look));
    }

    /// A program that connects to this door and waits.
    #[cfg(target_os = "linux")]
    fn caller(door: SocketAddr, before: &str, after: &str, marks: &[(&str, &str)]) -> Child {
        let port = door.port();
        let calls = format!("exec 3<>/dev/tcp/127.0.0.1/{port}; read -r x <&3");
        let script = format!("{before} bash -c '{calls}' {after}");
        let mut command = Command::new("bash");
        command.args(["-c", &script]).env_clear();
        command.env("PATH", std::env::var_os("PATH").unwrap());
        command.envs(marks.iter().copied());
        command.spawn().unwrap()
    }

    #[tokio::test]
    #[cfg(target_os = "linux")]
    async fn a_program_of_an_agent_is_not_the_person_at_the_computer() {
        let door = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let here = door.local_addr().unwrap();
        let ours = OUR_HOST.clone();
        // As if these programs were started by somebody else.
        let elsewhere = Host {
            server: u32::MAX,
            ..ours.clone()
        };
        let run = [("PAPERCLIP_AGENT_ID", "a1")];
        for (before, after, marks, is_operator) in [
            ("", "", &[][..], true),
            ("", "", &run[..], false),
            // Its tool forgets where it came from.
            ("env -i", "; true", &run[..], false),
        ] {
            let mut child = caller(here, before, after, marks);
            let (stream, peer) = door.accept().await.unwrap();
            let told = elsewhere.sent_by_operator(peer, here).await.unwrap();
            assert_eq!(told, is_operator, "{before} {marks:?}");
            // What this server started is never the person.
            assert!(!ours.sent_by_operator(peer, here).await.unwrap());
            drop(stream);
            child.wait().unwrap();
        }
        // This process itself.
        let calls = tokio::net::TcpStream::connect(here);
        let (call, taken) = tokio::join!(calls, door.accept());
        let (call, (_, peer)) = (call.unwrap(), taken.unwrap());
        assert!(ours.sent_by_operator(peer, here).await.unwrap());
        drop(call);
        let nobody = ours.sent_by_operator(at("127.0.0.1:1"), here).await;
        assert!(!nobody.unwrap());
    }

    #[tokio::test]
    #[cfg(target_os = "linux")]
    async fn each_request_knows_who_sent_it() {
        let door = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let here = door.local_addr().unwrap();
        let says = |ConnectInfo(peer): ConnectInfo<SocketAddr>, request: Request| async move {
            let is_operator = is_operator(request.extensions()).await;
            format!("{} {is_operator}", peer.ip())
        };
        let app = with_connections(Router::new().route("/", get(says)));
        tokio::spawn(async move { axum::serve(door, app).await });
        let asks = "GET / HTTP/1.0\r\n\r\n";
        let mut call = tokio::net::TcpStream::connect(here).await.unwrap();
        tokio::io::AsyncWriteExt::write_all(&mut call, asks.as_bytes())
            .await
            .unwrap();
        let mut told = String::new();
        call.read_to_string(&mut told).await.unwrap();
        assert!(told.ends_with("127.0.0.1 true"), "{told}");
        let script = format!(
            "exec 3<>/dev/tcp/127.0.0.1/{}; printf 'GET / HTTP/1.0\\r\\n\\r\\n' >&3; cat <&3",
            here.port()
        );
        let asks = move || Command::new("bash").args(["-c", &script]).output();
        let told = tokio::task::spawn_blocking(asks).await.unwrap().unwrap();
        let told = String::from_utf8_lossy(&told.stdout).into_owned();
        assert!(told.ends_with("127.0.0.1 false"), "{told}");
    }

    /// Ask the server at this door as a program that it started.
    #[cfg(target_os = "linux")]
    async fn asked_by_a_program(door: SocketAddr, request: String) -> String {
        let port = door.port();
        let script = format!("exec 3<>/dev/tcp/127.0.0.1/{port}; printf %s \"$ASKS\" >&3; cat <&3");
        let asks = move || {
            let mut command = Command::new("bash");
            command.args(["-c", &script]).env("ASKS", request).output()
        };
        let told = tokio::task::spawn_blocking(asks).await.unwrap().unwrap();
        String::from_utf8_lossy(&told.stdout).into_owned()
    }

    #[tokio::test]
    #[cfg(target_os = "linux")]
    async fn the_server_refuses_programs_of_agents_without_a_token() {
        let w = World::new().await;
        let door = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let here = door.local_addr().unwrap();
        let app = with_connections(crate::app(w.state.clone()));
        tokio::spawn(async move { axum::serve(door, app).await });

        let get = |path: &str| {
            format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        };
        let mut call = tokio::net::TcpStream::connect(here).await.unwrap();
        tokio::io::AsyncWriteExt::write_all(&mut call, get("/api/companies").as_bytes())
            .await
            .unwrap();
        let mut told = String::new();
        call.read_to_string(&mut told).await.unwrap();
        assert!(told.starts_with("HTTP/1.1 200"), "{told}");

        let told = asked_by_a_program(here, get("/api/companies")).await;
        assert!(told.starts_with("HTTP/1.1 401"), "{told}");

        // Neither do they make an account, of which the first one is an admin's.
        let body = r#"{"name":"A","email":"a@example.test","password":"long-enough-1"}"#;
        let request = format!(
            "POST /api/auth/sign-up HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\
             Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        );
        let told = asked_by_a_program(here, request).await;
        assert!(told.starts_with("HTTP/1.1 403"), "{told}");
        let made = w.state.store.get_user_by_email("a@example.test").await;
        assert!(made.unwrap().is_none());
    }
}
