//! The numbered log of what happens in channels (P55; TS
//! `services/headless-board-events-write.ts`). An entry is saved with what it is
//! about, so that whoever follows the numbers misses nothing.

use std::collections::{BTreeMap, BTreeSet};

use paperclip_domain::now;
use paperclip_domain::redaction::{redact_text, redact_value};
use serde_json::{Value, json};
use sqlx::AnyConnection;
use sqlx::any::AnyRow;
use uuid::Uuid;

use super::resource_visibility::{ReadScope, channel_read_condition};
use super::{Store, StoreError, StoreResult, fmt_time, int, json_text, opt_text, parse_uuid, text};

/// So many entries are looked at in one go.
const ONE_LOOK: i64 = 200;
/// So much of a text is told in the log.
const MOST_TOLD: usize = 4000;

/// Who did something, as programs are told.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EventActor {
    /// The server itself, where `profile` says which part of it.
    pub is_system: bool,
    pub is_agent: bool,
    pub id: Option<String>,
    /// Of an agent.
    pub name: Option<String>,
    /// The name by which a program works.
    pub profile: Option<String>,
}

impl EventActor {
    pub(crate) fn system(part: &str) -> Self {
        Self {
            is_system: true,
            profile: Some(part.to_owned()),
            ..Self::default()
        }
    }

    fn kind(&self) -> &'static str {
        match (self.is_system, self.is_agent) {
            (true, _) => "system",
            (false, true) => "agent",
            (false, false) => "user",
        }
    }
}

pub(crate) struct NewEvent<'a> {
    pub kind: &'static str,
    pub channel: Option<(Uuid, &'a str)>,
    pub task: (Uuid, &'a str),
    pub payload: Value,
}

/// How programs name a place in the log.
pub fn event_cursor(seq: i64) -> String {
    format!("evt_{seq}")
}

/// The place that somebody names.
pub fn event_seq(cursor: &str) -> Option<i64> {
    let digits = cursor.trim().strip_prefix("evt_")?;
    let is_number = !digits.is_empty() && digits.bytes().all(|byte| byte.is_ascii_digit());
    is_number.then(|| digits.parse().ok()).flatten()
}

/// Add an entry, and tell its number. The company has to be locked for writing,
/// else a later number could be seen first.
pub(crate) async fn append_on(
    conn: &mut AnyConnection,
    company: Uuid,
    by: &EventActor,
    event: NewEvent<'_>,
) -> StoreResult<i64> {
    Ok(sqlx::query_scalar(
        "INSERT INTO board_events (company_id, event_type, channel_id, channel_path, issue_id, \
         identifier, actor_type, actor_id, actor_name, actor_profile, payload, created_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?) RETURNING seq",
    )
    .bind(company.to_string())
    .bind(event.kind)
    .bind(event.channel.map(|channel| channel.0.to_string()))
    .bind(event.channel.map(|channel| channel.1.to_owned()))
    .bind(event.task.0.to_string())
    .bind(event.task.1.to_owned())
    .bind(by.kind())
    .bind(by.id.clone())
    .bind(by.name.clone())
    .bind(by.profile.clone())
    .bind(event.payload.to_string())
    .bind(fmt_time(now()))
    .fetch_one(conn)
    .await?)
}

/// How much of a text is told, without the keys in it.
pub(crate) fn told(text: &str) -> String {
    redact_text(text).chars().take(MOST_TOLD).collect()
}

/// The last answer that somebody has seen, when they answer only if none came
/// since. None is that there was none.
pub type SeenAnswer = Option<Uuid>;

/// What a program says with a comment.
#[derive(Debug, Clone, Default)]
pub struct ProgramComment {
    pub actor: EventActor,
    pub labels: BTreeMap<String, String>,
    /// It is not to be passed on to other places.
    pub is_internal: bool,
    /// Data that is as its schema says, see `issue_comments.schema_blocks`.
    pub blocks: Vec<Value>,
    pub after: Option<SeenAnswer>,
}

/// The name of the error when an answer came since, which tells its id.
pub const ANSWERED_SINCE: &str = "after";

pub(crate) async fn nothing_since_on(
    conn: &mut AnyConnection,
    task: Uuid,
    seen: SeenAnswer,
) -> StoreResult<()> {
    let last: Option<String> = sqlx::query_scalar(
        "SELECT id FROM issue_comments WHERE issue_id = ? AND deleted_at IS NULL \
         ORDER BY created_at DESC, id DESC LIMIT 1",
    )
    .bind(task.to_string())
    .fetch_optional(conn)
    .await?;
    if last == seen.map(|id| id.to_string()) {
        return Ok(());
    }
    let last = last.unwrap_or_default();
    Err(StoreError::InvalidData(ANSWERED_SINCE.to_owned(), last))
}

/// What is told of a task with each entry about it.
pub(crate) struct Place {
    channel: Option<(Uuid, String)>,
    identifier: String,
    pub(crate) labels: Value,
    pub(crate) tags: Value,
}

pub(crate) async fn place_on(conn: &mut AnyConnection, task: Uuid) -> StoreResult<Place> {
    let row = sqlx::query(
        "SELECT i.channel_id, c.path, COALESCE(i.identifier, i.id) AS identifier, i.kv_labels, \
           (SELECT JSON_GROUP_ARRAY(t.name) FROM (SELECT l.name FROM issue_labels il \
              JOIN labels l ON l.id = il.label_id WHERE il.issue_id = i.id ORDER BY l.name) t) \
             AS tags \
         FROM issues i LEFT JOIN channels c ON c.id = i.channel_id WHERE i.id = ?",
    )
    .bind(task.to_string())
    .fetch_optional(conn)
    .await?;
    let row = row.ok_or_else(|| StoreError::NotFound(format!("issue {task}")))?;
    let channel = opt_text(&row, "channel_id")?;
    let channel = channel
        .map(|id| parse_uuid("channel_id", &id))
        .transpose()?;
    Ok(Place {
        channel: channel.zip(opt_text(&row, "path")?),
        identifier: text(&row, "identifier")?,
        labels: json_text(&row, "kv_labels")?,
        tags: redact_value(&json_text(&row, "tags")?),
    })
}

impl Place {
    pub(crate) fn path(&self) -> Option<&str> {
        self.channel.as_ref().map(|(_, path)| path.as_str())
    }

    pub(crate) fn event(&self, task: Uuid, kind: &'static str, payload: Value) -> NewEvent<'_> {
        let channel = self.channel.as_ref();
        NewEvent {
            kind,
            channel: channel.map(|(id, path)| (*id, path.as_str())),
            task: (task, self.identifier.as_str()),
            payload,
        }
    }
}

/// What else than a comment itself can say what is in it.
pub const COMMENT_WORDS: [&str; 5] = ["reason", "prUrl", "question", "prompt", "note"];

/// A comment was made. It is told where the task is in a channel, or a program
/// made it. What the server itself says is not. One that is not trusted is
/// marked (`quarantined`), as not everyone may be shown what it says.
pub(crate) async fn tell_comment_on(
    conn: &mut AnyConnection,
    (company, task, id): (Uuid, Uuid, Uuid),
    by: Option<&EventActor>,
) -> StoreResult<()> {
    let row = sqlx::query(
        "SELECT m.body, m.author_agent_id, m.author_user_id, a.name, m.kv_labels, m.no_sync, \
           m.schema_blocks, \
           COALESCE(JSON_EXTRACT(m.source_trust, '$.disposition') = 'quarantined', 0) \
             AS quarantined \
         FROM issue_comments m LEFT JOIN agents a ON a.id = m.author_agent_id WHERE m.id = ?",
    )
    .bind(id.to_string())
    .fetch_one(&mut *conn)
    .await?;
    let (agent, user) = (
        opt_text(&row, "author_agent_id")?,
        opt_text(&row, "author_user_id")?,
    );
    if agent.is_none() && user.is_none() {
        return Ok(());
    }
    let place = place_on(conn, task).await?;
    if place.channel.is_none() && by.is_none() {
        return Ok(());
    }
    let by = match by {
        Some(by) => by.clone(),
        None => EventActor {
            is_system: false,
            is_agent: agent.is_some(),
            name: opt_text(&row, "name")?,
            id: agent.or(user),
            profile: None,
        },
    };
    let mut payload = json!({
        "commentId": id,
        "body": told(&text(&row, "body")?),
        "blocks": redact_value(&json_text(&row, "schema_blocks")?),
        "labels": redact_value(&json_text(&row, "kv_labels")?),
        "kvLabels": redact_value(&place.labels),
        "tagLabels": place.tags,
        "internal": int(&row, "no_sync")? != 0,
    });
    if int(&row, "quarantined")? != 0 {
        payload["quarantined"] = json!(true);
    }
    let event = place.event(task, "comment.posted", payload);
    append_on(conn, company, &by, event).await?;
    if let Some((channel, _)) = &place.channel {
        sqlx::query("UPDATE channels SET last_activity_at = ? WHERE id = ?")
            .bind(fmt_time(now()))
            .bind(channel.to_string())
            .execute(conn)
            .await?;
    }
    Ok(())
}

/// A comment says something else now, or was taken back with all that was said
/// with it.
pub(crate) async fn retell_comment_on(
    conn: &mut AnyConnection,
    comment: Uuid,
    body: Option<&str>,
) -> StoreResult<()> {
    sqlx::query(
        "UPDATE board_events SET payload = JSON_SET(payload, '$.body', ?, '$.labels', \
           CASE WHEN ? = 1 THEN JSON_EXTRACT(payload, '$.labels') ELSE JSON('{}') END, \
           '$.blocks', \
           CASE WHEN ? = 1 THEN JSON_EXTRACT(payload, '$.blocks') ELSE JSON('[]') END) \
         WHERE event_type = 'comment.posted' \
           AND issue_id = (SELECT issue_id FROM issue_comments WHERE id = ?) \
           AND JSON_EXTRACT(payload, '$.commentId') = ?",
    )
    .bind(body.map(told).unwrap_or_default())
    .bind(i64::from(body.is_some()))
    .bind(i64::from(body.is_some()))
    .bind(comment.to_string())
    .bind(comment.to_string())
    .execute(&mut *conn)
    .await?;
    // What was done with it says the same, in the words of then.
    let words: String = (COMMENT_WORDS.iter())
        .map(|name| format!(", '$.{name}'"))
        .collect();
    let sql = format!(
        "UPDATE board_events SET payload = JSON_REMOVE(payload, '$.blocks'{words}) \
         WHERE event_type <> 'comment.posted' \
           AND issue_id = (SELECT issue_id FROM issue_comments WHERE id = ?) \
           AND JSON_EXTRACT(payload, '$.commentId') = ?"
    );
    sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(comment.to_string())
        .bind(comment.to_string())
        .execute(conn)
        .await?;
    Ok(())
}

/// How the labels of a task are to change.
#[derive(Debug, Clone, Default)]
pub struct LabelChange {
    pub set: BTreeMap<String, String>,
    pub unset: Vec<String>,
    /// Only if they are so now, where None is that there is no such label.
    pub only_if: BTreeMap<String, Option<String>>,
    /// A task can have so many.
    pub most: usize,
}

type Labels = BTreeMap<String, String>;

#[derive(Debug, Clone)]
pub enum LabelsDone {
    /// With what there was before and the place in the log.
    Changed {
        before: Labels,
        now: Labels,
        seq: i64,
    },
    /// They are so already.
    Same(Labels),
    /// These are not as they were to be.
    Conflict {
        names: Vec<String>,
        now: Labels,
    },
    TooMany,
}

/// Change the labels of a task and tell that in the log, unless it changes
/// nothing or cannot be.
pub(crate) async fn change_labels_on(
    conn: &mut AnyConnection,
    (company, task): (Uuid, Uuid),
    by: &EventActor,
    change: &LabelChange,
) -> StoreResult<LabelsDone> {
    let place = place_on(conn, task).await?;
    let before: Labels = serde_json::from_value(place.labels.clone())
        .map_err(|err| StoreError::InvalidData("kv_labels".to_owned(), err.to_string()))?;
    let others = change
        .only_if
        .iter()
        .filter(|(name, value)| before.get(*name) != (*value).as_ref());
    let names: Vec<String> = others.map(|(name, _)| name.clone()).collect();
    if !names.is_empty() {
        return Ok(LabelsDone::Conflict { names, now: before });
    }
    let mut now = before.clone();
    now.retain(|name, _| !change.unset.contains(name));
    now.extend(change.set.clone());
    if now == before {
        return Ok(LabelsDone::Same(now));
    }
    if now.len() > change.most.max(before.len()) {
        return Ok(LabelsDone::TooMany);
    }
    let stamp = fmt_time(super::now());
    sqlx::query("UPDATE issues SET kv_labels = ?, updated_at = ? WHERE id = ? AND company_id = ?")
        .bind(json!(now).to_string())
        .bind(stamp.clone())
        .bind(task.to_string())
        .bind(company.to_string())
        .execute(&mut *conn)
        .await?;
    let payload = json!({
        "previous": redact_value(&json!(before)),
        "current": redact_value(&json!(now)),
        "tagLabels": place.tags,
    });
    let event = place.event(task, "labels.changed", payload);
    let seq = append_on(conn, company, by, event).await?;
    if let Some((channel, _)) = &place.channel {
        sqlx::query("UPDATE channels SET last_activity_at = ? WHERE id = ?")
            .bind(stamp)
            .bind(channel.to_string())
            .execute(&mut *conn)
            .await?;
    }
    Ok(LabelsDone::Changed { before, now, seq })
}

/// An entry of the log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BoardEvent {
    pub seq: i64,
    pub kind: String,
    channel_id: Option<Uuid>,
    /// Its name when it happened.
    pub channel: Option<String>,
    pub task: Option<Uuid>,
    pub identifier: Option<String>,
    pub actor_type: String,
    pub actor: EventActor,
    pub payload: Value,
    pub created_at: String,
}

fn event(row: &AnyRow) -> StoreResult<BoardEvent> {
    let id = |column: &str| -> StoreResult<Option<Uuid>> {
        let id = opt_text(row, column)?;
        id.map(|id| parse_uuid(column, &id)).transpose()
    };
    let actor_type = text(row, "actor_type")?;
    Ok(BoardEvent {
        seq: int(row, "seq")?,
        kind: text(row, "event_type")?,
        channel_id: id("channel_id")?,
        channel: opt_text(row, "channel_path")?,
        task: id("issue_id")?,
        identifier: opt_text(row, "identifier")?,
        actor: EventActor {
            is_system: actor_type == "system",
            is_agent: actor_type == "agent",
            id: opt_text(row, "actor_id")?,
            name: opt_text(row, "actor_name")?,
            profile: opt_text(row, "actor_profile")?,
        },
        actor_type,
        payload: json_text(row, "payload")?,
        created_at: text(row, "created_at")?,
    })
}

/// Which entries somebody follows.
#[derive(Debug, Clone, Default)]
pub struct EventQuery {
    /// None is all.
    pub kinds: BTreeSet<String>,
    /// The name of a channel, and whether those below it are meant too.
    pub channel: Option<(String, bool)>,
    /// The id of a task, or what people call it.
    pub task: Option<String>,
}

/// What one look at the log finds.
#[derive(Debug, Clone, Default)]
pub struct EventPage {
    pub events: Vec<BoardEvent>,
    /// All up to this one were looked at.
    pub seen: i64,
    /// There was nothing after that.
    pub is_end: bool,
}

impl Store {
    /// The next entries after a place in the log that one may read now. Of a
    /// few entries only, so there can be more where none is found.
    pub async fn events_after(
        &self,
        company: Uuid,
        scope: &ReadScope,
        after: i64,
        wanted: &EventQuery,
    ) -> StoreResult<EventPage> {
        // Before the entries, so that none that comes meanwhile is passed.
        let last = self.last_event(company).await?;
        let mut sql = "SELECT e.seq, e.event_type, e.channel_id, e.channel_path, e.issue_id, \
             e.identifier, e.actor_type, e.actor_id, e.actor_name, e.actor_profile, e.payload, \
             e.created_at FROM board_events e \
             WHERE e.company_id = ? AND e.seq > CAST(? AS INTEGER) AND NOT EXISTS (\
               SELECT 1 FROM issues h WHERE h.id = e.issue_id AND h.hidden_at IS NOT NULL)"
            .to_owned();
        let mut binds = vec![company.to_string(), after.to_string()];
        if !wanted.kinds.is_empty() {
            let marks = vec!["?"; wanted.kinds.len()].join(", ");
            sql.push_str(&format!(" AND e.event_type IN ({marks})"));
            binds.extend(wanted.kinds.iter().cloned());
        }
        match &wanted.channel {
            None => {}
            Some((path, false)) => {
                sql.push_str(" AND e.channel_path = ?");
                binds.push(path.clone());
            }
            Some((path, true)) => {
                sql.push_str(" AND (e.channel_path = ? OR INSTR(e.channel_path, ?) = 1)");
                binds.extend([path.clone(), format!("{path}/")]);
            }
        }
        if let Some(task) = &wanted.task {
            sql.push_str(" AND (e.issue_id = ? OR e.identifier = ?)");
            binds.extend([task.to_lowercase(), task.to_uppercase()]);
        }
        sql.push_str(&format!(" ORDER BY e.seq LIMIT {ONE_LOOK}"));
        let mut query = sqlx::query(sqlx::AssertSqlSafe(sql));
        for bind in binds {
            query = query.bind(bind);
        }
        let rows = query.fetch_all(self.pool()).await?;
        let mut events: Vec<BoardEvent> = rows.iter().map(event).collect::<StoreResult<_>>()?;
        let is_end = events.len() < usize::try_from(ONE_LOOK).unwrap_or_default();
        let newest = events.last().map_or(after, |event| event.seq);
        let seen = if is_end { newest.max(last) } else { newest };

        let tasks: BTreeSet<Uuid> = events.iter().filter_map(|event| event.task).collect();
        let tasks = self.readable_issue_ids(company, scope, &tasks).await?;
        let channels = events.iter().filter_map(|event| event.channel_id);
        let channels = self
            .readable_channel_ids(company, scope, &channels.collect())
            .await?;
        events.retain(|event| {
            let is_open = event.task.is_none_or(|task| tasks.contains(&task));
            // One that was in a channel which is gone could have been private.
            let is_in = match event.channel_id {
                Some(channel) => channels.contains(&channel),
                None => event.channel.is_none(),
            };
            is_open && is_in
        });
        Ok(EventPage {
            events,
            seen,
            is_end,
        })
    }

    /// Those of these channels that one may read, also when they are put away.
    async fn readable_channel_ids(
        &self,
        company: Uuid,
        scope: &ReadScope,
        ids: &BTreeSet<Uuid>,
    ) -> StoreResult<BTreeSet<Uuid>> {
        if ids.is_empty() {
            return Ok(BTreeSet::new());
        }
        let marks = vec!["?"; ids.len()].join(", ");
        let readable = channel_read_condition("c", scope);
        let sql = format!(
            "SELECT c.id FROM channels c WHERE c.company_id = ? AND c.id IN ({marks}) AND {}",
            readable.sql
        );
        let mut query = sqlx::query_scalar(sqlx::AssertSqlSafe(sql)).bind(company.to_string());
        for bind in ids.iter().map(Uuid::to_string).chain(readable.binds) {
            query = query.bind(bind);
        }
        let found: Vec<String> = query.fetch_all(self.pool()).await?;
        found.iter().map(|id| parse_uuid("id", id)).collect()
    }

    /// Tell of a comment that is there already.
    pub async fn tell_comment(&self, company: Uuid, task: Uuid, id: Uuid) -> StoreResult<()> {
        let mut tx = self.begin_write().await?;
        tell_comment_on(&mut tx, (company, task, id), None).await?;
        tx.commit().await?;
        Ok(())
    }

    pub async fn change_labels(
        &self,
        company: Uuid,
        task: Uuid,
        by: &EventActor,
        change: &LabelChange,
    ) -> StoreResult<LabelsDone> {
        let mut tx = self.begin_write().await?;
        let done = change_labels_on(&mut tx, (company, task), by, change).await?;
        tx.commit().await?;
        Ok(done)
    }

    /// The number of the last entry of a company, 0 when there is none.
    pub async fn last_event(&self, company: Uuid) -> StoreResult<i64> {
        Ok(sqlx::query_scalar(
            "SELECT COALESCE(MAX(seq), 0) FROM board_events WHERE company_id = ?",
        )
        .bind(company.to_string())
        .fetch_one(self.pool())
        .await?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_place_in_the_log_is_written_one_way() {
        assert_eq!(event_seq(&event_cursor(12)), Some(12));
        for wrong in ["12", "evt_", "evt_-1", "evt_1x", "evt_99999999999999999999"] {
            assert_eq!(event_seq(wrong), None, "{wrong}");
        }
    }
}
