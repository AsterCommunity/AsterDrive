//! CLI database migration integration contracts.
use super::*;

#[tokio::test]
async fn database_migration_dry_run_does_not_create_or_change_target() {
    let source = setup_database_url().await;
    let directory = aster_forge_utils::raii::TempDirGuard::new(
        std::env::temp_dir().join(format!(
            "aster-cli-migration-preview-{}",
            uuid::Uuid::new_v4()
        )),
        "CLI migration dry-run fixture",
    );
    std::fs::create_dir_all(directory.path()).unwrap();
    let path = directory.path().join("target.db");
    let target = format!("sqlite://{}?mode=rwc", path.display());
    let run = |data_dir| {
        run_aster_drive_with_env_in_dir(
            &[
                "--data-dir",
                data_dir,
                "database-migrate",
                "--source-database-url",
                &source,
                "--target-database-url",
                &target,
                "--dry-run",
                "--output-format",
                "json",
            ],
            &[],
            directory.path(),
        )
    };
    let blocked_crash_log = directory.path().join("blocked-instance/crash.log");
    std::fs::create_dir_all(&blocked_crash_log).unwrap();
    let missing = run("blocked-instance");
    assert!(!missing.status.success());
    let error: Value = serde_json::from_slice(&missing.stderr)
        .expect("migration stderr should stay JSON when crash logging is unavailable");
    assert_eq!(error["ok"], false);
    assert!(blocked_crash_log.is_dir());
    assert!(!path.exists());
    std::fs::write(&path, []).unwrap();
    let preview = run("instance");
    assert!(
        preview.status.success(),
        "{}",
        String::from_utf8_lossy(&preview.stderr)
    );
    let json: Value = serde_json::from_slice(&preview.stdout).unwrap();
    assert_eq!(json["data"]["mode"], "dry_run");
    assert!(std::fs::read(&path).unwrap().is_empty());
    #[cfg(target_os = "linux")]
    assert!(directory.path().join("instance/crash.log").is_file());
    assert!(!directory.path().join("instance/config.toml").exists());
    assert!(!directory.path().join("data").exists());
}

#[tokio::test]
async fn test_migrations_use_current_baseline_for_fresh_install() {
    let database_url = setup_empty_database_url("asterdrive-cli-fresh-baseline-test").await;
    let db = db::connect_with_metrics(
        &DatabaseConfig {
            url: database_url.clone().into(),
            pool_size: 1,
            retry_count: 0,
        },
        &aster_drive_metrics::NoopMetrics::arc(),
    )
    .await
    .unwrap();
    Migrator::up(&db, None).await.unwrap();
    let versions = applied_migration_versions(&db, DbBackend::Sqlite).await;
    assert_eq!(
        versions,
        aster_drive_migration::current_migration_names(),
        "fresh install should stamp all current migrations"
    );
    for column in [
        "last_probe_error",
        "last_probe_at",
        "tunnel_runtime_error",
        "tunnel_last_handshake_at",
    ] {
        assert!(
            column_exists(&db, DbBackend::Sqlite, "managed_followers", column).await,
            "fresh schema should contain renamed remote-node telemetry column {column}"
        );
    }
    for column in [
        "last_error",
        "last_checked_at",
        "tunnel_last_error",
        "tunnel_last_seen_at",
    ] {
        assert!(
            !column_exists(&db, DbBackend::Sqlite, "managed_followers", column).await,
            "fresh schema should not retain legacy remote-node telemetry column {column}"
        );
    }
}

/// Verify remote node telemetry rename preserves values on sqlite up and down.
#[tokio::test]
#[expect(
    clippy::disallowed_methods,
    reason = "legacy unprepared SQL (`sea_orm::ConnectionTrait::execute_unprepared`) and migration rollback (`sea_orm_migration::MigratorTrait::down`) predates the Forge database/Clock/KeyOrdered adoption; migrate in the owning flow"
)]
async fn test_remote_node_telemetry_rename_preserves_values_on_sqlite_up_and_down() {
    let database_url =
        setup_empty_database_url("asterdrive-cli-remote-node-telemetry-rename-test").await;
    let db = db::connect_with_metrics(
        &DatabaseConfig {
            url: database_url.into(),
            pool_size: 1,
            retry_count: 0,
        },
        &aster_drive_metrics::NoopMetrics::arc(),
    )
    .await
    .unwrap();
    let migrations = CurrentMigrator::migrations();
    let rename_index = migrations
        .iter()
        .position(|migration| migration.name() == "m20260821_000001_rename_remote_node_telemetry")
        .expect("remote-node telemetry rename migration should be registered");
    CurrentMigrator::up(
        &db,
        Some(u32::try_from(rename_index).expect("migration index should fit u32")),
    )
    .await
    .unwrap();

    db.execute_unprepared(
        "INSERT INTO managed_followers \
         (name, base_url, access_key, secret_key, is_enabled, last_capabilities, \
          last_error, last_checked_at, tunnel_last_error, tunnel_last_seen_at, created_at, updated_at) \
         VALUES ('legacy-node', '', 'legacy-access', 'legacy-secret', 1, '{\"v\":1}', \
                 'probe failed', '2026-08-20T01:02:03Z', 'tunnel failed', '2026-08-20T02:03:04Z', \
                 '2026-08-20T01:02:03Z', '2026-08-20T01:02:03Z')",
    )
    .await
    .unwrap();

    // Test this historical rename in isolation, before later irreversible cleanup.
    CurrentMigrator::up(&db, Some(1)).await.unwrap();
    assert_eq!(
        scalar_string(
            &db,
            DbBackend::Sqlite,
            "SELECT last_probe_error FROM managed_followers WHERE name = 'legacy-node'",
        )
        .await,
        "probe failed"
    );
    assert_eq!(
        scalar_string(
            &db,
            DbBackend::Sqlite,
            "SELECT tunnel_runtime_error FROM managed_followers WHERE name = 'legacy-node'",
        )
        .await,
        "tunnel failed"
    );
    assert_eq!(
        scalar_i64(
            &db,
            DbBackend::Sqlite,
            "SELECT COUNT(*) FROM managed_followers WHERE name = 'legacy-node' AND last_probe_at IS NOT NULL",
        )
        .await,
        1
    );
    assert_eq!(
        scalar_string(
            &db,
            DbBackend::Sqlite,
            "SELECT tunnel_last_handshake_at FROM managed_followers WHERE name = 'legacy-node'",
        )
        .await,
        "2026-08-20T02:03:04Z"
    );
    assert_eq!(
        scalar_i64(
            &db,
            DbBackend::Sqlite,
            "SELECT COUNT(*) FROM managed_followers WHERE name = 'legacy-node' AND tunnel_last_handshake_at IS NULL",
        )
        .await,
        0
    );

    CurrentMigrator::down(&db, Some(1)).await.unwrap();
    assert_eq!(
        scalar_string(
            &db,
            DbBackend::Sqlite,
            "SELECT last_error FROM managed_followers WHERE name = 'legacy-node'",
        )
        .await,
        "probe failed"
    );
    assert_eq!(
        scalar_string(
            &db,
            DbBackend::Sqlite,
            "SELECT tunnel_last_error FROM managed_followers WHERE name = 'legacy-node'",
        )
        .await,
        "tunnel failed"
    );
    assert_eq!(
        scalar_string(
            &db,
            DbBackend::Sqlite,
            "SELECT last_checked_at FROM managed_followers WHERE name = 'legacy-node'",
        )
        .await,
        "2026-08-20T01:02:03Z"
    );
    assert_eq!(
        scalar_string(
            &db,
            DbBackend::Sqlite,
            "SELECT tunnel_last_seen_at FROM managed_followers WHERE name = 'legacy-node'",
        )
        .await,
        "2026-08-20T02:03:04Z"
    );
    assert!(
        column_exists(
            &db,
            DbBackend::Sqlite,
            "managed_followers",
            "last_checked_at"
        )
        .await
    );
}

#[tokio::test]
#[expect(
    clippy::disallowed_methods,
    reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
)]
async fn test_migration_backfills_storage_migration_result_renamed_opaque_count() {
    let database_url =
        setup_empty_database_url("asterdrive-cli-storage-migration-result-backfill-test").await;
    let db = db::connect_with_metrics(
        &DatabaseConfig {
            url: database_url.into(),
            pool_size: 1,
            retry_count: 0,
        },
        &aster_drive_metrics::NoopMetrics::arc(),
    )
    .await
    .unwrap();

    let migration_count_before_opaque_backfill = u32::try_from(
        aster_drive_migration::current_migration_names()
            .iter()
            .position(|name| name.contains("add_storage_migration_opaque_rename_count"))
            .expect("opaque rename count migration should exist"),
    )
    .expect("migration count should fit u32");
    CurrentMigrator::up(&db, Some(migration_count_before_opaque_backfill))
        .await
        .unwrap();

    let old_result = serde_json::json!({
        "source_policy_id": 1,
        "target_policy_id": 2,
        "scanned_blobs": 3,
        "migrated_blobs": 2,
        "merged_blobs": 1,
        "skipped_blobs": 0,
        "failed_blobs": 0,
        "migrated_bytes": 4096
    });
    let now = Utc::now();
    let payload_json = serde_json::json!({
        "source_policy_id": 1,
        "target_policy_id": 2,
        "plan_hash": "0".repeat(64),
        "source_policy_updated_at": now,
        "target_policy_updated_at": now
    })
    .to_string();
    // This fixture intentionally targets the historical schema before
    // `runtime_json` existed, so it must not use the current ActiveModel.
    db.execute_raw(Statement::from_sql_and_values(
        DbBackend::Sqlite,
        "INSERT INTO background_tasks (
            kind, status, creator_user_id, team_id, share_id, display_name,
            payload_json, result_json, steps_json, progress_current, progress_total,
            status_text, attempt_count, max_attempts, next_run_at, processing_token,
            processing_started_at, last_heartbeat_at, lease_expires_at, started_at,
            finished_at, last_error, failure_can_retry, expires_at, created_at, updated_at
        ) VALUES (
            ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?
        )",
        vec![
            aster_drive_model::types::BackgroundTaskKind::StoragePolicyMigration
                .as_str()
                .into(),
            aster_drive_model::types::BackgroundTaskStatus::Succeeded
                .as_str()
                .into(),
            Option::<i64>::None.into(),
            Option::<i64>::None.into(),
            Option::<i64>::None.into(),
            "legacy storage migration".into(),
            payload_json.into(),
            Some(old_result.to_string()).into(),
            Option::<String>::None.into(),
            3_i64.into(),
            3_i64.into(),
            Option::<String>::None.into(),
            1_i64.into(),
            3_i64.into(),
            now.into(),
            0_i64.into(),
            Option::<chrono::DateTime<Utc>>::None.into(),
            Option::<chrono::DateTime<Utc>>::None.into(),
            Option::<chrono::DateTime<Utc>>::None.into(),
            Some(now).into(),
            Some(now).into(),
            Option::<String>::None.into(),
            Option::<bool>::None.into(),
            (now + Duration::hours(24)).into(),
            now.into(),
            now.into(),
        ],
    ))
    .await
    .unwrap();

    CurrentMigrator::up(&db, None).await.unwrap();

    let result = scalar_string(
        &db,
        DbBackend::Sqlite,
        "SELECT result_json FROM aster_forge_tasks WHERE kind = 'storage_policy_migration'",
    )
    .await;
    let parsed: aster_drive::services::task::types::StoragePolicyMigrationTaskResult =
        serde_json::from_str(&result)
            .expect("backfilled storage migration result should match current schema");
    assert_eq!(parsed.renamed_opaque_blobs, 0);
}

#[tokio::test]
async fn test_migrations_reject_unsupported_historical_migration_history() {
    let database_url = setup_empty_database_url("asterdrive-cli-old-migration-test").await;
    let db = db::connect_with_metrics(
        &DatabaseConfig {
            url: database_url.clone().into(),
            pool_size: 1,
            retry_count: 0,
        },
        &aster_drive_metrics::NoopMetrics::arc(),
    )
    .await
    .unwrap();
    Migrator::up(&db, None).await.unwrap();
    db.execute_raw(Statement::from_sql_and_values(
        DbBackend::Sqlite,
        "INSERT INTO seaql_migrations (version, applied_at) VALUES (?, ?)",
        ["m20260502_000001_baseline_schema".into(), 1_i64.into()],
    ))
    .await
    .unwrap();
    db.close().await.unwrap();

    let db = db::connect_with_metrics(
        &DatabaseConfig {
            url: database_url.into(),
            pool_size: 1,
            retry_count: 0,
        },
        &aster_drive_metrics::NoopMetrics::arc(),
    )
    .await
    .unwrap();
    let error = Migrator::up(&db, None)
        .await
        .expect_err("unsupported historical migration rows should be rejected");
    let stderr = error.to_string();
    assert!(
        stderr.contains("m20260502_000001_baseline_schema"),
        "error should include the unsupported migration name: {stderr}"
    );
    assert!(
        stderr.contains("does not know"),
        "error should explain that historical migration rows are no longer accepted: {stderr}"
    );
}

#[tokio::test]
async fn test_migrations_reject_non_prefix_current_migration_history() {
    let database_url = setup_empty_database_url("asterdrive-cli-non-prefix-migration-test").await;
    let db = db::connect_with_metrics(
        &DatabaseConfig {
            url: database_url.into(),
            pool_size: 1,
            retry_count: 0,
        },
        &aster_drive_metrics::NoopMetrics::arc(),
    )
    .await
    .unwrap();
    Migrator::up(&db, None).await.unwrap();
    let current_names = aster_drive_migration::current_migration_names();
    db.execute_raw(Statement::from_sql_and_values(
        DbBackend::Sqlite,
        "DELETE FROM seaql_migrations WHERE version = ?",
        [current_names[0].clone().into()],
    ))
    .await
    .unwrap();

    let history = aster_drive_migration::inspect_migration_history(&db)
        .await
        .unwrap();
    assert_eq!(
        history.track,
        aster_drive_migration::MigrationTrack::Unknown
    );

    let error = Migrator::up(&db, None)
        .await
        .expect_err("non-prefix migration history should be rejected");
    let stderr = error.to_string();
    assert!(
        stderr.contains("older than") || stderr.contains("lacks migrations before"),
        "error should identify the non-prefix migration history: {stderr}"
    );
}

#[tokio::test]
async fn test_migrations_reject_existing_schema_with_empty_history() {
    let database_url = setup_empty_database_url("asterdrive-cli-empty-history-schema-test").await;
    let db = db::connect_with_metrics(
        &DatabaseConfig {
            url: database_url.into(),
            pool_size: 1,
            retry_count: 0,
        },
        &aster_drive_metrics::NoopMetrics::arc(),
    )
    .await
    .unwrap();
    db.execute_raw(Statement::from_string(
        DbBackend::Sqlite,
        "CREATE TABLE users (id INTEGER PRIMARY KEY)".to_string(),
    ))
    .await
    .unwrap();

    let history = aster_drive_migration::inspect_migration_history(&db)
        .await
        .unwrap();
    assert_eq!(
        history.track,
        aster_drive_migration::MigrationTrack::Unknown
    );

    let error = Migrator::up(&db, None)
        .await
        .expect_err("existing schema with empty history should be rejected");
    let stderr = error.to_string();
    assert!(
        stderr.contains("no product migration history"),
        "error should identify existing schema objects without migration history: {stderr}"
    );
}

#[tokio::test]
async fn test_root_binary_database_migrate_rejects_current_history_with_missing_runtime_lease_table()
 {
    let source_database_url = setup_database_url().await;
    let target_database_url = setup_database_url().await;
    let target_db = db::connect_with_metrics(
        &DatabaseConfig {
            url: target_database_url.clone().into(),
            pool_size: 1,
            retry_count: 0,
        },
        &aster_drive_metrics::NoopMetrics::arc(),
    )
    .await
    .unwrap();
    target_db
        .execute_raw(Statement::from_string(
            DbBackend::Sqlite,
            "DROP TABLE aster_forge_runtime_leases",
        ))
        .await
        .unwrap();
    target_db.close().await.unwrap();

    let output = run_aster_drive(&[
        "database-migrate",
        "--verify-only",
        "--source-database-url",
        &source_database_url,
        "--target-database-url",
        &target_database_url,
    ]);

    assert!(
        !output.status.success(),
        "verify-only must reject migration history/schema drift"
    );
    let error_json: Value = serde_json::from_slice(&output.stderr)
        .expect("schema drift failure should remain structured JSON");
    assert!(
        error_json["error"]["message"]
            .as_str()
            .is_some_and(|message| message.contains("aster_forge_runtime_leases")),
        "schema drift error should name the missing runtime lease table: {error_json}"
    );
}

#[tokio::test]
async fn test_root_binary_database_migrate_sqlite_to_postgres_happy_path() {
    let source_db_path = std::env::temp_dir().join(format!(
        "asterdrive-cli-migrate-{}.db",
        uuid::Uuid::new_v4()
    ));
    let source_database_url = format!("sqlite://{}?mode=rwc", source_db_path.display());
    let file_id = seed_migration_fixture(&source_database_url).await;

    let target_database_url = common::postgres_test_database_url().await;

    let output = run_aster_drive(&[
        "database-migrate",
        "--source-database-url",
        &source_database_url,
        "--target-database-url",
        &target_database_url,
    ]);
    assert!(
        output.status.success(),
        "database-migrate stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let output_json: Value =
        serde_json::from_slice(&output.stdout).expect("database-migrate output should be json");
    assert_eq!(output_json["ok"], true);
    assert_eq!(output_json["data"]["mode"], "apply");
    assert_eq!(output_json["data"]["ready_to_cutover"], true);
    assert_eq!(output_json["data"]["rolled_back"], false);
    assert_eq!(output_json["data"]["resume"]["enabled"], true);
    assert_eq!(output_json["data"]["resume"]["resumed"], false);
    let migrated_tables = output_json["data"]["tables"]
        .as_array()
        .expect("database-migrate tables should be an array");
    assert!(
        migrated_tables
            .iter()
            .any(|table| table["name"] == "aster_forge_scheduled_tasks")
    );
    assert!(
        migrated_tables
            .iter()
            .any(|table| table["name"] == "aster_forge_runtime_leases")
    );
    assert_eq!(
        output_json["data"]["source"]["database_url"],
        format!(
            "sqlite:///.../{}?mode=rwc",
            source_db_path
                .file_name()
                .and_then(|name| name.to_str())
                .expect("source db file name should be valid utf-8")
        )
    );
    assert_eq!(
        output_json["data"]["target"]["database_url"],
        redact_database_url(&target_database_url)
    );

    let target_db = db::connect_with_metrics(
        &DatabaseConfig {
            url: target_database_url.clone().into(),
            pool_size: 1,
            retry_count: 0,
        },
        &aster_drive_metrics::NoopMetrics::arc(),
    )
    .await
    .unwrap();
    let checkpoint_source_url = scalar_string(
        &target_db,
        DbBackend::Postgres,
        "SELECT source_database_url FROM aster_cli_database_migrations LIMIT 1",
    )
    .await;
    let checkpoint_target_url = scalar_string(
        &target_db,
        DbBackend::Postgres,
        "SELECT target_database_url FROM aster_cli_database_migrations LIMIT 1",
    )
    .await;
    assert_eq!(
        checkpoint_source_url,
        output_json["data"]["source"]["database_url"]
    );
    assert_eq!(
        checkpoint_target_url,
        output_json["data"]["target"]["database_url"]
    );

    assert_migrated_fixture(&target_database_url, DbBackend::Postgres, file_id).await;
}

#[tokio::test]
async fn test_root_binary_database_migrate_postgres_to_mysql_with_progress() {
    let source = async {
        let database_url = common::postgres_test_database_url().await;
        let file_id = seed_migration_fixture(&database_url).await;
        (database_url, file_id)
    };
    let ((source_database_url, file_id), target_database_url) =
        tokio::join!(source, common::mysql_test_database_url());

    let output = run_aster_drive_with_env(
        &[
            "database-migrate",
            "--source-database-url",
            &source_database_url,
            "--target-database-url",
            &target_database_url,
        ],
        &[
            ("ASTER_CLI_PROGRESS", "1"),
            ("ASTER_CLI_COPY_BATCH_SIZE", "1"),
        ],
    );
    assert!(
        output.status.success(),
        "database-migrate stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let output_json: Value =
        serde_json::from_slice(&output.stdout).expect("database-migrate output should be json");
    assert_eq!(output_json["ok"], true);
    assert_eq!(output_json["data"]["ready_to_cutover"], true);
    assert_eq!(output_json["data"]["resume"]["resumed"], false);

    let stderr = String::from_utf8(output.stderr).expect("stderr should be utf-8");
    assert!(stderr.contains("[database-migrate] data_copy:"));

    assert_migrated_fixture(&target_database_url, DbBackend::MySql, file_id).await;
}

#[tokio::test]
async fn test_root_binary_database_migrate_mysql_to_sqlite_happy_path() {
    let source_database_url = common::mysql_test_database_url().await;
    let file_id = seed_migration_fixture(&source_database_url).await;

    let target_db_path = std::env::temp_dir().join(format!(
        "asterdrive-cli-migrate-target-{}.db",
        uuid::Uuid::new_v4()
    ));
    let target_database_url = format!("sqlite://{}?mode=rwc", target_db_path.display());

    let output = run_aster_drive(&[
        "database-migrate",
        "--source-database-url",
        &source_database_url,
        "--target-database-url",
        &target_database_url,
    ]);
    assert!(
        output.status.success(),
        "database-migrate stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let output_json: Value =
        serde_json::from_slice(&output.stdout).expect("database-migrate output should be json");
    assert_eq!(output_json["ok"], true);
    assert_eq!(output_json["data"]["ready_to_cutover"], true);

    assert_migrated_fixture(&target_database_url, DbBackend::Sqlite, file_id).await;
}

#[tokio::test]
async fn test_root_binary_database_migrate_sqlite_resume_from_checkpoint() {
    let source_db_path = std::env::temp_dir().join(format!(
        "asterdrive-cli-resume-source-{}.db",
        uuid::Uuid::new_v4()
    ));
    let source_database_url = format!("sqlite://{}?mode=rwc", source_db_path.display());
    let file_id = seed_migration_fixture(&source_database_url).await;

    let target_db_path = std::env::temp_dir().join(format!(
        "asterdrive-cli-resume-target-{}.db",
        uuid::Uuid::new_v4()
    ));
    let target_database_url = format!("sqlite://{}?mode=rwc", target_db_path.display());

    let first_output = run_aster_drive_with_env(
        &[
            "database-migrate",
            "--source-database-url",
            &source_database_url,
            "--target-database-url",
            &target_database_url,
        ],
        &[
            ("ASTER_CLI_COPY_BATCH_SIZE", "1"),
            ("ASTER_CLI_FAIL_AFTER_BATCHES", "1"),
        ],
    );
    assert!(
        !first_output.status.success(),
        "first migration should fail to exercise resume"
    );
    let error_json: Value =
        serde_json::from_slice(&first_output.stderr).expect("error stderr should stay json");
    assert_eq!(error_json["ok"], false);
    assert!(
        error_json["error"]["message"]
            .as_str()
            .unwrap_or_default()
            .contains("forced failure")
    );

    let target_db = db::connect_with_metrics(
        &DatabaseConfig {
            url: target_database_url.clone().into(),
            pool_size: 1,
            retry_count: 0,
        },
        &aster_drive_metrics::NoopMetrics::arc(),
    )
    .await
    .unwrap();
    let checkpoint_rows = scalar_i64(
        &target_db,
        DbBackend::Sqlite,
        "SELECT COUNT(*) FROM aster_cli_database_migrations",
    )
    .await;
    assert_eq!(checkpoint_rows, 1);
    let checkpoint_source_url = scalar_string(
        &target_db,
        DbBackend::Sqlite,
        "SELECT source_database_url FROM aster_cli_database_migrations LIMIT 1",
    )
    .await;
    let checkpoint_target_url = scalar_string(
        &target_db,
        DbBackend::Sqlite,
        "SELECT target_database_url FROM aster_cli_database_migrations LIMIT 1",
    )
    .await;
    assert_ne!(checkpoint_source_url, source_database_url);
    assert_ne!(checkpoint_target_url, target_database_url);
    assert!(checkpoint_source_url.contains("/.../"));
    assert!(checkpoint_target_url.contains("/.../"));
    assert!(
        checkpoint_source_url.contains(
            source_db_path
                .file_name()
                .and_then(|name| name.to_str())
                .expect("source db file name should be valid utf-8")
        )
    );
    assert!(
        checkpoint_target_url.contains(
            target_db_path
                .file_name()
                .and_then(|name| name.to_str())
                .expect("target db file name should be valid utf-8")
        )
    );

    let second_output = run_aster_drive_with_env(
        &[
            "database-migrate",
            "--source-database-url",
            &source_database_url,
            "--target-database-url",
            &target_database_url,
        ],
        &[("ASTER_CLI_COPY_BATCH_SIZE", "1")],
    );
    assert!(
        second_output.status.success(),
        "resume stderr: {}",
        String::from_utf8_lossy(&second_output.stderr)
    );

    let output_json: Value =
        serde_json::from_slice(&second_output.stdout).expect("resume output should be json");
    assert_eq!(output_json["ok"], true);
    assert_eq!(output_json["data"]["ready_to_cutover"], true);
    assert_eq!(output_json["data"]["resume"]["enabled"], true);
    assert_eq!(output_json["data"]["resume"]["resumed"], true);

    assert_migrated_fixture(&target_database_url, DbBackend::Sqlite, file_id).await;
}

#[tokio::test]
async fn test_root_binary_database_migrate_sqlite_urls_without_mode_default_to_rwc() {
    let source_db_path = std::env::temp_dir().join(format!(
        "asterdrive-cli-source-no-mode-{}.db",
        uuid::Uuid::new_v4()
    ));
    let source_database_url_with_mode = format!("sqlite://{}?mode=rwc", source_db_path.display());
    let file_id = seed_migration_fixture(&source_database_url_with_mode).await;
    let source_database_url = format!("sqlite://{}", source_db_path.display());

    let target_db_path = std::env::temp_dir().join(format!(
        "asterdrive-cli-target-no-mode-{}.db",
        uuid::Uuid::new_v4()
    ));
    let target_database_url = format!("sqlite://{}", target_db_path.display());

    let output = run_aster_drive(&[
        "database-migrate",
        "--source-database-url",
        &source_database_url,
        "--target-database-url",
        &target_database_url,
    ]);
    assert!(
        output.status.success(),
        "database-migrate stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let output_json: Value =
        serde_json::from_slice(&output.stdout).expect("database-migrate output should be json");
    assert_eq!(output_json["ok"], true);
    assert_eq!(output_json["data"]["ready_to_cutover"], true);

    assert_migrated_fixture(
        &format!("{target_database_url}?mode=rwc"),
        DbBackend::Sqlite,
        file_id,
    )
    .await;
}

#[tokio::test]
async fn test_root_binary_database_migrate_allows_consumed_contact_verification_history() {
    let source_db_path = std::env::temp_dir().join(format!(
        "asterdrive-cli-contact-history-source-{}.db",
        uuid::Uuid::new_v4()
    ));
    let source_database_url = format!("sqlite://{}?mode=rwc", source_db_path.display());
    let file_id = seed_migration_fixture(&source_database_url).await;
    seed_contact_verification_history(&source_database_url).await;

    let target_db_path = std::env::temp_dir().join(format!(
        "asterdrive-cli-contact-history-target-{}.db",
        uuid::Uuid::new_v4()
    ));
    let target_database_url = format!("sqlite://{}?mode=rwc", target_db_path.display());

    let output = run_aster_drive(&[
        "database-migrate",
        "--source-database-url",
        &source_database_url,
        "--target-database-url",
        &target_database_url,
    ]);
    assert!(
        output.status.success(),
        "database-migrate stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let output_json: Value =
        serde_json::from_slice(&output.stdout).expect("database-migrate output should be json");
    assert_eq!(output_json["ok"], true);
    assert_eq!(output_json["data"]["ready_to_cutover"], true);
    assert_eq!(
        output_json["data"]["verification"]["unique_conflicts"]
            .as_array()
            .map(Vec::len),
        Some(0)
    );

    let target_db = db::connect_with_metrics(
        &DatabaseConfig {
            url: target_database_url.clone().into(),
            pool_size: 1,
            retry_count: 0,
        },
        &aster_drive_metrics::NoopMetrics::arc(),
    )
    .await
    .unwrap();
    let active_password_reset_tokens = scalar_i64(
        &target_db,
        DbBackend::Sqlite,
        "SELECT COUNT(*) FROM contact_verification_tokens \
         WHERE channel = 'email' AND purpose = 'password_reset' AND consumed_at IS NULL",
    )
    .await;
    let historical_contact_change_tokens = scalar_i64(
        &target_db,
        DbBackend::Sqlite,
        "SELECT COUNT(*) FROM contact_verification_tokens \
         WHERE channel = 'email' AND purpose = 'contact_change' AND consumed_at IS NOT NULL",
    )
    .await;
    assert_eq!(active_password_reset_tokens, 1);
    assert_eq!(historical_contact_change_tokens, 2);

    assert_migrated_fixture(&target_database_url, DbBackend::Sqlite, file_id).await;
}

#[tokio::test]
async fn test_root_binary_database_migrate_human_output_is_readable() {
    let source_db_path = std::env::temp_dir().join(format!(
        "asterdrive-cli-human-source-{}.db",
        uuid::Uuid::new_v4()
    ));
    let source_database_url = format!("sqlite://{}?mode=rwc", source_db_path.display());
    let file_id = seed_migration_fixture(&source_database_url).await;

    let target_db_path = std::env::temp_dir().join(format!(
        "asterdrive-cli-human-target-{}.db",
        uuid::Uuid::new_v4()
    ));
    let target_database_url = format!("sqlite://{}?mode=rwc", target_db_path.display());

    let output = run_aster_drive_with_env(
        &[
            "database-migrate",
            "--output-format",
            "human",
            "--source-database-url",
            &source_database_url,
            "--target-database-url",
            &target_database_url,
        ],
        &[("ASTER_CLI_PROGRESS", "1")],
    );
    assert!(
        output.status.success(),
        "database-migrate stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let stdout = String::from_utf8(output.stdout).expect("human stdout should be utf-8");
    assert!(stdout.contains("Database migration complete"));
    assert!(stdout.contains("Stages:"));
    assert!(stdout.contains("Source:"));
    assert!(stdout.contains("Target:"));
    assert!(stdout.contains("Cutover:"));
    assert!(stdout.contains("[OK] ready"));
    assert!(stdout.contains("Verification:"));
    assert!(serde_json::from_str::<Value>(&stdout).is_err());

    let stderr = String::from_utf8(output.stderr).expect("human stderr should be utf-8");
    assert!(stderr.contains("[database-migrate] data_copy: ["));

    assert_migrated_fixture(&target_database_url, DbBackend::Sqlite, file_id).await;
}

#[tokio::test]
async fn test_root_binary_database_migrate_human_output_supports_forced_color() {
    let source_db_path = std::env::temp_dir().join(format!(
        "asterdrive-cli-human-color-source-{}.db",
        uuid::Uuid::new_v4()
    ));
    let source_database_url = format!("sqlite://{}?mode=rwc", source_db_path.display());
    let _ = seed_migration_fixture(&source_database_url).await;

    let target_db_path = std::env::temp_dir().join(format!(
        "asterdrive-cli-human-color-target-{}.db",
        uuid::Uuid::new_v4()
    ));
    let target_database_url = format!("sqlite://{}?mode=rwc", target_db_path.display());

    let output = run_aster_drive_with_env(
        &[
            "database-migrate",
            "--output-format",
            "human",
            "--source-database-url",
            &source_database_url,
            "--target-database-url",
            &target_database_url,
        ],
        &[("ASTER_CLI_PROGRESS", "1"), ("CLICOLOR_FORCE", "1")],
    );
    assert!(
        output.status.success(),
        "database-migrate stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let stdout = String::from_utf8(output.stdout).expect("forced-color stdout should be utf-8");
    let stderr = String::from_utf8(output.stderr).expect("forced-color stderr should be utf-8");
    assert!(stdout.contains("\u{1b}["));
    assert!(stderr.contains("\u{1b}["));
}

#[tokio::test]
#[expect(
    clippy::disallowed_methods,
    reason = "legacy unprepared SQL (`sea_orm::ConnectionTrait::execute_unprepared`) predates the Forge database helper adoption; migrate in the owning flow"
)]
async fn migration_preflight_checks_legacy_data_before_accepting_only_empty_legacy_tables() {
    let source = setup_database_url().await;
    let target = setup_database_url().await;
    let db = db::connect_with_metrics(
        &DatabaseConfig {
            url: source.clone().into(),
            pool_size: 1,
            retry_count: 0,
        },
        &aster_drive_metrics::NoopMetrics::arc(),
    )
    .await
    .unwrap();
    let run = || {
        run_aster_drive(&[
            "database-migrate",
            "--source-database-url",
            &source,
            "--target-database-url",
            &target,
            "--dry-run",
        ])
    };
    for table in [
        "storage_policy_credentials",
        "storage_connector_application_configs",
    ] {
        db.execute_unprepared(&format!(
            "CREATE TABLE {table} (id INTEGER PRIMARY KEY, secret TEXT)"
        ))
        .await
        .unwrap();
        let empty = run();
        assert!(
            empty.status.success(),
            "{}",
            String::from_utf8_lossy(&empty.stderr)
        );
        let report: Value = serde_json::from_slice(&empty.stdout).unwrap();
        assert!(
            !report["data"]["tables"]
                .as_array()
                .unwrap()
                .iter()
                .any(|entry| entry["name"] == table)
        );
        db.execute_unprepared(&format!(
            "INSERT INTO {table} VALUES (1, 'legacy-secret-marker')"
        ))
        .await
        .unwrap();
        let populated = run();
        assert!(!populated.status.success());
        assert!(populated.stdout.is_empty());
        let error: Value = serde_json::from_slice(&populated.stderr).unwrap();
        let message = error["error"]["message"].as_str().unwrap();
        assert!(
            message.contains("unmigrated rows")
                && message.contains(table)
                && message.contains("0.5.x"),
            "{message}"
        );
        assert!(!message.contains("legacy-secret-marker"));
        assert_eq!(
            scalar_i64(
                &db,
                DbBackend::Sqlite,
                &format!("SELECT COUNT(*) FROM {table}")
            )
            .await,
            1
        );
        db.execute_unprepared(&format!("DELETE FROM {table}"))
            .await
            .unwrap();
    }
    db.execute_unprepared("ALTER TABLE storage_policies ADD COLUMN access_key TEXT")
        .await
        .unwrap();
    db.execute_unprepared("INSERT INTO storage_policies (name, connector_id, access_key, created_at, updated_at) VALUES ('legacy', 'asterdrive.storage.local', 'static-secret-marker', CURRENT_TIMESTAMP, CURRENT_TIMESTAMP)").await.unwrap();
    let static_credentials = run();
    assert!(!static_credentials.status.success());
    let error: Value = serde_json::from_slice(&static_credentials.stderr).unwrap();
    assert!(
        error["error"]["message"]
            .as_str()
            .unwrap()
            .contains("unmigrated static storage credential")
    );
    assert!(!String::from_utf8_lossy(&static_credentials.stderr).contains("static-secret-marker"));
    db.execute_unprepared("DELETE FROM storage_policies WHERE name = 'legacy'")
        .await
        .unwrap();
    db.execute_unprepared("CREATE TABLE unknown_product_data (id INTEGER)")
        .await
        .unwrap();
    let unknown = run();
    assert!(!unknown.status.success());
    let error: Value = serde_json::from_slice(&unknown.stderr).unwrap();
    assert!(
        error["error"]["message"]
            .as_str()
            .unwrap()
            .contains("unsupported tables")
    );
    assert!(
        error["error"]["message"]
            .as_str()
            .unwrap()
            .contains("unknown_product_data")
    );
    db.close().await.unwrap();
}

const TOTP_IMPORT_MIGRATION: &str = "m20261227_000006_import_totp_factors";
const CLI_MFA_KEY: &str = "cli-mfa-master-key-0123456789abcdef012345";
const CLI_OTHER_MFA_KEY: &str = "cli-other-master-key-0123456789abcdef012345";
const CLI_LEGACY_MFA_KEY: &str = " cli-legacy-mfa-key-0123456789abcdef012345 ";
const LEGACY_MFA_SECRET_CONTEXT: &[u8] = b"asterdrive:mfa-secret:v1";

struct PreAccountAdoptionMigrator;

impl MigratorTrait for PreAccountAdoptionMigrator {
    fn migrations() -> Vec<Box<dyn aster_drive_migration::MigrationTrait>> {
        let migrations = CurrentMigrator::migrations();
        let position = migrations
            .iter()
            .position(|migration| migration.name() == "m20261227_000001_import_accounts")
            .expect("account import migration should be registered");
        let mut prefix = migrations;
        prefix.truncate(position);
        prefix
    }
}

fn seal_legacy_totp(key: &str, user_id: i64, secret: &[u8]) -> String {
    let aad = format!("mfa_factor:{user_id}:totp");
    aster_forge_crypto::encrypt_secret(
        key.as_bytes(),
        LEGACY_MFA_SECRET_CONTEXT,
        aad.as_bytes(),
        secret,
    )
    .expect("legacy TOTP factor should seal")
}

/// Builds a pre-adoption target database holding one active legacy user and TOTP factor per
/// entry `(user_id, username, email, sealed_secret)`.
async fn legacy_totp_target_database(
    directory: &std::path::Path,
    factors: &[(i64, &str, &str, String)],
) -> String {
    let path = directory.join(format!("legacy-totp-target-{}.db", uuid::Uuid::new_v4()));
    let url = format!("sqlite://{}?mode=rwc", path.display());
    let db = db::connect_with_metrics(
        &DatabaseConfig {
            url: url.clone().into(),
            pool_size: 1,
            retry_count: 0,
        },
        &aster_drive_metrics::NoopMetrics::arc(),
    )
    .await
    .unwrap();
    aster_forge_db_migration::run_product_migrations::<PreAccountAdoptionMigrator>(
        &db,
        aster_drive_migration::forge_migrations(),
        &aster_drive_migration::database_migration_lock_options(),
        aster_drive_migration::system_clock(),
    )
    .await
    .expect("pre-adoption schema should apply");
    let now = chrono::DateTime::from_timestamp(1_800_000_000, 0)
        .expect("fixture timestamp should be valid");
    for (user_id, username, email, ciphertext) in factors {
        db.execute_raw(Statement::from_sql_and_values(
            DbBackend::Sqlite,
            "INSERT INTO users (id, username, email, password_hash, role, status, session_version, \
             email_verified_at, pending_email, storage_used, storage_quota, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
            vec![
                (*user_id).into(),
                (*username).into(),
                (*email).into(),
                format!("hash-{user_id}").into(),
                "user".into(),
                "active".into(),
                3_i64.into(),
                Some(now).into(),
                Option::<String>::None.into(),
                0_i64.into(),
                0_i64.into(),
                now.into(),
                now.into(),
            ],
        ))
        .await
        .expect("legacy user should insert");
        db.execute_raw(Statement::from_sql_and_values(
            DbBackend::Sqlite,
            "INSERT INTO user_profiles (user_id, display_name, wopi_user_info, avatar_source, \
             avatar_key, avatar_version, created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
            vec![
                (*user_id).into(),
                format!("Legacy {username}").into(),
                Option::<String>::None.into(),
                "none".into(),
                Option::<String>::None.into(),
                0_i32.into(),
                now.into(),
                now.into(),
            ],
        ))
        .await
        .expect("legacy profile should insert");
        db.execute_raw(Statement::from_sql_and_values(
            DbBackend::Sqlite,
            "INSERT INTO mfa_factors (id, user_id, method, name, secret_ciphertext, \
             secret_version, enabled_at, last_used_at, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
            vec![
                (*user_id).into(),
                (*user_id).into(),
                "totp".into(),
                "Authenticator app".into(),
                ciphertext.clone().into(),
                1_i32.into(),
                now.into(),
                Option::<chrono::DateTime<Utc>>::None.into(),
                now.into(),
                now.into(),
            ],
        ))
        .await
        .expect("legacy TOTP factor should insert");
    }
    db.close().await.unwrap();
    url
}

fn write_migration_config(path: &std::path::Path, current_key: &str, legacy_key: Option<&str>) {
    let mut config = aster_drive::config::Config::default();
    config.auth.set_envelope_key(
        aster_drive::config::MasterKeySetting::Master,
        aster_forge_crypto::MasterKey::new(current_key).expect("test master key should be valid"),
    );
    config.auth.legacy_mfa_secret_key = legacy_key.map(str::to_owned);
    std::fs::write(
        path,
        toml::to_string_pretty(&config).expect("test config should serialize"),
    )
    .unwrap();
}

#[tokio::test]
async fn database_migrate_imports_legacy_totp_with_configured_mfa_keys() {
    let directory = aster_forge_utils::raii::TempDirGuard::new(
        std::env::temp_dir().join(format!("aster-cli-totp-context-{}", uuid::Uuid::new_v4())),
        "CLI migration TOTP context fixture",
    );
    std::fs::create_dir_all(directory.path()).unwrap();
    let source = setup_database_url().await;
    let current_ciphertext = seal_legacy_totp(CLI_MFA_KEY, 101, b"0123456789abcdef");
    let legacy_ciphertext = seal_legacy_totp(CLI_LEGACY_MFA_KEY, 102, b"12345678901234567890");
    let target = legacy_totp_target_database(
        directory.path(),
        &[
            (101, "alice", "alice@legacy.example", current_ciphertext),
            (102, "bobby", "bob@legacy.example", legacy_ciphertext),
        ],
    )
    .await;

    // The instance config lives at the default location (`data/config.toml`); its current key
    // is overridden through the service environment and its legacy key stays in the file.
    let data_dir = directory.path().join("data");
    std::fs::create_dir_all(&data_dir).unwrap();
    write_migration_config(
        &data_dir.join("config.toml"),
        CLI_OTHER_MFA_KEY,
        Some(CLI_LEGACY_MFA_KEY),
    );

    let output = run_aster_drive_with_env_in_dir(
        &[
            "database-migrate",
            "--source-database-url",
            &source,
            "--target-database-url",
            &target,
        ],
        &[("ASTER__AUTH__MFA_SECRET_KEY", CLI_MFA_KEY)],
        directory.path(),
    );
    assert!(
        !output.status.success(),
        "the target holds legacy rows, so the copy phase must stop at the empty-target check"
    );
    let error: Value = serde_json::from_slice(&output.stderr).unwrap();
    let message = error["error"]["message"]
        .as_str()
        .expect("migration error message should be present");
    assert!(
        message.contains("target database must be empty"),
        "the TOTP import should finish before the target-empty guard: {message}"
    );
    assert!(
        !message.contains("legacy TOTP factor"),
        "configured MFA keys must import the legacy factors: {message}"
    );

    let target_db = db::connect_with_metrics(
        &DatabaseConfig {
            url: target.into(),
            pool_size: 1,
            retry_count: 0,
        },
        &aster_drive_metrics::NoopMetrics::arc(),
    )
    .await
    .unwrap();
    assert_eq!(
        scalar_i64(
            &target_db,
            DbBackend::Sqlite,
            "SELECT COUNT(*) FROM aster_forge_auth_totp_factors",
        )
        .await,
        2,
        "both factors should be imported with the file legacy key and the environment key"
    );
    assert_eq!(
        scalar_i64(
            &target_db,
            DbBackend::Sqlite,
            &format!(
                "SELECT COUNT(*) FROM seaql_migrations WHERE version = '{TOTP_IMPORT_MIGRATION}'"
            ),
        )
        .await,
        1,
        "the TOTP import migration should be recorded"
    );
    target_db.close().await.unwrap();
}

#[tokio::test]
async fn database_migrate_refuses_legacy_totp_without_configured_mfa_key() {
    let directory = aster_forge_utils::raii::TempDirGuard::new(
        std::env::temp_dir().join(format!("aster-cli-totp-no-key-{}", uuid::Uuid::new_v4())),
        "CLI migration no-key fixture",
    );
    std::fs::create_dir_all(directory.path()).unwrap();
    let source = setup_database_url().await;
    let ciphertext = seal_legacy_totp(CLI_MFA_KEY, 101, b"0123456789abcdef");
    let target = legacy_totp_target_database(
        directory.path(),
        &[(101, "alice", "alice@legacy.example", ciphertext.clone())],
    )
    .await;

    let output = run_aster_drive_with_env_in_dir(
        &[
            "database-migrate",
            "--source-database-url",
            &source,
            "--target-database-url",
            &target,
        ],
        &[],
        directory.path(),
    );
    assert!(
        !output.status.success(),
        "a legacy TOTP factor without a configured key must refuse the upgrade"
    );
    let stderr = String::from_utf8(output.stderr).expect("error stderr should be utf-8");
    let error: Value = serde_json::from_str(&stderr).unwrap();
    let message = error["error"]["message"]
        .as_str()
        .expect("migration error message should be present");
    assert!(message.contains("legacy TOTP factor"), "{message}");
    assert!(message.contains("account 101"), "{message}");
    assert!(message.contains("mfa_factors row 1"), "{message}");
    assert!(message.contains("without the MFA key"), "{message}");
    assert!(
        !stderr.contains(&ciphertext),
        "the refusal must never echo the stored ciphertext"
    );

    let target_db = db::connect_with_metrics(
        &DatabaseConfig {
            url: target.into(),
            pool_size: 1,
            retry_count: 0,
        },
        &aster_drive_metrics::NoopMetrics::arc(),
    )
    .await
    .unwrap();
    assert_eq!(
        scalar_i64(
            &target_db,
            DbBackend::Sqlite,
            &format!(
                "SELECT COUNT(*) FROM seaql_migrations WHERE version = '{TOTP_IMPORT_MIGRATION}'"
            ),
        )
        .await,
        0,
        "the refused import must not be recorded"
    );
    assert_eq!(
        scalar_i64(
            &target_db,
            DbBackend::Sqlite,
            "SELECT COUNT(*) FROM aster_forge_auth_totp_factors",
        )
        .await,
        0,
        "no Forge factor should be written without a key"
    );
    assert_eq!(
        scalar_i64(
            &target_db,
            DbBackend::Sqlite,
            "SELECT COUNT(*) FROM mfa_factors",
        )
        .await,
        1,
        "the legacy factor stays in place for the previous release"
    );
    target_db.close().await.unwrap();
}

#[tokio::test]
async fn database_migrate_rejects_a_missing_explicit_config_file() {
    let directory = aster_forge_utils::raii::TempDirGuard::new(
        std::env::temp_dir().join(format!(
            "aster-cli-migration-config-missing-{}",
            uuid::Uuid::new_v4()
        )),
        "CLI migration missing config fixture",
    );
    std::fs::create_dir_all(directory.path()).unwrap();
    let source = setup_database_url().await;
    let target = format!(
        "sqlite://{}?mode=rwc",
        directory.path().join("target.db").display()
    );
    let missing = directory.path().join("missing-config.toml");
    let output = run_aster_drive_with_env_in_dir(
        &[
            "--config-file",
            missing.to_str().unwrap(),
            "database-migrate",
            "--source-database-url",
            &source,
            "--target-database-url",
            &target,
        ],
        &[],
        directory.path(),
    );
    assert!(!output.status.success());
    let error: Value = serde_json::from_slice(&output.stderr).unwrap();
    let message = error["error"]["message"]
        .as_str()
        .expect("migration error message should be present");
    assert!(
        message.contains("does not exist") && message.contains("configuration file"),
        "{message}"
    );
    assert!(
        !std::path::Path::new(
            target
                .strip_prefix("sqlite://")
                .unwrap()
                .split('?')
                .next()
                .unwrap()
        )
        .exists(),
        "a configuration error should stop before creating the target database"
    );
}
