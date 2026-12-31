//! Reconciles an audit recovery file with the Forge audit store.
//!
//! Recovery files are written when the audit writer cannot drain at shutdown. A commit that was
//! interrupted may already be in the database, so records are never replayed blindly: each
//! recovered record is checked against the store and only missing ones are imported when the
//! operator passes `--apply`. The file is always left in place.

#![cfg_attr(
    test,
    expect(
        clippy::indexing_slicing,
        clippy::let_underscore_must_use,
        reason = "test code: a panic fails the test"
    )
)]
use std::collections::HashMap;
use std::sync::Arc;

use aster_forge_audit::{AuditLogStore, AuditRecord};
use aster_forge_db::DbHandles;
use aster_forge_db::clock::Clock;
use aster_forge_db::schema::{ForgeStore as _, SchemaPreflight};
use serde::Serialize;

use crate::cli::common::context::CliContext;
use crate::cli::common::error::CliResult;
use crate::errors::{AsterError, Result};

use super::args::AuditReconcileArgs;

/// Reconciliation result rendered by the CLI.
#[derive(Debug, Clone, Serialize)]
pub(in crate::cli) struct AuditReconcileReport {
    /// Recovery file path as given on the command line.
    pub file: String,
    /// Records read from the file.
    pub total: usize,
    /// Records already present in the audit store.
    pub existing: usize,
    /// Records missing before import.
    pub missing: usize,
    /// Records stored by this run; zero without `--apply`.
    pub imported: u64,
    /// Missing records skipped because the run was a dry run.
    pub skipped: usize,
    /// Whether missing records were imported.
    pub applied: bool,
    /// Per-record status in file order: existing, missing, or imported.
    pub entries: Vec<AuditReconcileEntry>,
}

/// One recovered record's reconciliation status.
#[derive(Debug, Clone, Serialize)]
pub(in crate::cli) struct AuditReconcileEntry {
    /// Record position in the recovery file, from 0.
    pub index: usize,
    /// `existing`, `missing`, or `imported`.
    pub status: &'static str,
    /// Audited action wire value.
    pub action: String,
    /// Target entity type wire value.
    pub entity_type: String,
    /// Optional target entity id.
    pub entity_id: Option<i64>,
    /// When the writer accepted the record (RFC 3339 UTC).
    pub created_at: String,
}

pub(in crate::cli) async fn execute(
    args: &AuditReconcileArgs,
    context: &CliContext,
) -> CliResult<AuditReconcileReport> {
    Ok(reconcile(args, context).await?)
}

async fn reconcile(
    args: &AuditReconcileArgs,
    context: &CliContext,
) -> Result<AuditReconcileReport> {
    let records = aster_forge_audit::recovered(&args.file).map_err(|error| {
        AsterError::validation_error(format!("cannot read audit recovery file: {error}"))
    })?;
    let db = crate::db::connect_with_metrics(
        &context.database,
        &aster_drive_metrics::NoopMetrics::arc(),
    )
    .await?;
    let time_source: Arc<dyn aster_forge_utils::time::TimeSource> =
        Arc::new(aster_forge_utils::time::SystemClock);
    let clock = Clock::new(time_source);
    let ready = SchemaPreflight::new(&db, clock)
        .require::<AuditLogStore>()
        .run()
        .await
        .map_err(|error| {
            AsterError::database_operation(format!("audit log schema check failed: {error}"))
        })?;
    let store = AuditLogStore::connect(&ready, DbHandles::single(db.clone())).map_err(|error| {
        AsterError::database_operation(format!("audit log store is not ready: {error}"))
    })?;

    let mut existing_flags = Vec::with_capacity(records.len());
    for record in &records {
        let exists = store
            .find_record(record)
            .await
            .map_err(|error| {
                AsterError::database_operation(format!("audit log lookup failed: {error}"))
            })?
            .is_some();
        existing_flags.push(exists);
    }
    let existing = existing_flags.iter().filter(|exists| **exists).count();
    let missing_indices: Vec<usize> = existing_flags
        .iter()
        .enumerate()
        .filter_map(|(index, exists)| (!exists).then_some(index))
        .collect();

    let imported = if args.apply && !missing_indices.is_empty() {
        let missing: Vec<AuditRecord> = missing_indices
            .iter()
            .map(|index| {
                records
                    .get(*index)
                    .cloned()
                    .ok_or_else(|| AsterError::internal_error("audit record index out of range"))
            })
            .collect::<Result<Vec<_>>>()?;
        let outcome = store.create_many(missing).await.map_err(|error| {
            AsterError::database_operation(format!("audit reconcile import failed: {error}"))
        })?;
        outcome.entries
    } else {
        0
    };

    let imported_indices: HashMap<usize, bool> = if imported > 0 {
        missing_indices.iter().map(|index| (*index, true)).collect()
    } else {
        HashMap::new()
    };
    let entries = records
        .iter()
        .enumerate()
        .map(|(index, record)| {
            let status = if existing_flags.get(index).copied().unwrap_or(false) {
                "existing"
            } else if imported_indices.contains_key(&index) {
                "imported"
            } else {
                "missing"
            };
            let request = record.request();
            AuditReconcileEntry {
                index,
                status,
                action: request.action.clone(),
                entity_type: request.entity_type.clone(),
                entity_id: request.entity_id,
                created_at: record.created_at().to_rfc3339(),
            }
        })
        .collect();

    let missing = missing_indices.len();
    let applied = args.apply;
    Ok(AuditReconcileReport {
        file: args.file.display().to_string(),
        total: records.len(),
        existing,
        missing,
        imported,
        skipped: if applied {
            existing
        } else {
            existing.saturating_add(missing)
        },
        applied,
        entries,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::common::output::OutputFormat;
    use aster_drive_migration::Migrator;

    fn record_json(key: &str, entity_id: i64, details: Option<&str>) -> serde_json::Value {
        serde_json::json!({
            "idempotency_key": key,
            "user_id": 7,
            "action": "file_download",
            "entity_type": "file",
            "entity_id": entity_id,
            "entity_name": "report.txt",
            "details": details,
            "ip_address": null,
            "user_agent": null,
            "created_at": "2026-08-20T12:00:00.000000Z"
        })
    }

    fn write_recovery_file(label: &str, records: &[serde_json::Value]) -> std::path::PathBuf {
        let path = std::env::temp_dir().join(format!(
            "aster-drive-audit-reconcile-{label}-{}.json",
            uuid::Uuid::new_v4()
        ));
        let payload = serde_json::json!({
            "version": 2,
            "requires_database_reconciliation": true,
            "queued": records.len(),
            "direct_pending": 0,
            "batch_failure_records": 0,
            "batch_failure_class": null,
            "direct_failure_class": null,
            "records": records
        });
        std::fs::write(&path, payload.to_string()).expect("recovery fixture should write");
        path
    }

    #[tokio::test]
    async fn reconcile_follows_derived_keys_and_imports_missing_records() {
        let database_path = std::env::temp_dir().join(format!(
            "aster-drive-audit-reconcile-{}.db",
            uuid::Uuid::new_v4()
        ));
        let database_url = format!("sqlite://{}?mode=rwc", database_path.display());
        let database = crate::config::DatabaseConfig {
            url: database_url.clone().into(),
            pool_size: 1,
            retry_count: 0,
        };
        let db =
            crate::db::connect_with_metrics(&database, &aster_drive_metrics::NoopMetrics::arc())
                .await
                .expect("reconcile test database should connect");
        Migrator::run(
            &db,
            aster_drive_migration::MigrationContext::without_master_key(
                aster_drive_migration::system_clock(),
            ),
        )
        .await
        .expect("reconcile test migrations should apply");

        let seed_path = write_recovery_file(
            "seed",
            &[
                record_json("shared-reconcile-key", 42, None),
                record_json("shared-reconcile-key", 43, None),
            ],
        );
        let seed = aster_forge_audit::recovered(&seed_path).expect("seed fixture should parse");
        let ready = SchemaPreflight::new(&db, aster_drive_migration::system_clock())
            .require::<AuditLogStore>()
            .run()
            .await
            .expect("audit schema should be ready");
        let store = AuditLogStore::connect(&ready, DbHandles::single(db.clone()))
            .expect("audit store should connect");
        store
            .create_many(seed)
            .await
            .expect("seed records should store; the second derives a conflict key");
        db.close().await.expect("seed database should close");
        let _ = std::fs::remove_file(&seed_path);

        // Entity 43 lives under a derived key (its original key belongs to entity 42);
        // entity 44 has never been stored.
        let reconcile_path = write_recovery_file(
            "reconcile",
            &[
                record_json("shared-reconcile-key", 43, None),
                record_json("shared-reconcile-key", 44, Some(r#"{"size":12}"#)),
            ],
        );
        let context = CliContext {
            config: crate::config::Config::default(),
            database: database.clone(),
        };
        let reconcile_args = |apply: bool| AuditReconcileArgs {
            file: reconcile_path.clone(),
            apply,
            database_url: None,
            output_format: OutputFormat::Json,
        };

        let report = reconcile(&reconcile_args(false), &context)
            .await
            .expect("dry-run reconcile should succeed");
        assert_eq!(report.total, 2);
        assert_eq!(report.existing, 1, "derived-key record must be found");
        assert_eq!(report.missing, 1);
        assert_eq!(report.entries[0].status, "existing");
        assert_eq!(report.entries[1].status, "missing");

        let report = reconcile(&reconcile_args(true), &context)
            .await
            .expect("apply reconcile should import the missing record");
        assert_eq!(report.existing, 1);
        assert_eq!(report.missing, 1);
        assert_eq!(report.imported, 1);
        assert_eq!(report.entries[1].status, "imported");

        let report = reconcile(&reconcile_args(false), &context)
            .await
            .expect("second reconcile should see the imported record");
        assert_eq!(report.existing, 2);
        assert_eq!(report.missing, 0);
        assert_eq!(report.imported, 0);

        let _ = std::fs::remove_file(&reconcile_path);
        let _ = std::fs::remove_file(&database_path);
    }
}
