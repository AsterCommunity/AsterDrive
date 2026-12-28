//! Scheduled-group tests: the Forge domains' upkeep runs for every product role that consumes
//! tasks, reports Worked / Idle / Failed in the scheduled task status, and runs once per interval
//! across the cluster.

#![expect(
    clippy::arithmetic_side_effects,
    reason = "test code: a panic fails the test"
)]
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use actix_web::web;
use aster_drive_migration::PRODUCT_NAMESPACE;
use aster_forge_db::ExecuteSql as _;
use aster_forge_tasks::{
    NewTask, ScheduledHealth, ScheduledSeverity, ScheduledTaskStatus, TaskKind, TaskKindName,
};
use aster_forge_utils::id::RuntimeId;
use aster_forge_utils::idempotency_key::IdempotencyKey;
use sea_orm::{ConnectionTrait as _, Statement};

use super::*;

/// Every Forge domain's upkeep registered in the leased group.
const FORGE_UPKEEPS: [&str; 5] = [
    "com.astercosm.forge.audit.upkeep",
    "com.astercosm.forge.mail.upkeep",
    "com.astercosm.forge.auth.upkeep",
    "com.astercosm.forge.auth.external.upkeep",
    "com.astercosm.forge.tasks.upkeep",
];

/// The product's maintenance tasks registered beside the Forge upkeeps.
const DRIVE_TASKS: [&str; 11] = [
    "task-cleanup",
    "upload-cleanup",
    "completed-upload-cleanup",
    "blob-reconcile",
    "system-health-check",
    "trash-cleanup",
    "team-archive-cleanup",
    "lock-cleanup",
    "workspace-activity-cleanup",
    "wopi-session-cleanup",
    "admin-content-access-cleanup",
];

const WORKED_SUMMARIES: [(&str, &str); 5] = [
    (
        "com.astercosm.forge.audit.upkeep",
        "deleted 1 audit log rows",
    ),
    (
        "com.astercosm.forge.mail.upkeep",
        "deleted 1 finished mail outbox rows",
    ),
    (
        "com.astercosm.forge.auth.upkeep",
        "deleted 1 free allowance slots",
    ),
    (
        "com.astercosm.forge.auth.external.upkeep",
        "deleted 1 expired external sign-in flows",
    ),
    (
        "com.astercosm.forge.tasks.upkeep",
        "deleted 1 finished tasks",
    ),
];

const FAILED_CODES: [(&str, &str); 5] = [
    ("com.astercosm.forge.audit.upkeep", "audit_retention"),
    ("com.astercosm.forge.mail.upkeep", "mail_outbox_retention"),
    ("com.astercosm.forge.auth.upkeep", "allowance_slots"),
    ("com.astercosm.forge.auth.external.upkeep", "external_flows"),
    ("com.astercosm.forge.tasks.upkeep", "tasks"),
];

const OLD_TIMESTAMP: &str = "2020-01-01 00:00:00";

struct UpkeepTaskKind;

impl TaskKind for UpkeepTaskKind {
    const KIND: TaskKindName = TaskKindName::new("upkeep_test");
    type Payload = serde_json::Value;
    type Output = serde_json::Value;
}

fn start_group(
    state: &web::Data<PrimaryAppState>,
    owner_id: Option<RuntimeId>,
) -> (CancellationToken, tokio::task::JoinHandle<()>) {
    let scheduler = match owner_id {
        Some(owner_id) => leased_scheduler_for(state.get_ref(), owner_id)
            .expect("the test scheduled group config should build"),
        None => {
            leased_scheduler(state.get_ref()).expect("the test scheduled group config should build")
        }
    };
    let upkeep = upkeep_settings(state.get_ref());
    let stop = CancellationToken::new();
    let state = state.clone();
    let handle = tokio::spawn({
        let stop = stop.clone();
        async move {
            scheduler
                .run(stop, move |group| {
                    register_scheduled_tasks(group, &state, &upkeep);
                })
                .await;
        }
    });
    (stop, handle)
}

async fn stop_group(stop: CancellationToken, handle: tokio::task::JoinHandle<()>) {
    stop.cancel();
    tokio::time::timeout(Duration::from_secs(10), handle)
        .await
        .expect("the scheduled group should stop")
        .expect("the scheduled group task should not panic");
}

async fn wait_until_statuses<F>(state: &PrimaryAppState, mut ready: F) -> Vec<ScheduledTaskStatus>
where
    F: FnMut(&[ScheduledTaskStatus]) -> bool,
{
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    loop {
        let statuses = state
            .scheduled_task_store()
            .statuses(&PRODUCT_NAMESPACE)
            .await
            .expect("the scheduled task statuses should read");
        if ready(&statuses) {
            return statuses;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "scheduled tasks did not reach the expected state: {statuses:?}"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

fn status<'a>(statuses: &'a [ScheduledTaskStatus], name: &str) -> &'a ScheduledTaskStatus {
    statuses
        .iter()
        .find(|status| status.name == name)
        .unwrap_or_else(|| panic!("scheduled task {name} is missing"))
}

async fn execute_sql(state: &PrimaryAppState, sql: &str) {
    state
        .writer_db()
        .execute_sql(sql)
        .await
        .expect("the fixture SQL should execute");
}

async fn table_count(state: &PrimaryAppState, table: &str) -> i64 {
    let db = state.writer_db();
    let row = db
        .query_one_raw(Statement::from_string(
            db.get_database_backend(),
            format!("SELECT COUNT(*) FROM {table}"),
        ))
        .await
        .expect("the table count should query")
        .expect("the count query should return one row");
    row.try_get_by_index::<i64>(0)
        .expect("the count column should decode")
}

/// Seeds one expired row for every Forge domain: an audit log row, a finished mail outbox row, a
/// free verification allowance slot, an expired external login flow and a finished task.
async fn seed_old_rows(state: &PrimaryAppState, suffix: &str) {
    let audit_id = aster_forge_db::transaction::with_transaction(state.writer_db(), async |txn| {
        state
            .audit_store()
            .create_in(
                txn,
                aster_forge_audit::AuditLogCreate {
                    idempotency_key: IdempotencyKey::parse(&format!("upkeep-audit-{suffix}"))
                        .expect("a valid audit idempotency key"),
                    user_id: 0,
                    action: "file_upload".to_string(),
                    entity_type: "file".to_string(),
                    entity_id: None,
                    entity_name: None,
                    details: None,
                    ip_address: None,
                    user_agent: None,
                },
            )
            .await
            .map(|outcome| outcome.into_entry().id)
            .map_err(|error| crate::errors::AsterError::database_operation(error.to_string()))
    })
    .await
    .expect("the audit fixture should insert");
    execute_sql(
        state,
        &format!(
            "UPDATE aster_forge_audit_logs SET created_at = '{OLD_TIMESTAMP}' WHERE id = {audit_id}"
        ),
    )
    .await;

    let wake = aster_forge_mail::MailOutboxWake::new(state.mail_outbox().wakeup().clone());
    let mail_id = aster_forge_db::transaction::with_transaction_effects(
        state.writer_db(),
        wake,
        async |txn, wake| {
            state
                .mail_outbox_store()
                .create_in(
                    txn,
                    aster_forge_mail::MailOutboxCreate {
                        idempotency_key: format!("upkeep-mail-{suffix}"),
                        template_code: aster_forge_mail::MailTemplateCode::new(
                            "register_activation",
                        ),
                        to_address: "upkeep@example.com".to_string(),
                        to_name: None,
                        payload_json: aster_forge_mail::StoredMailPayload::cleared(),
                        supersede: aster_forge_mail::MailSupersede::Never,
                    },
                    wake,
                )
                .await
                .map(|outcome| outcome.into_entry().id)
                .map_err(|error| crate::errors::AsterError::database_operation(error.to_string()))
        },
    )
    .await
    .expect("the mail outbox fixture should insert");
    execute_sql(
        state,
        &format!(
            "UPDATE aster_forge_mail_outbox SET status = 'sent', updated_at = '{OLD_TIMESTAMP}' WHERE id = {mail_id}"
        ),
    )
    .await;

    let digest = format!("{suffix:0<64}");
    execute_sql(
        state,
        &format!(
            "INSERT INTO aster_forge_auth_verification_cooldowns \
             (subject_digest, purpose, period_secs, slot, available_at) \
             VALUES ('{digest}', 'upkeep', 60, 0, '{OLD_TIMESTAMP}')"
        ),
    )
    .await;

    let binding = format!("b{suffix:0<63}");
    execute_sql(
        state,
        &format!(
            "INSERT INTO aster_forge_external_auth_login_flows \
             (state_hash, browser_binding_hash, provider_id, nonce, pkce_verifier, \
              redirect_uri, return_path, created_at, expires_at, consumed_at) \
             VALUES ('{digest}', '{binding}', 1, NULL, NULL, \
              'https://example.com/callback', '/', '{OLD_TIMESTAMP}', '{OLD_TIMESTAMP}', NULL)"
        ),
    )
    .await;

    let task_id = aster_forge_db::transaction::with_transaction(state.writer_db(), async |txn| {
        let task = NewTask::<UpkeepTaskKind>::new("Upkeep fixture", serde_json::json!({}));
        let view = match state
            .task_queue()
            .enqueue_in(txn, task)
            .await
            .map_err(|error| crate::errors::AsterError::database_operation(error.to_string()))?
        {
            aster_forge_tasks::Enqueued::Created(view)
            | aster_forge_tasks::Enqueued::Deduplicated(view) => view,
        };
        Ok::<_, crate::errors::AsterError>(view.id())
    })
    .await
    .expect("the task fixture should enqueue");
    execute_sql(
        state,
        &format!(
            "UPDATE aster_forge_tasks SET status = 'canceled', started_at = '{OLD_TIMESTAMP}', \
             finished_at = '{OLD_TIMESTAMP}', updated_at = '{OLD_TIMESTAMP}' WHERE id = {task_id}"
        ),
    )
    .await;
}

#[tokio::test]
async fn the_leased_group_registers_every_task_and_upkeeps_report_idle() {
    let state = web::Data::new(crate::runtime::test_support::primary_state().await);
    let (stop, handle) = start_group(&state, None);

    let statuses = wait_until_statuses(state.get_ref(), |statuses| {
        FORGE_UPKEEPS.iter().all(|name| {
            statuses
                .iter()
                .any(|status| status.name == *name && status.last_run_at.is_some())
        }) && DRIVE_TASKS
            .iter()
            .all(|name| statuses.iter().any(|status| status.name == *name))
    })
    .await;

    let names: Vec<&str> = statuses.iter().map(|status| status.name.as_str()).collect();
    for name in FORGE_UPKEEPS.iter().chain(DRIVE_TASKS.iter()) {
        assert!(
            names.contains(name),
            "missing scheduled task {name}: {names:?}"
        );
    }
    for name in FORGE_UPKEEPS {
        let status = status(&statuses, name);
        assert_eq!(status.state.health, ScheduledHealth::Healthy, "{name}");
        assert_eq!(status.state.last_worked_at, None, "{name}");
        assert_eq!(status.last_summary, None, "{name}");
        assert_eq!(status.last_error_code, None, "{name}");
    }

    stop_group(stop, handle).await;
}

#[tokio::test]
async fn upkeeps_report_worked_in_the_scheduled_status() {
    let state = web::Data::new(crate::runtime::test_support::primary_state().await);
    seed_old_rows(state.get_ref(), "worked").await;
    let (stop, handle) = start_group(&state, None);

    let statuses = wait_until_statuses(state.get_ref(), |statuses| {
        FORGE_UPKEEPS.iter().all(|name| {
            statuses
                .iter()
                .any(|status| status.name == *name && status.last_summary.is_some())
        })
    })
    .await;

    for (name, summary) in WORKED_SUMMARIES {
        let status = status(&statuses, name);
        assert_eq!(status.last_summary.as_deref(), Some(summary), "{name}");
        assert_eq!(status.state.health, ScheduledHealth::Healthy, "{name}");
        assert!(status.state.last_worked_at.is_some(), "{name}");
    }

    stop_group(stop, handle).await;
}

#[tokio::test]
async fn upkeeps_report_failed_in_the_scheduled_status() {
    let state = web::Data::new(crate::runtime::test_support::primary_state().await);
    seed_old_rows(state.get_ref(), "failed").await;
    for table in [
        "aster_forge_audit_logs",
        "aster_forge_mail_outbox",
        "aster_forge_auth_verification_cooldowns",
        "aster_forge_external_auth_login_flows",
        "aster_forge_tasks",
    ] {
        execute_sql(
            state.get_ref(),
            &format!(
                "CREATE TRIGGER fail_delete_{table} BEFORE DELETE ON {table} \
                 BEGIN SELECT RAISE(ABORT, 'injected delete failure'); END;"
            ),
        )
        .await;
    }
    let (stop, handle) = start_group(&state, None);

    let statuses = wait_until_statuses(state.get_ref(), |statuses| {
        FORGE_UPKEEPS.iter().all(|name| {
            statuses.iter().any(|status| {
                status.name == *name
                    && matches!(
                        status.state.health,
                        ScheduledHealth::Failing {
                            severity: ScheduledSeverity::Failed,
                            ..
                        }
                    )
            })
        })
    })
    .await;

    for (name, code) in FAILED_CODES {
        let status = status(&statuses, name);
        assert_eq!(status.last_error_code.as_deref(), Some(code), "{name}");
        assert!(
            status
                .last_error
                .as_deref()
                .is_some_and(|text| text.contains("step failed")),
            "{name}: {:?}",
            status.last_error
        );
    }

    stop_group(stop, handle).await;
}

#[tokio::test]
async fn each_upkeep_runs_once_per_interval_across_the_cluster() {
    let state = web::Data::new(crate::runtime::test_support::primary_state().await);
    seed_old_rows(state.get_ref(), "first").await;
    let (first_stop, first_handle) = start_group(&state, None);

    let first_statuses = wait_until_statuses(state.get_ref(), |statuses| {
        FORGE_UPKEEPS.iter().all(|name| {
            statuses
                .iter()
                .any(|status| status.name == *name && status.last_summary.is_some())
        })
    })
    .await;
    for (name, _) in WORKED_SUMMARIES {
        let status = status(&first_statuses, name);
        let last_run = status.last_run_at.expect("a run has finished");
        assert!(
            status.next_run_at > last_run + chrono::Duration::seconds(3_000),
            "{name} should be scheduled for the next maintenance interval"
        );
    }
    stop_group(first_stop, first_handle).await;

    // The next lease holder registers the same tasks; nothing is due again within the interval.
    seed_old_rows(state.get_ref(), "second").await;
    let scheduler = leased_scheduler_for(state.get_ref(), RuntimeId::generate())
        .expect("the standby scheduled group config should build");
    let upkeep = upkeep_settings(state.get_ref());
    let probed = Arc::new(AtomicBool::new(false));
    let stop = CancellationToken::new();
    let state_for_group = state.clone();
    let probed_for_group = Arc::clone(&probed);
    let handle = tokio::spawn({
        let stop = stop.clone();
        async move {
            scheduler
                .run(stop, move |group| {
                    register_scheduled_tasks(group, &state_for_group, &upkeep);
                    let probed = Arc::clone(&probed_for_group);
                    group.register(ScheduledTask {
                        name: ScheduledTaskName::new("test-group-probe"),
                        display_name: "Test group probe",
                        interval: || Duration::from_secs(3_600),
                        jitter_cap: None,
                        run: move || {
                            let probed = Arc::clone(&probed);
                            async move {
                                probed.store(true, Ordering::SeqCst);
                                ScheduledRunOutcome::Idle
                            }
                        },
                    });
                })
                .await;
        }
    });
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while !probed.load(Ordering::SeqCst) {
        let holder = state
            .runtime_lease_store()
            .current_holder(&BACKGROUND_TASK_RUNTIME_LEASE_ID)
            .await
            .expect("the runtime lease should read");
        assert!(
            tokio::time::Instant::now() < deadline,
            "the standby never acquired the scheduled lease: {holder:?}"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    // Give any wrongly due upkeep time to run before checking it did not.
    tokio::time::sleep(Duration::from_millis(200)).await;

    let second_statuses = state
        .scheduled_task_store()
        .statuses(&PRODUCT_NAMESPACE)
        .await
        .expect("the scheduled task statuses should read");
    for (name, _) in WORKED_SUMMARIES {
        let before = status(&first_statuses, name);
        let after = status(&second_statuses, name);
        assert_eq!(after.last_run_at, before.last_run_at, "{name} ran twice");
        assert_eq!(after.next_run_at, before.next_run_at, "{name}");
    }
    for table in [
        "aster_forge_audit_logs",
        "aster_forge_mail_outbox",
        "aster_forge_auth_verification_cooldowns",
        "aster_forge_external_auth_login_flows",
        "aster_forge_tasks",
    ] {
        assert_eq!(
            table_count(state.get_ref(), table).await,
            1,
            "{table} expired row should wait for the next interval"
        );
    }
    stop_group(stop, handle).await;
}

#[tokio::test]
async fn expired_admin_content_access_grants_are_cleaned_by_the_scheduled_group() {
    let state = web::Data::new(crate::runtime::test_support::primary_state().await);
    execute_sql(
        state.get_ref(),
        &format!(
            "INSERT INTO admin_content_accesses \
             (id, actor_user_id, session_id, payload, expires_at) \
             VALUES ('expired-grant', 1, 'session', '{{}}', '{OLD_TIMESTAMP}')"
        ),
    )
    .await;
    let (stop, handle) = start_group(&state, None);

    let statuses = wait_until_statuses(state.get_ref(), |statuses| {
        statuses.iter().any(|status| {
            status.name == "admin-content-access-cleanup" && status.last_run_at.is_some()
        })
    })
    .await;
    let status = status(&statuses, "admin-content-access-cleanup");
    assert_eq!(
        status.last_summary.as_deref(),
        Some("cleaned up 1 expired admin content access grants")
    );
    assert_eq!(
        table_count(state.get_ref(), "admin_content_accesses").await,
        0
    );

    stop_group(stop, handle).await;
}
