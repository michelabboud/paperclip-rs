//! `paperclipai mcp`: MCP server over stdio (Phase 4 contract section 4).
//!
//! Placement (contract 4.1): a CLI subcommand of the existing binary, not a
//! standalone binary and not an HTTP route; no HTTP MCP endpoint exists
//! upstream or here. Transport is byte-identical to upstream: newline
//! delimited JSON-RPC on stdio, all diagnostics on stderr, stdout
//! protocol-only.
//!
//! Configuration (contract 4.4): resolution reuses the CLI resolvers
//! (globals first, then env). Base URL fallback env is `PAPERCLIP_API_URL`,
//! API key fallback env is `PAPERCLIP_API_KEY`, company is the resolved
//! default overridable per call by `companyId`, run id comes from
//! `PAPERCLIP_RUN_ID` when the CLI has none (sent as
//! `x-paperclip-run-id`, HTTP-case-equivalent to upstream
//! `X-Paperclip-Run-Id`), and `PAPERCLIP_AGENT_ID` is carried in server
//! state for tranche-2 tools. Env values are never printed.
//!
//! Base join: the Rust `Client` base denotes the API root and tool paths
//! carry the `/api` prefix (existing CLI convention), so
//! `PAPERCLIP_API_URL=http://host:port` yields `http://host:port/api/...`
//! requests. Upstream instead appends `/api` to its base and uses
//! `/agents/me`-style paths; the wire result is the same for the
//! common no-`/api`-suffix env value, and the divergence for an
//! env value already ending in `/api` is documented here.
//!
//! Tranches 1+2 (Phase 4 contract 4.5, Phase 5 contract section 4) are
//! exactly 21 tools: the 14 tranche-1 tools plus `paperclipInboxLite`,
//! `paperclipCreateApproval`, `paperclipApprovalDecision`,
//! `paperclipCheckoutIssue`, `paperclipReleaseIssue`,
//! `paperclipAddComment`, and `paperclipUpdateIssue`. Tranche 3
//! (Phase 6 contract section 5) adds exactly 7 more (28 total):
//! `paperclipApiRequest` (guarded generic forwarding, section 5.2),
//! the approval issue-link tools (`paperclipListIssueApprovals`,
//! `paperclipLinkIssueApproval`, `paperclipUnlinkIssueApproval`,
//! `paperclipGetApprovalIssues`), and the approval-comment tools
//! (`paperclipListApprovalComments`, `paperclipAddApprovalComment`).
//! Tranche 4 (Phase 7 contract section 5) adds exactly 9 more
//! (37 total): the document tools (`paperclipListDocuments`,
//! `paperclipGetDocument`, `paperclipListDocumentRevisions`,
//! `paperclipUpsertIssueDocument`,
//! `paperclipRestoreIssueDocumentRevision`) and the four
//! interaction-create tools (`paperclipSuggestTasks`,
//! `paperclipAskUserQuestions`, `paperclipRequestConfirmation`,
//! `paperclipRequestCheckboxConfirmation`), which inject `kind`
//! and forward the common create fields plus `payload` verbatim.
//! Tranche 5 (Phase 8 contract section 3) adds exactly 7 more
//! (44 total, matching upstream): `connections_search` and
//! `connection_request` (loud error only — the runtime-tools host
//! slice is deferred), `paperclipListSkills`,
//! `paperclipGetHeartbeatContext`,
//! `paperclipGetIssueWorkspaceRuntime` and
//! `paperclipWaitForIssueWorkspaceService` (read-only forwards /
//! poll), and `paperclipControlIssueWorkspaceServices` (loud error
//! only — no runtime command execution this phase).
//! Every tool forwards as the configured actor (the `Client`'s bearer
//! key and run-id); caller-supplied actor headers are never forwarded
//! — there is no header parameter on any tool.
//! Parameter names, optionality, and REST paths mirror the upstream
//! handlers (`packages/mcp-server/src/tools.ts`) and forwarding rules
//! (`packages/mcp-server/src/client.ts`). Deviations from upstream, all
//! recorded per contract 4.5: upstream zod schema validation (including
//! guid checks) is not ported — params are serde/schemars typed and the
//! server validates; the free-form tools (`paperclipCreateIssue`,
//! `paperclipCreateApproval`, `paperclipAddComment`,
//! `paperclipUpdateIssue`) accept a free-form JSON object, extract
//! `companyId` or `issueId`, and POST/PATCH the remainder verbatim,
//! which is exactly the upstream handler shape allowed for any draft
//! payload.

use rmcp::{
    ErrorData as McpError, ServerHandler, ServiceExt,
    handler::server::{router::tool::ToolRouter, wrapper::Parameters},
    model::{CallToolResult, ContentBlock, Implementation, ServerCapabilities, ServerConfig},
    schemars,
    schemars::JsonSchema,
    tool, tool_handler, tool_router,
};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::client::{Client, ClientError};

/// MCP stdio server state: the shared REST client plus the resolved
/// default company (CLI global / env), overridable per tool call by an
/// explicit `companyId` argument.
#[derive(Clone)]
pub struct PaperclipMcpServer {
    pub client: Client,
    pub default_company: Option<String>,
    /// Carried from `PAPERCLIP_AGENT_ID`; `paperclipCheckoutIssue`
    /// falls back to it when the caller passes no `agentId`.
    pub agent_id: Option<String>,
    tool_router: ToolRouter<Self>,
}

impl PaperclipMcpServer {
    pub fn new(client: Client, default_company: Option<String>, agent_id: Option<String>) -> Self {
        Self {
            client,
            default_company,
            agent_id,
            tool_router: Self::tool_router(),
        }
    }

    fn resolve_company(&self, company_id: Option<String>) -> Result<String, String> {
        let explicit = company_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        if let Some(company) = explicit {
            return Ok(company.to_owned());
        }
        if let Some(company) = self
            .default_company
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return Ok(company.to_owned());
        }
        Err("companyId is required because PAPERCLIP_COMPANY_ID is not set".to_owned())
    }

    async fn forward_get(&self, method: &str, path: String) -> Result<CallToolResult, McpError> {
        match self.client.get(&path).await {
            Ok(value) => Ok(success(value)),
            Err(err) => Ok(tool_error(&err, method, &path)),
        }
    }

    async fn forward_post(
        &self,
        method: &str,
        path: String,
        body: Value,
    ) -> Result<CallToolResult, McpError> {
        match self.client.post_json(&path, body).await {
            Ok(value) => Ok(success(value)),
            Err(err) => Ok(tool_error(&err, method, &path)),
        }
    }

    async fn forward_patch(
        &self,
        method: &str,
        path: String,
        body: Value,
    ) -> Result<CallToolResult, McpError> {
        match self.client.patch_json(&path, body).await {
            Ok(value) => Ok(success(value)),
            Err(err) => Ok(tool_error(&err, method, &path)),
        }
    }

    async fn forward_put(
        &self,
        method: &str,
        path: String,
        body: Value,
    ) -> Result<CallToolResult, McpError> {
        match self.client.put_json(&path, body).await {
            Ok(value) => Ok(success(value)),
            Err(err) => Ok(tool_error(&err, method, &path)),
        }
    }

    async fn forward_delete(&self, method: &str, path: String) -> Result<CallToolResult, McpError> {
        match self.client.delete_json(&path).await {
            Ok(value) => Ok(success(value)),
            Err(err) => Ok(tool_error(&err, method, &path)),
        }
    }

    /// Shared tranche-4 interaction create: inject `kind`, forward
    /// each supplied optional field, and POST the payload verbatim.
    /// Absent optionals are omitted, so the server applies its
    /// per-kind defaults (continuation policy, resolver policy).
    async fn create_interaction(
        &self,
        kind: &str,
        p: CreateInteractionParam,
    ) -> Result<CallToolResult, McpError> {
        let path = format!("/api/issues/{}/interactions", esc(&p.issue_id));
        let mut object = serde_json::Map::new();
        object.insert("kind".to_owned(), Value::String(kind.to_owned()));
        object.insert("payload".to_owned(), p.payload);
        let optionals: [(&str, Option<String>); 9] = [
            ("idempotencyKey", p.idempotency_key),
            ("sourceCommentId", p.source_comment_id),
            ("sourceRunId", p.source_run_id),
            ("title", p.title),
            ("summary", p.summary),
            ("resolverPolicy", p.resolver_policy),
            ("addresseeAgentId", p.addressee_agent_id),
            ("addresseeUserId", p.addressee_user_id),
            ("continuationPolicy", p.continuation_policy),
        ];
        for (field, value) in optionals {
            if let Some(value) = value {
                object.insert(field.to_owned(), Value::String(value));
            }
        }
        self.forward_post("POST", path, Value::Object(object)).await
    }

    /// Read the issue heartbeat-context and extract its current
    /// execution workspace + runtime services (upstream
    /// `getIssueWorkspaceRuntime`, `tools.ts`): workspace is the
    /// `currentExecutionWorkspace` object or null; services are its
    /// `runtimeServices` object entries or [].
    async fn fetch_issue_workspace_runtime(
        &self,
        issue_id: &str,
    ) -> Result<(Value, Value, Vec<Value>), ClientError> {
        let path = format!("/api/issues/{}/heartbeat-context", esc(issue_id));
        let context = self.client.get(&path).await?;
        let workspace = context
            .get("currentExecutionWorkspace")
            .filter(|value| value.is_object())
            .cloned()
            .unwrap_or(Value::Null);
        let services = workspace
            .get("runtimeServices")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter(|item| item.is_object())
                    .cloned()
                    .collect()
            })
            .unwrap_or_default();
        Ok((context, workspace, services))
    }

    /// Generic forwarding for `paperclipApiRequest` (Phase 6 contract
    /// section 5.2): `method_label` is the validated verb echoed in
    /// errors; the request itself always goes through the configured
    /// `Client`, so only the configured credential is ever sent.
    async fn forward_request(
        &self,
        method_label: &str,
        path: String,
        body: Option<Value>,
    ) -> Result<CallToolResult, McpError> {
        // Named mirrors serve their exact shapes; the generic client
        // verb covers the remaining optional-body combinations.
        match (method_label, body) {
            ("PUT", Some(body)) => return self.forward_put(method_label, path, body).await,
            ("DELETE", None) => return self.forward_delete(method_label, path).await,
            (label, body) => {
                let verb = match label {
                    "GET" => reqwest::Method::GET,
                    "POST" => reqwest::Method::POST,
                    "PUT" => reqwest::Method::PUT,
                    "PATCH" => reqwest::Method::PATCH,
                    "DELETE" => reqwest::Method::DELETE,
                    _ => unreachable!("verb validated before forwarding"),
                };
                match self.client.request_json(verb, &path, body).await {
                    Ok(value) => Ok(success(value)),
                    Err(err) => Ok(tool_error(&err, label, &path)),
                }
            }
        }
    }

    /// Explicit non-blank `agentId` wins, then server-state
    /// `PAPERCLIP_AGENT_ID` (upstream `resolveAgentId` order).
    fn resolve_agent(&self, explicit: Option<String>) -> Result<String, String> {
        for value in [explicit, self.agent_id.clone()].into_iter().flatten() {
            let trimmed = value.trim();
            if !trimmed.is_empty() {
                return Ok(trimmed.to_owned());
            }
        }
        Err("agentId is required because PAPERCLIP_AGENT_ID is not set".to_owned())
    }
}

/// Percent-encode one path segment or query value (unreserved pass-through).
fn esc(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(byte as char)
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

/// Build `?k=v&...` from present values, or empty when all are absent.
fn query_string(params: &[(&str, Option<String>)]) -> String {
    let parts: Vec<String> = params
        .iter()
        .filter_map(|(key, value)| value.as_ref().map(|v| format!("{key}={}", esc(v))))
        .collect();
    if parts.is_empty() {
        String::new()
    } else {
        format!("?{}", parts.join("&"))
    }
}

fn success(value: Value) -> CallToolResult {
    let text = match &value {
        Value::String(s) => s.clone(),
        _ => serde_json::to_string_pretty(&value).unwrap_or_else(|_| value.to_string()),
    };
    CallToolResult::success(vec![ContentBlock::text(text)])
}

/// Mirror upstream `formatErrorResponse`/`PaperclipApiError` (`format.ts`,
/// `client.ts`): status, method, path, and body ride in the error text.
/// The API key cannot appear here: `ClientError` never embeds request
/// headers, and connection errors carry no credential material.
fn tool_error(err: &ClientError, method: &str, path: &str) -> CallToolResult {
    let payload = match err {
        ClientError::Http { status, body } => {
            let parsed: Value =
                serde_json::from_str(body).unwrap_or_else(|_| Value::String(body.clone()));
            let detail = match parsed.get("error").and_then(Value::as_str) {
                Some(msg) => format!("{method} {path} failed with {status}: {msg}"),
                None => format!("{method} {path} failed with {status}"),
            };
            json!({
                "error": detail,
                "status": status,
                "method": method,
                "path": path,
                "body": parsed,
            })
        }
        ClientError::Connection { .. } => json!({ "error": err.to_string() }),
    };
    let text = serde_json::to_string_pretty(&payload).unwrap_or_else(|_| payload.to_string());
    CallToolResult::error(vec![ContentBlock::text(text)])
}

fn company_required(message: String) -> CallToolResult {
    message_error(message)
}

/// Upstream outside-heartbeat message for the connection-intent
/// tools (`tools.ts` `callRuntimeConnectionTool`). Phase 8 contract
/// 3.5: this phase returns the same loud error even when the
/// runtime-tools env endpoint/token are present (no runtime host
/// slice) — deferred-behind-env, never fake success.
const CONNECTION_INTENT_UNAVAILABLE: &str =
    "Connection intent tools are available only inside an active Paperclip heartbeat run";

/// Minimal GUID shape check (8-4-4-4-12 hex) for the
/// connection-request id fields — the CLI carries no uuid
/// dependency, and the loud-error tool never forwards the value.
fn is_guid_shape(raw: &str) -> bool {
    let bytes = raw.as_bytes();
    bytes.len() == 36
        && bytes.iter().enumerate().all(|(index, byte)| {
            if matches!(index, 8 | 13 | 18 | 23) {
                *byte == b'-'
            } else {
                byte.is_ascii_hexdigit()
            }
        })
}

/// Upstream `selectRuntimeService` (`tools.ts`): by id, else by
/// name, else the first running/starting service, else the first.
fn select_runtime_service<'a>(
    services: &'a [Value],
    runtime_service_id: Option<&str>,
    service_name: Option<&str>,
) -> Option<&'a Value> {
    if let Some(id) = runtime_service_id.filter(|id| !id.is_empty()) {
        return services
            .iter()
            .find(|service| service.get("id").and_then(Value::as_str) == Some(id));
    }
    if let Some(name) = service_name.filter(|name| !name.is_empty()) {
        return services
            .iter()
            .find(|service| service.get("serviceName").and_then(Value::as_str) == Some(name));
    }
    services
        .iter()
        .find(|service| {
            matches!(
                service.get("status").and_then(Value::as_str),
                Some("running" | "starting")
            )
        })
        .or_else(|| services.first())
}

/// Tool error for a pre-request guard failure (no HTTP call was made).
fn message_error(message: String) -> CallToolResult {
    let text = serde_json::to_string_pretty(&json!({ "error": message })).unwrap_or(message);
    CallToolResult::error(vec![ContentBlock::text(text)])
}

/// Remove `key` from a free-form argument object when it is a
/// non-blank string; blank or non-string values count as absent.
fn remove_nonblank(object: &mut serde_json::Map<String, Value>, key: &str) -> Option<String> {
    object.remove(key).and_then(|v| {
        v.as_str()
            .map(str::to_owned)
            .filter(|s| !s.trim().is_empty())
    })
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", default)]
struct CompanyParam {
    company_id: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
struct GetAgentParam {
    agent_id: String,
    company_id: Option<String>,
}

/// Mirrors upstream `listIssuesSchema` (`tools.ts`): every field optional,
/// forwarded as a query parameter when present (bools as `true`/`false`,
/// matching upstream `String(value)`).
#[derive(Debug, Default, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", default)]
struct ListIssuesParam {
    company_id: Option<String>,
    status: Option<String>,
    project_id: Option<String>,
    assignee_agent_id: Option<String>,
    participant_agent_id: Option<String>,
    assignee_user_id: Option<String>,
    touched_by_user_id: Option<String>,
    inbox_archived_by_user_id: Option<String>,
    unread_for_user_id: Option<String>,
    label_id: Option<String>,
    execution_workspace_id: Option<String>,
    origin_kind: Option<String>,
    origin_id: Option<String>,
    include_routine_executions: Option<bool>,
    include_live_descendant_summary: Option<bool>,
    q: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
struct ListCommentsParam {
    issue_id: String,
    after: Option<String>,
    order: Option<String>,
    limit: Option<i64>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
struct GetProjectParam {
    project_id: String,
    company_id: Option<String>,
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", default)]
struct ListApprovalsParam {
    company_id: Option<String>,
    status: Option<String>,
}

#[tool_handler(router = self.tool_router)]
impl ServerHandler for PaperclipMcpServer {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new("paperclip", "0.1.0"))
    }
}

#[tool_router(router = tool_router)]
impl PaperclipMcpServer {
    #[tool(
        name = "paperclipMe",
        description = "Get the current authenticated Paperclip actor details"
    )]
    async fn paperclip_me(&self) -> Result<CallToolResult, McpError> {
        self.forward_get("GET", "/api/agents/me".to_owned()).await
    }

    #[tool(name = "paperclipListAgents", description = "List agents in a company")]
    async fn paperclip_list_agents(
        &self,
        params: Parameters<CompanyParam>,
    ) -> Result<CallToolResult, McpError> {
        match self.resolve_company(params.0.company_id) {
            Ok(cid) => {
                self.forward_get("GET", format!("/api/companies/{}/agents", esc(&cid)))
                    .await
            }
            Err(message) => Ok(company_required(message)),
        }
    }

    #[tool(name = "paperclipGetAgent", description = "Get a single agent by id")]
    async fn paperclip_get_agent(
        &self,
        params: Parameters<GetAgentParam>,
    ) -> Result<CallToolResult, McpError> {
        let qs = query_string(&[("companyId", params.0.company_id)]);
        self.forward_get(
            "GET",
            format!("/api/agents/{}{qs}", esc(&params.0.agent_id)),
        )
        .await
    }

    #[tool(
        name = "paperclipListIssues",
        description = "List issues for a company with optional filters"
    )]
    async fn paperclip_list_issues(
        &self,
        params: Parameters<ListIssuesParam>,
    ) -> Result<CallToolResult, McpError> {
        let p = params.0;
        match self.resolve_company(p.company_id.clone()) {
            Ok(cid) => {
                let bool_str = |b: Option<bool>| b.map(|v| v.to_string());
                let qs = query_string(&[
                    ("status", p.status),
                    ("projectId", p.project_id),
                    ("assigneeAgentId", p.assignee_agent_id),
                    ("participantAgentId", p.participant_agent_id),
                    ("assigneeUserId", p.assignee_user_id),
                    ("touchedByUserId", p.touched_by_user_id),
                    ("inboxArchivedByUserId", p.inbox_archived_by_user_id),
                    ("unreadForUserId", p.unread_for_user_id),
                    ("labelId", p.label_id),
                    ("executionWorkspaceId", p.execution_workspace_id),
                    ("originKind", p.origin_kind),
                    ("originId", p.origin_id),
                    (
                        "includeRoutineExecutions",
                        bool_str(p.include_routine_executions),
                    ),
                    (
                        "includeLiveDescendantSummary",
                        bool_str(p.include_live_descendant_summary),
                    ),
                    ("q", p.q),
                ]);
                self.forward_get("GET", format!("/api/companies/{}/issues{qs}", esc(&cid)))
                    .await
            }
            Err(message) => Ok(company_required(message)),
        }
    }

    #[tool(
        name = "paperclipGetIssue",
        description = "Get a single issue by UUID or identifier"
    )]
    async fn paperclip_get_issue(
        &self,
        params: Parameters<IssueIdParam>,
    ) -> Result<CallToolResult, McpError> {
        self.forward_get("GET", format!("/api/issues/{}", esc(&params.0.issue_id)))
            .await
    }

    #[tool(
        name = "paperclipListComments",
        description = "List issue comments with incremental options"
    )]
    async fn paperclip_list_comments(
        &self,
        params: Parameters<ListCommentsParam>,
    ) -> Result<CallToolResult, McpError> {
        let p = params.0;
        let qs = query_string(&[
            ("after", p.after),
            ("order", p.order),
            ("limit", p.limit.map(|v| v.to_string())),
        ]);
        self.forward_get(
            "GET",
            format!("/api/issues/{}/comments{qs}", esc(&p.issue_id)),
        )
        .await
    }

    #[tool(
        name = "paperclipGetComment",
        description = "Get a specific issue comment by id"
    )]
    async fn paperclip_get_comment(
        &self,
        params: Parameters<GetCommentParam>,
    ) -> Result<CallToolResult, McpError> {
        self.forward_get(
            "GET",
            format!(
                "/api/issues/{}/comments/{}",
                esc(&params.0.issue_id),
                esc(&params.0.comment_id)
            ),
        )
        .await
    }

    #[tool(
        name = "paperclipListProjects",
        description = "List projects in a company"
    )]
    async fn paperclip_list_projects(
        &self,
        params: Parameters<CompanyParam>,
    ) -> Result<CallToolResult, McpError> {
        match self.resolve_company(params.0.company_id) {
            Ok(cid) => {
                self.forward_get("GET", format!("/api/companies/{}/projects", esc(&cid)))
                    .await
            }
            Err(message) => Ok(company_required(message)),
        }
    }

    #[tool(
        name = "paperclipGetProject",
        description = "Get a project by id or company-scoped short reference"
    )]
    async fn paperclip_get_project(
        &self,
        params: Parameters<GetProjectParam>,
    ) -> Result<CallToolResult, McpError> {
        let qs = query_string(&[("companyId", params.0.company_id)]);
        self.forward_get(
            "GET",
            format!("/api/projects/{}{qs}", esc(&params.0.project_id)),
        )
        .await
    }

    #[tool(name = "paperclipListGoals", description = "List goals in a company")]
    async fn paperclip_list_goals(
        &self,
        params: Parameters<CompanyParam>,
    ) -> Result<CallToolResult, McpError> {
        match self.resolve_company(params.0.company_id) {
            Ok(cid) => {
                self.forward_get("GET", format!("/api/companies/{}/goals", esc(&cid)))
                    .await
            }
            Err(message) => Ok(company_required(message)),
        }
    }

    #[tool(name = "paperclipGetGoal", description = "Get a goal by id")]
    async fn paperclip_get_goal(
        &self,
        params: Parameters<GoalIdParam>,
    ) -> Result<CallToolResult, McpError> {
        self.forward_get("GET", format!("/api/goals/{}", esc(&params.0.goal_id)))
            .await
    }

    #[tool(
        name = "paperclipListApprovals",
        description = "List approvals in a company"
    )]
    async fn paperclip_list_approvals(
        &self,
        params: Parameters<ListApprovalsParam>,
    ) -> Result<CallToolResult, McpError> {
        match self.resolve_company(params.0.company_id.clone()) {
            Ok(cid) => {
                let qs = query_string(&[("status", params.0.status)]);
                self.forward_get("GET", format!("/api/companies/{}/approvals{qs}", esc(&cid)))
                    .await
            }
            Err(message) => Ok(company_required(message)),
        }
    }

    #[tool(name = "paperclipGetApproval", description = "Get an approval by id")]
    async fn paperclip_get_approval(
        &self,
        params: Parameters<ApprovalIdParam>,
    ) -> Result<CallToolResult, McpError> {
        self.forward_get(
            "GET",
            format!("/api/approvals/{}", esc(&params.0.approval_id)),
        )
        .await
    }

    /// The only write in tranche 1. Upstream shape (`tools.ts`): extract
    /// `companyId`, POST the remaining object verbatim as the issue body.
    #[tool(name = "paperclipCreateIssue", description = "Create a new issue")]
    async fn paperclip_create_issue(
        &self,
        params: Parameters<CreateIssueParam>,
    ) -> Result<CallToolResult, McpError> {
        let mut object = params.0.fields;
        let company_id = object.remove("companyId").and_then(|v| {
            v.as_str()
                .map(str::to_owned)
                .filter(|s| !s.trim().is_empty())
        });
        let cid = match self.resolve_company(company_id) {
            Ok(cid) => cid,
            Err(message) => return Ok(company_required(message)),
        };
        let path = format!("/api/companies/{}/issues", esc(&cid));
        let body = Value::Object(object);
        match self.client.post_json(&path, body).await {
            Ok(value) => Ok(success(value)),
            Err(err) => Ok(tool_error(&err, "POST", &path)),
        }
    }

    #[tool(
        name = "paperclipInboxLite",
        description = "Get the current authenticated agent inbox-lite assignment list"
    )]
    async fn paperclip_inbox_lite(&self) -> Result<CallToolResult, McpError> {
        self.forward_get("GET", "/api/agents/me/inbox-lite".to_owned())
            .await
    }

    /// Free-form like `paperclipCreateIssue`: extract `companyId`,
    /// POST the remaining object verbatim as the approval body.
    #[tool(
        name = "paperclipCreateApproval",
        description = "Create a board approval request, optionally linked to one or more issues"
    )]
    async fn paperclip_create_approval(
        &self,
        params: Parameters<CreateIssueParam>,
    ) -> Result<CallToolResult, McpError> {
        let mut object = params.0.fields;
        let company_id = remove_nonblank(&mut object, "companyId");
        let cid = match self.resolve_company(company_id) {
            Ok(cid) => cid,
            Err(message) => return Ok(company_required(message)),
        };
        let path = format!("/api/companies/{}/approvals", esc(&cid));
        self.forward_post("POST", path, Value::Object(object)).await
    }

    #[tool(
        name = "paperclipApprovalDecision",
        description = "Approve, reject, request revision, or resubmit an approval"
    )]
    async fn paperclip_approval_decision(
        &self,
        params: Parameters<ApprovalDecisionParam>,
    ) -> Result<CallToolResult, McpError> {
        let p = params.0;
        let decision_body = |note: Option<String>| match note {
            Some(note) => json!({ "decisionNote": note }),
            None => json!({}),
        };
        let (suffix, body) = match p.action.as_str() {
            "approve" => ("approve", decision_body(p.decision_note)),
            "reject" => ("reject", decision_body(p.decision_note)),
            "requestRevision" => ("request-revision", decision_body(p.decision_note)),
            "resubmit" => {
                let payload = match parse_optional_json(p.payload_json.as_deref()) {
                    Ok(payload) => payload,
                    Err(message) => return Ok(message_error(message)),
                };
                ("resubmit", json!({ "payload": payload }))
            }
            other => {
                return Ok(message_error(format!(
                    "action must be approve, reject, requestRevision, or resubmit; got {other:?}"
                )));
            }
        };
        let path = format!("/api/approvals/{}/{suffix}", esc(&p.approval_id));
        self.forward_post("POST", path, body).await
    }

    #[tool(
        name = "paperclipCheckoutIssue",
        description = "Checkout an issue for an agent"
    )]
    async fn paperclip_checkout_issue(
        &self,
        params: Parameters<CheckoutIssueParam>,
    ) -> Result<CallToolResult, McpError> {
        let p = params.0;
        let agent_id = match self.resolve_agent(p.agent_id) {
            Ok(agent_id) => agent_id,
            Err(message) => return Ok(message_error(message)),
        };
        let expected_statuses = p.expected_statuses.unwrap_or_else(|| {
            vec![
                "todo".to_owned(),
                "backlog".to_owned(),
                "blocked".to_owned(),
            ]
        });
        let path = format!("/api/issues/{}/checkout", esc(&p.issue_id));
        let body = json!({
            "agentId": agent_id,
            "expectedStatuses": expected_statuses,
        });
        self.forward_post("POST", path, body).await
    }

    #[tool(
        name = "paperclipReleaseIssue",
        description = "Release an issue checkout"
    )]
    async fn paperclip_release_issue(
        &self,
        params: Parameters<IssueIdParam>,
    ) -> Result<CallToolResult, McpError> {
        let path = format!("/api/issues/{}/release", esc(&params.0.issue_id));
        self.forward_post("POST", path, json!({})).await
    }

    /// Free-form: extract `issueId`, POST the remainder verbatim.
    #[tool(
        name = "paperclipAddComment",
        description = "Add a comment to an issue; include resume=true when intentionally requesting follow-up on resumable closed work"
    )]
    async fn paperclip_add_comment(
        &self,
        params: Parameters<CreateIssueParam>,
    ) -> Result<CallToolResult, McpError> {
        let mut object = params.0.fields;
        let Some(issue_id) = remove_nonblank(&mut object, "issueId") else {
            return Ok(message_error("issueId is required".to_owned()));
        };
        let path = format!("/api/issues/{}/comments", esc(&issue_id));
        self.forward_post("POST", path, Value::Object(object)).await
    }

    /// Free-form: extract `issueId`, PATCH the remainder verbatim.
    #[tool(
        name = "paperclipUpdateIssue",
        description = "Patch an issue, optionally including a comment; include resume=true when intentionally requesting follow-up on resumable closed work"
    )]
    async fn paperclip_update_issue(
        &self,
        params: Parameters<CreateIssueParam>,
    ) -> Result<CallToolResult, McpError> {
        let mut object = params.0.fields;
        let Some(issue_id) = remove_nonblank(&mut object, "issueId") else {
            return Ok(message_error("issueId is required".to_owned()));
        };
        let path = format!("/api/issues/{}", esc(&issue_id));
        self.forward_patch("PATCH", path, Value::Object(object))
            .await
    }

    // -- Tranche 3 (Phase 6 contract section 5): approval links,
    // approval comments, and the guarded generic request. All forward
    // as the configured actor; ids ride in the path/body only.

    #[tool(
        name = "paperclipListIssueApprovals",
        description = "List approvals linked to an issue"
    )]
    async fn paperclip_list_issue_approvals(
        &self,
        params: Parameters<IssueIdParam>,
    ) -> Result<CallToolResult, McpError> {
        self.forward_get(
            "GET",
            format!("/api/issues/{}/approvals", esc(&params.0.issue_id)),
        )
        .await
    }

    #[tool(
        name = "paperclipLinkIssueApproval",
        description = "Link an approval to an issue"
    )]
    async fn paperclip_link_issue_approval(
        &self,
        params: Parameters<LinkIssueApprovalParam>,
    ) -> Result<CallToolResult, McpError> {
        let p = params.0;
        let path = format!("/api/issues/{}/approvals", esc(&p.issue_id));
        self.forward_post("POST", path, json!({ "approvalId": p.approval_id }))
            .await
    }

    #[tool(
        name = "paperclipUnlinkIssueApproval",
        description = "Unlink an approval from an issue"
    )]
    async fn paperclip_unlink_issue_approval(
        &self,
        params: Parameters<LinkIssueApprovalParam>,
    ) -> Result<CallToolResult, McpError> {
        let p = params.0;
        self.forward_delete(
            "DELETE",
            format!(
                "/api/issues/{}/approvals/{}",
                esc(&p.issue_id),
                esc(&p.approval_id)
            ),
        )
        .await
    }

    #[tool(
        name = "paperclipGetApprovalIssues",
        description = "List issues linked to an approval"
    )]
    async fn paperclip_get_approval_issues(
        &self,
        params: Parameters<ApprovalIdParam>,
    ) -> Result<CallToolResult, McpError> {
        self.forward_get(
            "GET",
            format!("/api/approvals/{}/issues", esc(&params.0.approval_id)),
        )
        .await
    }

    #[tool(
        name = "paperclipListApprovalComments",
        description = "List comments for an approval"
    )]
    async fn paperclip_list_approval_comments(
        &self,
        params: Parameters<ApprovalIdParam>,
    ) -> Result<CallToolResult, McpError> {
        self.forward_get(
            "GET",
            format!("/api/approvals/{}/comments", esc(&params.0.approval_id)),
        )
        .await
    }

    #[tool(
        name = "paperclipAddApprovalComment",
        description = "Add a comment to an approval"
    )]
    async fn paperclip_add_approval_comment(
        &self,
        params: Parameters<AddApprovalCommentParam>,
    ) -> Result<CallToolResult, McpError> {
        let p = params.0;
        let path = format!("/api/approvals/{}/comments", esc(&p.approval_id));
        self.forward_post("POST", path, json!({ "body": p.body }))
            .await
    }

    // -- Tranche 4 (Phase 7 contract section 5): issue documents and
    // interaction creates. Ids ride in the path; the upsert body and
    // interaction payloads forward verbatim (server validates).

    #[tool(name = "paperclipListDocuments", description = "List issue documents")]
    async fn paperclip_list_documents(
        &self,
        params: Parameters<ListDocumentsParam>,
    ) -> Result<CallToolResult, McpError> {
        let p = params.0;
        let qs = query_string(&[("includeSystem", p.include_system.map(|v| v.to_string()))]);
        self.forward_get(
            "GET",
            format!("/api/issues/{}/documents{qs}", esc(&p.issue_id)),
        )
        .await
    }

    #[tool(
        name = "paperclipGetDocument",
        description = "Get one issue document by key"
    )]
    async fn paperclip_get_document(
        &self,
        params: Parameters<DocumentKeyParam>,
    ) -> Result<CallToolResult, McpError> {
        let p = params.0;
        self.forward_get(
            "GET",
            format!("/api/issues/{}/documents/{}", esc(&p.issue_id), esc(&p.key)),
        )
        .await
    }

    #[tool(
        name = "paperclipListDocumentRevisions",
        description = "List revisions for an issue document"
    )]
    async fn paperclip_list_document_revisions(
        &self,
        params: Parameters<DocumentKeyParam>,
    ) -> Result<CallToolResult, McpError> {
        let p = params.0;
        self.forward_get(
            "GET",
            format!(
                "/api/issues/{}/documents/{}/revisions",
                esc(&p.issue_id),
                esc(&p.key)
            ),
        )
        .await
    }

    /// Upstream defaults `format` to `markdown` in the tool schema,
    /// so the forwarded body always carries it; title/changeSummary/
    /// baseRevisionId ride only when supplied (absent == null on the
    /// server, which fully replaces title per PUT).
    #[tool(
        name = "paperclipUpsertIssueDocument",
        description = "Create or update an issue document"
    )]
    async fn paperclip_upsert_issue_document(
        &self,
        params: Parameters<UpsertDocumentParam>,
    ) -> Result<CallToolResult, McpError> {
        let p = params.0;
        let path = format!("/api/issues/{}/documents/{}", esc(&p.issue_id), esc(&p.key));
        let mut object = serde_json::Map::new();
        object.insert(
            "format".to_owned(),
            Value::String(p.format.unwrap_or_else(|| "markdown".to_owned())),
        );
        object.insert("body".to_owned(), Value::String(p.body));
        if let Some(title) = p.title {
            object.insert("title".to_owned(), Value::String(title));
        }
        if let Some(change_summary) = p.change_summary {
            object.insert("changeSummary".to_owned(), Value::String(change_summary));
        }
        if let Some(base_revision_id) = p.base_revision_id {
            object.insert("baseRevisionId".to_owned(), Value::String(base_revision_id));
        }
        self.forward_put("PUT", path, Value::Object(object)).await
    }

    #[tool(
        name = "paperclipRestoreIssueDocumentRevision",
        description = "Restore a prior revision of an issue document"
    )]
    async fn paperclip_restore_issue_document_revision(
        &self,
        params: Parameters<RestoreDocumentRevisionParam>,
    ) -> Result<CallToolResult, McpError> {
        let p = params.0;
        let path = format!(
            "/api/issues/{}/documents/{}/revisions/{}/restore",
            esc(&p.issue_id),
            esc(&p.key),
            esc(&p.revision_id)
        );
        self.forward_post("POST", path, json!({})).await
    }

    #[tool(
        name = "paperclipSuggestTasks",
        description = "Create a suggest_tasks interaction on an issue"
    )]
    async fn paperclip_suggest_tasks(
        &self,
        params: Parameters<CreateInteractionParam>,
    ) -> Result<CallToolResult, McpError> {
        self.create_interaction("suggest_tasks", params.0).await
    }

    #[tool(
        name = "paperclipAskUserQuestions",
        description = "Create an ask_user_questions interaction on an issue. Ask independent questions together in one interaction instead of one per card."
    )]
    async fn paperclip_ask_user_questions(
        &self,
        params: Parameters<CreateInteractionParam>,
    ) -> Result<CallToolResult, McpError> {
        self.create_interaction("ask_user_questions", params.0)
            .await
    }

    #[tool(
        name = "paperclipRequestConfirmation",
        description = "Create a request_confirmation interaction on an issue"
    )]
    async fn paperclip_request_confirmation(
        &self,
        params: Parameters<CreateInteractionParam>,
    ) -> Result<CallToolResult, McpError> {
        self.create_interaction("request_confirmation", params.0)
            .await
    }

    #[tool(
        name = "paperclipRequestCheckboxConfirmation",
        description = "Create a request_checkbox_confirmation interaction on an issue"
    )]
    async fn paperclip_request_checkbox_confirmation(
        &self,
        params: Parameters<CreateInteractionParam>,
    ) -> Result<CallToolResult, McpError> {
        self.create_interaction("request_checkbox_confirmation", params.0)
            .await
    }

    /// Generic forwarding with the contract section 5.2 guard: verb
    /// allowlist, traversal/absolute/backslash path rejection, `/api`
    /// normalization, and JSON body parsing — every failure is a tool
    /// error before any request. The server still derives the actor
    /// from the configured credential; the guard is defense-in-depth.
    #[tool(
        name = "paperclipApiRequest",
        description = "Make a JSON request to an existing Paperclip /api endpoint for unsupported operations"
    )]
    async fn paperclip_api_request(
        &self,
        params: Parameters<ApiRequestParam>,
    ) -> Result<CallToolResult, McpError> {
        let p = params.0;
        let method = match api_request_method(&p.method) {
            Ok(method) => method,
            Err(message) => return Ok(message_error(message)),
        };
        let path = match normalize_api_path(&p.path) {
            Ok(path) => path,
            Err(message) => return Ok(message_error(message)),
        };
        let body = match parse_optional_body(p.json_body.as_deref()) {
            Ok(body) => body,
            Err(message) => return Ok(message_error(message)),
        };
        self.forward_request(method, path, body).await
    }

    // -- Tranche 5 (Phase 8 contract section 3): skills,
    // heartbeat-context, workspace-runtime reads, and the two
    // loud-error-only families (workspace control, connection
    // intents). No request is made for the loud-error tools.

    #[tool(
        name = "connections_search",
        description = "Search connections across tool, channel/email, and AI purposes with a service name or natural-language description (up to 4000 characters). Storing a company or personal credential in Paperclip Secrets is a separate operation: use search_api for secret metadata and secure human-entry guidance, not external provider discovery. Choose the relevant method and inspect its management capabilities. For user-requested configuration, discover and call the existing REST operation with search_api/call_api; reuse saved drafts and hand off only required human authentication or consent. Use connection_request for missing access or required user input. Also discovers verified external aggregator apps. Use first when asked to connect a service or usable access is uncertain; respect the returned instruction, recorded declines, and exact providerQuestion. Do not use for arbitrary MCP URLs. Search is read-only."
    )]
    async fn connections_search(
        &self,
        params: Parameters<ConnectionsSearchParam>,
    ) -> Result<CallToolResult, McpError> {
        let p = params.0;
        if p.query.chars().count() > 4000 {
            return Ok(message_error(
                "query must be at most 4000 characters".to_owned(),
            ));
        }
        Ok(message_error(CONNECTION_INTENT_UNAVAILABLE.to_owned()))
    }

    #[tool(
        name = "connection_request",
        description = "Request the service identifier returned by connections_search. For an existing connection with missing agent access, pass connectionId and the exact required toolNames to create an embedded Grant access card; only the human can approve it. Follow the search instruction; aggregator routes require the saved provider-selection interaction ID. Only this tool creates the real setup card. If user action is needed, finish independent work, then yield without retrying or asking for credentials in comments."
    )]
    async fn connection_request(
        &self,
        params: Parameters<ConnectionRequestParam>,
    ) -> Result<CallToolResult, McpError> {
        let p = params.0;
        let service_len = p.service.trim().chars().count();
        if service_len == 0 || service_len > 120 {
            return Ok(message_error(
                "service must be 1..120 characters after trimming".to_owned(),
            ));
        }
        for (field, value) in [
            ("connectionId", &p.connection_id),
            ("selectionInteractionId", &p.selection_interaction_id),
        ] {
            if let Some(raw) = value
                && !is_guid_shape(raw.trim())
            {
                return Ok(message_error(format!("{field} must be a UUID")));
            }
        }
        if let Some(target) = &p.target_service {
            let trimmed = target.trim();
            let valid = (1..=80).contains(&trimmed.len())
                && trimmed.bytes().enumerate().all(|(index, byte)| {
                    byte.is_ascii_lowercase()
                        || byte.is_ascii_digit()
                        || (byte == b'-' && index > 0)
                });
            if !valid {
                return Ok(message_error(
                    "targetService must match ^[a-z0-9][a-z0-9-]{0,79}$".to_owned(),
                ));
            }
        }
        if let Some(tool_names) = &p.tool_names {
            if tool_names.is_empty() || tool_names.len() > 20 {
                return Ok(message_error(
                    "toolNames must contain 1..20 entries".to_owned(),
                ));
            }
            let mut seen: Vec<&str> = Vec::with_capacity(tool_names.len());
            for name in tool_names {
                let trimmed = name.trim();
                if trimmed.is_empty() || trimmed.chars().count() > 160 {
                    return Ok(message_error(
                        "toolNames entries must be 1..160 characters after trimming".to_owned(),
                    ));
                }
                if seen.contains(&trimmed) {
                    return Ok(message_error("toolNames must be unique".to_owned()));
                }
                seen.push(trimmed);
            }
        }
        Ok(message_error(CONNECTION_INTENT_UNAVAILABLE.to_owned()))
    }

    #[tool(
        name = "paperclipListSkills",
        description = "List the company skill library (all installed skills, independent of which agents have them enabled)"
    )]
    async fn paperclip_list_skills(
        &self,
        params: Parameters<CompanyParam>,
    ) -> Result<CallToolResult, McpError> {
        match self.resolve_company(params.0.company_id) {
            Ok(cid) => {
                self.forward_get("GET", format!("/api/companies/{}/skills", esc(&cid)))
                    .await
            }
            Err(message) => Ok(company_required(message)),
        }
    }

    #[tool(
        name = "paperclipGetHeartbeatContext",
        description = "Get compact heartbeat context for an issue"
    )]
    async fn paperclip_get_heartbeat_context(
        &self,
        params: Parameters<HeartbeatContextParam>,
    ) -> Result<CallToolResult, McpError> {
        let p = params.0;
        let qs = query_string(&[("wakeCommentId", p.wake_comment_id)]);
        self.forward_get(
            "GET",
            format!("/api/issues/{}/heartbeat-context{qs}", esc(&p.issue_id)),
        )
        .await
    }

    #[tool(
        name = "paperclipGetIssueWorkspaceRuntime",
        description = "Get the current execution workspace and runtime services for an issue, including service URLs"
    )]
    async fn paperclip_get_issue_workspace_runtime(
        &self,
        params: Parameters<IssueIdParam>,
    ) -> Result<CallToolResult, McpError> {
        let issue_id = params.0.issue_id;
        let path = format!("/api/issues/{}/heartbeat-context", esc(&issue_id));
        match self.fetch_issue_workspace_runtime(&issue_id).await {
            Ok((context, workspace, services)) => Ok(success(json!({
                "context": context,
                "workspace": workspace,
                "runtimeServices": services,
            }))),
            Err(err) => Ok(tool_error(&err, "GET", &path)),
        }
    }

    /// Loud-error only this phase (contract 3.4): start/stop/restart
    /// spawns real commands upstream; no runtime-command runner
    /// contract exists yet, so no request is made and no fake
    /// success is returned.
    #[tool(
        name = "paperclipControlIssueWorkspaceServices",
        description = "Start, stop, or restart the current issue execution workspace runtime services"
    )]
    async fn paperclip_control_issue_workspace_services(
        &self,
        params: Parameters<ControlWorkspaceServicesParam>,
    ) -> Result<CallToolResult, McpError> {
        let p = params.0;
        if p.issue_id.trim().is_empty() {
            return Ok(message_error("issueId is required".to_owned()));
        }
        if p.service_index.is_some_and(|index| index < 0) {
            return Ok(message_error(
                "serviceIndex must be a non-negative integer".to_owned(),
            ));
        }
        if !matches!(p.action.as_str(), "start" | "stop" | "restart") {
            return Ok(message_error(format!(
                "action must be one of start, stop, restart; got {:?}",
                p.action
            )));
        }
        Ok(message_error(
            "paperclipControlIssueWorkspaceServices is not available: workspace runtime control execution is deferred (no command runner)"
                .to_owned(),
        ))
    }

    /// Read-only 1s poll of the heartbeat-context runtime services
    /// (upstream shape): ready service -> `{workspace, service}`;
    /// deadline -> `{timedOut: true, latestWorkspace,
    /// latestRuntimeServices}` (honest timeout, never fake ready).
    #[tool(
        name = "paperclipWaitForIssueWorkspaceService",
        description = "Wait until an issue execution workspace runtime service is running and has a URL when one is exposed"
    )]
    async fn paperclip_wait_for_issue_workspace_service(
        &self,
        params: Parameters<WaitWorkspaceServiceParam>,
    ) -> Result<CallToolResult, McpError> {
        let p = params.0;
        let timeout_seconds = p.timeout_seconds.unwrap_or(60);
        if !(1..=300).contains(&timeout_seconds) {
            return Ok(message_error(format!(
                "timeoutSeconds must be between 1 and 300; got {timeout_seconds}"
            )));
        }
        let path = format!("/api/issues/{}/heartbeat-context", esc(&p.issue_id));
        let deadline =
            std::time::Instant::now() + std::time::Duration::from_secs(timeout_seconds as u64);
        // Ready predicate over one poll's services (upstream
        // `selectRuntimeService` + running/not-unhealthy).
        let ready_service = |services: &[Value]| {
            select_runtime_service(
                services,
                p.runtime_service_id.as_deref(),
                p.service_name.as_deref(),
            )
            .filter(|service| {
                service.get("status").and_then(Value::as_str) == Some("running")
                    && service.get("healthStatus").and_then(Value::as_str) != Some("unhealthy")
            })
            .cloned()
        };
        let (mut latest_workspace, mut latest_services) =
            match self.fetch_issue_workspace_runtime(&p.issue_id).await {
                Ok((_context, workspace, services)) => (workspace, services),
                Err(err) => return Ok(tool_error(&err, "GET", &path)),
            };
        loop {
            if let Some(service) = ready_service(&latest_services) {
                return Ok(success(json!({
                    "workspace": latest_workspace,
                    "service": service,
                })));
            }
            if std::time::Instant::now() >= deadline {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(1000)).await;
            match self.fetch_issue_workspace_runtime(&p.issue_id).await {
                Ok((_context, workspace, services)) => {
                    latest_workspace = workspace;
                    latest_services = services;
                }
                Err(err) => return Ok(tool_error(&err, "GET", &path)),
            }
        }
        Ok(success(json!({
            "timedOut": true,
            "latestWorkspace": latest_workspace,
            "latestRuntimeServices": latest_services,
        })))
    }
}

/// Upstream `parseOptionalJson` (`tools.ts`): absent or blank input is
/// `{}`; anything else must parse as JSON before a request is sent.
fn parse_optional_json(raw: Option<&str>) -> Result<Value, String> {
    match raw {
        None => Ok(json!({})),
        Some(text) if text.trim().is_empty() => Ok(json!({})),
        Some(text) => serde_json::from_str(text)
            .map_err(|err| format!("payloadJson is not valid JSON: {err}")),
    }
}

/// `parseOptionalJson` variant for `paperclipApiRequest` bodies:
/// absent or blank input means no body (`None`); anything else must
/// parse as JSON before a request is sent.
fn parse_optional_body(raw: Option<&str>) -> Result<Option<Value>, String> {
    match raw {
        None => Ok(None),
        Some(text) if text.trim().is_empty() => Ok(None),
        Some(text) => serde_json::from_str(text)
            .map(Some)
            .map_err(|err| format!("jsonBody is not valid JSON: {err}")),
    }
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// True when `bytes[at..at+3]` is the percent-encoding of `byte`
/// (hex case-insensitive, e.g. `%2e`/`%2E` for `.`).
fn pct_byte(bytes: &[u8], at: usize, byte: u8) -> bool {
    bytes.len() > at + 2
        && bytes[at] == b'%'
        && hex_value(bytes[at + 1]) == Some(byte >> 4)
        && hex_value(bytes[at + 2]) == Some(byte & 0xF)
}

/// True when `path` contains a `..` traversal, raw or percent-encoded
/// (`%2e%2e`, `.%2e`, `%2e.` via one decode pass over `%2e`/`%2f`/`%5c`;
/// double-encoded input such as `%252e` decodes only once to the
/// harmless literal `%2e` segment, matching one server decode pass).
fn contains_traversal(path: &str) -> bool {
    let bytes = path.as_bytes();
    let mut decoded = String::with_capacity(path.len());
    let mut i = 0;
    while i < bytes.len() {
        if pct_byte(bytes, i, b'.') {
            decoded.push('.');
            i += 3;
        } else if pct_byte(bytes, i, b'/') {
            decoded.push('/');
            i += 3;
        } else if pct_byte(bytes, i, b'\\') {
            decoded.push('\\');
            i += 3;
        } else {
            // Push one full UTF-8 char verbatim.
            let ch_len = utf8_len(bytes[i]);
            if i + ch_len <= bytes.len()
                && let Ok(s) = std::str::from_utf8(&bytes[i..i + ch_len])
            {
                decoded.push_str(s);
            }
            i += ch_len.max(1);
        }
    }
    decoded.contains("..")
}

fn utf8_len(lead: u8) -> usize {
    if lead < 0x80 {
        1
    } else if lead >= 0xF0 {
        4
    } else if lead >= 0xE0 {
        3
    } else if lead >= 0xC0 {
        2
    } else {
        1
    }
}

/// `paperclipApiRequest` path guard (Phase 6 contract section 5.2,
/// upstream guard ported and hardened): the path must start with
/// `/`, must not traverse (`..` raw or percent-encoded), must not be
/// absolute or scheme-relative, and must not contain backslashes.
/// Returns the `/api`-prefixed Rust form: an existing `/api` or
/// `/api/...` path is used verbatim (never double-prefixed); any
/// other leading-`/` path gets `/api` prepended.
fn normalize_api_path(raw: &str) -> Result<String, String> {
    let reject = |why: &str| {
        format!("path must start with / and be relative to /api, and must not contain '..' ({why})")
    };
    if raw.is_empty() {
        return Err(reject("path is empty"));
    }
    if raw.contains('\\') {
        return Err(reject("backslash paths are not allowed"));
    }
    if !raw.starts_with('/') {
        return Err(reject("path must start with /"));
    }
    if raw.starts_with("//") {
        return Err(reject("scheme-relative paths are not allowed"));
    }
    if raw.contains("://") {
        return Err(reject("absolute URLs are not allowed"));
    }
    if contains_traversal(raw) {
        return Err(reject("path traversal is not allowed"));
    }
    if raw == "/api" || raw.starts_with("/api/") {
        Ok(raw.to_owned())
    } else {
        Ok(format!("/api{raw}"))
    }
}

/// Validate the `paperclipApiRequest` verb (upstream zod enum,
/// exact uppercase). Any other value is a tool error, no request.
fn api_request_method(raw: &str) -> Result<&'static str, String> {
    match raw {
        "GET" => Ok("GET"),
        "POST" => Ok("POST"),
        "PUT" => Ok("PUT"),
        "PATCH" => Ok("PATCH"),
        "DELETE" => Ok("DELETE"),
        other => Err(format!(
            "method must be one of GET, POST, PUT, PATCH, DELETE; got {other:?}"
        )),
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
struct IssueIdParam {
    issue_id: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
struct GetCommentParam {
    issue_id: String,
    comment_id: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
struct GoalIdParam {
    goal_id: String,
}

/// Free-form arguments shared by `paperclipCreateIssue`,
/// `paperclipCreateApproval`, `paperclipAddComment`, and
/// `paperclipUpdateIssue`: the id field (`companyId` or `issueId`) is
/// extracted and every other field is forwarded verbatim. Flattened so
/// the advertised schema is a root `object` (rmcp rejects a bare
/// `Value` parameter schema).
#[derive(Debug, Deserialize, JsonSchema)]
struct CreateIssueParam {
    #[serde(flatten)]
    fields: serde_json::Map<String, Value>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
struct ApprovalIdParam {
    approval_id: String,
}

/// Mirrors upstream `approvalDecisionSchema` (`tools.ts`): `action` is
/// one of `approve|reject|requestRevision|resubmit`; validated before
/// any request is sent.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
struct ApprovalDecisionParam {
    approval_id: String,
    action: String,
    decision_note: Option<String>,
    payload_json: Option<String>,
}

/// Mirrors upstream `checkoutIssueToolSchema` (`tools.ts`).
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
struct CheckoutIssueParam {
    issue_id: String,
    agent_id: Option<String>,
    expected_statuses: Option<Vec<String>>,
}

/// Mirrors upstream `linkIssueApprovalSchema` plus `issueId`
/// (`tools.ts`): both ids are required strings.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
struct LinkIssueApprovalParam {
    issue_id: String,
    approval_id: String,
}

/// Mirrors upstream approval-comment tool schema (`tools.ts`):
/// `approvalId` plus a required `body` string.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
struct AddApprovalCommentParam {
    approval_id: String,
    body: String,
}

/// Mirrors upstream `paperclipListDocuments` (`tools.ts`) plus the
/// contract section 5 `includeSystem` filter.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
struct ListDocumentsParam {
    issue_id: String,
    include_system: Option<bool>,
}

/// Mirrors upstream document-by-key tool schemas (`tools.ts`).
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
struct DocumentKeyParam {
    issue_id: String,
    key: String,
}

/// Mirrors upstream `upsertDocumentToolSchema` (`tools.ts`):
/// `format` defaults to `markdown` at forward time.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
struct UpsertDocumentParam {
    issue_id: String,
    key: String,
    title: Option<String>,
    format: Option<String>,
    body: String,
    change_summary: Option<String>,
    base_revision_id: Option<String>,
}

/// Mirrors upstream restore-revision tool schema (`tools.ts`).
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
struct RestoreDocumentRevisionParam {
    issue_id: String,
    key: String,
    revision_id: String,
}

/// Common shape of the four upstream interaction-create tool
/// schemas (`tools.ts`), widened per Phase 7 contract section 5
/// with `resolverPolicy`/`addresseeAgentId`/`addresseeUserId`.
/// `payload` is forwarded verbatim; the server validates it.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
struct CreateInteractionParam {
    issue_id: String,
    idempotency_key: Option<String>,
    source_comment_id: Option<String>,
    source_run_id: Option<String>,
    title: Option<String>,
    summary: Option<String>,
    resolver_policy: Option<String>,
    addressee_agent_id: Option<String>,
    addressee_user_id: Option<String>,
    continuation_policy: Option<String>,
    payload: Value,
}

/// Mirrors upstream `apiRequestSchema` (`tools.ts`).
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
struct ApiRequestParam {
    method: String,
    path: String,
    json_body: Option<String>,
}

/// Mirrors upstream `connectionsSearchInputSchema` (shared
/// validators): `query` defaults to `''`; bounds enforced in the
/// tool (no request is made this phase). `retryProviderChoice` is
/// schema parity only — the loud-error tool never reads it.
#[derive(Debug, Default, Deserialize, JsonSchema)]
#[allow(dead_code)]
#[serde(rename_all = "camelCase", default)]
struct ConnectionsSearchParam {
    query: String,
    retry_provider_choice: Option<bool>,
}

/// Mirrors upstream `connectionRequestInputSchema` (shared
/// validators): `service` 1..120 trimmed; `toolNames` 1..20 unique
/// trimmed 1..160 when present; bounds enforced in the tool.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
struct ConnectionRequestParam {
    service: String,
    connection_id: Option<String>,
    tool_names: Option<Vec<String>>,
    selection_interaction_id: Option<String>,
    target_service: Option<String>,
}

/// Mirrors upstream `paperclipGetHeartbeatContext` (`tools.ts`).
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
struct HeartbeatContextParam {
    issue_id: String,
    wake_comment_id: Option<String>,
}

/// Mirrors upstream `issueWorkspaceRuntimeControlSchema`
/// (`tools.ts`): `action` enum validated in the tool before the
/// loud deferred error. The target fields are schema parity only —
/// the loud-error tool never forwards them.
#[derive(Debug, Deserialize, JsonSchema)]
#[allow(dead_code)]
#[serde(rename_all = "camelCase")]
struct ControlWorkspaceServicesParam {
    issue_id: String,
    action: String,
    workspace_command_id: Option<String>,
    runtime_service_id: Option<String>,
    service_index: Option<i64>,
}

/// Mirrors upstream `waitForIssueWorkspaceServiceSchema`
/// (`tools.ts`): `timeoutSeconds` defaults to 60 in the tool.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
struct WaitWorkspaceServiceParam {
    issue_id: String,
    runtime_service_id: Option<String>,
    service_name: Option<String>,
    timeout_seconds: Option<i64>,
}

/// Run the stdio MCP server until stdin closes. All diagnostics go to
/// stderr; stdout is protocol-only.
pub async fn run_mcp(server: PaperclipMcpServer) -> anyhow::Result<i32> {
    let running = server
        .serve(rmcp::transport::stdio())
        .await
        .map_err(|e| anyhow::anyhow!("MCP stdio server failed to start: {e}"))?;
    running
        .waiting()
        .await
        .map_err(|e| anyhow::anyhow!("MCP stdio server task failed: {e}"))?;
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn api_path_normalization_prefixes_once() {
        assert_eq!(
            normalize_api_path("/companies/c-1/agents").unwrap(),
            "/api/companies/c-1/agents"
        );
        assert_eq!(
            normalize_api_path("/api/companies/c-1/agents").unwrap(),
            "/api/companies/c-1/agents",
            "already-prefixed paths are verbatim, never double-prefixed"
        );
        assert_eq!(normalize_api_path("/api").unwrap(), "/api");
        assert_eq!(
            normalize_api_path("/apixyz").unwrap(),
            "/api/apixyz",
            "only the /api segment counts as already prefixed"
        );
        assert_eq!(
            normalize_api_path("/issues/i-1?status=open").unwrap(),
            "/api/issues/i-1?status=open"
        );
    }

    #[test]
    fn api_path_guard_rejects_traversal_and_escapes() {
        for bad in [
            "",
            "companies/c-1/agents",
            "https://evil.example/x",
            "//evil.example/x",
            "/../secret",
            "/issues/../secret",
            "/issues/%2e%2e/secret",
            "/issues/%2E%2E/secret",
            "/issues/.%2e/secret",
            "/issues/%2e./secret",
            "/issues\\..\\secret",
            "/api/../secret",
        ] {
            assert!(normalize_api_path(bad).is_err(), "must reject {bad:?}");
        }
    }

    #[test]
    fn api_method_allowlist_is_exact() {
        for ok in ["GET", "POST", "PUT", "PATCH", "DELETE"] {
            assert_eq!(api_request_method(ok).unwrap(), ok);
        }
        for bad in ["get", "FETCH", "", "OPTIONS", "HEAD"] {
            assert!(api_request_method(bad).is_err(), "must reject {bad:?}");
        }
    }

    #[test]
    fn optional_body_absent_blank_and_parsed() {
        assert_eq!(parse_optional_body(None).unwrap(), None);
        assert_eq!(parse_optional_body(Some("  ")).unwrap(), None);
        assert_eq!(
            parse_optional_body(Some("{\"a\":1}")).unwrap(),
            Some(json!({"a": 1}))
        );
        assert!(parse_optional_body(Some("{nope")).is_err());
    }
}
