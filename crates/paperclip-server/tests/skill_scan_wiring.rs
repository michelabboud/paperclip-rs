//! Phase 40 DL-D WL-lane wiring tests (E40-16): `Config`
//! GitHub base/token fields and `AppState::new` installing
//! production skill-scan readers (reader + audit together)
//! against a hand-rolled `127.0.0.1:0` stub. Zero external
//! network; the only port bound is the OS-assigned port 0.

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use paperclip_server::AppState;
use paperclip_server::config::Config;
use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;

#[derive(Debug, Clone)]
struct Recorded {
    method: String,
    path: String,
    headers: BTreeMap<String, String>,
}

/// Stub GitHub API: the status is mutable so one server can
/// serve a 200 first and a 500 second; every request is
/// recorded for path/header assertions.
struct Stub {
    base_url: String,
    recorded: Arc<Mutex<Vec<Recorded>>>,
    status: Arc<Mutex<u16>>,
}

async fn handle_connection(
    mut socket: tokio::net::TcpStream,
    recorded: Arc<Mutex<Vec<Recorded>>>,
    status: Arc<Mutex<u16>>,
) {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        match socket.read(&mut chunk).await {
            Ok(0) | Err(_) => return,
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
        }
        if String::from_utf8_lossy(&buf).contains("\r\n\r\n") {
            break;
        }
    }
    let text = String::from_utf8_lossy(&buf).into_owned();
    let mut lines = text.lines();
    let request_line = lines.next().unwrap_or_default();
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or_default().to_owned();
    let path = parts.next().unwrap_or_default().to_owned();
    let mut headers = BTreeMap::new();
    for line in lines {
        if line.is_empty() {
            continue;
        }
        if let Some((name, value)) = line.split_once(':') {
            headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_owned());
        }
    }
    recorded.lock().unwrap().push(Recorded {
        method,
        path,
        headers,
    });
    let status = *status.lock().unwrap();
    let body = if status == 200 { "{\"ok\":true}" } else { "{}" };
    let response = format!(
        "HTTP/1.1 {status} X\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = socket.write_all(response.as_bytes()).await;
    let _ = socket.shutdown().await;
}

async fn spawn_stub() -> Stub {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let recorded = Arc::new(Mutex::new(Vec::new()));
    let status = Arc::new(Mutex::new(200u16));
    let recorded_writer = Arc::clone(&recorded);
    let status_writer = Arc::clone(&status);
    tokio::spawn(async move {
        loop {
            let Ok((socket, _)) = listener.accept().await else {
                return;
            };
            tokio::spawn(handle_connection(
                socket,
                Arc::clone(&recorded_writer),
                Arc::clone(&status_writer),
            ));
        }
    });
    Stub {
        base_url: format!("http://127.0.0.1:{port}"),
        recorded,
        status,
    }
}

fn temp_home() -> PathBuf {
    std::env::temp_dir().join(format!(
        "paperclip-skill-wiring-test-{}-{}",
        std::process::id(),
        uuid::Uuid::new_v4()
    ))
}

fn config_with(vars: HashMap<&str, String>) -> Config {
    Config::from_getter(|key| vars.get(key).cloned()).expect("test config")
}

/// Config with an isolated `PAPERCLIP_HOME` (so `AppState::new`
/// never reads a real decision-signing key file) plus the given
/// overrides.
fn wiring_config(extra: &[(&str, String)]) -> Config {
    let mut vars: HashMap<&str, String> = HashMap::new();
    vars.insert("PAPERCLIP_HOME", temp_home().to_string_lossy().into_owned());
    for (key, value) in extra {
        vars.insert(key, value.clone());
    }
    config_with(vars)
}

#[test]
fn unset_or_blank_github_env_keeps_default_base_and_anonymous() {
    let config = Config::from_getter(|_| None).expect("test config");
    assert_eq!(config.github_api_base_url, "https://api.github.com");
    assert_eq!(config.github_token, None);

    let mut vars: HashMap<&str, String> = HashMap::new();
    vars.insert("PAPERCLIP_GITHUB_API_BASE_URL", "  ".to_owned());
    vars.insert("PAPERCLIP_GITHUB_TOKEN", String::new());
    let config = config_with(vars);
    assert_eq!(config.github_api_base_url, "https://api.github.com");
    assert_eq!(config.github_token, None);
}

#[tokio::test]
async fn appstate_installs_production_readers_against_stub_base() {
    let stub = spawn_stub().await;
    // The trailing slash on the configured base exercises the
    // one-slash strip in `HttpGitHubRead::new` (E40-1).
    let config = wiring_config(&[(
        "PAPERCLIP_GITHUB_API_BASE_URL",
        format!("{}/", stub.base_url),
    )]);
    let store = paperclip_db::Store::connect_memory()
        .await
        .expect("memory store");
    let state = AppState::new(store, config);

    // Hits the stub — not the deferred Provider message.
    let value = state
        .skill_scan
        .github
        .api_path("/repos/o/r", &CancellationToken::new())
        .await
        .expect("stub 200");
    assert_eq!(value, json!({"ok": true}));
    {
        let recorded = stub.recorded.lock().unwrap();
        assert_eq!(recorded.len(), 1);
        assert_eq!(recorded[0].method, "GET");
        assert_eq!(recorded[0].path, "/repos/o/r");
        assert!(!recorded[0].headers.contains_key("authorization"));
    }

    // Audit installed together with the reader (E40-16): the
    // real local audit flags a missing entrypoint, where the
    // deferred audit returns no findings.
    let findings = state.skill_scan.audit.audit(&[], true).await;
    assert!(
        findings.iter().any(|f| f.code == "missing_skill_md"),
        "{findings:?}"
    );
}

#[tokio::test]
async fn appstate_threads_configured_token_without_leaking_it() {
    let stub = spawn_stub().await;
    let config = wiring_config(&[
        ("PAPERCLIP_GITHUB_API_BASE_URL", stub.base_url.clone()),
        ("PAPERCLIP_GITHUB_TOKEN", "wiring-token-xyz".to_owned()),
    ]);
    let store = paperclip_db::Store::connect_memory()
        .await
        .expect("memory store");
    let state = AppState::new(store, config);

    state
        .skill_scan
        .github
        .api_path("/repos/o/r", &CancellationToken::new())
        .await
        .expect("stub 200");
    {
        let recorded = stub.recorded.lock().unwrap();
        assert_eq!(recorded.len(), 1);
        assert_eq!(
            recorded[0].headers.get("authorization").map(String::as_str),
            Some("Bearer wiring-token-xyz")
        );
    }

    *stub.status.lock().unwrap() = 500;
    let err = state
        .skill_scan
        .github
        .api_path("/repos/o/r", &CancellationToken::new())
        .await
        .expect_err("stub 500");
    let text = format!("{err:?}");
    assert!(!text.contains("wiring-token-xyz"), "{text}");
}
