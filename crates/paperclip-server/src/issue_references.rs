//! Pure issue-reference extraction (Phase 9 contract 5.2),
//! porting upstream `packages/shared/src/issue-references.ts`:
//! markdown code (fences and spans) is scrubbed to spaces, then
//! tokens are scanned for issue identifiers directly or inside
//! URLs/paths (`/issues/{identifier}`). Matches are deduped by
//! identifier preserving first-seen order.
//!
//! Wiring: declared from `routes_mcp4` via `#[path]` until INT
//! registers the crate-root module (contract 2.1).

use std::collections::{HashMap, HashSet};

use uuid::Uuid;

#[cfg(test)]
thread_local! {
    static INLINE_SCAN_STEPS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// One extracted reference: normalized identifier plus the
/// cleaned token text it came from (upstream
/// `IssueReferenceMatch` without offsets).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReferenceMatch {
    pub identifier: String,
    pub matched_text: String,
}

fn preserve_newlines_as_whitespace(value: &[char]) -> String {
    value
        .iter()
        .map(|char| if *char == '\n' { '\n' } else { ' ' })
        .collect()
}

/// Replace fenced blocks and inline code spans with spaces
/// (upstream `stripMarkdownCode`), preserving newlines so line
/// structure survives for fence detection.
pub(crate) fn strip_markdown_code(markdown: &str) -> String {
    let chars: Vec<char> = markdown.chars().collect();
    let inline_closers = inline_closers(&chars);
    let mut output: Vec<char> = Vec::with_capacity(chars.len());
    let mut index = 0usize;
    while index < chars.len() {
        let at_line_start = index == 0 || chars[index - 1] == '\n';
        // Fenced block opener at line start: ``` or ~~~ run.
        if at_line_start && (chars[index] == '`' || chars[index] == '~') {
            let marker = chars[index];
            let mut run = 0;
            while index + run < chars.len() && chars[index + run] == marker {
                run += 1;
            }
            if run >= 3 {
                let fence: String = std::iter::repeat_n(marker, run).collect();
                let block_start = index;
                index += run;
                while index < chars.len() && chars[index] != '\n' {
                    index += 1;
                }
                if index < chars.len() {
                    index += 1;
                }
                while index < chars.len() {
                    let line_start = index == 0 || chars[index - 1] == '\n';
                    if line_start && string_starts_with(&chars, index, &fence) {
                        index += run;
                        while index < chars.len() && chars[index] != '\n' {
                            index += 1;
                        }
                        if index < chars.len() {
                            index += 1;
                        }
                        break;
                    }
                    index += 1;
                }
                output.extend(preserve_newlines_as_whitespace(&chars[block_start..index]).chars());
                continue;
            }
        }
        // Inline code span: a backtick run closed by the same run.
        if chars[index] == '`' {
            let mut tick_count = 1;
            while index + tick_count < chars.len() && chars[index + tick_count] == '`' {
                tick_count += 1;
            }
            let inline_start = index;
            index += tick_count;
            let close_index = inline_closers[inline_start];
            if close_index < chars.len() {
                index = close_index + tick_count;
                output.extend(preserve_newlines_as_whitespace(&chars[inline_start..index]).chars());
            } else {
                output.extend(&chars[inline_start..index]);
            }
            continue;
        }
        output.push(chars[index]);
        index += 1;
    }
    output.iter().collect()
}

/// Compares lazily: a long fence costs nothing on lines that do not start it.
fn string_starts_with(chars: &[char], start: usize, prefix: &str) -> bool {
    let mut rest = chars.iter().skip(start);
    prefix.chars().all(|want| rest.next() == Some(&want))
}

fn starts_with_ignore_ascii_case(chars: &[char], start: usize, prefix: &str) -> bool {
    let mut rest = chars.iter().skip(start);
    prefix
        .chars()
        .all(|want| rest.next().is_some_and(|c| c.eq_ignore_ascii_case(&want)))
}

/// For each suffix of a backtick run, record the first later run
/// long enough to close it. A closer can consume the start of a
/// longer run, leaving a suffix that the main walk sees as an opener.
fn inline_closers(chars: &[char]) -> Vec<usize> {
    let missing = chars.len();
    let mut closers = vec![missing; chars.len()];
    let mut nearest_by_length = Vec::new();
    let mut end = chars.len();
    while end > 0 {
        #[cfg(test)]
        INLINE_SCAN_STEPS.set(INLINE_SCAN_STEPS.get() + 1);
        if chars[end - 1] != '`' {
            end -= 1;
            continue;
        }
        let mut start = end - 1;
        while start > 0 && chars[start - 1] == '`' {
            start -= 1;
        }
        let run_length = end - start;
        if nearest_by_length.len() < run_length {
            nearest_by_length.resize(run_length, missing);
        }
        // Each length is visited once per run, once for each backtick.
        for (closer, nearest) in closers[start..end]
            .iter_mut()
            .rev()
            .zip(&mut nearest_by_length)
        {
            #[cfg(test)]
            INLINE_SCAN_STEPS.set(INLINE_SCAN_STEPS.get() + 1);
            *closer = *nearest;
            *nearest = start;
        }
        end = start;
    }
    closers
}

/// Trim trailing punctuation and unbalanced closers (upstream
/// `trimTrailingPunctuation`).
pub(crate) fn trim_trailing_punctuation(token: &str) -> &str {
    let excess = |open: char, close: char| {
        token
            .matches(close)
            .count()
            .saturating_sub(token.matches(open).count())
    };
    // Closers beyond their openers may go; counted once so that a long
    // run of them stays linear.
    let mut parens = excess('(', ')');
    let mut brackets = excess('[', ']');
    let mut trimmed = token;
    while let Some(last) = trimmed.chars().last() {
        match last {
            '.' | ',' | '!' | '?' | ';' | ':' => {}
            ')' if parens > 0 => parens -= 1,
            ']' if brackets > 0 => brackets -= 1,
            _ => break,
        }
        trimmed = &trimmed[..trimmed.len() - last.len_utf8()];
    }
    trimmed
}

/// `^[A-Z][A-Z0-9]*-\d+$` after trim+uppercase (upstream
/// `normalizeIssueIdentifier`).
fn normalize_issue_identifier(value: &str) -> Option<String> {
    let trimmed = value.trim().to_uppercase();
    let mut parts = trimmed.splitn(2, '-');
    let prefix = parts.next()?;
    let number = parts.next()?;
    if parts.next().is_some() || prefix.is_empty() || number.is_empty() {
        return None;
    }
    let mut chars = prefix.chars();
    let first = chars.next()?;
    if !first.is_ascii_alphabetic() {
        return None;
    }
    if !chars.all(|char| char.is_ascii_alphanumeric()) {
        return None;
    }
    if !number.chars().all(|char| char.is_ascii_digit()) {
        return None;
    }
    Some(trimmed)
}

/// Find an `/issues/{identifier}` segment pair in a URL or path
/// token (upstream `parseIssueReferenceHref`, http/https only).
pub(crate) fn parse_issue_reference_href(token: &str) -> Option<String> {
    let raw = token.trim();
    if raw.is_empty() {
        return None;
    }
    let path = if let Some(rest) = raw
        .strip_prefix("http://")
        .or_else(|| raw.strip_prefix("https://"))
        .or_else(|| raw.strip_prefix("HTTP://"))
        .or_else(|| raw.strip_prefix("HTTPS://"))
    {
        // Drop scheme authority up to the first path slash.
        let slash = rest.find('/')?;
        &rest[slash..]
    } else if raw.starts_with('/') {
        raw
    } else {
        return None;
    };
    let path = path.split(['?', '#']).next().unwrap_or(path);
    let segments: Vec<&str> = path
        .split('/')
        .filter(|segment| !segment.trim().is_empty())
        .collect();
    for index in 0..segments.len().saturating_sub(1) {
        if segments[index].trim().eq_ignore_ascii_case("issues")
            && let Some(identifier) = normalize_issue_identifier(segments[index + 1])
        {
            return Some(identifier);
        }
    }
    None
}

fn is_token_break(char: char) -> bool {
    char.is_whitespace() || char == '<' || char == '>' || char == '(' || char == ')'
}

/// Scan one token `[A-Za-z][A-Za-z0-9]*-\d+` starting at `start`
/// (case-insensitive upstream regex). Returns the exclusive end, or on a
/// miss where the letters and digits stop: no later start inside that run
/// can match either, so the caller never rescans it.
fn scan_identifier_token(chars: &[char], start: usize) -> Result<usize, usize> {
    if start >= chars.len() || !chars[start].is_ascii_alphabetic() {
        return Err(start);
    }
    let mut index = start + 1;
    while index < chars.len() && chars[index].is_ascii_alphanumeric() {
        index += 1;
    }
    let run_end = index;
    if index >= chars.len() || chars[index] != '-' {
        return Err(run_end);
    }
    index += 1;
    let digits_start = index;
    while index < chars.len() && chars[index].is_ascii_digit() {
        index += 1;
    }
    if index > digits_start {
        Ok(index)
    } else {
        Err(run_end)
    }
}

/// All reference matches in already-scrubbed text, in scan order
/// (upstream `findIssueReferenceMatches` token grammar:
/// URL | absolute path | identifier).
fn find_issue_reference_matches(text: &str) -> Vec<ReferenceMatch> {
    let chars: Vec<char> = text.chars().collect();
    let mut matches = Vec::new();
    let mut index = 0usize;
    // Identifier scans below this index are known to miss. URLs can still
    // start there (`xhttps://…`), so the walk itself stays per character.
    let mut no_identifier_before = 0usize;
    while index < chars.len() {
        // URL token: http:// or https:// (case-insensitive).
        let is_url = starts_with_ignore_ascii_case(&chars, index, "http://")
            || starts_with_ignore_ascii_case(&chars, index, "https://");
        let token_end = if is_url {
            let mut end = index;
            while end < chars.len() && !is_token_break(chars[end]) {
                end += 1;
            }
            Some(end)
        } else if chars[index] == '/' {
            // Absolute path token with at least one more char.
            let mut end = index + 1;
            while end < chars.len() && !is_token_break(chars[end]) {
                end += 1;
            }
            (end > index + 1).then_some(end)
        } else if index < no_identifier_before {
            None
        } else {
            match scan_identifier_token(&chars, index) {
                Ok(end) => Some(end),
                Err(run_end) => {
                    no_identifier_before = run_end;
                    None
                }
            }
        };
        let Some(end) = token_end else {
            index += 1;
            continue;
        };
        let raw_token: String = chars[index..end].iter().collect();
        let cleaned = trim_trailing_punctuation(&raw_token);
        if !cleaned.is_empty() {
            let identifier =
                normalize_issue_identifier(cleaned).or_else(|| parse_issue_reference_href(cleaned));
            if let Some(identifier) = identifier {
                matches.push(ReferenceMatch {
                    identifier,
                    matched_text: cleaned.to_owned(),
                });
            }
        }
        index = end;
    }
    matches
}

/// Extract deduped reference matches from markdown (code
/// scrubbed first), preserving first-seen order.
pub fn extract_reference_matches(markdown: &str) -> Vec<ReferenceMatch> {
    let scrubbed = strip_markdown_code(markdown);
    let mut seen: HashSet<String> = HashSet::new();
    let mut ordered = Vec::new();
    for reference_match in find_issue_reference_matches(&scrubbed) {
        if seen.insert(reference_match.identifier.clone()) {
            ordered.push(reference_match);
        }
    }
    ordered
}

/// Resolve extracted identifiers against a company's
/// `(issue_id, identifier)` rows: deduped `(issue_id,
/// matched_text)` pairs in first-seen order, self-references
/// excluded (upstream `replaceSourceMentions` resolution).
///
/// Contract 5.2 pins `(&[Uuid])` here, but UUIDs alone cannot
/// resolve identifiers; this widened pair form is the usable
/// signature (recorded deviation for INT/L4).
pub fn extract_reference_targets(
    text: &str,
    company_issues: &[(Uuid, String)],
    source_issue_id: Uuid,
) -> Vec<(Uuid, String)> {
    let by_identifier: HashMap<String, Uuid> = company_issues
        .iter()
        .filter_map(|(id, identifier)| normalize_issue_identifier(identifier).map(|key| (key, *id)))
        .collect();
    let mut seen: HashSet<Uuid> = HashSet::new();
    let mut targets = Vec::new();
    for reference_match in extract_reference_matches(text) {
        let Some(target_id) = by_identifier.get(&reference_match.identifier) else {
            continue;
        };
        if *target_id == source_issue_id || !seen.insert(*target_id) {
            continue;
        }
        targets.push((*target_id, reference_match.matched_text));
    }
    targets
}

#[cfg(test)]
mod tests {
    use super::*;

    fn identifiers(markdown: &str) -> Vec<String> {
        extract_reference_matches(markdown)
            .iter()
            .map(|reference_match| reference_match.identifier.clone())
            .collect()
    }

    #[test]
    fn extracts_plain_identifiers_deduped_in_order() {
        assert_eq!(
            identifiers("See PAP-12 and pap-3, then PAP-12 again."),
            vec!["PAP-12".to_owned(), "PAP-3".to_owned()]
        );
    }

    #[test]
    fn ignores_code_fences_and_spans() {
        let markdown = "Real PAP-1 here.\n```\nPAP-2 in fence\n```\nInline `PAP-3` code.";
        assert_eq!(identifiers(markdown), vec!["PAP-1".to_owned()]);
    }

    #[test]
    fn extracts_from_urls_and_paths() {
        let markdown = "Link https://example.com/issues/PAP-9 and path /issues/PAP-10 done.";
        assert_eq!(
            identifiers(markdown),
            vec!["PAP-9".to_owned(), "PAP-10".to_owned()]
        );
    }

    #[test]
    fn trims_trailing_punctuation() {
        assert_eq!(
            identifiers("(see PAP-4). Next PAP-5,"),
            vec!["PAP-4".to_owned(), "PAP-5".to_owned()]
        );
    }

    #[test]
    fn resolves_targets_excluding_self_and_unknown() {
        let source = Uuid::new_v4();
        let other = Uuid::new_v4();
        let company = vec![(source, "PAP-1".to_owned()), (other, "PAP-2".to_owned())];
        let targets =
            extract_reference_targets("PAP-1 refers to PAP-2 and PAP-99 misses", &company, source);
        assert_eq!(targets, vec![(other, "PAP-2".to_owned())]);
    }

    #[test]
    fn skipped_runs_keep_every_match_the_grammar_allows() {
        assert_eq!(
            identifiers(
                "xhttps://h.test/issues/PAP-1 7PAP-2 ABC-DEF-3 İ HTTP://h.test/issues/pap-4 \
                 [PAP-5]] /issues/PAP-6]. noise- PAP-7"
            ),
            [
                "PAP-1", "PAP-2", "DEF-3", "PAP-4", "PAP-5", "PAP-6", "PAP-7"
            ]
        );
    }

    #[test]
    fn inline_index_matches_naive_markdown_scanner() {
        let parts = [
            "x", " PAP-1 ", "`", "``", "```", "````", "~", "~~~", "\n", "İ",
        ];
        for mut sample in 0..parts.len().pow(5) {
            let mut markdown = String::new();
            for _ in 0..5 {
                markdown.push_str(parts[sample % parts.len()]);
                sample /= parts.len();
            }
            assert_eq!(
                strip_markdown_code(&markdown),
                strip_markdown_code_naively(&markdown),
                "{markdown:?}"
            );
        }
    }

    fn find_substring(chars: &[char], from: usize, needle: &str) -> Option<usize> {
        let needle: Vec<char> = needle.chars().collect();
        chars[from..]
            .windows(needle.len())
            .position(|window| window == needle)
            .map(|position| from + position)
    }

    fn strip_markdown_code_naively(markdown: &str) -> String {
        let chars: Vec<char> = markdown.chars().collect();
        let mut output: Vec<char> = Vec::with_capacity(chars.len());
        let mut index = 0usize;
        while index < chars.len() {
            let at_line_start = index == 0 || chars[index - 1] == '\n';
            // Fenced block opener at line start: ``` or ~~~ run.
            if at_line_start && (chars[index] == '`' || chars[index] == '~') {
                let marker = chars[index];
                let mut run = 0;
                while index + run < chars.len() && chars[index + run] == marker {
                    run += 1;
                }
                if run >= 3 {
                    let fence: String = std::iter::repeat_n(marker, run).collect();
                    let block_start = index;
                    index += run;
                    while index < chars.len() && chars[index] != '\n' {
                        index += 1;
                    }
                    if index < chars.len() {
                        index += 1;
                    }
                    while index < chars.len() {
                        let line_start = index == 0 || chars[index - 1] == '\n';
                        if line_start && string_starts_with(&chars, index, &fence) {
                            index += run;
                            while index < chars.len() && chars[index] != '\n' {
                                index += 1;
                            }
                            if index < chars.len() {
                                index += 1;
                            }
                            break;
                        }
                        index += 1;
                    }
                    output.extend(
                        preserve_newlines_as_whitespace(&chars[block_start..index]).chars(),
                    );
                    continue;
                }
            }
            // Inline code span: a backtick run closed by the same run.
            if chars[index] == '`' {
                let mut tick_count = 1;
                while index + tick_count < chars.len() && chars[index + tick_count] == '`' {
                    tick_count += 1;
                }
                let inline_start = index;
                index += tick_count;
                let fence: String = std::iter::repeat_n('`', tick_count).collect();
                match find_substring(&chars, index, &fence) {
                    Some(close_index) => {
                        index = close_index + tick_count;
                        output.extend(
                            preserve_newlines_as_whitespace(&chars[inline_start..index]).chars(),
                        );
                    }
                    None => {
                        output.extend(&chars[inline_start..inline_start + tick_count]);
                        index = inline_start + tick_count;
                    }
                }
                continue;
            }
            output.push(chars[index]);
            index += 1;
        }
        output.iter().collect()
    }

    #[test]
    fn url_after_unicode_preserves_original_matched_text() {
        let url = "https://example.test/issues/PAP-1";
        assert_eq!(
            extract_reference_matches(&format!("İ {url}")),
            [ReferenceMatch {
                identifier: "PAP-1".to_owned(),
                matched_text: url.to_owned(),
            }]
        );
    }

    fn decreasing_inline_runs(size: usize) -> String {
        let mut text = String::from("x");
        for ticks in (1..size.isqrt()).rev() {
            text.extend(std::iter::repeat_n('`', ticks));
            text.push('x');
        }
        text.extend(std::iter::repeat_n('x', size - text.len()));
        text
    }

    #[test]
    fn unmatched_inline_runs_take_linear_work() {
        let measurements: Vec<_> = [1024, 4096, 16_384]
            .into_iter()
            .map(|size| {
                let text = decreasing_inline_runs(size);
                INLINE_SCAN_STEPS.set(0);
                assert_eq!(strip_markdown_code(&text), text);
                (size, INLINE_SCAN_STEPS.get())
            })
            .collect();
        eprintln!("(input chars, scan steps): {measurements:?}");
        assert!(
            measurements.iter().all(|&(size, steps)| steps <= 2 * size),
            "(input chars, scan steps): {measurements:?}"
        );
    }

    /// Any member can save a document this large, so no shape of it may
    /// cost more than a linear scan (quadratic scans took minutes).
    #[test]
    fn large_hostile_documents_scan_in_linear_time() {
        const CAP: usize = 524_288;
        for (name, document) in [
            ("one word", "x".repeat(CAP)),
            ("closers", format!("/{}", "]".repeat(CAP - 1))),
            ("unmatched inline runs", decreasing_inline_runs(CAP)),
            (
                "open fence over blank lines",
                format!("{}{}", "`".repeat(CAP / 2), "\n".repeat(CAP / 2)),
            ),
        ] {
            let started = std::time::Instant::now();
            assert!(identifiers(&document).is_empty(), "{name}");
            let elapsed = started.elapsed();
            assert!(
                elapsed < std::time::Duration::from_secs(10),
                "{name}: {elapsed:?}"
            );
        }
    }
}
