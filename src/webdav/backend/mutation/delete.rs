use aster_drive_model::entities::file as file_entity;
use aster_drive_model::types::LockDepth;
use aster_forge_db::transaction;
use aster_forge_webdav::{DavMutationOperation, DavMutationTargetRole, DavPath, FsError};

use crate::services::{
    commit_effects::StorageCommitEffects,
    events::storage_change,
    files::{file as file_ops, folder},
};
use crate::webdav::handlers::resources::MUTATION_FOLDER_TREE_LIMITS;

use super::super::{
    AsterDavFs, AsterDavMutationError, DavMutationConditions, ResolvedNode, lock, path_resolver,
    revalidate_http_conditions,
};
use super::safety::has_members;

/// What one DELETE commit removes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DeleteTarget {
    /// One file.
    File,
    /// A collection that must be empty: the last step of a per-node DELETE or MOVE. A member that
    /// another request added meanwhile had no step of its own, so the step answers 409 and removes
    /// nothing (RFC 4918 §9.6.1).
    EmptyCollection,
    /// A collection with everything below it, for a DELETE request that does it in one commit.
    CollectionTree,
}

impl AsterDavFs {
    /// Deletes one resource and all locks rooted in its namespace in one writer commit.
    pub(crate) async fn delete_with_locks(
        &self,
        path: &DavPath,
        target: DeleteTarget,
        operation: DavMutationOperation,
        role: DavMutationTargetRole,
        conditions: DavMutationConditions<'_>,
    ) -> Result<(), AsterDavMutationError> {
        enum Deleted {
            File(file_entity::Model),
            Folder(folder::FolderTreeDeletion),
        }

        let deleted = transaction::with_effects(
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
                let request = crate::services::workspace::scope::authorize_workspace_on(
                    txn,
                    self.scope,
                    crate::services::workspace::scope::WorkspaceOperation::Delete,
                    &self.access_constraints,
                    &self.state.forge_stores.clock,
                )
                .await
                .map_err(super::super::map_product_mutation_error)?;
                let lock_credentials = conditions.lock_credentials();
                lock_mutation.lock_ancestor_entities(path).await?;

                let node = path_resolver::resolve_path_in_scope(
                    txn,
                    self.scope,
                    path,
                    self.root_folder_id,
                )
                .await
                .map_err(AsterDavMutationError::FileSystem)?;
                match (&node, target) {
                    (
                        ResolvedNode::Folder(_),
                        DeleteTarget::EmptyCollection | DeleteTarget::CollectionTree,
                    )
                    | (ResolvedNode::File(_), DeleteTarget::File) => {}
                    _ => return Err(AsterDavMutationError::FileSystem(FsError::Forbidden)),
                }
                let Some(chain) = lock_mutation.target(path).await? else {
                    return Err(AsterDavMutationError::FileSystem(FsError::NotFound));
                };
                // The decision time of the step, read after its last row lock; the deletion is
                // dated with it too.
                let now = lock_mutation.load_locks(request.clock()).await?;
                lock_mutation
                    .ensure_chain_unlocked(
                        &lock_credentials,
                        &chain,
                        match target {
                            DeleteTarget::CollectionTree => LockDepth::Infinity,
                            DeleteTarget::File | DeleteTarget::EmptyCollection => {
                                LockDepth::Resource
                            }
                        },
                    )
                    .await?;
                lock_mutation
                    .ensure_parent_unlocked(&lock_credentials, path)
                    .await?;
                // Decided under the namespace row, which every new member takes first.
                if let (ResolvedNode::Folder(folder), DeleteTarget::EmptyCollection) =
                    (&node, target)
                    && has_members(txn, self.scope, folder.id).await?
                {
                    return Err(AsterDavMutationError::Conflict);
                }
                revalidate_http_conditions(txn, self.scope, self.root_folder_id, path, &conditions)
                    .await?;

                let prepared_folder = match &node {
                    ResolvedNode::Folder(folder) => Some(
                        folder::lock_tree_for_deletion_on(
                            txn,
                            self.scope,
                            folder.id,
                            Some(MUTATION_FOLDER_TREE_LIMITS),
                            &lock_credentials,
                            &self.access_constraints,
                            request.clock(),
                        )
                        .await
                        .map_err(super::super::map_product_mutation_error)?
                        .into_row(),
                    ),
                    ResolvedNode::File(_) | ResolvedNode::Root => None,
                };

                let deleted = match (node, prepared_folder) {
                    (ResolvedNode::File(file), None) => {
                        file_ops::delete_in_scope_on(
                            txn,
                            self.scope,
                            file.id,
                            &lock_credentials,
                            crate::services::workspace::activity::ActivitySource::Webdav,
                            request.clock(),
                        )
                        .await
                        .map_err(super::super::map_product_mutation_error)?;
                        Deleted::File(file)
                    }
                    (ResolvedNode::Folder(_), Some(locked)) => Deleted::Folder(
                        folder::apply_locked_tree_deletion_on(
                            txn,
                            locked,
                            now,
                            crate::services::workspace::activity::ActivitySource::Webdav,
                        )
                        .await
                        .map_err(super::super::map_product_mutation_error)?,
                    ),
                    _ => return Err(AsterDavMutationError::FileSystem(FsError::Forbidden)),
                };
                lock_mutation.delete_locks_rooted_in(&chain).await?;
                lock_mutation.finish().await?;
                match &deleted {
                    Deleted::File(file) => {
                        effects.publish_storage_change(storage_change::StorageChangeEvent::new(
                            storage_change::StorageChangeKind::FileTrashed,
                            self.scope,
                            vec![file.id],
                            vec![],
                            vec![file.folder_id],
                        ));
                    }
                    Deleted::Folder(outcome) => {
                        effects.publish_storage_change(storage_change::StorageChangeEvent::new(
                            storage_change::StorageChangeKind::FolderTrashed,
                            self.scope,
                            vec![],
                            vec![outcome.folder.id],
                            vec![outcome.folder.parent_id],
                        ));
                        effects
                            .shared()
                            .invalidate_folder_path_chains(vec![outcome.folder.id]);
                    }
                }
                Ok::<_, AsterDavMutationError>(deleted)
            },
        )
        .await?;

        if operation == DavMutationOperation::Delete || role == DavMutationTargetRole::Destination {
            match &deleted {
                Deleted::File(file) => self.log_deleted_file(path, file).await,
                Deleted::Folder(outcome) => self.log_deleted_folder(path, &outcome.folder).await,
            }
        }
        Ok(())
    }
}
