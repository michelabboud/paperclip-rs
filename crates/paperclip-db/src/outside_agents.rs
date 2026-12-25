//! Agents that work from outside (P53): programs that nobody here starts, and
//! that take up their tasks by themselves with a key.

use serde_json::Value;
use sqlx::AnyConnection;
use uuid::Uuid;

use super::{StoreResult, json_text};

/// Whether these settings (`runtimeConfig`) let others start an agent, by an
/// assignment, a comment or by hand (TS `isHeartbeatWakeOnDemandEnabled`). Its
/// own clock is another matter.
pub fn is_started_by_others(settings: &Value) -> bool {
    let heartbeat = &settings["heartbeat"];
    let said = [
        "wakeOnDemand",
        "wakeOnAssignment",
        "wakeOnOnDemand",
        "wakeOnAutomation",
    ];
    let said = said.iter().map(|name| &heartbeat[name]);
    said.into_iter()
        .find(|value| !value.is_null())
        .and_then(Value::as_bool)
        .unwrap_or(true)
}

pub(super) async fn starts_on(
    conn: &mut AnyConnection,
    company: Uuid,
    agent: Uuid,
) -> StoreResult<bool> {
    let row = sqlx::query("SELECT runtime_config FROM agents WHERE id = ? AND company_id = ?")
        .bind(agent.to_string())
        .bind(company.to_string())
        .fetch_optional(conn)
        .await?;
    // That there is none is said elsewhere.
    Ok(row.is_none_or(|row| {
        is_started_by_others(&json_text(&row, "runtime_config").unwrap_or_default())
    }))
}
