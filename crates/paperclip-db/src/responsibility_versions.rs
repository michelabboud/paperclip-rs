//! What a person's dashboard was, and putting it back (W4-22; TS
//! `services/responsibility-dashboard-versions.ts`,
//! `services/responsibility-agent-changes.ts`). Plan:
//! `docs/plans/parity/w4-22-dashboard-versions.md`.
//!
//! A [`Change`] is one transaction on one dashboard. When an agent makes it,
//! the dashboard is saved before and after it in the same transaction, so no
//! change of an agent is without a way back.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::any::AnyRow;
use sqlx::{Any, AnyConnection, Transaction};
use time::Duration;
use uuid::Uuid;

use super::resource_visibility::ReadScope;
use super::responsibility_metrics::{ReadBy, responsibility_on};
use super::responsibility_work::{Filed, MoveFrom, WorkKind, file_on, link_on, unfile_on};
use super::{
    Store, StoreError, StoreResult, fmt_time, int, new_id, now, opt_text, parse_time, text,
};

/// So many versions of a dashboard are kept.
pub const MOST_VERSIONS: i64 = 30;

const VERSION: &str = "id, company_id, owner_user_id, cause, summary, snapshot, actor_user_id, \
     actor_agent_id, interaction_id, previous_version_id, restored_from_version_id, created_at";

/// An area to make.
#[derive(Debug, Clone, Copy)]
pub struct NewArea<'a> {
    pub title: &'a str,
    pub description: Option<&'a str>,
    pub sort_order: i64,
    pub status: &'a str,
    pub source: &'a str,
    pub by_agent: Option<Uuid>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Area {
    id: String,
    title: String,
    status: String,
    sort_order: i64,
    description: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Duty {
    id: String,
    title: String,
    standard: Option<String>,
    area_id: Option<String>,
    sort_order: i64,
    description: Option<String>,
    run_by_agent_id: Option<String>,
    evidence: Option<String>,
    health_override: Option<String>,
    health_note: Option<String>,
    /// What is filed under it, each as its kind and its id.
    filed: BTreeSet<(String, String)>,
}

impl Duty {
    /// Its sentence on the dashboard.
    fn sentence(&self) -> &str {
        let standard = self.standard.as_deref().map(str::trim);
        standard
            .filter(|text| !text.is_empty())
            .unwrap_or(&self.title)
    }

    fn details(&self) -> [&Option<String>; 5] {
        [
            &self.description,
            &self.run_by_agent_id,
            &self.evidence,
            &self.health_override,
            &self.health_note,
        ]
    }
}

/// A dashboard at one moment: the active responsibilities, and the areas.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub(super) struct Snapshot {
    areas: Vec<Area>,
    responsibilities: Vec<Duty>,
}

/// An entry for the activity log.
#[derive(Debug, Clone)]
pub struct Event {
    pub action: &'static str,
    /// `responsibility` or `responsibility_area`.
    pub on: (&'static str, Uuid),
    pub details: Value,
}

/// A saved version.
#[derive(Debug, Clone)]
pub struct Version {
    pub id: Uuid,
    pub company: Uuid,
    pub owner: String,
    pub cause: String,
    pub summary: String,
    pub created_at: String,
    /// As the API shows it, without what the dashboard held.
    pub shown: Value,
    snapshot: Snapshot,
}

/// What putting a version back did.
#[derive(Debug)]
pub struct Restored {
    pub version: Version,
    /// Whether anything is different now.
    pub is_changed: bool,
    pub events: Vec<Event>,
}

/// Why and by whom a version is saved.
#[derive(Debug, Clone, Default)]
pub(super) struct Cause<'a> {
    pub(super) cause: &'a str,
    pub(super) user: Option<&'a str>,
    pub(super) agent: Option<Uuid>,
    pub(super) restored: Option<Uuid>,
    /// The conversation and the card in it on which it was accepted.
    pub(super) card: Option<(Uuid, Uuid)>,
}

fn version_from(row: &AnyRow) -> StoreResult<Version> {
    let id = |column: &str| -> StoreResult<Uuid> {
        let text = text(row, column)?;
        super::parse_uuid(column, &text)
    };
    let snapshot = text(row, "snapshot")?;
    Ok(Version {
        id: id("id")?,
        company: id("company_id")?,
        owner: text(row, "owner_user_id")?,
        cause: text(row, "cause")?,
        summary: text(row, "summary")?,
        created_at: text(row, "created_at")?,
        shown: json!({
            "id": text(row, "id")?,
            "cause": text(row, "cause")?,
            "summary": text(row, "summary")?,
            "actorUserId": opt_text(row, "actor_user_id")?,
            "actorAgentId": opt_text(row, "actor_agent_id")?,
            "interactionId": opt_text(row, "interaction_id")?,
            "previousVersionId": opt_text(row, "previous_version_id")?,
            "restoredFromVersionId": opt_text(row, "restored_from_version_id")?,
            "createdAt": text(row, "created_at")?,
        }),
        snapshot: serde_json::from_str(&snapshot)
            .map_err(|err| StoreError::InvalidData("snapshot".to_owned(), err.to_string()))?,
    })
}

/// One change to the dashboard of `owner`, in one transaction. Nothing is
/// kept unless [`Change::keep`] is called.
pub struct Change {
    tx: Transaction<'static, Any>,
    company: Uuid,
    owner: String,
    agent: Option<Uuid>,
    touched: Vec<Uuid>,
}

impl Store {
    /// Begin a change. With an agent, the dashboard is saved as it is first.
    /// `touched` are the areas that the change renames or takes away: a
    /// version holds them even when they are archived.
    pub async fn change_dashboard(
        &self,
        company: Uuid,
        owner: &str,
        agent: Option<Uuid>,
        touched: &[Uuid],
    ) -> StoreResult<Change> {
        let mut tx = self.begin_write().await?;
        self.lock_dashboard(&mut tx, company, owner).await?;
        if agent.is_some() {
            let by_hand = Cause {
                cause: "person",
                ..Cause::default()
            };
            checkpoint_on(&mut tx, company, owner, touched, &by_hand).await?;
        }
        Ok(Change {
            tx,
            company,
            owner: owner.to_owned(),
            agent,
            touched: touched.to_vec(),
        })
    }

    /// SQLite has one writer at a time as it is.
    pub(super) async fn lock_dashboard(
        &self,
        conn: &mut AnyConnection,
        company: Uuid,
        owner: &str,
    ) -> StoreResult<()> {
        if !self.sqlite {
            sqlx::query("SELECT pg_advisory_xact_lock(hashtext(?)::bigint)")
                .bind(format!("responsibility-dashboard:{company}:{owner}"))
                .execute(&mut *conn)
                .await?;
        }
        Ok(())
    }

    /// The versions of a dashboard, the newest first.
    pub async fn dashboard_versions(&self, company: Uuid, owner: &str) -> StoreResult<Vec<Value>> {
        self.dashboard_versions_up_to(company, owner, MOST_VERSIONS)
            .await
    }

    pub(super) async fn dashboard_versions_up_to(
        &self,
        company: Uuid,
        owner: &str,
        most: i64,
    ) -> StoreResult<Vec<Value>> {
        let sql = format!(
            "SELECT {VERSION} FROM responsibility_dashboard_versions \
             WHERE company_id = ? AND owner_user_id = ? \
             ORDER BY created_at DESC, id DESC LIMIT ?"
        );
        let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(company.to_string())
            .bind(owner.to_owned())
            .bind(most)
            .fetch_all(self.pool())
            .await?;
        let shown = rows.iter().map(|row| Ok(version_from(row)?.shown));
        shown.collect()
    }

    /// Save a dashboard as it is, when it was changed by hand since. Returns
    /// the version when it is new.
    pub async fn save_dashboard(
        &self,
        company: Uuid,
        owner: &str,
        user: &str,
    ) -> StoreResult<Option<Version>> {
        let mut tx = self.begin_write().await?;
        self.lock_dashboard(&mut tx, company, owner).await?;
        let by_hand = Cause {
            cause: "person",
            user: Some(user),
            ..Cause::default()
        };
        let (version, is_new) = checkpoint_on(&mut tx, company, owner, &[], &by_hand).await?;
        tx.commit().await?;
        Ok(is_new.then_some(version))
    }

    pub async fn dashboard_version(&self, id: Uuid) -> StoreResult<Option<Version>> {
        let mut conn = self.pool().acquire().await?;
        version_on(&mut conn, id).await
    }

    /// Put a dashboard back to what it was. What is on it since is let go, and
    /// nothing is deleted. Skills stay as they are, but for those in `skills`,
    /// which this person can see.
    pub async fn restore_dashboard(
        &self,
        version: &Version,
        user: &str,
        skills: &HashSet<String>,
    ) -> StoreResult<Restored> {
        let (company, owner) = (version.company, version.owner.as_str());
        let mut tx = self.begin_write().await?;
        self.lock_dashboard(&mut tx, company, owner).await?;
        let by_hand = Cause {
            cause: "person",
            user: Some(user),
            ..Cause::default()
        };
        let (before, _) = checkpoint_on(&mut tx, company, owner, &[], &by_hand).await?;
        // Saving that one can have pushed out the oldest.
        let mut back = Back {
            conn: &mut tx,
            company,
            owner,
            version: version.id,
            skills,
            events: Vec::new(),
        };
        back.put(&version.snapshot, &before.snapshot).await?;
        let events = back.events;
        let after = snapshot_on(&mut tx, company, owner, &[]).await?;
        let cause = Cause {
            cause: "restore",
            user: Some(user),
            agent: None,
            restored: version_on(&mut tx, version.id).await?.map(|it| it.id),
            card: None,
        };
        let (version, is_changed) = save_on(&mut tx, company, owner, after, &cause).await?;
        tx.commit().await?;
        Ok(Restored {
            version,
            is_changed,
            events,
        })
    }
}

impl Change {
    /// The agent that makes it.
    pub fn agent(&self) -> Option<Uuid> {
        self.agent
    }

    /// Commit. Returns the version that holds the change of an agent.
    pub async fn keep(mut self) -> StoreResult<Option<Uuid>> {
        let mut saved = None;
        if self.agent.is_some() {
            let after = snapshot_on(&mut self.tx, self.company, &self.owner, &self.touched).await?;
            let cause = Cause {
                cause: "change_set",
                agent: self.agent,
                ..Cause::default()
            };
            let (version, is_new) =
                save_on(&mut self.tx, self.company, &self.owner, after, &cause).await?;
            saved = is_new.then_some(version.id);
        }
        self.tx.commit().await?;
        Ok(saved)
    }

    pub async fn create_area(&mut self, new: &NewArea<'_>) -> StoreResult<(Value, bool)> {
        Store::create_responsibility_area_on(&mut self.tx, self.company, &self.owner, new).await
    }

    pub async fn update_area(&mut self, area: Uuid, patch: &Value) -> StoreResult<Value> {
        Store::update_responsibility_area_on(&mut self.tx, self.company, area, patch).await
    }

    pub async fn remove_area(
        &mut self,
        area: Uuid,
        move_to: Option<Uuid>,
    ) -> StoreResult<Option<Value>> {
        Store::remove_responsibility_area_on(&mut self.tx, self.company, area, move_to).await
    }

    /// The area, when it was only proposed until now.
    pub async fn activate_area(&mut self, area: Uuid) -> StoreResult<Option<Value>> {
        let (conn, owner) = (&mut self.tx, &self.owner);
        Store::activate_responsibility_area_if_proposed_on(conn, self.company, owner, area).await
    }

    /// The responsibility, and whether it is new: an agent that asks again
    /// gets the live one with this title.
    pub async fn create(&mut self, input: &Value) -> StoreResult<(Value, bool)> {
        if self.agent.is_some() {
            let live: Option<String> = sqlx::query_scalar(
                "SELECT id FROM responsibilities WHERE company_id = ? AND owner_user_id = ? \
                 AND status IN ('proposed', 'active') AND lower(title) = lower(?) \
                 ORDER BY created_at, id LIMIT 1",
            )
            .bind(self.company.to_string())
            .bind(self.owner.clone())
            .bind(input["title"].as_str().unwrap_or_default().to_owned())
            .fetch_optional(&mut *self.tx)
            .await?;
            if let Some(id) = live {
                let id = super::parse_uuid("id", &id)?;
                let row = responsibility_on(&mut self.tx, self.company, id).await?;
                return Ok((row, false));
            }
        }
        let made = Store::create_responsibility_on(&mut self.tx, self.company, &self.owner, input);
        Ok((made.await?, true))
    }

    /// `loaded` is the row that `set` was made from.
    pub async fn update(
        &mut self,
        id: Uuid,
        set: &Value,
        by: &ReadBy,
        loaded: &Value,
    ) -> StoreResult<Value> {
        let (conn, loaded) = (&mut self.tx, Some(loaded));
        Store::update_responsibility_on(conn, self.company, id, set, by, loaded).await
    }

    pub async fn remove(&mut self, id: Uuid) -> StoreResult<Option<Value>> {
        Store::remove_responsibility_on(&mut self.tx, self.company, id).await
    }

    pub async fn link(
        &mut self,
        responsibility: Uuid,
        kind: &str,
        target: Uuid,
    ) -> StoreResult<(Value, bool)> {
        Store::link_responsibility_on(&mut self.tx, self.company, responsibility, kind, target)
            .await
    }

    pub async fn unlink(&mut self, responsibility: Uuid, link: Uuid) -> StoreResult<Option<Value>> {
        Store::unlink_responsibility_on(&mut self.tx, responsibility, link).await
    }

    /// File work under a responsibility, and with `from` take it out there.
    /// Nothing changes when `scope` may not read one of the things.
    pub async fn file(
        &mut self,
        responsibility: Uuid,
        work: &[(WorkKind, Uuid)],
        from: MoveFrom,
        scope: &ReadScope,
    ) -> StoreResult<Filed> {
        file_on(
            &mut self.tx,
            self.company,
            responsibility,
            work,
            from,
            scope,
        )
        .await
    }

    /// Take work out of a responsibility. What is not filed there is skipped.
    pub async fn unfile(
        &mut self,
        responsibility: Uuid,
        work: &[(WorkKind, Uuid)],
    ) -> StoreResult<Vec<Value>> {
        let id = responsibility.to_string();
        unfile_on(&mut self.tx, self.company, &id, work).await
    }
}

async fn version_on(conn: &mut AnyConnection, id: Uuid) -> StoreResult<Option<Version>> {
    let sql = format!("SELECT {VERSION} FROM responsibility_dashboard_versions WHERE id = ?");
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id.to_string())
        .fetch_optional(&mut *conn)
        .await?;
    row.as_ref().map(version_from).transpose()
}

/// The dashboard as it is, with every area that is not archived, and those
/// that hold something or are in `touched`.
pub(super) async fn snapshot_on(
    conn: &mut AnyConnection,
    company: Uuid,
    owner: &str,
    touched: &[Uuid],
) -> StoreResult<Snapshot> {
    let rows = sqlx::query(
        "SELECT id, title, standard, area_id, sort_order, description, run_by_agent_id, \
           evidence, health_override, health_note \
         FROM responsibilities \
         WHERE company_id = ? AND owner_user_id = ? AND status = 'active' ORDER BY id",
    )
    .bind(company.to_string())
    .bind(owner.to_owned())
    .fetch_all(&mut *conn)
    .await?;
    let mut duties = Vec::with_capacity(rows.len());
    for row in &rows {
        duties.push(Duty {
            id: text(row, "id")?,
            title: text(row, "title")?,
            standard: opt_text(row, "standard")?,
            area_id: opt_text(row, "area_id")?,
            sort_order: int(row, "sort_order")?,
            description: opt_text(row, "description")?,
            run_by_agent_id: opt_text(row, "run_by_agent_id")?,
            evidence: opt_text(row, "evidence")?,
            health_override: opt_text(row, "health_override")?,
            health_note: opt_text(row, "health_note")?,
            filed: BTreeSet::new(),
        });
    }
    let links = sqlx::query(
        "SELECT l.responsibility_id, l.project_id, l.issue_id, l.routine_id, l.skill_id \
         FROM responsibilities r JOIN responsibility_links l ON l.responsibility_id = r.id \
         WHERE r.company_id = ? AND r.owner_user_id = ? AND r.status = 'active'",
    )
    .bind(company.to_string())
    .bind(owner.to_owned())
    .fetch_all(&mut *conn)
    .await?;
    let mut filed: HashMap<String, BTreeSet<(String, String)>> = HashMap::new();
    for row in &links {
        let under = filed.entry(text(row, "responsibility_id")?).or_default();
        for kind in KINDS {
            if let Some(id) = opt_text(row, kind.column())? {
                under.insert((kind.as_str().to_owned(), id));
            }
        }
    }
    for duty in &mut duties {
        duty.filed = filed.remove(&duty.id).unwrap_or_default();
    }
    let rows = sqlx::query(
        "SELECT id, title, status, sort_order, description FROM responsibility_areas \
         WHERE company_id = ? AND owner_user_id = ? ORDER BY id",
    )
    .bind(company.to_string())
    .bind(owner.to_owned())
    .fetch_all(&mut *conn)
    .await?;
    let mut held: HashSet<String> = touched.iter().map(Uuid::to_string).collect();
    held.extend(duties.iter().filter_map(|duty| duty.area_id.clone()));
    let mut areas = Vec::new();
    for row in &rows {
        let area = Area {
            id: text(row, "id")?,
            title: text(row, "title")?,
            status: text(row, "status")?,
            sort_order: int(row, "sort_order")?,
            description: opt_text(row, "description")?,
        };
        if area.status != "archived" || held.contains(&area.id) {
            areas.push(area);
        }
    }
    Ok(Snapshot {
        areas,
        responsibilities: duties,
    })
}

const KINDS: [WorkKind; 4] = [
    WorkKind::Project,
    WorkKind::Task,
    WorkKind::Routine,
    WorkKind::Skill,
];

pub(super) async fn checkpoint_on(
    conn: &mut AnyConnection,
    company: Uuid,
    owner: &str,
    touched: &[Uuid],
    cause: &Cause<'_>,
) -> StoreResult<(Version, bool)> {
    let snapshot = snapshot_on(conn, company, owner, touched).await?;
    save_on(conn, company, owner, snapshot, cause).await
}

/// Save `snapshot` as the newest version, unless the newest one is the same.
/// Returns the newest, and whether it is new. The oldest go when there are
/// too many.
pub(super) async fn save_on(
    conn: &mut AnyConnection,
    company: Uuid,
    owner: &str,
    snapshot: Snapshot,
    cause: &Cause<'_>,
) -> StoreResult<(Version, bool)> {
    let newest = format!(
        "SELECT {VERSION} FROM responsibility_dashboard_versions \
         WHERE company_id = ? AND owner_user_id = ? ORDER BY created_at DESC, id DESC LIMIT 1"
    );
    let newest = sqlx::query(sqlx::AssertSqlSafe(newest))
        .bind(company.to_string())
        .bind(owner.to_owned())
        .fetch_optional(&mut *conn)
        .await?;
    let newest = newest.as_ref().map(version_from).transpose()?;
    let summary = summary(newest.as_ref().map(|it| &it.snapshot), &snapshot);
    let mut at = now();
    let mut previous = None;
    if let Some(newest) = newest {
        if newest.snapshot == snapshot {
            return Ok((newest, false));
        }
        // Two versions of one moment would have no order.
        let after = parse_time("created_at", &newest.created_at)? + Duration::milliseconds(1);
        at = at.max(after);
        previous = Some(newest.id);
    }
    let id = new_id();
    let snapshot = serde_json::to_string(&snapshot)
        .map_err(|err| StoreError::InvalidData("snapshot".to_owned(), err.to_string()))?;
    let insert = format!(
        "INSERT INTO responsibility_dashboard_versions ({VERSION}, issue_id) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?) RETURNING {VERSION}"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(insert))
        .bind(id.to_string())
        .bind(company.to_string())
        .bind(owner.to_owned())
        .bind(cause.cause.to_owned())
        .bind(summary)
        .bind(snapshot)
        .bind(cause.user.map(str::to_owned))
        .bind(cause.agent.map(|id| id.to_string()))
        .bind(cause.card.map(|(_, card)| card.to_string()))
        .bind(previous.map(|id| id.to_string()))
        .bind(cause.restored.map(|id| id.to_string()))
        .bind(fmt_time(at))
        .bind(cause.card.map(|(issue, _)| issue.to_string()))
        .fetch_one(&mut *conn)
        .await?;
    sqlx::query(
        "DELETE FROM responsibility_dashboard_versions \
         WHERE company_id = ? AND owner_user_id = ? AND id NOT IN \
           (SELECT id FROM responsibility_dashboard_versions \
            WHERE company_id = ? AND owner_user_id = ? \
            ORDER BY created_at DESC, id DESC LIMIT ?)",
    )
    .bind(company.to_string())
    .bind(owner.to_owned())
    .bind(company.to_string())
    .bind(owner.to_owned())
    .bind(MOST_VERSIONS)
    .execute(&mut *conn)
    .await?;
    Ok((version_from(&row)?, true))
}

fn count(number: usize, one: &str, many: &str) -> String {
    format!("{number} {}", if number == 1 { one } else { many })
}

fn joined(words: &[String]) -> String {
    match words {
        [] => String::new(),
        [one] => one.clone(),
        [first @ .., last] => format!("{} and {last}", first.join(", ")),
    }
}

/// What changed from one version to the next, in one line (TS
/// `responsibilityDashboardChangeSummary`).
fn summary(before: Option<&Snapshot>, after: &Snapshot) -> String {
    fn live(snapshot: &Snapshot) -> BTreeMap<&str, &Area> {
        let areas = snapshot.areas.iter();
        areas
            .filter(|area| area.status != "archived")
            .map(|area| (area.id.as_str(), area))
            .collect()
    }
    fn by_id(snapshot: &Snapshot) -> BTreeMap<&str, &Duty> {
        let duties = snapshot.responsibilities.iter();
        duties.map(|duty| (duty.id.as_str(), duty)).collect()
    }
    let areas: fn(usize) -> String = |number| count(number, "area", "areas");
    let duties: fn(usize) -> String = |number| count(number, "responsibility", "responsibilities");
    let items: fn(usize) -> String = |number| count(number, "item", "items");
    let (now_areas, now_duties) = (live(after), by_id(after));
    let Some(before) = before else {
        if now_areas.is_empty() && now_duties.is_empty() {
            return "Empty".to_owned();
        }
        return format!("{}, {}", areas(now_areas.len()), duties(now_duties.len()));
    };
    let (was_areas, was_duties) = (live(before), by_id(before));
    let same_areas: Vec<(&Area, &Area)> = now_areas
        .iter()
        .filter_map(|(id, is)| was_areas.get(id).map(|was| (*was, *is)))
        .collect();
    let same_duties: Vec<(&Duty, &Duty)> = now_duties
        .iter()
        .filter_map(|(id, is)| was_duties.get(id).map(|was| (*was, *is)))
        .collect();
    let mut added = Vec::new();
    for (number, words) in [
        (now_areas.len() - same_areas.len(), areas),
        (now_duties.len() - same_duties.len(), duties),
    ] {
        if number > 0 {
            added.push(words(number));
        }
    }
    let mut verbs = Vec::new();
    if !added.is_empty() {
        verbs.push(format!("added {}", joined(&added)));
    }
    let filed: usize = same_duties
        .iter()
        .map(|(was, is)| is.filed.difference(&was.filed).count())
        .sum();
    let unfiled: usize = same_duties
        .iter()
        .map(|(was, is)| was.filed.difference(&is.filed).count())
        .sum();
    let changed_areas = |differs: fn(&Area, &Area) -> bool| {
        same_areas
            .iter()
            .filter(|(was, is)| differs(was, is))
            .count()
    };
    let changed_duties = |differs: fn(&Duty, &Duty) -> bool| {
        same_duties
            .iter()
            .filter(|(was, is)| differs(was, is))
            .count()
    };
    for (number, verb, words) in [
        (
            changed_areas(|was, is| was.title != is.title),
            "renamed",
            areas,
        ),
        (
            changed_areas(|was, is| was.description != is.description),
            "changed the description of",
            areas,
        ),
        (
            changed_duties(|was, is| was.sentence() != is.sentence()),
            "reworded",
            duties,
        ),
        (
            changed_duties(|was, is| was.area_id != is.area_id),
            "moved",
            duties,
        ),
        (was_areas.len() - same_areas.len(), "removed", areas),
        (was_duties.len() - same_duties.len(), "let go of", duties),
        (filed, "filed", items),
        (unfiled, "unfiled", items),
        (
            changed_duties(|was, is| was.details() != is.details()),
            "changed the details of",
            duties,
        ),
    ] {
        if number > 0 {
            verbs.push(format!("{verb} {}", words(number)));
        }
    }
    if verbs.is_empty() {
        return "No changes".to_owned();
    }
    let line = joined(&verbs);
    let (first, rest) = line.split_at(1);
    format!("{}{rest}", first.to_uppercase())
}

fn same_name(one: &str, other: &str) -> bool {
    one.trim().to_lowercase() == other.trim().to_lowercase()
}

/// Puts a dashboard back. Bars, metrics and readings stay as they are.
struct Back<'a> {
    conn: &'a mut AnyConnection,
    company: Uuid,
    owner: &'a str,
    version: Uuid,
    skills: &'a HashSet<String>,
    events: Vec<Event>,
}

impl Back<'_> {
    async fn put(&mut self, target: &Snapshot, current: &Snapshot) -> StoreResult<()> {
        // Which area each of the version is now. A name that another area
        // holds can be free once others are in place, so this goes on as long
        // as that helps.
        let mut places: HashMap<String, String> = HashMap::new();
        let mut waiting: Vec<&Area> = target.areas.iter().collect();
        loop {
            let mut left = Vec::new();
            for area in &waiting {
                match self.put_area(area, false).await? {
                    Some(place) => drop(places.insert(area.id.clone(), place)),
                    None => left.push(*area),
                }
            }
            let is_stuck = left.len() == waiting.len();
            waiting = left;
            if is_stuck {
                break;
            }
        }
        for area in waiting {
            if let Some(place) = self.put_area(area, true).await? {
                places.insert(area.id.clone(), place);
            }
        }
        let mut left = BTreeSet::new();
        for duty in &target.responsibilities {
            let area = duty.area_id.as_ref().and_then(|id| places.get(id));
            left.extend(self.put_duty(duty, area.map(String::as_str)).await?);
        }
        let kept: HashSet<&str> = target
            .responsibilities
            .iter()
            .map(|duty| duty.id.as_str())
            .collect();
        for duty in &current.responsibilities {
            if !kept.contains(duty.id.as_str()) {
                self.let_go(&duty.id).await?;
                left.extend(duty.area_id.clone());
            }
        }
        left.extend(current.areas.iter().map(|area| area.id.clone()));
        let kept: HashSet<&String> = places.values().collect();
        for area in left.iter().filter(|id| !kept.contains(id)) {
            self.archive_empty(area).await?;
        }
        Ok(())
    }

    fn note(
        &mut self,
        action: &'static str,
        on: &'static str,
        id: &str,
        mut details: Value,
    ) -> StoreResult<()> {
        details["source"] = json!("dashboard_restore");
        details["restoredVersionId"] = json!(self.version);
        self.events.push(Event {
            action,
            on: (on, super::parse_uuid("id", id)?),
            details,
        });
        Ok(())
    }

    /// The live area with this name.
    async fn holder(&mut self, title: &str) -> StoreResult<Option<String>> {
        let rows = sqlx::query(
            "SELECT id, title FROM responsibility_areas \
             WHERE company_id = ? AND owner_user_id = ? AND status <> 'archived'",
        )
        .bind(self.company.to_string())
        .bind(self.owner.to_owned())
        .fetch_all(&mut *self.conn)
        .await?;
        for row in &rows {
            if same_name(&text(row, "title")?, title) {
                return Ok(Some(text(row, "id")?));
            }
        }
        Ok(None)
    }

    /// Put an area back. Returns the one that takes its place: another live
    /// one has its name when it is not the same. `None` when that can change
    /// still, unless this is the last time.
    async fn put_area(&mut self, want: &Area, is_last: bool) -> StoreResult<Option<String>> {
        let row = sqlx::query(
            "SELECT id, title, status, sort_order, description FROM responsibility_areas \
             WHERE id = ? AND company_id = ? AND owner_user_id = ?",
        )
        .bind(want.id.clone())
        .bind(self.company.to_string())
        .bind(self.owner.to_owned())
        .fetch_optional(&mut *self.conn)
        .await?;
        let holder = match want.status.as_str() {
            "archived" if row.is_some() => None,
            _ => self.holder(&want.title).await?,
        };
        let stamp = fmt_time(now());
        let Some(row) = row else {
            // It was deleted since.
            if holder.is_some() {
                return Ok(holder.filter(|_| is_last));
            }
            let status = match want.status.as_str() {
                "archived" => "archived",
                _ => "active",
            };
            let id = new_id().to_string();
            sqlx::query(
                "INSERT INTO responsibility_areas (id, company_id, owner_user_id, title, \
                 description, status, source, sort_order, created_at, updated_at) \
                 VALUES (?, ?, ?, ?, ?, ?, 'manual', ?, ?, ?)",
            )
            .bind(id.clone())
            .bind(self.company.to_string())
            .bind(self.owner.to_owned())
            .bind(want.title.clone())
            .bind(want.description.clone())
            .bind(status)
            .bind(want.sort_order)
            .bind(stamp.clone())
            .bind(stamp)
            .execute(&mut *self.conn)
            .await?;
            let details = json!({ "title": want.title, "status": status });
            self.note(
                "responsibility_area.created",
                "responsibility_area",
                &id,
                details,
            )?;
            return Ok(Some(id));
        };
        let was = Area {
            id: want.id.clone(),
            title: text(&row, "title")?,
            status: text(&row, "status")?,
            sort_order: int(&row, "sort_order")?,
            description: opt_text(&row, "description")?,
        };
        if was == *want {
            return Ok(Some(was.id));
        }
        if holder.as_ref().is_some_and(|id| *id != want.id) {
            return Ok(holder.filter(|_| is_last));
        }
        sqlx::query(
            "UPDATE responsibility_areas SET title = ?, status = ?, sort_order = ?, \
             description = ?, updated_at = ? WHERE id = ?",
        )
        .bind(want.title.clone())
        .bind(want.status.clone())
        .bind(want.sort_order)
        .bind(want.description.clone())
        .bind(stamp)
        .bind(want.id.clone())
        .execute(&mut *self.conn)
        .await?;
        let changed = [
            ("title", was.title != want.title),
            ("status", was.status != want.status),
            ("sortOrder", was.sort_order != want.sort_order),
            ("description", was.description != want.description),
        ];
        let mut details = json!({ "fields": names_of(&changed) });
        if was.title != want.title {
            details["fromTitle"] = json!(was.title);
            details["toTitle"] = json!(want.title);
        }
        if was.status != want.status {
            details["fromStatus"] = json!(was.status);
            details["toStatus"] = json!(want.status);
        }
        self.note(
            "responsibility_area.updated",
            "responsibility_area",
            &want.id,
            details,
        )?;
        Ok(Some(was.id))
    }

    /// Put a responsibility back. Returns the area that it left.
    async fn put_duty(&mut self, want: &Duty, area: Option<&str>) -> StoreResult<Option<String>> {
        let row = sqlx::query(
            "SELECT title, standard, area_id, sort_order, status, metric_name, description, \
               run_by_agent_id, evidence, health_override, health_note \
             FROM responsibilities WHERE id = ? AND company_id = ? AND owner_user_id = ?",
        )
        .bind(want.id.clone())
        .bind(self.company.to_string())
        .bind(self.owner.to_owned())
        .fetch_optional(&mut *self.conn)
        .await?;
        let agent = self.agent_there(want.run_by_agent_id.as_deref()).await?;
        let stamp = fmt_time(now());
        let Some(row) = row else {
            // It was deleted since, and with it what it was measured by.
            sqlx::query(
                "INSERT INTO responsibilities (id, company_id, owner_user_id, area_id, title, \
                 standard, sort_order, description, run_by_agent_id, evidence, health_override, \
                 health_note, status, source, confirmed_at, created_at, updated_at) \
                 VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, 'active', 'manual', ?, ?, ?)",
            )
            .bind(want.id.clone())
            .bind(self.company.to_string())
            .bind(self.owner.to_owned())
            .bind(area.map(str::to_owned))
            .bind(want.title.clone())
            .bind(want.standard.clone())
            .bind(want.sort_order)
            .bind(want.description.clone())
            .bind(agent)
            .bind(want.evidence.clone())
            .bind(want.health_override.clone())
            .bind(want.health_note.clone())
            .bind(stamp.clone())
            .bind(stamp.clone())
            .bind(stamp)
            .execute(&mut *self.conn)
            .await?;
            let details = json!({
                "title": want.title, "ownerUserId": self.owner, "status": "active",
                "source": "manual", "areaId": area,
            });
            self.note(
                "responsibility.created",
                "responsibility",
                &want.id,
                details,
            )?;
            self.put_work(want).await?;
            return Ok(None);
        };
        let was_area = opt_text(&row, "area_id")?;
        let was_agent = opt_text(&row, "run_by_agent_id")?;
        let was_status = text(&row, "status")?;
        let mut standard = want.standard.clone();
        if standard.is_none() && opt_text(&row, "metric_name")?.is_some() {
            // A bar without its sentence would not say what it measures.
            standard = opt_text(&row, "standard")?;
        }
        // An agent that is gone cannot run it again.
        let agent = match (agent, &want.run_by_agent_id) {
            (None, Some(_)) => was_agent.clone(),
            (agent, _) => agent,
        };
        let differs = |column: &str, want: &Option<String>| -> StoreResult<bool> {
            Ok(opt_text(&row, column)? != *want)
        };
        let changed = [
            ("title", text(&row, "title")? != want.title),
            ("standard", differs("standard", &standard)?),
            ("areaId", was_area.as_deref() != area),
            ("sortOrder", int(&row, "sort_order")? != want.sort_order),
            ("status", was_status != "active"),
            ("description", differs("description", &want.description)?),
            ("runByAgentId", was_agent != agent),
            ("evidence", differs("evidence", &want.evidence)?),
            (
                "healthOverride",
                differs("health_override", &want.health_override)?,
            ),
            ("healthNote", differs("health_note", &want.health_note)?),
        ];
        if changed.iter().any(|(_, is_changed)| *is_changed) {
            sqlx::query(
                "UPDATE responsibilities SET title = ?, standard = ?, area_id = ?, \
                 sort_order = ?, status = 'active', confirmed_at = COALESCE(confirmed_at, ?), \
                 description = ?, run_by_agent_id = ?, evidence = ?, health_override = ?, \
                 health_note = ?, updated_at = ? WHERE id = ?",
            )
            .bind(want.title.clone())
            .bind(standard)
            .bind(area.map(str::to_owned))
            .bind(want.sort_order)
            .bind(stamp.clone())
            .bind(want.description.clone())
            .bind(agent.clone())
            .bind(want.evidence.clone())
            .bind(want.health_override.clone())
            .bind(want.health_note.clone())
            .bind(stamp)
            .bind(want.id.clone())
            .execute(&mut *self.conn)
            .await?;
            let mut details = json!({ "fields": names_of(&changed) });
            if was_status != "active" {
                details["fromStatus"] = json!(was_status);
                details["toStatus"] = json!("active");
            }
            if was_area.as_deref() != area {
                details["fromAreaId"] = json!(was_area);
                details["toAreaId"] = json!(area);
            }
            if was_agent != agent {
                details["fromRunByAgentId"] = json!(was_agent);
                details["toRunByAgentId"] = json!(agent);
            }
            self.note(
                "responsibility.updated",
                "responsibility",
                &want.id,
                details,
            )?;
        }
        self.put_work(want).await?;
        Ok(was_area.filter(|was| Some(was.as_str()) != area))
    }

    /// The agent, when the company has it still.
    async fn agent_there(&mut self, agent: Option<&str>) -> StoreResult<Option<String>> {
        let Some(agent) = agent else {
            return Ok(None);
        };
        let found = sqlx::query_scalar("SELECT id FROM agents WHERE id = ? AND company_id = ?")
            .bind(agent.to_owned())
            .bind(self.company.to_string())
            .fetch_optional(&mut *self.conn)
            .await?;
        Ok(found)
    }

    /// File exactly what was filed under it. What is gone since stays gone.
    async fn put_work(&mut self, want: &Duty) -> StoreResult<()> {
        let rows = sqlx::query(
            "SELECT id, project_id, issue_id, routine_id, skill_id FROM responsibility_links \
             WHERE responsibility_id = ?",
        )
        .bind(want.id.clone())
        .fetch_all(&mut *self.conn)
        .await?;
        let mut there = HashSet::new();
        for row in &rows {
            for kind in KINDS {
                let Some(id) = opt_text(row, kind.column())? else {
                    continue;
                };
                let is_hidden = kind == WorkKind::Skill && !self.skills.contains(&id);
                let item = (kind.as_str().to_owned(), id);
                if want.filed.contains(&item) || is_hidden {
                    there.insert(item);
                    continue;
                }
                let link = text(row, "id")?;
                sqlx::query("DELETE FROM responsibility_links WHERE id = ?")
                    .bind(link.clone())
                    .execute(&mut *self.conn)
                    .await?;
                let details = json!({ "linkId": link, "targetType": item.0, "targetId": item.1 });
                self.note(
                    "responsibility.unlinked",
                    "responsibility",
                    &want.id,
                    details,
                )?;
            }
        }
        let duty = super::parse_uuid("id", &want.id)?;
        for item in want.filed.iter().filter(|item| !there.contains(*item)) {
            let Some(kind) = WorkKind::named(&item.0) else {
                continue;
            };
            if kind == WorkKind::Skill && !self.skills.contains(&item.1) {
                continue;
            }
            let sql = format!(
                "SELECT id FROM {} WHERE id = ? AND company_id = ?",
                kind.table()
            );
            let is_there: Option<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
                .bind(item.1.clone())
                .bind(self.company.to_string())
                .fetch_optional(&mut *self.conn)
                .await?;
            if is_there.is_none() {
                continue;
            }
            let id = super::parse_uuid("id", &item.1)?;
            let (link, _) = link_on(&mut *self.conn, self.company, duty, kind, id).await?;
            let details = json!({ "linkId": link["id"], "targetType": item.0, "targetId": item.1 });
            self.note("responsibility.linked", "responsibility", &want.id, details)?;
        }
        Ok(())
    }

    async fn let_go(&mut self, duty: &str) -> StoreResult<()> {
        sqlx::query("UPDATE responsibilities SET status = 'let_go', updated_at = ? WHERE id = ?")
            .bind(fmt_time(now()))
            .bind(duty.to_owned())
            .execute(&mut *self.conn)
            .await?;
        let details = json!({ "fields": ["status"], "fromStatus": "active", "toStatus": "let_go" });
        self.note("responsibility.updated", "responsibility", duty, details)
    }

    async fn archive_empty(&mut self, area: &str) -> StoreResult<()> {
        let title = archive_empty_on(self.conn, self.company, self.owner, area).await?;
        let Some(title) = title else {
            return Ok(());
        };
        let details = json!({ "fields": ["status"], "toStatus": "archived", "title": title });
        self.note(
            "responsibility_area.updated",
            "responsibility_area",
            area,
            details,
        )
    }
}

/// Archive an area that holds nothing that is proposed or active. Returns its
/// title when it is archived by that.
pub(super) async fn archive_empty_on(
    conn: &mut AnyConnection,
    company: Uuid,
    owner: &str,
    area: &str,
) -> StoreResult<Option<String>> {
    let title = sqlx::query_scalar(
        "UPDATE responsibility_areas SET status = 'archived', updated_at = ? \
         WHERE id = ? AND company_id = ? AND owner_user_id = ? AND status <> 'archived' \
           AND NOT EXISTS (SELECT 1 FROM responsibilities r \
             WHERE r.area_id = responsibility_areas.id AND r.status IN ('proposed', 'active')) \
         RETURNING title",
    )
    .bind(fmt_time(now()))
    .bind(area.to_owned())
    .bind(company.to_string())
    .bind(owner.to_owned())
    .fetch_optional(&mut *conn)
    .await?;
    Ok(title)
}

/// The names of what changed.
fn names_of<'a>(changed: &[(&'a str, bool)]) -> Vec<&'a str> {
    let changed = changed.iter().filter(|(_, is_changed)| *is_changed);
    changed.map(|(name, _)| *name).collect()
}

impl Store {
    /// Who accepted the card on which this agent asked to delete what `key`
    /// names, at `since` or later. An answer in a chat counts for whoever wrote
    /// it.
    pub async fn deletion_confirmed_by(
        &self,
        company: Uuid,
        agent: Uuid,
        card: Uuid,
        (key, since): (&str, &str),
    ) -> StoreResult<Option<String>> {
        let row = sqlx::query(
            "SELECT payload, resolved_by_user_id, result, issue_id \
             FROM issue_thread_interactions \
             WHERE id = ? AND company_id = ? AND kind = 'request_confirmation' \
               AND status = 'accepted' AND created_by_agent_id = ? AND resolved_at >= ?",
        )
        .bind(card.to_string())
        .bind(company.to_string())
        .bind(agent.to_string())
        .bind(since.to_owned())
        .fetch_optional(self.pool())
        .await?;
        let Some(row) = row else {
            return Ok(None);
        };
        let parsed = |text: Option<String>| -> Value {
            text.and_then(|text| serde_json::from_str(&text).ok())
                .unwrap_or_default()
        };
        let payload = parsed(opt_text(&row, "payload")?);
        let target = &payload["target"];
        if target["type"] != "custom" || target["key"] != key {
            return Ok(None);
        }
        if let Some(user) = opt_text(&row, "resolved_by_user_id")? {
            return Ok(Some(user));
        }
        let result = parsed(opt_text(&row, "result")?);
        let Some(comment) = result["commentId"].as_str() else {
            return Ok(None);
        };
        let author: Option<Option<String>> = sqlx::query_scalar(
            "SELECT author_user_id FROM issue_comments \
             WHERE id = ? AND company_id = ? AND issue_id = ? AND author_type = 'user'",
        )
        .bind(comment.to_owned())
        .bind(company.to_string())
        .bind(text(&row, "issue_id")?)
        .fetch_optional(self.pool())
        .await?;
        Ok(author.flatten())
    }
}
