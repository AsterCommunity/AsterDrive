//! 存储策略删除后的临时对象兜底清理任务。

use std::num::NonZeroU32;

use chrono::Duration;

use crate::constants::HOUR_SECS;
use crate::errors::{AsterError, Result};
use crate::runtime::{PrimaryAppState, TaskRuntimeState};
use crate::storage::connectors::{
    StoragePolicyCleanupSnapshots, build_cleanup_driver, can_create_cleanup_task_with_snapshot,
    cleanup_snapshot_for_policy,
};
use aster_drive_model::entities::storage_policy;
use aster_drive_model::types::{StoredStoragePolicyAllowedTypes, StoredStoragePolicyConfig};
use aster_drive_storage::StorageDriver;
use aster_drive_storage::StorageErrorKind;
use aster_forge_tasks::{
    TaskContext, TaskFailure, TaskHandler, TaskKind, TaskKindName, TaskLaneName, TaskProgress,
    TaskRun, TaskStepSpec, TaskView, set_task_step_active, set_task_step_succeeded,
};
use aster_forge_utils::numbers::u64_to_i64;

use super::enqueue::create_drive_task_with_owner;
use super::owner::TaskOwner;
use super::steps::{TASK_STEP_CLEANUP_OBJECTS, TASK_STEP_PREPARE_SOURCES, TASK_STEP_WAITING};
use super::types::{
    StoragePolicyCleanupPolicySnapshot, StoragePolicyTempCleanupTarget,
    StoragePolicyTempCleanupTaskPayload, StoragePolicyTempCleanupTaskResult,
};

const TEMP_CLEANUP_GRACE_SECS: u64 = HOUR_SECS + 60;

#[derive(Debug, Default)]
struct CleanupRunStats {
    deleted_objects: u64,
    missing_objects: u64,
    failed_objects: u64,
    errors: Vec<String>,
}

pub(super) const STORAGE_POLICY_TEMP_CLEANUP_STEPS: &[TaskStepSpec] = &[
    TaskStepSpec {
        key: TASK_STEP_WAITING,
        title: "Waiting",
    },
    TaskStepSpec {
        key: TASK_STEP_PREPARE_SOURCES,
        title: "Prepare storage driver",
    },
    TaskStepSpec {
        key: TASK_STEP_CLEANUP_OBJECTS,
        title: "Clean temporary objects",
    },
];

pub(crate) struct StoragePolicyTempCleanupHandler {
    state: PrimaryAppState,
}

impl StoragePolicyTempCleanupHandler {
    pub(in crate::services::task) fn new(state: PrimaryAppState) -> Self {
        Self { state }
    }
}

impl TaskKind for StoragePolicyTempCleanupHandler {
    const KIND: TaskKindName = TaskKindName::new("storage_policy_temp_cleanup");
    const STEPS: &'static [TaskStepSpec] = STORAGE_POLICY_TEMP_CLEANUP_STEPS;
    type Payload = StoragePolicyTempCleanupTaskPayload;
    type Output = StoragePolicyTempCleanupTaskResult;
}

impl TaskHandler for StoragePolicyTempCleanupHandler {
    const LANE: TaskLaneName = super::LANE_FALLBACK;
    const MAX_ATTEMPTS: NonZeroU32 = super::THREE_ATTEMPTS;
    type Error = AsterError;

    async fn run(
        &self,
        task: TaskRun<'_, Self::Payload>,
        context: &TaskContext,
    ) -> Result<Self::Output> {
        let state = &self.state;
        let payload = task.payload();
        let view = task.task();
        let mut steps = view.steps()?;
        let total_targets = cleanup_target_count(payload)?;
        // The legacy queue let this task wait in `pending` until the presigned
        // URLs expired; Forge's queue has no delayed enqueue yet, so the worker
        // waits for the remaining grace while holding the lease.
        let not_before = view
            .created_at()
            .checked_add_signed(Duration::seconds(u64_to_i64(
                TEMP_CLEANUP_GRACE_SECS,
                "storage policy temp cleanup grace",
            )?))
            .unwrap_or(chrono::DateTime::<chrono::Utc>::MAX_UTC);
        let now = state
            .clock()
            .now_unlocked(aster_forge_db::clock::WaitBound::RowLocksOf(
                "a task progress update",
            ))?;
        if not_before > now {
            let wait = not_before
                .signed_duration_since(now)
                .to_std()
                .map_err(|error| {
                    AsterError::internal_error(format!("storage policy temp cleanup wait: {error}"))
                })?;
            context.sleep_or_stop(wait).await?;
        }

        let at = state
            .clock()
            .now_unlocked(aster_forge_db::clock::WaitBound::RowLocksOf(
                "a task progress update",
            ))?;
        set_task_step_active(
            &mut steps,
            TASK_STEP_PREPARE_SOURCES,
            Some("Preparing deleted policy driver snapshot"),
            None,
            at,
        )?;
        context
            .progress(TaskProgress {
                current: 0,
                total: total_targets,
                text: Some("Preparing cleanup"),
                steps: Some(&steps[..]),
            })
            .await?;

        let policy = policy_model_from_snapshot(&payload.policy, at);
        let driver = build_cleanup_driver(
            state.driver_registry().connectors(),
            state,
            &policy,
            StoragePolicyCleanupSnapshots {
                driver_snapshot: payload.driver_snapshot.as_ref(),
            },
        )
        .await?;
        let at = state
            .clock()
            .now_unlocked(aster_forge_db::clock::WaitBound::RowLocksOf(
                "a task progress update",
            ))?;
        set_task_step_succeeded(
            &mut steps,
            TASK_STEP_PREPARE_SOURCES,
            Some("Policy driver snapshot is ready"),
            None,
            at,
        )?;
        context.ensure_active()?;
        set_task_step_active(
            &mut steps,
            TASK_STEP_CLEANUP_OBJECTS,
            Some("Deleting temporary upload objects"),
            Some((0, total_targets)),
            at,
        )?;
        context
            .progress(TaskProgress {
                current: 0,
                total: total_targets,
                text: Some("Deleting temporary upload objects"),
                steps: Some(&steps[..]),
            })
            .await?;

        let mut stats = CleanupRunStats::default();
        let mut current = 0_i64;

        for temp_key in &payload.temp_keys {
            context.ensure_active()?;
            delete_object_if_present(driver.as_ref(), temp_key, &mut stats).await;
            current = current.saturating_add(1);
            context
                .progress(TaskProgress {
                    current,
                    total: total_targets,
                    text: Some("Deleting temporary upload objects"),
                    steps: Some(&steps[..]),
                })
                .await?;
        }

        if let Some(multipart) = driver.extensions().multipart {
            for target in &payload.multipart_uploads {
                context.ensure_active()?;
                match multipart
                    .abort_multipart_upload(&target.temp_key, &target.multipart_id)
                    .await
                {
                    Ok(()) => stats.deleted_objects = stats.deleted_objects.saturating_add(1),
                    Err(error) if error.kind() == StorageErrorKind::NotFound => {
                        stats.missing_objects = stats.missing_objects.saturating_add(1);
                    }
                    Err(error) => {
                        stats.failed_objects = stats.failed_objects.saturating_add(1);
                        stats.errors.push(format!(
                            "abort multipart {} for {}: {error}",
                            target.multipart_id, target.temp_key
                        ));
                    }
                }
                current = current.saturating_add(1);
                context
                    .progress(TaskProgress {
                        current,
                        total: total_targets,
                        text: Some("Deleting temporary upload objects"),
                        steps: Some(&steps[..]),
                    })
                    .await?;
            }
        } else {
            for target in &payload.multipart_uploads {
                context.ensure_active()?;
                stats.failed_objects = stats.failed_objects.saturating_add(1);
                stats.errors.push(format!(
                    "driver does not support multipart cleanup for {} ({})",
                    target.temp_key, target.multipart_id
                ));
                current = current.saturating_add(1);
                context
                    .progress(TaskProgress {
                        current,
                        total: total_targets,
                        text: Some("Deleting temporary upload objects"),
                        steps: Some(&steps[..]),
                    })
                    .await?;
            }
        }

        context.ensure_active()?;
        if !stats.errors.is_empty() {
            return Err(AsterError::storage_driver_error(format!(
                "storage policy temp cleanup failed for {} object(s): {}",
                stats.failed_objects,
                stats.errors.join("; ")
            )));
        }

        set_task_step_succeeded(
            &mut steps,
            TASK_STEP_CLEANUP_OBJECTS,
            Some("Temporary upload cleanup finished"),
            Some((total_targets, total_targets)),
            state
                .clock()
                .now_unlocked(aster_forge_db::clock::WaitBound::RowLocksOf(
                    "a task progress update",
                ))?,
        )?;
        context
            .progress(TaskProgress {
                current: total_targets,
                total: total_targets,
                text: Some("Temporary upload cleanup finished"),
                steps: Some(&steps[..]),
            })
            .await?;
        Ok(StoragePolicyTempCleanupTaskResult {
            deleted_objects: stats.deleted_objects,
            missing_objects: stats.missing_objects,
            failed_objects: stats.failed_objects,
        })
    }

    fn failure(&self, error: &AsterError) -> TaskFailure {
        TaskFailure::new(
            super::retry::default_retry_class(error),
            error.code(),
            error,
        )
    }
}

pub(crate) async fn create_storage_policy_temp_cleanup_task(
    state: &(impl TaskRuntimeState + Sync),
    policy: &storage_policy::Model,
    temp_keys: &[String],
    multipart_uploads: &[(String, String)],
) -> Result<Option<TaskView>> {
    if temp_keys.is_empty() && multipart_uploads.is_empty() {
        return Ok(None);
    }

    let connectors = state.driver_registry().connectors();
    let driver_snapshot = cleanup_snapshot_for_policy(connectors, state, policy).await?;
    if !can_create_cleanup_task_with_snapshot(connectors, policy, &driver_snapshot)? {
        return Err(AsterError::validation_error(format!(
            "storage policy #{} requires a cleanup driver snapshot, but none was available",
            policy.id
        )));
    }

    let payload = StoragePolicyTempCleanupTaskPayload {
        policy: policy_snapshot(policy),
        driver_snapshot,
        temp_keys: dedup_strings(temp_keys.iter().cloned()),
        multipart_uploads: dedup_multipart_targets(multipart_uploads.iter().cloned()),
    };

    let task = create_drive_task_with_owner::<StoragePolicyTempCleanupHandler>(
        state,
        TaskOwner::default(),
        &format!(
            "Clean deleted storage policy #{} temporary uploads",
            policy.id
        ),
        payload,
    )
    .await?;
    Ok(Some(task))
}

fn policy_snapshot(policy: &storage_policy::Model) -> StoragePolicyCleanupPolicySnapshot {
    StoragePolicyCleanupPolicySnapshot {
        id: policy.id,
        name: policy.name.clone(),
        connector_id: policy.connector_id.clone(),
        storage_config: policy.storage_config.as_ref().to_string(),
        max_file_size: policy.max_file_size,
        allowed_types: policy.allowed_types.as_ref().to_string(),
        is_default: policy.is_default,
        chunk_size: policy.chunk_size,
    }
}

fn policy_model_from_snapshot(
    policy: &StoragePolicyCleanupPolicySnapshot,
    now: chrono::DateTime<chrono::Utc>,
) -> storage_policy::Model {
    storage_policy::Model {
        id: policy.id,
        name: policy.name.clone(),
        connector_id: policy.connector_id.clone(),
        storage_config: StoredStoragePolicyConfig(policy.storage_config.clone()),
        max_file_size: policy.max_file_size,
        allowed_types: StoredStoragePolicyAllowedTypes(policy.allowed_types.clone()),
        is_default: policy.is_default,
        chunk_size: policy.chunk_size,
        created_at: now,
        updated_at: now,
    }
}

async fn delete_object_if_present(
    driver: &dyn StorageDriver,
    path: &str,
    stats: &mut CleanupRunStats,
) {
    match driver.delete(path).await {
        Ok(()) => stats.deleted_objects = stats.deleted_objects.saturating_add(1),
        Err(error) => match driver.exists(path).await {
            Ok(false) => stats.missing_objects = stats.missing_objects.saturating_add(1),
            Ok(true) => {
                stats.failed_objects = stats.failed_objects.saturating_add(1);
                stats.errors.push(format!("delete {path}: {error}"));
            }
            Err(exists_error) => {
                stats.failed_objects = stats.failed_objects.saturating_add(1);
                stats.errors.push(format!(
                    "delete {path}: {error}; existence check failed: {exists_error}"
                ));
            }
        },
    }
}

fn cleanup_target_count(payload: &StoragePolicyTempCleanupTaskPayload) -> Result<i64> {
    let total = payload
        .temp_keys
        .len()
        .checked_add(payload.multipart_uploads.len())
        .ok_or_else(|| {
            AsterError::internal_error("storage policy cleanup target count overflow")
        })?;
    Ok(aster_forge_utils::numbers::usize_to_i64(
        total,
        "storage policy cleanup target count",
    )?)
}

fn dedup_strings(values: impl Iterator<Item = String>) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    for value in values {
        if seen.insert(value.clone()) {
            out.push(value);
        }
    }
    out
}

fn dedup_multipart_targets(
    values: impl Iterator<Item = (String, String)>,
) -> Vec<StoragePolicyTempCleanupTarget> {
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    for (temp_key, multipart_id) in values {
        if seen.insert((temp_key.clone(), multipart_id.clone())) {
            out.push(StoragePolicyTempCleanupTarget {
                temp_key,
                multipart_id,
            });
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::connectors::test_support::{local_policy, onedrive_policy, remote_policy};
    use crate::storage::connectors::{
        OneDriveAccountMode, StoragePolicyCleanupDriverSnapshot, builtin_storage_connector_registry,
    };
    use aster_drive_model::types::{RemoteDownloadStrategy, RemoteUploadStrategy};
    use aster_drive_storage::{ConnectorId, StoragePolicyBehaviorConfig};

    fn registry() -> crate::storage::connectors::StorageConnectorRegistry {
        builtin_storage_connector_registry().expect("built-in connector registry")
    }

    #[test]
    fn credential_backed_cleanup_tasks_require_driver_snapshots() {
        let registry = registry();
        let onedrive = onedrive_policy(
            OneDriveAccountMode::Personal,
            Some("drive".to_string()),
            None,
            None,
            StoragePolicyBehaviorConfig::default(),
        );
        let local = local_policy("");
        assert!(!can_create_cleanup_task_with_snapshot(&registry, &onedrive, &None).unwrap());
        assert!(can_create_cleanup_task_with_snapshot(&registry, &local, &None).unwrap());

        for connector_id in [
            "asterdrive.storage.s3",
            "asterdrive.storage.alibaba_oss",
            "asterdrive.storage.sftp",
            "asterdrive.storage.azure_blob",
            "asterdrive.storage.tencent_cos",
        ] {
            let mut policy = local.clone();
            policy.connector_id = connector_id.to_string();
            assert!(
                !can_create_cleanup_task_with_snapshot(&registry, &policy, &None).unwrap(),
                "{connector_id} cleanup must not depend on process-local credentials"
            );
        }

        let snapshot = StoragePolicyCleanupDriverSnapshot::encode(
            ConnectorId::new("asterdrive.storage.onedrive"),
            1,
            &serde_json::json!({ "credential": "snapshot" }),
        )
        .unwrap();
        assert!(
            can_create_cleanup_task_with_snapshot(&registry, &onedrive, &Some(snapshot)).unwrap()
        );
    }

    #[test]
    fn remote_cleanup_task_requires_driver_snapshot() {
        let registry = registry();
        let remote = remote_policy(
            "",
            Some(7),
            RemoteDownloadStrategy::RelayStream,
            RemoteUploadStrategy::RelayStream,
        );
        assert!(!can_create_cleanup_task_with_snapshot(&registry, &remote, &None).unwrap());

        let snapshot = StoragePolicyCleanupDriverSnapshot::encode(
            ConnectorId::new("asterdrive.storage.remote"),
            1,
            &serde_json::json!({ "remote_node": 7 }),
        )
        .unwrap();
        assert!(
            can_create_cleanup_task_with_snapshot(&registry, &remote, &Some(snapshot)).unwrap()
        );
    }
}
