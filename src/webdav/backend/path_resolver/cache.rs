//! WebDAV 路径解析缓存。
//!
//! Entries live in [`aster_forge_cache::CacheGroup`] groups so an invalidation drops one
//! generation instead of scanning keys:
//!
//! - root `webdav_path` (paths) or `webdav_parent` (parents)
//! - `personal` → user id, or `team` → team id → `actor` → actor user id
//! - `root` → the delegated root folder id, or `none` when the mount is unscoped
//!
//! The leaf is the SHA-256 hex digest of the DAV path bytes. Invalidating a scope group
//! (`webdav_path/personal/{id}`, `webdav_path/team/{id}`, or the root) therefore drops every
//! mount root and path below it.

use aster_forge_cache::{CacheExt, CacheGroup, GroupFill, GroupLookup};

use super::{CachedResolvedNode, CachedResolvedParent};
use crate::runtime::SharedRuntimeState;
use crate::services::workspace::storage::WorkspaceStorageScope;

const WEBDAV_PATH_CACHE_TTL: u64 = 30;
/// Root group name for cached path resolutions.
pub(crate) const WEBDAV_PATH_CACHE_ROOT: &str = "webdav_path";
/// Root group name for cached parent resolutions.
pub(crate) const WEBDAV_PARENT_CACHE_ROOT: &str = "webdav_parent";

fn scope_group(root: &'static str, scope: WorkspaceStorageScope) -> CacheGroup {
    match scope {
        WorkspaceStorageScope::Personal { user_id } => {
            CacheGroup::new(root).child("personal").child(user_id)
        }
        WorkspaceStorageScope::Team {
            team_id,
            actor_user_id,
        } => CacheGroup::new(root)
            .child("team")
            .child(team_id)
            .child("actor")
            .child(actor_user_id),
    }
}

fn root_group(group: CacheGroup, root_folder_id: Option<i64>) -> CacheGroup {
    let root = group.child("root");
    match root_folder_id {
        Some(id) => root.child(id),
        None => root.child("none"),
    }
}

pub(super) fn path_cache_group(
    scope: WorkspaceStorageScope,
    root_folder_id: Option<i64>,
) -> CacheGroup {
    root_group(scope_group(WEBDAV_PATH_CACHE_ROOT, scope), root_folder_id)
}

pub(super) fn parent_cache_group(
    scope: WorkspaceStorageScope,
    root_folder_id: Option<i64>,
) -> CacheGroup {
    root_group(scope_group(WEBDAV_PARENT_CACHE_ROOT, scope), root_folder_id)
}

/// Group covering every cached path resolution of one personal user.
pub fn path_cache_personal_group(user_id: i64) -> CacheGroup {
    CacheGroup::new(WEBDAV_PATH_CACHE_ROOT)
        .child("personal")
        .child(user_id)
}

/// Group covering every cached parent resolution of one personal user.
pub fn parent_cache_personal_group(user_id: i64) -> CacheGroup {
    CacheGroup::new(WEBDAV_PARENT_CACHE_ROOT)
        .child("personal")
        .child(user_id)
}

/// Group covering every cached path resolution of one team, across actors and mount roots.
pub fn path_cache_team_group(team_id: i64) -> CacheGroup {
    CacheGroup::new(WEBDAV_PATH_CACHE_ROOT)
        .child("team")
        .child(team_id)
}

/// Group covering every cached parent resolution of one team, across actors and mount roots.
pub fn parent_cache_team_group(team_id: i64) -> CacheGroup {
    CacheGroup::new(WEBDAV_PARENT_CACHE_ROOT)
        .child("team")
        .child(team_id)
}

/// Group covering every cached path resolution of every user and team.
pub fn path_cache_root_group() -> CacheGroup {
    CacheGroup::new(WEBDAV_PATH_CACHE_ROOT)
}

/// Group covering every cached parent resolution of every user and team.
pub fn parent_cache_root_group() -> CacheGroup {
    CacheGroup::new(WEBDAV_PARENT_CACHE_ROOT)
}

pub(super) async fn lookup_resolved_node(
    state: &impl SharedRuntimeState,
    group: &CacheGroup,
    leaf: &str,
) -> GroupLookup<CachedResolvedNode> {
    state
        .cache()
        .lookup::<CachedResolvedNode>(group, leaf)
        .await
}

/// Stores `node` only while the lookup that produced `fill` is still current; a fill that
/// lost a race with an invalidation simply stays uncached.
pub(super) async fn fill_resolved_node(
    state: &impl SharedRuntimeState,
    fill: GroupFill,
    node: &CachedResolvedNode,
) {
    let _stored = state
        .cache()
        .fill(fill, node, Some(WEBDAV_PATH_CACHE_TTL))
        .await;
}

pub(super) async fn load_resolved_parent(
    state: &impl SharedRuntimeState,
    group: &CacheGroup,
    leaf: &str,
) -> GroupLookup<CachedResolvedParent> {
    state
        .cache()
        .lookup::<CachedResolvedParent>(group, leaf)
        .await
}

/// Stores the parent id only while the lookup that produced `fill` is still current.
pub(super) async fn fill_resolved_parent(
    state: &impl SharedRuntimeState,
    fill: GroupFill,
    parent_id: Option<i64>,
) {
    let _stored = state
        .cache()
        .fill(
            fill,
            &CachedResolvedParent { parent_id },
            Some(WEBDAV_PATH_CACHE_TTL),
        )
        .await;
}

pub(super) async fn delete_resolved_node(
    state: &impl SharedRuntimeState,
    group: &CacheGroup,
    leaf: &str,
) {
    state.cache().delete_one_in_group(group, leaf).await;
}

pub(super) async fn delete_resolved_parent(
    state: &impl SharedRuntimeState,
    group: &CacheGroup,
    leaf: &str,
) {
    state.cache().delete_one_in_group(group, leaf).await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::test_support::CacheOnlyState;

    fn personal_root() -> CacheGroup {
        path_cache_group(WorkspaceStorageScope::Personal { user_id: 7 }, Some(3))
    }

    #[tokio::test]
    async fn resolved_node_cache_roundtrips_root_folder_and_file_variants() {
        let state = CacheOnlyState::new().await;
        let group = personal_root();

        let root = lookup_resolved_node(&state, &group, "root").await;
        assert!(root.value.is_none());
        fill_resolved_node(&state, root.fill, &CachedResolvedNode::Root).await;
        let folder = lookup_resolved_node(&state, &group, "folder").await;
        assert!(folder.value.is_none());
        fill_resolved_node(
            &state,
            folder.fill,
            &CachedResolvedNode::Folder {
                id: 10,
                parent_id: Some(1),
                name: "docs".to_string(),
            },
        )
        .await;
        let file = lookup_resolved_node(&state, &group, "file").await;
        assert!(file.value.is_none());
        fill_resolved_node(
            &state,
            file.fill,
            &CachedResolvedNode::File {
                id: 20,
                folder_id: Some(10),
                name: "deck.pptx".to_string(),
            },
        )
        .await;

        assert!(matches!(
            lookup_resolved_node(&state, &group, "root").await.value,
            Some(CachedResolvedNode::Root)
        ));
        assert!(matches!(
            lookup_resolved_node(&state, &group, "folder").await.value,
            Some(CachedResolvedNode::Folder { id: 10, .. })
        ));
        assert!(matches!(
            lookup_resolved_node(&state, &group, "file").await.value,
            Some(CachedResolvedNode::File { id: 20, .. })
        ));
    }

    #[tokio::test]
    async fn resolved_parent_cache_roundtrips_none_and_some_parent_id() {
        let state = CacheOnlyState::new().await;
        let group = parent_cache_group(WorkspaceStorageScope::Personal { user_id: 7 }, None);

        let none = load_resolved_parent(&state, &group, "none").await;
        assert!(none.value.is_none());
        fill_resolved_parent(&state, none.fill, None).await;
        let some = load_resolved_parent(&state, &group, "some").await;
        assert!(some.value.is_none());
        fill_resolved_parent(&state, some.fill, Some(42)).await;

        assert_eq!(
            load_resolved_parent(&state, &group, "none")
                .await
                .value
                .map(|cached| cached.parent_id),
            Some(None)
        );
        assert_eq!(
            load_resolved_parent(&state, &group, "some")
                .await
                .value
                .map(|cached| cached.parent_id),
            Some(Some(42))
        );
    }

    #[tokio::test]
    async fn delete_removes_node_and_parent_entries() {
        let state = CacheOnlyState::new().await;
        let path_group = personal_root();
        let parent_group = parent_cache_group(WorkspaceStorageScope::Personal { user_id: 7 }, None);

        let node = lookup_resolved_node(&state, &path_group, "gone").await;
        fill_resolved_node(&state, node.fill, &CachedResolvedNode::Root).await;
        let parent = load_resolved_parent(&state, &parent_group, "gone").await;
        fill_resolved_parent(&state, parent.fill, Some(42)).await;

        delete_resolved_node(&state, &path_group, "gone").await;
        delete_resolved_parent(&state, &parent_group, "gone").await;

        assert!(
            lookup_resolved_node(&state, &path_group, "gone")
                .await
                .value
                .is_none()
        );
        assert!(
            load_resolved_parent(&state, &parent_group, "gone")
                .await
                .value
                .is_none()
        );
    }

    #[tokio::test]
    async fn invalidating_a_user_group_keeps_other_users_and_team_mounts() {
        let state = CacheOnlyState::new().await;
        let alice = path_cache_group(WorkspaceStorageScope::Personal { user_id: 7 }, None);
        let bob = path_cache_group(WorkspaceStorageScope::Personal { user_id: 8 }, None);
        let unscoped = path_cache_group(WorkspaceStorageScope::Personal { user_id: 7 }, Some(3));
        let team = path_cache_group(
            WorkspaceStorageScope::Team {
                team_id: 42,
                actor_user_id: 7,
            },
            Some(3),
        );
        for group in [&alice, &bob, &unscoped, &team] {
            let lookup = lookup_resolved_node(&state, group, "x").await;
            fill_resolved_node(&state, lookup.fill, &CachedResolvedNode::Root).await;
        }

        state
            .cache()
            .invalidate_group(&path_cache_personal_group(7))
            .await;

        assert!(
            lookup_resolved_node(&state, &alice, "x")
                .await
                .value
                .is_none()
        );
        assert!(
            lookup_resolved_node(&state, &unscoped, "x")
                .await
                .value
                .is_none()
        );
        assert!(
            lookup_resolved_node(&state, &bob, "x")
                .await
                .value
                .is_some()
        );
        assert!(
            lookup_resolved_node(&state, &team, "x")
                .await
                .value
                .is_some()
        );
    }

    #[tokio::test]
    async fn invalidating_the_root_group_drops_every_path_entry() {
        let state = CacheOnlyState::new().await;
        let personal = path_cache_group(WorkspaceStorageScope::Personal { user_id: 7 }, None);
        let team = path_cache_group(
            WorkspaceStorageScope::Team {
                team_id: 42,
                actor_user_id: 7,
            },
            None,
        );
        for group in [&personal, &team] {
            let lookup = lookup_resolved_node(&state, group, "x").await;
            fill_resolved_node(&state, lookup.fill, &CachedResolvedNode::Root).await;
        }

        state
            .cache()
            .invalidate_group(&path_cache_root_group())
            .await;

        assert!(
            lookup_resolved_node(&state, &personal, "x")
                .await
                .value
                .is_none()
        );
        assert!(
            lookup_resolved_node(&state, &team, "x")
                .await
                .value
                .is_none()
        );
    }

    #[tokio::test]
    async fn invalidating_a_team_group_keeps_other_teams() {
        let state = CacheOnlyState::new().await;
        let first = path_cache_group(
            WorkspaceStorageScope::Team {
                team_id: 42,
                actor_user_id: 7,
            },
            None,
        );
        let second = path_cache_group(
            WorkspaceStorageScope::Team {
                team_id: 43,
                actor_user_id: 7,
            },
            None,
        );
        for group in [&first, &second] {
            let lookup = lookup_resolved_node(&state, group, "x").await;
            fill_resolved_node(&state, lookup.fill, &CachedResolvedNode::Root).await;
        }

        state
            .cache()
            .invalidate_group(&path_cache_team_group(42))
            .await;

        assert!(
            lookup_resolved_node(&state, &first, "x")
                .await
                .value
                .is_none()
        );
        assert!(
            lookup_resolved_node(&state, &second, "x")
                .await
                .value
                .is_some()
        );
    }
}
