use aster_drive_model::entities::file as file_entity;
use aster_drive_model::types::{EntityType, LockDepth};
use aster_forge_db::transaction;
use aster_forge_webdav::{DavOverwrite, DavPath, FsError};
use sea_orm::{ActiveModelTrait, Set};

use crate::services::{
    commit_effects::StorageCommitEffects, events::storage_change, files::file as file_ops,
    ops::audit,
};

use super::super::{
    AsterDavFs, AsterDavMutationError, DavMutationConditions, ResolvedNode, lock, path_resolver,
    revalidate_http_conditions,
};
use super::safety::{
    destination_contains_source, ensure_overwrite_allowed, ensure_valid_name, identity,
};
use crate::services::files::lock::LockRoot;

impl AsterDavFs {
    /// Moves one file in one writer commit, with the locks rooted at it and those its destination
    /// keeps.
    ///
    /// - A destination that is the file itself under another spelling renames it in place: the
    ///   row, its versions, shares and properties stay, and `Overwrite` does not apply.
    /// - A collection at the destination is 409 and left alone, or 403 when it contains the file:
    ///   a planned replacement deletes it in steps of their own first.
    /// - An existing destination under `Overwrite: F` is 412.
    pub(crate) async fn move_with_locks(
        &self,
        source: &DavPath,
        destination: &DavPath,
        overwrite: DavOverwrite,
        conditions: DavMutationConditions<'_>,
    ) -> Result<(), AsterDavMutationError> {
        let (previous, current, overwritten) = transaction::with_effects(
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

                let file = match path_resolver::resolve_path_in_scope(
                    txn,
                    self.scope,
                    source,
                    self.root_folder_id,
                )
                .await
                .map_err(AsterDavMutationError::FileSystem)?
                {
                    ResolvedNode::File(file) => file,
                    // Collections move as a tree or through PrepareCollection and member steps.
                    ResolvedNode::Folder(_) => return Err(AsterDavMutationError::Conflict),
                    ResolvedNode::Root => {
                        return Err(AsterDavMutationError::FileSystem(FsError::Forbidden));
                    }
                };
                let source_node = (EntityType::File, file.id);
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
                let renames_in_place = destination_node
                    .as_ref()
                    .is_some_and(|node| identity(node) == Some(source_node));
                if !renames_in_place {
                    if let Some(node @ (ResolvedNode::Folder(_) | ResolvedNode::Root)) =
                        &destination_node
                    {
                        let contains = match identity(node) {
                            Some(folder) => {
                                destination_contains_source(txn, source_node, folder).await?
                            }
                            None => true,
                        };
                        return Err(if contains {
                            AsterDavMutationError::FileSystem(FsError::Forbidden)
                        } else {
                            AsterDavMutationError::Conflict
                        });
                    }
                    ensure_overwrite_allowed(overwrite, destination_node.is_some())?;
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
                ensure_valid_name(&destination_name)?;

                let Some(source_chain) = lock_mutation.target(source).await? else {
                    return Err(AsterDavMutationError::FileSystem(FsError::NotFound));
                };
                let destination_chain = match renames_in_place {
                    true => None,
                    false => lock_mutation.target(destination).await?,
                };
                // The decision time of the step, read after its last row lock; the move and a
                // replaced destination are dated with it too.
                let now = lock_mutation.load_locks(request.clock()).await?;
                lock_mutation
                    .ensure_chain_unlocked(&lock_credentials, &source_chain, LockDepth::Resource)
                    .await?;
                lock_mutation
                    .ensure_parent_unlocked(&lock_credentials, source)
                    .await?;
                if let Some(chain) = &destination_chain {
                    lock_mutation
                        .ensure_chain_unlocked(&lock_credentials, chain, LockDepth::Resource)
                        .await?;
                }
                if !renames_in_place {
                    lock_mutation
                        .ensure_parent_unlocked(&lock_credentials, destination)
                        .await?;
                }
                revalidate_http_conditions(
                    txn,
                    self.scope,
                    self.root_folder_id,
                    source,
                    &conditions,
                )
                .await?;

                let overwritten = match &destination_node {
                    Some(ResolvedNode::File(replaced)) if !renames_in_place => {
                        file_ops::delete_in_scope_on(
                            txn,
                            self.scope,
                            replaced.id,
                            &lock_credentials,
                            crate::services::workspace::activity::ActivitySource::Webdav,
                            request.clock(),
                        )
                        .await
                        .map_err(super::super::map_product_mutation_error)?;
                        if let Some(chain) = &destination_chain {
                            lock_mutation.delete_locks_rooted_below(chain).await?;
                        }
                        Some(replaced.clone())
                    }
                    _ => None,
                };

                let mut active: file_entity::ActiveModel = file.clone().into();
                active.name = Set(destination_name);
                active.folder_id = Set(destination_parent_id);
                // A URL's Last-Modified never goes back (RFC 4918 §8.8).
                active.updated_at = Set(file.updated_at.max(now));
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
                let action = if file.folder_id == moved.folder_id {
                    aster_drive_model::types::AuditAction::FileRename
                } else {
                    aster_drive_model::types::AuditAction::FileMove
                };
                crate::services::workspace::activity::file_changed(
                    txn, &ctx, &file, &mut moved, action,
                )
                .await
                .map_err(super::super::map_product_mutation_error)?;

                // A lock does not move with its resource (RFC 4918 §7.6); one rooted at the
                // destination URL stays with the URL.
                lock_mutation.delete_locks_rooted_in(&source_chain).await?;
                if let Some(chain) = &destination_chain {
                    lock_mutation
                        .rebind_locks_rooted_at(
                            chain,
                            LockRoot::File { file_id: moved.id },
                            destination,
                        )
                        .await?;
                }
                lock_mutation.finish().await?;
                effects.publish_storage_change(storage_change::StorageChangeEvent::new(
                    storage_change::StorageChangeKind::FileUpdated,
                    self.scope,
                    vec![moved.id],
                    vec![],
                    vec![file.folder_id, moved.folder_id],
                ));
                Ok::<_, AsterDavMutationError>((file, moved, overwritten))
            },
        )
        .await?;
        if let Some(overwritten) = overwritten.as_ref() {
            self.log_deleted_file(destination, overwritten).await;
        }
        self.log_file_transfer(
            audit::AuditAction::FileMove,
            source,
            destination,
            &previous,
            &current,
        )
        .await;
        Ok(())
    }
}
