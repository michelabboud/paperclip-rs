//! The one rule for who may read a task (W2-17, plan
//! `docs/plans/parity/w2-17-task-privacy.md`). Mirrors TS
//! `issuePrivacyCondition` (`authorization.ts:668-803`).
//!
//! Every reader uses [`issue_read_condition`]: single reads, batches
//! and lists. It covers task privacy and personal chats; the company
//! fence belongs to the caller.

use std::collections::BTreeSet;

use serde_json::Value;
use sqlx::AnyConnection;
use uuid::Uuid;

use super::decision_queues::{SourceReader, source_read_condition};
use super::{NewIssue, Store, StoreResult, fmt_time, new_id, now, parse_uuid};

/// SQLite's bind limit is far above this, with room for the rule's own.
pub(crate) const ID_CHUNK: usize = 500;

/// Who is reading, resolved from verified credentials.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReadScope {
    /// Internal work that answers no caller.
    System,
    /// Trusted local board or an effective instance administrator, by
    /// user ID: past task privacy, but not into others' personal chats.
    Admin(String),
    /// A signed-in person whose company membership is already checked.
    User(String),
    /// An agent. With a person behind it, both must be allowed.
    Agent {
        agent_id: Uuid,
        on_behalf_of: Option<String>,
    },
}

/// A boolean SQL expression and its bound values, in order.
#[derive(Debug, Clone)]
pub struct ReadCondition {
    pub sql: String,
    pub binds: Vec<String>,
}

impl ReadCondition {
    /// Both, with the bound values in the order of the text.
    fn and(mut self, other: ReadCondition) -> ReadCondition {
        self.sql = format!("({} AND {})", self.sql, other.sql);
        self.binds.extend(other.binds);
        self
    }
}

pub(super) fn private_project(alias: &str) -> String {
    format!(
        "EXISTS (SELECT 1 FROM projects pp WHERE pp.id = {alias}.project_id \
         AND pp.company_id = {alias}.company_id AND pp.visibility <> 'open')"
    )
}

/// How far up the rule looks for what is private above a task. What is further
/// up gives no rights and shuts nobody out; tasks are never that deep.
const DEEPEST: usize = 1000;

/// A task and what is private above it, as `walk` with how far up each is.
fn walk_up(from: &str) -> String {
    let private = private_project("p");
    format!(
        "WITH RECURSIVE walk (id, up) AS (\
           {from} \
           UNION \
           SELECT p.id, w.up + 1 FROM walk w JOIN issues c ON c.id = w.id \
             JOIN issues p ON p.id = c.privacy_parent_issue_id \
               AND p.company_id = c.company_id \
           WHERE w.up < {DEEPEST} AND (p.visibility <> 'open' OR {private}))"
    )
}

/// The walked task `n` is in a private channel in which somebody, bound twice,
/// is not.
fn shut_out(kind: &'static str) -> String {
    format!(
        "EXISTS (SELECT 1 FROM channels ch WHERE ch.id = n.channel_id \
           AND ch.visibility = 'private' AND NOT {})",
        in_channel("ch", kind)
    )
}

/// Rule for one principal. Two-valued, so it is safe under `NOT`.
///
/// Whoever is not in the private channel of a task reads neither that nor what
/// is below it, whatever else they have. Else they read what is theirs, shared
/// with them or in their private project, with what is below; what nothing
/// makes private; and what is private only by a channel, which is so when the
/// topmost private task is (`closed_by_channel`, which counts only while its
/// channel is private) and no private project is on the way.
fn principal_condition(alias: &str, kind: &'static str, id: &str, out: &mut Vec<String>) -> String {
    let (own, own_binds) = if kind == "agent" {
        ("COALESCE(n.assignee_agent_id = ?, FALSE)", 1)
    } else {
        (
            "COALESCE(n.responsible_user_id = ?, FALSE) \
             OR COALESCE(n.created_by_user_id = ?, FALSE) \
             OR COALESCE(n.assignee_user_id = ?, FALSE)",
            3,
        )
    };
    // Twice for the channel, then their own rights, a grant and the member row
    // of a private project.
    out.extend(std::iter::repeat_n(id.to_owned(), own_binds + 4));
    let row_private = private_project(alias);
    let node_private = private_project("n");
    let shut = shut_out(kind);
    let walk = walk_up(&format!("SELECT {alias}.id, 1"));
    // 2 for a private project, 1 for a private task.
    let closed = format!(
        "MAX(CASE WHEN {node_private} THEN 2 WHEN n.visibility <> 'open' THEN 1 ELSE 0 END)"
    );
    // One walk that answers all: several would be more tables than a rule for
    // many kinds of things can have.
    format!(
        "(({alias}.visibility = 'open' AND {alias}.privacy_parent_issue_id IS NULL \
           AND {alias}.channel_id IS NULL AND NOT {row_private}) \
         OR ({walk} \
           SELECT MAX({shut}) = 0 AND (MAX({own} \
             OR EXISTS (SELECT 1 FROM issue_access_grants g \
                  WHERE g.issue_id = n.id AND g.subject_type = '{kind}' \
                    AND g.subject_id = ? AND g.revoked_at IS NULL) \
             OR EXISTS (SELECT 1 FROM project_access_members m \
                  JOIN projects mp ON mp.id = m.project_id AND mp.company_id = m.company_id \
                  WHERE mp.id = n.project_id AND mp.company_id = n.company_id \
                    AND mp.visibility <> 'open' \
                    AND m.subject_type = '{kind}' AND m.subject_id = ?)) = 1 \
             OR {closed} = 0 \
             OR ({closed} = 1 AND MAX(walk.up * n.closed_by_channel * EXISTS (\
                  SELECT 1 FROM channels cc WHERE cc.id = n.channel_id \
                    AND cc.visibility = 'private')) = MAX(walk.up))) \
           FROM walk JOIN issues n ON n.id = walk.id))"
    )
}

/// Whether somebody, bound twice, made this channel or is a member of it.
fn in_channel(alias: &str, kind: &'static str) -> String {
    let made = if kind == "agent" {
        "created_by_agent_id"
    } else {
        "created_by_user_id"
    };
    format!(
        "(COALESCE({alias}.{made} = ?, FALSE) OR EXISTS (SELECT 1 FROM channel_access_members cm \
         WHERE cm.channel_id = {alias}.id AND cm.subject_type = '{kind}' AND cm.subject_id = ?))"
    )
}

/// A personal chat belongs to its person and its own agent, for
/// administrators too (TS `dashboardConversationCondition`). An agent
/// acting for a person must act for that one. Two-valued.
fn personal_chat_condition(alias: &str, scope: &ReadScope, out: &mut Vec<String>) -> String {
    let owner = format!("{alias}.conversation_user_id");
    let mut is = |column: &str, id: String| {
        out.push(id);
        format!("COALESCE({column} = ?, FALSE)")
    };
    let allowed = match scope {
        ReadScope::System => return "TRUE".to_owned(),
        ReadScope::Admin(id) | ReadScope::User(id) => is(&owner, id.clone()),
        ReadScope::Agent {
            agent_id,
            on_behalf_of,
        } => {
            let own = is(
                &format!("{alias}.conversation_agent_id"),
                agent_id.to_string(),
            );
            match on_behalf_of {
                None => own,
                Some(person) => format!("({own} AND {})", is(&owner, person.clone())),
            }
        }
    };
    // `local-board` is an owner here: the local operator's own chats.
    format!("({owner} IS NULL OR {allowed})")
}

/// A task that is personal, such as a conversation about somebody's dashboard,
/// belongs to that person and to the agent it is given to, for administrators
/// too (TS `dashboardConversationCondition`). Two-valued.
fn personal_task_condition(alias: &str, scope: &ReadScope, out: &mut Vec<String>) -> String {
    let mut is = |column: &str, id: String| {
        out.push(id);
        format!("COALESCE({alias}.{column} = ?, FALSE)")
    };
    let allowed = match scope {
        ReadScope::System => return "TRUE".to_owned(),
        ReadScope::Admin(id) | ReadScope::User(id) => is("personal_to", id.clone()),
        ReadScope::Agent {
            agent_id,
            on_behalf_of,
        } => {
            let own = is("assignee_agent_id", agent_id.to_string());
            match on_behalf_of {
                None => own,
                Some(person) => format!("({own} AND {})", is("personal_to", person.clone())),
            }
        }
    };
    format!("({alias}.personal_to IS NULL OR {allowed})")
}

/// The rule as SQL over an `issues` row named `alias`. The alias is
/// ours, never input; everything else is bound.
///
/// A task to write a text for others holds what the writer was told, and its
/// run what it read. Some of that can be closed later, so when nobody works
/// on it any more it is there for administrators only.
pub fn issue_read_condition(alias: &'static str, scope: &ReadScope) -> ReadCondition {
    let mut condition = task_read_condition(alias, scope);
    if !matches!(scope, ReadScope::System | ReadScope::Admin(_)) {
        condition.sql = format!(
            "({} AND ({alias}.reads_open_only = 0 OR EXISTS (SELECT 1 FROM heartbeat_runs wr \
             WHERE wr.issue_id = {alias}.id \
               AND wr.status IN ('queued', 'running', 'scheduled_retry'))))",
            condition.sql
        );
    }
    condition
}

/// The rule without what holds for tasks that write for others.
fn task_read_condition(alias: &'static str, scope: &ReadScope) -> ReadCondition {
    let mut binds = Vec::new();
    let personal = personal_chat_condition(alias, scope, &mut binds);
    let own = personal_task_condition(alias, scope, &mut binds);
    let privacy = match scope {
        ReadScope::System | ReadScope::Admin(_) => "TRUE".to_owned(),
        ReadScope::User(id) => principal_condition(alias, "user", id, &mut binds),
        ReadScope::Agent {
            agent_id,
            on_behalf_of,
        } => {
            let mut sql = principal_condition(alias, "agent", &agent_id.to_string(), &mut binds);
            if let Some(person) = on_behalf_of {
                let both = principal_condition(alias, "user", person, &mut binds);
                binds.push(person.clone());
                sql = format!(
                    "({sql} AND {both} AND EXISTS (SELECT 1 FROM company_memberships cm \
                     WHERE cm.company_id = {alias}.company_id AND cm.principal_type = 'user' \
                       AND cm.principal_id = ? AND cm.status = 'active'))"
                );
            }
            sql
        }
    };
    ReadCondition {
        sql: format!("({personal} AND {own} AND {privacy})"),
        binds,
    }
}

/// The tasks a workspace has held, by id, in its metadata. Whoever ties a
/// task to one writes it there too, as the tie goes with the task.
pub const WORKSPACE_TASKS: &str = "_issuePrivacySources";

/// An execution workspace, as `w`: its project, and every task that works in
/// it, that it was made for, or that it is known to have held. One of those
/// that is gone can no longer be asked, so it hides the workspace (TS
/// `executionWorkspaceReadSqlCondition`). A task that wrote a text there does
/// not close it.
pub fn workspace_read_condition(scope: &ReadScope) -> ReadCondition {
    let project = project_read_condition("p", scope);
    let needed = format!(
        "SELECT t.id AS id, 0 AS strict FROM issues t \
           WHERE t.company_id = w.company_id AND t.execution_workspace_id = w.id \
         UNION ALL SELECT w.source_issue_id, 0 \
         UNION ALL SELECT held.key, 1 FROM json_each(CASE WHEN json_valid(w.metadata_json) \
           THEN w.metadata_json ELSE '{{}}' END, '$.{WORKSPACE_TASKS}') held"
    );
    let tasks = all_readable(&needed, "w.company_id", &task_read_condition("i", scope));
    let sql = format!(
        "(w.project_id IS NULL OR EXISTS (SELECT 1 FROM projects p \
           WHERE p.id = w.project_id AND p.company_id = w.company_id AND {})) AND {}",
        project.sql, tasks.sql,
    );
    let mut binds = project.binds;
    binds.extend(tasks.binds);
    ReadCondition { sql, binds }
}

/// Who may read a project (TS `projectPrivacyCondition`): anyone when
/// it is open, else its access members; an agent and its person both.
/// Reading a task never grants its project.
pub fn project_read_condition(alias: &'static str, scope: &ReadScope) -> ReadCondition {
    let mut binds = Vec::new();
    let mut member = |kind: &'static str, id: &str| {
        binds.push(id.to_owned());
        format!(
            "({alias}.visibility = 'open' OR EXISTS (SELECT 1 FROM project_access_members m \
             WHERE m.company_id = {alias}.company_id AND m.project_id = {alias}.id \
               AND m.subject_type = '{kind}' AND m.subject_id = ?))"
        )
    };
    let sql = match scope {
        ReadScope::System | ReadScope::Admin(_) => "TRUE".to_owned(),
        ReadScope::User(id) => member("user", id),
        ReadScope::Agent {
            agent_id,
            on_behalf_of,
        } => {
            let own = member("agent", &agent_id.to_string());
            match on_behalf_of {
                None => own,
                Some(person) => {
                    let both = member("user", person);
                    binds.push(person.clone());
                    format!(
                        "({own} AND {both} AND EXISTS (SELECT 1 FROM company_memberships cm \
                         WHERE cm.company_id = {alias}.company_id AND cm.principal_type = 'user' \
                           AND cm.principal_id = ? AND cm.status = 'active'))"
                    )
                }
            }
        }
    };
    ReadCondition { sql, binds }
}

/// Who may read a channel (TS `canAccessChannel`): anyone when it is open, else
/// whoever made it and its members. As with projects, an agent and its person
/// both have to be.
pub(crate) fn channel_read_condition(alias: &'static str, scope: &ReadScope) -> ReadCondition {
    let mut binds = Vec::new();
    let mut one = |kind: &'static str, id: &str| {
        binds.extend([id.to_owned(), id.to_owned()]);
        format!(
            "({alias}.visibility = 'open' OR {})",
            in_channel(alias, kind)
        )
    };
    let sql = match scope {
        ReadScope::System | ReadScope::Admin(_) => "TRUE".to_owned(),
        ReadScope::User(id) => one("user", id),
        ReadScope::Agent {
            agent_id,
            on_behalf_of,
        } => {
            let own = one("agent", &agent_id.to_string());
            match on_behalf_of {
                None => own,
                Some(person) => {
                    let both = one("user", person);
                    binds.push(person.clone());
                    format!(
                        "({own} AND {both} AND EXISTS (SELECT 1 FROM company_memberships m \
                         WHERE m.company_id = {alias}.company_id AND m.principal_type = 'user' \
                           AND m.principal_id = ? AND m.status = 'active'))"
                    )
                }
            }
        }
    };
    ReadCondition { sql, binds }
}

/// Who may read a run (TS `canActorReadHeartbeatRun`): whoever may
/// read its task. A run of the company itself is open; one whose task
/// is gone is not. In a run by its timer an agent looks at all of its tasks,
/// private ones too, so that is for the person it works for, administrators
/// and the agent while it works for the same person.
pub(crate) fn run_read_condition(alias: &'static str, scope: &ReadScope) -> ReadCondition {
    if *scope == ReadScope::System {
        return ReadCondition {
            sql: "TRUE".to_owned(),
            binds: Vec::new(),
        };
    }
    let issue = issue_read_condition("i", scope);
    let mut condition = company_run_condition(alias, scope);
    condition.binds.extend(issue.binds);
    condition.sql = format!(
        "({} OR EXISTS (SELECT 1 FROM issues i \
         WHERE i.id = {alias}.issue_id AND i.company_id = {alias}.company_id AND {}))",
        condition.sql, issue.sql
    );
    condition
}

/// The run in `alias` has no task, and is readable.
fn company_run_condition(alias: &'static str, scope: &ReadScope) -> ReadCondition {
    // Never null, as this is asked with NOT too.
    let person =
        format!("({alias}.responsible_user_id IS NOT NULL AND {alias}.responsible_user_id = ?)");
    let (own, binds) = match scope {
        ReadScope::System | ReadScope::Admin(_) => ("TRUE".to_owned(), Vec::new()),
        ReadScope::User(id) => (person, vec![id.clone()]),
        ReadScope::Agent {
            agent_id,
            on_behalf_of,
        } => {
            let agent = format!("{alias}.agent_id = ?");
            match on_behalf_of {
                None => (agent, vec![agent_id.to_string()]),
                // Not what it did for somebody else.
                Some(id) => (
                    format!("({agent} AND {person})"),
                    vec![agent_id.to_string(), id.clone()],
                ),
            }
        }
    };
    ReadCondition {
        sql: format!(
            "({alias}.scope_kind = 'company' \
             AND ({alias}.invocation_source <> 'timer' OR {own}))"
        ),
        binds,
    }
}

/// Who may read what an agent said about its work (P95): whoever may read its
/// task, and of a run without one whoever may read that. Nobody, when the task
/// is gone. `alias` is an `agent_commentary` row.
pub(crate) fn commentary_read_condition(alias: &'static str, scope: &ReadScope) -> ReadCondition {
    let run = company_run_condition("hr", scope);
    let issue = issue_read_condition("i", scope);
    let mut binds = run.binds;
    binds.extend(issue.binds);
    ReadCondition {
        sql: format!(
            "(({alias}.issue_id IS NULL AND EXISTS (SELECT 1 FROM heartbeat_runs hr \
             WHERE hr.id = {alias}.run_id AND hr.company_id = {alias}.company_id AND {})) \
             OR EXISTS (SELECT 1 FROM issues i WHERE i.id = {alias}.issue_id \
               AND i.company_id = {alias}.company_id AND {}))",
            run.sql, issue.sql
        ),
        binds,
    }
}

/// Who may read what a tool did: whoever may read the task and the run
/// it was called for (D80). A call without either is the company's own.
/// `alias` is a `tool_invocations` or `tool_call_events` row.
pub(crate) fn tool_call_condition(alias: &str, scope: &ReadScope) -> ReadCondition {
    let mut issue = named_issue_condition(alias, scope);
    let run = run_read_condition("hr", scope);
    issue.sql = format!(
        "({} AND NOT EXISTS (SELECT 1 FROM heartbeat_runs hr \
         WHERE hr.id = {alias}.run_id AND NOT {}))",
        issue.sql, run.sql
    );
    issue.binds.extend(run.binds);
    issue
}

/// The task in `alias.issue_id` is readable, or there is none.
fn named_issue_condition(alias: &str, scope: &ReadScope) -> ReadCondition {
    let issue = issue_read_condition("ti", scope);
    ReadCondition {
        sql: format!(
            "({alias}.issue_id IS NULL OR EXISTS (SELECT 1 FROM issues ti \
             WHERE ti.id = {alias}.issue_id AND ti.company_id = {alias}.company_id AND {}))",
            issue.sql
        ),
        binds: issue.binds,
    }
}

/// The call in `alias.invocation_id` is readable, or there is none.
fn named_call_condition(alias: &str, scope: &ReadScope) -> ReadCondition {
    let call = tool_call_condition("tc", scope);
    ReadCondition {
        sql: format!(
            "NOT EXISTS (SELECT 1 FROM tool_invocations tc \
             WHERE tc.id = {alias}.invocation_id AND NOT {})",
            call.sql
        ),
        binds: call.binds,
    }
}

/// Who may read a `tool_action_requests` row: whoever may read its task
/// and the call it holds back.
pub(crate) fn tool_request_read_condition(alias: &str, scope: &ReadScope) -> ReadCondition {
    named_issue_condition(alias, scope).and(named_call_condition(alias, scope))
}

/// Who may read a `tool_call_events` row.
pub(crate) fn tool_event_read_condition(alias: &str, scope: &ReadScope) -> ReadCondition {
    tool_call_condition(alias, scope).and(named_call_condition(alias, scope))
}

/// `scope` may read every task in `needed`, a query of ids as `id` with
/// `strict` 1 where one that is not there counts as hidden. The rule stands
/// in it once: SQLite takes 1000 tables in a statement, and the rule for an
/// agent and its person has 36.
fn all_readable(needed: &str, company: &str, issue: &ReadCondition) -> ReadCondition {
    ReadCondition {
        sql: format!(
            "NOT EXISTS (SELECT 1 FROM ({needed}) need \
             LEFT JOIN issues i ON i.id = need.id AND i.company_id = {company} \
             WHERE CASE WHEN i.id IS NULL THEN need.strict = 1 ELSE NOT {} END)",
            issue.sql
        ),
        binds: issue.binds.clone(),
    }
}

/// Who may read an approval (TS `approvalReadSqlCondition`): whoever
/// may read every task it is linked to or names in its payload. A task
/// that is named but does not exist hides it too. What is asked about the
/// budget of a project is for those who may read that.
pub(crate) fn approval_read_condition(alias: &'static str, scope: &ReadScope) -> ReadCondition {
    if *scope == ReadScope::System {
        return ReadCondition {
            sql: "TRUE".to_owned(),
            binds: Vec::new(),
        };
    }
    let named = |key: &str| {
        let id = format!("json_extract({alias}.payload, '$.{key}')");
        format!("SELECT LOWER(TRIM({id})) AS id, 1 AS strict WHERE {id} IS NOT NULL")
    };
    let needed = format!(
        "{} UNION ALL {} UNION ALL SELECT ia.issue_id, 0 FROM issue_approvals ia \
         WHERE ia.approval_id = {alias}.id AND ia.company_id = {alias}.company_id",
        named("issueId"),
        named("sourceIssueId"),
    );
    let issue = issue_read_condition("i", scope);
    let project = project_read_condition("j", scope);
    let of_project = ReadCondition {
        sql: format!(
            "NOT (COALESCE(json_extract({alias}.payload, '$.scopeType'), '') = 'project' \
             AND EXISTS (SELECT 1 FROM projects j WHERE j.company_id = {alias}.company_id \
               AND j.id = json_extract({alias}.payload, '$.scopeId') AND NOT {}))",
            project.sql
        ),
        binds: project.binds,
    };
    all_readable(&needed, &format!("{alias}.company_id"), &issue).and(of_project)
}

/// Who may read a decision: whoever may read the task it came from and
/// every task it would change. Cancelling a task cancels what is under
/// it, which only the snapshot taken with the decision lists.
pub(crate) fn decision_read_condition(alias: &'static str, scope: &ReadScope) -> ReadCondition {
    if *scope == ReadScope::System {
        return ReadCondition {
            sql: "TRUE".to_owned(),
            binds: Vec::new(),
        };
    }
    let needed = format!(
        "SELECT {alias}.origin_issue_id AS id, 1 AS strict \
         UNION ALL SELECT t.issue_id, 0 FROM decision_target_issues t \
           WHERE t.decision_id = {alias}.id \
         UNION ALL SELECT below.value, 0 \
           FROM json_each(COALESCE({alias}.target_snapshots_json, '{{}}')) s \
           CROSS JOIN json_each(CASE WHEN s.type = 'object' THEN s.value ELSE '{{}}' END, \
             '$.descendantIds') below"
    );
    let issue = issue_read_condition("i", scope);
    all_readable(&needed, &format!("{alias}.company_id"), &issue)
}

/// Who may read a case (TS `caseReadSqlCondition`): whoever may read
/// every task and project its content was taken from. Sources stay
/// after the task or project is gone, and then hide it. The project it
/// is in counts as well: moves were not always recorded as a source.
pub(crate) fn case_read_condition(alias: &'static str, scope: &ReadScope) -> ReadCondition {
    if *scope == ReadScope::System {
        return ReadCondition {
            sql: "TRUE".to_owned(),
            binds: Vec::new(),
        };
    }
    let issue = issue_read_condition("i", scope);
    let project = project_read_condition("j", scope);
    let mut binds = project.binds.clone();
    binds.extend(issue.binds);
    binds.extend(project.binds);
    ReadCondition {
        sql: format!(
            "(({alias}.project_id IS NULL OR EXISTS (SELECT 1 FROM projects j \
               WHERE j.id = {alias}.project_id AND j.company_id = {alias}.company_id AND {})) \
             AND NOT EXISTS (SELECT 1 FROM case_access_sources s WHERE s.case_id = {alias}.id \
             AND NOT ((s.source_kind = 'issue' AND EXISTS (SELECT 1 FROM issues i \
                 WHERE i.id = s.source_id AND i.company_id = {alias}.company_id AND {})) \
               OR (s.source_kind = 'project' AND EXISTS (SELECT 1 FROM projects j \
                 WHERE j.id = s.source_id AND j.company_id = {alias}.company_id AND {})))))",
            project.sql, issue.sql, project.sql
        ),
        binds,
    }
}

/// The place that a summary is about is in no project that `scope` may not
/// read.
fn summary_place_condition(alias: &str, scope: &ReadScope) -> ReadCondition {
    let project = project_read_condition("j", scope);
    ReadCondition {
        sql: format!(
            "NOT EXISTS (SELECT 1 FROM projects j WHERE j.id IN ({alias}.scope_id, \
               (SELECT w.project_id FROM project_workspaces w WHERE w.id = {alias}.scope_id), \
               (SELECT e.project_id FROM execution_workspaces e WHERE e.id = {alias}.scope_id)) \
             AND NOT {})",
            project.sql
        ),
        binds: project.binds,
    }
}

/// Whose dashboard this is on. It is private, for administrators too (TS
/// `dashboardActivityCondition`).
fn dashboard_condition(alias: &str, scope: &ReadScope) -> ReadCondition {
    let person = match scope {
        // The caller let it through before.
        ReadScope::System => None,
        // An agent may see one only in some of its runs, which the scope does
        // not tell.
        ReadScope::Agent { .. } => None,
        // The dashboards of the local operator are kept under the empty id.
        ReadScope::Admin(id) if id == "local-board" => Some(Uuid::nil().to_string()),
        ReadScope::Admin(id) | ReadScope::User(id) => Some(id.clone()),
    };
    ReadCondition {
        sql: format!("COALESCE({alias}.owner_user_id = ?, FALSE)"),
        binds: vec![person.unwrap_or_default()],
    }
}

/// Who may see an activity entry: whoever may read what it is about.
/// Entries about other things are the caller's to judge.
pub(crate) fn activity_read_condition(alias: &'static str, scope: &ReadScope) -> ReadCondition {
    if *scope == ReadScope::System {
        return ReadCondition {
            sql: "TRUE".to_owned(),
            binds: Vec::new(),
        };
    }
    let issue = issue_read_condition("i", scope);
    let project = project_read_condition("j", scope);
    let in_project = ReadCondition {
        sql: format!("(ro.project_id IS NULL OR {})", project.sql),
        binds: project.binds,
    };
    let arms = [
        (
            "issue",
            "issues i",
            "i",
            ReadCondition {
                sql: format!("i.hidden_at IS NULL AND {}", issue.sql),
                binds: issue.binds.clone(),
            },
        ),
        (
            "issue_comment",
            "issue_comments ic JOIN issues i ON i.id = ic.issue_id",
            "ic",
            ReadCondition {
                sql: format!("i.hidden_at IS NULL AND {}", issue.sql),
                binds: issue.binds.clone(),
            },
        ),
        (
            // By its own id, or by that of its text.
            "issue_document",
            "(SELECT id, issue_id, company_id FROM issue_documents \
              UNION ALL SELECT document_id, issue_id, company_id FROM issue_documents) nd \
             JOIN issues i ON i.id = nd.issue_id",
            "nd",
            ReadCondition {
                sql: format!("i.hidden_at IS NULL AND {}", issue.sql),
                binds: issue.binds.clone(),
            },
        ),
        (
            "routine",
            "routines ro LEFT JOIN projects j ON j.id = ro.project_id",
            "ro",
            in_project.clone(),
        ),
        (
            "routine_run",
            "routine_runs rr JOIN routines ro ON ro.id = rr.routine_id \
             LEFT JOIN projects j ON j.id = ro.project_id",
            "rr",
            in_project,
        ),
        (
            "issue_thread_interaction",
            "issue_thread_interactions q JOIN issues i ON i.id = q.issue_id",
            "q",
            ReadCondition {
                sql: format!("i.hidden_at IS NULL AND {}", issue.sql),
                binds: issue.binds,
            },
        ),
        (
            "project",
            "projects j",
            "j",
            project_read_condition("j", scope),
        ),
        (
            // The name of a private one says something too.
            "channel",
            "channels zc",
            "zc",
            channel_read_condition("zc", scope),
        ),
        ("case", "cases c", "c", case_read_condition("c", scope)),
        (
            // The id of a file leads to it, and that of a draft or of a file
            // for a task or case is not for all.
            "asset",
            "assets fa",
            "fa",
            ReadCondition {
                sql: "fa.object_key NOT LIKE '%/assets/issues/%' \
                      AND fa.object_key NOT LIKE '%/assets/cases/%'"
                    .to_owned(),
                binds: Vec::new(),
            },
        ),
        (
            "decision",
            "decisions d",
            "d",
            decision_read_condition("d", scope),
        ),
        (
            "approval",
            "approvals ap",
            "ap",
            approval_read_condition("ap", scope),
        ),
        (
            "heartbeat_run",
            "heartbeat_runs hr",
            "hr",
            run_read_condition("hr", scope),
        ),
        (
            "agent_commentary",
            "agent_commentary ac",
            "ac",
            commentary_read_condition("ac", scope),
        ),
        (
            "execution_workspace",
            "execution_workspaces w",
            "w",
            workspace_read_condition(scope),
        ),
        (
            "summary_slot",
            "summary_slots s",
            "s",
            summary_place_condition("s", scope),
        ),
        (
            "responsibility",
            "responsibilities rs",
            "rs",
            dashboard_condition("rs", scope),
        ),
        (
            "responsibility_area",
            "responsibility_areas ra",
            "ra",
            dashboard_condition("ra", scope),
        ),
        (
            "responsibility_dashboard_version",
            "responsibility_dashboard_versions rv",
            "rv",
            dashboard_condition("rv", scope),
        ),
    ];
    let mut kinds = Vec::new();
    let mut sql = String::new();
    let mut binds = Vec::new();
    for (kind, from, row, condition) in arms {
        kinds.push(format!("'{kind}'"));
        sql.push_str(&format!(
            " OR ({alias}.entity_type = '{kind}' AND EXISTS (SELECT 1 FROM {from} \
             WHERE {row}.id = {alias}.entity_id AND {row}.company_id = {alias}.company_id \
               AND {}))",
            condition.sql
        ));
        binds.extend(condition.binds);
    }
    // An example is a copy of what these rules are about.
    kinds.push("'decision_training_example', 'decision_training_export'".to_owned());
    let issue = issue_read_condition("i", scope);
    let approval = approval_read_condition("ap", scope);
    sql.push_str(&format!(
        " OR ({alias}.entity_type = 'decision_training_example' AND EXISTS (SELECT 1 \
           FROM decision_training_examples te JOIN issues i ON i.id = te.issue_id \
             AND i.company_id = te.company_id \
           WHERE te.id = {alias}.entity_id AND te.company_id = {alias}.company_id AND {} \
             AND (te.source_kind <> 'approval' OR EXISTS (SELECT 1 FROM approvals ap \
               WHERE ap.id = te.source_id AND ap.company_id = te.company_id AND {}))))",
        issue.sql, approval.sql
    ));
    binds.extend(issue.binds);
    binds.extend(approval.binds);
    if matches!(scope, ReadScope::Admin(_)) {
        sql.push_str(&format!(
            " OR {alias}.entity_type = 'decision_training_export'"
        ));
    }
    // What waits for somebody is named by its kind and its id.
    kinds.push("'attention_source'".to_owned());
    let reader = SourceReader {
        scope: scope.clone(),
        agent: match scope {
            ReadScope::Agent { agent_id, .. } => Some(*agent_id),
            _ => None,
        },
        sees_joins: matches!(scope, ReadScope::Admin(_)),
    };
    let source = source_read_condition("named", &reader);
    let colon = format!("INSTR({alias}.entity_id, ':')");
    sql.push_str(&format!(
        " OR ({alias}.entity_type = 'attention_source' AND EXISTS (SELECT 1 FROM (\
           SELECT {alias}.company_id AS company_id, \
             SUBSTR({alias}.entity_id, 1, {colon} - 1) AS source_kind, \
             SUBSTR({alias}.entity_id, {colon} + 1) AS source_id) named WHERE {}))",
        source.sql
    ));
    binds.extend(source.binds);
    ReadCondition {
        sql: format!("({alias}.entity_type NOT IN ({}){sql})", kinds.join(", ")),
        binds,
    }
}

/// `alias.run_id`, or null where that run may not be read: what it did
/// on a readable task shows, but not that it came from a hidden one.
pub(crate) fn shown_run_id(alias: &'static str, scope: &ReadScope) -> ReadCondition {
    let run = run_read_condition("hr", scope);
    ReadCondition {
        sql: format!(
            "CASE WHEN EXISTS (SELECT 1 FROM heartbeat_runs hr WHERE hr.id = {alias}.run_id \
             AND NOT {}) THEN NULL ELSE {alias}.run_id END",
            run.sql
        ),
        binds: run.binds,
    }
}

/// Record what a case's content was taken from: the projects it is or
/// was in, a task linked to it, and the task its writer's run is for
/// (TS `retainCaseAccessSource`). In the transaction of the write, so
/// the content is never readable without its source.
pub(crate) async fn retain_case_sources_on(
    conn: &mut AnyConnection,
    company_id: Uuid,
    case_id: Uuid,
    run_id: Option<Uuid>,
    linked: Option<Uuid>,
    projects: &[Option<Uuid>],
) -> StoreResult<()> {
    let worked_on = match run_id {
        Some(run_id) => run_source_issue_on(conn, company_id, run_id).await?,
        None => None,
    };
    let issues = [worked_on, linked].into_iter().flatten();
    let projects = projects.iter().copied().flatten();
    for (kind, id) in issues
        .map(|id| ("issue", id))
        .chain(projects.map(|id| ("project", id)))
    {
        sqlx::query(
            "INSERT INTO case_access_sources (id, company_id, case_id, source_kind, source_id, \
             created_at) VALUES (?, ?, ?, ?, ?, ?) \
             ON CONFLICT (case_id, source_kind, source_id) DO NOTHING",
        )
        .bind(new_id().to_string())
        .bind(company_id.to_string())
        .bind(case_id.to_string())
        .bind(kind)
        .bind(id.to_string())
        .bind(fmt_time(now()))
        .execute(&mut *conn)
        .await?;
    }
    Ok(())
}

pub(crate) async fn readable_issue_ids_on(
    conn: &mut AnyConnection,
    company_id: Uuid,
    scope: &ReadScope,
    ids: &BTreeSet<Uuid>,
) -> StoreResult<BTreeSet<Uuid>> {
    let condition = issue_read_condition("i", scope);
    let ids: Vec<String> = ids.iter().map(Uuid::to_string).collect();
    let mut readable = BTreeSet::new();
    for chunk in ids.chunks(ID_CHUNK) {
        let placeholders = vec!["?"; chunk.len()].join(", ");
        let sql = format!(
            "SELECT i.id FROM issues i WHERE i.company_id = ? \
             AND i.id IN ({placeholders}) AND {}",
            condition.sql
        );
        let mut query =
            sqlx::query_scalar::<_, String>(sqlx::AssertSqlSafe(sql)).bind(company_id.to_string());
        for value in chunk.iter().chain(&condition.binds) {
            query = query.bind(value.clone());
        }
        for id in query.fetch_all(&mut *conn).await? {
            readable.insert(parse_uuid("id", &id)?);
        }
    }
    Ok(readable)
}

/// The privacy root of work placed under `parent`, or `None` when
/// nothing private is above it. It looks one step past the parent as
/// well, as the rule's walk does: a row can read `open` and still be
/// hidden by the private task above it. (TS checks only the parent's
/// own row, so such a child would be created readable to everyone.)
pub(crate) async fn privacy_root_under(
    conn: &mut AnyConnection,
    company_id: Uuid,
    parent: Uuid,
) -> StoreResult<Option<String>> {
    let restricted = format!("(i.visibility <> 'open' OR {})", private_project("i"));
    let above = format!("(a.visibility <> 'open' OR {})", private_project("a"));
    Ok(sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT CASE WHEN {restricted} THEN COALESCE(i.privacy_root_issue_id, i.id) \
                ELSE COALESCE(a.privacy_root_issue_id, a.id) END \
         FROM issues i LEFT JOIN issues a ON a.id = i.privacy_parent_issue_id \
           AND a.company_id = i.company_id \
         WHERE i.id = ? AND i.company_id = ? AND ({restricted} OR {above})"
    )))
    .bind(parent.to_string())
    .bind(company_id.to_string())
    .fetch_optional(&mut *conn)
    .await?)
}

/// The task a run was started for (TS `loadRunBoundIssue`): the run's
/// own issue, else the task its context names, by ID or identifier.
/// Only a task of this company counts.
pub(crate) async fn run_source_issue_on(
    conn: &mut AnyConnection,
    company_id: Uuid,
    run_id: Uuid,
) -> StoreResult<Option<Uuid>> {
    let run: Option<(Option<String>, Option<String>)> = sqlx::query_as(
        "SELECT issue_id, context_snapshot FROM heartbeat_runs WHERE id = ? AND company_id = ?",
    )
    .bind(run_id.to_string())
    .bind(company_id.to_string())
    .fetch_optional(&mut *conn)
    .await?;
    let Some((bound, context)) = run else {
        return Ok(None);
    };
    let context: Value = context
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .unwrap_or_default();
    let named = ["/issueId", "/taskId", "/paperclipIssue/id", "/taskKey"]
        .iter()
        .filter_map(|path| context.pointer(path).and_then(Value::as_str))
        .find(|value| !value.trim().is_empty());
    let Some(reference) = bound.or_else(|| named.map(str::to_owned)) else {
        return Ok(None);
    };
    let id: Option<String> = sqlx::query_scalar(
        "SELECT id FROM issues WHERE company_id = ? AND (id = ? OR identifier = ?)",
    )
    .bind(company_id.to_string())
    .bind(&reference)
    .bind(&reference)
    .fetch_optional(&mut *conn)
    .await?;
    id.map(|id| parse_uuid("id", &id)).transpose()
}

/// Where a new task's privacy comes from.
#[derive(Debug, Default)]
pub(crate) struct NewIssuePrivacy {
    pub parent: Option<Uuid>,
    /// `None` when the task is open.
    pub root: Option<String>,
}

/// A new task follows its parent, else the task the creating run was
/// working on; under either, or in a private project, it is private
/// (TS `issues.ts:10998-11036`).
pub(crate) async fn new_issue_privacy_on(
    conn: &mut AnyConnection,
    company_id: Uuid,
    id: Uuid,
    new: &NewIssue,
    run_id: Option<Uuid>,
) -> StoreResult<NewIssuePrivacy> {
    let parent = match (new.parent_id, run_id) {
        (Some(parent), _) => Some(parent),
        (None, Some(run_id)) => run_source_issue_on(conn, company_id, run_id).await?,
        (None, None) => None,
    };
    if let Some(above) = parent
        && let Some(root) = privacy_root_under(conn, company_id, above).await?
    {
        return Ok(NewIssuePrivacy {
            parent,
            root: Some(root),
        });
    }
    let private: Option<i64> =
        match new.project_id {
            None => None,
            Some(project) => sqlx::query_scalar(
                "SELECT 1 FROM projects WHERE id = ? AND company_id = ? AND visibility <> 'open'",
            )
            .bind(project.to_string())
            .bind(company_id.to_string())
            .fetch_optional(&mut *conn)
            .await?,
        };
    Ok(NewIssuePrivacy {
        parent,
        root: private.map(|_| id.to_string()),
    })
}

/// Bring `issue` and everything below it under what is private above
/// it, after its privacy parent was set. Work that was already private
/// further down keeps its own root.
pub(crate) async fn inherit_privacy_on(
    conn: &mut AnyConnection,
    company_id: Uuid,
    issue: &str,
    parent: Uuid,
) -> StoreResult<()> {
    let Some(root) = privacy_root_under(conn, company_id, parent).await? else {
        return Ok(());
    };
    // CROSS JOIN keeps SQLite walking down from the row; it would
    // otherwise start from every task of the company.
    sqlx::query(
        "WITH RECURSIVE below (id) AS (\
           SELECT i.id FROM issues i WHERE i.id = ? AND i.company_id = ? \
           UNION \
           SELECT c.id FROM below b CROSS JOIN issues c \
           WHERE c.privacy_parent_issue_id = b.id AND c.company_id = ?) \
         UPDATE issues SET \
           privacy_root_issue_id = CASE WHEN id = ? OR visibility = 'open' \
             OR privacy_root_issue_id IS NULL THEN ? ELSE privacy_root_issue_id END, \
           visibility = 'private' \
         WHERE id IN (SELECT id FROM below)",
    )
    .bind(issue.to_owned())
    .bind(company_id.to_string())
    .bind(company_id.to_string())
    .bind(issue.to_owned())
    .bind(root)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

impl Store {
    /// The task that a run works on. What it makes is filed below that.
    pub async fn task_of_run(&self, company: Uuid, run: Uuid) -> StoreResult<Option<Uuid>> {
        let mut conn = self.pool().acquire().await?;
        run_source_issue_on(&mut conn, company, run).await
    }

    /// Whether this person or agent is not in a private channel that a task, or
    /// one above it, is in.
    pub async fn is_shut_out(
        &self,
        company: Uuid,
        task: Uuid,
        (kind, subject): (&'static str, &str),
    ) -> StoreResult<bool> {
        let walk = walk_up("SELECT i.id, 1 FROM issues i WHERE i.id = ? AND i.company_id = ?");
        let shut = shut_out(kind);
        let sql = format!(
            "{walk} SELECT COALESCE(MAX({shut}), 0) FROM walk JOIN issues n ON n.id = walk.id"
        );
        let found: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
            .bind(task.to_string())
            .bind(company.to_string())
            .bind(subject.to_owned())
            .bind(subject.to_owned())
            .fetch_one(self.pool())
            .await?;
        Ok(found != 0)
    }

    /// The subset of `ids` in this company that `scope` may read.
    /// Missing, foreign and private tasks are all simply absent.
    pub async fn readable_issue_ids(
        &self,
        company_id: Uuid,
        scope: &ReadScope,
        ids: &BTreeSet<Uuid>,
    ) -> StoreResult<BTreeSet<Uuid>> {
        if ids.is_empty() {
            return Ok(BTreeSet::new());
        }
        let mut conn = self.pool.acquire().await?;
        readable_issue_ids_on(&mut conn, company_id, scope, ids).await
    }

    /// Every task in this company that `scope` may read, hidden
    /// ones (`hidden_at`) included.
    pub async fn all_readable_issue_ids(
        &self,
        company_id: Uuid,
        scope: &ReadScope,
    ) -> StoreResult<BTreeSet<Uuid>> {
        let condition = issue_read_condition("i", scope);
        let sql = format!(
            "SELECT i.id FROM issues i WHERE i.company_id = ? AND {}",
            condition.sql
        );
        let mut query =
            sqlx::query_scalar::<_, String>(sqlx::AssertSqlSafe(sql)).bind(company_id.to_string());
        for value in condition.binds {
            query = query.bind(value);
        }
        let ids = query.fetch_all(&self.pool).await?;
        ids.iter().map(|id| parse_uuid("id", id)).collect()
    }

    pub async fn approval_readable(
        &self,
        company_id: Uuid,
        scope: &ReadScope,
        id: Uuid,
    ) -> StoreResult<bool> {
        let condition = approval_read_condition("a", scope);
        self.one_readable("approvals a", "a", condition, company_id, id)
            .await
    }

    /// Whether this held tool call may be seen and decided on.
    pub async fn tool_request_readable(
        &self,
        company_id: Uuid,
        scope: &ReadScope,
        id: Uuid,
    ) -> StoreResult<bool> {
        let condition = tool_request_read_condition("ar", scope);
        self.one_readable("tool_action_requests ar", "ar", condition, company_id, id)
            .await
    }

    /// Whether the task or case this document is in may be read. A summary
    /// or a status card is read only where it belongs, which checks what it was written from.
    pub async fn document_readable(
        &self,
        company_id: Uuid,
        scope: &ReadScope,
        id: Uuid,
    ) -> StoreResult<bool> {
        let issue = issue_read_condition("i", scope);
        let case = case_read_condition("c", scope);
        let condition = ReadCondition {
            sql: format!(
                "NOT EXISTS (SELECT 1 FROM issue_documents x JOIN issues i ON i.id = x.issue_id \
                 WHERE x.document_id = d.id AND NOT {}) \
                 AND NOT EXISTS (SELECT 1 FROM case_documents x JOIN cases c ON c.id = x.case_id \
                 WHERE x.document_id = d.id AND NOT {}) \
                 AND NOT EXISTS (SELECT 1 FROM summary_slots x WHERE x.document_id = d.id) \
                 AND NOT EXISTS (SELECT 1 FROM status_cards x WHERE x.document_id = d.id)",
                issue.sql, case.sql
            ),
            binds: issue.binds.into_iter().chain(case.binds).collect(),
        };
        self.one_readable("documents d", "d", condition, company_id, id)
            .await
    }

    pub async fn case_readable(
        &self,
        company_id: Uuid,
        scope: &ReadScope,
        id: Uuid,
    ) -> StoreResult<bool> {
        let condition = case_read_condition("c", scope);
        self.one_readable("cases c", "c", condition, company_id, id)
            .await
    }

    pub async fn decision_readable(
        &self,
        company_id: Uuid,
        scope: &ReadScope,
        id: Uuid,
    ) -> StoreResult<bool> {
        let condition = decision_read_condition("d", scope);
        self.one_readable("decisions d", "d", condition, company_id, id)
            .await
    }

    async fn one_readable(
        &self,
        from: &'static str,
        alias: &'static str,
        condition: ReadCondition,
        company_id: Uuid,
        id: Uuid,
    ) -> StoreResult<bool> {
        let sql = format!(
            "SELECT {alias}.id FROM {from} WHERE {alias}.company_id = ? AND {alias}.id = ? AND {}",
            condition.sql
        );
        let mut query = sqlx::query_scalar::<_, String>(sqlx::AssertSqlSafe(sql))
            .bind(company_id.to_string())
            .bind(id.to_string());
        for value in condition.binds {
            query = query.bind(value);
        }
        Ok(query.fetch_optional(&self.pool).await?.is_some())
    }

    /// Every project in this company that `scope` may read.
    pub async fn all_readable_project_ids(
        &self,
        company_id: Uuid,
        scope: &ReadScope,
    ) -> StoreResult<BTreeSet<Uuid>> {
        let condition = project_read_condition("j", scope);
        let sql = format!(
            "SELECT j.id FROM projects j WHERE j.company_id = ? AND {}",
            condition.sql
        );
        let mut query =
            sqlx::query_scalar::<_, String>(sqlx::AssertSqlSafe(sql)).bind(company_id.to_string());
        for value in condition.binds {
            query = query.bind(value);
        }
        let ids = query.fetch_all(&self.pool).await?;
        ids.iter().map(|id| parse_uuid("id", id)).collect()
    }

    /// The subset of these cases in this company that `scope` may read.
    pub async fn readable_case_ids(
        &self,
        company_id: Uuid,
        scope: &ReadScope,
        ids: &BTreeSet<Uuid>,
    ) -> StoreResult<BTreeSet<Uuid>> {
        let condition = case_read_condition("c", scope);
        let ids: Vec<String> = ids.iter().map(Uuid::to_string).collect();
        let mut readable = BTreeSet::new();
        for chunk in ids.chunks(ID_CHUNK) {
            let placeholders = vec!["?"; chunk.len()].join(", ");
            let sql = format!(
                "SELECT c.id FROM cases c WHERE c.company_id = ? \
                 AND c.id IN ({placeholders}) AND {}",
                condition.sql
            );
            let mut query = sqlx::query_scalar::<_, String>(sqlx::AssertSqlSafe(sql))
                .bind(company_id.to_string());
            for value in chunk.iter().chain(&condition.binds) {
                query = query.bind(value.clone());
            }
            for id in query.fetch_all(&self.pool).await? {
                readable.insert(parse_uuid("id", &id)?);
            }
        }
        Ok(readable)
    }

    /// Record the task `run_id` is for as a source of the case, before
    /// it writes something there outside the case's own transactions.
    pub async fn retain_case_run_source(
        &self,
        company_id: Uuid,
        case_id: Uuid,
        run_id: Uuid,
    ) -> StoreResult<()> {
        let mut tx = self.begin_write().await?;
        retain_case_sources_on(&mut tx, company_id, case_id, Some(run_id), None, &[]).await?;
        tx.commit().await?;
        Ok(())
    }

    /// The subset of these runs in this company that `scope` may read.
    pub async fn readable_run_ids(
        &self,
        company_id: Uuid,
        scope: &ReadScope,
        ids: &BTreeSet<Uuid>,
    ) -> StoreResult<BTreeSet<Uuid>> {
        let condition = run_read_condition("hr", scope);
        let ids: Vec<String> = ids.iter().map(Uuid::to_string).collect();
        let mut readable = BTreeSet::new();
        for chunk in ids.chunks(ID_CHUNK) {
            let placeholders = vec!["?"; chunk.len()].join(", ");
            let sql = format!(
                "SELECT hr.id FROM heartbeat_runs hr WHERE hr.company_id = ? \
                 AND hr.id IN ({placeholders}) AND {}",
                condition.sql
            );
            let mut query = sqlx::query_scalar::<_, String>(sqlx::AssertSqlSafe(sql))
                .bind(company_id.to_string());
            for value in chunk.iter().chain(&condition.binds) {
                query = query.bind(value.clone());
            }
            for id in query.fetch_all(&self.pool).await? {
                readable.insert(parse_uuid("id", &id)?);
            }
        }
        Ok(readable)
    }

    /// The subset of `ids` in this company that `scope` may read.
    pub async fn readable_project_ids(
        &self,
        company_id: Uuid,
        scope: &ReadScope,
        ids: &BTreeSet<Uuid>,
    ) -> StoreResult<BTreeSet<Uuid>> {
        let condition = project_read_condition("p", scope);
        let ids: Vec<String> = ids.iter().map(Uuid::to_string).collect();
        let mut readable = BTreeSet::new();
        for chunk in ids.chunks(ID_CHUNK) {
            let placeholders = vec!["?"; chunk.len()].join(", ");
            let sql = format!(
                "SELECT p.id FROM projects p WHERE p.company_id = ? \
                 AND p.id IN ({placeholders}) AND {}",
                condition.sql
            );
            let mut query = sqlx::query_scalar::<_, String>(sqlx::AssertSqlSafe(sql))
                .bind(company_id.to_string());
            for value in chunk.iter().chain(&condition.binds) {
                query = query.bind(value.clone());
            }
            for id in query.fetch_all(&self.pool).await? {
                readable.insert(parse_uuid("id", &id)?);
            }
        }
        Ok(readable)
    }

    /// Whether `scope` may read this project of this company.
    pub async fn project_readable(
        &self,
        company_id: Uuid,
        scope: &ReadScope,
        project_id: Uuid,
    ) -> StoreResult<bool> {
        let ids = BTreeSet::from([project_id]);
        let readable = self.readable_project_ids(company_id, scope, &ids).await?;
        Ok(readable.contains(&project_id))
    }

    /// Whether `scope` may see an execution workspace. Its files and
    /// paths come from its project and every task that uses it, so all
    /// of them must be readable (TS `executionWorkspaceReadSqlCondition`).
    pub async fn execution_workspace_readable(
        &self,
        company_id: Uuid,
        scope: &ReadScope,
        workspace_id: Uuid,
    ) -> StoreResult<bool> {
        let read = workspace_read_condition(scope);
        let sql = format!(
            "SELECT w.id FROM execution_workspaces w WHERE w.id = ? AND w.company_id = ? AND {}",
            read.sql
        );
        let mut query = sqlx::query_scalar::<_, String>(sqlx::AssertSqlSafe(sql))
            .bind(workspace_id.to_string())
            .bind(company_id.to_string());
        for value in read.binds {
            query = query.bind(value);
        }
        Ok(query.fetch_optional(&self.pool).await?.is_some())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// SQLite refuses a statement with more than 1000 tables, when it is
    /// asked for the first time.
    #[test]
    fn the_activity_rule_leaves_room_for_more() {
        sqlx::test_block_on(async {
            let store = Store::connect_memory().await.unwrap();
            let company = store.create_company("Company", "ROOM").await.unwrap().id;
            let person = new_id().to_string();
            for scope in [
                ReadScope::System,
                ReadScope::Admin(person.clone()),
                ReadScope::User(person.clone()),
                ReadScope::Agent {
                    agent_id: new_id(),
                    on_behalf_of: None,
                },
                ReadScope::Agent {
                    agent_id: new_id(),
                    on_behalf_of: Some(person.clone()),
                },
            ] {
                store.list_activity(company, &scope, 5).await.unwrap();
                let since = store.list_activity_since(company, &scope, None, 5);
                since.await.unwrap();
                let times = store.list_user_profile_activity_times(company, &person, &scope);
                times.await.unwrap();
                let recent = store.list_user_profile_recent_activity(company, &person, &scope, 5);
                recent.await.unwrap();
                let rules = [
                    activity_read_condition("a", &scope).sql,
                    shown_run_id("a", &scope).sql,
                ]
                .concat();
                let tables = rules.matches("FROM ").count() + rules.matches("JOIN ").count();
                assert!(tables < 800, "{scope:?}: {tables}");
            }
        });
    }
}
