use aster_drive_model::types::EntityType;
use aster_forge_db::transaction;
use aster_forge_webdav::path::DavPath;
use aster_forge_webdav::ports::backend::{DavBackendError, DavBackendErrorKind};

use crate::db::repository::{file_repo, property_repo, revision_repo};
use crate::services::{
    commit_effects::StorageCommitEffects,
    events::storage_change,
    files::{file as file_ops, folder},
    ops::audit,
};
use crate::webdav::handlers::resources::MUTATION_FOLDER_TREE_LIMITS;

use super::super::{
    AsterDavFs, AsterDavMutationError, AtomicTargetRevalidation, DavMutationConditions,
    DeletedResource, ResolvedNode, copy_visible_entity_properties_on,
    lock, map_ancestor_lock_error, map_atomic_lock_error, path_resolver, revalidate_atomic_target,
};

impl AsterDavFs {
    /// Copies one file and atomically preserves/rebinds locks rooted at an overwritten destination.
    pub(crate) async fn copy_file_with_locks(
        &self,
        source: &DavPath,
        destination: &DavPath,
        conditions: DavMutationConditions<'_>,
    ) -> Result<(), AsterDavMutationError> {
        let (copied, overwritten, source_file) = transaction::with_transaction_effects(
            self.state.writer_db(),
            StorageCommitEffects::new(&self.state),
            async |txn, effects| {
                let mut lock_mutation = lock::WebDavLockMutation::begin(txn, self.scope)
                    .await
                    .map_err(map_ancestor_lock_error)?;
                crate::services::workspace::scope::authorize_workspace_on(
                    txn,
                    self.scope,
                    crate::services::workspace::scope::WorkspaceOperation::Copy,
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
                    .lock_ancestor_entities(self.scope, self.root_folder_id, destination)
                    .await
                    .map_err(map_ancestor_lock_error)?;
                let mut source_is_version = false;
                let (source_file, version_properties) =
                    match crate::webdav::deltav::classify_reserved_path(source) {
                        crate::webdav::deltav::ReservedDeltavPath::Version(public_id) => {
                            source_is_version = true;
                            let target = self
                                .load_deltav_revision_on(txn, &public_id)
                                .await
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
                            (source_file, Some(properties))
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
                                    .map_err(super::super::map_product_mutation_error)?,
                                _ => {
                                    return Err(AsterDavMutationError::FileSystem(
                                        DavBackendError::new(DavBackendErrorKind::Forbidden),
                                    ));
                                }
                            };
                            revalidate_atomic_target(
                                txn,
                                lock_mutation.namespace_id(),
                                self.scope,
                                self.root_folder_id,
                                AtomicTargetRevalidation {
                                    path: source,
                                    check_locks: false,
                                    deep: false,
                                },
                                &conditions,
                            )
                            .await?;
                            (source_file, None)
                        }
                        crate::webdav::deltav::ReservedDeltavPath::Reserved => {
                            return Err(AsterDavMutationError::FileSystem(DavBackendError::new(DavBackendErrorKind::NotFound)));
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
                    Err(error) if error.kind == DavBackendErrorKind::NotFound => None,
                    Err(error) => return Err(AsterDavMutationError::FileSystem(error)),
                };
                if !source_is_version
                    && let Some(ResolvedNode::File(file)) = &destination_node
                    && file.id == source_file.id
                {
                    return Err(AsterDavMutationError::FileSystem(DavBackendError::new(
                        DavBackendErrorKind::Forbidden,
                    )));
                }
                if let Some(ResolvedNode::Folder(folder)) = &destination_node
                    && super::tree::resource_is_inside_folder(
                        txn,
                        self.scope,
                        &ResolvedNode::File(source_file.clone()),
                        folder.id,
                        true,
                    )
                    .await
                    .map_err(AsterDavMutationError::FileSystem)?
                {
                    return Err(AsterDavMutationError::FileSystem(DavBackendError::new(
                        DavBackendErrorKind::Forbidden,
                    )));
                }
                let overwritten = destination_node.as_ref().and_then(|node| match node {
                    ResolvedNode::File(file) => Some(DeletedResource::File(file.clone())),
                    ResolvedNode::Folder(folder) => Some(DeletedResource::Folder(folder.clone())),
                    ResolvedNode::Root => None,
                });
                let prepared_destination_folder = match &destination_node {
                    Some(ResolvedNode::Folder(folder)) => Some(
                        folder::lock_tree_for_deletion_on(
                            txn,
                            self.scope,
                            folder.id,
                            Some(MUTATION_FOLDER_TREE_LIMITS),
                            &lock_credentials.submitted(),
                            &self.access_constraints,
                        )
                        .await
                        .map_err(super::super::map_product_mutation_error)?,
                    ),
                    _ => None,
                };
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
                    )
                    .await?;
                }
                if let Some(node) = destination_node {
                    match (node, prepared_destination_folder) {
                        (ResolvedNode::File(file), None) => {
                            file_ops::delete_in_scope_on(
                                txn,
                                self.scope,
                                file.id,
                                &lock_credentials.submitted(),
                                crate::services::workspace::activity::ActivitySource::Webdav,
                            )
                            .await
                            .map_err(super::super::map_product_mutation_error)?;
                        }
                        (ResolvedNode::Folder(_), Some(locked)) => {
                            folder::apply_locked_tree_deletion_on(
                                txn,
                                locked,
                                chrono::Utc::now(),
                                crate::services::workspace::activity::ActivitySource::Webdav,
                            )
                            .await
                            .map_err(super::super::map_product_mutation_error)?;
                        }
                        _ => return Err(AsterDavMutationError::FileSystem(DavBackendError::new(DavBackendErrorKind::Forbidden))),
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
                let access = crate::services::workspace::scope::authorize_workspace_on(
                    txn,
                    self.scope,
                    crate::services::workspace::scope::WorkspaceOperation::Copy,
                    &self.access_constraints,
                )
                .await
                .map_err(super::super::map_product_mutation_error)?;
                let creation = access
                    .for_file_creation(destination_parent_id, &lock_credentials.submitted())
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
                lock_mutation
                    .rebind_destination_root_locks(destination, EntityType::File, copied.id)
                    .await
                    .map_err(map_atomic_lock_error)?;
                lock_mutation
                    .finish()
                    .await
                    .map_err(map_atomic_lock_error)?;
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
