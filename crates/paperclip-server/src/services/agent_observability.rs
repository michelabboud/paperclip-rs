//! Agents' programs can tell a service of the company what they do in their
//! runs: Claude Code and Codex send that themselves, as OpenTelemetry (P101; TS
//! `services/agent-observability.ts`, `adapter-utils/src/agent-observability.ts`).
//! Plan: `docs/plans/parity/p101-traces-of-runs.md`.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use paperclip_adapters::{ExecCtx, TELEMETRY_ENV, Telemetry};
use paperclip_db::agent_observability::{CONSUMER, HEADERS, Observability};
use paperclip_db::{NewSecretAccessEvent, SecretRow, Store, StoreError};
use paperclip_domain::{Agent, HeartbeatRun, now};
use reqwest::Url;
use reqwest::header::{ACCEPT, CONTENT_TYPE, HeaderName, HeaderValue};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use time::format_description::well_known::Rfc3339;
use uuid::Uuid;

use super::otlp::{Sample, Signal, rejected, request};
use super::secrets::{SecretProvider, SecretResult, record_secret_access_event};
use crate::routes_tool_gallery::urlencoding_component;
use crate::ssrf::{Barred, pinned_client, resolved};

const LONGEST_ADDRESS: usize = 2048;
const MOST_HEADERS: usize = 16;
const LONGEST_NAME: usize = 128;
const LONGEST_VALUE: usize = 4096;
const MOST_BYTES: usize = 16 * 1024;
/// How what is saved is marked, so that another secret is not taken for it.
const SCHEMA: &str = "paperclip.agent_observability.credentials.v1";
const BRAINTRUST: &str = "https://api.braintrust.dev/otel";
/// Those of the connection itself.
const NOT_THEIRS: [&str; 7] = [
    "host",
    "content-length",
    "content-type",
    "connection",
    "transfer-encoding",
    "accept",
    "accept-encoding",
];
/// How long a receiver has for a test.
const TEST_TIMEOUT: Duration = Duration::from_secs(10);
const LONGEST_ANSWER: usize = 64 * 1024;
/// How long a program waits for a receiver, in milliseconds.
const TELLS_WITHIN: &str = "3000";
/// Of what a tool gave, Codex tells no more than this.
const MOST_OF_TOOL: usize = 65_536;

/// Where it goes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "provider",
    rename_all = "snake_case",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub(crate) enum Destination {
    Braintrust { project_id: Uuid },
    Otlp { endpoint_base_url: String },
}

impl Destination {
    /// With its address as it is kept, or why it cannot be one.
    pub(crate) fn checked(self) -> Result<Self, &'static str> {
        const WRONG: &str = "Enter an HTTP or HTTPS OTLP base URL without credentials, query, \
                             fragment, or signal path.";
        let Self::Otlp { endpoint_base_url } = self else {
            return Ok(self);
        };
        if endpoint_base_url.len() > LONGEST_ADDRESS {
            return Err(WRONG);
        }
        let mut url = Url::parse(&endpoint_base_url).map_err(|_| WRONG)?;
        let is_plain = matches!(url.scheme(), "http" | "https")
            && url.username().is_empty()
            && url.password().is_none()
            && url.query().is_none()
            && url.fragment().is_none();
        let path = url.path().trim_end_matches('/').to_owned();
        let lower = path.to_ascii_lowercase();
        let is_signal = ["/v1/logs", "/v1/traces", "/v1/metrics"]
            .iter()
            .any(|end| lower.ends_with(end));
        if !is_plain || is_signal {
            return Err(WRONG);
        }
        url.set_path(&path);
        Ok(Self::Otlp {
            endpoint_base_url: url.as_str().trim_end_matches('/').to_owned(),
        })
    }

    pub(crate) fn is_braintrust(&self) -> bool {
        matches!(self, Self::Braintrust { .. })
    }

    /// Whether what one signs in with at the other can be sent here too.
    pub(crate) fn is_same_place(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Braintrust { .. }, Self::Braintrust { .. }) => true,
            (
                Self::Otlp {
                    endpoint_base_url: here,
                },
                Self::Otlp {
                    endpoint_base_url: there,
                },
            ) => match (Url::parse(here), Url::parse(there)) {
                (Ok(here), Ok(there)) => here.origin() == there.origin(),
                _ => false,
            },
            _ => false,
        }
    }

    fn base(&self) -> &str {
        match self {
            Self::Braintrust { .. } => BRAINTRUST,
            Self::Otlp { endpoint_base_url } => endpoint_base_url,
        }
    }
}

/// What of a run is told. The rest only by its size and time.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct Capture {
    user_prompts: bool,
    assistant_responses: bool,
    tool_details: bool,
    tool_content: bool,
}

impl Default for Capture {
    fn default() -> Self {
        Self {
            user_prompts: true,
            assistant_responses: true,
            tool_details: true,
            tool_content: true,
        }
    }
}

pub(crate) type Headers = BTreeMap<String, String>;

/// The name of a header as it is kept, or why it cannot be one.
pub(crate) fn header_name(name: &str) -> Result<String, &'static str> {
    let is_mark = |byte: u8| byte.is_ascii_alphanumeric() || b"!#$%&'*+.^_`|~-".contains(&byte);
    if name.is_empty() || name.len() > LONGEST_NAME || !name.bytes().all(is_mark) {
        return Err("Header names must be 1 to 128 letters, digits or marks that HTTP allows.");
    }
    let name = name.to_ascii_lowercase();
    match NOT_THEIRS.contains(&name.as_str()) {
        true => Err("This header is managed by the transport."),
        false => Ok(name),
    }
}

/// Why this cannot be what a header says.
pub(crate) fn header_value(value: &str) -> Result<(), &'static str> {
    if value.is_empty() {
        return Err("Header values cannot be empty.");
    }
    if value.chars().any(char::is_control) {
        return Err("Header values cannot contain control characters.");
    }
    if value.len() > LONGEST_VALUE {
        return Err("Header values must be at most 4096 bytes.");
    }
    let is_all = |mark: char| value.chars().count() >= 3 && value.chars().all(|one| one == mark);
    let words = ["<redacted>", "[redacted]"];
    if is_all('*') || is_all('•') || words.contains(&value.to_ascii_lowercase().as_str()) {
        return Err("Enter the credential rather than a masked placeholder.");
    }
    Ok(())
}

/// Why these are too many.
pub(crate) fn headers_fit(headers: &Headers) -> Result<(), &'static str> {
    let size: usize = headers
        .iter()
        .map(|(name, text)| name.len() + text.len())
        .sum();
    match (headers.len() > MOST_HEADERS, size > MOST_BYTES) {
        (true, _) => Err("There can be at most 16 headers."),
        (_, true) => Err("Headers must total at most 16 KiB."),
        _ => Ok(()),
    }
}

/// How they are kept.
pub(crate) fn as_kept(headers: &Headers) -> String {
    json!({ "schema": SCHEMA, "headers": headers }).to_string()
}

fn from_kept(kept: &str) -> Option<Headers> {
    let kept: Value = serde_json::from_str(kept).ok()?;
    if kept["schema"] != SCHEMA {
        return None;
    }
    let headers: Headers = serde_json::from_value(kept["headers"].clone()).ok()?;
    let are_right = headers.iter().all(|(name, value)| {
        header_name(name).as_deref() == Ok(name.as_str()) && header_value(value).is_ok()
    });
    (are_right && headers_fit(&headers).is_ok()).then_some(headers)
}

/// Why nothing is told though the company wants it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Unavailable {
    Settings,
    Credentials,
    Program,
    Home,
}

impl Unavailable {
    fn name(self) -> &'static str {
        match self {
            Self::Settings => "configuration_invalid",
            Self::Credentials => "credentials_unavailable",
            Self::Program => "unsupported_harness",
            Self::Home => "unsupported_home_mode",
        }
    }

    fn said(self) -> &'static str {
        match self {
            Self::Program => {
                "Company observability was not applied: this harness is not supported."
            }
            Self::Home => {
                "Company observability was not applied: Codex tells it only when it runs as a \
                 command with an AI account of Paperclip."
            }
            Self::Settings | Self::Credentials => {
                "Company observability is unavailable. Execution continues without company export."
            }
        }
    }
}

/// Where it goes and with what, for as long as something starts.
#[derive(Clone)]
pub(crate) struct Target {
    revision: Uuid,
    base: String,
    headers: Headers,
    capture: Capture,
}

/// Who opens what the company signs in with.
#[derive(Debug, Clone, Default)]
pub(crate) struct Opener<'a> {
    pub person: Option<&'a str>,
    pub agent: Option<Uuid>,
    pub run: Option<&'a HeartbeatRun>,
}

type Provider = Arc<dyn SecretProvider>;

/// What it signs in with. Each time is filed, as with other secrets.
pub(crate) async fn open(
    store: &Store,
    provider: SecretResult<Provider>,
    saved: &Observability,
    by: &Opener<'_>,
) -> Result<Headers, StoreError> {
    let gone = || StoreError::NotFound("observability credentials".to_owned());
    let Some(id) = saved.secret else {
        return match saved.header_names.is_empty() {
            true => Ok(Headers::new()),
            false => Err(gone()),
        };
    };
    let secret = store.get_secret(id).await?.ok_or_else(gone)?;
    let is_usable = secret.status == "active" && secret.deleted_at.is_none();
    let opened = provider
        .ok()
        .filter(|_| is_usable && secret.company_id == saved.company)
        .and_then(|provider| {
            let company = saved.company.to_string();
            provider.decrypt(&company, &secret.ciphertext).ok()
        })
        .and_then(|kept| from_kept(&kept));
    file_opened(store, secret, by, opened.is_some()).await;
    opened.ok_or_else(gone)
}

async fn file_opened(store: &Store, secret: SecretRow, by: &Opener<'_>, is_open: bool) {
    let (kind, actor) = match (by.person, by.agent) {
        (Some(person), None) => ("user", Some(person.to_owned())),
        (_, Some(agent)) => ("agent", Some(agent.to_string())),
        (None, None) => ("system", None),
    };
    let event = NewSecretAccessEvent {
        company_id: secret.company_id,
        secret_id: Some(secret.id),
        user_secret_definition_id: None,
        secret_scope: secret.scope,
        version: Some(secret.version),
        provider: secret.provider,
        responsible_user_id: by.person.map(str::to_owned),
        credential_owner_user_id: None,
        credential_subject_type: None,
        credential_subject_id: None,
        actor_type: kind.to_owned(),
        actor_id: actor,
        consumer_type: CONSUMER.0.to_owned(),
        consumer_id: CONSUMER.1.to_owned(),
        config_path: Some(HEADERS.to_owned()),
        issue_id: by.run.and_then(|run| run.issue_id),
        heartbeat_run_id: by.run.map(|run| run.id),
        plugin_id: None,
        outcome: if is_open { "success" } else { "failure" }.to_owned(),
        error_code: (!is_open).then(|| "provider_error".to_owned()),
    };
    record_secret_access_event(store, event).await;
}

/// Where what is saved leads.
pub(crate) async fn target(
    store: &Store,
    provider: SecretResult<Provider>,
    saved: &Observability,
    by: &Opener<'_>,
) -> Result<Target, Unavailable> {
    let destination: Destination =
        serde_json::from_value(saved.destination.clone()).map_err(|_| Unavailable::Settings)?;
    let destination = destination.checked().map_err(|_| Unavailable::Settings)?;
    let capture =
        serde_json::from_value(saved.capture.clone()).map_err(|_| Unavailable::Settings)?;
    let mut headers = open(store, provider, saved, by).await.map_err(|err| {
        tracing::warn!(company = %saved.company, ?err, "no sign-in for observability");
        Unavailable::Credentials
    })?;
    if let Destination::Braintrust { project_id } = &destination {
        if !headers.contains_key("authorization") {
            return Err(Unavailable::Credentials);
        }
        headers.insert("x-bt-parent".to_owned(), format!("project_id:{project_id}"));
    }
    Ok(Target {
        revision: saved.revision,
        base: destination.base().to_owned(),
        headers,
        capture,
    })
}

/// The programs that can tell what they do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Program {
    Claude,
    Codex,
}

impl Target {
    fn at(&self, signal: Signal) -> String {
        let name = match signal {
            Signal::Logs => "logs",
            Signal::Traces => "traces",
        };
        format!("{}/v1/{name}", self.base)
    }

    fn encoded(&self) -> String {
        let one =
            |(name, value): (&String, &String)| format!("{name}={}", urlencoding_component(value));
        self.headers.iter().map(one).collect::<Vec<_>>().join(",")
    }

    /// All ways in which a secret can show in what a program writes.
    fn secrets(&self) -> Vec<String> {
        let ways = |value: &String| {
            let quoted = json!(value).to_string();
            let bare = value
                .get(..7)
                .filter(|start| start.eq_ignore_ascii_case("bearer "));
            [
                Some(value.clone()),
                bare.map(|_| value[7..].to_owned()),
                Some(quoted[1..quoted.len() - 1].to_owned()),
                Some(urlencoding_component(value)),
            ]
        };
        self.headers.values().flat_map(ways).flatten().collect()
    }
}

fn is_on(it: bool) -> &'static str {
    if it { "1" } else { "0" }
}

/// Whom a run is about, as names and values.
fn about(run: &HeartbeatRun, revision: Uuid) -> [(&'static str, String); 3] {
    [
        ("paperclip.company.id", run.company_id.to_string()),
        ("paperclip.agent.id", run.agent_id.to_string()),
        ("paperclip.observability.revision", revision.to_string()),
    ]
}

type Variables = BTreeMap<String, String>;

/// What Claude Code reads.
fn for_claude(run: &HeartbeatRun, target: Option<&Target>) -> Variables {
    let mut env = Variables::new();
    let mut set = |name: &str, value: &str| {
        env.insert(name.to_owned(), value.to_owned());
    };
    let exporter = if target.is_some() { "otlp" } else { "none" };
    set("CLAUDE_CODE_ENABLE_TELEMETRY", is_on(target.is_some()));
    set(
        "CLAUDE_CODE_ENHANCED_TELEMETRY_BETA",
        is_on(target.is_some()),
    );
    set("OTEL_LOGS_EXPORTER", exporter);
    set("OTEL_TRACES_EXPORTER", exporter);
    set("OTEL_METRICS_EXPORTER", "none");
    set("OTEL_LOG_RAW_API_BODIES", "0");
    let tells = |what: fn(&Capture) -> bool| is_on(target.is_some_and(|it| what(&it.capture)));
    set("OTEL_LOG_USER_PROMPTS", tells(|it| it.user_prompts));
    set(
        "OTEL_LOG_ASSISTANT_RESPONSES",
        tells(|it| it.assistant_responses),
    );
    set("OTEL_LOG_TOOL_DETAILS", tells(|it| it.tool_details));
    set("OTEL_LOG_TOOL_CONTENT", tells(|it| it.tool_content));
    let Some(target) = target else {
        return env;
    };
    let about = about(run, target.revision);
    let about = about
        .map(|(name, value)| format!("{name}={value}"))
        .join(",");
    set("OTEL_RESOURCE_ATTRIBUTES", &about);
    let headers = target.encoded();
    for (name, signal) in [("LOGS", Signal::Logs), ("TRACES", Signal::Traces)] {
        let of = |what: &str| format!("OTEL_EXPORTER_OTLP_{name}_{what}");
        set(&of("PROTOCOL"), "http/protobuf");
        set(&of("ENDPOINT"), &target.at(signal));
        set(&of("TIMEOUT"), TELLS_WITHIN);
        if !headers.is_empty() {
            set(&of("HEADERS"), &headers);
        }
    }
    env
}

/// What Codex reads, and its settings. A text in quotes is the same in JSON and
/// in TOML, as none of these has a control character.
fn for_codex(run: &HeartbeatRun, target: Option<&Target>) -> (Variables, Telemetry) {
    let mut env = Variables::new();
    let exporter = |signal| match target {
        None => "\"none\"".to_owned(),
        Some(target) => format!(
            "{{otlp-http={{endpoint={},protocol=\"binary\",headers={{}}}}}}",
            json!(target.at(signal))
        ),
    };
    let tells = |what: fn(&Capture) -> bool| target.is_some_and(|it| what(&it.capture));
    let most = if tells(|it| it.tool_content) {
        MOST_OF_TOOL
    } else {
        0
    };
    let mut settings = vec![
        format!("otel.exporter={}", exporter(Signal::Logs)),
        format!("otel.trace_exporter={}", exporter(Signal::Traces)),
        "otel.metrics_exporter=\"none\"".to_owned(),
    ];
    if let Some(target) = target {
        let about = about(run, target.revision);
        let about = about.map(|(name, value)| format!("{}={}", json!(name), json!(value)));
        settings.extend([
            format!("otel.log_user_prompt={}", tells(|it| it.user_prompts)),
            format!(
                "otel.log_agent_responses={}",
                tells(|it| it.assistant_responses)
            ),
            "otel.log_guardian_assessments=false".to_owned(),
            format!("otel.tool_result={{max_bytes={most}}}"),
            format!("otel.span_attributes={{{}}}", about.join(",")),
        ]);
        let headers = target.encoded();
        for name in ["LOGS", "TRACES"] {
            let of = |what: &str| format!("OTEL_EXPORTER_OTLP_{name}_{what}");
            env.insert(of("TIMEOUT"), TELLS_WITHIN.to_owned());
            if !headers.is_empty() {
                env.insert(of("HEADERS"), headers.clone());
            }
        }
    }
    let telemetry = Telemetry {
        settings,
        is_on: target.is_some(),
    };
    (env, telemetry)
}

/// Have the program of a run tell what it does, as the company says. When that
/// cannot be, the run goes on without.
pub(crate) async fn lend(
    store: &Store,
    provider: Option<&Provider>,
    (agent, run): (&Agent, &HeartbeatRun),
    person: Option<&str>,
    has_account: bool,
    ctx: &mut ExecCtx,
) {
    let saved = match store.observability(run.company_id).await {
        Ok(Some(saved)) => saved,
        // What the settings of the agent say about it holds.
        Ok(None) => return,
        Err(err) => {
            tracing::error!(run_id = %run.id, ?err, "it is not known where runs are told of");
            return;
        }
    };
    let is_command = agent.adapter_config["engine"].as_str().map(str::trim) != Some("acp");
    let program = match agent.adapter_type.as_str() {
        "claude_local" => Ok(Program::Claude),
        // Elsewhere are settings of somebody else, which would be mixed with these.
        "codex_local" if has_account && is_command => Ok(Program::Codex),
        "codex_local" => Err(Unavailable::Home),
        _ => Err(Unavailable::Program),
    };
    let found = match (&program, saved.enabled) {
        (Ok(_), true) => {
            let provider = provider.cloned().ok_or_else(|| {
                super::secrets::SecretError::Io("The server has no key for secrets".to_owned())
            });
            let by = Opener {
                person,
                agent: Some(agent.id),
                run: Some(run),
            };
            target(store, provider, &saved, &by).await.map(Some)
        }
        (Err(why), true) => Err(*why),
        (_, false) => Ok(None),
    };
    if let Err(why) = &found {
        tracing::warn!(run_id = %run.id, reason = why.name(), "a run without observability");
        let about = json!({ "reason": why.name(), "revision": saved.revision });
        let (kind, said) = ("agent_observability.unavailable", Some(why.said()));
        let filed = store.append_run_event(
            run.id,
            kind,
            Some("system"),
            Some("warn"),
            said,
            Some(&about),
        );
        if let Err(err) = filed.await {
            tracing::error!(run_id = %run.id, ?err, "it was not filed why a run is not told of");
        }
    }
    let Ok(program) = program else {
        return;
    };
    let target = found.unwrap_or_default();
    ctx.env
        .retain(|name, _| !TELEMETRY_ENV.contains(&name.as_str()));
    let env = match program {
        Program::Claude => for_claude(run, target.as_ref()),
        Program::Codex => {
            let (env, telemetry) = for_codex(run, target.as_ref());
            ctx.telemetry = Some(telemetry);
            env
        }
    };
    // Where it goes is only for those who manage connections.
    let is_plain = |name: &&String| !name.ends_with("_HEADERS") && !name.ends_with("_ENDPOINT");
    ctx.plain.extend(env.keys().filter(is_plain).cloned());
    if let Some(target) = &target {
        ctx.hidden.extend(target.secrets());
        ctx.hidden.push(target.base.clone());
    }
    ctx.env.extend(env);
}

/// Whether a receiver takes a record and a span. Says what it answered.
pub(crate) async fn test(
    company: Uuid,
    revision: Uuid,
    found: &Result<Target, Unavailable>,
    allow_private: bool,
) -> Value {
    let stamp = || now().format(&Rfc3339).unwrap_or_default();
    let started = stamp();
    let marker = format!("paperclip-observability-test-{}", Uuid::new_v4());
    let attributes = [
        ("paperclip.company.id", company.to_string()),
        ("paperclip.observability.revision", revision.to_string()),
        ("paperclip.observability.test_marker", marker.clone()),
    ];
    let mut span = [0; 8];
    span.copy_from_slice(&Uuid::new_v4().as_bytes()[8..]);
    let sample = Sample {
        service: "paperclip-observability-test",
        scope: ("paperclip.agent-observability", "1"),
        name: "paperclip.observability.connection_test",
        body: &marker,
        attributes: &attributes,
        trace: *Uuid::new_v4().as_bytes(),
        span,
        nanos: u64::try_from(now().unix_timestamp_nanos()).unwrap_or_default(),
    };
    let sample = &sample;
    let sent = |signal| async move {
        let began = Instant::now();
        let told = match found {
            Err(why) => Err((why.name(), None)),
            Ok(target) => {
                let sent = send(target, signal, sample, allow_private);
                let sent = tokio::time::timeout(TEST_TIMEOUT, sent).await;
                sent.unwrap_or(Err(("timeout", None)))
            }
        };
        let took = u64::try_from(began.elapsed().as_millis()).unwrap_or(u64::MAX);
        let (status, code, http, rejected) = match told {
            Ok((http, 0)) => ("accepted", None, Some(http), 0),
            Ok((http, count)) => ("rejected", Some("partial_rejection"), Some(http), count),
            Err((code, http)) => ("failed", Some(code), http, 0),
        };
        json!({
            "status": status,
            "httpStatus": http,
            "rejectedRecords": rejected,
            "errorCode": code,
            "message": code.map(in_words),
            "durationMs": took,
        })
    };
    let (logs, traces) = tokio::join!(sent(Signal::Logs), sent(Signal::Traces));
    let both = [&logs, &traces];
    let all = |word: &str| both.iter().all(|one| one["status"] == word);
    let status = if all("accepted") {
        "accepted"
    } else if all("failed") {
        "failed"
    } else {
        "partial"
    };
    json!({
        "revision": revision,
        "marker": marker,
        "source": "control_plane",
        "startedAt": started,
        "finishedAt": stamp(),
        "status": status,
        "signals": { "logs": logs, "traces": traces },
    })
}

fn in_words(code: &str) -> &'static str {
    match code {
        "credentials_unavailable" => {
            "The saved credentials are unavailable. Replace them and try again."
        }
        "configuration_invalid" => "The saved configuration is invalid. Save it again.",
        "timeout" => "The receiver did not respond within ten seconds.",
        "private_endpoint_blocked" => {
            "This server's network policy blocks private or reserved addresses. No test request \
             was sent."
        }
        "receiver_rejected" => {
            "The receiver rejected the test records. Check credentials and destination routing."
        }
        "partial_rejection" => "The receiver reported rejected test records.",
        "invalid_response" => "The receiver returned an invalid OTLP response.",
        _ => "The receiver could not be reached from this server.",
    }
}

/// The status and how many records were not taken, or why there is no answer.
type Told = Result<(u16, u64), (&'static str, Option<u16>)>;

async fn send(target: &Target, signal: Signal, of: &Sample<'_>, allow_private: bool) -> Told {
    const NOT_REACHED: (&str, Option<u16>) = ("network_error", None);
    let url = Url::parse(&target.at(signal)).map_err(|_| ("configuration_invalid", None))?;
    let door = resolved(url, allow_private)
        .await
        .map_err(|why| match why {
            Barred::Private => ("private_endpoint_blocked", None),
            Barred::Unknown => NOT_REACHED,
        })?;
    let client = pinned_client(&door).map_err(|_| NOT_REACHED)?;
    let mut call = client.post(door.url.clone());
    for (name, value) in &target.headers {
        let name = HeaderName::try_from(name).map_err(|_| ("configuration_invalid", None))?;
        let mut value = HeaderValue::from_bytes(value.as_bytes())
            .map_err(|_| ("configuration_invalid", None))?;
        value.set_sensitive(true);
        call = call.header(name, value);
    }
    let protobuf = HeaderValue::from_static("application/x-protobuf");
    let accepts = HeaderValue::from_static("application/x-protobuf, application/json");
    let call = call
        .header(CONTENT_TYPE, protobuf)
        .header(ACCEPT, accepts)
        .body(request(signal, of));
    let mut answer = call.send().await.map_err(|_| NOT_REACHED)?;
    let status = answer.status();
    let http = Some(status.as_u16());
    if !status.is_success() {
        return Err(("receiver_rejected", http));
    }
    let kind = answer.headers().get(CONTENT_TYPE).cloned();
    let kind = kind.as_ref().and_then(|kind| kind.to_str().ok());
    let mut said = Vec::new();
    while let Some(part) = answer.chunk().await.map_err(|_| ("network_error", http))? {
        if said.len() + part.len() > LONGEST_ANSWER {
            return Err(("invalid_response", http));
        }
        said.extend_from_slice(&part);
    }
    match rejected(signal, kind, &said) {
        Some(count) => Ok((status.as_u16(), count)),
        None => Err(("invalid_response", http)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(address: &str) -> Destination {
        Destination::Otlp {
            endpoint_base_url: address.to_owned(),
        }
    }

    #[test]
    fn an_address_is_kept_without_its_end() {
        for (given, kept) in [
            ("https://a.example/", "https://a.example"),
            ("https://A.example:443/otel//", "https://a.example/otel"),
            ("http://localhost:4318", "http://localhost:4318"),
        ] {
            assert_eq!(at(given).checked(), Ok(at(kept)), "{given}");
        }
        for wrong in [
            "",
            "a.example",
            "ftp://a.example",
            "https://me:key@a.example",
            "https://a.example?key=1",
            "https://a.example#x",
            "https://a.example/v1/Traces/",
        ] {
            assert!(at(wrong).checked().is_err(), "{wrong}");
        }
        assert!(at("https://a.example/x").is_same_place(&at("https://a.example/y")));
        for other in [
            "http://a.example",
            "https://a.example:1",
            "https://b.example",
        ] {
            assert!(
                !at("https://a.example").is_same_place(&at(other)),
                "{other}"
            );
        }
    }

    #[test]
    fn what_is_no_header_is_refused() {
        assert_eq!(header_name("X-Key"), Ok("x-key".to_owned()));
        for wrong in ["", "a b", "a:b", "Host", "Content-Type", "é"] {
            assert!(header_name(wrong).is_err(), "{wrong}");
        }
        assert!(header_value("Bearer é").is_ok());
        let long = "x".repeat(4097);
        for wrong in ["", "a\nb", "***", "•••••", "<REDACTED>", &long] {
            assert!(header_value(wrong).is_err(), "{wrong}");
        }
        let kept = Headers::from([("x-key".to_owned(), "1".to_owned())]);
        assert_eq!(from_kept(&as_kept(&kept)), Some(kept));
        for wrong in ["{}", "[]", r#"{"schema":"other","headers":{"x-key":"1"}}"#] {
            assert_eq!(from_kept(wrong), None);
        }
    }
}
