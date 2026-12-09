use aster_drive_model::types::{EntityType, LockDepth};
use aster_forge_db::transaction;
use aster_forge_webdav::{DavMutationOperation, DavOverwrite, DavPath, FsError};
use sea_orm::Set;

use crate::db::repository::folder_repo;
use crate::services::{
    commit_effects::StorageCommitEffects, events::storage_change, files::file as file_ops,
    ops::audit,
};

use super::super::{
    AsterDavFs, AsterDavMutationError, DavMutationConditions, ResolvedNode,
    copy_visible_entity_properties_on, lock, path_resolver, revalidate_http_conditions,
};
use super::keep_row::CreatedCollection;
use super::safety::{ensure_overwrite_allowed, ensure_valid_name, identity, parent_inside_source};
use crate::services::files::lock::LockRoot;

impl AsterDavFs {
    /// Prepares one collection destination for recursive COPY/MOVE while preserving the existing
    /// destination lock scope in the same writer commit.
    ///
    /// A MOVE into the source itself or below it is 403: it would cut the tree off from the root.
    /// A COPY may: a `Depth: 0` COPY of `/a/` to `/a/x/` creates one empty collection, and a COPY
    /// with members has been refused by the tree transfer before any step. An existing destination
    /// under `Overwrite: F` is 412; a new collection deeper than the folder limit is 400.
    ///
    /// Returns the folder a MOVE created, so that its last step can keep the source row.
    pub(crate) async fn prepare_collection_with_locks(
        &self,
        source: &DavPath,
        destination: &DavPath,
        operation: DavMutationOperation,
        overwrite: DavOverwrite,
        conditions: DavMutationConditions<'_>,
    ) -> Result<Option<CreatedCollection>, AsterDavMutationError> {
        let (created, destination_folder, overwritten, source_folder) = transaction::with_effects(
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
                    crate::services::workspace::scope::WorkspaceOperation::CreateFolder,
                    &self.access_constraints,
                    &self.state.forge_stores.clock,
                )
                .await
                .map_err(super::super::map_product_mutation_error)?;
                let lock_credentials = conditions.lock_credentials();
                lock_mutation.lock_ancestor_entities(destination).await?;
                let source_folder = match path_resolver::resolve_path_in_scope(
                    txn,
                    self.scope,
                    source,
                    self.root_folder_id,
                )
                .await
                .map_err(AsterDavMutationError::FileSystem)?
                {
                    ResolvedNode::Folder(folder) => folder_repo::lock_by_id(txn, folder.id)
                        .await
                        .map_err(super::super::map_product_mutation_error)?
                        .into_row(),
                    _ => return Err(AsterDavMutationError::FileSystem(FsError::Forbidden)),
                };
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
                if operation == DavMutationOperation::Move {
                    let into_source = destination_node.as_ref().and_then(identity)
                        == Some((EntityType::Folder, source_folder.id))
                        || parent_inside_source(txn, source_folder.id, destination_parent_id)
                            .await?;
                    if into_source {
                        return Err(AsterDavMutationError::FileSystem(FsError::Forbidden));
                    }
                }
                ensure_overwrite_allowed(overwrite, destination_node.is_some())?;
                let overwritten = destination_node.as_ref().and_then(|node| match node {
                    ResolvedNode::File(file) => Some(file.clone()),
                    ResolvedNode::Folder(_) | ResolvedNode::Root => None,
                });
                let destination_chain = lock_mutation.target(destination).await?;
                // The decision time of the step, read after its last row lock; the new folder is
                // dated with it too.
                let now = lock_mutation.load_locks(request.clock()).await?;
                if operation == DavMutationOperation::Move {
                    lock_mutation
                        .ensure_unlocked(&lock_credentials, source, LockDepth::Resource)
                        .await?;
                }
                if let Some(chain) = &destination_chain {
                    lock_mutation
                        .ensure_chain_unlocked(&lock_credentials, chain, LockDepth::Resource)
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
                let destination_folder = match destination_node {
                    Some(ResolvedNode::Folder(folder)) => Some(folder),
                    Some(ResolvedNode::File(file)) => {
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
                        None
                    }
                    None => None,
                    Some(ResolvedNode::Root) => {
                        return Err(AsterDavMutationError::FileSystem(FsError::Forbidden));
                    }
                };
                let (destination_folder, created) = if let Some(folder) = destination_folder {
                    (folder, false)
                } else {
                    // The folder limit of a REST create applies to each collection a per-node
                    // transfer creates too.
                    crate::services::files::folder::hierarchy::ensure_insertion_depth_on(
                        txn,
                        self.scope,
                        destination_parent_id,
                        1,
                    )
                    .await
                    .map_err(|error| match error {
                        crate::errors::AsterError::ValidationError(_) => {
                            AsterDavMutationError::FileSystem(FsError::BadRequest)
                        }
                        error => super::super::map_product_mutation_error(error),
                    })?;
                    let created_by_username =
                        crate::services::workspace::storage::load_scope_actor_username(
                            txn, self.scope,
                        )
                        .await
                        .map_err(super::super::map_product_mutation_error)?;
                    let folder = crate::services::workspace::activity::create_folder(
                        txn,
                        aster_drive_model::entities::folder::ActiveModel {
                            name: Set(destination_name),
                            parent_id: Set(destination_parent_id),
                            team_id: Set(self.scope.team_id()),
                            owner_user_id: Set(self.scope.owner_user_id()),
                            created_by_user_id: Set(Some(self.scope.actor_user_id())),
                            created_by_username: Set(created_by_username),
                            policy_id: Set(source_folder.policy_id),
                            created_at: Set(now),
                            updated_at: Set(now),
                            ..Default::default()
                        },
                        crate::services::workspace::activity::ActivitySource::Webdav,
                        now,
                    )
                    .await
                    .map_err(super::super::map_product_mutation_error)?;
                    (folder, true)
                };
                copy_visible_entity_properties_on(
                    txn,
                    EntityType::Folder,
                    source_folder.id,
                    EntityType::Folder,
                    destination_folder.id,
                )
                .await
                .map_err(AsterDavMutationError::FileSystem)?;
                if let Some(chain) = &destination_chain {
                    lock_mutation
                        .rebind_locks_rooted_at(
                            chain,
                            LockRoot::Folder {
                                folder_id: destination_folder.id,
                            },
                            destination,
                        )
                        .await?;
                }
                lock_mutation.finish().await?;
                effects.publish_storage_change(storage_change::StorageChangeEvent::new(
                    if created {
                        storage_change::StorageChangeKind::FolderCreated
                    } else {
                        storage_change::StorageChangeKind::FolderUpdated
                    },
                    self.scope,
                    vec![],
                    vec![destination_folder.id],
                    vec![destination_folder.parent_id],
                ));
                Ok::<_, AsterDavMutationError>((
                    created,
                    destination_folder,
                    overwritten,
                    source_folder,
                ))
            },
        )
        .await?;
        if let Some(overwritten) = overwritten.as_ref() {
            self.log_deleted_file(destination, overwritten).await;
        }
        self.log_folder_transfer(
            if operation == DavMutationOperation::Move {
                audit::AuditAction::FolderMove
            } else {
                audit::AuditAction::FolderCopy
            },
            source,
            destination,
            &source_folder,
            &destination_folder,
        )
        .await;
        Ok(
            (created && operation == DavMutationOperation::Move).then(|| CreatedCollection {
                source_id: source_folder.id,
                folder_id: destination_folder.id,
                path: destination.clone(),
            }),
        )
    }
}
