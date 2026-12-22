//! MCP connection skills lifecycle (W3-29; SEP-2640 host side).
//!
//! Port of TS `services/mcp-skills.ts` + `packages/shared/src/mcp-skills.ts`:
//! one row per MCP-published skill, board approval binds to the exact
//! manifest digest, every served file is size+SHA-256 verified (and
//! SKILL.md frontmatter deep-compared) on every read. Approve creates NO
//! `company_skills` row — delivery to agents is a per-run ephemeral
//! bundle (W3-29c).
//!
//! Deferred loudly (plan D1/D12, W3-29b): live discovery
//! (`server/discover` + `skills/list` during catalog refresh — no
//! production caller of `apply_entry`/`reconcile_listing` yet), live
//! `resources/read` on cache miss (callers answer the named 501
//! deferral), viewer/agent grant resolution on verified reads, the
//! `skills/get` refresh after verification failure, and run-start
//! loading. Frontmatter verification uses a YAML subset parser (plain/
//! quoted scalars, inline + block lists, numbers/bools/null): nested
//! maps and timestamps fail closed — TS parses full YAML; the workspace
//! has no YAML dependency and none may be added.

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use paperclip_db::{Store, ToolMcpSkillFields, ToolMcpSkillRow};

pub const MCP_SKILL_MAX_RESOURCES: usize = 512;
pub const MCP_SKILL_MAX_TOTAL_BYTES: i64 = 16 * 1024 * 1024;

/// One manifest file as listed by the MCP server.
#[derive(Debug, Clone, PartialEq)]
pub struct McpSkillResource {
    pub uri: String,
    pub digest: String,
    pub size: i64,
}

/// A validated `skills/list` / `skills/get` entry.
#[derive(Debug, Clone)]
pub struct McpSkillEntry {
    pub uri: String,
    pub frontmatter: Value,
    pub resources: McpSkillEntryResources,
}

#[derive(Debug, Clone)]
pub enum McpSkillEntryResources {
    Dynamic,
    Manifest(Vec<McpSkillResource>),
}

/// Outcome of `checkMcpSkillEntry` (shared :121).
#[derive(Debug)]
pub enum McpSkillEntryCheck {
    Ok(McpSkillEntry),
    Invalid {
        uri: Option<String>,
        /// `"invalid"` or `"too_large"` (stored as statusReason).
        reason: &'static str,
    },
}

/// Audit actor (TS `Actor` in services/mcp-skills.ts:32).
#[derive(Debug, Clone)]
pub struct McpSkillActor {
    pub actor_type: &'static str,
    pub actor_id: String,
    pub agent_id: Option<Uuid>,
    pub run_id: Option<Uuid>,
}

pub(crate) fn system_actor() -> McpSkillActor {
    McpSkillActor {
        actor_type: "system",
        actor_id: "mcp-skills".to_owned(),
        agent_id: None,
        run_id: None,
    }
}

fn is_sha256_digest(value: &str) -> bool {
    let Some(hex) = value.strip_prefix("sha256:") else {
        return false;
    };
    hex.len() == 64
        && hex
            .chars()
            .all(|c| c.is_ascii_digit() || ('a'..='f').contains(&c))
}

/// The skill root (skill URI without `/SKILL.md`), or None.
pub fn mcp_skill_root(skill_uri: &str) -> Option<&str> {
    skill_uri.strip_suffix("/SKILL.md")
}

/// The name recoverable from the skill URI's last segment.
pub fn mcp_skill_name_from_uri(skill_uri: &str) -> Option<String> {
    let root = mcp_skill_root(skill_uri)?;
    let segment = root.rsplit('/').next().unwrap_or(root);
    if segment.is_empty() {
        None
    } else {
        Some(segment.to_owned())
    }
}

/// A file path relative to the skill root, or None when outside the
/// skill or carrying an empty/`.`/`..` segment (shared :103).
pub fn mcp_skill_relative_path(skill_uri: &str, file_uri: &str) -> Option<String> {
    let root = mcp_skill_root(skill_uri)?;
    let prefix = format!("{root}/");
    let relative = file_uri.strip_prefix(&prefix)?;
    if relative.is_empty()
        || relative
            .split('/')
            .any(|segment| segment.is_empty() || segment == "." || segment == "..")
    {
        return None;
    }
    Some(relative.to_owned())
}

/// 1–64 chars, lowercase/digits/single hyphens, first char alphanumeric
/// (shared SKILL_NAME_RE).
fn is_valid_skill_name(name: &str) -> bool {
    let mut chars = name.chars();
    match chars.next() {
        Some(first) if first.is_ascii_lowercase() || first.is_ascii_digit() => {}
        _ => return false,
    }
    let mut previous_dash = false;
    for ch in chars {
        if !(ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '-') {
            return false;
        }
        if ch == '-' && previous_dash {
            return false;
        }
        previous_dash = ch == '-';
    }
    (1..=64).contains(&name.len())
}

/// Validate one entry against the spec's structural rules (shared :121).
pub fn check_mcp_skill_entry(value: &Value) -> McpSkillEntryCheck {
    let invalid = |uri: Option<String>| McpSkillEntryCheck::Invalid {
        uri,
        reason: "invalid",
    };
    let Some(entry) = value.as_object() else {
        return invalid(None);
    };
    let uri = entry.get("uri").and_then(Value::as_str).map(str::to_owned);
    let Some(uri) = uri else {
        return invalid(None);
    };
    if uri.len() > 2048 {
        return invalid(Some(uri));
    }
    let Some(frontmatter) = entry.get("frontmatter").filter(|v| v.is_object()) else {
        return invalid(Some(uri));
    };
    let name = frontmatter.get("name").and_then(Value::as_str);
    let description = frontmatter.get("description").and_then(Value::as_str);
    let Some((name, description)) = name.zip(description) else {
        return invalid(Some(uri));
    };
    if description.trim().is_empty() {
        return invalid(Some(uri));
    }
    if !is_valid_skill_name(name) {
        return invalid(Some(uri));
    }
    if mcp_skill_name_from_uri(&uri).as_deref() != Some(name) {
        return invalid(Some(uri));
    }
    let resources = entry.get("resources");
    if resources == Some(&Value::String("dynamic".to_owned())) {
        return McpSkillEntryCheck::Ok(McpSkillEntry {
            uri,
            frontmatter: frontmatter.clone(),
            resources: McpSkillEntryResources::Dynamic,
        });
    }
    let Some(resources) = resources.and_then(Value::as_array) else {
        return invalid(Some(uri));
    };
    if resources.len() > MCP_SKILL_MAX_RESOURCES {
        return McpSkillEntryCheck::Invalid {
            uri: Some(uri),
            reason: "too_large",
        };
    }
    let mut seen: Vec<String> = Vec::with_capacity(resources.len());
    let mut files: Vec<McpSkillResource> = Vec::with_capacity(resources.len());
    let mut total_bytes: i64 = 0;
    for item in resources {
        let Some(resource) = item.as_object() else {
            return invalid(Some(uri.clone()));
        };
        let file_uri = resource.get("uri").and_then(Value::as_str);
        let digest = resource.get("digest").and_then(Value::as_str);
        let size = resource.get("size").and_then(Value::as_i64);
        let (Some(file_uri), Some(digest), Some(size)) = (file_uri, digest, size) else {
            return invalid(Some(uri.clone()));
        };
        if !is_sha256_digest(digest) || size < 0 {
            return invalid(Some(uri.clone()));
        }
        if file_uri != uri && mcp_skill_relative_path(&uri, file_uri).is_none() {
            return invalid(Some(uri.clone()));
        }
        if seen.iter().any(|seen| seen == file_uri) {
            return invalid(Some(uri.clone()));
        }
        seen.push(file_uri.to_owned());
        total_bytes += size;
        files.push(McpSkillResource {
            uri: file_uri.to_owned(),
            digest: digest.to_owned(),
            size,
        });
    }
    if !seen.contains(&uri) {
        return invalid(Some(uri));
    }
    if total_bytes > MCP_SKILL_MAX_TOTAL_BYTES {
        return McpSkillEntryCheck::Invalid {
            uri: Some(uri),
            reason: "too_large",
        };
    }
    files.sort_by(|a, b| a.uri.cmp(&b.uri));
    McpSkillEntryCheck::Ok(McpSkillEntry {
        uri,
        frontmatter: frontmatter.clone(),
        resources: McpSkillEntryResources::Manifest(files),
    })
}

/// The digest a board approval binds to (services/mcp-skills.ts:40):
/// `sha256:` + SHA-256 of the JSON `[uri, digest, size]` triples sorted
/// by uri — order-free, size-sensitive.
pub fn mcp_skill_manifest_digest(resources: &[McpSkillResource]) -> String {
    let mut canonical: Vec<(&str, &str, i64)> = resources
        .iter()
        .map(|r| (r.uri.as_str(), r.digest.as_str(), r.size))
        .collect();
    canonical.sort_by(|a, b| a.0.cmp(b.0));
    let text = serde_json::to_string(&canonical).unwrap_or_default();
    format!("sha256:{}", hex_digest(text.as_bytes()))
}

fn hex_digest(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    for byte in digest {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

/// The `allowed-tools` a skill requests: list or space-separated string
/// (shared :166).
pub fn mcp_skill_requested_tools(frontmatter: &Value) -> Vec<String> {
    let tools: Vec<&str> = match frontmatter.get("allowed-tools") {
        Some(Value::Array(items)) => items.iter().filter_map(Value::as_str).collect(),
        Some(Value::String(text)) => text.split_whitespace().collect(),
        _ => Vec::new(),
    };
    tools
        .iter()
        .map(|tool| tool.trim())
        .filter(|tool| !tool.is_empty())
        .map(str::to_owned)
        .collect()
}

/// Manifest entry for a path relative to the skill root (TS :370):
/// strip one leading `./`, then exact-match relative paths.
pub fn mcp_skill_manifest_file<'a>(
    skill_uri: &str,
    manifest: &'a [McpSkillResource],
    relative_path: &str,
) -> Option<&'a McpSkillResource> {
    let normalized = relative_path.strip_prefix("./").unwrap_or(relative_path);
    manifest
        .iter()
        .find(|file| mcp_skill_relative_path(skill_uri, &file.uri).as_deref() == Some(normalized))
}

/// Parse a stored manifest JSON text (`[{uri,digest,size}]`) verbatim.
pub fn parse_manifest(text: &str) -> Vec<McpSkillResource> {
    let Ok(Value::Array(items)) = serde_json::from_str::<Value>(text) else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|item| {
            Some(McpSkillResource {
                uri: item.get("uri")?.as_str()?.to_owned(),
                digest: item.get("digest")?.as_str()?.to_owned(),
                size: item.get("size")?.as_i64()?,
            })
        })
        .collect()
}

/// Size, then SHA-256, of a file's raw bytes against its manifest entry
/// (TS :55). Err carries the internal text (never sent to clients).
pub fn verify_mcp_skill_file_bytes(
    bytes: &[u8],
    resource: &McpSkillResource,
) -> Result<(), String> {
    if bytes.len() as i64 != resource.size {
        return Err(format!(
            "The app served {} bytes for a file it listed as {} bytes.",
            bytes.len(),
            resource.size
        ));
    }
    if format!("sha256:{}", hex_digest(bytes)) != resource.digest {
        return Err("The app served a file that does not match its listed digest.".to_owned());
    }
    Ok(())
}

/// The SKILL.md frontmatter, compared field-by-field with the listed
/// frontmatter (TS :68; BOM stripped, fails closed). Uses the YAML
/// subset parser below — see module header for the divergence note.
pub fn verify_mcp_skill_frontmatter(markdown: &str, frontmatter: &Value) -> bool {
    let stripped = markdown.strip_prefix('\u{feff}').unwrap_or(markdown);
    let Some(parsed) = parse_frontmatter_subset(stripped) else {
        return false;
    };
    parsed == *frontmatter
}

/// Parse the leading `---` block (TS parseFrontmatterMarkdown framing:
/// starts with `---\n`, closes at the first `\n---\n`) into a JSON
/// object. Supports plain/quoted scalars, numbers, bools, null, inline
/// lists and indented block lists. Anything else (nested maps, block
/// scalars, anchors) is a parse failure. None ⇒ no/invalid frontmatter.
fn parse_frontmatter_subset(markdown: &str) -> Option<Value> {
    let normalized = markdown.replace("\r\n", "\n");
    let rest = normalized.strip_prefix("---\n")?;
    let closing = rest.find("\n---\n")?;
    let block = &rest[..closing];
    let mut map = serde_json::Map::new();
    let mut lines = block.lines().peekable();
    while let Some(line) = lines.next() {
        if line.trim().is_empty() || line.starts_with('#') {
            continue;
        }
        if line.starts_with([' ', '\t']) {
            return None;
        }
        let colon = line.find(':')?;
        let key = line[..colon].trim();
        if key.is_empty() {
            return None;
        }
        let raw = line[colon + 1..].trim();
        if raw.is_empty() {
            // Block list of `- item` lines, or an empty/null value.
            let mut items = Vec::new();
            let mut saw_item = false;
            while let Some(next) = lines.peek() {
                let trimmed = next.trim_start();
                if let Some(item) = trimmed.strip_prefix("- ") {
                    saw_item = true;
                    items.push(parse_yaml_scalar(item.trim())?);
                    lines.next();
                } else if trimmed == "-" {
                    saw_item = true;
                    items.push(Value::Null);
                    lines.next();
                } else {
                    break;
                }
            }
            map.insert(
                key.to_owned(),
                if saw_item {
                    Value::Array(items)
                } else {
                    Value::Null
                },
            );
            continue;
        }
        if raw.starts_with('[') {
            if !raw.ends_with(']') {
                return None;
            }
            let inner = raw[1..raw.len() - 1].trim();
            let mut items = Vec::new();
            if !inner.is_empty() {
                for part in split_inline_list(inner) {
                    items.push(parse_yaml_scalar(part.trim())?);
                }
            }
            map.insert(key.to_owned(), Value::Array(items));
            continue;
        }
        map.insert(key.to_owned(), parse_yaml_scalar(raw)?);
    }
    Some(Value::Object(map))
}

fn split_inline_list(inner: &str) -> Vec<String> {
    let mut parts = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    for ch in inner.chars() {
        match quote {
            Some(q) => {
                current.push(ch);
                if ch == q {
                    quote = None;
                }
            }
            None if ch == '\'' || ch == '"' => {
                quote = Some(ch);
                current.push(ch);
            }
            None if ch == ',' => {
                parts.push(std::mem::take(&mut current));
            }
            None => current.push(ch),
        }
    }
    parts.push(current);
    parts
}

/// One YAML scalar → JSON value. None for constructs outside the subset.
fn parse_yaml_scalar(raw: &str) -> Option<Value> {
    if raw.len() >= 2 && raw.starts_with('\'') && raw.ends_with('\'') {
        return Some(Value::String(raw[1..raw.len() - 1].replace("''", "'")));
    }
    if raw.len() >= 2 && raw.starts_with('"') && raw.ends_with('"') {
        let inner = &raw[1..raw.len() - 1];
        let mut out = String::new();
        let mut chars = inner.chars();
        while let Some(ch) = chars.next() {
            if ch == '\\' {
                match chars.next() {
                    Some('n') => out.push('\n'),
                    Some('t') => out.push('\t'),
                    Some('r') => out.push('\r'),
                    Some(other) => out.push(other),
                    None => return None,
                }
            } else {
                out.push(ch);
            }
        }
        return Some(Value::String(out));
    }
    match raw {
        "true" | "True" | "TRUE" => return Some(Value::Bool(true)),
        "false" | "False" | "FALSE" => return Some(Value::Bool(false)),
        "null" | "Null" | "NULL" | "~" => return Some(Value::Null),
        _ => {}
    }
    if let Ok(int) = raw.parse::<i64>() {
        return Some(json!(int));
    }
    if let Ok(float) = raw.parse::<f64>() {
        return serde_json::Number::from_f64(float).map(Value::Number);
    }
    // Block scalars, anchors, tags and nested collections fail closed.
    if raw.starts_with(['|', '>', '&', '*', '!', '{']) {
        return None;
    }
    Some(Value::String(raw.to_owned()))
}

// ---------------------------------------------------------------------
// Lifecycle (TS services/mcp-skills.ts applyEntry/approve/decline)
// ---------------------------------------------------------------------

async fn audit(
    store: &Store,
    row: &ToolMcpSkillRow,
    action: &str,
    actor: &McpSkillActor,
    extra: Value,
) {
    let mut details = json!({
        "connectionId": row.connection_id.to_string(),
        "skillName": row.name,
        "skillUri": row.skill_uri,
    });
    if let (Some(map), Some(extra_map)) = (details.as_object_mut(), extra.as_object()) {
        for (key, value) in extra_map {
            map.insert(key.clone(), value.clone());
        }
    }
    if let Err(err) = store
        .log_activity(
            row.company_id,
            actor.actor_type,
            &actor.actor_id,
            action,
            "tool_mcp_skill",
            &row.id.to_string(),
            actor.agent_id,
            actor.run_id,
            &details,
        )
        .await
    {
        tracing::warn!(%err, "mcp skill activity log failed");
    }
}

/// Fields an applyEntry update writes, preserving the reviewed stamps
/// (TS updates spread only `next`, never the reviewed columns).
fn fields_from(row: &ToolMcpSkillRow, next: &NextFields, seen_at: &str) -> ToolMcpSkillFields {
    ToolMcpSkillFields {
        name: next.name.clone(),
        description: next.description.clone(),
        frontmatter: next.frontmatter.clone(),
        manifest: next.manifest.clone(),
        manifest_digest: next.manifest_digest.clone(),
        status: next.status.clone(),
        status_reason: next.status_reason.clone(),
        approved_manifest_digest: None,
        allowed_tools_approved: false,
        reviewed_at: row.reviewed_at.clone(),
        reviewed_by_user_id: row.reviewed_by_user_id.clone(),
        last_seen_at: seen_at.to_owned(),
        updated_at: seen_at.to_owned(),
    }
}

struct NextFields {
    name: String,
    description: String,
    frontmatter: String,
    manifest: Option<String>,
    manifest_digest: Option<String>,
    status: String,
    status_reason: Option<String>,
}

fn slice_chars(text: &str, count: usize) -> String {
    text.chars().take(count).collect()
}

/// Apply one entry from `skills/list` or `skills/get` (TS :118).
/// A new skill waits for review; any manifest/frontmatter change
/// revokes approval; an unchanged verification_failed skill stays out
/// of use; an unchanged removed skill resurrects to pending_review
/// (all TS-exact, plan D6).
pub async fn apply_entry(
    store: &Store,
    company_id: Uuid,
    connection_id: Uuid,
    raw_entry: &Value,
    actor: Option<&McpSkillActor>,
    seen_at: &str,
) -> Result<Option<ToolMcpSkillRow>, paperclip_db::StoreError> {
    let actor = actor.cloned().unwrap_or_else(system_actor);
    let checked = check_mcp_skill_entry(raw_entry);
    let skill_uri = match &checked {
        McpSkillEntryCheck::Ok(entry) => entry.uri.clone(),
        McpSkillEntryCheck::Invalid { uri: Some(uri), .. } => uri.clone(),
        McpSkillEntryCheck::Invalid { uri: None, .. } => return Ok(None),
    };
    let existing = store
        .get_tool_mcp_skill_by_uri(company_id, connection_id, &skill_uri)
        .await?;

    let next: NextFields = match &checked {
        McpSkillEntryCheck::Invalid { reason, .. } => {
            let record = raw_entry
                .get("frontmatter")
                .filter(|value| value.is_object());
            let name = match record
                .and_then(|record| record.get("name"))
                .and_then(Value::as_str)
            {
                Some(name) => slice_chars(name, 64),
                None => slice_chars(&skill_uri, 64),
            };
            let description = match record
                .and_then(|record| record.get("description"))
                .and_then(Value::as_str)
            {
                Some(description) => slice_chars(description, 1024),
                None => String::new(),
            };
            NextFields {
                name,
                description,
                frontmatter: record
                    .map(Value::to_string)
                    .unwrap_or_else(|| "{}".to_owned()),
                manifest: None,
                manifest_digest: None,
                status: "unavailable".to_owned(),
                status_reason: Some((*reason).to_owned()),
            }
        }
        McpSkillEntryCheck::Ok(entry) => {
            let base = |status: &str, reason: Option<String>, manifest, digest| NextFields {
                name: entry
                    .frontmatter
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned(),
                description: entry
                    .frontmatter
                    .get("description")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned(),
                frontmatter: entry.frontmatter.to_string(),
                manifest,
                manifest_digest: digest,
                status: status.to_owned(),
                status_reason: reason,
            };
            match &entry.resources {
                McpSkillEntryResources::Dynamic => {
                    base("unavailable", Some("dynamic".to_owned()), None, None)
                }
                McpSkillEntryResources::Manifest(resources) => {
                    let manifest_digest = mcp_skill_manifest_digest(resources);
                    let stored_frontmatter: Option<Value> = existing
                        .as_ref()
                        .and_then(|row| serde_json::from_str(&row.frontmatter).ok());
                    let unchanged = existing.as_ref().is_some_and(|row| {
                        row.manifest_digest.as_deref() == Some(manifest_digest.as_str())
                    }) && stored_frontmatter.as_ref() == Some(&entry.frontmatter);
                    if let Some(existing) = &existing
                        && unchanged
                        && existing.status != "unavailable"
                    {
                        store
                            .bump_tool_mcp_skill_last_seen(existing.id, seen_at)
                            .await?;
                        let mut row = existing.clone();
                        row.last_seen_at = seen_at.to_owned();
                        return Ok(Some(row));
                    }
                    let next = base(
                        "pending_review",
                        Some(if existing.is_some() {
                            "changed".to_owned()
                        } else {
                            "new".to_owned()
                        }),
                        Some(manifest_json(resources)),
                        Some(manifest_digest),
                    );
                    if let Some(existing) = &existing
                        && unchanged
                        && existing.status == "unavailable"
                        && existing.status_reason.as_deref() == Some("verification_failed")
                    {
                        store
                            .bump_tool_mcp_skill_last_seen(existing.id, seen_at)
                            .await?;
                        let mut row = existing.clone();
                        row.last_seen_at = seen_at.to_owned();
                        return Ok(Some(row));
                    }
                    next
                }
            }
        }
    };

    match existing {
        None => {
            let (row, inserted) = store
                .insert_tool_mcp_skill(&paperclip_db::NewToolMcpSkill {
                    company_id,
                    connection_id,
                    skill_uri: skill_uri.clone(),
                    name: next.name.clone(),
                    description: next.description.clone(),
                    frontmatter: next.frontmatter.clone(),
                    manifest: next.manifest.clone(),
                    manifest_digest: next.manifest_digest.clone(),
                    status: next.status.clone(),
                    status_reason: next.status_reason.clone(),
                    approved_manifest_digest: None,
                    allowed_tools_approved: false,
                    reviewed_at: None,
                    reviewed_by_user_id: None,
                    last_seen_at: seen_at.to_owned(),
                    created_at: seen_at.to_owned(),
                    updated_at: seen_at.to_owned(),
                })
                .await?;
            if inserted {
                audit(
                    store,
                    &row,
                    "tool_mcp_skill.discovered",
                    &actor,
                    json!({ "status": row.status, "reason": row.status_reason }),
                )
                .await;
                Ok(Some(row))
            } else {
                Ok(None)
            }
        }
        Some(existing) => {
            let was_approved = existing.status == "approved";
            let fields = fields_from(&existing, &next, seen_at);
            store
                .update_tool_mcp_skill_fields(existing.id, &fields)
                .await?;
            let updated = store
                .get_tool_mcp_skill(company_id, existing.id)
                .await?
                .ok_or(paperclip_db::StoreError::NotFound(
                    "tool mcp skill vanished".to_owned(),
                ))?;
            if was_approved {
                audit(
                    store,
                    &updated,
                    "tool_mcp_skill.approval_revoked",
                    &actor,
                    json!({ "reason": updated.status_reason }),
                )
                .await;
            } else {
                audit(
                    store,
                    &updated,
                    "tool_mcp_skill.changed",
                    &actor,
                    json!({ "status": updated.status, "reason": updated.status_reason }),
                )
                .await;
            }
            Ok(Some(updated))
        }
    }
}

fn manifest_json(resources: &[McpSkillResource]) -> String {
    Value::Array(
        resources
            .iter()
            .map(|resource| {
                json!({ "uri": resource.uri, "digest": resource.digest, "size": resource.size })
            })
            .collect(),
    )
    .to_string()
}

/// Reconcile a full listing at one shared seenAt (TS :202). Absent
/// skills are never pruned (a listing may be partial).
pub async fn reconcile_listing(
    store: &Store,
    company_id: Uuid,
    connection_id: Uuid,
    entries: &[Value],
    actor: Option<&McpSkillActor>,
    seen_at: &str,
) -> Result<Vec<ToolMcpSkillRow>, paperclip_db::StoreError> {
    let mut rows = Vec::with_capacity(entries.len());
    for entry in entries {
        if let Some(row) =
            apply_entry(store, company_id, connection_id, entry, actor, seen_at).await?
        {
            rows.push(row);
        }
    }
    Ok(rows)
}

async fn mark_unavailable(
    store: &Store,
    row: &ToolMcpSkillRow,
    actor: &McpSkillActor,
    reason: &str,
    detail: Option<&str>,
    now: &str,
) -> Result<Option<ToolMcpSkillRow>, paperclip_db::StoreError> {
    let fields = ToolMcpSkillFields {
        name: row.name.clone(),
        description: row.description.clone(),
        frontmatter: row.frontmatter.clone(),
        manifest: row.manifest.clone(),
        manifest_digest: row.manifest_digest.clone(),
        status: "unavailable".to_owned(),
        status_reason: Some(reason.to_owned()),
        approved_manifest_digest: None,
        allowed_tools_approved: false,
        reviewed_at: row.reviewed_at.clone(),
        reviewed_by_user_id: row.reviewed_by_user_id.clone(),
        last_seen_at: row.last_seen_at.clone(),
        updated_at: now.to_owned(),
    };
    store.update_tool_mcp_skill_fields(row.id, &fields).await?;
    let updated = store
        .get_tool_mcp_skill(row.company_id, row.id)
        .await?
        .ok_or(paperclip_db::StoreError::NotFound(
            "tool mcp skill vanished".to_owned(),
        ))?;
    let mut extra = json!({ "reason": reason });
    if let Some(detail) = detail {
        extra["detail"] = json!(detail);
    }
    audit(
        store,
        &updated,
        if row.status == "approved" {
            "tool_mcp_skill.approval_revoked"
        } else {
            "tool_mcp_skill.changed"
        },
        actor,
        extra,
    )
    .await;
    Ok(Some(updated))
}

/// A skill whose content failed verification is never used (TS :215).
pub async fn mark_verification_failed(
    store: &Store,
    row: &ToolMcpSkillRow,
    actor: &McpSkillActor,
    detail: &str,
    now: &str,
) -> Result<Option<ToolMcpSkillRow>, paperclip_db::StoreError> {
    mark_unavailable(store, row, actor, "verification_failed", Some(detail), now).await
}

/// Removal learned from a failed read + `skills/get` -32602 (TS :224).
pub async fn mark_removed(
    store: &Store,
    row: &ToolMcpSkillRow,
    actor: &McpSkillActor,
    now: &str,
) -> Result<Option<ToolMcpSkillRow>, paperclip_db::StoreError> {
    mark_unavailable(store, row, actor, "removed", None, now).await
}

/// Board fetch by company+id; absent is the pinned 404 (TS get :250).
pub async fn get_skill(
    store: &Store,
    company_id: Uuid,
    skill_id: Uuid,
) -> Result<ToolMcpSkillRow, crate::error::ApiError> {
    store
        .get_tool_mcp_skill(company_id, skill_id)
        .await?
        .ok_or_else(|| crate::error::ApiError::not_found("Skill not found"))
}

fn manifest_changed_error() -> crate::error::ApiError {
    crate::error::ApiError::detailed(
        axum::http::StatusCode::CONFLICT,
        "This skill changed since you opened it. Review it again.",
        "mcp_skill_manifest_changed",
        json!({ "code": "mcp_skill_manifest_changed" }),
    )
}

/// Approve bound to the reviewed manifest digest (TS :261).
/// The frontmatter CAS conjunct compares the re-fetched row against
/// itself in TS (tautology, critic finding) — the digest check above
/// is the real binding; replicated as-is (plan D8).
pub async fn approve_skill(
    store: &Store,
    company_id: Uuid,
    skill_id: Uuid,
    manifest_digest: &str,
    allow_tools: bool,
    user_id: &str,
    now: &str,
) -> Result<ToolMcpSkillRow, crate::error::ApiError> {
    let row = get_skill(store, company_id, skill_id).await?;
    if row.manifest.is_none() || row.manifest_digest.is_none() || row.status == "unavailable" {
        return Err(crate::error::ApiError::detailed(
            axum::http::StatusCode::UNPROCESSABLE_ENTITY,
            "This skill can't be approved.",
            "mcp_skill_not_approvable",
            json!({ "code": "mcp_skill_not_approvable" }),
        ));
    }
    let current_digest = row.manifest_digest.clone().unwrap_or_default();
    if current_digest != manifest_digest {
        return Err(manifest_changed_error());
    }
    let frontmatter: Value = serde_json::from_str(&row.frontmatter).unwrap_or(Value::Null);
    let allow_tools = allow_tools && !mcp_skill_requested_tools(&frontmatter).is_empty();
    let swapped = store
        .approve_tool_mcp_skill_cas(row.id, manifest_digest, allow_tools, now, user_id, now)
        .await?;
    if !swapped {
        return Err(manifest_changed_error());
    }
    let updated = get_skill(store, company_id, skill_id).await?;
    audit(
        store,
        &updated,
        "tool_mcp_skill.approved",
        &McpSkillActor {
            actor_type: "user",
            actor_id: user_id.to_owned(),
            agent_id: None,
            run_id: None,
        },
        json!({
            "manifestDigest": updated.approved_manifest_digest,
            "allowedToolsApproved": allow_tools,
        }),
    )
    .await;
    Ok(updated)
}

/// Decline (TS :288): unavailable rows cannot be declined (404).
pub async fn decline_skill(
    store: &Store,
    company_id: Uuid,
    skill_id: Uuid,
    user_id: &str,
    now: &str,
) -> Result<ToolMcpSkillRow, crate::error::ApiError> {
    let swapped = store
        .decline_tool_mcp_skill_cas(skill_id, now, user_id, now)
        .await?;
    if !swapped {
        return Err(crate::error::ApiError::not_found("Skill not found"));
    }
    let updated = get_skill(store, company_id, skill_id).await?;
    audit(
        store,
        &updated,
        "tool_mcp_skill.declined",
        &McpSkillActor {
            actor_type: "user",
            actor_id: user_id.to_owned(),
            agent_id: None,
            run_id: None,
        },
        json!({}),
    )
    .await;
    Ok(updated)
}

/// Board list projection (TS :232 + toCompanyMcpSkill :347).
pub async fn list_company_mcp_skills(
    store: &Store,
    company_id: Uuid,
) -> Result<Vec<Value>, paperclip_db::StoreError> {
    let rows = store.list_tool_mcp_skills(company_id).await?;
    let names: Vec<&str> = rows.iter().map(|(row, _)| row.name.as_str()).collect();
    let slugs: Vec<String> = if names.is_empty() {
        Vec::new()
    } else {
        store
            .list_company_skills(company_id, None)
            .await?
            .iter()
            .filter_map(|row| row.get("slug").and_then(Value::as_str).map(str::to_owned))
            .collect()
    };
    let mut out = Vec::with_capacity(rows.len());
    for (row, app_name) in &rows {
        let collision = names.iter().filter(|name| **name == row.name).count() > 1
            || slugs.iter().any(|slug| slug == &row.name);
        out.push(to_company_mcp_skill(row, app_name, collision));
    }
    Ok(out)
}

/// One board-side skill object (exact TS field set).
pub fn to_company_mcp_skill(row: &ToolMcpSkillRow, app_name: &str, name_collision: bool) -> Value {
    let manifest = row.manifest.as_deref().map(parse_manifest);
    let frontmatter: Value = serde_json::from_str(&row.frontmatter).unwrap_or(Value::Null);
    json!({
        "id": row.id.to_string(),
        "connectionId": row.connection_id.to_string(),
        "appName": app_name,
        "name": row.name,
        "description": row.description,
        "skillUri": row.skill_uri,
        "status": row.status,
        "statusReason": row.status_reason,
        "manifestDigest": row.manifest_digest,
        "fileCount": manifest.as_ref().map(|files| files.len()),
        "totalBytes": manifest.as_ref().map(|files| files.iter().map(|f| f.size).sum::<i64>()),
        "requestedTools": mcp_skill_requested_tools(&frontmatter),
        "allowedToolsApproved": row.allowed_tools_approved,
        "nameCollision": name_collision,
        "reviewedAt": row.reviewed_at,
        "lastSeenAt": row.last_seen_at,
    })
}

/// Outcome of a verified read (TS readVerifiedMcpSkillFile :6693).
pub enum VerifiedRead {
    Bytes(Vec<u8>),
    /// Cached SKILL.md frontmatter no longer matches the listing.
    FrontmatterFailed,
    /// No usable cached bytes; the live fetch is W3-29b (deferral).
    CacheMiss,
}

/// Cache-first verified read (TS :6693 minus the live fetch, plan D11):
/// digest/size mismatch on cached bytes is a miss; SKILL.md frontmatter
/// mismatch is a verification failure.
pub async fn read_verified_cached_file(
    store: &Store,
    row: &ToolMcpSkillRow,
    resource: &McpSkillResource,
) -> Result<VerifiedRead, paperclip_db::StoreError> {
    let Some(cached) = store
        .get_tool_mcp_skill_file(
            row.company_id,
            row.connection_id,
            &resource.uri,
            &resource.digest,
        )
        .await?
    else {
        return Ok(VerifiedRead::CacheMiss);
    };
    let Ok(bytes) = BASE64_STANDARD.decode(&cached.content_base64) else {
        return Ok(VerifiedRead::CacheMiss);
    };
    if verify_mcp_skill_file_bytes(&bytes, resource).is_err() {
        return Ok(VerifiedRead::CacheMiss);
    }
    if resource.uri == row.skill_uri {
        let frontmatter: Value = serde_json::from_str(&row.frontmatter).unwrap_or(Value::Null);
        let markdown = String::from_utf8_lossy(&bytes);
        if !verify_mcp_skill_frontmatter(&markdown, &frontmatter) {
            return Ok(VerifiedRead::FrontmatterFailed);
        }
    }
    Ok(VerifiedRead::Bytes(bytes))
}
