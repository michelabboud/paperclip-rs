//! Data that is written into a text as a block of code (P66; TS
//! `services/schema-fence-scanner.ts`):
//!
//! ````text
//! ```json schema=finding@1
//! { "severity": "high" }
//! ```
//! ````
//!
//! A text is read once from front to back, whatever is in it.

use serde_json::{Value, json};

use crate::error::ApiError;
use crate::services::post_schemas::{Block, MOST_BLOCKS, SchemaRef, invalid_ref, refuse};

/// Of what is in one block, in bytes.
const LARGEST_FENCE: usize = 64 * 1024;
/// So many blocks with a schema are looked at.
const MOST_FENCES: usize = 64;
/// More spaces in front make it something else.
const MOST_INDENT: usize = 3;
const SHORTEST_FENCE: usize = 3;

/// A line that begins or ends a block of code: with what, how many of it, and
/// what comes after them.
fn fence(line: &str) -> Option<(u8, usize, &str)> {
    let text = line.trim_start_matches(' ');
    if line.len() - text.len() > MOST_INDENT {
        return None;
    }
    let mark = text.bytes().next().filter(|mark| b"`~".contains(mark))?;
    let length = text.bytes().take_while(|byte| *byte == mark).count();
    (length >= SHORTEST_FENCE).then(|| (mark, length, &text[length..]))
}

/// The schema that such a line names, if it is one for data.
fn named(info: &str) -> Option<String> {
    let mut words = info.split([' ', '\t']).filter(|word| !word.is_empty());
    let is_json = words.next()?.eq_ignore_ascii_case("json");
    let mut words = words.map(str::to_lowercase);
    let name = words.find_map(|word| word.strip_prefix("schema=").map(str::to_owned));
    name.filter(|_| is_json)
}

struct Open<'a> {
    mark: u8,
    length: usize,
    schema: Option<SchemaRef>,
    lines: Vec<&'a str>,
    size: usize,
}

impl Open<'_> {
    fn is_closed_by(&self, line: &str) -> bool {
        fence(line).is_some_and(|(mark, length, rest)| {
            let is_all = rest.bytes().all(|byte| matches!(byte, b' ' | b'\t'));
            mark == self.mark && length >= self.length && is_all
        })
    }
}

fn wrong_block(schema: &SchemaRef, why: &str) -> ApiError {
    let why = format!("The block of code for schema '{schema}' {why}");
    refuse(why, json!({ "schema": schema.to_string() }))
}

fn data_of(schema: &SchemaRef, open: &Open<'_>) -> Result<Value, ApiError> {
    if open.size > LARGEST_FENCE {
        let why = format!("has more than {LARGEST_FENCE} bytes");
        return Err(wrong_block(schema, &why));
    }
    match serde_json::from_str(&open.lines.join("\n")) {
        Ok(data @ Value::Object(_)) => Ok(data),
        Ok(_) => Err(wrong_block(schema, "must be a JSON object")),
        Err(_) => Err(wrong_block(schema, "is no JSON")),
    }
}

/// The data in a text, which is not compared to its schema yet. What cannot be
/// read is refused when it `is_new`, and else left out.
pub(crate) fn fenced(text: &str, is_new: bool) -> Result<Vec<Block>, ApiError> {
    let mut all = Vec::new();
    let mut open: Option<Open<'_>> = None;
    let mut count = 0;
    // An error is only one for a new text.
    let failed = |err: ApiError| if is_new { Err(err) } else { Ok(()) };
    for line in text.split('\n') {
        let line = line.strip_suffix('\r').unwrap_or(line);
        let Some(now) = &mut open else {
            let Some((mark, length, info)) = fence(line) else {
                continue;
            };
            if mark == b'`' && info.contains('`') {
                continue;
            }
            let mut schema = None;
            if let Some(name) = named(info) {
                count += 1;
                if count > MOST_FENCES {
                    let why = format!("A text can have at most {MOST_FENCES} blocks with a schema");
                    failed(refuse(why, json!({})))?;
                } else {
                    schema = SchemaRef::read(&name);
                    if schema.is_none() {
                        failed(refuse(invalid_ref(&name), json!({ "ref": name })))?;
                    }
                }
            }
            open = Some(Open {
                mark,
                length,
                schema,
                lines: Vec::new(),
                size: 0,
            });
            continue;
        };
        if now.is_closed_by(line) {
            let Some(done) = open.take() else { continue };
            if let Some(schema) = &done.schema {
                match data_of(schema, &done) {
                    Ok(data) => all.push(Block {
                        schema: schema.clone(),
                        data,
                    }),
                    Err(err) => failed(err)?,
                }
            }
        } else if now.schema.is_some() {
            now.size += line.len() + 1;
            if now.size <= LARGEST_FENCE {
                now.lines.push(line);
            }
        }
    }
    if let Some(schema) = open.and_then(|open| open.schema) {
        failed(wrong_block(&schema, "has no end"))?;
    }
    Ok(all)
}

/// Each of these once.
pub(crate) fn joined(blocks: Vec<Block>) -> Result<Vec<Block>, ApiError> {
    let mut all: Vec<Block> = Vec::new();
    for block in blocks {
        if !all.contains(&block) {
            all.push(block);
        }
    }
    if all.len() > MOST_BLOCKS {
        let why = format!("There can be at most {MOST_BLOCKS} blocks");
        return Err(refuse(why, json!({})));
    }
    Ok(all)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(text: &str) -> Vec<String> {
        let all = fenced(text, false).unwrap();
        let one = |block: &Block| format!("{} {}", block.schema, block.data);
        all.iter().map(one).collect()
    }

    #[test]
    fn data_is_read_from_blocks_of_code() {
        let one = r#"finding@1 {"a":1}"#;
        for text in [
            "```json schema=finding@1\n{\"a\":1}\n```",
            "Look:\r\n\r\n```JSON  Schema=Finding@1\r\n{\r\n\"a\": 1}\r\n```\r\nDone",
            "   ~~~~json x=1 schema=finding@1\n{\"a\":1}\n~~~~~ \t",
            "```\n```\n```json schema=finding@1\n{\"a\":1}\n```",
        ] {
            assert_eq!(read(text), [one], "{text}");
            assert_eq!(fenced(text, true).unwrap().len(), 1, "{text}");
        }
        for text in [
            "no block at all, only schema=finding@1",
            "```json\n{\"a\":1}\n```",
            "```yaml schema=finding@1\na: 1\n```",
            "    ```json schema=finding@1\n{\"a\":1}\n```",
            "``` ` json schema=finding@1\n{\"a\":1}\n",
            // Within another block it is only a text.
            "````\n```json schema=finding@1\n{\"a\":1}\n```\n````",
            "~~~\n```json schema=finding@1\n{\"a\":1}\n```\n~~~",
        ] {
            assert!(read(text).is_empty(), "{text}");
            assert!(fenced(text, true).unwrap().is_empty(), "{text}");
        }
    }

    #[test]
    fn what_cannot_be_read_is_refused_only_in_a_new_text() {
        let large = format!(
            "```json schema=finding@1\n{{\"a\":\"{}\"}}\n```",
            "x".repeat(LARGEST_FENCE)
        );
        let many = "```json schema=finding@1\n{}\n```\n".repeat(MOST_FENCES + 1);
        for (text, left) in [
            ("```json schema=finding\n{}\n```", 0),
            ("```json schema=finding@1\n{,}\n```", 0),
            ("```json schema=finding@1\n[1]\n```", 0),
            ("```json schema=finding@1\n{}", 0),
            ("```json schema=finding@1\n{}\n~~~", 0),
            (large.as_str(), 0),
            (many.as_str(), MOST_FENCES),
        ] {
            assert!(fenced(text, true).is_err(), "{}", &text[..24]);
            assert_eq!(read(text).len(), left, "{}", &text[..24]);
        }
    }

    #[test]
    fn a_text_with_many_open_blocks_is_read_once() {
        let text = "```json schema=finding@1\n".repeat(200_000);
        let begun = std::time::Instant::now();
        assert!(read(&text).is_empty());
        assert!(begun.elapsed() < std::time::Duration::from_secs(5));
    }

    #[test]
    fn the_same_data_counts_once() {
        let block = |at: usize| Block {
            schema: SchemaRef::read("finding@1").unwrap(),
            data: json!({ "at": at }),
        };
        let twice = vec![block(1), block(2), block(1)];
        assert_eq!(joined(twice).unwrap(), [block(1), block(2)]);
        let many: Vec<Block> = (0..=MOST_BLOCKS).map(block).collect();
        assert!(joined(many).is_err());
    }
}
