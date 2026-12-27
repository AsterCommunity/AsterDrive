//! 目录列表查询。
//!
//! 文件夹和文件各自使用独立的 keyset cursor 分页，二者都按 `(sort_value, id)`
//! 稳定排序后返回下一页 cursor。

use crate::db::repository::{file_repo, folder_repo};
use crate::errors::Result;
use crate::runtime::SharedRuntimeState;
use crate::services::{
    content::tag,
    files::lock,
    share,
    workspace::storage::{self, WorkspaceResourceScope, WorkspaceStorageScope},
};
use aster_forge_utils::numbers::usize_to_u64;

use super::{
    FolderContents, build_file_list_items_with_tags_and_lock_states,
    build_folder_list_items_with_tags_and_lock_states, ensure_personal_folder_scope,
};

/// Pagination and ordering parameters for a folder listing: folders and files
/// each page by their own `(sort_value, id)` cursor.
#[derive(Debug, Clone)]
pub struct FolderListParams {
    pub(crate) folder_limit: u64,
    pub(crate) folder_cursor: Option<(String, i64)>,
    pub(crate) file_limit: u64,
    pub(crate) file_cursor: Option<(String, i64)>,
    pub(crate) sort_by: crate::api::pagination::SortBy,
    pub(crate) sort_order: aster_forge_api::SortOrder,
}

impl FolderListParams {
    /// Builds listing parameters from the query, rejecting malformed cursors.
    pub fn from_query(query: &crate::api::pagination::FolderListQuery) -> Result<Self> {
        Ok(Self {
            folder_limit: query.folder_limit(),
            folder_cursor: query.folder_cursor()?,
            file_limit: query.file_limit(),
            file_cursor: query.file_cursor()?,
            sort_by: query.sort_by(),
            sort_order: query.sort_order(),
        })
    }
}

pub(crate) struct FolderListingResult {
    pub(crate) folders: Vec<aster_drive_model::entities::folder::Model>,
    pub(crate) folders_total: u64,
    pub(crate) files: Vec<aster_drive_model::entities::file::Model>,
    pub(crate) files_total: u64,
}

pub(crate) async fn build_folder_contents(
    state: &impl SharedRuntimeState,
    scope: WorkspaceResourceScope,
    listing: FolderListingResult,
    params: &FolderListParams,
    include_identity: bool,
) -> Result<FolderContents> {
    let FolderListingResult {
        folders,
        folders_total,
        files,
        files_total,
    } = listing;
    // 列表接口除了返回文件/目录本身，还要顺手标注“是否已有活跃分享”。
    // 这里一次性批量查 share 状态，避免前端列表页出现 N+1。
    let file_count = usize_to_u64(files.len(), "folder listing file count")?;
    let folder_count = usize_to_u64(folders.len(), "folder listing folder count")?;
    let next_folder_cursor = if folder_count == params.folder_limit && params.folder_limit > 0 {
        folders
            .last()
            .map(|folder| aster_forge_api::StringIdCursor {
                value: crate::api::pagination::folder_cursor_value(folder, params.sort_by),
                id: folder.id,
            })
    } else {
        None
    };
    let next_file_cursor = if file_count == params.file_limit && params.file_limit > 0 {
        files.last().map(|f| aster_forge_api::StringIdCursor {
            value: crate::api::pagination::file_cursor_value(f, params.sort_by),
            id: f.id,
        })
    } else {
        None
    };

    let file_ids: Vec<i64> = files.iter().map(|file| file.id).collect();
    let folder_ids: Vec<i64> = folders.iter().map(|folder| folder.id).collect();
    let (shared_file_ids, shared_folder_ids) = tokio::try_join!(
        share::find_active_file_ids_in_resource_scope(state, scope, &file_ids),
        share::find_active_folder_ids_in_resource_scope(state, scope, &folder_ids),
    )?;
    let tags_by_entity = tag::load_entity_tag_map(state, scope, &file_ids, &folder_ids).await?;
    let lock_states = lock::load_for_scope(state, scope, &files, &folders).await?;

    let mut contents = FolderContents {
        folders: build_folder_list_items_with_tags_and_lock_states(
            folders,
            &shared_folder_ids,
            &tags_by_entity,
            &lock_states,
        ),
        files: build_file_list_items_with_tags_and_lock_states(
            files,
            &shared_file_ids,
            &tags_by_entity,
            &lock_states,
        ),
        folders_total,
        files_total,
        next_folder_cursor,
        next_file_cursor,
    };
    if include_identity {
        let ids = contents
            .files
            .iter()
            .flat_map(|f| [f.created_by.as_ref(), f.modified_by.as_ref()])
            .chain(
                contents
                    .folders
                    .iter()
                    .flat_map(|f| [f.created_by.as_ref(), f.modified_by.as_ref()]),
            )
            .flatten()
            .filter_map(|i| i.user_id)
            .collect::<Vec<_>>();
        let names = crate::services::workspace::activity::display_names(state, &ids).await?;
        for file in &mut contents.files {
            crate::services::workspace::activity::resolve_identity(&mut file.created_by, &names);
            crate::services::workspace::activity::resolve_identity(&mut file.modified_by, &names);
        }
        for folder in &mut contents.folders {
            crate::services::workspace::activity::resolve_identity(&mut folder.created_by, &names);
            crate::services::workspace::activity::resolve_identity(&mut folder.modified_by, &names);
        }
    } else {
        for file in &mut contents.files {
            file.created_by = None;
            file.modified_by = None;
            file.modified_at = None;
        }
        for folder in &mut contents.folders {
            folder.created_by = None;
            folder.modified_by = None;
            folder.modified_at = None;
        }
    }
    Ok(contents)
}

pub(crate) async fn list_in_scope(
    state: &impl SharedRuntimeState,
    scope: WorkspaceStorageScope,
    parent_id: Option<i64>,
    params: &FolderListParams,
) -> Result<FolderContents> {
    tracing::debug!(
        scope = ?scope,
        parent_id,
        folder_limit = params.folder_limit,
        has_folder_cursor = params.folder_cursor.is_some(),
        file_limit = params.file_limit,
        has_file_cursor = params.file_cursor.is_some(),
        sort_by = ?params.sort_by,
        sort_order = ?params.sort_order,
        "listing folder contents"
    );
    // 个人根目录也要验证 actor 的当前生命周期；HTTP 认证不是直接 service 调用的
    // 隐式前提。只有资格查询使用 writer，下面的列表 projection 继续走 reader。
    crate::services::workspace::scope::authorize_workspace_on(
        state.writer_db(),
        scope,
        crate::services::workspace::scope::WorkspaceOperation::ReadMetadata,
        &crate::services::workspace::scope::WorkspaceAccessConstraints::default(),
    )
    .await?;

    if let Some(parent_id) = parent_id {
        storage::verify_folder_access_for_read(state, scope, parent_id).await?;
    }

    // 目录和文件各自按自己的 cursor 分页，最终再拼成同一个 FolderContents。
    let (folders, folders_total, files, files_total) = match scope {
        WorkspaceStorageScope::Personal { user_id } => {
            let folder_task = async {
                if params.folder_limit == 0 {
                    Ok((
                        vec![],
                        folder_repo::find_children_paginated(
                            state.reader_db(),
                            user_id,
                            parent_id,
                            0,
                            None,
                            params.sort_by,
                            params.sort_order,
                        )
                        .await?
                        .1,
                    ))
                } else {
                    folder_repo::find_children_paginated(
                        state.reader_db(),
                        user_id,
                        parent_id,
                        params.folder_limit,
                        params.folder_cursor.clone(),
                        params.sort_by,
                        params.sort_order,
                    )
                    .await
                }
            };
            let file_task = async {
                if params.file_limit == 0 {
                    Ok((
                        vec![],
                        file_repo::find_by_folder_cursor(
                            state.reader_db(),
                            user_id,
                            parent_id,
                            0,
                            None,
                            params.sort_by,
                            params.sort_order,
                        )
                        .await?
                        .1,
                    ))
                } else {
                    file_repo::find_by_folder_cursor(
                        state.reader_db(),
                        user_id,
                        parent_id,
                        params.file_limit,
                        params.file_cursor.clone(),
                        params.sort_by,
                        params.sort_order,
                    )
                    .await
                }
            };
            let ((folders, folders_total), (files, files_total)) =
                tokio::try_join!(folder_task, file_task)?;

            (folders, folders_total, files, files_total)
        }
        WorkspaceStorageScope::Team { team_id, .. } => {
            let folder_task = async {
                if params.folder_limit == 0 {
                    Ok((
                        vec![],
                        folder_repo::find_team_children_paginated(
                            state.reader_db(),
                            team_id,
                            parent_id,
                            0,
                            None,
                            params.sort_by,
                            params.sort_order,
                        )
                        .await?
                        .1,
                    ))
                } else {
                    folder_repo::find_team_children_paginated(
                        state.reader_db(),
                        team_id,
                        parent_id,
                        params.folder_limit,
                        params.folder_cursor.clone(),
                        params.sort_by,
                        params.sort_order,
                    )
                    .await
                }
            };
            let file_task = async {
                if params.file_limit == 0 {
                    Ok((
                        vec![],
                        file_repo::find_by_team_folder_cursor(
                            state.reader_db(),
                            team_id,
                            parent_id,
                            0,
                            None,
                            params.sort_by,
                            params.sort_order,
                        )
                        .await?
                        .1,
                    ))
                } else {
                    file_repo::find_by_team_folder_cursor(
                        state.reader_db(),
                        team_id,
                        parent_id,
                        params.file_limit,
                        params.file_cursor.clone(),
                        params.sort_by,
                        params.sort_order,
                    )
                    .await
                }
            };
            let ((folders, folders_total), (files, files_total)) =
                tokio::try_join!(folder_task, file_task)?;

            (folders, folders_total, files, files_total)
        }
    };

    let contents = build_folder_contents(
        state,
        scope.into(),
        FolderListingResult {
            folders,
            folders_total,
            files,
            files_total,
        },
        params,
        true,
    )
    .await?;
    tracing::debug!(
        scope = ?scope,
        parent_id,
        folders_total = contents.folders_total,
        files_total = contents.files_total,
        returned_folders = contents.folders.len(),
        returned_files = contents.files.len(),
        has_next_folder_cursor = contents.next_folder_cursor.is_some(),
        has_next_file_cursor = contents.next_file_cursor.is_some(),
        "listed folder contents"
    );
    Ok(contents)
}

/// Lists a folder's contents in the given user's personal workspace.
pub async fn list(
    state: &impl SharedRuntimeState,
    user_id: i64,
    parent_id: Option<i64>,
    params: &FolderListParams,
) -> Result<FolderContents> {
    list_in_scope(
        state,
        WorkspaceStorageScope::Personal { user_id },
        parent_id,
        params,
    )
    .await
}

/// 列出文件夹内容（无用户校验，用于分享链接）
pub async fn list_shared(
    state: &impl SharedRuntimeState,
    folder_id: i64,
    params: &FolderListParams,
) -> Result<FolderContents> {
    tracing::debug!(
        folder_id,
        folder_limit = params.folder_limit,
        has_folder_cursor = params.folder_cursor.is_some(),
        file_limit = params.file_limit,
        has_file_cursor = params.file_cursor.is_some(),
        sort_by = ?params.sort_by,
        sort_order = ?params.sort_order,
        "listing shared folder contents"
    );
    let folder = folder_repo::find_by_id(state.reader_db(), folder_id).await?;
    let contents = if let Some(team_id) = folder.team_id {
        // 公开分享页不再校验“当前用户是不是团队成员”，但数据边界仍然是团队空间。
        let (folders, folders_total) = folder_repo::find_team_children_paginated(
            state.reader_db(),
            team_id,
            Some(folder_id),
            params.folder_limit,
            params.folder_cursor.clone(),
            params.sort_by,
            params.sort_order,
        )
        .await?;
        let (files, files_total) = file_repo::find_by_team_folder_cursor(
            state.reader_db(),
            team_id,
            Some(folder_id),
            params.file_limit,
            params.file_cursor.clone(),
            params.sort_by,
            params.sort_order,
        )
        .await?;

        build_folder_contents(
            state,
            WorkspaceResourceScope::Team { team_id },
            FolderListingResult {
                folders,
                folders_total,
                files,
                files_total,
            },
            params,
            false,
        )
        .await?
    } else {
        ensure_personal_folder_scope(&folder)?;
        let owner_user_id = folder.owner_user_id.ok_or_else(|| {
            crate::errors::AsterError::auth_forbidden("folder has no personal owner")
        })?;
        let (folders, folders_total) = folder_repo::find_children_paginated(
            state.reader_db(),
            owner_user_id,
            Some(folder_id),
            params.folder_limit,
            params.folder_cursor.clone(),
            params.sort_by,
            params.sort_order,
        )
        .await?;
        let (files, files_total) = file_repo::find_by_folder_cursor(
            state.reader_db(),
            owner_user_id,
            Some(folder_id),
            params.file_limit,
            params.file_cursor.clone(),
            params.sort_by,
            params.sort_order,
        )
        .await?;

        build_folder_contents(
            state,
            WorkspaceResourceScope::Personal {
                user_id: owner_user_id,
            },
            FolderListingResult {
                folders,
                folders_total,
                files,
                files_total,
            },
            params,
            false,
        )
        .await?
    };
    tracing::debug!(
        folder_id,
        folders_total = contents.folders_total,
        files_total = contents.files_total,
        returned_folders = contents.folders.len(),
        returned_files = contents.files.len(),
        has_next_folder_cursor = contents.next_folder_cursor.is_some(),
        has_next_file_cursor = contents.next_file_cursor.is_some(),
        "listed shared folder contents"
    );
    Ok(contents)
}
