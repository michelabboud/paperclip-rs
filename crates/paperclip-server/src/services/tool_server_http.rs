//! Speaks MCP over HTTP with a tool server outside (P126, plan
//! `docs/plans/parity/p126-tool-servers.md`; TS `mcp-http.ts`).
//!
//! What only asks how a server works may be tried in another way. The call of a
//! tool goes out once: a server can have done it before it says no.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{LazyLock, Mutex, PoisonError};
use std::time::{Duration, Instant};

use base64::Engine;
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use reqwest::{Client, Response, Url};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::ssrf::{GuardedEndpoint, pinned_client};

/// Has no sessions. Each request says everything.
const MODERN: &str = "2026-07-28";
/// The newest of those that begin with a handshake.
const NEWEST_OLD: &str = "2025-11-25";
/// The newest first.
const VERSIONS: [&str; 5] = [MODERN, NEWEST_OLD, "2025-06-18", "2025-03-26", "2024-11-05"];
/// Errors that only a modern server has.
const MODERN_ERRORS: [i64; 3] = [-32020, -32021, -32022];
const WRONG_VERSION: i64 = -32022;
/// TS `MAX_REMOTE_MCP_RESPONSE_BYTES`.
const LONGEST_ANSWER: usize = 1_000_000;
/// Above what the client itself allows for one request, so that both say the same.
pub(super) const LONGEST_CALL: Duration = Duration::from_secs(30);
const KEPT_FOR: Duration = Duration::from_secs(30 * 60);
const MOST_KEPT: usize = 1000;
/// The longest list of tools, in all its pages.
const LONGEST_LIST: usize = 4_000_000;
const MOST_PAGES: usize = 50;
/// As TS names its questions.
const DISCOVER: &str = "paperclip-discover";
const INITIALIZE: &str = "paperclip-mcp-probe-init";
const LIST: &str = "paperclip-catalog-refresh";
/// Nobody nests an input deeper.
const DEEPEST: usize = 32;

/// A tool to use on a server.
pub(super) struct Wanted<'a> {
    pub endpoint: &'a GuardedEndpoint,
    /// With what signs us in.
    pub headers: &'a HeaderMap,
    /// Of the connection, the sign-in and who uses it. Sessions are not shared.
    pub scope: &'a str,
    pub tool: &'a str,
    pub arguments: &'a Value,
    /// What the tool says that it takes.
    pub schema: &'a Value,
}

/// What a server has.
#[derive(Debug)]
pub(crate) struct Offered {
    pub tools: Vec<Value>,
    /// As it calls itself.
    pub name: Option<String>,
}

/// Whether an error says that the server did not even begin with a call. After
/// any other it may be done.
pub(super) fn is_not_begun(code: i64) -> bool {
    matches!(code, -32600 | -32601) || MODERN_ERRORS.contains(&code)
}

/// Why there is no result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum NoResult {
    /// It took too long. It may be done.
    Late,
    /// Nobody took the request, so nothing is done.
    Unreached,
    /// It broke off. It may be done.
    Lost,
    /// With this status, and whether what we have is too little for it.
    Status(u16, bool),
    /// The session ended. The next call begins another.
    SessionOver,
    TooLong,
    NoJson,
    /// It is not what the protocol says.
    Strange,
    UnknownVersion,
    /// The server says why, in its words, with this code.
    Said(String, i64),
    /// It wants something of a person first.
    Asks,
}

/// A tool that gave nothing.
#[derive(Debug)]
pub(super) struct Missed {
    pub why: NoResult,
    /// The call went out. Before that, nothing can be done of it.
    pub is_sent: bool,
}

/// How a server is spoken to.
#[derive(Debug, Clone, Default)]
struct Manner {
    version: Option<String>,
    session: Option<String>,
}

static KNOWN: LazyLock<Mutex<HashMap<String, (Manner, Instant)>>> = LazyLock::new(Mutex::default);

fn known(key: &str) -> Option<Manner> {
    let known = KNOWN.lock().unwrap_or_else(PoisonError::into_inner);
    let (manner, until) = known.get(key)?;
    (*until > Instant::now()).then(|| manner.clone())
}

fn keep(key: &str, manner: &Manner) {
    let mut known = KNOWN.lock().unwrap_or_else(PoisonError::into_inner);
    let now = Instant::now();
    known.retain(|_, (_, until)| *until > now);
    if known.len() >= MOST_KEPT {
        known.clear();
    }
    known.insert(key.to_owned(), (manner.clone(), now + KEPT_FOR));
}

fn forget(key: &str) {
    let mut known = KNOWN.lock().unwrap_or_else(PoisonError::into_inner);
    known.remove(key);
}

/// Uses a tool, once.
pub(super) async fn use_tool(wanted: Wanted<'_>) -> Result<Value, Missed> {
    let is_sent = AtomicBool::new(false);
    let used = tokio::time::timeout(LONGEST_CALL, try_to_use(&wanted, &is_sent)).await;
    let used = used.unwrap_or(Err(NoResult::Late));
    // Else the next call would fail in the same way for half an hour.
    if !matches!(&used, Ok(_) | Err(NoResult::Said(..) | NoResult::Asks)) {
        forget(&key_of(&wanted));
    }
    used.map_err(|why| Missed {
        why,
        is_sent: is_sent.load(Ordering::Relaxed),
    })
}

/// The tools of a server.
pub(crate) async fn list_tools(
    endpoint: &GuardedEndpoint,
    headers: &HeaderMap,
) -> Result<Offered, NoResult> {
    let listed = tokio::time::timeout(LONGEST_CALL, try_to_list(endpoint, headers)).await;
    listed.unwrap_or(Err(NoResult::Late))
}

async fn try_to_list(endpoint: &GuardedEndpoint, headers: &HeaderMap) -> Result<Offered, NoResult> {
    let mut line = Line {
        client: pinned_client(endpoint).map_err(|_| NoResult::Lost)?,
        url: &endpoint.url,
        headers,
        manner: Manner::default(),
        name: None,
    };
    line.find_out().await?;
    let mut tools = Vec::new();
    let mut left = LONGEST_LIST;
    let mut page: Option<String> = None;
    for _ in 0..MOST_PAGES {
        let what = match &page {
            Some(page) => json!({ "cursor": page }),
            None => json!({}),
        };
        let response = line.send(Some(LIST), "tools/list", what, &[]).await?;
        refuse_status(&response)?;
        let answer = line.read(response, LIST, left).await?;
        if let Some(words) = answer["error"]["message"].as_str() {
            let code = answer["error"]["code"].as_i64().unwrap_or(0);
            return Err(NoResult::Said(words.to_owned(), code));
        }
        let result = &answer["result"];
        let more = result["tools"].as_array().ok_or(NoResult::Strange)?;
        left = left.saturating_sub(result.to_string().len());
        tools.extend(more.iter().cloned());
        let next = result["nextCursor"]
            .as_str()
            .filter(|next| !next.is_empty());
        if next.is_none() || next == page.as_deref() {
            return Ok(Offered {
                tools,
                name: line.name,
            });
        }
        page = next.map(str::to_owned);
    }
    Err(NoResult::TooLong)
}

fn key_of(wanted: &Wanted<'_>) -> String {
    let headers = (wanted.headers.iter())
        .map(|(name, value)| format!("{name}:{}", String::from_utf8_lossy(value.as_bytes())));
    let mut headers: Vec<_> = headers.collect();
    headers.sort();
    let whole = json!([wanted.scope, wanted.endpoint.url.as_str(), headers]);
    // Not with what signs us in.
    crate::auth::sha256_hex(&whole.to_string())
}

async fn try_to_use(wanted: &Wanted<'_>, is_sent: &AtomicBool) -> Result<Value, NoResult> {
    let client = pinned_client(wanted.endpoint).map_err(|_| NoResult::Lost)?;
    let mut line = Line {
        client,
        url: &wanted.endpoint.url,
        headers: wanted.headers,
        manner: Manner::default(),
        name: None,
    };
    let key = key_of(wanted);
    match known(&key) {
        Some(manner) => line.manner = manner,
        None => {
            line.find_out().await?;
            keep(&key, &line.manner);
        }
    }
    let id = new_id();
    let named = header_values(wanted.schema, wanted.arguments);
    let mut more = vec![("mcp-name", in_header(wanted.tool))];
    more.extend(
        named
            .iter()
            .map(|(name, value)| (name.as_str(), value.clone())),
    );
    let what = json!({ "name": wanted.tool, "arguments": wanted.arguments });
    is_sent.store(true, Ordering::Relaxed);
    let response = line.send(Some(&id), "tools/call", what, &more).await?;
    let status = response.status().as_u16();
    if status == 404 && line.manner.session.is_some() {
        return Err(NoResult::SessionOver);
    }
    refuse_status(&response)?;
    let answer = line.read(response, &id, LONGEST_ANSWER).await?;
    if let Some(error) = answer.get("error").filter(|error| !error.is_null()) {
        let words = error["message"].as_str().unwrap_or("");
        let code = error["code"].as_i64().unwrap_or(0);
        return Err(NoResult::Said(words.to_owned(), code));
    }
    let result = answer.get("result").cloned().unwrap_or(Value::Null);
    match result["resultType"].as_str() {
        None | Some("complete" | "") => Ok(result),
        Some("input_required") => Err(NoResult::Asks),
        Some(_) => Err(NoResult::Strange),
    }
}

fn new_id() -> String {
    format!("paperclip-tool-{}", Uuid::new_v4())
}

fn refuse_status(response: &Response) -> Result<(), NoResult> {
    let status = response.status();
    if status.is_success() {
        return Ok(());
    }
    let challenge = response.headers().get("www-authenticate");
    let challenge = challenge.and_then(|challenge| challenge.to_str().ok());
    let is_scope = challenge.is_some_and(|challenge| challenge.contains("insufficient_scope"));
    Err(NoResult::Status(status.as_u16(), is_scope))
}

/// Where a server is, and how it is spoken to.
struct Line<'a> {
    client: Client,
    url: &'a Url,
    headers: &'a HeaderMap,
    manner: Manner,
    /// As the server calls itself.
    name: Option<String>,
}

impl Line<'_> {
    async fn send(
        &self,
        id: Option<&str>,
        method: &str,
        mut params: Value,
        more: &[(&str, String)],
    ) -> Result<Response, NoResult> {
        if self.manner.version.as_deref() == Some(MODERN) {
            params["_meta"] = json!({
                "io.modelcontextprotocol/protocolVersion": MODERN,
                "io.modelcontextprotocol/clientCapabilities": {},
                "io.modelcontextprotocol/clientInfo": { "name": "paperclip", "version": "1" },
            });
        }
        let mut body = json!({ "jsonrpc": "2.0", "method": method, "params": params });
        if let Some(id) = id {
            body["id"] = json!(id);
        }
        let mut more = more.to_vec();
        more.push(("mcp-method", method.to_owned()));
        self.post(&body, &more).await
    }

    async fn post(&self, body: &Value, more: &[(&str, String)]) -> Result<Response, NoResult> {
        let mut headers = self.headers.clone();
        let manner = [
            ("mcp-protocol-version", &self.manner.version),
            ("mcp-session-id", &self.manner.session),
        ];
        let manner = manner
            .into_iter()
            .filter_map(|(name, value)| Some((name, value.clone()?)));
        for (name, value) in manner.chain(more.iter().cloned()) {
            let name = HeaderName::from_bytes(name.as_bytes()).map_err(|_| NoResult::Strange)?;
            let value = HeaderValue::from_str(&value).map_err(|_| NoResult::Strange)?;
            headers.insert(name, value);
        }
        headers.insert(
            "accept",
            HeaderValue::from_static("application/json, text/event-stream"),
        );
        headers.insert("content-type", HeaderValue::from_static("application/json"));
        let request = self.client.post(self.url.clone()).headers(headers);
        let sent = request.body(body.to_string()).send().await;
        sent.map_err(|err| broke_off(&err))
    }

    /// Which version a server speaks, and its session if it has any.
    async fn find_out(&mut self) -> Result<(), NoResult> {
        self.manner.version = Some(MODERN.to_owned());
        let version = self.discovered().await?.unwrap_or(NEWEST_OLD);
        if version == MODERN {
            return Ok(());
        }
        self.manner = Manner::default();
        let hello = json!({
            "protocolVersion": version,
            "capabilities": {},
            "clientInfo": { "name": "paperclip", "version": "1" },
        });
        let response = self
            .send(Some(INITIALIZE), "initialize", hello, &[])
            .await?;
        // Some know no handshake and just take calls.
        if matches!(response.status().as_u16(), 400 | 404 | 405) {
            return Ok(());
        }
        refuse_status(&response)?;
        let session = response.headers().get("mcp-session-id");
        let session = session.and_then(|session| session.to_str().ok().map(str::to_owned));
        let answer = self.read(response, INITIALIZE, LONGEST_ANSWER).await?;
        if let Some(words) = answer["error"]["message"].as_str() {
            let code = answer["error"]["code"].as_i64().unwrap_or(0);
            return Err(NoResult::Said(words.to_owned(), code));
        }
        let version = match answer["result"]["protocolVersion"].as_str() {
            Some(theirs) => VERSIONS.into_iter().find(|version| *version == theirs),
            None if answer["result"].is_object() => Some(version),
            None => return Err(NoResult::Strange),
        };
        let version = version.ok_or(NoResult::UnknownVersion)?;
        let name = answer["result"]["serverInfo"]["name"].as_str();
        self.name = name.map(str::to_owned);
        self.manner = Manner {
            version: Some(version.to_owned()),
            session,
        };
        // Some do not know this word either.
        let ready = self.send(None, "notifications/initialized", json!({}), &[]);
        if let Err(why) = ready.await {
            tracing::debug!(?why, "a tool server did not hear that we are ready");
        }
        Ok(())
    }

    /// The version that a server names when asked, if it knows this question.
    async fn discovered(&self) -> Result<Option<&'static str>, NoResult> {
        let asked = self
            .send(Some(DISCOVER), "server/discover", json!({}), &[])
            .await;
        let response = match asked {
            Err(NoResult::Late) => return Err(NoResult::Late),
            // Some hang up on what they do not know. The handshake shows more.
            Err(_) => return Ok(None),
            Ok(response) => response,
        };
        if matches!(response.status().as_u16(), 401 | 403) {
            refuse_status(&response)?;
        }
        let answer = match self.read_any(response, DISCOVER).await {
            Err(NoResult::Late) => return Err(NoResult::Late),
            Err(_) => return Ok(None),
            Ok(answer) => answer,
        };
        let newest = |theirs: &Value| {
            let theirs = theirs.as_array()?;
            let is_theirs = |version: &&str| theirs.iter().any(|their| their == *version);
            VERSIONS.into_iter().find(is_theirs)
        };
        let named = &answer["result"]["supportedVersions"];
        if named.is_array() {
            return newest(named).map(Some).ok_or(NoResult::UnknownVersion);
        }
        let error = &answer["error"];
        let code = error["code"].as_i64().unwrap_or(0);
        if !MODERN_ERRORS.contains(&code) {
            return Ok(None);
        }
        let named = match &error["data"] {
            data if data["supported"].is_array() => &data["supported"],
            data => &data["supportedVersions"],
        };
        match code == WRONG_VERSION && named.is_array() {
            true => newest(named).map(Some).ok_or(NoResult::UnknownVersion),
            false => Ok(Some(MODERN)),
        }
    }

    /// An answer also with an error status, whatever its id is.
    async fn read_any(&self, response: Response, id: &str) -> Result<Value, NoResult> {
        if response.status().is_success() {
            return self.read(response, id, LONGEST_ANSWER).await;
        }
        let all = all_of(response, LONGEST_ANSWER).await?;
        serde_json::from_slice(&all).map_err(|_| NoResult::NoJson)
    }

    /// The answer to a question, as soon as it is there.
    async fn read(
        &self,
        mut response: Response,
        id: &str,
        longest: usize,
    ) -> Result<Value, NoResult> {
        let kind = response.headers().get("content-type");
        let kind = kind.and_then(|kind| kind.to_str().ok()).unwrap_or("");
        if !kind.to_ascii_lowercase().contains("text/event-stream") {
            let all = all_of(response, longest).await?;
            let answer = serde_json::from_slice(&all).map_err(|_| NoResult::NoJson)?;
            return is_answer(&answer, id)
                .then_some(answer)
                .ok_or(NoResult::Strange);
        }
        let mut events = Events::default();
        loop {
            let piece = response.chunk().await.map_err(|err| broke_off(&err))?;
            let is_over = piece.is_none();
            for event in events.take(piece.as_deref().unwrap_or(b"\n\n"), longest)? {
                let event: Value = serde_json::from_str(&event).map_err(|_| NoResult::NoJson)?;
                if is_answer(&event, id) {
                    return Ok(event);
                }
                if event["method"].is_string() && !event["id"].is_null() {
                    self.reply(&event).await?;
                }
            }
            if is_over {
                return Err(NoResult::Strange);
            }
        }
    }

    /// Says something to a server that asks us in the middle of a call, so that it
    /// does not wait.
    async fn reply(&self, question: &Value) -> Result<(), NoResult> {
        let asks = question["method"] == "elicitation/create";
        let mut reply = json!({ "jsonrpc": "2.0", "id": question["id"] });
        match question["method"].as_str() {
            Some("ping") => reply["result"] = json!({}),
            Some("elicitation/create") => reply["result"] = json!({ "action": "cancel" }),
            _ => reply["error"] = json!({ "code": -32601, "message": "Method not found" }),
        }
        // It says nothing about the call when this is lost.
        if let Err(err) = self.post(&reply, &[]).await {
            tracing::debug!(?err, "a tool server got no reply to its question");
        }
        match asks {
            true => Err(NoResult::Asks),
            false => Ok(()),
        }
    }
}

fn broke_off(err: &reqwest::Error) -> NoResult {
    if err.is_connect() {
        NoResult::Unreached
    } else if err.is_timeout() {
        NoResult::Late
    } else {
        NoResult::Lost
    }
}

fn is_answer(message: &Value, id: &str) -> bool {
    message["id"] == id && (message.get("result").is_some() || message.get("error").is_some())
}

async fn all_of(mut response: Response, longest: usize) -> Result<Vec<u8>, NoResult> {
    let mut all = Vec::new();
    while let Some(piece) = response.chunk().await.map_err(|err| broke_off(&err))? {
        if all.len() + piece.len() > longest {
            return Err(NoResult::TooLong);
        }
        all.extend_from_slice(&piece);
    }
    Ok(all)
}

/// The data of a stream of events, put together from its pieces.
#[derive(Default)]
struct Events {
    line: Vec<u8>,
    data: Vec<u8>,
}

impl Events {
    /// The events that end in this piece.
    fn take(&mut self, piece: &[u8], longest: usize) -> Result<Vec<String>, NoResult> {
        let mut whole = Vec::new();
        for byte in piece {
            if *byte != b'\n' {
                self.line.push(*byte);
                if self.line.len() + self.data.len() > longest {
                    return Err(NoResult::TooLong);
                }
                continue;
            }
            let line = std::mem::take(&mut self.line);
            let line = line.strip_suffix(b"\r").unwrap_or(&line);
            if let Some(data) = line.strip_prefix(b"data:") {
                if !self.data.is_empty() {
                    self.data.push(b'\n');
                }
                self.data
                    .extend_from_slice(data.strip_prefix(b" ").unwrap_or(data));
            } else if line.is_empty() && !self.data.is_empty() {
                let data = String::from_utf8(std::mem::take(&mut self.data));
                whole.push(data.map_err(|_| NoResult::NoJson)?);
            }
        }
        Ok(whole)
    }
}

/// A value as it can stand in a header.
fn in_header(value: &str) -> String {
    let is_plain = value.bytes().all(|b| matches!(b, b' '..=b'~' | b'\t'))
        && value.trim_matches([' ', '\t']).len() == value.len()
        && !(value.starts_with("=?base64?") && value.ends_with("?="));
    match is_plain {
        true => value.to_owned(),
        false => {
            let coded = base64::engine::general_purpose::STANDARD.encode(value);
            format!("=?base64?{coded}?=")
        }
    }
}

/// What of an input a server wants to see in headers too (`x-mcp-header`).
fn header_values(schema: &Value, arguments: &Value) -> Vec<(String, String)> {
    let mut found = Vec::new();
    collect(schema, arguments, DEEPEST, &mut found);
    found
}

fn collect(schema: &Value, value: &Value, deep: usize, found: &mut Vec<(String, String)>) {
    let nothing = Map::new();
    let fields = schema["properties"].as_object().unwrap_or(&nothing);
    for (name, field) in fields {
        let value = &value[name.as_str()];
        if let Some(header) = field["x-mcp-header"].as_str() {
            let text = match value {
                Value::String(text) => Some(text.clone()),
                Value::Bool(_) => Some(value.to_string()),
                Value::Number(number) if number.is_i64() => Some(value.to_string()),
                _ => None,
            };
            let header = format!("mcp-param-{}", header.to_ascii_lowercase());
            let is_name = HeaderName::from_bytes(header.as_bytes()).is_ok();
            let is_new = found.iter().all(|(name, _)| *name != header);
            if let Some(text) = text.filter(|_| is_name && is_new) {
                found.push((header, in_header(&text)));
            }
        }
        if deep > 0 && value.is_object() {
            collect(field, value, deep - 1, found);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn events_are_put_together_from_their_pieces() {
        let mut events = Events::default();
        let mut all = Vec::new();
        for piece in [
            "event: message\r\nda",
            "ta: {\"a\":\r",
            "\ndata: 1}\r\n\r\n: still here\n\ndata:2\n",
            "\n",
        ] {
            all.extend(events.take(piece.as_bytes(), 100).unwrap());
        }
        assert_eq!(all, ["{\"a\":\n1}", "2"]);
        assert_eq!(events.take(&[b'x'; 101], 100), Err(NoResult::TooLong));
    }

    #[test]
    fn what_a_server_wants_in_headers_is_there() {
        let schema = json!({ "properties": {
            "region": { "type": "string", "x-mcp-header": "Region" },
            "again": { "type": "string", "x-mcp-header": "region" },
            "bad": { "type": "string", "x-mcp-header": "a b" },
            "in": { "properties": { "n": { "x-mcp-header": "N" } } },
            "none": { "x-mcp-header": "None" },
        } });
        let input = json!({ "region": "zürich", "again": "x", "bad": "x", "in": { "n": 3 } });
        let found = header_values(&schema, &input);
        assert_eq!(found.len(), 2, "{found:?}");
        assert!(found.contains(&("mcp-param-n".to_owned(), "3".to_owned())));
        // In the order of their names, `again` comes first.
        assert!(found.contains(&("mcp-param-region".to_owned(), "x".to_owned())));
        assert_eq!(in_header("zürich"), "=?base64?esO8cmljaA==?=");
        assert_eq!(in_header("a b"), "a b");
        assert_eq!(in_header(" a"), "=?base64?IGE=?=");
    }
}
