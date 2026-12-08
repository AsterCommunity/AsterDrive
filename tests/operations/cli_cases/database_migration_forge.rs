//! `database-migrate` preflight against the AsterForge migration history, which runs before
//! AsterDrive's own.

use super::*;

/// Removes one entry from the Forge migration history of the SQLite database at `url`.
async fn forget_forge_migration(url: &str) -> String {
    let db = sea_orm::Database::connect(url).await.unwrap();
    let row = db
        .query_one_raw(Statement::from_string(
            DbBackend::Sqlite,
            "SELECT version FROM aster_forge_migrations ORDER BY version DESC LIMIT 1",
        ))
        .await
        .unwrap()
        .expect("a migrated database records Forge migrations");
    let version: String = row.try_get_by_index(0).unwrap();
    db.execute_raw(Statement::from_sql_and_values(
        DbBackend::Sqlite,
        "DELETE FROM aster_forge_migrations WHERE version = ?",
        [version.clone().into()],
    ))
    .await
    .unwrap();
    db.close().await.unwrap();
    version
}

#[tokio::test]
async fn test_root_binary_database_migrate_rejects_a_source_behind_on_forge_migrations() {
    let source_database_url = setup_database_url().await;
    let target_database_url = setup_database_url().await;
    let missing = forget_forge_migration(&source_database_url).await;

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
        "a source missing a Forge migration must be refused"
    );
    let error_json: Value = serde_json::from_slice(&output.stderr)
        .expect("the preflight failure should remain structured JSON");
    let message = error_json["error"]["message"].as_str().unwrap_or_default();
    assert!(
        message.contains("source database has pending migrations") && message.contains(&missing),
        "the refusal should name the pending Forge migration: {error_json}"
    );
}
