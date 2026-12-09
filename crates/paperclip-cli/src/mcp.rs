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
//! `paperclipAddComment`, and `paperclipUpdateIssue`.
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
