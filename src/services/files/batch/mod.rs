//! 批量操作服务聚合入口。

mod copy;
mod delete;
mod movement;
mod shared;

use serde::Serialize;
#[cfg(all(debug_assertions, feature = "openapi"))]
use utoipa::ToSchema;

use crate::errors::{AsterError, Result};
use crate::runtime::PrimaryAppState;
use crate::services::ops::audit::{self, AuditContext};
use crate::services::workspace::storage::WorkspaceStorageScope;

pub use copy::{batch_copy, batch_copy_team};
pub use delete::{batch_delete, batch_delete_team};
pub use movement::{batch_move, batch_move_team};
pub use shared::validate_batch_ids;

pub(crate) use shared::{
    NormalizedSelection, load_normalized_selection_in_scope, reserve_unique_name,
};

/// 单次批量操作最大条目数
pub const MAX_BATCH_ITEMS: usize = 1000;

/// Aggregate outcome of a batch operation across files and folders.
#[derive(Serialize)]
#[cfg_attr(all(debug_assertions, feature = "openapi"), derive(ToSchema))]
pub struct BatchResult {
    /// Number of items processed successfully.
    pub succeeded: u32,
    /// Number of items that failed; equals `errors.len()`.
    pub failed: u32,
    /// Per-item failure details, in submission order.
    pub errors: Vec<BatchItemError>,
}

/// Failure detail for a single item rejected inside a batch operation.
#[derive(Serialize)]
#[cfg_attr(all(debug_assertions, feature = "openapi"), derive(ToSchema))]
pub struct BatchItemError {
    /// Kind of the failed item, e.g. `file` or `folder`.
    pub entity_type: String,
    /// Id of the failed item within its entity table.
    pub entity_id: i64,
    /// Human-readable reason the item was rejected.
    pub error: String,
}

impl BatchResult {
    pub(super) fn new() -> Self {
        Self {
            succeeded: 0,
            failed: 0,
            errors: vec![],
        }
    }

    pub(super) fn record_success(&mut self) {
        self.succeeded += 1;
    }

    pub(super) fn record_failure(&mut self, entity_type: &str, entity_id: i64, error: String) {
        self.failed += 1;
        self.errors.push(BatchItemError {
            entity_type: entity_type.to_string(),
            entity_id,
            error,
        });
    }
}

pub(crate) async fn batch_delete_in_scope_with_audit(
    state: &PrimaryAppState,
    scope: WorkspaceStorageScope,
    file_ids: &[i64],
    folder_ids: &[i64],
    audit_ctx: &AuditContext,
) -> Result<BatchResult> {
    validate_batch_ids(file_ids, folder_ids)?;
    let activity = crate::services::workspace::activity::ActivityContext::actor(
        state.writer_db(),
        scope.actor_user_id(),
        crate::services::workspace::activity::ActivitySource::Rest,
        state
            .forge_stores
            .clock
            .now_unlocked(aster_forge_db::clock::WaitBound::RowLocksOf(
                "a workspace mutation transaction",
            ))?,
    )
    .await?;
    let result =
        delete::batch_delete_in_scope(state, scope, file_ids, folder_ids, Some(&activity)).await?;
    audit::log_with_details(
        state,
        audit_ctx,
        audit::AuditAction::BatchDelete,
        audit::AuditEntityType::Batch,
        None,
        None,
        || {
            audit::details(audit::BatchDeleteDetails {
                workspace_activity_operation_id: &activity.operation_id,
                file_ids,
                folder_ids,
                succeeded: result.succeeded,
                failed: result.failed,
            })
        },
    )
    .await;
    Ok(result)
}

pub(crate) async fn batch_move_in_scope_with_audit(
    state: &PrimaryAppState,
    scope: WorkspaceStorageScope,
    file_ids: &[i64],
    folder_ids: &[i64],
    target_folder_id: Option<i64>,
    audit_ctx: &AuditContext,
) -> Result<BatchResult> {
    validate_batch_ids(file_ids, folder_ids)?;
    let result =
        movement::batch_move_in_scope(state, scope, file_ids, folder_ids, target_folder_id).await?;
    audit::log_with_details(
        state,
        audit_ctx,
        audit::AuditAction::BatchMove,
        audit::AuditEntityType::Batch,
        None,
        None,
        || {
            audit::details(audit::BatchTransferDetails {
                file_ids,
                folder_ids,
                target_folder_id,
                succeeded: result.succeeded,
                failed: result.failed,
            })
        },
    )
    .await;
    Ok(result)
}

pub(crate) async fn batch_copy_in_scope_with_audit(
    state: &PrimaryAppState,
    scope: WorkspaceStorageScope,
    file_ids: &[i64],
    folder_ids: &[i64],
    target_folder_id: Option<i64>,
    audit_ctx: &AuditContext,
) -> Result<BatchResult> {
    validate_batch_ids(file_ids, folder_ids)?;
    let result =
        copy::batch_copy_in_scope(state, scope, file_ids, folder_ids, target_folder_id).await?;
    audit::log_with_details(
        state,
        audit_ctx,
        audit::AuditAction::BatchCopy,
        audit::AuditEntityType::Batch,
        None,
        None,
        || {
            audit::details(audit::BatchTransferDetails {
                file_ids,
                folder_ids,
                target_folder_id,
                succeeded: result.succeeded,
                failed: result.failed,
            })
        },
    )
    .await;
    Ok(result)
}

pub(crate) async fn batch_copy_between_scopes_with_audit(
    state: &PrimaryAppState,
    source_scope: WorkspaceStorageScope,
    dest_scope: WorkspaceStorageScope,
    file_ids: &[i64],
    folder_ids: &[i64],
    target_folder_id: Option<i64>,
    audit_ctx: &AuditContext,
) -> Result<BatchResult> {
    validate_batch_ids(file_ids, folder_ids)?;
    ensure_cross_workspace_transfer(source_scope, dest_scope)?;
    let result = copy::batch_copy_between_scopes(
        state,
        source_scope,
        dest_scope,
        file_ids,
        folder_ids,
        target_folder_id,
    )
    .await?;
    audit::log_with_details(
        state,
        audit_ctx,
        audit::AuditAction::BatchCopy,
        audit::AuditEntityType::Batch,
        None,
        None,
        || {
            audit::details(audit::WorkspaceTransferCopyDetails {
                source_workspace: scope_details(source_scope),
                destination_workspace: scope_details(dest_scope),
                file_ids,
                folder_ids,
                target_folder_id,
                succeeded: result.succeeded,
                failed: result.failed,
            })
        },
    )
    .await;
    Ok(result)
}

pub(crate) async fn batch_move_between_scopes_with_audit(
    state: &PrimaryAppState,
    source_scope: WorkspaceStorageScope,
    dest_scope: WorkspaceStorageScope,
    file_ids: &[i64],
    folder_ids: &[i64],
    target_folder_id: Option<i64>,
    audit_ctx: &AuditContext,
) -> Result<BatchResult> {
    validate_batch_ids(file_ids, folder_ids)?;
    ensure_cross_workspace_transfer(source_scope, dest_scope)?;

    let selection =
        load_normalized_selection_in_scope(state, source_scope, file_ids, folder_ids).await?;
    let mut preflight = BatchResult::new();
    let mut locked_files = std::collections::HashSet::new();
    let mut locked_folders = std::collections::HashSet::new();
    for &id in file_ids {
        if let Some(file) = selection.file_map.get(&id)
            && crate::services::files::lock::enforce_file_mutation(
                state.writer_db(),
                file,
                &crate::services::files::lock::SubmittedLockCredentials::none(),
                &state.forge_stores.clock,
            )
            .await
            .is_err()
        {
            locked_files.insert(id);
        }
    }
    for &id in folder_ids {
        if let Some(folder) = selection.folder_map.get(&id)
            && crate::services::files::lock::enforce_folder_mutation(
                state.writer_db(),
                folder,
                aster_drive_model::types::LockDepth::Infinity,
                &crate::services::files::lock::SubmittedLockCredentials::none(),
                &state.forge_stores.clock,
            )
            .await
            .is_err()
        {
            locked_folders.insert(id);
        }
    }
    let has_locked_resource = !locked_files.is_empty() || !locked_folders.is_empty();
    if has_locked_resource {
        for &id in file_ids {
            let detail = if locked_files.contains(&id) {
                "file is locked"
            } else {
                "move aborted because the selection contains a locked resource"
            };
            preflight.record_failure("file", id, AsterError::resource_locked(detail).to_string());
        }
        for &id in folder_ids {
            let detail = if locked_folders.contains(&id) {
                "folder is locked"
            } else {
                "move aborted because the selection contains a locked resource"
            };
            preflight.record_failure(
                "folder",
                id,
                AsterError::resource_locked(detail).to_string(),
            );
        }
    }
    let result = if preflight.failed > 0 {
        preflight
    } else {
        copy::batch_transfer_between_scopes(
            state,
            source_scope,
            dest_scope,
            file_ids,
            folder_ids,
            target_folder_id,
            copy::BatchTransferMode::Move,
        )
        .await?
    };

    audit::log_with_details(
        state,
        audit_ctx,
        audit::AuditAction::BatchMove,
        audit::AuditEntityType::Batch,
        None,
        None,
        || {
            audit::details(audit::WorkspaceTransferMoveDetails {
                source_workspace: scope_details(source_scope),
                destination_workspace: scope_details(dest_scope),
                file_ids,
                folder_ids,
                target_folder_id,
                succeeded: result.succeeded,
                failed: result.failed,
            })
        },
    )
    .await;
    Ok(result)
}

fn same_workspace(left: WorkspaceStorageScope, right: WorkspaceStorageScope) -> bool {
    match (left, right) {
        (WorkspaceStorageScope::Personal { .. }, WorkspaceStorageScope::Personal { .. }) => true,
        (
            WorkspaceStorageScope::Team { team_id: left, .. },
            WorkspaceStorageScope::Team { team_id: right, .. },
        ) => left == right,
        _ => false,
    }
}

fn ensure_cross_workspace_transfer(
    source_scope: WorkspaceStorageScope,
    dest_scope: WorkspaceStorageScope,
) -> Result<()> {
    if same_workspace(source_scope, dest_scope) {
        return Err(AsterError::validation_error(
            "workspace transfer requires different source and destination workspaces",
        ));
    }
    Ok(())
}

fn scope_details(scope: WorkspaceStorageScope) -> audit::WorkspaceTransferScopeDetails {
    match scope {
        WorkspaceStorageScope::Personal { .. } => audit::WorkspaceTransferScopeDetails {
            kind: "personal",
            team_id: None,
        },
        WorkspaceStorageScope::Team { team_id, .. } => audit::WorkspaceTransferScopeDetails {
            kind: "team",
            team_id: Some(team_id),
        },
    }
}
