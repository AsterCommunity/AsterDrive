//! The lock side of one WebDAV mutation transaction.
//!
//! A mutation takes the workspace's lock namespace first. Every writer of the workspace takes that
//! row before it changes a folder, a file or a lock, so once it is held neither the tree nor the
//! locks change under the transaction. The lock rows are then locked, the decision time is read
//! once after them, and every lock decision and lock change of the mutation works on that one set,
//! by entity ids. A path spelled differently from the stored names (case, Unicode form) reaches the
//! same ids, so it meets the same locks.

use aster_drive_model::entities::resource_lock_namespace;
use aster_drive_model::types::{EntityType, LockDepth, LockRootKind};
use aster_forge_webdav::DavPath;
use chrono::{DateTime, Utc};
use sea_orm::{ActiveModelTrait, IntoActiveModel, Set};

use super::{
    LockPathTarget, dav_path_ancestors, lock_target_entity, lock_workspace, resolve_path_to_entity,
    root_lock_target,
};
use crate::db::repository::{lock_namespace_repo, lock_repo};
use crate::errors::BlockingLockFact;
use crate::services::files::lock::{
    LockMutationCredentials, LockNode, LockRoot, RootedLock, load_chain_on, root_locks_on,
};
use crate::services::workspace::storage::WorkspaceStorageScope;
use crate::webdav::backend::AsterDavMutationError;

pub(crate) struct WebDavLockMutation<'a, C: aster_forge_db::transaction::InTransaction> {
    db: &'a C,
    scope: WorkspaceStorageScope,
    root_folder_id: Option<i64>,
    namespace: aster_forge_db::lock::Locked<'a, resource_lock_namespace::Model>,
    /// The locks of the namespace, placed in the tree as it was before this mutation wrote.
    locks: Vec<RootedLock>,
    /// The decision time, read once after the lock rows were locked.
    now: Option<DateTime<Utc>>,
    projection_changed: bool,
}

fn backend_error(error: &crate::errors::AsterError, action: &'static str) -> AsterDavMutationError {
    tracing::warn!(%error, action, "WebDAV mutation lock state failed");
    AsterDavMutationError::Backend
}

impl<'a, C: aster_forge_db::transaction::InTransaction> WebDavLockMutation<'a, C> {
    /// Takes the workspace's lock namespace: the first lock of every WebDAV mutation.
    pub(crate) async fn begin(
        db: &'a C,
        scope: WorkspaceStorageScope,
        root_folder_id: Option<i64>,
        clock: &aster_forge_db::clock::Clock,
    ) -> Result<Self, AsterDavMutationError> {
        let namespace = crate::services::files::lock::lock_workspace_for_mutation_on(
            db,
            lock_workspace(scope),
            clock,
        )
        .await
        .map_err(|error| backend_error(&error, "lock the namespace"))?;
        Ok(Self {
            db,
            scope,
            root_folder_id,
            namespace,
            locks: Vec::new(),
            now: None,
            projection_changed: false,
        })
    }

    /// Locks the rows on the way to `path`, so that a LOCK of one of them waits for this mutation.
    pub(crate) async fn lock_ancestor_entities(
        &self,
        path: &DavPath,
    ) -> Result<(), AsterDavMutationError> {
        let target = path.as_str();
        for ancestor in dav_path_ancestors(path) {
            match resolve_path_to_entity(self.db, self.scope, self.root_folder_id, &ancestor).await
            {
                Ok(LockPathTarget::Entity(entity_type, entity_id)) => {
                    lock_target_entity(self.db, entity_type.into(), entity_id)
                        .await
                        .map_err(|error| backend_error(&error, "lock an ancestor"))?;
                }
                Ok(LockPathTarget::Root) => {
                    let (entity_type, entity_id) =
                        root_lock_target(self.scope, self.root_folder_id);
                    lock_target_entity(self.db, entity_type, entity_id)
                        .await
                        .map_err(|error| backend_error(&error, "lock the mount root"))?;
                }
                Ok(LockPathTarget::Missing)
                    if ancestor.as_str().trim_end_matches('/') == target.trim_end_matches('/') => {}
                Ok(LockPathTarget::Missing) => return Err(AsterDavMutationError::Conflict),
                Err(error) => return Err(AsterDavMutationError::FileSystem(error)),
            }
        }
        Ok(())
    }

    /// Locks the lock rows and returns the decision time, read after them. Call it after the
    /// mutation's last row lock and before its first lock decision; the mutation dates its writes
    /// with the same time.
    pub(crate) async fn load_locks(
        &mut self,
        clock: &aster_forge_db::clock::Clock,
    ) -> Result<DateTime<Utc>, AsterDavMutationError> {
        let rows = lock_repo::find_all_by_namespace_for_update(self.db, self.namespace.id)
            .await
            .map_err(|error| backend_error(&error, "lock the lock rows"))?;
        let now = clock.now(&self.namespace).map_err(|error| {
            tracing::warn!(%error, "WebDAV mutation has no clock reading");
            AsterDavMutationError::Backend
        })?;
        self.locks = root_locks_on(self.db, rows)
            .await
            .map_err(|error| backend_error(&error, "place the locks"))?;
        self.now = Some(now);
        Ok(now)
    }

    /// The nodes from the workspace root to the resource at `path`, or `None` for an unmapped
    /// URL, which is no lock target.
    pub(crate) async fn target(
        &self,
        path: &DavPath,
    ) -> Result<Option<Vec<LockNode>>, AsterDavMutationError> {
        let root = match resolve_path_to_entity(self.db, self.scope, self.root_folder_id, path)
            .await
            .map_err(AsterDavMutationError::FileSystem)?
        {
            LockPathTarget::Missing => return Ok(None),
            LockPathTarget::Entity(EntityType::File, file_id) => LockRoot::File { file_id },
            LockPathTarget::Entity(EntityType::Folder, folder_id) => LockRoot::Folder { folder_id },
            LockPathTarget::Root => self
                .root_folder_id
                .map_or(LockRoot::WorkspaceRoot, |folder_id| LockRoot::Folder {
                    folder_id,
                }),
        };
        load_chain_on(self.db, root)
            .await
            .map(Some)
            .map_err(|error| backend_error(&error, "place the target"))
    }

    /// Fails with the blocking lock unless `credentials` may change the resource at `path` (and,
    /// at depth infinity, everything below it). One call is one target.
    pub(crate) async fn ensure_unlocked(
        &self,
        credentials: &LockMutationCredentials,
        path: &DavPath,
        depth: LockDepth,
    ) -> Result<(), AsterDavMutationError> {
        match self.target(path).await? {
            Some(chain) => self.ensure_chain_unlocked(credentials, &chain, depth).await,
            None => Ok(()),
        }
    }

    /// [`Self::ensure_unlocked`] for the parent collection of `path`, which is never deep.
    pub(crate) async fn ensure_parent_unlocked(
        &self,
        credentials: &LockMutationCredentials,
        path: &DavPath,
    ) -> Result<(), AsterDavMutationError> {
        match path.parent() {
            Some(parent) => {
                self.ensure_unlocked(credentials, &parent, LockDepth::Resource)
                    .await
            }
            None => Ok(()),
        }
    }

    /// The decision for one target given by its nodes.
    pub(crate) async fn ensure_chain_unlocked(
        &self,
        credentials: &LockMutationCredentials,
        chain: &[LockNode],
        depth: LockDepth,
    ) -> Result<(), AsterDavMutationError> {
        let Some(now) = self.now else {
            tracing::warn!("WebDAV lock decision before the lock rows were loaded");
            return Err(AsterDavMutationError::Backend);
        };
        let locks = self
            .locks
            .iter()
            .filter(|rooted| rooted.concerns(chain, depth))
            .cloned()
            .collect::<Vec<_>>();
        let Some(blocking) = credentials.blocking_lock(chain, depth, &locks, now) else {
            return Ok(());
        };
        Err(AsterDavMutationError::Locked(BlockingLockFact {
            lock_id: blocking.rooted.lock.id,
            refusal: blocking.refusal,
        }))
    }

    /// Whether a lock that is still active is rooted strictly below `chain`.
    pub(crate) fn has_active_lock_below(&self, chain: &[LockNode]) -> bool {
        self.locks.iter().any(|rooted| {
            rooted.root.len() > chain.len()
                && rooted.root.starts_with(chain)
                && self.now.is_none_or(|now| rooted.is_active(now))
        })
    }

    /// Deletes the locks rooted at `chain` or below it: a moved or deleted resource takes no lock
    /// with it (RFC 4918 §7.6).
    pub(crate) async fn delete_locks_rooted_in(
        &mut self,
        chain: &[LockNode],
    ) -> Result<(), AsterDavMutationError> {
        self.delete_where(|root| root.starts_with(chain)).await
    }

    /// Deletes the locks rooted strictly below `chain` and keeps those rooted at it.
    pub(crate) async fn delete_locks_rooted_below(
        &mut self,
        chain: &[LockNode],
    ) -> Result<(), AsterDavMutationError> {
        self.delete_where(|root| root.len() > chain.len() && root.starts_with(chain))
            .await
    }

    async fn delete_where(
        &mut self,
        selected: impl Fn(&[LockNode]) -> bool,
    ) -> Result<(), AsterDavMutationError> {
        let mut kept = Vec::with_capacity(self.locks.len());
        for rooted in std::mem::take(&mut self.locks) {
            if selected(&rooted.root) {
                lock_repo::delete_by_id(self.db, rooted.lock.id)
                    .await
                    .map_err(|error| backend_error(&error, "delete a lock"))?;
                self.projection_changed = true;
            } else {
                kept.push(rooted);
            }
        }
        self.locks = kept;
        Ok(())
    }

    /// Moves the locks rooted at `chain` to `root`, the resource that now stands at `path`: a lock
    /// on a URL stays with the URL when another resource replaces it (RFC 4918 §7.6).
    pub(crate) async fn rebind_locks_rooted_at(
        &mut self,
        chain: &[LockNode],
        root: LockRoot,
        path: &DavPath,
    ) -> Result<(), AsterDavMutationError> {
        let (kind, folder_id, file_id) = root.persistence_parts();
        if kind == LockRootKind::WorkspaceRoot {
            return Err(AsterDavMutationError::Backend);
        }
        for rooted in self.locks.iter().filter(|rooted| rooted.root == chain) {
            let mut active = rooted.lock.clone().into_active_model();
            active.root_kind = Set(kind);
            active.root_folder_id = Set(folder_id);
            active.root_file_id = Set(file_id);
            active.lockroot_path = Set(Some(path.as_str().to_owned()));
            active.update(self.db).await.map_err(|error| {
                backend_error(&crate::errors::AsterError::from(error), "rebind a lock")
            })?;
            self.projection_changed = true;
        }
        Ok(())
    }

    /// Marks the namespace changed when this mutation deleted or moved a lock.
    pub(crate) async fn finish(self) -> Result<(), AsterDavMutationError> {
        if self.projection_changed {
            // Only a mutation that loaded the lock rows changes them, so the decision time is set.
            let Some(now) = self.now else {
                tracing::warn!("WebDAV lock namespace advanced before the lock rows were loaded");
                return Err(AsterDavMutationError::Backend);
            };
            lock_namespace_repo::increment_generation(self.db, &self.namespace, now)
                .await
                .map_err(|error| backend_error(&error, "advance the namespace generation"))?;
        }
        Ok(())
    }
}
