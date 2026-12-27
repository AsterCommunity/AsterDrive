//! 集成测试：`migration`。

use crate::common;

use aster_drive_migration::{CurrentMigrator, Migrator, MigratorTrait};
use sea_orm::{
    ConnectOptions, ConnectionTrait, Database, DatabaseConnection, DbBackend, DbErr,
    FromQueryResult, Statement,
};

const ALLOW_SHARED_WEBDAV_LOCKS_MIGRATION: &str = "m20260604_000001_allow_shared_webdav_locks";
const RENAME_UPLOAD_SESSION_OBJECT_FIELDS_MIGRATION: &str =
    "m20260618_000001_rename_upload_session_object_fields";
const REMOVE_STORAGE_POLICY_LEGACY_MIGRATION: &str =
    "m20260820_000001_remove_storage_policy_legacy";
const ENFORCE_JSON_TEXT_NOT_NULL_MIGRATION: &str = "m20260620_000001_enforce_json_text_not_null";
const RENAME_MANAGED_INGRESS_PROFILES_MIGRATION: &str =
    "m20260704_000001_rename_managed_ingress_profiles_to_remote_storage_targets";
const DROP_REMOTE_STORAGE_TARGET_MAX_FILE_SIZE_MIGRATION: &str =
    "m20260705_000001_drop_remote_storage_target_max_file_size";
const ALIGN_FORGE_AUDIT_CONTRACT_MIGRATION: &str = "m20260712_000001_align_forge_audit_contract";
const ADD_FORGE_AUDIT_QUERY_INDEXES_MIGRATION: &str =
    "m20260712_000002_add_forge_audit_query_indexes";
const ALIGN_FORGE_SYSTEM_CONFIG_CONTRACT_MIGRATION: &str =
    "m20260712_000003_align_forge_system_config_contract";
const ALIGN_FORGE_MAIL_OUTBOX_CONTRACT_MIGRATION: &str =
    "m20260712_000004_align_forge_mail_outbox_contract";
const RUNTIME_LEASES_MIGRATION: &str = "m20260713_000001_runtime_leases";
const BIND_EXTERNAL_AUTH_LOGIN_FLOWS_MIGRATION: &str =
    "m20260716_000001_bind_external_auth_login_flows";
const ADD_UPLOAD_SESSION_KIND_MIGRATION: &str = "m20260717_000001_add_upload_session_kind";
const ADD_UPLOAD_PROVIDER_SESSION_MIGRATION: &str = "m20260719_000001_add_upload_provider_session";
const REQUIRE_UPLOAD_SESSION_KIND_MIGRATION: &str = "m20260723_000001_require_upload_session_kind";
const REMOTE_TUNNEL_OWNERS_MIGRATION: &str = "m20260725_000001_remote_tunnel_owners";
const PROVIDER_RELAY_RESUMABLE_UPLOAD_MIGRATION: &str =
    "m20260728_000001_provider_relay_resumable_upload";
const REFACTOR_RESOURCE_LOCKS_MIGRATION: &str = "m20260803_000001_refactor_resource_locks";
const STORAGE_POLICY_CONNECTOR_CONFIGS_MIGRATION: &str =
    "m20260803_000002_storage_policy_connector_configs";
const ALLOW_CONNECTOR_POLICY_WRITES_WITH_LEGACY_SCHEMA_MIGRATION: &str =
    "m20260805_000001_allow_connector_policy_writes_with_legacy_schema";
const CANONICAL_FILE_REVISION_LEDGER_MIGRATION: &str =
    "m20260813_000001_canonical_file_revision_ledger";
const VIRTUAL_EMPTY_FILE_BLOBS_MIGRATION: &str = "m20260815_000001_virtual_empty_file_blobs";
const STORAGE_PLACEMENT_PROFILES_MIGRATION: &str = "m20260825_000001_storage_placement_profiles";
const EXTERNAL_AUTH_CALLBACK_MODE_MIGRATION: &str = "m20260913_000001_external_auth_callback_mode";
const FOLDER_ICONS_MIGRATION: &str = "m20260917_000001_folder_icons";
const RETIRE_CLAIMED_BLOBS_MIGRATION: &str = "m20261130_000002_retire_claimed_blobs_from_dedup_key";
const RETIRE_CLAIMED_BLOBS_OLD_INDEX: &str = "idx_file_blobs_hash_policy_backing";
const RETIRE_CLAIMED_BLOBS_NEW_INDEX: &str = "idx_file_blobs_hash_policy_backing_adoptable";
/// Product migrations that move each legacy table onto its Forge-owned table and drop the legacy
/// table. Their `down` refuses (they are one-way), so rollback tests stay below them.
const IMPORT_SYSTEM_CONFIG_MIGRATION: &str = "m20261226_000001_import_system_config";
const DISCARD_RUNTIME_LEASES_MIGRATION: &str = "m20261226_000002_discard_runtime_leases";
const IMPORT_SCHEDULED_TASKS_MIGRATION: &str = "m20261226_000003_import_scheduled_tasks";
const IMPORT_MAIL_OUTBOX_MIGRATION: &str = "m20261226_000004_import_mail_outbox";
const IMPORT_AUDIT_LOGS_MIGRATION: &str = "m20261226_000005_import_audit_logs";
const IMPORT_BACKGROUND_TASKS_MIGRATION: &str = "m20261226_000006_forge_background_tasks";
const IMPORT_ACCOUNTS_MIGRATION: &str = "m20261227_000001_import_accounts";
const DISCARD_LEGACY_AUTH_STATE_MIGRATION: &str = "m20261227_000002_discard_legacy_auth_state";
const IMPORT_EXTERNAL_IDENTITIES_MIGRATION: &str = "m20261227_000003_import_external_identities";
const SESSION_EXTRAS_MIGRATION: &str = "m20261227_000004_session_extras";
const REMOTE_REQUEST_NONCES_MIGRATION: &str = "m20261227_000005_remote_request_nonces";
const IMPORT_TOTP_MIGRATION: &str = "m20261227_000006_import_totp_factors";
const DROP_USER_INVITATIONS_MIGRATION: &str = "m20261227_000007_drop_user_invitations";
const DROP_USER_EMAIL_CLAIMS_MIGRATION: &str = "m20261228_000001_drop_user_email_claims";

#[expect(
    clippy::disallowed_methods,
    reason = "legacy migration rollback (`sea_orm_migration::MigratorTrait::down`) predates the Forge database helper adoption; migrate in the owning flow"
)]
async fn assert_folder_icon_upgrade_on_backend(db: &DatabaseConnection) {
    CurrentMigrator::up(db, Some(steps_before_migration(FOLDER_ICONS_MIGRATION)))
        .await
        .expect("schema before folder icons should apply");
    let backend = db.get_database_backend();
    db.execute_raw(Statement::from_string(
        backend,
        "INSERT INTO folders (id, name, created_by_username, created_at, updated_at) \
         VALUES (60917, 'Existing folder', 'migration', CURRENT_TIMESTAMP, CURRENT_TIMESTAMP)",
    ))
    .await
    .expect("pre-migration folder should insert");

    CurrentMigrator::up(db, Some(1))
        .await
        .expect("folder icon migration should apply");
    let row = db
        .query_one_raw(Statement::from_string(
            backend,
            "SELECT icon_kind, icon_value FROM folders WHERE id = 60917",
        ))
        .await
        .expect("folder icon columns should query")
        .expect("existing folder should remain");
    assert_eq!(row.try_get_by_index::<String>(0).unwrap(), "default");
    assert_eq!(row.try_get_by_index::<Option<String>>(1).unwrap(), None);

    assert!(
        db.execute_raw(Statement::from_string(
            backend,
            "UPDATE folders SET icon_kind = 'builtin', icon_value = NULL WHERE id = 60917",
        ))
        .await
        .is_err()
    );
    db.execute_raw(Statement::from_string(
        backend,
        "UPDATE folders SET icon_kind = 'builtin', icon_value = 'documents' WHERE id = 60917",
    ))
    .await
    .expect("valid folder icon pair should persist");

    CurrentMigrator::down(db, Some(1))
        .await
        .expect("folder icon migration should roll back");
    let manager = aster_drive_migration::SchemaManager::new(db);
    assert!(!manager.has_column("folders", "icon_kind").await.unwrap());
    assert!(!manager.has_column("folders", "icon_value").await.unwrap());
    CurrentMigrator::up(db, Some(1))
        .await
        .expect("folder icon migration should reapply");
}

#[tokio::test]
async fn folder_icon_upgrade_round_trips_sqlite() {
    let db = Database::connect("sqlite::memory:").await.unwrap();
    assert_folder_icon_upgrade_on_backend(&db).await;
}

#[tokio::test]
async fn folder_icon_upgrade_round_trips_postgres() {
    let db = Database::connect(common::postgres_empty_test_database_url().await)
        .await
        .unwrap();
    assert_folder_icon_upgrade_on_backend(&db).await;
}

#[tokio::test]
async fn folder_icon_upgrade_round_trips_mysql() {
    let db = Database::connect(common::mysql_empty_test_database_url().await)
        .await
        .unwrap();
    assert_folder_icon_upgrade_on_backend(&db).await;
}

#[expect(
    clippy::disallowed_methods,
    reason = "legacy migration rollback (`sea_orm_migration::MigratorTrait::down`) predates the Forge database helper adoption; migrate in the owning flow"
)]
async fn assert_external_auth_callback_mode_upgrade_on_backend(db: &DatabaseConnection) {
    CurrentMigrator::up(
        db,
        Some(steps_before_migration(
            EXTERNAL_AUTH_CALLBACK_MODE_MIGRATION,
        )),
    )
    .await
    .expect("schema before external-auth callback mode should apply");

    let backend = db.get_database_backend();
    let legacy_insert = if backend == DbBackend::MySql {
        "INSERT INTO external_auth_providers \
         (id, `key`, display_name, provider_kind, protocol, options, client_id, scopes, enabled, \
          auto_provision_enabled, auto_link_verified_email_enabled, require_email_verified, \
          created_at, updated_at) \
         VALUES (60701, 'legacy-provider', 'Legacy provider', 'oidc', 'oidc', '{}', 'client', \
                 'openid email profile', TRUE, FALSE, FALSE, TRUE, \
                 '2026-09-13 00:00:00', '2026-09-13 00:00:00')"
    } else {
        "INSERT INTO external_auth_providers \
         (id, key, display_name, provider_kind, protocol, options, client_id, scopes, enabled, \
          auto_provision_enabled, auto_link_verified_email_enabled, require_email_verified, \
          created_at, updated_at) \
         VALUES (60701, 'legacy-provider', 'Legacy provider', 'oidc', 'oidc', '{}', 'client', \
                 'openid email profile', TRUE, FALSE, FALSE, TRUE, \
                 '2026-09-13 00:00:00', '2026-09-13 00:00:00')"
    };
    db.execute_raw(Statement::from_string(backend, legacy_insert))
        .await
        .expect("legacy external-auth provider should insert");

    CurrentMigrator::up(db, Some(1))
        .await
        .expect("external-auth callback mode migration should apply");
    let migrated_mode = db
        .query_one_raw(Statement::from_string(
            backend,
            "SELECT callback_mode FROM external_auth_providers WHERE id = 60701",
        ))
        .await
        .expect("migrated callback mode should query")
        .expect("migrated provider should remain")
        .try_get_by_index::<String>(0)
        .expect("migrated callback mode should decode");
    assert_eq!(migrated_mode, "legacy");

    let default_insert = if backend == DbBackend::MySql {
        "INSERT INTO external_auth_providers \
         (id, `key`, display_name, provider_kind, protocol, options, client_id, scopes, enabled, \
          auto_provision_enabled, auto_link_verified_email_enabled, require_email_verified, \
          created_at, updated_at) \
         VALUES (60702, 'database-default-provider', 'Database default provider', 'oidc', 'oidc', \
                 '{}', 'client', 'openid email profile', TRUE, FALSE, FALSE, TRUE, \
                 '2026-09-13 00:00:00', '2026-09-13 00:00:00')"
    } else {
        "INSERT INTO external_auth_providers \
         (id, key, display_name, provider_kind, protocol, options, client_id, scopes, enabled, \
          auto_provision_enabled, auto_link_verified_email_enabled, require_email_verified, \
          created_at, updated_at) \
         VALUES (60702, 'database-default-provider', 'Database default provider', 'oidc', 'oidc', \
                 '{}', 'client', 'openid email profile', TRUE, FALSE, FALSE, TRUE, \
                 '2026-09-13 00:00:00', '2026-09-13 00:00:00')"
    };
    db.execute_raw(Statement::from_string(backend, default_insert))
        .await
        .expect("post-migration provider should use the database default");
    let default_mode = db
        .query_one_raw(Statement::from_string(
            backend,
            "SELECT callback_mode FROM external_auth_providers WHERE id = 60702",
        ))
        .await
        .expect("default callback mode should query")
        .expect("post-migration provider should exist")
        .try_get_by_index::<String>(0)
        .expect("default callback mode should decode");
    assert_eq!(default_mode, "legacy");

    CurrentMigrator::down(db, Some(1))
        .await
        .expect("external-auth callback mode migration should roll back");
    CurrentMigrator::up(db, Some(1))
        .await
        .expect("external-auth callback mode migration should reapply");
    let remigrated_mode = db
        .query_one_raw(Statement::from_string(
            backend,
            "SELECT callback_mode FROM external_auth_providers WHERE id = 60701",
        ))
        .await
        .expect("reapplied callback mode should query")
        .expect("provider should survive callback mode round trip")
        .try_get_by_index::<String>(0)
        .expect("reapplied callback mode should decode");
    assert_eq!(remigrated_mode, "legacy");
}

#[tokio::test]
async fn external_auth_callback_mode_upgrades_sqlite() {
    let db = Database::connect("sqlite::memory:").await.unwrap();
    assert_external_auth_callback_mode_upgrade_on_backend(&db).await;
}

#[tokio::test]
async fn external_auth_callback_mode_upgrades_postgres() {
    let database_url = common::postgres_empty_test_database_url().await;
    let db = Database::connect(database_url).await.unwrap();
    assert_external_auth_callback_mode_upgrade_on_backend(&db).await;
}

#[tokio::test]
async fn external_auth_callback_mode_upgrades_mysql() {
    let database_url = common::mysql_empty_test_database_url().await;
    let db = Database::connect(database_url).await.unwrap();
    assert_external_auth_callback_mode_upgrade_on_backend(&db).await;
}

/// Verify storage placement migration preserves legacy rule semantics.
#[tokio::test]
#[expect(
    clippy::disallowed_methods,
    reason = "legacy unprepared SQL (`sea_orm::ConnectionTrait::execute_unprepared`) predates the Forge database helper adoption; migrate in the owning flow"
)]
async fn storage_placement_migration_preserves_legacy_rule_semantics() {
    let db = Database::connect("sqlite::memory:")
        .await
        .expect("sqlite memory database should connect");
    CurrentMigrator::up(
        &db,
        Some(steps_before_migration(STORAGE_PLACEMENT_PROFILES_MIGRATION)),
    )
    .await
    .expect("schema before storage placement migration should apply");
    insert_current_storage_policy(&db, "legacy-placement-policy")
        .await
        .expect("legacy placement policy should insert");
    let policy_id: i64 = db
        .query_one_raw(Statement::from_string(
            DbBackend::Sqlite,
            "SELECT id FROM storage_policies WHERE name = 'legacy-placement-policy'",
        ))
        .await
        .expect("legacy placement policy should query")
        .expect("legacy placement policy should exist")
        .try_get_by_index(0)
        .expect("legacy placement policy id should decode");
    db.execute_unprepared(&format!(
        "INSERT INTO storage_policy_groups \
         (id, name, description, is_enabled, is_default, created_at, updated_at) \
         VALUES (4441, 'Legacy placement group', '', 1, 0, CURRENT_TIMESTAMP, CURRENT_TIMESTAMP); \
         INSERT INTO storage_policy_group_items \
         (id, group_id, policy_id, priority, min_file_size, max_file_size, created_at) \
         VALUES (4442, 4441, {policy_id}, 7, 1024, 8192, CURRENT_TIMESTAMP)"
    ))
    .await
    .expect("legacy placement topology should insert");

    CurrentMigrator::up(&db, Some(1))
        .await
        .expect("storage placement migration should apply");

    let admission: serde_json::Value = serde_json::from_str(
        &db.query_one_raw(Statement::from_string(
            DbBackend::Sqlite,
            "SELECT admission_config FROM storage_policy_groups WHERE id = 4441",
        ))
        .await
        .expect("placement admission should query")
        .expect("placement group should exist")
        .try_get_by_index::<String>(0)
        .expect("placement admission should decode"),
    )
    .expect("placement admission should be valid JSON");
    assert_eq!(
        admission["values"]["allowed_categories"],
        serde_json::json!([])
    );
    assert!(admission["values"].get("denied_categories").is_none());

    let rule = db
        .query_one_raw(Statement::from_string(
            DbBackend::Sqlite,
            "SELECT id, group_id, priority, matcher, selection_mode, unavailable_behavior \
             FROM storage_policy_group_rules WHERE id = 4442",
        ))
        .await
        .expect("materialized placement rule should query")
        .expect("materialized placement rule should exist");
    assert_eq!(rule.try_get_by_index::<i64>(0).unwrap(), 4442);
    assert_eq!(rule.try_get_by_index::<i64>(1).unwrap(), 4441);
    assert_eq!(rule.try_get_by_index::<i32>(2).unwrap(), 7);
    let matcher: serde_json::Value =
        serde_json::from_str(&rule.try_get_by_index::<String>(3).unwrap())
            .expect("materialized matcher should be valid JSON");
    assert_eq!(matcher["values"]["min_file_size"], 1024);
    assert_eq!(matcher["values"]["max_file_size"], 8192);
    assert_eq!(
        rule.try_get_by_index::<String>(4).unwrap(),
        "first_available"
    );
    assert_eq!(rule.try_get_by_index::<String>(5).unwrap(), "next_rule");

    let target = db
        .query_one_raw(Statement::from_string(
            DbBackend::Sqlite,
            "SELECT rule_id, policy_id, weight, accepting_new_writes, stable_order \
             FROM storage_policy_group_rule_targets WHERE id = 4442",
        ))
        .await
        .expect("materialized placement target should query")
        .expect("materialized placement target should exist");
    assert_eq!(target.try_get_by_index::<i64>(0).unwrap(), 4442);
    assert_eq!(target.try_get_by_index::<i64>(1).unwrap(), policy_id);
    assert_eq!(target.try_get_by_index::<i32>(2).unwrap(), 100);
    assert!(target.try_get_by_index::<bool>(3).unwrap());
    assert_eq!(target.try_get_by_index::<i32>(4).unwrap(), 1);

    let legacy_count: i64 = db
        .query_one_raw(Statement::from_string(
            DbBackend::Sqlite,
            "SELECT COUNT(*) FROM storage_policy_group_items WHERE id = 4442",
        ))
        .await
        .expect("legacy compatibility row should query")
        .expect("legacy compatibility count should exist")
        .try_get_by_index(0)
        .expect("legacy compatibility count should decode");
    assert_eq!(legacy_count, 1);
    // Cleanup preserves imported rules/targets and replaces only the obsolete generated description.
    db.execute_unprepared("UPDATE storage_policy_group_rules SET description = 'Materialized from storage_policy_group_items; TODO remove in 0.6.0' WHERE id = 4442").await.unwrap();
    CurrentMigrator::up(&db, None).await.unwrap();
    let manager = aster_drive_migration::SchemaManager::new(&db);
    assert!(
        !manager
            .has_table("storage_policy_group_items")
            .await
            .unwrap()
    );
    let rule = db
        .query_one_raw(Statement::from_string(
            DbBackend::Sqlite,
            "SELECT description FROM storage_policy_group_rules WHERE id = 4442",
        ))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        rule.try_get_by_index::<String>(0).unwrap(),
        "Imported placement rule."
    );
    let target = db
        .query_one_raw(Statement::from_string(
            DbBackend::Sqlite,
            "SELECT policy_id, weight FROM storage_policy_group_rule_targets WHERE id = 4442",
        ))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(target.try_get_by_index::<i64>(0).unwrap(), policy_id);
    assert_eq!(target.try_get_by_index::<i32>(1).unwrap(), 100);
}

#[tokio::test]
#[expect(
    clippy::disallowed_methods,
    reason = "legacy unprepared SQL (`sea_orm::ConnectionTrait::execute_unprepared`) predates the Forge database helper adoption; migrate in the owning flow"
)]
async fn virtual_empty_blob_migration_backfills_stored_rows_and_enforces_backing_contract() {
    let db = Database::connect("sqlite::memory:")
        .await
        .expect("sqlite memory database should connect");
    CurrentMigrator::up(
        &db,
        Some(steps_before_migration(VIRTUAL_EMPTY_FILE_BLOBS_MIGRATION)),
    )
    .await
    .expect("schema before virtual-empty migration should apply");
    insert_current_storage_policy(&db, "virtual-empty-migration-policy")
        .await
        .expect("storage policy fixture should insert");
    let policy_id: i64 = db
        .query_one_raw(Statement::from_string(
            DbBackend::Sqlite,
            "SELECT id FROM storage_policies WHERE name = 'virtual-empty-migration-policy'",
        ))
        .await
        .expect("policy id should query")
        .expect("policy should exist")
        .try_get_by_index(0)
        .expect("policy id should decode");
    db.execute_unprepared(&format!(
        "INSERT INTO file_blobs \
         (id, hash, size, policy_id, storage_path, ref_count, created_at, updated_at) \
         VALUES (401, 'legacy-stored-hash', 3, {policy_id}, 'objects/legacy.bin', 3, \
                 '2026-08-15T00:00:00Z', '2026-08-15T00:00:00Z'); \
         INSERT INTO files \
         (id, name, folder_id, team_id, blob_id, size, owner_user_id, created_by_user_id, \
          created_by_username, mime_type, extension, compound_extension, file_category, \
          created_at, updated_at, deleted_at) \
         VALUES (501, 'legacy.bin', NULL, NULL, 401, 3, NULL, NULL, '', \
                 'application/octet-stream', 'bin', NULL, 'other', \
                 '2026-08-15T00:00:00Z', '2026-08-15T00:00:00Z', NULL); \
         INSERT INTO file_revision_histories \
         (id, public_id, file_id, current_revision_id, next_sequence, created_at) \
         VALUES (601, 'virtual-empty-history', 501, NULL, 2, '2026-08-15T00:00:00Z'); \
         INSERT INTO file_revisions \
         (id, public_id, history_id, sequence, predecessor_revision_id, blob_id, logical_size, \
          mime_type, etag, reason, created_at) \
         VALUES (701, 'virtual-empty-revision', 601, 1, NULL, 401, 3, \
                 'application/octet-stream', 'virtual-empty-etag', 'create', \
                 '2026-08-15T00:00:00Z'); \
         UPDATE file_revision_histories SET current_revision_id = 701 WHERE id = 601; \
         INSERT INTO blob_media_metadata \
         (blob_id, blob_hash, kind, status, metadata_json, error_message, parser, \
          parser_version, created_at, updated_at) \
         VALUES (401, 'legacy-stored-hash', 'audio', 'ready', '{{}}', NULL, 'fixture', \
                 '1', '2026-08-15T00:00:00Z', '2026-08-15T00:00:00Z')"
    ))
    .await
    .expect("referenced legacy stored blob should insert");

    Migrator::up(&db, None)
        .await
        .expect("production virtual-empty migration should apply");
    assert_eq!(
        sqlite_index_columns(&db, "idx_file_create_idempotencies_expiry").await,
        ["expires_at", "id"],
        "expiry cleanup index must support stable bounded batches"
    );
    let stored = db
        .query_one_raw(Statement::from_string(
            DbBackend::Sqlite,
            "SELECT backing, storage_path FROM file_blobs WHERE hash = 'legacy-stored-hash'",
        ))
        .await
        .expect("migrated blob should query")
        .expect("migrated blob should exist");
    assert_eq!(stored.try_get_by_index::<String>(0).unwrap(), "stored");
    assert_eq!(
        stored.try_get_by_index::<String>(1).unwrap(),
        "objects/legacy.bin"
    );
    for (table, foreign_key_column) in [
        ("files", "blob_id"),
        ("file_revisions", "blob_id"),
        ("blob_media_metadata", "blob_id"),
    ] {
        let count = db
            .query_one_raw(Statement::from_string(
                DbBackend::Sqlite,
                format!("SELECT COUNT(*) FROM {table} WHERE {foreign_key_column} = 401"),
            ))
            .await
            .expect("referencing row count should query")
            .expect("referencing row count should exist")
            .try_get_by_index::<i64>(0)
            .expect("referencing row count should decode");
        assert_eq!(count, 1, "{table} reference should survive blob rebuild");
    }
    assert!(
        db.query_all_raw(Statement::from_string(
            DbBackend::Sqlite,
            "PRAGMA foreign_key_check",
        ))
        .await
        .expect("foreign key check should run")
        .is_empty(),
        "blob rebuild must not leave dangling references"
    );

    let empty_hash = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
    db.execute_unprepared(&format!(
        "INSERT INTO file_blobs \
         (hash, size, policy_id, storage_path, backing, ref_count, created_at, updated_at) \
         VALUES ('{empty_hash}', 0, {policy_id}, 'objects/stored-empty', 'stored', 1, \
                 '2026-08-15T00:00:00Z', '2026-08-15T00:00:00Z'); \
         INSERT INTO file_blobs \
         (hash, size, policy_id, storage_path, backing, ref_count, created_at, updated_at) \
         VALUES ('{empty_hash}', 0, {policy_id}, NULL, 'virtual_empty', 1, \
                 '2026-08-15T00:00:00Z', '2026-08-15T00:00:00Z')"
    ))
    .await
    .expect("stored and virtual empty blobs should occupy distinct unique namespaces");

    let invalid = db
        .execute_unprepared(&format!(
            "INSERT INTO file_blobs \
             (hash, size, policy_id, storage_path, backing, ref_count, created_at, updated_at) \
             VALUES ('invalid-virtual', 1, {policy_id}, NULL, 'virtual_empty', 1, \
                     '2026-08-15T00:00:00Z', '2026-08-15T00:00:00Z')"
        ))
        .await;
    assert!(
        invalid.is_err(),
        "backing CHECK should reject invalid virtual blobs"
    );

    db.execute_unprepared(
        "INSERT INTO file_create_idempotencies \
         (actor_user_id, workspace_kind, workspace_id, key_hash, request_fingerprint, \
          result_file_id, created_at, expires_at) \
         VALUES (1, 'personal', 1, 'key-hash', 'fingerprint', NULL, \
                 '2026-08-15T00:00:00Z', '2026-08-16T00:00:00Z')",
    )
    .await
    .expect("idempotency claim should allow a transaction-local null result");
    let duplicate = db
        .execute_unprepared(
            "INSERT INTO file_create_idempotencies \
             (actor_user_id, workspace_kind, workspace_id, key_hash, request_fingerprint, \
              result_file_id, created_at, expires_at) \
             VALUES (1, 'personal', 1, 'key-hash', 'fingerprint', NULL, \
                     '2026-08-15T00:00:00Z', '2026-08-16T00:00:00Z')",
        )
        .await;
    assert!(
        duplicate.is_err(),
        "scope/key uniqueness should serialize claims"
    );
}

#[tokio::test]
#[expect(
    clippy::disallowed_methods,
    reason = "legacy unprepared SQL (`sea_orm::ConnectionTrait::execute_unprepared`) and migration rollback (`sea_orm_migration::MigratorTrait::down`) predates the Forge database/Clock/KeyOrdered adoption; migrate in the owning flow"
)]
async fn canonical_revision_ledger_backfills_history_head_and_user_properties() {
    let db = Database::connect("sqlite::memory:")
        .await
        .expect("sqlite memory database should connect");
    CurrentMigrator::up(
        &db,
        Some(steps_before_migration(
            CANONICAL_FILE_REVISION_LEDGER_MIGRATION,
        )),
    )
    .await
    .expect("mutable file-version schema should apply");

    let created = "2026-08-01T00:00:00Z";
    let updated = "2026-08-03T00:00:00Z";
    db.execute_unprepared(&format!(
        "INSERT INTO users (id, username, email, password_hash, role, status, storage_quota, storage_used, created_at, updated_at) \
         VALUES (101, 'revision-owner', 'revision-owner@example.test', 'hash', 'user', 'active', 1000, 60, '{created}', '{updated}'); \
         INSERT INTO storage_policies (id, name, driver_type, created_at, updated_at) \
         VALUES (1, 'revision-test', 'local', '{created}', '{updated}'); \
         INSERT INTO file_blobs (id, hash, storage_path, size, ref_count, policy_id, created_at, updated_at) VALUES \
           (201, 'revision-old-1', 'revision-old-1', 10, 1, 1, '{created}', '{created}'), \
           (202, 'revision-old-2', 'revision-old-2', 20, 1, 1, '{created}', '{created}'), \
           (203, 'revision-current', 'revision-current', 30, 1, 1, '{created}', '{updated}'); \
         INSERT INTO files (id, name, folder_id, team_id, blob_id, size, owner_user_id, created_by_user_id, created_by_username, mime_type, extension, compound_extension, file_category, created_at, updated_at, deleted_at) \
         VALUES (301, 'ledger.txt', NULL, NULL, 203, 30, 101, 101, 'revision-owner', 'text/plain', 'txt', NULL, 'document', '{created}', '{updated}', NULL); \
         INSERT INTO file_versions (id, file_id, blob_id, version, size, created_at) VALUES \
           (401, 301, 201, 1, 10, '{created}'), \
           (402, 301, 202, 2, 20, '2026-08-02T00:00:00Z'); \
         INSERT INTO entity_properties (entity_type, entity_id, namespace, name, value) VALUES \
           ('file', 301, 'urn:example:user', 'color', '<color>blue</color>'), \
           ('file', 301, 'System.preview', 'cache', 'case-sensitive-user'), \
           ('file', 301, 'systemx.preview', 'cache', 'prefix-boundary-user'), \
           ('file', 301, 'DAVx:', 'displayname', 'dav-boundary-user'), \
           ('file', 301, 'DAV:', 'getetag', 'protected'), \
           ('file', 301, 'system.preview', 'cache', 'internal')"
    ))
    .await
    .expect("legacy revision fixture should insert");

    CurrentMigrator::up(&db, Some(1))
        .await
        .expect("canonical revision ledger migration should apply");

    assert!(!sqlite_table_exists(&db, "file_versions").await);
    let history = db
        .query_one_raw(Statement::from_string(
            DbBackend::Sqlite,
            "SELECT id, public_id, file_id, current_revision_id, next_sequence FROM file_revision_histories WHERE file_id = 301",
        ))
        .await
        .expect("revision history should query")
        .expect("revision history should exist");
    assert_eq!(history.try_get_by_index::<i64>(0).unwrap(), 301);
    assert!(uuid::Uuid::parse_str(&history.try_get_by_index::<String>(1).unwrap()).is_ok());
    assert_eq!(history.try_get_by_index::<i64>(2).unwrap(), 301);
    assert_eq!(history.try_get_by_index::<i64>(3).unwrap(), 403);
    assert_eq!(history.try_get_by_index::<i64>(4).unwrap(), 4);

    let revisions = db
        .query_all_raw(Statement::from_string(
            DbBackend::Sqlite,
            "SELECT id, public_id, sequence, predecessor_revision_id, blob_id, logical_size, mime_type, creator_user_id, reason, etag \
             FROM file_revisions WHERE history_id = 301 ORDER BY sequence",
        ))
        .await
        .expect("backfilled revisions should query");
    assert_eq!(revisions.len(), 3);
    assert_eq!(revisions[0].try_get_by_index::<i64>(0).unwrap(), 401);
    for revision in &revisions {
        assert!(uuid::Uuid::parse_str(&revision.try_get_by_index::<String>(1).unwrap()).is_ok());
        assert_eq!(revision.try_get_by_index::<String>(9).unwrap().len(), 32);
    }
    assert_eq!(revisions[0].try_get_by_index::<i64>(2).unwrap(), 1);
    assert!(
        revisions[0]
            .try_get_by_index::<Option<i64>>(3)
            .unwrap()
            .is_none()
    );
    assert_eq!(revisions[1].try_get_by_index::<i64>(3).unwrap(), 401);
    assert_eq!(revisions[2].try_get_by_index::<i64>(3).unwrap(), 402);
    assert_eq!(revisions[2].try_get_by_index::<i64>(4).unwrap(), 203);
    assert_eq!(revisions[2].try_get_by_index::<i64>(5).unwrap(), 30);
    assert_eq!(
        revisions[2].try_get_by_index::<String>(6).unwrap(),
        "text/plain"
    );
    assert_eq!(revisions[2].try_get_by_index::<i64>(7).unwrap(), 101);
    assert_eq!(
        revisions[2].try_get_by_index::<String>(8).unwrap(),
        "migration_current"
    );
    assert!(
        revisions[0]
            .try_get_by_index::<Option<String>>(6)
            .unwrap()
            .is_none(),
        "unknown historical MIME must remain unknown"
    );

    let properties = db
        .query_all_raw(Statement::from_string(
            DbBackend::Sqlite,
            "SELECT namespace, name, xml_value FROM file_revision_properties ORDER BY namespace, name",
        ))
        .await
        .expect("revision properties should query");
    let mut properties: Vec<(String, String, Option<String>)> = properties
        .iter()
        .map(|property| {
            (
                property.try_get_by_index(0).unwrap(),
                property.try_get_by_index(1).unwrap(),
                property.try_get_by_index(2).unwrap(),
            )
        })
        .collect();
    properties.sort();
    assert_eq!(
        properties,
        vec![
            (
                "DAVx:".to_string(),
                "displayname".to_string(),
                Some("dav-boundary-user".to_string()),
            ),
            (
                "System.preview".to_string(),
                "cache".to_string(),
                Some("case-sensitive-user".to_string()),
            ),
            (
                "systemx.preview".to_string(),
                "cache".to_string(),
                Some("prefix-boundary-user".to_string()),
            ),
            (
                "urn:example:user".to_string(),
                "color".to_string(),
                Some("<color>blue</color>".to_string()),
            ),
        ]
    );

    let foreign_key_violations = db
        .query_all_raw(Statement::from_string(
            DbBackend::Sqlite,
            "PRAGMA foreign_key_check",
        ))
        .await
        .expect("foreign key check should run");
    assert!(foreign_key_violations.is_empty());

    db.execute_unprepared(&format!(
        "INSERT INTO file_blobs (id, hash, storage_path, size, ref_count, policy_id, created_at, updated_at) \
         VALUES (204, 'revision-post-migration', 'revision-post-migration', 40, 1, 1, '{created}', '{updated}'); \
         INSERT INTO files (id, name, folder_id, team_id, blob_id, size, owner_user_id, created_by_user_id, created_by_username, mime_type, extension, compound_extension, file_category, created_at, updated_at, deleted_at) \
         VALUES (302, 'post-migration.txt', NULL, NULL, 204, 40, 101, 101, 'revision-owner', 'text/plain', 'txt', NULL, 'document', '{created}', '{updated}', NULL)"
    ))
    .await
    .expect("post-migration file fixture should insert");
    let post_migration_file = aster_drive_model::entities::file::Model::find_by_statement(Statement::from_string(DbBackend::Sqlite,"SELECT *, NULL AS modified_by_user_id, NULL AS modified_by_username, NULL AS modified_at FROM files WHERE id = 302")).one(&db)
        .await
        .expect("post-migration file should load").expect("post-migration file should exist");
    let post_migration_revision = aster_drive::db::repository::revision_repo::create_initial(
        &db,
        &post_migration_file,
        aster_drive::db::repository::revision_repo::RevisionReason::Create,
    )
    .await
    .expect("automatic history and revision ids must continue after backfill");
    let post_migration_history =
        aster_drive::db::repository::revision_repo::find_history_by_file_id(&db, 302)
            .await
            .expect("post-migration history should load");
    assert!(post_migration_history.id > 301);
    assert!(post_migration_revision.id > 403);

    CurrentMigrator::down(&db, Some(1))
        .await
        .expect("canonical ledger should downgrade");
    let legacy_versions = db
        .query_all_raw(Statement::from_string(
            DbBackend::Sqlite,
            "SELECT id, version, blob_id FROM file_versions WHERE file_id = 301 ORDER BY version",
        ))
        .await
        .expect("downgraded versions should query");
    assert_eq!(legacy_versions.len(), 2);
    assert_eq!(legacy_versions[0].try_get_by_index::<i64>(0).unwrap(), 401);
    assert_eq!(legacy_versions[1].try_get_by_index::<i64>(0).unwrap(), 402);

    CurrentMigrator::up(&db, Some(1))
        .await
        .expect("canonical ledger should reapply");
    assert!(sqlite_table_exists(&db, "file_revision_histories").await);
    assert!(!sqlite_table_exists(&db, "file_versions").await);
}

#[expect(
    clippy::disallowed_methods,
    reason = "legacy migration rollback (`sea_orm_migration::MigratorTrait::down`) predates the Forge database helper adoption; migrate in the owning flow"
)]
async fn assert_canonical_revision_ledger_upgrade_on_backend(db: &DatabaseConnection) {
    CurrentMigrator::up(
        db,
        Some(steps_before_migration(
            CANONICAL_FILE_REVISION_LEDGER_MIGRATION,
        )),
    )
    .await
    .expect("legacy file-version schema should apply");

    let backend = db.get_database_backend();
    for sql in [
        "INSERT INTO storage_policies (id, name, driver_type, allowed_types, storage_config, created_at, updated_at) VALUES (9101, 'revision-upgrade', 'local', '{}', '{}', '2026-08-01 00:00:00', '2026-08-01 00:00:00')",
        "INSERT INTO file_blobs (id, hash, storage_path, size, ref_count, policy_id, created_at, updated_at) VALUES (9201, 'revision-upgrade-old', 'revision-upgrade-old', 10, 1, 9101, '2026-08-01 00:00:00', '2026-08-01 00:00:00')",
        "INSERT INTO file_blobs (id, hash, storage_path, size, ref_count, policy_id, created_at, updated_at) VALUES (9202, 'revision-upgrade-current', 'revision-upgrade-current', 20, 1, 9101, '2026-08-01 00:00:00', '2026-08-02 00:00:00')",
        "INSERT INTO files (id, name, folder_id, team_id, blob_id, size, owner_user_id, created_by_user_id, created_by_username, mime_type, extension, compound_extension, file_category, created_at, updated_at, deleted_at) VALUES (9301, 'upgrade.txt', NULL, NULL, 9202, 20, NULL, NULL, 'migration', 'text/plain', 'txt', NULL, 'document', '2026-08-01 00:00:00', '2026-08-02 00:00:00', NULL)",
        "INSERT INTO file_versions (id, file_id, blob_id, version, size, created_at) VALUES (9401, 9301, 9201, 7, 10, '2026-08-01 00:00:00')",
        "INSERT INTO entity_properties (entity_type, entity_id, namespace, name, value) VALUES ('file', 9301, 'urn:test', 'color', 'blue')",
        "INSERT INTO entity_properties (entity_type, entity_id, namespace, name, value) VALUES ('file', 9301, 'System.preview', 'user-case', 'case-sensitive-user')",
        "INSERT INTO entity_properties (entity_type, entity_id, namespace, name, value) VALUES ('file', 9301, 'systemx.preview', 'boundary', 'prefix-boundary-user')",
        "INSERT INTO entity_properties (entity_type, entity_id, namespace, name, value) VALUES ('file', 9301, 'DAVx:', 'boundary', 'dav-boundary-user')",
        "INSERT INTO entity_properties (entity_type, entity_id, namespace, name, value) VALUES ('file', 9301, 'DAV:', 'getetag', 'protected')",
        "INSERT INTO entity_properties (entity_type, entity_id, namespace, name, value) VALUES ('file', 9301, 'system.preview', 'cache', 'internal')",
    ] {
        db.execute_raw(Statement::from_string(backend, sql))
            .await
            .expect("legacy revision fixture statement should execute");
    }

    CurrentMigrator::up(db, Some(1))
        .await
        .expect("canonical revision ledger migration should apply");
    if backend == DbBackend::MySql {
        let columns = mysql_table_columns(db, "entity_properties").await;
        assert!(has_column(&columns, "namespace_case_key"));
        assert!(has_column(&columns, "name_case_key"));
        assert_eq!(
            mysql_index_columns(db, "entity_properties", "idx_entity_properties_unique").await,
            [
                "entity_type",
                "entity_id",
                "namespace_case_key",
                "name_case_key",
            ]
        );
    }
    let rows = db
        .query_all_raw(Statement::from_string(
            backend,
            "SELECT r.id, r.sequence, r.predecessor_revision_id, r.blob_id, r.reason, h.current_revision_id, h.next_sequence \
             FROM file_revisions r JOIN file_revision_histories h ON h.id = r.history_id \
             WHERE h.file_id = 9301 ORDER BY r.sequence",
        ))
        .await
        .expect("backfilled revision chain should query");
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].try_get_by_index::<i64>(0).unwrap(), 9401);
    assert_eq!(rows[0].try_get_by_index::<i64>(1).unwrap(), 1);
    assert_eq!(rows[1].try_get_by_index::<i64>(2).unwrap(), 9401);
    assert_eq!(rows[1].try_get_by_index::<i64>(3).unwrap(), 9202);
    assert_eq!(
        rows[1].try_get_by_index::<String>(4).unwrap(),
        "migration_current"
    );
    let current_revision_id = rows[1].try_get_by_index::<i64>(5).unwrap();
    assert_eq!(
        current_revision_id,
        rows[1].try_get_by_index::<i64>(0).unwrap()
    );
    assert_eq!(rows[1].try_get_by_index::<i64>(6).unwrap(), 3);
    let properties = db
        .query_all_raw(Statement::from_string(
            backend,
            "SELECT namespace, name, xml_value FROM file_revision_properties",
        ))
        .await
        .expect("backfilled revision properties should query");
    let mut properties: Vec<(String, String, Option<String>)> = properties
        .iter()
        .map(|property| {
            (
                property.try_get_by_index(0).unwrap(),
                property.try_get_by_index(1).unwrap(),
                property.try_get_by_index(2).unwrap(),
            )
        })
        .collect();
    properties.sort();
    assert_eq!(
        properties,
        vec![
            (
                "DAVx:".to_string(),
                "boundary".to_string(),
                Some("dav-boundary-user".to_string()),
            ),
            (
                "System.preview".to_string(),
                "user-case".to_string(),
                Some("case-sensitive-user".to_string()),
            ),
            (
                "systemx.preview".to_string(),
                "boundary".to_string(),
                Some("prefix-boundary-user".to_string()),
            ),
            (
                "urn:test".to_string(),
                "color".to_string(),
                Some("blue".to_string()),
            ),
        ]
    );

    for sql in [
        "INSERT INTO file_blobs (id, hash, storage_path, size, ref_count, policy_id, created_at, updated_at) VALUES (9203, 'revision-upgrade-new', 'revision-upgrade-new', 30, 1, 9101, '2026-08-03 00:00:00', '2026-08-03 00:00:00')",
        "INSERT INTO files (id, name, folder_id, team_id, blob_id, size, owner_user_id, created_by_user_id, created_by_username, mime_type, extension, compound_extension, file_category, created_at, updated_at, deleted_at) VALUES (9302, 'post-upgrade.txt', NULL, NULL, 9203, 30, NULL, NULL, 'migration', 'text/plain', 'txt', NULL, 'document', '2026-08-03 00:00:00', '2026-08-03 00:00:00', NULL)",
    ] {
        db.execute_raw(Statement::from_string(backend, sql))
            .await
            .expect("post-upgrade fixture statement should execute");
    }
    let file = aster_drive_model::entities::file::Model::find_by_statement(Statement::from_string(db.get_database_backend(),"SELECT *, NULL AS modified_by_user_id, NULL AS modified_by_username, NULL AS modified_at FROM files WHERE id = 9302")).one(db)
        .await
        .expect("post-upgrade file should load").expect("post-upgrade file should exist");
    let revision = aster_drive::db::repository::revision_repo::create_initial(
        db,
        &file,
        aster_drive::db::repository::revision_repo::RevisionReason::Create,
    )
    .await
    .expect("post-upgrade automatic revision ids should not collide with backfill");
    let history = aster_drive::db::repository::revision_repo::find_history_by_file_id(db, 9302)
        .await
        .expect("post-upgrade history should load");
    assert!(history.id > 9301);
    assert!(revision.id > current_revision_id);

    CurrentMigrator::down(db, Some(1))
        .await
        .expect("canonical revision ledger should downgrade");
    let legacy_count = db
        .query_one_raw(Statement::from_string(
            backend,
            "SELECT COUNT(*) FROM file_versions WHERE file_id = 9301",
        ))
        .await
        .unwrap()
        .unwrap()
        .try_get_by_index::<i64>(0)
        .unwrap();
    assert_eq!(legacy_count, 1);
    if backend == DbBackend::MySql {
        let columns = mysql_table_columns(db, "entity_properties").await;
        assert!(!has_column(&columns, "namespace_case_key"));
        assert!(!has_column(&columns, "name_case_key"));
        assert_eq!(
            mysql_index_columns(db, "entity_properties", "idx_entity_properties_unique").await,
            ["entity_type", "entity_id", "namespace", "name"]
        );
    }
    CurrentMigrator::up(db, Some(1))
        .await
        .expect("canonical revision ledger should reapply");
    if backend == DbBackend::MySql {
        let columns = mysql_table_columns(db, "entity_properties").await;
        assert!(has_column(&columns, "namespace_case_key"));
        assert!(has_column(&columns, "name_case_key"));
        assert_eq!(
            mysql_index_columns(db, "entity_properties", "idx_entity_properties_unique").await,
            [
                "entity_type",
                "entity_id",
                "namespace_case_key",
                "name_case_key",
            ]
        );
    }
}

#[tokio::test]
async fn canonical_revision_ledger_upgrades_postgres() {
    let database_url = common::postgres_empty_test_database_url().await;
    let db = Database::connect(database_url).await.unwrap();
    assert_canonical_revision_ledger_upgrade_on_backend(&db).await;
}

#[tokio::test]
async fn canonical_revision_ledger_upgrades_mysql() {
    let database_url = common::mysql_empty_test_database_url().await;
    let db = Database::connect(database_url).await.unwrap();
    assert_canonical_revision_ledger_upgrade_on_backend(&db).await;
}

#[tokio::test]
#[expect(
    clippy::disallowed_methods,
    reason = "legacy unprepared SQL (`sea_orm::ConnectionTrait::execute_unprepared`) and migration rollback (`sea_orm_migration::MigratorTrait::down`) predates the Forge database/Clock/KeyOrdered adoption; migrate in the owning flow"
)]
async fn canonical_revision_ledger_mysql_downgrade_rejects_case_collisions_before_schema_changes() {
    let database_url = common::mysql_empty_test_database_url().await;
    let db = Database::connect(database_url).await.unwrap();
    CurrentMigrator::up(
        &db,
        Some(steps_before_migration(CANONICAL_FILE_REVISION_LEDGER_MIGRATION) + 1),
    )
    .await
    .expect("current MySQL schema should apply");
    db.execute_unprepared(
        "INSERT INTO entity_properties \
         (entity_type, entity_id, namespace, name, value) VALUES \
         ('file', 99101, 'urn:Case', 'name', 'upper'), \
         ('file', 99101, 'urn:case', 'name', 'lower')",
    )
    .await
    .expect("upgraded case-sensitive property key should accept both rows");

    let error = CurrentMigrator::down(&db, Some(1))
        .await
        .expect_err("legacy case-insensitive key must reject an ambiguous downgrade");
    assert!(
        error.to_string().to_ascii_lowercase().contains("duplicate"),
        "unexpected downgrade error: {error}"
    );

    let columns = mysql_table_columns(&db, "entity_properties").await;
    assert!(has_column(&columns, "namespace_case_key"));
    assert!(has_column(&columns, "name_case_key"));
    assert_eq!(
        mysql_index_columns(&db, "entity_properties", "idx_entity_properties_unique").await,
        [
            "entity_type",
            "entity_id",
            "namespace_case_key",
            "name_case_key",
        ]
    );
    assert!(mysql_table_exists(&db, "file_revisions").await);
    assert!(!mysql_table_exists(&db, "file_versions").await);
}

#[tokio::test]
#[expect(
    clippy::disallowed_methods,
    reason = "legacy unprepared SQL (`sea_orm::ConnectionTrait::execute_unprepared`) and migration rollback (`sea_orm_migration::MigratorTrait::down`) predates the Forge database/Clock/KeyOrdered adoption; migrate in the owning flow"
)]
async fn resource_lock_migration_backfills_workspace_and_typed_root() {
    let db = Database::connect("sqlite::memory:")
        .await
        .expect("sqlite memory database should connect");
    CurrentMigrator::up(
        &db,
        Some(steps_before_migration(REFACTOR_RESOURCE_LOCKS_MIGRATION)),
    )
    .await
    .expect("legacy resource-lock schema should apply");

    let now = "2026-08-03T00:00:00Z";
    db.execute_unprepared(&format!(
        "INSERT INTO users (id, username, email, password_hash, role, status, storage_quota, storage_used, created_at, updated_at) \
         VALUES (101, 'lock-owner', 'lock-owner@example.test', 'hash', 'user', 'active', 0, 0, '{now}', '{now}'); \
         INSERT INTO storage_policies (id, name, driver_type, created_at, updated_at) \
         VALUES (1, 'lock-test', 'local', '{now}', '{now}'); \
         INSERT INTO file_blobs (id, hash, storage_path, size, ref_count, policy_id, created_at, updated_at) \
         VALUES (201, 'lock-blob', 'lock-blob', 0, 1, 1, '{now}', '{now}'); \
         INSERT INTO files (id, name, folder_id, team_id, blob_id, size, owner_user_id, created_by_user_id, created_by_username, mime_type, extension, compound_extension, file_category, created_at, updated_at, deleted_at, is_locked) \
         VALUES (301, 'locked.txt', NULL, NULL, 201, 0, 101, 101, 'lock-owner', 'text/plain', 'txt', NULL, 'document', '{now}', '{now}', NULL, 1); \
         INSERT INTO resource_locks (token, entity_type, entity_id, path, owner_id, owner_info, timeout_at, shared, deep, created_at) \
         VALUES ('legacy-token', 'file', 301, '/locked.txt', 101, '{{\"kind\":\"webdav\",\"xml\":\"<owner/>\"}}', NULL, 0, 0, '{now}'), \
                ('legacy-ownerless-token', 'file', 301, '/locked.txt', 101, NULL, NULL, 0, 0, '{now}')"
    ))
    .await
    .expect("legacy resource-lock fixture should insert");

    CurrentMigrator::up(&db, Some(1))
        .await
        .expect("resource-lock refactor migration should apply");

    let row = db
        .query_one_raw(Statement::from_string(
            DbBackend::Sqlite,
            "SELECT ns.workspace_type, ns.workspace_id, rl.root_kind, rl.root_file_id, rl.depth, rl.mode, rl.origin, rl.lockroot_path \
             FROM resource_locks rl JOIN resource_lock_namespaces ns ON ns.id = rl.namespace_id \
             WHERE rl.token = 'legacy-token'",
        ))
        .await
        .expect("migrated lock should query")
        .expect("migrated lock should exist");
    assert_eq!(row.try_get_by_index::<String>(0).unwrap(), "personal");
    assert_eq!(row.try_get_by_index::<i64>(1).unwrap(), 101);
    assert_eq!(row.try_get_by_index::<String>(2).unwrap(), "file");
    assert_eq!(row.try_get_by_index::<i64>(3).unwrap(), 301);
    assert_eq!(row.try_get_by_index::<String>(4).unwrap(), "resource");
    assert_eq!(row.try_get_by_index::<String>(5).unwrap(), "exclusive");
    assert_eq!(row.try_get_by_index::<String>(6).unwrap(), "webdav");
    assert_eq!(row.try_get_by_index::<String>(7).unwrap(), "/locked.txt");
    let ownerless_origin = db
        .query_one_raw(Statement::from_string(
            DbBackend::Sqlite,
            "SELECT origin FROM resource_locks WHERE token = 'legacy-ownerless-token'",
        ))
        .await
        .expect("ownerless migrated lock should query")
        .expect("ownerless migrated lock should exist")
        .try_get_by_index::<String>(0)
        .expect("ownerless migrated origin should decode");
    assert_eq!(
        ownerless_origin, "webdav",
        "ambiguous legacy ownerless locks must require token-based authorization"
    );
    assert!(!has_column(
        &sqlite_table_columns(&db, "files").await,
        "is_locked"
    ));
    assert!(!has_column(
        &sqlite_table_columns(&db, "folders").await,
        "is_locked"
    ));

    CurrentMigrator::down(&db, Some(1))
        .await
        .expect("representable typed resource lock should downgrade");
    let legacy_row = db
        .query_one_raw(Statement::from_string(
            DbBackend::Sqlite,
            "SELECT entity_type, entity_id, path, owner_id, shared, deep \
             FROM resource_locks WHERE token = 'legacy-token'",
        ))
        .await
        .expect("downgraded lock should query")
        .expect("downgraded lock should exist");
    assert_eq!(legacy_row.try_get_by_index::<String>(0).unwrap(), "file");
    assert_eq!(legacy_row.try_get_by_index::<i64>(1).unwrap(), 301);
    assert_eq!(
        legacy_row.try_get_by_index::<String>(2).unwrap(),
        "/locked.txt"
    );
    assert_eq!(legacy_row.try_get_by_index::<i64>(3).unwrap(), 101);
    assert!(!legacy_row.try_get_by_index::<bool>(4).unwrap());
    assert!(!legacy_row.try_get_by_index::<bool>(5).unwrap());
    let ownerless_legacy = db
        .query_one_raw(Statement::from_string(
            DbBackend::Sqlite,
            "SELECT owner_info FROM resource_locks WHERE token = 'legacy-ownerless-token'",
        ))
        .await
        .expect("downgraded ownerless lock should query")
        .expect("downgraded ownerless lock should exist");
    assert!(
        ownerless_legacy
            .try_get_by_index::<Option<String>>(0)
            .expect("downgraded ownerless payload should decode")
            .is_none()
    );
    let file_locked = db
        .query_one_raw(Statement::from_string(
            DbBackend::Sqlite,
            "SELECT is_locked FROM files WHERE id = 301",
        ))
        .await
        .unwrap()
        .unwrap()
        .try_get_by_index::<bool>(0)
        .unwrap();
    assert!(
        file_locked,
        "downgrade should restore the direct-lock projection"
    );

    CurrentMigrator::up(&db, Some(1))
        .await
        .expect("downgraded resource lock migration should reapply");
    let ownerless_row = db
        .query_one_raw(Statement::from_string(
            DbBackend::Sqlite,
            "SELECT origin, owner_info FROM resource_locks WHERE token = 'legacy-ownerless-token'",
        ))
        .await
        .expect("reapplied ownerless lock should query")
        .expect("reapplied ownerless lock should exist");
    let ownerless_origin = ownerless_row
        .try_get_by_index::<String>(0)
        .expect("reapplied ownerless origin should decode");
    let ownerless_info = ownerless_row
        .try_get_by_index::<Option<String>>(1)
        .expect("reapplied ownerless payload should decode");
    assert_eq!(
        ownerless_origin, "webdav",
        "fail-closed ownerless origin must survive migration round-trip"
    );
    assert!(
        ownerless_info.is_none(),
        "migration round-trip must preserve the absent owner payload"
    );
}

#[tokio::test]
#[expect(
    clippy::disallowed_methods,
    reason = "legacy unprepared SQL (`sea_orm::ConnectionTrait::execute_unprepared`) predates the Forge database helper adoption; migrate in the owning flow"
)]
async fn resource_lock_migration_rejects_unresolved_legacy_target() {
    let db = Database::connect("sqlite::memory:")
        .await
        .expect("sqlite memory database should connect");
    CurrentMigrator::up(
        &db,
        Some(steps_before_migration(REFACTOR_RESOURCE_LOCKS_MIGRATION)),
    )
    .await
    .expect("legacy resource-lock schema should apply");
    db.execute_unprepared(
        "INSERT INTO resource_locks (token, entity_type, entity_id, path, owner_id, owner_info, timeout_at, shared, deep, created_at) \
         VALUES ('orphan-token', 'file', 999999, '/orphan', NULL, NULL, NULL, 0, 0, datetime('now'))",
    )
    .await
    .expect("orphan legacy lock should insert");

    let error = CurrentMigrator::up(&db, Some(1))
        .await
        .expect_err("unresolved legacy lock must block migration");
    assert!(
        error
            .to_string()
            .contains("unresolved or invalid workspace/root identity")
    );
    let count = db
        .query_one_raw(Statement::from_string(
            DbBackend::Sqlite,
            "SELECT COUNT(*) FROM resource_locks WHERE token = 'orphan-token'",
        ))
        .await
        .unwrap()
        .unwrap()
        .try_get_by_index::<i64>(0)
        .unwrap();
    assert_eq!(count, 1, "failed migration must retain the legacy lock row");
}

/// Verify resource lock migration rejects unrepresentable downgrade.
#[tokio::test]
#[expect(
    clippy::disallowed_methods,
    reason = "legacy unprepared SQL (`sea_orm::ConnectionTrait::execute_unprepared`) and migration rollback (`sea_orm_migration::MigratorTrait::down`) predates the Forge database/Clock/KeyOrdered adoption; migrate in the owning flow"
)]
async fn resource_lock_migration_rejects_unrepresentable_downgrade() {
    let db = setup_historical_schema_before_compat_cleanup().await;
    db.execute_unprepared(
        "INSERT INTO users (id, username, email, password_hash, role, status, storage_quota, storage_used, created_at, updated_at) \
         VALUES (102, 'root-lock-owner', 'root-lock-owner@example.test', 'hash', 'user', 'active', 0, 0, datetime('now'), datetime('now')); \
         INSERT INTO resource_lock_namespaces (id, workspace_type, workspace_id, generation, created_at, updated_at) \
         VALUES (202, 'personal', 102, 1, datetime('now'), datetime('now')); \
         INSERT INTO resource_locks (token, namespace_id, root_kind, root_folder_id, root_file_id, depth, mode, origin, holder_user_id, owner_info, timeout_at, lockroot_path, created_at) \
         VALUES ('pathless-token', 202, 'workspace_root', NULL, NULL, 'infinity', 'exclusive', 'product', 102, NULL, NULL, NULL, datetime('now'))",
    )
    .await
    .expect("pathless typed lock fixture should insert");

    let rollback_steps = steps_to_roll_back_migration(REFACTOR_RESOURCE_LOCKS_MIGRATION);
    let error = CurrentMigrator::down(&db, Some(rollback_steps))
        .await
        .expect_err("pathless typed lock must block downgrade");
    assert!(
        error
            .to_string()
            .contains("cannot be represented by the legacy lock schema")
    );
    assert!(has_column(
        &sqlite_table_columns(&db, "resource_locks").await,
        "namespace_id"
    ));
    let count = db
        .query_one_raw(Statement::from_string(
            DbBackend::Sqlite,
            "SELECT COUNT(*) FROM resource_locks WHERE token = 'pathless-token'",
        ))
        .await
        .unwrap()
        .unwrap()
        .try_get_by_index::<i64>(0)
        .unwrap();
    assert_eq!(count, 1, "failed downgrade must retain the typed lock row");
}

/// Build the historical prefix used by rollback tests without crossing irreversible cleanup.
async fn setup_historical_schema_before_compat_cleanup() -> sea_orm::DatabaseConnection {
    let db = Database::connect("sqlite::memory:")
        .await
        .expect("sqlite memory database should connect");
    CurrentMigrator::up(
        &db,
        Some(steps_before_migration(EXPIRED_STORAGE_COMPAT_MIGRATION)),
    )
    .await
    .expect("historical migration prefix should apply");
    db
}

/// Verify external auth login flow browser binding migration is registered and reversible.
#[tokio::test]
#[expect(
    clippy::disallowed_methods,
    reason = "legacy migration rollback (`sea_orm_migration::MigratorTrait::down`) predates the Forge database helper adoption; migrate in the owning flow"
)]
async fn external_auth_login_flow_browser_binding_migration_is_registered_and_reversible() {
    assert!(
        CurrentMigrator::migrations()
            .iter()
            .any(|migration| migration.name() == BIND_EXTERNAL_AUTH_LOGIN_FLOWS_MIGRATION),
        "external auth browser binding migration should be registered"
    );

    let db = setup_historical_schema_before_compat_cleanup().await;
    let current_columns = sqlite_table_columns(&db, "external_auth_login_flows").await;
    assert!(has_column(&current_columns, "browser_binding_hash"));

    let rollback_steps = steps_to_roll_back_migration(BIND_EXTERNAL_AUTH_LOGIN_FLOWS_MIGRATION);
    CurrentMigrator::down(&db, Some(rollback_steps))
        .await
        .expect("external auth browser binding migration should roll back");
    let rolled_back_columns = sqlite_table_columns(&db, "external_auth_login_flows").await;
    assert!(!has_column(&rolled_back_columns, "browser_binding_hash"));

    CurrentMigrator::up(&db, Some(rollback_steps))
        .await
        .expect("external auth browser binding migration should reapply");
    let reapplied_columns = sqlite_table_columns(&db, "external_auth_login_flows").await;
    assert!(has_column(&reapplied_columns, "browser_binding_hash"));
}

/// Verify upload session kind column migrations are reversible.
#[tokio::test]
#[expect(
    clippy::disallowed_methods,
    reason = "legacy migration rollback (`sea_orm_migration::MigratorTrait::down`) predates the Forge database helper adoption; migrate in the owning flow"
)]
async fn upload_session_kind_column_migrations_are_reversible() {
    assert!(
        CurrentMigrator::migrations()
            .iter()
            .any(|migration| migration.name() == ADD_UPLOAD_SESSION_KIND_MIGRATION),
        "upload session kind migration should be registered"
    );

    let db = setup_historical_schema_before_compat_cleanup().await;
    let current_columns = sqlite_table_columns(&db, "upload_sessions").await;
    assert!(has_column(&current_columns, "session_kind"));
    assert!(sqlite_column_is_not_null(&db, "upload_sessions", "session_kind").await);

    let rollback_steps = steps_to_roll_back_migration(ADD_UPLOAD_SESSION_KIND_MIGRATION);
    CurrentMigrator::down(&db, Some(rollback_steps))
        .await
        .expect("upload session kind migration should roll back");
    let rolled_back_columns = sqlite_table_columns(&db, "upload_sessions").await;
    assert!(!has_column(&rolled_back_columns, "session_kind"));

    CurrentMigrator::up(&db, Some(rollback_steps))
        .await
        .expect("upload session kind migration should reapply");
    let reapplied_columns = sqlite_table_columns(&db, "upload_sessions").await;
    assert!(has_column(&reapplied_columns, "session_kind"));
    assert!(sqlite_column_is_not_null(&db, "upload_sessions", "session_kind").await);
}

/// Verify required upload session kind migration rolls back and reapplies.
#[tokio::test]
#[expect(
    clippy::disallowed_methods,
    reason = "legacy migration rollback (`sea_orm_migration::MigratorTrait::down`) predates the Forge database helper adoption; migrate in the owning flow"
)]
async fn required_upload_session_kind_migration_rolls_back_and_reapplies() {
    assert!(
        CurrentMigrator::migrations()
            .iter()
            .any(|migration| migration.name() == REQUIRE_UPLOAD_SESSION_KIND_MIGRATION),
        "required upload session kind migration should be registered"
    );

    let db = setup_historical_schema_before_compat_cleanup().await;
    assert!(sqlite_column_is_not_null(&db, "upload_sessions", "session_kind").await);

    let rollback_steps = steps_to_roll_back_migration(REQUIRE_UPLOAD_SESSION_KIND_MIGRATION);
    CurrentMigrator::down(&db, Some(rollback_steps))
        .await
        .expect("required upload session kind migration should roll back");
    assert!(
        !sqlite_column_is_not_null(&db, "upload_sessions", "session_kind").await,
        "0.4.x rollback should restore nullable session kind"
    );

    CurrentMigrator::up(&db, Some(rollback_steps))
        .await
        .expect("required upload session kind migration should reapply");
    assert!(sqlite_column_is_not_null(&db, "upload_sessions", "session_kind").await);
}

#[tokio::test]
#[expect(
    clippy::disallowed_methods,
    reason = "legacy unprepared SQL (`sea_orm::ConnectionTrait::execute_unprepared`) predates the Forge database helper adoption; migrate in the owning flow"
)]
async fn required_upload_session_kind_migration_rejects_null_rows_without_deleting_them() {
    let db = Database::connect("sqlite::memory:")
        .await
        .expect("sqlite memory database should connect");
    let pre_boundary_steps = steps_before_migration(REQUIRE_UPLOAD_SESSION_KIND_MIGRATION);
    CurrentMigrator::up(&db, Some(pre_boundary_steps))
        .await
        .expect("0.4.x-compatible migrations should apply");

    db.execute_unprepared("PRAGMA foreign_keys = OFF")
        .await
        .expect("foreign keys should disable for isolated legacy fixture");
    db.execute_unprepared(
        "INSERT INTO upload_sessions (\
            id, user_id, team_id, frontend_client_id, filename, total_size, chunk_size, \
            total_chunks, received_count, folder_id, policy_id, status, session_kind, \
            object_temp_key, object_multipart_id, provider_session_ciphertext, file_id, \
            created_at, expires_at, updated_at\
         ) VALUES (\
            'legacy-null-kind', 1, NULL, NULL, 'legacy.bin', 1, 1, 1, 0, NULL, 1, \
            'uploading', NULL, NULL, NULL, NULL, NULL, \
            '2026-07-23T00:00:00Z', '2026-07-24T00:00:00Z', '2026-07-23T00:00:00Z'\
         )",
    )
    .await
    .expect("legacy null-kind upload session should insert");
    db.execute_unprepared("PRAGMA foreign_keys = ON")
        .await
        .expect("foreign keys should re-enable");

    let error = CurrentMigrator::up(&db, Some(1))
        .await
        .expect_err("null-kind upload session must block the 0.5.0 migration");
    assert!(
        error
            .to_string()
            .contains("legacy or invalid upload session")
    );

    let row = db
        .query_one_raw(Statement::from_string(
            DbBackend::Sqlite,
            "SELECT COUNT(*) FROM upload_sessions WHERE id = 'legacy-null-kind'",
        ))
        .await
        .expect("legacy row count should query")
        .expect("legacy row count should return one row");
    assert_eq!(row.try_get_by_index::<i64>(0).unwrap(), 1);
}

#[tokio::test]
#[expect(
    clippy::disallowed_methods,
    reason = "legacy unprepared SQL (`sea_orm::ConnectionTrait::execute_unprepared`) predates the Forge database helper adoption; migrate in the owning flow"
)]
async fn required_upload_session_kind_migration_rejects_invalid_values_without_deleting_them() {
    let db = Database::connect("sqlite::memory:")
        .await
        .expect("sqlite memory database should connect");
    let pre_boundary_steps = steps_before_migration(REQUIRE_UPLOAD_SESSION_KIND_MIGRATION);
    CurrentMigrator::up(&db, Some(pre_boundary_steps))
        .await
        .expect("0.4.x-compatible migrations should apply");

    db.execute_unprepared("PRAGMA foreign_keys = OFF")
        .await
        .expect("foreign keys should disable for isolated legacy fixture");
    db.execute_unprepared(
        "INSERT INTO upload_sessions (\
            id, user_id, team_id, frontend_client_id, filename, total_size, chunk_size, \
            total_chunks, received_count, folder_id, policy_id, status, session_kind, \
            object_temp_key, object_multipart_id, provider_session_ciphertext, file_id, \
            created_at, expires_at, updated_at\
         ) VALUES (\
            'invalid-kind', 1, NULL, NULL, 'invalid.bin', 1, 1, 1, 0, NULL, 1, \
            'uploading', 'legacy_chunk_files', NULL, NULL, NULL, NULL, \
            '2026-07-23T00:00:00Z', '2026-07-24T00:00:00Z', '2026-07-23T00:00:00Z'\
         )",
    )
    .await
    .expect("legacy invalid-kind upload session should insert");
    db.execute_unprepared("PRAGMA foreign_keys = ON")
        .await
        .expect("foreign keys should re-enable");

    let error = CurrentMigrator::up(&db, Some(1))
        .await
        .expect_err("invalid session kind must block the 0.5.0 migration");
    assert!(
        error
            .to_string()
            .contains("legacy or invalid upload session")
    );

    let row = db
        .query_one_raw(Statement::from_string(
            DbBackend::Sqlite,
            "SELECT session_kind FROM upload_sessions WHERE id = 'invalid-kind'",
        ))
        .await
        .expect("invalid row query should succeed")
        .expect("invalid row should remain present");
    assert_eq!(
        row.try_get_by_index::<String>(0).unwrap(),
        "legacy_chunk_files"
    );
}

/// Verify upload provider session migration is nullable and reversible.
#[tokio::test]
#[expect(
    clippy::disallowed_methods,
    reason = "legacy migration rollback (`sea_orm_migration::MigratorTrait::down`) predates the Forge database helper adoption; migrate in the owning flow"
)]
async fn upload_provider_session_migration_is_nullable_and_reversible() {
    assert!(
        CurrentMigrator::migrations()
            .iter()
            .any(|migration| migration.name() == ADD_UPLOAD_PROVIDER_SESSION_MIGRATION),
        "upload provider session migration should be registered"
    );

    let db = setup_historical_schema_before_compat_cleanup().await;
    let current_columns = sqlite_table_columns(&db, "upload_sessions").await;
    assert!(has_column(&current_columns, "provider_session_ciphertext"));

    let rollback_steps = steps_to_roll_back_migration(ADD_UPLOAD_PROVIDER_SESSION_MIGRATION);
    CurrentMigrator::down(&db, Some(rollback_steps))
        .await
        .expect("upload provider session migration should roll back");
    let rolled_back_columns = sqlite_table_columns(&db, "upload_sessions").await;
    assert!(!has_column(
        &rolled_back_columns,
        "provider_session_ciphertext"
    ));

    CurrentMigrator::up(&db, Some(rollback_steps))
        .await
        .expect("upload provider session migration should reapply");
    let reapplied_columns = sqlite_table_columns(&db, "upload_sessions").await;
    assert!(has_column(
        &reapplied_columns,
        "provider_session_ciphertext"
    ));
}

/// Verify remote tunnel owner directory migration is registered and reversible.
#[tokio::test]
#[expect(
    clippy::disallowed_methods,
    reason = "legacy migration rollback (`sea_orm_migration::MigratorTrait::down`) predates the Forge database helper adoption; migrate in the owning flow"
)]
async fn remote_tunnel_owner_directory_migration_is_registered_and_reversible() {
    assert!(
        CurrentMigrator::migrations()
            .iter()
            .any(|migration| migration.name() == REMOTE_TUNNEL_OWNERS_MIGRATION),
        "remote tunnel owner directory migration should be registered"
    );

    let db = setup_historical_schema_before_compat_cleanup().await;
    assert!(sqlite_table_exists(&db, "remote_tunnel_owners").await);
    let columns = sqlite_table_columns(&db, "remote_tunnel_owners").await;
    for expected in [
        "remote_node_id",
        "runtime_id",
        "internal_endpoint",
        "fencing_token",
        "lease_expires_at",
        "updated_at",
    ] {
        assert!(
            has_column(&columns, expected),
            "remote_tunnel_owners should include {expected}"
        );
    }

    let rollback_steps = steps_to_roll_back_migration(REMOTE_TUNNEL_OWNERS_MIGRATION);
    CurrentMigrator::down(&db, Some(rollback_steps))
        .await
        .expect("remote tunnel owner directory migration should roll back");
    assert!(!sqlite_table_exists(&db, "remote_tunnel_owners").await);

    CurrentMigrator::up(&db, Some(rollback_steps))
        .await
        .expect("remote tunnel owner directory migration should reapply");
    assert!(sqlite_table_exists(&db, "remote_tunnel_owners").await);
}

/// Verify provider relay resumable ordering index is registered and reversible.
#[tokio::test]
#[expect(
    clippy::disallowed_methods,
    reason = "legacy migration rollback (`sea_orm_migration::MigratorTrait::down`) predates the Forge database helper adoption; migrate in the owning flow"
)]
async fn provider_relay_resumable_ordering_index_is_registered_and_reversible() {
    assert!(
        CurrentMigrator::migrations()
            .iter()
            .any(|migration| { migration.name() == PROVIDER_RELAY_RESUMABLE_UPLOAD_MIGRATION })
    );

    let db = setup_historical_schema_before_compat_cleanup().await;
    let index = "idx_upload_sessions_provider_relay_ordering";
    assert!(sqlite_table_index_exists(&db, "upload_sessions", index).await);
    assert_eq!(
        sqlite_index_columns(&db, index).await,
        ["session_kind", "status", "received_count", "id"]
    );

    let rollback_steps = steps_to_roll_back_migration(PROVIDER_RELAY_RESUMABLE_UPLOAD_MIGRATION);
    CurrentMigrator::down(&db, Some(rollback_steps))
        .await
        .expect("provider relay resumable migration should roll back");
    assert!(!sqlite_table_index_exists(&db, "upload_sessions", index).await);

    CurrentMigrator::up(&db, Some(rollback_steps))
        .await
        .expect("provider relay resumable migration should reapply");
    assert!(sqlite_table_index_exists(&db, "upload_sessions", index).await);
    assert_eq!(
        sqlite_index_columns(&db, index).await,
        ["session_kind", "status", "received_count", "id"]
    );
}

#[tokio::test]
#[expect(
    clippy::disallowed_methods,
    reason = "legacy migration rollback (`sea_orm_migration::MigratorTrait::down`) predates the Forge database helper adoption; migrate in the owning flow"
)]
async fn storage_policy_connector_configs_backfill_all_builtin_drivers_and_reapply() {
    assert!(
        CurrentMigrator::migrations()
            .iter()
            .any(|migration| migration.name() == STORAGE_POLICY_CONNECTOR_CONFIGS_MIGRATION)
    );

    let db = Database::connect("sqlite::memory:")
        .await
        .expect("sqlite memory database should connect");
    CurrentMigrator::up(
        &db,
        Some(steps_before_migration(
            STORAGE_POLICY_CONNECTOR_CONFIGS_MIGRATION,
        )),
    )
    .await
    .expect("legacy storage policy schema should apply");

    let fixtures = [
        (
            101,
            "local",
            "",
            "",
            "./data/uploads",
            None,
            None,
            serde_json::json!({"content_dedup": true}),
        ),
        (
            102,
            "s3",
            "https://s3.example.test",
            "archive",
            "tenant/s3",
            None,
            None,
            serde_json::json!({
                "s3_upload_strategy": "presigned",
                "s3_download_strategy": "relay_stream",
                "s3_path_style": false,
                "s3_region": " cn-beijing ",
                "s3_connect_timeout_secs": 0,
                "s3_read_timeout_secs": 45,
                "s3_operation_timeout_secs": 900,
                "thumbnail_processor": "storage_native",
                "thumbnail_extensions": [" .JPG ", "jpg", "WEBP"],
                "media_metadata_extensions": ["MP4"]
            }),
        ),
        (
            103,
            "sftp",
            "sftp://files.example.test:22",
            "",
            "/srv/asterdrive",
            None,
            None,
            serde_json::json!({"sftp_host_key_fingerprint": " SHA256:test "}),
        ),
        (
            104,
            "azure_blob",
            "https://account.blob.core.windows.net",
            "container",
            "tenant/azure",
            None,
            None,
            serde_json::json!({
                "object_storage_upload_strategy": "relay_stream",
                "object_storage_download_strategy": "presigned"
            }),
        ),
        (
            105,
            "tencent_cos",
            "https://bucket.cos.ap-beijing.myqcloud.com",
            "bucket",
            "tenant/cos",
            None,
            None,
            serde_json::json!({
                "object_storage_upload_strategy": "presigned",
                "object_storage_download_strategy": "presigned",
                "thumbnail_processor": "storage_native",
                "thumbnail_extensions": ["jpg"],
                "storage_native_media_metadata_enabled": true,
                "media_metadata_extensions": ["mp4"]
            }),
        ),
        (
            106,
            "remote",
            "",
            "",
            "tenant/remote",
            Some(77),
            Some("rst_hot"),
            serde_json::json!({
                "remote_download_strategy": "presigned",
                "remote_upload_strategy": "relay_stream"
            }),
        ),
        (
            107,
            "onedrive",
            "",
            "",
            "tenant/onedrive",
            None,
            None,
            serde_json::json!({
                "provider_resumable_upload_strategy": "frontend_direct",
                "provider_download_strategy": "frontend_direct",
                "provider_download_filename_mode": "strict_current",
                "onedrive_cloud": "china",
                "onedrive_account_mode": "sharepoint_site",
                "onedrive_tenant": " tenant-id ",
                "onedrive_drive_id": "drive-id",
                "onedrive_root_item_id": "root-id",
                "onedrive_site_id": "site-id"
            }),
        ),
    ];
    for (id, driver, endpoint, bucket, base_path, node_id, target_key, options) in fixtures {
        let options = options.to_string();
        insert_legacy_storage_policy(
            &db,
            LegacyStoragePolicyFixture {
                id,
                driver_type: driver,
                endpoint,
                bucket,
                base_path,
                remote_node_id: node_id,
                remote_storage_target_key: target_key,
                options: &options,
            },
        )
        .await;
    }

    CurrentMigrator::up(&db, Some(1))
        .await
        .expect("storage connector config migration should apply");
    assert_storage_policy_connector_config_columns(&db).await;

    let rows = load_storage_policy_connector_configs(&db).await;
    assert_eq!(rows.len(), 7);
    let by_id = rows
        .into_iter()
        .map(|row| (row.id, row))
        .collect::<std::collections::HashMap<_, _>>();

    let local = &by_id[&101];
    assert_eq!(local.connector_id, "asterdrive.storage.local");
    assert_eq!(
        local.storage_config["connector"]["values"]["base_path"],
        "./data/uploads"
    );
    assert_eq!(
        local.storage_config["connector"]["values"]["content_dedup"],
        true
    );

    let s3 = &by_id[&102];
    assert_eq!(s3.connector_id, "asterdrive.storage.s3");
    assert_eq!(s3.storage_config["format_version"], 1);
    assert_eq!(s3.storage_config["connector"]["format_version"], 1);
    assert_eq!(s3.storage_config["connector"]["schema_version"], 1);
    assert_eq!(
        s3.storage_config["connector"]["values"]["endpoint"],
        "https://s3.example.test"
    );
    assert_eq!(
        s3.storage_config["connector"]["values"]["bucket"],
        "archive"
    );
    assert_eq!(
        s3.storage_config["connector"]["values"]["object_storage_upload_strategy"],
        "presigned"
    );
    assert_eq!(
        s3.storage_config["connector"]["values"]["s3_path_style"],
        false
    );
    assert_eq!(
        s3.storage_config["connector"]["values"]["s3_region"],
        "cn-beijing"
    );
    assert_eq!(
        s3.storage_config["connector"]["values"]["s3_connect_timeout_secs"],
        5
    );
    assert_eq!(s3.storage_config["behavior"]["format_version"], 1);
    assert_eq!(s3.storage_config["behavior"]["schema_version"], 1);
    assert_eq!(
        s3.storage_config["behavior"]["values"]["storage_native_thumbnail_enabled"],
        true
    );
    assert_eq!(
        s3.storage_config["behavior"]["values"]["storage_native_thumbnail_extensions"],
        serde_json::json!(["jpg", "webp"])
    );
    assert_eq!(
        s3.storage_config["behavior"]["values"]["storage_native_media_metadata_enabled"],
        true
    );
    assert_eq!(
        s3.storage_config["behavior"]["values"]["storage_native_media_metadata_extensions"],
        serde_json::json!(["mp4"])
    );

    let sftp = &by_id[&103];
    assert_eq!(
        sftp.storage_config["connector"]["values"]["endpoint"],
        "sftp://files.example.test:22"
    );
    assert_eq!(
        sftp.storage_config["connector"]["values"]["sftp_host_key_fingerprint"],
        "SHA256:test"
    );

    let azure = &by_id[&104];
    assert_eq!(azure.connector_id, "asterdrive.storage.azure_blob");
    assert_eq!(
        azure.storage_config["connector"]["values"]["object_storage_download_strategy"],
        "presigned"
    );

    let cos = &by_id[&105];
    assert_eq!(cos.connector_id, "asterdrive.storage.tencent_cos");
    assert_eq!(cos.storage_config["connector"]["schema_version"], 1);
    assert!(
        cos.storage_config["connector"]["values"]
            .get("storage_native_processing_enabled")
            .is_none()
    );
    assert!(
        cos.storage_config["connector"]["values"]
            .get("storage_native_media_metadata_enabled")
            .is_none()
    );
    assert_eq!(
        cos.storage_config["behavior"]["values"]["storage_native_thumbnail_enabled"],
        true
    );
    assert_eq!(
        cos.storage_config["behavior"]["values"]["storage_native_thumbnail_extensions"],
        serde_json::json!(["jpg"])
    );
    assert_eq!(
        cos.storage_config["behavior"]["values"]["storage_native_media_metadata_enabled"],
        true
    );
    assert_eq!(
        cos.storage_config["behavior"]["values"]["storage_native_media_metadata_extensions"],
        serde_json::json!(["mp4"])
    );

    let remote = &by_id[&106];
    assert_eq!(
        remote.storage_config["connector"]["values"]["remote_node_id"],
        77
    );
    assert_eq!(
        remote.storage_config["connector"]["values"]["remote_storage_target_key"],
        "rst_hot"
    );

    let onedrive = &by_id[&107];
    assert_eq!(
        onedrive.storage_config["connector"]["values"]["cloud"],
        "china"
    );
    assert_eq!(
        onedrive.storage_config["connector"]["values"]["account_mode"],
        "sharepoint_site"
    );
    assert_eq!(
        onedrive.storage_config["connector"]["values"]["tenant"],
        "tenant-id"
    );

    for row in by_id.values() {
        let serialized = row.storage_config.to_string();
        assert!(!serialized.contains("legacy-access-key"));
        assert!(!serialized.contains("legacy-secret-key"));
        assert!(
            row.storage_config["connector"]["values"]
                .get("access_key")
                .is_none()
        );
        assert!(
            row.storage_config["connector"]["values"]
                .get("secret_key")
                .is_none()
        );
    }

    let before_rollback = load_storage_policy_connector_configs(&db).await;
    CurrentMigrator::down(&db, Some(1))
        .await
        .expect("storage connector config migration should roll back");
    let rolled_back_columns = sqlite_table_columns(&db, "storage_policies").await;
    for column in ["connector_id", "storage_config"] {
        assert!(!has_column(&rolled_back_columns, column));
    }
    CurrentMigrator::up(&db, Some(1))
        .await
        .expect("storage connector config migration should reapply");
    assert_eq!(
        load_storage_policy_connector_configs(&db).await,
        before_rollback
    );
}

#[tokio::test]
#[expect(
    clippy::disallowed_methods,
    reason = "legacy migration rollback (`sea_orm_migration::MigratorTrait::down`) predates the Forge database helper adoption; migrate in the owning flow"
)]
async fn storage_policy_compatibility_migration_keeps_legacy_schema_writable_and_reversible() {
    let db = Database::connect("sqlite::memory:")
        .await
        .expect("sqlite memory database should connect");
    CurrentMigrator::up(
        &db,
        Some(steps_before_migration(
            STORAGE_POLICY_CONNECTOR_CONFIGS_MIGRATION,
        )),
    )
    .await
    .expect("legacy storage policy schema should apply");
    insert_legacy_storage_policy(
        &db,
        LegacyStoragePolicyFixture {
            id: 301,
            driver_type: "s3",
            endpoint: "https://s3.example.test",
            bucket: "archive",
            base_path: "tenant/legacy",
            remote_node_id: None,
            remote_storage_target_key: None,
            options: r#"{"s3_region":"cn-beijing"}"#,
        },
    )
    .await;
    CurrentMigrator::up(&db, Some(2))
        .await
        .expect("connector config and credential schema migrations should apply");

    let columns_before = sqlite_table_columns(&db, "storage_policies").await;
    let (_, default_before) =
        sqlite_column_type_and_default(&db, "storage_policies", "driver_type").await;
    assert_eq!(default_before, None);
    let legacy_before = load_storage_policy_compatibility_row(&db, 301).await;

    CurrentMigrator::up(&db, Some(1))
        .await
        .expect("storage policy compatibility migration should apply");

    assert!(
        CurrentMigrator::migrations().iter().any(|migration| {
            migration.name() == ALLOW_CONNECTOR_POLICY_WRITES_WITH_LEGACY_SCHEMA_MIGRATION
        }),
        "storage policy compatibility migration should be registered"
    );
    assert_eq!(
        sqlite_table_columns(&db, "storage_policies").await,
        columns_before,
        "0.5.x migration must retain every legacy policy column"
    );
    let (_, default_after) =
        sqlite_column_type_and_default(&db, "storage_policies", "driver_type").await;
    assert_eq!(default_after.as_deref(), Some("''"));
    assert_eq!(
        load_storage_policy_compatibility_row(&db, 301).await,
        legacy_before,
        "table rebuild must preserve legacy and connector-owned data"
    );
    for index in [
        "idx_storage_policies_remote_node_id",
        "idx_storage_policies_remote_target",
    ] {
        assert!(
            sqlite_table_index_exists(&db, "storage_policies", index).await,
            "0.5.x migration must retain legacy index {index} for #463"
        );
    }
    assert!(
        db.query_all_raw(Statement::from_string(
            DbBackend::Sqlite,
            "PRAGMA foreign_key_check",
        ))
        .await
        .expect("SQLite foreign key check should run")
        .is_empty()
    );

    insert_current_storage_policy(&db, "current-after-up")
        .await
        .expect("current connector policy should omit retained legacy columns");
    assert_eq!(
        storage_policy_driver_type(&db, "current-after-up").await,
        "",
        "retained driver_type should receive the compatibility default"
    );

    CurrentMigrator::down(&db, Some(1))
        .await
        .expect("storage policy compatibility migration should roll back");
    let (_, default_after_down) =
        sqlite_column_type_and_default(&db, "storage_policies", "driver_type").await;
    assert_eq!(default_after_down, None);
    assert_eq!(
        load_storage_policy_compatibility_row(&db, 301).await,
        legacy_before,
        "rollback rebuild must preserve existing policy data"
    );
    let error = insert_current_storage_policy(&db, "current-after-down")
        .await
        .expect_err("historical schema without the compatibility default should reject the current insert shape");
    assert!(error.to_string().contains("storage_policies.driver_type"));

    CurrentMigrator::up(&db, Some(1))
        .await
        .expect("storage policy compatibility migration should reapply");
    insert_current_storage_policy(&db, "current-after-reapply")
        .await
        .expect("reapplied compatibility migration should restore current writes");
}

#[tokio::test]
#[expect(
    clippy::disallowed_methods,
    reason = "legacy unprepared SQL (`sea_orm::ConnectionTrait::execute_unprepared`) predates the Forge database helper adoption; migrate in the owning flow"
)]
async fn production_sqlite_migrator_rebuilds_referenced_storage_policy_parent_table() {
    let (db, _database_guard) =
        file_backed_sqlite_migration_database("storage-policy-parent-rebuild").await;
    CurrentMigrator::up(
        &db,
        Some(steps_before_migration(
            STORAGE_POLICY_CONNECTOR_CONFIGS_MIGRATION,
        )),
    )
    .await
    .expect("legacy storage policy schema should apply");
    insert_legacy_storage_policy(
        &db,
        LegacyStoragePolicyFixture {
            id: 301,
            driver_type: "s3",
            endpoint: "https://s3.example.test",
            bucket: "archive",
            base_path: "tenant/legacy",
            remote_node_id: None,
            remote_storage_target_key: None,
            options: r#"{"s3_region":"cn-beijing"}"#,
        },
    )
    .await;
    CurrentMigrator::up(&db, Some(2))
        .await
        .expect("connector config and credential schema migrations should apply");
    db.execute_unprepared(
        "INSERT INTO file_blobs (id, hash, storage_path, size, policy_id, ref_count, created_at, updated_at) \
         VALUES (401, 'compatibility-blob', 'compatibility-blob', 1, 301, 1, \
                 '2026-08-05T00:00:00Z', '2026-08-05T00:00:00Z')",
    )
    .await
    .expect("foreign-key fixture should reference the legacy storage policy");

    CurrentMigrator::up(&db, Some(1))
        .await
        .expect("compatibility migration should rebuild the referenced parent table");
    let (_, driver_type_default) =
        sqlite_column_type_and_default(&db, "storage_policies", "driver_type").await;
    assert_eq!(driver_type_default.as_deref(), Some("''"));
    assert_eq!(
        db.query_one_raw(Statement::from_string(
            DbBackend::Sqlite,
            "SELECT policy_id FROM file_blobs WHERE id = 401",
        ))
        .await
        .expect("referencing blob lookup should succeed")
        .expect("referencing blob must survive the policy table rebuild")
        .try_get_by_index::<i64>(0)
        .expect("policy id should decode"),
        301,
        "rebuilding storage_policies must not cascade or detach referencing rows"
    );
    assert!(
        db.query_all_raw(Statement::from_string(
            DbBackend::Sqlite,
            "PRAGMA foreign_key_check",
        ))
        .await
        .expect("foreign-key check should execute")
        .is_empty()
    );
    assert_eq!(
        db.query_one_raw(Statement::from_string(
            DbBackend::Sqlite,
            "PRAGMA foreign_keys",
        ))
        .await
        .expect("foreign-key state should be readable")
        .expect("foreign-key state should return one row")
        .try_get_by_index::<i64>(0)
        .expect("foreign-key state should decode"),
        1,
        "migration finalization must restore foreign-key enforcement"
    );
}

#[tokio::test]
#[expect(
    clippy::disallowed_methods,
    reason = "legacy unprepared SQL (`sea_orm::ConnectionTrait::execute_unprepared`) predates the Forge database helper adoption; migrate in the owning flow"
)]
async fn production_sqlite_migrator_rolls_back_failed_parent_table_rebuild_and_restores_fk_state() {
    let (db, _database_guard) =
        file_backed_sqlite_migration_database("storage-policy-rebuild-rollback").await;
    CurrentMigrator::up(
        &db,
        Some(steps_before_migration(
            ALLOW_CONNECTOR_POLICY_WRITES_WITH_LEGACY_SCHEMA_MIGRATION,
        )),
    )
    .await
    .expect("pre-compatibility migrations should apply");
    db.execute_unprepared("DROP INDEX idx_storage_policies_remote_node_id")
        .await
        .expect("fixture should release the production index name");
    db.execute_unprepared("CREATE TABLE migration_index_name_guard (id INTEGER PRIMARY KEY)")
        .await
        .expect("fixture should create an unrelated index owner");
    db.execute_unprepared(
        "CREATE INDEX idx_storage_policies_remote_node_id ON migration_index_name_guard (id)",
    )
    .await
    .expect("fixture should reserve the production index name");

    let error = Migrator::run(
        &db,
        aster_drive_migration::MigrationContext::without_mfa_key(
            aster_drive_migration::system_clock(),
        ),
    )
    .await
    .expect_err("production migration coordinator should surface the rebuild failure");
    let detail = error.operator_detail().to_string();
    assert!(
        detail.contains("idx_storage_policies_remote_node_id"),
        "failure should retain the conflicting index context: {detail}"
    );
    assert!(
        !sqlite_table_exists(&db, "storage_policies__legacy_driver_default_rebuild").await,
        "failed rebuild DDL should roll back with the Forge migration transaction"
    );
    assert!(
        !migration_is_applied(
            &db,
            ALLOW_CONNECTOR_POLICY_WRITES_WITH_LEGACY_SCHEMA_MIGRATION
        )
        .await,
        "failed migration must not commit its history row"
    );
    assert_eq!(
        sqlite_column_type_and_default(&db, "storage_policies", "driver_type")
            .await
            .1,
        None,
        "failed migration must not leave the compatibility default behind"
    );
    assert!(
        sqlite_foreign_keys_enabled(&db).await,
        "migration failure must restore the original foreign-key state"
    );
}

#[tokio::test]
#[expect(
    clippy::disallowed_methods,
    reason = "legacy unprepared SQL (`sea_orm::ConnectionTrait::execute_unprepared`) predates the Forge database helper adoption; migrate in the owning flow"
)]
async fn production_sqlite_migrator_rolls_back_when_foreign_key_check_finds_existing_violation() {
    let (db, _database_guard) =
        file_backed_sqlite_migration_database("storage-policy-foreign-key-check").await;
    CurrentMigrator::up(
        &db,
        Some(steps_before_migration(
            ALLOW_CONNECTOR_POLICY_WRITES_WITH_LEGACY_SCHEMA_MIGRATION,
        )),
    )
    .await
    .expect("pre-compatibility migrations should apply");
    db.execute_unprepared("PRAGMA foreign_keys = OFF")
        .await
        .expect("fixture should temporarily disable foreign keys");
    db.execute_unprepared(
        "INSERT INTO file_blobs (id, hash, storage_path, size, policy_id, ref_count, created_at, updated_at) \
         VALUES (402, 'orphaned-blob', 'orphaned-blob', 1, 999, 1, \
                 '2026-08-05T00:00:00Z', '2026-08-05T00:00:00Z')",
    )
    .await
    .expect("fixture should create an existing foreign-key violation");
    db.execute_unprepared("PRAGMA foreign_keys = ON")
        .await
        .expect("fixture should restore foreign-key enforcement before migration");

    let error = Migrator::run(
        &db,
        aster_drive_migration::MigrationContext::without_mfa_key(
            aster_drive_migration::system_clock(),
        ),
    )
    .await
    .expect_err("foreign-key validation should reject the rebuilt schema");
    let detail = error.operator_detail().to_string();
    assert!(
        detail.contains("storage policy compatibility rebuild")
            && detail.contains("foreign key violation"),
        "failure should identify the integrity check: {detail}"
    );
    assert!(
        !migration_is_applied(
            &db,
            ALLOW_CONNECTOR_POLICY_WRITES_WITH_LEGACY_SCHEMA_MIGRATION
        )
        .await,
        "integrity failure must roll back the migration history row"
    );
    assert_eq!(
        sqlite_column_type_and_default(&db, "storage_policies", "driver_type")
            .await
            .1,
        None,
        "integrity failure must roll back the rebuilt table"
    );
    assert_eq!(
        db.query_all_raw(Statement::from_string(
            DbBackend::Sqlite,
            "PRAGMA foreign_key_check",
        ))
        .await
        .expect("foreign-key check should remain readable")
        .len(),
        1,
        "the pre-existing violation should remain, without new migration damage"
    );
    assert!(
        sqlite_foreign_keys_enabled(&db).await,
        "integrity failure must restore the original foreign-key state"
    );
}

#[tokio::test]
async fn production_sqlite_migrator_rejects_multi_connection_writer_pool() {
    let (db, _database_guard) = file_backed_sqlite_migration_database_with_max_connections(
        "multi-connection-migration-pool",
        2,
    )
    .await;

    let error = Migrator::up(&db, None)
        .await
        .expect_err("SQLite migration coordinator should require one physical connection");
    assert!(
        error.to_string().contains("exactly one connection"),
        "configuration error should explain the invariant: {error}"
    );
    assert!(
        !sqlite_table_exists(&db, "seaql_migrations").await,
        "rejected pool configuration must not start schema migration"
    );
}

async fn file_backed_sqlite_migration_database(
    name: &str,
) -> (DatabaseConnection, aster_forge_utils::raii::TempDirGuard) {
    file_backed_sqlite_migration_database_with_max_connections(name, 1).await
}

#[expect(
    clippy::disallowed_methods,
    reason = "legacy unprepared SQL (`sea_orm::ConnectionTrait::execute_unprepared`) predates the Forge database helper adoption; migrate in the owning flow"
)]
async fn file_backed_sqlite_migration_database_with_max_connections(
    name: &str,
    max_connections: u32,
) -> (DatabaseConnection, aster_forge_utils::raii::TempDirGuard) {
    let directory = std::env::temp_dir().join(format!(
        "asterdrive-{name}-{}",
        uuid::Uuid::new_v4().simple()
    ));
    std::fs::create_dir_all(&directory)
        .expect("file-backed SQLite migration directory should be created");
    let guard = aster_forge_utils::raii::TempDirGuard::new(
        directory.clone(),
        "file-backed SQLite migration database",
    );
    let mut options = ConnectOptions::new(format!(
        "sqlite://{}?mode=rwc",
        directory.join("migration.sqlite").display()
    ));
    options.max_connections(max_connections).min_connections(1);
    let database = Database::connect(options)
        .await
        .expect("file-backed SQLite migration database should connect");
    database
        .execute_unprepared("PRAGMA foreign_keys = ON")
        .await
        .expect("file-backed SQLite migration database should enforce foreign keys");
    (database, guard)
}

async fn sqlite_foreign_keys_enabled(db: &DatabaseConnection) -> bool {
    db.query_one_raw(Statement::from_string(
        DbBackend::Sqlite,
        "PRAGMA foreign_keys",
    ))
    .await
    .expect("foreign-key state should be readable")
    .expect("foreign-key state should return one row")
    .try_get_by_index::<i64>(0)
    .expect("foreign-key state should decode")
        != 0
}

async fn migration_is_applied(db: &DatabaseConnection, migration_name: &str) -> bool {
    let statement = Statement::from_sql_and_values(
        DbBackend::Sqlite,
        "SELECT COUNT(*) FROM seaql_migrations WHERE version = ?",
        [migration_name.into()],
    );
    db.query_one_raw(statement)
        .await
        .expect("migration history should be readable")
        .expect("migration history count should return one row")
        .try_get_by_index::<i64>(0)
        .expect("migration history count should decode")
        != 0
}

#[tokio::test]
#[expect(
    clippy::disallowed_methods,
    reason = "legacy unprepared SQL (`sea_orm::ConnectionTrait::execute_unprepared`) and migration rollback (`sea_orm_migration::MigratorTrait::down`) predates the Forge database/Clock/KeyOrdered adoption; migrate in the owning flow"
)]
async fn storage_policy_compatibility_migration_tolerates_already_slim_schema() {
    let db = Database::connect("sqlite::memory:")
        .await
        .expect("sqlite memory database should connect");
    CurrentMigrator::up(
        &db,
        Some(steps_before_migration(
            ALLOW_CONNECTOR_POLICY_WRITES_WITH_LEGACY_SCHEMA_MIGRATION,
        )),
    )
    .await
    .expect("pre-compatibility migrations should apply");
    db.execute_unprepared("ALTER TABLE storage_policies DROP COLUMN driver_type")
        .await
        .expect("test fixture should emulate an early slim-schema snapshot");

    CurrentMigrator::up(&db, Some(1))
        .await
        .expect("compatibility migration should treat an absent legacy column as finalized input");
    assert!(!has_column(
        &sqlite_table_columns(&db, "storage_policies").await,
        "driver_type"
    ));
    insert_current_storage_policy(&db, "slim-after-up")
        .await
        .expect("slim development snapshot should remain writable");

    CurrentMigrator::down(&db, Some(1))
        .await
        .expect("compatibility rollback should also tolerate an absent legacy column");
    assert!(!has_column(
        &sqlite_table_columns(&db, "storage_policies").await,
        "driver_type"
    ));
}

#[tokio::test]
async fn storage_policy_connector_configs_reject_invalid_rows_without_partial_backfill() {
    for invalid in [
        "{",
        "[]",
        r#"{"future_field":true}"#,
        r#"{"s3_upload_strategy":"presigned","object_storage_upload_strategy":"relay_stream"}"#,
    ] {
        let db = Database::connect("sqlite::memory:")
            .await
            .expect("sqlite memory database should connect");
        CurrentMigrator::up(
            &db,
            Some(steps_before_migration(
                STORAGE_POLICY_CONNECTOR_CONFIGS_MIGRATION,
            )),
        )
        .await
        .expect("legacy storage policy schema should apply");
        insert_legacy_storage_policy(
            &db,
            LegacyStoragePolicyFixture {
                id: 201,
                driver_type: "local",
                endpoint: "",
                bucket: "",
                base_path: "./data/uploads",
                remote_node_id: None,
                remote_storage_target_key: None,
                options: r#"{"content_dedup":true}"#,
            },
        )
        .await;
        insert_legacy_storage_policy(
            &db,
            LegacyStoragePolicyFixture {
                id: 202,
                driver_type: "s3",
                endpoint: "https://s3.example.test",
                bucket: "bucket",
                base_path: "tenant",
                remote_node_id: None,
                remote_storage_target_key: None,
                options: invalid,
            },
        )
        .await;

        let error = CurrentMigrator::up(&db, Some(1))
            .await
            .expect_err("invalid legacy options must block connector config backfill");
        assert!(error.to_string().contains("storage policy 202"));

        let columns = sqlite_table_columns(&db, "storage_policies").await;
        if has_column(&columns, "storage_config") {
            let row = db
                .query_one_raw(Statement::from_string(
                    DbBackend::Sqlite,
                    "SELECT connector_id, storage_config FROM storage_policies WHERE id = 201",
                ))
                .await
                .expect("placeholder connector config should query")
                .expect("valid row should remain");
            assert_eq!(
                row.try_get_by_index::<String>(0).unwrap(),
                "asterdrive.storage.unconfigured"
            );
            assert!(
                row.try_get_by_index::<String>(1)
                    .unwrap()
                    .contains("asterdrive.storage.unconfigured")
            );
        }
        assert_eq!(
            db.query_one_raw(Statement::from_string(
                DbBackend::Sqlite,
                "SELECT options FROM storage_policies WHERE id = 201",
            ))
            .await
            .unwrap()
            .unwrap()
            .try_get_by_index::<String>(0)
            .unwrap(),
            r#"{"content_dedup":true}"#
        );
    }

    let db = Database::connect("sqlite::memory:")
        .await
        .expect("sqlite memory database should connect");
    CurrentMigrator::up(
        &db,
        Some(steps_before_migration(
            STORAGE_POLICY_CONNECTOR_CONFIGS_MIGRATION,
        )),
    )
    .await
    .unwrap();
    insert_legacy_storage_policy(
        &db,
        LegacyStoragePolicyFixture {
            id: 203,
            driver_type: "future_plugin",
            endpoint: "",
            bucket: "",
            base_path: "",
            remote_node_id: None,
            remote_storage_target_key: None,
            options: "{}",
        },
    )
    .await;
    assert!(
        CurrentMigrator::up(&db, Some(1))
            .await
            .expect_err("unknown legacy driver must block migration")
            .to_string()
            .contains("unknown legacy storage driver")
    );
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct StoredPolicyConfigRow {
    id: i64,
    connector_id: String,
    storage_config: serde_json::Value,
}

struct LegacyStoragePolicyFixture<'a> {
    id: i64,
    driver_type: &'a str,
    endpoint: &'a str,
    bucket: &'a str,
    base_path: &'a str,
    remote_node_id: Option<i64>,
    remote_storage_target_key: Option<&'a str>,
    options: &'a str,
}

#[expect(
    clippy::disallowed_methods,
    reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
)]
async fn insert_legacy_storage_policy(
    db: &DatabaseConnection,
    fixture: LegacyStoragePolicyFixture<'_>,
) {
    let LegacyStoragePolicyFixture {
        id,
        driver_type,
        endpoint,
        bucket,
        base_path,
        remote_node_id,
        remote_storage_target_key,
        options,
    } = fixture;
    db.execute_raw(Statement::from_sql_and_values(
        DbBackend::Sqlite,
        "INSERT INTO storage_policies (\
            id, name, driver_type, endpoint, bucket, access_key, secret_key, base_path, \
            remote_node_id, remote_storage_target_key, max_file_size, allowed_types, options, \
            is_default, chunk_size, created_at, updated_at\
         ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, 0, '[]', ?, 0, 5242880, ?, ?)",
        [
            id.into(),
            format!("policy-{id}").into(),
            driver_type.into(),
            endpoint.into(),
            bucket.into(),
            "legacy-access-key".into(),
            "legacy-secret-key".into(),
            base_path.into(),
            remote_node_id.into(),
            remote_storage_target_key.into(),
            options.into(),
            chrono::Utc::now().into(),
            chrono::Utc::now().into(),
        ],
    ))
    .await
    .expect("legacy storage policy fixture should insert");
}

async fn assert_storage_policy_connector_config_columns(db: &DatabaseConnection) {
    let columns = sqlite_table_columns(db, "storage_policies").await;
    for column in ["connector_id", "storage_config"] {
        assert!(has_column(&columns, column));
        assert!(sqlite_column_is_not_null(db, "storage_policies", column).await);
    }
}

async fn load_storage_policy_connector_configs(
    db: &DatabaseConnection,
) -> Vec<StoredPolicyConfigRow> {
    db.query_all_raw(Statement::from_string(
        DbBackend::Sqlite,
        "SELECT id, connector_id, storage_config \
         FROM storage_policies ORDER BY id",
    ))
    .await
    .expect("storage connector config rows should query")
    .into_iter()
    .map(|row| StoredPolicyConfigRow {
        id: row.try_get_by_index(0).unwrap(),
        connector_id: row.try_get_by_index(1).unwrap(),
        storage_config: serde_json::from_str(&row.try_get_by_index::<String>(2).unwrap()).unwrap(),
    })
    .collect()
}

#[derive(Debug, PartialEq, Eq)]
struct StoragePolicyCompatibilityRow {
    driver_type: String,
    endpoint: String,
    bucket: String,
    access_key: String,
    secret_key: String,
    base_path: String,
    options: String,
    connector_id: String,
    storage_config: String,
}

async fn load_storage_policy_compatibility_row(
    db: &DatabaseConnection,
    policy_id: i64,
) -> StoragePolicyCompatibilityRow {
    let row = db
        .query_one_raw(Statement::from_sql_and_values(
            DbBackend::Sqlite,
            "SELECT driver_type, endpoint, bucket, access_key, secret_key, base_path, options, connector_id, storage_config \
             FROM storage_policies WHERE id = ?",
            [policy_id.into()],
        ))
        .await
        .expect("storage policy compatibility row should query")
        .expect("storage policy compatibility row should exist");
    StoragePolicyCompatibilityRow {
        driver_type: row.try_get_by_index(0).unwrap(),
        endpoint: row.try_get_by_index(1).unwrap(),
        bucket: row.try_get_by_index(2).unwrap(),
        access_key: row.try_get_by_index(3).unwrap(),
        secret_key: row.try_get_by_index(4).unwrap(),
        base_path: row.try_get_by_index(5).unwrap(),
        options: row.try_get_by_index(6).unwrap(),
        connector_id: row.try_get_by_index(7).unwrap(),
        storage_config: row.try_get_by_index(8).unwrap(),
    }
}

#[expect(
    clippy::disallowed_methods,
    reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
)]
async fn insert_current_storage_policy(db: &DatabaseConnection, name: &str) -> Result<(), DbErr> {
    db.execute_raw(Statement::from_sql_and_values(
        DbBackend::Sqlite,
        "INSERT INTO storage_policies (\
            name, connector_id, storage_config, max_file_size, allowed_types, \
            is_default, chunk_size, created_at, updated_at\
         ) VALUES (?, 'asterdrive.storage.local', ?, 0, '[]', 0, 0, ?, ?)",
        [
            name.into(),
            r#"{"format_version":1,"connector":{"format_version":1,"connector_id":"asterdrive.storage.local","schema_version":1,"values":{"base_path":"./data/uploads","content_dedup":false}},"behavior":{"format_version":1,"schema_version":1,"values":{}}}"#
                .into(),
            chrono::Utc::now().into(),
            chrono::Utc::now().into(),
        ],
    ))
    .await
    .map(|_| ())
}

async fn storage_policy_driver_type(db: &DatabaseConnection, name: &str) -> String {
    db.query_one_raw(Statement::from_sql_and_values(
        DbBackend::Sqlite,
        "SELECT driver_type FROM storage_policies WHERE name = ?",
        [name.into()],
    ))
    .await
    .expect("storage policy driver type should query")
    .expect("storage policy should exist")
    .try_get_by_index(0)
    .expect("storage policy driver type should decode")
}

/// Count historical rollback steps up to the explicit compatibility-cleanup boundary.
fn steps_to_roll_back_migration(migration_name: &str) -> u32 {
    let migrations = CurrentMigrator::migrations();
    let position = migrations
        .iter()
        .position(|migration| migration.name() == migration_name)
        .unwrap_or_else(|| panic!("{migration_name} migration should be registered"));
    // Historical rollback tests stop before the irreversible compatibility cleanup.
    let end = usize::try_from(steps_before_migration(EXPIRED_STORAGE_COMPAT_MIGRATION)).unwrap();
    u32::try_from(end - position).expect("migration rollback step count should fit u32")
}

fn steps_before_migration(migration_name: &str) -> u32 {
    let migrations = CurrentMigrator::migrations();
    let position = migrations
        .iter()
        .position(|migration| migration.name() == migration_name)
        .unwrap_or_else(|| panic!("{migration_name} migration should be registered"));
    u32::try_from(position).expect("migration step count should fit u32")
}

#[tokio::test]
#[expect(
    clippy::disallowed_methods,
    reason = "legacy unprepared SQL (`sea_orm::ConnectionTrait::execute_unprepared`) predates the Forge database helper adoption; migrate in the owning flow"
)]
async fn storage_policy_legacy_cleanup_rejects_unmigrated_static_secrets_before_ddl() {
    let db = Database::connect("sqlite::memory:")
        .await
        .expect("SQLite migration fixture should connect");
    CurrentMigrator::up(
        &db,
        Some(steps_before_migration(
            REMOVE_STORAGE_POLICY_LEGACY_MIGRATION,
        )),
    )
    .await
    .expect("schema before storage cleanup should apply");
    db.execute_unprepared(
        "INSERT INTO storage_policies (name, driver_type, endpoint, bucket, access_key, secret_key, base_path, max_file_size, allowed_types, options, is_default, chunk_size, created_at, updated_at, connector_id, storage_config) VALUES ('legacy', 's3', '', '', 'SECRET', '', '', 0, '[]', '{}', 0, 0, CURRENT_TIMESTAMP, CURRENT_TIMESTAMP, 'asterdrive.storage.s3', '{}')",
    )
    .await
    .expect("legacy static credential fixture should insert");

    let error = CurrentMigrator::up(&db, Some(1))
        .await
        .expect_err("unmigrated static credentials must block 0.5.1 cleanup");
    assert!(
        error
            .to_string()
            .contains("start the database successfully on AsterDrive 0.5.0")
    );
    assert!(
        sqlite_table_columns(&db, "storage_policies")
            .await
            .iter()
            .any(|column| column == "access_key")
    );
    assert!(sqlite_table_exists(&db, "storage_policy_credentials").await);
    assert_eq!(
        db.query_one_raw(Statement::from_string(
            DbBackend::Sqlite,
            "SELECT access_key FROM storage_policies WHERE name = 'legacy'",
        ))
        .await
        .expect("legacy access key should query")
        .expect("legacy policy should exist")
        .try_get_by_index::<String>(0)
        .expect("legacy access key should decode"),
        "SECRET"
    );
}

/// Verify storage policy legacy cleanup drops empty legacy surface.
#[tokio::test]
async fn storage_policy_legacy_cleanup_drops_empty_legacy_surface() {
    let db = Database::connect("sqlite::memory:")
        .await
        .expect("SQLite migration fixture should connect");
    CurrentMigrator::up(
        &db,
        Some(steps_before_migration(
            REMOVE_STORAGE_POLICY_LEGACY_MIGRATION,
        )),
    )
    .await
    .expect("schema before storage cleanup should apply");
    CurrentMigrator::up(&db, Some(1))
        .await
        .expect("empty legacy stores should be removed");
    for column in [
        "driver_type",
        "endpoint",
        "bucket",
        "access_key",
        "secret_key",
        "base_path",
        "remote_node_id",
        "remote_storage_target_key",
        "options",
    ] {
        assert!(
            !sqlite_table_columns(&db, "storage_policies")
                .await
                .iter()
                .any(|actual| actual == column)
        );
    }
    assert!(!sqlite_table_exists(&db, "storage_policy_credentials").await);
    assert!(!sqlite_table_exists(&db, "storage_connector_application_configs").await);
    let to_compat = steps_before_migration(EXPIRED_STORAGE_COMPAT_MIGRATION)
        - steps_before_migration(REMOVE_STORAGE_POLICY_LEGACY_MIGRATION)
        - 1;
    CurrentMigrator::up(&db, Some(to_compat))
        .await
        .expect("reapplying the current migration set should be idempotent");
}

fn steps_to_roll_back_rename_managed_ingress_profiles() -> u32 {
    steps_to_roll_back_migration(RENAME_MANAGED_INGRESS_PROFILES_MIGRATION)
}

fn steps_to_roll_back_remote_storage_target_max_file_size() -> u32 {
    steps_to_roll_back_migration(DROP_REMOTE_STORAGE_TARGET_MAX_FILE_SIZE_MIGRATION)
}

#[expect(
    clippy::disallowed_methods,
    reason = "legacy migration rollback (`sea_orm_migration::MigratorTrait::down`) predates the Forge database helper adoption; migrate in the owning flow"
)]
async fn roll_back_allow_shared_webdav_locks(
    db: &sea_orm::DatabaseConnection,
) -> Result<(), DbErr> {
    CurrentMigrator::down(db, Some(1)).await
}

async fn insert_resource_lock(
    db: &sea_orm::DatabaseConnection,
    token: &str,
    entity_type: &str,
    entity_id: i64,
) {
    db.execute_raw(Statement::from_sql_and_values(
        DbBackend::Sqlite,
        r#"
        INSERT INTO resource_locks (
            token, entity_type, entity_id, path, owner_id, owner_info,
            timeout_at, shared, deep, created_at
        )
        VALUES (?, ?, ?, ?, NULL, NULL, NULL, 0, 0, datetime('now'))
        "#,
        [
            token.into(),
            entity_type.into(),
            entity_id.into(),
            format!("/locks/{entity_type}/{entity_id}/{token}").into(),
        ],
    ))
    .await
    .expect("resource lock fixture should insert");
}

async fn sqlite_index_exists(db: &DatabaseConnection, index_name: &str) -> bool {
    sqlite_table_index_exists(db, "resource_locks", index_name).await
}

/// Whether an index of `index_name` exists on any SQLite table.
async fn sqlite_index_exists_anywhere(db: &DatabaseConnection, index_name: &str) -> bool {
    db.query_all_raw(Statement::from_sql_and_values(
        DbBackend::Sqlite,
        "SELECT name FROM sqlite_master WHERE type = 'index' AND name = ?",
        [index_name.into()],
    ))
    .await
    .expect("sqlite index lookup should load")
    .into_iter()
    .next()
    .is_some()
}

async fn sqlite_table_index_exists(
    db: &DatabaseConnection,
    table_name: &str,
    index_name: &str,
) -> bool {
    db.query_all_raw(Statement::from_string(
        DbBackend::Sqlite,
        format!("PRAGMA index_list('{table_name}')"),
    ))
    .await
    .expect("sqlite index list should load")
    .into_iter()
    .any(|row| row.try_get_by_index::<String>(1).as_deref() == Ok(index_name))
}

async fn sqlite_index_columns(db: &DatabaseConnection, index_name: &str) -> Vec<String> {
    let mut columns = db
        .query_all_raw(Statement::from_string(
            DbBackend::Sqlite,
            format!("PRAGMA index_info('{index_name}')"),
        ))
        .await
        .expect("sqlite index column metadata should load")
        .into_iter()
        .map(|row| {
            let sequence = row
                .try_get_by_index::<i32>(0)
                .expect("sqlite PRAGMA index_info row should include sequence number");
            let name = row
                .try_get_by_index::<String>(2)
                .expect("sqlite PRAGMA index_info row should include column name");
            (sequence, name)
        })
        .collect::<Vec<_>>();
    columns.sort_by_key(|(sequence, _)| *sequence);
    columns.into_iter().map(|(_, name)| name).collect()
}

async fn mysql_table_index_exists(
    db: &DatabaseConnection,
    table_name: &str,
    index_name: &str,
) -> bool {
    db.query_one_raw(Statement::from_sql_and_values(
        DbBackend::MySql,
        "SELECT 1 FROM information_schema.statistics \
         WHERE table_schema = DATABASE() AND table_name = ? AND index_name = ? LIMIT 1",
        [table_name.into(), index_name.into()],
    ))
    .await
    .expect("mysql index lookup should load")
    .is_some()
}

async fn mysql_table_columns(db: &DatabaseConnection, table_name: &str) -> Vec<String> {
    db.query_all_raw(Statement::from_sql_and_values(
        DbBackend::MySql,
        "SELECT column_name FROM information_schema.columns \
         WHERE table_schema = DATABASE() AND table_name = ? ORDER BY ordinal_position",
        [table_name.into()],
    ))
    .await
    .expect("mysql table column metadata should load")
    .into_iter()
    .map(|row| {
        row.try_get_by_index::<String>(0)
            .expect("mysql column metadata should include the column name")
    })
    .collect()
}

async fn mysql_table_exists(db: &DatabaseConnection, table_name: &str) -> bool {
    db.query_one_raw(Statement::from_sql_and_values(
        DbBackend::MySql,
        "SELECT 1 FROM information_schema.tables \
         WHERE table_schema = DATABASE() AND table_name = ? LIMIT 1",
        [table_name.into()],
    ))
    .await
    .expect("mysql table metadata should load")
    .is_some()
}

async fn mysql_index_columns(
    db: &DatabaseConnection,
    table_name: &str,
    index_name: &str,
) -> Vec<String> {
    db.query_all_raw(Statement::from_sql_and_values(
        DbBackend::MySql,
        "SELECT column_name FROM information_schema.statistics \
         WHERE table_schema = DATABASE() AND table_name = ? AND index_name = ? \
         ORDER BY seq_in_index",
        [table_name.into(), index_name.into()],
    ))
    .await
    .expect("mysql index column metadata should load")
    .into_iter()
    .map(|row| {
        row.try_get_by_index::<String>(0)
            .expect("mysql index metadata should include the column name")
    })
    .collect()
}

async fn sqlite_table_columns(db: &DatabaseConnection, table_name: &str) -> Vec<String> {
    db.query_all_raw(Statement::from_string(
        DbBackend::Sqlite,
        format!("PRAGMA table_info('{table_name}')"),
    ))
    .await
    .expect("sqlite table column list should load")
    .into_iter()
    .map(|row| {
        row.try_get_by_index::<String>(1)
            .expect("sqlite PRAGMA table_info row should include column name")
    })
    .collect()
}

async fn sqlite_table_exists(db: &DatabaseConnection, table_name: &str) -> bool {
    db.query_all_raw(Statement::from_sql_and_values(
        DbBackend::Sqlite,
        "SELECT name FROM sqlite_master WHERE type = 'table' AND name = ?",
        [table_name.into()],
    ))
    .await
    .expect("sqlite table lookup should load")
    .into_iter()
    .next()
    .is_some()
}

async fn sqlite_column_is_not_null(
    db: &DatabaseConnection,
    table_name: &str,
    column_name: &str,
) -> bool {
    db.query_all_raw(Statement::from_string(
        DbBackend::Sqlite,
        format!("PRAGMA table_info('{table_name}')"),
    ))
    .await
    .expect("sqlite table column metadata should load")
    .into_iter()
    .find_map(|row| {
        let name = row
            .try_get_by_index::<String>(1)
            .expect("sqlite PRAGMA table_info row should include column name");
        (name == column_name).then(|| {
            row.try_get_by_index::<i32>(3)
                .expect("sqlite PRAGMA table_info row should include notnull flag")
                != 0
        })
    })
    .unwrap_or(false)
}

/// Verify the forged task runtime schema: once the one-way import has run, Forge's shared tables
/// and indexes exist, the legacy tables are gone, and the task runtime tables carry the shared
/// contract (dedupe key, namespace/name unique index, next-run index).
#[tokio::test]
async fn forge_task_runtime_schema_uses_shared_tables_indexes_and_dedupe_column() {
    let db = setup_historical_schema_before_compat_cleanup().await;

    assert!(sqlite_table_exists(&db, "runtime_leases").await);
    assert!(sqlite_table_exists(&db, "scheduled_tasks").await);
    assert!(
        sqlite_table_columns(&db, "background_tasks")
            .await
            .iter()
            .any(|column| column == "dedupe_key")
    );

    CurrentMigrator::up(&db, None)
        .await
        .expect("the Forge import migrations should apply");

    for legacy in ["runtime_leases", "scheduled_tasks", "background_tasks"] {
        assert!(
            !sqlite_table_exists(&db, legacy).await,
            "the import migration should drop legacy table {legacy}"
        );
    }
    for table in [
        "aster_forge_runtime_leases",
        "aster_forge_scheduled_tasks",
        "aster_forge_tasks",
        "background_task_owners",
    ] {
        assert!(
            sqlite_table_exists(&db, table).await,
            "Forge migration set should create {table}"
        );
    }
    assert!(
        sqlite_table_columns(&db, "aster_forge_tasks")
            .await
            .iter()
            .any(|column| column == "dedupe_key")
    );
    for (table, index) in [
        ("aster_forge_tasks", "idx_aster_forge_tasks_dedupe"),
        (
            "aster_forge_scheduled_tasks",
            "idx_aster_forge_scheduled_tasks_namespace_name",
        ),
        (
            "aster_forge_scheduled_tasks",
            "idx_aster_forge_scheduled_tasks_next_run",
        ),
    ] {
        assert!(
            sqlite_table_index_exists(&db, table, index).await,
            "task runtime index {table}.{index} should exist"
        );
    }
}

/// Verify the pre-import task runtime migrations roll back and reapply as one contract.
#[tokio::test]
#[expect(
    clippy::disallowed_methods,
    reason = "legacy migration rollback (`sea_orm_migration::MigratorTrait::down`) predates the Forge database helper adoption; migrate in the owning flow"
)]
async fn forge_task_runtime_migrations_roll_back_and_reapply_as_one_contract() {
    let db = setup_historical_schema_before_compat_cleanup().await;
    let steps = steps_to_roll_back_migration(RUNTIME_LEASES_MIGRATION);

    CurrentMigrator::down(&db, Some(steps))
        .await
        .expect("Forge task runtime migrations should roll back");
    assert!(!sqlite_table_exists(&db, "runtime_leases").await);
    assert!(!sqlite_table_exists(&db, "scheduled_tasks").await);
    assert!(
        !sqlite_table_columns(&db, "background_tasks")
            .await
            .iter()
            .any(|column| column == "dedupe_key")
    );
    for index in [
        "idx_scheduled_tasks_namespace_name_unique",
        "idx_scheduled_tasks_next_run",
    ] {
        assert!(
            !sqlite_index_exists_anywhere(&db, index).await,
            "rolled back scheduled task index {index} should be gone"
        );
    }

    CurrentMigrator::up(&db, Some(steps))
        .await
        .expect("Forge task runtime migrations should reapply");
    assert!(sqlite_table_exists(&db, "runtime_leases").await);
    assert!(sqlite_table_exists(&db, "scheduled_tasks").await);
    assert!(
        sqlite_table_columns(&db, "background_tasks")
            .await
            .iter()
            .any(|column| column == "dedupe_key")
    );
    assert!(
        sqlite_table_index_exists(
            &db,
            "background_tasks",
            "idx_background_tasks_dedupe_key_unique"
        )
        .await
    );
    for index in [
        "idx_scheduled_tasks_namespace_name_unique",
        "idx_scheduled_tasks_next_run",
    ] {
        assert!(
            sqlite_table_index_exists(&db, "scheduled_tasks", index).await,
            "reapplied scheduled task index {index} should exist"
        );
    }
}

async fn sqlite_column_type_and_default(
    db: &DatabaseConnection,
    table_name: &str,
    column_name: &str,
) -> (String, Option<String>) {
    db.query_all_raw(Statement::from_string(
        DbBackend::Sqlite,
        format!("PRAGMA table_info('{table_name}')"),
    ))
    .await
    .expect("sqlite table column metadata should load")
    .into_iter()
    .find_map(|row| {
        let name = row
            .try_get_by_index::<String>(1)
            .expect("sqlite PRAGMA table_info row should include column name");
        (name == column_name).then(|| {
            (
                row.try_get_by_index::<String>(2)
                    .expect("sqlite PRAGMA table_info row should include column type"),
                row.try_get_by_index::<Option<String>>(4)
                    .expect("sqlite PRAGMA table_info row should include default value"),
            )
        })
    })
    .unwrap_or_else(|| panic!("{table_name}.{column_name} should exist"))
}

fn has_column(columns: &[String], expected: &str) -> bool {
    columns.iter().any(|column| column == expected)
}

/// Verify json text columns are not null in current schema.
#[tokio::test]
async fn json_text_columns_are_not_null_in_current_schema() {
    assert!(
        CurrentMigrator::migrations()
            .iter()
            .any(|migration| migration.name() == ENFORCE_JSON_TEXT_NOT_NULL_MIGRATION),
        "JSON text constraint migration should be registered"
    );

    let db = setup_historical_schema_before_compat_cleanup().await;
    for (table, column) in [
        ("external_auth_providers", "options"),
        ("storage_policy_authorization_flows", "context"),
    ] {
        assert!(
            sqlite_column_is_not_null(&db, table, column).await,
            "{table}.{column} should be NOT NULL"
        );
    }
}

/// Verify the Forge audit table carries every query index after the shared audit contract is in
/// force, and that the one-way import moves legacy rows onto it under `legacy:<id>` keys.
#[tokio::test]
#[expect(
    clippy::disallowed_methods,
    reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
)]
async fn forge_audit_query_indexes_are_present_in_current_schema() {
    assert!(
        CurrentMigrator::migrations()
            .iter()
            .any(|migration| migration.name() == ADD_FORGE_AUDIT_QUERY_INDEXES_MIGRATION),
        "Forge audit query index migration should be registered"
    );

    let db = setup_historical_schema_before_compat_cleanup().await;
    for index in [
        "idx_audit_logs_action_created_user",
        "idx_audit_logs_created_id",
        "idx_audit_logs_user_created_id",
        "idx_audit_logs_action_created_id",
        "idx_audit_logs_entity_type_created_id",
    ] {
        assert!(
            sqlite_table_index_exists(&db, "audit_logs", index).await,
            "pre-adoption audit table should include {index}"
        );
    }
    db.execute_raw(Statement::from_sql_and_values(
        DbBackend::Sqlite,
        "INSERT INTO audit_logs (id, user_id, action, entity_type, ip_address, created_at) VALUES (?, ?, ?, ?, ?, ?)",
        [
            9_001_i64.into(),
            7_i64.into(),
            "file_upload".into(),
            "file".into(),
            "2001:db8::7".into(),
            chrono::Utc::now().into(),
        ],
    ))
    .await
    .expect("legacy audit row should insert");

    CurrentMigrator::up(&db, None)
        .await
        .expect("Forge migrations and the audit import should apply");
    assert!(
        !sqlite_table_exists(&db, "audit_logs").await,
        "the audit import should drop the legacy audit_logs table"
    );
    for index in [
        "idx_aster_forge_audit_logs_idempotency_key",
        "idx_aster_forge_audit_logs_created_at",
        "idx_aster_forge_audit_logs_action",
        "idx_aster_forge_audit_logs_user_id",
        "idx_aster_forge_audit_logs_action_created_user",
        "idx_aster_forge_audit_logs_created_id",
        "idx_aster_forge_audit_logs_user_created_id",
        "idx_aster_forge_audit_logs_action_created_id",
        "idx_aster_forge_audit_logs_entity_type_created_id",
    ] {
        assert!(
            sqlite_table_index_exists(&db, "aster_forge_audit_logs", index).await,
            "current audit schema should include {index}"
        );
    }
    let (ip_type, _) =
        sqlite_column_type_and_default(&db, "aster_forge_audit_logs", "ip_address").await;
    assert_eq!(ip_type.to_ascii_lowercase(), "varchar(128)");
    let (_, user_id_default) =
        sqlite_column_type_and_default(&db, "aster_forge_audit_logs", "user_id").await;
    assert_eq!(user_id_default.as_deref(), Some("0"));
    let preserved = db
        .query_one_raw(Statement::from_string(
            DbBackend::Sqlite,
            "SELECT id, idempotency_key, user_id, ip_address FROM aster_forge_audit_logs WHERE action = 'file_upload'",
        ))
        .await
        .expect("migrated audit row should load")
        .expect("migrated audit row should remain");
    assert_eq!(preserved.try_get_by_index::<i64>(0).unwrap(), 9_001);
    assert_eq!(
        preserved.try_get_by_index::<String>(1).unwrap(),
        "legacy:9001"
    );
    assert_eq!(preserved.try_get_by_index::<i64>(2).unwrap(), 7);
    assert_eq!(
        preserved.try_get_by_index::<String>(3).unwrap(),
        "2001:db8::7"
    );
}

#[tokio::test]
#[expect(
    clippy::disallowed_methods,
    reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
)]
async fn forge_audit_columns_match_shared_contract_and_preserve_rows() {
    assert!(
        CurrentMigrator::migrations()
            .iter()
            .any(|migration| migration.name() == ALIGN_FORGE_AUDIT_CONTRACT_MIGRATION),
        "Forge audit contract migration should be registered"
    );

    let db = Database::connect("sqlite::memory:")
        .await
        .expect("sqlite memory database should connect");
    CurrentMigrator::up(
        &db,
        Some(steps_before_migration(ALIGN_FORGE_AUDIT_CONTRACT_MIGRATION)),
    )
    .await
    .expect("legacy Drive schema should apply");
    db.execute_raw(Statement::from_sql_and_values(
        DbBackend::Sqlite,
        "INSERT INTO audit_logs (user_id, action, entity_type, ip_address, created_at) VALUES (?, ?, ?, ?, ?)",
        [
            7_i64.into(),
            "file_upload".into(),
            "file".into(),
            "2001:db8::7".into(),
            chrono::Utc::now().into(),
        ],
    ))
    .await
    .expect("legacy audit row should insert");

    CurrentMigrator::up(
        &db,
        Some(
            steps_before_migration(IMPORT_SYSTEM_CONFIG_MIGRATION)
                - steps_before_migration(ALIGN_FORGE_AUDIT_CONTRACT_MIGRATION),
        ),
    )
    .await
    .expect("Forge audit contract migrations should apply");
    let (ip_type, _) = sqlite_column_type_and_default(&db, "audit_logs", "ip_address").await;
    assert_eq!(ip_type.to_ascii_lowercase(), "varchar(128)");
    let (_, user_id_default) = sqlite_column_type_and_default(&db, "audit_logs", "user_id").await;
    assert_eq!(user_id_default.as_deref(), Some("0"));
    let preserved = db
        .query_one_raw(Statement::from_string(
            DbBackend::Sqlite,
            "SELECT user_id, ip_address FROM audit_logs WHERE action = 'file_upload'",
        ))
        .await
        .expect("migrated audit row should load")
        .expect("migrated audit row should remain");
    assert_eq!(preserved.try_get_by_index::<i64>(0).unwrap(), 7);
    assert_eq!(
        preserved.try_get_by_index::<String>(1).unwrap(),
        "2001:db8::7"
    );
}

#[tokio::test]
#[expect(
    clippy::disallowed_methods,
    reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
)]
async fn forge_system_config_contract_preserves_rows_and_named_index() {
    let db = Database::connect("sqlite::memory:")
        .await
        .expect("sqlite memory database should connect");
    CurrentMigrator::up(
        &db,
        Some(steps_before_migration(
            ALIGN_FORGE_SYSTEM_CONFIG_CONTRACT_MIGRATION,
        )),
    )
    .await
    .expect("legacy Drive schema should apply");
    db.execute_raw(Statement::from_sql_and_values(
        DbBackend::Sqlite,
        "INSERT INTO system_config (key, value, source, visibility, namespace, category, description, updated_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
        [
            "custom.viewer".into(),
            "enabled".into(),
            "custom".into(),
            "public".into(),
            "drive".into(),
            "custom".into(),
            "custom viewer flag".into(),
            chrono::Utc::now().into(),
        ],
    ))
    .await
    .expect("legacy system-config row should insert");

    CurrentMigrator::up(
        &db,
        Some(
            steps_before_migration(IMPORT_SYSTEM_CONFIG_MIGRATION)
                - steps_before_migration(ALIGN_FORGE_SYSTEM_CONFIG_CONTRACT_MIGRATION),
        ),
    )
    .await
    .expect("Forge system-config contract migration should apply");
    let (namespace_type, _) =
        sqlite_column_type_and_default(&db, "system_config", "namespace").await;
    assert_eq!(namespace_type.to_ascii_lowercase(), "varchar(64)");
    let (description_type, _) =
        sqlite_column_type_and_default(&db, "system_config", "description").await;
    assert_eq!(description_type.to_ascii_lowercase(), "varchar(512)");
    assert!(sqlite_table_index_exists(&db, "system_config", "idx_system_config_key_unique").await);
    assert!(sqlite_table_index_exists(&db, "system_config", "idx_system_config_visibility").await);
    let preserved = db
        .query_one_raw(Statement::from_string(
            DbBackend::Sqlite,
            "SELECT value, visibility, namespace FROM system_config WHERE key = 'custom.viewer'",
        ))
        .await
        .expect("migrated system-config row should load")
        .expect("migrated system-config row should remain");
    assert_eq!(preserved.try_get_by_index::<String>(0).unwrap(), "enabled");
    assert_eq!(preserved.try_get_by_index::<String>(1).unwrap(), "public");
    assert_eq!(preserved.try_get_by_index::<String>(2).unwrap(), "drive");

    CurrentMigrator::up(&db, None)
        .await
        .expect("the system-config import should apply");
    assert!(
        !sqlite_table_exists(&db, "system_config").await,
        "the import should drop the legacy system_config table"
    );
    assert!(
        sqlite_table_index_exists(
            &db,
            "aster_forge_system_config",
            "idx_aster_forge_system_config_key_unique",
        )
        .await
    );
    let imported = db
        .query_one_raw(Statement::from_string(
            DbBackend::Sqlite,
            "SELECT value, visibility, namespace FROM aster_forge_system_config WHERE key = 'custom.viewer'",
        ))
        .await
        .expect("imported system-config row should load")
        .expect("imported system-config row should remain");
    assert_eq!(imported.try_get_by_index::<String>(0).unwrap(), "enabled");
    assert_eq!(imported.try_get_by_index::<String>(1).unwrap(), "public");
    assert_eq!(imported.try_get_by_index::<String>(2).unwrap(), "drive");
}

#[tokio::test]
#[expect(
    clippy::disallowed_methods,
    reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
)]
async fn forge_mail_outbox_contract_preserves_rows_and_named_indexes() {
    let db = Database::connect("sqlite::memory:")
        .await
        .expect("sqlite memory database should connect");
    CurrentMigrator::up(
        &db,
        Some(steps_before_migration(
            ALIGN_FORGE_MAIL_OUTBOX_CONTRACT_MIGRATION,
        )),
    )
    .await
    .expect("legacy Drive schema should apply");
    db.execute_raw(Statement::from_sql_and_values(
        DbBackend::Sqlite,
        "INSERT INTO mail_outbox (template_code, to_address, to_name, payload_json, status, attempt_count, next_attempt_at, created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
        [
            "user_invitation".into(),
            "invitee@example.com".into(),
            "Invitee".into(),
            r#"{"token":"preserved"}"#.into(),
            "retry".into(),
            2_i32.into(),
            chrono::Utc::now().into(),
            chrono::Utc::now().into(),
            chrono::Utc::now().into(),
        ],
    ))
    .await
    .expect("legacy mail-outbox row should insert");

    CurrentMigrator::up(
        &db,
        Some(
            steps_before_migration(IMPORT_SYSTEM_CONFIG_MIGRATION)
                - steps_before_migration(ALIGN_FORGE_MAIL_OUTBOX_CONTRACT_MIGRATION),
        ),
    )
    .await
    .expect("Forge mail-outbox contract migration should apply");
    let (template_code_type, _) =
        sqlite_column_type_and_default(&db, "mail_outbox", "template_code").await;
    assert_eq!(template_code_type.to_ascii_lowercase(), "varchar(64)");
    for index in [
        "idx_mail_outbox_due",
        "idx_mail_outbox_processing",
        "idx_mail_outbox_sent_at",
    ] {
        assert!(sqlite_table_index_exists(&db, "mail_outbox", index).await);
    }
    let preserved = db
        .query_one_raw(Statement::from_string(
            DbBackend::Sqlite,
            "SELECT template_code, to_address, payload_json, status, attempt_count FROM mail_outbox WHERE to_address = 'invitee@example.com'",
        ))
        .await
        .expect("migrated mail-outbox row should load")
        .expect("migrated mail-outbox row should remain");
    assert_eq!(
        preserved.try_get_by_index::<String>(0).unwrap(),
        "user_invitation"
    );
    assert_eq!(
        preserved.try_get_by_index::<String>(1).unwrap(),
        "invitee@example.com"
    );
    assert_eq!(
        preserved.try_get_by_index::<String>(2).unwrap(),
        r#"{"token":"preserved"}"#
    );
    assert_eq!(preserved.try_get_by_index::<String>(3).unwrap(), "retry");
    assert_eq!(preserved.try_get_by_index::<i32>(4).unwrap(), 2);

    CurrentMigrator::up(&db, None)
        .await
        .expect("the mail-outbox import should apply");
    assert!(
        !sqlite_table_exists(&db, "mail_outbox").await,
        "the import should drop the legacy mail_outbox table"
    );
    for index in [
        "idx_aster_forge_mail_outbox_idempotency_key",
        "idx_aster_forge_mail_outbox_due",
        "idx_aster_forge_mail_outbox_processing",
        "idx_aster_forge_mail_outbox_sent_at",
        "idx_aster_forge_mail_outbox_supersede",
    ] {
        assert!(
            sqlite_table_index_exists(&db, "aster_forge_mail_outbox", index).await,
            "current mail-outbox schema should include {index}"
        );
    }
    let imported = db
        .query_one_raw(Statement::from_string(
            DbBackend::Sqlite,
            "SELECT idempotency_key, template_code, to_address, payload_json, status, attempt_count FROM aster_forge_mail_outbox WHERE to_address = 'invitee@example.com'",
        ))
        .await
        .expect("imported mail-outbox row should load")
        .expect("imported mail-outbox row should remain");
    assert_eq!(imported.try_get_by_index::<String>(0).unwrap(), "legacy:1");
    assert_eq!(
        imported.try_get_by_index::<String>(1).unwrap(),
        "user_invitation"
    );
    assert_eq!(
        imported.try_get_by_index::<String>(2).unwrap(),
        "invitee@example.com"
    );
    assert_eq!(
        imported.try_get_by_index::<String>(3).unwrap(),
        r#"{"token":"preserved"}"#
    );
    assert_eq!(imported.try_get_by_index::<String>(4).unwrap(), "retry");
    assert_eq!(imported.try_get_by_index::<i32>(5).unwrap(), 2);
}

/// The Forge import migrations are one-way: after a full run the legacy tables are dropped, the
/// Forge-owned tables are in place, and rolling back into the import sequence is refused.
#[tokio::test]
async fn forge_import_migrations_are_one_way_and_drop_legacy_tables() {
    let db = Database::connect("sqlite::memory:")
        .await
        .expect("sqlite memory database should connect");
    CurrentMigrator::up(&db, None)
        .await
        .expect("fresh migrations should apply");

    for legacy in [
        "audit_logs",
        "background_tasks",
        "external_auth_identities",
        "external_auth_login_flows",
        "external_auth_email_verification_flows",
        "mail_outbox",
        "runtime_leases",
        "scheduled_tasks",
        "system_config",
        "users",
        "user_profiles",
        "user_invitations",
        "user_email_claims",
        "auth_sessions",
    ] {
        assert!(
            !sqlite_table_exists(&db, legacy).await,
            "the Forge import migrations should drop legacy table {legacy}"
        );
    }
    for table in [
        "aster_forge_audit_logs",
        "aster_forge_mail_outbox",
        "aster_forge_runtime_leases",
        "aster_forge_scheduled_tasks",
        "aster_forge_system_config",
        "aster_forge_tasks",
        "aster_forge_auth_accounts",
        "aster_forge_external_auth_identities",
        "account_profiles",
        "auth_session_extras",
        "background_task_owners",
    ] {
        assert!(
            sqlite_table_exists(&db, table).await,
            "current schema should include {table}"
        );
    }

    let manager = aster_drive_migration::SchemaManager::new(&db);
    for migration_name in [
        IMPORT_SYSTEM_CONFIG_MIGRATION,
        DISCARD_RUNTIME_LEASES_MIGRATION,
        IMPORT_SCHEDULED_TASKS_MIGRATION,
        IMPORT_MAIL_OUTBOX_MIGRATION,
        IMPORT_AUDIT_LOGS_MIGRATION,
        IMPORT_BACKGROUND_TASKS_MIGRATION,
        IMPORT_ACCOUNTS_MIGRATION,
        DISCARD_LEGACY_AUTH_STATE_MIGRATION,
        IMPORT_EXTERNAL_IDENTITIES_MIGRATION,
        SESSION_EXTRAS_MIGRATION,
        DROP_USER_INVITATIONS_MIGRATION,
    ] {
        let migration = CurrentMigrator::migrations()
            .into_iter()
            .find(|candidate| candidate.name() == migration_name)
            .unwrap_or_else(|| panic!("{migration_name} should be registered"));
        let error = migration
            .down(&manager)
            .await
            .expect_err("Forge import migrations must refuse rollback");
        assert!(
            error.to_string().contains("restore a pre-upgrade backup")
                || error.to_string().contains("irreversible")
                || error.to_string().contains("one-way"),
            "{migration_name}: unexpected refusal {error}"
        );
    }
}

/// Verify upload session object field migration renames legacy columns.
#[tokio::test]
async fn upload_session_object_field_migration_renames_legacy_columns() {
    assert!(
        CurrentMigrator::migrations()
            .iter()
            .any(|migration| migration.name() == RENAME_UPLOAD_SESSION_OBJECT_FIELDS_MIGRATION),
        "object field rename migration should be registered"
    );

    let db = setup_historical_schema_before_compat_cleanup().await;
    let current_columns = sqlite_table_columns(&db, "upload_sessions").await;
    assert!(has_column(&current_columns, "object_temp_key"));
    assert!(has_column(&current_columns, "object_multipart_id"));
    assert!(!has_column(&current_columns, "s3_temp_key"));
    assert!(!has_column(&current_columns, "s3_multipart_id"));
}

/// Verify mysql remote storage target rename migration round trips indexes.
#[tokio::test]
#[expect(
    clippy::disallowed_methods,
    reason = "legacy migration rollback (`sea_orm_migration::MigratorTrait::down`) predates the Forge database helper adoption; migrate in the owning flow"
)]
async fn mysql_remote_storage_target_rename_migration_round_trips_indexes() {
    let should_run_mysql = std::env::var("ASTER_TEST_DATABASE_BACKEND")
        .ok()
        .map(|value| value.trim().eq_ignore_ascii_case("mysql"))
        .unwrap_or(false);
    if !should_run_mysql {
        eprintln!(
            "skipping MySQL migration index rename coverage; set ASTER_TEST_DATABASE_BACKEND=mysql"
        );
        return;
    }

    assert!(
        CurrentMigrator::migrations()
            .iter()
            .any(|migration| migration.name() == RENAME_MANAGED_INGRESS_PROFILES_MIGRATION),
        "remote storage target rename migration should be registered"
    );

    let database_url = common::mysql_test_database_url().await;
    let db = Database::connect(&database_url)
        .await
        .expect("mysql migration test database should connect");

    CurrentMigrator::up(
        &db,
        Some(steps_before_migration(EXPIRED_STORAGE_COMPAT_MIGRATION)),
    )
    .await
    .expect("current migrations should apply on MySQL");
    assert!(
        mysql_table_index_exists(
            &db,
            "remote_storage_targets",
            "idx_remote_storage_targets_binding_target_key"
        )
        .await,
        "MySQL up should rename the target key index"
    );
    assert!(
        !mysql_table_index_exists(
            &db,
            "remote_storage_targets",
            "idx_remote_storage_targets_binding_default"
        )
        .await,
        "current MySQL schema should remove the obsolete default target index"
    );
    assert!(
        !mysql_table_index_exists(
            &db,
            "remote_storage_targets",
            "idx_managed_ingress_profiles_binding_profile_key"
        )
        .await,
        "MySQL up should remove the old profile key index name"
    );

    CurrentMigrator::down(
        &db,
        Some(steps_to_roll_back_rename_managed_ingress_profiles()),
    )
    .await
    .expect("remote storage target rename migration should roll back on MySQL");
    assert!(
        mysql_table_index_exists(
            &db,
            "managed_ingress_profiles",
            "idx_managed_ingress_profiles_binding_profile_key"
        )
        .await,
        "MySQL down should restore the legacy profile key index"
    );
    assert!(
        mysql_table_index_exists(
            &db,
            "managed_ingress_profiles",
            "idx_managed_ingress_profiles_binding_default"
        )
        .await,
        "MySQL down should restore the legacy default index"
    );
    assert!(
        !mysql_table_index_exists(
            &db,
            "managed_ingress_profiles",
            "idx_remote_storage_targets_binding_target_key"
        )
        .await,
        "MySQL down should remove the remote storage target key index name"
    );
}

/// Verify remote storage target max file size migration removes target level limit.
#[tokio::test]
#[expect(
    clippy::disallowed_methods,
    reason = "legacy migration rollback (`sea_orm_migration::MigratorTrait::down`) predates the Forge database helper adoption; migrate in the owning flow"
)]
async fn remote_storage_target_max_file_size_migration_removes_target_level_limit() {
    assert!(
        CurrentMigrator::migrations().iter().any(
            |migration| migration.name() == DROP_REMOTE_STORAGE_TARGET_MAX_FILE_SIZE_MIGRATION
        ),
        "remote storage target max_file_size drop migration should be registered"
    );

    let db = setup_historical_schema_before_compat_cleanup().await;
    let current_columns = sqlite_table_columns(&db, "remote_storage_targets").await;
    assert!(has_column(&current_columns, "target_key"));
    assert!(
        !has_column(&current_columns, "max_file_size"),
        "current schema should not store target-level max_file_size"
    );

    CurrentMigrator::down(
        &db,
        Some(steps_to_roll_back_remote_storage_target_max_file_size()),
    )
    .await
    .expect("max_file_size drop migration should roll back");
    let rolled_back_columns = sqlite_table_columns(&db, "remote_storage_targets").await;
    assert!(
        has_column(&rolled_back_columns, "max_file_size"),
        "rollback should restore the legacy target-level max_file_size column"
    );

    CurrentMigrator::up(
        &db,
        Some(steps_to_roll_back_remote_storage_target_max_file_size()),
    )
    .await
    .expect("max_file_size drop migration should reapply");
    let reapplied_columns = sqlite_table_columns(&db, "remote_storage_targets").await;
    assert!(
        !has_column(&reapplied_columns, "max_file_size"),
        "reapply should remove target-level max_file_size again"
    );
}

#[tokio::test]
async fn allow_shared_webdav_locks_down_recreates_unique_index_without_duplicates() {
    let db = Database::connect("sqlite::memory:")
        .await
        .expect("sqlite memory database should connect");
    CurrentMigrator::up(
        &db,
        Some(steps_before_migration(ALLOW_SHARED_WEBDAV_LOCKS_MIGRATION) + 1),
    )
    .await
    .expect("shared WebDAV lock schema should apply");
    insert_resource_lock(&db, "urn:uuid:one", "file", 1).await;
    insert_resource_lock(&db, "urn:uuid:two", "file", 2).await;

    roll_back_allow_shared_webdav_locks(&db)
        .await
        .expect("migration should roll back when resource locks are unique");

    let duplicate_insert = db
        .execute_raw(Statement::from_sql_and_values(
            DbBackend::Sqlite,
            r#"
            INSERT INTO resource_locks (
                token, entity_type, entity_id, path, owner_id, owner_info,
                timeout_at, shared, deep, created_at
            )
            VALUES (?, 'file', 1, '/locks/file/1/duplicate', NULL, NULL, NULL, 0, 0, datetime('now'))
            "#,
            ["urn:uuid:duplicate".into()],
        ))
        .await;

    assert!(
        duplicate_insert.is_err(),
        "rollback should restore the unique resource_locks(entity_type, entity_id) index"
    );
}

#[tokio::test]
async fn allow_shared_webdav_locks_down_reports_duplicate_entity_locks() {
    let db = Database::connect("sqlite::memory:")
        .await
        .expect("sqlite memory database should connect");
    CurrentMigrator::up(
        &db,
        Some(steps_before_migration(ALLOW_SHARED_WEBDAV_LOCKS_MIGRATION) + 1),
    )
    .await
    .expect("shared WebDAV lock schema should apply");
    insert_resource_lock(&db, "urn:uuid:one", "file", 1).await;
    insert_resource_lock(&db, "urn:uuid:two", "file", 1).await;

    let error = roll_back_allow_shared_webdav_locks(&db)
        .await
        .expect_err("duplicates should block rollback");
    let DbErr::Migration(message) = error else {
        panic!("expected migration error, got {error:?}");
    };

    assert!(message.contains("cannot recreate unique index idx_resource_locks_entity"));
    assert!(message.contains("file:1 (2 locks)"));
    assert!(
        sqlite_index_exists(&db, "idx_resource_locks_entity").await,
        "failed rollback must not drop idx_resource_locks_entity before duplicate validation"
    );
}

const EXPIRED_STORAGE_COMPAT_MIGRATION: &str = "m20261105_000001_remove_expired_storage_compat";

/// Seed the pre-cleanup schema with a bound upload, a part receipt and a converted encrypted target.
#[expect(
    clippy::disallowed_methods,
    reason = "legacy unprepared SQL (`sea_orm::ConnectionTrait::execute_unprepared`) predates the Forge database helper adoption; migrate in the owning flow"
)]
async fn expired_storage_compat_fixture(db: &DatabaseConnection) {
    CurrentMigrator::up(
        db,
        Some(steps_before_migration(EXPIRED_STORAGE_COMPAT_MIGRATION)),
    )
    .await
    .unwrap();
    for sql in [
        "INSERT INTO users (id, username, email, password_hash, created_at, updated_at) VALUES (61105, 'compat', 'compat@example.test', 'hash', CURRENT_TIMESTAMP, CURRENT_TIMESTAMP)",
        "INSERT INTO upload_sessions (id, user_id, filename, total_size, chunk_size, total_chunks, policy_id, session_kind, placement_profile_id, placement_rule_id, placement_revision, created_at, expires_at, updated_at) VALUES ('compat-upload', 61105, 'bound.bin', 100, 100, 1, 1, 'offset_staging', 10, NULL, 7, CURRENT_TIMESTAMP, CURRENT_TIMESTAMP, CURRENT_TIMESTAMP)",
        "INSERT INTO upload_session_parts (id, upload_id, part_number, etag, size, created_at, updated_at) VALUES (61105, 'compat-upload', 1, 'receipt', 100, CURRENT_TIMESTAMP, CURRENT_TIMESTAMP)",
        "INSERT INTO master_bindings (id, name, master_url, access_key, secret_key, storage_namespace, created_at, updated_at) VALUES (61105, 'binding', 'https://primary.example.test', 'key', 'secret', 'namespace', CURRENT_TIMESTAMP, CURRENT_TIMESTAMP)",
        "INSERT INTO remote_storage_targets (id, master_binding_id, target_key, name, driver_type, endpoint, bucket, access_key, secret_key, base_path, connector_id, connector_config, last_error, created_at, updated_at) VALUES (61105, 61105, 'converted', 'Converted', 'local', '', '', '', '', 'old-prefix', 'asterdrive.storage.local', '{\"format_version\":1,\"connector_id\":\"asterdrive.storage.local\",\"schema_version\":1,\"values\":{\"base_path\":\"old-prefix\"}}', '', CURRENT_TIMESTAMP, CURRENT_TIMESTAMP)",
        "INSERT INTO remote_storage_target_credentials (id, target_id, connector_id, schema_version, ciphertext, created_at, updated_at) VALUES (61105, 61105, 'asterdrive.storage.local', 1, 'encrypted-credential-kept', CURRENT_TIMESTAMP, CURRENT_TIMESTAMP)",
    ] {
        db.execute_unprepared(sql).await.unwrap();
    }
}

/// Verify physical cleanup preserves session parts, connector state and credentials across backends.
#[expect(
    clippy::disallowed_methods,
    reason = "legacy unprepared SQL (`sea_orm::ConnectionTrait::execute_unprepared`) and migration rollback (`sea_orm_migration::MigratorTrait::down`) predates the Forge database/Clock/KeyOrdered adoption; migrate in the owning flow"
)]
async fn assert_expired_storage_compat_cleanup(db: &DatabaseConnection) {
    expired_storage_compat_fixture(db).await;
    let backend = db.get_database_backend();
    let manager = aster_drive_migration::SchemaManager::new(db);
    Migrator::up(db, None).await.unwrap();
    assert!(
        !manager
            .has_table("storage_policy_group_items")
            .await
            .unwrap()
    );
    for column in [
        "driver_type",
        "endpoint",
        "bucket",
        "access_key",
        "secret_key",
        "base_path",
    ] {
        assert!(
            !manager
                .has_column("remote_storage_targets", column)
                .await
                .unwrap()
        );
    }
    let row = db.query_one_raw(Statement::from_string(backend,
        "SELECT placement_profile_id, placement_rule_id, placement_revision FROM upload_sessions WHERE id = 'compat-upload'"))
        .await.unwrap().unwrap();
    assert_eq!(row.try_get_by_index::<i64>(0).unwrap(), 10);
    assert_eq!(row.try_get_by_index::<Option<i64>>(1).unwrap(), None);
    assert_eq!(row.try_get_by_index::<i64>(2).unwrap(), 7);
    let row = db
        .query_one_raw(Statement::from_string(
            backend,
            "SELECT etag FROM upload_session_parts WHERE upload_id = 'compat-upload'",
        ))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(row.try_get_by_index::<String>(0).unwrap(), "receipt");
    let row = db
        .query_one_raw(Statement::from_string(
            backend,
            "SELECT connector_config FROM remote_storage_targets WHERE id = 61105",
        ))
        .await
        .unwrap()
        .unwrap();
    let config: serde_json::Value =
        serde_json::from_str(&row.try_get_by_index::<String>(0).unwrap()).unwrap();
    assert_eq!(config["values"]["base_path"], "old-prefix");
    let credential = db
        .query_one_raw(Statement::from_string(
            backend,
            "SELECT ciphertext FROM remote_storage_target_credentials WHERE target_id = 61105",
        ))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        credential.try_get_by_index::<String>(0).unwrap(),
        "encrypted-credential-kept"
    );
    // An already-applied migration is harmless, and required bindings reject NULL.
    Migrator::up(db, None).await.unwrap();
    for column in ["placement_profile_id", "placement_revision"] {
        assert!(
            db.execute_unprepared(&format!(
                "UPDATE upload_sessions SET {column} = NULL WHERE id = 'compat-upload'"
            ))
            .await
            .is_err()
        );
    }
    if backend == DbBackend::Sqlite {
        for index in [
            "idx_upload_sessions_team_id",
            "idx_upload_sessions_frontend_client",
            "idx_upload_sessions_status_expires_at",
            "idx_upload_sessions_provider_relay_ordering",
            "idx_upload_sessions_folder_status_expires",
        ] {
            assert!(sqlite_table_index_exists(db, "upload_sessions", index).await);
        }
        let violations = db
            .query_all_raw(Statement::from_string(backend, "PRAGMA foreign_key_check"))
            .await
            .unwrap();
        assert!(violations.is_empty());
        let mode = db
            .query_one_raw(Statement::from_string(backend, "PRAGMA foreign_keys"))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(mode.try_get_by_index::<i64>(0).unwrap(), 1);
    }
    let migrations = CurrentMigrator::migrations();
    let cleanup_position = migrations
        .iter()
        .position(|migration| migration.name() == EXPIRED_STORAGE_COMPAT_MIGRATION)
        .unwrap();
    let rollback_steps = u32::try_from(migrations.len() - cleanup_position).unwrap();
    assert!(
        CurrentMigrator::down(db, Some(rollback_steps))
            .await
            .unwrap_err()
            .to_string()
            .contains("irreversible")
    );
}

/// Verify incomplete bindings and plaintext credentials stop upgrade before destructive DDL.
#[expect(
    clippy::disallowed_methods,
    reason = "legacy unprepared SQL (`sea_orm::ConnectionTrait::execute_unprepared`) predates the Forge database helper adoption; migrate in the owning flow"
)]
async fn assert_expired_storage_compat_preflight(db: &DatabaseConnection) {
    expired_storage_compat_fixture(db).await;
    let manager = aster_drive_migration::SchemaManager::new(db);
    for (invalid_sql, repair_sql, expected) in [
        (
            "UPDATE upload_sessions SET placement_profile_id = NULL",
            "UPDATE upload_sessions SET placement_profile_id = 10",
            "pre-placement upload sessions",
        ),
        (
            "UPDATE remote_storage_targets SET connector_id = NULL",
            "UPDATE remote_storage_targets SET connector_id = 'asterdrive.storage.local'",
            "unconverted remote storage targets",
        ),
        (
            "UPDATE remote_storage_targets SET secret_key = 'do-not-discard'",
            "UPDATE remote_storage_targets SET secret_key = ''",
            "plaintext credentials",
        ),
    ] {
        db.execute_unprepared(invalid_sql).await.unwrap();
        let error = Migrator::run(
            db,
            aster_drive_migration::MigrationContext::without_mfa_key(
                aster_drive_migration::system_clock(),
            ),
        )
        .await
        .expect_err("the production migration entry must refuse the invalid rows");
        let detail = error.operator_detail().to_string();
        assert!(detail.contains(expected), "{detail}");
        assert!(
            manager
                .has_table("storage_policy_group_items")
                .await
                .unwrap()
        );
        assert!(
            manager
                .has_column("remote_storage_targets", "driver_type")
                .await
                .unwrap()
        );
        assert!(
            manager
                .has_column("remote_storage_targets", "secret_key")
                .await
                .unwrap()
        );
        db.execute_unprepared(repair_sql).await.unwrap();
    }
    CurrentMigrator::up(db, None).await.unwrap();
}

/// Verify expired storage compat cleanup sqlite.
#[tokio::test]
async fn expired_storage_compat_cleanup_sqlite() {
    assert_expired_storage_compat_cleanup(&Database::connect("sqlite::memory:").await.unwrap())
        .await;
}

/// Verify expired storage compat cleanup postgres.
#[tokio::test]
async fn expired_storage_compat_cleanup_postgres() {
    let db = Database::connect(common::postgres_empty_test_database_url().await)
        .await
        .unwrap();
    assert_expired_storage_compat_cleanup(&db).await;
}

/// Verify expired storage compat cleanup mysql.
#[tokio::test]
async fn expired_storage_compat_cleanup_mysql() {
    let db = Database::connect(common::mysql_empty_test_database_url().await)
        .await
        .unwrap();
    assert_expired_storage_compat_cleanup(&db).await;
}

/// Verify expired storage compat preflight sqlite.
#[tokio::test]
async fn expired_storage_compat_preflight_sqlite() {
    assert_expired_storage_compat_preflight(&Database::connect("sqlite::memory:").await.unwrap())
        .await;
}

/// Verify expired storage compat preflight postgres.
#[tokio::test]
async fn expired_storage_compat_preflight_postgres() {
    let db = Database::connect(common::postgres_empty_test_database_url().await)
        .await
        .unwrap();
    assert_expired_storage_compat_preflight(&db).await;
}

/// Verify expired storage compat preflight mysql.
#[tokio::test]
async fn expired_storage_compat_preflight_mysql() {
    let db = Database::connect(common::mysql_empty_test_database_url().await)
        .await
        .unwrap();
    assert_expired_storage_compat_preflight(&db).await;
}

/// Verify expired storage compat sqlite ddl failure rolls back rebuild and restores foreign keys.
#[tokio::test]
#[expect(
    clippy::disallowed_methods,
    reason = "legacy unprepared SQL (`sea_orm::ConnectionTrait::execute_unprepared`) predates the Forge database helper adoption; migrate in the owning flow"
)]
async fn expired_storage_compat_sqlite_ddl_failure_rolls_back_rebuild_and_restores_foreign_keys() {
    let db = Database::connect("sqlite::memory:").await.unwrap();
    expired_storage_compat_fixture(&db).await;
    db.execute_unprepared("CREATE INDEX test_legacy_endpoint ON remote_storage_targets(endpoint)")
        .await
        .unwrap();
    assert!(CurrentMigrator::up(&db, None).await.is_err());
    let manager = aster_drive_migration::SchemaManager::new(&db);
    assert!(
        manager
            .has_table("storage_policy_group_items")
            .await
            .unwrap()
    );
    assert!(
        manager
            .has_column("remote_storage_targets", "driver_type")
            .await
            .unwrap()
    );
    assert!(
        manager
            .has_column("remote_storage_targets", "endpoint")
            .await
            .unwrap()
    );
    assert!(!sqlite_column_is_not_null(&db, "upload_sessions", "placement_profile_id").await);
    assert!(
        !manager
            .has_table("upload_sessions__placement_required")
            .await
            .unwrap()
    );
    let parts = db
        .query_one_raw(Statement::from_string(
            DbBackend::Sqlite,
            "SELECT COUNT(*) FROM upload_session_parts WHERE upload_id = 'compat-upload'",
        ))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(parts.try_get_by_index::<i64>(0).unwrap(), 1);
    let mode = db
        .query_one_raw(Statement::from_string(
            DbBackend::Sqlite,
            "PRAGMA foreign_keys",
        ))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(mode.try_get_by_index::<i64>(0).unwrap(), 1);
    db.execute_unprepared("DROP INDEX test_legacy_endpoint")
        .await
        .unwrap();
    CurrentMigrator::up(&db, None).await.unwrap();
}

/// Caller-managed transactions must disable SQLite foreign keys before any rebuild begins.
#[tokio::test]
async fn expired_storage_compat_rejects_outer_transaction_with_foreign_keys_enabled() {
    let db = Database::connect("sqlite::memory:").await.unwrap();
    expired_storage_compat_fixture(&db).await;
    let transaction = aster_forge_db::transaction::begin_write(&db).await.unwrap();
    let migration = CurrentMigrator::migrations()
        .into_iter()
        .find(|migration| migration.name() == EXPIRED_STORAGE_COMPAT_MIGRATION)
        .unwrap();
    let error = migration
        .up(&aster_drive_migration::SchemaManager::new(&transaction))
        .await
        .unwrap_err();
    assert!(error.to_string().contains("requires foreign keys disabled"));
    transaction.rollback().await.unwrap();
    assert!(
        aster_drive_migration::SchemaManager::new(&db)
            .has_table("storage_policy_group_items")
            .await
            .unwrap()
    );
    assert!(!sqlite_column_is_not_null(&db, "upload_sessions", "placement_profile_id").await);
}

/// Rebuilds preserve a caller's disabled FK mode instead of unconditionally enabling it.
#[tokio::test]
#[expect(
    clippy::disallowed_methods,
    reason = "legacy unprepared SQL (`sea_orm::ConnectionTrait::execute_unprepared`) predates the Forge database helper adoption; migrate in the owning flow"
)]
async fn expired_storage_compat_preserves_disabled_foreign_key_mode() {
    let db = Database::connect("sqlite::memory:").await.unwrap();
    expired_storage_compat_fixture(&db).await;
    db.execute_unprepared("PRAGMA foreign_keys = OFF")
        .await
        .unwrap();
    CurrentMigrator::up(&db, None).await.unwrap();
    let mode = db
        .query_one_raw(Statement::from_string(
            DbBackend::Sqlite,
            "PRAGMA foreign_keys",
        ))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(mode.try_get_by_index::<i64>(0).unwrap(), 0);
    assert!(sqlite_column_is_not_null(&db, "upload_sessions", "placement_profile_id").await);
    assert!(
        !aster_drive_migration::SchemaManager::new(&db)
            .has_table("storage_policy_group_items")
            .await
            .unwrap()
    );
}

/// Existing orphan rows reject cleanup in both standalone and outer-transaction entry paths.
#[tokio::test]
#[expect(
    clippy::disallowed_methods,
    reason = "legacy unprepared SQL (`sea_orm::ConnectionTrait::execute_unprepared`) predates the Forge database helper adoption; migrate in the owning flow"
)]
async fn expired_storage_compat_foreign_key_violation_keeps_original_schema_and_rows() {
    for outer_transaction in [false, true] {
        let db = Database::connect("sqlite::memory:").await.unwrap();
        expired_storage_compat_fixture(&db).await;
        db.execute_unprepared("PRAGMA foreign_keys = OFF")
            .await
            .unwrap();
        db.execute_unprepared(
            "UPDATE upload_sessions SET user_id = 999999 WHERE id = 'compat-upload'",
        )
        .await
        .unwrap();
        let migration = CurrentMigrator::migrations()
            .into_iter()
            .find(|migration| migration.name() == EXPIRED_STORAGE_COMPAT_MIGRATION)
            .unwrap();
        let error = if outer_transaction {
            let transaction = aster_forge_db::transaction::begin_write(&db).await.unwrap();
            let error = migration
                .up(&aster_drive_migration::SchemaManager::new(&transaction))
                .await
                .unwrap_err();
            transaction.rollback().await.unwrap();
            error
        } else {
            migration
                .up(&aster_drive_migration::SchemaManager::new(&db))
                .await
                .unwrap_err()
        };
        assert!(
            error.to_string().contains("would violate foreign keys"),
            "{error}"
        );
        let manager = aster_drive_migration::SchemaManager::new(&db);
        assert!(
            manager
                .has_table("storage_policy_group_items")
                .await
                .unwrap()
        );
        assert!(
            manager
                .has_column("remote_storage_targets", "secret_key")
                .await
                .unwrap()
        );
        assert!(!sqlite_column_is_not_null(&db, "upload_sessions", "placement_profile_id").await);
        let row = db
            .query_one_raw(Statement::from_string(
                DbBackend::Sqlite,
                "SELECT user_id FROM upload_sessions WHERE id = 'compat-upload'",
            ))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.try_get_by_index::<i64>(0).unwrap(), 999999);
    }
}

/// #787: claimed generations retire from the `(hash, policy_id, backing)`
/// deduplication key. Existing claimed rows become `adoptable = NULL`, live
/// rows `TRUE`; afterwards a live generation may coexist with any number of
/// claimed ones, but two live generations still conflict. Rollback refuses
/// while a key holds more than one row.
#[expect(
    clippy::disallowed_methods,
    reason = "legacy unprepared SQL (`sea_orm::ConnectionTrait::execute_unprepared`) and migration rollback (`sea_orm_migration::MigratorTrait::down`) predates the Forge database/Clock/KeyOrdered adoption; migrate in the owning flow"
)]
async fn assert_retire_claimed_blobs_upgrade_on_backend(db: &DatabaseConnection) {
    CurrentMigrator::up(
        db,
        Some(steps_before_migration(RETIRE_CLAIMED_BLOBS_MIGRATION)),
    )
    .await
    .expect("schema before the dedup key migration should apply");
    let backend = db.get_database_backend();
    db.execute_unprepared(
        "INSERT INTO storage_policies (\
            name, connector_id, storage_config, max_file_size, allowed_types, \
            is_default, chunk_size, created_at, updated_at\
         ) VALUES ('retire-claimed-blobs-policy', 'asterdrive.storage.local', '{}', 0, '[]', \
                   FALSE, 0, '2026-11-30 00:00:00', '2026-11-30 00:00:00')",
    )
    .await
    .expect("storage policy fixture should insert");
    let policy_id: i64 = db
        .query_one_raw(Statement::from_string(
            backend,
            "SELECT id FROM storage_policies WHERE name = 'retire-claimed-blobs-policy'",
        ))
        .await
        .unwrap()
        .expect("policy should exist")
        .try_get_by_index(0)
        .unwrap();
    let insert = |id: i64, hash: &str, ref_count: i32| {
        format!(
            "INSERT INTO file_blobs \
             (id, hash, size, policy_id, storage_path, backing, ref_count, created_at, updated_at) \
             VALUES ({id}, '{hash}', 1, {policy_id}, 'objects/{id}', 'stored', {ref_count}, \
                     '2026-11-30 00:00:00', '2026-11-30 00:00:00')"
        )
    };
    for statement in [
        insert(81130, "live-hash", 1),
        insert(81131, "claimed-hash", -1),
    ] {
        db.execute_unprepared(&statement)
            .await
            .expect("pre-migration blob should insert");
    }

    CurrentMigrator::up(db, Some(1))
        .await
        .expect("dedup key migration should apply");
    let adoptable = |id: i64| async move {
        db.query_one_raw(Statement::from_string(
            backend,
            format!("SELECT adoptable FROM file_blobs WHERE id = {id}"),
        ))
        .await
        .unwrap()
        .expect("blob should remain")
        .try_get_by_index::<Option<bool>>(0)
        .unwrap()
    };
    assert_eq!(adoptable(81130).await, Some(true));
    assert_eq!(adoptable(81131).await, None);

    // A new live generation next to the claimed one is accepted ...
    db.execute_unprepared(&insert(81132, "claimed-hash", 1))
        .await
        .expect("a live generation must coexist with a claimed one");
    // ... but a second live generation of a key still conflicts.
    assert!(
        db.execute_unprepared(&insert(81133, "live-hash", 1))
            .await
            .is_err()
    );

    assert!(
        CurrentMigrator::down(db, Some(1)).await.is_err(),
        "rollback must refuse while a key holds a claimed and a live row"
    );
    db.execute_unprepared("DELETE FROM file_blobs WHERE id = 81131")
        .await
        .unwrap();
    CurrentMigrator::down(db, Some(1))
        .await
        .expect("dedup key migration should roll back");
    let manager = aster_drive_migration::SchemaManager::new(db);
    assert!(!manager.has_column("file_blobs", "adoptable").await.unwrap());

    // MySQL commits each DDL statement, so a failed upgrade can leave the
    // column without the index swap. Rerunning `up` must resume from there.
    db.execute_unprepared("ALTER TABLE file_blobs ADD COLUMN adoptable BOOLEAN NULL DEFAULT TRUE")
        .await
        .expect("partial upgrade fixture should add the column");
    CurrentMigrator::up(db, Some(1))
        .await
        .expect("dedup key migration should resume a partial upgrade");
    assert!(
        manager
            .has_index("file_blobs", RETIRE_CLAIMED_BLOBS_NEW_INDEX)
            .await
            .unwrap()
    );
    assert!(
        !manager
            .has_index("file_blobs", RETIRE_CLAIMED_BLOBS_OLD_INDEX)
            .await
            .unwrap()
    );

    // Likewise a failed rollback can leave the new index already dropped.
    manager
        .drop_index(
            aster_drive_migration::Index::drop()
                .name(RETIRE_CLAIMED_BLOBS_NEW_INDEX)
                .table(aster_drive_migration::Alias::new("file_blobs"))
                .to_owned(),
        )
        .await
        .expect("partial rollback fixture should drop the new index");
    CurrentMigrator::down(db, Some(1))
        .await
        .expect("dedup key migration should resume a partial rollback");
    assert!(!manager.has_column("file_blobs", "adoptable").await.unwrap());
    assert!(
        manager
            .has_index("file_blobs", RETIRE_CLAIMED_BLOBS_OLD_INDEX)
            .await
            .unwrap()
    );

    CurrentMigrator::up(db, Some(1))
        .await
        .expect("dedup key migration should reapply");
}

#[tokio::test]
async fn retire_claimed_blobs_upgrade_round_trips_sqlite() {
    let db = Database::connect("sqlite::memory:").await.unwrap();
    assert_retire_claimed_blobs_upgrade_on_backend(&db).await;
}

#[tokio::test]
async fn retire_claimed_blobs_upgrade_round_trips_postgres() {
    let db = Database::connect(common::postgres_empty_test_database_url().await)
        .await
        .unwrap();
    assert_retire_claimed_blobs_upgrade_on_backend(&db).await;
}

#[tokio::test]
async fn retire_claimed_blobs_upgrade_round_trips_mysql() {
    let db = Database::connect(common::mysql_empty_test_database_url().await)
        .await
        .unwrap();
    assert_retire_claimed_blobs_upgrade_on_backend(&db).await;
}

/// The product migrations before the 20261227 account adoption, run together with Forge's
/// migration sets so the legacy tables and the Forge-owned targets exist side by side.
struct PreAccountAdoptionMigrator;

impl MigratorTrait for PreAccountAdoptionMigrator {
    fn migrations() -> Vec<Box<dyn aster_drive_migration::MigrationTrait>> {
        let count = usize::try_from(steps_before_migration(IMPORT_ACCOUNTS_MIGRATION))
            .expect("migration step count should fit usize");
        let mut migrations = CurrentMigrator::migrations();
        migrations.truncate(count);
        migrations
    }
}

/// The product migrations up to the remote request nonce migration, excluding the later
/// irreversible TOTP factor import.
struct MigratorBeforeTotpImport;

impl MigratorTrait for MigratorBeforeTotpImport {
    fn migrations() -> Vec<Box<dyn aster_drive_migration::MigrationTrait>> {
        let mut migrations = CurrentMigrator::migrations();
        let position = migrations
            .iter()
            .position(|migration| migration.name() == IMPORT_TOTP_MIGRATION)
            .expect("TOTP factor import migration should be registered");
        migrations.truncate(position);
        migrations
    }
}

/// The product migrations before the legacy `user_invitations` table is dropped.
struct MigratorBeforeDropUserInvitations;

impl MigratorTrait for MigratorBeforeDropUserInvitations {
    fn migrations() -> Vec<Box<dyn aster_drive_migration::MigrationTrait>> {
        let mut migrations = CurrentMigrator::migrations();
        let position = migrations
            .iter()
            .position(|migration| migration.name() == DROP_USER_INVITATIONS_MIGRATION)
            .expect("drop user_invitations migration should be registered");
        migrations.truncate(position);
        migrations
    }
}

/// The product migrations before the legacy `user_email_claims` table is dropped.
struct MigratorBeforeDropUserEmailClaims;

impl MigratorTrait for MigratorBeforeDropUserEmailClaims {
    fn migrations() -> Vec<Box<dyn aster_drive_migration::MigrationTrait>> {
        let mut migrations = CurrentMigrator::migrations();
        let position = migrations
            .iter()
            .position(|migration| migration.name() == DROP_USER_EMAIL_CLAIMS_MIGRATION)
            .expect("drop user_email_claims migration should be registered");
        migrations.truncate(position);
        migrations
    }
}

/// Seeds the legacy account/auth rows the 20261227 adoption migrations import, reshape or clear.
async fn seed_legacy_account_adoption_fixture(db: &DatabaseConnection) {
    let now = chrono::DateTime::parse_from_rfc3339("2026-12-27T00:00:00Z")
        .expect("test timestamp should parse")
        .with_timezone(&chrono::Utc);
    let later = now + chrono::Duration::hours(2);
    async fn exec(db: &DatabaseConnection, sql: &str, values: Vec<sea_orm::Value>) {
        db.execute_raw(Statement::from_sql_and_values(
            DbBackend::Sqlite,
            sql,
            values,
        ))
        .await
        .expect("legacy account fixture row should insert");
    }

    for (id, username, email, hash, role, status, verified, pending, used, quota) in [
        (
            101_i64,
            "alice",
            "alice@legacy.example",
            "hash-a",
            "admin",
            "active",
            Some(now),
            Some("pending@legacy.example"),
            5_i64,
            100_i64,
        ),
        (
            102_i64,
            "bobby",
            "bob@legacy.example",
            "hash-b",
            "user",
            "disabled",
            None,
            None,
            0_i64,
            0_i64,
        ),
    ] {
        exec(
            db,
            "INSERT INTO users (id, username, email, password_hash, role, status, session_version, \
             email_verified_at, pending_email, storage_used, storage_quota, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
            vec![
                id.into(),
                username.into(),
                email.into(),
                hash.into(),
                role.into(),
                status.into(),
                3_i64.into(),
                verified.into(),
                pending.into(),
                used.into(),
                quota.into(),
                now.into(),
                now.into(),
            ],
        )
        .await;
    }

    exec(
        db,
        "INSERT INTO user_profiles (user_id, display_name, wopi_user_info, avatar_source, \
         avatar_key, avatar_version, created_at, updated_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
        vec![
            101_i64.into(),
            "Alice Display".into(),
            r#"{"wopi":true}"#.into(),
            "upload".into(),
            "user/101/v2".into(),
            2_i32.into(),
            now.into(),
            now.into(),
        ],
    )
    .await;

    for (hash, status, accepted_user, accepted_at) in [
        (
            "inv-pending",
            "pending",
            None::<i64>,
            None::<chrono::DateTime<chrono::Utc>>,
        ),
        ("inv-accepted", "accepted", Some(102_i64), Some(now)),
        ("inv-revoked", "revoked", None, None),
    ] {
        exec(
            db,
            "INSERT INTO user_invitations (email, token_hash, status, invited_by, accepted_user_id, \
             expires_at, created_at, updated_at, accepted_at, revoked_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
            vec![
                format!("{hash}@legacy.example").into(),
                hash.into(),
                status.into(),
                101_i64.into(),
                accepted_user.into(),
                later.into(),
                now.into(),
                now.into(),
                accepted_at.into(),
                None::<chrono::DateTime<chrono::Utc>>.into(),
            ],
        )
        .await;
    }

    for (hash, consumed_at) in [
        ("verify-unconsumed", None::<chrono::DateTime<chrono::Utc>>),
        ("verify-consumed", Some(now)),
    ] {
        exec(
            db,
            "INSERT INTO contact_verification_tokens (user_id, channel, purpose, target, token_hash, \
             expires_at, consumed_at, created_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
            vec![
                101_i64.into(),
                "email".into(),
                "password_reset".into(),
                "alice@legacy.example".into(),
                hash.into(),
                later.into(),
                consumed_at.into(),
                now.into(),
            ],
        )
        .await;
    }

    for (key_hash, payload) in [
        ("a".repeat(64), "{\"challenge\":\"passkey\"}"),
        ("b".repeat(64), ""),
    ] {
        exec(
            db,
            "INSERT INTO auth_once_states (key_hash, payload, expires_at) VALUES (?, ?, ?)",
            vec![key_hash.into(), payload.into(), later.into()],
        )
        .await;
    }

    exec(
        db,
        "INSERT INTO user_email_claims (user_id, email, kind) VALUES (?, ?, ?)",
        vec![
            102_i64.into(),
            "stale@legacy.example".into(),
            "email".into(),
        ],
    )
    .await;

    exec(
        db,
        "INSERT INTO external_auth_providers (id, key, display_name, provider_kind, protocol, \
         client_id, created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
        vec![
            5_i64.into(),
            "github".into(),
            "GitHub".into(),
            "github".into(),
            "oauth2".into(),
            "client-id".into(),
            now.into(),
            now.into(),
        ],
    )
    .await;
    exec(
        db,
        "INSERT INTO external_auth_identities (id, user_id, provider_id, identity_namespace, \
         subject, email_snapshot, display_name_snapshot, created_at, updated_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
        vec![
            7_i64.into(),
            102_i64.into(),
            5_i64.into(),
            "https://github.com".into(),
            "subject-1".into(),
            "bob@provider.example".into(),
            "Bob Snapshot".into(),
            now.into(),
            now.into(),
        ],
    )
    .await;
}

async fn migration_scalar_i64(db: &DatabaseConnection, sql: &str) -> i64 {
    db.query_one_raw(Statement::from_string(DbBackend::Sqlite, sql))
        .await
        .expect("migration scalar query should run")
        .expect("migration scalar query should return a row")
        .try_get_by_index::<i64>(0)
        .expect("migration scalar query should return an integer")
}

#[tokio::test]
async fn account_adoption_imports_accounts_and_clears_open_auth_state() {
    let db = Database::connect("sqlite::memory:")
        .await
        .expect("SQLite migration fixture should connect");
    aster_forge_db_migration::run_product_migrations::<PreAccountAdoptionMigrator>(
        &db,
        aster_drive_migration::forge_migrations(),
        &aster_drive_migration::database_migration_lock_options(),
        aster_drive_migration::system_clock(),
    )
    .await
    .expect("legacy Drive schema should apply");
    seed_legacy_account_adoption_fixture(&db).await;

    if let Err(error) = Migrator::run(
        &db,
        aster_drive_migration::MigrationContext::without_mfa_key(
            aster_drive_migration::system_clock(),
        ),
    )
    .await
    {
        panic!(
            "account adoption migrations should apply: {}: {}",
            error.kind().as_str(),
            error.operator_detail()
        );
    }

    for legacy in [
        "users",
        "user_profiles",
        "user_invitations",
        "external_auth_identities",
        "external_auth_login_flows",
        "external_auth_email_verification_flows",
        "auth_sessions",
    ] {
        assert!(
            !sqlite_table_exists(&db, legacy).await,
            "account adoption should drop legacy table {legacy}"
        );
    }
    for table in ["account_profiles", "auth_session_extras"] {
        assert!(
            sqlite_table_exists(&db, table).await,
            "account adoption should create {table}"
        );
    }
    for object in [
        "users_search_fts",
        "trg_users_search_fts_ai",
        "trg_users_search_fts_ad",
        "trg_users_search_fts_au",
    ] {
        let count = migration_scalar_i64(
            &db,
            &format!("SELECT COUNT(*) FROM sqlite_master WHERE name = '{object}'"),
        )
        .await;
        assert_eq!(
            count, 0,
            "legacy account search object {object} should be gone"
        );
    }

    let account = db
        .query_one_raw(Statement::from_string(
            DbBackend::Sqlite,
            "SELECT username, email, email_standing, password_hash, status, session_version, \
             must_change_password, pending_email, deleted_at FROM aster_forge_auth_accounts \
             WHERE id = 101",
        ))
        .await
        .expect("imported account should load")
        .expect("account 101 should be imported");
    assert_eq!(account.try_get_by_index::<String>(0).unwrap(), "alice");
    assert_eq!(
        account.try_get_by_index::<String>(1).unwrap(),
        "alice@legacy.example"
    );
    assert_eq!(account.try_get_by_index::<String>(2).unwrap(), "assumed");
    assert_eq!(account.try_get_by_index::<String>(3).unwrap(), "hash-a");
    assert_eq!(account.try_get_by_index::<String>(4).unwrap(), "active");
    assert_eq!(account.try_get_by_index::<i64>(5).unwrap(), 4);
    assert!(!account.try_get_by_index::<bool>(6).unwrap());
    assert!(
        account
            .try_get_by_index::<Option<String>>(7)
            .unwrap()
            .is_none()
    );
    assert!(
        account
            .try_get_by_index::<Option<String>>(8)
            .unwrap()
            .is_none()
    );

    let linked = db
        .query_one_raw(Statement::from_string(
            DbBackend::Sqlite,
            "SELECT email_standing, password_hash, status, session_version \
             FROM aster_forge_auth_accounts WHERE id = 102",
        ))
        .await
        .expect("linked account should load")
        .expect("account 102 should be imported");
    assert_eq!(linked.try_get_by_index::<String>(0).unwrap(), "unchecked");
    assert!(
        linked
            .try_get_by_index::<Option<String>>(1)
            .unwrap()
            .is_none()
    );
    assert_eq!(linked.try_get_by_index::<String>(2).unwrap(), "disabled");
    assert_eq!(linked.try_get_by_index::<i64>(3).unwrap(), 4);

    let profile = db
        .query_one_raw(Statement::from_string(
            DbBackend::Sqlite,
            "SELECT role, storage_used, storage_quota, display_name, wopi_user_info, \
             avatar_source, avatar_key, avatar_version, config FROM account_profiles WHERE id = 101",
        ))
        .await
        .expect("profile should load")
        .expect("profile 101 should exist");
    assert_eq!(profile.try_get_by_index::<String>(0).unwrap(), "admin");
    assert_eq!(profile.try_get_by_index::<i64>(1).unwrap(), 5);
    assert_eq!(profile.try_get_by_index::<i64>(2).unwrap(), 100);
    assert_eq!(
        profile
            .try_get_by_index::<Option<String>>(3)
            .unwrap()
            .as_deref(),
        Some("Alice Display")
    );
    assert_eq!(
        profile
            .try_get_by_index::<Option<String>>(4)
            .unwrap()
            .as_deref(),
        Some(r#"{"wopi":true}"#)
    );
    assert_eq!(profile.try_get_by_index::<String>(5).unwrap(), "upload");
    assert_eq!(
        profile
            .try_get_by_index::<Option<String>>(6)
            .unwrap()
            .as_deref(),
        Some("user/101/v2")
    );
    assert_eq!(profile.try_get_by_index::<i32>(7).unwrap(), 2);
    assert!(
        profile
            .try_get_by_index::<Option<String>>(8)
            .unwrap()
            .is_none()
    );

    assert_eq!(
        migration_scalar_i64(
            &db,
            "SELECT COUNT(*) FROM contact_verification_tokens WHERE token_hash = 'verify-unconsumed'"
        )
        .await,
        0,
        "unconsumed contact token should be cleared"
    );
    assert_eq!(
        migration_scalar_i64(
            &db,
            "SELECT COUNT(*) FROM contact_verification_tokens WHERE token_hash = 'verify-consumed'"
        )
        .await,
        1,
        "consumed contact token should stay"
    );
    assert_eq!(
        migration_scalar_i64(
            &db,
            "SELECT COUNT(*) FROM auth_once_states WHERE payload <> ''"
        )
        .await,
        0,
        "passkey ceremony rows should be cleared"
    );
    assert_eq!(
        migration_scalar_i64(
            &db,
            "SELECT COUNT(*) FROM auth_once_states WHERE payload = ''"
        )
        .await,
        1,
        "internal request nonce row should stay"
    );
    assert!(
        !sqlite_table_exists(&db, "user_email_claims").await,
        "the legacy email-claims table should be gone"
    );
    let imported_identity = db
        .query_one_raw(Statement::from_string(
            DbBackend::Sqlite,
            "SELECT account_id, email_snapshot, display_name_snapshot \
             FROM aster_forge_external_auth_identities WHERE id = 7",
        ))
        .await
        .expect("imported identity should load")
        .expect("identity 7 should be imported");
    assert_eq!(imported_identity.try_get_by_index::<i64>(0).unwrap(), 102);
    assert_eq!(
        imported_identity
            .try_get_by_index::<Option<String>>(1)
            .unwrap()
            .as_deref(),
        Some("bob@provider.example")
    );
    assert_eq!(
        imported_identity
            .try_get_by_index::<Option<String>>(2)
            .unwrap()
            .as_deref(),
        Some("Bob Snapshot")
    );
}

/// The legacy `user_email_claims` table is dropped after the adoption migrations; the adoption
/// no longer rebuilds claims, and the drop leaves an upgraded database current and idempotent.
#[tokio::test]
async fn drop_user_email_claims_migration_drops_table_after_adoption_and_is_idempotent() {
    let names = aster_drive_migration::current_migration_names();
    let claims_position = names
        .iter()
        .position(|name| name == DROP_USER_EMAIL_CLAIMS_MIGRATION)
        .expect("drop user_email_claims migration should be registered");
    assert_eq!(
        claims_position + 1,
        names.len(),
        "the email-claims drop must follow every adoption migration"
    );

    let db = Database::connect("sqlite::memory:")
        .await
        .expect("SQLite migration fixture should connect");
    aster_forge_db_migration::run_product_migrations::<PreAccountAdoptionMigrator>(
        &db,
        aster_drive_migration::forge_migrations(),
        &aster_drive_migration::database_migration_lock_options(),
        aster_drive_migration::system_clock(),
    )
    .await
    .expect("legacy Drive schema should apply");
    seed_legacy_account_adoption_fixture(&db).await;

    aster_forge_db_migration::run_product_migrations::<MigratorBeforeDropUserEmailClaims>(
        &db,
        aster_drive_migration::forge_migrations(),
        &aster_drive_migration::database_migration_lock_options(),
        aster_drive_migration::system_clock(),
    )
    .await
    .expect("adoption migrations before the email-claims drop should apply");
    assert!(
        sqlite_table_exists(&db, "user_email_claims").await,
        "the legacy email-claims table stays until its own drop migration"
    );
    assert_eq!(
        migration_scalar_i64(
            &db,
            "SELECT COUNT(*) FROM user_email_claims WHERE email = 'stale@legacy.example'"
        )
        .await,
        1,
        "the adoption must not rebuild email claims before the drop"
    );

    Migrator::run(
        &db,
        aster_drive_migration::MigrationContext::without_mfa_key(
            aster_drive_migration::system_clock(),
        ),
    )
    .await
    .expect("the email-claims drop should apply");
    assert!(
        !sqlite_table_exists(&db, "user_email_claims").await,
        "the legacy email-claims table should be gone"
    );
    let history = aster_drive_migration::inspect_migration_history(&db)
        .await
        .expect("migrated history should inspect");
    assert_eq!(
        history.track,
        aster_drive_migration::MigrationTrack::Current
    );
    assert!(history.pending_current.is_empty());
    assert_eq!(history.applied, names);

    Migrator::run(
        &db,
        aster_drive_migration::MigrationContext::without_mfa_key(
            aster_drive_migration::system_clock(),
        ),
    )
    .await
    .expect("re-running on an upgraded database should be a no-op");
    assert!(!sqlite_table_exists(&db, "user_email_claims").await);
}

/// The legacy `user_invitations` table is dropped after the adoption migrations and the drop
/// leaves an upgraded database current and idempotent.
#[tokio::test]
async fn drop_user_invitations_migration_drops_table_after_adoption_and_is_idempotent() {
    let names = aster_drive_migration::current_migration_names();
    let drop_position = names
        .iter()
        .position(|name| name == DROP_USER_INVITATIONS_MIGRATION)
        .expect("drop user_invitations migration should be registered");
    let claims_position = names
        .iter()
        .position(|name| name == DROP_USER_EMAIL_CLAIMS_MIGRATION)
        .expect("drop user_email_claims migration should be registered");
    assert!(
        drop_position
            > names
                .iter()
                .position(|name| name == DISCARD_LEGACY_AUTH_STATE_MIGRATION)
                .expect("legacy auth state cleanup should be registered"),
        "the invitation drop must run after the pending-invitation cleanup"
    );
    assert!(
        claims_position > drop_position,
        "the email-claims drop must follow the invitation drop"
    );

    let db = Database::connect("sqlite::memory:")
        .await
        .expect("SQLite migration fixture should connect");
    aster_forge_db_migration::run_product_migrations::<PreAccountAdoptionMigrator>(
        &db,
        aster_drive_migration::forge_migrations(),
        &aster_drive_migration::database_migration_lock_options(),
        aster_drive_migration::system_clock(),
    )
    .await
    .expect("legacy Drive schema should apply");
    seed_legacy_account_adoption_fixture(&db).await;

    aster_forge_db_migration::run_product_migrations::<MigratorBeforeDropUserInvitations>(
        &db,
        aster_drive_migration::forge_migrations(),
        &aster_drive_migration::database_migration_lock_options(),
        aster_drive_migration::system_clock(),
    )
    .await
    .expect("adoption migrations before the invitation drop should apply");
    assert!(
        sqlite_table_exists(&db, "user_invitations").await,
        "the legacy invitation table stays until its own drop migration"
    );
    assert_eq!(
        migration_scalar_i64(
            &db,
            "SELECT COUNT(*) FROM user_invitations WHERE token_hash = 'inv-pending'"
        )
        .await,
        0,
        "pending invitation should be cleared before the table is dropped"
    );
    assert_eq!(
        migration_scalar_i64(
            &db,
            "SELECT COUNT(*) FROM user_invitations \
             WHERE token_hash IN ('inv-accepted', 'inv-revoked')"
        )
        .await,
        2,
        "historical invitation rows stay until the drop migration"
    );

    Migrator::run(
        &db,
        aster_drive_migration::MigrationContext::without_mfa_key(
            aster_drive_migration::system_clock(),
        ),
    )
    .await
    .expect("the invitation drop should apply");
    assert!(
        !sqlite_table_exists(&db, "user_invitations").await,
        "the legacy invitation table and its historical rows should be gone"
    );
    let history = aster_drive_migration::inspect_migration_history(&db)
        .await
        .expect("migrated history should inspect");
    assert_eq!(
        history.track,
        aster_drive_migration::MigrationTrack::Current
    );
    assert!(history.pending_current.is_empty());
    assert_eq!(history.applied, names);

    Migrator::run(
        &db,
        aster_drive_migration::MigrationContext::without_mfa_key(
            aster_drive_migration::system_clock(),
        ),
    )
    .await
    .expect("re-running on an upgraded database should be a no-op");
    assert!(!sqlite_table_exists(&db, "user_invitations").await);
}

/// The remote request nonce table is registered, starts empty, and is reversible.
#[tokio::test]
#[expect(
    clippy::disallowed_methods,
    reason = "legacy migration rollback (`sea_orm_migration::MigratorTrait::down`) predates the Forge database helper adoption; migrate in the owning flow"
)]
async fn remote_request_nonces_migration_is_registered_and_reversible() {
    let migrations = MigratorBeforeTotpImport::migrations();
    let position = migrations
        .iter()
        .position(|migration| migration.name() == REMOTE_REQUEST_NONCES_MIGRATION)
        .expect("remote request nonce migration should be registered");
    let rollback_steps = u32::try_from(migrations.len() - position)
        .expect("migration rollback step count should fit u32");

    let db = Database::connect("sqlite::memory:")
        .await
        .expect("sqlite memory database should connect");
    aster_forge_db_migration::run_product_migrations::<MigratorBeforeTotpImport>(
        &db,
        aster_drive_migration::forge_migrations(),
        &aster_drive_migration::database_migration_lock_options(),
        aster_drive_migration::system_clock(),
    )
    .await
    .expect("fresh migrations before the TOTP import should apply");
    assert!(sqlite_table_exists(&db, "remote_request_nonces").await);
    let columns = sqlite_table_columns(&db, "remote_request_nonces").await;
    for expected in ["key_hash", "expires_at"] {
        assert!(
            has_column(&columns, expected),
            "remote_request_nonces should include {expected}"
        );
    }
    assert_eq!(columns.len(), 2, "unexpected extra columns: {columns:?}");
    assert!(
        sqlite_table_index_exists(
            &db,
            "remote_request_nonces",
            "idx_remote_request_nonces_expires_at"
        )
        .await
    );
    assert_eq!(
        migration_scalar_i64(&db, "SELECT COUNT(*) FROM remote_request_nonces").await,
        0,
        "the new table starts empty"
    );

    // A leftover nonce row in the legacy table is not moved: nonces are short-lived.
    db.execute_raw(Statement::from_string(
        DbBackend::Sqlite,
        "INSERT INTO auth_once_states (key_hash, payload, expires_at) \
         VALUES ('cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc', '', \
                 '2099-01-01 00:00:00')"
            .to_owned(),
    ))
    .await
    .expect("legacy nonce fixture should insert");

    CurrentMigrator::down(&db, Some(rollback_steps))
        .await
        .expect("remote request nonce migration should roll back");
    assert!(!sqlite_table_exists(&db, "remote_request_nonces").await);

    aster_forge_db_migration::run_product_migrations::<MigratorBeforeTotpImport>(
        &db,
        aster_drive_migration::forge_migrations(),
        &aster_drive_migration::database_migration_lock_options(),
        aster_drive_migration::system_clock(),
    )
    .await
    .expect("remote request nonce migration should reapply");
    assert!(sqlite_table_exists(&db, "remote_request_nonces").await);
    assert_eq!(
        migration_scalar_i64(&db, "SELECT COUNT(*) FROM remote_request_nonces").await,
        0,
        "reapplying the migration moves no legacy nonce rows"
    );
    assert_eq!(
        migration_scalar_i64(
            &db,
            "SELECT COUNT(*) FROM auth_once_states WHERE payload = ''"
        )
        .await,
        1,
        "the legacy nonce row stays untouched in auth_once_states"
    );
}
