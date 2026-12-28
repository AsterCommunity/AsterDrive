//! WebDAV lock mutation guard serialized with LOCK acquisition.

use super::*;

/// Serializes mutation preconditions with LOCK acquisition on the target and every materialized
/// ancestor lock root.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LockMutationAncestorError {
    Conflict,
    Backend,
}

pub(crate) struct WebDavLockMutation<'a, C: aster_forge_db::transaction::InTransaction> {
    db: &'a C,
    clock: aster_forge_db::clock::Clock,
    namespace: resource_lock_namespace::Model,
    projection_changed: bool,
    // 事务内、变更前的 canonical 投影。删除/覆盖后路径可能已不可解析，
    // 仍按这些已验证的锁 ID 清理/重绑定，绝不重新用历史 path 全局选锁。
    projected_before: Vec<resource_lock::Model>,
}

impl<'a, C: aster_forge_db::transaction::InTransaction> WebDavLockMutation<'a, C> {
    pub(crate) async fn begin(
        db: &'a C,
        scope: WorkspaceStorageScope,
        clock: &aster_forge_db::clock::Clock,
    ) -> Result<Self, LockMutationAncestorError> {
        let (workspace_type, workspace_id) = lock_workspace(scope).persistence_key();
        let namespace = lock_namespace_repo::ensure_and_lock(
            db,
            workspace_type,
            workspace_id,
            clock,
        )
        .await
        .map_err(|error| {
            tracing::warn!(error = %error, ?scope, "failed to lock WebDAV resource-lock namespace");
            LockMutationAncestorError::Backend
        })?;
        Ok(Self {
            db,
            clock: clock.clone(),
            namespace,
            projection_changed: false,
            projected_before: Vec::new(),
        })
    }

    pub(crate) fn namespace_id(&self) -> i64 {
        self.namespace.id
    }

    pub(crate) async fn lock_ancestor_entities(
        &mut self,
        scope: WorkspaceStorageScope,
        root_folder_id: Option<i64>,
        path: &DavPath,
    ) -> Result<(), LockMutationAncestorError> {
        let projected = canonical::projected_locks_on(
            self.db,
            self.namespace.id,
            scope,
            root_folder_id,
            &self.clock,
        )
        .await
        .map_err(|_| LockMutationAncestorError::Backend)?;
        self.projected_before = projected;
        let target = path.as_str();
        for ancestor in dav_path_ancestors(path) {
            match resolve_path_to_entity(self.db, scope, root_folder_id, &ancestor).await {
                Ok(LockPathTarget::Entity(entity_type, entity_id)) => {
                    lock_target_entity(self.db, entity_type.into(), entity_id)
                        .await
                        .map_err(|error| {
                            tracing::warn!(error = %error, path = %ancestor.as_str(), "failed to lock WebDAV mutation ancestor");
                            LockMutationAncestorError::Backend
                        })?;
                }
                Ok(LockPathTarget::Root) => {
                    let (entity_type, entity_id) = root_lock_target(scope, root_folder_id);
                    lock_target_entity(self.db, entity_type, entity_id)
                        .await
                        .map_err(|error| {
                            tracing::warn!(error = %error, path = %ancestor.as_str(), "failed to lock WebDAV mutation root");
                            LockMutationAncestorError::Backend
                        })?;
                }
                Ok(LockPathTarget::Missing)
                    if ancestor.as_str().trim_end_matches('/') == target.trim_end_matches('/') => {}
                Ok(LockPathTarget::Missing) => {
                    tracing::warn!(path = %ancestor.as_str(), "WebDAV mutation ancestor is missing");
                    return Err(LockMutationAncestorError::Conflict);
                }
                Err(error) => {
                    tracing::warn!(error = %error, path = %ancestor.as_str(), "failed to resolve WebDAV mutation ancestor");
                    return Err(LockMutationAncestorError::Backend);
                }
            }
        }
        Ok(())
    }

    /// Deletes roots selected from the transaction's canonical pre-mutation projection.
    pub(crate) async fn delete_rooted_locks(&mut self, path: &DavPath) -> Result<(), DavLockError> {
        let path_str = normalize_path(path);
        let locks = self.projected_before.clone();
        for lock in locks {
            if lock_path_is_under(&path_str, lock.path()) {
                delete_lock(self.db, &lock).await?;
                self.projection_changed = true;
            }
        }
        Ok(())
    }

    /// Retain the destination root's canonical lock IDs so COPY can rebind every shared lock.
    pub(crate) async fn delete_descendant_rooted_locks(
        &mut self,
        path: &DavPath,
    ) -> Result<(), DavLockError> {
        let path_str = normalize_path(path);
        let locks = self.projected_before.clone();
        for lock in locks {
            if lock.path().trim_end_matches('/') != path_str.trim_end_matches('/')
                && lock_path_is_under(&path_str, lock.path())
            {
                delete_lock(self.db, &lock).await?;
                self.projection_changed = true;
            }
        }
        Ok(())
    }

    pub(crate) async fn rebind_destination_root_locks(
        &mut self,
        path: &DavPath,
        entity_type: EntityType,
        entity_id: i64,
    ) -> Result<(), DavLockError> {
        let path_str = normalize_path(path);
        let locks = self.projected_before.clone();
        for snapshot in locks {
            if snapshot.path().trim_end_matches('/') != path_str.trim_end_matches('/') {
                continue;
            }
            let current = lock_repo::find_by_id_for_update(self.db, snapshot.id)
                .await
                .map_err(|_| {
                    DavLockError::Backend(DavBackendError::new(DavBackendErrorKind::Internal))
                })?
                .ok_or_else(|| {
                    DavLockError::Backend(DavBackendError::new(DavBackendErrorKind::Internal))
                })?;
            let mut active = current.into_active_model();
            let (kind, folder_id, file_id) = match entity_type {
                EntityType::File => (
                    aster_drive_model::types::LockRootKind::File,
                    None,
                    Some(entity_id),
                ),
                EntityType::Folder => (
                    aster_drive_model::types::LockRootKind::Folder,
                    Some(entity_id),
                    None,
                ),
            };
            active.root_kind = Set(kind);
            active.root_folder_id = Set(folder_id);
            active.root_file_id = Set(file_id);
            active.lockroot_path = Set(Some(path_str.clone()));
            active.update(self.db).await.map_err(|_| {
                DavLockError::Backend(DavBackendError::new(DavBackendErrorKind::Internal))
            })?;
            self.projection_changed = true;
        }
        Ok(())
    }

    pub(crate) async fn has_locks_rooted_below(
        &self,
        path: &DavPath,
    ) -> Result<bool, DavLockError> {
        let path_str = normalize_path(path);
        Ok(self.projected_before.iter().any(|lock| {
            lock.path().trim_end_matches('/') != path_str.trim_end_matches('/')
                && lock_path_is_under(&path_str, lock.path())
        }))
    }

    pub(crate) async fn finish(self) -> Result<(), DavLockError> {
        if self.projection_changed {
            let now = self
                .clock
                .now_unlocked(aster_forge_db::clock::WaitBound::RowLocksOf(
                    "a WebDAV lock transaction",
                ))
                .map_err(|_| {
                    DavLockError::Backend(DavBackendError::new(DavBackendErrorKind::Internal))
                })?;
            lock_namespace_repo::increment_generation(self.db, self.namespace, now)
                .await
                .map_err(|error| {
                    tracing::warn!(error = %error, "failed to advance WebDAV lock namespace generation");
                    DavLockError::Backend(DavBackendError::new(DavBackendErrorKind::Internal))
                })?;
        }
        Ok(())
    }
}
