//! W2-17 S1: the task privacy rule and its data (migration 0109).
//! The full truth table was compared with an independent model of the
//! TS predicate when this was written; these cases pin each arm.

use std::collections::BTreeSet;

use paperclip_db::resource_visibility::{ReadScope, issue_read_condition};
use paperclip_db::{NewIssue, Store};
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
        let new = NewIssue {
            project_id: project,
            goal_id: None,
            parent_id: parent,
            title: "Task".to_owned(),
            description: None,
            priority: IssuePriority::Medium,
            assignee_agent_id: None,
            assignee_user_id: None,
            blocked_by_issue_ids: vec![],
        };
        let created = self.store.create_issue(company, new).await;
        created.expect("issue").id
    }

    async fn issue(&self, parent: Option<Uuid>, project: Option<Uuid>) -> Uuid {
        self.issue_in(self.company, parent, project).await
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
        assert!(w.reads(&ReadScope::Unrestricted, private).await);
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
        let row = |id: Uuid| {
            let pool = w.store.pool().clone();
            async move {
                sqlx::query_as::<_, (String, Option<String>, Option<String>)>(
                    "SELECT visibility, privacy_root_issue_id, privacy_parent_issue_id \
                 FROM issues WHERE id = ?",
                )
                .bind(id.to_string())
                .fetch_one(&pool)
                .await
                .expect("row")
            }
        };
        let expect = |visibility: &str, root: Option<Uuid>, parent: Option<Uuid>| {
            (
                visibility.to_owned(),
                root.map(|id| id.to_string()),
                parent.map(|id| id.to_string()),
            )
        };
        assert_eq!(row(child).await, expect("private", Some(top), Some(top)));
        assert_eq!(row(leaf).await, expect("private", Some(top), Some(child)));
        assert_eq!(
            row(in_project).await,
            expect("private", Some(in_project), None)
        );
        assert_eq!(row(plain).await, expect("open", None, None));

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
        for scope in [user("bob"), ReadScope::Unrestricted] {
            let found = w.store.readable_issue_ids(w.company, &scope, &outside);
            assert!(found.await.expect("batch").is_empty(), "{scope:?}");
        }
    });
}
