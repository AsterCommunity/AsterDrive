//! `DavLockSystem` for Drive's lock store.
//!
//! Forge decides who may use, refresh or remove a lock; this port supplies the facts. A lock's
//! creator is the user who took it through WebDAV, and its place is found by entity ids.

use std::time::{Duration, SystemTime};

use aster_forge_db::transaction;
use aster_forge_webdav::{
    DavBackendError, DavBackendErrorKind, DavLock, DavLockAcquireRequest, DavLockAcquireResult,
    DavLockError, DavLockPreflightError, DavLockRemoval, DavLockRenewal, DavLockSystem, DavPath,
    FsError, LsFuture,
};

use super::*;
use crate::services::files::lock::{
    LockAcquireCommand, LockMutationCredentials, acquire_after_namespace_lock_on,
};
use crate::services::workspace::storage::{EmptyFileNameMode, PreparedEmptyFile};
use aster_drive_model::types::{LockMode, LockOrigin};

impl DavLockSystem for DbLockSystem {
    fn now(&self) -> Result<SystemTime, DavBackendError> {
        self.plain_read_time(DavBackendError::new(DavBackendErrorKind::Internal))
            .map(SystemTime::from)
    }

    fn prepare_lock(&self, _path: &DavPath) -> LsFuture<'_, Result<(), DavLockPreflightError>> {
        Box::pin(async move {
            self.ensure_lock_quota(
                self.state.writer_db(),
                self.plain_read_time(DavLockPreflightError::GeneralFailure)?,
            )
            .await
        })
    }

    fn lock<'a>(
        &'a self,
        request: DavLockAcquireRequest<'a>,
    ) -> LsFuture<'a, Result<DavLockAcquireResult, DavLockError>> {
        let path = request.path;
        let shared = request.shared;
        let deep = request.deep;
        let creator = request.creator().clone();
        // The parent's locks of a lock that creates a resource are checked with the request's own
        // credentials, in the transaction that creates it.
        let credentials = LockMutationCredentials::WebDav(request.credentials().clone());
        let path_str = normalize_path(path);
        let path_owned = path.clone();
        let owner_clone = request.owner.cloned();
        let timeout_dur = request.timeout;

        Box::pin(async move {
            let owner_xml = owner_clone
                .as_ref()
                .map(serialize_element)
                .transpose()
                .map_err(|error| {
                    tracing::warn!(error = %error, path = %path_str, "failed to serialize WebDAV lock owner XML");
                    DavLockError::Backend
                })?;
            let owner_info = owner_xml.map(|xml| {
                crate::services::files::lock::ResourceLockOwnerInfo::Webdav(
                    crate::services::files::lock::WebdavLockOwnerInfo { xml },
                )
            });
            let timeout = timeout_dur
                .map(chrono::Duration::from_std)
                .transpose()
                .map_err(|error| {
                    tracing::warn!(error = %error, path = %path_str, "invalid WebDAV lock timeout");
                    DavLockError::Backend
                })?;
            let initially_resolved = resolve_path_to_entity(
                self.state.writer_db(),
                self.scope,
                self.root_folder_id,
                &path_owned,
            )
            .await
            .map_err(|error| {
                tracing::warn!(error = ?error, path = %path_str, "failed to resolve WebDAV lock target");
                DavLockError::Backend
            })?;
            let mut prepared_empty = if path_owned.is_collection() {
                if initially_resolved == LockPathTarget::Missing {
                    return Err(DavLockError::NotFound);
                }
                None
            } else if initially_resolved == LockPathTarget::Missing {
                let (parent_id, filename) = path_resolver::resolve_parent_in_scope(
                    self.state.writer_db(),
                    self.scope,
                    &path_owned,
                    self.root_folder_id,
                )
                .await
                .map_err(|error| match error {
                    FsError::NotFound => DavLockError::ParentMissing,
                    error => {
                        tracing::warn!(error = ?error, path = %path_str, "failed to resolve WebDAV lock-null parent");
                        DavLockError::Backend
                    }
                })?;
                Some(
                    PreparedEmptyFile::prepare(
                        self.scope,
                        parent_id,
                        &filename,
                        EmptyFileNameMode::Exact,
crate::services::workspace::activity::ActivitySource::Webdav,
)
                    .map_err(|error| {
                        tracing::warn!(error = %error, path = %path_str, "failed to stage WebDAV lock-null resource");
                        DavLockError::Backend
                    })?,
                )
            } else {
                None
            };

            let workspace = lock_workspace(self.scope);
            let (model, target, created) = loop {
                // Before BEGIN: a SQLite write transaction holds the writer lock from its start, so
                // two cannot be open at once.
                #[cfg(test)]
                let lock_transaction_test_barrier = self
                    .lock_transaction_test_barrier
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .take();
                #[cfg(test)]
                if let Some(barrier) = lock_transaction_test_barrier {
                    barrier.wait().await;
                }
                let transaction_result =
                    transaction::with_transaction(self.state.writer_db(), async |txn| {
                    let namespace = crate::services::files::lock::lock_workspace_for_mutation_on(
                        txn, workspace,
                    )
                    .await?;
                    let request = crate::services::workspace::scope::authorize_workspace_on(
                        txn, self.scope, crate::services::workspace::scope::WorkspaceOperation::ManageLock, &self.access_constraints, &self.state.forge_stores.clock,
                    ).await?;
                    // The request's decision time, read after the namespace and authorization locks.
                    let now = request.now();
                    self.ensure_lock_quota(txn, now)
                        .await
                        .map_err(|error| match error {
                            DavLockPreflightError::LimitExceeded => {
                                LockAcquireTransactionError::LimitExceeded
                            }
                            DavLockPreflightError::GeneralFailure => {
                                LockAcquireTransactionError::Product(
                                    crate::errors::AsterError::internal_error(
                                        "failed to enforce WebDAV lock quota",
                                    ),
                                )
                            }
                        })?;
                    let resolved =
                        resolve_path_to_entity(txn, self.scope, self.root_folder_id, &path_owned)
                            .await
                            .map_err(|error| {
                                crate::errors::AsterError::internal_error(format!(
                                    "failed to re-resolve WebDAV lock target: {error:?}"
                                ))
                            })?;
                    let (target, created) = match resolved {
                        LockPathTarget::Missing => {
                            let Some(prepared) = prepared_empty.as_ref() else {
                                return Err(LockAcquireTransactionError::TargetBecameMissing);
                            };
                            let _usage = crate::services::workspace::storage::lock_storage_usage(
                                txn, self.scope,
                            )
                            .await
                            .map_err(LockAcquireTransactionError::from)?;
                            crate::services::files::lock::enforce_collection_membership_mutation_on(
                                txn,
                                workspace,
                                prepared.folder_id(),
                                &credentials, &self.state.forge_stores.clock,
                            )
                            .await
                            .map_err(LockAcquireTransactionError::from_parent_check)?;
                            let prepared = prepared
                                .resolve_policy_on(&self.state, txn)
                                .await
                                .map_err(LockAcquireTransactionError::from)?;
                            let blob = prepared
                                .persist_blob_on(txn, now)
                                .await
                                .map_err(LockAcquireTransactionError::from)?;
                            let created = prepared
                                .create_file_on(txn, &blob, &credentials, &self.state.forge_stores.clock)
                                .await
                                .map_err(LockAcquireTransactionError::from_parent_check)?;
                            (
                                LockTarget {
                                    workspace,
                                    root: LockRoot::File {
                                        file_id: created.id,
                                    },
                                    depth: if deep {
                                        LockDepth::Infinity
                                    } else {
                                        LockDepth::Resource
                                    },
                                },
                                Some(created),
                            )
                        }
                        resolved => (
                            webdav_lock_target(self.scope, self.root_folder_id, resolved, deep),
                            None,
                        ),
                    };
                    let model = acquire_after_namespace_lock_on(
                        txn,
                        namespace,
                        LockAcquireCommand {
                            target,
                            mode: if shared {
                                LockMode::Shared
                            } else {
                                LockMode::Exclusive
                            },
                            origin: LockOrigin::WebDav,
                            holder_user_id: Some(self.scope.actor_user_id()),
                            owner_info: owner_info.clone(),
                            timeout,
                            presentation_path: Some(path_str.clone()),
                        }, request.clock(),
                    )
                    .await
                    .map_err(LockAcquireTransactionError::from)?;
                    Ok::<_, LockAcquireTransactionError>((model, target, created))
                    })
                    .await;
                match transaction_result {
                    Ok(result) => break result,
                    Err(LockAcquireTransactionError::TargetBecameMissing) => {
                        if path_owned.is_collection() {
                            return Err(DavLockError::NotFound);
                        }
                        let (parent_id, filename) = path_resolver::resolve_parent_in_scope(
                            self.state.writer_db(),
                            self.scope,
                            &path_owned,
                            self.root_folder_id,
                        )
                        .await
                        .map_err(|error| match error {
                            FsError::NotFound => DavLockError::ParentMissing,
                            error => {
                                tracing::warn!(error = ?error, path = %path_str, "failed to resolve raced WebDAV lock-null parent");
                                DavLockError::Backend
                            }
                        })?;
                        prepared_empty = Some(
                            PreparedEmptyFile::prepare(
                                self.scope,
                                parent_id,
                                &filename,
                                EmptyFileNameMode::Exact,
crate::services::workspace::activity::ActivitySource::Webdav,
)
                            .map_err(|error| {
                                tracing::warn!(error = %error, path = %path_str, "failed to stage raced WebDAV lock-null resource");
                                DavLockError::Backend
                            })?,
                        );
                    }
                    Err(LockAcquireTransactionError::LimitExceeded) => {
                        return Err(DavLockError::LimitExceeded);
                    }
                    Err(LockAcquireTransactionError::ParentLocked(fact)) => {
                        return Err(DavLockError::ParentLocked {
                            lock_root: response_lock_root(
                                self.state.writer_db(),
                                self.scope,
                                self.root_folder_id,
                                fact.lock_id,
                            )
                            .await,
                            token_submitted: fact.token_submitted,
                        });
                    }
                    Err(LockAcquireTransactionError::Product(error)) => {
                        if let Some(fact) = error.blocking_lock() {
                            return Err(DavLockError::Conflict(Box::new(
                                self.conflicting_lock(fact.lock_id, &path_owned, shared, deep)
                                    .await?,
                            )));
                        }
                        // A read-only account may not lock: 403 like any refused permission.
                        if error.api_error_code()
                            == crate::api::api_error_code::ApiErrorCode::WebdavAccessReadOnly
                            || matches!(error, crate::errors::AsterError::AuthForbidden(_))
                        {
                            return Err(DavLockError::Forbidden);
                        }
                        tracing::warn!(error = %error, path = %path_str, "failed to acquire WebDAV lock");
                        return Err(DavLockError::Backend);
                    }
                }
            };
            if let Some(created) = &created {
                if let Some(prepared) = &prepared_empty {
                    prepared.publish_created(&self.state, created);
                } else {
                    tracing::warn!(
                        file_id = created.id,
                        path = %path_str,
                        "committed WebDAV lock-null resource has no prepared storage event context"
                    );
                }
            }
            if let Some((entity_type, entity_id)) = target.root.entity() {
                self.log_lock_action(entity_type, entity_id, true).await;
            }
            Ok(DavLockAcquireResult {
                lock: DavLock {
                    token: model.token,
                    path: Box::new(path_owned),
                    creator: Some(creator),
                    owner: owner_clone.map(Box::new),
                    timeout_at: model.timeout_at.map(SystemTime::from),
                    timeout: timeout_dur,
                    shared,
                    deep,
                },
                resource_existed: created.is_none(),
            })
        })
    }

    fn unlock<'a>(&'a self, removal: DavLockRemoval<'a>) -> LsFuture<'a, Result<(), DavLockError>> {
        Box::pin(async move {
            let lock = self
                .mutate_token(
                    removal.path(),
                    removal.token(),
                    crate::services::files::lock::AuthorizedLockMutation::Release,
                )
                .await?;
            if let (Some(kind), Some(id)) = (lock.entity_type(), lock.entity_id()) {
                self.log_lock_action(kind, id, false).await;
            }
            Ok(())
        })
    }

    fn refresh<'a>(
        &'a self,
        renewal: DavLockRenewal<'a>,
        timeout: Option<Duration>,
    ) -> LsFuture<'a, Result<DavLock, DavLockError>> {
        Box::pin(async move {
            let lock_timeout = timeout
                .map(chrono::Duration::from_std)
                .transpose()
                .map_err(|_| DavLockError::Backend)?;
            let lock = self
                .mutate_token(
                    renewal.path(),
                    renewal.token(),
                    crate::services::files::lock::AuthorizedLockMutation::Refresh {
                        timeout: lock_timeout,
                    },
                )
                .await?;
            // The response's display time, after the refresh committed.
            let mut result = model_to_dav_lock(&lock, self.plain_read_time(DavLockError::Backend)?);
            result.path = Box::new(renewal.path().clone());
            result.timeout = timeout;
            Ok(result)
        })
    }

    fn discover(&self, path: &DavPath) -> LsFuture<'_, Result<Vec<DavLock>, DavBackendError>> {
        let path = path.clone();
        Box::pin(async move { self.locks_on(&path, false).await })
    }

    fn discover_members<'a>(
        &'a self,
        collection: &'a DavPath,
    ) -> LsFuture<'a, Result<Vec<DavLock>, DavBackendError>> {
        Box::pin(async move { self.locks_of_members(collection).await })
    }

    fn conflicting_locks(
        &self,
        path: &DavPath,
        deep: bool,
    ) -> LsFuture<'_, Result<Vec<DavLock>, DavBackendError>> {
        let path = path.clone();
        Box::pin(async move { self.locks_on(&path, deep).await })
    }
}
