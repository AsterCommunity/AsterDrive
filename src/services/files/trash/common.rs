//! 回收站服务子模块：`common`。

use std::collections::{BTreeSet, HashMap};

use sea_orm::ConnectionTrait;

use crate::db::repository::{file_repo, folder_repo, property_repo, share_repo};
use crate::errors::{AsterError, Result};
use crate::runtime::{PrimaryAppState, SharedRuntimeState};
use crate::services::{
    commit_effects::StorageCommitEffects,
    events::storage_change,
    files::{file as file_ops, folder as folder_ops},
    workspace::storage::{self, WorkspaceResourceScope, WorkspaceStorageScope},
};
use aster_drive_model::entities::{file, folder};
use aster_drive_model::types::EntityType;

use super::DEFAULT_RETENTION_DAYS;
use super::coordination::PurgeGuard;
use super::models::{TrashFileItem, TrashFolderItem};

const FOLDER_PURGED_EVENT_FILE_IDS_LIMIT: usize = 1000;

/// Reads the trash retention period in days from runtime config, falling
/// back to `DEFAULT_RETENTION_DAYS` when unset or invalid.
pub fn load_retention_days(state: &impl SharedRuntimeState) -> i64 {
    state
        .runtime_config()
        .get_i64("trash_retention_days")
        .unwrap_or_else(|| {
            if let Some(raw) = state.runtime_config().get("trash_retention_days") {
                tracing::warn!(
                    "invalid trash_retention_days value '{}', using default",
                    raw
                );
            }
            DEFAULT_RETENTION_DAYS
        })
}

/// Builds the entity name and location audit details for a trash item
/// (file or folder) identified by `entity_type` and `id`; resolves the
/// entity from the writer database because the result gates a following
/// restore or purge, so reader lag must not fail the operation.
pub(crate) async fn trash_item_audit_details(
    state: &impl SharedRuntimeState,
    scope: WorkspaceStorageScope,
    entity_type: EntityType,
    id: i64,
) -> Result<(Option<String>, Option<serde_json::Value>)> {
    match entity_type {
        EntityType::File => {
            let file = file_repo::find_by_id(state.writer_db(), id).await?;
            let name = file.name.clone();
            let details = file_ops::audit_location_details_for_model(state, scope, &file).await;
            Ok((Some(name), details))
        }
        EntityType::Folder => {
            let folder = folder_repo::find_by_id(state.writer_db(), id).await?;
            let name = folder.name.clone();
            let details = folder_ops::audit_location_details_for_model(state, scope, &folder).await;
            Ok((Some(name), details))
        }
    }
}

pub(super) async fn build_trash_path_cache<C: ConnectionTrait>(
    db: &C,
    folders: &[folder::Model],
    files: &[file::Model],
) -> Result<HashMap<i64, String>> {
    let folder_ids: Vec<i64> = folders
        .iter()
        .filter_map(|folder| folder.parent_id)
        .chain(files.iter().filter_map(|file| file.folder_id))
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();

    folder_ops::build_folder_paths(db, &folder_ids).await
}

pub(super) fn build_trash_file_item(
    file: file::Model,
    folder_paths: &HashMap<i64, String>,
    retention_days: i64,
    lock_state: crate::services::files::lock::ResourceLockState,
) -> Result<TrashFileItem> {
    let deleted_at = file
        .deleted_at
        .ok_or_else(|| AsterError::validation_error("file is not in trash"))?;
    Ok(TrashFileItem {
        id: file.id,
        name: file.name,
        size: file.size,
        mime_type: file.mime_type,
        created_at: file.created_at,
        updated_at: file.updated_at,
        expires_at: deleted_at + chrono::Duration::days(retention_days),
        lock_state,
        original_path: resolve_folder_path(folder_paths, file.folder_id)?,
    })
}

pub(super) fn build_trash_folder_item(
    folder: folder::Model,
    folder_paths: &HashMap<i64, String>,
    retention_days: i64,
    lock_state: crate::services::files::lock::ResourceLockState,
) -> Result<TrashFolderItem> {
    let deleted_at = folder
        .deleted_at
        .ok_or_else(|| AsterError::validation_error("folder is not in trash"))?;
    Ok(TrashFolderItem {
        id: folder.id,
        name: folder.name.clone(),
        icon: folder_ops::FolderIcon::from_model(&folder),
        created_at: folder.created_at,
        updated_at: folder.updated_at,
        expires_at: deleted_at + chrono::Duration::days(retention_days),
        lock_state,
        original_path: resolve_folder_path(folder_paths, folder.parent_id)?,
    })
}

fn resolve_folder_path(
    folder_paths: &HashMap<i64, String>,
    folder_id: Option<i64>,
) -> Result<String> {
    match folder_id {
        Some(folder_id) => folder_paths
            .get(&folder_id)
            .cloned()
            .ok_or_else(|| AsterError::record_not_found(format!("folder #{folder_id}"))),
        None => Ok("/".to_string()),
    }
}

pub(super) fn parent_restore_target_unavailable(
    parent_result: &Result<folder::Model>,
    scope: WorkspaceStorageScope,
) -> Result<bool> {
    match parent_result {
        Ok(parent) => match storage::ensure_folder_scope(parent, scope) {
            Ok(()) => Ok(parent.deleted_at.is_some()),
            Err(AsterError::AuthForbidden(_))
            | Err(AsterError::RecordNotFound(_))
            | Err(AsterError::FileNotFound(_))
            | Err(AsterError::FolderNotFound(_)) => Ok(true),
            Err(error) => Err(error),
        },
        Err(AsterError::AuthForbidden(_))
        | Err(AsterError::RecordNotFound(_))
        | Err(AsterError::FileNotFound(_))
        | Err(AsterError::FolderNotFound(_)) => Ok(true),
        Err(error) => Err(error.clone()),
    }
}

pub(super) async fn verify_file_in_trash_in_scope(
    state: &impl SharedRuntimeState,
    scope: WorkspaceStorageScope,
    file_id: i64,
) -> Result<file::Model> {
    crate::services::workspace::scope::authorize_workspace_on(
        state.writer_db(),
        scope,
        crate::services::workspace::scope::WorkspaceOperation::ReadMetadata,
        &crate::services::workspace::scope::WorkspaceAccessConstraints::default(),
        &state.forge_stores().clock,
    )
    .await?;
    let file = file_repo::find_by_id(state.writer_db(), file_id).await?;
    storage::ensure_file_scope(&file, scope)?;
    if file.deleted_at.is_none() {
        return Err(AsterError::validation_error("file is not in trash"));
    }
    Ok(file)
}

pub(super) async fn verify_folder_in_trash_in_scope(
    state: &impl SharedRuntimeState,
    scope: WorkspaceStorageScope,
    folder_id: i64,
) -> Result<folder::Model> {
    crate::services::workspace::scope::authorize_workspace_on(
        state.writer_db(),
        scope,
        crate::services::workspace::scope::WorkspaceOperation::ReadMetadata,
        &crate::services::workspace::scope::WorkspaceAccessConstraints::default(),
        &state.forge_stores().clock,
    )
    .await?;
    let folder = folder_repo::find_by_id(state.writer_db(), folder_id).await?;
    storage::ensure_folder_scope(&folder, scope)?;
    if folder.deleted_at.is_none() {
        return Err(AsterError::validation_error("folder is not in trash"));
    }
    Ok(folder)
}

pub(super) async fn purge_folder_tree_in_scope(
    state: &PrimaryAppState,
    scope: WorkspaceStorageScope,
    folder_id: i64,
) -> Result<()> {
    purge_folder_forest_in_scope(state, scope, &[folder_id]).await
}

pub(super) async fn purge_folder_tree_in_resource_scope(
    state: &PrimaryAppState,
    scope: WorkspaceResourceScope,
    folder_id: i64,
) -> Result<()> {
    purge_folder_forest_in_resource_scope(state, scope, &[folder_id], true, PurgeGuard::Mutation)
        .await
        .map(|_| ())
}

pub(super) async fn purge_folder_forest_in_scope(
    state: &PrimaryAppState,
    scope: WorkspaceStorageScope,
    folder_ids: &[i64],
) -> Result<()> {
    purge_folder_forest_in_resource_scope(
        state,
        scope.into(),
        folder_ids,
        true,
        PurgeGuard::Mutation,
    )
    .await
    .map(|_| ())
}

pub(super) async fn purge_folder_forest_in_scope_silent(
    state: &PrimaryAppState,
    scope: WorkspaceStorageScope,
    folder_ids: &[i64],
    lease: Option<aster_forge_tasks::TaskLease>,
) -> Result<FolderPurgeSummary> {
    purge_folder_forest_in_resource_scope(
        state,
        scope.into(),
        folder_ids,
        false,
        lease.map_or(PurgeGuard::Maintenance, PurgeGuard::Task),
    )
    .await
}

#[derive(Debug, Default)]
pub(super) struct FolderPurgeSummary {
    pub purged: u32,
    pub freed_bytes: i64,
}

fn build_folder_purged_storage_event(
    scope: WorkspaceResourceScope,
    file_ids: &[i64],
    folder_ids: Vec<i64>,
    parent_ids: Vec<Option<i64>>,
    freed_bytes: i64,
) -> storage_change::StorageChangeEvent {
    let (event_kind, event_file_ids) = if file_ids.len() > FOLDER_PURGED_EVENT_FILE_IDS_LIMIT {
        (storage_change::StorageChangeKind::SyncRequired, Vec::new())
    } else {
        (
            storage_change::StorageChangeKind::FolderPurged,
            file_ids.to_vec(),
        )
    };

    storage_change::StorageChangeEvent::new_for_resource_scope(
        event_kind,
        scope,
        event_file_ids,
        folder_ids,
        parent_ids,
    )
    .with_storage_delta(-freed_bytes)
}

pub(super) async fn purge_folder_forest_in_resource_scope(
    state: &PrimaryAppState,
    scope: WorkspaceResourceScope,
    folder_ids: &[i64],
    emit_storage_event: bool,
    guard: PurgeGuard,
) -> Result<FolderPurgeSummary> {
    if folder_ids.is_empty() {
        return Ok(FolderPurgeSummary::default());
    }

    tracing::debug!(
        scope = ?scope,
        root_folder_count = folder_ids.len(),
        "purging folder forest permanently"
    );
    aster_forge_db::transaction::with_effects(
        state.writer_db(),
        StorageCommitEffects::new(state),
        async |txn, effects| {
            guard
                .enforce_on(txn, scope, &state.forge_stores.clock)
                .await?;
            let root_folders: Vec<_> = folder_repo::find_by_ids(txn, folder_ids)
                .await?
                .into_iter()
                .filter(|root| root.deleted_at.is_some())
                .collect();
            for root in &root_folders {
                storage::ensure_folder_resource_scope(root, scope)?;
            }
            let current_root_ids: Vec<i64> = root_folders.iter().map(|folder| folder.id).collect();
            if current_root_ids.is_empty() {
                return Ok(FolderPurgeSummary::default());
            }
            let parent_ids: Vec<Option<i64>> =
                root_folders.iter().map(|folder| folder.parent_id).collect();
            let (all_files, all_folder_ids) = folder_ops::collect_folder_forest_in_resource_scope(
                txn,
                scope,
                &current_root_ids,
                true,
                None,
            )
            .await?;
            let file_count = all_files.len();
            let folder_count = all_folder_ids.len();
            let file_summary = file_ops::purge_files_on(
                txn,
                effects,
                scope,
                all_files,
                state.forge_stores.clock.now_unlocked(
                    aster_forge_db::clock::WaitBound::RowLocksOf(
                        "a workspace mutation transaction",
                    ),
                )?,
            )
            .await?;
            property_repo::delete_all_for_entities(txn, EntityType::Folder, &all_folder_ids)
                .await?;
            let deleted_shares = share_repo::delete_by_folder_ids(txn, &all_folder_ids).await?;
            folder_repo::delete_many(txn, &all_folder_ids).await?;
            if deleted_shares > 0 {
                effects.shared().invalidate_share_targets(scope);
                effects.shared().invalidate_all_share_tokens();
            }
            effects
                .shared()
                .invalidate_folder_path_chains(all_folder_ids);
            if emit_storage_event {
                effects.publish_storage_change(build_folder_purged_storage_event(
                    scope,
                    &file_summary.file_ids,
                    current_root_ids.clone(),
                    parent_ids,
                    file_summary.freed_bytes,
                ));
            }
            tracing::debug!(
                scope = ?scope,
                root_folder_count = current_root_ids.len(),
                file_count,
                folder_count,
                deleted_shares,
                "purged folder forest permanently"
            );
            Ok(FolderPurgeSummary {
                purged: aster_forge_utils::numbers::usize_to_u32(
                    current_root_ids.len(),
                    "purged folder count",
                )?,
                freed_bytes: file_summary.freed_bytes,
            })
        },
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::events::storage_change::StorageChangeKind;

    fn make_file_ids(count: usize) -> Vec<i64> {
        (0..count)
            .map(|id| aster_forge_utils::numbers::usize_to_i64(id, "test file id").unwrap())
            .collect()
    }

    #[test]
    fn folder_purged_storage_event_keeps_file_ids_at_limit() {
        let file_ids = make_file_ids(FOLDER_PURGED_EVENT_FILE_IDS_LIMIT);

        let event = build_folder_purged_storage_event(
            WorkspaceResourceScope::Personal { user_id: 1 },
            &file_ids,
            vec![10],
            vec![Some(2)],
            512,
        );

        assert_eq!(event.kind, StorageChangeKind::FolderPurged);
        assert_eq!(event.file_ids, file_ids);
        assert_eq!(event.folder_ids, vec![10]);
        assert_eq!(event.affected_parent_ids, vec![2]);
        assert_eq!(event.storage_delta, Some(-512));
        assert!(event.affects_quota);
    }

    #[test]
    fn folder_purged_storage_event_degrades_above_file_id_limit() {
        let file_ids = make_file_ids(FOLDER_PURGED_EVENT_FILE_IDS_LIMIT + 1);

        let event = build_folder_purged_storage_event(
            WorkspaceResourceScope::Personal { user_id: 1 },
            &file_ids,
            vec![10],
            vec![Some(2)],
            512,
        );

        assert_eq!(event.kind, StorageChangeKind::SyncRequired);
        assert!(event.file_ids.is_empty());
        assert_eq!(event.folder_ids, vec![10]);
        assert_eq!(event.affected_parent_ids, vec![2]);
        assert_eq!(event.storage_delta, Some(-512));
        assert!(event.affects_quota);
    }
}
