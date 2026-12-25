//! Whether a run goes on with the session of the last one on its task, and
//! what is kept of its own (P17; TS `services/heartbeat.ts`, the session
//! parts, and `packages/adapter-utils/src/session-compaction.ts`). Plan:
//! `docs/plans/parity/p17-p18-run-log-and-sessions.md`.

use std::path::Path;

use paperclip_adapters::{ExecResult, TAIL_CAP_BYTES};
use paperclip_db::task_sessions::{EndedSession, SessionUse, TaskSession};
use paperclip_db::{Store, StoreError};
use paperclip_domain::{Agent, HeartbeatRun, Issue};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;
use uuid::Uuid;

use super::agent_accounts::keeps_talks;

/// The setting that has a program go on with a session, and the name under
/// which the program tells of its own.
pub(super) const SESSION: &str = "sessionId";
/// Agents whose program can go on with a session.
const SESSIONED: [&str; 9] = [
    "claude_local",
    "codex_local",
    "cursor",
    "gemini_local",
    "grok_local",
    "hermes_local",
    "kimi_local",
    "opencode_local",
    "pi_local",
];
const HERMES: &str = "hermes_local";
/// What programs take for the id of a session. A longer one stops the run.
const MOST_ID: usize = 128;
/// A task that begins anew for the agent, or that it now has to judge.
const FRESH_WAKES: [&str; 3] = [
    "issue_assigned",
    "execution_approval_requested",
    "execution_review_participant_recovery",
];
/// What programs tell of before they work, or when they cannot.
const IDLE_EVENTS: [&str; 5] = ["system", "init", "error", "session.error", "turn.failed"];
const HOUR: i64 = 60 * 60;

/// When a session has served long enough. None of it holds where it is 0.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Limits {
    is_on: bool,
    runs: i64,
    tokens: i64,
    hours: i64,
}

impl Limits {
    /// Programs that shorten their sessions themselves have no limits. That of
    /// Hermes stalls when it does.
    fn of(adapter: &str, settings: &Value) -> Self {
        let (runs, tokens, hours) = match adapter {
            "claude_local" | "codex_local" => (0, 0, 0),
            "hermes_local" => (12, 500_000, 168),
            _ => (200, 2_000_000, 72),
        };
        let heartbeat = &settings["heartbeat"];
        let said = [
            &heartbeat["sessionCompaction"],
            &heartbeat["sessionRotation"],
            &settings["sessionCompaction"],
        ];
        let said = said.into_iter().find(|said| !said.is_null());
        let said = said.cloned().unwrap_or_default();
        let number = |key: &str, usual: i64| {
            let number = match &said[key] {
                Value::Number(number) => number.as_f64(),
                Value::String(text) => text.trim().parse().ok(),
                _ => None,
            };
            let number = number.filter(|number: &f64| number.is_finite());
            number.map_or(usual, |number| number.max(0.0) as i64)
        };
        let is_off = match &said["enabled"] {
            Value::Bool(is_on) => !is_on,
            Value::Number(number) => number.as_i64() == Some(0),
            Value::String(text) => {
                ["false", "0", "no", "off"].contains(&text.trim().to_lowercase().as_str())
            }
            _ => false,
        };
        Self {
            is_on: !is_off,
            runs: number("maxSessionRuns", runs),
            tokens: number("maxRawInputTokens", tokens),
            hours: number("maxSessionAgeHours", hours),
        }
    }

    /// Why a session that was used so much is not gone on with.
    fn reached(&self, used: &SessionUse) -> Option<String> {
        if !self.is_on {
            return None;
        }
        let at = |text: &str| OffsetDateTime::parse(text, &Rfc3339).ok();
        let age = at(&used.last_at).zip(at(&used.first_at));
        let age = age.map_or(0, |(last, first)| (last - first).whole_seconds() / HOUR);
        let tokens = used.last_usage.as_ref().map_or(0, |usage| {
            // Of the whole session, where the program tells that.
            input_tokens(usage.get("sessionTotals").unwrap_or(usage))
        });
        if self.runs > 0 && used.runs > self.runs {
            return Some(format!("it had {} runs", used.runs));
        }
        if self.tokens > 0 && tokens >= self.tokens {
            return Some(format!("its last run read {tokens} tokens"));
        }
        (self.hours > 0 && age >= self.hours).then(|| format!("it is {age} hours old"))
    }
}

fn count(usage: &Value, keys: &[&str]) -> i64 {
    let found = keys.iter().find_map(|key| usage[key].as_f64());
    found.unwrap_or(0.0) as i64
}

fn input_tokens(usage: &Value) -> i64 {
    count(usage, &["inputTokens", "input_tokens"])
}

/// Whether a model was asked at all.
pub(super) fn used_tokens(usage: Option<&Value>) -> bool {
    usage.is_some_and(|usage| {
        input_tokens(usage) > 0
            || count(usage, &["outputTokens", "output_tokens"]) > 0
            || count(usage, &["cachedInputTokens", "cacheReadInputTokens"]) > 0
    })
}

/// What a run has to have in common with the last one to go on with its
/// session. Among it are the person it works for and what it may read: a
/// session remembers what the last run read.
pub(super) struct Terms<'a> {
    pub settings: &'a Value,
    pub cwd: &'a Path,
    /// What the agent is told before its task, and the folder of its files,
    /// which is another one for each run.
    pub instructions: &'a str,
    pub home: Option<&'a Path>,
    /// What tells the skills it has from others.
    pub skills: Option<&'a str>,
    /// The boundary of an agent that is not trusted.
    pub policy: Option<&'a Value>,
    pub reads_open_only: bool,
    /// The account of a provider that it works with, and for whom.
    pub account: Option<String>,
}

impl Terms<'_> {
    fn digest(&self, adapter: &str, run: &HeartbeatRun, task: &Issue) -> String {
        let told = match self.home {
            Some(home) => self.instructions.replace(&*home.to_string_lossy(), "~"),
            None => self.instructions.to_owned(),
        };
        let told = told.replace(&run.id.to_string(), "-");
        let mut all = json!([
            1,
            adapter,
            self.settings,
            self.cwd.to_string_lossy(),
            told,
            self.policy,
            self.reads_open_only,
            run.responsible_user_id,
            task.conversation_session_generation,
        ]);
        // Sessions of before go on where there are none.
        if let (Some(skills), Some(all)) = (self.skills, all.as_array_mut()) {
            all.push(json!(skills));
        }
        if let (Some(account), Some(all)) = (&self.account, all.as_array_mut()) {
            all.push(json!({ "account": account }));
        }
        let digest = Sha256::digest(all.to_string().as_bytes());
        digest.iter().map(|byte| format!("{byte:02x}")).collect()
    }
}

/// How a run goes about its session.
#[derive(Debug)]
pub(super) struct SessionPlan {
    task: Uuid,
    adapter: String,
    digest: String,
    cwd: String,
    /// The one it goes on with.
    pub resumed: Option<String>,
    /// The last run on the task failed too.
    failed_before: bool,
    /// For whoever reads of the run.
    pub word: Option<String>,
    /// For the agent, when the session before had served.
    pub handoff: Option<String>,
}

/// Why the wake of a run asks for a new session.
fn fresh_wake(context: Option<&Value>) -> Option<String> {
    let context = context?;
    if context["forceFreshSession"] == true {
        return Some("a new one was asked for".to_owned());
    }
    let reason = [&context["wakeReason"], &context["reason"]];
    let reason = reason.iter().find_map(|reason| reason.as_str())?.trim();
    FRESH_WAKES
        .contains(&reason)
        .then(|| format!("the run was woken for {reason}"))
}

/// None where a run has nothing to go on with later: without a task, or with
/// a program or settings that say themselves how it goes.
pub(super) async fn plan(
    store: &Store,
    agent: &Agent,
    run: &HeartbeatRun,
    task: Option<&Issue>,
    terms: &Terms<'_>,
    context: Option<&Value>,
) -> Result<Option<SessionPlan>, StoreError> {
    let adapter = agent.adapter_type.as_str();
    let own = super::run_folder::SESSION_SETTINGS;
    let is_set = own.iter().any(|key| !terms.settings[key].is_null());
    let Some(task) = task.filter(|_| SESSIONED.contains(&adapter) && !is_set) else {
        return Ok(None);
    };
    if terms.account.is_some() && !keeps_talks(adapter) {
        // What it said is gone with the folder of its account.
        return Ok(None);
    }
    let mut plan = SessionPlan {
        task: task.id,
        adapter: adapter.to_owned(),
        digest: terms.digest(adapter, run, task),
        cwd: terms.cwd.to_string_lossy().into_owned(),
        resumed: None,
        failed_before: false,
        word: None,
        handoff: None,
    };
    let Some(last) = store.task_session(agent.id, task.id, adapter).await? else {
        return Ok(Some(plan));
    };
    let mut why = fresh_wake(context);
    if why.is_none() && last.digest != plan.digest {
        why = Some("the agent, its folder or whom it works for changed".to_owned());
    }
    if why.is_none()
        && let Some(used) = store.session_use(agent.id, &last.session).await?
    {
        why = Limits::of(adapter, &agent.runtime_config).reached(&used);
        plan.handoff = why.as_ref().map(|why| {
            format!(
                "You begin a new session on this task, as {why} in the last one. Go on from how \
                 the task stands now, and look up only what you need."
            )
        });
    }
    match why {
        Some(why) => {
            // Also when this run ends without a session of its own.
            store.drop_session(agent.id, task.id, adapter).await?;
            plan.word = Some(format!(
                "The run begins a new session instead of going on with the last one: {why}."
            ));
        }
        None if store.resume_session(run.id, &last).await? => plan.goes_on(last),
        None => {}
    }
    Ok(Some(plan))
}

impl SessionPlan {
    fn goes_on(&mut self, last: TaskSession) {
        self.word = Some(format!(
            "The run goes on with the session {}.",
            last.session
        ));
        self.failed_before = last.last_error.is_some();
        self.resumed = Some(last.session);
    }

    /// Whether the program did not know the session it was to go on with, and
    /// did nothing. Work must not be done twice, so any doubt means no.
    pub fn is_lost(&self, end: &ExecResult, usage: Option<&Value>) -> bool {
        let Some(session) = &self.resumed else {
            return false;
        };
        // It writes plain text, and may work for long before the first of it.
        if self.adapter == HERMES {
            return false;
        }
        let has_failed = end.exit_code.is_some_and(|code| code != 0) || end.error.is_some();
        if !has_failed || end.timed_out || end.signal.is_some() || used_tokens(usage) {
            return false;
        }
        let unknown = |said: &str| is_unknown(&self.adapter, said);
        // Many programs tell what they used only at the end, so what they put
        // out tells whether they worked. Of a long output the begin is cut off.
        let mut lines = end.stdout_tail.lines().map(str::trim);
        let is_idle = end.stdout_tail.len() < TAIL_CAP_BYTES / 2
            && lines.all(|line| {
                line.is_empty() || is_idle(line) || (line.contains(session) && unknown(line))
            });
        let error = end.error.as_deref().unwrap_or_default();
        is_idle
            && [end.stderr_tail.as_str(), &end.stdout_tail, error]
                .into_iter()
                .any(unknown)
    }

    pub async fn begin_anew(
        &mut self,
        store: &Store,
        run: &HeartbeatRun,
    ) -> Result<(), StoreError> {
        self.resumed = None;
        store.leave_session(run.id).await?;
        store
            .drop_session(run.agent_id, self.task, &self.adapter)
            .await
    }

    /// Keep what the next run on the task goes on with, by how this one ended.
    pub async fn keep(
        &self,
        store: &Store,
        run: &HeartbeatRun,
        end: &SessionEnd<'_>,
    ) -> Result<(), StoreError> {
        let is_failure = !end.succeeded && !end.is_cancelled;
        let is_stuck =
            is_failure && self.resumed.is_some() && self.failed_before && !used_tokens(end.usage);
        if is_stuck || (is_failure && is_spent(&self.adapter, end.error.unwrap_or_default())) {
            return store
                .drop_session(run.agent_id, self.task, &self.adapter)
                .await;
        }
        let is_hermes = self.adapter == HERMES;
        let own = end.session.filter(|id| is_id(id));
        // Hermes also tells of sessions that it does not keep.
        let own = own.filter(|id| !is_hermes || (end.succeeded && is_kept_by_hermes(id)));
        let Some(session) = own.or(self.resumed.as_deref()) else {
            return Ok(());
        };
        let ended = EndedSession {
            task: self.task,
            adapter: &self.adapter,
            session,
            cwd: &self.cwd,
            digest: &self.digest,
            resumed: self.resumed.as_deref(),
            error: end.error,
        };
        store.keep_session(run, &ended).await?;
        Ok(())
    }
}

/// How a run ended, as far as its session goes.
pub(super) struct SessionEnd<'a> {
    /// The session its program told of.
    pub session: Option<&'a str>,
    pub succeeded: bool,
    pub is_cancelled: bool,
    pub usage: Option<&'a Value>,
    pub error: Option<&'a str>,
}

fn is_id(id: &str) -> bool {
    id.len() <= MOST_ID
        && id.starts_with(|c: char| c.is_ascii_alphanumeric())
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "._-".contains(c))
}

/// `20261225_101500_ab12` or a UUID.
fn is_kept_by_hermes(id: &str) -> bool {
    let is_number =
        |text: &str, length| text.len() == length && text.bytes().all(|byte| byte.is_ascii_digit());
    let mut parts = id.splitn(3, '_');
    let parts = (parts.next(), parts.next(), parts.next());
    let is_dated = matches!(parts, (Some(day), Some(at), Some(rest))
        if is_number(day, 8) && is_number(at, 6) && rest.len() >= 4);
    is_dated || (id.len() == 36 && Uuid::parse_str(id).is_ok())
}

/// Whether the words come after each other on one line.
fn has(said: &str, words: &[&str]) -> bool {
    said.lines().any(|line| {
        let mut rest = line;
        words.iter().all(|word| match rest.find(word) {
            Some(at) => {
                rest = &rest[at + word.len()..];
                true
            }
            None => false,
        })
    })
}

/// Whether a line of output can also come from a program that never began to
/// work.
fn is_idle(line: &str) -> bool {
    let Ok(event) = serde_json::from_str::<Value>(line) else {
        return false;
    };
    match event["type"].as_str() {
        Some("result") => {
            let has_answer = ["result", "response"]
                .iter()
                .any(|key| !event[key].is_null() && event[key] != "");
            !has_answer && event["num_turns"].as_f64().unwrap_or(0.0) == 0.0
        }
        Some(kind) => IDLE_EVENTS.contains(&kind),
        None => false,
    }
}

/// Whether a program says that it does not know the session it should go on
/// with.
fn is_unknown(adapter: &str, said: &str) -> bool {
    let said = said.to_lowercase();
    let all: &[&[&str]] = match adapter {
        "claude_local" => &[
            &["no conversation found with session id"],
            &["unknown session"],
            &["session ", " not found"],
            &["not a valid uuid"],
            &["--resume requires a valid session"],
            &["is not a uuid"],
            &["does not match any session title"],
        ],
        "codex_local" => &[
            &["unknown session"],
            &["unknown thread"],
            &["session ", " not found"],
            &["thread ", " not found"],
            &["conversation ", " not found"],
            &["missing rollout path"],
            &["stale rollout path"],
            &["no rollout found for thread id"],
        ],
        "cursor" => &[
            &["unknown session"],
            &["unknown chat"],
            &["session ", " not found"],
            &["chat ", " not found"],
            &["resume ", " not found"],
            &["could not resume"],
        ],
        "opencode_local" => &[
            &["unknown session"],
            &["session", "not found"],
            &["resource not found:", "session", ".json"],
            &["notfounderror"],
            &["no session"],
        ],
        "grok_local" => &[
            &["unknown session"],
            &["session", " not found"],
            &["resume ", " not found"],
            &["invalid session"],
        ],
        _ => &[
            &["unknown session"],
            &["session", " not found"],
            &["no session"],
            &["invalid session"],
        ],
    };
    all.iter().any(|words| has(&said, words))
}

/// Whether going on with the session would only fail again.
fn is_spent(adapter: &str, said: &str) -> bool {
    if adapter != "claude_local" {
        return false;
    }
    let said = said.to_lowercase();
    said.contains("error_max_turns")
        || said.contains("could not process image")
        || has(&said, &["diagnostics.previous_message_id", "`msg_`"])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_session_serves_for_its_time() {
        let used = |runs, last_at: &str, tokens: i64| SessionUse {
            runs,
            first_at: "2026-12-20T00:00:00.000Z".to_owned(),
            last_at: last_at.to_owned(),
            last_usage: Some(json!({ "inputTokens": tokens })),
        };
        let (soon, late) = ("2026-12-20T01:00:00.000Z", "2026-12-23T00:00:00.000Z");
        let none = json!({});
        let few = json!({ "heartbeat": { "sessionCompaction": { "maxSessionRuns": "3" } } });
        let off = json!({ "heartbeat": { "sessionCompaction": { "enabled": false } } });
        for (adapter, settings, used, is_over) in [
            ("claude_local", &none, used(999, late, 9_000_000), false),
            ("claude_local", &few, used(3, soon, 1), false),
            ("claude_local", &few, used(4, soon, 1), true),
            ("grok_local", &none, used(200, soon, 1), false),
            ("grok_local", &none, used(201, soon, 1), true),
            ("grok_local", &none, used(1, late, 1), true),
            ("grok_local", &none, used(1, soon, 2_000_000), true),
            ("grok_local", &off, used(999, late, 9_000_000), false),
            ("hermes_local", &none, used(13, soon, 1), true),
        ] {
            let why = Limits::of(adapter, settings).reached(&used);
            assert_eq!(why.is_some(), is_over, "{adapter} {used:?} {why:?}");
        }
    }

    #[test]
    fn a_lost_session_is_told_from_other_errors() {
        for (adapter, said, unknown) in [
            (
                "claude_local",
                "No conversation found with session ID: x",
                true,
            ),
            ("claude_local", "Session abc not found", true),
            ("claude_local", "session\nfile not found", false),
            ("claude_local", "API Error: 529 overloaded", false),
            ("codex_local", "no rollout found for thread id 1", true),
            ("codex_local", "stream disconnected", false),
            ("pi_local", "No session here", true),
        ] {
            assert_eq!(is_unknown(adapter, said), unknown, "{adapter} {said}");
        }
        assert!(is_spent("claude_local", "failed: subtype=error_max_turns"));
        assert!(!is_spent("codex_local", "error_max_turns"));
        assert!(is_kept_by_hermes("20261225_101500_ab12"));
        assert!(is_kept_by_hermes(&Uuid::nil().to_string()));
        assert!(!is_kept_by_hermes("sess-1"));
        assert!(is_id("a.b_c-1") && !is_id("-a") && !is_id(&"a".repeat(129)));
        assert!(used_tokens(Some(&json!({ "output_tokens": 1 }))));
        assert!(!used_tokens(Some(&json!({ "inputTokens": 0 }))));
    }

    #[test]
    fn a_program_that_worked_is_not_started_again() {
        let plan = || SessionPlan {
            task: Uuid::nil(),
            adapter: "claude_local".to_owned(),
            digest: String::new(),
            cwd: String::new(),
            resumed: Some("s-1".to_owned()),
            failed_before: false,
            word: None,
            handoff: None,
        };
        let end = |stdout: &str| ExecResult {
            exit_code: Some(1),
            signal: None,
            timed_out: false,
            error: None,
            stdout_tail: stdout.to_owned(),
            stderr_tail: "No conversation found with session ID: s-1".to_owned(),
        };
        let (long, answer) = (
            "\n".repeat(TAIL_CAP_BYTES / 2),
            r#"{"type":"result","result":"Did"}"#,
        );
        for (stdout, is_lost) in [
            ("", true),
            ("Session s-1 not found", true),
            ("The session is not found by the login page", false),
            (r#"{"type":"system","subtype":"init"}"#, true),
            (r#"{"type":"result","is_error":true,"num_turns":0}"#, true),
            (r#"{"type":"result","is_error":true,"num_turns":2}"#, false),
            (answer, false),
            (r#"{"type":"assistant"}"#, false),
            (r#"{"role":"assistant"}"#, false),
            (long.as_str(), false),
        ] {
            assert_eq!(plan().is_lost(&end(stdout), None), is_lost, "{stdout}");
        }
        let hermes = SessionPlan {
            adapter: HERMES.to_owned(),
            ..plan()
        };
        assert!(!hermes.is_lost(&end("Session s-1 not found"), None));
        let plan = plan();
        let used = json!({ "outputTokens": 1 });
        assert!(!plan.is_lost(&end(""), Some(&used)));
        let killed = ExecResult {
            signal: Some("SIGKILL".to_owned()),
            ..end("")
        };
        assert!(!plan.is_lost(&killed, None));
        let late = ExecResult {
            timed_out: true,
            ..end("")
        };
        assert!(!plan.is_lost(&late, None));
        let fine = ExecResult {
            exit_code: Some(0),
            ..end("")
        };
        assert!(!plan.is_lost(&fine, None));
    }

    #[test]
    fn some_wakes_ask_for_a_new_session() {
        for (context, is_fresh) in [
            (json!({ "wakeReason": "issue_assigned" }), true),
            (json!({ "reason": "issue_assigned" }), true),
            (json!({ "forceFreshSession": true }), true),
            (json!({ "forceFreshSession": "true" }), false),
            (json!({ "wakeReason": "issue_commented" }), false),
            (json!({}), false),
        ] {
            assert_eq!(fresh_wake(Some(&context)).is_some(), is_fresh, "{context}");
        }
    }
}
