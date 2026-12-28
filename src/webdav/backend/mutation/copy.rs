use aster_drive_model::types::EntityType;
use aster_forge_db::transaction;
use aster_forge_webdav::path::DavPath;
use aster_forge_webdav::ports::backend::{DavBackendError, DavBackendErrorKind};
use sea_orm::{ActiveModelTrait, Set};

use crate::db::repository::{file_repo, property_repo, revision_repo};
use crate::services::{
    commit_effects::StorageCommitEffects,
    events::storage_change,
    files::{file as file_ops, folder},
    ops::audit,
    workspace::storage as workspace_storage,
};
use crate::webdav::handlers::resources::MUTATION_FOLDER_TREE_LIMITS;

use super::super::{
    AsterDavFs, AsterDavMutationError, AtomicTargetRevalidation, DavMutationConditions,
    DeletedResource, ResolvedNode, copy_visible_entity_properties_on, lock,
    map_ancestor_lock_error, map_atomic_lock_error, path_resolver, revalidate_atomic_target,
};

impl AsterDavFs {
    /// Copies one file and atomically preserves/rebinds locks rooted at an overwritten destination.
    pub async fn copy_file_with_locks(
        &self,
        source: &DavPath,
        destination: &DavPath,
        conditions: DavMutationConditions<'_>,
    ) -> Result<(), AsterDavMutationError> {
        let (copied, overwritten, source_file, replaced_existing) =
            transaction::with_transaction_effects(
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
                                    ResolvedNode::Root | ResolvedNode::Folder(_) => {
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
                                    self.state.clock(),
                                )
                                .await?;
                                (source_file, None)
                            }
                            crate::webdav::deltav::ReservedDeltavPath::Reserved => {
                                return Err(AsterDavMutationError::FileSystem(
                                    DavBackendError::new(DavBackendErrorKind::NotFound),
                                ));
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
                        .map_err(super::super::map_product_mutation_error)?
                    {
                        return Err(AsterDavMutationError::FileSystem(DavBackendError::new(
                            DavBackendErrorKind::Forbidden,
                        )));
                    }
                    // A destination folder (a collection replaced by the copy) is deleted; an existing
                    // destination file is updated in place (RFC 3253 §1.7), so nothing is deleted.
                    let overwritten = destination_node.as_ref().and_then(|node| match node {
                        ResolvedNode::File(_) => None,
                        ResolvedNode::Folder(folder) => {
                            Some(DeletedResource::Folder(folder.clone()))
                        }
                        ResolvedNode::Root => None,
                    });
                    let in_place_destination_file = match &destination_node {
                        Some(ResolvedNode::File(file)) => Some(file.clone()),
                        _ => None,
                    };
                    // Forge's lock revalidation runs before the product lock check so a refusal
                    // carries the lock root in `DAV:lock-token-submitted` (RFC 4918 §16).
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
                    if let Some(node) = destination_node {
                        if let (ResolvedNode::Folder(_), Some(locked)) =
                            (&node, prepared_destination_folder)
                        {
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
                        } else if !matches!(node, ResolvedNode::File(_)) {
                            return Err(AsterDavMutationError::FileSystem(DavBackendError::new(
                                DavBackendErrorKind::Forbidden,
                            )));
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
                    let access =
                        crate::services::workspace::scope::authorize_workspace_mutation_on(
                            txn,
                            self.scope,
                            crate::services::workspace::scope::WorkspaceOperation::Copy,
                            &self.access_constraints,
                        )
                        .await
                        .map_err(super::super::map_product_mutation_error)?;
                    let copied = if let Some(existing_file) = in_place_destination_file.as_ref() {
                        // RFC 3253 §1.7: an existing destination of the same type is updated, not
                        // deleted. The file keeps its id, shares and version history, and the copied
                        // content becomes its next revision.
                        copy_over_existing_file_on(
                            txn,
                            self.state.account_store(),
                            self.scope,
                            &access,
                            existing_file,
                            &source_file,
                            &destination_name,
                            destination,
                            version_properties.as_deref(),
                            &lock_credentials.submitted(),
                            self.state.clock(),
                        )
                        .await?
                    } else {
                        let creation = access
                            .for_file_creation(destination_parent_id, &lock_credentials.submitted())
                            .await
                            .map_err(super::super::map_product_mutation_error)?;
                        let copied =
                            file_ops::duplicate_file_record_without_initial_revision_in_scope_on(
                                &creation,
                                self.state.account_store(),
                                &source_file,
                                &destination_name,
                                crate::services::workspace::activity::ActivitySource::Webdav,
                                self.state
                                    .clock()
                                    .now_unlocked(aster_forge_db::clock::WaitBound::RowLocksOf(
                                        "a WebDAV copy transaction",
                                    ))
                                    .map_err(crate::errors::AsterError::from)
                                    .map_err(super::super::map_product_mutation_error)?,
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
                        copied
                    };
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
                            if in_place_destination_file.is_some() {
                                storage_change::StorageChangeKind::FileUpdated
                            } else {
                                storage_change::StorageChangeKind::FileCreated
                            },
                            self.scope,
                            vec![copied.id],
                            vec![],
                            vec![copied.folder_id],
                        )
                        .with_storage_delta(copied.size),
                    );
                    Ok::<_, AsterDavMutationError>((
                        copied,
                        overwritten,
                        source_file,
                        in_place_destination_file.is_some(),
                    ))
                },
            )
            .await?;
        if replaced_existing {
            crate::services::content::version::cleanup_excess(&self.state, copied.id)
                .await
                .map_err(|_| AsterDavMutationError::Backend)?;
        }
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

/// Replaces an existing file's content with the copied source, keeping its id and history
/// (RFC 3253 §1.7): the destination gets the source's blob, size and MIME type, its dead
/// properties become the source's, and a `Copy` revision is appended.
#[expect(
    clippy::too_many_arguments,
    reason = "the in-place copy takes the transaction, access, destination path and name, source file and property snapshot"
)]
async fn copy_over_existing_file_on<C: aster_forge_db::transaction::InTransaction>(
    txn: &C,
    accounts: &aster_forge_auth::accounts::AccountStore,
    scope: crate::services::workspace::storage::WorkspaceStorageScope,
    access: &crate::services::workspace::scope::AuthorizedWorkspaceAccess<'_, C>,
    existing: &aster_drive_model::entities::file::Model,
    source_file: &aster_drive_model::entities::file::Model,
    destination_name: &str,
    destination_path: &DavPath,
    version_properties: Option<&[aster_drive_model::entities::file_revision_property::Model]>,
    credentials: &crate::services::files::lock::SubmittedLockCredentials<'_>,
    clock: &aster_forge_db::clock::Clock,
) -> Result<aster_drive_model::entities::file::Model, AsterDavMutationError> {
    let current =
        crate::services::files::lock::enforce_file_mutation_on(txn, existing, credentials, clock)
            .await
            .map_err(|error| {
                super::super::map_product_mutation_error_at(error, destination_path)
            })?;
    access
        .file(&current)
        .await
        .map_err(|error| super::super::map_product_mutation_error_at(error, destination_path))?;
    workspace_storage::lock_storage_usage(txn, scope)
        .await
        .map_err(super::super::map_product_mutation_error)?;
    workspace_storage::check_quota(txn, scope, source_file.size)
        .await
        .map_err(super::super::map_product_mutation_error)?;

    let source_blob = file_repo::find_blob_by_id(txn, source_file.blob_id)
        .await
        .map_err(super::super::map_product_mutation_error)?;
    let now = clock
        .now_unlocked(aster_forge_db::clock::WaitBound::RowLocksOf(
            "a WebDAV copy transaction",
        ))
        .map_err(crate::errors::AsterError::from)
        .map_err(super::super::map_product_mutation_error)?;
    file_repo::increment_blob_ref_count(txn, source_blob.id, now)
        .await
        .map_err(super::super::map_product_mutation_error)?;

    let actor_username = workspace_storage::load_scope_actor_username(txn, accounts, scope)
        .await
        .map_err(super::super::map_product_mutation_error)?;
    let history = revision_repo::lock_history_by_file_id(txn, current.id)
        .await
        .map_err(super::super::map_product_mutation_error)?;

    // The destination's own dead properties are replaced by the source's: RFC 3253 §1.7
    // updates the destination "to have the content and dead properties" of the source.
    let existing_properties = property_repo::find_by_entity(txn, EntityType::File, current.id)
        .await
        .map_err(super::super::map_product_mutation_error)?;
    for property in existing_properties {
        if property_repo::is_protected_namespace(&property.namespace) {
            continue;
        }
        property_repo::delete_prop(
            txn,
            EntityType::File,
            current.id,
            &property.namespace,
            &property.name,
        )
        .await
        .map_err(super::super::map_product_mutation_error)?;
    }
    if let Some(properties) = version_properties {
        for property in properties {
            property_repo::upsert(
                txn,
                EntityType::File,
                current.id,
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
            current.id,
        )
        .await
        .map_err(AsterDavMutationError::FileSystem)?;
    }

    let now = clock.now_unlocked(aster_forge_db::clock::WaitBound::RowLocksOf(
        "a WebDAV copy overwrite transaction",
    ))?;
    let before_activity = current.clone();
    let mut active: aster_drive_model::entities::file::ActiveModel = current.into();
    active.name = Set(destination_name.to_string());
    active.blob_id = Set(source_blob.id);
    active.size = Set(source_file.size);
    let classification =
        aster_forge_file_classification::classify_file(destination_name, &source_file.mime_type);
    active.mime_type = Set(source_file.mime_type.clone());
    active.extension = Set(classification.extension);
    active.compound_extension = Set(classification.compound_extension);
    active.file_category = Set(classification.category);
    active.updated_at = Set(now);
    let mut updated = active
        .update(txn)
        .await
        .map_err(crate::errors::AsterError::from)
        .map_err(super::super::map_product_mutation_error)?;

    let ctx = crate::services::workspace::activity::ActivityContext::actor(
        txn,
        accounts,
        scope.actor_user_id(),
        crate::services::workspace::activity::ActivitySource::Webdav,
    )
    .await
    .map_err(super::super::map_product_mutation_error)?;
    crate::services::workspace::activity::file_changed(
        txn,
        &ctx,
        &before_activity,
        &mut updated,
        aster_drive_model::types::AuditAction::FileCopy,
    )
    .await
    .map_err(super::super::map_product_mutation_error)?;

    revision_repo::append(
        txn,
        updated.id,
        history.current_revision_id,
        revision_repo::NewRevision {
            blob_id: source_blob.id,
            logical_size: source_file.size,
            mime_type: &source_file.mime_type,
            content_sha256: None,
            creator_user_id: Some(scope.actor_user_id()),
            creator_display_name: &actor_username,
            comment: None,
            reason: revision_repo::RevisionReason::Copy,
            created_at: now,
            etag: None,
        },
    )
    .await
    .map_err(crate::services::content::revision::map_append_error)
    .map_err(super::super::map_product_mutation_error)?;
    workspace_storage::update_storage_used(txn, scope, source_file.size)
        .await
        .map_err(super::super::map_product_mutation_error)?;
    Ok(updated)
}
