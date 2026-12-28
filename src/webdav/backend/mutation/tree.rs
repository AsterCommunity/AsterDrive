use aster_drive_model::types::EntityType;
use aster_forge_db::transaction;
use aster_forge_utils::http_validators::Existence;
use aster_forge_webdav::methods::mutation::{DavTreeTransfer, DavTreeTransferOutcome};
use aster_forge_webdav::methods::resource::DavCopyMoveMethod;
use aster_forge_webdav::path::DavPath;
use aster_forge_webdav::wire::headers::DavOverwrite;
use sea_orm::{ActiveModelTrait, ConnectionTrait, Set};

use crate::db::repository::folder_repo;
use crate::services::{
    commit_effects::StorageCommitEffects, events::storage_change, files::folder, ops::audit,
};
use crate::webdav::handlers::resources::MUTATION_FOLDER_TREE_LIMITS;

use super::super::{
    AsterDavFs, AsterDavMutationError, AtomicTargetRevalidation, DavMutationConditions,
    DeletedResource, ResolvedNode, lock, map_atomic_lock_error, path_resolver,
    revalidate_atomic_target,
};

pub(crate) async fn folder_chain_ids<C: ConnectionTrait>(
    db: &C,
    scope: crate::services::workspace::storage::WorkspaceStorageScope,
    folder_id: Option<i64>,
) -> Result<Vec<i64>, crate::errors::AsterError> {
    let Some(folder_id) = folder_id else {
        return Ok(Vec::new());
    };
    let chain = match scope {
        crate::services::workspace::storage::WorkspaceStorageScope::Personal { user_id } => {
            folder_repo::find_ancestor_models(db, user_id, folder_id).await?
        }
        crate::services::workspace::storage::WorkspaceStorageScope::Team { team_id, .. } => {
            folder_repo::find_team_ancestor_models(db, team_id, folder_id).await?
        }
    };
    Ok(chain.into_iter().map(|folder| folder.id).collect())
}

/// Whether `ancestor` is a strict ancestor folder of `node`, or `ancestor` is `node`'s own folder
/// when `include_self` is set.
pub(crate) async fn resource_is_inside_folder<C: ConnectionTrait>(
    db: &C,
    scope: crate::services::workspace::storage::WorkspaceStorageScope,
    node: &ResolvedNode,
    ancestor: i64,
    include_self: bool,
) -> Result<bool, crate::errors::AsterError> {
    match node {
        ResolvedNode::Root => Ok(false),
        ResolvedNode::Folder(folder) => {
            let chain = folder_chain_ids(db, scope, Some(folder.id)).await?;
            let mut ids = chain.into_iter();
            if include_self {
                // keep the folder itself in the candidate set
            } else {
                ids.next_back();
            }
            Ok(ids.into_iter().any(|id| id == ancestor))
        }
        ResolvedNode::File(file) => {
            let chain = folder_chain_ids(db, scope, file.folder_id).await?;
            Ok(chain.into_iter().any(|id| id == ancestor))
        }
    }
}

impl AsterDavFs {
    /// Executes a whole-tree MOVE of a collection in one writer commit, keeping the source
    /// folder's row (and therefore every reference to its id) at the destination.
    pub async fn transfer_tree_with_locks(
        &self,
        transfer: DavTreeTransfer<'_>,
        conditions: DavMutationConditions<'_>,
    ) -> Result<DavTreeTransferOutcome, AsterDavMutationError> {
        enum TransferOutcome {
            Declined,
            Committed(Existence),
        }

        let source = transfer.source.clone();
        let destination = transfer.destination.clone();
        let method = transfer.method;
        let overwrite = transfer.overwrite;

        let (outcome, overwritten, moved_folder) = transaction::with_transaction_effects(
            self.state.writer_db(),
            StorageCommitEffects::new(&self.state),
            async |txn, effects| {
                let mut lock_mutation = lock::WebDavLockMutation::begin(txn, self.scope, self.state.clock())
                    .await
                    .map_err(super::super::map_ancestor_lock_error)?;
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

                let mut lock_paths = [&source, &destination];
                lock_paths.sort_by(|left, right| left.as_str().cmp(right.as_str()));
                for path in lock_paths {
                    lock_mutation
                        .lock_ancestor_entities(self.scope, self.root_folder_id, path)
                        .await
                        .map_err(super::super::map_ancestor_lock_error)?;
                }

                let source_node = path_resolver::resolve_path_in_scope(
                    txn,
                    self.scope,
                    &source,
                    self.root_folder_id,
                )
                .await
                .map_err(AsterDavMutationError::FileSystem)?;
                let destination_node = match path_resolver::resolve_path_in_scope(
                    txn,
                    self.scope,
                    &destination,
                    self.root_folder_id,
                )
                .await
                {
                    Ok(node) => Some(node),
                    Err(error) if error.kind == aster_forge_webdav::ports::backend::DavBackendErrorKind::NotFound => None,
                    Err(error) => return Err(AsterDavMutationError::FileSystem(error)),
                };

                let source_is_folder = matches!(source_node, ResolvedNode::Folder(_));
                let same_entity = match (&source_node, &destination_node) {
                    (ResolvedNode::Folder(source_folder), Some(ResolvedNode::Folder(destination_folder))) => {
                        source_folder.id == destination_folder.id
                    }
                    (ResolvedNode::File(source_file), Some(ResolvedNode::File(destination_file))) => {
                        source_file.id == destination_file.id
                    }
                    _ => false,
                };
                let destination_exists = destination_node
                    .as_ref()
                    .is_some_and(|node| !matches!(node, ResolvedNode::Root))
                    && !(same_entity && method == DavCopyMoveMethod::Move);

                // Unsafe relationships checked by resolved identity, not only by path text:
                // COPY onto itself and any mutation whose destination contains or replaces the
                // source are 403 (RFC 4918 §9.8.4, §9.9.3).
                if method == DavCopyMoveMethod::Copy && same_entity {
                    return Err(AsterDavMutationError::FileSystem(
                        aster_forge_webdav::ports::backend::DavBackendError::new(
                            aster_forge_webdav::ports::backend::DavBackendErrorKind::Forbidden,
                        ),
                    ));
                }
                if let Some(ResolvedNode::Folder(destination_folder)) = &destination_node
                    && !same_entity
                    && resource_is_inside_folder(
                        txn,
                        self.scope,
                        &source_node,
                        destination_folder.id,
                        true,
                    )
                    .await
                    .map_err(super::super::map_product_mutation_error)?
                {
                    return Err(AsterDavMutationError::FileSystem(
                        aster_forge_webdav::ports::backend::DavBackendError::new(
                            aster_forge_webdav::ports::backend::DavBackendErrorKind::Forbidden,
                        ),
                    ));
                }
                if let ResolvedNode::Folder(source_folder) = &source_node {
                    // Destination inside the source tree (by identity): a MOVE would detach the
                    // tree or create a cycle; a recursive COPY would copy its own output.
                    let destination_parent_node = match destination.parent() {
                        Some(parent) => match path_resolver::resolve_path_in_scope(
                            txn,
                            self.scope,
                            &parent,
                            self.root_folder_id,
                        )
                        .await
                        {
                            Ok(node) => Some(node),
                            Err(error)
                                if error.kind
                                    == aster_forge_webdav::ports::backend::DavBackendErrorKind::NotFound =>
                            {
                                None
                            }
                            Err(error) => return Err(AsterDavMutationError::FileSystem(error)),
                        },
                        None => None,
                    };
                    if let Some(parent_node) = destination_parent_node
                        && resource_is_inside_folder(
                            txn,
                            self.scope,
                            &parent_node,
                            source_folder.id,
                            true,
                        )
                        .await
                        .map_err(super::super::map_product_mutation_error)?
                    {
                        return Err(AsterDavMutationError::FileSystem(
                            aster_forge_webdav::ports::backend::DavBackendError::new(
                                aster_forge_webdav::ports::backend::DavBackendErrorKind::Forbidden,
                            ),
                        ));
                    }
                }
                if overwrite == DavOverwrite::Forbidden && destination_exists {
                    return Err(AsterDavMutationError::PreconditionFailed);
                }

                // Only a whole-tree MOVE of a collection is committed here. Other shapes run
                // node by node after these identity and permission checks.
                if method != DavCopyMoveMethod::Move || !source_is_folder {
                    return Ok::<_, AsterDavMutationError>((TransferOutcome::Declined, None, None));
                }
                // Locks rooted below an existing destination collection stay for the arriving
                // resource; the node-by-node path keeps them, so decline instead of deleting.
                if let Some(destination_node) = &destination_node
                    && !same_entity
                    && matches!(destination_node, ResolvedNode::Folder(_))
                {
                    let has_nested_locks = lock_mutation
                        .has_locks_rooted_below(&destination)
                        .await
                        .map_err(map_atomic_lock_error)?;
                    if has_nested_locks {
                        return Ok::<_, AsterDavMutationError>((TransferOutcome::Declined, None, None));
                    }
                }
                // In-transaction lock revalidation. A refusal declines so per-node execution can
                // report the member that is locked; other failures abort.
                let source_depth = true;
                match revalidate_atomic_target(
                    txn,
                    lock_mutation.namespace_id(),
                    self.scope,
                    self.root_folder_id,
                    AtomicTargetRevalidation {
                        path: &source,
                        check_locks: true,
                        deep: source_depth,
                    },
                    &conditions,
                    self.state.clock(),
                )
                .await
                {
                    Ok(()) => {}
                    Err(AsterDavMutationError::Locked(_)) => {
                        return Ok::<_, AsterDavMutationError>((
                            TransferOutcome::Declined,
                            None,
                            None,
                        ));
                    }
                    Err(error) => return Err(error),
                }
                if let Some(parent) = source.parent() {
                    match revalidate_atomic_target(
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
                    .await
                    {
                        Ok(()) => {}
                        Err(AsterDavMutationError::Locked(_)) => {
                            return Ok::<_, AsterDavMutationError>((
                                TransferOutcome::Declined,
                                None,
                                None,
                            ));
                        }
                        Err(error) => return Err(error),
                    }
                }
                if destination_exists {
                    match revalidate_atomic_target(
                        txn,
                        lock_mutation.namespace_id(),
                        self.scope,
                        self.root_folder_id,
                        AtomicTargetRevalidation {
                            path: &destination,
                            check_locks: true,
                            deep: matches!(destination_node, Some(ResolvedNode::Folder(_))),
                        },
                        &conditions,
                        self.state.clock(),
                    )
                    .await
                    {
                        Ok(()) => {}
                        Err(AsterDavMutationError::Locked(_)) => {
                            return Ok::<_, AsterDavMutationError>((
                                TransferOutcome::Declined,
                                None,
                                None,
                            ));
                        }
                        Err(error) => return Err(error),
                    }
                }
                if let Some(parent) = destination.parent() {
                    match revalidate_atomic_target(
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
                    .await
                    {
                        Ok(()) => {}
                        Err(AsterDavMutationError::Locked(_)) => {
                            return Ok::<_, AsterDavMutationError>((
                                TransferOutcome::Declined,
                                None,
                                None,
                            ));
                        }
                        Err(error) => return Err(error),
                    }
                }

                let overwritten = if destination_exists {
                    match destination_node.as_ref() {
                        Some(ResolvedNode::File(file)) => {
                            file_ops_delete(
                                txn,
                                self.state.account_store(),
                                self.scope,
                                file.id,
                                &destination,
                                &lock_credentials,
                                self.state.task_queue(),
                                self.state.clock(),
                            )
                            .await?;
                            Some(DeletedResource::File(file.clone()))
                        }
                        Some(ResolvedNode::Folder(folder)) => {
                            let locked = folder::lock_tree_for_deletion_on(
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
                                super::super::map_product_mutation_error_at(error, &destination)
                            })?;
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
                                super::super::map_product_mutation_error_at(error, &destination)
                            })?;
                            Some(DeletedResource::Folder(folder.clone()))
                        }
                        _ => None,
                    }
                } else {
                    None
                };
                if destination_exists {
                    lock_mutation
                        .delete_descendant_rooted_locks(&destination)
                        .await
                        .map_err(map_atomic_lock_error)?;
                }

                let (destination_parent_id, destination_name) =
                    path_resolver::resolve_parent_in_scope(
                        txn,
                        self.scope,
                        &destination,
                        self.root_folder_id,
                    )
                    .await
                    .map_err(AsterDavMutationError::FileSystem)?;
                let source_folder = match &source_node {
                    ResolvedNode::Folder(folder) => folder_repo::lock_by_id(txn, folder.id)
                        .await
                        .map_err(super::super::map_product_mutation_error)?,
                    ResolvedNode::Root | ResolvedNode::File(_) => {
                        return Err(AsterDavMutationError::FileSystem(
                            aster_forge_webdav::ports::backend::DavBackendError::new(
                                aster_forge_webdav::ports::backend::DavBackendErrorKind::Internal,
                            ),
                        ));
                    }
                };
                let mut active: aster_drive_model::entities::folder::ActiveModel =
                    source_folder.clone().into();
                active.name = Set(destination_name);
                active.parent_id = Set(destination_parent_id);
                active.updated_at = Set(self.state.clock().now_unlocked(aster_forge_db::clock::WaitBound::NoLock)?);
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
                    &source_folder,
                    &mut moved,
                    aster_drive_model::types::AuditAction::FolderMove,
                )
                .await
                .map_err(super::super::map_product_mutation_error)?;
                lock_mutation
                    .delete_rooted_locks(&source)
                    .await
                    .map_err(map_atomic_lock_error)?;
                lock_mutation
                    .rebind_destination_root_locks(
                        &destination,
                        EntityType::Folder,
                        moved.id,
                    )
                    .await
                    .map_err(map_atomic_lock_error)?;
                lock_mutation
                    .finish()
                    .await
                    .map_err(map_atomic_lock_error)?;
                effects.publish_storage_change(storage_change::StorageChangeEvent::new(
                    storage_change::StorageChangeKind::FolderUpdated,
                    self.scope,
                    vec![],
                    vec![moved.id],
                    vec![source_folder.parent_id, moved.parent_id],
                ));
                effects
                    .shared()
                    .invalidate_folder_path_chains(vec![moved.id]);
                let destination_before = if destination_exists {
                    Existence::Exists
                } else {
                    Existence::Missing
                };
                Ok::<_, AsterDavMutationError>((
                    TransferOutcome::Committed(destination_before),
                    overwritten,
                    Some((source_folder, moved)),
                ))
            },
        )
        .await?;

        if let Some(overwritten) = overwritten.as_ref() {
            self.log_deleted_resource(&destination, overwritten).await;
        }
        if let Some((previous, current)) = moved_folder {
            self.log_folder_transfer(
                audit::AuditAction::FolderMove,
                &source,
                &destination,
                &previous,
                &current,
            )
            .await;
        }
        Ok(match outcome {
            TransferOutcome::Declined => DavTreeTransferOutcome::Declined,
            TransferOutcome::Committed(destination_before) => {
                DavTreeTransferOutcome::Committed { destination_before }
            }
        })
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "tree file deletion carries the transaction, accounts, scope, target, credentials, task queue and clock"
)]
async fn file_ops_delete<C: aster_forge_db::transaction::InTransaction>(
    txn: &C,
    accounts: &aster_forge_auth::accounts::AccountStore,
    scope: crate::services::workspace::storage::WorkspaceStorageScope,
    file_id: i64,
    path: &DavPath,
    lock_credentials: &crate::services::files::lock::LockMutationCredentials,
    task_queue: &aster_forge_tasks::TaskQueue,
    clock: &aster_forge_db::clock::Clock,
) -> Result<(), AsterDavMutationError> {
    crate::services::files::file::delete_in_scope_on(
        txn,
        clock,
        accounts,
        scope,
        file_id,
        &lock_credentials.submitted(),
        crate::services::workspace::activity::ActivitySource::Webdav,
        task_queue,
    )
    .await
    .map_err(|error| super::super::map_product_mutation_error_at(error, path))?;
    Ok(())
}
