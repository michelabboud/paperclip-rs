//! Pure document anchor engine (Phase 9 contract 5.1), porting
//! upstream `packages/shared/src/document-anchors.ts` semantics:
//! a markdown-to-text projection (block syntax stripped, inline
//! markup flattened, fenced code kept as text), exact anchor
//! verification against quote+position, and remap of a previous
//! anchor onto new body text (exact / duplicate / fuzzy /
//! ambiguous / missing). Anchor states use the upstream tokens
//! `active` / `stale` / `orphaned`.
//!
//! Positions are CHARACTER offsets in this port; upstream uses
//! JavaScript UTF-16 code-unit indices. They coincide for BMP
//! text and differ only inside astral-plane characters.
//!
//! Wiring: declared from `routes_mcp4` via `#[path]` until INT
//! registers the crate-root module (contract 2.1).

use serde_json::{Value, json};

use crate::error::ApiError;

const DEFAULT_CONTEXT_LENGTH: usize = 48;

/// Markdown projected to plain text with a source map: `text` is
/// the normalized character stream and `positions[i]` is the
/// `(source_start, source_end)` character range in the markdown
/// that produced `text[i]`.
struct Projection {
    text: Vec<char>,
    positions: Vec<(usize, usize)>,
}

struct ProjectionBuilder {
    text: Vec<char>,
    positions: Vec<(usize, usize)>,
    pending_space: Option<(usize, usize)>,
}

impl ProjectionBuilder {
    fn new() -> Self {
        Self {
            text: Vec::new(),
            positions: Vec::new(),
            pending_space: None,
        }
    }

    fn add_text(&mut self, text: &[char], start: usize) {
        for (index, char) in text.iter().enumerate() {
            self.add_char(*char, start + index, start + index + 1);
        }
    }

    fn add_separator(&mut self, offset: usize) {
        self.add_char(' ', offset, offset + 1);
    }

    fn add_char(&mut self, char: char, source_start: usize, source_end: usize) {
        if char.is_whitespace() {
            if !self.text.is_empty() && self.pending_space.is_none() {
                self.pending_space = Some((source_start, source_end));
            }
            return;
        }
        if let Some(pending) = self.pending_space.take()
            && !self.text.is_empty()
        {
            self.text.push(' ');
            self.positions.push(pending);
        }
        self.text.push(char);
        self.positions.push((source_start, source_end));
    }

    fn finish(self) -> Projection {
        Projection {
            text: self.text,
            positions: self.positions,
        }
    }
}

fn chars_of(text: &str) -> Vec<char> {
    text.chars().collect()
}

fn string_of(chars: &[char]) -> String {
    chars.iter().collect()
}

/// Collapse every whitespace run to one space and trim (upstream
/// `normalizeAnchorText`).
fn normalize_anchor_text(value: &[char]) -> String {
    let normalized: String = string_of(value)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    normalized
}

/// Fence line: optional leading whitespace then a run of at
/// least three backticks or tildes (upstream `/^\s*(```+|~~~+)/`).
/// Returns the run length when the line opens or closes a fence.
fn fence_run(line: &[char]) -> Option<usize> {
    let mut index = 0;
    while index < line.len() && line[index].is_whitespace() {
        index += 1;
    }
    if index >= line.len() || (line[index] != '`' && line[index] != '~') {
        return None;
    }
    let marker = line[index];
    let mut run = 0;
    while index + run < line.len() && line[index + run] == marker {
        run += 1;
    }
    (run >= 3).then_some(run)
}

/// Strip one leading block marker (upstream `stripBlockSyntax`):
/// up to 3 indent chars, then a heading (`#{1,6}` + whitespace),
/// a list marker (`-`/`+`/`*` or `1.`/`1)`) followed by
/// whitespace, or `>` plus at most one whitespace. Returns the
/// remaining text slice and its source offset delta.
fn strip_block_syntax(line: &[char]) -> (&[char], usize) {
    let mut index = 0;
    while index < line.len() && index < 3 && (line[index] == ' ' || line[index] == '\t') {
        index += 1;
    }
    if index >= line.len() {
        return (line, 0);
    }
    // Heading: 1..=6 `#` then whitespace run.
    if line[index] == '#' {
        let mut run = 0;
        while index + run < line.len() && line[index + run] == '#' {
            run += 1;
        }
        if (1..=6).contains(&run) {
            let after = index + run;
            if after < line.len() && line[after].is_whitespace() {
                let mut end = after;
                while end < line.len() && line[end].is_whitespace() {
                    end += 1;
                }
                return (&line[end..], end);
            }
        }
        return (line, 0);
    }
    // Blockquote: `>` plus at most one whitespace.
    if line[index] == '>' {
        let mut end = index + 1;
        if end < line.len() && line[end].is_whitespace() {
            end += 1;
        }
        return (&line[end..], end);
    }
    // List marker: one of `-+*`, or digits then `.` or `)`,
    // followed by a whitespace run.
    let marker_end = if matches!(line[index], '-' | '+' | '*') {
        index + 1
    } else if line[index].is_ascii_digit() {
        let mut end = index;
        while end < line.len() && line[end].is_ascii_digit() {
            end += 1;
        }
        if end < line.len() && (line[end] == '.' || line[end] == ')') {
            end + 1
        } else {
            return (line, 0);
        }
    } else {
        return (line, 0);
    };
    if marker_end < line.len() && line[marker_end].is_whitespace() {
        let mut end = marker_end;
        while end < line.len() && line[end].is_whitespace() {
            end += 1;
        }
        (&line[end..], end)
    } else {
        (line, 0)
    }
}

/// Inline flattening (upstream `addInlineMarkdownText`): images
/// contribute their alt text, links their label, code spans
/// their inner text; `|` and tab become separators; `*`, `_`,
/// `~` and a backslash before another character are dropped.
fn add_inline_markdown_text(builder: &mut ProjectionBuilder, text: &[char], source_offset: usize) {
    let mut index = 0;
    while index < text.len() {
        let char = text[index];
        let absolute = source_offset + index;
        // Image: ![alt](dest)
        if char == '!'
            && text.get(index + 1) == Some(&'[')
            && let Some(close) = find_char(text, index + 2, ']')
            && text.get(close + 1) == Some(&'(')
            && let Some(end) = find_char(text, close + 2, ')')
        {
            builder.add_text(&text[index + 2..close], absolute + 2);
            index = end + 1;
            continue;
        }
        // Link: [label](dest)
        if char == '['
            && let Some(close) = find_char(text, index + 1, ']')
            && close > index + 1
            && text.get(close + 1) == Some(&'(')
            && let Some(end) = find_char(text, close + 2, ')')
        {
            builder.add_text(&text[index + 1..close], absolute + 1);
            index = end + 1;
            continue;
        }
        // Code span: `inner` (single backtick, upstream parity).
        if char == '`'
            && let Some(closing) = find_char(text, index + 1, '`')
            && closing > index + 1
        {
            builder.add_text(&text[index + 1..closing], absolute + 1);
            index = closing + 1;
            continue;
        }
        if char == '|' || char == '\t' {
            builder.add_separator(absolute);
            index += 1;
            continue;
        }
        if matches!(char, '*' | '_' | '~') || (char == '\\' && index + 1 < text.len()) {
            index += 1;
            continue;
        }
        builder.add_char(char, absolute, absolute + 1);
        index += 1;
    }
}

fn find_char(text: &[char], from: usize, needle: char) -> Option<usize> {
    (from..text.len()).find(|&index| text[index] == needle)
}

/// Project markdown to plain text (upstream
/// `projectMarkdownToText`).
fn project_markdown(markdown: &str) -> Projection {
    let mut builder = ProjectionBuilder::new();
    let mut offset = 0usize;
    let mut in_fence = false;
    for raw_line in markdown.split_inclusive('\n') {
        if raw_line.is_empty() {
            continue;
        }
        let has_newline = raw_line.ends_with('\n');
        let line_text = if has_newline {
            &raw_line[..raw_line.len() - 1]
        } else {
            raw_line
        };
        let line = chars_of(line_text);
        let raw_len = raw_line.chars().count();
        if fence_run(&line).is_some() {
            in_fence = !in_fence;
            offset += raw_len;
            builder.add_separator(offset - usize::from(has_newline));
            continue;
        }
        if in_fence {
            builder.add_text(&line, offset);
            builder.add_separator(offset + line.len());
            offset += raw_len;
            continue;
        }
        let (text, delta) = strip_block_syntax(&line);
        add_inline_markdown_text(&mut builder, text, offset + delta);
        builder.add_separator(offset + line.len());
        offset += raw_len;
    }
    builder.finish()
}

/// Resolved projection range (upstream `resolveProjectionRange`):
/// `(text, markdown_start, markdown_end)` character offsets.
fn resolve_range(
    projection: &Projection,
    normalized_start: usize,
    normalized_end: usize,
) -> Option<(String, usize, usize)> {
    if normalized_start >= normalized_end
        || normalized_end > projection.text.len()
        || normalized_start >= projection.positions.len()
        || normalized_end > projection.positions.len()
    {
        return None;
    }
    let markdown_start = projection.positions[normalized_start].0;
    let markdown_end = projection.positions[normalized_end - 1].1;
    Some((
        string_of(&projection.text[normalized_start..normalized_end]),
        markdown_start,
        markdown_end,
    ))
}

/// Anchor snapshot Value (upstream
/// `DocumentAnnotationAnchorSnapshot` shape).
fn build_snapshot(
    projection: &Projection,
    normalized_start: usize,
    normalized_end: usize,
    context_length: usize,
) -> Value {
    match resolve_range(projection, normalized_start, normalized_end) {
        None => json!({
            "selectedText": "",
            "prefixText": "",
            "suffixText": "",
            "normalizedStart": normalized_start,
            "normalizedEnd": normalized_end,
            "markdownStart": 0,
            "markdownEnd": 0,
        }),
        Some((text, markdown_start, markdown_end)) => {
            let prefix_start = normalized_start.saturating_sub(context_length);
            let suffix_end = (normalized_end + context_length).min(projection.text.len());
            json!({
                "selectedText": text,
                "prefixText": string_of(&projection.text[prefix_start..normalized_start]),
                "suffixText": string_of(&projection.text[normalized_end..suffix_end]),
                "normalizedStart": normalized_start,
                "normalizedEnd": normalized_end,
                "markdownStart": markdown_start,
                "markdownEnd": markdown_end,
            })
        }
    }
}

struct Selector {
    exact: String,
    prefix: String,
    suffix: String,
    normalized_start: usize,
    normalized_end: usize,
    markdown_start: usize,
    markdown_end: usize,
}

fn position_field(value: &Value, field: &str) -> Option<usize> {
    let number = value.get(field)?.as_i64()?;
    usize::try_from(number).ok()
}

/// Parse an upstream anchor selector Value
/// (`{quote:{exact,prefix,suffix}, position:{...}}`). Missing
/// prefix/suffix default to empty (upstream zod `.default("")`).
fn parse_selector(value: &Value) -> Option<Selector> {
    let quote = value.get("quote")?;
    let position = value.get("position")?;
    Some(Selector {
        exact: quote.get("exact")?.as_str()?.to_owned(),
        prefix: quote
            .get("prefix")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned(),
        suffix: quote
            .get("suffix")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned(),
        normalized_start: position_field(position, "normalizedStart")?,
        normalized_end: position_field(position, "normalizedEnd")?,
        markdown_start: position_field(position, "markdownStart")?,
        markdown_end: position_field(position, "markdownEnd")?,
    })
}

/// Anchor snapshot fields used by remap; accepts either the
/// snapshot shape or a selector shape (thread rows may carry
/// either depending on the store projection).
struct PreviousAnchor {
    selected_text: String,
    prefix_text: String,
    suffix_text: String,
    normalized_start: usize,
}

fn parse_previous_anchor(value: &Value) -> PreviousAnchor {
    if value.get("selectedText").is_some() {
        return PreviousAnchor {
            selected_text: value
                .get("selectedText")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned(),
            prefix_text: value
                .get("prefixText")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned(),
            suffix_text: value
                .get("suffixText")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned(),
            normalized_start: position_field(value, "normalizedStart").unwrap_or(0),
        };
    }
    match parse_selector(value) {
        Some(selector) => PreviousAnchor {
            selected_text: selector.exact,
            prefix_text: selector.prefix,
            suffix_text: selector.suffix,
            normalized_start: selector.normalized_start,
        },
        None => PreviousAnchor {
            selected_text: String::new(),
            prefix_text: String::new(),
            suffix_text: String::new(),
            normalized_start: 0,
        },
    }
}

fn anchor_mismatch(reason: &str) -> ApiError {
    ApiError::validation(format!(
        "Annotation anchor does not match the current document revision ({reason})"
    ))
}

/// Verify a client selector against `body` (contract 5.1):
/// resolves the projection range, compares the normalized
/// quote, then the markdown positions. On success returns the
/// rebuilt anchor snapshot Value (context refreshed from the
/// current body); any mismatch is a 422 validation error.
pub fn verify_anchor(body: &str, selector: &Value) -> Result<Value, ApiError> {
    let selector =
        parse_selector(selector).ok_or_else(|| ApiError::validation("invalid anchor selector"))?;
    let projection = project_markdown(body);
    let Some((range_text, markdown_start, markdown_end)) = resolve_range(
        &projection,
        selector.normalized_start,
        selector.normalized_end,
    ) else {
        return Err(anchor_mismatch("invalid_range"));
    };
    if normalize_anchor_text(&chars_of(&range_text))
        != normalize_anchor_text(&chars_of(&selector.exact))
    {
        return Err(anchor_mismatch("quote_mismatch"));
    }
    if markdown_start != selector.markdown_start || markdown_end != selector.markdown_end {
        return Err(anchor_mismatch("position_mismatch"));
    }
    Ok(build_snapshot(
        &projection,
        selector.normalized_start,
        selector.normalized_end,
        DEFAULT_CONTEXT_LENGTH,
    ))
}

fn prefix_overlap_score(expected_prefix: &str, actual_prefix: &[char]) -> f64 {
    let expected = normalize_anchor_text(&chars_of(expected_prefix));
    let actual = normalize_anchor_text(actual_prefix);
    let expected_chars = chars_of(&expected);
    let actual_chars = chars_of(&actual);
    if expected_chars.is_empty() {
        return 0.5;
    }
    let max = expected_chars.len().min(actual_chars.len());
    let mut size = max;
    while size > 0 {
        if expected_chars[..size] == actual_chars[..size] {
            return size as f64 / expected_chars.len() as f64;
        }
        size -= 1;
    }
    0.0
}

fn suffix_overlap_score(expected_suffix: &str, actual_suffix: &[char]) -> f64 {
    let expected = normalize_anchor_text(&chars_of(expected_suffix));
    let actual = normalize_anchor_text(actual_suffix);
    let expected_chars = chars_of(&expected);
    let actual_chars = chars_of(&actual);
    if expected_chars.is_empty() {
        return 0.5;
    }
    let max = expected_chars.len().min(actual_chars.len());
    let mut size = max;
    while size > 0 {
        if expected_chars[expected_chars.len() - size..]
            == actual_chars[actual_chars.len() - size..]
        {
            return size as f64 / expected_chars.len() as f64;
        }
        size -= 1;
    }
    0.0
}

struct Candidate {
    start: usize,
    end: usize,
    score: f64,
}

fn score_candidate(
    projection: &Projection,
    start: usize,
    end: usize,
    previous: &PreviousAnchor,
    context_length: usize,
) -> Candidate {
    let before_start = start.saturating_sub(context_length);
    let before = &projection.text[before_start..start];
    let after_end = (end + context_length).min(projection.text.len());
    let after = &projection.text[end..after_end];
    let prefix_score = prefix_overlap_score(&previous.prefix_text, before);
    let suffix_score = suffix_overlap_score(&previous.suffix_text, after);
    let distance = start.abs_diff(previous.normalized_start) as f64;
    let proximity = 1.0 / (1.0 + distance / 200.0);
    Candidate {
        start,
        end,
        score: prefix_score * 0.35 + suffix_score * 0.35 + proximity * 0.3,
    }
}

fn find_occurrences(text: &[char], quote: &[char]) -> Vec<usize> {
    let mut starts = Vec::new();
    if quote.is_empty() || quote.len() > text.len() {
        return starts;
    }
    let mut start = 0;
    while start + quote.len() <= text.len() {
        if &text[start..start + quote.len()] == quote {
            starts.push(start);
        }
        start += 1;
    }
    starts
}

fn similarity_score(left: &str, right: &str) -> f64 {
    if left == right {
        return 1.0;
    }
    let left_words: std::collections::HashSet<String> = left
        .to_lowercase()
        .split_whitespace()
        .map(str::to_owned)
        .collect();
    let right_words: std::collections::HashSet<String> = right
        .to_lowercase()
        .split_whitespace()
        .map(str::to_owned)
        .collect();
    let intersection = left_words.intersection(&right_words).count();
    let union = left_words.union(&right_words).count().max(1);
    let jaccard = intersection as f64 / union as f64;
    let left_len = left.chars().count() as f64;
    let right_len = right.chars().count() as f64;
    let length_ratio = left_len.min(right_len) / left_len.max(right_len).max(1.0);
    jaccard * 0.75 + length_ratio * 0.25
}

/// Word-window fuzzy search (upstream `findFuzzyCandidate`).
fn find_fuzzy_candidate(
    projection: &Projection,
    previous: &PreviousAnchor,
    context_length: usize,
) -> Option<Candidate> {
    let quote = normalize_anchor_text(&chars_of(&previous.selected_text));
    let words: Vec<&str> = quote.split(' ').filter(|word| !word.is_empty()).collect();
    if words.is_empty() {
        return None;
    }
    // Whitespace-separated words of the projection with ranges.
    let mut text_words: Vec<(usize, usize)> = Vec::new();
    let mut index = 0;
    while index < projection.text.len() {
        if projection.text[index].is_whitespace() {
            index += 1;
            continue;
        }
        let start = index;
        while index < projection.text.len() && !projection.text[index].is_whitespace() {
            index += 1;
        }
        text_words.push((start, index));
    }
    let mut sizes: Vec<usize> = vec![
        words.len().saturating_sub(1),
        words.len(),
        words.len() + 1,
        words.len() + 2,
    ];
    sizes.retain(|size| *size > 0);
    sizes.sort_unstable();
    sizes.dedup();
    let mut best: Option<Candidate> = None;
    for size in sizes {
        if size > text_words.len() {
            continue;
        }
        for window_start in 0..=(text_words.len() - size) {
            let window = &text_words[window_start..window_start + size];
            let candidate_text = window
                .iter()
                .map(|(start, end)| string_of(&projection.text[*start..*end]))
                .collect::<Vec<_>>()
                .join(" ");
            let similarity = similarity_score(&quote, &candidate_text);
            if similarity < 0.45 {
                continue;
            }
            let mut scored = score_candidate(
                projection,
                window[0].0,
                window[size - 1].1,
                previous,
                context_length,
            );
            scored.score = scored.score * 0.35 + similarity * 0.65;
            if best
                .as_ref()
                .is_none_or(|current| scored.score > current.score)
            {
                best = Some(scored);
            }
        }
    }
    best
}

/// Remap a previous anchor onto new body text (contract 5.1):
/// returns `{anchor, anchorState, anchorConfidence,
/// anchorReason}` where `anchor` is the new snapshot or null
/// when orphaned. `prev_body` is part of the pinned signature
/// but the upstream algorithm needs only the previous anchor
/// snapshot and the next markdown.
pub fn remap_anchor(prev_body: &str, prev_anchor: &Value, next_body: &str) -> Value {
    let _ = prev_body;
    let previous = parse_previous_anchor(prev_anchor);
    let projection = project_markdown(next_body);
    let quote = normalize_anchor_text(&chars_of(&previous.selected_text));
    let orphaned = |reason: &str| {
        json!({
            "anchor": Value::Null,
            "anchorState": "orphaned",
            "anchorConfidence": "missing",
            "anchorReason": reason,
        })
    };
    if quote.is_empty() {
        return orphaned("missing");
    }
    let quote_chars = chars_of(&quote);
    let mut exact: Vec<Candidate> = find_occurrences(&projection.text, &quote_chars)
        .iter()
        .map(|&start| {
            score_candidate(
                &projection,
                start,
                start + quote_chars.len(),
                &previous,
                DEFAULT_CONTEXT_LENGTH,
            )
        })
        .collect();
    if !exact.is_empty() {
        exact.sort_by(|left, right| {
            right
                .score
                .partial_cmp(&left.score)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        let best = &exact[0];
        if exact.len() > 1 && (exact[1].score - best.score).abs() < 0.05 {
            return json!({
                "anchor": build_snapshot(&projection, best.start, best.end, DEFAULT_CONTEXT_LENGTH),
                "anchorState": "stale",
                "anchorConfidence": "ambiguous",
                "anchorReason": "ambiguous",
            });
        }
        let (confidence, reason) = if exact.len() == 1 {
            ("exact", "exact")
        } else {
            ("duplicate", "duplicate")
        };
        return json!({
            "anchor": build_snapshot(&projection, best.start, best.end, DEFAULT_CONTEXT_LENGTH),
            "anchorState": "active",
            "anchorConfidence": confidence,
            "anchorReason": reason,
        });
    }
    if let Some(fuzzy) = find_fuzzy_candidate(&projection, &previous, DEFAULT_CONTEXT_LENGTH)
        && fuzzy.score >= 0.58
    {
        return json!({
            "anchor": build_snapshot(&projection, fuzzy.start, fuzzy.end, DEFAULT_CONTEXT_LENGTH),
            "anchorState": "stale",
            "anchorConfidence": "fuzzy",
            "anchorReason": "fuzzy",
        });
    }
    orphaned("missing")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn selector_for(body: &str, needle: &str) -> Value {
        // Build a selector the upstream way: project, locate the
        // needle in the projection, snapshot it.
        let projection = project_markdown(body);
        let needle_chars = chars_of(needle);
        let start = find_occurrences(&projection.text, &needle_chars)
            .into_iter()
            .next()
            .expect("needle in projection");
        let snapshot = build_snapshot(
            &projection,
            start,
            start + needle_chars.len(),
            DEFAULT_CONTEXT_LENGTH,
        );
        json!({
            "quote": {
                "exact": snapshot["selectedText"],
                "prefix": snapshot["prefixText"],
                "suffix": snapshot["suffixText"],
            },
            "position": {
                "normalizedStart": snapshot["normalizedStart"],
                "normalizedEnd": snapshot["normalizedEnd"],
                "markdownStart": snapshot["markdownStart"],
                "markdownEnd": snapshot["markdownEnd"],
            },
        })
    }

    #[test]
    fn verify_exact_plain_text() {
        let body = "The quick brown fox jumps over the lazy dog.";
        let selector = selector_for(body, "brown fox");
        let snapshot = verify_anchor(body, &selector).expect("verified");
        assert_eq!(snapshot["selectedText"], json!("brown fox"));
        assert_eq!(snapshot["markdownStart"], json!(10));
        assert_eq!(snapshot["markdownEnd"], json!(19));
    }

    #[test]
    fn verify_quote_mismatch_and_range_errors() {
        let body = "hello brave new world";
        let mut selector = selector_for(body, "brave");
        selector["quote"]["exact"] = json!("cowardly");
        let err = verify_anchor(body, &selector).expect_err("quote mismatch");
        assert_eq!(err.status(), axum::http::StatusCode::UNPROCESSABLE_ENTITY);
        assert!(err.to_string().contains("quote_mismatch"), "{err}");

        let mut selector = selector_for(body, "brave");
        selector["position"]["normalizedEnd"] = json!(9999);
        let err = verify_anchor(body, &selector).expect_err("invalid range");
        assert!(err.to_string().contains("invalid_range"), "{err}");
    }

    #[test]
    fn verify_through_markdown_projection() {
        // Heading marker and emphasis are stripped by the
        // projection; the quote still verifies with markdown
        // positions pointing into the source.
        let body = "# Notes\n\nPlease review the **budget** numbers today.";
        let selector = selector_for(body, "budget");
        let snapshot = verify_anchor(body, &selector).expect("verified");
        assert_eq!(snapshot["selectedText"], json!("budget"));
        let source: Vec<char> = chars_of(body);
        let start = snapshot["markdownStart"].as_u64().expect("start") as usize;
        let end = snapshot["markdownEnd"].as_u64().expect("end") as usize;
        assert_eq!(string_of(&source[start..end]), "budget");
    }

    #[test]
    fn remap_moves_with_inserted_text() {
        let prev_body = "alpha beta gamma delta";
        let selector = selector_for(prev_body, "gamma");
        let prev = verify_anchor(prev_body, &selector).expect("verified");
        let result = remap_anchor(prev_body, &prev, "alpha beta inserted words gamma delta");
        assert_eq!(result["anchorState"], json!("active"));
        assert_eq!(result["anchorConfidence"], json!("exact"));
        assert_eq!(result["anchor"]["selectedText"], json!("gamma"));
    }

    #[test]
    fn remap_orphans_when_quote_disappears() {
        let prev_body = "alpha beta gamma delta";
        let selector = selector_for(prev_body, "gamma");
        let prev = verify_anchor(prev_body, &selector).expect("verified");
        let result = remap_anchor(prev_body, &prev, "alpha beta delta");
        assert_eq!(result["anchorState"], json!("orphaned"));
        assert_eq!(result["anchorConfidence"], json!("missing"));
        assert_eq!(result["anchor"], Value::Null);
    }

    #[test]
    fn remap_duplicate_with_context_picks_nearest() {
        let prev_body = "start unique phrase here and then unique phrase again end";
        let selector = selector_for(prev_body, "unique phrase");
        let prev = verify_anchor(prev_body, &selector).expect("verified");
        // Second occurrence removed; first stays exact.
        let result = remap_anchor(
            prev_body,
            &prev,
            "start unique phrase here and then something else end",
        );
        assert_eq!(result["anchorState"], json!("active"));
        assert_eq!(result["anchorConfidence"], json!("exact"));
    }
}
