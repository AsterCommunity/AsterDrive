use aster_drive_model::entities::file as file_entity;
use aster_drive_model::types::EntityType;
use aster_forge_db::transaction;
use aster_forge_webdav::{DavPath, FsError};
use sea_orm::{ActiveModelTrait, Set};

use crate::services::{
    commit_effects::StorageCommitEffects,
    events::storage_change,
    files::{file as file_ops, folder},
    ops::audit,
};
use crate::webdav::handlers::resources::MUTATION_FOLDER_TREE_LIMITS;

use super::super::{
    AsterDavFs, AsterDavMutationError, DavMutationConditions, DeletedResource, ResolvedNode, lock,
    path_resolver, revalidate_http_conditions,
};
use crate::services::files::lock::LockRoot;

impl AsterDavFs {
    /// Moves one resource, destination overwrite state, rooted locks, and derived lock flags in
    /// one writer commit.
    pub(crate) async fn move_with_locks(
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

        let (moved, overwritten, _, _) = transaction::with_effects(
            self.state.writer_db(),
            StorageCommitEffects::new(&self.state),
            async |txn, effects| {
                let mut lock_mutation =
                    lock::WebDavLockMutation::begin(txn, self.scope, self.root_folder_id).await?;
                let request = crate::services::workspace::scope::authorize_workspace_on(
                    txn,
                    self.scope,
                    crate::services::workspace::scope::WorkspaceOperation::Move,
                    &self.access_constraints,
                    &self.state.forge_stores.clock,
                )
                .await
                .map_err(super::super::map_product_mutation_error)?;
                let lock_credentials = conditions.lock_credentials();

                let mut lock_paths = [source, destination];
                lock_paths.sort_by(|left, right| left.as_str().cmp(right.as_str()));
                for path in lock_paths {
                    lock_mutation.lock_ancestor_entities(path).await?;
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
                    Err(FsError::NotFound) => None,
                    Err(error) => return Err(AsterDavMutationError::FileSystem(error)),
                };
                let overwritten = destination_node.as_ref().and_then(|node| match node {
                    ResolvedNode::File(file) => Some(DeletedResource::File(file.clone())),
                    ResolvedNode::Folder(folder) => Some(DeletedResource::Folder(folder.clone())),
                    ResolvedNode::Root => None,
                });

                let source_is_collection = matches!(source_node, ResolvedNode::Folder(_));
                if matches!(source_node, ResolvedNode::Root) {
                    return Err(AsterDavMutationError::FileSystem(FsError::Forbidden));
                }
                let Some(source_chain) = lock_mutation.target(source).await? else {
                    return Err(AsterDavMutationError::FileSystem(FsError::NotFound));
                };
                let destination_chain = lock_mutation.target(destination).await?;
                // The decision time of the step, read after its last row lock; the move and a
                // replaced destination are dated with it too.
                let now = lock_mutation.load_locks(request.clock()).await?;
                lock_mutation
                    .ensure_chain_unlocked(&lock_credentials, &source_chain, source_is_collection)
                    .await?;
                lock_mutation
                    .ensure_parent_unlocked(&lock_credentials, source)
                    .await?;
                if let (Some(chain), Some(node)) = (&destination_chain, &destination_node) {
                    lock_mutation
                        .ensure_chain_unlocked(
                            &lock_credentials,
                            chain,
                            matches!(node, ResolvedNode::Folder(_)),
                        )
                        .await?;
                }
                lock_mutation
                    .ensure_parent_unlocked(&lock_credentials, destination)
                    .await?;
                revalidate_http_conditions(
                    txn,
                    self.scope,
                    self.root_folder_id,
                    source,
                    &conditions,
                )
                .await?;

                let _source_tree_lock = match &source_node {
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
                let prepared_destination_folder = match &destination_node {
                    Some(ResolvedNode::Folder(folder)) => Some(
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
                    _ => None,
                };

                if let Some(node) = destination_node {
                    match (node, prepared_destination_folder) {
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
                        }
                        (ResolvedNode::Folder(_), Some(locked)) => {
                            folder::apply_locked_tree_deletion_on(
                                txn,
                                locked,
                                now,
                                crate::services::workspace::activity::ActivitySource::Webdav,
                            )
                            .await
                            .map_err(super::super::map_product_mutation_error)?;
                        }
                        _ => return Err(AsterDavMutationError::FileSystem(FsError::Forbidden)),
                    }
                    if let Some(chain) = &destination_chain {
                        lock_mutation.delete_locks_rooted_below(chain).await?;
                    }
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
                        active.updated_at = Set(now);
                        let mut moved = active
                            .update(txn)
                            .await
                            .map_err(crate::errors::AsterError::from)
                            .map_err(super::super::map_product_mutation_error)?;
                        let ctx = crate::services::workspace::activity::ActivityContext::actor(
                            txn,
                            self.scope.actor_user_id(),
                            crate::services::workspace::activity::ActivitySource::Webdav,
                            now,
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
                        active.updated_at = Set(now);
                        let mut moved = active
                            .update(txn)
                            .await
                            .map_err(crate::errors::AsterError::from)
                            .map_err(super::super::map_product_mutation_error)?;
                        let ctx = crate::services::workspace::activity::ActivityContext::actor(
                            txn,
                            self.scope.actor_user_id(),
                            crate::services::workspace::activity::ActivitySource::Webdav,
                            now,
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
                        return Err(AsterDavMutationError::FileSystem(FsError::Forbidden));
                    }
                };
                lock_mutation.delete_locks_rooted_in(&source_chain).await?;
                if let Some(chain) = &destination_chain {
                    let root = match entity_type {
                        EntityType::File => LockRoot::File { file_id: entity_id },
                        EntityType::Folder => LockRoot::Folder {
                            folder_id: entity_id,
                        },
                    };
                    lock_mutation
                        .rebind_locks_rooted_at(chain, root, destination)
                        .await?;
                }
                lock_mutation.finish().await?;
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
