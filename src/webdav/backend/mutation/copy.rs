use aster_drive_model::types::EntityType;
use aster_forge_db::transaction;
use aster_forge_webdav::{DavOverwrite, DavPath, FsError};

use crate::db::repository::{file_repo, property_repo, revision_repo};
use crate::services::{
    commit_effects::StorageCommitEffects, events::storage_change, files::file as file_ops,
    ops::audit,
};

use super::super::{
    AsterDavFs, AsterDavMutationError, DavMutationConditions, DeletedResource, ResolvedNode,
    copy_visible_entity_properties_on, deltav_backend_to_fs_error, lock, path_resolver,
    revalidate_http_conditions,
};
use super::safety::{
    destination_contains_source, ensure_overwrite_allowed, ensure_valid_name, identity,
};
use crate::services::files::lock::LockRoot;

impl AsterDavFs {
    /// Copies one file and atomically preserves/rebinds locks rooted at an overwritten destination.
    ///
    /// The step replaces a file only. A collection at the destination is answered with 409 and
    /// left alone: a planned replacement deletes its members in steps of their own first. A
    /// destination that is the source, or a collection that contains it, is 403. A DeltaV version
    /// may be copied onto its own file, which restores it.
    pub(crate) async fn copy_file_with_locks(
        &self,
        source: &DavPath,
        destination: &DavPath,
        overwrite: DavOverwrite,
        conditions: DavMutationConditions<'_>,
    ) -> Result<(), AsterDavMutationError> {
        let (copied, overwritten, source_file) = transaction::with_effects(
            self.state.writer_db(),
            StorageCommitEffects::new(&self.state),
            async |txn, effects| {
                let mut lock_mutation =
                    lock::WebDavLockMutation::begin(txn, self.scope, self.root_folder_id).await?;
                let request = crate::services::workspace::scope::authorize_workspace_on(
                    txn,
                    self.scope,
                    crate::services::workspace::scope::WorkspaceOperation::Copy,
                    &self.access_constraints,
                    &self.state.forge_stores.clock,
                )
                .await
                .map_err(super::super::map_product_mutation_error)?;
                let lock_credentials = conditions.lock_credentials();
                lock_mutation.lock_ancestor_entities(destination).await?;
                let (source_file, version_properties, restores_version) =
                    match crate::webdav::deltav::classify_reserved_path(source) {
                        crate::webdav::deltav::ReservedDeltavPath::Version(public_id) => {
                            let target = self
                                .load_deltav_revision_on(txn, &public_id)
                                .await
                                .map_err(deltav_backend_to_fs_error)
                                .map_err(AsterDavMutationError::FileSystem)?;
                            let properties = revision_repo::find_properties_by_revision_ids(
                                txn,
                                &[target.revision.id],
                            )
                            .await
                            .map_err(super::super::map_product_mutation_error)?
                            .remove(&target.revision.id)
                            .unwrap_or_default();
                            let mut source_file = target.file;
                            source_file.blob_id = target.blob.id;
                            source_file.size = target.revision.logical_size;
                            if let Some(mime_type) = target.revision.mime_type {
                                source_file.mime_type = mime_type;
                            }
                            (source_file, Some(properties), true)
                        }
                        crate::webdav::deltav::ReservedDeltavPath::Ordinary => {
                            let source_file = match path_resolver::resolve_path_in_scope(
                                txn,
                                self.scope,
                                source,
                                self.root_folder_id,
                            )
                            .await
                            .map_err(AsterDavMutationError::FileSystem)?
                            {
                                ResolvedNode::File(file) => file_repo::lock_by_id(txn, file.id)
                                    .await
                                    .map_err(super::super::map_product_mutation_error)?
                                    .into_row(),
                                _ => {
                                    return Err(AsterDavMutationError::FileSystem(
                                        FsError::Forbidden,
                                    ));
                                }
                            };
                            revalidate_http_conditions(
                                txn,
                                self.scope,
                                self.root_folder_id,
                                source,
                                &conditions,
                            )
                            .await?;
                            (source_file, None, false)
                        }
                        crate::webdav::deltav::ReservedDeltavPath::Reserved => {
                            return Err(AsterDavMutationError::FileSystem(FsError::NotFound));
                        }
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
                if let Some(node) = &destination_node {
                    let source_node = (EntityType::File, source_file.id);
                    let onto_own_file = identity(node) == Some(source_node);
                    match node {
                        ResolvedNode::File(_) if onto_own_file && restores_version => {}
                        ResolvedNode::File(_) if onto_own_file => {
                            return Err(AsterDavMutationError::FileSystem(FsError::Forbidden));
                        }
                        ResolvedNode::File(_) => {}
                        ResolvedNode::Folder(_) | ResolvedNode::Root => {
                            let contains = match identity(node) {
                                Some(destination) => {
                                    destination_contains_source(txn, source_node, destination)
                                        .await?
                                }
                                None => true,
                            };
                            return Err(if contains {
                                AsterDavMutationError::FileSystem(FsError::Forbidden)
                            } else {
                                AsterDavMutationError::Conflict
                            });
                        }
                    }
                }
                ensure_overwrite_allowed(overwrite, destination_node.is_some())?;
                let overwritten = destination_node.as_ref().and_then(|node| match node {
                    ResolvedNode::File(file) => Some(DeletedResource::File(file.clone())),
                    ResolvedNode::Folder(_) | ResolvedNode::Root => None,
                });
                let destination_chain = lock_mutation.target(destination).await?;
                // The lock decisions' time, read after the step's last row lock. The copy is dated
                // by the creation grant below, which is read after it.
                lock_mutation.load_locks(request.clock()).await?;
                if let (Some(chain), Some(_)) = (&destination_chain, &destination_node) {
                    lock_mutation
                        .ensure_chain_unlocked(&lock_credentials, chain, false)
                        .await?;
                }
                lock_mutation
                    .ensure_parent_unlocked(&lock_credentials, destination)
                    .await?;
                if let Some(ResolvedNode::File(file)) = destination_node {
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
                ensure_valid_name(&destination_name)?;
                let access = crate::services::workspace::scope::authorize_workspace_on(
                    txn,
                    self.scope,
                    crate::services::workspace::scope::WorkspaceOperation::Copy,
                    &self.access_constraints,
                    request.clock(),
                )
                .await
                .map_err(super::super::map_product_mutation_error)?;
                let creation = access
                    .for_file_creation(destination_parent_id, &lock_credentials)
                    .await
                    .map_err(super::super::map_product_mutation_error)?;
                let copied = file_ops::duplicate_file_record_without_initial_revision_in_scope_on(
                    &creation,
                    &source_file,
                    &destination_name,
                    crate::services::workspace::activity::ActivitySource::Webdav,
                )
                .await
                .map_err(super::super::map_product_mutation_error)?;
                if let Some(properties) = version_properties {
                    for property in properties {
                        property_repo::upsert(
                            txn,
                            EntityType::File,
                            copied.id,
                            &property.namespace,
                            &property.name,
                            property.xml_value.as_deref(),
                        )
                        .await
                        .map_err(super::super::map_product_mutation_error)?;
                    }
                } else {
                    copy_visible_entity_properties_on(
                        txn,
                        EntityType::File,
                        source_file.id,
                        EntityType::File,
                        copied.id,
                    )
                    .await
                    .map_err(AsterDavMutationError::FileSystem)?;
                }
                crate::db::repository::revision_repo::create_initial(
                    txn,
                    &copied,
                    crate::db::repository::revision_repo::RevisionReason::Copy,
                )
                .await
                .map_err(super::super::map_product_mutation_error)?;
                if let Some(chain) = &destination_chain {
                    lock_mutation
                        .rebind_locks_rooted_at(
                            chain,
                            LockRoot::File { file_id: copied.id },
                            destination,
                        )
                        .await?;
                }
                lock_mutation.finish().await?;
                effects.publish_storage_change(
                    storage_change::StorageChangeEvent::new(
                        storage_change::StorageChangeKind::FileCreated,
                        self.scope,
                        vec![copied.id],
                        vec![],
                        vec![copied.folder_id],
                    )
                    .with_storage_delta(copied.size),
                );
                Ok::<_, AsterDavMutationError>((copied, overwritten, source_file))
            },
        )
        .await?;
        if let Some(overwritten) = overwritten.as_ref() {
            self.log_deleted_resource(destination, overwritten).await;
        }
        self.log_file_transfer(
            audit::AuditAction::FileCopy,
            source,
            destination,
            &source_file,
            &copied,
        )
        .await;
        Ok(())
    }
}
