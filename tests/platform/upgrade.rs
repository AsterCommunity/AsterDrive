//! Upgrading a database of the last release before the AsterForge adoption: the infrastructure
//! rows move into Forge's tables, every account gets a public id, and every session ends.

use crate::common;

use aster_drive_model::entities::{auth_session, user};
use chrono::{DateTime, Duration, Utc};
use sea_orm::sea_query::{Alias, Query};
use sea_orm::{
    ColumnTrait, ConnectionTrait, Database, DatabaseConnection, DbBackend, EntityTrait,
    QueryFilter, QuerySelect, Statement,
};

const LEGACY_TASK_NAME: &str = "upgrade_fixture";
const ACCOUNTS: [&str; 2] = ["upgrade-alice", "upgrade-bob"];

fn fixed_time() -> DateTime<Utc> {
    DateTime::parse_from_rfc3339("2026-11-20T08:00:00Z")
        .unwrap()
        .with_timezone(&Utc)
}

async fn insert(
    db: &DatabaseConnection,
    table: &str,
    columns: &[&str],
    values: Vec<sea_orm::Value>,
) {
    db.execute(
        &Query::insert()
            .into_table(Alias::new(table))
            .columns(columns.iter().map(|column| Alias::new(*column)))
            .values_panic(values.into_iter().map(Into::into))
            .to_owned(),
    )
    .await
    .unwrap_or_else(|error| panic!("legacy {table} row should insert: {error}"));
}

/// The pre-adoption schema with one row of each kind the adoption moves or changes.
async fn seed_pre_forge_database(db: &DatabaseConnection) {
    common::migrations::migrate_until(
        db,
        aster_forge_db_migration::test_support::ProductMigrationStop::Before(
            common::migrations::FIRST_FORGE_IMPORT,
        ),
    )
    .await
    .expect("the pre-adoption schema should apply");
    let at = fixed_time();

    insert(
        db,
        "system_config",
        &[
            "key",
            "value",
            "source",
            "visibility",
            "namespace",
            "category",
            "description",
            "updated_at",
        ],
        vec![
            "custom.upgrade_marker".into(),
            "kept".into(),
            "custom".into(),
            "public".into(),
            "drive".into(),
            "custom".into(),
            "upgrade marker".into(),
            at.into(),
        ],
    )
    .await;
    insert(
        db,
        "mail_outbox",
        &[
            "template_code",
            "to_address",
            "to_name",
            "payload_json",
            "status",
            "attempt_count",
            "next_attempt_at",
            "created_at",
            "updated_at",
        ],
        vec![
            "user_invitation".into(),
            "invitee@example.com".into(),
            "Invitee".into(),
            r#"{"token":"kept"}"#.into(),
            "retry".into(),
            2_i32.into(),
            at.into(),
            at.into(),
            at.into(),
        ],
    )
    .await;
    insert(
        db,
        "audit_logs",
        &[
            "user_id",
            "action",
            "entity_type",
            "entity_id",
            "ip_address",
            "created_at",
        ],
        vec![
            7_i64.into(),
            "file_upload".into(),
            "file".into(),
            Some(41_i64).into(),
            "2001:db8::7".into(),
            at.into(),
        ],
    )
    .await;
    insert(
        db,
        "scheduled_tasks",
        &[
            "task_id",
            "namespace",
            "task_name",
            "display_name",
            "next_run_at",
            "last_finished_at",
            "created_at",
            "updated_at",
        ],
        vec![
            format!("aster_drive:{LEGACY_TASK_NAME}").into(),
            "aster_drive".into(),
            LEGACY_TASK_NAME.into(),
            "Upgrade fixture".into(),
            (at + Duration::hours(1)).into(),
            Some(at).into(),
            at.into(),
            at.into(),
        ],
    )
    .await;
    for (index, name) in ACCOUNTS.iter().enumerate() {
        insert(
            db,
            "users",
            &[
                "username",
                "email",
                "password_hash",
                "role",
                "status",
                "must_change_password",
                "session_version",
                "storage_used",
                "storage_quota",
                "created_at",
                "updated_at",
            ],
            vec![
                (*name).into(),
                format!("{name}@example.com").into(),
                "legacy-hash".into(),
                "user".into(),
                "active".into(),
                false.into(),
                1_i64.into(),
                0_i64.into(),
                0_i64.into(),
                at.into(),
                at.into(),
            ],
        )
        .await;
        // Only the id: the current entity has columns this schema does not.
        let user_id: i64 = user::Entity::find()
            .select_only()
            .column(user::Column::Id)
            .filter(user::Column::Username.eq(*name))
            .into_tuple()
            .one(db)
            .await
            .unwrap()
            .expect("the legacy account should exist");
        insert(
            db,
            "auth_sessions",
            &[
                "id",
                "user_id",
                "current_refresh_jti",
                "refresh_expires_at",
                "created_at",
                "last_seen_at",
            ],
            vec![
                format!("legacy-session-{index}").into(),
                user_id.into(),
                format!("legacy-jti-{index}").into(),
                (at + Duration::days(30)).into(),
                at.into(),
                at.into(),
            ],
        )
        .await;
    }
}

async fn assert_upgraded(
    db: &DatabaseConnection,
    stores: &aster_drive::db::forge_stores::ForgeStores,
) {
    let config = stores
        .system_config
        .find("custom.upgrade_marker")
        .await
        .unwrap()
        .expect("the custom config row should be imported");
    assert_eq!(config.value, "kept");
    assert_eq!(
        config.visibility,
        aster_forge_config::ConfigVisibility::Public
    );
    assert_eq!(config.namespace, "drive");
    assert_eq!(config.description, "upgrade marker");

    let mail = stores
        .mail_outbox
        .find_latest(&[aster_forge_mail::MailTemplateCode::new("user_invitation")])
        .await
        .unwrap()
        .expect("the retrying mail should be imported");
    assert_eq!(mail.status, aster_forge_mail::MailOutboxStatus::Retry);
    assert_eq!(mail.attempt_count, 2);
    assert_eq!(mail.to_address, "invitee@example.com");
    assert_eq!(mail.payload_json.as_ref(), r#"{"token":"kept"}"#);

    let audit = common::audit_entries(&stores.audit_logs, None)
        .await
        .into_iter()
        .find(|entry| entry.action == "file_upload")
        .expect("the audit row should be imported");
    assert_eq!(audit.user_id, 7);
    assert_eq!(audit.entity_id, Some(41));
    assert_eq!(audit.ip_address.as_deref(), Some("2001:db8::7"));

    let renamed = aster_forge_tasks::ScheduledTaskKey::new(
        aster_forge_utils::reverse_dns::ReverseDns::new("com.astercosm.drive"),
        aster_forge_tasks::ScheduledTaskName::new(LEGACY_TASK_NAME),
    );
    let task = stores
        .scheduled_tasks
        .find(&renamed)
        .await
        .unwrap()
        .expect("the scheduled task should move to the com.astercosm.drive namespace");
    assert_eq!(task.last_finished_at, Some(fixed_time()));
    assert_eq!(task.next_run_at, fixed_time() + Duration::hours(1));

    // Every stored session carried the integer subject: all of them end.
    assert!(
        auth_session::Entity::find()
            .all(db)
            .await
            .unwrap()
            .is_empty()
    );
    common::accounts::assert_distinct_public_ids(db, ACCOUNTS.len()).await;
}

/// An account row that leaves the public id out is refused on every backend.
async fn assert_public_id_required(db: &DatabaseConnection) {
    let at = fixed_time();
    let result = db
        .execute(
            &Query::insert()
                .into_table(Alias::new("users"))
                .columns(
                    [
                        "username",
                        "email",
                        "password_hash",
                        "role",
                        "status",
                        "must_change_password",
                        "session_version",
                        "storage_used",
                        "storage_quota",
                        "created_at",
                        "updated_at",
                    ]
                    .map(Alias::new),
                )
                .values_panic([
                    "upgrade-noid".into(),
                    "upgrade-noid@example.com".into(),
                    "legacy-hash".into(),
                    "user".into(),
                    "active".into(),
                    false.into(),
                    1_i64.into(),
                    0_i64.into(),
                    0_i64.into(),
                    at.into(),
                    at.into(),
                ])
                .to_owned(),
        )
        .await;
    assert!(result.is_err(), "an account without a public id was stored");
    if db.get_database_backend() != DbBackend::Sqlite {
        let sql = match db.get_database_backend() {
            DbBackend::Postgres => {
                "SELECT is_nullable FROM information_schema.columns \
                 WHERE table_schema = current_schema() AND table_name = 'users' \
                 AND column_name = 'public_id'"
            }
            _ => {
                "SELECT CAST(IS_NULLABLE AS CHAR) FROM information_schema.COLUMNS \
                 WHERE TABLE_SCHEMA = DATABASE() AND TABLE_NAME = 'users' \
                 AND COLUMN_NAME = 'public_id'"
            }
        };
        let nullable: String = db
            .query_one_raw(Statement::from_string(db.get_database_backend(), sql))
            .await
            .unwrap()
            .expect("users.public_id should exist")
            .try_get_by_index(0)
            .unwrap();
        assert_eq!(nullable, "NO");
    }
}

async fn assert_upgrade(db: &DatabaseConnection) {
    seed_pre_forge_database(db).await;
    let stores = common::migrations::migrate_to_current(db).await;
    assert_upgraded(db, &stores).await;
    assert_public_id_required(db).await;

    // A rerun (a restarted instance, or MySQL resuming after a statement-level failure) changes
    // nothing.
    let public_ids: Vec<String> = user::Entity::find()
        .all(db)
        .await
        .unwrap()
        .into_iter()
        .map(|account| account.public_id)
        .collect();
    let stores = common::migrations::migrate_to_current(db).await;
    assert_upgraded(db, &stores).await;
    let rerun_ids: Vec<String> = user::Entity::find()
        .all(db)
        .await
        .unwrap()
        .into_iter()
        .map(|account| account.public_id)
        .collect();
    assert_eq!(rerun_ids, public_ids, "a rerun must keep every public id");
}

#[tokio::test]
async fn upgrade_from_pre_forge_schema_preserves_rows_and_signs_everyone_out_sqlite() {
    // The SQLite migration step needs a single-connection writer pool.
    let db = aster_drive::db::connection::open(
        &aster_forge_db::DatabaseConfig {
            url: "sqlite::memory:".into(),
            pool_size: 1,
            retry_count: 0,
        },
        &aster_drive_metrics::NoopMetrics::arc(),
    )
    .await
    .unwrap()
    .writer()
    .clone();
    assert_upgrade(&db).await;
}

#[tokio::test]
async fn upgrade_from_pre_forge_schema_preserves_rows_and_signs_everyone_out_postgres() {
    let db = Database::connect(common::postgres_empty_test_database_url().await)
        .await
        .unwrap();
    assert_upgrade(&db).await;
}

#[tokio::test]
async fn upgrade_from_pre_forge_schema_preserves_rows_and_signs_everyone_out_mysql() {
    let db = Database::connect(common::mysql_empty_test_database_url().await)
        .await
        .unwrap();
    assert_upgrade(&db).await;
}
