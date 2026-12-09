//! The last step of a collection that moved node by node (AsterDrive#854).
//!
//! While members move, the source folder and the folder this MOVE created for it both exist, because
//! some members may have to stay. Once the source is empty its row takes the place of the created
//! one, so everything that refers to the folder keeps working. What was attached to the created
//! folder meanwhile (members, shares, upload sessions, WebDAV account roots, properties, locks at
//! its URL) moves to the kept row, and the created row is removed. An icon or a storage policy set
//! on the created folder is dropped: the kept folder has its own. A MOVE that fails partway never
//! gets here and leaves both folders.

use aster_drive_model::entities::folder as folder_entity;
use aster_drive_model::types::{AuditAction, EntityType, LockDepth};
use aster_forge_db::lock::Locked;
use aster_forge_db::transaction;
use aster_forge_webdav::{DavPath, FsError};
use chrono::{DateTime, Utc};
use sea_orm::{ActiveModelTrait, ConnectionTrait, Set};

use crate::db::repository::{
    file_repo, folder_repo, property_repo, share_repo, upload_session_repo, webdav_account_repo,
};
use crate::errors::{AsterError, Result as AsterResult};
use crate::services::files::lock::LockRoot;
use crate::services::workspace::activity::{self, ActivitySource};
use crate::services::workspace::scope::{WorkspaceOperation, authorize_workspace_on};
use crate::services::{commit_effects::StorageCommitEffects, events::storage_change};

use super::super::{
    AsterDavFs, AsterDavMutationError, DavMutationConditions, ResolvedNode, lock,
    map_product_mutation_error, path_resolver, revalidate_http_conditions,
};
use super::safety::has_members;

/// A folder that a node-by-node MOVE created for one source folder.
#[derive(Debug)]
pub(crate) struct CreatedCollection {
    pub(crate) source_id: i64,
    pub(crate) folder_id: i64,
    /// Where it was created.
    pub(crate) path: DavPath,
}

/// Whether the source row took the place of the created one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum KeptRow {
    Yes,
    /// Nothing was written; the empty source folder goes to the trash instead.
    No,
}

/// Why the row was not kept.
enum KeepAttempt {
    /// The created folder is gone, moved, or protected by a lock this request may not use.
    NotPossible,
    Failed(AsterDavMutationError),
}

impl From<AsterDavMutationError> for KeepAttempt {
    fn from(error: AsterDavMutationError) -> Self {
        Self::Failed(error)
    }
}

impl From<aster_forge_db::DbError> for KeepAttempt {
    fn from(error: aster_forge_db::DbError) -> Self {
        Self::Failed(error.into())
    }
}

impl std::fmt::Display for KeepAttempt {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotPossible => formatter.write_str("the moved folder cannot keep its row"),
            Self::Failed(error) => error.fmt(formatter),
        }
    }
}

/// A lock on the created folder, such as that of a background task or of another user, leaves that
/// folder as it is.
fn not_possible_if_locked(checked: Result<(), AsterDavMutationError>) -> Result<(), KeepAttempt> {
    match checked {
        Ok(()) => Ok(()),
        Err(AsterDavMutationError::Locked(_)) => Err(KeepAttempt::NotPossible),
        Err(error) => Err(KeepAttempt::Failed(error)),
    }
}

async fn lock_folder<C: transaction::InTransaction>(
    txn: &C,
    folder_id: i64,
) -> Result<Locked<'_, folder_entity::Model>, KeepAttempt> {
    folder_repo::lock_by_id(txn, folder_id)
        .await
        .map_err(|error| match error {
            AsterError::FolderNotFound(_) => KeepAttempt::NotPossible,
            error => map_product_mutation_error(error).into(),
        })
}

impl AsterDavFs {
    /// The id of the folder at `path`, read from the writer.
    pub(crate) async fn folder_id_for_write(&self, path: &DavPath) -> Option<i64> {
        match path_resolver::resolve_path_in_scope(
            self.state.writer_db(),
            self.scope,
            path,
            self.root_folder_id,
        )
        .await
        {
            Ok(ResolvedNode::Folder(folder)) => Some(folder.id),
            _ => None,
        }
    }

    /// Puts the emptied source folder in the place of `created`, in one commit. The source must be
    /// empty (409), and its locks and its parent's are checked, as when it is deleted.
    pub(crate) async fn keep_moved_row(
        &self,
        source: &DavPath,
        created: &CreatedCollection,
        conditions: DavMutationConditions<'_>,
    ) -> Result<KeptRow, AsterDavMutationError> {
        let attempt = transaction::with_effects(
            self.state.writer_db(),
            StorageCommitEffects::new(&self.state),
            async |txn, effects| {
                let mut lock_mutation = lock::WebDavLockMutation::begin(
                    txn,
                    self.scope,
                    self.root_folder_id,
                    &self.state.forge_stores.clock,
                )
                .await?;
                // Creating a share or an upload session locks the folder row, then its owner's row
                // through the foreign key, without the namespace. So the two folder rows come
                // before the authority rows, and before the first plain read, which fixes the
                // MySQL snapshot. The created folder has the higher id.
                let kept = lock_folder(txn, created.source_id).await?;
                let temporary = lock_folder(txn, created.folder_id).await?;
                for operation in [WorkspaceOperation::Delete, WorkspaceOperation::Move] {
                    authorize_workspace_on(
                        txn,
                        self.scope,
                        operation,
                        &self.access_constraints,
                        &self.state.forge_stores.clock,
                    )
                    .await
                    .map_err(map_product_mutation_error)?;
                }
                let credentials = conditions.lock_credentials();
                if self.folder_at(txn, source).await? != Some(kept.id)
                    || self.folder_at(txn, &created.path).await? != Some(temporary.id)
                {
                    return Err(KeepAttempt::NotPossible);
                }
                let mut lock_paths = [source, &created.path];
                lock_paths.sort_by(|left, right| left.as_str().cmp(right.as_str()));
                for path in lock_paths {
                    lock_mutation.lock_ancestor_entities(path).await?;
                }
                let (Some(kept_chain), Some(temporary_chain)) = (
                    lock_mutation.target(source).await?,
                    lock_mutation.target(&created.path).await?,
                ) else {
                    return Err(KeepAttempt::NotPossible);
                };
                let now = lock_mutation
                    .load_locks(&self.state.forge_stores.clock)
                    .await?;
                lock_mutation
                    .ensure_chain_unlocked(&credentials, &kept_chain, LockDepth::Infinity)
                    .await?;
                lock_mutation
                    .ensure_parent_unlocked(&credentials, source)
                    .await?;
                // Decided under the namespace row, which every new member takes first.
                if has_members(txn, self.scope, kept.id).await? {
                    return Err(AsterDavMutationError::Conflict.into());
                }
                revalidate_http_conditions(
                    txn,
                    self.scope,
                    self.root_folder_id,
                    source,
                    &conditions,
                )
                .await?;
                not_possible_if_locked(
                    lock_mutation
                        .ensure_chain_unlocked(&credentials, &temporary_chain, LockDepth::Infinity)
                        .await,
                )?;
                not_possible_if_locked(
                    lock_mutation
                        .ensure_parent_unlocked(&credentials, &created.path)
                        .await,
                )?;

                // A lock does not move with its resource; one at the destination URL stays there
                // (RFC 4918 §7.6). Removing the created row would cascade to its locks, so they
                // are rebound first.
                lock_mutation.delete_locks_rooted_in(&kept_chain).await?;
                lock_mutation
                    .rebind_locks_rooted_at(
                        &temporary_chain,
                        LockRoot::Folder { folder_id: kept.id },
                        &created.path,
                    )
                    .await?;
                lock_mutation.finish().await?;
                self.replace_folder_row(txn, effects, &kept, &temporary, now)
                    .await
                    .map_err(map_product_mutation_error)?;
                Ok::<_, KeepAttempt>(())
            },
        )
        .await;
        match attempt {
            Ok(()) => Ok(KeptRow::Yes),
            Err(KeepAttempt::NotPossible) => Ok(KeptRow::No),
            Err(KeepAttempt::Failed(error)) => Err(error),
        }
    }

    /// The id of the live folder at `path`.
    async fn folder_at<C: ConnectionTrait>(
        &self,
        txn: &C,
        path: &DavPath,
    ) -> Result<Option<i64>, AsterDavMutationError> {
        match path_resolver::resolve_path_in_scope(txn, self.scope, path, self.root_folder_id).await
        {
            Ok(ResolvedNode::Folder(folder)) => Ok(Some(folder.id)),
            Ok(ResolvedNode::File(_) | ResolvedNode::Root) | Err(FsError::NotFound) => Ok(None),
            Err(error) => Err(AsterDavMutationError::FileSystem(error)),
        }
    }

    /// Moves everything attached to `temporary` to `kept`, removes `temporary` and gives `kept` its
    /// parent and name.
    async fn replace_folder_row<C: transaction::InTransaction>(
        &self,
        txn: &C,
        effects: &mut StorageCommitEffects,
        kept: &Locked<'_, folder_entity::Model>,
        temporary: &Locked<'_, folder_entity::Model>,
        now: DateTime<Utc>,
    ) -> AsterResult<()> {
        let share_tokens = share_repo::rebind_folder(txn, temporary, kept).await?;
        upload_session_repo::rebind_folder(txn, temporary, kept).await?;
        let accounts = webdav_account_repo::rebind_root_folder(txn, temporary, kept).await?;
        let kept: &folder_entity::Model = kept;
        let temporary: &folder_entity::Model = temporary;
        folder_repo::reparent_children(txn, temporary.id, kept.id).await?;
        file_repo::reparent_files(txn, temporary.id, kept.id).await?;
        replace_properties(txn, kept.id, temporary.id).await?;

        // Removing a folder sets the parent of whatever is left in it to NULL, which would put it
        // in the workspace root. Nothing may be left.
        if !folder_repo::find_all_children_in_parents(txn, &[temporary.id])
            .await?
            .is_empty()
            || !folder_repo::find_all_files_in_folder(txn, temporary.id)
                .await?
                .is_empty()
        {
            return Err(AsterError::internal_error(
                "the folder a MOVE created still has members",
            ));
        }
        folder_repo::delete(txn, temporary.id).await?;

        let mut active: folder_entity::ActiveModel = kept.clone().into();
        active.parent_id = Set(temporary.parent_id);
        active.name = Set(temporary.name.clone());
        // A URL's Last-Modified never goes back (RFC 4918 §8.8).
        active.updated_at = Set(kept.updated_at.max(temporary.updated_at).max(now));
        let mut current = active
            .update(txn)
            .await
            .map_err(|error| folder_repo::map_name_db_err(error, &temporary.name))?;
        let ctx = activity::ActivityContext::actor(
            txn,
            self.scope.actor_user_id(),
            ActivitySource::Webdav,
            now,
        )
        .await?;
        activity::folder_changed(
            txn,
            &ctx,
            kept,
            &mut current,
            if kept.parent_id == current.parent_id {
                AuditAction::FolderRename
            } else {
                AuditAction::FolderMove
            },
        )
        .await?;

        for (kind, folder_id, parents) in [
            (
                storage_change::StorageChangeKind::FolderPurged,
                temporary.id,
                vec![temporary.parent_id],
            ),
            (
                storage_change::StorageChangeKind::FolderUpdated,
                kept.id,
                vec![kept.parent_id, current.parent_id],
            ),
        ] {
            effects.publish_storage_change(storage_change::StorageChangeEvent::new(
                kind,
                self.scope,
                vec![],
                vec![folder_id],
                parents,
            ));
        }
        let shared = effects.shared();
        shared.invalidate_folder_path_chains(vec![kept.id, temporary.id]);
        if !share_tokens.is_empty() {
            shared.invalidate_share_targets(self.scope);
            shared.invalidate_share_tokens(share_tokens);
        }
        shared.invalidate_webdav_auth_for_usernames(accounts);
        Ok(())
    }
}

/// The created folder started with a copy of the source's visible properties, so its current ones
/// are what its URL shows: they replace the source's. The source's protected properties, such as
/// tags, stay unless the created folder has the same key.
async fn replace_properties<C: ConnectionTrait>(
    txn: &C,
    kept_id: i64,
    temporary_id: i64,
) -> AsterResult<()> {
    for property in property_repo::find_by_entity(txn, EntityType::Folder, kept_id).await? {
        if !property_repo::is_protected_namespace(&property.namespace) {
            property_repo::delete_prop(
                txn,
                EntityType::Folder,
                kept_id,
                &property.namespace,
                &property.name,
            )
            .await?;
        }
    }
    for property in property_repo::find_by_entity(txn, EntityType::Folder, temporary_id).await? {
        property_repo::upsert(
            txn,
            EntityType::Folder,
            kept_id,
            &property.namespace,
            &property.name,
            property.value.as_deref(),
        )
        .await?;
    }
    property_repo::delete_all_for_entity(txn, EntityType::Folder, temporary_id).await
}
