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

fn recorded_req<'a>(requests: &'a [Recorded], method: &str, path: &str) -> &'a Recorded {
    requests
        .iter()
        .find(|r| r.method == method && r.path == path)
        .unwrap_or_else(|| panic!("stub saw {method} {path}; saw {requests:?}"))
}

fn recorded_body(req: &Recorded) -> Value {
    serde_json::from_str(&req.body).unwrap_or_else(|e| panic!("body is JSON: {e}: {}", req.body))
}

fn assert_auth_and_run(req: &Recorded) {
    assert_eq!(req.authorization, Some(format!("Bearer {TEST_KEY}")));
    assert_eq!(req.run_id.as_deref(), Some(TEST_RUN_ID));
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
    // Tranche 2 (Phase 5 contract section 4). This session has no
    // PAPERCLIP_AGENT_ID, so id 20 must fail before any request.
    input.push_str(&tool_call(9, "paperclipInboxLite", json!({})));
    input.push_str(&tool_call(
        10,
        "paperclipCreateApproval",
        json!({"companyId": "company-call2", "type": "request_board_approval", "payload": {"reason": "ship"}, "issueIds": ["issue-9"]}),
    ));
    input.push_str(&tool_call(
        11,
        "paperclipCreateApproval",
        json!({"type": "request_board_approval", "payload": {}}),
    ));
    input.push_str(&tool_call(
        12,
        "paperclipApprovalDecision",
        json!({"approvalId": "appr-1", "action": "approve", "decisionNote": "go ahead"}),
    ));
    input.push_str(&tool_call(
        13,
        "paperclipApprovalDecision",
        json!({"approvalId": "appr-2", "action": "reject"}),
    ));
    input.push_str(&tool_call(
        14,
        "paperclipApprovalDecision",
        json!({"approvalId": "appr-3", "action": "requestRevision", "decisionNote": "revise please"}),
    ));
    input.push_str(&tool_call(
        15,
        "paperclipApprovalDecision",
        json!({"approvalId": "appr-4", "action": "resubmit", "payloadJson": "{\"budget\":42}"}),
    ));
    input.push_str(&tool_call(
        16,
        "paperclipApprovalDecision",
        json!({"approvalId": "appr-5", "action": "resubmit", "payloadJson": "  "}),
    ));
    input.push_str(&tool_call(
        17,
        "paperclipApprovalDecision",
        json!({"approvalId": "appr-bad", "action": "resubmit", "payloadJson": "{not json"}),
    ));
    input.push_str(&tool_call(
        18,
        "paperclipCheckoutIssue",
        json!({"issueId": "issue-co", "agentId": "agent-explicit"}),
    ));
    input.push_str(&tool_call(
        19,
        "paperclipCheckoutIssue",
        json!({"issueId": "issue-co2", "agentId": "agent-explicit", "expectedStatuses": ["in_progress"]}),
    ));
    input.push_str(&tool_call(
        20,
        "paperclipCheckoutIssue",
        json!({"issueId": "issue-noagent"}),
    ));
    input.push_str(&tool_call(
        21,
        "paperclipReleaseIssue",
        json!({"issueId": "issue-rel"}),
    ));
    input.push_str(&tool_call(
        22,
        "paperclipAddComment",
        json!({"issueId": "issue-cmt", "body": "hello", "resume": true}),
    ));
    input.push_str(&tool_call(
        23,
        "paperclipUpdateIssue",
        json!({"issueId": "issue-upd", "title": "New title", "status": "in_progress"}),
    ));
    input.push_str(&tool_call(
        24,
        "paperclipUpdateIssue",
        json!({"issueId": "missing-upd", "title": "Nope"}),
    ));
    // Tranche 3 (Phase 6 contract section 5): approval links + comments.
    input.push_str(&tool_call(
        25,
        "paperclipListIssueApprovals",
        json!({"issueId": "issue-la"}),
    ));
    input.push_str(&tool_call(
        26,
        "paperclipLinkIssueApproval",
        json!({"issueId": "issue-la", "approvalId": "appr-link"}),
    ));
    input.push_str(&tool_call(
        27,
        "paperclipUnlinkIssueApproval",
        json!({"issueId": "issue-la", "approvalId": "appr-link"}),
    ));
    input.push_str(&tool_call(
        28,
        "paperclipGetApprovalIssues",
        json!({"approvalId": "appr-link"}),
    ));
    input.push_str(&tool_call(
        29,
        "paperclipListApprovalComments",
        json!({"approvalId": "appr-link"}),
    ));
    input.push_str(&tool_call(
        30,
        "paperclipAddApprovalComment",
        json!({"approvalId": "appr-link", "body": "looks good"}),
    ));
    // Tranche 4 (Phase 7 contract section 5): documents + interactions.
    input.push_str(&tool_call(
        31,
        "paperclipListDocuments",
        json!({"issueId": "issue-doc", "includeSystem": true}),
    ));
    input.push_str(&tool_call(
        32,
        "paperclipGetDocument",
        json!({"issueId": "issue-doc", "key": "plan"}),
    ));
    input.push_str(&tool_call(
        33,
        "paperclipListDocumentRevisions",
        json!({"issueId": "issue-doc", "key": "plan"}),
    ));
    input.push_str(&tool_call(
        34,
        "paperclipUpsertIssueDocument",
        json!({"issueId": "issue-doc", "key": "plan", "body": "# Plan", "title": "Plan", "baseRevisionId": "rev-1"}),
    ));
    input.push_str(&tool_call(
        35,
        "paperclipUpsertIssueDocument",
        json!({"issueId": "issue-doc", "key": "guide", "format": "markdown", "body": "g"}),
    ));
    input.push_str(&tool_call(
        36,
        "paperclipRestoreIssueDocumentRevision",
        json!({"issueId": "issue-doc", "key": "plan", "revisionId": "rev-1"}),
    ));
    input.push_str(&tool_call(
        37,
        "paperclipSuggestTasks",
        json!({"issueId": "issue-int", "idempotencyKey": "k1", "payload": {"version": 1, "tasks": [{"clientKey": "t1", "title": "Do it"}]}}),
    ));
    input.push_str(&tool_call(
        38,
        "paperclipAskUserQuestions",
        json!({"issueId": "issue-int", "payload": {"version": 1, "questions": [{"id": "q1", "prompt": "?", "selectionMode": "single", "options": [{"id": "o1", "label": "Yes"}]}]}}),
    ));
    input.push_str(&tool_call(
        39,
        "paperclipRequestConfirmation",
        json!({"issueId": "issue-int", "resolverPolicy": "human_only", "addresseeUserId": "user-7", "payload": {"version": 1, "prompt": "Ship?"}}),
    ));
    input.push_str(&tool_call(
        40,
        "paperclipRequestCheckboxConfirmation",
        json!({"issueId": "issue-int", "continuationPolicy": "none", "payload": {"version": 1, "prompt": "Pick", "options": [{"id": "a", "label": "A"}]}}),
    ));
    // Tranche 5 (Phase 8 contract section 3): skills, heartbeat-context,
    // workspace-runtime reads, loud-error control + connection tools.
    input.push_str(&tool_call(41, "paperclipListSkills", json!({})));
    input.push_str(&tool_call(
        42,
        "paperclipGetHeartbeatContext",
        json!({"issueId": "issue-hb"}),
    ));
    input.push_str(&tool_call(
        43,
        "paperclipGetHeartbeatContext",
        json!({"issueId": "issue-hb", "wakeCommentId": "comment-1"}),
    ));
    input.push_str(&tool_call(
        44,
        "paperclipGetIssueWorkspaceRuntime",
        json!({"issueId": "issue-hb"}),
    ));
    input.push_str(&tool_call(
        45,
        "paperclipControlIssueWorkspaceServices",
        json!({"issueId": "issue-hb", "action": "start"}),
    ));
    input.push_str(&tool_call(
        46,
        "connections_search",
        json!({"query": "notion"}),
    ));
    input.push_str(&tool_call(
        47,
        "connection_request",
        json!({"service": "notion", "toolNames": ["search"]}),
    ));
    input.push_str(&tool_call(
        48,
        "paperclipWaitForIssueWorkspaceService",
        json!({"issueId": "issue-hb", "timeoutSeconds": 1}),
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

    // tools/list: exactly the 44 tranche-1+2+3+4+5 names (Phase 8 contract s3).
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
        "paperclipInboxLite",
        "paperclipCreateApproval",
        "paperclipApprovalDecision",
        "paperclipCheckoutIssue",
        "paperclipReleaseIssue",
        "paperclipAddComment",
        "paperclipUpdateIssue",
        "paperclipApiRequest",
        "paperclipListIssueApprovals",
        "paperclipLinkIssueApproval",
        "paperclipUnlinkIssueApproval",
        "paperclipGetApprovalIssues",
        "paperclipListApprovalComments",
        "paperclipAddApprovalComment",
        "paperclipListDocuments",
        "paperclipGetDocument",
        "paperclipListDocumentRevisions",
        "paperclipUpsertIssueDocument",
        "paperclipRestoreIssueDocumentRevision",
        "paperclipSuggestTasks",
        "paperclipAskUserQuestions",
        "paperclipRequestConfirmation",
        "paperclipRequestCheckboxConfirmation",
        "connections_search",
        "connection_request",
        "paperclipListSkills",
        "paperclipGetHeartbeatContext",
        "paperclipGetIssueWorkspaceRuntime",
        "paperclipControlIssueWorkspaceServices",
        "paperclipWaitForIssueWorkspaceService",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    assert_eq!(
        names, expected,
        "tools/list must return exactly tranches 1+2+3+4+5 (44 tools)"
    );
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

    // Tranche-2 pre-request guards: malformed payloadJson (17) and a
    // checkout with no resolvable agentId (20) are tool errors and the
    // stub saw nothing for either.
    for (id, needle) in [(17u64, "payloadJson"), (20u64, "agentId")] {
        let result = by_id(&messages, id);
        assert_eq!(
            result["result"]["isError"],
            Value::Bool(true),
            "id {id} must be a tool error: {result}"
        );
        let text = content_text(&result["result"]);
        assert!(
            text.contains(needle),
            "id {id} error text must mention {needle}: {text}"
        );
    }
    assert!(
        !requests.iter().any(|r| r.path.contains("appr-bad")),
        "malformed payloadJson must send no request: {requests:?}"
    );
    assert!(
        !requests.iter().any(|r| r.path.contains("issue-noagent")),
        "agentId-less checkout must send no request: {requests:?}"
    );

    // PATCH 404 surfaces as a tool error with the real method (id 24).
    let missing_patch = by_id(&messages, 24);
    assert_eq!(missing_patch["result"]["isError"], Value::Bool(true));
    let missing_patch_text = content_text(&missing_patch["result"]);
    assert!(
        missing_patch_text.contains("PATCH") && missing_patch_text.contains("404"),
        "PATCH 404 error text: {missing_patch_text}"
    );

    // paperclipInboxLite -> GET /api/agents/me/inbox-lite (id 9).
    let inbox_req = recorded_req(&requests, "GET", "/api/agents/me/inbox-lite");
    assert_auth_and_run(inbox_req);

    // paperclipCreateApproval: companyId stripped, remainder verbatim
    // (id 10 per-call company, id 11 env-company fallback).
    let create_appr = recorded_req(&requests, "POST", "/api/companies/company-call2/approvals");
    assert_auth_and_run(create_appr);
    assert_eq!(
        recorded_body(create_appr),
        json!({"type": "request_board_approval", "payload": {"reason": "ship"}, "issueIds": ["issue-9"]})
    );
    let create_appr_env = recorded_req(&requests, "POST", "/api/companies/company-env/approvals");
    assert_eq!(
        recorded_body(create_appr_env),
        json!({"type": "request_board_approval", "payload": {}})
    );

    // paperclipApprovalDecision mapping, four ways (ids 12-16).
    let approve = recorded_req(&requests, "POST", "/api/approvals/appr-1/approve");
    assert_auth_and_run(approve);
    assert_eq!(recorded_body(approve), json!({"decisionNote": "go ahead"}));
    let reject = recorded_req(&requests, "POST", "/api/approvals/appr-2/reject");
    assert_eq!(
        recorded_body(reject),
        json!({}),
        "absent decisionNote omits the key"
    );
    let revision = recorded_req(&requests, "POST", "/api/approvals/appr-3/request-revision");
    assert_eq!(
        recorded_body(revision),
        json!({"decisionNote": "revise please"})
    );
    let resubmit = recorded_req(&requests, "POST", "/api/approvals/appr-4/resubmit");
    assert_eq!(recorded_body(resubmit), json!({"payload": {"budget": 42}}));
    let resubmit_blank = recorded_req(&requests, "POST", "/api/approvals/appr-5/resubmit");
    assert_eq!(
        recorded_body(resubmit_blank),
        json!({"payload": {}}),
        "blank payloadJson becomes an empty payload object"
    );

    // paperclipCheckoutIssue: explicit agentId, status defaults (id 18)
    // and caller-provided statuses verbatim (id 19).
    let checkout = recorded_req(&requests, "POST", "/api/issues/issue-co/checkout");
    assert_auth_and_run(checkout);
    assert_eq!(
        recorded_body(checkout),
        json!({"agentId": "agent-explicit", "expectedStatuses": ["todo", "backlog", "blocked"]})
    );
    let checkout_statuses = recorded_req(&requests, "POST", "/api/issues/issue-co2/checkout");
    assert_eq!(
        recorded_body(checkout_statuses),
        json!({"agentId": "agent-explicit", "expectedStatuses": ["in_progress"]})
    );

    // paperclipReleaseIssue posts an empty object (id 21).
    let release = recorded_req(&requests, "POST", "/api/issues/issue-rel/release");
    assert_auth_and_run(release);
    assert_eq!(recorded_body(release), json!({}));

    // paperclipAddComment: issueId stripped, remainder verbatim (id 22).
    let comment = recorded_req(&requests, "POST", "/api/issues/issue-cmt/comments");
    assert_auth_and_run(comment);
    assert_eq!(
        recorded_body(comment),
        json!({"body": "hello", "resume": true})
    );

    // paperclipUpdateIssue sends PATCH with the remainder verbatim
    // (ids 23-24).
    let update = recorded_req(&requests, "PATCH", "/api/issues/issue-upd");
    assert_auth_and_run(update);
    assert_eq!(
        recorded_body(update),
        json!({"title": "New title", "status": "in_progress"})
    );
    let _missing_update = recorded_req(&requests, "PATCH", "/api/issues/missing-upd");

    // Tranche 3 forwarding: links + approval comments (ids 25-30).
    let list_links = recorded_req(&requests, "GET", "/api/issues/issue-la/approvals");
    assert_auth_and_run(list_links);
    let link = recorded_req(&requests, "POST", "/api/issues/issue-la/approvals");
    assert_auth_and_run(link);
    assert_eq!(recorded_body(link), json!({"approvalId": "appr-link"}));
    let unlink = recorded_req(
        &requests,
        "DELETE",
        "/api/issues/issue-la/approvals/appr-link",
    );
    assert_auth_and_run(unlink);
    assert_eq!(unlink.body, "", "unlink sends no body");
    let approval_issues = recorded_req(&requests, "GET", "/api/approvals/appr-link/issues");
    assert_auth_and_run(approval_issues);
    let list_comments = recorded_req(&requests, "GET", "/api/approvals/appr-link/comments");
    assert_auth_and_run(list_comments);
    let add_comment = recorded_req(&requests, "POST", "/api/approvals/appr-link/comments");
    assert_auth_and_run(add_comment);
    assert_eq!(recorded_body(add_comment), json!({"body": "looks good"}));

    // Tranche 4 forwarding: documents (ids 31-36) — PUT verb for
    // upsert, format defaulted to markdown, restore posts {}.
    let list_docs = recorded_req(
        &requests,
        "GET",
        "/api/issues/issue-doc/documents?includeSystem=true",
    );
    assert_auth_and_run(list_docs);
    let get_doc = recorded_req(&requests, "GET", "/api/issues/issue-doc/documents/plan");
    assert_auth_and_run(get_doc);
    let list_revs = recorded_req(
        &requests,
        "GET",
        "/api/issues/issue-doc/documents/plan/revisions",
    );
    assert_auth_and_run(list_revs);
    let upsert = recorded_req(&requests, "PUT", "/api/issues/issue-doc/documents/plan");
    assert_auth_and_run(upsert);
    assert_eq!(
        recorded_body(upsert),
        json!({"format": "markdown", "body": "# Plan", "title": "Plan", "baseRevisionId": "rev-1"}),
        "format defaults to markdown; supplied optionals forwarded"
    );
    let upsert_guide = recorded_req(&requests, "PUT", "/api/issues/issue-doc/documents/guide");
    assert_auth_and_run(upsert_guide);
    assert_eq!(
        recorded_body(upsert_guide),
        json!({"format": "markdown", "body": "g"})
    );
    let restore = recorded_req(
        &requests,
        "POST",
        "/api/issues/issue-doc/documents/plan/revisions/rev-1/restore",
    );
    assert_auth_and_run(restore);
    assert_eq!(recorded_body(restore), json!({}));

    // Tranche 4 forwarding: interaction creates (ids 37-40) —
    // kind injected per tool, payload verbatim, supplied optionals
    // forwarded, absent optionals omitted.
    let interaction_req = |kind: &str| {
        requests
            .iter()
            .find(|r| {
                r.method == "POST"
                    && r.path == "/api/issues/issue-int/interactions"
                    && recorded_body(r)["kind"] == json!(kind)
            })
            .unwrap_or_else(|| panic!("stub saw interaction kind {kind}; saw {requests:?}"))
    };
    let suggest = interaction_req("suggest_tasks");
    assert_auth_and_run(suggest);
    assert_eq!(
        recorded_body(suggest),
        json!({
            "kind": "suggest_tasks",
            "idempotencyKey": "k1",
            "payload": {"version": 1, "tasks": [{"clientKey": "t1", "title": "Do it"}]},
        })
    );
    let ask = interaction_req("ask_user_questions");
    assert_auth_and_run(ask);
    assert_eq!(
        recorded_body(ask),
        json!({
            "kind": "ask_user_questions",
            "payload": {"version": 1, "questions": [{"id": "q1", "prompt": "?", "selectionMode": "single", "options": [{"id": "o1", "label": "Yes"}]}]},
        })
    );
    let confirmation = interaction_req("request_confirmation");
    assert_auth_and_run(confirmation);
    assert_eq!(
        recorded_body(confirmation),
        json!({
            "kind": "request_confirmation",
            "resolverPolicy": "human_only",
            "addresseeUserId": "user-7",
            "payload": {"version": 1, "prompt": "Ship?"},
        })
    );
    let checkbox = interaction_req("request_checkbox_confirmation");
    assert_auth_and_run(checkbox);
    assert_eq!(
        recorded_body(checkbox),
        json!({
            "kind": "request_checkbox_confirmation",
            "continuationPolicy": "none",
            "payload": {"version": 1, "prompt": "Pick", "options": [{"id": "a", "label": "A"}]},
        })
    );

    // Tranche 5 forwarding (ids 41-48): skills + heartbeat-context
    // reads forward; workspace-runtime extracts context/workspace/
    // runtimeServices; wait polls honestly to its timeout shape;
    // control + connection tools are loud errors with NO stub call.
    let skills_req = recorded_req(&requests, "GET", "/api/companies/company-env/skills");
    assert_auth_and_run(skills_req);

    let hb_req = recorded_req(&requests, "GET", "/api/issues/issue-hb/heartbeat-context");
    assert_auth_and_run(hb_req);
    let hb_wake_req = recorded_req(
        &requests,
        "GET",
        "/api/issues/issue-hb/heartbeat-context?wakeCommentId=comment-1",
    );
    assert_auth_and_run(hb_wake_req);

    // Generic stub body has no currentExecutionWorkspace: workspace
    // null, runtimeServices [] (upstream extraction shape, id 44).
    let runtime = by_id(&messages, 44);
    assert_ne!(
        runtime["result"]["isError"],
        Value::Bool(true),
        "workspace runtime read must succeed: {runtime}"
    );
    let runtime_value: Value =
        serde_json::from_str(&content_text(&runtime["result"])).expect("runtime text is JSON");
    assert_eq!(runtime_value["workspace"], Value::Null, "{runtime_value}");
    assert_eq!(
        runtime_value["runtimeServices"],
        json!([]),
        "{runtime_value}"
    );
    assert_eq!(runtime_value["context"]["ok"], Value::Bool(true));

    // Control (id 45) + connection intents (ids 46-47): loud tool
    // errors, and the stub recorded no request for them.
    for (id, needle) in [
        (
            45,
            "paperclipControlIssueWorkspaceServices is not available",
        ),
        (
            46,
            "available only inside an active Paperclip heartbeat run",
        ),
        (
            47,
            "available only inside an active Paperclip heartbeat run",
        ),
    ] {
        let result = by_id(&messages, id);
        assert_eq!(
            result["result"]["isError"],
            Value::Bool(true),
            "id {id} must be a loud tool error: {result}"
        );
        let text = content_text(&result["result"]);
        assert!(
            text.contains(needle),
            "id {id} error carries {needle:?}: {text}"
        );
    }
    assert!(
        !requests
            .iter()
            .any(|r| r.path.contains("runtime-services") || r.path.contains("connections")),
        "control/connection tools must make no stub call: {requests:?}"
    );

    // Wait (id 48): 1s timeout against a workspace-less stub returns
    // the honest timedOut shape as a success result.
    let wait = by_id(&messages, 48);
    assert_ne!(
        wait["result"]["isError"],
        Value::Bool(true),
        "wait timeout must be an honest success shape: {wait}"
    );
    let wait_value: Value =
        serde_json::from_str(&content_text(&wait["result"])).expect("wait text is JSON");
    assert_eq!(wait_value["timedOut"], Value::Bool(true), "{wait_value}");
    assert_eq!(wait_value["latestWorkspace"], Value::Null, "{wait_value}");
    assert_eq!(
        wait_value["latestRuntimeServices"],
        json!([]),
        "{wait_value}"
    );

    let _ = std::fs::remove_dir_all(&home);
}

#[test]
fn mcp_stdio_checkout_env_agent_fallback() {
    let (port, recorded) = spawn_stub();
    let home = temp_home("checkout-env");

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
    // No agentId param: PAPERCLIP_AGENT_ID supplies it.
    input.push_str(&tool_call(
        2,
        "paperclipCheckoutIssue",
        json!({"issueId": "issue-env"}),
    ));
    // Blank explicit agentId counts as absent and falls back too.
    input.push_str(&tool_call(
        3,
        "paperclipCheckoutIssue",
        json!({"issueId": "issue-env2", "agentId": "   "}),
    ));

    let mut cmd = mcp_command(&home, port);
    cmd.env("PAPERCLIP_AGENT_ID", "agent-env");
    let mut child = cmd.spawn().expect("spawn paperclipai mcp");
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
    let messages: Vec<Value> = stdout_text
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str(l).expect("stdout line is JSON-RPC"))
        .collect();
    for id in [2u64, 3u64] {
        let result = by_id(&messages, id);
        assert_ne!(
            result["result"]["isError"],
            Value::Bool(true),
            "env-agent checkout id {id} must succeed: {result}"
        );
    }

    let requests = recorded.lock().expect("record lock").clone();
    for issue in ["issue-env", "issue-env2"] {
        let req = recorded_req(&requests, "POST", &format!("/api/issues/{issue}/checkout"));
        assert_auth_and_run(req);
        assert_eq!(
            recorded_body(req),
            json!({"agentId": "agent-env", "expectedStatuses": ["todo", "backlog", "blocked"]}),
            "env PAPERCLIP_AGENT_ID fallback for {issue}"
        );
    }

    let _ = std::fs::remove_dir_all(&home);
}

/// Phase 6 contract section 5.2: `paperclipApiRequest` forwards all
/// five verbs with `/api` normalization both ways, and every guard
/// failure (bad verb, missing leading `/`, raw or percent-encoded
/// traversal, absolute or scheme-relative URL, malformed `jsonBody`)
/// is a tool error with no request reaching the stub.
#[test]
fn mcp_stdio_api_request_forwarding_and_guard() {
    let (port, recorded) = spawn_stub();
    let home = temp_home("api-request");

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
    // Happy paths: five verbs, both /api normalization directions.
    input.push_str(&tool_call(
        2,
        "paperclipApiRequest",
        json!({"method": "GET", "path": "/companies/company-env/agents"}),
    ));
    input.push_str(&tool_call(
        3,
        "paperclipApiRequest",
        json!({"method": "POST", "path": "/api/companies/company-env/issues", "jsonBody": "{\"title\":\"ViaApi\"}"}),
    ));
    input.push_str(&tool_call(
        4,
        "paperclipApiRequest",
        json!({"method": "PUT", "path": "/issues/issue-put", "jsonBody": "{\"title\":\"PutTitle\"}"}),
    ));
    input.push_str(&tool_call(
        5,
        "paperclipApiRequest",
        json!({"method": "PATCH", "path": "/issues/issue-patch", "jsonBody": "{\"status\":\"done\"}"}),
    ));
    input.push_str(&tool_call(
        6,
        "paperclipApiRequest",
        json!({"method": "DELETE", "path": "/issues/issue-del/comments/cmt-1"}),
    ));
    // Guard failures: tool errors, no request may reach the stub.
    input.push_str(&tool_call(
        7,
        "paperclipApiRequest",
        json!({"method": "GET", "path": "companies/company-env/agents"}),
    ));
    input.push_str(&tool_call(
        8,
        "paperclipApiRequest",
        json!({"method": "GET", "path": "/issues/../secret"}),
    ));
    input.push_str(&tool_call(
        9,
        "paperclipApiRequest",
        json!({"method": "GET", "path": "/issues/%2e%2e/secret"}),
    ));
    input.push_str(&tool_call(
        10,
        "paperclipApiRequest",
        json!({"method": "GET", "path": "https://evil.example/x"}),
    ));
    input.push_str(&tool_call(
        11,
        "paperclipApiRequest",
        json!({"method": "GET", "path": "//evil.example/x"}),
    ));
    input.push_str(&tool_call(
        12,
        "paperclipApiRequest",
        json!({"method": "POST", "path": "/companies/guard-c/issues", "jsonBody": "{not json"}),
    ));
    input.push_str(&tool_call(
        13,
        "paperclipApiRequest",
        json!({"method": "FETCH", "path": "/issues/issue-put"}),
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
        .map(|l| serde_json::from_str(l).expect("stdout line is JSON-RPC"))
        .collect();

    for id in 2..=6u64 {
        let result = by_id(&messages, id);
        assert_ne!(
            result["result"]["isError"],
            Value::Bool(true),
            "api-request id {id} must succeed: {result}"
        );
    }
    for id in 7..=13u64 {
        let result = by_id(&messages, id);
        assert_eq!(
            result["result"]["isError"],
            Value::Bool(true),
            "api-request guard id {id} must be a tool error: {result}"
        );
    }
    let bad_body = content_text(&by_id(&messages, 12)["result"]);
    assert!(
        bad_body.contains("jsonBody"),
        "malformed body error names jsonBody: {bad_body}"
    );
    let bad_method = content_text(&by_id(&messages, 13)["result"]);
    assert!(
        bad_method.contains("method"),
        "bad verb error names method: {bad_method}"
    );

    // Exactly the five happy-path requests reached the stub, each as
    // the configured actor (Bearer + run-id), normalized once.
    let requests = recorded.lock().expect("record lock").clone();
    assert_eq!(
        requests.len(),
        5,
        "guard failures must send no request; saw {requests:?}"
    );
    let get_req = recorded_req(&requests, "GET", "/api/companies/company-env/agents");
    assert_auth_and_run(get_req);
    assert_eq!(get_req.body, "", "absent jsonBody sends no body on GET");
    let post_req = recorded_req(&requests, "POST", "/api/companies/company-env/issues");
    assert_auth_and_run(post_req);
    assert_eq!(recorded_body(post_req), json!({"title": "ViaApi"}));
    let put_req = recorded_req(&requests, "PUT", "/api/issues/issue-put");
    assert_auth_and_run(put_req);
    assert_eq!(recorded_body(put_req), json!({"title": "PutTitle"}));
    let patch_req = recorded_req(&requests, "PATCH", "/api/issues/issue-patch");
    assert_auth_and_run(patch_req);
    assert_eq!(recorded_body(patch_req), json!({"status": "done"}));
    let delete_req = recorded_req(&requests, "DELETE", "/api/issues/issue-del/comments/cmt-1");
    assert_auth_and_run(delete_req);
    assert_eq!(
        delete_req.body, "",
        "absent jsonBody sends no body on DELETE"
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
