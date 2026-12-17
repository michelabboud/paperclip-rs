//! Run identity, step 1 (`docs/plans/2026-12-13-run-identity-plan.md`):
//! every feature that reads the person an agent run works for follows
//! upstream's rule and checks current membership, before any run is
//! given a person. Each test sets `heartbeat_runs.responsible_user_id`
//! directly and covers: the person removed from the company, a viewer,
//! a person of another company, an agent without its own right,
//! `unknown` (a run without a person, today's behaviour), and agent
//! API keys.
//!
//! In-memory SQLite and oneshot requests only; fake fixtures only.

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};

use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{Request, StatusCode};
use paperclip_db::{NewIssue, NewSecret, NewUserSecretDefinition, Store, UserSecretDeclarationRef};
use paperclip_domain::{AdapterType, AgentRole, IssuePriority};
use paperclip_server::AppState;
use paperclip_server::auth::{Actor, hash_agent_key, sha256_hex};
use paperclip_server::config::Config;
use paperclip_server::error::ApiError;
use paperclip_server::services::authorization::assert_skill_import_authorized;
use paperclip_server::services::run_token::mint_run_token;
use paperclip_server::services::skill_access::readable_project_ids;
use serde_json::{Value, json};
use time::Duration;
use tower::ServiceExt;
use uuid::Uuid;

const SIGNING_SECRET: &str = "run-identity-signing-secret-0123456789";
const MASTER_KEY: &str = "01234567890123456789012345678901";
const STAMP: &str = "2026-06-01T12:00:00.000Z";
const UNAVAILABLE: &str = "Responsible user is unavailable for this company";
const VIEWER_WRITE: &str = "Responsible user is not authorized for write access";

struct World {
    state: AppState,
    store: Store,
    company: Uuid,
    /// Active CEO: the join manager, and the approving agent.
    ceo: Uuid,
    /// A second agent of the company.
    worker: Uuid,
    owner: Uuid,
    member: Uuid,
    viewer: Uuid,
    /// Was an operator; the membership is archived.
    removed: Uuid,
    /// Owner of another company only.
    outsider: Uuid,
}

async fn agent(store: &Store, company: Uuid, name: &str, role: AgentRole) -> Uuid {
    store
        .create_agent(
            company,
            name,
            role,
            &AdapterType::new("process").expect("adapter type"),
            &json!({}),
            None,
            false,
        )
        .await
        .expect("agent")
        .id
}

async fn user(store: &Store, name: &str) -> Uuid {
    store
        .create_user(name, &format!("{}@example.test", name.to_lowercase()), None)
        .await
        .expect("user")
        .id
}

async fn world() -> World {
    let store = Store::connect_memory().await.expect("memory store");
    let company = store
        .create_company("Acme", "RID")
        .await
        .expect("company")
        .id;
    let other_company = store
        .create_company("Other", "OTH")
        .await
        .expect("other")
        .id;
    let ceo = agent(&store, company, "Chief", AgentRole::Ceo).await;
    let worker = agent(&store, company, "Worker", AgentRole::Engineer).await;
    for agent_id in [ceo, worker] {
        store
            .ensure_membership(company, "agent", &agent_id.to_string(), Some("member"))
            .await
            .expect("agent membership");
    }
    let owner = user(&store, "Owner").await;
    let member = user(&store, "Member").await;
    let viewer = user(&store, "Viewer").await;
    let removed = user(&store, "Removed").await;
    let outsider = user(&store, "Outsider").await;
    for (person, role) in [(owner, "owner"), (member, "operator"), (viewer, "viewer")] {
        store
            .ensure_membership(company, "user", &person.to_string(), Some(role))
            .await
            .expect("membership");
    }
    let removed_membership = store
        .ensure_membership(company, "user", &removed.to_string(), Some("operator"))
        .await
        .expect("removed membership");
    store
        .archive_member_tx(
            company,
            removed_membership["id"].as_str().unwrap().parse().unwrap(),
        )
        .await
        .expect("archive");
    store
        .ensure_membership(other_company, "user", &outsider.to_string(), Some("owner"))
        .await
        .expect("outsider membership");
    let vars: HashMap<&str, String> = HashMap::from([
        ("PAPERCLIP_SIGNING_SECRET", SIGNING_SECRET.to_owned()),
        ("PAPERCLIP_SECRETS_MASTER_KEY", MASTER_KEY.to_owned()),
        (
            "PAPERCLIP_HOME",
            std::env::temp_dir()
                .join(format!("paperclip-run-identity-{}", std::process::id()))
                .to_string_lossy()
                .into_owned(),
        ),
    ]);
    let config = Config::from_getter(|key| vars.get(key).cloned()).expect("config");
    World {
        state: AppState::new(store.clone(), config),
        store,
        company,
        ceo,
        worker,
        owner,
        member,
        viewer,
        removed,
        outsider,
    }
}

/// A running heartbeat run of `agent` whose row names `row_person`, and
/// its run token, whose claim names `claim_person` (the heartbeat mints
/// the row's person, or `unknown` when it has none).
async fn run_token(w: &World, agent: Uuid, row_person: Option<Uuid>, claim_person: &str) -> String {
    let run = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO heartbeat_runs (id, company_id, agent_id, status, responsible_user_id, \
         context_snapshot, created_at, updated_at) VALUES (?, ?, ?, 'running', ?, ?, ?, ?)",
    )
    .bind(run.to_string())
    .bind(w.company.to_string())
    .bind(agent.to_string())
    .bind(row_person.map(|id| id.to_string()))
    .bind(json!({"paperclipSecrets": {"manifest": []}}).to_string())
    .bind(STAMP)
    .bind(STAMP)
    .execute(w.store.pool())
    .await
    .expect("seed run");
    let token = mint_run_token(
        SIGNING_SECRET.as_bytes(),
        &w.state.config.instance_id,
        agent,
        w.company,
        run,
        claim_person,
    );
    w.store
        .set_run_token(
            run,
            &sha256_hex(&token),
            paperclip_domain::now() + Duration::hours(1),
        )
        .await
        .expect("set run token");
    token
}

/// The run token the heartbeat would mint for a run with this person.
async fn person_run(w: &World, agent: Uuid, person: Option<Uuid>) -> String {
    let claim = person.map_or_else(|| "unknown".to_owned(), |id| id.to_string());
    run_token(w, agent, person, &claim).await
}

async fn agent_key(w: &World, agent: Uuid, person: &str) -> String {
    let token = format!("pc_test_rid_{}", Uuid::new_v4().simple());
    w.store
        .insert_agent_key(agent, w.company, "test", &hash_agent_key(&token), person)
        .await
        .expect("agent key");
    token
}

async fn send(
    w: &World,
    method: &str,
    path: &str,
    bearer: Option<&str>,
    body: Value,
) -> (StatusCode, Value) {
    let mut req = Request::builder()
        .method(method)
        .uri(path)
        .header("host", "localhost")
        .header("content-type", "application/json");
    if let Some(bearer) = bearer {
        req = req.header("authorization", format!("Bearer {bearer}"));
    }
    let mut req = req
        .body(if body.is_null() {
            Body::empty()
        } else {
            Body::from(body.to_string())
        })
        .expect("request");
    req.extensions_mut().insert(ConnectInfo(SocketAddr::new(
        IpAddr::from([127, 0, 0, 1]),
        49152,
    )));
    let response = paperclip_server::app(w.state.clone())
        .oneshot(req)
        .await
        .expect("oneshot");
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("body");
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

// -- run token authentication ---------------------------------------------

#[tokio::test]
async fn run_token_checks_the_person_it_carries_even_from_the_claim() {
    let w = world().await;
    let path = format!("/api/agents/{}", w.worker);
    for (person, expected) in [
        (Some(w.owner), StatusCode::OK),
        (Some(w.viewer), StatusCode::OK),
        (Some(w.removed), StatusCode::FORBIDDEN),
        (Some(w.outsider), StatusCode::FORBIDDEN),
        (None, StatusCode::OK),
    ] {
        let token = person_run(&w, w.worker, person).await;
        let (status, body) = send(&w, "GET", &path, Some(&token), Value::Null).await;
        assert_eq!(status, expected, "{person:?}: {body}");
    }
    // A run row without a person falls back to the signed claim; the
    // person it names is checked like a row's.
    let token = run_token(&w, w.worker, None, &w.removed.to_string()).await;
    let (status, body) = send(&w, "GET", &path, Some(&token), Value::Null).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body["error"], UNAVAILABLE);
    // A viewer's run may read but never write.
    let token = person_run(&w, w.worker, Some(w.viewer)).await;
    let (status, body) = send(
        &w,
        "PATCH",
        &format!("/api/agents/{}", w.worker),
        Some(&token),
        json!({"title": "Renamed"}),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body["error"], VIEWER_WRITE);
}

// -- agent join approval and key claim -------------------------------------

async fn pending_agent_join(w: &World, requester: Option<Uuid>) -> Uuid {
    let invite = w
        .store
        .create_invite(
            Some(w.company),
            "company_join",
            &sha256_hex(&format!("rid-invite-{}", Uuid::new_v4())),
            "agent",
            Some(&json!({})),
            paperclip_domain::now() + Duration::hours(1),
            None,
        )
        .await
        .expect("invite");
    let requester = requester.map(|id| id.to_string());
    let join = w
        .store
        .create_join_request(
            invite["id"].as_str().unwrap().parse().unwrap(),
            w.company,
            "agent",
            "127.0.0.1",
            requester.as_deref(),
            None,
            Some("Incoming"),
            None,
            None,
            None,
        )
        .await
        .expect("join request");
    join["id"].as_str().unwrap().parse().unwrap()
}

async fn approve(w: &World, join: Uuid, bearer: &str) -> (StatusCode, Value) {
    send(
        w,
        "POST",
        &format!("/api/companies/{}/join-requests/{join}/approve", w.company),
        Some(bearer),
        json!({}),
    )
    .await
}

/// Claim the approved join's key and return the person stamped on it.
async fn claimed_key_person(w: &World, join: Uuid, approved: &Value) -> String {
    let (status, claimed) = send(
        w,
        "POST",
        &format!("/api/join-requests/{join}/claim-api-key"),
        None,
        json!({"claimSecret": approved["claimSecret"]}),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{claimed}");
    let (_, _, person) = w
        .store
        .agent_by_key_hash(&hash_agent_key(claimed["token"].as_str().unwrap()))
        .await
        .expect("key lookup")
        .expect("live key");
    person
}

#[tokio::test]
async fn agent_join_approval_never_sponsors_the_runs_person() {
    let w = world().await;
    w.store
        .set_principal_grants(
            w.company,
            "agent",
            &w.ceo.to_string(),
            &[("joins:approve".to_owned(), None)],
            None,
        )
        .await
        .expect("grant");

    // A run working for the owner approves a join the member asked for:
    // the key belongs to the member, as upstream's claim decides.
    let token = person_run(&w, w.ceo, Some(w.owner)).await;
    let join = pending_agent_join(&w, Some(w.member)).await;
    let (status, approved) = approve(&w, join, &token).await;
    assert_eq!(status, StatusCode::OK, "{approved}");
    assert_eq!(
        claimed_key_person(&w, join, &approved).await,
        w.member.to_string()
    );

    // Nobody asked: the run's person is not a fallback.
    let join = pending_agent_join(&w, None).await;
    let (status, refused) = approve(&w, join, &token).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{refused}");
    assert_eq!(
        refused["error"],
        "Agent join approval requires a responsible user"
    );
    let row = w.store.get_join_request(join).await.unwrap().unwrap();
    assert_eq!(row["status"], "pending_approval");

    // The same holds for an agent API key, which has a person today.
    let key = agent_key(&w, w.ceo, &w.owner.to_string()).await;
    let join = pending_agent_join(&w, Some(w.member)).await;
    let (status, approved) = approve(&w, join, &key).await;
    assert_eq!(status, StatusCode::OK, "{approved}");
    assert_eq!(
        claimed_key_person(&w, join, &approved).await,
        w.member.to_string()
    );

    // `unknown` (a run without a person) still approves for a requester.
    let token = person_run(&w, w.ceo, None).await;
    let join = pending_agent_join(&w, Some(w.member)).await;
    let (status, approved) = approve(&w, join, &token).await;
    assert_eq!(status, StatusCode::OK, "{approved}");
    assert_eq!(
        claimed_key_person(&w, join, &approved).await,
        w.member.to_string()
    );

    // A removed, viewer or foreign person stops the run's writes first.
    for (person, error) in [
        (w.removed, UNAVAILABLE),
        (w.outsider, UNAVAILABLE),
        (w.viewer, VIEWER_WRITE),
    ] {
        let token = person_run(&w, w.ceo, Some(person)).await;
        let join = pending_agent_join(&w, Some(w.member)).await;
        let (status, refused) = approve(&w, join, &token).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{refused}");
        assert_eq!(refused["error"], error);
    }

    // An agent without its own grant cannot approve, whoever its person is.
    let token = person_run(&w, w.worker, Some(w.owner)).await;
    let join = pending_agent_join(&w, Some(w.member)).await;
    let (status, refused) = approve(&w, join, &token).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{refused}");
    assert_eq!(refused["error"], "Permission denied");
}

// -- agent secret proposals (declaration fallback) -------------------------

async fn declared_user_secret(w: &World, owner: Uuid) -> Uuid {
    let definition = w
        .store
        .create_user_secret_definition(NewUserSecretDefinition {
            company_id: w.company,
            key: "acme_api_key".to_owned(),
            name: "Acme".to_owned(),
            description: None,
            status: None,
            provider: None,
            managed_mode: None,
            provider_config_id: None,
            provider_metadata: None,
            usage_guidance: None,
            created_by_agent_id: None,
            created_by_user_id: Some(owner.to_string()),
        })
        .await
        .expect("definition")
        .id;
    let secret = w
        .store
        .create_secret_wide(NewSecret {
            company_id: w.company,
            name: "acme_key".to_owned(),
            key: Some("acme_key".to_owned()),
            scope: "user".to_owned(),
            ciphertext: "fake-ciphertext".to_owned(),
            created_by_user_id: Some(owner.to_string()),
            provider: Some("local_encrypted".to_owned()),
            description: None,
            external_ref: None,
            provider_config_id: None,
            owner_user_id: Some(owner.to_string()),
            user_secret_definition_id: Some(definition.to_string()),
            owner_agent_id: None,
            owner_project_id: None,
            owner_plugin_id: None,
            value_sha256: sha256_hex("fake-value"),
            fingerprint_sha256: sha256_hex("fake-ciphertext"),
        })
        .await
        .expect("secret")
        .id;
    w.store
        .sync_user_secret_declarations_for_target(
            w.company,
            "agent",
            &w.worker.to_string(),
            &[UserSecretDeclarationRef {
                definition_id: definition,
                config_path: "env.SRC".to_owned(),
                env_key: "SRC".to_owned(),
                version_selector: None,
                required: None,
                allow_missing_override: None,
                label: None,
            }],
            true,
            None,
        )
        .await
        .expect("declaration");
    secret
}

#[tokio::test]
async fn secret_proposals_reach_only_an_active_persons_declared_secret() {
    let w = world().await;
    let secret = declared_user_secret(&w, w.member).await;
    let propose = |token: String| {
        let w = &w;
        async move {
            send(
                w,
                "POST",
                "/api/agents/me/secret-proposals",
                Some(&token),
                json!({
                    "kind": "binding",
                    "justification": "bind it",
                    "sourceConfigPath": "env.SRC",
                    "configPath": "env.DST",
                }),
            )
            .await
        }
    };

    let (status, created) = propose(person_run(&w, w.worker, Some(w.member)).await).await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    assert_eq!(created["secretId"], secret.to_string());

    // Another active person does not own the value: the same miss.
    let (status, body) = propose(person_run(&w, w.worker, Some(w.owner)).await).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(body["error"], "Source secret binding not found");
    // `unknown` owns nothing.
    let (status, body) = propose(person_run(&w, w.worker, None).await).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");

    for (person, error) in [
        (w.removed, UNAVAILABLE),
        (w.outsider, UNAVAILABLE),
        (w.viewer, VIEWER_WRITE),
    ] {
        let (status, body) = propose(person_run(&w, w.worker, Some(person)).await).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert_eq!(body["error"], error);
    }

    // An API key is never a run: proposals need a verified run.
    let key = agent_key(&w, w.worker, &w.member.to_string()).await;
    let (status, body) = propose(key).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
}

// -- recent comments of a conversation -------------------------------------

#[tokio::test]
async fn conversation_comments_need_a_participant_and_an_active_person() {
    let w = world().await;
    let issue = w
        .store
        .create_issue(
            w.company,
            NewIssue {
                project_id: None,
                goal_id: None,
                parent_id: None,
                title: "Direct conversation".to_owned(),
                description: None,
                priority: IssuePriority::Medium,
                assignee_agent_id: Some(w.ceo),
                assignee_user_id: None,
                blocked_by_issue_ids: vec![],
            },
        )
        .await
        .expect("issue");
    sqlx::query(
        "UPDATE issues SET conversation_agent_id = ?, conversation_user_id = ? WHERE id = ?",
    )
    .bind(w.ceo.to_string())
    .bind(w.viewer.to_string())
    .bind(issue.id.to_string())
    .execute(w.store.pool())
    .await
    .expect("make it a conversation");
    let path = format!("/api/issues/{}/recent-comments", issue.id);
    let read = |token: String| {
        let w = &w;
        let path = path.clone();
        async move { send(w, "GET", &path, Some(&token), Value::Null).await.0 }
    };

    // The conversation's agent reads it whatever its run's person.
    assert_eq!(
        read(person_run(&w, w.ceo, None).await).await,
        StatusCode::OK
    );
    // Another agent reads it only for the conversation's person, who
    // may be a viewer: reading is what a viewer may do.
    assert_eq!(
        read(person_run(&w, w.worker, Some(w.viewer)).await).await,
        StatusCode::OK
    );
    assert_eq!(
        read(person_run(&w, w.worker, Some(w.owner)).await).await,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        read(person_run(&w, w.worker, None).await).await,
        StatusCode::NOT_FOUND
    );
    // A person who left, or who belongs elsewhere, stops the run first.
    assert_eq!(
        read(person_run(&w, w.worker, Some(w.removed)).await).await,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        read(person_run(&w, w.worker, Some(w.outsider)).await).await,
        StatusCode::FORBIDDEN
    );
    // Agent API keys follow the same rule.
    assert_eq!(
        read(agent_key(&w, w.worker, &w.viewer.to_string()).await).await,
        StatusCode::OK
    );
    assert_eq!(
        read(agent_key(&w, w.worker, &w.owner.to_string()).await).await,
        StatusCode::NOT_FOUND
    );
    // Once the viewer leaves, neither the run nor the key reads it.
    let membership = w
        .store
        .ensure_membership(w.company, "user", &w.viewer.to_string(), Some("viewer"))
        .await
        .expect("viewer membership");
    let viewer_run = person_run(&w, w.worker, Some(w.viewer)).await;
    let viewer_key = agent_key(&w, w.worker, &w.viewer.to_string()).await;
    w.store
        .archive_member_tx(
            w.company,
            membership["id"].as_str().unwrap().parse().unwrap(),
        )
        .await
        .expect("archive viewer");
    assert_eq!(read(viewer_run).await, StatusCode::FORBIDDEN);
    assert_eq!(read(viewer_key).await, StatusCode::FORBIDDEN);
}

// -- skill mutation and project-scoped skill visibility --------------------

fn run_actor(w: &World, agent: Uuid, person: &str) -> Actor {
    Actor::Agent {
        agent_id: agent,
        company_id: w.company,
        responsible_user_id: person.to_owned(),
        run_id: Some(Uuid::new_v4()),
        relayed_human_user_id: None,
    }
}

async fn import_check(w: &World, actor: &Actor) -> Result<(), ApiError> {
    assert_skill_import_authorized(
        &w.store,
        actor,
        w.company,
        "skills.import",
        &json!({"sourceType": "git", "sourceLocator": "https://github.com/Owner/Repo"}),
    )
    .await
}

#[tokio::test]
async fn skill_mutation_needs_the_agents_right_and_an_active_non_viewer_person() {
    let w = world().await;
    w.store
        .set_principal_grants(
            w.company,
            "agent",
            &w.ceo.to_string(),
            &[("skills:create".to_owned(), None)],
            None,
        )
        .await
        .expect("agent skill grant");
    let unavailable =
        "The person this agent acts for is no longer an active member of this company.";

    // The agent's own grant with an active, non-viewer person suffices
    // (upstream's skill exception); the person need not hold the grant.
    // A viewer person fails that exception with `deny_no_grant`, which
    // upstream's `assertCanMutateCompanySkills` leaves to the company
    // skill policy, as it does for an agent with no grant at all.
    for person in [w.owner, w.member, w.viewer] {
        import_check(&w, &run_actor(&w, w.ceo, &person.to_string()))
            .await
            .unwrap_or_else(|err| panic!("{person}: {err:?}"));
    }
    for person in [
        w.removed.to_string(),
        w.outsider.to_string(),
        // Today's behaviour for a run without a person: refused.
        "unknown".to_owned(),
    ] {
        match import_check(&w, &run_actor(&w, w.ceo, &person)).await {
            Err(ApiError::Forbidden(message)) => assert_eq!(message, unavailable, "{person}"),
            other => panic!("{person}: expected Forbidden, got {other:?}"),
        }
    }
    // An agent key with the same person behaves as the run.
    let key_actor = Actor::Agent {
        agent_id: w.ceo,
        company_id: w.company,
        responsible_user_id: w.removed.to_string(),
        run_id: None,
        relayed_human_user_id: None,
    };
    assert!(matches!(
        import_check(&w, &key_actor).await,
        Err(ApiError::Forbidden(_))
    ));

    // The agent's own right is the company skill policy: a policy that
    // denies the action refuses it whoever the person is.
    w.store
        .replace_skill_policy(w.company, 0, &json!({"defaultEffect": "deny", "rules": []}))
        .await
        .expect("deny policy");
    match import_check(&w, &run_actor(&w, w.ceo, &w.owner.to_string())).await {
        Err(ApiError::Forbidden(message)) => {
            assert_eq!(message, "Skill action denied by company policy");
        }
        other => panic!("expected Forbidden, got {other:?}"),
    }
}

#[tokio::test]
async fn project_scoped_skills_need_the_agent_and_its_person_to_read_the_project() {
    let w = world().await;
    let project = w
        .store
        .create_project(w.company, None, "Private", None)
        .await
        .expect("project")
        .id;
    sqlx::query("UPDATE projects SET visibility = 'private' WHERE id = ?")
        .bind(project.to_string())
        .execute(w.store.pool())
        .await
        .expect("private project");
    for (subject_type, subject) in [
        ("agent", w.ceo),
        ("user", w.member),
        ("user", w.viewer),
        ("user", w.removed),
    ] {
        w.store
            .insert_project_access_member(w.company, project, subject_type, &subject.to_string())
            .await
            .expect("access member");
    }
    let readable = |agent: Uuid, person: String| {
        let w = &w;
        async move {
            readable_project_ids(
                &w.store,
                &run_actor(w, agent, &person),
                w.company,
                &[project],
            )
            .await
            .expect("readable")
            .contains(&project)
        }
    };

    assert!(readable(w.ceo, w.member.to_string()).await);
    // Reading the project is a read: a viewer person with access may.
    assert!(readable(w.ceo, w.viewer.to_string()).await);
    // The person lacks access, has left, or belongs elsewhere.
    assert!(!readable(w.ceo, w.owner.to_string()).await);
    assert!(!readable(w.ceo, w.removed.to_string()).await);
    assert!(!readable(w.ceo, w.outsider.to_string()).await);
    // The agent lacks access although its person has it.
    assert!(!readable(w.worker, w.member.to_string()).await);
    // Today's behaviour for a run without a person: not readable.
    assert!(!readable(w.ceo, "unknown".to_owned()).await);
}
