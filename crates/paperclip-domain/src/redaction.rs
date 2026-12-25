//! Credential redaction for values and free text (upstream parity:
//! `server/src/redaction.ts`).
//!
//! # Rules
//!
//! [`redact_value`] walks a `serde_json::Value` recursively:
//!
//! - **Objects**: a key whose lowercase form contains any of
//!   `password`, `passwd`, `secret`, `token`, `api_key`, `apikey`,
//!   `api-key`, `authorization`, `credential`, `private_key`,
//!   `access_key`, `client_secret`, `cookie`, `master_key`,
//!   `encryption_key`, `session`, `pwd`, or `passphrase` is a
//!   credential key. (`session` over-redacts e.g. `session_id`;
//!   that is intended.)
//!   Its value is replaced with `"***REDACTED***"`, whatever its type,
//!   with two exemptions below. Non-credential values recurse.
//! - **Number exemption**: number values are *never* redacted, even
//!   under a credential key. Upstream exempts finite-number audit
//!   counts, and this port takes the simpler, stricter-to-spec form:
//!   numeric usage (`token_count`, `input_tokens`, `output_tokens`,
//!   cached-token counts) and money amounts stay intact.
//! - **Null exemption**: `null` values stay `null` (key presence is
//!   kept, no secret material is present to hide).
//! - **Arrays**: elements recurse.
//! - **Strings**: free-text redaction ([`redact_text`]) applies, so a
//!   JWT-shaped string becomes `"***REDACTED***"` and embedded
//!   `Bearer …` tokens become `Bearer ***REDACTED***`.
//! - Booleans and numbers outside credential keys pass through.
//!
//! [`redact_text`] applies five hand-scanned replacements, in order:
//!
//! 1. `Bearer <token>` (the word `bearer`, case-insensitive, followed
//!    by spaces/tabs and a non-whitespace token) becomes
//!    `Bearer ***REDACTED***`. A preceding `Authorization:` is
//!    outside the matched span and survives untouched.
//! 2. `Basic <token>` (the word `basic`, case-insensitive, followed
//!    by spaces/tabs and a non-whitespace token of at least 8
//!    characters) becomes `Basic ***REDACTED***`.
//! 3. `key=value` / `key: value` pairs whose key (lowercased) contains
//!    `password`, `passwd`, `secret`, `token`, `api_key`, `apikey`,
//!    `api-key`, `authorization`, `cookie`, `credential`,
//!    `private_key`, `session`, `master_key`, `pwd`, or `passphrase`:
//!    a value (non-whitespace run) of at least 4 characters becomes
//!    `***REDACTED***`. The key, delimiter, and spacing before the
//!    value are preserved verbatim. A `Basic`/`Bearer` scheme word as
//!    the value is left to steps 1–2.
//! 4. JWT-shaped substrings: three base64url segments
//!    (`[A-Za-z0-9_-]{8,}`) separated by dots become `***REDACTED***`.
//! 5. Words that begin as the keys of known services do (`ghp_…`,
//!    `sk-…`, `AKIA…`; see `KNOWN_KEYS`) become `***REDACTED***`,
//!    also where nothing says that a key follows.
//!
//! # Limits
//!
//! - Heuristic, not a parser: secrets split across lines, encoded
//!   payloads, `Basic …` tokens under 8 characters, and
//!   values shorter than 4 characters in `key=value` text are not
//!   caught. JWTs with a signature segment under 8 characters are
//!   missed.
//! - Key matching is substring-based and over-redacts by design:
//!   `"token_type": "Bearer"` is redacted, as is any non-number value
//!   under a key merely containing `secret` (e.g. `secretSanta`).
//! - The number exemption means a genuinely secret *numeric* value
//!   under a credential key would pass through; accepted because
//!   token/money counts sharing those key shapes must survive.
//! - Over-redaction in the safe direction is preferred throughout:
//!   when in doubt, the credential-shaped thing is replaced.

use serde_json::{Map, Value};

/// Replacement marker written wherever a secret was redacted.
pub const REDACTED: &str = "***REDACTED***";

/// Substrings (matched against the lowercased key) that mark a value
/// as credential material in [`redact_value`].
const CREDENTIAL_KEY_PARTS: &[&str] = &[
    "password",
    "passwd",
    "secret",
    "token",
    "api_key",
    "apikey",
    "api-key",
    "authorization",
    "credential",
    "private_key",
    "access_key",
    "client_secret",
    "cookie",
    "master_key",
    "encryption_key",
    "session",
    "pwd",
    "passphrase",
];

/// Substrings that mark a `key=value` / `key: value` pair in free text
/// for [`redact_text`].
const TEXT_KEY_PARTS: &[&str] = &[
    "password",
    "passwd",
    "secret",
    "token",
    "api_key",
    "apikey",
    "api-key",
    "authorization",
    "cookie",
    "credential",
    "private_key",
    "session",
    "master_key",
    "pwd",
    "passphrase",
];

/// Whether `key` names credential material (case-insensitive substring
/// match against [`CREDENTIAL_KEY_PARTS`]).
fn is_credential_key(key: &str) -> bool {
    let lower = key.to_lowercase();
    CREDENTIAL_KEY_PARTS.iter().any(|part| lower.contains(part))
}

/// Whether `key` names credential material in free text
/// (case-insensitive substring match against [`TEXT_KEY_PARTS`]).
fn is_text_credential_key(key: &str) -> bool {
    let lower = key.to_lowercase();
    TEXT_KEY_PARTS.iter().any(|part| lower.contains(part))
}

/// Return a redacted deep copy of `value`; see the module docs for the
/// full rule set.
pub fn redact_value(value: &Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut out = Map::with_capacity(map.len());
            for (key, val) in map {
                let redacted = if matches!(val, Value::Number(_) | Value::Null) {
                    // Numbers (token/money counts) and null are never
                    // redacted, even under a credential key.
                    val.clone()
                } else if is_credential_key(key) {
                    Value::String(REDACTED.to_owned())
                } else {
                    redact_value(val)
                };
                out.insert(key.clone(), redacted);
            }
            Value::Object(out)
        }
        Value::Array(items) => Value::Array(items.iter().map(redact_value).collect()),
        Value::String(text) => Value::String(redact_text(text)),
        other => other.clone(),
    }
}

/// Redact credential material from free text; see the module docs for
/// the four replacements and their order.
pub fn redact_text(text: &str) -> String {
    let after_bearer = redact_bearer_tokens(text);
    let after_basic = redact_basic_tokens(&after_bearer);
    let after_key_values = redact_key_values(&after_basic);
    redact_known_keys(&redact_jwt_substrings(&after_key_values))
}

/// How the keys of known services begin (TS `SECRET_TEXT_HINTS`), and how much
/// has to follow at least.
const KNOWN_KEYS: [(&str, usize); 26] = [
    ("sk-", 12),
    ("sk_live_", 12),
    ("sk_test_", 12),
    ("rk_live_", 12),
    ("rk_test_", 12),
    ("ghp_", 12),
    ("gho_", 12),
    ("ghu_", 12),
    ("ghs_", 12),
    ("ghr_", 12),
    ("github_pat_", 12),
    ("glpat-", 12),
    ("xoxa-", 10),
    ("xoxb-", 10),
    ("xoxp-", 10),
    ("xoxr-", 10),
    ("xoxs-", 10),
    ("AIza", 30),
    ("npm_", 30),
    ("hf_", 30),
    ("lin_api_", 30),
    // Ours.
    ("pcp_board_", 40),
    ("pcp_claim_", 40),
    ("pcp_cli_auth_", 40),
    ("pcp_invite_", 40),
    ("clm_", 32),
];

/// Whether a whole word is the key of a known service. "sk-" also begins names
/// such as `sk-learn-pipelines`, which have no digit.
fn is_known_key(word: &str) -> bool {
    // These have one length, and begin as ordinary words do too.
    let is_aws = |rest: &str| {
        rest.len() == 16
            && rest
                .bytes()
                .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
    };
    let is_ours = |rest: &str| rest.len() == 64 && rest.bytes().all(|b| b.is_ascii_hexdigit());
    if ["AKIA", "ASIA"]
        .iter()
        .any(|begins| word.strip_prefix(begins).is_some_and(is_aws))
        || word.strip_prefix("pc_").is_some_and(is_ours)
    {
        return true;
    }
    KNOWN_KEYS.iter().any(|(begins, least)| {
        word.strip_prefix(begins).is_some_and(|rest| {
            rest.len() >= *least && (*begins != "sk-" || rest.bytes().any(|b| b.is_ascii_digit()))
        })
    })
}

fn redact_known_keys(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let (mut last, mut i) = (0usize, 0usize);
    while i < bytes.len() {
        if !is_word_byte(bytes[i]) {
            i += 1;
            continue;
        }
        let start = i;
        while i < bytes.len() && is_word_byte(bytes[i]) {
            i += 1;
        }
        if is_known_key(&text[start..i]) {
            out.push_str(&text[last..start]);
            out.push_str(REDACTED);
            last = i;
        }
    }
    out.push_str(&text[last..]);
    out
}

fn is_jwt_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-' || byte == b'.'
}

fn is_key_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-'
}

fn is_word_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-'
}

fn is_inline_space(byte: u8) -> bool {
    byte == b' ' || byte == b'\t'
}

fn is_whitespace_byte(byte: u8) -> bool {
    matches!(byte, b' ' | b'\t' | b'\n' | b'\r')
}

/// The quotes around the header of a token, as in JSON, are not a part of it.
fn ends_token(byte: u8) -> bool {
    is_whitespace_byte(byte) || matches!(byte, b'"' | b'\'' | b'\\')
}

/// Where a token begins that can be in quotes of its own, and where it ends.
fn token_at(bytes: &[u8], from: usize) -> Option<(usize, usize)> {
    let quotes = bytes[from..].iter();
    let quotes = quotes.take_while(|&&b| matches!(b, b'"' | b'\'' | b'\\'));
    let start = from + quotes.count();
    let end = bytes[start..].iter().take_while(|&&b| !ends_token(b));
    let end = start + end.count();
    // These quotes ended a text, and this is what follows it.
    let is_next =
        start > from && matches!(bytes.get(start), Some(b',' | b':' | b'}' | b']' | b')'));
    (end > start && !is_next).then_some((start, end))
}

/// Replace every `Bearer <token>` span with `Bearer ***REDACTED***`.
fn redact_bearer_tokens(text: &str) -> String {
    let bytes = text.as_bytes();
    let lower = text.to_ascii_lowercase();
    let lower_bytes = lower.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut last = 0usize;
    let mut i = 0usize;
    while i + 6 <= bytes.len() {
        let word_boundary_before = i == 0 || !is_word_byte(bytes[i - 1]);
        if word_boundary_before && &lower_bytes[i..i + 6] == b"bearer" {
            let mut token_start = i + 6;
            while token_start < bytes.len() && is_inline_space(bytes[token_start]) {
                token_start += 1;
            }
            if token_start > i + 6 && token_start < bytes.len() {
                if let Some((start, token_end)) = token_at(bytes, token_start) {
                    out.push_str(&text[last..i]);
                    out.push_str("Bearer ");
                    out.push_str(&text[token_start..start]);
                    out.push_str(REDACTED);
                    last = token_end;
                    i = token_end;
                    continue;
                }
            }
        }
        i += 1;
    }
    out.push_str(&text[last..]);
    out
}

/// Replace every `Basic <token>` span (token at least 8 characters)
/// with `Basic ***REDACTED***`.
fn redact_basic_tokens(text: &str) -> String {
    let bytes = text.as_bytes();
    let lower = text.to_ascii_lowercase();
    let lower_bytes = lower.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut last = 0usize;
    let mut i = 0usize;
    while i + 5 <= bytes.len() {
        let word_boundary_before = i == 0 || !is_word_byte(bytes[i - 1]);
        if word_boundary_before && &lower_bytes[i..i + 5] == b"basic" {
            let mut token_start = i + 5;
            while token_start < bytes.len() && is_inline_space(bytes[token_start]) {
                token_start += 1;
            }
            if token_start > i + 5 && token_start < bytes.len() {
                if let Some((start, token_end)) = token_at(bytes, token_start)
                    && text[start..token_end].chars().count() >= 8
                {
                    out.push_str(&text[last..i]);
                    out.push_str("Basic ");
                    out.push_str(&text[token_start..start]);
                    out.push_str(REDACTED);
                    last = token_end;
                    i = token_end;
                    continue;
                }
            }
        }
        i += 1;
    }
    out.push_str(&text[last..]);
    out
}

/// The quote at `at` with the backslashes before it: the quote, how many
/// backslashes, and where what follows begins.
fn quote_at(bytes: &[u8], at: usize) -> Option<(u8, usize, usize)> {
    let slashes = bytes[at..].iter().take_while(|&&b| b == b'\\').count();
    let quote = *bytes.get(at + slashes)?;
    matches!(quote, b'"' | b'\'').then_some((quote, slashes, at + slashes + 1))
}

/// Where the text ends that a quote after so many backslashes opened: at the
/// backslashes of the quote that closes it. JSON in a string of JSON has one
/// backslash before its quotes, in another string three, and a quote inside of
/// such a text has more of them. One with less ends the text around it, and so
/// this one too, which was cut off.
fn quoted_end(bytes: &[u8], from: usize, quote: u8, slashes: usize) -> Option<usize> {
    let mut before = 0usize;
    for (i, &byte) in bytes.iter().enumerate().skip(from) {
        match byte {
            b'\n' | b'\r' => return None,
            b'\\' => before += 1,
            _ if byte == quote && before < slashes => return Some(i - before),
            _ if byte == quote && before % (2 * (slashes + 1)) == slashes => {
                return Some(i - slashes);
            }
            _ => before = 0,
        }
    }
    None
}

/// How a shell writes an apostrophe in a text in apostrophes, also within JSON.
const APOSTROPHES: [&[u8]; 4] = [br"'\''", br#"'"'"'"#, br"'\\''", br#"'\"'\"'"#];

/// Where a value ends that goes on after its quotes, as a shell joins what is
/// written without a space between. `end` is where the first part ends.
fn joined_end(bytes: &[u8], mut end: usize) -> usize {
    while let Some(joint) = APOSTROPHES.iter().find(|&&j| bytes[end..].starts_with(j)) {
        let Some(next) = quoted_end(bytes, end + joint.len(), b'\'', 0) else {
            break;
        };
        end = next;
    }
    let Some((_, _, after)) = quote_at(bytes, end) else {
        return end;
    };
    let is_quote = |b: u8| matches!(b, b'"' | b'\'' | b'\\');
    let is_end =
        |b: u8| is_whitespace_byte(b) || matches!(b, b',' | b';' | b':' | b'}' | b']' | b')');
    // More quotes can end the text around it, and so can a new line in JSON.
    let quotes = bytes[after..].iter().take_while(|&&b| is_quote(b)).count();
    let next = after + quotes;
    let is_line = bytes[next - 1] == b'\\' && matches!(bytes.get(next), Some(b'n' | b'r' | b't'));
    if is_line || bytes.get(next).is_none_or(|&b| is_end(b)) {
        return end;
    }
    let rest = bytes[after..]
        .iter()
        .take_while(|&&b| !is_whitespace_byte(b));
    let mut last = after + rest.count();
    while last > after && (is_quote(bytes[last - 1]) || is_end(bytes[last - 1])) {
        last -= 1;
    }
    last
}

/// Replace the value of every credential-shaped `key=value` /
/// `key: value` pair (value at least 4 characters) with the marker,
/// preserving the key, delimiter, and spacing verbatim. A value in quotes is
/// replaced whole and keeps them, also in JSON.
fn redact_key_values(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut last = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        if !is_key_byte(bytes[i]) {
            i += 1;
            continue;
        }
        let key_start = i;
        while i < bytes.len() && is_key_byte(bytes[i]) {
            i += 1;
        }
        let key_end = i;
        let closed = quote_at(bytes, key_end);
        let mut pos = closed.map_or(key_end, |(_, _, after)| after);
        while pos < bytes.len() && is_inline_space(bytes[pos]) {
            pos += 1;
        }
        if pos >= bytes.len() || (bytes[pos] != b'=' && bytes[pos] != b':') {
            continue;
        }
        pos += 1;
        while pos < bytes.len() && is_inline_space(bytes[pos]) {
            pos += 1;
        }
        if let Some((quote, slashes, start)) = quote_at(bytes, pos) {
            if !is_text_credential_key(&text[key_start..key_end]) {
                // There can be one within.
                i = start;
                continue;
            }
            let end = quoted_end(bytes, start, quote, slashes).or_else(|| {
                // Cut off. What is left of the line belongs to it.
                let rest = &bytes[start..];
                let line = rest.iter().take_while(|&&b| b != b'\n' && b != b'\r');
                closed.map(|_| start + line.count())
            });
            if let Some(end) = end {
                let end = match closed {
                    Some(_) => end,
                    None => joined_end(bytes, end),
                };
                if end > start {
                    out.push_str(&text[last..start]);
                    out.push_str(REDACTED);
                    last = end;
                    i = end;
                } else {
                    i = start;
                }
                continue;
            }
        }
        if closed.is_some() {
            // A number, or not a value.
            i = pos;
            continue;
        }
        let value_start = pos;
        let mut value_end = value_start;
        while value_end < bytes.len() && !is_whitespace_byte(bytes[value_end]) {
            value_end += 1;
        }
        // Trailing sentence punctuation stays outside the redaction.
        let mut core_end = value_end;
        while core_end > value_start && matches!(bytes[core_end - 1], b',' | b';') {
            core_end -= 1;
        }
        let key = &text[key_start..key_end];
        let value_len = text[value_start..core_end].chars().count();
        // A `Basic`/`Bearer` scheme word belongs to the scheme-word
        // passes above; redacting it here would orphan the token.
        let value_word = &text[value_start..core_end];
        let is_scheme_word =
            value_word.eq_ignore_ascii_case("basic") || value_word.eq_ignore_ascii_case("bearer");
        let mut after_value = value_end;
        let mut saw_space = false;
        while after_value < bytes.len() && is_inline_space(bytes[after_value]) {
            after_value += 1;
            saw_space = true;
        }
        let followed_by_token =
            saw_space && after_value < bytes.len() && !is_whitespace_byte(bytes[after_value]);
        if is_text_credential_key(key) && value_len >= 4 && !(is_scheme_word && followed_by_token) {
            out.push_str(&text[last..value_start]);
            out.push_str(REDACTED);
            last = core_end;
        }
        i = value_end;
    }
    out.push_str(&text[last..]);
    out
}

/// Replace JWT-shaped substrings (three base64url segments of at
/// least 8 characters, dot-separated) with the marker.
fn redact_jwt_substrings(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut last = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        if !is_jwt_byte(bytes[i]) {
            i += 1;
            continue;
        }
        let run_start = i;
        while i < bytes.len() && is_jwt_byte(bytes[i]) {
            i += 1;
        }
        // A trailing dot is sentence punctuation, not a separator.
        let mut core_end = i;
        while core_end > run_start && bytes[core_end - 1] == b'.' {
            core_end -= 1;
        }
        let core = &text[run_start..core_end];
        let mut segments = core.split('.');
        let is_jwt = segments.clone().count() == 3
            && segments.all(|segment| {
                segment.len() >= 8
                    && segment
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
            });
        if is_jwt {
            out.push_str(&text[last..run_start]);
            out.push_str(REDACTED);
            last = core_end;
        }
    }
    out.push_str(&text[last..]);
    out
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::{redact_text, redact_value};

    /// A syntactically JWT-shaped token: three base64url segments,
    /// each at least 8 characters.
    const JWT: &str = "eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.\
                       eyJzdWIiOiIxMjM0NTY3ODkwIiwibmFtZSI6IkpvaG4ifQ.\
                       SflKxwRJSMeKKF2QT4fwpMeJf36POk6yJV_adQssw5c";

    #[test]
    fn keys_of_known_services_are_found_without_a_name() {
        for key in [
            "ghp_abcdefghijklmnopqrstuvwxyz0123456789",
            "github_pat_11ABCDEFG0abcdefghijkl",
            "sk-ant-api03-abcdefghijkl",
            "AKIAIOSFODNN7EXAMPLE",
            "xoxb-1234567890-abc",
        ] {
            let said = redact_text(&format!("Done, with ({key}), ok"));
            assert_eq!(said, "Done, with (***REDACTED***), ok");
        }
        for plain in [
            "task-management-of-2026-and-more",
            "sk-learn-pipelines-everywhere",
            "ghp_short",
            "pcp_invite_people_to_the_company",
            "ASIA-PACIFIC-SALES-REPORT",
            "pc_of_the_team_in_the_other_building",
            "a_ghp_abcdefghijklmnopqrstuvwxyz",
            "Zahlen für Übersicht",
        ] {
            assert_eq!(redact_text(plain), plain);
        }
    }

    #[test]
    fn our_own_keys_are_found_too() {
        let secret = "0123456789abcdef".repeat(4);
        for begins in [
            "pc_",
            "pcp_board_",
            "pcp_claim_",
            "pcp_cli_auth_",
            "pcp_invite_",
        ] {
            let said = redact_text(&format!("It is {begins}{secret}."));
            assert_eq!(said, "It is ***REDACTED***.", "{begins}");
        }
    }

    #[test]
    fn nested_object_redacts_credential_values() {
        let value = json!({
            "user": {
                "name": "ada",
                "password": "hunter2",
                "profile": { "api_key": "sk-live-123", "note": "hi" }
            },
            "tags": ["ok"]
        });
        let expected = json!({
            "user": {
                "name": "ada",
                "password": "***REDACTED***",
                "profile": { "api_key": "***REDACTED***", "note": "hi" }
            },
            "tags": ["ok"]
        });
        assert_eq!(redact_value(&value), expected);
    }

    #[test]
    fn token_count_number_is_kept() {
        let value = json!({
            "token_count": 42,
            "tokenCount": 7,
            "input_tokens": 100,
            "output_tokens": 25,
            "cached_tokens": 3,
            "token": 1234,
            "cost_cents": 99
        });
        assert_eq!(redact_value(&value), value);
    }

    #[test]
    fn null_under_credential_key_stays_null() {
        let value = json!({ "password": null, "cookie": null, "name": "x" });
        assert_eq!(redact_value(&value), value);
        assert_eq!(redact_value(&Value::Null), Value::Null);
    }

    #[test]
    fn jwt_string_is_redacted() {
        let value = json!({ "session": JWT });
        assert_eq!(redact_value(&value), json!({ "session": "***REDACTED***" }));
        assert_eq!(redact_text(JWT), "***REDACTED***");
    }

    #[test]
    fn bearer_token_in_sentence_is_redacted() {
        assert_eq!(
            redact_text("Authorization: Bearer abc.def.ghi token"),
            "Authorization: Bearer ***REDACTED*** token"
        );
        assert_eq!(
            redact_text("she sent bearer XYZ123 along"),
            "she sent Bearer ***REDACTED*** along"
        );
        assert_eq!(
            redact_value(&json!("header: BEARER tok12345 end")),
            json!("header: Bearer ***REDACTED*** end")
        );
    }

    #[test]
    fn password_assignment_in_text_is_redacted() {
        assert_eq!(
            redact_text("login password=hunter2 failed"),
            "login password=***REDACTED*** failed"
        );
        assert_eq!(
            redact_text("API_KEY: sk-live-123 rest"),
            "API_KEY: ***REDACTED*** rest"
        );
        assert_eq!(
            redact_text("client_secret=shhh42, ok"),
            "client_secret=***REDACTED***, ok"
        );
    }

    #[test]
    fn a_credential_in_quotes_is_redacted_whole() {
        for (said, shown) in [
            (
                r#"{"password": "hunter 2", "a": "b"}"#,
                r#"{"password": "***REDACTED***", "a": "b"}"#,
            ),
            (
                r#"{"token":"a\"b\\","n":1}"#,
                r#"{"token":"***REDACTED***","n":1}"#,
            ),
            (
                r#"{"said":"{\"api_key\":\"x\\\"y\",\"n\":1}"}"#,
                r#"{"said":"{\"api_key\":\"***REDACTED***\",\"n\":1}"}"#,
            ),
            (
                "password='my dog' and token=\"t\";",
                "password='***REDACTED***' and token=\"***REDACTED***\";",
            ),
            (
                r"PASSWORD='abcdef'\''ghijkl' next",
                "PASSWORD='***REDACTED***' next",
            ),
            (
                r#"password='ab;c'"'"';d e' next"#,
                "password='***REDACTED***' next",
            ),
            (
                r#"{"said":"password=\"abcd\"\nnext","n":1}"#,
                r#"{"said":"password=\"***REDACTED***\"\nnext","n":1}"#,
            ),
            (
                r#"password=""hunter2345 password="foo"barbaz1, ok"#,
                r#"password="***REDACTED*** password="***REDACTED***, ok"#,
            ),
            (
                r#"{"cmd":"login password='abcd'","n":1}"#,
                r#"{"cmd":"login password='***REDACTED***'","n":1}"#,
            ),
            (
                r#"Authorization: Bearer "opaque-token-1234""#,
                r#"Authorization: Bearer "***REDACTED***""#,
            ),
            (
                r#"Authorization: Basic "dXNlcjpwYXNz""#,
                r#"Authorization: Basic "***REDACTED***""#,
            ),
            (
                r#"curl -H 'Authorization: Bearer '"opaque-token-1234" x"#,
                r#"curl -H 'Authorization: Bearer '"***REDACTED***" x"#,
            ),
            (
                r#"{"cmd":"curl -H \"Authorization: Bearer \\\"opaque-token-1234\\\"\""}"#,
                r#"{"cmd":"curl -H \"Authorization: Bearer \\\"***REDACTED***\\\"\""}"#,
            ),
            // Cut off.
            (
                r#"{"said":"{\"password\":\"abcd","other":"x \"hi\"","n":1}"#,
                r#"{"said":"{\"password\":\"***REDACTED***","other":"x \"hi\"","n":1}"#,
            ),
            (
                "{\"secret\": \"so it be\nnext",
                "{\"secret\": \"***REDACTED***\nnext",
            ),
            (
                r#"{"headers":["Bearer abc.def","Basic dXNlcjpwYXNz"],"n":1}"#,
                r#"{"headers":["Bearer ***REDACTED***","Basic ***REDACTED***"],"n":1}"#,
            ),
            (
                r#"{"authorization":"Bearer abc.def","n":1}"#,
                r#"{"authorization":"***REDACTED***","n":1}"#,
            ),
        ] {
            assert_eq!(redact_text(said), shown);
        }
        for plain in [
            r#"{"input_tokens":1234,"token":"","name":"x"}"#,
            r#"the "session" is: over"#,
            r#"{"scheme":"Bearer ","other":"Basic ","n":"abcdefgh"}"#,
        ] {
            assert_eq!(redact_text(plain), plain);
        }
    }

    #[test]
    fn a_long_text_without_spaces_takes_no_longer() {
        let began = std::time::Instant::now();
        for part in ["a='b'", "password='b'", "a=\"", "token=\\\"", "a='b'\\''"] {
            let text = part.repeat(512 * 1024 / part.len());
            assert!(!redact_text(&text).is_empty());
        }
        assert!(began.elapsed().as_secs() < 5, "{:?}", began.elapsed());
    }

    #[test]
    fn array_elements_recurse() {
        let value = json!([
            { "secret": "s1" },
            "note Bearer tok9999",
            ["nested", { "cookie": "a=b" }],
            5,
            null
        ]);
        let expected = json!([
            { "secret": "***REDACTED***" },
            "note Bearer ***REDACTED***",
            ["nested", { "cookie": "***REDACTED***" }],
            5,
            null
        ]);
        assert_eq!(redact_value(&value), expected);
    }

    #[test]
    fn normal_strings_are_untouched() {
        assert_eq!(redact_text("hello world"), "hello world");
        assert_eq!(redact_value(&json!("hello world")), json!("hello world"));
        let value = json!({ "greeting": "hello world", "count": 3, "ok": true });
        assert_eq!(redact_value(&value), value);
        // Short values and non-credential keys in text survive.
        assert_eq!(redact_text("password=abc"), "password=abc");
        assert_eq!(redact_text("note: hello there"), "note: hello there");
    }

    #[test]
    fn credential_key_matching_is_case_insensitive() {
        let value = json!({
            "Password": "hunter2",
            "API_KEY": "sk-1",
            "Api-Key": "sk-2",
            "AUTHORIZATION": "Bearer tok",
            "Client_Secret": "shh",
            "PRIVATE_KEY": "-----BEGIN-----",
            "apiKey": "sk-3"
        });
        let redacted = redact_value(&value);
        let obj = redacted.as_object().expect("object");
        for (key, val) in obj {
            assert_eq!(val, "***REDACTED***", "key {key}");
        }
    }

    #[test]
    fn non_string_credential_values_become_marker_string() {
        let value = json!({
            "token": ["a", "b"],
            "secret": { "inner": 1 },
            "password": true
        });
        assert_eq!(
            redact_value(&value),
            json!({
                "token": "***REDACTED***",
                "secret": "***REDACTED***",
                "password": "***REDACTED***"
            })
        );
    }

    #[test]
    fn jwt_substring_in_sentence_is_redacted() {
        let text = format!("leaked {JWT} yesterday");
        assert_eq!(redact_text(&text), "leaked ***REDACTED*** yesterday");
        // Trailing sentence period survives.
        let text = format!("leaked {JWT}.");
        assert_eq!(redact_text(&text), "leaked ***REDACTED***.");
    }

    #[test]
    fn basic_auth_in_text_is_redacted() {
        assert_eq!(
            redact_text("Authorization: Basic dXNlcjpoaW50ZXIy"),
            "Authorization: Basic ***REDACTED***"
        );
        assert_eq!(
            redact_text("sent basic [REDACTED] along"),
            "sent Basic ***REDACTED*** along"
        );
        // Tokens under 8 characters are left alone.
        assert_eq!(redact_text("Basic abc12"), "Basic abc12");
        // Bearer still resolves cleanly under Authorization now that
        // `authorization` is a text key part.
        assert_eq!(
            redact_text("Authorization: Bearer [REDACTED] token"),
            "Authorization: Bearer ***REDACTED*** token"
        );
    }

    #[test]
    fn cookie_and_session_text_is_redacted() {
        assert_eq!(
            redact_text("Cookie: pc_session=abc123def456; Path=/"),
            "Cookie: ***REDACTED***; Path=/"
        );
        assert_eq!(
            redact_text("the session cookie is pc_session=abc123def456 ok"),
            "the session cookie is pc_session=***REDACTED*** ok"
        );
        assert_eq!(
            redact_text("session=abc123def456"),
            "session=***REDACTED***"
        );
    }

    #[test]
    fn new_credential_keys_redact_in_objects_and_text() {
        let value = json!({
            "master_key": "mk-12345",
            "encryption_key": "ek-12345",
            "session_id": "sess-12345",
            "pwd": "pw-12345",
            "passphrase": "pp-12345",
            "session": 42,
            "token_count": 42
        });
        let redacted = redact_value(&value);
        let obj = redacted.as_object().expect("object");
        for key in [
            "master_key",
            "encryption_key",
            "session_id",
            "pwd",
            "passphrase",
        ] {
            assert_eq!(obj[key], "***REDACTED***", "key {key}");
        }
        // Number and null exemptions still apply to the new keys.
        assert_eq!(obj["session"], 42);
        assert_eq!(obj["token_count"], 42);

        assert_eq!(
            redact_text("master_key=mk1234567890 done"),
            "master_key=***REDACTED*** done"
        );
        assert_eq!(
            redact_text("passphrase: correct-horse done"),
            "passphrase: ***REDACTED*** done"
        );
        assert_eq!(
            redact_text("credential=cred123456 done"),
            "credential=***REDACTED*** done"
        );
        assert_eq!(
            redact_text("private_key=key123456 done"),
            "private_key=***REDACTED*** done"
        );
    }
}
