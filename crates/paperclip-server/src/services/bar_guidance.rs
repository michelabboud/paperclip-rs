//! What an agent is told in a conversation about a bar (W4-26; TS
//! `services/responsibility-bar-guidance.ts`).

use std::fmt::Write;

use paperclip_db::bar_talks::Talk;
use paperclip_db::{Store, StoreError};
use paperclip_domain::HeartbeatRun;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::responsibility_bars::{self as bars, BAR_TEMPLATES, BarTemplate};
use crate::services::dashboard_guidance::{person_name, told_answers};
use crate::services::trust_preset::agent_has_standard_trust;

/// So many earlier proposals are told of.
const PROPOSALS: i64 = 3;

/// The guidance for a run on this task, when that is a conversation about a
/// bar that its agent holds.
pub(crate) async fn for_run(
    store: &Store,
    run: &HeartbeatRun,
    issue: Uuid,
) -> Result<Option<String>, StoreError> {
    let talk = store.bar_talk(issue).await?;
    let Some(talk) = talk.filter(|talk| talk.agent == Some(run.agent_id)) else {
        return Ok(None);
    };
    let settings = store.get_instance_settings().await?;
    if settings["experimental"]["enableResponsibilities"] != true {
        return Ok(None);
    }
    // It could not propose either.
    if !agent_has_standard_trust(store, run.company_id, run.agent_id, Some(run.id)).await? {
        return Ok(None);
    }
    let row = match store.get_responsibility(talk.responsibility).await {
        Ok(row) => row,
        Err(StoreError::NotFound(_)) => return Ok(None),
        Err(err) => return Err(err),
    };
    let owner = row["ownerUserId"].as_str().unwrap_or_default();
    let area = match row["areaId"].as_str().and_then(|id| id.parse().ok()) {
        Some(area) => {
            let area = store.get_responsibility_area_in_company(talk.company, owner, area);
            area.await?
                .and_then(|area| Some(area["title"].as_str()?.to_owned()))
        }
        None => None,
    };
    let runs_it = match row["runByAgentId"].as_str() {
        Some(agent) => store.agent_name(agent).await?,
        None => None,
    };
    let mut beside = Vec::new();
    for (metric, readings) in store.responsibility_metrics(talk.responsibility).await? {
        if metric.position == 0 {
            continue;
        }
        let latest = readings.last().map(|one| {
            let value = one["value"].as_f64().unwrap_or_default();
            let unit = match metric.unit.as_deref() {
                Some("%") => "%".to_owned(),
                Some(unit) => format!(" {unit}"),
                None => String::new(),
            };
            let at = one["recordedAt"].as_str().unwrap_or_default();
            format!("latest {value}{unit} on {}", at.get(..10).unwrap_or(at))
        });
        let about = metric.description.map(|text| format!(": {text}"));
        beside.push(format!(
            "  - {} ({}){}; {}",
            metric.title,
            metric.display,
            about.unwrap_or_default(),
            latest.unwrap_or_else(|| "no reading yet".to_owned())
        ));
    }
    let cards = store.bar_proposals(&talk, PROPOSALS).await?;
    let about = About {
        row: &row,
        area,
        person: person_name(store, owner).await?,
        runs_it,
        beside,
        proposals: cards.iter().map(told_of).collect(),
    };
    let mut text = about.guidance(&talk);
    text.push_str(&told_answers(store, talk.id).await?);
    Ok(Some(text))
}

/// An earlier proposal, in a line.
fn told_of((payload, status, result): &(Value, String, Value)) -> String {
    let said = |value: &Value| value.as_str().unwrap_or_default().to_owned();
    let dropped: Vec<String> = result["droppedMetrics"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|title| format!("\"{}\"", said(title)))
        .collect();
    let state = match (status.as_str(), result["outcome"].as_str()) {
        ("pending", _) => "waiting for the person".to_owned(),
        (_, Some("declined")) => "the person said it is not right".to_owned(),
        (_, Some("replaced")) => "replaced by a later proposal".to_owned(),
        (_, Some("accepted")) if !dropped.is_empty() => format!(
            "accepted and applied without {} (the person dropped it)",
            dropped.join(" and ")
        ),
        (_, Some("accepted")) => "accepted and applied".to_owned(),
        _ => "closed".to_owned(),
    };
    format!(
        "- \"{}\" ({}: {}): {state}",
        said(&payload["bar"]["standard"]),
        said(&payload["templateLabel"]),
        said(&payload["targetLabel"])
    )
}

/// The bar of a responsibility in one line.
fn bar_of(row: &Value) -> Option<String> {
    let standard = row["standard"].as_str().map(str::trim);
    let standard = standard.filter(|text| !text.is_empty());
    let mut parts: Vec<String> = Vec::new();
    parts.extend(standard.map(|text| format!("\"{text}\"")));
    if let Some(metric) = bars::bar_metric_from_row(row) {
        let label = bars::template_for(metric.kind).map_or("", |template| template.label);
        let target = bars::target_text(&metric);
        let target = target.map(|target| format!(" ({})", target.to_lowercase()));
        let target = target.unwrap_or_default();
        parts.push(format!("{label}: {}{target}", metric.name));
        parts.push(match bars::row_number(row, "metricCurrent") {
            Some(value) => format!("reading {}", bars::reading_text(&metric, value)),
            None => "no reading yet".to_owned(),
        });
    }
    (!parts.is_empty()).then(|| parts.join("; "))
}

struct About<'a> {
    row: &'a Value,
    area: Option<String>,
    person: Option<String>,
    runs_it: Option<String>,
    /// The metrics beside the bar's own, a line each.
    beside: Vec<String>,
    /// The newest first, a line each.
    proposals: Vec<String>,
}

const HOW: &str = r#"How to hold the conversation:
1. Open with one or two sentences saying what you understand this responsibility to be and what matters about it.
2. Ask at most three short questions, only what you cannot work out yourself, in one questions card (an ask_user_questions interaction) with continuationPolicy wake_assignee. Prefer choices the person can tap over free text. Do not ask them to pick a template or a chart; that is your call.
3. Propose the bar, with its metric set, in the call below. Then post one short line saying the proposal is ready, and mark this task done. The card stays open for the person after the task is done.
4. If the person says the proposal is not right, or replies, you are woken here: ask what to change, or propose again. A new proposal replaces the waiting one, so there is only ever one.

Templates (pick the one that fits):"#;

const WHAT_IS_GOOD: &str = r#"What makes a good bar:
- Observable: someone can read today's value from a system or a simple count, without asking how anyone feels. A bar nobody can read goes stale.
- Moves with the work: the projects, tasks and routines under it can move it within weeks.
- A level to hold, not a finish line: the responsibility is ongoing, so the bar is a standard that stays true. A one-off result belongs to a project.
- A target they would recognise: anchor it to what you know (today's level, or a common standard for the role); when it is your guess, keep it round and modest.
- standard is one plain sentence saying what good looks like; metricName names exactly what is measured (for yes_no, the statement that should be true).
- Set metricCurrent only for a reading you counted from real evidence, and say how in currentEvidence. Otherwise leave both out; the bar shows as not measured until someone reports a reading.

The metric set: the bar's own metric is the primary one; you may add up to 2 supporting metrics, so the page shows up to three that track this responsibility's health. Give the person something to start with, but only metrics worth watching:
- A good supporting metric explains movement in the primary one (a leading signal or a driver of it), or catches a failure the primary one would miss (quality slipping while the count holds, work piling up behind it).
- Prefer something an agent can actually observe and record from a system or a simple count, week after week. Someone has to keep it current.
- Do not propose a chart of something that has no history and will not get any: a line or bars need readings over time. A one-off fact belongs in the bar's sentence or a task, not a metric.
- Each metric measures something different from the primary and from each other. Two strong metrics beat three weak ones; zero is fine.
Which display fits which data (primaryDisplay for the bar's own metric, display for each supporting one):
- number (Large number): a current count or amount that matters as it stands (open escalations, cash on hand); shows the target beside it.
- percent (Percentage): a share from 0 to 100 against a target (replies within a day); its unit is always %.
- line (Line over time): a level read again and again where the trend matters (response time, pipeline value); draws the target as a reference line.
- bar (Bars per week): something counted per week (meetings booked, tickets closed); each reading is one week's total.
- A yes_no bar's own metric is always a number; a percentage bar's can be a percent, line, bar or number; volume and range can be a number, line or bar.
The page shows every metric as one of five visualizations, by these names, and nothing else; the person never fills in a chart. Choose from them:
- Number (display number): a large value against its target. Fits a count or amount that matters as it stands.
- Percent (display percent): a ring filling toward a target share. Fits a share from 0 to 100.
- Yes / No (a yes_no bar's own metric): a single state, true or not yet. Fits something that either holds or does not.
- Trend (display line): a line over time with the target line. Fits a level read again and again, where the direction matters.
- Per week (display bar): one bar per week with the target line. Fits something counted per week.
- A range bar's own metric shows as Trend or Number, with its band; do not give it primaryDisplay bar.
- Propose at most three visualizations in all (the bar's own and up to two supporting). Prefer fewer when fewer tell the story: the bar's own alone is a good proposal.
- On the proposal the person sees each visualization exactly as it will look, and may drop any supporting one before accepting (the bar's own always stays). Later they can switch any of them between the forms its data allows, or remove a supporting one. So pick the form that fits best and never ask them to choose a chart; if they dropped one, do not propose it again unless they ask.
Each supporting metric: { title, description (one line on how it is measured), display, optional unit, optional target with direction (at_least or at_most), optional readings [{ value, recordedAt (ISO time) }] with readingsEvidence saying how you counted them }. Give starting readings only from real evidence (records you can see), never estimates. Sending metrics (even []) replaces the supporting metrics when the person accepts; leave metrics out to keep the ones it has.
After the person accepts, the agents working under the responsibility record new readings with POST /api/responsibilities/{responsibilityId}/metrics/{metricId}/readings and { value } (metricId is primary for the bar's own metric)."#;

const WITH_METRICS: &str = r#"{"standard":"Every prospective LP hears from us at least every two weeks.","metricKind":"percentage","metricName":"Prospective LPs contacted in the last 14 days","metricDirection":"at_least","metricTarget":90,"primaryDisplay":"line","metrics":[{"title":"Intro meetings booked per week","description":"Calendar events with a prospective LP booked that week, from the shared calendar","display":"bar","target":3,"direction":"at_least"},{"title":"LP emails answered within a day","description":"Share of inbound LP emails with a reply within 24 hours, counted each Friday","display":"percent","target":90}]}"#;

const ANSWERS: &str = "201 shows the card in this conversation. 422 says what is wrong with the bar: fix it and send \
     again. 409 means this conversation was cancelled or the responsibility was closed, and 404 \
     that the feature is off: say so and stop. Use plain words with the person: responsibility, \
     bar, task; never issue, interaction or field names.";

/// The example of a template as the call takes it.
fn example_of(template: &BarTemplate) -> Value {
    let example = &template.example;
    // Whole numbers without a fraction.
    let number = |value: f64| value.to_string().parse::<Value>().unwrap_or_default();
    let mut body = json!({
        "metricKind": template.kind,
        "standard": example.standard,
        "metricName": example.metric_name,
    });
    let texts = [
        ("metricUnit", example.metric_unit),
        ("metricDirection", example.metric_direction),
    ];
    for (key, text) in texts {
        if let Some(text) = text {
            body[key] = json!(text);
        }
    }
    let numbers = [
        ("metricTarget", example.metric_target),
        ("metricLow", example.metric_low),
        ("metricHigh", example.metric_high),
        ("metricCurrent", example.metric_current),
    ];
    for (key, value) in numbers {
        if let Some(value) = value {
            body[key] = number(value);
        }
    }
    body
}

impl About<'_> {
    fn guidance(&self, talk: &Talk) -> String {
        let person = self.person.as_deref().unwrap_or("the person");
        let row = self.row;
        let said = |key: &str| row[key].as_str().map(str::trim).unwrap_or_default();
        let mut text = String::new();
        // Writing to a string does not fail.
        let mut line = |line: &str| {
            let _ = writeln!(text, "{line}");
        };
        line(&format!(
            "This task is a conversation with {person} about how success should be measured for \
             one of their responsibilities. End it with one proposed bar they can accept with one \
             tap. You never apply a bar yourself: only the person can, by accepting your \
             proposal.\n\nThe responsibility:\n- Title: {}",
            said("title")
        ));
        if let Some(area) = &self.area {
            line(&format!("- Area: {area}"));
        }
        if !said("description").is_empty() {
            line(&format!("- What it covers: {}", said("description")));
        }
        line(match said("status") {
            "active" => "- Status: confirmed",
            _ => "- Status: still proposed",
        });
        let bar = bar_of(row).unwrap_or_else(|| "none yet".to_owned());
        line(&format!("- Bar today: {bar}"));
        if let Some(agent) = &self.runs_it {
            line(&format!("- Run by: {agent}"));
        }
        line(match self.beside.is_empty() {
            false => "- Supporting metrics today:",
            true => {
                "- Supporting metrics today: none chosen (the page shows starter metrics computed \
                 from the work)"
            }
        });
        for metric in &self.beside {
            line(metric);
        }
        if !self.proposals.is_empty() {
            line("\nYour proposals in this conversation, newest first:");
        }
        for proposal in &self.proposals {
            line(proposal);
        }
        line(&format!("\n{HOW}"));
        for template in &BAR_TEMPLATES {
            let fields = match template.fields.is_empty() {
                true => "No target, unit or direction".to_owned(),
                false => format!("Fields: {}", template.fields.join(", ")),
            };
            line(&format!(
                "- {} ({}): {} {} {fields}. metricCurrent is {}.",
                template.kind,
                template.label,
                template.summary,
                template.when_it_fits,
                template.reading_help
            ));
        }
        line(&format!(
            "\n{WHAT_IS_GOOD}\n\nThe call:\nPOST /api/issues/{}/bar-proposals with {{ standard, \
             metricKind, metricName, the template's fields, optional metricCurrent and \
             currentEvidence, optional primaryDisplay, optional metrics (supporting metrics), \
             optional message (one plain sentence to the person) }}. Examples:",
            talk.id
        ));
        for template in &BAR_TEMPLATES {
            line(&format!("- {}", example_of(template)));
        }
        line(&format!("- With a metric set: {WITH_METRICS}\n{ANSWERS}"));
        text.truncate(text.trim_end().len());
        text
    }
}

/// The bodies that the guidance shows as examples.
#[cfg(test)]
pub(crate) fn examples() -> Vec<Value> {
    let with_metrics = serde_json::from_str(WITH_METRICS);
    let each = BAR_TEMPLATES.iter().map(example_of);
    each.chain(with_metrics).collect()
}
