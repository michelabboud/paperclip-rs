//! Responsibility bar templates: pure port of upstream
//! `packages/shared/src/responsibility-bars.ts` (Phase 10 contract
//! section S1.3) plus the board merge/assert semantics of
//! `server/src/services/responsibilities.ts:564-661`.
//!
//! A responsibility's bar is a sentence (`standard`) plus a metric
//! following one template (volume / percentage / yes_no / range).
//! Status comes from one attainment figure (1 = met); health is
//! on_track at >= 1, at_risk at >= 0.75, behind below, and
//! not_measured without attainment. No IO lives here: handlers
//! pass JSON rows/bodies in and persist the returned sets.

use serde_json::{Map, Value, json};

/// Upstream `RESPONSIBILITY_AT_RISK_THRESHOLD` (constants.ts:687).
pub const AT_RISK_THRESHOLD: f64 = 0.75;

pub const METRIC_KINDS: [&str; 4] = ["volume", "percentage", "yes_no", "range"];

/// The bar inputs a template may use besides the metric name.
pub const BAR_FIELDS: [&str; 5] = [
    "metricUnit",
    "metricDirection",
    "metricTarget",
    "metricLow",
    "metricHigh",
];

/// Keys whose presence touches the bar on PATCH (svc BAR_INPUT_KEYS).
pub const BAR_INPUT_KEYS: [&str; 7] = [
    "metricKind",
    "metricName",
    "metricUnit",
    "metricDirection",
    "metricTarget",
    "metricLow",
    "metricHigh",
];

#[derive(Debug, Clone, PartialEq)]
pub struct BarExample {
    pub standard: &'static str,
    pub metric_name: &'static str,
    pub metric_unit: Option<&'static str>,
    pub metric_direction: Option<&'static str>,
    pub metric_target: Option<f64>,
    pub metric_low: Option<f64>,
    pub metric_high: Option<f64>,
    pub metric_current: Option<f64>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct BarTemplate {
    pub kind: &'static str,
    pub label: &'static str,
    pub summary: &'static str,
    pub when_it_fits: &'static str,
    pub fields: &'static [&'static str],
    pub required: &'static [&'static str],
    pub reading_help: &'static str,
    pub example: BarExample,
}

/// Upstream `RESPONSIBILITY_BAR_TEMPLATES` (bars.ts:82-146), verbatim.
pub const BAR_TEMPLATES: [BarTemplate; 4] = [
    BarTemplate {
        kind: "volume",
        label: "Volume",
        summary: "A count or amount that should be at least, or at most, a target.",
        when_it_fits: "Something you count or add up: replies owed, deals in the pipeline, days to close, open bugs, revenue. at_least when more is better, at_most when it should stay down.",
        fields: &["metricUnit", "metricDirection", "metricTarget"],
        required: &["metricTarget"],
        reading_help: "the current count or amount, as a number",
        example: BarExample {
            standard: "No escalated ticket waits a full day for a first reply.",
            metric_name: "Escalated tickets waiting over a day",
            metric_unit: None,
            metric_direction: Some("at_most"),
            metric_target: Some(0.0),
            metric_low: None,
            metric_high: None,
            metric_current: None,
        },
    },
    BarTemplate {
        kind: "percentage",
        label: "Percentage",
        summary: "A share from 0 to 100 that should be at least, or at most, a target.",
        when_it_fits: "A share of a whole: the part of investors contacted this fortnight, invoices paid on time, churned customers. The unit is always %.",
        fields: &["metricDirection", "metricTarget"],
        required: &["metricTarget"],
        reading_help: "the current share as a number from 0 to 100",
        example: BarExample {
            standard: "Every prospective LP hears from us at least every two weeks.",
            metric_name: "Prospective LPs contacted in the last 14 days",
            metric_unit: None,
            metric_direction: Some("at_least"),
            metric_target: Some(90.0),
            metric_low: None,
            metric_high: None,
            metric_current: None,
        },
    },
    BarTemplate {
        kind: "yes_no",
        label: "Yes or no",
        summary: "A state that is either true or not. Yes is on track; no is behind.",
        when_it_fits: "A commitment that is simply kept or not, with nothing to count: the board pack went out a week before the meeting, payroll was approved by the 25th. The metric name is the statement that should be true.",
        fields: &[],
        required: &[],
        reading_help: "true when the statement holds today, false when it does not",
        example: BarExample {
            standard: "Directors get the board pack a full week before every meeting.",
            metric_name: "Board pack sent a week before the next meeting",
            metric_unit: None,
            metric_direction: None,
            metric_target: None,
            metric_low: None,
            metric_high: None,
            metric_current: None,
        },
    },
    BarTemplate {
        kind: "range",
        label: "Range",
        summary: "A value that should stay between a low and a high bound.",
        when_it_fits: "A level that is wrong when too low and wrong when too high: runway in months, inventory on hand, team utilisation, cash in the operating account.",
        fields: &["metricUnit", "metricLow", "metricHigh"],
        required: &["metricLow", "metricHigh"],
        reading_help: "the current value, as a number",
        example: BarExample {
            standard: "We always have between 12 and 24 months of runway.",
            metric_name: "Runway",
            metric_unit: Some("months"),
            metric_direction: None,
            metric_target: None,
            metric_low: Some(12.0),
            metric_high: Some(24.0),
            metric_current: None,
        },
    },
];

pub fn template_for(kind: &str) -> Option<&'static BarTemplate> {
    BAR_TEMPLATES.iter().find(|t| t.kind == kind)
}

pub fn is_metric_kind(value: Option<&str>) -> bool {
    value.is_some_and(|v| METRIC_KINDS.contains(&v))
}

pub use paperclip_db::responsibility_metrics::metric_kind as resolve_metric_kind;

/// A metric reading as sent: a number, or true/false for yes_no.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Reading {
    Number(f64),
    Bool(bool),
}

impl Reading {
    pub fn as_number(self) -> Option<f64> {
        match self {
            Reading::Number(v) => Some(v),
            Reading::Bool(b) => Some(if b { 1.0 } else { 0.0 }),
        }
    }
}

/// `normalizeResponsibilityReading` (bars.ts:461-467): yes is 1, no is 0.
pub fn normalize_reading(value: Option<Reading>) -> Option<f64> {
    value.and_then(|r| r.as_number())
}

/// Problems with a reading for a template (bars.ts:449-458).
pub fn reading_issue(kind: &str, value: Option<Reading>) -> Option<&'static str> {
    let value = value?;
    if kind == "yes_no" {
        return match value {
            Reading::Bool(_) => None,
            Reading::Number(v) if v == 0.0 || v == 1.0 => None,
            Reading::Number(_) => Some("A yes-or-no reading is true or false (or 1 or 0)"),
        };
    }
    if matches!(value, Reading::Bool(_)) {
        return Some(
            "metricCurrent is true or false only for a yes-or-no bar; send the reading as a number",
        );
    }
    if kind == "percentage"
        && let Reading::Number(v) = value
        && (v < 0.0 || v > 100.0)
    {
        return Some("A percentage reading is a share from 0 to 100");
    }
    None
}

#[derive(Debug, Clone, PartialEq)]
pub struct BarIssue {
    pub field: String,
    pub message: String,
}

/// The bar inputs a request may carry (bars.ts:414-422).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct BarInput {
    pub metric_kind: String,
    pub metric_unit: Option<String>,
    pub metric_direction: Option<String>,
    pub metric_target: Option<f64>,
    pub metric_low: Option<f64>,
    pub metric_high: Option<f64>,
    pub metric_current: Option<Reading>,
}

fn field_words(field: &str) -> &'static str {
    match field {
        "metricUnit" => "a unit",
        "metricDirection" => "a direction",
        "metricTarget" => "a target",
        "metricLow" => "a low bound",
        _ => "a high bound",
    }
}

fn unused_field_message(kind: &str) -> &'static str {
    match kind {
        "volume" => {
            "A volume bar has a target and a direction, not a range; use the range template for low and high bounds"
        }
        "percentage" => {
            "A percentage bar has a target and a direction, not a range or another unit (its unit is always %)"
        }
        "yes_no" => {
            "A yes-or-no bar has no unit, direction, target or range: yes is on track and no is behind"
        }
        _ => "A range bar has a low and a high bound instead of a target and a direction",
    }
}

/// Field problems for a bar (bars.ts:473-509): inputs the template
/// does not use, values outside its rules, and (with `complete`)
/// inputs it requires.
pub fn bar_issues(input: &BarInput, complete: bool) -> Vec<BarIssue> {
    let kind = input.metric_kind.as_str();
    let Some(template) = template_for(kind) else {
        return vec![BarIssue {
            field: "metricKind".to_owned(),
            message: format!("unknown metric kind: {kind}"),
        }];
    };
    let mut issues = Vec::new();
    let present = |field: &str| -> bool {
        match field {
            "metricUnit" => input.metric_unit.is_some(),
            "metricDirection" => input.metric_direction.is_some(),
            "metricTarget" => input.metric_target.is_some(),
            "metricLow" => input.metric_low.is_some(),
            "metricHigh" => input.metric_high.is_some(),
            _ => false,
        }
    };
    for field in BAR_FIELDS {
        if !present(field) {
            if complete && template.required.contains(&field) {
                issues.push(BarIssue {
                    field: field.to_owned(),
                    message: format!(
                        "A {} bar needs {} ({field})",
                        template.label.to_lowercase(),
                        field_words(field)
                    ),
                });
            }
            continue;
        }
        if field == "metricUnit" && kind == "percentage" {
            if input.metric_unit.as_deref().unwrap_or("").trim() != "%" {
                issues.push(BarIssue {
                    field: field.to_owned(),
                    message: "A percentage bar's unit is always %".to_owned(),
                });
            }
            continue;
        }
        if !template.fields.contains(&field) {
            issues.push(BarIssue {
                field: field.to_owned(),
                message: unused_field_message(kind).to_owned(),
            });
            continue;
        }
        if field == "metricUnit"
            && kind == "volume"
            && input.metric_unit.as_deref().unwrap_or("").trim() == "%"
        {
            issues.push(BarIssue {
                field: field.to_owned(),
                message: "A share belongs in the percentage template; a volume's unit cannot be %"
                    .to_owned(),
            });
        }
    }
    if kind == "percentage" && input.metric_target.is_some_and(|t| t < 0.0 || t > 100.0) {
        issues.push(BarIssue {
            field: "metricTarget".to_owned(),
            message: "A percentage target is a share from 0 to 100".to_owned(),
        });
    }
    if kind == "range"
        && let (Some(low), Some(high)) = (input.metric_low, input.metric_high)
        && high.partial_cmp(&low) != Some(std::cmp::Ordering::Greater)
    {
        issues.push(BarIssue {
            field: "metricHigh".to_owned(),
            message: "A range's high bound (metricHigh) must be above its low bound (metricLow)"
                .to_owned(),
        });
    }
    if let Some(message) = reading_issue(kind, input.metric_current) {
        issues.push(BarIssue {
            field: "metricCurrent".to_owned(),
            message: message.to_owned(),
        });
    }
    issues
}

// -- attainment and health (bars.ts:184-231) ----------------------------------

fn round4(value: f64) -> f64 {
    (value * 10_000.0).round() / 10_000.0
}

/// Volume/percentage attainment (bars.ts:184-197): `at_least` is
/// current/target floored at 0 when target > 0 else pass/fail;
/// `at_most` mirrors. Null when target or current is missing or
/// non-finite.
pub fn directional_attainment(
    direction: &str,
    target: Option<f64>,
    current: Option<f64>,
) -> Option<f64> {
    let (target, current) = (target?, current?);
    if !target.is_finite() || !current.is_finite() {
        return None;
    }
    let value = if direction == "at_most" {
        if target > 0.0 && current > 0.0 {
            target / current
        } else if current <= target {
            1.0
        } else {
            0.0
        }
    } else if target > 0.0 {
        (current / target).max(0.0)
    } else if current >= target {
        1.0
    } else {
        0.0
    };
    Some(round4(value))
}

/// A row's bar metric as status derivation reads it (svc
/// `barMetricFrom`:217-231): null when no metric name is set.
#[derive(Debug, Clone, PartialEq)]
pub struct BarMetric {
    pub kind: &'static str,
    pub name: String,
    pub unit: Option<String>,
    pub direction: Option<String>,
    pub target: Option<f64>,
    pub low: Option<f64>,
    pub high: Option<f64>,
}

/// How far a reading is toward the bar (bars.ts:207-223).
pub fn attainment(metric: &BarMetric, current: Option<f64>) -> Option<f64> {
    let current = current.filter(|v| v.is_finite())?;
    match metric.kind {
        "volume" | "percentage" => directional_attainment(
            metric.direction.as_deref().unwrap_or("at_least"),
            metric.target,
            Some(current),
        ),
        "yes_no" => Some(if current == 1.0 { 1.0 } else { 0.0 }),
        "range" => {
            let (low, high) = (metric.low?, metric.high?);
            if high.partial_cmp(&low) != Some(std::cmp::Ordering::Greater) {
                return None;
            }
            if current >= low && current <= high {
                return Some(1.0);
            }
            let distance = if current < low {
                low - current
            } else {
                current - high
            };
            Some(round4((1.0 - distance / (high - low)).max(0.0)))
        }
        _ => None,
    }
}

/// on_track >= 1, at_risk >= threshold, behind below, else
/// not_measured (bars.ts:226-231).
pub fn health_from_attainment(attainment: Option<f64>) -> &'static str {
    match attainment {
        None => "not_measured",
        Some(v) if v >= 1.0 => "on_track",
        Some(v) if v >= AT_RISK_THRESHOLD => "at_risk",
        Some(_) => "behind",
    }
}

/// Rounded to two places, with commas (TS `Intl.NumberFormat("en-US")`). Halves
/// go up by how the number is written, not by how it is stored.
fn plain_number(value: f64) -> String {
    let written = value.abs().to_string();
    let (whole, part) = written.split_once('.').unwrap_or((written.as_str(), ""));
    let part = format!("{part:0<3}");
    let digits = format!("{whole}{}", &part[..2]);
    let mut hundredths: u128 = digits.parse().unwrap_or_default();
    if part.as_bytes()[2] >= b'5' {
        hundredths += 1;
    }
    let whole = (hundredths / 100).to_string();
    let mut text = String::new();
    if value < 0.0 && hundredths > 0 {
        text.push('-');
    }
    for (at, digit) in whole.chars().enumerate() {
        if at > 0 && (whole.len() - at).is_multiple_of(3) {
            text.push(',');
        }
        text.push(digit);
    }
    let part = format!(".{:02}", hundredths % 100);
    text.push_str(part.trim_end_matches('0').trim_end_matches('.'));
    text
}

/// A value with its unit: "60%", "$1,200", "3 days" (TS
/// `formatResponsibilityMetricValue`).
fn with_unit(value: f64, unit: Option<&str>, says_word: bool) -> String {
    let text = plain_number(value);
    match unit {
        None => text,
        Some("%") => format!("{text}%"),
        Some(unit) if !unit.contains(|one: char| one.is_ascii_alphabetic()) => {
            match text.strip_prefix('-') {
                Some(text) => format!("-{unit}{text}"),
                None => format!("{unit}{text}"),
            }
        }
        Some(unit) if says_word => format!("{text} {unit}"),
        Some(_) => text,
    }
}

/// How the status is read off this bar. `None` while it is incomplete (TS
/// `responsibilityStatusRule`).
pub fn status_rule(metric: &BarMetric) -> Option<String> {
    const NEARLY: f64 = 1e-9;
    let unit = metric.unit.as_deref();
    let name = metric.name.to_lowercase();
    let says_word = unit.is_some_and(|unit| !name.contains(&unit.to_lowercase()));
    let say = |value: f64| with_unit(value, unit, says_word);
    let is_whole = metric.kind == "percentage";
    match metric.kind {
        "yes_no" => Some("On track when the answer is yes; behind when it is no".to_owned()),
        "range" => {
            let (low, high) = (metric.low?, metric.high?);
            if low >= high {
                return None;
            }
            let band = (high - low) * (1.0 - AT_RISK_THRESHOLD);
            Some(format!(
                "On track between {} and {}; at risk up to {} outside it; behind further out",
                with_unit(low, unit, false),
                say(high),
                say(band)
            ))
        }
        _ => {
            let target = metric.target?;
            let goal = say(target);
            Some(if metric.direction.as_deref() == Some("at_most") {
                if target <= 0.0 {
                    return Some(format!("On track at {goal} or less; behind above that"));
                }
                let limit = target / AT_RISK_THRESHOLD;
                let limit = if is_whole {
                    (limit + NEARLY).floor()
                } else {
                    limit
                };
                format!("On track at {goal} or less; at risk up to {}", say(limit))
            } else {
                if target <= 0.0 {
                    return Some(format!("On track at {goal} or more; behind below that"));
                }
                let floor = target * AT_RISK_THRESHOLD;
                let floor = if is_whole {
                    (floor - NEARLY).ceil()
                } else {
                    floor
                };
                format!("On track at {goal} or more; at risk from {}", say(floor))
            })
        }
    }
}

fn says_word(metric: &BarMetric) -> bool {
    let unit = metric.unit.as_deref();
    let name = metric.name.to_lowercase();
    unit.is_some_and(|unit| !name.contains(&unit.to_lowercase()))
}

/// A reading in plain words (TS `formatResponsibilityReading`).
pub fn reading_text(metric: &BarMetric, value: f64) -> String {
    match metric.kind {
        "yes_no" if value == 1.0 => "Yes".to_owned(),
        "yes_no" => "No".to_owned(),
        _ => with_unit(value, metric.unit.as_deref(), says_word(metric)),
    }
}

/// What the bar asks for. `None` while it is incomplete (TS
/// `responsibilityTargetLabel`).
pub fn target_text(metric: &BarMetric) -> Option<String> {
    let unit = metric.unit.as_deref();
    let say = |value: f64| with_unit(value, unit, says_word(metric));
    match metric.kind {
        "yes_no" => Some("Yes".to_owned()),
        "range" => Some(format!(
            "Between {} and {}",
            with_unit(metric.low?, unit, false),
            say(metric.high?)
        )),
        _ => {
            let most = metric.direction.as_deref() == Some("at_most");
            let bound = if most { "At most" } else { "At least" };
            Some(format!("{bound} {}", say(metric.target?)))
        }
    }
}

/// What the number alone says (TS `responsibilityStatusSentence`).
pub fn status_sentence(metric: Option<&BarMetric>, current: Option<f64>) -> String {
    let Some(metric) = metric else {
        return "Not measured: no metric is set".to_owned();
    };
    let name = &metric.name;
    let mut letters = name.chars();
    let label = match (letters.next(), letters.next()) {
        (_, Some(second)) if second.is_ascii_uppercase() => name.clone(),
        (Some(first), _) => format!("{}{}", first.to_lowercase(), &name[first.len_utf8()..]),
        _ => String::new(),
    };
    let unit = metric.unit.as_deref();
    let say = |value: f64| with_unit(value, unit, says_word(metric));
    match metric.kind {
        "yes_no" => match current {
            None => format!("Not measured yet: no yes-or-no reading of {label}"),
            Some(1.0) => format!("{name}: yes"),
            Some(_) => format!("{name}: no, the bar is yes"),
        },
        "range" => {
            let (Some(low), Some(high)) = (metric.low, metric.high) else {
                return format!("Not measured: {label} has no range");
            };
            let range = format!("{} to {}", with_unit(low, unit, false), say(high));
            match current {
                None => {
                    format!("Not measured yet: no reading of {label} against a range of {range}")
                }
                Some(at) if at < low => format!(
                    "{name}: {}, {} below the range of {range}",
                    say(at),
                    say(low - at)
                ),
                Some(at) if at > high => format!(
                    "{name}: {}, {} above the range of {range}",
                    say(at),
                    say(at - high)
                ),
                Some(at) => format!("{name}: {}, inside the range of {range}", say(at)),
            }
        }
        _ => {
            let Some(target) = metric.target else {
                return format!("Not measured: {label} has no target");
            };
            let goal = say(target);
            let most = metric.direction.as_deref() == Some("at_most");
            let bound = if most { "at most " } else { "" };
            let Some(at) = current else {
                return format!(
                    "Not measured yet: no reading of {label} against a target of {bound}{goal}"
                );
            };
            if most {
                return format!("{name}: {} against a target of at most {goal}", say(at));
            }
            if metric.kind == "percentage" {
                return format!("{name}: {} against a target of at least {goal}", say(at));
            }
            let head = format!("{} of {goal} {label}", with_unit(at, unit, false));
            if target <= 0.0 {
                let met = if at >= target {
                    "target met"
                } else {
                    "below target"
                };
                return format!("{head}, {met}");
            }
            let share = attainment(metric, current).unwrap_or_default();
            format!("{head}, {:.0}% of target", (share * 100.0 + 0.5).floor())
        }
    }
}

// -- row readers ---------------------------------------------------------------
// Store rows are camelCase JSON Values; metric numbers may arrive
// as f64 or as numeric strings (portable REAL), so readers coerce.

pub fn row_string(row: &Value, key: &str) -> Option<String> {
    row.get(key).and_then(Value::as_str).map(str::to_owned)
}

pub fn row_number(row: &Value, key: &str) -> Option<f64> {
    match row.get(key) {
        Some(Value::Number(n)) => n.as_f64(),
        Some(Value::String(s)) => s.trim().parse::<f64>().ok(),
        _ => None,
    }
}

pub fn bar_metric_from_row(row: &Value) -> Option<BarMetric> {
    let name = row_string(row, "metricName")?;
    let name = name.trim().to_owned();
    if name.is_empty() {
        return None;
    }
    let unit = row_string(row, "metricUnit");
    let kind = resolve_metric_kind(row_string(row, "metricKind").as_deref(), unit.as_deref());
    let uses_target = template_for(kind).is_some_and(|t| t.fields.contains(&"metricTarget"));
    let unit = match kind {
        "percentage" => Some("%".to_owned()),
        "yes_no" => None,
        _ => unit
            .as_deref()
            .map(str::trim)
            .filter(|u| !u.is_empty())
            .map(str::to_owned),
    };
    Some(BarMetric {
        kind,
        name,
        unit,
        direction: if uses_target {
            Some(row_string(row, "metricDirection").unwrap_or_else(|| "at_least".to_owned()))
        } else {
            None
        },
        target: if uses_target {
            row_number(row, "metricTarget")
        } else {
            None
        },
        low: if kind == "range" {
            row_number(row, "metricLow")
        } else {
            None
        },
        high: if kind == "range" {
            row_number(row, "metricHigh")
        } else {
            None
        },
    })
}

/// Attainment for a stored row (null metric name or reading ->
/// None, which reads as not_measured).
pub fn row_attainment(row: &Value) -> Option<f64> {
    let metric = bar_metric_from_row(row)?;
    attainment(&metric, row_number(row, "metricCurrent"))
}

/// Health for a stored row: the override wins when set.
pub fn row_health(row: &Value) -> &'static str {
    if let Some(over) = row_string(row, "healthOverride")
        && ["behind", "at_risk", "on_track"].contains(&over.as_str())
    {
        return match over.as_str() {
            "behind" => "behind",
            "at_risk" => "at_risk",
            _ => "on_track",
        };
    }
    health_from_attainment(row_attainment(row))
}

/// Whether a row carries any part of a metric (bars.ts:528-531):
/// the name, a target/bound, or a reading. Template, unit and
/// direction alone do not count.
pub fn has_metric(row: &Value) -> bool {
    row_string(row, "metricName").is_some_and(|n| !n.trim().is_empty())
        || ["metricTarget", "metricLow", "metricHigh", "metricCurrent"]
            .iter()
            .any(|k| row.get(*k).is_some_and(|v| !v.is_null()))
}

/// The bar fields a row needs before it can be active
/// (bars.ts:541-552). With `bar_optional`, a row with no metric
/// at all needs nothing.
pub fn bar_missing_for_active(row: &Value, bar_optional: bool) -> Vec<String> {
    if bar_optional && !has_metric(row) {
        return Vec::new();
    }
    let mut missing: Vec<String> = Vec::new();
    if !row_string(row, "standard").is_some_and(|s| !s.trim().is_empty()) {
        missing.push("standard".to_owned());
    }
    if !row_string(row, "metricName").is_some_and(|s| !s.trim().is_empty()) {
        missing.push("metricName".to_owned());
    }
    let kind = resolve_metric_kind(
        row_string(row, "metricKind").as_deref(),
        row_string(row, "metricUnit").as_deref(),
    );
    if let Some(template) = template_for(kind) {
        for field in template.required {
            if row.get(*field).is_none_or(Value::is_null) {
                missing.push((*field).to_owned());
            }
        }
    }
    missing
}

fn active_needs(kind: &str) -> &'static str {
    match kind {
        "volume" => "a metric name and a target",
        "percentage" => "a metric name and a target",
        "yes_no" => "a metric name (the statement that should be true)",
        _ => "a metric name and a low and a high bound",
    }
}

/// `assertCanBeActive` (svc:564-575): the 422 message a handler
/// returns when a row is becoming (or being cleared while) active
/// without a whole bar.
pub fn assert_can_be_active(row: &Value, bar_optional: bool) -> Result<(), String> {
    let missing = bar_missing_for_active(row, bar_optional);
    if missing.is_empty() {
        return Ok(());
    }
    let kind = resolve_metric_kind(
        row_string(row, "metricKind").as_deref(),
        row_string(row, "metricUnit").as_deref(),
    );
    Err(if bar_optional {
        format!(
            "A responsibility with a metric needs its bar (standard) and {} before it can be active; finish the bar or clear the metric",
            active_needs(kind)
        )
    } else {
        format!(
            "A responsibility needs its bar (standard) and {} before it can be active",
            active_needs(kind)
        )
    })
}

// -- normalization (bars.ts:780-802) ------------------------------------------

#[derive(Debug, Clone, PartialEq)]
pub struct NormalizedBar {
    pub standard: String,
    pub metric_kind: String,
    pub metric_name: String,
    pub metric_unit: Option<String>,
    pub metric_direction: Option<String>,
    pub metric_target: Option<f64>,
    pub metric_low: Option<f64>,
    pub metric_high: Option<f64>,
}

/// Normalize a bar for its template: unused inputs become null, a
/// percentage's unit is "%", volume/percentage default to
/// at_least. Input must already pass `bar_issues`.
pub fn normalize_bar(input: &NormalizedBarInput) -> NormalizedBar {
    let template = template_for(&input.metric_kind);
    let uses = |field: &str| template.is_some_and(|t| t.fields.contains(&field));
    NormalizedBar {
        standard: input.standard.trim().to_owned(),
        metric_kind: input.metric_kind.clone(),
        metric_name: input.metric_name.trim().to_owned(),
        metric_unit: if input.metric_kind == "percentage" {
            Some("%".to_owned())
        } else if uses("metricUnit") {
            input
                .metric_unit
                .as_deref()
                .map(str::trim)
                .filter(|u| !u.is_empty())
                .map(str::to_owned)
        } else {
            None
        },
        metric_direction: if uses("metricDirection") {
            Some(
                input
                    .metric_direction
                    .clone()
                    .unwrap_or_else(|| "at_least".to_owned()),
            )
        } else {
            None
        },
        metric_target: if uses("metricTarget") {
            input.metric_target
        } else {
            None
        },
        metric_low: if uses("metricLow") {
            input.metric_low
        } else {
            None
        },
        metric_high: if uses("metricHigh") {
            input.metric_high
        } else {
            None
        },
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct NormalizedBarInput {
    pub standard: String,
    pub metric_kind: String,
    pub metric_name: String,
    pub metric_unit: Option<String>,
    pub metric_direction: Option<String>,
    pub metric_target: Option<f64>,
    pub metric_low: Option<f64>,
    pub metric_high: Option<f64>,
}

// -- PATCH bar merge (svc mergeBarPatch :590-661) ------------------------------

#[derive(Debug, Clone, PartialEq)]
pub struct MergeOutcome {
    /// Effective template kind (the current kind when cleared).
    pub kind: String,
    /// Partial column set (camelCase) for the store update.
    pub set: Value,
    pub kind_changed: bool,
    pub cleared: bool,
}

fn patch_present(patch: &Value, key: &str) -> bool {
    patch.as_object().is_some_and(|o| o.contains_key(key))
}

fn patch_string(patch: &Value, key: &str) -> Option<String> {
    patch.get(key).and_then(Value::as_str).map(str::to_owned)
}

fn patch_number(patch: &Value, key: &str) -> Option<f64> {
    match patch.get(key) {
        Some(Value::Number(n)) => n.as_f64(),
        Some(Value::String(s)) => s.trim().parse::<f64>().ok(),
        _ => None,
    }
}

fn patch_reading(patch: &Value) -> Option<Reading> {
    match patch.get("metricCurrent") {
        Some(Value::Bool(b)) => Some(Reading::Bool(*b)),
        Some(Value::Number(n)) => n.as_f64().map(Reading::Number),
        _ => None,
    }
}

fn opt_f64_json(value: Option<f64>) -> Value {
    value.map_or(Value::Null, |v| json!(v))
}

/// Merge a PATCH body into the stored bar (svc:590-661), returning
/// the column set to write. Changing the template clears unused
/// inputs and the reading unless the patch sends one; with
/// `allow_clear`, a patch that only empties metric inputs leaves
/// no metric behind clears the metric entirely (even on an active
/// row). A patch touching no bar input leaves the row exactly as
/// is. Errors are the bar issues, in upstream order.
pub fn merge_bar_patch(
    existing: &Value,
    patch: &Value,
    complete: bool,
    allow_clear: bool,
) -> Result<MergeOutcome, Vec<BarIssue>> {
    let current_kind = resolve_metric_kind(
        row_string(existing, "metricKind").as_deref(),
        row_string(existing, "metricUnit").as_deref(),
    );
    let touches_bar = BAR_INPUT_KEYS.iter().any(|k| patch_present(patch, k));
    let patch_kind = patch_string(patch, "metricKind");
    let kind: &str = patch_kind.as_deref().unwrap_or(current_kind);
    let kind_changed = patch_kind.is_some() && patch_kind.as_deref() != Some(current_kind);
    let template = template_for(kind);
    let uses = |field: &str| template.is_some_and(|t| t.fields.contains(&field));

    // keep(field, sent, stored): sent wins; on a kind change an
    // input the new template does not use clears to null.
    let keep_string =
        |field: &str, sent: Option<String>, stored: Option<String>| -> Option<String> {
            if patch_present(patch, field) {
                sent
            } else if kind_changed && !uses(field) {
                None
            } else {
                stored
            }
        };
    let keep_number = |field: &str, stored: Option<f64>| -> Option<f64> {
        if patch_present(patch, field) {
            patch_number(patch, field)
        } else if kind_changed && !uses(field) {
            None
        } else {
            stored
        }
    };

    let merged_unit = keep_string(
        "metricUnit",
        patch_string(patch, "metricUnit"),
        row_string(existing, "metricUnit"),
    );
    let merged_direction = keep_string(
        "metricDirection",
        patch_string(patch, "metricDirection"),
        row_string(existing, "metricDirection"),
    );
    let merged_target = keep_number("metricTarget", row_number(existing, "metricTarget"));
    let merged_low = keep_number("metricLow", row_number(existing, "metricLow"));
    let merged_high = keep_number("metricHigh", row_number(existing, "metricHigh"));

    let reading_enum: Option<Reading> = if patch_present(patch, "metricCurrent") {
        patch_reading(patch)
    } else if kind_changed {
        None
    } else {
        row_number(existing, "metricCurrent").map(Reading::Number)
    };
    let reading_numeric = reading_enum.and_then(|r| r.as_number());

    let clearing = allow_clear
        && touches_bar
        && BAR_INPUT_KEYS
            .iter()
            .all(|k| !patch_present(patch, k) || patch.get(*k).is_some_and(Value::is_null))
        && !has_metric(&json!({
            "metricName": if patch_present(patch, "metricName") {
                patch.get("metricName").cloned().unwrap_or(Value::Null)
            } else {
                existing.get("metricName").cloned().unwrap_or(Value::Null)
            },
            "metricTarget": opt_f64_json(merged_target),
            "metricLow": opt_f64_json(merged_low),
            "metricHigh": opt_f64_json(merged_high),
            "metricCurrent": opt_f64_json(reading_numeric),
        }));
    if clearing {
        return Ok(MergeOutcome {
            kind: current_kind.to_owned(),
            set: json!({
                "metricKind": Value::Null,
                "metricName": Value::Null,
                "metricUnit": Value::Null,
                "metricDirection": Value::Null,
                "metricTarget": Value::Null,
                "metricLow": Value::Null,
                "metricHigh": Value::Null,
            }),
            kind_changed: false,
            cleared: true,
        });
    }

    if touches_bar || patch_present(patch, "metricCurrent") {
        let input = if touches_bar {
            BarInput {
                metric_kind: kind.to_owned(),
                metric_unit: merged_unit.clone(),
                metric_direction: merged_direction.clone(),
                metric_target: merged_target,
                metric_low: merged_low,
                metric_high: merged_high,
                metric_current: reading_enum,
            }
        } else {
            BarInput {
                metric_kind: kind.to_owned(),
                metric_current: patch_reading(patch),
                ..BarInput::default()
            }
        };
        let issues = bar_issues(&input, complete && touches_bar);
        if !issues.is_empty() {
            return Err(issues);
        }
    }

    if !touches_bar {
        return Ok(MergeOutcome {
            kind: kind.to_owned(),
            set: json!({}),
            kind_changed: false,
            cleared: false,
        });
    }

    let normalized = normalize_bar(&NormalizedBarInput {
        standard: "-".to_owned(),
        metric_name: if patch_present(patch, "metricName") {
            patch_string(patch, "metricName")
                .or_else(|| row_string(existing, "metricName"))
                .unwrap_or_else(|| "-".to_owned())
        } else {
            row_string(existing, "metricName").unwrap_or_else(|| "-".to_owned())
        },
        metric_kind: kind.to_owned(),
        metric_unit: merged_unit,
        metric_direction: merged_direction,
        metric_target: merged_target,
        metric_low: merged_low,
        metric_high: merged_high,
    });
    let mut set = Map::new();
    set.insert("metricKind".to_owned(), json!(kind));
    set.insert(
        "metricUnit".to_owned(),
        normalized.metric_unit.map_or(Value::Null, |v| json!(v)),
    );
    set.insert(
        "metricDirection".to_owned(),
        normalized
            .metric_direction
            .map_or(Value::Null, |v| json!(v)),
    );
    set.insert(
        "metricTarget".to_owned(),
        opt_f64_json(normalized.metric_target),
    );
    set.insert("metricLow".to_owned(), opt_f64_json(normalized.metric_low));
    set.insert(
        "metricHigh".to_owned(),
        opt_f64_json(normalized.metric_high),
    );
    if patch_present(patch, "metricName") {
        set.insert(
            "metricName".to_owned(),
            patch.get("metricName").cloned().unwrap_or(Value::Null),
        );
    }
    if kind_changed
        && !patch_present(patch, "metricCurrent")
        && existing.get("metricCurrent").is_some_and(|v| !v.is_null())
    {
        set.insert("metricCurrent".to_owned(), Value::Null);
        set.insert("metricUpdatedAt".to_owned(), Value::Null);
    }
    Ok(MergeOutcome {
        kind: kind.to_owned(),
        set: Value::Object(set),
        kind_changed,
        cleared: false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vol_input() -> BarInput {
        BarInput {
            metric_kind: "volume".to_owned(),
            metric_unit: Some("days".to_owned()),
            metric_direction: Some("at_most".to_owned()),
            metric_target: Some(2.0),
            metric_low: None,
            metric_high: None,
            metric_current: Some(Reading::Number(3.0)),
        }
    }

    #[test]
    fn a_status_is_said_in_a_sentence() {
        let bar = |kind: &'static str, unit: Option<&str>, target: Option<f64>| BarMetric {
            kind,
            name: "Notes sent".to_owned(),
            unit: unit.map(str::to_owned),
            direction: Some("at_least".to_owned()),
            target,
            low: Some(12.0),
            high: Some(24.0),
        };
        for (metric, at, says) in [
            (
                bar("volume", Some("calls"), Some(8.0)),
                Some(3.0),
                "3 of 8 calls notes sent, 38% of target",
            ),
            (
                bar("volume", None, Some(0.0)),
                Some(-1.0),
                "-1 of 0 notes sent, below target",
            ),
            (
                bar("volume", None, Some(0.0)),
                Some(2.0),
                "2 of 0 notes sent, target met",
            ),
            (
                bar("volume", None, None),
                Some(2.0),
                "Not measured: notes sent has no target",
            ),
            (
                bar("percentage", Some("%"), Some(90.0)),
                Some(45.0),
                "Notes sent: 45% against a target of at least 90%",
            ),
            (
                bar("percentage", Some("%"), Some(90.0)),
                None,
                "Not measured yet: no reading of notes sent against a target of 90%",
            ),
            (bar("yes_no", None, None), Some(1.0), "Notes sent: yes"),
            (
                bar("yes_no", None, None),
                Some(0.0),
                "Notes sent: no, the bar is yes",
            ),
            (
                bar("yes_no", None, None),
                None,
                "Not measured yet: no yes-or-no reading of notes sent",
            ),
            (
                bar("range", Some("months"), None),
                Some(10.0),
                "Notes sent: 10 months, 2 months below the range of 12 to 24 months",
            ),
            (
                bar("range", Some("months"), None),
                Some(30.5),
                "Notes sent: 30.5 months, 6.5 months above the range of 12 to 24 months",
            ),
            (
                bar("range", Some("months"), None),
                Some(12.0),
                "Notes sent: 12 months, inside the range of 12 to 24 months",
            ),
        ] {
            assert_eq!(status_sentence(Some(&metric), at), says);
        }
        let none = status_sentence(None, None);
        assert_eq!(none, "Not measured: no metric is set");
    }

    #[test]
    fn templates_match_upstream_fields_and_required() {
        let volume = template_for("volume").expect("volume");
        assert_eq!(volume.label, "Volume");
        assert_eq!(
            volume.fields,
            &["metricUnit", "metricDirection", "metricTarget"]
        );
        assert_eq!(volume.required, &["metricTarget"]);
        let pct = template_for("percentage").expect("percentage");
        assert_eq!(pct.fields, &["metricDirection", "metricTarget"]);
        assert_eq!(template_for("yes_no").expect("yes_no").fields.len(), 0);
        let range = template_for("range").expect("range");
        assert_eq!(range.required, &["metricLow", "metricHigh"]);
        assert_eq!(range.example.metric_low, Some(12.0));
    }

    #[test]
    fn resolve_kind_infers_from_percent_unit() {
        assert_eq!(resolve_metric_kind(Some("range"), Some("%")), "range");
        assert_eq!(resolve_metric_kind(None, Some("%")), "percentage");
        assert_eq!(resolve_metric_kind(None, Some("days")), "volume");
        assert_eq!(resolve_metric_kind(Some("bogus"), None), "volume");
        assert_eq!(resolve_metric_kind(None, None), "volume");
    }

    #[test]
    fn bar_issues_unused_and_complete_rules() {
        // Volume with range bounds: unused-field issues, complete or not.
        let mut input = vol_input();
        input.metric_low = Some(1.0);
        let issues = bar_issues(&input, false);
        assert_eq!(issues.len(), 1);
        assert_eq!(issues[0].field, "metricLow");

        // Complete volume without a target names the missing input.
        let mut input = vol_input();
        input.metric_target = None;
        let issues = bar_issues(&input, true);
        assert!(
            issues
                .iter()
                .any(|i| i.field == "metricTarget" && i.message.contains("needs a target"))
        );
        assert!(bar_issues(&input, false).is_empty());

        // Percentage unit must be %.
        let pct = BarInput {
            metric_kind: "percentage".to_owned(),
            metric_unit: Some("share".to_owned()),
            metric_direction: Some("at_least".to_owned()),
            metric_target: Some(90.0),
            metric_low: None,
            metric_high: None,
            metric_current: None,
        };
        let issues = bar_issues(&pct, true);
        assert!(issues.iter().any(|i| i.message.contains("always %")));

        // Volume unit cannot be %.
        let mut vol = vol_input();
        vol.metric_unit = Some("%".to_owned());
        assert!(
            bar_issues(&vol, false)
                .iter()
                .any(|i| i.field == "metricUnit")
        );

        // Range bounds must ascend.
        let range = BarInput {
            metric_kind: "range".to_owned(),
            metric_unit: Some("months".to_owned()),
            metric_direction: None,
            metric_target: None,
            metric_low: Some(24.0),
            metric_high: Some(12.0),
            metric_current: None,
        };
        assert!(
            bar_issues(&range, false)
                .iter()
                .any(|i| i.field == "metricHigh")
        );
    }

    #[test]
    fn reading_rules_per_template() {
        assert_eq!(reading_issue("yes_no", Some(Reading::Bool(true))), None);
        assert_eq!(reading_issue("yes_no", Some(Reading::Number(1.0))), None);
        assert!(reading_issue("yes_no", Some(Reading::Number(2.0))).is_some());
        assert!(reading_issue("volume", Some(Reading::Bool(true))).is_some());
        assert!(reading_issue("percentage", Some(Reading::Number(101.0))).is_some());
        assert_eq!(
            reading_issue("percentage", Some(Reading::Number(100.0))),
            None
        );
        assert_eq!(reading_issue("volume", None), None);
        assert_eq!(normalize_reading(Some(Reading::Bool(true))), Some(1.0));
        assert_eq!(normalize_reading(Some(Reading::Bool(false))), Some(0.0));
        assert_eq!(normalize_reading(None), None);
    }

    #[test]
    fn attainment_and_health_thresholds() {
        assert_eq!(
            directional_attainment("at_least", Some(20.0), Some(12.0)),
            Some(0.6)
        );
        assert_eq!(
            directional_attainment("at_least", Some(0.0), Some(0.0)),
            Some(1.0)
        );
        assert_eq!(
            directional_attainment("at_most", Some(2.0), Some(4.0)),
            Some(0.5)
        );
        assert_eq!(
            directional_attainment("at_most", Some(0.0), Some(1.0)),
            Some(0.0)
        );
        assert_eq!(directional_attainment("at_least", None, Some(1.0)), None);

        let range = BarMetric {
            kind: "range",
            name: "Runway".to_owned(),
            unit: Some("months".to_owned()),
            direction: None,
            target: None,
            low: Some(12.0),
            high: Some(24.0),
        };
        assert_eq!(attainment(&range, Some(18.0)), Some(1.0));
        // A quarter of the width (12) outside is exactly the 0.75 threshold.
        assert_eq!(attainment(&range, Some(9.0)), Some(0.75));
        assert_eq!(attainment(&range, Some(0.0)), Some(0.0));

        let yes_no = BarMetric {
            kind: "yes_no",
            name: "Sent".to_owned(),
            unit: None,
            direction: None,
            target: None,
            low: None,
            high: None,
        };
        assert_eq!(attainment(&yes_no, Some(1.0)), Some(1.0));
        assert_eq!(attainment(&yes_no, Some(0.0)), Some(0.0));

        assert_eq!(health_from_attainment(Some(1.0)), "on_track");
        assert_eq!(health_from_attainment(Some(0.75)), "at_risk");
        assert_eq!(health_from_attainment(Some(0.7499)), "behind");
        assert_eq!(health_from_attainment(None), "not_measured");
    }

    #[test]
    fn normalize_defaults_and_clears_unused() {
        let pct = normalize_bar(&NormalizedBarInput {
            standard: " Every LP hears from us. ".to_owned(),
            metric_kind: "percentage".to_owned(),
            metric_name: " contacted ".to_owned(),
            metric_unit: Some("share".to_owned()),
            metric_direction: None,
            metric_target: Some(90.0),
            metric_low: Some(1.0),
            metric_high: Some(2.0),
        });
        assert_eq!(pct.metric_unit.as_deref(), Some("%"));
        assert_eq!(pct.metric_direction.as_deref(), Some("at_least"));
        assert_eq!(pct.metric_low, None);

        let yes_no = normalize_bar(&NormalizedBarInput {
            standard: "Board pack sent.".to_owned(),
            metric_kind: "yes_no".to_owned(),
            metric_name: "Board pack sent".to_owned(),
            metric_unit: Some("x".to_owned()),
            metric_direction: Some("at_least".to_owned()),
            metric_target: Some(3.0),
            metric_low: None,
            metric_high: None,
        });
        assert_eq!(yes_no.metric_unit, None);
        assert_eq!(yes_no.metric_target, None);
    }

    #[test]
    fn missing_for_active_bar_optional_semantics() {
        let empty = json!({"standard": null, "metricName": null});
        assert!(bar_missing_for_active(&empty, true).is_empty());
        // Upstream: volume is the resolved kind, so its required
        // target is missing too.
        assert_eq!(
            bar_missing_for_active(&empty, false),
            vec!["standard", "metricName", "metricTarget"]
        );

        // Any part of a metric still needs the whole bar.
        let partial = json!({"standard": "S", "metricName": "M", "metricKind": "volume"});
        assert_eq!(bar_missing_for_active(&partial, true), vec!["metricTarget"]);
        assert!(assert_can_be_active(&partial, true).is_err());

        let whole = json!({
            "standard": "S", "metricName": "M", "metricKind": "volume", "metricTarget": 3.0
        });
        assert!(assert_can_be_active(&whole, true).is_ok());
        assert!(has_metric(&whole));
        assert!(!has_metric(
            &json!({"metricKind": "volume", "metricDirection": "at_least"})
        ));
    }

    #[test]
    fn merge_kind_change_clears_unused_and_reading() {
        let existing = json!({
            "metricKind": "range", "metricName": "Runway", "metricUnit": "months",
            "metricDirection": null, "metricTarget": null,
            "metricLow": 12.0, "metricHigh": 24.0, "metricCurrent": 18.0,
        });
        let patch = json!({"metricKind": "volume", "metricTarget": 20.0});
        let merged = merge_bar_patch(&existing, &patch, false, true).expect("merge");
        assert!(merged.kind_changed);
        assert_eq!(merged.set["metricKind"], json!("volume"));
        // Range bounds unused by volume clear; the reading clears too.
        assert_eq!(merged.set["metricLow"], Value::Null);
        assert_eq!(merged.set["metricHigh"], Value::Null);
        assert_eq!(merged.set["metricCurrent"], Value::Null);
        assert_eq!(merged.set["metricUpdatedAt"], Value::Null);
        // Unit carries over (volume uses it), direction defaults via normalize.
        assert_eq!(merged.set["metricUnit"], json!("months"));
        assert_eq!(merged.set["metricDirection"], json!("at_least"));
    }

    #[test]
    fn merge_clearing_and_untouched_and_reading_only() {
        let existing = json!({
            "metricKind": "volume", "metricName": "Tickets", "metricUnit": "days",
            "metricDirection": "at_most", "metricTarget": 2.0,
            "metricLow": null, "metricHigh": null, "metricCurrent": 3.0,
        });
        // Clearing: every bar key null/absent (reading included)
        // and no metric left.
        let patch = json!({"metricName": null, "metricTarget": null, "metricUnit": null, "metricDirection": null, "metricCurrent": null});
        let merged = merge_bar_patch(&existing, &patch, true, true).expect("clearing merge");
        assert!(merged.cleared);
        assert_eq!(merged.set["metricName"], Value::Null);
        assert_eq!(merged.kind, "volume");

        // Untouched bar: empty set, no issues even when complete.
        let merged =
            merge_bar_patch(&existing, &json!({"title": "New"}), true, true).expect("untouched");
        assert_eq!(merged.set, json!({}));
        assert!(!merged.kind_changed && !merged.cleared);

        // Reading-only: checks only the reading (bool on volume fails).
        let bad = merge_bar_patch(&existing, &json!({"metricCurrent": true}), true, true);
        assert!(bad.is_err());
        let ok = merge_bar_patch(&existing, &json!({"metricCurrent": 5.0}), true, true)
            .expect("reading");
        assert_eq!(ok.set, json!({}));

        // Complete touch without target fails.
        let incomplete = merge_bar_patch(&existing, &json!({"metricUnit": "hours"}), true, true);
        // Existing target remains, so this stays valid.
        assert!(incomplete.is_ok(), "{incomplete:?}");
        let bare = json!({"metricKind": null, "metricName": null, "metricTarget": null, "metricUnit": null, "metricDirection": null, "metricLow": null, "metricHigh": null});
        let rowless = json!({"metricKind": null, "metricName": null});
        let failed = merge_bar_patch(&rowless, &bare, true, false);
        assert!(failed.is_err());
    }

    #[test]
    fn numbers_and_rules_read_as_upstream_says_them() {
        for (value, said) in [
            (0.0, "0"),
            (-0.001, "0"),
            (1.005, "1.01"),
            (2.0 / 0.75, "2.67"),
            (1234.5, "1,234.5"),
            (-1_234_567.0, "-1,234,567"),
            (999.999, "1,000"),
            (1e15, "1,000,000,000,000,000"),
        ] {
            assert_eq!(plain_number(value), said);
        }
        assert_eq!(with_unit(-1200.0, Some("$"), true), "-$1,200");
        let rule = |row: Value| status_rule(&bar_metric_from_row(&row).unwrap());
        let said = [
            (
                json!({ "metricName": "Sent", "metricKind": "percentage", "metricTarget": 90 }),
                "On track at 90% or more; at risk from 68%",
            ),
            (
                json!({ "metricName": "Reply", "metricUnit": "days", "metricTarget": 2,
                    "metricDirection": "at_most" }),
                "On track at 2 days or less; at risk up to 2.67 days",
            ),
            (
                json!({ "metricName": "Money", "metricKind": "range", "metricUnit": "months",
                    "metricLow": 12, "metricHigh": 24 }),
                "On track between 12 and 24 months; at risk up to 3 months outside it; behind further out",
            ),
            (
                json!({ "metricName": "Bugs", "metricTarget": 0, "metricDirection": "at_most" }),
                "On track at 0 or less; behind above that",
            ),
            (
                json!({ "metricName": "Sent", "metricKind": "yes_no" }),
                "On track when the answer is yes; behind when it is no",
            ),
        ];
        for (row, text) in said {
            assert_eq!(rule(row).as_deref(), Some(text));
        }
        assert_eq!(rule(json!({ "metricName": "Bare" })), None);
    }
}
