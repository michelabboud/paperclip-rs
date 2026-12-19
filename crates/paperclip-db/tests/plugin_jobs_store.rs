//! W3-39 store tests: plugin jobs, runs, webhook deliveries,
//! logs (migration 0084). In-memory SQLite only
//! (`Store::connect_memory`), owned by each test itself.

use std::future::Future;

use paperclip_db::{NewPlugin, PluginJobDeclaration, Store, StoreError};
use uuid::Uuid;

fn run<F: Future>(f: F) -> F::Output {
    sqlx::test_block_on(f)
}

fn plugin(key: &str) -> NewPlugin {
    NewPlugin {
        plugin_key: key.to_owned(),
        package_name: format!("@paperclipai/plugin-{key}"),
        version: "1.0.0".to_owned(),
        api_version: 1,
        categories_json: "[]".to_owned(),
        manifest_json: "{}".to_owned(),
        package_path: None,
    }
}

fn decl(job_key: &str, schedule: Option<&str>) -> PluginJobDeclaration {
    PluginJobDeclaration {
        job_key: job_key.to_owned(),
        schedule: schedule.map(str::to_owned),
    }
}

#[test]
fn sync_declarations_semantics() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let row = store
            .install_plugin(&plugin("acme"))
            .await
            .expect("install");

        // Unknown plugin -> TS not-found message.
        let err = store
            .sync_job_declarations(Uuid::new_v4(), &[decl("j1", None)])
            .await;
        match err {
            Err(StoreError::NotFound(msg)) => {
                assert!(msg.starts_with("Plugin not found: "), "{msg}");
            }
            other => panic!("expected not found, got {other:?}"),
        }

        // New declarations: active, next_run_at null, schedule "" default.
        store
            .sync_job_declarations(row.id, &[decl("j1", Some("0 * * * *")), decl("j2", None)])
            .await
            .expect("sync 1");
        let jobs = store.list_jobs(row.id, None).await.expect("list");
        assert_eq!(jobs.len(), 2);
        let j1 = jobs.iter().find(|j| j.job_key == "j1").expect("j1");
        assert_eq!(j1.status, "active");
        assert_eq!(j1.schedule, "0 * * * *");
        assert_eq!(j1.next_run_at, None);
        let j2 = jobs.iter().find(|j| j.job_key == "j2").expect("j2");
        assert_eq!(j2.schedule, "");

        // Give j1 a next_run_at, then change its schedule -> cleared.
        store
            .set_job_next_run_at(j1.id, Some("2030-01-01T00:00:00Z"))
            .await
            .expect("set next");
        store
            .sync_job_declarations(row.id, &[decl("j1", Some("15 * * * *")), decl("j2", None)])
            .await
            .expect("sync 2");
        let j1 = store.get_job_by_id(j1.id).await.expect("get").expect("j1");
        assert_eq!(j1.schedule, "15 * * * *");
        assert_eq!(j1.next_run_at, None, "schedule change clears nextRunAt");

        // Undeclared -> paused, never deleted; re-declare -> active.
        store
            .sync_job_declarations(row.id, &[decl("j1", Some("15 * * * *"))])
            .await
            .expect("sync 3");
        let jobs = store.list_jobs(row.id, None).await.expect("list");
        assert_eq!(jobs.len(), 2, "undeclared row preserved");
        let j2 = jobs.iter().find(|j| j.job_key == "j2").expect("j2");
        assert_eq!(j2.status, "paused");
        store
            .sync_job_declarations(row.id, &[decl("j1", Some("15 * * * *")), decl("j2", None)])
            .await
            .expect("sync 4");
        let j2 = store
            .list_jobs(row.id, Some("active"))
            .await
            .expect("active list");
        assert_eq!(j2.len(), 2, "re-declared paused reactivates");

        // Plugin-scoped fetch: wrong plugin -> None.
        let other = store
            .install_plugin(&plugin("other"))
            .await
            .expect("install other");
        assert!(
            store
                .get_job_by_id_for_plugin(other.id, j1.id)
                .await
                .expect("scoped get")
                .is_none()
        );
    });
}

#[test]
fn runs_lifecycle_and_company_scoping() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let row = store
            .install_plugin(&plugin("acme"))
            .await
            .expect("install");
        let company_a = store
            .create_company("A Co", "ACA")
            .await
            .expect("company a");
        let company_b = store
            .create_company("B Co", "BCB")
            .await
            .expect("company b");
        store
            .sync_job_declarations(row.id, &[decl("nightly", None)])
            .await
            .expect("sync");
        let job = store.list_jobs(row.id, None).await.expect("list")[0].clone();

        let run_a = store
            .create_plugin_job_run(job.id, row.id, Some(company_a.id), "manual")
            .await
            .expect("run a");
        assert_eq!(run_a.status, "queued");
        assert_eq!(run_a.logs, "[]");
        let run_b = store
            .create_plugin_job_run(job.id, row.id, Some(company_b.id), "schedule")
            .await
            .expect("run b");
        let run_inst = store
            .create_plugin_job_run(job.id, row.id, None, "schedule")
            .await
            .expect("instance run");

        assert_eq!(
            store
                .count_outstanding_plugin_job_runs(job.id)
                .await
                .expect("count"),
            3
        );
        store
            .mark_plugin_job_run_running(run_a.id)
            .await
            .expect("running");
        store
            .complete_plugin_job_run(run_a.id, "succeeded", None, Some(42))
            .await
            .expect("complete");
        let done = store
            .get_plugin_job_run_by_id(run_a.id)
            .await
            .expect("get")
            .expect("run a");
        assert_eq!(done.status, "succeeded");
        assert_eq!(done.duration_ms, Some(42));
        assert!(done.started_at.is_some() && done.finished_at.is_some());
        assert_eq!(
            store
                .count_outstanding_plugin_job_runs(job.id)
                .await
                .expect("count"),
            2
        );

        // Instance-wide (None) sees all newest-first; scoped sees own;
        // scoped-empty sees nothing (TS pins).
        let all = store
            .list_plugin_job_runs_by_job(job.id, 50, None)
            .await
            .expect("all");
        assert_eq!(all.len(), 3);
        let scoped = store
            .list_plugin_job_runs_by_job(job.id, 50, Some(&[company_a.id]))
            .await
            .expect("scoped");
        assert_eq!(scoped.len(), 1);
        assert_eq!(scoped[0].id, run_a.id);
        let empty = store
            .list_plugin_job_runs_by_job(job.id, 50, Some(&[]))
            .await
            .expect("empty");
        assert!(empty.is_empty());
        let by_plugin = store
            .list_plugin_job_runs_by_plugin(row.id, Some("queued"), 50, None)
            .await
            .expect("by plugin");
        assert_eq!(by_plugin.len(), 2);
        assert!(by_plugin.iter().any(|r| r.id == run_b.id));
        assert!(by_plugin.iter().any(|r| r.id == run_inst.id));

        // Company delete cascades only that company's runs.
        sqlx::query("DELETE FROM companies WHERE id = ?")
            .bind(company_b.id.to_string())
            .execute(store.pool())
            .await
            .expect("delete company b");
        let remaining = store
            .list_plugin_job_runs_by_job(job.id, 50, None)
            .await
            .expect("remaining");
        assert_eq!(remaining.len(), 2);
        assert!(!remaining.iter().any(|r| r.id == run_b.id));

        // delete_all_jobs removes jobs and cascades runs.
        store.delete_all_jobs(row.id).await.expect("delete jobs");
        assert!(
            store
                .list_jobs(row.id, None)
                .await
                .expect("jobs")
                .is_empty()
        );
        assert!(
            store
                .get_plugin_job_run_by_id(run_a.id)
                .await
                .expect("get run")
                .is_none()
        );
    });
}

#[test]
fn deliveries_and_logs_and_prune() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let row = store
            .install_plugin(&plugin("acme"))
            .await
            .expect("install");
        let company = store.create_company("A Co", "ACA").await.expect("company");

        let delivery = store
            .create_plugin_webhook_delivery(
                row.id,
                None,
                "push",
                Some("ext-1"),
                "{\"a\":1}",
                "{\"x-sig\":\"v\"}",
                "2030-01-01T00:00:00Z",
            )
            .await
            .expect("delivery");
        assert_eq!(delivery.status, "pending");
        store
            .complete_plugin_webhook_delivery(delivery.id, "success", None, Some(7))
            .await
            .expect("complete delivery");
        let done = store
            .get_plugin_webhook_delivery_by_id(delivery.id)
            .await
            .expect("get")
            .expect("delivery");
        assert_eq!(done.status, "success");
        assert_eq!(done.duration_ms, Some(7));
        assert_eq!(done.external_id.as_deref(), Some("ext-1"));
        let listed = store
            .list_plugin_webhook_deliveries_by_plugin(row.id, 10, Some(&[company.id]))
            .await
            .expect("scoped deliveries");
        assert!(listed.is_empty(), "NULL company excluded when scoped");

        // Logs: insert, level filter, since filter, prune old only.
        let old = store
            .insert_plugin_log(row.id, Some(company.id), "info", "old", None)
            .await
            .expect("old log");
        sqlx::query("UPDATE plugin_logs SET created_at = '2000-01-01T00:00:00Z' WHERE id = ?")
            .bind(old.id.to_string())
            .execute(store.pool())
            .await
            .expect("backdate");
        store
            .insert_plugin_log(row.id, Some(company.id), "error", "boom", Some("{\"k\":1}"))
            .await
            .expect("new log");
        store
            .insert_plugin_log(row.id, None, "info", "instance", None)
            .await
            .expect("instance log");
        let errors = store
            .list_plugin_logs(row.id, Some("error"), None, 25, None)
            .await
            .expect("error logs");
        assert_eq!(errors.len(), 1);
        assert_eq!(errors[0].message, "boom");
        let scoped = store
            .list_plugin_logs(row.id, None, None, 25, Some(&[company.id]))
            .await
            .expect("scoped logs");
        assert_eq!(scoped.len(), 2, "instance NULL row excluded when scoped");
        let since = store
            .list_plugin_logs(row.id, None, Some("2999-01-01T00:00:00Z"), 25, None)
            .await
            .expect("since logs");
        assert!(since.is_empty());

        let pruned = store
            .prune_plugin_logs("2001-01-01T00:00:00Z")
            .await
            .expect("prune");
        assert_eq!(pruned, 1);
        let remaining = store
            .list_plugin_logs(row.id, None, None, 25, None)
            .await
            .expect("remaining logs");
        assert_eq!(remaining.len(), 2);
    });
}
