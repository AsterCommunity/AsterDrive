//! 用户资料服务子模块：`profile`。

use sea_orm::Set;

use crate::db::repository::{user_profile_repo, user_repo};
use crate::errors::{AsterError, Result};
use crate::runtime::SharedRuntimeState;
use aster_drive_model::entities::{user, user_profile};
use aster_forge_validation::filename::char_count;

use super::info::{AvatarAudience, UserProfileInfo, build_profile_info, resolve_gravatar_base_url};
use super::shared::default_profile_active_model;

fn normalize_display_name(value: &str) -> Result<Option<String>> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }

    if char_count(trimmed) > 64 {
        return Err(AsterError::validation_error(
            "display name must be 64 characters or fewer",
        ));
    }

    Ok(Some(trimmed.to_string()))
}

/// Loads a user's display profile from the reader database, resolving the
/// avatar URLs for the given audience.
pub async fn get_profile_info(
    state: &impl SharedRuntimeState,
    user: &user::Model,
    audience: AvatarAudience,
) -> Result<UserProfileInfo> {
    let profile = user_profile_repo::find_by_user_id(state.reader_db(), user.id).await?;
    let gravatar_base_url = resolve_gravatar_base_url(state);
    Ok(build_profile_info(
        user,
        profile.as_ref(),
        audience,
        &gravatar_base_url,
    ))
}

/// Sets or clears the user's display name; `None` leaves the stored value
/// untouched and just returns the current profile.
///
/// The name is trimmed, capped at 64 characters, and an all-blank value
/// clears it. The profile row is created lazily on first set.
pub async fn update_profile(
    state: &impl SharedRuntimeState,
    user_id: i64,
    display_name: Option<String>,
) -> Result<UserProfileInfo> {
    let user = user_repo::find_by_id(state.writer_db(), user_id).await?;
    let existing = user_profile_repo::find_by_user_id(state.writer_db(), user_id).await?;
    let gravatar_base_url = resolve_gravatar_base_url(state);

    let Some(display_name) = display_name else {
        return Ok(build_profile_info(
            &user,
            existing.as_ref(),
            AvatarAudience::SelfUser,
            &gravatar_base_url,
        ));
    };

    let normalized = normalize_display_name(&display_name)?;
    let now =
        state
            .forge_stores()
            .clock
            .now_unlocked(aster_forge_db::clock::WaitBound::RowLocksOf(
                "a user account transaction",
            ))?;

    let saved = match existing {
        Some(current) => {
            if current.display_name == normalized {
                current
            } else {
                let mut active: user_profile::ActiveModel = current.into();
                active.display_name = Set(normalized);
                active.updated_at = Set(now);
                user_profile_repo::update(state.writer_db(), active).await?
            }
        }
        None => {
            if normalized.is_none() {
                return Ok(build_profile_info(
                    &user,
                    None,
                    AvatarAudience::SelfUser,
                    &gravatar_base_url,
                ));
            }

            let mut active = default_profile_active_model(user_id, now);
            active.display_name = Set(normalized);
            user_profile_repo::create(state.writer_db(), active).await?
        }
    };

    Ok(build_profile_info(
        &user,
        Some(&saved),
        AvatarAudience::SelfUser,
        &gravatar_base_url,
    ))
}

/// Returns the stored WOPI user info blob for a user, if any.
pub async fn get_wopi_user_info(
    state: &impl SharedRuntimeState,
    user_id: i64,
) -> Result<Option<String>> {
    Ok(
        user_profile_repo::find_by_user_id(state.reader_db(), user_id)
            .await?
            .and_then(|profile| profile.wopi_user_info),
    )
}

/// Stores or replaces the WOPI user info blob for a user; unchanged values
/// skip the write. The profile row is created lazily.
pub async fn update_wopi_user_info(
    state: &impl SharedRuntimeState,
    user_id: i64,
    wopi_user_info: String,
) -> Result<()> {
    user_repo::find_by_id(state.writer_db(), user_id).await?;
    let existing = user_profile_repo::find_by_user_id(state.writer_db(), user_id).await?;
    let now =
        state
            .forge_stores()
            .clock
            .now_unlocked(aster_forge_db::clock::WaitBound::RowLocksOf(
                "a user account transaction",
            ))?;

    match existing {
        Some(current) => {
            if current.wopi_user_info == Some(wopi_user_info.clone()) {
                return Ok(());
            }

            let mut active: user_profile::ActiveModel = current.into();
            active.wopi_user_info = Set(Some(wopi_user_info));
            active.updated_at = Set(now);
            user_profile_repo::update(state.writer_db(), active).await?;
        }
        None => {
            let mut active = default_profile_active_model(user_id, now);
            active.wopi_user_info = Set(Some(wopi_user_info));
            user_profile_repo::create(state.writer_db(), active).await?;
        }
    }

    Ok(())
}
