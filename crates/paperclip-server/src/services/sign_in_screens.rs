//! What the programs of providers show when somebody signs in to a plan (P75;
//! TS `setup-token-parse.ts`, `device-login-parse.ts`, `browser-login.ts`).
//!
//! Only an address of the provider itself is ever told to anybody.

use std::sync::LazyLock;

use regex::Regex;
use reqwest::Url;

const LONGEST_ADDRESS: usize = 2048;
const MENU: &str = "Choose a sign-in method";
const WITH_GROK: &str = "Sign in with Grok";
/// How far below the address the code can be.
const LINES_TO_CODE: usize = 8;

fn pattern(text: &str) -> Regex {
    Regex::new(text).expect("a pattern that is written here")
}

/// The text without what moves the cursor or sets colours. Of a link only its
/// address stays, which is not cut into lines.
fn plain(screen: &str) -> String {
    static LINK: LazyLock<Regex> = LazyLock::new(|| {
        pattern(
            r"(?s)\x1b\]8;[^;\x1b\x07]*;([^\x1b\x07]+)(?:\x1b\\|\x07).*?\x1b\]8;[^;\x1b\x07]*;(?:\x1b\\|\x07)",
        )
    });
    static TITLE: LazyLock<Regex> = LazyLock::new(|| pattern(r"\x1b\][^\x1b\x07]*(?:\x1b\\|\x07)"));
    static TO_THE_RIGHT: LazyLock<Regex> = LazyLock::new(|| pattern(r"\x1b\[[0-9;]*[GC]"));
    static OTHER: LazyLock<Regex> = LazyLock::new(|| pattern(r"\x1b\[[0-?]*[ -/]*[@-~]"));
    let text = LINK.replace_all(screen, "$1");
    let text = TITLE.replace_all(&text, "");
    let text = TO_THE_RIGHT.replace_all(&text, " ");
    // Some only go back to the start of the line, where a new one is meant.
    let text = OTHER.replace_all(&text, "").replace("\r\n", "\n");
    text.replace('\r', "\n")
}

/// The address when it is one of the provider, with nothing in it that could
/// lead elsewhere.
fn address(text: &str, host: &str, path: &str) -> Option<Url> {
    let address = Url::parse(text)
        .ok()
        .filter(|_| text.len() <= LONGEST_ADDRESS)?;
    let is_theirs = address.scheme() == "https"
        && address.host_str() == Some(host)
        && address.port().is_none()
        && address.path() == path
        && address.username().is_empty()
        && address.password().is_none()
        && address.fragment().is_none();
    is_theirs.then_some(address)
}

/// Where to sign in to Claude, once it also asks for the code.
pub(super) fn of_claude(screen: &str) -> Option<String> {
    const BEFORE: &str = "the url below to sign in";
    const ASKS: &str = "Paste code here if prompted";
    let text = plain(screen);
    let start = text.to_ascii_lowercase().find(BEFORE)? + BEFORE.len();
    let lines: Vec<&str> = text[start..].lines().map(str::trim).collect();
    let is_theirs = |text: &str| {
        let found = address(text, "claude.ai", "/oauth/authorize")
            .or_else(|| address(text, "claude.com", "/cai/oauth/authorize"));
        // An address that already has a key in it is none to sign in at.
        found.is_some_and(|found| found.query().is_some()) && !text.contains("sk-ant-")
    };
    let first = lines.iter().position(|line| line.starts_with("https://"))?;
    // A long one goes on in the next line, when this one is full.
    let is_part = |line: &str| {
        let is_sign =
            |sign: char| sign.is_ascii_alphanumeric() || "-._~:/?#[]@!$&'()*+,;=%".contains(sign);
        !line.is_empty() && line.chars().all(is_sign)
    };
    let width = lines[first].len();
    let mut whole = String::new();
    let mut after = first;
    for line in lines[first..].iter().filter(|line| !line.is_empty()) {
        let is_first = whole.is_empty();
        if !is_part(line) || (!is_first && line.starts_with("https://")) {
            break;
        }
        whole.push_str(line);
        after += 1;
        if line.len() < width {
            break;
        }
    }
    let asks = lines[after..].iter().any(|line| line.starts_with(ASKS));
    (asks && is_theirs(&whole)).then_some(whole)
}

/// The sign-in that Claude shows once, when it is whole.
pub(super) fn token_of_claude(screen: &str) -> Option<String> {
    const AFTER: &str = "Store this token securely.";
    static BEFORE: LazyLock<Regex> =
        LazyLock::new(|| pattern(r"(?m)^\s*Your OAuth token \(valid for [^():\n]{1,40}\):\s*$"));
    static WHOLE: LazyLock<Regex> = LazyLock::new(|| pattern(r"^sk-ant-oat01-[A-Za-z0-9_-]{20,}$"));
    let text = plain(screen);
    // It can draw all of it again.
    let last = BEFORE.find_iter(&text).last()?.end();
    let (between, _) = text[last..].split_once(AFTER)?;
    // A long one is cut into lines, which have nothing else in them.
    let lines = between.lines().map(str::trim);
    let token: String = lines.collect();
    WHOLE.is_match(&token).then_some(token)
}

/// Whether Claude says that the provider refused it.
pub(super) fn is_refused_by_claude(screen: &str) -> bool {
    static REFUSED: LazyLock<Regex> = LazyLock::new(|| pattern(r"OAuth\s+error\s*:"));
    REFUSED.is_match(&plain(screen))
}

/// Where to sign in to ChatGPT, and the code to enter there.
pub(super) fn of_codex(screen: &str) -> Option<(String, String)> {
    let text = plain(screen);
    let (at, address) = words(&text).find_map(|(at, word)| {
        let found = address(word, "auth.openai.com", "/codex/device")?;
        found.query().is_none().then(|| (at, found.to_string()))
    })?;
    let rest = &text[at..];
    let code = code_after(rest, "one-time code", &[4, 5])?;
    Some((address, code))
}

/// Where to sign in to Grok, and the code that it should show there.
pub(super) fn of_grok(screen: &str) -> Option<(String, Option<String>)> {
    let text = plain(screen);
    words(&text).find_map(|(at, word)| {
        if let Some(found) = address(word, "accounts.x.ai", "/oauth2/device") {
            let code = code_after(&text[at..], "Confirm this code in your browser", &[4])?;
            let pairs: Vec<_> = found.query_pairs().collect();
            let is_same =
                matches!(&pairs[..], [(name, value)] if name == "user_code" && *value == code);
            return is_same.then(|| (found.to_string(), Some(code)));
        }
        let found = address(word, "cursor.com", "/api/auth/login")
            .filter(leads_back)
            .or_else(|| address(word, "cursor.com", "/loginDeepControl").filter(is_challenge))?;
        Some((found.to_string(), None))
    })
}

/// The words that somebody could mean as an address, each with where it is. The
/// last one can still be growing.
fn words(text: &str) -> impl Iterator<Item = (usize, &str)> {
    static WORD: LazyLock<Regex> = LazyLock::new(|| pattern(r"(https://\S+)\s"));
    WORD.captures_iter(text).filter_map(|found| {
        let word = found.get(1)?;
        let text = word
            .as_str()
            .trim_end_matches([')', ']', '.', ',', ';', ':', '!']);
        Some((word.end(), text))
    })
}

/// The code in the first line with something in it after the line with these
/// words. That line has to be whole.
fn code_after(text: &str, words: &str, ends: &[usize]) -> Option<String> {
    let start = text
        .to_ascii_lowercase()
        .find(&words.to_ascii_lowercase())?;
    let (_, below) = text[start..].split_once('\n')?;
    let (below, _) = below.rsplit_once('\n')?;
    let mut lines = below.lines().take(LINES_TO_CODE).map(str::trim);
    let code = lines.find(|line| !line.is_empty())?;
    let (first, last) = code.split_once('-')?;
    let is_code = |part: &str| part.bytes().all(|byte| byte.is_ascii_alphanumeric());
    let fits = first.len() == 4 && ends.contains(&last.len());
    (fits && is_code(first) && is_code(last)).then(|| code.to_owned())
}

/// Whether the address of the sign-in goes on to the page of the program, and
/// nowhere else.
fn leads_back(address: &Url) -> bool {
    let mut on = address
        .query_pairs()
        .filter(|(name, _)| name == "redirect_uri");
    let (Some((_, on)), None) = (on.next(), on.next()) else {
        return false;
    };
    if !on.starts_with("/loginDeepControl?") {
        return false;
    }
    let base = Url::parse("https://cursor.com").ok();
    base.and_then(|base| base.join(&on).ok())
        .filter(|on| on.host_str() == Some("cursor.com") && on.path() == "/loginDeepControl")
        .is_some_and(|on| is_challenge(&on))
}

fn is_challenge(address: &Url) -> bool {
    let only = |name: &str| {
        let mut all = address.query_pairs().filter(|(key, _)| key == name);
        let first = all.next()?.1.into_owned();
        all.next().is_none().then_some(first)
    };
    let is_fine = |text: &String| {
        let is_sign = |byte: u8| byte.is_ascii_alphanumeric() || b"-_".contains(&byte);
        (16..=128).contains(&text.len()) && text.bytes().all(is_sign)
    };
    only("challenge").is_some_and(|challenge| is_fine(&challenge))
        && only("uuid").is_some_and(|id| uuid::Uuid::try_parse(&id).is_ok())
}

/// How far down in its menu Grok has the sign-in to a plan.
pub(super) fn menu_of_grok(screen: &str) -> Option<usize> {
    let text = plain(screen);
    let (_, menu) = text.rsplit_once(MENU)?;
    // It is whole once it says how to choose.
    let (choices, _) = menu.split_once("Select")?;
    let choices = choices
        .lines()
        .map(|line| line.trim_start_matches(|sign: char| !sign.is_ascii_alphanumeric()))
        .map(str::trim_end)
        .filter(|line| !line.is_empty());
    let mut choices = choices.enumerate();
    choices.find_map(|(at, choice)| (choice == WITH_GROK).then_some(at))
}

#[cfg(test)]
mod tests {
    use super::*;

    const AT_CLAUDE: &str = "https://claude.ai/oauth/authorize?IfWQkKffFHHJ1ZeqoSjp0FqXPWlkxav6";

    #[test]
    fn claude_is_signed_in_to_at_its_own_address() {
        // As version 2.1.358 draws it.
        let link =
            format!("\x1b]8;id=6;{AT_CLAUDE}\x07\x1b[38;5;248m{AT_CLAUDE}\x1b[39m\x1b]8;;\x07");
        let before = "Browser didn't open?\x1b[23GUse the URL\x1b[35Gbelow\x1b[41Gto\x1b[44Gsign\
                      \x1b[49Gin\x1b[52G\x1b[38;5;248m(c to copy)\x1b[39m\r\r\n\r\r\n";
        let asks =
            "\r\r\n\r\r\n\x1b[2GPaste\x1b[8Gcode\x1b[13Ghere\x1b[18Gif\x1b[21Gprompted\r\r\n";
        let screen = format!("{before}{link}{asks}");
        assert_eq!(of_claude(&screen).as_deref(), Some(AT_CLAUDE));
        // Not before it is all there.
        assert_eq!(of_claude(&format!("{before}{link}")), None);
        // Cut into lines, without a link.
        let (one, two) = AT_CLAUDE.split_at(40);
        let screen = format!("{before}{one}\r\n{two}{asks}");
        assert_eq!(of_claude(&screen).as_deref(), Some(AT_CLAUDE));
        for other in [
            "https://claude.ai.example/oauth/authorize?a=b",
            "https://claude.ai/other?a=b",
            "https://ann@claude.ai/oauth/authorize?a=b",
            "https://claude.ai/oauth/authorize?key=sk-ant-1",
            "http://claude.ai/oauth/authorize?a=b",
        ] {
            assert_eq!(
                of_claude(&format!("{before}{other}{asks}")),
                None,
                "{other}"
            );
        }
    }

    #[test]
    fn the_token_of_claude_is_taken_whole() {
        let token = format!("sk-ant-oat01-{}", "aB3_-".repeat(18));
        let (one, two) = token.split_at(80);
        let before = "Your OAuth token (valid for 1 year):\r\n\r\n";
        let screen = format!("{before}\x1b[33m{one}\r\n{two}\x1b[39m\r\n\r\n");
        assert_eq!(token_of_claude(&screen), None);
        let whole =
            format!("{screen}Store this token securely. You won't be able to see it again.");
        assert_eq!(token_of_claude(&whole).as_deref(), Some(token.as_str()));
        let twice = format!("{whole}\r\n{whole}");
        assert_eq!(token_of_claude(&twice).as_deref(), Some(token.as_str()));
        for between in [
            "something else".to_owned(),
            format!("{token} keep this secret"),
            format!("{one}\r\na note\r\n{two}"),
        ] {
            let other = format!("{before}{between}\r\nStore this token securely.");
            assert_eq!(token_of_claude(&other), None, "{between}");
        }
        // It can go back to the start of the line instead of to the next one.
        for between in [token.clone(), format!("{one}\r{two}")] {
            let screen = format!(
                "Your OAuth token (valid for 1 year):\r{between}\rStore this token securely. You \
                 won't be able to see it again."
            );
            assert_eq!(token_of_claude(&screen).as_deref(), Some(token.as_str()));
        }
        assert!(is_refused_by_claude(
            "\x1b[31mOAuth\x1b[8Gerror: Invalid code\r\n"
        ));
        assert!(!is_refused_by_claude("Your OAuth token"));
    }

    #[test]
    fn chatgpt_is_signed_in_to_with_a_code() {
        // As version 0.180.0 writes it.
        let screen = "1. Open this link in your browser and sign in to your account\r\n   \
                      \x1b[94mhttps://auth.openai.com/codex/device\x1b[0m\r\n\r\n2. Enter this \
                      one-time code \x1b[90m(expires in 15 minutes)\x1b[0m\r\n   \
                      \x1b[94mM4CA-O6YJL\x1b[0m";
        let told = ("https://auth.openai.com/codex/device", "M4CA-O6YJL");
        let told = (told.0.to_owned(), told.1.to_owned());
        // The code could still be growing.
        assert_eq!(of_codex(screen), None);
        assert_eq!(of_codex(&format!("{screen}\r\n\r\n")), Some(told));
        let other = screen.replace("auth.openai.com", "auth.openai.com.example");
        assert_eq!(of_codex(&format!("{other}\r\n\r\n")), None);
    }

    #[test]
    fn grok_is_signed_in_to_where_it_says() {
        // As the version of December 2026 draws it.
        let menu = "\x1b[?25l\x1b[1G\x1b[J\x1b[38;5;8mChoose a sign-in method\x1b[39m\r\n▶ \
                    \x1b[1mSign in with Grok Build\x1b[0m\r\n  Sign in with Grok\r\n\r\n";
        assert_eq!(menu_of_grok(menu), None);
        let whole = format!("{menu}\x1b[38;5;8mSelect ↑/↓ | Continue Enter\x1b[39m\r\n");
        assert_eq!(menu_of_grok(&whole), Some(1));
        let on = "%2FloginDeepControl%3Fchallenge%3DEQI5EiLUWznBqM2ymj0M12stuJb%26uuid%3D\
                  096b46be-1111-4222-84a8-7a0b4c6b2ba8%26mode%3Dlogin";
        let at = |on: &str| {
            let address =
                format!("https://cursor.com/api/auth/login?redirect_uri={on}&force_login=true");
            of_grok(&format!("Open this URL:\r\n\r\n  {address}\r\n"))
        };
        let (address, code) = at(on).unwrap();
        assert!(address.starts_with("https://cursor.com/api/auth/login?") && code.is_none());
        assert_eq!(
            at("https%3A%2F%2Fexample.test%2FloginDeepControl%3Fa"),
            None
        );
        assert_eq!(at("%2FloginDeepControl%3Fchallenge%3Dshort"), None);
        // As older ones did.
        let old = "https://accounts.x.ai/oauth2/device?user_code=AB12-CD34\r\n\r\nConfirm this code \
                   in your browser:\r\n\r\n  AB12-CD34\r\n\r\n";
        assert_eq!(of_grok(old).unwrap().1.as_deref(), Some("AB12-CD34"));
        assert_eq!(of_grok(&old.replace("  AB12", "  XX12")), None);
    }
}
