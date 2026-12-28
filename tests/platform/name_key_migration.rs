//! Integration tests: the live-name name key migration and its upgrade preflight.

use aster_drive_migration::{
    Alias, CurrentMigrator, Expr, ExprTrait as _, MigratorTrait, SchemaManager,
};
use aster_forge_db_migration::{
    ForgeMigrationsErrorKind, NameKeyColumns, NameKeyTable, PreflightConnection,
    run_product_migrations,
};
use aster_forge_validation::name_key::FoldedName;
use sea_orm::{
    ConnectionTrait, Database, DatabaseConnection, DbBackend, FromQueryResult, Statement, Value,
};

const ADD_NAME_KEYS_MIGRATION: &str = "m20261228_000003_add_name_keys";

struct BeforeNameKeyMigrator;

impl MigratorTrait for BeforeNameKeyMigrator {
    fn migrations() -> Vec<Box<dyn aster_drive_migration::MigrationTrait>> {
        let migrations = CurrentMigrator::migrations();
        let position = migrations
            .iter()
            .position(|migration| migration.name() == ADD_NAME_KEYS_MIGRATION)
            .expect("name key migration should be registered");
        migrations.into_iter().take(position).collect()
    }
}

fn live_names() -> NameKeyColumns {
    let space_kind = Expr::col(Alias::new("team_id")).is_null();
    let space_kind = Expr::case(space_kind, 0).finally(1);
    let space = Expr::case(
        Expr::col(Alias::new("team_id")).is_null(),
        Expr::col(Alias::new("owner_user_id")),
    )
    .finally(Expr::col(Alias::new("team_id")));
    let live = Expr::case(Expr::col(Alias::new("deleted_at")).is_null(), 1).finally(Expr::null());
    NameKeyColumns::new()
        .table(
            NameKeyTable::new("files", "id", "name", "name_key")
                .scope(space_kind.clone())
                .scope(space.clone())
                .scope(Expr::col(Alias::new("folder_id")).if_null(0))
                .scope(live.clone()),
        )
        .table(
            NameKeyTable::new("folders", "id", "name", "name_key")
                .scope(space_kind)
                .scope(space)
                .scope(Expr::col(Alias::new("parent_id")).if_null(0))
                .scope(live),
        )
}

async fn exec(db: &DatabaseConnection, sql: &str) -> Result<(), sea_orm::DbErr> {
    db.execute_raw(Statement::from_string(DbBackend::Sqlite, sql))
        .await
        .map(|_| ())
}

async fn seed_collisions(db: &DatabaseConnection) {
    for sql in [
        "INSERT INTO aster_forge_auth_accounts (id, public_id, username, email, status, must_change_password, session_version, created_at, updated_at) \
         VALUES (7, 'public-migration-7', 'migration7', 'migration7@example.com', 'active', 0, 0, CURRENT_TIMESTAMP, CURRENT_TIMESTAMP)",
        "INSERT INTO account_profiles (id, created_at, updated_at) VALUES (7, CURRENT_TIMESTAMP, CURRENT_TIMESTAMP)",
        "INSERT INTO storage_policies (id, name, connector_id, storage_config, max_file_size, allowed_types, is_default, chunk_size, created_at, updated_at) \
         VALUES (1, 'migration-policy', 'asterdrive.storage.local', '{}', 0, '[]', 0, 0, CURRENT_TIMESTAMP, CURRENT_TIMESTAMP)",
        "INSERT INTO file_blobs (id, hash, size, policy_id, storage_path, created_at, updated_at) \
         VALUES (1, 'migration-hash', 0, 1, 'migration/1', CURRENT_TIMESTAMP, CURRENT_TIMESTAMP)",
        "INSERT INTO folders (id, name, parent_id, team_id, owner_user_id, created_by_username, created_at, updated_at, deleted_at) VALUES \
         (1, 'Docs', NULL, NULL, 7, 'migration', CURRENT_TIMESTAMP, CURRENT_TIMESTAMP, NULL), \
         (2, 'DOCS', NULL, NULL, 7, 'migration', CURRENT_TIMESTAMP, CURRENT_TIMESTAMP, NULL), \
         (3, 'Docs', NULL, NULL, 7, 'migration', CURRENT_TIMESTAMP, CURRENT_TIMESTAMP, CURRENT_TIMESTAMP), \
         (4, 'Docs', NULL, NULL, 7, 'migration', CURRENT_TIMESTAMP, CURRENT_TIMESTAMP, CURRENT_TIMESTAMP), \
         (10, 'Parent', NULL, NULL, 7, 'migration', CURRENT_TIMESTAMP, CURRENT_TIMESTAMP, NULL), \
         (11, 'caf\u{00e9}', 10, NULL, 7, 'migration', CURRENT_TIMESTAMP, CURRENT_TIMESTAMP, NULL), \
         (12, 'cafe\u{0301}', 10, NULL, 7, 'migration', CURRENT_TIMESTAMP, CURRENT_TIMESTAMP, NULL), \
         (20, 'Other', 10, NULL, 7, 'migration', CURRENT_TIMESTAMP, CURRENT_TIMESTAMP, NULL)",
        "INSERT INTO files (id, name, folder_id, team_id, blob_id, size, owner_user_id, created_by_username, mime_type, created_at, updated_at, deleted_at) VALUES \
         (100, 'report.txt', NULL, NULL, 1, 0, 7, 'migration', 'text/plain', CURRENT_TIMESTAMP, CURRENT_TIMESTAMP, NULL), \
         (101, 'REPORT.TXT', NULL, NULL, 1, 0, 7, 'migration', 'text/plain', CURRENT_TIMESTAMP, CURRENT_TIMESTAMP, NULL), \
         (102, 'report.txt', NULL, NULL, 1, 0, 7, 'migration', 'text/plain', CURRENT_TIMESTAMP, CURRENT_TIMESTAMP, CURRENT_TIMESTAMP), \
         (103, 'report.txt', NULL, NULL, 1, 0, 7, 'migration', 'text/plain', CURRENT_TIMESTAMP, CURRENT_TIMESTAMP, CURRENT_TIMESTAMP), \
         (110, 'x.txt', 10, NULL, 1, 0, 7, 'migration', 'text/plain', CURRENT_TIMESTAMP, CURRENT_TIMESTAMP, NULL), \
         (111, 'X.TXT', 10, NULL, 1, 0, 7, 'migration', 'text/plain', CURRENT_TIMESTAMP, CURRENT_TIMESTAMP, NULL)",
    ] {
        exec(db, sql).await.expect("fixture rows should insert");
    }
}

#[tokio::test]
async fn name_key_preflight_lists_root_nested_and_trash_groups_then_migrates() {
    let db = Database::connect("sqlite::memory:")
        .await
        .expect("SQLite test database should connect");
    exec(&db, "PRAGMA foreign_keys = OFF")
        .await
        .expect("foreign keys should stay off for the file fixtures");
    run_product_migrations::<BeforeNameKeyMigrator>(
        &db,
        aster_drive_migration::forge_migrations(),
        &aster_drive_migration::database_migration_lock_options(),
        aster_drive_migration::system_clock(),
    )
    .await
    .expect("schema before the name key migration should apply");
    seed_collisions(&db).await;

    let manager = SchemaManager::new(&db);
    let refusal = live_names()
        .check(&PreflightConnection::new(&manager))
        .await
        .expect("name key check should run")
        .expect("fixture duplicates should be refused");
    type CollisionGroup<'a> = (&'a str, Vec<i64>, Vec<i64>, Vec<String>);
    let groups: Vec<CollisionGroup<'_>> = refusal
        .collisions
        .into_iter()
        .map(|collision| {
            (
                collision.table,
                collision.scope,
                collision.rows.iter().map(|row| row.id).collect(),
                collision.rows.into_iter().map(|row| row.name).collect(),
            )
        })
        .collect();
    assert_eq!(
        groups,
        vec![
            (
                "files",
                vec![0, 7, 0, 1],
                vec![100, 101],
                vec!["report.txt".to_owned(), "REPORT.TXT".to_owned()],
            ),
            (
                "files",
                vec![0, 7, 10, 1],
                vec![110, 111],
                vec!["x.txt".to_owned(), "X.TXT".to_owned()],
            ),
            (
                "folders",
                vec![0, 7, 0, 1],
                vec![1, 2],
                vec!["Docs".to_owned(), "DOCS".to_owned()],
            ),
            (
                "folders",
                vec![0, 7, 10, 1],
                vec![11, 12],
                vec!["caf\u{00e9}".to_owned(), "cafe\u{0301}".to_owned()],
            ),
        ]
    );

    let error = run_product_migrations::<CurrentMigrator>(
        &db,
        aster_drive_migration::forge_migrations(),
        &aster_drive_migration::database_migration_lock_options(),
        aster_drive_migration::system_clock(),
    )
    .await
    .expect_err("the upgrade should refuse duplicate names before changing the schema");
    assert_eq!(error.kind(), ForgeMigrationsErrorKind::RefusedData);
    let detail = error.operator_detail().to_string();
    assert!(detail.contains("Rename the listed rows"), "{detail}");
    assert!(detail.contains("REPORT.TXT"), "{detail}");
    assert!(detail.contains("DOCS"), "{detail}");
    assert!(
        !manager.has_column("folders", "name_key").await.unwrap(),
        "a refused preflight must not add the key column"
    );

    for sql in [
        "UPDATE files SET name = 'report-renamed.txt' WHERE id = 101",
        "UPDATE files SET name = 'x-renamed.txt' WHERE id = 111",
        "UPDATE folders SET name = 'Docs-renamed' WHERE id = 2",
        "UPDATE folders SET name = 'cafe-renamed' WHERE id = 12",
    ] {
        exec(&db, sql)
            .await
            .expect("duplicate resolution should update");
    }

    run_product_migrations::<CurrentMigrator>(
        &db,
        aster_drive_migration::forge_migrations(),
        &aster_drive_migration::database_migration_lock_options(),
        aster_drive_migration::system_clock(),
    )
    .await
    .expect("the upgrade should apply once duplicate names are renamed");

    for table in ["files", "folders"] {
        assert!(
            manager.has_column(table, "name_key").await.unwrap(),
            "{table} should carry name_key"
        );
        let rows = db
            .query_all_raw(Statement::from_string(
                DbBackend::Sqlite,
                format!("SELECT id, name, name_key FROM {table} ORDER BY id"),
            ))
            .await
            .expect("migrated name keys should query");
        assert!(!rows.is_empty());
        for row in rows {
            let name: String = row.try_get_by_index(1).unwrap();
            let key: Vec<u8> = row.try_get_by_index(2).unwrap();
            assert_eq!(
                key,
                FoldedName::new(&name).key().as_bytes(),
                "{table} key for {name}"
            );
        }
    }
    let kept: String = db
        .query_one_raw(Statement::from_string(
            DbBackend::Sqlite,
            "SELECT name FROM folders WHERE id = 1",
        ))
        .await
        .unwrap()
        .unwrap()
        .try_get_by_index(0)
        .unwrap();
    assert_eq!(kept, "Docs", "the user spelling must be kept");
    let trash_count: i64 = db
        .query_one_raw(Statement::from_string(
            DbBackend::Sqlite,
            "SELECT COUNT(*) FROM folders WHERE id IN (3, 4) AND name_key IS NOT NULL",
        ))
        .await
        .unwrap()
        .unwrap()
        .try_get_by_index(0)
        .unwrap();
    assert_eq!(trash_count, 2, "trash duplicates still receive keys");

    let index_sql: String = db
        .query_one_raw(Statement::from_string(
            DbBackend::Sqlite,
            "SELECT sql FROM sqlite_master WHERE type = 'index' AND name = 'idx_folders_unique_live_name'",
        ))
        .await
        .unwrap()
        .expect("the live folder unique index should exist")
        .try_get_by_index(0)
        .unwrap();
    let index_sql = index_sql.to_ascii_lowercase();
    for fragment in [
        "name_key",
        "team_id is null",
        "owner_user_id",
        "coalesce(parent_id, 0)",
        "deleted_at is null",
    ] {
        assert!(
            index_sql.contains(fragment),
            "{fragment} missing: {index_sql}"
        );
    }
    assert!(!index_sql.contains(", name,"), "{index_sql}");

    let duplicate = "INSERT INTO folders (id, name, parent_id, team_id, owner_user_id, created_by_username, created_at, updated_at) \
                     VALUES (500, 'docs', NULL, NULL, 7, 'migration', CURRENT_TIMESTAMP, CURRENT_TIMESTAMP)";
    assert!(
        exec(&db, duplicate).await.is_err(),
        "the live unique index must reject a case-only duplicate"
    );
    let accented = "INSERT INTO folders (id, name, parent_id, team_id, owner_user_id, created_by_username, created_at, updated_at) \
                    VALUES (501, 'cafe\u{0301}', 10, NULL, 7, 'migration', CURRENT_TIMESTAMP, CURRENT_TIMESTAMP)";
    assert!(
        exec(&db, accented).await.is_err(),
        "the live unique index must reject an NFD duplicate of an existing NFC name"
    );
    let trailing_key = FoldedName::new("Docs ").key();
    db.execute_raw(Statement::from_sql_and_values(
        DbBackend::Sqlite,
        "INSERT INTO folders (id, name, name_key, parent_id, team_id, owner_user_id, created_by_username, created_at, updated_at) \
         VALUES (502, ?, ?, NULL, NULL, 7, 'migration', CURRENT_TIMESTAMP, CURRENT_TIMESTAMP)",
        [
            Value::String(Some("Docs ".to_owned())),
            Value::Bytes(Some(trailing_key.as_bytes().to_vec())),
        ],
    ))
    .await
    .expect("trailing space is a different name in the key rule");

    for table in ["files", "folders"] {
        let not_null: i32 = db
            .query_all_raw(Statement::from_string(
                DbBackend::Sqlite,
                format!("PRAGMA table_info('{table}')"),
            ))
            .await
            .unwrap()
            .into_iter()
            .find(|row| row.try_get_by_index::<String>(1).unwrap() == "name_key")
            .expect("name_key column should exist")
            .try_get_by_index(3)
            .unwrap();
        assert_eq!(not_null, 1, "{table}.name_key should be NOT NULL");
    }
}

/// Manual measurement for the upgrade checklist: seeds one million live files, runs the
/// remaining migrations, and prints the wall-clock time. Not part of the default suite.
#[tokio::test]
#[ignore = "one-million-row migration measurement; run manually with --ignored"]
async fn name_key_migration_million_row_measurement() {
    let db = Database::connect("sqlite::memory:")
        .await
        .expect("SQLite test database should connect");
    exec(&db, "PRAGMA foreign_keys = OFF")
        .await
        .expect("foreign keys should stay off for the fixture");
    run_product_migrations::<BeforeNameKeyMigrator>(
        &db,
        aster_drive_migration::forge_migrations(),
        &aster_drive_migration::database_migration_lock_options(),
        aster_drive_migration::system_clock(),
    )
    .await
    .expect("schema before the name key migration should apply");
    for sql in [
        "INSERT INTO aster_forge_auth_accounts (id, public_id, username, email, status, must_change_password, session_version, created_at, updated_at) \
         VALUES (7, 'public-migration-7', 'migration7', 'migration7@example.com', 'active', 0, 0, CURRENT_TIMESTAMP, CURRENT_TIMESTAMP)",
        "INSERT INTO account_profiles (id, created_at, updated_at) VALUES (7, CURRENT_TIMESTAMP, CURRENT_TIMESTAMP)",
        "INSERT INTO storage_policies (id, name, connector_id, storage_config, max_file_size, allowed_types, is_default, chunk_size, created_at, updated_at) \
         VALUES (1, 'migration-policy', 'asterdrive.storage.local', '{}', 0, '[]', 0, 0, CURRENT_TIMESTAMP, CURRENT_TIMESTAMP)",
        "INSERT INTO file_blobs (id, hash, size, policy_id, storage_path, created_at, updated_at) \
         VALUES (1, 'migration-hash', 0, 1, 'migration/1', CURRENT_TIMESTAMP, CURRENT_TIMESTAMP)",
    ] {
        exec(&db, sql).await.expect("fixture should insert");
    }
    let seeded = std::time::Instant::now();
    exec(
        &db,
        "WITH RECURSIVE n(x) AS (VALUES(1) UNION ALL SELECT x + 1 FROM n WHERE x < 1000000) \
         INSERT INTO files (id, name, folder_id, team_id, blob_id, size, owner_user_id, created_by_username, mime_type, created_at, updated_at) \
         SELECT x, 'file-' || printf('%07d', x) || '.txt', NULL, NULL, 1, 0, 7, 'migration', 'text/plain', CURRENT_TIMESTAMP, CURRENT_TIMESTAMP FROM n",
    )
    .await
    .expect("one million fixture files should insert");
    let seed_elapsed = seeded.elapsed();

    let started = std::time::Instant::now();
    run_product_migrations::<CurrentMigrator>(
        &db,
        aster_drive_migration::forge_migrations(),
        &aster_drive_migration::database_migration_lock_options(),
        aster_drive_migration::system_clock(),
    )
    .await
    .expect("the million-row name key migration should apply");
    let migration_elapsed = started.elapsed();
    let count: i64 = db
        .query_one_raw(Statement::from_string(
            DbBackend::Sqlite,
            "SELECT COUNT(*) FROM files WHERE name_key IS NOT NULL",
        ))
        .await
        .unwrap()
        .unwrap()
        .try_get_by_index(0)
        .unwrap();
    assert_eq!(count, 1_000_000);
    println!(
        "name_key migration: 1,000,000 files rows seeded in {seed_elapsed:?}, migrated in {migration_elapsed:?}"
    );
}

/// Loads a file through its entity on a schema that predates `name_key`: the revision
/// repository ignores the key, and the zero key only lets the historical row map onto the
/// current entity without rewriting the migration fixture.
pub(super) async fn load_file_before_name_key(
    db: &DatabaseConnection,
    id: i64,
) -> aster_drive_model::entities::file::Model {
    let zero_key = match db.get_database_backend() {
        DbBackend::Sqlite => "X'00000000000000000000000000000000'".to_string(),
        DbBackend::Postgres => "'\\x00000000000000000000000000000000'::bytea".to_string(),
        DbBackend::MySql => "UNHEX('00000000000000000000000000000000')".to_string(),
        other => panic!("unsupported backend for the historical file fixture: {other:?}"),
    };
    aster_drive_model::entities::file::Model::find_by_statement(Statement::from_string(
        db.get_database_backend(),
        format!(
            "SELECT *, NULL AS modified_by_user_id, NULL AS modified_by_username, \
             NULL AS modified_at, {zero_key} AS name_key FROM files WHERE id = {id}"
        ),
    ))
    .one(db)
    .await
    .expect("historical file should load")
    .expect("historical file should exist")
}
