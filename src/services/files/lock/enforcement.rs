use aster_forge_db::transaction;
use sea_orm::{ConnectionTrait, DatabaseConnection};

use crate::db::repository::{folder_repo, lock_namespace_repo, lock_repo, team_repo, user_repo};
use crate::errors::{AsterError, Result};
use aster_drive_model::entities::{file, folder, resource_lock};
use aster_drive_model::types::{LockDepth, LockOrigin, LockRootKind};

use super::domain::{LockRoot, LockTarget, LockWorkspace};

/// Lock-satisfying evidence submitted with a mutation request, e.g. a
/// WebDAV `If` header token or an authenticated lock holder.
#[derive(Debug, Default)]
pub struct SubmittedLockCredentials<'a> {
    /// Authenticated user id presented as the lock holder; only satisfies
    /// locks created by Drive itself.
    pub holder_user_id: Option<i64>,
    /// Raw lock tokens presented by the client.
    pub tokens: &'a [String],
}

/// Caller-supplied credentials for mutating a possibly locked resource.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum LockMutationCredentials {
    /// No credentials; the mutation must hit no lock.
    #[default]
    None,
    /// The authenticated user claims to be the lock holder.
    HolderUser(i64),
    /// The client submitted lock tokens, typically via WebDAV `If`.
    SubmittedTokens(Vec<String>),
}

impl LockMutationCredentials {
    /// Converts the credentials into their borrowable enforcement form.
    #[must_use]
    pub fn submitted(&self) -> SubmittedLockCredentials<'_> {
        match self {
            Self::None => SubmittedLockCredentials::none(),
            Self::HolderUser(user_id) => SubmittedLockCredentials {
                holder_user_id: Some(*user_id),
                tokens: &[],
            },
            Self::SubmittedTokens(tokens) => SubmittedLockCredentials {
                holder_user_id: None,
                tokens,
            },
        }
    }
}

impl SubmittedLockCredentials<'_> {
    /// Empty credentials that satisfy no lock.
    #[must_use]
    pub const fn none() -> Self {
        Self {
            holder_user_id: None,
            tokens: &[],
        }
    }
}

/// Checks that the file can be mutated inside the caller's transaction,
/// row-locking the file first and rejecting any lock that covers it and
/// is not satisfied by `credentials`.
///
/// Returns the re-read file row under its lock, the witness for the caller's clock reading.
/// Fails with `resource_locked` when the workspace changes under the lock.
pub async fn enforce_file_mutation_on<'t, C: aster_forge_db::transaction::InTransaction>(
    txn: &'t C,
    file: &file::Model,
    credentials: &SubmittedLockCredentials<'_>,
    clock: &aster_forge_db::clock::Clock,
) -> Result<aster_forge_db::lock::Locked<'t, file::Model>> {
    let target = LockTarget {
        workspace: LockWorkspace::from_file(file)?,
        root: LockRoot::File { file_id: file.id },
        depth: LockDepth::Resource,
    };
    aster_forge_db::pause_point!("lock_enforcement.before_namespace_lock");
    let namespace = lock_workspace_for_mutation_on(txn, target.workspace, clock).await?;
    let current = crate::db::repository::file_repo::lock_by_id(txn, file.id).await?;
    if LockWorkspace::from_file(&current)? != target.workspace {
        return Err(AsterError::resource_locked(
            "file workspace changed during mutation lock validation",
        ));
    }
    enforce_mutation_locks_in_namespace_on(
        txn,
        &namespace,
        target,
        current.folder_id,
        credentials,
        clock,
    )
    .await?;
    Ok(current)
}

/// Checks that the folder can be mutated inside the caller's transaction,
/// row-locking the folder first and rejecting any lock covering it (or,
/// with infinite `depth`, anything below it) that `credentials` do not
/// satisfy.
///
/// Returns the re-read folder row under its lock, the witness for the caller's clock reading.
pub async fn enforce_folder_mutation_on<'t, C: aster_forge_db::transaction::InTransaction>(
    txn: &'t C,
    folder: &folder::Model,
    depth: LockDepth,
    credentials: &SubmittedLockCredentials<'_>,
    clock: &aster_forge_db::clock::Clock,
) -> Result<aster_forge_db::lock::Locked<'t, folder::Model>> {
    let target = LockTarget {
        workspace: LockWorkspace::from_folder(folder)?,
        root: LockRoot::Folder {
            folder_id: folder.id,
        },
        depth,
    };
    aster_forge_db::pause_point!("lock_enforcement.before_namespace_lock");
    let namespace = lock_workspace_for_mutation_on(txn, target.workspace, clock).await?;
    let current = folder_repo::lock_by_id(txn, folder.id).await?;
    if LockWorkspace::from_folder(&current)? != target.workspace {
        return Err(AsterError::resource_locked(
            "folder workspace changed during mutation lock validation",
        ));
    }
    enforce_mutation_locks_in_namespace_on(
        txn,
        &namespace,
        target,
        current.parent_id,
        credentials,
        clock,
    )
    .await?;
    Ok(current)
}

/// Checks that creating, moving, or deleting entries under
/// `parent_folder_id` is allowed, rejecting locks anchored on the parent
/// folder or workspace root.
///
/// `None` targets the workspace root, which additionally row-locks the
/// owning user or team before evaluation.
pub async fn enforce_collection_membership_mutation_on<
    C: aster_forge_db::transaction::InTransaction,
>(
    txn: &C,
    workspace: LockWorkspace,
    parent_folder_id: Option<i64>,
    credentials: &SubmittedLockCredentials<'_>,
    clock: &aster_forge_db::clock::Clock,
) -> Result<()> {
    aster_forge_db::pause_point!("lock_enforcement.before_namespace_lock");
    let namespace = lock_workspace_for_mutation_on(txn, workspace, clock).await?;
    let (root, ancestor_parent_id) = match parent_folder_id {
        Some(folder_id) => {
            let parent = folder_repo::lock_by_id(txn, folder_id).await?;
            if LockWorkspace::from_folder(&parent)? != workspace {
                return Err(AsterError::resource_locked(
                    "parent folder workspace changed during membership mutation",
                ));
            }
            (LockRoot::Folder { folder_id }, parent.parent_id)
        }
        None => {
            match workspace {
                LockWorkspace::Personal { user_id } => {
                    let _user = user_repo::lock_by_id(txn, user_id).await?;
                }
                LockWorkspace::Team { team_id } => {
                    let _team = team_repo::lock_by_id(txn, team_id).await?;
                }
            }
            (LockRoot::WorkspaceRoot, None)
        }
    };
    enforce_mutation_locks_in_namespace_on(
        txn,
        &namespace,
        LockTarget {
            workspace,
            root,
            depth: LockDepth::Resource,
        },
        ancestor_parent_id,
        credentials,
        clock,
    )
    .await
}

/// Runs [`enforce_file_mutation_on`] in its own transaction on `db`.
pub async fn enforce_file_mutation(
    db: &DatabaseConnection,
    file: &file::Model,
    credentials: &SubmittedLockCredentials<'_>,
    clock: &aster_forge_db::clock::Clock,
) -> Result<()> {
    transaction::with_transaction(db, async |txn| {
        let _current = enforce_file_mutation_on(txn, file, credentials, clock).await?;
        Ok(())
    })
    .await
}

/// Runs [`enforce_folder_mutation_on`] in its own transaction on `db`.
pub async fn enforce_folder_mutation(
    db: &DatabaseConnection,
    folder: &folder::Model,
    depth: LockDepth,
    credentials: &SubmittedLockCredentials<'_>,
    clock: &aster_forge_db::clock::Clock,
) -> Result<()> {
    transaction::with_transaction(db, async |txn| {
        let _current = enforce_folder_mutation_on(txn, folder, depth, credentials, clock).await?;
        Ok(())
    })
    .await
}

/// Loads the workspace's lock namespace row and holds its advisory lock
/// inside the caller's transaction, serializing all lock checks for that
/// workspace.
pub async fn lock_workspace_for_mutation_on<'t, C: aster_forge_db::transaction::InTransaction>(
    txn: &'t C,
    workspace: LockWorkspace,
    clock: &aster_forge_db::clock::Clock,
) -> Result<
    aster_forge_db::lock::Locked<'t, aster_drive_model::entities::resource_lock_namespace::Model>,
> {
    let (workspace_type, workspace_id) = workspace.persistence_key();
    // Stamps a namespace row created here; the insert may wait for another mutation.
    let now = clock.now_unlocked(aster_forge_db::clock::WaitBound::RowLocksOf(
        "a workspace mutation transaction",
    ))?;
    lock_namespace_repo::ensure_and_lock(txn, workspace_type, workspace_id, now).await
}

async fn enforce_mutation_locks_in_namespace_on<C: aster_forge_db::transaction::InTransaction>(
    txn: &C,
    namespace: &aster_forge_db::lock::Locked<
        '_,
        aster_drive_model::entities::resource_lock_namespace::Model,
    >,
    target: LockTarget,
    parent_folder_id: Option<i64>,
    credentials: &SubmittedLockCredentials<'_>,
    clock: &aster_forge_db::clock::Clock,
) -> Result<()> {
    let ancestor_ids = load_ancestor_ids(txn, target.workspace, parent_folder_id).await?;

    let locks = lock_repo::find_all_by_namespace_for_update(txn, namespace.id).await?;
    // The decision time, read after the namespace, target and lock-row locks this check holds:
    // a lock that expired while the transaction waited counts as expired.
    let now = clock.now(namespace)?;
    for lock in &locks {
        let expired_or_satisfied = lock.timeout_at.is_some_and(|expires_at| expires_at <= now)
            || locks.iter().any(|candidate| {
                candidate.root_kind == lock.root_kind
                    && candidate.root_folder_id == lock.root_folder_id
                    && candidate.root_file_id == lock.root_file_id
                    && candidate.timeout_at.is_none_or(|expiry| expiry > now)
                    && lock_is_satisfied(candidate, credentials)
            });
        if expired_or_satisfied {
            continue;
        }
        let covers = lock_covers_target(lock, target, &ancestor_ids)
            || target_covers_lock_on(txn, target, lock).await?;
        match covers {
            true => {}
            false => continue,
        }
        return Err(AsterError::resource_locked("resource is locked"));
    }
    Ok(())
}

/// 判断请求的深度范围是否包含已有锁。旧 evaluator 只检查“已有锁覆盖目标”，
/// 忽略请求的 Infinity，导致移动/删除未上锁的祖先时绕过其后代锁。
/// 只遍历 namespace 内实际锁的 canonical root，不扫描整棵文件树，也不依赖
/// 可能因祖先重命名而过期的 lockroot_path。
async fn target_covers_lock_on<C: ConnectionTrait>(
    db: &C,
    target: LockTarget,
    lock: &resource_lock::Model,
) -> Result<bool> {
    match target.depth {
        LockDepth::Infinity => {}
        _ => return Ok(false),
    }
    let folder_id = match target.root {
        LockRoot::WorkspaceRoot => return Ok(true),
        LockRoot::File { .. } => return Ok(false),
        LockRoot::Folder { folder_id } => folder_id,
    };
    let parent_id = match lock.root_kind {
        LockRootKind::WorkspaceRoot => return Ok(false),
        LockRootKind::File => {
            let Some(id) = lock.root_file_id else {
                return Err(AsterError::internal_error(
                    "file lock has no canonical root",
                ));
            };
            crate::db::repository::file_repo::find_by_id(db, id)
                .await?
                .folder_id
        }
        LockRootKind::Folder => {
            let Some(id) = lock.root_folder_id else {
                return Err(AsterError::internal_error(
                    "folder lock has no canonical root",
                ));
            };
            if id == folder_id {
                return Ok(true);
            }
            Some(id)
        }
    };
    Ok(load_ancestor_ids(db, target.workspace, parent_id)
        .await?
        .contains(&folder_id))
}

/// Shared canonical overlap decision for protocol adapters and lock acquisition. Presentation
/// paths may differ between mounts; all callers use current entity identity and ancestry.
pub(crate) async fn lock_overlaps_target_on<C: ConnectionTrait>(
    db: &C,
    lock: &resource_lock::Model,
    target: LockTarget,
) -> Result<bool> {
    let parent_id = match target.root {
        LockRoot::WorkspaceRoot => None,
        LockRoot::File { file_id } => {
            crate::db::repository::file_repo::find_by_id(db, file_id)
                .await?
                .folder_id
        }
        LockRoot::Folder { folder_id } => folder_repo::find_by_id(db, folder_id).await?.parent_id,
    };
    let ancestors = load_ancestor_ids(db, target.workspace, parent_id).await?;
    match lock_covers_target(lock, target, &ancestors) {
        true => Ok(true),
        false => target_covers_lock_on(db, target, lock).await,
    }
}

async fn load_ancestor_ids<C: ConnectionTrait>(
    db: &C,
    workspace: LockWorkspace,
    parent_folder_id: Option<i64>,
) -> Result<Vec<i64>> {
    let Some(parent_folder_id) = parent_folder_id else {
        return Ok(Vec::new());
    };
    let models = match workspace {
        LockWorkspace::Personal { user_id } => {
            folder_repo::find_ancestor_models(db, user_id, parent_folder_id).await?
        }
        LockWorkspace::Team { team_id } => {
            folder_repo::find_team_ancestor_models(db, team_id, parent_folder_id).await?
        }
    };
    Ok(models.into_iter().map(|folder| folder.id).collect())
}

fn lock_covers_target(
    lock: &resource_lock::Model,
    target: LockTarget,
    ancestor_ids: &[i64],
) -> bool {
    match lock.root_kind {
        LockRootKind::WorkspaceRoot => {
            matches!(target.root, LockRoot::WorkspaceRoot) || lock.depth == LockDepth::Infinity
        }
        LockRootKind::File => {
            matches!(target.root, LockRoot::File { file_id } if lock.root_file_id == Some(file_id))
        }
        LockRootKind::Folder => {
            let direct = matches!(target.root, LockRoot::Folder { folder_id } if lock.root_folder_id == Some(folder_id));
            direct
                || lock.depth == LockDepth::Infinity
                    && lock
                        .root_folder_id
                        .is_some_and(|folder_id| ancestor_ids.contains(&folder_id))
        }
    }
}

fn lock_is_satisfied(
    lock: &resource_lock::Model,
    credentials: &SubmittedLockCredentials<'_>,
) -> bool {
    credentials.tokens.iter().any(|token| token == &lock.token)
        || lock.origin == LockOrigin::Product
            && credentials
                .holder_user_id
                .is_some_and(|user_id| lock.holder_user_id == Some(user_id))
}
