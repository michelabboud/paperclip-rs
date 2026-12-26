//! Phase 13 DB-half store tests (contract
//! `docs/plans/2026-12-09-phase13-contract.md` T1-T5;
//! migrations 0038-0041).
//!
//! In-memory SQLite only (`Store::connect_memory`), created
//! by each test itself. Route-level gates are server-lane
//! tests; these pin store semantics: provider-config
//! CRUD/default/health + delete nulling, user-secret
//! definitions + coverage + soft-delete cascade, issue
//! presence, diagnostics/activity/comment windows, verdict
//! merge + replay, cli-auth CAS lifecycle, and the
//! `resolve_blocker` decision executor.

use std::future::Future;

use paperclip_db::{
    NewCliAuthChallenge, NewIssue, NewProviderConfig, NewSecret, NewUserSecretDefinition, Store,
    StoreError,
};
use paperclip_domain::{AdapterType, Agent, AgentRole, Company, Issue, IssuePriority};
use serde_json::{Value, json};
use sqlx::Row as _;
use uuid::Uuid;

fn run<F: Future>(f: F) -> F::Output {
    sqlx::test_block_on(f)
}

const STAMP: &str = "2026-06-01T12:00:00.000Z";

fn stamp_of(value: time::OffsetDateTime) -> String {
    let fmt = time::macros::format_description!(
        "[year]-[month]-[day]T[hour]:[minute]:[second].[subsecond digits:3]Z"
    );
    value
        .to_offset(time::UtcOffset::UTC)
        .format(&fmt)
        .expect("canonical stamp")
}

async fn make_company(store: &Store, prefix: &str) -> Company {
    store
        .create_company(&format!("Company {prefix}"), prefix)
        .await
        .expect("create company")
}

async fn make_agent(store: &Store, company_id: Uuid, name: &str) -> Agent {
    store
        .create_agent(
            company_id,
            name,
            AgentRole::Engineer,
            &AdapterType::new("process").expect("adapter type"),
            &json!({}),
            Some("user-1"),
            false,
        )
        .await
        .expect("create agent")
}

async fn make_issue(store: &Store, company_id: Uuid, title: &str, agent: Option<Uuid>) -> Issue {
    store
        .create_issue(
            company_id,
            NewIssue {
                project_id: None,
                goal_id: None,
                parent_id: None,
                title: title.to_owned(),
                description: None,
                priority: IssuePriority::Medium,
                assignee_agent_id: agent,
                assignee_user_id: None,
                blocked_by_issue_ids: vec![],
            },
        )
        .await
        .expect("create issue")
}

async fn seed_relation(store: &Store, company_id: Uuid, issue_id: Uuid, related_issue_id: Uuid) {
    sqlx::query(
        "INSERT INTO issue_relations (id, company_id, issue_id, related_issue_id, type, \
         created_at, updated_at) VALUES (?, ?, ?, ?, 'blocks', ?, ?)",
    )
    .bind(Uuid::now_v7().to_string())
    .bind(company_id.to_string())
    .bind(issue_id.to_string())
    .bind(related_issue_id.to_string())
    .bind(STAMP)
    .bind(STAMP)
    .execute(store.pool())
    .await
    .expect("seed relation");
}

async fn seed_blockers(store: &Store, company_id: Uuid, target: Uuid, count: i64) {
    for index in 0..count {
        let blocker = Uuid::now_v7();
        sqlx::query(
            "INSERT INTO issues (id, company_id, title, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?)",
        )
        .bind(blocker.to_string())
        .bind(company_id.to_string())
        .bind(format!("Blocker {index:03}"))
        .bind(STAMP)
        .bind(STAMP)
        .execute(store.pool())
        .await
        .expect("seed blocker issue");
        seed_relation(store, company_id, blocker, target).await;
    }
}

async fn seed_run(
    store: &Store,
    company_id: Uuid,
    agent_id: Uuid,
    issue_id: Option<Uuid>,
    created_at: &str,
) -> Uuid {
    let id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO heartbeat_runs (id, company_id, agent_id, scope_kind, issue_id, \
         status, context_snapshot, created_at, updated_at) \
         VALUES (?, ?, ?, ?, ?, 'running', ?, ?, ?)",
    )
    .bind(id.to_string())
    .bind(company_id.to_string())
    .bind(agent_id.to_string())
    .bind(if issue_id.is_some() {
        "issue"
    } else {
        "company"
    })
    .bind(issue_id.map(|u| u.to_string()))
    .bind(json!({ "origin": "test" }).to_string())
    .bind(created_at)
    .bind(created_at)
    .execute(store.pool())
    .await
    .expect("seed run");
    id
}

async fn seed_comment(
    store: &Store,
    company_id: Uuid,
    issue_id: Uuid,
    author_agent: Option<Uuid>,
    author_user: Option<&str>,
    body: &str,
    created_at: &str,
) -> Uuid {
    let id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO issue_comments (id, company_id, issue_id, author_agent_id, \
         author_user_id, body, created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(id.to_string())
    .bind(company_id.to_string())
    .bind(issue_id.to_string())
    .bind(author_agent.map(|u| u.to_string()))
    .bind(author_user)
    .bind(body)
    .bind(created_at)
    .bind(created_at)
    .execute(store.pool())
    .await
    .expect("seed comment");
    id
}

async fn seed_interaction(
    store: &Store,
    company_id: Uuid,
    issue_id: Uuid,
    kind: &str,
    status: &str,
    payload: &Value,
) -> Uuid {
    let id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO issue_thread_interactions (id, company_id, issue_id, kind, status, \
         payload, created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(id.to_string())
    .bind(company_id.to_string())
    .bind(issue_id.to_string())
    .bind(kind)
    .bind(status)
    .bind(payload.to_string())
    .bind(STAMP)
    .bind(STAMP)
    .execute(store.pool())
    .await
    .expect("seed interaction");
    id
}

fn new_secret(
    company_id: Uuid,
    name: &str,
    scope: &str,
    owner: Option<&str>,
    definition_id: Option<Uuid>,
    provider_config_id: Option<String>,
) -> NewSecret {
    NewSecret {
        company_id,
        name: name.to_owned(),
        key: None,
        scope: scope.to_owned(),
        ciphertext: "ct-fake".to_owned(),
        created_by_user_id: owner.map(str::to_owned),
        provider: None,
        description: None,
        external_ref: None,
        provider_config_id,
        owner_user_id: owner.map(str::to_owned),
        user_secret_definition_id: definition_id.map(|u| u.to_string()),
        owner_agent_id: None,
        owner_project_id: None,
        owner_plugin_id: None,
        value_sha256: "a".repeat(64),
        fingerprint_sha256: "b".repeat(64),
    }
}

fn new_definition(company_id: Uuid, key: &str, name: &str) -> NewUserSecretDefinition {
    NewUserSecretDefinition {
        company_id,
        key: key.to_owned(),
        name: name.to_owned(),
        description: None,
        status: None,
        provider: None,
        managed_mode: None,
        provider_config_id: None,
        provider_metadata: None,
        usage_guidance: None,
        created_by_agent_id: None,
        created_by_user_id: Some("admin-1".to_owned()),
    }
}

fn new_provider_config(
    company_id: Uuid,
    provider: &str,
    display_name: &str,
    is_default: bool,
) -> NewProviderConfig {
    NewProviderConfig {
        company_id,
        provider: provider.to_owned(),
        display_name: display_name.to_owned(),
        status: None,
        is_default,
        config: json!({}),
        created_by_agent_id: None,
        created_by_user_id: Some("admin-1".to_owned()),
    }
}

// -- migration chain ---------------------------------------------------

#[test]
fn fresh_migrate_applies_0001_through_0069_in_order() {
    run(async {
        let store = Store::connect_memory().await.expect("memory");
        let versions: Vec<String> =
            sqlx::query_scalar("SELECT version FROM schema_migrations ORDER BY version ASC")
                .fetch_all(store.pool())
                .await
                .expect("ledger");
        assert_eq!(versions.len(), 197);
        for (index, version) in versions.iter().enumerate() {
            assert!(
                version.starts_with(&format!("{:04}", index + 1)),
                "ledger[{index}] = {version}"
            );
        }
        assert_eq!(versions[37], "0038_secrets_provider_configs");
        assert_eq!(versions[38], "0039_user_secret_definitions");
        assert_eq!(versions[39], "0040_issue_presence");
        assert_eq!(versions[40], "0041_cli_auth_challenges");
        assert_eq!(versions[41], "0042_secret_access_events");
        assert_eq!(versions[42], "0043_company_secret_proposals");
        assert_eq!(versions[43], "0044_issue_conversation_trust");
        assert_eq!(versions[44], "0045_user_secret_declarations");
        assert_eq!(versions[45], "0046_chat_publications");
        assert_eq!(versions[46], "0047_chat_foundation");
        assert_eq!(versions[47], "0048_skill_sources");
        assert_eq!(versions[48], "0049_chat_endpoint_test_started_at");
        assert_eq!(versions[49], "0050_skill_provenance");
        assert_eq!(versions[50], "0051_skill_source_columns");
        assert_eq!(versions[51], "0052_tool_connections");
        assert_eq!(versions[52], "0053_project_access_members");
        assert_eq!(versions[53], "0054_tool_connections_widening");
        assert_eq!(versions[54], "0055_skill_source_entries");
        assert_eq!(versions[55], "0056_skill_import_budgets");
        assert_eq!(versions[56], "0057_connection_grants");
        assert_eq!(versions[57], "0058_cli_auth_company_intent");
        assert_eq!(versions[58], "0059_issue_tree_control");
        assert_eq!(versions[59], "0060_personal_views");
        assert_eq!(versions[60], "0061_recent_tasks");
        assert_eq!(versions[61], "0062_resource_memberships");
        assert_eq!(versions[62], "0063_folders");
        assert_eq!(versions[63], "0064_routine_revisions");
        assert_eq!(versions[64], "0065_routine_annotations");
        assert_eq!(versions[65], "0066_company_artifacts_and_feedback");
        assert_eq!(versions[66], "0067_issue_work_products");
        assert_eq!(versions[67], "0068_external_objects");
        assert_eq!(versions[68], "0069_queued_comments");
        assert_eq!(versions[69], "0070_billing_invoices");
        assert_eq!(versions[70], "0071_accounting_health");
        assert_eq!(versions[71], "0072_environment_leases");
        assert_eq!(versions[72], "0073_primary_agent");
        assert_eq!(versions[73], "0074_remote_agent_profiles");
        assert_eq!(versions[74], "0075_issue_recovery_actions");
        assert_eq!(versions[75], "0076_tool_applications_columns");
        assert_eq!(versions[76], "0077_tool_catalog_health");
        assert_eq!(versions[77], "0078_tool_connection_content_deletions");
        assert_eq!(versions[78], "0079_tool_profiles");
        assert_eq!(versions[79], "0080_skill_test_fixtures");
        assert_eq!(versions[80], "0081_skill_test_runs");
        assert_eq!(versions[81], "0082_plugin_registry");
        assert_eq!(versions[82], "0083_plugin_config_rows");
        assert_eq!(versions[83], "0084_plugin_jobs_webhooks_logs");
        assert_eq!(versions[84], "0085_tool_connection_installs");
        assert_eq!(versions[85], "0086_tool_policies_audit_counters");
        assert_eq!(versions[86], "0087_tool_mcp_gateways");
        assert_eq!(versions[87], "0088_tool_gateway_execution");
        assert_eq!(versions[88], "0089_connection_token_issuances");
        assert_eq!(versions[89], "0090_tool_oauth_states");
        assert_eq!(versions[90], "0091_connection_grant_delegations");
        assert_eq!(versions[91], "0092_tool_oauth_states_widening");
        assert_eq!(versions[92], "0093_connection_token_issuances_broker");
        assert_eq!(versions[93], "0094_vercel_connect_credential");
        assert_eq!(versions[94], "0095_aggregator_app_snapshots");
        assert_eq!(versions[95], "0096_tool_stdio_command_templates");
        assert_eq!(versions[96], "0097_tool_runtime_slots");
        assert_eq!(versions[97], "0098_connection_intent_deliveries");
        assert_eq!(versions[98], "0099_public_mcp_oauth");
        assert_eq!(versions[99], "0100_tool_mcp_skills");
        assert_eq!(versions[100], "0101_tool_mcp_app_views");
        assert_eq!(versions[101], "0102_skill_repository_snapshots");
        assert_eq!(versions[102], "0103_prompt_injection_prevention");
        assert_eq!(versions[103], "0104_company_onboarding_seeds");
        assert_eq!(versions[104], "0105_agent_setup_progress");
        assert_eq!(versions[105], "0106_agent_api_key_responsible_nullable");
        assert_eq!(versions[106], "0107_run_identity_contexts");
        assert_eq!(versions[107], "0108_ai_provider_defaults");
        assert_eq!(versions[108], "0109_task_privacy");
        assert_eq!(versions[109], "0110_chat_responsible_person");
        assert_eq!(versions[110], "0111_routine_history");
        assert_eq!(versions[111], "0112_routine_dispatch");
        assert_eq!(versions[112], "0113_routine_webhook_tests");
        assert_eq!(versions[113], "0114_routine_own_secrets");
        assert_eq!(versions[114], "0115_member_roles");
        assert_eq!(versions[115], "0116_project_workspaces");
        assert_eq!(versions[116], "0117_workspace_operations");
        assert_eq!(versions[117], "0118_workspace_services");
        assert_eq!(versions[118], "0119_workspace_tasks");
        assert_eq!(versions[119], "0120_wanted_services");
        assert_eq!(versions[120], "0121_task_workspace_choice");
        assert_eq!(versions[121], "0122_worktree_folders");
        assert_eq!(versions[122], "0123_workspace_commands");
        assert_eq!(versions[123], "0124_worktree_services");
        assert_eq!(versions[124], "0125_services_of_runs");
        assert_eq!(versions[125], "0126_task_workspace_selection");
        assert_eq!(versions[126], "0127_shared_worktrees");
        assert_eq!(versions[127], "0128_workspace_repositories");
        assert_eq!(versions[128], "0129_project_git_authorization");
        assert_eq!(versions[129], "0130_repositories_of_people");
        assert_eq!(versions[130], "0131_agent_config_revisions");
        assert_eq!(versions[131], "0132_agent_file_copies");
        assert_eq!(versions[132], "0133_built_in_agents");
        assert_eq!(versions[133], "0134_summary_slots");
        assert_eq!(versions[134], "0135_status_cards");
        assert_eq!(versions[135], "0136_workflows");
        assert_eq!(versions[136], "0137_user_inbox_agent_policies");
        assert_eq!(versions[137], "0138_managed_agent_profiles");
        assert_eq!(versions[138], "0139_decision_queues");
        assert_eq!(versions[139], "0140_decision_training");
        assert_eq!(versions[140], "0141_routine_runs_by_task");
        assert_eq!(versions[141], "0142_responsibility_metrics");
        assert_eq!(versions[142], "0143_dashboard_versions");
        assert_eq!(versions[143], "0144_dashboard_talks");
        assert_eq!(versions[144], "0145_status_reports");
        assert_eq!(versions[145], "0146_decision_model");
        assert_eq!(versions[146], "0147_fast_responses");
        assert_eq!(versions[147], "0148_fast_response_comments");
        assert_eq!(versions[148], "0149_responsibility_summary_invocations");
        assert_eq!(versions[149], "0150_run_logs_and_sessions");
        assert_eq!(versions[150], "0151_silent_run_decisions");
        assert_eq!(versions[151], "0152_company_logos");
        assert_eq!(versions[152], "0153_attachment_trust");
        assert_eq!(versions[153], "0154_case_attachments");
        assert_eq!(versions[154], "0155_agent_appearance");
        assert_eq!(versions[155], "0156_link_previews");
        assert_eq!(versions[156], "0157_announcements");
        assert_eq!(versions[157], "0158_run_told_at");
        assert_eq!(versions[158], "0159_activity_by_run");
        assert_eq!(versions[159], "0160_task_monitors");
        assert_eq!(versions[160], "0161_skill_versions_of_forks");
        assert_eq!(versions[161], "0162_plan_splits");
        assert_eq!(versions[162], "0163_task_watchdogs");
        assert_eq!(versions[163], "0164_agent_identity_policy");
        assert_eq!(versions[164], "0165_channels");
        assert_eq!(versions[165], "0166_board_events");
        assert_eq!(versions[166], "0167_program_answers");
        assert_eq!(versions[167], "0168_task_claims");
        assert_eq!(versions[168], "0169_scheduled_posts");
        assert_eq!(versions[169], "0170_post_schemas");
        assert_eq!(versions[170], "0171_task_batches");
        assert_eq!(versions[171], "0172_channel_pools");
        assert_eq!(versions[172], "0173_database_id");
        assert_eq!(versions[173], "0174_cost_adjustments");
        assert_eq!(versions[174], "0175_provider_costs");
        assert_eq!(versions[175], "0176_subscriptions");
        assert_eq!(versions[176], "0177_plan_sign_ins");
        assert_eq!(versions[177], "0178_import_transfers");
        assert_eq!(versions[178], "0179_budgets_that_hold");
        assert_eq!(versions[179], "0180_budgets_stop_work");
        assert_eq!(versions[180], "0181_case_handoffs");
        assert_eq!(versions[181], "0182_agent_commentary");
        assert_eq!(versions[182], "0183_company_observability");
        assert_eq!(versions[183], "0184_agent_identity_keys");
        assert_eq!(versions[184], "0185_sign_ins_among_secrets");
        assert_eq!(versions[185], "0186_disabled_adapters");
        assert_eq!(versions[186], "0187_who_unblocks");
        assert_eq!(versions[187], "0188_new_tasks");
        assert_eq!(versions[188], "0189_new_projects");
        assert_eq!(versions[189], "0190_chat_sending");
        assert_eq!(versions[190], "0191_chat_listening");
        assert_eq!(versions[191], "0192_chat_activity");
        assert_eq!(versions[192], "0193_chat_slack_apps");
        assert_eq!(versions[193], "0194_chat_slack_tests");
        assert_eq!(versions[194], "0195_chat_slack_sources");
        assert_eq!(versions[195], "0196_chat_slack_writes");
        assert_eq!(versions[196], "0197_calls_never_made");
    });
}

// -- T1 provider configs ------------------------------------------------

#[test]
fn provider_config_crud_default_exclusivity_and_health() {
    run(async {
        let store = Store::connect_memory().await.expect("memory");
        let company = make_company(&store, "P1").await;
        let other = make_company(&store, "P2").await;
        let first = store
            .create_provider_config(new_provider_config(
                company.id,
                "aws_secrets_manager",
                "AWS A",
                true,
            ))
            .await
            .expect("create first");
        assert!(first.is_default);
        assert_eq!(first.status, "ready");
        // Second default for same (company, provider) clears the first.
        let second = store
            .create_provider_config(new_provider_config(
                company.id,
                "aws_secrets_manager",
                "AWS B",
                true,
            ))
            .await
            .expect("create second");
        assert!(second.is_default);
        let first_after = store
            .get_provider_config(first.id)
            .await
            .expect("get first")
            .expect("row");
        assert!(!first_after.is_default);
        // Different provider keeps its own default.
        let local_cfg = store
            .create_provider_config(new_provider_config(
                company.id,
                "local_encrypted",
                "Local",
                true,
            ))
            .await
            .expect("create local");
        assert!(local_cfg.is_default);
        assert!(
            store
                .get_provider_config(second.id)
                .await
                .expect("get second")
                .expect("row")
                .is_default
        );
        // set_default flips back in one op.
        let flipped = store
            .set_default_provider_config(first.id)
            .await
            .expect("set default")
            .expect("row");
        assert!(flipped.is_default);
        assert!(
            !store
                .get_provider_config(second.id)
                .await
                .expect("get second")
                .expect("row")
                .is_default
        );
        // List is company-scoped.
        let listed = store.list_provider_configs(company.id).await.expect("list");
        assert_eq!(listed.len(), 3);
        assert_eq!(
            store
                .list_provider_configs(other.id)
                .await
                .expect("list other")
                .len(),
            0
        );
        // Update: config + display name; locked status clears default.
        let patched = store
            .update_provider_config(
                first.id,
                &json!({ "displayName": "Renamed", "config": { "region": "us-east-1" } }),
            )
            .await
            .expect("patch")
            .expect("row");
        assert_eq!(patched.display_name, "Renamed");
        assert_eq!(patched.config, json!({ "region": "us-east-1" }));
        assert!(patched.is_default);
        let locked = store
            .update_provider_config(first.id, &json!({ "status": "disabled" }))
            .await
            .expect("lock")
            .expect("row");
        assert!(!locked.is_default);
        // set_default on a locked config refuses.
        let refused = store
            .set_default_provider_config(first.id)
            .await
            .expect_err("locked default");
        assert!(
            matches!(refused, StoreError::InvalidData(_, _)),
            "{refused:?}"
        );
        // Create with locked status + isDefault stores not-default.
        let mut locked_new = new_provider_config(company.id, "vault", "Vault", true);
        locked_new.status = Some("coming_soon".to_owned());
        let created_locked = store
            .create_provider_config(locked_new)
            .await
            .expect("create locked");
        assert!(!created_locked.is_default);
        // Health persist + clear.
        store
            .update_provider_config_health(
                second.id,
                "warning",
                Some("degraded"),
                Some(&json!({ "probe": "fake" })),
                "2026-06-01T12:30:00Z",
            )
            .await
            .expect("health");
        let healthy = store
            .get_provider_config(second.id)
            .await
            .expect("get")
            .expect("row");
        assert_eq!(healthy.health_status.as_deref(), Some("warning"));
        assert_eq!(healthy.health_message.as_deref(), Some("degraded"));
        assert_eq!(healthy.health_details, Some(json!({ "probe": "fake" })));
        assert_eq!(
            healthy.health_checked_at.map(stamp_of).as_deref(),
            Some("2026-06-01T12:30:00.000Z")
        );
        // Negatives: blank name, unknown company, missing health target.
        let blank = store
            .create_provider_config(new_provider_config(company.id, "vault", "  ", false))
            .await
            .expect_err("blank display name");
        assert!(matches!(blank, StoreError::InvalidData(_, _)), "{blank:?}");
        let ghost = store
            .create_provider_config(new_provider_config(Uuid::now_v7(), "vault", "V", false))
            .await
            .expect_err("unknown company");
        assert!(matches!(ghost, StoreError::Conflict(_)), "{ghost:?}");
        let missing_health = store
            .update_provider_config_health(Uuid::now_v7(), "ok", None, None, STAMP)
            .await
            .expect_err("missing health target");
        assert!(
            matches!(missing_health, StoreError::NotFound(_)),
            "{missing_health:?}"
        );
        assert!(
            store
                .get_provider_config(Uuid::now_v7())
                .await
                .expect("absent")
                .is_none()
        );
        assert!(
            store
                .update_provider_config(Uuid::now_v7(), &json!({ "status": "ready" }))
                .await
                .expect("absent patch")
                .is_none()
        );
    });
}

#[test]
fn provider_config_delete_nulls_secret_and_definition_refs() {
    run(async {
        let store = Store::connect_memory().await.expect("memory");
        let company = make_company(&store, "P3").await;
        let config = store
            .create_provider_config(new_provider_config(
                company.id,
                "aws_secrets_manager",
                "AWS",
                false,
            ))
            .await
            .expect("config");
        let secret = store
            .create_secret_wide(new_secret(
                company.id,
                "company-key",
                "company",
                None,
                None,
                Some(config.id.to_string()),
            ))
            .await
            .expect("secret");
        let mut def_new = new_definition(company.id, "api.key", "API key");
        def_new.provider_config_id = Some(config.id.to_string());
        def_new.provider = Some("aws_secrets_manager".to_owned());
        let definition = store
            .create_user_secret_definition(def_new)
            .await
            .expect("definition");
        assert_eq!(
            definition.provider_config_id.as_deref(),
            Some(config.id.to_string().as_str())
        );
        let deleted = store
            .delete_provider_config(config.id)
            .await
            .expect("delete")
            .expect("row");
        assert_eq!(deleted.id, config.id);
        assert!(
            store
                .get_provider_config(config.id)
                .await
                .expect("get deleted")
                .is_none()
        );
        let secret_after = store
            .get_secret(secret.id)
            .await
            .expect("secret")
            .expect("row");
        assert_eq!(secret_after.provider_config_id, None);
        let def_after = store
            .get_user_secret_definition(company.id, definition.id)
            .await
            .expect("definition")
            .expect("row");
        assert_eq!(def_after.provider_config_id, None);
        // Second delete is a clean None.
        assert!(
            store
                .delete_provider_config(config.id)
                .await
                .expect("re-delete")
                .is_none()
        );
    });
}

// -- T2 definitions + user-secret values --------------------------------

#[test]
fn user_secret_definitions_crud_soft_delete_and_coverage() {
    run(async {
        let store = Store::connect_memory().await.expect("memory");
        let company = make_company(&store, "D1").await;
        let other = make_company(&store, "D2").await;
        let definition = store
            .create_user_secret_definition(new_definition(company.id, "deploy.key", "Deploy key"))
            .await
            .expect("create definition");
        assert_eq!(definition.status, "active");
        assert_eq!(definition.provider, "local_encrypted");
        assert_eq!(definition.managed_mode, "paperclip_managed");
        // Duplicate live key -> Conflict; other company unaffected.
        let dup = store
            .create_user_secret_definition(new_definition(company.id, "deploy.key", "Dup"))
            .await
            .expect_err("duplicate key");
        assert!(matches!(dup, StoreError::Conflict(_)), "{dup:?}");
        let other_def = store
            .create_user_secret_definition(new_definition(other.id, "deploy.key", "Other co"))
            .await
            .expect("other company definition");
        assert_ne!(other_def.id, definition.id);
        // by-key + get are company-scoped.
        assert_eq!(
            store
                .get_user_secret_definition_by_key(company.id, "deploy.key")
                .await
                .expect("by key")
                .expect("row")
                .id,
            definition.id
        );
        assert!(
            store
                .get_user_secret_definition(other.id, definition.id)
                .await
                .expect("cross-company get")
                .is_none()
        );
        // Forbidden patch fields refuse.
        for field in ["key", "provider", "managedMode"] {
            let refused = store
                .update_user_secret_definition(company.id, definition.id, &json!({ field: "x" }))
                .await
                .expect_err("forbidden patch field");
            assert!(
                matches!(refused, StoreError::InvalidData(_, _)),
                "{field}: {refused:?}"
            );
        }
        // Ordinary patch applies.
        let patched = store
            .update_user_secret_definition(
                company.id,
                definition.id,
                &json!({ "name": "Deploy key v2", "usageGuidance": "rotates weekly" }),
            )
            .await
            .expect("patch")
            .expect("row");
        assert_eq!(patched.name, "Deploy key v2");
        assert_eq!(patched.usage_guidance.as_deref(), Some("rotates weekly"));
        // Members A/B/C active; value owners A(active) B(inactive) D(non-member).
        for member in ["user-a", "user-b", "user-c"] {
            store
                .ensure_membership(company.id, "user", member, None)
                .await
                .expect("membership");
        }
        let members = store
            .list_active_user_member_ids(company.id)
            .await
            .expect("members");
        assert_eq!(members, vec!["user-a", "user-b", "user-c"]);
        let value_a = store
            .create_secret_wide(new_secret(
                company.id,
                "user value a",
                "user",
                Some("user-a"),
                Some(definition.id),
                None,
            ))
            .await
            .expect("value a");
        let value_b = store
            .create_secret_wide(new_secret(
                company.id,
                "user value b",
                "user",
                Some("user-b"),
                Some(definition.id),
                None,
            ))
            .await
            .expect("value b");
        store
            .update_secret_metadata(value_b.id, &json!({ "status": "suspended" }))
            .await
            .expect("suspend b");
        store
            .create_secret_wide(new_secret(
                company.id,
                "user value d",
                "user",
                Some("user-d"),
                Some(definition.id),
                None,
            ))
            .await
            .expect("value d non-member");
        // Owner-scoped reads.
        assert_eq!(
            store
                .get_user_secret_value(company.id, "user-a", definition.id)
                .await
                .expect("get a")
                .expect("row")
                .id,
            value_a.id
        );
        assert!(
            store
                .get_user_secret_value(company.id, "user-c", definition.id)
                .await
                .expect("get c")
                .is_none()
        );
        assert_eq!(
            store
                .list_user_secret_values(company.id, "user-b")
                .await
                .expect("list b")
                .len(),
            1
        );
        assert_eq!(
            store
                .list_user_secret_values(company.id, "user-a")
                .await
                .expect("list a")[0]
                .id,
            value_a.id
        );
        // Coverage: configured=1 (a), inactive=1 (b), missing=1 (c); d excluded.
        let coverage = store
            .get_user_secret_coverage(company.id, definition.id)
            .await
            .expect("coverage")
            .expect("row");
        assert_eq!(coverage["definitionId"], json!(definition.id.to_string()));
        assert_eq!(coverage["configuredCount"], json!(1));
        assert_eq!(coverage["inactiveCount"], json!(1));
        assert_eq!(coverage["missingCount"], json!(1));
        assert!(
            store
                .get_user_secret_coverage(other.id, definition.id)
                .await
                .expect("cross coverage")
                .is_none()
        );
        // Soft delete via patch status=deleted: values + versions cascade,
        // key tombstoned, live reads empty, key slot freed.
        let deleted = store
            .update_user_secret_definition(
                company.id,
                definition.id,
                &json!({ "status": "deleted", "updatedByUserId": "admin-9" }),
            )
            .await
            .expect("soft delete via patch")
            .expect("row");
        assert_eq!(deleted.status, "deleted");
        assert!(deleted.deleted_at.is_some());
        assert_eq!(
            deleted.key,
            format!("deploy.key__deleted__{}", definition.id)
        );
        assert_eq!(deleted.updated_by_user_id.as_deref(), Some("admin-9"));
        assert!(
            store
                .get_user_secret_definition(company.id, definition.id)
                .await
                .expect("get deleted")
                .is_none()
        );
        assert!(
            store
                .get_user_secret_definition_by_key(company.id, "deploy.key")
                .await
                .expect("by key deleted")
                .is_none()
        );
        assert_eq!(
            store
                .list_user_secret_definitions(company.id)
                .await
                .expect("list after delete")
                .len(),
            0
        );
        assert!(
            store
                .get_user_secret_value(company.id, "user-a", definition.id)
                .await
                .expect("value cascaded")
                .is_none()
        );
        assert_eq!(
            store
                .list_secret_versions(value_a.id)
                .await
                .expect("versions")
                .len(),
            0
        );
        assert!(
            store
                .get_user_secret_coverage(company.id, definition.id)
                .await
                .expect("coverage deleted")
                .is_none()
        );
        // Freed key can be created again; direct soft-delete op on
        // the new row returns None on second call.
        let recreated = store
            .create_user_secret_definition(new_definition(company.id, "deploy.key", "Back"))
            .await
            .expect("recreate freed key");
        let gone = store
            .soft_delete_user_secret_definition(company.id, recreated.id, Some("admin-1"), None)
            .await
            .expect("direct soft delete")
            .expect("row");
        assert_eq!(gone.status, "deleted");
        assert!(
            store
                .soft_delete_user_secret_definition(company.id, recreated.id, None, None)
                .await
                .expect("re-delete")
                .is_none()
        );
    });
}

#[test]
fn user_secret_value_backstop_one_live_per_owner_definition() {
    run(async {
        let store = Store::connect_memory().await.expect("memory");
        let company = make_company(&store, "D3").await;
        let definition = store
            .create_user_secret_definition(new_definition(company.id, "token", "Token"))
            .await
            .expect("definition");
        store
            .create_secret_wide(new_secret(
                company.id,
                "first value",
                "user",
                Some("owner-1"),
                Some(definition.id),
                None,
            ))
            .await
            .expect("first");
        // Same (company, definition, owner), different name: the 0038
        // backstop fires -> Conflict.
        let dup = store
            .create_secret_wide(new_secret(
                company.id,
                "second value",
                "user",
                Some("owner-1"),
                Some(definition.id),
                None,
            ))
            .await
            .expect_err("backstop duplicate");
        assert!(matches!(dup, StoreError::Conflict(_)), "{dup:?}");
        // A different owner is fine.
        store
            .create_secret_wide(new_secret(
                company.id,
                "other owner value",
                "user",
                Some("owner-2"),
                Some(definition.id),
                None,
            ))
            .await
            .expect("other owner");
    });
}

// -- T3 presence ----------------------------------------------------------

#[test]
fn issue_presence_read_monotonic_and_inbox_archive_shapes() {
    run(async {
        let store = Store::connect_memory().await.expect("memory");
        let company = make_company(&store, "R1").await;
        let other = make_company(&store, "R2").await;
        let agent = make_agent(&store, company.id, "Worker").await;
        let issue = make_issue(&store, company.id, "Inbox item", Some(agent.id)).await;
        // mark_read upserts; an older stamp never rewinds.
        let first = store
            .mark_read(company.id, issue.id, "user-1", "2026-06-02T00:00:00Z")
            .await
            .expect("mark read");
        assert_eq!(first["lastReadAt"], json!("2026-06-02T00:00:00.000Z"));
        assert_eq!(first["userId"], json!("user-1"));
        let older = store
            .mark_read(company.id, issue.id, "user-1", "2026-06-01T00:00:00Z")
            .await
            .expect("older mark");
        assert_eq!(older["lastReadAt"], json!("2026-06-02T00:00:00.000Z"));
        assert_eq!(older["id"], first["id"]);
        let newer = store
            .mark_read(company.id, issue.id, "user-1", "2026-06-03T00:00:00Z")
            .await
            .expect("newer mark");
        assert_eq!(newer["lastReadAt"], json!("2026-06-03T00:00:00.000Z"));
        // Per-user rows are independent.
        let other_user = store
            .mark_read(company.id, issue.id, "user-2", "2026-06-01T00:00:00Z")
            .await
            .expect("other user mark");
        assert_ne!(other_user["id"], first["id"]);
        // Bad stamp + cross-company issue refuse.
        let bad = store
            .mark_read(company.id, issue.id, "user-1", "not-a-time")
            .await
            .expect_err("bad stamp");
        assert!(matches!(bad, StoreError::InvalidData(_, _)), "{bad:?}");
        let cross = store
            .mark_read(other.id, issue.id, "user-1", STAMP)
            .await
            .expect_err("cross-company mark");
        assert!(matches!(cross, StoreError::NotFound(_)), "{cross:?}");
        // mark_unread: Some once, then None.
        let removed = store
            .mark_unread(company.id, issue.id, "user-1")
            .await
            .expect("unread")
            .expect("row");
        assert_eq!(removed["userId"], json!("user-1"));
        assert!(
            store
                .mark_unread(company.id, issue.id, "user-1")
                .await
                .expect("unread again")
                .is_none()
        );
        // Archive actor shapes.
        let person = paperclip_db::inbox_agents::InboxKeeper::default();
        let archived = store
            .archive_inbox(company.id, issue.id, "user-1", &person)
            .await
            .expect("archive user");
        assert_eq!(archived["archivedByActorType"], json!("user"));
        assert_eq!(archived["archivedByAgentId"], Value::Null);
        let run_id = seed_run(&store, company.id, agent.id, Some(issue.id), STAMP).await;
        let helper = paperclip_db::inbox_agents::InboxKeeper {
            agent: Some(agent.id),
            run: Some(run_id),
            allowed_by: Some("open".to_owned()),
        };
        let rearchived = store
            .archive_inbox(company.id, issue.id, "user-1", &helper)
            .await
            .expect("re-archive agent");
        assert_eq!(rearchived["id"], archived["id"]);
        assert_eq!(rearchived["archivedByActorType"], json!("agent"));
        assert_eq!(rearchived["archivedByAgentId"], json!(agent.id.to_string()));
        assert_eq!(rearchived["archivedByRunId"], json!(run_id.to_string()));
        let unarchived = store
            .unarchive_inbox(company.id, issue.id, "user-1", &person)
            .await
            .expect("unarchive")
            .expect("row");
        assert_eq!(unarchived["id"], archived["id"]);
        assert!(
            store
                .unarchive_inbox(company.id, issue.id, "user-1", &person)
                .await
                .expect("unarchive again")
                .is_none()
        );
        // Presence activity landed in-issue (details-bearing read).
        let activity = store
            .list_issue_activity(company.id, issue.id, 50)
            .await
            .expect("activity");
        let actions: Vec<&str> = activity
            .iter()
            .filter_map(|row| row["action"].as_str())
            .collect();
        assert!(actions.contains(&"issue.read_marked"), "{actions:?}");
        assert!(actions.contains(&"issue.read_unmarked"), "{actions:?}");
        assert!(actions.contains(&"issue.inbox_archived"), "{actions:?}");
        assert!(actions.contains(&"issue.inbox_unarchived"), "{actions:?}");
        let read_rows: Vec<&Value> = activity
            .iter()
            .filter(|row| row["action"] == "issue.read_marked")
            .collect();
        // Three user-1 marks (upsert monotonic) + one user-2 mark.
        assert_eq!(read_rows.len(), 4);
        assert!(
            read_rows
                .iter()
                .any(|row| row["details"]["userId"] == "user-1")
        );
        // Old projection unchanged: no details key.
        let plain = store
            .list_activity(
                company.id,
                &paperclip_db::resource_visibility::ReadScope::System,
                50,
            )
            .await
            .expect("plain");
        assert!(plain.iter().all(|row| row.get("details").is_none()));
    });
}

// -- T3 diagnostics / activity / comments / runs ------------------------

#[test]
fn blocker_wake_and_subtree_diagnostics() {
    run(async {
        let store = Store::connect_memory().await.expect("memory");
        let company = make_company(&store, "G1").await;
        let agent = make_agent(&store, company.id, "Diag").await;
        let target = make_issue(&store, company.id, "Target", Some(agent.id)).await;
        let done_blocker = make_issue(&store, company.id, "A done blocker", None).await;
        let open_blocker = make_issue(&store, company.id, "B open blocker", None).await;
        let grand = make_issue(&store, company.id, "Grand blocker", None).await;
        sqlx::query("UPDATE issues SET status = 'done' WHERE id = ?")
            .bind(done_blocker.id.to_string())
            .execute(store.pool())
            .await
            .expect("mark done");
        seed_relation(&store, company.id, done_blocker.id, target.id).await;
        seed_relation(&store, company.id, open_blocker.id, target.id).await;
        seed_relation(&store, company.id, grand.id, open_blocker.id).await;
        let diagnostics = store
            .get_blocker_diagnostics(company.id, target.id)
            .await
            .expect("blocker diagnostics");
        assert_eq!(diagnostics["truncated"], json!(false));
        assert_eq!(diagnostics["omittedCount"], json!(0));
        let blockers = diagnostics["blockers"].as_array().expect("blockers");
        assert_eq!(blockers.len(), 2);
        assert_eq!(blockers[0]["id"], json!(done_blocker.id.to_string()));
        assert_eq!(blockers[1]["id"], json!(open_blocker.id.to_string()));
        let readiness = &diagnostics["dependencyReadiness"];
        assert_eq!(readiness[done_blocker.id.to_string()]["ready"], json!(true));
        assert_eq!(
            readiness[open_blocker.id.to_string()]["ready"],
            json!(false)
        );
        assert_eq!(
            readiness[open_blocker.id.to_string()]["blockedBy"][0],
            json!(grand.id.to_string())
        );
        // Truncation at 100: seed 101 more blockers on a fresh target.
        let big_target = make_issue(&store, company.id, "Big target", None).await;
        seed_blockers(&store, company.id, big_target.id, 101).await;
        let big = store
            .get_blocker_diagnostics(company.id, big_target.id)
            .await
            .expect("big diagnostics");
        assert_eq!(big["blockers"].as_array().expect("many").len(), 100);
        assert_eq!(big["truncated"], json!(true));
        assert_eq!(big["omittedCount"], json!(1));
        // Wakes: run + linked wakeup + activity merge, since-filtered.
        let run_id = seed_run(
            &store,
            company.id,
            agent.id,
            Some(target.id),
            "2026-06-10T00:00:00.000Z",
        )
        .await;
        sqlx::query(
            "INSERT INTO agent_wakeup_requests (id, company_id, agent_id, source, status, \
             run_id, requested_at, created_at, updated_at) \
             VALUES (?, ?, ?, 'timer', 'claimed', ?, ?, ?, ?)",
        )
        .bind(Uuid::now_v7().to_string())
        .bind(company.id.to_string())
        .bind(agent.id.to_string())
        .bind(run_id.to_string())
        .bind("2026-06-10T00:01:00.000Z")
        .bind("2026-06-10T00:01:00.000Z")
        .bind("2026-06-10T00:01:00.000Z")
        .execute(store.pool())
        .await
        .expect("seed wakeup");
        sqlx::query(
            "UPDATE heartbeat_runs SET wakeup_request_id = \
             (SELECT id FROM agent_wakeup_requests WHERE run_id = ?) WHERE id = ?",
        )
        .bind(run_id.to_string())
        .bind(run_id.to_string())
        .execute(store.pool())
        .await
        .expect("link wakeup");
        store
            .log_activity(
                company.id,
                "agent",
                &agent.id.to_string(),
                "issue.tree_hold_wakeup_deferred",
                "issue",
                &target.id.to_string(),
                Some(agent.id),
                Some(run_id),
                &json!({ "k": "v" }),
            )
            .await
            .expect("activity row");
        let wakes = store
            .get_wake_diagnostics(company.id, target.id, "2026-06-09T00:00:00Z")
            .await
            .expect("wakes");
        let kinds: Vec<&str> = wakes["wakes"]
            .as_array()
            .expect("wakes array")
            .iter()
            .filter_map(|wake| wake["kind"].as_str())
            .collect();
        assert!(kinds.contains(&"run"), "{kinds:?}");
        assert!(kinds.contains(&"wakeup"), "{kinds:?}");
        assert!(kinds.contains(&"activity"), "{kinds:?}");
        let filtered = store
            .get_wake_diagnostics(company.id, target.id, "2999-01-01T00:00:00Z")
            .await
            .expect("future wakes");
        assert_eq!(filtered["wakes"].as_array().expect("empty").len(), 0);
        // Subtree: depth + node caps, cross-company child suppressed.
        let root = make_issue(&store, company.id, "Root", None).await;
        let child_a = store
            .create_issue(
                company.id,
                NewIssue {
                    project_id: None,
                    goal_id: None,
                    parent_id: Some(root.id),
                    title: "Child A".to_owned(),
                    description: None,
                    priority: IssuePriority::Medium,
                    assignee_agent_id: None,
                    assignee_user_id: None,
                    blocked_by_issue_ids: vec![],
                },
            )
            .await
            .expect("child a");
        let _child_b = store
            .create_issue(
                company.id,
                NewIssue {
                    project_id: None,
                    goal_id: None,
                    parent_id: Some(root.id),
                    title: "Child B".to_owned(),
                    description: None,
                    priority: IssuePriority::Medium,
                    assignee_agent_id: None,
                    assignee_user_id: None,
                    blocked_by_issue_ids: vec![],
                },
            )
            .await
            .expect("child b");
        let _grandchild = store
            .create_issue(
                company.id,
                NewIssue {
                    project_id: None,
                    goal_id: None,
                    parent_id: Some(child_a.id),
                    title: "Grandchild".to_owned(),
                    description: None,
                    priority: IssuePriority::Medium,
                    assignee_agent_id: None,
                    assignee_user_id: None,
                    blocked_by_issue_ids: vec![],
                },
            )
            .await
            .expect("grandchild");
        let foreign = make_company(&store, "G2").await;
        sqlx::query(
            "INSERT INTO issues (id, company_id, parent_id, title, created_at, updated_at) \
             VALUES (?, ?, ?, 'Foreign child', ?, ?)",
        )
        .bind(Uuid::now_v7().to_string())
        .bind(foreign.id.to_string())
        .bind(root.id.to_string())
        .bind(STAMP)
        .bind(STAMP)
        .execute(store.pool())
        .await
        .expect("foreign child");
        let shallow = store
            .get_subtree_diagnostics(company.id, root.id, 1, 100)
            .await
            .expect("shallow subtree");
        assert_eq!(shallow["nodes"].as_array().expect("nodes").len(), 2);
        assert_eq!(shallow["truncated"], json!(false));
        let capped = store
            .get_subtree_diagnostics(company.id, root.id, 8, 1)
            .await
            .expect("capped subtree");
        assert_eq!(capped["nodes"].as_array().expect("nodes").len(), 1);
        assert_eq!(capped["truncated"], json!(true));
        let full = store
            .get_subtree_diagnostics(company.id, root.id, 8, 100)
            .await
            .expect("full subtree");
        assert_eq!(full["nodes"].as_array().expect("nodes").len(), 3);
        assert_eq!(full["edges"].as_array().expect("edges").len(), 3);
        let bad_caps = store
            .get_subtree_diagnostics(company.id, root.id, 0, 100)
            .await
            .expect_err("bad caps");
        assert!(
            matches!(bad_caps, StoreError::InvalidData(_, _)),
            "{bad_caps:?}"
        );
    });
}

#[test]
fn comment_windows_input_facts_runs_and_context_usage() {
    run(async {
        let store = Store::connect_memory().await.expect("memory");
        let company = make_company(&store, "C1").await;
        let agent = make_agent(&store, company.id, "Talker").await;
        let issue = make_issue(&store, company.id, "Discussed", Some(agent.id)).await;
        let user_first = seed_comment(
            &store,
            company.id,
            issue.id,
            None,
            Some("user-1"),
            "first human",
            "2026-06-01T00:00:00.000Z",
        )
        .await;
        seed_comment(
            &store,
            company.id,
            issue.id,
            Some(agent.id),
            None,
            "agent reply",
            "2026-06-01T01:00:00.000Z",
        )
        .await;
        let user_last = seed_comment(
            &store,
            company.id,
            issue.id,
            None,
            Some("user-2"),
            "last human",
            "2026-06-01T02:00:00.000Z",
        )
        .await;
        let desc = store
            .list_comments_window(company.id, issue.id, true, 2, false)
            .await
            .expect("desc window");
        assert_eq!(desc.len(), 2);
        assert_eq!(desc[0]["id"], json!(user_last.to_string()));
        let humans = store
            .list_comments_window(company.id, issue.id, false, 10, true)
            .await
            .expect("human window");
        assert_eq!(humans.len(), 2);
        assert_eq!(humans[0]["id"], json!(user_first.to_string()));
        let cross = store
            .list_comments_window(Uuid::now_v7(), issue.id, false, 10, false)
            .await
            .expect("cross window");
        assert_eq!(cross.len(), 0);
        let bad_limit = store
            .list_comments_window(company.id, issue.id, false, 0, false)
            .await
            .expect_err("bad limit");
        assert!(
            matches!(bad_limit, StoreError::InvalidData(_, _)),
            "{bad_limit:?}"
        );
        // input facts: matched comments in input order + activity.
        store
            .log_activity(
                company.id,
                "user",
                "user-1",
                "issue.comment_added",
                "issue",
                &issue.id.to_string(),
                None,
                None,
                &json!({ "commentId": user_first.to_string() }),
            )
            .await
            .expect("comment activity");
        let facts = store
            .input_facts_for_issue(
                company.id,
                issue.id,
                &[user_last, Uuid::now_v7(), user_first],
            )
            .await
            .expect("facts");
        let fact_comments = facts["comments"].as_array().expect("fact comments");
        assert_eq!(fact_comments.len(), 2);
        assert_eq!(fact_comments[0]["id"], json!(user_last.to_string()));
        assert_eq!(fact_comments[1]["id"], json!(user_first.to_string()));
        assert!(
            facts["activity"]
                .as_array()
                .expect("fact activity")
                .iter()
                .any(|row| row["action"] == "issue.comment_added")
        );
        // Runs: direct issue run + activity-only run union; selected filter.
        let direct_run = seed_run(
            &store,
            company.id,
            agent.id,
            Some(issue.id),
            "2026-06-01T03:00:00.000Z",
        )
        .await;
        let activity_run = seed_run(
            &store,
            company.id,
            agent.id,
            None,
            "2026-06-01T04:00:00.000Z",
        )
        .await;
        store
            .log_activity(
                company.id,
                "agent",
                &agent.id.to_string(),
                "issue.touched",
                "issue",
                &issue.id.to_string(),
                Some(agent.id),
                Some(activity_run),
                &json!({}),
            )
            .await
            .expect("activity run link");
        let runs = store
            .runs_for_issue(
                company.id,
                issue.id,
                &paperclip_db::resource_visibility::ReadScope::System,
                10,
                &[],
            )
            .await
            .expect("runs");
        assert_eq!(runs.len(), 2);
        assert_eq!(runs[0]["id"], json!(activity_run.to_string()));
        let selected = store
            .runs_for_issue(
                company.id,
                issue.id,
                &paperclip_db::resource_visibility::ReadScope::System,
                10,
                &[direct_run],
            )
            .await
            .expect("selected runs");
        assert_eq!(selected.len(), 1);
        assert_eq!(selected[0]["id"], json!(direct_run.to_string()));
        // issues_for_run oracle inputs.
        let for_run = store
            .issues_for_run(direct_run)
            .await
            .expect("issues for run");
        assert_eq!(for_run.len(), 1);
        assert_eq!(for_run[0]["id"], json!(issue.id.to_string()));
        assert_eq!(
            store
                .issues_for_run(Uuid::now_v7())
                .await
                .expect("missing run issues")
                .len(),
            0
        );
        assert_eq!(
            store
                .issues_for_run(activity_run)
                .await
                .expect("issue-less run")
                .len(),
            0
        );
        // Context usage: latest run snapshot parsed; empty issue nulls.
        let usage = store
            .context_usage(company.id, issue.id)
            .await
            .expect("context usage");
        assert_eq!(usage["assigneeAgentId"], json!(agent.id.to_string()));
        assert_eq!(
            usage["latestRun"]["contextSnapshot"]["origin"],
            json!("test")
        );
        let bare = make_issue(&store, company.id, "Bare", None).await;
        let bare_usage = store
            .context_usage(company.id, bare.id)
            .await
            .expect("bare usage");
        assert_eq!(bare_usage["latestRun"], Value::Null);
    });
}

// -- T3 verdicts -----------------------------------------------------------

#[test]
fn interaction_verdicts_partial_complete_replay_and_refusals() {
    run(async {
        let store = Store::connect_memory().await.expect("memory");
        let company = make_company(&store, "V1").await;
        let agent = make_agent(&store, company.id, "Reviewer").await;
        let issue = make_issue(&store, company.id, "Review me", Some(agent.id)).await;
        let payload = json!({
            "version": 1,
            "prompt": "Review items",
            "items": [
                { "id": "item-a", "label": "A" },
                { "id": "item-b", "label": "B" },
            ],
        });
        let interaction_id = seed_interaction(
            &store,
            company.id,
            issue.id,
            "request_item_verdicts",
            "pending",
            &payload,
        )
        .await;
        let stamp = "2026-06-05T00:00:00.000Z";
        // Partial: approve item-a stays pending with merged result.
        let partial = store
            .apply_interaction_verdicts(
                company.id,
                issue.id,
                interaction_id,
                &json!({ "verdicts": [{ "id": "item-a", "verdict": "approve" }] }),
                None,
                None,
                Some("user-1".to_owned()),
                stamp,
            )
            .await
            .expect("partial verdicts");
        assert_eq!(partial["newlyResolvedItemIds"], json!(["item-a"]));
        assert_eq!(partial["complete"], json!(false));
        assert_eq!(partial["interaction"]["status"], json!("pending"));
        assert_eq!(partial["interaction"]["result"]["complete"], json!(false));
        assert_eq!(
            partial["interaction"]["result"]["items"][0]["id"],
            json!("item-a")
        );
        assert_eq!(partial["interaction"]["resolvedAt"], Value::Null);
        // Replay of the same id: newly empty, still pending.
        let replay = store
            .apply_interaction_verdicts(
                company.id,
                issue.id,
                interaction_id,
                &json!({ "verdicts": [{ "id": "item-a", "verdict": "approve" }] }),
                None,
                None,
                Some("user-1".to_owned()),
                stamp,
            )
            .await
            .expect("replay verdicts");
        assert_eq!(replay["newlyResolvedItemIds"], json!([]));
        assert_eq!(replay["interaction"]["status"], json!("pending"));
        // Reject without required reason refuses; bad shapes refuse.
        let no_reason = store
            .apply_interaction_verdicts(
                company.id,
                issue.id,
                interaction_id,
                &json!({ "verdicts": [{ "id": "item-b", "verdict": "reject" }] }),
                None,
                None,
                Some("user-1".to_owned()),
                stamp,
            )
            .await
            .expect_err("reason required");
        assert!(
            matches!(no_reason, StoreError::InvalidData(_, _)),
            "{no_reason:?}"
        );
        let unknown = store
            .apply_interaction_verdicts(
                company.id,
                issue.id,
                interaction_id,
                &json!({ "verdicts": [{ "id": "nope", "verdict": "approve" }] }),
                None,
                None,
                Some("user-1".to_owned()),
                stamp,
            )
            .await
            .expect_err("unknown item");
        assert!(
            matches!(unknown, StoreError::InvalidData(_, _)),
            "{unknown:?}"
        );
        let duplicate = store
            .apply_interaction_verdicts(
                company.id,
                issue.id,
                interaction_id,
                &json!({ "verdicts": [
                    { "id": "item-b", "verdict": "approve" },
                    { "id": "item-b", "verdict": "approve" },
                ] }),
                None,
                None,
                Some("user-1".to_owned()),
                stamp,
            )
            .await
            .expect_err("duplicate ids");
        assert!(
            matches!(duplicate, StoreError::InvalidData(_, _)),
            "{duplicate:?}"
        );
        let bad_enum = store
            .apply_interaction_verdicts(
                company.id,
                issue.id,
                interaction_id,
                &json!({ "verdicts": [{ "id": "item-b", "verdict": "maybe" }] }),
                None,
                None,
                Some("user-1".to_owned()),
                stamp,
            )
            .await
            .expect_err("bad verdict enum");
        assert!(
            matches!(bad_enum, StoreError::InvalidData(_, _)),
            "{bad_enum:?}"
        );
        // Complete: reject item-b with reason flips to answered + stamps.
        let complete = store
            .apply_interaction_verdicts(
                company.id,
                issue.id,
                interaction_id,
                &json!({ "verdicts": [{ "id": "item-b", "verdict": "reject", "reason": "unsafe" }] }),
                Some(agent.id),
                None,
                Some("user-1".to_owned()),
                stamp,
            )
            .await
            .expect("completing verdicts");
        assert_eq!(complete["newlyResolvedItemIds"], json!(["item-b"]));
        assert_eq!(complete["complete"], json!(true));
        assert_eq!(complete["interaction"]["status"], json!("answered"));
        assert_eq!(complete["interaction"]["resolvedByUserId"], json!("user-1"));
        assert_eq!(complete["interaction"]["resolvedAt"], json!(stamp));
        assert_eq!(
            complete["interaction"]["result"]["items"]
                .as_array()
                .expect("items")
                .len(),
            2
        );
        // Answered replay: newly empty; unknown id still 422-shaped.
        let answered_replay = store
            .apply_interaction_verdicts(
                company.id,
                issue.id,
                interaction_id,
                &json!({ "verdicts": [{ "id": "item-a", "verdict": "approve" }] }),
                None,
                None,
                Some("user-1".to_owned()),
                stamp,
            )
            .await
            .expect("answered replay");
        assert_eq!(answered_replay["newlyResolvedItemIds"], json!([]));
        // Wrong kind, terminal issue, expired row, missing row.
        let wrong_kind = seed_interaction(
            &store,
            company.id,
            issue.id,
            "request_confirmation",
            "pending",
            &payload,
        )
        .await;
        let kind_err = store
            .apply_interaction_verdicts(
                company.id,
                issue.id,
                wrong_kind,
                &json!({ "verdicts": [{ "id": "item-a", "verdict": "approve" }] }),
                None,
                None,
                Some("user-1".to_owned()),
                stamp,
            )
            .await
            .expect_err("wrong kind");
        assert!(
            matches!(kind_err, StoreError::InvalidData(_, _)),
            "{kind_err:?}"
        );
        let expired_id = seed_interaction(
            &store,
            company.id,
            issue.id,
            "request_item_verdicts",
            "expired",
            &payload,
        )
        .await;
        let expired = store
            .apply_interaction_verdicts(
                company.id,
                issue.id,
                expired_id,
                &json!({ "verdicts": [{ "id": "item-a", "verdict": "approve" }] }),
                None,
                None,
                Some("user-1".to_owned()),
                stamp,
            )
            .await
            .expect("expired returns row");
        assert_eq!(expired["newlyResolvedItemIds"], json!([]));
        assert_eq!(expired["interaction"]["status"], json!("expired"));
        let missing = store
            .apply_interaction_verdicts(
                company.id,
                issue.id,
                Uuid::now_v7(),
                &json!({ "verdicts": [{ "id": "item-a", "verdict": "approve" }] }),
                None,
                None,
                Some("user-1".to_owned()),
                stamp,
            )
            .await
            .expect_err("missing interaction");
        assert!(matches!(missing, StoreError::NotFound(_)), "{missing:?}");
        sqlx::query("UPDATE issues SET status = 'done' WHERE id = ?")
            .bind(issue.id.to_string())
            .execute(store.pool())
            .await
            .expect("close issue");
        let closed = store
            .apply_interaction_verdicts(
                company.id,
                issue.id,
                interaction_id,
                &json!({ "verdicts": [{ "id": "item-a", "verdict": "approve" }] }),
                None,
                None,
                Some("user-1".to_owned()),
                stamp,
            )
            .await
            .expect_err("closed issue");
        assert!(matches!(closed, StoreError::Conflict(_)), "{closed:?}");
        // Disabled verdict value on a fresh pending row refuses.
        let narrow_issue = make_issue(&store, company.id, "Narrow", None).await;
        let narrow_payload = json!({
            "version": 1,
            "prompt": "Approve only",
            "verdicts": ["approve"],
            "items": [{ "id": "only", "label": "Only" }],
        });
        let narrow_id = seed_interaction(
            &store,
            company.id,
            narrow_issue.id,
            "request_item_verdicts",
            "pending",
            &narrow_payload,
        )
        .await;
        let disabled = store
            .apply_interaction_verdicts(
                company.id,
                narrow_issue.id,
                narrow_id,
                &json!({ "verdicts": [{ "id": "only", "verdict": "defer" }] }),
                None,
                None,
                Some("user-1".to_owned()),
                stamp,
            )
            .await
            .expect_err("disabled verdict");
        assert!(
            matches!(disabled, StoreError::InvalidData(_, _)),
            "{disabled:?}"
        );
    });
}

// -- T4 cli-auth -----------------------------------------------------------

#[test]
fn cli_admin_approval_checks_admin_and_mints_an_unscoped_key() {
    run(async {
        let store = Store::connect_memory().await.unwrap();
        let admin = store
            .create_user("Admin", "admin@example.test", None)
            .await
            .unwrap();
        let member = store
            .create_user("Member", "member@example.test", None)
            .await
            .unwrap();
        store.set_user_instance_admin(admin.id, true).await.unwrap();
        let company = store.create_company("Acme", "ACME").await.unwrap();
        store
            .ensure_membership(company.id, "user", &member.id.to_string(), Some("owner"))
            .await
            .unwrap();
        let now = paperclip_domain::now();
        let expires = now + time::Duration::hours(1);
        let stamp = stamp_of(now);
        let challenge = store
            .create_cli_auth_challenge(NewCliAuthChallenge {
                secret_hash: "admin-challenge-secret".to_owned(),
                command: "paperclip login".to_owned(),
                client_name: None,
                requested_access: "instance_admin_required".to_owned(),
                challenge_kind: "board".to_owned(),
                requested_agent_name: None,
                requested_agent_role: None,
                requested_company_id: Some(company.id),
                pending_key_hash: "admin-pending-key".to_owned(),
                pending_key_name: "cli-auth".to_owned(),
                expires_at: expires,
            })
            .await
            .unwrap();
        let challenge_id = challenge["id"].as_str().unwrap().parse().unwrap();
        let error = store
            .approve_cli_auth_challenge(
                challenge_id,
                &member.id.to_string(),
                "cli",
                "member-denied-key",
                expires,
                &stamp,
            )
            .await
            .unwrap_err();
        assert!(
            matches!(error, StoreError::Conflict(ref message) if message == "Instance admin required"),
            "{error}"
        );
        assert!(
            store
                .get_board_key_by_hash("member-denied-key")
                .await
                .unwrap()
                .is_none()
        );
        assert_eq!(
            store
                .get_cli_auth_challenge(challenge_id)
                .await
                .unwrap()
                .unwrap()["approvedAt"],
            Value::Null
        );

        store
            .approve_cli_auth_challenge(
                challenge_id,
                &admin.id.to_string(),
                "cli",
                "admin-key",
                expires,
                &stamp,
            )
            .await
            .unwrap();
        let key = store
            .get_board_key_by_hash("admin-key")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(key.user_id, admin.id);
        assert_eq!(key.company_id, None);
    });
}

#[test]
fn cli_auth_challenge_lifecycle_cas_and_board_access() {
    run(async {
        let store = Store::connect_memory().await.expect("memory");
        let company = make_company(&store, "A1").await;
        let approver = store
            .create_user("Approver", "approver@example.com", None)
            .await
            .expect("approver");
        let other_user = store
            .create_user("Other", "other@example.com", None)
            .await
            .expect("other user");
        store
            .ensure_membership(company.id, "user", &approver.id.to_string(), Some("owner"))
            .await
            .expect("membership");
        let expires = paperclip_domain::now() + time::Duration::minutes(10);
        let stamp = stamp_of(paperclip_domain::now());
        let challenge = store
            .create_cli_auth_challenge(NewCliAuthChallenge {
                secret_hash: "secret-hash-1".to_owned(),
                command: "paperclip login".to_owned(),
                client_name: Some("cli".to_owned()),
                requested_access: "board".to_owned(),
                challenge_kind: "board".to_owned(),
                requested_agent_name: None,
                requested_agent_role: None,
                requested_company_id: Some(company.id),
                pending_key_hash: "pending-hash-0".to_owned(),
                pending_key_name: "cli-auth".to_owned(),
                expires_at: expires,
            })
            .await
            .expect("create challenge");
        assert_eq!(challenge["approvedAt"], Value::Null);
        let challenge_id: Uuid =
            Uuid::parse_str(challenge["id"].as_str().expect("id")).expect("uuid");
        assert_eq!(
            store
                .get_cli_auth_challenge_by_secret_hash("secret-hash-1")
                .await
                .expect("by secret")
                .expect("row")["id"],
            challenge["id"]
        );
        assert!(
            store
                .get_cli_auth_challenge_by_secret_hash("wrong")
                .await
                .expect("wrong secret")
                .is_none()
        );
        // Approve mints the board key atomically.
        let approved = store
            .approve_cli_auth_challenge(
                challenge_id,
                &approver.id.to_string(),
                "cli-auth key",
                "minted-hash-1",
                expires,
                &stamp,
            )
            .await
            .expect("approve");
        assert_eq!(approved["approvedByUserId"], json!(approver.id.to_string()));
        assert_eq!(approved["approvedAt"], json!(stamp));
        assert_eq!(approved["pendingKeyHash"], json!("minted-hash-1"));
        let key_id = approved["boardApiKeyId"]
            .as_str()
            .expect("key id")
            .to_owned();
        assert!(!key_id.is_empty());
        let key_row = store
            .get_board_key_by_hash("minted-hash-1")
            .await
            .expect("key by hash")
            .expect("live key");
        assert_eq!(key_row.user_id, approver.id);
        assert_eq!(key_row.company_id, Some(company.id));
        // Same-user replay: same key id, no second key.
        let replay = store
            .approve_cli_auth_challenge(
                challenge_id,
                &approver.id.to_string(),
                "cli-auth key",
                "minted-hash-2",
                expires,
                &stamp,
            )
            .await
            .expect("approve replay");
        assert_eq!(replay["boardApiKeyId"], json!(key_id));
        assert_eq!(
            store
                .list_board_keys(Some(approver.id), None, false)
                .await
                .expect("keys")
                .len(),
            1
        );
        // Other-user approve conflicts; non-uuid approver refuses.
        let conflict = store
            .approve_cli_auth_challenge(
                challenge_id,
                &other_user.id.to_string(),
                "cli-auth key",
                "minted-hash-3",
                expires,
                &stamp,
            )
            .await
            .expect_err("other approver");
        assert!(matches!(conflict, StoreError::Conflict(_)), "{conflict:?}");
        let bad_approver = store
            .approve_cli_auth_challenge(challenge_id, "local-board", "k", "h", expires, &stamp)
            .await
            .expect_err("non-uuid approver");
        assert!(
            matches!(bad_approver, StoreError::InvalidData(_, _)),
            "{bad_approver:?}"
        );
        // Cancel blocks later approval (status echo, no mint).
        let second = store
            .create_cli_auth_challenge(NewCliAuthChallenge {
                secret_hash: "secret-hash-2".to_owned(),
                command: "paperclip login".to_owned(),
                client_name: None,
                requested_access: "board".to_owned(),
                challenge_kind: "board".to_owned(),
                requested_agent_name: None,
                requested_agent_role: None,
                requested_company_id: None,
                pending_key_hash: "pending-hash-2".to_owned(),
                pending_key_name: "cli-auth".to_owned(),
                expires_at: expires,
            })
            .await
            .expect("second challenge");
        let second_id: Uuid = Uuid::parse_str(second["id"].as_str().expect("id")).expect("uuid");
        let cancelled = store
            .cancel_cli_auth_challenge(second_id, &stamp)
            .await
            .expect("cancel")
            .expect("row");
        assert_eq!(cancelled["cancelledAt"], json!(stamp));
        let after_cancel = store
            .approve_cli_auth_challenge(
                second_id,
                &approver.id.to_string(),
                "cli-auth key",
                "minted-hash-9",
                expires,
                &stamp,
            )
            .await
            .expect("approve after cancel echoes");
        assert_eq!(after_cancel["approvedAt"], Value::Null);
        assert_eq!(after_cancel["boardApiKeyId"], Value::Null);
        // Expired challenge echoes unchanged.
        let third = store
            .create_cli_auth_challenge(NewCliAuthChallenge {
                secret_hash: "secret-hash-3".to_owned(),
                command: "paperclip login".to_owned(),
                client_name: None,
                requested_access: "board".to_owned(),
                challenge_kind: "board".to_owned(),
                requested_agent_name: None,
                requested_agent_role: None,
                requested_company_id: None,
                pending_key_hash: "pending-hash-3".to_owned(),
                pending_key_name: "cli-auth".to_owned(),
                expires_at: paperclip_domain::now() - time::Duration::minutes(1),
            })
            .await
            .expect("third challenge");
        let third_id: Uuid = Uuid::parse_str(third["id"].as_str().expect("id")).expect("uuid");
        let expired_echo = store
            .approve_cli_auth_challenge(
                third_id,
                &approver.id.to_string(),
                "cli-auth key",
                "minted-hash-8",
                expires,
                &stamp,
            )
            .await
            .expect("expired echo");
        assert_eq!(expired_echo["approvedAt"], Value::Null);
        assert_eq!(
            store
                .list_board_keys(Some(approver.id), None, false)
                .await
                .expect("keys after echoes")
                .len(),
            1
        );
        // Challenge creation records unverified organization intent.
        let requested_company_id = Uuid::now_v7();
        let ghost = store
            .create_cli_auth_challenge(NewCliAuthChallenge {
                secret_hash: "secret-hash-4".to_owned(),
                command: "paperclip login".to_owned(),
                client_name: None,
                requested_access: "board".to_owned(),
                challenge_kind: "board".to_owned(),
                requested_agent_name: None,
                requested_agent_role: None,
                requested_company_id: Some(requested_company_id),
                pending_key_hash: "pending-hash-4".to_owned(),
                pending_key_name: "cli-auth".to_owned(),
                expires_at: expires,
            })
            .await
            .expect("unverified organization intent is accepted");
        assert_eq!(ghost["requestedCompanyId"], json!(requested_company_id));
        assert_eq!(ghost["approvedAt"], Value::Null);
        let ghost_id = ghost["id"].as_str().unwrap().parse().unwrap();
        let error = store
            .approve_cli_auth_challenge(
                ghost_id,
                &approver.id.to_string(),
                "unused",
                "unapproved-key",
                expires,
                &stamp,
            )
            .await
            .expect_err("organization access must be verified before minting");
        assert!(matches!(error, StoreError::Conflict(_)), "{error}");
        assert!(
            store
                .get_board_key_by_hash("unapproved-key")
                .await
                .unwrap()
                .is_none()
        );
        // Board-access snapshot.
        let access = store
            .resolve_board_access(approver.id)
            .await
            .expect("board access");
        assert_eq!(access["isInstanceAdmin"], json!(false));
        assert_eq!(access["companyIds"], json!([company.id.to_string()]));
        assert_eq!(
            access["memberships"].as_array().expect("memberships").len(),
            1
        );
        let missing_user = store
            .resolve_board_access(Uuid::now_v7())
            .await
            .expect_err("missing user");
        assert!(
            matches!(missing_user, StoreError::NotFound(_)),
            "{missing_user:?}"
        );
        assert!(
            store
                .get_cli_auth_challenge(Uuid::now_v7())
                .await
                .expect("absent challenge")
                .is_none()
        );
        assert!(
            store
                .cancel_cli_auth_challenge(Uuid::now_v7(), &stamp)
                .await
                .expect("cancel absent")
                .is_none()
        );
        let absent_approve = store
            .approve_cli_auth_challenge(
                Uuid::now_v7(),
                &approver.id.to_string(),
                "k",
                "h",
                expires,
                &stamp,
            )
            .await
            .expect_err("approve absent");
        assert!(
            matches!(absent_approve, StoreError::NotFound(_)),
            "{absent_approve:?}"
        );
    });
}

// -- T5 resolve_blocker ----------------------------------------------------

async fn make_decision(
    store: &Store,
    company_id: Uuid,
    agent_id: Uuid,
    issue_id: Uuid,
    run_id: Uuid,
    targets: &[Uuid],
) -> Uuid {
    let decision = store
        .create_decision(
            paperclip_domain::new_id(),
            company_id,
            None,
            agent_id,
            issue_id,
            run_id,
            Some("rule-1"),
            "Choose",
            "body",
            &json!([{ "id": "approve", "label": "Approve", "effects": [] }]),
            None,
            "2999-01-01T00:00:00Z",
            None,
            "decision-spec-v1.deadbeef",
            &json!({}),
            "none",
            &json!({ "source": "test" }),
            targets,
        )
        .await
        .expect("create decision");
    Uuid::parse_str(decision["id"].as_str().expect("id")).expect("uuid")
}

async fn incoming_blockers(
    store: &Store,
    company_id: Uuid,
    target: Uuid,
) -> Vec<(String, Option<String>, Option<String>)> {
    let rows = sqlx::query(
        "SELECT issue_id, created_by_agent_id, created_by_user_id FROM issue_relations \
         WHERE company_id = ? AND related_issue_id = ? AND type = 'blocks' \
         ORDER BY issue_id ASC",
    )
    .bind(company_id.to_string())
    .bind(target.to_string())
    .fetch_all(store.pool())
    .await
    .expect("incoming blockers");
    rows.iter()
        .map(|row| {
            (
                row.try_get::<String, _>("issue_id").expect("issue_id"),
                row.try_get::<Option<String>, _>("created_by_agent_id")
                    .expect("agent"),
                row.try_get::<Option<String>, _>("created_by_user_id")
                    .expect("user"),
            )
        })
        .collect()
}

#[test]
fn resolve_blocker_effect_subset_stale_missing_and_replay() {
    run(async {
        let store = Store::connect_memory().await.expect("memory");
        let company = make_company(&store, "B1").await;
        let other_company = make_company(&store, "B2").await;
        let agent = make_agent(&store, company.id, "Decider").await;
        let origin = make_issue(&store, company.id, "Origin", Some(agent.id)).await;
        let target = make_issue(&store, company.id, "Blocked target", Some(agent.id)).await;
        let blocker_one = make_issue(&store, company.id, "Blocker one", Some(agent.id)).await;
        let blocker_two = make_issue(&store, company.id, "Blocker two", Some(agent.id)).await;
        let foreign = make_issue(&store, other_company.id, "Foreign", None).await;
        let run_id = seed_run(&store, company.id, agent.id, Some(origin.id), STAMP).await;
        let decision_id = make_decision(
            &store,
            company.id,
            agent.id,
            origin.id,
            run_id,
            &[target.id],
        )
        .await;
        store
            .claim_decision_decide(
                decision_id,
                "approve",
                &json!({}),
                "user-1",
                Some("decide-rb-1"),
                false,
                None,
                &json!({ "source": "test" }),
            )
            .await
            .expect("claim decide");
        seed_relation(&store, company.id, blocker_one.id, target.id).await;
        seed_relation(&store, company.id, blocker_two.id, target.id).await;
        let details = json!({ "source": "test" });
        // Subset removal incl. an absent (foreign) id: verbatim result,
        // remaining edge reinserted with decided_by stamp.
        let executed = store
            .execute_decision_resolve_blocker_effect(
                decision_id,
                0,
                company.id,
                target.id,
                &[blocker_one.id, foreign.id],
                "user-9",
                run_id,
                None,
                &details,
            )
            .await
            .expect("resolve blocker");
        assert_eq!(executed["status"], json!("executed"));
        assert_eq!(executed["effectType"], json!("resolve_blocker"));
        assert_eq!(
            executed["result"]["removedBlockedByIssueIds"],
            json!([blocker_one.id.to_string(), foreign.id.to_string()])
        );
        let remaining = incoming_blockers(&store, company.id, target.id).await;
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].0, blocker_two.id.to_string());
        assert_eq!(remaining[0].1, None);
        assert_eq!(remaining[0].2.as_deref(), Some("user-9"));
        // Claim-once replay: same index returns the terminal row and
        // does not re-apply a different removal list.
        let replay = store
            .execute_decision_resolve_blocker_effect(
                decision_id,
                0,
                company.id,
                target.id,
                &[blocker_two.id],
                "user-9",
                run_id,
                None,
                &details,
            )
            .await
            .expect("replay");
        assert_eq!(replay["status"], json!("executed"));
        assert_eq!(replay["id"], executed["id"]);
        assert_eq!(
            incoming_blockers(&store, company.id, target.id).await.len(),
            1
        );
        // Strict-stale expected stamp: skipped, relations untouched.
        let skipped = store
            .execute_decision_resolve_blocker_effect(
                decision_id,
                1,
                company.id,
                target.id,
                &[blocker_two.id],
                "user-9",
                run_id,
                Some("2000-01-01T00:00:00Z"),
                &details,
            )
            .await
            .expect("stale skip");
        assert_eq!(skipped["status"], json!("skipped"));
        assert_eq!(skipped["error"], json!("target_changed"));
        assert_eq!(
            incoming_blockers(&store, company.id, target.id).await.len(),
            1
        );
        // Missing target: failed/invalid_effect_reference.
        let failed = store
            .execute_decision_resolve_blocker_effect(
                decision_id,
                2,
                company.id,
                Uuid::now_v7(),
                &[blocker_two.id],
                "user-9",
                run_id,
                None,
                &details,
            )
            .await
            .expect("missing target");
        assert_eq!(failed["status"], json!("failed"));
        assert_eq!(failed["error"], json!("invalid_effect_reference"));
        // Remove-all on a fresh index empties the incoming set.
        let cleared = store
            .execute_decision_resolve_blocker_effect(
                decision_id,
                3,
                company.id,
                target.id,
                &[blocker_two.id],
                "user-9",
                run_id,
                None,
                &details,
            )
            .await
            .expect("remove all");
        assert_eq!(cleared["status"], json!("executed"));
        assert_eq!(
            incoming_blockers(&store, company.id, target.id).await.len(),
            0
        );
        // Missing decision -> NotFound.
        let missing_decision = store
            .execute_decision_resolve_blocker_effect(
                Uuid::now_v7(),
                0,
                company.id,
                target.id,
                &[],
                "user-9",
                run_id,
                None,
                &details,
            )
            .await
            .expect_err("missing decision");
        assert!(
            matches!(missing_decision, StoreError::NotFound(_)),
            "{missing_decision:?}"
        );
    });
}

// -- run-identity step 2: identity contexts ----------------------------

#[test]
fn run_identity_context_append_dedupes_revisions_and_activates() {
    run(async {
        let store = Store::connect_memory().await.expect("memory");
        let company = make_company(&store, "RI1").await;
        let agent = make_agent(&store, company.id, "Worker").await;
        let run_id = seed_run(&store, company.id, agent.id, None, STAMP)
            .await
            .to_string();

        let first = store
            .insert_run_identity_context(
                company.id,
                &run_id,
                Some("user-1"),
                None,
                None,
                "manual_user_wake",
                "dispatch",
                "accepted",
                None,
            )
            .await
            .expect("insert first");
        assert_eq!(first.revision, 1);
        assert_eq!(first.status, "accepted");
        assert!(first.accepted_at.is_some());
        assert_eq!(first.responsible_user_id.as_deref(), Some("user-1"));

        // Dedupe: same (run, correlation) returns the existing row
        // unchanged (no re-activation, no new revision).
        let replay = store
            .insert_run_identity_context(
                company.id,
                &run_id,
                Some("user-2"),
                None,
                None,
                "manual_user_wake",
                "dispatch",
                "accepted",
                None,
            )
            .await
            .expect("dedupe replay");
        assert_eq!(replay.id, first.id);
        assert_eq!(replay.responsible_user_id.as_deref(), Some("user-1"));

        // Second correlation: revision 2, run re-stamped.
        let second = store
            .insert_run_identity_context(
                company.id,
                &run_id,
                Some("user-2"),
                Some("11111111-1111-1111-1111-111111111111"),
                Some(&first.id),
                "queued_comment_interrupt",
                "message:22222222-2222-2222-2222-222222222222",
                "accepted",
                None,
            )
            .await
            .expect("insert second");
        assert_eq!(second.revision, 2);

        let listed = store
            .list_run_identity_contexts(company.id, &run_id)
            .await
            .expect("list");
        assert_eq!(listed.len(), 2);
        assert_eq!(listed[0].id, first.id);
        assert_eq!(listed[1].id, second.id);

        let active = store
            .get_active_run_identity_context(company.id, &run_id)
            .await
            .expect("active")
            .expect("active row");
        assert_eq!(active.id, second.id);

        // Projection stamp on the run row itself.
        let run_row = sqlx::query(
            "SELECT responsible_user_id, active_identity_context_id \
             FROM heartbeat_runs WHERE id = ?",
        )
        .bind(&run_id)
        .fetch_one(store.pool())
        .await
        .expect("run row");
        assert_eq!(
            run_row
                .try_get::<Option<String>, _>("responsible_user_id")
                .expect("responsible"),
            Some("user-2".to_owned())
        );
        assert_eq!(
            run_row
                .try_get::<Option<String>, _>("active_identity_context_id")
                .expect("active pointer"),
            Some(second.id.clone())
        );

        let fetched = store
            .get_run_identity_context(company.id, &first.id)
            .await
            .expect("get")
            .expect("row");
        assert_eq!(fetched.correlation_id, "dispatch");
        assert!(
            store
                .get_run_identity_context(company.id, "no-such-context")
                .await
                .expect("get missing")
                .is_none()
        );
    });
}

#[test]
fn run_identity_context_pending_never_activates() {
    run(async {
        let store = Store::connect_memory().await.expect("memory");
        let company = make_company(&store, "RI2").await;
        let agent = make_agent(&store, company.id, "Worker").await;
        let run_id = seed_run(&store, company.id, agent.id, None, STAMP)
            .await
            .to_string();

        let pending = store
            .insert_run_identity_context(
                company.id,
                &run_id,
                Some("user-1"),
                None,
                None,
                "steering",
                "steering:1",
                "pending",
                None,
            )
            .await
            .expect("insert pending");
        assert_eq!(pending.revision, 1);
        assert_eq!(pending.accepted_at, None);
        assert!(
            store
                .get_active_run_identity_context(company.id, &run_id)
                .await
                .expect("active")
                .is_none()
        );

        // Manual activation stamps the run (step-3 entry point).
        store
            .activate_run_identity_context(company.id, &run_id, &pending.id, Some("user-1"))
            .await
            .expect("activate");
        let active = store
            .get_active_run_identity_context(company.id, &run_id)
            .await
            .expect("active")
            .expect("active row");
        assert_eq!(active.id, pending.id);

        // Unknown run / context are NotFound.
        let missing_run: StoreError = store
            .activate_run_identity_context(company.id, "no-such-run", &pending.id, Some("user-1"))
            .await
            .expect_err("missing run");
        assert!(
            matches!(missing_run, StoreError::NotFound(_)),
            "{missing_run:?}"
        );
        let missing_ctx: StoreError = store
            .activate_run_identity_context(company.id, &run_id, "no-such-context", None)
            .await
            .expect_err("missing context");
        assert!(
            matches!(missing_ctx, StoreError::NotFound(_)),
            "{missing_ctx:?}"
        );
    });
}

#[test]
fn run_identity_context_interaction_stamp_and_company_scope() {
    run(async {
        let store = Store::connect_memory().await.expect("memory");
        let company = make_company(&store, "RI3").await;
        let other = make_company(&store, "RI4").await;
        let agent = make_agent(&store, company.id, "Worker").await;
        let issue = make_issue(&store, company.id, "Linked", Some(agent.id)).await;
        let run_id = seed_run(&store, company.id, agent.id, Some(issue.id), STAMP)
            .await
            .to_string();
        let ctx = store
            .insert_run_identity_context(
                company.id,
                &run_id,
                Some("user-1"),
                None,
                None,
                "manual_user_wake",
                "dispatch",
                "accepted",
                None,
            )
            .await
            .expect("insert");
        let interaction_id = seed_interaction(
            &store,
            company.id,
            issue.id,
            "request_item_verdicts",
            "pending",
            &json!({ "version": 1 }),
        )
        .await;
        store
            .set_interaction_source_identity(company.id, &interaction_id.to_string(), &ctx.id)
            .await
            .expect("stamp interaction");
        let row = sqlx::query(
            "SELECT source_identity_context_id FROM issue_thread_interactions \
             WHERE id = ?",
        )
        .bind(interaction_id.to_string())
        .fetch_one(store.pool())
        .await
        .expect("interaction row");
        assert_eq!(
            row.try_get::<Option<String>, _>("source_identity_context_id")
                .expect("source identity"),
            Some(ctx.id.clone())
        );
        let missing: StoreError = store
            .set_interaction_source_identity(company.id, "no-such-interaction", &ctx.id)
            .await
            .expect_err("missing interaction");
        assert!(matches!(missing, StoreError::NotFound(_)), "{missing:?}");

        // Company scope: another company sees none of these rows
        // (the company FK itself is declared CASCADE in 0107, D20;
        // 0001-era children lack cascade so no delete leg here).
        assert!(
            store
                .get_run_identity_context(other.id, &ctx.id)
                .await
                .expect("cross-company get")
                .is_none()
        );
        assert!(
            store
                .list_run_identity_contexts(other.id, &run_id)
                .await
                .expect("cross-company list")
                .is_empty()
        );
        assert!(
            store
                .get_active_run_identity_context(other.id, &run_id)
                .await
                .expect("cross-company active")
                .is_none()
        );
    });
}

// -- run-identity step 3 S1: decide + enqueue seed --------------------

async fn identity_user(store: &Store, email: &str) -> Uuid {
    store
        .create_user(email, email, None)
        .await
        .expect("create user")
        .id
}

async fn identity_member(
    store: &Store,
    company_id: Uuid,
    user_id: Uuid,
    role: &str,
    status: &str,
    created_at: &str,
) {
    sqlx::query(
        "INSERT INTO company_memberships \
         (id, company_id, principal_type, principal_id, status, membership_role, created_at, updated_at) \
         VALUES (?, ?, 'user', ?, ?, ?, ?, ?)",
    )
    .bind(Uuid::now_v7().to_string())
    .bind(company_id.to_string())
    .bind(user_id.to_string())
    .bind(status)
    .bind(role)
    .bind(created_at)
    .bind(created_at)
    .execute(store.pool())
    .await
    .expect("insert membership");
}

async fn identity_seed(store: &Store, run_id: Uuid) -> Option<String> {
    let row = sqlx::query("SELECT responsible_user_id FROM heartbeat_runs WHERE id = ?")
        .bind(run_id.to_string())
        .fetch_one(store.pool())
        .await
        .expect("run row");
    row.try_get::<Option<String>, _>("responsible_user_id")
        .expect("seed column")
}

#[test]
fn run_identity_seed_manual_marker_agent_strip_and_replay() {
    run(async {
        let store = Store::connect_memory().await.expect("memory");
        let company = make_company(&store, "RI5").await;
        let agent = make_agent(&store, company.id, "Worker").await;
        let oldest = identity_user(&store, "oldest@example.com").await;
        let manual = identity_user(&store, "manual@example.com").await;
        identity_member(
            &store,
            company.id,
            oldest,
            "member",
            "active",
            "2026-01-01T00:00:00.000Z",
        )
        .await;
        identity_member(
            &store,
            company.id,
            manual,
            "member",
            "active",
            "2026-01-02T00:00:00.000Z",
        )
        .await;

        // Arm 1: board manual wake stamps the operator, not the
        // oldest member; the marker stays in the stored payload.
        let board_run = store
            .enqueue_wakeup(
                company.id,
                agent.id,
                None,
                "on_demand",
                None,
                &json!({ "manualUserWake": true }),
                None,
                Some("board"),
                Some(&manual.to_string()),
            )
            .await
            .expect("board manual enqueue");
        assert_eq!(
            identity_seed(&store, board_run.id).await.as_deref(),
            Some(manual.to_string().as_str())
        );
        let payload_row = sqlx::query("SELECT payload FROM agent_wakeup_requests WHERE run_id = ?")
            .bind(board_run.id.to_string())
            .fetch_one(store.pool())
            .await
            .expect("wake row");
        let stored: Value = serde_json::from_str(
            &payload_row
                .try_get::<String, _>("payload")
                .expect("payload"),
        )
        .expect("payload json");
        assert_eq!(stored["manualUserWake"], json!(true));

        // Agent actor: marker stripped, no manual arm; the oldest
        // active member fallback decides instead.
        let agent_run = store
            .enqueue_wakeup(
                company.id,
                agent.id,
                None,
                "on_demand",
                None,
                &json!({ "manualUserWake": true }),
                None,
                Some("agent"),
                Some(&agent.id.to_string()),
            )
            .await
            .expect("agent enqueue");
        assert_eq!(
            identity_seed(&store, agent_run.id).await.as_deref(),
            Some(oldest.to_string().as_str())
        );
        let payload_row = sqlx::query("SELECT payload FROM agent_wakeup_requests WHERE run_id = ?")
            .bind(agent_run.id.to_string())
            .fetch_one(store.pool())
            .await
            .expect("wake row");
        let stored: Value = serde_json::from_str(
            &payload_row
                .try_get::<String, _>("payload")
                .expect("payload"),
        )
        .expect("payload json");
        assert!(
            stored.get("manualUserWake").is_none(),
            "agent marker stripped: {stored}"
        );

        // Manual wakes are replay-exempt; keyed non-manual replays
        // still return the first run.
        let first = store
            .enqueue_wakeup(
                company.id,
                agent.id,
                None,
                "on_demand",
                None,
                &json!({ "manualUserWake": true }),
                Some("k-manual"),
                Some("board"),
                Some(&manual.to_string()),
            )
            .await
            .expect("manual keyed 1");
        let second = store
            .enqueue_wakeup(
                company.id,
                agent.id,
                None,
                "on_demand",
                None,
                &json!({ "manualUserWake": true }),
                Some("k-manual"),
                Some("board"),
                Some(&manual.to_string()),
            )
            .await
            .expect("manual keyed 2");
        assert_ne!(first.id, second.id);
        let plain_first = store
            .enqueue_wakeup(
                company.id,
                agent.id,
                None,
                "on_demand",
                None,
                &json!({}),
                Some("k-plain"),
                Some("board"),
                Some(&manual.to_string()),
            )
            .await
            .expect("plain keyed 1");
        let plain_second = store
            .enqueue_wakeup(
                company.id,
                agent.id,
                None,
                "on_demand",
                None,
                &json!({}),
                Some("k-plain"),
                Some("board"),
                Some(&manual.to_string()),
            )
            .await
            .expect("plain keyed 2");
        assert_eq!(plain_first.id, plain_second.id);
    });
}

#[test]
fn run_identity_seed_issue_parent_and_fallback_arms() {
    run(async {
        let store = Store::connect_memory().await.expect("memory");
        let company = make_company(&store, "RI6").await;
        let agent = make_agent(&store, company.id, "Worker").await;
        let member_old = identity_user(&store, "mold@example.com").await;
        let owner = identity_user(&store, "owner@example.com").await;
        let issue_resp = identity_user(&store, "iresp@example.com").await;
        let parent_resp = identity_user(&store, "presp@example.com").await;
        let default_resp = identity_user(&store, "def@example.com").await;
        let outsider = identity_user(&store, "out@example.com").await;
        identity_member(
            &store,
            company.id,
            member_old,
            "member",
            "active",
            "2025-12-31T00:00:00.000Z",
        )
        .await;
        identity_member(
            &store,
            company.id,
            owner,
            "owner",
            "active",
            "2026-01-01T00:00:00.000Z",
        )
        .await;
        identity_member(
            &store,
            company.id,
            issue_resp,
            "member",
            "active",
            "2026-01-02T00:00:00.000Z",
        )
        .await;
        identity_member(
            &store,
            company.id,
            parent_resp,
            "member",
            "active",
            "2026-01-03T00:00:00.000Z",
        )
        .await;
        identity_member(
            &store,
            company.id,
            default_resp,
            "member",
            "active",
            "2026-01-04T00:00:00.000Z",
        )
        .await;

        let parent = make_issue(&store, company.id, "Parent", Some(agent.id)).await;
        let child = make_issue(&store, company.id, "Child", Some(agent.id)).await;
        sqlx::query("UPDATE issues SET parent_id = ?, responsible_user_id = ? WHERE id = ?")
            .bind(parent.id.to_string())
            .bind(parent_resp.to_string())
            .bind(child.id.to_string())
            .execute(store.pool())
            .await
            .expect("parent link");
        sqlx::query("UPDATE issues SET responsible_user_id = ? WHERE id = ?")
            .bind(parent_resp.to_string())
            .bind(parent.id.to_string())
            .execute(store.pool())
            .await
            .expect("parent responsible");

        // Arm 7: child has no responsible -> parent's.
        let run1 = store
            .enqueue_wakeup(
                company.id,
                agent.id,
                Some(child.id),
                "on_demand",
                None,
                &json!({}),
                None,
                None,
                None,
            )
            .await
            .expect("enqueue child");
        assert_eq!(
            identity_seed(&store, run1.id).await.as_deref(),
            Some(parent_resp.to_string().as_str())
        );

        // Arm 6: issue responsible wins once set.
        sqlx::query("UPDATE issues SET responsible_user_id = ? WHERE id = ?")
            .bind(issue_resp.to_string())
            .bind(child.id.to_string())
            .execute(store.pool())
            .await
            .expect("child responsible");
        let run2 = store
            .enqueue_wakeup(
                company.id,
                agent.id,
                Some(child.id),
                "on_demand",
                None,
                &json!({}),
                None,
                None,
                None,
            )
            .await
            .expect("enqueue child 2");
        assert_eq!(
            identity_seed(&store, run2.id).await.as_deref(),
            Some(issue_resp.to_string().as_str())
        );

        // D42: a responsible who is not an active member falls
        // through to the parent arm instead of stamping.
        sqlx::query("UPDATE issues SET responsible_user_id = ? WHERE id = ?")
            .bind(outsider.to_string())
            .bind(child.id.to_string())
            .execute(store.pool())
            .await
            .expect("outsider responsible");
        let run3 = store
            .enqueue_wakeup(
                company.id,
                agent.id,
                Some(child.id),
                "on_demand",
                None,
                &json!({}),
                None,
                None,
                None,
            )
            .await
            .expect("enqueue child 3");
        assert_eq!(
            identity_seed(&store, run3.id).await.as_deref(),
            Some(parent_resp.to_string().as_str())
        );

        // Arm 9: company default beats the oldest owner.
        let bare = make_issue(&store, company.id, "Bare", Some(agent.id)).await;
        sqlx::query("UPDATE companies SET default_responsible_user_id = ? WHERE id = ?")
            .bind(default_resp.to_string())
            .bind(company.id.to_string())
            .execute(store.pool())
            .await
            .expect("company default");
        let run4 = store
            .enqueue_wakeup(
                company.id,
                agent.id,
                Some(bare.id),
                "on_demand",
                None,
                &json!({}),
                None,
                None,
                None,
            )
            .await
            .expect("enqueue bare");
        assert_eq!(
            identity_seed(&store, run4.id).await.as_deref(),
            Some(default_resp.to_string().as_str())
        );

        // Arm 10: with no default, the oldest active owner wins
        // over the older plain member.
        sqlx::query("UPDATE companies SET default_responsible_user_id = NULL WHERE id = ?")
            .bind(company.id.to_string())
            .execute(store.pool())
            .await
            .expect("clear default");
        let run5 = store
            .enqueue_wakeup(
                company.id,
                agent.id,
                Some(bare.id),
                "on_demand",
                None,
                &json!({}),
                None,
                None,
                None,
            )
            .await
            .expect("enqueue bare 2");
        assert_eq!(
            identity_seed(&store, run5.id).await.as_deref(),
            Some(owner.to_string().as_str())
        );

        // Arm 11: owner suspended -> oldest active member.
        sqlx::query("UPDATE company_memberships SET status = 'suspended' WHERE principal_id = ?")
            .bind(owner.to_string())
            .execute(store.pool())
            .await
            .expect("suspend owner");
        let run6 = store
            .enqueue_wakeup(
                company.id,
                agent.id,
                Some(bare.id),
                "on_demand",
                None,
                &json!({}),
                None,
                None,
                None,
            )
            .await
            .expect("enqueue bare 3");
        assert_eq!(
            identity_seed(&store, run6.id).await.as_deref(),
            Some(member_old.to_string().as_str())
        );
    });
}

#[test]
fn run_identity_seed_no_person_and_routine_fallthrough() {
    run(async {
        let store = Store::connect_memory().await.expect("memory");
        let company = make_company(&store, "RI7").await;
        let agent = make_agent(&store, company.id, "Worker").await;
        let issue = make_issue(&store, company.id, "Lonely", Some(agent.id)).await;
        sqlx::query("UPDATE issues SET responsible_user_id = 'local-board' WHERE id = ?")
            .bind(issue.id.to_string())
            .execute(store.pool())
            .await
            .expect("sentinel responsible");

        // D1 sentinel + no memberships anywhere: seed stays NULL.
        let run1 = store
            .enqueue_wakeup(
                company.id,
                agent.id,
                Some(issue.id),
                "on_demand",
                None,
                &json!({}),
                None,
                None,
                None,
            )
            .await
            .expect("enqueue lonely");
        assert_eq!(identity_seed(&store, run1.id).await, None);

        // D32: a routine wake has no routine arm in step 3; it
        // decides via the remaining arms (here: oldest member)
        // and creates NO identity row at enqueue (D31).
        let sole = identity_user(&store, "sole@example.com").await;
        identity_member(
            &store,
            company.id,
            sole,
            "member",
            "active",
            "2026-01-01T00:00:00.000Z",
        )
        .await;
        sqlx::query("UPDATE issues SET responsible_user_id = NULL WHERE id = ?")
            .bind(issue.id.to_string())
            .execute(store.pool())
            .await
            .expect("clear responsible");
        let routine_id = Uuid::now_v7();
        let run2 = store
            .enqueue_wakeup(
                company.id,
                agent.id,
                Some(issue.id),
                "routine",
                None,
                &json!({ "routineId": routine_id.to_string() }),
                None,
                None,
                None,
            )
            .await
            .expect("enqueue routine wake");
        assert_eq!(
            identity_seed(&store, run2.id).await.as_deref(),
            Some(sole.to_string().as_str())
        );
        assert!(
            store
                .list_run_identity_contexts(company.id, &run2.id.to_string())
                .await
                .expect("list after seed")
                .is_empty()
        );
    });
}

// -- run-identity step 3 S2: claim/checkout capture -------------------

#[test]
fn run_identity_claim_captures_dispatch_and_message_rows() {
    run(async {
        let store = Store::connect_memory().await.expect("memory");
        let company = make_company(&store, "RI8").await;
        let agent = make_agent(&store, company.id, "Worker").await;
        let issue_resp = identity_user(&store, "iresp2@example.com").await;
        let commenter = identity_user(&store, "commenter@example.com").await;
        identity_member(
            &store,
            company.id,
            issue_resp,
            "member",
            "active",
            "2026-01-01T00:00:00.000Z",
        )
        .await;
        identity_member(
            &store,
            company.id,
            commenter,
            "member",
            "active",
            "2026-01-02T00:00:00.000Z",
        )
        .await;
        let issue = make_issue(&store, company.id, "Arms", Some(agent.id)).await;
        sqlx::query("UPDATE issues SET responsible_user_id = ? WHERE id = ?")
            .bind(issue_resp.to_string())
            .bind(issue.id.to_string())
            .execute(store.pool())
            .await
            .expect("issue responsible");

        let enqueued = store
            .enqueue_wakeup(
                company.id,
                agent.id,
                Some(issue.id),
                "on_demand",
                None,
                &json!({}),
                None,
                None,
                None,
            )
            .await
            .expect("enqueue");
        // Seed only at enqueue (arm 6); no rows until claim (D31).
        assert_eq!(
            identity_seed(&store, enqueued.id).await.as_deref(),
            Some(issue_resp.to_string().as_str())
        );
        assert!(
            store
                .list_run_identity_contexts(company.id, &enqueued.id.to_string())
                .await
                .expect("list pre-claim")
                .is_empty()
        );

        // A verified-style wake comment joins the run's queue.
        let comment_id = seed_comment(
            &store,
            company.id,
            issue.id,
            None,
            Some(&commenter.to_string()),
            "please look",
            STAMP,
        )
        .await;
        let wake_row = sqlx::query("SELECT wakeup_request_id FROM heartbeat_runs WHERE id = ?")
            .bind(enqueued.id.to_string())
            .fetch_one(store.pool())
            .await
            .expect("run row");
        let wake_id: String = wake_row.try_get("wakeup_request_id").expect("wake id");
        sqlx::query(
            "INSERT INTO queued_comments (company_id, issue_id, queue_id, comment_id, position, created_at) \
             VALUES (?, ?, ?, ?, 0, ?)",
        )
        .bind(company.id.to_string())
        .bind(issue.id.to_string())
        .bind(&wake_id)
        .bind(comment_id.to_string())
        .bind(STAMP)
        .execute(store.pool())
        .await
        .expect("queue row");

        let claimed = store
            .claim_next_run(agent.id)
            .await
            .expect("claim")
            .expect("claimed run");
        assert_eq!(claimed.id, enqueued.id);

        // Arm 2 beats the seed (arm 5/6): dispatch = last commenter,
        // then the per-comment instruction row (TS initialize).
        let contexts = store
            .list_run_identity_contexts(company.id, &enqueued.id.to_string())
            .await
            .expect("list");
        assert_eq!(contexts.len(), 2);
        assert_eq!(contexts[0].cause, "queued_comment_interrupt");
        assert_eq!(contexts[0].correlation_id, "dispatch");
        assert_eq!(contexts[0].revision, 1);
        assert_eq!(
            contexts[0].responsible_user_id.as_deref(),
            Some(commenter.to_string().as_str())
        );
        assert_eq!(contexts[1].cause, "instruction");
        assert_eq!(contexts[1].correlation_id, format!("message:{comment_id}"));
        assert_eq!(
            contexts[1].message_id.as_deref(),
            Some(comment_id.to_string().as_str())
        );
        assert_eq!(
            contexts[1].parent_context_id.as_deref(),
            Some(contexts[0].id.as_str())
        );
        assert_eq!(
            contexts[1].responsible_user_id.as_deref(),
            Some(commenter.to_string().as_str())
        );

        // Last accepted append ends active and stamps the run.
        let active = store
            .get_active_run_identity_context(company.id, &enqueued.id.to_string())
            .await
            .expect("active")
            .expect("active row");
        assert_eq!(active.id, contexts[1].id);
        assert_eq!(
            identity_seed(&store, enqueued.id).await.as_deref(),
            Some(commenter.to_string().as_str())
        );
    });
}

#[test]
fn run_identity_claim_manual_cause_and_pre0107_queued_run() {
    run(async {
        let store = Store::connect_memory().await.expect("memory");
        let company = make_company(&store, "RI9").await;
        let agent = make_agent(&store, company.id, "Worker").await;
        let operator = identity_user(&store, "operator@example.com").await;
        let issue_resp = identity_user(&store, "iresp3@example.com").await;
        identity_member(
            &store,
            company.id,
            operator,
            "member",
            "active",
            "2026-01-01T00:00:00.000Z",
        )
        .await;
        identity_member(
            &store,
            company.id,
            issue_resp,
            "member",
            "active",
            "2026-01-02T00:00:00.000Z",
        )
        .await;

        // Manual wake: dispatch cause is manual_user_wake (arm 1).
        let manual_run = store
            .enqueue_wakeup(
                company.id,
                agent.id,
                None,
                "on_demand",
                None,
                &json!({ "manualUserWake": true }),
                None,
                Some("board"),
                Some(&operator.to_string()),
            )
            .await
            .expect("manual enqueue");
        store
            .claim_next_run(agent.id)
            .await
            .expect("claim manual")
            .expect("claimed");
        let contexts = store
            .list_run_identity_contexts(company.id, &manual_run.id.to_string())
            .await
            .expect("list");
        assert_eq!(contexts.len(), 1);
        assert_eq!(contexts[0].cause, "manual_user_wake");
        assert_eq!(
            contexts[0].responsible_user_id.as_deref(),
            Some(operator.to_string().as_str())
        );

        // Pre-0107 queued run (raw INSERT, no wake row, NULL
        // responsible): first claim captures rev 1 (D34).
        let issue = make_issue(&store, company.id, "Legacy", Some(agent.id)).await;
        sqlx::query("UPDATE issues SET responsible_user_id = ? WHERE id = ?")
            .bind(issue_resp.to_string())
            .bind(issue.id.to_string())
            .execute(store.pool())
            .await
            .expect("issue responsible");
        let legacy_id = Uuid::now_v7();
        let legacy_wake = Uuid::now_v7();
        sqlx::query(
            "INSERT INTO agent_wakeup_requests (id, company_id, agent_id, source, status, run_id, requested_at, created_at, updated_at) \
             VALUES (?, ?, ?, 'on_demand', 'queued', ?, ?, ?, ?)",
        )
        .bind(legacy_wake.to_string())
        .bind(company.id.to_string())
        .bind(agent.id.to_string())
        .bind(legacy_id.to_string())
        .bind(STAMP)
        .bind(STAMP)
        .bind(STAMP)
        .execute(store.pool())
        .await
        .expect("legacy wake row");
        sqlx::query(
            "INSERT INTO heartbeat_runs (id, company_id, agent_id, scope_kind, issue_id, status, wakeup_request_id, context_snapshot, created_at, updated_at) \
             VALUES (?, ?, ?, 'issue', ?, 'queued', ?, '{}', ?, ?)",
        )
        .bind(legacy_id.to_string())
        .bind(company.id.to_string())
        .bind(agent.id.to_string())
        .bind(issue.id.to_string())
        .bind(legacy_wake.to_string())
        .bind(STAMP)
        .bind(STAMP)
        .execute(store.pool())
        .await
        .expect("legacy queued run");
        store
            .claim_next_run(agent.id)
            .await
            .expect("claim legacy")
            .expect("claimed legacy");
        let contexts = store
            .list_run_identity_contexts(company.id, &legacy_id.to_string())
            .await
            .expect("list legacy");
        assert_eq!(contexts.len(), 1);
        assert_eq!(contexts[0].revision, 1);
        assert_eq!(contexts[0].cause, "dispatch");
        assert_eq!(
            contexts[0].responsible_user_id.as_deref(),
            Some(issue_resp.to_string().as_str())
        );
    });
}

#[test]
fn run_identity_checkout_captures_and_replay_stays_single() {
    run(async {
        let store = Store::connect_memory().await.expect("memory");
        let company = make_company(&store, "R10").await;
        let agent = make_agent(&store, company.id, "Worker").await;
        let issue_resp = identity_user(&store, "iresp4@example.com").await;
        identity_member(
            &store,
            company.id,
            issue_resp,
            "member",
            "active",
            "2026-01-01T00:00:00.000Z",
        )
        .await;
        let issue = make_issue(&store, company.id, "Checkout", Some(agent.id)).await;
        sqlx::query("UPDATE issues SET responsible_user_id = ? WHERE id = ?")
            .bind(issue_resp.to_string())
            .bind(issue.id.to_string())
            .execute(store.pool())
            .await
            .expect("issue responsible");

        let (run, _issue) = store
            .enqueue_and_checkout(
                company.id,
                agent.id,
                issue.id,
                "checkout",
                None,
                &json!({}),
                Some("k-co"),
                None,
                None,
            )
            .await
            .expect("checkout enqueue");
        let contexts = store
            .list_run_identity_contexts(company.id, &run.id.to_string())
            .await
            .expect("list");
        assert_eq!(contexts.len(), 1);
        assert_eq!(
            contexts[0].responsible_user_id.as_deref(),
            Some(issue_resp.to_string().as_str())
        );

        // Keyed replay returns the same run; capture stays a
        // single-revision no-op (active row exists, D31).
        let (replayed, _issue) = store
            .enqueue_and_checkout(
                company.id,
                agent.id,
                issue.id,
                "checkout",
                None,
                &json!({}),
                Some("k-co"),
                None,
                None,
            )
            .await
            .expect("checkout replay");
        assert_eq!(replayed.id, run.id);
        let contexts = store
            .list_run_identity_contexts(company.id, &run.id.to_string())
            .await
            .expect("list after replay");
        assert_eq!(contexts.len(), 1);
    });
}

// -- run-identity step 3 S3: frozen arms ------------------------------

#[test]
fn run_identity_projections_and_frozen_arms() {
    run(async {
        let store = Store::connect_memory().await.expect("memory");
        let company = make_company(&store, "R11").await;
        let agent = make_agent(&store, company.id, "Worker").await;
        let operator = identity_user(&store, "op3@example.com").await;
        identity_member(
            &store,
            company.id,
            operator,
            "member",
            "active",
            "2026-01-01T00:00:00.000Z",
        )
        .await;
        let enqueued = store
            .enqueue_wakeup(
                company.id,
                agent.id,
                None,
                "on_demand",
                None,
                &json!({ "manualUserWake": true }),
                None,
                Some("board"),
                Some(&operator.to_string()),
            )
            .await
            .expect("enqueue");
        let claimed = store
            .claim_next_run(agent.id)
            .await
            .expect("claim")
            .expect("claimed");
        assert_eq!(claimed.id, enqueued.id);

        // D36: domain projection carries the stamp after capture.
        assert_eq!(
            claimed.responsible_user_id.as_deref(),
            Some(operator.to_string().as_str())
        );
        let contexts = store
            .list_run_identity_contexts(company.id, &enqueued.id.to_string())
            .await
            .expect("list");
        assert_eq!(contexts.len(), 1);
        assert_eq!(
            claimed.active_identity_context_id.as_deref(),
            Some(contexts[0].id.as_str())
        );

        // D37: github stays NULL on step-3 writers.
        assert_eq!(contexts[0].github, None);

        // D38: no continuation/origin identity columns were added.
        let cols: Vec<String> = sqlx::query_scalar("SELECT name FROM pragma_table_info('issues')")
            .fetch_all(store.pool())
            .await
            .expect("issue columns");
        assert!(
            !cols.iter().any(|c| c == "continuation_identity_context_id"),
            "continuation column absent"
        );
        assert!(
            !cols.iter().any(|c| c == "origin_identity_context_id"),
            "origin column absent"
        );

        // D36: interaction projection carries the source identity
        // key (NULL until stamped) without breaking older rows.
        let issue = make_issue(&store, company.id, "Stamped", Some(agent.id)).await;
        let interaction_id = seed_interaction(
            &store,
            company.id,
            issue.id,
            "request_item_verdicts",
            "pending",
            &json!({ "version": 1 }),
        )
        .await;
        store
            .set_interaction_source_identity(
                company.id,
                &interaction_id.to_string(),
                &contexts[0].id,
            )
            .await
            .expect("stamp");
    });
}

// -- run-identity step 4 S1: revision pick + routine_run capture ------

async fn identity_routine(store: &Store, company_id: Uuid, title: &str) -> Uuid {
    let value = store
        .create_routine(company_id, title, None, None, None, IssuePriority::Medium)
        .await
        .expect("create routine");
    Uuid::parse_str(value["id"].as_str().expect("routine id")).expect("uuid")
}

async fn identity_revision(
    store: &Store,
    company_id: Uuid,
    routine_id: Uuid,
    number: i64,
    responsible: Option<Uuid>,
) -> Uuid {
    let id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO routine_revisions \
         (id, company_id, routine_id, revision_number, title, description, snapshot, responsible_user_id, created_at) \
         VALUES (?, ?, ?, ?, 't', 'd', '{}', ?, ?) \
         ON CONFLICT (routine_id, revision_number) DO UPDATE SET \
           id = excluded.id, responsible_user_id = excluded.responsible_user_id",
    )
    .bind(id.to_string())
    .bind(company_id.to_string())
    .bind(routine_id.to_string())
    .bind(number)
    .bind(responsible.map(|u| u.to_string()))
    .bind(STAMP)
    .execute(store.pool())
    .await
    .expect("insert revision");
    id
}

async fn identity_routine_run_row(store: &Store, run_id: Uuid) -> (Option<String>, Option<String>) {
    let row = sqlx::query(
        "SELECT responsible_user_id, routine_revision_id FROM routine_runs WHERE id = ?",
    )
    .bind(run_id.to_string())
    .fetch_one(store.pool())
    .await
    .expect("routine run row");
    (
        row.try_get::<Option<String>, _>("responsible_user_id")
            .expect("responsible"),
        row.try_get::<Option<String>, _>("routine_revision_id")
            .expect("revision"),
    )
}

#[test]
fn run_identity_routine_revision_pick_and_capture() {
    run(async {
        let store = Store::connect_memory().await.expect("memory");
        let company = make_company(&store, "R12").await;
        let other_company = make_company(&store, "R13").await;
        let r_old = identity_user(&store, "rold@example.com").await;
        let r_new = identity_user(&store, "rnew@example.com").await;
        let r_live = identity_user(&store, "rlive@example.com").await;
        let routine_id = identity_routine(&store, company.id, "Nightly").await;
        let bare_routine = identity_routine(&store, company.id, "Bare").await;
        sqlx::query("UPDATE routines SET responsible_user_id = ? WHERE id = ?")
            .bind(r_live.to_string())
            .bind(routine_id.to_string())
            .execute(store.pool())
            .await
            .expect("live responsible");
        let rev1 = identity_revision(&store, company.id, routine_id, 1, Some(r_old)).await;
        let rev2 = identity_revision(&store, company.id, routine_id, 2, Some(r_new)).await;
        // A revision under another routine/company must not leak.
        identity_revision(&store, other_company.id, routine_id, 9, Some(r_old)).await;

        // A routine from before there was a history.
        sqlx::query("DELETE FROM routine_revisions WHERE routine_id = ?")
            .bind(bare_routine.to_string())
            .execute(store.pool())
            .await
            .expect("no history");

        // D44: latest pick is company+routine scoped, max number.
        assert_eq!(
            store
                .latest_routine_revision_id(company.id, routine_id)
                .await
                .expect("latest"),
            Some(rev2)
        );
        assert_eq!(
            store
                .latest_routine_revision_id(company.id, bare_routine)
                .await
                .expect("bare latest"),
            None
        );
        assert_eq!(
            store
                .latest_routine_revision_id(other_company.id, bare_routine)
                .await
                .expect("cross latest"),
            None
        );

        // D45: insert freezes revision + revision responsible.
        let run_new = store
            .insert_routine_run(
                company.id,
                routine_id,
                None,
                "manual",
                None,
                "issue_created",
                None,
                Some(rev2),
            )
            .await
            .expect("insert rev2 run");
        assert_eq!(
            identity_routine_run_row(&store, run_new).await,
            (Some(r_new.to_string()), Some(rev2.to_string()))
        );

        // An older frozen revision still wins over the live row.
        let run_old = store
            .insert_routine_run(
                company.id,
                routine_id,
                None,
                "manual",
                None,
                "issue_created",
                None,
                Some(rev1),
            )
            .await
            .expect("insert rev1 run");
        assert_eq!(
            identity_routine_run_row(&store, run_old).await,
            (Some(r_old.to_string()), Some(rev1.to_string()))
        );

        // No revision picked: live routine responsible, NULL revision.
        let run_live = store
            .insert_routine_run(
                company.id, routine_id, None, "manual", None, "failed", None, None,
            )
            .await
            .expect("insert live run");
        assert_eq!(
            identity_routine_run_row(&store, run_live).await,
            (Some(r_live.to_string()), None)
        );
    });
}

// -- run-identity step 4 S2: decide routine arm -----------------------

#[test]
fn run_identity_routine_arm_seed_capture_existing_wins() {
    run(async {
        let store = Store::connect_memory().await.expect("memory");
        let company = make_company(&store, "R14").await;
        let agent = make_agent(&store, company.id, "Worker").await;
        let rev_person = identity_user(&store, "revp@example.com").await;
        let issue_resp = identity_user(&store, "iresp5@example.com").await;
        let live_resp = identity_user(&store, "livep@example.com").await;
        let other = identity_user(&store, "otherp@example.com").await;
        for (user, day) in [
            (&rev_person, "01"),
            (&issue_resp, "02"),
            (&live_resp, "03"),
            (&other, "04"),
        ] {
            identity_member(
                &store,
                company.id,
                *user,
                "member",
                "active",
                &format!("2026-01-{day}T00:00:00.000Z"),
            )
            .await;
        }
        let routine_id = identity_routine(&store, company.id, "Arm").await;
        sqlx::query("UPDATE routines SET responsible_user_id = ? WHERE id = ?")
            .bind(live_resp.to_string())
            .bind(routine_id.to_string())
            .execute(store.pool())
            .await
            .expect("live responsible");
        let rev2 = identity_revision(&store, company.id, routine_id, 2, Some(rev_person)).await;
        let issue = make_issue(&store, company.id, "Routine issue", Some(agent.id)).await;
        sqlx::query("UPDATE issues SET responsible_user_id = ? WHERE id = ?")
            .bind(issue_resp.to_string())
            .bind(issue.id.to_string())
            .execute(store.pool())
            .await
            .expect("issue responsible");
        let rr = store
            .insert_routine_run(
                company.id,
                routine_id,
                None,
                "schedule",
                Some(issue.id),
                "issue_created",
                None,
                Some(rev2),
            )
            .await
            .expect("routine run");

        // Seed: routine arm (frozen run responsible) beats issue arm.
        let enqueued = store
            .enqueue_wakeup(
                company.id,
                agent.id,
                Some(issue.id),
                "schedule",
                None,
                &json!({ "routineId": routine_id.to_string(), "routineRunId": rr.to_string() }),
                None,
                None,
                None,
            )
            .await
            .expect("enqueue routine wake");
        assert_eq!(
            identity_seed(&store, enqueued.id).await.as_deref(),
            Some(rev_person.to_string().as_str())
        );

        // Capture: the seed (existing arm) wins over a routine_run
        // responsible changed after enqueue (D46/TS prep-existing).
        sqlx::query("UPDATE routine_runs SET responsible_user_id = ? WHERE id = ?")
            .bind(other.to_string())
            .bind(rr.to_string())
            .execute(store.pool())
            .await
            .expect("mutate routine run");
        store
            .claim_next_run(agent.id)
            .await
            .expect("claim")
            .expect("claimed");
        let contexts = store
            .list_run_identity_contexts(company.id, &enqueued.id.to_string())
            .await
            .expect("list");
        assert_eq!(contexts.len(), 1);
        assert_eq!(contexts[0].cause, "dispatch");
        assert_eq!(
            contexts[0].responsible_user_id.as_deref(),
            Some(rev_person.to_string().as_str())
        );
    });
}

#[test]
fn run_identity_routine_chain_freeze_fallbacks() {
    run(async {
        let store = Store::connect_memory().await.expect("memory");
        let company = make_company(&store, "R15").await;
        let agent = make_agent(&store, company.id, "Worker").await;
        let r_old = identity_user(&store, "fold@example.com").await;
        let r_new = identity_user(&store, "fnew@example.com").await;
        let r_live = identity_user(&store, "flive@example.com").await;
        let issue_resp = identity_user(&store, "firesp@example.com").await;
        let outsider = identity_user(&store, "fout@example.com").await;
        let outsider2 = identity_user(&store, "fout2@example.com").await;
        for (user, day) in [
            (&r_old, "01"),
            (&r_new, "02"),
            (&r_live, "03"),
            (&issue_resp, "04"),
        ] {
            identity_member(
                &store,
                company.id,
                *user,
                "member",
                "active",
                &format!("2026-01-{day}T00:00:00.000Z"),
            )
            .await;
        }

        // Frozen revision: fire picked rev1; rev2 created later
        // must not leak into the decide (D44).
        let routine_id = identity_routine(&store, company.id, "Frozen").await;
        let rev1 = identity_revision(&store, company.id, routine_id, 1, Some(r_old)).await;
        let rr = store
            .insert_routine_run(
                company.id,
                routine_id,
                None,
                "schedule",
                None,
                "issue_created",
                None,
                Some(rev1),
            )
            .await
            .expect("routine run rev1");
        identity_revision(&store, company.id, routine_id, 2, Some(r_new)).await;
        let issue = make_issue(&store, company.id, "Frozen issue", Some(agent.id)).await;
        let enqueued = store
            .enqueue_wakeup(
                company.id,
                agent.id,
                Some(issue.id),
                "schedule",
                None,
                &json!({ "routineId": routine_id.to_string(), "routineRunId": rr.to_string() }),
                None,
                None,
                None,
            )
            .await
            .expect("enqueue frozen");
        assert_eq!(
            identity_seed(&store, enqueued.id).await.as_deref(),
            Some(r_old.to_string().as_str())
        );

        // Live fallback: routine_run responsible NULLed after
        // insert; the live routine responsible decides (D49).
        let routine2 = identity_routine(&store, company.id, "Live").await;
        sqlx::query("UPDATE routines SET responsible_user_id = ? WHERE id = ?")
            .bind(r_live.to_string())
            .bind(routine2.to_string())
            .execute(store.pool())
            .await
            .expect("live responsible");
        let rr2 = store
            .insert_routine_run(
                company.id,
                routine2,
                None,
                "schedule",
                Some(issue.id),
                "issue_created",
                None,
                None,
            )
            .await
            .expect("routine run live");
        sqlx::query("UPDATE routine_runs SET responsible_user_id = NULL WHERE id = ?")
            .bind(rr2.to_string())
            .execute(store.pool())
            .await
            .expect("null routine run responsible");
        let enqueued2 = store
            .enqueue_wakeup(
                company.id,
                agent.id,
                Some(issue.id),
                "schedule",
                None,
                &json!({ "routineId": routine2.to_string(), "routineRunId": rr2.to_string() }),
                None,
                None,
                None,
            )
            .await
            .expect("enqueue live");
        assert_eq!(
            identity_seed(&store, enqueued2.id).await.as_deref(),
            Some(r_live.to_string().as_str())
        );

        // Inactive chain falls through to the issue arm (D42/D49):
        // revision + live persons are both non-members.
        let routine3 = identity_routine(&store, company.id, "Outsiders").await;
        sqlx::query("UPDATE routines SET responsible_user_id = ? WHERE id = ?")
            .bind(outsider2.to_string())
            .bind(routine3.to_string())
            .execute(store.pool())
            .await
            .expect("outsider live");
        let rev_out = identity_revision(&store, company.id, routine3, 1, Some(outsider)).await;
        let rr3 = store
            .insert_routine_run(
                company.id,
                routine3,
                None,
                "schedule",
                Some(issue.id),
                "issue_created",
                None,
                Some(rev_out),
            )
            .await
            .expect("routine run outsider");
        sqlx::query("UPDATE issues SET responsible_user_id = ? WHERE id = ?")
            .bind(issue_resp.to_string())
            .bind(issue.id.to_string())
            .execute(store.pool())
            .await
            .expect("issue responsible");
        let enqueued3 = store
            .enqueue_wakeup(
                company.id,
                agent.id,
                Some(issue.id),
                "schedule",
                None,
                &json!({ "routineId": routine3.to_string(), "routineRunId": rr3.to_string() }),
                None,
                None,
                None,
            )
            .await
            .expect("enqueue outsider");
        assert_eq!(
            identity_seed(&store, enqueued3.id).await.as_deref(),
            Some(issue_resp.to_string().as_str())
        );
    });
}

// -- W5-20 S1: ai provider defaults + ai connection rows -----------

async fn identity_ai_fixture(
    store: &Store,
    company_id: Uuid,
    purpose: &str,
    subject: Option<Uuid>,
) -> (Uuid, Uuid) {
    let app_id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO tool_applications (id, company_id, application_key, name, type, status, metadata, created_at, updated_at) \
         VALUES (?, ?, ?, ?, 'mcp_http', 'active', '{}', ?, ?)",
    )
    .bind(app_id.to_string())
    .bind(company_id.to_string())
    .bind(format!("app-gallery:identity-{}", Uuid::now_v7()))
    .bind(format!("AI App {app_id}"))
    .bind(STAMP)
    .bind(STAMP)
    .execute(store.pool())
    .await
    .expect("insert application");
    let connection_id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO tool_connections (id, company_id, application_id, name, uid, connection_purpose, transport, auth_kind, credential_policy, status, enabled, health_status, config, created_at, updated_at) \
         VALUES (?, ?, ?, 'Acct', ?, ?, 'runtime_auth', 'api_key', 'per_user', 'active', 1, 'ok', ?, ?, ?)",
    )
    .bind(connection_id.to_string())
    .bind(company_id.to_string())
    .bind(app_id.to_string())
    .bind(format!("ai-{connection_id}"))
    .bind(purpose)
    .bind(json!({ "ai": { "provider": "openai", "method": "api_key" } }).to_string())
    .bind(STAMP)
    .bind(STAMP)
    .execute(store.pool())
    .await
    .expect("insert connection");
    let grant_id = Uuid::now_v7();
    let (kind, subject_user) = match subject {
        Some(user) => ("user", Some(user.to_string())),
        None => ("organization", None),
    };
    sqlx::query(
        "INSERT INTO connection_grants (id, company_id, connection_id, kind, subject_user_id, status, created_at, updated_at) \
         VALUES (?, ?, ?, ?, ?, 'active', ?, ?)",
    )
    .bind(grant_id.to_string())
    .bind(company_id.to_string())
    .bind(connection_id.to_string())
    .bind(kind)
    .bind(subject_user)
    .bind(STAMP)
    .bind(STAMP)
    .execute(store.pool())
    .await
    .expect("insert grant");
    (connection_id, grant_id)
}

#[test]
fn w520_ai_provider_defaults_upsert_scope_and_fk() {
    run(async {
        let store = Store::connect_memory().await.expect("memory");
        let company = make_company(&store, "R16").await;
        let other_company = make_company(&store, "R17").await;
        let user = identity_user(&store, "def1@example.com").await;
        let (_c1, grant1) = identity_ai_fixture(&store, company.id, "ai", Some(user)).await;
        let (_c2, grant2) = identity_ai_fixture(&store, company.id, "ai", Some(user)).await;
        let (_c3, foreign_grant) =
            identity_ai_fixture(&store, other_company.id, "ai", Some(user)).await;

        // First set: no previous; upsert reports the prior grant.
        assert_eq!(
            store
                .set_ai_provider_default(
                    company.id,
                    &user.to_string(),
                    "openai",
                    &grant1.to_string()
                )
                .await
                .expect("set 1"),
            None
        );
        assert_eq!(
            store
                .set_ai_provider_default(
                    company.id,
                    &user.to_string(),
                    "openai",
                    &grant2.to_string()
                )
                .await
                .expect("set 2"),
            Some(grant1.to_string())
        );
        assert_eq!(
            store
                .list_ai_provider_defaults(company.id, &user.to_string())
                .await
                .expect("list"),
            vec![("openai".to_owned(), grant2.to_string())]
        );

        // save-time insert-if-absent never overwrites (D55).
        store
            .insert_ai_provider_default_if_absent(
                company.id,
                &user.to_string(),
                "openai",
                &grant1.to_string(),
            )
            .await
            .expect("insert if absent");
        assert_eq!(
            store
                .list_ai_provider_defaults(company.id, &user.to_string())
                .await
                .expect("list after no-op"),
            vec![("openai".to_owned(), grant2.to_string())]
        );
        store
            .insert_ai_provider_default_if_absent(
                company.id,
                &user.to_string(),
                "anthropic",
                &grant1.to_string(),
            )
            .await
            .expect("insert absent provider");
        assert_eq!(
            store
                .list_ai_provider_defaults(company.id, &user.to_string())
                .await
                .expect("list two"),
            vec![
                ("anthropic".to_owned(), grant1.to_string()),
                ("openai".to_owned(), grant2.to_string()),
            ]
        );

        // Company scope + composite FK to grants (D51): a grant
        // from another company cannot become this company's default.
        assert!(
            store
                .list_ai_provider_defaults(other_company.id, &user.to_string())
                .await
                .expect("other list")
                .is_empty()
        );
        let foreign = store
            .set_ai_provider_default(
                company.id,
                &user.to_string(),
                "xai",
                &foreign_grant.to_string(),
            )
            .await
            .expect_err("cross-company grant rejected");
        assert!(matches!(foreign, StoreError::Database(_)), "{foreign:?}");

        // Provider CHECK mirrors TS.
        let bad = store
            .set_ai_provider_default(company.id, &user.to_string(), "bogus", &grant1.to_string())
            .await
            .expect_err("provider check");
        assert!(matches!(bad, StoreError::Database(_)), "{bad:?}");
    });
}

#[test]
fn w520_ai_connection_rows_join_purpose_filter() {
    run(async {
        let store = Store::connect_memory().await.expect("memory");
        let company = make_company(&store, "R18").await;
        let other_company = make_company(&store, "R19").await;
        let user = identity_user(&store, "rows@example.com").await;
        let (conn_ai, grant_ai) = identity_ai_fixture(&store, company.id, "ai", Some(user)).await;
        identity_ai_fixture(&store, company.id, "tool", Some(user)).await;
        identity_ai_fixture(&store, other_company.id, "ai", Some(user)).await;

        let rows = store
            .list_ai_connection_rows(company.id)
            .await
            .expect("rows");
        assert_eq!(rows.len(), 1);
        let row = &rows[0];
        assert_eq!(row.connection_id, conn_ai.to_string());
        assert_eq!(row.grant_id, grant_ai.to_string());
        assert_eq!(row.grant_kind, "user");
        assert_eq!(
            row.subject_user_id.as_deref(),
            Some(user.to_string().as_str())
        );
        assert!(row.enabled);
        assert_eq!(row.health_status, "ok");
        assert_eq!(row.grant_status, "active");
    });
}
