//! A company that comes to be together with all that is in it (P80).

use serde_json::Value;
use sqlx::AnyConnection;
use uuid::Uuid;

use crate::imported_tasks::TaskParts;
use crate::resource_visibility::ReadScope;
use crate::{Store, StoreError, StoreResult, fmt_time, new_id, now};

/// What the ids of tasks begin with when the name of the company has no letters.
const USUAL_PREFIX: &str = "CMP";
/// How often a letter is added to a prefix that is taken.
const TRIES: usize = 10_000;

/// A company that an import makes.
#[derive(Debug, Clone, Copy)]
pub struct NewCompany<'a> {
    /// Chosen beforehand, as its secrets are encrypted for it.
    pub id: Uuid,
    pub name: &'a str,
    pub description: Option<&'a str>,
    pub needs_approval: bool,
    /// Whose it is, and what they may do there.
    pub owner: &'a str,
    pub rights: &'a [&'a str],
}

/// What is brought into a company.
#[derive(Debug, Clone, Copy)]
pub struct Brought<'a> {
    pub agents: &'a [Value],
    pub projects: &'a [Value],
    pub goals: &'a [Value],
    pub issues: &'a [Value],
    pub skills: &'a [Value],
    /// What goes with the tasks. Without it they only have their texts.
    pub parts: Option<TaskParts<'a>>,
    pub ciphertexts: &'a std::collections::BTreeMap<String, String>,
    /// The upload that all of it came in. It is over in the same change.
    pub transfer: Option<Uuid>,
}

/// The first letters of a name (TS `deriveIssuePrefixBase`).
fn prefix_of(name: &str) -> String {
    let letters = name.to_uppercase();
    let letters = letters.chars().filter(char::is_ascii_uppercase);
    let prefix: String = letters.take(3).collect();
    match prefix.as_str() {
        "" => USUAL_PREFIX.to_owned(),
        _ => prefix,
    }
}

impl Store {
    /// Make a company with all that is brought into it, or nothing at all.
    pub async fn import_new_company(
        &self,
        new: &NewCompany<'_>,
        scope: &ReadScope,
        brought: &Brought<'_>,
    ) -> StoreResult<Value> {
        self.import_all(new.id, Some(new), scope, brought).await
    }

    /// Bring all of this into a company that is there, or nothing of it.
    pub async fn import_into(
        &self,
        company: Uuid,
        scope: &ReadScope,
        brought: &Brought<'_>,
    ) -> StoreResult<Value> {
        self.import_all(company, None, scope, brought).await
    }

    pub(crate) async fn insert_new_company_on(
        conn: &mut AnyConnection,
        new: &NewCompany<'_>,
    ) -> StoreResult<()> {
        let base = prefix_of(new.name);
        let taken: Vec<String> =
            sqlx::query_scalar("SELECT issue_prefix FROM companies WHERE issue_prefix LIKE ?")
                .bind(format!("{base}%"))
                .fetch_all(&mut *conn)
                .await?;
        let mut free = (0..TRIES).map(|more| format!("{base}{}", "A".repeat(more)));
        let is_free =
            |prefix: &String| !taken.iter().any(|other| other.eq_ignore_ascii_case(prefix));
        let prefix = free.find(is_free).ok_or_else(|| {
            StoreError::Conflict(format!("no issue prefix that begins with {base} is free"))
        })?;
        let (company, stamp) = (new.id.to_string(), fmt_time(now()));
        sqlx::query(
            "INSERT INTO companies (id, name, description, issue_prefix, \
             default_responsible_user_id, require_board_approval_for_new_agents, created_at, \
             updated_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(&company)
        .bind(new.name.to_owned())
        .bind(new.description.map(str::to_owned))
        .bind(prefix)
        .bind(new.owner.to_owned())
        .bind(i64::from(new.needs_approval))
        .bind(&stamp)
        .bind(&stamp)
        .execute(&mut *conn)
        .await?;
        Self::insert_owner_on(conn, &company, (new.owner, new.rights), &stamp).await
    }

    /// The membership of whose a company is, with its rights.
    pub(crate) async fn insert_owner_on(
        conn: &mut AnyConnection,
        company: &str,
        (owner, rights): (&str, &[&str]),
        stamp: &str,
    ) -> StoreResult<()> {
        sqlx::query(
            "INSERT INTO company_memberships (id, company_id, principal_type, principal_id, \
             status, membership_role, created_at, updated_at) \
             VALUES (?, ?, 'user', ?, 'active', 'owner', ?, ?)",
        )
        .bind(new_id().to_string())
        .bind(company.to_owned())
        .bind(owner.to_owned())
        .bind(stamp.to_owned())
        .bind(stamp.to_owned())
        .execute(&mut *conn)
        .await?;
        let by = (owner != "local-board").then(|| owner.to_owned());
        for right in rights {
            sqlx::query(
                "INSERT INTO principal_permission_grants (id, company_id, principal_type, \
                 principal_id, permission_key, scope, granted_by_user_id, created_at, updated_at) \
                 VALUES (?, ?, 'user', ?, ?, NULL, ?, ?, ?)",
            )
            .bind(new_id().to_string())
            .bind(company.to_owned())
            .bind(owner.to_owned())
            .bind((*right).to_owned())
            .bind(by.clone())
            .bind(stamp.to_owned())
            .bind(stamp.to_owned())
            .execute(&mut *conn)
            .await?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use paperclip_domain::AgentStatus;
    use serde_json::json;

    use super::*;

    #[test]
    fn a_company_comes_with_all_that_is_in_it_or_not_at_all() {
        sqlx::test_block_on(comes());
    }

    async fn comes() {
        let store = Store::connect_memory().await.unwrap();
        store.create_company("Moonshot", "MOO").await.unwrap();
        let rights = ["agents:create"];
        let new = |name: &'static str| NewCompany {
            id: Uuid::new_v4(),
            name,
            description: Some("Up"),
            needs_approval: true,
            owner: "local-board",
            rights: &rights,
        };
        let agent = |role: &str| {
            json!({
                "slug": "ada", "name": "Ada", "role": role, "adapter_type": "claude_local",
                "paused": true,
            })
        };
        let none = BTreeMap::new();
        let brings = async |new: NewCompany<'_>, agents: &[Value]| {
            let brought = Brought {
                agents,
                projects: &[],
                goals: &[],
                issues: &[],
                skills: &[],
                parts: None,
                ciphertexts: &none,
                transfer: None,
            };
            let scope = ReadScope::System;
            store.import_new_company(&new, &scope, &brought).await
        };
        let first = new("Moon Shot");
        brings(first, &[agent("engineer")]).await.unwrap();
        let company = store.get_company(first.id).await.unwrap();
        assert_eq!(company.issue_prefix, "MOOA");
        assert!(company.require_board_approval_for_new_agents);
        assert_eq!(company.description.as_deref(), Some("Up"));
        let agents = store.list_agents(first.id).await.unwrap();
        assert_eq!(agents[0].status, AgentStatus::Paused);
        let why: Option<String> =
            sqlx::query_scalar("SELECT pause_reason FROM agents WHERE id = ?")
                .bind(agents[0].id.to_string())
                .fetch_one(store.pool())
                .await
                .unwrap();
        assert_eq!(why.as_deref(), Some("import"));
        let member = store.find_membership(first.id, "user", "local-board");
        assert_eq!(member.await.unwrap().unwrap()["membershipRole"], "owner");

        let second = new("moo");
        assert!(brings(second, &[agent("wizard")]).await.is_err());
        assert!(store.get_company(second.id).await.is_err());
        // Two agents of the same id: the second is refused by the database.
        let mut twice = agent("engineer");
        twice["id"] = json!(Uuid::new_v4());
        assert!(brings(second, &[twice.clone(), twice]).await.is_err());
        assert!(store.get_company(second.id).await.is_err());
        let third = new("123");
        brings(third, &[]).await.unwrap();
        let company = store.get_company(third.id).await.unwrap();
        assert_eq!(company.issue_prefix, USUAL_PREFIX);
    }
}
