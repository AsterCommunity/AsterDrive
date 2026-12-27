//! 文件夹层级缓存。

use serde::{Deserialize, Serialize};

use crate::runtime::SharedRuntimeState;
use aster_forge_cache::{CacheExt, CacheGroup, GroupFill, GroupLookup};

const FOLDER_PATH_CACHE_TTL: u64 = 300;
/// Group of every cached folder ancestor chain; children are the folder ids, as leaves.
pub(crate) const FOLDER_PATH_CACHE_GROUP: &str = "folder_path";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct CachedFolderPathChain {
    pub(super) chain_ids: Vec<i64>,
}

/// The cache group holding every folder path chain.
pub(crate) fn folder_path_cache_group() -> CacheGroup {
    CacheGroup::new(FOLDER_PATH_CACHE_GROUP)
}

/// The leaf of one folder's cached path chain inside [`folder_path_cache_group`].
pub(crate) fn folder_path_cache_leaf(folder_id: i64) -> String {
    format!("{folder_id}")
}

/// Reads a folder's cached ancestor chain; the fill stores a freshly walked chain only
/// while no path-chain invalidation happened since the lookup.
pub(super) async fn lookup_folder_path_chain(
    state: &impl SharedRuntimeState,
    folder_id: i64,
) -> GroupLookup<CachedFolderPathChain> {
    state
        .cache()
        .lookup::<CachedFolderPathChain>(
            &folder_path_cache_group(),
            &folder_path_cache_leaf(folder_id),
        )
        .await
}

pub(super) async fn fill_folder_path_chain(
    state: &impl SharedRuntimeState,
    fill: GroupFill,
    chain_ids: &[i64],
) {
    let _stored = state
        .cache()
        .fill(
            fill,
            &CachedFolderPathChain {
                chain_ids: chain_ids.to_vec(),
            },
            Some(FOLDER_PATH_CACHE_TTL),
        )
        .await;
}

pub(super) async fn invalidate_folder_path_chain(state: &impl SharedRuntimeState, folder_id: i64) {
    let leaf = folder_path_cache_leaf(folder_id);
    state
        .cache()
        .delete_one_in_group(&folder_path_cache_group(), &leaf)
        .await;
}

pub(crate) async fn invalidate_folder_path_chains(
    state: &impl SharedRuntimeState,
    folder_ids: &[i64],
) {
    if folder_ids.is_empty() {
        return;
    }
    let leaves = folder_ids
        .iter()
        .copied()
        .map(folder_path_cache_leaf)
        .collect::<Vec<_>>();
    let leaf_refs = leaves.iter().map(String::as_str).collect::<Vec<_>>();
    state
        .cache()
        .delete_in_group(&folder_path_cache_group(), &leaf_refs)
        .await;
}

pub(crate) async fn invalidate_all_folder_path_chains(state: &impl SharedRuntimeState) {
    state
        .cache()
        .invalidate_group(&folder_path_cache_group())
        .await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::test_support::CacheOnlyState;

    async fn store_folder_path_chain(
        state: &impl SharedRuntimeState,
        folder_id: i64,
        chain_ids: Vec<i64>,
    ) {
        let lookup = lookup_folder_path_chain(state, folder_id).await;
        fill_folder_path_chain(state, lookup.fill, &chain_ids).await;
    }

    async fn load_folder_path_chain(
        state: &impl SharedRuntimeState,
        folder_id: i64,
    ) -> Option<CachedFolderPathChain> {
        lookup_folder_path_chain(state, folder_id).await.value
    }

    #[tokio::test]
    async fn folder_path_chain_roundtrips_and_is_scoped_by_folder_id() {
        let state = CacheOnlyState::new().await;

        store_folder_path_chain(&state, 10, vec![1, 5, 10]).await;
        store_folder_path_chain(&state, 11, vec![1, 11]).await;

        assert_eq!(
            load_folder_path_chain(&state, 10)
                .await
                .map(|cached| cached.chain_ids),
            Some(vec![1, 5, 10])
        );
        assert_eq!(
            load_folder_path_chain(&state, 11)
                .await
                .map(|cached| cached.chain_ids),
            Some(vec![1, 11])
        );
    }

    #[tokio::test]
    async fn folder_path_chain_supports_single_and_global_invalidation() {
        let state = CacheOnlyState::new().await;

        store_folder_path_chain(&state, 10, vec![10]).await;
        store_folder_path_chain(&state, 11, vec![11]).await;

        invalidate_folder_path_chain(&state, 10).await;

        assert!(load_folder_path_chain(&state, 10).await.is_none());
        assert!(load_folder_path_chain(&state, 11).await.is_some());

        invalidate_all_folder_path_chains(&state).await;

        assert!(load_folder_path_chain(&state, 11).await.is_none());
    }

    #[tokio::test]
    async fn folder_path_chain_supports_batch_invalidation() {
        let state = CacheOnlyState::new().await;

        store_folder_path_chain(&state, 10, vec![10]).await;
        store_folder_path_chain(&state, 11, vec![11]).await;
        store_folder_path_chain(&state, 12, vec![12]).await;

        invalidate_folder_path_chains(&state, &[10, 12]).await;

        assert!(load_folder_path_chain(&state, 10).await.is_none());
        assert!(load_folder_path_chain(&state, 11).await.is_some());
        assert!(load_folder_path_chain(&state, 12).await.is_none());
    }
}
