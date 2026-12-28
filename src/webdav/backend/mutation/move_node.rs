use aster_drive_model::entities::file as file_entity;
use aster_drive_model::types::EntityType;
use aster_forge_db::transaction;
use aster_forge_webdav::path::DavPath;
use aster_forge_webdav::ports::backend::{DavBackendError, DavBackendErrorKind};
use sea_orm::{ActiveModelTrait, Set};

use crate::services::{
    commit_effects::StorageCommitEffects,
    events::storage_change,
    files::{file as file_ops, folder},
    ops::audit,
};
use crate::webdav::handlers::resources::MUTATION_FOLDER_TREE_LIMITS;

use super::super::{
    AsterDavFs, AsterDavMutationError, AtomicTargetRevalidation, DavMutationConditions,
    DeletedResource, ResolvedNode, lock, map_ancestor_lock_error, map_atomic_lock_error,
    path_resolver, revalidate_atomic_target,
};

impl AsterDavFs {
    /// Moves one resource, destination overwrite state, rooted locks, and derived lock flags in
    /// one writer commit.
    pub async fn move_with_locks(
        &self,
        source: &DavPath,
        destination: &DavPath,
        conditions: DavMutationConditions<'_>,
    ) -> Result<(), AsterDavMutationError> {
        enum Moved {
            File {
                previous: file_entity::Model,
                current: file_entity::Model,
            },
            Folder {
                previous: aster_drive_model::entities::folder::Model,
                current: aster_drive_model::entities::folder::Model,
            },
        }

        let (moved, overwritten, _, _) = transaction::with_transaction_effects(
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
                    crate::services::workspace::scope::WorkspaceOperation::Move,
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

                let mut lock_paths = [source, destination];
                lock_paths.sort_by(|left, right| left.as_str().cmp(right.as_str()));
                for path in lock_paths {
                    lock_mutation
                        .lock_ancestor_entities(self.scope, self.root_folder_id, path)
                        .await
                        .map_err(map_ancestor_lock_error)?;
                }

                let source_node = path_resolver::resolve_path_in_scope(
                    txn,
                    self.scope,
                    source,
                    self.root_folder_id,
                )
                .await
                .map_err(AsterDavMutationError::FileSystem)?;
                let destination_node = match path_resolver::resolve_path_in_scope(
                    txn,
                    self.scope,
                    destination,
                    self.root_folder_id,
                )
                .await
                {
                    Ok(node) => Some(node),
                    Err(error) if error.kind == DavBackendErrorKind::NotFound => None,
                    Err(error) => return Err(AsterDavMutationError::FileSystem(error)),
                };
                let in_place_rename = match (&source_node, &destination_node) {
                    (
                        ResolvedNode::File(source_file),
                        Some(ResolvedNode::File(destination_file)),
                    ) => source_file.id == destination_file.id,
                    _ => false,
                };
                if let Some(ResolvedNode::Folder(folder)) = &destination_node
                    && !matches!(source_node, ResolvedNode::Folder(_))
                    && super::tree::resource_is_inside_folder(
                        txn,
                        self.scope,
                        &source_node,
                        folder.id,
                        true,
                    )
                    .await
                    .map_err(super::super::map_product_mutation_error)?
                {
                    return Err(AsterDavMutationError::FileSystem(DavBackendError::new(
                        DavBackendErrorKind::Forbidden,
                    )));
                }
                let overwritten = if in_place_rename {
                    None
                } else {
                    destination_node.as_ref().and_then(|node| match node {
                        ResolvedNode::File(file) => Some(DeletedResource::File(file.clone())),
                        ResolvedNode::Folder(folder) => {
                            Some(DeletedResource::Folder(folder.clone()))
                        }
                        ResolvedNode::Root => None,
                    })
                };

                let source_is_collection = matches!(source_node, ResolvedNode::Folder(_));
                // Forge's lock revalidation runs before the product lock check so a refusal
                // carries the lock root in `DAV:lock-token-submitted` (RFC 4918 §16).
                revalidate_atomic_target(
                    txn,
                    lock_mutation.namespace_id(),
                    self.scope,
                    self.root_folder_id,
                    AtomicTargetRevalidation {
                        path: source,
                        check_locks: true,
                        deep: source_is_collection,
                    },
                    &conditions,
                    self.state.clock(),
                )
                .await?;
                if let Some(parent) = source.parent() {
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
                if let Some(node) = &destination_node {
                    revalidate_atomic_target(
                        txn,
                        lock_mutation.namespace_id(),
                        self.scope,
                        self.root_folder_id,
                        AtomicTargetRevalidation {
                            path: destination,
                            check_locks: true,
                            deep: matches!(node, ResolvedNode::Folder(_)),
                        },
                        &conditions,
                        self.state.clock(),
                    )
                    .await?;
                }
                if let Some(parent) = destination.parent() {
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
                let _source_tree_lock = match &source_node {
                    ResolvedNode::Folder(folder) => Some(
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
                            super::super::map_product_mutation_error_at(error, source)
                        })?,
                    ),
                    ResolvedNode::File(_) => None,
                    ResolvedNode::Root => {
                        return Err(AsterDavMutationError::FileSystem(DavBackendError::new(
                            DavBackendErrorKind::Forbidden,
                        )));
                    }
                };
                let prepared_destination_folder = match &destination_node {
                    Some(ResolvedNode::Folder(folder)) => Some(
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
                            super::super::map_product_mutation_error_at(error, destination)
                        })?,
                    ),
                    _ => None,
                };

                if !in_place_rename && let Some(node) = destination_node {
                    match (node, prepared_destination_folder) {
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
                                super::super::map_product_mutation_error_at(error, destination)
                            })?;
                        }
                        (ResolvedNode::Folder(_), Some(locked)) => {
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
                            .map_err(|error| {
                                super::super::map_product_mutation_error_at(error, destination)
                            })?;
                        }
                        _ => {
                            return Err(AsterDavMutationError::FileSystem(DavBackendError::new(
                                DavBackendErrorKind::Forbidden,
                            )));
                        }
                    }
                    lock_mutation
                        .delete_descendant_rooted_locks(destination)
                        .await
                        .map_err(map_atomic_lock_error)?;
                }

                let (destination_parent_id, destination_name) =
                    path_resolver::resolve_parent_in_scope(
                        txn,
                        self.scope,
                        destination,
                        self.root_folder_id,
                    )
                    .await
                    .map_err(AsterDavMutationError::FileSystem)?;
                let (entity_type, entity_id, event, moved) = match source_node {
                    ResolvedNode::File(file) => {
                        let mut active: file_entity::ActiveModel = file.clone().into();
                        active.name = Set(destination_name);
                        active.folder_id = Set(destination_parent_id);
                        active.updated_at = Set(self
                            .state
                            .clock()
                            .now_unlocked(aster_forge_db::clock::WaitBound::NoLock)?);
                        let mut moved = active
                            .update(txn)
                            .await
                            .map_err(crate::errors::AsterError::from)
                            .map_err(super::super::map_product_mutation_error)?;
                        let ctx = crate::services::workspace::activity::ActivityContext::actor(
                            txn,
                            self.state.account_store(),
                            self.scope.actor_user_id(),
                            crate::services::workspace::activity::ActivitySource::Webdav,
                        )
                        .await
                        .map_err(super::super::map_product_mutation_error)?;
                        crate::services::workspace::activity::file_changed(
                            txn,
                            &ctx,
                            &file,
                            &mut moved,
                            aster_drive_model::types::AuditAction::FileMove,
                        )
                        .await
                        .map_err(super::super::map_product_mutation_error)?;
                        (
                            EntityType::File,
                            moved.id,
                            storage_change::StorageChangeEvent::new(
                                storage_change::StorageChangeKind::FileUpdated,
                                self.scope,
                                vec![moved.id],
                                vec![],
                                vec![file.folder_id, moved.folder_id],
                            ),
                            Moved::File {
                                previous: file,
                                current: moved,
                            },
                        )
                    }
                    ResolvedNode::Folder(folder) => {
                        let mut active: aster_drive_model::entities::folder::ActiveModel =
                            folder.clone().into();
                        active.name = Set(destination_name);
                        active.parent_id = Set(destination_parent_id);
                        active.updated_at = Set(self
                            .state
                            .clock()
                            .now_unlocked(aster_forge_db::clock::WaitBound::NoLock)?);
                        let mut moved = active
                            .update(txn)
                            .await
                            .map_err(crate::errors::AsterError::from)
                            .map_err(super::super::map_product_mutation_error)?;
                        let ctx = crate::services::workspace::activity::ActivityContext::actor(
                            txn,
                            self.state.account_store(),
                            self.scope.actor_user_id(),
                            crate::services::workspace::activity::ActivitySource::Webdav,
                        )
                        .await
                        .map_err(super::super::map_product_mutation_error)?;
                        crate::services::workspace::activity::folder_changed(
                            txn,
                            &ctx,
                            &folder,
                            &mut moved,
                            aster_drive_model::types::AuditAction::FolderMove,
                        )
                        .await
                        .map_err(super::super::map_product_mutation_error)?;
                        (
                            EntityType::Folder,
                            moved.id,
                            storage_change::StorageChangeEvent::new(
                                storage_change::StorageChangeKind::FolderUpdated,
                                self.scope,
                                vec![],
                                vec![moved.id],
                                vec![folder.parent_id, moved.parent_id],
                            ),
                            Moved::Folder {
                                previous: folder,
                                current: moved,
                            },
                        )
                    }
                    ResolvedNode::Root => {
                        return Err(AsterDavMutationError::FileSystem(DavBackendError::new(
                            DavBackendErrorKind::Forbidden,
                        )));
                    }
                };
                lock_mutation
                    .delete_rooted_locks(source)
                    .await
                    .map_err(map_atomic_lock_error)?;
                lock_mutation
                    .rebind_destination_root_locks(destination, entity_type, entity_id)
                    .await
                    .map_err(map_atomic_lock_error)?;
                lock_mutation
                    .finish()
                    .await
                    .map_err(map_atomic_lock_error)?;
                effects.publish_storage_change(event);
                if entity_type == EntityType::Folder {
                    effects
                        .shared()
                        .invalidate_folder_path_chains(vec![entity_id]);
                }
                Ok::<_, AsterDavMutationError>((moved, overwritten, entity_type, entity_id))
            },
        )
        .await?;
        if let Some(overwritten) = overwritten.as_ref() {
            self.log_deleted_resource(destination, overwritten).await;
        }
        match moved {
            Moved::File { previous, current } => {
                self.log_file_transfer(
                    audit::AuditAction::FileMove,
                    source,
                    destination,
                    &previous,
                    &current,
                )
                .await;
            }
            Moved::Folder { previous, current } => {
                self.log_folder_transfer(
                    audit::AuditAction::FolderMove,
                    source,
                    destination,
                    &previous,
                    &current,
                )
                .await;
            }
        }
        Ok(())
    }
}
