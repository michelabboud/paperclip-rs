//! Whether a program failed because its sign-in does not work (P76; TS
//! `ai-auth-failure.ts` and the `parse.ts` of the adapters).

use std::sync::LazyLock;

use regex::Regex;

/// Somebody else renewed the sign-in, after which the old one is refused.
pub(crate) const REUSED: &str = "refresh_token_reused";

/// A run whose account could not be used, so that no program was started.
pub(crate) const NO_ACCOUNT: &str = "configuration_incomplete";

fn pattern(text: &str) -> Regex {
    Regex::new(text).expect("a pattern that is written here")
}

/// An error is as long as this, at least, when only a part of standard error had
/// room in it: 500 characters, without the space around them. The ACP engine
/// takes the last ones, and others the first ones.
const CUT: usize = 400;

/// What of `error` the program did not take from standard error. Some have no
/// other word for why they failed (Hermes, the ACP engine), and tools write
/// there as well.
fn own_words(error: &str, rest: &str) -> String {
    let error = error.trim();
    let is_cut = error.chars().count() >= CUT;
    let written: Vec<&str> = rest.lines().map(str::trim).collect();
    let lines: Vec<&str> = error.lines().map(str::trim).collect();
    let own = lines.iter().enumerate().filter(|(at, line)| {
        let begins = is_cut && *at == 0;
        let ends = is_cut && at + 1 == lines.len();
        !written.iter().any(|all| {
            all == *line
                || (begins && all.ends_with(*line))
                || (ends && all.starts_with(*line))
                || (begins && ends && all.contains(*line))
        })
    });
    own.map(|(_, line)| *line).collect::<Vec<_>>().join("\n")
}

/// The code of a run that ended so. `error` is why the program says it failed,
/// and `rest` what it wrote beside its answer.
pub(crate) fn code(adapter: &str, error: &str, rest: &str) -> Option<&'static str> {
    // Only programs ask for this. Tools write there too, about what they sign
    // in to themselves.
    static ASKS: LazyLock<Regex> = LazyLock::new(|| {
        pattern(
            r"(?i)not\s+logged\s+in\b|please\s+log\s+in|please\s+run\s+(?:`?claude\s+(?:auth\s+)?login|/login)|run\s+`?codex\s+login|run\s+`?gemini\s+auth|login\s+required|requires\s+login|please\s+authenticate|invalid\s+api\s+key[\s\S]{0,120}(?:/login|claude\s+login|log\s+in)",
        )
    });
    static REFUSED: LazyLock<Regex> = LazyLock::new(|| {
        pattern(
            r"(?i)unauthori[sz]ed|\b401\b|not\s+authenticated|authentication\s+required|authentication[_\s-](?:failed|error)|failed\s+to\s+authenticate|(?:invalid|incorrect|missing)\s+(?:x-)?api[-_\s]?key|api[-_\s]?key\s+(?:is\s+)?(?:required|missing|invalid|not\s+valid)|invalid\s+credentials|missing\s+bearer|invalid\s+bearer\s+token|(?:invalid|expired|revoked)[\s\S]{0,40}(?:bearer|oauth|access)\s+token|(?:bearer|oauth|access)\s+token[\s\S]{0,40}(?:invalid|expired|revoked)",
        )
    });
    static TAKEN: LazyLock<Regex> = LazyLock::new(|| {
        pattern(
            r"(?i)refresh[_\s-]?token[_\s-]?reused|refresh\s+token\s+(?:has\s+|was\s+)?already\s+(?:been\s+)?used|token\s+reuse\s+detected",
        )
    });
    static EXPIRED: LazyLock<Regex> = LazyLock::new(|| {
        pattern(
            r"(?i)refresh[_\s-]?token[_\s-]?expired|refresh\s+token\s+(?:has\s+)?expired|expired\s+refresh\s+token",
        )
    });
    static INVALID: LazyLock<Regex> = LazyLock::new(|| {
        pattern(
            r"(?i)refresh[_\s-]?token[_\s-]?(?:invalidated|revoked|invalid)|refresh\s+token\s+(?:has\s+been\s+|was\s+)?(?:invalidated|revoked|invalid)|invalid\s+refresh\s+token|\binvalid_grant\b",
        )
    });
    let code = match adapter {
        "claude_local" => "claude_auth_required",
        "codex_local" => "codex_auth_required",
        "gemini_local" => "gemini_auth_required",
        "grok_local" => "grok_auth_required",
        "kimi_local" => "kimi_auth_required",
        "opencode_local" => "opencode_auth_required",
        "pi_local" => "pi_auth_required",
        "hermes_local" => "authentication_required",
        _ => return None,
    };
    let asks = ASKS.is_match(error) || ASKS.is_match(rest);
    let own = own_words(error, rest);
    if adapter == "codex_local" {
        for (pattern, code) in [
            (&TAKEN, REUSED),
            (&EXPIRED, "refresh_token_expired"),
            (&INVALID, "refresh_token_invalidated"),
        ] {
            // Its tools have such tokens as well.
            if pattern.is_match(&own) || (asks && pattern.is_match(rest)) {
                return Some(code);
            }
        }
    }
    (asks || REFUSED.is_match(&own)).then_some(code)
}

/// Whether a run with this code can work once somebody signs in.
pub(crate) fn is_repairable(code: &str) -> bool {
    const OTHERS: [&str; 5] = [
        NO_ACCOUNT,
        "authentication_required",
        REUSED,
        "refresh_token_expired",
        "refresh_token_invalidated",
    ];
    code.ends_with("_auth_required") || OTHERS.contains(&code)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_sign_in_that_does_not_work_is_known() {
        for (adapter, error, rest, is) in [
            (
                "claude_local",
                "Claude run failed: Invalid API key · Please run /login",
                "",
                Some("claude_auth_required"),
            ),
            (
                "claude_local",
                "Claude run failed: subtype=success: API Error: 401 {\"type\":\"error\",\
                 \"error\":{\"type\":\"authentication_error\"}}",
                "",
                Some("claude_auth_required"),
            ),
            (
                "claude_local",
                "Claude run failed: OAuth token has expired",
                "",
                Some("claude_auth_required"),
            ),
            (
                "claude_local",
                "exit code 1",
                "Not logged in",
                Some("claude_auth_required"),
            ),
            // That is about a server with tools.
            (
                "claude_local",
                "exit code 1",
                "MCP server \"x\": 401 Unauthorized, access token expired",
                None,
            ),
            (
                "codex_local",
                "exit code 1",
                "mcp x: refresh token expired, invalid_grant",
                None,
            ),
            (
                "codex_local",
                "Your access token could not be refreshed because your refresh token was already \
                 used. Please log out and sign in again.",
                "",
                Some("refresh_token_reused"),
            ),
            (
                "codex_local",
                "unexpected status 401 Unauthorized",
                "",
                Some("codex_auth_required"),
            ),
            (
                "gemini_local",
                "API key not valid. Please pass a valid API key.",
                "",
                Some("gemini_auth_required"),
            ),
            (
                "claude_local",
                "Claude run failed: model not found",
                "",
                None,
            ),
            ("claude_local", "exit code 1401", "", None),
            // These have standard error for their error.
            (
                "hermes_local",
                "github: error 401 Unauthorized\nTask failed",
                "start\ngithub: error 401 Unauthorized\nTask failed\nbye",
                None,
            ),
            (
                "hermes_local",
                "Error: please log in",
                "Error: please log in",
                Some("authentication_required"),
            ),
            (
                "hermes_local",
                "API error: 401 Unauthorized",
                "bye",
                Some("authentication_required"),
            ),
            (
                "codex_local",
                "tool: invalid_grant",
                "tool: invalid_grant\n",
                None,
            ),
            (
                "claude_local",
                "gh: You are not logged into any GitHub hosts",
                "",
                None,
            ),
            ("process", "401 Unauthorized", "", None),
        ] {
            assert_eq!(code(adapter, error, rest), is, "{error} {rest}");
            assert!(is.is_none_or(is_repairable));
        }
        // The first line of it is not whole.
        let rest = format!("tool: {} 401 Unauthorized\nit ended\n", "x".repeat(600));
        let cut = &rest.trim_end()[rest.trim_end().len() - 500..];
        assert_eq!(code("gemini_local", cut, &rest), None);
        // More was written before the program was gone.
        assert_eq!(code("gemini_local", cut, &format!("{rest}bye\n")), None);
        // Nor is the last one, in an error that is cut at its other end.
        let line = format!("ERROR x: 401 Unauthorized {}", "x".repeat(600));
        let before = format!("ERROR y: {}\n{line}", "y".repeat(100));
        for rest in [line, before] {
            assert_eq!(code("hermes_local", &rest[..500], &rest), None);
        }
        // A short one that begins like a line there is its own.
        let said = code("hermes_local", "401 Unauthorized", "401 Unauthorized by x");
        assert_eq!(said, Some("authentication_required"));
        assert!(is_repairable(NO_ACCOUNT));
        assert!(!is_repairable("provider_quota"));
    }
}
