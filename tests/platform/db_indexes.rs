//! 集成测试：`db_indexes`。

use crate::common;

use std::collections::HashSet;

use sea_orm::{ConnectionTrait, DatabaseConnection, DbBackend, Statement};

async fn explain_query_plan(db: &DatabaseConnection, sql: &str) -> Vec<String> {
    db.query_all_raw(Statement::from_string(
        DbBackend::Sqlite,
        format!("EXPLAIN QUERY PLAN {sql}"),
    ))
    .await
    .unwrap()
    .into_iter()
    .map(|row| row.try_get_by_index::<String>(3).unwrap())
    .collect()
}

async fn explain_backend_plan(db: &DatabaseConnection, sql: &str) -> Vec<String> {
    let (statement, detail_index) = match db.get_database_backend() {
        DbBackend::Sqlite => (
            Statement::from_string(DbBackend::Sqlite, format!("EXPLAIN QUERY PLAN {sql}")),
            3,
        ),
        DbBackend::Postgres => (
            Statement::from_string(DbBackend::Postgres, format!("EXPLAIN (FORMAT TEXT) {sql}")),
            0,
        ),
        DbBackend::MySql => (
            Statement::from_string(DbBackend::MySql, format!("EXPLAIN FORMAT=JSON {sql}")),
            0,
        ),
        backend => panic!("unsupported database backend for query plan: {backend:?}"),
    };
    db.query_all_raw(statement)
        .await
        .unwrap()
        .into_iter()
        .map(|row| row.try_get_by_index::<String>(detail_index).unwrap())
        .collect()
}

fn skip_unless_sqlite(db: &DatabaseConnection) -> bool {
    db.get_database_backend() == DbBackend::Sqlite
}

fn assert_uses_index(plan: &[String], index: &str, table: &str) {
    assert!(
        plan.iter().any(|detail| detail.contains(index)),
        "expected planner to use {index}, got {plan:?}"
    );
    assert!(
        !plan
            .iter()
            .any(|detail| detail.contains(&format!("SCAN {table}"))),
        "expected planner to avoid scanning {table}, got {plan:?}"
    );
}

fn assert_no_temp_btree(plan: &[String]) {
    assert!(
        !plan
            .iter()
            .any(|detail| detail.contains("USE TEMP B-TREE FOR ORDER BY")),
        "expected planner to avoid temp ORDER BY b-tree, got {plan:?}"
    );
}

fn assert_uses_virtual_table(plan: &[String], virtual_table: &str, base_table: &str) {
    assert!(
        plan.iter().any(|detail| {
            detail.contains(virtual_table) && detail.contains("VIRTUAL TABLE INDEX")
        }),
        "expected planner to use virtual table {virtual_table}, got {plan:?}"
    );
    assert!(
        !plan
            .iter()
            .any(|detail| detail.starts_with(&format!("SCAN {base_table} "))),
        "expected planner to avoid full scanning {base_table}, got {plan:?}"
    );
}

#[actix_web::test]
async fn test_virtual_empty_and_idempotency_maintenance_queries_use_indexes() {
    let state = common::setup().await;
    if !skip_unless_sqlite(state.writer_db()) {
        return;
    }

    let virtual_empty_lookup = explain_query_plan(
        state.writer_db(),
        "SELECT id, hash, size, policy_id, storage_path, backing, thumbnail_path, \
                thumbnail_processor, thumbnail_version, ref_count, created_at, updated_at \
         FROM file_blobs \
         WHERE hash = 'e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855' \
           AND policy_id = 1 \
           AND backing = 'virtual_empty' \
         LIMIT 1",
    )
    .await;
    assert_uses_index(
        &virtual_empty_lookup,
        "idx_file_blobs_hash_policy_backing_adoptable",
        "file_blobs",
    );

    let expired_idempotency_batch = explain_query_plan(
        state.writer_db(),
        "SELECT id FROM file_create_idempotencies \
         WHERE expires_at <= '2099-01-01T00:00:00Z' \
         ORDER BY expires_at, id \
         LIMIT 1000",
    )
    .await;
    assert_uses_index(
        &expired_idempotency_batch,
        "idx_file_create_idempotencies_expiry",
        "file_create_idempotencies",
    );
    assert_no_temp_btree(&expired_idempotency_batch);
}

#[actix_web::test]
async fn test_directory_lookup_indexes_cover_listing_and_duplicate_name_queries() {
    let state = common::setup().await;
    if !skip_unless_sqlite(state.writer_db()) {
        return;
    }

    let folder_listing = explain_query_plan(
        state.writer_db(),
        "SELECT * FROM folders \
         WHERE owner_user_id = 1 AND deleted_at IS NULL AND parent_id = 2 \
         ORDER BY name",
    )
    .await;
    assert_uses_index(
        &folder_listing,
        "idx_folders_owner_deleted_parent_name",
        "folders",
    );
    assert_no_temp_btree(&folder_listing);

    let file_listing = explain_query_plan(
        state.writer_db(),
        "SELECT * FROM files \
         WHERE owner_user_id = 1 AND deleted_at IS NULL AND folder_id = 2 \
         ORDER BY name",
    )
    .await;
    assert_uses_index(
        &file_listing,
        "idx_files_owner_deleted_folder_name",
        "files",
    );
    assert_no_temp_btree(&file_listing);

    let folder_duplicate = explain_query_plan(
        state.writer_db(),
        "SELECT * FROM folders \
         WHERE owner_user_id = 1 AND name = 'dup' AND deleted_at IS NULL AND parent_id = 2",
    )
    .await;
    assert_uses_index(
        &folder_duplicate,
        "idx_folders_owner_deleted_parent_name",
        "folders",
    );

    let folder_duplicate_batch = explain_query_plan(
        state.writer_db(),
        "SELECT * FROM folders \
         WHERE owner_user_id = 1 AND name IN ('dup', 'other') AND deleted_at IS NULL AND parent_id = 2",
    )
    .await;
    assert_uses_index(
        &folder_duplicate_batch,
        "idx_folders_owner_deleted_parent_name",
        "folders",
    );

    let file_duplicate = explain_query_plan(
        state.writer_db(),
        "SELECT * FROM files \
         WHERE owner_user_id = 1 AND name = 'dup' AND deleted_at IS NULL AND folder_id = 2",
    )
    .await;
    assert_uses_index(
        &file_duplicate,
        "idx_files_owner_deleted_folder_name",
        "files",
    );

    let file_duplicate_batch = explain_query_plan(
        state.writer_db(),
        "SELECT * FROM files \
         WHERE owner_user_id = 1 AND name IN ('dup', 'other') AND deleted_at IS NULL AND folder_id = 2",
    )
    .await;
    assert_uses_index(
        &file_duplicate_batch,
        "idx_files_owner_deleted_folder_name",
        "files",
    );
}

#[actix_web::test]
async fn test_trash_pagination_indexes_cover_deleted_item_queries() {
    let state = common::setup().await;
    if !skip_unless_sqlite(state.writer_db()) {
        return;
    }

    let folder_trash = explain_query_plan(
        state.writer_db(),
        "SELECT * FROM folders \
         WHERE owner_user_id = 1 \
           AND deleted_at IS NOT NULL \
           AND (parent_id IS NULL OR NOT EXISTS ( \
                SELECT 1 FROM folders p \
                WHERE p.id = folders.parent_id AND p.deleted_at IS NOT NULL \
           )) \
         ORDER BY deleted_at DESC \
         LIMIT 50 OFFSET 0",
    )
    .await;
    assert_uses_index(&folder_trash, "idx_folders_owner_deleted_at_id", "folders");
    assert_no_temp_btree(&folder_trash);

    let file_trash = explain_query_plan(
        state.writer_db(),
        "SELECT * FROM files \
         WHERE owner_user_id = 1 \
           AND deleted_at IS NOT NULL \
           AND (folder_id IS NULL OR NOT EXISTS ( \
                SELECT 1 FROM folders f2 \
                WHERE f2.id = files.folder_id AND f2.deleted_at IS NOT NULL \
           )) \
         ORDER BY deleted_at DESC, id ASC \
         LIMIT 50",
    )
    .await;
    assert_uses_index(&file_trash, "idx_files_owner_deleted_at_id", "files");
    assert_no_temp_btree(&file_trash);
}

#[actix_web::test]
async fn test_folder_tree_keyset_indexes_cover_personal_and_team_scans() {
    let state = common::setup().await;
    if !skip_unless_sqlite(state.writer_db()) {
        return;
    }

    let queries = [
        (
            "personal folders active",
            "idx_folders_owner_team_parent_deleted_id",
            "folders",
            "SELECT id FROM folders WHERE owner_user_id = 1 AND team_id IS NULL AND parent_id = 2 AND deleted_at IS NULL AND id > 10 ORDER BY id LIMIT 512",
        ),
        (
            "personal folders restore",
            "idx_folders_owner_team_parent_id",
            "folders",
            "SELECT id FROM folders WHERE owner_user_id = 1 AND team_id IS NULL AND parent_id = 2 AND id > 10 ORDER BY id LIMIT 512",
        ),
        (
            "team folders active",
            "idx_folders_team_parent_deleted_id",
            "folders",
            "SELECT id FROM folders WHERE team_id = 1 AND parent_id = 2 AND deleted_at IS NULL AND id > 10 ORDER BY id LIMIT 512",
        ),
        (
            "team folders restore",
            "idx_folders_team_parent_id",
            "folders",
            "SELECT id FROM folders WHERE team_id = 1 AND parent_id = 2 AND id > 10 ORDER BY id LIMIT 512",
        ),
        (
            "personal files active",
            "idx_files_owner_team_folder_deleted_id",
            "files",
            "SELECT id FROM files WHERE owner_user_id = 1 AND team_id IS NULL AND folder_id = 2 AND deleted_at IS NULL AND id > 10 ORDER BY id LIMIT 512",
        ),
        (
            "personal files restore",
            "idx_files_owner_team_folder_id",
            "files",
            "SELECT id FROM files WHERE owner_user_id = 1 AND team_id IS NULL AND folder_id = 2 AND id > 10 ORDER BY id LIMIT 512",
        ),
        (
            "team files active",
            "idx_files_team_folder_deleted_id",
            "files",
            "SELECT id FROM files WHERE team_id = 1 AND folder_id = 2 AND deleted_at IS NULL AND id > 10 ORDER BY id LIMIT 512",
        ),
        (
            "team files restore",
            "idx_files_team_folder_id",
            "files",
            "SELECT id FROM files WHERE team_id = 1 AND folder_id = 2 AND id > 10 ORDER BY id LIMIT 512",
        ),
    ];

    for (name, index, table, sql) in queries {
        let plan = explain_query_plan(state.writer_db(), sql).await;
        assert_uses_index(&plan, index, table);
        assert_no_temp_btree(&plan);
        assert!(
            !plan.iter().any(|detail| detail.contains("SCAN")),
            "{name} should use a bounded keyset scan, got {plan:?}"
        );
    }
}

#[actix_web::test]
async fn test_sqlite_folder_tree_keyset_index_removes_scan_plan() {
    let state = common::setup().await;
    if !skip_unless_sqlite(state.writer_db()) {
        return;
    }

    let query = "SELECT id FROM files WHERE owner_user_id = 1 AND team_id IS NULL AND folder_id = 2 AND deleted_at IS NULL AND id > 10 ORDER BY id LIMIT 512";
    let indexed = explain_query_plan(state.writer_db(), query).await;
    assert_uses_index(&indexed, "idx_files_owner_team_folder_deleted_id", "files");

    state
        .writer_db()
        .execute_unprepared(
            "DROP INDEX idx_files_owner_team_folder_deleted_id; DROP INDEX idx_files_owner_team_folder_id",
        )
        .await
        .unwrap();
    // Change the SQL text to bypass SQLite's prepared-statement cache after the schema change.
    let unindexed = explain_query_plan(
        state.writer_db(),
        "SELECT id FROM files /* unindexed */ WHERE owner_user_id = 1 AND team_id IS NULL AND folder_id = 2 AND deleted_at IS NULL AND id > 10 ORDER BY id LIMIT 512",
    )
    .await;
    assert!(
        !unindexed
            .iter()
            .any(|detail| detail.contains("folder_id=?")),
        "without the keyset indexes SQLite cannot constrain folder_id in the index range: {unindexed:?}"
    );
}

/// Verify that every production database accepts the folder-tree keyset indexes and can plan
/// the same cursor predicates against them.
#[actix_web::test]
async fn test_folder_tree_keyset_indexes_cover_database_matrix() {
    let state = common::setup().await;
    let backend = state.writer_db().get_database_backend();
    if backend == DbBackend::Sqlite {
        return;
    }

    let mut statements = Vec::new();
    match backend {
        DbBackend::Postgres => {
            state
                .writer_db()
                .execute_unprepared("SET enable_seqscan = off")
                .await
                .unwrap();
            statements.extend([
                ("idx_folders_owner_team_parent_id", "folders", "SELECT id FROM folders WHERE owner_user_id = 1 AND team_id IS NULL AND parent_id = 2 AND id > 10 ORDER BY id LIMIT 512"),
                ("idx_folders_owner_team_parent_deleted_id", "folders", "SELECT id FROM folders WHERE owner_user_id = 1 AND team_id IS NULL AND parent_id = 2 AND deleted_at IS NULL AND id > 10 ORDER BY id LIMIT 512"),
                ("idx_folders_team_parent_id", "folders", "SELECT id FROM folders WHERE team_id = 1 AND parent_id = 2 AND id > 10 ORDER BY id LIMIT 512"),
                ("idx_folders_team_parent_deleted_id", "folders", "SELECT id FROM folders WHERE team_id = 1 AND parent_id = 2 AND deleted_at IS NULL AND id > 10 ORDER BY id LIMIT 512"),
                ("idx_files_owner_team_folder_id", "files", "SELECT id FROM files WHERE owner_user_id = 1 AND team_id IS NULL AND folder_id = 2 AND id > 10 ORDER BY id LIMIT 512"),
                ("idx_files_owner_team_folder_deleted_id", "files", "SELECT id FROM files WHERE owner_user_id = 1 AND team_id IS NULL AND folder_id = 2 AND deleted_at IS NULL AND id > 10 ORDER BY id LIMIT 512"),
                ("idx_files_team_folder_id", "files", "SELECT id FROM files WHERE team_id = 1 AND folder_id = 2 AND id > 10 ORDER BY id LIMIT 512"),
                ("idx_files_team_folder_deleted_id", "files", "SELECT id FROM files WHERE team_id = 1 AND folder_id = 2 AND deleted_at IS NULL AND id > 10 ORDER BY id LIMIT 512"),
            ]);
            let indexes = state
                .writer_db()
                .query_all_raw(Statement::from_string(
                    DbBackend::Postgres,
                    "SELECT indexname FROM pg_indexes WHERE schemaname = current_schema() AND (indexname LIKE 'idx_%_parent%_id' OR indexname LIKE 'idx_%_folder%_id')",
                ))
                .await
                .unwrap()
                .into_iter()
                .filter_map(|row| row.try_get_by_index::<String>(0).ok())
                .collect::<HashSet<_>>();
            for index in [
                "idx_folders_owner_team_parent_id",
                "idx_folders_owner_team_parent_deleted_id",
                "idx_folders_team_parent_id",
                "idx_folders_team_parent_deleted_id",
                "idx_files_owner_team_folder_id",
                "idx_files_owner_team_folder_deleted_id",
                "idx_files_team_folder_id",
                "idx_files_team_folder_deleted_id",
            ] {
                assert!(
                    indexes.contains(index),
                    "PostgreSQL migration should create {index}"
                );
            }
        }
        DbBackend::MySql => {
            statements.extend([
                ("idx_folders_owner_team_parent_id", "folders", "SELECT id FROM folders USE INDEX (idx_folders_owner_team_parent_id) WHERE owner_user_id = 1 AND team_id IS NULL AND parent_id = 2 AND id > 10 ORDER BY id LIMIT 512"),
                ("idx_folders_owner_team_parent_deleted_id", "folders", "SELECT id FROM folders USE INDEX (idx_folders_owner_team_parent_deleted_id) WHERE owner_user_id = 1 AND team_id IS NULL AND parent_id = 2 AND deleted_at IS NULL AND id > 10 ORDER BY id LIMIT 512"),
                ("idx_folders_team_parent_id", "folders", "SELECT id FROM folders USE INDEX (idx_folders_team_parent_id) WHERE team_id = 1 AND parent_id = 2 AND id > 10 ORDER BY id LIMIT 512"),
                ("idx_folders_team_parent_deleted_id", "folders", "SELECT id FROM folders USE INDEX (idx_folders_team_parent_deleted_id) WHERE team_id = 1 AND parent_id = 2 AND deleted_at IS NULL AND id > 10 ORDER BY id LIMIT 512"),
                ("idx_files_owner_team_folder_id", "files", "SELECT id FROM files USE INDEX (idx_files_owner_team_folder_id) WHERE owner_user_id = 1 AND team_id IS NULL AND folder_id = 2 AND id > 10 ORDER BY id LIMIT 512"),
                ("idx_files_owner_team_folder_deleted_id", "files", "SELECT id FROM files USE INDEX (idx_files_owner_team_folder_deleted_id) WHERE owner_user_id = 1 AND team_id IS NULL AND folder_id = 2 AND deleted_at IS NULL AND id > 10 ORDER BY id LIMIT 512"),
                ("idx_files_team_folder_id", "files", "SELECT id FROM files USE INDEX (idx_files_team_folder_id) WHERE team_id = 1 AND folder_id = 2 AND id > 10 ORDER BY id LIMIT 512"),
                ("idx_files_team_folder_deleted_id", "files", "SELECT id FROM files USE INDEX (idx_files_team_folder_deleted_id) WHERE team_id = 1 AND folder_id = 2 AND deleted_at IS NULL AND id > 10 ORDER BY id LIMIT 512"),
            ]);
        }
        _ => unreachable!(),
    }

    for (index, table, query) in statements {
        let plan = explain_backend_plan(state.writer_db(), query).await;
        let rendered = plan.join(" ");
        assert!(!rendered.is_empty(), "{table} plan should not be empty");
        if backend == DbBackend::MySql {
            assert!(
                rendered.contains(index),
                "MySQL USE INDEX plan should mention {index}: {rendered}"
            );
        }
    }
}

#[actix_web::test]
async fn test_sqlite_file_type_filter_indexes_cover_search_queries() {
    let state = common::setup().await;
    if !skip_unless_sqlite(state.writer_db()) {
        return;
    }

    let personal_category = explain_query_plan(
        state.writer_db(),
        "SELECT id FROM files \
         WHERE owner_user_id = 1 \
           AND team_id IS NULL \
           AND deleted_at IS NULL \
           AND file_category = 'image' \
           AND extension = 'jpg' \
         ORDER BY name \
         LIMIT 50",
    )
    .await;
    assert_uses_index(
        &personal_category,
        "idx_files_owner_deleted_category_ext",
        "files",
    );

    let personal_compound = explain_query_plan(
        state.writer_db(),
        "SELECT id FROM files \
         WHERE owner_user_id = 1 \
           AND team_id IS NULL \
           AND deleted_at IS NULL \
           AND compound_extension = 'tar.gz' \
         LIMIT 50",
    )
    .await;
    assert_uses_index(
        &personal_compound,
        "idx_files_owner_deleted_compound_ext",
        "files",
    );

    let team_category = explain_query_plan(
        state.writer_db(),
        "SELECT id FROM files \
         WHERE team_id = 7 \
           AND deleted_at IS NULL \
           AND file_category = 'video' \
           AND extension = 'mp4' \
         LIMIT 50",
    )
    .await;
    assert_uses_index(
        &team_category,
        "idx_files_team_deleted_category_ext",
        "files",
    );
}

#[actix_web::test]
async fn test_sqlite_search_fts_objects_exist() {
    let state = common::setup().await;
    if !skip_unless_sqlite(state.writer_db()) {
        return;
    }

    let objects = state
        .writer_db()
        .query_all_raw(Statement::from_string(
            DbBackend::Sqlite,
            "SELECT name FROM sqlite_master \
             WHERE name IN (\
                 'files_name_fts', \
                 'folders_name_fts', \
                 'users_search_fts', \
                 'teams_search_fts', \
                 'trg_files_name_fts_ai', \
                 'trg_files_name_fts_ad', \
                 'trg_files_name_fts_au', \
                 'trg_folders_name_fts_ai', \
                 'trg_folders_name_fts_ad', \
                 'trg_folders_name_fts_au', \
                 'trg_users_search_fts_ai', \
                 'trg_users_search_fts_ad', \
                 'trg_users_search_fts_au', \
                 'trg_teams_search_fts_ai', \
                 'trg_teams_search_fts_ad', \
                 'trg_teams_search_fts_au'\
             )",
        ))
        .await
        .unwrap();

    let names: Vec<String> = objects
        .into_iter()
        .map(|row| row.try_get_by_index(0).unwrap())
        .collect();

    for expected in [
        "files_name_fts",
        "folders_name_fts",
        "users_search_fts",
        "teams_search_fts",
        "trg_files_name_fts_ai",
        "trg_files_name_fts_ad",
        "trg_files_name_fts_au",
        "trg_folders_name_fts_ai",
        "trg_folders_name_fts_ad",
        "trg_folders_name_fts_au",
        "trg_users_search_fts_ai",
        "trg_users_search_fts_ad",
        "trg_users_search_fts_au",
        "trg_teams_search_fts_ai",
        "trg_teams_search_fts_ad",
        "trg_teams_search_fts_au",
    ] {
        assert!(
            names.iter().any(|name| name == expected),
            "missing sqlite search object {expected}: {names:?}"
        );
    }
}

#[actix_web::test]
async fn test_sqlite_search_fts_query_plan_uses_virtual_tables() {
    let state = common::setup().await;
    if !skip_unless_sqlite(state.writer_db()) {
        return;
    }

    let file_search_count_plan = explain_query_plan(
        state.writer_db(),
        "SELECT COUNT(*) \
         FROM files \
         WHERE files.deleted_at IS NULL \
           AND files.owner_user_id = 1 \
           AND files.team_id IS NULL \
           AND files.folder_id = 1 \
           AND files.id IN ( \
               SELECT rowid FROM files_name_fts WHERE files_name_fts MATCH '\"report\"' \
           )",
    )
    .await;
    assert_uses_virtual_table(&file_search_count_plan, "files_name_fts", "files");

    let file_search_plan = explain_query_plan(
        state.writer_db(),
        "SELECT \
             files.id, files.name, file_blobs.size \
         FROM files \
         JOIN file_blobs ON file_blobs.id = files.blob_id \
         WHERE files.deleted_at IS NULL \
           AND files.owner_user_id = 1 \
           AND files.team_id IS NULL \
           AND files.folder_id = 1 \
           AND files.id IN ( \
               SELECT rowid FROM files_name_fts WHERE files_name_fts MATCH '\"report\"' \
           ) \
         ORDER BY files.name ASC \
         LIMIT 50 OFFSET 0",
    )
    .await;
    assert_uses_virtual_table(&file_search_plan, "files_name_fts", "files");

    let folder_search_plan = explain_query_plan(
        state.writer_db(),
        "SELECT \
             folders.id, folders.name \
         FROM folders \
         WHERE folders.deleted_at IS NULL \
           AND folders.owner_user_id = 1 \
           AND folders.team_id IS NULL \
           AND folders.id IN ( \
               SELECT rowid FROM folders_name_fts WHERE folders_name_fts MATCH '\"docs\"' \
           ) \
         ORDER BY folders.name ASC \
         LIMIT 50 OFFSET 0",
    )
    .await;
    assert_uses_virtual_table(&folder_search_plan, "folders_name_fts", "folders");

    let user_search_plan = explain_query_plan(
        state.writer_db(),
        "SELECT users.* \
         FROM users \
         WHERE users.id IN ( \
             SELECT rowid FROM users_search_fts WHERE users_search_fts MATCH '\"alice\"' \
         ) \
           AND users.role = 'user' \
           AND users.status = 'active' \
         ORDER BY users.id ASC \
         LIMIT 50 OFFSET 0",
    )
    .await;
    assert_uses_virtual_table(&user_search_plan, "users_search_fts", "users");

    let team_search_plan = explain_query_plan(
        state.writer_db(),
        "SELECT teams.* \
         FROM teams \
         WHERE teams.archived_at IS NULL \
           AND teams.id IN ( \
               SELECT rowid FROM teams_search_fts WHERE teams_search_fts MATCH '\"oper\"' \
           ) \
         ORDER BY teams.id ASC \
         LIMIT 50 OFFSET 0",
    )
    .await;
    assert_uses_virtual_table(&team_search_plan, "teams_search_fts", "teams");

    let team_member_search_plan = explain_query_plan(
        state.writer_db(),
        "SELECT team_members.id, users.username \
         FROM team_members \
         JOIN users ON users.id = team_members.user_id \
         WHERE team_members.team_id = 1 \
           AND users.id IN ( \
               SELECT rowid FROM users_search_fts WHERE users_search_fts MATCH '\"alice\"' \
           ) \
         ORDER BY users.username ASC \
         LIMIT 50 OFFSET 0",
    )
    .await;
    assert_uses_virtual_table(&team_member_search_plan, "users_search_fts", "users");
}
