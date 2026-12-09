//! WebDAV 子模块：`db_lock_system`。

use chrono::Utc;
use sea_orm::ConnectionTrait;

use crate::config::webdav;
use crate::db::repository::{
    file_repo, folder_repo, lock_namespace_repo, lock_repo, team_repo, user_repo,
};
use crate::runtime::PrimaryAppState;
use crate::services::files::lock::{LockRoot, LockTarget, LockWorkspace};
use crate::services::ops::audit::{self, AuditContext};
use crate::services::workspace::storage::WorkspaceStorageScope;
use crate::webdav::backend::path_resolver::{self, ResolvedNode};
use aster_drive_model::entities::{resource_lock, resource_lock_namespace};
use aster_drive_model::types::{EntityType, LockDepth, ResourceLockTargetType};
use aster_forge_webdav::{
    DavLock, DavLockPreflightError, DavLockScope, DavPath, DavTreeDepth, DavXmlFragment, FsError,
    encode_href,
};

mod canonical;
mod discovery;
mod mutation;
mod port;
use discovery::model_to_dav_lock;
pub(crate) use mutation::WebDavLockMutation;

/// The lock reads of a request on its resolved target, so they resolve nothing again.
pub(crate) trait TargetLocks: aster_forge_webdav::DavLockSystem {
    /// The active locks that cover `collection` or one of its direct members, each once.
    fn member_locks_of(
        &self,
        collection: &crate::webdav::backend::ResolvedTarget,
    ) -> impl std::future::Future<Output = Result<Vec<DavLock>, aster_forge_webdav::DavBackendError>>
    + Send;
}

#[derive(Debug)]
enum LockAcquireTransactionError {
    TargetBecameMissing,
    LimitExceeded,
    /// A lock on the parent refuses the resource this lock would create.
    ParentLocked(crate::errors::BlockingLockFact),
    Product(crate::errors::AsterError),
}

impl LockAcquireTransactionError {
    /// The parent check of a lock that creates a resource: a refusal by a lock is `ParentLocked`.
    fn from_parent_check(error: crate::errors::AsterError) -> Self {
        match error.blocking_lock() {
            Some(fact) => Self::ParentLocked(fact),
            None => Self::Product(error),
        }
    }
}

impl From<crate::errors::AsterError> for LockAcquireTransactionError {
    fn from(error: crate::errors::AsterError) -> Self {
        Self::Product(error)
    }
}

impl From<aster_forge_db::DbError> for LockAcquireTransactionError {
    fn from(error: aster_forge_db::DbError) -> Self {
        Self::Product(error.into())
    }
}

impl std::fmt::Display for LockAcquireTransactionError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::TargetBecameMissing => formatter.write_str("WebDAV LOCK target became missing"),
            Self::LimitExceeded => formatter.write_str("WebDAV active lock limit exceeded"),
            Self::ParentLocked(fact) => {
                write!(
                    formatter,
                    "WebDAV LOCK parent is locked by lock #{}",
                    fact.lock_id
                )
            }
            Self::Product(error) => std::fmt::Display::fmt(error, formatter),
        }
    }
}

/// 数据库支持的 WebDAV 锁系统
///
/// Per-request 创建（需要 user_id 做 path → entity_id 解析）
#[derive(Clone)]
pub struct DbLockSystem {
    state: PrimaryAppState,
    scope: WorkspaceStorageScope,
    access_constraints: crate::services::workspace::scope::WorkspaceAccessConstraints,
    root_folder_id: Option<i64>,
    audit_ctx: AuditContext,
    #[cfg(test)]
    lock_transaction_test_barrier:
        std::sync::Arc<std::sync::Mutex<Option<std::sync::Arc<tokio::sync::Barrier>>>>,
}

impl DbLockSystem {
    /// A lock system for the user's personal workspace, optionally confined to `root_folder_id`
    /// and its subtree. It authorizes the read once, here.
    ///
    /// # Errors
    ///
    /// Fails when the user may not read the workspace.
    pub async fn new(
        state: PrimaryAppState,
        user_id: i64,
        root_folder_id: Option<i64>,
    ) -> crate::errors::Result<Box<Self>> {
        let read = crate::services::workspace::scope::ReadGrant::authorize(
            state.writer_db(),
            WorkspaceStorageScope::Personal { user_id },
            crate::services::workspace::scope::WorkspaceAccessConstraints::for_root(root_folder_id),
            &state.forge_stores.clock,
        )
        .await?;
        let audit_ctx = AuditContext {
            user_id,
            ip_address: None,
            user_agent: None,
        };
        Ok(Self::new_with_audit(state, read, root_folder_id, audit_ctx))
    }

    /// The lock system of one request, over the workspace `read` authorizes. Its lock reads need
    /// no authorization of their own; lock writes authorize in their transaction.
    pub(crate) fn new_with_audit(
        state: PrimaryAppState,
        read: crate::services::workspace::scope::ReadGrant,
        root_folder_id: Option<i64>,
        audit_ctx: AuditContext,
    ) -> Box<Self> {
        Box::new(Self {
            state,
            scope: read.scope(),
            access_constraints: read.constraints().clone(),
            root_folder_id,
            audit_ctx,
            #[cfg(test)]
            lock_transaction_test_barrier: std::sync::Arc::new(std::sync::Mutex::new(None)),
        })
    }

    /// The time of a plain lock read or of a response: no lock precedes it and nothing waits
    /// after it (`NoLock`). A failed clock reading is logged and answered with `failure`.
    fn plain_read_time<E>(&self, failure: E) -> Result<chrono::DateTime<Utc>, E> {
        self.state
            .forge_stores
            .clock
            .now_unlocked(aster_forge_db::clock::WaitBound::NoLock)
            .map_err(|error| {
                tracing::warn!(%error, "WebDAV lock read has no clock reading");
                failure
            })
    }

    #[cfg(test)]
    pub(crate) fn set_lock_transaction_test_barrier(
        &mut self,
        barrier: std::sync::Arc<tokio::sync::Barrier>,
    ) {
        *self
            .lock_transaction_test_barrier
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(barrier);
    }

    async fn log_lock_action(&self, entity_type: EntityType, entity_id: i64, locked: bool) {
        let state = &self.state;
        let action = match (entity_type, locked) {
            (EntityType::File, true) => audit::AuditAction::FileLock,
            (EntityType::File, false) => audit::AuditAction::FileUnlock,
            (EntityType::Folder, true) => audit::AuditAction::FolderLock,
            (EntityType::Folder, false) => audit::AuditAction::FolderUnlock,
        };
        match entity_type {
            EntityType::File => {
                match file_repo::find_by_id(self.state.writer_db(), entity_id).await {
                    Ok(file) => {
                        let details =
                            crate::services::files::file::audit_location_details_for_model(
                                state, self.scope, &file,
                            )
                            .await;
                        audit::log_with_details(
                            state,
                            &self.audit_ctx,
                            action,
                            audit::AuditEntityType::File,
                            Some(entity_id),
                            Some(&file.name),
                            || details.clone(),
                        )
                        .await;
                    }
                    Err(error) => {
                        tracing::warn!(
                            entity_id,
                            "failed to load WebDAV file lock audit target: {error}"
                        );
                        audit::log_with_details(
                            state,
                            &self.audit_ctx,
                            action,
                            audit::AuditEntityType::File,
                            Some(entity_id),
                            None,
                            || None,
                        )
                        .await;
                    }
                }
            }
            EntityType::Folder => {
                match folder_repo::find_by_id(self.state.writer_db(), entity_id).await {
                    Ok(folder) => {
                        let details =
                            crate::services::files::folder::audit_location_details_for_model(
                                state, self.scope, &folder,
                            )
                            .await;
                        audit::log_with_details(
                            state,
                            &self.audit_ctx,
                            action,
                            audit::AuditEntityType::Folder,
                            Some(entity_id),
                            Some(&folder.name),
                            || details.clone(),
                        )
                        .await;
                    }
                    Err(error) => {
                        tracing::warn!(
                            entity_id,
                            "failed to load WebDAV folder lock audit target: {error}"
                        );
                        audit::log_with_details(
                            state,
                            &self.audit_ctx,
                            action,
                            audit::AuditEntityType::Folder,
                            Some(entity_id),
                            None,
                            || None,
                        )
                        .await;
                    }
                }
            }
        }
    }

    fn max_active_locks_per_owner(&self) -> u64 {
        webdav::max_active_locks_per_user(self.state.runtime_config())
    }

    /// In a write transaction the owner row is locked before counting; on a pool (the LOCK
    /// preflight) the count is a pre-check that the acquiring transaction repeats.
    async fn ensure_lock_quota<C: crate::db::authority::AuthorityConnection>(
        &self,
        db: &C,
        now: chrono::DateTime<Utc>,
    ) -> Result<(), DavLockPreflightError> {
        let owner_id = self.scope.actor_user_id();
        let max_active_locks = self.max_active_locks_per_owner();
        if let Some(txn) = db.write_transaction() {
            let _owner = user_repo::lock_by_id(txn, owner_id)
                .await
                .map_err(|error| {
                    tracing::warn!(
                        owner_id,
                        error = %error,
                        "failed to lock WebDAV lock owner row"
                    );
                    DavLockPreflightError::GeneralFailure
                })?;
        }
        let active_locks = lock_repo::count_active_by_owner(db, owner_id, now)
            .await
            .map_err(|error| {
                tracing::warn!(
                    owner_id,
                    error = %error,
                    "failed to count active WebDAV locks for owner"
                );
                DavLockPreflightError::GeneralFailure
            })?;
        if active_locks >= max_active_locks {
            tracing::warn!(
                owner_id,
                active_locks,
                max_active_locks,
                "WebDAV active lock limit exceeded"
            );
            return Err(DavLockPreflightError::LimitExceeded);
        }
        Ok(())
    }
}

/// The WebDAV refusal for a lock the product named: the one place a [`BlockingLockFact`] becomes
/// a [`DavLockRefusal`].
///
/// [`BlockingLockFact`]: crate::errors::BlockingLockFact
pub(crate) async fn lock_refusal<C: ConnectionTrait>(
    db: &C,
    scope: WorkspaceStorageScope,
    root_folder_id: Option<i64>,
    fact: crate::errors::BlockingLockFact,
) -> aster_forge_webdav::DavLockRefusal {
    let lock_root = response_lock_root(db, scope, root_folder_id, fact.lock_id).await;
    match fact.refusal {
        crate::errors::LockRefusalKind::TokenNotSubmitted => {
            aster_forge_webdav::DavLockRefusal::TokenNotSubmitted { lock_root }
        }
        crate::errors::LockRefusalKind::NotUsable => {
            aster_forge_webdav::DavLockRefusal::NotUsable { lock_root }
        }
    }
}

/// The root of the lock `lock_id` as this mount shows it. A lock rooted outside the mount, or one
/// that is gone, shows as `/`: a response never names a path, owner or token the mount cannot see.
async fn response_lock_root<C: ConnectionTrait>(
    db: &C,
    scope: WorkspaceStorageScope,
    root_folder_id: Option<i64>,
    lock_id: i64,
) -> DavPath {
    let projected = match lock_repo::find_by_id(db, lock_id).await {
        Ok(Some(lock)) => canonical::project_lock_on(db, scope, root_folder_id, &lock).await,
        Ok(None) => Ok(None),
        Err(error) => Err(error),
    };
    match projected {
        Ok(Some(lock)) => {
            DavPath::new(&encode_href(lock.path())).unwrap_or_else(|_| DavPath::root())
        }
        Ok(None) => DavPath::root(),
        Err(error) => {
            tracing::warn!(%error, lock_id, "failed to project the blocking lock");
            DavPath::root()
        }
    }
}

// ── Helpers ─────────────────────────────────────────────────────────

fn normalize_path(path: &DavPath) -> String {
    let raw = path.as_str().to_owned();
    if raw.is_empty() || raw == "/" {
        "/".to_string()
    } else {
        raw
    }
}

fn dav_path_ancestors(path: &DavPath) -> Vec<DavPath> {
    let mut ancestors = Vec::new();
    let mut current = Some(path.clone());
    while let Some(path) = current {
        current = path.parent();
        ancestors.push(path);
    }
    ancestors.reverse();
    ancestors
}

fn lock_workspace(scope: WorkspaceStorageScope) -> LockWorkspace {
    match scope {
        WorkspaceStorageScope::Personal { user_id } => LockWorkspace::Personal { user_id },
        WorkspaceStorageScope::Team { team_id, .. } => LockWorkspace::Team { team_id },
    }
}

async fn find_lock_namespace<C: ConnectionTrait>(
    db: &C,
    scope: WorkspaceStorageScope,
) -> crate::errors::Result<Option<resource_lock_namespace::Model>> {
    let (workspace_type, workspace_id) = lock_workspace(scope).persistence_key();
    lock_namespace_repo::find_by_workspace(db, workspace_type, workspace_id).await
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LockPathTarget {
    Entity(EntityType, i64),
    Root,
    Missing,
}

fn webdav_lock_target(
    scope: WorkspaceStorageScope,
    root_folder_id: Option<i64>,
    resolved: LockPathTarget,
    depth: LockDepth,
) -> LockTarget {
    let workspace = lock_workspace(scope);
    let root = match resolved {
        LockPathTarget::Entity(EntityType::File, file_id) => LockRoot::File { file_id },
        LockPathTarget::Entity(EntityType::Folder, folder_id) => LockRoot::Folder { folder_id },
        LockPathTarget::Root => root_folder_id.map_or(LockRoot::WorkspaceRoot, |folder_id| {
            LockRoot::Folder { folder_id }
        }),
        LockPathTarget::Missing => LockRoot::WorkspaceRoot,
    };
    LockTarget {
        workspace,
        root,
        depth,
    }
}

fn dav_lock_conflict_for_request(
    path: &DavPath,
    scope: DavLockScope,
    depth: DavTreeDepth,
) -> DavLock {
    DavLock {
        token: String::new(),
        path: Box::new(path.clone()),
        creator: None,
        owner: None,
        timeout_at: None,
        timeout: None,
        scope,
        depth,
    }
}

/// Resolve a WebDAV path without collapsing virtual roots and missing resources.
async fn resolve_path_to_entity<C: ConnectionTrait>(
    db: &C,
    scope: WorkspaceStorageScope,
    root_folder_id: Option<i64>,
    path: &DavPath,
) -> Result<LockPathTarget, FsError> {
    match path_resolver::resolve_path_in_scope(db, scope, path, root_folder_id).await {
        Ok(ResolvedNode::File(f)) => Ok(LockPathTarget::Entity(EntityType::File, f.id)),
        Ok(ResolvedNode::Folder(f)) => Ok(LockPathTarget::Entity(EntityType::Folder, f.id)),
        Ok(ResolvedNode::Root) => Ok(LockPathTarget::Root),
        Err(FsError::NotFound) => Ok(LockPathTarget::Missing),
        Err(error) => Err(error),
    }
}

fn root_lock_target(
    scope: WorkspaceStorageScope,
    root_folder_id: Option<i64>,
) -> (ResourceLockTargetType, i64) {
    if let Some(folder_id) = root_folder_id {
        return (ResourceLockTargetType::Folder, folder_id);
    }
    match scope {
        WorkspaceStorageScope::Personal { user_id } => {
            (ResourceLockTargetType::PersonalRoot, user_id)
        }
        WorkspaceStorageScope::Team { team_id, .. } => (ResourceLockTargetType::TeamRoot, team_id),
    }
}

async fn lock_target_entity<C: aster_forge_db::transaction::InTransaction>(
    db: &C,
    entity_type: ResourceLockTargetType,
    entity_id: i64,
) -> crate::errors::Result<()> {
    match entity_type {
        ResourceLockTargetType::File => {
            let _file = file_repo::lock_by_id(db, entity_id).await?;
        }
        ResourceLockTargetType::Folder => {
            let _folder = folder_repo::lock_by_id(db, entity_id).await?;
        }
        ResourceLockTargetType::PersonalRoot => {
            let _user = user_repo::lock_by_id(db, entity_id).await?;
        }
        ResourceLockTargetType::TeamRoot => {
            let _team = team_repo::lock_by_id(db, entity_id).await?;
        }
    }
    Ok(())
}

/// The owner stored with a WebDAV lock. One that cannot be read is left out, and the lock is still
/// listed.
fn stored_owner(lock: &resource_lock::Model) -> Option<DavXmlFragment> {
    use crate::services::files::lock::{
        ResourceLockOwnerInfo, deserialize_resource_lock_owner_info,
    };

    let owner = match deserialize_resource_lock_owner_info(lock) {
        Ok(Some(ResourceLockOwnerInfo::Webdav(payload))) => {
            DavXmlFragment::from_stored(payload.xml.as_bytes()).ok()
        }
        Ok(_) => return None,
        Err(_) => None,
    };
    if owner.is_none() {
        tracing::warn!(lock_id = lock.id, "WebDAV lock has an unreadable owner");
    }
    owner
}

#[cfg(test)]
mod tests {
    use super::LockAcquireTransactionError;

    #[test]
    fn lock_acquire_transaction_errors_have_stable_diagnostics() {
        assert_eq!(
            LockAcquireTransactionError::TargetBecameMissing.to_string(),
            "WebDAV LOCK target became missing"
        );
        assert_eq!(
            LockAcquireTransactionError::LimitExceeded.to_string(),
            "WebDAV active lock limit exceeded"
        );
        assert_eq!(
            LockAcquireTransactionError::Product(crate::errors::AsterError::internal_error(
                "quota lookup failed"
            ))
            .to_string(),
            "Internal Server Error: quota lookup failed"
        );
    }
}
