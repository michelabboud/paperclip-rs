//! Phase 40 DL-D HC-lane integration tests (E40-1..6,
//! E40-13/16 factory): hand-rolled `127.0.0.1:0` stub HTTP
//! server (precedent `hermes_gateway.rs`), `HttpGitHubRead`
//! constructed directly against it. Zero external network;
//! the only port bound is the OS-assigned port 0.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use paperclip_server::services::skill_github_http::{
    GITHUB_API_BODY_CAP, HttpGitHubRead, SharedGitHubDeps, production_skill_scan_readers,
};
use paperclip_server::services::skill_scan::{
    AccountList, GitHubRead, OpenSnapshotInput, ScanError, ScannedSkillSource, SnapshotOptions,
    encode_uri_component,
};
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

type Responder = Arc<dyn Fn(&str) -> (u16, Vec<(String, String)>, String) + Send + Sync>;

async fn handle_connection(
    mut socket: tokio::net::TcpStream,
    respond: Responder,
    recorded: Arc<Mutex<Vec<Recorded>>>,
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
        method: method.clone(),
        path: path.clone(),
        headers,
    });
    let (status, extra, body) = respond(&path);
    let mut response = format!("HTTP/1.1 {status} X\r\n");
    for (name, value) in &extra {
        response.push_str(&format!("{name}: {value}\r\n"));
    }
    response.push_str(&format!(
        "content-length: {}\r\nconnection: close\r\n\r\n{body}",
        body.len()
    ));
    let _ = socket.write_all(response.as_bytes()).await;
    let _ = socket.shutdown().await;
}

async fn spawn_stub(respond: Responder) -> (String, Arc<Mutex<Vec<Recorded>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let recorded = Arc::new(Mutex::new(Vec::new()));
    let recorded_writer = Arc::clone(&recorded);
    tokio::spawn(async move {
        loop {
            let Ok((socket, _)) = listener.accept().await else {
                return;
            };
            let recorded = Arc::clone(&recorded_writer);
            let respond = Arc::clone(&respond);
            tokio::spawn(handle_connection(socket, respond, recorded));
        }
    });
    (format!("http://127.0.0.1:{port}"), recorded)
}

fn fixed(status: u16, headers: Vec<(String, String)>, body: &str) -> Responder {
    let body = body.to_string();
    Arc::new(move |_path| (status, headers.clone(), body.clone()))
}

fn cancel() -> CancellationToken {
    CancellationToken::new()
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

/// IMF-fixdate formatter for stub `retry-after` date values.
fn format_http_date(epoch_secs: u64) -> String {
    let days = (epoch_secs / 86_400) as i64;
    let sod = epoch_secs % 86_400;
    let (y, m, d) = civil_from_days(days);
    let weekdays = ["Thu", "Fri", "Sat", "Sun", "Mon", "Tue", "Wed"];
    let months = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    format!(
        "{}, {:02} {} {:04} {:02}:{:02}:{:02} GMT",
        weekdays[days.rem_euclid(7) as usize],
        d,
        months[(m - 1) as usize],
        y,
        sod / 3_600,
        (sod % 3_600) / 60,
        sod % 60
    )
}

fn civil_from_days(z_in: i64) -> (i64, u32, u32) {
    let z = z_in + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

#[tokio::test]
async fn ok_json_pass_through_headers_and_identity() {
    let (base, recorded) = spawn_stub(fixed(
        200,
        vec![("content-type".into(), "application/json".into())],
        r#"{"full_name":"o/r"}"#,
    ))
    .await;
    let reader = HttpGitHubRead::new(base, Some("tok123".to_string()));
    let value = reader.api_path("/repos/o/r", &cancel()).await.unwrap();
    assert_eq!(value, json!({"full_name": "o/r"}));
    assert_eq!(reader.connection_id(), None);
    assert_eq!(reader.grant_id(), None);
    let recorded = recorded.lock().unwrap();
    assert_eq!(recorded.len(), 1);
    assert_eq!(recorded[0].method, "GET");
    assert_eq!(recorded[0].path, "/repos/o/r");
    assert_eq!(
        recorded[0].headers.get("accept").map(String::as_str),
        Some("application/vnd.github+json")
    );
    assert_eq!(
        recorded[0]
            .headers
            .get("x-github-api-version")
            .map(String::as_str),
        Some("2022-11-28")
    );
    assert_eq!(
        recorded[0].headers.get("authorization").map(String::as_str),
        Some("Bearer tok123")
    );
}

#[tokio::test]
async fn authorization_present_iff_token_set_and_trimmed() {
    for (token, expect_header) in [
        (None, false),
        (Some("   ".to_string()), false),
        (Some("  tok  ".to_string()), true),
    ] {
        let (base, recorded) = spawn_stub(fixed(200, vec![], r#"{}"#)).await;
        let reader = HttpGitHubRead::new(base, token);
        reader.api_path("/repos/o/r", &cancel()).await.unwrap();
        let recorded = recorded.lock().unwrap();
        assert_eq!(
            recorded[0].headers.contains_key("authorization"),
            expect_header
        );
        if expect_header {
            assert_eq!(
                recorded[0].headers.get("authorization").map(String::as_str),
                Some("Bearer tok")
            );
        }
    }
}

#[tokio::test]
async fn path_segments_percent_encoded_per_segment() {
    let (base, recorded) = spawn_stub(fixed(200, vec![], r#"{}"#)).await;
    // One trailing slash on the base is stripped (E40-1).
    let reader = HttpGitHubRead::new(format!("{base}/api/v3/"), None);
    // Scan-core shape: ref pre-encoded by encode_uri_component.
    let pre_encoded = format!("/repos/o/r/commits/{}", encode_uri_component("feat/x y?"));
    reader.api_path(&pre_encoded, &cancel()).await.unwrap();
    // Raw decoded segment (route-probe shape): re-encoded.
    reader
        .api_path("/repos/o/r/commits/a b?c", &cancel())
        .await
        .unwrap();
    let recorded = recorded.lock().unwrap();
    assert_eq!(recorded.len(), 2);
    assert_eq!(
        recorded[0].path,
        "/api/v3/repos/o/r/commits/feat%2Fx%20y%3F"
    );
    assert_eq!(recorded[1].path, "/api/v3/repos/o/r/commits/a%20b%3Fc");
}

/// A list has pages, and GitHub says when another follows.
#[tokio::test]
async fn the_page_of_a_list_is_asked_for() {
    let next =
        "<https://api.test/x?page=2>; rel=\"next\", <https://api.test/x?page=9>; rel=\"last\"";
    for (link, more) in [
        (Some(next), true),
        (Some("<https://api.test/x?page=1>; rel=\"prev\""), false),
        (None, false),
    ] {
        let headers = link.map(|link| ("link".to_owned(), link.to_owned()));
        let answer = fixed(200, headers.into_iter().collect(), "[]");
        let (base, recorded) = spawn_stub(answer).await;
        let reader = HttpGitHubRead::new(format!("{base}/api/v3"), None);
        let branches = "/repos/o/r/branches?per_page=100&page=1";
        reader.api_path(branches, &cancel()).await.unwrap();
        let list = AccountList::OfInstallation(7);
        let page = reader.account_page(list, 3, &cancel()).await.unwrap();
        assert_eq!(page, (json!([]), more));
        let recorded = recorded.lock().unwrap();
        assert_eq!(recorded[0].path, format!("/api/v3{branches}"));
        assert_eq!(
            recorded[1].path,
            "/api/v3/user/installations/7/repositories?per_page=100&page=3"
        );
    }
}

#[tokio::test]
async fn invalid_bases_fail_without_sending_credentials_or_revealing_the_base() {
    let (base, requests) = spawn_stub(fixed(200, vec![], "{}")).await;
    for invalid in [
        format!("{base}/api?key=fake-private"),
        format!("{base}/api#fake-private"),
        base.replacen("http://", "http://example:fake-private@", 1),
        "file:///fake-private".to_string(),
    ] {
        let reader = HttpGitHubRead::new(invalid, Some("fake-token".to_string()));
        assert!(!format!("{reader:?}").contains("fake-private"));
        assert!(matches!(
            reader.api_path("/repos/o/r", &cancel()).await,
            Err(ScanError::Provider(message)) if message == "GitHub request failed. Try again."
        ));
    }
    assert!(requests.lock().unwrap().is_empty());
}

#[tokio::test]
async fn redirect_does_not_send_a_request_to_the_target() {
    let (target, target_requests) = spawn_stub(fixed(200, vec![], "{}")).await;
    let (base, initial_requests) =
        spawn_stub(fixed(302, vec![("Location".into(), target)], "")).await;
    let reader = HttpGitHubRead::new(base, Some("fake-token".to_string()));
    assert!(matches!(
        reader.api_path("/repos/o/r", &cancel()).await,
        Err(ScanError::Http { status: 302, .. })
    ));
    assert_eq!(initial_requests.lock().unwrap().len(), 1);
    assert!(target_requests.lock().unwrap().is_empty());
}

#[tokio::test]
async fn path_guards_send_no_request() {
    let (base, recorded) = spawn_stub(fixed(200, vec![], r#"{}"#)).await;
    let reader = HttpGitHubRead::new(base, None);
    for path in [
        "/users/o",
        "//repos/o/r",
        "/repos/o/r://x",
        "/repos/o/r/commits/%2E%2E",
        "/repos/../r/commits/x",
        "/repos/o%20x/r",
        "/repos/o/r/commits/%zz",
        "repos/o/r",
    ] {
        match reader.api_path(path, &cancel()).await {
            Err(ScanError::Unprocessable(msg)) => {
                assert_eq!(msg, "Invalid GitHub repository request.", "path {path}")
            }
            other => panic!("expected Unprocessable for {path}, got {other:?}"),
        }
    }
    assert!(recorded.lock().unwrap().is_empty());
}

async fn error_for(status: u16, headers: Vec<(String, String)>, path: &str) -> ScanError {
    let (base, _recorded) = spawn_stub(fixed(status, headers, "{}")).await;
    let reader = HttpGitHubRead::new(base, None);
    reader
        .api_path(path, &cancel())
        .await
        .expect_err("non-2xx must error")
}

#[tokio::test]
async fn status_mapping_verbatim_messages() {
    // 404 -> NotFound
    let err = error_for(404, vec![], "/repos/o/r").await;
    assert!(
        matches!(&err, ScanError::Http { status: 404, message, .. } if message == "Repository, branch, or file is unavailable. Check the URL and GitHub repository access.")
    );
    // 401/403 not limited -> denied
    for status in [401, 403] {
        let err = error_for(status, vec![], "/repos/o/r").await;
        assert!(
            matches!(&err, ScanError::Http { status: got, message, .. } if *got == status && message == "GitHub denied repository access. Reconnect GitHub or choose an authorized connection."),
            "status {status}: {err:?}"
        );
    }
    // 422 on the commits path -> ref-unavailable (curly apostrophe)
    let err = error_for(422, vec![], "/repos/o/r/commits/main").await;
    assert!(
        matches!(&err, ScanError::Http { status: 422, code, message, .. } if code == "skill_source_ref_unavailable" && message == "The tracked GitHub branch or revision is unavailable. Use the repository’s default branch or update its configured ref."),
        "{err:?}"
    );
    // 422 elsewhere, 500, 302 -> generic
    for (status, path) in [
        (422, "/repos/o/r"),
        (500, "/repos/o/r"),
        (302, "/repos/o/r"),
    ] {
        let headers = if status == 302 {
            vec![(
                "location".to_string(),
                "http://127.0.0.1/elsewhere".to_string(),
            )]
        } else {
            vec![]
        };
        let err = error_for(status, headers, path).await;
        assert!(
            matches!(&err, ScanError::Http { status: got, message, .. } if *got == status && message == "GitHub could not complete the read. Try again."),
            "status {status}: {err:?}"
        );
    }
}

async fn limited_for(headers: Vec<(String, String)>) -> (String, u64) {
    let err = error_for(429, headers, "/repos/o/r").await;
    match err {
        ScanError::Http {
            status: 429,
            code,
            message,
            retry_after_ms: Some(retry),
        } => (message, {
            assert_eq!(code, "skill_source_github_rate_limited");
            u64::try_from(retry).unwrap().div_ceil(1000)
        }),
        other => panic!("expected a rate limit, got {other:?}"),
    }
}

#[tokio::test]
async fn rate_limited_retry_parsing() {
    // retry-after digits -> seconds verbatim.
    let (msg, retry) = limited_for(vec![("retry-after".into(), "120".into())]).await;
    assert_eq!(
        msg,
        "GitHub request limit reached. Try again after the limit resets or use another GitHub connection."
    );
    assert_eq!(retry, 120);

    // No usable value -> 60s default.
    let (_, retry) = limited_for(vec![]).await;
    assert_eq!(retry, 60);

    // retry-after HTTP-date -> date minus now.
    let date = format_http_date(now_secs() + 90);
    let (_, retry) = limited_for(vec![("retry-after".into(), date)]).await;
    assert!((80..=95).contains(&retry), "retry {retry}");

    // Unparseable retry-after falls through to x-ratelimit-reset.
    let reset = (now_secs() + 180).to_string();
    let (_, retry) = limited_for(vec![
        ("retry-after".into(), "not-a-date".into()),
        ("x-ratelimit-reset".into(), reset),
    ])
    .await;
    assert!((170..=185).contains(&retry), "retry {retry}");

    // 403 + x-ratelimit-remaining: 0 + reset -> limited.
    let reset = (now_secs() + 180).to_string();
    let (base, _recorded) = spawn_stub(fixed(
        403,
        vec![
            ("x-ratelimit-remaining".into(), "0".into()),
            ("x-ratelimit-reset".into(), reset),
        ],
        "{}",
    ))
    .await;
    let reader = HttpGitHubRead::new(base, None);
    match reader.api_path("/repos/o/r", &cancel()).await {
        Err(ScanError::Http {
            code,
            retry_after_ms: Some(retry),
            ..
        }) => {
            assert_eq!(code, "skill_source_github_rate_limited");
            assert!((170_000..=185_000).contains(&retry), "{retry}");
        }
        other => panic!("expected a rate limit, got {other:?}"),
    }
}

#[tokio::test]
async fn malformed_rate_limit_headers_keep_the_fixed_response() {
    let (msg, retry) = limited_for(vec![
        (
            "retry-after".into(),
            "Sun, 06 Nov 9223372036854775807 08:49:37 GMT".into(),
        ),
        ("x-ratelimit-reset".into(), "-1e100".into()),
    ])
    .await;
    assert!(msg.starts_with("GitHub request limit reached."));
    assert_eq!(retry, 60);
}

#[tokio::test]
async fn transport_and_shape_failures_are_sanitized_provider() {
    // Non-JSON 200 -> Provider.
    let (base, _recorded) = spawn_stub(fixed(200, vec![], "not json")).await;
    let reader = HttpGitHubRead::new(base, Some("sekret-token-xyz".to_string()));
    let err = reader.api_path("/repos/o/r", &cancel()).await.unwrap_err();
    assert!(
        matches!(&err, ScanError::Provider(m) if m == "GitHub request failed. Try again."),
        "{err:?}"
    );
    assert_no_token(&err);

    // Over-cap 200 body -> Provider.
    let big = "x".repeat(GITHUB_API_BODY_CAP + 1);
    let (base, _recorded) = spawn_stub(fixed(200, vec![], &big)).await;
    let reader = HttpGitHubRead::new(base, Some("sekret-token-xyz".to_string()));
    let err = reader.api_path("/repos/o/r", &cancel()).await.unwrap_err();
    assert!(
        matches!(&err, ScanError::Provider(m) if m == "GitHub request failed. Try again."),
        "{err:?}"
    );
    assert_no_token(&err);

    // Connect to a closed port -> Provider (transport), no leak.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    let reader = HttpGitHubRead::new(
        format!("http://127.0.0.1:{port}"),
        Some("sekret-token-xyz".to_string()),
    );
    let err = reader.api_path("/repos/o/r", &cancel()).await.unwrap_err();
    assert!(
        matches!(&err, ScanError::Provider(m) if m == "GitHub request failed. Try again."),
        "{err:?}"
    );
    assert_no_token(&err);
}

fn assert_no_token(err: &ScanError) {
    let rendered = format!("{err} {err:?}");
    assert!(
        !rendered.contains("sekret-token-xyz"),
        "token leaked into error: {rendered}"
    );
}

#[tokio::test]
async fn token_absent_from_status_errors() {
    for status in [401, 404, 422, 500] {
        let (base, _recorded) = spawn_stub(fixed(status, vec![], "{}")).await;
        let reader = HttpGitHubRead::new(base, Some("sekret-token-xyz".to_string()));
        let err = reader
            .api_path("/repos/o/r/commits/main", &cancel())
            .await
            .unwrap_err();
        assert_no_token(&err);
    }
}

#[tokio::test]
async fn pre_cancelled_sends_no_request() {
    let (base, recorded) = spawn_stub(fixed(200, vec![], r#"{}"#)).await;
    let reader = HttpGitHubRead::new(base, None);
    let token = CancellationToken::new();
    token.cancel();
    let err = reader.api_path("/repos/o/r", &token).await.unwrap_err();
    assert!(matches!(err, ScanError::Cancelled));
    assert!(recorded.lock().unwrap().is_empty());
}

#[tokio::test]
async fn production_factory_readers_hit_stub() {
    let (base, recorded) = spawn_stub(fixed(200, vec![], r#"{"ok":true}"#)).await;
    let readers = production_skill_scan_readers(&base, Some("factory-tok"));
    let value = readers
        .github
        .api_path("/repos/o/r", &cancel())
        .await
        .unwrap();
    assert_eq!(value, json!({"ok": true}));
    {
        let recorded = recorded.lock().unwrap();
        assert_eq!(recorded[0].path, "/repos/o/r");
        assert_eq!(
            recorded[0].headers.get("authorization").map(String::as_str),
            Some("Bearer factory-tok")
        );
    }
    // The audit delegate rides along in the same bundle (E40-16).
    let findings = readers.audit.audit(&[], false).await;
    assert!(findings.is_empty());
}

/// Post-wedge probe (F1): a fresh `with_scan` must acquire
/// the sentinel permit and run its op (which returns
/// `Cancelled` here). A wedged slot instead fails acquire
/// with `TooManyRequests` before the op ever runs.
async fn assert_second_scan_acquires(reader: &HttpGitHubRead) {
    let op: futures::future::BoxFuture<'static, Result<ScannedSkillSource, ScanError>> =
        Box::pin(async { Err(ScanError::Cancelled) });
    match reader.with_scan(op).await {
        Err(ScanError::Cancelled) => {}
        Err(other) => panic!("second with_scan must run its op, got error {other:?}"),
        Ok(_) => panic!("second with_scan op must return Cancelled"),
    }
}

#[tokio::test]
async fn with_scan_future_drop_releases_sentinel_permit() {
    let reader = Arc::new(HttpGitHubRead::new("http://127.0.0.1:1".to_string(), None));
    let started = Arc::new(tokio::sync::Notify::new());
    let started_signal = Arc::clone(&started);
    let spawned_reader = Arc::clone(&reader);
    let handle = tokio::spawn(async move {
        let op: futures::future::BoxFuture<'static, Result<ScannedSkillSource, ScanError>> =
            Box::pin(async move {
                started_signal.notify_one();
                std::future::pending::<Result<ScannedSkillSource, ScanError>>().await
            });
        spawned_reader.with_scan(op).await
    });
    // The op is running, so the permit is acquired and the
    // slot holds it; dropping the task drops the with_scan
    // future mid-op (client-disconnect shape).
    started.notified().await;
    handle.abort();
    assert!(handle.await.is_err(), "aborted task must not complete");
    assert_second_scan_acquires(&reader).await;
}

#[tokio::test]
async fn with_scan_op_panic_releases_sentinel_permit() {
    let reader = Arc::new(HttpGitHubRead::new("http://127.0.0.1:1".to_string(), None));
    let spawned_reader = Arc::clone(&reader);
    let handle = tokio::spawn(async move {
        let op: futures::future::BoxFuture<'static, Result<ScannedSkillSource, ScanError>> =
            Box::pin(async move { panic!("scan op boom") });
        spawned_reader.with_scan(op).await
    });
    assert!(
        handle.await.is_err(),
        "panicking task must join as an error"
    );
    assert_second_scan_acquires(&reader).await;
}

#[tokio::test]
async fn anonymous_probe_cannot_borrow_another_callers_permit() {
    let shared = SharedGitHubDeps::new();
    let reader = |company: &str, caller: &str| {
        HttpGitHubRead::new_with_shared(
            "invalid-api-base".into(),
            None,
            None,
            None,
            company.into(),
            caller.into(),
            shared.clone(),
        )
    };
    let first = reader("company-a", "caller-a");
    let other = reader("company-b", "caller-b");
    let _other_permit = shared.limiter.acquire("company-b", "caller-b").unwrap();

    let result = first
        .with_scan(Box::pin(async {
            let err = other.api_path("/repos/o/r", &cancel()).await.unwrap_err();
            assert!(matches!(err, ScanError::TooManyRequests { .. }), "{err:?}");
            let err = other
                .open_snapshot(
                    OpenSnapshotInput {
                        repository_url: "invalid-repository".into(),
                        ref_: "main".into(),
                        commit_sha: None,
                    },
                    SnapshotOptions {
                        cancel: cancel(),
                        on_download: None,
                    },
                )
                .await
                .err()
                .expect("snapshot should be limited");
            assert!(matches!(err, ScanError::TooManyRequests { .. }), "{err:?}");
            Err(ScanError::Cancelled)
        }))
        .await;
    assert!(matches!(result, Err(ScanError::Cancelled)));
}

#[tokio::test]
async fn independent_open_cannot_borrow_an_active_scan_permit() {
    let reader = HttpGitHubRead::new("http://127.0.0.1:1".to_string(), None);
    let invalid_input = || OpenSnapshotInput {
        repository_url: "invalid-repository".into(),
        ref_: "main".into(),
        commit_sha: None,
    };
    let opts = || SnapshotOptions {
        cancel: cancel(),
        on_download: None,
    };
    let (started, running) = tokio::sync::oneshot::channel();
    let (finish, finished) = tokio::sync::oneshot::channel();
    let scan = reader.with_scan(Box::pin(async {
        assert!(matches!(
            reader.open_snapshot(invalid_input(), opts()).await,
            Err(ScanError::Unprocessable(_))
        ));
        started.send(()).unwrap();
        finished.await.unwrap();
        Err(ScanError::Cancelled)
    }));
    let independent = async {
        running.await.unwrap();
        assert!(matches!(
            reader.open_snapshot(invalid_input(), opts()).await,
            Err(ScanError::TooManyRequests {
                retry_after_seconds: 5,
                ..
            })
        ));
        finish.send(()).unwrap();
    };
    let (result, ()) = tokio::join!(scan, independent);
    assert!(matches!(result, Err(ScanError::Cancelled)));
    assert_second_scan_acquires(&reader).await;
}
