//! 集成测试：检查 migration 建出的表列与 SeaORM entity 映射没有漂移。
//!
//! The table set itself is compared in both directions: for every product entity the
//! columns of the table the migrations create equal the columns the entity maps, and the
//! set of tables the migrations create equals the known table surface — every mapped entity,
//! the product tables that exist only in migrations, the Forge-owned tables whose schemas
//! Forge's own tests cover, and the migration bookkeeping tables. A migration that drifted
//! from its entity, an entity without its migration, and a migration table outside the known
//! surface fail here with both sides named, instead of at the first CLI database migration
//! run or runtime query.
//!
//! Scope: every entity listed here. The product entity list mirrors the surface
//! `src/cli/commands/database_migration/plan/tests.rs` pins to `PRODUCT_TABLE_ORDER`; the
//! Forge tables come from `forge_migrations().tables()`, the same set that feeds the copy
//! plan. Entities whose tables the Forge adoption migrations drop (`users`, `user_profiles`,
//! `auth_sessions`, the legacy `external_auth_identity`, `external_auth_login_flow` and
//! `external_auth_email_verification_flow` tables, `audit_logs`) are not part of the migrated
//! schema: `aster_forge_db`'s entity modules were retired with their tables. The legacy
//! `external_auth_email_verification_flow` entity still maps the dropped table for the source
//! that has not moved to Forge's external auth store yet and is excluded here for the same
//! reason.

use crate::common;

use std::collections::BTreeSet;

use aster_drive_model::entities::{
    admin_content_access, auth_once_state, background_task_owner, blob_media_metadata,
    contact_verification_token, entity_property, external_auth_provider, file, file_blob,
    file_create_idempotency, file_revision, file_revision_history, file_revision_property, folder,
    folder_tree_operation_member, follower_enrollment_session, managed_follower, master_binding,
    mfa_attempt_budget, mfa_email_code, mfa_factor, mfa_login_flow, mfa_recovery_code,
    mfa_totp_setup_flow, mfa_totp_used_step, passkey, remote_storage_target,
    remote_storage_target_credential, remote_tunnel_owner, resource_lock, resource_lock_namespace,
    share, storage_migration_checkpoint, storage_policy, storage_policy_authorization_flow,
    storage_policy_connector_credential, storage_policy_group, storage_policy_group_rule,
    storage_policy_group_rule_target, tag, task_resource_publication, team, team_member,
    upload_session, upload_session_part, user_email_claim, user_invitation, webdav_account,
    wopi_session, workspace_activity,
};
use sea_orm::{
    ConnectionTrait, DatabaseConnection, DbBackend, EntityName, EntityTrait, IdenStatic, Iterable,
    Statement,
};

#[derive(Debug)]
struct EntitySchema {
    table_name: &'static str,
    columns: BTreeSet<&'static str>,
}

macro_rules! entity_schema {
    ($entity:path) => {{
        type Entity = $entity;
        EntitySchema {
            table_name: Entity::default().table_name(),
            columns: <Entity as EntityTrait>::Column::iter()
                .map(|column| column.as_str())
                .collect(),
        }
    }};
}

/// The SeaORM entities mapped onto the migrated schema.
///
/// FIXME: ⚠️ Adding an entity here also needs it in `PRODUCT_TABLE_ORDER`
/// (`src/cli/commands/database_migration/plan.rs`, asserted by `plan/tests.rs`), so the copy
/// plan and this drift check keep covering the same entity surface.
fn mapped_entity_schemas() -> Vec<EntitySchema> {
    vec![
        entity_schema!(admin_content_access::Entity),
        entity_schema!(auth_once_state::Entity),
        entity_schema!(background_task_owner::Entity),
        entity_schema!(blob_media_metadata::Entity),
        entity_schema!(contact_verification_token::Entity),
        entity_schema!(entity_property::Entity),
        entity_schema!(external_auth_provider::Entity),
        entity_schema!(file::Entity),
        entity_schema!(file_blob::Entity),
        entity_schema!(file_create_idempotency::Entity),
        entity_schema!(file_revision::Entity),
        entity_schema!(file_revision_history::Entity),
        entity_schema!(file_revision_property::Entity),
        entity_schema!(folder::Entity),
        entity_schema!(folder_tree_operation_member::Entity),
        entity_schema!(follower_enrollment_session::Entity),
        entity_schema!(managed_follower::Entity),
        entity_schema!(remote_storage_target::Entity),
        entity_schema!(remote_storage_target_credential::Entity),
        entity_schema!(remote_tunnel_owner::Entity),
        entity_schema!(master_binding::Entity),
        entity_schema!(mfa_attempt_budget::Entity),
        entity_schema!(mfa_email_code::Entity),
        entity_schema!(mfa_factor::Entity),
        entity_schema!(mfa_login_flow::Entity),
        entity_schema!(mfa_recovery_code::Entity),
        entity_schema!(mfa_totp_setup_flow::Entity),
        entity_schema!(mfa_totp_used_step::Entity),
        entity_schema!(passkey::Entity),
        entity_schema!(resource_lock::Entity),
        entity_schema!(resource_lock_namespace::Entity),
        entity_schema!(share::Entity),
        entity_schema!(storage_migration_checkpoint::Entity),
        entity_schema!(storage_policy::Entity),
        entity_schema!(storage_policy_authorization_flow::Entity),
        entity_schema!(storage_policy_connector_credential::Entity),
        entity_schema!(storage_policy_group::Entity),
        entity_schema!(storage_policy_group_rule::Entity),
        entity_schema!(storage_policy_group_rule_target::Entity),
        entity_schema!(tag::Entity),
        entity_schema!(task_resource_publication::Entity),
        entity_schema!(team::Entity),
        entity_schema!(team_member::Entity),
        entity_schema!(upload_session::Entity),
        entity_schema!(upload_session_part::Entity),
        entity_schema!(user_email_claim::Entity),
        entity_schema!(user_invitation::Entity),
        entity_schema!(webdav_account::Entity),
        entity_schema!(wopi_session::Entity),
        entity_schema!(workspace_activity::Entity),
    ]
}

/// Product tables the migrations create without a SeaORM entity in the model crate: the
/// reshaped account profile table (`m20261227_000001_import_accounts`) and the per-session
/// extras beside Forge's session table (`m20261227_000004_session_extras`). The copy plan
/// lists them as migration-only tables as well.
const MIGRATION_ONLY_PRODUCT_TABLES: [&str; 2] = ["account_profiles", "auth_session_extras"];

async fn database_columns(
    db: &DatabaseConnection,
    table_name: &str,
) -> Result<BTreeSet<String>, sea_orm::DbErr> {
    let backend = db.get_database_backend();
    let rows = match backend {
        DbBackend::Sqlite => {
            let table_name = quote_sqlite_identifier(table_name);
            db.query_all_raw(Statement::from_string(
                backend,
                format!("PRAGMA table_info({table_name})"),
            ))
            .await?
        }
        DbBackend::Postgres => {
            let table_name = sql_string_literal(table_name);
            db.query_all_raw(Statement::from_string(
                backend,
                format!(
                    "SELECT column_name \
                     FROM information_schema.columns \
                     WHERE table_schema = 'public' AND table_name = {table_name} \
                     ORDER BY ordinal_position"
                ),
            ))
            .await?
        }
        DbBackend::MySql => {
            let table_name = sql_string_literal(table_name);
            db.query_all_raw(Statement::from_string(
                backend,
                format!(
                    "SELECT column_name \
                     FROM information_schema.columns \
                     WHERE table_schema = DATABASE() AND table_name = {table_name} \
                     ORDER BY ordinal_position"
                ),
            ))
            .await?
        }
        other => panic!("unsupported test database backend for schema drift check: {other:?}"),
    };

    let column_index = if backend == DbBackend::Sqlite { 1 } else { 0 };
    rows.into_iter()
        .map(|row| row.try_get_by_index::<String>(column_index))
        .collect()
}

async fn database_tables(db: &DatabaseConnection) -> Result<BTreeSet<String>, sea_orm::DbErr> {
    let backend = db.get_database_backend();
    let sql = match backend {
        DbBackend::Sqlite => {
            "SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%'"
                .to_owned()
        }
        DbBackend::Postgres => {
            "SELECT table_name FROM information_schema.tables WHERE table_schema = 'public'"
                .to_owned()
        }
        DbBackend::MySql => "SELECT table_name FROM information_schema.tables \
                             WHERE table_schema = DATABASE()"
            .to_owned(),
        other => panic!("unsupported test database backend for schema drift check: {other:?}"),
    };
    let rows = db
        .query_all_raw(Statement::from_string(backend, sql))
        .await?;
    rows.into_iter()
        .map(|row| row.try_get_by_index::<String>(0))
        .collect()
}

fn quote_sqlite_identifier(identifier: &str) -> String {
    format!("\"{}\"", identifier.replace('"', "\"\""))
}

fn sql_string_literal(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

fn format_set<T>(values: T) -> String
where
    T: IntoIterator,
    T::Item: std::fmt::Display,
{
    values
        .into_iter()
        .map(|value| value.to_string())
        .collect::<Vec<_>>()
        .join(", ")
}

fn expected_database_only_columns(backend: DbBackend, table_name: &str) -> BTreeSet<&'static str> {
    match (backend, table_name) {
        // MySQL's default text collation is case-insensitive. These generated
        // projections let the database enforce byte-sensitive XML property
        // identity; SeaORM and database-migrate select only business columns.
        (DbBackend::MySql, "entity_properties") => ["namespace_case_key", "name_case_key"]
            .into_iter()
            .collect(),
        _ => BTreeSet::new(),
    }
}

#[actix_web::test]
async fn test_entity_columns_match_migrated_database_schema() {
    let state = common::setup().await;
    let db = state.writer_db();
    let mut mismatches = Vec::new();

    for entity in mapped_entity_schemas() {
        let actual = database_columns(db, entity.table_name)
            .await
            .unwrap_or_else(|err| panic!("failed to inspect table {}: {err}", entity.table_name));
        let mut expected = entity
            .columns
            .iter()
            .map(|column| (*column).to_string())
            .collect::<BTreeSet<_>>();
        expected.extend(
            expected_database_only_columns(db.get_database_backend(), entity.table_name)
                .into_iter()
                .map(str::to_string),
        );

        if actual != expected {
            let missing = expected.difference(&actual).collect::<Vec<_>>();
            let extra = actual.difference(&expected).collect::<Vec<_>>();
            mismatches.push(format!(
                "{}: missing=[{}], extra=[{}]",
                entity.table_name,
                format_set(missing),
                format_set(extra)
            ));
        }
    }

    assert!(
        mismatches.is_empty(),
        "migration/entity schema drift detected:\n{}",
        mismatches.join("\n")
    );

    // The table set itself is compared in both directions: a migration that creates a
    // table outside the known surface, or a known table the migrations never create, fails
    // here instead of at the first CLI database migration run.
    let mut expected_tables: BTreeSet<String> = mapped_entity_schemas()
        .into_iter()
        .map(|entity| entity.table_name.to_string())
        .collect();
    expected_tables.extend(
        MIGRATION_ONLY_PRODUCT_TABLES
            .into_iter()
            .map(str::to_string),
    );
    let forge_tables = aster_drive_migration::forge_migrations()
        .tables()
        .expect("Forge migration sets should assemble");
    expected_tables.extend(forge_tables.into_iter().map(str::to_string));
    expected_tables.extend(known_migration_artifact_tables(db.get_database_backend()));

    let actual_tables = database_tables(db)
        .await
        .unwrap_or_else(|err| panic!("failed to list the migrated tables: {err}"));
    let missing = expected_tables
        .difference(&actual_tables)
        .collect::<Vec<_>>();
    let unexpected = actual_tables
        .difference(&expected_tables)
        .collect::<Vec<_>>();
    assert!(
        missing.is_empty() && unexpected.is_empty(),
        "the migrated table set and the known table surface diverged: \
         missing=[{}], unexpected=[{}]",
        format_set(missing),
        format_set(unexpected)
    );
}

/// Tables a released migration legitimately leaves behind: the product and Forge migration
/// history tables the runs write on every backend, and on SQLite the FTS5 virtual tables of the
/// entity name search indexes plus their shadow tables (derived from the search table
/// constants, never hardcoded). A genuinely orphaned table still fails the assertion.
fn known_migration_artifact_tables(backend: DbBackend) -> BTreeSet<String> {
    let mut known: BTreeSet<String> = [
        "seaql_migrations".to_owned(),
        aster_forge_db_migration::FORGE_MIGRATION_TABLE.to_owned(),
    ]
    .into_iter()
    .collect();

    // FTS5 lists the virtual table itself plus one shadow table per suffix in
    // sqlite_master as type='table'; the objects exist on SQLite only.
    // `m20261227_000001_import_accounts` drops the legacy `users_search_fts` table (with its
    // shadow tables and triggers) together with `users`, so it is not part of the migrated
    // schema even though `SQLITE_SEARCH_VIRTUAL_TABLES` still lists it.
    const ACCOUNT_IMPORT_DROPPED_SEARCH_TABLE: &str = "users_search_fts";
    if backend == DbBackend::Sqlite {
        for base in aster_drive::db::sqlite_search::SQLITE_SEARCH_VIRTUAL_TABLES {
            if *base == ACCOUNT_IMPORT_DROPPED_SEARCH_TABLE {
                continue;
            }
            known.insert((*base).to_owned());
            for suffix in ["_config", "_content", "_data", "_docsize", "_idx"] {
                known.insert(format!("{base}{suffix}"));
            }
        }
    }
    known
}
