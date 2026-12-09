//! Integration tests for `paperclipai mcp` (Phase 4 contract section 4.6).
//!
//! Drives the real binary as a subprocess over stdio JSON-RPC against a
//! `127.0.0.1:0` stub REST server that captures method/path/headers/body.
//! No test binds 3100/10000 or follows env proxies (the `Client` is
//! already no-proxy); the API key value used here is a throwaway test
//! secret asserted absent from all stdout tool errors.

use std::collections::BTreeSet;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};

const TEST_KEY: &str = "mcp-test-key-never-logged";
const TEST_RUN_ID: &str = "run-42";
const TEST_COMPANY: &str = "company-env";

#[derive(Debug, Clone)]
struct Recorded {
    method: String,
    path: String,
    authorization: Option<String>,
    run_id: Option<String>,
    body: String,
}

fn bin_path() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_paperclipai"))
}

fn temp_home(tag: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let dir = std::env::temp_dir().join(format!(
        "paperclip-mcp-test-{tag}-{}-{nanos}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).expect("create temp home");
    dir
}

/// Stub REST server on an ephemeral loopback port. Records every request
/// and answers from a fixed table; unknown `missing-*` paths get a 404.
fn spawn_stub() -> (u16, Arc<Mutex<Vec<Recorded>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind stub on 127.0.0.1:0");
    let port = listener.local_addr().expect("stub addr").port();
    let recorded: Arc<Mutex<Vec<Recorded>>> = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&recorded);
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let sink = Arc::clone(&sink);
            std::thread::spawn(move || handle_stub(&mut stream, &sink));
        }
    });
    (port, recorded)
}

fn handle_stub(stream: &mut std::net::TcpStream, sink: &Arc<Mutex<Vec<Recorded>>>) {
    let mut reader = BufReader::new(stream.try_clone().expect("clone stub stream"));
    let mut first_line = String::new();
    if reader.read_line(&mut first_line).is_err() {
        return;
    }
    let mut parts = first_line.split_whitespace();
    let method = parts.next().unwrap_or_default().to_owned();
    let path = parts.next().unwrap_or_default().to_owned();
    let mut authorization = None;
    let mut run_id = None;
    let mut content_length: usize = 0;
    loop {
        let mut line = String::new();
        match reader.read_line(&mut line) {
            Ok(0) | Err(_) => return,
            Ok(_) => {}
        }
        let trimmed = line.trim_end();
        if trimmed.is_empty() {
            break;
        }
        if let Some((name, value)) = trimmed.split_once(':') {
            let value = value.trim().to_owned();
            match name.trim().to_ascii_lowercase().as_str() {
                "authorization" => authorization = Some(value),
                "x-paperclip-run-id" => run_id = Some(value),
                "content-length" => content_length = value.parse().unwrap_or(0),
                _ => {}
            }
        }
    }
    let mut body_bytes = vec![0u8; content_length];
    let _ = reader.read_exact(&mut body_bytes);
    let body = String::from_utf8_lossy(&body_bytes).into_owned();
    sink.lock().expect("record lock").push(Recorded {
        method: method.clone(),
        path: path.clone(),
        authorization,
        run_id,
        body: body.clone(),
    });

    let (status, payload): (u16, Value) = if path.contains("missing-") {
        (404, json!({"error": "no such issue"}))
    } else if method == "POST" && path.ends_with("/issues") {
        let echoed: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
        (201, json!({"id": "issue-new", "echo": echoed}))
    } else if path == "/api/agents/me" {
        (200, json!({"id": "agent-me", "name": "Me"}))
    } else {
        (200, json!({"ok": true, "path": path}))
    };
    let payload_text = payload.to_string();
    let response = format!(
        "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{payload_text}",
        payload_text.len()
    );
    let _ = stream.write_all(response.as_bytes());
    let _ = stream.flush();
}

fn mcp_command(home: &Path, port: u16) -> Command {
    let mut cmd = Command::new(bin_path());
    cmd.arg("mcp")
        .env("PAPERCLIP_HOME", home)
        .env("PAPERCLIP_API_URL", format!("http://127.0.0.1:{port}"))
        .env("PAPERCLIP_API_KEY", TEST_KEY)
        .env("PAPERCLIP_COMPANY_ID", TEST_COMPANY)
        .env("PAPERCLIP_RUN_ID", TEST_RUN_ID)
        .env_remove("PAPERCLIP_AGENT_ID")
        .env_remove("http_proxy")
        .env_remove("https_proxy")
        .env_remove("HTTP_PROXY")
        .env_remove("HTTPS_PROXY")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    cmd
}

fn rpc_line(value: Value) -> String {
    format!("{value}\n")
}

fn tool_call(id: u64, name: &str, arguments: Value) -> String {
    rpc_line(json!({
        "jsonrpc": "2.0", "id": id, "method": "tools/call",
        "params": {"name": name, "arguments": arguments}
    }))
}

fn by_id(messages: &[Value], id: u64) -> &Value {
    messages
        .iter()
        .find(|m| m.get("id").and_then(Value::as_u64) == Some(id))
        .unwrap_or_else(|| panic!("no response for id {id} in {messages:?}"))
}

fn content_text(result: &Value) -> String {
    result["content"][0]["text"]
        .as_str()
        .unwrap_or_else(|| panic!("tool result missing text content: {result}"))
        .to_owned()
}

#[test]
fn mcp_stdio_handshake_tools_and_forwarding() {
    let (port, recorded) = spawn_stub();
    let home = temp_home("session");

    let mut input = String::new();
    input.push_str(&rpc_line(json!({
        "jsonrpc": "2.0", "id": 1, "method": "initialize",
        "params": {
            "protocolVersion": "2025-03-26",
            "capabilities": {},
            "clientInfo": {"name": "mcp-test", "version": "0"}
        }
    })));
    input.push_str(&rpc_line(json!({
        "jsonrpc": "2.0", "method": "notifications/initialized"
    })));
    input.push_str(&rpc_line(json!({
        "jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {}
    })));
    input.push_str(&tool_call(3, "paperclipMe", json!({})));
    input.push_str(&tool_call(
        4,
        "paperclipListIssues",
        json!({"status": "open", "q": "hello world", "includeRoutineExecutions": true}),
    ));
    input.push_str(&tool_call(
        5,
        "paperclipCreateIssue",
        json!({"title": "New thing", "companyId": "company-call", "priority": "high"}),
    ));
    input.push_str(&tool_call(
        6,
        "paperclipGetIssue",
        json!({"issueId": "missing-1"}),
    ));
    input.push_str(&tool_call(7, "paperclipListAgents", json!({})));
    input.push_str(&tool_call(
        8,
        "paperclipListComments",
        json!({"issueId": "issue-9", "order": "asc", "limit": 25}),
    ));

    let mut child = mcp_command(&home, port)
        .spawn()
        .expect("spawn paperclipai mcp");
    child
        .stdin
        .as_mut()
        .expect("child stdin")
        .write_all(input.as_bytes())
        .expect("write MCP input");
    let output = child.wait_with_output().expect("wait for mcp server");
    assert!(
        output.status.success(),
        "mcp server must exit 0 on stdin EOF; stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );

    let stdout_text = String::from_utf8_lossy(&output.stdout).into_owned();
    assert!(
        !stdout_text.contains(TEST_KEY),
        "stdout must never contain the API key: {stdout_text}"
    );
    let messages: Vec<Value> = stdout_text
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| {
            serde_json::from_str(l)
                .unwrap_or_else(|e| panic!("stdout line is not JSON-RPC: {e}: {l}"))
        })
        .collect();

    // initialize handshake fields.
    let init = by_id(&messages, 1);
    assert!(
        init["result"]["protocolVersion"].is_string(),
        "initialize result must carry protocolVersion: {init}"
    );
    assert_eq!(init["result"]["serverInfo"]["name"], "paperclip");
    assert!(
        init["result"]["capabilities"]["tools"].is_object(),
        "initialize must advertise tools capability: {init}"
    );

    // tools/list: exactly the 14 tranche-1 names (contract 4.5).
    let listed = by_id(&messages, 2);
    let names: BTreeSet<String> = listed["result"]["tools"]
        .as_array()
        .expect("tools array")
        .iter()
        .map(|t| t["name"].as_str().expect("tool name").to_owned())
        .collect();
    let expected: BTreeSet<String> = [
        "paperclipMe",
        "paperclipListAgents",
        "paperclipGetAgent",
        "paperclipListIssues",
        "paperclipGetIssue",
        "paperclipListComments",
        "paperclipGetComment",
        "paperclipListProjects",
        "paperclipGetProject",
        "paperclipListGoals",
        "paperclipGetGoal",
        "paperclipListApprovals",
        "paperclipGetApproval",
        "paperclipCreateIssue",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    assert_eq!(names, expected, "tools/list must return exactly tranche 1");
    // Advertised schemas use upstream camelCase parameter names.
    let list_issues_tool = listed["result"]["tools"]
        .as_array()
        .expect("tools array")
        .iter()
        .find(|t| t["name"] == "paperclipListIssues")
        .expect("paperclipListIssues advertised");
    let props = &list_issues_tool["inputSchema"]["properties"];
    for key in ["companyId", "status", "assigneeAgentId", "q"] {
        assert!(
            props.get(key).is_some(),
            "inputSchema must expose {key}: {props}"
        );
    }

    // paperclipMe forwards GET /api/agents/me and returns the stub body.
    let me = by_id(&messages, 3);
    let me_value: Value =
        serde_json::from_str(&content_text(&me["result"])).expect("paperclipMe text is JSON");
    assert_eq!(me_value["id"], "agent-me");

    // Stub 4xx surfaces as a tool error, not success JSON (id 6).
    let missing = by_id(&messages, 6);
    assert_eq!(
        missing["result"]["isError"],
        Value::Bool(true),
        "404 from REST must be a tool error: {missing}"
    );
    let missing_text = content_text(&missing["result"]);
    assert!(
        missing_text.contains("404"),
        "error text carries status: {missing_text}"
    );
    assert!(
        missing_text.contains("no such issue"),
        "error text carries body: {missing_text}"
    );

    let requests = recorded.lock().expect("record lock").clone();

    let me_req = requests
        .iter()
        .find(|r| r.path == "/api/agents/me")
        .expect("stub saw GET /api/agents/me");
    assert_eq!(me_req.method, "GET");
    assert_eq!(me_req.authorization, Some(format!("Bearer {TEST_KEY}")));
    assert_eq!(me_req.run_id.as_deref(), Some(TEST_RUN_ID));

    let issues_req = requests
        .iter()
        .find(|r| r.path.starts_with("/api/companies/company-env/issues"))
        .expect("stub saw list-issues with env company");
    assert_eq!(issues_req.method, "GET");
    assert!(
        issues_req.path.contains("status=open"),
        "path: {}",
        issues_req.path
    );
    assert!(
        issues_req.path.contains("q=hello%20world"),
        "query values percent-encoded: {}",
        issues_req.path
    );
    assert!(
        issues_req.path.contains("includeRoutineExecutions=true"),
        "bool filter forwarded: {}",
        issues_req.path
    );

    let create_req = requests
        .iter()
        .find(|r| r.method == "POST" && r.path == "/api/companies/company-call/issues")
        .expect("stub saw create-issue with per-call company");
    let create_body: Value = serde_json::from_str(&create_req.body).expect("create body JSON");
    assert_eq!(
        create_body,
        json!({"title": "New thing", "priority": "high"}),
        "companyId stripped, caller body verbatim"
    );
    assert_eq!(create_req.run_id.as_deref(), Some(TEST_RUN_ID));

    let agents_req = requests
        .iter()
        .find(|r| r.path == "/api/companies/company-env/agents")
        .expect("stub saw list-agents with env company");
    assert_eq!(agents_req.method, "GET");

    let comments_req = requests
        .iter()
        .find(|r| r.path.starts_with("/api/issues/issue-9/comments"))
        .expect("stub saw list-comments");
    assert!(
        comments_req.path.contains("order=asc"),
        "path: {}",
        comments_req.path
    );
    assert!(
        comments_req.path.contains("limit=25"),
        "path: {}",
        comments_req.path
    );

    let _ = std::fs::remove_dir_all(&home);
}

#[test]
fn mcp_stdio_missing_config_exits_nonzero_with_empty_stdout() {
    let home = temp_home("missing-config");
    let mut cmd = Command::new(bin_path());
    let output = cmd
        .arg("mcp")
        .env("PAPERCLIP_HOME", &home)
        .env_remove("PAPERCLIP_API_URL")
        .env_remove("PAPERCLIP_API_KEY")
        .env_remove("PAPERCLIP_RUN_ID")
        .env_remove("PAPERCLIP_COMPANY_ID")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .expect("run paperclipai mcp without config");
    assert!(
        !output.status.success(),
        "missing base URL/key must exit nonzero; stdout={}",
        String::from_utf8_lossy(&output.stdout)
    );
    assert!(
        output.stdout.is_empty(),
        "protocol purity: stdout must be empty before handshake; got {:?}",
        String::from_utf8_lossy(&output.stdout)
    );
    let _ = std::fs::remove_dir_all(&home);
}
