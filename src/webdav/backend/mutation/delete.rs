use aster_drive_model::entities::file as file_entity;
use aster_forge_db::transaction;
use aster_forge_webdav::methods::mutation::{DavMutationOperation, DavMutationTargetRole};
use aster_forge_webdav::path::DavPath;
use aster_forge_webdav::ports::backend::{DavBackendError, DavBackendErrorKind};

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
    pub async fn delete_with_locks(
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

        let deleted = transaction::with_transaction_effects(
            self.state.writer_db(),
            StorageCommitEffects::new(&self.state),
            async |txn, effects| {
                let mut lock_mutation =
                    lock::WebDavLockMutation::begin(txn, self.scope, self.state.clock())
                        .await
                        .map_err(map_ancestor_lock_error)?;
                crate::services::workspace::scope::authorize_workspace_mutation_on(
                    txn,
                    self.scope,
                    crate::services::workspace::scope::WorkspaceOperation::Delete,
                    &self.access_constraints,
                )
                .await
                .map_err(super::super::map_product_mutation_error)?;
                let lock_credentials = lock::submitted_credentials_on(
                    txn,
                    self.scope,
                    self.root_folder_id,
                    &conditions,
                )
                .await
                .map_err(super::super::map_product_mutation_error)?;

                lock_mutation
                    .lock_ancestor_entities(self.scope, self.root_folder_id, path)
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

                // Forge's lock revalidation runs before the product lock check so a refusal
                // carries the lock root in `DAV:lock-token-submitted` (RFC 4918 §16).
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
                    self.state.clock(),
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
                        self.state.clock(),
                    )
                    .await?;
                }

                let prepared_folder = match (&node, is_collection) {
                    (ResolvedNode::Folder(folder), true) => Some(
                        folder::lock_tree_for_deletion_on(
                            txn,
                            self.scope,
                            folder.id,
                            Some(MUTATION_FOLDER_TREE_LIMITS),
                            &lock_credentials.submitted(),
                            &self.access_constraints,
                            self.state.task_queue(),
                            self.state.clock(),
                        )
                        .await
                        .map_err(|error| {
                            super::super::map_product_mutation_error_at(error, path)
                        })?,
                    ),
                    (ResolvedNode::File(_), false) => None,
                    _ => {
                        return Err(AsterDavMutationError::FileSystem(DavBackendError::new(
                            DavBackendErrorKind::Forbidden,
                        )));
                    }
                };

                let deleted = match (node, prepared_folder) {
                    (ResolvedNode::File(file), None) => {
                        file_ops::delete_in_scope_on(
                            txn,
                            self.state.clock(),
                            self.state.account_store(),
                            self.scope,
                            file.id,
                            &lock_credentials.submitted(),
                            crate::services::workspace::activity::ActivitySource::Webdav,
                            self.state.task_queue(),
                        )
                        .await
                        .map_err(|error| {
                            super::super::map_product_mutation_error_at(error, path)
                        })?;
                        Deleted::File(file)
                    }
                    (ResolvedNode::Folder(_), Some(locked)) => Deleted::Folder(
                        folder::apply_locked_tree_deletion_on(
                            txn,
                            self.state.account_store(),
                            locked,
                            self.state
                                .clock()
                                .now_unlocked(aster_forge_db::clock::WaitBound::NoLock)?,
                            crate::services::workspace::activity::ActivitySource::Webdav,
                        )
                        .await
                        .map_err(super::super::map_product_mutation_error)?,
                    ),
                    _ => {
                        return Err(AsterDavMutationError::FileSystem(DavBackendError::new(
                            DavBackendErrorKind::Forbidden,
                        )));
                    }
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
