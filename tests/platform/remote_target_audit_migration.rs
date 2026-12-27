//! Remote-target audit names migrate logs and action selection as one DML transaction.
use crate::common;
use aster_drive_migration::{CurrentMigrator, Migrator, MigratorTrait};
use sea_orm::sea_query::{Alias, Expr, ExprTrait, Order, Query};
use sea_orm::{ConnectionTrait, Database, DatabaseConnection};

const MIGRATION: &str = "m20261105_000002_remote_target_audit_names";
const ACTIONS: &[(&str, &str)] = &[
    (
        "admin_create_remote_ingress_profile",
        "admin_create_remote_storage_target",
    ),
    (
        "admin_update_remote_ingress_profile",
        "admin_update_remote_storage_target",
    ),
    (
        "admin_delete_remote_ingress_profile",
        "admin_delete_remote_storage_target",
    ),
    (
        "follower_ingress_profile_create",
        "follower_storage_target_create",
    ),
    (
        "follower_ingress_profile_update",
        "follower_storage_target_update",
    ),
    (
        "follower_ingress_profile_delete",
        "follower_storage_target_delete",
    ),
];
const DETAILS: &str =
    r#"{ "target_key": "old-target", "driver_type": "s3", "note": "remote_ingress_profile" }"#;

/// Inserts one historical audit row into the pre-import `audit_logs` table the way the
/// pre-Forge runtime row helpers wrote it (the `aster_forge_db::create_audit_log_row` helper is
/// gone on Forge HEAD).
#[expect(
    clippy::too_many_arguments,
    reason = "the historical audit fixture spells out every stored column so each test row stays readable"
)]
#[expect(
    clippy::disallowed_methods,
    reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
)]
async fn insert_audit_log_row(
    db: &DatabaseConnection,
    action: &str,
    entity_type: &str,
    entity_id: Option<i64>,
    entity_name: Option<&str>,
    details: Option<&str>,
    ip_address: Option<&str>,
    user_agent: Option<&str>,
) {
    db.execute(
        &Query::insert()
            .into_table(Alias::new("audit_logs"))
            .columns(
                [
                    "user_id",
                    "action",
                    "entity_type",
                    "entity_id",
                    "entity_name",
                    "details",
                    "ip_address",
                    "user_agent",
                    "created_at",
                ]
                .map(Alias::new),
            )
            .values_panic([
                Expr::val(0_i64),
                Expr::val(action),
                Expr::val(entity_type),
                Expr::val(entity_id),
                Expr::val(entity_name),
                Expr::val(details),
                Expr::val(ip_address),
                Expr::val(user_agent),
                Expr::val(chrono::Utc::now()),
            ])
            .to_owned(),
    )
    .await
    .unwrap();
}

/// Seed old and current audit identifiers plus action selection before the terminology migration.
#[expect(
    clippy::disallowed_methods,
    reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
)]
async fn fixture(db: &DatabaseConnection, config: &str) {
    let position = CurrentMigrator::migrations()
        .iter()
        .position(|m| m.name() == MIGRATION)
        .unwrap();
    CurrentMigrator::up(db, Some(u32::try_from(position).unwrap()))
        .await
        .unwrap();
    for (index, (old, new)) in ACTIONS.iter().enumerate() {
        for (offset, action, entity) in [
            (0_i64, *old, "remote_ingress_profile"),
            (100_i64, *new, "remote_storage_target"),
        ] {
            insert_audit_log_row(
                db,
                action,
                entity,
                Some(offset + i64::try_from(index).unwrap()),
                Some("Historical target snapshot"),
                Some(DETAILS),
                Some("127.0.0.1"),
                Some("historic-agent"),
            )
            .await;
        }
    }
    insert_audit_log_row(
        db,
        "server_start",
        "system_config",
        None,
        None,
        None,
        None,
        None,
    )
    .await;
    db.execute(
        &Query::insert()
            .into_table(Alias::new("system_config"))
            .columns(["key", "value", "category", "description", "updated_at"].map(Alias::new))
            .values_panic([
                "audit_log_recorded_actions".into(),
                config.into(),
                "audit".into(),
                "Stored action selection".into(),
                chrono::Utc::now().into(),
            ])
            .to_owned(),
    )
    .await
    .unwrap();
}

/// Whether the database still has `table`; the legacy tables exist until the Forge import
/// migrations move their rows into `aster_forge_*` and drop them.
async fn table_exists(db: &DatabaseConnection, table: &str) -> bool {
    aster_drive_migration::SchemaManager::new(db)
        .has_table(table)
        .await
        .unwrap()
}

/// Read the stored action selection after migration without applying runtime normalization.
/// Reads the legacy table until the Forge import moves it, then `aster_forge_system_config`.
async fn read_config(db: &DatabaseConnection) -> String {
    let table = if table_exists(db, "system_config").await {
        "system_config"
    } else {
        "aster_forge_system_config"
    };
    db.query_one(
        &Query::select()
            .column(Alias::new("value"))
            .from(Alias::new(table))
            .and_where(Expr::col(Alias::new("key")).eq("audit_log_recorded_actions"))
            .to_owned(),
    )
    .await
    .unwrap()
    .unwrap()
    .try_get_by_index(0)
    .unwrap()
}

/// Read the complete historical audit snapshots for exact before/after preservation assertions.
/// Reads the legacy table until the Forge import moves it, then `aster_forge_audit_logs`; both
/// tables carry the same historical columns.
async fn logs(db: &DatabaseConnection) -> Vec<serde_json::Value> {
    let table = if table_exists(db, "audit_logs").await {
        "audit_logs"
    } else {
        "aster_forge_audit_logs"
    };
    db.query_all(
        &Query::select()
            .columns(
                [
                    "id",
                    "user_id",
                    "action",
                    "entity_type",
                    "entity_id",
                    "entity_name",
                    "details",
                    "ip_address",
                    "user_agent",
                    "created_at",
                ]
                .map(Alias::new),
            )
            .from(Alias::new(table))
            .order_by(Alias::new("id"), Order::Asc)
            .to_owned(),
    )
    .await
    .unwrap()
    .iter()
    .map(|row| {
        serde_json::json!({
            "id":row.try_get::<i64>("", "id").unwrap(),
            "user_id":row.try_get::<i64>("", "user_id").unwrap(),
            "action":row.try_get::<String>("", "action").unwrap(),
            "entity_type":row.try_get::<String>("", "entity_type").unwrap(),
            "entity_id":row.try_get::<Option<i64>>("", "entity_id").unwrap(),
            "entity_name":row.try_get::<Option<String>>("", "entity_name").unwrap(),
            "details":row.try_get::<Option<String>>("", "details").unwrap(),
            "ip_address":row.try_get::<Option<String>>("", "ip_address").unwrap(),
            "user_agent":row.try_get::<Option<String>>("", "user_agent").unwrap(),
            "created_at":row.try_get::<chrono::DateTime<chrono::Utc>>("", "created_at").unwrap(),
        })
    })
    .collect()
}

/// Verify exact identifier conversion, data preservation, idempotence and reverse migration.
#[expect(
    clippy::disallowed_methods,
    reason = "legacy migration rollback (`sea_orm_migration::MigratorTrait::down`) predates the Forge database helper adoption; migrate in the owning flow"
)]
async fn assert_migration(db: &DatabaseConnection) {
    let selection = serde_json::to_string(
        &ACTIONS
            .iter()
            .map(|(old, _)| *old)
            .chain(["server_start"])
            .collect::<Vec<_>>(),
    )
    .unwrap();
    fixture(db, &selection).await;
    let before = logs(db).await;
    // The terminology migration runs before the Forge import migrations that move and drop the
    // legacy tables, so apply it alone first to verify its own conversion and reverse migration.
    CurrentMigrator::up(db, Some(1)).await.unwrap();
    let after = logs(db).await;
    assert_eq!(after.len(), before.len());
    for (original, migrated) in before.iter().zip(&after) {
        let mut expected = original.clone();
        for (old, new) in ACTIONS {
            if expected["action"] == *old {
                expected["action"] = (*new).into();
            }
        }
        if expected["entity_type"] == "remote_ingress_profile" {
            expected["entity_type"] = "remote_storage_target".into();
        }
        assert_eq!(
            *migrated, expected,
            "only exact action/entity identifiers may change"
        );
    }
    let migrated_selection = read_config(db).await;
    let actions =
        aster_drive::config::audit::parse_recorded_actions_config_value(&migrated_selection)
            .unwrap();
    assert_eq!(actions.len(), 7);
    for (action, (_, new)) in actions.iter().zip(ACTIONS) {
        assert_eq!(action.as_str(), *new);
    }
    assert_eq!(actions.last().unwrap().as_str(), "server_start");
    CurrentMigrator::down(db, Some(1)).await.unwrap();
    assert_eq!(read_config(db).await, selection);
    let down = logs(db).await;
    for entry in &down[..12] {
        assert_eq!(entry["entity_type"], "remote_ingress_profile");
        assert_eq!(entry["details"], DETAILS);
    }
    CurrentMigrator::up(db, Some(1)).await.unwrap();
    assert_eq!(logs(db).await, after);
    assert_eq!(read_config(db).await, migrated_selection);
    // Complete the production history: Forge entries run, then the remaining product migrations
    // import the migrated rows into the Forge tables and drop the legacy tables.
    Migrator::up(db, None).await.unwrap();
    assert!(!table_exists(db, "audit_logs").await);
    assert!(!table_exists(db, "system_config").await);
    assert_eq!(logs(db).await, after);
    assert_eq!(read_config(db).await, migrated_selection);
    // A repeated production run is a no-op.
    Migrator::up(db, None).await.unwrap();
    assert_eq!(logs(db).await, after);
    assert_eq!(read_config(db).await, migrated_selection);
}

/// Verify malformed action selection blocks migration without rewriting logs or disclosing its value.
async fn assert_invalid_config(db: &DatabaseConnection) {
    fixture(db, "invalid-array-do-not-log").await;
    let before = logs(db).await;
    // The production entry reports the cause through `operator_detail`, never the stored value.
    let error = Migrator::run(
        db,
        aster_drive_migration::MigrationContext::without_mfa_key(
            aster_drive_migration::system_clock(),
        ),
    )
    .await
    .expect_err("malformed action selection must block the production migration");
    let detail = error.operator_detail().to_string();
    assert!(detail.contains("audit_log_recorded_actions"), "{detail}");
    assert!(!detail.contains("invalid-array-do-not-log"), "{detail}");
    assert!(!error.to_string().contains("invalid-array-do-not-log"));
    assert_eq!(logs(db).await, before);
    assert_eq!(read_config(db).await, "invalid-array-do-not-log");
}

/// Verify audit names migrate sqlite.
#[tokio::test]
async fn audit_names_migrate_sqlite() {
    assert_migration(&Database::connect("sqlite::memory:").await.unwrap()).await;
}

/// Verify audit names migrate postgres.
#[tokio::test]
async fn audit_names_migrate_postgres() {
    assert_migration(
        &Database::connect(common::postgres_empty_test_database_url().await)
            .await
            .unwrap(),
    )
    .await;
}

/// Verify audit names migrate mysql.
#[tokio::test]
async fn audit_names_migrate_mysql() {
    assert_migration(
        &Database::connect(common::mysql_empty_test_database_url().await)
            .await
            .unwrap(),
    )
    .await;
}

/// Verify audit names invalid config sqlite.
#[tokio::test]
async fn audit_names_invalid_config_sqlite() {
    assert_invalid_config(&Database::connect("sqlite::memory:").await.unwrap()).await;
}

/// Verify audit names invalid config postgres.
#[tokio::test]
async fn audit_names_invalid_config_postgres() {
    assert_invalid_config(
        &Database::connect(common::postgres_empty_test_database_url().await)
            .await
            .unwrap(),
    )
    .await;
}

/// Verify audit names invalid config mysql.
#[tokio::test]
async fn audit_names_invalid_config_mysql() {
    assert_invalid_config(
        &Database::connect(common::mysql_empty_test_database_url().await)
            .await
            .unwrap(),
    )
    .await;
}

/// Verify audit names preserve empty selection and merge duplicate names.
#[tokio::test]
async fn audit_names_preserve_empty_selection_and_merge_duplicate_names() {
    for (input, expected) in [
        ("[]", "[]"),
        (
            r#"["admin_create_remote_ingress_profile","admin_create_remote_storage_target","server_start"]"#,
            r#"["admin_create_remote_storage_target","server_start"]"#,
        ),
    ] {
        let db = Database::connect("sqlite::memory:").await.unwrap();
        fixture(&db, input).await;
        Migrator::up(&db, None).await.unwrap();
        assert_eq!(read_config(&db).await, expected);
    }
}

/// Verify audit names update failure rolls back logs and action selection.
#[tokio::test]
#[expect(
    clippy::disallowed_methods,
    reason = "legacy unprepared SQL (`sea_orm::ConnectionTrait::execute_unprepared`) predates the Forge database helper adoption; migrate in the owning flow"
)]
async fn audit_names_update_failure_rolls_back_logs_and_action_selection() {
    let db = Database::connect("sqlite::memory:").await.unwrap();
    let config = r#"["admin_create_remote_ingress_profile"]"#;
    fixture(&db, config).await;
    let before = logs(&db).await;
    db.execute_unprepared("CREATE TRIGGER reject_audit_update BEFORE UPDATE ON audit_logs BEGIN SELECT RAISE(ABORT, 'injected audit failure'); END").await.unwrap();
    assert!(Migrator::up(&db, None).await.is_err());
    assert_eq!(logs(&db).await, before);
    assert_eq!(read_config(&db).await, config);
    db.execute_unprepared("DROP TRIGGER reject_audit_update")
        .await
        .unwrap();
    Migrator::up(&db, None).await.unwrap();
    assert_eq!(
        read_config(&db).await,
        r#"["admin_create_remote_storage_target"]"#
    );
}
