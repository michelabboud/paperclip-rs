//! The versions of a person's dashboard, and putting one back (W4-22; TS
//! `routes/responsibility-dashboard.ts`). Plan:
//! `docs/plans/parity/w4-22-dashboard-versions.md`.

use std::collections::{HashMap, HashSet};

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::routing::{get, post};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::AppState;
use crate::auth::Actor;
use crate::error::ApiError;
use crate::routes_privacy::note_change;
use crate::routes_responsibility::{assert_enabled, dashboard_owner};
use crate::services::skill_access::{filter_visible_skills, skill_visibility};

type Answer = Result<Json<Value>, ApiError>;

pub fn routes() -> axum::Router<AppState> {
    axum::Router::new()
        .route(
            "/api/companies/{cid}/responsibility-dashboard/versions",
            get(versions),
        )
        .route(
            "/api/responsibility-dashboard-versions/{id}/restore",
            post(restore),
        )
}

const VERSION: &str = "responsibility_dashboard_version";

fn missing() -> ApiError {
    ApiError::not_found("Version not found")
}

/// The list. For its owner the dashboard is saved as it is first, so that the
/// list begins with what they see.
async fn versions(
    State(state): State<AppState>,
    actor: Actor,
    Path(company): Path<String>,
    Query(query): Query<HashMap<String, String>>,
) -> Answer {
    assert_enabled(&state).await?;
    let company = Uuid::parse_str(&company);
    let company = company.map_err(|_| ApiError::not_found("company not found"))?;
    actor.require_company(company)?;
    let asked = query.get("ownerUserId").map(String::as_str);
    let owner = dashboard_owner(&state, &actor, company, asked).await?;
    let store = &state.store;
    if let Actor::Board { user_id, .. } = &actor {
        let by = user_id.to_string();
        if let Some(saved) = store.save_dashboard(company, &owner, &by).await? {
            let details =
                json!({ "ownerUserId": owner, "cause": saved.cause, "summary": saved.summary });
            let action = "responsibility_dashboard.version_saved";
            let on = (VERSION, saved.id);
            note_change(&state, &actor, company, action, on, &details).await;
        }
    }
    let versions = store.dashboard_versions(company, &owner).await?;
    Ok(Json(json!({ "ownerUserId": owner, "versions": versions })))
}

/// Put the dashboard back to what it was. Only its owner does.
async fn restore(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
    body: Option<Json<Value>>,
) -> Answer {
    assert_enabled(&state).await?;
    let user = match &actor {
        Actor::Board { user_id, .. } => user_id.to_string(),
        Actor::Agent { .. } => return Err(ApiError::forbidden("board access required")),
        Actor::None => return Err(ApiError::unauthorized("authentication required")),
    };
    if body.is_some_and(|Json(body)| body != json!({})) {
        return Err(ApiError::validation("request body must be empty"));
    }
    let id = Uuid::parse_str(&id).map_err(|_| missing())?;
    let store = &state.store;
    let version = store.dashboard_version(id).await?.ok_or_else(missing)?;
    let company = version.company;
    if !actor.can_access_company(company) || version.owner != user {
        return Err(missing());
    }
    actor.require_company(company)?;
    let visibility = skill_visibility(store, Some(&actor), company).await?;
    let skills = store.list_company_skills(company, None).await?;
    let skills = filter_visible_skills(skills, &visibility);
    let skills: HashSet<String> = skills
        .iter()
        .filter_map(|skill| skill["id"].as_str().map(str::to_owned))
        .collect();
    let restored = store.restore_dashboard(&version, &user, &skills).await?;
    for event in &restored.events {
        let (action, on) = (event.action, event.on);
        note_change(&state, &actor, company, action, on, &event.details).await;
    }
    let now = &restored.version;
    if restored.is_changed {
        let details = json!({
            "ownerUserId": user, "restoredVersionId": id, "summary": now.summary,
        });
        let action = "responsibility_dashboard.restored";
        note_change(&state, &actor, company, action, (VERSION, now.id), &details).await;
    }
    Ok(Json(json!({ "version": now.shown })))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::routes_issues::board_user_id;
    use crate::routes_responsibility::{
        create_area, create_responsibility, delete_area, delete_responsibility,
        patch_responsibility,
    };
    use crate::routes_summary_slots::tests::{World, id_in, status_of};
    use axum::response::Response;
    use paperclip_db::responsibility_versions::MOST_VERSIONS;

    type Sent = Result<Response, ApiError>;

    /// The version that an answer names, and its body.
    async fn seen(sent: Sent) -> (Option<String>, Value) {
        let answer = sent.unwrap();
        let version = answer.headers().get("x-paperclip-dashboard-version");
        let version = version.map(|id| id.to_str().unwrap().to_owned());
        let bytes = axum::body::to_bytes(answer.into_body(), usize::MAX).await;
        (version, serde_json::from_slice(&bytes.unwrap()).unwrap())
    }

    impl World {
        async fn makes(&self, by: &Actor, body: Value) -> Sent {
            let (state, path) = (State(self.state.clone()), Path(self.company.to_string()));
            create_responsibility(state, by.clone(), path, Json(body)).await
        }

        async fn rewrites(&self, by: &Actor, duty: Uuid, body: Value) -> Sent {
            let (state, path) = (State(self.state.clone()), Path(duty.to_string()));
            patch_responsibility(state, by.clone(), path, Json(body)).await
        }

        async fn deletes(&self, by: &Actor, duty: Uuid, card: Option<&str>) -> Sent {
            let (state, path) = (State(self.state.clone()), Path(duty.to_string()));
            let card = card.map(|card| ("confirmationId".to_owned(), card.to_owned()));
            let query = Query(card.into_iter().collect());
            delete_responsibility(state, by.clone(), path, query).await
        }

        async fn all_versions(&self, by: &Actor) -> Answer {
            let (state, path) = (State(self.state.clone()), Path(self.company.to_string()));
            versions(state, by.clone(), path, Query(HashMap::new())).await
        }

        /// The cause and the summary of each version, the newest first.
        async fn story(&self) -> Vec<(String, String)> {
            let store = &self.state.store;
            let owner = board_user_id(&self.ann);
            let versions = store.dashboard_versions(self.company, &owner).await;
            let text = |one: &Value| one.as_str().unwrap().to_owned();
            let versions = versions.unwrap();
            let told = versions.iter();
            told.map(|one| (text(&one["cause"]), text(&one["summary"])))
                .collect()
        }

        async fn back_to(&self, by: &Actor, version: &str) -> Answer {
            let (state, path) = (State(self.state.clone()), Path(version.to_owned()));
            restore(state, by.clone(), path, None).await
        }

        /// The agent, in a run that Ann directed.
        async fn helping(&self) -> Actor {
            let task = self.task("Help", "todo", &self.ann, false).await;
            self.at_work(task, &self.ann).await
        }

        async fn logged(&self, action: &str) -> Vec<Value> {
            let store = &self.state.store;
            let pool = store.pool();
            let sql = "SELECT details FROM activity_log WHERE action = ? ORDER BY created_at, id";
            let rows: Vec<String> = sqlx::query_scalar(sql)
                .bind(action.to_owned())
                .fetch_all(pool)
                .await
                .unwrap();
            let rows = rows.iter();
            rows.map(|row| serde_json::from_str(row).unwrap()).collect()
        }

        /// A card on which the agent asks to delete what `key` names.
        async fn asks_to_delete(&self, key: &str, status: &str, by: &Actor) -> String {
            let task = self.task("Tidy up", "todo", &self.ann, false).await;
            let card = Uuid::now_v7().to_string();
            let payload = json!({ "target": { "type": "custom", "key": key } });
            self.run(
                "INSERT INTO issue_thread_interactions (id, company_id, issue_id, kind, status, \
                 created_by_agent_id, resolved_by_user_id, payload, resolved_at, created_at, \
                 updated_at) \
                 VALUES (?, ?, ?, 'request_confirmation', ?, ?, ?, ?, ?, '2026-01-01', \
                 '2026-01-01')",
                &[
                    &card,
                    &self.company.to_string(),
                    &task.to_string(),
                    status,
                    &self.writer.to_string(),
                    &board_user_id(by),
                    &payload.to_string(),
                    &paperclip_db::fmt_time(paperclip_domain::now()),
                ],
            )
            .await;
            card
        }
    }

    fn pairs(told: &[(&str, &str)]) -> Vec<(String, String)> {
        let told = told.iter();
        told.map(|(cause, line)| ((*cause).to_owned(), (*line).to_owned()))
            .collect()
    }

    #[tokio::test]
    async fn what_an_agent_changes_can_be_taken_back() {
        let w = World::new().await;
        w.duties_on().await;
        let duty = w.duty(&w.ann, "Mail", "active").await;
        let agent = w.helping().await;
        let new = json!({ "title": "Letters", "standard": "Every hour" });
        let (version, body) = seen(w.rewrites(&agent, duty, new).await).await;
        assert_eq!(body["title"], "Letters");
        assert_eq!(
            w.story().await,
            pairs(&[
                ("change_set", "Reworded 1 responsibility"),
                ("person", "0 areas, 1 responsibility"),
            ])
        );
        let logged = w.logged("responsibility.updated").await;
        assert_eq!(logged[0]["onBehalfOfUserId"], json!(board_user_id(&w.ann)));

        // The same again changes nothing, so there is no version to name.
        let same = json!({ "title": "Letters" });
        let (again, _) = seen(w.rewrites(&agent, duty, same).await).await;
        assert_eq!(again, None);

        // What she changes herself is saved when she looks.
        let hers = json!({ "title": "Post" });
        let (none, _) = seen(w.rewrites(&w.ann, duty, hers).await).await;
        assert_eq!((none, w.story().await.len()), (None, 2));
        let list = w.all_versions(&w.ann).await.unwrap();
        let versions = list["versions"].as_array().unwrap();
        assert_eq!(list["ownerUserId"], json!(board_user_id(&w.ann)));
        assert_eq!(
            (versions.len(), &versions[0]["cause"]),
            (3, &json!("person"))
        );
        assert_eq!(versions[1]["id"], json!(version));
        assert_eq!(versions[1]["actorAgentId"], json!(w.writer));
        assert_eq!(versions[1]["previousVersionId"], versions[2]["id"]);
        assert_eq!(versions[0].get("snapshot"), None);
        let _ = w.all_versions(&w.ann).await.unwrap();
        assert_eq!(w.story().await.len(), 3);
        assert_eq!(
            w.logged("responsibility_dashboard.version_saved")
                .await
                .len(),
            1
        );

        let first = versions[2]["id"].as_str().unwrap();
        let back = w.back_to(&w.ann, first).await.unwrap();
        assert_eq!(back["version"]["cause"], "restore");
        assert_eq!(back["version"]["restoredFromVersionId"], json!(first));
        let store = &w.state.store;
        let row = store.get_responsibility(duty).await.unwrap();
        assert_eq!(
            (&row["title"], &row["standard"]),
            (&json!("Mail"), &json!("Every day"))
        );
        let logged = w.logged("responsibility.updated").await;
        assert_eq!(logged.last().unwrap()["source"], "dashboard_restore");
        // Once more there is nothing to put back.
        let _ = w.back_to(&w.ann, first).await.unwrap();
        assert_eq!(w.story().await.len(), 4);
        assert_eq!(w.logged("responsibility_dashboard.restored").await.len(), 1);
    }

    #[tokio::test]
    async fn what_came_since_is_let_go_and_what_went_comes_back() {
        let w = World::new().await;
        w.duties_on().await;
        let store = &w.state.store;
        let (_, kept) = seen(
            w.makes(&w.ann, json!({ "title": "Mail", "areaTitle": "Office" }))
                .await,
        )
        .await;
        let (kept, office) = (id_in(&kept["id"]), id_in(&kept["areaId"]));
        let task = w.task("Answer", "todo", &w.ann, false).await;
        let items = json!({ "items": [{ "kind": "task", "id": task }] });
        let _ = w.put_under(&w.ann, kept, items.clone()).await.unwrap();

        let agent = w.helping().await;
        let new = json!({ "title": "Garden", "areaTitle": "Home" });
        let (_, garden) = seen(w.makes(&agent, new.clone()).await).await;
        assert_eq!(garden["status"], "active");
        assert_eq!(garden["proposedByAgentId"], json!(w.writer));
        assert_eq!(
            w.story().await[0],
            pairs(&[("change_set", "Added 1 area and 1 responsibility")])[0]
        );
        // Asked again, it does not make another.
        let (none, same) = seen(w.makes(&agent, new).await).await;
        assert_eq!((none, &same["id"]), (None, &garden["id"]));
        let filed = w
            .put_under(&agent, id_in(&garden["id"]), items.clone())
            .await;
        assert_eq!(filed.unwrap()["filed"][0]["created"], true);
        let list = w.all_versions(&w.ann).await.unwrap();
        let first = list["versions"].as_array().unwrap().last().unwrap();
        let first = first["id"].as_str().unwrap().to_owned();

        // Ann deletes hers for good, with its area.
        let _ = w.deletes(&w.ann, kept, None).await.unwrap();
        let (state, path) = (State(w.state.clone()), Path(office.to_string()));
        let query = Query(HashMap::new());
        let _ = delete_area(state, w.ann.clone(), path, query)
            .await
            .unwrap();
        let _ = w.back_to(&w.ann, &first).await.unwrap();
        let row = store.get_responsibility(kept).await.unwrap();
        assert_eq!(
            (&row["title"], &row["status"]),
            (&json!("Mail"), &json!("active"))
        );
        let links = store.list_responsibility_links(kept).await.unwrap();
        assert_eq!(links[0]["issueId"], json!(task));
        let owner = board_user_id(&w.ann);
        let areas = store
            .list_responsibility_areas(w.company, &owner, false)
            .await;
        let areas = areas.unwrap();
        assert_eq!((areas.len(), &areas[0]["title"]), (1, &json!("Office")));
        assert_eq!(row["areaId"], areas[0]["id"]);
        let gone = store.get_responsibility(id_in(&garden["id"])).await;
        assert_eq!(gone.unwrap()["status"], "let_go");

        // And the restore can be taken back.
        let list = w.all_versions(&w.ann).await.unwrap();
        let before = list["versions"][0]["previousVersionId"].as_str().unwrap();
        let _ = w.back_to(&w.ann, before).await.unwrap();
        let again = store
            .get_responsibility(id_in(&garden["id"]))
            .await
            .unwrap();
        assert_eq!(
            (&again["status"], &again["areaId"]),
            (&json!("active"), &garden["areaId"])
        );
        let row = store.get_responsibility(kept).await.unwrap();
        assert_eq!(row["status"], "let_go");
    }

    #[tokio::test]
    async fn a_name_that_moved_goes_back_to_its_area() {
        let w = World::new().await;
        w.duties_on().await;
        let store = &w.state.store;
        let mut made = Vec::new();
        for (title, area) in [("Mail", "Office"), ("Dust", "Home"), ("Roses", "Garden")] {
            let new = json!({ "title": title, "areaTitle": area });
            made.push(seen(w.makes(&w.ann, new).await).await.1);
        }
        let list = w.all_versions(&w.ann).await.unwrap();
        let first = list["versions"][0]["id"].as_str().unwrap().to_owned();
        // Office goes, and each of the others takes the name before its own.
        let office = &made[0]["areaId"];
        let (state, path) = (State(w.state.clone()), Path(id_in(office).to_string()));
        let query = Query(HashMap::new());
        let _ = delete_area(state, w.ann.clone(), path, query)
            .await
            .unwrap();
        for (row, sql) in made[1..].iter().zip([
            "UPDATE responsibility_areas SET title = 'Office' WHERE id = ?",
            "UPDATE responsibility_areas SET title = 'Home' WHERE id = ?",
        ]) {
            w.run(sql, &[&id_in(&row["areaId"]).to_string()]).await;
        }
        let _ = w.back_to(&w.ann, &first).await.unwrap();
        let areas = store
            .list_responsibility_areas(w.company, &board_user_id(&w.ann), false)
            .await
            .unwrap();
        for (row, title) in made.iter().zip(["Office", "Home", "Garden"]) {
            let row = store.get_responsibility(id_in(&row["id"])).await.unwrap();
            let area = areas.iter().find(|area| area["id"] == row["areaId"]);
            assert_eq!(area.unwrap()["title"], title);
        }
        assert_eq!(areas.len(), 3);
    }

    #[tokio::test]
    async fn only_its_owner_puts_a_dashboard_back() {
        let w = World::new().await;
        let off = w.all_versions(&w.ann).await;
        assert_eq!(status_of(off), 404);
        w.duties_on().await;
        let _ = w.duty(&w.ann, "Mail", "active").await;
        let list = w.all_versions(&w.ann).await.unwrap();
        let version = list["versions"][0]["id"].as_str().unwrap().to_owned();
        let agent = w.helping().await;
        // The agent sees them, and saves none by looking.
        let shown = w.all_versions(&agent).await.unwrap();
        assert_eq!(shown["versions"].as_array().unwrap().len(), 1);
        let his = w.all_versions(&w.ben).await.unwrap();
        assert_eq!(his["versions"][0]["summary"], "Empty");
        let mut stranger = w.ann.clone();
        if let Actor::Board { memberships, .. } = &mut stranger {
            memberships.clear();
        }
        for (by, status) in [
            (&w.ben, 404),
            (&stranger, 404),
            (&w.viewer(), 404),
            (&agent, 403),
            (&Actor::None, 401),
        ] {
            assert_eq!(status_of(w.back_to(by, &version).await), status);
        }
        for unknown in ["what", &Uuid::now_v7().to_string()] {
            assert_eq!(status_of(w.back_to(&w.ann, unknown).await), 404);
        }
        let (state, path) = (State(w.state.clone()), Path(version));
        let more = Some(Json(json!({ "all": true })));
        let wrong = restore(state, w.ann.clone(), path, more).await;
        assert_eq!(status_of(wrong), 422);
        assert_eq!(status_of(w.all_versions(&w.viewer()).await), 403);
    }

    #[tokio::test]
    async fn an_agent_changes_only_the_dashboard_of_who_directs_it() {
        let w = World::new().await;
        w.duties_on().await;
        let duty = w.duty(&w.ann, "Mail", "active").await;
        let task = w.task("Bens", "todo", &w.ben, false).await;
        let (for_ben, for_her) = (w.at_work(task, &w.ben).await, w.at_work(task, &w.ann).await);
        let new = || json!({ "title": "Mine" });
        for (agent, status) in [(&for_ben, 404), (&for_her, 403)] {
            assert_eq!(status_of(w.rewrites(agent, duty, new()).await), status);
            assert_eq!(status_of(w.deletes(agent, duty, None).await), status);
        }
        assert_eq!(status_of(w.makes(&for_her, new()).await), 403);
        let named = json!({ "title": "Mine", "ownerUserId": board_user_id(&w.ann) });
        assert_eq!(status_of(w.makes(&for_ben, named).await), 404);
        let agent = w.helping().await;
        w.distrust().await;
        assert_eq!(status_of(w.rewrites(&agent, duty, new()).await), 403);
        assert!(w.story().await.is_empty());
    }

    #[tokio::test]
    async fn an_agent_deletes_only_what_its_person_confirmed() {
        let w = World::new().await;
        w.duties_on().await;
        let duty = w.duty(&w.ann, "Mail", "active").await;
        let other = w.duty(&w.ann, "Post", "active").await;
        let agent = w.helping().await;
        let key = |duty: Uuid| format!("responsibility-delete:{duty}");
        assert_eq!(status_of(w.deletes(&agent, duty, None).await), 403);
        for card in [
            w.asks_to_delete(&key(duty), "pending", &w.ann).await,
            w.asks_to_delete(&key(duty), "accepted", &w.ben).await,
            w.asks_to_delete(&key(other), "accepted", &w.ann).await,
            Uuid::now_v7().to_string(),
            "yes".to_owned(),
        ] {
            assert_eq!(status_of(w.deletes(&agent, duty, Some(&card)).await), 403);
        }
        let card = w.asks_to_delete(&key(duty), "accepted", &w.ann).await;
        let (version, _) = seen(w.deletes(&agent, duty, Some(&card)).await).await;
        assert!(version.is_some());
        let logged = w.logged("responsibility.deleted").await;
        assert_eq!(logged[0]["confirmationInteractionId"], json!(card));
        assert_eq!(w.story().await[0].1, "Let go of 1 responsibility");
        // It is put back, and the card from before does not delete it again.
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        let list = w.all_versions(&w.ann).await.unwrap();
        let before = list["versions"][0]["previousVersionId"].as_str().unwrap();
        let _ = w.back_to(&w.ann, before).await.unwrap();
        assert_eq!(status_of(w.deletes(&agent, duty, Some(&card)).await), 403);
        // An area is another thing to confirm.
        let (state, path) = (State(w.state.clone()), Path(w.company.to_string()));
        let made = create_area(state, agent.clone(), path, Json(json!({ "title": "Home" })));
        let (_, area) = seen(made.await).await;
        let area = area["id"].as_str().unwrap().to_owned();
        let card = w
            .asks_to_delete(
                &format!("responsibility-area-delete:{area}"),
                "accepted",
                &w.ann,
            )
            .await;
        for (query, status) in [
            (HashMap::new(), 403),
            (HashMap::from([("confirmationId".to_owned(), card)]), 200),
        ] {
            let (state, path) = (State(w.state.clone()), Path(area.clone()));
            let gone = delete_area(state, agent.clone(), path, Query(query)).await;
            assert_eq!(status_of(gone), status);
        }
    }

    #[tokio::test]
    async fn the_oldest_versions_go_and_a_kept_one_still_works() {
        let w = World::new().await;
        w.duties_on().await;
        let duty = w.duty(&w.ann, "Mail", "active").await;
        let agent = w.helping().await;
        for number in 0..35 {
            let new = json!({ "title": format!("Mail {number}") });
            let _ = w.rewrites(&agent, duty, new).await.unwrap();
        }
        let hers = json!({ "title": "Post" });
        let _ = w.rewrites(&w.ann, duty, hers).await.unwrap();
        let store = &w.state.store;
        let owner = board_user_id(&w.ann);
        let versions = store.dashboard_versions(w.company, &owner).await.unwrap();
        let most = usize::try_from(MOST_VERSIONS).unwrap();
        assert_eq!(versions.len(), most);
        assert_eq!(versions[most - 1]["previousVersionId"], Value::Null);
        // Saving what she did last pushes this one out while it is put back.
        let oldest = versions[most - 1]["id"].as_str().unwrap();
        let back = w.back_to(&w.ann, oldest).await.unwrap();
        assert_eq!(back["version"]["restoredFromVersionId"], Value::Null);
        let row = store.get_responsibility(duty).await.unwrap();
        assert_eq!(row["title"], "Mail 5");
        assert_eq!(w.story().await.len(), most);
    }
}
