//! 文件服务子模块：`metadata`。

use sea_orm::{ActiveModelTrait, Set};

use crate::db::repository::{file_repo, revision_repo};
use crate::errors::{AsterError, Result};
use crate::runtime::{SharedRuntimeState, StorageChangeRuntimeState};
use crate::services::{
    commit_effects::StorageCommitEffects,
    content::tag,
    events::storage_change,
    workspace::models::FileInfo,
    workspace::storage::{self, WorkspaceStorageScope},
};
use aster_drive_model::entities::file;
use aster_forge_api::NullablePatch;
use aster_forge_db::transaction;

pub(crate) async fn get_info_with_storage_used_in_scope(
    state: &impl SharedRuntimeState,
    scope: WorkspaceStorageScope,
    id: i64,
) -> Result<FileInfo> {
    let access = crate::services::workspace::scope::authorize_workspace_on(
        state.writer_db(),
        scope,
        crate::services::workspace::scope::WorkspaceOperation::ReadMetadata,
        &crate::services::workspace::scope::WorkspaceAccessConstraints::default(),
        &state.forge_stores().clock,
    )
    .await?;
    let file = crate::db::repository::file_repo::find_by_id(state.reader_db(), id).await?;
    let read = access.into_resource_read();
    build_authorized_file_info(state, &read, file).await
}

/// Shared detail projection after transport-specific authorization, without impersonating an actor.
pub(crate) async fn build_authorized_file_info(
    state: &impl SharedRuntimeState,
    access: &crate::services::workspace::scope::AuthorizedResourceRead,
    file: file::Model,
) -> Result<FileInfo> {
    access
        .file_on(state.writer_db(), &file, &state.forge_stores().clock)
        .await?;
    let scope = access.scope();
    tracing::trace!(actor_user_id = ?access.audit_actor(), file_id = file.id, "building authorized file projection");
    let version_bytes =
        revision_repo::sum_non_current_sizes_by_file_id(state.reader_db(), file.id).await?;
    let storage_used = file.size.checked_add(version_bytes).ok_or_else(|| {
        AsterError::internal_error(format!(
            "file storage_used overflow while reading file #{}",
            file.id
        ))
    })?;
    let tags = tag::load_entity_tag_map(state, scope, &[file.id], &[])
        .await?
        .remove(&(aster_drive_model::types::EntityType::File, file.id))
        .unwrap_or_default();
    let lock_states = crate::services::files::lock::load_for_scope(
        state,
        scope,
        std::slice::from_ref(&file),
        &[],
    )
    .await?;
    let lock_state = crate::services::files::lock::state_for(
        &lock_states,
        aster_drive_model::types::EntityType::File,
        file.id,
    );
    let names = crate::services::workspace::activity::display_names(
        state,
        &[file.created_by_user_id, file.modified_by_user_id]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>(),
    )
    .await?;
    let mut info = FileInfo::from_model_with_storage_used(file, storage_used)
        .with_tags(tags)
        .with_lock_state(lock_state);
    crate::services::workspace::activity::resolve_identity(&mut info.created_by, &names);
    crate::services::workspace::activity::resolve_identity(&mut info.modified_by, &names);
    Ok(info)
}

pub(crate) async fn update_in_scope(
    state: &impl StorageChangeRuntimeState,
    scope: WorkspaceStorageScope,
    access_constraints: crate::services::workspace::scope::WorkspaceAccessConstraints,
    id: i64,
    name: Option<String>,
    folder_id: NullablePatch<i64>,
    source: crate::services::workspace::activity::ActivitySource,
) -> Result<file::Model> {
    tracing::debug!(
        scope = ?scope,
        file_id = id,
        target_name = name.as_deref().unwrap_or(""),
        folder_patch = ?folder_id,
        "updating file metadata"
    );
    let snapshot = storage::verify_file_access(state, scope, id).await?;
    let (updated, moved_from) = transaction::with_effects(
        state.writer_db(),
        StorageCommitEffects::new(state),
        async |txn, effects| {
            let result: Result<(file::Model, Option<Option<i64>>)> = async {
                let access = crate::services::workspace::scope::authorize_workspace_on(
                    txn,
                    scope,
                    crate::services::workspace::scope::WorkspaceOperation::Move,
                    &access_constraints,
                    &state.forge_stores().clock,
                )
                .await?;
                let f = crate::services::files::lock::enforce_file_mutation_on(
                    txn,
                    &snapshot,
                    &crate::services::files::lock::SubmittedLockCredentials::none(),
                    &state.forge_stores().clock,
                )
                .await?;

                access.file(&f).await?;
                let target_folder = match folder_id {
                    NullablePatch::Absent => f.folder_id,
                    NullablePatch::Null => None,
                    NullablePatch::Value(fid) => Some(fid),
                };
                match target_folder != f.folder_id
                    || name.as_ref().is_some_and(|name| name != &f.name)
                {
                    false => {}
                    true => {
                        if let Some(target_folder_id) = target_folder {
                            storage::lock_folder_access_on(
                                txn,
                                scope,
                                target_folder_id,
                                &state.forge_stores().clock,
                            )
                            .await?;
                        }
                        let workspace = crate::services::files::lock::LockWorkspace::from_file(&f)?;
                        crate::services::files::lock::enforce_collection_membership_mutation_on(
                            txn,
                            workspace,
                            f.folder_id,
                            &crate::services::files::lock::SubmittedLockCredentials::none(),
                            &state.forge_stores().clock,
                        )
                        .await?;
                        crate::services::files::lock::enforce_collection_membership_mutation_on(
                            txn,
                            workspace,
                            target_folder,
                            &crate::services::files::lock::SubmittedLockCredentials::none(),
                            &state.forge_stores().clock,
                        )
                        .await?;
                    }
                }

                let name = match name {
                    Some(name) => Some(aster_forge_validation::filename::normalize_validate_name(
                        &name,
                    )?),
                    None => None,
                };

                let final_name = name.clone().unwrap_or_else(|| f.name.clone());
                let existing = match scope {
                    WorkspaceStorageScope::Personal { user_id } => {
                        file_repo::find_by_name_in_folder(txn, user_id, target_folder, &final_name)
                            .await?
                    }
                    WorkspaceStorageScope::Team { team_id, .. } => {
                        file_repo::find_by_name_in_team_folder(
                            txn,
                            team_id,
                            target_folder,
                            &final_name,
                        )
                        .await?
                    }
                };
                if let Some(existing) = existing
                    && existing.id != id
                {
                    return Err(file_repo::duplicate_name_error(&final_name));
                }

                if final_name == f.name && target_folder == f.folder_id {
                    return Ok((f, None));
                }
                let before = f.clone();
                let previous_folder_id = f.folder_id;
                let mime_type = f.mime_type.clone();
                let mut active: file::ActiveModel = f.into();
                if let Some(n) = name {
                    let classification =
                        aster_forge_file_classification::classify_file(&n, &mime_type);
                    active.name = Set(n);
                    active.extension = Set(classification.extension);
                    active.compound_extension = Set(classification.compound_extension);
                    active.file_category = Set(classification.category);
                }
                match folder_id {
                    NullablePatch::Absent => {}
                    NullablePatch::Null => active.folder_id = Set(None),
                    NullablePatch::Value(fid) => active.folder_id = Set(Some(fid)),
                }
                active.updated_at = Set(state.forge_stores().clock.now_unlocked(
                    aster_forge_db::clock::WaitBound::RowLocksOf(
                        "a workspace mutation transaction",
                    ),
                )?);
                let mut updated = active
                    .update(txn)
                    .await
                    .map_err(|err| file_repo::map_name_db_err(err, &final_name))?;
                let activity = crate::services::workspace::activity::ActivityContext::actor(
                    txn,
                    scope.actor_user_id(),
                    source,
                    access.now(),
                )
                .await?;
                let action = if before.folder_id != updated.folder_id {
                    aster_drive_model::types::AuditAction::FileMove
                } else {
                    aster_drive_model::types::AuditAction::FileRename
                };
                crate::services::workspace::activity::file_changed(
                    txn,
                    &activity,
                    &before,
                    &mut updated,
                    action,
                )
                .await?;
                Ok((updated, Some(previous_folder_id)))
            }
            .await;
            let (updated, moved_from) = result?;
            if let Some(previous_folder_id) = moved_from {
                effects.publish_storage_change(storage_change::StorageChangeEvent::new(
                    storage_change::StorageChangeKind::FileUpdated,
                    scope,
                    vec![updated.id],
                    vec![],
                    vec![previous_folder_id, updated.folder_id],
                ));
            }
            Ok::<_, AsterError>((updated, moved_from))
        },
    )
    .await?;
    if moved_from.is_none() {
        return Ok(updated);
    }
    tracing::debug!(
        scope = ?scope,
        file_id = updated.id,
        folder_id = updated.folder_id,
        name = %updated.name,
        "updated file metadata"
    );
    Ok(updated)
}

/// 更新文件（重命名/移动）
pub async fn update(
    state: &impl StorageChangeRuntimeState,
    id: i64,
    user_id: i64,
    name: Option<String>,
    folder_id: NullablePatch<i64>,
) -> Result<FileInfo> {
    update_in_scope(
        state,
        WorkspaceStorageScope::Personal { user_id },
        Default::default(),
        id,
        name,
        folder_id,
        crate::services::workspace::activity::ActivitySource::Rest,
    )
    .await
    .map(Into::into)
}

/// 移动文件到指定文件夹（None = 根目录）
///
/// 与 `update()` 的区别：`update()` 用 `NullablePatch<i64>` 区分
/// “未传字段”和“显式传 null”，而本函数的 `target_folder_id: None`
/// 明确表示“移到根目录”。
pub async fn move_file(
    state: &impl StorageChangeRuntimeState,
    id: i64,
    user_id: i64,
    target_folder_id: Option<i64>,
) -> Result<FileInfo> {
    update_in_scope(
        state,
        WorkspaceStorageScope::Personal { user_id },
        Default::default(),
        id,
        None,
        match target_folder_id {
            Some(folder_id) => NullablePatch::Value(folder_id),
            None => NullablePatch::Null,
        },
        crate::services::workspace::activity::ActivitySource::Rest,
    )
    .await
    .map(Into::into)
}
