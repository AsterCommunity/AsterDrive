//! 工作空间 scope 权限缓存。

#![cfg_attr(
    test,
    expect(
        clippy::arithmetic_side_effects,
        reason = "test code: a panic fails the test"
    )
)]
use crate::runtime::SharedRuntimeState;
use aster_forge_cache::{CacheExt, CacheGroup, GroupFill, GroupLookup};

use super::CachedTeamAccess;

const TEAM_ACCESS_CACHE_TTL: u64 = 60;
const ACTOR_USERNAME_CACHE_TTL: u64 = 60;
const TEAM_ACCESS_CACHE_GROUP: &str = "team_access";

fn team_access_cache_group(team_id: i64) -> CacheGroup {
    CacheGroup::new(TEAM_ACCESS_CACHE_GROUP).child(team_id)
}

fn team_access_cache_leaf(user_id: i64) -> String {
    format!("{user_id}")
}

fn actor_username_cache_key(user_id: i64) -> String {
    format!("actor_username:{user_id}")
}

/// Reads a member's cached team access; the returned fill stores a freshly loaded
/// value only while the team's cache group was not invalidated since this lookup.
pub(super) async fn lookup_team_access(
    state: &impl SharedRuntimeState,
    team_id: i64,
    user_id: i64,
) -> GroupLookup<CachedTeamAccess> {
    state
        .cache()
        .lookup::<CachedTeamAccess>(
            &team_access_cache_group(team_id),
            &team_access_cache_leaf(user_id),
        )
        .await
}

pub(super) async fn fill_team_access(
    state: &impl SharedRuntimeState,
    fill: GroupFill,
    access: &CachedTeamAccess,
) {
    let _stored = state
        .cache()
        .fill(fill, access, Some(TEAM_ACCESS_CACHE_TTL))
        .await;
}

pub(super) async fn invalidate_team_access_for_team(state: &impl SharedRuntimeState, team_id: i64) {
    state
        .cache()
        .invalidate_group(&team_access_cache_group(team_id))
        .await;
}

pub(super) async fn invalidate_team_access_for_member(
    state: &impl SharedRuntimeState,
    team_id: i64,
    user_id: i64,
) {
    let leaf = team_access_cache_leaf(user_id);
    state
        .cache()
        .delete_one_in_group(&team_access_cache_group(team_id), &leaf)
        .await;
}

pub(super) async fn load_actor_username(
    state: &impl SharedRuntimeState,
    user_id: i64,
) -> Option<String> {
    state
        .cache()
        .get::<String>(&actor_username_cache_key(user_id))
        .await
}

pub(super) async fn store_actor_username(
    state: &impl SharedRuntimeState,
    user_id: i64,
    username: &str,
) {
    state
        .cache()
        .set(
            &actor_username_cache_key(user_id),
            &username,
            Some(ACTOR_USERNAME_CACHE_TTL),
        )
        .await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::test_support::CacheOnlyState;
    use aster_drive_model::types::TeamMemberRole;

    fn access(team_id: i64, role: TeamMemberRole) -> CachedTeamAccess {
        CachedTeamAccess {
            team_id,
            policy_group_id: Some(team_id * 10),
            role,
        }
    }

    async fn store_team_access(
        state: &impl SharedRuntimeState,
        team_id: i64,
        user_id: i64,
        access: &CachedTeamAccess,
    ) {
        let lookup = lookup_team_access(state, team_id, user_id).await;
        fill_team_access(state, lookup.fill, access).await;
    }

    async fn load_team_access(
        state: &impl SharedRuntimeState,
        team_id: i64,
        user_id: i64,
    ) -> Option<CachedTeamAccess> {
        lookup_team_access(state, team_id, user_id).await.value
    }

    #[tokio::test]
    async fn team_access_member_invalidation_does_not_drop_other_members() {
        let state = CacheOnlyState::new().await;

        store_team_access(&state, 7, 10, &access(7, TeamMemberRole::Member)).await;
        store_team_access(&state, 7, 11, &access(7, TeamMemberRole::Admin)).await;

        invalidate_team_access_for_member(&state, 7, 10).await;

        assert!(load_team_access(&state, 7, 10).await.is_none());
        assert_eq!(
            load_team_access(&state, 7, 11)
                .await
                .map(|cached| cached.role),
            Some(TeamMemberRole::Admin)
        );
    }

    #[tokio::test]
    async fn team_access_team_invalidation_is_group_scoped() {
        let state = CacheOnlyState::new().await;

        store_team_access(&state, 7, 10, &access(7, TeamMemberRole::Member)).await;
        store_team_access(&state, 8, 10, &access(8, TeamMemberRole::Owner)).await;

        invalidate_team_access_for_team(&state, 7).await;

        assert!(load_team_access(&state, 7, 10).await.is_none());
        assert_eq!(
            load_team_access(&state, 8, 10)
                .await
                .map(|cached| cached.role),
            Some(TeamMemberRole::Owner)
        );
    }

    #[tokio::test]
    async fn actor_username_is_scoped_by_user_id() {
        let state = CacheOnlyState::new().await;

        store_actor_username(&state, 10, "alice").await;
        store_actor_username(&state, 11, "bob").await;

        assert_eq!(
            load_actor_username(&state, 10).await.as_deref(),
            Some("alice")
        );
        assert_eq!(
            load_actor_username(&state, 11).await.as_deref(),
            Some("bob")
        );
    }
}
