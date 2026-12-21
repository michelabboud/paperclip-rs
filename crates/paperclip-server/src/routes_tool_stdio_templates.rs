//! Admin stdio command templates (W3-25; plan
//! `docs/plans/parity/w3-25-stdio-templates.md`): list/create/disable
//! over migration 0096, builtins as code constants. Live spawn and
//! write-time enforcement deferred loud (D25/D26, W3-22b).

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use paperclip_db::{NewToolStdioCommandTemplate, ToolStdioCommandTemplateRow};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::AppState;
use crate::auth::Actor;
use crate::error::ApiError;
use crate::routes_access::permission_held;
use crate::routes_github_oauth::rfc3339_now;
use crate::routes_tool_gallery::{board_membership, parse_company};

pub fn routes() -> axum::Router<AppState> {
    axum::Router::new()
        .route(
            "/api/companies/{company_id}/tools/stdio-templates",
            get(list_handler).post(create_handler),
        )
        .route(
            "/api/companies/{company_id}/tools/stdio-templates/{template_id}/disable",
            post(disable_handler),
        )
}

fn validation_error() -> ApiError {
    ApiError::bad_request("Validation error")
}

async fn require_tools_admin(
    state: &AppState,
    actor: &Actor,
    company_id: Uuid,
) -> Result<String, ApiError> {
    let membership = board_membership(state, actor, company_id).await?;
    if !permission_held(state, actor, company_id, "tools:admin").await? {
        return Err(ApiError::forbidden("Missing permission: tools:admin"));
    }
    Ok(membership.user_id)
}

fn json_response(status: StatusCode, value: Value) -> Response {
    (status, Json(value)).into_response()
}

async fn log_template_activity(
    state: &AppState,
    company_id: Uuid,
    actor_user: &str,
    action: &str,
    entity_id: &str,
    details: Value,
) -> Result<(), ApiError> {
    state
        .store
        .log_activity(
            company_id,
            "user",
            actor_user,
            action,
            "tool_stdio_command_template",
            entity_id,
            None,
            None,
            &details,
        )
        .await?;
    Ok(())
}

// ----------------------------------------------------------------
// Builtin templates (TS APPROVED_STDIO_TEMPLATES, tool-access.ts:248)
// ----------------------------------------------------------------

fn tool_json(name: &str, description: &str, input_schema: Value, annotations: Value) -> Value {
    json!({
        "name": name,
        "title": Value::Null,
        "description": description,
        "inputSchema": input_schema,
        "annotations": annotations,
    })
}

fn object_schema(properties: Value, required: &[&str]) -> Value {
    json!({
        "type": "object",
        "properties": properties,
        "required": required,
    })
}

fn builtin_templates() -> Vec<Value> {
    let sheets_spreadsheet = object_schema(
        json!({ "spreadsheetId": { "type": "string", "minLength": 1 } }),
        &["spreadsheetId"],
    );
    let sheets_range = object_schema(
        json!({
            "spreadsheetId": { "type": "string", "minLength": 1 },
            "range": { "type": "string", "minLength": 1, "maxLength": 500 },
        }),
        &["spreadsheetId", "range"],
    );
    let sheets_write = json!({
        "type": "object",
        "properties": {
            "spreadsheetId": { "type": "string", "minLength": 1 },
            "range": { "type": "string", "minLength": 1, "maxLength": 500 },
            "values": {
                "type": "array",
                "minItems": 1,
                "items": {
                    "type": "array",
                    "items": {
                        "anyOf": [
                            { "type": "string" },
                            { "type": "number" },
                            { "type": "boolean" },
                            { "type": "null" },
                        ],
                    },
                },
            },
            "valueInputOption": {
                "type": "string",
                "enum": ["RAW", "USER_ENTERED"],
                "default": "RAW",
            },
        },
        "required": ["spreadsheetId", "range", "values"],
    });
    let empty_schema = json!({ "type": "object", "properties": {} });
    let mut templates = vec![
        json!({
            "templateId": "paperclip.echo-calculator-time",
            "name": "Paperclip Echo / Calculator / Time fixture",
            "command": Value::Null,
            "args": [],
            "envKeys": [],
            "tools": [
                tool_json("echo", "Return the provided message.",
                    object_schema(json!({ "message": { "type": "string" } }), &["message"]),
                    json!({ "readOnlyHint": true })),
                tool_json("add", "Add two numbers.",
                    object_schema(json!({
                        "a": { "type": "number" },
                        "b": { "type": "number" },
                    }), &["a", "b"]),
                    json!({ "readOnlyHint": true })),
                tool_json("now", "Return the current server time.",
                    empty_schema.clone(), json!({ "readOnlyHint": true })),
                tool_json("fail_with_code", "Deterministically fail with a requested status code.",
                    object_schema(json!({ "code": { "type": "number" } }), &["code"]),
                    json!({ "readOnlyHint": true })),
            ],
        }),
        json!({
            "templateId": "paperclip.synthetic-todo-kv",
            "name": "Paperclip Synthetic Todo / KV fixture",
            "command": Value::Null,
            "args": [],
            "envKeys": [],
            "tools": [
                tool_json("list_items", "List synthetic todo items.", empty_schema.clone(), json!({ "readOnlyHint": true })),
                tool_json("create_item", "Create a synthetic todo item.", empty_schema.clone(), json!({ "readOnlyHint": false })),
                tool_json("mark_done", "Mark a synthetic todo item done.", empty_schema.clone(), json!({ "readOnlyHint": false })),
                tool_json("delete_item", "Delete a synthetic todo item.", empty_schema.clone(), json!({ "destructiveHint": true })),
                tool_json("get_value", "Read a synthetic KV value.", empty_schema.clone(), json!({ "readOnlyHint": true })),
                tool_json("set_value", "Write a synthetic KV value.", empty_schema.clone(), json!({ "readOnlyHint": false })),
            ],
        }),
        json!({
            "templateId": "paperclip.cognee-cloud",
            "name": "Cognee Cloud",
            "command": Value::Null,
            "args": [],
            "envKeys": ["COGNEE_BASE_URL", "COGNEE_API_KEY"],
            "tools": [
                tool_json("remember", "Store text in a Cognee dataset or session.",
                    json!({
                        "type": "object",
                        "properties": {
                            "data": { "type": "string" },
                            "dataset_name": { "type": "string" },
                            "session_id": { "type": "string" },
                            "custom_prompt": { "type": "string" },
                        },
                        "required": ["data"],
                        "additionalProperties": false,
                    }), json!({ "readOnlyHint": false })),
                tool_json("recall", "Search Cognee memory, optionally within named datasets or a session.",
                    json!({
                        "type": "object",
                        "properties": {
                            "query": { "type": "string" },
                            "search_type": { "type": "string" },
                            "datasets": { "type": "string" },
                            "session_id": { "type": "string" },
                            "system_prompt": { "type": "string" },
                            "top_k": { "type": "integer", "minimum": 1, "default": 15 },
                        },
                        "required": ["query"],
                        "additionalProperties": false,
                    }), json!({ "readOnlyHint": true })),
                tool_json("forget", "Permanently delete a Cognee dataset, or all owned memory when everything is true.",
                    json!({
                        "type": "object",
                        "properties": {
                            "dataset": { "type": "string" },
                            "everything": { "type": "boolean", "default": false },
                        },
                        "additionalProperties": false,
                    }), json!({ "destructiveHint": true })),
            ],
        }),
        json!({
            "templateId": "paperclip.google-sheets",
            "name": "Google Sheets",
            "command": "paperclip-google-sheets-mcp-server",
            "args": [],
            "envKeys": [
                "GOOGLE_SHEETS_SERVICE_ACCOUNT_JSON",
                "GOOGLE_SHEETS_SERVICE_ACCOUNT_JSON_PATH",
                "GOOGLE_SHEETS_ALLOWED_SPREADSHEET_IDS",
            ],
            "tools": [
                tool_json("list_spreadsheets",
                    "List the Google Sheets spreadsheets configured in this connection allowlist.",
                    empty_schema.clone(), json!({ "readOnlyHint": true })),
                tool_json("get_spreadsheet_info",
                    "Get spreadsheet metadata and sheet tab information for an allowlisted spreadsheet.",
                    sheets_spreadsheet.clone(), json!({ "readOnlyHint": true })),
                tool_json("read_values",
                    "Read cell values from an allowlisted spreadsheet range.",
                    sheets_range.clone(), json!({ "readOnlyHint": true })),
                tool_json("search_rows",
                    "Search rows in an allowlisted spreadsheet range.",
                    json!({
                        "type": "object",
                        "properties": {
                            "spreadsheetId": { "type": "string", "minLength": 1 },
                            "range": { "type": "string", "minLength": 1, "maxLength": 500 },
                            "query": { "type": "string", "minLength": 1 },
                            "caseSensitive": { "type": "boolean", "default": false },
                            "maxResults": { "type": "integer", "minimum": 1, "maximum": 500, "default": 50 },
                        },
                        "required": ["spreadsheetId", "range", "query"],
                    }), json!({ "readOnlyHint": true })),
                tool_json("append_rows",
                    "Append rows to an allowlisted spreadsheet range.",
                    sheets_write.clone(), json!({ "readOnlyHint": false })),
                tool_json("update_values",
                    "Update values in an allowlisted spreadsheet range.",
                    sheets_write.clone(), json!({ "readOnlyHint": false })),
                tool_json("add_sheet_tab",
                    "Add a sheet tab to an allowlisted spreadsheet.",
                    json!({
                        "type": "object",
                        "properties": {
                            "spreadsheetId": { "type": "string", "minLength": 1 },
                            "title": { "type": "string", "minLength": 1, "maxLength": 100 },
                            "rowCount": { "type": "integer", "minimum": 1, "maximum": 1000000 },
                            "columnCount": { "type": "integer", "minimum": 1, "maximum": 18278 },
                        },
                        "required": ["spreadsheetId", "title"],
                    }), json!({ "readOnlyHint": false })),
                tool_json("clear_values",
                    "Clear values in an allowlisted spreadsheet range.",
                    sheets_range.clone(), json!({ "destructiveHint": true })),
                tool_json("delete_rows",
                    "Delete rows from an allowlisted spreadsheet tab.",
                    json!({
                        "type": "object",
                        "properties": {
                            "spreadsheetId": { "type": "string", "minLength": 1 },
                            "sheetId": { "type": "integer", "minimum": 0 },
                            "startIndex": { "type": "integer", "minimum": 0 },
                            "endIndex": { "type": "integer", "minimum": 1 },
                        },
                        "required": ["spreadsheetId", "sheetId", "startIndex", "endIndex"],
                    }), json!({ "destructiveHint": true })),
            ],
        }),
    ];
    templates.sort_by(|a, b| {
        a["templateId"]
            .as_str()
            .unwrap_or_default()
            .cmp(b["templateId"].as_str().unwrap_or_default())
    });
    templates
}

fn builtin_template_json(raw: &Value) -> Value {
    let name = raw["name"].as_str().unwrap_or_default();
    json!({
        "templateId": raw["templateId"].clone(),
        "name": name,
        "title": name,
        "description": Value::Null,
        "status": "active",
        "source": "built_in",
        "command": raw["command"].clone(),
        "args": raw["args"].clone(),
        "envKeys": raw["envKeys"].clone(),
        "tools": raw["tools"].clone(),
    })
}

fn builtin_by_id(template_id: &str) -> Option<Value> {
    builtin_templates()
        .into_iter()
        .find(|raw| raw["templateId"].as_str() == Some(template_id))
        .map(|raw| builtin_template_json(&raw))
}

fn is_builtin(template_id: &str) -> bool {
    builtin_by_id(template_id).is_some()
}

/// TS `normalizeToolDescriptor` (descriptors.ts:32) mapped to the
/// wire shape used by `toStdioCommandTemplate`.
fn normalize_tool_descriptor(tool: &Value) -> Option<Value> {
    let record = tool.as_object()?;
    let name = record
        .get("name")
        .and_then(Value::as_str)?
        .trim()
        .to_owned();
    if name.is_empty() {
        return None;
    }
    let as_object = |value: Option<&Value>| -> Value {
        match value {
            Some(Value::Object(map)) => Value::Object(map.clone()),
            _ => json!({}),
        }
    };
    let input_schema = as_object(
        record
            .get("inputSchema")
            .or_else(|| record.get("input_schema")),
    );
    Some(json!({
        "name": name,
        "title": record.get("title").and_then(Value::as_str).map(|text| Value::String(text.to_owned())).unwrap_or(Value::Null),
        "description": record.get("description").and_then(Value::as_str).map(|text| Value::String(text.to_owned())).unwrap_or(Value::Null),
        "inputSchema": input_schema,
        "annotations": as_object(record.get("annotations")),
    }))
}

fn admin_template_json(row: &ToolStdioCommandTemplateRow) -> Value {
    let parse_array =
        |raw: &str| -> Value { serde_json::from_str::<Value>(raw).unwrap_or_else(|_| json!([])) };
    let tools: Vec<Value> = parse_array(&row.tools)
        .as_array()
        .cloned()
        .unwrap_or_default()
        .iter()
        .filter_map(normalize_tool_descriptor)
        .collect();
    json!({
        "id": row.id.to_string(),
        "companyId": row.company_id.to_string(),
        "templateId": row.template_key,
        "name": row.name,
        "title": row.name,
        "description": row.description.clone().map(|text| Value::String(text.to_owned())).unwrap_or(Value::Null),
        "status": row.status,
        "source": "admin",
        "command": row.command,
        "args": parse_array(&row.args),
        "envKeys": parse_array(&row.env_keys),
        "tools": tools,
        "createdByAgentId": row.created_by_agent_id.map(|id| id.to_string()).map(|text| Value::String(text.to_owned())).unwrap_or(Value::Null),
        "createdByUserId": row.created_by_user_id.clone().map(|text| Value::String(text.to_owned())).unwrap_or(Value::Null),
        "disabledAt": row.disabled_at.clone().map(|text| Value::String(text.to_owned())).unwrap_or(Value::Null),
        "createdAt": row.created_at,
        "updatedAt": row.updated_at,
    })
}

// ----------------------------------------------------------------
// Validation (TS validators/tool-access.ts:336-360)
// ----------------------------------------------------------------

fn valid_safe_key(value: &str) -> bool {
    let mut chars = value.chars();
    match chars.next() {
        Some(first) if first.is_ascii_alphanumeric() => {}
        _ => return false,
    }
    chars.all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | ':' | '-'))
}

fn valid_env_key(value: &str) -> bool {
    let mut chars = value.chars();
    match chars.next() {
        Some(first) if first.is_ascii_alphabetic() || first == '_' => {}
        _ => return false,
    }
    chars.all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
}

fn trimmed_string(
    object: &Map<String, Value>,
    key: &str,
    max: usize,
) -> Result<Option<String>, ApiError> {
    match object.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(raw)) => {
            let trimmed = raw.trim();
            if trimmed.chars().count() > max {
                return Err(validation_error());
            }
            Ok(Some(trimmed.to_owned()))
        }
        Some(_) => Err(validation_error()),
    }
}

struct CreateInput {
    template_id: String,
    name: String,
    description: Option<String>,
    command: String,
    args: Vec<String>,
    env_keys: Vec<String>,
    tools: Vec<Value>,
}

fn parse_create_body(body: &Value) -> Result<CreateInput, ApiError> {
    let object = body.as_object().ok_or_else(validation_error)?;
    let template_id = trimmed_string(object, "templateId", 160)?
        .filter(|value| !value.is_empty() && valid_safe_key(value))
        .ok_or_else(validation_error)?;
    let name = trimmed_string(object, "name", 160)?
        .filter(|value| !value.is_empty())
        .ok_or_else(validation_error)?;
    let description = match object.get("description") {
        None | Some(Value::Null) => None,
        Some(Value::String(raw)) => {
            if raw.chars().count() > 4000 {
                return Err(validation_error());
            }
            Some(raw.clone())
        }
        Some(_) => return Err(validation_error()),
    };
    let command = trimmed_string(object, "command", 2000)?
        .filter(|value| !value.is_empty())
        .ok_or_else(validation_error)?;
    let args = match object.get("args") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(items)) => {
            if items.len() > 100 {
                return Err(validation_error());
            }
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                let text = item.as_str().ok_or_else(validation_error)?;
                if text.chars().count() > 2000 {
                    return Err(validation_error());
                }
                out.push(text.to_owned());
            }
            out
        }
        Some(_) => return Err(validation_error()),
    };
    let env_keys = match object.get("envKeys") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(items)) => {
            if items.len() > 200 {
                return Err(validation_error());
            }
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                let text = item.as_str().ok_or_else(validation_error)?;
                let trimmed = text.trim();
                if trimmed.is_empty() || trimmed.chars().count() > 160 || !valid_env_key(trimmed) {
                    return Err(validation_error());
                }
                out.push(trimmed.to_owned());
            }
            out
        }
        Some(_) => return Err(validation_error()),
    };
    let tools = match object.get("tools") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(items)) => {
            if items.len() > 500 {
                return Err(validation_error());
            }
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                let tool = item.as_object().ok_or_else(validation_error)?;
                let _tool_name = trimmed_string(tool, "name", 240)?
                    .filter(|value| !value.is_empty())
                    .ok_or_else(validation_error)?;
                if let Some(title) = trimmed_string(tool, "title", 240)? {
                    let _ = title;
                }
                if let Some(Value::String(text)) = tool.get("description")
                    && text.chars().count() > 8000
                {
                    return Err(validation_error());
                }
                if let Some(description) = tool.get("description")
                    && !description.is_null()
                    && !description.is_string()
                {
                    return Err(validation_error());
                }
                if let Some(schema) = tool.get("inputSchema")
                    && !schema.is_null()
                    && !schema.is_object()
                {
                    return Err(validation_error());
                }
                if let Some(annotations) = tool.get("annotations")
                    && !annotations.is_null()
                    && !annotations.is_object()
                {
                    return Err(validation_error());
                }
                out.push(item.clone());
            }
            out
        }
        Some(_) => return Err(validation_error()),
    };
    Ok(CreateInput {
        template_id,
        name,
        description,
        command,
        args,
        env_keys,
        tools,
    })
}

fn parse_disable_body(body: &Value) -> Result<Option<String>, ApiError> {
    if body.is_null() {
        return Ok(None);
    }
    let object = body.as_object().ok_or_else(validation_error)?;
    match object.get("reason") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(raw)) => {
            let trimmed = raw.trim();
            if trimmed.chars().count() > 1000 {
                return Err(validation_error());
            }
            Ok(Some(trimmed.to_owned()))
        }
        Some(_) => Err(validation_error()),
    }
}

// ----------------------------------------------------------------
// Handlers
// ----------------------------------------------------------------

async fn list_handler(
    State(state): State<AppState>,
    actor: Actor,
    Path(raw_company): Path<String>,
) -> Result<Response, ApiError> {
    let company_id = parse_company(&raw_company)?;
    require_tools_admin(&state, &actor, company_id).await?;
    let mut templates: Vec<Value> = builtin_templates()
        .iter()
        .map(builtin_template_json)
        .collect();
    let admin_rows = state.store.list_stdio_command_templates(company_id).await?;
    templates.extend(admin_rows.iter().map(admin_template_json));
    Ok(json_response(
        StatusCode::OK,
        json!({ "templates": templates }),
    ))
}

async fn create_handler(
    State(state): State<AppState>,
    actor: Actor,
    Path(raw_company): Path<String>,
    body: Option<Json<Value>>,
) -> Result<Response, ApiError> {
    let body = body.map(|Json(value)| value).unwrap_or(Value::Null);
    let input = parse_create_body(&body)?;
    let company_id = parse_company(&raw_company)?;
    let actor_user = require_tools_admin(&state, &actor, company_id).await?;
    if is_builtin(&input.template_id) {
        return Err(ApiError::conflict(
            "A built-in stdio template already uses this templateId",
        ));
    }
    if state
        .store
        .get_stdio_command_template(company_id, &input.template_id)
        .await?
        .is_some()
    {
        return Err(ApiError::conflict(
            "A stdio command template already uses this templateId",
        ));
    }
    let normalized_tools: Vec<Value> = input
        .tools
        .iter()
        .filter_map(normalize_tool_descriptor)
        .collect();
    let row = state
        .store
        .create_stdio_command_template(
            company_id,
            &NewToolStdioCommandTemplate {
                template_key: input.template_id.clone(),
                name: input.name.clone(),
                description: input.description.clone(),
                command: input.command.clone(),
                args: Value::Array(
                    input
                        .args
                        .iter()
                        .map(|arg| Value::String(arg.clone()))
                        .collect(),
                )
                .to_string(),
                env_keys: Value::Array(
                    input
                        .env_keys
                        .iter()
                        .map(|key| Value::String(key.clone()))
                        .collect(),
                )
                .to_string(),
                tools: Value::Array(normalized_tools.clone()).to_string(),
                created_by_agent_id: None,
                created_by_user_id: Some(actor_user.clone()),
            },
        )
        .await?;
    let template = admin_template_json(&row);
    log_template_activity(
        &state,
        company_id,
        &actor_user,
        "tool_stdio_command_template.created",
        &row.id.to_string(),
        json!({
            "templateId": input.template_id,
            "command": input.command,
            "argCount": input.args.len(),
            "envKeyCount": input.env_keys.len(),
            "toolCount": normalized_tools.len(),
        }),
    )
    .await?;
    Ok(json_response(StatusCode::CREATED, template))
}

async fn disable_handler(
    State(state): State<AppState>,
    actor: Actor,
    Path((raw_company, template_id)): Path<(String, String)>,
    body: Option<Json<Value>>,
) -> Result<Response, ApiError> {
    let body = body.map(|Json(value)| value).unwrap_or(Value::Null);
    let reason = parse_disable_body(&body)?;
    let company_id = parse_company(&raw_company)?;
    let actor_user = require_tools_admin(&state, &actor, company_id).await?;
    if is_builtin(&template_id) {
        return Err(ApiError::validation(
            "Built-in stdio templates cannot be disabled",
        ));
    }
    let row = state
        .store
        .disable_stdio_command_template(company_id, &template_id, &rfc3339_now())
        .await?
        .ok_or_else(|| ApiError::not_found("Stdio command template not found"))?;
    log_template_activity(
        &state,
        company_id,
        &actor_user,
        "tool_stdio_command_template.disabled",
        &row.id.to_string(),
        json!({
            "templateId": row.template_key,
            "reason": reason.map(|text| Value::String(text.to_owned())).unwrap_or(Value::Null),
        }),
    )
    .await?;
    Ok(json_response(StatusCode::OK, admin_template_json(&row)))
}

// ----------------------------------------------------------------
// Resolution (TS resolveStdioTemplate; probe-time linkage, OD-10)
// ----------------------------------------------------------------

/// Resolved template usable for stored-descriptor probe/pubish:
/// raw descriptor values plus transport command/args (unused
/// until W3-22b live spawn).
#[allow(dead_code)] // command/args/env_keys consumed by W3-22b spawn
pub(crate) struct ResolvedStdioTemplate {
    pub template_id: String,
    pub command: Option<String>,
    pub args: Vec<String>,
    pub env_keys: Vec<String>,
    pub tools: Vec<Value>,
}

/// Builtin first, else active admin row, else the pinned 400.
pub(crate) async fn resolve_stdio_template(
    state: &AppState,
    company_id: Uuid,
    template_id: &str,
) -> Result<ResolvedStdioTemplate, ApiError> {
    let trimmed = template_id.trim();
    if let Some(builtin) = builtin_by_id(trimmed) {
        return Ok(ResolvedStdioTemplate {
            template_id: trimmed.to_owned(),
            command: builtin["command"].as_str().map(str::to_owned),
            args: builtin["args"]
                .as_array()
                .map(|items| {
                    items
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::to_owned)
                        .collect()
                })
                .unwrap_or_default(),
            env_keys: builtin["envKeys"]
                .as_array()
                .map(|items| {
                    items
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::to_owned)
                        .collect()
                })
                .unwrap_or_default(),
            tools: builtin["tools"].as_array().cloned().unwrap_or_default(),
        });
    }
    let row = state
        .store
        .get_stdio_command_template(company_id, trimmed)
        .await?;
    match row {
        Some(row) if row.status == "active" => {
            let parse_strings = |raw: &str| -> Vec<String> {
                serde_json::from_str::<Value>(raw)
                    .ok()
                    .and_then(|value| value.as_array().cloned())
                    .unwrap_or_default()
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            };
            Ok(ResolvedStdioTemplate {
                template_id: row.template_key.clone(),
                command: Some(row.command.clone()),
                args: parse_strings(&row.args),
                env_keys: parse_strings(&row.env_keys),
                tools: serde_json::from_str::<Value>(&row.tools)
                    .ok()
                    .and_then(|value| value.as_array().cloned())
                    .unwrap_or_default()
                    .iter()
                    .filter_map(normalize_tool_descriptor)
                    .collect(),
            })
        }
        _ => Err(ApiError::bad_request(
            "Local stdio MCP connections must use an approved templateId",
        )),
    }
}

#[cfg(test)]
mod stdio_templates_tests {
    use super::*;
    use crate::auth::BoardSource;
    use paperclip_db::Store;

    fn local_config() -> crate::config::Config {
        let home = std::env::temp_dir().join(format!(
            "paperclip-w325-route-test-{}-{}",
            std::process::id(),
            Uuid::new_v4()
        ));
        crate::config::Config::from_getter(|key| match key {
            "PAPERCLIP_HOME" => Some(home.to_string_lossy().into_owned()),
            _ => None,
        })
        .expect("local config")
    }

    async fn local_state() -> AppState {
        let store = Store::connect_memory().await.expect("memory store");
        AppState::new(store, local_config())
    }

    async fn seed_company(state: &AppState, prefix: &str) -> Uuid {
        state
            .store
            .create_company(&format!("Company {prefix}"), prefix)
            .await
            .expect("company")
            .id
    }

    async fn member_with_role(state: &AppState, cid: Uuid, role: &str, tag: &str) -> Uuid {
        let user = state
            .store
            .create_user(
                tag,
                &format!("{}-{}@x.io", tag.to_lowercase(), Uuid::new_v4()),
                None,
            )
            .await
            .expect("user");
        state
            .store
            .ensure_membership(cid, "user", &user.id.to_string(), Some(role))
            .await
            .expect("membership");
        user.id
    }

    fn session_board(user_id: Uuid, memberships: Vec<Uuid>) -> Actor {
        Actor::Board {
            user_id,
            source: BoardSource::Session,
            company_scope: None,
            instance_admin: false,
            memberships,
            read_only_companies: vec![],
            read_only: false,
            restricted_key: false,
        }
    }

    async fn respond(result: Result<Response, ApiError>) -> (StatusCode, Value) {
        let response = match result {
            Ok(response) => response,
            Err(error) => error.into_response(),
        };
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body");
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    async fn call_list(state: &AppState, actor: Actor, cid: Uuid) -> (StatusCode, Value) {
        respond(list_handler(State(state.clone()), actor, Path(cid.to_string())).await).await
    }

    async fn call_create(
        state: &AppState,
        actor: Actor,
        cid: Uuid,
        body: Value,
    ) -> (StatusCode, Value) {
        respond(
            create_handler(
                State(state.clone()),
                actor,
                Path(cid.to_string()),
                Some(Json(body)),
            )
            .await,
        )
        .await
    }

    async fn call_disable(
        state: &AppState,
        actor: Actor,
        cid: Uuid,
        template_id: &str,
        body: Value,
    ) -> (StatusCode, Value) {
        respond(
            disable_handler(
                State(state.clone()),
                actor,
                Path((cid.to_string(), template_id.to_owned())),
                Some(Json(body)),
            )
            .await,
        )
        .await
    }

    fn create_body() -> Value {
        json!({
            "templateId": "local.echo-admin",
            "name": "Echo Admin",
            "command": "node",
            "args": ["server.js"],
            "envKeys": ["MY_KEY"],
            "tools": [{
                "name": "echo",
                "description": "Echo.",
                "inputSchema": { "type": "object", "properties": { "message": { "type": "string" } } },
                "annotations": { "readOnlyHint": true },
            }],
        })
    }

    #[tokio::test]
    async fn list_builtins_sorted_no_admin() {
        let state = local_state().await;
        let cid = seed_company(&state, "T1").await;
        let user = member_with_role(&state, cid, "admin", "T1User").await;
        let (status, body) = call_list(&state, session_board(user, vec![cid]), cid).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let templates = body["templates"].as_array().expect("templates");
        assert_eq!(templates.len(), 4);
        let ids: Vec<&str> = templates
            .iter()
            .filter_map(|t| t["templateId"].as_str())
            .collect();
        assert_eq!(
            ids,
            vec![
                "paperclip.cognee-cloud",
                "paperclip.echo-calculator-time",
                "paperclip.google-sheets",
                "paperclip.synthetic-todo-kv",
            ]
        );
        assert!(templates.iter().all(|t| t["source"] == "built_in"));
        let cognee = &templates[0];
        assert_eq!(cognee["command"], Value::Null);
        assert_eq!(cognee["envKeys"][0], "COGNEE_BASE_URL");
        let sheets = &templates[2];
        assert_eq!(sheets["command"], "paperclip-google-sheets-mcp-server");
        assert_eq!(sheets["tools"].as_array().expect("tools").len(), 9);
    }

    #[tokio::test]
    async fn create_happy_201_and_duplicate_409() {
        let state = local_state().await;
        let cid = seed_company(&state, "T2").await;
        let user = member_with_role(&state, cid, "admin", "T2User").await;
        let (status, body) =
            call_create(&state, session_board(user, vec![cid]), cid, create_body()).await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        assert_eq!(body["templateId"], "local.echo-admin");
        assert_eq!(body["source"], "admin");
        assert_eq!(body["status"], "active");
        assert_eq!(body["companyId"], cid.to_string());
        assert_eq!(body["createdByUserId"], user.to_string());
        assert_eq!(body["tools"][0]["name"], "echo");
        assert_eq!(body["tools"][0]["title"], Value::Null);
        assert_eq!(body["envKeys"][0], "MY_KEY");
        let activity: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM activity_log WHERE company_id = ? AND action = 'tool_stdio_command_template.created'",
        )
        .bind(cid.to_string())
        .fetch_one(state.store.pool())
        .await
        .expect("activity");
        assert_eq!(activity, 1);
        let (status, body) =
            call_create(&state, session_board(user, vec![cid]), cid, create_body()).await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(
            body["error"],
            "A stdio command template already uses this templateId"
        );
        let mut builtin_body = create_body();
        builtin_body["templateId"] = json!("paperclip.synthetic-todo-kv");
        let (status, body) =
            call_create(&state, session_board(user, vec![cid]), cid, builtin_body).await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(
            body["error"],
            "A built-in stdio template already uses this templateId"
        );
    }

    #[tokio::test]
    async fn create_validation_400s() {
        let state = local_state().await;
        let cid = seed_company(&state, "T3").await;
        let user = member_with_role(&state, cid, "admin", "T3User").await;
        for mut body in [
            {
                let mut b = create_body();
                b["templateId"] = json!("Bad Id!");
                b
            },
            {
                let mut b = create_body();
                b["envKeys"] = json!(["9BAD"]);
                b
            },
            {
                let mut b = create_body();
                b["command"] = json!("");
                b
            },
            {
                let mut b = create_body();
                b["name"] = json!("   ");
                b
            },
            {
                let mut b = create_body();
                b["tools"] = json!([{}]);
                b
            },
        ] {
            let (status, resp) =
                call_create(&state, session_board(user, vec![cid]), cid, body.clone()).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{resp} {body}");
            assert_eq!(resp["error"], "Validation error");
            body["templateId"] = json!("local.other");
        }
    }

    #[tokio::test]
    async fn guards_admin_403_and_validate_first() {
        let state = local_state().await;
        let cid = seed_company(&state, "T4").await;
        let member = member_with_role(&state, cid, "viewer", "T4Member").await;
        let (status, body) = call_list(&state, session_board(member, vec![cid]), cid).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert_eq!(body["error"], "Missing permission: tools:admin");
        let (status, body) =
            call_create(&state, session_board(member, vec![cid]), cid, create_body()).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert_eq!(body["error"], "Missing permission: tools:admin");
        // Invalid body beats the admin check (TS validate middleware first).
        let (status, body) = call_create(
            &state,
            session_board(member, vec![cid]),
            cid,
            json!({ "templateId": "Bad Id!" }),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(body["error"], "Validation error");
    }

    #[tokio::test]
    async fn disable_happy_builtin_unknown_idempotent() {
        let state = local_state().await;
        let cid = seed_company(&state, "T5").await;
        let user = member_with_role(&state, cid, "admin", "T5User").await;
        let (status, created) =
            call_create(&state, session_board(user, vec![cid]), cid, create_body()).await;
        assert_eq!(status, StatusCode::CREATED, "{created}");
        let (status, body) = call_disable(
            &state,
            session_board(user, vec![cid]),
            cid,
            "local.echo-admin",
            json!({ "reason": "no longer needed" }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["status"], "disabled");
        assert!(body["disabledAt"].as_str().is_some_and(|v| !v.is_empty()));
        let first_disabled_at = body["disabledAt"].clone();
        // Idempotent re-disable keeps the stamp.
        let (status, body) = call_disable(
            &state,
            session_board(user, vec![cid]),
            cid,
            "local.echo-admin",
            json!({}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["disabledAt"], first_disabled_at);
        // Disabled rows still list.
        let (status, body) = call_list(&state, session_board(user, vec![cid]), cid).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let templates = body["templates"].as_array().expect("templates");
        assert_eq!(templates.len(), 5);
        assert_eq!(templates[4]["templateId"], "local.echo-admin");
        assert_eq!(templates[4]["status"], "disabled");
        let activity: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM activity_log WHERE company_id = ? AND action = 'tool_stdio_command_template.disabled'",
        )
        .bind(cid.to_string())
        .fetch_one(state.store.pool())
        .await
        .expect("activity");
        assert_eq!(activity, 2);
        // Builtin cannot disable.
        let (status, body) = call_disable(
            &state,
            session_board(user, vec![cid]),
            cid,
            "paperclip.synthetic-todo-kv",
            json!({}),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert_eq!(body["error"], "Built-in stdio templates cannot be disabled");
        // Unknown template.
        let (status, body) = call_disable(
            &state,
            session_board(user, vec![cid]),
            cid,
            "missing.template",
            json!({}),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body["error"], "Stdio command template not found");
    }

    #[tokio::test]
    async fn cross_company_isolation() {
        let state = local_state().await;
        let cid_a = seed_company(&state, "T6A").await;
        let cid_b = seed_company(&state, "T6B").await;
        let user_a = member_with_role(&state, cid_a, "admin", "T6UserA").await;
        let user_b = member_with_role(&state, cid_b, "admin", "T6UserB").await;
        let (status, _) = call_create(
            &state,
            session_board(user_a, vec![cid_a]),
            cid_a,
            create_body(),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);
        let (status, body) = call_list(&state, session_board(user_b, vec![cid_b]), cid_b).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["templates"].as_array().expect("templates").len(), 4);
        let (status, body) = call_disable(
            &state,
            session_board(user_b, vec![cid_b]),
            cid_b,
            "local.echo-admin",
            json!({}),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body["error"], "Stdio command template not found");
    }
}
