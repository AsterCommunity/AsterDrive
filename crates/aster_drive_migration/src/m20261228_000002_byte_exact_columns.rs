//! Make compared opaque tokens, keys, public ids and hex hashes byte-exact on MySQL
//! (`utf8mb4_0900_bin`), matching SQLite and PostgreSQL equality. Also move the case-sensitive
//! `entity_properties` identity columns off (`utf8mb4_bin`, which pads trailing spaces) onto
//! `utf8mb4_0900_bin`.

#![expect(
    clippy::disallowed_methods,
    reason = "shipped migration: MySQL entity_properties needs raw DDL for dropping the old generated collation projections and rebuilding its unique index"
)]

use aster_forge_db_migration::{ByteExactColumns, drop_index_if_exists};
use sea_orm_migration::prelude::*;
use sea_orm_migration::sea_orm::DatabaseBackend;

#[derive(DeriveMigrationName)]
pub struct Migration;

const ENTITY_PROPERTIES_UNIQUE_INDEX: &str = "idx_entity_properties_unique";

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let backend = manager.get_database_backend();
        if backend == DatabaseBackend::MySql {
            normalize_entity_properties(manager).await?;
        }
        ByteExactColumns::new()
            .table("shares", &["token"])
            .table("resource_locks", &["token"])
            .table("passkeys", &["credential_id"])
            .table("managed_followers", &["access_key"])
            .table("master_bindings", &["access_key", "storage_namespace"])
            .table("remote_storage_targets", &["target_key"])
            .table("file_revisions", &["public_id", "content_sha256"])
            .table("file_revision_histories", &["public_id"])
            .table("file_revision_properties", &["namespace", "name"])
            .table(
                "file_create_idempotencies",
                &["key_hash", "request_fingerprint", "workspace_kind"],
            )
            .table("file_blobs", &["hash"])
            .table("blob_media_metadata", &["blob_hash"])
            .table(
                "follower_enrollment_sessions",
                &["token_hash", "ack_token_hash"],
            )
            .table("contact_verification_tokens", &["token_hash"])
            .table("auth_once_states", &["key_hash"])
            .table("remote_request_nonces", &["key_hash"])
            .table("storage_policy_authorization_flows", &["state_hash"])
            .table("storage_migration_checkpoints", &["plan_hash"])
            .table("wopi_sessions", &["token_hash", "app_key"])
            .table("mfa_recovery_codes", &["code_hash"])
            .table("mfa_email_codes", &["code_hash"])
            .table(
                "mfa_login_flows",
                &["flow_token_hash", "browser_binding_hash"],
            )
            .table("mfa_totp_setup_flows", &["flow_token_hash"])
            .table("external_auth_providers", &["key"])
            .table("tags", &["normalized_name"])
            .table("user_email_claims", &["email"])
            .table("webdav_accounts", &["username"])
            .table(
                "workspace_activities",
                &["event_id", "operation_id", "entity_type"],
            )
            .table("task_resource_publications", &["entry_key"])
            .prepare(manager)
            .await?
            .apply(manager)
            .await?;
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let backend = manager.get_database_backend();
        if backend == DatabaseBackend::MySql {
            let db = manager.get_connection();
            db.execute_unprepared(
                "ALTER TABLE tags MODIFY COLUMN normalized_name varchar(64) \
                 CHARACTER SET utf8mb4 COLLATE utf8mb4_0900_ai_ci NOT NULL",
            )
            .await?;
            restore_entity_properties(manager).await?;
        }
        Ok(())
    }
}

async fn normalize_entity_properties(manager: &SchemaManager<'_>) -> Result<(), DbErr> {
    let db = manager.get_connection();
    drop_index_if_exists(db, "entity_properties", ENTITY_PROPERTIES_UNIQUE_INDEX).await?;
    for column in ["namespace_case_key", "name_case_key"] {
        if manager.has_column("entity_properties", column).await? {
            db.execute_unprepared(&format!(
                "ALTER TABLE entity_properties DROP COLUMN {column}"
            ))
            .await?;
        }
    }
    db.execute_unprepared(
        "ALTER TABLE entity_properties \
         MODIFY COLUMN namespace varchar(256) CHARACTER SET utf8mb4 \
             COLLATE utf8mb4_0900_bin NOT NULL DEFAULT '', \
         MODIFY COLUMN name varchar(255) CHARACTER SET utf8mb4 \
             COLLATE utf8mb4_0900_bin NOT NULL",
    )
    .await?;
    manager
        .create_index(
            Index::create()
                .name(ENTITY_PROPERTIES_UNIQUE_INDEX)
                .table(EntityProperties::Table)
                .col(EntityProperties::EntityType)
                .col(EntityProperties::EntityId)
                .col(EntityProperties::Namespace)
                .col(EntityProperties::Name)
                .unique()
                .to_owned(),
        )
        .await
}

async fn restore_entity_properties(manager: &SchemaManager<'_>) -> Result<(), DbErr> {
    let db = manager.get_connection();
    drop_index_if_exists(db, "entity_properties", ENTITY_PROPERTIES_UNIQUE_INDEX).await?;
    db.execute_unprepared(
        "ALTER TABLE entity_properties \
         MODIFY COLUMN namespace varchar(256) CHARACTER SET utf8mb4 \
             COLLATE utf8mb4_0900_ai_ci NOT NULL DEFAULT '', \
         MODIFY COLUMN name varchar(255) CHARACTER SET utf8mb4 \
             COLLATE utf8mb4_0900_ai_ci NOT NULL, \
         ADD COLUMN namespace_case_key VARCHAR(256) CHARACTER SET utf8mb4 \
             COLLATE utf8mb4_bin GENERATED ALWAYS AS (namespace) VIRTUAL, \
         ADD COLUMN name_case_key VARCHAR(255) CHARACTER SET utf8mb4 \
             COLLATE utf8mb4_bin GENERATED ALWAYS AS (name) VIRTUAL, \
         ADD UNIQUE INDEX idx_entity_properties_unique \
             (entity_type, entity_id, namespace_case_key, name_case_key)",
    )
    .await?;
    Ok(())
}

#[derive(DeriveIden)]
enum EntityProperties {
    Table,
    EntityType,
    EntityId,
    Namespace,
    Name,
}
