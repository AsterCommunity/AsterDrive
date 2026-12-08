//! PostgreSQL / MySQL 生产数据库 smoke tests（使用 testcontainers）

use crate::common;
use aster_forge_utils::time::{SystemClock, TimeSource as _};

use actix_web::test;
use sea_orm::{
    ActiveModelTrait, ActiveValue::Set, ColumnTrait, ConnectionTrait, DatabaseConnection,
    DbBackend, EntityTrait, PaginatorTrait, QueryFilter, QuerySelect, Statement,
};
use serde_json::Value;
use tokio::time::{Duration, timeout};

use aster_drive::db::repository::background_task_repo;
use aster_drive_migration::{Migrator, MigratorTrait};
use aster_drive_model::entities::{
    background_task, file_blob, file_create_idempotency, folder_tree_operation_member,
};
use aster_drive_model::types::file_blob::FileBlobBacking;
use aster_drive_model::types::{
    BackgroundTaskKind, BackgroundTaskStatus, EntityType, StoredTaskPayload, StoredTaskResult,
};

const OLD_BACKGROUND_TASK_DISPLAY_NAME_LIMIT: usize = 255;
const EXPANDED_BACKGROUND_TASK_DISPLAY_NAME_LIMIT: usize = 512;
const VIRTUAL_EMPTY_FILE_BLOBS_MIGRATION: &str = "m20260815_000001_virtual_empty_file_blobs";

#[actix_web::test]
async fn current_schema_enforces_virtual_empty_and_file_create_idempotency_constraints() {
    let state = common::setup().await;
    let policy = aster_drive::db::repository::policy_repo::find_default(state.writer_db())
        .await
        .expect("default policy lookup should succeed")
        .expect("default policy should exist");
    let now = SystemClock.now();

    let invalid_virtual = file_blob::ActiveModel {
        hash: Set(file_blob::Model::EMPTY_SHA256.to_string()),
        size: Set(1),
        policy_id: Set(policy.id),
        storage_path: Set(None),
        backing: Set(FileBlobBacking::VirtualEmpty),
        ref_count: Set(1),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(state.writer_db())
    .await;
    assert!(
        invalid_virtual.is_err(),
        "cross-column backing CHECK must reject non-empty virtual blobs"
    );

    for (backing, storage_path) in [
        (FileBlobBacking::Stored, Some("objects/stored-empty")),
        (FileBlobBacking::VirtualEmpty, None),
    ] {
        file_blob::ActiveModel {
            hash: Set(file_blob::Model::EMPTY_SHA256.to_string()),
            size: Set(0),
            policy_id: Set(policy.id),
            storage_path: Set(storage_path.map(str::to_string)),
            backing: Set(backing),
            ref_count: Set(1),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        }
        .insert(state.writer_db())
        .await
        .expect("stored and virtual empty blobs should use distinct unique namespaces");
    }

    let claim = || file_create_idempotency::ActiveModel {
        actor_user_id: Set(1),
        workspace_kind: Set("personal".to_string()),
        workspace_id: Set(1),
        key_hash: Set("database-backend-key".to_string()),
        request_fingerprint: Set("database-backend-request".to_string()),
        result_file_id: Set(None),
        created_at: Set(now),
        expires_at: Set(now + chrono::Duration::hours(24)),
        ..Default::default()
    };
    claim()
        .insert(state.writer_db())
        .await
        .expect("first idempotency claim should insert");
    assert!(
        claim().insert(state.writer_db()).await.is_err(),
        "scope/key uniqueness must reject a duplicate claim"
    );

    let migrations = Migrator::migrations();
    let migration_position = migrations
        .iter()
        .position(|migration| migration.name() == VIRTUAL_EMPTY_FILE_BLOBS_MIGRATION)
        .expect("virtual-empty file blob migration should be registered");
    let rollback_steps = u32::try_from(migrations.len() - migration_position)
        .expect("migration rollback step count should fit u32");
    Migrator::down(state.writer_db(), Some(rollback_steps))
        .await
        .expect_err("down migration must reject a live virtual-empty blob before changing schema");
    assert_eq!(
        file_create_idempotency::Entity::find()
            .count(state.writer_db())
            .await
            .expect("idempotency table should remain queryable after rejected rollback"),
        1,
        "rejected rollback must not drop the idempotency table"
    );
    assert_eq!(
        file_blob::Entity::find()
            // Later migrations may already have rolled back successfully.
            // Inspect only columns guaranteed by the historical backing schema.
            .select_only()
            .column(file_blob::Column::Id)
            .filter(file_blob::Column::Backing.eq(FileBlobBacking::VirtualEmpty))
            .count(state.writer_db())
            .await
            .expect("backing column should remain queryable after rejected rollback"),
        1,
        "rejected rollback must preserve the virtual-empty schema and row"
    );
}

async fn assert_revision_expected_head_serializes_concurrent_appends(
    database_url: &str,
    file_id: i64,
) {
    use aster_drive::db::repository::{file_repo, revision_repo};

    let connect = || async {
        let config = aster_forge_db::DatabaseConfig {
            url: database_url.into(),
            pool_size: 1,
            retry_count: 0,
        };
        aster_drive::db::connection::open(&config, &aster_drive_metrics::NoopMetrics::arc())
            .await
            .unwrap()
            .writer()
            .clone()
    };
    let (first_db, second_db) = tokio::join!(connect(), connect());
    let file = file_repo::find_by_id(&first_db, file_id).await.unwrap();
    let history = revision_repo::find_history_by_file_id(&first_db, file_id)
        .await
        .unwrap();
    let expected_head = history.current_revision_id.unwrap();

    let first_txn = aster_forge_db::transaction::begin(&first_db).await.unwrap();
    file_repo::increment_blob_ref_count(
        &first_txn,
        file.blob_id,
        aster_forge_utils::time::TimeSource::now(&aster_forge_utils::time::SystemClock),
    )
    .await
    .unwrap();
    let first_revision = revision_repo::append(
        &first_txn,
        file_id,
        Some(expected_head),
        revision_repo::NewRevision {
            blob_id: file.blob_id,
            logical_size: file.size,
            mime_type: &file.mime_type,
            content_sha256: None,
            creator_user_id: file.created_by_user_id,
            creator_display_name: &file.created_by_username,
            comment: Some("database-backend concurrency winner"),
            reason: revision_repo::RevisionReason::Overwrite,
            created_at: SystemClock.now(),
            etag: None,
        },
    )
    .await
    .unwrap();
    assert_eq!(first_revision.sequence, 2);

    let second_file = file.clone();
    let loser = tokio::spawn(async move {
        let txn = aster_forge_db::transaction::begin(&second_db)
            .await
            .unwrap();
        let result = revision_repo::append(
            &txn,
            file_id,
            Some(expected_head),
            revision_repo::NewRevision {
                blob_id: second_file.blob_id,
                logical_size: second_file.size,
                mime_type: &second_file.mime_type,
                content_sha256: None,
                creator_user_id: second_file.created_by_user_id,
                creator_display_name: &second_file.created_by_username,
                comment: Some("database-backend concurrency loser"),
                reason: revision_repo::RevisionReason::Overwrite,
                created_at: SystemClock.now(),
                etag: None,
            },
        )
        .await;
        txn.rollback().await.unwrap();
        result
    });
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(
        !loser.is_finished(),
        "the competing revision append must wait for the history row lock"
    );
    aster_forge_db::transaction::commit(first_txn)
        .await
        .unwrap();

    let error = timeout(Duration::from_secs(5), loser)
        .await
        .expect("competing append should finish after the winner commits")
        .unwrap()
        .expect_err("the stale expected head must lose after lock acquisition");
    assert!(matches!(
        error,
        revision_repo::RevisionAppendError::HeadChanged
    ));
    let revisions = revision_repo::find_by_file_id(&first_db, file_id)
        .await
        .unwrap();
    assert_eq!(
        revisions
            .iter()
            .map(|revision| revision.sequence)
            .collect::<Vec<_>>(),
        vec![2, 1]
    );
}

async fn assert_revision_expected_etag_serializes_concurrent_appends(
    database_url: &str,
    file_id: i64,
) {
    use aster_drive::db::repository::{file_repo, revision_repo};

    let connect = || async {
        let config = aster_forge_db::DatabaseConfig {
            url: database_url.into(),
            pool_size: 1,
            retry_count: 0,
        };
        aster_drive::db::connection::open(&config, &aster_drive_metrics::NoopMetrics::arc())
            .await
            .unwrap()
            .writer()
            .clone()
    };
    let (first_db, second_db) = tokio::join!(connect(), connect());
    let file = file_repo::find_by_id(&first_db, file_id).await.unwrap();
    let expected_etag = revision_repo::current_etag(&first_db, file_id)
        .await
        .unwrap();
    let new_revision = |comment: &'static str| revision_repo::NewRevision {
        blob_id: file.blob_id,
        logical_size: file.size,
        mime_type: &file.mime_type,
        content_sha256: None,
        creator_user_id: file.created_by_user_id,
        creator_display_name: &file.created_by_username,
        comment: Some(comment),
        reason: revision_repo::RevisionReason::Overwrite,
        created_at: SystemClock.now(),
        etag: None,
    };

    let first_txn = aster_forge_db::transaction::begin(&first_db).await.unwrap();
    revision_repo::append_for_expected_etag(
        &first_txn,
        file_id,
        Some(&expected_etag),
        new_revision("ETag concurrency winner"),
    )
    .await
    .unwrap();

    let second_file = file.clone();
    let second_etag = expected_etag.clone();
    let loser = tokio::spawn(async move {
        let txn = aster_forge_db::transaction::begin(&second_db)
            .await
            .unwrap();
        let result = revision_repo::append_for_expected_etag(
            &txn,
            file_id,
            Some(&second_etag),
            revision_repo::NewRevision {
                blob_id: second_file.blob_id,
                logical_size: second_file.size,
                mime_type: &second_file.mime_type,
                content_sha256: None,
                creator_user_id: second_file.created_by_user_id,
                creator_display_name: &second_file.created_by_username,
                comment: Some("ETag concurrency loser"),
                reason: revision_repo::RevisionReason::Overwrite,
                created_at: SystemClock.now(),
                etag: None,
            },
        )
        .await;
        txn.rollback().await.unwrap();
        result
    });
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!loser.is_finished());
    aster_forge_db::transaction::commit(first_txn)
        .await
        .unwrap();

    let error = timeout(Duration::from_secs(5), loser)
        .await
        .expect("competing ETag append should finish")
        .unwrap()
        .expect_err("the stale ETag must lose after lock acquisition");
    assert!(matches!(
        error,
        revision_repo::RevisionAppendError::EtagMismatch
    ));
}

async fn assert_batched_folder_copy_initial_revisions<S, B, E>(
    state: &aster_drive::runtime::PrimaryAppState,
    backend: DbBackend,
    app: &S,
    access_token: &str,
    user_id: i64,
) where
    S: actix_web::dev::Service<
            actix_http::Request,
            Response = actix_web::dev::ServiceResponse<B>,
            Error = E,
        >,
    B: actix_web::body::MessageBody,
    B::Error: std::fmt::Debug,
    E: std::fmt::Debug,
{
    use aster_drive::services::files::folder;

    let suffix = match backend {
        DbBackend::Postgres => "postgres",
        DbBackend::MySql => "mysql",
        _ => unreachable!("only postgres/mysql smoke tests use this helper"),
    };
    let source = folder::create(state, user_id, &format!("Batch source {suffix}"), None)
        .await
        .unwrap();
    for index in 0..51 {
        common::create_empty_file_via_api(
            app,
            access_token,
            &format!("file-{index:02}.txt"),
            Some(source.id),
        )
        .await;
    }

    let copied = folder::copy_folder(state, source.id, user_id, None)
        .await
        .unwrap();
    let copied_files = aster_drive::db::repository::file_repo::find_by_folder(
        state.writer_db(),
        user_id,
        Some(copied.id),
    )
    .await
    .unwrap();
    assert_eq!(copied_files.len(), 51);
    for copied_file in copied_files {
        let history = aster_drive::db::repository::revision_repo::find_history_by_file_id(
            state.writer_db(),
            copied_file.id,
        )
        .await
        .unwrap();
        let revision = aster_drive::db::repository::revision_repo::find_current_by_file_id(
            state.writer_db(),
            copied_file.id,
        )
        .await
        .unwrap();
        assert_eq!(revision.sequence, 1);
        assert_eq!(revision.predecessor_revision_id, None);
        assert_eq!(revision.reason, "copy");
        assert_eq!(revision.blob_id, Some(copied_file.blob_id));
        assert_eq!(history.current_revision_id, Some(revision.id));
        assert_eq!(history.next_sequence, 2);
    }
}

async fn assert_revision_property_namespace_case_sensitivity<S, B, E>(
    state: &aster_drive::runtime::PrimaryAppState,
    backend: DbBackend,
    app: &S,
    access_token: &str,
    user: &aster_drive_model::entities::user::Model,
) where
    S: actix_web::dev::Service<
            actix_http::Request,
            Response = actix_web::dev::ServiceResponse<B>,
            Error = E,
        >,
    B: actix_web::body::MessageBody,
    B::Error: std::fmt::Debug,
    E: std::fmt::Debug,
{
    use aster_drive::db::repository::{file_repo, property_repo, revision_repo};

    let backend_name = match backend {
        DbBackend::Postgres => "postgres",
        DbBackend::MySql => "mysql",
        _ => unreachable!("only postgres/mysql smoke tests use this helper"),
    };
    let file_id = common::create_empty_file_via_api(
        app,
        access_token,
        &format!("revision-property-{backend_name}.txt"),
        None,
    )
    .await;
    let file = file_repo::find_by_id(state.writer_db(), file_id)
        .await
        .unwrap();

    for (namespace, name, value) in [
        ("System.preview", "cache", "case-sensitive-old"),
        ("systemx.preview", "cache", "boundary-old"),
        ("system.preview", "cache", "protected-old"),
        ("urn:case-sensitive", "Color", "upper-name-old"),
        ("urn:case-sensitive", "color", "lower-name-old"),
    ] {
        property_repo::upsert(
            state.writer_db(),
            EntityType::File,
            file.id,
            namespace,
            name,
            Some(value),
        )
        .await
        .unwrap();
    }

    let file_model = file_repo::find_by_id(state.writer_db(), file.id)
        .await
        .unwrap();
    let history = revision_repo::find_history_by_file_id(state.writer_db(), file.id)
        .await
        .unwrap();
    let txn = aster_forge_db::transaction::begin(state.writer_db())
        .await
        .unwrap();
    file_repo::increment_blob_ref_count(
        &txn,
        file_model.blob_id,
        aster_forge_utils::time::TimeSource::now(&aster_forge_utils::time::SystemClock),
    )
    .await
    .unwrap();
    let revision = revision_repo::append(
        &txn,
        file.id,
        history.current_revision_id,
        revision_repo::NewRevision {
            blob_id: file_model.blob_id,
            logical_size: file_model.size,
            mime_type: &file_model.mime_type,
            content_sha256: None,
            creator_user_id: Some(user.id),
            creator_display_name: &user.username,
            comment: Some("property namespace case-sensitivity fixture"),
            reason: revision_repo::RevisionReason::Overwrite,
            created_at: SystemClock.now(),
            etag: None,
        },
    )
    .await
    .unwrap();
    aster_forge_db::transaction::commit(txn).await.unwrap();

    let snapshot = revision_repo::find_properties(state.writer_db(), revision.id)
        .await
        .unwrap();
    assert_eq!(snapshot.len(), 4);
    assert!(snapshot.iter().any(|property| {
        property.namespace == "System.preview"
            && property.xml_value.as_deref() == Some("case-sensitive-old")
    }));
    assert!(snapshot.iter().any(|property| {
        property.namespace == "systemx.preview"
            && property.xml_value.as_deref() == Some("boundary-old")
    }));
    assert!(snapshot.iter().any(|property| {
        property.namespace == "urn:case-sensitive"
            && property.name == "Color"
            && property.xml_value.as_deref() == Some("upper-name-old")
    }));
    assert!(snapshot.iter().any(|property| {
        property.namespace == "urn:case-sensitive"
            && property.name == "color"
            && property.xml_value.as_deref() == Some("lower-name-old")
    }));

    for (namespace, name, value) in [
        ("System.preview", "cache", "case-sensitive-current"),
        ("systemx.preview", "cache", "boundary-current"),
        ("system.preview", "cache", "protected-current"),
        ("urn:case-sensitive", "Color", "upper-name-current"),
        ("urn:case-sensitive", "color", "lower-name-current"),
    ] {
        property_repo::upsert(
            state.writer_db(),
            EntityType::File,
            file.id,
            namespace,
            name,
            Some(value),
        )
        .await
        .unwrap();
    }

    let txn = aster_forge_db::transaction::begin(state.writer_db())
        .await
        .unwrap();
    revision_repo::restore_user_properties(&txn, file.id, revision.id)
        .await
        .unwrap();
    aster_forge_db::transaction::commit(txn).await.unwrap();

    let properties = property_repo::find_by_entity(state.writer_db(), EntityType::File, file.id)
        .await
        .unwrap();
    let value = |namespace: &str, name: &str| {
        properties
            .iter()
            .find(|property| property.namespace == namespace && property.name == name)
            .and_then(|property| property.value.as_deref())
    };
    assert_eq!(value("System.preview", "cache"), Some("case-sensitive-old"));
    assert_eq!(value("systemx.preview", "cache"), Some("boundary-old"));
    assert_eq!(value("system.preview", "cache"), Some("protected-current"));
    assert_eq!(value("urn:case-sensitive", "Color"), Some("upper-name-old"));
    assert_eq!(value("urn:case-sensitive", "color"), Some("lower-name-old"));
}

async fn wait_for_database(database_url: &str) {
    let mut last_err: Option<String> = None;
    let ready = tokio::time::timeout(std::time::Duration::from_secs(60), async {
        loop {
            let cfg = aster_forge_db::DatabaseConfig {
                url: database_url.into(),
                pool_size: 1,
                retry_count: 0,
            };
            match aster_drive::db::connection::open(&cfg, &aster_drive_metrics::NoopMetrics::arc())
                .await
            {
                Ok(_) => break,
                Err(err) => {
                    last_err = Some(err.to_string());
                    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
                }
            }
        }
    })
    .await;

    if ready.is_err() {
        panic!(
            "timed out waiting for database {database_url}: {}",
            last_err.unwrap_or_else(|| "unknown error".to_string())
        );
    }
}

async fn assert_postgres_search_objects(db: &DatabaseConnection) {
    let extension = db
        .query_one_raw(Statement::from_string(
            DbBackend::Postgres,
            "SELECT extname FROM pg_extension WHERE extname = 'pg_trgm'",
        ))
        .await
        .unwrap();
    assert!(extension.is_some(), "pg_trgm extension should exist");

    let indexes = db
        .query_all_raw(Statement::from_string(
            DbBackend::Postgres,
            "SELECT indexname FROM pg_indexes \
             WHERE schemaname = 'public' \
               AND indexname IN (\
                   'idx_files_live_name_trgm', \
                   'idx_folders_live_name_trgm', \
                   'idx_teams_name_trgm', \
                   'idx_teams_description_trgm', \
                   'idx_users_username_trgm', \
                   'idx_users_email_trgm'\
               )",
        ))
        .await
        .unwrap();
    let names: Vec<String> = indexes
        .into_iter()
        .map(|row| row.try_get_by_index(0).unwrap())
        .collect();
    assert!(names.iter().any(|name| name == "idx_files_live_name_trgm"));
    assert!(
        names
            .iter()
            .any(|name| name == "idx_folders_live_name_trgm")
    );
    assert!(names.iter().any(|name| name == "idx_teams_name_trgm"));
    assert!(
        names
            .iter()
            .any(|name| name == "idx_teams_description_trgm")
    );
    assert!(names.iter().any(|name| name == "idx_users_username_trgm"));
    assert!(names.iter().any(|name| name == "idx_users_email_trgm"));
}

async fn assert_mysql_search_objects(db: &DatabaseConnection) {
    let file_index = db
        .query_one_raw(Statement::from_string(
            DbBackend::MySql,
            "SHOW INDEX FROM files WHERE Key_name = 'idx_files_name_fulltext'",
        ))
        .await
        .unwrap();
    assert!(file_index.is_some(), "files fulltext index should exist");

    let folder_index = db
        .query_one_raw(Statement::from_string(
            DbBackend::MySql,
            "SHOW INDEX FROM folders WHERE Key_name = 'idx_folders_name_fulltext'",
        ))
        .await
        .unwrap();
    assert!(
        folder_index.is_some(),
        "folders fulltext index should exist"
    );

    let user_index = db
        .query_one_raw(Statement::from_string(
            DbBackend::MySql,
            "SHOW INDEX FROM users WHERE Key_name = 'idx_users_search_fulltext'",
        ))
        .await
        .unwrap();
    assert!(user_index.is_some(), "users fulltext index should exist");

    let team_index = db
        .query_one_raw(Statement::from_string(
            DbBackend::MySql,
            "SHOW INDEX FROM teams WHERE Key_name = 'idx_teams_search_fulltext'",
        ))
        .await
        .unwrap();
    assert!(team_index.is_some(), "teams fulltext index should exist");

    let timestamp_columns = db
        .query_all_raw(Statement::from_string(
            DbBackend::MySql,
            "SELECT TABLE_NAME, COLUMN_NAME \
             FROM INFORMATION_SCHEMA.COLUMNS \
             WHERE TABLE_SCHEMA = DATABASE() \
               AND TABLE_NAME <> 'seaql_migrations' \
               AND DATA_TYPE = 'timestamp' \
             ORDER BY TABLE_NAME, ORDINAL_POSITION",
        ))
        .await
        .unwrap()
        .into_iter()
        .map(|row| {
            let table_name: String = row.try_get_by_index(0).unwrap();
            let column_name: String = row.try_get_by_index(1).unwrap();
            format!("{table_name}.{column_name}")
        })
        .collect::<Vec<_>>();
    assert!(
        timestamp_columns.is_empty(),
        "application tables should not retain MySQL TIMESTAMP columns after the 2038 fix: {timestamp_columns:?}"
    );

    let shares_expires_at = db
        .query_one_raw(Statement::from_string(
            DbBackend::MySql,
            "SELECT DATA_TYPE, DATETIME_PRECISION \
             FROM INFORMATION_SCHEMA.COLUMNS \
             WHERE TABLE_SCHEMA = DATABASE() \
               AND TABLE_NAME = 'shares' \
               AND COLUMN_NAME = 'expires_at'",
        ))
        .await
        .unwrap()
        .expect("shares.expires_at column should exist");
    let data_type: String = shares_expires_at.try_get_by_index(0).unwrap();
    let precision: Option<u64> = shares_expires_at.try_get_by_index(1).unwrap();
    assert_eq!(data_type, "datetime");
    assert_eq!(precision, Some(6));
}

async fn assert_upload_session_kind_column(db: &DatabaseConnection, backend: DbBackend) {
    let statement = match backend {
        DbBackend::Postgres => Statement::from_string(
            DbBackend::Postgres,
            "SELECT is_nullable FROM information_schema.columns \
             WHERE table_schema = current_schema() \
               AND table_name = 'upload_sessions' \
               AND column_name = 'session_kind'",
        ),
        DbBackend::MySql => Statement::from_string(
            DbBackend::MySql,
            "SELECT is_nullable FROM information_schema.columns \
             WHERE table_schema = DATABASE() \
               AND table_name = 'upload_sessions' \
               AND column_name = 'session_kind'",
        ),
        _ => unreachable!("only postgres/mysql smoke tests use this helper"),
    };
    let row = db
        .query_one_raw(statement)
        .await
        .expect("upload session kind column lookup should succeed")
        .expect("upload_sessions.session_kind should exist");
    let is_nullable: String = row
        .try_get_by_index(0)
        .expect("session_kind metadata should include is_nullable");
    assert_eq!(is_nullable, "NO");
}

async fn assert_background_task_display_name_column_len(
    db: &DatabaseConnection,
    backend: DbBackend,
) {
    let sql = match backend {
        DbBackend::Postgres => {
            "SELECT character_maximum_length::bigint \
             FROM information_schema.columns \
             WHERE table_schema = 'public' \
               AND table_name = 'background_tasks' \
               AND column_name = 'display_name'"
        }
        DbBackend::MySql => {
            "SELECT CAST(CHARACTER_MAXIMUM_LENGTH AS SIGNED) \
             FROM INFORMATION_SCHEMA.COLUMNS \
             WHERE TABLE_SCHEMA = DATABASE() \
               AND TABLE_NAME = 'background_tasks' \
               AND COLUMN_NAME = 'display_name'"
        }
        backend => panic!("unsupported test database backend: {backend:?}"),
    };

    let row = db
        .query_one_raw(Statement::from_string(backend, sql))
        .await
        .unwrap()
        .expect("background_tasks.display_name column should exist");
    let max_len: i64 = row.try_get_by_index(0).unwrap();
    assert_eq!(
        max_len,
        i64::try_from(EXPANDED_BACKGROUND_TASK_DISPLAY_NAME_LIMIT).unwrap()
    );
}

async fn assert_background_task_display_name_accepts_expanded_len(db: &DatabaseConnection) {
    let now = SystemClock.now();
    let display_name = "x".repeat(OLD_BACKGROUND_TASK_DISPLAY_NAME_LIMIT + 1);
    assert!(display_name.len() <= EXPANDED_BACKGROUND_TASK_DISPLAY_NAME_LIMIT);

    let task = background_task_repo::create(
        db,
        background_task::ActiveModel {
            kind: Set(BackgroundTaskKind::SystemRuntime),
            status: Set(BackgroundTaskStatus::Succeeded),
            creator_user_id: Set(None),
            team_id: Set(None),
            share_id: Set(None),
            display_name: Set(display_name.clone()),
            payload_json: Set(StoredTaskPayload(
                r#"{"task_name":"expanded-display-name-smoke"}"#.to_string(),
            )),
            result_json: Set(Some(StoredTaskResult(
                r#"{"duration_ms":0,"summary":"expanded display name accepted"}"#.to_string(),
            ))),
            runtime_json: Set(None),
            steps_json: Set(None),
            progress_current: Set(1),
            progress_total: Set(1),
            status_text: Set(Some("expanded display name accepted".to_string())),
            attempt_count: Set(0),
            max_attempts: Set(1),
            next_run_at: Set(now),
            processing_token: Set(0),
            processing_started_at: Set(None),
            last_heartbeat_at: Set(None),
            lease_expires_at: Set(None),
            started_at: Set(Some(now)),
            finished_at: Set(Some(now)),
            last_error: Set(None),
            failure_can_retry: Set(None),
            expires_at: Set(now + chrono::Duration::hours(1)),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        },
    )
    .await
    .expect("expanded background task display_name should insert");

    assert_eq!(task.display_name, display_name);
}

async fn assert_folder_tree_staging_primary_key_and_task_cascade(db: &DatabaseConnection) {
    let now = SystemClock.now();
    let task = background_task_repo::create(
        db,
        background_task::ActiveModel {
            kind: Set(BackgroundTaskKind::FolderTreeMutation),
            status: Set(BackgroundTaskStatus::Pending),
            creator_user_id: Set(None),
            team_id: Set(None),
            share_id: Set(None),
            display_name: Set("folder-tree-migration-matrix".to_string()),
            payload_json: Set(StoredTaskPayload(
                r#"{"folder_id":1,"operation":"delete"}"#.to_string(),
            )),
            result_json: Set(None),
            runtime_json: Set(None),
            steps_json: Set(None),
            progress_current: Set(0),
            progress_total: Set(0),
            status_text: Set(None),
            attempt_count: Set(0),
            max_attempts: Set(1),
            next_run_at: Set(now),
            processing_token: Set(0),
            processing_started_at: Set(None),
            last_heartbeat_at: Set(None),
            lease_expires_at: Set(None),
            started_at: Set(None),
            finished_at: Set(None),
            last_error: Set(None),
            failure_can_retry: Set(None),
            expires_at: Set(now + chrono::Duration::hours(1)),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        },
    )
    .await
    .expect("folder-tree migration matrix task should insert");
    let member = || folder_tree_operation_member::ActiveModel {
        task_id: Set(task.id),
        resource_kind: Set(EntityType::Folder),
        resource_id: Set(7001),
    };
    member()
        .insert(db)
        .await
        .expect("first folder-tree staging member should insert");
    member()
        .insert(db)
        .await
        .expect_err("the composite staging primary key should reject an exact duplicate");
    folder_tree_operation_member::ActiveModel {
        task_id: Set(task.id),
        resource_kind: Set(EntityType::File),
        resource_id: Set(7001),
    }
    .insert(db)
    .await
    .expect("resource kind must participate in the composite primary key");
    assert_eq!(
        folder_tree_operation_member::Entity::find()
            .filter(folder_tree_operation_member::Column::TaskId.eq(task.id))
            .count(db)
            .await
            .expect("folder-tree staging members should count"),
        2
    );

    background_task::Entity::delete_by_id(task.id)
        .exec(db)
        .await
        .expect("folder-tree migration matrix task should delete");
    assert_eq!(
        folder_tree_operation_member::Entity::find()
            .filter(folder_tree_operation_member::Column::TaskId.eq(task.id))
            .count(db)
            .await
            .expect("cascaded folder-tree staging members should count"),
        0,
        "deleting a background task must cascade to all staged members"
    );
}

#[actix_web::test]
async fn test_sqlite_transactions_are_serialized_by_single_connection_pool() {
    let database_path = format!("/tmp/asterdrive-sqlite-lock-{}.db", uuid::Uuid::new_v4());
    let database_url = format!("sqlite://{database_path}");
    let cfg = aster_forge_db::DatabaseConfig {
        url: database_url.into(),
        pool_size: 8,
        retry_count: 0,
    };
    let db = aster_drive::db::connection::open(&cfg, &aster_drive_metrics::NoopMetrics::arc())
        .await
        .unwrap()
        .writer()
        .clone();

    let txn = aster_forge_db::transaction::begin(&db).await.unwrap();
    let second_begin = timeout(
        Duration::from_millis(100),
        aster_forge_db::transaction::begin(&db),
    )
    .await;
    assert!(
        second_begin.is_err(),
        "SQLite should serialize transactions by exposing only one pooled connection"
    );

    aster_forge_db::transaction::commit(txn).await.unwrap();

    let second_txn = timeout(
        Duration::from_secs(1),
        aster_forge_db::transaction::begin(&db),
    )
    .await
    .expect("second transaction should start after the first commit")
    .unwrap();
    aster_forge_db::transaction::commit(second_txn)
        .await
        .unwrap();

    let _ = tokio::fs::remove_file(database_path).await;
}

#[actix_web::test]
async fn test_sqlite_folder_tree_staging_primary_key_and_task_cascade() {
    let cfg = aster_forge_db::DatabaseConfig {
        url: "sqlite::memory:".into(),
        pool_size: 1,
        retry_count: 0,
    };
    let db = aster_drive::db::connection::open(&cfg, &aster_drive_metrics::NoopMetrics::arc())
        .await
        .expect("SQLite folder-tree migration matrix database should connect")
        .writer()
        .clone();
    aster_drive::db::connection::migrate(
        &db,
        aster_forge_utils::id::RuntimeId::generate(),
        std::sync::Arc::new(aster_forge_utils::time::SystemClock),
    )
    .await
    .expect("SQLite folder-tree migration matrix should apply");

    assert_folder_tree_staging_primary_key_and_task_cascade(&db).await;
}

async fn exercise_backend_smoke(database_url: &str, backend: DbBackend) {
    wait_for_database(database_url).await;

    let state = common::setup_with_database_url(database_url).await;
    if backend == DbBackend::Postgres {
        for setting in [
            "max_parallel_workers_per_gather",
            "max_parallel_maintenance_workers",
        ] {
            let value = state
                .writer_db()
                .query_one_raw(Statement::from_string(
                    DbBackend::Postgres,
                    format!("SHOW {setting}"),
                ))
                .await
                .expect("PostgreSQL parallel-worker setting should be queryable")
                .expect("PostgreSQL SHOW should return one row")
                .try_get::<String>("", setting)
                .expect("PostgreSQL SHOW value should decode");
            assert_eq!(
                value, "0",
                "PostgreSQL test session should disable {setting}"
            );
        }
    }
    match backend {
        DbBackend::Postgres => assert_postgres_search_objects(state.writer_db()).await,
        DbBackend::MySql => assert_mysql_search_objects(state.writer_db()).await,
        _ => unreachable!("only postgres/mysql smoke tests use this helper"),
    }
    assert_background_task_display_name_column_len(state.writer_db(), backend).await;
    assert_background_task_display_name_accepts_expanded_len(state.writer_db()).await;
    assert_upload_session_kind_column(state.writer_db(), backend).await;
    assert_folder_tree_staging_primary_key_and_task_cascade(state.writer_db()).await;

    let app = create_test_app!(state.clone());
    let (token, _) = register_and_login!(app);

    let (share_upload_status, share_upload_body) = common::upload_via_server_session(
        &app,
        &token,
        "/api/v1/files",
        "shared.txt",
        "text/plain",
        b"shared content",
    )
    .await;
    if share_upload_status != 201 {
        panic!("share upload returned {share_upload_status}: {share_upload_body}");
    }
    let share_file_id = share_upload_body["data"]["id"]
        .as_i64()
        .expect("share upload should return file id");
    assert_revision_expected_head_serializes_concurrent_appends(database_url, share_file_id).await;
    assert_revision_expected_etag_serializes_concurrent_appends(database_url, share_file_id).await;

    let create_share_req = test::TestRequest::post()
        .uri("/api/v1/shares")
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .set_json(serde_json::json!({
            "target": { "type": "file", "id": share_file_id }
        }))
        .to_request();
    let create_share_resp = test::call_service(&app, create_share_req).await;
    let create_share_status = create_share_resp.status();
    if create_share_status != 201 {
        let body = test::read_body(create_share_resp).await;
        panic!(
            "create share returned {create_share_status}: {}",
            String::from_utf8_lossy(&body)
        );
    }
    let create_share_body: Value = test::read_body_json(create_share_resp).await;
    let share_id = create_share_body["data"]["id"]
        .as_i64()
        .expect("create share should return id");

    let update_share_req = test::TestRequest::patch()
        .uri(&format!("/api/v1/shares/{share_id}"))
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .set_json(serde_json::json!({
            "expires_at": common::TEST_FUTURE_SHARE_EXPIRY_RFC3339,
            "max_downloads": 2
        }))
        .to_request();
    let update_share_resp = test::call_service(&app, update_share_req).await;
    let update_share_status = update_share_resp.status();
    if update_share_status != 200 {
        let body = test::read_body(update_share_resp).await;
        panic!(
            "update share with far-future expiry returned {update_share_status}: {}",
            String::from_utf8_lossy(&body)
        );
    }
    let update_share_body: Value = test::read_body_json(update_share_resp).await;
    assert_eq!(
        update_share_body["data"]["expires_at"],
        common::TEST_FUTURE_SHARE_EXPIRY_RFC3339
    );

    let register_req = test::TestRequest::post()
        .uri("/api/v1/auth/register")
        .peer_addr("127.0.0.1:12345".parse().unwrap())
        .set_json(serde_json::json!({
            "username": "backend-user",
            "email": "backend-user@example.com",
            "password": "password123"
        }))
        .to_request();
    let register_resp = test::call_service(&app, register_req).await;
    assert_eq!(register_resp.status(), 201);

    let create_team_req = test::TestRequest::post()
        .uri("/api/v1/admin/teams")
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .set_json(serde_json::json!({
            "name": "Operations",
            "description": "Shared operations workspace",
            "admin_identifier": "backend-user"
        }))
        .to_request();
    let create_team_resp = test::call_service(&app, create_team_req).await;
    let create_team_status = create_team_resp.status();
    if create_team_status != 201 {
        let body = test::read_body(create_team_resp).await;
        panic!(
            "create team returned {create_team_status}: {}",
            String::from_utf8_lossy(&body)
        );
    }
    let create_team_body: Value = test::read_body_json(create_team_resp).await;
    let team_id = create_team_body["data"]["id"]
        .as_i64()
        .expect("created team should return id");

    let admin_team_search_req = test::TestRequest::get()
        .uri("/api/v1/admin/teams?keyword=erat")
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .to_request();
    let admin_team_search_resp = test::call_service(&app, admin_team_search_req).await;
    let admin_team_search_status = admin_team_search_resp.status();
    if admin_team_search_status != 200 {
        let body = test::read_body(admin_team_search_resp).await;
        panic!(
            "admin team search returned {admin_team_search_status}: {}",
            String::from_utf8_lossy(&body)
        );
    }
    let admin_team_search_body: Value = test::read_body_json(admin_team_search_resp).await;
    assert_eq!(admin_team_search_body["data"]["total"], 1);
    assert_eq!(admin_team_search_body["data"]["items"][0]["id"], team_id);

    let admin_team_member_search_req = test::TestRequest::get()
        .uri(&format!(
            "/api/v1/admin/teams/{team_id}/members?keyword=end-u"
        ))
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .to_request();
    let admin_team_member_search_resp =
        test::call_service(&app, admin_team_member_search_req).await;
    let admin_team_member_search_status = admin_team_member_search_resp.status();
    if admin_team_member_search_status != 200 {
        let body = test::read_body(admin_team_member_search_resp).await;
        panic!(
            "admin team member search returned {admin_team_member_search_status}: {}",
            String::from_utf8_lossy(&body)
        );
    }
    let admin_team_member_search_body: Value =
        test::read_body_json(admin_team_member_search_resp).await;
    assert_eq!(admin_team_member_search_body["data"]["total"], 1);
    assert_eq!(
        admin_team_member_search_body["data"]["items"][0]["user"]["username"],
        "backend-user"
    );

    let mut report_file_id = None;
    for (name, mime, content) in [
        ("report.pdf", "application/pdf", "pdf content"),
        ("notes.txt", "text/plain", "notes content"),
    ] {
        let (status, body) = common::upload_via_server_session(
            &app,
            &token,
            "/api/v1/files",
            name,
            mime,
            content.as_bytes(),
        )
        .await;
        if status != 201 {
            panic!("upload {name} returned {status}: {body}");
        }
        if name == "report.pdf" {
            report_file_id = body["data"]["id"].as_i64();
        }
    }

    let report_file_id = report_file_id.expect("report upload should return file id");
    let delete_req = test::TestRequest::delete()
        .uri(&format!("/api/v1/files/{report_file_id}"))
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .to_request();
    let delete_resp = test::call_service(&app, delete_req).await;
    assert_eq!(delete_resp.status(), 200);

    let (recreate_status, body) = common::upload_via_server_session(
        &app,
        &token,
        "/api/v1/files",
        "report.pdf",
        "application/pdf",
        b"pdf content again",
    )
    .await;
    if recreate_status != 201 {
        panic!("recreate report.pdf returned {recreate_status}: {body}");
    }

    let mut documents_folder_id = None;
    for folder_name in ["Documents", "Photos"] {
        let req = test::TestRequest::post()
            .uri("/api/v1/folders")
            .insert_header(("Cookie", common::access_cookie_header(&token)))
            .insert_header(common::csrf_header_for(&token))
            .set_json(serde_json::json!({ "name": folder_name, "parent_id": null }))
            .to_request();
        let resp = test::call_service(&app, req).await;
        assert_eq!(resp.status(), 201);
        let body: Value = test::read_body_json(resp).await;
        if folder_name == "Documents" {
            documents_folder_id = body["data"]["id"].as_i64();
        }
    }

    let documents_folder_id = documents_folder_id.expect("Documents folder id should exist");
    let delete_folder_req = test::TestRequest::delete()
        .uri(&format!("/api/v1/folders/{documents_folder_id}"))
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .to_request();
    let delete_folder_resp = test::call_service(&app, delete_folder_req).await;
    assert_eq!(delete_folder_resp.status(), 200);

    let recreate_folder_req = test::TestRequest::post()
        .uri("/api/v1/folders")
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .set_json(serde_json::json!({ "name": "Documents", "parent_id": null }))
        .to_request();
    let recreate_folder_resp = test::call_service(&app, recreate_folder_req).await;
    let recreate_folder_status = recreate_folder_resp.status();
    if recreate_folder_status != 201 {
        let body = test::read_body(recreate_folder_resp).await;
        panic!(
            "recreate Documents folder returned {recreate_folder_status}: {}",
            String::from_utf8_lossy(&body)
        );
    }

    let search_req = test::TestRequest::get()
        .uri("/api/v1/search?q=rep")
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .to_request();
    let search_resp = test::call_service(&app, search_req).await;
    let search_status = search_resp.status();
    if search_status != 200 {
        let body = test::read_body(search_resp).await;
        panic!(
            "search returned {search_status}: {}",
            String::from_utf8_lossy(&body)
        );
    }
    let search_body: Value = test::read_body_json(search_resp).await;
    assert_eq!(search_body["data"]["total_files"], 1);
    assert_eq!(search_body["data"]["files"][0]["name"], "report.pdf");

    let short_search_req = test::TestRequest::get()
        .uri("/api/v1/search?q=r")
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .to_request();
    let short_search_resp = test::call_service(&app, short_search_req).await;
    let short_search_status = short_search_resp.status();
    if short_search_status != 200 {
        let body = test::read_body(short_search_resp).await;
        panic!(
            "short search returned {short_search_status}: {}",
            String::from_utf8_lossy(&body)
        );
    }
    let short_search_body: Value = test::read_body_json(short_search_resp).await;
    let short_search_files = short_search_body["data"]["files"]
        .as_array()
        .expect("short search files should be an array");
    assert!(
        short_search_body["data"]["total_files"]
            .as_u64()
            .expect("short search total should be numeric")
            >= 1
    );
    assert!(
        short_search_files
            .iter()
            .any(|file| file["name"] == "report.pdf"),
        "short search should include report.pdf: {short_search_body}"
    );

    let admin_user_search_req = test::TestRequest::get()
        .uri("/api/v1/admin/users?keyword=end-u")
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .to_request();
    let admin_user_search_resp = test::call_service(&app, admin_user_search_req).await;
    let admin_user_search_status = admin_user_search_resp.status();
    if admin_user_search_status != 200 {
        let body = test::read_body(admin_user_search_resp).await;
        panic!(
            "admin user search returned {admin_user_search_status}: {}",
            String::from_utf8_lossy(&body)
        );
    }
    let admin_user_search_body: Value = test::read_body_json(admin_user_search_resp).await;
    assert_eq!(admin_user_search_body["data"]["total"], 1);
    assert_eq!(
        admin_user_search_body["data"]["items"][0]["username"],
        "backend-user"
    );

    let folder_search_req = test::TestRequest::get()
        .uri("/api/v1/search?type=folder&q=doc")
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .to_request();
    let folder_search_resp = test::call_service(&app, folder_search_req).await;
    let folder_search_status = folder_search_resp.status();
    if folder_search_status != 200 {
        let body = test::read_body(folder_search_resp).await;
        panic!(
            "folder search returned {folder_search_status}: {}",
            String::from_utf8_lossy(&body)
        );
    }
    let folder_search_body: Value = test::read_body_json(folder_search_resp).await;
    assert_eq!(folder_search_body["data"]["total_folders"], 1);
    assert_eq!(
        folder_search_body["data"]["folders"][0]["name"],
        "Documents"
    );

    let overview_req = test::TestRequest::get()
        .uri("/api/v1/admin/overview?days=3&timezone=UTC&event_limit=1")
        .insert_header(("Cookie", common::access_cookie_header(&token)))
        .insert_header(common::csrf_header_for(&token))
        .to_request();
    let overview_resp = test::call_service(&app, overview_req).await;
    let overview_status = overview_resp.status();
    if overview_status != 200 {
        let body = test::read_body(overview_resp).await;
        panic!(
            "admin overview returned {overview_status}: {}",
            String::from_utf8_lossy(&body)
        );
    }
    let overview_body: Value = test::read_body_json(overview_resp).await;
    assert_eq!(overview_body["data"]["days"], 3);
    assert_eq!(overview_body["data"]["stats"]["total_users"], 2);
    assert_eq!(overview_body["data"]["stats"]["total_files"], 3);
    assert_eq!(overview_body["data"]["stats"]["uploads_today"], 4);

    let test_user =
        aster_drive::db::repository::user_repo::find_by_username(state.writer_db(), "testuser")
            .await
            .unwrap()
            .expect("backend smoke test user should exist");
    assert_revision_property_namespace_case_sensitivity(&state, backend, &app, &token, &test_user)
        .await;
    assert_batched_folder_copy_initial_revisions(&state, backend, &app, &token, test_user.id).await;

    let default_policy = aster_drive::db::repository::policy_repo::find_default(state.writer_db())
        .await
        .expect("default policy query should succeed")
        .expect("default policy should exist");
    let purge_impact =
        aster_drive::db::repository::file_repo::summarize_storage_policy_purge_impact(
            state.writer_db(),
            default_policy.id,
        )
        .await
        .expect("policy purge impact SQL should execute on the production backend");
    assert!(
        purge_impact.file_count > 0,
        "default-policy uploads should be included in forced-purge impact"
    );
    assert!(
        purge_impact.affected_revision_count >= purge_impact.file_count,
        "every affected file should contribute at least one active revision"
    );
}

#[actix_web::test]
async fn test_postgres_smoke_search_and_admin_overview() {
    let database_url = common::postgres_test_database_url().await;

    exercise_backend_smoke(&database_url, DbBackend::Postgres).await;
}

#[tokio::test]
async fn test_postgres_migrations_keep_bounded_backfills_with_single_connection_pool() {
    let database_url = common::postgres_empty_test_database_url().await;
    let config = aster_forge_db::DatabaseConfig {
        url: database_url.into(),
        pool_size: 1,
        retry_count: 0,
    };
    let database =
        aster_drive::db::connection::open(&config, &aster_drive_metrics::NoopMetrics::arc())
            .await
            .expect("single-connection PostgreSQL migration pool should connect")
            .writer()
            .clone();

    aster_drive::db::connection::migrate(
        &database,
        aster_forge_utils::id::RuntimeId::generate(),
        std::sync::Arc::new(aster_forge_utils::time::SystemClock),
    )
    .await
    .expect("dedicated migration connection must not deadlock the lock pool");
    // Current with nothing pending: every product migration recorded, none unknown, no gap.
    let history =
        aster_forge_db_migration::inspect_product_history::<aster_drive_migration::Migrator, _>(
            &database,
            &aster_drive_migration::database_migration_lock_options(),
        )
        .await
        .expect("single-connection PostgreSQL migration history should be readable");
    assert_eq!(
        history,
        aster_forge_db_migration::ProductHistory::Current {
            applied: aster_drive_migration::current_migration_names(),
            pending: Vec::new(),
        }
    );

    database
        .close()
        .await
        .expect("single-connection PostgreSQL migration pool should close");
}

/// Verify telemetry values survive the historical rename and rollback on the selected backend.
async fn assert_remote_node_telemetry_rename_round_trip(database_url: String, backend: DbBackend) {
    let config = aster_forge_db::DatabaseConfig {
        url: database_url.into(),
        pool_size: 1,
        retry_count: 0,
    };
    let database =
        aster_drive::db::connection::open(&config, &aster_drive_metrics::NoopMetrics::arc())
            .await
            .expect("database migration fixture should connect")
            .writer()
            .clone();
    let migrations = Migrator::migrations();
    let rename_index = migrations
        .iter()
        .position(|migration| migration.name() == "m20260821_000001_rename_remote_node_telemetry")
        .expect("remote-node telemetry rename migration should be registered");
    Migrator::up(
        &database,
        Some(u32::try_from(rename_index).expect("migration index should fit u32")),
    )
    .await
    .expect("database should migrate to the legacy telemetry schema");

    let enabled = if backend == DbBackend::Postgres {
        "TRUE"
    } else {
        "1"
    };
    let probe_at = if backend == DbBackend::MySql {
        "2026-08-20 01:02:03"
    } else {
        "2026-08-20T01:02:03Z"
    };
    let handshake_at = if backend == DbBackend::MySql {
        "2026-08-20 02:03:04"
    } else {
        "2026-08-20T02:03:04Z"
    };
    database
        .execute_unprepared(&format!(
            "INSERT INTO managed_followers \
             (name, base_url, access_key, secret_key, is_enabled, last_capabilities, \
              last_error, last_checked_at, tunnel_last_error, tunnel_last_seen_at, created_at, updated_at) \
             VALUES ('legacy-node', '', 'legacy-access', 'legacy-secret', {enabled}, '{{\"v\":1}}', \
                     'probe failed', '{probe_at}', 'tunnel failed', '{handshake_at}', \
                     '{probe_at}', '{probe_at}')"
        ))
        .await
        .expect("legacy telemetry fixture should insert");
    Migrator::up(&database, Some(1))
        .await
        .expect("database should apply telemetry rename");

    let row = database
        .query_one_raw(Statement::from_string(
            backend,
            "SELECT last_probe_error, last_probe_at, tunnel_runtime_error, tunnel_last_handshake_at \
             FROM managed_followers WHERE name = 'legacy-node'",
        ))
        .await
        .expect("renamed telemetry row should be queryable")
        .expect("renamed telemetry row should exist");
    assert_eq!(row.try_get_by_index::<String>(0).unwrap(), "probe failed");
    assert_eq!(
        row.try_get_by_index::<chrono::DateTime<chrono::Utc>>(1)
            .unwrap()
            .to_rfc3339(),
        "2026-08-20T01:02:03+00:00"
    );
    assert_eq!(row.try_get_by_index::<String>(2).unwrap(), "tunnel failed");
    assert_eq!(
        row.try_get_by_index::<chrono::DateTime<chrono::Utc>>(3)
            .unwrap()
            .to_rfc3339(),
        "2026-08-20T02:03:04+00:00"
    );

    Migrator::down(&database, Some(1))
        .await
        .expect("database should roll back telemetry rename");
    let row = database
        .query_one_raw(Statement::from_string(
            backend,
            "SELECT last_error, last_checked_at, tunnel_last_error, tunnel_last_seen_at \
             FROM managed_followers WHERE name = 'legacy-node'",
        ))
        .await
        .expect("legacy telemetry row should be queryable after rollback")
        .expect("legacy telemetry row should remain after rollback");
    assert_eq!(row.try_get_by_index::<String>(0).unwrap(), "probe failed");
    assert_eq!(
        row.try_get_by_index::<chrono::DateTime<chrono::Utc>>(1)
            .unwrap()
            .to_rfc3339(),
        "2026-08-20T01:02:03+00:00"
    );
    assert_eq!(row.try_get_by_index::<String>(2).unwrap(), "tunnel failed");
    assert_eq!(
        row.try_get_by_index::<chrono::DateTime<chrono::Utc>>(3)
            .unwrap()
            .to_rfc3339(),
        "2026-08-20T02:03:04+00:00"
    );
    database.close().await.expect("database should close");
}

#[tokio::test]
async fn test_postgres_remote_node_telemetry_rename_preserves_values() {
    assert_remote_node_telemetry_rename_round_trip(
        common::postgres_empty_test_database_url().await,
        DbBackend::Postgres,
    )
    .await;
}

#[actix_web::test]
async fn test_mysql_smoke_search_and_admin_overview() {
    let database_url = common::mysql_test_database_url().await;

    let config = aster_forge_db::DatabaseConfig {
        url: database_url.clone().into(),
        pool_size: 1,
        retry_count: 0,
    };
    let database =
        aster_drive::db::connection::open(&config, &aster_drive_metrics::NoopMetrics::arc())
            .await
            .expect("MySQL cache configuration test connection should succeed")
            .writer()
            .clone();
    let row = database
        .query_one_raw(Statement::from_string(
            DbBackend::MySql,
            "SELECT @@GLOBAL.table_definition_cache",
        ))
        .await
        .expect("MySQL table definition cache should be readable")
        .expect("MySQL table definition cache query should return one row");
    let table_definition_cache: u64 = row
        .try_get_by_index(0)
        .expect("MySQL table definition cache should be an unsigned integer");
    assert!(
        table_definition_cache >= aster_forge_test::mysql::MYSQL_TEST_TABLE_DEFINITION_CACHE,
        "MySQL table definition cache must cover parallel isolated test schemas"
    );
    database
        .close()
        .await
        .expect("MySQL cache configuration test connection should close cleanly");

    exercise_backend_smoke(&database_url, DbBackend::MySql).await;
}

#[actix_web::test]
async fn test_mysql_blob_publication_adopts_winner_after_snapshot_is_opened() {
    use aster_drive::db::repository::{file_repo, policy_repo};
    use sea_orm::{IsolationLevel, TransactionTrait};

    let database_url = common::mysql_test_database_url().await;
    let state = common::setup_with_database_url(&database_url).await;
    let db = state.writer_db();
    let policy = policy_repo::find_default(db).await.unwrap().unwrap();
    let config = aster_forge_db::DatabaseConfig {
        url: database_url.into(),
        pool_size: 1,
        retry_count: 0,
    };
    let competitor =
        aster_drive::db::connection::open(&config, &aster_drive_metrics::NoopMetrics::arc())
            .await
            .unwrap()
            .writer()
            .clone();

    for (hash, backing) in [
        ("shared-content", FileBlobBacking::Stored),
        (
            file_blob::Model::EMPTY_SHA256,
            FileBlobBacking::VirtualEmpty,
        ),
    ] {
        // A writable REPEATABLE READ transaction is the subject under test; the Forge read
        // snapshot is READ ONLY and cannot reproduce the losing writer.
        #[expect(
            clippy::disallowed_methods,
            reason = "reproduces a writable repeatable-read transaction that loses the race"
        )]
        let losing_txn = db
            .begin_with_config(Some(IsolationLevel::RepeatableRead), None)
            .await
            .unwrap();
        assert_eq!(
            file_blob::Entity::find().count(&losing_txn).await.unwrap(),
            0
        );

        let winner = match backing {
            FileBlobBacking::Stored => {
                file_repo::find_or_create_blob(
                    &competitor,
                    hash,
                    1,
                    policy.id,
                    "objects/winner",
                    state
                        .forge_stores
                        .clock
                        .now_unlocked(aster_forge_db::clock::WaitBound::NoLock)
                        .unwrap(),
                )
                .await
            }
            FileBlobBacking::VirtualEmpty => {
                file_repo::find_or_create_virtual_empty_blob(
                    &competitor,
                    hash,
                    policy.id,
                    state
                        .forge_stores
                        .clock
                        .now_unlocked(aster_forge_db::clock::WaitBound::NoLock)
                        .unwrap(),
                )
                .await
            }
        }
        .unwrap();
        assert!(winner.inserted);

        let adopted = match backing {
            FileBlobBacking::Stored => {
                file_repo::find_or_create_blob(
                    &losing_txn,
                    hash,
                    1,
                    policy.id,
                    "objects/loser",
                    state
                        .forge_stores
                        .clock
                        .now_unlocked(aster_forge_db::clock::WaitBound::NoLock)
                        .unwrap(),
                )
                .await
            }
            FileBlobBacking::VirtualEmpty => {
                file_repo::find_or_create_virtual_empty_blob(
                    &losing_txn,
                    hash,
                    policy.id,
                    state
                        .forge_stores
                        .clock
                        .now_unlocked(aster_forge_db::clock::WaitBound::NoLock)
                        .unwrap(),
                )
                .await
            }
        }
        .unwrap();
        assert!(!adopted.inserted);
        assert_eq!(adopted.model.id, winner.model.id);
        assert_eq!(adopted.model.storage_path, winner.model.storage_path);
        assert_eq!(adopted.model.ref_count, 2);
        aster_forge_db::transaction::commit(losing_txn)
            .await
            .unwrap();
        assert_eq!(
            file_repo::find_blob_by_id(db, winner.model.id)
                .await
                .unwrap()
                .ref_count,
            2
        );
        file_repo::delete_blob(db, winner.model.id).await.unwrap();
    }
}

/// #795 review: a writer whose REPEATABLE READ snapshot still shows a
/// generation as adoptable, after cleanup claimed it, must get back the
/// generation it inserted, not the claimed one its snapshot can also see.
#[actix_web::test]
async fn test_mysql_blob_publication_returns_its_own_generation_after_a_claim() {
    use aster_drive::db::repository::{file_repo, policy_repo};
    use sea_orm::{IsolationLevel, TransactionTrait};

    let database_url = common::mysql_test_database_url().await;
    let state = common::setup_with_database_url(&database_url).await;
    let db = state.writer_db();
    let policy = policy_repo::find_default(db).await.unwrap().unwrap();
    let config = aster_forge_db::DatabaseConfig {
        url: database_url.into(),
        pool_size: 1,
        retry_count: 0,
    };
    let competitor =
        aster_drive::db::connection::open(&config, &aster_drive_metrics::NoopMetrics::arc())
            .await
            .unwrap()
            .writer()
            .clone();

    for (hash, backing) in [
        ("claimed-content", FileBlobBacking::Stored),
        (
            file_blob::Model::EMPTY_SHA256,
            FileBlobBacking::VirtualEmpty,
        ),
    ] {
        let old_generation = match backing {
            FileBlobBacking::Stored => {
                file_repo::find_or_create_blob(
                    &competitor,
                    hash,
                    1,
                    policy.id,
                    "objects/old",
                    state
                        .forge_stores
                        .clock
                        .now_unlocked(aster_forge_db::clock::WaitBound::NoLock)
                        .unwrap(),
                )
                .await
            }
            FileBlobBacking::VirtualEmpty => {
                file_repo::find_or_create_virtual_empty_blob(
                    &competitor,
                    hash,
                    policy.id,
                    state
                        .forge_stores
                        .clock
                        .now_unlocked(aster_forge_db::clock::WaitBound::NoLock)
                        .unwrap(),
                )
                .await
            }
        }
        .unwrap()
        .model;

        #[expect(
            clippy::disallowed_methods,
            reason = "reproduces a writable repeatable-read transaction whose snapshot predates a claim"
        )]
        let publishing_txn = db
            .begin_with_config(Some(IsolationLevel::RepeatableRead), None)
            .await
            .unwrap();
        // Opens the snapshot while the old generation is still adoptable.
        assert_eq!(
            file_blob::Entity::find()
                .count(&publishing_txn)
                .await
                .unwrap(),
            1
        );
        // Cleanup claims the old generation and commits.
        competitor
            .execute_unprepared(&format!(
                "UPDATE file_blobs SET ref_count = -1, adoptable = NULL WHERE id = {}",
                old_generation.id
            ))
            .await
            .unwrap();

        let published = match backing {
            FileBlobBacking::Stored => {
                file_repo::find_or_create_blob(
                    &publishing_txn,
                    hash,
                    1,
                    policy.id,
                    "objects/new",
                    state
                        .forge_stores
                        .clock
                        .now_unlocked(aster_forge_db::clock::WaitBound::NoLock)
                        .unwrap(),
                )
                .await
            }
            FileBlobBacking::VirtualEmpty => {
                file_repo::find_or_create_virtual_empty_blob(
                    &publishing_txn,
                    hash,
                    policy.id,
                    state
                        .forge_stores
                        .clock
                        .now_unlocked(aster_forge_db::clock::WaitBound::NoLock)
                        .unwrap(),
                )
                .await
            }
        }
        .unwrap();
        assert!(published.inserted, "{backing:?}");
        assert_ne!(published.model.id, old_generation.id, "{backing:?}");
        assert_eq!(published.model.ref_count, 1, "{backing:?}");
        if backing == FileBlobBacking::Stored {
            assert_eq!(published.model.storage_path.as_deref(), Some("objects/new"));
        }
        aster_forge_db::transaction::commit(publishing_txn)
            .await
            .unwrap();
        file_repo::delete_blob(db, published.model.id)
            .await
            .unwrap();
        file_repo::delete_blob(db, old_generation.id).await.unwrap();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_mysql_concurrent_fresh_database_migrations_are_serialized() {
    let database_url = common::mysql_test_database_url().await;
    let config = aster_forge_db::DatabaseConfig {
        url: database_url.into(),
        pool_size: 1,
        retry_count: 0,
    };
    let database_a =
        aster_drive::db::connection::open(&config, &aster_drive_metrics::NoopMetrics::arc())
            .await
            .expect("first MySQL migration connection should succeed")
            .writer()
            .clone();
    let database_b =
        aster_drive::db::connection::open(&config, &aster_drive_metrics::NoopMetrics::arc())
            .await
            .expect("second MySQL migration connection should succeed")
            .writer()
            .clone();

    let (migration_a, migration_b) = tokio::join!(
        aster_drive::db::connection::migrate(
            &database_a,
            aster_forge_utils::id::RuntimeId::generate(),
            std::sync::Arc::new(aster_forge_utils::time::SystemClock)
        ),
        aster_drive::db::connection::migrate(
            &database_b,
            aster_forge_utils::id::RuntimeId::generate(),
            std::sync::Arc::new(aster_forge_utils::time::SystemClock)
        ),
    );
    migration_a.expect("first concurrent MySQL migration should succeed");
    migration_b.expect("second concurrent MySQL migration should succeed");

    // Current with nothing pending: every product migration recorded, none unknown, no gap.
    let history =
        aster_forge_db_migration::inspect_product_history::<aster_drive_migration::Migrator, _>(
            &database_a,
            &aster_drive_migration::database_migration_lock_options(),
        )
        .await
        .expect("concurrent MySQL migration history should be readable");
    assert_eq!(
        history,
        aster_forge_db_migration::ProductHistory::Current {
            applied: aster_drive_migration::current_migration_names(),
            pending: Vec::new(),
        }
    );

    database_a
        .close()
        .await
        .expect("first MySQL migration connection should close cleanly");
    database_b
        .close()
        .await
        .expect("second MySQL migration connection should close cleanly");
}

#[tokio::test]
async fn test_mysql_remote_node_telemetry_rename_preserves_values() {
    assert_remote_node_telemetry_rename_round_trip(
        common::mysql_empty_test_database_url().await,
        DbBackend::MySql,
    )
    .await;
}
