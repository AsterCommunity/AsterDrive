//! Which locks a WebDAV path meets, decided by entity ids, and how the mount shows them.
//!
//! A lock rooted outside the mount is an ordinary lock here: it protects what it covers inside the
//! mount, and its creator can use it with its token. The mount shows it rooted at `/` and without
//! its owner, so a response never names a path or owner the mount cannot see.

use std::time::SystemTime;

use aster_drive_model::entities::resource_lock;
use aster_drive_model::types::LockDepth;
use aster_forge_db::transaction;
use aster_forge_webdav::{
    DavBackendError, DavBackendErrorKind, DavLock, DavLockError, DavLockScope, DavPath,
    DavTreeDepth, encode_href,
};
use sea_orm::ConnectionTrait;

use super::*;
use crate::services::files::lock::{
    LockNode, LockRoot, RootedLock, dav_lock_depth, dav_lock_scope, load_chain_on, root_locks_on,
    webdav_creator,
};

fn internal(error: &crate::errors::AsterError, action: &'static str) -> DavBackendError {
    tracing::warn!(%error, action, "WebDAV lock lookup failed");
    DavBackendError::new(DavBackendErrorKind::Internal)
}

/// The nodes from the workspace root to the resource at `path`; `None` for an unmapped URL.
pub(super) async fn target_chain<C: ConnectionTrait>(
    db: &C,
    scope: WorkspaceStorageScope,
    root_folder_id: Option<i64>,
    path: &DavPath,
) -> crate::errors::Result<Option<Vec<LockNode>>> {
    let root = match resolve_path_to_entity(db, scope, root_folder_id, path).await {
        Ok(LockPathTarget::Missing) => return Ok(None),
        Ok(LockPathTarget::Entity(EntityType::File, file_id)) => LockRoot::File { file_id },
        Ok(LockPathTarget::Entity(EntityType::Folder, folder_id)) => LockRoot::Folder { folder_id },
        Ok(LockPathTarget::Root) => root_folder_id.map_or(LockRoot::WorkspaceRoot, |folder_id| {
            LockRoot::Folder { folder_id }
        }),
        Err(error) => {
            return Err(crate::errors::AsterError::internal_error(format!(
                "failed to resolve a WebDAV lock target: {error:?}"
            )));
        }
    };
    load_chain_on(db, root).await.map(Some)
}

impl DbLockSystem {
    /// Every lock of the workspace, placed in the tree. A fixed number of queries per tree level,
    /// never one per lock or per member.
    async fn workspace_locks(&self) -> Result<Vec<RootedLock>, DavBackendError> {
        let db = self.state.writer_db();
        let Some(namespace) = find_lock_namespace(db, self.scope)
            .await
            .map_err(|error| internal(&error, "find the namespace"))?
        else {
            return Ok(Vec::new());
        };
        let rows = lock_repo::find_all_by_namespace(db, namespace.id)
            .await
            .map_err(|error| internal(&error, "read the locks"))?;
        root_locks_on(db, rows)
            .await
            .map_err(|error| internal(&error, "place the locks"))
    }

    /// The locks that protect `path` or, at depth infinity, anything below it. An unmapped URL meets the
    /// depth-infinity locks of its ancestors only: creating it changes its parent, whose own locks
    /// are a separate target.
    pub(super) async fn locks_on(
        &self,
        path: &DavPath,
        depth: LockDepth,
    ) -> Result<Vec<DavLock>, DavBackendError> {
        let db = self.state.writer_db();
        let target = target_chain(db, self.scope, self.root_folder_id, path)
            .await
            .map_err(|error| internal(&error, "place the target"))?;
        let parent = match (&target, path.parent()) {
            (None, Some(parent)) => target_chain(db, self.scope, self.root_folder_id, &parent)
                .await
                .map_err(|error| internal(&error, "place the parent"))?,
            _ => None,
        };
        let locks = self.workspace_locks().await?;
        let selected = locks.iter().filter(|rooted| match (&target, &parent) {
            (Some(chain), _) => rooted.concerns(chain, depth),
            (None, Some(parent)) => {
                rooted.lock.depth == LockDepth::Infinity && parent.starts_with(&rooted.root)
            }
            (None, None) => false,
        });
        self.dav_locks(selected).await
    }

    /// The locks that cover `collection` or one of its direct members, each once.
    pub(super) async fn locks_of_members(
        &self,
        collection: &DavPath,
    ) -> Result<Vec<DavLock>, DavBackendError> {
        let db = self.state.writer_db();
        let Some(chain) = target_chain(db, self.scope, self.root_folder_id, collection)
            .await
            .map_err(|error| internal(&error, "place the collection"))?
        else {
            return Ok(Vec::new());
        };
        self.locks_of_members_of_chain(&chain).await
    }

    /// The locks that cover the collection with `chain`, or one of its direct members, each once.
    async fn locks_of_members_of_chain(
        &self,
        chain: &[LockNode],
    ) -> Result<Vec<DavLock>, DavBackendError> {
        let locks = self.workspace_locks().await?;
        let selected = locks.iter().filter(|rooted| {
            let covers_collection = rooted.concerns(chain, LockDepth::Resource);
            let on_member = rooted.root.len() == chain.len() + 1 && rooted.root.starts_with(chain);
            covers_collection || on_member
        });
        self.dav_locks(selected).await
    }

    async fn dav_locks<'l>(
        &self,
        locks: impl Iterator<Item = &'l RootedLock>,
    ) -> Result<Vec<DavLock>, DavBackendError> {
        let db = self.state.writer_db();
        let now = self.plain_read_time(DavBackendError::new(DavBackendErrorKind::Internal))?;
        let mut result = Vec::new();
        for rooted in locks {
            result.push(
                self.dav_lock(db, &rooted.lock, now)
                    .await
                    .map_err(|error| internal(&error, "project a lock"))?,
            );
        }
        Ok(result)
    }

    /// `lock` as this mount shows it.
    pub(super) async fn dav_lock<C: ConnectionTrait>(
        &self,
        db: &C,
        lock: &resource_lock::Model,
        now: chrono::DateTime<chrono::Utc>,
    ) -> crate::errors::Result<DavLock> {
        Ok(
            match canonical::project_lock_on(db, self.scope, self.root_folder_id, lock).await? {
                Some(projected) => model_to_dav_lock(&projected, now),
                None => DavLock {
                    path: Box::new(DavPath::root()),
                    owner: None,
                    ..model_to_dav_lock(lock, now)
                },
            },
        )
    }

    /// The lock a refused LOCK conflicts with, for its 423.
    pub(super) async fn conflicting_lock(
        &self,
        lock_id: i64,
        path: &DavPath,
        scope: DavLockScope,
        depth: DavTreeDepth,
    ) -> Result<DavLock, DavLockError> {
        let db = self.state.writer_db();
        let now = self.plain_read_time(DavLockError::Backend)?;
        match lock_repo::find_by_id(db, lock_id).await {
            Ok(Some(lock)) => self.dav_lock(db, &lock, now).await.map_err(|error| {
                tracing::warn!(%error, "failed to project the conflicting lock");
                DavLockError::Backend
            }),
            // Released meanwhile: the request still conflicted when it was decided.
            Ok(None) => Ok(dav_lock_conflict_for_request(path, scope, depth)),
            Err(error) => {
                tracing::warn!(%error, "failed to load the conflicting lock");
                Err(DavLockError::Backend)
            }
        }
    }

    /// Removes or refreshes the lock with `token` for a request to `path`, after Forge allowed
    /// the request. In the transaction, after the namespace and lock rows are locked, the lock must
    /// still exist, be unexpired and cover `path`; otherwise `TokenMismatch`.
    pub(super) async fn mutate_token(
        &self,
        path: &DavPath,
        token: &str,
        mutation: crate::services::files::lock::AuthorizedLockMutation,
    ) -> Result<resource_lock::Model, DavLockError> {
        fn refused(error: crate::errors::AsterError) -> DavLockError {
            match error {
                crate::errors::AsterError::AuthForbidden(_) => DavLockError::Forbidden,
                crate::errors::AsterError::RecordNotFound(_)
                | crate::errors::AsterError::FileNotFound(_)
                | crate::errors::AsterError::FolderNotFound(_) => DavLockError::TokenMismatch,
                error => {
                    tracing::warn!(%error, "WebDAV lock change failed");
                    DavLockError::Backend
                }
            }
        }
        aster_forge_db::pause_point!("webdav_lock_change.before_transaction");
        let txn = transaction::begin(self.state.writer_db())
            .await
            .map_err(|_| DavLockError::Backend)?;
        // A mutating authorization locks the workspace's namespace first, so the tree and the
        // locks stay as they are for the rest of this transaction.
        let access = crate::services::workspace::scope::authorize_workspace_on(
            &txn,
            self.scope,
            crate::services::workspace::scope::WorkspaceOperation::ManageLock,
            &self.access_constraints,
            &self.state.forge_stores.clock,
        )
        .await
        .map_err(refused)?;
        let current = lock_repo::find_by_token(&txn, token)
            .await
            .map_err(refused)?
            .ok_or(DavLockError::TokenMismatch)?;
        let lock_chain = load_chain_on(&txn, LockRoot::from_model(&current).map_err(refused)?)
            .await
            .map_err(refused)?;
        let target = target_chain(&txn, self.scope, self.root_folder_id, path)
            .await
            .map_err(refused)?
            .ok_or(DavLockError::TokenMismatch)?;
        let covers = target.starts_with(&lock_chain)
            && (current.depth == LockDepth::Infinity || target.len() == lock_chain.len());
        if !covers {
            return Err(DavLockError::TokenMismatch);
        }
        let grant = access.for_resource_lock(current).await.map_err(refused)?;
        let lock = crate::services::files::lock::mutate_authorized_lock_on(grant, mutation)
            .await
            .map_err(refused)?;
        transaction::commit(txn)
            .await
            .map_err(|_| DavLockError::Backend)?;
        Ok(lock)
    }
}

/// `lock` with the root path it already carries, for a mount that sees it.
pub(super) fn model_to_dav_lock(
    lock: &resource_lock::Model,
    now: chrono::DateTime<chrono::Utc>,
) -> DavLock {
    let dav_path = DavPath::new(&encode_href(lock.path())).unwrap_or_else(|_| DavPath::root());
    DavLock {
        token: lock.token.clone(),
        path: Box::new(dav_path),
        creator: webdav_creator(lock),
        owner: stored_owner(lock),
        timeout_at: lock.timeout_at.map(SystemTime::from),
        // The remaining time for the `Timeout` header, relative to the request's decision time.
        timeout: lock
            .timeout_at
            .map(|t| (t - now).to_std().unwrap_or(std::time::Duration::ZERO)),
        scope: dav_lock_scope(lock.mode),
        depth: dav_lock_depth(lock.depth),
    }
}

impl super::TargetLocks for DbLockSystem {
    async fn member_locks_of(
        &self,
        collection: &crate::webdav::backend::ResolvedTarget,
    ) -> Result<Vec<DavLock>, DavBackendError> {
        let crate::webdav::backend::TargetNode::Found { chain, .. } = collection.node() else {
            return Ok(Vec::new());
        };
        let mut locks = self.locks_of_members_of_chain(chain).await?;
        // An expired lock is gone (RFC 4918 §6.6), as Forge's `member_locks` drops it.
        let now = SystemTime::from(
            self.plain_read_time(DavBackendError::new(DavBackendErrorKind::Internal))?,
        );
        locks.retain(|lock| lock.timeout_at.is_none_or(|timeout_at| timeout_at > now));
        Ok(locks)
    }
}
