//! Reconciles an audit recovery file with the Forge audit store.
//!
//! Recovery files are written when the audit writer cannot drain at shutdown. A commit that was
//! interrupted may already be in the database, so records are never replayed blindly: each
//! recovered record is checked against the store and only missing ones are imported when the
//! operator passes `--apply`. The file is always left in place.

use std::collections::HashMap;
use std::sync::Arc;

use aster_forge_api::{PageLimit, SortOrder};
use aster_forge_audit::{
    AuditLogFilter, AuditLogOrder, AuditLogQuery, AuditLogSortKey, AuditLogStore, AuditRecord,
    PAGE_LIMIT_MAX,
};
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
        existing_flags.push(record_exists(&store, record).await?);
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
            existing + missing
        },
        applied,
        entries,
    })
}

/// Whether this recovered record is already stored: same idempotency key, or identical content
/// at the same stored time (a row stored under a derived conflict key still matches).
fn same_entry(entry: &aster_forge_audit::AuditLogEntry, record: &AuditRecord) -> bool {
    let request = record.request();
    if entry.idempotency_key == request.idempotency_key {
        return true;
    }
    entry.created_at == record.created_at()
        && entry.user_id == request.user_id
        && entry.action == request.action
        && entry.entity_type == request.entity_type
        && entry.entity_id == request.entity_id
        && entry.entity_name == request.entity_name
        && entry.details == request.details
}

async fn record_exists(store: &AuditLogStore, record: &AuditRecord) -> Result<bool> {
    let request = record.request();
    let filter = AuditLogFilter {
        user_id: Some(request.user_id),
        action: Some(request.action.as_str()),
        entity_type: Some(request.entity_type.as_str()),
        entity_id: request.entity_id,
        after: Some(record.created_at()),
        before: Some(record.created_at()),
    };
    let order = AuditLogOrder {
        key: AuditLogSortKey::CreatedAt,
        direction: SortOrder::Asc,
    };
    let mut cursor = None;
    loop {
        let page = store
            .find_with_filters_cursor(AuditLogQuery {
                filter,
                order,
                limit: PageLimit::new(PAGE_LIMIT_MAX, PAGE_LIMIT_MAX),
                cursor: cursor.as_ref(),
            })
            .await
            .map_err(|error| {
                AsterError::database_operation(format!("audit log query failed: {error}"))
            })?;
        if page.items.iter().any(|entry| same_entry(entry, record)) {
            return Ok(true);
        }
        cursor = page.next_cursor;
        if cursor.is_none() {
            return Ok(false);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::same_entry;
    use aster_forge_audit::{AuditLogEntry, AuditLogTruncation};
    use aster_forge_utils::idempotency_key::IdempotencyKey;

    fn recovered_record(json: &str) -> aster_forge_audit::AuditRecord {
        let path = std::env::temp_dir().join(format!(
            "asterdrive-audit-reconcile-{}.json",
            uuid::Uuid::new_v4()
        ));
        std::fs::write(&path, json).expect("recovery fixture should write");
        let record = aster_forge_audit::recovered(&path)
            .expect("recovery fixture should parse")
            .into_iter()
            .next()
            .expect("recovery fixture should hold one record");
        let _ = std::fs::remove_file(&path);
        record
    }

    fn stored_entry(record: &aster_forge_audit::AuditRecord) -> AuditLogEntry {
        let request = record.request().clone();
        AuditLogEntry {
            id: 1,
            idempotency_key: request.idempotency_key,
            user_id: request.user_id,
            action: request.action,
            entity_type: request.entity_type,
            entity_id: request.entity_id,
            entity_name: request.entity_name,
            details: request.details,
            ip_address: request.ip_address,
            user_agent: request.user_agent,
            truncated: AuditLogTruncation::default(),
            created_at: record.created_at(),
        }
    }

    const FIXTURE: &str = r#"{
      "version": 2,
      "requires_database_reconciliation": true,
      "queued": 1,
      "direct_pending": 0,
      "batch_failure_records": 0,
      "batch_failure_class": null,
      "direct_failure_class": null,
      "records": [{
        "idempotency_key": "reconcile-key-1",
        "user_id": 7,
        "action": "file_download",
        "entity_type": "file",
        "entity_id": 42,
        "entity_name": "report.txt",
        "details": "{\"size\":12}",
        "ip_address": null,
        "user_agent": null,
        "created_at": "2026-08-20T12:00:00.000000Z"
      }]
    }"#;

    #[test]
    fn recovered_records_match_on_idempotency_key_or_content() {
        let record = recovered_record(FIXTURE);
        let entry = stored_entry(&record);
        assert!(same_entry(&entry, &record));

        let mut derived_key = entry.clone();
        derived_key.idempotency_key = IdempotencyKey::parse("conflict:derived").unwrap();
        assert!(same_entry(&derived_key, &record));

        let mut changed = derived_key;
        changed.entity_id = Some(43);
        assert!(!same_entry(&changed, &record));
    }
}
