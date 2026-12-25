//! What an agent is told in a conversation about a dashboard (W4-22; TS
//! `services/responsibility-dashboard-guidance.ts` and
//! `responsibility-dashboard-interview.ts`).

use std::collections::HashSet;
use std::fmt::Write;

use paperclip_db::dashboard_talks::{Dashboard, HeldDuty, Mode, Talk};
use paperclip_db::{Store, StoreError};
use serde_json::{Value, json};
use uuid::Uuid;

/// So many earlier proposals are told of.
const PROPOSALS: i64 = 3;
/// The answers of so many cards are told of.
const ANSWERS: i64 = 5;
/// So much of a typed answer is told, in characters.
const MOST_ANSWER: usize = 4_000;
/// So many areas are told of that hold nothing.
const OTHER_AREAS: usize = 40;

/// The interview that a first conversation opens with. The guidance names
/// what it asks, so change both.
pub(crate) fn interview() -> Value {
    let option = |(id, label): &(&str, &str)| match *id {
        "other" => json!({ "id": id, "label": label, "freeText": true }),
        _ => json!({ "id": id, "label": label }),
    };
    let options = |all: &[(&str, &str)]| -> Vec<Value> { all.iter().map(option).collect() };
    json!({
        "version": 1,
        "title": "A few quick questions",
        "submitLabel": "Send answers",
        "supersedeOnUserComment": true,
        "questions": [
            {
                "id": "role",
                "prompt": "Which best describes your role?",
                "selectionMode": "single",
                "required": true,
                "options": options(&[
                    ("founder", "Founder or CEO"),
                    ("executive", "Executive or head of a function"),
                    ("manager", "Team lead or manager"),
                    ("investor", "Investor or fund partner"),
                    ("independent", "Independent professional or consultant"),
                    ("other", "Something else"),
                ]),
            },
            {
                "id": "areas",
                "prompt": "What do you care about at work? Pick all that apply.",
                "helpText": "I'll draft what you own in each. You can change or drop any of it.",
                "selectionMode": "multi",
                "required": true,
                "options": options(&[
                    ("fundraising", "Fundraising and investors"),
                    ("finance", "Finance and admin"),
                    ("customers", "Sales and customers"),
                    ("product", "Product and engineering"),
                    ("people", "People and hiring"),
                    ("operations", "Operations"),
                    ("marketing", "Marketing and community"),
                    ("portfolio", "Investments and portfolio"),
                    ("other", "Something else"),
                ]),
            },
            {
                "id": "behind",
                "prompt": "Where are you most behind right now?",
                "selectionMode": "single",
                "required": false,
                "options": options(&[
                    ("replies", "Replies and follow-ups I owe"),
                    ("deadline", "A deadline or deliverable"),
                    ("number", "A number I'm trying to hit"),
                    ("planning", "Planning and priorities"),
                    ("hiring", "Hiring"),
                    ("nothing", "Nothing in particular"),
                    ("other", "Something specific"),
                ]),
            },
            {
                "id": "avoid",
                "prompt": "Is there anything I should stay out of?",
                "selectionMode": "single",
                "required": false,
                "options": options(&[
                    ("nothing", "No, anything I connect is fine"),
                    ("other", "Yes, stay out of this"),
                ]),
            },
            // Asked last, with "no" first: no answer means no.
            {
                "id": "research-consent",
                "prompt": "Can I look you up on the public web to learn about your work?",
                "helpText": "I'd search your name and work email on public pages only, such as your company site and public profiles. Nothing behind a login, and no people-search sites.",
                "selectionMode": "single",
                "required": false,
                "options": options(&[
                    ("no", "No, just use my answers"),
                    ("yes", "Yes, look me up"),
                ]),
            },
        ],
    })
}

/// The guidance for a run of `agent` on this task, when that is a conversation
/// about a dashboard that it holds.
pub(crate) async fn for_run(
    store: &Store,
    agent: Uuid,
    issue: Uuid,
) -> Result<Option<String>, StoreError> {
    let talk = store.dashboard_talk(issue).await?;
    let Some(talk) = talk.filter(|talk| talk.agent == Some(agent)) else {
        return Ok(None);
    };
    let settings = store.get_instance_settings().await?;
    if settings["experimental"]["enableResponsibilities"] != true {
        return Ok(None);
    }
    let name = person_name(store, &talk.owner).await?;
    let dashboard = store.dashboard_now(talk.company, &talk.owner).await?;
    let proposals = store.dashboard_proposals(&talk, PROPOSALS).await?;
    let told = proposals
        .iter()
        .map(|(changes, status, result)| (*changes, state_of(status, result)));
    let told: Vec<_> = told.collect();
    let mut text = guidance(&talk, name.as_deref(), &dashboard, &told);
    text.push_str(&told_answers(store, talk.id).await?);
    Ok(Some(text))
}

/// The name of a person, if they have one.
pub(crate) async fn person_name(store: &Store, id: &str) -> Result<Option<String>, StoreError> {
    let Some(person) = Uuid::parse_str(id).ok().filter(|id| !id.is_nil()) else {
        return Ok(None);
    };
    match store.get_user(person).await {
        Ok(user) => Ok(Some(user.name.trim().to_owned()).filter(|name| !name.is_empty())),
        Err(StoreError::NotFound(_)) => Ok(None),
        Err(err) => Err(err),
    }
}

/// What the person answered on the cards of a conversation, to add to what
/// its agent is told.
pub(crate) async fn told_answers(store: &Store, issue: Uuid) -> Result<String, StoreError> {
    let answered = store.answered_questions(issue, ANSWERS).await?;
    let answers: Vec<String> = answered
        .iter()
        .flat_map(|(asked, got)| answers_of(asked, got))
        .collect();
    if answers.is_empty() {
        return Ok(String::new());
    }
    let answers = answers.join("\n");
    Ok(format!(
        "\n\nWhat they answered so far, the newest first:\n{answers}"
    ))
}

fn shortened(text: &str) -> String {
    match text.char_indices().nth(MOST_ANSWER) {
        Some((end, _)) => format!("{} (shortened)", &text[..end]),
        None => text.to_owned(),
    }
}

/// Each question of a card with its answer, a line each.
fn answers_of(asked: &Value, got: &Value) -> Vec<String> {
    let list = |value: &Value| value.as_array().cloned().unwrap_or_default();
    let answers = list(&got["answers"]);
    let line = |question: &Value| {
        let answer = answers
            .iter()
            .find(|answer| answer["questionId"] == question["id"])?;
        let options = list(&question["options"]);
        let label = |id: &Value| {
            let option = options.iter().find(|option| option["id"] == *id);
            let label = option.map_or(id, |option| &option["label"]);
            label.as_str().unwrap_or_default().to_owned()
        };
        let mut said: Vec<String> = list(&answer["optionIds"]).iter().map(label).collect();
        let typed = answer["otherText"].as_str().unwrap_or_default();
        let typed: Vec<&str> = typed.split_whitespace().collect();
        if !typed.is_empty() {
            said.push(shortened(&typed.join(" ")));
        }
        if said.is_empty() {
            said.push("No answer".to_owned());
        }
        let prompt = question["prompt"].as_str().unwrap_or_default();
        Some(format!("- {prompt} {}", said.join(", ")))
    };
    let mut lines: Vec<String> = list(&asked["questions"]).iter().filter_map(line).collect();
    if let Some(summary) = got["summaryMarkdown"].as_str().map(str::trim)
        && !summary.is_empty()
    {
        lines.push(format!("- They added: {}", shortened(summary)));
    }
    lines
}

fn state_of(status: &str, result: &Value) -> String {
    let dropped = result["dropped"].as_array().map_or(0, Vec::len);
    match (status, result["outcome"].as_str()) {
        ("pending", _) => "waiting for the person".to_owned(),
        (_, Some("declined")) => "the person said it is not right".to_owned(),
        (_, Some("replaced")) => "replaced by a later proposal".to_owned(),
        (_, Some("accepted")) if dropped > 0 => {
            format!("applied without {} the person dropped", changes_of(dropped))
        }
        (_, Some("accepted")) => "applied".to_owned(),
        _ => "closed".to_owned(),
    }
}

fn changes_of(number: usize) -> String {
    match number {
        1 => "1 change".to_owned(),
        _ => format!("{number} changes"),
    }
}

const WHAT_IT_IS: &str = r#"What a dashboard is made of (reason from this, not only from the rules):
- An area is a noun for something the person cares about: "Fundraising", "Customers", "Hiring". An area belongs to this person and groups their responsibilities.
- A responsibility is something this person owns and answers for, on an ongoing basis. Write it as one sentence saying what must be true and stay true: "Every prospective LP hears from us at least every two weeks." "Customers get a reply within one working day." If it can be finished, it is a task or a project, not a responsibility: "Send the deck to two LPs" is a task, and "Close Fund VI" is a project that serves a responsibility.
- Each responsibility passes three tests. Ongoing: it still makes sense after the current project ships. Theirs: they answer for it, not just take part in it (attending a meeting series is not owning it; running it is). In their words: the words their answers, mail subjects and calendar titles use, not job-description words.
- Keep it small. A person can hold perhaps five to seven areas in their head, and one to three responsibilities under each is plenty. A few that are right beat a full list: every line is something they will look at every day, and a list that is mostly wrong teaches them to ignore it. Each sentence is at most 200 characters.
- Reuse an area that they already have under a close name ("Recruiting" when they said "Hiring") instead of adding a near-duplicate.
- Never propose removing something without saying why in its reason. Removing is gentle (a responsibility is let go and an area archived; everything filed under them is kept and can come back), but the person decides, and they need your reason to decide.
- Do not argue with something they removed, dropped from a proposal or said no to, and do not propose it again under another name unless they ask."#;

const CREATE: &str = r#"How to hold the conversation (create):
1. The conversation opens with a short interview card: their role, what they care about, where they are most behind, anything to stay out of, and whether you may look them up on the public web. Wait for their answers; you are woken when they answer or reply. If there is no such card, post one questions card with those questions (an ask_user_questions interaction) with continuationPolicy wake_assignee, and ask the lookup question last with "No" as the first choice.
2. Before you draft, read what the organization already contains: its projects, tasks and routines (GET /api/companies/{company}/issues, /projects and /routines), the areas above, and the data of any connected account you can read (mail, calendar, code hosting, team chat). Look for standing duties, recurring meetings they run, threads they own and promises with dates. Read, never act: never send, reply, accept, decline, archive, label, edit or delete anything in their accounts. Stay out of anything they named under "stay out of". Say in one line which accounts you could read and which you could not.
3. Looking them up on the public web: only when they answered "Yes, look me up" to the lookup question. No answer, or "No", means no: do not search for them at all, and do not ask again. When it is yes: only this person; public pages only, nothing behind a login; no people-search or data-broker sites, paid lookups, background checks or breach data; only work facts (role, organisation, what they are publicly responsible for); never record a home address, phone number, date of birth, or anything about health, religion, sexuality or politics; at most about 15 searches and page fetches. If two people could be them and you cannot tell which, use neither.
4. Draft a first dashboard. Areas: one for each thing they said they care about, named as a noun in their words, plus one only when the evidence shows something large they did not pick. Under each, the few responsibilities you believe are theirs, each one sentence of what must be true; where they said they are behind is likely one of them. Leave out an area you cannot draft anything for, and say so in one line.
5. Propose it with the call below: add_area for each new area, then add_responsibility under it by its ref; file under an existing area by its areaId. Give a reason wherever it is not obvious from their answers (what you saw that makes it theirs). Then post one short line saying the proposal is ready, and mark this task done. The card stays open for them after the task is done.
6. If they say it is not right, or reply, you are woken here: ask what to change, or propose again. A new proposal replaces the waiting one, so there is only ever one."#;

const EDIT: &str = r#"How to hold the conversation (edit):
1. Open with one or two sentences on what you see in the dashboard above. Unless they already said what they want, ask what they want changed, in one questions card with at most three short questions they can tap to answer (an ask_user_questions interaction) and continuationPolicy wake_assignee.
2. You may also suggest changes from what you have seen in the work: projects, tasks and routines that serve no responsibility, a responsibility nothing happens under, two that say the same thing, one worded as a task that can be finished, an area with too much or nothing in it. Read, never act. Look them up on the public web only if they ask you to in this conversation.
3. Propose with the call below. Keep it small: only what they asked for and what you can justify; leave everything else as it is.
4. Then post one short line saying the proposal is ready, and mark this task done. The card stays open for them after the task is done. If they say it is not right, or reply, you are woken here: ask what to change, or propose again. A new proposal replaces the waiting one."#;

const CHANGES: &str = r#"The changes, as an ordered list (each may carry a one-line reason; removals must):
- { op: "add_area", ref, name }: ref is your own short key for the new area, used by later changes in the same list.
- { op: "rename_area", areaId, name }
- { op: "remove_area", areaId, reason }: archives it and lets go of this person's responsibilities still in it (move any worth keeping).
- { op: "add_responsibility", areaId or areaRef, sentence }: one sentence of what must be true.
- { op: "reword_responsibility", responsibilityId, sentence }
- { op: "move_responsibility", responsibilityId, areaId or areaRef }
- { op: "remove_responsibility", responsibilityId, reason }: it is let go, not deleted.
The person sees the changes grouped by area, each with your reason, and may drop any of them before accepting (dropping a new area drops what you filed under it). Every change they accept is saved as a version they can go back to."#;

const CREATE_EXAMPLE: &str = r#"{"message":"Here is a first dashboard from your answers and what I found in your calendar and mail.","changes":[{"op":"add_area","ref":"fundraising","name":"Fundraising"},{"op":"add_responsibility","areaRef":"fundraising","sentence":"Every prospective LP hears from us at least every two weeks.","reason":"You run the weekly fundraising sync and have 14 open LP threads."},{"op":"add_area","ref":"portfolio","name":"Portfolio"},{"op":"add_responsibility","areaRef":"portfolio","sentence":"Every portfolio company gets its quarterly update on time."}]}"#;

const EDIT_EXAMPLE: &str = r#"{"message":"Two small changes from what you asked.","changes":[{"op":"reword_responsibility","responsibilityId":"<responsibilityId>","sentence":"Customers get a reply within one working day.","reason":"You said a day is the promise, not four hours."},{"op":"remove_responsibility","responsibilityId":"<responsibilityId>","reason":"Hiring for the role is done, so this was a project that finished."}]}"#;

/// The dashboard as it is, in a list.
fn dashboard_of(dashboard: &Dashboard) -> String {
    let mut text = String::new();
    let mut line = |line: String| {
        // Writing to a string does not fail.
        let _ = writeln!(text, "{line}");
    };
    let duties = dashboard.duties.iter();
    let active: Vec<&HeldDuty> = duties
        .clone()
        .filter(|duty| duty.status == "active")
        .collect();
    let used: HashSet<&String> = active
        .iter()
        .filter_map(|duty| duty.area_id.as_ref())
        .collect();
    let named = |duty: &HeldDuty| format!("\"{}\" (responsibilityId {})", duty.sentence(), duty.id);
    if active.is_empty() {
        line("- Empty: they own no responsibilities yet.".to_owned());
    }
    for area in dashboard
        .areas
        .iter()
        .filter(|area| used.contains(&area.id))
    {
        line(format!("- Area \"{}\" (areaId {}):", area.title, area.id));
        let within = active
            .iter()
            .filter(|duty| duty.area_id.as_ref() == Some(&area.id));
        for duty in within {
            line(format!("  - {}", named(duty)));
        }
    }
    let loose: Vec<_> = active
        .iter()
        .filter(|duty| duty.area_id.is_none())
        .collect();
    if !loose.is_empty() {
        line("- Under no area:".to_owned());
    }
    for duty in loose {
        line(format!("  - {}", named(duty)));
    }
    let others = dashboard.areas.iter();
    let others = others.filter(|area| area.status != "archived" && !used.contains(&area.id));
    let others: Vec<_> = others.take(OTHER_AREAS).collect();
    if !others.is_empty() {
        line(
            "\nTheir other areas (file under one by its areaId rather than adding a near-duplicate):"
                .to_owned(),
        );
    }
    for area in others {
        line(format!("- \"{}\" (areaId {})", area.title, area.id));
    }
    let proposed: Vec<_> = duties.filter(|duty| duty.status == "proposed").collect();
    if !proposed.is_empty() {
        line(
            "\nProposed to them earlier and still waiting for them (do not propose these again):"
                .to_owned(),
        );
    }
    for duty in proposed {
        line(format!("- \"{}\"", duty.sentence()));
    }
    text
}

fn guidance(
    talk: &Talk,
    name: Option<&str>,
    dashboard: &Dashboard,
    proposals: &[(usize, String)],
) -> String {
    let person = name.unwrap_or("the person");
    let whose = name.map_or("Their".to_owned(), |name| format!("{name}'s"));
    let (company, owner, issue) = (talk.company, &talk.owner, talk.id);
    let (asked, how, example) = match talk.mode {
        Mode::Create => (
            "They asked you to research and interview them and draft their first dashboard.",
            CREATE.replace("{company}", &company.to_string()),
            CREATE_EXAMPLE,
        ),
        Mode::Edit => (
            "They asked you to help change the dashboard they have.",
            EDIT.to_owned(),
            EDIT_EXAMPLE,
        ),
    };
    let now = dashboard_of(dashboard);
    let mut before = String::new();
    if !proposals.is_empty() {
        before.push_str("\nYour proposals in this conversation, newest first:\n");
    }
    for (changes, state) in proposals {
        let _ = writeln!(before, "- {}: {state}", changes_of(*changes));
    }
    format!(
        "This task is a conversation with {person} about their Dashboard: the areas they care \
         about and, under each, the responsibilities they own. {asked} End it with one proposed \
         set of changes they can accept with one tap. You never change the dashboard yourself: \
         only the person can, by accepting your proposal, and they can undo it afterwards.\n\n\
         {WHAT_IT_IS}\n\n{whose} dashboard today:\n{now}{before}\n{how}\n\n{CHANGES}\n\nThe call:\n\
         POST /api/issues/{issue}/dashboard-changes with {{ message (optional, one plain \
         sentence to the person), changes }}. Example: {example}\n\
         For more than the list above: GET \
         /api/companies/{company}/responsibilities?ownerUserId={owner} and GET \
         /api/companies/{company}/responsibility-areas.\n\
         201 shows the card in this conversation. 422 says what is wrong with the changes: fix \
         them and send again. 409 means this conversation was cancelled, and 404 that the feature \
         is off: say so and stop. Use plain words with the person: dashboard, area, \
         responsibility, task; never issue, interaction, op or field names, and never the ids \
         above."
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use paperclip_db::dashboard_talks::HeldArea;

    #[test]
    fn the_interview_is_a_card_that_can_be_answered() {
        let mut card = interview();
        crate::routes_mcp4::validate_ask_user_questions(&mut card).unwrap();
        assert_eq!(card, interview());
        let last = card["questions"].as_array().unwrap().last().unwrap();
        assert_eq!(last["options"][0]["id"], "no");
    }

    #[test]
    fn it_tells_what_was_answered() {
        let got = json!({ "answers": [
            { "questionId": "areas", "optionIds": ["people", "other"], "otherText": "My\ngarden" },
            { "questionId": "avoid", "optionIds": [] },
            { "questionId": "nothing", "optionIds": ["what"] },
        ], "summaryMarkdown": "Thanks" });
        assert_eq!(
            answers_of(&interview(), &got),
            [
                "- What do you care about at work? Pick all that apply. People and hiring, \
                 Something else, My garden",
                "- Is there anything I should stay out of? No answer",
                "- They added: Thanks",
            ]
        );
        assert!(answers_of(&interview(), &Value::Null).is_empty());
        let long = shortened(&"é".repeat(MOST_ANSWER + 1));
        assert_eq!(long.chars().count(), MOST_ANSWER + " (shortened)".len());
    }

    #[test]
    fn it_tells_what_is_there_and_what_came_of_proposals() {
        let area = |id: &str, title: &str, status: &str| HeldArea {
            id: id.to_owned(),
            title: title.to_owned(),
            status: status.to_owned(),
        };
        let duty = |id: &str, area: Option<&str>, status: &str| HeldDuty {
            id: id.to_owned(),
            title: format!("Title {id}"),
            standard: None,
            area_id: area.map(str::to_owned),
            status: status.to_owned(),
        };
        let dashboard = Dashboard {
            areas: vec![
                area("a1", "Office", "active"),
                area("a2", "Home", "active"),
                area("a3", "Past", "archived"),
            ],
            duties: vec![
                duty("d1", Some("a1"), "active"),
                duty("d2", None, "active"),
                duty("d3", Some("a1"), "proposed"),
            ],
        };
        let talk = Talk {
            id: Uuid::from_u128(1),
            company: Uuid::from_u128(2),
            identifier: None,
            title: String::new(),
            status: "todo".to_owned(),
            agent: None,
            owner: "ann".to_owned(),
            mode: Mode::Create,
            created_at: String::new(),
        };
        let dropped = json!({ "outcome": "accepted", "dropped": [1] });
        let proposals = [
            (2, state_of("pending", &Value::Null)),
            (1, state_of("accepted", &dropped)),
        ];
        let text = guidance(&talk, Some("Ann"), &dashboard, &proposals);
        for part in [
            "Ann's dashboard today:\n- Area \"Office\" (areaId a1):\n  - \"Title d1\" \
             (responsibilityId d1)\n- Under no area:\n  - \"Title d2\"",
            "near-duplicate):\n- \"Home\" (areaId a2)\n\nProposed to them",
            "- \"Title d3\"\n\nYour proposals",
            "- 2 changes: waiting for the person\n- 1 change: applied without 1 change the person \
             dropped\n\nHow to hold the conversation (create):",
            "/api/issues/00000000-0000-0000-0000-000000000001/dashboard-changes",
        ] {
            assert!(text.contains(part), "{part}\n---\n{text}");
        }
        assert!(!text.contains("Past") && !text.contains("{company}"));
        let edit = Talk {
            mode: Mode::Edit,
            ..talk
        };
        let text = guidance(&edit, None, &Dashboard::default(), &[]);
        assert!(text.contains("Their dashboard today:\n- Empty"));
        assert!(text.contains("(edit):") && !text.contains("public web: only when"));
    }
}
