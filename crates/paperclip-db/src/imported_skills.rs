//! Skills that an import brings into a company (P84).

use serde_json::{Value, json};
use sqlx::AnyConnection;
use uuid::Uuid;

use super::{StoreError, StoreResult, constraint_conflict, new_id};

/// Write each one with its first version. They have ids and keys already, and
/// their files are JSON.
pub(crate) async fn put_skills_on(
    conn: &mut AnyConnection,
    company: Uuid,
    skills: &[Value],
    stamp: &str,
) -> StoreResult<()> {
    for skill in skills {
        let said = |key: &str| skill[key].as_str().map(str::to_owned);
        let needs = |key: &str| {
            let missing = || StoreError::InvalidData(key.to_owned(), "required text".to_owned());
            said(key).ok_or_else(missing)
        };
        let (id, key, version) = (needs("id")?, needs("key")?, new_id().to_string());
        let taken = format!("the company has a skill {key} meanwhile; try again");
        sqlx::query(
            "INSERT INTO company_skills (id, company_id, key, slug, name, description, markdown, \
             categories_json, sharing_scope, source_type, source_locator, source_metadata_json, \
             created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, 'company', ?, ?, ?, ?, ?)",
        )
        .bind(id.clone())
        .bind(company.to_string())
        .bind(key)
        .bind(needs("slug")?)
        .bind(needs("name")?)
        .bind(said("description"))
        .bind(needs("markdown")?)
        .bind(match &skill["categories"] {
            Value::Null => json!([]).to_string(),
            categories => categories.to_string(),
        })
        .bind(said("source_type"))
        .bind(said("source_locator"))
        .bind(skill["metadata"].to_string())
        .bind(stamp.to_owned())
        .bind(stamp.to_owned())
        .execute(&mut *conn)
        .await
        .map_err(|err| constraint_conflict(err, taken))?;
        sqlx::query(
            "INSERT INTO company_skill_versions (id, company_id, company_skill_id, \
             revision_number, label, file_inventory_json, created_at) \
             VALUES (?, ?, ?, 1, 'Initial version', ?, ?)",
        )
        .bind(version.clone())
        .bind(company.to_string())
        .bind(id.clone())
        .bind(needs("files")?)
        .bind(stamp.to_owned())
        .execute(&mut *conn)
        .await?;
        sqlx::query("UPDATE company_skills SET current_version_id = ? WHERE id = ?")
            .bind(version)
            .bind(id)
            .execute(&mut *conn)
            .await?;
    }
    Ok(())
}
