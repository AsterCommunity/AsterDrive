//! Places locks in the workspace tree by entity id. Names play no part: one resource can be
//! reached under several spellings, and `lockroot_path` is only what a client once asked for.

use std::collections::HashMap;

use aster_drive_model::entities::resource_lock;
use aster_drive_model::types::{EntityType, LockDepth, LockRootKind};
use chrono::{DateTime, Utc};
use sea_orm::ConnectionTrait;

use super::credentials::LockNode;
use super::domain::LockRoot;
use crate::db::repository::file_repo;
use crate::errors::{AsterError, Result};
use crate::services::files::folder::hierarchy::load_folder_chain_map;

/// A lock and the nodes from the workspace root down to its root. The workspace root itself is the
/// empty chain.
#[derive(Debug, Clone)]
pub(crate) struct RootedLock {
    pub(crate) lock: resource_lock::Model,
    pub(crate) root: Vec<LockNode>,
}

impl RootedLock {
    pub(crate) fn is_active(&self, now: DateTime<Utc>) -> bool {
        self.lock
            .timeout_at
            .is_none_or(|expires_at| expires_at > now)
    }

    /// Whether the lock protects `target` itself or, at depth infinity, anything below it.
    pub(crate) fn concerns(&self, target: &[LockNode], depth: LockDepth) -> bool {
        if target.starts_with(&self.root) {
            return self.lock.depth == LockDepth::Infinity || self.root.len() == target.len();
        }
        depth == LockDepth::Infinity && self.root.starts_with(target)
    }
}

/// The chain of `root`: its ancestors from the top, then the node itself.
pub(crate) async fn load_chain_on<C: ConnectionTrait>(
    db: &C,
    root: LockRoot,
) -> Result<Vec<LockNode>> {
    let parent_id = match root {
        LockRoot::WorkspaceRoot => return Ok(Vec::new()),
        LockRoot::Folder { folder_id } => Some(folder_id),
        LockRoot::File { file_id } => file_repo::find_by_id(db, file_id).await?.folder_id,
    };
    let parents = load_folder_parents(db, parent_id.into_iter().collect()).await?;
    let mut chain = folder_chain(&parents, parent_id)?;
    if let LockRoot::File { file_id } = root {
        chain.push((EntityType::File, file_id));
    }
    Ok(chain)
}

/// Places every lock in the tree. The number of queries grows with the depth of the tree, not with
/// the number of locks.
pub(crate) async fn root_locks_on<C: ConnectionTrait>(
    db: &C,
    locks: Vec<resource_lock::Model>,
) -> Result<Vec<RootedLock>> {
    let mut file_ids = locks
        .iter()
        .filter_map(|lock| lock.root_file_id)
        .collect::<Vec<_>>();
    file_ids.sort_unstable();
    file_ids.dedup();
    let file_parents = file_repo::find_by_ids(db, &file_ids)
        .await?
        .into_iter()
        .map(|file| (file.id, file.folder_id))
        .collect::<HashMap<_, _>>();
    let folder_ids = locks
        .iter()
        .filter_map(|lock| lock.root_folder_id)
        .chain(file_parents.values().copied().flatten())
        .collect();
    let folder_parents = load_folder_parents(db, folder_ids).await?;
    locks
        .into_iter()
        .map(|lock| {
            let root = match LockRoot::from_model(&lock)? {
                LockRoot::WorkspaceRoot => Vec::new(),
                LockRoot::Folder { folder_id } => folder_chain(&folder_parents, Some(folder_id))?,
                LockRoot::File { file_id } => {
                    let parent_id = file_parents.get(&file_id).copied().ok_or_else(|| {
                        AsterError::file_not_found(format!("locked file #{file_id}"))
                    })?;
                    let mut chain = folder_chain(&folder_parents, parent_id)?;
                    chain.push((EntityType::File, file_id));
                    chain
                }
            };
            Ok(RootedLock { lock, root })
        })
        .collect()
}

/// Selects the locks of one target. At depth zero only the locks rooted on the target's own chain
/// matter, and that needs no query.
pub(crate) async fn locks_of_target_on<C: ConnectionTrait>(
    db: &C,
    target: &[LockNode],
    depth: LockDepth,
    mut locks: Vec<resource_lock::Model>,
) -> Result<Vec<RootedLock>> {
    if depth == LockDepth::Resource {
        locks.retain(|lock| match lock.root_kind {
            LockRootKind::WorkspaceRoot => true,
            LockRootKind::Folder => lock
                .root_folder_id
                .is_none_or(|id| target.contains(&(EntityType::Folder, id))),
            LockRootKind::File => lock
                .root_file_id
                .is_none_or(|id| target.contains(&(EntityType::File, id))),
        });
        return locks
            .into_iter()
            .map(|lock| {
                let length = match LockRoot::from_model(&lock)?.entity() {
                    None => 0,
                    Some(node) => {
                        target
                            .iter()
                            .position(|candidate| *candidate == node)
                            .ok_or_else(|| {
                                AsterError::internal_error("lock root is not on the target's chain")
                            })?
                            + 1
                    }
                };
                Ok(RootedLock {
                    lock,
                    root: target[..length].to_vec(),
                })
            })
            .filter(|rooted| {
                rooted
                    .as_ref()
                    .map_or(true, |rooted| rooted.concerns(target, LockDepth::Resource))
            })
            .collect();
    }
    let mut rooted = root_locks_on(db, locks).await?;
    rooted.retain(|rooted| rooted.concerns(target, LockDepth::Infinity));
    Ok(rooted)
}

async fn load_folder_parents<C: ConnectionTrait>(
    db: &C,
    mut folder_ids: Vec<i64>,
) -> Result<HashMap<i64, Option<i64>>> {
    folder_ids.sort_unstable();
    folder_ids.dedup();
    Ok(load_folder_chain_map(db, &folder_ids)
        .await?
        .into_iter()
        .map(|(id, folder)| (id, folder.parent_id))
        .collect())
}

fn folder_chain(
    parents: &HashMap<i64, Option<i64>>,
    folder_id: Option<i64>,
) -> Result<Vec<LockNode>> {
    let mut chain = Vec::new();
    let mut current = folder_id;
    while let Some(id) = current {
        // A chain longer than the loaded map can only be a cycle.
        if chain.len() >= parents.len() {
            return Err(AsterError::internal_error("folder hierarchy has a cycle"));
        }
        chain.push((EntityType::Folder, id));
        current = *parents
            .get(&id)
            .ok_or_else(|| AsterError::folder_not_found(format!("folder #{id}")))?;
    }
    chain.reverse();
    Ok(chain)
}
