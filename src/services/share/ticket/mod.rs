//! 服务模块：`share::ticket`。

#![cfg_attr(
    test,
    expect(clippy::indexing_slicing, reason = "test code: a panic fails the test")
)]
mod cache;

use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
#[cfg(all(debug_assertions, feature = "openapi"))]
use utoipa::ToSchema;

use crate::config::site_url;
use crate::errors::{AsterError, MapAsterErr, Result};
use crate::runtime::SharedRuntimeState;
use crate::services::{task, workspace::storage::WorkspaceStorageScope};

const STREAM_TICKET_TTL_SECS: i64 = 5 * 60;

/// Short-lived ticket authorizing an archive download through the public
/// site URL.
///
/// The ticket payload lives in the server-side cache and expires after five
/// minutes; an expired or unknown ticket is rejected on redemption.
#[derive(Debug, Clone, Serialize)]
#[cfg_attr(all(debug_assertions, feature = "openapi"), derive(ToSchema))]
pub struct StreamTicketInfo {
    /// Opaque ticket token (`st_`-prefixed) presented when starting the
    /// download; stored server-side and only valid until `expires_at`.
    pub token: String,
    /// Download endpoint URL resolved against the configured public site URL.
    pub download_path: String,
    /// Instant after which the ticket is rejected and purged from the cache.
    #[cfg_attr(all(debug_assertions, feature = "openapi"), schema(value_type = String))]
    pub expires_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum StreamTicketKind {
    ArchiveDownload {
        file_ids: Vec<i64>,
        folder_ids: Vec<i64>,
        archive_name: String,
    },
    SharedArchiveDownloadV2 {
        share_token: String,
        file_ids: Vec<i64>,
        folder_ids: Vec<i64>,
        archive_name: String,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct StreamTicketPayload {
    actor_user_id: i64,
    team_id: Option<i64>,
    exp: i64,
    kind: StreamTicketKind,
}

#[expect(
    clippy::disallowed_methods,
    reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
)]
pub(crate) async fn create_archive_download_ticket_in_scope(
    state: &impl SharedRuntimeState,
    scope: WorkspaceStorageScope,
    params: &task::types::CreateArchiveTaskParams,
) -> Result<StreamTicketInfo> {
    let prepared = task::archive::prepare_archive_download_in_scope(state, scope, params).await?;
    let expires_at = Utc::now()
        .checked_add_signed(Duration::seconds(STREAM_TICKET_TTL_SECS))
        .unwrap_or(chrono::DateTime::<chrono::Utc>::MAX_UTC);
    let token = format!("st_{}", aster_forge_utils::id::new_short_token());
    let payload = StreamTicketPayload {
        actor_user_id: scope.actor_user_id(),
        team_id: scope.team_id(),
        exp: expires_at.timestamp(),
        kind: StreamTicketKind::ArchiveDownload {
            file_ids: prepared.file_ids,
            folder_ids: prepared.folder_ids,
            archive_name: prepared.archive_name,
        },
    };

    cache::store_ticket(state, &token, &payload, ttl_secs_until(expires_at)?).await?;

    Ok(StreamTicketInfo {
        download_path: stream_download_path(state.runtime_config(), scope, &token),
        token,
        expires_at,
    })
}

#[expect(
    clippy::disallowed_methods,
    reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
)]
pub(crate) async fn create_shared_archive_download_ticket(
    state: &impl SharedRuntimeState,
    share_token: &str,
    params: &task::types::CreateArchiveTaskParams,
) -> Result<StreamTicketInfo> {
    let prepared =
        task::archive::prepare_shared_archive_download(state, share_token, params).await?;
    let expires_at = Utc::now()
        .checked_add_signed(Duration::seconds(STREAM_TICKET_TTL_SECS))
        .unwrap_or(chrono::DateTime::<chrono::Utc>::MAX_UTC);
    let token = format!("st_{}", aster_forge_utils::id::new_short_token());
    let payload = StreamTicketPayload {
        actor_user_id: 0,
        team_id: None,
        exp: expires_at.timestamp(),
        kind: StreamTicketKind::SharedArchiveDownloadV2 {
            share_token: share_token.to_string(),
            file_ids: prepared.file_ids,
            folder_ids: prepared.folder_ids,
            archive_name: prepared.archive_name,
        },
    };

    cache::store_ticket(state, &token, &payload, ttl_secs_until(expires_at)?).await?;

    Ok(StreamTicketInfo {
        download_path: shared_stream_download_path(state.runtime_config(), share_token, &token),
        token,
        expires_at,
    })
}

#[expect(
    clippy::disallowed_methods,
    reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
)]
pub(crate) async fn resolve_archive_download_ticket_in_scope(
    state: &impl SharedRuntimeState,
    scope: WorkspaceStorageScope,
    token: &str,
) -> Result<task::types::CreateArchiveTaskParams> {
    let payload = cache::load_ticket(state, token)
        .await
        .ok_or_else(|| AsterError::validation_error("stream ticket not found or expired"))?;

    let expires_at = decode_expiry(payload.exp)?;
    if expires_at < Utc::now() {
        cache::delete_ticket(state, token).await;
        return Err(AsterError::validation_error("stream ticket expired"));
    }

    ensure_scope_matches_ticket(scope, &payload)?;
    crate::services::workspace::scope::authorize_workspace_on(
        state.writer_db(),
        scope,
        crate::services::workspace::scope::WorkspaceOperation::ReadMetadata,
        &crate::services::workspace::scope::WorkspaceAccessConstraints::default(),
    )
    .await?;

    match payload.kind {
        StreamTicketKind::ArchiveDownload {
            file_ids,
            folder_ids,
            archive_name,
        } => Ok(task::types::CreateArchiveTaskParams {
            file_ids,
            folder_ids,
            archive_name: Some(archive_name),
        }),
        StreamTicketKind::SharedArchiveDownloadV2 { .. } => Err(AsterError::auth_forbidden(
            "stream ticket belongs to a shared archive download",
        )),
    }
}

#[expect(
    clippy::disallowed_methods,
    reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
)]
pub(crate) async fn resolve_shared_archive_download_ticket(
    state: &impl SharedRuntimeState,
    share_token: &str,
    token: &str,
) -> Result<task::types::CreateArchiveTaskParams> {
    let payload = cache::load_ticket(state, token)
        .await
        .ok_or_else(|| AsterError::validation_error("stream ticket not found or expired"))?;

    let expires_at = decode_expiry(payload.exp)?;
    if expires_at < Utc::now() {
        cache::delete_ticket(state, token).await;
        return Err(AsterError::validation_error("stream ticket expired"));
    }

    match payload.kind {
        StreamTicketKind::SharedArchiveDownloadV2 {
            share_token: ticket_share_token,
            file_ids,
            folder_ids,
            archive_name,
        } if ticket_share_token == share_token => Ok(task::types::CreateArchiveTaskParams {
            file_ids,
            folder_ids,
            archive_name: Some(archive_name),
        }),
        StreamTicketKind::SharedArchiveDownloadV2 { .. } => Err(AsterError::auth_forbidden(
            "stream ticket belongs to a different share",
        )),
        StreamTicketKind::ArchiveDownload { .. } => Err(AsterError::auth_forbidden(
            "stream ticket belongs to a workspace archive download",
        )),
    }
}

#[expect(
    clippy::disallowed_methods,
    reason = "legacy wall-clock read (`chrono::Utc::now`) predates the AsterForge Clock adoption; migrate in the owning flow"
)]
fn ttl_secs_until(expires_at: DateTime<Utc>) -> Result<u64> {
    let ttl_secs = expires_at
        .signed_duration_since(Utc::now())
        .num_seconds()
        .max(1);
    u64::try_from(ttl_secs)
        .map_aster_err_with(|| AsterError::internal_error("stream ticket ttl overflow"))
}

fn decode_expiry(exp: i64) -> Result<DateTime<Utc>> {
    DateTime::from_timestamp(exp, 0)
        .ok_or_else(|| AsterError::validation_error("invalid stream ticket expiry"))
}

fn ensure_scope_matches_ticket(
    scope: WorkspaceStorageScope,
    payload: &StreamTicketPayload,
) -> Result<()> {
    match scope {
        WorkspaceStorageScope::Personal { user_id } => {
            if payload.team_id.is_some() {
                return Err(AsterError::auth_forbidden(
                    "stream ticket belongs to a team workspace",
                ));
            }
            if payload.actor_user_id != user_id {
                return Err(AsterError::auth_forbidden(
                    "stream ticket belongs to a different user",
                ));
            }
        }
        WorkspaceStorageScope::Team {
            team_id,
            actor_user_id,
        } => {
            if payload.team_id != Some(team_id) {
                return Err(AsterError::auth_forbidden(
                    "stream ticket is outside team workspace",
                ));
            }
            if payload.actor_user_id != actor_user_id {
                return Err(AsterError::auth_forbidden(
                    "stream ticket belongs to a different user",
                ));
            }
        }
    }

    Ok(())
}

fn stream_download_path(
    runtime_config: &crate::config::RuntimeConfig,
    scope: WorkspaceStorageScope,
    token: &str,
) -> String {
    let path = match scope {
        WorkspaceStorageScope::Personal { .. } => {
            format!("/api/v1/batch/archive-download/{token}")
        }
        WorkspaceStorageScope::Team { team_id, .. } => {
            format!("/api/v1/teams/{team_id}/batch/archive-download/{token}")
        }
    };

    site_url::public_app_url_or_path(runtime_config, &path)
}

fn shared_stream_download_path(
    runtime_config: &crate::config::RuntimeConfig,
    share_token: &str,
    token: &str,
) -> String {
    let path = format!("/api/v1/s/{share_token}/archive-download/{token}");
    site_url::public_app_url_or_path(runtime_config, &path)
}

#[cfg(test)]
mod tests {
    #[test]
    fn legacy_uncharged_shared_archive_tickets_are_not_paid_capabilities() {
        let legacy = serde_json::json!({"actor_user_id":0,"team_id":null,"exp":9999999999_i64,
            "kind":{"kind":"shared_archive_download","share_token":"share","file_ids":[1],"folder_ids":[],"archive_name":"x.zip"}});
        assert!(serde_json::from_value::<super::StreamTicketPayload>(legacy.clone()).is_err());
        let mut paid = legacy;
        paid["kind"]["kind"] = serde_json::json!("shared_archive_download_v2");
        assert!(serde_json::from_value::<super::StreamTicketPayload>(paid).is_ok());
    }
}
