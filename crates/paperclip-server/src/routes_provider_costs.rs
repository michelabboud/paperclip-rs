//! Book what a provider says that a company's projects cost (P72; TS
//! `routes/costs.ts`, `/accounting/provider-costs/import`). Plan:
//! `docs/plans/parity/p72-provider-costs.md`.

use axum::extract::{Path, State};
use axum::routing::post;
use axum::{Json, Router};
use paperclip_db::StoreError;
use paperclip_db::provider_costs::CostAccount;
use paperclip_domain::now;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::AppState;
use crate::auth::Actor;
use crate::error::ApiError;
use crate::routes_agent_instructions::parsed;
use crate::routes_privacy::note_change;
use crate::routes_secrets::{open_for, require_definition_admin};
use crate::services::agent_files::to_the_end;
use crate::services::provider_costs::{Asked, Wanted, daily, written};

pub fn routes() -> Router<AppState> {
    Router::new().route(
        "/api/companies/{cid}/accounting/provider-costs/import",
        post(import),
    )
}

/// Only whoever may look after the company: a key of it goes to a provider.
async fn may_import(state: &AppState, actor: &Actor, company: Uuid) -> Result<(), ApiError> {
    actor.require_board()?;
    actor.require_company(company)?;
    let is_limited = matches!(
        actor,
        Actor::Board {
            restricted_key: true,
            ..
        }
    );
    if is_limited {
        return Err(ApiError::forbidden(
            "Company admin access required to import provider billing.",
        ));
    }
    require_definition_admin(state, actor, company).await
}

/// The key that was meant for reading the bills of this account. A company has
/// others, and none of those is sent anywhere because somebody knows its id.
async fn key_for(
    state: &AppState,
    actor: &Actor,
    company: Uuid,
    wanted: &Wanted,
) -> Result<String, ApiError> {
    let secret = state.store.get_secret(wanted.secret).await?;
    let secret = secret.filter(|secret| {
        secret.company_id == company
            && secret.deleted_at.is_none()
            && secret.scope == "company"
            && secret.status == "active"
    });
    let secret =
        secret.ok_or_else(|| ApiError::forbidden("Select a company billing credential."))?;
    let purpose = secret.provider_metadata.as_ref();
    let purpose = purpose.map_or(&Value::Null, |purpose| &purpose["providerBilling"]);
    if purpose["provider"] != wanted.provider.name()
        || purpose["accountId"] != wanted.account.as_str()
    {
        return Err(ApiError::forbidden(
            "Select a company secret designated for this billing provider and account.",
        ));
    }
    open_for(state, actor, &secret, "provider-billing-import").await
}

async fn import(
    State(state): State<AppState>,
    actor: Actor,
    Path(company): Path<Uuid>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, ApiError> {
    may_import(&state, &actor, company).await?;
    let wanted = Wanted::read(parsed::<Asked>(body)?, now().date())?;
    let key = key_for(&state, &actor, company, &wanted).await?;
    let of = CostAccount {
        company,
        provider: wanted.provider.name(),
        account: &wanted.account,
    };
    let (from, to) = (written(wanted.from), written(wanted.to));
    let seen = state
        .store
        .provider_cost_revisions(of, (&from, &to))
        .await?;
    let days = daily(&state.cost_reports, &wanted, &key).await?;
    let read = days.len();
    let (account, provider) = (wanted.account.clone(), wanted.provider.name());
    to_the_end(async move {
        let of = CostAccount {
            company,
            provider,
            account: &account,
        };
        let made = state.store.apply_provider_costs(of, &days, &seen).await;
        let made = made.map_err(|err| match err {
            StoreError::InvalidData(what, why) if what == "report" => ApiError::validation(why),
            other => ApiError::from(other),
        })?;
        let details = json!({
            "provider": provider, "from": from, "to": to, "eventsCreated": made,
        });
        let action = "accounting.provider_costs_imported";
        let entity = ("company", company);
        note_change(&state, &actor, company, action, entity, &details).await;
        Ok(Json(json!({ "daysRead": read, "eventsCreated": made })))
    })
    .await
}

#[cfg(test)]
mod tests {
    use paperclip_db::provider_costs::{DailyCost, Revisions};
    use time::{Date, Duration};

    use super::*;
    use crate::routes_program_identity::tests::asks;
    use crate::routes_summary_slots::tests::World;
    use crate::services::provider_costs::tests::{Answers, openai_day};

    /// A company with an admin and a key for reading bills.
    struct Bills {
        w: World,
        ann: String,
        secret: Value,
        /// Yesterday, also when a day ends meanwhile.
        day: Date,
    }

    impl Bills {
        async fn new() -> Self {
            let w = World::new().await;
            let admin = "UPDATE company_memberships SET membership_role = 'admin'";
            w.run(admin, &[]).await;
            let ann = w.limited_key(None, None).await;
            let mut bills = Self {
                w,
                ann,
                secret: Value::Null,
                day: now().date() - Duration::days(1),
            };
            let what = json!({ "provider": "openai", "accountId": "org-1" });
            bills.secret = bills
                .keeps("bills", json!({ "providerBilling": what }))
                .await;
            bills
        }

        async fn keeps(&self, name: &str, purpose: Value) -> Value {
            let at = format!("/api/companies/{}/secrets", self.w.company);
            let made = json!({ "name": name, "value": "sk-admin", "providerMetadata": purpose });
            let made = asks(&self.w, Some(&self.ann), ("POST", &at), made).await;
            assert_eq!(made.0, 201, "{}", made.1);
            made.1["id"].clone()
        }

        /// Import yesterday, when it cost so many dollars.
        async fn imports(&mut self, dollars: f64, change: Value) -> (u16, Value) {
            let day_of = openai_day(self.day, &[(Some("proj_a"), dollars)]);
            self.w.state.cost_reports =
                Answers::of(vec![json!({ "data": [day_of], "has_more": false })]);
            let mut body = json!({
                "provider": "openai", "secretId": self.secret, "accountId": "org-1",
                "scopeIds": ["proj_a"], "from": written(self.day),
                "to": written(self.day + Duration::days(1)),
            });
            for (key, value) in change.as_object().unwrap() {
                body[key] = value.clone();
            }
            let at = format!(
                "/api/companies/{}/accounting/provider-costs/import",
                self.w.company
            );
            asks(&self.w, Some(&self.ann), ("POST", &at), body).await
        }

        async fn events(&self) -> Vec<(String, i64)> {
            let sql =
                "SELECT direction, amount_sub_cents FROM finance_events ORDER BY created_at, id";
            let rows = sqlx::query_as(sql).fetch_all(self.w.state.store.pool());
            rows.await.unwrap()
        }
    }

    #[tokio::test]
    async fn only_what_is_different_is_booked() {
        let mut b = Bills::new().await;
        let none = json!({});
        let first = b.imports(2.0, none.clone()).await;
        assert_eq!(first, (200, json!({ "daysRead": 1, "eventsCreated": 1 })));
        let again = b.imports(2.0, none.clone()).await;
        assert_eq!(again.1["eventsCreated"], 0, "{}", again.1);
        assert_eq!(b.imports(0.5, none.clone()).await.1["eventsCreated"], 1);
        assert_eq!(b.imports(0.75, none).await.1["eventsCreated"], 1);
        let of = |kind: &str, sum: i64| (kind.to_owned(), sum);
        assert_eq!(
            b.events().await,
            [
                of("debit", 2_000_000_000),
                of("credit", 1_500_000_000),
                of("debit", 250_000_000)
            ]
        );
    }

    #[tokio::test]
    async fn what_somebody_else_read_since_is_not_undone() {
        let mut b = Bills::new().await;
        assert_eq!(b.imports(2.0, json!({})).await.0, 200);
        let store = &b.w.state.store;
        let of = CostAccount {
            company: b.w.company,
            provider: "openai",
            account: "org-1",
        };
        let days = [DailyCost {
            day: written(b.day),
            scope: "proj_a".to_owned(),
            sub_cents: 1,
        }];
        let seen = Revisions::default();
        let late = store.apply_provider_costs(of, &days, &seen).await;
        assert!(matches!(late, Err(StoreError::InvalidData(..))));
        assert_eq!(b.events().await.len(), 1);
    }

    #[tokio::test]
    async fn only_a_key_that_is_for_it_is_sent() {
        let mut b = Bills::new().await;
        let other = b.keeps("other", Value::Null).await;
        let what = json!({ "provider": "anthropic", "accountId": "org-1" });
        let wrong = b.keeps("wrong", json!({ "providerBilling": what })).await;
        for bad in [
            json!({ "secretId": other }),
            json!({ "secretId": wrong }),
            json!({ "secretId": Uuid::new_v4() }),
            json!({ "accountId": "org-2" }),
        ] {
            let told = b.imports(1.0, bad.clone()).await;
            assert_eq!(told.0, 403, "{bad}: {}", told.1);
        }
        for spoil in [
            "UPDATE company_secrets SET status = 'disabled'",
            "UPDATE company_secrets SET status = 'active', scope = 'user'",
            "UPDATE company_secrets SET scope = 'company', deleted_at = updated_at",
        ] {
            b.w.run(spoil, &[]).await;
            assert_eq!(b.imports(1.0, json!({})).await.0, 403, "{spoil}");
        }
        assert!(b.events().await.is_empty());
    }

    #[tokio::test]
    async fn only_an_admin_imports() {
        let mut b = Bills::new().await;
        let operator = "UPDATE company_memberships SET membership_role = 'operator'";
        b.w.run(operator, &[]).await;
        assert_eq!(b.imports(1.0, json!({})).await.0, 403);
        let agent = Actor::Agent {
            agent_id: b.w.writer,
            company_id: b.w.company,
            responsible_user_id: "unknown".to_owned(),
            run_id: None,
            relayed_human_user_id: None,
        };
        let mut limited = b.w.ann.clone();
        if let Actor::Board { restricted_key, .. } = &mut limited {
            *restricted_key = true;
        }
        let admin = "UPDATE company_memberships SET membership_role = 'admin'";
        b.w.run(admin, &[]).await;
        for actor in [agent, limited] {
            let refused = may_import(&b.w.state, &actor, b.w.company).await;
            assert_eq!(refused.unwrap_err().status(), 403);
        }
        assert!(may_import(&b.w.state, &b.w.ann, b.w.company).await.is_ok());
    }

    #[tokio::test]
    async fn what_a_secret_is_for_is_kept_and_changed() {
        let b = Bills::new().await;
        let id = b.secret.as_str().unwrap();
        let at = format!("/api/companies/{}/secrets/{id}", b.w.company);
        let ann = Some(b.ann.as_str());
        let told = asks(&b.w, ann, ("GET", &at), json!({})).await.1;
        assert_eq!(
            told["providerMetadata"]["providerBilling"]["provider"],
            "openai"
        );
        let kept = asks(&b.w, ann, ("PATCH", &at), json!({ "name": "new" })).await;
        assert!(kept.1["providerMetadata"].is_object(), "{}", kept.1);
        let bad = json!({ "providerMetadata": "text" });
        assert_eq!(asks(&b.w, ann, ("PATCH", &at), bad).await.0, 422);
        let gone = json!({ "providerMetadata": null });
        let gone = asks(&b.w, ann, ("PATCH", &at), gone).await;
        assert_eq!(gone.1["providerMetadata"], Value::Null);
    }

    #[tokio::test]
    async fn nobody_books_by_hand_as_a_provider_does() {
        let b = Bills::new().await;
        let event = json!({
            "biller": "openai", "eventKind": "inference_charge", "amountCents": "1",
            "occurredAt": "2026-12-01T00:00:00.000Z", "idempotencyKey": "provider-report:x:1",
        });
        let made = b.w.state.store.record_finance_event(b.w.company, &event);
        assert!(matches!(made.await, Err(StoreError::InvalidData(..))));
    }
}
