//! Read from OpenAI or Anthropic what a company's projects or workspaces cost
//! (P72; TS `services/provider-billing-import.ts`).
//!
//! All pages are read before anything is booked. Whatever does not look as the
//! provider says it does ends the import.

use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use paperclip_db::provider_costs::{DailyCost, from_cents, from_dollars};
use reqwest::Url;
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use serde::Deserialize;
use serde_json::{Map, Value};
use time::format_description::well_known::Rfc3339;
use time::macros::format_description;
use time::{Date, OffsetDateTime};
use uuid::Uuid;

use crate::error::ApiError;

/// For all pages together.
const TIMEOUT: Duration = Duration::from_secs(30);
const MOST_BYTES: usize = 2_000_000;
const MOST_PAGES: usize = 100;
/// Also so many buckets are asked for at once.
const MOST_DAYS: i64 = 31;
const MOST_SCOPES: usize = 25;
const LONGEST_ID: usize = 150;
const LONGEST_CURSOR: usize = 4000;
const DAY: i64 = 86_400;
/// How the providers call the project that is none.
const DEFAULT_SCOPE: &str = "default";
const AGENT: &str = "paperclip-rs";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Provider {
    OpenAi,
    Anthropic,
}

impl Provider {
    pub fn name(self) -> &'static str {
        match self {
            Self::OpenAi => "openai",
            Self::Anthropic => "anthropic",
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Asked {
    provider: Provider,
    secret_id: Uuid,
    account_id: String,
    scope_ids: Vec<String>,
    from: String,
    to: String,
}

/// What is to be read. The last day is not part of it.
#[derive(Debug)]
pub struct Wanted {
    pub provider: Provider,
    pub secret: Uuid,
    pub account: String,
    pub scopes: BTreeSet<String>,
    pub from: Date,
    pub to: Date,
}

fn day_of(said: &str) -> Option<Date> {
    Date::parse(said, format_description!("[year]-[month]-[day]")).ok()
}

/// A day as it is written.
pub fn written(day: Date) -> String {
    let (year, month, day) = day.to_calendar_date();
    format!("{year:04}-{:02}-{day:02}", u8::from(month))
}

fn begin(day: Date) -> i64 {
    day.midnight().assume_utc().unix_timestamp()
}

impl Wanted {
    pub fn read(asked: Asked, today: Date) -> Result<Self, ApiError> {
        let account = asked.account_id.trim().to_owned();
        let is_id = |byte: u8| byte.is_ascii_alphanumeric() || b"_-".contains(&byte);
        if account.is_empty() || account.len() > LONGEST_ID || !account.bytes().all(is_id) {
            return Err(ApiError::validation("accountId is not one of a provider"));
        }
        let count = asked.scope_ids.len();
        let scopes = asked.scope_ids.iter().map(|scope| scope.trim().to_owned());
        let scopes: BTreeSet<String> = scopes.collect();
        let is_scope = |scope: &String| (1..=LONGEST_ID).contains(&scope.chars().count());
        if !(1..=MOST_SCOPES).contains(&count) || !scopes.iter().all(is_scope) {
            return Err(ApiError::validation(format!(
                "scopeIds must name 1 to {MOST_SCOPES} projects or workspaces"
            )));
        }
        if scopes.len() != count {
            return Err(ApiError::validation(
                "Project/workspace identifiers must be unique.",
            ));
        }
        let days = day_of(&asked.from).zip(day_of(&asked.to));
        let days = days.filter(|(from, to)| {
            (1..=MOST_DAYS).contains(&(*to - *from).whole_days()) && *to <= today
        });
        let Some((from, to)) = days else {
            return Err(ApiError::validation(format!(
                "Choose up to {MOST_DAYS} completed UTC days; the end date is exclusive."
            )));
        };
        Ok(Self {
            provider: asked.provider,
            secret: asked.secret_id,
            account,
            scopes,
            from,
            to,
        })
    }

    fn address(&self) -> Url {
        let (address, begins, ends, group) = match self.provider {
            Provider::OpenAi => (
                "https://api.openai.com/v1/organization/costs",
                "start_time",
                "end_time",
                "project_id",
            ),
            Provider::Anthropic => (
                "https://api.anthropic.com/v1/organizations/cost_report",
                "starting_at",
                "ending_at",
                "workspace_id",
            ),
        };
        let at = |day: Date| match self.provider {
            Provider::OpenAi => begin(day).to_string(),
            Provider::Anthropic => format!("{}T00:00:00Z", written(day)),
        };
        let mut address = Url::parse(address).expect("a fixed address");
        address
            .query_pairs_mut()
            .append_pair(begins, &at(self.from))
            .append_pair(ends, &at(self.to))
            .append_pair("bucket_width", "1d")
            .append_pair("limit", &MOST_DAYS.to_string())
            .append_pair("group_by[]", group);
        address
    }

    fn headers(&self, key: &str) -> Headers {
        let mut headers = vec![("user-agent", AGENT.to_owned())];
        match self.provider {
            Provider::OpenAi => {
                headers.push(("authorization", format!("Bearer {key}")));
                headers.push(("openai-organization", self.account.clone()));
            }
            Provider::Anthropic => {
                headers.push(("x-api-key", key.to_owned()));
                headers.push(("anthropic-version", "2023-06-01".to_owned()));
            }
        }
        headers
    }
}

type Headers = Vec<(&'static str, String)>;

/// Why nothing could be read. What the provider said is not told.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Failure {
    /// The key is not good for this.
    Refused,
    Unavailable,
    TooLarge,
}

pub type Report = Pin<Box<dyn Future<Output = Result<Value, Failure>> + Send>>;

/// Who asks a provider. Tests have one of their own.
pub trait CostReports: Send + Sync {
    fn read(&self, address: Url, headers: Headers) -> Report;
}

pub struct HttpCostReports;

async fn fetch(address: Url, headers: Headers) -> Result<Value, Failure> {
    let away = |_| Failure::Unavailable;
    let mut all = HeaderMap::new();
    for (name, value) in headers {
        let mut value = HeaderValue::from_str(&value).map_err(|_| Failure::Unavailable)?;
        value.set_sensitive(true);
        all.insert(HeaderName::from_static(name), value);
    }
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .timeout(TIMEOUT)
        .build()
        .map_err(away)?;
    let mut answer = client
        .get(address)
        .headers(all)
        .send()
        .await
        .map_err(away)?;
    match answer.status().as_u16() {
        200..=299 => {}
        401 | 403 | 404 => return Err(Failure::Refused),
        _ => return Err(Failure::Unavailable),
    }
    let mut body = Vec::new();
    while let Some(part) = answer.chunk().await.map_err(away)? {
        if body.len() + part.len() > MOST_BYTES {
            return Err(Failure::TooLarge);
        }
        body.extend_from_slice(&part);
    }
    serde_json::from_slice(&body).map_err(|_| Failure::Unavailable)
}

impl CostReports for HttpCostReports {
    fn read(&self, address: Url, headers: Headers) -> Report {
        Box::pin(fetch(address, headers))
    }
}

#[derive(Debug, Deserialize)]
struct Page {
    data: Vec<Bucket>,
    has_more: bool,
    #[serde(default)]
    next_page: Option<String>,
}

#[derive(Debug, Deserialize)]
struct Bucket {
    start_time: Option<i64>,
    end_time: Option<i64>,
    starting_at: Option<String>,
    ending_at: Option<String>,
    results: Vec<Map<String, Value>>,
}

fn refused(what: &str) -> ApiError {
    ApiError::validation(what)
}

/// The costs that were read so far. A project that a day does not name cost
/// nothing on it.
struct Days<'a> {
    wanted: &'a Wanted,
    costs: BTreeMap<(Date, String), i64>,
    told: BTreeSet<(Date, String)>,
    seen: BTreeSet<Date>,
}

impl<'a> Days<'a> {
    fn new(wanted: &'a Wanted) -> Self {
        let mut costs = BTreeMap::new();
        let mut day = Some(wanted.from);
        while let Some(at) = day.filter(|at| *at < wanted.to) {
            let scopes = wanted.scopes.iter();
            costs.extend(scopes.map(|scope| ((at, scope.clone()), 0)));
            day = at.next_day();
        }
        Self {
            wanted,
            costs,
            told: BTreeSet::new(),
            seen: BTreeSet::new(),
        }
    }

    fn day(&self, bucket: &Bucket) -> Option<Date> {
        let at = |said: &Option<String>| {
            let at = OffsetDateTime::parse(said.as_deref()?, &Rfc3339).ok()?;
            Some(at.unix_timestamp())
        };
        let (from, to) = match self.wanted.provider {
            Provider::OpenAi => (bucket.start_time?, bucket.end_time?),
            Provider::Anthropic => (at(&bucket.starting_at)?, at(&bucket.ending_at)?),
        };
        let is_day = from.rem_euclid(DAY) == 0 && to.checked_sub(from) == Some(DAY);
        let day = OffsetDateTime::from_unix_timestamp(from).ok()?.date();
        let is_wanted = (self.wanted.from..self.wanted.to).contains(&day);
        (is_day && is_wanted).then_some(day)
    }

    fn take(&mut self, bucket: &Bucket) -> Result<(), ApiError> {
        let day = self.day(bucket);
        let day = day.ok_or_else(|| refused("Provider returned an unexpected billing period."))?;
        self.seen.insert(day);
        for result in &bucket.results {
            let amount = result.get("amount").unwrap_or(&Value::Null);
            let field = match self.wanted.provider {
                Provider::OpenAi => "project_id",
                Provider::Anthropic => "workspace_id",
            };
            let scope = match result.get(field) {
                Some(Value::String(scope)) => scope.as_str(),
                Some(Value::Null) => DEFAULT_SCOPE,
                _ => {
                    return Err(refused(
                        "Provider report is missing the requested project/workspace grouping.",
                    ));
                }
            };
            if !self.wanted.scopes.contains(scope) {
                continue;
            }
            let at = (day, scope.to_owned());
            if !self.told.insert(at.clone()) {
                return Err(refused("Provider returned overlapping billing buckets."));
            }
            let currency = match self.wanted.provider {
                Provider::OpenAi => &amount["currency"],
                Provider::Anthropic => result.get("currency").unwrap_or(&Value::Null),
            };
            if !currency
                .as_str()
                .is_some_and(|said| said.eq_ignore_ascii_case("usd"))
            {
                return Err(refused("Only USD provider cost reports are supported."));
            }
            let sum = match self.wanted.provider {
                Provider::OpenAi => from_dollars(&amount["value"]),
                Provider::Anthropic => from_cents(amount),
            };
            let sum = sum.ok_or_else(|| refused("Provider returned an invalid billing amount."))?;
            self.costs.insert(at, sum);
        }
        Ok(())
    }

    fn done(self) -> Result<Vec<DailyCost>, ApiError> {
        let days = (self.wanted.to - self.wanted.from).whole_days();
        if self.seen.len() as i64 != days {
            return Err(refused(
                "Provider report is incomplete; no financial events were changed.",
            ));
        }
        let costs = self.costs.into_iter();
        let costs = costs.map(|((day, scope), sub_cents)| DailyCost {
            day: written(day),
            scope,
            sub_cents,
        });
        Ok(costs.collect())
    }
}

/// What the provider says about all days that are wanted.
pub async fn daily(
    reports: &Arc<dyn CostReports>,
    wanted: &Wanted,
    key: &str,
) -> Result<Vec<DailyCost>, ApiError> {
    let all = tokio::time::timeout(TIMEOUT, pages(reports, wanted, key)).await;
    all.unwrap_or_else(|_| Err(told(Failure::Unavailable)))
}

fn told(failure: Failure) -> ApiError {
    refused(match failure {
        Failure::Unavailable => {
            "Provider billing is unavailable. Try again later, or choose fewer days."
        }
        Failure::Refused => {
            "Provider billing is unavailable. Check the admin credential and selected account."
        }
        Failure::TooLarge => "Provider billing response is too large; use a shorter period.",
    })
}

async fn pages(
    reports: &Arc<dyn CostReports>,
    wanted: &Wanted,
    key: &str,
) -> Result<Vec<DailyCost>, ApiError> {
    if wanted.provider == Provider::Anthropic {
        // OpenAI refuses a key of another organization by itself.
        let me = Url::parse("https://api.anthropic.com/v1/organizations/me");
        let me = me.expect("a fixed address");
        let me = reports.read(me, wanted.headers(key)).await.map_err(told)?;
        if me["id"] != wanted.account.as_str() {
            return Err(refused(
                "The admin credential belongs to a different provider organization.",
            ));
        }
    }
    let mut days = Days::new(wanted);
    let mut cursors = BTreeSet::new();
    let mut address = wanted.address();
    for _ in 0..MOST_PAGES {
        let page = reports.read(address, wanted.headers(key)).await;
        let page: Page = serde_json::from_value(page.map_err(told)?)
            .map_err(|_| refused("Provider returned a billing report that cannot be read."))?;
        for bucket in &page.data {
            days.take(bucket)?;
        }
        if !page.has_more {
            return days.done();
        }
        let next = page.next_page.filter(|next| {
            !next.is_empty() && next.len() <= LONGEST_CURSOR && cursors.insert(next.clone())
        });
        let next = next.ok_or_else(|| refused("Provider returned an invalid billing cursor."))?;
        address = wanted.address();
        address.query_pairs_mut().append_pair("page", &next);
    }
    Err(refused("Provider billing report exceeded the page limit."))
}

#[cfg(test)]
pub(crate) mod tests {
    use std::sync::Mutex;

    use serde_json::json;
    use time::macros::date;

    use super::*;

    /// A provider that has these answers, one after the other.
    #[derive(Default)]
    pub(crate) struct Answers {
        pub(crate) next: Mutex<Vec<Value>>,
        pub(crate) asked: Mutex<Vec<(Url, Headers)>>,
    }

    impl Answers {
        pub(crate) fn of(mut answers: Vec<Value>) -> Arc<Self> {
            answers.reverse();
            let (next, asked) = (Mutex::new(answers), Mutex::default());
            Arc::new(Self { next, asked })
        }
    }

    impl CostReports for Answers {
        fn read(&self, address: Url, headers: Headers) -> Report {
            self.asked.lock().unwrap().push((address, headers));
            let next = self.next.lock().unwrap().pop();
            Box::pin(async move { next.ok_or(Failure::Unavailable) })
        }
    }

    fn asked(change: Value) -> Asked {
        let mut asked = json!({
            "provider": "openai", "secretId": Uuid::nil(), "accountId": "org-1",
            "scopeIds": ["proj_a", "default"], "from": "2026-12-01", "to": "2026-12-03",
        });
        for (key, value) in change.as_object().unwrap() {
            asked[key] = value.clone();
        }
        serde_json::from_value(asked).unwrap()
    }

    fn wants(change: Value) -> Result<Wanted, ApiError> {
        Wanted::read(asked(change), date!(2026 - 12 - 25))
    }

    /// A day of OpenAI, with what each project cost in dollars.
    pub(crate) fn openai_day(day: Date, costs: &[(Option<&str>, f64)]) -> Value {
        let costs = costs.iter().map(|(project, sum)| {
            json!({ "project_id": project, "amount": { "value": sum, "currency": "usd" } })
        });
        json!({
            "start_time": begin(day), "end_time": begin(day) + DAY,
            "results": costs.collect::<Vec<_>>(),
        })
    }

    const FIRST: Date = date!(2026 - 12 - 01);
    const SECOND: Date = date!(2026 - 12 - 02);

    async fn reads(change: Value, answers: Vec<Value>) -> Result<Vec<DailyCost>, String> {
        let reports: Arc<dyn CostReports> = Answers::of(answers);
        let read = daily(&reports, &wants(change).unwrap(), "key").await;
        read.map_err(|err| err.to_string())
    }

    #[test]
    fn only_a_month_that_is_over_is_read() {
        assert!(wants(json!({})).is_ok());
        assert!(wants(json!({ "from": "2026-11-24", "to": "2026-12-25" })).is_ok());
        for bad in [
            json!({ "to": "2026-12-01" }),
            json!({ "to": "2026-12-26", "from": "2026-12-24" }),
            json!({ "from": "2026-11-23", "to": "2026-12-25" }),
            json!({ "from": "yesterday" }),
            json!({ "accountId": "org/../x" }),
            json!({ "accountId": " " }),
            json!({ "scopeIds": [] }),
            json!({ "scopeIds": ["a", " a "] }),
            json!({ "scopeIds": [" "] }),
        ] {
            assert_eq!(wants(bad.clone()).unwrap_err().status(), 422, "{bad}");
        }
    }

    #[tokio::test]
    async fn all_pages_are_read_and_added_up_by_day() {
        let first = json!({
            "data": [openai_day(FIRST, &[(Some("proj_a"), 0.06), (Some("other"), 9.0)])],
            "has_more": true, "next_page": "two",
        });
        let second = json!({
            "data": [openai_day(SECOND, &[(None, 1.5)])], "has_more": false, "next_page": null,
        });
        let answers = Answers::of(vec![first, second]);
        let reports: Arc<dyn CostReports> = answers.clone();
        let read = daily(&reports, &wants(json!({})).unwrap(), "key").await;
        let read: Vec<_> = read
            .unwrap()
            .into_iter()
            .map(|cost| (cost.day, cost.scope, cost.sub_cents))
            .collect();
        let cost = |day: &str, scope: &str, sum: i64| (day.to_owned(), scope.to_owned(), sum);
        assert_eq!(
            read,
            [
                cost("2026-12-01", "default", 0),
                cost("2026-12-01", "proj_a", 60_000_000),
                cost("2026-12-02", "default", 1_500_000_000),
                cost("2026-12-02", "proj_a", 0),
            ]
        );
        let asked = answers.asked.lock().unwrap();
        assert_eq!(asked.len(), 2);
        assert!(asked[1].0.as_str().ends_with("page=two"), "{}", asked[1].0);
        assert_eq!(asked[0].0.host_str(), Some("api.openai.com"));
    }

    #[tokio::test]
    async fn anthropic_tells_cents_and_whose_key_it_is() {
        let day = |amount: Value| {
            json!({ "has_more": false, "data": [{
                "starting_at": "2026-12-01T00:00:00Z", "ending_at": "2026-12-02T00:00:00Z",
                "results": [{ "workspace_id": null, "currency": "USD", "amount": amount }],
            }] })
        };
        let one = json!({ "provider": "anthropic", "to": "2026-12-02", "scopeIds": ["default"] });
        let me = json!({ "id": "org-1" });
        let read = reads(one.clone(), vec![me.clone(), day(json!("123.78912"))]).await;
        assert_eq!(read.unwrap()[0].sub_cents, 1_237_891_200);
        let other = json!({ "id": "org-2" });
        let read = reads(one.clone(), vec![other, day(json!("1"))]).await;
        assert!(
            read.unwrap_err()
                .contains("different provider organization")
        );
        let read = reads(one, vec![me, day(json!("-1"))]).await;
        assert!(read.unwrap_err().contains("invalid billing amount"));
    }

    #[tokio::test]
    async fn nothing_is_nothing_however_it_is_written() {
        let mut first = openai_day(FIRST, &[(None, 1.0)]);
        first["results"][0]["amount"]["value"] = json!("0E-6176");
        let page = json!({ "data": [first, openai_day(SECOND, &[])], "has_more": false });
        let read = reads(json!({}), vec![page]).await.unwrap();
        assert!(read.iter().all(|cost| cost.sub_cents == 0));
    }

    #[tokio::test]
    async fn each_provider_gets_its_key_as_it_wants_it() {
        for (provider, name, value) in [
            ("openai", "authorization", "Bearer key"),
            ("anthropic", "x-api-key", "key"),
        ] {
            let wanted = wants(json!({ "provider": provider })).unwrap();
            let headers = wanted.headers("key");
            assert!(headers.contains(&(name, value.to_owned())), "{provider}");
            let address = wanted.address();
            let query = address.query().unwrap();
            assert!(query.contains("bucket_width=1d"), "{query}");
            assert!(query.contains("group_by%5B%5D="), "{query}");
        }
    }

    #[tokio::test]
    async fn a_report_that_is_not_as_said_ends_the_import() {
        let page = |data: Vec<Value>| json!({ "data": data, "has_more": false });
        let day = |costs: &[(Option<&str>, f64)]| openai_day(FIRST, costs);
        let empty = openai_day(SECOND, &[]);
        let mut euro = day(&[(None, 1.0)]);
        euro["results"][0]["amount"]["currency"] = json!("eur");
        let mut mixed = day(&[(None, 1.0)]);
        mixed["results"][0]
            .as_object_mut()
            .unwrap()
            .remove("project_id");
        let mut short = day(&[]);
        short["end_time"] = json!(begin(FIRST) + 3600);
        let mut again = page(vec![day(&[])]);
        again["has_more"] = json!(true);
        again["next_page"] = json!("same");
        for (answers, why) in [
            (vec![page(vec![day(&[])])], "incomplete"),
            (vec![page(vec![euro, empty.clone()])], "Only USD"),
            (vec![page(vec![mixed, empty.clone()])], "grouping"),
            (vec![page(vec![short, empty.clone()])], "period"),
            (
                vec![page(vec![day(&[(None, 1.0), (None, 2.0)]), empty.clone()])],
                "overlapping",
            ),
            (vec![page(vec![day(&[(None, 1e12)]), empty])], "amount"),
            (vec![again.clone(), again], "cursor"),
            (vec![json!({ "error": "no" })], "cannot be read"),
            (vec![], "unavailable"),
        ] {
            let read = reads(json!({}), answers).await.unwrap_err();
            assert!(read.contains(why), "{why}: {read}");
        }
    }
}
