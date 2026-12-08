//! The whole-tree attempt of a recursive COPY or MOVE.
//!
//! Before any write it checks what would make the transfer unsafe, in this order: 403 for a
//! destination that contains the source, or that is the source of a COPY; 412 for an existing
//! destination under `Overwrite: F`. A MOVE whose destination is its source under another spelling
//! renames the collection in place and commits. Every other transfer is declined and runs node by
//! node; nothing is written before declining.

use aster_drive_model::types::{EntityType, LockDepth};
use aster_forge_db::transaction;
use aster_forge_webdav::{DavCopyMoveMethod, DavTreeTransfer, DavTreeTransferOutcome, FsError};
use sea_orm::{ActiveModelTrait, Set};

use crate::db::repository::{file_repo, folder_repo};
use crate::services::workspace::storage::WorkspaceStorageScope;
use crate::services::{commit_effects::StorageCommitEffects, events::storage_change, ops::audit};

use super::super::{
    AsterDavFs, AsterDavMutationError, DavMutationConditions, ResolvedNode, lock, path_resolver,
    revalidate_http_conditions,
};
use super::safety::{
    destination_contains_source, ensure_overwrite_allowed, ensure_valid_name, identity,
    parent_inside_source,
};

/// What the attempt committed, for its audit record.
enum Committed {
    Renamed {
        previous: aster_drive_model::entities::folder::Model,
        current: aster_drive_model::entities::folder::Model,
    },
}

impl AsterDavFs {
    /// Transfers a tree in one commit, or declines without having written anything.
    pub(crate) async fn transfer_tree(
        &self,
        transfer: DavTreeTransfer<'_>,
        conditions: DavMutationConditions<'_>,
    ) -> Result<DavTreeTransferOutcome, AsterDavMutationError> {
        let source = transfer.source;
        let destination = transfer.destination;
        let committed = transaction::with_effects(
            self.state.writer_db(),
            StorageCommitEffects::new(&self.state),
            async |txn, effects| {
                let mut lock_mutation =
                    lock::WebDavLockMutation::begin(txn, self.scope, self.root_folder_id).await?;
                let request = crate::services::workspace::scope::authorize_workspace_on(
                    txn,
                    self.scope,
                    match transfer.method {
                        DavCopyMoveMethod::Move => {
                            crate::services::workspace::scope::WorkspaceOperation::Move
                        }
                        DavCopyMoveMethod::Copy => {
                            crate::services::workspace::scope::WorkspaceOperation::Copy
                        }
                    },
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
                let Some(source_identity) = identity(&source_node) else {
                    return Err(AsterDavMutationError::FileSystem(FsError::Forbidden));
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

                // 403 before anything else may decline: the steps see one member at a time and
                // could not tell that they delete the source.
                let renames_in_place = transfer.method == DavCopyMoveMethod::Move
                    && destination_node.as_ref().and_then(identity) == Some(source_identity);
                if !renames_in_place {
                    let contains = match destination_node.as_ref() {
                        Some(node) => match identity(node) {
                            Some(destination_identity) => {
                                destination_contains_source(
                                    txn,
                                    source_identity,
                                    destination_identity,
                                )
                                .await?
                            }
                            // The mount root contains everything.
                            None => true,
                        },
                        None => false,
                    };
                    let below_source = match source_identity {
                        (EntityType::Folder, folder_id) => {
                            parent_inside_source(txn, folder_id, destination_parent_id).await?
                        }
                        (EntityType::File, _) => false,
                    };
                    if contains || below_source {
                        return Err(AsterDavMutationError::FileSystem(FsError::Forbidden));
                    }
                    ensure_overwrite_allowed(transfer.overwrite, destination_node.is_some())?;
                    // Anything else runs node by node, which reports each member on its own.
                    return Ok(None);
                }

                let ResolvedNode::Folder(folder) = source_node else {
                    // A file is renamed in place by its MoveFile step.
                    return Ok(None);
                };
                ensure_valid_name(&destination_name)?;
                let Some(source_chain) = lock_mutation.target(source).await? else {
                    return Err(AsterDavMutationError::FileSystem(FsError::NotFound));
                };
                // The decision time of the rename, read after its last row lock.
                let now = lock_mutation.load_locks(request.clock()).await?;
                // A rename in place is never declined: the steps would see one collection on both
                // sides. A lock that is not satisfied is the answer.
                lock_mutation
                    .ensure_chain_unlocked(&lock_credentials, &source_chain, LockDepth::Infinity)
                    .await?;
                lock_mutation
                    .ensure_parent_unlocked(&lock_credentials, source)
                    .await?;
                revalidate_http_conditions(
                    txn,
                    self.scope,
                    self.root_folder_id,
                    source,
                    &conditions,
                )
                .await?;

                let mut active: aster_drive_model::entities::folder::ActiveModel =
                    folder.clone().into();
                active.name = Set(destination_name);
                active.updated_at = Set(folder.updated_at.max(now));
                let mut renamed = active
                    .update(txn)
                    .await
                    .map_err(crate::errors::AsterError::from)
                    .map_err(super::super::map_product_mutation_error)?;
                // Every URL below the collection changed, and a URL's Last-Modified never goes
                // back (RFC 4918 §8.8).
                let tree = subtree_folder_ids(txn, self.scope, folder.id).await?;
                folder_repo::advance_updated_at(txn, &tree[1..], now)
                    .await
                    .map_err(super::super::map_product_mutation_error)?;
                file_repo::advance_updated_at_in_folders(txn, &tree, now)
                    .await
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
                    &mut renamed,
                    aster_drive_model::types::AuditAction::FolderRename,
                )
                .await
                .map_err(super::super::map_product_mutation_error)?;

                // Locks do not move with a resource (RFC 4918 §7.6), and their root URL is no
                // longer the resource's (§6.1). Locks above the collection stay and still cover it.
                lock_mutation.delete_locks_rooted_in(&source_chain).await?;
                lock_mutation.finish().await?;
                effects.publish_storage_change(storage_change::StorageChangeEvent::new(
                    storage_change::StorageChangeKind::FolderUpdated,
                    self.scope,
                    vec![],
                    vec![renamed.id],
                    vec![renamed.parent_id],
                ));
                effects
                    .shared()
                    .invalidate_folder_path_chains(vec![renamed.id]);
                Ok::<_, AsterDavMutationError>(Some(Committed::Renamed {
                    previous: folder,
                    current: renamed,
                }))
            },
        )
        .await?;

        match committed {
            None => Ok(DavTreeTransferOutcome::Declined),
            Some(Committed::Renamed { previous, current }) => {
                self.log_folder_transfer(
                    audit::AuditAction::FolderMove,
                    source,
                    destination,
                    &previous,
                    &current,
                )
                .await;
                Ok(DavTreeTransferOutcome::Committed { replaced: false })
            }
        }
    }
}

/// The folder and every live folder below it, the folder first.
async fn subtree_folder_ids<C: sea_orm::ConnectionTrait>(
    db: &C,
    scope: WorkspaceStorageScope,
    folder_id: i64,
) -> Result<Vec<i64>, AsterDavMutationError> {
    let folder_scope = match scope {
        WorkspaceStorageScope::Personal { user_id } => {
            folder_repo::FolderScope::Personal { user_id }
        }
        WorkspaceStorageScope::Team { team_id, .. } => folder_repo::FolderScope::Team { team_id },
    };
    let mut ids = vec![folder_id];
    let mut frontier = vec![folder_id];
    while !frontier.is_empty() {
        frontier = folder_repo::find_child_ids_in_parents(db, folder_scope, &frontier, false, None)
            .await
            .map_err(super::super::map_product_mutation_error)?;
        ids.extend_from_slice(&frontier);
    }
    Ok(ids)
}
