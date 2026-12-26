//! W2-17 S1: the task privacy rule and its data (migration 0109).
//! The full truth table was compared with an independent model of the
//! TS predicate when this was written; these cases pin each arm.

use std::collections::{BTreeMap, BTreeSet};

use paperclip_db::new_projects::{NewProject, ProjectMade};
use paperclip_db::resource_visibility::{ReadScope, issue_read_condition};
use paperclip_db::{IssueCreator, IssueUpdate, NewIssue, Store};
use paperclip_domain::{AdapterType, AgentRole, IssuePriority};
use serde_json::json;
use uuid::Uuid;

const AT: &str = "2026-12-23T00:00:00.000Z";

struct World {
    store: Store,
    company: Uuid,
    agent: Uuid,
}

impl World {
    async fn new() -> Self {
        let store = Store::connect_memory().await.expect("memory");
        let company = store.create_company("Acme", "ACM").await.expect("company");
        let agent = store
            .create_agent(
                company.id,
                "Worker",
                AgentRole::Engineer,
                &AdapterType::new("process").expect("adapter"),
                &json!({}),
                None,
                false,
            )
            .await
            .expect("agent");
        Self {
            store,
            company: company.id,
            agent: agent.id,
        }
    }

    async fn run(&self, sql: &'static str, binds: &[&str]) {
        let mut query = sqlx::query(sql);
        for value in binds {
            query = query.bind((*value).to_owned());
        }
        query.execute(self.store.pool()).await.expect(sql);
    }

    async fn issue_in(&self, company: Uuid, parent: Option<Uuid>, project: Option<Uuid>) -> Uuid {
        let new = new_issue(parent, project);
        let created = self.store.create_issue(company, new).await;
        created.expect("issue").id
    }

    async fn issue(&self, parent: Option<Uuid>, project: Option<Uuid>) -> Uuid {
        self.issue_in(self.company, parent, project).await
    }

    async fn issue_by(&self, parent: Option<Uuid>, creator: &IssueCreator) -> Uuid {
        let id = Uuid::now_v7();
        self.store
            .create_issue_stamped(self.company, id, None, &new_issue(parent, None), creator)
            .await
            .expect("issue")
            .id
    }

    /// A run of `company`'s, bound to a task or only naming one.
    async fn run_for(&self, issue: Option<Uuid>, context: serde_json::Value) -> Uuid {
        let id = Uuid::now_v7();
        sqlx::query(
            "INSERT INTO heartbeat_runs (id, company_id, agent_id, scope_kind, issue_id, status, \
             context_snapshot, created_at, updated_at) VALUES (?, ?, ?, ?, ?, 'running', ?, ?, ?)",
        )
        .bind(id.to_string())
        .bind(self.company.to_string())
        .bind(self.agent.to_string())
        .bind(if issue.is_some() { "issue" } else { "company" })
        .bind(issue.map(|id| id.to_string()))
        .bind(context.to_string())
        .bind(AT)
        .bind(AT)
        .execute(self.store.pool())
        .await
        .expect("run");
        id
    }

    /// Visibility, privacy root and privacy parent as stored.
    async fn row(&self, id: Uuid) -> (String, Option<String>, Option<String>) {
        sqlx::query_as(
            "SELECT visibility, privacy_root_issue_id, privacy_parent_issue_id \
             FROM issues WHERE id = ?",
        )
        .bind(id.to_string())
        .fetch_one(self.store.pool())
        .await
        .expect("row")
    }

    /// A private task of `owner`'s.
    async fn private(&self, owner: &str) -> Uuid {
        let id = self.issue(None, None).await;
        self.run(
            "UPDATE issues SET visibility = 'private', privacy_root_issue_id = id, \
             responsible_user_id = ? WHERE id = ?",
            &[owner, &id.to_string()],
        )
        .await;
        id
    }

    async fn project(&self, visibility: &str) -> Uuid {
        let id = Uuid::now_v7();
        self.run(
            "INSERT INTO projects (id, company_id, name, visibility, created_at, updated_at) \
             VALUES (?, ?, 'P', ?, ?, ?)",
            &[
                &id.to_string(),
                &self.company.to_string(),
                visibility,
                AT,
                AT,
            ],
        )
        .await;
        id
    }

    async fn grant(&self, issue: Uuid, kind: &str, subject: &str) {
        self.run(
            "INSERT INTO issue_access_grants (id, issue_id, subject_type, subject_id, source, created_at) \
             VALUES (?, ?, ?, ?, 'explicit', ?)",
            &[&Uuid::now_v7().to_string(), &issue.to_string(), kind, subject, AT],
        )
        .await;
    }

    async fn member(&self, user: &str, status: &str) {
        self.run(
            "INSERT INTO company_memberships \
             (id, company_id, principal_type, principal_id, status, membership_role, created_at, updated_at) \
             VALUES (?, ?, 'user', ?, ?, 'member', ?, ?)",
            &[
                &Uuid::now_v7().to_string(),
                &self.company.to_string(),
                user,
                status,
                AT,
                AT,
            ],
        )
        .await;
    }

    /// One decision, asked as a batch, as a list and negated.
    async fn reads(&self, scope: &ReadScope, issue: Uuid) -> bool {
        let ids = BTreeSet::from([issue]);
        let batch = self
            .store
            .readable_issue_ids(self.company, scope, &ids)
            .await
            .expect("batch")
            .contains(&issue);
        let condition = issue_read_condition("i", scope);
        for (not, expected) in [("", batch), ("NOT ", !batch)] {
            let sql = format!(
                "SELECT i.id FROM issues i WHERE i.company_id = ? AND {not}({})",
                condition.sql
            );
            let mut query = sqlx::query_scalar::<_, String>(sqlx::AssertSqlSafe(sql))
                .bind(self.company.to_string());
            for value in &condition.binds {
                query = query.bind(value.clone());
            }
            let listed = query.fetch_all(self.store.pool()).await.expect("list");
            assert_eq!(listed.contains(&issue.to_string()), expected, "{not}list");
        }
        batch
    }
}

fn new_issue(parent: Option<Uuid>, project: Option<Uuid>) -> NewIssue {
    NewIssue {
        project_id: project,
        goal_id: None,
        parent_id: parent,
        title: "Task".to_owned(),
        description: None,
        priority: IssuePriority::Medium,
        assignee_agent_id: None,
        assignee_user_id: None,
        blocked_by_issue_ids: vec![],
    }
}

/// What [`World::row`] should answer.
fn expect(
    visibility: &str,
    root: Option<Uuid>,
    parent: Option<Uuid>,
) -> (String, Option<String>, Option<String>) {
    (
        visibility.to_owned(),
        root.map(|id| id.to_string()),
        parent.map(|id| id.to_string()),
    )
}

fn user(id: &str) -> ReadScope {
    ReadScope::User(id.to_owned())
}

fn agent(id: Uuid, person: Option<&str>) -> ReadScope {
    ReadScope::Agent {
        agent_id: id,
        on_behalf_of: person.map(str::to_owned),
    }
}

#[test]
fn open_work_is_readable_and_private_work_belongs_to_its_people() {
    sqlx::test_block_on(async {
        let w = World::new().await;
        let open = w.issue(None, None).await;
        let child = w.issue(Some(open), None).await;
        for id in [open, child] {
            assert!(w.reads(&user("bob"), id).await);
            assert!(w.reads(&agent(w.agent, None), id).await);
        }
        let private = w.private("ann").await;
        assert!(w.reads(&user("ann"), private).await);
        assert!(!w.reads(&user("bob"), private).await);
        assert!(!w.reads(&agent(w.agent, None), private).await);
        assert!(w.reads(&ReadScope::Admin("root".to_owned()), private).await);
        let id = private.to_string();
        for column in [
            "UPDATE issues SET created_by_user_id = 'bob' WHERE id = ?",
            "UPDATE issues SET created_by_user_id = NULL, assignee_user_id = 'bob' WHERE id = ?",
        ] {
            w.run(column, &[&id]).await;
            assert!(w.reads(&user("bob"), private).await, "{column}");
        }
        w.run(
            "UPDATE issues SET assignee_user_id = NULL, assignee_agent_id = ? WHERE id = ?",
            &[&w.agent.to_string(), &id],
        )
        .await;
        assert!(!w.reads(&user("bob"), private).await);
        assert!(w.reads(&agent(w.agent, None), private).await);
    });
}

#[test]
fn an_agent_and_its_person_must_both_be_allowed() {
    sqlx::test_block_on(async {
        let w = World::new().await;
        w.member("ann", "active").await;
        w.member("bob", "active").await;
        w.member("old", "archived").await;
        let private = w.private("ann").await;
        let for_ann = agent(w.agent, Some("ann"));
        assert!(!w.reads(&for_ann, private).await, "only its person");
        w.grant(private, "agent", &w.agent.to_string()).await;
        assert!(w.reads(&for_ann, private).await);
        assert!(!w.reads(&agent(w.agent, Some("bob")), private).await);
        let open = w.issue(None, None).await;
        assert!(w.reads(&agent(w.agent, Some("bob")), open).await);
        for gone in ["old", "stranger"] {
            assert!(!w.reads(&agent(w.agent, Some(gone)), open).await, "{gone}");
        }
    });
}

#[test]
fn grants_flow_down_until_revoked() {
    sqlx::test_block_on(async {
        let w = World::new().await;
        let top = w.private("ann").await;
        let middle = w.issue(Some(top), None).await;
        let leaf = w.issue(Some(middle), None).await;
        let sibling = w.issue(Some(top), None).await;
        w.grant(middle, "user", "bob").await;
        // A user grant is not an agent grant, even for the same id.
        w.grant(middle, "agent", "eve").await;
        assert!(w.reads(&user("bob"), middle).await);
        assert!(w.reads(&user("bob"), leaf).await);
        for hidden in [top, sibling] {
            assert!(!w.reads(&user("bob"), hidden).await);
        }
        assert!(!w.reads(&user("eve"), middle).await);
        for id in [top, middle, leaf, sibling] {
            assert!(w.reads(&user("ann"), id).await);
        }
        w.run(
            "UPDATE issue_access_grants SET revoked_at = ? WHERE subject_id = 'bob'",
            &[AT],
        )
        .await;
        assert!(!w.reads(&user("bob"), leaf).await);
        // A revoked grant does not block a new one; a second active does.
        w.grant(middle, "user", "bob").await;
        assert!(w.reads(&user("bob"), leaf).await);
        sqlx::query(
        "INSERT INTO issue_access_grants (id, issue_id, subject_type, subject_id, source, created_at) \
         VALUES ('twice', ?, 'user', 'bob', 'explicit', ?)",
    )
    .bind(middle.to_string())
    .bind(AT)
    .execute(w.store.pool())
    .await
    .expect_err("one active grant");
    });
}

#[test]
fn private_projects_admit_members_and_named_people() {
    sqlx::test_block_on(async {
        let w = World::new().await;
        let project = w.project("private").await;
        let task = w.issue(None, Some(project)).await;
        let (project, id) = (project.to_string(), task.to_string());
        assert!(!w.reads(&user("ann"), task).await);
        w.run(
        "INSERT INTO project_access_members (id, company_id, project_id, subject_type, subject_id, created_at) \
         VALUES ('m', ?, ?, 'user', 'ann', ?)",
        &[&w.company.to_string(), &project, AT],
    )
    .await;
        assert!(w.reads(&user("ann"), task).await);
        assert!(!w.reads(&user("bob"), task).await);
        // An assignee opens the task without joining the project.
        w.run(
            "UPDATE issues SET assignee_user_id = 'bob' WHERE id = ?",
            &[&id],
        )
        .await;
        assert!(w.reads(&user("bob"), task).await);
        // The project alone hides a task that says it is open.
        w.run(
            "UPDATE issues SET visibility = 'open', assignee_user_id = NULL WHERE id = ?",
            &[&id],
        )
        .await;
        assert!(!w.reads(&user("bob"), task).await);
        // Membership of an open project says nothing about a private task.
        w.run("UPDATE projects SET visibility = 'open'", &[]).await;
        w.run(
            "UPDATE issues SET visibility = 'private' WHERE id = ?",
            &[&id],
        )
        .await;
        assert!(!w.reads(&user("ann"), task).await);
    });
}

#[test]
fn new_tasks_inherit_and_broken_ancestry_stays_closed() {
    sqlx::test_block_on(async {
        let w = World::new().await;
        let top = w.private("ann").await;
        let child = w.issue(Some(top), None).await;
        let leaf = w.issue(Some(child), None).await;
        let in_project = w.issue(None, Some(w.project("private").await)).await;
        let plain = w.issue(None, Some(w.project("open").await)).await;
        assert_eq!(w.row(child).await, expect("private", Some(top), Some(top)));
        assert_eq!(w.row(leaf).await, expect("private", Some(top), Some(child)));
        assert_eq!(
            w.row(in_project).await,
            expect("private", Some(in_project), None)
        );
        assert_eq!(w.row(plain).await, expect("open", None, None));

        // A cycle ends, and admits nobody new.
        w.run(
            "UPDATE issues SET privacy_parent_issue_id = ? WHERE id = ?",
            &[&leaf.to_string(), &top.to_string()],
        )
        .await;
        assert!(!w.reads(&user("bob"), leaf).await);
        assert!(w.reads(&user("ann"), leaf).await);
        // Losing the parent does not open the child.
        w.run(
            "UPDATE issues SET privacy_parent_issue_id = NULL WHERE id = ?",
            &[&child.to_string()],
        )
        .await;
        assert!(!w.reads(&user("bob"), child).await);

        // A parent from another company gives and takes nothing.
        let other = w.store.create_company("Other", "OTH").await.expect("other");
        let foreign = w.issue_in(other.id, None, None).await;
        let open = w.issue(None, None).await;
        w.run(
            "UPDATE issues SET visibility = 'private', responsible_user_id = 'bob' WHERE id = ?",
            &[&foreign.to_string()],
        )
        .await;
        w.run(
            "UPDATE issues SET privacy_parent_issue_id = ? WHERE id IN (?, ?)",
            &[&foreign.to_string(), &open.to_string(), &child.to_string()],
        )
        .await;
        assert!(w.reads(&user("cat"), open).await);
        assert!(!w.reads(&user("bob"), child).await);
        // Outside the company it is in neither list, so ask only the batch.
        let outside = BTreeSet::from([foreign]);
        for scope in [user("bob"), ReadScope::System] {
            let found = w.store.readable_issue_ids(w.company, &scope, &outside);
            assert!(found.await.expect("batch").is_empty(), "{scope:?}");
        }
    });
}

#[test]
fn existing_work_is_hidden_one_step_below_private_work_only() {
    sqlx::test_block_on(async {
        let w = World::new().await;
        // Rows as they were before inheritance: all open, then the top
        // was made private.
        let top = w.issue(None, None).await;
        let child = w.issue(Some(top), None).await;
        let leaf = w.issue(Some(child), None).await;
        w.run(
            "UPDATE issues SET visibility = 'private', responsible_user_id = 'ann' WHERE id = ?",
            &[&top.to_string()],
        )
        .await;
        assert!(!w.reads(&user("bob"), top).await);
        assert!(!w.reads(&user("bob"), child).await);
        assert!(w.reads(&user("ann"), child).await);
        // The walk does not pass through an open parent (as in TS).
        assert!(w.reads(&user("bob"), leaf).await);
        // New work is never opened up below private work, even where
        // the parent's own row still says open.
        let new = w.issue(Some(child), None).await;
        assert_eq!(w.row(new).await, expect("private", Some(top), Some(child)));
        assert!(!w.reads(&user("bob"), new).await);
    });
}

#[test]
fn a_task_filed_by_a_run_follows_the_task_the_run_is_for() {
    sqlx::test_block_on(async {
        let w = World::new().await;
        let source = w.private("ann").await;
        let open = w.issue(None, None).await;
        let filed_by = |run: Uuid| IssueCreator {
            agent_id: Some(w.agent),
            run_id: Some(run),
            ..IssueCreator::default()
        };
        let key: String = sqlx::query_scalar("SELECT identifier FROM issues WHERE id = ?")
            .bind(source.to_string())
            .fetch_one(w.store.pool())
            .await
            .expect("identifier");
        for run in [
            w.run_for(Some(source), json!({})).await,
            w.run_for(
                None,
                json!({ "issueId": " ", "taskId": source.to_string() }),
            )
            .await,
            w.run_for(
                None,
                json!({ "paperclipIssue": { "id": source.to_string() } }),
            )
            .await,
            w.run_for(None, json!({ "taskKey": key })).await,
        ] {
            let filed = w.issue_by(None, &filed_by(run)).await;
            assert_eq!(
                w.row(filed).await,
                expect("private", Some(source), Some(source))
            );
            assert!(!w.reads(&user("bob"), filed).await);
            assert!(w.reads(&user("ann"), filed).await);
        }
        // A named parent decides instead of the run.
        let run = w.run_for(Some(source), json!({})).await;
        let placed = w.issue_by(Some(open), &filed_by(run)).await;
        assert_eq!(w.row(placed).await, expect("open", None, Some(open)));
        // A run for open work, for nothing, or unknown leaves it open.
        let from_open = w.run_for(Some(open), json!({})).await;
        let filed = w.issue_by(None, &filed_by(from_open)).await;
        assert_eq!(w.row(filed).await, expect("open", None, Some(open)));
        for run in [w.run_for(None, json!({})).await, Uuid::now_v7()] {
            let filed = w.issue_by(None, &filed_by(run)).await;
            assert_eq!(w.row(filed).await, expect("open", None, None));
        }
    });
}

#[test]
fn a_task_records_its_creator_and_the_person_it_is_for() {
    sqlx::test_block_on(async {
        let w = World::new().await;
        let person = |id: &str| Some(id.to_owned());
        let stored = async |id: Uuid| -> (Option<String>, Option<String>, Option<String>) {
            sqlx::query_as(
                "SELECT created_by_user_id, created_by_agent_id, responsible_user_id \
                 FROM issues WHERE id = ?",
            )
            .bind(id.to_string())
            .fetch_one(w.store.pool())
            .await
            .expect("row")
        };
        let by_user = |id: &str| IssueCreator {
            user_id: person(id),
            ..IssueCreator::default()
        };
        let by_agent = |run: Option<Uuid>, on_behalf_of: Option<&str>| IssueCreator {
            agent_id: Some(w.agent),
            run_id: run,
            responsible_user_id: on_behalf_of.map(str::to_owned),
            ..IssueCreator::default()
        };
        let agent = Some(w.agent.to_string());

        let own = w.issue_by(None, &by_user("ann")).await;
        assert_eq!(stored(own).await, (person("ann"), None, person("ann")));
        // A subtask belongs to its parent's person, not its creator.
        let sub = w.issue_by(Some(own), &by_user("bob")).await;
        assert_eq!(stored(sub).await, (person("bob"), None, person("ann")));
        // An agent: the person it acts for, else its run's, else none.
        let run = w.run_for(None, json!({})).await;
        w.run(
            "UPDATE heartbeat_runs SET responsible_user_id = 'cat' WHERE id = ?",
            &[&run.to_string()],
        )
        .await;
        for (creator, responsible) in [
            (by_agent(Some(run), Some("dan")), person("dan")),
            (by_agent(Some(run), None), person("cat")),
            (by_agent(None, None), None),
        ] {
            let id = w.issue_by(None, &creator).await;
            assert_eq!(stored(id).await, (None, agent.clone(), responsible));
        }
        // Placeholders are never stored as people.
        for nobody in ["local-board", "unknown", " "] {
            let id = w.issue_by(None, &by_user(nobody)).await;
            assert_eq!(stored(id).await, (None, None, None));
        }
    });
}

#[test]
fn imported_work_under_a_private_project_is_private_all_the_way_down() {
    sqlx::test_block_on(async {
        let w = World::new().await;
        w.project("private").await;
        // Listed bottom up, so order in the file cannot matter.
        let issues = [
            json!({ "slug": "c", "title": "C", "parent_slug": "b" }),
            json!({ "slug": "b", "title": "B", "parent_slug": "a" }),
            json!({ "slug": "a", "title": "A", "project_manifest_slug": "p" }),
            json!({ "slug": "d", "title": "D", "created_by_user_id": "ann" }),
        ];
        let out = w
            .store
            .import_apply_atomic(
                w.company,
                &paperclip_db::resource_visibility::ReadScope::System,
                &[],
                &[],
                &[],
                &issues,
                &BTreeMap::new(),
            )
            .await
            .expect("import");
        let ids: Vec<Uuid> = (0..4)
            .map(|at| Uuid::parse_str(out["issues"][at]["id"].as_str().expect("id")).expect("uuid"))
            .collect();
        let (c, b, a, d) = (ids[0], ids[1], ids[2], ids[3]);
        assert_eq!(w.row(a).await, expect("private", Some(a), None));
        assert_eq!(w.row(b).await, expect("private", Some(a), Some(a)));
        assert_eq!(w.row(c).await, expect("private", Some(a), Some(b)));
        assert_eq!(w.row(d).await, expect("open", None, None));
        // Imported work belongs to nobody, the importer included.
        let owned: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM issues WHERE created_by_user_id IS NOT NULL \
             OR created_by_agent_id IS NOT NULL OR responsible_user_id IS NOT NULL",
        )
        .fetch_one(w.store.pool())
        .await
        .expect("owned");
        assert_eq!(owned, 0);
        for (id, readable) in [(a, false), (b, false), (c, false), (d, true)] {
            assert_eq!(w.reads(&user("bob"), id).await, readable);
        }
    });
}

#[test]
fn the_migration_links_existing_rows_and_changes_no_visibility() {
    sqlx::test_block_on(async {
        let w = World::new().await;
        let top = w.private("ann").await;
        let child = w.issue(Some(top), None).await;
        let alone = w.issue(None, None).await;
        w.run(
            "UPDATE issues SET visibility = 'open' WHERE id = ?",
            &[&child.to_string()],
        )
        .await;
        w.run(
            "UPDATE issues SET privacy_root_issue_id = NULL, privacy_parent_issue_id = NULL",
            &[],
        )
        .await;
        let (_, backfill) = include_str!("../migrations/0109_task_privacy.sql")
            .split_once("-- Existing children")
            .expect("backfill");
        let (_, statements) = backfill.split_once('\n').expect("statements");
        for statement in statements.split_terminator(';') {
            if !statement.trim().is_empty() {
                w.run(statement, &[]).await;
            }
        }
        assert_eq!(w.row(top).await, expect("private", Some(top), None));
        assert_eq!(w.row(child).await, expect("open", None, Some(top)));
        assert_eq!(w.row(alone).await, expect("open", None, None));
    });
}

/// Rebuilding the walk for every ancestor made one batch over a deep
/// private tree take most of a minute; a linear walk is far below the
/// limit here, even unoptimized on a busy machine.
#[test]
fn a_deep_private_tree_is_read_in_one_batch_without_stalling() {
    const DEPTH: usize = 600;
    const LIMIT: std::time::Duration = std::time::Duration::from_secs(20);
    sqlx::test_block_on(async {
        let w = World::new().await;
        w.member("ann", "active").await;
        let mut above = w.private("ann").await;
        w.grant(above, "agent", &w.agent.to_string()).await;
        let mut ids = BTreeSet::from([above]);
        for _ in 1..DEPTH {
            let id = Uuid::now_v7();
            w.run(
                "INSERT INTO issues (id, company_id, title, visibility, \
                 privacy_parent_issue_id, created_at, updated_at) \
                 VALUES (?, ?, 'Deep', 'private', ?, ?, ?)",
                &[
                    &id.to_string(),
                    &w.company.to_string(),
                    &above.to_string(),
                    AT,
                    AT,
                ],
            )
            .await;
            ids.insert(id);
            above = id;
        }
        // More than one chunk of IDs, and both people of the pair.
        let started = std::time::Instant::now();
        for (scope, count) in [(agent(w.agent, Some("ann")), DEPTH), (user("bob"), 0)] {
            let found = w.store.readable_issue_ids(w.company, &scope, &ids).await;
            assert_eq!(found.expect("batch").len(), count);
        }
        assert!(started.elapsed() < LIMIT, "{:?}", started.elapsed());
    });
}

#[test]
fn a_personal_chat_is_closed_to_administrators_and_other_people() {
    sqlx::test_block_on(async {
        let w = World::new().await;
        w.member("ann", "active").await;
        w.member("bob", "active").await;
        let admin = |id: &str| ReadScope::Admin(id.to_owned());
        let chat = w.private("ann").await;
        w.run(
            "UPDATE issues SET conversation_user_id = 'ann', conversation_agent_id = ? \
             WHERE id = ?",
            &[&w.agent.to_string(), &chat.to_string()],
        )
        .await;
        w.run(
            "UPDATE issues SET assignee_agent_id = ? WHERE id = ?",
            &[&w.agent.to_string(), &chat.to_string()],
        )
        .await;
        // Bob even holds a grant on it.
        w.grant(chat, "user", "bob").await;
        for (scope, readable) in [
            (user("ann"), true),
            (admin("ann"), true),
            (agent(w.agent, Some("ann")), true),
            (agent(w.agent, None), true),
            (ReadScope::System, true),
            (user("bob"), false),
            (admin("root"), false),
            (agent(w.agent, Some("bob")), false),
            (agent(Uuid::now_v7(), None), false),
        ] {
            assert_eq!(w.reads(&scope, chat).await, readable, "{scope:?}");
        }
        // The local operator's chats are theirs, and a chat whose owner
        // is a placeholder belongs to no one who can sign in.
        for (owner, local) in [("local-board", true), ("unknown", false), ("", false)] {
            w.run(
                "UPDATE issues SET conversation_user_id = ? WHERE id = ?",
                &[owner, &chat.to_string()],
            )
            .await;
            assert_eq!(w.reads(&admin("local-board"), chat).await, local, "{owner}");
            assert!(!w.reads(&admin("root"), chat).await, "{owner}");
            assert!(!w.reads(&user("bob"), chat).await, "{owner}");
            assert!(w.reads(&agent(w.agent, None), chat).await, "{owner}");
        }
        // Without an owner it is an ordinary private task.
        w.run(
            "UPDATE issues SET conversation_user_id = NULL WHERE id = ?",
            &[&chat.to_string()],
        )
        .await;
        assert!(w.reads(&admin("root"), chat).await);
        assert!(w.reads(&user("bob"), chat).await);
        assert!(!w.reads(&user("cat"), chat).await);
    });
}

impl World {
    /// An active member who also has a user record, as a run's person must.
    async fn person(&self, id: &str) {
        self.run(
            "INSERT INTO \"user\" (id, name, email, created_at, updated_at) \
             VALUES (?1, ?1, ?1 || '@example.test', ?2, ?2)",
            &[id, AT],
        )
        .await;
        self.member(id, "active").await;
    }

    /// A task for the agent, with these columns set.
    async fn assigned(&self, set: &'static str, binds: &[&str]) -> Uuid {
        let id = self.issue(None, None).await;
        let (agent, id_text) = (self.agent.to_string(), id.to_string());
        self.run(
            "UPDATE issues SET assignee_agent_id = ? WHERE id = ?",
            &[&agent, &id_text],
        )
        .await;
        let binds: Vec<&str> = binds.iter().copied().chain([id_text.as_str()]).collect();
        self.run(set, &binds).await;
        id
    }

    async fn wake(&self, issue: Option<Uuid>, by: Option<&str>) -> Uuid {
        self.store
            .enqueue_wakeup(
                self.company,
                self.agent,
                issue,
                "test",
                None,
                &json!({ "manualUserWake": by.is_some() }),
                None,
                by.map(|_| "user"),
                by,
            )
            .await
            .expect("wake")
            .id
    }

    /// Status, error code and person of a run.
    async fn outcome(&self, run: Uuid) -> (String, Option<String>, Option<String>) {
        sqlx::query_as(
            "SELECT status, error_code, responsible_user_id FROM heartbeat_runs WHERE id = ?",
        )
        .bind(run.to_string())
        .fetch_one(self.store.pool())
        .await
        .expect("run")
    }
}

#[test]
fn a_run_speaks_only_for_someone_who_may_read_its_task() {
    sqlx::test_block_on(async {
        let w = World::new().await;
        for person in ["ann", "bob"] {
            w.person(person).await;
        }
        const PRIVATE: &str = "UPDATE issues SET visibility = 'private', \
             privacy_root_issue_id = id, responsible_user_id = ? WHERE id = ?";
        const NOBODY: &str = "UPDATE issues SET visibility = 'private', \
             privacy_root_issue_id = id, responsible_user_id = NULL WHERE id = ?";
        const CHAT: &str = "UPDATE issues SET visibility = 'private', \
             privacy_root_issue_id = id, responsible_user_id = ?1, conversation_user_id = ?1, \
             conversation_agent_id = assignee_agent_id WHERE id = ?2";
        const OPEN: &str = "UPDATE issues SET responsible_user_id = NULL WHERE id = ?";
        for (set, binds, person) in [
            // Ann is the company's oldest member, so the last resort.
            (OPEN, vec![], Some("ann")),
            (PRIVATE, vec!["bob"], Some("bob")),
            (NOBODY, vec![], None),
            (CHAT, vec!["bob"], Some("bob")),
            (CHAT, vec!["local-board"], None),
        ] {
            let issue = w.assigned(set, &binds).await;
            let run = w.wake(Some(issue), None).await;
            let claimed = w.store.claim_next_run(w.agent).await.expect("claim");
            assert_eq!(claimed.expect("a run").id, run, "{set} {binds:?}");
            let expected = ("running".to_owned(), None, person.map(str::to_owned));
            assert_eq!(w.outcome(run).await, expected, "{set} {binds:?}");
        }
    });
}

#[test]
fn a_run_stops_when_its_person_has_lost_the_task() {
    sqlx::test_block_on(async {
        let w = World::new().await;
        for person in ["ann", "bob"] {
            w.person(person).await;
        }
        const TO_BOB: &str = "UPDATE issues SET visibility = 'private', \
             privacy_root_issue_id = id, responsible_user_id = 'bob' WHERE id = ?";
        let stopped = (
            "cancelled".to_owned(),
            Some("issue_access_lost".to_owned()),
            Some("ann".to_owned()),
        );
        const KEEP: &str = "UPDATE issues SET updated_at = updated_at WHERE id = ?";

        // Before it is claimed: the next run in the queue goes ahead.
        let issue = w.assigned(KEEP, &[]).await;
        let run = w.wake(Some(issue), Some("ann")).await;
        let next = w.wake(None, None).await;
        w.run(TO_BOB, &[&issue.to_string()]).await;
        let claimed = w.store.claim_next_run(w.agent).await.expect("claim");
        assert_eq!(claimed.expect("the next run").id, next);
        assert_eq!(w.outcome(run).await, stopped);

        // Between claiming and starting: the task is free again.
        let issue = w.assigned(KEEP, &[]).await;
        let run = w.wake(Some(issue), Some("ann")).await;
        let claimed = w.store.claim_next_run(w.agent).await.expect("claim");
        let claimed = claimed.expect("a run");
        assert_eq!(claimed.id, run);
        w.store
            .checkout_issue(issue, w.agent, run)
            .await
            .expect("checkout");
        w.run(TO_BOB, &[&issue.to_string()]).await;
        let (admitted, _) = w
            .store
            .admit_heartbeat_execution(&claimed)
            .await
            .expect("admission");
        assert_eq!(admitted.status.as_str(), "cancelled");
        assert_eq!(w.outcome(run).await, stopped);
        let task = w.store.get_issue(issue).await.expect("task");
        assert!(!task.is_locked(), "{task:?}");
        let wake: String =
            sqlx::query_scalar("SELECT status FROM agent_wakeup_requests WHERE run_id = ?")
                .bind(run.to_string())
                .fetch_one(w.store.pool())
                .await
                .expect("wake");
        assert_eq!(wake, "cancelled");

        // Whoever kept the task is served.
        let run = w.wake(Some(issue), Some("bob")).await;
        let claimed = w.store.claim_next_run(w.agent).await.expect("claim");
        assert_eq!(claimed.expect("a run").id, run);
        let served = ("running".to_owned(), None, Some("bob".to_owned()));
        assert_eq!(w.outcome(run).await, served);
    });
}

#[test]
fn a_person_nobody_asked_for_is_chosen_among_the_readers() {
    sqlx::test_block_on(async {
        let w = World::new().await;
        for person in ["ann", "bob"] {
            w.person(person).await;
        }
        const KEEP: &str = "UPDATE issues SET updated_at = updated_at WHERE id = ?";
        const TO_BOB: &str = "UPDATE issues SET visibility = 'private', \
             privacy_root_issue_id = id, responsible_user_id = 'bob' WHERE id = ?";
        const PRIVATE: &str = "UPDATE issues SET visibility = 'private', \
             privacy_root_issue_id = id, responsible_user_id = NULL WHERE id = ?";
        let for_bob = ("running".to_owned(), None, Some("bob".to_owned()));

        // Ann, the oldest member, was noted when the run was queued.
        let issue = w.assigned(KEEP, &[]).await;
        let run = w.wake(Some(issue), None).await;
        assert_eq!(w.outcome(run).await.2.as_deref(), Some("ann"));
        w.run(TO_BOB, &[&issue.to_string()]).await;
        let claimed = w.store.claim_next_run(w.agent).await.expect("claim");
        assert_eq!(claimed.expect("a run").id, run);
        assert_eq!(w.outcome(run).await, for_bob);

        // Only Bob, who answered a question there, reads this one.
        let issue = w.assigned(PRIVATE, &[]).await;
        w.grant(issue, "user", "bob").await;
        let (user, bob, payload) = (Some("user"), Some("bob"), json!({}));
        let queued = w.store.enqueue_wakeup(
            w.company,
            w.agent,
            Some(issue),
            "test",
            None,
            &payload,
            None,
            user,
            bob,
        );
        let run = queued.await.expect("wake").id;
        let claimed = w.store.claim_next_run(w.agent).await.expect("claim");
        assert_eq!(claimed.expect("a run").id, run);
        assert_eq!(w.outcome(run).await, for_bob);

        // The agent must read the task too. The stop leaves a note.
        let issue = w.assigned(TO_BOB, &[]).await;
        let run = w.wake(Some(issue), bob).await;
        const TAKEN: &str = "UPDATE issues SET assignee_agent_id = NULL WHERE id = ?";
        w.run(TAKEN, &[&issue.to_string()]).await;
        let claimed = w.store.claim_next_run(w.agent).await.expect("claim");
        assert!(claimed.is_none(), "{claimed:?}");
        let (status, code, _) = w.outcome(run).await;
        assert_eq!(status, "cancelled");
        assert_eq!(code.as_deref(), Some("issue_access_lost"));
        let noted: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM activity_log WHERE entity_id = ? \
             AND action = 'issue.run_access_lost'",
        )
        .bind(issue.to_string())
        .fetch_one(w.store.pool())
        .await
        .expect("activity");
        assert_eq!(noted, 1);
    });
}

impl World {
    async fn set_private(&self, issue: Uuid, private: bool, by: &str) -> Result<(), String> {
        let change = IssueUpdate {
            private: Some(private),
            by: IssueCreator {
                user_id: Some(by.to_owned()),
                ..IssueCreator::default()
            },
            ..IssueUpdate::default()
        };
        let done = self.store.update_issue(issue, change).await;
        done.map(|_| ()).map_err(|err| err.to_string())
    }

    async fn project_of(&self, issue: Uuid) -> Option<Uuid> {
        self.store.get_issue(issue).await.expect("issue").project_id
    }
}

#[test]
fn making_a_task_private_takes_everything_below_it_along() {
    sqlx::test_block_on(async {
        let w = World::new().await;
        let by_ann = IssueCreator {
            user_id: Some("ann".to_owned()),
            ..IssueCreator::default()
        };
        let top = w.issue_by(None, &by_ann).await;
        let child = w.issue_by(Some(top), &by_ann).await;
        let below = w.issue_by(Some(child), &by_ann).await;
        let beside = w.issue_by(None, &by_ann).await;
        w.run(
            "UPDATE issues SET assignee_user_id = 'cat' WHERE id = ?",
            &[&below.to_string()],
        )
        .await;
        for id in [top, child, below, beside] {
            assert!(w.reads(&user("bob"), id).await);
        }

        w.set_private(top, true, "ann").await.expect("private");
        for (id, open) in [(top, false), (child, false), (below, false), (beside, true)] {
            assert_eq!(w.reads(&user("bob"), id).await, open);
            assert!(w.reads(&user("ann"), id).await);
        }
        // Its assignee keeps the one below, also once it is someone else's.
        assert!(w.reads(&user("cat"), below).await);
        assert!(!w.reads(&user("cat"), child).await);
        w.run(
            "UPDATE issues SET assignee_user_id = NULL WHERE id = ?",
            &[&below.to_string()],
        )
        .await;
        assert!(w.reads(&user("cat"), below).await);

        // It went to Ann's personal project, one for all of her tasks.
        let personal = w.project_of(top).await.expect("project");
        w.set_private(beside, true, "ann").await.expect("private");
        assert_eq!(w.project_of(beside).await, Some(personal));
        assert_eq!(w.project_of(child).await, None);
        let ids = BTreeSet::from([personal]);
        let readable = async |scope: &ReadScope| {
            let ids = w.store.readable_project_ids(w.company, scope, &ids).await;
            !ids.expect("projects").is_empty()
        };
        assert!(readable(&user("ann")).await);
        assert!(!readable(&user("bob")).await);

        // Opening it leaves the project; what is below stays private.
        let refused = w.set_private(child, false, "ann").await.unwrap_err();
        assert!(refused.contains("inherits private access"), "{refused}");
        w.set_private(top, false, "ann").await.expect("open");
        assert_eq!(w.project_of(top).await, None);
        assert!(w.reads(&user("bob"), top).await);
        assert!(!w.reads(&user("bob"), child).await);
        w.set_private(child, false, "ann").await.expect("open");
        assert!(w.reads(&user("bob"), child).await);
        assert!(!w.reads(&user("bob"), below).await);
    });
}

#[test]
fn a_private_project_protects_its_tasks_and_what_is_below_them() {
    sqlx::test_block_on(async {
        let w = World::new().await;
        w.member("ann", "active").await;
        let by = |id: &str| IssueCreator {
            user_id: Some(id.to_owned()),
            ..IssueCreator::default()
        };
        let project = w.project("open").await;
        let inside = w.issue(None, Some(project)).await;
        let outside = w.issue(Some(inside), None).await;
        w.run(
            "UPDATE issues SET assignee_user_id = 'cat' WHERE id = ?",
            &[&outside.to_string()],
        )
        .await;
        let ann = by("ann");
        let change = w.store.set_project_privacy(w.company, project, true, &ann);
        change.await.expect("private");
        for id in [inside, outside] {
            assert!(!w.reads(&user("bob"), id).await);
            assert!(w.reads(&user("ann"), id).await);
        }
        assert!(w.reads(&user("cat"), outside).await);
        assert!(!w.reads(&user("cat"), inside).await);
        let refused = w.set_private(inside, false, "ann").await.unwrap_err();
        assert!(refused.contains("private project"), "{refused}");
        // A task made there is private, and its assignee may open it.
        let new = w.issue(None, Some(project)).await;
        assert!(!w.reads(&user("bob"), new).await);

        // Opening the project opens none of them.
        let change = w.store.set_project_privacy(w.company, project, false, &ann);
        change.await.expect("open");
        for id in [inside, outside] {
            assert!(!w.reads(&user("bob"), id).await);
        }
        w.set_private(inside, false, "ann").await.expect("open");
        assert!(w.reads(&user("bob"), inside).await);
        assert_eq!(w.project_of(inside).await, Some(project));
    });
}

#[test]
fn a_task_can_start_private() {
    sqlx::test_block_on(async {
        let w = World::new().await;
        let ann = IssueCreator {
            user_id: Some("ann".to_owned()),
            private: true,
            ..IssueCreator::default()
        };
        let own = w.issue_by(None, &ann).await;
        assert!(w.reads(&user("ann"), own).await);
        assert!(!w.reads(&user("bob"), own).await);
        assert!(w.project_of(own).await.is_some());
        // Below private work it stays where it was put.
        let sub = w.issue_by(Some(own), &ann).await;
        assert_eq!(w.project_of(sub).await, None);

        // An agent keeps access to what it made, and needs a person.
        let for_ann = IssueCreator {
            user_id: None,
            agent_id: Some(w.agent),
            responsible_user_id: Some("ann".to_owned()),
            ..ann.clone()
        };
        let made = w.issue_by(None, &for_ann).await;
        let agent = ReadScope::Agent {
            agent_id: w.agent,
            on_behalf_of: None,
        };
        assert!(w.reads(&agent, made).await);
        assert!(w.reads(&user("ann"), made).await);
        assert!(!w.reads(&user("bob"), made).await);
        let alone = IssueCreator {
            responsible_user_id: None,
            ..for_ann
        };
        let new = new_issue(None, None);
        let refused = w
            .store
            .create_issue_stamped(w.company, Uuid::now_v7(), None, &new, &alone)
            .await
            .unwrap_err();
        assert!(
            refused.to_string().contains("responsible user"),
            "{refused}"
        );
        // The local operator has no user record, and gets a project too.
        let nobody = IssueCreator {
            private: true,
            ..IssueCreator::default()
        };
        let local = w.issue_by(None, &nobody).await;
        assert!(w.project_of(local).await.is_some());
        assert!(!w.reads(&user("bob"), local).await);
    });
}

#[test]
fn opening_a_project_leaves_its_private_tasks_to_its_members() {
    sqlx::test_block_on(async {
        let w = World::new().await;
        w.member("ann", "active").await;
        w.member("cat", "active").await;
        let ann = IssueCreator {
            user_id: Some("ann".to_owned()),
            ..IssueCreator::default()
        };
        let project = w.project("open").await;
        // Nobody in particular made these.
        let top = w.issue(None, Some(project)).await;
        let below = w.issue(Some(top), Some(project)).await;
        let private = async |private: bool| {
            let change = w
                .store
                .set_project_privacy(w.company, project, private, &ann);
            change.await.expect("visibility");
        };
        let readers = async |expected: [(&str, bool); 3]| {
            for (person, reads) in expected {
                for id in [top, below] {
                    assert_eq!(w.reads(&user(person), id).await, reads, "{person}");
                }
            }
        };
        let given = async || -> i64 {
            sqlx::query_scalar(
                "SELECT COUNT(*) FROM issue_access_grants \
                 WHERE source = 'project' AND revoked_at IS NULL",
            )
            .fetch_one(w.store.pool())
            .await
            .expect("count")
        };
        private(true).await;
        let add = |person: &'static str| {
            w.store
                .insert_project_access_member(w.company, project, "user", person)
        };
        add("cat").await.expect("member");
        readers([("ann", true), ("bob", false), ("cat", true)]).await;

        private(false).await;
        readers([("ann", true), ("bob", false), ("cat", true)]).await;
        // One each: the task on top brings the other along.
        assert_eq!(given().await, 2);

        // Leaving the project takes it back.
        let members = w.store.project_access(w.company, project).await;
        let members = members.expect("members");
        let cat = members.iter().find(|row| row.subject_id == "cat");
        let cat = Uuid::parse_str(&cat.expect("cat").id).expect("id");
        let remove = || {
            w.store
                .remove_project_access_member(w.company, project, cat)
        };
        assert!(remove().await.expect("removed"));
        assert!(!remove().await.expect("gone"));
        readers([("ann", true), ("bob", false), ("cat", false)]).await;

        // Private again, being a member is what counts.
        private(true).await;
        assert_eq!(given().await, 0);
        readers([("ann", true), ("bob", false), ("cat", false)]).await;
    });
}

#[test]
fn a_change_of_privacy_locks_nobody_out() {
    sqlx::test_block_on(async {
        let w = World::new().await;
        // An unnamed task in an open project, closed by Eve.
        let project = w.project("open").await;
        let task = w.issue(None, Some(project)).await;
        let below = w.issue(Some(task), None).await;
        w.set_private(task, true, "eve").await.expect("private");
        for id in [task, below] {
            assert!(w.reads(&user("eve"), id).await);
            assert!(!w.reads(&user("bob"), id).await);
        }

        // Closing a task is no way into private work below it.
        let above = w.issue(None, Some(project)).await;
        let hidden = w.issue(Some(above), None).await;
        w.run(
            "UPDATE issues SET visibility = 'private', privacy_root_issue_id = id, \
             responsible_user_id = 'bob' WHERE id = ?",
            &[&hidden.to_string()],
        )
        .await;
        // Asking for what is already so changes nothing.
        w.set_private(above, false, "eve").await.expect("open");
        w.set_private(hidden, true, "bob").await.expect("private");
        for private in [true, false, true] {
            w.set_private(above, private, "eve").await.expect("change");
            assert!(w.reads(&user("eve"), above).await);
            assert_eq!(w.reads(&user("bob"), above).await, !private);
            assert!(!w.reads(&user("eve"), hidden).await);
            assert!(w.reads(&user("bob"), hidden).await);
        }

        // Whoever read a task through the one above keeps it when that
        // one is opened, and nobody else gets it.
        let top = w.private("ann").await;
        w.grant(top, "user", "cat").await;
        let child = w.issue(Some(top), None).await;
        let deep = w.issue(Some(child), None).await;
        w.set_private(top, false, "ann").await.expect("open");
        assert!(w.reads(&user("bob"), top).await);
        for (person, reads) in [("ann", true), ("cat", true), ("bob", false)] {
            for id in [child, deep] {
                assert_eq!(w.reads(&user(person), id).await, reads, "{person}");
            }
        }
    });
}

#[test]
fn an_agent_of_the_local_operator_makes_private_tasks() {
    sqlx::test_block_on(async {
        let w = World::new().await;
        let by = IssueCreator {
            agent_id: Some(w.agent),
            responsible_user_id: Some("local-board".to_owned()),
            private: true,
            ..IssueCreator::default()
        };
        let made = w.issue_by(None, &by).await;
        let issue = w.store.get_issue(made).await.expect("issue");
        assert!(issue.project_id.is_some());
        assert!(!w.reads(&user("bob"), made).await);
        let privacy = w.store.issue_privacy(w.company, made).await;
        assert_eq!(privacy.expect("privacy").responsible_user_id, None);
    });
}

#[test]
fn an_open_task_takes_no_grants() {
    sqlx::test_block_on(async {
        let w = World::new().await;
        let open = w.issue(None, None).await;
        let by = IssueCreator::default();
        let refused = w
            .store
            .grant_issue_access(w.company, open, ("user", "bob"), &by)
            .await
            .unwrap_err();
        assert!(refused.to_string().contains("do not require"), "{refused}");
        // An agent's own setting for who may find it is shown.
        let mine = w.private("ann").await;
        w.run(
            "UPDATE agents SET permissions = \
             '{\"authorizationPolicy\":{\"agentVisibility\":{\"mode\":\"private\"}}}' \
             WHERE id = ?",
            &[&w.agent.to_string()],
        )
        .await;
        let agent = w.agent.to_string();
        for (subject, shown) in [
            (("agent", agent.as_str()), Some("private")),
            (("user", "bob"), None),
        ] {
            let granted = w
                .store
                .grant_issue_access(w.company, mine, subject, &by)
                .await;
            let (grant, _) = granted.expect("grant");
            assert_eq!(grant.subject.agent_visibility.as_deref(), shown);
        }
    });
}

#[test]
fn a_project_is_not_closed_over_private_tasks_its_members_cannot_open() {
    sqlx::test_block_on(async {
        let w = World::new().await;
        w.member("eve", "active").await;
        let eve = IssueCreator {
            user_id: Some("eve".to_owned()),
            ..IssueCreator::default()
        };
        let project = w.project("open").await;
        let carls = w.issue(None, Some(project)).await;
        w.run(
            "UPDATE issues SET responsible_user_id = 'carl' WHERE id = ?",
            &[&carls.to_string()],
        )
        .await;
        let hidden = w.issue(Some(carls), Some(project)).await;
        w.run(
            "UPDATE issues SET visibility = 'private', privacy_root_issue_id = id, \
             responsible_user_id = 'bob' WHERE id = ?",
            &[&hidden.to_string()],
        )
        .await;
        let close = || w.store.set_project_privacy(w.company, project, true, &eve);
        let refused = close().await.unwrap_err().to_string();
        assert!(refused.contains("members can open: 1."), "{refused}");
        assert!(!refused.contains(&hidden.to_string()));
        // Nothing was changed on the way.
        assert!(w.reads(&user("dan"), carls).await);
        let members = w.store.project_access(w.company, project).await;
        assert!(members.expect("members").is_empty());

        w.grant(hidden, "user", "eve").await;
        close().await.expect("private");
        // Whoever owns the task above it still may not open it.
        for (person, reads) in [
            ("eve", true),
            ("bob", true),
            ("carl", false),
            ("dan", false),
        ] {
            assert_eq!(w.reads(&user(person), hidden).await, reads, "{person}");
        }
        assert!(w.reads(&user("carl"), carls).await);
        assert!(!w.reads(&user("dan"), carls).await);
    });
}

#[test]
fn access_from_a_project_becomes_the_tasks_own_when_given() {
    sqlx::test_block_on(async {
        let w = World::new().await;
        w.member("ann", "active").await;
        w.member("cat", "active").await;
        let ann = IssueCreator {
            user_id: Some("ann".to_owned()),
            ..IssueCreator::default()
        };
        let project = w.project("open").await;
        let task = w.issue(None, Some(project)).await;
        let set = |private| {
            w.store
                .set_project_privacy(w.company, project, private, &ann)
        };
        set(true).await.expect("private");
        let add = w
            .store
            .insert_project_access_member(w.company, project, "user", "cat");
        add.await.expect("member");
        set(false).await.expect("open");
        let given = w
            .store
            .grant_issue_access(w.company, task, ("user", "cat"), &ann);
        let (grant, created) = given.await.expect("grant");
        assert_eq!((grant.source.as_str(), created), ("explicit", true));
        let members = w.store.project_access(w.company, project).await;
        let members = members.expect("members");
        let cat = members.iter().find(|row| row.subject_id == "cat");
        let cat = Uuid::parse_str(&cat.expect("cat").id).expect("id");
        let removed = w
            .store
            .remove_project_access_member(w.company, project, cat);
        assert!(removed.await.expect("removed"));
        assert!(w.reads(&user("cat"), task).await);
    });
}

#[test]
fn a_task_closed_meanwhile_is_not_handed_over_unchecked() {
    sqlx::test_block_on(async {
        let w = World::new().await;
        for (task, allowed) in [
            (w.issue(None, None).await, true),
            (w.private("ann").await, false),
        ] {
            let change = IssueUpdate {
                assignee_user_id: Some(Some("bob".to_owned())),
                assign_only_open: true,
                ..IssueUpdate::default()
            };
            assert_eq!(w.store.update_issue(task, change).await.is_ok(), allowed);
            assert_eq!(w.reads(&user("bob"), task).await, allowed);
        }
    });
}

#[test]
fn a_project_is_closed_after_its_owner_has_left() {
    sqlx::test_block_on(async {
        let w = World::new().await;
        for person in ["ann", "bob"] {
            w.member(person, "active").await;
        }
        let by = |id: &str| IssueCreator {
            user_id: Some(id.to_owned()),
            ..IssueCreator::default()
        };
        let ann = by("ann");
        let new = NewProject {
            name: "P".to_owned(),
            ..NewProject::default()
        };
        let made = w.store.make_project(w.company, &new, &ann).await;
        let ProjectMade::New(project, _) = made.expect("project") else {
            panic!("it is new");
        };
        let project = project.id;
        let bobs = w.issue(None, Some(project)).await;
        w.run(
            "UPDATE issues SET visibility = 'private', privacy_root_issue_id = id, \
             responsible_user_id = 'bob' WHERE id = ?",
            &[&bobs.to_string()],
        )
        .await;
        let close = async || {
            w.store
                .set_project_privacy(w.company, project, true, &by("bob"))
                .await
        };
        // While Ann is there, she would get to read Bob's task.
        close().await.expect_err("Ann may not open it");
        w.run(
            "UPDATE company_memberships SET status = 'archived' WHERE principal_id = 'ann'",
            &[],
        )
        .await;
        close().await.expect("private");
        let members = w.store.project_access(w.company, project).await;
        let members = members.expect("members");
        let members: Vec<&str> = members.iter().map(|row| row.subject_id.as_str()).collect();
        assert_eq!(members, ["bob"]);
        let privacy = w.store.project_privacy(w.company, project).await;
        let owner = privacy.expect("privacy").privacy_owner_user_id;
        assert_eq!(owner.as_deref(), Some("bob"));
        assert!(!w.reads(&user("ann"), bobs).await);
    });
}

#[test]
fn a_personal_project_stays_private() {
    sqlx::test_block_on(async {
        let w = World::new().await;
        let ann = IssueCreator {
            user_id: Some("ann".to_owned()),
            private: true,
            ..IssueCreator::default()
        };
        let task = w.issue_by(None, &ann).await;
        let project = w.project_of(task).await.expect("project");
        let opened = w.store.set_project_privacy(w.company, project, false, &ann);
        let refused = opened.await.unwrap_err().to_string();
        assert!(refused.contains("stays private"), "{refused}");
        w.set_private(task, false, "ann").await.expect("open");
        assert!(w.reads(&user("bob"), task).await);
    });
}
