use aster_drive_model::entities::file as file_entity;
use aster_forge_db::transaction;
use aster_forge_webdav::{DavMutationOperation, DavMutationTargetRole, DavPath, FsError};

use crate::services::{
    commit_effects::StorageCommitEffects,
    events::storage_change,
    files::{file as file_ops, folder},
};
use crate::webdav::handlers::resources::MUTATION_FOLDER_TREE_LIMITS;

use super::super::{
    AsterDavFs, AsterDavMutationError, AtomicTargetRevalidation, DavMutationConditions,
    ResolvedNode, lock, map_ancestor_lock_error, map_atomic_lock_error, path_resolver,
    revalidate_atomic_target,
};

impl AsterDavFs {
    /// Deletes one resource and all locks rooted in its namespace in one writer commit.
    pub(crate) async fn delete_with_locks(
        &self,
        path: &DavPath,
        is_collection: bool,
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
                    &self.state.forge_stores.clock,
                )
                .await
                .map_err(map_ancestor_lock_error)?;
                let request = crate::services::workspace::scope::authorize_workspace_on(
                    txn,
                    self.scope,
                    crate::services::workspace::scope::WorkspaceOperation::Delete,
                    &self.access_constraints,
                    &self.state.forge_stores.clock,
                )
                .await
                .map_err(super::super::map_product_mutation_error)?;
                // The request's decision time, read after the authorization locks.
                let now = request.now();
                let lock_credentials = lock::submitted_credentials_on(
                    txn,
                    self.scope,
                    self.root_folder_id,
                    &conditions,
                    now,
                )
                .await
                .map_err(super::super::map_product_mutation_error)?;

                lock_mutation
                    .lock_ancestor_entities(self.scope, self.root_folder_id, path, now)
                    .await
                    .map_err(map_ancestor_lock_error)?;

                let node = path_resolver::resolve_path_in_scope(
                    txn,
                    self.scope,
                    path,
                    self.root_folder_id,
                )
                .await
                .map_err(AsterDavMutationError::FileSystem)?;

                let prepared_folder = match (&node, is_collection) {
                    (ResolvedNode::Folder(folder), true) => Some(
                        folder::lock_tree_for_deletion_on(
                            txn,
                            self.scope,
                            folder.id,
                            Some(MUTATION_FOLDER_TREE_LIMITS),
                            &lock_credentials.submitted(),
                            &self.access_constraints,
                            request.clock(),
                        )
                        .await
                        .map_err(super::super::map_product_mutation_error)?
                        .into_row(),
                    ),
                    (ResolvedNode::File(_), false) => None,
                    _ => return Err(AsterDavMutationError::FileSystem(FsError::Forbidden)),
                };

                revalidate_atomic_target(
                    txn,
                    lock_mutation.namespace_id(),
                    self.scope,
                    self.root_folder_id,
                    AtomicTargetRevalidation {
                        path,
                        check_locks: true,
                        deep: is_collection,
                    },
                    &conditions,
                    now,
                )
                .await?;
                if let Some(parent) = path.parent() {
                    revalidate_atomic_target(
                        txn,
                        lock_mutation.namespace_id(),
                        self.scope,
                        self.root_folder_id,
                        AtomicTargetRevalidation {
                            path: &parent,
                            check_locks: true,
                            deep: false,
                        },
                        &conditions,
                        now,
                    )
                    .await?;
                }

                let deleted = match (node, prepared_folder) {
                    (ResolvedNode::File(file), None) => {
                        file_ops::delete_in_scope_on(
                            txn,
                            self.scope,
                            file.id,
                            &lock_credentials.submitted(),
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
                lock_mutation
                    .delete_rooted_locks(path)
                    .await
                    .map_err(map_atomic_lock_error)?;
                lock_mutation
                    .finish()
                    .await
                    .map_err(map_atomic_lock_error)?;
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
