//! `doctor --deep` 的存储扫描检查。
//!
//! 这里负责把底层对象存储审计结果转换成 CLI 友好的检查项，
//! 包括已追踪对象缺失、未追踪对象和孤儿缩略图三类问题。

use sea_orm::DatabaseConnection;

use crate::config::{Config, RuntimeConfig, operations};
use crate::errors::Result;
use crate::services::ops::integrity::{self, StorageObjectAudit, StoragePolicyScanFailureKind};

use super::report::doctor_check;
use super::report::{DoctorCheck, DoctorStatus};

const DOCTOR_FINDING_SAMPLE_LIMIT: usize = 256;

/// Runs storage object auditing and maps the findings into doctor checks.
///
/// The driver registry loads the same routing facts and connector credentials
/// as a primary server at startup, so every policy the server can reach is
/// scanned with the same driver.
pub(super) async fn doctor_storage_scan_checks(
    db: &DatabaseConnection,
    config: &Config,
    runtime_config: &RuntimeConfig,
    policy_id: Option<i64>,
) -> Result<Vec<DoctorCheck>> {
    let driver_registry = crate::storage::DriverRegistry::noop()?;
    driver_registry.reload_primary_state(db, config).await?;
    let report = integrity::audit_storage_objects_with_finding_limit(
        db,
        &driver_registry,
        policy_id,
        operations::thumbnail_max_dimension(runtime_config),
        operations::image_preview_max_dimension(runtime_config),
        Some(DOCTOR_FINDING_SAMPLE_LIMIT),
    )
    .await?;
    let scan_meta = scan_meta_details(&report);

    Ok([
        tracked_blob_check(&report, policy_id, &scan_meta),
        untracked_storage_check(&report, policy_id, &scan_meta),
        thumbnail_storage_check(&report, policy_id, &scan_meta),
    ]
    .into_iter()
    .map(|check| with_policy_failures(check, &report))
    .collect())
}

fn scan_meta_details(report: &StorageObjectAudit) -> Vec<String> {
    let policy_ids = report
        .scanned_policy_ids
        .iter()
        .map(i64::to_string)
        .collect::<Vec<_>>()
        .join(",");
    let mut details = vec![
        format!("policies=[{policy_ids}]"),
        format!("completed_policies={}", report.completed_policies),
        format!("failed_policies={}", report.failed_policies.len()),
        format!("blob_records={}", report.scanned_blob_records),
        format!("objects={}", report.scanned_objects),
        format!("ignored_paths={}", report.ignored_paths),
        format!("peak_path_batch={}", report.peak_path_batch),
        format!("findings_truncated={}", report.findings_truncated),
    ];
    details.extend(report.failed_policies.iter().map(|failure| {
        format!(
            "policy_id={} scan_failed kind={} reason={}",
            failure.policy_id,
            failure_kind_label(failure.kind),
            failure.message
        )
    }));
    details
}

/// A check cannot vouch for a policy it could not scan: when any policy
/// failed, the check fails and says which policies its result leaves out.
fn with_policy_failures(mut check: DoctorCheck, report: &StorageObjectAudit) -> DoctorCheck {
    if report.failed_policies.is_empty() {
        return check;
    }
    let failed_ids = report
        .failed_policies
        .iter()
        .map(|failure| format!("#{}", failure.policy_id))
        .collect::<Vec<_>>()
        .join(", ");
    check.status = DoctorStatus::Fail;
    check.summary = format!(
        "{} storage policy scan(s) failed ({failed_ids}); the rest: {}",
        report.failed_policies.len(),
        check.summary
    );
    let mut suggestions = Vec::new();
    for kind in [
        StoragePolicyScanFailureKind::CredentialUnavailable,
        StoragePolicyScanFailureKind::DriverUnavailable,
        StoragePolicyScanFailureKind::ScanFailed,
    ] {
        if report
            .failed_policies
            .iter()
            .any(|failure| failure.kind == kind)
        {
            suggestions.push(failure_kind_suggestion(kind));
        }
    }
    let existing = check.suggestion.take();
    suggestions.extend(existing.as_deref());
    check.suggestion = Some(suggestions.join(" "));
    check
}

fn failure_kind_label(kind: StoragePolicyScanFailureKind) -> &'static str {
    match kind {
        StoragePolicyScanFailureKind::CredentialUnavailable => "credential_unavailable",
        StoragePolicyScanFailureKind::DriverUnavailable => "driver_unavailable",
        StoragePolicyScanFailureKind::ScanFailed => "scan_failed",
    }
}

fn failure_kind_suggestion(kind: StoragePolicyScanFailureKind) -> &'static str {
    match kind {
        StoragePolicyScanFailureKind::CredentialUnavailable => {
            "A stored credential could not be loaded or decrypted: run doctor with the same auth.storage_credential_secret_key as the server."
        }
        StoragePolicyScanFailureKind::DriverUnavailable => {
            "A storage driver could not be built: check that policy's configuration and its stored credential."
        }
        StoragePolicyScanFailureKind::ScanFailed => {
            "A storage scan stopped early: check driver permissions and object storage connectivity."
        }
    }
}

fn tracked_blob_check(
    report: &StorageObjectAudit,
    policy_id: Option<i64>,
    scan_meta: &[String],
) -> DoctorCheck {
    if report.missing_blob_objects_total == 0 {
        return doctor_check(
            "tracked_blob_objects",
            "Tracked blob objects",
            DoctorStatus::Ok,
            match policy_id {
                Some(policy_id) => {
                    format!("all tracked blobs exist in storage for policy #{policy_id}")
                }
                None => "all tracked blobs exist in storage".to_string(),
            },
            scan_meta.to_vec(),
            None,
        );
    }

    let mut details = scan_meta.to_vec();
    details.extend(
        report
            .missing_blob_objects
            .iter()
            .map(|issue| match issue.blob_id {
                Some(blob_id) => format!(
                    "blob#{} policy_id={} missing path={}",
                    blob_id, issue.policy_id, issue.path
                ),
                None => format!("policy_id={} missing path={}", issue.policy_id, issue.path),
            }),
    );

    doctor_check(
        "tracked_blob_objects",
        "Tracked blob objects",
        DoctorStatus::Fail,
        match policy_id {
            Some(policy_id) => format!(
                "{} tracked blob object(s) are missing from storage for policy #{}",
                report.missing_blob_objects_total, policy_id
            ),
            None => format!(
                "{} tracked blob object(s) are missing from storage",
                report.missing_blob_objects_total
            ),
        },
        details,
        Some(if report.scanned_objects == 0 {
            "No storage objects were listed. Check the storage policy base path / bucket / prefix first; for local policies, relative base_path values are resolved from the current working directory.".to_string()
        } else {
            "Check for missing objects in the underlying storage, bad migrations, or manual file deletion.".to_string()
        }),
    )
}

fn untracked_storage_check(
    report: &StorageObjectAudit,
    policy_id: Option<i64>,
    scan_meta: &[String],
) -> DoctorCheck {
    if report.untracked_objects.is_empty() {
        return doctor_check(
            "untracked_storage_objects",
            "Untracked storage objects",
            DoctorStatus::Ok,
            match policy_id {
                Some(policy_id) => {
                    format!("no extra storage objects were found for policy #{policy_id}")
                }
                None => "no extra storage objects were found".to_string(),
            },
            scan_meta.to_vec(),
            None,
        );
    }

    let mut details = scan_meta.to_vec();
    details.extend(report.untracked_objects.iter().map(|issue| {
        format!(
            "policy_id={} untracked path={}",
            issue.policy_id, issue.path
        )
    }));

    doctor_check(
        "untracked_storage_objects",
        "Untracked storage objects",
        DoctorStatus::Warn,
        match policy_id {
            Some(policy_id) => format!(
                "{} untracked storage object(s) were found for policy #{}",
                report.untracked_objects_total, policy_id
            ),
            None => format!(
                "{} untracked storage object(s) were found",
                report.untracked_objects_total
            ),
        },
        details,
        Some(
            "Clean up orphaned storage objects if they are not expected temporary artifacts."
                .to_string(),
        ),
    )
}

fn thumbnail_storage_check(
    report: &StorageObjectAudit,
    policy_id: Option<i64>,
    scan_meta: &[String],
) -> DoctorCheck {
    if report.orphan_thumbnails_total == 0 {
        return doctor_check(
            "thumbnail_objects",
            "Thumbnail objects",
            DoctorStatus::Ok,
            match policy_id {
                Some(policy_id) => {
                    format!("no orphan thumbnails were found for policy #{policy_id}")
                }
                None => "no orphan thumbnails were found".to_string(),
            },
            scan_meta.to_vec(),
            None,
        );
    }

    let mut details = scan_meta.to_vec();
    details.extend(report.orphan_thumbnails.iter().map(|issue| {
        format!(
            "policy_id={} orphan thumbnail={}",
            issue.policy_id, issue.path
        )
    }));

    doctor_check(
        "thumbnail_objects",
        "Thumbnail objects",
        DoctorStatus::Warn,
        match policy_id {
            Some(policy_id) => format!(
                "{} orphan thumbnail(s) were found for policy #{}",
                report.orphan_thumbnails_total, policy_id
            ),
            None => format!(
                "{} orphan thumbnail(s) were found",
                report.orphan_thumbnails_total
            ),
        },
        details,
        Some(
            "Delete orphan thumbnails if they are not expected leftover cache artifacts."
                .to_string(),
        ),
    )
}
