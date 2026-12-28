//! Preserve unconfirmed audit requests for operator reconciliation on failed drain.

#![cfg_attr(
    test,
    expect(
        clippy::arithmetic_side_effects,
        clippy::indexing_slicing,
        reason = "test code: a panic fails the test"
    )
)]
use std::{io, path::Path};

use aster_forge_audit::{AuditFinishError, AuditWriter};

/// How long the shutdown tail drains the owned audit writer before preserving what is left.
const AUDIT_DRAIN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// The owned runtime has completed cleanup before this is called. Never replay these
/// requests automatically: an interrupted commit may already be present in the DB.
pub(super) async fn finish_audit(
    result: io::Result<()>,
    writer: &AuditWriter,
    directory: &Path,
) -> io::Result<()> {
    aster_forge_audit::finish_audit(result, writer, directory, AUDIT_DRAIN_TIMEOUT)
        .await
        .map_err(|error| match error {
            // The service's own failure comes back as it was.
            AuditFinishError::Service(error) => error,
            // Preserved or lost records, with the service error as a source when there was one.
            other @ AuditFinishError::Preserved { .. }
            | other @ AuditFinishError::PreserveFailed { .. }
            | other @ AuditFinishError::DrainTimeoutOutOfRange => io::Error::other(other),
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use aster_forge_audit::AuditLogCreate;
    use aster_forge_db::schema::{ForgeStore as _, SchemaPreflight};
    use aster_forge_utils::idempotency_key::IdempotencyKey;

    async fn failed_writer() -> AuditWriter {
        let db = crate::runtime::test_support::open_migrated_database().await;
        let ready = SchemaPreflight::new(&db, aster_drive_migration::system_clock())
            .require::<aster_forge_audit::AuditLogStore>()
            .run()
            .await
            .unwrap();
        let store = aster_forge_audit::AuditLogStore::connect(
            &ready,
            aster_forge_db::DbHandles::single(db.clone()),
        )
        .unwrap();
        // Drop the audit table so the writer's batch flush fails for good.
        aster_forge_db::ExecuteSql::execute_sql(&db, "DROP TABLE aster_forge_audit_logs")
            .await
            .unwrap();
        let writer = AuditWriter::new(store);
        writer.start().await.unwrap();
        writer
            .record(AuditLogCreate {
                idempotency_key: IdempotencyKey::parse("failed-writer-record").unwrap(),
                user_id: 0,
                action: "server_shutdown".into(),
                entity_type: "system_config".into(),
                entity_id: None,
                entity_name: Some("original name".into()),
                details: Some(r#"{"safe":true}"#.into()),
                ip_address: None,
                user_agent: None,
            })
            .await
            .unwrap();
        assert!(
            writer
                .flush(tokio::time::Instant::now() + std::time::Duration::from_secs(5))
                .await
                .is_err()
        );
        writer
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn failed_drain_preserves_originals_in_private_unique_files() {
        let directory = aster_forge_test::temp::TestTempDir::new("audit-recovery");
        // Forge recovery files open every path component with NOFOLLOW, so the
        // target must be fully resolved (macOS /var is a symlink).
        let recovery_directory = directory.path().canonicalize().unwrap().join("recovery");
        let writer = failed_writer().await;
        let error = finish_audit(Ok(()), &writer, &recovery_directory)
            .await
            .expect_err("unconfirmed records must fail the shutdown tail");
        assert!(
            matches!(
                error
                    .get_ref()
                    .and_then(|inner| inner
                        .downcast_ref::<aster_forge_audit::AuditFinishError<io::Error>>()),
                Some(aster_forge_audit::AuditFinishError::Preserved { remaining: 1, .. })
            ),
            "{error:?}"
        );
        let entries: Vec<_> = std::fs::read_dir(&recovery_directory)
            .unwrap()
            .map(|entry| entry.unwrap())
            .collect();
        assert_eq!(entries.len(), 1);
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(entries[0].path())
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o600
            );
            assert_eq!(
                std::fs::metadata(&recovery_directory)
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o700
            );
        }
        let payload = std::fs::read_to_string(entries[0].path()).unwrap();
        assert!(payload.contains(r#""requires_database_reconciliation": true"#));
        assert!(payload.contains("original name"));
    }

    #[tokio::test]
    async fn clean_or_unstarted_writer_preserves_result_without_creating_recovery_directory() {
        let directory = aster_forge_test::temp::TestTempDir::new("audit-recovery");
        let path = directory.path().join("unused");
        let db = crate::runtime::test_support::open_migrated_database().await;
        let store = crate::runtime::test_support::TestForgeStores::connect(&db)
            .await
            .audit_store;
        let writer = AuditWriter::new(store);
        assert!(finish_audit(Ok(()), &writer, &path).await.is_ok());
        assert_eq!(
            finish_audit(Err(io::Error::other("product error")), &writer, &path)
                .await
                .unwrap_err()
                .to_string(),
            "product error"
        );
        assert!(!path.exists());
    }
}
