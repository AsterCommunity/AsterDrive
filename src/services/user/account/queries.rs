use crate::db::repository::user_repo;
use crate::errors::Result;
use crate::runtime::SharedRuntimeState;
use crate::services::{
    auth::{kernel::map_flow_error, local},
    user::profile,
};
use aster_drive_model::entities::user;
use aster_forge_api::{CursorPage, PageLimit, StringIdCursor};
use std::collections::{HashMap, HashSet};

use super::models::{
    MePartialResponse, MeResponse, MeResponseFields, MeSessionHint, ReverifyMethod, UserInfo,
    UserListFilters, UserSummary, user_core,
};
use super::preferences::parse_preferences;

/// Pairs a user row with an already-resolved profile into a [`UserSummary`].
pub fn to_user_summary_with_profile(
    user: &user::Model,
    profile: profile::UserProfileInfo,
) -> UserSummary {
    UserSummary {
        id: user.id,
        username: user.username.clone(),
        profile,
    }
}

/// Builds a [`UserSummary`] for one user, resolving the profile for the
/// given audience.
pub async fn to_user_summary(
    state: &impl SharedRuntimeState,
    user: &user::Model,
    audience: profile::AvatarAudience,
) -> Result<UserSummary> {
    Ok(to_user_summary_with_profile(
        user,
        profile::get_profile_info(state, user, audience).await?,
    ))
}

/// Builds summaries for a batch of user IDs, keyed by user ID.
///
/// Non-positive and duplicate IDs are ignored; IDs without a profile row fall
/// back to a default profile with the given avatar audience.
pub async fn user_summaries_by_ids(
    state: &impl SharedRuntimeState,
    user_ids: &[i64],
    audience: profile::AvatarAudience,
) -> Result<HashMap<i64, UserSummary>> {
    let unique_ids: Vec<i64> = user_ids
        .iter()
        .copied()
        .filter(|id| *id > 0)
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    if unique_ids.is_empty() {
        return Ok(HashMap::new());
    }

    let users =
        user_repo::find_by_ids(state.reader_db(), state.account_store(), &unique_ids).await?;
    let profile_map = profile::get_profile_info_map(state, &users, audience).await?;
    let gravatar_base_url = profile::resolve_gravatar_base_url(state);

    Ok(users
        .into_iter()
        .map(|user| {
            let profile = profile_map.get(&user.id).cloned().unwrap_or_else(|| {
                profile::build_profile_info(&user, None, audience, &gravatar_base_url)
            });
            (user.id, to_user_summary_with_profile(&user, profile))
        })
        .collect())
}

/// Builds a [`UserSummary`] for one user, or `None` when the user does not
/// exist.
pub async fn user_summary_by_id(
    state: &impl SharedRuntimeState,
    user_id: i64,
    audience: profile::AvatarAudience,
) -> Result<Option<UserSummary>> {
    match user_repo::find_by_id(state.reader_db(), state.account_store(), user_id).await {
        Ok(user) => Ok(Some(to_user_summary(state, &user, audience).await?)),
        Err(crate::errors::AsterError::RecordNotFound(_)) => Ok(None),
        Err(err) => Err(err),
    }
}

/// Builds full [`UserInfo`] for one user, resolving the profile for the
/// given audience.
pub async fn to_user_info(
    state: &impl SharedRuntimeState,
    user: &user::Model,
    audience: profile::AvatarAudience,
) -> Result<UserInfo> {
    let pending = pending_email_flags(state, std::slice::from_ref(&user.id)).await?;
    let core = user_core(user, pending.get(&user.id).copied().unwrap_or(false));
    Ok(UserInfo {
        id: core.id,
        username: core.username,
        email: core.email,
        email_verified: core.email_verified,
        email_change_pending: core.email_change_pending,
        email_standing: user.email_standing,
        email_verified_at: proven_at(user),
        role: core.role,
        status: core.status,
        must_change_password: core.must_change_password,
        has_password: core.has_password,
        storage_used: core.storage_used,
        storage_quota: core.storage_quota,
        policy_group_id: core.policy_group_id,
        created_at: core.created_at,
        updated_at: core.updated_at,
        profile: profile::get_profile_info(state, user, audience).await?,
    })
}

/// Whether each account has an email change awaiting confirmation, read from Forge's account
/// projection.
async fn pending_email_flags(
    state: &impl SharedRuntimeState,
    user_ids: &[i64],
) -> Result<HashMap<i64, bool>> {
    let account_ids: Vec<aster_forge_auth::AccountId> = user_ids
        .iter()
        .copied()
        .map(aster_forge_auth::AccountId::new)
        .collect();
    let accounts = state
        .account_store()
        .find_many_in(state.reader_db(), &account_ids)
        .await
        .map_err(crate::errors::AsterError::from)?;
    Ok(accounts
        .items
        .iter()
        .map(|account| (account.id().get(), account.has_pending_email()))
        .collect())
}

/// Builds full [`UserInfo`] for a batch of users, resolving profiles in one
/// reader query.
pub async fn to_user_infos(
    state: &impl SharedRuntimeState,
    users: Vec<user::Model>,
    audience: profile::AvatarAudience,
) -> Result<Vec<UserInfo>> {
    let profile_map = profile::get_profile_info_map(state, &users, audience).await?;
    let gravatar_base_url = profile::resolve_gravatar_base_url(state);
    let user_ids: Vec<i64> = users.iter().map(|user| user.id).collect();
    let pending = pending_email_flags(state, &user_ids).await?;

    Ok(users
        .into_iter()
        .map(|user| {
            let email_change_pending = pending.get(&user.id).copied().unwrap_or(false);
            UserInfo {
                id: user.id,
                username: user.username.clone(),
                email: user.email.clone(),
                email_verified: local::is_email_verified(&user),
                email_change_pending,
                email_standing: user.email_standing,
                email_verified_at: proven_at(&user),
                role: user.role,
                status: user.status,
                must_change_password: user.must_change_password,
                has_password: user.has_password,
                storage_used: user.storage_used,
                storage_quota: user.storage_quota,
                policy_group_id: user.policy_group_id,
                created_at: user.created_at,
                updated_at: user.updated_at,
                profile: profile_map.get(&user.id).cloned().unwrap_or_else(|| {
                    profile::build_profile_info(&user, None, audience, &gravatar_base_url)
                }),
            }
        })
        .collect())
}

/// Loads the user projection for `/auth/me` with its pending-email state and the factor that
/// can confirm the account in place.
async fn load_me_user(
    state: &impl SharedRuntimeState,
    user_id: i64,
) -> Result<(user::Model, bool, ReverifyMethod)> {
    let (account, user) =
        user_repo::find_with_account(state.reader_db(), state.account_store(), user_id).await?;
    let reverify_method = state
        .account_kernel()
        .flows()
        .reverify_methods(&account)
        .await
        .map_err(map_flow_error)?
        .into();
    Ok((user, account.has_pending_email(), reverify_method))
}

/// Loads the complete `/auth/me` response for the current user, including
/// preferences and self-audience profile.
pub async fn get_me(
    state: &impl SharedRuntimeState,
    user_id: i64,
    access_token_expires_at: i64,
    session: MeSessionHint,
) -> Result<MeResponse> {
    let (user, email_change_pending, reverify_method) = load_me_user(state, user_id).await?;
    let prefs = parse_preferences(&user);
    let core = user_core(&user, email_change_pending);
    Ok(MeResponse {
        id: core.id,
        username: core.username,
        email: core.email,
        email_verified: core.email_verified,
        email_change_pending: core.email_change_pending,
        role: core.role,
        status: core.status,
        must_change_password: core.must_change_password,
        session_status: session.status,
        has_password: core.has_password,
        reverify_method,
        recent_until: session.recent_until,
        now: session.now,
        storage_used: core.storage_used,
        storage_quota: core.storage_quota,
        policy_group_id: core.policy_group_id,
        access_token_expires_at,
        created_at: core.created_at,
        updated_at: core.updated_at,
        preferences: prefs,
        profile: profile::get_profile_info(state, &user, profile::AvatarAudience::SelfUser).await?,
    })
}

/// Loads the partial `/auth/me` response, including only the optional groups
/// selected by `fields`.
pub async fn get_me_partial(
    state: &impl SharedRuntimeState,
    user_id: i64,
    access_token_expires_at: i64,
    fields: MeResponseFields,
    session: MeSessionHint,
) -> Result<MePartialResponse> {
    let (user, email_change_pending, reverify_method) = load_me_user(state, user_id).await?;
    let prefs = fields.preferences.then(|| parse_preferences(&user));
    let profile = if fields.profile {
        Some(profile::get_profile_info(state, &user, profile::AvatarAudience::SelfUser).await?)
    } else {
        None
    };
    let core = user_core(&user, email_change_pending);
    Ok(MePartialResponse {
        id: core.id,
        username: core.username,
        email: core.email,
        email_verified: core.email_verified,
        email_change_pending: core.email_change_pending,
        role: core.role,
        status: core.status,
        must_change_password: core.must_change_password,
        session_status: session.status,
        has_password: core.has_password,
        reverify_method,
        recent_until: session.recent_until,
        now: session.now,
        policy_group_id: core.policy_group_id,
        created_at: core.created_at,
        updated_at: core.updated_at,
        storage_used: fields.quota.then_some(core.storage_used),
        storage_quota: fields.quota.then_some(core.storage_quota),
        access_token_expires_at: fields.session.then_some(access_token_expires_at),
        preferences: prefs,
        profile,
    })
}

/// Loads full [`UserInfo`] for the current user with the self-audience
/// profile.
pub async fn get_self_info(state: &impl SharedRuntimeState, user_id: i64) -> Result<UserInfo> {
    let user = user_repo::find_by_id(state.reader_db(), state.account_store(), user_id).await?;
    to_user_info(state, &user, profile::AvatarAudience::SelfUser).await
}

/// Lists users for the admin console with cursor pagination and the given
/// filters and ordering, mapped to [`UserInfo`] with admin-audience profiles.
pub async fn list_paginated(
    state: &impl SharedRuntimeState,
    limit: PageLimit,
    cursor: Option<(String, i64)>,
    filters: UserListFilters,
) -> Result<CursorPage<UserInfo, StringIdCursor>> {
    let repo_filters = user_repo::AdminUserListFilters {
        keyword: filters.keyword.as_deref(),
        role: filters.role,
        status: filters.status,
        standing: filters.standing,
        sort_by: filters.sort_by,
        sort_order: filters.sort_order,
    };
    let page = user_repo::find_cursor(
        state.reader_db(),
        state.account_store(),
        limit,
        cursor,
        &repo_filters,
    )
    .await?;
    let items = to_user_infos(state, page.items, profile::AvatarAudience::AdminUser).await?;
    Ok(CursorPage::new(
        items,
        page.total,
        page.limit,
        page.next_cursor,
    ))
}

/// Returns the proof timestamp only for an owner-proven address; assumed addresses have no
/// owner proof even though they count as verified for sign-in.
fn proven_at(user: &user::Model) -> Option<chrono::DateTime<chrono::Utc>> {
    match user.email_standing {
        aster_drive_model::types::UserEmailStanding::Proven => user.email_verified_at,
        aster_drive_model::types::UserEmailStanding::AwaitingActivation
        | aster_drive_model::types::UserEmailStanding::Unchecked
        | aster_drive_model::types::UserEmailStanding::Assumed => None,
    }
}

/// Loads one user for the admin console with an admin-audience profile.
pub async fn get(state: &impl SharedRuntimeState, id: i64) -> Result<UserInfo> {
    let user = user_repo::find_by_id(state.reader_db(), state.account_store(), id).await?;
    to_user_info(state, &user, profile::AvatarAudience::AdminUser).await
}
