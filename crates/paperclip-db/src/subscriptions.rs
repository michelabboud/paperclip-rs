//! Plans that a company pays for by the month or year, what they cost, and
//! what was used of them (P73; TS `services/subscriptions.ts`,
//! `subscription-report.ts` and `shared/subscriptions.ts`).

use std::collections::{BTreeMap, BTreeSet, HashMap};

use serde_json::{Value, json};
use sqlx::AnyConnection;
use sqlx::any::AnyRow;
use time::{Duration, OffsetDateTime};
use uuid::Uuid;

use super::{
    Store, StoreError, StoreResult, cost_exact_cents, cost_range_bounds, fmt_time, int, new_id,
    now, opt_int, opt_text, text,
};

/// The entries of the feed that nobody asked for are told as from this.
const REPORTER: &str = "subscription_reporting";
const MISSING: &str = "Subscription not found";
const PRICES: &str = "https://claude.com/pricing";
const OPENAI_PRICES: &str = "https://learn.chatgpt.com/docs/pricing";
const XAI_PRICES: &str = "https://x.ai/pricing";
const CENT: i64 = 10_000_000;

/// List prices on the web before tax, by the month, as of 2026-10-08:
/// provider, plan as the provider calls it, name, cents, where it says so. They
/// are guesses and no invoices. "Pro" or "Max" alone has no single price.
const PLANS: [(&str, &str, &str, i64, &str); 8] = [
    ("openai", "free", "ChatGPT Free", 0, OPENAI_PRICES),
    ("openai", "go", "ChatGPT Go", 800, OPENAI_PRICES),
    ("openai", "plus", "ChatGPT Plus", 2000, OPENAI_PRICES),
    ("anthropic", "pro", "Claude Pro", 2000, PRICES),
    ("anthropic", "max_5x", "Claude Max 5x", 10_000, PRICES),
    ("anthropic", "max_20x", "Claude Max 20x", 20_000, PRICES),
    ("xai", "supergrok", "SuperGrok", 3000, XAI_PRICES),
    (
        "xai",
        "supergrok_plus",
        "SuperGrok Plus",
        10_000,
        XAI_PRICES,
    ),
];

/// A connection whose credential was read.
#[derive(Debug, Clone)]
pub struct PlanConnection {
    pub company: Uuid,
    pub connection: String,
    pub grant: String,
    pub provider: String,
    /// A digest of the credential.
    pub credential_key: String,
}

/// Whose subscription it is, as far as that is known.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanIdentity {
    pub account_key: String,
    /// Whether the provider said so.
    pub is_verified: bool,
    pub plan: Option<String>,
}

/// Who asks for the report or changes something.
#[derive(Debug, Clone)]
pub struct PlanReader {
    pub user: String,
    /// They look after the connections of the company.
    pub can_manage: bool,
    pub is_viewer: bool,
}

/// A price as somebody sets it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanPrice {
    pub plan: String,
    /// None is one that nobody knows.
    pub sub_cents: Option<i64>,
    pub currency: String,
    pub is_yearly: bool,
    pub status: String,
}

/// Why somebody could not change a subscription.
#[derive(Debug)]
pub enum PlanRefusal {
    Forbidden(&'static str),
    Store(StoreError),
}

impl From<StoreError> for PlanRefusal {
    fn from(err: StoreError) -> Self {
        Self::Store(err)
    }
}

impl From<sqlx::Error> for PlanRefusal {
    fn from(err: sqlx::Error) -> Self {
        Self::Store(err.into())
    }
}

#[derive(Debug, Clone)]
struct Plan {
    id: String,
    provider: String,
    account_key: String,
    is_verified: bool,
    name: String,
    owners: BTreeSet<String>,
    is_shared: bool,
    detected: Option<String>,
    observed_at: Option<String>,
    checked_at: Option<String>,
    refresh: Option<String>,
    merged_into: Option<String>,
    revision: i64,
}

impl Plan {
    fn read(row: &AnyRow) -> StoreResult<Self> {
        let owners = text(row, "owner_user_ids")?;
        let owners = serde_json::from_str(&owners)
            .map_err(|err| StoreError::InvalidData("owner_user_ids".to_owned(), err.to_string()))?;
        Ok(Self {
            id: text(row, "id")?,
            provider: text(row, "provider")?,
            account_key: text(row, "account_key")?,
            is_verified: int(row, "identity_verified")? != 0,
            name: text(row, "name")?,
            owners,
            is_shared: int(row, "shared")? != 0,
            detected: opt_text(row, "detected_plan")?,
            observed_at: opt_text(row, "observed_at")?,
            checked_at: opt_text(row, "last_checked_at")?,
            refresh: opt_text(row, "refresh_status")?,
            merged_into: opt_text(row, "merged_into_id")?,
            revision: int(row, "revision")?,
        })
    }

    fn can_edit(&self, who: &PlanReader) -> bool {
        !who.is_viewer && (self.owners.contains(&who.user) || (self.is_shared && who.can_manage))
    }
}

#[derive(Debug, Clone)]
struct Price {
    set: PlanPrice,
    source: String,
    source_url: Option<String>,
    revision: i64,
    since: String,
}

impl Price {
    fn read(row: &AnyRow) -> StoreResult<Self> {
        Ok(Self {
            set: PlanPrice {
                plan: text(row, "plan")?,
                sub_cents: opt_int(row, "amount_sub_cents")?,
                currency: text(row, "currency")?,
                is_yearly: text(row, "cadence")? == "year",
                status: text(row, "status")?,
            },
            source: text(row, "source")?,
            source_url: opt_text(row, "source_url")?,
            revision: int(row, "revision")?,
            since: text(row, "effective_at")?,
        })
    }

    /// What a plan costs that the provider named. Only when it also said whose
    /// it is: two credentials can belong to one seat that is paid once.
    fn found(plan: &Plan, named: Option<&str>) -> Self {
        let key = named.map(|named| named.trim().to_lowercase().replace(' ', "_"));
        let listed = key.filter(|_| plan.is_verified).and_then(|key| {
            let mut plans = PLANS.iter();
            plans.find(|(provider, id, ..)| *provider == plan.provider && *id == key)
        });
        let (name, sub_cents, source, source_url) = match listed {
            Some((_, _, name, cents, url)) => (
                (*name).to_owned(),
                Some(cents * CENT),
                "catalog",
                Some(*url),
            ),
            None => {
                let name = named.unwrap_or("Plan unknown").to_owned();
                (name, None, "unknown", None)
            }
        };
        Self {
            set: PlanPrice {
                plan: name,
                sub_cents,
                currency: "USD".to_owned(),
                is_yearly: false,
                status: "active".to_owned(),
            },
            source: source.to_owned(),
            source_url: source_url.map(str::to_owned),
            revision: 0,
            since: String::new(),
        }
    }

    fn monthly(&self) -> Option<i64> {
        let sum = self.set.sub_cents?;
        Some(if self.set.is_yearly {
            (sum + 6) / 12
        } else {
            sum
        })
    }

    fn told(&self) -> Value {
        json!({
            "revision": self.revision,
            "plan": self.set.plan,
            "amountCents": self.set.sub_cents.map(cost_exact_cents),
            "monthlyCents": self.monthly().map(cost_exact_cents),
            "currency": self.set.currency,
            "cadence": if self.set.is_yearly { "year" } else { "month" },
            "status": self.set.status,
            "source": self.source,
            "sourceUrl": self.source_url,
            "effectiveAt": self.since,
        })
    }
}

/// What was used, added up.
#[derive(Debug, Clone, Default)]
struct Used {
    input: i64,
    cached: i64,
    output: i64,
    sub_cents: i64,
    events: i64,
    estimated: i64,
    unpriced: i64,
}

impl Used {
    fn read(row: &AnyRow) -> StoreResult<Self> {
        Ok(Self {
            input: int(row, "input")?,
            cached: int(row, "cached")?,
            output: int(row, "output")?,
            sub_cents: int(row, "sub_cents")?,
            events: int(row, "events")?,
            estimated: int(row, "estimated")?,
            unpriced: int(row, "unpriced")?,
        })
    }

    fn add(&mut self, more: &Self) {
        self.input += more.input;
        self.cached += more.cached;
        self.output += more.output;
        self.sub_cents += more.sub_cents;
        self.events += more.events;
        self.estimated += more.estimated;
        self.unpriced += more.unpriced;
    }

    fn told(&self) -> Value {
        json!({
            "inputTokens": self.input,
            "cachedInputTokens": self.cached,
            "outputTokens": self.output,
            "costCents": cost_exact_cents(self.sub_cents),
            "eventCount": self.events,
            "estimatedEventCount": self.estimated,
            "unpricedEventCount": self.unpriced,
        })
    }
}

/// The one that a subscription was linked to in the end.
fn current<'a>(id: &'a str, links: &'a HashMap<String, Option<String>>) -> Option<&'a str> {
    let mut at = id;
    // No more steps than there are links: they can never go round.
    for _ in 0..=links.len() {
        match links.get(at)? {
            Some(next) => at = next,
            None => return Some(at),
        }
    }
    None
}

async fn plans_on(conn: &mut AnyConnection, company: Uuid) -> StoreResult<Vec<Plan>> {
    let rows = sqlx::query("SELECT * FROM ai_subscriptions WHERE company_id = ?")
        .bind(company.to_string())
        .fetch_all(conn)
        .await?;
    rows.iter().map(Plan::read).collect()
}

fn links(plans: &[Plan]) -> HashMap<String, Option<String>> {
    let links = plans.iter();
    links
        .map(|plan| (plan.id.clone(), plan.merged_into.clone()))
        .collect()
}

fn find<'a>(plans: &'a [Plan], id: &str) -> Option<&'a Plan> {
    let links = links(plans);
    let id = current(id, &links)?;
    plans.iter().find(|plan| plan.id == id)
}

async fn price_on(conn: &mut AnyConnection, plan: &Plan) -> StoreResult<Price> {
    let row = sqlx::query(
        "SELECT * FROM ai_subscription_prices WHERE subscription_id = ? AND revision = ?",
    )
    .bind(plan.id.clone())
    .bind(plan.revision)
    .fetch_one(conn)
    .await?;
    Price::read(&row)
}

/// Set a price from now on. It is the current one.
async fn set_price_on(
    conn: &mut AnyConnection,
    company: Uuid,
    plan: &mut Plan,
    revision: i64,
    price: &Price,
) -> StoreResult<()> {
    sqlx::query(
        "INSERT INTO ai_subscription_prices (id, company_id, subscription_id, revision, plan, \
           amount_sub_cents, currency, cadence, status, source, source_url, effective_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(new_id().to_string())
    .bind(company.to_string())
    .bind(plan.id.clone())
    .bind(revision)
    .bind(price.set.plan.clone())
    .bind(price.set.sub_cents)
    .bind(price.set.currency.clone())
    .bind(if price.set.is_yearly { "year" } else { "month" })
    .bind(price.set.status.clone())
    .bind(price.source.clone())
    .bind(price.source_url.clone())
    .bind(fmt_time(now()))
    .execute(&mut *conn)
    .await?;
    plan.revision = revision;
    save_on(conn, plan).await
}

/// Save what can change of a subscription.
async fn save_on(conn: &mut AnyConnection, plan: &Plan) -> StoreResult<()> {
    sqlx::query(
        "UPDATE ai_subscriptions SET account_key = ?, identity_verified = ?, owner_user_ids = ?, \
           shared = ?, detected_plan = ?, observed_at = ?, last_checked_at = ?, \
           refresh_status = ?, merged_into_id = ?, revision = ? \
         WHERE id = ?",
    )
    .bind(plan.account_key.clone())
    .bind(i64::from(plan.is_verified))
    .bind(json!(plan.owners).to_string())
    .bind(i64::from(plan.is_shared))
    .bind(plan.detected.clone())
    .bind(plan.observed_at.clone())
    .bind(plan.checked_at.clone())
    .bind(plan.refresh.clone())
    .bind(plan.merged_into.clone())
    .bind(plan.revision)
    .bind(plan.id.clone())
    .execute(conn)
    .await?;
    Ok(())
}

/// Make one subscription of two. What ran under the old one stays with it and
/// is counted for the other. `is_found` when nobody chose which price to keep.
async fn link_on(
    conn: &mut AnyConnection,
    company: Uuid,
    source: &mut Plan,
    target: &mut Plan,
    is_found: bool,
) -> StoreResult<()> {
    let refused = |why: &str| Err(StoreError::Conflict(why.to_owned()));
    if source.id == target.id {
        return refused("Choose a different subscription to link");
    }
    let is_old = source.merged_into.is_some() || target.merged_into.is_some();
    if source.provider != target.provider || is_old {
        return refused("Choose two current accounts from the same provider");
    }
    target.owners.extend(source.owners.iter().cloned());
    target.is_shared |= source.is_shared;
    save_on(conn, target).await?;
    if is_found {
        let (from, to) = (price_on(conn, source).await?, price_on(conn, target).await?);
        if from.source == "user" {
            let of = |price: &Price| PlanPrice {
                plan: String::new(),
                ..price.set.clone()
            };
            if to.source != "user" {
                let revision = target.revision + 1;
                set_price_on(conn, company, target, revision, &from).await?;
            } else if of(&from) != of(&to) {
                return refused(
                    "These accounts have different saved prices. Link them after choosing the \
                     price to keep.",
                );
            }
        }
    }
    // The revision has no price of its own: who saw the old one looks again.
    source.merged_into = Some(target.id.clone());
    source.revision += 1;
    save_on(conn, source).await?;
    for sql in [
        "UPDATE ai_subscriptions SET merged_into_id = ? WHERE merged_into_id = ? AND company_id = ?",
        "UPDATE ai_subscription_connections SET subscription_id = ? \
         WHERE subscription_id = ? AND company_id = ?",
    ] {
        sqlx::query(sql)
            .bind(target.id.clone())
            .bind(source.id.clone())
            .bind(company.to_string())
            .execute(&mut *conn)
            .await?;
    }
    Ok(())
}

/// The connection as it is now, and whose its grant is.
struct Grant {
    name: String,
    owner: Option<String>,
    is_shared: bool,
}

async fn grant_on(conn: &mut AnyConnection, of: &PlanConnection) -> StoreResult<Grant> {
    let row = sqlx::query(
        "SELECT c.name, c.config, g.kind, g.subject_user_id FROM connection_grants g \
         JOIN tool_connections c ON c.id = g.connection_id AND c.company_id = g.company_id \
         WHERE g.company_id = ? AND g.id = ? AND c.id = ? AND g.status = 'active' \
           AND c.connection_purpose = 'ai' AND c.enabled = 1 AND c.status = 'active'",
    )
    .bind(of.company.to_string())
    .bind(of.grant.clone())
    .bind(of.connection.clone())
    .fetch_optional(conn)
    .await?;
    let missing = || StoreError::NotFound("Subscription connection not found".to_owned());
    let row = row.ok_or_else(missing)?;
    let config: Value = serde_json::from_str(&text(&row, "config")?).unwrap_or_default();
    let ai = &config["ai"];
    if ai["method"] != "subscription" || ai["provider"] != of.provider.as_str() {
        return Err(missing());
    }
    Ok(Grant {
        name: text(&row, "name")?,
        owner: opt_text(&row, "subject_user_id")?,
        is_shared: text(&row, "kind")? == "organization",
    })
}

impl Store {
    async fn told_of_plan(
        &self,
        conn: &mut AnyConnection,
        (company, by): (Uuid, Option<&str>),
        (action, plan): (&str, &str),
        details: Value,
    ) -> StoreResult<()> {
        let (kind, by) = by.map_or(("system", REPORTER), |by| ("user", by));
        let entity = "ai_subscription";
        self.log_activity_on(
            conn, company, kind, by, action, entity, plan, None, None, &details,
        )
        .await
    }

    /// Know a subscription by the credential of a connection. `seen` is what
    /// the provider said of it. A credential that was exchanged since is not
    /// touched.
    pub async fn register_plan(
        &self,
        of: &PlanConnection,
        seen: Option<&PlanIdentity>,
    ) -> StoreResult<String> {
        let mut tx = self.begin_write().await?;
        let company = of.company;
        self.lock_invoice_company_on(&mut tx, company).await?;
        let grant = grant_on(&mut tx, of).await?;
        let plans = plans_on(&mut tx, company).await?;
        let bound = sqlx::query(
            "SELECT credential_key, subscription_id FROM ai_subscription_connections \
             WHERE company_id = ? AND grant_id = ?",
        )
        .bind(company.to_string())
        .bind(of.grant.clone())
        .fetch_optional(&mut *tx)
        .await?;
        let bound = match &bound {
            Some(row) => Some((text(row, "credential_key")?, text(row, "subscription_id")?)),
            None => None,
        };
        let is_same = bound
            .as_ref()
            .is_some_and(|(key, _)| *key == of.credential_key);
        let before = bound.as_ref().and_then(|(_, id)| find(&plans, id));
        if let Some(before) = before
            && is_same != seen.is_some()
        {
            // Known already; or an answer about a credential of the past.
            return Ok(before.id.clone());
        }
        let account_key = match seen {
            Some(seen) if seen.is_verified => seen.account_key.clone(),
            _ => format!("{}:{}", of.grant, of.credential_key),
        };
        let is_verified = seen.is_some_and(|seen| seen.is_verified);
        let named = seen.and_then(|seen| seen.plan.clone());
        let known = plans.iter();
        let mut known =
            known.filter(|plan| plan.provider == of.provider && plan.account_key == account_key);
        let known = known.next().and_then(|plan| find(&plans, &plan.id));
        let before = before.filter(|before| is_same && !before.is_verified);
        let mut plan = match (known, before) {
            (Some(known), _) => known.clone(),
            (None, Some(before)) => Plan {
                account_key,
                is_verified,
                ..before.clone()
            },
            (None, None) => {
                let mut plan = Plan {
                    id: new_id().to_string(),
                    provider: of.provider.clone(),
                    account_key,
                    is_verified,
                    name: grant.name.clone(),
                    owners: BTreeSet::new(),
                    is_shared: false,
                    detected: named.clone(),
                    observed_at: None,
                    checked_at: None,
                    refresh: None,
                    merged_into: None,
                    revision: 0,
                };
                sqlx::query(
                    "INSERT INTO ai_subscriptions (id, company_id, provider, account_key, name, \
                       created_at) VALUES (?, ?, ?, ?, ?, ?)",
                )
                .bind(plan.id.clone())
                .bind(company.to_string())
                .bind(plan.provider.clone())
                .bind(plan.account_key.clone())
                .bind(plan.name.clone())
                .bind(fmt_time(now()))
                .execute(&mut *tx)
                .await?;
                let price = Price::found(&plan, named.as_deref());
                set_price_on(&mut tx, company, &mut plan, 0, &price).await?;
                let what = ("subscription.discovered", plan.id.as_str());
                let details = json!({ "provider": plan.provider });
                self.told_of_plan(&mut tx, (company, None), what, details)
                    .await?;
                plan
            }
        };
        // Whoever connected it once stays one of its owners, in any order.
        let owned = (plan.owners.clone(), plan.is_shared);
        plan.owners.extend(grant.owner);
        plan.is_shared |= grant.is_shared;
        if owned != (plan.owners.clone(), plan.is_shared) {
            let what = ("subscription.ownership_updated", plan.id.as_str());
            let details = json!({ "shared": plan.is_shared, "ownerCount": plan.owners.len() });
            self.told_of_plan(&mut tx, (company, None), what, details)
                .await?;
        }
        if seen.is_some()
            && let Some(before) = before
            && before.id != plan.id
        {
            let mut before = before.clone();
            link_on(&mut tx, company, &mut before, &mut plan, true).await?;
            let what = ("subscription.linked", before.id.as_str());
            let details = json!({ "targetId": plan.id, "automatic": true });
            self.told_of_plan(&mut tx, (company, None), what, details)
                .await?;
        }
        if seen.is_some() {
            let at = fmt_time(now());
            plan.checked_at = Some(at.clone());
            plan.refresh = Some(if named.is_some() { "ok" } else { "unavailable" }.to_owned());
            if named.is_some() {
                plan.observed_at = Some(at);
                let was = price_on(&mut tx, &plan).await?;
                let next = Price::found(&plan, named.as_deref());
                let is_new = was.set != next.set || was.source != next.source;
                if was.source != "user" && is_new {
                    let revision = plan.revision + 1;
                    set_price_on(&mut tx, company, &mut plan, revision, &next).await?;
                }
                plan.detected = named;
            }
        }
        save_on(&mut tx, &plan).await?;
        sqlx::query(
            "INSERT INTO ai_subscription_connections (id, company_id, connection_id, grant_id, \
               credential_key, subscription_id) VALUES (?, ?, ?, ?, ?, ?) \
             ON CONFLICT (company_id, grant_id) DO UPDATE \
             SET credential_key = excluded.credential_key, subscription_id = excluded.subscription_id",
        )
        .bind(new_id().to_string())
        .bind(company.to_string())
        .bind(of.connection.clone())
        .bind(of.grant.clone())
        .bind(of.credential_key.clone())
        .bind(plan.id.clone())
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(plan.id)
    }

    /// Whether the provider may be asked about a subscription now. It counts as
    /// asked from then on.
    pub async fn claim_plan_check(
        &self,
        company: Uuid,
        plan: &str,
        again_after: Duration,
    ) -> StoreResult<bool> {
        let at: OffsetDateTime = now();
        let claimed = sqlx::query(
            "UPDATE ai_subscriptions SET last_checked_at = ? WHERE company_id = ? AND id = ? \
               AND (last_checked_at IS NULL OR last_checked_at < ?)",
        )
        .bind(fmt_time(at))
        .bind(company.to_string())
        .bind(plan.to_owned())
        .bind(fmt_time(at - again_after))
        .execute(self.pool())
        .await?;
        Ok(claimed.rows_affected() > 0)
    }

    /// The provider did not say anything of it.
    pub async fn plan_check_failed(&self, company: Uuid, plan: &str) -> StoreResult<()> {
        sqlx::query(
            "UPDATE ai_subscriptions SET refresh_status = 'unavailable' \
             WHERE company_id = ? AND id = ?",
        )
        .bind(company.to_string())
        .bind(plan.to_owned())
        .execute(self.pool())
        .await?;
        Ok(())
    }

    /// Set what a subscription costs, when it is still as `revision` says.
    pub async fn set_plan_price(
        &self,
        (company, plan): (Uuid, Uuid),
        (revision, set): (i64, PlanPrice),
        who: &PlanReader,
    ) -> Result<Value, PlanRefusal> {
        let mut tx = self.begin_write().await?;
        self.lock_invoice_company_on(&mut tx, company).await?;
        let plans = plans_on(&mut tx, company).await?;
        let id = plan.to_string();
        let plan = plans.into_iter().find(|plan| plan.id == id);
        let mut plan = plan.ok_or_else(|| StoreError::NotFound(MISSING.to_owned()))?;
        if !plan.can_edit(who) {
            return Err(PlanRefusal::Forbidden(
                "Only subscription owners or managers of shared accounts can edit prices",
            ));
        }
        if plan.merged_into.is_some() || plan.revision != revision {
            let told = "This subscription changed. Reload it before saving.";
            return Err(StoreError::Conflict(told.to_owned()).into());
        }
        let status = set.status.clone();
        let price = Price {
            set,
            source: "user".to_owned(),
            source_url: None,
            revision: 0,
            since: String::new(),
        };
        let revision = revision + 1;
        set_price_on(&mut tx, company, &mut plan, revision, &price).await?;
        let what = ("subscription.price_updated", id.as_str());
        let details = json!({ "revision": revision, "status": status });
        self.told_of_plan(&mut tx, (company, Some(&who.user)), what, details)
            .await?;
        tx.commit().await?;
        Ok(json!({ "id": id, "revision": revision }))
    }

    /// Say that two subscriptions are one, when both are still as their
    /// revisions say.
    pub async fn link_plans(
        &self,
        company: Uuid,
        (source, revision): (Uuid, i64),
        (target, target_revision): (Uuid, i64),
        who: &PlanReader,
    ) -> Result<Value, PlanRefusal> {
        let mut tx = self.begin_write().await?;
        self.lock_invoice_company_on(&mut tx, company).await?;
        let plans = plans_on(&mut tx, company).await?;
        let find = |id: Uuid| {
            let id = id.to_string();
            let found = plans.iter().find(|plan| plan.id == id);
            found
                .cloned()
                .ok_or_else(|| StoreError::NotFound(MISSING.to_owned()))
        };
        let (mut source, mut target) = (find(source)?, find(target)?);
        if !source.can_edit(who) || !target.can_edit(who) {
            return Err(PlanRefusal::Forbidden(
                "You must be able to edit both subscriptions",
            ));
        }
        if source.revision != revision || target.revision != target_revision {
            let told = "These subscriptions changed. Reload before linking them.";
            return Err(StoreError::Conflict(told.to_owned()).into());
        }
        link_on(&mut tx, company, &mut source, &mut target, false).await?;
        let what = ("subscription.linked", source.id.as_str());
        let details = json!({ "targetId": target.id });
        self.told_of_plan(&mut tx, (company, Some(&who.user)), what, details)
            .await?;
        tx.commit().await?;
        Ok(json!({ "id": target.id }))
    }

    /// What the plans of a company cost by the month, and what was used of
    /// them and beside them. The price of somebody's own plan is only for
    /// them; what ran on it is counted for all.
    pub async fn plan_report(
        &self,
        company: Uuid,
        who: &PlanReader,
        (from, to): (Option<&str>, Option<&str>),
        as_of: OffsetDateTime,
    ) -> StoreResult<Value> {
        let (from, to) = cost_range_bounds(from, to)?;
        let mut tx = self.begin_cost_report_tx().await?;
        let plans = plans_on(&mut tx, company).await?;
        let open = open_plans_on(&mut tx, company, &who.user).await?;
        let prices = sqlx::query(
            "SELECT p.* FROM ai_subscription_prices p JOIN ai_subscriptions s \
               ON s.id = p.subscription_id AND s.revision = p.revision \
             WHERE s.company_id = ? AND s.merged_into_id IS NULL",
        )
        .bind(company.to_string())
        .fetch_all(&mut *tx)
        .await?;
        let people = sqlx::query(
            "SELECT u.id, u.name FROM \"user\" u JOIN company_memberships m ON m.principal_id = u.id \
             WHERE m.company_id = ? AND m.principal_type = 'user'",
        )
        .bind(company.to_string())
        .fetch_all(&mut *tx)
        .await?;
        let groups = sqlx::query(
            "SELECT ce.subscription_id, ce.billing_type, ce.agent_id, a.name AS agent_name, \
               CAST(COALESCE(SUM(CASE WHEN ce.receipt_hash IS NULL AND ce.provider = 'openai' \
                 AND COALESCE(ce.model, '') NOT LIKE 'openai/_%' \
                 THEN CASE WHEN ce.input_tokens > ce.cached_input_tokens \
                   THEN ce.input_tokens - ce.cached_input_tokens ELSE 0 END \
                 ELSE ce.input_tokens END), 0) AS BIGINT) AS input, \
               CAST(COALESCE(SUM(ce.cached_input_tokens), 0) AS BIGINT) AS cached, \
               CAST(COALESCE(SUM(ce.output_tokens), 0) AS BIGINT) AS output, \
               CAST(COALESCE(SUM(ce.amount_sub_cents), 0) AS BIGINT) AS sub_cents, \
               COUNT(*) AS events, \
               CAST(SUM(CASE WHEN ce.cost_status = 'estimated' THEN 1 ELSE 0 END) AS BIGINT) \
                 AS estimated, \
               CAST(SUM(CASE WHEN ce.cost_status = 'unpriced' \
                 AND ce.billing_type <> 'subscription_included' THEN 1 ELSE 0 END) AS BIGINT) \
                 AS unpriced \
             FROM cost_events ce \
             LEFT JOIN agents a ON a.id = ce.agent_id AND a.company_id = ce.company_id \
             WHERE ce.company_id = ? \
               AND (CAST(? AS TEXT) IS NULL OR ce.occurred_at >= CAST(? AS TEXT)) \
               AND (CAST(? AS TEXT) IS NULL OR ce.occurred_at <= CAST(? AS TEXT)) \
             GROUP BY ce.subscription_id, ce.billing_type, ce.agent_id, a.name",
        )
        .bind(company.to_string())
        .bind(from.clone())
        .bind(from)
        .bind(to.clone())
        .bind(to)
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;
        let mut current_prices = HashMap::new();
        for row in &prices {
            current_prices.insert(text(row, "subscription_id")?, Price::read(row)?);
        }
        let mut names = HashMap::new();
        for row in &people {
            names.insert(text(row, "id")?, text(row, "name")?);
        }
        let mut shown = Shown::new(&plans);
        for plan in &plans {
            let is_shown = plan.merged_into.is_none()
                && (plan.owners.contains(&who.user)
                    || (who.can_manage && plan.is_shared)
                    || open.contains(&plan.id));
            if is_shown {
                let price = current_prices.remove(&plan.id).ok_or_else(|| {
                    let why = "price history is incomplete".to_owned();
                    StoreError::InvalidData("ai_subscriptions".to_owned(), why)
                })?;
                shown.show(plan, price, who, &names);
            }
        }
        for row in &groups {
            shown.count(row)?;
        }
        Ok(shown.told(as_of, !who.is_viewer))
    }
}

/// The plans behind connections that are shared with somebody.
async fn open_plans_on(
    conn: &mut AnyConnection,
    company: Uuid,
    user: &str,
) -> StoreResult<BTreeSet<String>> {
    let open: Vec<String> = sqlx::query_scalar(
        "SELECT b.subscription_id FROM ai_subscription_connections b \
         JOIN connection_grants g ON g.id = b.grant_id AND g.company_id = b.company_id \
         WHERE b.company_id = ? AND g.kind = 'organization' AND g.status = 'active' \
           AND (NOT EXISTS (SELECT 1 FROM connection_grant_members m \
                 WHERE m.company_id = b.company_id AND m.grant_id = g.id) \
             OR EXISTS (SELECT 1 FROM connection_grant_members m \
                 WHERE m.company_id = b.company_id AND m.grant_id = g.id AND m.subject_id = ?))",
    )
    .bind(company.to_string())
    .bind(user.to_owned())
    .fetch_all(conn)
    .await?;
    Ok(open.into_iter().collect())
}

/// An account in the report.
struct Account {
    told: Value,
    /// By whom, and then by name.
    place: (String, String),
    used: Used,
    agents: BTreeMap<String, String>,
}

/// The report as it grows.
struct Shown {
    links: HashMap<String, Option<String>>,
    accounts: HashMap<String, Account>,
    /// By currency: the sum by the month, and how many of them are guesses.
    totals: BTreeMap<String, (i64, i64)>,
    active: i64,
    without_price: i64,
    unverified: i64,
    by_use: Used,
    by_plan: Used,
    unknown: Used,
    unattributed: Used,
}

impl Shown {
    fn new(plans: &[Plan]) -> Self {
        Self {
            links: links(plans),
            accounts: HashMap::new(),
            totals: BTreeMap::new(),
            active: 0,
            without_price: 0,
            unverified: 0,
            by_use: Used::default(),
            by_plan: Used::default(),
            unknown: Used::default(),
            unattributed: Used::default(),
        }
    }

    fn show(
        &mut self,
        plan: &Plan,
        price: Price,
        who: &PlanReader,
        names: &HashMap<String, String>,
    ) {
        let mut owners = plan.owners.iter();
        let owner = match (plan.is_shared, owners.next(), owners.next()) {
            (false, Some(owner), None) => Some(owner),
            _ => None,
        };
        let owner_name = owner.and_then(|owner| names.get(owner));
        // How somebody else named theirs is not told.
        let is_theirs =
            !plan.owners.is_empty() && (plan.is_shared || !plan.owners.contains(&who.user));
        let name = if is_theirs {
            format!("{} subscription", plan.provider)
        } else {
            plan.name.clone()
        };
        let told = json!({
            "id": plan.id,
            "provider": plan.provider,
            "name": name,
            "ownerUserId": owner,
            "ownerName": owner_name,
            "shared": plan.is_shared,
            "identityVerified": plan.is_verified,
            "detectedPlan": plan.detected,
            "observedAt": plan.observed_at,
            "lastCheckedAt": plan.checked_at,
            "refreshStatus": plan.refresh,
            "canEdit": plan.can_edit(who),
            "price": price.told(),
        });
        let by = owner_name.map_or("Shared", String::as_str);
        let account = Account {
            told,
            place: (by.to_lowercase(), name.to_lowercase()),
            used: Used::default(),
            agents: BTreeMap::new(),
        };
        self.accounts.insert(plan.id.clone(), account);
        if price.set.status != "active" {
            return;
        }
        self.active += 1;
        self.unverified += i64::from(!plan.is_verified);
        let Some(monthly) = price.monthly() else {
            self.without_price += 1;
            return;
        };
        let total = self.totals.entry(price.set.currency.clone()).or_default();
        total.0 += monthly;
        total.1 += i64::from(price.source != "user");
    }

    fn count(&mut self, row: &AnyRow) -> StoreResult<()> {
        let used = Used::read(row)?;
        let how = text(row, "billing_type")?;
        let is_plan = ["subscription_included", "subscription_overage"].contains(&how.as_str());
        match how.as_str() {
            "metered_api" => self.by_use.add(&used),
            _ if is_plan => self.by_plan.add(&used),
            _ => self.unknown.add(&used),
        }
        if !is_plan {
            return Ok(());
        }
        let id = opt_text(row, "subscription_id")?;
        let Some(id) = id.as_deref().and_then(|id| current(id, &self.links)) else {
            self.unattributed.add(&used);
            return Ok(());
        };
        // Somebody's own one is known, but not shown.
        let Some(account) = self.accounts.get_mut(id) else {
            return Ok(());
        };
        account.used.add(&used);
        if let Some(agent) = opt_text(row, "agent_id")? {
            let name = opt_text(row, "agent_name")?.unwrap_or_else(|| "Agent".to_owned());
            account.agents.insert(agent, name);
        }
        Ok(())
    }

    fn told(self, as_of: OffsetDateTime, can_refresh: bool) -> Value {
        let mut accounts: Vec<Account> = self.accounts.into_values().collect();
        accounts.sort_by(|one, two| {
            let id = |account: &Account| account.told["id"].to_string();
            one.place
                .cmp(&two.place)
                .then_with(|| id(one).cmp(&id(two)))
        });
        let accounts = accounts.into_iter().map(|account| {
            let mut told = account.told;
            told["usage"] = account.used.told();
            let agents = account.agents.into_iter();
            let agents = agents.map(|(id, name)| json!({ "id": id, "name": name }));
            told["agents"] = agents.collect();
            told
        });
        let totals = self.totals.into_iter().map(|(currency, (sum, guesses))| {
            json!({
                "currency": currency, "amountCents": cost_exact_cents(sum),
                "estimatedCount": guesses,
            })
        });
        json!({
            "canRefresh": can_refresh,
            "asOf": fmt_time(as_of),
            "accounts": accounts.collect::<Vec<_>>(),
            "monthlyTotals": totals.collect::<Vec<_>>(),
            "activeCount": self.active,
            "unknownPriceCount": self.without_price,
            "unidentifiedAccountCount": self.unverified,
            "api": self.by_use.told(),
            "subscription": self.by_plan.told(),
            "unknown": self.unknown.told(),
            "unattributedSubscription": self.unattributed.told(),
        })
    }
}
