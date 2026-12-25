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
use tokio::sync::OnceCell;

/// What each run has in its environment, and so has all that it starts.
const MARKS: [&str; 4] = [
    "PAPERCLIP_RUN_ID",
    "PAPERCLIP_AGENT_ID",
    "PAPERCLIP_AGENT_KEY_ID",
    "PAPERCLIP_RUNNER_INSTANCE_ID",
];
/// What it starts are runs, and itself it is none.
const RUNNER: &str = "paperclip-runnerd";
const MOST_PARENTS: usize = 64;
const ANSWERS_WITHIN: Duration = Duration::from_secs(5);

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
    let asked = connection.is_operator.get_or_init(|| async {
        let is_operator = OUR_HOST.sent_by_operator(connection.peer, server).await;
        if !is_operator {
            tracing::warn!(
                peer = %connection.peer,
                "a program that is not of the person at this computer sent no token"
            );
        }
        is_operator
    });
    *asked.await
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

impl Host {
    async fn sent_by_operator(&self, peer: SocketAddr, server: SocketAddr) -> bool {
        match self.system {
            "linux" => {
                let host = self.clone();
                let asked = move || host.linux_operator(peer, server);
                let told = tokio::task::spawn_blocking(asked).await;
                match told {
                    Ok(Ok(is_operator)) => is_operator,
                    Ok(Err(err)) => {
                        tracing::warn!(%err, "it is not known which program sent a request");
                        false
                    }
                    Err(_) => false,
                }
            }
            "macos" => self.mac_operator(peer, server).await.unwrap_or_else(|| {
                tracing::warn!("it is not known which program sent a request");
                false
            }),
            _ => {
                static SAID: Once = Once::new();
                SAID.call_once(|| {
                    tracing::warn!(
                        "this system does not tell which program sent a request, so that programs \
                         of agents without a token count as the person at the computer"
                    );
                });
                true
            }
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
        least: usize,
        look: &impl Fn(u32) -> Option<Process>,
    ) -> bool {
        if pid == self.server || above.contains(&pid) {
            return true;
        }
        let (mut chain, mut at) = (Vec::new(), pid);
        while at > 1 && !above.contains(&at) && chain.len() < MOST_PARENTS {
            // What this server starts works for agents or for itself.
            if at == self.server {
                return false;
            }
            let Some(process) = look(at) else {
                break;
            };
            at = process.parent;
            chain.push(process);
        }
        at != self.server && chain.len() >= least && self.is_persons(&chain)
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
        Ok(match linux_owner(peer, server)? {
            Owner::Process(pid) => self.is_operator(pid, &above, 1, &linux_process),
            // One that hides from others of its user has at least a parent that
            // can be seen.
            Owner::OneOf(pids) => {
                let is_operator = |pid: &u32| self.is_operator(*pid, &above, 2, &linux_process);
                !pids.is_empty() && pids.iter().all(is_operator)
            }
            Owner::Nobody => false,
            Owner::Windows => true,
        })
    }

    /// Nothing when the system does not tell.
    async fn mac_operator(&self, peer: SocketAddr, server: SocketAddr) -> Option<bool> {
        let sockets = said("netstat", &["-anv", "-p", "tcp"]).await?;
        let pid = match mac_owner(&sockets, peer, server) {
            Err(NotTold) => return None,
            Ok(None) => return Some(false),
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
        Some(self.is_operator(pid, &self.above(&look), 1, &look))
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
    for entry in fs::read_dir("/proc")? {
        let Some(pid) = entry?
            .file_name()
            .to_str()
            .and_then(|name| name.parse().ok())
        else {
            continue;
        };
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
    Ok(if user == us {
        Owner::OneOf(hidden)
    } else if user == 0 && is_in_windows() {
        // A browser of Windows comes through a process of the system that is in
        // no list here. No agent becomes the system's administrator by that.
        Owner::Windows
    } else {
        Owner::Nobody
    })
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
    if !head.is_some_and(|head| head.contains("process:pid")) {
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
        let pid = rest.find_map(|field| field.rsplit_once(':')?.1.parse().ok());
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

async fn said(program: &str, args: &[&str]) -> Option<String> {
    let mut command = tokio::process::Command::new(program);
    command.args(args).stdin(Stdio::null()).kill_on_drop(true);
    let told = tokio::time::timeout(ANSWERS_WITHIN, command.output()).await;
    let told = told.ok()?.ok()?;
    told.status
        .success()
        .then(|| String::from_utf8_lossy(&told.stdout).into_owned())
}

#[cfg(test)]
mod tests {
    use std::process::{Child, Command};

    use axum::routing::get;
    use tokio::io::AsyncReadExt;

    use super::*;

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
        let old = table.replace("process:pid", "pid");
        let told = mac_owner(&old, at("127.0.0.1:9"), at("127.0.0.1:3100"));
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
        let of_person = |host: &Host, least| {
            let all = [30, 40, 50, 60, 61, 70, 71, 80, 81, 90, 91, 99];
            let is = |pid: &u32| host.is_operator(*pid, &above, least, &look);
            all.into_iter().filter(is).collect::<Vec<_>>()
        };
        assert_eq!(of_person(&host, 1), [30, 40, 50, 60, 61, 90]);
        // One that hides needs a parent that does not.
        assert_eq!(of_person(&host, 2), [30, 40, 50]);
        // A server that this run started itself.
        host.own = mark("r1");
        assert!(host.is_operator(71, &above, 1, &look));
    }

    /// A program that connects to this door and waits.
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
            let told = elsewhere.sent_by_operator(peer, here).await;
            assert_eq!(told, is_operator, "{before} {marks:?}");
            // What this server started is never the person.
            assert!(!ours.sent_by_operator(peer, here).await);
            drop(stream);
            child.wait().unwrap();
        }
        // This process itself.
        let calls = tokio::net::TcpStream::connect(here);
        let (call, taken) = tokio::join!(calls, door.accept());
        let (call, (_, peer)) = (call.unwrap(), taken.unwrap());
        assert!(ours.sent_by_operator(peer, here).await);
        drop(call);
        assert!(!ours.sent_by_operator(at("127.0.0.1:1"), here).await);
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
}
