//! Channels (P54; TS `services/headless-channels.ts`,
//! `headless-channel-write-helpers.ts`, `headless-channel-admin.ts`): places by
//! name in which tasks are filed. What is below a private one is private too.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::{Map, Value, json};
use sqlx::AnyConnection;
use sqlx::any::AnyRow;
use uuid::Uuid;

use super::channel_pools::{NewPool, POOL};
use super::issue_privacy::{close_channel_tasks_on, is_member_on, open_channel_tasks_on};
use super::resource_visibility::{ReadScope, channel_read_condition, issue_read_condition};
use super::{
    IssueCreator, Store, StoreResult, fmt_time, identity_stampable, int, json_text, new_id, now,
    opt_text, parse_uuid, text,
};

const COLUMNS: &str = "c.id, c.path, c.description, c.visibility, c.default_project_id, \
     c.queue_config, c.created_by_agent_id, c.created_by_user_id, c.archived_at, \
     c.pool_came_with, c.last_activity_at, c.created_at, c.updated_at";

#[derive(Debug, Clone)]
pub struct Channel {
    pub id: Uuid,
    pub path: String,
    pub description: Option<String>,
    pub is_private: bool,
    pub default_project: Option<Uuid>,
    pub queue: Value,
    made_by_agent: Option<String>,
    made_by_user: Option<String>,
    /// Who had its tasks handed out, if they are.
    pool_came_with: Option<String>,
    pub archived_at: Option<String>,
    pub last_activity_at: String,
    pub created_at: String,
    pub updated_at: String,
}

impl Channel {
    /// Whether its tasks are handed out.
    pub fn has_pool(&self) -> bool {
        self.pool_came_with.is_some()
    }
}

fn channel(row: &AnyRow) -> StoreResult<Channel> {
    let project = opt_text(row, "default_project_id")?;
    Ok(Channel {
        id: parse_uuid("id", &text(row, "id")?)?,
        path: text(row, "path")?,
        description: opt_text(row, "description")?,
        is_private: text(row, "visibility")? != "open",
        default_project: project
            .map(|id| parse_uuid("default_project_id", &id))
            .transpose()?,
        queue: json_text(row, "queue_config")?,
        made_by_agent: opt_text(row, "created_by_agent_id")?,
        made_by_user: opt_text(row, "created_by_user_id")?,
        pool_came_with: opt_text(row, "pool_came_with")?,
        archived_at: opt_text(row, "archived_at")?,
        last_activity_at: text(row, "last_activity_at")?,
        created_at: text(row, "created_at")?,
        updated_at: text(row, "updated_at")?,
    })
}

/// Which channel somebody means.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChannelRef {
    Id(Uuid),
    Path(String),
}

/// Who does something with a channel.
#[derive(Debug, Clone)]
pub struct ChannelUser {
    pub scope: ReadScope,
    pub by: IssueCreator,
    /// The person, when it is not an agent.
    pub user: Option<String>,
    /// By this name.
    pub profile: Option<String>,
    /// They manage all channels that they can read.
    pub is_manager: bool,
    /// Their key lets them change channels.
    pub may_change: bool,
}

impl ChannelUser {
    fn made(&self, channel: &Channel) -> bool {
        match self.by.agent_id {
            Some(agent) => channel.made_by_agent == Some(agent.to_string()),
            None => self.user.is_some() && channel.made_by_user == self.user,
        }
    }

    fn may_manage(&self, channel: &Channel) -> Result<(), ChannelRefused> {
        if !self.may_change {
            return Err(ChannelRefused::KeyIsLimited);
        }
        if !self.is_manager && !self.made(channel) {
            return Err(ChannelRefused::NotYours);
        }
        Ok(())
    }

    /// Whoever closes a channel stays in it: an agent with the person that it
    /// works for, as both have to be allowed to read there.
    fn subjects(&self) -> Vec<(&'static str, String)> {
        match self.by.agent_id {
            Some(agent) => {
                let person = self.by.responsible_user_id.clone();
                let person = person.map(|person| ("user", person));
                let own = ("agent", agent.to_string());
                std::iter::once(own).chain(person).collect()
            }
            None => self.user.iter().map(|id| ("user", id.clone())).collect(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChannelRefused {
    /// Or it is one that they may not read.
    NotFound,
    /// It would be open below a private one.
    BelowPrivate,
    NotYours,
    /// An open one below it is not, which would be closed with it.
    BelowNotYours,
    KeyIsLimited,
    /// The agent that is to get its tasks could not read them.
    PoolNotIn,
}

/// What somebody says of a channel. None is what they did not say.
#[derive(Debug, Clone, Default)]
pub struct ChannelWords {
    pub description: Option<Option<String>>,
    pub private: Option<bool>,
    pub default_project: Option<Option<Uuid>>,
    pub queue: Option<Map<String, Value>>,
    /// Goes with `queue`: what that says is all there is.
    pub pool: Option<NewPool>,
}

/// Changes to one that is there.
#[derive(Debug, Clone, Default)]
pub struct ChannelChange {
    pub description: Option<Option<String>>,
    pub default_project: Option<Option<Uuid>>,
    /// To the settings that it has. None is to have no settings.
    pub queue: Option<Option<Map<String, Value>>>,
    pub pool: Option<Option<NewPool>>,
    pub archived: Option<bool>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChannelDone {
    Created,
    Updated,
    Nothing,
}

#[derive(Debug, Clone)]
pub struct ChannelMember {
    pub id: Uuid,
    pub channel: Uuid,
    pub kind: String,
    pub subject: String,
    /// Of an agent.
    pub name: Option<String>,
    pub created_at: String,
}

fn member(row: &AnyRow) -> StoreResult<ChannelMember> {
    Ok(ChannelMember {
        id: parse_uuid("id", &text(row, "id")?)?,
        channel: parse_uuid("channel_id", &text(row, "channel_id")?)?,
        kind: text(row, "subject_type")?,
        subject: text(row, "subject_id")?,
        name: opt_text(row, "name")?,
        created_at: text(row, "created_at")?,
    })
}

/// How much there is in a channel that somebody may read.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ChannelCounts {
    pub threads: i64,
    pub open: i64,
    /// Nobody has them, and they wait for nothing.
    pub ready: i64,
}

type Answer<T> = StoreResult<Result<T, ChannelRefused>>;

async fn find_on(
    conn: &mut AnyConnection,
    company: Uuid,
    which: &ChannelRef,
    scope: &ReadScope,
) -> StoreResult<Option<Channel>> {
    let (column, value) = match which {
        ChannelRef::Id(id) => ("id", id.to_string()),
        ChannelRef::Path(path) => ("path", path.clone()),
    };
    let readable = channel_read_condition("c", scope);
    let sql = format!(
        "SELECT {COLUMNS} FROM channels c WHERE c.company_id = ? AND c.{column} = ? AND {}",
        readable.sql
    );
    let mut query = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(company.to_string())
        .bind(value);
    for bind in readable.binds {
        query = query.bind(bind);
    }
    let row = query.fetch_optional(conn).await?;
    row.as_ref().map(channel).transpose()
}

/// Whether one of the channels above is private. Those that are have to be
/// readable, also one that is put away: it can be taken out again.
async fn is_below_private(
    conn: &mut AnyConnection,
    company: Uuid,
    path: &str,
    scope: &ReadScope,
) -> Answer<bool> {
    let mut below = false;
    for (end, _) in path.match_indices('/') {
        let above = ChannelRef::Path(path[..end].to_owned());
        let there = find_on(conn, company, &above, &ReadScope::System).await?;
        if there.is_some_and(|channel| channel.is_private) {
            if find_on(conn, company, &above, scope).await?.is_none() {
                return Ok(Err(ChannelRefused::NotFound));
            }
            below = true;
        }
    }
    Ok(Ok(below))
}

async fn add_member_on(
    conn: &mut AnyConnection,
    company: Uuid,
    channel: Uuid,
    (kind, subject): (&str, &str),
) -> StoreResult<bool> {
    let done = sqlx::query(
        "INSERT INTO channel_access_members \
         (id, company_id, channel_id, subject_type, subject_id, created_at) \
         VALUES (?, ?, ?, ?, ?, ?) ON CONFLICT DO NOTHING",
    )
    .bind(new_id().to_string())
    .bind(company.to_string())
    .bind(channel.to_string())
    .bind(kind.to_owned())
    .bind(subject.to_owned())
    .bind(fmt_time(now()))
    .execute(conn)
    .await?;
    Ok(done.rows_affected() > 0)
}

async fn members_on(
    conn: &mut AnyConnection,
    company: Uuid,
    channel: Uuid,
) -> StoreResult<Vec<ChannelMember>> {
    let rows = sqlx::query(
        "SELECT m.id, m.channel_id, m.subject_type, m.subject_id, m.created_at, a.name \
         FROM channel_access_members m LEFT JOIN agents a ON m.subject_type = 'agent' \
           AND a.id = m.subject_id AND a.company_id = m.company_id \
         WHERE m.company_id = ? AND m.channel_id = ? ORDER BY m.created_at, m.id",
    )
    .bind(company.to_string())
    .bind(channel.to_string())
    .fetch_all(conn)
    .await?;
    rows.iter().map(member).collect()
}

/// Close a channel with all below it, and what is in them. All of them have to
/// be theirs to close.
async fn close_on(
    conn: &mut AnyConnection,
    company: Uuid,
    path: &str,
    who: &ChannelUser,
) -> Answer<()> {
    let below = format!("{path}/");
    let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {COLUMNS} FROM channels c WHERE c.company_id = ? AND c.visibility = 'open' \
         AND (c.path = ? OR SUBSTR(c.path, 1, LENGTH(?)) = ?) ORDER BY c.path"
    )))
    .bind(company.to_string())
    .bind(path.to_owned())
    .bind(below.clone())
    .bind(below)
    .fetch_all(&mut *conn)
    .await?;
    let open: Vec<Channel> = rows.iter().map(channel).collect::<StoreResult<_>>()?;
    if let Some(why) = open.iter().find_map(|one| who.may_manage(one).err()) {
        return Ok(Err(match why {
            ChannelRefused::NotYours => ChannelRefused::BelowNotYours,
            why => why,
        }));
    }
    for channel in &open {
        for (kind, subject) in who.subjects() {
            add_member_on(conn, company, channel.id, (kind, &subject)).await?;
        }
        set_visibility_on(conn, channel.id, "private").await?;
    }
    let ids: Vec<Uuid> = open.iter().map(|channel| channel.id).collect();
    close_channel_tasks_on(conn, company, &ids, &who.by).await?;
    Ok(Ok(()))
}

/// Open one channel. Its tasks stay private, and stay readable to those who
/// could read them as its members.
async fn open_on(
    conn: &mut AnyConnection,
    company: Uuid,
    channel: &Channel,
    by: &IssueCreator,
) -> StoreResult<()> {
    let members = members_on(conn, company, channel.id).await?;
    let made = [
        ("agent", channel.made_by_agent.clone()),
        ("user", channel.made_by_user.clone()),
    ];
    let mut readers: BTreeSet<(String, String)> = made
        .into_iter()
        .filter_map(|(kind, id)| Some((kind.to_owned(), id?)))
        .collect();
    readers.extend(members.into_iter().map(|one| (one.kind, one.subject)));
    // The local operator reads everything anyway.
    readers.retain(|(kind, id)| kind == "agent" || identity_stampable(id));
    // Whoever has left the company does not find it there on coming back.
    for reader in readers.clone() {
        if reader.0 == "user" && !is_member_on(conn, company, &reader.1).await? {
            readers.remove(&reader);
        }
    }
    let kept = open_channel_tasks_on(conn, company, channel.id, &readers).await?;
    set_visibility_on(conn, channel.id, "open").await?;
    kept.give_on(conn, company, by).await
}

async fn set_visibility_on(
    conn: &mut AnyConnection,
    channel: Uuid,
    visibility: &str,
) -> StoreResult<()> {
    sqlx::query("UPDATE channels SET visibility = ?, updated_at = ? WHERE id = ?")
        .bind(visibility.to_owned())
        .bind(fmt_time(now()))
        .bind(channel.to_string())
        .execute(conn)
        .await?;
    Ok(())
}

async fn save_on(conn: &mut AnyConnection, channel: &Channel) -> StoreResult<()> {
    sqlx::query(
        "UPDATE channels SET description = ?, default_project_id = ?, queue_config = ?, \
         pool_came_with = ?, archived_at = ?, updated_at = ? WHERE id = ?",
    )
    .bind(channel.description.clone())
    .bind(channel.default_project.map(|id| id.to_string()))
    .bind(channel.queue.to_string())
    .bind(channel.pool_came_with.clone())
    .bind(channel.archived_at.clone())
    .bind(fmt_time(now()))
    .bind(channel.id.to_string())
    .execute(conn)
    .await?;
    Ok(())
}

/// The settings with those of a pool, and with what who wanted it came.
fn with_pool(mut queue: Map<String, Value>, pool: Option<NewPool>) -> (Value, Option<String>) {
    let came_with = pool.map(|pool| {
        let what = json!({ "agentId": pool.agent, "maxConcurrency": pool.most });
        queue.insert(POOL.to_owned(), what);
        pool.came_with
    });
    (Value::Object(queue), came_with)
}

/// Whether an agent is in a private channel, as whoever made it is.
async fn may_have_tasks_on(
    conn: &mut AnyConnection,
    company: Uuid,
    channel: &Channel,
    agent: Uuid,
) -> StoreResult<bool> {
    let agent = agent.to_string();
    if !channel.is_private || channel.made_by_agent.as_ref() == Some(&agent) {
        return Ok(true);
    }
    let members = members_on(conn, company, channel.id).await?;
    let mut all = members.iter();
    Ok(all.any(|one| one.kind == "agent" && one.subject == agent))
}

async fn make_on(
    conn: &mut AnyConnection,
    company: Uuid,
    who: &ChannelUser,
    path: &str,
    said: ChannelWords,
) -> StoreResult<Uuid> {
    let (id, stamp) = (new_id(), fmt_time(now()));
    let (queue, pool_came_with) = with_pool(said.queue.unwrap_or_default(), said.pool);
    let is_private = said.private == Some(true);
    sqlx::query(
        "INSERT INTO channels (id, company_id, path, description, visibility, \
         default_project_id, queue_config, pool_came_with, created_by_agent_id, \
         created_by_user_id, created_by_profile, last_activity_at, created_at, updated_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(id.to_string())
    .bind(company.to_string())
    .bind(path.to_owned())
    .bind(said.description.flatten())
    .bind(if is_private { "private" } else { "open" })
    .bind(said.default_project.flatten().map(|id| id.to_string()))
    .bind(queue.to_string())
    .bind(pool_came_with)
    .bind(who.by.agent_id.map(|id| id.to_string()))
    .bind(who.user.clone().filter(|_| who.by.agent_id.is_none()))
    .bind(who.profile.clone())
    .bind(stamp.clone())
    .bind(stamp.clone())
    .bind(stamp)
    .execute(&mut *conn)
    .await?;
    if is_private {
        for (kind, subject) in who.subjects() {
            add_member_on(conn, company, id, (kind, &subject)).await?;
        }
    }
    Ok(id)
}

/// The channel in which somebody files something, which is made when it is not
/// there.
pub(crate) async fn channel_for_post_on(
    conn: &mut AnyConnection,
    company: Uuid,
    who: &ChannelUser,
    path: &str,
) -> Answer<Channel> {
    let below = match is_below_private(conn, company, path, &who.scope).await? {
        Ok(below) => below,
        Err(why) => return Ok(Err(why)),
    };
    let at = ChannelRef::Path(path.to_owned());
    let mut scope = &who.scope;
    if find_on(conn, company, &at, &ReadScope::System)
        .await?
        .is_none()
    {
        let said = ChannelWords {
            private: Some(below),
            ..ChannelWords::default()
        };
        make_on(conn, company, who, path, said).await?;
        scope = &ReadScope::System;
    }
    let there = find_on(conn, company, &at, scope).await?;
    let there = there.filter(|channel| channel.archived_at.is_none());
    Ok(there.ok_or(ChannelRefused::NotFound))
}

impl Store {
    pub async fn channel(
        &self,
        company: Uuid,
        which: &ChannelRef,
        scope: &ReadScope,
    ) -> StoreResult<Option<Channel>> {
        let mut conn = self.pool().acquire().await?;
        find_on(&mut conn, company, which, scope).await
    }

    /// Those at work that one may read, by name, all or one with those below.
    pub async fn channels(
        &self,
        company: Uuid,
        scope: &ReadScope,
        from: Option<&str>,
    ) -> StoreResult<Vec<Channel>> {
        let readable = channel_read_condition("c", scope);
        let sql = format!(
            "SELECT {COLUMNS} FROM channels c WHERE c.company_id = ? AND c.archived_at IS NULL \
             AND (? = '' OR c.path = ? OR SUBSTR(c.path, 1, LENGTH(?)) = ?) AND {} \
             ORDER BY c.path",
            readable.sql
        );
        let from = from.unwrap_or_default().to_owned();
        let below = format!("{from}/");
        let mut query = sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(company.to_string())
            .bind(from.clone())
            .bind(from)
            .bind(below.clone())
            .bind(below);
        for bind in readable.binds {
            query = query.bind(bind);
        }
        let rows = query.fetch_all(self.pool()).await?;
        rows.iter().map(channel).collect()
    }

    /// What there is in each channel, or in one, that `scope` may read.
    pub async fn channel_counts(
        &self,
        company: Uuid,
        scope: &ReadScope,
        only: Option<Uuid>,
    ) -> StoreResult<BTreeMap<Uuid, ChannelCounts>> {
        let readable = issue_read_condition("i", scope);
        let one = only.map_or("", |_| " AND i.channel_id = ?");
        let sql = format!(
            "SELECT i.channel_id, COUNT(*) AS threads, \
             SUM(CASE WHEN i.status IN ('todo', 'in_progress', 'in_review', 'blocked') \
               THEN 1 ELSE 0 END) AS open_tasks, \
             SUM(CASE WHEN i.status = 'todo' AND i.assignee_agent_id IS NULL \
               AND i.assignee_user_id IS NULL AND i.conversation_agent_id IS NULL \
               AND NOT EXISTS (SELECT 1 FROM issue_relations r JOIN issues b \
                 ON b.id = r.issue_id AND b.company_id = r.company_id \
                 WHERE r.company_id = i.company_id AND r.type = 'blocks' \
                   AND r.related_issue_id = i.id AND b.status <> 'done') \
               THEN 1 ELSE 0 END) AS ready_tasks \
             FROM issues i WHERE i.company_id = ? AND i.channel_id IS NOT NULL{one} \
               AND i.hidden_at IS NULL AND {} GROUP BY i.channel_id",
            readable.sql
        );
        let mut query = sqlx::query(sqlx::AssertSqlSafe(sql)).bind(company.to_string());
        for bind in only
            .map(|id| id.to_string())
            .into_iter()
            .chain(readable.binds)
        {
            query = query.bind(bind);
        }
        let rows = query.fetch_all(self.pool()).await?;
        rows.iter()
            .map(|row| {
                let counts = ChannelCounts {
                    threads: int(row, "threads")?,
                    open: int(row, "open_tasks")?,
                    ready: int(row, "ready_tasks")?,
                };
                Ok((parse_uuid("channel_id", &text(row, "channel_id")?)?, counts))
            })
            .collect()
    }

    /// Make a channel, or change the one with this name to what was said.
    pub async fn put_channel(
        &self,
        company: Uuid,
        who: &ChannelUser,
        path: &str,
        mut said: ChannelWords,
    ) -> Answer<(Channel, ChannelDone)> {
        let mut tx = self.begin_tree_write(company).await?;
        let below = match is_below_private(&mut tx, company, path, &who.scope).await? {
            Ok(below) => below,
            Err(why) => return Ok(Err(why)),
        };
        if below && said.private == Some(false) {
            return Ok(Err(ChannelRefused::BelowPrivate));
        }
        let at = ChannelRef::Path(path.to_owned());
        let Some(there) = find_on(&mut tx, company, &at, &ReadScope::System).await? else {
            if below {
                said.private = Some(true);
            }
            let is_private = said.private == Some(true);
            let to = said.pool.as_ref().map(|pool| pool.agent);
            let id = make_on(&mut tx, company, who, path, said).await?;
            // There can be some below it already.
            if is_private && let Err(why) = close_on(&mut tx, company, path, who).await? {
                return Ok(Err(why));
            }
            let made = find_on(&mut tx, company, &ChannelRef::Id(id), &ReadScope::System).await?;
            if let (Some(made), Some(to)) = (&made, to)
                && !may_have_tasks_on(&mut tx, company, made, to).await?
            {
                return Ok(Err(ChannelRefused::PoolNotIn));
            }
            tx.commit().await?;
            return Ok(made
                .map(|made| (made, ChannelDone::Created))
                .ok_or(ChannelRefused::NotFound));
        };
        let readable = find_on(&mut tx, company, &at, &who.scope).await?;
        if there.archived_at.is_some() || readable.is_none() {
            return Ok(Err(ChannelRefused::NotFound));
        }
        let mut next = there.clone();
        if let Some(description) = said.description {
            next.description = description;
        }
        if let Some(project) = said.default_project {
            next.default_project = project;
        }
        let to = said.pool.as_ref().map(|pool| pool.agent);
        if let Some(queue) = said.queue {
            (next.queue, next.pool_came_with) = with_pool(queue, said.pool);
        }
        next.is_private = said.private.unwrap_or(there.is_private);
        let is_same = next.description == there.description
            && next.default_project == there.default_project
            && next.queue == there.queue
            && next.pool_came_with == there.pool_came_with
            && next.is_private == there.is_private;
        if is_same {
            return Ok(Ok((there, ChannelDone::Nothing)));
        }
        if let Err(why) = who.may_manage(&there) {
            return Ok(Err(why));
        }
        save_on(&mut tx, &next).await?;
        match (there.is_private, next.is_private) {
            (false, true) => {
                if let Err(why) = close_on(&mut tx, company, path, who).await? {
                    return Ok(Err(why));
                }
            }
            (true, false) => open_on(&mut tx, company, &there, &who.by).await?,
            _ => {}
        }
        let now = find_on(&mut tx, company, &at, &ReadScope::System).await?;
        if let (Some(now), Some(to)) = (&now, to)
            && !may_have_tasks_on(&mut tx, company, now, to).await?
        {
            return Ok(Err(ChannelRefused::PoolNotIn));
        }
        tx.commit().await?;
        Ok(now
            .map(|now| (now, ChannelDone::Updated))
            .ok_or(ChannelRefused::NotFound))
    }

    /// Change a channel, also one that is put away.
    pub async fn change_channel(
        &self,
        company: Uuid,
        who: &ChannelUser,
        which: &ChannelRef,
        change: ChannelChange,
    ) -> Answer<Channel> {
        let mut tx = self.begin_write().await?;
        let Some(mut channel) = find_on(&mut tx, company, which, &who.scope).await? else {
            return Ok(Err(ChannelRefused::NotFound));
        };
        if let Err(why) = who.may_manage(&channel) {
            return Ok(Err(why));
        }
        if let Some(description) = change.description {
            channel.description = description;
        }
        if let Some(project) = change.default_project {
            channel.default_project = project;
        }
        if let Some(queue) = change.queue {
            let mut all = match (queue.is_some(), &channel.queue) {
                (true, Value::Object(there)) => there.clone(),
                _ => Map::new(),
            };
            all.extend(queue.unwrap_or_default());
            channel.queue = Value::Object(all);
        }
        if let Some(pool) = change.pool {
            if let Some(pool) = &pool
                && !may_have_tasks_on(&mut tx, company, &channel, pool.agent).await?
            {
                return Ok(Err(ChannelRefused::PoolNotIn));
            }
            let mut queue = channel.queue.as_object().cloned().unwrap_or_default();
            queue.remove(POOL);
            (channel.queue, channel.pool_came_with) = with_pool(queue, pool);
        } else if channel.queue.get(POOL).is_none() {
            channel.pool_came_with = None;
        }
        match change.archived {
            Some(true) if channel.archived_at.is_none() => {
                channel.archived_at = Some(fmt_time(now()));
            }
            Some(false) => channel.archived_at = None,
            _ => {}
        }
        save_on(&mut tx, &channel).await?;
        let id = ChannelRef::Id(channel.id);
        let now = find_on(&mut tx, company, &id, &ReadScope::System).await?;
        tx.commit().await?;
        Ok(now.ok_or(ChannelRefused::NotFound))
    }

    pub async fn channel_members(
        &self,
        company: Uuid,
        channel: Uuid,
    ) -> StoreResult<Vec<ChannelMember>> {
        let mut conn = self.pool().acquire().await?;
        members_on(&mut conn, company, channel).await
    }

    /// Let somebody into a channel, and say whether they were not in it.
    pub async fn add_channel_member(
        &self,
        company: Uuid,
        who: &ChannelUser,
        which: &ChannelRef,
        subject: (&str, &str),
    ) -> Answer<(Channel, ChannelMember, bool)> {
        let mut tx = self.begin_write().await?;
        let Some(channel) = find_on(&mut tx, company, which, &who.scope).await? else {
            return Ok(Err(ChannelRefused::NotFound));
        };
        if let Err(why) = who.may_manage(&channel) {
            return Ok(Err(why));
        }
        let is_new = add_member_on(&mut tx, company, channel.id, subject).await?;
        let all = members_on(&mut tx, company, channel.id).await?;
        tx.commit().await?;
        let member = all
            .into_iter()
            .find(|one| (one.kind.as_str(), one.subject.as_str()) == subject);
        Ok(member
            .map(|member| (channel, member, is_new))
            .ok_or(ChannelRefused::NotFound))
    }

    /// Let somebody out, and say whether they were in it.
    pub async fn remove_channel_member(
        &self,
        company: Uuid,
        who: &ChannelUser,
        which: &ChannelRef,
        (kind, subject): (&str, &str),
    ) -> Answer<(Channel, bool)> {
        let mut tx = self.begin_write().await?;
        let Some(channel) = find_on(&mut tx, company, which, &who.scope).await? else {
            return Ok(Err(ChannelRefused::NotFound));
        };
        if let Err(why) = who.may_manage(&channel) {
            return Ok(Err(why));
        }
        let done = sqlx::query(
            "DELETE FROM channel_access_members WHERE company_id = ? AND channel_id = ? \
             AND subject_type = ? AND subject_id = ?",
        )
        .bind(company.to_string())
        .bind(channel.id.to_string())
        .bind(kind.to_owned())
        .bind(subject.to_owned())
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(Ok((channel, done.rows_affected() > 0)))
    }
}
