//! What an agent may propose for a dashboard, and the words that the card
//! shows (W4-22; TS `packages/shared/src/responsibility-dashboard.ts` and
//! `buildPayload` of `services/responsibility-dashboard.ts`).

use std::collections::{BTreeSet, HashMap, HashSet};

use paperclip_db::dashboard_talks::{Dashboard, Edit, HeldArea, HeldDuty, Named, Op, Proposal};
use serde::Deserialize;
use uuid::Uuid;

pub(crate) const MOST_CHANGES: usize = 60;
const MOST_NAME: usize = 200;
const MOST_SENTENCE: usize = 200;
const MOST_REASON: usize = 300;
const MOST_REF: usize = 40;
const MOST_MESSAGE: usize = 500;
const NO_AREA: &str = "No area";

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Sent {
    /// One plain sentence to the person.
    message: Option<String>,
    changes: Vec<Change>,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
enum Change {
    AddArea {
        #[serde(rename = "ref")]
        key: String,
        name: String,
        reason: Option<String>,
    },
    #[serde(rename_all = "camelCase")]
    RenameArea {
        area_id: Uuid,
        name: String,
        reason: Option<String>,
    },
    #[serde(rename_all = "camelCase")]
    RemoveArea { area_id: Uuid, reason: String },
    #[serde(rename_all = "camelCase")]
    AddResponsibility {
        area_id: Option<Uuid>,
        area_ref: Option<String>,
        sentence: String,
        reason: Option<String>,
    },
    #[serde(rename_all = "camelCase")]
    RewordResponsibility {
        responsibility_id: Uuid,
        sentence: String,
        reason: Option<String>,
    },
    #[serde(rename_all = "camelCase")]
    MoveResponsibility {
        responsibility_id: Uuid,
        area_id: Option<Uuid>,
        area_ref: Option<String>,
        reason: Option<String>,
    },
    #[serde(rename_all = "camelCase")]
    RemoveResponsibility {
        responsibility_id: Uuid,
        reason: String,
    },
}

impl Change {
    fn op(&self) -> Op {
        match self {
            Self::AddArea { .. } => Op::AddArea,
            Self::RenameArea { .. } => Op::RenameArea,
            Self::RemoveArea { .. } => Op::RemoveArea,
            Self::AddResponsibility { .. } => Op::AddResponsibility,
            Self::RewordResponsibility { .. } => Op::RewordResponsibility,
            Self::MoveResponsibility { .. } => Op::MoveResponsibility,
            Self::RemoveResponsibility { .. } => Op::RemoveResponsibility,
        }
    }

    /// Its texts, each with its name and how long it may be.
    fn texts(&mut self) -> Vec<(&'static str, usize, &mut String)> {
        let mut texts: Vec<(&'static str, usize, &mut String)> = Vec::new();
        match self {
            Self::AddArea { key, name, reason } => {
                texts.push(("ref", MOST_REF, key));
                texts.push(("name", MOST_NAME, name));
                texts.extend(reason.as_mut().map(|text| ("reason", MOST_REASON, text)));
            }
            Self::RenameArea { name, reason, .. } => {
                texts.push(("name", MOST_NAME, name));
                texts.extend(reason.as_mut().map(|text| ("reason", MOST_REASON, text)));
            }
            Self::RemoveArea { reason, .. } | Self::RemoveResponsibility { reason, .. } => {
                texts.push(("reason", MOST_REASON, reason));
            }
            Self::AddResponsibility {
                area_ref,
                sentence,
                reason,
                ..
            } => {
                texts.extend(area_ref.as_mut().map(|text| ("areaRef", MOST_REF, text)));
                texts.push(("sentence", MOST_SENTENCE, sentence));
                texts.extend(reason.as_mut().map(|text| ("reason", MOST_REASON, text)));
            }
            Self::RewordResponsibility {
                sentence, reason, ..
            } => {
                texts.push(("sentence", MOST_SENTENCE, sentence));
                texts.extend(reason.as_mut().map(|text| ("reason", MOST_REASON, text)));
            }
            Self::MoveResponsibility {
                area_ref, reason, ..
            } => {
                texts.extend(area_ref.as_mut().map(|text| ("areaRef", MOST_REF, text)));
                texts.extend(reason.as_mut().map(|text| ("reason", MOST_REASON, text)));
            }
        }
        texts
    }

    fn reason(&self) -> Option<&String> {
        match self {
            Self::AddArea { reason, .. }
            | Self::RenameArea { reason, .. }
            | Self::AddResponsibility { reason, .. }
            | Self::RewordResponsibility { reason, .. }
            | Self::MoveResponsibility { reason, .. } => reason.as_ref(),
            Self::RemoveArea { reason, .. } | Self::RemoveResponsibility { reason, .. } => {
                Some(reason)
            }
        }
    }

    /// Where it puts something: an area that is there, or a new one.
    fn goes_to(&self) -> Option<(Option<Uuid>, Option<&String>)> {
        match self {
            Self::AddResponsibility {
                area_id, area_ref, ..
            }
            | Self::MoveResponsibility {
                area_id, area_ref, ..
            } => Some((*area_id, area_ref.as_ref())),
            _ => None,
        }
    }

    fn responsibility(&self) -> Option<Uuid> {
        match self {
            Self::RewordResponsibility {
                responsibility_id, ..
            }
            | Self::MoveResponsibility {
                responsibility_id, ..
            }
            | Self::RemoveResponsibility {
                responsibility_id, ..
            } => Some(*responsibility_id),
            _ => None,
        }
    }
}

fn lower(text: &str) -> String {
    text.trim().to_lowercase()
}

/// What is wrong, with the change it is wrong in.
#[derive(Debug, Default)]
struct Wrong(Vec<String>);

impl Wrong {
    fn add(&mut self, index: usize, what: impl std::fmt::Display) {
        self.0.push(format!("changes[{index}]: {what}"));
    }

    fn done(self) -> Result<(), Vec<String>> {
        match self.0.is_empty() {
            true => Ok(()),
            false => Err(self.0),
        }
    }
}

fn trimmed(text: &mut String, most: usize) -> bool {
    *text = text.trim().to_owned();
    !text.is_empty() && text.encode_utf16().count() <= most
}

impl Sent {
    /// Trim it, and check all that needs no look at a dashboard (TS
    /// `createDashboardChangeSetSchema`).
    pub(crate) fn checked(mut self) -> Result<Self, Vec<String>> {
        if let Some(message) = &mut self.message
            && !trimmed(message, MOST_MESSAGE)
        {
            return Err(vec![format!(
                "message must have 1 to {MOST_MESSAGE} characters"
            )]);
        }
        if self.changes.is_empty() || self.changes.len() > MOST_CHANGES {
            return Err(vec![format!("changes must have 1 to {MOST_CHANGES} items")]);
        }
        let mut wrong = Wrong::default();
        for (index, change) in self.changes.iter_mut().enumerate() {
            for (field, most, text) in change.texts() {
                if !trimmed(text, most) {
                    wrong.add(index, format!("{field} must have 1 to {most} characters"));
                }
            }
        }
        wrong.done()?;
        self.fits_together()?;
        Ok(self)
    }

    /// Whether the changes agree with one another.
    fn fits_together(&self) -> Result<(), Vec<String>> {
        let mut wrong = Wrong::default();
        let (mut keys, mut names) = (HashSet::new(), HashSet::new());
        let mut areas: HashMap<Uuid, Vec<Op>> = HashMap::new();
        let mut filled: HashSet<Uuid> = HashSet::new();
        let mut duties: HashMap<Uuid, Vec<Op>> = HashMap::new();
        for (index, change) in self.changes.iter().enumerate() {
            let op = change.op();
            match change {
                Change::AddArea { key, name, .. } => {
                    if !keys.insert(key) {
                        let what =
                            format!("Two new areas use the ref \"{key}\"; give each its own");
                        wrong.add(index, what);
                    }
                    if !names.insert(lower(name)) {
                        wrong.add(index, format!("\"{name}\" is added twice"));
                    }
                }
                Change::RenameArea { area_id, .. } | Change::RemoveArea { area_id, .. } => {
                    let seen = areas.entry(*area_id).or_default();
                    if seen.contains(&op) {
                        let what = match op {
                            Op::RenameArea => "This area is renamed twice",
                            _ => "This area is removed twice",
                        };
                        wrong.add(index, what);
                    }
                    if seen.iter().any(|other| *other != op) {
                        let what = "An area cannot be renamed and removed in the same proposal";
                        wrong.add(index, what);
                    }
                    seen.push(op);
                }
                _ => {}
            }
            if let Some((area, key)) = change.goes_to() {
                if area.is_some() == key.is_some() {
                    wrong.add(index, "Name the area with exactly one of areaId (an existing area) or areaRef (a new one added earlier in this list)");
                }
                if let Some(key) = key.filter(|key| !keys.contains(key)) {
                    let what = format!("No add_area earlier in this list has the ref \"{key}\"");
                    wrong.add(index, what);
                }
                filled.extend(area);
            }
            if let Some(duty) = change.responsibility() {
                let seen = duties.entry(duty).or_default();
                if seen.contains(&op) {
                    let what = "This responsibility already has that change in this proposal";
                    wrong.add(index, what);
                }
                let is_removed = seen.contains(&Op::RemoveResponsibility);
                let is_kept = seen.iter().any(|other| *other != op);
                if is_kept && (is_removed || op == Op::RemoveResponsibility) {
                    let what = "A responsibility that is removed cannot also be reworded or moved";
                    wrong.add(index, what);
                }
                seen.push(op);
            }
        }
        for (index, change) in self.changes.iter().enumerate() {
            if let Change::RemoveArea { area_id, .. } = change
                && filled.contains(area_id)
            {
                let what = "An area that is removed cannot also receive a responsibility";
                wrong.add(index, what);
            }
        }
        wrong.done()
    }

    /// Check it against the dashboard as it is, and write down what the card
    /// shows.
    pub(crate) fn on(
        &self,
        dashboard: &Dashboard,
        owner: &str,
        mode: paperclip_db::dashboard_talks::Mode,
    ) -> Result<Proposal, Vec<String>> {
        let active = dashboard
            .duties
            .iter()
            .filter(|duty| duty.status == "active");
        let leaving = self.changes.iter().filter(|change| {
            matches!(
                change.op(),
                Op::MoveResponsibility | Op::RemoveResponsibility
            )
        });
        let mut look = Look {
            areas: &dashboard.areas,
            duties: active.collect(),
            leaving: leaving
                .filter_map(|change| change.responsibility())
                .collect(),
            added: HashMap::new(),
            wrong: Wrong::default(),
        };
        let changes = self.changes.iter().enumerate();
        let changes = changes
            .map(|(index, change)| look.at(index, change))
            .collect();
        look.wrong.done()?;
        Ok(Proposal {
            version: 1,
            owner_user_id: owner.to_owned(),
            mode,
            message: self.message.clone(),
            changes,
        })
    }
}

struct Look<'a> {
    areas: &'a [HeldArea],
    duties: Vec<&'a HeldDuty>,
    /// What a change moves or removes, so that it does not go with its area.
    leaving: HashSet<Uuid>,
    /// The new areas so far: which change adds it, and its name.
    added: HashMap<&'a str, (usize, &'a str)>,
    wrong: Wrong,
}

impl<'a> Look<'a> {
    fn named(&self, title: &str) -> Option<&'a HeldArea> {
        let title = lower(title);
        let live = self.areas.iter().filter(|area| area.status != "archived");
        live.into_iter().find(|area| lower(&area.title) == title)
    }

    fn area(&mut self, index: usize, id: Uuid) -> Option<&'a HeldArea> {
        let id = id.to_string();
        let Some(area) = self.areas.iter().find(|area| area.id == id) else {
            self.wrong
                .add(index, "No area with that areaId in this company");
            return None;
        };
        if area.status == "archived" {
            let what = format!(
                "\"{}\" is archived; add it again with add_area or choose another area",
                area.title
            );
            self.wrong.add(index, what);
            return None;
        }
        Some(area)
    }

    fn duty(&mut self, index: usize, id: Uuid) -> Option<&'a HeldDuty> {
        let id = id.to_string();
        let found = self.duties.iter().find(|duty| duty.id == id).copied();
        if found.is_none() {
            let what = "That responsibilityId is not one of this person's active responsibilities";
            self.wrong.add(index, what);
        }
        found
    }

    fn name_of(&self, area: Option<&String>) -> String {
        let found = area.and_then(|id| self.areas.iter().find(|area| area.id == *id));
        found.map_or(NO_AREA, |area| &area.title).to_owned()
    }

    fn goes_to(&mut self, edit: &mut Edit, area: Option<Uuid>, key: Option<&String>) {
        if let Some(key) = key {
            if let Some((adds, name)) = self.added.get(key.as_str()) {
                edit.group_ref = Some(key.clone());
                edit.group_name = (*name).to_owned();
                edit.depends_on = vec![*adds];
            }
        } else if let Some(area) = area.and_then(|id| self.area(edit.index, id)) {
            edit.group_area_id = Some(area.id.clone());
            edit.group_name = area.title.clone();
        }
    }

    /// Shown under the area that it is in.
    fn is_in(&self, edit: &mut Edit, duty: &HeldDuty) {
        edit.group_area_id = duty.area_id.clone();
        edit.group_name = self.name_of(duty.area_id.as_ref());
        edit.responsibility_id = Some(duty.id.clone());
        edit.from_sentence = Some(duty.sentence().to_owned());
    }

    fn at(&mut self, index: usize, change: &'a Change) -> Edit {
        let mut edit = Edit {
            index,
            op: change.op(),
            reason: change.reason().cloned(),
            depends_on: Vec::new(),
            group_area_id: None,
            group_ref: None,
            group_name: NO_AREA.to_owned(),
            name: None,
            from_name: None,
            responsibility_id: None,
            sentence: None,
            from_sentence: None,
            from_area_id: None,
            from_area_name: None,
            letting_go: Vec::new(),
            shared_with: 0,
        };
        match change {
            Change::AddArea { key, name, .. } => {
                if let Some(area) = self.named(name) {
                    let what = format!(
                        "An area called \"{}\" already exists (areaId {}); file under it instead of adding another",
                        area.title, area.id
                    );
                    self.wrong.add(index, what);
                }
                self.added.insert(key, (index, name));
                edit.group_ref = Some(key.clone());
                edit.group_name = name.clone();
                edit.name = Some(name.clone());
            }
            Change::RenameArea { area_id, name, .. } => {
                if let Some(area) = self.area(index, *area_id) {
                    let other = self.named(name).filter(|other| other.id != area.id);
                    if *name == area.title {
                        let what = format!("\"{name}\" already has that name");
                        self.wrong.add(index, what);
                    } else if let Some(other) = other {
                        let what = format!("Another area is already called \"{}\"", other.title);
                        self.wrong.add(index, what);
                    }
                    edit.group_area_id = Some(area.id.clone());
                    edit.group_name = area.title.clone();
                    edit.name = Some(name.clone());
                    edit.from_name = Some(area.title.clone());
                }
            }
            Change::RemoveArea { area_id, .. } => {
                if let Some(area) = self.area(index, *area_id) {
                    edit.group_area_id = Some(area.id.clone());
                    edit.group_name = area.title.clone();
                    let goes = self.duties.iter().filter(|duty| {
                        let leaves = duty.id.parse().is_ok_and(|id| self.leaving.contains(&id));
                        duty.area_id.as_ref() == Some(&area.id) && !leaves
                    });
                    edit.letting_go = goes
                        .map(|duty| Named {
                            id: duty.id.clone(),
                            sentence: duty.sentence().to_owned(),
                        })
                        .collect();
                }
            }
            Change::AddResponsibility {
                area_id,
                area_ref,
                sentence,
                ..
            } => {
                self.goes_to(&mut edit, *area_id, area_ref.as_ref());
                let words = lower(sentence);
                let mut duties = self.duties.iter();
                if duties.any(|duty| lower(duty.sentence()) == words || lower(&duty.title) == words)
                {
                    let what =
                        "This person already owns a responsibility that reads exactly like this";
                    self.wrong.add(index, what);
                }
                edit.sentence = Some(sentence.clone());
            }
            Change::RewordResponsibility {
                responsibility_id,
                sentence,
                ..
            } => {
                if let Some(duty) = self.duty(index, *responsibility_id) {
                    if duty.sentence() == sentence {
                        let what = "The new sentence is the same as the one it has";
                        self.wrong.add(index, what);
                    }
                    self.is_in(&mut edit, duty);
                    edit.sentence = Some(sentence.clone());
                }
            }
            Change::MoveResponsibility {
                responsibility_id,
                area_id,
                area_ref,
                ..
            } => {
                let duty = self.duty(index, *responsibility_id);
                self.goes_to(&mut edit, *area_id, area_ref.as_ref());
                if let Some(duty) = duty {
                    if duty.area_id.is_some() && duty.area_id == area_id.map(|id| id.to_string()) {
                        self.wrong.add(index, "It is already in that area");
                    }
                    edit.responsibility_id = Some(duty.id.clone());
                    edit.from_sentence = Some(duty.sentence().to_owned());
                    edit.from_area_id = duty.area_id.clone();
                    let was = duty.area_id.as_ref();
                    edit.from_area_name = was.map(|_| self.name_of(was));
                }
            }
            Change::RemoveResponsibility {
                responsibility_id, ..
            } => {
                if let Some(duty) = self.duty(index, *responsibility_id) {
                    self.is_in(&mut edit, duty);
                }
            }
        }
        edit
    }
}

/// The kept changes that need one that is not kept, each with that one.
pub(crate) fn unmet(proposal: &Proposal, keep: &BTreeSet<usize>) -> Vec<(usize, usize)> {
    let kept = proposal
        .changes
        .iter()
        .filter(|change| keep.contains(&change.index));
    let needs = kept.flat_map(|change| change.depends_on.iter().map(|need| (change.index, *need)));
    needs.filter(|(_, need)| !keep.contains(need)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use paperclip_db::dashboard_talks::Mode;
    use serde_json::{Value, json};

    fn sent(changes: Value) -> Result<Sent, Vec<String>> {
        let body = json!({ "message": " Here ", "changes": changes });
        let sent: Sent = serde_json::from_value(body).map_err(|err| vec![err.to_string()])?;
        sent.checked()
    }

    fn id(number: u128) -> String {
        Uuid::from_u128(number).to_string()
    }

    fn dashboard() -> Dashboard {
        let area = |number, title: &str, status: &str| HeldArea {
            id: id(number),
            title: title.to_owned(),
            status: status.to_owned(),
        };
        let duty = |number, title: &str, standard: Option<&str>, area: Option<u128>| HeldDuty {
            id: id(number),
            title: title.to_owned(),
            standard: standard.map(str::to_owned),
            area_id: area.map(id),
            status: "active".to_owned(),
        };
        Dashboard {
            areas: vec![
                area(1, "Office", "active"),
                area(2, "Home", "active"),
                area(3, "Past", "archived"),
            ],
            duties: vec![
                duty(11, "Mail", Some("Mail is answered"), Some(1)),
                duty(12, "Desk", None, Some(1)),
                duty(13, "Free", None, None),
            ],
        }
    }

    fn shown(changes: Value) -> Result<Proposal, Vec<String>> {
        sent(changes)?.on(&dashboard(), "ann", Mode::Edit)
    }

    #[test]
    fn a_card_shows_each_change_in_words() {
        let shown = shown(json!([
            { "op": "add_area", "ref": "new", "name": " Garden " },
            { "op": "add_responsibility", "areaRef": "new", "sentence": "Roses bloom" },
            { "op": "reword_responsibility", "responsibilityId": id(13), "sentence": "Rest" },
            { "op": "move_responsibility", "responsibilityId": id(11), "areaId": id(2) },
            { "op": "remove_area", "areaId": id(1), "reason": "Closed" },
        ]))
        .unwrap();
        assert_eq!(shown.message.as_deref(), Some("Here"));
        let changes = serde_json::to_value(&shown.changes).unwrap();
        assert_eq!(changes[0]["name"], "Garden");
        assert_eq!(changes[1]["dependsOn"], json!([0]));
        assert_eq!(
            (&changes[1]["groupRef"], &changes[1]["groupName"]),
            (&json!("new"), &json!("Garden"))
        );
        assert_eq!(
            (&changes[2]["groupName"], &changes[2]["fromSentence"]),
            (&json!("No area"), &json!("Free"))
        );
        assert_eq!(
            (&changes[3]["fromSentence"], &changes[3]["fromAreaName"]),
            (&json!("Mail is answered"), &json!("Office"))
        );
        // What moves away is not let go.
        let goes = json!([{ "id": id(12), "sentence": "Desk" }]);
        assert_eq!(changes[4]["lettingGo"], goes);
        assert_eq!(changes[4].as_object().unwrap().len(), 16);
        let keep = BTreeSet::from([1, 3]);
        assert_eq!(unmet(&shown, &keep), [(1, 0)]);
    }

    #[test]
    fn what_does_not_agree_with_itself_is_refused() {
        let area = |name: &str| json!({ "op": "add_area", "ref": name, "name": name });
        for changes in [
            json!([]),
            json!([{ "op": "add_area", "ref": "a", "name": " " }]),
            json!([{ "op": "add_area", "ref": "a", "name": "A", "more": 1 }]),
            json!([{ "op": "delete_all" }]),
            json!([{ "op": "remove_area", "areaId": id(1) }]),
            json!([{ "op": "add_responsibility", "sentence": "x".repeat(201), "areaId": id(1) }]),
            json!([area("a"), area("a")]),
            json!([area("a"), { "op": "add_area", "ref": "b", "name": "A" }]),
            json!([{ "op": "add_responsibility", "sentence": "S", "areaRef": "a" }, area("a")]),
            json!([{ "op": "add_responsibility", "sentence": "S" }]),
            json!([{ "op": "rename_area", "areaId": id(1), "name": "B" },
                { "op": "remove_area", "areaId": id(1), "reason": "R" }]),
            json!([{ "op": "remove_area", "areaId": id(1), "reason": "R" },
                { "op": "add_responsibility", "sentence": "S", "areaId": id(1) }]),
            json!([{ "op": "reword_responsibility", "responsibilityId": id(11), "sentence": "S" },
                { "op": "remove_responsibility", "responsibilityId": id(11), "reason": "R" }]),
            json!([{ "op": "remove_responsibility", "responsibilityId": id(11), "reason": "R" },
                { "op": "remove_responsibility", "responsibilityId": id(11), "reason": "R" }]),
        ] {
            assert!(sent(changes.clone()).is_err(), "{changes}");
        }
        let many = vec![json!({ "op": "rename_area", "areaId": id(1), "name": "B" }); 61];
        assert!(sent(json!(many)).is_err());
    }

    #[test]
    fn what_does_not_fit_the_dashboard_is_refused() {
        for (change, why) in [
            (
                json!({ "op": "add_area", "ref": "a", "name": "office" }),
                "already exists",
            ),
            (
                json!({ "op": "rename_area", "areaId": id(1), "name": "Home" }),
                "already called",
            ),
            (
                json!({ "op": "rename_area", "areaId": id(1), "name": "Office" }),
                "already has",
            ),
            (
                json!({ "op": "rename_area", "areaId": id(3), "name": "New" }),
                "is archived",
            ),
            (
                json!({ "op": "remove_area", "areaId": id(9), "reason": "R" }),
                "No area",
            ),
            (
                json!({ "op": "add_responsibility", "areaId": id(1), "sentence": "mail" }),
                "already owns",
            ),
            (
                json!({ "op": "reword_responsibility", "responsibilityId": id(12),
                    "sentence": "Desk" }),
                "the same",
            ),
            (
                json!({ "op": "move_responsibility", "responsibilityId": id(12),
                    "areaId": id(1) }),
                "already in",
            ),
            (
                json!({ "op": "remove_responsibility", "responsibilityId": id(9),
                    "reason": "R" }),
                "not one of",
            ),
        ] {
            let wrong = shown(json!([change])).unwrap_err();
            assert!(wrong[0].starts_with("changes[0]: "), "{wrong:?}");
            assert!(wrong[0].contains(why), "{wrong:?}");
        }
        // Another way to write the same name is a new name.
        let change = json!({ "op": "rename_area", "areaId": id(1), "name": "OFFICE" });
        assert!(shown(json!([change])).is_ok());
    }
}
