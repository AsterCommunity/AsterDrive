//! Canonical immutable file revision lifecycle.

use aster_forge_db::transaction;
use sea_orm::{ActiveModelTrait, Set};

use crate::db::repository::{file_repo, revision_repo};
use crate::errors::{AsterError, MapAsterErr, Result};
use crate::runtime::{PrimaryAppState, SharedRuntimeState};
use crate::services::{
    commit_effects::StorageCommitEffects,
    events::storage_change,
    ops::audit::{self, AuditContext},
    workspace::models::{FileInfo, FileVersion, FileVersionListQuery},
    workspace::storage::{self, WorkspaceResourceScope, WorkspaceStorageScope},
};
use aster_drive_model::entities::file_revision;

async fn load_revision_for_file<C: sea_orm::ConnectionTrait>(
    db: &C,
    file_id: i64,
    revision_id: i64,
) -> Result<file_revision::Model> {
    revision_repo::find_by_id_for_file(db, file_id, revision_id)
        .await?
        .ok_or_else(|| AsterError::record_not_found("version not found"))
}

fn resource_scope_from_file(
    file: &aster_drive_model::entities::file::Model,
) -> Result<WorkspaceResourceScope> {
    match file.team_id {
        Some(team_id) => Ok(WorkspaceResourceScope::Team { team_id }),
        None => Ok(WorkspaceResourceScope::Personal {
            user_id: file
                .owner_user_id
                .ok_or_else(|| AsterError::auth_forbidden("file has no personal owner"))?,
        }),
    }
}

async fn list_versions_in_scope(
    state: &impl SharedRuntimeState,
    scope: WorkspaceStorageScope,
    file_id: i64,
    query: FileVersionListQuery,
) -> Result<Vec<FileVersion>> {
    let access = crate::services::workspace::scope::authorize_workspace_on(
        state.writer_db(),
        scope,
        crate::services::workspace::scope::WorkspaceOperation::ReadMetadata,
        &crate::services::workspace::scope::WorkspaceAccessConstraints::default(),
        &state.forge_stores().clock,
    )
    .await?;
    list_authorized_versions(state, &access.into_resource_read(), file_id, query).await
}

/// Revision projection after the caller has verified its own product access context.
pub(crate) async fn list_authorized_versions(
    state: &impl SharedRuntimeState,
    access: &crate::services::workspace::scope::AuthorizedResourceRead,
    file_id: i64,
    query: FileVersionListQuery,
) -> Result<Vec<FileVersion>> {
    let file = file_repo::find_by_id(state.writer_db(), file_id).await?;
    access
        .file_on(state.writer_db(), &file, &state.forge_stores().clock)
        .await?;
    // A successful restore must be visible to the immediate follow-up history refresh.
    // Version history includes the authoritative current-head projection, so the reader, which
    // may lag by contract, is not an acceptable source for this read.
    let history = revision_repo::find_history_by_file_id(state.writer_db(), file_id).await?;
    revision_repo::find_page_by_file_id(
        state.writer_db(),
        file_id,
        query.limit(),
        query.after_sequence,
    )
    .await
    .map(|revisions| {
        revisions
            .into_iter()
            .map(|revision| {
                FileVersion::from_revision(file_id, history.current_revision_id, revision)
            })
            .collect()
    })
}

async fn restore_version_inner(
    state: &PrimaryAppState,
    scope: WorkspaceStorageScope,
    file: aster_drive_model::entities::file::Model,
    revision_id: i64,
) -> Result<aster_drive_model::entities::file::Model> {
    let (updated, _, target_blob_was_changed) = transaction::with_effects(
        state.writer_db(),
        StorageCommitEffects::new(state),
        async |txn, effects| {
            let result: Result<(aster_drive_model::entities::file::Model, i64, bool)> = async {
                let access = crate::services::workspace::scope::authorize_workspace_on(
                    txn,
                    scope,
                    crate::services::workspace::scope::WorkspaceOperation::Restore,
                    &crate::services::workspace::scope::WorkspaceAccessConstraints::default(),
                    &state.forge_stores.clock,
                )
                .await?;
                let now = access.now();
                access.file(&file).await?;
                let actor_username = storage::load_scope_actor_username(txn, scope).await?;
                let current = crate::services::files::lock::enforce_file_mutation_on(
                    txn,
                    &file,
                    &crate::services::files::lock::SubmittedLockCredentials::none(),
                    &state.forge_stores.clock,
                )
                .await?;
                if current.blob_id != file.blob_id {
                    return Err(crate::errors::precondition_failed_with_code(
                        crate::api::api_error_code::ApiErrorCode::FileModifiedDuringWrite,
                        "file changed while the version restore was being prepared",
                    ));
                }
                storage::lock_storage_usage(txn, scope).await?;
                let history = revision_repo::lock_history_by_file_id(txn, file.id).await?;
                let target = load_revision_for_file(txn, file.id, revision_id).await?;
                let target_blob_id = target.blob_id.ok_or_else(|| {
                    AsterError::record_not_found("version content has been purged")
                })?;
                let target_mime = target
                    .mime_type
                    .clone()
                    .unwrap_or_else(|| current.mime_type.clone());
                let target_blob_was_changed = target_blob_id != file.blob_id;

                storage::update_storage_used(txn, scope, target.logical_size).await?;
                file_repo::increment_blob_ref_count(txn, target_blob_id, now).await?;
                revision_repo::restore_user_properties(txn, file.id, target.id).await?;
                revision_repo::append(
                    txn,
                    file.id,
                    history.current_revision_id,
                    revision_repo::NewRevision {
                        blob_id: target_blob_id,
                        logical_size: target.logical_size,
                        mime_type: &target_mime,
                        content_sha256: target.content_sha256.as_deref(),
                        creator_user_id: Some(scope.actor_user_id()),
                        creator_display_name: &actor_username,
                        comment: Some("restored historical revision"),
                        reason: revision_repo::RevisionReason::Restore,
                        created_at: now,
                        etag: None,
                    },
                )
                .await
                .map_err(super::revision::map_append_error)?;

                let current_name = current.name.clone();
                let before_activity = current.clone();
                let mut active: aster_drive_model::entities::file::ActiveModel = current.into();
                active.blob_id = Set(target_blob_id);
                active.size = Set(target.logical_size);
                active.mime_type = Set(target_mime.clone());
                let classification =
                    aster_forge_file_classification::classify_file(&current_name, &target_mime);
                active.extension = Set(classification.extension);
                active.compound_extension = Set(classification.compound_extension);
                active.file_category = Set(classification.category);
                active.updated_at = Set(now);
                let mut updated = active
                    .update(txn)
                    .await
                    .map_aster_err(AsterError::database_operation)?;
                let activity = crate::services::workspace::activity::ActivityContext::actor(
                    txn,
                    scope.actor_user_id(),
                    crate::services::workspace::activity::ActivitySource::Rest,
                    now,
                )
                .await?;
                crate::services::workspace::activity::file_changed(
                    txn,
                    &activity,
                    &before_activity,
                    &mut updated,
                    aster_drive_model::types::AuditAction::FileVersionRestore,
                )
                .await?;
                Ok((updated, target.logical_size, target_blob_was_changed))
            }
            .await;
            let (updated, restored_size, target_blob_was_changed) = result?;
            effects.publish_storage_change(
                storage_change::StorageChangeEvent::new(
                    storage_change::StorageChangeKind::FileVersionRestored,
                    scope,
                    vec![updated.id],
                    vec![],
                    vec![updated.folder_id],
                )
                .with_storage_delta(restored_size),
            );
            Ok::<_, AsterError>((updated, restored_size, target_blob_was_changed))
        },
    )
    .await?;

    if target_blob_was_changed {
        let current_blob = file_repo::find_blob_by_id(state.writer_db(), file.blob_id).await?;
        if let Err(error) =
            crate::services::media::processing::delete_thumbnail(state, &current_blob).await
        {
            tracing::warn!(
                blob_id = current_blob.id,
                %error,
                "failed to delete thumbnail after revision restore"
            );
        }
    }

    Ok(updated)
}

async fn delete_version_inner(
    state: &PrimaryAppState,
    scope: WorkspaceStorageScope,
    file: &aster_drive_model::entities::file::Model,
    revision_id: i64,
) -> Result<()> {
    transaction::with_effects(
        state.writer_db(),
        StorageCommitEffects::new(state),
        async |txn, effects| {
            let result: Result<(i64, i64)> = async {
                storage::lock_storage_usage(txn, scope).await?;
                let history = revision_repo::lock_history_by_file_id(txn, file.id).await?;
                if history.current_revision_id == Some(revision_id) {
                    return Err(AsterError::validation_error(
                        "the current file revision cannot be deleted",
                    ));
                }
                let revision = load_revision_for_file(txn, file.id, revision_id).await?;
                let blob_id = revision.blob_id.ok_or_else(|| {
                    AsterError::record_not_found("version content has been purged")
                })?;
                let reclaimed_bytes = revision.logical_size;
                revision_repo::tombstone(txn, revision).await?;
                crate::services::files::file::report_claimed_blob_decrements(
                    &file_repo::decrement_blob_ref_counts_by(
                        txn,
                        &[(blob_id, 1)],
                        state.forge_stores.clock.now_unlocked(
                            aster_forge_db::clock::WaitBound::RowLocksOf(
                                "a workspace mutation transaction",
                            ),
                        )?,
                    )
                    .await?,
                    "revision retirement",
                );
                if reclaimed_bytes != 0 {
                    storage::update_storage_used(txn, scope, -reclaimed_bytes).await?;
                }
                Ok((blob_id, reclaimed_bytes))
            }
            .await;
            let (blob_id, reclaimed_bytes) = result?;
            effects.publish_storage_change(
                storage_change::StorageChangeEvent::new(
                    storage_change::StorageChangeKind::FileVersionDeleted,
                    scope,
                    vec![file.id],
                    vec![],
                    vec![file.folder_id],
                )
                .with_storage_delta(-reclaimed_bytes),
            );
            effects.cleanup_blobs_after_commit([blob_id]);
            Ok::<_, AsterError>(())
        },
    )
    .await
}

async fn restore_version_in_scope(
    state: &PrimaryAppState,
    scope: WorkspaceStorageScope,
    file_id: i64,
    version_id: i64,
) -> Result<aster_drive_model::entities::file::Model> {
    let file = storage::verify_file_access(state, scope, file_id).await?;
    crate::services::workspace::scope::authorize_workspace_on(
        state.writer_db(),
        scope,
        crate::services::workspace::scope::WorkspaceOperation::ManageWorkspace,
        &crate::services::workspace::scope::WorkspaceAccessConstraints::default(),
        &state.forge_stores.clock,
    )
    .await?;
    let restored = restore_version_inner(state, scope, file, version_id).await?;
    cleanup_excess(state, file_id).await?;
    Ok(restored)
}

async fn delete_version_in_scope(
    state: &PrimaryAppState,
    scope: WorkspaceStorageScope,
    file_id: i64,
    version_id: i64,
) -> Result<()> {
    let file = storage::verify_file_access(state, scope, file_id).await?;
    crate::services::workspace::scope::authorize_workspace_on(
        state.writer_db(),
        scope,
        crate::services::workspace::scope::WorkspaceOperation::ManageWorkspace,
        &crate::services::workspace::scope::WorkspaceAccessConstraints::default(),
        &state.forge_stores.clock,
    )
    .await?;
    delete_version_inner(state, scope, &file, version_id).await
}

/// List a file's version history in the caller's personal scope.
pub async fn list_versions(
    state: &impl SharedRuntimeState,
    file_id: i64,
    user_id: i64,
    query: FileVersionListQuery,
) -> Result<Vec<FileVersion>> {
    list_versions_in_scope(
        state,
        WorkspaceStorageScope::Personal { user_id },
        file_id,
        query,
    )
    .await
}

/// List a file's version history in a team scope; `user_id` is the acting member.
pub async fn list_versions_for_team(
    state: &impl SharedRuntimeState,
    team_id: i64,
    file_id: i64,
    user_id: i64,
    query: FileVersionListQuery,
) -> Result<Vec<FileVersion>> {
    list_versions_in_scope(
        state,
        WorkspaceStorageScope::Team {
            team_id,
            actor_user_id: user_id,
        },
        file_id,
        query,
    )
    .await
}

/// Restore a historical version as the file's new current head, returning the updated file.
pub async fn restore_version(
    state: &PrimaryAppState,
    file_id: i64,
    version_id: i64,
    user_id: i64,
) -> Result<FileInfo> {
    restore_version_in_scope(
        state,
        WorkspaceStorageScope::Personal { user_id },
        file_id,
        version_id,
    )
    .await
    .map(FileInfo::from)
}

/// Restore a historical version in the caller's personal scope and record a file-version audit entry.
pub async fn restore_version_with_audit(
    state: &PrimaryAppState,
    file_id: i64,
    version_id: i64,
    user_id: i64,
    audit_ctx: &AuditContext,
) -> Result<FileInfo> {
    let file = restore_version(state, file_id, version_id, user_id).await?;
    audit::log_with_details(
        state,
        audit_ctx,
        audit::AuditAction::FileVersionRestore,
        crate::services::ops::audit::AuditEntityType::File,
        Some(file.id),
        Some(&file.name),
        || audit::details(audit::FileVersionAuditDetails { version_id }),
    )
    .await;
    Ok(file)
}

/// Restore a historical version in a team scope; `user_id` is the acting member.
pub async fn restore_version_for_team(
    state: &PrimaryAppState,
    team_id: i64,
    file_id: i64,
    version_id: i64,
    user_id: i64,
) -> Result<FileInfo> {
    restore_version_in_scope(
        state,
        WorkspaceStorageScope::Team {
            team_id,
            actor_user_id: user_id,
        },
        file_id,
        version_id,
    )
    .await
    .map(FileInfo::from)
}

/// Restore a historical version in a team scope and record a file-version audit entry.
pub async fn restore_version_for_team_with_audit(
    state: &PrimaryAppState,
    team_id: i64,
    file_id: i64,
    version_id: i64,
    user_id: i64,
    audit_ctx: &AuditContext,
) -> Result<FileInfo> {
    let file = restore_version_for_team(state, team_id, file_id, version_id, user_id).await?;
    audit::log_with_details(
        state,
        audit_ctx,
        audit::AuditAction::FileVersionRestore,
        crate::services::ops::audit::AuditEntityType::File,
        Some(file.id),
        Some(&file.name),
        || audit::details(audit::FileVersionAuditDetails { version_id }),
    )
    .await;
    Ok(file)
}

/// Delete a historical (non-current) version of a file in the caller's personal scope.
pub async fn delete_version(
    state: &PrimaryAppState,
    file_id: i64,
    version_id: i64,
    user_id: i64,
) -> Result<()> {
    delete_version_in_scope(
        state,
        WorkspaceStorageScope::Personal { user_id },
        file_id,
        version_id,
    )
    .await
}

/// Delete a historical version in the caller's personal scope and record a file-version audit entry.
pub async fn delete_version_with_audit(
    state: &PrimaryAppState,
    file_id: i64,
    version_id: i64,
    user_id: i64,
    audit_ctx: &AuditContext,
) -> Result<()> {
    let file =
        storage::verify_file_access(state, WorkspaceStorageScope::Personal { user_id }, file_id)
            .await?;
    load_revision_for_file(state.writer_db(), file_id, version_id).await?;
    delete_version(state, file_id, version_id, user_id).await?;
    audit_version_delete(state, audit_ctx, &file, version_id).await;
    Ok(())
}

/// Delete a historical version in a team scope; `user_id` is the acting member.
pub async fn delete_version_for_team(
    state: &PrimaryAppState,
    team_id: i64,
    file_id: i64,
    version_id: i64,
    user_id: i64,
) -> Result<()> {
    delete_version_in_scope(
        state,
        WorkspaceStorageScope::Team {
            team_id,
            actor_user_id: user_id,
        },
        file_id,
        version_id,
    )
    .await
}

/// Delete a historical version in a team scope and record a file-version audit entry.
pub async fn delete_version_for_team_with_audit(
    state: &PrimaryAppState,
    team_id: i64,
    file_id: i64,
    version_id: i64,
    user_id: i64,
    audit_ctx: &AuditContext,
) -> Result<()> {
    let scope = WorkspaceStorageScope::Team {
        team_id,
        actor_user_id: user_id,
    };
    let file = storage::verify_file_access(state, scope, file_id).await?;
    load_revision_for_file(state.writer_db(), file_id, version_id).await?;
    delete_version_for_team(state, team_id, file_id, version_id, user_id).await?;
    audit_version_delete(state, audit_ctx, &file, version_id).await;
    Ok(())
}

async fn audit_version_delete(
    state: &PrimaryAppState,
    audit_ctx: &AuditContext,
    file: &aster_drive_model::entities::file::Model,
    version_id: i64,
) {
    audit::log_with_details(
        state,
        audit_ctx,
        audit::AuditAction::FileVersionDelete,
        crate::services::ops::audit::AuditEntityType::File,
        Some(file.id),
        Some(&file.name),
        || audit::details(audit::FileVersionAuditDetails { version_id }),
    )
    .await;
}

/// Trim a file's history down to the configured retention limit, one revision per
/// transaction, reclaiming blob references and storage usage. Each deleted revision
/// publishes a storage-change event.
pub async fn cleanup_excess(state: &PrimaryAppState, file_id: i64) -> Result<()> {
    let file = file_repo::find_by_id(state.writer_db(), file_id).await?;
    let scope = resource_scope_from_file(&file)?;
    let max_history = get_max_versions(state);
    let max_total = max_history.saturating_add(1);
    // One revision per transaction keeps each write short; every retirement
    // publishes its own event and releases its blob once it commits.
    loop {
        let retired = transaction::with_effects(
            state.writer_db(),
            StorageCommitEffects::new(state),
            async |txn, effects| {
                storage::lock_storage_usage_for_resource_scope(txn, scope).await?;
                revision_repo::lock_history_by_file_id(txn, file_id).await?;
                if revision_repo::count_by_file_id(txn, file_id).await? <= max_total {
                    return Ok::<bool, AsterError>(false);
                }
                let Some(oldest) = revision_repo::find_oldest_non_current(txn, file_id).await?
                else {
                    return Ok(false);
                };
                let blob_id = oldest.blob_id.ok_or_else(|| {
                    AsterError::internal_error("active historical revision has no blob")
                })?;
                let size = oldest.logical_size;
                revision_repo::tombstone(txn, oldest).await?;
                crate::services::files::file::report_claimed_blob_decrements(
                    &file_repo::decrement_blob_ref_counts_by(
                        txn,
                        &[(blob_id, 1)],
                        state.forge_stores.clock.now_unlocked(
                            aster_forge_db::clock::WaitBound::RowLocksOf(
                                "a workspace mutation transaction",
                            ),
                        )?,
                    )
                    .await?,
                    "revision retirement",
                );
                if size != 0 {
                    storage::update_storage_used_for_resource_scope(txn, scope, -size).await?;
                }
                effects.publish_storage_change(
                    storage_change::StorageChangeEvent::new_for_resource_scope(
                        storage_change::StorageChangeKind::FileVersionDeleted,
                        scope,
                        vec![file_id],
                        vec![],
                        vec![file.folder_id],
                    )
                    .with_storage_delta(-size),
                );
                effects.cleanup_blobs_after_commit([blob_id]);
                Ok::<_, AsterError>(true)
            },
        )
        .await?;
        if !retired {
            break;
        }
    }
    Ok(())
}

fn get_max_versions(state: &PrimaryAppState) -> u64 {
    state
        .runtime_config
        .get_u64("max_versions_per_file")
        .unwrap_or_else(|| {
            if let Some(raw) = state.runtime_config().get("max_versions_per_file") {
                tracing::warn!("invalid max_versions_per_file value '{}', using 10", raw);
            }
            10
        })
}
