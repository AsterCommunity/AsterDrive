//! 批量操作服务子模块：`copy`。

use std::{
    borrow::Cow,
    collections::{HashMap, HashSet},
};

use futures::{StreamExt, stream};

use crate::errors::{AsterError, Result};
use crate::runtime::PrimaryAppState;
use crate::services::{
    events::storage_change,
    files::{file, folder},
    workspace::storage::{self, WorkspaceStorageScope},
};

use super::shared::load_target_folder_in_scope;
use super::{
    BatchItemError, BatchResult, NormalizedSelection, load_normalized_selection_in_scope,
    reserve_unique_name,
};

const BATCH_FOLDER_COPY_CONCURRENCY: usize = 4;

#[derive(Clone, Copy)]
pub(crate) enum BatchTransferMode {
    Copy,
    Move,
}

fn destination_cleanup_targets(
    deletion_errors: &[BatchItemError],
    created_file_ids_by_source: &HashMap<i64, Vec<i64>>,
    created_folder_ids_by_source: &HashMap<i64, Vec<i64>>,
) -> (Vec<i64>, Vec<i64>) {
    let failed_file_ids: HashSet<i64> = deletion_errors
        .iter()
        .filter(|error| error.entity_type == "file")
        .map(|error| error.entity_id)
        .collect();
    let failed_folder_ids: HashSet<i64> = deletion_errors
        .iter()
        .filter(|error| error.entity_type == "folder")
        .map(|error| error.entity_id)
        .collect();
    let file_ids = created_file_ids_by_source
        .iter()
        .filter(|(source_id, _)| failed_file_ids.contains(source_id))
        .flat_map(|(_, destination_ids)| destination_ids.iter().copied())
        .collect();
    let folder_ids = created_folder_ids_by_source
        .iter()
        .filter(|(source_id, _)| failed_folder_ids.contains(source_id))
        .flat_map(|(_, destination_ids)| destination_ids.iter().copied())
        .collect();
    (file_ids, folder_ids)
}

fn push_destination_cleanup_error(
    result: &mut BatchResult,
    entity_type: &str,
    entity_id: i64,
    detail: &str,
) {
    result.errors.push(BatchItemError {
        entity_type: entity_type.to_string(),
        entity_id,
        error: format!("destination cleanup failed: {detail}; destination copy may remain"),
    });
}

fn append_destination_cleanup_diagnostics(
    result: &mut BatchResult,
    cleanup_file_ids: &[i64],
    cleanup_folder_ids: &[i64],
    cleanup_result: std::result::Result<BatchResult, String>,
) {
    match cleanup_result {
        Ok(cleanup) if cleanup.failed > 0 => {
            for error in cleanup.errors {
                push_destination_cleanup_error(
                    result,
                    &error.entity_type,
                    error.entity_id,
                    &error.error,
                );
            }
        }
        Err(error) => {
            for &id in cleanup_file_ids {
                push_destination_cleanup_error(result, "file", id, &error);
            }
            for &id in cleanup_folder_ids {
                push_destination_cleanup_error(result, "folder", id, &error);
            }
        }
        Ok(_) => {}
    }
}

pub(crate) async fn batch_copy_in_scope(
    state: &PrimaryAppState,
    scope: WorkspaceStorageScope,
    file_ids: &[i64],
    folder_ids: &[i64],
    target_folder_id: Option<i64>,
) -> Result<BatchResult> {
    batch_copy_between_scopes(state, scope, scope, file_ids, folder_ids, target_folder_id).await
}

pub(crate) async fn batch_copy_between_scopes(
    state: &PrimaryAppState,
    source_scope: WorkspaceStorageScope,
    dest_scope: WorkspaceStorageScope,
    file_ids: &[i64],
    folder_ids: &[i64],
    target_folder_id: Option<i64>,
) -> Result<BatchResult> {
    batch_transfer_between_scopes(
        state,
        source_scope,
        dest_scope,
        file_ids,
        folder_ids,
        target_folder_id,
        BatchTransferMode::Copy,
    )
    .await
}

pub(crate) async fn batch_transfer_between_scopes(
    state: &PrimaryAppState,
    source_scope: WorkspaceStorageScope,
    dest_scope: WorkspaceStorageScope,
    file_ids: &[i64],
    folder_ids: &[i64],
    target_folder_id: Option<i64>,
    mode: BatchTransferMode,
) -> Result<BatchResult> {
    let actor = crate::services::workspace::activity::ActivityActor::load(
        state.writer_db(),
        dest_scope.actor_user_id(),
        crate::services::workspace::activity::ActivitySource::Rest,
    )
    .await?;
    // Deliberately the operation's start time, read before any lock: one batch copies in
    // several transactions, and its copy records share one time. No single lock covers them
    // all. The deletes of a move are dated under their own locks.
    let activity = actor.at(state.forge_stores.clock.now_unlocked(
        aster_forge_db::clock::WaitBound::RowLocksOf("a workspace mutation transaction"),
    )?);
    let mut result = BatchResult::new();
    let mut created_file_ids_by_source = HashMap::new();
    let mut created_folder_ids_by_source = HashMap::new();
    let NormalizedSelection {
        file_ids: normalized_file_ids,
        folder_ids: normalized_folder_ids,
        file_map,
        folder_map: _,
    } = load_normalized_selection_in_scope(state, source_scope, file_ids, folder_ids).await?;
    crate::services::workspace::scope::authorize_workspace_on(
        state.writer_db(),
        dest_scope,
        crate::services::workspace::scope::WorkspaceOperation::ReadMetadata,
        &crate::services::workspace::scope::WorkspaceAccessConstraints::default(),
        &state.forge_stores.clock,
    )
    .await?;
    let target_error = load_target_folder_in_scope(state, dest_scope, target_folder_id)
        .await
        .err();

    let mut reserved_file_names: HashSet<String> = if target_error.is_none() {
        storage::list_files_in_folder(state, dest_scope, target_folder_id)
            .await?
            .into_iter()
            .map(|file| file.name)
            .collect()
    } else {
        HashSet::new()
    };

    let (mut planned_storage_used, storage_quota) =
        storage::load_storage_limits(state, dest_scope).await?;
    let mut file_copy_specs = Vec::new();

    for &id in &normalized_file_ids {
        let Some(file) = file_map.get(&id) else {
            result.record_failure(
                "file",
                id,
                AsterError::file_not_found(format!("file #{id}")).to_string(),
            );
            continue;
        };
        if let Err(err) = storage::ensure_active_file_scope(file, source_scope) {
            result.record_failure("file", id, err.to_string());
            continue;
        }
        if let Some(error) = target_error.as_ref() {
            result.record_failure("file", id, error.clone());
            continue;
        }

        let projected_storage_used =
            planned_storage_used.checked_add(file.size).ok_or_else(|| {
                AsterError::internal_error("planned copied byte count overflow during batch copy")
            })?;
        if storage_quota > 0 && projected_storage_used > storage_quota {
            result.record_failure(
                "file",
                id,
                AsterError::storage_quota_exceeded(format!(
                    "quota {}, used {}, need {}",
                    storage_quota, planned_storage_used, file.size
                ))
                .to_string(),
            );
            continue;
        }

        let dest_name = reserve_unique_name(&mut reserved_file_names, &file.name);
        planned_storage_used = projected_storage_used;
        result.record_success();
        file_copy_specs.push(file::BatchDuplicateFileRecordSpec {
            src: file,
            dest_name: Cow::Owned(dest_name),
        });
    }

    if !file_copy_specs.is_empty() {
        let storage_delta = file_copy_specs.iter().try_fold(0i64, |acc, spec| {
            acc.checked_add(spec.src.size).ok_or_else(|| {
                AsterError::internal_error("copied byte count overflow during batch copy")
            })
        })?;
        let created_files = file::batch_duplicate_file_records_with_specs_in_scope(
            state,
            dest_scope,
            &file_copy_specs,
            target_folder_id,
            Some(&activity),
        )
        .await?;
        let created_files_by_name: HashMap<&str, i64> = created_files
            .iter()
            .map(|file| (file.name.as_str(), file.id))
            .collect();
        for spec in &file_copy_specs {
            if let Some(&created_id) = created_files_by_name.get(spec.dest_name.as_ref()) {
                created_file_ids_by_source
                    .entry(spec.src.id)
                    .or_insert_with(Vec::new)
                    .push(created_id);
            }
        }
        storage_change::publish(
            state,
            storage_change::StorageChangeEvent::new(
                storage_change::StorageChangeKind::FileCreated,
                dest_scope,
                created_files.into_iter().map(|file| file.id).collect(),
                vec![],
                vec![target_folder_id],
            )
            .with_storage_delta(storage_delta),
        );
    }

    if let Some(error) = target_error.as_ref() {
        for &id in &normalized_folder_ids {
            result.record_failure("folder", id, error.clone());
        }
        return Ok(result);
    }

    let activity = &activity;
    let mut folder_copy_results =
        stream::iter(normalized_folder_ids.iter().copied().enumerate().map(
            |(index, id)| async move {
                let copy_result = folder::copy_folder_between_scopes(
                    state,
                    source_scope,
                    dest_scope,
                    id,
                    target_folder_id,
                    Some(activity),
                )
                .await;
                (index, id, copy_result)
            },
        ))
        .buffer_unordered(BATCH_FOLDER_COPY_CONCURRENCY)
        .collect::<Vec<_>>()
        .await;
    folder_copy_results.sort_unstable_by_key(|(index, _, _)| *index);

    for (_, id, copy_result) in folder_copy_results {
        match copy_result {
            Ok(created_folder) => {
                created_folder_ids_by_source
                    .entry(id)
                    .or_insert_with(Vec::new)
                    .push(created_folder.id);
                result.record_success();
            }
            Err(e) => result.record_failure("folder", id, e.to_string()),
        }
    }

    if matches!(mode, BatchTransferMode::Move) && result.failed == 0 {
        let deleted = super::delete::batch_delete_in_scope(
            state,
            source_scope,
            file_ids,
            folder_ids,
            Some(&actor),
        )
        .await?;
        if deleted.failed > 0 {
            let (cleanup_file_ids, cleanup_folder_ids) = destination_cleanup_targets(
                &deleted.errors,
                &created_file_ids_by_source,
                &created_folder_ids_by_source,
            );
            result.succeeded = result.succeeded.saturating_sub(deleted.failed);
            result.failed = result.failed.saturating_add(deleted.failed);
            result.errors.extend(deleted.errors);
            let cleanup_result = if cleanup_file_ids.is_empty() && cleanup_folder_ids.is_empty() {
                Ok(BatchResult::new())
            } else {
                super::delete::batch_delete_in_scope(
                    state,
                    dest_scope,
                    &cleanup_file_ids,
                    &cleanup_folder_ids,
                    Some(&actor),
                )
                .await
                .map_err(|error| error.to_string())
            };
            append_destination_cleanup_diagnostics(
                &mut result,
                &cleanup_file_ids,
                &cleanup_folder_ids,
                cleanup_result,
            );
        }
    }

    Ok(result)
}

/// 批量复制（target_folder_id = None 表示复制到根目录）
///
/// 文件复制会先统一做权限/配额/命名预校验，再批量写入；
/// 文件夹复制仍复用高层递归 copy 流程以保持行为一致。
pub async fn batch_copy(
    state: &PrimaryAppState,
    user_id: i64,
    file_ids: &[i64],
    folder_ids: &[i64],
    target_folder_id: Option<i64>,
) -> Result<BatchResult> {
    batch_copy_in_scope(
        state,
        WorkspaceStorageScope::Personal { user_id },
        file_ids,
        folder_ids,
        target_folder_id,
    )
    .await
}

/// 团队空间批量复制（target_folder_id = None 表示复制到团队根目录）
pub async fn batch_copy_team(
    state: &PrimaryAppState,
    team_id: i64,
    user_id: i64,
    file_ids: &[i64],
    folder_ids: &[i64],
    target_folder_id: Option<i64>,
) -> Result<BatchResult> {
    batch_copy_in_scope(
        state,
        WorkspaceStorageScope::Team {
            team_id,
            actor_user_id: user_id,
        },
        file_ids,
        folder_ids,
        target_folder_id,
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item_error(entity_type: &str, entity_id: i64, error: &str) -> BatchItemError {
        BatchItemError {
            entity_type: entity_type.to_string(),
            entity_id,
            error: error.to_string(),
        }
    }

    #[test]
    fn cleanup_targets_map_all_copies_for_failed_sources_and_deduplicate_errors() {
        let deletion_errors = vec![
            item_error("file", 10, "source file delete failed"),
            item_error("file", 10, "source file delete failed again"),
            item_error("folder", 20, "source folder delete failed"),
        ];
        let file_map = HashMap::from([(10, vec![110, 111]), (11, vec![112])]);
        let folder_map = HashMap::from([(20, vec![220, 221]), (21, vec![222])]);

        let (mut file_ids, mut folder_ids) =
            destination_cleanup_targets(&deletion_errors, &file_map, &folder_map);
        file_ids.sort_unstable();
        folder_ids.sort_unstable();

        assert_eq!(file_ids, vec![110, 111]);
        assert_eq!(folder_ids, vec![220, 221]);
    }

    #[test]
    fn cleanup_diagnostics_preserve_original_deletion_result_counts_and_errors() {
        let mut result = BatchResult::new();
        result.record_success();
        result.record_failure("file", 10, "source file delete failed".to_string());
        let mut cleanup = BatchResult::new();
        cleanup.record_failure("file", 110, "destination file is locked".to_string());

        append_destination_cleanup_diagnostics(&mut result, &[110], &[], Ok(cleanup));

        assert_eq!(result.succeeded, 1);
        assert_eq!(result.failed, 1);
        assert_eq!(result.errors.len(), 2);
        assert_eq!(result.errors[0].entity_id, 10);
        assert_eq!(result.errors[0].error, "source file delete failed");
        assert_eq!(result.errors[1].entity_id, 110);
        assert!(
            result.errors[1]
                .error
                .contains("destination cleanup failed")
        );
        assert!(
            result.errors[1]
                .error
                .contains("destination copy may remain")
        );
    }

    #[test]
    fn cleanup_diagnostics_report_systemic_cleanup_failures_for_every_target() {
        let mut result = BatchResult::new();

        append_destination_cleanup_diagnostics(
            &mut result,
            &[110],
            &[220],
            Err("cleanup transaction failed".to_string()),
        );

        assert_eq!(result.succeeded, 0);
        assert_eq!(result.failed, 0);
        assert_eq!(result.errors.len(), 2);
        assert!(result.errors.iter().all(|error| {
            error.error.contains("destination copy may remain")
                && error.error.contains("destination cleanup failed")
        }));
    }
}
