//! One batch of the account purge Forge's task runs after an administrator
//! deletes an account: personal files in bounded batches, then personal
//! folders, then upload sessions, locks and finally the profile row with its
//! avatar cleanup recorded as a commit effect.

use aster_drive_model::types::{EntityType, LockWorkspaceType};
use aster_forge_auth::accounts::DeletedAccount;
use aster_forge_auth::flows::PurgeStep;
use aster_forge_db::transaction::TransactionRef;

use crate::db::repository::{
    account_profile_repo, file_repo, folder_repo, property_repo, upload_session_repo,
};
use crate::errors::{AsterError, Result};
use crate::services::commit_effects::StorageCommitEffects;
use crate::services::events::storage_change::{StorageChangeEvent, StorageChangeKind};
use crate::services::files::file::{PurgeUsageAccount, purge_files_on};
use crate::services::files::lock;
use crate::services::files::trash::coordination::PurgeGuard;
use crate::services::workspace::scope::WorkspaceResourceScope;

/// Files (and folders) removed per purge transaction; every batch answers
/// `More` only after deleting rows, so a large account drains in bounded work.
const PURGE_BATCH_SIZE: u64 = 100;

/// Runs one purge batch for `account` inside `txn`: deletes the next bounded
/// piece of content and records its post-commit effects in `effects`.
pub(crate) async fn purge_deleted_in(
    txn: TransactionRef<'_>,
    task_queue: &aster_forge_tasks::TaskQueue,
    account: &DeletedAccount,
    effects: &mut StorageCommitEffects,
) -> Result<PurgeStep> {
    let account_id = account.id().get();
    let scope = WorkspaceResourceScope::Personal {
        user_id: account_id,
    };
    // Keep the same product lock order as every personal workspace mutation:
    // workspace namespace first, then the profile row.
    PurgeGuard::Maintenance
        .enforce_on(&txn, scope, task_queue)
        .await?;
    account_profile_repo::lock_for_purge(&txn, account_id).await?;

    let files =
        file_repo::find_all_by_user_paginated(&txn, account_id, None, PURGE_BATCH_SIZE).await?;
    if !files.is_empty() {
        let parent_ids: Vec<Option<i64>> = files.iter().map(|file| file.folder_id).collect();
        let summary =
            purge_files_on(&txn, effects, scope, files, PurgeUsageAccount::Deleted).await?;
        if summary.purged == 0 {
            return Err(AsterError::internal_error(
                "account purge file batch removed no rows",
            ));
        }
        effects.publish_storage_change(
            StorageChangeEvent::new_for_resource_scope(
                StorageChangeKind::FilePurged,
                scope,
                summary.file_ids.clone(),
                vec![],
                parent_ids,
            )
            .with_storage_delta(summary.freed_bytes.saturating_neg()),
        );
        tracing::info!(
            account_id,
            files = summary.purged,
            freed_bytes = summary.freed_bytes,
            "account purge batch removed files"
        );
        return Ok(PurgeStep::More);
    }

    let folders =
        folder_repo::find_all_by_user_paginated(&txn, account_id, None, PURGE_BATCH_SIZE).await?;
    if !folders.is_empty() {
        let parent_ids: Vec<Option<i64>> = folders.iter().map(|folder| folder.parent_id).collect();
        let folder_ids: Vec<i64> = folders.into_iter().map(|folder| folder.id).collect();
        property_repo::delete_all_for_entities(&txn, EntityType::Folder, &folder_ids).await?;
        folder_repo::delete_many(&txn, &folder_ids).await?;
        effects
            .shared()
            .invalidate_folder_path_chains(folder_ids.clone());
        effects.publish_storage_change(StorageChangeEvent::new_for_resource_scope(
            StorageChangeKind::FolderPurged,
            scope,
            vec![],
            folder_ids.clone(),
            parent_ids,
        ));
        tracing::info!(
            account_id,
            folders = folder_ids.len(),
            "account purge batch removed folders"
        );
        return Ok(PurgeStep::More);
    }

    let sessions = upload_session_repo::lock_all_by_user(&txn, account_id).await?;
    if !sessions.is_empty() {
        let ids: Vec<String> = sessions.iter().map(|session| session.id.clone()).collect();
        let removed = upload_session_repo::delete_by_ids(&txn, &ids).await?;
        effects.cleanup_detached_upload_sessions(sessions);
        tracing::info!(
            account_id,
            upload_sessions = removed,
            "account purge batch removed upload sessions"
        );
        return Ok(PurgeStep::More);
    }

    let locks = lock::delete_all_held_by_on(&txn, account_id, effects.clock()).await?;
    let namespaces =
        lock::delete_workspace_namespace_on(&txn, LockWorkspaceType::Personal, account_id).await?;
    let profile_deleted =
        if let Some(profile) = account_profile_repo::lock_for_purge(&txn, account_id).await? {
            // The avatar objects leave only after this batch commits.
            effects.cleanup_avatar_upload(profile);
            account_profile_repo::delete_by_id(&txn, account_id).await?;
            true
        } else {
            false
        };
    tracing::info!(
        account_id,
        locks,
        namespaces,
        profile_deleted,
        "account purge finished the deleted account's remaining rows"
    );
    Ok(PurgeStep::Done)
}
