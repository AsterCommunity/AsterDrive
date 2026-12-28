//! 回收站服务子模块：`listing`。

use crate::db::repository::{file_repo, folder_repo};
use crate::errors::Result;
use crate::runtime::SharedRuntimeState;
use crate::services::{
    files::lock,
    workspace::storage::{WorkspaceResourceScope, WorkspaceStorageScope},
};
use aster_forge_utils::numbers::usize_to_u64;

use super::common::{
    build_trash_file_item, build_trash_folder_item, build_trash_path_cache, load_retention_days,
};
use super::models::{TrashContents, TrashCursor};

/// Converts a client-facing expiry cursor back into the internal
/// `(deleted_at, id)` cursor by subtracting the configured retention days.
pub fn expires_cursor_to_deleted_cursor(
    state: &impl SharedRuntimeState,
    expires_at: chrono::DateTime<chrono::Utc>,
    id: i64,
) -> (chrono::DateTime<chrono::Utc>, i64) {
    let retention_days = load_retention_days(state);
    (
        expires_at
            .checked_sub_signed(chrono::Duration::days(retention_days))
            .unwrap_or(chrono::DateTime::<chrono::Utc>::MIN_UTC),
        id,
    )
}

async fn list_trash_in_scope(
    state: &impl SharedRuntimeState,
    scope: WorkspaceStorageScope,
    folder_limit: u64,
    folder_cursor: Option<(chrono::DateTime<chrono::Utc>, i64)>,
    file_limit: u64,
    file_cursor: Option<(chrono::DateTime<chrono::Utc>, i64)>,
) -> Result<TrashContents> {
    tracing::debug!(
        scope = ?scope,
        folder_limit,
        has_folder_cursor = folder_cursor.is_some(),
        file_limit,
        has_file_cursor = file_cursor.is_some(),
        "listing trash contents"
    );
    let access = crate::services::workspace::scope::authorize_workspace_on(
        state.writer_db(),
        scope,
        crate::services::workspace::scope::WorkspaceOperation::ReadMetadata,
        &crate::services::workspace::scope::WorkspaceAccessConstraints::default(),
    )
    .await?;
    list_authorized_trash(
        state,
        &access.into_resource_read().allow_trash(),
        folder_limit,
        folder_cursor,
        file_limit,
        file_cursor,
    )
    .await
}

/// Shared recycle-bin projection after the caller's own workspace authorization.
pub(crate) async fn list_authorized_trash(
    state: &impl SharedRuntimeState,
    access: &crate::services::workspace::scope::AuthorizedResourceRead,
    folder_limit: u64,
    folder_cursor: Option<(chrono::DateTime<chrono::Utc>, i64)>,
    file_limit: u64,
    file_cursor: Option<(chrono::DateTime<chrono::Utc>, i64)>,
) -> Result<TrashContents> {
    let scope = access.scope();
    let retention_days = load_retention_days(state);

    let (raw_folders, folders_total) = match scope {
        WorkspaceResourceScope::Personal { user_id } => {
            folder_repo::find_top_level_deleted_cursor(
                state.reader_db(),
                user_id,
                folder_limit,
                folder_cursor,
            )
            .await?
        }
        WorkspaceResourceScope::Team { team_id } => {
            folder_repo::find_top_level_deleted_by_team_cursor(
                state.reader_db(),
                team_id,
                folder_limit,
                folder_cursor,
            )
            .await?
        }
    };

    let (raw_files, files_total) = match scope {
        WorkspaceResourceScope::Personal { user_id } => {
            file_repo::find_top_level_deleted_paginated(
                state.reader_db(),
                user_id,
                file_limit,
                file_cursor,
            )
            .await?
        }
        WorkspaceResourceScope::Team { team_id } => {
            file_repo::find_top_level_deleted_by_team_paginated(
                state.reader_db(),
                team_id,
                file_limit,
                file_cursor,
            )
            .await?
        }
    };

    let folder_paths = build_trash_path_cache(state.reader_db(), &raw_folders, &raw_files).await?;
    let lock_states = lock::load_for_scope(state, scope, &raw_files, &raw_folders).await?;

    let raw_folder_count = usize_to_u64(raw_folders.len(), "trash folder count")?;
    let next_folder_cursor = if folder_limit > 0 && raw_folder_count == folder_limit {
        raw_folders.last().and_then(|folder| {
            folder.deleted_at.map(|deleted_at| TrashCursor {
                expires_at: deleted_at
                    .checked_add_signed(chrono::Duration::days(retention_days))
                    .unwrap_or(chrono::DateTime::<chrono::Utc>::MAX_UTC),
                id: folder.id,
            })
        })
    } else {
        None
    };
    let raw_file_count = usize_to_u64(raw_files.len(), "trash file count")?;
    let next_file_cursor = if file_limit > 0 && raw_file_count == file_limit {
        raw_files.last().and_then(|file| {
            file.deleted_at.map(|deleted_at| TrashCursor {
                expires_at: deleted_at
                    .checked_add_signed(chrono::Duration::days(retention_days))
                    .unwrap_or(chrono::DateTime::<chrono::Utc>::MAX_UTC),
                id: file.id,
            })
        })
    } else {
        None
    };

    let folders = raw_folders
        .into_iter()
        .map(|folder| {
            let lock_state = lock::state_for(
                &lock_states,
                aster_drive_model::types::EntityType::Folder,
                folder.id,
            );
            build_trash_folder_item(folder, &folder_paths, retention_days, lock_state)
        })
        .collect::<Result<Vec<_>>>()?;

    let files = raw_files
        .into_iter()
        .map(|file| {
            let lock_state = lock::state_for(
                &lock_states,
                aster_drive_model::types::EntityType::File,
                file.id,
            );
            build_trash_file_item(file, &folder_paths, retention_days, lock_state)
        })
        .collect::<Result<Vec<_>>>()?;

    let contents = TrashContents {
        folders,
        files,
        folders_total,
        files_total,
        next_folder_cursor,
        next_file_cursor,
    };
    tracing::debug!(
        scope = ?scope,
        folders_total = contents.folders_total,
        files_total = contents.files_total,
        returned_folders = contents.folders.len(),
        returned_files = contents.files.len(),
        has_next_folder_cursor = contents.next_folder_cursor.is_some(),
        has_next_file_cursor = contents.next_file_cursor.is_some(),
        "listed trash contents"
    );
    Ok(contents)
}

/// 列出用户回收站内容（分页）；文件夹和文件都按各自的删除时间 cursor 排序。
pub async fn list_trash(
    state: &impl SharedRuntimeState,
    user_id: i64,
    folder_limit: u64,
    folder_cursor: Option<(chrono::DateTime<chrono::Utc>, i64)>,
    file_limit: u64,
    file_cursor: Option<(chrono::DateTime<chrono::Utc>, i64)>,
) -> Result<TrashContents> {
    list_trash_in_scope(
        state,
        WorkspaceStorageScope::Personal { user_id },
        folder_limit,
        folder_cursor,
        file_limit,
        file_cursor,
    )
    .await
}

/// List the trash contents of one team; folders and files each page by cursor.
pub async fn list_team_trash(
    state: &impl SharedRuntimeState,
    team_id: i64,
    user_id: i64,
    folder_limit: u64,
    folder_cursor: Option<(chrono::DateTime<chrono::Utc>, i64)>,
    file_limit: u64,
    file_cursor: Option<(chrono::DateTime<chrono::Utc>, i64)>,
) -> Result<TrashContents> {
    list_trash_in_scope(
        state,
        WorkspaceStorageScope::Team {
            team_id,
            actor_user_id: user_id,
        },
        folder_limit,
        folder_cursor,
        file_limit,
        file_cursor,
    )
    .await
}
