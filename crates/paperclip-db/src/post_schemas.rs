//! What the data that programs send along has to be like (P62). See migration
//! 0170.

use paperclip_domain::{new_id, now};
use serde_json::Value;
use sqlx::AnyConnection;
use sqlx::any::AnyRow;
use uuid::Uuid;

use super::{Store, StoreResult, fmt_time, int, json_text, opt_text, text};

#[derive(Debug, Clone, PartialEq)]
pub struct PostSchema {
    pub id: String,
    pub name: String,
    pub version: i64,
    pub description: Option<String>,
    pub schema: Value,
    pub created_at: String,
}

/// Who adds one: an agent or a person, and by which name.
#[derive(Debug, Clone, Default)]
pub struct SchemaAuthor {
    pub agent: Option<Uuid>,
    pub user: Option<String>,
    pub profile: Option<String>,
}

/// How many there can be, and how many characters they can have together.
#[derive(Debug, Clone, Copy)]
pub struct SchemaRoom {
    pub count: i64,
    pub size: i64,
}

#[derive(Debug, Clone, Copy)]
pub struct SchemaLimits {
    pub company: SchemaRoom,
    /// Of one agent or person.
    pub author: SchemaRoom,
}

#[derive(Debug, Clone, PartialEq)]
pub enum SchemaAdded {
    New(PostSchema),
    /// There is one of this name and version, which can be another.
    There(PostSchema),
    TooMany,
}

fn schema_of(row: &AnyRow) -> StoreResult<PostSchema> {
    Ok(PostSchema {
        id: text(row, "id")?,
        name: text(row, "name")?,
        version: int(row, "version")?,
        description: opt_text(row, "description")?,
        schema: json_text(row, "json_schema")?,
        created_at: text(row, "created_at")?,
    })
}

async fn schema_on(
    conn: &mut AnyConnection,
    company: Uuid,
    name: &str,
    version: i64,
) -> StoreResult<Option<PostSchema>> {
    let row = sqlx::query(
        "SELECT * FROM company_schemas WHERE company_id = ? AND name = ? \
         AND version = CAST(? AS INTEGER)",
    )
    .bind(company.to_string())
    .bind(name.to_owned())
    .bind(version)
    .fetch_optional(conn)
    .await?;
    row.as_ref().map(schema_of).transpose()
}

impl Store {
    pub async fn post_schemas(&self, company: Uuid) -> StoreResult<Vec<PostSchema>> {
        let rows = sqlx::query(
            "SELECT * FROM company_schemas WHERE company_id = ? ORDER BY name, version",
        )
        .bind(company.to_string())
        .fetch_all(self.pool())
        .await?;
        rows.iter().map(schema_of).collect()
    }

    pub async fn post_schema(
        &self,
        company: Uuid,
        name: &str,
        version: i64,
    ) -> StoreResult<Option<PostSchema>> {
        let mut conn = self.pool().acquire().await?;
        schema_on(&mut conn, company, name, version).await
    }

    /// Add one, of which `id` and `created_at` are made here, unless the
    /// company or who adds it has `most` already.
    pub async fn add_post_schema(
        &self,
        company: Uuid,
        new: PostSchema,
        by: &SchemaAuthor,
        most: &SchemaLimits,
    ) -> StoreResult<SchemaAdded> {
        let mut tx = self.begin_tree_write(company).await?;
        if let Some(there) = schema_on(&mut tx, company, &new.name, new.version).await? {
            return Ok(SchemaAdded::There(there));
        }
        let schema = new.schema.to_string();
        let agent = by.agent.map(|id| id.to_string());
        for (room, is_theirs) in [(most.company, 0i64), (most.author, 1)] {
            let (count, size): (i64, i64) = sqlx::query_as(
                "SELECT COUNT(*), CAST(COALESCE(SUM(LENGTH(json_schema)), 0) AS BIGINT) \
                 FROM company_schemas WHERE company_id = ? AND (? = 0 \
                   OR (COALESCE(created_by_agent_id, '') = ? \
                     AND COALESCE(created_by_user_id, '') = ?))",
            )
            .bind(company.to_string())
            .bind(is_theirs)
            .bind(agent.clone().unwrap_or_default())
            .bind(by.user.clone().unwrap_or_default())
            .fetch_one(&mut *tx)
            .await?;
            let size =
                size.saturating_add(i64::try_from(schema.chars().count()).unwrap_or(i64::MAX));
            if count >= room.count || size > room.size {
                return Ok(SchemaAdded::TooMany);
            }
        }
        let new = PostSchema {
            id: new_id().to_string(),
            created_at: fmt_time(now()),
            ..new
        };
        sqlx::query(
            "INSERT INTO company_schemas (id, company_id, name, version, description, \
               json_schema, created_by_agent_id, created_by_user_id, created_by_profile, \
               created_at) VALUES (?, ?, ?, CAST(? AS INTEGER), ?, ?, ?, ?, ?, ?)",
        )
        .bind(new.id.clone())
        .bind(company.to_string())
        .bind(new.name.clone())
        .bind(new.version)
        .bind(new.description.clone())
        .bind(schema)
        .bind(agent)
        .bind(by.user.clone())
        .bind(by.profile.clone())
        .bind(new.created_at.clone())
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(SchemaAdded::New(new))
    }
}
