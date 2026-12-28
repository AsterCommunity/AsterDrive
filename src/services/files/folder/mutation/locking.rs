//! Folder-tree collection and ordered locking helpers.

use super::*;

pub(super) async fn collect_locked_folder_tree_in_scope<
    C: aster_forge_db::transaction::InTransaction,
>(
    db: &C,
    scope: WorkspaceStorageScope,
    folder_id: i64,
    traversal_limits: Option<super::super::FolderTreeTraversalLimits>,
) -> Result<(Vec<file::Model>, Vec<i64>)> {
    const MAX_STABILIZATION_ATTEMPTS: usize = 8;

    // 第一次遍历拿候选树，锁住目录后再遍历确认；如果目录树在加锁前后变了，
    // 重新来一轮。这样软删除不会漏掉并发插入/移动进来的子目录。
    for _ in 0..MAX_STABILIZATION_ATTEMPTS {
        let (_files, folder_ids) =
            collect_folder_tree_in_scope(db, scope, folder_id, false, traversal_limits).await?;
        lock_folder_ids_in_order(db, &folder_ids).await?;

        let (confirmed_files, confirmed_folder_ids) =
            collect_folder_tree_in_scope(db, scope, folder_id, false, traversal_limits).await?;
        let locked_ids: BTreeSet<i64> = folder_ids.iter().copied().collect();
        let confirmed_ids: BTreeSet<i64> = confirmed_folder_ids.iter().copied().collect();
        if locked_ids == confirmed_ids {
            return Ok((confirmed_files, confirmed_folder_ids));
        }
    }

    Err(AsterError::internal_error(
        "folder tree did not stabilize while acquiring delete locks",
    ))
}

pub(super) async fn lock_folder_ids_in_order<C: aster_forge_db::transaction::InTransaction>(
    db: &C,
    ids: &[i64],
) -> Result<()> {
    let mut ids: Vec<i64> = ids.to_vec();
    ids.sort_unstable();
    ids.dedup();
    for id in ids {
        folder_repo::lock_by_id(db, id).await?;
    }
    Ok(())
}
