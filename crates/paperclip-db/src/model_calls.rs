//! What each paid call of the server itself has in common (W4-23, W4-25,
//! W4-32): the account is checked again in the transaction that writes the
//! call down, and its cost is booked once.

use paperclip_domain::{CostStatus, new_id, now};
use sqlx::AnyConnection;
use time::OffsetDateTime;
use uuid::Uuid;

use super::{AiConnectionRow, StoreResult, cost_exact_cents, fmt_time};

/// The end of a call that the server forgot, as it stopped meanwhile.
pub const INTERRUPTED: &str = "interrupted";

/// What the provider said about the cost.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Receipt {
    pub input_tokens: Option<i64>,
    pub output_tokens: Option<i64>,
    pub request_id: Option<String>,
    /// `None` when nobody knows.
    pub sub_cents: Option<i64>,
    /// The provider named the cost. Else it follows from a price list.
    pub is_reported: bool,
}

impl Receipt {
    pub fn status(&self) -> &'static str {
        match self.sub_cents {
            None => CostStatus::Unpriced.as_str(),
            Some(_) if self.is_reported => CostStatus::Reported.as_str(),
            Some(_) => CostStatus::Estimated.as_str(),
        }
    }

    /// In cents, exactly.
    pub fn cents(&self) -> Option<String> {
        self.sub_cents.map(cost_exact_cents)
    }
}

/// How a call ended.
#[derive(Debug)]
pub struct Settled<'a> {
    pub is_answered: bool,
    pub error: Option<&'a str>,
    /// The provider refused it before it did anything.
    pub is_free: bool,
    pub receipt: &'a Receipt,
}

impl Settled<'_> {
    pub(super) fn status(&self) -> &'static str {
        match (self.is_answered, self.receipt.sub_cents) {
            (true, _) => "succeeded",
            (false, None) => "unknown",
            (false, Some(_)) => "failed",
        }
    }

    /// Whether this end counts, after what is known already: only the first
    /// does, but the cost of a call that was given up is still taken.
    pub(super) fn counts_after(&self, status: &str, error: Option<&str>) -> bool {
        let is_late = error == Some(INTERRUPTED) && self.receipt.sub_cents.is_some();
        status == "running" || is_late
    }
}

/// Which row says what a company chose, and what was found when the
/// credential was opened.
#[derive(Debug)]
pub struct Opened<'a> {
    /// When the choice was saved.
    pub chosen_at: &'a str,
    pub account: &'a AiConnectionRow,
    /// The secret that was opened, and its version. `None` for a server that
    /// wants no credential, which its settings say.
    pub secret: Option<(Uuid, i64)>,
    pub person: &'a str,
    /// The person is the operator of this machine, who has no membership.
    pub is_operator: bool,
}

/// Whether a connection is given to all agents, or to this one. Always so
/// when no agent has a part in it.
pub(super) async fn is_given_on(
    conn: &mut AnyConnection,
    company: Uuid,
    connection: &str,
    agent: Option<Uuid>,
) -> StoreResult<bool> {
    let Some(agent) = agent else {
        return Ok(true);
    };
    let count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM tool_connection_installs \
         WHERE company_id = ? AND connection_id = ? \
           AND ((target_type = 'company' AND target_id = ?) \
             OR (target_type = 'agent' AND target_id = ?))",
    )
    .bind(company.to_string())
    .bind(connection.to_owned())
    .bind(company.to_string())
    .bind(agent.to_string())
    .fetch_one(&mut *conn)
    .await?;
    Ok(count > 0)
}

/// Whether all that is still so. `table` has the choice of each company.
pub(super) async fn is_same_on(
    conn: &mut AnyConnection,
    table: &'static str,
    company: Uuid,
    opened: &Opened<'_>,
) -> StoreResult<bool> {
    let account = opened.account;
    let (secret, version) = match opened.secret {
        Some((secret, version)) => (secret.to_string(), version),
        None => (String::new(), 0),
    };
    let sql = format!(
        "SELECT m.company_id FROM {table} m \
         JOIN tool_connections c ON c.id = m.connection_id AND c.company_id = m.company_id \
         JOIN connection_grants g ON g.id = m.grant_id AND g.company_id = m.company_id \
           AND g.connection_id = c.id \
         WHERE m.company_id = ? AND m.enabled = 1 AND m.updated_at = ? \
           AND m.connection_id = ? AND m.grant_id = ? \
           AND c.enabled = 1 AND c.status = 'active' AND c.health_status = 'ok' \
           AND c.config = ? AND g.kind = 'organization' AND g.status = 'active' \
           AND g.credential_secret_refs = ? \
           AND (? = '' OR EXISTS (SELECT 1 FROM company_secrets s \
             WHERE s.id = ? AND s.company_id = m.company_id AND s.status = 'active' \
               AND s.deleted_at IS NULL AND s.version = ?)) \
           AND (? = 1 OR EXISTS (SELECT 1 FROM company_memberships p \
             WHERE p.company_id = m.company_id AND p.principal_type = 'user' \
               AND p.principal_id = ? AND p.status = 'active')) \
           AND (NOT EXISTS (SELECT 1 FROM connection_grant_members a \
               WHERE a.company_id = m.company_id AND a.grant_id = g.id) \
             OR EXISTS (SELECT 1 FROM connection_grant_members a \
               WHERE a.company_id = m.company_id AND a.grant_id = g.id \
                 AND a.subject_id = ?))"
    );
    let same: Option<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
        .bind(company.to_string())
        .bind(opened.chosen_at.to_owned())
        .bind(account.connection_id.clone())
        .bind(account.grant_id.clone())
        .bind(account.config_json.clone())
        .bind(account.credential_refs_json.clone())
        .bind(secret.clone())
        .bind(secret)
        .bind(version)
        .bind(i64::from(opened.is_operator))
        .bind(opened.person.to_owned())
        .bind(opened.person.to_owned())
        .fetch_optional(&mut *conn)
        .await?;
    Ok(same.is_some())
}

/// A kind of call: how its cost is called, and which column of the
/// reservations names it.
#[derive(Debug, Clone, Copy)]
pub(super) struct Kind {
    pub usage: &'static str,
    /// Before the id, in the key that keeps a cost from being booked twice.
    pub key: &'static str,
    pub column: &'static str,
}

/// Say that the cost of a call is still open. No amount is set aside, as in TS
/// without a limit that asks for it.
pub(super) async fn reserve_on(
    conn: &mut AnyConnection,
    kind: Kind,
    company: Uuid,
    call: Uuid,
    at: &str,
) -> StoreResult<()> {
    let column = kind.column;
    let sql = format!(
        "INSERT INTO budget_reservations (id, company_id, {column}, amount_sub_cents, state, \
           provider_started_at, created_at) VALUES (?, ?, ?, 0, 'held', ?, ?)"
    );
    sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(new_id().to_string())
        .bind(company.to_string())
        .bind(call.to_string())
        .bind(at.to_owned())
        .bind(at.to_owned())
        .execute(&mut *conn)
        .await?;
    Ok(())
}

/// What a cost is booked for.
#[derive(Debug)]
pub(super) struct Booking<'a> {
    pub company: Uuid,
    pub call: Uuid,
    pub person: Option<&'a str>,
    /// Left out when it is gone.
    pub agent: Option<Uuid>,
    pub issue: Option<Uuid>,
    /// Who made the model, and who is paid.
    pub maker: &'a str,
    pub biller: &'a str,
    pub model: &'a str,
    pub started_at: OffsetDateTime,
}

/// Book what a call cost, or fill it in when it was not known yet. The
/// reservation stays open as long as nobody knows. Returns the cost event.
pub(super) async fn book_on(
    conn: &mut AnyConnection,
    kind: Kind,
    booking: &Booking<'_>,
    booked: Option<String>,
    end: &Settled<'_>,
) -> StoreResult<String> {
    let (company, call) = (booking.company.to_string(), booking.call.to_string());
    let (receipt, at) = (end.receipt, fmt_time(now()));
    let event = if let Some(event) = booked {
        sqlx::query(
            "UPDATE cost_events SET amount_sub_cents = ?, cost_status = ?, input_tokens = ?, \
               output_tokens = ?, provider_request_id = ? \
             WHERE id = ? AND company_id = ? AND cost_status = 'unpriced'",
        )
        .bind(receipt.sub_cents.unwrap_or(0))
        .bind(receipt.status())
        .bind(receipt.input_tokens.unwrap_or(0))
        .bind(receipt.output_tokens.unwrap_or(0))
        .bind(receipt.request_id.clone())
        .bind(event.clone())
        .bind(company.clone())
        .execute(&mut *conn)
        .await?;
        event
    } else {
        let event = new_id().to_string();
        sqlx::query(
            "INSERT INTO cost_events (id, company_id, usage_kind, agent_id, issue_id, project_id, \
               responsible_user_id, idempotency_key, provider, biller, billing_type, cost_status, \
               model, input_tokens, output_tokens, amount_sub_cents, provider_request_id, \
               occurred_at, created_at) \
             VALUES (?, ?, ?, (SELECT id FROM agents WHERE id = ? AND company_id = ?), \
               (SELECT id FROM issues WHERE id = ? AND company_id = ?), \
               (SELECT project_id FROM issues WHERE id = ? AND company_id = ?), \
               ?, ?, ?, ?, 'metered_api', ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(event.clone())
        .bind(company.clone())
        .bind(kind.usage)
        .bind(booking.agent.map(|id| id.to_string()))
        .bind(company.clone())
        .bind(booking.issue.map(|id| id.to_string()))
        .bind(company.clone())
        .bind(booking.issue.map(|id| id.to_string()))
        .bind(company.clone())
        .bind(booking.person.map(str::to_owned))
        .bind(format!("{}:{call}", kind.key))
        .bind(booking.maker.to_owned())
        .bind(booking.biller.to_owned())
        .bind(receipt.status())
        .bind(booking.model.to_owned())
        .bind(receipt.input_tokens.unwrap_or(0))
        .bind(receipt.output_tokens.unwrap_or(0))
        .bind(receipt.sub_cents.unwrap_or(0))
        .bind(receipt.request_id.clone())
        .bind(fmt_time(booking.started_at))
        .bind(at.clone())
        .execute(&mut *conn)
        .await?;
        event
    };
    if receipt.sub_cents.is_some() {
        let sql = format!(
            "UPDATE budget_reservations SET state = ?, settled_at = ? \
             WHERE company_id = ? AND {} = ? AND state = 'held'",
            kind.column
        );
        sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(if end.is_free { "released" } else { "settled" })
            .bind(at)
            .bind(company)
            .bind(call)
            .execute(&mut *conn)
            .await?;
    }
    Ok(event)
}

/// How long something took, in milliseconds.
pub(super) fn took(from: OffsetDateTime, to: OffsetDateTime) -> i64 {
    i64::try_from((to - from).whole_milliseconds().max(0)).unwrap_or(i64::MAX)
}
