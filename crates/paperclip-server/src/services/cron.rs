//! Translate upstream 5-field cron expressions to the 6-field form
//! expected by the Rust `cron` crate (0.17).
//!
//! # Upstream semantics (evidence)
//!
//! `~/projects/paperclip/server/src/services/cron.ts` (lines 1–58):
//! standard 5-field order `minute hour day-of-month month day-of-week`,
//! with bounds minute 0–59, hour 0–23, day-of-month 1–31, month 1–12,
//! day-of-week 0–6 (Sun=0). Supported syntax per field (lines 14–21):
//! `*`, `N`, `N-M`, `N/S`, `*/S`, `N-M/S`, and comma lists of those.
//! No names, `?`, `L`, or `#` are supported upstream.
//!
//! # Target assumptions
//!
//! The Rust `cron` crate 0.17 is assumed to expect a seconds-first
//! 6-field expression `second minute hour dom month dow` where the
//! day-of-week is numbered 1–7 with Sunday = 1. This module does not
//! depend on that crate; it only produces the translated string, so
//! the assumption can be re-checked at the call site that parses it.
//!
//! # Translation rules
//!
//! - Prepend `0` as the seconds field.
//! - Minute, hour, day-of-month, and month fields pass through
//!   (canonicalised, e.g. leading zeros dropped).
//! - Day-of-week values are remapped: upstream `0` and `7` (both
//!   Sunday) become `1`; `n` for 1..=6 becomes `n + 1`. Upstream's
//!   own maximum is 6, but `7` is accepted here as a Sunday alias and
//!   `> 7` is rejected, so both Sunday spellings are handled.
//! - Range and step endpoints in the day-of-week field are remapped
//!   the same way (`1-5` → `2-6`, `1-5/2` → `2-6/2`, `*/15` unchanged).
//!   A range that wraps after remapping (e.g. `5-7`, Fri–Sun) cannot
//!   be written as a target range, so it is emitted as the equivalent
//!   sorted list (`1,6,7`); `0-7` (every day) becomes `*`.
//!
//! Pure `std`; zero external dependencies.

use std::fmt;

/// Errors returned by [`translate`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CronError {
    /// The expression did not have exactly 5 fields.
    WrongFieldCount {
        /// Number of fields expected (always 5).
        expected: usize,
        /// Number of fields actually present.
        found: usize,
    },
    /// A field element is syntactically invalid (bad step, reversed
    /// range, unsupported character such as `?` or `#`, empty list
    /// element, …).
    InvalidField {
        /// Name of the offending field (e.g. `"minute"`).
        field: &'static str,
        /// The offending list element.
        token: String,
        /// Why the element is invalid.
        reason: String,
    },
    /// A field element uses a name (`MON`, `JAN`, `L`, …). Names are
    /// not supported upstream or by this translator.
    NamesUnsupported {
        /// Name of the offending field.
        field: &'static str,
        /// The offending list element.
        token: String,
    },
    /// A numeric value lies outside the field's upstream bounds.
    OutOfRange {
        /// Name of the offending field.
        field: &'static str,
        /// The out-of-range value.
        value: u32,
        /// Inclusive minimum for the field.
        min: u32,
        /// Inclusive maximum for the field.
        max: u32,
    },
}

impl fmt::Display for CronError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CronError::WrongFieldCount { expected, found } => {
                write!(
                    f,
                    "cron expression must have exactly {expected} fields, got {found}"
                )
            }
            CronError::InvalidField {
                field,
                token,
                reason,
            } => {
                write!(f, "invalid {field} field element {token:?}: {reason}")
            }
            CronError::NamesUnsupported { field, token } => {
                write!(
                    f,
                    "names are not supported in cron {field} field: {token:?}"
                )
            }
            CronError::OutOfRange {
                field,
                value,
                min,
                max,
            } => {
                write!(
                    f,
                    "value {value} out of range [{min}–{max}] for cron {field} field"
                )
            }
        }
    }
}

impl std::error::Error for CronError {}

/// Bounds and identity of one upstream field.
struct FieldSpec {
    name: &'static str,
    min: u32,
    max: u32,
    is_dow: bool,
}

/// Upstream field order: minute, hour, day-of-month, month, day-of-week.
///
/// Day-of-week accepts 0–7 here (upstream `parseField` uses 0–6; `7`
/// is accepted as an additional Sunday alias per the translator
/// contract, and anything above 7 is rejected).
const FIELD_SPECS: [FieldSpec; 5] = [
    FieldSpec {
        name: "minute",
        min: 0,
        max: 59,
        is_dow: false,
    },
    FieldSpec {
        name: "hour",
        min: 0,
        max: 23,
        is_dow: false,
    },
    FieldSpec {
        name: "day of month",
        min: 1,
        max: 31,
        is_dow: false,
    },
    FieldSpec {
        name: "month",
        min: 1,
        max: 12,
        is_dow: false,
    },
    FieldSpec {
        name: "day of week",
        min: 0,
        max: 7,
        is_dow: true,
    },
];

/// Translate a strict upstream 5-field cron expression
/// (`minute hour dom month dow`) into the 6-field seconds-first form
/// assumed by the Rust `cron` crate 0.17 (seconds prepended as `0`,
/// day-of-week 1–7 with Sunday = 1).
///
/// # Errors
///
/// - [`CronError::WrongFieldCount`] if the expression is not exactly
///   5 whitespace-separated fields.
/// - [`CronError::NamesUnsupported`] if any element contains a
///   letter (names such as `MON`, or `L`).
/// - [`CronError::OutOfRange`] if a value exceeds its field bounds
///   (minute > 59, hour > 23, dom < 1 or > 31, month < 1 or > 12,
///   dow > 7).
/// - [`CronError::InvalidField`] for everything else malformed:
///   step 0, reversed ranges, `?`, `#`, empty list elements, stray
///   `*`/`-`/`/` characters, non-numeric values.
pub fn translate(upstream: &str) -> Result<String, CronError> {
    let fields: Vec<&str> = upstream.split_whitespace().collect();
    if fields.len() != FIELD_SPECS.len() {
        return Err(CronError::WrongFieldCount {
            expected: FIELD_SPECS.len(),
            found: fields.len(),
        });
    }

    let mut translated = Vec::with_capacity(fields.len());
    for (field, spec) in fields.iter().zip(FIELD_SPECS.iter()) {
        translated.push(translate_field(field, spec)?);
    }
    Ok(format!("0 {}", translated.join(" ")))
}

/// Remap one upstream day-of-week value to target numbering:
/// 0 and 7 (Sunday) → 1; n in 1..=6 → n + 1.
fn remap_dow(value: u32) -> u32 {
    if value == 0 || value == 7 {
        1
    } else {
        value + 1
    }
}

fn map_value(spec: &FieldSpec, value: u32) -> u32 {
    if spec.is_dow { remap_dow(value) } else { value }
}

fn invalid(spec: &FieldSpec, token: &str, reason: impl Into<String>) -> CronError {
    CronError::InvalidField {
        field: spec.name,
        token: token.to_owned(),
        reason: reason.into(),
    }
}

/// Parse and bounds-check a single numeric value.
fn parse_value(text: &str, element: &str, spec: &FieldSpec) -> Result<u32, CronError> {
    let value: u32 = text
        .parse()
        .map_err(|_| invalid(spec, element, format!("invalid value {text:?}")))?;
    if value < spec.min || value > spec.max {
        return Err(CronError::OutOfRange {
            field: spec.name,
            value,
            min: spec.min,
            max: spec.max,
        });
    }
    Ok(value)
}

/// Parse and validate a step (`/S` suffix). Step 0 is invalid.
fn parse_step(text: &str, element: &str, spec: &FieldSpec) -> Result<u32, CronError> {
    let step: u32 = text
        .parse()
        .map_err(|_| invalid(spec, element, format!("invalid step {text:?}")))?;
    if step == 0 {
        return Err(invalid(spec, element, "step must be at least 1"));
    }
    Ok(step)
}

fn translate_field(field: &str, spec: &FieldSpec) -> Result<String, CronError> {
    let mut parts = Vec::new();
    for element in field.split(',') {
        parts.push(translate_element(element, spec)?);
    }
    Ok(parts.join(","))
}

fn translate_element(element: &str, spec: &FieldSpec) -> Result<String, CronError> {
    if element.is_empty() {
        return Err(invalid(spec, element, "empty element in list"));
    }
    // Any letter means a name (MON, JAN), 'L', or other alphabetic
    // syntax this translator deliberately does not support.
    if element.chars().any(|ch| ch.is_alphabetic()) {
        return Err(CronError::NamesUnsupported {
            field: spec.name,
            token: element.to_owned(),
        });
    }
    if element.contains('?') || element.contains('#') {
        return Err(invalid(spec, element, "'?' and '#' are not supported"));
    }

    let (base, step) = match element.split_once('/') {
        Some((base, step_text)) => {
            if step_text.contains('/') {
                return Err(invalid(spec, element, "multiple '/' in element"));
            }
            (base, Some(parse_step(step_text, element, spec)?))
        }
        None => (element, None),
    };
    if base.is_empty() {
        return Err(invalid(spec, element, "missing value before '/'"));
    }

    match base {
        "*" => Ok(match step {
            Some(step) => format!("*/{step}"),
            None => "*".to_owned(),
        }),
        _ if base.contains('*') => Err(invalid(
            spec,
            element,
            "'*' must stand alone or be followed by '/step'",
        )),
        _ if base.contains('-') => translate_range(base, step, element, spec),
        _ => {
            let value = parse_value(base, element, spec)?;
            match step {
                None => Ok(map_value(spec, value).to_string()),
                Some(step) => {
                    if spec.is_dow && value == 7 {
                        // 7/n would remap to 1/n in the target, which
                        // steps through the whole week; upstream 7 is
                        // Sunday only, so emit just Sunday.
                        Ok("1".to_owned())
                    } else {
                        Ok(format!("{}/{}", map_value(spec, value), step))
                    }
                }
            }
        }
    }
}

fn translate_range(
    base: &str,
    step: Option<u32>,
    element: &str,
    spec: &FieldSpec,
) -> Result<String, CronError> {
    let (start_text, end_text) = base
        .split_once('-')
        .expect("caller checked base contains '-'");
    if end_text.contains('-') {
        return Err(invalid(spec, element, "multiple '-' in range"));
    }
    let start = parse_value(start_text, element, spec)?;
    let end = parse_value(end_text, element, spec)?;
    if start > end {
        return Err(invalid(
            spec,
            element,
            format!("range start {start} is greater than range end {end}"),
        ));
    }

    if !spec.is_dow {
        return Ok(match step {
            Some(step) => format!("{start}-{end}/{step}"),
            None => format!("{start}-{end}"),
        });
    }

    // Day-of-week: remap endpoints. Ranges that wrap after remapping
    // (e.g. 5-7 → 6-1) or collapse onto Sunday at both ends (0-7)
    // cannot be expressed as a target range, so expand them to the
    // equivalent sorted list of remapped values.
    let mapped_start = remap_dow(start);
    let mapped_end = remap_dow(end);
    let wraps = mapped_start > mapped_end || (start == 0 && end == 7);
    if wraps {
        if start == 0 && end == 7 && step.is_none() {
            return Ok("*".to_owned());
        }
        return Ok(expand_range(start, end, step, spec));
    }
    Ok(match step {
        Some(step) => format!("{mapped_start}-{mapped_end}/{step}"),
        None => format!("{mapped_start}-{mapped_end}"),
    })
}

/// Expand a day-of-week range (with optional step) to the sorted,
/// deduplicated list of remapped target values.
fn expand_range(start: u32, end: u32, step: Option<u32>, spec: &FieldSpec) -> String {
    let step = step.unwrap_or(1);
    let mut values: Vec<u32> = (start..=end)
        .step_by(step as usize)
        .map(|value| map_value(spec, value))
        .collect();
    values.sort_unstable();
    values.dedup();
    values
        .iter()
        .map(u32::to_string)
        .collect::<Vec<_>>()
        .join(",")
}

#[cfg(test)]
mod tests {
    use super::*;

    // -- Required cases -------------------------------------------------

    #[test]
    fn minute_hour_and_monday_dow() {
        assert_eq!(translate("0 9 * * 1").unwrap(), "0 0 9 * * 2");
    }

    #[test]
    fn sunday_zero_maps_to_one() {
        assert_eq!(translate("0 0 * * 0").unwrap(), "0 0 0 * * 1");
    }

    #[test]
    fn sunday_seven_maps_to_one() {
        assert_eq!(translate("0 9 * * 7").unwrap(), "0 0 9 * * 1");
    }

    #[test]
    fn dow_range_endpoints_remapped() {
        assert_eq!(translate("0 9 * * 1-5").unwrap(), "0 0 9 * * 2-6");
    }

    #[test]
    fn step_wildcard_ok() {
        assert_eq!(translate("*/15 * * * *").unwrap(), "0 */15 * * * *");
    }

    #[test]
    fn four_fields_is_wrong_field_count() {
        assert!(matches!(
            translate("0 9 * *"),
            Err(CronError::WrongFieldCount { found: 4, .. })
        ));
    }

    #[test]
    fn month_name_is_names_unsupported() {
        assert!(matches!(
            translate("0 9 * JAN *"),
            Err(CronError::NamesUnsupported { .. })
        ));
    }

    #[test]
    fn dow_eight_is_out_of_range() {
        assert!(matches!(
            translate("0 9 * * 8"),
            Err(CronError::OutOfRange { value: 8, .. })
        ));
    }

    #[test]
    fn step_zero_is_invalid() {
        assert!(matches!(
            translate("*/0 * * * *"),
            Err(CronError::InvalidField { .. })
        ));
    }

    // -- Additional coverage ---------------------------------------------

    #[test]
    fn dow_name_is_names_unsupported() {
        assert!(matches!(
            translate("0 9 * * MON"),
            Err(CronError::NamesUnsupported { .. })
        ));
    }

    #[test]
    fn six_fields_is_wrong_field_count() {
        assert!(matches!(
            translate("0 0 9 * * 1"),
            Err(CronError::WrongFieldCount { found: 6, .. })
        ));
    }

    #[test]
    fn dow_list_remapped() {
        assert_eq!(translate("0 9 * * 0,1,6").unwrap(), "0 0 9 * * 1,2,7");
    }

    #[test]
    fn dow_range_with_step_remapped() {
        assert_eq!(translate("0 9 * * 1-5/2").unwrap(), "0 0 9 * * 2-6/2");
    }

    #[test]
    fn dow_full_range_remapped() {
        assert_eq!(translate("0 9 * * 0-6").unwrap(), "0 0 9 * * 1-7");
    }

    #[test]
    fn dow_sunday_alias_full_range_is_wildcard() {
        assert_eq!(translate("0 9 * * 0-7").unwrap(), "0 0 9 * * *");
    }

    #[test]
    fn dow_wrapping_range_expands_to_list() {
        // Fri(5)-Sun(7) cannot be a target range after remapping.
        assert_eq!(translate("0 9 * * 5-7").unwrap(), "0 0 9 * * 1,6,7");
    }

    #[test]
    fn non_dow_fields_pass_through() {
        assert_eq!(
            translate("30 4 1,15 1-6/2 *").unwrap(),
            "0 30 4 1,15 1-6/2 *"
        );
    }

    #[test]
    fn start_step_form_remaps_dow_start() {
        assert_eq!(translate("0 9 * * 1/2").unwrap(), "0 0 9 * * 2/2");
    }

    #[test]
    fn out_of_range_values_rejected() {
        for expr in [
            "60 * * * *",
            "* 24 * * *",
            "* * 0 * *",
            "* * 32 * *",
            "* * * 0 *",
            "* * * 13 *",
        ] {
            assert!(
                matches!(translate(expr), Err(CronError::OutOfRange { .. })),
                "expected OutOfRange for {expr:?}, got {:?}",
                translate(expr)
            );
        }
    }

    #[test]
    fn unsupported_characters_rejected() {
        for expr in ["0 9 ? * *", "0 9 * * 5#3", "0 9 L * *"] {
            assert!(translate(expr).is_err(), "expected error for {expr:?}");
        }
        assert!(matches!(
            translate("0 9 L * *"),
            Err(CronError::NamesUnsupported { .. })
        ));
        assert!(matches!(
            translate("0 9 ? * *"),
            Err(CronError::InvalidField { .. })
        ));
    }

    #[test]
    fn malformed_elements_rejected() {
        for expr in ["0 9 * * 5-1", "0 9 * * 1,,2", "*/x * * * *", "0 9 * * -3"] {
            assert!(translate(expr).is_err(), "expected error for {expr:?}");
        }
    }

    #[test]
    fn error_display_is_descriptive() {
        let err = translate("0 9 * * 8").unwrap_err();
        assert!(err.to_string().contains("day of week"), "{err}");
    }
}
