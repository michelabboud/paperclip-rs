//! Phase 40 DL-D in-memory skill audit delegate (E40-15).
//! Port of the upstream per-file audit loop
//! (`auditInstalledSkillBytes`, `company-skills.ts:2601-2722`)
//! operating directly on inventory bytes: NO temp dir, NO
//! HTTP (recorded divergence: upstream writes `0o600` files
//! then re-reads them via `collectSkillFileBytes`; findings
//! are identical on the in-memory bytes). Structurally
//! absent: `inventory_mismatch`, `origin_unavailable`,
//! `local_modifications` and the disk-walk findings
//! (`symlink`, `path_out_of_tree`) — they are temp-dir
//! round-trip artifacts with no in-memory counterpart.
//! Patterns are hand-rolled std-only case-insensitive ASCII
//! scanning with upstream regex semantics: `\b` is a
//! non-`[A-Za-z0-9_]` neighbor boundary and `[\s\S]{0,160}`
//! is any chars (incl. newline) within 160. No regex crate
//! exists in the workspace and none is added.

use std::collections::HashSet;

use async_trait::async_trait;

use super::skill_scan::{
    AuditFinding, AuditSeverity, InventoryFile, SkillAudit, normalize_portable_path,
    parse_frontmatter, skill_file_bytes,
};

const MAX_CATALOG_FILE_BYTES: usize = 1024 * 1024;

/// In-memory `SkillAudit` (E40-15): `file.kind` is used
/// AS-IS (the scan core already classified it).
pub struct LocalSkillAudit;

#[async_trait]
impl SkillAudit for LocalSkillAudit {
    async fn audit(&self, files: &[InventoryFile], require_entrypoint: bool) -> Vec<AuditFinding> {
        audit_files(files, require_entrypoint)
    }
}

fn push(
    findings: &mut Vec<AuditFinding>,
    code: &str,
    severity: AuditSeverity,
    message: String,
    path: Option<String>,
) {
    findings.push(AuditFinding {
        code: code.to_string(),
        severity,
        message,
        path,
    });
}

fn audit_files(files: &[InventoryFile], require_entrypoint: bool) -> Vec<AuditFinding> {
    let mut findings: Vec<AuditFinding> = Vec::new();
    let paths: HashSet<&str> = files.iter().map(|f| f.path.as_str()).collect();

    if require_entrypoint && !paths.contains("SKILL.md") {
        push(
            &mut findings,
            "missing_skill_md",
            AuditSeverity::Error,
            "Skill inventory does not contain SKILL.md.".to_string(),
            Some("SKILL.md".to_string()),
        );
    }

    if require_entrypoint {
        // JS `Map` semantics: the last duplicate path wins.
        if let Some(skill_md) = files.iter().rev().find(|f| f.path == "SKILL.md") {
            let markdown = String::from_utf8_lossy(&skill_file_bytes(skill_md)).into_owned();
            let name_ok = parse_frontmatter(&markdown)
                .get("name")
                .is_some_and(|v| !v.trim().is_empty());
            if !markdown.starts_with("---\n") || !name_ok {
                push(
                    &mut findings,
                    "invalid_frontmatter",
                    AuditSeverity::Error,
                    "SKILL.md must contain valid frontmatter with a name.".to_string(),
                    Some("SKILL.md".to_string()),
                );
            }
        }
    }

    for file in files {
        let bytes = skill_file_bytes(file);
        if bytes.len() > MAX_CATALOG_FILE_BYTES {
            push(
                &mut findings,
                "oversized_file",
                AuditSeverity::Error,
                format!("Skill file exceeds {MAX_CATALOG_FILE_BYTES} bytes."),
                Some(file.path.clone()),
            );
        }
        let binary = looks_binary(&bytes);
        if file.kind != "asset" && binary {
            push(
                &mut findings,
                "non_text_file",
                AuditSeverity::Error,
                "Non-asset skill files must be UTF-8 text.".to_string(),
                Some(file.path.clone()),
            );
            continue;
        }
        if matches!(file.kind.as_str(), "asset" | "script" | "other") {
            push(
                &mut findings,
                &format!("{}_trust", file.kind),
                AuditSeverity::Warning,
                format!("Skill includes a {} file.", file.kind),
                Some(file.path.clone()),
            );
        }
        // Text assets still get content checks; binary assets do not.
        if file.kind == "asset" && binary {
            continue;
        }
        let text = String::from_utf8_lossy(&bytes).into_owned();
        let chars: Vec<char> = text.chars().collect();
        if remote_fetch_exec(&chars) || (file.kind == "script" && shell_eval(&chars)) {
            push(
                &mut findings,
                "remote_fetch_exec",
                AuditSeverity::Error,
                "Remote-fetch or dynamic execution pattern is not allowed.".to_string(),
                Some(file.path.clone()),
            );
        }
        if secret_exfiltration(&chars) {
            push(
                &mut findings,
                "secret_exfiltration",
                AuditSeverity::Error,
                "Secret exfiltration pattern is not allowed.".to_string(),
                Some(file.path.clone()),
            );
        }
        if network_reference(&chars) {
            push(
                &mut findings,
                "network_reference",
                AuditSeverity::Warning,
                "Skill content references network-capable commands or URLs.".to_string(),
                Some(file.path.clone()),
            );
        }
        if secret_reference(&chars) {
            push(
                &mut findings,
                "secret_reference",
                AuditSeverity::Warning,
                "Skill content references environment variables or secret-like values.".to_string(),
                Some(file.path.clone()),
            );
        }
        if is_markdown_path(&file.path) {
            for link in extract_markdown_links(&text) {
                if has_skipped_link_prefix(&link) {
                    continue;
                }
                let target_part = link.split('#').next().unwrap_or("");
                let joined = posix_join(posix_dirname(&file.path), target_part);
                let target = normalize_portable_path(&joined);
                if !target.is_empty() && !paths.contains(target.as_str()) {
                    push(
                        &mut findings,
                        "broken_internal_link",
                        AuditSeverity::Warning,
                        format!("Markdown link target is missing: {link}"),
                        Some(file.path.clone()),
                    );
                }
            }
        }
    }

    // Byte-order sort by (severity, code, path): the upstream
    // `localeCompare` sort pinned to byte order (E37-10
    // precedent). "error" < "warning" byte-wise.
    findings.sort_by(|a, b| {
        severity_str(a.severity)
            .cmp(severity_str(b.severity))
            .then_with(|| a.code.cmp(&b.code))
            .then_with(|| {
                a.path
                    .as_deref()
                    .unwrap_or("")
                    .cmp(b.path.as_deref().unwrap_or(""))
            })
    });
    findings
}

fn severity_str(s: AuditSeverity) -> &'static str {
    match s {
        AuditSeverity::Error => "error",
        AuditSeverity::Warning => "warning",
    }
}

/// NUL byte or U+FFFD in the lossy decode (upstream
/// `contentLooksBinary`).
fn looks_binary(bytes: &[u8]) -> bool {
    bytes.contains(&0) || String::from_utf8_lossy(bytes).contains('\u{FFFD}')
}

fn is_markdown_path(path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or(path).to_lowercase();
    name == "skill.md" || name.ends_with(".md")
}

fn has_skipped_link_prefix(link: &str) -> bool {
    // Upstream: /^(?:https?:|mailto:|#)/i
    let lower = link.to_ascii_lowercase();
    lower.starts_with("http:")
        || lower.starts_with("https:")
        || lower.starts_with("mailto:")
        || lower.starts_with('#')
}

fn posix_dirname(path: &str) -> &str {
    match path.rfind('/') {
        Some(0) => "/",
        Some(i) => &path[..i],
        None => ".",
    }
}

fn posix_join(dir: &str, part: &str) -> String {
    if dir == "." {
        part.to_string()
    } else if dir == "/" {
        format!("/{part}")
    } else {
        format!("{dir}/{part}")
    }
}

// ---- Hand-rolled upstream regex semantics (std-only) ----

fn is_word_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}

/// JS `\b` at `pos`: word-ness of the two neighbors differs
/// (out-of-range neighbors are non-word).
fn boundary(chars: &[char], pos: usize) -> bool {
    let before = pos > 0 && is_word_char(chars[pos - 1]);
    let after = pos < chars.len() && is_word_char(chars[pos]);
    before != after
}

/// ASCII case-insensitive literal match at `pos` (`word` is
/// ASCII in every pattern, so byte length == char count).
fn eq_ci(chars: &[char], pos: usize, word: &str) -> bool {
    if pos + word.len() > chars.len() {
        return false;
    }
    chars[pos..pos + word.len()]
        .iter()
        .zip(word.bytes())
        .all(|(c, b)| c.eq_ignore_ascii_case(&(b as char)))
}

/// `\bword\b` at `pos`.
fn word_at(chars: &[char], pos: usize, word: &str) -> bool {
    boundary(chars, pos) && eq_ci(chars, pos, word) && boundary(chars, pos + word.len())
}

/// Earliest `\bword\b` occurrence at or after `from`.
fn find_any_word<'a>(chars: &[char], words: &[&'a str], from: usize) -> Option<(usize, &'a str)> {
    for pos in from..chars.len() {
        for word in words {
            if word_at(chars, pos, word) {
                return Some((pos, word));
            }
        }
    }
    None
}

/// `word` at/after `from` with its start at or before `to`.
fn find_any_word_range<'a>(
    chars: &[char],
    words: &[&'a str],
    from: usize,
    to: usize,
) -> Option<(usize, &'a str)> {
    let mut pos = from;
    while pos <= to && pos < chars.len() {
        for word in words {
            if word_at(chars, pos, word) {
                return Some((pos, word));
            }
        }
        pos += 1;
    }
    None
}

fn contains_ci(chars: &[char], needle: &str) -> bool {
    chars.windows(needle.len()).any(|w| {
        w.iter()
            .zip(needle.bytes())
            .all(|(c, b)| c.eq_ignore_ascii_case(&(b as char)))
    })
}

fn skip_while(chars: &[char], mut pos: usize, pred: impl Fn(char) -> bool) -> usize {
    while pos < chars.len() && pred(chars[pos]) {
        pos += 1;
    }
    pos
}

/// Upstream `remoteExecPattern`:
/// `\b(?:curl|wget)\b[\s\S]{0,160}\|\s*(?:sh|bash)`
/// | `\b(?:bash|sh)\s+-c\b` | `\beval(?:\s*\(|[ \t]+["'$`])`
/// | `\bpython\s+-c\b` | `\bnode\s+-e\b` (case-insensitive).
fn remote_fetch_exec(chars: &[char]) -> bool {
    let mut from = 0;
    while let Some((pos, word)) = find_any_word(chars, &["curl", "wget"], from) {
        let end = pos + word.len();
        // `[\s\S]{0,160}` then `|`: pipe position within 160
        // chars of the word end, and inside the text.
        let hi = (end + 160).min(chars.len().saturating_sub(1));
        for p in end..=hi {
            if chars[p] == '|' {
                let q = skip_while(chars, p + 1, |c| c.is_whitespace());
                if eq_ci(chars, q, "sh") || eq_ci(chars, q, "bash") {
                    return true;
                }
            }
        }
        from = pos + 1;
    }
    if word_then_dash_flag(chars, &["bash", "sh"], "-c")
        || word_then_dash_flag(chars, &["python"], "-c")
        || word_then_dash_flag(chars, &["node"], "-e")
    {
        return true;
    }
    // \beval(?:\s*\(|[ \t]+["'$`])
    let mut from = 0;
    while let Some((pos, _)) = find_any_word(chars, &["eval"], from) {
        // `\beval` needs only the leading boundary upstream;
        // every valid continuation char (whitespace, quote,
        // `$`, backtick, `(`) is non-word, so the trailing
        // boundary `find_any_word` also checked is implied.
        let q = pos + 4;
        let after_spaces = skip_while(chars, q, |c| c.is_whitespace());
        if chars.get(after_spaces) == Some(&'(') {
            return true;
        }
        let after_tabs = skip_while(chars, q, |c| c == ' ' || c == '\t');
        if after_tabs > q
            && matches!(
                chars.get(after_tabs),
                Some('"') | Some('\'') | Some('$') | Some('`')
            )
        {
            return true;
        }
        from = pos + 1;
    }
    false
}

/// Upstream `shellEvalPattern` (script-kind files only):
/// `(?:^|[;&|(){}!\n]|\b(?:if|then|else|elif|while|until|do|time)\b)`
/// `[ \t]*(?:(?:command|builtin)[ \t]+)*["']?eval["']?(?:\s|;|$)`.
fn shell_eval(chars: &[char]) -> bool {
    // Positions where the prefix alternative can end.
    let mut ends: Vec<usize> = vec![0];
    for (i, c) in chars.iter().enumerate() {
        if matches!(c, ';' | '&' | '|' | '(' | ')' | '{' | '}' | '!' | '\n') {
            ends.push(i + 1);
        }
    }
    for kw in ["if", "then", "else", "elif", "while", "until", "do", "time"] {
        let mut from = 0;
        while let Some((pos, _)) = find_any_word(chars, &[kw], from) {
            ends.push(pos + kw.len());
            from = pos + 1;
        }
    }
    for q0 in ends {
        // `[ \t]*` then zero+ `(command|builtin)[ \t]+` reps:
        // collect every reachable position (rep counts 0..n).
        let mut reachable: Vec<usize> = vec![skip_while(chars, q0, |c| c == ' ' || c == '\t')];
        let mut frontier = reachable.clone();
        loop {
            let mut added = false;
            for &p in &frontier {
                for w in ["command", "builtin"] {
                    if eq_ci(chars, p, w) {
                        let r = p + w.len();
                        if r < chars.len() && (chars[r] == ' ' || chars[r] == '\t') {
                            let e = skip_while(chars, r, |c| c == ' ' || c == '\t');
                            if !reachable.contains(&e) {
                                reachable.push(e);
                                added = true;
                            }
                        }
                    }
                }
            }
            if !added {
                break;
            }
            frontier = reachable.clone();
        }
        for p in reachable {
            let mut r = p;
            if matches!(chars.get(r), Some('"') | Some('\'')) {
                r += 1;
            }
            if eq_ci(chars, r, "eval") {
                let mut e = r + 4;
                if matches!(chars.get(e), Some('"') | Some('\'')) {
                    e += 1;
                }
                if e >= chars.len() || chars[e].is_whitespace() || chars[e] == ';' {
                    return true;
                }
            }
        }
    }
    false
}

/// Upstream `secretExfilPattern`:
/// `\b(?:cat|printenv|env|grep)\b[\s\S]{0,160}(?:<secret literal>)`
/// `[\s\S]{0,160}\b(?:curl|wget|nc|netcat|scp)\b`.
fn secret_exfiltration(chars: &[char]) -> bool {
    const SECRET_LITERALS: &[&str] = &[
        ".aws/credentials",
        ".ssh/",
        ".npmrc",
        "id_rsa",
        "OPENAI_API_KEY",
        "ANTHROPIC_API_KEY",
        "API_KEY",
        "TOKEN",
        "SECRET",
    ];
    let mut from = 0;
    while let Some((pos, word)) = find_any_word(chars, &["cat", "printenv", "env", "grep"], from) {
        let end = pos + word.len();
        let limit = (end + 160).min(chars.len());
        for p in end..=limit {
            for lit in SECRET_LITERALS {
                if eq_ci(chars, p, lit) {
                    let send = p + lit.len();
                    let to = (send + 160).min(chars.len());
                    if find_any_word_range(
                        chars,
                        &["curl", "wget", "nc", "netcat", "scp"],
                        send,
                        to,
                    )
                    .is_some()
                    {
                        return true;
                    }
                }
            }
        }
        from = pos + 1;
    }
    false
}

/// Upstream `networkPattern`:
/// `\b(?:curl|wget|fetch|httpie|nc|netcat|scp|ssh)\b|https?://`.
fn network_reference(chars: &[char]) -> bool {
    find_any_word(
        chars,
        &[
            "curl", "wget", "fetch", "httpie", "nc", "netcat", "scp", "ssh",
        ],
        0,
    )
    .is_some()
        || contains_ci(chars, "http://")
        || contains_ci(chars, "https://")
}

/// Upstream `secretReferencePattern`:
/// `\b(?:process\.env|printenv|\$[A-Z][A-Z0-9_]{2,}|API_KEY|TOKEN|SECRET|PASSWORD|\.env)\b`.
fn secret_reference(chars: &[char]) -> bool {
    const LITERALS: &[&str] = &[
        "process.env",
        "printenv",
        "API_KEY",
        "TOKEN",
        "SECRET",
        "PASSWORD",
        ".env",
    ];
    for pos in 0..chars.len() {
        if !boundary(chars, pos) {
            continue;
        }
        for lit in LITERALS {
            if eq_ci(chars, pos, lit) && boundary(chars, pos + lit.len()) {
                return true;
            }
        }
        // \$[A-Z][A-Z0-9_]{2,} (case-insensitive): `$`, a
        // letter, then 2+ word chars; the trailing boundary
        // is automatic at the maximal word-char run end.
        if chars[pos] == '$' && pos + 1 < chars.len() && chars[pos + 1].is_ascii_alphabetic() {
            let mut count = 0usize;
            let mut r = pos + 2;
            while r < chars.len() && is_word_char(chars[r]) {
                count += 1;
                r += 1;
            }
            if count >= 2 {
                return true;
            }
        }
    }
    false
}

/// Upstream `extractMarkdownLinks`: `/\[[^\]]+\]\(([^)]+)\)/g`,
/// each capture trimmed, empties dropped.
fn extract_markdown_links(text: &str) -> Vec<String> {
    let chars: Vec<char> = text.chars().collect();
    let mut links = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '[' {
            let mut j = i + 1;
            while j < chars.len() && chars[j] != ']' {
                j += 1;
            }
            if j < chars.len() && j > i + 1 && chars.get(j + 1) == Some(&'(') {
                let mut k = j + 2;
                while k < chars.len() && chars[k] != ')' {
                    k += 1;
                }
                if k < chars.len() && k > j + 2 {
                    let raw: String = chars[j + 2..k].iter().collect();
                    let link = raw.trim().to_string();
                    if !link.is_empty() {
                        links.push(link);
                    }
                    i = k + 1;
                    continue;
                }
            }
        }
        i += 1;
    }
    links
}

/// `\bword\s+flag\b` for any of `words` (flag like `-c`).
fn word_then_dash_flag(chars: &[char], words: &[&str], flag: &str) -> bool {
    let mut from = 0;
    while let Some((pos, word)) = find_any_word(chars, words, from) {
        let after = pos + word.len();
        if after < chars.len() && chars[after].is_whitespace() {
            let q = skip_while(chars, after, |c| c.is_whitespace());
            if eq_ci(chars, q, flag) && boundary(chars, q + flag.len()) {
                return true;
            }
        }
        from = pos + 1;
    }
    false
}
