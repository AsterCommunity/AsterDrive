//! 存储策略间 blob 迁移任务。

use std::num::NonZeroU32;
use std::pin::Pin;
use std::task::{Context, Poll};

use chrono::Utc;
use serde::Serialize;
use tokio::io::{AsyncRead, AsyncReadExt, ReadBuf};

use crate::db::repository::{
    file_repo, policy_repo, revision_repo, storage_migration_checkpoint_repo,
};
use crate::errors::{AsterError, MapAsterErr, Result};
use crate::runtime::{PrimaryAppState, TaskRuntimeState};
use aster_drive_model::entities::{file_blob, storage_policy};
use aster_drive_model::types::BackgroundTaskKind;
use aster_drive_storage::{
    MultipartStorageCapabilities, MultipartStorageDriver, MultipartUploadMode, StorageDriver,
    StorageErrorKind,
};
use aster_forge_crypto::{Sha256Hasher, sha256_hex};
use aster_forge_db::transaction;
use aster_forge_tasks::{
    NewTask, TaskContext, TaskFailure, TaskHandler, TaskKind, TaskKindName, TaskLaneName,
    TaskProgress, TaskRun, TaskStepSpec, set_task_step_active, set_task_step_succeeded,
};
use aster_forge_utils::numbers::u64_to_i64;

use super::enqueue::enqueue_drive_task_in_txn;
use super::execution::TaskExecution;
use super::owner::TaskOwner;
use super::steps::{
    TASK_STEP_FINISH, TASK_STEP_MIGRATE_BLOBS, TASK_STEP_PREPARE_SOURCES, TASK_STEP_SCAN_BLOBS,
    TASK_STEP_WAITING,
};
use super::types::{
    StoragePolicyMigrationCapacityCheck, StoragePolicyMigrationDryRun,
    StoragePolicyMigrationDryRunWarning, StoragePolicyMigrationMode,
    StoragePolicyMigrationMultipartBlockReason, StoragePolicyMigrationMultipartPlan,
    StoragePolicyMigrationMultipartUploadMode, StoragePolicyMigrationTaskPayload,
    StoragePolicyMigrationTaskResult, TaskInfo,
};

const MIGRATION_BATCH_SIZE: u64 = 100;
const MIGRATION_MULTIPART_MIN_PART_SIZE: i64 = 5 * 1024 * 1024;
const MIGRATION_MULTIPART_PREFERRED_MAX_PART_SIZE: i64 = 64 * 1024 * 1024;
const MIGRATION_MULTIPART_HEAP_BUDGET: i64 = 64 * 1024 * 1024;
const MIGRATION_MULTIPART_PART_UPLOAD_MAX_ATTEMPTS: usize = 3;
const CHECKPOINT_STAGE_PREPARE_POLICIES: &str = "prepare_policies";
const CHECKPOINT_STAGE_MIGRATE_VIRTUAL_EMPTY: &str = "migrate_virtual_empty";
const CHECKPOINT_STAGE_MIGRATE_BLOBS: &str = "migrate_blobs";
const CHECKPOINT_STAGE_COMPLETE: &str = "complete";

pub(super) const STORAGE_POLICY_MIGRATION_STEPS: &[TaskStepSpec] = &[
    TaskStepSpec {
        key: TASK_STEP_WAITING,
        title: "Waiting",
    },
    TaskStepSpec {
        key: TASK_STEP_PREPARE_SOURCES,
        title: "Prepare storage policies",
    },
    TaskStepSpec {
        key: TASK_STEP_SCAN_BLOBS,
        title: "Scan source blobs",
    },
    TaskStepSpec {
        key: TASK_STEP_MIGRATE_BLOBS,
        title: "Migrate blobs",
    },
    TaskStepSpec {
        key: TASK_STEP_FINISH,
        title: "Finish migration",
    },
];

pub(crate) struct StoragePolicyMigrationHandler {
    state: PrimaryAppState,
}

impl StoragePolicyMigrationHandler {
    pub(in crate::services::task) fn new(state: PrimaryAppState) -> Self {
        Self { state }
    }
}

impl TaskKind for StoragePolicyMigrationHandler {
    const KIND: TaskKindName = TaskKindName::new("storage_policy_migration");
    const STEPS: &'static [TaskStepSpec] = STORAGE_POLICY_MIGRATION_STEPS;
    type Payload = StoragePolicyMigrationTaskPayload;
    type Output = StoragePolicyMigrationTaskResult;
}

impl TaskHandler for StoragePolicyMigrationHandler {
    const LANE: TaskLaneName = super::LANE_STORAGE_MIGRATION;
    const MAX_ATTEMPTS: NonZeroU32 = super::THREE_ATTEMPTS;
    type Error = AsterError;

    #[expect(
        clippy::disallowed_methods,
        reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
    )]
    async fn run(
        &self,
        task: TaskRun<'_, Self::Payload>,
        context: &TaskContext,
    ) -> Result<Self::Output> {
        let state = &self.state;
        let payload = task.payload().clone();
        let view = task.task();
        let mut steps = view.steps()?;
        let at = Utc::now();
        set_task_step_succeeded(
            &mut steps,
            TASK_STEP_WAITING,
            Some("Worker claimed task"),
            None,
            at,
        )?;
        set_task_step_active(
            &mut steps,
            TASK_STEP_PREPARE_SOURCES,
            Some("Loading storage policies"),
            None,
            at,
        )?;
        context
            .progress(TaskProgress {
                current: view.progress().0,
                total: view.progress().1,
                text: Some("Preparing storage migration"),
                steps: Some(&steps[..]),
            })
            .await?;

        let source_policy =
            policy_repo::find_by_id(state.writer_db(), payload.source_policy_id).await?;
        let target_policy =
            policy_repo::find_by_id(state.writer_db(), payload.target_policy_id).await?;
        validate_migration_plan(&payload, &source_policy, &target_policy)?;
        let target_driver = state.driver_registry().get_driver(&target_policy)?;
        if target_driver.extensions().stream_upload.is_none() {
            return Err(AsterError::storage_driver_error(
                "target storage policy does not support stream upload",
            ));
        }
        let source_has_stored_blobs = match payload.mode {
            StoragePolicyMigrationMode::Normal => true,
            StoragePolicyMigrationMode::RecoverAvailable => {
                file_repo::summarize_blobs_by_policy_and_backing(
                    state.writer_db(),
                    payload.source_policy_id,
                    aster_drive_model::types::file_blob::FileBlobBacking::Stored,
                )
                .await?
                .count
                    > 0
            }
        };
        let source_driver = source_has_stored_blobs
            .then(|| state.driver_registry().get_driver(&source_policy))
            .transpose()?;

        context.ensure_active()?;
        storage_migration_checkpoint_repo::set_stage(
            state.writer_db(),
            view.id(),
            CHECKPOINT_STAGE_MIGRATE_BLOBS,
            None,
        )
        .await?;
        let mut checkpoint =
            storage_migration_checkpoint_repo::get_by_task_id(state.writer_db(), view.id()).await?;

        let at = Utc::now();
        set_task_step_succeeded(
            &mut steps,
            TASK_STEP_PREPARE_SOURCES,
            Some("Storage policies are ready"),
            None,
            at,
        )?;
        set_task_step_active(
            &mut steps,
            TASK_STEP_SCAN_BLOBS,
            Some("Scanning source blobs"),
            None,
            at,
        )?;
        context
            .progress(TaskProgress {
                current: checkpoint.scanned_blobs,
                total: checkpoint.scanned_blobs,
                text: Some("Scanning source blobs"),
                steps: Some(&steps[..]),
            })
            .await?;

        let migration_context = BlobMigrationContext {
            state,
            execution: context,
            task_id: view.id(),
            source_policy_id: payload.source_policy_id,
            target_policy_id: payload.target_policy_id,
            target_multipart_part_size: target_policy.chunk_size,
            source_driver: source_driver.as_deref(),
            target_driver: target_driver.as_ref(),
        };

        if payload.mode == StoragePolicyMigrationMode::RecoverAvailable {
            storage_migration_checkpoint_repo::set_stage(
                state.writer_db(),
                view.id(),
                CHECKPOINT_STAGE_MIGRATE_VIRTUAL_EMPTY,
                None,
            )
            .await?;
            migrate_recovery_virtual_empty(&migration_context, &mut checkpoint).await?;
        }

        if source_has_stored_blobs || payload.mode == StoragePolicyMigrationMode::Normal {
            loop {
                context.ensure_active()?;
                let blobs = match payload.mode {
                    StoragePolicyMigrationMode::Normal => {
                        file_repo::find_blobs_by_policy_paginated(
                            state.writer_db(),
                            payload.source_policy_id,
                            checkpoint.last_processed_blob_id,
                            MIGRATION_BATCH_SIZE,
                        )
                        .await?
                    }
                    StoragePolicyMigrationMode::RecoverAvailable => {
                        file_repo::find_stored_blobs_by_policy_paginated(
                            state.writer_db(),
                            payload.source_policy_id,
                            checkpoint.last_processed_blob_id,
                            MIGRATION_BATCH_SIZE,
                        )
                        .await?
                    }
                };
                if blobs.is_empty() {
                    break;
                }

                let at = Utc::now();
                set_task_step_succeeded(
                    &mut steps,
                    TASK_STEP_SCAN_BLOBS,
                    Some("Source blob batch loaded"),
                    None,
                    at,
                )?;
                set_task_step_active(
                    &mut steps,
                    TASK_STEP_MIGRATE_BLOBS,
                    Some("Migrating blobs"),
                    None,
                    at,
                )?;

                for blob in blobs {
                    context.ensure_active()?;
                    let blob_id = blob.id;
                    let outcome = match migrate_one_blob(&migration_context, blob).await {
                        Ok(outcome) => outcome,
                        Err(error)
                            if payload.mode == StoragePolicyMigrationMode::RecoverAvailable
                                && error.storage_error_kind()
                                    == Some(aster_drive_storage::StorageErrorKind::NotFound) =>
                        {
                            advance_checkpoint(
                                state,
                                view.id(),
                                blob_id,
                                BlobMigrationOutcome {
                                    scanned: 1,
                                    failed: 1,
                                    ..Default::default()
                                },
                                Some(&error.to_string()),
                            )
                            .await?
                        }
                        Err(error) => return Err(error),
                    };

                    checkpoint = storage_migration_checkpoint_repo::get_by_task_id(
                        state.writer_db(),
                        view.id(),
                    )
                    .await?;
                    let current = checkpoint
                        .migrated_blobs
                        .saturating_add(checkpoint.merged_blobs)
                        .saturating_add(checkpoint.skipped_blobs)
                        .saturating_add(checkpoint.failed_blobs);
                    let total = checkpoint.scanned_blobs.max(current);
                    context
                        .progress(TaskProgress {
                            current,
                            total,
                            text: Some(&format!(
                                "Migrated {}, merged {}, skipped {} blob(s)",
                                checkpoint.migrated_blobs,
                                checkpoint.merged_blobs,
                                checkpoint.skipped_blobs
                            )),
                            steps: Some(&steps[..]),
                        })
                        .await?;

                    if outcome.failed > 0 && payload.mode == StoragePolicyMigrationMode::Normal {
                        break;
                    }
                }
            }
        }

        context.ensure_active()?;
        checkpoint = storage_migration_checkpoint_repo::set_stage(
            state.writer_db(),
            view.id(),
            CHECKPOINT_STAGE_COMPLETE,
            None,
        )
        .await?;
        let at = Utc::now();
        set_task_step_succeeded(
            &mut steps,
            TASK_STEP_MIGRATE_BLOBS,
            Some("Blob migration finished"),
            None,
            at,
        )?;
        set_task_step_active(
            &mut steps,
            TASK_STEP_FINISH,
            Some("Finalizing migration"),
            None,
            at,
        )?;
        let remaining_blobs = i64::try_from(
            file_repo::count_blobs_by_policy(state.writer_db(), payload.source_policy_id).await?,
        )
        .map_err(|_| {
            AsterError::internal_error("remaining storage migration blob count overflow")
        })?;
        let result = StoragePolicyMigrationTaskResult {
            source_policy_id: payload.source_policy_id,
            target_policy_id: payload.target_policy_id,
            scanned_blobs: checkpoint.scanned_blobs,
            migrated_blobs: checkpoint.migrated_blobs,
            merged_blobs: checkpoint.merged_blobs,
            skipped_blobs: checkpoint.skipped_blobs,
            failed_blobs: checkpoint.failed_blobs,
            migrated_bytes: checkpoint.migrated_bytes,
            renamed_opaque_blobs: checkpoint.renamed_opaque_blobs,
            remaining_blobs,
        };
        set_task_step_succeeded(
            &mut steps,
            TASK_STEP_FINISH,
            Some("Storage migration completed"),
            None,
            Utc::now(),
        )?;
        let current = checkpoint
            .migrated_blobs
            .saturating_add(checkpoint.merged_blobs)
            .saturating_add(checkpoint.skipped_blobs)
            .saturating_add(checkpoint.failed_blobs);
        context
            .progress(TaskProgress {
                current,
                total: checkpoint.scanned_blobs.max(current),
                text: Some("Storage migration completed"),
                steps: Some(&steps[..]),
            })
            .await?;
        Ok(result)
    }

    fn failure(&self, error: &AsterError) -> TaskFailure {
        TaskFailure::new(
            super::retry::default_retry_class(error),
            error.code(),
            error,
        )
    }
}

#[derive(Debug, Clone)]
pub(crate) struct CreateStoragePolicyMigrationInput {
    pub source_policy_id: i64,
    pub target_policy_id: i64,
    pub mode: StoragePolicyMigrationMode,
    pub recovery_plan_hash: Option<String>,
    pub creator_user_id: i64,
}

#[derive(Debug, Clone, Copy, Default)]
struct BlobMigrationOutcome {
    scanned: i64,
    migrated: i64,
    merged: i64,
    skipped: i64,
    failed: i64,
    migrated_bytes: i64,
    renamed_opaque_blobs: i64,
}

struct BlobMigrationContext<'a> {
    state: &'a PrimaryAppState,
    execution: &'a TaskContext,
    task_id: i64,
    source_policy_id: i64,
    target_policy_id: i64,
    target_multipart_part_size: i64,
    source_driver: Option<&'a dyn StorageDriver>,
    target_driver: &'a dyn StorageDriver,
}

struct StoragePolicyMigrationPreflight {
    source_policy: storage_policy::Model,
    target_policy: storage_policy::Model,
    source_recovery_probe:
        Option<crate::services::storage_policy::recoverability::StoragePolicyRecoveryProbe>,
    dry_run: StoragePolicyMigrationDryRun,
}

#[derive(Debug, Clone, Copy)]
struct MigrationMultipartPartPlan {
    part_size: i64,
    part_count: i64,
    provider_max_parts: i64,
    provider_max_part_size: Option<i64>,
    upload_mode: MultipartUploadMode,
    can_start: bool,
}

struct MultipartPartRetry<'a> {
    multipart: &'a dyn MultipartStorageDriver,
    source_driver: &'a dyn StorageDriver,
    source_path: &'a str,
    target_path: &'a str,
    upload_id: &'a str,
    part_number: i32,
    offset: i64,
    part_size: i64,
    context: &'a TaskContext,
}

fn migration_multipart_part_plan(
    blob_size: i64,
    configured_part_size: i64,
    capabilities: MultipartStorageCapabilities,
) -> Result<MigrationMultipartPartPlan> {
    if blob_size < 0 {
        return Err(AsterError::internal_error(format!(
            "storage migration blob size cannot be negative: {blob_size}"
        )));
    }
    let max_parts = i64::try_from(capabilities.max_parts).map_err(|_| {
        AsterError::internal_error("storage migration multipart max parts exceeds i64 range")
    })?;
    if max_parts <= 0 {
        return Err(AsterError::validation_error(
            "storage migration multipart provider max parts must be positive",
        ));
    }
    let min_part_size = i64::try_from(capabilities.min_part_size).map_err(|_| {
        AsterError::internal_error(
            "storage migration multipart minimum part size exceeds i64 range",
        )
    })?;
    let configured_part_size = configured_part_size
        .clamp(
            MIGRATION_MULTIPART_MIN_PART_SIZE,
            MIGRATION_MULTIPART_PREFERRED_MAX_PART_SIZE,
        )
        .max(min_part_size);
    let count_limited_part_size = if blob_size == 0 {
        configured_part_size
    } else {
        blob_size
            .checked_add(max_parts.saturating_sub(1))
            .and_then(|total| total.checked_div(max_parts))
            .ok_or_else(|| {
                AsterError::internal_error("storage migration multipart size overflow")
            })?
    };
    let part_size = configured_part_size.max(count_limited_part_size);
    let part_count = if blob_size == 0 {
        0
    } else {
        blob_size
            .checked_add(part_size.saturating_sub(1))
            .and_then(|total| total.checked_div(part_size))
            .ok_or_else(|| {
                AsterError::internal_error("storage migration multipart part count overflow")
            })?
    };
    let provider_max_part_size = capabilities
        .max_part_size
        .map(|size| {
            i64::try_from(size).map_err(|_| {
                AsterError::internal_error(
                    "storage migration provider max part size exceeds i64 range",
                )
            })
        })
        .transpose()?;
    let provider_size_ok = provider_max_part_size.is_none_or(|max| part_size <= max);
    let reader_size_ok = match capabilities.upload_mode {
        MultipartUploadMode::NativeStreaming => true,
        MultipartUploadMode::Buffered { max_size } => i64::try_from(max_size)
            .is_ok_and(|max| part_size <= max.min(MIGRATION_MULTIPART_HEAP_BUDGET)),
    };
    let provider_object_size_ok = capabilities
        .max_object_size
        .is_none_or(|max| u64::try_from(blob_size).is_ok_and(|size| size <= max));
    Ok(MigrationMultipartPartPlan {
        part_size,
        part_count,
        provider_max_parts: max_parts,
        provider_max_part_size,
        upload_mode: capabilities.upload_mode,
        can_start: part_count <= max_parts
            && provider_size_ok
            && reader_size_ok
            && provider_object_size_ok,
    })
}

fn multipart_plan_for_dry_run(
    blob_size: i64,
    configured_part_size: i64,
    capabilities: MultipartStorageCapabilities,
) -> Result<Option<StoragePolicyMigrationMultipartPlan>> {
    if blob_size <= 0 {
        return Ok(None);
    }
    let plan = migration_multipart_part_plan(blob_size, configured_part_size, capabilities)?;
    let multipart_required = blob_size > plan.part_size;
    let reason = if plan.can_start || !multipart_required {
        None
    } else {
        Some(
            if capabilities
                .max_object_size
                .is_some_and(|max| u64::try_from(blob_size).is_ok_and(|size| size > max))
            {
                StoragePolicyMigrationMultipartBlockReason::ProviderObjectSize
            } else if matches!(plan.upload_mode, MultipartUploadMode::Buffered { .. })
                && plan.part_size > MIGRATION_MULTIPART_HEAP_BUDGET
            {
                StoragePolicyMigrationMultipartBlockReason::BufferedHeapBudget
            } else {
                StoragePolicyMigrationMultipartBlockReason::ProviderLimits
            },
        )
    };
    Ok(Some(StoragePolicyMigrationMultipartPlan {
        blob_size,
        part_size: plan.part_size,
        part_count: plan.part_count,
        provider_max_parts: plan.provider_max_parts,
        provider_max_part_size: plan.provider_max_part_size,
        heap_budget: MIGRATION_MULTIPART_HEAP_BUDGET,
        upload_mode: match plan.upload_mode {
            MultipartUploadMode::NativeStreaming => {
                StoragePolicyMigrationMultipartUploadMode::NativeStreaming
            }
            MultipartUploadMode::Buffered { .. } => {
                StoragePolicyMigrationMultipartUploadMode::Buffered
            }
        },
        can_start: plan.can_start || !multipart_required,
        reason,
    }))
}

pub(crate) async fn create_storage_policy_migration_task(
    state: &PrimaryAppState,
    input: CreateStoragePolicyMigrationInput,
) -> Result<TaskInfo> {
    let preflight = build_storage_policy_migration_preflight(state, input.clone()).await?;
    if !preflight.dry_run.can_start {
        if let Some(plan) = preflight.dry_run.multipart_plan.as_ref()
            && !plan.can_start
        {
            return Err(AsterError::validation_error(
                "target multipart capability cannot represent this migration",
            ));
        }
        return Err(AsterError::validation_error(
            "target storage capacity is insufficient for this migration",
        ));
    }
    let source_policy = preflight.source_policy;
    let target_policy = preflight.target_policy;
    let plan_hash = migration_plan_hash(
        input.source_policy_id,
        input.target_policy_id,
        input.mode,
        preflight
            .source_recovery_probe
            .as_ref()
            .map(|probe| probe.plan_hash.as_str()),
        &source_policy,
        &target_policy,
    )?;
    let payload = StoragePolicyMigrationTaskPayload {
        source_policy_id: input.source_policy_id,
        target_policy_id: input.target_policy_id,
        mode: input.mode,
        plan_hash: plan_hash.clone(),
        source_policy_updated_at: source_policy.updated_at,
        target_policy_updated_at: target_policy.updated_at,
        source_recovery_probe: preflight.source_recovery_probe,
    };

    let task = transaction::with_transaction(state.writer_db(), async |txn| {
        let first_policy_id = input.source_policy_id.min(input.target_policy_id);
        let second_policy_id = input.source_policy_id.max(input.target_policy_id);
        policy_repo::lock_by_id(txn, first_policy_id).await?;
        policy_repo::lock_by_id(txn, second_policy_id).await?;
        if storage_migration_checkpoint_repo::has_active_conflict(
            txn,
            state.task_queue(),
            input.source_policy_id,
            input.target_policy_id,
        )
        .await?
        {
            return Err(AsterError::validation_error(
                "a conflicting active storage policy migration already exists",
            ));
        }

        let owner = TaskOwner {
            creator_user_id: Some(input.creator_user_id),
            team_id: None,
            share_id: None,
        };
        let task = NewTask::<StoragePolicyMigrationHandler>::new(
            format!(
                "Migrate storage policy #{} to #{}",
                input.source_policy_id, input.target_policy_id
            ),
            payload.clone(),
        );
        let (view, _) = enqueue_drive_task_in_txn(state, txn, owner, task).await?;
        storage_migration_checkpoint_repo::create(
            txn,
            storage_migration_checkpoint_repo::CreateCheckpointInput {
                task_id: view.id(),
                source_policy_id: input.source_policy_id,
                target_policy_id: input.target_policy_id,
                plan_hash: &plan_hash,
                stage: CHECKPOINT_STAGE_PREPARE_POLICIES,
            },
        )
        .await?;
        Ok(view)
    })
    .await?;

    tracing::debug!(
        task_id = task.id(),
        kind = task.kind(),
        event = "enqueue_committed",
        "background task enqueue committed"
    );
    TaskRuntimeState::task_queue(state).wake();
    super::get_task_in_scope(
        state,
        crate::services::workspace::storage::WorkspaceStorageScope::Personal {
            user_id: input.creator_user_id,
        },
        task.id(),
    )
    .await
}

pub(crate) async fn dry_run_storage_policy_migration(
    state: &PrimaryAppState,
    input: CreateStoragePolicyMigrationInput,
) -> Result<StoragePolicyMigrationDryRun> {
    Ok(build_storage_policy_migration_preflight(state, input)
        .await?
        .dry_run)
}

async fn build_storage_policy_migration_preflight(
    state: &PrimaryAppState,
    input: CreateStoragePolicyMigrationInput,
) -> Result<StoragePolicyMigrationPreflight> {
    validate_storage_policy_migration_input(&input)?;
    ensure_no_active_storage_policy_migration(state, &input).await?;
    let source_policy = policy_repo::find_by_id(state.writer_db(), input.source_policy_id).await?;
    let target_policy = policy_repo::find_by_id(state.writer_db(), input.target_policy_id).await?;
    let source_recovery_probe = match input.mode {
        StoragePolicyMigrationMode::Normal => None,
        StoragePolicyMigrationMode::RecoverAvailable => {
            let expected_hash = input.recovery_plan_hash.as_deref().ok_or_else(|| {
                AsterError::validation_error(
                    "recovery_plan_hash is required for recover_available migration",
                )
            })?;
            let probe =
                crate::services::storage_policy::recoverability::probe_policy_recoverability(
                    state,
                    input.source_policy_id,
                )
                .await?;
            if probe.plan_hash != expected_hash {
                return Err(AsterError::validation_error(
                    "storage recovery probe no longer matches current source policy",
                ));
            }
            if !probe.can_start_recovery {
                return Err(AsterError::validation_error(
                    "storage recovery probe did not find any recoverable source content",
                ));
            }
            Some(probe)
        }
    };
    let target_driver = state.driver_registry().get_driver(&target_policy)?;
    let target_supports_stream_upload = target_driver.extensions().stream_upload.is_some();
    if !target_supports_stream_upload {
        return Err(AsterError::storage_driver_error(
            "target storage policy does not support stream upload",
        ));
    }
    probe_storage_migration_target(target_driver.as_ref()).await?;

    let summary =
        file_repo::summarize_blobs_by_policy(state.writer_db(), input.source_policy_id).await?;
    let hash_kinds =
        file_repo::summarize_blob_hash_kinds_by_policy(state.writer_db(), input.source_policy_id)
            .await?;
    let missing_summary = file_repo::summarize_missing_blobs_between_policies(
        state.writer_db(),
        input.source_policy_id,
        input.target_policy_id,
    )
    .await?;
    let target_matching_blob_count = summary.count.saturating_sub(missing_summary.count);
    let opaque_key_conflict_count = file_repo::count_opaque_hash_conflicts_between_policies(
        state.writer_db(),
        input.source_policy_id,
        input.target_policy_id,
    )
    .await?;
    let (target_capacity, _target_capacity_diagnostic) =
        crate::services::storage_policy::policy::capacity_info_or_status(
            target_driver.as_ref(),
            &target_policy.connector_id,
        )
        .await;
    let target_capacity_check =
        migration_capacity_check(&target_capacity, missing_summary.total_size);
    let multipart_plan = target_driver
        .extensions()
        .multipart
        .filter(|_| missing_summary.count > 0)
        .map(|multipart| {
            multipart_plan_for_dry_run(
                missing_summary.max_size,
                target_policy.chunk_size,
                multipart.capabilities(),
            )
        })
        .transpose()?
        .flatten();
    let multipart_can_start = multipart_plan.as_ref().is_none_or(|plan| plan.can_start);
    let mut warnings = match target_capacity_check {
        StoragePolicyMigrationCapacityCheck::Unsupported
        | StoragePolicyMigrationCapacityCheck::Unavailable => {
            vec![StoragePolicyMigrationDryRunWarning::TargetCapacityUnavailable]
        }
        StoragePolicyMigrationCapacityCheck::Sufficient
        | StoragePolicyMigrationCapacityCheck::Insufficient => Vec::new(),
    };
    if multipart_plan.as_ref().is_some_and(|plan| !plan.can_start) {
        warnings.push(StoragePolicyMigrationDryRunWarning::MultipartCapabilityUnavailable);
    }
    let can_start = storage_policy_migration_can_start(&target_capacity_check);

    Ok(StoragePolicyMigrationPreflight {
        source_policy,
        target_policy,
        dry_run: StoragePolicyMigrationDryRun {
            source_policy_id: input.source_policy_id,
            target_policy_id: input.target_policy_id,
            source_blob_count: summary.count,
            source_total_bytes: summary.total_size,
            content_sha256_blob_count: hash_kinds.content_sha256_count,
            opaque_blob_count: hash_kinds.opaque_count,
            target_matching_blob_count,
            estimated_copy_blob_count: missing_summary.count,
            opaque_key_conflict_count,
            target_supports_stream_upload,
            target_connection_ok: true,
            target_capacity_check,
            target_capacity,
            multipart_plan,
            source_recovery_probe: source_recovery_probe.clone(),
            can_start: can_start
                && multipart_can_start
                && source_recovery_probe
                    .as_ref()
                    .is_none_or(|probe| probe.can_start_recovery),
            warnings,
        },
        source_recovery_probe,
    })
}

fn migration_capacity_check(
    capacity: &aster_drive_storage::StorageCapacityInfo,
    required_bytes: i64,
) -> StoragePolicyMigrationCapacityCheck {
    match capacity.assess(required_bytes) {
        aster_drive_storage::StorageCapacityAssessment::Sufficient { .. } => {
            StoragePolicyMigrationCapacityCheck::Sufficient
        }
        aster_drive_storage::StorageCapacityAssessment::Insufficient { .. } => {
            StoragePolicyMigrationCapacityCheck::Insufficient
        }
        aster_drive_storage::StorageCapacityAssessment::Unsupported => {
            StoragePolicyMigrationCapacityCheck::Unsupported
        }
        aster_drive_storage::StorageCapacityAssessment::Unavailable => {
            StoragePolicyMigrationCapacityCheck::Unavailable
        }
    }
}

fn storage_policy_migration_can_start(
    capacity_check: &StoragePolicyMigrationCapacityCheck,
) -> bool {
    !matches!(
        capacity_check,
        StoragePolicyMigrationCapacityCheck::Insufficient
    )
}

/// Validates source and target policy identities before migration preflight.
fn validate_storage_policy_migration_input(
    input: &CreateStoragePolicyMigrationInput,
) -> Result<()> {
    if input.source_policy_id <= 0 || input.target_policy_id <= 0 {
        return Err(AsterError::validation_error(
            "source_policy_id and target_policy_id must be greater than 0",
        ));
    }
    if input.source_policy_id == input.target_policy_id {
        return Err(AsterError::validation_error(
            "source_policy_id and target_policy_id must be different",
        ));
    }
    Ok(())
}

async fn ensure_no_active_storage_policy_migration(
    state: &PrimaryAppState,
    input: &CreateStoragePolicyMigrationInput,
) -> Result<()> {
    let conflict = transaction::with_transaction(state.writer_db(), async |txn| {
        storage_migration_checkpoint_repo::has_active_conflict(
            txn,
            state.task_queue(),
            input.source_policy_id,
            input.target_policy_id,
        )
        .await
    })
    .await?;
    if conflict {
        return Err(AsterError::validation_error(
            "a conflicting active storage policy migration already exists",
        ));
    }
    Ok(())
}

pub(crate) async fn resume_storage_policy_migration_for_admin(
    state: &PrimaryAppState,
    task_id: i64,
    audit_ctx: &crate::services::ops::audit::AuditContext,
) -> Result<TaskInfo> {
    let task = TaskRuntimeState::task_queue(state)
        .find(task_id)
        .await?
        .ok_or_else(|| AsterError::record_not_found(format!("task #{task_id}")))?;
    if task.kind() != BackgroundTaskKind::StoragePolicyMigration.as_str() {
        return Err(AsterError::validation_error(
            "only storage policy migration tasks can be resumed from this endpoint",
        ));
    }
    let scope = super::enqueue::task_scope(state, &task).await?;
    super::retry_task_in_scope_with_audit(state, scope, task_id, audit_ctx).await
}

async fn probe_storage_migration_target(driver: &dyn StorageDriver) -> Result<()> {
    let test_path = format!("_aster_migration_preflight-{}", uuid::Uuid::new_v4());
    driver.put(&test_path, b"ok").await.map_aster_err_ctx(
        "storage migration target write test",
        AsterError::storage_driver_error,
    )?;
    driver
        .delete(&test_path)
        .await
        .inspect_err(|error| {
            tracing::warn!(path = %test_path, "failed to clean up storage migration preflight object: {error}");
        })
        .map_aster_err_ctx(
            "storage migration target cleanup test",
            AsterError::storage_driver_error,
        )?;
    Ok(())
}

/// Migrates the source policy's shared virtual-empty blob before any stored-object read.
///
/// A policy can contain at most one virtual-empty row under the backing uniqueness
/// constraint. The stored-object cursor is deliberately preserved because this phase
/// may run again after a worker lease handoff. No source driver method is called.
async fn migrate_recovery_virtual_empty(
    migration: &BlobMigrationContext<'_>,
    checkpoint: &mut aster_drive_model::entities::storage_migration_checkpoint::Model,
) -> Result<()> {
    let Some(source_blob) = file_repo::find_virtual_empty_blob_by_policy(
        migration.state.writer_db(),
        migration.source_policy_id,
    )
    .await?
    else {
        return Ok(());
    };
    let cursor = checkpoint.last_processed_blob_id;
    let target_blob = file_repo::find_virtual_empty_blob_by_policy(
        migration.state.writer_db(),
        migration.target_policy_id,
    )
    .await?;

    let updated = transaction::with_transaction(migration.state.writer_db(), async |txn| {
        let outcome = if let Some(target_blob) = target_blob {
            let source_locked = file_repo::lock_blob_by_id(txn, source_blob.id).await?;
            if source_locked.policy_id != migration.source_policy_id {
                BlobMigrationOutcome {
                    scanned: 1,
                    skipped: 1,
                    ..Default::default()
                }
            } else {
                let target_locked = file_repo::lock_blob_by_id(txn, target_blob.id).await?;
                if !target_locked.is_virtual_empty() {
                    return Err(AsterError::internal_error(format!(
                        "recovery target blob #{} is not virtual-empty",
                        target_locked.id
                    )));
                }
                file_repo::replace_file_blob_refs(txn, source_locked.id, target_locked.id).await?;
                revision_repo::replace_blob_refs(txn, source_locked.id, target_locked.id).await?;
                file_repo::increment_blob_ref_count_by(
                    txn,
                    target_locked.id,
                    source_locked.ref_count,
                )
                .await?;
                file_repo::delete_blob_by_id(txn, source_locked.id).await?;
                BlobMigrationOutcome {
                    scanned: 1,
                    merged: 1,
                    ..Default::default()
                }
            }
        } else {
            let moved = file_repo::move_virtual_empty_blob_policy_if_current(
                txn,
                source_blob.id,
                migration.source_policy_id,
                migration.target_policy_id,
            )
            .await?;
            if moved {
                BlobMigrationOutcome {
                    scanned: 1,
                    migrated: 1,
                    ..Default::default()
                }
            } else {
                BlobMigrationOutcome {
                    scanned: 1,
                    skipped: 1,
                    ..Default::default()
                }
            }
        };
        storage_migration_checkpoint_repo::advance(
            txn,
            migration.task_id,
            CHECKPOINT_STAGE_MIGRATE_BLOBS,
            cursor,
            checkpoint_delta(outcome),
            None,
        )
        .await
    })
    .await?;
    *checkpoint = updated;
    Ok(())
}

async fn migrate_one_blob(
    migration: &BlobMigrationContext<'_>,
    blob: file_blob::Model,
) -> Result<BlobMigrationOutcome> {
    let BlobMigrationContext {
        state,
        execution: context,
        task_id,
        source_policy_id,
        target_policy_id,
        target_driver,
        ..
    } = *migration;
    let latest = match file_repo::find_blob_by_id(state.writer_db(), blob.id).await {
        Ok(blob) => blob,
        Err(error) if error.code() == "E006" => {
            return advance_checkpoint(
                state,
                task_id,
                blob.id,
                BlobMigrationOutcome {
                    scanned: 1,
                    skipped: 1,
                    ..Default::default()
                },
                None,
            )
            .await;
        }
        Err(error) => return Err(error),
    };
    if latest.policy_id != source_policy_id {
        return advance_checkpoint(
            state,
            task_id,
            latest.id,
            BlobMigrationOutcome {
                scanned: 1,
                skipped: 1,
                ..Default::default()
            },
            None,
        )
        .await;
    }

    if latest.is_virtual_empty() {
        if let Some(target) =
            file_repo::find_virtual_empty_blob_by_policy(state.writer_db(), target_policy_id)
                .await?
        {
            return merge_blob_records(state, task_id, latest, target).await;
        }

        let move_result = transaction::with_transaction(state.writer_db(), async |txn| {
            let moved = file_repo::move_virtual_empty_blob_policy_if_current(
                txn,
                latest.id,
                source_policy_id,
                target_policy_id,
            )
            .await?;
            let outcome = if moved {
                BlobMigrationOutcome {
                    scanned: 1,
                    migrated: 1,
                    ..Default::default()
                }
            } else {
                BlobMigrationOutcome {
                    scanned: 1,
                    skipped: 1,
                    ..Default::default()
                }
            };
            storage_migration_checkpoint_repo::advance(
                txn,
                task_id,
                CHECKPOINT_STAGE_MIGRATE_BLOBS,
                latest.id,
                checkpoint_delta(outcome),
                None,
            )
            .await?;
            Ok(outcome)
        })
        .await;
        return match move_result {
            Ok(outcome) => Ok(outcome),
            Err(move_error) => {
                if let Some(target) = file_repo::find_virtual_empty_blob_by_policy(
                    state.writer_db(),
                    target_policy_id,
                )
                .await?
                {
                    merge_blob_records(state, task_id, latest, target).await
                } else {
                    Err(move_error)
                }
            }
        };
    }

    let content_hash = is_content_sha256_blob_key(&latest.hash);
    let existing_target_blob =
        file_repo::find_blob_by_hash(state.writer_db(), &latest.hash, target_policy_id).await?;
    if let Some(target_blob) = existing_target_blob.as_ref()
        && content_hash
    {
        verify_existing_target(
            context,
            target_driver,
            target_blob,
            &latest.hash,
            latest.size,
        )
        .await?;
        return merge_blob_records(state, task_id, latest, target_blob.clone()).await;
    }
    let renamed_opaque_blob = !content_hash && existing_target_blob.is_some();
    let target_hash = if content_hash || !renamed_opaque_blob {
        latest.hash.clone()
    } else {
        format!("migration-{}", uuid::Uuid::new_v4())
    };
    // Physical publication belongs to this migration attempt. The content hash
    // remains the deduplication identity in metadata, but a failed source can
    // never overwrite another publisher's object before digest verification.
    let target_path = match target_driver.extensions().local_path {
        Some(_) => aster_drive_storage::object_path::new_local_blob().1,
        None => aster_drive_storage::object_path::new_blob_path(),
    };

    copy_blob_streaming(migration, &latest, &target_path).await?;
    let move_result = transaction::with_transaction(state.writer_db(), async |txn| {
        let moved = file_repo::move_blob_policy_if_current(
            txn,
            latest.id,
            source_policy_id,
            target_policy_id,
            &target_hash,
            &target_path,
        )
        .await?;
        let outcome = if moved {
            BlobMigrationOutcome {
                scanned: 1,
                migrated: 1,
                migrated_bytes: latest.size,
                renamed_opaque_blobs: if renamed_opaque_blob { 1 } else { 0 },
                ..Default::default()
            }
        } else {
            BlobMigrationOutcome {
                scanned: 1,
                skipped: 1,
                ..Default::default()
            }
        };
        storage_migration_checkpoint_repo::advance(
            txn,
            task_id,
            CHECKPOINT_STAGE_MIGRATE_BLOBS,
            latest.id,
            checkpoint_delta(outcome),
            None,
        )
        .await?;
        Ok::<_, AsterError>(outcome)
    })
    .await;
    match move_result {
        Ok(moved) => {
            if moved.skipped > 0 {
                cleanup_owned_migration_object(target_driver, &target_path).await;
            }
            Ok(moved)
        }
        Err(error) => {
            // A lost commit acknowledgement does not prove the object stayed
            // unpublished. Keep the unique candidate for recovery in that case.
            if !error.database_commit_outcome_uncertain() {
                cleanup_owned_migration_object(target_driver, &target_path).await;
                if content_hash
                    && error.database_error_kind()
                        == Some(aster_forge_db::DatabaseErrorKind::UniqueConstraint)
                {
                    context.ensure_active()?;
                    if let Some(target) = file_repo::find_blob_by_hash(
                        state.writer_db(),
                        &latest.hash,
                        target_policy_id,
                    )
                    .await?
                    {
                        verify_existing_target(
                            context,
                            target_driver,
                            &target,
                            &latest.hash,
                            latest.size,
                        )
                        .await?;
                        return merge_blob_records(state, task_id, latest, target).await;
                    }
                }
            }
            Err(error)
        }
    }
}

async fn cleanup_owned_migration_object(target_driver: &dyn StorageDriver, target_path: &str) {
    if let Err(error) = target_driver.delete(target_path).await {
        tracing::warn!(
            target_path,
            "failed to cleanup owned migration candidate: {error}"
        );
    }
}

async fn merge_blob_records(
    state: &PrimaryAppState,
    task_id: i64,
    old_blob: file_blob::Model,
    target_blob: file_blob::Model,
) -> Result<BlobMigrationOutcome> {
    transaction::with_transaction(state.writer_db(), async |txn| {
        let old_locked = file_repo::lock_blob_by_id(txn, old_blob.id).await?;
        if old_locked.policy_id != old_blob.policy_id {
            let outcome = BlobMigrationOutcome {
                scanned: 1,
                skipped: 1,
                ..Default::default()
            };
            storage_migration_checkpoint_repo::advance(
                txn,
                task_id,
                CHECKPOINT_STAGE_MIGRATE_BLOBS,
                old_blob.id,
                checkpoint_delta(outcome),
                None,
            )
            .await?;
            return Ok(outcome);
        }
        let target_locked = file_repo::lock_blob_by_id(txn, target_blob.id).await?;
        if target_locked.hash != old_locked.hash || target_locked.size != old_locked.size {
            return Err(AsterError::validation_error(
                "target blob no longer matches source blob",
            ));
        }
        file_repo::replace_file_blob_refs(txn, old_locked.id, target_locked.id).await?;
        revision_repo::replace_blob_refs(txn, old_locked.id, target_locked.id).await?;
        file_repo::increment_blob_ref_count_by(txn, target_locked.id, old_locked.ref_count).await?;
        file_repo::delete_blob_by_id(txn, old_locked.id).await?;
        let outcome = BlobMigrationOutcome {
            scanned: 1,
            merged: 1,
            migrated_bytes: old_locked.size,
            ..Default::default()
        };
        storage_migration_checkpoint_repo::advance(
            txn,
            task_id,
            CHECKPOINT_STAGE_MIGRATE_BLOBS,
            old_locked.id,
            checkpoint_delta(outcome),
            None,
        )
        .await?;
        Ok(outcome)
    })
    .await
}

async fn advance_checkpoint(
    state: &PrimaryAppState,
    task_id: i64,
    last_processed_blob_id: i64,
    outcome: BlobMigrationOutcome,
    last_error: Option<&str>,
) -> Result<BlobMigrationOutcome> {
    storage_migration_checkpoint_repo::advance(
        state.writer_db(),
        task_id,
        CHECKPOINT_STAGE_MIGRATE_BLOBS,
        last_processed_blob_id,
        checkpoint_delta(outcome),
        last_error,
    )
    .await?;
    Ok(outcome)
}

fn checkpoint_delta(
    outcome: BlobMigrationOutcome,
) -> storage_migration_checkpoint_repo::CheckpointDelta {
    storage_migration_checkpoint_repo::CheckpointDelta {
        scanned_blobs: outcome.scanned,
        migrated_blobs: outcome.migrated,
        merged_blobs: outcome.merged,
        skipped_blobs: outcome.skipped,
        failed_blobs: outcome.failed,
        migrated_bytes: outcome.migrated_bytes,
        renamed_opaque_blobs: outcome.renamed_opaque_blobs,
    }
}

async fn copy_blob_streaming(
    migration: &BlobMigrationContext<'_>,
    blob: &file_blob::Model,
    target_path: &str,
) -> Result<()> {
    let BlobMigrationContext {
        execution: context,
        target_multipart_part_size,
        source_driver,
        target_driver,
        ..
    } = *migration;
    context.ensure_active()?;
    let source_path = blob.storage_path_for_connector().ok_or_else(|| {
        AsterError::validation_error("virtual-empty blobs must migrate as metadata-only records")
    })?;
    if let Some(multipart) = target_driver.extensions().multipart
        && should_use_multipart_migration(
            blob.size,
            target_multipart_part_size,
            multipart.capabilities(),
        )?
    {
        // Large single PUT streams are not safely retryable: the S3 SDK cannot
        // clone an in-flight reader after a timeout. Multipart migration keeps
        // each retryable unit bounded and aborts the upload before the blob row
        // is moved if any part fails.
        return copy_blob_multipart(migration, multipart, blob, target_path).await;
    }

    let source_driver = source_driver.ok_or_else(|| {
        AsterError::storage_driver_error(
            "source storage driver is unavailable for a stored blob migration",
        )
    })?;
    let source_stream = source_driver.get_stream(source_path).await?;
    context.ensure_active()?;
    let hashing_reader = HashingReader::new(source_stream, (*context).clone());
    let digest = hashing_reader.digest_handle();
    let stream_upload = target_driver.extensions().stream_upload.ok_or_else(|| {
        AsterError::storage_driver_error("target storage policy does not support stream upload")
    })?;
    // blob.hash 是内容 sha256 时先承诺签名：follower 收完对账，源读或链路
    // 篡改都会被拒；synthetic key 的 blob 退回占位签，靠 part 响应对账语义
    // （remote driver 内部 tee 比对）兜底。
    let upload_result = if is_content_sha256_blob_key(&blob.hash) {
        stream_upload
            .put_reader_with_sha256(target_path, Box::new(hashing_reader), blob.size, &blob.hash)
            .await
    } else {
        stream_upload
            .put_reader(target_path, Box::new(hashing_reader), blob.size)
            .await
    };
    if let Err(error) = upload_result {
        // A streaming PUT can fail after the remote side has already accepted
        // bytes, especially when the client times out waiting for the response.
        // The blob row has not moved yet, so best-effort cleanup prevents
        // repeated migration retries from leaving orphan target objects behind.
        cleanup_owned_migration_object(target_driver, target_path).await;
        return Err(error.into());
    }
    let verify_result = async {
        context.ensure_active()?;
        let copied_hash = digest.finish_hex()?;
        if is_content_sha256_blob_key(&blob.hash) && copied_hash != blob.hash {
            return Err(verification_mismatch(format!(
                "copied blob hash mismatch for blob #{}",
                blob.id
            )));
        }
        verify_target_object(context, target_driver, target_path, &copied_hash, blob.size).await
    }
    .await;

    if let Err(error) = verify_result {
        cleanup_owned_migration_object(target_driver, target_path).await;
        return Err(error);
    }

    Ok(())
}

async fn copy_blob_multipart(
    migration: &BlobMigrationContext<'_>,
    multipart: &dyn MultipartStorageDriver,
    blob: &file_blob::Model,
    target_path: &str,
) -> Result<()> {
    let BlobMigrationContext {
        execution: context,
        target_multipart_part_size,
        source_driver,
        target_driver,
        ..
    } = *migration;
    context.ensure_active()?;
    let source_path = blob.storage_path_for_connector().ok_or_else(|| {
        AsterError::validation_error("virtual-empty blobs must migrate as metadata-only records")
    })?;
    let source_driver = source_driver.ok_or_else(|| {
        AsterError::storage_driver_error(
            "source storage driver is unavailable for multipart blob migration",
        )
    })?;
    let part_plan = migration_multipart_part_plan(
        blob.size,
        target_multipart_part_size,
        multipart.capabilities(),
    )?;
    if !part_plan.can_start {
        return Err(AsterError::validation_error(
            "target multipart capability cannot represent this migration",
        ));
    }
    let part_size = part_plan.part_size;
    let upload_id = multipart.create_multipart_upload(target_path).await?;
    let mut completed_parts = Vec::new();
    let mut hasher = Sha256Hasher::new();
    let mut remaining = blob.size;
    let mut offset = 0_i64;
    let mut part_number = 1_i32;
    let mut completed = false;

    let result = async {
        while remaining > 0 {
            context.ensure_active()?;
            let current_part_size = remaining.min(part_size);
            let etag = upload_multipart_part_with_retry(
                MultipartPartRetry {
                    multipart,
                    source_driver,
                    source_path,
                    target_path,
                    upload_id: &upload_id,
                    part_number,
                    offset,
                    part_size: current_part_size,
                    context,
                },
                &mut hasher,
            )
            .await?;
            completed_parts.push((part_number, etag));
            remaining = remaining.saturating_sub(current_part_size);
            offset = offset.checked_add(current_part_size).ok_or_else(|| {
                AsterError::internal_error("storage migration source range offset overflow")
            })?;
            part_number = part_number.checked_add(1).ok_or_else(|| {
                AsterError::internal_error("storage migration multipart part number overflow")
            })?;
        }

        ensure_source_range_finished(source_driver, source_path, offset).await?;
        context.ensure_active()?;
        complete_migration_multipart_upload(
            context,
            target_driver,
            multipart,
            target_path,
            &upload_id,
            completed_parts,
            blob.size,
        )
        .await?;
        completed = true;

        let copied_hash = hasher.finalize_hex();
        if is_content_sha256_blob_key(&blob.hash) && copied_hash != blob.hash {
            return Err(verification_mismatch(format!(
                "copied blob hash mismatch for blob #{}",
                blob.id
            )));
        }
        verify_target_object(context, target_driver, target_path, &copied_hash, blob.size).await
    }
    .await;

    if let Err(error) = result {
        if !completed {
            abort_migration_multipart_upload(multipart, target_path, &upload_id).await;
        }
        cleanup_owned_migration_object(target_driver, target_path).await;
        return Err(error);
    }

    Ok(())
}

fn should_use_multipart_migration(
    blob_size: i64,
    configured_part_size: i64,
    capabilities: MultipartStorageCapabilities,
) -> Result<bool> {
    let plan = migration_multipart_part_plan(blob_size, configured_part_size, capabilities)?;
    Ok(blob_size > plan.part_size)
}

async fn ensure_source_range_finished(
    source_driver: &dyn StorageDriver,
    source_path: &str,
    offset: i64,
) -> Result<()> {
    let mut stream = source_driver
        .get_range(
            source_path,
            u64::try_from(offset).map_err(|_| {
                AsterError::internal_error("storage migration source range offset overflow")
            })?,
            None,
        )
        .await?;
    let mut extra = [0_u8; 1];
    let read = stream.read(&mut extra).await.map_aster_err_ctx(
        "read source object after expected multipart size",
        AsterError::storage_driver_error,
    )?;
    if read > 0 {
        return Err(AsterError::storage_driver_error(
            "source object exceeds expected blob size",
        ));
    }
    Ok(())
}

async fn upload_multipart_part_with_retry(
    part: MultipartPartRetry<'_>,
    hasher: &mut Sha256Hasher,
) -> Result<String> {
    for attempt in 1..=MIGRATION_MULTIPART_PART_UPLOAD_MAX_ATTEMPTS {
        part.context.ensure_active()?;
        let source_reader = part
            .source_driver
            .get_range(
                part.source_path,
                u64::try_from(part.offset).map_err(|_| {
                    AsterError::internal_error("storage migration source range offset overflow")
                })?,
                Some(u64::try_from(part.part_size).map_err(|_| {
                    AsterError::internal_error("storage migration source range size overflow")
                })?),
            )
            .await?;
        let hashing_reader =
            HashingReader::with_digest(source_reader, (*part.context).clone(), hasher.clone());
        let digest = hashing_reader.digest_handle();
        match part
            .multipart
            .upload_multipart_part_reader(
                part.target_path,
                part.upload_id,
                part.part_number,
                Box::new(hashing_reader),
                part.part_size,
            )
            .await
        {
            Ok(etag) => {
                *hasher = digest.finish_hasher()?;
                return Ok(etag);
            }
            Err(error)
                if matches!(
                    error.kind(),
                    StorageErrorKind::Transient | StorageErrorKind::RateLimited
                ) && attempt < MIGRATION_MULTIPART_PART_UPLOAD_MAX_ATTEMPTS =>
            {
                tracing::warn!(
                    target_path = part.target_path,
                    part_number = part.part_number,
                    attempt,
                    error = %error,
                    "storage migration multipart part upload failed; retrying"
                );
                tokio::time::sleep(std::time::Duration::from_millis(
                    200_u64.saturating_mul(u64::try_from(attempt).unwrap_or(u64::MAX)),
                ))
                .await;
            }
            Err(error) => return Err(error.into()),
        }
    }
    Err(AsterError::internal_error(
        "storage migration multipart retry loop exhausted unexpectedly",
    ))
}

async fn complete_migration_multipart_upload(
    context: &TaskContext,
    target_driver: &dyn StorageDriver,
    multipart: &dyn MultipartStorageDriver,
    target_path: &str,
    upload_id: &str,
    completed_parts: Vec<(i32, String)>,
    expected_size: i64,
) -> Result<()> {
    if let Err(error) = multipart
        .complete_multipart_upload(target_path, upload_id, completed_parts)
        .await
    {
        if matches!(
            error.kind(),
            StorageErrorKind::Transient | StorageErrorKind::RateLimited
        ) && let Ok(metadata) = target_driver.metadata(target_path).await
            && u64_to_i64(metadata.size, "completed multipart object size")? == expected_size
        {
            context.ensure_active()?;
            return Ok(());
        }
        return Err(error.into());
    }
    Ok(())
}

async fn abort_migration_multipart_upload(
    multipart: &dyn MultipartStorageDriver,
    target_path: &str,
    upload_id: &str,
) {
    if let Err(error) = multipart
        .abort_multipart_upload(target_path, upload_id)
        .await
    {
        tracing::warn!(
            target_path,
            upload_id,
            "failed to abort storage migration multipart upload: {error}"
        );
    }
}

fn is_content_sha256_blob_key(hash: &str) -> bool {
    hash.len() == 64 && hash.bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// A migrated object that does not match its source is a permanent failure,
/// not a provider outage. The kind is explicit: these messages carry object
/// keys, blob ids and sizes, and inferring the kind from the text would read a
/// random key such as `files/…-4297-…` as HTTP 429 and auto-retry the task.
fn verification_mismatch(message: String) -> AsterError {
    crate::errors::storage_driver_error(StorageErrorKind::Precondition, message)
}

async fn verify_existing_target(
    context: &TaskContext,
    target_driver: &dyn StorageDriver,
    target_blob: &file_blob::Model,
    source_hash: &str,
    source_size: i64,
) -> Result<()> {
    if target_blob.hash != source_hash || target_blob.size != source_size {
        return Err(AsterError::validation_error(
            "target blob record does not match source blob",
        ));
    }
    verify_target_object(
        context,
        target_driver,
        target_blob.storage_path_for_connector().ok_or_else(|| {
            AsterError::validation_error("virtual-empty blobs have no target object to verify")
        })?,
        source_hash,
        source_size,
    )
    .await
}

async fn verify_target_object<C: TaskExecution + ?Sized>(
    context: &C,
    target_driver: &dyn StorageDriver,
    target_path: &str,
    expected_hash: &str,
    expected_size: i64,
) -> Result<()> {
    context.ensure_active()?;
    let metadata = target_driver.metadata(target_path).await?;
    context.ensure_active()?;
    let actual_size = u64_to_i64(metadata.size, "target blob metadata size")?;
    if actual_size != expected_size {
        return Err(verification_mismatch(format!(
            "target object size mismatch for {target_path}: expected {expected_size}, got {actual_size}"
        )));
    }
    let mut stream = target_driver.get_stream(target_path).await?;
    let mut hasher = Sha256Hasher::new();
    let mut buf = vec![0_u8; 64 * 1024];
    loop {
        context.ensure_active()?;
        let read = stream.read(&mut buf).await.map_aster_err_ctx(
            "read target object for hash verification",
            AsterError::storage_driver_error,
        )?;
        if read == 0 {
            break;
        }
        #[expect(
            clippy::indexing_slicing,
            reason = "AsyncRead::read returns at most buf.len() bytes"
        )]
        hasher.update(&buf[..read]);
    }
    let actual_hash = hasher.finalize_hex();
    if actual_hash != expected_hash {
        return Err(verification_mismatch(format!(
            "target object hash mismatch for {target_path}"
        )));
    }
    Ok(())
}

fn validate_migration_plan(
    payload: &StoragePolicyMigrationTaskPayload,
    source_policy: &storage_policy::Model,
    target_policy: &storage_policy::Model,
) -> Result<()> {
    if source_policy.updated_at != payload.source_policy_updated_at
        || target_policy.updated_at != payload.target_policy_updated_at
    {
        return Err(AsterError::validation_error(
            "storage policy changed after migration task was created; create a new migration task",
        ));
    }
    let current_hash = migration_plan_hash(
        payload.source_policy_id,
        payload.target_policy_id,
        payload.mode,
        payload
            .source_recovery_probe
            .as_ref()
            .map(|probe| probe.plan_hash.as_str()),
        source_policy,
        target_policy,
    )?;
    if current_hash != payload.plan_hash {
        return Err(AsterError::validation_error(
            "storage migration plan no longer matches current policies",
        ));
    }
    Ok(())
}

fn migration_plan_hash(
    source_policy_id: i64,
    target_policy_id: i64,
    mode: StoragePolicyMigrationMode,
    source_recovery_plan_hash: Option<&str>,
    source_policy: &storage_policy::Model,
    target_policy: &storage_policy::Model,
) -> Result<String> {
    let plan = StorageMigrationPlanIdentity {
        source_policy_id,
        target_policy_id,
        mode,
        source_recovery_plan_hash,
        source: policy_identity(source_policy),
        target: policy_identity(target_policy),
    };
    let encoded = serde_json::to_vec(&plan).map_err(|error| {
        AsterError::internal_error(format!(
            "serialize storage migration plan identity: {error}"
        ))
    })?;
    Ok(sha256_hex(&encoded))
}

#[derive(Serialize)]
struct StorageMigrationPlanIdentity<'a> {
    source_policy_id: i64,
    target_policy_id: i64,
    mode: StoragePolicyMigrationMode,
    source_recovery_plan_hash: Option<&'a str>,
    source: StorageMigrationPolicyIdentity<'a>,
    target: StorageMigrationPolicyIdentity<'a>,
}

#[derive(Serialize)]
struct StorageMigrationPolicyIdentity<'a> {
    id: i64,
    connector_id: &'a str,
    storage_config: &'a str,
    chunk_size: i64,
    updated_at: chrono::DateTime<chrono::Utc>,
}

fn policy_identity(policy: &storage_policy::Model) -> StorageMigrationPolicyIdentity<'_> {
    StorageMigrationPolicyIdentity {
        id: policy.id,
        connector_id: &policy.connector_id,
        storage_config: policy.storage_config.as_ref(),
        chunk_size: policy.chunk_size,
        updated_at: policy.updated_at,
    }
}

struct HashingReader<C> {
    inner: Box<dyn AsyncRead + Unpin + Send + Sync>,
    digest: HashDigestHandle,
    context: C,
}

#[derive(Clone)]
struct HashDigestHandle(std::sync::Arc<std::sync::Mutex<Option<Sha256Hasher>>>);

impl<C: TaskExecution> HashingReader<C> {
    fn new(inner: Box<dyn AsyncRead + Unpin + Send>, context: C) -> Self {
        Self::with_digest(inner, context, Sha256Hasher::new())
    }

    fn with_digest(
        inner: Box<dyn AsyncRead + Unpin + Send>,
        context: C,
        digest: Sha256Hasher,
    ) -> Self {
        Self {
            inner: Self::wrap_inner(inner),
            digest: HashDigestHandle(std::sync::Arc::new(std::sync::Mutex::new(Some(digest)))),
            context,
        }
    }

    fn digest_handle(&self) -> HashDigestHandle {
        self.digest.clone()
    }
}

impl<C> HashingReader<C> {
    fn wrap_inner(
        inner: Box<dyn AsyncRead + Unpin + Send>,
    ) -> Box<dyn AsyncRead + Unpin + Send + Sync> {
        Box::new(aster_drive_storage::SyncReader::new(inner))
    }
}

impl<C: TaskExecution + Unpin> AsyncRead for HashingReader<C> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        let this = self.get_mut();
        if let Err(error) = this.context.ensure_active() {
            return Poll::Ready(Err(std::io::Error::new(
                std::io::ErrorKind::Interrupted,
                error.to_string(),
            )));
        }

        let before = buf.filled().len();
        let poll = Pin::new(&mut this.inner).poll_read(cx, buf);
        if let Poll::Ready(Ok(())) = &poll {
            let filled = buf.filled();
            let after = filled.len();
            if after > before
                && let Ok(mut guard) = this.digest.0.lock()
                && let Some(hasher) = guard.as_mut()
            {
                #[expect(
                    clippy::indexing_slicing,
                    reason = "before is an earlier filled length and after the current one"
                )]
                hasher.update(&filled[before..after]);
            }
        }
        poll
    }
}

impl HashDigestHandle {
    fn finish_hasher(&self) -> Result<Sha256Hasher> {
        let mut guard = self
            .0
            .lock()
            .map_err(|_| AsterError::internal_error("hashing reader digest lock poisoned"))?;
        guard
            .take()
            .ok_or_else(|| AsterError::internal_error("hashing reader digest already finalized"))
    }

    fn finish_hex(&self) -> Result<String> {
        let hasher = self.finish_hasher()?;
        Ok(hasher.finalize_hex())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::task::execution::TestTaskExecution;
    use crate::services::task::is_task_worker_shutdown_requested;
    use aster_drive_storage::{StorageCapacityInfo, StorageCapacityStatus};
    use aster_forge_tasks::TaskStop;

    #[expect(
        clippy::disallowed_methods,
        reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
    )]
    fn capacity(
        status: StorageCapacityStatus,
        available_bytes: Option<i64>,
    ) -> StorageCapacityInfo {
        StorageCapacityInfo {
            status,
            total_bytes: available_bytes,
            available_bytes,
            used_bytes: None,
            source: "test".to_string(),
            observed_at: chrono::Utc::now(),
        }
    }

    #[test]
    fn migration_capacity_check_covers_supported_boundaries() {
        assert_eq!(
            migration_capacity_check(&capacity(StorageCapacityStatus::Supported, Some(100)), 100),
            StoragePolicyMigrationCapacityCheck::Sufficient
        );
        assert_eq!(
            migration_capacity_check(&capacity(StorageCapacityStatus::Supported, Some(101)), 100),
            StoragePolicyMigrationCapacityCheck::Sufficient
        );
        assert_eq!(
            migration_capacity_check(&capacity(StorageCapacityStatus::Supported, Some(99)), 100),
            StoragePolicyMigrationCapacityCheck::Insufficient
        );
        assert_eq!(
            migration_capacity_check(&capacity(StorageCapacityStatus::Supported, None), 100),
            StoragePolicyMigrationCapacityCheck::Unavailable
        );
    }

    #[test]
    fn migration_capacity_check_preserves_unsupported_and_unavailable() {
        assert_eq!(
            migration_capacity_check(&capacity(StorageCapacityStatus::Unsupported, None), 100),
            StoragePolicyMigrationCapacityCheck::Unsupported
        );
        assert_eq!(
            migration_capacity_check(&capacity(StorageCapacityStatus::Unavailable, None), 100),
            StoragePolicyMigrationCapacityCheck::Unavailable
        );
    }

    #[test]
    fn storage_policy_migration_can_start_only_blocks_confirmed_insufficient_capacity() {
        assert!(storage_policy_migration_can_start(
            &StoragePolicyMigrationCapacityCheck::Sufficient
        ));
        assert!(storage_policy_migration_can_start(
            &StoragePolicyMigrationCapacityCheck::Unsupported
        ));
        assert!(storage_policy_migration_can_start(
            &StoragePolicyMigrationCapacityCheck::Unavailable
        ));
        assert!(!storage_policy_migration_can_start(
            &StoragePolicyMigrationCapacityCheck::Insufficient
        ));
    }

    fn native_multipart_capabilities() -> MultipartStorageCapabilities {
        MultipartStorageCapabilities {
            min_part_size: 5 * 1024 * 1024,
            max_part_size: Some(5 * 1024 * 1024 * 1024),
            max_parts: 10_000,
            max_object_size: None,
            upload_mode: MultipartUploadMode::NativeStreaming,
        }
    }

    #[test]
    fn multipart_part_plan_keeps_heap_budget_separate_from_provider_part_size() {
        let plan = migration_multipart_part_plan(
            10_i64 * 1024 * 1024 * 1024 * 1024,
            64 * 1024 * 1024,
            native_multipart_capabilities(),
        )
        .expect("large blob plan should succeed");
        assert!(plan.part_size > MIGRATION_MULTIPART_HEAP_BUDGET);
        assert_eq!(plan.part_count, 10_000);
        assert!(plan.can_start);
    }

    #[test]
    fn multipart_part_plan_rejects_buffered_reader_above_heap_budget() {
        let mut capabilities = native_multipart_capabilities();
        capabilities.upload_mode = MultipartUploadMode::Buffered {
            max_size: MIGRATION_MULTIPART_HEAP_BUDGET as u64,
        };
        let plan = migration_multipart_part_plan(
            10_i64 * 1024 * 1024 * 1024 * 1024,
            64 * 1024 * 1024,
            capabilities,
        )
        .expect("buffered plan should be computed");
        assert!(!plan.can_start);
    }

    #[test]
    fn multipart_part_plan_preserves_provider_minimum_above_preferred_size() {
        let mut capabilities = native_multipart_capabilities();
        capabilities.min_part_size = 128 * 1024 * 1024;
        let plan = migration_multipart_part_plan(128 * 1024 * 1024, 5 * 1024 * 1024, capabilities)
            .expect("large provider minimum should be preserved");
        assert_eq!(plan.part_size, 128 * 1024 * 1024);
        assert!(plan.can_start);
    }

    #[test]
    fn multipart_part_plan_caps_buffered_driver_at_migration_heap_budget() {
        let mut capabilities = native_multipart_capabilities();
        capabilities.upload_mode = MultipartUploadMode::Buffered {
            max_size: (MIGRATION_MULTIPART_HEAP_BUDGET * 2) as u64,
        };
        let plan = migration_multipart_part_plan(
            MIGRATION_MULTIPART_HEAP_BUDGET * 10_000 + 1,
            MIGRATION_MULTIPART_HEAP_BUDGET + 1,
            capabilities,
        )
        .expect("buffered plan should be computed");
        assert!(!plan.can_start);
    }

    #[test]
    fn multipart_dry_run_classifies_buffered_driver_limit_separately_from_heap_budget() {
        let mut capabilities = native_multipart_capabilities();
        capabilities.upload_mode = MultipartUploadMode::Buffered {
            max_size: (MIGRATION_MULTIPART_HEAP_BUDGET / 2) as u64,
        };
        let plan = multipart_plan_for_dry_run(
            MIGRATION_MULTIPART_HEAP_BUDGET / 2 + 2,
            MIGRATION_MULTIPART_HEAP_BUDGET / 2 + 1,
            capabilities,
        )
        .expect("dry-run plan should be computed")
        .expect("non-empty blob should produce a plan");
        assert_eq!(
            plan.reason,
            Some(StoragePolicyMigrationMultipartBlockReason::ProviderLimits)
        );
    }

    #[test]
    fn multipart_part_plan_handles_provider_part_limit_and_overflow() {
        let mut capabilities = native_multipart_capabilities();
        capabilities.max_parts = 50_000;
        let plan = migration_multipart_part_plan(1_i64 << 40, 5 * 1024 * 1024, capabilities)
            .expect("provider limit plan should succeed");
        assert_eq!(plan.part_count, 50_000);

        let error = migration_multipart_part_plan(i64::MAX, i64::MAX, capabilities)
            .expect_err("part size arithmetic should reject overflow");
        assert!(error.to_string().contains("overflow"));
    }

    /// The flaky `..._multipart_verification_failure_...` integration test:
    /// object keys are random UUIDs, and a key containing `429`, `500`, `504`
    /// or `404` made the message-inferred storage error kind retryable, so the
    /// migration task was retried instead of failed. The kind of a
    /// verification mismatch must not depend on digits in the key.
    #[tokio::test]
    async fn verification_mismatch_never_auto_retries_whatever_the_object_key() {
        let root =
            std::env::temp_dir().join(format!("aster-migration-verify-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let driver =
            crate::storage::drivers::local::LocalDriver::new(root.to_str().unwrap()).unwrap();
        let context = TestTaskExecution::new(42);
        let expected = b"expected content";
        let expected_hash = sha256_hex(expected);
        for key in [
            "files/0000-4297-0000",
            "files/0000-0500-0000",
            "files/0000-0504-0000",
            "files/0000-0404-0000",
        ] {
            // Same size, different bytes: the hash check fails.
            driver.put(key, b"corrupt content!").await.unwrap();
            let error = verify_target_object(
                &context,
                &driver,
                key,
                &expected_hash,
                i64::try_from(expected.len()).unwrap(),
            )
            .await
            .expect_err("a corrupt target must fail verification");
            assert_eq!(
                <super::super::retry::DefaultRetryPolicy as super::super::retry::TaskRetryPolicy>::retry_class(
                    &error,
                ),
                aster_forge_tasks::TaskRetryClass::Manual,
                "{key}: {error}"
            );
            // Different size: the size check fails first.
            driver.put(key, b"short").await.unwrap();
            let error = verify_target_object(&context, &driver, key, &expected_hash, 500)
                .await
                .expect_err("a truncated target must fail verification");
            assert_eq!(
                <super::super::retry::DefaultRetryPolicy as super::super::retry::TaskRetryPolicy>::retry_class(
                    &error,
                ),
                aster_forge_tasks::TaskRetryClass::Manual,
                "{key}: {error}"
            );
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn hashing_reader_stops_when_shutdown_is_requested() {
        let context = TestTaskExecution::stopping(42, TaskStop::Shutdown);

        let mut reader =
            HashingReader::new(Box::new(tokio::io::repeat(1).take(1)), context.clone());
        let mut buffer = [0_u8; 1];

        let error = reader
            .read(&mut buffer)
            .await
            .expect_err("cancelled context should stop migration stream reads");
        assert_eq!(error.kind(), std::io::ErrorKind::Interrupted);

        let shutdown_error = context
            .ensure_active()
            .map_err(AsterError::from)
            .expect_err("cancelled context should remain visible as a task shutdown");
        assert!(is_task_worker_shutdown_requested(&shutdown_error));
    }
}
