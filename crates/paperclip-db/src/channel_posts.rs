//! Tasks and posts that are filed in channels, and the lists of them (P55; TS
//! `services/headless-post-group-commit.ts`, `listChannelThreads` in
//! `headless-channels.ts`).

use std::collections::{BTreeMap, BTreeSet};

use paperclip_domain::redaction::{redact_text, redact_value};
use paperclip_domain::{Issue, IssueStatus, new_id, now};
use serde_json::{Value, json};
use sqlx::AnyConnection;
use sqlx::any::AnyRow;
use uuid::Uuid;

use super::board_events::{EventActor, NewEvent, append_on, told};
use super::channels::{Channel, ChannelRefused, ChannelUser, channel_for_post_on};
use super::issue_privacy::{private_by_channel_on, subject_scope};
use super::resource_visibility::{
    ID_CHUNK, ReadScope, issue_read_condition, readable_issue_ids_on,
};
use super::task_claims::is_ready_on;
use super::{
    IssueCreator, NewIssue, Store, StoreError, StoreResult, fmt_time, int, json_text,
    opt_json_or_null, opt_text, parse_uuid, text,
};

/// A label that is made by using it.
const LABEL_COLOR: &str = "#64748b";

/// So many answers are looked at for the result of a task.
const MOST_WITH_DATA: usize = 50;

/// Where a new task is filed, and with what.
#[derive(Debug, Clone)]
pub struct NewPost {
    /// The name of the channel, which is made when it is not there. Without one
    /// it is a task like others, with all else that is said here.
    pub channel: Option<String>,
    pub scope: ReadScope,
    /// The person who files it, when it is not an agent.
    pub user: Option<String>,
    pub labels: BTreeMap<String, String>,
    /// Labels without a value.
    pub tags: Vec<String>,
    /// Data that is as its schema says, see `issues.schema_blocks`.
    pub blocks: Vec<Value>,
    /// What its result has to be like, as `name@version`.
    pub result_schema: Option<String>,
    /// It is shown among all tasks of the company as well.
    pub on_board: bool,
    /// To file it once: a key, and a digest of what is filed with it.
    pub once: Option<(String, String)>,
    /// How whoever made it calls it among those made with it.
    pub key: Option<String>,
    pub actor: EventActor,
}

#[derive(Debug, Clone)]
pub enum Posted {
    New(Issue),
    /// It was filed before with this key.
    Before(Issue),
    /// Something else was, or something that they may not read.
    KeyIsUsed,
}

fn refused(why: ChannelRefused) -> StoreError {
    match why {
        ChannelRefused::NotFound => StoreError::NotFound("channel".to_owned()),
        _ => StoreError::Conflict("The channel cannot be made".to_owned()),
    }
}

/// File a task that was just made, in a channel if it says one, and tell of it.
pub(crate) async fn file_on(
    conn: &mut AnyConnection,
    company: Uuid,
    (id, identifier): (Uuid, &str),
    status: IssueStatus,
    new: &NewIssue,
    creator: &IssueCreator,
    post: &NewPost,
) -> StoreResult<()> {
    let who = ChannelUser {
        scope: post.scope.clone(),
        by: IssueCreator {
            user_id: creator.user_id.clone(),
            agent_id: creator.agent_id,
            responsible_user_id: creator.responsible_user_id.clone(),
            ..IssueCreator::default()
        },
        user: post.user.clone(),
        profile: post.actor.profile.clone(),
        is_manager: false,
        may_change: false,
    };
    let channel = match &post.channel {
        Some(path) => {
            let channel = channel_for_post_on(conn, company, &who, path).await?;
            Some(channel.map_err(refused)?)
        }
        None => None,
    };
    let stamp = fmt_time(now());
    let (key, digest) = post.once.clone().unzip();
    sqlx::query(
        "UPDATE issues SET scope = ?, kv_labels = ?, created_by_profile = ?, \
         schema_blocks = ?, result_schema_ref = ?, \
         origin_id = ?, origin_fingerprint = COALESCE(?, origin_fingerprint) WHERE id = ?",
    )
    .bind(if post.on_board { "board" } else { "channel" })
    .bind(json!(post.labels).to_string())
    .bind(post.actor.profile.clone())
    .bind(json!(post.blocks).to_string())
    .bind(post.result_schema.clone())
    .bind(key)
    .bind(digest)
    .bind(id.to_string())
    .execute(&mut *conn)
    .await?;
    if let Some(channel) = &channel {
        let agent = new.assignee_agent_id;
        put_in_channel_on(conn, (company, id), channel, agent, creator).await?;
    }
    let tags = tag_on(conn, company, id, &post.tags, &stamp).await?;

    let is_task = status != IssueStatus::Backlog;
    let is_ready = status == IssueStatus::Todo && is_ready_on(&mut *conn, id).await?;
    let labels = redact_value(&json!(post.labels));
    let tags: BTreeSet<String> = tags.iter().map(|tag| redact_text(tag)).collect();
    let mut payload = json!({
        "title": redact_text(&new.title),
        "blocks": redact_value(&json!(post.blocks)),
        "labels": labels,
        "kvLabels": labels,
        "tagLabels": tags,
    });
    if let Some(description) = &new.description {
        payload["description"] = json!(told(description));
    }
    if is_ready {
        payload["ready"] = json!(true);
    }
    if let Some(key) = &post.key {
        payload["key"] = json!(redact_text(key));
    }
    let kind = if is_task {
        "task.created"
    } else {
        "thread.posted"
    };
    let channel = channel.as_ref();
    let channel = channel.map(|channel| (channel.id, channel.path.as_str()));
    let task = (id, identifier);
    let event = NewEvent {
        kind,
        channel,
        task,
        payload,
    };
    append_on(conn, company, &post.actor, event).await?;
    if is_ready {
        let mut payload = json!({ "kvLabels": labels, "tagLabels": tags });
        if let Some(key) = &post.key {
            payload["key"] = json!(redact_text(key));
        }
        let event = NewEvent {
            kind: "task.ready",
            channel,
            task,
            payload,
        };
        append_on(conn, company, &post.actor, event).await?;
    }
    Ok(())
}

/// Have a task in a channel, which its agent has to be able to read then.
pub(crate) async fn put_in_channel_on(
    conn: &mut AnyConnection,
    (company, task): (Uuid, Uuid),
    channel: &Channel,
    agent: Option<Uuid>,
    by: &IssueCreator,
) -> StoreResult<()> {
    sqlx::query("UPDATE issues SET channel_id = ? WHERE id = ?")
        .bind(channel.id.to_string())
        .bind(task.to_string())
        .execute(&mut *conn)
        .await?;
    if channel.is_private {
        private_by_channel_on(conn, task, by).await?;
        if let Some(agent) = agent {
            let scope = subject_scope("agent", &agent.to_string())?;
            let ids = BTreeSet::from([task]);
            let readable = readable_issue_ids_on(conn, company, &scope, &ids).await?;
            if readable.is_empty() {
                return Err(StoreError::Conflict(
                    "The agent is no member of this private channel".to_owned(),
                ));
            }
        }
    }
    sqlx::query("UPDATE channels SET last_activity_at = ? WHERE id = ?")
        .bind(fmt_time(now()))
        .bind(channel.id.to_string())
        .execute(&mut *conn)
        .await?;
    Ok(())
}

/// Put labels on a task, which are made when they are not there, and tell their
/// names in order.
async fn tag_on(
    conn: &mut AnyConnection,
    company: Uuid,
    task: Uuid,
    tags: &[String],
    stamp: &str,
) -> StoreResult<BTreeSet<String>> {
    let names: BTreeSet<String> = tags
        .iter()
        .map(|name| name.trim().to_owned())
        .filter(|name| !name.is_empty())
        .collect();
    for name in &names {
        sqlx::query(
            "INSERT INTO labels (id, company_id, name, color, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, ?) ON CONFLICT DO NOTHING",
        )
        .bind(new_id().to_string())
        .bind(company.to_string())
        .bind(name.clone())
        .bind(LABEL_COLOR)
        .bind(stamp.to_owned())
        .bind(stamp.to_owned())
        .execute(&mut *conn)
        .await?;
        sqlx::query(
            "INSERT INTO issue_labels (issue_id, label_id, company_id, created_at) \
             SELECT ?, id, company_id, ? FROM labels WHERE company_id = ? AND name = ? \
             ON CONFLICT DO NOTHING",
        )
        .bind(task.to_string())
        .bind(stamp.to_owned())
        .bind(company.to_string())
        .bind(name.clone())
        .execute(&mut *conn)
        .await?;
    }
    Ok(names)
}

/// Which labels somebody looks for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LabelFilter {
    /// With any value, or as one without.
    Has(String),
    /// With one of these values.
    Is(String, Vec<String>),
}

/// From where on a list begins.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ThreadsAfter {
    /// Something happened there after this entry in the log.
    Event(i64),
    /// They were filed after this one.
    Task(Uuid),
    /// They were changed after this time, or somebody answered.
    Time(String),
}

#[derive(Debug, Clone, Default)]
pub struct ThreadQuery {
    /// Only in these, else everywhere.
    pub channels: Option<Vec<Uuid>>,
    pub statuses: Vec<IssueStatus>,
    pub labels: Vec<LabelFilter>,
    pub after: Option<ThreadsAfter>,
    pub project: Option<Uuid>,
    /// Those of this agent.
    pub agent: Option<Uuid>,
    /// Those that a program made by this name, in small letters.
    pub profile: Option<String>,
    /// Those that can be begun and that nobody has.
    pub is_ready: bool,
    /// Not what was only said in a channel.
    pub only_tasks: bool,
    pub limit: i64,
}

/// Who took a task, if anybody has it. The secret is not told.
#[derive(Debug, Clone, Default)]
pub struct TaskClaim {
    /// One more each time that it is taken.
    pub epoch: i64,
    pub attempts: i64,
    pub agent: Option<Uuid>,
    pub user: Option<String>,
    pub profile: Option<String>,
    pub expires_at: Option<String>,
}

/// A task as programs see it.
#[derive(Debug, Clone)]
pub struct ProgramTask {
    pub id: Uuid,
    pub identifier: Option<String>,
    pub title: String,
    pub description: Option<String>,
    pub status: String,
    pub scope: String,
    pub priority: String,
    pub channel: Option<(Uuid, String)>,
    pub project: Option<Uuid>,
    pub assignee_agent: Option<Uuid>,
    pub assignee_user: Option<String>,
    pub profile: Option<String>,
    pub labels: Value,
    /// Who has it for now, and until when.
    pub claim: TaskClaim,
    pub tags: Vec<String>,
    pub blocks: Value,
    /// What its result has to be like.
    pub result_schema: Option<String>,
    /// Those that are not done.
    pub blockers: Vec<Uuid>,
    /// The last entry of the log about it.
    pub seq: Option<i64>,
    pub created_at: String,
    pub updated_at: String,
    pub replies: i64,
    pub last_reply: Option<Reply>,
}

#[derive(Debug, Clone)]
pub struct Reply {
    pub id: Uuid,
    pub body: String,
    pub author_type: Option<String>,
    pub author_agent: Option<Uuid>,
    pub author_user: Option<String>,
    /// The name by which a program made it.
    pub profile: Option<String>,
    pub labels: Value,
    pub blocks: Value,
    pub is_internal: bool,
    /// An agent that is not trusted made it: not for all to read.
    pub is_quarantined: bool,
    pub created_at: String,
}

const REPLY: &str = "SELECT m.issue_id AS task, m.id, m.body, m.author_type, m.author_agent_id, \
     m.author_user_id, m.actor_profile, m.kv_labels, m.schema_blocks, m.no_sync, m.created_at, \
     COALESCE(JSON_EXTRACT(m.source_trust, '$.disposition') = 'quarantined', 0) AS quarantined \
     FROM issue_comments m";

fn reply(row: &AnyRow) -> StoreResult<Reply> {
    Ok(Reply {
        id: parse_uuid("id", &text(row, "id")?)?,
        body: text(row, "body")?,
        author_type: opt_text(row, "author_type")?,
        author_agent: opt_uuid(row, "author_agent_id")?,
        author_user: opt_text(row, "author_user_id")?,
        profile: opt_text(row, "actor_profile")?,
        labels: json_text(row, "kv_labels")?,
        blocks: json_text(row, "schema_blocks")?,
        is_internal: int(row, "no_sync")? != 0,
        is_quarantined: int(row, "quarantined")? != 0,
        created_at: text(row, "created_at")?,
    })
}

fn opt_uuid(row: &AnyRow, column: &str) -> StoreResult<Option<Uuid>> {
    let id = opt_text(row, column)?;
    id.map(|id| parse_uuid(column, &id)).transpose()
}

fn program_task(row: &AnyRow) -> StoreResult<ProgramTask> {
    let channel = opt_uuid(row, "channel_id")?.zip(opt_text(row, "channel_path")?);
    let seq = int(row, "seq")?;
    Ok(ProgramTask {
        id: parse_uuid("id", &text(row, "id")?)?,
        identifier: opt_text(row, "identifier")?,
        title: text(row, "title")?,
        description: opt_text(row, "description")?,
        status: text(row, "status")?,
        scope: text(row, "scope")?,
        priority: text(row, "priority")?,
        channel,
        project: opt_uuid(row, "project_id")?,
        assignee_agent: opt_uuid(row, "assignee_agent_id")?,
        assignee_user: opt_text(row, "assignee_user_id")?,
        profile: opt_text(row, "created_by_profile")?,
        labels: json_text(row, "kv_labels")?,
        claim: TaskClaim {
            epoch: int(row, "claim_epoch")?,
            attempts: int(row, "claim_attempt_count")?,
            agent: opt_uuid(row, "claim_holder_agent_id")?,
            user: opt_text(row, "claim_holder_user_id")?,
            profile: opt_text(row, "claim_holder_profile")?,
            expires_at: opt_text(row, "claim_lease_expires_at")?,
        },
        tags: Vec::new(),
        blocks: json_text(row, "schema_blocks")?,
        result_schema: opt_text(row, "result_schema_ref")?,
        blockers: Vec::new(),
        seq: (seq > 0).then_some(seq),
        created_at: text(row, "created_at")?,
        updated_at: text(row, "updated_at")?,
        replies: int(row, "replies")?,
        last_reply: None,
    })
}

const TASK: &str = "SELECT i.id, i.identifier, i.title, i.description, i.status, i.scope, \
     i.priority, i.channel_id, zc.path AS channel_path, i.project_id, i.assignee_agent_id, \
     i.claim_epoch, i.claim_attempt_count, i.claim_holder_agent_id, i.claim_holder_user_id, \
     i.claim_holder_profile, i.claim_lease_expires_at, \
     i.assignee_user_id, i.created_by_profile, i.kv_labels, i.created_at, i.updated_at, \
     i.schema_blocks, i.result_schema_ref, \
     COALESCE((SELECT MAX(e.seq) FROM board_events e WHERE e.issue_id = i.id), 0) AS seq, \
     (SELECT COUNT(*) FROM issue_comments m WHERE m.issue_id = i.id AND m.deleted_at IS NULL) \
       AS replies \
     FROM issues i LEFT JOIN channels zc ON zc.id = i.channel_id";

/// Where the value of a label is. Its name has no quotes, which is checked.
fn label_path(name: &str) -> String {
    format!("$.\"{name}\"")
}

/// That a task `i` has these labels.
pub(crate) fn label_conditions(labels: &[LabelFilter], sql: &mut String, binds: &mut Vec<String>) {
    for label in labels {
        match label {
            LabelFilter::Has(name) => {
                sql.push_str(
                    " AND (JSON_TYPE(i.kv_labels, ?) IS NOT NULL OR EXISTS (SELECT 1 \
                         FROM issue_labels il JOIN labels l ON l.id = il.label_id \
                         WHERE il.issue_id = i.id AND l.name = ?))",
                );
                binds.extend([label_path(name), name.clone()]);
            }
            LabelFilter::Is(name, values) => {
                sql.push_str(&format!(
                    " AND JSON_EXTRACT(i.kv_labels, ?) IN ({})",
                    vec!["?"; values.len()].join(", ")
                ));
                binds.push(label_path(name));
                binds.extend(values.iter().cloned());
            }
        }
    }
}

/// What was filed before with a key, if anything was.
async fn filed_on(
    conn: &mut AnyConnection,
    company: Uuid,
    scope: &ReadScope,
    (key, digest): &(String, String),
) -> StoreResult<Option<Posted>> {
    let before: Option<(String, String)> = sqlx::query_as(
        "SELECT id, origin_fingerprint FROM issues WHERE company_id = ? \
         AND origin_kind = 'manual' AND origin_id = ? ORDER BY created_at, id LIMIT 1",
    )
    .bind(company.to_string())
    .bind(key.clone())
    .fetch_optional(&mut *conn)
    .await?;
    let Some((before, its_digest)) = before else {
        return Ok(None);
    };
    let before = parse_uuid("id", &before)?;
    let ids = BTreeSet::from([before]);
    let readable = readable_issue_ids_on(conn, company, scope, &ids).await?;
    if readable.is_empty() || its_digest != *digest {
        return Ok(Some(Posted::KeyIsUsed));
    }
    let task = Store::get_issue_on(&mut *conn, before).await?;
    Ok(Some(Posted::Before(task)))
}

impl Store {
    /// What was filed before with this key and digest. To be asked before all
    /// else, as what was allowed then can be refused by now.
    pub async fn filed_before(
        &self,
        company: Uuid,
        scope: &ReadScope,
        once: &(String, String),
    ) -> StoreResult<Option<Posted>> {
        let mut conn = self.pool().acquire().await?;
        filed_on(&mut conn, company, scope, once).await
    }

    /// Make a task and file it in a channel (`creator.post`), all or nothing.
    pub async fn create_post(
        &self,
        company: Uuid,
        id: Uuid,
        new: &NewIssue,
        creator: &IssueCreator,
    ) -> StoreResult<Posted> {
        let mut tx = self.begin_tree_write(company).await?;
        let post = creator.post.as_ref();
        if let Some((post, once)) =
            post.and_then(|post| post.once.as_ref().map(|once| (post, once)))
            && let Some(before) = filed_on(&mut tx, company, &post.scope, once).await?
        {
            return Ok(before);
        }
        let trust = creator.trust.as_ref();
        Self::create_issue_in_tx(&mut tx, company, id, new, creator, trust).await?;
        let task = Self::get_issue_on(&mut *tx, id).await?;
        tx.commit().await?;
        Ok(Posted::New(task))
    }

    /// The tasks that one may read, the newest first.
    pub async fn tasks_for_programs(
        &self,
        company: Uuid,
        scope: &ReadScope,
        query: &ThreadQuery,
    ) -> StoreResult<Vec<ProgramTask>> {
        let mut binds = vec![company.to_string()];
        let marks = |count: usize| vec!["?"; count].join(", ");
        let mut sql = format!("{TASK} WHERE i.company_id = ? AND i.hidden_at IS NULL");
        if let Some(channels) = &query.channels {
            if channels.is_empty() {
                return Ok(Vec::new());
            }
            sql.push_str(&format!(" AND i.channel_id IN ({})", marks(channels.len())));
            binds.extend(channels.iter().map(Uuid::to_string));
        }
        for (column, wanted) in [
            ("project_id", query.project),
            ("assignee_agent_id", query.agent),
        ] {
            if let Some(id) = wanted {
                sql.push_str(&format!(" AND i.{column} = ?"));
                binds.push(id.to_string());
            }
        }
        if let Some(profile) = &query.profile {
            sql.push_str(" AND LOWER(i.created_by_profile) = ?");
            binds.push(profile.clone());
        }
        if query.is_ready {
            sql.push_str(
                " AND i.status = 'todo' AND i.assignee_agent_id IS NULL \
                 AND i.assignee_user_id IS NULL AND i.conversation_agent_id IS NULL \
                 AND i.claim_token_hash IS NULL AND i.claim_lease_expires_at IS NULL \
                 AND NOT EXISTS (SELECT 1 FROM issue_relations r \
                   JOIN issues b ON b.id = r.issue_id \
                   WHERE r.company_id = i.company_id AND r.type = 'blocks' \
                     AND r.related_issue_id = i.id AND b.status <> 'done')",
            );
        }
        if query.only_tasks {
            sql.push_str(
                " AND NOT (i.scope = 'channel' AND i.status = 'backlog' \
                 AND i.assignee_agent_id IS NULL AND i.assignee_user_id IS NULL)",
            );
        }
        if !query.statuses.is_empty() {
            sql.push_str(&format!(
                " AND i.status IN ({})",
                marks(query.statuses.len())
            ));
            binds.extend(query.statuses.iter().map(|one| one.as_str().to_owned()));
        }
        label_conditions(&query.labels, &mut sql, &mut binds);
        match &query.after {
            None => {}
            Some(ThreadsAfter::Event(seq)) => {
                sql.push_str(
                    " AND EXISTS (SELECT 1 FROM board_events e WHERE e.issue_id = i.id \
                     AND e.seq > CAST(? AS INTEGER))",
                );
                binds.push(seq.to_string());
            }
            Some(ThreadsAfter::Task(task)) => {
                sql.push_str(
                    " AND i.issue_number > (SELECT b.issue_number FROM issues b \
                     WHERE b.id = ? AND b.company_id = i.company_id)",
                );
                binds.push(task.to_string());
            }
            Some(ThreadsAfter::Time(time)) => {
                sql.push_str(
                    " AND (i.updated_at > ? OR EXISTS (SELECT 1 FROM issue_comments n \
                     WHERE n.issue_id = i.id AND n.deleted_at IS NULL AND n.created_at > ?))",
                );
                binds.extend([time.clone(), time.clone()]);
            }
        }
        let readable = issue_read_condition("i", scope);
        sql.push_str(&format!(
            " AND {} ORDER BY i.issue_number DESC, i.id DESC LIMIT {}",
            readable.sql, query.limit
        ));
        binds.extend(readable.binds);
        self.program_tasks(sql, binds).await
    }

    /// One task as programs see it. Whether they may is asked before.
    pub async fn program_task(&self, company: Uuid, task: Uuid) -> StoreResult<ProgramTask> {
        let sql = format!("{TASK} WHERE i.company_id = ? AND i.id = ?");
        let binds = vec![company.to_string(), task.to_string()];
        let mut all = self.program_tasks(sql, binds).await?;
        all.pop()
            .ok_or_else(|| StoreError::NotFound(format!("issue {task}")))
    }

    /// What was said on a task that can have data in it, first what names this
    /// schema, and of that the last. What an agent without trust said is only
    /// for that agent.
    pub async fn replies_with_data(
        &self,
        task: Uuid,
        schema: &str,
        reader: Option<Uuid>,
    ) -> StoreResult<Vec<Reply>> {
        let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
            "{REPLY} WHERE m.issue_id = ? AND m.deleted_at IS NULL \
             AND (m.schema_blocks <> '[]' OR LOWER(m.body) LIKE '%schema=%') \
             AND (COALESCE(JSON_EXTRACT(m.source_trust, '$.disposition'), '') <> 'quarantined' \
               OR m.author_agent_id = ?) \
             ORDER BY CASE WHEN m.schema_blocks LIKE ? THEN 0 \
               WHEN LOWER(m.body) LIKE ? THEN 1 ELSE 2 END, \
               m.created_at DESC, m.id DESC LIMIT {MOST_WITH_DATA}"
        )))
        .bind(task.to_string())
        .bind(reader.map(|id| id.to_string()))
        .bind(format!("%\"schema\":\"{schema}\"%"))
        .bind(format!("%schema={schema}%"))
        .fetch_all(self.pool())
        .await?;
        rows.iter().map(reply).collect()
    }

    /// Where these tasks are filed, and the labels and the data that they have,
    /// by their ids.
    pub async fn data_of_tasks(&self, tasks: &[Uuid]) -> StoreResult<BTreeMap<Uuid, Value>> {
        let tasks: Vec<String> = tasks.iter().map(Uuid::to_string).collect();
        let mut all = BTreeMap::new();
        for some in tasks.chunks(ID_CHUNK) {
            let sql = format!(
                "SELECT i.id, i.scope, i.channel_id, c.path, i.kv_labels, i.schema_blocks, \
                   i.result_schema_ref, i.unblock_descriptor, i.blocked_transition_at, \
                   i.title_needs_generation \
                 FROM issues i LEFT JOIN channels c ON c.id = i.channel_id WHERE i.id IN ({})",
                vec!["?"; some.len()].join(", ")
            );
            let mut query = sqlx::query(sqlx::AssertSqlSafe(sql));
            for id in some {
                query = query.bind(id.clone());
            }
            for row in query.fetch_all(self.pool()).await? {
                let data = json!({
                    "scope": text(&row, "scope")?,
                    "channelId": opt_text(&row, "channel_id")?,
                    "channelPath": opt_text(&row, "path")?,
                    "kvLabels": redact_value(&json_text(&row, "kv_labels")?),
                    "schemaBlocks": redact_value(&json_text(&row, "schema_blocks")?),
                    "resultSchemaRef": opt_text(&row, "result_schema_ref")?,
                    "unblockDescriptor": redact_value(&opt_json_or_null(&row, "unblock_descriptor")?),
                    "blockedTransitionAt": opt_text(&row, "blocked_transition_at")?,
                    "titleNeedsGeneration": int(&row, "title_needs_generation")? != 0,
                });
                all.insert(parse_uuid("id", &text(&row, "id")?)?, data);
            }
        }
        Ok(all)
    }

    /// Which tasks are in one of these channels, or anywhere, and have these
    /// labels. Who may read them is asked elsewhere.
    pub async fn tasks_with(
        &self,
        company: Uuid,
        channels: Option<&[Uuid]>,
        labels: &[LabelFilter],
    ) -> StoreResult<BTreeSet<Uuid>> {
        let mut sql = "SELECT i.id FROM issues i WHERE i.company_id = ?".to_owned();
        let mut binds = vec![company.to_string()];
        if let Some(channels) = channels {
            if channels.is_empty() {
                return Ok(BTreeSet::new());
            }
            let marks = vec!["?"; channels.len()].join(", ");
            sql.push_str(&format!(" AND i.channel_id IN ({marks})"));
            binds.extend(channels.iter().map(Uuid::to_string));
        }
        label_conditions(labels, &mut sql, &mut binds);
        let mut query = sqlx::query_scalar::<_, String>(sqlx::AssertSqlSafe(sql));
        for bind in binds {
            query = query.bind(bind);
        }
        let ids = query.fetch_all(self.pool()).await?;
        ids.iter().map(|id| parse_uuid("id", id)).collect()
    }

    /// The paths of the channels in which these tasks are. One that is in none
    /// is not there.
    pub async fn channels_of_tasks(
        &self,
        company: Uuid,
        tasks: &BTreeSet<Uuid>,
    ) -> StoreResult<BTreeMap<Uuid, String>> {
        let tasks: Vec<String> = tasks.iter().map(Uuid::to_string).collect();
        let mut all = BTreeMap::new();
        for some in tasks.chunks(ID_CHUNK) {
            let sql = format!(
                "SELECT i.id, c.path FROM issues i JOIN channels c ON c.id = i.channel_id \
                 WHERE i.company_id = ? AND i.id IN ({})",
                vec!["?"; some.len()].join(", ")
            );
            let mut query = sqlx::query_as::<_, (String, String)>(sqlx::AssertSqlSafe(sql))
                .bind(company.to_string());
            for id in some {
                query = query.bind(id.clone());
            }
            for (id, path) in query.fetch_all(self.pool()).await? {
                all.insert(parse_uuid("id", &id)?, path);
            }
        }
        Ok(all)
    }

    /// All that was said on a task, the oldest first.
    pub async fn task_replies(&self, task: Uuid) -> StoreResult<Vec<Reply>> {
        let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
            "{REPLY} WHERE m.issue_id = ? AND m.deleted_at IS NULL ORDER BY m.created_at, m.id"
        )))
        .bind(task.to_string())
        .fetch_all(self.pool())
        .await?;
        rows.iter().map(reply).collect()
    }

    /// One answer on a task, as programs see it.
    pub async fn task_reply(&self, task: Uuid, id: Uuid) -> StoreResult<Reply> {
        let row = sqlx::query(sqlx::AssertSqlSafe(format!(
            "{REPLY} WHERE m.issue_id = ? AND m.id = ? AND m.deleted_at IS NULL"
        )))
        .bind(task.to_string())
        .bind(id.to_string())
        .fetch_optional(self.pool())
        .await?;
        let row = row.ok_or_else(|| StoreError::NotFound(format!("comment {id}")))?;
        reply(&row)
    }

    /// What this agent or person said there before with a key of their own.
    pub async fn said_before(
        &self,
        task: Uuid,
        (agent, user): (Option<Uuid>, Option<&str>),
        key: &str,
    ) -> StoreResult<Option<Uuid>> {
        let id: Option<String> = sqlx::query_scalar(
            "SELECT id FROM issue_comments WHERE issue_id = ? AND client_request_id = ? \
             AND COALESCE(author_agent_id, '') = ? AND COALESCE(author_user_id, '') = ? \
             AND deleted_at IS NULL LIMIT 1",
        )
        .bind(task.to_string())
        .bind(key.to_owned())
        .bind(agent.map(|id| id.to_string()).unwrap_or_default())
        .bind(user.unwrap_or_default().to_owned())
        .fetch_optional(self.pool())
        .await?;
        id.map(|id| parse_uuid("id", &id)).transpose()
    }

    async fn program_tasks(
        &self,
        sql: String,
        binds: Vec<String>,
    ) -> StoreResult<Vec<ProgramTask>> {
        let mut query = sqlx::query(sqlx::AssertSqlSafe(sql));
        for bind in binds {
            query = query.bind(bind);
        }
        let rows = query.fetch_all(self.pool()).await?;
        let mut tasks: Vec<ProgramTask> =
            rows.iter().map(program_task).collect::<StoreResult<_>>()?;
        let at: BTreeMap<String, usize> = tasks
            .iter()
            .enumerate()
            .map(|(at, task)| (task.id.to_string(), at))
            .collect();
        if at.is_empty() {
            return Ok(tasks);
        }
        let marks = vec!["?"; at.len()].join(", ");
        let all = async |sql: String| {
            let mut query = sqlx::query(sqlx::AssertSqlSafe(sql));
            for id in at.keys() {
                query = query.bind(id.clone());
            }
            query.fetch_all(self.pool()).await
        };
        let tags = format!(
            "SELECT il.issue_id AS task, l.name FROM issue_labels il \
             JOIN labels l ON l.id = il.label_id WHERE il.issue_id IN ({marks}) ORDER BY l.name"
        );
        for row in all(tags).await? {
            if let Some(at) = at.get(&text(&row, "task")?) {
                tasks[*at].tags.push(text(&row, "name")?);
            }
        }
        let blockers = format!(
            "SELECT r.related_issue_id AS task, b.id FROM issue_relations r \
             JOIN issues b ON b.id = r.issue_id AND b.company_id = r.company_id \
             WHERE r.type = 'blocks' AND b.status <> 'done' AND r.related_issue_id IN ({marks}) \
             ORDER BY b.issue_number"
        );
        for row in all(blockers).await? {
            if let Some(at) = at.get(&text(&row, "task")?) {
                let blocker = parse_uuid("id", &text(&row, "id")?)?;
                tasks[*at].blockers.push(blocker);
            }
        }
        let replies = format!(
            "{REPLY} WHERE m.issue_id IN ({marks}) AND m.id = (SELECT x.id FROM issue_comments x \
               WHERE x.issue_id = m.issue_id AND x.deleted_at IS NULL \
               ORDER BY x.created_at DESC, x.id DESC LIMIT 1)"
        );
        for row in all(replies).await? {
            if let Some(at) = at.get(&text(&row, "task")?) {
                tasks[*at].last_reply = Some(reply(&row)?);
            }
        }
        Ok(tasks)
    }
}
