//! Admin observability service for files and file blobs.

/// Service-owned admin file and blob models.
pub mod models;

use std::collections::{HashMap, HashSet};

use crate::db::repository::file_repo::{BlobHashKindFilter, BlobHealthFilter};
use crate::db::repository::{file_repo, revision_repo};
use crate::errors::{AsterError, Result};
use crate::runtime::SharedRuntimeState;
use crate::services::{files::lock, user::account, user::profile};
use aster_drive_model::entities::{file, file_blob, file_revision, file_revision_history};
use aster_forge_api::{CursorPage, PageLimit, StringIdCursor};
use models::{
    AdminFileBlobDetail, AdminFileBlobHashKind, AdminFileBlobHealth, AdminFileBlobInfo,
    AdminFileBlobListQuery, AdminFileBlobReferenceFile, AdminFileBlobReferenceVersion,
    AdminFileBlobSummary, AdminFileDetail, AdminFileInfo, AdminFileListQuery,
    AdminFileVersionSummary,
};

/// Lists files across all workspaces for the admin console, paginated.
///
/// Each entry carries its owner/creator summary, blob summary, and the
/// current lock state, including files already moved to trash when the
/// query asks for them.
pub async fn list_files(
    state: &impl SharedRuntimeState,
    limit: PageLimit,
    after: Option<(String, i64)>,
    query: &AdminFileListQuery,
) -> Result<CursorPage<AdminFileInfo, StringIdCursor>> {
    let page = file_repo::find_admin_files_paginated(
        state.reader_db(),
        limit,
        after,
        file_repo::AdminFileFilters {
            name: query.name.as_deref(),
            blob_id: query.blob_id,
            policy_id: query.policy_id,
            owner_user_id: query.owner_user_id,
            team_id: query.team_id,
            deleted: query.deleted,
            sort_by: query.sort_by(),
            sort_order: query.sort_order(),
        },
    )
    .await?;
    let items = page.items;
    let creator_ids = items
        .iter()
        .filter_map(|(file, _)| file.created_by_user_id)
        .collect::<Vec<_>>();
    let creators =
        account::user_summaries_by_ids(state, &creator_ids, profile::AvatarAudience::AdminUser)
            .await?;
    let lock_files = items
        .iter()
        .map(|(file, _)| file.clone())
        .collect::<Vec<_>>();
    let lock_states = lock::load_for_resources(state, &lock_files, &[]).await?;
    let items = items
        .into_iter()
        .map(|item| {
            let lock_state = lock::state_for(
                &lock_states,
                aster_drive_model::types::EntityType::File,
                item.0.id,
            );
            to_admin_file_info(item, &creators, lock_state)
        })
        .collect();
    Ok(CursorPage::new(
        items,
        page.total,
        page.limit,
        page.next_cursor,
    ))
}

/// Returns the admin detail view of a single file: base info, its blob,
/// and every revision with its backing blob resolved.
///
/// Fails when a listed revision references a blob that no longer exists;
/// that is treated as an internal inconsistency rather than a missing row.
pub async fn get_file(state: &impl SharedRuntimeState, file_id: i64) -> Result<AdminFileDetail> {
    let (file, blob) = file_repo::find_admin_file_by_id(state.reader_db(), file_id).await?;
    let versions = revision_repo::find_by_file_id(state.reader_db(), file_id).await?;
    let version_blob_ids = versions
        .iter()
        .filter_map(|version| version.blob_id)
        .collect::<HashSet<_>>()
        .into_iter()
        .collect::<Vec<_>>();
    let version_blobs = file_repo::find_blobs_by_ids(state.reader_db(), &version_blob_ids).await?;
    let versions = versions
        .into_iter()
        .map(|version| {
            let blob = version_blobs
                .get(&version.blob_id.ok_or_else(|| {
                    AsterError::internal_error(format!(
                        "active file revision #{} has no blob",
                        version.id
                    ))
                })?)
                .cloned()
                .ok_or_else(|| {
                    AsterError::internal_error(format!(
                        "file revision #{} references missing blob",
                        version.id
                    ))
                })?;
            to_admin_version_summary(file_id, version, blob)
        })
        .collect::<Result<Vec<_>>>()?;

    let creators = account::user_summaries_by_ids(
        state,
        &file.created_by_user_id.into_iter().collect::<Vec<_>>(),
        profile::AvatarAudience::AdminUser,
    )
    .await?;
    let lock_states = lock::load_for_resources(state, std::slice::from_ref(&file), &[]).await?;
    let lock_state = lock::state_for(
        &lock_states,
        aster_drive_model::types::EntityType::File,
        file.id,
    );

    Ok(AdminFileDetail {
        file: to_admin_file_info((file, blob), &creators, lock_state),
        versions,
    })
}

/// Lists content-addressed blobs across all storage policies, paginated.
///
/// Each entry is enriched with reference counts, uploader summaries, hash
/// kind, and health derived from comparing the recorded ref count with the
/// actual file/version references.
pub async fn list_blobs(
    state: &impl SharedRuntimeState,
    limit: PageLimit,
    after: Option<(String, i64)>,
    query: &AdminFileBlobListQuery,
) -> Result<CursorPage<AdminFileBlobInfo, StringIdCursor>> {
    let page = file_repo::find_admin_blobs_paginated(
        state.reader_db(),
        limit,
        after,
        file_repo::AdminFileBlobFilters {
            uploader_user_id: query.uploader_user_id,
            health: query.health.map(blob_health_filter),
            hash_kind: query.hash_kind.map(blob_hash_kind_filter),
            hash: query.hash.as_deref(),
            policy_id: query.policy_id,
            storage_path: query.storage_path.as_deref(),
            ref_count_min: query.ref_count_min,
            ref_count_max: query.ref_count_max,
            size_min: query.size_min,
            size_max: query.size_max,
            sort_by: query.sort_by(),
            sort_order: query.sort_order(),
        },
    )
    .await?;
    let items = enrich_admin_blob_infos(state, page.items).await?;
    Ok(CursorPage::new(
        items,
        page.total,
        page.limit,
        page.next_cursor,
    ))
}

/// Returns the admin detail view of a single blob: base info plus every
/// file and revision that references it, with uploader summaries.
///
/// Version references pointing at the blob as the file's current revision
/// are counted as the file reference, not the version reference.
pub async fn get_blob(
    state: &impl SharedRuntimeState,
    blob_id: i64,
) -> Result<AdminFileBlobDetail> {
    let blob = file_repo::find_blob_by_id(state.reader_db(), blob_id).await?;
    let files = file_repo::find_by_blob_id(state.reader_db(), blob_id).await?;
    let versions = revision_repo::find_by_blob_id(state.reader_db(), blob_id).await?;
    let reference_file_ids = versions
        .iter()
        .filter_map(|(_, history)| history.file_id)
        .collect::<Vec<_>>();
    let reference_files = file_repo::find_by_ids(state.reader_db(), &reference_file_ids)
        .await?
        .into_iter()
        .map(|file| (file.id, file))
        .collect::<HashMap<_, _>>();
    let file_ref_count = i64::try_from(files.len())
        .map_err(|_| AsterError::internal_error("blob file reference count overflow"))?;
    let version_ref_count = i64::try_from(
        versions
            .iter()
            .filter(|(revision, history)| history.current_revision_id != Some(revision.id))
            .count(),
    )
    .map_err(|_| AsterError::internal_error("blob version reference count overflow"))?;
    let uploader_ids = collect_file_uploader_ids(&files);
    let users =
        account::user_summaries_by_ids(state, &uploader_ids, profile::AvatarAudience::AdminUser)
            .await?;
    let uploaders = summarize_blob_uploaders(&files, &users);
    let uploader_count = i64::try_from(uploader_ids.len())
        .map_err(|_| AsterError::internal_error("blob uploader count overflow"))?;

    Ok(AdminFileBlobDetail {
        blob: to_admin_blob_info(
            blob,
            file_ref_count,
            version_ref_count,
            uploader_count,
            uploaders,
        )?,
        files: files
            .into_iter()
            .map(|file| to_blob_reference_file(file, &users))
            .collect(),
        file_versions: versions
            .into_iter()
            .map(|(revision, history)| {
                to_blob_reference_version(revision, history, &reference_files)
            })
            .collect::<Result<Vec<_>>>()?,
    })
}

fn to_admin_file_info(
    (file, blob): (file::Model, file_blob::Model),
    creators: &HashMap<i64, account::UserSummary>,
    lock_state: crate::services::files::lock::ResourceLockState,
) -> AdminFileInfo {
    let created_by = file
        .created_by_user_id
        .and_then(|user_id| creators.get(&user_id).cloned());
    AdminFileInfo {
        id: file.id,
        name: file.name,
        folder_id: file.folder_id,
        team_id: file.team_id,
        blob_id: file.blob_id,
        size: file.size,
        owner_user_id: file.owner_user_id,
        created_by_user_id: file.created_by_user_id,
        created_by_username: file.created_by_username,
        created_by,
        mime_type: file.mime_type,
        extension: file.extension,
        compound_extension: file.compound_extension,
        file_category: file.file_category,
        created_at: file.created_at,
        updated_at: file.updated_at,
        deleted_at: file.deleted_at,
        lock_state,
        blob: to_blob_summary(blob),
    }
}

fn to_admin_version_summary(
    file_id: i64,
    version: file_revision::Model,
    blob: file_blob::Model,
) -> Result<AdminFileVersionSummary> {
    Ok(AdminFileVersionSummary {
        id: version.id,
        file_id,
        blob_id: version.blob_id.unwrap_or(blob.id),
        version: version.sequence,
        size: version.logical_size,
        created_at: version.created_at,
        blob: to_blob_summary(blob),
    })
}

fn to_blob_summary(blob: file_blob::Model) -> AdminFileBlobSummary {
    AdminFileBlobSummary {
        id: blob.id,
        hash: blob.hash,
        size: blob.size,
        policy_id: blob.policy_id,
        storage_path: blob.storage_path,
    }
}

fn to_admin_blob_info(
    blob: file_blob::Model,
    file_ref_count: i64,
    version_ref_count: i64,
    uploader_count: i64,
    uploaders: Vec<account::UserSummary>,
) -> Result<AdminFileBlobInfo> {
    let hash_kind = blob_hash_kind(&blob.hash);
    let actual_ref_count = file_ref_count
        .checked_add(version_ref_count)
        .ok_or_else(|| AsterError::internal_error("blob actual reference count overflow"))?;
    let health = blob_health(blob.ref_count, actual_ref_count);
    Ok(AdminFileBlobInfo {
        id: blob.id,
        hash: blob.hash,
        size: blob.size,
        policy_id: blob.policy_id,
        storage_path: blob.storage_path,
        thumbnail_path: blob.thumbnail_path,
        thumbnail_processor: blob.thumbnail_processor,
        thumbnail_version: blob.thumbnail_version,
        ref_count: blob.ref_count,
        created_at: blob.created_at,
        updated_at: blob.updated_at,
        hash_kind,
        file_ref_count,
        version_ref_count,
        actual_ref_count,
        health,
        uploader_count,
        uploaders,
    })
}

async fn enrich_admin_blob_infos(
    state: &impl SharedRuntimeState,
    blobs: Vec<file_blob::Model>,
) -> Result<Vec<AdminFileBlobInfo>> {
    let blob_ids = blobs.iter().map(|blob| blob.id).collect::<Vec<_>>();
    let file_ref_counts =
        file_repo::count_blob_refs_from_files_for_blobs(state.reader_db(), &blob_ids).await?;
    let version_ref_counts =
        revision_repo::count_non_current_blob_refs_for_blobs(state.reader_db(), &blob_ids).await?;
    let uploader_refs =
        file_repo::find_admin_blob_uploader_refs_for_blobs(state.reader_db(), &blob_ids).await?;
    let uploader_ids = uploader_refs
        .values()
        .flatten()
        .map(|uploader| uploader.user_id)
        .collect::<Vec<_>>();
    let users =
        account::user_summaries_by_ids(state, &uploader_ids, profile::AvatarAudience::AdminUser)
            .await?;

    blobs
        .into_iter()
        .map(|blob| {
            let file_ref_count = file_ref_counts.get(&blob.id).copied().unwrap_or(0);
            let version_ref_count = version_ref_counts.get(&blob.id).copied().unwrap_or(0);
            let uploaders = uploader_refs
                .get(&blob.id)
                .map(|refs| summarize_blob_uploader_refs(refs, &users))
                .unwrap_or_default();
            let uploader_count = uploader_refs
                .get(&blob.id)
                .map(|refs| i64::try_from(refs.len()))
                .transpose()
                .map_err(|_| AsterError::internal_error("blob uploader count overflow"))?
                .unwrap_or(0);
            to_admin_blob_info(
                blob,
                file_ref_count,
                version_ref_count,
                uploader_count,
                uploaders,
            )
        })
        .collect()
}

fn collect_file_uploader_ids(files: &[file::Model]) -> Vec<i64> {
    let mut seen = HashSet::new();
    let mut user_ids = Vec::new();
    for file in files {
        if let Some(user_id) = file.created_by_user_id
            && seen.insert(user_id)
        {
            user_ids.push(user_id);
        }
    }
    user_ids
}

fn summarize_blob_uploaders(
    files: &[file::Model],
    users: &HashMap<i64, account::UserSummary>,
) -> Vec<account::UserSummary> {
    collect_file_uploader_ids(files)
        .into_iter()
        .filter_map(|user_id| users.get(&user_id).cloned())
        .collect()
}

fn summarize_blob_uploader_refs(
    refs: &[file_repo::AdminBlobUploaderRef],
    users: &HashMap<i64, account::UserSummary>,
) -> Vec<account::UserSummary> {
    refs.iter()
        .filter_map(|uploader| users.get(&uploader.user_id).cloned())
        .collect()
}

fn blob_health_filter(health: AdminFileBlobHealth) -> BlobHealthFilter {
    match health {
        AdminFileBlobHealth::Healthy => BlobHealthFilter::Healthy,
        AdminFileBlobHealth::Orphan => BlobHealthFilter::Orphan,
        AdminFileBlobHealth::RefCountMismatch => BlobHealthFilter::RefCountMismatch,
        AdminFileBlobHealth::CleanupClaimed => BlobHealthFilter::CleanupClaimed,
    }
}

fn blob_hash_kind_filter(kind: AdminFileBlobHashKind) -> BlobHashKindFilter {
    match kind {
        AdminFileBlobHashKind::ContentSha256 => BlobHashKindFilter::ContentSha256,
        AdminFileBlobHashKind::Opaque => BlobHashKindFilter::Opaque,
    }
}

fn blob_health(recorded_ref_count: i32, actual_ref_count: i64) -> AdminFileBlobHealth {
    if recorded_ref_count == file_repo::BLOB_CLEANUP_CLAIMED_REF_COUNT {
        AdminFileBlobHealth::CleanupClaimed
    } else if i64::from(recorded_ref_count) != actual_ref_count {
        AdminFileBlobHealth::RefCountMismatch
    } else if recorded_ref_count == 0 && actual_ref_count == 0 {
        AdminFileBlobHealth::Orphan
    } else {
        AdminFileBlobHealth::Healthy
    }
}

fn to_blob_reference_file(
    file: file::Model,
    users: &HashMap<i64, account::UserSummary>,
) -> AdminFileBlobReferenceFile {
    let created_by = file
        .created_by_user_id
        .and_then(|user_id| users.get(&user_id).cloned());
    AdminFileBlobReferenceFile {
        id: file.id,
        name: file.name,
        folder_id: file.folder_id,
        team_id: file.team_id,
        owner_user_id: file.owner_user_id,
        created_by_user_id: file.created_by_user_id,
        created_by_username: file.created_by_username,
        created_by,
        size: file.size,
        mime_type: file.mime_type,
        created_at: file.created_at,
        updated_at: file.updated_at,
        deleted_at: file.deleted_at,
    }
}

fn to_blob_reference_version(
    version: file_revision::Model,
    history: file_revision_history::Model,
    files: &HashMap<i64, file::Model>,
) -> Result<AdminFileBlobReferenceVersion> {
    let file = history.file_id.and_then(|id| files.get(&id));
    Ok(AdminFileBlobReferenceVersion {
        file_name: file.map(|file| file.name.clone()),
        owner_user_id: file.and_then(|file| file.owner_user_id),
        team_id: file.and_then(|file| file.team_id),
        deleted_at: file.and_then(|file| file.deleted_at),
        is_current: history.current_revision_id == Some(version.id),
        id: version.id,
        file_id: history.file_id.ok_or_else(|| {
            AsterError::internal_error("active revision references a retired file history")
        })?,
        version: version.sequence,
        size: version.logical_size,
        created_at: version.created_at,
    })
}

fn blob_hash_kind(hash: &str) -> AdminFileBlobHashKind {
    if hash.len() == 64 && hash.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        AdminFileBlobHashKind::ContentSha256
    } else {
        AdminFileBlobHashKind::Opaque
    }
}

#[cfg(test)]
mod tests {
    use super::models::{AdminFileBlobHashKind, AdminFileBlobHealth};
    use super::{blob_hash_kind, blob_health};

    #[test]
    fn blob_hash_kind_detects_content_sha256() {
        assert_eq!(
            blob_hash_kind("0123456789abcdef0123456789abcdef0123456789ABCDEF0123456789ABCDEF"),
            AdminFileBlobHashKind::ContentSha256
        );
        assert_eq!(blob_hash_kind("not-sha256"), AdminFileBlobHashKind::Opaque);
    }

    #[test]
    fn blob_health_marks_operational_states() {
        assert_eq!(blob_health(2, 2), AdminFileBlobHealth::Healthy);
        assert_eq!(blob_health(0, 0), AdminFileBlobHealth::Orphan);
        assert_eq!(blob_health(7, 2), AdminFileBlobHealth::RefCountMismatch);
        assert_eq!(blob_health(-1, 0), AdminFileBlobHealth::CleanupClaimed);
    }
}
