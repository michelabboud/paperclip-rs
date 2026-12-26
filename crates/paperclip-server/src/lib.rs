//! Paperclip axum server (Phase 1 foundation slice).
//!
//! This crate currently owns only the shared substrate every later route
//! lane builds on: environment config, the `ApiError` mapping, the actor
//! auth extractor, health/liveness/ready routes, and `GET /api/auth/me`.

pub mod auth;
mod automation_rules;
pub mod cloud_crypto;
mod composio_catalog_data;
pub mod config;
pub mod document_anchors;
pub mod error;
pub mod issue_references;
pub mod plugin_config_validator;
pub mod plugin_host;
pub mod plugin_jobs;
pub mod plugin_worker;
pub mod responsibility_bars;
pub mod routes_access;
pub mod routes_accounting_health;
pub mod routes_action_audit;
mod routes_adapter_switches;
pub mod routes_adapters;
pub mod routes_agent_avatars;
mod routes_agent_chats;
mod routes_agent_commentary;
pub mod routes_agent_file_candidates;
pub mod routes_agent_file_edits;
pub mod routes_agent_instructions;
pub mod routes_agent_interactions;
pub mod routes_agent_observability;
pub mod routes_agent_permission_grants;
pub mod routes_agent_project_access;
pub mod routes_agent_sessions;
pub mod routes_agent_settings;
pub mod routes_agent_setup_progress;
pub mod routes_agent_skills;
pub mod routes_ai_connections;
pub mod routes_announcements;
pub mod routes_archive_proposals;
mod routes_assets;
pub mod routes_assigned_tools;
mod routes_attachments;
pub mod routes_attention;
pub mod routes_attention_actions;
pub mod routes_attention_run_history;
pub mod routes_auth;
pub mod routes_automation;
pub mod routes_automation_talks;
pub mod routes_bar_talks;
pub mod routes_billing_invoices;
pub mod routes_budgets;
pub mod routes_built_in_agents;
pub mod routes_case_annotations;
mod routes_case_attachments;
pub mod routes_case_documents;
mod routes_case_handoffs;
pub mod routes_cases;
pub mod routes_catalog;
pub mod routes_chat;
pub(crate) mod routes_chat_activity;
pub mod routes_chat_bootstrap;
pub mod routes_chat_reads;
pub(crate) mod routes_chat_slack_app;
pub mod routes_checked_output;
pub mod routes_cimd;
pub mod routes_company_artifacts_feedback;
pub mod routes_company_import;
pub mod routes_company_overview;
pub mod routes_company_search;
pub mod routes_connection_intents;
pub mod routes_core;
pub mod routes_cost_corrections;
pub mod routes_dashboard_talks;
pub mod routes_database_backups;
pub mod routes_decision_model;
pub mod routes_decision_queues;
pub mod routes_decision_training;
pub mod routes_decisions;
pub mod routes_environments;
pub mod routes_execution_workspace_branch;
pub mod routes_execution_workspace_close;
pub mod routes_execution_workspaces;
pub mod routes_external_objects;
pub mod routes_fast_responses;
pub mod routes_feedback_reads;
pub mod routes_feedback_votes;
pub mod routes_folders;
pub mod routes_github_oauth;
pub mod routes_import_transfers;
pub mod routes_inbox_agent_policy;
pub mod routes_inbox_mine;
pub mod routes_instance_lifecycle;
pub mod routes_instance_server_metrics;
mod routes_invite_skills;
pub mod routes_issue_summaries;
pub mod routes_issues;
pub mod routes_link_previews;
pub mod routes_live;
pub mod routes_live_runs;
pub mod routes_llms;
pub mod routes_managed_agent_profiles;
pub mod routes_mcp3;
pub mod routes_mcp4;
pub mod routes_mcp5;
pub mod routes_mcp_app_views;
pub mod routes_mcp_skills;
pub mod routes_onboarding_chat;
pub mod routes_onboarding_seed;
pub mod routes_onboarding_telemetry;
pub mod routes_org_chart;
pub mod routes_personal_views;
pub mod routes_plan_sign_ins;
pub mod routes_plan_splits;
pub mod routes_plugin_registry;
pub mod routes_plugin_tools;
pub mod routes_plugins;
pub mod routes_portability;
pub mod routes_primary_agent;
pub mod routes_privacy;
pub mod routes_program_channels;
pub mod routes_program_events;
pub mod routes_program_identity;
pub mod routes_program_labels;
pub mod routes_program_posts;
pub mod routes_program_tasks;
pub mod routes_project_repositories;
pub mod routes_project_side_panels;
pub mod routes_project_tools;
pub mod routes_project_workspaces;
pub mod routes_prompt_injection_prevention;
pub mod routes_provider_costs;
pub mod routes_public_mcp;
pub mod routes_queued_comments;
pub mod routes_recent_tasks;
pub mod routes_recovery_actions;
pub mod routes_recovery_observability;
pub mod routes_remote_agent_profiles;
pub mod routes_resource_memberships;
pub mod routes_responsibility;
pub mod routes_responsibility_metrics;
pub mod routes_responsibility_summaries;
pub mod routes_responsibility_versions;
pub mod routes_responsibility_work;
pub mod routes_routine_annotations;
pub mod routes_routine_offers;
pub mod routes_routines;
pub mod routes_run_costs;
pub mod routes_runner;
pub mod routes_scheduler_heartbeats;
pub mod routes_schedules;
pub mod routes_schemas;
pub mod routes_secret_addresses;
pub mod routes_secrets;
pub mod routes_session_goals;
pub mod routes_setup_progress_read;
pub mod routes_sidebar_counts;
pub mod routes_sign_in;
pub mod routes_skill_policy;
pub mod routes_skill_sources;
pub mod routes_skill_test_fixtures;
pub mod routes_skill_test_reads;
pub mod routes_skill_test_runs;
pub mod routes_skills;
pub(crate) mod routes_slack_tools;
pub mod routes_status_cards;
pub mod routes_status_reports;
pub mod routes_subscriptions;
pub mod routes_summary_slots;
pub mod routes_task_batches;
pub mod routes_task_claims;
pub mod routes_task_documents;
pub mod routes_task_drain;
pub mod routes_task_handling;
pub mod routes_task_moves;
pub mod routes_task_questions;
pub mod routes_task_watchdogs;
pub mod routes_task_workspace;
pub mod routes_tool_access_handoff;
pub mod routes_tool_applications;
pub mod routes_tool_applications_list;
pub mod routes_tool_arcade;
pub mod routes_tool_catalog;
pub mod routes_tool_cloud_connector;
pub mod routes_tool_composio;
pub mod routes_tool_connection_read_views;
pub mod routes_tool_connection_views;
pub mod routes_tool_connections;
pub mod routes_tool_content_deletion;
pub mod routes_tool_gallery;
pub mod routes_tool_gateway_execution;
pub mod routes_tool_gateways;
pub mod routes_tool_machine_signin;
pub mod routes_tool_onboarding;
pub mod routes_tool_profiles;
pub mod routes_tool_runtime_slots;
pub mod routes_tool_stdio_templates;
pub mod routes_tree_control;
pub mod routes_user_profiles;
pub mod routes_work_products;
pub mod routes_workflows;
pub mod routes_workspace_commands;
pub mod routes_workspace_files;
pub mod routes_workspace_operations;
pub mod routes_workspace_preferences;
pub mod routes_workspace_recovery;
pub mod runner_proto;
pub mod services;
pub mod ssrf;

use axum::Json;
use axum::Router;
use axum::body::Body;
use axum::extract::{FromRequestParts, Request};
use axum::http::{Method, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use serde_json::{Value, json};
use tokio::sync::watch;
use tower_http::trace::TraceLayer;

use auth::Actor;
use config::{Config, normalize_host};
use error::ApiError;

/// Application state shared by every handler. Clone-cheap.
#[derive(Clone)]
pub struct AppState {
    pub store: paperclip_db::Store,
    pub config: Config,
    pub plugins: std::sync::Arc<plugin_worker::PluginManager>,
    /// W3-39 plugin job scheduler (tick contention state lives
    /// here; manager passed per call so tests can swap
    /// `plugins`).
    pub plugin_jobs: std::sync::Arc<plugin_jobs::PluginJobScheduler>,
    pub runner: std::sync::Arc<routes_runner::RunnerRegistry>,
    pub decision_signing_secret: String,
    /// Skill-scan reader/audit injection slot (E39-1, E40-16):
    /// production readers installed by `AppState::new`
    /// (`production_skill_scan_readers`, reader + audit
    /// together); tests assign fakes after `AppState::new`.
    pub skill_scan: std::sync::Arc<services::skill_scan::SkillScanReaders>,
    /// Phase 41 E41-2: the ONCE-built shared GitHub deps
    /// (client + limiter) cloned into every per-operation
    /// resolved reader; the production slot reader is built
    /// from the same deps so limiter counts share across
    /// requests (installed here per the SVC handoff note 7).
    pub skill_scan_shared: services::skill_github_http::SharedGitHubDeps,
    /// Identity of the production-installed slot bundle:
    /// routes resolve per-connection readers (E41-11) only
    /// while `skill_scan` is still this Arc; tests assigning
    /// fakes by field mutation keep the slot path exactly.
    pub production_skill_scan: std::sync::Arc<services::skill_scan::SkillScanReaders>,
    /// Opt-in instance server-metrics identity (W2-52): created
    /// once in `AppState::new` when `PAPERCLIP_SERVER_METRICS`
    /// enables the route; `None` keeps it concealed behind 404.
    pub(crate) server_metrics: Option<routes_instance_server_metrics::ServerMetrics>,
    /// W3-15 Arcade REST transport slot: production is the
    /// ssrf-guarded client; tests assign a fake after
    /// `AppState::new` (skill_scan injection precedent).
    pub arcade_http: std::sync::Arc<dyn routes_tool_arcade::ArcadeHttp>,
    /// What is brought in from packages now.
    pub(crate) imports: std::sync::Arc<services::import_jobs::ImportJobs>,
    /// Who has the plans behind connections looked up now.
    pub plan_looks: services::subscriptions::PlanLooks,
    /// The programs with which people sign in to their plans now.
    pub sign_ins: services::plan_sign_ins::SignIns,
    /// How much of plans was used not long ago.
    pub plan_limits: std::sync::Arc<services::plan_limits::KeptLimits>,
    /// Who asks a provider what its projects cost (fake in tests).
    pub cost_reports: std::sync::Arc<dyn services::provider_costs::CostReports>,
    /// W5-20 AI account usage/identity reads (fake in tests).
    pub ai_account_reader: std::sync::Arc<dyn services::ai_account_probe::AiAccountReader>,
    /// W5-20 AI key check against the provider (fake in tests).
    pub ai_key_verifier: std::sync::Arc<dyn services::ai_api_key::AiKeyVerifier>,
    /// News of the maker of the program (P28).
    pub(crate) announcements: std::sync::Arc<services::announcement_feed::Feed>,
    /// Calls that the server itself makes to models (fake in tests).
    pub model_http: std::sync::Arc<dyn services::model_http::ModelHttp>,
    /// What a model wrote about responsibilities.
    pub(crate) summaries: std::sync::Arc<services::responsibility_summaries::Summaries>,
    /// Which models each kind of agent can work with.
    pub adapter_models: std::sync::Arc<services::adapter_models::AdapterModels>,
    /// W3-16 Composio MCP transport slot (fake in tests).
    pub composio_http: std::sync::Arc<dyn routes_tool_composio::ComposioMcpHttp>,
    /// W3-20b remote-tool probe slot (fake in tests).
    pub tool_probe_http: std::sync::Arc<dyn routes_tool_onboarding::ToolProbeHttp>,
    /// W3-26 supervisor host identity (TS `hostId`):
    /// trusted-host env ?? HOSTNAME ?? "local-host";
    /// empty env values count as unset (pinned).
    pub runtime_host_id: String,
    /// W3-26 trusted local-stdio runtime host env
    /// (PAPERCLIP_TRUSTED_MCP_RUNTIME_HOST ??
    /// PAPERCLIP_TOOL_RUNTIME_TRUSTED_HOST), if set.
    pub trusted_runtime_host: Option<String>,
    /// W3-27 runtime-tools token master secret (TS secret()
    /// chain: PAPERCLIP_AGENT_JWT_SECRET → BETTER_AUTH_SECRET →
    /// config signing secret); None disables mint/verify.
    pub runtime_tools_secret: Option<String>,
    /// Whether new work of agents is held back.
    pub drain: services::task_drain::TaskDrain,
    /// Held while the database is copied.
    pub(crate) copying: std::sync::Arc<tokio::sync::Mutex<()>>,
    /// How it was with the copies when it was last looked.
    pub(crate) copies_seen: std::sync::Arc<services::database_backups::Seen>,
    /// Rung when something was added to the log of what happens in channels.
    pub(crate) log_bell: std::sync::Arc<services::program_followers::LogBell>,
    /// Cancelled when the server stops.
    pub shutdown: tokio_util::sync::CancellationToken,
    /// Jobs of workspaces, which outlive the requests that start them.
    pub workspace_jobs: tokio_util::task::TaskTracker,
    ready: watch::Sender<bool>,
}

impl AppState {
    pub fn new(store: paperclip_db::Store, config: Config) -> Self {
        let announcements = services::announcement_feed::Feed::of(&config).into();
        let store = store.with_settings_mask(services::agent_config::masked);
        let (tx, _rx) = watch::channel(true);
        let plugins =
            std::sync::Arc::new(plugin_worker::PluginManager::new_with_store_and_secrets(
                config.plugin_dir.clone(),
                Some(store.clone()),
                services::secrets::global_provider(&config).ok(),
            ));
        let plugin_jobs = plugin_jobs::PluginJobScheduler::new(store.clone());
        let decision_signing_secret = decision_secret_for_state(&config);
        // Phase 40 E40-16: production skill-scan readers (GitHub
        // HTTP reader + local audit together) from operator
        // config; `SkillScanReaders::deferred()` remains for
        // unit assertions. Client-build failure panics statically
        // inside the factory; no boot probe for git or network.
        // Phase 41 E41-2 install: build the shared deps
        // ONCE and build the slot reader from them (same
        // body as `production_skill_scan_readers`, which
        // keeps its own fresh deps for direct callers), so
        // slot and resolved readers share limiter counts.
        let mut skill_scan_shared = services::skill_github_http::production_shared_github_deps();
        skill_scan_shared.web_base = routes_github_oauth::sign_in_base(&config);
        let production_skill_scan = std::sync::Arc::new(services::skill_scan::SkillScanReaders {
            github: std::sync::Arc::new(
                services::skill_github_http::HttpGitHubRead::new_with_shared(
                    config.github_api_base_url.clone(),
                    config.github_token.clone(),
                    None,
                    None,
                    String::new(),
                    "board:deployment".to_string(),
                    skill_scan_shared.clone(),
                ),
            ),
            audit: std::sync::Arc::new(services::skill_audit::LocalSkillAudit),
        });
        let skill_scan = std::sync::Arc::clone(&production_skill_scan);
        let server_metrics = config
            .server_metrics_enabled
            .then(routes_instance_server_metrics::ServerMetrics::new);
        let trusted_runtime_host = std::env::var("PAPERCLIP_TRUSTED_MCP_RUNTIME_HOST")
            .ok()
            .filter(|value| !value.trim().is_empty())
            .or_else(|| {
                std::env::var("PAPERCLIP_TOOL_RUNTIME_TRUSTED_HOST")
                    .ok()
                    .filter(|value| !value.trim().is_empty())
            });
        let runtime_tools_secret = services::runtime_tools_token::resolve_master_secret(
            std::env::var("PAPERCLIP_AGENT_JWT_SECRET").ok(),
            std::env::var("BETTER_AUTH_SECRET").ok(),
            config.signing_secret.as_deref(),
        );
        let arcade_allow_private = crate::ssrf::allow_private_for(&config);
        let composio_http: std::sync::Arc<dyn routes_tool_composio::ComposioMcpHttp> =
            std::sync::Arc::new(routes_tool_composio::SsrfComposioMcpHttp::new(
                arcade_allow_private,
            ));
        Self {
            store,
            config,
            plugins,
            plugin_jobs,
            runner: std::sync::Arc::new(routes_runner::RunnerRegistry::new()),
            decision_signing_secret,
            skill_scan,
            skill_scan_shared,
            production_skill_scan,
            server_metrics,
            arcade_http: std::sync::Arc::new(routes_tool_arcade::SsrfArcadeHttp::new(
                arcade_allow_private,
            )),
            imports: Default::default(),
            plan_looks: Default::default(),
            sign_ins: Default::default(),
            plan_limits: Default::default(),
            cost_reports: std::sync::Arc::new(services::provider_costs::HttpCostReports),
            ai_account_reader: std::sync::Arc::new(services::ai_account_probe::HttpAiAccountReader),
            ai_key_verifier: std::sync::Arc::new(services::ai_api_key::HttpAiKeyVerifier::default()),
            announcements,
            model_http: std::sync::Arc::new(services::model_http::HttpModels::default()),
            summaries: std::sync::Arc::default(),
            adapter_models: services::adapter_models::AdapterModels::of_server().into(),
            composio_http,
            tool_probe_http: std::sync::Arc::new(routes_tool_onboarding::SsrfToolProbeHttp::new(
                arcade_allow_private,
            )),
            runtime_host_id: trusted_runtime_host
                .clone()
                .or_else(|| {
                    std::env::var("HOSTNAME")
                        .ok()
                        .filter(|value| !value.trim().is_empty())
                })
                .unwrap_or_else(|| "local-host".to_owned()),
            trusted_runtime_host,
            drain: Default::default(),
            copying: std::sync::Arc::default(),
            copies_seen: std::sync::Arc::default(),
            log_bell: std::sync::Arc::default(),
            shutdown: Default::default(),
            workspace_jobs: Default::default(),
            runtime_tools_secret,
            ready: tx,
        }
    }

    pub fn set_ready(&self, ready: bool) {
        let _ = self.ready.send(ready);
    }

    pub fn is_ready(&self) -> bool {
        *self.ready.borrow()
    }
}

/// Decision signing secret for [`AppState::new`] (Phase 10 contract
/// S2.2): env `PAPERCLIP_DECISION_SIGNING_SECRET` wins (>=32 chars,
/// else fail-fast panic — `main.rs` resolves earlier through
/// `anyhow` and exits first, so this is unreachable in production
/// boot); else an existing `<home>/secrets/decision-signing.key`;
/// else an ephemeral per-process secret. This constructor never
/// creates the key file: it runs in many tests against default
/// homes, and only `main.rs` boot resolution may write the real
/// home (`allow_create`). `main.rs` overwrites this field with the
/// boot-resolved secret before serving.
fn decision_secret_for_state(config: &Config) -> String {
    use base64::Engine;
    let key_path = services::decision_signing::decision_signing_key_path(&config.paperclip_home);
    let env_value = std::env::var(services::decision_signing::ENV_VAR).ok();
    match services::decision_signing::resolve_decision_signing_secret(
        env_value.as_deref(),
        &key_path,
        false,
    ) {
        Ok(secret) => secret,
        Err(services::decision_signing::SigningError::KeyFileNotFound(_)) => {
            let mut bytes = [0u8; 32];
            getrandom::fill(&mut bytes).expect("generate ephemeral decision signing secret");
            base64::engine::general_purpose::STANDARD.encode(bytes)
        }
        Err(err) => panic!("decision signing secret: {err}"),
    }
}

/// Build the Phase-1 foundation router. Later lanes add their routes to
/// this mount point under `/api`.
///
/// Middleware: tracing, plus the host-allowlist / origin guard
/// ([`host_origin_guard`]) applied to every route except the liveness
/// and ready probes.
pub fn app(state: AppState) -> Router {
    let guard_state = state.clone();
    let ui_dir = if state.config.serve_ui {
        state.config.ui_dir.clone()
    } else {
        None
    };
    let mut router = Router::new()
        .route("/api/liveness", get(liveness).head(liveness))
        .route("/api/ready", get(ready).head(ready))
        .route("/api/health", get(health))
        .route("/api/auth/me", get(auth_me))
        .route("/api/openapi.json", get(openapi_json))
        .merge(routes_core::routes())
        .merge(routes_instance_lifecycle::routes())
        .merge(routes_instance_server_metrics::routes())
        .merge(routes_issues::routes())
        .merge(routes_attention_run_history::routes())
        .merge(routes_accounting_health::routes())
        .merge(routes_budgets::routes())
        .merge(routes_run_costs::routes())
        .merge(routes_cost_corrections::routes())
        .merge(routes_provider_costs::routes())
        .merge(routes_subscriptions::routes())
        .merge(routes_plan_sign_ins::routes())
        .merge(routes_billing_invoices::routes())
        .merge(routes_feedback_reads::routes())
        .merge(routes_queued_comments::routes())
        .merge(routes_external_objects::routes())
        .merge(routes_chat_bootstrap::routes())
        .merge(routes_chat_reads::routes())
        .merge(routes_inbox_mine::routes())
        .merge(routes_company_search::routes())
        .merge(routes_issue_summaries::routes())
        .merge(routes_tree_control::routes())
        .merge(routes_live::routes())
        .merge(routes_live_runs::routes())
        .merge(routes_assets::routes(state.config.attachment_max_bytes))
        .merge(routes_attachments::routes(
            state.config.attachment_max_bytes,
        ))
        .merge(routes_action_audit::routes())
        .merge(routes_agent_commentary::routes())
        .merge(routes_invite_skills::routes())
        .merge(routes_agent_sessions::routes())
        .merge(routes_agent_skills::routes())
        .merge(routes_task_documents::routes())
        .merge(routes_sidebar_counts::routes())
        .merge(routes_runner::routes())
        .merge(routes_routine_offers::routes())
        .merge(routes_routines::routes())
        .merge(routes_routine_annotations::routes())
        .merge(routes_auth::routes())
        .merge(routes_adapters::routes())
        .merge(routes_adapter_switches::routes())
        .merge(routes_plan_splits::routes())
        .merge(routes_task_moves::routes())
        .merge(routes_task_watchdogs::routes())
        .merge(routes_program_channels::routes())
        .merge(routes_program_identity::routes())
        .merge(routes_program_events::routes())
        .merge(routes_program_labels::routes())
        .merge(routes_task_claims::routes())
        .merge(routes_task_batches::routes())
        .merge(routes_task_handling::routes())
        .merge(routes_task_questions::routes())
        .merge(routes_schedules::routes())
        .merge(routes_database_backups::routes())
        .merge(routes_task_drain::routes())
        .merge(routes_schemas::routes())
        .merge(routes_program_posts::routes())
        .merge(routes_sign_in::routes())
        .merge(routes_llms::routes())
        .merge(routes_secret_addresses::routes())
        .merge(routes_secrets::routes())
        .merge(routes_environments::routes())
        .merge(routes_mcp3::routes())
        .merge(routes_mcp4::routes())
        .merge(routes_work_products::routes())
        .merge(routes_checked_output::routes())
        .merge(routes_agent_observability::routes())
        .merge(routes_mcp5::routes())
        .merge(routes_workspace_preferences::routes())
        .merge(routes_recovery_observability::routes())
        .merge(routes_remote_agent_profiles::routes())
        .merge(routes_recovery_actions::routes())
        .merge(routes_workspace_recovery::routes())
        .merge(routes_primary_agent::routes())
        .merge(routes_company_artifacts_feedback::routes())
        .merge(routes_scheduler_heartbeats::routes())
        .merge(routes_project_side_panels::routes())
        .merge(routes_user_profiles::routes())
        .merge(routes_company_overview::routes())
        .merge(routes_folders::routes())
        .merge(routes_personal_views::routes())
        .merge(routes_recent_tasks::routes())
        .merge(routes_resource_memberships::routes())
        .merge(routes_privacy::routes())
        .merge(routes_project_repositories::routes())
        .merge(routes_assigned_tools::routes())
        .merge(routes_project_tools::routes())
        .merge(routes_project_workspaces::routes())
        .merge(routes_execution_workspaces::routes())
        .merge(routes_execution_workspace_branch::routes())
        .merge(routes_execution_workspace_close::routes())
        .merge(routes_workspace_operations::routes())
        .merge(routes_workspace_commands::routes())
        .merge(routes_workspace_files::routes())
        .merge(routes_task_workspace::routes())
        .merge(routes_org_chart::routes())
        .merge(routes_link_previews::routes())
        .merge(routes_announcements::routes())
        .merge(routes_plugins::routes())
        .merge(routes_plugin_registry::routes())
        .merge(routes_plugin_tools::routes())
        .merge(routes_catalog::routes())
        .merge(routes_responsibility::routes())
        .merge(routes_responsibility_metrics::routes())
        .merge(routes_responsibility_summaries::routes())
        .merge(routes_automation::routes())
        .merge(routes_automation_talks::routes())
        .merge(routes_decision_model::routes())
        .merge(routes_fast_responses::routes())
        .merge(routes_bar_talks::routes())
        .merge(routes_dashboard_talks::routes())
        .merge(routes_responsibility_versions::routes())
        .merge(routes_responsibility_work::routes())
        .merge(routes_decisions::routes())
        .merge(routes_cases::routes())
        .merge(routes_case_handoffs::routes())
        .merge(routes_case_attachments::routes(
            state.config.attachment_max_bytes,
        ))
        .merge(routes_case_documents::routes())
        .merge(routes_case_annotations::routes())
        .merge(routes_portability::routes())
        .merge(routes_company_import::routes())
        .merge(routes_import_transfers::routes())
        .merge(routes_skills::routes())
        .merge(routes_skill_policy::routes())
        .merge(routes_skill_sources::routes())
        .merge(routes_tool_connections::routes())
        .merge(routes_tool_catalog::routes())
        .merge(routes_ai_connections::routes())
        .merge(routes_tool_content_deletion::routes())
        .merge(routes_tool_gateways::routes())
        .merge(routes_tool_gateway_execution::routes())
        .merge(routes_tool_connection_views::routes())
        .merge(routes_github_oauth::routes())
        .merge(routes_agent_interactions::routes())
        .merge(routes_connection_intents::board_routes())
        .merge(routes_public_mcp::management_routes())
        .merge(routes_mcp_skills::routes())
        .merge(routes_mcp_app_views::routes())
        .merge(routes_agent_permission_grants::routes())
        .merge(routes_agent_project_access::routes())
        .merge(routes_agent_settings::routes())
        .merge(routes_agent_avatars::routes())
        .merge(routes_agent_instructions::routes())
        .merge(routes_built_in_agents::routes())
        .merge(routes_summary_slots::routes())
        .merge(routes_status_cards::routes())
        .merge(routes_status_reports::routes())
        .merge(routes_workflows::routes())
        .merge(routes_inbox_agent_policy::routes())
        .merge(routes_managed_agent_profiles::routes())
        .merge(routes_decision_queues::routes())
        .merge(routes_archive_proposals::routes())
        .merge(routes_attention::routes())
        .merge(routes_decision_training::routes())
        .merge(routes_attention_actions::routes())
        .merge(routes_tool_gallery::routes())
        .merge(routes_tool_machine_signin::routes())
        .merge(routes_tool_cloud_connector::routes())
        .merge(routes_tool_arcade::routes())
        .merge(routes_tool_composio::routes())
        .merge(routes_tool_onboarding::routes())
        .merge(routes_tool_stdio_templates::routes())
        .merge(routes_tool_runtime_slots::routes())
        .merge(routes_tool_access_handoff::routes())
        .merge(routes_tool_profiles::routes())
        .merge(routes_tool_connection_read_views::routes())
        .merge(routes_agent_setup_progress::routes())
        .merge(routes_setup_progress_read::routes())
        .merge(routes_onboarding_chat::routes())
        .merge(routes_agent_chats::routes())
        .merge(routes_onboarding_seed::routes())
        .merge(routes_onboarding_telemetry::routes())
        .merge(routes_session_goals::routes())
        .merge(routes_prompt_injection_prevention::routes())
        .merge(routes_skill_test_fixtures::routes())
        .merge(routes_skill_test_runs::routes())
        .merge(routes_skill_test_reads::routes())
        .merge(routes_tool_applications::routes())
        .merge(routes_tool_applications_list::routes())
        .merge(routes_cimd::routes())
        .merge(routes_chat::routes())
        .merge(routes_chat_activity::routes())
        .merge(routes_chat_slack_app::routes())
        .merge(routes_slack_tools::routes())
        .merge(routes_access::routes());
    // Static SPA serving (Phase 1): only when SERVE_UI and a UI dir that
    // contains index.html exists. Registered before the layers so the
    // auth middleware also covers the fallback: unknown /api paths get
    // 401 anonymous / JSON 404 authenticated, never the SPA shell (see
    // `spa_fallback`). Missing /assets/* returns 404 from ServeDir
    // rather than the SPA shell.
    // Without a UI there must still be a fallback of our own: merging a
    // router below replaces the library's default one, and with it the
    // auth layer, so signed-out callers could tell which paths exist.
    let has_ui = ui_dir
        .as_ref()
        .is_some_and(|dir| dir.join("index.html").is_file());
    router = if has_ui {
        router.fallback(spa_fallback)
    } else {
        router.fallback(|| async { ApiError::not_found("not found") })
    };
    router
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            require_auth,
        ))
        // Runtime-tools surface (W3-27): token-authenticated, mounted
        // outside require_auth (TS app.ts before actor middleware);
        // host_origin_guard below still applies.
        .merge(routes_connection_intents::runtime_routes())
        // Public MCP OAuth ingress (W3-28): unauthenticated OAuth
        // server + endpoint shell + setup page, also outside
        // require_auth; handlers resolve config per request.
        .merge(routes_public_mcp::public_routes())
        .layer(axum::middleware::from_fn_with_state(
            guard_state,
            host_origin_guard,
        ))
        .layer(TraceLayer::new_for_http().make_span_with(
            |request: &axum::http::Request<axum::body::Body>| {
                let shown = request_log_uri(request.uri());
                tracing::info_span!(
                    "http request",
                    method = %request.method(),
                    uri = %shown,
                    version = ?request.version()
                )
            },
        ))
        .with_state(state)
}

/// True for paths under the API mount (including the bare `/api`).
fn is_api_path(path: &str) -> bool {
    path == "/api" || path.starts_with("/api/")
}

/// Auth-before-routing middleware: for `/api/*` paths outside the
/// exemptions in [`is_auth_exempt`] (probes, `/api/auth/me`, the auth
/// entry points, and the board-claim pair), an unauthenticated
/// request gets 401 before any
/// handler runs — so an unknown path answers identically to a known one
/// and no route-existence oracle leaks to anonymous callers. Layered
/// under the host guard, so a bad host still gets the static 403 first.
async fn require_auth(
    axum::extract::State(state): axum::extract::State<AppState>,
    request: Request<Body>,
    next: Next,
) -> Response {
    let path = request.uri().path().to_owned();
    let method = request.method().clone();
    if !is_api_path(&path) || is_auth_exempt(&method, &path) {
        return next.run(request).await;
    }
    let (mut parts, body) = request.into_parts();
    // An address for programs looks at the limits of a key by itself.
    let actor = if services::programs::is_for_programs(&method, &path) {
        let known = auth::actor_of_program(&state, &mut parts).await;
        known.map(|(actor, _)| actor)
    } else {
        <Actor as FromRequestParts<AppState>>::from_request_parts(&mut parts, &state).await
    };
    match actor {
        Ok(Actor::None) => ApiError::unauthorized("authentication required").into_response(),
        Ok(_) => next.run(Request::from_parts(parts, body)).await,
        Err(err) => err.into_response(),
    }
}

/// Paths reachable without an authenticated actor: the probes,
/// `/api/auth/me` (which refuses `Actor::None` itself), the
/// authentication entry points (sign-up, sign-in, sign-out, get-session),
/// the pre-authentication board-claim lookup/redeem pair, and the
/// live-events upgrade (whose handler authenticates itself, including
/// `?token=` credentials), and the public routine-webhook fire
/// (whose handler self-authenticates per signing mode). The claim
/// pair is method- and shape-exact: `GET /api/board-claim/{token}` and
/// `POST /api/board-claim/{token}/claim` with a single-segment token;
/// anything deeper stays authenticated. Phase 13 adds the public
/// invite-onboarding token GETs and the CLI-auth challenge
/// create/poll/cancel forms (the handlers self-authenticate by
/// token hash or body/query secret); approve and `/cli-auth/me`
/// stay authenticated.
fn is_auth_exempt(method: &Method, path: &str) -> bool {
    match path {
        "/api/liveness"
        | "/api/ready"
        | "/api/health"
        | "/api/auth/me"
        | "/api/auth/sign-up"
        | "/api/auth/sign-in"
        | "/api/auth/sign-out"
        | "/api/auth/get-session" => true,
        _ => {
            // Live-events upgrade: the handler performs full
            // authentication itself (including `?token=`, which the
            // header-only middleware cannot see), so a bare `?token=`
            // handshake is exempt here and nowhere else.
            if *method == Method::GET && is_live_events_path(path) {
                return true;
            }
            // The drawn characters of agents (P31), which are the same
            // everywhere and say nothing of anybody.
            if matches!(*method, Method::GET | Method::HEAD)
                && let Some(rest) = path.strip_prefix("/api/agent-avatars/")
            {
                let parts: Vec<&str> = rest.split('/').collect();
                return parts.len() == 3 && parts.iter().all(|part| !part.is_empty());
            }
            // CIMD document (Phase 11 S7-F1): public,
            // unauthenticated, server-to-server fetch by
            // authorization servers; contains only this
            // deployment's callback identifiers, no company data.
            // Shape-exact GET only.
            if *method == Method::GET && path == routes_cimd::CLIENT_METADATA_PATH {
                return true;
            }
            // GitHub sign-in callback (W3-01): the handler is the
            // auth boundary (session re-resolved in-handler; every
            // outcome answers the same 303, never middleware 401).
            if *method == Method::GET && path == routes_cimd::CALLBACK_PATH {
                return true;
            }
            // Runner spike connect (Phase 10 contract S9.2): the
            // handler is the auth boundary (in-band ticket proofs),
            // so this shape-exact GET with a single UUID segment is
            // exempt; the host-origin guard still applies above it.
            if *method == Method::GET
                && let Some(rest) = path.strip_prefix("/api/runner/v1/connect/")
            {
                return !rest.is_empty()
                    && !rest.contains('/')
                    && uuid::Uuid::parse_str(rest).is_ok();
            }
            // Public routine webhook fire (Phase 9 contract 6.4): the
            // handler self-authenticates per signing mode, so this
            // exact shape is exempt from the actor middleware; the
            // host-origin guard still applies above it.
            if *method == Method::POST
                && let Some(rest) = path
                    .strip_prefix("/api/routine-triggers/public/")
                    .and_then(|r| r.strip_suffix("/fire"))
            {
                return !rest.is_empty() && !rest.contains('/');
            }
            // Chat provider ingress (Phase 12 lane R1): the handler
            // self-authenticates with the provider HMAC over raw
            // bytes, so this shape-exact POST pair is exempt from
            // the actor middleware; the host guard still applies.
            if *method == Method::POST
                && let Some(rest) = path.strip_prefix("/api/chat-webhooks/")
                && let Some((public_id, provider)) = rest.split_once('/')
            {
                return !public_id.is_empty() && !provider.is_empty() && !provider.contains('/');
            }
            // Public invite token routes (Phase 12 S2): the
            // handlers self-authenticate (token-hash lookup for
            // GET, board-session enforcement for human accept,
            // claim-secret compare for key claim), so these
            // shape-exact single-segment forms are exempt; the
            // host-origin guard still applies above them.
            // Phase 13 onboarding GETs come first: their suffixes
            // contain a slash, so the single-segment form below
            // would answer false before they could match.
            if *method == Method::GET
                && let Some(rest) = path.strip_prefix("/api/invites/")
            {
                if let Some(token) = rest.strip_suffix("/onboarding.txt") {
                    return !token.is_empty() && !token.contains('/');
                }
                if let Some(token) = rest.strip_suffix("/logo") {
                    return !token.is_empty() && !token.contains('/');
                }
                if let Some(token) = rest.strip_suffix("/onboarding") {
                    return !token.is_empty() && !token.contains('/');
                }
                if let Some(token) = rest.strip_suffix("/test-resolution") {
                    return !token.is_empty() && !token.contains('/');
                }
                if let Some((token, skill)) = rest.split_once("/skills/") {
                    let is_one = |part: &str| !part.is_empty() && !part.contains('/');
                    return is_one(token) && is_one(skill);
                }
            }
            if *method == Method::GET
                && let Some(rest) = path.strip_prefix("/api/invites/")
            {
                return !rest.is_empty() && !rest.contains('/');
            }
            if *method == Method::POST
                && let Some(rest) = path.strip_prefix("/api/invites/")
                && let Some(token) = rest.strip_suffix("/accept")
            {
                return !token.is_empty() && !token.contains('/');
            }
            if *method == Method::POST
                && let Some(rest) = path.strip_prefix("/api/join-requests/")
                && let Some(id) = rest.strip_suffix("/claim-api-key")
            {
                return !id.is_empty() && !id.contains('/');
            }
            // CLI-auth challenges (Phase 13 T4): create, poll, and
            // cancel are public (the handlers verify the challenge
            // secret by hash from the body or `?token=` query and
            // answer indistinguishable 404s), so these shape-exact
            // forms are exempt; approve and `/cli-auth/me` stay
            // authenticated. The host guard still applies.
            if *method == Method::POST && path == "/api/cli-auth/challenges" {
                return true;
            }
            if *method == Method::GET
                && let Some(id) = path.strip_prefix("/api/cli-auth/challenges/")
            {
                return !id.is_empty() && !id.contains('/') && uuid::Uuid::parse_str(id).is_ok();
            }
            if *method == Method::POST
                && let Some(rest) = path.strip_prefix("/api/cli-auth/challenges/")
                && let Some(id) = rest.strip_suffix("/cancel")
            {
                return !id.is_empty() && !id.contains('/') && uuid::Uuid::parse_str(id).is_ok();
            }
            // Named MCP gateway protocol (W3-21): the handler
            // self-authenticates with the `pcgw_` bearer token
            // (hash lookup + locator), so this shape-exact
            // GET/POST pair is exempt from the actor middleware;
            // the host guard still applies. The public-id form
            // lives outside `/api` and never reaches this guard.
            if (*method == Method::GET || *method == Method::POST)
                && let Some(rest) = path.strip_prefix("/api/tool-gateway/gateways/")
                && let Some(id) = rest.strip_suffix("/mcp")
            {
                return !id.is_empty() && !id.contains('/');
            }
            // Tool gateway sessions/tools (W3-22): handlers
            // self-authenticate with the x-paperclip-tool-
            // gateway-token header; session create/revoke take
            // board-or-agent actors via the normal extractor.
            if *method == Method::GET && path == "/api/tool-gateway/tools" {
                return true;
            }
            if *method == Method::POST && path == "/api/tool-gateway/tools/call" {
                return true;
            }
            // Agent setup progress (W4-24): the three agent writes
            // self-authenticate with the per-row `pcsp_` bearer
            // token (hash compare in-handler; malformed ids answer
            // the handler's own 404), so these shape-exact forms
            // are exempt from the actor middleware; the host guard
            // still applies. Board create stays authenticated.
            if *method == Method::PUT
                && let Some(rest) = path.strip_prefix("/api/agent-setup-progress/")
                && let Some(id) = rest.strip_suffix("/checklist")
            {
                return !id.is_empty() && !id.contains('/');
            }
            if *method == Method::POST
                && let Some(rest) = path.strip_prefix("/api/agent-setup-progress/")
                && let Some((id, key)) = rest.split_once("/items/")
            {
                return !id.is_empty()
                    && !id.contains('/')
                    && !key.is_empty()
                    && !key.contains('/');
            }
            if *method == Method::POST
                && let Some(rest) = path.strip_prefix("/api/agent-setup-progress/")
                && let Some(id) = rest.strip_suffix("/finish")
            {
                return !id.is_empty() && !id.contains('/');
            }
            let Some(rest) = path.strip_prefix("/api/board-claim/") else {
                return false;
            };
            if *method == Method::GET {
                !rest.is_empty() && !rest.contains('/')
            } else if *method == Method::POST {
                match rest.strip_suffix("/claim") {
                    Some(token) => !token.is_empty() && !token.contains('/'),
                    None => false,
                }
            } else {
                false
            }
        }
    }
}

/// URI as written to the request log span. Secret-bearing
/// path segments on the six pinned templates (board-claim,
/// invite accept/onboarding) are dropped first; credential-
/// bearing queries are dropped (path only) for live-events
/// handshakes and the identity-link preview, whose `?token=`
/// is a one-time capability a log reader could replay at
/// confirm within its TTL. On every other path, secret-bearing
/// query pairs (`token`, `code`) are dropped entirely while
/// all other pairs are preserved verbatim; if every pair
/// drops, the bare path is logged.
fn request_log_uri(uri: &axum::http::Uri) -> String {
    let path = redact_secret_path_segment(uri.path());
    // The address that is tested can itself hold a secret.
    let tests_address = path == "/api/invites/test-resolution";
    if tests_address || is_live_events_path(&path) || is_identity_link_preview_path(&path) {
        return path;
    }
    let Some(query) = uri.query() else {
        return path;
    };
    if !query.split('&').any(is_secret_query_pair) {
        if path.as_str() == uri.path() {
            return uri
                .path_and_query()
                .map_or_else(|| uri.path().to_owned(), |pq| pq.as_str().to_owned());
        }
        return format!("{path}?{query}");
    }
    let kept: Vec<&str> = query
        .split('&')
        .filter(|&pair| !is_secret_query_pair(pair))
        .collect();
    if kept.is_empty() {
        path
    } else {
        format!("{path}?{}", kept.join("&"))
    }
}

/// Drop a credential-bearing path segment for exactly the six
/// pinned raw-path templates below; every other path is
/// returned verbatim. The segment is one non-empty raw
/// segment (`[^/]+`), so a trailing slash, an empty segment,
/// and deeper shapes never match; a raw `%2F` stays inside
/// the segment and drops with it.
fn redact_secret_path_segment(path: &str) -> String {
    if let Some(rest) = path.strip_prefix("/api/board-claim/") {
        if rest.is_empty() {
            return path.to_owned();
        }
        return match rest.split_once('/') {
            None => "/api/board-claim".to_owned(),
            Some((seg, "claim")) if !seg.is_empty() => "/api/board-claim/claim".to_owned(),
            Some(_) => path.to_owned(),
        };
    }
    if let Some(rest) = path.strip_prefix("/api/invites/") {
        if rest.is_empty() {
            return path.to_owned();
        }
        return match rest.split_once('/') {
            None => "/api/invites".to_owned(),
            Some((seg, "accept")) if !seg.is_empty() => "/api/invites/accept".to_owned(),
            Some((seg, "logo")) if !seg.is_empty() => "/api/invites/logo".to_owned(),
            Some((seg, "onboarding")) if !seg.is_empty() => "/api/invites/onboarding".to_owned(),
            Some((seg, below))
                if !seg.is_empty()
                    && (below == "test-resolution" || below.starts_with("skills/")) =>
            {
                format!("/api/invites/{below}")
            }
            Some((seg, "onboarding.txt")) if !seg.is_empty() => {
                "/api/invites/onboarding.txt".to_owned()
            }
            Some(_) => path.to_owned(),
        };
    }
    path.to_owned()
}

/// True iff the pair's key — percent-decoded for comparison
/// only, then ASCII-lowercased — is `token` or `code`. A bare
/// key (no `=`) counts the same as `key=value`.
fn is_secret_query_pair(pair: &str) -> bool {
    let key = pair.split('=').next().unwrap_or(pair);
    percent_decoded_key_is_secret(key)
}

fn percent_decoded_key_is_secret(key: &str) -> bool {
    let bytes = key.as_bytes();
    let mut decoded: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_value(bytes[i + 1]), hex_value(bytes[i + 2]))
        {
            decoded.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        decoded.push(bytes[i]);
        i += 1;
    }
    let lowered: Vec<u8> = decoded.iter().map(|b| b.to_ascii_lowercase()).collect();
    lowered == b"token" || lowered == b"code" || lowered == b"state"
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// True exactly for the identity-link preview path, the one
/// GET route carrying its capability token in `?token=`.
fn is_identity_link_preview_path(path: &str) -> bool {
    path == "/api/chat-identity-links/preview"
}

/// True exactly for `GET /api/companies/<one-segment>/events/ws` —
/// the single-segment company check keeps deeper paths authenticated.
fn is_live_events_path(path: &str) -> bool {
    let Some(rest) = path.strip_prefix("/api/companies/") else {
        return false;
    };
    let Some(cid) = rest.strip_suffix("/events/ws") else {
        return false;
    };
    !cid.is_empty() && !cid.contains('/')
}

/// SPA fallback: unknown `/api/*` paths get the JSON 404 (never the SPA
/// shell); everything else is served from the UI directory, falling
/// back to `index.html` for client-side routes.
async fn spa_fallback(
    axum::extract::State(state): axum::extract::State<AppState>,
    request: Request<Body>,
) -> Response {
    if is_api_path(request.uri().path()) {
        return ApiError::not_found("not found").into_response();
    }
    let Some(dir) = state.config.ui_dir.clone() else {
        return ApiError::not_found("not found").into_response();
    };
    let index = dir.join("index.html");
    let mut serve = tower_http::services::ServeDir::new(dir)
        .fallback(tower_http::services::ServeFile::new(&index));
    match tower::ServiceExt::oneshot(&mut serve, request).await {
        Ok(response) => response.into_response(),
        Err(_) => ApiError::internal("static file error").into_response(),
    }
}

/// Host allowlist + same-origin mutation guard.
///
/// - Every route except `/api/liveness` and `/api/ready` requires a
///   `Host` in {localhost, 127.0.0.1, ::1} plus
///   `PAPERCLIP_ALLOWED_HOSTNAMES`. Port-insensitive, case-insensitive.
///   Rejections use static text and never echo the supplied host.
/// - On mutating methods (POST/PUT/PATCH/DELETE), a present `Origin`
///   header must match the `Host` authority (host and port) or the
///   request is rejected 403. Absent `Origin` (non-browser clients) is
///   allowed; authentication still applies downstream.
async fn host_origin_guard(
    axum::extract::State(state): axum::extract::State<AppState>,
    request: Request<Body>,
    next: Next,
) -> Response {
    let path = request.uri().path();
    if path == "/api/liveness" || path == "/api/ready" {
        return next.run(request).await;
    }

    let host_header = request
        .headers()
        .get(header::HOST)
        .and_then(|v| v.to_str().ok());
    let Some(host_header) = host_header else {
        return guard_reject("host not allowed");
    };
    let host_key = normalize_host(host_header);
    let allowed = host_key == "localhost"
        || host_key == "127.0.0.1"
        || host_key == "::1"
        || state.config.allowed_hostnames.contains(&host_key);
    if !allowed {
        return guard_reject("host not allowed");
    }

    if matches!(
        *request.method(),
        Method::POST | Method::PUT | Method::PATCH | Method::DELETE
    ) && let Some(origin) = request.headers().get(header::ORIGIN)
    {
        let Ok(origin) = origin.to_str() else {
            return guard_reject("origin not allowed");
        };
        if !origin_matches_host(origin, host_header) {
            return guard_reject("origin not allowed");
        }
    }

    next.run(request).await
}

fn guard_reject(message: &str) -> Response {
    (StatusCode::FORBIDDEN, Json(json!({ "error": message }))).into_response()
}

/// Split an authority into (normalized host, optional port).
fn authority_key(authority: &str) -> (String, Option<String>) {
    let authority = authority.trim();
    if let Some(rest) = authority.strip_prefix('[') {
        let (host, tail) = rest.split_once(']').unwrap_or((rest, ""));
        let port = tail.strip_prefix(':').map(str::to_owned);
        return (host.to_ascii_lowercase(), port);
    }
    match authority.rsplit_once(':') {
        Some((host, port)) if !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()) => {
            (host.to_ascii_lowercase(), Some(port.to_owned()))
        }
        _ => (authority.to_ascii_lowercase(), None),
    }
}

fn origin_matches_host(origin: &str, host_header: &str) -> bool {
    // Origin is scheme://authority[/path]. Anything else (`null`, a bare
    // host, parse garbage) fails closed.
    let Some(authority) = origin.split("://").nth(1) else {
        return false;
    };
    let authority = authority.split('/').next().unwrap_or_default();
    if authority.is_empty() {
        return false;
    }
    authority_key(authority) == authority_key(host_header)
}

async fn liveness() -> Json<Value> {
    Json(json!({ "status": "ok" }))
}

async fn ready(axum::extract::State(state): axum::extract::State<AppState>) -> Response {
    if state.is_ready() {
        Json(json!({ "status": "ready" })).into_response()
    } else {
        (
            StatusCode::SERVICE_UNAVAILABLE,
            [(axum::http::header::RETRY_AFTER, "1")],
            Json(json!({ "status": "not_ready" })),
        )
            .into_response()
    }
}

async fn health(axum::extract::State(state): axum::extract::State<AppState>) -> Json<Value> {
    let mut told = json!({
        "status": "ok",
        "version": env!("CARGO_PKG_VERSION"),
        "database": if state.store.sqlite { "sqlite" } else { "postgres" },
        "localAiLoginSupported": services::plan_sign_ins::is_offered(&state),
    });
    if let Some(backup) = services::database_backups::health(&state).await {
        if backup["status"] != "ok" {
            told["warnings"] = backup["warnings"].clone();
        }
        told["databaseBackup"] = backup;
    }
    Json(told)
}

/// Static route catalog for the OpenAPI document: `(path, methods,
/// summary)` mirroring every route wired in [`app`]. Kept next to the
/// router so a new route that is not catalogued stands out in review.
const ROUTE_CATALOG: &[(&str, &[&str], &str)] = &[
    ("/api/liveness", &["get", "head"], "Liveness probe"),
    ("/api/ready", &["get", "head"], "Readiness probe"),
    ("/api/health", &["get"], "Service health and version"),
    ("/api/auth/me", &["get"], "Current actor"),
    ("/api/openapi.json", &["get"], "This OpenAPI document"),
    (
        "/api/companies",
        &["get", "post"],
        "List and create companies",
    ),
    (
        "/api/companies/{cid}",
        &["get", "patch", "delete"],
        "Get, update, or delete a company",
    ),
    (
        "/api/companies/stats",
        &["get"],
        "Company agent and issue counts",
    ),
    (
        "/api/companies/issues",
        &["get"],
        "Guard for a malformed company issues path",
    ),
    (
        "/api/companies/{cid}/timeline",
        &["get"],
        "Company work timeline",
    ),
    (
        "/api/companies/{cid}/agents",
        &["get", "post"],
        "List and create agents in a company",
    ),
    (
        "/api/companies/{cid}/org",
        &["get"],
        "Company org chart as a tree of agents",
    ),
    (
        "/api/announcements/current",
        &["get"],
        "The card with news that is shown now",
    ),
    (
        "/api/announcements/{id}/image",
        &["get"],
        "The picture of that card",
    ),
    (
        "/api/announcements/{id}/animation",
        &["get"],
        "The animation of that card",
    ),
    (
        "/api/announcements/{id}/dismiss",
        &["post"],
        "Show that card to me no more",
    ),
    (
        "/api/companies/{cid}/link-preview",
        &["get"],
        "Title and state of a linked pull request",
    ),
    (
        "/api/companies/{cid}/link-previews/cached",
        &["get"],
        "What is known already of up to 50 links",
    ),
    (
        "/api/companies/{cid}/org.svg",
        &["get"],
        "Company org chart as an SVG picture",
    ),
    (
        "/api/companies/{cid}/org.png",
        &["get"],
        "Company org chart as a PNG picture",
    ),
    ("/api/agents/me", &["get"], "Current agent (by API key)"),
    (
        "/api/agents/me/inbox-lite",
        &["get"],
        "Current agent's lightweight inbox",
    ),
    (
        "/api/agents/{id}",
        &["get", "patch", "delete"],
        "Get, update, or delete an agent",
    ),
    (
        "/api/agents/{id}/interaction-permissions",
        &["get", "patch"],
        "Get or update agent interaction permissions",
    ),
    (
        "/api/companies/{companyId}/agent-configurations",
        &["get"],
        "List the settings of all agents of a company",
    ),
    (
        "/api/agents/{id}/configuration",
        &["get"],
        "Get the settings of an agent",
    ),
    (
        "/api/agents/{id}/instructions-path",
        &["patch"],
        "Set the path of an agent's instructions",
    ),
    (
        "/api/agents/{id}/instructions-bundle",
        &["get", "patch"],
        "Get or move the instruction files of an agent",
    ),
    (
        "/api/agents/{id}/instructions-bundle/file",
        &["get", "put", "delete"],
        "Get, save or remove one instruction file of an agent",
    ),
    (
        "/api/agents/{id}/instructions-bundle/history",
        &["get"],
        "List saved versions of an instruction file",
    ),
    (
        "/api/agents/{id}/instructions-bundle/revision/{revisionId}",
        &["get"],
        "Get a saved version of an instruction file",
    ),
    (
        "/api/agents/{id}/instructions-bundle/diff",
        &["get"],
        "Compare two versions of an instruction file",
    ),
    (
        "/api/agents/{id}/instructions-bundle/restore",
        &["post"],
        "Go back to a saved version of an instruction file",
    ),
    (
        "/api/companies/{companyId}/built-in-agents",
        &["get"],
        "List the built-in agents of a company",
    ),
    (
        "/api/companies/{companyId}/built-in-agents/{key}/status",
        &["get"],
        "Get how a company is with a built-in agent",
    ),
    (
        "/api/companies/{companyId}/built-in-agents/{key}/provision",
        &["post"],
        "Set up a built-in agent",
    ),
    (
        "/api/companies/{companyId}/built-in-agents/{key}/reconcile",
        &["post"],
        "Bring a built-in agent up to date",
    ),
    (
        "/api/companies/{companyId}/built-in-agents/{key}/reset",
        &["post"],
        "Put back what came with a built-in agent",
    ),
    (
        "/api/companies/{companyId}/built-in-agents/{key}/routines/{routineKey}/enable",
        &["post"],
        "Turn on the schedule of a built-in agent",
    ),
    (
        "/api/companies/{companyId}/built-in-agents/{key}/routines/{routineKey}/disable",
        &["post"],
        "Turn off the schedule of a built-in agent",
    ),
    (
        "/api/companies/{companyId}/built-in-agents/{key}/routines/{routineKey}/run",
        &["post"],
        "Run the routine of a built-in agent now",
    ),
    (
        "/api/companies/{companyId}/summary-slots/{scopeKind}/{slotKey}",
        &["get", "put"],
        "Read or write the summary of a project or workspace",
    ),
    (
        "/api/companies/{companyId}/summary-slots/{scopeKind}/{slotKey}/revisions",
        &["get"],
        "List the newest versions of a summary",
    ),
    (
        "/api/companies/{companyId}/summary-slots/{scopeKind}/{slotKey}/generate",
        &["post"],
        "Have a summary written",
    ),
    (
        "/api/companies/{companyId}/status-cards",
        &["get", "post"],
        "List or add status cards",
    ),
    (
        "/api/status-cards/{id}",
        &["get", "patch", "delete"],
        "Read, change or delete a status card",
    ),
    (
        "/api/status-cards/{id}/updates",
        &["get"],
        "List what was done for a status card",
    ),
    (
        "/api/status-cards/{id}/summary-revisions",
        &["get"],
        "List the texts of a status card",
    ),
    (
        "/api/status-cards/{id}/dry-run",
        &["get"],
        "Try the searches of a status card",
    ),
    (
        "/api/status-cards/{id}/recompile",
        &["post"],
        "Have the searches of a status card made anew",
    ),
    (
        "/api/status-cards/{id}/refresh",
        &["post"],
        "Have a status card written again",
    ),
    (
        "/api/status-cards/{id}/query",
        &["put"],
        "Save the searches of a status card",
    ),
    (
        "/api/status-cards/{id}/summary",
        &["put"],
        "Save a text of a status card",
    ),
    (
        "/api/agent-avatars/{version}/{palette}/{file}",
        &["get"],
        "Picture of a drawn character",
    ),
    (
        "/api/companies/{cid}/agents/{id}/avatar",
        &["put"],
        "Upload the picture of an agent, or take it away",
    ),
    (
        "/api/agents/{id}/config-revisions",
        &["get"],
        "List changes to the settings of an agent",
    ),
    (
        "/api/agents/{id}/config-revisions/{revisionId}",
        &["get"],
        "Get one change to the settings of an agent",
    ),
    (
        "/api/agents/{id}/config-revisions/{revisionId}/rollback",
        &["post"],
        "Go back to earlier settings of an agent",
    ),
    (
        "/api/agents/{id}/permissions",
        &["patch"],
        "Update what an agent is allowed",
    ),
    (
        "/api/companies/{cid}/agent-commentary",
        &["get", "post"],
        "Browse agent suggestions and complaints, or submit one",
    ),
    (
        "/api/companies/{cid}/agent-commentary/{id}",
        &["get"],
        "Read one agent suggestion or complaint",
    ),
    (
        "/api/agents/{id}/permission-grants",
        &["patch"],
        "Enable or disable one agent permission grant",
    ),
    (
        "/api/agents/{id}/project-access",
        &["get", "post"],
        "Get or add agent project access",
    ),
    (
        "/api/companies/{companyId}/tools/gallery",
        &["get"],
        "Tool gallery apps",
    ),
    (
        "/api/companies/{companyId}/tools/apps/{galleryKey}/preflight",
        &["get"],
        "Gallery app metadata preflight",
    ),
    (
        "/api/companies/{companyId}/tools/apps/connect",
        &["post"],
        "Connect a gallery app",
    ),
    (
        "/api/companies/{companyId}/tools/apps/probe-mcp",
        &["post"],
        "Probe a remote MCP endpoint",
    ),
    (
        "/api/companies/{companyId}/tools/connections/{connectionId}/start-authorization",
        &["post"],
        "Start a connection authorization",
    ),
    (
        "/api/agents/me/connections/{connectionId}/start-authorization",
        &["post"],
        "Start an agent connection authorization handoff",
    ),
    (
        "/api/agents/me/connections/{connectionId}/token",
        &["post"],
        "Mint a connection token for an agent run",
    ),
    (
        "/api/companies/{companyId}/tools/mcp/import-json",
        &["post"],
        "Preview an MCP server JSON import",
    ),
    (
        "/api/companies/{companyId}/tools/stdio-templates",
        &["get", "post"],
        "List or create stdio command templates",
    ),
    (
        "/api/companies/{companyId}/tools/stdio-templates/{templateId}/disable",
        &["post"],
        "Disable a stdio command template",
    ),
    (
        "/api/companies/{companyId}/tools/runtime-slots",
        &["get"],
        "List tool runtime slots",
    ),
    (
        "/api/companies/{companyId}/tools/runtime-slots/{slotId}/stop",
        &["post"],
        "Stop a tool runtime slot",
    ),
    (
        "/api/companies/{companyId}/tools/runtime-slots/{slotId}/restart",
        &["post"],
        "Restart a tool runtime slot",
    ),
    (
        "/api/companies/{companyId}/tools/runtime-health",
        &["get"],
        "Tool runtime health summary",
    ),
    (
        "/api/agents/{id}/identity",
        &["get"],
        "Public key with which an agent shows that it is itself",
    ),
    ("/api/agents/{id}/pause", &["post"], "Pause an agent"),
    ("/api/agents/{id}/resume", &["post"], "Resume an agent"),
    (
        "/api/agents/{id}/lifecycle/retry",
        &["post"],
        "Try the step again at which the setup of an agent stopped",
    ),
    (
        "/api/agents/{id}/clear-error",
        &["post"],
        "Clear an agent's error state",
    ),
    ("/api/agents/{id}/approve", &["post"], "Approve an agent"),
    (
        "/api/agents/{id}/terminate",
        &["post"],
        "Terminate an agent",
    ),
    (
        "/api/agents/{id}/wakeup",
        &["post"],
        "Enqueue an agent wakeup",
    ),
    (
        "/api/agents/{id}/heartbeat/invoke",
        &["post"],
        "Invoke an agent heartbeat",
    ),
    (
        "/api/agents/{id}/keys",
        &["get", "post"],
        "List and create agent API keys",
    ),
    (
        "/api/agents/{id}/keys/{key_id}",
        &["delete"],
        "Revoke an agent API key",
    ),
    (
        "/api/companies/{cid}/agent-hires",
        &["post"],
        "Hire an agent into a company",
    ),
    (
        "/api/companies/{cid}/archive",
        &["post"],
        "Archive a company",
    ),
    (
        "/api/agents/{id}/budgets",
        &["patch"],
        "Update an agent's budget",
    ),
    (
        "/api/companies/{cid}/goals",
        &["get", "post"],
        "List and create goals in a company",
    ),
    (
        "/api/goals/{id}",
        &["get", "patch", "delete"],
        "Get, update, or delete a goal",
    ),
    (
        "/api/companies/{cid}/projects",
        &["get", "post"],
        "List and create projects in a company",
    ),
    (
        "/api/projects/{id}",
        &["get", "patch", "delete"],
        "Get, update, or delete a project",
    ),
    (
        "/api/projects/{id}/access-members",
        &["get", "post"],
        "List and add members of a private project",
    ),
    (
        "/api/projects/{id}/access-members/{memberId}",
        &["delete"],
        "Remove a member of a private project",
    ),
    (
        "/api/companies/{companyId}/project-repositories",
        &["get"],
        "List the GitHub repositories somebody can choose for a project",
    ),
    (
        "/api/mcp/assigned-tools",
        &["post"],
        "Tools of connected apps for the program of a run",
    ),
    (
        "/api/mcp/project-tools",
        &["post"],
        "Tools about projects and new tasks for the program of a run",
    ),
    (
        "/api/projects/{id}/repositories",
        &["put"],
        "Choose the GitHub repositories of a project",
    ),
    (
        "/api/projects/{id}/git-authorization",
        &["get", "put"],
        "Get or set whose GitHub sign-in a project may use",
    ),
    (
        "/api/projects/{id}/workspaces",
        &["get", "post"],
        "List and add workspaces of a project",
    ),
    (
        "/api/projects/{id}/workspaces/{workspaceId}",
        &["patch", "delete"],
        "Change or remove a workspace of a project",
    ),
    (
        "/api/projects/{id}/workspaces/{workspaceId}/runtime-commands/{action}",
        &["post"],
        "Run a job set up for a workspace of a project",
    ),
    (
        "/api/projects/{id}/workspaces/{workspaceId}/runtime-services/{action}",
        &["post"],
        "Run a job set up for a workspace of a project",
    ),
    (
        "/api/issues/{id}/privacy-constraints",
        &["get"],
        "What keeps an issue from being made public",
    ),
    (
        "/api/issues/{id}/access-grants",
        &["get", "post"],
        "List who may open an issue, and give access",
    ),
    (
        "/api/issues/{id}/access-grants/{grantId}/revoke",
        &["post"],
        "Take back access to an issue",
    ),
    (
        "/api/companies/{cid}/approvals",
        &["get", "post"],
        "List and create approvals in a company",
    ),
    ("/api/approvals/{id}", &["get"], "Get an approval"),
    (
        "/api/approvals/{id}/approve",
        &["post"],
        "Approve an approval",
    ),
    (
        "/api/approvals/{id}/reject",
        &["post"],
        "Reject an approval",
    ),
    (
        "/api/approvals/{id}/request-revision",
        &["post"],
        "Request revision of an approval",
    ),
    (
        "/api/approvals/{id}/cancel",
        &["post"],
        "Cancel an approval",
    ),
    (
        "/api/approvals/{id}/resubmit",
        &["post"],
        "Resubmit an approval",
    ),
    (
        "/api/companies/{cid}/heartbeat-runs",
        &["get"],
        "List heartbeat runs in a company",
    ),
    (
        "/api/heartbeat-runs/{run_id}",
        &["get"],
        "Get a heartbeat run",
    ),
    (
        "/api/heartbeat-runs/{run_id}/events",
        &["get"],
        "List a heartbeat run's events",
    ),
    (
        "/api/heartbeat-runs/{run_id}/cancel",
        &["post"],
        "Cancel a heartbeat run",
    ),
    (
        "/api/companies/{cid}/issues",
        &["get", "post"],
        "List and create issues in a company",
    ),
    (
        "/api/companies/{cid}/attention/run-history",
        &["get"],
        "List attention run history for a company",
    ),
    (
        "/api/companies/{cid}/issues/summaries",
        &["get"],
        "Read issue summaries",
    ),
    (
        "/api/companies/{cid}/issues/count",
        &["get"],
        "Count blocked issues",
    ),
    ("/api/companies/{cid}/search", &["get"], "Search a company"),
    (
        "/api/companies/{cid}/search/extract",
        &["get"],
        "Extract task text matches",
    ),
    (
        "/api/companies/{cid}/inbox/mine",
        &["get"],
        "Read the board user's Mine snapshot",
    ),
    (
        "/api/companies/by-prefix/{companyPrefix}/inbox/mine",
        &["get"],
        "Read the board user's Mine snapshot by company prefix",
    ),
    ("/api/issues", &["get"], "Explain the missing company path"),
    (
        "/api/issues/{ref}",
        &["get", "patch", "delete"],
        "Get, update, or delete an issue",
    ),
    ("/api/issues/{id}/title", &["put"], "Rename an issue"),
    (
        "/api/issues/{id}/children",
        &["post"],
        "Create a child issue",
    ),
    (
        "/api/issues/{id}/accepted-plan-decompositions",
        &["get", "post"],
        "The tasks made from accepted plans, and make them",
    ),
    (
        "/api/whoami",
        &["get"],
        "By which name and in which company a program works",
    ),
    (
        "/api/companies/resolve-default",
        &["get"],
        "The company that a program means",
    ),
    (
        "/api/companies/{companyId}/agents/connect",
        &["post"],
        "Give a program from outside a key as an agent",
    ),
    (
        "/api/companies/{companyId}/agent-identity-policy",
        &["patch"],
        "By which names programs may work in a company",
    ),
    (
        "/api/companies/{companyId}/channels",
        &["get", "post", "patch"],
        "The channels of a company, and make or change one",
    ),
    (
        "/api/companies/{companyId}/channels/members",
        &["get", "post", "delete"],
        "Who may read a private channel",
    ),
    (
        "/api/companies/{companyId}/channels/posts",
        &["post"],
        "File something in a channel",
    ),
    (
        "/api/companies/{companyId}/channels/threads",
        &["get"],
        "What is filed in a channel",
    ),
    (
        "/api/companies/{companyId}/events/wait",
        &["get"],
        "Wait for the next thing that happens in channels",
    ),
    (
        "/api/companies/{companyId}/events/stream",
        &["get"],
        "Follow what happens in channels",
    ),
    (
        "/api/issues/{id}/kv-labels",
        &["patch"],
        "Change the labels of a task that have values",
    ),
    (
        "/api/companies/{companyId}/issues/batch",
        &["post"],
        "Make many tasks at once that wait for each other",
    ),
    (
        "/api/companies/{companyId}/tasks/claim",
        &["post"],
        "Take a task that is free for a while",
    ),
    (
        "/api/companies/{companyId}/schedules",
        &["get", "post"],
        "What is posted later, once or again and again",
    ),
    (
        "/api/companies/{companyId}/schemas",
        &["get", "post"],
        "What the data that programs send along has to be like",
    ),
    (
        "/api/companies/{companyId}/schemas/{ref}",
        &["get"],
        "One schema by its name and version",
    ),
    (
        "/api/companies/{companyId}/schedules/{id}",
        &["delete"],
        "Cancel what is posted later",
    ),
    (
        "/api/issues/{id}/claim/renew",
        &["post"],
        "Have a task for longer",
    ),
    (
        "/api/issues/{id}/claim/release",
        &["post"],
        "Give a task back so that others can take it",
    ),
    (
        "/api/issues/{id}/claim/complete",
        &["post"],
        "Say that a task is done",
    ),
    (
        "/api/issues/{id}/claim/fail",
        &["post"],
        "Say why a task could not be done",
    ),
    (
        "/api/issues/{id}/handoff",
        &["post"],
        "Have others go on with a task",
    ),
    (
        "/api/issues/{id}/assign",
        &["post"],
        "Give a task to an agent, or take it back",
    ),
    ("/api/issues/{id}/cancel", &["post"], "Cancel a task"),
    ("/api/issues/{id}/reopen", &["post"], "Reopen a task"),
    (
        "/api/issues/{id}/dependencies",
        &["get", "post"],
        "Which tasks a task waits for",
    ),
    (
        "/api/issues/{id}/ask",
        &["post"],
        "Ask something that a task waits for",
    ),
    (
        "/api/issues/{id}/confirm",
        &["post"],
        "Ask for a yes or no that a task waits for",
    ),
    (
        "/api/issues/{id}/approve",
        &["post"],
        "Answer a question on a task, or say yes",
    ),
    (
        "/api/issues/{id}/reject",
        &["post"],
        "Say no to a question on a task",
    ),
    (
        "/api/issues/{id}/watchdog",
        &["get", "put", "delete"],
        "Which agent looks at a task once nothing goes on there",
    ),
    (
        "/api/issues/{id}/stalled-review-decision",
        &["post"],
        "Decide on a review nobody looks at",
    ),
    (
        "/api/issues/{id}/scheduled-retry/retry-now",
        &["post"],
        "Have a run that waits to be tried again begin now",
    ),
    (
        "/api/issues/{id}/retry",
        &["post"],
        "Have the agent of a task go on from its last run",
    ),
    ("/api/issues/{id}/checkout", &["post"], "Check out an issue"),
    (
        "/api/issues/{id}/release",
        &["post"],
        "Release an issue checkout",
    ),
    (
        "/api/issues/{id}/admin/force-release",
        &["post"],
        "Force-release an issue checkout (admin)",
    ),
    (
        "/api/issues/{id}/comments",
        &["get", "post"],
        "List and create issue comments",
    ),
    (
        "/api/issues/{id}/comments/{commentId}",
        &["get", "delete"],
        "Get or delete an issue comment",
    ),
    (
        "/api/companies/{cid}/costs/summary",
        &["get"],
        "Company cost summary",
    ),
    (
        "/api/companies/{cid}/costs/by-user",
        &["get"],
        "Company costs grouped by responsible user",
    ),
    (
        "/api/companies/{cid}/costs/data-quality",
        &["get"],
        "Company cost data-quality report",
    ),
    (
        "/api/companies/{cid}/costs/by-agent",
        &["get"],
        "Company costs grouped by agent",
    ),
    (
        "/api/companies/{cid}/costs/by-agent-model",
        &["get"],
        "Company costs grouped by agent and model",
    ),
    (
        "/api/companies/{cid}/costs/by-provider",
        &["get"],
        "Company costs grouped by provider",
    ),
    (
        "/api/companies/{cid}/costs/by-biller",
        &["get"],
        "Company costs grouped by biller",
    ),
    (
        "/api/companies/{cid}/costs/by-project",
        &["get"],
        "Company costs grouped by project",
    ),
    (
        "/api/companies/{cid}/costs/window-spend",
        &["get"],
        "Company spend in the 5h, 24h, and 7d windows",
    ),
    (
        "/api/companies/{cid}/issues/{issueId}/cost-summary",
        &["get"],
        "Direct cost summary for an issue",
    ),
    (
        "/api/issues/{id}/cost-summary",
        &["get"],
        "Subtree cost summary for an issue",
    ),
    (
        "/api/issues/{id}/feedback-votes",
        &["get", "post"],
        "List the signed-in user's feedback votes on an issue, and vote on what an agent wrote",
    ),
    (
        "/api/issues/{id}/feedback-traces",
        &["get"],
        "List feedback traces on an issue",
    ),
    (
        "/api/feedback-traces/{traceId}",
        &["get"],
        "Get a feedback trace by id",
    ),
    (
        "/api/companies/{cid}/budgets/overview",
        &["get"],
        "Company budget policies and open incidents",
    ),
    (
        "/api/companies/{cid}/budgets/policies",
        &["post"],
        "Upsert a budget policy",
    ),
    (
        "/api/companies/{cid}/budget-incidents/{incidentId}/resolve",
        &["post"],
        "Resolve a budget incident",
    ),
    (
        "/api/companies/{cid}/budgets",
        &["patch"],
        "Update a company's monthly budget",
    ),
    (
        "/api/companies/{cid}/cost-events",
        &["post"],
        "Record a cost event",
    ),
    (
        "/api/companies/{cid}/activity",
        &["get", "post"],
        "List and record company activity",
    ),
    (
        "/api/companies/{cid}/dashboard",
        &["get"],
        "Company dashboard summary",
    ),
    (
        "/api/companies/{cid}/recovery-observability",
        &["get"],
        "Company recovery observability report",
    ),
    (
        "/api/companies/{cid}/routines",
        &["get", "post"],
        "List and create routines in a company",
    ),
    (
        "/api/routines/{id}",
        &["get", "patch"],
        "Get or update a routine",
    ),
    ("/api/routines/{id}/run", &["post"], "Run a routine now"),
    (
        "/api/routines/{id}/triggers",
        &["post"],
        "Create a routine trigger",
    ),
    ("/api/routines/{id}/runs", &["get"], "List a routine's runs"),
    (
        "/api/routines/{id}/revisions",
        &["get"],
        "List a routine's revisions",
    ),
    (
        "/api/routines/{id}/revisions/{revisionId}/restore",
        &["post"],
        "Put a routine back as it was in a revision",
    ),
    (
        "/api/routine-triggers/{id}",
        &["patch", "delete"],
        "Change or delete a routine trigger",
    ),
    (
        "/api/routine-triggers/{id}/rotate-secret",
        &["post"],
        "Give a webhook trigger a new secret",
    ),
    (
        "/api/routines/{id}/description/annotations",
        &["get", "post"],
        "List or create routine description annotation threads",
    ),
    (
        "/api/routines/{id}/description/annotations/{threadId}",
        &["get", "patch"],
        "Get or update a routine description annotation thread",
    ),
    (
        "/api/routines/{id}/description/annotations/{threadId}/comments",
        &["post"],
        "Add a comment to a routine description annotation thread",
    ),
    (
        "/api/routines/{id}/description/annotations/{threadId}/comments/{commentId}/reactions/{reaction}",
        &["put", "delete"],
        "Set or clear a routine description annotation comment reaction",
    ),
    (
        "/api/routine-triggers/public/{publicId}/fire",
        &["post"],
        "Fire a routine from a public webhook trigger (HMAC-authenticated)",
    ),
    (
        "/api/companies/{cid}/chat-endpoints",
        &["get", "post"],
        "List and create chat endpoints",
    ),
    (
        "/api/chat-endpoints/{id}",
        &["get", "patch"],
        "Get or update a chat endpoint",
    ),
    (
        "/api/chat-endpoints/{id}/setup",
        &["post"],
        "Configure, verify, pause, resume, reconnect or remove a chat endpoint",
    ),
    (
        "/api/chat-endpoints/{id}/setup-secret",
        &["post"],
        "Generate a chat ingress signing/webhook secret (returned once)",
    ),
    (
        "/api/chat-endpoints/{id}/finish",
        &["post"],
        "Finish a chat endpoint's setup (bounded core)",
    ),
    (
        "/api/chat-endpoints/{id}/test-status",
        &["get"],
        "Get a chat endpoint's setup test status (bounded core)",
    ),
    (
        "/api/chat-endpoints/{id}/conversations",
        &["get"],
        "List a chat endpoint's conversations",
    ),
    (
        "/api/chat-endpoints/{id}/conversations/{conversationId}/publications",
        &["post"],
        "Publish to a chat conversation (deferred loud)",
    ),
    (
        "/api/chat-endpoints/{id}/publications/{publicationId}/replay",
        &["post"],
        "Send a failed message to a chat again",
    ),
    (
        "/api/chat-endpoints/{id}/publications/{publicationId}/resolve",
        &["post"],
        "Say what became of a message to a chat that nobody confirmed",
    ),
    (
        "/api/chat-endpoints/{id}/test",
        &["post"],
        "Finish the setup of a chat endpoint once its test message was answered",
    ),
    (
        "/api/chat-endpoints/{id}/slack/registration",
        &["post"],
        "Have Slack make the app of a chat endpoint",
    ),
    (
        "/api/chat-endpoints/{id}/slack/install",
        &["post"],
        "Begin to install the Slack app of a chat endpoint",
    ),
    (
        "/api/chat-endpoints/{id}/slack/resume",
        &["post"],
        "Connect a chat endpoint with its Slack app that is installed",
    ),
    (
        "/api/chat-endpoints/{id}/slack/test-message",
        &["post"],
        "Send yourself a message in Slack to try a chat endpoint",
    ),
    (
        "/api/companies/{cid}/slack/endpoints/{id}/capabilities",
        &["get"],
        "What the Slack app of a chat endpoint may do",
    ),
    (
        "/api/companies/{cid}/slack/tasks/{issueId}/tools",
        &["post"],
        "Read Slack for a task, with the rights of the person it is for",
    ),
    (
        "/api/chat-slack/oauth/callback",
        &["get"],
        "Where Slack sends people back to who installed an app",
    ),
    (
        "/api/chat-endpoints/{id}/activity",
        &["get"],
        "What came in and went out in a chat endpoint, the newest first",
    ),
    (
        "/api/chat-endpoints/{id}/deliveries/{deliveryId}/replay",
        &["post"],
        "Have the agent hear a message for which it could not be woken",
    ),
    (
        "/api/chat-endpoints/{id}/conversations/{conversationId}/publications/{publicationId}/status",
        &["get"],
        "Get chat publication batch status (staged; dispatch deferred loud)",
    ),
    (
        "/api/chat-endpoints/{id}/resources",
        &["get", "put"],
        "List or update a chat endpoint's resources (bounded core)",
    ),
    (
        "/api/chat-endpoints/{id}/principals",
        &["get"],
        "List a chat endpoint's external principals and identity links (bounded core)",
    ),
    (
        "/api/chat-endpoints/{id}/principals/{principalId}/link-intent",
        &["post"],
        "Create an identity-link intent for an external principal (bounded core)",
    ),
    (
        "/api/chat-endpoints/{id}/principals/{principalId}/link",
        &["delete"],
        "Revoke an external principal's identity link (bounded core)",
    ),
    (
        "/api/chat-identity-links/confirm",
        &["post"],
        "Confirm an identity link with a one-time token (bounded core)",
    ),
    (
        "/api/chat-identity-links/request-access",
        &["post"],
        "Request company access via an identity link (Slack self-service deferred loud)",
    ),
    (
        "/api/chat-identity-links/preview",
        &["get"],
        "Preview an identity-link request (bounded core)",
    ),
    (
        "/api/issues/{id}/chat-binding",
        &["get"],
        "Get an issue's chat binding",
    ),
    (
        "/api/chat-webhooks/{publicId}/{provider}",
        &["post"],
        "Chat provider webhook ingress (signature-authenticated)",
    ),
    ("/api/auth/sign-up", &["post"], "Create an account"),
    ("/api/auth/sign-in", &["post"], "Sign in"),
    ("/api/auth/sign-out", &["post"], "Sign out"),
    ("/api/auth/get-session", &["get"], "Current session"),
    (
        "/api/auth/profile",
        &["get", "patch"],
        "Current user's profile",
    ),
    (
        "/api/auth/board-claim",
        &["post"],
        "Create a board-claim link",
    ),
    (
        "/api/board-claim/{token}",
        &["get"],
        "Inspect a board-claim link",
    ),
    (
        "/api/board-claim/{token}/claim",
        &["post"],
        "Redeem a board-claim link",
    ),
    (
        "/api/companies/{cid}/secrets",
        &["get", "post"],
        "List or create company secrets",
    ),
    (
        "/api/companies/{cid}/secrets/resolve",
        &["post"],
        "Resolve a secret value for an agent",
    ),
    (
        "/api/companies/{cid}/secrets/catalog",
        &["get"],
        "List company-scope secret catalog metadata",
    ),
    (
        "/api/companies/{cid}/secrets/{id}",
        &["get", "patch", "delete"],
        "Get, update metadata for, or delete a secret",
    ),
    (
        "/api/companies/{cid}/secrets/{id}/rotate",
        &["post"],
        "Rotate a company-scope secret value",
    ),
    (
        "/api/companies/{cid}/secrets/{id}/usage",
        &["get"],
        "List a secret's binding usage",
    ),
    (
        "/api/secret-provider-configs/{id}",
        &["get", "patch", "delete"],
        "Read, change or remove a provider vault",
    ),
    (
        "/api/secret-provider-configs/{id}/default",
        &["post"],
        "Make a provider vault the default one",
    ),
    (
        "/api/secret-provider-configs/{id}/health",
        &["post"],
        "Check a provider vault",
    ),
    (
        "/api/secrets/{id}",
        &["patch", "delete"],
        "Change or delete a secret",
    ),
    (
        "/api/secrets/{id}/usage",
        &["get"],
        "List where a secret is used",
    ),
    (
        "/api/secrets/{id}/rotate",
        &["post"],
        "Give a secret a new value",
    ),
    // Phase 16 X2 (INT integration): board access-events list
    // and the reduced run-bound agent-me core (no secrets:read
    // decide, no redaction registry — contract section 6
    // deferred rows).
    (
        "/api/secrets/{id}/access-events",
        &["get"],
        "List a secret's access events (board)",
    ),
    (
        "/api/agents/me/secrets",
        &["get"],
        "List the current run-bound agent's bound secrets (reduced core)",
    ),
    (
        "/api/agents/me/secrets/{key}/value",
        &["post"],
        "Read a bound secret value for the current agent run (reduced core)",
    ),
    // Phase 17 Y2 (INT integration): secret proposals reduced
    // core (run-bound agent create/list/withdraw + board
    // list/approve/reject; no secrets:propose or
    // agent_config:update decide, no redaction registry —
    // contract section 6 deferred rows).
    (
        "/api/agents/me/secret-proposals",
        &["get", "post"],
        "List or create the current run-bound agent's secret proposals (reduced core)",
    ),
    (
        "/api/agents/me/secret-proposals/{id}",
        &["delete"],
        "Withdraw a secret proposal (reduced core)",
    ),
    (
        "/api/companies/{cid}/secret-proposals",
        &["get"],
        "List secret proposals in a company (reduced core)",
    ),
    (
        "/api/companies/{cid}/secret-proposals/{id}/approve",
        &["post"],
        "Approve a secret proposal (reduced core)",
    ),
    (
        "/api/companies/{cid}/secret-proposals/{id}/reject",
        &["post"],
        "Reject a secret proposal (reduced core)",
    ),
    ("/api/adapters", &["get"], "List concrete adapter types"),
    ("/api/adapters/install", &["post"], "Install an adapter"),
    (
        "/api/adapters/{type}",
        &["get", "patch", "delete"],
        "One adapter type, and whether new agents can have it",
    ),
    (
        "/api/adapters/{type}/override",
        &["patch"],
        "Pause what replaces a built-in adapter",
    ),
    (
        "/api/adapters/{type}/reload",
        &["post"],
        "Reload an installed adapter",
    ),
    (
        "/api/adapters/{type}/reinstall",
        &["post"],
        "Reinstall an installed adapter",
    ),
    (
        "/api/adapters/{type}/ui-parser.js",
        &["get"],
        "How an installed adapter shows its runs",
    ),
    (
        "/api/adapters/{type}/config-schema",
        &["get"],
        "Adapter config field schema",
    ),
    (
        "/api/companies/{cid}/adapters/{type}/models",
        &["get"],
        "List the models of an adapter type",
    ),
    (
        "/api/companies/{cid}/adapters/{type}/test-environment",
        &["post"],
        "Test whether an agent with these settings could work",
    ),
    (
        "/api/companies/{cid}/adapters/{type}/auth-signal",
        &["get"],
        "Tell whether a local program is signed in",
    ),
    (
        "/api/companies/{cid}/claude-oauth-token-status",
        &["get"],
        "Show which personal secret holds your sign-in to Claude",
    ),
    (
        "/api/agents/{id}/claude-login",
        &["post"],
        "Sign in to Claude Code on this machine",
    ),
    (
        "/api/companies/{cid}/adapters/{type}/detect-model",
        &["get"],
        "Show the model a local program is set to",
    ),
    (
        "/api/llms/agent-configuration.txt",
        &["get"],
        "Agent configuration index",
    ),
    (
        "/api/llms/agent-configuration/{adapterType}.txt",
        &["get"],
        "Agent configuration document",
    ),
    ("/api/llms/agent-icons.txt", &["get"], "Agent icon names"),
    (
        "/api/companies/{cid}/environments",
        &["get", "post"],
        "List and create environments in a company",
    ),
    (
        "/api/environments/{id}",
        &["get", "patch", "delete"],
        "Get, update, or delete an environment",
    ),
    (
        "/api/environments/{id}/blast-radius",
        &["get"],
        "Get an environment's blast radius for deletion",
    ),
    (
        "/api/environments/{id}/delete-blast-radius",
        &["get"],
        "Get an environment's delete blast radius",
    ),
    (
        "/api/environments/{id}/leases",
        &["get"],
        "List environment leases",
    ),
    (
        "/api/environment-leases/{leaseId}",
        &["get"],
        "Get an environment lease",
    ),
    (
        "/api/instance/settings",
        &["get", "patch"],
        "Get or update instance settings",
    ),
    (
        "/api/instance/settings/experimental",
        &["get", "patch"],
        "Get or update experimental instance settings",
    ),
    (
        "/api/instance/database-backups",
        &["post"],
        "Copy the database now",
    ),
    (
        "/api/instance/task-drain",
        &["get", "post", "delete"],
        "See, begin and end that new work of agents is held back",
    ),
    (
        "/api/instance/task-drain/status",
        &["post"],
        "The same for the cloud, which signs what it asks",
    ),
    (
        "/api/instance/lifecycle",
        &["get"],
        "Get instance lifecycle status",
    ),
    (
        "/api/instance/lifecycle/unarchive-primary",
        &["post"],
        "Unarchive the primary company",
    ),
    (
        "/api/instance/server-metrics",
        &["get"],
        "Get instance server metrics",
    ),
    (
        "/api/instance/settings/general",
        &["get", "patch"],
        "Get or update general instance settings",
    ),
    (
        "/api/instance/scheduler-heartbeats",
        &["get"],
        "List scheduler heartbeat agents",
    ),
    (
        "/api/issues/{id}/approvals",
        &["get", "post"],
        "List or link approvals for an issue",
    ),
    (
        "/api/issues/{id}/approvals/{approvalId}",
        &["delete"],
        "Unlink an approval from an issue",
    ),
    (
        "/api/approvals/{id}/issues",
        &["get"],
        "List issues linked to an approval",
    ),
    (
        "/api/approvals/{id}/comments",
        &["get", "post"],
        "List or add approval comments",
    ),
    (
        "/api/issues/{id}/documents",
        &["get"],
        "List issue documents",
    ),
    (
        "/api/issues/{id}/documents/{key}",
        &["get", "put", "delete"],
        "Get, upsert, or delete an issue document",
    ),
    (
        "/api/issues/{id}/documents/{key}/revisions",
        &["get"],
        "List an issue document's revisions",
    ),
    (
        "/api/issues/{id}/documents/{key}/revisions/{revisionId}",
        &["get"],
        "Get an issue document revision",
    ),
    (
        "/api/issues/{id}/documents/{key}/revisions/{revisionId}/restore",
        &["post"],
        "Restore an issue document revision",
    ),
    (
        "/api/issues/{id}/documents/{key}/lock",
        &["post"],
        "Lock an issue document",
    ),
    (
        "/api/issues/{id}/documents/{key}/unlock",
        &["post"],
        "Unlock an issue document",
    ),
    (
        "/api/companies/{cid}/issues/pull-request-work-products",
        &["get"],
        "List pull-request work products by issue",
    ),
    (
        "/api/issues/{id}/file-resources/list",
        &["get"],
        "List files of the workspaces of an issue",
    ),
    (
        "/api/issues/{id}/file-resources/resolve",
        &["get"],
        "Describe a workspace file or folder",
    ),
    (
        "/api/issues/{id}/file-resources/content",
        &["get"],
        "Read or download a workspace file",
    ),
    (
        "/api/issues/{id}/file-resources/availability",
        &["post"],
        "Say which of many workspace files can be opened",
    ),
    (
        "/api/issues/{id}/work-products",
        &["get", "post"],
        "List or create issue work products",
    ),
    (
        "/api/companies/{cid}/observability",
        &["get", "put", "delete"],
        "Read, save or remove where agents' programs tell what they do",
    ),
    (
        "/api/companies/{cid}/observability/status",
        &["get"],
        "Whether agents' programs tell somebody what they do",
    ),
    (
        "/api/companies/{cid}/observability/test",
        &["post"],
        "See whether that place takes a record and a span",
    ),
    (
        "/api/issues/{id}/low-trust/promotions",
        &["post"],
        "Let agents read what one without trust made and a person checked",
    ),
    (
        "/api/work-products/{id}",
        &["patch", "delete"],
        "Update or remove a work product",
    ),
    (
        "/api/issues/{id}/work-products/{workProductId}/review-document",
        &["post"],
        "Materialize a work product review document",
    ),
    (
        "/api/issues/{id}/documents/{key}/annotations",
        &["get", "post"],
        "List or create document annotation threads",
    ),
    (
        "/api/issues/{id}/documents/{key}/annotations/{threadId}",
        &["get", "patch"],
        "Get or update a document annotation thread",
    ),
    (
        "/api/issues/{id}/documents/{key}/annotations/{threadId}/comments",
        &["post"],
        "Add a comment to a document annotation thread",
    ),
    (
        "/api/issues/{id}/documents/{key}/annotations/{threadId}/comments/{commentId}/reactions/{reaction}",
        &["put", "delete"],
        "Set or remove an annotation comment reaction",
    ),
    (
        "/api/issues/{id}/related-work",
        &["get"],
        "Inbound and outbound issue references",
    ),
    (
        "/api/issues/{id}/interactions",
        &["get", "post"],
        "List or create issue thread interactions",
    ),
    (
        "/api/issues/{id}/interactions/{interactionId}/accept",
        &["post"],
        "Accept a confirmation interaction",
    ),
    (
        "/api/issues/{id}/interactions/{interactionId}/reject",
        &["post"],
        "Reject a confirmation interaction",
    ),
    (
        "/api/issues/{id}/interactions/{interactionId}/resolve-from-comment",
        &["post"],
        "Record what a person answered to a confirmation in a comment",
    ),
    (
        "/api/issues/{id}/interactions/{interactionId}/respond",
        &["post"],
        "Respond to an ask-user-questions interaction",
    ),
    (
        "/api/issues/{id}/interactions/{interactionId}/withdraw",
        &["post"],
        "Withdraw an issue thread interaction",
    ),
    (
        "/api/issues/{id}/interactions/{interactionId}/dismiss",
        &["post"],
        "Dismiss an issue thread interaction (board)",
    ),
    (
        "/api/issues/{id}/interactions/{interactionId}/skip",
        &["post"],
        "Skip an ask-user-questions interaction (board)",
    ),
    (
        "/api/issues/{id}/interactions/{interactionId}/cancel",
        &["post"],
        "Cancel an ask-user-questions interaction (board)",
    ),
    (
        "/api/issues/{id}/heartbeat-context",
        &["get"],
        "Get compact heartbeat context for an issue",
    ),
    (
        "/api/companies/{cid}/skills",
        &["get", "post"],
        "List or create (managed) a company skill",
    ),
    (
        "/api/companies/{cid}/skills/categories",
        &["get"],
        "Company skill category counts",
    ),
    (
        "/api/companies/{cid}/skills/{skillId}",
        &["get", "patch", "delete"],
        "Get, subset-update, or delete a company skill",
    ),
    (
        "/api/skills/catalog",
        &["get"],
        "List the embedded skills catalog",
    ),
    (
        "/api/skills/catalog/{catalogId}",
        &["get"],
        "Get a skills catalog entry by id, key, or slug",
    ),
    (
        "/api/teams/catalog",
        &["get"],
        "List the embedded teams catalog",
    ),
    (
        "/api/teams/catalog/{catalogId}",
        &["get"],
        "Get a teams catalog entry by id, key, or slug",
    ),
    (
        "/api/companies/{cid}/teams/catalog/installed",
        &["get"],
        "List installed teams in a company",
    ),
    (
        "/api/companies/{cid}/teams/catalog/{catalogId}/preview",
        &["post"],
        "Preview a teams catalog install plan",
    ),
    (
        "/api/companies/{cid}/teams/catalog/{catalogId}/install",
        &["post"],
        "Install a teams catalog entry (agents only, board-only)",
    ),
    (
        "/api/teams/catalog/{catalogId}/files",
        &["get"],
        "Read a vendored teams catalog file",
    ),
    (
        "/api/execution-workspaces/{id}",
        &["get"],
        "Get an execution workspace with runtime services",
    ),
    (
        "/api/issues/{id}/workspace",
        &["get", "put"],
        "Read and choose the workspace a task is worked on in",
    ),
    (
        "/api/execution-workspaces/{id}/workspace-operations",
        &["get"],
        "List what the commands of an execution workspace did",
    ),
    (
        "/api/heartbeat-runs/{run_id}/workspace-operations",
        &["get"],
        "List what the commands of a workspace did for a run",
    ),
    (
        "/api/workspace-operations/{id}/log",
        &["get"],
        "Read what a command of a workspace wrote",
    ),
    (
        "/api/companies/{cid}/execution-workspaces",
        &["get"],
        "List the execution workspaces of a company",
    ),
    (
        "/api/companies/{cid}/workspace-overview",
        &["get"],
        "Page through execution workspaces with their tasks and services",
    ),
    (
        "/api/workspace-preferences/me",
        &["get"],
        "Current user's workspace preferences",
    ),
    (
        "/api/companies/{cid}/project-environments",
        &["get"],
        "List compatible project environments and the caller's default",
    ),
    (
        "/api/projects/{id}/external-object-summary",
        &["get"],
        "Get external object status summary for a project",
    ),
    (
        "/api/companies/{cid}/workspace-preferences/me",
        &["put"],
        "Update current user's workspace preferences in a company",
    ),
    (
        "/api/companies/{cid}/remote-agent-profiles",
        &["get", "post"],
        "List or save remote agent profiles",
    ),
    (
        "/api/companies/{cid}/managed-agent-profiles",
        &["get", "post"],
        "List or save Claude managed agent profiles",
    ),
    (
        "/api/companies/{cid}/decision-queue-seed-rules",
        &["get"],
        "Rules of the queues that fill themselves",
    ),
    (
        "/api/companies/{cid}/decision-queues",
        &["get", "post"],
        "List or add queues of what waits for a person",
    ),
    (
        "/api/companies/{cid}/decision-queues/{key}",
        &["patch"],
        "Change a decision queue",
    ),
    (
        "/api/companies/{cid}/decision-queues/{key}/items",
        &["get", "post"],
        "List or add what is in a decision queue",
    ),
    (
        "/api/companies/{cid}/decision-queues/{key}/items/{sourceKind}/{sourceId}",
        &["delete"],
        "Take something out of a decision queue",
    ),
    (
        "/api/companies/{cid}/decision-triage/{sourceKind}/{sourceId}",
        &["get", "put"],
        "By when to decide something, or until when it is put off",
    ),
    (
        "/api/companies/{cid}/decision-retention/{sourceKind}/{sourceId}",
        &["patch"],
        "Keep what waits for a person in sight",
    ),
    (
        "/api/companies/{cid}/decision-retention/{sourceKind}/{sourceId}/archive",
        &["post"],
        "Lay aside what waits for a person",
    ),
    (
        "/api/companies/{cid}/decision-retention/{sourceKind}/{sourceId}/revive",
        &["post"],
        "Take back what was laid aside",
    ),
    (
        "/api/companies/{cid}/attention",
        &["get"],
        "Everything that waits for a person",
    ),
    (
        "/api/companies/{cid}/attention/summary",
        &["get"],
        "How much waits for a person",
    ),
    (
        "/api/companies/{cid}/attention/tasks",
        &["get"],
        "The tasks that wait for a person",
    ),
    (
        "/api/companies/{cid}/users/me/inbox-agent-policy",
        &["get", "put"],
        "Which agents may tidy the current user's inbox",
    ),
    (
        "/api/companies/{cid}/users/{userId}/inbox-agent-policy",
        &["get", "put"],
        "Which agents may tidy the inbox of a member",
    ),
    (
        "/api/companies/{cid}/workflows",
        &["get", "post"],
        "List or add workflow templates",
    ),
    (
        "/api/workflows/{id}",
        &["get", "patch"],
        "Read or change a workflow template",
    ),
    (
        "/api/issues/{id}/recovery-actions",
        &["get"],
        "List recovery actions for an issue",
    ),
    (
        "/api/issues/{id}/recovery-actions/resolve",
        &["post"],
        "Say what becomes of a task that stands still",
    ),
    (
        "/api/issues/{id}/recovery-actions/recover-workspace",
        &["post"],
        "Try again to recover the workspace of a run",
    ),
    (
        "/api/issues/{id}/recovery-actions/resume-workspace-finalization",
        &["post"],
        "Go on saving the files of a run",
    ),
    (
        "/api/issues/{id}/recovery-actions/confirm-run-stopped",
        &["post"],
        "Confirm that a run has stopped",
    ),
    (
        "/api/issues/{id}/recovery-actions/confirm-controller-stopped",
        &["post"],
        "Confirm that what steered a run has stopped",
    ),
    (
        "/api/issues/{id}/recovery-actions/confirm-owner-gone",
        &["post"],
        "Confirm that whoever held a workspace is gone",
    ),
    (
        "/api/issues/{id}/recovery-actions/retry-workspace-export",
        &["post"],
        "Try again to bring out the files of a run",
    ),
    (
        "/api/issues/{id}/recovery-actions/reconstruct-workspace",
        &["post"],
        "Make the workspace of a run again",
    ),
    (
        "/api/companies/{cid}/primary-agent/me",
        &["get", "put"],
        "Read or set the personal primary agent",
    ),
    (
        "/api/companies/{cid}/artifacts",
        &["get"],
        "List company artifacts",
    ),
    (
        "/api/companies/{cid}/feedback-traces",
        &["get"],
        "List company feedback traces",
    ),
    (
        "/api/companies/{cid}/users/{userSlug}/profile",
        &["get"],
        "User profile summary in a company",
    ),
    (
        "/api/sidebar-preferences/me",
        &["get", "put"],
        "Get and update current user's sidebar company order",
    ),
    (
        "/api/companies/{cid}/sidebar-preferences/me",
        &["get", "put"],
        "Get and update current user's sidebar project order in a company",
    ),
    (
        "/api/companies/{cid}/inbox-dismissals",
        &["get", "post"],
        "List and add current user's hidden inbox items in a company",
    ),
    (
        "/api/companies/{cid}/inbox-dismissals/{itemKey}",
        &["delete"],
        "Restore a hidden inbox item in a company",
    ),
    (
        "/api/companies/{cid}/recent-tasks/me",
        &["get", "post"],
        "List and record current user's recent tasks in a company",
    ),
    (
        "/api/companies/{cid}/recent-tasks/me/import",
        &["post"],
        "Import current user's recent tasks in a company",
    ),
    (
        "/api/companies/{cid}/recent-tasks/me/{issueId}",
        &["delete"],
        "Remove a task from current user's recent tasks in a company",
    ),
    (
        "/api/companies/{cid}/resource-memberships/me",
        &["get"],
        "Get current user's joined and starred resources in a company",
    ),
    (
        "/api/companies/{cid}/resource-memberships/me/projects/{projectId}",
        &["put"],
        "Update current user's project membership in a company",
    ),
    (
        "/api/companies/{cid}/resource-memberships/me/agents/{agentId}",
        &["put"],
        "Update current user's agent membership in a company",
    ),
    (
        "/api/companies/{cid}/resource-memberships/me/documents/{documentId}",
        &["put"],
        "Update current user's document membership in a company",
    ),
    (
        "/api/companies/{cid}/folders",
        &["get", "post"],
        "List and create routine and skill folders",
    ),
    (
        "/api/companies/{cid}/folders/ensure-my",
        &["post"],
        "Ensure the caller's personal skill folder",
    ),
    (
        "/api/companies/{cid}/folders/{folderId}",
        &["patch", "delete"],
        "Update and delete a routine or skill folder",
    ),
    (
        "/api/companies/{cid}/folders/items/move",
        &["post"],
        "Move a routine or skill to a folder",
    ),
    (
        "/api/companies/{cid}/folders/{folderId}/move",
        &["post"],
        "Reorder or reparent a folder",
    ),
    (
        "/api/companies/{cid}/events/ws",
        &["get"],
        "Company live events WebSocket",
    ),
    ("/api/plugins", &["get"], "List registered plugins"),
    (
        "/api/plugins/examples",
        &["get"],
        "List bundled plugin examples",
    ),
    (
        "/api/plugins/ui-contributions",
        &["get"],
        "List ready plugin UI contributions",
    ),
    (
        "/api/plugins/install",
        &["post"],
        "Install a plugin (execution deferred)",
    ),
    (
        "/api/plugins/{pluginId}",
        &["get", "delete"],
        "Get or remove a registered plugin",
    ),
    (
        "/api/plugins/{pluginId}/health",
        &["get"],
        "Plugin registry health checks",
    ),
    (
        "/api/plugins/{pluginId}/enable",
        &["post"],
        "Enable a plugin",
    ),
    (
        "/api/plugins/{pluginId}/disable",
        &["post"],
        "Disable a plugin",
    ),
    (
        "/api/plugins/{pluginId}/upgrade",
        &["post"],
        "Upgrade a plugin",
    ),
    (
        "/api/plugins/{pluginId}/config",
        &["get", "post"],
        "Get or save plugin config",
    ),
    (
        "/api/plugins/{pluginId}/config/test",
        &["post"],
        "Test plugin config against its worker",
    ),
    (
        "/api/plugins/{pluginId}/bridge/data",
        &["post"],
        "Fetch plugin bridge data",
    ),
    (
        "/api/plugins/{pluginId}/bridge/action",
        &["post"],
        "Run a plugin bridge action",
    ),
    (
        "/api/plugins/{pluginId}/data/{key}",
        &["post"],
        "Fetch plugin bridge data by key",
    ),
    (
        "/api/plugins/{pluginId}/actions/{key}",
        &["post"],
        "Run a plugin bridge action by key",
    ),
    (
        "/api/plugins/{pluginId}/bridge/stream/{channel}",
        &["get"],
        "Plugin bridge SSE stream (unwired)",
    ),
    (
        "/api/plugins/{pluginId}/logs",
        &["get"],
        "List plugin log entries",
    ),
    (
        "/api/plugins/{pluginId}/jobs/{jobId}/runs",
        &["get"],
        "List plugin job runs",
    ),
    (
        "/api/plugins/{pluginId}/jobs/{jobId}/trigger",
        &["post"],
        "Trigger a plugin job manually",
    ),
    (
        "/api/plugins/{pluginId}/webhooks/{endpointKey}",
        &["post"],
        "Receive a plugin webhook delivery",
    ),
    (
        "/api/plugins/{pluginId}/dashboard",
        &["get"],
        "Get aggregated plugin dashboard data",
    ),
    (
        "/api/plugins/{pluginId}/jobs",
        &["get"],
        "List plugin job definitions",
    ),
    (
        "/api/plugins/{pluginId}/companies/{companyId}/local-folders",
        &["get"],
        "List plugin trusted local folders",
    ),
    (
        "/api/plugins/{pluginId}/companies/{companyId}/local-folders/{folderKey}/status",
        &["get"],
        "Get plugin local folder status",
    ),
    (
        "/api/plugins/{pluginId}/companies/{companyId}/local-folders/{folderKey}/validate",
        &["post"],
        "Validate a plugin local folder path",
    ),
    (
        "/api/plugins/{pluginId}/companies/{companyId}/local-folders/{folderKey}",
        &["put"],
        "Configure a plugin trusted local folder",
    ),
    (
        "/api/plugins/{id}/start",
        &["post"],
        "Start a plugin worker",
    ),
    ("/api/plugins/{id}/stop", &["post"], "Stop a plugin worker"),
    (
        "/api/plugins/{id}/restart",
        &["post"],
        "Restart a plugin worker",
    ),
    (
        "/api/plugins/{id}/companies/{cid}/start",
        &["post"],
        "Start a plugin worker for a company",
    ),
    (
        "/api/plugins/{id}/companies/{cid}/stop",
        &["post"],
        "Stop a plugin worker for a company",
    ),
    (
        "/api/plugins/{id}/companies/{cid}/restart",
        &["post"],
        "Restart a plugin worker for a company",
    ),
    (
        "/api/plugins/{id}/api",
        &["get", "post"],
        "Call a plugin scoped API route (root)",
    ),
    (
        "/api/plugins/{id}/api/{*path}",
        &["get", "post"],
        "Call a plugin scoped API route",
    ),
    (
        "/_plugins/{id}/ui/{*path}",
        &["get"],
        "Serve plugin UI asset",
    ),
    // Phase 10 (INT integration): finance (S6), responsibilities
    // (S1), decisions (S2), cases (S3), portability (S4), skills
    // (S7), runner spike (S9). Adapters stay untouched (S9.4).
    (
        "/api/companies/{cid}/finance-events",
        &["get", "post"],
        "List or record finance events (board-only)",
    ),
    (
        "/api/companies/{cid}/accounting/invoices",
        &["get", "post"],
        "List or import billing invoices",
    ),
    (
        "/api/companies/{cid}/accounting/invoices/{invoiceId}",
        &["get"],
        "Get a billing invoice with reconciliation",
    ),
    (
        "/api/companies/{cid}/costs/finance-events",
        &["get"],
        "List finance events (costs alias)",
    ),
    (
        "/api/companies/{cid}/costs/finance-summary",
        &["get"],
        "Finance cost summary (board-only)",
    ),
    (
        "/api/companies/{cid}/accounting/health",
        &["get"],
        "Accounting health (board-only)",
    ),
    (
        "/api/companies/{cid}/accounting/inspect",
        &["get"],
        "Accounting inspection (board-only)",
    ),
    (
        "/api/companies/{cid}/accounting/events/{event}/adjustments",
        &["get", "post"],
        "See how a cost was corrected, and correct it",
    ),
    (
        "/api/companies/{companyId}/ai-connections/local/attempts",
        &["post"],
        "Start to sign in to an AI plan on this server",
    ),
    (
        "/api/companies/{companyId}/ai-connections/local/attempts/{sessionId}",
        &["delete"],
        "Call off a sign-in to an AI plan",
    ),
    (
        "/api/companies/{companyId}/ai-connections/local/attempts/{sessionId}/code",
        &["post"],
        "Give the program the code from the page of the provider",
    ),
    (
        "/api/companies/{companyId}/ai-connections/local/check",
        &["post"],
        "How far a sign-in to an AI plan is",
    ),
    (
        "/api/companies/{companyId}/ai-connections/local",
        &["post"],
        "Save the AI plan that somebody signed in to",
    ),
    (
        "/api/companies/{companyId}/ai-connections/login/{sessionId}",
        &["get"],
        "The connection that came of a sign-in",
    ),
    (
        "/api/companies/{companyId}/ai-connections/login/{sessionId}/setup",
        &["get"],
        "What a sign-in is for",
    ),
    (
        "/api/companies/{cid}/costs/subscriptions",
        &["get"],
        "What plans cost by the month, and what was used of them",
    ),
    (
        "/api/companies/{cid}/costs/subscriptions/refresh",
        &["post"],
        "Look up which plans are behind the connections",
    ),
    (
        "/api/companies/{cid}/costs/subscriptions/{plan}",
        &["patch"],
        "Set what a plan costs",
    ),
    (
        "/api/companies/{cid}/costs/subscriptions/{plan}/link",
        &["post"],
        "Say that two plans are one",
    ),
    (
        "/api/companies/{cid}/costs/quota-windows",
        &["get"],
        "How much of the plans is used up",
    ),
    (
        "/api/companies/{cid}/accounting/provider-costs/import",
        &["post"],
        "Book what OpenAI or Anthropic says that projects cost",
    ),
    (
        "/api/companies/{cid}/accounting/retry",
        &["post"],
        "Book again what a run cost",
    ),
    (
        "/api/companies/{cid}/costs/retry-accounting",
        &["post"],
        "Book again what a run cost",
    ),
    (
        "/api/companies/{cid}/accounting/repair",
        &["post"],
        "Record an accounting repair audit (board-only)",
    ),
    (
        "/api/companies/{cid}/costs/finance-by-biller",
        &["get"],
        "Finance costs grouped by biller (board-only)",
    ),
    (
        "/api/companies/{cid}/costs/finance-by-kind",
        &["get"],
        "Finance costs grouped by kind (board-only)",
    ),
    (
        "/api/companies/{cid}/responsibility-areas",
        &["get", "post"],
        "List or create responsibility areas",
    ),
    (
        "/api/responsibility-areas/{id}",
        &["patch", "delete"],
        "Update or delete a responsibility area",
    ),
    (
        "/api/companies/{cid}/responsibilities",
        &["get", "post"],
        "List or create responsibilities",
    ),
    (
        "/api/responsibilities/{id}",
        &["get", "patch", "delete"],
        "Get, update, or delete a responsibility",
    ),
    (
        "/api/companies/{cid}/responsibility-links/lookup",
        &["get"],
        "Look up responsibilities filed under a target",
    ),
    (
        "/api/responsibilities/{id}/links",
        &["post"],
        "Link a responsibility to a target",
    ),
    (
        "/api/responsibilities/{id}/links/{link_id}",
        &["delete"],
        "Unlink a responsibility link",
    ),
    (
        "/api/companies/{cid}/responsibilities/automation",
        &["get"],
        "How much of the work under each responsibility runs by itself",
    ),
    (
        "/api/routines/{id}/standing-check-results",
        &["post"],
        "Say what a standing check found (its agent)",
    ),
    (
        "/api/companies/{cid}/responsibilities/status-reports",
        &["get"],
        "How each active responsibility of a person stands",
    ),
    (
        "/api/responsibilities/{id}/status-report",
        &["get", "post"],
        "How a responsibility stands, and writing that",
    ),
    (
        "/api/responsibilities/{id}/status-report/request",
        &["post"],
        "Ask the agent that reports on a responsibility for an update",
    ),
    (
        "/api/companies/{cid}/responsibility-dashboard",
        &["get"],
        "How a person's dashboard and the conversation about it stand",
    ),
    (
        "/api/companies/{cid}/responsibility-dashboard/conversation",
        &["post"],
        "Talk to an agent about one's own dashboard",
    ),
    (
        "/api/issues/{id}/dashboard-changes",
        &["post"],
        "Propose changes in a conversation about a dashboard (its agent)",
    ),
    (
        "/api/issues/{id}/dashboard-changes/{interactionId}/accept",
        &["post"],
        "Accept proposed dashboard changes, or some of them",
    ),
    (
        "/api/issues/{id}/dashboard-changes/{interactionId}/decline",
        &["post"],
        "Say that proposed dashboard changes are not right",
    ),
    (
        "/api/companies/{cid}/responsibility-dashboard/versions",
        &["get"],
        "List the saved versions of a person's dashboard",
    ),
    (
        "/api/responsibility-dashboard-versions/{id}/restore",
        &["post"],
        "Put a person's dashboard back to a saved version",
    ),
    (
        "/api/issues/{id}/routine-suggestions",
        &["post"],
        "Offer to repeat a finished task as a routine (its agent)",
    ),
    (
        "/api/issues/{id}/routine-suggestions/{interactionId}/accept",
        &["post"],
        "Make the routine that the agent of a task offered",
    ),
    (
        "/api/issues/{id}/routine-suggestions/{interactionId}/decline",
        &["post"],
        "Say that a task is not to be repeated",
    ),
    (
        "/api/issues/{id}/repeat-as-routine",
        &["post"],
        "Make a routine of a task",
    ),
    (
        "/api/companies/{companyId}/decision-model",
        &["get", "put"],
        "The model that answers small questions for the server",
    ),
    (
        "/api/companies/{companyId}/decision-model/availability",
        &["get"],
        "Whether the caller can use that model",
    ),
    (
        "/api/companies/{companyId}/decision-model/test",
        &["post"],
        "Ask that model a sample question, which costs a little",
    ),
    (
        "/api/companies/{companyId}/decision-model/history",
        &["get"],
        "What that model was asked for, and the cost",
    ),
    (
        "/api/companies/{companyId}/fast-response",
        &["get", "put"],
        "The model that writes short acknowledgements",
    ),
    (
        "/api/companies/{companyId}/fast-response/models",
        &["get"],
        "The models that a shared connection offers for that",
    ),
    (
        "/api/companies/{companyId}/fast-response/availability",
        &["get"],
        "Whether the caller can use that model",
    ),
    (
        "/api/companies/{companyId}/fast-response/test",
        &["post"],
        "Let that model write a sample, which costs a little",
    ),
    (
        "/api/companies/{companyId}/fast-response/history",
        &["get"],
        "What that model was asked for, and the cost",
    ),
    (
        "/api/companies/{company_id}/responsibilities/summary",
        &["get"],
        "In a few sentences, where all that a person is responsible for stands",
    ),
    (
        "/api/responsibilities/{id}/summary",
        &["get"],
        "In a few sentences, what affects the number of a responsibility",
    ),
    (
        "/api/issues/{id}/automation-conversation",
        &["get", "post"],
        "The conversation about automating a task",
    ),
    (
        "/api/issues/{id}/automation-proposals",
        &["post"],
        "Propose how a task is automated (the agent of the conversation)",
    ),
    (
        "/api/issues/{id}/automation-proposals/{interactionId}/accept",
        &["post"],
        "Accept a proposed automation, which makes its routine",
    ),
    (
        "/api/issues/{id}/automation-proposals/{interactionId}/decline",
        &["post"],
        "Say that a proposed automation is not right",
    ),
    (
        "/api/responsibilities/{id}/bar-conversation",
        &["get", "post"],
        "The conversation about how a responsibility is measured",
    ),
    (
        "/api/issues/{id}/bar-proposals",
        &["post"],
        "Propose how a responsibility is measured (the agent of the conversation)",
    ),
    (
        "/api/issues/{id}/bar-proposals/{interactionId}/accept",
        &["post"],
        "Accept a proposed bar, with the metrics that are kept",
    ),
    (
        "/api/issues/{id}/bar-proposals/{interactionId}/decline",
        &["post"],
        "Say that a proposed bar is not right",
    ),
    (
        "/api/responsibilities/{id}/file",
        &["post"],
        "File work under a responsibility, or move it there",
    ),
    (
        "/api/responsibilities/{id}/unfile",
        &["post"],
        "Take work out of a responsibility",
    ),
    (
        "/api/responsibilities/{id}/delegate",
        &["post"],
        "Give an agent a task under a responsibility",
    ),
    (
        "/api/responsibilities/{id}/runs",
        &["get"],
        "Recent runs under a responsibility",
    ),
    (
        "/api/responsibilities/{id}/metrics",
        &["get", "put"],
        "What a responsibility is measured by",
    ),
    (
        "/api/responsibilities/{id}/metrics/{metric}",
        &["patch", "delete"],
        "Draw a metric in another way, or take it away",
    ),
    (
        "/api/responsibilities/{id}/metrics/{metric}/readings",
        &["post"],
        "Record or correct a reading of a metric",
    ),
    (
        "/api/companies/{cid}/decisions",
        &["get", "post"],
        "List or create decisions in a company",
    ),
    (
        "/api/companies/{cid}/decision-archive-proposals",
        &["post"],
        "Ask a person whether decisions that waited for long can be laid aside",
    ),
    (
        "/api/companies/{cid}/decision-bundles",
        &["post"],
        "Create a decision bundle",
    ),
    (
        "/api/companies/{cid}/decisions/stats",
        &["get"],
        "Decision statistics for a company",
    ),
    ("/api/decisions/{id}", &["get"], "Get a decision"),
    (
        "/api/decisions/{id}/decide",
        &["post"],
        "Decide a decision (signed-spec verified)",
    ),
    (
        "/api/decisions/{id}/dismiss",
        &["post"],
        "Dismiss a decision",
    ),
    ("/api/decisions/{id}/cancel", &["post"], "Cancel a decision"),
    (
        "/api/companies/{cid}/cases",
        &["get", "post"],
        "List or create cases in a company",
    ),
    (
        "/api/companies/{cid}/cases/types",
        &["get"],
        "List case types",
    ),
    ("/api/cases/{id}", &["get", "patch"], "Get or update a case"),
    (
        "/api/cases/{id}/links",
        &["post"],
        "Link a case to an issue",
    ),
    ("/api/cases/{id}/events", &["get"], "List a case's events"),
    (
        "/api/companies/{cid}/case-handoffs",
        &["post"],
        "Start a case, hand it over with its task, or close it",
    ),
    (
        "/api/cases/{id}/handoffs",
        &["get"],
        "List to whom a case was handed over",
    ),
    (
        "/api/cases/{id}/handoffs/{hid}/retry",
        &["post"],
        "Try at once to hand a case over",
    ),
    (
        "/api/cases/{id}/handoffs/{hid}/cancel",
        &["post"],
        "Call the handing over of a case off",
    ),
    (
        "/api/cases/{id}/documents/{key}",
        &["get", "put", "delete"],
        "Get, upsert, or delete a case document",
    ),
    (
        "/api/cases/{id}/documents/{key}/lock",
        &["post"],
        "Lock a case document",
    ),
    (
        "/api/cases/{id}/documents/{key}/unlock",
        &["post"],
        "Unlock a case document",
    ),
    (
        "/api/cases/{id}/documents/{key}/revisions",
        &["get"],
        "List a case document's revisions",
    ),
    (
        "/api/cases/{id}/documents/{key}/revisions/{revisionId}/restore",
        &["post"],
        "Restore a case document revision",
    ),
    (
        "/api/companies/{cid}/labels",
        &["get", "post"],
        "List or create labels in a company",
    ),
    ("/api/labels/{id}", &["delete"], "Delete a label"),
    (
        "/api/issues/{issue_id}/cases",
        &["get"],
        "List cases linked to an issue",
    ),
    (
        "/api/companies/{cid}/export/fidelity",
        &["get"],
        "Get a company export fidelity report",
    ),
    (
        "/api/companies/{cid}/export",
        &["post"],
        "Export a company (CEO-gated)",
    ),
    (
        "/api/companies/{cid}/exports",
        &["post"],
        "Export a company (CEO-gated)",
    ),
    (
        "/api/companies/{cid}/exports/preview",
        &["post"],
        "Preview a company export",
    ),
    (
        "/api/companies/import",
        &["post"],
        "Bring in a company from a package, also as a new one",
    ),
    (
        "/api/companies/import/preview",
        &["post"],
        "Show what a package would bring in",
    ),
    (
        "/api/companies/import/jobs/{jobId}",
        &["get"],
        "See what became of an import",
    ),
    (
        "/api/companies/import/transfers",
        &["post"],
        "Begin to upload a package in parts, or go on with it",
    ),
    (
        "/api/companies/import/transfers/{id}",
        &["get"],
        "See which parts of a package are still missing",
    ),
    (
        "/api/companies/import/transfers/{id}/parts/{position}",
        &["put"],
        "Upload one part of a package",
    ),
    (
        "/api/companies/import/transfers/{id}/preview",
        &["post"],
        "Show what an uploaded package would bring in",
    ),
    (
        "/api/companies/import/transfers/{id}/apply",
        &["post"],
        "Bring in an uploaded package",
    ),
    (
        "/api/companies/{cid}/imports/preview",
        &["post"],
        "Preview a company import",
    ),
    (
        "/api/companies/{cid}/imports/apply",
        &["post"],
        "Apply a company import (agent-safe, board-only)",
    ),
    (
        "/api/companies/{cid}/skills/{skillId}/star",
        &["post", "delete"],
        "Star or unstar a company skill",
    ),
    (
        "/api/companies/{cid}/skills/{skillId}/comments",
        &["get", "post"],
        "List or create skill comments",
    ),
    (
        "/api/companies/{cid}/skills/{skillId}/comments/{commentId}",
        &["patch", "delete"],
        "Update or delete a skill comment",
    ),
    (
        "/api/companies/{cid}/skills/{skillId}/versions",
        &["get", "post"],
        "List or create skill versions",
    ),
    (
        "/api/companies/{cid}/skills/{skillId}/versions/{versionId}",
        &["get"],
        "Get a skill version",
    ),
    (
        "/api/companies/{cid}/skills/{skillId}/fork-precheck",
        &["get"],
        "Fork precheck for a company skill",
    ),
    (
        "/api/companies/{cid}/skills/{skillId}/fork",
        &["post"],
        "Fork a company skill",
    ),
    (
        "/api/companies/{cid}/skills/{skillId}/files",
        &["get", "patch", "delete"],
        "Read, publish, or delete a company skill file",
    ),
    (
        "/api/companies/{cid}/skills/{skillId}/rename",
        &["post"],
        "Rename a company skill",
    ),
    (
        "/api/companies/{companyId}/skills/import",
        &["post"],
        "Import legacy skills from a local path (remote arms deferred)",
    ),
    (
        "/api/companies/{companyId}/skill-sources",
        &["get", "post"],
        "List or manually create a company skill source",
    ),
    (
        "/api/companies/{companyId}/skill-sources/project-repositories",
        &["get"],
        "List project repositories and skill import status",
    ),
    (
        "/api/companies/{companyId}/skill-sources/adopt-project",
        &["post"],
        "Adopt a project repository as a skill source (202 binding)",
    ),
    (
        "/api/companies/{companyId}/skill-sources/{sourceId}/settings",
        &["patch"],
        "Patch skill source settings (automatic updates)",
    ),
    (
        "/api/companies/{companyId}/skill-sources/{sourceId}",
        &["get", "patch", "delete"],
        "Get a visible company skill source; patch saves the selection, delete disconnects it",
    ),
    (
        "/api/companies/{companyId}/skill-sources/discover",
        &["post"],
        "Discover skills in a GitHub repository (JSON or NDJSON stream)",
    ),
    (
        "/api/companies/{companyId}/skill-sources/preview",
        &["post"],
        "Preview one file of a discovered skill package at a pinned commit",
    ),
    (
        "/api/companies/{companyId}/skill-sources/{sourceId}/branches",
        &["get"],
        "List branches of a skill source repository",
    ),
    (
        "/api/companies/{companyId}/skill-sources/repositories",
        &["get"],
        "List GitHub repositories reachable through company connections",
    ),
    (
        "/api/companies/{companyId}/skill-sources/{sourceId}/refresh",
        &["post"],
        "Manually refresh a skill source from its repository",
    ),
    (
        "/api/companies/{cid}/skills/{skillId}/update-status",
        &["get"],
        "Check whether a tracked skill has an upstream update",
    ),
    (
        "/api/companies/{cid}/skills/{skillId}/update-diff",
        &["get"],
        "Diff a tracked skill against its latest upstream revision",
    ),
    (
        "/api/skills/catalog/{catalogId}/files",
        &["get"],
        "Read one file of a shipped catalog skill",
    ),
    (
        "/api/companies/{cid}/skills/install-catalog",
        &["post"],
        "Install a shipped catalog skill into the company",
    ),
    (
        "/api/companies/{cid}/skills/browse-project",
        &["post"],
        "Browse a project workspace folder for local skills",
    ),
    (
        "/api/companies/{cid}/skills/scan-projects",
        &["post"],
        "Scan project workspaces for local skills and optionally import them",
    ),
    (
        "/api/companies/{cid}/skills/{skillId}/audit",
        &["post"],
        "Audit a local-path or catalog-managed skill and persist the result",
    ),
    (
        "/api/companies/{cid}/skills/{skillId}/reset",
        &["post"],
        "Reset a catalog-managed skill to its pinned origin",
    ),
    (
        "/api/companies/{cid}/skills/{skillId}/install-update",
        &["post"],
        "Install the latest upstream update of a tracked skill",
    ),
    (
        "/api/companies/{companyId}/tools/connections",
        &["get", "post"],
        "List or create tool connections in a company",
    ),
    (
        "/api/tool-connections/{connectionId}",
        &["get", "patch", "delete"],
        "Get, update, or archive one tool connection",
    ),
    (
        "/api/tool-connections/{id}/catalog",
        &["get"],
        "List a tool connection catalog",
    ),
    (
        "/api/tool-connections/{id}/catalog/refresh",
        &["post"],
        "Refresh a tool connection catalog",
    ),
    (
        "/api/tool-connections/{id}/health-check",
        &["post"],
        "Health-check a tool connection",
    ),
    (
        "/runtime-tools/github/credentials",
        &["post"],
        "Resolve managed GitHub credentials for a run",
    ),
    (
        "/runtime-tools/connections/search",
        &["post"],
        "Search connections (runtime token)",
    ),
    (
        "/runtime-tools/connections/request",
        &["post"],
        "Request a connection (runtime token)",
    ),
    (
        "/mcp/runtime-tools",
        &["get", "post"],
        "Runtime-tools MCP endpoint",
    ),
    (
        "/api/connection-intents/{interactionId}/setup-options",
        &["get"],
        "Connection intent setup options",
    ),
    (
        "/api/connection-intents/{interactionId}/phase",
        &["post"],
        "Update connection intent phase",
    ),
    (
        "/api/connection-intents/{interactionId}/complete",
        &["post"],
        "Complete a connection intent",
    ),
    (
        "/api/agents/{id}/connection-intents/{interactionId}/adopt",
        &["post"],
        "Have an agent work with an AI account",
    ),
    (
        "/api/connection-intents/{interactionId}/decline",
        &["post"],
        "Decline a connection intent",
    ),
    (
        "/.well-known/oauth-protected-resource",
        &["get"],
        "OAuth protected-resource metadata",
    ),
    (
        "/.well-known/oauth-protected-resource/mcp/paperclip",
        &["get"],
        "OAuth protected-resource metadata (endpoint-scoped)",
    ),
    (
        "/.well-known/oauth-authorization-server",
        &["get"],
        "OAuth authorization-server metadata",
    ),
    ("/mcp/setup", &["get"], "Public MCP setup page (HTML)"),
    (
        "/mcp/setup.md",
        &["get"],
        "Public MCP setup instructions (Markdown)",
    ),
    (
        "/mcp/oauth/register",
        &["post"],
        "Dynamic client registration",
    ),
    (
        "/mcp/oauth/device_authorization",
        &["post"],
        "Device authorization request",
    ),
    (
        "/mcp/oauth/authorize",
        &["get"],
        "Authorization request entry (redirects to consent)",
    ),
    ("/mcp/oauth/token", &["post"], "OAuth token endpoint"),
    ("/mcp/oauth/revoke", &["post"], "OAuth token revocation"),
    (
        "/mcp/paperclip",
        &["post"],
        "Public MCP endpoint (personal assistant)",
    ),
    (
        "/api/mcp/setup",
        &["get"],
        "MCP setup JSON for the signed-in user",
    ),
    (
        "/api/mcp/device",
        &["get"],
        "Describe a device authorization by user code",
    ),
    (
        "/api/mcp/device/consent",
        &["post"],
        "Approve or deny a device authorization",
    ),
    (
        "/api/mcp/requests/{id}",
        &["get"],
        "Describe a pending connection request",
    ),
    (
        "/api/mcp/requests/{id}/consent",
        &["post"],
        "Approve or deny a connection request",
    ),
    (
        "/api/mcp/connections",
        &["get"],
        "List the signed-in user's assistant connections",
    ),
    (
        "/api/mcp/connections/{id}",
        &["delete"],
        "Revoke an assistant connection",
    ),
    (
        "/api/companies/{companyId}/mcp-skills",
        &["get"],
        "List MCP connection skills for review (board)",
    ),
    (
        "/api/companies/{companyId}/mcp-skills/{skillId}/content",
        &["get"],
        "Read a reviewed MCP skill's SKILL.md (board)",
    ),
    (
        "/api/companies/{companyId}/mcp-skills/{skillId}/approve",
        &["post"],
        "Approve an MCP connection skill manifest (board)",
    ),
    (
        "/api/companies/{companyId}/mcp-skills/{skillId}/decline",
        &["post"],
        "Decline an MCP connection skill (board)",
    ),
    (
        "/api/agents/me/mcp-skills/{skillId}/files",
        &["get"],
        "Read an approved MCP skill file (active agent run)",
    ),
    (
        "/api/issues/{issueId}/mcp-app-views",
        &["get"],
        "List MCP App views for a task (board)",
    ),
    (
        "/api/issues/{issueId}/mcp-app-views/{viewId}",
        &["get"],
        "Read an MCP App view document (board)",
    ),
    (
        "/api/issues/{issueId}/mcp-app-views/{viewId}/tool-calls",
        &["post"],
        "Call a tool from an MCP App view (board)",
    ),
    (
        "/api/issues/{issueId}/mcp-app-views/{viewId}/model-context",
        &["put"],
        "Update an MCP App view's model context (board)",
    ),
    (
        "/api/issues/{issueId}/mcp-app-views/{viewId}/messages",
        &["post"],
        "Attribute a comment to an MCP App view (board)",
    ),
    (
        "/api/issues/{issueId}/tool-call-progress",
        &["get"],
        "Latest tool-call progress snapshots for a task (board)",
    ),
    (
        "/api/tool-connections/{id}/stored-content",
        &["get"],
        "Stored content inventory for a tool connection",
    ),
    (
        "/api/tool-connections/{id}/stored-content/deletion",
        &["get", "post"],
        "Request or read a stored-content deletion",
    ),
    (
        "/api/tool-connections/{connectionId}/aggregator/apps",
        &["get"],
        "List aggregator apps for a tool connection",
    ),
    (
        "/api/tool-connections/{connectionId}/aggregator/apps/sync",
        &["post"],
        "Sync aggregator apps for a tool connection",
    ),
    (
        "/api/tool-connections/{connectionId}/aggregator/apps/refresh",
        &["post"],
        "Refresh aggregator apps for a tool connection",
    ),
    (
        "/api/tool-connections/{connectionId}/aggregator/discovery",
        &["put"],
        "Configure aggregator discovery credentials",
    ),
    (
        "/api/tool-connections/{connectionId}/composio/apps",
        &["get"],
        "List Composio apps for a tool connection",
    ),
    (
        "/api/tool-connections/{connectionId}/composio/apps/sync",
        &["post"],
        "Sync Composio apps for a tool connection",
    ),
    (
        "/api/tool-connections/{connectionId}/composio/apps/refresh",
        &["post"],
        "Refresh Composio apps for a tool connection",
    ),
    (
        "/api/tool-connections/{connectionId}/composio/apps/{toolkit}/accounts",
        &["post"],
        "Manage a Composio app account",
    ),
    (
        "/api/tool-connections/{connectionId}/composio/apps/{toolkit}/setup",
        &["post"],
        "Set up a Composio app connection",
    ),
    (
        "/api/companies/{companyId}/tools/apps/{connectionId}/finalize-oauth-access",
        &["post"],
        "Finalize OAuth access for a tool connection",
    ),
    (
        "/api/tool-connections/{connectionId}/reconnect",
        &["post"],
        "Reconnect a tool connection with replacement credentials",
    ),
    (
        "/api/companies/{companyId}/tools/examples/{exampleId}/install",
        &["post"],
        "Install a tool example fixture",
    ),
    (
        "/api/companies/{companyId}/tools/examples/{exampleId}/smoke",
        &["post"],
        "Run smoke checks for an installed tool example",
    ),
    (
        "/api/companies/{companyId}/tools/apps/{connectionId}/finish",
        &["post"],
        "Finish tool app connection setup",
    ),
    (
        "/api/tool-connections/{connectionId}/sign-in/cancel",
        &["post"],
        "Cancel a tool connection first sign-in",
    ),
    (
        "/api/companies/{cid}/tools/profiles",
        &["get", "post"],
        "List or create tool profiles in a company",
    ),
    (
        "/api/companies/{cid}/tools/profiles/summary",
        &["get"],
        "Tool profile summaries for a company",
    ),
    (
        "/api/companies/{cid}/tools/profiles/{id}/bind",
        &["post"],
        "Bind a tool profile to a target",
    ),
    (
        "/api/companies/{cid}/tools/profiles/{id}/unbind",
        &["post"],
        "Unbind a tool profile from a target",
    ),
    (
        "/api/companies/{cid}/tools/profiles/effective/agents/{agentId}",
        &["get"],
        "Effective tool profile access for an agent",
    ),
    (
        "/api/companies/{cid}/tools/policies",
        &["get", "post"],
        "List or create tool policies in a company",
    ),
    (
        "/api/companies/{cid}/tools/policies/reorder",
        &["post"],
        "Reorder tool policies",
    ),
    (
        "/api/companies/{cid}/tools/policies/{policyId}/duplicate",
        &["post"],
        "Duplicate a tool policy",
    ),
    (
        "/api/companies/{cid}/tools/policies/{policyId}",
        &["patch", "delete"],
        "Update or delete a tool policy",
    ),
    (
        "/api/companies/{cid}/tools/trust-rules",
        &["get"],
        "List tool trust rules",
    ),
    (
        "/api/companies/{cid}/tools/trust-rules/{policyId}/revoke",
        &["post"],
        "Revoke a tool trust rule",
    ),
    (
        "/api/companies/{cid}/tools/policy/test",
        &["post"],
        "Test a tool access decision",
    ),
    (
        "/api/companies/{cid}/tools/gateways",
        &["get", "post"],
        "List or create named MCP gateways in a company",
    ),
    (
        "/api/tool-gateway/gateways/{gatewayId}",
        &["patch"],
        "Update a named MCP gateway",
    ),
    (
        "/api/tool-gateway/gateways/{gatewayId}/tokens",
        &["post"],
        "Create a named gateway token",
    ),
    (
        "/api/tool-gateway/gateway-tokens/{tokenId}/reveal",
        &["post"],
        "Reveal a pending gateway token value",
    ),
    (
        "/api/tool-gateway/gateway-tokens/{tokenId}/revoke",
        &["post"],
        "Revoke a gateway token",
    ),
    (
        "/mcp/gateways/{gatewayPublicId}",
        &["get", "post"],
        "MCP protocol for a named gateway (bearer-authorized)",
    ),
    (
        "/api/tool-gateway/gateways/{gatewayId}/mcp",
        &["get", "post"],
        "MCP protocol for a named gateway by id (bearer-authorized)",
    ),
    (
        "/api/tool-gateway/runtime-slots",
        &["get"],
        "List active tool runtime slots",
    ),
    (
        "/api/tool-gateway/runtime-slots/{slotId}/stop",
        &["post"],
        "Stop a tool runtime slot (gateway)",
    ),
    (
        "/api/tool-gateway/runtime-slots/{slotId}/restart",
        &["post"],
        "Restart a tool runtime slot (gateway)",
    ),
    (
        "/api/tool-gateway/sessions",
        &["post"],
        "Create a tool gateway session",
    ),
    (
        "/api/tool-gateway/sessions/{sessionId}/revoke",
        &["post"],
        "Revoke a tool gateway session",
    ),
    (
        "/api/tool-gateway/tools",
        &["get"],
        "List tools for the gateway session in the token header",
    ),
    (
        "/api/tool-gateway/tools/call",
        &["post"],
        "Call a tool through the gateway session in the token header",
    ),
    (
        "/api/tool-connections/{id}/profile-configuration",
        &["get"],
        "Saved profile configuration for a tool connection",
    ),
    (
        "/api/tool-connections/{id}/installs",
        &["get", "put"],
        "List or replace tool connection installs",
    ),
    (
        "/api/tool-profiles/{id}/new-tools",
        &["get"],
        "Pending new tools for a tool profile",
    ),
    (
        "/api/tool-profiles/{id}",
        &["patch", "delete"],
        "Update or delete a tool profile",
    ),
    (
        "/api/tool-profiles/{id}/duplicate",
        &["post"],
        "Duplicate a tool profile",
    ),
    (
        "/api/tool-profiles/{id}/new-tools/review",
        &["post"],
        "Review pending new tools for a tool profile",
    ),
    (
        "/api/tool-profiles/{id}/entries",
        &["post"],
        "Add an entry to a tool profile",
    ),
    (
        "/api/tool-profile-entries/{id}",
        &["patch", "delete"],
        "Update or delete a tool profile entry",
    ),
    (
        "/api/companies/{cid}/skills/{skillId}/test-inputs",
        &["get", "post"],
        "List or create skill test inputs",
    ),
    (
        "/api/companies/{cid}/skills/{skillId}/test-inputs/{inputId}",
        &["patch", "delete"],
        "Update or delete a skill test input",
    ),
    (
        "/api/companies/{cid}/agent-setup-progress",
        &["post"],
        "Create an agent setup progress handoff",
    ),
    (
        "/api/agent-setup-progress/{id}",
        &["get"],
        "Read a setup checklist",
    ),
    (
        "/api/agent-setup-progress/{id}/checklist",
        &["put"],
        "Set the agent setup checklist",
    ),
    (
        "/api/agent-setup-progress/{id}/items/{key}",
        &["post"],
        "Update one agent setup checklist item",
    ),
    (
        "/api/agent-setup-progress/{id}/finish",
        &["post"],
        "Finish the agent setup checklist",
    ),
    (
        "/api/companies/{cid}/chats/{agentRef}",
        &["get", "post"],
        "Your chat with an agent",
    ),
    (
        "/api/agents/me/chat/messages",
        &["post"],
        "Write to the person you work for",
    ),
    (
        "/api/companies/{cid}/chats/{agentRef}/onboarding",
        &["post"],
        "Open the onboarding chat with an agent",
    ),
    (
        "/api/companies/{cid}/chats/{agentRef}/onboarding/greeting",
        &["post"],
        "Prepare the onboarding greeting",
    ),
    (
        "/api/companies/{cid}/onboarding-seed",
        &["post"],
        "Apply the onboarding seed",
    ),
    (
        "/api/companies/{cid}/prompt-injection-prevention",
        &["get", "put"],
        "Get or update prompt injection prevention settings",
    ),
    (
        "/api/companies/{cid}/prompt-injection-prevention/models",
        &["get"],
        "List OpenRouter models for prompt injection prevention",
    ),
    (
        "/api/companies/{cid}/prompt-injection-prevention/test",
        &["post"],
        "Run the prompt injection prevention settings test",
    ),
    (
        "/api/companies/{cid}/skill-test-run-templates",
        &["get", "post"],
        "List or create skill test run templates",
    ),
    (
        "/api/companies/{cid}/skill-test-run-templates/{templateId}",
        &["patch", "delete"],
        "Update or delete a skill test run template",
    ),
    (
        "/api/companies/{cid}/skills/{skillId}/test-runs",
        &["get", "post"],
        "List or create skill test runs",
    ),
    (
        "/api/companies/{cid}/skills/{skillId}/test-runs/{runId}",
        &["get", "delete"],
        "Get or delete a skill test run",
    ),
    (
        "/api/companies/{cid}/skills/{skillId}/test-runs/{runId}/cancel",
        &["post"],
        "Cancel a skill test run",
    ),
    (
        "/api/companies/{cid}/tools/examples",
        &["get"],
        "Built-in tool examples for a company",
    ),
    (
        "/api/companies/{cid}/tool-icons",
        &["get"],
        "Stored provider tool icons for a company",
    ),
    (
        "/api/companies/{cid}/tools/applications",
        &["get", "post"],
        "List or create tool applications in a company",
    ),
    (
        "/api/tool-applications/{id}",
        &["patch", "delete"],
        "Update or delete one tool application",
    ),
    (
        "/api/companies/{cid}/skill-policy",
        &["get", "put", "delete"],
        "Get, replace, or reset the company skill policy",
    ),
    (
        "/api/companies/{cid}/skill-policy/evaluate",
        &["post"],
        "Evaluate the company skill policy",
    ),
    (
        "/api/tools/oauth/client-metadata",
        &["get"],
        "OAuth client ID metadata document (public)",
    ),
    (
        "/api/runner/v1/connect/{runId}",
        &["get"],
        "Runner spike WebSocket connect (ticket-proof auth)",
    ),
    // Phase 12 (INT integration): case annotations (S4) and
    // access management (S2). Chat endpoints (S1) rows sit with
    // the routine-webhook block above.
    (
        "/api/cases/{id}/documents/{key}/annotations",
        &["get", "post"],
        "List or create case document annotation threads",
    ),
    (
        "/api/cases/{id}/documents/{key}/annotations/{threadId}",
        &["get", "patch"],
        "Get or update a case annotation thread",
    ),
    (
        "/api/cases/{id}/documents/{key}/annotations/{threadId}/comments",
        &["post"],
        "Add a comment to a case annotation thread",
    ),
    (
        "/api/cases/{id}/documents/{key}/annotations/{threadId}/comments/{commentId}/reactions/{reaction}",
        &["put", "delete"],
        "Set or remove a reaction on a case annotation comment",
    ),
    (
        "/api/bootstrap/claim",
        &["post"],
        "Claim first instance admin (browser session)",
    ),
    (
        "/api/companies/{cid}/invites",
        &["get", "post"],
        "List or create company invites",
    ),
    (
        "/api/invites/{inviteId}/revoke",
        &["post"],
        "Revoke a company invite",
    ),
    (
        "/api/invites/{token}",
        &["get"],
        "Get an invite by public token",
    ),
    (
        "/api/invites/{token}/accept",
        &["post"],
        "Accept an invite by public token",
    ),
    (
        "/api/companies/{cid}/openclaw/invite-prompt",
        &["post"],
        "Generate an OpenClaw invite prompt (CEO agent or board)",
    ),
    (
        "/api/companies/{cid}/join-requests",
        &["get"],
        "List company join requests",
    ),
    (
        "/api/companies/{cid}/join-requests/{requestId}/approve",
        &["post"],
        "Approve a company join request",
    ),
    (
        "/api/companies/{cid}/join-requests/{requestId}/reject",
        &["post"],
        "Reject a company join request",
    ),
    (
        "/api/join-requests/{requestId}/claim-api-key",
        &["post"],
        "Claim an agent API key with the claim secret",
    ),
    (
        "/api/companies/{cid}/members",
        &["get"],
        "List company members",
    ),
    (
        "/api/companies/{cid}/user-directory",
        &["get"],
        "Search the company user directory",
    ),
    (
        "/api/companies/{cid}/members/{memberId}",
        &["patch"],
        "Update a company member",
    ),
    (
        "/api/companies/{cid}/members/{memberId}/role-and-grants",
        &["patch"],
        "Update a member role and grants (rank-clamped)",
    ),
    (
        "/api/companies/{cid}/members/{memberId}/permissions",
        &["patch"],
        "Update a member permissions",
    ),
    (
        "/api/companies/{cid}/members/{memberId}/archive",
        &["post"],
        "Archive a company member",
    ),
    ("/api/admin/users", &["get"], "List admin users"),
    (
        "/api/admin/users/{userId}/promote-instance-admin",
        &["post"],
        "Promote a user to instance admin",
    ),
    (
        "/api/admin/users/{userId}/demote-instance-admin",
        &["post"],
        "Demote an instance admin",
    ),
    (
        "/api/admin/users/{userId}/company-access",
        &["get", "put"],
        "Get or set a user's company access",
    ),
    (
        "/api/board-api-keys",
        &["get", "post"],
        "List or create board API keys",
    ),
    (
        "/api/board-api-keys/{keyId}",
        &["delete"],
        "Revoke a board API key",
    ),
    (
        "/api/cli-auth/revoke-current",
        &["post"],
        "Revoke the current board API key",
    ),
    // Phase 13 (INT integration): secret providers/configs and
    // user-secret definitions + me values (Lane S), issue
    // diagnostics/activity/presence and interaction verdicts
    // (Lane I), invite onboarding and CLI-auth challenges
    // (Lane A). Chat (Lane C) adds no new route or method.
    (
        "/api/companies/{cid}/secret-providers",
        &["get"],
        "List secret provider descriptors",
    ),
    (
        "/api/companies/{cid}/secret-providers/health",
        &["get"],
        "Global secret provider health",
    ),
    (
        "/api/companies/{cid}/secret-provider-configs",
        &["get", "post"],
        "List or create secret provider configs",
    ),
    (
        "/api/companies/{cid}/secret-provider-configs/discovery/preview",
        &["post"],
        "Preview provider secret discovery (deferred loud)",
    ),
    (
        "/api/companies/{cid}/secret-provider-configs/{id}",
        &["get", "patch", "delete"],
        "Get, update, or delete a secret provider config",
    ),
    (
        "/api/companies/{cid}/secret-provider-configs/{id}/default",
        &["post"],
        "Set the default secret provider config",
    ),
    (
        "/api/companies/{cid}/secret-provider-configs/{id}/health",
        &["post"],
        "Check a secret provider config's health",
    ),
    (
        "/api/companies/{cid}/secrets/remote-import/preview",
        &["post"],
        "Preview a remote secret import (deferred loud)",
    ),
    (
        "/api/companies/{cid}/secrets/remote-import",
        &["post"],
        "Import remote secrets (deferred loud)",
    ),
    (
        "/api/companies/{cid}/user-secret-definitions",
        &["get", "post"],
        "List or create user secret definitions",
    ),
    (
        "/api/companies/{cid}/user-secret-definitions/{definitionId}",
        &["patch", "delete"],
        "Update or delete a user secret definition",
    ),
    (
        "/api/companies/{cid}/user-secret-definitions/{definitionId}/coverage",
        &["get"],
        "Get user secret definition coverage",
    ),
    (
        "/api/companies/{cid}/me/user-secrets",
        &["get", "post"],
        "List or create the current user's secrets",
    ),
    (
        "/api/companies/{cid}/me/user-secrets/{secretId}",
        &["patch", "delete"],
        "Update or delete the current user's secret",
    ),
    (
        "/api/companies/{cid}/me/user-secrets/{secretId}/rotate",
        &["post"],
        "Rotate the current user's secret value",
    ),
    (
        "/api/issues/{ref}/diagnostics/blockers",
        &["get"],
        "Blocker diagnostics for an issue",
    ),
    (
        "/api/issues/{ref}/diagnostics/wakes",
        &["get"],
        "Wake diagnostics for an issue",
    ),
    (
        "/api/issues/{id}/tree-control/preview",
        &["post"],
        "Preview issue subtree control (board-only)",
    ),
    (
        "/api/issues/{id}/tree-control/state",
        &["get"],
        "Get the effective subtree pause (board-only)",
    ),
    (
        "/api/issues/{id}/tree-holds",
        &["get", "post"],
        "List or create issue tree holds (board-only)",
    ),
    (
        "/api/issues/{id}/tree-holds/{holdId}",
        &["get"],
        "Get an issue tree hold and its snapshot (board-only)",
    ),
    (
        "/api/issues/{id}/tree-holds/{holdId}/release",
        &["post"],
        "Release an issue tree hold (board-only)",
    ),
    (
        "/api/issues/{ref}/diagnostics/subtree",
        &["get"],
        "Subtree diagnostics for an issue",
    ),
    (
        "/api/issues/{ref}/activity",
        &["get"],
        "Activity views for an issue",
    ),
    ("/api/issues/{ref}/runs", &["get"], "Runs for an issue"),
    (
        "/api/issues/{ref}/context-usage",
        &["get"],
        "Context usage for an issue",
    ),
    (
        "/api/heartbeat-runs/{runId}/issues",
        &["get"],
        "Issues for a heartbeat run",
    ),
    (
        "/api/issues/{ref}/recent-comments",
        &["get"],
        "Recent comments for an issue",
    ),
    (
        "/api/issues/{id}/external-objects",
        &["get"],
        "External objects linked to an issue",
    ),
    (
        "/api/issues/{id}/external-object-summary",
        &["get"],
        "External object summary for an issue",
    ),
    (
        "/api/companies/{companyId}/issues/external-object-summaries",
        &["post"],
        "Batch external object summaries for company issues",
    ),
    (
        "/api/issues/{id}/external-objects/refresh",
        &["post"],
        "Refresh external objects linked to an issue",
    ),
    (
        "/api/issues/{id}/queued-comments",
        &["get"],
        "Queued comments for an issue",
    ),
    (
        "/api/issues/{id}/queued-comments/order",
        &["put"],
        "Reorder queued comments for an issue",
    ),
    (
        "/api/issues/{id}/queued-comments/{commentId}",
        &["patch", "delete"],
        "Edit or discard a queued comment",
    ),
    (
        "/api/issues/{id}/queued-comments/interrupt",
        &["post"],
        "Stop the run at work so that queued comments are heard at once",
    ),
    (
        "/api/issues/{id}/queued-comments/{commentId}/steer",
        &["post"],
        "Have the run at work hear a queued comment within its turn",
    ),
    (
        "/api/issues/{ref}/runner-goal",
        &["get"],
        "Which goal the session of an agent has on a task, or why none",
    ),
    (
        "/api/issues/{ref}/runner-goal/actions",
        &["post"],
        "Set, pause or clear the goal of a session",
    ),
    (
        "/api/onboarding/telemetry",
        &["post"],
        "Check what the browser tells of somebody's first steps",
    ),
    (
        "/api/issues/{ref}/context/compact",
        &["post"],
        "Have the agent of a task compact its context",
    ),
    (
        "/api/companies/{cid}/issues/chat-bootstrap",
        &["get"],
        "Chat bootstrap for company issues",
    ),
    (
        "/api/issues/{ref}/chat-bootstrap",
        &["get"],
        "Chat bootstrap for an issue",
    ),
    (
        "/api/companies/{cid}/chats",
        &["get"],
        "List my company chats",
    ),
    (
        "/api/issues/{id}/chat-handoffs",
        &["get"],
        "Chat handoffs for a conversation",
    ),
    (
        "/api/issues/{id}/decision-receipts",
        &["get"],
        "Decision receipts for a conversation",
    ),
    (
        "/api/issues/{id}/pending-questions",
        &["get"],
        "Pending questions for a conversation",
    ),
    (
        "/api/issues/{id}/read",
        &["post", "delete"],
        "Mark an issue read or unread",
    ),
    (
        "/api/issues/{id}/inbox-archive",
        &["post", "delete"],
        "Archive or unarchive an issue from the inbox",
    ),
    (
        "/api/issues/{id}/interactions/{interactionId}/verdicts",
        &["post"],
        "Submit interaction item verdicts",
    ),
    (
        "/api/invites/{token}/logo",
        &["get"],
        "Get the logo of the inviting company (public token)",
    ),
    (
        "/api/companies/{cid}/assets/images",
        &["post"],
        "Upload a file",
    ),
    (
        "/api/companies/{cid}/logo",
        &["post"],
        "Upload a company logo",
    ),
    (
        "/api/companies/{cid}/branding",
        &["patch"],
        "Change the name, description or logo of a company",
    ),
    (
        "/api/companies/{cid}/issues/{issueId}/attachments",
        &["post"],
        "Upload a file for a task",
    ),
    (
        "/api/issues/{id}/attachments",
        &["get"],
        "List the files of a task",
    ),
    (
        "/api/attachments/{id}",
        &["delete"],
        "Delete a file of a task",
    ),
    (
        "/api/attachments/{id}/content",
        &["get"],
        "Read a file of a task",
    ),
    (
        "/api/cases/{id}/attachments",
        &["post"],
        "Attach a file to a case",
    ),
    (
        "/api/assets/{id}/content",
        &["get"],
        "Read an uploaded file",
    ),
    (
        "/api/invites/{token}/onboarding",
        &["get"],
        "Get the invite onboarding manifest (public token)",
    ),
    (
        "/api/skills/available",
        &["get"],
        "List the skills that come with Paperclip",
    ),
    (
        "/api/skills/index",
        &["get"],
        "List the skills for work with Paperclip",
    ),
    (
        "/api/skills/{name}",
        &["get"],
        "Read a skill that comes with Paperclip",
    ),
    (
        "/api/invites/{token}/skills/index",
        &["get"],
        "List the skills for an invited agent (public token)",
    ),
    (
        "/api/invites/{token}/skills/{name}",
        &["get"],
        "Read the skill for an invited agent (public token)",
    ),
    (
        "/api/invites/{token}/test-resolution",
        &["get"],
        "Test whether the server reaches an address on the internet (public token)",
    ),
    (
        "/api/invites/{token}/onboarding.txt",
        &["get"],
        "Get the invite onboarding document (public token)",
    ),
    (
        "/api/cli-auth/challenges",
        &["post"],
        "Create a CLI auth challenge (public)",
    ),
    (
        "/api/cli-auth/challenges/{id}",
        &["get"],
        "Poll a CLI auth challenge (public)",
    ),
    (
        "/api/cli-auth/challenges/{id}/approve",
        &["post"],
        "Approve a CLI auth challenge (board)",
    ),
    (
        "/api/cli-auth/challenges/{id}/cancel",
        &["post"],
        "Cancel a CLI auth challenge (public)",
    ),
    (
        "/api/cli-auth/me",
        &["get"],
        "Current board user snapshot for CLI auth",
    ),
    // Phase 14 (INT integration): no new route or method. The
    // request_item_verdicts create kind widens the existing
    // interactions POST payload; the create_issue decision effect
    // executes inside the existing decide POST. No catalog row
    // changes.
    // Phase 15 (INT integration): no new route or method. The
    // skills DELETE now executes behind the board gate with
    // protected and in-use guards rechecked inside the delete
    // transaction (its "delete" summary above stands); the
    // cancel_issue_tree decision effect executes inside the
    // existing decide POST, so the decide summary is unchanged.
    // No catalog row delta.
    // Phase 16 (INT integration): X1 adds no new route or method
    // (the origin halves execute inside the existing create and
    // decide POSTs, so the decide summary is unchanged). X2 adds
    // the three rows after the secrets usage row above: the
    // board access-events list and the reduced run-bound
    // agent-me core (no secrets:read decide and no redaction
    // registry exist in Rust — contract section 6 deferred
    // rows, loud divergences; the "(reduced core)" summaries
    // above state that bound and claim no parity).
    // Phase 17 (INT integration): Y1 adds no new route or
    // method (the create_issue origin alignment executes
    // inside the existing create and decide POSTs, so those
    // summaries are unchanged). Y2 adds the five rows after
    // the agent-me value row above: the secret-proposals
    // reduced core (no decide gates — D1/D2 — and no
    // redaction registry, interaction card, resolution
    // notifications, or delivery-work expiry exist in Rust;
    // user-scope and non-local-provider parts answer loud
    // 422 — contract section 6 deferred rows, loud
    // divergences; the "(reduced core)" summaries above
    // state that bound and claim no parity). The agent
    // create/list pair shares one catalog row (house style:
    // one row per path), so the delta is 5 paths / 6 ops.
];

/// `GET /api/openapi.json`: the static OpenAPI 3.1 document generated
/// from [`ROUTE_CATALOG`]. Not exempt from the auth middleware.
async fn openapi_json() -> Json<Value> {
    let mut paths = serde_json::Map::new();
    for (path, methods, summary) in ROUTE_CATALOG {
        let mut operations = serde_json::Map::new();
        for method in *methods {
            operations.insert(
                (*method).to_owned(),
                json!({
                    "summary": summary,
                    "responses": { "200": { "description": "OK" } },
                }),
            );
        }
        paths.insert((*path).to_owned(), Value::Object(operations));
    }
    Json(json!({
        "openapi": "3.1.0",
        "info": {
            "title": "Paperclip API",
            "version": env!("CARGO_PKG_VERSION"),
        },
        "paths": paths,
    }))
}

async fn auth_me(actor: Actor) -> Result<Json<Value>, ApiError> {
    match actor {
        Actor::Board {
            user_id, source, ..
        } => Ok(Json(json!({
            "type": "board",
            "userId": user_id,
            "source": source.as_str(),
        }))),
        Actor::Agent {
            agent_id,
            company_id,
            responsible_user_id,
            ..
        } => Ok(Json(json!({
            "type": "agent",
            "agentId": agent_id.to_string(),
            "companyId": company_id.to_string(),
            "responsibleUserId": responsible_user_id,
        }))),
        Actor::None => Err(ApiError::unauthorized("authentication required")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drawn_characters_are_for_anybody() {
        let path = "/api/agent-avatars/cap-v1/deep-tide/rest.png";
        assert!(is_auth_exempt(&Method::GET, path));
        assert!(is_auth_exempt(&Method::HEAD, path));
        assert!(!is_auth_exempt(&Method::PUT, path));
        for other in [
            "/api/agent-avatars/",
            "/api/agent-avatars/cap-v1/rest.png",
            "/api/agent-avatars/cap-v1//rest.png",
            "/api/agent-avatars/cap-v1/deep-tide/rest.png/more",
            "/api/companies/a/agents/b/avatar",
        ] {
            assert!(!is_auth_exempt(&Method::GET, other), "{other}");
        }
    }

    // Phase 13 exemption shapes (Lane A/T4 pin): onboarding token
    // GETs, CLI-auth create/poll/cancel public; approve and
    // `/cli-auth/me` stay authenticated.
    #[test]
    fn phase13_public_shapes_are_auth_exempt() {
        let uuid = "3f6b2a1e-8c4d-4e5f-9a0b-1c2d3e4f5a6b";
        assert!(is_auth_exempt(
            &Method::GET,
            "/api/invites/some-token/onboarding"
        ));
        assert!(is_auth_exempt(
            &Method::GET,
            "/api/invites/some-token/onboarding.txt"
        ));
        assert!(is_auth_exempt(&Method::GET, "/api/invites/some-token/logo"));
        for below in ["skills/index", "skills/paperclip", "test-resolution"] {
            let path = format!("/api/invites/some-token/{below}");
            assert!(is_auth_exempt(&Method::GET, &path), "{path}");
            assert!(!is_auth_exempt(&Method::POST, &path), "{path}");
        }
        assert!(is_auth_exempt(&Method::POST, "/api/cli-auth/challenges"));
        assert!(is_auth_exempt(
            &Method::GET,
            &format!("/api/cli-auth/challenges/{uuid}")
        ));
        assert!(is_auth_exempt(
            &Method::POST,
            &format!("/api/cli-auth/challenges/{uuid}/cancel")
        ));
    }

    #[test]
    fn phase13_authenticated_shapes_are_not_exempt() {
        let uuid = "3f6b2a1e-8c4d-4e5f-9a0b-1c2d3e4f5a6b";
        // Method and suffix must match exactly.
        assert!(!is_auth_exempt(
            &Method::POST,
            "/api/invites/some-token/onboarding"
        ));
        assert!(!is_auth_exempt(&Method::GET, "/api/cli-auth/challenges"));
        assert!(!is_auth_exempt(&Method::GET, "/api/invites/a/b/onboarding"));
        assert!(!is_auth_exempt(&Method::GET, "/api/invites//onboarding"));
        assert!(!is_auth_exempt(&Method::GET, "/api/invites//logo"));
        for path in [
            "/api/invites//skills/index",
            "/api/invites/a/skills/",
            "/api/invites/a/skills/b/c",
            "/api/invites/a/b/skills/c",
            "/api/invites//test-resolution",
            "/api/skills/index",
        ] {
            assert!(!is_auth_exempt(&Method::GET, path), "{path}");
        }
        assert!(!is_auth_exempt(
            &Method::POST,
            "/api/invites/some-token/logo"
        ));
        assert!(!is_auth_exempt(
            &Method::GET,
            "/api/invites/some-token/onboarding/extra"
        ));
        // Poll/cancel ids must be a single UUID segment.
        assert!(!is_auth_exempt(
            &Method::GET,
            "/api/cli-auth/challenges/not-a-uuid"
        ));
        assert!(!is_auth_exempt(
            &Method::POST,
            "/api/cli-auth/challenges/not-a-uuid/cancel"
        ));
        // Approve and the board snapshot stay authenticated.
        assert!(!is_auth_exempt(
            &Method::POST,
            &format!("/api/cli-auth/challenges/{uuid}/approve")
        ));
        assert!(!is_auth_exempt(&Method::GET, "/api/cli-auth/me"));
    }

    // W4-24 agent setup progress shapes: the three token writes
    // are exempt (handler self-authenticates); board create and
    // wrong-method/wrong-shape forms stay authenticated.
    #[test]
    fn w4_24_agent_setup_progress_shapes_are_auth_exempt() {
        let id = "3f6b2a1e-8c4d-4e5f-9a0b-1c2d3e4f5a6b";
        assert!(is_auth_exempt(
            &Method::PUT,
            &format!("/api/agent-setup-progress/{id}/checklist")
        ));
        assert!(is_auth_exempt(
            &Method::POST,
            &format!("/api/agent-setup-progress/{id}/items/aws-creds")
        ));
        assert!(is_auth_exempt(
            &Method::POST,
            &format!("/api/agent-setup-progress/{id}/finish")
        ));
        // Malformed ids still reach the handler (its own 404).
        assert!(is_auth_exempt(
            &Method::PUT,
            "/api/agent-setup-progress/nope/checklist"
        ));
        assert!(!is_auth_exempt(
            &Method::POST,
            &format!("/api/companies/{id}/agent-setup-progress")
        ));
        assert!(!is_auth_exempt(
            &Method::GET,
            &format!("/api/agent-setup-progress/{id}/checklist")
        ));
        assert!(!is_auth_exempt(
            &Method::POST,
            &format!("/api/agent-setup-progress/{id}/checklist")
        ));
        assert!(!is_auth_exempt(
            &Method::PUT,
            &format!("/api/agent-setup-progress/{id}/finish")
        ));
        assert!(!is_auth_exempt(
            &Method::POST,
            &format!("/api/agent-setup-progress/{id}/items/a/b")
        ));
        assert!(!is_auth_exempt(
            &Method::POST,
            &format!("/api/agent-setup-progress/{id}/items/")
        ));
    }

    // Phase 23 security fix: the identity-link preview carries
    // its one-time capability token as `?token=`; the request
    // log span must never write that query (a log reader could
    // replay the token at confirm within its TTL).
    #[test]
    fn identity_preview_token_query_is_not_logged() {
        let uri: axum::http::Uri = "/api/chat-identity-links/preview?token=SECRETTOKEN"
            .parse()
            .expect("uri");
        let shown = request_log_uri(&uri);
        assert_eq!(shown, "/api/chat-identity-links/preview");
        assert!(!shown.contains("SECRETTOKEN"));
    }

    #[test]
    fn request_log_uri_keeps_other_forms() {
        // Ordinary queries keep the full form.
        let uri: axum::http::Uri = "/api/chat-endpoints?status=active".parse().expect("uri");
        assert_eq!(request_log_uri(&uri), "/api/chat-endpoints?status=active");
        // Live-events keeps its pre-existing redaction.
        let uri: axum::http::Uri = "/api/companies/abc/events/ws?token=SECRET"
            .parse()
            .expect("uri");
        assert_eq!(request_log_uri(&uri), "/api/companies/abc/events/ws");
        // The preview predicate is exact-match only.
        assert!(is_identity_link_preview_path(
            "/api/chat-identity-links/preview"
        ));
        assert!(!is_identity_link_preview_path(
            "/api/chat-identity-links/preview/"
        ));
        assert!(!is_identity_link_preview_path(
            "/api/chat-identity-links/previewx"
        ));
        assert!(!is_identity_link_preview_path(
            "/api/chat-identity-links/confirm"
        ));
    }

    #[test]
    fn request_log_uri_redacts_token_on_arbitrary_paths() {
        // Invite-style shape: the query pair drops and the
        // segment matches pinned template 3.
        let uri: axum::http::Uri = "/api/invites/pending?token=SECRET".parse().expect("uri");
        assert_eq!(request_log_uri(&uri), "/api/invites");
        // CLI-auth-poll-style shape.
        let uri: axum::http::Uri =
            "/api/cli-auth/challenges/123e4567-e89b-12d3-a456-426614174000?token=SECRET"
                .parse()
                .expect("uri");
        assert_eq!(
            request_log_uri(&uri),
            "/api/cli-auth/challenges/123e4567-e89b-12d3-a456-426614174000"
        );
        // WS-style shape on a non-path-only path keeps neighbours.
        let uri: axum::http::Uri = "/api/some/ws?token=SECRET&channel=general"
            .parse()
            .expect("uri");
        assert_eq!(request_log_uri(&uri), "/api/some/ws?channel=general");
        // Token among ordinary params: only the token pair drops.
        let uri: axum::http::Uri = "/api/foo?status=active&token=SECRET&page=2"
            .parse()
            .expect("uri");
        assert_eq!(request_log_uri(&uri), "/api/foo?status=active&page=2");
    }

    #[test]
    fn request_log_uri_redacts_code_param() {
        let uri: axum::http::Uri = "/api/board-claim/abc?code=SECRET&next=/home"
            .parse()
            .expect("uri");
        assert_eq!(request_log_uri(&uri), "/api/board-claim?next=/home");
        let uri: axum::http::Uri = "/api/board-claim/abc?CODE=SECRET".parse().expect("uri");
        assert_eq!(request_log_uri(&uri), "/api/board-claim");
    }

    #[test]
    fn request_log_uri_redacts_secret_path_segments() {
        // All six pinned templates drop the segment, bare and
        // with a composing query.
        for (input, expected) in [
            ("/api/board-claim/SECRETTOKEN", "/api/board-claim"),
            (
                "/api/board-claim/SECRETTOKEN?next=/home",
                "/api/board-claim?next=/home",
            ),
            (
                "/api/board-claim/SECRETTOKEN?token=SECRET&next=/home",
                "/api/board-claim?next=/home",
            ),
            (
                "/api/board-claim/SECRETTOKEN/claim",
                "/api/board-claim/claim",
            ),
            (
                "/api/board-claim/SECRETTOKEN/claim?next=/home",
                "/api/board-claim/claim?next=/home",
            ),
            (
                "/api/board-claim/SECRETTOKEN/claim?code=SECRET",
                "/api/board-claim/claim",
            ),
            ("/api/invites/SECRETTOKEN", "/api/invites"),
            (
                "/api/invites/SECRETTOKEN?status=active",
                "/api/invites?status=active",
            ),
            ("/api/invites/SECRETTOKEN/accept", "/api/invites/accept"),
            (
                "/api/invites/SECRETTOKEN/accept?token=SECRET",
                "/api/invites/accept",
            ),
            ("/api/invites/SECRETTOKEN/logo", "/api/invites/logo"),
            (
                "/api/invites/SECRETTOKEN/skills/index",
                "/api/invites/skills/index",
            ),
            (
                "/api/invites/SECRETTOKEN/test-resolution?url=https%3A%2F%2Fa%3Fkey%3DSECRET",
                "/api/invites/test-resolution",
            ),
            (
                "/api/invites/SECRETTOKEN/onboarding",
                "/api/invites/onboarding",
            ),
            (
                "/api/invites/SECRETTOKEN/onboarding?next=/home",
                "/api/invites/onboarding?next=/home",
            ),
            (
                "/api/invites/SECRETTOKEN/onboarding.txt",
                "/api/invites/onboarding.txt",
            ),
            (
                "/api/invites/SECRETTOKEN/onboarding.txt?code=SECRET&next=/home",
                "/api/invites/onboarding.txt?next=/home",
            ),
            // A raw `%2F` stays inside the segment and drops whole.
            ("/api/board-claim/a%2Fb", "/api/board-claim"),
        ] {
            let uri: axum::http::Uri = input.parse().expect("uri");
            assert_eq!(request_log_uri(&uri), expected, "{input}");
            assert!(!request_log_uri(&uri).contains("SECRETTOKEN"), "{input}");
        }
        // Unpinned shapes stay verbatim.
        for input in [
            "/api/invites/123e4567-e89b-12d3-a456-426614174000/revoke",
            "/api/invites/123e4567-e89b-12d3-a456-426614174000/revoke?status=active",
            "/api/companies/123e4567-e89b-12d3-a456-426614174000/events/ws",
            "/api/board-claim/SECRETTOKEN/",
            "/api/board-claim/a/b",
            "/api/invites/a/b",
            "/api/board-claim/",
            "/api/board-claim//claim",
        ] {
            let uri: axum::http::Uri = input.parse().expect("uri");
            assert_eq!(request_log_uri(&uri), input, "{input}");
        }
    }

    #[test]
    fn request_log_uri_secret_matching_rules() {
        // Case-insensitive key match.
        let uri: axum::http::Uri = "/x?TOKEN=SECRET&y=1".parse().expect("uri");
        assert_eq!(request_log_uri(&uri), "/x?y=1");
        // Percent-encoded key match (comparison-only decode).
        let uri: axum::http::Uri = "/x?%74oken=SECRET&y=1".parse().expect("uri");
        assert_eq!(request_log_uri(&uri), "/x?y=1");
        let uri: axum::http::Uri = "/x?%54oken=SECRET&y=1".parse().expect("uri");
        assert_eq!(request_log_uri(&uri), "/x?y=1");
        // Bare secret keys drop.
        let uri: axum::http::Uri = "/x?token&y=1".parse().expect("uri");
        assert_eq!(request_log_uri(&uri), "/x?y=1");
        let uri: axum::http::Uri = "/x?code".parse().expect("uri");
        assert_eq!(request_log_uri(&uri), "/x");
        // Empty-valued secret drops.
        let uri: axum::http::Uri = "/x?token=&y=1".parse().expect("uri");
        assert_eq!(request_log_uri(&uri), "/x?y=1");
        // Repeated secret params all drop.
        let uri: axum::http::Uri = "/x?token=A&token=B&y=1".parse().expect("uri");
        assert_eq!(request_log_uri(&uri), "/x?y=1");
        // Every pair dropped: bare path, no trailing `?`.
        let uri: axum::http::Uri = "/x?token=A&code=B".parse().expect("uri");
        assert_eq!(request_log_uri(&uri), "/x");
    }

    #[test]
    fn request_log_uri_preserves_non_secret_verbatim() {
        // No-query URIs unchanged.
        let uri: axum::http::Uri = "/api/foo".parse().expect("uri");
        assert_eq!(request_log_uri(&uri), "/api/foo");
        // Encoding, empty values, and bare keys preserved byte-verbatim.
        let uri: axum::http::Uri = "/api/foo?q=a%20b&status=active+%2B&empty=&bare"
            .parse()
            .expect("uri");
        assert_eq!(
            request_log_uri(&uri),
            "/api/foo?q=a%20b&status=active+%2B&empty=&bare"
        );
    }
}
