//! The whole-tree attempt of a recursive COPY or MOVE.
//!
//! Before any write it checks what would make the transfer unsafe, in this order: 403 for a
//! destination that contains the source, lies inside it, or is the source of a COPY; 412 for an
//! existing destination under `Overwrite: F`. Then:
//!
//! - a MOVE whose destination is its source under another spelling renames the collection in place;
//! - any other MOVE of a collection gives its row the new parent and name, so everything that refers
//!   to the folder or its members keeps working (AsterDrive#854). A replaced destination goes to the
//!   trash in the same commit;
//! - a MOVE that meets a lock it does not satisfy, a lock rooted below its destination, the folder
//!   depth limit or a replaced tree over the bound is declined, like every COPY and every file that
//!   replaces a collection. Node-by-node execution then reports each member on its own.
//!
//! Declining rolls the transaction back, and it is decided before the first write to the tree. A
//! failed or unknown commit is an error and never `Declined`.

use aster_drive_model::entities::folder as folder_entity;
use aster_drive_model::types::{AuditAction, EntityType, LockDepth};
use aster_forge_db::transaction;
use aster_forge_webdav::{
    DavCopyMoveMethod, DavPath, DavTreeTransfer, DavTreeTransferOutcome, FsError,
};
use chrono::{DateTime, Utc};
use sea_orm::{ActiveModelTrait, Set};

use crate::db::repository::{file_repo, folder_repo};
use crate::errors::AsterError;
use crate::services::files::folder::{self, hierarchy};
use crate::services::files::lock::{LockMutationCredentials, LockNode, LockRoot};
use crate::services::workspace::activity::{self, ActivitySource};
use crate::services::workspace::scope::{WorkspaceOperation, authorize_workspace_on};
use crate::services::workspace::storage::WorkspaceStorageScope;
use crate::services::{
    commit_effects::StorageCommitEffects, events::storage_change, files::file as file_ops,
    ops::audit,
};
use crate::webdav::handlers::resources::MUTATION_FOLDER_TREE_LIMITS;

use super::super::{
    AsterDavFs, AsterDavMutationError, DavMutationConditions, ResolvedNode, lock,
    map_product_mutation_error, path_resolver, revalidate_http_conditions,
};
use super::safety::{
    destination_contains_source, ensure_overwrite_allowed, ensure_valid_name, identity,
    parent_inside_source,
};

/// Why a whole-tree attempt committed nothing.
enum TreeAttempt {
    /// Nothing was written; the transfer runs node by node.
    Declined,
    /// The answer to the request. A failed begin or commit can only become this.
    Failed(AsterDavMutationError),
}

impl From<AsterDavMutationError> for TreeAttempt {
    fn from(error: AsterDavMutationError) -> Self {
        Self::Failed(error)
    }
}

impl From<aster_forge_db::DbError> for TreeAttempt {
    fn from(error: aster_forge_db::DbError) -> Self {
        Self::Failed(error.into())
    }
}

impl std::fmt::Display for TreeAttempt {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Declined => formatter.write_str("webdav tree transfer declined"),
            Self::Failed(error) => error.fmt(formatter),
        }
    }
}

/// Declines when a lock refuses: the steps report it for the member it protects.
fn decline_if_locked(checked: Result<(), AsterDavMutationError>) -> Result<(), TreeAttempt> {
    match checked {
        Ok(()) => Ok(()),
        Err(AsterDavMutationError::Locked(_)) => Err(TreeAttempt::Declined),
        Err(error) => Err(TreeAttempt::Failed(error)),
    }
}

/// What the attempt committed, for its audit records.
struct Moved {
    previous: folder_entity::Model,
    current: folder_entity::Model,
    replaced: Option<DeletedResource>,
}

/// The destination a MOVE replaced, for its audit record. A file replaces no collection: that
/// MOVE runs node by node, where a file step refuses it.
enum DeletedResource {
    File(aster_drive_model::entities::file::Model),
    Folder(folder_entity::Model),
}

/// An existing destination that the MOVE deletes first (RFC 4918 §9.9.3).
struct Replaced {
    node: ResolvedNode,
    chain: Vec<LockNode>,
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
        // A MOVE needs what its steps would need: creating the destination, moving, and deleting
        // the source and a replaced destination.
        let operations: &[WorkspaceOperation] = match transfer.method {
            DavCopyMoveMethod::Move => &[
                WorkspaceOperation::CreateFolder,
                WorkspaceOperation::Delete,
                WorkspaceOperation::Move,
            ],
            DavCopyMoveMethod::Copy => &[WorkspaceOperation::Copy],
        };
        let attempt = transaction::with_effects(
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
                for operation in operations {
                    authorize_workspace_on(
                        txn,
                        self.scope,
                        *operation,
                        &self.access_constraints,
                        &self.state.forge_stores.clock,
                    )
                    .await
                    .map_err(map_product_mutation_error)?;
                }
                let clock = &self.state.forge_stores.clock;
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
                    return Err(AsterDavMutationError::FileSystem(FsError::Forbidden).into());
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
                    Err(error) => return Err(AsterDavMutationError::FileSystem(error).into()),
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
                        return Err(AsterDavMutationError::FileSystem(FsError::Forbidden).into());
                    }
                    ensure_overwrite_allowed(transfer.overwrite, destination_node.is_some())?;
                }
                // A COPY, and a file that replaces a collection, run node by node. So does a file
                // renamed in place, by its MoveFile step.
                let folder = match (transfer.method, source_node) {
                    (DavCopyMoveMethod::Move, ResolvedNode::Folder(folder)) => folder,
                    _ => return Err(TreeAttempt::Declined),
                };
                ensure_valid_name(&destination_name)?;
                let Some(source_chain) = lock_mutation.target(source).await? else {
                    return Err(AsterDavMutationError::FileSystem(FsError::NotFound).into());
                };
                let replaced = match destination_node {
                    Some(node) if !renames_in_place => {
                        let Some(chain) = lock_mutation.target(destination).await? else {
                            return Err(AsterDavMutationError::Conflict.into());
                        };
                        Some(Replaced { node, chain })
                    }
                    _ => None,
                };
                // The decision time of the MOVE, read after the locks its decisions depend on.
                let now = lock_mutation.load_locks(clock).await?;
                let source_check = lock_mutation
                    .ensure_chain_unlocked(&lock_credentials, &source_chain, LockDepth::Infinity)
                    .await;
                let source_parent_check = lock_mutation
                    .ensure_parent_unlocked(&lock_credentials, source)
                    .await;
                if renames_in_place {
                    // Never declined: the steps would see one collection on both sides. A lock
                    // that is not satisfied is the answer.
                    source_check?;
                    source_parent_check?;
                } else {
                    decline_if_locked(source_check)?;
                    decline_if_locked(source_parent_check)?;
                    if let Some(replaced) = &replaced {
                        decline_if_locked(
                            lock_mutation
                                .ensure_chain_unlocked(
                                    &lock_credentials,
                                    &replaced.chain,
                                    LockDepth::Infinity,
                                )
                                .await,
                        )?;
                        // RFC 4918 §7.6: such a lock stays for the member that arrives at its URL,
                        // and only the steps know which one does.
                        if lock_mutation.has_active_lock_below(&replaced.chain) {
                            return Err(TreeAttempt::Declined);
                        }
                    }
                    decline_if_locked(
                        lock_mutation
                            .ensure_parent_unlocked(&lock_credentials, destination)
                            .await,
                    )?;
                }
                revalidate_http_conditions(
                    txn,
                    self.scope,
                    self.root_folder_id,
                    source,
                    &conditions,
                )
                .await?;
                if folder.parent_id != destination_parent_id {
                    self.ensure_tree_fits(txn, folder.id, destination_parent_id)
                        .await?;
                }
                let replaced_tree = match &replaced {
                    Some(Replaced {
                        node: ResolvedNode::Folder(replaced),
                        ..
                    }) => Some(
                        folder::lock_tree_for_deletion_on(
                            txn,
                            self.scope,
                            replaced.id,
                            Some(MUTATION_FOLDER_TREE_LIMITS),
                            &lock_credentials,
                            &self.access_constraints,
                            clock,
                        )
                        .await
                        .map_err(|error| match error {
                            AsterError::OperationResourceLimitExceeded(_) => TreeAttempt::Declined,
                            error => map_product_mutation_error(error).into(),
                        })?
                        .into_row(),
                    ),
                    _ => None,
                };

                // The first write to the tree: nothing declines from here on.
                if let Some(tree) = replaced_tree {
                    folder::apply_locked_tree_deletion_on(txn, tree, now, ActivitySource::Webdav)
                        .await
                        .map_err(map_product_mutation_error)?;
                }
                let deleted = match &replaced {
                    Some(Replaced { node, chain }) => Some(
                        self.finish_replacement(
                            txn,
                            effects,
                            &mut lock_mutation,
                            node,
                            chain,
                            &lock_credentials,
                        )
                        .await?,
                    ),
                    None => None,
                };
                let current = self
                    .relocate_tree(txn, &folder, destination_parent_id, destination_name, now)
                    .await
                    .map_err(map_product_mutation_error)?;

                // Locks do not move with a resource (RFC 4918 §7.6), and their root URL is no
                // longer the resource's (§6.1). Locks above the collection stay. One rooted at a
                // replaced destination stays with its URL.
                lock_mutation.delete_locks_rooted_in(&source_chain).await?;
                if let Some(replaced) = &replaced {
                    lock_mutation
                        .rebind_locks_rooted_at(
                            &replaced.chain,
                            LockRoot::Folder {
                                folder_id: current.id,
                            },
                            destination,
                        )
                        .await?;
                }
                lock_mutation.finish().await?;
                effects.publish_storage_change(storage_change::StorageChangeEvent::new(
                    storage_change::StorageChangeKind::FolderUpdated,
                    self.scope,
                    vec![],
                    vec![current.id],
                    vec![folder.parent_id, current.parent_id],
                ));
                effects
                    .shared()
                    .invalidate_folder_path_chains(vec![current.id]);
                Ok::<_, TreeAttempt>(Moved {
                    previous: folder,
                    current,
                    replaced: deleted,
                })
            },
        )
        .await;

        match attempt {
            Err(TreeAttempt::Declined) => Ok(DavTreeTransferOutcome::Declined),
            Err(TreeAttempt::Failed(error)) => Err(error),
            Ok(moved) => Ok(self.log_tree_move(source, destination, &moved).await),
        }
    }

    async fn log_tree_move(
        &self,
        source: &DavPath,
        destination: &DavPath,
        moved: &Moved,
    ) -> DavTreeTransferOutcome {
        match &moved.replaced {
            Some(DeletedResource::File(file)) => self.log_deleted_file(destination, file).await,
            Some(DeletedResource::Folder(folder)) => {
                self.log_deleted_folder(destination, folder).await;
            }
            None => {}
        }
        self.log_folder_transfer(
            audit::AuditAction::FolderMove,
            source,
            destination,
            &moved.previous,
            &moved.current,
        )
        .await;
        DavTreeTransferOutcome::Committed {
            replaced: moved.replaced.is_some(),
        }
    }

    /// Declines a tree that would go deeper than the folder limit, like a REST move. The steps
    /// report the collection that does not fit.
    async fn ensure_tree_fits<C: sea_orm::ConnectionTrait>(
        &self,
        txn: &C,
        folder_id: i64,
        parent_id: Option<i64>,
    ) -> Result<(), TreeAttempt> {
        let checked = async {
            let parents = hierarchy::load_active_chain_on(txn, self.scope, parent_id).await?;
            hierarchy::ensure_subtree_placement_on(txn, self.scope, folder_id, parents.len()).await
        }
        .await;
        match checked {
            Ok(()) => Ok(()),
            Err(AsterError::ValidationError(_)) => Err(TreeAttempt::Declined),
            Err(error) => Err(map_product_mutation_error(error).into()),
        }
    }

    /// Deletes a replaced file, or records the folder whose tree was just deleted. The locks rooted
    /// at the destination stay for the collection that arrives there.
    async fn finish_replacement<C>(
        &self,
        txn: &C,
        effects: &mut StorageCommitEffects,
        lock_mutation: &mut lock::WebDavLockMutation<'_, C>,
        node: &ResolvedNode,
        chain: &[LockNode],
        credentials: &LockMutationCredentials,
    ) -> Result<DeletedResource, AsterDavMutationError>
    where
        C: transaction::InTransaction + crate::db::authority::AuthorityConnection,
    {
        // Only expired locks are left below it: an active one declined the transfer.
        lock_mutation.delete_locks_rooted_below(chain).await?;
        match node {
            ResolvedNode::File(file) => {
                file_ops::delete_in_scope_on(
                    txn,
                    self.scope,
                    file.id,
                    credentials,
                    ActivitySource::Webdav,
                    &self.state.forge_stores.clock,
                )
                .await
                .map_err(map_product_mutation_error)?;
                effects.publish_storage_change(storage_change::StorageChangeEvent::new(
                    storage_change::StorageChangeKind::FileTrashed,
                    self.scope,
                    vec![file.id],
                    vec![],
                    vec![file.folder_id],
                ));
                Ok(DeletedResource::File(file.clone()))
            }
            ResolvedNode::Folder(folder) => {
                effects.publish_storage_change(storage_change::StorageChangeEvent::new(
                    storage_change::StorageChangeKind::FolderTrashed,
                    self.scope,
                    vec![],
                    vec![folder.id],
                    vec![folder.parent_id],
                ));
                effects
                    .shared()
                    .invalidate_folder_path_chains(vec![folder.id]);
                Ok(DeletedResource::Folder(folder.clone()))
            }
            ResolvedNode::Root => Err(AsterDavMutationError::FileSystem(FsError::Forbidden)),
        }
    }

    /// Gives `folder` its new place. Every URL below it changed, and a URL's Last-Modified never
    /// goes back (RFC 4918 §8.8), so every live folder and file of the tree is dated `now` unless
    /// it is already later. The number of statements does not depend on the number of files.
    async fn relocate_tree<C: sea_orm::ConnectionTrait>(
        &self,
        txn: &C,
        folder: &folder_entity::Model,
        parent_id: Option<i64>,
        name: String,
        now: DateTime<Utc>,
    ) -> crate::errors::Result<folder_entity::Model> {
        let folder_scope = match self.scope {
            WorkspaceStorageScope::Personal { user_id } => {
                folder_repo::FolderScope::Personal { user_id }
            }
            WorkspaceStorageScope::Team { team_id, .. } => {
                folder_repo::FolderScope::Team { team_id }
            }
        };
        let tree = folder_repo::find_subtree_ids(txn, folder_scope, folder.id).await?;
        let mut active: folder_entity::ActiveModel = folder.clone().into();
        active.parent_id = Set(parent_id);
        active.name = Set(name.clone());
        active.updated_at = Set(folder.updated_at.max(now));
        let mut current = active
            .update(txn)
            .await
            .map_err(|error| folder_repo::map_name_db_err(error, &name))?;
        folder_repo::advance_updated_at(txn, &tree[1..], now).await?;
        file_repo::advance_updated_at_in_folders(txn, &tree, now).await?;
        let ctx = activity::ActivityContext::actor(
            txn,
            self.scope.actor_user_id(),
            ActivitySource::Webdav,
            now,
        )
        .await?;
        let action = if folder.parent_id == current.parent_id {
            AuditAction::FolderRename
        } else {
            AuditAction::FolderMove
        };
        activity::folder_changed(txn, &ctx, folder, &mut current, action).await?;
        Ok(current)
    }
}
