//! 分享状态缓存。

use std::collections::HashSet;

use serde::{Deserialize, Serialize};

use crate::db::repository::share_repo;
use crate::errors::{AsterError, Result};
use crate::runtime::SharedRuntimeState;
use crate::services::workspace::storage::{WorkspaceResourceScope, WorkspaceStorageScope};
use aster_drive_model::entities::share;
use aster_forge_cache::{CacheExt, CacheGroup};

const ACTIVE_SHARE_TARGET_CACHE_TTL: u64 = 60;
const SHARE_TOKEN_LOOKUP_CACHE_TTL: u64 = 60;
const SHARE_TOKEN_LOOKUP_CACHE_GROUP: &str = "share_token_lookup";
const ACTIVE_SHARE_TARGET_CACHE_GROUP: &str = "active_share_targets";

#[derive(Debug, Clone, Serialize, Deserialize)]
struct CachedShareTokenLookup {
    id: i64,
}

#[derive(Clone, Copy)]
enum ShareTargetKind {
    File,
    Folder,
}

impl ShareTargetKind {
    fn as_str(self) -> &'static str {
        match self {
            Self::File => "file",
            Self::Folder => "folder",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct CachedActiveShareIds {
    ids: HashSet<i64>,
}

fn normalize_ids(ids: &[i64]) -> Vec<i64> {
    let mut normalized = ids.to_vec();
    normalized.sort_unstable();
    normalized.dedup();
    normalized
}

fn ids_digest(ids: &[i64]) -> String {
    let mut bytes = Vec::with_capacity(ids.len().saturating_mul(std::mem::size_of::<i64>()));
    for id in ids {
        bytes.extend_from_slice(&id.to_be_bytes());
    }
    aster_forge_crypto::sha256_hex(&bytes)
}

fn share_token_lookup_group() -> CacheGroup {
    CacheGroup::new(SHARE_TOKEN_LOOKUP_CACHE_GROUP)
}

fn share_token_lookup_leaf(token: &str) -> String {
    aster_forge_crypto::sha256_hex(token.as_bytes())
}

fn active_share_target_group_for_scope(scope: WorkspaceResourceScope) -> CacheGroup {
    let root = CacheGroup::new(ACTIVE_SHARE_TARGET_CACHE_GROUP);
    match scope {
        WorkspaceResourceScope::Personal { user_id } => root.child(format!("personal:{user_id}")),
        WorkspaceResourceScope::Team { team_id } => root.child(format!("team:{team_id}")),
    }
}

fn active_share_target_leaf(kind: ShareTargetKind, ids: &[i64]) -> String {
    format!("{}:{}", kind.as_str(), ids_digest(ids))
}

pub(crate) async fn invalidate_share_token_record_cache(
    state: &impl SharedRuntimeState,
    token: &str,
) {
    let leaf = share_token_lookup_leaf(token);
    state
        .cache()
        .delete_one_in_group(&share_token_lookup_group(), &leaf)
        .await;
}

pub(crate) async fn invalidate_all_share_token_record_cache(state: &impl SharedRuntimeState) {
    state
        .cache()
        .invalidate_group(&share_token_lookup_group())
        .await;
}

pub(super) async fn invalidate_share_token_record_cache_for_share(
    state: &impl SharedRuntimeState,
    share: &share::Model,
) {
    invalidate_share_token_record_cache(state, &share.token).await;
}

pub(super) async fn load_share_record_by_token(
    state: &impl SharedRuntimeState,
    token: &str,
) -> Result<share::Model> {
    let lookup = state
        .cache()
        .lookup::<CachedShareTokenLookup>(
            &share_token_lookup_group(),
            &share_token_lookup_leaf(token),
        )
        .await;
    if let Some(cached) = lookup.value {
        match share_repo::find_by_id(state.writer_db(), cached.id).await {
            Ok(share) if share.token == token => {
                tracing::debug!(share_id = share.id, "share token lookup cache hit");
                return Ok(share);
            }
            Ok(share) => {
                tracing::debug!(
                    cached_share_id = cached.id,
                    actual_token = %share.token,
                    "share token lookup cache pointed to a different token; refreshing"
                );
            }
            Err(AsterError::ShareNotFound(_)) => {
                tracing::debug!(
                    cached_share_id = cached.id,
                    "share token lookup cache pointed to a missing share; refreshing"
                );
            }
            Err(error) => return Err(error),
        }
    }

    let share = share_repo::find_by_token(state.writer_db(), token)
        .await?
        .ok_or_else(|| AsterError::share_not_found(format!("token={token}")))?;

    let _stored = state
        .cache()
        .fill(
            lookup.fill,
            &CachedShareTokenLookup { id: share.id },
            Some(SHARE_TOKEN_LOOKUP_CACHE_TTL),
        )
        .await;
    tracing::debug!(share_id = share.id, "share token lookup cache miss");
    Ok(share)
}

pub(crate) async fn invalidate_active_share_target_cache_for_scope(
    state: &impl SharedRuntimeState,
    scope: WorkspaceStorageScope,
) {
    invalidate_active_share_target_cache_for_resource_scope(state, scope.into()).await;
}

pub(crate) async fn invalidate_active_share_target_cache_for_resource_scope(
    state: &impl SharedRuntimeState,
    scope: WorkspaceResourceScope,
) {
    state
        .cache()
        .invalidate_group(&active_share_target_group_for_scope(scope))
        .await;
}

pub(crate) async fn invalidate_active_share_target_cache_for_share(
    state: &impl SharedRuntimeState,
    share: &share::Model,
) {
    let scope = match share.team_id {
        Some(team_id) => WorkspaceStorageScope::Team {
            team_id,
            actor_user_id: share.user_id,
        },
        None => WorkspaceStorageScope::Personal {
            user_id: share.user_id,
        },
    };
    invalidate_active_share_target_cache_for_scope(state, scope).await;
}

async fn load_active_ids(
    state: &impl SharedRuntimeState,
    scope: WorkspaceResourceScope,
    kind: ShareTargetKind,
    ids: &[i64],
) -> Result<HashSet<i64>> {
    let ids = normalize_ids(ids);
    if ids.is_empty() {
        return Ok(HashSet::new());
    }

    let group = active_share_target_group_for_scope(scope);
    let lookup = state
        .cache()
        .lookup::<CachedActiveShareIds>(&group, &active_share_target_leaf(kind, &ids))
        .await;
    if let Some(cached) = lookup.value {
        let active_ids = load_active_ids_from_database(state, scope, kind, &ids).await?;
        if active_ids == cached.ids {
            tracing::debug!(scope = ?scope, target_kind = kind.as_str(), "active share target cache hit");
            return Ok(active_ids);
        }
        let _stored = state
            .cache()
            .fill(
                lookup.fill,
                &CachedActiveShareIds {
                    ids: active_ids.clone(),
                },
                Some(ACTIVE_SHARE_TARGET_CACHE_TTL),
            )
            .await;
        tracing::debug!(scope = ?scope, target_kind = kind.as_str(), "active share target cache stale; refreshed from database");
        return Ok(active_ids);
    }

    let active_ids = load_active_ids_from_database(state, scope, kind, &ids).await?;

    let _stored = state
        .cache()
        .fill(
            lookup.fill,
            &CachedActiveShareIds {
                ids: active_ids.clone(),
            },
            Some(ACTIVE_SHARE_TARGET_CACHE_TTL),
        )
        .await;
    tracing::debug!(scope = ?scope, target_kind = kind.as_str(), "active share target cache miss");
    Ok(active_ids)
}

async fn load_active_ids_from_database(
    state: &impl SharedRuntimeState,
    scope: WorkspaceResourceScope,
    kind: ShareTargetKind,
    ids: &[i64],
) -> Result<HashSet<i64>> {
    let now = state
        .clock()
        .now_unlocked(aster_forge_db::clock::WaitBound::NoLock)?;
    match (scope, kind) {
        (WorkspaceResourceScope::Personal { user_id }, ShareTargetKind::File) => {
            share_repo::find_active_file_ids(state.reader_db(), user_id, ids, now).await
        }
        (WorkspaceResourceScope::Personal { user_id }, ShareTargetKind::Folder) => {
            share_repo::find_active_folder_ids(state.reader_db(), user_id, ids, now).await
        }
        (WorkspaceResourceScope::Team { team_id }, ShareTargetKind::File) => {
            share_repo::find_active_team_file_ids(state.reader_db(), team_id, ids, now).await
        }
        (WorkspaceResourceScope::Team { team_id }, ShareTargetKind::Folder) => {
            share_repo::find_active_team_folder_ids(state.reader_db(), team_id, ids, now).await
        }
    }
}

pub(crate) async fn find_active_file_ids_in_scope(
    state: &impl SharedRuntimeState,
    scope: WorkspaceStorageScope,
    file_ids: &[i64],
) -> Result<HashSet<i64>> {
    find_active_file_ids_in_resource_scope(state, scope.into(), file_ids).await
}

pub(crate) async fn find_active_folder_ids_in_scope(
    state: &impl SharedRuntimeState,
    scope: WorkspaceStorageScope,
    folder_ids: &[i64],
) -> Result<HashSet<i64>> {
    find_active_folder_ids_in_resource_scope(state, scope.into(), folder_ids).await
}

pub(crate) async fn find_active_file_ids_in_resource_scope(
    state: &impl SharedRuntimeState,
    scope: WorkspaceResourceScope,
    ids: &[i64],
) -> Result<HashSet<i64>> {
    load_active_ids(state, scope, ShareTargetKind::File, ids).await
}

pub(crate) async fn find_active_folder_ids_in_resource_scope(
    state: &impl SharedRuntimeState,
    scope: WorkspaceResourceScope,
    ids: &[i64],
) -> Result<HashSet<i64>> {
    load_active_ids(state, scope, ShareTargetKind::Folder, ids).await
}
