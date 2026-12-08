//! Admin-triggered file blob maintenance tasks.

use aster_forge_db::clock::WaitBound;
use aster_forge_tasks::TaskExecutionContext;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use sea_orm::{ColumnTrait, EntityTrait, PaginatorTrait, QueryFilter, QueryOrder, QuerySelect};

use crate::db::repository::file_repo;
use crate::errors::{AsterError, Result};
use crate::runtime::{PrimaryAppState, SharedRuntimeState};
use crate::services::files::file::deletion::blob_cleanup::BlobCleanupOutcome;
use crate::services::ops::integrity;
use crate::services::workspace::storage::WorkspaceStorageScope;
use aster_drive_model::entities::{background_task, file_blob};
use aster_drive_storage::StorageDriver;
use aster_forge_tasks::{
    TaskStepInfo, set_task_step_active, set_task_step_skipped, set_task_step_succeeded,
};
use aster_forge_utils::numbers::usize_to_i64;

const BLOB_MAINTENANCE_BATCH_SIZE: u64 = 1_000;
const BLOB_MAINTENANCE_PROGRESS_INTERVAL: i64 = 1_000;

use super::spec::{self, BlobMaintenanceTask, decode_payload_as};
use super::steps::{
    TASK_STEP_CHECK_BLOBS, TASK_STEP_CLEANUP_OBJECTS, TASK_STEP_FINISH, TASK_STEP_RECONCILE_REFS,
    TASK_STEP_SCAN_BLOBS, TASK_STEP_WAITING, parse_task_steps_json,
};
use super::types::{
    BlobMaintenanceAction, BlobMaintenanceTaskPayload, BlobMaintenanceTaskResult, TaskInfo,
};
use super::{create_typed_task_record, mark_task_progress, mark_task_succeeded, task_scope};

pub(crate) async fn create_blob_maintenance_task_for_admin(
    state: &PrimaryAppState,
    creator_user_id: i64,
    action: BlobMaintenanceAction,
    blob_ids: Option<Vec<i64>>,
) -> Result<TaskInfo> {
    let blob_ids = match blob_ids {
        Some(blob_ids) => {
            let blob_ids = normalize_blob_ids(blob_ids)?;
            ensure_blob_targets_exist(state, &blob_ids).await?;
            Some(blob_ids)
        }
        None => None,
    };
    let payload = BlobMaintenanceTaskPayload { action, blob_ids };
    let task = create_typed_task_record::<BlobMaintenanceTask>(
        state,
        WorkspaceStorageScope::Personal {
            user_id: creator_user_id,
        },
        &blob_maintenance_display_name(action, payload.blob_ids.as_ref().map(Vec::len)),
        &payload,
    )
    .await?;
    super::get_task_in_scope(
        state,
        WorkspaceStorageScope::Personal {
            user_id: creator_user_id,
        },
        task.id,
    )
    .await
}

pub(super) async fn process_blob_maintenance_task(
    state: &PrimaryAppState,
    task: &background_task::Model,
    context: TaskExecutionContext,
) -> Result<()> {
    let clock = &state.forge_stores.clock;
    let lease_guard = context.lease_guard().clone();
    let _scope = task_scope(task)?;
    let payload = decode_payload_as::<BlobMaintenanceTask>(task)?;
    let mut steps = parse_task_steps_json(task.steps_json.as_ref().map(|raw| raw.as_ref()))?;

    set_task_step_succeeded(
        &mut steps,
        TASK_STEP_WAITING,
        Some("Worker claimed task"),
        None,
        clock.now_unlocked(WaitBound::NoLock)?,
    )?;
    set_task_step_active(
        &mut steps,
        TASK_STEP_SCAN_BLOBS,
        Some("Loading blob records"),
        None,
        clock.now_unlocked(WaitBound::NoLock)?,
    )?;
    mark_task_progress(
        state,
        &lease_guard,
        0,
        0,
        Some("Loading blob records"),
        &steps,
    )
    .await?;

    let target_scope = BlobTargetScope::load(state, payload.blob_ids.as_deref()).await?;
    let total = target_scope.total;
    set_task_step_succeeded(
        &mut steps,
        TASK_STEP_SCAN_BLOBS,
        Some("Blob targets counted"),
        Some((total, total)),
        clock.now_unlocked(WaitBound::NoLock)?,
    )?;

    let mut result = BlobMaintenanceTaskResult {
        action: payload.action,
        scanned_blobs: total,
        checked_objects: 0,
        missing_objects: 0,
        size_mismatches: 0,
        ref_counts_fixed: 0,
        orphan_blobs_deleted: 0,
        skipped_blobs: 0,
        failed_blobs: 0,
    };
    let mut driver_cache = MaintenanceDriverCache::default();

    match payload.action {
        BlobMaintenanceAction::IntegrityCheck => {
            run_integrity_check(
                state,
                &context,
                &mut steps,
                &target_scope,
                total,
                &mut result,
                &mut driver_cache,
            )
            .await?;
            skip_reconcile_and_cleanup_steps(&mut steps, clock)?;
        }
        BlobMaintenanceAction::RefCountReconcile => {
            set_task_step_skipped(
                &mut steps,
                TASK_STEP_CHECK_BLOBS,
                Some("Storage object check not requested"),
                clock.now_unlocked(WaitBound::NoLock)?,
            )?;
            run_ref_count_reconcile(
                state,
                &context,
                &mut steps,
                &target_scope,
                total,
                &mut FailureTally::new(&mut result),
                &mut driver_cache,
            )
            .await?;
            set_task_step_skipped(
                &mut steps,
                TASK_STEP_CLEANUP_OBJECTS,
                Some("Orphan cleanup not requested"),
                clock.now_unlocked(WaitBound::NoLock)?,
            )?;
        }
        BlobMaintenanceAction::OrphanCleanup => {
            set_task_step_skipped(
                &mut steps,
                TASK_STEP_CHECK_BLOBS,
                Some("Storage object check not requested"),
                clock.now_unlocked(WaitBound::NoLock)?,
            )?;
            let mut tally = FailureTally::new(&mut result);
            run_ref_count_reconcile(
                state,
                &context,
                &mut steps,
                &target_scope,
                total,
                &mut tally,
                &mut driver_cache,
            )
            .await?;
            run_orphan_cleanup(
                state,
                &context,
                &mut steps,
                &target_scope,
                total,
                &mut tally,
                &mut driver_cache,
            )
            .await?;
        }
    }

    set_task_step_succeeded(
        &mut steps,
        TASK_STEP_FINISH,
        Some("Blob maintenance finished"),
        Some((total, total)),
        clock.now_unlocked(WaitBound::NoLock)?,
    )?;
    let result_json = spec::serialize_result::<BlobMaintenanceTask>(&result)?;
    mark_task_succeeded(
        state,
        &lease_guard,
        Some(&result_json),
        total,
        total,
        Some("Blob maintenance finished"),
        &steps,
    )
    .await
}

async fn run_integrity_check(
    state: &PrimaryAppState,
    context: &TaskExecutionContext,
    steps: &mut [TaskStepInfo],
    target_scope: &BlobTargetScope<'_>,
    total: i64,
    result: &mut BlobMaintenanceTaskResult,
    driver_cache: &mut MaintenanceDriverCache,
) -> Result<()> {
    let clock = &state.forge_stores.clock;
    let lease_guard = context.lease_guard();
    context.ensure_active()?;
    set_task_step_active(
        steps,
        TASK_STEP_CHECK_BLOBS,
        Some("Checking storage objects"),
        Some((0, total)),
        clock.now_unlocked(WaitBound::NoLock)?,
    )?;
    mark_task_progress(state, lease_guard, 0, total, Some("Checking blobs"), steps).await?;

    let mut cursor = target_scope.cursor();
    let mut progress = 0;

    loop {
        let blobs = load_target_blob_batch(state, target_scope.blob_ids, &mut cursor).await?;
        if blobs.is_empty() {
            break;
        }

        for blob in blobs {
            context.ensure_active()?;
            progress += 1;
            match check_blob_object(state, driver_cache, &blob).await {
                Ok(BlobObjectCheck::Present) => {
                    result.checked_objects += 1;
                }
                Ok(BlobObjectCheck::Missing) => {
                    result.checked_objects += 1;
                    result.missing_objects += 1;
                }
                Ok(BlobObjectCheck::SizeMismatch) => {
                    result.checked_objects += 1;
                    result.size_mismatches += 1;
                }
                Err(error) => {
                    tracing::warn!(
                        blob_id = blob.id,
                        policy_id = blob.policy_id,
                        path = ?blob.storage_path,
                        "blob integrity check failed: {error}"
                    );
                    result.skipped_blobs += 1;
                }
            }
            if should_mark_blob_maintenance_progress(progress, total) {
                mark_task_progress(
                    state,
                    lease_guard,
                    progress,
                    total,
                    Some("Checking blobs"),
                    steps,
                )
                .await?;
            }
        }
    }

    set_task_step_succeeded(
        steps,
        TASK_STEP_CHECK_BLOBS,
        Some("Storage object check finished"),
        Some((total, total)),
        clock.now_unlocked(WaitBound::NoLock)?,
    )?;
    Ok(())
}

async fn run_ref_count_reconcile(
    state: &PrimaryAppState,
    context: &TaskExecutionContext,
    steps: &mut [TaskStepInfo],
    target_scope: &BlobTargetScope<'_>,
    total: i64,
    tally: &mut FailureTally<'_>,
    _driver_cache: &mut MaintenanceDriverCache,
) -> Result<()> {
    let clock = &state.forge_stores.clock;
    let lease_guard = context.lease_guard();
    context.ensure_active()?;
    set_task_step_active(
        steps,
        TASK_STEP_RECONCILE_REFS,
        Some("Reconciling reference counts"),
        Some((0, total)),
        clock.now_unlocked(WaitBound::NoLock)?,
    )?;
    mark_task_progress(
        state,
        lease_guard,
        0,
        total,
        Some("Reconciling references"),
        steps,
    )
    .await?;

    let mut cursor = target_scope.cursor();
    let mut progress = 0;

    loop {
        let blobs = load_target_blob_batch(state, target_scope.blob_ids, &mut cursor).await?;
        if blobs.is_empty() {
            break;
        }
        let batch_blob_ids: Vec<i64> = blobs.iter().map(|blob| blob.id).collect();
        let actual_ref_counts = match integrity::actual_blob_ref_counts_for_blobs(
            state.writer_db(),
            &batch_blob_ids,
        )
        .await
        {
            Ok(counts) => counts,
            Err(error) => {
                tracing::warn!(
                    first_blob_id = batch_blob_ids.first(),
                    blob_count = batch_blob_ids.len(),
                    "failed to count blob references for a maintenance page; skipping it: {error}"
                );
                let page = usize_to_i64(batch_blob_ids.len(), "failed maintenance page size")?;
                tally.record_failed(batch_blob_ids.iter().copied())?;
                progress += page;
                context.ensure_active()?;
                if should_mark_blob_maintenance_progress(progress, total) {
                    mark_task_progress(
                        state,
                        lease_guard,
                        progress,
                        total,
                        Some("Reconciling references"),
                        steps,
                    )
                    .await?;
                }
                continue;
            }
        };

        for blob in blobs {
            context.ensure_active()?;
            progress += 1;
            let actual_refs = actual_ref_counts.get(&blob.id).copied().unwrap_or(0);
            if i64::from(blob.ref_count) == actual_refs
                || blob.ref_count == file_repo::BLOB_CLEANUP_CLAIMED_REF_COUNT
            {
                if should_mark_blob_maintenance_progress(progress, total) {
                    mark_task_progress(
                        state,
                        lease_guard,
                        progress,
                        total,
                        Some("Reconciling references"),
                        steps,
                    )
                    .await?;
                }
                continue;
            }

            let reconciled = integrity::reconcile_blob_reference_count(
                state.writer_db(),
                blob.id,
                integrity::BlobReconcileIntent::Repair,
                state.forge_stores.clock.now_unlocked(
                    aster_forge_db::clock::WaitBound::RowLocksOf("a background task transaction"),
                )?,
            )
            .await
            .inspect_err(|error| {
                tracing::warn!(
                    blob_id = blob.id,
                    "failed to reconcile blob reference count; continuing the pass: {error}"
                );
            });
            let Ok(Some(reconciled)) = reconciled else {
                if reconciled.is_err() {
                    tally.record_failed([blob.id])?;
                } else {
                    tally.result.skipped_blobs += 1;
                }
                if should_mark_blob_maintenance_progress(progress, total) {
                    mark_task_progress(
                        state,
                        lease_guard,
                        progress,
                        total,
                        Some("Reconciling references"),
                        steps,
                    )
                    .await?;
                }
                continue;
            };
            if reconciled.ref_count_fixed {
                tally.result.ref_counts_fixed += 1;
            }
            if should_mark_blob_maintenance_progress(progress, total) {
                mark_task_progress(
                    state,
                    lease_guard,
                    progress,
                    total,
                    Some("Reconciling references"),
                    steps,
                )
                .await?;
            }
        }
    }

    set_task_step_succeeded(
        steps,
        TASK_STEP_RECONCILE_REFS,
        Some("Reference counts reconciled"),
        Some((total, total)),
        clock.now_unlocked(WaitBound::NoLock)?,
    )?;
    Ok(())
}

async fn run_orphan_cleanup(
    state: &PrimaryAppState,
    context: &TaskExecutionContext,
    steps: &mut [TaskStepInfo],
    target_scope: &BlobTargetScope<'_>,
    total: i64,
    tally: &mut FailureTally<'_>,
    driver_cache: &mut MaintenanceDriverCache,
) -> Result<()> {
    let clock = &state.forge_stores.clock;
    let lease_guard = context.lease_guard();
    context.ensure_active()?;
    set_task_step_active(
        steps,
        TASK_STEP_CLEANUP_OBJECTS,
        Some("Cleaning orphan blobs"),
        Some((0, total)),
        clock.now_unlocked(WaitBound::NoLock)?,
    )?;
    mark_task_progress(
        state,
        lease_guard,
        0,
        total,
        Some("Cleaning orphans"),
        steps,
    )
    .await?;

    let mut cursor = target_scope.cursor();
    let mut progress = 0;

    loop {
        let blobs = load_target_blob_batch(state, target_scope.blob_ids, &mut cursor).await?;
        if blobs.is_empty() {
            break;
        }
        let batch_blob_ids: Vec<i64> = blobs.iter().map(|blob| blob.id).collect();
        let actual_ref_counts = match integrity::actual_blob_ref_counts_for_blobs(
            state.writer_db(),
            &batch_blob_ids,
        )
        .await
        {
            Ok(counts) => counts,
            Err(error) => {
                tracing::warn!(
                    first_blob_id = batch_blob_ids.first(),
                    blob_count = batch_blob_ids.len(),
                    "failed to count blob references for a maintenance page; skipping it: {error}"
                );
                let page = usize_to_i64(batch_blob_ids.len(), "failed maintenance page size")?;
                tally.record_failed(batch_blob_ids.iter().copied())?;
                progress += page;
                context.ensure_active()?;
                if should_mark_blob_maintenance_progress(progress, total) {
                    mark_task_progress(
                        state,
                        lease_guard,
                        progress,
                        total,
                        Some("Cleaning orphans"),
                        steps,
                    )
                    .await?;
                }
                continue;
            }
        };

        for blob in blobs {
            context.ensure_active()?;
            progress += 1;
            let actual_refs = actual_ref_counts.get(&blob.id).copied().unwrap_or(0);
            if actual_refs != 0 {
                tally.result.skipped_blobs += 1;
                if should_mark_blob_maintenance_progress(progress, total) {
                    mark_task_progress(
                        state,
                        lease_guard,
                        progress,
                        total,
                        Some("Cleaning orphans"),
                        steps,
                    )
                    .await?;
                }
                continue;
            }

            match integrity::reconcile_blob_reference_count(
                state.writer_db(),
                blob.id,
                integrity::BlobReconcileIntent::Repair,
                state.forge_stores.clock.now_unlocked(
                    aster_forge_db::clock::WaitBound::RowLocksOf("a background task transaction"),
                )?,
            )
            .await
            {
                Err(error) => {
                    tracing::warn!(
                        blob_id = blob.id,
                        "failed to reconcile blob before orphan cleanup; continuing the pass: {error}"
                    );
                    tally.record_failed([blob.id])?;
                }
                Ok(Some(reconciled))
                    if reconciled.actual_refs == 0 && reconciled.blob.ref_count == 0 =>
                {
                    if reconciled.ref_count_fixed {
                        tally.result.ref_counts_fixed += 1;
                    }
                    match crate::services::files::file::cleanup_unreferenced_blob_with_driver(
                        state,
                        &reconciled.blob,
                        &mut |policy| driver_cache.driver_for_policy(state, policy),
                    )
                    .await
                    {
                        BlobCleanupOutcome::Cleaned => tally.result.orphan_blobs_deleted += 1,
                        BlobCleanupOutcome::Skipped => tally.result.skipped_blobs += 1,
                        BlobCleanupOutcome::Failed => tally.record_failed([blob.id])?,
                    }
                }
                Ok(Some(reconciled)) => {
                    tally.result.skipped_blobs += 1;
                    if reconciled.ref_count_fixed {
                        tally.result.ref_counts_fixed += 1;
                    }
                }
                Ok(None) => {
                    tally.result.skipped_blobs += 1;
                }
            }

            if should_mark_blob_maintenance_progress(progress, total) {
                mark_task_progress(
                    state,
                    lease_guard,
                    progress,
                    total,
                    Some("Cleaning orphans"),
                    steps,
                )
                .await?;
            }
        }
    }

    set_task_step_succeeded(
        steps,
        TASK_STEP_CLEANUP_OBJECTS,
        Some("Orphan cleanup finished"),
        Some((total, total)),
        clock.now_unlocked(WaitBound::NoLock)?,
    )?;
    Ok(())
}

/// Failed blobs of one maintenance task, counted once even when a blob fails
/// in both the reconcile and the orphan cleanup pass.
struct FailureTally<'a> {
    result: &'a mut BlobMaintenanceTaskResult,
    failed_blob_ids: HashSet<i64>,
}

impl<'a> FailureTally<'a> {
    fn new(result: &'a mut BlobMaintenanceTaskResult) -> Self {
        Self {
            result,
            failed_blob_ids: HashSet::new(),
        }
    }

    fn record_failed(&mut self, blob_ids: impl IntoIterator<Item = i64>) -> Result<()> {
        self.failed_blob_ids.extend(blob_ids);
        self.result.failed_blobs = usize_to_i64(self.failed_blob_ids.len(), "failed blob count")?;
        Ok(())
    }
}

enum BlobObjectCheck {
    Present,
    Missing,
    SizeMismatch,
}

#[derive(Default)]
struct MaintenanceDriverCache {
    drivers: HashMap<i64, Arc<dyn StorageDriver>>,
}

impl MaintenanceDriverCache {
    fn driver_for_policy(
        &mut self,
        state: &PrimaryAppState,
        policy: &aster_drive_model::entities::storage_policy::Model,
    ) -> Result<Arc<dyn StorageDriver>> {
        if let Some(driver) = state.driver_registry().get_cached_driver(policy) {
            return Ok(driver);
        }

        if let Some(driver) = self.drivers.get(&policy.id) {
            return Ok(driver.clone());
        }

        // Blob maintenance may scan every object on a cold COS/S3 policy. If
        // normal traffic has already warmed the shared registry, reuse that
        // Arc; otherwise keep the driver only for this task so maintenance does
        // not turn a cold policy into a process-lifetime HTTP client cache.
        let driver = state.driver_registry().build_uncached_driver(policy)?;
        self.drivers.insert(policy.id, driver.clone());
        Ok(driver)
    }
}

async fn check_blob_object(
    state: &PrimaryAppState,
    driver_cache: &mut MaintenanceDriverCache,
    blob: &file_blob::Model,
) -> Result<BlobObjectCheck> {
    if blob.is_virtual_empty() {
        return Ok(BlobObjectCheck::Present);
    }
    let storage_path = blob.storage_path_for_connector().ok_or_else(|| {
        AsterError::internal_error(format!("stored blob #{} is missing storage_path", blob.id))
    })?;
    let policy = state.policy_snapshot().get_policy_or_err(blob.policy_id)?;
    let driver = driver_cache.driver_for_policy(state, &policy)?;
    let metadata = match driver.metadata(storage_path).await {
        Ok(metadata) => metadata,
        Err(error) => {
            return match driver.exists(storage_path).await {
                Ok(false) => Ok(BlobObjectCheck::Missing),
                Ok(true) => Err(error.into()),
                Err(exists_error) => Err(AsterError::storage_driver_error(format!(
                    "metadata failed and existence probe failed for blob #{}: metadata_error={error}; exists_error={exists_error}",
                    blob.id
                ))),
            };
        }
    };
    let expected_size = aster_forge_utils::numbers::i64_to_u64(blob.size, "blob size")?;
    if metadata.size == expected_size {
        Ok(BlobObjectCheck::Present)
    } else {
        Ok(BlobObjectCheck::SizeMismatch)
    }
}

struct BlobTargetScope<'a> {
    blob_ids: Option<&'a [i64]>,
    total: i64,
    max_blob_id: Option<i64>,
}

impl<'a> BlobTargetScope<'a> {
    async fn load(state: &PrimaryAppState, blob_ids: Option<&'a [i64]>) -> Result<Self> {
        if let Some(blob_ids) = blob_ids {
            return Ok(Self {
                blob_ids: Some(blob_ids),
                total: aster_forge_utils::numbers::usize_to_i64(
                    blob_ids.len(),
                    "blob maintenance target count",
                )?,
                max_blob_id: None,
            });
        }

        let (total, max_blob_id) = count_all_blob_targets(state).await?;
        Ok(Self {
            blob_ids: None,
            total,
            max_blob_id,
        })
    }

    fn cursor(&self) -> BlobTargetCursor {
        if self.blob_ids.is_some() {
            BlobTargetCursor::Targeted { next_index: 0 }
        } else {
            BlobTargetCursor::All {
                last_blob_id: None,
                max_blob_id: self.max_blob_id,
            }
        }
    }
}

enum BlobTargetCursor {
    All {
        last_blob_id: Option<i64>,
        max_blob_id: Option<i64>,
    },
    Targeted {
        next_index: usize,
    },
}

async fn count_all_blob_targets(state: &PrimaryAppState) -> Result<(i64, Option<i64>)> {
    let max_blob_id = file_blob::Entity::find()
        .select_only()
        .column(file_blob::Column::Id)
        .order_by_desc(file_blob::Column::Id)
        .into_tuple::<i64>()
        .one(state.writer_db())
        .await
        .map_err(AsterError::from)?;
    let count = match max_blob_id {
        Some(max_blob_id) => file_blob::Entity::find()
            .filter(file_blob::Column::Id.lte(max_blob_id))
            .count(state.writer_db())
            .await
            .map_err(AsterError::from)?,
        None => 0,
    };
    Ok((
        aster_forge_utils::numbers::u64_to_i64(count, "blob maintenance target count")?,
        max_blob_id,
    ))
}

async fn load_target_blob_batch(
    state: &PrimaryAppState,
    blob_ids: Option<&[i64]>,
    cursor: &mut BlobTargetCursor,
) -> Result<Vec<file_blob::Model>> {
    match cursor {
        BlobTargetCursor::All {
            last_blob_id,
            max_blob_id,
        } => {
            let blobs = file_repo::find_blobs_paginated(
                state.writer_db(),
                *last_blob_id,
                *max_blob_id,
                BLOB_MAINTENANCE_BATCH_SIZE,
            )
            .await?;
            *last_blob_id = blobs.last().map(|blob| blob.id);
            Ok(blobs)
        }
        BlobTargetCursor::Targeted { next_index } => {
            let blob_ids = blob_ids.ok_or_else(|| {
                AsterError::internal_error("targeted blob cursor without target blob ids")
            })?;
            if *next_index >= blob_ids.len() {
                return Ok(Vec::new());
            }
            let batch_size = aster_forge_utils::numbers::u64_to_usize(
                BLOB_MAINTENANCE_BATCH_SIZE,
                "blob maintenance batch size",
            )?;
            let end = next_index.saturating_add(batch_size).min(blob_ids.len());
            let blobs = load_target_blobs(state, &blob_ids[*next_index..end]).await?;
            *next_index = end;
            Ok(blobs)
        }
    }
}

async fn load_target_blobs(
    state: &PrimaryAppState,
    blob_ids: &[i64],
) -> Result<Vec<file_blob::Model>> {
    let blob_map = file_repo::find_blobs_by_ids(state.writer_db(), blob_ids).await?;
    let mut blobs = Vec::with_capacity(blob_ids.len());
    for blob_id in blob_ids {
        let blob = blob_map
            .get(blob_id)
            .cloned()
            .ok_or_else(|| AsterError::record_not_found(format!("file_blob #{blob_id}")))?;
        blobs.push(blob);
    }
    Ok(blobs)
}

fn should_mark_blob_maintenance_progress(progress: i64, total: i64) -> bool {
    progress == total || progress % BLOB_MAINTENANCE_PROGRESS_INTERVAL == 0
}

async fn ensure_blob_targets_exist(state: &PrimaryAppState, blob_ids: &[i64]) -> Result<()> {
    let found = file_repo::find_blobs_by_ids(state.writer_db(), blob_ids).await?;
    for blob_id in blob_ids {
        if !found.contains_key(blob_id) {
            return Err(AsterError::record_not_found(format!(
                "file_blob #{blob_id}"
            )));
        }
    }
    Ok(())
}

fn normalize_blob_ids(blob_ids: Vec<i64>) -> Result<Vec<i64>> {
    let mut seen = HashSet::new();
    let mut normalized = Vec::new();
    for blob_id in blob_ids {
        if blob_id <= 0 {
            return Err(AsterError::validation_error(
                "blob_id must be greater than 0",
            ));
        }
        if seen.insert(blob_id) {
            normalized.push(blob_id);
        }
    }
    if normalized.is_empty() {
        return Err(AsterError::validation_error(
            "at least one blob_id is required",
        ));
    }
    Ok(normalized)
}

fn skip_reconcile_and_cleanup_steps(
    steps: &mut [TaskStepInfo],
    clock: &aster_forge_db::clock::Clock,
) -> Result<()> {
    set_task_step_skipped(
        steps,
        TASK_STEP_RECONCILE_REFS,
        Some("Reference reconcile not requested"),
        clock.now_unlocked(WaitBound::NoLock)?,
    )?;
    set_task_step_skipped(
        steps,
        TASK_STEP_CLEANUP_OBJECTS,
        Some("Orphan cleanup not requested"),
        clock.now_unlocked(WaitBound::NoLock)?,
    )?;
    Ok(())
}

fn blob_maintenance_display_name(
    action: BlobMaintenanceAction,
    target_count: Option<usize>,
) -> String {
    let scope = target_count
        .map(|count| format!("{count} blob(s)"))
        .unwrap_or_else(|| "all blobs".to_string());
    match action {
        BlobMaintenanceAction::IntegrityCheck => {
            format!("Check integrity for {scope}")
        }
        BlobMaintenanceAction::RefCountReconcile => {
            format!("Reconcile references for {scope}")
        }
        BlobMaintenanceAction::OrphanCleanup => {
            format!("Clean orphan blobs for {scope}")
        }
    }
}
